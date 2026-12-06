# Tokn Coordinator

`tokn-coordinator` shares live projects and runs local agent jobs through
`tokn-session`. Dashboard is its team workspace in the Viewer desktop app.
Coordinator uses Viewer API SDK protocol 37 for local worker and coordinator
sessions, including Coordinator tools on launch and exact interaction and
cancellation receipts. Run the Viewer, `tokn-coordinator`, and `tokn-session`
from the same build.

Build both commands and put them on `PATH`, or pass `--tokn-session` with the
path to the session binary for starting a new daemon. Coordinator reuses a
running per-user daemon. If it reports a protocol mismatch, finish active agent
work before replacing that daemon with the matching build.

```sh
cargo build -p tokn-coordinator -p tokn-session-cli
export PATH="$PWD/target/debug:$PATH"
```

The original batch workflow requires Grok Build on the machine running the task.
Use `tokn-session tools` to check executable discovery or pass
`--grok-executor` with the launcher on your machine. Grok handles sign-in and
model requests through its existing configuration. The worker uses Tokn's
noninteractive Grok client, which denies requests that need per-use approval.

## Run the isolated Docker acceptance test

From the repository root, provide Linux Bun and Grok Build executables for the
architecture of the Docker image. The host needs Docker, Bash and `jq`. Pull the
builder image once before running the test. The fixture was verified with
Grok Build 1.0.96 and Bun 1.3.13.

```sh
docker pull rust:1.99.0-trixie
SWARM_BUN_BIN=/path/to/linux/bun SWARM_GROK_BIN=/path/to/linux/grok \
  scripts/test-coordinator-docker.sh --build
```

The builder reads a snapshot of the tracked checkout and downloads locked Rust
dependencies. To reuse a build, pass `--artifacts "$directory"` with `bun`,
`grok`, `tokn-session`, and `tokn-coordinator` for the same Linux architecture. Use
Tokn executables built from the revision under test.

For an offline source build, prepare a directory with `cargo vendor --locked`
and save the generated Cargo configuration as `config.toml` inside that
directory. Set `SWARM_CARGO_VENDOR` to the directory when running `--build`.
Docker mounts the cache read-only and builds with networking disabled.

Three disposable containers run the owner, reviewer and observer over isolated
loopback, with distinct profiles and daemons. A scripted model drives real
Grok processes. A synthetic GitHub API gets its diffs and CI results from a
real bare Git remote in the fixture. The run exercises exact worktree
preparation and retry, parallel workers, private peer replies, and host and
daemon recovery. After a handoff, the reviewer launches an approved worker
in a separate checkout. That worker verifies the exact failing revision
that the pilot later opens for review. The run also covers PR creation and
retry, routed reviewer feedback, exact Git publication, simulated squash
merge, and worktree cleanup eligibility.
Test results are written to the reported directory under `target/coordinator-docker`.

For desktop feedback coverage, build the `dashboard-review` example for
the same Linux target and add it to the artifact directory. Run with
`SWARM_FIXTURE_WORKSPACE_REVIEW=1` and `--provider grok --transport ssh`. The
example reads attention and queues feedback through the desktop workspace API.
The fixture withholds the queue acknowledgement and verifies one worker
delivery, a passing revision after reconnect, and exact squash.

For desktop dispatch coverage, add the Linux `dashboard-dispatch`
example to the artifact directory and set `SWARM_FIXTURE_WORKSPACE_DISPATCH=1`
for the Grok SSH artifact run. It exercises the native Viewer launch path and
checks that the witness sees progress on the same worker after the launching
client leaves.

To exercise required CI at merge time, run the Grok scenario with
`SWARM_FIXTURE_MERGE_CASE=blocked_ci`. The fixture fails a required check on
the approved head after the reviewer sees passing CI. The forge admits the
asynchronous request and then rejects the merge. The scenario checks that
Git refs and worktrees are unchanged, the observer sees the same head fail
and pass, and the reviewer’s retry produces one squash with the reviewed
base as its sole parent.

To exercise direct workers with Pi or OpenCode, use the same runner with
`--provider`. Both scenarios run the real provider locally against a scripted
loopback model. Two separate teammate profiles verify the read-only preview,
stale target rejection, exact launch replay after handoff, owner-only native
input, follow-up, Stop, and shared progress privacy.
The OpenCode scenario also runs two private coordinators through native
tool approvals, a shared plan, a peer exchange, and a recorded worker
approval with a restart and exact retry.

```sh
SWARM_PI_RUNTIME=/path/to/linux/pi-runtime \
  scripts/test-coordinator-docker.sh --provider pi --artifacts /path/to/linux/tokn-artifacts
SWARM_OPENCODE_BIN=/path/to/linux/opencode \
  scripts/test-coordinator-docker.sh --provider opencode --artifacts /path/to/linux/tokn-artifacts
```

The Pi directory must provide `node` and the installed Pi package at
`runtime/node_modules/@earendil-works/pi-coding-agent`, with its dependencies
and a Linux Node version supported by that package. The OpenCode executable
can also be named `opencode` inside the artifacts directory. Both scenarios
accept `--build` with `SWARM_BUN_BIN` to build the Tokn executables first.

### Verify a separate reviewer connection over SSH

The default Docker run uses isolated loopback. To opt into SSH for the Grok
scenario, run the following from the repository root. The host still needs
Docker, Bash and `jq`. Building the local fixture image installs the OpenSSH
client and server. The runner generates SSH keys for each test run.

```sh
docker build -f scripts/coordinator/fixtures/ssh.Dockerfile \
  -t tokn-coordinator-ssh-fixture:local scripts/coordinator/fixtures
scripts/test-coordinator-docker.sh --transport ssh --artifacts /path/to/linux/tokn-artifacts
```

To build the Tokn executables for this scenario, use the same `--build` setup
shown above and add `--transport ssh` before `--build`.

The three clients use separate network namespaces on an internal Docker
bridge with no ports published to the host. The reviewer’s task watch sees
the named failed checks for the original PR head. The fixture interrupts
only the reviewer’s project SSH forward while the worker publishes its
revision, then restores the forward. The same watch resumes from its last
project revision and reports passing checks for the new head. In the
default merge case, the reviewer approves that head and asks the local
forge to squash it into the disposable `dev` branch. The two-person run
with real GitHub CI is still upcoming.

### Verify worker recovery after runner loss

