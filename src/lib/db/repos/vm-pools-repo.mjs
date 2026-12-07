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

function dedupeVmIds(vmIds) {
  if (!Array.isArray(vmIds)) {
    throw Object.assign(new Error('vm_ids 必须是数组'), { code: 'invalid_vm_pool_members' })
  }
  const seen = new Set()
  const out = []
  for (const raw of vmIds) {
    const id = String(raw ?? '').trim()
    if (!id || seen.has(id)) continue
    seen.add(id)
    out.push(id)
  }
  return out
}

function makeVmInOtherPoolError(vmId, poolId = null) {
  return Object.assign(new Error(`槽位 ${vmId} 已在其他账号池`), {
    code: 'vm_in_other_pool',
    vm_id: vmId,
    pool_id: poolId,
  })
}

function isMemberUniqueViolation(error) {
  const message = String(error?.message || error)
  const code = String(error?.code || error?.pgCode || '')
  return (
    (code === '23505' || /UNIQUE|duplicate key/i.test(message)) &&
    /vm_pool_members/i.test(`${message} ${String(error?.constraint || '')} ${String(error?.table || '')}`)
  )
}

const SYNC_ACTIVE_POOL_KEY_COUNT_SQL = `
  SELECT COUNT(DISTINCT k.id) AS n
  FROM api_keys k
  LEFT JOIN api_key_pool_bindings b ON b.api_key_id = k.id AND b.pool_id = ?
  WHERE k.deleted_at IS NULL
    AND (k.vm_pool_id = ? OR k.default_pool_id = ? OR b.pool_id IS NOT NULL)
`

