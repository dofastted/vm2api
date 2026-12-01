/**
 * Dual-DB repository for per-account daily new session creation records
 * (`vm_daily_session_creations`).
 *
 * SQLite uses prepared synchronous statements. PostgreSQL 18 uses non-blocking
 * `pgPool.query` (`0 Atomics.wait` on the hot path): startup/timezone hydration
 * runs via `listSinceAsync`, and commit persistence fires asynchronously via
 * `recordCreation` (or awaitably via `recordCreationAsync`).
 */
import { getDb, getPgPool, isDbOpen } from '../database.mjs'

const SQLITE_LIST_SINCE_SQL = `SELECT platform, account_key, day_key, session_id, vm_id, created_at
FROM vm_daily_session_creations
WHERE platform = ? AND created_at >= ?
ORDER BY created_at ASC`

const PG_LIST_SINCE_SQL = `SELECT platform, account_key, day_key, session_id, vm_id, created_at
FROM vm_daily_session_creations
WHERE platform = $1 AND created_at >= $2
ORDER BY created_at ASC`

const SQLITE_INSERT_SQL = `INSERT INTO vm_daily_session_creations (
  platform, account_key, day_key, session_id, vm_id, created_at
) VALUES (?, ?, ?, ?, ?, ?)
ON CONFLICT (platform, account_key, day_key, session_id) DO NOTHING`

const PG_INSERT_SQL = `INSERT INTO vm_daily_session_creations (
  platform, account_key, day_key, session_id, vm_id, created_at
) VALUES ($1, $2, $3, $4, $5, $6)
ON CONFLICT (platform, account_key, day_key, session_id) DO NOTHING`

const SQLITE_PRUNE_SQL = 'DELETE FROM vm_daily_session_creations WHERE platform = ? AND created_at < ?'
const PG_PRUNE_SQL = 'DELETE FROM vm_daily_session_creations WHERE platform = $1 AND created_at < $2'

function cleanText(value) {
  if (value == null) return ''
  return String(value).trim()
}

function cleanTimestampMs(value, fallback = null) {
  if (value == null || value === '') return fallback
  const n = Number(value)
  if (!Number.isFinite(n) || n < 0) return fallback
  return Math.floor(n)
}

export function decodeDailySessionCreationRow(row) {
  if (!row || typeof row !== 'object') return null
  const platform = cleanText(row.platform)
  const accountKey = cleanText(row.account_key)
  const dayKey = cleanText(row.day_key)
  const sessionId = cleanText(row.session_id)
  const vmId = cleanText(row.vm_id)
  const createdAt = cleanTimestampMs(row.created_at)
  if (!platform || !accountKey || !dayKey || !sessionId || createdAt == null) return null
  return {
    platform,
    account_key: accountKey,
    day_key: dayKey,
    session_id: sessionId,
    vm_id: vmId || accountKey,
    created_at: createdAt,
  }
}

export function normalizeDailySessionCreationRecord(record) {
  if (!record || typeof record !== 'object') return null
  const platform = cleanText(record.platform)
  const accountKey = cleanText(record.accountKey ?? record.account_key)
  const dayKey = cleanText(record.dayKey ?? record.day_key)
  const sessionId = cleanText(record.sessionId ?? record.session_id)
  const vmId = cleanText(record.vmId ?? record.vm_id)
  const createdAt = cleanTimestampMs(record.createdAt ?? record.created_at, Date.now())
  if (!platform || !accountKey || !dayKey || !sessionId || createdAt == null) return null
  return {
    platform,
    account_key: accountKey,
    day_key: dayKey,
    session_id: sessionId,
    vm_id: vmId || accountKey,
    created_at: createdAt,
  }
}

/**
 * Async PostgreSQL loader for daily session creations since `sinceMs` (`0 Atomics.wait`).
 * @param {import('pg').Pool | null} pgPool
 * @param {string} platform
 * @param {number} sinceMs
 * @returns {Promise<Array<{ platform: string, account_key: string, day_key: string, session_id: string, vm_id: string, created_at: number }>>}
 */
