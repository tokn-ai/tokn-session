import type { PrivateAccess, PrivateAction } from "./hubPrivate";
import { invokeHost } from "./platform";
import { type SavedHubHost } from "./hubDeviceStore";
import { NativeViewerClient } from "./nativeViewerClient";
import type { PresenceResult, TransportState } from "./types";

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
export function nativeHubPrivate(hub_url: string, action?: PrivateAction): Promise<PrivateAccess> {
  return command("hub_client_private", { hub_url, ...action });
}
export function nativeHubPresence(hub_url: string, host_ids: string[]): Promise<PresenceResult> {
  return command("hub_client_presence", { hub_url, host_ids });
}

export class NativeHubClient extends NativeViewerClient {
  static async connect(hub_url: string, host: SavedHubHost, signal?: AbortSignal): Promise<NativeHubClient> {
    if (signal?.aborted) throw new Error("Machine disconnected");
    const descriptor = await command<Descriptor>("hub_client_open", { hub_url, host_id: host.host_id, host_public_key: host.host_public_key });
    const client = new NativeHubClient(descriptor.endpoint, descriptor.connection_id, "hub_client", descriptor.transport ?? { kind: "relay" });
    if (signal?.aborted) { client.close(); throw new Error("Machine disconnected"); }
    return client;
  }
}
