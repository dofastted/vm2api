/**
 * Multi-tier Codex slot runtime store (L1 Map + Redis L2 + 1s PG UNNEST write-behind).
 *
 * Architectural role (Phase B):
 * - Decouples high-frequency Codex quota headers, 5h/7d window history, credits,
 *   park/temp-unschedulable restrictions, and refresh health from static `vms/<id>.json`.
 * - In PostgreSQL mode (`pgPool` active), Codex hot-path updates run with 0 `vms/<id>.json`
 *   writes and 0 `Atomics.wait`, flushing dirty rows in 1s fixed-parameter `UNNEST` batches
 *   and immediately flushing + broadcasting `sched:` Pub/Sub on critical transitions
 *   (park, quota restriction, refresh error, plan change, credit spendability change).
 * - OAuth tokens (`access_token`, `refresh_token`, `id_token`) are NEVER stored here;
 *   they remain solely in local `vms/<id>/codex-credentials.json` owned by `kin-codex-kernel`.
 */
import fs from 'node:fs'
import path from 'node:path'
import { getCacheRuntime, registerLocalCacheClearer } from '../cache/index.mjs'
import { getDb, getPgPool } from '../db/database.mjs'
import {
  CodexRuntimeRepo,
  decodeCodexRuntimeRow,
  deleteCodexRuntimePgAsync,
  listAllCodexRuntimeAsync,
  normalizeCodexRuntimeRecord,
  upsertCodexRuntimeBatchPgAsync,
} from '../db/repos/codex-runtime-repo.mjs'
import { buildCodexUsageView, extraToCodexSnapshot, hasSpendableCodexCredits } from '../protocol/codex-usage.mjs'
import { enrichCodexAccountIdentity, isCodexVm, readCodexAccounts } from '../vm/codex-slot.mjs'
import { listVmRecordFiles, readJsonCached } from '../vm/vm-file.mjs'

const REDIS_CODEX_KEY_PREFIX = 'quota:codex:'
const DEFAULT_FLUSH_INTERVAL_MS = 1_000
const DEFAULT_REDIS_TTL_MS = 3_600_000
const FLUSH_ERROR_LOG_THROTTLE_MS = 30_000

let activeCodexRuntimeStore = null

export function setActiveCodexRuntimeStore(store) {
  activeCodexRuntimeStore = store || null
  return activeCodexRuntimeStore
}

export function getActiveCodexRuntimeStore() {
  return activeCodexRuntimeStore
}

function parseMs(raw) {
  if (raw == null || raw === '') return null
  const n = Number(raw)
  if (Number.isFinite(n) && n > 0) return Math.floor(n)
  if (typeof raw === 'string') {
    const parsed = Date.parse(raw)
    if (Number.isFinite(parsed) && parsed > 0) return Math.floor(parsed)
  }
  return null
}

function toPct(val) {
  if (val == null || val === '') return null
  const n = Number(val)
  if (!Number.isFinite(n) || n < 0) return null
  const pct = n <= 1.5 ? n * 100 : n
  return Math.max(0, Math.min(100, Math.round(pct * 10) / 10))
}

function toIso(ms) {
  const n = Number(ms)
  if (!Number.isFinite(n) || n <= 0) return null
  return new Date(Math.min(n, 8.64e15)).toISOString()
}

function creditsSpendableSignature(credits, now = Date.now()) {
  if (!credits || typeof credits !== 'object') return 'none'
  const spendable = hasSpendableCodexCredits({ codex: { credits } }, now)
  return `${spendable ? '1' : '0'}:${credits.unlimited ? 'u' : ''}:${credits.balance ?? ''}`
}

/**
 * Extract a canonical `codex_slot_runtime` record from an in-memory/file VM object
 * plus optional non-secret identity fields from `codex-credentials.json`.
 */
