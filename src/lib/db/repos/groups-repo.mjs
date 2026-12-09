/**
 * groups repository — fixed 2-row dictionary (coding=1 default, other=2).
 * No create/delete: the rows are seeded by migration 014. Panel may tune
 * rate_multiplier / rpm_limit / description / status.
 */

import { DB_INSTANCE_ID, getDb, isDbOpen } from '../database.mjs'
import { notifyPrimaryTablesMutated, resolveRepoPgPool } from '../pg/repo-helper.mjs'
import { getCacheRuntime } from '../../cache/index.mjs'

export const DEFAULT_GROUP_ID = 1

const EDITABLE = ['description', 'rate_multiplier', 'is_exclusive', 'rpm_limit', 'sort_order', 'status']

const PG_INT32_MAX = 2_147_483_647
const PG_INT32_MIN = -2_147_483_648

function normalizeGroupId(value) {
  if (typeof value === 'number') {
    return Number.isSafeInteger(value) && value >= 1 ? value : null
  }
  if (typeof value === 'bigint') {
    return value >= 1n && value <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(value) : null
  }
  if (typeof value === 'string') {
    const trimmed = value.trim()
    if (!/^\d+$/.test(trimmed)) return null
    const parsed = Number(trimmed)
    return Number.isSafeInteger(parsed) && parsed >= 1 ? parsed : null
  }
  return null
}

function toBool(value) {
  if (typeof value === 'boolean') return value
  if (typeof value === 'number') return value !== 0 && !Number.isNaN(value)
  if (typeof value === 'string') {
    const s = value.trim().toLowerCase()
    if (!s || s === '0' || s === 'false' || s === 'no' || s === 'off') return false
    if (s === '1' || s === 'true' || s === 'yes' || s === 'on') return true
    return Boolean(s)
  }
  return false
}

function normalizeRateMultiplier(value, fallback = 1) {
  if (value == null || typeof value === 'boolean') return fallback
  if (typeof value === 'string' && value.trim() === '') return fallback
  const n = Number(value)
  if (!Number.isFinite(n) || n < 0) return fallback
  return n === 0 ? 0 : n
}

function toPgNonNegInt32(value, fallback = 0) {
  if (value == null || typeof value === 'boolean') return fallback
  if (typeof value === 'string' && value.trim() === '') return fallback
  const n = Number(value)
  if (!Number.isFinite(n)) return fallback
  return Math.min(PG_INT32_MAX, Math.max(0, Math.trunc(n)))
}

function toPgInt32(value, fallback = 0) {
  if (value == null || typeof value === 'boolean') return fallback
  if (typeof value === 'string' && value.trim() === '') return fallback
  const n = Number(value)
  if (!Number.isFinite(n)) return fallback
  return Math.min(PG_INT32_MAX, Math.max(PG_INT32_MIN, Math.trunc(n)))
}

function valueForColumn(col, raw) {
  switch (col) {
    case 'description':
      return raw == null ? null : String(raw)
    case 'rate_multiplier':
      return normalizeRateMultiplier(raw, 1)
    case 'is_exclusive':
      return toBool(raw) ? 1 : 0
    case 'rpm_limit':
      return toPgNonNegInt32(raw, 0)
    case 'sort_order':
      return toPgInt32(raw, 0)
    case 'status':
      return String(raw ?? '').trim() || 'active'
    default:
      return raw
  }
}

function rowToRec(row) {
  if (!row) return null
  const gid = normalizeGroupId(row.id)
  return {
    id: gid ?? row.id,
    name: row.name,
    description: row.description,
    rate_multiplier: normalizeRateMultiplier(row.rate_multiplier, 1),
    is_exclusive: toBool(row.is_exclusive),
    platform: row.platform,
    rpm_limit: toPgNonNegInt32(row.rpm_limit, 0),
    sort_order: toPgInt32(row.sort_order, 0),
    status: row.status,
    created_at: row.created_at,
    updated_at: row.updated_at,
  }
}

export class GroupsRepo {
  constructor(db = getDb(), { pgPool = null } = {}) {
    this.db = db
    this._pgPool = pgPool || null
    this._list = db.prepare('SELECT * FROM groups WHERE deleted_at IS NULL ORDER BY sort_order, id')
    this._get = db.prepare('SELECT * FROM groups WHERE id = ? AND deleted_at IS NULL')
    this._getByName = db.prepare('SELECT * FROM groups WHERE name = ? AND deleted_at IS NULL')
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
    const res = await pgPool.query('SELECT * FROM groups WHERE deleted_at IS NULL ORDER BY sort_order, id')
    return (res?.rows || []).map(rowToRec)
  }

  getById(id) {
    const gid = normalizeGroupId(id)
    if (gid == null) return null
    return rowToRec(this._get.get(gid))
  }

