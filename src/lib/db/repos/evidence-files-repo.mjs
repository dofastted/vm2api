/**
 * Metadata for full-body evidence files (`evidence_files`).
 *
 * Bodies are gzip files on disk (see `lib/admin/evidence-store.mjs`); this repo
 * only tracks where they are, their hashes and pin state. Pinned rows
 * (`pinned_until` in the future) are excluded from every retention query here,
 * so ordinary cleanup can never remove evidence held for an account event.
 */
import { getDb } from '../database.mjs'
import { notifyPrimaryTablesMutated, resolveRepoPgPool } from '../pg/repo-helper.mjs'

export const EVIDENCE_KIND_REFUSAL = 'refusal'
export const EVIDENCE_KIND_AUTH_EVENT = 'auth_event'
export const EVIDENCE_KIND_SESSION_SNAPSHOT = 'session_snapshot'

const COLUMNS = [
  'evidence_id',
  'kind',
  'request_id',
  'account_id',
  'vm_id',
  'session_key',
  'status',
  'error_code',
  'error_class',
  'path',
  'sha256',
  'bytes',
  'raw_bytes',
  'hold',
  'created_at',
  'pinned_until',
  'pinned_at',
  'pin_reason',
  'unpinned_at',
  'unpinned_by',
]

function isMissingTableError(err) {
  if (!err) return false
  if (err.code === '42P01') return true
  return /no such table|does not exist/i.test(String(err.message || ''))
}

const PG_INT32_MAX = 2_147_483_647
const PG_INT32_MIN = -2_147_483_648
const MAX_LIST_LIMIT = 500
const MAX_SCAN_LIMIT = 10_000

function toHoldBit(value) {
  if (typeof value === 'boolean') return value ? 1 : 0
  if (typeof value === 'number') return value === 1 ? 1 : 0
  if (typeof value === 'string') {
    const s = value.trim().toLowerCase()
    return s === '1' || s === 'true' ? 1 : 0
  }
  return 0
}

function toNonNegBigIntNumber(value, fallback = 0) {
  if (value == null || typeof value === 'boolean') return fallback
  if (typeof value === 'bigint') {
    if (value <= 0n) return 0
    return value > BigInt(Number.MAX_SAFE_INTEGER) ? Number.MAX_SAFE_INTEGER : Number(value)
  }
  if (typeof value === 'string' && value.trim() === '') return fallback
  const n = Number(value)
  if (!Number.isFinite(n) || n <= 0) return 0
  return Math.min(Number.MAX_SAFE_INTEGER, Math.trunc(n))
}

function toNullablePgInt32(value) {
  if (value == null || typeof value === 'boolean') return null
  if (typeof value === 'string' && value.trim() === '') return null
  const n = Number(value)
  if (!Number.isFinite(n)) return null
  return Math.min(PG_INT32_MAX, Math.max(PG_INT32_MIN, Math.trunc(n)))
}

function normalizeLimit(value, fallback, max) {
  if (value == null || typeof value === 'boolean') return fallback
  const n = Number(value)
  if (!Number.isFinite(n)) return fallback
  const t = Math.trunc(n)
  if (t === 0) return fallback
  return Math.max(1, Math.min(max, t))
}

function encodeInsertValues(row = {}) {
  const safeRow = row && typeof row === 'object' ? row : {}
  const fallbackCreatedAt = new Date().toISOString()
  return COLUMNS.map((c) => {
    if (c === 'hold') return toHoldBit(safeRow.hold)
    if (c === 'bytes') return toNonNegBigIntNumber(safeRow.bytes, 0)
    if (c === 'raw_bytes') return toNonNegBigIntNumber(safeRow.raw_bytes, 0)
    if (c === 'status') return toNullablePgInt32(safeRow.status)
    if (c === 'created_at') {
      return typeof safeRow.created_at === 'string' && safeRow.created_at.trim()
        ? safeRow.created_at.trim()
        : fallbackCreatedAt
    }
    return safeRow[c] ?? null
  })
}

