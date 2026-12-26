# vm2-crag: deliberate differences from Node

Node reference: `.cache/vm2-merge-2148/src/lib` (2.0.148.2). Every entry: Node file:line, Node
behaviour, Rust behaviour, why. Per plan §6.1 U1, Node defects are fixed and listed here.

## Behaviour

**C-01 Unreadable permit is not an orphan (H2).** `vm/crag-subscription.mjs:2153-2207`
`reclaimStoppedSeat`: a target whose `readCragSubscriptionReleaseCandidate` throws is skipped
(`permit_sha256 = null`), so its roster entry is not in `livePermits`, and the second loop releases
it as `vm_id: 'orphaned-slot'` — a slot that still holds a valid seat but whose permit file is
momentarily unreadable (permissions, half-written, package mismatch) loses its seat without a
confirmed destroy. Rust: if any target's permit could not be read, the orphan pass is skipped and
the start fails with `slot_limit_reached` (the same answer as "no seat free"). Required by the S8
H2 rule "a seat is never reclaimed without a confirmed destroy". Test: `tests/h2_seats.rs
unreadable_permit_is_not_an_orphan`.

**C-02 Order transitions are serialized in-process as well as compare-and-set in SQL.**
`admin/crag-shop.mjs` relies on the single Node thread between awaits plus the row predicates
(`closed_at IS NULL`, `activation_next_at = $lease`, `redemption_sha256 IS NULL OR = $d`,
`ON CONFLICT (owner, request_id)`). Rust keeps every predicate byte for byte and additionally runs
transitions on one order (and creates with one `(owner, request_id)`) one at a time
(`ShopService::order_lock`). Effect: N concurrent requests on one order send one supplier create,
one claim, one redemption (Node on a multi-threaded runtime could double-send a supplier request
whose second application the SQL then refused). No change to rows or responses; the goldens
(`tests/shop_golden.rs`) are identical. Concurrency test: `tests/shop_concurrency.rs`.

**C-03 The activation lease is also re-checked after `activateOrder` across processes.**
Node's `dbForLease()` compares `getDb()` identity (one process). Rust compares the row's
`activation_next_at` with the lease (same SQL) — the process-identity half has no equivalent and
is not needed (two vm2d instances race only through the row). Two service instances polling the
same order activate it once (`tests/shop_concurrency.rs`).

