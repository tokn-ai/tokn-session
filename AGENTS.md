# Agent Notes

This file is the front door for AI agents working in this repo. Read it before editing. For current implementation status and next likely work, also read `docs/handoff.md` before non-trivial changes.

## Goal

`tokn-session` is a provider-agnostic session layer for agent tools.

It should let users:

- list existing sessions across providers
- show sessions as a normalized event stream
- create new provider sessions through one CLI
- attach to or resume existing sessions
- preserve enough provider-native detail to keep displays useful and debugging possible

The long-term command shape is:

```sh
tokn-session list --source codex
tokn-session show --source opencode <session-id>
tokn-session create --source opencode "create a todo app"
tokn-session attach <session-id>
```

The core abstraction is `AgentEvent`: provider-native historical sessions and live streams should normalize into this IR for display/export.

## Stable Shape

- The CLI binary is `tokn-session`.
- Commands are top-level. Do not reintroduce a `sessions` namespace.
- Historical sources today are `pi`, `codex`, `opencode`, `zcode`, `qoder`, `grok`, `workbuddy`, and `dsh`.
- Current implemented commands are `list`, `show`, `resume`, `steer`, `edit`, `create`, `append`, `tools`, `runtime`, and `daemon`.
- `attach` is a future CLI command.
- Provider-native events are normalized for display first; exact round-trip preservation is not a current goal.
- Unknown events should stay visible enough to discover new provider shapes.

## Workspace

- `crates/core`: shared historical/display IR types such as `AgentEvent`, `SessionRef`, and `LoadedSession`.
- `crates/interaction-core`: provider-independent live contracts, managed-session and durable multi-provider creation orchestration, runtime lifecycle/bind recovery, native ownership, pending interactions, and bounded admission receipts.
- `crates/interaction-tests`: private real-agent RPC capture/replay harness and loopback scripted model server.
- `crates/{codex,pi,opencode,zcode,dsh,qoder,grok,workbuddy}-protocol`: provider wire types. Each `rollout` module describes persisted records. `rpc` describes native live control, `acp` describes provider extensions, and OpenCode also has a `run` module for one-shot command output.
- `crates/acp-protocol`: shared standard ACP types with opaque provider metadata.
- `crates/{codex,pi,opencode,zcode,dsh}-adapter`: Rust native transports and runtime implementations of the interaction contract.
- `crates/dsh`: read-only DSH JSONL/Zstandard session discovery and normalization.
- `crates/tools`: host executable inventory and private tool installations.
- `crates/client`: source dispatch and public client API.
- `crates/sdk`: typed downstream client for daemon-owned sessions and human interactions.
- `crates/cli`: argument parsing and terminal rendering.
- `crates/coordinator`: the `tokn-coordinator` CLI, shared project tasks, and local agent workers. Dashboard is its team workspace in the Viewer desktop app.
- `crates/pi`: Pi JSONL session source and normalization.
- `crates/codex`: Codex JSONL session source and normalization.
- `crates/opencode`: OpenCode SQLite session source and normalization.
- `crates/zcode`: ZCode SQLite session source using the compatible tolerant
  OpenCode V1 wire decoder with ZCode-specific provider semantics.
- `crates/grok`: read-only Grok Build session summaries and update logs.
- `crates/{qoder,grok}-adapter`: managed ACP runtimes with provider-specific session and permission handling.
- `crates/workbuddy`: read-only WorkBuddy SQLite catalog and JSONL session source.
- `crates/relay`: provider live feeds and stdout/ZeroMQ/managed-stdio transports.
- `crates/hub`: account-owned machines, host-verified authenticator pairing, saved device trust, encrypted client/host tunnels, and optional passkey administration.
- `crates/hub-client-core`: shared native/WASM pairing and Noise encryption without networking.
- `crates/hub-transport`: bounded ordered record interface and native WebRTC carrier.
- `crates/hub-remote`: native direct-to-Hub client, remembered identities, requests, and live events.
- `crates/storage`: shared native paths, bounded private configuration files, and conservative offline bundle migration.
- `crates/viewer-core`: shared viewer domain, index scheduler, snapshot/follow readers, and Relay supervision.
- `crates/daemon`: per-user native runtime owner, private daemon client, Desktop review channel, and independently authenticated hosted listener.
- `crates/viewer-api`: HTTP/SSE adapter and optional static web UI host for browser clients.
- `crates/viewer-connection`: native SSH bootstrap and transport for Desktop and CLI clients.
- `apps/viewer`: shared React UI; local desktop connects to the daemon, remote app/browser clients reach the host through encrypted Hub tunnels.
- `apps/apell` and `crates/apell-client`: Apell package entry and portable Rust guest, sharing the viewer and Hub core with desktop; iOS/Android run this applet.
- `vendor/`: source-of-truth checkouts for upstream projects. Do not edit vendored code unless explicitly asked.
- `deploy/`: generic deployment scripts and configuration examples only. Keep actual host names, public domains/IPs, rendered configurations, secrets and rollout/backup records outside this repository; use placeholders in tracked examples.

## Before Non-Trivial Work

- Read `docs/handoff.md` for current status, known gaps, and next likely work.
- If `docs/handoff.md` is stale after your change, update it.
- Treat examples as representative; check similar provider code before changing only one source.

## Verification

After code changes, run:

```sh
cargo fmt
cargo check
cargo test
```

Also run at least one relevant CLI smoke. For example:

```sh
cargo run -p tokn-session-cli -- list --source opencode --limit 1
```

When changes are verified, commit them with a conventional commit message such as `feat: ...`, `fix: ...`, `refactor: ...`, or `docs: ...`.

## Style

- Prefer Rust.
- Use 2 spaces for indentation.
- Prefer code quality over minimizing diff size.
- Keep docs current but small. `docs/handoff.md` should describe present state and useful next context, not every historical step.
