import { getDb, getPgPool, withTransaction } from '../database.mjs'
import { recordJevUsageDropped, recordJevUsageStorageError, shanghaiUsageDay } from '../../protocol/jev-usage.mjs'

const FIELDS = [
  'id',
  'created_at',
  'request_id',
  'provider',
  'model',
  'key_fingerprint',
  'http_status',
  'outcome',
  'duration_ms',
  'input_tokens',
  'output_tokens',
  'estimated_cost_nano_usd',
  'input_nano_usd_per_token',
  'output_nano_usd_per_token',
  'pricing_basis',
]
const FIELD_TYPES = [
  'text',
  'text',
  'text',
  'text',
  'text',
  'text',
  'integer',
  'text',
  'bigint',
  'bigint',
  'bigint',
  'bigint',
  'bigint',
  'bigint',
  'text',
]
const COUNTS = [
  'requests',
  'successful',
  'input_tokens',
  'output_tokens',
  'unknown_usage_requests',
  'estimated_cost_nano_usd',
  'unknown_cost_requests',
]
const DEFAULT_BATCH_SIZE = 64
const DEFAULT_FLUSH_INTERVAL_MS = 1500
const DEFAULT_MAX_PENDING = 4096
const DEFAULT_CONFIGURED_KEYS_CACHE_TTL_MS = 15_000
const MAX_CONFIGURED_KEYS_CACHE_ENTRIES = 32

const PG_BATCH_INSERT_EVENTS_SQL = `INSERT INTO jev_usage_events (${FIELDS.join(',')})
SELECT * FROM UNNEST(${FIELD_TYPES.map((type, idx) => `$${idx + 1}::${type}[]`).join(',')})
ON CONFLICT (id) DO NOTHING
RETURNING id`

const PG_UPSERT_TOTAL_SQL = `INSERT INTO jev_usage_totals (period,${COUNTS.join(',')})
VALUES ($1,$2,$3,$4,$5,$6,$7,$8)
ON CONFLICT(period) DO UPDATE SET ${COUNTS.map((name) => `${name}=jev_usage_totals.${name}+excluded.${name}`).join(',')}`

const PG_PRUNE_EVENTS_SQL =
  'DELETE FROM jev_usage_events WHERE id IN (SELECT id FROM jev_usage_events WHERE created_at < $1 ORDER BY created_at,id LIMIT 500)'
const PG_PRUNE_TOTALS_SQL =
  "DELETE FROM jev_usage_totals WHERE period IN (SELECT period FROM jev_usage_totals WHERE period <> 'all' AND period < $1 LIMIT 32)"

const PG_CONFIGURED_KEYS_TOTALS_SQL = `SELECT key_fingerprint,
  COUNT(*)::bigint AS requests,
  SUM(CASE WHEN outcome='success' THEN 1 ELSE 0 END)::bigint AS successful,
  SUM(COALESCE(estimated_cost_nano_usd,0))::bigint AS estimated_cost_nano_usd,
  SUM(CASE WHEN estimated_cost_nano_usd IS NULL THEN 1 ELSE 0 END)::bigint AS unknown_cost_requests
FROM jev_usage_events
WHERE key_fingerprint = ANY($1::text[])
GROUP BY key_fingerprint`

const PG_CONFIGURED_KEYS_LATEST_SQL = `SELECT DISTINCT ON (key_fingerprint)
  key_fingerprint, created_at, http_status, outcome
FROM jev_usage_events
WHERE key_fingerprint = ANY($1::text[])
ORDER BY key_fingerprint, created_at DESC, id DESC`

const empty = () => Object.fromEntries(COUNTS.map((name) => [name, 0]))

function eventAmounts(event) {
  return [
    1,
    event.outcome === 'success' ? 1 : 0,
    event.input_tokens ?? 0,
    event.output_tokens ?? 0,
    event.input_tokens === null || event.output_tokens === null ? 1 : 0,
    event.estimated_cost_nano_usd ?? 0,
    event.estimated_cost_nano_usd === null ? 1 : 0,
  ]
}

function resolveNowMs(nowIso, fallbackNow) {
  if (nowIso == null) return fallbackNow()
  if (typeof nowIso === 'number' && Number.isFinite(nowIso)) return nowIso
  if (nowIso instanceof Date && Number.isFinite(nowIso.getTime())) return nowIso.getTime()
  const parsed = Date.parse(String(nowIso))
  return Number.isFinite(parsed) ? parsed : fallbackNow()
}

