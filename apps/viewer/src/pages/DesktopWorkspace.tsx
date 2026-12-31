import { useEffect, useRef, useState } from "react";
import { LocalHostProvider } from "../components/LocalHostProvider";
import { NativeDevicePreferencesProvider } from "../components/NativeDevicePreferencesProvider";
import { HubAccess } from "../components/HubAccess";
import { NativeHubAccountEntry } from "../components/NativeHubAccountEntry";
import { RemoteConnection } from "../components/RemoteConnection";
import { SshLoginPrompt } from "../components/SshLoginPrompt";
import { WslMachines } from "../components/WslMachines";
import { SshMachines } from "../components/SshMachines";
import { hubErrorMessage } from "../lib/hub";
import { forgetSshAlias, preferredHub, rememberHub, rememberMachine, useMachinePreferences } from "../lib/machinePreferences";
import { nativeMachineName, nativeMachineTransport, openMachineViewer, type SshPrompt } from "../lib/machineViewer";
import { initializeLocalViewer } from "../lib/tauri";
import { deselectMachine, selectMachine, type ConnectionState, type ViewerClient } from "../lib/transport";
import type { HubMachineSelection, NativeMachineSelection } from "../lib/types";
import { useNativeHubAccount } from "../lib/useNativeHubAccount";
import { ViewerPage } from "./ViewerPage";
import { SessionDraftsProvider } from "../components/SessionDraftsProvider";

type WorkspaceView = { kind: "machines"; hub_url: string; startup_host_id: string | null }
  | { kind: "opening_local" } | { kind: "local" }
  | { kind: "opening_native"; machine: NativeMachineSelection }
  | { kind: "native"; machine: NativeMachineSelection; client: ViewerClient };

export function DesktopWorkspace() {
  const [drafts_enabled, setDraftsEnabled] = useState(false);
  return <NativeDevicePreferencesProvider><LocalHostProvider>
    <SessionDraftsProvider enabled={drafts_enabled}>
      <DesktopWorkspaceContent on_local_ready={() => setDraftsEnabled(true)} />
    </SessionDraftsProvider>
  </LocalHostProvider></NativeDevicePreferencesProvider>;
}