Set `SWARM_FIXTURE_INTERRUPT_ACTIVE_WORKER=1` when running the Grok fixture.
This works with either transport. The fixture interrupts the reviewer's
runner during a real worker turn and checks that the pilot can still see
the original job and checkout. After restarting the runner, it replays
the original dispatch and sends a fresh prompt to the same native session.
The shared timeline records the unavailable worker and its recovery, and
the synthetic model verifies the interrupted prompt reached it once.
Over SSH, the witness starts a timeline watch at a saved cursor and loses
its project forward while the runner is interrupted. The same watch resumes
after reconnecting. A separate read from the saved cursor verifies the
running, unavailable, and recovered states for that same job. The held
input and native receipt stay on the runner.

Set `SWARM_FIXTURE_OBSERVER_OUTAGE=1` to also exercise loss of the job's
progress observer while the native session stays available. The reviewer
keeps one task watch open. It sees the last worker report become stale and
sees the same job report again after observer recovery.

Set `SWARM_FIXTURE_FOLLOW_UP_RECEIPTS=1` to exercise follow-up recovery.
The Grok scenario loses the coordinator client's reply and recovers the
receipt. It also restarts a worker's daemon during an in-flight follow-up.
The Pi and OpenCode scenarios verify that retrying a recorded request
returns its acceptance with one native delivery.

Set `SWARM_FIXTURE_ANSWER_RECEIPTS=1` for the native Grok permission and
OpenCode question scenarios. The fixture withholds an answer before it reaches
the daemon, then loses the daemon reply to a second answer it did deliver.
It checks the first result stays unknown and the original runner can recover
the second result without another delivery. Other profiles cannot read it.
The Pi fixture checks that a confirmed dialog answer remains readable and that
replaying the request leaves the native turn untouched.

Set `SWARM_FIXTURE_TASK_INTAKE=1` with Grok or OpenCode to test selected task
context sent to an existing coordinator. The fixture advances the board after
a native send and checks that the original result remains recoverable.

Set `SWARM_FIXTURE_OPENCODE_SEND_RECOVERY=1` to hold an explicit worker and
coordinator send before daemon admission, interrupt the respective disposable
native servers, and verify exact-instance recovery. Each original receipt
stays `not_sent` after cleanup. A fresh send reaches the same native session
once.

## Run a team project

Create a board in a Git checkout with a brief and a task for each worker.

```sh
tokn-coordinator init --brief 'Design a calendar export with a stable file format.'
tokn-coordinator add examples --assignee alex --prompt 'Draft two example exports.'
tokn-coordinator add review --assignee alex --prompt 'Identify edge cases in the proposed format.'
git add .swarm
git commit -m 'docs: share the calendar export brief'
```

### Share a live project

Initialize the live project from the board on the host, then leave the service
running in its own terminal. The import seeds the live brief and tasks once.
Subsequent live updates are stored on the host and take effect without Git.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex init --owner alex
tokn-coordinator project serve
```

From another terminal, create an invitation and give the invitation directory
to the intended teammate through a trusted channel. The directory contains a
single-use credential that expires after one day and the host's certificate.
Keep the directory and both client profiles outside Git.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex invite river --out ~/.tokn/swarm/invites/river
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river join --invite ~/.tokn/swarm/invites/river
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river watch
```

Each client identifies itself with its profile. Watch shows the current shared
brief, members, tasks, handoffs, and jobs, then any newer project snapshot. Save
its `revision` and use `watch --after <revision>` to reconnect. Use
`--at <board_revision>` to edit or dispatch from the board the teammate
inspected. Worker updates advance the watch cursor independently. Add `--json`
to stream one snapshot per line.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex add review-ci --assignee river --prompt 'Review the CI results.'
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river handoff review-ci --to alex --note 'The checks cover the proposed commit.'
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex revoke river
```

The host binds only to IPv4 loopback. All clients on a nondefault port must
use the same `project --port <port>`. Profiles pin this host's certificate
and stay usable when the service restarts with the same project state. Revocation
also ends the member's live watches. Native controls use the worker client's
local Tokn authorization.

A teammate with SSH access to the project host can forward the same port to
their local loopback address and use their own profile and Tokn daemon.

```sh
ssh -N -L 127.0.0.1:7668:127.0.0.1:7668 "$project_ssh_host"
```

### Follow a shared project in Dashboard

In the local Tokn Viewer desktop workspace, select **Dashboard**, enter the folder
for your existing teammate profile and the project port, and select **Connect**.
For an SSH-forwarded project, enter the forwarded local port. The Viewer
authenticates with the saved profile and certificate pin. Select a task to see
its assignee, each worker and checkout, the linked PR, commit-specific CI, and
artifact decisions.

On a task assigned to you, select **Launch worker** and choose a provider and
a local or prepared worktree. **Preview launch** resolves the repository,
branch, checkout commit, base, and clean or dirty state. **Confirm launch**
uses that exact selection. If the response is interrupted, use **Check
dispatch status** to recover the original request and retry it if necessary.
The launching client keeps its private worktree path and launch proof. Its
detached observer continues publishing shared worker updates after the Viewer
closes.

**Project attention** lists worker input, blockers, interruptions, failing CI,
and open reviews across all tasks. Choose an item to open its task and worker.
A current review item opens the exact displayed revision. During reconnect the
last reported items still link to their tasks while private review reads wait
for the connection.

Choose **Open PR review** on a linked worker. Pick a verified current or
retained revision to see its base and head, diff, and GitHub inline comments.
The Viewer uses the GitHub CLI account available to the desktop app. It checks
the current PR patch against the selected commit comparison. If the patches
differ, the Viewer displays the comparison for those commits. Each comment
shows whether its position is current, historical, or unavailable.

Write feedback below the current open revision. The Viewer verifies the linked
PR and queues the note for the selected worker and commit pair. For a Grok
worker, select **Route to the original worker when its runner allows it** to
request delivery through the runner's existing authorized route. If the
response is interrupted, reopen that worker's review in the same workspace
with the original teammate profile. **Check feedback status** reads the
original request. A retry uses the same note, worker, revision, and request ID.

The task list follows live project revisions and shows when it is reconnecting.
Revoking the profile clears its shared view. Private coordinator transcripts,
native controls, and runner worktree paths stay on the worker client. Switching
tasks or profiles, losing the project connection, or changing the current
commit pair closes the private PR review panel. CI updates for the same pair
keep it open.

### Share a task artifact and record a decision

Publish a short Markdown artifact by passing the exact text you want to share
on standard input. Every project teammate can inspect the artifact and record
an attributed decision. Project status and watch display artifact metadata and
the latest decision. Use `show` to read the body and full decision history.

```sh
printf '%s\n' 'The sample export uses UTC timestamps.' |
  tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex artifact publish examples --title 'Export format'
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river artifact list examples
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river artifact show "$artifact_id"
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river artifact decide "$artifact_id" \
  --at 1 --outcome accepted --reason 'Matches the calendar schema.'
