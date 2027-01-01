import { useState } from "react";
import type { PrivateAction, PrivateRoster } from "../lib/hubPrivate";

export function PrivateDevicePanel({ roster, busy, native, on_change, on_passkey }: {
  roster: PrivateRoster | null;
  busy: boolean;
  native: boolean;
  on_change: (action: PrivateAction) => void;
  on_passkey?: () => void;
}) {
  const [name, setName] = useState(native ? "My Viewer" : "My browser");
  const [code, setCode] = useState("");
  const [confirm, setConfirm] = useState(false);
  const [use_code, setUseCode] = useState(false);

  if (roster) return <section className="hub-device-access" aria-label="Device access">
    <p>Trusted as <strong>{roster.device_name}</strong></p>
    {confirm ? <div className="hub-actions">
      <span>Remove access to all machines on this Hub?</span>
      <button disabled={busy} onClick={() => { setConfirm(false); on_change({ forget: true }); }}>Confirm removal</button>
      <button disabled={busy} onClick={() => setConfirm(false)}>Cancel</button>
    </div> : <button disabled={busy} onClick={() => setConfirm(true)}>Forget this device</button>}
  </section>;

  if (on_passkey && !use_code) return <section className="hub-device-pair hub-owner-access">
    <h2>Open your machines</h2>
    <p>Use your Hub owner passkey to trust this browser for up to 90 days.</p>
    <button className="hub-connect-primary" disabled={busy} onClick={on_passkey}>Sign in with passkey</button>
    <button disabled={busy} onClick={() => setUseCode(true)}>Use a viewer code</button>
  </section>;

  return <section className="hub-device-pair">
    <h2>Pair with this Hub</h2>
    <p>Ask the Hub owner for a viewer code. Pair once to open current and future machines on this Hub.</p>
    <form className="hub-machine-form" onSubmit={(event) => {
      event.preventDefault();
      on_change({ name: name.trim(), code: code.trim() });
      setCode("");
    }}>
      <label htmlFor="private-device-name">Device name</label>
      <input id="private-device-name" autoComplete="off" maxLength={128} required disabled={busy}
        value={name} onChange={(event) => setName(event.target.value)} />
      <label htmlFor="private-device-code">Viewer code</label>
      <input id="private-device-code" type="password" required autoComplete="one-time-code" maxLength={128}
        disabled={busy} value={code} onChange={(event) => setCode(event.target.value)} />
      <button className="hub-connect-primary" disabled={busy || !name.trim() || !code.trim()}>Pair this device</button>
      {on_passkey && <button type="button" disabled={busy} onClick={() => { setCode(""); setUseCode(false); }}>Back to passkey sign-in</button>}
    </form>
  </section>;
}
