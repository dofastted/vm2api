/**
 * Redis Live Request & Active Session Bridge (`LiveLogCache`).
 *
 * Bridges real-time in-flight request visibility with zero hot-path PostgreSQL INSERTs
 * and micro-batched Redis Pipelining (50ms window or 64-op immediate flush):
 *
 * Key layout (under cacheClient keyPrefix, default `vm2api:`):
 * - `live:req:{id}`             String JSON (TTL 300s) — in-flight request snapshot + `_live`
 * - `live:inflight`             ZSET (score = updated_at ms, member = requestId)
 * - `live:sess:conc:{session}`  String counter (INCR / atomic DECR->DEL when <=0, TTL 600s)
 * - `live:recent`               ZSET (score = completed_at ms, member = requestId, periodically trimmed to 2000)
 * - `live:recent:req:{id}`      String JSON (TTL 15s) — bridges 200ms async write-behind flush window
 *
 * High-concurrency protection (`highConcurrencyMode`):
 * - Enabled via `VM2API_HIGH_CONCURRENCY=1` or automatically when local in-flight requests >= 1000.
 * - Skips per-phase `updatePhase()` `live:req:*` Redis writes and samples homepage live/recent payloads
 *   while preserving exact session concurrency counters (`live:sess:conc:*`).
 *
 * Degrades cleanly to bounded in-process Maps when Redis is unconfigured or unavailable (Fail-Open).
 */

import crypto from 'node:crypto'

const REQ_PREFIX = 'live:req:'
const INFLIGHT_ZSET = 'live:inflight'
const SESS_CONC_PREFIX = 'live:sess:conc:'
const RECENT_ZSET = 'live:recent'
const RECENT_REQ_PREFIX = 'live:recent:req:'

const DEFAULT_REQ_TTL_MS = 300_000
const MAX_REQ_TTL_MS = 3_600_000
const DEFAULT_RECENT_TTL_MS = 15_000
const DEFAULT_RECENT_MAX_ENTRIES = 2_000
const DEFAULT_MAX_LOCAL_INFLIGHT = 15_000
const DEFAULT_SESS_CONC_TTL_SEC = 600
const DEFAULT_FLUSH_INTERVAL_MS = 50
const DEFAULT_BATCH_SIZE = 64
const DEFAULT_RECENT_TRIM_INTERVAL_MS = 5_000
const DEFAULT_LIST_CACHE_TTL_MS = 1_000
const DEFAULT_HIGH_CONCURRENCY_THRESHOLD = 1_000
const DEFAULT_HIGH_CONCURRENCY_SAMPLE_RATE = 10
const MAX_FINISHED_GUARD = 32_768
const MAX_LIST_CACHE_ENTRIES = 32
const MAX_RECENT_JEV_STATE_CHARS = 4_096

// List-view column whitelist for recent bridge payloads (omits non-view blobs
// such as `advisor_usage` and `image_usage`; `jev_state` is kept bounded below
// so recent detail views never lose JEV context before PG flush completes).
const RECENT_ENTRY_WHITELIST = [
  'id',
  'created_at',
  'ts',
  'started_at',
  'completed_at',
  'log_mode',
  'user_id',
  'owner_user_id',
  'vm_owner_user_id',
  'api_key_id',
  'api_key_kind',
  'api_key_presented',
  'group_id',
  'session_id',
  'outbound_session_id',
  'session_key',
  'inbound_device_id',
  'vm_id',
  'account_id',
  'final_account_id',
  'usage_account_id',
  'workspace',
  'via',
  'final_state',
  'attempt_count',
  'method',
  'path',
  'endpoint',
  'protocol',
  'model',
  'requested_model',
  'upstream_model',
  'model_mismatch',
  'stream',
  'has_tools',
  'service_tier',
  'upstream_service_tier',
  'speed',
  'long_context',
  'reasoning_effort',
  'actual_reasoning_effort',
  'status',
  'upstream_status',
  'upstream_400_message',
  'duration_ms',
  'first_token_ms',
  'ttft_ms',
  'first_byte_ms',
  'generation_ms',
  'stop_reason',
  'input_tokens',
  'output_tokens',
  'cache_read_tokens',
  'cache_creation_tokens',
  'cache_creation_5m_tokens',
  'cache_creation_1h_tokens',
  'web_search_requests',
  'input_cost',
  'output_cost',
  'cache_read_cost',
  'cache_creation_cost',
  'web_search_cost',
  'total_cost',
  'actual_cost',
  'rate_multiplier',
  'pricing_model',
  'price_source',
  'price_version',
  'image_model',
  'image_input_tokens',
  'image_output_tokens',
  'image_cost',
  'advisor_cost',
  'error_code',
  'error_message',
  'error_class',
  'error_label',
  'error_owner',
  'upstream_type',
  'error_details',
  'intercept',
  'user_agent',
  'ip_address',
  'ip',
  'client_ip',
]

// Atomically remove request from inflight, decrement session concurrency (DEL if <=0, idempotent via ZREM),
// and record completed summary in `live:recent`. Periodic rank/score trimming runs outside this hot script
// (every 5s / batch threshold) instead of executing ZREMRANGEBYRANK on every single request finish.
const FINISH_REQUEST_LUA = `
local inflightKey = KEYS[1]
local reqKey = KEYS[2]
local sessConcKey = KEYS[3]
local recentZsetKey = KEYS[4]
local recentReqKey = KEYS[5]

local reqId = ARGV[1]
local completedAt = tonumber(ARGV[2]) or 0
local recentJson = ARGV[3] or ''
local recentTtlMs = tonumber(ARGV[4]) or 15000
local hasSess = ARGV[5] == '1'

local removed = redis.call('ZREM', inflightKey, reqId)
redis.call('DEL', reqKey)

if hasSess and removed == 1 then
  local next = redis.call('DECR', sessConcKey)
  if next <= 0 then
    redis.call('DEL', sessConcKey)
  end
end

if recentJson ~= '' then
  redis.call('SET', recentReqKey, recentJson, 'PX', recentTtlMs)
  redis.call('ZADD', recentZsetKey, completedAt, reqId)
end

return removed
`

// Lightweight session concurrency decrement for unsampled requests in highConcurrencyMode
// (which were never inserted into live:inflight / live:req:*).
const DECR_SESSION_CONC_LUA = `
local sessConcKey = KEYS[1]
local next = redis.call('DECR', sessConcKey)
if next <= 0 then
  redis.call('DEL', sessConcKey)
  return 0
end
return next
`

const FINISH_REQUEST_SHA = crypto.createHash('sha1').update(FINISH_REQUEST_LUA).digest('hex')
const DECR_SESSION_CONC_SHA = crypto.createHash('sha1').update(DECR_SESSION_CONC_LUA).digest('hex')

function envFlagTruthy(val) {
  const s = String(val ?? '')
    .trim()
    .toLowerCase()
  return s === '1' || s === 'true' || s === 'on' || s === 'yes'
}

function resolveSessionKey(entry) {
  if (!entry || typeof entry !== 'object') return null
  const raw = entry.sessionKey || entry.session_key || entry.session_id || entry.outbound_session_id || null
  if (raw == null) return null
  const s = String(raw).trim()
  return s || null
}

