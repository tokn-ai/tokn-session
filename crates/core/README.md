# tokn-session-core

Provider-neutral types for agent session readers and viewers. `AgentEvent`
represents messages, reasoning, tools, usage, compaction, lifecycle, metadata,
and unknown provider records. `NormalizedRecord` preserves source identity
across zero or more observations. `SessionHeader` describes a discovery result
and `SessionRef` identifies the conversation represented by an engine state.

```toml
[dependencies]
tokn-session-core = "0.1.1"
```

The crate also assembles correlated tool and compaction observations into
operations. Provider-native details remain available for inspection; unknown
records are preserved so new provider shapes can be discovered. Filesystem
readers and provider dispatch live in the other `tokn-session` crates.

`ErrorEvent.native` optionally preserves the originating provider record for
inspection. Older serialized errors without this field still decode; Rust
struct literals must specify `native: None` when no provider payload is available.
