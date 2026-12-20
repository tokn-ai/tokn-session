# Tokn Sessions Viewer

The viewer shares a React UI across desktop, Apell, and browser clients for
browsing Pi, Codex, OpenCode, ZCode, Qoder, Grok Build, WorkBuddy, and DeepSeek Harness (DSH) sessions in one place. It
shows root sessions in a searchable, provider-filterable sidebar, expands their
known subagents on demand, and renders each selected normalized event stream as
a conversation with inspectable technical events.
Its composer sends messages to supported live sessions through their owning app.

Android and iOS run the Tokn Session applet inside Apell. Its Rust guest owns
encrypted Hub connections through Apell host services; it shares this viewer’s
components, session caches and interaction UI with desktop. Standalone native
mobile targets are removed. See [the Apell applet](../../docs/viewer-apell.md) for
packaging, host prerequisites and verification.

## Reading a session

The [Rust engine](../../crates/session-engine/README.md) assembles messages,
tools, turns and activity on the host. The Viewer opens recent turns
and pages automatically in either direction. Adjacent pages overlap to
keep the current row in place while each tab follows live status. Use a
matching Viewer protocol 6 host.

[sessionReplica.ts](src/lib/sessionReplica.ts) applies a complete update to
persistent item and order maps. It verifies the generation, predecessor,
references and order edits before publishing a view. A gap requires a new
snapshot. [sessionDisplayCache.ts](src/lib/sessionDisplayCache.ts) retains
unchanged cards and clears details when their source changes. See the
[delivery contract](../../docs/viewer-session-updates.md).

## Relay lifetime and data modes

By default the viewer uses **Automatic Relay**. Indexed Automatic and Local
modes share authoritative source readers in `viewer-core` and native file watches;
there is no second child parsing the same session append. Polling recovers missed
notifications. Development and packaged builds need no separate Relay install.

The Relay panel offers Automatic, External, and Local modes. Automatic supports
optional native Inspector records (off by default). External connects to an
independently configured `tokn-viewer-api snapshot` endpoint; its processes are
never terminated by the viewer. All six providers use the same provider-root
environment overrides as local reads.

Conversations receive updates at final, steps, details, or all level.
The opened session receives all retained source events and display details;
recent inactive sessions receive final updates.
The frontend retains eight recent session displays, renders cached content on
reopening, and catches up through revisioned snapshots/changes. Tool and Inspector details
come from the active all-level replica. See
[session update delivery](../../docs/viewer-session-updates.md).

Settings persist in app-config `relay.json`; legacy enabled connections keep
their external endpoint, and explicit disabled settings remain Local. Missing
settings default to Automatic. External snapshots retain last-good content while
reconnecting. Unindexed embeddings still support the managed-stdio Relay child.

## Tools on this computer

In the desktop app, open **This machine** from the machine picker, then go to
**Settings → Tools**. Tools appear under **Tokn**, **Agents**, and **Common
tools**. Each row shows the default copy’s version and source. Expand a tool
to see all discovered copies and their full paths. A project or runtime profile
can override the default for new automatic launches. Registered remote MCP
servers appear under **Common tools**.

Choose **Install with Tokn** to add a private copy of a supported tool, including
alongside an existing external copy. **Managed** marks copies installed by
Tokn. **Update** and **Remove** apply to the specific managed copy. Choose
**Refresh tools** after making changes outside the viewer.

## Development