export function buildCodexRuntimeFromVm(vm, { accounts = null, now = Date.now() } = {}) {
  if (!vm?.id) return null
  const firstRaw = Array.isArray(accounts) && accounts.length ? accounts[0] : null
  const first = firstRaw ? enrichCodexAccountIdentity(firstRaw) : {}
  const codex = vm.codex && typeof vm.codex === 'object' ? vm.codex : {}
  const extra = codex.extra && typeof codex.extra === 'object' ? { ...codex.extra } : {}
  const usage = buildCodexUsageView(Object.keys(extra).length ? extraToCodexSnapshot(extra) : codex.usage || {})
  const quota = usage?.quota || {}
  const limitedUntilMs = parseMs(extra.codex_limited_until)
  const tempUntilMs = parseMs(vm.temp_unschedulable_until ?? vm.claude?.temp_unschedulable_until)
  const tempReason = String(vm.temp_unschedulable_reason ?? vm.claude?.temp_unschedulable_reason ?? '').trim() || null
  const nowIso = new Date(now).toISOString()
  return normalizeCodexRuntimeRecord(
    {
      vm_id: String(vm.id),
      chatgpt_account_id: first.chatgpt_account_id || codex.chatgpt_account_id || vm.org_uuid || null,
      email: first.email || codex.email || vm.email || null,
      plan_type: codex.plan_type || vm.plan_type || null,
      chatgpt_plan_type: first.chatgpt_plan_type || codex.chatgpt_plan_type || vm.chatgpt_plan_type || null,
      subscription_active_until:
        first.chatgpt_subscription_active_until ||
        codex.chatgpt_subscription_active_until ||
        vm.chatgpt_subscription_active_until ||
        null,
      extra,
      credits: codex.credits || vm.codex_credits || null,
      reset_credits: codex.reset_credits || vm.reset_credits || null,
      window_history: codex.window_history || null,
      used_5h_pct: toPct(quota.utilization_5h ?? vm.utilization_5h),
      used_7d_pct: toPct(quota.utilization_7d ?? vm.utilization_7d),
      reset_5h_at: quota.reset_5h || vm.reset_5h || null,
      reset_7d_at: quota.reset_7d || vm.reset_7d || null,
      limited_until_ms: limitedUntilMs,
      temp_unschedulable_until_ms: tempUntilMs,
      temp_unschedulable_reason: tempReason,
      refresh_error: codex.refresh_error || vm.refresh_error || null,
      refresh_error_at: codex.refresh_error_at || null,
      usage_updated_at: usage?.snapshot?.updated_at || (Object.keys(extra).length ? vm.updated_at || nowIso : null),
      updated_at: vm.updated_at || nowIso,
    },
    nowIso,
  )
}

/**
 * Pure non-mutating overlay of live `codex_slot_runtime` state onto either a raw
 * VM record or a `summarizeVm()` summary object.
 */