function buildLivePayload(entry) {
  const live = entry._live || {}
  const startedAt = Number(entry.started_at ?? live.started_at) || Date.now()
  const attemptCount = Number(live.attempt_count ?? entry.attempt_count ?? 0) || 0
  const ttftMs = live.ttft_ms !== undefined ? live.ttft_ms : (entry.ttft_ms ?? entry.first_token_ms ?? null)
  const vmId = live.vm_id !== undefined ? live.vm_id : (entry.vm_id ?? null)
  const accountId = live.account_id !== undefined ? live.account_id : (entry.account_id ?? null)
  const activeProvider = live.active_provider !== undefined ? live.active_provider : (entry.active_provider ?? null)
  const phase = String(live.phase || entry.phase || 'routing')

  return {
    phase,
    attempt_count: attemptCount,
    started_at: startedAt,
    ttft_ms: ttftMs == null ? null : Number(ttftMs),
    vm_id: vmId == null ? null : String(vmId),
    account_id: accountId == null ? null : String(accountId),
    active_provider: activeProvider == null ? null : String(activeProvider),
  }
}

function lastActivity(entry) {
  // Redis readers can still see payloads from gateways predating updated_at.
  return Number(entry.updated_at) || Number(entry.started_at ?? entry._live?.started_at) || 0
}

function formatInflightEntry(raw, now) {
  if (!raw || typeof raw !== 'object') return null
  const live = buildLivePayload(raw)
  const startedAt = live.started_at
  const out = {
    ...raw,
    request_id: String(raw.request_id),
    started_at: startedAt,
    created_at: raw.created_at || new Date(startedAt).toISOString(),
    vm_id: live.vm_id,
    account_id: live.account_id,
    attempt_count: live.attempt_count,
    first_token_ms: live.ttft_ms,
    duration_ms: Math.max(0, now - startedAt),
    status: null,
    in_flight: true,
    _live: live,
  }
  delete out._sessionKey
  delete out._redisSampled
  delete out._stateConcFlushed
  return out
}

function formatRecentEntry(raw) {
  if (!raw || typeof raw !== 'object') return null
  const out = {
    request_id: String(raw.request_id),
    in_flight: false,
  }
  for (const key of RECENT_ENTRY_WHITELIST) {
    if (raw[key] !== undefined) out[key] = raw[key]
  }
  if (typeof raw.jev_state === 'string' && raw.jev_state.length > 0) {
    out.jev_state =
      raw.jev_state.length > MAX_RECENT_JEV_STATE_CHARS
        ? `${raw.jev_state.slice(0, MAX_RECENT_JEV_STATE_CHARS)}…[truncated]`
        : raw.jev_state
  }
  return out
}

export class LiveLogCache {
  constructor(
    cacheClient = null,
    {
      stateClient = null,
      reqTtlMs = DEFAULT_REQ_TTL_MS,
      recentTtlMs = DEFAULT_RECENT_TTL_MS,
      recentMaxEntries = DEFAULT_RECENT_MAX_ENTRIES,
      maxLocalInflight = DEFAULT_MAX_LOCAL_INFLIGHT,
      sessionConcTtlSec = DEFAULT_SESS_CONC_TTL_SEC,
      flushIntervalMs = DEFAULT_FLUSH_INTERVAL_MS,
      batchSize = DEFAULT_BATCH_SIZE,
      recentTrimIntervalMs = DEFAULT_RECENT_TRIM_INTERVAL_MS,
      listCacheTtlMs = DEFAULT_LIST_CACHE_TTL_MS,
      readPruneIntervalMs = DEFAULT_RECENT_TRIM_INTERVAL_MS,
      highConcurrencyMode = null,
      highConcurrencyThreshold = DEFAULT_HIGH_CONCURRENCY_THRESHOLD,
      highConcurrencySampleRate = DEFAULT_HIGH_CONCURRENCY_SAMPLE_RATE,
    } = {},
  ) {
    this.cache = cacheClient
    this.stateCache = stateClient || cacheClient
    this.reqTtlMs = Math.min(MAX_REQ_TTL_MS, Math.max(5_000, Number(reqTtlMs) || DEFAULT_REQ_TTL_MS))
    this.recentTtlMs = Math.max(1_000, Number(recentTtlMs) || DEFAULT_RECENT_TTL_MS)
    this.recentMaxEntries = Math.max(10, Number(recentMaxEntries) || DEFAULT_RECENT_MAX_ENTRIES)
    this.maxLocalInflight = Math.max(64, Number(maxLocalInflight) || DEFAULT_MAX_LOCAL_INFLIGHT)
    this.sessionConcTtlSec = Math.max(30, Number(sessionConcTtlSec) || DEFAULT_SESS_CONC_TTL_SEC)
    this.flushIntervalMs = Math.max(5, Math.min(5_000, Number(flushIntervalMs) || DEFAULT_FLUSH_INTERVAL_MS))
    this.batchSize = Math.max(1, Math.min(4_096, Math.trunc(Number(batchSize) || DEFAULT_BATCH_SIZE)))
    this.recentTrimIntervalMs = Math.max(100, Number(recentTrimIntervalMs) || DEFAULT_RECENT_TRIM_INTERVAL_MS)
    this.listCacheTtlMs = Math.max(
      0,
      Number.isFinite(Number(listCacheTtlMs)) ? Number(listCacheTtlMs) : DEFAULT_LIST_CACHE_TTL_MS,
    )
    this.readPruneIntervalMs = Math.max(
      100,
      Number.isFinite(Number(readPruneIntervalMs)) ? Number(readPruneIntervalMs) : DEFAULT_RECENT_TRIM_INTERVAL_MS,
    )
    this._forcedHighConcurrency = typeof highConcurrencyMode === 'boolean' ? highConcurrencyMode : null
    this.highConcurrencyThreshold = Math.max(
      1,
      Math.trunc(Number(highConcurrencyThreshold) || DEFAULT_HIGH_CONCURRENCY_THRESHOLD),
    )
    this.highConcurrencySampleRate = Math.max(
      1,
      Math.trunc(Number(highConcurrencySampleRate) || DEFAULT_HIGH_CONCURRENCY_SAMPLE_RATE),
    )

    /** In-flight requests started by this process (also serves as bounded local fallback). */
    this._localInflight = new Map() // requestId -> normalized entry
    this._lastInflightUpdate = -Infinity
    this._inflightOrderDirty = false
    /** Completed recent requests for fallback when Redis is unavailable. */
    this._localRecent = new Map() // requestId -> { entry, completedAt }
    /** Local session concurrency counts for fallback. */
    this._localSessionConc = new Map() // sessionKey -> count

    /** Micro-batch Redis pipeline state (coalesced per requestId within 50ms / 64-op window). */
    this._pendingOps = new Map() // requestId -> op descriptor
    this._flushTimer = null
    this._activeFlushPromises = new Set()
    this._finishedGuard = new Set() // recently finished requestIds to block stale writes

    /** Short single-flight + ~1s result reuse cache for `listLiveAndRecent` Redis reads. */
    this._listCache = new Map() // cacheKey -> { at, inflightItems, recentItems }
    this._listInflight = new Map() // cacheKey -> Promise<{ inflightItems, recentItems }>
    this._lastReadPruneAt = 0

    /** Periodic `live:recent` trimming state (avoids ZREMRANGEBYRANK on every finishRequest). */
    this._lastRecentTrimAt = 0
    this._recentWritesSinceTrim = 0
    this._sampleCounter = 0

    this._stats = {
      batchesFlushed: 0,
      pipelinedOps: 0,
      skippedPhaseWrites: 0,
      sampledOutStarts: 0,
      periodicTrims: 0,
    }
  }