```

Use the artifact ID and current revision printed by `artifact show`. An artifact
body stays fixed after publication. Publish a new artifact for revised material
and use a `superseded` decision on the old artifact to explain the change. Supply
the same `--id` when retrying an exact publication or decision.

### Open a private coordinator conversation

Each teammate starts a coordinator with their own local Tokn daemon. Tokn Coordinator
reads the current shared brief before launch and takes the private message on
standard input. Choose a working directory the local coordinator is allowed to
use.

```sh
printf '%s\n' 'Help me plan the release review.' |
  tokn-coordinator project --profile ~/.tokn/swarm/profiles/river coordinator start --source pi --cwd .
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river coordinator status
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river coordinator watch
printf '%s\n' 'Which check should I review first?' |
  tokn-coordinator project --profile ~/.tokn/swarm/profiles/river coordinator send
```

The private conversation keeps its native session and can continue while the
project host is offline. The watch follows current output and pending native
requests, and reconnects to the same coordinator when the local daemon returns.
Use the native ID from `coordinator status` to open the full transcript with
the local `tokn-session show` or Viewer. Share selected findings through the
project task and handoff commands.

### Send selected task context to a coordinator

Read a shared task with `project task TASK`. Use the board revision from that
task view to send its context with your private outcome to your existing
coordinator.

```sh
request_id=$(uuidgen)
tokn-coordinator project task "$task_id"
# Use the displayed board revision for this selection.
printf '%s\n' 'Tell me which acceptance check to run first.' |
  tokn-coordinator project coordinator send --task "$task_id" --at "$board_revision" --request-id "$request_id"
tokn-coordinator project coordinator send-status "$request_id"
```

The first send requires current project access and the selected board
revision. Worker and CI activity use a separate revision. The existing
coordinator receives the task ID, assignment, prompt, and completion state as
reference material, followed by your private message. The combined message
must fit the coordinator's message limit.

After a disconnect, look up the request with `send-status`. An exact replay
uses the same task, board revision, message and request ID to recover the
original receipt even if the board has moved. A new request needs a current
selection. Ordinary private sends remain available while the project is
offline.

### Recover a worker or coordinator follow-up

Use a request ID to inspect or retry one follow-up after a disconnect.
Both send commands generate a request ID if you omit it. They print it to
stderr before submission and save private metadata on the sending client.

```sh
request_id=$(uuidgen)
printf '%s' 'Check the sample against the brief.' |
  tokn-coordinator project send "$job_id" --stdin --request-id "$request_id"
tokn-coordinator project send-status "$job_id" "$request_id"

request_id=$(uuidgen)
printf '%s' 'Which check should I review first?' |
  tokn-coordinator project coordinator send --request-id "$request_id"
tokn-coordinator project coordinator send-status "$request_id"
```

Omit the ID from `send-status` to list the target's local requests, newest
first. To retry a send with the same ID, use the same target, message, and
delivery mode. Tokn Coordinator looks up the original receipt without submitting again.
An `accepted` receipt confirms admission to the session. If the receipt is
missing after a daemon restart, delivery stays `unknown`. Inspect the
original session before choosing a new ID for another send. The local
records retain fingerprints and status without storing the message text.

If a disconnected runtime still holds the original session, the runner's
`project job JOB --local` and the owner's `project coordinator requests`
show the exact instance and how many session leases it retains. Inspect it
with `tokn-session runtime status INSTANCE`. Close that instance explicitly
with `runtime stop INSTANCE` for a managed server or `runtime detach INSTANCE`
for an attached server. A fresh send resumes the saved native session.
Use `send-status` for the original request, and check the native session
before making another send when delivery is `unknown`.

### Let a coordinator use Dashboard project tools

Start a new Grok or OpenCode conversation with `--tools` to let it read shared project
status, add planned tasks, and send or answer peer requests. It can see recent
artifact summaries on a task and read a shared artifact by its exact ID. The coordinator
can launch a worker after its teammate has approved that task's exact checkout
and base. Each approval names a provider and pins a job ID. A retry recovers
that job. Give parallel workers separate existing checkouts.

```sh
printf '%s\n' 'Plan the release checks. Use Tokn Coordinator to share the plan.' |
  tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex coordinator start --source grok --cwd . --tools
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex coordinator allow-worker \
  --task examples --source grok --cwd ../export-examples --base origin/dev
printf '%s\n' 'Start the approved examples task and ask River to verify the result.' |
  tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex coordinator send
```

Use `coordinator watch --json` for live request IDs or `coordinator requests`
for a single snapshot. Send the selected response with `coordinator answer`
using the same JSON format as `project answer`. The tool service keeps its
credential on the launching client. Grok uses its native session-scoped tool
registration.
OpenCode 2.3.2 uses a dedicated managed server and a private local MCP
connection to the same tools. It keeps the original session ID and requires
a per-use approval for each tool call. Use the Tokn CLI daemon for this
OpenCode scope and provide its model settings in the local OpenCode config.
The peer inbox follows the same participant permissions as the
human commands below. Use `coordinator revoke-worker TASK` to withdraw a
worker approval or `coordinator revoke-tools` to close the coordinator's
project tool access. Calls already admitted can finish.

### Exchange a request between coordinators

Use a peer request to share a specific review, verification, or clarification
with one teammate. Its note and result are visible to the participants. The
project watch shows each teammate their own pending counts.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex peer request examples \
  --to river --kind verify --note 'Check the calendar sample at the linked PR.'
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river peer inbox
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river peer show "$peer_request"
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river coordinator import "$peer_request" --at 1
```

