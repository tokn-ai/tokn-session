import type { DeviceIdentity, CryptoApi } from "./hubCrypto";
import type { SavedHubHost } from "./types";
import { isHostId, isMachineAddress } from "./hubAddress";
export type { SavedHubHost } from "./types";
export interface HubDeviceRecord {
  version: 2;
  hub_url: string;
  hosts: SavedHubHost[];
  selected_host_id: string | null;
}
export interface DeviceStorage {
  update(hub_url: string, change: (record: HubDeviceRecord | undefined) => HubDeviceRecord): Promise<HubDeviceRecord>;
}
const KEY = /^[A-Za-z0-9_-]{43}$/;
// A removed host keeps its pin, even when the live directory is full.
const MAX_MACHINE_PINS = 64 + 1024;

export function canonicalHubUrl(value: string): string {
  const url = new URL(value);
  if (url.username || url.password || url.search || url.hash || url.pathname !== "/") {
    throw new Error("Enter the Hub origin without a path, credentials, query, or fragment.");
  }
  const loopback = url.hostname === "localhost" || url.hostname === "[::1]"
    || /^127\.(?:\d{1,3}\.){2}\d{1,3}$/.test(url.hostname);
  if (url.protocol !== "https:" && !(url.protocol === "http:" && loopback)) {
    throw new Error("A remote Hub requires HTTPS. HTTP is available on localhost for development.");
  }
  return url.origin;
}

export function validMachineName(value: unknown): value is string {
  return typeof value === "string" && !!value.trim() && new TextEncoder().encode(value).length <= 128
    && !/[\u0000-\u001f\u007f-\u009f]/.test(value);
}
export function validateHost(host: SavedHubHost): SavedHubHost {
  if (!isHostId(host?.host_id) || typeof host.host_public_key !== "string" || !KEY.test(host.host_public_key)) {
    throw new Error("Invalid machine identity.");
  }
  if (host.machine_address !== undefined && !isMachineAddress(host.machine_address)) throw new Error("Invalid machine address.");
  if (host.name !== undefined && !validMachineName(host.name)) throw new Error("Invalid machine name.");
  return {
    host_id: host.host_id, host_public_key: host.host_public_key,
    ...(host.machine_address === undefined ? {} : { machine_address: host.machine_address }),
    ...(host.name === undefined ? {} : { name: host.name }),
  };
}
export function machineReference(host: SavedHubHost): string {
  return `${host.machine_address ?? host.host_id}@${host.host_public_key}`;
}
export function hubHostLabel(host: SavedHubHost): string {
  return host.name ?? host.machine_address ?? `Machine ${host.host_id.slice(0, 8)}`;
}

function validateRecord(record: HubDeviceRecord | undefined, hub_url: string): HubDeviceRecord {
  const invalid = new Error("Invalid saved machine pins. Restore the browser’s site data or clear it and sign in again.");
  if (record?.version !== 2 || record.hub_url !== hub_url
    || !Array.isArray(record.hosts) || record.hosts.length > MAX_MACHINE_PINS) throw invalid;
  const hosts = record.hosts.map((pin) => {
    const { host_id, host_public_key } = validateHost(pin);
    if (Object.keys(pin).length !== 2) throw invalid;
    return { host_id, host_public_key };
  });
  if (new Set(hosts.map((host) => host.host_id)).size !== hosts.length
    || (record.selected_host_id !== null && !hosts.some((host) => host.host_id === record.selected_host_id))) throw invalid;
  return { version: 2, hub_url, hosts, selected_host_id: record.selected_host_id };
}

export class IndexedDeviceStorage implements DeviceStorage {
  private database?: Promise<IDBDatabase>;
  private open(): Promise<IDBDatabase> {
    this.database ??= new Promise((resolve, reject) => {
      if (!globalThis.indexedDB) { reject(new Error("Browser storage is unavailable. Enable IndexedDB to remember this device.")); return; }
      const request = indexedDB.open("tokn-hub-devices", 1);
      request.onupgradeneeded = () => request.result.createObjectStore("devices", { keyPath: "hub_url" });
      request.onsuccess = () => resolve(request.result);
      request.onerror = () => reject(new Error("Could not open saved device storage."));
      request.onblocked = () => reject(new Error("Close older viewer tabs before updating device storage."));
    });
    return this.database;
  }
  async update(hub_url: string, change: (record: HubDeviceRecord | undefined) => HubDeviceRecord): Promise<HubDeviceRecord> {
    const database = await this.open();
    return new Promise((resolve, reject) => {
      const transaction = database.transaction("devices", "readwrite");
      const store = transaction.objectStore("devices");
      const read = store.get(hub_url);
      let result: HubDeviceRecord;
      let failure: unknown;
      read.onsuccess = () => {
        try { result = change(read.result as HubDeviceRecord | undefined); store.put(result); }
        catch (error) { failure = error; transaction.abort(); }
      };
      transaction.oncomplete = () => resolve(result);
      transaction.onerror = transaction.onabort = () => reject(failure ?? new Error("Could not save this device. Its trust state was preserved."));
    });
  }
}
const browser_storage = new IndexedDeviceStorage();

export class HubDeviceStore {
  private constructor(readonly hub_url: string, readonly identity: DeviceIdentity, private record: HubDeviceRecord, private storage: DeviceStorage) {}
  static async open(hub_url: string, crypto: CryptoApi, storage: DeviceStorage = browser_storage): Promise<HubDeviceStore> {
    const canonical = canonicalHubUrl(hub_url);
    // Each document owns a fresh identity. IndexedDB contains only host pins.
    const identity = crypto.DeviceIdentity.generate();
    try {
      const record = await storage.update(canonical, (existing) => existing ? validateRecord(existing, canonical) : {
        version: 2, hub_url: canonical, hosts: [], selected_host_id: null,
      });
      return new HubDeviceStore(canonical, identity, record, storage);
    } catch (error) { identity.free(); throw error; }
  }
  private disposed = false;
  dispose(): void { if (!this.disposed) { this.disposed = true; this.identity.free(); } }
  get hosts(): SavedHubHost[] { return this.record.hosts.map(validateHost); }
  get selected_host_id(): string | null { return this.record.selected_host_id; }
  async refresh(): Promise<void> {
    this.record = await this.storage.update(this.hub_url, (stored) => validateRecord(stored, this.hub_url));
  }
  /** Pin a private directory in one transaction. Display names come from the
   * current roster. A removed machine keeps its original identity pin. */
  async pinDirectory(machines: SavedHubHost[]): Promise<void> {
    this.record = await this.storage.update(this.hub_url, (stored) => {
      const current = validateRecord(stored, this.hub_url);
      const pins = new Map(current.hosts.map((host) => [host.host_id, host]));
      for (const machine of machines) {
        const { host_id, host_public_key } = validateHost(machine);
        const saved = pins.get(host_id);
        if (saved && saved.host_public_key !== host_public_key) throw new Error("A machine’s encryption key changed. Its saved identity was preserved.");
        pins.set(host_id, { host_id, host_public_key });
      }
      if (pins.size > MAX_MACHINE_PINS) throw new Error("This browser has reached its machine pin limit.");
      return { ...current, hosts: [...pins.values()] };
    });
  }
  async selectHost(host_id: string | null): Promise<void> {
    this.record = await this.storage.update(this.hub_url, (stored) => {
      const current = validateRecord(stored, this.hub_url);
      if (host_id !== null && !current.hosts.some((host) => host.host_id === host_id)) throw new Error("This machine is not saved on this device.");
      return { ...current, selected_host_id: host_id };
    });
  }
}
