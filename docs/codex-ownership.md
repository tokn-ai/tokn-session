# Sharing a live Codex thread

On Unix, the stock Codex CLI and Tokn can use the same running Codex
app-server. One process owns the thread, its active turn and the model
connection. The Tokn daemon owns its attachment and input receipts. Viewer,
SDK and `tokn-session` can use that binding. Reading still goes through the
session engine and requires access to the same local Codex history.

## Choose a connection

For ordinary CLI sessions on Unix, use **Share the Codex CLI daemon**.
Automatic discovery uses this mode when there is no suitable saved profile.
Codex starts or reuses its own daemon and supplies the socket path.

Use **Connect to an endpoint** when you run a separate app-server at a
specific socket. A saved profile can create and resume threads there. The
server and Tokn need access to the same local history. Tokn verifies the
thread ID and project folder before publishing a new session.

1. Choose a private directory on the host. Set `SOCKET` to an unused absolute
   socket path inside it. Start `codex app-server --listen "unix://$SOCKET"`
   and leave it running.
2. In Viewer, save a Codex runtime profile with **Connect to an endpoint**.
   Enter the expanded `unix://` URL with the absolute path in **RPC endpoint**.
   Leave credentials empty. Use this profile for new sessions and make it
   the default for attaching to existing Codex threads.
3. Use `codex --remote "unix://$SOCKET" resume "$THREAD"` for a thread created
   through Tokn, or start the thread on that server from the CLI and attach
   through the SDK with `session.attach()`. After attachment, the command
   `tokn-session steer --source codex "$THREAD" "$MESSAGE"` uses the daemon binding.

Use the default `session.send(&message)` for Codex start-or-steer behavior.
The SDK session supervisor rejects an explicit `DeliveryMode::Steer`.
The terminal's dedicated steering command requires an active turn.

Both socket modes use WebSockets over Unix sockets. Detaching leaves the
server running. If the connection drops, Tokn automatically releases the
CLI daemon client after confirmed cleanup. For an explicit endpoint, detach
the old instance before reconnecting. Managed Codex profiles start a
private stdio process.

## What the checks establish

Run [`scripts/test-codex-owner.sh`](../scripts/test-codex-owner.sh) with a native
`codex` executable on PATH and `jq`. Set `TOKN_SESSION_CODEX_EXECUTABLE`
to choose a build or `TOKN_TEST_DESKTOP` to use an absolute path to the
packaged **Tokn** executable. Each test uses a fresh home, an empty project
and a scripted local model. These tests do not launch ChatGPT Desktop.

| Scenario | Observed result |
| --- | --- |
| Tokn creates a thread | The CLI queues a follow-up. The SDK checks that the cancellation target matches the second native turn, then interrupts it. CLI `exec resume` continues the same thread. |
| CLI creates a thread | After restarting Tokn, a fresh attachment sees the same native thread and active turn. SDK Send steers that turn while CLI Queue creates a later turn. The Tokn terminal steers the follow-up. Each prompt appears once across the reading windows. |
| Two private servers share a home | The original writer runs each queued message once, both while busy and while idle. Queue admission leaves Tokn without a control binding. |

The tests compare live turn IDs from an independent connection with the
SDK's lifecycle observations. Steering can replace a model request within
one native turn. Count turns by native ID and check completion separately.

For the automatically discovered CLI daemon, run
[`bun scripts/test-codex-daemon.ts`](../scripts/test-codex-daemon.ts).
It also exercises a dropped control connection and a lease held by another
Tokn client.

## Desktop scope

`TOKN_TEST_DESKTOP` exercises the daemon in **Tokn Viewer**. A separate
macOS startup check with ChatGPT Desktop 26.1218.51550 (build 48034)
observed a private stdio server even with a default Unix listener running.
That check did not submit a signed-in chat. Sharing a live turn with
ChatGPT Desktop remains unverified.