  /**
   * True when `VM2API_HIGH_CONCURRENCY=1` is set, explicitly enabled in options,
   * or in-flight local requests exceed `highConcurrencyThreshold` (default 1000).
   */
  get highConcurrencyMode() {
    return this.isHighConcurrencyMode()
  }

  isHighConcurrencyMode() {
    if (this._forcedHighConcurrency !== null) return this._forcedHighConcurrency
    if (envFlagTruthy(process.env.VM2API_HIGH_CONCURRENCY)) return true
    return this._localInflight.size >= this.highConcurrencyThreshold
  }

  stats() {
    return {
      pendingOps: this._pendingOps.size,
      localInflight: this._localInflight.size,
      localRecent: this._localRecent.size,
      highConcurrencyMode: this.isHighConcurrencyMode(),
      batchesFlushed: this._stats.batchesFlushed,
      pipelinedOps: this._stats.pipelinedOps,
      skippedPhaseWrites: this._stats.skippedPhaseWrites,
      sampledOutStarts: this._stats.sampledOutStarts,
      periodicTrims: this._stats.periodicTrims,
    }
  }

  _rememberFinished(requestId) {
    this._finishedGuard.add(requestId)
    if (this._finishedGuard.size > MAX_FINISHED_GUARD) {
      const oldest = this._finishedGuard.values().next().value
      if (oldest !== undefined) this._finishedGuard.delete(oldest)
    }
  }

  _trackInflight(id, entry) {
    const updated = lastActivity(entry)
    if (updated < this._lastInflightUpdate) this._inflightOrderDirty = true
    else this._lastInflightUpdate = updated
    // Reinsert on heartbeat to preserve the expiry-ordered fast path.
    this._localInflight.delete(id)
    this._localInflight.set(id, entry)
  }

  _pruneLocalInflight(maxAgeMs = this.reqTtlMs, now = Date.now()) {
    const cutoff = now - maxAgeMs
    if (!this._inflightOrderDirty) {
      // Map insertion order follows monotonic `updated_at`, so break on the first
      // non-expired entry: O(expired).
      for (const [id, entry] of this._localInflight) {
        if (lastActivity(entry) >= cutoff) break
        this._localInflight.delete(id)
        if (entry._sessionKey) this._decrLocalSessionConc(entry._sessionKey)
      }
    } else {
      // Out-of-order updates or wall-clock step-back detected: scan full Map
      // so expired entries behind fresher ones are never stranded, and reset the
      // dirty flag once remaining entries are monotonic again.
      let prevUpdated = -Infinity
      let stillDirty = false
      for (const [id, entry] of this._localInflight) {
        const updated = lastActivity(entry)
        if (updated < cutoff) {
          this._localInflight.delete(id)
          if (entry._sessionKey) this._decrLocalSessionConc(entry._sessionKey)
          continue
        }
        if (updated < prevUpdated) stillDirty = true
        else prevUpdated = updated
      }
      this._inflightOrderDirty = stillDirty
      this._lastInflightUpdate = prevUpdated
    }
    while (this._localInflight.size > this.maxLocalInflight) {
      const oldest = this._localInflight.keys().next().value
      if (oldest === undefined) break
      const evicted = this._localInflight.get(oldest)
      this._localInflight.delete(oldest)
      if (evicted?._sessionKey) this._decrLocalSessionConc(evicted._sessionKey)
    }
    if (this._localInflight.size === 0) {
      this._inflightOrderDirty = false
      this._lastInflightUpdate = -Infinity
    }
  }

  _pruneLocalRecent(now = Date.now()) {
    const cutoff = now - this.recentTtlMs
    for (const [id, item] of this._localRecent) {
      if (item.completedAt < cutoff) this._localRecent.delete(id)
    }
    while (this._localRecent.size > this.recentMaxEntries) {
      const oldest = this._localRecent.keys().next().value
      if (oldest === undefined) break
      this._localRecent.delete(oldest)
    }
  }

  _decrLocalSessionConc(sessionKey) {
    if (!sessionKey) return
    const next = (this._localSessionConc.get(sessionKey) || 0) - 1
    if (next <= 0) this._localSessionConc.delete(sessionKey)
    else this._localSessionConc.set(sessionKey, next)
  }

  _storeLocalRecent(requestId, entry, completedAt) {
    this._localRecent.delete(requestId)
    this._localRecent.set(requestId, { entry, completedAt })
    this._pruneLocalRecent(completedAt)
  }

  _clearFlushTimer() {
    if (this._flushTimer) {
      clearTimeout(this._flushTimer)
      this._flushTimer = null
    }
  }

  _isSplitRedis() {
    return Boolean(this.stateCache && this.cache && this.stateCache !== this.cache)
  }

  _hasAnyRedis() {
    return Boolean(this.cache?.hasRedis || this.stateCache?.hasRedis)
  }

  _scheduleMicroBatchFlush() {
    if (!this._hasAnyRedis() || this._pendingOps.size === 0) return
    if (this._pendingOps.size >= this.batchSize) {
      this._clearFlushTimer()
      this._dispatchPendingBatch()
      return
    }
    if (!this._flushTimer) {
      this._flushTimer = setTimeout(() => {
        this._flushTimer = null
        this._dispatchPendingBatch()
      }, this.flushIntervalMs)
      this._flushTimer.unref?.()
    }
  }

  _dispatchPendingBatch() {
    if (this._pendingOps.size === 0) return null
    const ops = [...this._pendingOps.values()]
    this._pendingOps.clear()
    this._clearFlushTimer()

    if (!this._hasAnyRedis()) return null

    const flushPromise = this._executePipelineBatch(ops).finally(() => {
      this._activeFlushPromises.delete(flushPromise)
    })
    this._activeFlushPromises.add(flushPromise)
    return flushPromise
  }

  async _execStateSessionOps(startEntries, decrSessionKeys) {
    if (!this.stateCache?.hasRedis || (!startEntries.length && !decrSessionKeys.length)) return 0
    const stateRedis = this.stateCache.redis
    const deferredDecrs = []
    let queued = 0
    for (const item of startEntries) {
      item.entry._stateConcFlushed = true
    }
    try {
      const pipe = stateRedis.pipeline()
      const pipeSupportsEvalSha = typeof pipe.evalsha === 'function'
      const pipeSupportsEval = typeof pipe.eval === 'function'
      const evalShaOps = []

      for (const item of startEntries) {
        const concKey = this.stateCache.redisKey(`${SESS_CONC_PREFIX}${item.sessionKey}`)
        pipe.incr(concKey)
        pipe.expire(concKey, this.sessionConcTtlSec)
        queued += 2
      }
      for (const sessionKey of decrSessionKeys) {
        const concLogical = `${SESS_CONC_PREFIX}${sessionKey}`
        const concKey = this.stateCache.redisKey(concLogical)
        if (pipeSupportsEvalSha) {
          pipe.evalsha(DECR_SESSION_CONC_SHA, 1, concKey)
          evalShaOps.push({ cmdIndex: queued, logicalKey: concLogical })
          queued += 1
        } else if (pipeSupportsEval) {
          pipe.eval(DECR_SESSION_CONC_LUA, 1, concKey)
          queued += 1
        } else {
          deferredDecrs.push(concLogical)
        }
      }

      if (queued > 0) {
        const results = await pipe.exec()
        if (evalShaOps.length > 0 && Array.isArray(results)) {
          for (const item of evalShaOps) {
            const [err] = results[item.cmdIndex] || []
            if (err && /NOSCRIPT/i.test(String(err?.message || err))) {
              await this.stateCache.evalLua(DECR_SESSION_CONC_LUA, [item.logicalKey], [])
            }
          }
        }
      }
      for (const logicalKey of deferredDecrs) {
        await this.stateCache.evalLua(DECR_SESSION_CONC_LUA, [logicalKey], [])
      }
      return queued + deferredDecrs.length
    } catch {
      for (const item of startEntries) {
        const liveEntry = this._localInflight.get(item.id)
        if (liveEntry === item.entry) liveEntry._stateConcFlushed = false
      }
      if (typeof this.stateCache._recordRedisFailure === 'function') this.stateCache._recordRedisFailure()
      else this.stateCache.l2Errors += 1
      return 0
    }
  }

