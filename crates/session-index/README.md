# tokn-session-index

SQLite index of session metadata and reading state.

```toml
[dependencies]
tokn-session-index = "0.1.1"
```

`SessionIndex` stores source checkpoints, session metadata, project grouping,
presentation state, and baseline progress. `SourceKey` and `SessionKey` retain
provider identity so similarly named sessions remain distinct.

The viewer uses the index to schedule discovery, preserve reading state, and
avoid reloading whole histories for sidebar updates. Conversation data remains
in provider-owned files; this crate manages its own local index database.

## Reading and following

`related_sessions` resolves a changed session's ancestors, descendants and
former locations. `baseline_candidates` restricts a completion check to the
same provider and session ID, excluding other live sources. A source cursor
belongs to the provider. Each committed replacement or completion advances a
separate database generation, even when the provider cursor stays unchanged.

`session_progress` reads counts maintained transactionally for each provider.
Membership changes, baseline completion and tombstones update the same counts.

The `sessions_for_ids` query returns selected identities in one snapshot.
The Viewer uses it when finishing details cannot affect an ancestor's
running indicator. Active sessions still use `related_sessions`.

The `pending_session_batch` query reads a bounded page of unbaselined present
sessions and their source checkpoints together. Migration 15 orders the
partial index by descending update time with stable session and source ties.
The worker can take recent work without sorting the remaining queue.
The progress table contains no session content.

## Launch folders

Launch folders share one stable record whether registered manually or discovered
from provider sessions. `list_project_folders` includes origin and provider
membership; incomplete discovery retains the last confirmed eligibility, and
only a complete provider pass proves absence. Registering a discovered folder
manually pins its existing identity, name, and ordering.

Before resolving catalog cwd paths, capture `project_discovery_checkpoint`.
Pass that checkpoint and host-resolved `ProjectFolderObservation` values to
`reconcile_project_folders`; a source or reconciliation change rejects the stale
write so the caller can retry. Observations are positive evidence even during an
incomplete pass. Omit cached rows that were not confirmed by that pass.
`project_folder_for_cwd` retains previously resolved aliases when their filesystem
targets disappear, without retargeting saved folder identities or admissions.
Startup may use `add_project_folder_observations` for newly discovered cached
cwd values without changing omitted memberships. Unchanged reconciliation does
not write, and `project_folder_revision` advances only with registry metadata so
followers can skip expensive snapshots for ordinary session updates.

Migration SQL is immutable once any build can apply it, including a running
development app. Further schema changes belong in a new migration version.
Compatibility for an observed development schema requires its exact checksum
and verified schema, with the upgrade and ledger change in one transaction.
