import { useEffect, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { hubErrorMessage } from "../lib/hub";
import { openHubAccess, type HubAccessService } from "../lib/hubAccess";
import { canonicalHubUrl, hubHostLabel as hostLabel, machineReference, type SavedHubHost } from "../lib/hubDeviceStore";
import { deselectMachine, selectMachine, type ConnectionState, type ViewerClient } from "../lib/transport";
import type { HubMachineSelection, TransportState } from "../lib/types";
import { ViewerPage } from "../pages/ViewerPage";
import { RemoteConnection } from "./RemoteConnection";
import { HostSetup } from "./HostSetup";
import { HubMachineGallery } from "./HubMachineGallery";
import { HubPageLink } from "./HubNavigation";
import { PrivateDevicePanel } from "./PrivateDevicePanel";
import { signInToPrivateHub, type PrivateAction, type PrivateRoster } from "../lib/hubPrivate";
import { HubConnectPanel } from "./HubConnectPanel";
import { ConnectionIcon, ServerIcon } from "./Icons";
import { SettingsEntry } from "./SettingsEntry";
import "./HubAccess.css";
import { viewerCapabilities } from "../lib/platform";

type Operation = "owner_login" | "pairing_device" | "forgetting_device" | "loading_hub" | "opening_machine";
const OPERATION_LABELS: Record<Operation, string> = {
  owner_login: "Waiting for Hub passkey…",
  pairing_device: "Pairing this device…", forgetting_device: "Removing this device…",
  loading_hub: "Loading saved machines…", opening_machine: "Connecting to machine…",
};
function validHubUrl(value: string): string | undefined {
  try { return canonicalHubUrl(value); } catch { return undefined; }
}

export interface HubAccessProps {
  visible?: boolean;
  browser_view?: { host_id: string | null; on_change: (host_id: string | null) => void; open_request?: { host_id: string } };
  initial_hub_url?: string;
  startup_host_id?: string | null;
  on_local?: () => void;
  local_error?: string;
  desktop_machines?: (before_open: () => void) => ReactNode;
  on_machine_open?: (selection: HubMachineSelection) => void;
  on_hub_ready?: (hub_url: string) => void;
  known_hub_urls?: string[];
}

export function HubAccess({ visible = true, browser_view, initial_hub_url = window.location.origin, startup_host_id, on_local, local_error, desktop_machines, on_machine_open, on_hub_ready, known_hub_urls = [] }: HubAccessProps) {
  const [draft_hub_url, setDraftHubUrl] = useState(initial_hub_url);
  const [service, setService] = useState<HubAccessService>();
  const [private_roster, setPrivateRoster] = useState<PrivateRoster | null>();
  const [editing_hub, setEditingHub] = useState(false);
  const [active, setActive] = useState<{ host: SavedHubHost; client: ViewerClient }>();
  const [pin_verified, setPinVerified] = useState(false);
  const [local_view_id, setLocalViewId] = useState<string | null>(null);
  const current_view_id = browser_view ? browser_view.host_id : local_view_id;
  const showHost = browser_view?.on_change ?? setLocalViewId;
  const [connection_state, setConnectionState] = useState<ConnectionState>("connecting");
  const [transport, setTransport] = useState<TransportState>({ kind: "relay" });
  const [pending, setPending] = useState<{ kind: Operation; host_id?: string } | undefined>(() =>
    !viewerCapabilities().native_hub || validHubUrl(initial_hub_url) ? { kind: "loading_hub" } : undefined);
  const [action_error, setError] = useState<string>();
  const [refresh_error, setRefreshError] = useState<string>();
  const error = action_error ?? refresh_error;
  const [notice, setNotice] = useState<string>();
  const operation = useRef<AbortController>(undefined);
  const lifetime = useRef(0);
  const service_ref = useRef<HubAccessService>(undefined);
  const active_client = useRef<ViewerClient>(undefined);
  const startup = useRef({ hub_url: initial_hub_url, host_id: startup_host_id });
  const requested_host = useRef(startup_host_id);
  const callbacks = useRef({ on_machine_open, on_hub_ready });
  callbacks.current = { on_machine_open, on_hub_ready };
  const busy = !!pending;
  const capabilities = viewerCapabilities();
  const native = capabilities.native_hub;
  const desktop = capabilities.local_machine;
  const known_hubs = [...new Set([initial_hub_url, ...known_hub_urls, ...(service ? [service.hub_url] : [])].flatMap((url) => {
    const canonical = validHubUrl(url); return canonical ? [canonical] : [];
  }))];

  const viewer_requested = visible && !!active && (native || active.host.host_id === current_view_id);
  const viewer_visible = viewer_requested && (native || pin_verified);
  const gallery_visible = visible && !viewer_requested;

  function releaseHost() {
    const owned = active_client.current;
    active_client.current = undefined;
    if (owned) deselectMachine(owned);
    setActive(undefined);
  }

  function canResume(host: SavedHubHost) {
    return !native && active?.client === active_client.current && active?.host.host_id === host.host_id
      && active.host.host_public_key === host.host_public_key;
  }

  async function openHost(current: HubAccessService, host: SavedHubHost, signal: AbortSignal) {
    if (signal.aborted) return;
    releaseHost();
    setConnectionState("connecting"); setTransport({ kind: "relay" });
    const client = await current.connect(host, signal);
    if (signal.aborted) { client.close(); return; }
    let saved: SavedHubHost[];
    try { saved = (await current.status()).hosts; }
    catch (error) { client.close(); throw error; }
    if (signal.aborted) { client.close(); return; }
    const saved_host = saved.find((entry) => entry.host_id === host.host_id);
    if (saved_host?.host_public_key !== host.host_public_key) {
      client.close();
      throw new Error("Machine access changed. Choose a machine to continue.");
    }
    active_client.current = client;
    setPinVerified(true);
    client.onClose(() => {
      if (active_client.current !== client) return;
      active_client.current = undefined;
      setActive(undefined);
      // The closing client can be in the middle of handing selection to its successor.
      queueMicrotask(() => deselectMachine(client));
    });
    client.setStateListener((state) => { if (active_client.current === client) setConnectionState(state); });
    client.setTransportListener?.((next) => { if (active_client.current === client) setTransport(next); });
    // Navigation can synchronously commit through the browser history store.
    // Retire this completed gesture before its own route change is observed.
    if (operation.current?.signal === signal) {
      operation.current = undefined;
      setPending(undefined);
    }
    selectMachine(client); setActive({ host: saved_host, client });
    if (!native) showHost(host.host_id);
    callbacks.current.on_machine_open?.({ kind: "hub", hub_url: current.hub_url, host_id: host.host_id });
  }
  async function loadService(url: string, signal: AbortSignal, requested_host_id: string | null | undefined) {
    requested_host.current = requested_host_id;
    setEditingHub(false);
    releaseHost();
    service_ref.current?.dispose(); service_ref.current = undefined;
    setService(undefined); setPrivateRoster(undefined);
    const next = await openHubAccess(url);
    if (signal.aborted) { next.dispose(); return; }
    let status: Awaited<ReturnType<HubAccessService["status"]>>;
    let roster: PrivateRoster | null;
    try {
      ({ roster } = await next.privateAccess(signal));
      status = await next.status();
    }
    catch (error) { next.dispose(); throw error; }
    if (signal.aborted) { next.dispose(); return; }
    setPrivateRoster(roster);
    service_ref.current = next; setService(next); setDraftHubUrl(next.hub_url); setEditingHub(false);
    callbacks.current.on_hub_ready?.(next.hub_url);
    const selected_id = requested_host_id === undefined ? status.selected_host_id : requested_host_id;
    const selected = status.hosts.find((host) => host.host_id === selected_id);
    if (selected && native) { setPending({ kind: "opening_machine", host_id: selected.host_id }); await openHost(next, selected, signal); }
    else if (roster && requested_host_id && !selected) setNotice("The selected machine is no longer available. Choose another machine.");
  }
  async function updateDevice(current: HubAccessService, signal: AbortSignal, action?: PrivateAction) {
    const access = await current.privateAccess(signal, action);
    if (signal.aborted || current !== service_ref.current) return;
    const next = access.roster;
    if (active && !next?.machines.some((machine) =>
      machine.host_id === active.host.host_id && machine.host_public_key === active.host.host_public_key)) {
      releaseHost();
    }
    setPrivateRoster(next);
    setRefreshError(undefined);
    if (next === null && private_roster && !action) setNotice("This device no longer has access to the Hub.");
    if (next && !private_roster) setNotice(undefined);
    return next;
  }

  async function signInOwner(current: HubAccessService, signal: AbortSignal) {
    await signInToPrivateHub(signal);
    const roster = await updateDevice(current, signal);
    if (signal.aborted) return;
    if (!roster) throw new Error("The Hub could not remember this browser. Allow cookies and try again.");
    if (roster.machines.length !== 1) return;
    const [host] = roster.machines;
    const { machines } = await current.presence([host.host_id], signal);
    if (signal.aborted || !machines.some((entry) => entry.host_id === host.host_id && entry.online)) return;
    setPending({ kind: "opening_machine", host_id: host.host_id });
    await openHost(current, host, signal);
  }

  // An explicit Open in administration is consumed once. Browser history
  // never replays it, and a stale administration row cannot bypass revocation.
  const open_request = browser_view?.open_request;
  const handled = useRef<typeof open_request>(undefined);
  useEffect(() => {
    if (!service || !visible || busy || !open_request || handled.current === open_request) return;
    handled.current = open_request;
    const { host_id } = open_request;
    void action("opening_machine", async (signal) => {
      const roster = await updateDevice(service, signal);
      if (signal.aborted) return;
      const host = roster?.machines.find((item) => item.host_id === host_id);
      if (!host) throw new Error("This machine is no longer available to this browser.");
      if (canResume(host)) { showHost(host_id); return; }
      await openHost(service, host, signal);
    }, host_id);
  }, [open_request, busy, visible, service]);

  const was_visible = useRef(visible);
  useEffect(() => {
    const returning = visible && !was_visible.current;
    was_visible.current = visible;
    if (!service || !visible || busy) return;
    const controller = new AbortController();
    let refreshing = false;
    const refresh = async () => {
      if (refreshing || operation.current || document.hidden) return;
      refreshing = true;
      try { await updateDevice(service, controller.signal); }
      catch (failure) { if (!controller.signal.aborted) setRefreshError(hubErrorMessage(failure)); }
      finally { refreshing = false; }
    };
    // Also refresh on return from administration in the same document.
    if (returning) void refresh();
    const timer = window.setInterval(refresh, 15_000);
    window.addEventListener("focus", refresh);
    document.addEventListener("visibilitychange", refresh);
    return () => {
      controller.abort(); clearInterval(timer);
      window.removeEventListener("focus", refresh);
      document.removeEventListener("visibilitychange", refresh);
    };
  }, [private_roster?.device_id, service, visible, busy, active]);

  async function action(kind: Operation, run: (signal: AbortSignal) => Promise<void>, host_id?: string) {
    operation.current?.abort();
    const controller = new AbortController(); operation.current = controller;
    setPending({ kind, host_id }); setError(undefined); setRefreshError(undefined); setNotice(undefined);
    try { await run(controller.signal); }
    catch (failure) { if (!controller.signal.aborted) setError(hubErrorMessage(failure)); }
    finally { if (operation.current === controller) { operation.current = undefined; setPending(undefined); } }
  }
  function cancel() {
    operation.current?.abort(); operation.current = undefined; setPending(undefined);
    setNotice(service_ref.current ? "Connection canceled. Choose a machine or try again when you are ready." : undefined);
  }
  useEffect(() => {
    const generation = ++lifetime.current;
    const { hub_url, host_id } = startup.current;
    if (!native || validHubUrl(hub_url)) void action("loading_hub", (signal) => loadService(hub_url, signal, host_id));
    return () => {
      const owned_client = active_client.current;
      operation.current?.abort(); active_client.current = undefined;
      queueMicrotask(() => {
        if (lifetime.current === generation) {
          if (owned_client) deselectMachine(owned_client);
          service_ref.current?.dispose(); service_ref.current = undefined;
        }
      });
    };
  // Startup props describe this mounted picker. Preference writes must not reopen it.
  }, []);

  useEffect(() => {
    if (native) return;
    const lock = () => {
      operation.current?.abort(); operation.current = undefined;
      releaseHost();
      service_ref.current?.dispose(); service_ref.current = undefined;
      setService(undefined); setPending(undefined);
    };
    const restore = (event: PageTransitionEvent) => { if (event.persisted) window.location.reload(); };
    window.addEventListener("pagehide", lock);
    window.addEventListener("pageshow", restore);
    return () => {
      window.removeEventListener("pagehide", lock);
      window.removeEventListener("pageshow", restore);
    };
  }, []);

  // Revalidate the saved pin locally before showing a parked workspace, including
  // history navigation. The active directory can change while the view is hidden.
  useLayoutEffect(() => {
    if (native || !active || !service) return;
    if (!viewer_requested) { setPinVerified(false); return; }
    if (pin_verified) return;
    if (!canResume(active.host)) { releaseHost(); return; }
    let current = true;
    void service.status().then((status) => {
      if (!current || active_client.current !== active.client) return;
      const saved = status.hosts.find((entry) => entry.host_id === active.host.host_id);
      if (saved?.host_public_key === active.host.host_public_key && canResume(saved)) {
        setPinVerified(true);
      } else {
        releaseHost();
        setNotice("Machine access changed. Choose a machine to continue.");
      }
    }).catch((error) => {
      if (!current || active_client.current !== active.client) return;
      releaseHost();
      setError(hubErrorMessage(error));
    });
    return () => { current = false; };
  }, [native, active, service, viewer_requested, pin_verified]);

  useLayoutEffect(() => {
    if (native) return;
    // Leaving the page cancels a user gesture. The Hub itself can finish starting
    // and an already submitted forget operation still updates the saved list.
    if (operation.current && pending?.kind !== "loading_hub" && pending?.kind !== "forgetting_device") {
      cancel();
    }
  }, [visible, browser_view?.host_id]);

  function changeHost() {
    operation.current?.abort(); operation.current = undefined;
    releaseHost(); setConnectionState("connecting"); setPending(undefined); setError(undefined); setNotice(undefined);
  }
  const progress = pending && <div className="hub-progress" role="status"><span>{OPERATION_LABELS[pending.kind]}</span>
    {pending.kind !== "forgetting_device" && pending.kind !== "pairing_device" && <button type="button" onClick={cancel}>Cancel</button>}</div>;
  const viewer = active && <ViewerPage visible={viewer_visible} key={`${service?.hub_url}/${active.host.host_id}`} remote
    machine_label={hostLabel(active.host)} machine_key={`${service?.hub_url}/${active.host.host_id}`} connection={viewer_visible &&
    <RemoteConnection name={hostLabel(active.host)} hub_url={service?.hub_url} encrypted state={connection_state} transport={transport}>
      <div className="connection-primary-actions"><button className="connection-panel__primary" onClick={() => {
        if (native) changeHost(); else showHost(null);
      }}>Machines</button></div>
      <div className="connection-secondary-settings">
        {progress}{notice && <p role="status">{notice}</p>}{error && <p className="hub-error" role="alert">{error}</p>}
        {!native && <button type="button" onClick={() => { changeHost(); showHost(null); }}>Disconnect machine</button>}
        <details><summary>Machine identity</summary><code className="hub-machine-reference">{machineReference(active.host)}</code></details>
      </div>
    </RemoteConnection>
  } />;

  const loading_hub = pending?.kind === "loading_hub";
  const hub_error = !service && !!error && !editing_hub;
  if (native && active) return viewer;
  return <>{viewer}{viewer_requested && !viewer_visible && <main className="hub-home"><p role="status">Checking saved machine…</p></main>}
    <main className="hub-home hub-access" hidden={!gallery_visible} inert={!gallery_visible}><div className="hub-content">
    <header className="hub-header"><div className="hub-app-title"><span className="hub-app-mark"><ServerIcon /></span><div><span className="hub-app-brand">Tokn Sessions</span><h1>Machines</h1></div></div>
      <div className="hub-actions">{gallery_visible && <SettingsEntry />}</div>
    </header>
    {desktop && <section className="hub-this-machine" aria-labelledby="this-machine-title">
      <div><h2 id="this-machine-title">This machine</h2><p>Open sessions saved on this computer.</p>{local_error && <p className="hub-error" role="alert">{local_error}</p>}</div>
      <div className="hub-this-machine-actions"><button aria-label="Open This machine" disabled={!on_local} onClick={() => { changeHost(); on_local?.(); }}>{local_error ? "Retry" : "Open"}</button>
      <HostSetup /></div>
    </section>}
    {desktop && desktop_machines?.(changeHost)}
    {native && known_hubs.length > 0 && <nav className="hub-known-hubs" aria-label="Saved Hubs"><span className="hub-field-label">Remote machines through</span>
      {known_hubs.map((url) => <button key={url} aria-pressed={service?.hub_url === url} disabled={busy} onClick={() => { changeHost(); setDraftHubUrl(url); void action("loading_hub", (signal) => loadService(url, signal, null)); }}>{url}</button>)}
    </nav>}
    {service && <section className="hub-origin" aria-label="Current Hub"><div><ConnectionIcon /><strong>{service.hub_url}</strong></div>
      {native && <button disabled={busy} onClick={() => { setDraftHubUrl(service.hub_url); setEditingHub((value) => !value); }}>Change Hub</button>}</section>}
    {(!service || editing_hub) && <HubConnectPanel state={loading_hub ? "connecting" : hub_error ? "error" : "form"}
      hub_url={draft_hub_url} busy={busy} error={error} on_url_change={setDraftHubUrl}
      on_connect={() => { changeHost(); void action("loading_hub", (signal) => loadService(draft_hub_url, signal, null)); }}
      on_retry={() => { void action("loading_hub", (signal) => loadService(draft_hub_url, signal, requested_host.current)); }}
      on_edit={() => { setEditingHub(true); setError(undefined); }}
      on_cancel={loading_hub ? cancel : service ? () => setEditingHub(false) : undefined} />}
    {!loading_hub && progress}
    {error && !hub_error && <p className="hub-error hub-feedback" role="alert">{error}</p>}
    {notice && <p className="hub-feedback" role="status">{notice}</p>}
    {service && private_roster !== undefined && <PrivateDevicePanel key={private_roster?.device_id ?? service.hub_url}
      on_passkey={native ? undefined : () => void action("owner_login", (signal) => signInOwner(service, signal))}
      roster={private_roster} busy={busy} native={native} on_change={(change) => {
        void action("forget" in change ? "forgetting_device" : "pairing_device",
          async (signal) => { await updateDevice(service, signal, change); });
      }} />}
    {service && private_roster && <HubMachineGallery key={service.hub_url} visible={gallery_visible}
      resumable_host_id={active && canResume(active.host) ? active.host.host_id : undefined} service={service} hosts={private_roster.machines} busy={busy}
      opening_host_id={pending?.kind === "opening_machine" ? pending.host_id : undefined}
      on_open={(host) => {
        if (canResume(host)) { showHost(host.host_id); return; }
        void action("opening_machine", (signal) => openHost(service, host, signal), host.host_id); }} />}
    {!native && <footer className="hub-app-footer"><HubPageLink href="/admin">Hub administration</HubPageLink></footer>}
  </div></main></>;
}