  async _executeSplitPipelineBatch(ops) {
    const now = Date.now()
    const stateStartEntries = []
    const stateDecrImmediate = []

    for (const op of ops) {
      if (op.kind === 'start') {
        const current = this._localInflight.get(op.id)
        if (!current || this._finishedGuard.has(op.id)) continue
        if (op.sessionKey) {
          stateStartEntries.push({ id: op.id, sessionKey: op.sessionKey, entry: current })
        }
      } else if (op.kind === 'finish' && op.sessionKey) {
        if (op.stateConcFlushed && !op.alreadyFinished) {
          stateDecrImmediate.push(op.sessionKey)
        }
      }
    }

    const runCache = async () => {
      if (!this.cache?.hasRedis) return { queued: 0, extraDecrs: [] }
      const redis = this.cache.redis
      const inflightKey = this.cache.redisKey(INFLIGHT_ZSET)
      const recentZsetKey = this.cache.redisKey(RECENT_ZSET)
      const dummySessLogical = `${SESS_CONC_PREFIX}__none__`
      const dummySessKey = this.cache.redisKey(dummySessLogical)

      let hasInflightWrite = false
      let recentWritesInBatch = 0
      const deferredLuaFinishes = []
      const extraDecrs = []

      try {
        const pipe = redis.pipeline()
        const pipeSupportsEvalSha = typeof pipe.evalsha === 'function'
        const pipeSupportsEval = typeof pipe.eval === 'function'
        const evalShaOps = []
        const crossInstanceChecks = []
        let queuedCommands = 0

        for (const op of ops) {
          if (op.kind === 'start') {
            const current = this._localInflight.get(op.id)
            if (!current || this._finishedGuard.has(op.id) || !op.sampled) continue
            const reqKey = this.cache.redisKey(`${REQ_PREFIX}${op.id}`)
            const serialized = JSON.stringify(formatInflightEntry(current, op.startedAt))
            pipe.set(reqKey, serialized, 'PX', this.reqTtlMs)
            pipe.zadd(inflightKey, lastActivity(current), op.id)
            hasInflightWrite = true
            queuedCommands += 2
          } else if (op.kind === 'phase') {
            if (this._finishedGuard.has(op.id)) continue
            const current = this._localInflight.get(op.id)
            if (!current || current._redisSampled === false) continue
            const reqKey = this.cache.redisKey(`${REQ_PREFIX}${op.id}`)
            const payload = JSON.stringify(formatInflightEntry(current, now))
            pipe.set(reqKey, payload, 'PX', this.reqTtlMs)
            pipe.zadd(inflightKey, lastActivity(current), op.id)
            hasInflightWrite = true
            queuedCommands += 2
          } else if (op.kind === 'finish_unflushed') {
            if (op.sampled && op.recentEntry) {
              const recentReqKey = this.cache.redisKey(`${RECENT_REQ_PREFIX}${op.id}`)
              pipe.set(recentReqKey, JSON.stringify(op.recentEntry), 'PX', this.recentTtlMs)
              pipe.zadd(recentZsetKey, op.completedAt, op.id)
              recentWritesInBatch += 1
              queuedCommands += 2
            }
          } else if (op.kind === 'finish' && op.sampled !== false) {
            const recentJson = op.recentEntry ? JSON.stringify(op.recentEntry) : ''
            const keys = [
              inflightKey,
              this.cache.redisKey(`${REQ_PREFIX}${op.id}`),
              dummySessKey,
              recentZsetKey,
              this.cache.redisKey(`${RECENT_REQ_PREFIX}${op.id}`),
            ]
            // Pass hasSess='0' so redis-cache never creates or mutates live:sess:conc:* keys.
            const args = [op.id, String(op.completedAt), recentJson, String(this.recentTtlMs), '0']
            const logicalKeys = [
              INFLIGHT_ZSET,
              `${REQ_PREFIX}${op.id}`,
              dummySessLogical,
              RECENT_ZSET,
              `${RECENT_REQ_PREFIX}${op.id}`,
            ]
            const needsCrossCheck = Boolean(op.sessionKey && !op.stateConcFlushed && !op.alreadyFinished)
            if (recentJson) recentWritesInBatch += 1
            if (pipeSupportsEvalSha) {
              pipe.evalsha(FINISH_REQUEST_SHA, 5, ...keys, ...args)
              evalShaOps.push({
                cmdIndex: queuedCommands,
                script: FINISH_REQUEST_LUA,
                logicalKeys,
                args,
                crossSessionKey: needsCrossCheck ? op.sessionKey : null,
              })
              if (needsCrossCheck) crossInstanceChecks.push({ cmdIndex: queuedCommands, sessionKey: op.sessionKey })
              queuedCommands += 1
            } else if (pipeSupportsEval) {
              pipe.eval(FINISH_REQUEST_LUA, 5, ...keys, ...args)
              if (needsCrossCheck) crossInstanceChecks.push({ cmdIndex: queuedCommands, sessionKey: op.sessionKey })
              queuedCommands += 1
            } else {
              deferredLuaFinishes.push({
                logicalKeys,
                args,
                crossSessionKey: needsCrossCheck ? op.sessionKey : null,
              })
            }
          }
        }

        if (hasInflightWrite) {
          pipe.pexpire(inflightKey, this.reqTtlMs * 2)
          queuedCommands += 1
        }

        if (recentWritesInBatch > 0) {
          this._recentWritesSinceTrim += recentWritesInBatch
          const trimDue =
            this._lastRecentTrimAt === 0 ||
            now - this._lastRecentTrimAt >= this.recentTrimIntervalMs ||
            this._recentWritesSinceTrim >= this.recentMaxEntries
          if (trimDue) {
            this._lastRecentTrimAt = now
            this._recentWritesSinceTrim = 0
            pipe.zremrangebyscore(recentZsetKey, '-inf', now - this.recentTtlMs)
            pipe.zremrangebyrank(recentZsetKey, 0, -(this.recentMaxEntries + 1))
            pipe.pexpire(recentZsetKey, this.recentTtlMs * 2)
            this._stats.periodicTrims += 1
            queuedCommands += 3
          }
        }

        const retriedIndices = new Set()
        if (queuedCommands > 0) {
          const results = await pipe.exec()
          if (evalShaOps.length > 0 && Array.isArray(results)) {
            for (const item of evalShaOps) {
              const [err] = results[item.cmdIndex] || []
              if (err && /NOSCRIPT/i.test(String(err?.message || err))) {
                retriedIndices.add(item.cmdIndex)
                const removed = await this.cache.evalLua(item.script, item.logicalKeys, item.args)
                if (item.crossSessionKey && Number(removed) === 1) {
                  extraDecrs.push(item.crossSessionKey)
                }
              }
            }
          }
          if (crossInstanceChecks.length > 0 && Array.isArray(results)) {
            for (const chk of crossInstanceChecks) {
              if (retriedIndices.has(chk.cmdIndex)) continue
              const [err, removed] = results[chk.cmdIndex] || []
              if (!err && Number(removed) === 1) {
                extraDecrs.push(chk.sessionKey)
              }
            }
          }
        }

        for (const item of deferredLuaFinishes) {
          const removed = await this.cache.evalLua(FINISH_REQUEST_LUA, item.logicalKeys, item.args)
          if (item.crossSessionKey && Number(removed) === 1) {
            extraDecrs.push(item.crossSessionKey)
          }
        }
        return { queued: queuedCommands + deferredLuaFinishes.length, extraDecrs }
      } catch {
        if (typeof this.cache._recordRedisFailure === 'function') this.cache._recordRedisFailure()
        else this.cache.l2Errors += 1
        return { queued: 0, extraDecrs: [] }
      }
    }

    const [cacheRes, stateQueued] = await Promise.all([
      runCache(),
      this._execStateSessionOps(stateStartEntries, stateDecrImmediate),
    ])
    let extraQueued = 0
    if (cacheRes.extraDecrs.length > 0 && this.stateCache?.hasRedis) {
      extraQueued = await this._execStateSessionOps([], cacheRes.extraDecrs)
    }
    if (cacheRes.queued > 0 || stateQueued > 0 || extraQueued > 0) {
      this._stats.batchesFlushed += 1
      this._stats.pipelinedOps += ops.length
    }
  }