function DesktopWorkspaceContent({ on_local_ready }: { on_local_ready: () => void }) {
  const preferences = useMachinePreferences();
  const preferences_ref = useRef(preferences);
  preferences_ref.current = preferences;
  const [view, setView] = useState<WorkspaceView>(() => {
    const selected = preferences.selected_machine;
    if (selected?.kind === "local") return { kind: "opening_local" };
    if (selected?.kind === "ssh" || selected?.kind === "wsl") return { kind: "opening_native", machine: selected };
    return { kind: "machines", hub_url: preferredHub(preferences), startup_host_id: selected?.host_id ?? null };
  });
  const [local_error, setLocalError] = useState<string>();
  const [native_transport, setNativeTransport] = useState<NativeMachineSelection["kind"] | null>();
  const [native_error, setNativeError] = useState<string>();
  const [ssh_retry_alias, setSshRetryAlias] = useState<string>();
  const [native_state, setNativeState] = useState<ConnectionState>("connecting");
  const [ssh_prompt, setSshPrompt] = useState<SshPrompt>();
  const active_native = useRef<ViewerClient>(undefined);
  const opening = view.kind === "opening_native" ? view.machine : undefined;
  const [hub_url, setHubUrl] = useState<string>();
  const account = useNativeHubAccount(view.kind === "machines" ? hub_url : undefined);

  function showMachines() {
    active_native.current = undefined;
    selectMachine();
    setSshPrompt(undefined);
    setHubUrl(undefined);
    setView({ kind: "machines", hub_url: preferredHub(preferences_ref.current), startup_host_id: null });
  }
  function openLocal() {
    selectMachine();
    setLocalError(undefined);
    setView({ kind: "opening_local" });
  }
  function openNative(machine: NativeMachineSelection) {
    active_native.current = undefined;
    selectMachine();
    setSshPrompt(undefined);
    setNativeError(undefined);
    setSshRetryAlias(machine.kind === "ssh" ? machine.alias : undefined);
    setNativeState("connecting");
    setView({ kind: "opening_native", machine });
  }
  function rememberRemote(selection: HubMachineSelection) {
    setLocalError(undefined);
    rememberMachine(preferences_ref.current, selection);
  }

  useEffect(() => {
    let current = true;
    void nativeMachineTransport().then((transport) => {
      if (current) setNativeTransport(transport);
    }).catch(() => { if (current) setNativeTransport(null); });
    return () => { current = false; };
  }, []);

  useEffect(() => {
    if (view.kind !== "opening_local") return;
    let canceled = false;
    void initializeLocalViewer().then(() => {
      if (canceled) return;
      on_local_ready();
      rememberMachine(preferences_ref.current, { kind: "local" });
      setView({ kind: "local" });
    }).catch((error: unknown) => {
      if (canceled) return;
      setLocalError(hubErrorMessage(error));
      showMachines();
    });
    return () => { canceled = true; };
  }, [view.kind]);

  useEffect(() => {
    if (!opening || native_transport === undefined) return;
    if (native_transport !== opening.kind) { showMachines(); return; }
    const controller = new AbortController();
    const { signal } = controller;
    void Promise.resolve().then(async () => {
      if (signal.aborted) return;
      const client = await openMachineViewer(opening, signal, setSshPrompt);
      if (signal.aborted) { client.close(); return; }
      active_native.current = client;
      setSshPrompt(undefined);
      client.setStateListener((state) => { if (active_native.current === client) setNativeState(state); });
      client.onClose(() => {
        if (active_native.current !== client) return;
        active_native.current = undefined;
        queueMicrotask(() => deselectMachine(client));
        setNativeError(`The ${opening.kind.toUpperCase()} connection closed.`);
        if (opening.kind === "ssh") setSshRetryAlias(opening.alias);
        setView({ kind: "machines", hub_url: preferredHub(preferences_ref.current), startup_host_id: null });
      });
      rememberMachine(preferences_ref.current, opening);
      selectMachine(client);
      setView({ kind: "native", machine: opening, client });
    }).catch((error: unknown) => {
      if (signal.aborted) return;
      setNativeError(hubErrorMessage(error));
      if (opening.kind === "ssh") setSshRetryAlias(opening.alias);
      showMachines();
    });
    return () => controller.abort();
  }, [opening, native_transport]);

  useEffect(() => () => {
    const client = active_native.current;
    active_native.current = undefined;
    if (client) deselectMachine(client);
  }, []);

  if (view.kind === "local") return <ViewerPage key="local" on_open_machines={showMachines} />;
  if (view.kind === "native") return <ViewerPage key={view.client.endpoint} remote machine_label={nativeMachineName(view.machine)} machine_key={view.client.endpoint}
    connection={<RemoteConnection method={view.machine.kind} name={nativeMachineName(view.machine)} state={native_state}>
      {native_state === "reconnecting" && <button type="button" onClick={() => openNative(view.machine)}>Reconnect</button>}
      <button type="button" onClick={showMachines}>Disconnect</button>
    </RemoteConnection>} />;
  if (view.kind === "opening_native") return <main className="hub-home hub-access"><div className="hub-content">
    <header className="hub-header"><div><p className="hub-eyebrow">{view.machine.kind.toUpperCase()}</p>
      <h1 className="native-connection-title">{nativeMachineName(view.machine)}</h1>
      {!ssh_prompt && <p role="status">{view.machine.kind === "ssh" ? "Connecting over SSH…" : "Connecting to Tokn in WSL…"}</p>}</div></header>
    {ssh_prompt ? <SshLoginPrompt key={ssh_prompt.prompt_id} prompt={ssh_prompt} on_cancel={showMachines}
      on_answered={() => setSshPrompt((current) => current === ssh_prompt ? undefined : current)} />
      : <button type="button" onClick={showMachines}>Cancel</button>}
  </div></main>;
  if (view.kind === "opening_local") return <main className="hub-home hub-access"><div className="hub-content">
    <header className="hub-header"><div><p className="hub-eyebrow">Tokn</p><h1>This machine</h1><p role="status">Opening this machine…</p></div></header>
    <p className="hub-muted">Preparing local sessions and live updates.</p>
    <button onClick={showMachines}>Cancel</button>
  </div></main>;
  return <HubAccess initial_hub_url={view.hub_url} startup_host_id={view.startup_host_id}
    known_hub_urls={preferences.hub_urls} on_local={openLocal} local_error={local_error}
    desktop_machines={native_transport === "wsl" ? (before_open) => <WslMachines error={native_error}
      on_open={(distribution) => { before_open(); openNative({ kind: "wsl", distribution }); }} />
      : native_transport === "ssh" ? (before_open) => <SshMachines aliases={preferences.ssh_aliases ?? []}
      error={native_error} retry_alias={ssh_retry_alias} on_open={(alias) => { before_open(); openNative({ kind: "ssh", alias }); }}
      on_forget={(alias) => {
        if (ssh_retry_alias === alias) { setSshRetryAlias(undefined); setNativeError(undefined); }
        forgetSshAlias(preferences_ref.current, alias);
      }} /> : undefined}
    on_machine_open={rememberRemote} on_hub_ready={(url) => { setHubUrl(url); rememberHub(preferences_ref.current, url); }}
    on_hub_closed={() => setHubUrl(undefined)}
    account_control={account.supported && <NativeHubAccountEntry key={hub_url}
      session={account.session} signing_out={account.signing_out} sign_out_error={account.sign_out_error} on_sign_out={account.logout}
      challenge={account.challenge} starting={account.starting} sign_in_error={account.sign_in_error}
      on_start_sign_in={account.startSignIn} on_cancel_sign_in={account.cancelSignIn} on_open_approval={account.openApproval} />}
    account_roster={hub_url ? { hub_url, machines: account.machines, unavailable: account.unavailable,
      can_sign_in: account.supported, on_retry: account.retry } : undefined} />;
}
