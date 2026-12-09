/**
 * Repository for console user records.
 *
 * Superset of the old PanelUsersRepo contract: console operators are now
 * first-class users with balance/concurrency. `enabled` is projected from
 * status ('active' ↔ enabled) so panel-users.mjs keeps its record shape.
 * Soft delete: rows with deleted_at are invisible to every query here.
 */

import { DB_INSTANCE_ID, getDb, isDbOpen } from '../database.mjs'
import { resolveRepoPgPool } from '../pg/repo-helper.mjs'
import { getCacheRuntime, notifyDbTablesMutated } from '../../cache/index.mjs'

const USER_CACHE_TTL_MS = 60_000
let lastPrimaryDbId = null
const untaggedDbIds = new WeakMap()
let untaggedDbSeq = 0

function resolveIsolatedDbId(db) {
  if (!db || (typeof db !== 'object' && typeof db !== 'function')) return 'isolated'
  if (db[DB_INSTANCE_ID]) return String(db[DB_INSTANCE_ID])
  let id = untaggedDbIds.get(db)
  if (!id) {
    id = `isolated-${++untaggedDbSeq}`
    untaggedDbIds.set(db, id)
  }
  return id
}

function cloneRec(rec) {
  return rec ? { ...rec } : null
}

function resolveCacheScope(db) {
  const primary = isDbOpen() && db === getDb()
  if (!primary) {
    return { primary: false, prefix: `${resolveIsolatedDbId(db)}:` }
  }
  const dbId = db?.[DB_INSTANCE_ID] || null
  if (dbId && lastPrimaryDbId && dbId !== lastPrimaryDbId) {
    getCacheRuntime()
      .entity.invalidateUsers()
      .catch(() => {})
  }
  if (dbId) lastPrimaryDbId = dbId
  return { primary: true, prefix: '' }
}

const COLUMNS = [
  'id',
  'email',
  'username',
  'password_hash',
  'role',
  'balance',
  'concurrency',
  'vm_create_quota',
  'status',
  'notes',
  'last_login_at',
  'last_active_at',
  'created_at',
  'updated_at',
  'deleted_at',
]

function toFiniteNumber(val, fallback = 0) {
  if (val == null || val === '' || typeof val === 'boolean') return fallback
  const n = Number(val)
  return Number.isFinite(n) ? n : fallback
}

function toPgInt32(val, fallback = 0) {
  if (val == null || val === '' || typeof val === 'boolean') return fallback
  const n = Number(val)
  if (!Number.isFinite(n)) return fallback
  const t = Math.trunc(n)
  if (t < -2147483648 || t > 2147483647) return fallback
  return t
}

function rowToRec(row) {
  if (!row) return null
  return {
    id: row.id,
    email: row.email,
    username: row.username,
    password_hash: row.password_hash,
    role: row.role,
    balance: toFiniteNumber(row.balance, 0),
    concurrency: toPgInt32(row.concurrency, 0),
    vm_create_quota: toPgInt32(row.vm_create_quota, 0),
    status: row.status,
    enabled: row.status === 'active',
    notes: row.notes ?? '',
    last_login_at: row.last_login_at,
    last_active_at: row.last_active_at,
    created_at: row.created_at,
    updated_at: row.updated_at,
  }
}

function statusOf(rec) {
  // explicit boolean `enabled` wins over a stale status carried on the record
  if (typeof rec.enabled === 'boolean') return rec.enabled ? 'active' : 'disabled'
  return rec.status ?? 'active'
}

function valueForColumn(rec, c) {
  if (c === 'username') return rec.username == null ? null : String(rec.username).trim()
  if (c === 'email') {
    const rawEmail = rec.email == null ? '' : String(rec.email).trim()
    if (rawEmail) return rawEmail
    const uname = rec.username == null ? '' : String(rec.username).trim()
    return `${uname}@panel.local`
  }
  if (c === 'role') {
    const rawRole = rec.role == null ? '' : String(rec.role).trim()
    return rawRole || 'user'
  }
  if (c === 'status') return statusOf(rec)
  if (c === 'balance') return toFiniteNumber(rec.balance, 0)
  if (c === 'concurrency') return toPgInt32(rec.concurrency, 5)
  if (c === 'vm_create_quota') return toPgInt32(rec.vm_create_quota, 0)
  if (c === 'notes') return rec.notes == null ? '' : String(rec.notes)
  if (c === 'deleted_at') return null
  return rec[c] ?? null
}

const UPDATE_COLUMNS = COLUMNS.filter((c) => c !== 'id' && c !== 'balance' && c !== 'deleted_at')
const PG_INSERT_SQL = `INSERT INTO users (${COLUMNS.join(', ')}) VALUES (${COLUMNS.map((_, i) => `$${i + 1}`).join(', ')}) RETURNING *`
const PG_UPDATE_SQL = `UPDATE users SET ${UPDATE_COLUMNS.map((c, i) => `${c} = $${i + 1}`).join(', ')} WHERE id = $${UPDATE_COLUMNS.length + 1} AND deleted_at IS NULL RETURNING *`