Install the platform prerequisites from the
[Tauri 2 documentation](https://v2.tauri.app/start/prerequisites/), then run:

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.126 --locked
cd apps/viewer
pnpm install --frozen-lockfile
pnpm run check
pnpm tauri dev
```

The WASM bindings CLI version must match `wasm-bindgen` in `Cargo.lock`.
The development commands generate the Hub WASM bindings before starting Vite.

Run `pnpm run bench:session` here to compare a full refresh and a single
changed reply on a retained timeline. See [Viewer measurements](../../docs/viewer-performance.md#viewer-update-cost)
for the fixture, checks and timing boundaries.

`pnpm run dev:web` builds and starts the API, starts Vite with HMR, and prints
a `#token=…` login link. Open it to connect automatically; the browser removes
the token from the address bar before rendering. Ctrl-C stops both processes.
Set `TOKN_VIEWER_DEV_PORT` if port 1437 is occupied. The launcher uses a free
loopback API port and requires no frontend build.

Use [the Firefox session profiler](../../docs/viewer-performance.md#profile-a-session-end-to-end)
to measure a release host and the production UI together. It can replay a
saved JSONL tail on an isolated copy and time history, work and Inspector reads.

To explore a mock Codex rollout, run `pnpm run demo:session` from `apps/viewer`
and open the printed link. Select **Fix whitespace tokenization**. Its three
turns reproduce a failing test, edit the lexer and verify the fix. The demo
uses a temporary home and index. Ctrl-C removes both. The JSONL fixture is in
[`fixtures/session-reader`](fixtures/session-reader).

For separately managed processes, `pnpm run dev` starts Vite. Start
`cargo run -p tokn-viewer-api -- --api-only` in another terminal, then open
`http://localhost:1437` and connect using the prefilled address. Vite proxies
API requests and SSE to port 5558, so no frontend build or CORS flag is needed.
For the integrated browser viewer, run `pnpm run build`
and start `tokn-viewer-api` from the repository root; it serves `dist/` and the
API at `http://127.0.0.1:5558`. See [remote setup and API
contract](../../docs/viewer-api.md). Build the desktop application with:

```sh
pnpm tauri build
```

macOS builds also compile the small Swift bridge for Apple Translation. Use
Xcode 16 or newer with the macOS 15 SDK; other platforms do not compile Swift.

The session reader's browser tests use the built viewer, the local Rust API
and a temporary Codex history. Run them from `apps/viewer` with:

```sh
pnpm run build
cargo build --locked -p tokn-viewer-api
pnpm exec playwright install firefox
pnpm run test:browser
```

The Firefox tests capture the first turn, latest reply, prompt index, failed
command, file edit and inspector on desktop and phone. A separate Qoder fixture
shows a simulated running response alongside saved history. CI saves the PNGs in the
`session-reader-previews` artifact.

## Response translation

The translation icon beside **Inspect message** translates an assistant reply to
Simplified Chinese. The same button switches between the original and the
translation. **Cancel** stops a pending request.

Translation runs on the device. The desktop app uses Apple Translation on
macOS 15 or newer. Supported browsers use their built-in translator. Either
engine may need to download language models on first use.

Internal engine errors offer **Open Translation Settings** to check language
downloads on the viewing Mac. If downloaded languages still fail, remove and
download them again in **System Settings → General → Language & Region →
Translation Languages**, then retry translation.

The viewer loads the full response before translating. It translates prose
inside Markdown while preserving code, URLs, lists, tables, and other markup;
formatting boundaries can limit sentence context. The original session and
Inspector data stay unchanged. Results are kept only in the mounted response
card and discarded when its source changes or the card closes. Responses beyond
the existing detail size limit report an error instead of translating a preview.

## Sending messages

Select a session and use **Message this session** below the conversation.
**Send** or **⌘ / Ctrl + Enter** submits; Enter inserts a newline. Drafts stay
with their session while switching conversations, and Markdown whitespace is
preserved. Drafts are held in memory and cleared when changing machines or
closing the viewer.

The host checks the available control route for each session. Supported agents
offer **Send**, **Guide**, **Queue**, or **Stop** according to their runtime
capabilities. The model menu and image attachments use the same session scope.
Open **Read-only session** to see the host's reason, **Retry availability**
and available connection and model controls. A failed availability check
displays its error immediately.

The footer reports acceptance or failure, including the backend's failure
reason. After acceptance, the viewer refreshes history immediately and briefly
checks for delayed writes, preserving loaded history and your reading position.
The conversation displays the message when the provider records it. If delivery
cannot be confirmed, the draft stays locked until **Edit message** is chosen
after checking the conversation. Messages
are never retried automatically. Input is limited to 16,384 characters; Pi also
has a 32 KiB encoded-request limit. On local desktop, **Start session** opens a draft with project, agent, runtime,
model and first message in one form. The first send starts the provider session.

Codex tasks that continue in a new rollout file retain their earlier messages
in the viewer. The reader follows the saved history references and respects
revert boundaries, so removed turns stay removed. If a referenced history file
is unavailable, a read error preserves the last loaded conversation.

## Using the viewer

The viewer opens to **Session inbox** on the current machine. Select a
conversation to read it, or choose an activity queue to find work across projects.

- **All sessions** shows root conversations. Expand a session in the sidebar to browse its subagents.
- **Needs input** shows sessions with outstanding indexed blocking questions. Opening one selects its pending question.
- **Running** shows sessions with a provider-reported active turn and no blocking question.
- **Unread** shows sessions with unread replies.

Activity queues include matching subagents and filter the index before
pagination. Both panes share search, provider selection and time/project
ordering. Use **Workspace** to return to the inbox. **Find session** or
**Cmd/Ctrl+K** focuses sidebar search and opens the drawer on phones. The
arrow keys move between results, and Enter opens the focused session.
Search matches titles, previews, IDs, projects, folders and agent identities.

User prompts sit on the right and agent replies read down the main column.
Message actions sit beside a prompt or below a reply. Focus a message action to
see the recorded speaker and time. Long prompts start folded.
**Read full prompt** and **Read full reply** expand messages in the transcript.
If a message exceeds the host's detail limit, you can read, fold and reopen
the available preview without another request.
Fenced code blocks show their language when provided and offer a separate copy action
when the clipboard is available. Copy appears once a streamed or clipped code block
is complete. **Inspect** opens the underlying event.

A Codex goal appears as a blue prompt with **Sent as goal**. Expand **Worked
for** to inspect individual operations, command failures and context compaction.
The final reply shows **Goal achieved** when the rollout
records completion. Its duration comes from the goal receipt and may differ
from the time spent on work in the current turn.

Use **Jump to prompt** to search loaded prompts or load earlier history. The
arrows on either side step through prompts. **Alt+↑** and **Alt+↓** also step
when the history or a prompt has keyboard focus. **Back to reading position**
returns to the line where you started. **Jump to latest** resumes following.

Historical agent-activity records become delegation cards when their native
target id resolves to a canonical direct child of the selected session within
the same provider. **Open** selects that child and makes it available in the
sidebar; unavailable, ambiguous, or non-child targets remain inspectable but
are never guessed. These cards describe recorded activity, not live state.
Incoming agent messages show sender and recipient, whether delivery starts a
turn, and expandable Markdown content. **Open sender** navigates to a verified
session in the same task tree; ambiguous identities remain unlinked. Encrypted
bodies show an unavailable notice, while any accompanying readable text remains
visible. The inspector's **Content** view also shows readable communication.
Earlier history is loaded on demand. Technical event headers expand in place,
while their **Inspect** action opens the full inspector. Messages and reasoning
have a readable **Content** view, while **Normalized** and **Native** expose the
debugging representations.
On desktop the inspector stays beside the conversation so you can compare
events in the same tab. On phones it opens as a dialog. **Escape** returns
focus to the inspection control. The JSON tabs offer a copy action when the
clipboard is available.

Select the conversation title to see the provider, model, session ID and last
update. **Show technical events** reveals token usage, lifecycle markers and
routine session records in the conversation and expanded work sections.
Technical events start hidden. Errors, messages, tools, agent communications
and unfamiliar events remain visible.
Counts and pagination still describe the complete history, and hidden counts
refer only to loaded rows.

User prompts and final assistant replies remain in the outer conversation.
Contiguous stretches of intermediate assistant progress and non-message work
are grouped into a compact work trajectory item, keeping the
surrounding conversation easy to scan. A non-final assistant message itself is
enough to make a stretch fold. Completed runs of bookkeeping alone stay flat and
are visible through **Show technical events**. Terminal bookkeeping after a final
reply stays chronological. For a Codex goal turn with a recorded identity and a
work disclosure, trailing usage and compaction belong to that disclosure.
The work row shows
**Working for …** with a ticking elapsed time when a provider turn-start is
observed, auto-expanding to show the newest work. Completion collapses it to
**Worked for …**; it can be reopened manually. Providers without reliable turn
signals show neutral **Work** until a final reply or turn boundary closes the
run. Durations use provider timestamps from the first contributing record through
the last, including tools that start and finish in separate records. A folded group
shows a recent command or target and the additional tool count. Running or
failed work takes priority in the preview.
Expanding a short work group reveals its individual operations directly.
Larger groups load in bounded pages. Select a command for its output or an
edit for its recorded changes.
Each row remains independently inspectable,
and a recorded delegation can still open its verified direct child session.

When a runtime supplies a live response, its text and tools appear beneath the
latest recorded turn. The **Working** indicator clears when the preview ends.
The same scroll position applies while the response streams.

Relay batches refresh existing timeline and expanded child items without
discarding loaded history. Scrolling follows new work only at the bottom;
reading older rows preserves the scroll anchor. Local indexing also refreshes
the selected session after successful body updates, including progress that
does not qualify for unread attention.

Known shell, file, search, web, and task tools use compact semantic headers.
File edits can show a recorded patch or the before and after text. Writes and code
execution can show the submitted content. Long outputs initially show their first
and last lines, with a control to reveal the captured lines between them.
Expanding a tool fetches its output lazily, including the matching result when a
provider records invocation and result separately under the same call id. The
inline preview is bounded, selectable plain text or JSON; it never renders as
Markdown or HTML. User and assistant messages, expanded reasoning, and readable
inspector content do render GitHub-flavored Markdown. Raw HTML is disabled,
remote images are never loaded, and links remain inert so provider content
cannot navigate the WebView.

Usage events have an inline token card. It labels whether a row is a model call,
operation total, or cumulative session snapshot; snapshots replace earlier
snapshots and must not be summed. Cache counts are already part of input, and
reasoning or total counters remain provider-reported. Reasoning cards use a
safe, single-line preview and load readable Markdown only after expansion.
Encrypted or provider-redacted reasoning stays opaque in the timeline.

Provider storage is resolved as follows:

- Codex: `$CODEX_HOME`, then the platform home directory's `.codex` folder.
- Pi: `$PI_CODING_AGENT_SESSION_DIR`, `$PI_CODING_AGENT_DIR/sessions`, then the
  platform home directory's `.pi/agent/sessions` folder.
- OpenCode: `$OPENCODE_DB`, including paths relative to
  `$XDG_DATA_HOME/opencode`; otherwise `$XDG_DATA_HOME/opencode/opencode.db` or
  the upstream home-directory fallback is used.
- ZCode uses `ZCODE_SESSION_DB_PATH` or `ZCODE_SESSION_DB`, then the user
  config's `storage.sessionDbPath`, then `~/.zcode/cli/db/db.sqlite`.
- Grok Build uses `$GROK_HOME/sessions` or `~/.grok/sessions`.
- WorkBuddy: `$WORKBUDDY_CONFIG_DIR/workbuddy.db`, then
  `$CODEBUDDY_CONFIG_DIR/workbuddy.db`, then the platform home directory's
  `.workbuddy-ai/workbuddy.db` catalog and its `projects` histories.
- DSH: `$DSH_HOME/sessions`, then the platform home directory's `.dsh/sessions`
  folder.

For providers using local history, the app commits a stable provider-header catalog to its shared index at
`~/.tokn/sessions/index.sqlite`, then uses only that durable index for sidebar,
search, and subagent-tree requests. Provider reads at startup belong to the
background cataloger, not those UI requests. It then backfills event-derived
attention and any body-derived title/preview metadata in bounded, newest-first
batches. Codex and Pi JSONL rollouts update from native filesystem
notifications; ordinary writes inspect only the changed source. OpenCode,
ZCode, WorkBuddy, and DSH retain a ten-second provider-local catalog cadence,
while an all-provider catalog runs only at startup, on recovery, on explicit
Retry, and as a five-minute safety sweep. While body work is pending, a
body-only pass runs every second without rediscovering a provider catalog. If
active source membership changes during a catalog pass, the previous catalog
remains visible and the app quietly retries; mutable titles, previews, and
modification times do not become false provider-read errors. A
row has no dot until its body has finished
backfilling, except that a relocated row retains an already-unread dot while
its new path is validated. Sessions first discovered after a provider catalog
exists can become unread only after that body confirmation finds a new unhidden
user message or final assistant reply. A dot on a collapsed parent can represent
unread activity in a known subagent. The open timeline refreshes after successful
body updates, including progress that does not qualify as unread activity.
The composer uses the owning runtime; the viewer never edits provider session
files directly.

## Architecture

React owns the presentation and calls a small set of typed Tauri commands. The
Rust backend invokes the workspace's `client`, `core`, and `render` crates
directly for local providers; Relay-backed providers use received snapshots.
It does not parse CLI output. Provider histories normalize to `AgentEvent`
before source-neutral, snake-case DTOs
cross the IPC boundary. Source errors remain isolated so one unavailable
provider does not hide sessions from the others.

Local session discovery starts with provider headers in the background and
deliberately does not compute message or event counts. A complete header
catalog is committed promptly to the shared SQLite sidebar index at
`~/.tokn/sessions/index.sqlite`; sidebar, search, and tree queries are strictly
index-only. Before a provider's complete-catalog sentinel exists, its rows are
reported as indexing rather than read directly from that provider. The separate
body pass backfills attention and missing title/preview metadata in bounded
newest-first batches; the one-second pending worker reads only those selected
bodies. The all-provider catalog is a recovery safety sweep, while unwatched
providers are discovered on their independent ten-second cadence. The
index retains opaque source checkpoints, session identity/paths, bounded
title/preview/cwd/timestamp/relationship metadata, and unread revisions, but
never event records, native payloads, reasoning, tool I/O, or full message
bodies. Header-only metadata changes update the index without a body replay.
Catalog and body replacements are staged with optimistic source-cursor checks:
a body result must still match the catalog snapshot before it can apply.
Checkpoints include an index-owned mutation generation as well as the
provider-owned cursor, so a same-cursor metadata update cannot be overwritten
by a second viewer. The inbox uses catalog metadata. Selecting a session opens its history. Codex can
also
read title metadata from its optional private `state_5.sqlite` in read-only
mode; rows are correlated by both thread id and rollout path, and incompatible
or unavailable private state fails softly. Known Codex subagents intentionally
ignore title and preview fields inherited from their parent in that private
state; their agent nickname, role, or path becomes the row label instead. The
selected session's normalized
event count arrives with its first event page. Root, direct-subagent, and event
responses are listed in bounded pages. Direct-subagent pages resolve edges only
within one provider, canonicalize duplicate provider IDs by newest provider
timestamp (then path), and keep missing-parent or cyclic records visible rather
than hiding them.

The index keeps source identity normalized in `sources`. Its read-only
`indexed_sessions` SQLite view joins `provider` and `source_key` onto every
session row for diagnostics without duplicating those fields in storage.
Conversational Markdown previews are capped before IPC,
tool-card fields are also capped, and full event detail is loaded only when
requested. Inline tool output keeps at most 64 KiB using a head-and-tail preview;
the full normalized and native inspector representations retain their separate
512 KiB limits. The backend keeps at most one normalized session snapshot and
reuses it across page and inspector requests while the source revision is
unchanged; OpenCode and ZCode revision checks include their SQLite WAL
sidecars.
The independent durable index checkpoint uses the database and WAL but excludes
the reader-writable SHM file. The current provider readers may still load an
entire selected session before producing an event page, so paging does not yet
bound parser memory for very large histories.
Trajectory items are a viewer presentation projection over that normalized
timeline: user prompts, final assistant replies, their terminal bookkeeping,
and hidden-event boundaries remain outside the item, while intermediate
assistant progress is folded into it. The item's inner rows are loaded only
after expansion. Their page is bounded separately from the outer conversation
page, so a long turn cannot make initial timeline loading unbounded.
Each normalized and provider-native inspector representation is capped at 512
KiB before IPC. Oversized values become structured JSON truncation placeholders;
an uncapped export path is future work.

Usage-card counters cross IPC as decimal strings so every Rust `u64` remains
exact in the JavaScript renderer. Reasoning-card summaries contain only safe
preview metadata; encrypted content and signatures stay out of that projection.
