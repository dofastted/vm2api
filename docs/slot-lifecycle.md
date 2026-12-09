# Slot lifecycle and retirement

Status: phases 2 to 6 are implemented (inventory, retire pipeline, reconciler, judge and quarantine,
panel); what is left is in §8. The design and its reasoning, in Chinese: `slot-lifecycle-design.zh.md`.

## 1. Why

Deleting a slot used to run everything inline and swallow errors: a failed step left scheduler rows,
bindings, egress containers or CRAG permits behind; the credential was destroyed with no way back;
the freed exit IP went straight to another account; the watchdog (memory-only holds) could restart a
half-torn-down slot after a blue/green switch; and callers retried 409s into a half-deleted slot.

## 2. State

A slot carries an optional `lifecycle` object in `vms/<id>.json`, orthogonal to the scheduling
switches (those say whether an operator wants the slot used; `lifecycle` says whether it can still
be used and whether its resources still exist).

```
active ◀──healed──▶ degraded
  │  ▲
  │  └──early recheck alive / credential import / restore──┐
  ▼                                                       │
quarantined ──────────────────────────────────────────────┘
  │
  └──retire (operator; automatic only if switched on)──▶ retiring ──all steps done──▶ archived
active / degraded ──retire──▶ retiring ──cancel (before destroy)──▶ active
```

A slot with no `lifecycle` is an ordinary active slot. `degraded` and `quarantined` come from the
judge (§2a). `provisioning` is not written yet.

```jsonc
"lifecycle": {
  "state": "retiring",
  "since": "…",
  "prior_hold": null,
  "retire": {
    "run_id": "…",
    "step": "proxy",                       // next step to run
    "done": ["lock", "drain", "archive", "destroy_and_release"],
    "actor": "…", "source": "panel_delete|panel_retire",
    "opts": { "force": false, "skip_drain": false },
    "attempts": 1,                         // failed steps; waiting for in-flight requests is not one
    "last_error": { "step": "…", "code": "…", "error": "…", "at": "…" },
    "lease": { "owner": "<color>:<pid>", "until": "…" },
    "archive": { "dir": "…", "sha256": "…", "bytes": 1234, "missing": [] },
    "deferred_remote": null                // set when force skipped an unreachable node
  }
}
```

## 2a. Judge (`src/lib/vm/slot-judge.mjs`)

The leader classifies every Claude and Codex slot once a minute (Gemini environments: a later phase):

| Class | Signal | Action |
|---|---|---|
| terminal | `unschedulable.reason` is an official terminal death (`oauth_revoked`, `oauth_invalid_grant`, `organization_disabled`, `oauth_no_refresh`) | `quarantined` with evidence; early recheck 7 minutes later |
| control_lock | Rust reports `auth_dead` while the record has no 不可调度, no switch-off and an unexpired credential | `degraded`; `unrest` the node, at most 6 times a day; locked again within 2 minutes → stop and list it for a person |
| proxy / runtime | proxy hold or restriction; runtime 不可调度 or a Rust kernel fault | `degraded`; the existing loops heal it |
| quota | restriction by quota or rate limit | nothing; above 8 days without clearing → `degraded` (`quota_long`) |
| unknown / no_credential | any other 不可调度 | nothing; listed |

Early recheck: `oauth_invalid_grant` / `oauth_revoked` on a Claude slot → one forced refresh, unless
the refresh itself returned it (then it is final, `death_level=token`); everything else → a probe. Alive → back to `active` and schedulable (counted as a false death).
Refresh fails with invalid_grant → `death_level=token`; a probe that repeats the reason →
`death_level` `account` for `organization_disabled`, else `token`. Inconclusive → one more check a
day.

Quarantine is separate from the schedule switch: while a slot is `quarantined` or `retiring`,
`applyScheduleOff(false)` and `applyClearUnschedulable` (`schedule-state.mjs`) keep its 不可调度,
so no batch switch, package push, background refresh or proxy recovery puts it back. The
single-slot switch and Integration `PATCH schedulable=true` return 409 `slot_quarantined`. Ways
out: an early recheck that finds it alive, an operator credential import (OAuth import or a package
with a credential), or `POST /api/panel/lifecycle/slots/:id/restore` (rechecks first).

