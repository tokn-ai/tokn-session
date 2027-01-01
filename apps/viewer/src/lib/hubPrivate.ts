import { HubClient, HubError } from "./hub";
import { isHostId } from "./hubAddress";
import { validateHost, validMachineName, type SavedHubHost } from "./hubDeviceStore";

export interface PrivateRoster {
  device_id: string;
  device_name: string;
  machines: SavedHubHost[];
}
export interface PrivateAccess {
  roster: PrivateRoster | null;
}
export type PrivateAction = { name: string; code: string } | { forget: true };

export async function signInToPrivateHub(signal: AbortSignal) {
  signal.throwIfAborted();
  const client = new HubClient();
  const abort = () => client.close();
  signal.addEventListener("abort", abort, { once: true });
  try { await client.signInToMachines(); }
  finally { signal.removeEventListener("abort", abort); client.close(); }
}

export function validateRoster(roster: PrivateRoster): PrivateRoster {
  const invalid = new Error("The Hub returned an invalid private directory.");
  if (!isHostId(roster?.device_id) || !validMachineName(roster.device_name)
    || !Array.isArray(roster.machines) || roster.machines.length > 64) throw invalid;
  const ids = new Set<string>(), names = new Set<string>();
  const machines = roster.machines.map((machine) => {
    const host = validateHost(machine);
    if (!host.name || !host.machine_address
      || ids.has(host.host_id) || names.has(host.machine_address)) throw invalid;
    ids.add(host.host_id); names.add(host.machine_address);
    return host;
  });
  return { device_id: roster.device_id, device_name: roster.device_name, machines };
}

// The credential is an HttpOnly cookie. Each document registers its own
// short-lived Noise key and keeps only the machine pins in IndexedDB.
export async function browserPrivateAccess(hub_url: string, public_key: string, signal: AbortSignal, action?: PrivateAction): Promise<PrivateAccess> {
  if (hub_url !== window.location.origin) throw new Error("Open the private Hub in its own browser tab.");
  const client = new HubClient();
  const abort = () => client.close();
  signal.throwIfAborted();
  signal.addEventListener("abort", abort, { once: true });
  const untrusted = { roster: null };
  try {
    if (action && "forget" in action) {
      await client.request("private/browser/forget", "POST", {});
      return untrusted;
    }
    const roster = await client.request<PrivateRoster>("private/browser", "POST", { public_key, ...action });
    return { roster };
  } catch (error) {
    if (!action && error instanceof HubError && error.status === 401) return untrusted;
    throw error;
  } finally {
    signal.removeEventListener("abort", abort);
    client.close();
  }
}