**C-04 `refreshExpiredEntitlement` coalesces through a lock instead of sharing the promise.**
Node returns the in-flight `expiryProbe` promise to a concurrent caller (both get the confirmed
rights). Rust: a concurrent caller waits for the running probe and returns `None` ("nothing
newer") — callers only use the value to skip one Authority round trip. The 15 s job and the forced
resync behave the same.

**C-05 `readLocalRights` has no stat-signature cache.** Node caches the parsed rights keyed on
the lstat signatures of ~12 files (`localRightsSig`, :659-683). Rust re-reads them each time (a
handful of small files; the cache was a CPU optimization for Node's single thread). Results are
identical.

**C-06 Authority / supplier / device-activation HTTP is one connection per request.** undici keeps
connections alive; the request bytes (incl. `connection: keep-alive`) are identical
(`tests/authority_wire.rs`, 54 scenarios, and the supplier bytes in `tests/shop_golden.rs`); the
Authority cannot observe the pooling. Redirects are refused (`redirect: 'error'`), gzip/deflate and
chunked replies are decoded like undici. The TLS stack is rustls with the webpki roots (Node:
OpenSSL + its bundled roots).

**C-07 `quotaGrants` on a `null` grant.** Node throws a `TypeError` (not a coded failure) on
`grant.expires_at` of `null` (:365), which `status()` swallows into "Authority metadata
unavailable". Rust returns a raw (status-less) error with the same downstream effect.

**C-08 `subscriptionJson` integers above 2^53-1.** Node yields a BigInt and accepts it (`revision`,
`issued_at`, `expires_at` up to 2^63-1). Rust keeps them as `u64`; the panel view prints them as
strings exactly like Node's `publicInteger`. Golden `h2_big_revision` matches.

**C-09 `status()` sort of `activated_slots`.** Node sorts by `expires_at` then
`vm_id.localeCompare` (ICU collation). Rust uses expires_at then a case-insensitive compare;
identical for slot ids (`[A-Za-z0-9_.-]`), which is all this list can hold.

**C-10 Shop supplier failure log.** Node `console.warn(JSON.stringify({event:'crag-shop-supplier',…}))`;
Rust emits the same fields as a `tracing` warn event (target `crag-shop-supplier`). Order ids are
shortened the same way (`audit_path`).

**C-11 Catalog / access-pass cache has no Redis L2.** Node's shared cache (`getCacheRuntime()`) is
only active with Redis; production has none (architecture §4.6). Rust keeps the in-process L1 and
the `settings` snapshot (`crag_shop_catalog_cache_v1`), byte-identical rows.

**C-12 Package trust member digests are not persisted (P8).** `package.rs` ports
`verifyCragV2Tree` / `trust()` / `cragV2PackageRoot` / `matchesCragIssuer` / the arch rules
(`FsPackageTrust`, the production `license::PackageTrust`). Node additionally persists the member
digest cache to `<KIN_DATA_DIR>/cache/crag-member-digests.json` (wrap-cli-runtime.mjs:340-410) so
a restarted controller does not rehash ~70 slot copies of the package on its first minutes. Rust
keeps the in-process cache with the same stat key (dev:ino:size:mtimeMs:ctimeMs) and does not
read or write that file (a Node controller after rollback rebuilds it, as after any deploy).
Verdicts are identical (`tests/package_golden.rs`: 57 trees + 15 trust cases, each also through
the cached path). `gateway-risk::crag_license::verify_package_tree` was not reused: it maps every
refusal to `license_unconfigured`, skips the ELF / prohibited-member / official-Claude /
shared-store rules and the `allowPreviousClaude` retention, so its verdicts differ from Node.
The package fingerprint (`packageFingerprint`) row format differs from Node's JSON (only compared
against itself).

**C-14 (SAFEFIX, kept as Node) Seats of confirmed-stopped slots are reclaimed.** `vm/crag-subscription.mjs`
`reclaimStoppedSeat` (another slot's start takes the seat of a slot that is stopped) and the kernel switch's
`releaseStoppedBinding` free a seat without destroying the slot. Rust does the same (`roster.rs`
`reclaim_stopped_seat` / `release_stopped_binding`); "stopped" needs the record `stopped`, the inventory confirming it
and Docker answering a named 404 or "exited with restart=no" (`inventory.rs`, vm2-panel `p8/wiring.rs`), so an
unreachable dockerd never counts. Audit 12-12 (待拍板 b) flagged that the literal iron rule says "only after a confirmed
destroy"; decided 12-12: keep Node's behaviour, do not change. A reclaimed slot gets a seat again on its next start
(or `slot_limit_reached` when none is free). Superseded in part by C-17: the seat no longer waits for that other slot.

**C-15 (CRAGFIX 12-12, Node behaviour restored) An admitted start re-enters its own admission.**
`vm/slot-runtime-admission.mjs:14-29` `withCragRuntimeAdmission` keeps an AsyncLocalStorage
`{ admission, id, active }` around the admitted `start`; a nested call for the same subscription
and the same slot id from that async chain runs `start()` directly. That is how Node's kernel
install (`kernel-install.mjs:946`, `install: true`) can start the slot (`startSlotReady` →
`withCragRuntimeAdmission` again) and restart the original version on rollback
(`restoreCragRollback` → `startSlotReady`) while its own reservation is held. The Rust port had
only `crag-subscription.mjs:1142` `withRuntimeAdmission`, so the nested start met
`runtime_reservations` and answered 409 `crag_slot_start_busy`: every `crag-update` (production
12-12 17:43, 6.0.13 → 6.0.20) and every first CRAG install of a host-bound slot failed, and the
rollback failed the same way ("未能验证原版本恢复"). Rust now does the same in
`HostSubscription::with_runtime_admission` with a tokio task-local (`ADMITTED_START`, owner = this
subscription instance, id = the slot). Same scope as Node: only the admitted task's own chain; a
task spawned inside does not inherit it (narrower than Node's async chain, never wider); another
task starting the same slot still gets `crag_slot_start_busy`; another slot started from inside
is admitted against the seat limit as usual. The seat limit is checked once, by the outer
admission. Test: vm2-kernelops `tests/crag_update_admission.rs` (fails without the fix with the
production error text).

**C-16 (#4793) KVM guests not confirmed on the host grant are tracked per slot and retried.**
Node's `restoreKvmBindings` throws one `license_crag_kvm_sync_failed` without naming the slot, and
the guest it failed on (blocked by `publishLocal`, `sync-pending reason=subscription_blocked`, old
`entitlement.code`) is only repaired by `admitInference` / `resyncSlotBinding` on a later request.
Rust has no caller of those two, so such a guest stayed fenced until the host rights changed
again. Rust keeps `kvm_sync_pending()` (slot → `failed` / `blocked` / `unverified` + code): only a
delivery the projection confirmed (`Ok(true)`) clears a slot; `Ok(false)` stays `failed`, a block
stays `blocked` until the license is valid again; stopped or unsubscribed slots are dropped. A new
process and every `recover()` (startup, leader takeover) mark all running local KVM guests
`unverified` and drop the delivery cache, so the next pass re-reads each guest's fence and
digests. The 15 s `crag_subscription_expiry_refresh` job retries them with a 10 s budget per slot,
15 s per pass. A guest cut short by the pass deadline gets a full budget on the next pass.
The projection queue releases its pending count when a caller is cancelled.
`status()` lists `kvm_sync_pending: [{ vm_id, state, code }]`
(shown on the subscription page), and the per-slot `crag-license` answer carries `guest_sync`
beside the unchanged host-side license. Tests: `shop::jobs::tests` (4), `kvm::tests` step 7.

**C-17 (owner's decision, 2026-12) Seats follow the slots without anyone opening the panel.** Node
kept the seat of a stopped slot until another start needed it, bound seats only on a start, and
marked a direct-credit order active even when fetching the rights failed. Rust (`subscription/seats.rs`,
`shop` credit sync):
- a CRAG slot stopped through the panel gives its H2 seat back at once (`release_stopped_seat`,
  after the record says `stopped` and the stop is confirmed; starts are held off meanwhile). The
  15 s job `crag_subscription_seats` does the same for slots stopped otherwise, and finishes a
  release the Authority did not answer. `private/released-seats.json` lists these slots: they held a
  seat, so any start of them may take a free one again;
- new or renewed rights go to running CRAG slots without a valid license, longest running first.
  A `cli-node` slot is never bound, released or switched;
- the kernel switch away from CRAG stops a running slot before it releases the seat
  (it failed with `crag_subscription_stop_unconfirmed` before);
- an unpinned direct-credit order is followed by the 3 s job `crag_shop_credit_sync` and is active
  only after `sync_credit` stored the Authority's answer. The order does not say which revision
  credited it, so an answer without the new purchase cannot be told apart.
Tests: `subscription::seats::tests`, `shop::jobs::tests`, vm2-slot `slot_maintain`.

## Not ported here (where it lives instead)
- Cluster (`node_id`) slots: `publishClusterSubscription` (cluster/crag-subscription-files.mjs),
  `projectRemoteGrant`, `publishRemoteCustomKvmCragLicense` — S10 (Remote driver) implements
  `SubscriptionHost::publish_cluster_binding`; the license layer exposes `read_subscription_files`.
- `kvm-crag-license.mjs` remote-custom path and `getKvmCragSubscriptionStatus` (only used by the
  panel diagnostics) — trivial over `kvm::GuestTransport`, left to P8.
- `crag-core-check.mjs` (install-time core hash attestation) and `subscription-expiry.mjs` (manual
  expiry parsing for Gemini slot prefs / notify) are not CRAG-subscription code: S6b / G4.
- The Gemini CRAG subscription (`gemini/subscription.mjs`) is G4; the Gemini shop itself is here
  (`ShopConfig::gemini`).

**C-13 (S6c) `FetchError::Redirect` carries `Location`.** Node callers that follow redirects themselves (`redirect: 'manual'`, `openKernelReleaseAsset`) read the `location` header of the 3xx. The error variant now keeps it (`Redirect(status, Option<location>)`); every existing caller still treats a 3xx as a failure. `kvm::CUSTOM_STATUS_SCRIPT` (kvm-crag-subscription.mjs:134, byte-identical: same SHA-256 as the Node join) and `KvmProjection::subscription_script()` were added for the SubscriptionHost readiness checks (vm2-kernelops `subhost`). The production `SubscriptionHost`, `RemoteGrant` and cluster publisher now live in vm2-kernelops.
