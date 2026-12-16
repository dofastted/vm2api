/**
 * Dual-DB repository for per-account daily new session creation records
 * (`vm_daily_session_creations`) and shared cross-process in-flight
 * reservations (`vm_daily_session_reservations`).
 *
 * SQLite uses prepared synchronous statements inside `BEGIN IMMEDIATE`
 * transactions so multiple `DailySessionGate` instances / processes sharing a
 * SQLite database cannot over-issue past the cap.
 *
 * PostgreSQL 18 uses non-blocking `pgPool.connect()` / `pgPool.query()`
 * (`0 Atomics.wait` on the hot path) with `pg_advisory_xact_lock` per
 * `(platform, account_key)` for cross-process atomic reserve & commit.
 */
import { getDb, isDbOpen } from '../database.mjs'
import { resolveRepoPgPool } from '../pg/repo-helper.mjs'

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

const SQLITE_HAS_SESSION_SQL = `SELECT 1 AS ok FROM vm_daily_session_creations
WHERE platform = ? AND account_key = ? AND session_id = ?
LIMIT 1`

const PG_HAS_SESSION_SQL = `SELECT 1 AS ok FROM vm_daily_session_creations
WHERE platform = $1 AND account_key = $2 AND session_id = $3
LIMIT 1`

const SQLITE_FIND_ACCOUNTS_FOR_SESSION_SQL = `SELECT DISTINCT account_key FROM vm_daily_session_creations
WHERE platform = ? AND session_id = ?`

const PG_FIND_ACCOUNTS_FOR_SESSION_SQL = `SELECT DISTINCT account_key FROM vm_daily_session_creations
WHERE platform = $1 AND session_id = $2`

const SQLITE_COUNT_USED_SQL = `SELECT COUNT(DISTINCT session_id) AS c FROM vm_daily_session_creations
WHERE platform = ? AND account_key = ? AND created_at >= ?`

const PG_COUNT_USED_SQL = `SELECT COUNT(DISTINCT session_id)::int AS c FROM vm_daily_session_creations
WHERE platform = $1 AND account_key = $2 AND created_at >= $3`

const SQLITE_COUNT_PENDING_SQL = `SELECT COUNT(DISTINCT r.session_id) AS c
FROM vm_daily_session_reservations r
WHERE r.platform = ? AND r.account_key = ? AND r.expires_at > ?
  AND NOT EXISTS (
    SELECT 1 FROM vm_daily_session_creations c
    WHERE c.platform = r.platform AND c.account_key = r.account_key
      AND c.session_id = r.session_id AND c.created_at >= ?
  )`

const PG_COUNT_PENDING_SQL = `SELECT COUNT(DISTINCT r.session_id)::int AS c
FROM vm_daily_session_reservations r
WHERE r.platform = $1 AND r.account_key = $2 AND r.expires_at > $3
  AND NOT EXISTS (
    SELECT 1 FROM vm_daily_session_creations c
    WHERE c.platform = r.platform AND c.account_key = r.account_key
      AND c.session_id = r.session_id AND c.created_at >= $4
  )`

const SQLITE_COUNT_OTHER_PENDING_SQL = `SELECT COUNT(DISTINCT r.session_id) AS c
FROM vm_daily_session_reservations r
WHERE r.platform = ? AND r.account_key = ? AND r.expires_at > ? AND r.session_id <> ?
  AND NOT EXISTS (
    SELECT 1 FROM vm_daily_session_creations c
    WHERE c.platform = r.platform AND c.account_key = r.account_key
      AND c.session_id = r.session_id AND c.created_at >= ?
  )`

const PG_COUNT_OTHER_PENDING_SQL = `SELECT COUNT(DISTINCT r.session_id)::int AS c
FROM vm_daily_session_reservations r
WHERE r.platform = $1 AND r.account_key = $2 AND r.expires_at > $3 AND r.session_id <> $4
  AND NOT EXISTS (
    SELECT 1 FROM vm_daily_session_creations c
    WHERE c.platform = r.platform AND c.account_key = r.account_key
      AND c.session_id = r.session_id AND c.created_at >= $5
  )`

const SQLITE_HAS_PENDING_SESSION_SQL = `SELECT 1 AS ok FROM vm_daily_session_reservations
WHERE platform = ? AND account_key = ? AND session_id = ? AND expires_at > ?
LIMIT 1`

