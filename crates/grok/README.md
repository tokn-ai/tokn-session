# Grok Build history

Read-only discovery and normalization of `${GROK_HOME:-~/.grok}/sessions`.
`summary.json` supplies identity, title, working directory, timestamps and native
session kind. `updates.jsonl` supplies the conversation, including standard ACP
and `_x.ai/session/update` notifications. Both use the projections in
`tokn-grok-protocol::rollout`. Derived `chat_history.jsonl` is never merged into
the conversation. Summary-only sessions are valid empty histories.

`GrokSessionSource::new(Some(root))` takes a **sessions directory**, rather than
GROK_HOME. `session_path(root, cwd, id)` reproduces native working-directory
encoding, including its BLAKE3 fallback for long paths. Exact live ownership can
be checked with `verify_session_path`: the canonical project and native path
must agree with the fresh summary. Fork/worktree sessions retain their parent
lineage; subagents and unknown session kinds cannot be independently controlled.
Historical reads remain available for every kind.

Snapshots are bounded to 128 MiB, summaries to 1 MiB, and discovery to 100,000
directory entries. Only newline-completed updates are loaded. Native rewinds
filter discarded branches from display while optional native record export
retains their original records. Adjacent content chunks become readable messages;
tool progress, reasoning, compaction and durable turn outcomes retain their
native context. New or unsupported shapes remain `Unknown`. Compaction checkpoint
sidecars are not hydrated: the durable update log remains the display source.
`storage_dependency_paths` returns the update log followed by its summary, so
callers can watch atomic summary replacement as well as transcript appends.

The implementation is based on official `xai-org/grok-build` source at
`2bdd1d6a6369de0e8c68132ea4539e9abd9e14a8`, particularly `session/persistence.rs`,
`session/storage/{mod,jsonl/mod}.rs`, `extensions/notification.rs`, and
`xai-grok-config/src/paths.rs`. The `fixtures/current` files are a **sanitized
shape-preserving fixture** from official Grok Build 1.0.96 running against an
isolated loopback synthetic model. IDs, paths, content and timestamps were
replaced with fixture values; this is not an unmodified production capture.
Other edge cases in tests are source-derived synthetic records.