function decodeRow(row) {
  if (!row) return null
  return {
    ...row,
    status: toNullablePgInt32(row.status),
    bytes: toNonNegBigIntNumber(row.bytes, 0),
    raw_bytes: toNonNegBigIntNumber(row.raw_bytes, 0),
    hold: toHoldBit(row.hold) === 1,
  }
}

export function isPinnedRow(row, nowIso = new Date().toISOString()) {
  return Boolean(row?.pinned_until && String(row.pinned_until) > nowIso)
}

export class EvidenceFilesRepo {
  constructor(db = getDb(), { pgPool = null } = {}) {
    this.db = db
    this._pgPool = pgPool
  }

  insert(row) {
    const values = encodeInsertValues(row)
    const res = this.db
      .prepare(
        `INSERT INTO evidence_files (${COLUMNS.join(', ')}) VALUES (${COLUMNS.map(() => '?').join(', ')})
         ON CONFLICT(evidence_id) DO NOTHING`,
      )
      .run(...values)
    if (Number(res?.changes || 0) > 0) notifyPrimaryTablesMutated(this.db, ['evidence_files'])
  }

  get(evidenceId) {
    try {
      return decodeRow(this.db.prepare('SELECT * FROM evidence_files WHERE evidence_id = ?').get(evidenceId))
    } catch (err) {
      if (isMissingTableError(err)) return null
      throw err
    }
  }

  listByRequestId(requestId) {
    try {
      return this.db
        .prepare('SELECT * FROM evidence_files WHERE request_id = ? ORDER BY created_at ASC')
        .all(requestId)
        .map(decodeRow)
    } catch (err) {
      if (isMissingTableError(err)) return []
      throw err
    }
  }

  /** Latest rolling snapshot for a session that is not held by a refusal or pin. */
  findReplaceableSnapshot(sessionKey, nowIso = new Date().toISOString()) {
    const effectiveNow = nowIso || new Date().toISOString()
    try {
      return decodeRow(
        this.db
          .prepare(
            `SELECT * FROM evidence_files
             WHERE session_key = ? AND kind = ? AND hold = 0
               AND (pinned_until IS NULL OR pinned_until <= ?)
             ORDER BY created_at DESC LIMIT 1`,
          )
          .get(sessionKey, EVIDENCE_KIND_SESSION_SNAPSHOT, effectiveNow),
      )
    } catch (err) {
      if (isMissingTableError(err)) return null
      throw err
    }
  }

  /** Keep the session's current snapshot from being replaced (it is the pre-refusal baseline). */
  holdSessionSnapshots(sessionKey) {
    if (!sessionKey) return 0
    try {
      const changed = Number(
        this.db
          .prepare('UPDATE evidence_files SET hold = 1 WHERE session_key = ? AND kind = ? AND hold = 0')
          .run(sessionKey, EVIDENCE_KIND_SESSION_SNAPSHOT)?.changes || 0,
      )
      if (changed > 0) notifyPrimaryTablesMutated(this.db, ['evidence_files'])
      return changed
    } catch (err) {
      if (isMissingTableError(err)) return 0
      throw err
    }
  }

  /** Delete unless pinned. Pin state is checked in the same statement, so a concurrent pin wins. */
  deleteIfUnpinned(evidenceId, nowIso = new Date().toISOString()) {
    const effectiveNow = nowIso || new Date().toISOString()
    try {
      const changed = Number(
        this.db
          .prepare('DELETE FROM evidence_files WHERE evidence_id = ? AND (pinned_until IS NULL OR pinned_until <= ?)')
          .run(evidenceId, effectiveNow)?.changes || 0,
      )
      if (changed > 0) notifyPrimaryTablesMutated(this.db, ['evidence_files'])
      return changed
    } catch (err) {
      if (isMissingTableError(err)) return 0
      throw err
    }
  }