/**
 * A configured key's panel status, decided by its latest event; with no event at
 * all the configuration itself answers. Single source so the panel and the usage
 * page cannot drift into two different verdicts for the same key.
 */
function latestKeyStatus(last, key) {
  if (key.paused_reason === 'auth') return 'paused'
  if (key.paused_reason) return 'cooling'
  if (last?.http_status === 402) return 'insufficient_balance'
  if (last?.outcome === 'success') return 'normal'
  if (last?.http_status === 401 || last?.http_status === 403) return 'auth_error'
  if (last?.http_status === 429) return 'rate_limited'
  if (last) return 'request_error'
  return key.retired ? 'paused' : 'unrequested'
}

function coalesceBatchTotals(events) {
  const byPeriod = new Map()
  const add = (period, amounts) => {
    let acc = byPeriod.get(period)
    if (!acc) {
      acc = [0, 0, 0, 0, 0, 0, 0]
      byPeriod.set(period, acc)
    }
    for (let i = 0; i < amounts.length; i += 1) acc[i] += amounts[i]
  }
  for (const event of events) {
    const amounts = eventAmounts(event)
    add('all', amounts)
    add(shanghaiUsageDay(event.created_at), amounts)
  }
  // Deterministic lock order: 'all' first, then days ascending.
  return [...byPeriod.entries()].sort(([a], [b]) => {
    if (a === 'all') return -1
    if (b === 'all') return 1
    return a.localeCompare(b)
  })
}

export class JevUsageRepo {
  constructor(
    db = getDb(),
    {
      now = Date.now,
      pgPool = null,
      batchSize = DEFAULT_BATCH_SIZE,
      flushIntervalMs = DEFAULT_FLUSH_INTERVAL_MS,
      maxPending = DEFAULT_MAX_PENDING,
      configuredKeysCacheTtlMs = DEFAULT_CONFIGURED_KEYS_CACHE_TTL_MS,
    } = {},
  ) {
    this.db = db
    this.now = now
    this.nextPruneAt = 0
    this._explicitPgPool = pgPool || null
    this._batchSize = Math.max(1, Math.trunc(Number(batchSize) || DEFAULT_BATCH_SIZE))
    this._flushIntervalMs = Math.max(10, Math.trunc(Number(flushIntervalMs) || DEFAULT_FLUSH_INTERVAL_MS))
    this._maxPending = Math.max(this._batchSize, Math.trunc(Number(maxPending) || DEFAULT_MAX_PENDING))
    this._configuredKeysCacheTtlMs = Math.max(
      0,
      Math.trunc(Number(configuredKeysCacheTtlMs ?? DEFAULT_CONFIGURED_KEYS_CACHE_TTL_MS) || 0),
    )
    this._queue = []
    this._timer = null
    this._flushPromise = null
    this._closed = false
    this.droppedEvents = 0
    this.flushErrors = 0
    this._configuredKeysCache = new Map()
    if (typeof db?.prepare === 'function') {
      this.insert = db.prepare(
        `INSERT INTO jev_usage_events (${FIELDS.join(',')}) VALUES (${FIELDS.map(() => '?').join(',')})`,
      )
      this.sum = db.prepare(`INSERT INTO jev_usage_totals (period,${COUNTS.join(',')}) VALUES (?,?,?,?,?,?,?,?)
      ON CONFLICT(period) DO UPDATE SET ${COUNTS.map((name) => `${name}=jev_usage_totals.${name}+excluded.${name}`).join(',')}`)
    }
  }

  _resolvePgPool(override = null) {
    const pool =
      override || this._explicitPgPool || this.db?.pgPool || (this.db?.engine === 'postgres' ? getPgPool() : null)
    return pool && typeof pool.query === 'function' ? pool : null
  }

  _armFlushTimer() {
    if (this._timer || this._closed) return
    this._timer = setTimeout(() => {
      this._timer = null
      this.flush().catch(() => {})
    }, this._flushIntervalMs)
    this._timer.unref?.()
  }

  _clearFlushTimer() {
    if (!this._timer) return
    clearTimeout(this._timer)
    this._timer = null
  }

