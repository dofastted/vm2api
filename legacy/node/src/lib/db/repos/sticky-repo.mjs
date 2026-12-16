/**
 * sticky_sessions repository — conversation key → account/VM bindings.
 */

import { getDb } from '../database.mjs'
import { resolveRepoPgPool } from '../pg/repo-helper.mjs'

function escapeLikePattern(value) {
  return String(value ?? '').replace(/[\\%_]/g, '\\$&')
}

function rowToEntry(row) {
  if (!row) return null
  return {
    account_id: row.account_id,
    vm_id: row.vm_id,
    session_id: row.session_id,
    device_id: row.device_id || null,
    bound_at: row.bound_at,
    expires_at: row.expires_at,
    hits: row.hits || 0,
    generation: Number(row.generation) || 0,
    slot_index: row.slot_index == null ? null : Number(row.slot_index),
  }
}

const PG_UPSERT_SQL = `
  INSERT INTO sticky_sessions (key, account_id, vm_id, session_id, device_id, bound_at, expires_at, hits, generation, slot_index)
  VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
  ON CONFLICT (key) DO UPDATE SET
    account_id = EXCLUDED.account_id,
    vm_id = EXCLUDED.vm_id,
    session_id = EXCLUDED.session_id,
    device_id = COALESCE(EXCLUDED.device_id, sticky_sessions.device_id),
    bound_at = EXCLUDED.bound_at,
    expires_at = EXCLUDED.expires_at,
    hits = EXCLUDED.hits,
    generation = EXCLUDED.generation,
    slot_index = EXCLUDED.slot_index
`

export class StickyRepo {
  constructor(db = getDb(), { pgPool = null } = {}) {
    this.db = db
    this._pgPool = pgPool || null
    this._get = db.prepare('SELECT * FROM sticky_sessions WHERE key = ?')
    this._upsert = db.prepare(`
      INSERT INTO sticky_sessions (key, account_id, vm_id, session_id, device_id, bound_at, expires_at, hits, generation, slot_index)
      VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
      ON CONFLICT(key) DO UPDATE SET
        account_id = excluded.account_id,
        vm_id = excluded.vm_id,
        session_id = excluded.session_id,
        device_id = COALESCE(excluded.device_id, sticky_sessions.device_id),
        bound_at = excluded.bound_at,
        expires_at = excluded.expires_at,
        hits = excluded.hits,
        generation = excluded.generation,
        slot_index = excluded.slot_index
    `)
    this._delete = db.prepare('DELETE FROM sticky_sessions WHERE key = ?')
    this._deleteByAccountOnly = db.prepare('DELETE FROM sticky_sessions WHERE account_id = ?')
    this._deleteByVmOnly = db.prepare('DELETE FROM sticky_sessions WHERE vm_id = ?')
    this._deleteByAccount = db.prepare('DELETE FROM sticky_sessions WHERE account_id = ? OR vm_id = ?')
    this._purge = db.prepare('DELETE FROM sticky_sessions WHERE expires_at < ?')
    this._dropAlias = db.prepare(`
      DELETE FROM sticky_sessions
      WHERE key = 'envelope'
        OR key LIKE 'ch:%'
        OR key LIKE 'dev:%'
        OR key LIKE '%:envelope'
        OR key LIKE '%:ch:%'
        OR key LIKE '%:dev:%'
    `)
    this._all = db.prepare('SELECT * FROM sticky_sessions')
    this._count = db.prepare('SELECT COUNT(*) c FROM sticky_sessions')
  }

  _resolvePgPool() {
    return resolveRepoPgPool(this.db, this._pgPool)
  }

  get(key) {
    return rowToEntry(this._get.get(key))
  }