  /** Delete a rolling snapshot only if it is still neither held nor pinned. */
  deleteIfReplaceable(evidenceId, nowIso = new Date().toISOString()) {
    const effectiveNow = nowIso || new Date().toISOString()
    try {
      const changed = Number(
        this.db
          .prepare(
            'DELETE FROM evidence_files WHERE evidence_id = ? AND hold = 0 AND (pinned_until IS NULL OR pinned_until <= ?)',
          )
          .run(evidenceId, effectiveNow)?.changes || 0,
      )
      if (changed > 0) notifyPrimaryTablesMutated(this.db, ['evidence_files'])
      return changed
    } catch (err) {
      if (isMissingTableError(err)) return 0
      throw err
    }
  }

  /**
   * Pin evidence for an account event. Matches `account_id` and/or `vm_id`
   * created at or after `sinceIso`. Refusal / auth-event rows inside the window
   * are pinned, plus every session snapshot (the last complete request of each
   * session). An existing longer pin is never shortened.
   */
  pinForAccountEvent({
    accountId = null,
    vmId = null,
    sinceIso,
    untilIso,
    reason,
    nowIso = new Date().toISOString(),
  } = {}) {
    const effectiveNow = nowIso || new Date().toISOString()
    const subjects = []
    const params = []
    if (accountId) {
      subjects.push('account_id = ?')
      params.push(accountId)
    }
    if (vmId) {
      subjects.push('vm_id = ?')
      params.push(vmId)
    }
    if (!subjects.length) return 0
    try {
      const res = this.db
        .prepare(
          `UPDATE evidence_files
           SET pinned_until = ?, pinned_at = ?, pin_reason = ?, unpinned_at = NULL, unpinned_by = NULL
           WHERE (${subjects.join(' OR ')})
             AND created_at >= ?
             AND (pinned_until IS NULL OR pinned_until < ?)`,
        )
        .run(untilIso, effectiveNow, reason ?? null, ...params, sinceIso, untilIso)
      const changed = Number(res?.changes || 0)
      if (changed > 0) notifyPrimaryTablesMutated(this.db, ['evidence_files'])
      return changed
    } catch (err) {
      if (isMissingTableError(err)) return 0
      throw err
    }
  }

  pinOne(evidenceId, { untilIso, reason, nowIso = new Date().toISOString() } = {}) {
    const effectiveNow = nowIso || new Date().toISOString()
    try {
      const changed = Number(
        this.db
          .prepare(
            `UPDATE evidence_files
             SET pinned_until = ?, pinned_at = ?, pin_reason = ?, unpinned_at = NULL, unpinned_by = NULL
             WHERE evidence_id = ?`,
          )
          .run(untilIso, effectiveNow, reason ?? null, evidenceId)?.changes || 0,
      )
      if (changed > 0) notifyPrimaryTablesMutated(this.db, ['evidence_files'])
      return changed
    } catch (err) {
      if (isMissingTableError(err)) return 0
      throw err
    }
  }

  unpin({ evidenceId = null, accountId = null, vmId = null, by = null, nowIso = new Date().toISOString() } = {}) {
    const effectiveNow = nowIso || new Date().toISOString()
    let where
    let params
    if (evidenceId) {
      where = 'evidence_id = ?'
      params = [evidenceId]
    } else if (accountId) {
      where = 'account_id = ?'
      params = [accountId]
    } else if (vmId) {
      where = 'vm_id = ?'
      params = [vmId]
    } else {
      return 0
    }
    try {
      const res = this.db
        .prepare(
          `UPDATE evidence_files SET pinned_until = NULL, unpinned_at = ?, unpinned_by = ?
           WHERE ${where} AND pinned_until IS NOT NULL`,
        )
        .run(effectiveNow, by, ...params)
      const changed = Number(res?.changes || 0)
      if (changed > 0) notifyPrimaryTablesMutated(this.db, ['evidence_files'])
      return changed
    } catch (err) {
      if (isMissingTableError(err)) return 0
      throw err
    }
  }

