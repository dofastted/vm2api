/**
 * redeem_codes repository — balance top-up codes.
 * Redeem is transactional: code flips unused→used and the user's balance is
 * credited in the same transaction.
 */

import crypto from 'node:crypto'
import { getDb, withTransaction } from '../database.mjs'
import { notifyPrimaryTablesMutated, resolveRepoPgPool, withPgTransaction } from '../pg/repo-helper.mjs'
import { UsersRepo } from './users-repo.mjs'

class RedeemRollbackError extends Error {
  constructor(reason) {
    super(reason)
    this.reason = reason
  }
}

function normalizeId(val) {
  if (val == null || val === '') return null
  if (typeof val === 'number') return Number.isSafeInteger(val) && val > 0 ? val : null
  const s = String(val).trim()
  if (!/^[1-9]\d*$/.test(s)) return null
  const n = Number(s)
  return Number.isSafeInteger(n) ? n : null
}

function isExpiredAt(expiresAt, nowMs = Date.now()) {
  if (expiresAt == null || expiresAt === '') return false
  const expMs = Date.parse(String(expiresAt))
  return !Number.isFinite(expMs) || expMs <= nowMs
}

function rowToRec(row) {
  if (!row) return null
  const numericId = normalizeId(row.id)
  return {
    id: numericId ?? row.id,
    code: row.code,
    type: row.type,
    value: Number.isFinite(Number(row.value)) ? Number(row.value) : 0,
    status: row.status,
    used_by: row.used_by,
    used_at: row.used_at,
    notes: row.notes,
    expires_at: row.expires_at,
    created_at: row.created_at,
  }
}

export function generateRedeemCode() {
  return 'kin-' + crypto.randomBytes(12).toString('hex')
}

export class RedeemCodesRepo {
  constructor(db = getDb(), { pgPool = null } = {}) {
    this.db = db
    this._pgPool = pgPool
    this.users = new UsersRepo(db, { pgPool })
    this._list = db.prepare('SELECT * FROM redeem_codes ORDER BY id DESC')
    this._get = db.prepare('SELECT * FROM redeem_codes WHERE id = ?')
    this._getByCode = db.prepare('SELECT * FROM redeem_codes WHERE code = ?')
    this._insert = db.prepare(`
      INSERT INTO redeem_codes (code, type, value, status, notes, expires_at, created_at)
      VALUES (?, 'balance', ?, 'unused', ?, ?, ?)
    `)
    this._markUsed = db.prepare(`
      UPDATE redeem_codes SET status = 'used', used_by = ?, used_at = ?
      WHERE id = ? AND status = 'unused'
    `)
    this._delete = db.prepare("DELETE FROM redeem_codes WHERE id = ? AND status = 'unused'")
    this._creditUser = db.prepare(
      'UPDATE users SET balance = balance + ?, updated_at = ? WHERE id = ? AND deleted_at IS NULL',
    )
    this._getActiveUsername = db.prepare('SELECT username FROM users WHERE id = ? AND deleted_at IS NULL')
  }

  list() {
    return this._list.all().map(rowToRec)
  }

  getByCode(code) {
    return rowToRec(this._getByCode.get(String(code || '').trim()))
  }

  create({ value, notes = null, expires_at = null, code = null } = {}) {
    const v = Number(value)
    if (!Number.isFinite(v) || v <= 0) return null
    const c = (code != null ? String(code).trim() : '') || generateRedeemCode()
    const info = this._insert.run(c, v, notes, expires_at, new Date().toISOString())
    notifyPrimaryTablesMutated(this.db, ['redeem_codes'])
    return rowToRec(this._get.get(info.lastInsertRowid))
  }

  /** Unused codes only; used codes stay as the audit ledger. */
  remove(id) {
    const cleanId = normalizeId(id)
    if (cleanId == null) return false
    const removed = this._delete.run(cleanId).changes > 0
    if (removed) notifyPrimaryTablesMutated(this.db, ['redeem_codes'])
    return removed
  }

