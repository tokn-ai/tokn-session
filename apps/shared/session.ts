import { randomUUID } from "node:crypto";
import { existsSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { parseFrame, type Frame, type InputReceipt, type PetEvent, type SendInput } from "./protocol";

export interface ClientOptions {
  client_bin?: string;
  session_bin?: string;
}

export interface FollowOptions {
  signal: AbortSignal;
  env?: NodeJS.ProcessEnv;
  interactive?: boolean;
  on_status?: (connected: boolean) => void;
  diagnostics?: "inherit" | "ignore";
}

const signals = ["SIGINT", "SIGTERM", "SIGHUP"] as const;

export async function withShutdown(run: (shutdown: AbortController) => Promise<void>): Promise<void> {
  const shutdown = new AbortController();
  const stop = () => shutdown.abort();
  for (const signal of signals) process.once(signal, stop);
  try {
    await run(shutdown);
  } finally {
    stop();
    for (const signal of signals) process.off(signal, stop);
  }
}

function workspace(): string {
  let path = import.meta.dir;
  while (dirname(path) !== path) {
    if (existsSync(join(path, "apps/pet/client/Cargo.toml")) && existsSync(join(path, "Cargo.toml"))) {
      return path;
    }
    path = dirname(path);
  }
  throw new Error("Supply --client-bin and --session-bin when running outside the Tokn workspace");
}

// Cargo reports artifact paths even with a custom target directory or target triple.
export function petBinaries(options: ClientOptions): [string, string] {
  let client = options.client_bin && resolve(options.client_bin);
  let session = options.session_bin && resolve(options.session_bin);
  if (!client || !session) {
    const build = Bun.spawnSync({
      cmd: ["cargo", "build", "--locked", "--message-format=json-render-diagnostics",
        ...(!client ? ["-p", "tokn-pet-client"] : []),
        ...(!session ? ["-p", "tokn-session-cli"] : [])],
      cwd: workspace(), stdin: "ignore", stdout: "pipe", stderr: "pipe"
    });
    if (!build.success) throw new Error(build.stderr.toString().trim() || "Could not build the pet client");
    for (const line of build.stdout.toString().split("\n")) {
      if (!line) continue;
      const artifact = JSON.parse(line);
      if (artifact.reason !== "compiler-artifact" || !artifact.executable) continue;
      if (artifact.target.name === "tokn-pet-client") client ??= artifact.executable;
      if (artifact.target.name === "tokn-session") session ??= artifact.executable;
    }
  }
  if (!client || !session) throw new Error("Cargo did not produce the Tokn pet executables");
  return [client, session];
}

export async function* readFrames(stream: ReadableStream<Uint8Array>): AsyncGenerator<Frame> {
  const decoder = new TextDecoder("utf-8", { fatal: true });
  const limit = 4 * 1024 * 1024;
  let buffer = "";
  const reader = stream.getReader();
  try {
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      for (let end = buffer.indexOf("\n"); end >= 0; end = buffer.indexOf("\n")) {
        if (end > limit) throw new Error("Oversized pet client frame");
        yield parseFrame(JSON.parse(buffer.slice(0, end)));
        buffer = buffer.slice(end + 1);
      }
      if (buffer.length > limit) throw new Error("Oversized pet client frame");
    }
  } finally {
    reader.releaseLock();
  }
  if (buffer + decoder.decode()) throw new Error("Incomplete pet client frame");
}

// A full-screen terminal cannot inherit stderr. Drain it throughout the
// process lifetime and keep a bounded diagnostic for startup failures.
async function diagnostics(stream: ReadableStream<Uint8Array> | undefined): Promise<string> {
  if (!stream) return "";
  const decoder = new TextDecoder();
  let tail = "";
  const reader = stream.getReader();
  try {
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      tail = (tail + decoder.decode(value, { stream: true })).slice(-2048);
    }
    return (tail + decoder.decode()).trim().replace(/[\u0000-\u001f\u007f-\u009f]/g, " ");
  } catch {
    return "";
  } finally {
    reader.releaseLock();
  }
}

