# tokn-session-zcode

Read-only discovery and normalization for Z.ai ZCode sessions.

```toml
[dependencies]
tokn-session-zcode = "0.1.1"
```

`ZCodeSessionSource` exposes discovery and loaded histories. Use
`tokn-session-client` for provider-independent dispatch.

ZCode persists its agent history in an extended OpenCode-compatible SQLite
schema. This crate shares the tolerant V1 message and part decoder while
retaining ZCode as a distinct provider. ZCode-specific envelope fields remain
available through normalized provenance or unknown native events.

The v4.0.0 source layout uses `modelSelection`, lower-case assistant model
identity fields, and wrapped model-selection entries. Stores with the recorded
`0020_provider_model_selection` migration use those canonical members; retained
rollback snapshots stay available in native JSON. Message/part sequences and
complete assistant `blockIndex` values determine display order. Older layouts
retain their timestamp ordering and legacy model fields. Source-derived current
fixtures are pinned to upstream commit `a4b4445141eb7d3b3e99eada9292775383bfc44e`.

Database discovery honors an explicit `--session-dir`, the native
`ZCODE_SESSION_DB_PATH` or `ZCODE_SESSION_DB` environment setting, and
`storage.sessionDbPath` in `~/.zcode/cli/config.json`, in that order.
The default is `~/.zcode/cli/db/db.sqlite`. For workspace-relative settings
or project-specific overrides, pass the database with `--session-dir`.
An explicit directory can be its `db` directory or the ZCode storage root.
