import { BackgroundHostingControls } from "./BackgroundHostingControls";
import { useEffect, useId, useRef, useState, type RefObject } from "react";
import { canonicalHubUrl } from "../lib/hubDeviceStore";
import { isMachineSlug } from "../lib/hubAddress";
import type { StartLocalHostRequest } from "../lib/types";
import { createPortal } from "react-dom";
import { hostLabels, isHosting, useLocalHost } from "../lib/localHost";
import { CloseIcon } from "./Icons";
import { ActionNotificationHost } from "./ActionNotifications";
import "./HostSetup.css";

function validHubOrigin(value: string): string | undefined {
  try {
    return canonicalHubUrl(value.trim());
  } catch {
    return undefined;
  }
}

export function HostSetup() {
  const host = useLocalHost();
  if (!host) return null;
  return <button type="button" className="host-setup-trigger" aria-haspopup="dialog" onClick={() => host.open()}>Host this computer</button>;
}

export function HostQuickControl({ on_open_settings, return_focus }: { on_open_settings: () => void; return_focus?: RefObject<HTMLButtonElement | null> }) {
  const host = useLocalHost();
  if (!host) return null;
  const hosting = isHosting(host.status);
  const external = host.status?.phase === "external";
  const background = host.status?.phase === "background";
  const unavailable = host.status?.phase === "unavailable";
  const open = () => { on_open_settings(); host.open(return_focus?.current); };
  return <section className="host-quick" aria-label="This computer hosting">
    <div className="host-quick__heading"><div><strong>This computer</strong>
      <p role="status">{host.status ? hostLabels[host.status.phase] : "Loading hosting status…"}</p></div>
      <button type="button" className="host-switch" role="switch" aria-label="Host this computer" aria-checked={hosting || external}
        disabled={host.busy || !host.status || external || background || unavailable} onClick={() => {
          if (!hosting && (!host.status?.machine_address || !host.status.name)) open();
          else void host.change();
        }}><span><span /></span></button>
    </div>
    <p>{background ? "A background API is still running. Stop it in the hosting dialog." : external ? "Managed by background hosting." : "Available remotely while this app is open."}</p>
    {(host.error || host.status?.error) && <p role="alert">{host.error ?? host.status?.error}</p>}
  </section>;
}

