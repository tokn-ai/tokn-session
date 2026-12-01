# Pi RPC protocol

Compatibility exports for `tokn_pi_protocol::rpc`. New integrations can use
that module directly.

Native Pi headless JSONL requests, responses, notifications, session state, and
extension dialogs are modeled as wire types. Unknown or malformed inbound
records retain their native JSON.

The source schema is the pinned `vendor/pi` RPC implementation. Native wire
field spelling is preserved; compact application metadata belongs in an adapter.
`parse_model`, `parse_model_catalog`, and `State::parsed_model` validate native
model identities and image support before adapter mapping. `ExtensionDialog::response`
checks answer types, sizes, and selections against the native request.
`parse_input_disposition` validates newer native admission results while
distinguishing legacy replies that only confirm acceptance.
