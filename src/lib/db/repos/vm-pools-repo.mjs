/**
 * Named slot pools. Membership is the schedule source for keys with vm_pool_id.
 * A vm_id can appear in only one pool (unique index).
 */
import crypto from 'node:crypto'
import { getDb, withTransaction } from '../database.mjs'
import { notifyPrimaryTablesMutated, resolveRepoPgPool, withPgTransaction } from '../pg/repo-helper.mjs'

function nowIso() {
  return new Date().toISOString()
}

function rowToPool(row, vmIds) {
  if (!row) return null
  return {
    id: row.id,
    name: row.name,
    enabled: !!row.enabled,
    vm_ids: vmIds,
    created_at: row.created_at,
    updated_at: row.updated_at,
  }
}

export class VmPoolsRepo {
  constructor(db = getDb(), { pgPool = null } = {}) {
    this.db = db
    this._pgPool = pgPool || null
    this._list = db.prepare('SELECT * FROM vm_pools ORDER BY created_at, id')
    this._get = db.prepare('SELECT * FROM vm_pools WHERE id = ?')
    this._members = db.prepare('SELECT vm_id FROM vm_pool_members WHERE pool_id = ? ORDER BY vm_id')
    this._allMembers = db.prepare('SELECT pool_id, vm_id FROM vm_pool_members ORDER BY vm_id')
    this._insert = db.prepare('INSERT INTO vm_pools (id, name, enabled, created_at, updated_at) VALUES (?, ?, ?, ?, ?)')
    this._name = db.prepare('UPDATE vm_pools SET name = ?, updated_at = ? WHERE id = ?')
    this._enabled = db.prepare('UPDATE vm_pools SET enabled = ?, updated_at = ? WHERE id = ?')
    this._touch = db.prepare('UPDATE vm_pools SET updated_at = ? WHERE id = ?')
    this._delete = db.prepare('DELETE FROM vm_pools WHERE id = ?')
    this._clearMembers = db.prepare('DELETE FROM vm_pool_members WHERE pool_id = ?')
    this._addMember = db.prepare('INSERT INTO vm_pool_members (pool_id, vm_id, created_at) VALUES (?, ?, ?)')
    this._other = db.prepare('SELECT pool_id FROM vm_pool_members WHERE vm_id = ? AND pool_id != ?')
    this._keyCount = db.prepare('SELECT COUNT(*) AS n FROM api_keys WHERE vm_pool_id = ? AND deleted_at IS NULL')
    this._deleteVm = db.prepare('DELETE FROM vm_pool_members WHERE vm_id = ?')
    this._memberVmIds = db.prepare('SELECT DISTINCT vm_id FROM vm_pool_members')
  }

  _resolvePgPool() {
    return resolveRepoPgPool(this.db, this._pgPool)
  }

  _ids(poolId) {
    return this._members.all(poolId).map((row) => row.vm_id)
  }

  list() {
    const grouped = new Map()
    for (const row of this._allMembers.all()) {
      const list = grouped.get(row.pool_id) || []
      list.push(row.vm_id)
      grouped.set(row.pool_id, list)
    }
    return this._list.all().map((row) => rowToPool(row, grouped.get(row.id) || []))
  }

  async listAsync() {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.list()
    const [poolsRes, membersRes] = await Promise.all([
      pgPool.query('SELECT * FROM vm_pools ORDER BY created_at, id'),
      pgPool.query('SELECT pool_id, vm_id FROM vm_pool_members ORDER BY vm_id'),
    ])
    const grouped = new Map()
    for (const row of membersRes?.rows || []) {
      const list = grouped.get(row.pool_id) || []
      list.push(row.vm_id)
      grouped.set(row.pool_id, list)
    }
    return (poolsRes?.rows || []).map((row) => rowToPool(row, grouped.get(row.id) || []))
  }

  get(id) {
    const row = this._get.get(id)
    if (!row) return null
    return rowToPool(row, this._ids(id))
  }