  record(event) {
    const pool = this._resolvePgPool()
    if (pool) {
      if (this._queue.length >= this._maxPending) {
        this._queue.shift()
        this.droppedEvents += 1
        recordJevUsageDropped(1)
        recordJevUsageStorageError(1)
      }
      this._queue.push(event)
      if (this._queue.length >= this._batchSize) {
        this._clearFlushTimer()
        this.flush().catch(() => {})
      } else {
        this._armFlushTimer()
      }
      return
    }
    const amounts = eventAmounts(event)
    withTransaction(this.db, () => {
      this.insert.run(...FIELDS.map((name) => event[name]))
      this.sum.run('all', ...amounts)
      this.sum.run(shanghaiUsageDay(event.created_at), ...amounts)
    })
    const now = this.now()
    if (now >= this.nextPruneAt) {
      this.nextPruneAt = now + 60000
      this.pruneOldEvents(now)
    }
  }

  async _flushBatchPg(pool, batch) {
    const deduped = []
    const seenIds = new Set()
    for (const event of batch) {
      if (!event || seenIds.has(event.id)) continue
      seenIds.add(event.id)
      deduped.push(event)
    }
    if (!deduped.length) return 0

    const columns = FIELDS.map((field) => deduped.map((event) => (event[field] === undefined ? null : event[field])))

    const runBatch = async (executor) => {
      const insertRes = await executor.query(PG_BATCH_INSERT_EVENTS_SQL, columns)
      let toAggregate = deduped
      if (Array.isArray(insertRes?.rows) && insertRes.rows.some((row) => row && row.id != null)) {
        const insertedIds = new Set(insertRes.rows.map((row) => row.id))
        toAggregate = deduped.filter((event) => insertedIds.has(event.id))
      } else if (typeof insertRes?.rowCount === 'number' && insertRes.rowCount === 0) {
        toAggregate = []
      }
      if (!toAggregate.length) return 0
      const periodDeltas = coalesceBatchTotals(toAggregate)
      for (const [period, sums] of periodDeltas) {
        await executor.query(PG_UPSERT_TOTAL_SQL, [period, ...sums])
      }
      return toAggregate.length
    }

    if (typeof pool.connect === 'function') {
      const client = await pool.connect()
      try {
        await client.query('BEGIN')
        const written = await runBatch(client)
        await client.query('COMMIT')
        return written
      } catch (err) {
        try {
          await client.query('ROLLBACK')
        } catch {}
        throw err
      } finally {
        client.release?.()
      }
    }
    return runBatch(pool)
  }

  async flush() {
    this._clearFlushTimer()
    if (this._flushPromise) {
      await this._flushPromise
      if (!this._queue.length) return { flushed: 0, errors: 0 }
    }
    const pool = this._resolvePgPool()
    if (!pool || !this._queue.length) return { flushed: 0, errors: 0 }

    let flushed = 0
    let errors = 0
    const run = (async () => {
      while (this._queue.length > 0) {
        const batch = this._queue.splice(0, this._batchSize)
        try {
          const count = await this._flushBatchPg(pool, batch)
          flushed += count
          this._configuredKeysCache.clear()
        } catch (err) {
          errors += 1
          this.flushErrors += 1
          recordJevUsageStorageError(1)
          // Re-queue failed batch up to bounded capacity so transient PG errors
          // do not silently drop events; overflow is counted as both dropped & storage error.
          const combined = [...batch, ...this._queue]
          const overflow = Math.max(0, combined.length - this._maxPending)
          if (overflow > 0) {
            this.droppedEvents += overflow
            recordJevUsageDropped(overflow)
            recordJevUsageStorageError(overflow)
            this._queue = combined.slice(overflow)
          } else {
            this._queue = combined
          }
          console.warn('[jev-usage] async batch flush failed:', err?.message || err)
          break
        }
      }
      return { flushed, errors }
    })()

    this._flushPromise = run
    try {
      return await run
    } finally {
      if (this._flushPromise === run) this._flushPromise = null
      if (!this._closed && this._queue.length > 0) this._armFlushTimer()
    }
  }

  async close() {
    this._closed = true
    this._clearFlushTimer()
    const result = await this.flush()
    this._configuredKeysCache.clear()
    return result
  }

