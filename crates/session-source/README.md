# Tokn session source

This crate reads provider data. `catalog::SessionCatalog` discovers headers
and resolves selectors or related sessions. A `SourceEntry` identifies one
provider, path and native session ID. Its `SourceReader` owns the physical
checkpoint and produces normalized records. It has no engine, runtime,
adapter or Viewer dependency.

| Source | Physical read |
| --- | --- |
| Existing Codex app-server stream | Reconcile native notifications and turn pages through a read-only `codex::Thread`. |
| Codex storage | Seek recent turns, follow linked rollout segments and resume at committed row boundaries. |
| Pi | Tail complete JSONL lines and reset the decoder on replacement. |
| Qoder, Grok, WorkBuddy and DSH | Checkpoint the transcript and decoder. Replay a mutable turn or rescan replaced storage. |
| OpenCode and ZCode | Read a consistent SQLite snapshot, compare fingerprints and return changed rows or positions in the previous image. |

## Adding a live source

Implement [`NativeHistory` and `NativeCursor`](src/native.rs) over an existing
adapter read handle. Supply the verified locator and one watch channel per
stream. Each cursor has its own replay position. Its first poll begins a
baseline. Later polls can append, replace, or report no change. A failed
poll discards the decoder. Implement earlier-page reads only when the
provider supports them. Handles cannot start a process or issue input.

`reader` passes physical edits to a staging sink. `projection` supports
forward-only body scans. Directory and per-session watchers provide wakeups,
and polling recovers missed notifications. `feed` and `tailer` support
standalone feeds.

The [service](../session-service/README.md) selects a source, commits its
journal and manages generations, history windows and inspection. The
[engine](../session-engine/README.md) derives items and activity.
