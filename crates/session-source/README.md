# Tokn session source

This crate owns the provider I/O for reading conversations. The index finds
a session by its header. A `SourceEntry` identifies the provider, canonical
path and session ID. A `SessionReader` follows that specific selection.

| Provider | How the reader checks for changes |
| --- | --- |
| Managed Codex | Replays ordered app-server notifications and seeks older turns by native cursor. A change of owner starts a new generation. |
| Other Codex sessions | Seeks recent turns, follows linked rollout segments, validates earlier positions and resumes at committed row boundaries. Compressed segments can require decompression. |
| Pi | Tails complete JSONL lines and resets the decoder on replacement. |
| Qoder, Grok, WorkBuddy and DSH | Checkpoints the transcript and decoder. A mutable turn can replay from its start. A replacement or unsupported storage shape triggers a new scan. |
| OpenCode and ZCode | Reads a consistent SQLite snapshot, compares row fingerprints and reuses normalization checkpoints. Unchanged bodies stay in the journal. |

Directory watchers inform discovery. Per-session watchers wake subscribed
readers. Polling recovers missed notifications. A watcher never determines
what was committed.

## Ownership

- `reader` stages normalized records and publishes a revision only after the
  journal accepts the transaction. A reset gives the source a new generation.
- `journal` stores record payloads in private temporary files. Snapshots share
  committed prefixes. The files disappear with the last reference.
- `reader::viewport` selects adjacent pages and any earlier dependencies
  needed for a complete item. Codex bookmarks hold a rollout boundary or
  a native page cursor and a digest of the sealed turns.
  A history read does not move the shared live edge.
- `window` keeps a committed engine state and the exact source handles needed
  for inspection. Dropping an old window releases its records.
- `activity` folds sidebar state without acquiring a conversation subscription.
  `feed` and `tailer` support the standalone provider feeds.

Use `tokn-session-service` for selection, subscriptions, navigation and
exports. `ReadMode::Window` is for interactive reads. `ReadMode::Report`
explicitly scans a full source. Large records, provider snapshots, turn
dependencies and temporary files have separate budgets.