  /**
   * Bounded retention cleanup: removes events older than 30 days and daily
   * totals older than 90 days (lifetime `'all'` row is never deleted).
   * Runs asynchronously via `pgPool` in PostgreSQL mode, synchronously on SQLite.
   */
  pruneOldEvents(nowIso = null) {
    const nowMs = resolveNowMs(nowIso, this.now)
    const eventCutoff = new Date(nowMs - 30 * 86400000).toISOString()
    const totalCutoff = shanghaiUsageDay(new Date(nowMs - 90 * 86400000).toISOString())
    const pool = this._resolvePgPool()
    if (pool) {
      return (async () => {
        const [evRes, totRes] = await Promise.all([
          pool.query(PG_PRUNE_EVENTS_SQL, [eventCutoff]),
          pool.query(PG_PRUNE_TOTALS_SQL, [totalCutoff]),
        ])
        this._configuredKeysCache.clear()
        return {
          eventsDeleted: Number(evRes?.rowCount || 0),
          totalsDeleted: Number(totRes?.rowCount || 0),
        }
      })()
    }
    // Both deletes are indexed and bounded; lifetime counters are never removed.
    const evRes = this.db
      .prepare(
        'DELETE FROM jev_usage_events WHERE id IN (SELECT id FROM jev_usage_events WHERE created_at < ? ORDER BY created_at,id LIMIT 500)',
      )
      .run(eventCutoff)
    const totRes = this.db
      .prepare(
        "DELETE FROM jev_usage_totals WHERE period IN (SELECT period FROM jev_usage_totals WHERE period <> 'all' AND period < ? LIMIT 32)",
      )
      .run(totalCutoff)
    return {
      eventsDeleted: Number(evRes?.changes || 0),
      totalsDeleted: Number(totRes?.changes || 0),
    }
  }
  /** Latest event per key. Shared so a status never depends on which caller asked. */
  _latestKeyEvent() {
    return this.db.prepare(`SELECT created_at,http_status,outcome FROM jev_usage_events
      WHERE key_fingerprint=? ORDER BY created_at DESC,id DESC LIMIT 1`)
  }

  /**
   * Status of each configured key, from its latest event alone.
   *
   * `configuredKeys` answers the same question but first aggregates the entire
   * `jev_usage_events` table; a caller that only renders a key's status paid for
   * sums it never read (#1043).
   */
  configuredKeyStatuses(keys) {
    const latest = this._latestKeyEvent()
    return keys.map((key) => {
      const last = latest.get(key.key_fingerprint)
      return {
        key_fingerprint: key.key_fingerprint,
        status: latestKeyStatus(last, key),
        last_request_at: last?.created_at ?? null,
        last_http_status: last?.http_status ?? null,
      }
    })
  }

  configuredKeys(keys) {
    const rows = this.db
      .prepare(`SELECT key_fingerprint,
      COUNT(*) AS requests,
      SUM(CASE WHEN outcome='success' THEN 1 ELSE 0 END) AS successful,
      SUM(COALESCE(estimated_cost_nano_usd,0)) AS estimated_cost_nano_usd,
      SUM(CASE WHEN estimated_cost_nano_usd IS NULL THEN 1 ELSE 0 END) AS unknown_cost_requests
      FROM jev_usage_events GROUP BY key_fingerprint`)
      .all()
    const totals = new Map(rows.map((row) => [row.key_fingerprint, row]))
    const latest = this._latestKeyEvent()
    return keys.map((key) => {
      const last = latest.get(key.key_fingerprint)
      return {
        ...key,
        requests: 0,
        successful: 0,
        estimated_cost_nano_usd: 0,
        unknown_cost_requests: 0,
        ...totals.get(key.key_fingerprint),
        status: latestKeyStatus(last, key),
        last_request_at: last?.created_at ?? null,
        last_http_status: last?.http_status ?? null,
      }
    })
  }

