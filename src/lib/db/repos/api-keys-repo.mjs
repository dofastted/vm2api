/**
 * api_keys repository — persistence for managed client API keys.
 * Pure SQL layer; business rules stay in lib/api-keys.mjs (ApiKeyStore).
 *
 * Keys have user_id/group_id ownership and a USD quota (quota/quota_used)
 * plus 5h/1d/7d USD rate-limit windows. The legacy request-count quota pair
 * is quota_requests / quota_requests_used. Soft delete via deleted_at.
 */

import { getDb } from '../database.mjs'
import { notifyPrimaryTablesMutated, resolveRepoPgPool } from '../pg/repo-helper.mjs'

const COLUMNS = [
  'id',
  'name',
  'key',
  'status',
  'max_concurrency',
  'quota_requests',
  'quota_requests_used',
  'rpm',
  'expires_at',
  'created_at',
  'updated_at',
  'last_used_at',
  'requests',
  'tokens_in',
  'tokens_out',
  'cache_read_tokens',
  'cache_creation_tokens',
  'key_hash',
  'key_prefix',
  'key_suffix',
  'category',
  'api_endpoint_id',
  'group_type',
  'allowed_vms',
  'vm_pool_id',
  'allowed_models',
  'permission_tier',
  'owner_id',
  'allowed_endpoints',
  'allowed_gemini_envs',
  'key_secret',
  'user_id',
  'group_id',
  'quota',
  'quota_used',
  'rate_limit_5h',
  'rate_limit_1d',
  'rate_limit_7d',
  'usage_5h',
  'usage_1d',
  'usage_7d',
  'window_5h_start',
  'window_1d_start',
  'window_7d_start',
  'ip_whitelist',
  'ip_blacklist',
  'deleted_at',
]

const WINDOWS = [
  { usage: 'usage_5h', start: 'window_5h_start', ms: 5 * 3600 * 1000 },
  { usage: 'usage_1d', start: 'window_1d_start', ms: 24 * 3600 * 1000 },
  { usage: 'usage_7d', start: 'window_7d_start', ms: 7 * 24 * 3600 * 1000 },
]

const NUMERIC_DEFAULT_0 = new Set([
  'quota_requests',
  'quota_requests_used',
  'requests',
  'tokens_in',
  'tokens_out',
  'quota',
  'quota_used',
  'rate_limit_5h',
  'rate_limit_1d',
  'rate_limit_7d',
  'usage_5h',
  'usage_1d',
  'usage_7d',
])

function rowToRec(row) {
  if (!row) return null
  return { ...row }
}

const JSON_ARRAY_COLUMNS = new Set(['allowed_vms', 'allowed_models', 'allowed_endpoints', 'allowed_gemini_envs'])

function toValue(rec, c) {
  const v = rec[c]
  if (v == null) {
    if (c === 'category') return 'oauth'
    if (c === 'group_type') return 'all'
    if (c === 'permission_tier') return 'platform'
    if (JSON_ARRAY_COLUMNS.has(c)) return '[]'
    return NUMERIC_DEFAULT_0.has(c) ? 0 : null
  }
  if (JSON_ARRAY_COLUMNS.has(c) && Array.isArray(v)) {
    return JSON.stringify(v)
  }
  return v
}

const UPDATE_COLUMNS = COLUMNS.filter((c) => c !== 'id')
const PG_INSERT_SQL = `INSERT INTO api_keys (${COLUMNS.join(', ')}) VALUES (${COLUMNS.map((_, i) => `$${i + 1}`).join(', ')}) RETURNING *`
const PG_UPDATE_SQL = `UPDATE api_keys SET ${UPDATE_COLUMNS.map((c, i) => `${c} = $${i + 1}`).join(', ')} WHERE id = $${UPDATE_COLUMNS.length + 1} RETURNING *`
const PG_RECORD_USAGE_SQL = `
  UPDATE api_keys SET
    requests = requests + 1,
    quota_requests_used = quota_requests_used + 1,
    tokens_in = tokens_in + $1,
    tokens_out = tokens_out + $2,
    cache_read_tokens = COALESCE(cache_read_tokens, 0) + $3,
    cache_creation_tokens = COALESCE(cache_creation_tokens, 0) + $4,
    quota_used = quota_used + $5,
    usage_5h = $6, window_5h_start = $7,
    usage_1d = $8, window_1d_start = $9,
    usage_7d = $10, window_7d_start = $11,
    last_used_at = $12,
    updated_at = $13
  WHERE id = $14 AND deleted_at IS NULL
  RETURNING *
`