interface Pending {
  key: string;
  resolve: (receipt: InputReceipt) => void;
}

const uncertain = (request_id: string): InputReceipt => ({
  status: "unknown", request_id,
  message: "Check the session before sending again."
});

export class PetClient {
  readonly #options: ClientOptions;
  readonly #pending = new Map<string, Pending>();
  #writer: Bun.FileSink | undefined;
  #connected = false;
  #interactive = false;

  constructor(options: ClientOptions) {
    this.#options = options;
  }

  readonly submit: SendInput = async (key, text) => {
    if (!this.#connected || !this.#writer || !this.#interactive) {
      throw new Error("Session input is unavailable");
    }
    if (!key || !text.trim()) throw new Error("A selected session and nonempty message are required");
    if (Array.from(this.#pending.values()).some((request) => request.key === key)) {
      throw new Error("Delivery is still pending for this session");
    }
    if (this.#pending.size >= 4) throw new Error("Too many pending inputs");
    const request_id = randomUUID();
    const result = new Promise<InputReceipt>((resolve) => this.#pending.set(request_id, { key, resolve }));
    try {
      this.#writer.write(JSON.stringify({ type: "send", request_id, session_key: key, text }) + "\n");
      await this.#writer.flush();
    } catch {
      this.#settle(uncertain(request_id));
    }
    return result;
  };

  #settle(receipt: InputReceipt): void {
    const pending = this.#pending.get(receipt.request_id);
    this.#pending.delete(receipt.request_id);
    pending?.resolve(receipt);
  }

  async follow(handle: (event: PetEvent) => Promise<void>, options: FollowOptions): Promise<void> {
    if (options.signal.aborted) return;
    if (this.#writer) throw new Error("This pet client is already running");
    const [client, session] = petBinaries(this.#options);
    const child = Bun.spawn({
      ...(options.env ? { env: options.env } : {}),
      cmd: [client, session, ...(options.interactive ? ["--input"] : [])],
      stdin: "pipe", stdout: "pipe", stderr: options.diagnostics === "ignore" ? "pipe" : "inherit"
    });
    const diagnostic = diagnostics(child.stderr);
    this.#writer = child.stdin;
    this.#interactive = !!options.interactive;
    let dispatch: Promise<void> | undefined;
    let failure: unknown;
    let killTimer: ReturnType<typeof setTimeout> | undefined;
    const stop = () => {
      this.#connected = false;
      if (child.exitCode !== null || killTimer) return;
      child.kill();
      killTimer = setTimeout(() => {
        if (child.exitCode === null) child.kill("SIGKILL");
      }, 1000);
    };
    options.signal.addEventListener("abort", stop, { once: true });
    try {
      for await (const frame of readFrames(child.stdout)) {
        if (options.signal.aborted) break;
        switch (frame.type) {
          case "ready":
          case "disconnected":
            this.#connected = frame.type === "ready";
            options.on_status?.(this.#connected);
            break;
          case "receipt":
            this.#settle(frame);
            break;
          case "activity":
            // The SDK client waits for this acknowledgement before sending the
            // next event. Continue reading receipts while a worker queue is full.
            if (!this.#connected || dispatch) throw new Error("Unexpected pet activity");
            dispatch = handle(frame).then(async () => {
              dispatch = undefined;
              if (options.signal.aborted) return;
              child.stdin.write('{"type":"ack"}' + "\n");
              await child.stdin.flush();
            }).catch((error) => { failure = error; stop(); });
            break;
        }
      }
      if (failure) throw failure;
      if (!options.signal.aborted) {
        stop();
        const status = await child.exited;
        const detail = await diagnostic;
        throw new Error("Pet client stopped unexpectedly (status " + status + ")" + (detail ? " · " + detail : ""));
      }
    } catch (error) {
      if (!options.signal.aborted) throw error;
    } finally {
      options.signal.removeEventListener("abort", stop);
      stop();
      this.#writer = undefined;
      for (const id of this.#pending.keys()) this.#settle(uncertain(id));
      await child.exited;
      clearTimeout(killTimer);
      await dispatch;
    }
  }
}