export class UsersRepo {
  constructor(db = getDb(), { pgPool = null } = {}) {
    this.db = db
    this._pgPool = pgPool || null
    this._list = db.prepare('SELECT * FROM users WHERE deleted_at IS NULL ORDER BY created_at, username')
    this._get = db.prepare('SELECT * FROM users WHERE id = ? AND deleted_at IS NULL')
    this._getByName = db.prepare('SELECT * FROM users WHERE LOWER(username) = LOWER(?) AND deleted_at IS NULL')
    this._insert = db.prepare(`
      INSERT INTO users (${COLUMNS.join(', ')})
      VALUES (${COLUMNS.map(() => '?').join(', ')})
    `)
    this._softDelete = db.prepare('UPDATE users SET deleted_at = ?, updated_at = ? WHERE id = ? AND deleted_at IS NULL')
    this._countRole = db.prepare(
      "SELECT COUNT(*) AS c FROM users WHERE role = ? AND status = 'active' AND deleted_at IS NULL",
    )
    this._addBalance = db.prepare(
      'UPDATE users SET balance = balance + ?, updated_at = ? WHERE id = ? AND deleted_at IS NULL',
    )
    this._touchLastLogin = db.prepare('UPDATE users SET last_login_at = ? WHERE id = ? AND deleted_at IS NULL')
  }

  _resolvePgPool() {
    return resolveRepoPgPool(this.db, this._pgPool)
  }

  list() {
    return this._list.all().map(rowToRec)
  }

  async listAsync() {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.list()
    const res = await pgPool.query('SELECT * FROM users WHERE deleted_at IS NULL ORDER BY created_at, username')
    return (res?.rows || []).map(rowToRec)
  }

  _cacheKeyId(id) {
    const { prefix } = resolveCacheScope(this.db)
    return `${prefix}${String(id)}`
  }

  _cacheKeyUsername(username) {
    const { prefix } = resolveCacheScope(this.db)
    return `${prefix}${String(username || '')
      .trim()
      .toLowerCase()}`
  }

  invalidateUser({ id = null, username = null, prevUsername = null } = {}, { notifyTable = true } = {}) {
    const { primary, prefix } = resolveCacheScope(this.db)
    const entity = getCacheRuntime().entity
    const norm = String(username || '')
      .trim()
      .toLowerCase()
    const prevNorm = String(prevUsername || '')
      .trim()
      .toLowerCase()
    const cacheId = id ? `${prefix}${String(id)}` : null
    const cacheName = norm ? `${prefix}${norm}` : null
    if (cacheId || cacheName) {
      entity.invalidateUser({ id: cacheId, username: cacheName }).catch(() => {})
    }
    if (prevNorm && prevNorm !== norm) {
      entity.invalidateUser({ username: `${prefix}${prevNorm}` }).catch(() => {})
    }
    if (notifyTable && primary) {
      notifyDbTablesMutated(['users'])
    }
  }

  getById(id) {
    if (!id) return null
    const key = this._cacheKeyId(id)
    const val = getCacheRuntime().entity.getPanelUserByIdSync(key, () => rowToRec(this._get.get(id)), {
      ttlMs: USER_CACHE_TTL_MS,
    })
    return cloneRec(val)
  }

  async getByIdAsync(id) {
    if (!id) return null
    const key = this._cacheKeyId(id)
    const pgPool = this._resolvePgPool()
    const val = await getCacheRuntime().entity.getPanelUserById(
      key,
      async () => {
        if (pgPool) {
          const res = await pgPool.query('SELECT * FROM users WHERE id = $1 AND deleted_at IS NULL', [id])
          return rowToRec(res?.rows?.[0] || null)
        }
        return rowToRec(this._get.get(id))
      },
      { ttlMs: USER_CACHE_TTL_MS },
    )
    return cloneRec(val)
  }

  getByUsername(username) {
    const trimmed = String(username || '').trim()
    if (!trimmed) return null
    const key = this._cacheKeyUsername(trimmed)
    const val = getCacheRuntime().entity.getPanelUserByUsernameSync(key, () => rowToRec(this._getByName.get(trimmed)), {
      ttlMs: USER_CACHE_TTL_MS,
    })
    return cloneRec(val)
  }

  async getByUsernameAsync(username) {
    const trimmed = String(username || '').trim()
    if (!trimmed) return null
    const key = this._cacheKeyUsername(trimmed)
    const pgPool = this._resolvePgPool()
    const val = await getCacheRuntime().entity.getPanelUserByUsername(
      key,
      async () => {
        if (pgPool) {
          const res = await pgPool.query(
            'SELECT * FROM users WHERE LOWER(username) = LOWER($1) AND deleted_at IS NULL',
            [trimmed],
          )
          return rowToRec(res?.rows?.[0] || null)
        }
        return rowToRec(this._getByName.get(trimmed))
      },
      { ttlMs: USER_CACHE_TTL_MS },
    )
    return cloneRec(val)
  }