Use the request ID and revision printed by `peer show`. Import sends only the
selected shared message to that member's existing private native session.
Inspect the reply locally, then share the selected result. A reply may refer
to a shared job on the same task.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river peer reply "$peer_request" \
  --at 1 --outcome answered --summary 'The sample matches the calendar schema.'
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex peer show "$peer_request"
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex coordinator import "$peer_request" --at 2
```

The local delivery record prevents a repeated import into the same native
conversation. Use `coordinator import-status` to inspect a delivery after
client interruption. If the daemon did not confirm it, inspect the native
conversation before recording the outcome with `coordinator reconcile-import`.

For automatic delivery, the sender marks one pending request at its current
revision. The recipient opts in to one marked request from that teammate about
the named task. A coordinator with Dashboard project tools can mark its own pending request
with `route_peer`.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex peer route "$peer_request" --at 1
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river coordinator peer-route start --from alex --task examples
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river coordinator peer-route status
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river coordinator peer-route stop
```

The route checks that the recipient's original Grok or OpenCode coordinator
is idle and free of pending input. OpenCode uses its native queue, so a turn
that starts during admission can finish before the peer request runs. The
route uses the same private delivery record as manual import and retains
the selected delivery mode for confirmation. Rerun the same `peer-route start`
after an interruption to check or restore that route. If the daemon retained
the exact receipt, recovery records its outcome without submitting again.
The receipt confirms native admission. Use `peer show` to read the reply.
When the receipt is unavailable, inspect the native conversation and use
`reconcile-import`. Stopping withdraws permission for another send. A delivery
already claimed can still settle, and teammates can handle requests manually.

Open `project attention` for agent input requests, worker interruptions,
missing worktrees, open reviews, failed checks, merges awaiting assignee
verification, and incoming peer requests.
Use `project attention --watch` to follow the queue or `--watch --after` with
the last activity revision to resume it. Read an agent's private request on
the worker client with `project job JOB_ID --local`.

### Ask a teammate to review an exact revision

Read the current review epoch, base, and head with `project review-history`.
Send those values to the named reviewer with the linked job ID.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex peer request-review "$job_id" \
  --to river --epoch "$epoch" --expect-base "$base" --expect-head "$head" \
  --note 'Review the export tests on this revision.'
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river peer inbox
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river peer review "$peer_request"
```

The inbox shows the selected PR and revision to the sender and reviewer.
The reviewer opens the exact diff and retained CI evidence using their own
GitHub CLI access, then can answer with `peer reply`. When an open PR moves,
the old handoff is marked superseded. It can still open its exact comparison
while that review epoch remains in history. Send a fresh review request for
the revised commit. An unavailable inbox label means the current linked
review is closed or no longer available.

If the response to `request-review` is interrupted, repeat it with the
printed `--request-id` and the original fields. Exact replay returns the
original handoff even after the PR advances. The command also accepts the
original recipient's member ID as `--to`. Creating a handoff only updates
the project. Review and merge actions remain subject to GitHub authorization.

### Report a task blocker

A teammate can record a human decision or dependency needed for an open task.
Open blockers appear in project and task attention, including tasks awaiting
their first worker. Choose a request ID once and reuse the same ID and note if
the response was interrupted.

```sh
blocker_id=$(uuidgen)
tokn-coordinator project blocker report examples --id "$blocker_id" \
  --note 'Choose the calendar format before the next review.'
tokn-coordinator project attention
tokn-coordinator project blocker resolve "$blocker_id" --note 'Use iCalendar.'
tokn-coordinator project task examples
```

The project's owner, current task assignee, or original reporter can resolve
the blocker. The task view retains the original report and the attributed
resolution. An unresolved blocker remains in attention until someone resolves
it, even if the task is marked complete.

### Follow a task through review

`project task` shows the current assignment and handoffs, workers and their
checkout summaries, linked PRs and observed CI, artifact summaries, and
attention items for one task.

```sh
tokn-coordinator project task examples
tokn-coordinator project task examples --watch
tokn-coordinator --json project task examples --watch --after "$project_revision"
```

Save the revision printed by the task watch to resume after a disconnect.
JSON watch prints one scoped snapshot per line. The cursor follows the
project's activity revision, so updates to other tasks can advance it.

Use a job ID from the task view to inspect the worker. The launching runner
can add `--local --watch` to follow the worker's private output and input
requests. For a fresh input request, the owner's attention action opens the
worker's terminal answer prompt on that runner. Read an artifact by its
displayed ID with `project artifact show`.
Use the linked PR's displayed base and head for an exact review with your
local GitHub CLI account. On a client running the CI watcher, `ci status`
shows when it last sampled the PR.

Attention identifies a confirmed unavailable worker and an overdue worker
report separately. The project host flags an overdue report after 45 seconds
without a new observation. The task view retains the last confirmed worker
and worktree state. The next accepted report clears the flag for that job.

```sh
tokn-coordinator project job "$job_id"
tokn-coordinator project ci status "$job_id"
tokn-coordinator project review "$job_id" --expect-base "$reviewed_base" \
  --expect-head "$reviewed_head" --diff
```

### Replay task history

```sh
tokn-coordinator project timeline examples --watch
tokn-coordinator --json project timeline examples --after "$last_revision"
```

The timeline records the shared changes accepted by the project host,
including assignments, blockers, worker report freshness, checkout observations,
linked PRs, CI, feedback counts, and artifact decisions. It keeps their order
across host restarts and lets a teammate catch up after a disconnect. Use the
batch's `through_revision` as the next cursor. JSON watch writes one batch per
line.

Blocker events identify the blocker and the teammate who reported or resolved
it. Read the notes in `project task`. A host expiry event groups the stale
worker reports for one task and has a null `reported_by`. The first accepted
report after expiry records recovery, including the new observation when it
changed.

The host keeps up to 256 recent events across the project and evicts older events
so timeline growth does not prevent other project changes. If a cursor predates
the task's retained activity, the response reports a `history_gap` and an
`available_after` revision. Attention events begin after the host upgrade.
Older clients receive the timeline events they support. When upgrading a
client, reread retained history to see attention events behind its old cursor.
Native session IDs, local checkout paths and message content stay in their
existing private or explicitly shared views. A host rollback requires a
project state backup from before the upgrade to state format 9.

### Prepare a worktree for an assigned task

Preview a new linked Git worktree from an existing checkout on the assigned
teammate's machine. Choose the destination, new branch, and a base ref available
in the source repository. Preview shows `origin` when configured. Use `--remote`
to select another configured remote. A repository without remotes can use a local
base branch.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex prepare-worktree examples \
  --from ../project --destination ../export-examples --base origin/dev \
  --branch export-examples --preview
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex prepare-worktree examples \
  --from ../project --destination ../export-examples --base origin/dev \
  --branch export-examples --at "$board_revision" --request-id "$prepare_request_id" \
  --expect-target "$target_fingerprint"
```