export class ApiKeysRepo {
  constructor(db = getDb(), { pgPool = null } = {}) {
    this.db = db
    this._pgPool = pgPool || null
    this._list = db.prepare('SELECT * FROM api_keys WHERE deleted_at IS NULL ORDER BY created_at')
    this._get = db.prepare('SELECT * FROM api_keys WHERE id = ? AND deleted_at IS NULL')
    this._getByKey = db.prepare('SELECT * FROM api_keys WHERE key = ? AND deleted_at IS NULL')
    this._getByHash = db.prepare('SELECT * FROM api_keys WHERE key_hash = ? AND deleted_at IS NULL')
    this._insert = db.prepare(`
      INSERT INTO api_keys (${COLUMNS.join(', ')})
      VALUES (${COLUMNS.map(() => '?').join(', ')})
    `)
    this._delete = db.prepare('DELETE FROM api_keys WHERE id = ?')
    this._recordUsage = db.prepare(`
      UPDATE api_keys SET
        requests = requests + 1,
        quota_requests_used = quota_requests_used + 1,
        tokens_in = tokens_in + ?,
        tokens_out = tokens_out + ?,
        cache_read_tokens = COALESCE(cache_read_tokens, 0) + ?,
        cache_creation_tokens = COALESCE(cache_creation_tokens, 0) + ?,
        quota_used = quota_used + ?,
        usage_5h = ?, window_5h_start = ?,
        usage_1d = ?, window_1d_start = ?,
        usage_7d = ?, window_7d_start = ?,
        last_used_at = ?,
        updated_at = ?
      WHERE id = ?
    `)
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
    const res = await pgPool.query('SELECT * FROM api_keys WHERE deleted_at IS NULL ORDER BY created_at')
    return (res?.rows || []).map(rowToRec)
  }

  /** Legacy plaintext keys only (avoids full-table scan on invalid hashed-key auth misses). */
  async listLegacyPlaintextAsync() {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.list().filter((r) => !String(r.key || '').startsWith('hmac:'))
    const res = await pgPool.query(
      "SELECT * FROM api_keys WHERE deleted_at IS NULL AND (key IS NULL OR key NOT LIKE 'hmac:%') ORDER BY created_at",
    )
    return (res?.rows || []).map(rowToRec)
  }

  getById(id) {
    return rowToRec(this._get.get(id))
  }