  async _executePipelineBatch(ops) {
    if (!ops.length || !this._hasAnyRedis()) return
    if (this._isSplitRedis()) {
      await this._executeSplitPipelineBatch(ops)
      return
    }
    if (!this.cache?.hasRedis) return
    const now = Date.now()
    const redis = this.cache.redis
    const inflightKey = this.cache.redisKey(INFLIGHT_ZSET)
    const recentZsetKey = this.cache.redisKey(RECENT_ZSET)

    let hasInflightWrite = false
    let recentWritesInBatch = 0
    const deferredLuaFinishes = []
    const deferredSessDecrs = []

    try {
      const pipe = redis.pipeline()
      const pipeSupportsEvalSha = typeof pipe.evalsha === 'function'
      const pipeSupportsEval = typeof pipe.eval === 'function'
      const evalShaOps = []
      let queuedCommands = 0

      for (const op of ops) {
        if (op.kind === 'start') {
          const current = this._localInflight.get(op.id)
          if (!current || this._finishedGuard.has(op.id)) continue

          if (op.sampled) {
            const reqKey = this.cache.redisKey(`${REQ_PREFIX}${op.id}`)
            const serialized = JSON.stringify(formatInflightEntry(current, op.startedAt))
            pipe.set(reqKey, serialized, 'PX', this.reqTtlMs)
            pipe.zadd(inflightKey, lastActivity(current), op.id)
            hasInflightWrite = true
            queuedCommands += 2
          }

          if (op.sessionKey) {
            const concKey = this.cache.redisKey(`${SESS_CONC_PREFIX}${op.sessionKey}`)
            pipe.incr(concKey)
            pipe.expire(concKey, this.sessionConcTtlSec)
            queuedCommands += 2
          }
        } else if (op.kind === 'phase') {
          if (this._finishedGuard.has(op.id)) continue
          const current = this._localInflight.get(op.id)
          if (!current || current._redisSampled === false) continue

          const reqKey = this.cache.redisKey(`${REQ_PREFIX}${op.id}`)
          const payload = JSON.stringify(formatInflightEntry(current, now))
          pipe.set(reqKey, payload, 'PX', this.reqTtlMs)
          pipe.zadd(inflightKey, lastActivity(current), op.id)
          hasInflightWrite = true
          queuedCommands += 2
        } else if (op.kind === 'finish_unflushed') {
          // Request started and finished within the same 50ms micro-batch: skip
          // inflight ZADD/ZREM & sess INCR/DECR churn; only persist recent bridge.
          if (op.sampled && op.recentEntry) {
            const recentReqKey = this.cache.redisKey(`${RECENT_REQ_PREFIX}${op.id}`)
            pipe.set(recentReqKey, JSON.stringify(op.recentEntry), 'PX', this.recentTtlMs)
            pipe.zadd(recentZsetKey, op.completedAt, op.id)
            recentWritesInBatch += 1
            queuedCommands += 2
          }
        } else if (op.kind === 'finish') {
          if (op.sampled === false) {
            // Unsampled in highConcurrencyMode: never inserted into live:inflight / live:req:*,
            // only atomically decrement session concurrency counter when present.
            if (op.sessionKey) {
              const concLogical = `${SESS_CONC_PREFIX}${op.sessionKey}`
              const concKey = this.cache.redisKey(concLogical)
              if (pipeSupportsEvalSha) {
                pipe.evalsha(DECR_SESSION_CONC_SHA, 1, concKey)
                evalShaOps.push({
                  cmdIndex: queuedCommands,
                  script: DECR_SESSION_CONC_LUA,
                  logicalKeys: [concLogical],
                  args: [],
                })
                queuedCommands += 1
              } else if (pipeSupportsEval) {
                pipe.eval(DECR_SESSION_CONC_LUA, 1, concKey)
                queuedCommands += 1
              } else {
                deferredSessDecrs.push(concLogical)
              }
            }
          } else {
            const recentJson = op.recentEntry ? JSON.stringify(op.recentEntry) : ''
            const sessConcLogical = op.sessionKey
              ? `${SESS_CONC_PREFIX}${op.sessionKey}`
              : `${SESS_CONC_PREFIX}__none__`
            const keys = [
              inflightKey,
              this.cache.redisKey(`${REQ_PREFIX}${op.id}`),
              this.cache.redisKey(sessConcLogical),
              recentZsetKey,
              this.cache.redisKey(`${RECENT_REQ_PREFIX}${op.id}`),
            ]
            const args = [
              op.id,
              String(op.completedAt),
              recentJson,
              String(this.recentTtlMs),
              op.sessionKey ? '1' : '0',
            ]
            const logicalKeys = [
              INFLIGHT_ZSET,
              `${REQ_PREFIX}${op.id}`,
              sessConcLogical,
              RECENT_ZSET,
              `${RECENT_REQ_PREFIX}${op.id}`,
            ]
            if (recentJson) recentWritesInBatch += 1
            if (pipeSupportsEvalSha) {
              pipe.evalsha(FINISH_REQUEST_SHA, 5, ...keys, ...args)
              evalShaOps.push({
                cmdIndex: queuedCommands,
                script: FINISH_REQUEST_LUA,
                logicalKeys,
                args,
              })
              queuedCommands += 1
            } else if (pipeSupportsEval) {
              pipe.eval(FINISH_REQUEST_LUA, 5, ...keys, ...args)
              queuedCommands += 1
            } else {
              deferredLuaFinishes.push({
                logicalKeys,
                args,
              })
            }
          }
        }
      }

      if (hasInflightWrite) {
        pipe.pexpire(inflightKey, this.reqTtlMs * 2)
        queuedCommands += 1
      }

      if (recentWritesInBatch > 0) {
        this._recentWritesSinceTrim += recentWritesInBatch
        const trimDue =
          this._lastRecentTrimAt === 0 ||
          now - this._lastRecentTrimAt >= this.recentTrimIntervalMs ||
          this._recentWritesSinceTrim >= this.recentMaxEntries
        if (trimDue) {
          this._lastRecentTrimAt = now
          this._recentWritesSinceTrim = 0
          pipe.zremrangebyscore(recentZsetKey, '-inf', now - this.recentTtlMs)
          pipe.zremrangebyrank(recentZsetKey, 0, -(this.recentMaxEntries + 1))
          pipe.pexpire(recentZsetKey, this.recentTtlMs * 2)
          this._stats.periodicTrims += 1
          queuedCommands += 3
        }
      }

      if (queuedCommands > 0) {
        const results = await pipe.exec()
        this._stats.batchesFlushed += 1
        this._stats.pipelinedOps += ops.length
        if (evalShaOps.length > 0 && Array.isArray(results)) {
          for (const item of evalShaOps) {
            const [err] = results[item.cmdIndex] || []
            if (err && /NOSCRIPT/i.test(String(err?.message || err))) {
              await this.cache.evalLua(item.script, item.logicalKeys, item.args)
            }
          }
        }
      }

      for (const item of deferredLuaFinishes) {
        await this.cache.evalLua(FINISH_REQUEST_LUA, item.logicalKeys, item.args)
      }
      for (const sessKey of deferredSessDecrs) {
        await this.cache.evalLua(DECR_SESSION_CONC_LUA, [sessKey], [])
      }
    } catch {
      if (typeof this.cache._recordRedisFailure === 'function') this.cache._recordRedisFailure()
      else this.cache.l2Errors += 1
    }
  }