  async getAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.get(id)
    const [poolRes, membersRes] = await Promise.all([
      pgPool.query('SELECT * FROM vm_pools WHERE id = $1', [id]),
      pgPool.query('SELECT vm_id FROM vm_pool_members WHERE pool_id = $1 ORDER BY vm_id', [id]),
    ])
    const row = poolRes?.rows?.[0] || null
    if (!row) return null
    return rowToPool(
      row,
      (membersRes?.rows || []).map((r) => r.vm_id),
    )
  }

  countKeys(id) {
    return Number(this._keyCount.get(id)?.n) || 0
  }

  async countKeysAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.countKeys(id)
    const res = await pgPool.query(
      'SELECT COUNT(*)::int AS n FROM api_keys WHERE vm_pool_id = $1 AND deleted_at IS NULL',
      [id],
    )
    return Number(res?.rows?.[0]?.n) || 0
  }

  insert({ name, enabled = true }) {
    const now = nowIso()
    const id = `pool_${crypto.randomBytes(4).toString('hex')}`
    try {
      this._insert.run(id, name, enabled ? 1 : 0, now, now)
    } catch (error) {
      throw mapConstraint(error)
    }
    return this.get(id)
  }

  async insertAsync({ name, enabled = true }) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.insert({ name, enabled })
    const now = nowIso()
    const id = `pool_${crypto.randomBytes(4).toString('hex')}`
    let row
    try {
      const res = await pgPool.query(
        'INSERT INTO vm_pools (id, name, enabled, created_at, updated_at) VALUES ($1, $2, $3, $4, $5) RETURNING *',
        [id, name, enabled ? 1 : 0, now, now],
      )
      row = res?.rows?.[0] || null
    } catch (error) {
      throw mapConstraint(error)
    }
    notifyPrimaryTablesMutated(this.db, ['vm_pools'])
    return rowToPool(row, [])
  }

  rename(id, name) {
    try {
      const info = this._name.run(name, nowIso(), id)
      if (!info.changes) return null
    } catch (error) {
      throw mapConstraint(error)
    }
    return this.get(id)
  }

  async renameAsync(id, name) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.rename(id, name)
    let row
    try {
      const res = await pgPool.query('UPDATE vm_pools SET name = $1, updated_at = $2 WHERE id = $3 RETURNING *', [
        name,
        nowIso(),
        id,
      ])
      row = res?.rows?.[0] || null
    } catch (error) {
      throw mapConstraint(error)
    }
    if (!row) return null
    notifyPrimaryTablesMutated(this.db, ['vm_pools'])
    const membersRes = await pgPool.query('SELECT vm_id FROM vm_pool_members WHERE pool_id = $1 ORDER BY vm_id', [id])
    return rowToPool(
      row,
      (membersRes?.rows || []).map((r) => r.vm_id),
    )
  }

  setEnabled(id, enabled) {
    const info = this._enabled.run(enabled ? 1 : 0, nowIso(), id)
    if (!info.changes) return null
    return this.get(id)
  }

  async setEnabledAsync(id, enabled) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.setEnabled(id, enabled)
    const res = await pgPool.query('UPDATE vm_pools SET enabled = $1, updated_at = $2 WHERE id = $3 RETURNING *', [
      enabled ? 1 : 0,
      nowIso(),
      id,
    ])
    const row = res?.rows?.[0] || null
    if (!row) return null
    notifyPrimaryTablesMutated(this.db, ['vm_pools'])
    const membersRes = await pgPool.query('SELECT vm_id FROM vm_pool_members WHERE pool_id = $1 ORDER BY vm_id', [id])
    return rowToPool(
      row,
      (membersRes?.rows || []).map((r) => r.vm_id),
    )
  }

  /**
   * Replace membership. A vm already in another pool is rejected and nothing
   * is written. Passing the same vm ids is a no-op aside from updated_at.
   */
  setMembers(id, vmIds) {
    if (!this._get.get(id)) return null
    for (const vmId of vmIds) {
      const other = this._other.get(vmId, id)
      if (other) {
        throw Object.assign(new Error(`槽位 ${vmId} 已在其他账号池`), {
          code: 'vm_in_other_pool',
          vm_id: vmId,
          pool_id: other.pool_id,
        })
      }
    }
    const now = nowIso()
    withTransaction(this.db, () => {
      this._clearMembers.run(id)
      for (const vmId of vmIds) this._addMember.run(id, vmId, now)
      this._touch.run(now, id)
    })
    return this.get(id)
  }

  async setMembersAsync(id, vmIds) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.setMembers(id, vmIds)
    const now = nowIso()
    const list = Array.isArray(vmIds) ? vmIds.map(String) : []
    const updatedRow = await withPgTransaction(pgPool, async (client) => {
      const poolRes = await client.query('SELECT * FROM vm_pools WHERE id = $1 FOR UPDATE', [id])
      if (!poolRes?.rows?.[0]) return null
      if (list.length > 0) {
        const conflictRes = await client.query(
          'SELECT pool_id, vm_id FROM vm_pool_members WHERE vm_id = ANY($1::text[]) AND pool_id != $2 LIMIT 1',
          [list, id],
        )
        const other = conflictRes?.rows?.[0]
        if (other) {
          throw Object.assign(new Error(`槽位 ${other.vm_id} 已在其他账号池`), {
            code: 'vm_in_other_pool',
            vm_id: other.vm_id,
            pool_id: other.pool_id,
          })
        }
      }
      await client.query('DELETE FROM vm_pool_members WHERE pool_id = $1', [id])
      if (list.length > 0) {
        await client.query(
          `INSERT INTO vm_pool_members (pool_id, vm_id, created_at)
           SELECT $1, v, $2 FROM UNNEST($3::text[]) AS v`,
          [id, now, list],
        )
      }
      const touched = await client.query('UPDATE vm_pools SET updated_at = $1 WHERE id = $2 RETURNING *', [now, id])
      return touched?.rows?.[0] || poolRes.rows[0]
    })
    if (!updatedRow) return null
    notifyPrimaryTablesMutated(this.db, ['vm_pools', 'vm_pool_members'])
    return rowToPool(updatedRow, [...list].sort())
  }

  remove(id) {
    const info = this._delete.run(id)
    return info.changes > 0
  }

  async removeAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.remove(id)
    const res = await pgPool.query('DELETE FROM vm_pools WHERE id = $1', [id])
    const removed = (res?.rowCount || 0) > 0
    if (removed) notifyPrimaryTablesMutated(this.db, ['vm_pools', 'vm_pool_members'])
    return removed
  }

  /**
   * Drop a slot from every pool. A deleted slot used to keep its membership
   * row, which the panel could neither show nor remove: every save of that
   * pool then failed with "槽位 X 不存在" even though X no longer existed.
   */
  removeVm(vmId) {
    const info = this._deleteVm.run(String(vmId))
    return Number(info.changes) || 0
  }

  async removeVmAsync(vmId) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.removeVm(vmId)
    const res = await pgPool.query('DELETE FROM vm_pool_members WHERE vm_id = $1', [String(vmId)])
    const count = Number(res?.rowCount) || 0
    if (count > 0) notifyPrimaryTablesMutated(this.db, ['vm_pool_members'])
    return count
  }

  /** Drop memberships for slots outside `knownIds`; returns the ids removed. */
  pruneUnknown(knownIds) {
    const known = new Set([...knownIds].map(String))
    const stale = this._memberVmIds
      .all()
      .map((row) => row.vm_id)
      .filter((vmId) => !known.has(vmId))
    for (const vmId of stale) this._deleteVm.run(vmId)
    return stale
  }

  async pruneUnknownAsync(knownIds) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.pruneUnknown(knownIds)
    const known = [...new Set([...knownIds].map(String))]
    const res =
      known.length > 0
        ? await pgPool.query('DELETE FROM vm_pool_members WHERE NOT (vm_id = ANY($1::text[])) RETURNING vm_id', [known])
        : await pgPool.query('DELETE FROM vm_pool_members RETURNING vm_id')
    const stale = [...new Set((res?.rows || []).map((r) => r.vm_id))]
    if (stale.length > 0) notifyPrimaryTablesMutated(this.db, ['vm_pool_members'])
    return stale
  }
}

function mapConstraint(error) {
  const message = String(error?.message || error)
  const code = String(error?.code || error?.pgCode || '')
  if (
    (code === '23505' || /UNIQUE|duplicate key/i.test(message)) &&
    /vm_pools|name/i.test(message + ' ' + String(error?.constraint || ''))
  ) {
    return Object.assign(new Error('账号池名称已存在'), { code: 'vm_pool_name_taken' })
  }
  return error
}
