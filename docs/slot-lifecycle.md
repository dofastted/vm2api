# Slot lifecycle: operations note

The design (states, judge classes, rechecks, breaker, retire pipeline, reconciler checks, archive) is in
[slot-lifecycle-design.zh.md](slot-lifecycle-design.zh.md). This note covers running it. Section numbers
quoted in code comments (`§2`, `§4.4`, `§10-11` …) refer to that document.

## Code

| Part | File |
|---|---|
| Judge, quarantine, self-heal | `src/lib/vm/slot-judge.mjs` |
| Retire pipeline | `src/lib/vm/slot-retire.mjs` |
| Archive | `src/lib/vm/slot-archive.mjs` |
| Reconciler | `src/lib/vm/slot-reconciler.mjs` (inventory: `src/lib/admin/slot-inventory-runner.mjs`) |
| Leader loop shared by judge and reconciler | `src/lib/vm/leader-loop.mjs` |
| Routes and wiring | `src/lib/admin/lifecycle-routes.mjs` |
| Panel page | `web/src/features/slot-lifecycle/` |

## Configuration

`settings.slot_lifecycle` (read on each use):

- `drain_timeout_sec` (default 120);
- `reconcile.enabled` (default true: the periodic scan; it is read-only);
- `reconcile.autofix.{A1,A2,A2_full,B4,C2,D1,D3,H1}` (default false);
- `judge.enabled` (default true), `judge.auto_retire` (`off` | `account_level`, default off),
  `judge.quarantine_grace_days` (default 7).

Everything else is fixed in code: judge every minute, at most 10 rechecks per tick, refresh_failing
checked at most once per slot every 6 hours; retire lease 120 s, executor every 15 s, 50 attempts;
reconcile every 5 minutes, and again at once while a switched-on class has a confirmed backlog held back
by its per-scan limit (A2, A2_full, C2, H1: 100 a scan, 1000 an hour; A1, B4, D1, D3: 10 a scan, 60 an
hour; at most 30 rounds in a row); archive kept 180 days and at most 2 GiB.

Turn an autofix class on only after at least 3 real cases of it were checked by hand. Keep
`auto_retire` off until the panel's recheck / overturned counts show the judge is right.

## State files

Under the data directory, shared by blue and green:

- `slot-inventory/judge-state.json`: breaker, incidents of the last hour (one per slot), heal attempts,
  release history (flap review), refresh checks, first run time, "on but unavailable" since;
- `slot-inventory/reconcile-state.json`: sightings per orphan;
- `archive/slots/<YYYYMMDD>/<id>-<ms>/`: archives (`0700` / `0600`).

## Rollout

1. Nothing to configure.
2. Migration 031 only adds a column, so a blue/green deploy is fine.
3. Existing slots need no migration: no `lifecycle` means active. On its first run the judge
   quarantines slots that already carry a terminal death (`migrated: true`).
4. A refresh's upstream rejection code (`invalid_grant`) and message are kept by the slot worker only
   from the worker release that includes `refreshErrorMessage`; until then the control plane recovers
   the code from the attempt events. An `invalid_grant` is final only when it came from the single
   guarded send of its run.

## Operating

- **Breaker tripped** (more than max(5, 10 % of slots) new incidents in an hour): automatic stop, fix and
  retire pause. Look at the quarantined list, then reset on the page or with
  `POST /api/panel/lifecycle/breaker/reset`. A tick that is running when you reset keeps the reset.
- **Flapping** (`lifecycle.review = flapping`): released by a recheck twice within a day. Nothing
  automatic happens to it; restore or retire it by hand.
- **Self-heal stopped** (`relocked` / `daily_limit`): listed on the page; needs a person.
- **On but unavailable**: the switch is on but the scheduler cannot use the slot. Listed with the reasons
  and since when; nothing acts on it.

## API

All admin-only, under `/api/panel`:

| Method | Path | |
|---|---|---|
| GET | `/lifecycle/slots?state=&class=&on_unavailable=1` | list, counts, judge stats |
| GET | `/lifecycle/slots/:id` | one slot with evidence |
| POST | `/lifecycle/slots/:id/quarantine` | `{note}` |
| POST | `/lifecycle/slots/:id/restore` | rechecks first, 409 `recheck_failed`; `{dry_run}` |
| POST | `/lifecycle/slots/:id/retire` | same pipeline as DELETE |
| POST | `/lifecycle/retire` | `{ids, dry_run}` (dry run by default) |
| GET | `/lifecycle/archived` | archive records and usage |
| GET | `/lifecycle/reconcile[?run=1]` | last report / start a scan |
| POST | `/lifecycle/reconcile/fix` | `{classes, dry_run}` (dry run by default; confirmed items only; drains the backlog, 202 if still running after 20 s) |
| POST | `/lifecycle/breaker/reset` | |
| POST | `/lifecycle/judge/run` | start a judge tick (202; result in stats) |
| POST | `/vms/:id/retire/cancel` | cancel a retire before teardown |

`GET /api/panel/vms?include=archived` adds `data.archived`: slots archived in the last 7 days.