  async getAsync(key) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.get(key)
    const res = await pgPool.query('SELECT * FROM sticky_sessions WHERE key = $1', [key])
    return rowToEntry(res?.rows?.[0] || null)
  }

  upsert(key, ent) {
    this._upsert.run(
      key,
      ent.account_id ?? null,
      ent.vm_id ?? null,
      ent.session_id ?? null,
      ent.device_id ?? null,
      ent.bound_at ?? Date.now(),
      ent.expires_at ?? null,
      ent.hits ?? 0,
      Number(ent.generation) || 0,
      ent.slot_index == null ? null : Number(ent.slot_index),
    )
  }

  async upsertAsync(key, ent) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.upsert(key, ent)
    await pgPool.query(PG_UPSERT_SQL, [
      key,
      ent.account_id ?? null,
      ent.vm_id ?? null,
      ent.session_id ?? null,
      ent.device_id ?? null,
      ent.bound_at ?? Date.now(),
      ent.expires_at ?? null,
      ent.hits ?? 0,
      Number(ent.generation) || 0,
      ent.slot_index == null ? null : Number(ent.slot_index),
    ])
  }

  remove(key) {
    this._delete.run(key)
  }

  async removeAsync(key) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.remove(key)
    await pgPool.query('DELETE FROM sticky_sessions WHERE key = $1', [key])
  }

  removeByAccount({ accountId = null, vmId = null } = {}) {
    const acct = accountId == null ? '' : String(accountId).trim()
    const vm = vmId == null ? '' : String(vmId).trim()
    if (!acct && !vm) return 0
    if (acct && vm) return this._deleteByAccount.run(acct, vm).changes
    if (acct) return this._deleteByAccountOnly.run(acct).changes
    return this._deleteByVmOnly.run(vm).changes
  }

  async removeByAccountAsync({ accountId = null, vmId = null } = {}) {
    const acct = accountId == null ? '' : String(accountId).trim()
    const vm = vmId == null ? '' : String(vmId).trim()
    if (!acct && !vm) return 0
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.removeByAccount({ accountId: acct, vmId: vm })
    let res
    if (acct && vm) {
      res = await pgPool.query('DELETE FROM sticky_sessions WHERE account_id = $1 OR vm_id = $2', [acct, vm])
    } else if (acct) {
      res = await pgPool.query('DELETE FROM sticky_sessions WHERE account_id = $1', [acct])
    } else {
      res = await pgPool.query('DELETE FROM sticky_sessions WHERE vm_id = $1', [vm])
    }
    return Number(res?.rowCount) || 0
  }

  /**
   * Delete sticky_sessions rows matching panel sticky filter criteria.
   * Returns `{ deleted, keys }` so callers can invalidate L1/Redis caches and record reset tombstones.
   */
  removeByFilter({
    sessionId = null,
    machineId = null,
    identityId = null,
    scopeKind = null,
    nodeId = null,
    accountId = null,
    allowAll = false,
  } = {}) {
    if (allowAll) {
      const keys = this._all.all().map((r) => r.key)
      const changes = this.db.prepare('DELETE FROM sticky_sessions').run().changes
      return { deleted: changes, keys }
    }
    const sid = String(sessionId || (scopeKind === 'session' ? identityId : '') || '').trim()
    const mid = String(machineId || (scopeKind === 'machine' ? identityId : '') || '').trim()
    const anyId = !scopeKind && identityId ? String(identityId).trim() : ''
    const vm = String(nodeId || '').trim()
    const acct = String(accountId || '').trim()
    if (!sid && !mid && !anyId && !vm && !acct) return { deleted: 0, keys: [] }

    const matchesRow = (row) => {
      const k = String(row?.key || '')
      if (vm && row?.vm_id !== vm) return false
      if (acct && row?.account_id !== acct) return false
      const matchSession = (target) =>
        k === `sess:${target}` ||
        k === `family2:${target}` ||
        k.endsWith(`:sess:${target}`) ||
        k.endsWith(`:family:${target}`) ||
        k === target
      const matchMachine = (target) =>
        row?.device_id === target || k === `dev2:${target}` || k.endsWith(`:dev2:${target}`)
      if (sid && !matchSession(sid)) return false
      if (mid && !matchMachine(mid)) return false
      if (anyId && !matchSession(anyId) && !matchMachine(anyId)) return false
      return true
    }

    const keys = []
    for (const row of this._all.all()) {
      if (matchesRow(row)) keys.push(row.key)
    }
    for (const key of keys) this._delete.run(key)
    return { deleted: keys.length, keys }
  }

  async removeByFilterAsync({
    sessionId = null,
    machineId = null,
    identityId = null,
    scopeKind = null,
    nodeId = null,
    accountId = null,
    allowAll = false,
  } = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) {
      return this.removeByFilter({ sessionId, machineId, identityId, scopeKind, nodeId, accountId, allowAll })
    }
    if (allowAll) {
      const res = await pgPool.query('DELETE FROM sticky_sessions RETURNING key')
      const keys = (res?.rows || []).map((r) => r.key)
      return { deleted: Number(res?.rowCount) || keys.length, keys }
    }
    const sid = String(sessionId || (scopeKind === 'session' ? identityId : '') || '').trim()
    const mid = String(machineId || (scopeKind === 'machine' ? identityId : '') || '').trim()
    const anyId = !scopeKind && identityId ? String(identityId).trim() : ''
    const vm = String(nodeId || '').trim()
    const acct = String(accountId || '').trim()
    if (!sid && !mid && !anyId && !vm && !acct) return { deleted: 0, keys: [] }

    const clauses = []
    const params = []
    const push = (val) => {
      params.push(val)
      return `$${params.length}`
    }
    if (vm) clauses.push(`vm_id = ${push(vm)}`)
    if (acct) clauses.push(`account_id = ${push(acct)}`)
    if (sid) {
      const escSid = escapeLikePattern(sid)
      clauses.push(
        `(key = ${push(`sess:${sid}`)} OR key = ${push(`family2:${sid}`)} OR key LIKE ${push(`%:sess:${escSid}`)} ESCAPE '\\' OR key LIKE ${push(`%:family:${escSid}`)} ESCAPE '\\' OR key = ${push(sid)})`,
      )
    }
    if (mid) {
      const escMid = escapeLikePattern(mid)
      clauses.push(
        `(device_id = ${push(mid)} OR key = ${push(`dev2:${mid}`)} OR key LIKE ${push(`%:dev2:${escMid}`)} ESCAPE '\\')`,
      )
    }
    if (anyId) {
      const escAny = escapeLikePattern(anyId)
      clauses.push(
        `(key = ${push(`sess:${anyId}`)} OR key = ${push(`family2:${anyId}`)} OR key LIKE ${push(`%:sess:${escAny}`)} ESCAPE '\\' OR key LIKE ${push(`%:family:${escAny}`)} ESCAPE '\\' OR key = ${push(anyId)} OR device_id = ${push(anyId)} OR key = ${push(`dev2:${anyId}`)} OR key LIKE ${push(`%:dev2:${escAny}`)} ESCAPE '\\')`,
      )
    }
    const res = await pgPool.query(`DELETE FROM sticky_sessions WHERE ${clauses.join(' AND ')} RETURNING key`, params)
    const keys = (res?.rows || []).map((r) => r.key)
    return { deleted: Number(res?.rowCount) || keys.length, keys }
  }

  purgeExpired(now = Date.now()) {
    return this._purge.run(now).changes
  }

  async purgeExpiredAsync(now = Date.now()) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.purgeExpired(now)
    const res = await pgPool.query('DELETE FROM sticky_sessions WHERE expires_at < $1', [now])
    return Number(res?.rowCount) || 0
  }

  /** Content fingerprints and device aliases are not conversation slots. */
  dropAliasKeys() {
    return this._dropAlias.run().changes
  }

  async dropAliasKeysAsync() {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.dropAliasKeys()
    const res = await pgPool.query(`
      DELETE FROM sticky_sessions
      WHERE key = 'envelope'
        OR key LIKE 'ch:%'
        OR key LIKE 'dev:%'
        OR key LIKE '%:envelope'
        OR key LIKE '%:ch:%'
        OR key LIKE '%:dev:%'
    `)
    return Number(res?.rowCount) || 0
  }

  all() {
    const out = {}
    for (const row of this._all.all()) out[row.key] = rowToEntry(row)
    return out
  }

  async allAsync() {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.all()
    const res = await pgPool.query('SELECT * FROM sticky_sessions')
    const out = {}
    for (const row of res?.rows || []) out[row.key] = rowToEntry(row)
    return out
  }

  count() {
    return this._count.get().c
  }

  async countAsync() {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.count()
    const res = await pgPool.query('SELECT COUNT(*)::int AS c FROM sticky_sessions')
    return Number(res?.rows?.[0]?.c || 0)
  }
}