export function mergeCodexRuntimeIntoVm(vm, rt) {
  if (!vm || !rt || !isCodexVm(vm)) return vm
  const hasAuthoritativeUsage = rt.usage_updated_at != null || (rt.extra && Object.keys(rt.extra).length > 0)
  const mergedExtra = hasAuthoritativeUsage ? { ...(rt.extra || {}) } : { ...(vm.codex?.extra || vm.codex_extra || {}) }
  if (rt.limited_until_ms != null && !mergedExtra.codex_limited_until) {
    mergedExtra.codex_limited_until = toIso(rt.limited_until_ms)
  }
  const usage = buildCodexUsageView(
    Object.keys(mergedExtra).length ? extraToCodexSnapshot(mergedExtra) : vm.codex?.usage || vm.codex_usage || {},
  )
  const quota = usage?.quota || {}

  const nextCodex = {
    ...(vm.codex && typeof vm.codex === 'object' ? vm.codex : {}),
    extra: mergedExtra,
    usage,
  }
  if (rt.email) nextCodex.email = rt.email
  if (rt.chatgpt_account_id) nextCodex.chatgpt_account_id = rt.chatgpt_account_id
  if (rt.plan_type) nextCodex.plan_type = rt.plan_type
  if (rt.chatgpt_plan_type) nextCodex.chatgpt_plan_type = rt.chatgpt_plan_type
  if (rt.subscription_active_until) nextCodex.chatgpt_subscription_active_until = rt.subscription_active_until
  if (hasAuthoritativeUsage) {
    if (rt.credits) nextCodex.credits = rt.credits
    else delete nextCodex.credits
  } else if (rt.credits) {
    nextCodex.credits = rt.credits
  }
  if (rt.reset_credits) nextCodex.reset_credits = rt.reset_credits
  if (rt.window_history) nextCodex.window_history = rt.window_history

  const next = { ...vm, codex: nextCodex }

  if (rt.refresh_error) {
    next.refresh_error = rt.refresh_error
    nextCodex.refresh_error = rt.refresh_error
    nextCodex.refresh_error_at = rt.refresh_error_at || nextCodex.refresh_error_at || null
  } else {
    delete next.refresh_error
    delete nextCodex.refresh_error
    delete nextCodex.refresh_error_at
  }

  if (rt.temp_unschedulable_until_ms != null || rt.temp_unschedulable_reason) {
    if (rt.temp_unschedulable_until_ms != null) {
      next.temp_unschedulable_until = rt.temp_unschedulable_until_ms
    } else {
      delete next.temp_unschedulable_until
    }
    if (rt.temp_unschedulable_reason) {
      next.temp_unschedulable_reason = rt.temp_unschedulable_reason
    } else {
      delete next.temp_unschedulable_reason
    }
    if (next.claude && typeof next.claude === 'object') {
      const nextClaude = { ...next.claude }
      if (rt.temp_unschedulable_until_ms != null) nextClaude.temp_unschedulable_until = rt.temp_unschedulable_until_ms
      else delete nextClaude.temp_unschedulable_until
      if (rt.temp_unschedulable_reason) nextClaude.temp_unschedulable_reason = rt.temp_unschedulable_reason
      else delete nextClaude.temp_unschedulable_reason
      next.claude = nextClaude
    }
  } else {
    delete next.temp_unschedulable_until
    delete next.temp_unschedulable_reason
    if (next.claude && typeof next.claude === 'object') {
      const nextClaude = { ...next.claude }
      delete nextClaude.temp_unschedulable_until
      delete nextClaude.temp_unschedulable_reason
      next.claude = nextClaude
    }
  }

  // Keep summary-shaped fields aligned when called on `listVms()` / `summarizeVm()` outputs.
  if (Object.hasOwn(vm, 'codex_usage') || Object.hasOwn(vm, 'utilization_5h')) {
    next.codex_usage = usage
    next.utilization_5h = quota.utilization_5h ?? null
    next.utilization_7d = quota.utilization_7d ?? null
    next.reset_5h = quota.reset_5h ?? null
    next.reset_7d = quota.reset_7d ?? null
    next.status_5h = quota.status_5h ?? null
    next.status_7d = quota.status_7d ?? null
    next.codex_credits = nextCodex.credits || null
    next.reset_credits = nextCodex.reset_credits || null
    next.plan_type = nextCodex.plan_type || null
    next.chatgpt_plan_type = nextCodex.chatgpt_plan_type || null
    next.chatgpt_subscription_active_until = nextCodex.chatgpt_subscription_active_until || null
    if (rt.email && !next.email) next.email = rt.email
    if (rt.chatgpt_account_id && !next.org_uuid) next.org_uuid = rt.chatgpt_account_id
    if (usage?.snapshot?.updated_at) next.refreshed_at = usage.snapshot.updated_at
  }

  return next
}

