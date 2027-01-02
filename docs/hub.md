# Session Hub

A Hub has one owner. Enroll each host once and trust each viewing device
once. Trusted devices can open **every current and future machine** on the
Hub. Each host controls whether a viewer can send agent input, preview
referenced project files or manage runtimes. Use separate Hubs for separate
groups of trusted devices.

Each host owns its session catalog, history reader and runtime controls.
The Hub carries encrypted Viewer API requests and events between clients
and the selected host, which validates session keys and permissions.
[Local pets](../apps/pet/README.md) observe the daemon directly. The same
host can serve local and remote clients concurrently.

## Open the Hub on a phone

```sh
tokn-session hub qr
```

Scan the terminal with your phone’s camera. Sign in with the owner passkey
or choose **Use a viewer code**. The QR code contains only the public HTTPS
URL. It grants no access. The phone must resolve the hostname and reach the
Hub. Join its Wi-Fi for a LAN installation.

If the link fails on Wi-Fi, check the hostname with the network's DNS
resolver. Some routers filter public records that point to private addresses.
Add a local DNS record for the same hostname and LAN address so the phone
keeps the HTTPS origin used by the certificate and passkeys.

The shortcut uses `tokn-session-hub` next to the CLI or on `PATH`.
`tokn-session-hub qr` works on its own. Both read the public URL saved by
`serve`, `connect`, `register` or `client` in `~/.tokn/sessions/hub/` without
changing those files. Use `--hub https://hub.example.com:5559` when no
address is saved or several addresses differ. Use `--state-dir` to inspect a
different directory. The connector’s `--hub-ip` override stays on the host.

## Set up the Hub

Build the matching Viewer. The build uses the `wasm32-unknown-unknown` Rust
target and the version of `wasm-bindgen-cli` pinned in `Cargo.lock`.

```sh
pnpm --dir apps/viewer install --frozen-lockfile
pnpm --dir apps/viewer build
cargo run -p tokn-session-hub -- serve --public-url https://hub.example.com
```

The default database is `~/.tokn/sessions/hub/state.sqlite`. An installed
binary can serve a built UI with `--web-root /path/to/dist`. For local
development use the default `http://localhost:5559` and add
`--insecure-loopback` to the connector and installed client.

