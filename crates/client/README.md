# tokn-session-client

One Rust interface for Pi, Codex, OpenCode, ZCode, Qoder, Grok Build, WorkBuddy, and DeepSeek
Harness session providers.

```toml
[dependencies]
tokn-session-client = "0.1.1"
```

Use `AgentClient::list_session_headers` for discovery or
`recent_session_headers` when only the newest sessions are needed. `resolve_session`
selects a header by ID, unambiguous prefix or supported path. `resolve_tree`
selects related headers. These operations leave conversation bodies closed.
`Source` selects a provider. An optional directory overrides provider storage.

Use `tokn-session-service` for live windows and full reports. The client
also exposes creation and append requests for supported provider executors.
Qoder create/append use ACP stdio, including explicit permission handling.
Its storage override is the `projects` directory under its configuration root.