  async getByIdAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.getById(id)
    const res = await pgPool.query('SELECT * FROM api_keys WHERE id = $1 AND deleted_at IS NULL', [id])
    return rowToRec(res?.rows?.[0] || null)
  }

  getByKey(key) {
    return rowToRec(this._getByKey.get(key))
  }

  async getByKeyAsync(key) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.getByKey(key)
    const res = await pgPool.query('SELECT * FROM api_keys WHERE key = $1 AND deleted_at IS NULL', [key])
    return rowToRec(res?.rows?.[0] || null)
  }

  getByHash(hash) {
    return rowToRec(this._getByHash.get(hash))
  }

  async getByHashAsync(hash) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.getByHash(hash)
    const res = await pgPool.query('SELECT * FROM api_keys WHERE key_hash = $1 AND deleted_at IS NULL', [hash])
    return rowToRec(res?.rows?.[0] || null)
  }

  insert(rec) {
    this._insert.run(...COLUMNS.map((c) => toValue(rec, c)))
    return this.getById(rec.id)
  }

  async insertAsync(rec) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.insert(rec)
    const res = await pgPool.query(
      PG_INSERT_SQL,
      COLUMNS.map((c) => toValue(rec, c)),
    )
    notifyPrimaryTablesMutated(this.db, ['api_keys'])
    return rowToRec(res?.rows?.[0] || null)
  }

  /** Full-row update from a record object (id immutable). */
  update(rec) {
    const sql = `UPDATE api_keys SET ${UPDATE_COLUMNS.map((c) => `${c} = ?`).join(', ')} WHERE id = ?`
    this.db.prepare(sql).run(...UPDATE_COLUMNS.map((c) => toValue(rec, c)), rec.id)
    return this.getById(rec.id)
  }

  async updateAsync(rec) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.update(rec)
    const res = await pgPool.query(PG_UPDATE_SQL, [...UPDATE_COLUMNS.map((c) => toValue(rec, c)), rec.id])
    notifyPrimaryTablesMutated(this.db, ['api_keys'])
    return rowToRec(res?.rows?.[0] || null)
  }

  remove(id) {
    const info = this._delete.run(id)
    return info.changes > 0
  }

  async removeAsync(id) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.remove(id)
    const res = await pgPool.query('DELETE FROM api_keys WHERE id = $1', [id])
    const removed = (res?.rowCount || 0) > 0
    if (removed) notifyPrimaryTablesMutated(this.db, ['api_keys'])
    return removed
  }

  /**
   * An API key's spending window opens at first spend; once
   * now - start >= size the window resets (usage=cost, start=now).
   */
  _rollWindow(rec, key, cost, nowMs) {
    const start = rec[key.start] ? Date.parse(rec[key.start]) : NaN
    if (!Number.isFinite(start) || nowMs - start >= key.ms) {
      return { usage: cost, start: new Date(nowMs).toISOString() }
    }
    return { usage: (Number(rec[key.usage]) || 0) + cost, start: rec[key.start] }
  }

  recordUsage(id, { tokens_in = 0, tokens_out = 0, cache_read_tokens = 0, cache_creation_tokens = 0, cost = 0 } = {}) {
    const rec = this.getById(id)
    if (!rec) return null
    const nowMs = Date.now()
    const now = new Date(nowMs).toISOString()
    const usd = Number(cost) || 0
    const w = WINDOWS.map((win) => this._rollWindow(rec, win, usd, nowMs))
    this._recordUsage.run(
      Number(tokens_in) || 0,
      Number(tokens_out) || 0,
      Number(cache_read_tokens) || 0,
      Number(cache_creation_tokens) || 0,
      usd,
      w[0].usage,
      w[0].start,
      w[1].usage,
      w[1].start,
      w[2].usage,
      w[2].start,
      now,
      now,
      id,
    )
    return this.getById(id)
  }

  async recordUsageAsync(
    id,
    { tokens_in = 0, tokens_out = 0, cache_read_tokens = 0, cache_creation_tokens = 0, cost = 0 } = {},
  ) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) {
      return this.recordUsage(id, { tokens_in, tokens_out, cache_read_tokens, cache_creation_tokens, cost })
    }
    const rec = await this.getByIdAsync(id)
    if (!rec) return null
    const nowMs = Date.now()
    const now = new Date(nowMs).toISOString()
    const usd = Number(cost) || 0
    const w = WINDOWS.map((win) => this._rollWindow(rec, win, usd, nowMs))
    const res = await pgPool.query(PG_RECORD_USAGE_SQL, [
      Number(tokens_in) || 0,
      Number(tokens_out) || 0,
      Number(cache_read_tokens) || 0,
      Number(cache_creation_tokens) || 0,
      usd,
      w[0].usage,
      w[0].start,
      w[1].usage,
      w[1].start,
      w[2].usage,
      w[2].start,
      now,
      now,
      id,
    ])
    // Routine per-request usage emits `api_keys:usage` to avoid L1/L2 eviction storms.
    notifyPrimaryTablesMutated(this.db, ['api_keys:usage'])
    return rowToRec(res?.rows?.[0] || null)
  }

  count() {
    return this.db.prepare('SELECT COUNT(*) c FROM api_keys WHERE deleted_at IS NULL').get().c
  }

  async countAsync() {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.count()
    const res = await pgPool.query('SELECT COUNT(*)::int AS c FROM api_keys WHERE deleted_at IS NULL')
    return Number(res?.rows?.[0]?.c || 0)
  }
}