  list({
    accountId = null,
    vmId = null,
    kind = null,
    pinned = null,
    limit = 50,
    nowIso = new Date().toISOString(),
  } = {}) {
    const effectiveNow = nowIso || new Date().toISOString()
    const where = []
    const params = []
    if (accountId) {
      where.push('account_id = ?')
      params.push(accountId)
    }
    if (vmId) {
      where.push('vm_id = ?')
      params.push(vmId)
    }
    if (kind) {
      where.push('kind = ?')
      params.push(kind)
    }
    if (pinned === true) {
      where.push('pinned_until > ?')
      params.push(effectiveNow)
    } else if (pinned === false) {
      where.push('(pinned_until IS NULL OR pinned_until <= ?)')
      params.push(effectiveNow)
    }
    const n = normalizeLimit(limit, 50, MAX_LIST_LIMIT)
    try {
      return this.db
        .prepare(
          `SELECT * FROM evidence_files ${where.length ? `WHERE ${where.join(' AND ')}` : ''}
           ORDER BY created_at DESC LIMIT ${n}`,
        )
        .all(...params)
        .map(decodeRow)
    } catch (err) {
      if (isMissingTableError(err)) return []
      throw err
    }
  }

  /**
   * Unpinned rows past their retention window, oldest first. Rolling session
   * snapshots use the short snapshot window; refusal / auth-event rows and
   * held pre-refusal snapshots use the longer problem-evidence window.
   */
  listExpired({ refusalCutoffIso, snapshotCutoffIso, nowIso = new Date().toISOString(), limit = 1000 } = {}) {
    const effectiveNow = nowIso || new Date().toISOString()
    const n = normalizeLimit(limit, 1000, MAX_SCAN_LIMIT)
    try {
      return this.db
        .prepare(
          `SELECT * FROM evidence_files
           WHERE (pinned_until IS NULL OR pinned_until <= ?)
             AND ((kind = ? AND hold = 0 AND created_at < ?)
               OR ((kind <> ? OR hold = 1) AND created_at < ?))
           ORDER BY created_at ASC LIMIT ${n}`,
        )
        .all(
          effectiveNow,
          EVIDENCE_KIND_SESSION_SNAPSHOT,
          snapshotCutoffIso,
          EVIDENCE_KIND_SESSION_SNAPSHOT,
          refusalCutoffIso,
        )
        .map(decodeRow)
    } catch (err) {
      if (isMissingTableError(err)) return []
      throw err
    }
  }

  /** Unpinned rows oldest first, for enforcing the total byte budget. */
  listUnpinnedOldest({ nowIso = new Date().toISOString(), limit = 1000 } = {}) {
    const effectiveNow = nowIso || new Date().toISOString()
    const n = normalizeLimit(limit, 1000, MAX_SCAN_LIMIT)
    try {
      return this.db
        .prepare(
          `SELECT * FROM evidence_files WHERE (pinned_until IS NULL OR pinned_until <= ?)
           ORDER BY created_at ASC LIMIT ${n}`,
        )
        .all(effectiveNow)
        .map(decodeRow)
    } catch (err) {
      if (isMissingTableError(err)) return []
      throw err
    }
  }

  totalBytes() {
    try {
      return toNonNegBigIntNumber(
        this.db.prepare('SELECT COALESCE(SUM(bytes), 0) AS n FROM evidence_files').get()?.n,
        0,
      )
    } catch (err) {
      if (isMissingTableError(err)) return 0
      throw err
    }
  }

  _resolvePgPool() {
    return resolveRepoPgPool(this.db, this._pgPool)
  }

