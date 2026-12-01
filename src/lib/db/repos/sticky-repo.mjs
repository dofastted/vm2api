/**
 * sticky_sessions repository — conversation key → account/VM bindings.
 */

import { getDb } from '../database.mjs'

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

export class StickyRepo {
  constructor(db = getDb()) {
    this.db = db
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

  get(key) {
    return rowToEntry(this._get.get(key))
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

  remove(key) {
    this._delete.run(key)
  }

  removeByAccount({ accountId = null, vmId = null } = {}) {
    if (!accountId && !vmId) return 0
    return this._deleteByAccount.run(accountId || '', vmId || '').changes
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

  purgeExpired(now = Date.now()) {
    return this._purge.run(now).changes
  }

  /** Content fingerprints and device aliases are not conversation slots. */
  dropAliasKeys() {
    return this._dropAlias.run().changes
  }

  all() {
    const out = {}
    for (const row of this._all.all()) out[row.key] = rowToEntry(row)
    return out
  }

  count() {
    return this._count.get().c
  }
}
