import { loadSessionImage } from "./tauri";
import { captureTransport, viewerStorageScope, type CommandInvoker } from "./transport";
import type { LoadSessionImageRequest } from "./types";
import { DEFAULT_IMAGE_LIMITS } from "./imageDrafts";
import { errorMessage } from "./state";

interface CachedImage {
  promise: Promise<string>;
  url: string | null;
  bytes: number;
  users: number;
}

function imageKey(request: LoadSessionImageRequest, revision: string | null) {
  return JSON.stringify([request.session_key, request.event_key, revision, request.image_id, request.variant]);
}

/** Share in-flight reads and URLs for as long as any mounted image needs them. */
export class ImageBlobCache {
  private entries = new Map<string, CachedImage>();
  private failures = new Map<string, { message: string; until: number }>();
  private bytes = 0;
  constructor(private send: CommandInvoker, private max_bytes = 40 * 1024 * 1024, private max_entries = 64) {}

  retry(request: LoadSessionImageRequest, revision: string | null) {
    this.failures.delete(imageKey(request, revision));
  }

  acquire(request: LoadSessionImageRequest, revision: string | null = null): { ready: Promise<string>; release: () => void } {
    const key = imageKey(request, revision);
    let entry = this.entries.get(key);
    if (!entry) {
      const failure = this.failures.get(key);
      if (failure && failure.until > Date.now()) return {
        ready: Promise.reject(new Error(failure.message)), release() {},
      };
      this.failures.delete(key);
      // Count detached reads until they actually finish, even during rapid paging.
      if (this.entries.size >= this.max_entries) this.collect();
      if (this.entries.size >= this.max_entries) return {
        ready: Promise.reject(new Error("Too many images are open. Close a group and retry.")), release() {},
      };
      const value: CachedImage = { promise: Promise.resolve(""), url: null, bytes: 0, users: 0 };
      entry = value;
      this.entries.set(key, value);
      value.promise = loadSessionImage(request, this.send).catch((failure) => {
        // An overlapping window can repeatedly mount the same missing attachment.
        // Keep only the short error text. An explicit retry always bypasses it.
        if (this.entries.get(key) === value) {
          for (const old of this.failures.keys()) {
            if (this.failures.size < this.max_entries) break;
            this.failures.delete(old);
          }
          this.failures.set(key, { message: errorMessage(failure).slice(0, 512), until: Date.now() + 30_000 });
        }
        throw failure;
      }).then((response) => {
        if (this.entries.get(key) !== value) throw new Error("Machine disconnected");
        if (!value.users) throw new Error("Image is no longer visible");
        if (!DEFAULT_IMAGE_LIMITS.image_mime_types.includes(response.mime_type)
          || response.data_base64.length > Math.ceil(DEFAULT_IMAGE_LIMITS.max_image_bytes * 4 / 3) + 4) {
          throw new Error("This image format or size cannot be displayed.");
        }
        const decoded = atob(response.data_base64);
        const data = new Uint8Array(decoded.length);
        for (let index = 0; index < decoded.length; index += 1) data[index] = decoded.charCodeAt(index);
        if (this.bytes + data.length > this.max_bytes) this.collect();
        if (this.bytes + data.length > this.max_bytes) throw new Error("Close another image preview and try again.");
        value.url = URL.createObjectURL(new Blob([data], { type: response.mime_type }));
        value.bytes = data.length;
        this.bytes += value.bytes;
        return value.url;
      }).catch((failure) => {
        if (this.entries.get(key) === value) this.entries.delete(key);
        throw failure;
      });
    }
    entry.users += 1;
    let released = false;
    return { ready: entry.promise, release: () => {
      if (released) return;
      released = true;
      entry.users -= 1;
      // Allow a same-commit remount to take over the URL, including StrictMode.
      if (!entry.users && entry.url) queueMicrotask(() => this.dispose(key, entry));
    } };
  }

  private dispose(key: string, entry: CachedImage) {
    if (entry.users || !entry.url || this.entries.get(key) !== entry) return;
    this.entries.delete(key);
    URL.revokeObjectURL(entry.url);
    this.bytes -= entry.bytes;
  }

  private collect() {
    for (const [key, entry] of this.entries) this.dispose(key, entry);
  }

  clear() {
    for (const entry of this.entries.values()) if (entry.url) URL.revokeObjectURL(entry.url);
    this.entries.clear();
    this.failures.clear();
    this.bytes = 0;
  }
}

const machine_caches = new Map<string, ImageBlobCache>();
export function currentImageCache(): { scope: string; cache: ImageBlobCache } {
  const scope = viewerStorageScope();
  let cache = machine_caches.get(scope);
  if (!cache) {
    const transport = captureTransport();
    cache = new ImageBlobCache(transport.invoke);
    machine_caches.set(scope, cache);
    const owned = cache;
    transport.on_close(() => {
      owned.clear();
      if (machine_caches.get(scope) === owned) machine_caches.delete(scope);
    });
  }
  return { scope, cache };
}