Copy the board revision, request ID, and fingerprint from the preview. In JSON
they appear as `board_revision`, `request_id`, and `target_fingerprint`. The
confirmation checks the current assignment, board revision, and Git selection
against the preview. A confirmed request returns a local receipt with the
prepared checkout and branch. Retry the same confirmation to recover that
receipt.

Preparation reads the existing local refs and keeps the new branch, checkout,
and receipt on the teammate's machine. To start a worker, use a dispatch
preview with the prepared destination as `--cwd`.

### Dispatch from the live project

The assigned teammate previews an existing checkout and starts a worker on
their own machine. The preview shows the task assignee, provider, repository,
branch, worktree, head, base commit, and whether the checkout is dirty. It
proposes a job ID and leaves the project board and worker state alone.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex dispatch examples \
  --source pi --cwd ../export-examples --base origin/dev --preview
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex dispatch examples \
  --source pi --cwd ../export-examples --base origin/dev \
  --request-id "$request_id" --at "$board_revision" --expect-target "$target_fingerprint"
```

Use the proposed ID, board revision, and target fingerprint shown in the
preview. With `--json`, those values appear as `request_id`, `board_revision`,
and `target_fingerprint`. If the board or target changes before the worker
launches, inspect the current target again. A dirty preview records the dirty
status of the checkout. Review any uncommitted changes separately.

Copy the job ID from dispatch or `project task`. A teammate can inspect it
with `project job JOB_ID` or follow the task with `project task TASK --watch`.
The worker client publishes its native status, checkout commit and dirty
state, and an indicator when the agent needs input. The observer keeps
running after dispatch exits and resumes publication when the project host
reconnects. Use `project observe JOB_ID` on the worker client if its observer
needs to be restarted.

Use `project job JOB_ID --local --watch` on the launching client to follow the
exact worker's private output and pending requests. Add `--json` for a stream
of snapshots, including the interaction IDs needed by `project answer JOB_ID`.
The watch reconnects to the local daemon and verifies project access on the
original runner. It pauses private updates while the project host is unreachable.
Use `project job JOB_ID --local --json` for a single snapshot.
The same client can use `project send JOB_ID --prompt ...` and
`project stop JOB_ID`. Answer uses the JSON format described below.

Keep the `request_id` from the answer JSON. If the command disconnects or the
prompt clears before you see the result, use the original runner and profile:

```sh
tokn-coordinator project --profile "$profile" answer-status "$job_id" --request-id "$request_id" --json
```

The command reads the exact worker's answer receipt without re-entering the
answer. Confirmed evidence stays local to the runner. An identical repeat of
`project answer` reads the original result. A changed interaction or response
requires a different request ID. An `unknown` result means the daemon cannot
confirm delivery. Inspect the original worker before making a new decision.
Pi retains a reply confirmed to Tokn Coordinator and reports `unknown` if that reply was
lost. The private record stores fingerprints and outcomes, and shared task
views continue to show whether the worker needs input.

Retry the same pinned dispatch to recover its original job, including after
a handoff or a commit created by a launched worker. Without
`--request-id`, the first job for that task has a stable ID on this runner.
Pass a fresh UUID when deliberately starting a new job. Profiles authorize
access to the shared board. A job's local binding belongs to its launching
runner, and the public job contains typed observations only.

After an interrupted dispatch, inspect the request from the preview on the
original profile and runner before deciding whether to retry:

```sh
tokn-coordinator project --profile "$profile" dispatch-status examples --request-id "$request_id" --json
```

The command shows the saved checkout and whether the project confirms the
admission. If the host is unreachable, the result contains only the original
local dispatch and reports that the project is unavailable. With confirmed
admission, the daemon receipt can show whether native creation is still in
progress or has an identified session. An unavailable receipt means the
command could not confirm the native outcome. Retry the same dispatch to
recover its original request. Launching a worker for the first time requires
the current task assignment.

Run `project worktree JOB_ID` on the launching client to inspect the saved
target, the current Git checkout, and whether the checkout is active, changed,
dirty, missing, ready, or safe to clean up. Cleanup eligibility requires a
closed task, an inactive worker, a clean, unlocked linked checkout, and a base
that contains the exact job HEAD or the verified merge commit of its PR. The
command reports the current evidence without changing the worktree.

### Dispatch from a Git board checkout

Preview the Git checkout before dispatching a task. Use an existing checkout
with a commit and a local or remote-tracking base branch. The preview shows the
exact HEAD and base commit, branch, checkout, and whether there are local edits.

```sh
tokn-coordinator target --cwd ../export-examples --base origin/dev
tokn-coordinator dispatch examples --as alex --source pi --cwd ../export-examples --base origin/dev
tokn-coordinator job examples --as alex
```

`dispatch` uses the daemon's configured runtime for the selected provider. Use
`--source opencode` for OpenCode. `--expect-head` can require the same commit as
the preview. A managed session belongs to the daemon and can outlive the Tokn Coordinator
client. `job` re-reads the exact creation receipt and, once the daemon knows the
session key, its current control availability. It reports saved dispatch data
even when the worktree or daemon cannot be reached. Open the same session in
the Tokn Viewer or use `tokn-session show` with the provider and native ID to
read the transcript.

Repeating a dispatch with the same task, target, provider, and prompt reuses the
previous request. `--request-id` can replay an earlier request or start an
explicit new one. Use `job --request-id <uuid>` to inspect that attempt.
Daemon-backed jobs keep their dispatch metadata, private session data, and
working-directory paths in the local run directory.

### Watch and control a job

To answer from a shared task, take the job ID shown by attention and run the
command on the client that launched the worker.

```sh
tokn-coordinator project --profile "$profile" answer "$job_id" --interactive
```

Choose from the live request's numbered options and type `yes` at the final
prompt to send the answer. Use `q` at the choice prompt or decline at final
confirmation to leave the request pending. Tokn Coordinator rechecks the original
worker and the displayed request before sending. If it changed, reopen it.
Tokn Coordinator prints a private answer request ID before submitting it. Use `project
answer-status JOB --request-id ID` to recover the result after an interruption.
Other teammates see which worker needs input and who owns it. The question,
permission details, choices, and answers stay with the runner. Secret
questions and multiline Pi editor dialogs use the protected JSON input path.

Follow up or stop the same project worker with `project send JOB` or
`project stop JOB` on its original runner.

Tokn Coordinator prints a private Stop request ID before it asks the daemon to stop the
worker. You can supply the ID in advance and use it to check the original
request after a lost reply.

```sh
tokn-coordinator project --profile "$profile" stop "$job_id" --request-id "$stop_id"
tokn-coordinator project --profile "$profile" stop-status "$job_id" --request-id "$stop_id"
```

Use `project coordinator stop` and `project coordinator stop-status` with the
same flags for the private coordinator. Reusing a saved ID checks its original
request without stopping another turn. When the native daemon still has the
exact acknowledgement, Tokn Coordinator recovers it and keeps the result across daemon
restart. A missing acknowledgement remains `unknown`. For Stop during managed
creation, Tokn Coordinator depends on the original response for confirmation. Use the
worker or coordinator watch to see when the runtime has settled.

```sh
tokn-coordinator watch examples --as alex
tokn-coordinator send examples --as alex --prompt 'Check the sample against the brief.'
tokn-coordinator stop examples --as alex
```

`watch` follows the selected job's live state, worker output, and human requests.
It refreshes from the daemon when a new client connects or an event stream
reconnects. Add `--json` to receive one JSON update per line. `job --json` gives
one current snapshot, including the exact identities and choices advertised by
pending requests. `send --delivery steer` requests strict active-turn steering
and `send --delivery queue` requests a queued follow-up where supported. The
daemon reports whether it accepted the action. When delivery is uncertain,
inspect the job before sending again.

`answer` accepts a JSON object on standard input. Use a fresh UUID for the
response and copy the live IDs and choices from `job --json` or `watch --json`.
The command's `--request-id` selects the dispatch attempt if the task has more
than one. The answer's JSON `request_id` identifies the human response.
For an RPC permission request, use `type: "rpc"`, `request_id`, `runtime_id`,
`instance_id`, `interaction_id`, and a `response` object with
`{"type":"permission","decision":"allow_once"}` or the advertised deny choice.
For a Pi dialog, use `type: "pi"`, `request_id`, `dialog_id`, and a `response`
object with the dialog's `value`, `confirmed`, or `cancelled` field. Keep secret
answers in the input stream and out of shell arguments and shared board files.

### Open a pull request from the worker

On the original worker client, choose the clean checkout commit and the exact
commit on the remote base branch. Preview the GitHub repository and commit
pair, then repeat the command with its request ID and target fingerprint.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex open-pr "$job_id" \
  --base dev --expect-base "$selected_base" --commit "$worker_commit" \
  --title 'Add calendar export' --preview
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex open-pr "$job_id" \
  --base dev --expect-base "$selected_base" --commit "$worker_commit" \
  --title 'Add calendar export' --request-id "$pr_request_id" --expect-target "$target_fingerprint"
```