export class CodexRuntimeStore {
  constructor({
    db = null,
    pgPool = null,
    cacheRuntime = null,
    flushIntervalMs = DEFAULT_FLUSH_INTERVAL_MS,
    redisTtlMs = DEFAULT_REDIS_TTL_MS,
  } = {}) {
    this._explicitDb = db || null
    this._explicitPgPool = pgPool || null
    this._explicitCacheRuntime = cacheRuntime || null
    this.flushIntervalMs = Math.max(50, Number(flushIntervalMs) || DEFAULT_FLUSH_INTERVAL_MS)
    this.redisTtlMs = Math.max(10_000, Number(redisTtlMs) || DEFAULT_REDIS_TTL_MS)

    this._l1 = new Map() // vmId -> decoded runtime record
    this._dirtyIds = new Set()
    this._pendingCriticalIds = new Set()
    this._pendingRedisWrites = new Set()
    this._flushTimer = null
    this._flushInFlight = null
    this._refreshInFlight = null
    this._refreshQueued = false
    this._lastFlushErrorLogAt = 0
    this._closed = false

    this._repo = null
    this._repoDb = null

    this._stats = {
      flushes: 0,
      flushed_rows: 0,
      flush_errors: 0,
      redis_writes: 0,
      redis_hits: 0,
      remote_refreshes: 0,
      hot_vm_json_writes_avoided: 0,
      critical_broadcasts: 0,
      last_flush_at: null,
      last_flush_ms: null,
    }

    const cache = this._resolveCacheRuntime()
    this._unsubInvalidate = cache?.client?.onInvalidate?.((payload) => {
      if (this._closed) return
      const prefixes = Array.isArray(payload?.prefixes) ? payload.prefixes : []
      if (!prefixes.some((p) => p.startsWith('sched:') || 'sched:'.startsWith(p))) return
      if (payload?.origin && payload.origin === cache.client.instanceId) return
      void this.refreshFromRemote().catch(() => {})
    })
    this._unsubClearer = registerLocalCacheClearer(({ reason } = {}) => {
      if (this._closed) return
      if (reason === 'invalidate_all') {
        this._l1.clear()
        this._dirtyIds.clear()
        this._pendingCriticalIds.clear()
        void this.refreshFromRemote().catch(() => {})
      }
    })
  }

  _resolveDb() {
    if (this._explicitDb) return this._explicitDb
    try {
      return getDb()
    } catch {
      return null
    }
  }

  _resolvePgPool() {
    if (this._explicitPgPool) return this._explicitPgPool
    const db = this._resolveDb()
    if (db && db.engine !== 'postgres') return null
    try {
      return getPgPool()
    } catch {
      return null
    }
  }

  _resolveCacheRuntime() {
    if (this._explicitCacheRuntime) return this._explicitCacheRuntime
    try {
      return getCacheRuntime()
    } catch {
      return null
    }
  }

  _resolveRepo() {
    const db = this._resolveDb()
    if (!db) return null
    if (this._repo && this._repoDb === db) return this._repo
    try {
      this._repo = new CodexRuntimeRepo(db)
      this._repoDb = db
      return this._repo
    } catch {
      return null
    }
  }

  get isPgAsyncMode() {
    const pgPool = this._resolvePgPool()
    return Boolean(pgPool && typeof pgPool.query === 'function')
  }

  /**
   * True when Codex hot-path quota/park/refresh-health updates bypass `vms/<id>.json`
   * writes and persist solely via L1 + Redis + async PG `UNNEST`.
   */
  shouldBypassVmJsonHotWrite() {
    return this.isPgAsyncMode
  }

  noteVmJsonWriteAvoided(count = 1) {
    this._stats.hot_vm_json_writes_avoided += Math.max(0, Number(count) || 0)
  }

  get(vmId) {
    if (!vmId) return null
    const id = String(vmId)
    const hit = this._l1.get(id)
    if (hit) return hit
    // SQLite cold-read fallback (never hits sync PG bridge in PG mode)
    if (!this.isPgAsyncMode) {
      const repo = this._resolveRepo()
      if (repo) {
        try {
          const row = repo.get(id)
          if (row) {
            this._l1.set(id, row)
            return row
          }
        } catch {}
      }
    }
    return null
  }

  allMap() {
    return new Map(this._l1)
  }

  mergeVm(vm) {
    if (!vm?.id || !isCodexVm(vm)) return vm
    const rt = this.get(vm.id)
    return rt ? mergeCodexRuntimeIntoVm(vm, rt) : vm
  }