export async function listDailySessionCreationsSincePgAsync(pgPool, platform, sinceMs) {
  if (!pgPool || typeof pgPool.query !== 'function') return []
  const plat = cleanText(platform)
  const since = cleanTimestampMs(sinceMs, 0)
  if (!plat) return []
  const res = await pgPool.query(PG_LIST_SINCE_SQL, [plat, since])
  const out = []
  for (const row of res?.rows || []) {
    const decoded = decodeDailySessionCreationRow(row)
    if (decoded) out.push(decoded)
  }
  return out
}

/**
 * Async PostgreSQL idempotent insert for a daily session creation (`0 Atomics.wait`).
 * @param {import('pg').Pool | null} pgPool
 * @param {object} record
 * @returns {Promise<{ inserted: boolean }>}
 */
export async function recordDailySessionCreationPgAsync(pgPool, record) {
  if (!pgPool || typeof pgPool.query !== 'function') return { inserted: false }
  const norm = normalizeDailySessionCreationRecord(record)
  if (!norm) return { inserted: false }
  const res = await pgPool.query(PG_INSERT_SQL, [
    norm.platform,
    norm.account_key,
    norm.day_key,
    norm.session_id,
    norm.vm_id,
    norm.created_at,
  ])
  return { inserted: Number(res?.rowCount || 0) > 0 }
}

/**
 * Async PostgreSQL prune of expired daily session creation rows (`0 Atomics.wait`).
 * @param {import('pg').Pool | null} pgPool
 * @param {string} platform
 * @param {number} beforeMs
 * @returns {Promise<number>}
 */
export async function pruneDailySessionCreationsBeforePgAsync(pgPool, platform, beforeMs) {
  if (!pgPool || typeof pgPool.query !== 'function') return 0
  const plat = cleanText(platform)
  const cutoff = cleanTimestampMs(beforeMs)
  if (!plat || cutoff == null) return 0
  const res = await pgPool.query(PG_PRUNE_SQL, [plat, cutoff])
  return Number(res?.rowCount || 0)
}

export class DailySessionGateRepo {
  /**
   * Accepts either `new DailySessionGateRepo(db, { pgPool, onError })` or
   * `new DailySessionGateRepo({ db, pgPool, onError })`.
   */
  constructor(dbOrOpts = undefined, opts = {}) {
    if (
      dbOrOpts &&
      typeof dbOrOpts === 'object' &&
      typeof dbOrOpts.prepare !== 'function' &&
      ('db' in dbOrOpts || 'pgPool' in dbOrOpts || 'onError' in dbOrOpts)
    ) {
      this._explicitDb = dbOrOpts.db
      this._explicitPgPool = dbOrOpts.pgPool
      this._onError = typeof dbOrOpts.onError === 'function' ? dbOrOpts.onError : null
    } else {
      this._explicitDb = dbOrOpts
      this._explicitPgPool = opts?.pgPool
      this._onError = typeof opts?.onError === 'function' ? opts.onError : null
    }
    this._stmtDb = null
    this._listSinceStmt = null
    this._insertStmt = null
    this._pruneStmt = null
  }

  rebind(db, { pgPool } = {}) {
    this._explicitDb = db
    if (pgPool !== undefined) this._explicitPgPool = pgPool
    this._stmtDb = null
    this._listSinceStmt = null
    this._insertStmt = null
    this._pruneStmt = null
  }

  _resolveDb() {
    if (this._explicitDb !== undefined) return this._explicitDb
    if (!isDbOpen()) return null
    try {
      return getDb()
    } catch {
      return null
    }
  }

  _resolvePgPool() {
    if (this._explicitPgPool !== undefined) {
      return this._explicitPgPool && typeof this._explicitPgPool.query === 'function' ? this._explicitPgPool : null
    }
    const db = this._resolveDb()
    if (db && db.engine !== 'postgres') return null
    try {
      const pool = getPgPool()
      return pool && typeof pool.query === 'function' ? pool : null
    } catch {
      return null
    }
  }

  get isPgAsyncMode() {
    return this._resolvePgPool() !== null
  }

