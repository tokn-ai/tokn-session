# Tokn loopback connections

The daemon control listener and the private Viewer host each register a
separate port and secret. The native client may encounter an unrelated
listener if a port is reused or Windows forwards a WSL port to another host.

`readiness_router` answers a fresh challenge using the listener's secret.
`VerifiedConnection` checks that proof before sending a bearer or payload
and consumes the verified socket for one HTTP request. The caller owns
protocol checks, timeouts for the request and any event stream. Retrying
an interrupted action requires knowing whether the host applied it.
