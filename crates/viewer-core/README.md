# tokn-viewer-core

Shared Rust domain for the desktop and browser session viewer.

```toml
[dependencies]
tokn-viewer-core = "0.1.1"
```

`ViewerService` turns committed engine items into timeline cards, work groups
and inspection resources. It coordinates index scheduling, input and runtime
state. `tokn-session-service` owns subscriptions and history navigation.
`tokn-session-source` owns provider I/O. Tauri and the HTTP adapter use
the same Viewer projections.

Frontend assets and HTTP routing are separate. Use `tokn-viewer-api` to expose
the service over HTTP, or embed this crate directly in an installed client.