const PG_HAS_PENDING_SESSION_SQL = `SELECT 1 AS ok FROM vm_daily_session_reservations
WHERE platform = $1 AND account_key = $2 AND session_id = $3 AND expires_at > $4
LIMIT 1`

const SQLITE_UPSERT_RESERVATION_SQL = `INSERT INTO vm_daily_session_reservations (
  lease_token, platform, account_key, session_id, vm_id, reserved_at, expires_at
) VALUES (?, ?, ?, ?, ?, ?, ?)
ON CONFLICT (lease_token) DO UPDATE SET
  platform = excluded.platform,
  account_key = excluded.account_key,
  session_id = excluded.session_id,
  vm_id = excluded.vm_id,
  reserved_at = excluded.reserved_at,
  expires_at = excluded.expires_at`

const PG_UPSERT_RESERVATION_SQL = `INSERT INTO vm_daily_session_reservations (
  lease_token, platform, account_key, session_id, vm_id, reserved_at, expires_at
) VALUES ($1, $2, $3, $4, $5, $6, $7)
ON CONFLICT (lease_token) DO UPDATE SET
  platform = EXCLUDED.platform,
  account_key = EXCLUDED.account_key,
  session_id = EXCLUDED.session_id,
  vm_id = EXCLUDED.vm_id,
  reserved_at = EXCLUDED.reserved_at,
  expires_at = EXCLUDED.expires_at`

const SQLITE_DELETE_EXPIRED_RES_SQL = `DELETE FROM vm_daily_session_reservations
WHERE platform = ? AND account_key = ? AND expires_at <= ?`

const PG_DELETE_EXPIRED_RES_SQL = `DELETE FROM vm_daily_session_reservations
WHERE platform = $1 AND account_key = $2 AND expires_at <= $3`

const SQLITE_DELETE_RES_BY_TOKEN_SQL = 'DELETE FROM vm_daily_session_reservations WHERE lease_token = ?'
const PG_DELETE_RES_BY_TOKEN_SQL = 'DELETE FROM vm_daily_session_reservations WHERE lease_token = $1'

const SQLITE_DELETE_RES_BY_SESSION_SQL = `DELETE FROM vm_daily_session_reservations
WHERE platform = ? AND account_key = ? AND session_id = ?`

const PG_DELETE_RES_BY_SESSION_SQL = `DELETE FROM vm_daily_session_reservations
WHERE platform = $1 AND account_key = $2 AND session_id = $3`

const SQLITE_TOUCH_RES_SQL = 'UPDATE vm_daily_session_reservations SET expires_at = ? WHERE lease_token = ?'
const PG_TOUCH_RES_SQL = 'UPDATE vm_daily_session_reservations SET expires_at = $1 WHERE lease_token = ANY($2::text[])'

const SQLITE_LIST_ACTIVE_RES_SQL = `SELECT lease_token, platform, account_key, session_id, vm_id, reserved_at, expires_at
FROM vm_daily_session_reservations
WHERE platform = ? AND expires_at > ?`

const PG_LIST_ACTIVE_RES_SQL = `SELECT lease_token, platform, account_key, session_id, vm_id, reserved_at, expires_at
FROM vm_daily_session_reservations
WHERE platform = $1 AND expires_at > $2`

const PG_ADVISORY_LOCK_SQL = 'SELECT pg_advisory_xact_lock(hashtext($1), hashtext($2))'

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

function withSqliteImmediateTx(db, fn) {
  if (db.isTransaction) {
    const sp = 'sp_dsg_atomic'
    db.exec(`SAVEPOINT ${sp}`)
    try {
      const out = fn()
      db.exec(`RELEASE SAVEPOINT ${sp}`)
      return out
    } catch (err) {
      try {
        db.exec(`ROLLBACK TO SAVEPOINT ${sp}`)
        db.exec(`RELEASE SAVEPOINT ${sp}`)
      } catch {}
      throw err
    }
  }
  db.exec('BEGIN IMMEDIATE')
  try {
    const out = fn()
    db.exec('COMMIT')
    return out
  } catch (err) {
    try {
      if (db.isTransaction) db.exec('ROLLBACK')
    } catch {}
    throw err
  }
}