  async insertAsync(row) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.insert(row)
    const values = encodeInsertValues(row)
    const placeholders = COLUMNS.map((_, i) => `$${i + 1}`).join(', ')
    const res = await pgPool.query(
      `INSERT INTO evidence_files (${COLUMNS.join(', ')}) VALUES (${placeholders})
       ON CONFLICT(evidence_id) DO NOTHING`,
      values,
    )
    if (Number(res?.rowCount || 0) > 0) notifyPrimaryTablesMutated(this.db, ['evidence_files'])
  }

  async getAsync(evidenceId) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.get(evidenceId)
    try {
      const { rows } = await pgPool.query('SELECT * FROM evidence_files WHERE evidence_id = $1', [evidenceId])
      return decodeRow(rows[0])
    } catch (err) {
      if (isMissingTableError(err)) return null
      throw err
    }
  }

  async listByRequestIdAsync(requestId) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.listByRequestId(requestId)
    try {
      const { rows } = await pgPool.query(
        'SELECT * FROM evidence_files WHERE request_id = $1 ORDER BY created_at ASC',
        [requestId],
      )
      return rows.map(decodeRow)
    } catch (err) {
      if (isMissingTableError(err)) return []
      throw err
    }
  }

  async findReplaceableSnapshotAsync(sessionKey, nowIso = new Date().toISOString()) {
    const effectiveNow = nowIso || new Date().toISOString()
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.findReplaceableSnapshot(sessionKey, effectiveNow)
    try {
      const { rows } = await pgPool.query(
        `SELECT * FROM evidence_files
         WHERE session_key = $1 AND kind = $2 AND hold = 0
           AND (pinned_until IS NULL OR pinned_until <= $3)
         ORDER BY created_at DESC LIMIT 1`,
        [sessionKey, EVIDENCE_KIND_SESSION_SNAPSHOT, effectiveNow],
      )
      return decodeRow(rows[0])
    } catch (err) {
      if (isMissingTableError(err)) return null
      throw err
    }
  }

  async holdSessionSnapshotsAsync(sessionKey) {
    if (!sessionKey) return 0
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.holdSessionSnapshots(sessionKey)
    try {
      const res = await pgPool.query(
        'UPDATE evidence_files SET hold = 1 WHERE session_key = $1 AND kind = $2 AND hold = 0',
        [sessionKey, EVIDENCE_KIND_SESSION_SNAPSHOT],
      )
      const changed = Number(res.rowCount || 0)
      if (changed > 0) notifyPrimaryTablesMutated(this.db, ['evidence_files'])
      return changed
    } catch (err) {
      if (isMissingTableError(err)) return 0
      throw err
    }
  }

  async deleteIfUnpinnedAsync(evidenceId, nowIso = new Date().toISOString()) {
    const effectiveNow = nowIso || new Date().toISOString()
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.deleteIfUnpinned(evidenceId, effectiveNow)
    try {
      const res = await pgPool.query(
        'DELETE FROM evidence_files WHERE evidence_id = $1 AND (pinned_until IS NULL OR pinned_until <= $2)',
        [evidenceId, effectiveNow],
      )
      const changed = Number(res.rowCount || 0)
      if (changed > 0) notifyPrimaryTablesMutated(this.db, ['evidence_files'])
      return changed
    } catch (err) {
      if (isMissingTableError(err)) return 0
      throw err
    }
  }

  async deleteIfReplaceableAsync(evidenceId, nowIso = new Date().toISOString()) {
    const effectiveNow = nowIso || new Date().toISOString()
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.deleteIfReplaceable(evidenceId, effectiveNow)
    try {
      const res = await pgPool.query(
        'DELETE FROM evidence_files WHERE evidence_id = $1 AND hold = 0 AND (pinned_until IS NULL OR pinned_until <= $2)',
        [evidenceId, effectiveNow],
      )
      const changed = Number(res.rowCount || 0)
      if (changed > 0) notifyPrimaryTablesMutated(this.db, ['evidence_files'])
      return changed
    } catch (err) {
      if (isMissingTableError(err)) return 0
      throw err
    }
  }

  async pinForAccountEventAsync({
    accountId = null,
    vmId = null,
    sinceIso,
    untilIso,
    reason,
    nowIso = new Date().toISOString(),
  } = {}) {
    const effectiveNow = nowIso || new Date().toISOString()
    const pgPool = this._resolvePgPool()
    if (!pgPool) {
      return this.pinForAccountEvent({
        accountId,
        vmId,
        sinceIso,
        untilIso,
        reason,
        nowIso: effectiveNow,
      })
    }
    const subjects = []
    const params = [untilIso, effectiveNow, reason ?? null]
    if (accountId) {
      params.push(accountId)
      subjects.push(`account_id = $${params.length}`)
    }
    if (vmId) {
      params.push(vmId)
      subjects.push(`vm_id = $${params.length}`)
    }
    if (!subjects.length) return 0
    params.push(sinceIso)
    const sinceIdx = params.length
    params.push(untilIso)
    const untilIdx = params.length
    try {
      const res = await pgPool.query(
        `UPDATE evidence_files
         SET pinned_until = $1, pinned_at = $2, pin_reason = $3, unpinned_at = NULL, unpinned_by = NULL
         WHERE (${subjects.join(' OR ')})
           AND created_at >= $${sinceIdx}
           AND (pinned_until IS NULL OR pinned_until < $${untilIdx})`,
        params,
      )
      const changed = Number(res.rowCount || 0)
      if (changed > 0) notifyPrimaryTablesMutated(this.db, ['evidence_files'])
      return changed
    } catch (err) {
      if (isMissingTableError(err)) return 0
      throw err
    }
  }

  async pinOneAsync(evidenceId, { untilIso, reason, nowIso = new Date().toISOString() } = {}) {
    const effectiveNow = nowIso || new Date().toISOString()
    const pgPool = this._resolvePgPool()
    if (!pgPool)
      return this.pinOne(evidenceId, {
        untilIso,
        reason,
        nowIso: effectiveNow,
      })
    try {
      const res = await pgPool.query(
        `UPDATE evidence_files
         SET pinned_until = $1, pinned_at = $2, pin_reason = $3, unpinned_at = NULL, unpinned_by = NULL
         WHERE evidence_id = $4`,
        [untilIso, effectiveNow, reason ?? null, evidenceId],
      )
      const changed = Number(res.rowCount || 0)
      if (changed > 0) notifyPrimaryTablesMutated(this.db, ['evidence_files'])
      return changed
    } catch (err) {
      if (isMissingTableError(err)) return 0
      throw err
    }
  }

  async unpinAsync({
    evidenceId = null,
    accountId = null,
    vmId = null,
    by = null,
    nowIso = new Date().toISOString(),
  } = {}) {
    const effectiveNow = nowIso || new Date().toISOString()
    const pgPool = this._resolvePgPool()
    if (!pgPool)
      return this.unpin({
        evidenceId,
        accountId,
        vmId,
        by,
        nowIso: effectiveNow,
      })
    let where
    let target
    if (evidenceId) {
      where = 'evidence_id = $3'
      target = evidenceId
    } else if (accountId) {
      where = 'account_id = $3'
      target = accountId
    } else if (vmId) {
      where = 'vm_id = $3'
      target = vmId
    } else {
      return 0
    }
    try {
      const res = await pgPool.query(
        `UPDATE evidence_files SET pinned_until = NULL, unpinned_at = $1, unpinned_by = $2
         WHERE ${where} AND pinned_until IS NOT NULL`,
        [effectiveNow, by, target],
      )
      const changed = Number(res.rowCount || 0)
      if (changed > 0) notifyPrimaryTablesMutated(this.db, ['evidence_files'])
      return changed
    } catch (err) {
      if (isMissingTableError(err)) return 0
      throw err
    }
  }

  async listAsync({
    accountId = null,
    vmId = null,
    kind = null,
    pinned = null,
    limit = 50,
    nowIso = new Date().toISOString(),
  } = {}) {
    const effectiveNow = nowIso || new Date().toISOString()
    const pgPool = this._resolvePgPool()
    if (!pgPool)
      return this.list({
        accountId,
        vmId,
        kind,
        pinned,
        limit,
        nowIso: effectiveNow,
      })
    const where = []
    const params = []
    if (accountId) {
      params.push(accountId)
      where.push(`account_id = $${params.length}`)
    }
    if (vmId) {
      params.push(vmId)
      where.push(`vm_id = $${params.length}`)
    }
    if (kind) {
      params.push(kind)
      where.push(`kind = $${params.length}`)
    }
    if (pinned === true) {
      params.push(effectiveNow)
      where.push(`pinned_until > $${params.length}`)
    } else if (pinned === false) {
      params.push(effectiveNow)
      where.push(`(pinned_until IS NULL OR pinned_until <= $${params.length})`)
    }
    const n = normalizeLimit(limit, 50, MAX_LIST_LIMIT)
    params.push(n)
    try {
      const { rows } = await pgPool.query(
        `SELECT * FROM evidence_files ${where.length ? `WHERE ${where.join(' AND ')}` : ''}
         ORDER BY created_at DESC LIMIT $${params.length}`,
        params,
      )
      return rows.map(decodeRow)
    } catch (err) {
      if (isMissingTableError(err)) return []
      throw err
    }
  }

  async listExpiredAsync({
    refusalCutoffIso,
    snapshotCutoffIso,
    nowIso = new Date().toISOString(),
    limit = 1000,
  } = {}) {
    const effectiveNow = nowIso || new Date().toISOString()
    const pgPool = this._resolvePgPool()
    if (!pgPool) {
      return this.listExpired({
        refusalCutoffIso,
        snapshotCutoffIso,
        nowIso: effectiveNow,
        limit,
      })
    }
    const n = normalizeLimit(limit, 1000, MAX_SCAN_LIMIT)
    try {
      const { rows } = await pgPool.query(
        `SELECT * FROM evidence_files
         WHERE (pinned_until IS NULL OR pinned_until <= $1)
           AND ((kind = $2 AND hold = 0 AND created_at < $3)
             OR ((kind <> $4 OR hold = 1) AND created_at < $5))
         ORDER BY created_at ASC LIMIT $6`,
        [
          effectiveNow,
          EVIDENCE_KIND_SESSION_SNAPSHOT,
          snapshotCutoffIso,
          EVIDENCE_KIND_SESSION_SNAPSHOT,
          refusalCutoffIso,
          n,
        ],
      )
      return rows.map(decodeRow)
    } catch (err) {
      if (isMissingTableError(err)) return []
      throw err
    }
  }

  async listUnpinnedOldestAsync({ nowIso = new Date().toISOString(), limit = 1000 } = {}) {
    const effectiveNow = nowIso || new Date().toISOString()
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.listUnpinnedOldest({ nowIso: effectiveNow, limit })
    const n = normalizeLimit(limit, 1000, MAX_SCAN_LIMIT)
    try {
      const { rows } = await pgPool.query(
        `SELECT * FROM evidence_files WHERE (pinned_until IS NULL OR pinned_until <= $1)
         ORDER BY created_at ASC LIMIT $2`,
        [effectiveNow, n],
      )
      return rows.map(decodeRow)
    } catch (err) {
      if (isMissingTableError(err)) return []
      throw err
    }
  }

  async totalBytesAsync() {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.totalBytes()
    try {
      const { rows } = await pgPool.query('SELECT COALESCE(SUM(bytes), 0) AS n FROM evidence_files')
      return toNonNegBigIntNumber(rows[0]?.n, 0)
    } catch (err) {
      if (isMissingTableError(err)) return 0
      throw err
    }
  }
}
