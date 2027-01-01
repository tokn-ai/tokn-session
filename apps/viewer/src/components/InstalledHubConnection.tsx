import { PrivateDevicePanel } from "./PrivateDevicePanel";
import type { PrivateAccess, PrivateRoster } from "../lib/hubPrivate";
import { useEffect, useRef, useState } from "react";
import { RemoteClient, selectMachine, type ConnectionState } from "../lib/transport";
import { RemoteConnection } from "./RemoteConnection";
import { ViewerPage } from "../pages/ViewerPage";

interface Selection {
  host_id: string;
  connection_id: string;
}
interface LocalStatus {
  selected: Selection | null;
  roster: PrivateRoster | null;
  hub_url: string;
}

/** Onboarding is served only by the installed local client, never the Hub. */
export function InstalledHubConnection({ initial_token }: { initial_token?: string }) {
  const [roster, setRoster] = useState<PrivateRoster | null>();
  const [hub_url, setHubUrl] = useState("");
  const [loaded, setLoaded] = useState(false);
  const [busy, setBusy] = useState(false);
  const [action_error, setError] = useState<string>();
  const [refresh_error, setRefreshError] = useState<string>();
  const error = action_error ?? refresh_error;
  const [active, setActive] = useState<Selection>();
  const [connection_state, setConnectionState] = useState<ConnectionState>("connecting");
  const operation = useRef<AbortController>(undefined);

  async function request<T>(command: string, signal: AbortSignal, body?: object): Promise<T> {
    const response = await fetch(`/api/local/${command}`, {
      method: body === undefined ? "GET" : "POST",
      headers: {
        Authorization: `Bearer ${initial_token ?? ""}`,
        ...(body === undefined ? {} : { "Content-Type": "application/json" }),
      },
      body: body === undefined ? undefined : JSON.stringify(body),
      signal,
      credentials: "omit",
      cache: "no-store",
      redirect: "error",
    });
    if (!response.ok) {
      const result: { error?: string } = await response.json().catch(() => ({}));
      throw new Error(result.error ?? `Local client request failed (${response.status})`);
    }
    return response.status === 204 ? undefined as T : response.json() as Promise<T>;
  }

  async function openHost(selected: Selection, signal: AbortSignal) {
    const endpoint = `${window.location.origin}/connections/${encodeURIComponent(selected.connection_id)}`;
    const next = await RemoteClient.connect(endpoint, initial_token ?? "", signal);
    if (signal.aborted) { next.close(); return; }
    next.setStateListener(setConnectionState);
    selectMachine(next);
    setActive(selected);
  }

  useEffect(() => {
    if (!initial_token) return;
    const controller = new AbortController();
    operation.current = controller;
    setBusy(true);
    void request<LocalStatus>("status", controller.signal).then(async (status) => {
      if (controller.signal.aborted) return;
      setRoster(status.roster);
      setHubUrl(status.hub_url);
      setLoaded(true);
      if (status.selected) await openHost(status.selected, controller.signal);
    }).catch((failure: unknown) => {
      if (!controller.signal.aborted) setError(failure instanceof Error ? failure.message : String(failure));
    }).finally(() => { if (!controller.signal.aborted) setBusy(false); });
    return () => {
      controller.abort();
      operation.current?.abort();
      selectMachine();
    };
  // The token identifies one local client lifetime. It never enters persistent browser storage.
  }, [initial_token]);

  useEffect(() => {
    if (roster === undefined || busy) return;
    const controller = new AbortController();
    let pending = false;
    async function refresh() {
      if (pending || document.hidden) return;
      pending = true;
      try {
        const next = await request<LocalStatus>("status", controller.signal);
        if (controller.signal.aborted) return;
        setRefreshError(undefined);
        setRoster(next.roster ?? null);
        if (active && next.selected?.connection_id !== active.connection_id) { selectMachine(); setActive(undefined); }
      } catch (failure) {
        if (!controller.signal.aborted) setRefreshError(failure instanceof Error ? failure.message : String(failure));
      } finally { pending = false; }
    }
    const timer = window.setInterval(refresh, 15_000);
    window.addEventListener("focus", refresh);
    document.addEventListener("visibilitychange", refresh);
    return () => {
      controller.abort();
      window.clearInterval(timer);
      window.removeEventListener("focus", refresh);
      document.removeEventListener("visibilitychange", refresh);
    };
  }, [roster !== undefined, active, busy]);

  async function action(run: (signal: AbortSignal) => Promise<void>) {
    operation.current?.abort();
    const controller = new AbortController();
    operation.current = controller;
    setBusy(true);
    setError(undefined);
    setRefreshError(undefined);
    try { await run(controller.signal); }
    catch (failure) {
      if (!controller.signal.aborted) setError(failure instanceof Error ? failure.message : String(failure));
    } finally { if (!controller.signal.aborted) setBusy(false); }
  }

  async function selectHost(host_id: string, signal: AbortSignal) {
    const { selected } = await request<{ selected: Selection }>("select", signal, { host_id });
    await openHost(selected, signal);
  }

  async function changeHost(signal: AbortSignal) {
    selectMachine();
    setActive(undefined);
    setConnectionState("connecting");
    await request("disconnect", signal, {});
  }

  if (!initial_token) return <main className="machine-connect"><section>
    <h1>Your machines</h1>
    <p>Open the connection link printed by your local Tokn client to continue.</p>
    <p className="machine-hint">The link keeps access to this local client in your tab’s memory.</p>
  </section></main>;

  if (active) return <ViewerPage key={active.connection_id} remote machine_label={`Encrypted host · ${active.host_id}`}
    machine_key={active.connection_id} connection={
    <RemoteConnection name={`Encrypted host · ${active.host_id}`} state={connection_state}>
      <button disabled={busy} onClick={() => { void action(changeHost); }}>Change machine</button>
    </RemoteConnection>
  } />;

  return <main className="hub-home"><div className="hub-content">
    <header className="hub-header"><div>
      <p className="hub-eyebrow">Tokn · local client</p>
      <h1>Your machines</h1>
      <p>{hub_url ? `Connected through ${hub_url}` : "Connect to your machines through your Hub."}</p>
    </div></header>
    {error && <p className="hub-error" role="alert">{error}</p>}
    {!loaded && <p role="status">{busy ? "Loading machines…" : "Could not load your machines. Reopen the connection link to retry."}</p>}
    {roster !== undefined && <>
      <PrivateDevicePanel native roster={roster} busy={busy} on_change={(change) => void action(async (signal) => {
        const access = await request<PrivateAccess>("private", signal, change);
        if (!signal.aborted) setRoster(access.roster);
      })} />
      {roster && (roster.machines.length ? <ul className="hub-hosts" aria-label="Machines">
        {roster.machines.map((host) => <li className="hub-host" key={host.host_id}>
          <div className="hub-host-details"><h2>{host.name}</h2><code>{host.machine_address}</code></div>
          <button disabled={busy} onClick={() => void action((signal) => selectHost(host.host_id, signal))}>Open {host.name}</button>
        </li>)}
      </ul> : <p>No machines enrolled yet.</p>)}
    </>}
  </div></main>;
}