The confirmation uses your Git and GitHub CLI credentials. It publishes the
worker branch only if it is absent and accepts a branch already at the selected
commit. A private receipt ties the request to one PR. If the creation response
is lost, retry the same request to look up that PR by its marker. Tokn Coordinator keeps an
uncertain request pending when it cannot find the PR. A created PR whose commits
have changed needs inspection before linking.

### Review a live project job

Use `link-pr` for a PR you opened separately. Teammates review the linked PR using
their own GitHub CLI accounts. Reviewing publishes a CI summary to the project
for the exact head and base that were inspected.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex link-pr "$job_id" --pr 42
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river review "$job_id" --diff
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river feedback "$job_id" \
  --expect-base "$reviewed_base" --expect-head "$reviewed_head" \
  --note 'Cover the empty calendar in the export test.'
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex deliver-feedback "$job_id" "$feedback_id"
```

A confirmed PR link appears in project and task attention while CI is still
unobserved. Open the live review to sample it. When exact evidence is shared,
attention can open the diff pinned to that base and head.

If another client refreshes CI for the same review epoch while an exact diff
is loading, Tokn Coordinator returns the patch with the latest shared CI summary. In
JSON, `checks_superseded: true` means the local sample in `snapshot.checks`
differs from the shared result in `shared.evidence`.

Feedback belongs to the inspected commit pair. A base or head change starts
a new review epoch and keeps earlier notes on their original epoch. The worker
client checks the PR and its local checkout before delivering a note to the
original native session. It prints a delivery action ID before claiming the
note. If the command is interrupted, use that ID with the same runner profile
and local state directory.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex recover-feedback "$job_id" "$feedback_id" \
  --action-id "$delivery_action_id"
```

Recovery reads the saved outcome or the original daemon receipt and can settle
feedback from a previous review epoch. A confirmed non-send makes the note
eligible for a new delivery on its current review. An unresolved receipt
remains visible to the runner. For an older claim without local recovery data,
or when the receipt remains unresolved, inspect the original session and use
`project reconcile-feedback` to record the observed outcome.

Use `review-history` to list the current and up to four previous review
epochs for a job, newest first. Each epoch shows the exact base, head, and
last recorded CI. The host may trim older epochs when the project store
reaches its size limit. Pick an epoch from the list to read its diff.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river review-history "$job_id"
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river review-history "$job_id" \
  --epoch "$review_epoch" --diff
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river review-history "$job_id" \
  --epoch "$review_epoch" --comments
```

Listing history reads project data. Opening a diff also requires the reader's
own GitHub CLI access and the commits to remain available on GitHub. History
starts with the review evidence present when the project host is upgraded.
Use `project review` to refresh the live review before submitting feedback,
approval, or a squash request.

The `--comments` option includes the diff and the linked PR's inline
discussion. It uses one active GitHub CLI account for the entire read and
rechecks the PR and project access before displaying the result. On the
current verified pair, Tokn Coordinator reads the PR diff and labels matching GitHub
line and range anchors as current. Earlier pairs use the exact commit
comparison. Historical anchors report GitHub's original commit and line
without assuming placement on that comparison. File-level comments and
comments without a usable anchor remain visible. Comment bodies stay on
the reviewing client, and this command does not publish CI or review state.

### Route one review note to its worker

The person running the original Grok worker can authorize one note from a
named teammate for the exact inspected PR commits. The reviewer opts in on
that note. The route runs in the background on the worker's client. It waits
until the verified worker is idle and delivers through the original native
session using the worker's existing tool permissions.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex feedback-route start "$job_id" \
  --from river --expect-base "$reviewed_base" --expect-head "$reviewed_head"
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river feedback "$job_id" \
  --expect-base "$reviewed_base" --expect-head "$reviewed_head" \
  --note 'Cover the empty calendar in the export test.' --route-to-worker
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex feedback-route status "$job_id"
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex feedback-route stop "$job_id"
```

