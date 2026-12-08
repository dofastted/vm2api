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

function rowToRec(row) {
  if (!row) return null
  const numId = Number(row.id)
  const rateMultiplier = Number(row.rate_multiplier)
  const rpmLimit = Number(row.rpm_limit)
  const sortOrder = Number(row.sort_order)
  return {
    id: Number.isFinite(numId) ? Math.trunc(numId) : row.id,
    name: row.name,
    description: row.description,
    rate_multiplier: Number.isFinite(rateMultiplier) && rateMultiplier >= 0 ? rateMultiplier : 1,
    is_exclusive: !!row.is_exclusive,
    platform: row.platform,
    rpm_limit: Number.isFinite(rpmLimit) && rpmLimit > 0 ? Math.trunc(rpmLimit) : 0,
    sort_order: Number.isFinite(sortOrder) ? Math.trunc(sortOrder) : 0,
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
    return rowToRec(this._get.get(id))
  }

  async getByIdAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.getById(id)
    const res = await pgPool.query('SELECT * FROM groups WHERE id = $1 AND deleted_at IS NULL', [id])
    return rowToRec(res?.rows?.[0] || null)
  }

  getByName(name) {
    return rowToRec(this._getByName.get(String(name || '').trim()))
  }

  async getByNameAsync(name) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.getByName(name)
    const res = await pgPool.query('SELECT * FROM groups WHERE name = $1 AND deleted_at IS NULL', [
      String(name || '').trim(),
    ])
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
    const gid = id ?? DEFAULT_GROUP_ID
    if (isDbOpen() && this.db === getDb()) return String(gid)
    return `${this.db?.[DB_INSTANCE_ID] || 'isolated'}:${gid}`
  }

  _invalidateGroupEntity(id) {
    const cacheKey = this._groupCacheKey(id)
    getCacheRuntime()
      ?.entity?.invalidateGroup(cacheKey)
      ?.catch?.(() => {})
  }

  /** Patch editable attributes only (name/platform/id are fixed). */
  update(id, patch = {}) {
    const cols = EDITABLE.filter((c) => patch[c] !== undefined)
    if (!cols.length) return this.getById(id)
    const sql = `UPDATE groups SET ${cols.map((c) => `${c} = ?`).join(', ')}, updated_at = ? WHERE id = ? AND deleted_at IS NULL`
    this.db.prepare(sql).run(
      ...cols.map((c) => {
        if (c === 'is_exclusive') return patch[c] ? 1 : 0
        return patch[c]
      }),
      new Date().toISOString(),
      id,
    )
    this._invalidateGroupEntity(id)
    return this.getById(id)
  }

  async updateAsync(id, patch = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.update(id, patch)
    const cols = EDITABLE.filter((c) => patch[c] !== undefined)
    if (!cols.length) return this.getByIdAsync(id)
    const sets = cols.map((c, i) => `${c} = $${i + 1}`)
    const updatedAtIdx = cols.length + 1
    const idIdx = cols.length + 2
    const sql = `UPDATE groups SET ${sets.join(', ')}, updated_at = $${updatedAtIdx} WHERE id = $${idIdx} AND deleted_at IS NULL RETURNING *`
    const params = [
      ...cols.map((c) => (c === 'is_exclusive' ? (patch[c] ? 1 : 0) : patch[c])),
      new Date().toISOString(),
      id,
    ]
    const res = await pgPool.query(sql, params)
    this._invalidateGroupEntity(id)
    if (res?.rows?.[0]) notifyPrimaryTablesMutated(this.db, ['groups'])
    return rowToRec(res?.rows?.[0] || null)
  }

  /** Effective billing multiplier for a group id (missing group → 1; explicit 0 preserved). */
  rateMultiplier(id) {
    const gid = id ?? DEFAULT_GROUP_ID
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
    const gid = id ?? DEFAULT_GROUP_ID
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