  _ensureSqliteStatements() {
    const db = this._resolveDb()
    if (!db || db.engine === 'postgres' || typeof db.prepare !== 'function') return null
    if (this._stmtDb !== db) {
      this._stmtDb = db
      this._listSinceStmt = db.prepare(SQLITE_LIST_SINCE_SQL)
      this._insertStmt = db.prepare(SQLITE_INSERT_SQL)
      this._pruneStmt = db.prepare(SQLITE_PRUNE_SQL)
    }
    return db
  }

  _reportError(op, err) {
    if (this._onError) {
      try {
        this._onError(op, err)
      } catch {}
    }
  }

  /**
   * Synchronous SQLite read. Returns `[]` in PostgreSQL async mode to guarantee
   * zero `Atomics.wait` blocking on the event loop; use `listSinceAsync` for PG.
   */
  listSince(platform, sinceMs) {
    if (this.isPgAsyncMode) return []
    const plat = cleanText(platform)
    const since = cleanTimestampMs(sinceMs, 0)
    if (!plat) return []
    const db = this._ensureSqliteStatements()
    if (!db) return []
    return this._listSinceStmt.all(plat, since).map(decodeDailySessionCreationRow).filter(Boolean)
  }

  /**
   * Async dual-DB read: uses `pgPool.query` when PostgreSQL is active, else SQLite.
   */
  async listSinceAsync(platform, sinceMs) {
    const pgPool = this._resolvePgPool()
    if (pgPool) return listDailySessionCreationsSincePgAsync(pgPool, platform, sinceMs)
    return this.listSince(platform, sinceMs)
  }

  /**
   * Persist a committed session creation.
   * SQLite executes synchronously; PostgreSQL fires non-blocking `pgPool.query`
   * so hot paths never block with `Atomics.wait`.
   */
  recordCreation(record) {
    const norm = normalizeDailySessionCreationRecord(record)
    if (!norm) return { inserted: false, async: false }
    const pgPool = this._resolvePgPool()
    if (pgPool) {
      recordDailySessionCreationPgAsync(pgPool, norm).catch((err) => this._reportError('recordCreation', err))
      return { inserted: true, async: true }
    }
    const db = this._ensureSqliteStatements()
    if (!db) return { inserted: false, async: false }
    const info = this._insertStmt.run(
      norm.platform,
      norm.account_key,
      norm.day_key,
      norm.session_id,
      norm.vm_id,
      norm.created_at,
    )
    return { inserted: Number(info?.changes || 0) > 0, async: false }
  }

  /**
   * Awaitable dual-DB persistence for tests, startup verification, or callers that
   * need durability confirmation on PostgreSQL.
   */
  async recordCreationAsync(record) {
    const norm = normalizeDailySessionCreationRecord(record)
    if (!norm) return { inserted: false }
    const pgPool = this._resolvePgPool()
    if (pgPool) return recordDailySessionCreationPgAsync(pgPool, norm)
    const res = this.recordCreation(norm)
    return { inserted: res.inserted }
  }

  /**
   * Prune records older than `beforeMs`. Non-blocking on PostgreSQL, sync on SQLite.
   */
  pruneBefore(platform, beforeMs) {
    const plat = cleanText(platform)
    const cutoff = cleanTimestampMs(beforeMs)
    if (!plat || cutoff == null) return 0
    const pgPool = this._resolvePgPool()
    if (pgPool) {
      pruneDailySessionCreationsBeforePgAsync(pgPool, plat, cutoff).catch((err) =>
        this._reportError('pruneBefore', err),
      )
      return 0
    }
    const db = this._ensureSqliteStatements()
    if (!db) return 0
    const info = this._pruneStmt.run(plat, cutoff)
    return Number(info?.changes || 0)
  }

  /**
   * Awaitable dual-DB prune.
   */
  async pruneBeforeAsync(platform, beforeMs) {
    const plat = cleanText(platform)
    const cutoff = cleanTimestampMs(beforeMs)
    if (!plat || cutoff == null) return 0
    const pgPool = this._resolvePgPool()
    if (pgPool) return pruneDailySessionCreationsBeforePgAsync(pgPool, plat, cutoff)
    return this.pruneBefore(plat, cutoff)
  }
}
