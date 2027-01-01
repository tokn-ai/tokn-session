import { useEffect, useState } from "react";
import type { HubClient } from "../lib/hub";

export interface TrustedDevice {
  device_id: string;
  name: string;
  kind: "browser" | "native";
  created_at: number;
}

interface Invitation {
  purpose: "host" | "viewer";
  code: string;
  expires_at: number;
}

interface Props {
  session: HubClient;
  devices: TrustedDevice[];
  browser_id?: string;
  busy: boolean;
  action: (id: string, operation: () => Promise<void>) => Promise<void>;
  refresh: () => Promise<void>;
}

export function PrivateHubAdmin({ session, devices, browser_id, busy, action, refresh }: Props) {
  const [invitation, setInvitation] = useState<Invitation>();
  const [copied, setCopied] = useState(false);
  const [revoke, setRevoke] = useState<string>();

  useEffect(() => {
    if (!invitation) return;
    const timer = window.setTimeout(() => setInvitation(undefined), Math.max(0, invitation.expires_at * 1000 - Date.now()));
    return () => clearTimeout(timer);
  }, [invitation]);

  function issue(purpose: Invitation["purpose"]) {
    return session.request<Pick<Invitation, "code" | "expires_at">>("private/invitations", "POST", { purpose });
  }
  function showCode(purpose: Invitation["purpose"]) {
    void action("invite", async () => {
      setInvitation(undefined);
      setCopied(false);
      const next = await issue(purpose);
      if (!session.signal.aborted) setInvitation({ purpose, ...next });
    });
  }

  const host = invitation?.purpose === "host";
  return <section className="hub-private-admin">
    <div className="hub-private-actions">
      <div><h2>Connect a machine</h2>
        <p>Enroll a host once. Each machine controls whether viewers can send input.</p>
        <button disabled={busy} onClick={() => showCode("host")}>Create host code</button>
      </div>
      <div><h2>Invite another device</h2>
        <p>Give a Viewer app or a browser without your passkey access to all current and future machines.</p>
        <button disabled={busy} onClick={() => showCode("viewer")}>Create viewer code</button>
      </div>
    </div>
    {invitation && <section className="hub-invitation" aria-label={host ? "Host enrollment" : "Viewer pairing"}>
      <h3>{host ? "Host enrollment code" : "Viewer pairing code"}</h3>
      <div className="hub-actions"><code>{invitation.code}</code>
        <button disabled={busy} onClick={() => void action("copy", async () => {
          await navigator.clipboard.writeText(invitation.code);
          setCopied(true);
        })}>{copied ? "Copied" : "Copy code"}</button>
        <button onClick={() => setInvitation(undefined)}>Hide</button>
      </div>
      <p>Share privately. This code works once and expires at {new Date(invitation.expires_at * 1000).toLocaleTimeString()}.</p>
      {host ? <><p>Use this code in the hosting computer’s settings. To share a running Tokn daemon, run this command and paste the code when prompted.</p>
        <code>tokn-session-hub connect --daemon --hub {window.location.origin} --machine my-host --enrollment-code-stdin</code>
        <p>To let trusted devices send input, add <code>--allow-control</code>.</p></>
        : <p>Open {window.location.origin} on the new device and select “Use a viewer code”.</p>}
    </section>}
    <h2>Trusted devices</h2>
    {devices.length === 0 && <p>No devices have been approved yet.</p>}
    <ul className="hub-hosts" aria-label="Trusted devices">
      {devices.map((device) => <li className="hub-host hub-admin-host" key={device.device_id}>
        <div className="hub-host-details">
          <h3>{device.name}</h3>
          <p>{device.device_id === browser_id ? "This browser" : device.kind === "browser" ? "Browser" : "Viewer app"} · Paired {new Date(device.created_at * 1000).toLocaleString()}</p>
          <code>{device.device_id}</code>
        </div>
        <div className="hub-actions">
          {revoke === device.device_id ? <>
            <span>Remove this device from every machine?</span>
            <button disabled={busy} onClick={() => void action("remove-device", async () => {
              await session.request(`private/devices/${encodeURIComponent(device.device_id)}`, "DELETE");
              setRevoke(undefined);
              await refresh();
            })}>Confirm revoke</button>
            <button disabled={busy} onClick={() => setRevoke(undefined)}>Cancel</button>
          </> : <button disabled={busy} onClick={() => setRevoke(device.device_id)}>Revoke {device.name}</button>}
        </div>
      </li>)}
    </ul>
    <h2>Machines</h2>
  </section>;
}