  /**
   * Adopt externally fetched PG/Redis snapshot rows without overwriting locally
   * dirty unflushed entries or regressing `updated_at`.
   */
  adoptSnapshot(rowsOrMap) {
    if (!rowsOrMap) return 0
    const entries = rowsOrMap instanceof Map ? rowsOrMap.entries() : Object.entries(rowsOrMap)
    let adopted = 0
    for (const [vmId, raw] of entries) {
      const id = String(vmId || raw?.vm_id || '').trim()
      if (!id || this._dirtyIds.has(id)) continue
      const decoded = decodeCodexRuntimeRow({ ...raw, vm_id: id })
      if (!decoded) continue
      const prev = this._l1.get(id)
      if (prev?.updated_at && decoded.updated_at && decoded.updated_at < prev.updated_at) continue
      this._l1.set(id, decoded)
      adopted += 1
    }
    return adopted
  }

  _isCriticalTransition(prev, next, now = Date.now()) {
    if (!prev) {
      return Boolean(next.limited_until_ms || next.temp_unschedulable_until_ms || next.refresh_error || next.plan_type)
    }
    if ((prev.limited_until_ms ?? null) !== (next.limited_until_ms ?? null)) return true
    if ((prev.temp_unschedulable_until_ms ?? null) !== (next.temp_unschedulable_until_ms ?? null)) return true
    if ((prev.temp_unschedulable_reason ?? null) !== (next.temp_unschedulable_reason ?? null)) return true
    if ((prev.refresh_error ?? null) !== (next.refresh_error ?? null)) return true
    if ((prev.plan_type ?? null) !== (next.plan_type ?? null)) return true
    if ((prev.chatgpt_plan_type ?? null) !== (next.chatgpt_plan_type ?? null)) return true
    if (creditsSpendableSignature(prev.credits, now) !== creditsSpendableSignature(next.credits, now)) return true
    const prevResetCount = Number(prev.reset_credits?.available_count ?? -1)
    const nextResetCount = Number(next.reset_credits?.available_count ?? -1)
    if (prevResetCount !== nextResetCount) return true
    return false
  }

  _mirrorRedisAsync(vmId, decoded) {
    const cache = this._resolveCacheRuntime()
    if (!cache?.client?.hasRedis) return
    this._stats.redis_writes += 1
    let p = null
    p = Promise.resolve(
      cache.client.setRaw(`${REDIS_CODEX_KEY_PREFIX}${vmId}`, JSON.stringify(decoded), this.redisTtlMs),
    )
      .catch(() => {})
      .finally(() => {
        if (p) this._pendingRedisWrites.delete(p)
      })
    this._pendingRedisWrites.add(p)
  }

  _invalidateLocalScheduler() {
    const sched = this._resolveCacheRuntime()?.scheduler
    if (!sched) return
    if (typeof sched.revision === 'number') {
      sched.revision = sched.revision + 1
    }
    sched.snapshots?.clear?.()
    sched.invalidateSchedulingSnapshot?.({
      broadcast: false,
      eventType: 'codex_runtime_critical',
    })
  }

  _broadcastCritical(vmId) {
    const cache = this._resolveCacheRuntime()
    if (!cache?.scheduler?.bumpRevision) return
    this._stats.critical_broadcasts += 1
    cache.scheduler.bumpRevision({
      eventType: 'codex_runtime_critical',
      payload: { vm_id: vmId },
    })
  }

  _scheduleFlush() {
    if (this._closed || this._flushTimer) return
    this._flushTimer = setTimeout(() => {
      this._flushTimer = null
      void this.flush().catch(() => {})
    }, this.flushIntervalMs)
    this._flushTimer.unref?.()
  }