Breaker (§10-11): more than max(5, 10% of slots) new quarantines in an hour trips it. While tripped,
the dead-slot reaper does not stop slots and the reconciler does not fix anything; an operator
resets it. Deaths from before the judge first ran are quarantined with `migrated: true` and do not
count.

Automatic retirement (`judge.auto_retire = "account_level"`, default off): only account-level
deaths, after `judge.quarantine_grace_days` (default 7) and a fresh recheck that still says dead, at
most 6 an hour, never while the breaker is tripped.

State: `data/slot-inventory/judge-state.json` (breaker, recheck counts, heal attempts).

`GET /api/panel/vms` includes the same `lifecycle` view the retire responses carry (state, step,
done, attempts, last error code, archive gaps) so integrations that already poll the list can see a
slot being retired.

## 3. Retire pipeline (`src/lib/vm/slot-retire.mjs`)

Entry points: `DELETE /api/panel/vms/:id` (unchanged URL, now runs the pipeline) and
`POST /api/panel/vms/:id/retire`. Both accept `force=1` (node unreachable) and `skip_drain=1`.
A repeated call joins the same run and may add, never remove, `force`/`skip_drain`.

Each step is idempotent. After a step succeeds its name is appended to `done[]` and written to the
slot record before the next step starts, so a crash, a restart or a color switch resumes at the
first step not in `done[]`.

| # | Step | What it does | On failure |
|---|---|---|---|
| 1 | `lock` | maintenance schedule hold; watchdog hold (`retiring` itself is written when the run is recorded) | retry |
| 2 | `drain` | check in-flight requests without waiting; re-checked every pass, and after `drain_timeout_sec` (default 120) the run goes on | not a failure: the run returns and comes back |
| 3 | `archive` | export the slot package, write it, read it back (sha256); record what a restore would need but the slot no longer has (`missing`) | **stops; nothing is destroyed** |
| 4 | `destroy_and_release` | remove the runtime (CRAG slots release their host permit in the same call); with `force` on an unreachable node, drop local state and record `deferred_remote`; drop the watchdog's per-slot state and hold | retry; `node_reachable` drops `force` so the next try is a normal teardown |
| 5 | `proxy` | unbind; record the account on the exit (§4); **wait for the PG write to be confirmed**; stop the egress container when nothing else uses the exit | retry |
| 6 | `records` | remove supplier tag, test schedule, active pointer; mark the slot identity inactive; credential-ended event; final `record.json`; **delete the slot files, then** the `vms` row together with every per-slot scheduler/runtime row (one transaction), confirmed; sync the scheduler snapshot and delete the rows once more | retry; a row that will not go is left to the DB mirror's own retry and reported in the event |

Before `archive` no resource is touched. After `archive` nothing can be lost: the credential is in
the archive. Files go before the row because every write to `vms/<id>.json` is mirrored into the
`vms` row: with the file gone nothing can write the row back, and if the process dies in between,
startup rebuilds the file from the row and the run finishes.

The row delete lives in `removeVmFromDb` (`src/lib/vm/vm-db-sync.mjs`), so every slot removal, not
only this pipeline, takes `vm_pool_members`, `account_runtime`, `sticky_sessions`,
`scheduler_node_penalties`, `scheduler_sticky_bindings` and `scheduler_pool_members` with it (pool
`config_version` bumped when membership changed). `accounts` (usage history) stays.

**Lease.** `stopLeaderJobs()` does not wait for running work, so the old color can still be inside a
step when the new leader starts. A run takes `retire.lease = {owner, until}` once and renews it on a
timer; a run whose lease is held by another live owner returns `retire_lease_held` and does nothing,
an expired lease is taken over, and a run that loses its lease stops before the next step. Only the
leader runs steps; after `stop()` (handover) no new step starts.

**Nothing else revives the slot.** The persisted `lifecycle.state === 'retiring'` is read by the
kernel watchdog, startup revive, the credential refresh monitor (the archived credential stays the
current one), the bulk kernel sync and slot recreation, whichever process runs them. A slot that was
only auto-stopped is not held: it may be started again after re-authorization.