  /**
   * Async panel summary for configured keys: uses native `pgPool` with a short
   * TTL in-memory cache (15s default) in PostgreSQL mode to avoid blocking the
   * main thread on panel polls; falls back to sync `configuredKeys` on SQLite.
   */
  async configuredKeysAsync(configuredList, options = {}) {
    const keys = Array.isArray(configuredList) ? configuredList : []
    const pool = this._resolvePgPool(options?.pgPool || null)
    if (!pool) return this.configuredKeys(keys)
    if (!keys.length) return []

    const fps = [...new Set(keys.map((key) => key?.key_fingerprint).filter(Boolean))].sort()
    const nowMs = this.now()
    const ttlMs = Math.max(0, Math.trunc(Number(options?.ttlMs ?? this._configuredKeysCacheTtlMs) || 0))
    const bypass = options?.bypass === true
    const cacheKey = fps.join(',')

    let cached = !bypass && ttlMs > 0 ? this._configuredKeysCache.get(cacheKey) : null
    if (cached && nowMs >= cached.expiresAt) {
      this._configuredKeysCache.delete(cacheKey)
      cached = null
    }

    let totals
    let latest
    if (cached) {
      totals = cached.totals
      latest = cached.latest
    } else if (!fps.length) {
      totals = new Map()
      latest = new Map()
    } else {
      const [totalsRes, latestRes] = await Promise.all([
        pool.query(PG_CONFIGURED_KEYS_TOTALS_SQL, [fps]),
        pool.query(PG_CONFIGURED_KEYS_LATEST_SQL, [fps]),
      ])
      totals = new Map()
      for (const row of totalsRes?.rows || []) {
        totals.set(row.key_fingerprint, {
          key_fingerprint: row.key_fingerprint,
          requests: Number(row.requests || 0),
          successful: Number(row.successful || 0),
          estimated_cost_nano_usd: Number(row.estimated_cost_nano_usd || 0),
          unknown_cost_requests: Number(row.unknown_cost_requests || 0),
        })
      }
      latest = new Map()
      for (const row of latestRes?.rows || []) {
        latest.set(row.key_fingerprint, {
          created_at: row.created_at ?? null,
          http_status: row.http_status == null ? null : Number(row.http_status),
          outcome: row.outcome ?? null,
        })
      }
      if (ttlMs > 0) {
        if (this._configuredKeysCache.size >= MAX_CONFIGURED_KEYS_CACHE_ENTRIES) {
          const oldest = this._configuredKeysCache.keys().next().value
          if (oldest !== undefined) this._configuredKeysCache.delete(oldest)
        }
        this._configuredKeysCache.set(cacheKey, {
          totals,
          latest,
          expiresAt: nowMs + ttlMs,
        })
      }
    }

    return keys.map((key) => {
      const last = latest.get(key.key_fingerprint)
      return {
        ...key,
        requests: 0,
        successful: 0,
        estimated_cost_nano_usd: 0,
        unknown_cost_requests: 0,
        ...totals.get(key.key_fingerprint),
        status: latestKeyStatus(last, key),
        last_request_at: last?.created_at ?? null,
        last_http_status: last?.http_status ?? null,
      }
    })
  }
  overview() {
    const today = shanghaiUsageDay(new Date(this.now()).toISOString())
    const rows = this.db.prepare("SELECT * FROM jev_usage_totals WHERE period IN ('all', ?)").all(today)
    const total = empty(),
      daily = empty()
    for (const row of rows) {
      const target = row.period === 'all' ? total : daily
      for (const name of COUNTS) target[name] += row[name]
    }
    return {
      started_at: this.db.prepare('SELECT started_at FROM jev_usage_meta WHERE id=1').get()?.started_at ?? null,
      day: today,
      timezone: 'Asia/Shanghai',
      total,
      today: daily,
      detail_retention_days: 30,
    }
  }
  list({ limit = 50, cursor_created_at = '', cursor_id = '', key_fingerprint = '' } = {}) {
    limit = Math.min(100, Math.max(1, Math.trunc(Number(limit) || 50)))
    const where = [],
      args = []
    if (cursor_created_at || cursor_id) {
      if (
        !/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$/.test(cursor_created_at) ||
        !/^[a-f0-9-]{36}$/.test(cursor_id)
      )
        throw new TypeError('Invalid cursor')
      where.push('(created_at,id) < (?,?)')
      args.push(cursor_created_at, cursor_id)
    }
    if (key_fingerprint) {
      if (!/^[a-f0-9]{12}$/.test(key_fingerprint)) throw new TypeError('Invalid key fingerprint')
      where.push('key_fingerprint=?')
      args.push(key_fingerprint)
    }
    const rows = this.db
      .prepare(
        `SELECT ${FIELDS.join(',')} FROM jev_usage_events ${where.length ? 'WHERE ' + where.join(' AND ') : ''} ORDER BY created_at DESC,id DESC LIMIT ?`,
      )
      .all(...args, limit + 1)
    const more = rows.length > limit
    if (more) rows.pop()
    const last = rows.at(-1)
    return {
      rows,
      has_more: more,
      next_cursor: more && last ? { created_at: last.created_at, id: last.id } : null,
    }
  }
}
