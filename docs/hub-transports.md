# Direct connections and encrypted relay fallback

Browser and native app clients open the selected machine through the Hub, then
try a direct WebRTC connection in the background. The connection panel shows
**Direct** or **Relayed**, with encryption shown separately. A failed attempt
keeps the encrypted Hub relay usable. A later direct failure returns new
requests to that relay. Background negotiation retries after 30 seconds while
the machine remains open; reopening starts a new attempt immediately.

The Hub manages host enrollment, device trust and the machine directory.
SDP and configured ICE servers travel through the authenticated encrypted
relay. The host authorizes the device before allocating a peer. Losing the
Hub tunnel clears all device grants, including access over direct peers.
Reconnecting obtains a fresh grant list.

The selected WebRTC DataChannel is ordered and reliable. One Noise IK
handshake authenticates it. Viewer requests and the live event stream then
share it, using independent stream IDs, cancellation and response credits. A peer is bound
to the device key that authenticated negotiation. Host pins, browser session
expiry, per-request authorization, periodic revocation checks, route and control
restrictions apply on both carriers. The Hub remains responsible for device trust.

Rust `hub-transport::RecordTransport` and the browser `RecordTransport` interface
carry bounded ordered byte records. Relay and WebRTC adapters implement that
contract; encryption, authorization and viewer semantics sit above it. A future
native tunnel can replace the carrier without changing the security protocol.
Peers, channels, record queues, send buffers and negotiation times are bounded.
Peers retire after 512 physical DataChannels to bound channel descriptor retention.
Normal viewer commands reuse the current DataChannel.
Existing requests drain before the old peer closes; new work uses the relay until
a replacement has authenticated. Closing the machine cancels both active and
retiring peers.
Each encrypted record is at most 65,535 bytes, and response/request chunks remain
32 KiB. Peers reject a negotiated SCTP message limit too small for those records.

Once the direct health check succeeds, new requests reuse its authenticated
channel. In-flight requests keep their original carrier. Live
event streams restart on a path change and use the existing viewer recovery
events. Failed or uncertain commands are reported to the caller and **never
automatically replayed** through another carrier.

## ICE configuration

No third-party STUN or TURN service is enabled by default. Local/LAN candidates
can establish direct connections without one. For NAT traversal, configure a
STUN server you operate or have chosen:

```sh
tokn-session-hub connect --stun-server stun:stun.example.com:3478
```

The host saves this list in `host.json` and provides it only after authenticated
negotiation. Up to eight `stun:` URLs are accepted; credentials, `stuns:` and TURN
URLs are rejected. This WebRTC backend supports UDP STUN discovery. Omit the option to retain the saved list, or pass
`--stun-server` without values to clear it. UDP blocking and some NAT combinations
still require the encrypted Hub relay. The loopback viewer API remains private;
WebRTC manages its own ICE sockets, without a new public viewer HTTP listener.

## Local verification

`hub-transport` tests negotiate real native peers and exchange bounded records.
Host/native integration tests run an isolated Hub, connector, and synthetic API,
cover large encrypted requests, control restrictions, device identity binding,
revocation, remembered access, and loss of direct access after Hub shutdown.
Browser unit tests cover authenticated upgrades, unavailable ICE, cancellation,
event recovery, and no replay of uncertain input.

`cargo run -p tokn-session-hub --example webrtc_smoke` starts a temporary synthetic
fixture on loopback ports 15578/15579 for browser interoperability checks. Its
`/smoke/authorize` endpoint uses the fixture owner’s viewer invitation to
authorize an ephemeral test key. It exists only in this example and uses
disposable state. The example allows the local Vite origin on port 1447.

To run the real browser smoke page, start the fixture, then:

```sh
pnpm --dir apps/viewer build:hub-wasm
pnpm --dir apps/viewer dev --port 1447
```

Open `http://localhost:1447/tests/webrtc-smoke.html`. It verifies a fresh WASM
Noise channel over real WebRTC, a 900 KB request, and denial of further direct reads
after stopping Hub tunnels. All displayed content is synthetic. Stop both processes
when finished. The fixture deletes its private temporary state on exit.
