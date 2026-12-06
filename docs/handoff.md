# Handoff

Read `AGENTS.md` first for the project goal, stable architecture, and working rules. This file tracks volatile implementation status and context a future AI would otherwise need to rediscover.

## Current Status

`tokn-coordinator` is the project CLI built on `tokn-session`. Teammates share
a brief, tasks, and handoff notes through Git. They can launch parallel local
workers, inspect their results, and continue the exact native sessions.
Dashboard is the team workspace in the Viewer desktop app. Existing project
boards, profiles, and receipts work with the renamed CLI.
[Tokn Coordinator](../crates/coordinator/README.md)

Coordinator and Dashboard use `tokn-session-sdk` on the unified local daemon
API. Worker dispatch still pins the original checkout and request ID. Scoped
Grok and OpenCode startup, and exact answer and Stop receipt lookup, use
authenticated local calls. Existing follow-up records retain their intent
fingerprint. New records also save the SDK's message fingerprint for passive
receipt recovery.

Tokn Coordinator also previews Git worktrees and bases, dispatches through the local Tokn
daemon, and recovers exact receipts and session control status across CLI
invocations. The local dispatch record links the task to the Git target and
daemon request before launch. A loopback project service imports the Git board
and keeps a live brief, member roster, tasks and handoffs. Teammates redeem
one-use invitations into distinct profiles pinned to the project host.
Project watches reconnect by revision and recheck membership on every update.
The local Tokn Viewer desktop sidebar opens the Dashboard with an existing teammate profile.
Its typed, window-scoped connection follows shared task and worker activity,
worktree state, linked PR/CI evidence, and artifact decisions. Credentials,
certificate pins, and runner-local records stay in the native backend.
The task view shows who verified a prepared checkout, its exact Git base, and
when it was clean. Once dispatched, the preparation links to the exact worker
and the worker retains that revision after the active preparation clears.
During a disconnect or an expired worker heartbeat, the Viewer labels saved
checkout and worker facts as last reported.
The original runner can open **Inspect local worktree** from its worker card
to read the exact checkout path, current Git status, and cleanup eligibility.
The read uses the existing local worker receipt and the same integration and
cleanliness checks as the CLI, including a read of the linked PR when needed.
An alternate local state folder can identify jobs launched with `--state-dir`.
Switching task or profile or losing the project connection closes the private
inspection.
The worker's **Open PR review** action reads the current and retained review
epochs from the connected project. The selected pair is checked before native
GitHub CLI access and again before returning its diff and inline comments to
the window. The Viewer checks current PR diff bytes against the selected commit
comparison before presenting current comment anchors. Otherwise it displays
the selected comparison with historical or unavailable anchors. Review content
stays on the requesting client. The panel closes when the task, profile,
project connection, or current commit pair changes. Same-pair CI updates
preserve the selection.
Project attention uses the same authenticated snapshot and watch. It opens the
selected task and worker, and the matching current review pin when available.
During reconnect it keeps the last reported navigation available. The
projection carries typed worker and review references for input needs,
blockers, interruptions, failing CI and open reviews.
The current open review can queue a note for its exact job and commit pair.
The async native command verifies the linked PR with the local GitHub CLI
account and reuses the project's existing feedback admission. The author can
check the same typed receipt with project access alone, including after a new
head arrives. The Viewer scopes the request to the original project, member,
and worker while the workspace is open. Grok routing uses the runner's existing
authorization and native delivery receipt.
The pinned review also previews GitHub approval and squash for the current
open revision. Confirmation shows the exact PR, base and head, and local
GitHub account. The native command rechecks the profile and pin before any
forge write. GitHub applies the repository's merge rules. The original
profile and account can check a saved result from the same revision after
reopening the Viewer. A squash reports its verified merge commit and parent.
`SWARM_FIXTURE_WORKSPACE_REVIEW_ACTIONS=1` exercises the flow with Grok over
the isolated SSH fixture and host-built artifacts.
Teammates can publish task artifacts from explicitly selected Markdown, inspect
their contents, and record attributed decisions against their exact revisions.
Project watches include artifact titles and the latest decision. Exact reads
include the fixed body and full decision history.
Each teammate can start and continue a private coordinator through their
client's Tokn daemon. The shared project provides the first brief and the
native session stays with the client. `project coordinator send --task TASK
--at BOARD_REVISION` sends the selected task as reference material alongside
a private outcome from stdin. First delivery checks membership and the board
revision from the task view. Tokn Coordinator records the original intent and native
message fingerprints separately, so `coordinator send-status` and exact
replay can recover the result after a board change. Ordinary private sends
continue while the host is offline. The Grok and OpenCode fixture opt-in is
`SWARM_FIXTURE_TASK_INTAKE=1`. The Viewer task view can send the selected task
and a private outcome to the connected teammate's existing coordinator. It
shows the provider, readiness, and board revision before sending. Reconnecting
can check the original request while the workspace is open, even after task
movement. The project-level setup can start a private Grok or OpenCode
coordinator before any tasks exist. Preview shows the exact local worktree,
repository, branch, checkout and base commits, and selected tool access. The
confirmed start keeps its original request ID through reconnects. A saved
start can check its status after reopening and ask for the original first
message if it still needs admission. The package can restore the coordinator's
local tool broker. The task view can open the connected teammate's recent
private conversation even when the session is outside the Viewer list. It
resolves the exact managed admission and keeps the current runtime's questions
and permissions inside the same window and profile. The private conversation
follows the local SDK observer. During daemon or project connection loss it
retains the last timeline and hides interaction controls. Once the same
profile and native session are verified again, the open conversation refreshes
its history and pending requests without sending input. Losing project access
closes the private view.
`SWARM_FIXTURE_WORKSPACE_COORDINATOR_START=1` runs real Grok and OpenCode
coordinator setup with two profiles and a dropped startup reply.
`SWARM_FIXTURE_WORKSPACE_TASK_INTAKE=1` exercises the Viewer connection's native
intake and recovery using separate profiles and real Grok and OpenCode processes.
Use `SWARM_FIXTURE_WORKSPACE_COORDINATOR_CONVERSATION=1` to check the private
transcript, permission response, profile isolation, and reconnect with real
Grok and OpenCode coordinators.
Full managed snapshots, including
pending dialog input, are delivered on the native event stream. Project
assignees can preview and confirm a new linked Git worktree at a chosen local
base commit. Preparation returns a private receipt. `project
share-prepared-worktree TASK --request-id RECEIPT` rechecks the original clean
checkout, then shares its assignee, repository, branch and exact base in
`project task TASK`. Readiness reflects the last verification. Replaying a
receipt preserves its publication and cannot replace a newer one. Handoff,
completion and membership revocation clear it. Pass `--prepared RECEIPT` to
both the dispatch preview and confirmation to link the resulting job to that
publication. The private checkout and receipt stay with the runner. The
proposed dispatch request ID and target fingerprint pin launch to the preview.
A recorded native launch can be recovered with the same request after the
checkout or assignment changes. Readiness uses project state format 10 and
new wire fields are opt-in for upgraded project clients.
In the Viewer, an assignee can preview a direct launch for an existing local
checkout or the selected shared worktree preparation. The native backend
keeps the exact proof and saves the confirmed intent for same-request
recovery. Window-scoped preview, confirm, and status commands reuse the CLI
dispatch checks. The packaged Viewer executable also serves the detached job
observer, which verifies the original profile and runner and publishes work
after its window closes. `SWARM_FIXTURE_WORKSPACE_DISPATCH=1` exercises this
native API and observer lifecycle over isolated Grok SSH with host artifacts.
`project dispatch-status TASK --request-id ID` inspects a saved dispatch on its
original profile and runner. It distinguishes an unavailable project, an
absent admission, and a confirmed admission. After verifying an admission,
it asks the existing daemon for the exact worker receipt. No worker starts
during inspection. A retry that still needs to launch checks the current
assignment, including after an interrupted unpinned admission.
The detached observer shares worker, attention and checkout states across
client and project-host reconnects. The native receipt, transcript and full
worktree path live with the launching runner. Board edits have a separate
revision from shared progress. The shared review stores its PR link, CI summary
and explicit feedback. Base or head changes leave older feedback in its own
review epoch. Feedback, GitHub reviews and squash requests require the
selected base and head. Teammates use their own GitHub CLI authorization.
`project review-history JOB` lists the current and up to four previous
review epochs, with their exact commit pairs and last recorded CI. Add
`--epoch N --diff` to fetch the retained pair's diff through local GitHub
authorization. This read leaves the live review untouched and requires an
upgraded project host. Persisted history starts in state format 11.
`--epoch N --comments` reads the linked PR's inline discussion with one
verified GitHub CLI account. The exact live pair uses GitHub's PR diff.
Retained pairs keep the commit comparison and label original GitHub
coordinates as historical. The read rechecks both PR commits and project
access before exposing private comment bodies. It leaves shared state untouched.
Use `project peer request-review JOB --to TEAMMATE --epoch N --expect-base BASE
--expect-head HEAD --note NOTE` to hand off a current exact review.
The project derives the task and linked PR from the job. The participants'
inboxes show the pin and whether the open PR has superseded it.
`project peer review ID` opens the exact retained review through local GitHub
authorization. A replay returns the original request without retargeting it.
Explicit coordinator imports include the same pin. State format 15 retains the
handoff, and upgraded V2 clients opt in to its private peer response fields.
Fresh approvals, change requests, and comments use one verified GitHub CLI
credential to check the linked PR and submit the review. After the GitHub
read, Tokn Coordinator rechecks project access and the selected open PR, epoch, and
commit pair before reserving a private request. A same-epoch CI update can
arrive during the check. The original project member and GitHub account can
inspect the saved request with
`project review-action-status` after an interrupted response. Recovery checks
the original submission by ID and reports whether it covers an older revision
when the current review can be verified.
The Grok SSH fixture opt-in `SWARM_FIXTURE_REVIEW_REVALIDATION=1` exercises
member revocation and a superseded review while the GitHub read is in flight.
`project share-review-decision JOB --request-id UUID` lets that same member
and account share a confirmed approval or change request. Teammates see the
reporter and exact commit pair in task progress, review history, and the
timeline. Reports stay with their retained epoch in state format 13. The note
and receipt stay private. GitHub governs merge eligibility.
The project host marks overdue worker reports in the task and attention views
without changing the last observation or job revision. An open job can also
become overdue while awaiting its first report. The host persists its private
first-report deadline across restart and gives eligible legacy admissions a
grace period on the first maintenance sweep after upgrade to state format 12.
The job keeps an empty observation until a report arrives. Confirmed worker
unavailability also appears in attention. A new report clears the stale flag.
The squash command verifies the resulting Git commit's sole parent against
the selected base. Immediately before a fresh request, it rechecks project
membership and the exact selected review. One verified GitHub account reads
the PR, submits the squash, polls GitHub, and verifies the immutable commit.
A private local receipt binds the request to that account for recovery.
Teammates and accounts without that binding can verify the linked PR
independently. Older receipts remain readable with an unknown account.
A merge onto a different parent is reported as a completed remote merge with
different ancestry. Shared review evidence tracks the PR that GitHub reports.
The isolated Grok fixture exercises authorization changes around submission
and original-account recovery with `SWARM_FIXTURE_MERGE_REVALIDATION=1`.
`project merge-status JOB --expect-base BASE --expect-head HEAD` reads the
saved local attempt, any available GitHub request result, and current PR
evidence for the selected pair. The original profile and state directory
can show a saved attempt. Reading its saved admission uses the original
verified account. Each teammate can read the linked PR with their own GitHub
authorization.
The current assignee can use `project complete-integrated` with the exact
job, retained review epoch, base, head, merge commit, and board revision.
The assignee's client verifies the linked GitHub PR and immutable merge parent.
The project attributes the verification and checks the same task, assignee,
retained review, and shared merge observation before closing the task.
State format 14 stores the typed completion separately
from retained review samples. Task and timeline watches show it to teammates.
Exact replay recovers the existing record after a restart or history eviction.
Project and task attention show a reported merge to the current assignee.
The closure command pins a retained open review of that head and the reported
merge commit, then checks the immutable parent against the reviewed base.
Each eligible epoch stays selectable. When the original pair is unavailable,
the item opens review history. State format 16 remembers which retained epochs
were observed open and ready for review, including an epoch whose final sample
is merged. Compatible V2 clients opt in to the pending integration pins.
The Viewer opens the matching retained revision from the assignee's project
attention. Preview verifies the immutable squash parent and shows the board
revision, original commit pair, and worker's shared checkout lineage. The
assignee confirms to record completion. Any teammate can see the attributed
completion after reconnecting, including the original review and worker link.
The exact local checkout remains inspectable by its runner.
`SWARM_FIXTURE_WORKSPACE_INTEGRATION_CLOSE=1` exercises the Viewer path in the
isolated Grok SSH fixture. Use `SWARM_FIXTURE_MERGE_CASE=base_moved` to verify
rejection when the forge actually squashed onto another parent.
An opted-in teammate can publish updates from a detached, checks-only CI
watcher on their client. It follows the exact linked PR independently of the
worker and preserves the last verified evidence on a failed sample. Bounded
failure names and outcomes share the review sample's base and head. Attention,
task history, and the Viewer render them without forge links or logs.
Failed task and project attention also show an exact `project ci inspect` action.
The command reads attempts on that head through one local GitHub CLI account.
It lists stable check and status IDs, including repeated names, and can read a
selected attempt's detail. It keeps retained historical epochs inspectable,
checks project access and PR identity again before showing private details, and
leaves shared review evidence untouched. Provider links stay on the client.
Versioned project responses keep older readers compatible. Project and
attention watches resume their last displayed revision after transient errors.
`project task TASK` opens the current shared task, including its handoffs,
worker checkout summaries, review and CI evidence, artifacts, and attention
items. Its watch resumes from a project revision, which can advance when
another task changes. Attention shows confirmed PR links before the first CI
sample. After a sample, exact review uses the displayed base and head. An
in-flight diff survives a concurrent CI update for its exact revision and
shows the latest shared result. Native controls open on the original runner.
When a worker reports that it needs input, attention links its owner to
`project answer JOB --interactive` on the original runner. The terminal opens
the live permission or question, shows the offered choices and waits for
confirmation. Tokn Coordinator checks the original worker and displayed request again
before saving and sending the answer. Its private request ID works with
`project answer-status`. The shared task shows the responsible runner and
whether input is still needed.
Teammates can report task blockers with a stable ID and resolve the exact
report with an attributed note. Open reports appear in attention and the task
view retains resolutions. Blocker changes advance activity while task
assignment and completion use the board revision.
`project recover-watchers` restores the original runner's job observers and
the profile's enabled checks-only CI watches after a client restart. It checks
the retained bindings and reports the local disposition of each watcher.
The per-task timeline retains typed job, checkout, review, CI and board changes
in the project store. It also records attributed blocker reports and resolutions,
host-detected stale reports grouped by task, and the next accepted observation
after expiry. Notes remain in the task view. Teammates can replay activity from
a cursor after restart. The response reports retention gaps. Older clients
receive the earlier event shapes. The new attention activity begins with the
upgraded host and uses state format 9.
The held-turn Grok SSH fixture also drops the witness's project forward
during runner loss. The witness reconnects and replays the same job from its
saved cursor, while the runner recovers the original session and the held
native input reaches the model once.
The worker client claims and delivers review feedback to its original native
session. Its owner can authorize a background route for one note expressly
routed by a named teammate to an exact PR epoch and live Grok worker. The
runner verifies membership, assignment, and checkout before sending and uses
read-only daemon receipts to settle an uncertain report after reconnect.
Manual `project deliver-feedback` saves the exact action before claiming and
records when it may have submitted native input. The runner can use `project
recover-feedback JOB FEEDBACK --action-id ACTION` to settle the same action
from a saved result or the original daemon receipt. Recovery accepts a
retained review epoch. Delivery reported as uncertain appears in the runner's
attention view. An observed native outcome is saved before the project report
so it can survive an interruption of either connection.
The original reviewer can recover a queued note through `project
feedback-status JOB --request-id ID` with project authorization alone. The
receipt identifies its epoch, commits, and delivery status. Repeating the
original `feedback` request returns a saved receipt before contacting GitHub.
For a new note, optionally pass `--expect-epoch` along with both exact commits.
The original runner can preview the exact worker revision and confirm opening
its first PR. Tokn Coordinator publishes an absent remote branch with an empty-ref lease,
records the GitHub creation intent privately, and uses the request's marker to
recover a lost response. It verifies both commits and branches before linking
the PR. A separate review samples that revision's CI.
The launching runner can publish a chosen clean checkout commit as an exact
fast-forward of the linked PR head. The Git push requires the reviewed head to
still be current. Tokn Coordinator reads back the remote head and updates shared CI when
GitHub confirms the expected base and new head.
Typed peer requests and results have participant-only views and
separate revisions. Each member can import a selected peer message into their
original coordinator with a local delivery record. An active sender can mark
one pending request for routing. The recipient can opt in to one marked request
from that teammate and task into the original idle Grok or OpenCode
coordinator. OpenCode uses native queue delivery to preserve any turn that
starts during admission. The private import ledger retains the exact mode,
so a restarted listener can check the daemon receipt without sending again.
The project attention view
groups worker input, job interruptions, failed checks, reviews and incoming
peer requests. The launching runner can inspect the exact worktree for a job
and assess cleanup eligibility from live worker state, Git registration and
base ancestry. Grok coordinators can opt into session-scoped Dashboard project tools over
reverse ACP. Scoped OpenCode 2.3.2 coordinators use a dedicated authenticated
native server and private local MCP bridge. The bridge checks the reserved
native session ID on each call. Tokn retains per-use native approval and
restores the same managed session. Both providers can plan shared tasks,
exchange peer requests and replies,
and launch workers using a teammate's exact local checkout approvals. They can
read the contents of a selected shared artifact by ID. Native tool permissions
use the existing local controls. `scripts/test-coordinator-docker.sh` runs the
dispatch-to-squash scenario with real Grok processes, separate client state,
loopback model and forge fixtures, and a real bare Git remote. The reviewer
picks up a handed-off task, launches a worker from their own approved
worktree, and returns verification of the exact revision that goes to PR
review. The reviewer selects the verification request in their peer inbox and
imports it into the original Grok coordinator. The fixture checks one native
admission and the original receipt on replay. One authorized worker on the
reviewer's approved worktree verifies the selected commit. The `blocked_ci`
variant exercises an approved head whose required check fails after review.
The asynchronous merge fails without changing the Git refs. The same reviewer
can squash after teammates see CI pass on that head. The opt-in Grok
`--transport ssh` run uses a local OpenSSH fixture
image and separate client network namespaces on an internal Docker bridge.
With no host ports published, the reviewer sees named CI failures, loses
the project forward, and resumes the same task watch to see the passing
head before the local forge squashes it. The reviewer also reads a prepared
worktree after a project restart and traces it to an explicitly confirmed
Grok dispatch. The fixture checks that previews, private paths and receipt
IDs stay local. Default runs share isolated
loopback. The runner also accepts `--provider pi` and `--provider opencode`
for isolated direct dispatch, exact replay, owner input, follow-up, Stop,
and teammate privacy checks. OpenCode adds the two-coordinator planning,
peer and approved-worker scenario. `SWARM_FIXTURE_OPENCODE_PEER_ROUTE=1`
checks scoped automatic delivery and exact route recovery on OpenCode.
With `SWARM_FIXTURE_INTERRUPT_ACTIVE_WORKER=1`,
the Grok fixture stops the reviewer's runner during a held native turn and
checks that teammates can still see the same job and checkout. It replays
the dispatch after restart, verifies that the same native session answers
a fresh prompt, and reads the public interruption timeline from the observer.
With `SWARM_FIXTURE_OBSERVER_OUTAGE=1`, the reviewer watches the same job
through a missed heartbeat and the original observer's recovery.
`SWARM_FIXTURE_FOLLOW_UP_RECEIPTS=1` tests recovery of a lost Grok
coordinator reply, an interrupted worker follow-up, and accepted replay
with the Pi and OpenCode direct workers.
`SWARM_FIXTURE_DISPATCH_RECOVERY=1` holds one Grok SSH dispatch before
admission, after admission, and after daemon submission. It checks
passive status, one native worker on retry, and teammate privacy.
The two-person acceptance run with real GitHub CI remains a subsequent milestone.
Tokn Coordinator's local operator watches use the SDK session observer for an
exact job or private coordinator and refresh on reconnect. Use `project job JOB --local --watch`
on the launching runner or `project coordinator watch` on the coordinator
client. The worker watch pauses while it cannot verify project access. The
private coordinator watch also works while the project host is offline.
Human requests, follow-ups, and Stop reuse the daemon's verified sessions.
Worker and coordinator Stop reserve a private request ID before submission.
`stop-status --request-id ID` or replay with the same ID can read back the
native daemon's exact cancellation acknowledgement and retain it across a
restart. Recovery binds the original project profile and exact worker runner
or private coordinator. A saved ID can only recover evidence, so it cannot
interrupt a later turn. An uncertain creation Stop remains unknown if its
original response was lost. `SWARM_FIXTURE_STOP_RECEIPTS=1` exercises interrupted
Grok worker and coordinator requests and same-ID recovery during a later turn.
During native creation, a startup event can advance the live cache while a
state or pending-request query is in flight. Tokn Coordinator's first input waits for
bounded recovery of those reads on the exact created session. The original
message then uses its durable receipt and is admitted once. The isolated
OpenCode fixture records the worker's creation and replay evidence before
running its separate coordinator scenario.
An unavailable OpenCode activity poll leaves the native event stream open.
The adapter retries the read while continuing to deliver permissions and
progress for the same runtime. A successful activity sample still determines
when the session is idle. A lost event stream still requires runtime recovery.
Worker answers reserve a private intent before delivery. On the original
runner, `project answer-status JOB --request-id ID` checks its exact receipt
even after the prompt clears. An identical retry reads the same outcome, and
the local record retains confirmed evidence across daemon restarts. Grok and
OpenCode can recover a lost reply through the authenticated local daemon.
Pi returns `unknown` when its acknowledgement was lost. Tokn Coordinator does not repeat
an uncertain answer. `SWARM_FIXTURE_ANSWER_RECEIPTS=1` tests an interrupted
submit and a lost native reply with Grok permissions and OpenCode questions.
Tokn Coordinator stores a private fingerprint before submitting a worker or coordinator
follow-up. An exact request ID can inspect the retained receipt without
sending again. `send-status` lists private request metadata or checks a single
request without the message text. A missing native receipt stays unconfirmed.
The private native watch now reports a disconnected runtime's exact retained
instance and session lease count. Readiness asks the operator to inspect the
instance on its host. For OpenCode, private runtime status and recovery also
retain the first disconnect category and the owned process state observed
at that point. Shared task and hosted runtime views omit these diagnostics.
After an explicit stop or detach, a fresh send can
resume the same native session. `SWARM_FIXTURE_OPENCODE_SEND_RECOVERY=1`
exercises that sequence with a worker and a scoped coordinator while keeping
the original pre-admission receipt settled. The ordinary OpenCode peer
fixture records receipt status, same-instance and same-session checks, and
model arrival counts without retaining identities in the diagnostic summary.
Local managed jobs can also link a GitHub PR to the verified checkout and read
its diff and CI evidence by exact commit.

