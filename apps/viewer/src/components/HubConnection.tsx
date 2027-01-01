import { PrivateHubAdmin, type TrustedDevice } from "./PrivateHubAdmin";
import { HubPageLink } from "./HubNavigation";
import { useEffect, useRef, useState } from "react";
import { HubClient, HubError, hubErrorMessage, type HubHost, type HubStatus } from "../lib/hub";
import "./HubAccess.css";

interface HubConnectionProps {
  initial_status: HubStatus;
  bootstrap_token?: string;
  on_configured?: () => void;
  on_open?: (host_id: string) => void;
}

export function HubConnection({ initial_status, bootstrap_token, on_configured, on_open }: HubConnectionProps) {
  const [configured, setConfigured] = useState(initial_status.configured);
  const [session, setSession] = useState<HubClient>();
  const [notice, setNotice] = useState<string>();
  const [browser_id, setBrowserId] = useState<string>();

  function authenticated(next: HubClient, message?: string) {
    session?.close();
    setSession(next);
    setConfigured(true);
    on_configured?.();
    setNotice(message);
  }
  function disconnected(message?: string) {
    session?.close();
    setSession(undefined);
    setBrowserId(undefined);
    setNotice(message);
  }
  return session
    ? <HubHosts browser_id={browser_id} on_open={on_open}
      key={session.access_token} session={session} initial_notice={notice} on_authenticated={authenticated} on_disconnected={disconnected} />
    : <HubLogin configured={configured} bootstrap_token={bootstrap_token}
      notice={notice} on_authenticated={authenticated} on_trusted={setBrowserId} />;
}