  /**
   * Register a newly started in-flight request.
   * Updates local state synchronously and enqueues into the 50ms / 64-op Redis micro-batch pipeline.
   */
  async startRequest(requestId, entry = {}) {
    if (!requestId) return false
    const id = String(requestId)
    this._finishedGuard.delete(id)

    const now = Date.now()
    const startedAt = Number(entry.started_at ?? entry.t0) || now
    const sessionKey = resolveSessionKey(entry)

    const live = buildLivePayload({
      ...entry,
      started_at: startedAt,
      phase: entry.phase || 'routing',
      attempt_count: entry.attempt_count ?? 0,
    })

    const highConc = this.isHighConcurrencyMode()
    let sampled = true
    if (highConc) {
      this._sampleCounter += 1
      sampled = this.highConcurrencySampleRate <= 1 || this._sampleCounter % this.highConcurrencySampleRate === 1
      if (!sampled) this._stats.sampledOutStarts += 1
    }

    const stored = {
      ...entry,
      request_id: id,
      user_id: entry.user_id ?? null,
      owner_user_id: entry.owner_user_id ?? null,
      vm_owner_user_id: entry.vm_owner_user_id ?? null,
      api_key_id: entry.api_key_id ?? null,
      started_at: startedAt,
      updated_at: Math.min(now, Number(entry.updated_at) || startedAt),
      created_at: entry.created_at || new Date(startedAt).toISOString(),
      vm_id: live.vm_id,
      account_id: live.account_id,
      attempt_count: live.attempt_count,
      ttft_ms: live.ttft_ms,
      active_provider: live.active_provider,
      phase: live.phase,
      in_flight: true,
      _live: live,
      _sessionKey: sessionKey,
      _redisSampled: sampled,
      _stateConcFlushed: false,
    }

    // Track locally (used for coalescing + Fail-Open fallback)
    const existedLocally = this._localInflight.has(id)
    this._trackInflight(id, stored)
    if (sessionKey && !existedLocally) {
      this._localSessionConc.set(sessionKey, (this._localSessionConc.get(sessionKey) || 0) + 1)
    }
    this._pruneLocalInflight(this.reqTtlMs, now)

    if ((this.cache?.hasRedis && sampled) || (this.stateCache?.hasRedis && sessionKey)) {
      this._pendingOps.set(id, {
        kind: 'start',
        id,
        startedAt,
        now,
        sessionKey,
        sampled,
      })
      this._scheduleMicroBatchFlush()
    }

    return true
  }

  /**
   * Non-blocking phase/attempt/TTFT update coalesced into the 50ms micro-batch pipeline.
   * Automatically skips `live:req:*` Redis writes when `highConcurrencyMode` is active.
   */
  updatePhase(requestId, patch = {}, heartbeat = false) {
    if (!requestId || !patch || typeof patch !== 'object') return
    const id = String(requestId)
    if (this._finishedGuard.has(id)) return

    const existing = this._localInflight.get(id)
    if (!existing) return

    // Merge top-level metadata and _live fields
    const nextLive = {
      ...existing._live,
      ...(patch.phase !== undefined ? { phase: String(patch.phase) } : {}),
      ...(patch.attempt_count !== undefined ? { attempt_count: Number(patch.attempt_count) || 0 } : {}),
      ...(patch.ttft_ms !== undefined
        ? { ttft_ms: patch.ttft_ms == null ? null : Number(patch.ttft_ms) }
        : patch.first_token_ms !== undefined
          ? { ttft_ms: patch.first_token_ms == null ? null : Number(patch.first_token_ms) }
          : {}),
      ...(patch.vm_id !== undefined ? { vm_id: patch.vm_id == null ? null : String(patch.vm_id) } : {}),
      ...(patch.account_id !== undefined
        ? { account_id: patch.account_id == null ? null : String(patch.account_id) }
        : {}),
      ...(patch.active_provider !== undefined
        ? { active_provider: patch.active_provider == null ? null : String(patch.active_provider) }
        : {}),
    }

    const next = {
      ...existing,
      ...patch,
      request_id: id,
      user_id: patch.user_id !== undefined ? patch.user_id : (existing.user_id ?? null),
      owner_user_id: patch.owner_user_id !== undefined ? patch.owner_user_id : (existing.owner_user_id ?? null),
      vm_owner_user_id:
        patch.vm_owner_user_id !== undefined ? patch.vm_owner_user_id : (existing.vm_owner_user_id ?? null),
      api_key_id: patch.api_key_id !== undefined ? patch.api_key_id : (existing.api_key_id ?? null),
      started_at: existing.started_at,
      updated_at: Date.now(),
      vm_id: nextLive.vm_id,
      account_id: nextLive.account_id,
      attempt_count: nextLive.attempt_count,
      ttft_ms: nextLive.ttft_ms,
      active_provider: nextLive.active_provider,
      phase: nextLive.phase,
      in_flight: true,
      _live: nextLive,
      _sessionKey: existing._sessionKey,
      _redisSampled: existing._redisSampled,
      _stateConcFlushed: existing._stateConcFlushed,
    }
    this._trackInflight(id, next)

    if (!this.cache?.hasRedis) return
    if ((!heartbeat && this.isHighConcurrencyMode()) || existing._redisSampled === false) {
      this._stats.skippedPhaseWrites += 1
      return
    }

    // If a start or phase op for this requestId is already queued in the current
    // micro-batch, the flush reads the latest `_localInflight.get(id)` automatically.
    const queued = this._pendingOps.get(id)
    if (queued) return

    this._pendingOps.set(id, { kind: 'phase', id })
    this._scheduleMicroBatchFlush()
  }