The local desktop’s **Settings → Tools** and `tokn-session tools` group the host
inventory into Tokn, Agents and Common tools. Desktop rows show the default
copy and expand to show paths and available actions. Automatic launches resolve
executable overrides, managed copies, bundled tools and external copies in that
order. Only the current Tokn installation receipt permits an update or removal.
See [Host tools](../crates/tools/README.md).

The shared viewer opens to a session inbox. Its **Needs input**, **Running**
and **Unread** queues filter indexed activity before pagination and include
matching subagents directly. The sidebar shares the active queue, search,
providers and ordering. **Workspace** returns to the inbox. Cmd/Ctrl+K focuses
session search on desktop and opens the drawer on phones. The conversation
header can search loaded prompts. Readers can return to their previous position
after a jump, including across live updates. Loaded earlier turns survive live
refreshes and host recovery: smaller replacements backfill to the oldest loaded
prompt before reaching the timeline. History pages count user prompts across
promptless Codex executions; output arriving during backfill preserves existing
event positions, and header-only prefixes do not create an extra page.
Empty Codex/Pi rollouts keep their indexed headers without background body reads;
their first nonempty revision schedules normal indexing.
User prompts, work disclosures,
agent replies and transient native output share one reading column. The
session title opens metadata and **Show technical events**, which reveals token
usage and routine lifecycle records. Completed bookkeeping-only segments leave
no work disclosure. Codex goal-triggered turns show the authored goal and keep
work together across compaction. The final
reply shows the outcome from a matching completion receipt. Long messages expand
inline, and opening a short work group reveals its operations directly. Run
`pnpm run demo:session` in `apps/viewer` for a mock Codex rollout with a
failing command, a file edit and a successful rerun. Firefox CI exercises
prompt navigation, tool output, inspection, keyboard retries and live appends
at desktop and phone widths and saves screenshots. See the
[viewer workflow](../apps/viewer/README.md#using-the-viewer).

Hubs require account ownership for all machines. Accounts have Hub-specific
usernames and stable UUIDs. Email codes, GitHub OAuth and Apell Account OIDC use
the same renewable 90-day browser session. Providers share the browser flow;
Apell Account verifies the issuer, signed ID token, nonce and UserInfo subject.
On Apell sign-in, a verified email matching a Hub account offers a confirmation
to link to that account and sign in. Providers can also be connected in the Hub
profile. Provider tokens do not persist. CLI and viewer device
approval remains explicit for every sign-in method. Issue and revoke scoped
automation keys in **Hub account**.
Desktop **Start hosting** and CLI `connect` automatically sign in through browser
approval and claim `username:machine` when an account assignment is missing.
The shared Rust account client keeps credentials private and reuses valid saved
logins. Registration proves the host key; `register` remains an explicit script
command. Rename works from the app or CLI, retaining the UUID, keys, and pairings
while retiring the old address. Machines inherit account discovery and reconnect
using the host key. Previously unclaimed encrypted hosts reuse their identities
during automatic registration.
See [Hub accounts](hub.md#hub-accounts-and-cli-login).

Browser account sign-in and direct viewer connection share a responsive,
theme-aware `AuthLayout`. Account email/code/username steps move keyboard focus
to the active field and announce resends. Email verification uses six digit boxes
with automatic advance, keyboard navigation, full-code paste and autofill support.
Loading and connection failures use the same layout; authentication and explicit
CLI approval remain separate from presentation.
Machines is the browser home page. Its top-right account control offers **Sign in**
when signed out, or a username menu with **Profile**, **Settings** and **Sign out**.
Profile, Machines and Hub administration share one browser document and support
Back and Forward. The browser keeps one live machine and its viewer data while
browsing other pages. **Resume** returns to it. Signing out, switching accounts,
or leaving the document clears the in-memory machine workspace. Sign-out also
clears the account roster and invalidates pending refreshes. The signed-in
account page shows profile, CLI access and key metadata by default.
CLI approval, key creation and revocation use native floating dialogs; CLI links
open their review dialog after sign-in but never approve automatically. Dialogs
restore focus, clear drafts/secrets on dismissal and stay open during mutations.
CLI device codes use eight character boxes grouped four-and-four, sharing email
code entry's keyboard and paste behavior while retaining the native code format.

The Hub username is the namespace for an account's machine addresses and its
discovery group. Pairing one host provides the encrypted group reference, and
authenticated opens refresh it for previously paired devices. Discovery and per-host
authorization remain independent. See [discovery groups](hub-pairing.md#discovery-groups).
The shared gallery combines Hub account machines with saved and discovered
machines in the browser, Apell and desktop. Apell and desktop viewers share the
device approval UI and read-only account grant. Apell keeps its credential in
guest secure storage; desktop keeps it in its private client configuration,
separately from credentials used to register and host machines.
Each Hub host UUID appears once. Cards lead with the display name and show the
assigned address, connector status and pairing action. The gear on a paired card
opens a dialog with its saved reference, passkey setup where supported, and Forget.
Opening a paired card uses the saved host key.
A plus tile opens the **Add machine** dialog. Closing it cancels pending pairing
and clears its code.
Discovery shows one entry per username while keeping independently learned
discovery references separate. The Hub explicitly marks references absent from
account discovery as retired; browser, desktop, and Apell remove only that exact
cached reference while preserving machine pins. Empty current groups and network
failures retain references. Opening a saved machine learns its current group.
**Set up discovery** stays collapsed below the gallery.
Group results cache independently across host-list refreshes; removed
groups and Hub changes cancel requests and exclude stale results. Unknown groups
never trigger directory requests.
Initial Hub connections use a focused progress panel. Address entry appears when
needed or after cancellation; failures offer retry or an editable address.
All gallery cards use batched Hub connector presence, including saved UUID-only
machines outside discovery groups. Checks refresh every 15 seconds while visible
and on focus; failures show **Status unavailable**, never an inferred offline
state. Browser, desktop and Apell share the bounded presence contract. The Hub
and connector exchange package versions during the WebSocket upgrade. The
gallery displays the live connector version when the Hub reports one.
Browser and guest WASM builds share compiler path remapping so local builds can
be packaged without embedding workstation source paths.

Desktop and Apell now share the React viewer, resource caches and command/event
contracts through explicit host capabilities. Apell uses the remote-only workspace
and applet bridge; desktop retains local history, hosting, creation and native
services. Phone layout depends on viewport size, not runtime identity. The
standalone Android/iOS Tauri entry, generated project/configuration and mobile
release workflow are removed; mobile delivery uses the `.apel` applet.
Apell shares the Machines page, account menu, profile summary and machine cards
with the browser. Its account credential and durable machine trust are separate.
Account sign-in requires a Hub with viewer-device approval support.
See [the Apell applet](viewer-apell.md) for guest/host boundaries and verification.
Cargo and CI use the merged Apell service revision; the Wasmi test resolves
relative guest paths from the workspace root rather than its crate directory.
Viewer CI packs the complete `.apel` and retains it as an Actions artifact.
Successful main CI publishes stable applet/checksum assets to the rolling nightly
prerelease; serialized publication skips stale commits and updates its tag.
A main-branch manual CI run can also publish the tested artifact to Apell Store
using the versioned Apell action and a trusted GitHub identity.

Local folders discovered in saved session `cwd` metadata now register
automatically across historical providers. Migration 13 preserves
existing registrations as manual and tracks per-provider presence separately
from directory availability. Only complete, stable scans of the same readable
scope can remove a provider's claim; partial reads and unavailable roots retain
the last known state. Verified warm indexes seed folders without reparsing histories. Legacy indexes
first reread lightweight headers because older cwd normalization could change
spaces in paths; no message-body parsing is required.
Indexes created by the early migration 13 development build are recognized by
their exact checksum and schema, then upgraded atomically with the missing
revision table/triggers. Existing rows and application timestamps are retained;
unknown migration drift still fails closed.
The desktop’s **New session** opens an app-only blank conversation. Multiple
drafts retain project/provider/runtime, text and image choices in memory across
session and machine navigation; closing/reloading the window clears them.
Projects view places each draft under its target project (including shared
worktree groups); changing its folder moves the row. Time view retains project
labels, and drafts awaiting a folder remain separately accessible. No
native session or upload starts until the first Send. Opening a draft model
picker can briefly start a metadata RPC process; it never creates or resumes a
saved conversation. Pi, Codex, OpenCode and advertised ZCode choices remain local to each draft,
reset with project/provider/runtime changes, and are revalidated and applied
before its first prompt. DSH uses its runtime default; ZCode defaults remain
available when its runtime has not advertised other choices. Availability, catalogs
and first Send share a host-resolved `RuntimePlan`; an opaque `runtime_plan_id`
pins configuration and project scope without exposing launch configuration.
Stale plans reject before admission. Creation receipts include model identity
without changing legacy default-model fingerprints. Draft IDs never
enter native history/subscription APIs. The first Send uses existing guarded
creation receipts and promotes only verified history with confirmed input;
uncertain/rejected input retains the original draft and checks the same receipt
without replay. Managed Pi now persists its explicit first-input acknowledgement
independently of history readiness; legacy receipts remain unknown. New session
can add a project with an empty registry. See [projects and creation](viewer-projects.md).

Pi, Codex, OpenCode, ZCode, Qoder, Grok Build, and DSH Viewer creation is local desktop only.
Provider/runtime options are checked without starting agents; lazy model catalogs
reuse connected runtimes or close temporary metadata processes after querying.
Automatic prefers a suitable saved default or sole suitable profile, then
discovers local Codex/OpenCode/ZCode/DSH executables through provider overrides or
`PATH`. Explicit profiles never fall back; OpenCode and ZCode profiles must match the
project folder. Creation currently requires host-readable
native history; HTTP/Hub/browser creation remains out of scope.
Drafts link unavailable RPC runtimes to Settings → Agent runtimes and refresh
their options after profile changes or closing Settings, preserving draft input.
`interaction-core::creation` owns durable phases, cancellation and no-replay
receipts; RPC receipts persist the exact resolved plan so retries do not select
a changed default. `runtime` reserves/adopts created targets without an extra
resume. New native ownership is committed at creation or binding dispatch.
A preflight failure releases the attempt's lease, and an uncertain native
reply keeps its owner for recovery. The daemon retries publication for settled
creations with a confirmed native identity and pending history, including
retained receipts after restart.
It emits the verified key to passive subscribers after saving the receipt.
The existing first-input publication loop still handles questions and approvals
that need a session key during admission. Pi uses the same typed resolution
boundary while keeping its existing managed worker and receipt strategy. UUID
provider bindings are shared across both strategies. OpenCode V2 local SQLite history now displays alongside
V1, while only V2 (or receipt-proven new empty sessions) can use RPC control.
See [projects and creation](viewer-projects.md) for configuration and recovery.

Live conversation input, model inspection, callback answers, and cancellation
now route through one Rust `SessionSupervisor`. Codex defaults to app-server
RPC with explicit per-thread Desktop selection; first Send verifies history and
binds/resumes through host-selected runtime configuration. Inspection does not
activate sessions and transport failures never cause fallback or prompt replay.
`codex-adapter` shares executable discovery between the Viewer and CLI
create/append, including the ChatGPT-bundled CLI on macOS. Discovered launchers
keep their invoked name for shim dispatch. CLI `create` preserves piped input
as Codex prompt context. CLI `steer` uses the adapter's App Server connection.
A managed Codex runtime can open a verified plain legacy rollout after a
definitive missing-thread response. Paginated history needs its original Codex
home. A confirmed activation rejection releases a new session lease, so a user
can correct the profile and retry. Archived and missing histories have separate
error messages. Attached runtimes receive only the native ID. On Unix hosts,
an attached Codex profile can use an explicit `unix:///absolute/path.sock`
endpoint. It upgrades the local stream to the app-server WebSocket protocol
and uses filesystem permissions.
Cross-process provider/native-ID leases coordinate RPC, owned Pi, and explicit
Desktop control independently of runtime profile leases. Pi retains its existing
driver; arbitrary Pi history adoption and remote-only RPC history remain
follow-ups. See the
[shared session supervisor](shared-session-supervisor.md) for routing, storage,
capability limits, and ownership.

Shared live orchestration now lives in `interaction-core`: managed-session
receipts/resume/restart/idle policy, message/control admission, native ownership,
route transitions, and configured runtime lifecycle/bind recovery. The core
accepts host/factory traits and does not import viewers or provider crates.
`pi-adapter::managed::PiSessionDriver` owns Pi model-on-send, native dialogs,
stream/error interpretation and workflow deadlines; `pi-adapter::bridge` owns
the independently running Pi bridge protocol. `pi-protocol::rpc` owns native
model/dialog parsing and `pi::verify_session_identity` verifies persisted headers.
The old viewer `managed_pi` module is removed. Viewer composition supplies
configuration, verified keys/projects, authorization, indexing and display DTOs.
Existing commands, Pi behavior and exclusive supervised transport remain.
Managed receipt storage migrates legacy version-one Pi catalogs to version two
with explicit provider identity; the Pi lease namespace is preserved.

Settings → Agent runtimes manages selected-machine Codex/Pi/OpenCode/ZCode/Qoder/Grok Build/DSH
RPC profiles and real managed/attached adapters through the shared Rust registry.
It also inventories live Pi workers, with exact-instance restart. Local
`tokn-session runtime` and Desktop connect to the same per-user Rust daemon.
Either client can start it on demand. It owns the agent connections, local reader,
live state and pending requests across client exit. `runtime status <instance-id>`
inspects an exact runtime after reconnect. `tokn-session daemon stop` drains the
host, reaps managed agents and detaches external connections.

The daemon builds one `ViewerApi` route table for its listeners. The host
assigns each listener a `ViewerAccess` policy, separate credentials, and
separate request and stream limits. Local access serves native commands and
NDJSON events. Hosted access serves SSE with hosted command and share
authorization. Standalone Viewer and registered SSH endpoints use the same
builder with hosted access. See [Viewer API](viewer-api.md).

`tokn-session-sdk` exposes the versioned Viewer API to Rust clients. It covers
runtime profiles and lifecycle, prepared launches and
durable session IDs, typed input receipts, events, and explicit replies to
native questions and permissions. It also lists launch folders and indexed
sessions, reads history through opaque session keys, selects a first-prompt
model, reads live model catalogs, and stages native image input against a
project or bound session. Exact native answers have read-only receipts. SDK
protocol 4 introduced retained input receipt lookup by session, UUID and
exact fingerprint without keeping a copy of the prompt. Recovery checks the
original launch fingerprint, and the private stream signals changes to a
bound session's pending requests. RPC sessions can attach to the exact
recorded session without sending a prompt. On cold attach or Send, a verified
creation receipt selects the original saved profile at its current revision,
or fresh automatic executable discovery if the launch used discovery. Missing
or incompatible saved profiles surface an error before native activation.
SDK protocol 5 adds a revision-fenced OpenCode profile extension overlay. It
preserves private inline JSON and JSONC, replaces same-name MCP and subagents,
and restores the saved profile base when cleared. Saved changes apply at the
next runtime start. Older daemons cannot read profile records containing a
saved overlay field.
SDK protocol 6 can start message delivery and return the daemon's pending
receipt. The same caller can then respond to native interactions before the
provider confirms admission. This uses the existing input ledger and delivery
fences. Ordinary Grok ACP prompts still supply definitive admission through
their terminal replies.
SDK protocol 7 adds an exact read-only comparison for a saved OpenCode overlay.
After an uncertain write, callers can check the current overlay and its revision
without receiving stored configuration values or resubmitting the update.
On an attached Grok Build 1.0.96 runtime with a verified running prompt, the SDK
can send a native `Queue` input alongside the ordinary prompt. Exact queue or
running identity proves admission before terminal completion. Grok's settings
can combine inputs or promote them into active work. Tokn publishes queue
counts for ownership checks and keeps raw queue text private.
Grok uses a session's saved MCP configuration before its first prompt and when
a new instance attaches. Live replacement applies to the current instance.
Apps can separately save or clear the configuration for future attachments.
SDK protocol 8 adds typed custom Grok subagent definitions for the initial
prompt and later attachments. The daemon verifies the exact launch intent,
saves the configuration under the native session identity, and starts
Grok Build 1.0.96 with a private Markdown-only package using its native
`--plugin-dir` option. Native child lookup uses that process registry.
The daemon isolates the exact package and profile revision from ordinary
instances and instances with different definitions. Revision-fenced replacement
and exact comparison apply to saved settings. The next attachment of the same
native ID loads the saved definitions under the `tokn-session:` namespace.
SDK protocol 9 lets an app save Grok's native web search and fetch switch in a
managed runtime profile. The policy applies to a new verified Grok Build
1.0.96 process. A prepared session on that profile can mount an app-supplied
MCP replacement before the first prompt. Profile reads show the saved policy
and revision, and existing instances keep the policy they started with.
SDK protocol 10 adds project-wide Grok overrides for exact built-in names on
macOS and Linux. The daemon claims a free `.grok/agents` destination with a
relative link and publishes versions in an ignored project directory. Revisions
and exact comparisons fence updates. Clear switches to an empty generation so
Grok can fall back to user definitions or the built-in. Existing and externally
replaced project files remain under their editor's ownership.
SDK protocol 11 adds native OpenCode MCP tool permissions and a stock search
switch to the revisioned overlay. One exact action can request approval
without granting access to sibling tools. The overlay keeps OpenCode's native
permission precedence and guards stock search through the tool and explicit
provider search paths. Clearing the overlay restores the saved base.
SDK protocol 12 reads OpenCode MCP server names and connection states from an
observed runtime before session creation. The daemon fences the read to that
instance and its native directory. It returns no provider diagnostics or
connection credentials. MCP readiness is separate from session tool visibility.
SDK protocol 13 adds exact OpenCode session tool denials on shared runtimes.
The launch receipt retains a fingerprint before native creation, and the
daemon checks the session's saved rules before attachment and input. New
OpenCode children inherit the native rules. An external permission edit can
race the native check because OpenCode accepts input through a separate call.
SDK protocol 14 compares one exact saved Grok MCP override after an interrupted
write. It checks the ordered configuration and reports the verified session
key, revision, and match. A saved clear is distinct from an unset override.
The comparison uses already published history and does not attach a runtime.
SDK protocol 15 reads the retained outcome of a live Grok MCP replacement on
its exact native session and runtime instance. Use the original request UUID
and server list. The read can observe an in-flight operation and never
resubmits it. Acknowledgment records Grok's reply for that operation.
SDK protocol 16 reads one named MCP server's native connection state on an
already bound Codex thread. The daemon fences the exact thread and runtime
instance, projects the status without native tool or authentication details,
and sends no prompt or resume. Codex may apply a pending native MCP refresh.
SDK protocol 17 saves a revisioned stock web search policy on managed Codex
profiles. A new runtime supplies the saved override to native thread start and
cold resume, including the verified legacy rollout path. Existing runtimes
retain their launch revision. Codex user and project configuration files stay
under their existing owners.
SDK protocol 18 saves an ordered managed Codex MCP overlay for native thread
start and cold resume. The daemon assigns server names, checks the exact
project's effective native configuration for collisions, and passes private
profile environment references for stdio and streamable HTTP. Profile reads
project only aliases and assigned names. Comparisons identify the saved
revision without opening a thread or returning transport settings.
SDK protocol 19 adds saved managed Codex child roles on Unix. The runtime
owns private role files until it reaps the app-server. Native thread start
and cold resume apply the saved custom roles and same-name stock overrides.
The active instance retains its launch definitions, while profile reads expose
only names and equality comparisons report the saved revision.
First-input admission retries a raced state or pending-interaction baseline
read on the same connected runtime before dispatching the prompt.
SDK protocol 20 adds active Codex children to the live subagent roster. A
bounded native loaded-thread scan projects verified direct children of the
same bound parent and runtime. Ephemeral children and native waiting flags
are visible. The roster advertises the provider's cancellation capability.
SDK protocol 21 adds native child interaction reads and replies through the
exact bound parent. OpenCode Current V2 exposes direct child questions and
permissions. Codex app-server exposes ordinary child approvals and requires
blocking questions to originate on the root thread. An explicit native cancel
decision can interrupt the exact child turn. Runtime events signal that a
possible parent should refresh and native identity is verified at both read
and response time.
Grok Build 1.0.96 uses the same child interaction interface for ordinary tool
permissions. The adapter corroborates the explicit ACP requester with the
child attempt, prompt and pending callback, and rechecks the parent's native
roster before dispatching a response to the original ACP request ID.
Grok Build 1.0.96 also exposes ordinary blocking root questions through the
existing SDK interaction APIs. The adapter correlates the native question
phase with the bound root prompt and uses the original callback to deliver
choices, free text or cancellation.
SDK protocol 22 adds OpenCode Current V2 active direct-child inspection and
native interruption of the exact child's current execution. The OpenCode
interrupt reply acknowledges dispatch and cleanup follows asynchronously.
The SDK can prepare and save a cancellation handle for passive lookup of its
exact retained receipt on the same daemon after runtime retirement.
SDK protocol 23 durably reserves daemon follow-up request UUIDs before
dispatch and saves their admission status in a private SQLite journal. The
exact session and payload fingerprints fence retries across daemon restarts.
Unsettled reservations return Unknown and suppress replay. Lookup leaves the
native runtime alone.
SDK protocol 24 lets ZCode follow-up inputs hide exact model-visible tool
names through native V4 Queue delivery on a verified runtime. The bound
runtime advertises support through input status. The tool set affects the
exact receipt fingerprint. Inputs with an empty set keep the existing digest.
Managed ZCode can retry a timed-out version probe once after verifying
workspace and storage, before publishing capabilities. The first process
must be reaped and the original launcher and bundle must still match.
Temporary draft-model probes keep native startup verification and skip the
version subprocess. A ZCode catalog requires a resident session.
SDK protocol 25 accepts absolute stdio MCP servers for a verified ZCode
CLI 0.18.0 session. A nonempty set replaces native file-backed servers at
creation and cold activation. Revision-checked saved edits apply on the
next cold attach. An empty saved set restores native inheritance. Explicit
replacement resumes through the bounded native legacy snapshot.
SDK protocol 26 can apply a saved revision to a bound idle ZCode session in
its current app-server. Prepare observes the saved revision and native
generation. Apply fences the exact instance, checks native activity, and
confirms the next generation of the same session. Sibling sessions stay
resident. Exact apply receipts are available on the same daemon for passive
lookup after a client disconnect.
SDK protocol 27 discovers session-level MCP controls from verified history
and the exact current binding. Saved settings, catalog, named status, live
replacement, and in-place apply are reported separately. The lookup sends
no native commands and starts no runtime.
SDK protocol 28 adds a revisioned stock `view_image` policy for managed
Codex profiles. The exact loaded thread must report the feature disabled
before the daemon admits input under that policy. The override applies to
creation and cold resume and composes with the profile's web, MCP and child
role settings. Clear it to use native inheritance on the next runtime.
SDK protocol 29 declares namespaced app-owned tools for a new managed Codex
thread and exposes exact pending calls and typed text results through the
private daemon. Trusted thread declarations survive cold attach. Pending
calls and native-write receipts remain scoped to one live runtime instance.
SDK protocol 30 adds private app-tool roster change hints for the exact
managed Codex session. A hint contains only the session key, or null after
event loss. Read the authoritative roster at first key publication and after
reconnecting. Runtime changes can invalidate the current attachment.
SDK protocol 31 exposes typed MCP forms from session-isolated stdio servers
on verified managed ZCode. The SDK reads and answers forms through the native
interaction routes, with callbacks scoped to the exact session and active
turn. Optional fields can be omitted, and decline and cancel stay distinct.
SDK protocol 32 reads active direct children on a verified managed ZCode
session. Native child events supply exact execution IDs, including when
SendMessage resumes an existing child. A Stop handle retains the observed
execution and its receipt identity. Children without a verified execution
remain available for inspection.
SDK protocol 33 saves revisioned subagent profiles and stock model
overrides for a managed ZCode 0.18.0 session. The first prompt and cold
attachment use the saved configuration. An opted-in runtime reads warm
edits on its next native callback. Restoring native inheritance or opting
in from inheritance takes effect on cold attachment. Built-in-only mode
skips disk and plugin profiles. Recovering an exact resident binding
refreshes compatible saved revisions before admitting new input. Saved
reads expose names and revisions, and compare checks full definitions
without returning prompts.
SDK protocol 34 reports session-level subagent support from verified
history and cached runtime state. It reports saved settings, child
listing, Stop, and child interactions separately. The read helps SDK
clients choose attachment or recovery without making a native request.
SDK protocol 35 lets prepared ZCode launches hide exact tool names on the
first parent prompt through Queue admission. The daemon verifies support on
the selected runtime before creating the native session. Prepared recovery
matches the same set of names after restart. Saved permissions, ordinary
child tools, and later prompts keep their existing native settings.
Viewer API protocol 36 shares Send and exact input receipt preparation and
lookup across local and authorized hosted connections. The SDK can bind to
an authenticated remote command sender. The desktop Viewer uses the SDK for
local history, subscriptions, live interactions, session drafts, and runtime
management. Its typed commands share the connection used by the desktop
event bridge. Browser, Apell, and remote desktop use the selected host's
Viewer API through their respective transports. After a lost Send response,
the composer checks the exact retained receipt and keeps its draft until
admission is confirmed.
SDK protocol 37 identifies the native Coordinator contract for launches with
Coordinator tools and exact receipt lookup for interaction replies and
cancellation. Run Coordinator, Desktop, and the local daemon from the same
build.
The local SDK session observer subscribes before a caller reads its baseline.
It reports stale state during disconnects, retains the pinned native key, and
asks the caller to reread through the newly verified daemon connection after
reconnect. It never starts a daemon or restores a runtime.
Explicit SDK attachment can refresh the exact session baseline on its
still-connected runtime after an event gap. Recovery reads native state and
pending interactions for the selected session, so its Codex app-tool calls
can be inspected and answered while sibling scopes recover independently.
Coordinator event overflow suspends managed bindings and retains ownership.
Explicit attachment can restore a resident Codex thread or a verified ZCode
0.18.0 session at its recorded native generation. ZCode keeps its effective
MCP catalog, including inherited settings after a completed clear. Codex
app-tool calls can continue on each restored binding. Shared runtime controls
wait for the remaining suspended bindings.
Reconnect and inspect receipts or session state after an interrupted mutation. See the
[SDK guide](../crates/sdk/README.md) and the
[isolated acceptance runner](../crates/interaction-tests/README.md).
Prepare Linux acceptance executables on the host with native Cargo or Zig.
The container runner stages prebuilt executables and fixtures and runs the tests
with external networking disabled.
Private versioned profiles live under `viewer/rpc-runtimes.json`; public reads
redact environment/credential values. Explicit lifecycle actions use instance
fences, cross-process profile leases, cancellation-safe receipts, and awaited
shutdown. Encrypted remote management requires paired control plus a separate
host-owned opt-in, disabled by default. Host-verified session bindings recover
native state and reserve ownership before the shared conversation controls use
them. Per-session leases prevent a different profile from taking over the same
native session. See
[viewer RPC runtimes](viewer-rpc-runtimes.md) for scope and tests.

The private `interaction-tests` crate captures native Codex/Pi/OpenCode/DSH RPC.
The identified Codex executable and pinned agents use a deterministic loopback
model server, then checked-in transcripts replay through the adapters in workspace
tests. Native runs use cleared environments, disposable homes, dummy keys, and
explicit local model routes; capture requires `TOKN_CAPTURE_RPC_FIXTURES=1`.
Prepare upstream snapshots outside vendor with `scripts/rpc/prepare-*.sh` and run
`scripts/test-real-rpc.sh`; no provider account is needed. See the
[test harness](../crates/interaction-tests/README.md) for setup, provenance,
covered scenarios, and replay ordering. The private harness is excluded from
published crate archives.

Live interaction has a provider-independent `interaction-core` and provider
adapters. Provider protocol crates expose `rollout` for persisted records,
`rpc` for supported native live contracts, and `acp` for provider extensions.
OpenCode exposes `run` for one-shot CLI JSONL.
The core owns instance-bound dispatch, capabilities, live pending
interactions, cancellation-safe admissions, and bounded receipts; protocol and
core crates do not import providers. Codex uses app-server stdio, WS(S), and Unix sockets. Pi uses
stdio, OpenCode legacy/current V2 HTTP/SSE, DSH Gateway HTTP/WebSocket with legacy ApiProxy attachment,
and ZCode app-server NDJSON. Adapters support owned launch. Where supported,
explicit attachment never
stops an external process. Native start-or-steer/queue admission is separate
from completion, and unsupported atomic model/strict delivery operations reject
honestly. Inspection never starts or resumes a session. See
[live interaction](interaction-core.md) for APIs, recovery, ownership, and limits.
The viewer composes the shared core managers with native adapter factories and
host verification; provider wire workflows stay in their adapters. The common
RPC capability limits remain distinct from the exclusive managed Pi workflow.

Upstream references were refreshed on 2026-11-22: Codex `357fe240c9`,
Pi `9c46526885`, OpenCode `5756d59a68`, and DSH `2e39e70496`.
Current OpenCode inbox/form/permission routes and DSH authenticated Gateway
streams coexist with retained legacy contracts. Viewer live requests and native
running state cover OpenCode and DSH. Timed DSH questions claim native waits and
retain their deadlines. Pi admission preserves started/queued/handled results;
legacy success proves acceptance only. Codex durable image references remain
visible in history. A daemon-owned Codex app-server can request a
one-time `humanCommand` decision from the focused native Desktop dialog over a
dedicated peer-verified channel. The daemon declines if the reviewer is unavailable. Source cursors restage
changed projections once. See [compatibility details](upstream-compatibility.md)
for affected crates, native evidence, and remaining optional features.
Private JSON reads reopen a concurrently replaced inode through the same strict
file checks; lock acquisition never retries an unlinked lock file. Runtime
ownership guards explicitly unlock on release, so inherited descriptors cannot
prolong a retired runtime's lease.

Qoder adds a seventh historical provider and managed project-scoped ACP v1
interaction. `qoder-adapter` depends on the core-independent `acp-protocol` wire
crate, which contains current standard ACP types and opaque metadata only.
Standard model configuration uses typed `configOptions`, opaque config IDs and
`session/set_config_option`, with complete returned-state verification.
`qoder-protocol::acp` describes the legacy model catalog and setter, optional
`userMessageId`, and `_meta.qoder.toolName`. The adapter chooses a legacy setter
only before dispatch when no standard model selector is advertised; an uncertain
standard mutation never falls back or retries. CLI create/append and Viewer
creation/resume use `--acp`; there is no
headless fallback or automatic mutation replay. The host verifies exact native
root identity, effective cwd and the configured project transcript namespace
before resume. Native creation assigns its ID. Model inspection never creates
or resumes a conversation. Image input follows the negotiated `image_input`
capability; per-model vision facts and atomic model-on-send are not invented.
Ordinary native Prompt, Stop and advertised per-use tool permissions are supported.
ACP has no atomic idle fence; strict Start, Steer, Guide and Queue are unsupported.
Overlapping host-managed prompts reject locally. Structured question elicitation and
permission-mode-changing plan callbacks are not advertised as generic approvals.
Qoder authentication stays in its installed CLI.
Prompt admission is completion-only: ACP progress and permission events lack the
native command identity needed to distinguish background work. The host retains
pending receipts while live preview, approvals and Stop remain available; it does
not infer early acceptance or replay a timed-out mutation.
The historical reader uses `$QODER_CONFIG_DIR/projects`, or `~/.qoder/projects`,
and normalizes committed message branches, response models, tools, usage,
compaction, metadata and embedded images. Subagents retain the native root ID,
so display identities include the agent ID and cannot authorize root control.
Snapshot following reuses the same record normalization. The published CLI
1.1.94 supplied storage/protocol evidence and a real anonymous ACP handshake;
authenticated turn execution still requires a signed-in Qoder installation.
See the [adapter](../crates/qoder-adapter/README.md) and
[history reader](../crates/qoder/README.md).

Grok Build uses a separate history reader and managed ACP adapter. The reader
uses `summary.json` for discovery and `updates.jsonl` for the timeline under
`$GROK_HOME/sessions` (default `~/.grok/sessions`). Both dependencies are
tracked by the Viewer and Relay. The host verifies the exact native project
and session path before live resume. The adapter requires negotiated
`session/resume`, which avoids Grok's code restoration path. Grok metadata
is decoded by `grok-protocol::acp`. CLI create and append
and Viewer Send use ordinary native prompts. The Viewer also exposes Stop,
streamed progress, and advertised per-use approvals. See
[upstream compatibility](upstream-compatibility.md#grok-build).

ZCode Viewer control uses a managed, project-scoped `zcode app-server --stdio`
process and verifies its database path against the historical source. It
reserves a native session ID for new conversations and resumes verified root
sessions on the first Send. Send uses native advisory guidance: it starts idle
sessions, can join active work at native boundaries, and may become a follow-up.
An explicit Queue action requests follow-up delivery and starts immediately
when idle. Capabilities advertise these modes after binding; input receipts bind
the chosen delivery mode and never replay uncertain writes. ZCode rejects strict
idle-only/active-only delivery and StartOrSteer because native admission cannot
guarantee those contracts.
New sessions use deferred native persistence, allowing the first V4 admission
to materialize history before its input ledger. Stop cancels native execution
and holds remaining queued input; queue editing and resuming held input remain
in ZCode. The adapter does not replay queues after reconnecting.
ZCode advertises separate per-input model intent, leaving the strict idle-only
model capability unchanged. Send/Queue capture the selected model; active calls
continue unchanged and guidance can use it at the next model boundary. Clients
echo the model-input mode, runtime instance and model revision; old or stale
intents reject without dispatch. Image-only and mixed inputs use native chunked
artifact staging after vision-model verification. Busy guidance with images
queues natively; artifact failure never sends the prompt. Full model catalogs
are captured from authorized native creation and refreshed with current-model
facts. Cold resumes initially expose only their current model; bounded resume
does not load a full image transcript just for catalog discovery. Drafts can use
the runtime default or an already advertised choice. Historical native artifacts
load lazily from the standard `cli/db` + `cli/artifacts` layout without hydrating
bytes in timeline/index reads. Live ZCode questions and approvals appear
above the composer independently of recorded question cards. AskUserQuestion
supports single/multiple choices, written answers and option notes. Tool
permissions offer native allow-once/deny, and ExitPlanMode displays its plan for
approval or feedback. Callback reannouncements share one business identity while
retaining native envelope IDs. Sent responses stay disabled until native
resolution; uncertain writes are never replayed. New session-scoped list/respond
commands fence the exact runtime instance and redact native callback envelopes.
Viewing grants and shares receive an empty pending list and cannot respond.
Native CLI 0.17.1 was verified with an isolated loopback model for creation,
cold resume, context continuity, questions, per-use permissions, native guidance,
follow-up queues, model-bound text/images, lazy warm/cold image reads and Stop.
CLI 0.18.0 from Desktop 4.0.0 was also exercised with an isolated vision model
through creation, image delivery, busy follow-up delivery, persisted response
reads and cold resume.
Selected native creation preserves reasoning in both its model selection and
thought-level parameters. Guide acknowledgements retain generic acceptance
when native admission does not identify the eventual consuming turn.
ZCode soft-deleted rows are excluded from historical catalogs and
exact reads when the native `time_deleted` column exists.
CLI `create` and `append` use native headless stream JSON through the configured
executor. See [runtime configuration](viewer-rpc-runtimes.md) and the
[CLI examples](../crates/cli/README.md).

Codex app-server control requires explicit thread create/resume; reads never
activate saved work. Its ordered response/event pump and epoch guards preserve
newer live state, exact callback IDs, and terminal request retirement. Native
catalogs, text/images, start-or-steer, turn-fenced steering, cancellation, and
callback question/command/file replies are available through the Rust adapter.
Strict idle-only start, automatic follow-up queue, atomic model-on-send, and
permanent generic approval grants reject honestly. Question DTOs retain secret
input and selected-option notes. The distinct `request_user_input_async` tool's
assistant-item metadata has no server callback and cannot be answered through
RPC; Desktop control remains an explicit alternative. The Codex fixture records
executable version and digest separately from inspected source provenance; inference uses only a
local Responses server. See the [adapter](../crates/codex-adapter/README.md).

Existing sessions expose model context in the header and composer. Historical
observations carry origin metadata; genuine configured-model changes appear as
standalone separators at every delivery level. Codex retained windows preserve
the preceding model without normalizing older turns. Live status and lazy model
catalogs use shared desktop/HTTP/Hub commands. Pi model choices stay in composer
drafts until Send: idle sends validate and apply them; running sends ignore them,
steer with the active model, and reset the draft choice. Model intent and message
share admission/receipts; only actual idle selection may update Pi defaults.
Image staging does not change models, and delivery checks the effective model.
Codex RPC model reads use an already bound app-server; an unbound session keeps
recorded context without activation. Explicit Desktop model reads discover the
local owner and retain recorded context when the bounded lookup is unavailable.
ZCode binds model choices per input through native V4; the other generic RPC
adapters retain read-only selection. Desktop supplies no verifiable catalog
through follower IPC. Unsupported pickers show a reason. Shares and viewing grants never
expose live catalogs or model mutation. See [session models](viewer-models.md).

Finished final reply cards display the recorded model ID. The model tooltip
indicates whether the ID comes from the request or the provider's response.
An explicit response-level priority report shows **Fast**. Codex's saved tier
is a thread default and individual turns can override it.
Explicit Qoder `end_turn` messages can appear as final replies. See
[response metadata](event-ir.md#response-metadata).

Recorded images from Codex, Pi, OpenCode, and ZCode now render through lazy
thumbnail/full resources, including image-only messages. The composer and local
New session dialog support picking, paste, drag/drop, and image-only sending.
Codex/Pi transports use host-validated uploads, model capabilities, and retained
assets; image bytes stay outside timeline updates and shares remain read-only.
Expanded tool cards also display Codex generation/MCP/structured image outputs,
Pi tool images, and OpenCode/ZCode tool attachments. Assembled tool images keep
their owning source event for lazy reads; output replacement clears old image
coverage without inventing assistant messages. Recorded Markdown image nodes in
user/assistant messages use source-bound metadata and the same lazy resources;
local absolute/file URLs render inline, with relative/remote references unavailable.
See [viewer images](viewer-images.md) for APIs, limits, storage, and retention.

Native storage defaults share `~/.tokn/sessions` through the storage crate:
the index stays in place, Hub state moves under `hub`, the desktop client keeps
its separate identity in `hub/desktop-client`, and native viewer preferences,
machine bookmarks, and reader settings live under `viewer`. Desktop hydration
precedes workspace startup and browser storage remains origin-local. Legacy
Hub bundles require explicit offline migration; complete bundle relocation and
compatibility aliases preserve identity and ownership locks. Existing external
hosting remains inspectable/stoppable while migration is pending. See
[native storage](native-storage.md) for migration and override behavior.

Settings opens from Machines or the viewer status bar without unmounting the
conversation or its subscriptions. A bounded versioned viewer-preference store
migrates the previous grouping/delivery keys and synchronizes quick controls,
lifecycle visibility, and the settings page across windows. Preferences apply
immediately and reset independently of trust, identities, caches, and reading
markers. Selected-machine settings are public metadata, with detected source
locations resolved without parsing histories. Tauri permits the existing local
reader Apply and hosting dialog; HTTP/Hub connections remain read-only and
session shares cannot inspect machine-wide configuration. Dirty reader drafts
survive live status refreshes; delayed requests stay bound to their original
machine. Hosting/pairing secrets load only through the existing explicit setup.
See [settings ownership](viewer-settings.md) for persistence and capabilities.

The local desktop can register existing project folders and start daemon-owned
Pi RPC sessions with a first prompt. Migration 10 stores canonical launch
folders separately from inferred project groups, including empty projects and
distinct worktrees sharing one group. Migration 11 adds managed-session admission;
upgrades preserve the original migration 10 and transactionally adopt the one
known development build that combined both schemas. New conversations open only after their
real native history is verified and indexed. Pi-owned sessions support message input,
Stop, automatic resume on Send, optional explicit Resume, and bounded native
extension dialogs; private receipts and process leases preserve ownership across
restarts. HTTP, Hub, session shares,
and External reader mode do not expose project/session creation or management.
Pi assistant failures produce visible error events and preserve native diagnostic
records. Managed turn errors remain separate from process status, so an idle
process can accept input after a provider failure. Managed Pi also honors
inherited `SSL_CERT_FILE` when `NODE_EXTRA_CA_CERTS` is unset.
Fully settled Pi workers exit after five idle minutes, with a fresh native-state
check and coordinated prompt admission. Send verifies the saved session before
delivery and coalesces concurrent starts; old prompts are never replayed.
Daemon shutdown closes admission and stops its owned workers. Viewer exit disconnects its client.
See [viewer projects](viewer-projects.md) for scope, settings, storage, and limits.

Project discovery reads Git metadata only in the recorded working folder.
Non-Git folders remain independent projects; explicit worktrees can still share
a repository. Migration 12 tracks alias provenance and repairs legacy ancestor
mappings while preserving registered identities, launch folders, and ownership.

Settings → Viewer services inventories this desktop viewer's reader/Relay,
hosting, active Hub connections, and known background services,
independently of the selected machine. Inspection does not start runtimes or
create identities. Restart controls follow backend ownership/capabilities and
target the exact displayed instance, with bounded cancellation-safe UUID
receipts. External services remain read-only. Native Automatic reader mode runs
inside the viewer. Restart acknowledgments use dismissible five-second
notifications that survive closing Settings; progress and errors stay in the row.
See [runtime management](viewer-runtimes.md).
Native Quit needs separate follow-up: a desktop preview hung with the main
thread synchronously awaiting LocalHost shutdown while WebKit IPC reply workers
waited for that thread. Reader/Pi cleanup had not started; investigate quit
coordination outside the blocking Exit callback.

All six normalizers distinguish request errors from warnings, retries, tool
failures, and cancellations, preserving partial content, usage, and native
diagnostics. Codex nested completion errors are failed turns; OpenCode/ZCode
terminal diagnostics follow their content; WorkBuddy ignores empty pseudoerrors;
DSH supports the native loader's precise legacy turn endings. Validated cancellation
diagnostics retire viewer activity/questions without inventing turn IDs, and
Terminal Pet treats cancellations/interruption as neutral
outcomes. Non-Codex source cursors restage existing activity projections once;
Codex retains its physical revision to avoid replaying the historical catalog.
Rich histories always use current normalization; unchanged cached Codex sidebar
activity is not proactively recomputed. See [event IR](event-ir.md).

Errors carry an optional native record for direct Inspector access, including
when full Relay native snapshots are disabled. Legacy serialized errors still
decode; Rust `ErrorEvent` literals require the new `native` field. Pi envelopes
omit redacted thinking and hidden ZCode errors remain hidden. Inspector requests
and caches stay separate from display details even after live subscriptions stop.

Version 0.1.1 is being prepared for all 33 publishable crates; the desktop stays
`publish = false`. Registry dependency versions, package-local docs/licenses and
test fixtures, and Rust 1.95 declarations are in place. Codex protocol preserves
the published 0.1.0 enum/struct shapes through additive metadata accessors.
Release CI verifies archives and the minimum Rust version. See
[releasing](releasing.md) for validation, separate frontend assets, and the
explicit publication step.
`scripts/publish-crates.py` resumes partial publication by skipping current
versions already on crates.io. `--list` checks only; `--dry-run` verifies without
uploading; the default publishes pending crates through Cargo.

Viewer protocol revision 4 uses `open_session_list` for filtered root sessions
and expanded child lists. The host pushes changed summaries with SHA-256
revisions in `sessions` and the keys of sessions leaving the window in
`removed_keys`. The frontend sorts loaded sessions and reuses complete lists
when switching between Time and Projects.
Clients cache a server-issued `synced_through` cursor with each loaded window
and reopen with `since` after a missed update or lost lease. Identical pages
with matching permissions share change tracking. Recent deletions replay by
key. An expired cursor receives a fresh snapshot. Shared viewers receive
grant-scoped list changes and idle SSE heartbeats.
Pi's live reader applies the most recent `session_info` name, including an
explicit clear. The Pi body cursor change queues previously indexed sessions
for a one-time background pass through the existing bounded indexer.

The timeline uses one `open_session` request for a baseline and live
interest. A cached timeline can resume by previous subscription ID, generation
and revision together with the host's SHA-256 state hash. A matching baseline
yields a delta with compact splices for any changed order lists. A
cache miss yields a snapshot in the same response. Indexed readers include the
catalog title and preview in their first snapshot so an unchanged first poll
preserves the cached revision. Direct web, Hub web, Apell
and remote desktop each use one scoped SSE stream per machine connection.
Desktop Local uses the same commands through Tauri. Opening defaults to the
latest three user turns at Steps. Groups, tool display payloads and source
inspection remain independently demand-loaded.
Cold source startup runs outside the shared subscription lock, and initial
source windows now contain three user turns plus dependency/attention context.
Codex window readers scan backward to explicit turn starts, normalize only the
latest three turns, and prepend older turns on request. Split tool outputs widen
the range to their invocation; completed lifecycle snapshots do not. Inherited
prefixes retain metadata/version/guard verification without normalizing their
omitted bodies. Legacy formats without turn starts and thread-spawn filtering
retain full-reader fallbacks. Other providers still normalize full histories.
Use `profile_local_codex_open` to compare full decoding with lazy reader startup.
Baseline capture and publication share revisions. Reconnects revalidate the cached projection.
The host retains up to eight released projections, evicting them before active interests.

Frontend replicas retain eight recent sessions. Independent group/tool/inspect
coverage tracks missing, loading, complete, stale, and failed resources; loaded
groups receive live appends after collapse. Display details and inspection are
separate caches. Shared-session authorization
continues through scoped commands and exact-key event filtering. Compact attention notifications
avoid redundant catalog/timeline reads. See [session delivery](viewer-session-updates.md)
for ownership, recovery, limits, and remaining source/projection costs.

The viewer sidebar and conversation use a compact Codex-style layout with neutral
light/dark colors, larger message text, inline expandable tool activity, and an
aligned composer. Time-grouped session rows retain the title, show a separate
first-line preview of the latest cached assistant message from that session, and
show a small project name. Both groupings show the provider and activity state. Previews use existing
frontend semantic summaries and compact background messages, including
intermediate assistant messages inside folded work groups. Child/subagent
sessions have separate previews. A compact live-updates entry in the bottom status
bar opens a compact popover with segmented session scope, separate delivery
selectors, and a connection badge, keeping the session sidebar focused
on navigation and remaining available when it is collapsed. The scope defaults to
All sessions on the connected machine; Sidebar sessions limits it to loaded
root/child rows. One independent leased interest carries bounded latest-assistant
and activity projections over SSE or Tauri. Registration, scope changes and
reconnects never load unopened history. Delivery presets are `final`, `messages`,
`steps` and `all`.
Background delivery defaults to Messages; Final filters intermediate previews
while keeping question/activity state live. The open conversation defaults to
Steps. Switching presets revalidates the cache for the requested level. Both level preferences persist locally.
Migration 9 stores compact latest-message metadata from existing normalization
jobs without requeueing bodies; a second viewer follows SQLite projections.
The frontend retains up to 2,048 compact previews separately from eight rich
replicas. Active Messages/Steps/All replicas own their preview while subscribed;
Final keeps compact intermediate previews authoritative. Late page
responses cannot replace newer compact updates. Scope changes retain text but
retire old activity authority. Unknown projections preserve previews; committed
empty/reset/removal projections clear them. Accepted first-screen pages seed
previews. Shared grants receive only their exact sessions,
without the owner's read markers or unshared descendant activity.
Ordinary known-file appends keep sidebar metadata refresh separate from compact
topology recovery. Body updates publish only the changed sessions and canonical
ancestors, using one provider metadata snapshot. Full catalog, relationship,
relocation, and shared-index recovery still reconcile compact interests.
Pending Codex/Pi body jobs whose files advanced request a targeted header
restage without replaying compact recovery; a competing index generation keeps
the conservative recovery path. See [read performance](viewer-performance.md).
Worked/Working disclosures use wrapping activity summaries and
an indented activity trail. Each turn contains activity groups separated by
intermediate messages. Inner disclosures summarize actions (commands, reads,
edits, searches) rather than duration; only the outer turn uses Worked/Working.
Lifecycle/bookkeeping is hidden by default, with an explicit reveal toggle.
Running and failed activity automatically opens its inner group. Child outputs open
independently and retain content during live refreshes. Shell panels expose the
command, cwd, exit status, and an eight-line output preview with local expansion.
Collapsed event headings occupy one line; expanded paths wrap. Work durations
use whole seconds. When questions or compaction split an active turn, only its
latest work segment remains running; earlier durations stop at the separator.
Parent running state owns delegated activity: a stopped parent blocks descendant
running propagation, even when child histories lack completion records.
Healthy, acknowledged live replicas own sidebar running state; lost, expired,
or errored interests yield to the index while retaining readable cards.
Switching sessions releases the previous timeline. The compact sidebar interest
continues independently. Renewal reports missing interests, and a targeted open
with the cached revision recovers an active timeline. Source revisions and
request generations reject stale snapshots across delivery levels. A late read
cannot revive a released subscription.
Live work shows a spinner. Provider filters and session metadata live in disclosures.
Desktop sidebar collapse preserves navigation state and removes hidden controls
from keyboard focus; mobile retains the modal session drawer. The latest-activity
button floats inside the history area so it does not shift the reading position.

The viewer tracks unanswered questions separately from unread final replies.
Question navigation scrolls only the conversation viewport, preserving the app
shell position while focusing and expanding the question.
Read-only question cards parse normalized details into typed display models and
show numbered options, descriptions, explicit Recommended badges, question counts,
and recorded replies as always-visible user-message frames. Compact selection
metadata links request/question IDs to exact, unambiguous recorded option values;
selected options show green with a checkmark and label. Unmatched/free-text
answers appear in green recorded-answer blocks, including optionless questions;
bounded previews flag truncation. User reply frames pair each question with its
quoted answer, recovering missing prompts by recorded IDs. They share the user
message frame but use a dedicated Recorded answers heading, stronger question
text, and inset answer quotes.
Pending Codex async questions now offer one option or an always-visible single-line
written answer below the options, with an explicit Submit action. Focusing or typing
selects the written answer; switching to an option preserves the text draft.
Host-authoritative status/submission commands validate
catalog ownership, async item IDs, unanswered state, choices, and envelope limits.
Delivery steers the owning Desktop turn through the observed version-1 IPC
method; no fallback starts a new turn. In-memory per-question claims cover
pending/accepted/uncertain delivery and clear only for definite non-delivery or
resolved source state. Desktop, HTTP, and encrypted Hub clients share commands
and control gates. Session shares remain read-only.
Viewer-scoped drafts survive card closure/session switching within 128 recent
requests, without browser persistence. Acceptance waits for recorded live replies;
uncertain delivery never retries automatically. Blocking questions and historical
requests remain read-only. Blocking answers need live server-request discovery.
Sidebar badges and session notices show **Input required** for explicit blocking
requests and **Question available** for async/unknown blocking requests. They
remain visible after read acknowledgement; exact question-ID replies resolve
individual questions, while turn completion, supersession, final replies, and
errors retire remaining attention. Clicking a sidebar badge/session notice
opens and focuses the outstanding question card. Retained windows preserve
outstanding request context. Compact `session-activity.v4` markers persist counts;
older final-only markers migrate quietly without resetting unread replies.
Accepted event pages synchronize sidebar question counts, including cached child
rows; the selected timeline overrides catalog counts while indexing catches up.

`tokn-session` can list and show existing sessions from Pi, Codex, OpenCode,
ZCode, Qoder, Grok Build, WorkBuddy, and DSH.

Codex Desktop `token_usage_record` rows now normalize to per-response usage
cards. Turn/thread totals remain native inspection detail; the separate
`token_count` events retain session-snapshot semantics. Both accounting forms
can occur between correlated compaction records. See [event semantics](event-ir.md#usage).

Codex incoming agent messages now have expandable Markdown communication cards,
including in paginated history. Cards expose the recorded turn-trigger flag,
link verified senders within the same task tree, and label encrypted bodies as
unavailable. See [communication semantics](event-ir.md#agent-communication).

Codex structured questions now have historical `question_request` events and
expandable viewer cards outside work trajectories. Paginated async message
items retain questions/choices; legacy tool invocations and recorded
`request_user_input` events retain structured question descriptions and recorded flags.
Native payloads stay inspectable, and malformed canonical question items remain
unknown. Structured tool results now become `question_reply` user rows, with
answers linked to question IDs and prompts by call ID across incremental reads.
Empty answers remain visible; malformed replies retain native unknown records.
Desktop/TUI `<send_user_message_question_reply>` envelopes now also become
answer cards, preserving `questionItemId` and deriving the request ID from its
async identity tuple. Ordinary, malformed, or quoted messages remain text.
Cards show recorded history; live answering is deferred.
`vendor/codex` is pinned to upstream `357fe240c9` (2026-11-22).
See [question semantics](event-ir.md#questions).

Implemented CLI:

```sh
tokn-session list --source codex --limit 5
tokn-session show --source opencode <session-id> --format pretty
tokn-session show --source codex <session-id> --scope tree
tokn-session show --source pi <session-id> --format jsonl
tokn-session list --source zcode --limit 5
tokn-session list --source qoder --limit 5
tokn-session list --source grok --limit 5
tokn-session list --source workbuddy --limit 5
tokn-session resume --source codex <session-id>
tokn-session create --source opencode --executor "tokn-gateway proxy opencode --npx --" "create a todo app"
tokn-session append --source opencode --executor "tokn-gateway proxy opencode --npx --" --session <session-id> "next turn"
tokn-session append --source opencode --executor "tokn-gateway proxy opencode --npx --" --continue "next turn"
tokn-session-relay zeromq
tokn-session-relay stdout
cd apps/discord-pet && bun run login
cd apps/discord-pet && bun run start
cd apps/pet && bun run start
cd apps/terminal-pet && bun run start
cd apps/viewer && pnpm tauri dev
```

The old `tokn-session sessions list/show` shape is intentionally unsupported.

## Compaction

First-class `AgentEvent::Compaction` is implemented for Codex, Pi, OpenCode,
ZCode, and DSH; WorkBuddy is deliberately deferred. See [event semantics](event-ir.md#compaction)
for source evidence and provider-specific state/measurement differences.
The viewer projects correlated observations into one expandable card outside
work trajectories, with a stable first-record key, readable summary, scoped
token measurements, and optional Relay-native contributor detail. Compaction
does not complete a turn or count as unread conversation; terminal-pet ignores
it for activity/focus. Existing Relay follow/cache updates carry the event,
including when native is off. Earlier transcript content remains visible.
Codex checkpoint/completion correlation survives its validated snapshot metadata
and accounting, with session/turn guards; both native contributors remain inspectable.
Codex/Pi persisted history does not expose compaction start; OpenCode exposes a
request, while ZCode/DSH expose explicit start/end observations. ZCode coverage
is based on the installed 3.7.3 bundle and representative fixtures, not a real
captured compaction. Upgrade strict `AgentEvent` consumers with the producer.

## Session Hub

Generic [Linux deployment examples](../deploy/hub/README.md) cover nginx
HTTPS/WebSocket termination and a loopback systemd service for the Hub and
browser UI. Keep host identities, rendered configurations and operational
records outside the repository. Persistent state stays outside versioned releases.

Desktop **Machines → This machine → Host this computer** now owns optional
hosting for the app lifetime. Machines opens a floating hosting dialog; local
and remote session connection panels show its status and quick on/off switch
for this computer. One desktop provider retains status across navigation;
dialog dismissal clears pairing secrets and restores keyboard focus. The panels
keep configuration on Machines and report externally owned connectors with a
disabled switch. The floating dialog reports the installed macOS API and connector
independently, including an orphaned API that still owns the indexer. Verified
external stop unloads the connector before the API for this login. Remove background
hosting confirms removal, unloads both, and removes their verified LaunchAgent files
so they do not start at login; saved identity, pairing trust, and binaries remain.
Unknown services stay manual. Definition, loaded arguments, and the complete launcher
shape are verified before either service changes; partial failures publish current status. Status checks inspect ownership locks and the saved Hub for
older connectors; the Hub’s explicit 502 “Host is offline” response is offline,
while unrelated gateway failures remain unavailable. Visible
clients refresh status every 15 seconds and on focus. It reuses `~/.tokn/sessions/hub` trust, offers Hub/name and
remote-input settings, Start/Stop, status events, and an on-demand pairing
reference/QR/URI/current-code display. Secrets stay in the local command response
and are cleared from display when hidden. The Desktop connector uses an
ephemeral loopback listener on the daemon's Viewer API with a separate hosted
credential and keeps its endpoint in memory. App exit stops hosting and leaves
the local daemon running.
Shared `host_setup` prepares CLI/app profiles; connector ownership locks prevent
updated processes from competing. The app also probes the saved Hub's secure
route for older online connectors before modifying configuration, and refuses
silent takeover. Saved-host startup requires that check to succeed. Hosting
starts explicitly on each app launch. See [desktop hosting](hub-pairing.md#host-from-the-desktop-app).

Remote app/browser clients use the Hub for discovery, pairing and encrypted
WebRTC negotiation, then prefer direct connections with encrypted Hub relay
fallback. `hub-transport` supplies a bounded record interface for future native
tunnels. Web, remote desktop, the local viewer proxy and Apell share concurrent
viewer requests and live events on one authenticated channel per active
physical path. Device grants are checked for every request. Discovery and
direct negotiation reuse the relay channel. Switching to a direct channel
authenticates its pinned host once. Direct peers survive Hub reconnects, and
event streams can resume without resubmitting commands. No public STUN service is enabled by default;
host `--stun-server` settings persist and reach authenticated clients. The panel
shows Direct/Relayed separately from encryption. See [transports](hub-transports.md).
Hub serves the browser UI and forwards encrypted records when needed; endpoints run the shared Rust pairing/Noise
implementation (`hub-client-core`, compiled to WASM for browsers).
`connect --hub …` saves UUID/keys/config, displays a local TOTP setup QR, and
prints a machine reference `UUID@host_public_key`. Open the Hub URL or choose
Hub in the app, then enter the machine and authenticator code. The host verifies
pairing with HMAC-SHA-256. App pairing grants persistent access using owner-only
native key files. Browser TOTP pairing only grants five-minute passkey enrollment;
passkey sign-in grants at most eight hours to a fresh in-memory tab key. New tabs,
reloads, and reopened windows require sign-in; live-tab network reconnects retain
authorization. IndexedDB v2 holds metadata/pins only and deletes legacy secrets.
Pagehide clears active content and keys; BFCache restoration reloads. Host state
v2 distinguishes native, browser enrollment, and browser session grants. Version-one
host state fails closed and its SHA-1 upgrade command is removed. Owner-signed
invitations, owner-key generation, grant/revoke CLI commands, and plaintext Hub
tunnels are removed. Supported access uses account-owned hosts, pairing v2,
SHA-256 authenticators, and host-verified device/passkey authorization.
The authenticator CLI also shows its saved machine reference and current TOTP
with seconds remaining in trusted-terminal output, plus the full setup URI and
explicit manual settings/mismatch guidance; exports stay Base32-only.
Reference lookup reads existing keys without generating replacements.
Enrolled host-owned passkeys authorize tab keys on their original Noise
channel; a new device needs the full machine reference to pin the host first.
Native passkey prompts use the Hub browser origin and a one-shot loopback form
callback carrying only the credential. Hub administration lives at `/admin`.
Account registration assigns permanent `username:host` addresses.
Exact public lookup returns routing metadata, never a Noise key;
UUID/key pins remain authoritative. Addresses survive revocation as reservations
and cannot move between hosts. Machines separates saved-machine reconnects
from code/passkey onboarding; its panel shows the machine, Hub, and encryption state.
Legacy saved UUID pins remain valid. First-device passkey access still requires a
trusted `UUID@key` or `username:host@key` reference.
Browser code delivery trusts Hub; a malicious code publisher can read decrypted
content even though the relay cannot decrypt traffic. The optional installed
`client` helper uses current pairing and encrypted access.
Switching cancels requests and streams; host-local
revocation is rechecked every second. Agent input requires saved host
`--allow-control`; `--allow-control=false` disables it. Seed import/export supports
user-managed synchronization; replay and five-attempt/five-minute limits persist
per host. Same-seed hosts share enrollment trust, not asymmetric identities.
SPAKE2/HKDF/HMAC pairing is experimental and unaudited; normal traffic uses Noise
IK. Hub registrations have bounded capacity/rate and persistent UUID tombstones.
Hub machine access uses host-verified pairing. See [onboarding](hub-pairing.md)
and [Hub administration](hub.md). Remote connections
require HTTPS termination; the host API stays on loopback. Browser builds need
the `wasm32-unknown-unknown` Rust target and pinned `wasm-bindgen-cli` 0.2.126;
`pnpm build` generates bindings before bundling them.
The Hub viewer-route allowlist includes session open and release, scoped event streams,
resource details, inspection and lease renewal. Encrypted tunnel tests cover forwarding request bodies.

## Viewer core and remote API

Desktop Local sends Tauri commands to the per-user daemon, which owns `viewer-core` and streams events back.
The desktop app starts in Machines on a new installation, with This machine and
remembered remote machines. It reopens the last successful Local or Hub selection;
opening a different Hub only browses its saved machines. Navigation preferences
store Hub origins and UUIDs, while device identities remain in their existing
trust stores. Local initialization is lazy, retryable, and independent of Hub
access; failed or canceled opens keep the last successful selection. Viewer
requests, pagination and events capture their machine transport so delayed work cannot target a newly opened host.
Hub mode uses `hub-remote` through async Tauri commands/events; browser Hub mode
uses WebRTC with encrypted WebSocket fallback. Both select one machine and share the same
viewer command interface, host-scoped caches, cancellation, and live updates.
On Unix, Desktop **Machines** and `tokn-session runtime --ssh <alias>` can
connect through OpenSSH. A remote bootstrap starts or reuses a user-owned
viewer service. A running daemon publishes the same supervisor's inventory
through a dedicated SSH endpoint. The native SSH connection forwards its authenticated
HTTP/SSE API through a private socket. For a cold host, both clients can
verify and upload the prebuilt server from their exact release. Compatibility
depends on the wire protocol. An incompatible live supervisor keeps running.
Desktop displays interactive OpenSSH
prompts, and CLI users answer in their terminal. Automatic reconnects stay
non-interactive. See [SSH connections](ssh-connections.md).
Standalone browser development can still connect directly to
`crates/viewer-api` over HTTP/SSE. `viewer-api` serves the compiled `apps/viewer/dist` frontend
with SPA fallback as well as authenticated `/api/v1` data routes. Build with
`pnpm --dir apps/viewer build`, then run `cargo run -p tokn-viewer-api` and open
`http://127.0.0.1:5558`. `pnpm --dir apps/viewer dev:web` starts the API on a
free loopback port and Vite with HMR, generates an access token, and prints a
fragment login link. The UI removes the token from the URL before rendering
and connects automatically; failures leave manual login available. Ctrl-C
stops both processes. For separate development processes, run the API with `--api-only`
and `pnpm --dir apps/viewer dev`; Vite provides HMR and proxies `/api` (including
SSE) to port 5558 without requiring a frontend build or CORS configuration.
See [viewer-api.md](viewer-api.md) for
the contract, authentication, origins, and SSH-tunnel setup. Remote keys must match
the discovered catalog before history can be read. Browser tokens stay in memory;
switching machines aborts old requests and clears the UI. SSE reconnects trigger
catalog/timeline refreshes. Desktop does not consume HTTP for local viewing.

Core owns the viewer domain, native index scheduler, and authoritative
snapshot/follow readers. Indexed Automatic and Local modes share those readers
and native file watches; neither starts a redundant Relay feed child. Polling
recovers missed notifications. Unindexed Automatic embeddings retain the bounded
managed-stdio feed and supervisor. External desktop mode connects to
`tokn-viewer-api snapshot --bind tcp://127.0.0.1:5557 [--native]`.
`tokn-session-relay serve` reports migration guidance. Relay remains the
provider-normalization/feed component and never serves a web UI.

Unchanged Relay status is not rebroadcast. Browser reconnects refresh progress/status
and catalog/timeline, establishing a fresh progress baseline after restarts. Event
pages expose `follow_error` while retaining last-good cards during follower retries.

## Session snapshots

The viewer now retains a three-user-turn initial history window in an
eight-session LRU, with two lower-priority activity preloads scoped by each
view's project/filter candidates. Explicit earlier loads and appended turns
remain until session eviction. View leases protect selected sessions; a 64 MiB
estimated byte target evicts unselected sessions. Older normalized records
live in temporary disk journals with compact in-memory indexes, rather than
full retained snapshots. Automatic and indexed Local share the window reader;
Local starts no Relay child. External uses additive `follow_window` requests.
Generation-scoped absolute keys keep prepends stable; legacy row APIs still
load full history. See [session cache](viewer-session-cache.md) for policy,
protocol details, and remaining transient-memory limits.
Initial loads, live refreshes, and earlier-history requests explicitly send
`direction: "backward"`; the TypeScript request union requires it for window
modes. The Rust default remains `forward` for legacy row-pagination callers.

Activity preloads keep their slots while loading or actively changing; only
settled preloads idle for 30 seconds can be replaced by another background
candidate. Per-session preload cooldowns also bound repeated work after
eviction/failure. Explicit opening bypasses that cooldown. Sidebar updates
that arrive before a list open completes are buffered. Changing filters
opens a new query.

Metadata catalogs are shared; event snapshots load on demand. Concurrent clients
reuse one JSONL normalizer per session. Appends decode new complete lines;
replacement/truncation starts an atomic generation. OpenCode/ZCode reconcile raw
DB/WAL snapshots and reuse unchanged records/checkpoints. Unrelated changes are
silent; suffix appends preserve generations, while edits/deletions/reordering
reset them. See [snapshot protocol](relay.md#local-snapshotfollow-service).

Codex paginated rollouts can reference earlier physical files through
`session_meta.history_base`, including after a native revert. CLI and viewer
history assemble these bounded prefixes before the active segment, validating
both byte and ordinal cutoffs so reverted turns stay excluded.
Native `.jsonl.zst` archives are discovered alongside plain JSONL. Byte cutoffs
remain decoded offsets; backward reads share anonymous decoded files from a
process-wide 512 MiB scratch pool, with inherited segments decoding only their
retained prefixes. Sequential activity/full-history scans stream compressed
bytes directly. Source length is not an admission limit; record size, materialized
batches, scratch space, and a 120-second read deadline are separate budgets.
Plain siblings take precedence, and stale Desktop JSONL
paths resolve compressed siblings. Compression preserves record IDs; changed
compressed sources rebuild atomically. Compression notifications reconcile the
Codex catalog, and missing plain dependencies re-resolve before reader retry.
Some persisted Codex rollouts repeat paginated ordinals, and forward
gaps are accepted like native Codex resume/projection. Distinct physical rows
remain visible in file order. A revert before a turn may set its exclusive
ordinal to that excluded turn across a gap; resolution verifies that next row
at the exact byte cutoff before accepting the prefix.
Ordinal validation follows the owning header's mode. Missing or regressed
ordinals report the physical file, byte offset, and ordinal details.
Repeated continuations may reference the physical segment UUID in a native
filename rather than its logical session ID; resolution verifies the filename owner
against metadata before accepting that alias. Native discovery
uses Desktop's current rollout path to avoid duplicate tasks; exported roots
collapse only a uniquely verified continuation chain. Missing or ambiguous
prefixes fail the read and preserve the last-good viewer snapshot. Linked
histories now retain a normalizer and active byte cursor, returning only new
complete rows on append. Replacement, truncation, same-size edits, and changed
history guards rebuild atomically. Local cache hits stat resolved dependency
paths instead of rediscovering history. Plain rollouts retain incremental
decoding; standalone Relay feeds remain per-file. The native append-only
assumption and measured limits are in [viewer performance](viewer-performance.md).

Automatic and Local modes use durable index queries for lists, search, trees,
and snapshot admission. The viewer-core indexer discovers provider headers and
backfills bounded titles/previews and attention in the existing SQLite index.
After the first catalog, Codex and Pi recovery scans enumerate paths and compare
stored file-revision cursors; unchanged rollouts reuse indexed headers, while
only new or modified JSONL files are opened. This preserves changes made while
the watcher was offline without repeating a cold header parse on API restart.
Known-file notifications use indexed source/session lookups; duplicate revisions
skip header reads. Provider-local scans exclude unrelated indexed sessions.
Relay hints coalesce for 200 ms of quiet, capped at one second and scheduled
deadlines, so streaming records do not each start a catalog pass.
Active Codex/Pi body indexing uses a bounded LRU of incremental activity readers,
retaining normalization cursors and reply counts instead of transcript bodies.
Codex activity folds validated records one at a time across inherited segments,
so large plain/compressed histories still contribute exact reply counts and
question state. Failed reads discard staged projections. Tool/question
correlation caches have independent byte budgets; an oversized attention state
fails without replacing the last committed state.
Recent changes bypass the historical quiet-file delay so running indicators and
final replies reach the sidebar promptly, including rollouts above 8 MiB.
Cold backfill still scales its quiet-file delay with size, up to five minutes;
cold JSONL bodies above 8 MiB stay catalog-only and preserve prior activity.
Pi and grouped readers that still buffer a full source retain their 128 MiB
materialization budget. Pi metadata scans instead use bounded batches at any
source size. Pending-body polling
runs every five seconds and queries only unbaselined sessions and their source
rows, so deferred work does not repeatedly decode the complete session index.
Automatic snapshots no longer run a separate discovery or metadata-backfill
cache. Conversation/native payloads still come from on-demand snapshot readers,
which remain usable while the advisory Relay child starts or fails. Automatic
configuration installs the reader before publishing the mode and gives each
configuration a fresh cancellation scope; the supervisor reuses that reader. The legacy
External snapshot server retains its independent catalog and presentation cache
for explicitly configured provider roots.

History journals share 2 GiB of scratch disk, 64 MiB of estimated compact-index
storage, and one million index records across the process. Clones share storage
credits; failed/cancelled writes roll back. These replace the old per-history
128 MiB journal gate. Catalog and retained client-window payloads remain bounded
at 128 MiB, independently of the journal and source; wire records remain 8 MiB.

Viewer mode (`automatic`/`external`/`local`), external endpoint, and optional
native inclusion persist in `~/.tokn/sessions/viewer/relay.json`. Missing settings default
to Automatic with native off; legacy enabled connections migrate to External,
explicit disabled choices to Local. Automatic uses provider-owned root
resolution and environment overrides. Codex's explicitly resolved active/archive
roots retain their home-owned title/preview metadata; unrelated explicit roots
remain isolated from the active home's database and session-name index.
Local uses embedded snapshots without the Relay feed and keeps the same durable indexer.
Only External providers bypass the native index. Automatic timeline, trajectories,
and Inspector share viewer-core snapshots; External uses received snapshots. Failures/child restarts retain last-good data; explicit
mode/endpoint/native changes clear it. External services are never terminated.
Live updates refresh loaded timeline/trajectory items even when scrolled up,
retaining the reading position; New activity jumps to latest. Reading positions
persist locally for up to 200 machine/session pairs, using source-slot, type,
timestamp, and viewport offset without transcript text. Reopening loads earlier
retained turns as needed and restores the last reading line; newly appended
replies do not move it to the end. Unchanged sessions last viewed at the end
resume following. Missing/replaced anchors keep the recent window and fall back to recent context
with following paused; exhausted bookmark searches never publish the oldest
backfilled page as the opening position. Jump to latest remains available while paused and acknowledges
the newest committed page; merely restoring a historical position does not.
One scroll controller handles committed updates and asynchronous layout changes,
preserving follow intent through browser clamping and anchoring to visible child
rows inside long trajectories. Loading earlier history preserves a row position
rather than compensating for the total height (which can also grow at the end).
Same-generation detail refreshes retain rendered content until replacement,
including on retryable errors; session or snapshot-generation changes still
invalidate old detail ownership.
Refreshes are coalesced and page through one pinned snapshot. Append refreshes preserve expansion keys.
Live generation resets keep the last-good view until the replacement timeline
and expanded turn are ready, then publish them together. A surviving trajectory
slot keeps its disclosure choice while its child data is replaced. Fresh child
pages preserve the previously loaded count instead of reverting to 40 rows;
old selection/detail identities are invalidated at that commit. Failed resets
retain the view and retry as replacements. Native remains optional and bounded in
Inspector. Automatic now uses durable indexed unread tracking; External unread
tracking remains process-local. The v1 append/reset contract still
requires replacement generations for mutable OpenCode records; avoiding those
resets would need a record-update protocol and stable viewer event identities.

`tokn-session-relay` follows Codex, Pi, OpenCode, ZCode, Qoder, Grok Build,
WorkBuddy, and DSH. It requires an output subcommand:

```sh
tokn-session-relay zeromq --bind tcp://127.0.0.1:5556
tokn-session-relay stdout --format summary
```

All output modes and the automatic viewer child share provider-owned root
resolution, including environment overrides. Use `--codex-dir`, `--pi-dir`,
`--opencode-dir`, `--zcode-dir`, `--qoder-dir`, `--grok-dir`,
`--workbuddy-dir`, or `--dsh-dir` for explicit
roots. Codex includes active/archive roots by default. Existing sessions seed
without replay; `--poll-interval`, `--replay=<count>`, `--replay-all`, and
`--native` remain shared feed options.

ZCode reuses the OpenCode SQLite cache with distinct provider identity.
WorkBuddy and DSH expose grouped source snapshots; changed files currently
reload and normalize, while unchanged revisions are cached. WorkBuddy also
tracks catalog DB/WAL changes. DSH supports plain/concatenated Zstandard logs,
preserves packed native rows, filters inherited subagent events, and resets
follow generations when assembled output revises earlier chunks or usage.
Complete JSONL lines are required; malformed rows/compressed frames never
commit partial snapshots. The source/decoded DSH and serialized snapshot
limits are 128 MiB. Incremental WorkBuddy/DSH decoding is a remaining
performance opportunity. Shared pet activity deduplication covers their
mutable records as well as OpenCode/ZCode.

Native filesystem watching is registered between the initial file snapshot and
the EOF-seeding pass, so appends during startup remain visible. The periodic
scan is a 30-second fallback for missed notifications and roots created after
startup in standalone Relay feeds. The viewer-managed stdio child uses a
five-minute fallback because viewer-core already owns native index watches and
durable recovery; this avoids duplicate whole-history scans while idle.
Watcher notifications retain and coalesce their affected paths, so
normal updates inspect only changed files instead of rescanning every session.
The callback inbox bounds unique paths and coalesces bursts before scanning;
overflow requests a full recovery scan. Discovery skips nested directory
symlinks to avoid loops, while configured symlinked roots still work.
OpenCode/ZCode are watched non-recursively at its data directory plus the database and
SQLite WAL file; its transient SHM index is deliberately excluded because
readers can update it and feed their own watcher notifications back into the
relay. Unrelated logs, snapshots, and auth files do not trigger database work.
macOS uses the kqueue backend because FSEvents can omit these session-file
writes. Native watcher creation, registration, or runtime failure retires the
backend and reports one warning while Relay continues at its configured polling
interval (30 seconds standalone, five minutes for the viewer-managed child).
This includes macOS descriptor exhaustion on large recursive session trees.
Partial registrations are released before session discovery; failed backends
are not repeatedly recreated. The viewer's independent FSEvents index watcher
and provider-local recovery continue to refresh its snapshots.
Newly discovered or replaced files emit all normalized events beginning at the
third-most-recent message by default. `--replay=<count>` changes that window,
while `--replay-all` emits every complete record. These replay options only
apply to files discovered or replaced after startup.

`stdout` supports `--format pretty|summary|json` and defaults to `summary`.
Human-readable formats include the event timestamp, Codex Desktop project name
when available, abbreviated session id, and message id/parent when available.
Pretty output also prints the full session context before the first event
observed for each session. `--color` adds ANSI color to human output. JSON
remains colorless `RelayRecord` JSONL even when `--color` is present. JSON
flushes after each record, human output after each event; diagnostics stay on stderr.

`zeromq` binds `tcp://127.0.0.1:5556` by default. Each publication is a two-frame
ZeroMQ message:

1. `codex.<session_id>`, `pi.<session_id>`, or `opencode.<session_id>` topic
2. serialized `RelayRecord` JSON

`RelayRecord` wraps zero or more ordered `AgentEvent`s in `events`, with a
source-scoped `record_id`, `operation`, optional sibling `native` (opt-in),
source path, topic, and `SessionContext`. This replaces the single `event`
wire field; all bundled pets migrate together via `apps/shared/relay.ts`.
JSONL lines stay atomic; OpenCode messages plus parts are replacement snapshots
keyed by message ID, with removals for deleted messages in observed sessions.
See [Relay records](relay.md) for the contract and snapshot/resync limitations.
Context includes session id, optional parent/title, cwd and
start time, optional agent path/nickname/role, plus a project object. That
object carries the distinct `project_name`, `folder_name`, and
`repository_name` fields as well as the existing folder path, repository URL,
branch, commit, and compatibility `name`. For Codex sessions, `project_name`
comes from Codex Desktop's optional `.codex-global-state.json`: direct thread
assignment wins, then parent-thread assignment, then the longest matching
workspace root. Relay reloads this catalog when the file changes. Missing or
malformed Desktop metadata does not stop Relay.
`folder_name` comes from the cwd basename and `repository_name` from the Git
remote. Agent metadata comes only from the first session header, including its
thread-spawn source when needed. Missing paths remain null for root and
subagent sessions; the relay does not derive `/root`. Title is never invented
when the provider file does not contain one.

Pretty session context shows `agent_path` only when it is present and not
`/root`. Summary lines include the same paths as `agent=<path>`. JSON preserves
the recorded value unchanged, including null or an explicit `/root`.

The relay publishes all normalized events, including reasoning, tool calls,
errors, lifecycle events, and unknown provider-native shapes. It buffers partial
JSONL records, discovers newly created files, handles truncation/replacement,
and combines native filesystem notifications with a periodic rescan. OpenCode
session summaries are cached, so a database notification reloads only new or
changed sessions on the normal path; if no summaries change, it reloads current
sessions once to catch in-place message/part edits. A simultaneous summary
change in another session can mask such an edit until a later fallback scan.
New sessions use the replay window, while changed message records
republish their whole normalized batch. JSONL updates decode each appended
complete line once. The viewer uses the snapshot service above when configured;
the publication modes retain their existing best-effort behavior.
Recoverable scan failures are reported per file or provider without dropping
successful records from that pass; failed OpenCode sessions remain eligible for
retry. OpenCode/ZCode catalog refresh counts messages with one grouped query
instead of a query per session. Managed hints omit transcript/native bodies,
including source records larger than the pipe's 8 MiB frame limit.
Watcher paths now accumulate in a bounded inbox; overflow requests a complete
recovery scan. See [Relay I/O measurements](relay-performance.md) for the
first baseline comparison and benchmark driver. A later
[I/O reduction pass](relay-io-reduction.md) reuses one SQLite connection
for an OpenCode/ZCode catalog and its selected sessions, removing repeated
database opens and page reads, including during the all-session fallback for
timestamp-free part edits. Full record loads reuse messages for counts and
untitled previews. JSONL scans now use one metadata lookup per tracked file.
Codex/Pi directory notifications avoid a second metadata probe for discovered
rollouts, and startup reuses each header file handle to check only the final
byte of newline-terminated files before following at EOF. Stateful Codex feeds
silently restore the original prefix once on the first append, retaining
pre-start question/tool/compaction correlation and current cwd. Idle startup
stays cheap; the first active append pays for that prefix read, and later
appends remain incremental. Mutable pet activity matching compares event
occurrence counts rather than array slots, so shifted context events do not
replay unchanged replies. Metadata errors
retain file state for retry.
The database is opened read-only with WAL visibility and an immutable fallback;
the relay never runs provider migrations.

The reusable relay loop lives in the library as `SessionRelay`. `RelayConfig`
controls provider roots, native inclusion, new-file replay, and the periodic recovery interval.
Library consumers call `next_update().await`; notification and scan failures
that can be retried are returned as warnings alongside `TailUpdate.records`.

## Discord Pet

`apps/discord-pet` is a Bun/TypeScript application that consumes Relay JSONL
and mirrors root Codex and Pi conversations into Discord. By default it runs
an incremental workspace Relay build and spawns
`tokn-session-relay stdout --format json`; `--stdin` consumes an existing
pipeline instead. It reads `~/.tokn/pet/discord.yaml`, validates the bot and
configured guild/channel through Discord's REST API, and creates one public
thread per root session. It publishes root user messages and final assistant
messages only. Commentary, reasoning, tools, and child sessions are ignored.

The YAML contains `bot_token`, `guild_id`, and `channel_id`. Thread mappings are
persisted beside it, so later turns continue in the same thread after a process
restart. The default config uses `discord-state.json`; named configs derive
distinct state filenames. Discord embeds are split against the platform's
UTF-16 length accounting, mentions are disabled, transient requests and rate
limits are retried, and the token is never logged. The bot needs no privileged
intents.

`bun run login` from `apps/discord-pet` is the preferred configuration path. It
first walks through Guild Install and waits for the bot to appear in the server,
then prints where to obtain the bot token and Discord IDs. It hides token input,
asks before replacing an existing file, validates that the authenticated bot
can access the channel and that the channel belongs to the configured guild,
then writes the YAML with owner-only permissions. The validated identity is
also recorded as optional `bot_username`; configs created before that field
remain valid. `--config` overrides the destination.

Existing files start at their snapshotted EOF. Newly discovered files use the
relay's three-message replay window so the first prompt is not missed. See
`apps/discord-pet/README.md` for setup and permissions.

## Pet Supervisor

`apps/pet` is the high-level Bun supervisor. It owns one Relay stream, evaluates
declarative fan-out rules, and delivers matching `RelayEvent`s to bounded,
serial queues for in-process async worker objects. Downstream workers are not
subprocesses. The initial worker types are terminal and Discord; multiple named
Discord workers may each reference a different credential/channel YAML and use
independent persistent thread maps.

The checked-in `pet.example.yaml` sends the complete Relay stream to terminal
so its state inference retains tool, reasoning, error, and lifecycle context.
It sends root user messages and final assistant messages to `discord_volty`
only when `SessionContext.project.repository_name` matches the case-insensitive
glob `volty*`. Rules fan out, AND fields inside one `when`, OR values inside
arrays, deduplicate targets, and drop events with no match.

Workers expose `start`, `handle`, and `stop`. A failure handling one event is
reported without poisoning later queue work. The default per-worker capacity is
256; full queues backpressure Relay consumption rather than dropping events.
Terminal `q`/Escape aborts the shared source and shuts every worker down.

## Terminal Pet

`apps/terminal-pet` is a Bun/TypeScript prototype that consumes Relay JSONL and
shows one graphical terminal companion beside a multi-session roster. It runs
an incremental workspace Relay build, then spawns
`tokn-session-relay stdout --format json`, or accepts an existing stream with
`--stdin`.

The reducer keeps a session graph keyed by Relay topic. Root tasks are rendered
as project-labelled families, with active and recent subagents nested beneath
them by `parent_session_id`. Provisional child rows appear as soon as a parent
reports `agent_activity.started` and reconcile when the child's own Relay topic
arrives. Child urgency bubbles into the root summary while automatic focus
stays on the actionable child. `interacted` is only an annotation;
`interrupted` becomes a recent Interrupted outcome rather than falsely showing
Blocked. Stable agent activity is deduplicated by provider and event id, and
provider occurrence times prevent replayed old activity from looking current.

Within each family, state still uses
`needs_input > blocked > ready > running > idle`, followed by idle sessions
that were inferred Ready or Interrupted in the last five minutes. Up/Down or
`j`/`k` selects another session by topic, `a` restores automatic focus, and
`Enter` opens a composer for the focused session. A second `Enter` submits the
message and `Escape` cancels it. Pi input records the observed Relay path,
resolves the live bridge descriptor, and submits an `auto` request to the
owning Pi process's Unix socket. Idle input starts immediately and busy input
enters Pi's follow-up queue. Root Codex input first uses the Desktop IPC owner.
A missing/refused IPC endpoint or explicit `no-client-found` response falls
back to one `codex exec resume` turn with the prompt on stdin; ambiguous IPC
failures never fall back. The CLI route restores the latest model and reasoning
effort from the rollout, and `TOKN_CODEX_BIN` overrides executable discovery.
Codex subagents and unobserved sessions remain read-only. `c` acknowledges
the selected notification. Responsive text rows keep concurrent
and recent sessions visible; roster rows use the state glyph plus a compact
provider badge instead of repeating the state label. The renderer uses overflow
windows around a manual selection so it cannot disappear off-screen. Root
labels prefer `project_name`, then folder name, repository name, and the legacy
inferred name. Child labels prefer agent nickname, then agent path. Wide
terminals show the art and roster side by side, while narrow terminals become
roster-only.

States currently derive from normalized messages, reasoning, tool calls,
errors, goals, and preserved input-request events. Codex task start/complete
and abort records now normalize into turn lifecycle, but the reducer still uses
leases and a short ready debounce instead of claiming authoritative runtime
status. The recent-Ready roster is explicitly an observed-run heuristic, not an
authoritative completion log. It includes only work seen while the pet is
running because Relay seeds existing session files from their snapshotted EOF.
Codex commentary messages count as progress rather than completion now that the
normalized message delivery is preserved.

Provider input bridges live under the top-level `extensions/` directory. The
Pi bridge is an opt-in extension that starts a process-instance Unix socket for
interactive sessions and publishes a session-scoped descriptor in a private
runtime directory. Requests are bound to both the Pi session and live process
generation. Idle input starts immediately; busy input defaults to Pi's
follow-up queue, with explicit steering available. Request IDs are deduplicated
within the bridge process. Admission only means Pi's live runtime accepted the
input; Relay observing the resulting user message remains the authoritative
confirmation. Terminal-pet consumes this descriptor and shares the bridge wire
contract from `extensions/pi/lib/`; it does not fall back to a second Pi
process when the bridge is unavailable.

`extensions/codex/` now contains an isolated experiment for Codex App's private
length-prefixed JSON IPC router. The client requires an explicit IPC endpoint:
a Unix socket on macOS/Unix or a local Windows named pipe. Platform discovery
maps `$CODEX_HOME/ipc/ipc.sock` on Unix and `\\.\pipe\codex-ipc` on Windows.
The client sends the observed version-2 `thread-follower-start-turn` request
(Desktop build 26.901.41123), using the rollout thread id as `conversationId`
and `turnStart.request.threadId`. The version-1 `turnStartParams` shape no longer
matches that build. Requests allow the router's ten-second owner-discovery
window to complete. An isolated fake desktop
router exercises client initialization, owner discovery, forwarding, and the
successful response path over the native transport on Linux, macOS, and Windows
CI. Fake-router error responses are tested on Unix only because Bun 1.3.13 does
not flush those server-side named-pipe responses on Windows. Its
lab owner can forward accepted input to a standalone `codex app-server` under a
temporary `CODEX_HOME`; the local smoke passes with `deepseek-v4-flash` at
`http://localhost:4141/v1`. These are protocol and transport regression tests,
not general compatibility guarantees for future Codex App builds. Real IPC
delivery has been observed in persisted rollouts; that alone does not validate
Desktop rendering, which also requires `text_elements` on text inputs.
Model and effort overrides require a version-1
`thread-follower-update-thread-settings` request before start-turn; inline
start-turn fields are silently replaced by the owning window's current settings.
The update is retained for subsequent turns. Terminal Pet uses the client for
root Codex session input and falls back to non-interactive CLI resume only when
the endpoint is unavailable or no App window owns the session. The desktop IPC
contract is private and must remain a fail-closed
compatibility transport rather than being treated as a supported app-server
API.

Rendering uses Kitty graphics where available, the Kitty local-file protocol
in iTerm2 3.6+, and a truecolor ANSI half-block fallback. Wide mode includes a
focused-session detail panel with the current activity kind/detail, age, and
working directory when available; narrow modes preserve the compact roster.
`bun run dev` cycles through states for art iteration; `bun run check` runs
strict TypeScript and Bun tests. The checked-in Hachiware frames are explicitly
prototype-only fan art and must be replaced before publishing or distributing
the project.

## Desktop Session Viewer

The viewer switches to a native modal session drawer at 860px, preserving the
mounted sidebar across resizing, containing keyboard focus, and focusing search
on open. Provider filters wrap and include a reset action. Both desktop and browser reserve
remaining height for the timeline. Relay controls live in the bottom status bar
and open a floating Connection panel; index status is also a clickable panel
trigger. Browser, Hub and paired-host connections use the same bottom placement,
with host switching and sign-out actions in their Connection panel. Panels dismiss
on Escape, outside click, or keyboard focus leaving.
Session rows show a title, distinct preview, provider and recency rather than
provider-letter avatars and IDs; full IDs remain in row tooltips and labels.
The composer starts at one line, expands on focus or a draft, grows within a
viewport bound, and keeps Send inside the input. Drafts and delivery diagnostics
retain the existing per-session safeguards.

`apps/viewer` is a Tauri 2/React desktop and browser viewer for historical Pi,
Codex, OpenCode, ZCode, WorkBuddy, and DSH sessions. It aggregates root sessions
into one searchable, provider-filterable sidebar, lazily expands known
subagents into a tree, renders the selected session's normalized events as a
conversation, and keeps reasoning, tools, metadata, errors, and unknown events
inspectable. A failure in one provider is
reported without preventing the other providers from loading.

The conversation footer sends multiline messages through native Rust live-input
transports in `viewer-core`, shared by Tauri and authenticated HTTP commands.
The Desktop route for root Codex tasks uses the owning client through legacy
local IPC. Text inputs include `text_elements: []`, which the Desktop renderer
requires to render the optimistic turn.
Some Desktop launches lack this endpoint. A socket file can also exist without
accepting connections. The viewer reports the missing and refusing endpoint
conditions separately. When the composer and connection selector report the same
condition, **Retry connection** rechecks both.
Existing Pi sessions use their exact live session's opt-in input bridge;
locally created viewer-owned Pi sessions use their managed RPC process. Both
start idle turns or queue busy follow-ups. Other providers, Codex subagents, and External snapshot
mode are unavailable. Catalog membership and a fresh source header validate
every target. Availability checks do not submit input. Drafts stay in memory
per session; Cmd/Ctrl+Enter sends. Admission clears the draft, while uncertain
delivery retains it and requires explicit editing before another send; the
footer preserves backend and connection diagnostics alongside that notice. There
is no optimistic transcript or automatic resend. Acceptance triggers bounded
history refreshes immediately and at 1/3/8/20 seconds, covering delayed provider
writes or missed live notifications while preserving loaded history and reading
position. Refreshes coalesce with live reads and stop on session/machine changes.
The bounded in-memory request cache deduplicates UUIDs and guards the resolved
runtime owner against parallel
sends, including when the HTTP caller disconnects. Limits are 16,384 Unicode
characters and Pi's 32 KiB encoded frame. Markdown whitespace is preserved.

The conversation keeps user prompts and final assistant replies visible. A
contiguous stretch of intermediate assistant progress and non-message activity
with substantive work (including a non-final assistant message) is represented
by a work trajectory item; metadata-only stretches remain flat.
Terminal bookkeeping written after a final reply also remains chronological,
inspectable flat rows rather than creating a second `Worked` item.
Observed turn starts show `Working for …` with a ticking elapsed time and
auto-expand while following if no older section is open. The latest working
turn auto-collapses once when it transitions to `Worked` while following.
Already finished turns reopened by the reader stay open when newer items or
turns arrive, including generation resets. Manual collapses of the same turn
survive refreshes and pending requests.
Jump to latest explicitly opens current work. Without reliable
turn signals the label is neutral `Work`, not a claim of runtime activity.
Duration uses provider timestamps, never session-file metadata.
Expanding a trajectory lazily loads its contained normal event cards
through a separately bounded page, preserving per-event inspection and verified
direct-child delegation navigation. A trajectory is a viewer projection, not a
provider-authoritative turn. Its identity uses the earliest normalized source
event in the folded run, so it remains expandable when more work or a matching
tool result is appended after the outer timeline loads.

**Show technical events** in Session details reveals routine lifecycle records
and all three accounting kinds in both the main timeline and loaded work
pages. The preference defaults off and persists on the device. Accounting
keeps each source record, scope and total. Viewer-core identifies bookkeeping
using validated kinds and a provider-record allowlist. Successful Codex
completion markers can hide their final-message echo. Substantive content,
unknowns, errors and exceptional lifecycle outcomes stay visible. A recorded
active turn can show **Working** before its first operation. Completed
bookkeeping-only segments remain individual technical records. The preference
leaves stored history, cursors and event inspection intact. Filtered empty ranges
retain pagination controls.

Visible user and assistant messages, expanded reasoning, and readable inspector
content render GitHub-flavored Markdown. Raw HTML is disabled, images become
inert placeholders, and links cannot navigate the WebView.

Assistant replies use one translation icon beside **Inspect message** for
translation, toggling the original and retry. Progress and cancellation appear
below the footer controls. The desktop app uses Apple Translation on macOS 15+.
A small SwiftUI host in the existing window owns the native session
and Apple's language-download UI; async Tauri commands bridge bounded prose
batches and cancellation. Native failures preserve Apple's failure reason and
carry an explicit recovery hint for internal engine errors, which can include
missing/inconsistent language assets even when macOS reports them installed.
These errors offer **Open Translation Settings**, a local-only async command
with a fixed Language & Region translation-sheet destination and pane fallback.
The action opens settings on the viewing Mac even for remote sessions; browser,
unsupported-language, and cancellation errors do not offer it. A failed launch
retains the translation error and manual settings path; retry/navigation retires
stale recovery state. Browser responses use the browser's local Translator
and Language Detector APIs when available, with feature/language-pair checks,
download progress, and a Continue translation action when model preparation
requires a fresh user gesture. Browser translation needs HTTPS or a trustworthy
loopback origin. Translation runs without a viewer-api translation endpoint.
Other desktop platforms still lack a native translation engine.
The frontend loads complete bounded message detail, translates Markdown text
nodes, and retains code, URLs, and structure. Formatting boundaries limit
translation context. Originals remain available with a toggle and in Inspector;
results live only in the mounted card, with source-change invalidation. Both
engines cancel pending work and release job resources on completion or unmount. Nested
trajectory responses use the same component. Mac builds require Xcode 16+ and a
macOS 15+ SDK for the Swift bridge; other platforms skip it.
Truncated assistant previews include a full-text revision in page and detail
responses. Translation survives an unchanged page refresh and rejects detail
from a changed response before starting the engine. Older servers retain
conservative refresh invalidation. The Markdown translator recovers text spans
around GFM `www.` autolinks and keeps link destinations out of translation.

Known code-execution, terminal, shell, file, search, web, and task events have
source-neutral tool cards with compact command, path, query, status, and change
facts. Providers still contribute an append-only fact stream, but the shared
core `ToolOperationAssembler` turns safely correlated invocation, progress, and
result records into one logical historical operation. The viewer consequently
shows one card, with a derived `pending`/`running`/`completed`/`failed` state;
its normalized Inspector view contains the semantic input and final output,
while the Native tab shows any provider-native envelopes the adapter retained
from contributing records. Completed cards sit at their terminal source record
so intervening assistant activity remains chronological. Missing or overlapping
call IDs deliberately remain separate rather than being guessed.

Expanding a tool loads a bounded plain-text or JSON output preview without
opening the inspector; the inspector remains available as a separate action.
Semantic results with a readable `text` field display that text directly rather
than surrounding response metadata. Inline output retains at most 64 KiB with
both its head and tail visible and never renders provider output as Markdown or
HTML. Codex Code Mode wrappers are decoded only for the generated single-call
`write_stdin` and `exec_command` shapes; arbitrary JavaScript remains a raw
Code Execution operation.

Usage events have dedicated token cards. The card labels model-call,
operation-total, and replaceable session-snapshot scopes so users do not sum
unrelated rows; cache counts are already included in input, while reasoning and
total counters remain provider-reported. Usage-card `u64` counters cross the
viewer IPC as decimal strings to avoid JavaScript precision loss. Reasoning
cards use a sanitized one-line preview and load readable Markdown lazily when
expanded.
Encrypted and provider-redacted reasoning remain opaque in the timeline; a
redaction is visible metadata rather than a hidden event.

The Tauri backend calls `tokn-session-client`, `tokn-session-core`, and
`tokn-session-render` directly from async commands for local providers, and uses
received Relay snapshots for covered providers. It does not parse CLI output.
The frontend receives source-neutral snake-case
DTOs with opaque, source-aware session keys. Session and event pages keep IPC
responses bounded, including tool-card command and query fields, while expanded
native event detail and inline tool output are fetched lazily and hidden Pi
content stays redacted.

For Automatic and Local modes, viewer-core owns a SQLite index at
`~/.tokn/sessions/index.sqlite`. It stores
opaque source checkpoints; source/session identity and paths; bounded sidebar
metadata (title, preview, cwd, timestamps, parent, and agent labels); and
opaque attention markers/revisions. It never stores normalized event records,
provider-native payloads, reasoning, tool input/output, or full message bodies.
Title and preview are retained presentation text, and a preview can derive from
a user prompt, so index-only does not mean zero textual metadata. A successful
stable header pass commits a provider catalog sentinel immediately, so sidebar,
search, and tree IPC read only durable index rows without waiting for every
session body. A provider without that sentinel is reported as indexing; the UI
never falls back to native headers or synchronously hydrates missing metadata.
The background body pass backfills its bounded title/preview metadata together
with attention, while later blank lightweight headers preserve that backfill
until a successful body refresh replaces it. The initial viewer leaves its main
pane unselected; an explicit selection opens its conversation snapshot while
the background indexer separately reads bodies for bounded metadata and attention. The selected session's normalized `total_events` arrives
with its first event page. The existing CLI continues to use the counted
`list_sessions` API. The scheduler emits its sidebar refresh as soon as that
catalog transaction commits, before later bounded body work.

One viewer-core indexer owns each database through an OS-held sidecar lock
(`index.sqlite.indexer.lock`). Other viewer/API processes query SQLite WAL, poll
its data version once per second, and show `Using shared session index`. They
never scan providers until acquiring the released lock. The lease survives
async task cancellation until any outstanding blocking scan finishes, and the
OS releases it after a process exits. Explicit retries append a request generation
to `index.sqlite.indexer.retry`, which the owner checks without consuming another
process's request. Do not delete these sidecars while viewers are running.
Processes sharing an index must use the same provider-root configuration; use
separate `--index-path` values for different source sets. Detailed active-provider
progress and errors currently belong to the owner; followers expose shared
ownership and durable queue counts, not the owner's live progress snapshot.
External mode releases the native lease and continues querying its chosen server.

Relay records are bounded advisory indexer hints: Codex/Pi target changed paths;
other providers request provider-local discovery. A lagged Relay hint receiver drops
its historical backlog instead of escalating it to a global catalog; native file
watchers and periodic recovery cover missed feed events.

The viewer also keeps a process-local operational snapshot for its one index
scheduler. It contains only a monotonic string revision, provider identities
and counts, the remaining body queue, and sanitized scheduler failure
categories; it never reads provider storage or caches historical bodies.
`session-index-progress` is deliberately separate from the durable
`session-index-changed` sidebar signal, so an active-provider or queue-count
update does not reload the session list. The React client subscribes before it
reads the snapshot and ignores an older revision that arrives afterward.

A persistent bottom status bar describes the work in plain language: `Finding
sessions`, `Checking for changes`, `Loading details`, `Queued`, or `Up to date`.
`Finding sessions` is reserved for provider discovery; a watcher-led check of
an already indexed Codex or Pi rollout file says `Checking for changes`.
Its bell opens a
non-modal operational center with every provider's state, readable warnings,
and a durable `completed / total` detail count for its current catalog
baseline. Only the provider owning the current bounded body job is shown as
loading; providers with work waiting behind it are queued. The fraction derives
from staged source-cursor generations plus unbaselined rows, so it survives a
viewer restart and resets cleanly when a catalog establishes fresh body work.
The normal progress label is intentionally not a live announcement on every
count tick. Retrying queues a coalesced wake for the existing scheduler and
forces its next pass to be a catalog pass; it never starts a second competing
provider scan.

`sources` remains the normalized owner of `provider` and `source_key`.
`indexed_sessions` is a read-only SQLite view that joins those fields onto every
session row for diagnostics and future read-only consumers.

After cataloging, reconciliation backfills bodies, bounded presentation
metadata, and attention in newest-first batches of at most eight attempts.
Provider fractions count present sessions with durable body baselines, including
completed sources, so unchanged catalogs and restarts retain progress. Source
changes can requeue sessions and removals reduce the inventory. Discarded stale
attempts remain separate from completions; the notification's “This batch” metric
describes only the current or latest pass. Live catalog activity preserves the
body deadline, and an overdue body pass runs before more catalog/file work after
allowing one full recovery catalog. Compressed archive eligibility is unchanged.
Codex and Pi session roots use
the cross-platform `notify` watcher: an ordinary data or metadata change to an
already indexed JSONL file reads only that file's header and stages only its
body source. Notifications coalesce for 200 ms (with a one-second maximum
batch age), so one appended record does not produce several reads. A created
JSONL path receives that same identity-checked direct read; it commits only if
it is the existing one-to-one source, while a new, moved, replaced, or unknown
source immediately requests a complete catalog. A direct header read that races
a write retries that same source after one second, up to three times, before it
uses the full recovery path. Remove, rename, directory, overflow/rescan, and
source-identity events deliberately use complete cataloging, preserving atomic
relocation and unread handling. Each existing rollout root also keeps a small
non-recursive parent watch, so a later root removal or rename reaches that same
recovery path instead of stranding its recursive watcher. A Notify backend
error first runs one complete recovery catalog, then disables the native watcher
and falls back to the provider-local cadence instead of repeatedly rescanning
on every error.

The full all-provider header catalog now runs at startup, on an explicit retry,
for those structural/recovery cases, and every five minutes as a safety sweep;
it is no longer the normal steady-state update mechanism for active Codex/Pi
rollouts. On macOS, the FSEvents backend reports stream startup failure before
the first catalog, so failed roots immediately qualify for provider-local
recovery. The catalog runs in the background after the registration attempt.
OpenCode, ZCode, WorkBuddy, and DSH retain a ten-second *provider-local*
catalog cadence, and a Codex/Pi root with no working native registration joins
that subset. This preserves their update latency without repeatedly discovering
large watched rollout trees. The standard macOS tests cover registration and
periodic recovery. On a native macOS host, run the strict callback smoke separately
with `cargo test -p tokn-viewer-core --lib native_watcher_targets_an_appended_rollout_file -- --ignored`.
While eligible rows remain unbaselined, a five-second
body-only cadence advances the next batch without rediscovering the whole provider.
Active Codex/Pi JSONL uses retained incremental readers; cold backfill keeps its
quiet-period and size limits. A body failure remains visible but is not retried each batch;
a source-generation change or explicit retry makes it eligible again. When no
body work is eligible, the one-second lease tick checks only SQLite's cheap data
version and does not enumerate the index.
A membership or source-revision race, provider catalog warning, or transient
refresh failure keeps the prior rows visible and makes up to two one-second
retries of the relevant catalog scope before returning to its normal cadence;
mutable title, preview, and modification-time changes are intentionally not
catalog races. A newly cataloged row never
shows a dot before its body finishes, except a relocated row that retains an
existing unread state while its new path is validated. The initial catalog
establishes no unread attention; a session first discovered after that catalog
can become unread only after its body confirms completed, unhidden final
assistant replies. User messages, commentary, tools, reasoning, and metadata
never increase the unread count. OpenCode and ZCode mutable assistant text stays
in progress until its native message completes. Revisions advance by the number of new final
messages, not by refresh count; multipart replies with the same message identity
count once. History reductions retire removed unread replies without rewinding
revisions. Older user-plus-assistant markers establish a quiet final-only baseline.
The compact marker also stores running state, derived from turn boundaries and
work events; final replies, turn completion/interruption, and provider errors
stop it. Known running rows reconcile even when a cold JSONL body would normally
be deferred or catalog-only; v3 running markers receive a one-time body recheck
when upgrading to v4, including already-matching source cursors. Unrelated cold
histories retain their lazy body policy. Semantic updates use this same
session-wide activity projection, independent of visible groups or history
windows. Compact notifications include canonical ancestors so collapsed running
indicators clear when the last active descendant stops. Unknown activity is not
inferred from file modification alone.
Question attention is independent of read acknowledgement and is session-local;
it does not increase final-reply unread counts or propagate to ancestors.
Outstanding questions have a separate badge and navigable session notices.
Among activity/unread indicators, a running circle takes precedence;
otherwise one unread reply is a dot, multiple replies show a count, and read
sessions have no indicator. Unread counts belong only to the session itself;
subagent replies never contribute to an ancestor’s unread state or count.
Canonical ancestors still aggregate descendant running state.
A newest event page acknowledges only its captured revision after React commits
it and the view is following latest; scrolling up retains unread counts.
A downward scroll to the physical end clears the New activity action and
acknowledges that page, even when the final wheel gesture has no scroll delta.
Layout clamping alone does not resume following or mark the page read.
Successful body refreshes separately name `updated_session_keys`, letting the selected timeline
refresh tool/progress/lifecycle changes without creating unread attention.
Unrelated indexing does not reload the conversation.

An index cursor is an opaque source revision, not a byte offset or event-page
cursor. File-backed sources use a metadata fingerprint; OpenCode uses its
database and WAL, deliberately excluding its reader-writable SHM file. A
header-only metadata change is written without replaying an unchanged session
body, preserving its attention state. The catalog pass and its later body pass
both carry optimistic source-cursor preconditions: the body result must still
match the catalog snapshot before it can commit. A checkpoint contains both the
provider-owned cursor and an index-owned mutation generation, so an unchanged
provider cursor cannot let a stale catalog/body write overwrite newer metadata.
Catalog source replacements commit atomically, and these staged checks prevent
concurrent viewers from overwriting a newer catalog or attention snapshot with
stale work. A failed or racing scan retains the last good index rows; actual
provider read failures report an isolated warning, while ordinary catalog races
retry quietly. Warning changes refresh the sidebar too. When a session file
moves between sources, a staged target preserves any existing unread state and
body-derived title/preview fallback until its body validation succeeds, so a
transient archive read failure cannot clear a dot or an established label.

Session rows prefer a non-placeholder provider title, then the first meaningful
user-prompt preview, then a child agent nickname, role, or path, and finally
`Untitled session`. The shortened session id is shown separately and the full
id remains available through the row's accessible label and tooltip. Titles,
previews, and agent labels are normalized to bounded, single-line text before
IPC; ANSI escapes, control characters, and bidirectional override or isolate
marks are removed. Root search matches title and preview as well as session id,
project, cwd, and agent identity.

Event paging currently bounds the data sent across IPC, not all source-reader
memory: a provider parser may still load the full selected session before
producing a page. A one-entry normalized-session cache avoids reparsing between
page and inspector requests and invalidates on source revision changes,
including OpenCode's database/WAL dependencies. This cache is separate from the
durable sidebar index checkpoint, which tracks the same storage dependencies.
Periodic sidebar reconciliation remains the fallback. Native incremental
cataloging currently covers only Codex and Pi JSONL rollouts; OpenCode, ZCode,
WorkBuddy, and DSH receive a ten-second provider-local header catalog until
they gain precise invalidation paths. When all Codex roots are watched, Codex
`state_5.sqlite`-only presentation changes still wait for the all-provider
recovery catalog (or an explicit Retry); if native Codex watching is unavailable,
the ten-second provider-local fallback reads that metadata too.
Each normalized and provider-native inspector representation is capped at 512 KiB before IPC;
oversized values are replaced by structured JSON truncation metadata. A full,
uncapped export path is not implemented yet.

Visible message previews retain up to 16 KiB characters so Markdown blocks can
render directly in the timeline. Other event summaries and hidden/redacted
content retain the compact 500-character budget. Longer messages can still be
loaded through the normalized inspector detail, subject to its 512 KiB
representation cap.

The root roster stays paged and does not eagerly serialize every descendant.
Each expandable session uses a separate bounded, metadata-only direct-child
query. Parent-child edges are resolved within one provider after duplicate IDs
are canonicalized by newest provider timestamp (then path); orphaned and cyclic
records remain visible as roots instead of disappearing. `agent_path`, nickname,
and role cross the viewer boundary as sanitized bounded labels. A parent
timeline shows a historical delegation card only when an `agent_activity` target
id resolves to its canonical, same-provider direct child; unknown, ambiguous,
cross-provider, or non-child targets remain visible but are not navigable.
Opening that card materializes the verified child in the sidebar and selects its
independent timeline. Child searches are not yet included in root search, and
historical headers or activity cards do not claim live subagent status.
Communication cards also resolve senders within the same canonical relation
tree, including parent and sibling senders. A path must match uniquely; explicit
session IDs must agree with any supplied path. Summary pages contain presence
flags only; message expansion and inspector content load the readable body.

Codex normalization follows the first session header's `history_mode`. Legacy
rollouts keep their response-item and legacy-event projection, while paginated
rollouts use canonical `item_started`/`item_completed` records and suppress
duplicate raw response records. Raw reasoning remains authoritative so its
encrypted content is retained. Incoming `agent_message` response records are
also preserved because they have no canonical completed-item duplicate.
Every current Codex turn-item and extension kind
has an explicit disposition; malformed and future shapes remain visible as
subtype-specific unknown events.

## Provider Sources

- Pi session roots resolve in this order: `--session-dir`,
  `$PI_CODING_AGENT_SESSION_DIR`, `$PI_CODING_AGENT_DIR/sessions`, then the
  platform home directory's `.pi/agent/sessions`. Pi environment overrides
  expand a leading `~` like the upstream agent.
- DSH reads legacy and versioned `session[.vN].jsonl[.zstd]` recursively from
  `$DSH_HOME/sessions` or `~/.dsh/sessions`, with `--session-dir` overriding it.
  `show` accepts paths and exact/unambiguous-prefix IDs. `resume` and tree scope
  also work. Compressed files support concatenated frames. Invalid JSON,
  corrupt/truncated frames, invalid packed runs, and unsupported format versions
  are reported, never repaired. Current `.segments/sessions.sqlite` traces use
  the database path plus exact native session ID; Client/Viewer/Relay also track
  its WAL. CLI create/append remain unavailable; Viewer input uses Gateway.
- Codex reads JSONL and `.jsonl.zst` from `sessions` and `archived_sessions` below a valid,
  non-empty `$CODEX_HOME`, falling back to the platform home directory's
  `.codex`; `--session-dir` still overrides discovery directly.
- OpenCode uses `--session-dir` first, then `$OPENCODE_DB`; absolute database
  overrides are used directly and relative overrides resolve below the
  OpenCode data directory. That data directory is `$XDG_DATA_HOME/opencode`,
  falling back to the upstream home-directory `.local/share/opencode` path.
  In-memory databases are rejected because historical discovery requires
  persisted sessions.
- OpenCode opens its database with a WAL-aware read-only SQLite URI so active WAL data is visible without application writes; if that cannot open, it falls back to immutable read-only mode. Viewing sessions never runs migrations.
- OpenCode validates the detected storage generation: V1 `session`/`message`/`part`, earlier inline V2, or current `session_v2`/`session_message` with ordered `session_part` rows. It detects optional columns from the actual SQLite schema and rejects ambiguous ownership across metadata tables.
- OpenCode accepts schemas both with and without the optional `session.model` column; it never runs migrations against the user database.
- ZCode reads its extended OpenCode-compatible SQLite store from
  `--session-dir`, `ZCODE_SESSION_DB_PATH` or `ZCODE_SESSION_DB`, the user
  config's `storage.sessionDbPath`, or the default `~/.zcode/cli/db/db.sqlite`.
  Migrated stores use canonical model fields and native message/part order.
  Explicit directories may be either the storage
  root or the directory containing `db.sqlite`. The database is opened
  read-only with WAL visibility and the same immutable fallback as OpenCode.
  ZCode message semantics preserve model-only records as hidden provenance,
  reasoning signatures remain available, and known runtime model/shell,
  checkpoint, and input-resolution entries normalize into provider or metadata
  events. Metadata entries retain their native envelopes, while future runtime
  entry kinds remain visible as unknown events.
- WorkBuddy reads the read-only `workbuddy.db` catalog and per-session JSONL
  histories below `projects`. `--session-dir` overrides discovery;
  `$WORKBUDDY_CONFIG_DIR`, `$CODEBUDDY_CONFIG_DIR`, and then
  `~/.workbuddy-ai` provide the default root.
  Catalog metadata is merged with discovered JSONL so headless or otherwise
  uncataloged histories remain listable. Session paths point to the JSONL body,
  and explicit JSONL paths work for `show`. The observed schema has message
  ancestry but no session-level parent relationship, so tree scope treats each
  WorkBuddy history as a leaf. Loading never writes catalog rows or JSONL
  histories; a catalog without a live WAL is opened immutable, while a
  non-empty WAL is read through SQLite's read-only WAL-aware mode.

`SessionRef` and `SessionHeader` carry optional `title` and `preview` fields in
addition to relationship and agent identity. Successful background body loads
can persist their bounded reference title/preview in the index when header-only
discovery lacks those fields; no selected-session load writes presentation data
back. Codex uses a read-only, fail-soft
lookup of the optional private `state_5.sqlite` title metadata, correlated by
both thread id and rollout path, with legacy `session_index.jsonl` names and a
bounded rollout scan as fallbacks. Its state location follows `config.toml`
`sqlite_home`, `CODEX_SQLITE_HOME`, then Codex home. Pi takes the latest
`session_info.name` and first meaningful user prompt. DSH takes the latest valid
`session/title` event and first direct user message. OpenCode reads its optional
session title column, filters strict generated `New session` and `Child session`
placeholders, and lazily queries the first user text or subtask when needed.
ZCode uses the same title behavior.
WorkBuddy prefers its catalog title, then the latest valid `ai-title` record,
and derives previews from the first user text when body hydration is requested.

Codex Desktop can copy a root thread's state-db title, preview, and first user
message into each subagent row. The Codex adapter intentionally ignores those
private-state presentation fields for sessions with `parent_thread_id`; the
viewer then labels the child from its nickname, role, or agent path. The
background body pass can later backfill the child's own bounded presentation
metadata into the durable index.

Relationship metadata still includes optional `parent_session_id`,
`agent_path`, `agent_nickname`, and `agent_role`. Codex takes owning identity
only from the first valid `session_meta`, because subagent rollouts can contain
copied parent headers. Pi resolves `parentSession` paths to parent IDs, and
OpenCode and ZCode use their session `parent_id`.

For Codex, only `parent_thread_id` establishes a subagent relationship.
`forked_from_id` records that a user fork was created from another thread, but
the fork remains a separate root session.

`tokn-session show` defaults to `--scope self`. `--scope tree` discovers
descendants, prints a compact hierarchy, and then renders every session in a
separate section. Tree output is currently pretty-only; self-scoped JSONL keeps
the existing event-only format. Tree discovery uses header-only relationship
scans, including the provider's global roots when the selected session is an
explicit file path. Historical Codex thread-spawn rollouts omit inherited parent
bootstrap history and begin at the explicit trigger-turn boundary. Other
parented Codex sessions, such as guardian work, retain their body from the start.
If an older thread-spawn rollout has no trustworthy boundary, pretty output
warns that its body is unavailable and JSONL output fails instead of attributing
parent work to the child. Tree sections remain separate rather than merging
timestamps into a single timeline.

## Event IR Status

The shared IR is `AgentEvent`.

Persisted Codex wire types live in `tokn_codex_protocol::rollout`.
The rollout module is designed for decoding:
stable session, response, agent-communication, turn-context, and world-state
fields are typed; volatile subtrees remain JSON values; and unknown tags retain
their original payloads. It does not mirror Codex's internal Rust API.

`tokn-session-codex` uses those local wire types directly. The published
`codex-protocol` dependency is no longer part of the workspace.

Persisted Pi session wire types live in `tokn_pi_protocol::rollout`.
Top-level entries, nested message roles, and content blocks all fall back to
lossless unknown values when Pi adds or changes a shape. `tokn-session-pi`
owns their normalization into `AgentEvent`.

OpenCode wire types live in `tokn-opencode-protocol`. Its `rollout::v1` module models
the JSON payloads stored in the SQLite `message.data` and `part.data` columns;
`rollout::v2` models current content chunks and `run` models JSONL from
`opencode run --format json`. These decode through
native-JSON-first wrappers: unknown tags and malformed known variants remain
inspectable instead of preventing the rest of a session from loading. The
OpenCode source crate still owns SQLite queries, relational row identity, and
normalization into `AgentEvent`.

ZCode 3.7.3 persists the same tolerant V1 message/part payload family with
additional envelope fields, so `tokn-session-zcode` deliberately shares that
wire decoder while assigning the distinct `zcode` provider identity. The
historical reader is based on the local schema and retained native records.
The pinned ZCode source under `vendor/zcode/apps/zcode-cli` includes the
app-server protocol and session store.

Persisted WorkBuddy JSONL wire types live in `tokn_workbuddy_protocol::rollout`.
Messages, reasoning, function calls/results, file-history snapshots, and AI
titles have tolerant typed views while every record retains its exact native
JSON. Future tags, malformed known shapes, nested unknown content, and duplicate
record IDs remain losslessly inspectable. `tokn-session-workbuddy` merges the
SQLite catalog with JSONL discovery and normalizes messages, model changes,
reasoning, tools, usage, metadata, provider errors, and unknown records.

Current event families include:

- `session_started`
- `provider_changed`
- `session_settings_applied`
- `message`
- `question_request`
- `question_reply`
- `reasoning`
- `goal_updated`
- `agent_activity`
- `tool_call`
- `lifecycle`
- `usage`
- `metadata`
- `error`
- `unknown`

All providers use the accounting contract in `docs/event-ir.md`. Usage
distinguishes model calls, operation totals, and replaceable session snapshots.
OpenCode emits one model-call usage event per historical assistant turn: the
last valid `step-finish` tokens win, with assistant-message tokens as fallback.
DSH and Codex expose turn lifecycle (DSH also exposes steps). Compact human output labels the usage scope;
expanded browser rows and JSONL preserve native details except explicitly
hidden Pi content, which is available only in JSONL. Terminal Pet ignores
accounting/metadata/hidden content for activity and lease handling.

Messages carry an orthogonal `delivery` field: `commentary`, `final`, or
`unspecified`. Codex preserves the provider's response phase. Pi and OpenCode
assistant text is final because those persisted message records do not expose a
separate commentary channel; ZCode has the same persisted distinction. Current
Codex `final_answer` and legacy `final` phases both normalize to `final`; user
and other messages use `unspecified`.

Tool calls carry explicit operation roles and semantic display metadata:

- `record_kind`: `invocation`, `progress`, `result`, or provider-state `snapshot`
- `tool_name`, plus optional `provider_tool_name` and `transport` when a provider wrapper differs from the semantic operation
- `tool_kind`: `code_execution`, `terminal`, `shell`, `file_read`, `file_write`, `file_edit`, `search`, `web`, `task`, or `unknown`
- `summary`: compact facts for known tool families, such as shell command/exit code or file edit path and rough line counts
- `native`: the original provider record when an adapter has projected cleaner semantic fields

Raw `input` and `output` remain in the IR for debugging and provider-native
detail. Historical pretty rendering and the desktop viewer use the shared
operation projection; JSONL and live event consumers retain the atomic source
records so results can update naturally as they arrive.

Reasoning is intentionally flat:

- `text`
- `summary`
- `redacted`
- `encrypted_content`
- `signature`

`redacted: true` is a visible marker that the provider withheld readable text;
it is distinct from a hidden event. Pretty rendering shows visible reasoning
text and summaries, but does not display encrypted reasoning payloads. JSONL
preserves encrypted reasoning in the IR.

Codex `event_msg.thread_settings_applied` maps to
`session_settings_applied`. The normalized event exposes a compact settings
snapshot and retains the provider-native snapshot for JSON consumers. Human
rendering intentionally omits permission internals and embedded developer
instructions. The relay updates `SessionContext.cwd` when these settings change
without replacing the session's original project metadata.

Codex `event_msg.sub_agent_activity` maps to `agent_activity`. Its
`agent_thread_id` and `agent_path` identify the target of the activity, so the
IR names them `target_session_id` and `target_agent_path`. Actor identity is
optional and is not inferred from the containing rollout because child files
can include copied parent history. Human output therefore says `interaction
with /root` unless an actor is independently known. The first Codex
`session_meta` owns the rollout; later copied session headers do not replace
the normalizer or relay session identity.

Reusable display formatting lives in `crates/render`. It depends on `core`, not on terminal libraries. The CLI uses it for linear output and the interactive browser uses its `EventDisplay` rows for collapsed summaries and expanded detail.

Pretty rendering also prefers compact semantic tool lines, such as:

```text
shell cargo test #call_abc
edit crates/core/src/agent_event.rs +4 -1 #call_abc
read crates/cli/src/render.rs #call_abc
```

Unknown tools still render their raw input/output so new provider shapes remain discoverable.
Unknown events preserve raw provider-native payloads when available and pretty rendering shows that native payload.

`resume` opens a terminal session picker or opens a transcript directly when
given a session ID or path. Each normalized event has an expandable row.
The standalone `steer` and `edit` commands share the terminal's Rust controls.
An existing daemon binding keeps the native agent and any replacement turn in
the daemon. With an explicit native route or an unbound standalone session,
Steer connects to the configured Codex App Server endpoint,
verifies the saved thread and fences the write to its active turn. Edit owns a
ZCode app-server for the verified session and uses the native latest-message
command with workspace preservation and native history fences. The CLI holds
the session lease through the correlated replacement turn and runtime shutdown.
The ZCode reader follows the active conversation in previews and cached reads.
Unsupported operations return an error.

Current browser keys:

- `j`/Down and `k`/Up move the selected event row.
- `h` collapses the selected row; `l` expands it.
- Enter/Space toggles expansion.
- In the session list, Enter opens the selected session.
- `z` expands only the selected row.
- `C` collapses all rows.
- `g`/Home and `G`/End jump to the first/last event.
- Ctrl-D/Ctrl-U move by a coarse page.
- `r` refreshes the saved transcript.
- `s` opens the steering composer. `e` opens the latest user message for editing.
  Ctrl-S submits the draft and Esc cancels it.
- In the event browser opened from the session list, `q`/Esc returns to the session list.
- In direct event browsing and the session list, `q`/Esc quits.

## Current Decisions And Edges

- OpenCode shell tools with nonzero `metadata.exit` are marked as errors even when OpenCode records the tool state as completed.
- Tool kind classification and summary extraction live in `crates/core`; provider normalizers should use the shared helpers where possible.
- OpenCode reads V1 `message`/`part`, older inline V2, and current
  `session_v2`/`session_message` with ordered `session_part` rows. Ownership is
  exact: shared-table ambiguity rejects, while a current metadata row proves
  V2 ownership before the first message. Blob media loads lazily through verified
  session/message/sequence references; snapshots never hydrate blob bodies.
- OpenCode V1 message roles, part types, nested tool states, and run-envelope
  types are decoded by `tokn-opencode-protocol`. Unknown and malformed shapes
  preserve their complete native JSON. The adapter retains SQLite row IDs and
  uses a part row ID as the fallback tool-call ID for historical records that
  lack `callID`. Assistant token rows normalize as one `model_call` per turn:
  the last valid `step-finish` row wins, with assistant-message usage as a
  fallback; malformed accounting stays visible as unknown data.
- Pi native JSONL parsing uses `tokn-pi-protocol`. Unknown message roles such
  as historical `bashExecution` records remain visible without preventing the
  rest of the session from loading.
- Pi branch-summary, opaque extension state, label, session-info,
  leaf, and active-tool records are validated metadata. Extension context
  messages have system role and explicit provenance/visibility; hidden content
  is redacted from human views and does not displace replayed visible messages.
  Assistant usage is per-call; tool-result and summary usage are operation
  totals. Cached input is included once; native costs remain inspectable.
- Codex native JSONL parsing uses `tokn-codex-protocol`. New rollout and
  response tags retain their native identity and payload for unknown-event
  discovery instead of being erased by an upstream catch-all enum.
- DeepSeek Harness is pinned as the `vendor/dsh` source-of-truth submodule.
  `tokn-dsh-protocol` decodes its logical session records, including the core
  event envelope and packed chunk rows. It preserves plugin-defined events and
  malformed known records losslessly. `tokn-session-dsh` expands packed rows,
  prefers assembled messages over redundant chunks, keeps unfinished deltas,
  and correlates tool calls/results. Its output is a chronological log view,
  not a reconstruction of the compacted model surface. Turn/step boundaries
  and outcomes are typed lifecycle events. Per-call usage prefers assembled
  usage, falling back to the last stream snapshot, and includes cached input
  in the normalized total. Recognized plugin/control records are validated
  metadata; plugin attribution and surface operations accompany messages and
  reasoning as provenance. Unsupported/malformed records and content remain
  native unknown events. Only explicit
  subagents form tree relationships; legacy `seedLength` or validated tagged
  seed boundaries exclude inherited parent history. Resume markers never hide
  their own earlier turns. Physical generations 0–4 and native predecessor-linked
  Segment SQLite frames are supported without repairing provider storage.
- Codex `response_item.agent_message` and legacy
  `inter_agent_communication` records map to `agent_activity` with
  validated author/recipient paths and optional typed `communication` content.
  Readable text and encryption presence are separate; ciphertext stays native.
  Only an immediately adjacent metadata marker contributes `trigger_turn` to a
  response item, including the consumed first-owned-message child boundary.
  Metadata remains independently preserved. Malformed identities or unsupported
  content stay unknown.
- Codex `world_state`, `turn_context`, `inter_agent_communication_metadata`,
  and rollback records are metadata, not conversation replies.
  `token_count` emits replaceable usage snapshots with consecutive identical
  info suppressed; decreases and context estimates are not rewritten as deltas.
  Missing usage and changed rate limits are diagnostic metadata. Historical
  subagent filtering still excludes copied parent context/accounting.
- Codex `event_msg.thread_goal_updated` maps to the visible `goal_updated` IR event.
- Codex `event_msg.thread_settings_applied` is a full effective snapshot, not a
  diff. Repeated applications remain visible in the event stream.
- Timestamps are provider-native strings/numbers today; there is no unified timestamp type yet.
- CLI help prints usage to stdout and exits successfully; parser errors exit nonzero.

## Print Invocation Status

`create` and `append` have an initial configurable executor path. They do not assume provider binaries are installed. Pass `--executor <launcher>` or set `TOKN_SESSION_<SOURCE>_EXECUTOR`, such as `TOKN_SESSION_OPENCODE_EXECUTOR`.

The executor is only the launcher, equivalent to the provider binary. Provider-specific print-mode arguments are added by the source adapter. For OpenCode, `create` appends `run --format json <prompt>`, so gateway-style commands look like:

```sh
tokn-session create --source opencode --executor "tokn-gateway proxy opencode --npx --" "create a todo app"
```

`append` supports exactly one target:

```sh
tokn-session append --source opencode --executor "tokn-gateway proxy opencode --npx --" --session <session-id> "next turn"
tokn-session append --source opencode --executor "tokn-gateway proxy opencode --npx --" --continue "next turn"
```

Advanced custom executors may include an argv that is exactly `{prompt}`; in that case the executor is treated as the full command and no provider-specific args are appended.

`--cwd <dir>` runs the executor from a specific working directory.

Current limitation: provider output is inherited directly from the child process. The shared `LiveSessionEvent` envelope now exists in `crates/core`, and `crates/render` can pretty-render live events, but the CLI print path does not consume it yet.

OpenCode has the first live-output normalizer: `OpenCodeLiveNormalizer` parses `opencode run --format json` JSONL envelopes into `LiveSessionEvent`. It maps `text`, `reasoning`, `tool_use`, `error`, and valid `step_finish` token data into normalized `AgentEvent`s; `step_start` and malformed or missing `step_finish` accounting stay lossless unknown native events.

## Known Gaps

- No `attach` command yet.
- WorkBuddy supports historical reads and Relay watching. WorkBuddy and DSH
  have no CLI create/append. DSH Viewer input uses native Gateway, retaining
  explicit legacy ApiProxy attachment.
- Codex and Pi have normalization fixtures. OpenCode now has wire-format
  fixtures plus adapter/source regression tests; full SQLite-backed CLI golden
  tests are still missing.
- Relay's ZeroMQ `PUB/SUB` mode intentionally has no persistence or
  delivery acknowledgement; subscribers that are disconnected can miss events.
- The terminal pet cannot distinguish every runtime state authoritatively until
  provider task lifecycle and interaction events are represented in `AgentEvent`.
- Arbitrary Pi history adoption still requires a compatible live bridge or
  viewer-owned Pi runtime. Without Relay, selected timelines refresh from the
  durable index and historical source reads. Relay snapshot/follow supports
  all historical providers. Relay unread tracking is not persisted yet.
- Viewer session-file relocation is deliberately conservative. Repeated or
  overlapping moves can make the retired source ambiguous, in which case the
  later path is treated as a new row instead of transferring prior attention.
  An already selected task is still tied to its physical path; after a native
  revert creates another continuation, reselect its current catalog entry.

## Useful Smokes

GitHub Actions CI runs Rust formatting, workspace check/test, the CLI build,
the pnpm viewer check, and all three Bun app check suites on pushes to `main`
and pull requests. The Rust job installs Tauri's Linux WebKit/GTK build
dependencies because the viewer backend is a workspace member.

```sh
cargo run -p tokn-session-cli -- list --source codex --limit 1
cargo run -p tokn-session-cli -- list --source opencode --limit 1
cargo run -p tokn-session-cli -- list --source zcode --limit 1
cargo run -p tokn-session-cli -- list --source workbuddy --session-dir crates/workbuddy/fixtures --limit 1
cargo run -p tokn-session-cli -- show --source workbuddy --session-dir crates/workbuddy/fixtures wb-shell-command
cargo run -p tokn-session-cli -- show --source opencode <session-id> --format pretty
cargo run -p tokn-session-relay -- stdout
cargo run -p tokn-session-relay -- zeromq
cd apps/discord-pet && bun run check
cd apps/discord-pet && bun run start -- --help
cd apps/discord-pet && bun run login -- --help
cd apps/pet && bun run check
cd apps/pet && bun run start -- --help
cd apps/terminal-pet && bun run check
cd apps/terminal-pet && bun run snapshot
cd apps/viewer && pnpm install --frozen-lockfile
cd apps/viewer && pnpm run check
cd apps/viewer && pnpm tauri dev
```

## Next Likely Work

- Wire `create`/`append` stdout through provider live normalizers instead of inheriting child stdout directly.
- Decide whether live stream consumption should live in `client` as callbacks/iterators or in the CLI command path.
- Extend provider fixture coverage with OpenCode SQLite normalization.
- Add CLI golden tests for tiny fixture-backed `list` and `show` outputs.
- Extend native storage invalidation beyond Codex/Pi and add incremental source
  paging to the desktop viewer after the historical read-only surface stabilizes.
- Teach terminal pet to use the preserved Codex turn lifecycle
  instead of heuristics. Pi live boundaries require a bridge feature; do not
  infer them from historical assistant/tool records. OpenCode input-request
  events remain a follow-up.

### Sidebar ordering

The viewer remembers a Time/Projects toggle locally. Time groups roots into the
last hour, today, yesterday, past seven days, older, and unknown time. Recent
rows keep their relative order for the mounted viewer; new activity arrivals
prepend and older pagination results append. Calendar groups refresh every 30
seconds and on focus. Switching views preserves the open conversation and tree.
Projects sort newest-discovered first before root pagination. Git metadata is
read only in the recorded working directory. Explicit worktrees share a repository
using Git common-directory metadata; non-Git subfolders stay independent projects.
SQLite migration 12 records alias provenance and revisits migration 8's legacy
ancestor mappings. Recognized explicit worktrees retain their grouping after
removal; unverified paths retain their own identity. Registration IDs, names,
launch folders, and managed ownership remain intact. Migration 7 stores immutable project anchors;
existing projects seed from earliest known session time (index discovery as
fallback). Later older history and removal/reappearance do not move the anchor.
