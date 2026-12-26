# tokn-session-relay

Live provider feeds with normalized events and optional native records. The
library provides `ZmqPublisher`. The package installs the `tokn-session-relay`
executable.

```sh
cargo install tokn-session-relay --version 0.1.1 --locked
tokn-session-relay stdout
tokn-session-relay zeromq
```

Feeds retain provider identity, session context, and correlated tool updates.
The standalone feeds use `SourceFeed` and `SessionTailer` from
`tokn-session-source`. Use `--help` for watching and replay options.

For reading a conversation or subscribing to its current window, use
`tokn-session-service` or the SDK. The Viewer opens an embedded service
by default. It does not launch this executable.