function HubLogin({ configured, bootstrap_token, notice, on_authenticated, on_trusted }: {
  configured: boolean;
  bootstrap_token?: string;
  notice?: string;
  on_authenticated: (session: HubClient, message?: string) => void;
  on_trusted: (id: string) => void;
}) {
  const [bootstrap, setBootstrap] = useState(bootstrap_token ?? "");
  const [trust, setTrust] = useState(true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string>();
  const attempt = useRef<HubClient>(undefined);
  useEffect(() => () => attempt.current?.close(), []);

  async function authenticate() {
    const client = new HubClient();
    attempt.current = client;
    setBusy(true);
    setError(undefined);
    try {
      const next = await client.authenticate(!configured, configured ? undefined : bootstrap.trim());
      if (client.signal.aborted) { next.close(); return; }
      setBootstrap("");
      let message: string | undefined;
      if (trust) {
        // A full device directory must not lock the owner out of administration.
        const cancel = () => next.close();
        client.signal.addEventListener("abort", cancel, { once: true });
        try {
          const device = await next.request<{ device_id: string }>("private/owner-browser", "POST", {});
          if (!client.signal.aborted) on_trusted(device.device_id);
        } catch (failure) {
          message = `Signed in to administration. Could not trust this browser. ${hubErrorMessage(failure)}`;
        } finally { client.signal.removeEventListener("abort", cancel); }
      }
      if (client.signal.aborted) { next.close(); return; }
      on_authenticated(next, message);
    } catch (error) {
      if (!client.signal.aborted) setError(hubErrorMessage(error));
    } finally {
      if (!client.signal.aborted) setBusy(false);
      client.close();
    }
  }

  return <main className="machine-connect hub-login">
    <form onSubmit={(event) => { event.preventDefault(); void authenticate(); }}>
      <p className="hub-eyebrow">Tokn Hub</p>
      <h1>{configured ? "Hub administration" : "Set up your Hub"}</h1>
      <p>{configured ? "Sign in with an administrator passkey to manage this Hub." : "Create your first administrator passkey to manage this Hub."}</p>
      {configured && <HubPageLink href="/">Open your machines</HubPageLink>}
      {!configured && <>
        <label htmlFor="hub-bootstrap">Setup token</label>
        <input id="hub-bootstrap" type="password" required value={bootstrap} disabled={busy} autoComplete="off"
          onChange={(event) => setBootstrap(event.target.value)} />
        <p className="machine-hint">Use the setup link or token printed when the Hub starts.</p>
      </>}
      {notice && <p role="status">{notice}</p>}
      {error && <p role="alert">{error}</p>}
      <label className="hub-trust-browser"><input type="checkbox" checked={trust} disabled={busy}
        onChange={(event) => setTrust(event.target.checked)} />Trust this browser for machine access for up to 90 days</label>
      <button disabled={busy}>{busy ? "Waiting for passkey…" : configured ? "Sign in with passkey" : "Create passkey"}</button>
      <p className="machine-hint">Refreshing ends administration. Trusted browsers keep machine access until it expires or you remove it.</p>
    </form>
  </main>;
}

function HubHosts({ session, browser_id, on_open, initial_notice, on_authenticated, on_disconnected }: {
  browser_id?: string;
  on_open?: (host_id: string) => void;
  session: HubClient;
  initial_notice?: string;
  on_authenticated: (session: HubClient, message?: string) => void;
  on_disconnected: (message?: string) => void;
}) {
  const [devices, setDevices] = useState<TrustedDevice[]>([]);
  const [hosts, setHosts] = useState<HubHost[]>([]);
  const [loaded, setLoaded] = useState(false);
  const [busy, setBusy] = useState<string>();
  const [error, setError] = useState<string>();
  const [notice, setNotice] = useState(initial_notice);
  const [revoke_id, setRevokeId] = useState<string>();
  const refresh = useRef<Promise<void>>(undefined);
  const lifetime_generation = useRef(0);

  function failure(error: unknown) {
    if (session.signal.aborted) return;
    if (error instanceof HubError && error.status === 401) {
      on_disconnected("Your Hub session expired. Sign in again.");
    } else setError(hubErrorMessage(error));
  }

  function refreshHosts(): Promise<void> {
    if (refresh.current) return refresh.current;
    refresh.current = Promise.all([
      session.request<{ hosts: HubHost[] }>("hosts"),
      session.request<{ devices: TrustedDevice[] }>("private/devices"),
    ]).then(([catalog, trusted]) => {
      if (session.signal.aborted) return;
      setHosts(catalog.hosts);
      if (trusted) setDevices(trusted.devices);
      setLoaded(true);
    }).catch(failure).finally(() => { refresh.current = undefined; });
    return refresh.current;
  }

  async function refreshAfterChange() {
    // An earlier poll may have observed the catalog before the mutation.
    await refresh.current;
    if (!session.signal.aborted) await refreshHosts();
  }

  useEffect(() => {
    const generation = ++lifetime_generation.current;
    void refreshHosts();
    const timer = window.setInterval(() => { void refreshHosts(); }, 5_000);
    return () => {
      clearInterval(timer);
      // StrictMode replays effects immediately; only a real unmount should
      // retire the user-created session and pending WebAuthn/request work.
      queueMicrotask(() => { if (lifetime_generation.current === generation) session.close(); });
    };
  // Session identity owns the lifetime; the keyed parent remounts on login.
  }, [session]);

  async function action(id: string, operation: () => Promise<void>) {
    setBusy(id);
    setError(undefined);
    setNotice(undefined);
    try { await operation(); }
    catch (error) { failure(error); }
    finally { if (!session.signal.aborted) setBusy(undefined); }
  }

  async function logout() {
    // Keep a short-lived client to revoke the session after clearing it locally.
    const logout_client = new HubClient(session.access_token, session.endpoint);
    on_disconnected();
    const timer = window.setTimeout(() => logout_client.close(), 5_000);
    try { await logout_client.request("auth/logout", "POST", {}); }
    catch { /* The local session has already ended. */ }
    finally { clearTimeout(timer); logout_client.close(); }
  }

  return <main className="hub-home">
    <div className="hub-content">
      <header className="hub-header">
        <div><p className="hub-eyebrow">Tokn Hub</p><h1>Hub administration</h1><p>Manage machines, trusted devices and administrator passkeys.</p></div>
        <div className="hub-actions">
          <HubPageLink href="/">Open your machines</HubPageLink>
          <button disabled={!!busy} onClick={() => { void action("passkey", async () => {
            const next = await session.authenticate(true);
            if (session.signal.aborted) { next.close(); return; }
            on_authenticated(next, "Passkey added. You can use it the next time you sign in.");
          }); }}>{busy === "passkey" ? "Waiting for passkey…" : "Add passkey"}</button>
          <button onClick={() => { void logout(); }}>Sign out</button>
        </div>
      </header>
      {error && <p className="hub-error" role="alert">{error}</p>}
      {notice && <p role="status">{notice}</p>}
      {!loaded && <p role="status">Loading hosts…</p>}
      {loaded && <PrivateHubAdmin session={session} devices={devices} browser_id={browser_id}
        busy={!!busy} action={action} refresh={refreshAfterChange} />}
      {loaded && hosts.length === 0 && <div className="hub-empty"><h2>No registered machines</h2><p>Create a host code to enroll your first machine.</p></div>}
      <ul className="hub-hosts" aria-label="Enrolled hosts">
        {hosts.map((host) => <li key={host.host_id} className="hub-host hub-admin-host">
          <div className="hub-host-details">
            <h2>{host.machine_address}</h2>
            {host.name !== host.machine_address && <p>{host.name}</p>}
            <p><span className={`hub-presence ${host.online ? "is-online" : ""}`}>{host.online ? "Online" : "Offline"}</span> · {host.access === "view" ? "View only" : "View and control"}</p>
            <code>{host.host_id}</code>
          </div>
          <div className="hub-actions">
            {on_open && host.online && devices.some((device) => device.device_id === browser_id) &&
              <button disabled={!!busy} aria-label={`Open ${host.machine_address}`} onClick={() => on_open(host.host_id)}>Open</button>}
            {revoke_id === host.host_id
              ? <><span>Remove this host’s access?</span><button disabled={!!busy} onClick={() => { void action(`revoke:${host.host_id}`, async () => {
                await session.request(`hosts/${encodeURIComponent(host.host_id)}`, "DELETE");
                setRevokeId(undefined);
                await refreshAfterChange();
              }); }}>Confirm revoke</button><button disabled={!!busy} onClick={() => setRevokeId(undefined)}>Cancel</button></>
              : <button className="hub-secondary" disabled={!!busy} onClick={() => setRevokeId(host.host_id)}>Revoke {host.name}</button>}
          </div>
        </li>)}
      </ul>
    </div>
  </main>;
}
