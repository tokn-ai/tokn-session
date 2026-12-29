# tokn-viewer-core

Shared Rust domain for the desktop and browser session viewer.

```toml
[dependencies]
tokn-viewer-core = "0.1.1"
```

`ViewerService` turns committed engine items into timeline cards, work groups
and inspection resources. It supplies index scheduling, authorization,
presentation and runtime drivers to the [session service](../session-service/README.md).
The service owns history navigation, subscriptions and explicit actions.
Tauri and HTTP use the same Viewer projections.

Frontend assets and HTTP routing are separate. Use `tokn-viewer-api` to expose
the service over HTTP, or embed this crate directly in an installed client.