The route is tied to an open task, the active reviewer, the verified worker,
and a clean checkout matching the reviewed base and head. Inspect and
authorize the next revision separately. Ordinary feedback stays queued for
manual delivery. If a routed note's outcome is uncertain, Tokn Coordinator looks up
the original input receipt. Use `project reconcile-feedback` after verifying
the native session if the daemon no longer has a conclusive receipt.

To recover the queue receipt after losing a feedback response, use the request
ID printed before Tokn Coordinator sends the note. The original reviewer can read its
delivery status from the project host, even after the PR moves or GitHub is
unavailable.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river feedback-status "$job_id" \
  --request-id "$feedback_request_id"
```

Repeating `feedback` with that ID, the original note, base, head, and routing
choice returns the saved receipt. Use `--expect-epoch` with the epoch from
`review-history` to pin a new submission to that exact review, even if a pair
of commits returns in a later epoch.

### Publish the worker's next revision

The launching teammate inspects the worker's commit and runs
`publish-revision` from their client. Use the full base and head from the
previous review and the full commit from the original, clean worker checkout.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex publish-revision "$job_id" \
  --expect-base "$reviewed_base" --expect-head "$reviewed_head" --commit "$worker_commit" --preview
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex publish-revision "$job_id" \
  --expect-base "$reviewed_base" --expect-head "$reviewed_head" --commit "$worker_commit"
```

The named remote defaults to `origin`. Its fetch and push destinations must
both identify the linked GitHub repository. Publication advances only the
linked head branch, and only if it still points at the reviewed commit. Tokn Coordinator
reads the remote head back and shares CI once GitHub confirms the new PR
revision. If the shared review is pending, inspect the PR and resume with the
same arguments when GitHub shows the expected base and commit. A rerun with
the commit already on the remote confirms it without pushing again.

After reviewing the next revision, an authorized teammate can submit the
GitHub review and request a squash merge using the base and head shown in
that review. Copy both commit IDs from `project review`.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river review "$job_id" --diff
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river review-action "$job_id" \
  --expect-base "$new_reviewed_base" --expect-head "$new_reviewed_head" --event approve
```

Tokn Coordinator saves the review request on the reviewer client and prints
`GitHub review request UUID` to stderr before submission. If the response is
lost, list the saved requests or inspect the specific request. Use the original
teammate profile, state directory, and GitHub account.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river review-action-status "$job_id"
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river review-action-status "$job_id" "$review_request_id"
```

The exact status command can verify the original GitHub submission by request
ID. In JSON, `historical` is `true` for an older review revision, `false` for the
current revision, and `null` when the current revision cannot be verified.
An inconclusive lookup leaves the original outcome unconfirmed. You can also
recover its `review-action` result by adding `--request-id "$review_request_id"`
and matching the original job, base, head, event, and note. A supplied request
ID is for recovery only. Receipts stay local to the project member and are
tied to the GitHub account used for the request. Tokn Coordinator appends an HTML comment
with the request ID to the GitHub review body. The note and comment together
must fit the 64 KiB review body limit.

To share a confirmed approval or change request with teammates, use the
original project profile, state directory, and GitHub account.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river share-review-decision "$job_id" \
  --request-id "$review_request_id"
```

Tokn Coordinator shows who reported the decision, which decision they reported, and the
exact epoch and commit pair it covered. `project task` shows reports for the
current revision. `project review-history` shows reports for retained
revisions, and `project timeline` records each publication once. The review
note and private request ID stay on the reviewer client and GitHub. GitHub
still governs current approvals and merge eligibility.

Request the merge against the exact passing revision you inspected.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river merge "$job_id" \
  --expect-base "$new_reviewed_base" --expect-head "$new_reviewed_head"
```

GitHub applies the repository's rules to the local account that requests
review or merge. After GitHub reports the merge, Tokn Coordinator reads the resulting
commit and checks that its only parent matches the selected base. If the base
advanced before GitHub merged, the command reports the merge commit and its
actual parent. The project can still show that GitHub merged the PR. JSON
success includes the reviewed commits, verified merge parent, and whether
the shared review was updated.

If the merge response was interrupted, inspect the selected pair with the
read-only status command.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river merge-status "$job_id" \
  --expect-base "$new_reviewed_base" --expect-head "$new_reviewed_head"
```

Status shows the saved local attempt, any available result for its GitHub
request, and current evidence from the linked PR. For a reported merge, it
compares the PR head to the reviewed head and checks the merge commit's sole
parent against the reviewed base. Use the original project profile and state
directory to see its saved attempt. A teammate's client may have no local
receipt and can still read the PR evidence through its own GitHub authorization.

To resume verification, repeat `merge` with the same base and head.
The client uses its saved GitHub request ID or the linked PR to resume
verification. If receipt of the original request is uncertain, it checks for
a reported merge before it can confirm the result. For a queued PR, rerun the
command when GitHub shows the merge. A merge performed outside this client
can be verified against the same head and parent.

Once the shared review shows the merge, the current task assignee sees
**Merged PR needs verification** in project and task attention. Each suggested
command pins the linked job, a retained open review of the merged head, the
reported merge commit, and the current board revision. If the same head was
reviewed against multiple bases, select the intended review epoch. When attention
has only the reported merge, it links to `project review-history` so you can
inspect the retained pairs. The upgraded project host supplies the retained
pins to compatible clients.

```sh
tokn-coordinator project complete-integrated examples --job "$job_id" --epoch "$review_epoch" \
  --expect-base "$reviewed_base" --expect-head "$reviewed_head" \
  --expect-merge "$merge_commit" --at "$board_revision"
