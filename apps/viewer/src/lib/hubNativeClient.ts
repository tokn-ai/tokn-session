import { invokeHost } from "./platform";
import { type SavedHubHost } from "./hubDeviceStore";
import { NativeViewerClient } from "./nativeViewerClient";
import type { PasskeyProvider } from "./hubEncryptedClient";
import type { DiscoveryGroup, DiscoveryResult, PresenceResult, ResolvedMachine, TransportState } from "./types";

export interface NativeHubStatus {
  hub_url: string;
  device_public_key: string;
  hosts: SavedHubHost[];
  selected_host_id: string | null;
}
interface Descriptor extends SavedHubHost { connection_id: string; endpoint: string; transport?: TransportState; }
async function command<T>(name: string, request: Record<string, unknown>): Promise<T> {
  return invokeHost<T>(name, request);
}
export function nativeHubStatus(hub_url: string): Promise<NativeHubStatus> { return command("hub_client_status", { hub_url }); }
export function nativeHubDiscover(hub_url: string, group: DiscoveryGroup): Promise<DiscoveryResult> {
  return command("hub_client_discover", { hub_url, namespace: group.namespace, secret_digest: group.secret_digest });
}
export function nativeHubPresence(hub_url: string, host_ids: string[]): Promise<PresenceResult> {
  return command("hub_client_presence", { hub_url, host_ids });
}
export function nativeHubPair(hub_url: string, host_id: string, code: string, expected_host_public_key?: string, machine_address?: string): Promise<SavedHubHost> { return command("hub_client_pair", { hub_url, host_id, code, expected_host_public_key, ...(machine_address ? { machine_address } : {}) }); }
export function nativeHubForget(hub_url: string, host_id: string): Promise<void> { return command("hub_client_forget", { hub_url, host_id }); }
export function nativeHubResolve(hub_url: string, machine_address: string): Promise<ResolvedMachine> {
  return command("hub_client_resolve", { hub_url, machine_address });
}
export function nativeHubRememberMetadata(hub_url: string, machine: ResolvedMachine): Promise<SavedHubHost> {
  return command("hub_client_remember_metadata", { hub_url, host_id: machine.host_id, machine_address: machine.machine_address, name: machine.name });
}
export function nativePasskeys(hub_url: string, auth_id?: string): PasskeyProvider {
  return {
    create: (options) => command("hub_client_passkey_credential", { hub_url, auth_id, options: { publicKey: options }, register: true }),
    get: (options) => command("hub_client_passkey_credential", { hub_url, auth_id, options: { publicKey: options }, register: false }),
  };
}
export async function nativeHubAuthenticate(hub_url: string, host: SavedHubHost, register: boolean, signal: AbortSignal, provider?: PasskeyProvider): Promise<SavedHubHost> {
  const start = await command<{ auth_id: string; options: { publicKey: Parameters<PasskeyProvider["create"]>[0] } }>("hub_client_auth_start", { hub_url, host_id: host.host_id, host_public_key: host.host_public_key, register });
  const cancel = () => { void command("hub_client_auth_cancel", { auth_id: start.auth_id }).catch(() => {}); };
  signal.addEventListener("abort", cancel, { once: true });
  try {
    if (signal.aborted) throw new Error("Machine disconnected");
    const passkeys = provider ?? nativePasskeys(hub_url, start.auth_id);
    const credential = register ? await passkeys.create(start.options.publicKey, signal) : await passkeys.get(start.options.publicKey, signal);
    if (signal.aborted) throw new Error("Machine disconnected");
    return await command("hub_client_auth_finish", { auth_id: start.auth_id, credential });
  } finally { signal.removeEventListener("abort", cancel); cancel(); }
}

/** Hub handles discovery and trust before opening the shared native connection. */
export class NativeHubClient extends NativeViewerClient {
  static async connect(hub_url: string, host: SavedHubHost, signal?: AbortSignal): Promise<NativeHubClient> {
    if (signal?.aborted) throw new Error("Machine disconnected");
    const descriptor = await command<Descriptor>("hub_client_open", { hub_url, host_id: host.host_id, host_public_key: host.host_public_key });
    const client = new NativeHubClient(descriptor.endpoint, descriptor.connection_id, "hub_client", descriptor.transport ?? { kind: "relay" });
    if (signal?.aborted) { client.close(); throw new Error("Machine disconnected"); }
    return client;
  }
}