  /**
   * Record an updated Codex runtime state for `vmId`.
   * Always synchronous on L1; non-blocking Redis mirror + 1s PG UNNEST batching
   * (or immediate PG flush + Pub/Sub broadcast on critical state transitions).
   */
  put(vmId, record, { critical = false, now = Date.now(), mirrorRedis = true } = {}) {
    if (!vmId || !record) return null
    const id = String(vmId)
    const nowIso = new Date(now).toISOString()
    const prev = this._l1.get(id) || null
    const norm = normalizeCodexRuntimeRecord({ ...record, vm_id: id, updated_at: record.updated_at || nowIso }, nowIso)
    if (!norm) return null
    const decoded = decodeCodexRuntimeRow(norm)
    this._l1.set(id, decoded)

    const isCritical = Boolean(critical || this._isCriticalTransition(prev, decoded, now))
    if (mirrorRedis) this._mirrorRedisAsync(id, decoded)

    if (this.isPgAsyncMode) {
      this._dirtyIds.add(id)
      if (isCritical) {
        this._pendingCriticalIds.add(id)
        this._invalidateLocalScheduler()
        void this.flush().catch(() => {})
      } else {
        this._scheduleFlush()
      }
    } else {
      const repo = this._resolveRepo()
      if (repo) {
        try {
          repo.upsert(decoded)
        } catch {}
      }
      if (isCritical) this._broadcastCritical(id)
    }
    return decoded
  }

  /**
   * Patch fields onto the current runtime record for `vmId` (seeding from `baseVm`
   * when no L1 entry exists yet).
   */
  patch(vmId, baseVm, mutator, { critical = false, now = Date.now() } = {}) {
    const id = String(vmId || baseVm?.id || '').trim()
    if (!id) return null
    const current =
      this._l1.get(id) ||
      (baseVm ? buildCodexRuntimeFromVm(baseVm, { now }) : null) ||
      decodeCodexRuntimeRow({ vm_id: id, updated_at: new Date(now).toISOString() })
    const draft = structuredClone(current)
    const result = typeof mutator === 'function' ? mutator(draft) : Object.assign(draft, mutator || {})
    if (result === false) return current
    const next = result && typeof result === 'object' ? result : draft
    next.vm_id = id
    next.updated_at = new Date(now).toISOString()
    return this.put(id, next, { critical, now })
  }

  async delete(vmId) {
    if (!vmId) return false
    const id = String(vmId)
    this._l1.delete(id)
    this._dirtyIds.delete(id)
    this._pendingCriticalIds.delete(id)
    const cache = this._resolveCacheRuntime()
    if (cache?.client?.hasRedis) {
      await cache.client.delRaw(`${REDIS_CODEX_KEY_PREFIX}${id}`).catch(() => {})
    }
    if (this.isPgAsyncMode) {
      const removed = await deleteCodexRuntimePgAsync(this._resolvePgPool(), id).catch(() => false)
      if (removed) this._broadcastCritical(id)
      return removed
    }
    const repo = this._resolveRepo()
    if (!repo) return false
    try {
      const removed = repo.delete(id)
      if (removed) this._broadcastCritical(id)
      return removed
    } catch {
      return false
    }
  }

  retargetVmId(fromId, toId) {
    const src = String(fromId || '').trim()
    const dst = String(toId || '').trim()
    if (!src || !dst || src === dst) return
    const existing = this._l1.get(src)
    const wasDirty = this._dirtyIds.delete(src)
    const wasCritical = this._pendingCriticalIds.delete(src)
    this._l1.delete(src)
    const cache = this._resolveCacheRuntime()
    if (cache?.client?.hasRedis) {
      cache.client.delRaw(`${REDIS_CODEX_KEY_PREFIX}${src}`).catch(() => {})
    }
    if (existing) {
      const moved = { ...existing, vm_id: dst, updated_at: new Date().toISOString() }
      this._l1.set(dst, moved)
      this._mirrorRedisAsync(dst, moved)
      if (wasDirty && this.isPgAsyncMode) {
        this._dirtyIds.add(dst)
        if (wasCritical) this._pendingCriticalIds.add(dst)
        this._scheduleFlush()
      }
    }
  }

  async readRedisFallback(vmId) {
    const cache = this._resolveCacheRuntime()
    if (!cache?.client?.hasRedis || !vmId) return null
    try {
      const raw = await cache.client.getRaw(`${REDIS_CODEX_KEY_PREFIX}${vmId}`)
      if (!raw) return null
      const decoded = decodeCodexRuntimeRow(JSON.parse(raw))
      if (decoded) {
        this._stats.redis_hits += 1
        this.adoptSnapshot(new Map([[decoded.vm_id, decoded]]))
      }
      return decoded
    } catch {
      return null
    }
  }

