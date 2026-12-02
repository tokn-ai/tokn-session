# tokn-opencode-protocol

`tokn-opencode-protocol` provides tolerant wire types for the OpenCode formats
consumed by `tokn-session`:

- `rollout::v1` models message and part JSON payloads persisted in SQLite.
- `rollout::v2` models assembled `session_message` projections, including nested assistant content.
- `rpc` models native HTTP requests and SSE events.
- `run` models JSONL envelopes written by `opencode run --format json`.

The crate deliberately does not contain SQLite queries, row identity, session
assembly, or normalization into `AgentEvent`. Those remain responsibilities of
`tokn-session-opencode`.

## Install

```toml
[dependencies]
tokn-opencode-protocol = "0.1.1"
serde_json = "1"
```

## Design

- Decode a native JSON value before selecting a typed view.
- Preserve unknown message roles, part types, tool-state statuses, and run
  event types.
- Fall back to an inspectable `UnknownItem` when a known tag has a malformed
  shape.
- Preserve added fields on known records.
- Serialize top-level wrappers back to the unchanged `serde_json::Value`.

OpenCode stores message and part identifiers in relational columns and omits
them from the corresponding JSON `data` columns. The V1 part types therefore
accept optional `id`, `sessionID`, and `messageID` fields, allowing the same
types to decode both persisted payloads and hydrated parts embedded in run
events.

The preservation guarantee is structural JSON losslessness. Parsing into
`serde_json::Value` does not preserve source whitespace, duplicate object keys,
or the original textual spelling of numbers.

## Example

```rust
use tokn_opencode_protocol::rollout::v1::{PartData, PartItem};

let part: PartData = serde_json::from_str(
  r#"{"type":"future-part","answer":42}"#,
)?;

match part.item() {
  PartItem::Unknown(item) => {
    assert_eq!(item.native_type.as_deref(), Some("future-part"));
    assert_eq!(item.native["answer"], 42);
  }
  _ => unreachable!(),
}

# Ok::<(), serde_json::Error>(())
```

To parse JSONL emitted by `opencode run --format json`, use the `run` module:

```rust
use tokn_opencode_protocol::run::{RunEvent, RunLine};

let line: RunLine = serde_json::from_str(
  r#"{
    "type": "text",
    "sessionID": "ses_example",
    "timestamp": 1710000000000,
    "part": {"type": "text", "text": "done"}
  }"#,
)?;

let RunEvent::Text(part) = line.event() else {
  unreachable!();
};
assert_eq!(part.text, "done");

# Ok::<(), serde_json::Error>(())
```

## Live RPC

`rpc` contains Rust wire types for OpenCode's HTTP API and SSE events.
It covers the 2.3.0 inbox and form contracts at
`5756d59a68a3d16ce412280c3ab055031898cce2` and earlier V2 at
`017a5977d2107092007623e507fc5c6eb337d3b2` (1.18.8). The `rpc::current` module
models flattened prompt input, inbox admissions, and forms.

The wire types preserve added event fields and unknown native events. A prompt
admission records a caller-selected message ID and can distinguish native
`steer` and `queue` delivery. Turn completion arrives through later events.
The bounded SSE decoder supports fragmented UTF-8, CRLF, multiline data,
comments, and final unterminated events. The adapter owns transport and normalization.

## Compatibility

OpenCode can evolve persisted data, live RPC, and `opencode run` output
independently. Unknown tags and added fields remain inspectable through typed
unknown values and the original decoded JSON. "Lossless" refers to JSON structure; it does not
preserve source whitespace, duplicate object keys, or original number spelling.
To retain a complete envelope, serialize `MessageData`, `PartData`, or
`RunLine`, or use `native()`; serializing a nested typed item alone is not an
envelope round trip.

## License

Licensed under the [MIT License](LICENSE).

## Repository

<https://github.com/tokn-ai/tokn-session>
