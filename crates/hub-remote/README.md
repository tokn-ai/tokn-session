# tokn-hub-remote

Native Hub client for enrolled session hosts.

```toml
[dependencies]
tokn-hub-remote = "0.1.1"
```

`RemoteManager` manages device trust, machine pins, connections, requests, and live events. `ClientStatus` and
`ConnectionInfo` expose connection and transport status to installed clients.

Connections start on the encrypted Hub relay and upgrade to direct WebRTC when
available. Health checks, direct negotiation, viewer commands and
live events share one authenticated Noise channel on the current carrier.
A new carrier proves the pinned host identity before it takes over. Concurrent
streams have independent response credits. An interrupted command reports
uncertain delivery. The client reconnects the read-only event stream.

The desktop viewer uses this native client. The Apell guest shares its wire
protocol and Noise implementation through `tokn-hub-client-core`.
`ClientStore` owns its bounded private device credential and pinned-host
bundle. Only a matching key in the current directory permits opening a host.
Machine names come from that directory. The client has no runtime dependency
on the Hub server, SQLite, or passkey administration.

Host/client integration tests and the `webrtc_smoke` example live in
`tokn-session-hub`, keeping the client dependency graph acyclic for crate
packaging as well as mobile builds. Run the fixture with
`cargo run -p tokn-session-hub --example webrtc_smoke`.