  insert(rec) {
    this._insert.run(...COLUMNS.map((c) => valueForColumn(rec, c)))
    this.invalidateUser({ id: rec.id, username: rec.username })
    return this.getById(rec.id)
  }

  async insertAsync(rec) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.insert(rec)
    const res = await pgPool.query(
      PG_INSERT_SQL,
      COLUMNS.map((c) => valueForColumn(rec, c)),
    )
    const created = rowToRec(res?.rows?.[0] || null)
    this.invalidateUser({ id: rec.id, username: created?.username ?? rec.username })
    return created
  }

  update(rec) {
    const prev = this.getById(rec.id)
    const sql = `UPDATE users SET ${UPDATE_COLUMNS.map((c) => `${c} = ?`).join(', ')} WHERE id = ? AND deleted_at IS NULL`
    this.db.prepare(sql).run(...UPDATE_COLUMNS.map((c) => valueForColumn(rec, c)), rec.id)
    this.invalidateUser({ id: rec.id, username: rec.username, prevUsername: prev?.username })
    return this.getById(rec.id)
  }

  async updateAsync(rec) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.update(rec)
    const prev = await this.getByIdAsync(rec.id)
    const res = await pgPool.query(PG_UPDATE_SQL, [...UPDATE_COLUMNS.map((c) => valueForColumn(rec, c)), rec.id])
    const updated = rowToRec(res?.rows?.[0] || null)
    this.invalidateUser({ id: rec.id, username: updated?.username ?? rec.username, prevUsername: prev?.username })
    return updated
  }

  /** Record a sign-in timestamp without touching balance, credentials, role, status, or updated_at. */
  touchLastLogin(id, lastLoginAt = new Date().toISOString()) {
    if (!id) return null
    const prev = this.getById(id)
    const changed = this._touchLastLogin.run(lastLoginAt, id).changes > 0
    if (!changed) return null
    this.invalidateUser({ id, username: prev?.username })
    return this.getById(id)
  }

  async touchLastLoginAsync(id, lastLoginAt = new Date().toISOString()) {
    if (!id) return null
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.touchLastLogin(id, lastLoginAt)
    const prev = await this.getByIdAsync(id)
    const res = await pgPool.query(
      'UPDATE users SET last_login_at = $1 WHERE id = $2 AND deleted_at IS NULL RETURNING *',
      [lastLoginAt, id],
    )
    const row = res?.rows?.[0] || null
    if (!row) return null
    this.invalidateUser({ id, username: row.username || prev?.username })
    return rowToRec(row)
  }

  /** Soft-delete the user by setting `deleted_at`. */
  remove(id) {
    const prev = this.getById(id)
    const now = new Date().toISOString()
    const changed = this._softDelete.run(now, now, id).changes > 0
    if (changed) {
      this.invalidateUser({ id, username: prev?.username })
    }
    return changed
  }

  async removeAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.remove(id)
    const prev = await this.getByIdAsync(id)
    const now = new Date().toISOString()
    const res = await pgPool.query(
      'UPDATE users SET deleted_at = $1, updated_at = $2 WHERE id = $3 AND deleted_at IS NULL',
      [now, now, id],
    )
    const changed = (res?.rowCount || 0) > 0
    if (changed) {
      this.invalidateUser({ id, username: prev?.username })
    }
    return changed
  }

  countEnabledRole(role) {
    const row = this._countRole.get(role)
    return Number(row?.c || 0)
  }

  async countEnabledRoleAsync(role) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.countEnabledRole(role)
    const res = await pgPool.query(
      "SELECT COUNT(*)::int AS c FROM users WHERE role = $1 AND status = 'active' AND deleted_at IS NULL",
      [role],
    )
    return Number(res?.rows?.[0]?.c || 0)
  }

  /** Atomic balance credit/debit (redeem, billing). Negative delta = charge. */
  addBalance(id, delta) {
    if (!id) return null
    const prev = this.getById(id)
    const d = toFiniteNumber(delta, 0)
    this._addBalance.run(d, new Date().toISOString(), id)
    this.invalidateUser({ id, username: prev?.username })
    return this.getById(id)
  }

  async addBalanceAsync(id, delta) {
    if (!id) return null
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.addBalance(id, delta)
    const prev = await this.getByIdAsync(id)
    const d = toFiniteNumber(delta, 0)
    const res = await pgPool.query(
      'UPDATE users SET balance = balance + $1, updated_at = $2 WHERE id = $3 AND deleted_at IS NULL RETURNING *',
      [d, new Date().toISOString(), id],
    )
    const updated = rowToRec(res?.rows?.[0] || null)
    this.invalidateUser({ id, username: updated?.username || prev?.username })
    return updated
  }
}
