# tokn-session-client

Standalone provider executors for the CLI. Use `create_session` with a
`CreateSessionRequest` or `append_session` with an `AppendSessionRequest`.
Qoder and Grok use their ACP adapters. A Qoder storage override selects the
`projects` directory under its configuration root.

For discovery use [`SessionCatalog`](../session-source/src/catalog.rs).
For interactive reading and full reports use
[`LocalSession`](../session-service/src/local.rs). For sessions coordinated
by the Tokn daemon, use the [SDK](../sdk/README.md).
