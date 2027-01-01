# tokn-session-codex

Generated-image history accepts inline results and durable native `fileId`
references, including migration records with both fields. Explicit saved paths
remain recorded paths; an opaque file ID remains unavailable rather than being
converted to a guessed filesystem path. No image is fetched during normalization.

Read-only discovery and normalization of persisted Codex rollout JSONL and
Zstandard-compressed `.jsonl.zst` files into
`tokn_session_core::AgentEvent`.

`normalize::rpc::Transcript` accepts Codex app-server turn pages and ordered
notifications from an existing owner. It keeps native turn and item IDs
so a completed item and its turn summary produce one logical answer.

```toml
[dependencies]
tokn-session-codex = "0.1.1"
```

`CodexSessionSource` lists session headers, loads histories, and resolves child
relationships. `CodexHistoryReader` supports bounded paginated history and
incremental updates. The adapter preserves native unknown records and correlates
tool outputs, questions, usage, and compaction observations.

Assistant response metadata includes the requested model when an explicit
output turn ID matches its `turn_context`. Canonical items also match the owning
thread. A lazy window needs the same turn-specific evidence. Persistent thread
settings record defaults and can differ from the model and tier used for a reply.

History cutoffs address decoded JSONL bytes. `CodexHistoryLimits` separates
individual records (128 MiB by default), materialized snapshot or append batches
(128 MiB), temporary disk space (a shared 512 MiB pool), and work duration
(120 seconds per poll). Source file length is not a streaming limit.

`CodexHistoryProjectionReader` folds the full verified history one record at a
time without retaining its transcript or using temporary disk. Its callback
must update staging state and publish only after a successful poll. Backward
window discovery decodes compressed retained prefixes into anonymous temporary
files, reserving shared disk space before writes and releasing it when files
close. Plain rollouts retain incremental append reads, while changed compressed
files rebuild atomically. Header guards retain fingerprints rather than bodies.

Wire decoding is provided by `tokn-codex-protocol`; this crate owns filesystem
discovery, catalog enrichment, history boundaries, and normalized semantics.
For provider-independent access, use `tokn-session-client`.
