# tokn-dsh-protocol

`tokn-dsh-protocol` provides Rust wire types for DeepSeek Harness (DSH)
session logs in `rollout` and live requests and events in `rpc`.

`rollout` models decoded logical records. Reading Zstandard-compressed JSONL,
discovering session files, and loading the SQLite backend belong in the DSH
session provider rather than this protocol crate.

```toml
[dependencies]
tokn-dsh-protocol = "0.1.1"
serde_json = "1"
```

## Usage

Deserialize one logical JSONL record at a time. `item()` exposes a typed view,
while `native()` retains the complete decoded JSON value.

```rust
use tokn_dsh_protocol::rollout::{DshSessionItem, DshSessionLine};

let line: DshSessionLine = serde_json::from_str(
  r#"{"type":"turn/start","seq":0,"time":1,"data":{"turn":1}}"#,
)?;

assert!(matches!(line.item(), DshSessionItem::Event(_)));

# Ok::<(), serde_json::Error>(())
```

## Design

- Preserve every complete native JSON record independently of its typed view.
- Type the core session events used by consumers.
- Preserve plugin-defined and future event tags as unknown records.
- Retain malformed known records with a parse diagnostic instead of rejecting
  the whole stream.
- Model packed `text-chunks`, `reasoning-chunks`, and `tool-call-chunks` rows.
- Preserve unknown message sources, content blocks, stream chunks, and reason
  variants.

The current pinned DSH format is version `4`; older version 0–3 records retain
their native shapes. Header types cover both the older `seedLength` and newer
`isSeeded` forms. Current tool-role results, system/developer messages, compact
assistant attempts and canonical surface coordinates are modeled without
rewriting the stored representation. The event vocabulary is merge-extensible
through plugins. Consumers performing authoritative reconstruction must apply DSH's
`ignorable` policy; this crate only decodes and preserves the wire data.

"Lossless" refers to JSON structure. It does not preserve source whitespace,
duplicate object keys, or original number spelling. Serialize `DshSessionLine`
or use `native()` for a complete record round trip.

## Live RPC

The `rpc` wire types were inspected at upstream
`2e39e70496aa02986ca6a820c5d497e816b69d7e` (0.2.2-rc.5).

- `gateway` models multiplexed Remote streams, scoped forwarded events,
  generation readiness, and passive Session state.
- `api` retains shared unary envelopes and legacy ApiProxy interaction/model
  shapes, originally verified at `99f6f02fecdb7dff40c3fbc9470f5907c29f74ca`.
- `sdk` models newline-delimited JSON-RPC, current input capabilities,
  prompt/query, resume/wait, working-directory methods, and request and
  notification names. Gateway additionally supports a model catalog, a passive
  state directory, explicit steer and queue admission, and turn cancellation.
- `sse` retains the bounded incremental legacy codec, including comments,
  multiline data, CRLF, and split UTF-8 sequences.

Unknown payload fields remain inspectable. The adapter owns process launch and
capability decisions. Recorded fixtures retain their original capture provenance.

## Rollout reader responsibilities

- Zstandard decompression and JSONL framing
- SQLite persistence access
- session discovery
- normalization into `tokn_session_core::AgentEvent`

## License

Licensed under the [MIT License](LICENSE).
