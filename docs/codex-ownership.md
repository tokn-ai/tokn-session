# Sharing a live Codex thread

On Unix, the stock Codex CLI and Tokn can use the same running Codex
app-server. One process owns the thread, its active turn and the model
connection. The Tokn daemon owns its attachment and input receipts. Viewer,
SDK and `tokn-session` can use that binding. Reading still goes through the
session engine and requires access to the same local Codex history.

## Connect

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

The [app-server transport](https://learn.chatgpt.com/docs/app-server) is a
WebSocket over a local socket. Tokn requires an explicit path. Its managed
Codex profile still starts a private stdio process. Detaching from a shared
server leaves that server running.

## What the checks establish

Tested on macOS with `codex-cli 0.180.0-alpha.5.1`, using the CLI daemon
and the daemon in the native Tokn Viewer bundle. Run
[`scripts/test-codex-owner.sh`](../scripts/test-codex-owner.sh) with a native
`codex` executable on PATH and `jq`. Set `TOKN_SESSION_CODEX_EXECUTABLE`
to choose a build or `TOKN_TEST_DESKTOP` to use an absolute path to the
packaged **Tokn** executable. Each test uses a fresh home, an empty project
and a scripted local model. These tests do not launch ChatGPT Desktop.

| Scenario | Observed result |
| --- | --- |
| Tokn creates a thread | The CLI queues a follow-up. The original turn stays active until released. A second turn starts, SDK cancellation closes its stream and history records the interruption. CLI `exec resume` continues the same thread. |
| CLI creates a thread | After restarting Tokn, a fresh attachment sees the same native thread and active turn. SDK Send steers that turn while CLI Queue creates a later turn. The Tokn terminal steers the follow-up. Each prompt appears once across the reading windows. |
| Two private servers share a home | A refused resume can still admit one plain-text follow-up to the original writer. The writer runs it after the active turn. A queue receipt alone establishes neither active control nor completion. |

The tests compare live turn IDs from an independent connection with the
SDK's lifecycle observations. Steering can replace a model request within
one native turn. Count turns by native ID and check completion separately.

In a separate interactive check, `codex --remote` resumed a running thread
and displayed both the partial response and the Tokn steering input.
Escape interrupted that exact turn. Sending from the terminal then
completed a new turn on the same thread.

## Stock Desktop boundary

ChatGPT Desktop 26.1218.51550 (build 48034) started a private stdio server
in two fresh macOS profiles. One had no listener. The other already had a
working default Unix listener verified by `codex app-server daemon version`.
The bundled CLI rejected `codex --remote unix:// app`. The
[Desktop launcher](https://learn.chatgpt.com/docs/developer-commands?surface=cli)
accepts a workspace. The documented
[SSH workflow](https://learn.chatgpt.com/docs/remote-connections#connect-to-an-ssh-host)
starts the remote server through SSH.

This was a startup and transport check. No signed-in Desktop chat was
submitted. Joining an app-started turn from the CLI and Tokn, and joining
a Tokn-started turn from Desktop, remain unverified. A shared rollout, a
deep link or the private Desktop input bridge cannot prove either direction.
A three-client test needs a supported way to choose the same listener or to
attach to Desktop's live owner, then compare thread and turn IDs across all
three clients.