  async getByIdAsync(id) {
    const gid = normalizeGroupId(id)
    if (gid == null) return null
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.getById(gid)
    const res = await pgPool.query('SELECT * FROM groups WHERE id = $1 AND deleted_at IS NULL', [gid])
    return rowToRec(res?.rows?.[0] || null)
  }

  getByName(name) {
    const cleanName = typeof name === 'string' || typeof name === 'number' ? String(name).trim() : ''
    if (!cleanName) return null
    return rowToRec(this._getByName.get(cleanName))
  }

  async getByNameAsync(name) {
    const cleanName = typeof name === 'string' || typeof name === 'number' ? String(name).trim() : ''
    if (!cleanName) return null
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.getByName(cleanName)
    const res = await pgPool.query('SELECT * FROM groups WHERE name = $1 AND deleted_at IS NULL', [cleanName])
    return rowToRec(res?.rows?.[0] || null)
  }

  /** The coding group — where keys/accounts land unless told otherwise. */
  getDefault() {
    return this.getById(DEFAULT_GROUP_ID)
  }

  async getDefaultAsync() {
    return this.getByIdAsync(DEFAULT_GROUP_ID)
  }

  _groupCacheKey(id) {
    const gid = id == null ? DEFAULT_GROUP_ID : (normalizeGroupId(id) ?? String(id).trim())
    if (isDbOpen() && this.db === getDb()) return String(gid)
    return `${this.db?.[DB_INSTANCE_ID] || 'isolated'}:${gid}`
  }

  _invalidateGroup(id) {
    const cacheKey = this._groupCacheKey(id)
    getCacheRuntime()
      .entity.invalidateGroup(cacheKey)
      .catch(() => {})
    notifyPrimaryTablesMutated(this.db, ['groups'])
  }

  /** Patch editable attributes only (name/platform/id are fixed). */
  update(id, patch = {}) {
    const gid = normalizeGroupId(id)
    if (gid == null) return null
    const safePatch = patch && typeof patch === 'object' ? patch : {}
    const cols = EDITABLE.filter((c) => safePatch[c] !== undefined)
    if (!cols.length) return this.getById(gid)
    const sql = `UPDATE groups SET ${cols.map((c) => `${c} = ?`).join(', ')}, updated_at = ? WHERE id = ? AND deleted_at IS NULL`
    this.db.prepare(sql).run(...cols.map((c) => valueForColumn(c, safePatch[c])), new Date().toISOString(), gid)
    this._invalidateGroup(gid)
    return this.getById(gid)
  }

  async updateAsync(id, patch = {}) {
    const gid = normalizeGroupId(id)
    if (gid == null) return null
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.update(gid, patch)
    const safePatch = patch && typeof patch === 'object' ? patch : {}
    const cols = EDITABLE.filter((c) => safePatch[c] !== undefined)
    if (!cols.length) return this.getByIdAsync(gid)
    const sets = cols.map((c, i) => `${c} = $${i + 1}`)
    const updatedAtIdx = cols.length + 1
    const idIdx = cols.length + 2
    const sql = `UPDATE groups SET ${sets.join(', ')}, updated_at = $${updatedAtIdx} WHERE id = $${idIdx} AND deleted_at IS NULL RETURNING *`
    const params = [...cols.map((c) => valueForColumn(c, safePatch[c])), new Date().toISOString(), gid]
    const res = await pgPool.query(sql, params)
    this._invalidateGroup(gid)
    return rowToRec(res?.rows?.[0] || null)
  }

  /** Effective billing multiplier for a group id (missing group → 1; explicit 0 preserved). */
  rateMultiplier(id) {
    const gid = id == null ? DEFAULT_GROUP_ID : normalizeGroupId(id)
    if (gid == null) return 1
    const cache = getCacheRuntime()
    if (!cache?.client?.enabled) {
      const g = this.getById(gid)
      return g ? g.rate_multiplier : 1
    }
    const cacheKey = this._groupCacheKey(gid)
    return cache.entity.getGroupRateMultiplierSync(cacheKey, () => {
      const g = this.getById(gid)
      return g ? g.rate_multiplier : 1
    })
  }

  /** Async L1+Redis L2 billing multiplier lookup for request hot path (native async PG on miss). */
  async rateMultiplierAsync(id) {
    const gid = id == null ? DEFAULT_GROUP_ID : normalizeGroupId(id)
    if (gid == null) return 1
    const cache = getCacheRuntime()
    if (!cache?.client?.enabled) {
      const g = await this.getByIdAsync(gid)
      return g ? g.rate_multiplier : 1
    }
    const cacheKey = this._groupCacheKey(gid)
    return await cache.entity.getGroupRateMultiplier(cacheKey, async () => {
      const g = await this.getByIdAsync(gid)
      return g ? g.rate_multiplier : 1
    })
  }
}