  async refreshFromRemote() {
    if (this._closed) return 0
    if (this._refreshInFlight) {
      this._refreshQueued = true
      return this._refreshInFlight
    }
    let p = null
    p = (async () => {
      try {
        let adopted = 0
        do {
          this._refreshQueued = false
          this._stats.remote_refreshes += 1
          if (this.isPgAsyncMode) {
            const rows = await listAllCodexRuntimeAsync(this._resolvePgPool())
            adopted = this.adoptSnapshot(rows)
          } else {
            const repo = this._resolveRepo()
            if (!repo) return 0
            try {
              adopted = this.adoptSnapshot(repo.listMap())
            } catch {
              adopted = 0
            }
          }
        } while (this._refreshQueued && !this._closed)
        return adopted
      } finally {
        if (this._refreshInFlight === p) this._refreshInFlight = null
      }
    })()
    this._refreshInFlight = p
    return p
  }

  /**
   * Startup hydration & one-time additive backfill from `vms/*.json` and
   * non-secret identity fields in `vms/<id>/codex-credentials.json`.
   */
  async hydrateAndBackfill(projectRoot = '') {
    let existing = new Map()
    if (this.isPgAsyncMode) {
      existing = await listAllCodexRuntimeAsync(this._resolvePgPool())
    } else {
      const repo = this._resolveRepo()
      if (repo) {
        try {
          existing = repo.listMap()
        } catch {
          existing = new Map()
        }
      }
    }
    for (const [id, rec] of existing) {
      this._l1.set(id, rec)
    }

    const toUpsert = []
    if (projectRoot) {
      const vmsDir = path.join(projectRoot, 'vms')
      if (fs.existsSync(vmsDir)) {
        const now = Date.now()
        for (const name of listVmRecordFiles(vmsDir)) {
          let vm = null
          try {
            vm = readJsonCached(path.join(vmsDir, name))
          } catch {
            continue
          }
          if (!vm?.id || !isCodexVm(vm)) continue
          const id = String(vm.id)
          const accounts = readCodexAccounts(projectRoot, id)
          const cur = existing.get(id)
          if (!cur) {
            const built = buildCodexRuntimeFromVm(vm, { accounts, now })
            if (built) {
              const decoded = decodeCodexRuntimeRow(built)
              this._l1.set(id, decoded)
              toUpsert.push(decoded)
            }
          } else {
            // Backfill missing non-secret identity fields onto existing DB rows without touching usage/limits
            const first = accounts.length ? enrichCodexAccountIdentity(accounts[0]) : {}
            const nextEmail = cur.email || first.email || vm.codex?.email || vm.email || null
            const nextAcct = cur.chatgpt_account_id || first.chatgpt_account_id || vm.codex?.chatgpt_account_id || null
            const nextPlan = cur.chatgpt_plan_type || first.chatgpt_plan_type || vm.codex?.chatgpt_plan_type || null
            const nextSub =
              cur.subscription_active_until ||
              first.chatgpt_subscription_active_until ||
              vm.codex?.chatgpt_subscription_active_until ||
              null
            if (
              nextEmail !== cur.email ||
              nextAcct !== cur.chatgpt_account_id ||
              nextPlan !== cur.chatgpt_plan_type ||
              nextSub !== cur.subscription_active_until
            ) {
              const patched = {
                ...cur,
                email: nextEmail,
                chatgpt_account_id: nextAcct,
                chatgpt_plan_type: nextPlan,
                subscription_active_until: nextSub,
                updated_at: new Date(now).toISOString(),
              }
              this._l1.set(id, patched)
              toUpsert.push(patched)
            }
          }
        }
      }
    }

    if (toUpsert.length) {
      if (this.isPgAsyncMode) {
        await upsertCodexRuntimeBatchPgAsync(this._resolvePgPool(), toUpsert)
      } else {
        const repo = this._resolveRepo()
        if (repo) {
          try {
            repo.upsertBatch(toUpsert)
          } catch {}
        }
      }
    }

    // Warm Redis L2 for all hydrated entries (fail-open)
    for (const [id, rec] of this._l1) {
      this._mirrorRedisAsync(id, rec)
    }

    return { hydrated: existing.size, backfilled: toUpsert.length, total: this._l1.size }
  }

