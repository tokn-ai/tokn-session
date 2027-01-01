# tokn-session CLI

List and inspect agent sessions from Pi, Codex, OpenCode, ZCode, Qoder, Grok,
WorkBuddy, and DeepSeek Harness. Control supported live sessions from the terminal.

The package is `tokn-session-cli`; the installed executable is `tokn-session`.

```sh
cargo install tokn-session-cli --version 0.1.1 --locked
tokn-session list --source codex --limit 5
tokn-session show --source pi <session-id> --format jsonl
tokn-session resume --source opencode
```

List results are ordered by most recent update. For native Codex rollouts,
Pi and Qoder, a positive `--limit` lets discovery skip older headers after
reading the entire cutoff millisecond. Codex verifies the returned owners.
Exports and unresolved lineages use complete discovery. `--limit 0` lists all
readable sessions.

Use `--session-dir` to override provider storage and `--scope tree` when showing
a root session with its children. Unknown provider records remain visible in
normalized output. `create` and `append` use a configurable executor for
supported providers; run `tokn-session --help` for command options.

With `tokn-session-hub` installed alongside the CLI or on `PATH`, run
`tokn-session hub qr` to [open the saved Hub on a phone](../../docs/hub.md#open-the-hub-on-a-phone).
It reads the saved origin from `~/.tokn/sessions/hub/`. Use `--hub` to choose
an explicit HTTPS origin or `--state-dir` for a different directory.

`resume` opens the terminal session picker. Supply a session ID or path to open
its history directly. The browser follows the latest committed window. Page Up
and Page Down move across overlapping windows. Press `G` for the latest turns
and `r` to refresh. `show` requests a full report through the same source reader.
Pretty output renders engine items and JSONL emits individual observations.

For Codex, `show` and `resume` check the local daemon for a verified managed
thread. While it owns the thread, output includes live app-server events.
Earlier turns come from the app-server's paginated history. Other sessions
use the rollout. Reading never starts a daemon or takes over a thread.

Press `s` to steer
an active Codex turn or `e` to edit the last user message in a ZCode session.
The edit composer starts with the message text. Press Ctrl+S to submit or Esc
to cancel.

```sh
tokn-session steer --source codex --endpoint unix:///path/to/codex.sock <session-id-or-path> "Focus on the tests"
tokn-session edit --source zcode <session-id-or-path> "Use a local fixture"
```

Both actions use an existing daemon binding when available. A daemon-managed edit
returns after native acceptance and its replacement turn can continue with the
CLI closed. For a standalone session, steering connects directly to the
Codex App Server that owns the active turn. Use `--endpoint` on `steer` or
`resume`, or set `TOKN_SESSION_CODEX_ENDPOINT`. Edit launches a project-scoped
ZCode app server and verifies the saved session before invoking its native
edit. Use `--executor <zcode-executable>` on `edit` or `resume` to select an
executable. The native edit replaces the conversation from the edited message
onward and preserves project files. The CLI keeps ZCode running until the
replacement turn finishes. If it needs a tool approval or an answer, the CLI
stops the owned run and reports what happened.

Use `tokn-session tools list` to see the default launcher and its available
copies. Each copy is marked **Bundled**, **Managed**, or **External**.
`tools install <tool>` adds a managed copy. `tools update <tool>` and
`tools remove <tool>` act on the copy installed by Tokn.
See [Host tools](../tools/README.md) for discovery order and additional tools.

The CLI and **Settings → Agent runtimes** connect to the same per-user daemon.
The first local runtime command starts it automatically. Closing either client
keeps managed agents running. Use `tokn-session daemon start` to start or
reuse the background host, including for a [Windows Viewer connected to WSL](../../docs/wsl-connections.md).
Run `tokn-session daemon` to serve in the foreground and `tokn-session daemon stop`
to shut it down and reap its managed processes.

```sh
tokn-session runtime list
tokn-session runtime list --json
tokn-session runtime status <instance-id>
tokn-session runtime start <profile-id-or-name>
tokn-session runtime connect <profile-id-or-name>
tokn-session runtime stop <instance-id>
tokn-session runtime detach <instance-id>
tokn-session runtime restart <pi-worker-instance-id>
```

Use the instance ID from `runtime list` to target a live runtime or Pi worker.
On the local daemon, `status` prints its bound sessions, current execution state
and pending interactions as JSON. An unavailable baseline is reported as null.
`stop` closes a process owned by the daemon. `detach` closes its connection
to an external server. `restart` replaces a live Pi worker and resumes its
conversation. Restart interrupts any active turn. Save launch profiles in
**Agent runtimes**.

Use `tokn-session runtime --ssh <alias> list` for a remote machine. The same
SSH option works with start, connect, stop, detach and restart. Tokn provisions
the remote service when needed. OpenSSH shows interactive login prompts in the
terminal. See [SSH connections](../../docs/ssh-connections.md).

Codex uses the local executable without requiring an executor configuration:

```sh
tokn-session create --source codex --cwd . "Describe this project"
tokn-session append --source codex --cwd . --continue "What would you test next?"
```

Use `--session <id>` for a specific saved conversation. `--executor`,
`TOKN_SESSION_CODEX_EXECUTOR`, and `TOKN_SESSION_EXECUTOR` can select a custom
launcher. Otherwise the CLI uses the same local Codex executable discovery as
the viewer, including `TOKN_SESSION_CODEX_EXECUTABLE` as a path or command name.
Codex `create` passes the prompt as a literal argument and preserves piped stdin
as additional context. A prompt of `-` is treated as literal text and can also
include piped context. Codex `append` sends the supplied prompt through stdin.
Both stream native JSONL. A custom executor template with `{prompt}` controls its
own arguments and stdin.

For ZCode, use the discovered executable or select a launcher with
`--executor` or `TOKN_SESSION_ZCODE_EXECUTOR`. Use the same working directory and storage for
both calls. ZCode emits its native JSON event stream for ordinary prompts.

```sh
tokn-session create --source zcode --executor zcode --cwd . "Describe this project"
tokn-session append --source zcode --executor zcode --cwd . --session sess_example "What would you test next?"
```

Replace `sess_example` with the session ID from the creation result, or use
`append --continue` to resume the latest ZCode session in the working directory.
ZCode defaults to `yolo` for headless prompts. An executor such as
`--executor "zcode --mode plan"` selects a different permission mode.

Qoder uses its native ACP stdio interface for both creation and continuation:

```sh
tokn-session create --source qoder --executor qoder --cwd . "Describe this project"
tokn-session append --source qoder --executor qoder --cwd . --continue "What would you test next?"
```

Use `TOKN_SESSION_QODER_EXECUTOR` instead of repeating `--executor`, and
`--session <exact-id>` to choose a particular root session. `--continue` selects
the most recently modified persisted root in the exact working directory and
Qoder configuration. Its default historical root is `~/.qoder/projects`, or
`$QODER_CONFIG_DIR/projects`; `--session-dir` overrides that projects directory
for reading. An executor can include `--config-dir <dir>` for ACP storage.
Prompts travel as JSON-RPC content, so flag-shaped prompts require only the
usual `--` CLI separator. ACP errors never fall back to Qoder's print mode.
Qoder uses ordinary native prompt delivery; ACP does not provide an atomic
idle-only start, steering, or queue admission fence.
Output is JSON lines containing session identity, runtime updates, and a final
idle result. Terminal permission prompts allow once or deny; non-terminal
commands deny pending permission requests and exit with an actionable error.