const PG_ACTIVE_POOL_KEY_COUNT_SQL = `
  SELECT COUNT(DISTINCT k.id)::int AS n
  FROM api_keys k
  LEFT JOIN api_key_pool_bindings b ON b.api_key_id = k.id AND b.pool_id = $1
  WHERE k.deleted_at IS NULL
    AND (k.vm_pool_id = $1 OR k.default_pool_id = $1 OR b.pool_id IS NOT NULL)
`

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
    this._keyCount = db.prepare(SYNC_ACTIVE_POOL_KEY_COUNT_SQL)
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
    return Number(this._keyCount.get(id, id, id)?.n) || 0
  }

  async countKeysAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.countKeys(id)
    const res = await pgPool.query(PG_ACTIVE_POOL_KEY_COUNT_SQL, [id])
    return Number(res?.rows?.[0]?.n) || 0
  }

  insert({ name, enabled = true, vmIds = null, syncAfterTx = null }) {
    const now = nowIso()
    const id = `pool_${crypto.randomBytes(4).toString('hex')}`
    const list = vmIds == null ? null : dedupeVmIds(vmIds)
    try {
      withTransaction(this.db, () => {
        this._insert.run(id, name, enabled ? 1 : 0, now, now)
        if (list) {
          for (const vmId of list) {
            const other = this._other.get(vmId, id)
            if (other) throw makeVmInOtherPoolError(vmId, other.pool_id)
          }
          for (const vmId of list) this._addMember.run(id, vmId, now)
        }
        if (typeof syncAfterTx === 'function') {
          syncAfterTx(
            rowToPool(
              { id, name, enabled: enabled ? 1 : 0, created_at: now, updated_at: now },
              list ? [...list].sort() : [],
            ),
          )
        }
      })
    } catch (error) {
      if (error?.code === 'vm_in_other_pool') throw error
      if (list && isMemberUniqueViolation(error)) {
        for (const vmId of list) {
          const other = this._other.get(vmId, id)
          if (other) throw makeVmInOtherPoolError(vmId, other.pool_id)
        }
        throw makeVmInOtherPoolError(list[0] || '', null)
      }
      throw mapConstraint(error)
    }
    return this.get(id)
  }

  async insertAsync({ name, enabled = true, vmIds = null, afterTx = null, syncAfterTx = null }) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.insert({ name, enabled, vmIds, syncAfterTx })
    const now = nowIso()
    const id = `pool_${crypto.randomBytes(4).toString('hex')}`
    const list = vmIds == null ? null : dedupeVmIds(vmIds)
    const sortedVmIds = list ? [...list].sort() : []
    let pool
    let extraTables = null
    try {
      if (list == null && typeof afterTx !== 'function') {
        const res = await pgPool.query(
          'INSERT INTO vm_pools (id, name, enabled, created_at, updated_at) VALUES ($1, $2, $3, $4, $5) RETURNING *',
          [id, name, enabled ? 1 : 0, now, now],
        )
        pool = rowToPool(res?.rows?.[0] || null, sortedVmIds)
      } else {
        const txRes = await withPgTransaction(pgPool, async (client) => {
          const res = await client.query(
            'INSERT INTO vm_pools (id, name, enabled, created_at, updated_at) VALUES ($1, $2, $3, $4, $5) RETURNING *',
            [id, name, enabled ? 1 : 0, now, now],
          )
          const inserted = res?.rows?.[0] || null
          if (list && list.length > 0) {
            const conflictRes = await client.query(
              'SELECT pool_id, vm_id FROM vm_pool_members WHERE vm_id = ANY($1::text[]) AND pool_id != $2 LIMIT 1',
              [list, id],
            )
            const other = conflictRes?.rows?.[0]
            if (other) throw makeVmInOtherPoolError(other.vm_id, other.pool_id)
            await client.query(
              `INSERT INTO vm_pool_members (pool_id, vm_id, created_at)
               SELECT $1, v, $2 FROM UNNEST($3::text[]) AS v`,
              [id, now, list],
            )
          }
          const created = rowToPool(inserted, sortedVmIds)
          const mutated = typeof afterTx === 'function' ? await afterTx(client, created) : null
          return { pool: created, extraTables: Array.isArray(mutated) ? mutated : null }
        })
        pool = txRes.pool
        extraTables = txRes.extraTables
      }
    } catch (error) {
      await this._rethrowPgWriteError(pgPool, id, list, error)
    }
    const baseTables = list ? ['vm_pools', 'vm_pool_members'] : ['vm_pools']
    notifyPrimaryTablesMutated(this.db, extraTables ? [...new Set([...baseTables, ...extraTables])] : baseTables)
    return pool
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
  async _rethrowPgWriteError(pgPool, poolId, list, error) {
    if (error?.code === 'vm_in_other_pool') throw error
    if (Array.isArray(list) && list.length > 0 && isMemberUniqueViolation(error)) {
      const conflictRes = await pgPool.query(
        'SELECT pool_id, vm_id FROM vm_pool_members WHERE vm_id = ANY($1::text[]) AND pool_id != $2 LIMIT 1',
        [list, poolId],
      )
      const other = conflictRes?.rows?.[0]
      if (other) throw makeVmInOtherPoolError(other.vm_id, other.pool_id)
      throw makeVmInOtherPoolError(list[0], null)
    }
    throw mapConstraint(error)
  }

  /**
   * Atomically update name, enabled, and/or vm_ids inside a single transaction.
   * Rolls back all fields if any uniqueness or membership constraint fails.
   */
  update(id, { name, enabled, vmIds, syncAfterTx = null } = {}) {
    if (!this._get.get(id)) return null
    const hasName = name !== undefined
    const hasEnabled = enabled !== undefined
    const hasMembers = vmIds !== undefined
    const list = hasMembers ? dedupeVmIds(vmIds) : null
    if (!hasName && !hasEnabled && !hasMembers) return this.get(id)
    const now = nowIso()
    try {
      withTransaction(this.db, () => {
        if (hasName) this._name.run(name, now, id)
        if (hasEnabled) this._enabled.run(enabled ? 1 : 0, now, id)
        if (hasMembers) {
          for (const vmId of list) {
            const other = this._other.get(vmId, id)
            if (other) throw makeVmInOtherPoolError(vmId, other.pool_id)
          }
          this._clearMembers.run(id)
          for (const vmId of list) this._addMember.run(id, vmId, now)
          if (!hasName && !hasEnabled) this._touch.run(now, id)
        }
        if (typeof syncAfterTx === 'function') {
          const updated = this.get(id)
          if (updated) syncAfterTx(updated)
        }
      })
    } catch (error) {
      if (error?.code === 'vm_in_other_pool') throw error
      if (list && isMemberUniqueViolation(error)) {
        for (const vmId of list) {
          const other = this._other.get(vmId, id)
          if (other) throw makeVmInOtherPoolError(vmId, other.pool_id)
        }
        throw makeVmInOtherPoolError(list[0] || '', null)
      }
      throw mapConstraint(error)
    }
    return this.get(id)
  }

  async updateAsync(id, { name, enabled, vmIds, afterTx = null, syncAfterTx = null } = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.update(id, { name, enabled, vmIds, syncAfterTx })
    const hasName = name !== undefined
    const hasEnabled = enabled !== undefined
    const hasMembers = vmIds !== undefined
    const list = hasMembers ? dedupeVmIds(vmIds) : null
    if (!hasName && !hasEnabled && !hasMembers) return this.getAsync(id)
    const now = nowIso()
    let result
    try {
      result = await withPgTransaction(pgPool, async (client) => {
        const poolRes = await client.query('SELECT * FROM vm_pools WHERE id = $1 FOR UPDATE', [id])
        const current = poolRes?.rows?.[0]
        if (!current) return null
        if (hasMembers && list.length > 0) {
          const conflictRes = await client.query(
            'SELECT pool_id, vm_id FROM vm_pool_members WHERE vm_id = ANY($1::text[]) AND pool_id != $2 LIMIT 1',
            [list, id],
          )
          const other = conflictRes?.rows?.[0]
          if (other) throw makeVmInOtherPoolError(other.vm_id, other.pool_id)
        }
        if (hasMembers) {
          await client.query('DELETE FROM vm_pool_members WHERE pool_id = $1', [id])
          if (list.length > 0) {
            await client.query(
              `INSERT INTO vm_pool_members (pool_id, vm_id, created_at)
               SELECT $1, v, $2 FROM UNNEST($3::text[]) AS v`,
              [id, now, list],
            )
          }
        }
        const nextName = hasName ? name : current.name
        const nextEnabled = hasEnabled ? (enabled ? 1 : 0) : current.enabled
        const updatedRes = await client.query(
          'UPDATE vm_pools SET name = $1, enabled = $2, updated_at = $3 WHERE id = $4 RETURNING *',
          [nextName, nextEnabled, now, id],
        )
        const row = updatedRes?.rows?.[0] || current
        let finalVmIds
        if (hasMembers) {
          finalVmIds = [...list].sort()
        } else {
          const membersRes = await client.query('SELECT vm_id FROM vm_pool_members WHERE pool_id = $1 ORDER BY vm_id', [
            id,
          ])
          finalVmIds = (membersRes?.rows || []).map((r) => r.vm_id)
        }
        const updated = rowToPool(row, finalVmIds)
        const mutated = typeof afterTx === 'function' ? await afterTx(client, updated) : null
        return { pool: updated, extraTables: Array.isArray(mutated) ? mutated : null }
      })
    } catch (error) {
      await this._rethrowPgWriteError(pgPool, id, list, error)
    }
    if (!result) return null
    const baseTables = hasMembers ? ['vm_pools', 'vm_pool_members'] : ['vm_pools']
    notifyPrimaryTablesMutated(
      this.db,
      result.extraTables ? [...new Set([...baseTables, ...result.extraTables])] : baseTables,
    )
    return result.pool
  }

  setMembers(id, vmIds) {
    return this.update(id, { vmIds })
  }

  async setMembersAsync(id, vmIds) {
    return this.updateAsync(id, { vmIds })
  }

  deleteIfUnused(id, { syncAfterTx = null } = {}) {
    return withTransaction(this.db, () => {
      if (!this._get.get(id)) return { ok: false, error: 'vm_pool_not_found' }
      const keys = this.countKeys(id)
      if (keys > 0) return { ok: false, error: 'vm_pool_in_use', keys }
      this._delete.run(id)
      if (typeof syncAfterTx === 'function') syncAfterTx({ id })
      return { ok: true }
    })
  }

  async deleteIfUnusedAsync(id, { afterTx = null, syncAfterTx = null } = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.deleteIfUnused(id, { syncAfterTx })
    const outcome = await withPgTransaction(pgPool, async (client) => {
      await client.query("SELECT pg_advisory_xact_lock(hashtext('vm2api:vm_pool_ref'), hashtext($1))", [id])
      const poolRes = await client.query('SELECT id FROM vm_pools WHERE id = $1 FOR UPDATE', [id])
      if (!poolRes?.rows?.[0]) return { ok: false, error: 'vm_pool_not_found' }
      const keyRes = await client.query(PG_ACTIVE_POOL_KEY_COUNT_SQL, [id])
      const keys = Number(keyRes?.rows?.[0]?.n) || 0
      if (keys > 0) return { ok: false, error: 'vm_pool_in_use', keys }
      await client.query('DELETE FROM vm_pools WHERE id = $1', [id])
      const mutated = typeof afterTx === 'function' ? await afterTx(client, { id }) : null
      return { ok: true, extraTables: Array.isArray(mutated) ? mutated : null }
    })
    if (outcome.ok) {
      const baseTables = ['vm_pools', 'vm_pool_members']
      notifyPrimaryTablesMutated(
        this.db,
        outcome.extraTables ? [...new Set([...baseTables, ...outcome.extraTables])] : baseTables,
      )
      return { ok: true }
    }
    return outcome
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
  const code = String(error?.code || error?.pgCode || '')
  if (code && !/^[0-9A-Z]{5}$/.test(code) && code !== 'SQLITE_CONSTRAINT' && !code.startsWith('SQLITE_CONSTRAINT_')) {
    return error
  }
  const message = String(error?.message || error)
  if (
    (code === '23505' || /UNIQUE|duplicate key/i.test(message)) &&
    /vm_pools|name/i.test(message + ' ' + String(error?.constraint || ''))
  ) {
    return Object.assign(new Error('账号池名称已存在'), { code: 'vm_pool_name_taken' })
  }
  return error
}