  /**
   * Redeem a code for a user: optimistic status flip + balance credit in one
   * transaction. Returns {ok, code?, error?}.
   */
  redeem(code, userId) {
    const cleanCode = String(code || '').trim()
    if (!cleanCode) return { ok: false, error: 'code_not_found' }
    const cleanUserId = String(userId || '').trim()
    if (!cleanUserId) return { ok: false, error: 'user_not_found' }
    let txResult
    try {
      txResult = withTransaction(this.db, () => {
        const rec = rowToRec(this._getByCode.get(cleanCode))
        if (!rec) throw new RedeemRollbackError('code_not_found')
        if (rec.status !== 'unused') throw new RedeemRollbackError('code_used')
        const nowMs = Date.now()
        if (isExpiredAt(rec.expires_at, nowMs)) throw new RedeemRollbackError('code_expired')
        const creditDelta = Number(rec.value)
        if (!Number.isFinite(creditDelta) || creditDelta <= 0) throw new RedeemRollbackError('code_not_found')
        const nowIso = new Date(nowMs).toISOString()
        const userRow = this._getActiveUsername.get(cleanUserId)
        if (!userRow) throw new RedeemRollbackError('user_not_found')
        const info = this._markUsed.run(cleanUserId, nowIso, rec.id)
        if (!info.changes) throw new RedeemRollbackError('code_used')
        const creditInfo = this._creditUser.run(creditDelta, nowIso, cleanUserId)
        if (!creditInfo.changes) throw new RedeemRollbackError('user_not_found')
        return { code: rowToRec(this._get.get(rec.id)), username: userRow.username }
      })
    } catch (err) {
      if (err instanceof RedeemRollbackError) return { ok: false, error: err.reason }
      throw err
    }
    this.users.invalidateUser({ id: cleanUserId, username: txResult.username })
    notifyPrimaryTablesMutated(this.db, ['redeem_codes', 'users'])
    return { ok: true, code: txResult.code }
  }

  _resolvePgPool() {
    return resolveRepoPgPool(this.db, this._pgPool)
  }

  async listAsync() {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.list()
    const { rows } = await pgPool.query('SELECT * FROM redeem_codes ORDER BY id DESC')
    return rows.map(rowToRec)
  }

  async getByCodeAsync(code) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.getByCode(code)
    const { rows } = await pgPool.query('SELECT * FROM redeem_codes WHERE code = $1', [String(code || '').trim()])
    return rowToRec(rows[0])
  }

  async createAsync({ value, notes = null, expires_at = null, code = null } = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.create({ value, notes, expires_at, code })
    const v = Number(value)
    if (!Number.isFinite(v) || v <= 0) return null
    const c = (code != null ? String(code).trim() : '') || generateRedeemCode()
    const { rows } = await pgPool.query(
      `INSERT INTO redeem_codes (code, type, value, status, notes, expires_at, created_at)
       VALUES ($1, 'balance', $2, 'unused', $3, $4, $5)
       RETURNING *`,
      [c, v, notes, expires_at, new Date().toISOString()],
    )
    notifyPrimaryTablesMutated(this.db, ['redeem_codes'])
    return rowToRec(rows[0])
  }

  async removeAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.remove(id)
    const cleanId = normalizeId(id)
    if (cleanId == null) return false
    const res = await pgPool.query("DELETE FROM redeem_codes WHERE id = $1 AND status = 'unused'", [cleanId])
    const removed = (res.rowCount || 0) > 0
    if (removed) notifyPrimaryTablesMutated(this.db, ['redeem_codes'])
    return removed
  }

  async redeemAsync(code, userId) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.redeem(code, userId)
    const cleanCode = String(code || '').trim()
    if (!cleanCode) return { ok: false, error: 'code_not_found' }
    const cleanUserId = String(userId || '').trim()
    if (!cleanUserId) return { ok: false, error: 'user_not_found' }
    let txResult
    try {
      txResult = await withPgTransaction(pgPool, async (client) => {
        const { rows: codeRows } = await client.query('SELECT * FROM redeem_codes WHERE code = $1 FOR UPDATE', [
          cleanCode,
        ])
        const rec = rowToRec(codeRows[0])
        if (!rec) throw new RedeemRollbackError('code_not_found')
        if (rec.status !== 'unused') throw new RedeemRollbackError('code_used')
        const nowMs = Date.now()
        if (isExpiredAt(rec.expires_at, nowMs)) throw new RedeemRollbackError('code_expired')
        const creditDelta = Number(rec.value)
        if (!Number.isFinite(creditDelta) || creditDelta <= 0) throw new RedeemRollbackError('code_not_found')
        const nowIso = new Date(nowMs).toISOString()
        const { rows: userRows } = await client.query(
          'UPDATE users SET balance = balance + $1, updated_at = $2 WHERE id = $3 AND deleted_at IS NULL RETURNING username',
          [creditDelta, nowIso, cleanUserId],
        )
        if (!userRows[0]) throw new RedeemRollbackError('user_not_found')
        const { rows: usedRows } = await client.query(
          `UPDATE redeem_codes SET status = 'used', used_by = $1, used_at = $2
           WHERE id = $3 AND status = 'unused'
           RETURNING *`,
          [cleanUserId, nowIso, rec.id],
        )
        if (!usedRows[0]) throw new RedeemRollbackError('code_used')
        return { code: rowToRec(usedRows[0]), username: userRows[0].username }
      })
    } catch (err) {
      if (err instanceof RedeemRollbackError) return { ok: false, error: err.reason }
      throw err
    }
    this.users.invalidateUser({ id: cleanUserId, username: txResult.username })
    notifyPrimaryTablesMutated(this.db, ['redeem_codes', 'users'])
    return { ok: true, code: txResult.code }
  }
}