  /**
   * Mark a request finished:
   * - Updates local inflight/session/recent maps immediately
   * - Coalesces into the 50ms / 64-op Redis micro-batch pipeline (canceling inflight
   *   churn when start+finish land in the same window; periodic `live:recent` trimming
   *   runs every 5s instead of per-finish ZREMRANGEBYRANK)
   */
  async finishRequest(requestId, completedSummary = null) {
    if (!requestId) return false
    const id = String(requestId)
    const alreadyFinished = this._finishedGuard.has(id)
    this._rememberFinished(id)

    const prev = this._localInflight.get(id) || null
    if (prev) {
      this._localInflight.delete(id)
      if (prev._sessionKey) this._decrLocalSessionConc(prev._sessionKey)
    }

    const now = Date.now()
    const sessionKey = prev?._sessionKey || resolveSessionKey(completedSummary)
    const sampled = prev ? prev._redisSampled !== false : true
    let recentEntry = null
    if (completedSummary && typeof completedSummary === 'object') {
      const completedAt = Number(completedSummary.completed_at) || now
      recentEntry = formatRecentEntry({
        ...(prev || {}),
        ...completedSummary,
        request_id: id,
        user_id: completedSummary.user_id ?? prev?.user_id ?? null,
        owner_user_id: completedSummary.owner_user_id ?? prev?.owner_user_id ?? null,
        vm_owner_user_id: completedSummary.vm_owner_user_id ?? prev?.vm_owner_user_id ?? null,
        api_key_id: completedSummary.api_key_id ?? prev?.api_key_id ?? null,
        started_at: prev?.started_at ?? completedSummary.started_at ?? completedAt,
        completed_at: completedAt,
        created_at: completedSummary.created_at || new Date(completedAt).toISOString(),
      })
      // Always maintain bounded local recent buffer for immediate Fail-Open resilience.
      this._storeLocalRecent(id, recentEntry, completedAt)
    }

    if (this._hasAnyRedis()) {
      const completedAt = recentEntry?.completed_at || now
      const prevPending = this._pendingOps.get(id)
      if (prevPending?.kind === 'start') {
        // Start was not flushed to Redis yet: collapse start+finish to eliminate
        // live:inflight and sess:conc INCR/DECR round-trips completely.
        if (prevPending.sampled && recentEntry && this.cache?.hasRedis) {
          this._pendingOps.set(id, {
            kind: 'finish_unflushed',
            id,
            completedAt,
            recentEntry,
            sessionKey,
            sampled: prevPending.sampled,
          })
          this._scheduleMicroBatchFlush()
        } else {
          this._pendingOps.delete(id)
        }
      } else if (sampled === false && alreadyFinished) {
        // Idempotent guard for duplicate finish on unsampled high-concurrency request.
      } else {
        const inheritedStateConc = prevPending?.kind === 'finish' && prevPending.stateConcFlushed === true
        const effectiveAlreadyFinished = prevPending?.kind === 'finish' ? prevPending.alreadyFinished : alreadyFinished
        const effectiveSessionKey = sessionKey || (prevPending?.kind === 'finish' ? prevPending.sessionKey : null)
        this._pendingOps.set(id, {
          kind: 'finish',
          id,
          completedAt,
          recentEntry: sampled ? recentEntry : null,
          sessionKey: effectiveSessionKey,
          sampled,
          stateConcFlushed: Boolean(prev?._stateConcFlushed || inheritedStateConc),
          alreadyFinished: effectiveAlreadyFinished,
        })
        this._scheduleMicroBatchFlush()
      }
    }

    return true
  }

  /**
   * Synchronously drain all queued micro-batch Redis operations and await all
   * in-flight pipeline flushes (guarantees determinism for tests & graceful shutdown).
   */
  async flushPending() {
    this._clearFlushTimer()
    for (;;) {
      if (this._pendingOps.size > 0) {
        this._dispatchPendingBatch()
      }
      if (this._activeFlushPromises.size > 0) {
        await Promise.allSettled([...this._activeFlushPromises])
        continue
      }
      if (this._pendingOps.size === 0) break
    }
    this._listCache.clear()
  }

  async _fetchRedisLiveAndRecent(fetchCap, ageLimit, includeRecent, now) {
    try {
      const inflightKey = this.cache.redisKey(INFLIGHT_ZSET)
      const recentKey = this.cache.redisKey(RECENT_ZSET)
      const inflightCutoff = now - ageLimit
      const recentCutoff = now - this.recentTtlMs
      const shouldPrune =
        this._lastReadPruneAt === 0 ||
        now < this._lastReadPruneAt ||
        now - this._lastReadPruneAt >= this.readPruneIntervalMs ||
        ageLimit < this.reqTtlMs

      const pipe = this.cache.redis.pipeline()
      let idx = 0
      if (shouldPrune) {
        pipe.zremrangebyscore(inflightKey, '-inf', inflightCutoff - 1)
        idx += 1
      }
      const inflightIdx = idx
      pipe.zrevrange(inflightKey, 0, fetchCap - 1)
      idx += 1
      let recentIdx = -1
      if (includeRecent) {
        if (shouldPrune) {
          pipe.zremrangebyscore(recentKey, '-inf', recentCutoff)
          idx += 1
        }
        recentIdx = idx
        pipe.zrevrange(recentKey, 0, fetchCap - 1)
        idx += 1
      }
      const results = await pipe.exec()
      if (shouldPrune) this._lastReadPruneAt = now

      const inflightIds =
        !results?.[inflightIdx]?.[0] && Array.isArray(results?.[inflightIdx]?.[1]) ? results[inflightIdx][1] : []
      const recentIds =
        recentIdx >= 0 && !results?.[recentIdx]?.[0] && Array.isArray(results?.[recentIdx]?.[1])
          ? results[recentIdx][1]
          : []

      const allKeys = [
        ...inflightIds.map((id) => this.cache.redisKey(`${REQ_PREFIX}${id}`)),
        ...recentIds.map((id) => this.cache.redisKey(`${RECENT_REQ_PREFIX}${id}`)),
      ]

      const rawValues = []
      for (let start = 0; start < allKeys.length; start += 1000) {
        rawValues.push(...(await this.cache.redis.mget(...allKeys.slice(start, start + 1000))))
      }
      const inflightItems = []
      const recentItems = []

      // Leave orphan removal to score-based pruning. A blind ZREM after MGET
      // can undo a concurrent heartbeat that recreated the payload.
      for (let i = 0; i < inflightIds.length; i += 1) {
        const raw = rawValues[i]
        if (!raw) continue
        try {
          const parsed = JSON.parse(raw)
          if (lastActivity(parsed) < inflightCutoff) continue
          const formatted = formatInflightEntry(parsed, now)
          if (formatted) inflightItems.push(formatted)
        } catch {
          this.cache.l2Errors += 1
        }
      }

      const offset = inflightIds.length
      for (let i = 0; i < recentIds.length; i += 1) {
        const raw = rawValues[offset + i]
        if (!raw) continue
        try {
          const parsed = JSON.parse(raw)
          const completedAt = Number(parsed.completed_at) || Date.parse(parsed.created_at) || 0
          if (completedAt < recentCutoff) continue
          const formatted = formatRecentEntry(parsed)
          if (formatted) recentItems.push(formatted)
        } catch {}
      }
      return { inflightItems, recentItems }
    } catch {
      this.cache.l2Errors += 1
      return { inflightItems: null, recentItems: null }
    }
  }