  async flush() {
    // IDs leave the dirty set while their batch is in flight. Explicit flushes
    // (including close) must still wait for that write to settle.
    if (this._flushInFlight) return this._flushInFlight
    if (this._flushTimer) {
      clearTimeout(this._flushTimer)
      this._flushTimer = null
    }
    if (!this._dirtyIds.size && !this._pendingRedisWrites.size) return { flushed: 0 }

    let run = null
    run = (async () => {
      let totalFlushed = 0
      let hadFlushError = false
      try {
        while (!hadFlushError && (this._dirtyIds.size > 0 || this._pendingRedisWrites.size > 0)) {
          while (this._dirtyIds.size > 0) {
            const ids = [...this._dirtyIds]
            this._dirtyIds.clear()
            const criticalIds = []
            for (const id of ids) {
              if (this._pendingCriticalIds.delete(id)) criticalIds.push(id)
            }
            const batch = []
            for (const id of ids) {
              const rec = this._l1.get(id)
              if (rec) batch.push(rec)
            }
            if (!batch.length) {
              for (const cid of criticalIds) this._broadcastCritical(cid)
              break
            }
            const t0 = performance.now()
            try {
              let count = 0
              if (this.isPgAsyncMode) {
                count = await upsertCodexRuntimeBatchPgAsync(this._resolvePgPool(), batch)
              } else {
                const repo = this._resolveRepo()
                count = repo ? repo.upsertBatch(batch) : 0
              }
              totalFlushed += count
              this._stats.flushes += 1
              this._stats.flushed_rows += count
              this._stats.last_flush_at = new Date().toISOString()
              this._stats.last_flush_ms = Math.round((performance.now() - t0) * 100) / 100
              for (const cid of criticalIds) this._broadcastCritical(cid)
            } catch (err) {
              hadFlushError = true
              this._stats.flush_errors += 1
              for (const rec of batch) this._dirtyIds.add(rec.vm_id)
              for (const cid of criticalIds) this._pendingCriticalIds.add(cid)
              const now = Date.now()
              if (now - this._lastFlushErrorLogAt >= FLUSH_ERROR_LOG_THROTTLE_MS) {
                this._lastFlushErrorLogAt = now
                console.warn('[codex-runtime-store] PG flush failed:', err?.message || err)
              }
              break
            }
          }
          if (this._pendingRedisWrites.size > 0) {
            await Promise.allSettled([...this._pendingRedisWrites])
          }
        }
        return { flushed: totalFlushed }
      } finally {
        if (this._flushInFlight === run) this._flushInFlight = null
        // A transient failure must not strand dirty rows until the next put().
        // Retry at the normal interval; _scheduleFlush also respects stop().
        if (this._dirtyIds.size) this._scheduleFlush()
      }
    })()
    this._flushInFlight = run
    return run
  }

  stop() {
    this._closed = true
    if (this._flushTimer) {
      clearTimeout(this._flushTimer)
      this._flushTimer = null
    }
    try {
      this._unsubInvalidate?.()
    } catch {}
    this._unsubInvalidate = null
    try {
      this._unsubClearer?.()
    } catch {}
    this._unsubClearer = null
  }

  async close() {
    await this.flush().catch(() => {})
    this.stop()
    if (activeCodexRuntimeStore === this) {
      activeCodexRuntimeStore = null
    }
  }

  stats() {
    return {
      engine: this.isPgAsyncMode ? 'postgres' : 'sqlite',
      entries: this._l1.size,
      dirty_count: this._dirtyIds.size,
      flush_interval_ms: this.flushIntervalMs,
      ...this._stats,
    }
  }
}