```

The assignee's client reads the linked GitHub PR and the merge commit. The
commit's sole parent must equal the selected review base, even if the base
branch has since advanced. The project checks the assignee and shared review
evidence, then records the assignee's verification with the worker job, PR,
review epoch, and commit IDs in task progress and the timeline. The original
assignee can repeat the exact request to recover the stored completion after reconnect.
Use `project worktree JOB` on the original runner to check cleanup eligibility.

The project stores the shared PR link, observed CI, and teammate feedback.
Full diffs, GitHub reviews, and credentials are handled by the reviewer client.

### Follow CI in project attention

Start a background CI watch from a teammate's client that can read the linked
PR through its local `gh` account. Any joined teammate can follow the resulting
updates in project attention.

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river ci start "$job_id"
tokn-coordinator project --profile ~/.tokn/swarm/profiles/alex attention --watch
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river ci status "$job_id"
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river ci stop "$job_id"
```

The watcher continues after the command exits and after the worker stops. It
publishes the CI summary for the verified base and head pair and moves to a new
review epoch when that pair changes. Project attention, task history, and the
Viewer's pull request card show a bounded list of failed check names and
outcomes for the observed revision. Teammates can read those names with their
teammate profile.

While GitHub or the project host is temporarily unavailable, the previous
verified evidence stays visible. Use `ci status` on the watcher client to see
when it last refreshed. Project `watch` and `attention --watch` resume from the
last displayed revision after a temporary host outage.

### Inspect a check attempt on the reviewed commit

For a CI failure, copy the **Inspect check attempts** command from project or
task attention. The command carries the job, review epoch, and exact base and
head. Use `project review-history JOB` to find earlier retained pairs.

```sh
tokn-coordinator project --profile "$profile" ci inspect "$job_id" --epoch "$review_epoch" \
  --expect-base "$reviewed_base" --expect-head "$reviewed_head"

tokn-coordinator project --profile "$profile" ci inspect "$job_id" --epoch "$review_epoch" \
  --expect-base "$reviewed_base" --expect-head "$reviewed_head" --check-run "$check_id"
```

Select `--check-run` or `--status-id` using the ID from the list. Names may
repeat across attempts. The detail can show a check's title, summary, text or
status description, plus its provider link when available. [GitHub check runs](https://docs.github.com/en/rest/checks/runs) · [GitHub commit statuses](https://docs.github.com/en/rest/commits/statuses)

Details come from your local GitHub CLI account and stay on your client.
Tokn Coordinator rechecks project access before displaying them. Earlier retained
revisions are labeled historical, and inspection leaves the shared CI
sample untouched. Provider links are shown for you to open separately.

### Restore watchers after restarting a client

```sh
tokn-coordinator project --profile ~/.tokn/swarm/profiles/river recover-watchers
```

Run this on each restarted client with its original profile, local state
directory, and Tokn daemon home. It restores observers for jobs launched by
that runner and checks-only CI watches that profile enabled. It verifies the
current project access and the original job or PR binding. A subsequent call
reports already-running watchers, and a stopped CI watch stays stopped.
The report includes individual dispositions for terminal work, revoked access,
changed bindings, and temporary failures. Recovery only reads existing native
worker state and publishes progress and CI observations.

If a job has been admitted and its first worker report is overdue, the task
and attention views keep the job visible with its observation still empty.
The host checks for expiry after the 45-second grace period. The original
runner can restore reporting for one job with `project observe JOB` using
its original profile and state directory. The first accepted observation
clears the overdue flag on the same job.

### Inspect a local job's GitHub pull request

Link the PR once the job's worktree is on the corresponding branch and
commit. This uses the local `gh` CLI and the account already configured there.

```sh
tokn-coordinator link-pr examples --as alex --pr 42 --remote origin
tokn-coordinator review examples --as alex --diff
```

The review shows the PR's current base and head commits, the diff for those
commits when requested, and the CI observations published for that exact head.
Review notes retain the commit they cover.
Use `--expect-head <sha>` when reopening a specific revision for review. The
link is stored with the local job, so the review remains readable when that
worktree is unavailable.

### Run the original Grok batch workflow

Give each worker a working directory. Supply existing checkouts or worktrees
when the agents need source code. The paths below are examples. Make sure they
exist before starting the workers.

```sh
tokn-coordinator run --as alex --job examples=../export-examples --job review=../export-review
tokn-coordinator runs --as alex
tokn-coordinator continue --as alex review --prompt 'Recommend a test for each edge case.'
```

Workers in a batch need separate working directories. Each result retains the
native session ID so you can inspect it with `tokn-session show --source grok`.
If one worker fails, the batch lets the others finish and gives each attempt
its own outcome. Use `runs` from another terminal to inspect an active batch.
If a turn was interrupted or failed, inspect its session before choosing what
to do next. `run` starts a fresh session. `continue` requires the task's most
recent attempt to have completed and reuses its exact session and working directory.

To pass the review to River, share the relevant findings in a handoff note.
Commit and share the updated task file using your normal Git workflow.

```sh
tokn-coordinator handoff review --as alex --to river --note 'Please review how all-day events and time zones interact.'
git add .swarm/tasks/review.json
git commit -m 'docs: hand off calendar export review'
```

After bringing that commit into their checkout, River can see the assignment
and launch their own worker with the saved brief, task, and handoff notes.
An already-running turn keeps running after a handoff.

```sh
tokn-coordinator status
tokn-coordinator run --as river --job review=../river-export-review
tokn-coordinator complete review --as river --note 'Added coverage for all-day events across daylight saving time.'
```

Commit the updated task to share its completion note with teammates.
Edit `brief.md` inside the board to update the context future workers receive.
Use `--workspace <directory>` for a board outside the default `.swarm` directory.
Use `--json` for structured command output.

## Data in the Git board and local runs

Existing projects keep their `.swarm` Git board and saved teammate profiles.
Use the new `tokn-coordinator` command with those same files and directories.
The Git board contains the project ID, brief, task prompts, assignments, and
handoff and completion notes. Review them before committing. Git provides
synchronization and access control for this workflow. If teammates update the
same task in separate checkouts, resolve the resulting Git conflict before
running the task. In Git board commands, the caller supplies the teammate label.

Native session IDs, working directories and captured results are stored locally
under `~/.tokn/swarm` by default, keyed by project and teammate. `--state-dir`
can select a different local path outside Git and the shared board. Workers use
ordinary local Grok execution permissions. Their working directories keep task
edits separate when the supplied checkouts are separate. Agent filesystem
access follows the provider's own configuration.

The configuration variables are `TOKN_COORDINATOR_STATE_DIR`,
`TOKN_COORDINATOR_SESSION_BIN`, and `TOKN_COORDINATOR_GROK_EXECUTOR`. Each
also accepts the corresponding `TOKN_SWARM_*` spelling as a fallback.