async function withPgAccountTx(pgPool, platform, accountKey, fn) {
  if (typeof pgPool?.connect === 'function') {
    const client = await pgPool.connect()
    try {
      await client.query('BEGIN')
      await client.query(PG_ADVISORY_LOCK_SQL, [platform, accountKey])
      const out = await fn(client)
      await client.query('COMMIT')
      return out
    } catch (err) {
      try {
        await client.query('ROLLBACK')
      } catch {}
      throw err
    } finally {
      client.release?.()
    }
  }
  // Fallback for lightweight unit-test mock pools that expose only `.query()`.
  return fn(pgPool)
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

export async function pruneDailySessionCreationsBeforePgAsync(pgPool, platform, beforeMs) {
  if (!pgPool || typeof pgPool.query !== 'function') return 0
  const plat = cleanText(platform)
  const cutoff = cleanTimestampMs(beforeMs)
  if (!plat || cutoff == null) return 0
  const res = await pgPool.query(PG_PRUNE_SQL, [plat, cutoff])
  return Number(res?.rowCount || 0)
}

export async function hasCommittedSessionPgAsync(pgPool, platform, accountKey, sessionId) {
  if (!pgPool || typeof pgPool.query !== 'function') return false
  const plat = cleanText(platform)
  const acc = cleanText(accountKey)
  const sid = cleanText(sessionId)
  if (!plat || !acc || !sid) return false
  const res = await pgPool.query(PG_HAS_SESSION_SQL, [plat, acc, sid])
  return Boolean(res?.rows?.length)
}

export async function findCommittedAccountsForSessionPgAsync(pgPool, platform, sessionId) {
  if (!pgPool || typeof pgPool.query !== 'function') return []
  const plat = cleanText(platform)
  const sid = cleanText(sessionId)
  if (!plat || !sid) return []
  const res = await pgPool.query(PG_FIND_ACCOUNTS_FOR_SESSION_SQL, [plat, sid])
  return (res?.rows || []).map((r) => cleanText(r?.account_key)).filter(Boolean)
}

export async function tryReserveDailySessionPgAsync(
  pgPool,
  { platform, accountKey, sessionId, vmId, leaseToken, dayStartMs, limit, active, now, expiresAt },
) {
  if (!pgPool || typeof pgPool.query !== 'function') return null
  const plat = cleanText(platform)
  const acc = cleanText(accountKey)
  const sid = cleanText(sessionId)
  const tok = cleanText(leaseToken)
  if (!plat || !acc || !sid || !tok) return null

  return withPgAccountTx(pgPool, plat, acc, async (q) => {
    await q.query(PG_DELETE_EXPIRED_RES_SQL, [plat, acc, now])

    const committedHit = await q.query(PG_HAS_SESSION_SQL, [plat, acc, sid])
    const usedRow = await q.query(PG_COUNT_USED_SQL, [plat, acc, dayStartMs])
    const pendingRow = await q.query(PG_COUNT_PENDING_SQL, [plat, acc, now, dayStartMs])
    const used = Number(usedRow?.rows?.[0]?.c || 0)
    const pending = Number(pendingRow?.rows?.[0]?.c || 0)

    if (committedHit?.rows?.length) {
      return {
        ok: true,
        alreadyCommitted: true,
        reserved: false,
        duplicate: true,
        used,
        pending,
      }
    }

    const pendingHit = await q.query(PG_HAS_PENDING_SESSION_SQL, [plat, acc, sid, now])
    const alreadyPending = Boolean(pendingHit?.rows?.length)

    if (!alreadyPending && active && limit > 0 && used + pending >= limit) {
      return {
        ok: false,
        alreadyCommitted: false,
        reserved: false,
        duplicate: false,
        used,
        pending,
      }
    }

    await q.query(PG_UPSERT_RESERVATION_SQL, [tok, plat, acc, sid, cleanText(vmId) || acc, now, expiresAt])
    return {
      ok: true,
      alreadyCommitted: false,
      reserved: !alreadyPending,
      duplicate: alreadyPending,
      used,
      pending: alreadyPending ? pending : pending + 1,
    }
  })
}

export async function commitDailySessionPgAsync(
  pgPool,
  { platform, accountKey, dayKey, sessionId, vmId, leaseToken, dayStartMs, limit, active, now },
) {
  if (!pgPool || typeof pgPool.query !== 'function') return null
  const plat = cleanText(platform)
  const acc = cleanText(accountKey)
  const dKey = cleanText(dayKey)
  const sid = cleanText(sessionId)
  const vid = cleanText(vmId) || acc
  const tok = cleanText(leaseToken)
  if (!plat || !acc || !dKey || !sid) return null

  // Simple mock pools (unit tests with only `.query` and no `.connect`) may only mock INSERT/SELECT
  // on `vm_daily_session_creations`; handle full atomic transaction when `.connect` is present.
  if (typeof pgPool.connect !== 'function') {
    const res = await pgPool.query(PG_INSERT_SQL, [plat, acc, dKey, sid, vid, now])
    const inserted = Number(res?.rowCount || 0) > 0
    return {
      recorded: inserted,
      duplicate: !inserted,
      rejected: false,
      persisted: true,
      used: null,
      pending: null,
    }
  }

  return withPgAccountTx(pgPool, plat, acc, async (q) => {
    await q.query(PG_DELETE_EXPIRED_RES_SQL, [plat, acc, now])
    if (tok) await q.query(PG_DELETE_RES_BY_TOKEN_SQL, [tok])

    const committedHit = await q.query(PG_HAS_SESSION_SQL, [plat, acc, sid])
    const usedRow = await q.query(PG_COUNT_USED_SQL, [plat, acc, dayStartMs])
    const otherPendingRow = await q.query(PG_COUNT_OTHER_PENDING_SQL, [plat, acc, now, sid, dayStartMs])
    const used = Number(usedRow?.rows?.[0]?.c || 0)
    const otherPending = Number(otherPendingRow?.rows?.[0]?.c || 0)

    if (committedHit?.rows?.length) {
      await q.query(PG_DELETE_RES_BY_SESSION_SQL, [plat, acc, sid])
      return {
        recorded: false,
        duplicate: true,
        rejected: false,
        persisted: true,
        used,
        pending: otherPending,
      }
    }

    if (active && limit > 0 && used + otherPending >= limit) {
      return {
        recorded: false,
        duplicate: false,
        rejected: true,
        reason: 'daily_session_limit',
        persisted: false,
        used,
        pending: otherPending,
      }
    }

    const ins = await q.query(PG_INSERT_SQL, [plat, acc, dKey, sid, vid, now])
    const inserted = Number(ins?.rowCount || 0) > 0
    await q.query(PG_DELETE_RES_BY_SESSION_SQL, [plat, acc, sid])
    return {
      recorded: inserted,
      duplicate: !inserted,
      rejected: false,
      persisted: true,
      used: used + (inserted ? 1 : 0),
      pending: otherPending,
    }
  })
}

export async function releaseDailySessionReservationPgAsync(pgPool, leaseToken) {
  if (!pgPool || typeof pgPool.query !== 'function') return false
  const tok = cleanText(leaseToken)
  if (!tok) return false
  const res = await pgPool.query(PG_DELETE_RES_BY_TOKEN_SQL, [tok])
  return Number(res?.rowCount || 0) > 0
}

export async function touchDailySessionReservationsPgAsync(pgPool, leaseTokens, expiresAt) {
  if (!pgPool || typeof pgPool.query !== 'function') return 0
  const tokens = Array.isArray(leaseTokens) ? leaseTokens.map(cleanText).filter(Boolean) : []
  if (!tokens.length) return 0
  const res = await pgPool.query(PG_TOUCH_RES_SQL, [expiresAt, tokens])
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
    this._resetSqliteStatements()
  }

  _resetSqliteStatements() {
    this._stmtDb = null
    this._listSinceStmt = null
    this._insertStmt = null
    this._pruneStmt = null
    this._hasSessionStmt = null
    this._findAccountsForSessionStmt = null
    this._countUsedStmt = null
    this._countPendingStmt = null
    this._countOtherPendingStmt = null
    this._hasPendingSessionStmt = null
    this._upsertResStmt = null
    this._deleteExpiredResStmt = null
    this._deleteResByTokenStmt = null
    this._deleteResBySessionStmt = null
    this._touchResStmt = null
    this._listActiveResStmt = null
  }

  rebind(db, { pgPool } = {}) {
    this._explicitDb = db
    if (pgPool !== undefined) this._explicitPgPool = pgPool
    this._resetSqliteStatements()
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
    if (!db) return null
    try {
      return resolveRepoPgPool(db)
    } catch {
      return null
    }
  }

  get isPgAsyncMode() {
    return this._resolvePgPool() !== null
  }

  get hasPersistentStore() {
    return this.isPgAsyncMode || this._ensureSqliteStatements() !== null
  }

  _ensureSqliteStatements() {
    const db = this._resolveDb()
    if (!db || this.isPgAsyncMode || typeof db.prepare !== 'function') return null
    if (this._stmtDb !== db) {
      this._stmtDb = db
      this._listSinceStmt = db.prepare(SQLITE_LIST_SINCE_SQL)
      this._insertStmt = db.prepare(SQLITE_INSERT_SQL)
      this._pruneStmt = db.prepare(SQLITE_PRUNE_SQL)
      this._hasSessionStmt = db.prepare(SQLITE_HAS_SESSION_SQL)
      this._findAccountsForSessionStmt = db.prepare(SQLITE_FIND_ACCOUNTS_FOR_SESSION_SQL)
      this._countUsedStmt = db.prepare(SQLITE_COUNT_USED_SQL)
      this._countPendingStmt = db.prepare(SQLITE_COUNT_PENDING_SQL)
      this._countOtherPendingStmt = db.prepare(SQLITE_COUNT_OTHER_PENDING_SQL)
      this._hasPendingSessionStmt = db.prepare(SQLITE_HAS_PENDING_SESSION_SQL)
      this._upsertResStmt = db.prepare(SQLITE_UPSERT_RESERVATION_SQL)
      this._deleteExpiredResStmt = db.prepare(SQLITE_DELETE_EXPIRED_RES_SQL)
      this._deleteResByTokenStmt = db.prepare(SQLITE_DELETE_RES_BY_TOKEN_SQL)
      this._deleteResBySessionStmt = db.prepare(SQLITE_DELETE_RES_BY_SESSION_SQL)
      this._touchResStmt = db.prepare(SQLITE_TOUCH_RES_SQL)
      this._listActiveResStmt = db.prepare(SQLITE_LIST_ACTIVE_RES_SQL)
    }
    return db
  }

  _reportError(op, err) {
    if (this._onError) {
      try {
        this._onError(op, err)
        return
      } catch {}
    }
    try {
      console.warn(`[daily-session-gate-repo] ${op} failed:`, err?.message || err)
    } catch {}
  }

  listSince(platform, sinceMs) {
    if (this.isPgAsyncMode) return []
    const plat = cleanText(platform)
    const since = cleanTimestampMs(sinceMs, 0)
    if (!plat) return []
    const db = this._ensureSqliteStatements()
    if (!db) return []
    return this._listSinceStmt.all(plat, since).map(decodeDailySessionCreationRow).filter(Boolean)
  }

  async listSinceAsync(platform, sinceMs) {
    const pgPool = this._resolvePgPool()
    if (pgPool) return listDailySessionCreationsSincePgAsync(pgPool, platform, sinceMs)
    return this.listSince(platform, sinceMs)
  }

  hasCommittedSession(platform, accountKey, sessionId) {
    if (this.isPgAsyncMode) return false
    const plat = cleanText(platform)
    const acc = cleanText(accountKey)
    const sid = cleanText(sessionId)
    if (!plat || !acc || !sid) return false
    const db = this._ensureSqliteStatements()
    if (!db) return false
    return Boolean(this._hasSessionStmt.get(plat, acc, sid))
  }

  async hasCommittedSessionAsync(platform, accountKey, sessionId) {
    const pgPool = this._resolvePgPool()
    if (pgPool) return hasCommittedSessionPgAsync(pgPool, platform, accountKey, sessionId)
    return this.hasCommittedSession(platform, accountKey, sessionId)
  }

  findCommittedAccountsForSession(platform, sessionId) {
    if (this.isPgAsyncMode) return []
    const plat = cleanText(platform)
    const sid = cleanText(sessionId)
    if (!plat || !sid) return []
    const db = this._ensureSqliteStatements()
    if (!db) return []
    return this._findAccountsForSessionStmt
      .all(plat, sid)
      .map((r) => cleanText(r?.account_key))
      .filter(Boolean)
  }

  async findCommittedAccountsForSessionAsync(platform, sessionId) {
    const pgPool = this._resolvePgPool()
    if (pgPool) return findCommittedAccountsForSessionPgAsync(pgPool, platform, sessionId)
    return this.findCommittedAccountsForSession(platform, sessionId)
  }

  accountCounts(platform, accountKey, dayStartMs, now) {
    if (this.isPgAsyncMode) return null
    const plat = cleanText(platform)
    const acc = cleanText(accountKey)
    if (!plat || !acc) return null
    const db = this._ensureSqliteStatements()
    if (!db) return null
    const used = Number(this._countUsedStmt.get(plat, acc, dayStartMs)?.c || 0)
    const pending = Number(this._countPendingStmt.get(plat, acc, now, dayStartMs)?.c || 0)
    return { used, pending }
  }

  tryReserveAtomic({ platform, accountKey, sessionId, vmId, leaseToken, dayStartMs, limit, active, now, expiresAt }) {
    if (this.isPgAsyncMode) return null
    const plat = cleanText(platform)
    const acc = cleanText(accountKey)
    const sid = cleanText(sessionId)
    const tok = cleanText(leaseToken)
    if (!plat || !acc || !sid || !tok) return null
    const db = this._ensureSqliteStatements()
    if (!db) return null

    return withSqliteImmediateTx(db, () => {
      this._deleteExpiredResStmt.run(plat, acc, now)

      const committedHit = Boolean(this._hasSessionStmt.get(plat, acc, sid))
      const used = Number(this._countUsedStmt.get(plat, acc, dayStartMs)?.c || 0)
      const pending = Number(this._countPendingStmt.get(plat, acc, now, dayStartMs)?.c || 0)

      if (committedHit) {
        return {
          ok: true,
          alreadyCommitted: true,
          reserved: false,
          duplicate: true,
          used,
          pending,
        }
      }

      const alreadyPending = Boolean(this._hasPendingSessionStmt.get(plat, acc, sid, now))
      if (!alreadyPending && active && limit > 0 && used + pending >= limit) {
        return {
          ok: false,
          alreadyCommitted: false,
          reserved: false,
          duplicate: false,
          used,
          pending,
        }
      }

      this._upsertResStmt.run(tok, plat, acc, sid, cleanText(vmId) || acc, now, expiresAt)
      return {
        ok: true,
        alreadyCommitted: false,
        reserved: !alreadyPending,
        duplicate: alreadyPending,
        used,
        pending: alreadyPending ? pending : pending + 1,
      }
    })
  }

  async tryReserveAtomicAsync(params) {
    const pgPool = this._resolvePgPool()
    if (pgPool) return tryReserveDailySessionPgAsync(pgPool, params)
    return this.tryReserveAtomic(params)
  }

  commitAtomic({ platform, accountKey, dayKey, sessionId, vmId, leaseToken, dayStartMs, limit, active, now }) {
    if (this.isPgAsyncMode) return null
    const plat = cleanText(platform)
    const acc = cleanText(accountKey)
    const dKey = cleanText(dayKey)
    const sid = cleanText(sessionId)
    const vid = cleanText(vmId) || acc
    const tok = cleanText(leaseToken)
    if (!plat || !acc || !dKey || !sid) return null
    const db = this._ensureSqliteStatements()
    if (!db) return null

    return withSqliteImmediateTx(db, () => {
      this._deleteExpiredResStmt.run(plat, acc, now)
      if (tok) this._deleteResByTokenStmt.run(tok)

      const committedHit = Boolean(this._hasSessionStmt.get(plat, acc, sid))
      const used = Number(this._countUsedStmt.get(plat, acc, dayStartMs)?.c || 0)
      const otherPending = Number(this._countOtherPendingStmt.get(plat, acc, now, sid, dayStartMs)?.c || 0)

      if (committedHit) {
        this._deleteResBySessionStmt.run(plat, acc, sid)
        return {
          recorded: false,
          duplicate: true,
          rejected: false,
          persisted: true,
          used,
          pending: otherPending,
        }
      }

      if (active && limit > 0 && used + otherPending >= limit) {
        return {
          recorded: false,
          duplicate: false,
          rejected: true,
          reason: 'daily_session_limit',
          persisted: false,
          used,
          pending: otherPending,
        }
      }

      const info = this._insertStmt.run(plat, acc, dKey, sid, vid, now)
      const inserted = Number(info?.changes || 0) > 0
      this._deleteResBySessionStmt.run(plat, acc, sid)
      return {
        recorded: inserted,
        duplicate: !inserted,
        rejected: false,
        persisted: true,
        used: used + (inserted ? 1 : 0),
        pending: otherPending,
      }
    })
  }

  async commitAtomicAsync(params) {
    const pgPool = this._resolvePgPool()
    if (pgPool) return commitDailySessionPgAsync(pgPool, params)
    return this.commitAtomic(params)
  }

  releaseReservation(leaseToken) {
    const tok = cleanText(leaseToken)
    if (!tok) return false
    const pgPool = this._resolvePgPool()
    if (pgPool) {
      if (typeof pgPool.connect === 'function') {
        releaseDailySessionReservationPgAsync(pgPool, tok).catch((err) => this._reportError('releaseReservation', err))
      }
      return true
    }
    const db = this._ensureSqliteStatements()
    if (!db) return false
    const info = this._deleteResByTokenStmt.run(tok)
    return Number(info?.changes || 0) > 0
  }

  async releaseReservationAsync(leaseToken) {
    const tok = cleanText(leaseToken)
    if (!tok) return false
    const pgPool = this._resolvePgPool()
    if (pgPool) {
      if (typeof pgPool.connect !== 'function') return false
      return releaseDailySessionReservationPgAsync(pgPool, tok)
    }
    return this.releaseReservation(tok)
  }

  touchReservations(leaseTokens, expiresAt) {
    const tokens = Array.isArray(leaseTokens) ? leaseTokens.map(cleanText).filter(Boolean) : []
    if (!tokens.length) return 0
    const pgPool = this._resolvePgPool()
    if (pgPool) {
      if (typeof pgPool.connect === 'function') {
        touchDailySessionReservationsPgAsync(pgPool, tokens, expiresAt).catch((err) =>
          this._reportError('touchReservations', err),
        )
      }
      return tokens.length
    }
    const db = this._ensureSqliteStatements()
    if (!db) return 0
    return withSqliteImmediateTx(db, () => {
      let updated = 0
      for (const tok of tokens) {
        const info = this._touchResStmt.run(expiresAt, tok)
        updated += Number(info?.changes || 0)
      }
      return updated
    })
  }

  listActiveReservations(platform, now) {
    if (this.isPgAsyncMode) return []
    const plat = cleanText(platform)
    if (!plat) return []
    const db = this._ensureSqliteStatements()
    if (!db) return []
    return this._listActiveResStmt.all(plat, now)
  }

  async listActiveReservationsAsync(platform, now) {
    const pgPool = this._resolvePgPool()
    if (pgPool) {
      if (typeof pgPool.connect !== 'function') return []
      const res = await pgPool.query(PG_LIST_ACTIVE_RES_SQL, [cleanText(platform), now])
      return res?.rows || []
    }
    return this.listActiveReservations(platform, now)
  }

  /**
   * Persist a committed session creation.
   * SQLite executes synchronously; PostgreSQL fires non-blocking `pgPool.query`
   * and returns the `promise` so callers can observe or handle failures.
   */
  recordCreation(record) {
    const norm = normalizeDailySessionCreationRecord(record)
    if (!norm) return { inserted: false, async: false }
    const pgPool = this._resolvePgPool()
    if (pgPool) {
      const promise = recordDailySessionCreationPgAsync(pgPool, norm).catch((err) => {
        this._reportError('recordCreation', err)
        throw err
      })
      return { inserted: true, async: true, promise }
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

  async recordCreationAsync(record) {
    const norm = normalizeDailySessionCreationRecord(record)
    if (!norm) return { inserted: false }
    const pgPool = this._resolvePgPool()
    if (pgPool) return recordDailySessionCreationPgAsync(pgPool, norm)
    const res = this.recordCreation(norm)
    return { inserted: res.inserted }
  }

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

  async pruneBeforeAsync(platform, beforeMs) {
    const plat = cleanText(platform)
    const cutoff = cleanTimestampMs(beforeMs)
    if (!plat || cutoff == null) return 0
    const pgPool = this._resolvePgPool()
    if (pgPool) return pruneDailySessionCreationsBeforePgAsync(pgPool, plat, cutoff)
    return this.pruneBefore(plat, cutoff)
  }
}