1. Configure [HTTPS forwarding](#remote-operation) for your chosen origin.
   Open the private setup link from the Hub log. Create your first owner
   passkey and add a second one for recovery. The setup link includes a
   one-time secret. Share the home URL with viewers.
2. In `/admin`, select **Create host code**. In Desktop, open **Machines →
   This machine → Host this computer**. Enter the Hub URL and code, choose
   permissions and start hosting. For CLI hosting, use the per-user daemon.

   ```sh
   tokn-session daemon start
   tokn-session-hub connect --daemon --hub https://hub.example.com \
     --machine workstation --allow-control
   ```

   Paste the host code at the prompt. Omit `--allow-control` for view-only
   access on a new host. Reconnect with `tokn-session-hub connect --daemon`.
   See [host enrollment](hub-enrollment.md) for unattended setup, permissions
   and service lifecycle.
3. Choose **Open** beside an online machine in administration, or **Sign in
   with passkey** on Machines. Machines grants device access only. It opens
   a single online machine directly when that is the only machine enrolled.
   Otherwise choose from the list. Setup and administration sign-in trust
   this browser by default. Clear that option on a shared computer.
4. For another viewing device, select **Create viewer code** in administration.
   Enter the device name and code in Desktop, Apell, the browser, or the local
   UI printed by `tokn-session-hub client --hub https://hub.example.com`.
   Host and viewer codes are separate, single-use and expire after five minutes.

## Trust and revocation

The Hub authorizes devices and supplies the first encryption key for each
machine. Trust the operator with that authority. Viewers retain machine keys
and reject substitutions. The Hub also serves the browser code.
[Encrypted access](hub-e2ee.md) describes the trust boundary and transports.

A native credential stays bound to its device key until revoked. Browsers
receive an HttpOnly, SameSite=Strict cookie for 90 days, marked Secure on
HTTPS. Each document authorizes a fresh key for up to eight hours and renews
it while open. A browser can have eight such keys at once. The owner’s
administration session is independent of this access.

Connectors accept device updates only for the saved Hub origin, host
UUID and encryption key. They check the current list on requests and live
streams. Losing the Hub connection clears the list, including for direct
WebRTC peers. Reconnection obtains a fresh list. The Hub supports 64 active
machines and 64 trusted devices.

An administrator session lasts one hour and stays in memory. Reloading the
page ends the local administration session. Restarting the Hub invalidates
active administration sessions and pending passkey ceremonies. Host enrollment
and trusted devices persist.

Use **Trusted devices** to revoke a viewer across all hosts, or **Forget this
device** on Machines to remove your viewer. Revoking a machine closes its
tunnel and retires its UUID. Re-enrollment requires a new host identity.

## Remote operation

The HTTP listener defaults to `127.0.0.1:5559`. Expose the stable HTTPS
origin through a reverse proxy. Preserve WebSocket upgrades on
`/hub/v1/tunnel` and `/hub/v1/secure/`, disable response buffering and rate
limit unauthenticated requests. See the [Linux deployment examples](../deploy/hub/README.md).
Choose your hostname before creating passkeys.

## Upgrading

Deploy the server, Viewer and connectors together. The shared account Hub,
per-machine authenticator codes and machine passkeys are retired.
`serve` refuses to initialize over a shared database. Keep old state backed up
separately, start with a fresh directory and enroll hosts and viewers again.
There is no automatic migration. See [native storage](native-storage.md).

## Forwarding contract

- `GET /hub/v1/auth/status` detects a Hub and reports owner setup state.
- `/hub/v1/auth/register/{start,finish}` and `/login/{start,finish}` implement
  server-held, expiring WebAuthn ceremonies. Auth POSTs require the configured
  browser `Origin`. `/hub/v1/auth/logout` revokes the bearer session.
- `GET /hub/v1/hosts` returns claimed machines with their addresses,
  connectivity, and effective `view` or `control` access.
  `DELETE /hub/v1/hosts/<host_id>` revokes one.
- The owner session controls `/hub/v1/private/invitations`,
  `/hub/v1/private/devices` and `/hub/v1/private/owner-browser`. The Viewer
  passkey flow under `/hub/v1/private/passkey/` issues only a browser device
  cookie. The `enroll`, `browser` and `native` routes under
  `/hub/v1/private/` handle host enrollment and viewing device access.
- Public `POST /hub/v1/presence` accepts `{"host_ids":["UUID"]}` for up to 128
  unique canonical machine IDs and returns `host_id` and `online` for those IDs.
  A request with `X-Tokn-Presence-Versions: 1` also receives `connector_version`
  when the active connector reports it. Unknown, unclaimed, and revoked hosts are offline.
  Browser origins are checked and responses are not cached.
- `/hub/v1/tunnel` is the native connector's versioned WebSocket transport.
  Its upgrade exchanges package versions through `X-Tokn-Connector-Version`
  on the request and `X-Tokn-Hub-Version` on the response. The Hub retains the
  connector version with its authenticated live connection.
- `/hub/v1/secure/<host_id>` relays encrypted records to a connected machine.

Forwarding uses an exact viewer-route allowlist, bounded bodies, bounded
in-flight requests and streaming queues. The connector independently checks
paths and control permission. It never accepts an arbitrary destination URL
from a client. Host disconnection fails outstanding requests, and reconnecting
does not replay them. In particular, a lost response to agent input can mean
delivery is uncertain. Check the session before sending again.
SSE reconnection retains the viewer's authoritative catalog/timeline refresh
behavior. The Hub routes by host ID. Session keys remain local to each host.
