# Codex lifecycle accounting repair (migration 068)

This changes persisted accounting, not only the panel projection. Codex/OpenAI
slots have at most one active lifecycle. Imported identities, tenant ownership and
account-generation time boundaries determine the counter destination.

## Upgrade

1. Back up PostgreSQL (including `credential_lifecycles`, lifecycle events and
   `usage_logs`) before upgrading. Keep the backup until the repaired totals have
   been reviewed.
2. Drain **all** gateway instances sharing this database and flush their log,
   observability and lifecycle queues. Stop every old writer before applying 068.
   This is not an online mixed-version / rolling-upgrade migration.
3. Apply the normal embedded migrations with the new release. Review
   `credential_lifecycle_repair_audit` alongside the active lifecycle and the
   historical residual rows. Repair and schema changes run in the migrator's
   transaction; a failure must roll back the whole migration.
4. Start the upgraded gateways. Verify the active identity/owner, panel cumulative
   spend and a completed request before reopening traffic.

Do not run the SQL manually on a serving production database. The usage-log
statement trigger locks affected slots in sorted order, and the new structural
and sideband writers acquire the same advisory locks before touching rows. Old
writers do not follow that ordering.

## Repair rules

- Adjacent duplicate active rows for the **same exact credential and owner** are
  additive buckets: move counters into the newest row, preserve earliest load /
  first use and latest use, zero only the moved counters in the donor, and keep an
  explicit successor mapping for late writes. An intervening different account
  or owner prevents this consolidation.
- A synthetic `traffic_auto_open` / `backfill` row overlapping an imported row can
  establish a retained-log lower bound only for that slot, credential, owner and
  generation. Move the recovered counters out of the old bucket first, retaining
  any balance that cannot be assigned. A proven log lower bound beyond all donor
  balances can increase the total; logs are evidence, never added on top of the
  current counter blindly.
- Original rows are snapshotted before repair/transfer. Other active rows become
  historical rather than being deleted. Reading the panel does not rescan logs.
- Completed request IDs have durable deduplication keys. Sideband and usage-log
  commits claim the same key in the same transaction as counter updates; either
  write order and a retry after an uncertain commit still count once. A committed
  Codex usage log backstops a dropped/unflushed sideband event.
- `usage_logs.created_at` is completion time. Attribution uses completion minus
  duration, independently of the displayed first/last usage time. When scheduler
  queueing precedes an import, an exact matching identity imported during the
  request can receive it if no interval matched its reconstructed start. A request that
  cannot be placed into a matching identity/owner interval is retained in a
  historical `late_or_unattributed_usage` bucket; it never displaces the imported
  current credential. A→B→A periods remain separate.
- Restart hydrates the credential tracker. Failed structural/event flushes retain
  their buffers; stale active snapshots cannot resurrect superseded rows.

`usage_source=retained_logs` means that a persistent counter contains a recovery
from retained logs. Subsequent log retention cannot undo that recovery. Earlier
logs that were deleted, or a synthetic balance with no account evidence, cannot
be reconstructed precisely. Review residuals in the historical ledger rather
than guessing their owner.

## Retention and rollback

`codex_lifecycle_accounted_events` contains only event IDs. Do **not** truncate it
as part of log cleanup: these keys intentionally outlive logs and prevent replay
from charging twice. Monitor its disk usage; bounded tombstone retention would
need an explicit replay horizon, which this change does not impose.

The schema/counter migration is a one-way data change. An application rollback
alone cannot undo transfers. Restore the pre-upgrade database backup with all
writers stopped if a full rollback is necessary. Audit snapshots support review;
they are not a safe automatic rollback after new requests have been recorded.

The existing asynchronous pipeline can still lose requests if a process dies
before either sideband counters or usage logs commit (and request logging is off
for paths that skip both). This PR does not claim durable acceptance of all
requests before response delivery. Attempt-only telemetry also has no stable
request identity and is not the financial deduplication source.