**Serial execution.** The background executor (leader only, every 15 s) runs retiring slots one at a
time, which also keeps CRAG roster changes serial per host. A slot waiting for in-flight requests
returns at once, so it does not hold up the others. A slot that failed 50 times is left for an
operator (`lifecycle_retire_stalled` event). Archive retention runs hourly.

**Other writes are refused.** While a slot is retiring, every non-GET panel request under
`/api/panel/vms/:id/…` other than DELETE, retire and cancel returns 409 `slot_retiring` (start,
restart, reset, kernel install, schedule changes…). Integrations that try to start a slot after a 409
cannot bring a half-removed slot back.

### 3.1 Responses

| Situation | Response |
|---|---|
| slot idle, all steps succeed | 200 `{deleted: id}` (plus `reclaim_pending`, `remote_teardown: 'skipped'`, `node_state` as before; `archive_missing` when the archive has gaps) |
| slot has in-flight requests | 202 `{deleted: id, retiring: true, retire}`; the executor finishes after drain |
| archive fails | 409 `archive_failed`; repeated DELETE says the same until fixed |
| a later step fails (e.g. node unreachable) | the step's own status/code (e.g. 409 `node_not_ready`); the slot stays out of scheduling, the executor retries, `force=1` applies to the same run |
| run finished | 404 |

From the first response on, the slot takes no new traffic, so a caller that only needs "this account
is no longer served here" can treat 200 and 202 as done.

### 3.2 Cancel

`POST /api/panel/vms/:id/retire/cancel` puts the slot back as an ordinary active slot (lifecycle
removed, maintenance and watchdog holds released, `record.json` marked `cancelled` if an archive was
written). Refused with 409 `retire_not_cancellable` once `destroy_and_release` has run, or when the
archive is written and a run holds the lease (it may be destroying right now).

## 4. Retired exits (`proxies.retired_for`)

`proxies.retired_for` (TEXT, JSON; migration `031_proxies_retired_for.sql`, add-only) lists the
accounts whose slots were retired on this exit, one entry per account:
`[{provider, email, account_uuid?, slot_id, at}]`.

- `allocateForVm` never picks an exit with entries;
- it is probed and recovered like any other exit, bound or not, so its status stays true;
- a slot that never logged in (no email, no account uuid, e.g. rolled back right after creation)
  records nothing, so the exit is free for the next push;
- an explicit bind (a caller choosing the proxy id) still works, e.g. to put the same account back;
  the bind restarts the exit's egress like any bind.

## 5. Archive (`src/lib/vm/slot-archive.mjs`)

Location: `<data>/archive/slots/<YYYYMMDD>/<id>-<retired_ms>/`, directory `0700`, files `0600`.
Blue and green share the data directory.

- `credential.pkg.json`: the slot package (`exportVmPackage`: credential, fingerprint, machine
  profile, computer files, proxy auth), the same content the panel export produces. After writing it
  is read back and compared by sha256.
- `missing`: what a restore would need that the slot had no longer (a dead slot's cleared tokens, a
  fingerprint directory without a fingerprint in the package). Recorded, not fatal.
- `record.json`: the slot record with tokens redacted, the proxy without its password, the supplier
  tag, the sha256, `missing`, and the final state (`archived` or `cancelled`).
- No slot directory and no disk image are kept: the package is enough to restore the account, and
  CLI session history is customer content.

Retention: each archive (package and record together) 180 days, then oldest first above 2 GiB.

## 5a. Reconciler (`src/lib/vm/slot-reconciler.mjs`)

The leader runs the read-only inventory every 5 minutes (first run 1 minute after it becomes leader) and
adds what only the control-plane process can see: B4 (archives of slots retired with `force` whose node
copy is not destroyed yet), C2 (watchdog state of slots that no longer exist) and H1 (archive above 2 GiB
or holding archives past 180 days).
Each item gets `seen_count`, `first_seen`, `confirmed`, `fixable` and, when fixed, `fixed`; the report
gets a `reconcile` block. Sightings are kept in `<data>/slot-inventory/reconcile-state.json`, so blue and
green continue the same count. A check the scan could not run keeps its earlier entries as they were.

New findings of A1, A2, B1, B3, B4, C1, C2, D1, D3 and E1 are logged and recorded as `reconcile_orphan`
events on the slot they point at (at most 50 per scan).