  /**
   * Return merged in-flight (`in_flight: true` + `_live`) and recently completed
   * (`in_flight: false`) requests, deduplicated by `request_id` (completed wins),
   * sorted newest-first, with stale orphan pruning.
   */
  async listLiveAndRecent({
    limit = 50,
    sessionScan = false,
    maxAgeMs = this.reqTtlMs,
    ownerUserId = null,
    ownerKeyIds = null,
    includeRecent = true,
    now = Date.now(),
  } = {}) {
    // Older streams and their mapping rows must survive until the session filter runs.
    const cap = sessionScan
      ? this.maxLocalInflight + this.recentMaxEntries
      : Math.max(1, Math.min(500, Number(limit) || 50))
    const ageLimit = Math.min(MAX_REQ_TTL_MS, Math.max(1_000, Number(maxAgeMs) || this.reqTtlMs))
    const ownerFilter = ownerUserId != null && ownerUserId !== '' ? String(ownerUserId).trim() || null : null
    const ownerKeySet =
      ownerKeyIds instanceof Set
        ? ownerKeyIds
        : Array.isArray(ownerKeyIds) && ownerKeyIds.length
          ? new Set(ownerKeyIds.map(String))
          : null
    const fetchCap = ownerFilter ? Math.min(500, cap * 4) : cap

    if (this.cache?.hasRedis && this._pendingOps.size > 0) {
      await this.flushPending()
    }

    let inflightItems = null
    let recentItems = null

    if (this.cache?.hasRedis) {
      const cacheKey = `${fetchCap}:${includeRecent ? 1 : 0}:${ageLimit}`
      const cached = this.listCacheTtlMs > 0 ? this._listCache.get(cacheKey) : null
      if (cached && now >= cached.at && now - cached.at < this.listCacheTtlMs) {
        inflightItems = cached.inflightItems
        recentItems = cached.recentItems
      } else {
        let pendingRead = this._listInflight.get(cacheKey)
        if (!pendingRead) {
          pendingRead = this._fetchRedisLiveAndRecent(fetchCap, ageLimit, includeRecent, now)
            .then((res) => {
              if (res.inflightItems !== null && this.listCacheTtlMs > 0) {
                if (this._listCache.size >= MAX_LIST_CACHE_ENTRIES) {
                  const oldest = this._listCache.keys().next().value
                  if (oldest !== undefined) this._listCache.delete(oldest)
                }
                this._listCache.set(cacheKey, {
                  at: now,
                  inflightItems: res.inflightItems,
                  recentItems: res.recentItems,
                })
              }
              return res
            })
            .finally(() => {
              if (this._listInflight.get(cacheKey) === pendingRead) {
                this._listInflight.delete(cacheKey)
              }
            })
          this._listInflight.set(cacheKey, pendingRead)
        }
        const fetched = await pendingRead
        inflightItems = fetched.inflightItems
        recentItems = fetched.recentItems
      }
    }

    // Include locally sampled-out requests and phase changes that Redis has not seen yet.
    if (inflightItems === null || sessionScan) {
      this._pruneLocalInflight(ageLimit, now)
      inflightItems = [...(inflightItems || [])]
      for (const entry of this._localInflight.values()) {
        if (now - lastActivity(entry) <= ageLimit) {
          const formatted = formatInflightEntry(entry, now)
          if (formatted) inflightItems.push(formatted)
        }
      }
      this._pruneLocalRecent(now)
      recentItems = [...(recentItems || [])]
      if (includeRecent) {
        for (const item of this._localRecent.values()) {
          if (now - item.completedAt <= this.recentTtlMs) {
            const formatted = formatRecentEntry(item.entry)
            if (formatted) recentItems.push(formatted)
          }
        }
      }
    }

    const matchesOwner = (item) => {
      if (!ownerFilter) return true
      if (!item || typeof item !== 'object') return false
      if (item.user_id != null && String(item.user_id) === ownerFilter) return true
      if (item.owner_user_id != null && String(item.owner_user_id) === ownerFilter) return true
      if (item.vm_owner_user_id != null && String(item.vm_owner_user_id) === ownerFilter) return true
      if (
        ownerKeySet &&
        item.api_key_id != null &&
        item.api_key_id !== '' &&
        ownerKeySet.has(String(item.api_key_id))
      ) {
        return true
      }
      return false
    }

    // Deduplicate by request_id (recent completed wins over in-flight on race)
    const byId = new Map()
    for (const item of inflightItems) {
      if (lastActivity(item) < now - ageLimit || !matchesOwner(item)) continue
      byId.set(item.request_id, item)
    }
    for (const item of recentItems || []) {
      if (!matchesOwner(item)) continue
      byId.set(item.request_id, item)
    }

    const merged = [...byId.values()]
    merged.sort((a, b) => {
      const ta = Number(a.completed_at ?? a.started_at) || Date.parse(a.created_at || '') || 0
      const tb = Number(b.completed_at ?? b.started_at) || Date.parse(b.created_at || '') || 0
      return tb - ta
    })
    return merged.slice(0, cap)
  }

  /** Total currently in-flight requests (after pruning timed-out orphans). */
  async getInflightCount({ maxAgeMs = this.reqTtlMs, now = Date.now() } = {}) {
    const ageLimit = Math.min(MAX_REQ_TTL_MS, Math.max(1_000, Number(maxAgeMs) || this.reqTtlMs))
    if (this.cache?.hasRedis && this._pendingOps.size > 0) {
      await this.flushPending()
    }
    if (this.cache?.hasRedis) {
      try {
        const inflightKey = this.cache.redisKey(INFLIGHT_ZSET)
        const pipe = this.cache.redis.pipeline()
        pipe.zremrangebyscore(inflightKey, '-inf', now - ageLimit - 1)
        pipe.zcard(inflightKey)
        const results = await pipe.exec()
        const [err, card] = results?.[1] || []
        if (!err && card != null) {
          const redisCount = Math.max(0, Number(card) || 0)
          if (this.isHighConcurrencyMode()) {
            this._pruneLocalInflight(ageLimit, now)
            return Math.max(redisCount, this._localInflight.size)
          }
          return redisCount
        }
      } catch {
        this.cache.l2Errors += 1
      }
    }
    this._pruneLocalInflight(ageLimit, now)
    return this._localInflight.size
  }

  /**
   * Batched in-flight concurrency counts per sessionKey.
   * @returns {Promise<Map<string, number>>}
   */
  async getActiveSessionCounts(sessionKeys) {
    const out = new Map()
    if (!Array.isArray(sessionKeys) || !sessionKeys.length) return out
    const unique = [...new Set(sessionKeys.filter((k) => k != null && k !== '').map(String))]
    if (!unique.length) return out

    if (this.stateCache?.hasRedis && this._pendingOps.size > 0) {
      await this.flushPending()
    }

    if (this.stateCache?.hasRedis) {
      try {
        const rKeys = unique.map((k) => this.stateCache.redisKey(`${SESS_CONC_PREFIX}${k}`))
        const vals = await this.stateCache.redis.mget(...rKeys)
        if (Array.isArray(vals)) {
          for (let i = 0; i < unique.length; i += 1) {
            const n = Number.parseInt(String(vals[i] ?? '0'), 10)
            out.set(unique[i], Number.isFinite(n) && n > 0 ? n : 0)
          }
          return out
        }
      } catch {
        this.stateCache.l2Errors += 1
      }
    }

    for (const k of unique) {
      out.set(k, Math.max(0, this._localSessionConc.get(k) || 0))
    }
    return out
  }

  clearLocal() {
    this._clearFlushTimer()
    this._pendingOps.clear()
    this._localInflight.clear()
    this._lastInflightUpdate = -Infinity
    this._inflightOrderDirty = false
    this._localRecent.clear()
    this._localSessionConc.clear()
    this._finishedGuard.clear()
    this._listCache.clear()
    this._listInflight.clear()
    this._lastReadPruneAt = 0
    this._lastRecentTrimAt = 0
    this._recentWritesSinceTrim = 0
  }
}
