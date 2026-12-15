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

function decodeRow(row) {
  if (!row) return null
  return {
    ...row,
    status: row.status == null ? null : Number(row.status),
    bytes: Number(row.bytes || 0),
    raw_bytes: Number(row.raw_bytes || 0),
    hold: Number(row.hold || 0) === 1,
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
    const values = COLUMNS.map((c) => {
      if (c === 'hold') return row.hold ? 1 : 0
      return row[c] ?? null
    })
    this.db
      .prepare(
        `INSERT INTO evidence_files (${COLUMNS.join(', ')}) VALUES (${COLUMNS.map(() => '?').join(', ')})
         ON CONFLICT(evidence_id) DO NOTHING`,
      )
      .run(...values)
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
    return decodeRow(
      this.db
        .prepare(
          `SELECT * FROM evidence_files
           WHERE session_key = ? AND kind = ? AND hold = 0
             AND (pinned_until IS NULL OR pinned_until <= ?)
           ORDER BY created_at DESC LIMIT 1`,
        )
        .get(sessionKey, EVIDENCE_KIND_SESSION_SNAPSHOT, nowIso),
    )
  }

  /** Keep the session's current snapshot from being replaced (it is the pre-refusal baseline). */
  holdSessionSnapshots(sessionKey) {
    if (!sessionKey) return 0
    return Number(
      this.db
        .prepare('UPDATE evidence_files SET hold = 1 WHERE session_key = ? AND kind = ? AND hold = 0')
        .run(sessionKey, EVIDENCE_KIND_SESSION_SNAPSHOT)?.changes || 0,
    )
  }

  /** Delete unless pinned. Pin state is checked in the same statement, so a concurrent pin wins. */
  deleteIfUnpinned(evidenceId, nowIso) {
    return Number(
      this.db
        .prepare('DELETE FROM evidence_files WHERE evidence_id = ? AND (pinned_until IS NULL OR pinned_until <= ?)')
        .run(evidenceId, nowIso)?.changes || 0,
    )
  }

  /** Delete a rolling snapshot only if it is still neither held nor pinned. */
  deleteIfReplaceable(evidenceId, nowIso) {
    return Number(
      this.db
        .prepare(
          'DELETE FROM evidence_files WHERE evidence_id = ? AND hold = 0 AND (pinned_until IS NULL OR pinned_until <= ?)',
        )
        .run(evidenceId, nowIso)?.changes || 0,
    )
  }

  /**
   * Pin evidence for an account event. Matches `account_id` and/or `vm_id`
   * created at or after `sinceIso`. Refusal / auth-event rows inside the window
   * are pinned, plus every session snapshot (the last complete request of each
   * session). An existing longer pin is never shortened.
   */
  pinForAccountEvent({ accountId = null, vmId = null, sinceIso, untilIso, reason, nowIso }) {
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
    const res = this.db
      .prepare(
        `UPDATE evidence_files
         SET pinned_until = ?, pinned_at = ?, pin_reason = ?, unpinned_at = NULL, unpinned_by = NULL
         WHERE (${subjects.join(' OR ')})
           AND created_at >= ?
           AND (pinned_until IS NULL OR pinned_until < ?)`,
      )
      .run(untilIso, nowIso, reason, ...params, sinceIso, untilIso)
    return Number(res?.changes || 0)
  }

  pinOne(evidenceId, { untilIso, reason, nowIso }) {
    return Number(
      this.db
        .prepare(
          `UPDATE evidence_files
           SET pinned_until = ?, pinned_at = ?, pin_reason = ?, unpinned_at = NULL, unpinned_by = NULL
           WHERE evidence_id = ?`,
        )
        .run(untilIso, nowIso, reason, evidenceId)?.changes || 0,
    )
  }

  unpin({ evidenceId = null, accountId = null, vmId = null, by = null, nowIso }) {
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
    const res = this.db
      .prepare(
        `UPDATE evidence_files SET pinned_until = NULL, unpinned_at = ?, unpinned_by = ?
         WHERE ${where} AND pinned_until IS NOT NULL`,
      )
      .run(nowIso, by, ...params)
    return Number(res?.changes || 0)
  }

  list({ accountId = null, vmId = null, kind = null, pinned = null, limit = 50, nowIso } = {}) {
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
      params.push(nowIso)
    } else if (pinned === false) {
      where.push('(pinned_until IS NULL OR pinned_until <= ?)')
      params.push(nowIso)
    }
    const n = Math.max(1, Math.min(500, Number(limit) || 50))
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
  listExpired({ refusalCutoffIso, snapshotCutoffIso, nowIso, limit = 1000 }) {
    try {
      return this.db
        .prepare(
          `SELECT * FROM evidence_files
           WHERE (pinned_until IS NULL OR pinned_until <= ?)
             AND ((kind = ? AND hold = 0 AND created_at < ?)
               OR ((kind <> ? OR hold = 1) AND created_at < ?))
           ORDER BY created_at ASC LIMIT ${Math.max(1, Number(limit) || 1000)}`,
        )
        .all(
          nowIso,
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
  listUnpinnedOldest({ nowIso, limit = 1000 }) {
    try {
      return this.db
        .prepare(
          `SELECT * FROM evidence_files WHERE (pinned_until IS NULL OR pinned_until <= ?)
           ORDER BY created_at ASC LIMIT ${Math.max(1, Number(limit) || 1000)}`,
        )
        .all(nowIso)
        .map(decodeRow)
    } catch (err) {
      if (isMissingTableError(err)) return []
      throw err
    }
  }

  totalBytes() {
    try {
      return Number(this.db.prepare('SELECT COALESCE(SUM(bytes), 0) AS n FROM evidence_files').get()?.n || 0)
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
    const values = COLUMNS.map((c) => {
      if (c === 'hold') return row.hold ? 1 : 0
      return row[c] ?? null
    })
    const placeholders = COLUMNS.map((_, i) => `$${i + 1}`).join(', ')
    await pgPool.query(
      `INSERT INTO evidence_files (${COLUMNS.join(', ')}) VALUES (${placeholders})
       ON CONFLICT(evidence_id) DO NOTHING`,
      values,
    )
    notifyPrimaryTablesMutated(this.db, ['evidence_files'])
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
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.findReplaceableSnapshot(sessionKey, nowIso)
    const { rows } = await pgPool.query(
      `SELECT * FROM evidence_files
       WHERE session_key = $1 AND kind = $2 AND hold = 0
         AND (pinned_until IS NULL OR pinned_until <= $3)
       ORDER BY created_at DESC LIMIT 1`,
      [sessionKey, EVIDENCE_KIND_SESSION_SNAPSHOT, nowIso],
    )
    return decodeRow(rows[0])
  }

  async holdSessionSnapshotsAsync(sessionKey) {
    if (!sessionKey) return 0
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.holdSessionSnapshots(sessionKey)
    const res = await pgPool.query(
      'UPDATE evidence_files SET hold = 1 WHERE session_key = $1 AND kind = $2 AND hold = 0',
      [sessionKey, EVIDENCE_KIND_SESSION_SNAPSHOT],
    )
    const changed = Number(res.rowCount || 0)
    if (changed > 0) notifyPrimaryTablesMutated(this.db, ['evidence_files'])
    return changed
  }

  async deleteIfUnpinnedAsync(evidenceId, nowIso) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.deleteIfUnpinned(evidenceId, nowIso)
    const res = await pgPool.query(
      'DELETE FROM evidence_files WHERE evidence_id = $1 AND (pinned_until IS NULL OR pinned_until <= $2)',
      [evidenceId, nowIso],
    )
    const changed = Number(res.rowCount || 0)
    if (changed > 0) notifyPrimaryTablesMutated(this.db, ['evidence_files'])
    return changed
  }

  async deleteIfReplaceableAsync(evidenceId, nowIso) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.deleteIfReplaceable(evidenceId, nowIso)
    const res = await pgPool.query(
      'DELETE FROM evidence_files WHERE evidence_id = $1 AND hold = 0 AND (pinned_until IS NULL OR pinned_until <= $2)',
      [evidenceId, nowIso],
    )
    const changed = Number(res.rowCount || 0)
    if (changed > 0) notifyPrimaryTablesMutated(this.db, ['evidence_files'])
    return changed
  }

  async pinForAccountEventAsync({ accountId = null, vmId = null, sinceIso, untilIso, reason, nowIso }) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.pinForAccountEvent({ accountId, vmId, sinceIso, untilIso, reason, nowIso })
    const subjects = []
    const params = [untilIso, nowIso, reason]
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
  }

  async pinOneAsync(evidenceId, { untilIso, reason, nowIso }) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.pinOne(evidenceId, { untilIso, reason, nowIso })
    const res = await pgPool.query(
      `UPDATE evidence_files
       SET pinned_until = $1, pinned_at = $2, pin_reason = $3, unpinned_at = NULL, unpinned_by = NULL
       WHERE evidence_id = $4`,
      [untilIso, nowIso, reason, evidenceId],
    )
    const changed = Number(res.rowCount || 0)
    if (changed > 0) notifyPrimaryTablesMutated(this.db, ['evidence_files'])
    return changed
  }

  async unpinAsync({ evidenceId = null, accountId = null, vmId = null, by = null, nowIso }) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.unpin({ evidenceId, accountId, vmId, by, nowIso })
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
    const res = await pgPool.query(
      `UPDATE evidence_files SET pinned_until = NULL, unpinned_at = $1, unpinned_by = $2
       WHERE ${where} AND pinned_until IS NOT NULL`,
      [nowIso, by, target],
    )
    const changed = Number(res.rowCount || 0)
    if (changed > 0) notifyPrimaryTablesMutated(this.db, ['evidence_files'])
    return changed
  }

  async listAsync({ accountId = null, vmId = null, kind = null, pinned = null, limit = 50, nowIso } = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.list({ accountId, vmId, kind, pinned, limit, nowIso })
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
      params.push(nowIso)
      where.push(`pinned_until > $${params.length}`)
    } else if (pinned === false) {
      params.push(nowIso)
      where.push(`(pinned_until IS NULL OR pinned_until <= $${params.length})`)
    }
    const n = Math.max(1, Math.min(500, Number(limit) || 50))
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

  async listExpiredAsync({ refusalCutoffIso, snapshotCutoffIso, nowIso, limit = 1000 }) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.listExpired({ refusalCutoffIso, snapshotCutoffIso, nowIso, limit })
    try {
      const { rows } = await pgPool.query(
        `SELECT * FROM evidence_files
         WHERE (pinned_until IS NULL OR pinned_until <= $1)
           AND ((kind = $2 AND hold = 0 AND created_at < $3)
             OR ((kind <> $4 OR hold = 1) AND created_at < $5))
         ORDER BY created_at ASC LIMIT $6`,
        [
          nowIso,
          EVIDENCE_KIND_SESSION_SNAPSHOT,
          snapshotCutoffIso,
          EVIDENCE_KIND_SESSION_SNAPSHOT,
          refusalCutoffIso,
          Math.max(1, Number(limit) || 1000),
        ],
      )
      return rows.map(decodeRow)
    } catch (err) {
      if (isMissingTableError(err)) return []
      throw err
    }
  }

  async listUnpinnedOldestAsync({ nowIso, limit = 1000 }) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.listUnpinnedOldest({ nowIso, limit })
    try {
      const { rows } = await pgPool.query(
        `SELECT * FROM evidence_files WHERE (pinned_until IS NULL OR pinned_until <= $1)
         ORDER BY created_at ASC LIMIT $2`,
        [nowIso, Math.max(1, Number(limit) || 1000)],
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
      return Number(rows[0]?.n || 0)
    } catch (err) {
      if (isMissingTableError(err)) return 0
      throw err
    }
  }
}
