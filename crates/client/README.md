# tokn-session-client

One Rust interface for Pi, Codex, OpenCode, ZCode, Qoder, Grok Build, WorkBuddy, and DeepSeek
Harness session providers.

```toml
[dependencies]
tokn-session-client = "0.1.1"
```

Use `AgentClient::list_session_headers` for discovery without conversation
counts and `list_sessions` for counted listings. `load_session` returns an
immutable `SessionState` with logical items, turns and source observations.
Use `read_history` for normalized export or `load_session_tree` to load
a selected session and its children. `Source` selects a provider. An optional
directory overrides provider storage discovery.

Provider readers preserve native details through the common event model.
The client also exposes configurable create/append requests for supported
provider executors; historical readers do not modify stored sessions.
Qoder create/append use ACP stdio, including explicit permission handling.
Its storage override is the `projects` directory under its configuration root.
