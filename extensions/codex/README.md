# Codex desktop input experiment

This directory contains an experimental client for the private local IPC router
used by Codex App. It is intentionally separate from the supported Codex
app-server API. This is an isolated research fixture. The Viewer and session
service use the Codex app-server adapter.

The experiment never discovers or defaults to the user's real Codex App IPC
endpoint. Callers must pass an explicit Unix socket or Windows named-pipe
endpoint. The test harness creates an isolated endpoint and emulates the
desktop router's client discovery and thread-owner forwarding flow.

Codex currently uses these platform endpoints:

- macOS and Unix: `$CODEX_HOME/ipc/ipc.sock`
- Windows: `\\.\pipe\codex-ipc`

```sh
cd extensions/codex
bun run check
```

The currently observed desktop request in build 26.901.41123 is
`thread-follower-start-turn` version 2. Its payload uses the rollout thread id
for both `conversationId` and `turnStart.request.threadId`, with text input and
the client message id inside `turnStart.request`. The owner inherits its current
thread settings. Version 1's `turnStartParams` shape is no longer compatible with
this build.
Text inputs include `text_elements: []` even without annotations. Desktop keeps
the submitted input in its optimistic turn state and its renderer requires this
array; omitting it can crash that conversation's UI even after the app server
accepts and persists the message. The fake owner checks this rendering contract
before acknowledging a turn.

Start-turn requests allow time for the router's ten-second owner discovery
window. A version rejection or missing owner is a definite non-delivery;
disconnects and unacknowledged submissions must never be retried automatically.

Optional model and reasoning-effort overrides use a separate version-1
`thread-follower-update-thread-settings` request before start-turn. Codex App
treats these as retained thread settings, so they apply to the injected turn
and subsequent turns. Putting `model` and `effort` directly in the start-turn
payload is accepted by the router but does not override the owning window's
current thread settings.

GitHub Actions runs the framing and transport harness on Linux, macOS, and
Windows. The Windows job verifies named-pipe initialization, owner discovery,
successful forwarding, and the successful response path. Fake-router error
responses are Unix-only because Bun 1.3.13 does not flush those server-side
named-pipe responses on Windows. These tests do not claim compatibility with a
real Codex App build.

This is an undocumented compatibility surface. A production transport must
fail closed when the endpoint, request version, or owning window is unavailable.