export function HostDialog() {
  const host = useLocalHost()!;
  const dialog = useRef<HTMLDialogElement>(null);
  const id = useId();
  const [draft, setDraft] = useState<StartLocalHostRequest>();
  const [enrollment_code, setEnrollmentCode] = useState("");
  const status = host.status;
  const hosting = isHosting(status);
  const external = status?.phase === "external";
  const background = status?.phase === "background";
  const unavailable = status?.phase === "unavailable";
  const pending_setup = status?.phase === "registering";
  const showing_saved_host = hosting || external || background;
  const saved_settings: StartLocalHostRequest = {
    hub_url: status?.hub_url ?? "", name: status?.name ?? "This computer", allow_control: status?.allow_control ?? false,
    ...(status?.machine_name ? { machine_name: status.machine_name } : {}),
  };
  const settings = showing_saved_host ? saved_settings : draft ?? saved_settings;
  const { hub_url, name, allow_control, machine_name = "" } = settings;
  const hub_origin = validHubOrigin(hub_url);
  const saved_origin = status && validHubOrigin(status.hub_url);
  const machine_address = hub_origin && hub_origin === saved_origin ? status?.machine_address : undefined;
  const can_enroll = !!enrollment_code.trim() && (!machine_name.trim() || isMachineSlug(machine_name.trim()));
  const can_start = hub_origin && name.trim() && (machine_address || can_enroll) && !host.busy && !unavailable;
  const can_cancel = pending_setup || (host.busy && !hosting && !external && !background);
  useEffect(() => {
    const opener = host.return_focus ?? document.activeElement;
    dialog.current?.showModal();
    return () => { if (opener instanceof HTMLElement && opener.isConnected) opener.focus(); };
  }, []);
  return createPortal(<dialog ref={dialog} className="host-dialog" aria-labelledby={`${id}-title`}
    onCancel={(event) => { event.preventDefault(); host.close(); }}>
    <header><div><h2 id={`${id}-title`}>Host this computer</h2><p>{external ? "This computer is hosted by an external connector." : "Share this computer’s sessions while the app is open."}</p></div>
      <button type="button" className="icon-button" aria-label="Close hosting settings" onClick={host.close}><CloseIcon /></button></header>
    <div className="host-dialog__body">
      {host.status && <div className="host-status" data-phase={host.status.phase}><span className="connection-dot" aria-hidden="true" /><span role="status">{hostLabels[host.status.phase]}</span></div>}
      {showing_saved_host ? <>
        <dl className="host-summary"><div><dt>Computer</dt><dd>{host.status?.name}</dd></div>
          <div><dt>Hub</dt><dd>{host.status?.hub_url}</dd></div>
          <div><dt>Access</dt><dd>{host.status?.allow_control ? "Viewing and agent input" : "Viewing only"}</dd></div></dl>
        {!external && !background && !can_cancel && <button type="button" disabled={host.busy || unavailable} onClick={() => { void host.change(); }}>{host.busy ? "Stopping…" : "Stop hosting"}</button>}
        {hosting && !pending_setup && <p className="host-hint">Stop hosting to change these settings.</p>}
      </> : <form onSubmit={(event) => {
        event.preventDefault();
        if (!can_start) return;
        setEnrollmentCode("");
        void host.change({ hub_url, name, allow_control, ...(!machine_address && enrollment_code.trim() ? { enrollment_code: enrollment_code.trim() } : {}), ...(!machine_address && machine_name.trim() ? { machine_name: machine_name.trim() } : {}) });
      }}>
        <label htmlFor={`${id}-hub`}>Hosting Hub address</label><input id={`${id}-hub`} type="url" required placeholder="https://hub.example.com" value={hub_url} disabled={host.busy || unavailable} onChange={(event) => { setEnrollmentCode(""); setDraft({ ...settings, hub_url: event.target.value }); }} />
        <label htmlFor={`${id}-name`}>Display name</label><input id={`${id}-name`} required maxLength={128} value={name} disabled={host.busy || unavailable} onChange={(event) => setDraft({ ...settings, name: event.target.value })} />
        {!machine_address && <><label htmlFor={`${id}-machine`}>Machine name</label><input id={`${id}-machine`} maxLength={63} value={machine_name} placeholder="Suggested from display name" autoComplete="off" autoCapitalize="none" spellCheck={false} disabled={host.busy || unavailable} onChange={(event) => setDraft({ ...settings, machine_name: event.target.value })} />
          {machine_name.trim() && !isMachineSlug(machine_name.trim()) && <p>Use lowercase letters, numbers, and internal hyphens.</p>}
          <label htmlFor={`${id}-enrollment`}>Host enrollment code</label>
          <input id={`${id}-enrollment`} type="password" value={enrollment_code} maxLength={128} autoComplete="one-time-code" required
            disabled={host.busy || unavailable} onChange={(event) => setEnrollmentCode(event.target.value)} />
          <p>Create a host code in Hub administration. All devices trusted by the Hub will have access.</p></>}
        <label className="host-control"><input type="checkbox" checked={allow_control} disabled={host.busy || unavailable} onChange={(event) => setDraft({ ...settings, allow_control: event.target.checked })} />Allow remote agent input</label>
        <button disabled={!can_start}>{host.busy ? "Starting…" : "Start hosting"}</button>
      </form>}
      {can_cancel && <button type="button" onClick={() => { void host.cancel(); }}>Cancel</button>}
      {machine_address && <p>Enrolled as <strong>{machine_address}</strong>. Manage devices in Hub administration.</p>}
      <BackgroundHostingControls />
      {(host.error || host.status?.error) && <p className="hub-error" role="alert">{host.error ?? host.status?.error}</p>}
      {unavailable && <button type="button" disabled={host.busy} onClick={host.retry}>Retry host status</button>}
      {!host.status && (host.error ? <button type="button" onClick={host.retry}>Retry host status</button> : <p role="status">Loading host settings…</p>)}
    </div>
    <ActionNotificationHost />
  </dialog>, document.body);
}
