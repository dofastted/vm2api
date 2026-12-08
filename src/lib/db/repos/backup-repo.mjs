/**
 * backup_records repository — ledger of local backup archives.
 */

import { getDb } from '../database.mjs'
import { notifyPrimaryTablesMutated, resolveRepoPgPool } from '../pg/repo-helper.mjs'

const COLUMNS = [
  'id',
  'created_at',
  'kind',
  'status',
  'file_path',
  'file_name',
  'size_bytes',
  'sha256',
  'db_bytes',
  'includes_json',
  'error',
  'note',
]

function normalizeNullableInt(value) {
  if (value == null || value === '') return null
  const n = Number(value)
  return Number.isFinite(n) ? Math.trunc(n) : null
}

function fromRow(row) {
  if (!row) return null
  let includes = null
  try {
    includes = row.includes_json ? JSON.parse(row.includes_json) : null
  } catch {}
  return {
    ...row,
    size_bytes: normalizeNullableInt(row.size_bytes),
    db_bytes: normalizeNullableInt(row.db_bytes),
    includes,
  }
}

export class BackupRepo {
  constructor(db = getDb(), { pgPool = null } = {}) {
    this.db = db
    this._pgPool = pgPool
    this._insert = db.prepare(`
      INSERT INTO backup_records (${COLUMNS.join(', ')})
      VALUES (${COLUMNS.map(() => '?').join(', ')})
    `)
    this._get = db.prepare('SELECT * FROM backup_records WHERE id = ?')
    this._list = db.prepare('SELECT * FROM backup_records ORDER BY created_at DESC LIMIT ?')
    this._remove = db.prepare('DELETE FROM backup_records WHERE id = ?')
  }

  insert(rec) {
    this._insert.run(
      ...COLUMNS.map((c) => {
        if (c === 'includes_json') return rec.includes ? JSON.stringify(rec.includes) : (rec.includes_json ?? null)
        if (c === 'size_bytes' || c === 'db_bytes') return normalizeNullableInt(rec[c])
        return rec[c] ?? null
      }),
    )
    return this.get(rec.id)
  }

  get(id) {
    return fromRow(this._get.get(id))
  }

  list({ limit = 100 } = {}) {
    return this._list.all(Math.max(1, Math.min(500, Number(limit) || 100))).map(fromRow)
  }

  remove(id) {
    return this._remove.run(id).changes > 0
  }

  lastSuccessful({ kinds = null } = {}) {
    const rows = this.list({ limit: 200 })
    return rows.find((r) => r.status === 'ok' && (!kinds || kinds.includes(r.kind))) || null
  }

  /** Successful non-pre_restore backups beyond `keep` newest. */
  beyondRetention(keep) {
    const rows = this.list({ limit: 500 }).filter((r) => r.status === 'ok' && r.kind !== 'pre_restore')
    return rows.slice(Math.max(0, keep))
  }

  /** pre_restore backups beyond `keep` newest. */
  preRestoreBeyond(keep = 3) {
    const rows = this.list({ limit: 500 }).filter((r) => r.status === 'ok' && r.kind === 'pre_restore')
    return rows.slice(Math.max(0, keep))
  }

  _resolvePgPool() {
    return resolveRepoPgPool(this.db, this._pgPool)
  }

  async insertAsync(rec) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.insert(rec)
    const placeholders = COLUMNS.map((_, i) => `$${i + 1}`).join(', ')
    const values = COLUMNS.map((c) => {
      if (c === 'includes_json') return rec.includes ? JSON.stringify(rec.includes) : (rec.includes_json ?? null)
      if (c === 'size_bytes' || c === 'db_bytes') return normalizeNullableInt(rec[c])
      return rec[c] ?? null
    })
    const { rows } = await pgPool.query(
      `INSERT INTO backup_records (${COLUMNS.join(', ')}) VALUES (${placeholders}) RETURNING *`,
      values,
    )
    notifyPrimaryTablesMutated(this.db, ['backup_records'])
    return fromRow(rows[0])
  }

  async getAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.get(id)
    const { rows } = await pgPool.query('SELECT * FROM backup_records WHERE id = $1', [id])
    return fromRow(rows[0])
  }

  async listAsync({ limit = 100 } = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.list({ limit })
    const n = Math.max(1, Math.min(500, Number(limit) || 100))
    const { rows } = await pgPool.query('SELECT * FROM backup_records ORDER BY created_at DESC LIMIT $1', [n])
    return rows.map(fromRow)
  }

  async removeAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.remove(id)
    const res = await pgPool.query('DELETE FROM backup_records WHERE id = $1', [id])
    const removed = (res.rowCount || 0) > 0
    if (removed) notifyPrimaryTablesMutated(this.db, ['backup_records'])
    return removed
  }

  async lastSuccessfulAsync({ kinds = null } = {}) {
    const rows = await this.listAsync({ limit: 200 })
    return rows.find((r) => r.status === 'ok' && (!kinds || kinds.includes(r.kind))) || null
  }

  async beyondRetentionAsync(keep) {
    const rows = (await this.listAsync({ limit: 500 })).filter((r) => r.status === 'ok' && r.kind !== 'pre_restore')
    return rows.slice(Math.max(0, keep))
  }

  async preRestoreBeyondAsync(keep = 3) {
    const rows = (await this.listAsync({ limit: 500 })).filter((r) => r.status === 'ok' && r.kind === 'pre_restore')
    return rows.slice(Math.max(0, keep))
  }
}
