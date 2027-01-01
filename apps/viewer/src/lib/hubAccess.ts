import { browserPrivateAccess, validateRoster, type PrivateAccess, type PrivateAction, type PrivateRoster } from "./hubPrivate";
import { loadHubCrypto } from "./hubCrypto";
import { HubDeviceStore, canonicalHubUrl, type SavedHubHost } from "./hubDeviceStore";
import { EncryptedHubClient } from "./hubEncryptedClient";
import { NativeHubClient, nativeHubPrivate, nativeHubStatus, nativeHubPresence } from "./hubNativeClient";
import type { ViewerClient } from "./transport";
import { viewerCapabilities } from "./platform";
import type { PresenceResult } from "./types";
import { loadBrowserPresence, validatePresenceIds, validatePresenceResult } from "./hubPresence";

interface HubStatus {
  hosts: SavedHubHost[];
  selected_host_id: string | null;
}

export interface HubAccessService {
  readonly hub_url: string;
  dispose(): void;
  privateAccess(signal: AbortSignal, action?: PrivateAction): Promise<PrivateAccess>;
  status(): Promise<HubStatus>;
  connect(host: SavedHubHost, signal: AbortSignal): Promise<ViewerClient>;
  presence(host_ids: string[], signal: AbortSignal): Promise<PresenceResult>;
}

function containsPin(hosts: SavedHubHost[], host: SavedHubHost): boolean {
  return hosts.some((entry) => entry.host_id === host.host_id && entry.host_public_key === host.host_public_key);
}

/** Only a current grant and a matching saved key make a machine available. */
export async function openHubAccess(url: string): Promise<HubAccessService> {
  const hub_url = canonicalHubUrl(url);
  const crypto = viewerCapabilities().native_hub ? undefined : await loadHubCrypto();
  const store = crypto && await HubDeviceStore.open(hub_url, crypto);
  let directory: PrivateRoster | null = null;
  let revision = 0;
  let disposed = false;

  function checkActive(signal?: AbortSignal) {
    if (disposed || signal?.aborted) throw new Error("Machine disconnected");
  }

  async function status(): Promise<HubStatus> {
    checkActive();
    if (store) await store.refresh();
    const saved = store ?? await nativeHubStatus(hub_url);
    checkActive();
    const hosts = directory?.machines ?? [];
    const pins = saved.hosts;
    if (!hosts.every((host) => containsPin(pins, host))) throw new Error("A machine no longer matches its saved encryption key.");
    return { hosts, selected_host_id: saved.selected_host_id };
  }

  return {
    hub_url,
    status,
    dispose() {
      disposed = true;
      directory = null;
      store?.dispose();
    },
    async privateAccess(signal, action) {
      checkActive(signal);
      const request = ++revision;
      const next = store
        ? await browserPrivateAccess(hub_url, store.identity.public_key(), signal, action)
        : await nativeHubPrivate(hub_url, action);
      checkActive(signal);
      if (request !== revision) throw new Error("The Hub directory changed.");
      const roster = next.roster === null ? null : validateRoster(next.roster);
      if (store && roster) await store.pinDirectory(roster.machines);
      checkActive(signal);
      if (request !== revision) throw new Error("The Hub directory changed.");
      directory = roster;
      return { roster };
    },
    async connect(host, signal) {
      checkActive(signal);
      const verify = () => {
        checkActive(signal);
        if (!directory || !containsPin(directory.machines, host)) throw new Error("This machine is unavailable to this device.");
      };
      verify();
      await status();
      verify();
      const client = store && crypto
        ? await EncryptedHubClient.connect(hub_url, host, store.identity, crypto, signal)
        : await NativeHubClient.connect(hub_url, host, signal);
      try {
        verify();
        if (store) await store.selectHost(host.host_id);
        verify();
        return client;
      } catch (error) { client.close(); throw error; }
    },
    async presence(host_ids, signal) {
      checkActive(signal);
      if (store) return loadBrowserPresence(hub_url, host_ids, signal);
      validatePresenceIds(host_ids);
      const result = await nativeHubPresence(hub_url, host_ids);
      checkActive(signal);
      return validatePresenceResult(result, host_ids);
    },
  };
}