Autofix, each class behind its own switch, all off:

| Class | Fix |
|---|---|
| A1 | remove the missing slot ids from `proxies.bound_vm_id` (an exit with `retired_for` still stays out of allocation) |
| A2 | stop the egress of an exit on this host that nothing is bound to (read again at fix time) |
| A2_full | clear the residue of deleted proxies (network, run dir, container, iptables, bridge) through `egress-residue`, judged against a fresh scan and the in-process proxy and slot lists |
| B4 | once the node answers again, destroy the slot from its archived record and mark `deferred_remote.destroyed_at` |
| C2 | `watchdog.forget(id)` |
| D3 | clear the test schedule or the active-slot pointer of a missing slot; supplier tags and Gemini prefs stay report-only |
| H1 | prune the archive (180 days, then oldest first above 2 GiB); the retire executor also does this hourly |
| D1 | `removeVmFromDb(id)`: pool members, `account_runtime`, sticky rows, penalties, scheduler pool members (slot node types); then one scheduler sync. `accounts` and `slot_identities` stay report-only, and so does a slot whose `vms` row is still there (E1) |

A fix needs: the switch on; the orphan seen in two scans in a row at least 10 minutes apart; the slot
still absent when read again at fix time; a scan that read slots and not under 80% of the previous
count. At most 10 fixes per class per scan (D1 counts slots). Switch a class on only after at least 3 real
cases of it were checked by hand. E2 (Rust nodes without a slot) stays report-only: the Rust scheduler has
no call to forget a node, and a slot sync only adds nodes.

## 6. Configuration

`settings.slot_lifecycle` (read on each use):

- `drain_timeout_sec` (default 120);
- `reconcile.enabled` (default true: the periodic scan; it is read-only);
- `reconcile.autofix.{A1,A2,A2_full,B4,C2,D1,D3,H1}` (default false);
- `judge.enabled` (default true), `judge.auto_retire` (`off` | `account_level`, default off),
  `judge.quarantine_grace_days` (default 7).

Everything else is fixed: lease 120 s, executor every 15 s, 50 attempts, archive retention above,
reconcile timing above.

## 7. Rollout

1. Nothing to configure.
2. Migration 031 only adds a column, so a blue/green deploy is fine.
3. Existing slots need no migration: no `lifecycle` means active. On its first run the judge
   quarantines slots that already carry a terminal death (`migrated: true`).

## 7a. Panel

Admin page 槽位生命周期 (`/slot-lifecycle`): state counts, the slot list with class and reason, a
detail drawer (evidence, recheck, self-heal, quarantine / restore / retire), archived slots and the
reconcile report with a per-class fix button. API, all admin-only:

| Method | Path | |
|---|---|---|
| GET | `/api/panel/lifecycle/slots?state=&class=` | list, counts, judge stats |
| GET | `/api/panel/lifecycle/slots/:id` | one slot with evidence |
| POST | `/api/panel/lifecycle/slots/:id/quarantine` | `{note}` |
| POST | `/api/panel/lifecycle/slots/:id/restore` | rechecks first, 409 `recheck_failed`; `{dry_run}` |
| POST | `/api/panel/lifecycle/slots/:id/retire` | same pipeline as DELETE |
| POST | `/api/panel/lifecycle/retire` | `{ids, dry_run}` (dry run by default) |
| GET | `/api/panel/lifecycle/archived` | archive records and usage |
| GET | `/api/panel/lifecycle/reconcile[?run=1]` | last report / start a scan |
| POST | `/api/panel/lifecycle/reconcile/fix` | `{classes, dry_run}` (dry run by default; confirmed items only) |
| POST | `/api/panel/lifecycle/breaker/reset` | |
| POST | `/api/panel/lifecycle/judge/run` | run the judge now |

`GET /api/panel/vms?include=archived` adds `data.archived`: slots archived in the last 7 days.

## 8. Phases

Done: 2 (read-only inventory), 3 (retire pipeline), 4 (reconciler with both autofix batches), 5
(judge, quarantine, breaker), 6 (panel page and API). Next: Gemini environments; E2 (Rust nodes
without a slot) needs a forget-node call in the Rust scheduler.
