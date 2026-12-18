/**
 * api_keys repository — persistence for managed client API keys.
 * Pure SQL layer; business rules stay in lib/api-keys.mjs (ApiKeyStore).
 *
 * Keys have user_id/group_id ownership and a USD quota (quota/quota_used)
 * plus 5h/1d/7d USD rate-limit windows. The legacy request-count quota pair
 * is quota_requests / quota_requests_used. Soft delete via deleted_at.
 */

import { getDb } from '../database.mjs'
import { notifyPrimaryTablesMutated, resolveRepoPgPool, withPgTransaction } from '../pg/repo-helper.mjs'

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
  'device_id_trust',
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
    if (c === 'device_id_trust') return 'trusted'
    if (JSON_ARRAY_COLUMNS.has(c)) return '[]'
    return NUMERIC_DEFAULT_0.has(c) ? 0 : null
  }
  if (JSON_ARRAY_COLUMNS.has(c) && Array.isArray(v)) {
    return JSON.stringify(v)
  }
  return v
}

function normalizeAdvisoryPoolRef(rec) {
  if (!rec || rec.deleted_at != null) return null
  const ref = String(rec.vm_pool_id || '').trim()
  if (!ref || ref.startsWith('__default_')) return null
  return ref
}

const UPDATE_COLUMNS = COLUMNS.filter((c) => c !== 'id')
// Billing accumulator columns are mutated exclusively by atomic usage increments
// (`recordUsage` / batch flush) or explicit `reset_quota` — never overwritten by
// metadata PATCH, status toggle, or key rotation.
const USAGE_COLUMNS = new Set([
  'quota_requests_used',
  'last_used_at',
  'requests',
  'tokens_in',
  'tokens_out',
  'cache_read_tokens',
  'cache_creation_tokens',
  'quota_used',
  'usage_5h',
  'usage_1d',
  'usage_7d',
  'window_5h_start',
  'window_1d_start',
  'window_7d_start',
])
const METADATA_UPDATE_COLUMNS = UPDATE_COLUMNS.filter((c) => !USAGE_COLUMNS.has(c))
const RESET_QUOTA_UPDATE_COLUMNS = [...METADATA_UPDATE_COLUMNS, 'quota_requests_used', 'quota_used']
const KEY_MATERIAL_COLUMNS = ['key', 'key_hash', 'key_prefix', 'key_suffix', 'key_secret', 'updated_at']
const PG_INSERT_SQL = `INSERT INTO api_keys (${COLUMNS.join(', ')}) VALUES (${COLUMNS.map((_, i) => `$${i + 1}`).join(', ')}) RETURNING *`
const PG_UPDATE_SQL = `UPDATE api_keys SET ${UPDATE_COLUMNS.map((c, i) => `${c} = $${i + 1}`).join(', ')} WHERE id = $${UPDATE_COLUMNS.length + 1} RETURNING *`
const PG_UPDATE_METADATA_SQL = `UPDATE api_keys SET ${METADATA_UPDATE_COLUMNS.map((c, i) => `${c} = $${i + 1}`).join(', ')} WHERE id = $${METADATA_UPDATE_COLUMNS.length + 1} RETURNING *`
const PG_UPDATE_METADATA_RESET_QUOTA_SQL = `UPDATE api_keys SET ${RESET_QUOTA_UPDATE_COLUMNS.map((c, i) => `${c} = $${i + 1}`).join(', ')} WHERE id = $${RESET_QUOTA_UPDATE_COLUMNS.length + 1} RETURNING *`
const PG_UPDATE_KEY_MATERIAL_SQL = `UPDATE api_keys SET ${KEY_MATERIAL_COLUMNS.map((c, i) => `${c} = $${i + 1}`).join(', ')} WHERE id = $${KEY_MATERIAL_COLUMNS.length + 1} AND deleted_at IS NULL RETURNING *`
const PG_RECORD_USAGE_SQL = `
  UPDATE api_keys SET
    requests = COALESCE(requests, 0) + $1,
    quota_requests_used = COALESCE(quota_requests_used, 0) + $2,
    tokens_in = COALESCE(tokens_in, 0) + $3,
    tokens_out = COALESCE(tokens_out, 0) + $4,
    cache_read_tokens = COALESCE(cache_read_tokens, 0) + $5,
    cache_creation_tokens = COALESCE(cache_creation_tokens, 0) + $6,
    quota_used = COALESCE(quota_used, 0) + $7,
    usage_5h = CASE
      WHEN window_5h_start IS NULL OR window_5h_start = ''
        OR (EXTRACT(EPOCH FROM (($8::text)::timestamptz - NULLIF(window_5h_start, '')::timestamptz)) * 1000) >= 18000000
      THEN $7
      ELSE COALESCE(usage_5h, 0) + $7
    END,
    window_5h_start = CASE
      WHEN window_5h_start IS NULL OR window_5h_start = ''
        OR (EXTRACT(EPOCH FROM (($8::text)::timestamptz - NULLIF(window_5h_start, '')::timestamptz)) * 1000) >= 18000000
      THEN $8::text
      ELSE window_5h_start
    END,
    usage_1d = CASE
      WHEN window_1d_start IS NULL OR window_1d_start = ''
        OR (EXTRACT(EPOCH FROM (($8::text)::timestamptz - NULLIF(window_1d_start, '')::timestamptz)) * 1000) >= 86400000
      THEN $7
      ELSE COALESCE(usage_1d, 0) + $7
    END,
    window_1d_start = CASE
      WHEN window_1d_start IS NULL OR window_1d_start = ''
        OR (EXTRACT(EPOCH FROM (($8::text)::timestamptz - NULLIF(window_1d_start, '')::timestamptz)) * 1000) >= 86400000
      THEN $8::text
      ELSE window_1d_start
    END,
    usage_7d = CASE
      WHEN window_7d_start IS NULL OR window_7d_start = ''
        OR (EXTRACT(EPOCH FROM (($8::text)::timestamptz - NULLIF(window_7d_start, '')::timestamptz)) * 1000) >= 604800000
      THEN $7
      ELSE COALESCE(usage_7d, 0) + $7
    END,
    window_7d_start = CASE
      WHEN window_7d_start IS NULL OR window_7d_start = ''
        OR (EXTRACT(EPOCH FROM (($8::text)::timestamptz - NULLIF(window_7d_start, '')::timestamptz)) * 1000) >= 604800000
      THEN $8::text
      ELSE window_7d_start
    END,
    last_used_at = CASE
      WHEN last_used_at IS NULL OR $8::text > last_used_at THEN $8::text
      ELSE last_used_at
    END,
    updated_at = $8::text
  WHERE id = $9 AND deleted_at IS NULL
  RETURNING *
`

const SQLITE_RECORD_USAGE_SQL = `
  UPDATE api_keys SET
    requests = COALESCE(requests, 0) + ?1,
    quota_requests_used = COALESCE(quota_requests_used, 0) + ?2,
    tokens_in = COALESCE(tokens_in, 0) + ?3,
    tokens_out = COALESCE(tokens_out, 0) + ?4,
    cache_read_tokens = COALESCE(cache_read_tokens, 0) + ?5,
    cache_creation_tokens = COALESCE(cache_creation_tokens, 0) + ?6,
    quota_used = COALESCE(quota_used, 0) + ?7,
    usage_5h = CASE
      WHEN window_5h_start IS NULL OR window_5h_start = '' OR julianday(window_5h_start) IS NULL
        OR ROUND((julianday(?8) - julianday(window_5h_start)) * 86400000.0) >= 18000000
      THEN ?7
      ELSE COALESCE(usage_5h, 0) + ?7
    END,
    window_5h_start = CASE
      WHEN window_5h_start IS NULL OR window_5h_start = '' OR julianday(window_5h_start) IS NULL
        OR ROUND((julianday(?8) - julianday(window_5h_start)) * 86400000.0) >= 18000000
      THEN ?8
      ELSE window_5h_start
    END,
    usage_1d = CASE
      WHEN window_1d_start IS NULL OR window_1d_start = '' OR julianday(window_1d_start) IS NULL
        OR ROUND((julianday(?8) - julianday(window_1d_start)) * 86400000.0) >= 86400000
      THEN ?7
      ELSE COALESCE(usage_1d, 0) + ?7
    END,
    window_1d_start = CASE
      WHEN window_1d_start IS NULL OR window_1d_start = '' OR julianday(window_1d_start) IS NULL
        OR ROUND((julianday(?8) - julianday(window_1d_start)) * 86400000.0) >= 86400000
      THEN ?8
      ELSE window_1d_start
    END,
    usage_7d = CASE
      WHEN window_7d_start IS NULL OR window_7d_start = '' OR julianday(window_7d_start) IS NULL
        OR ROUND((julianday(?8) - julianday(window_7d_start)) * 86400000.0) >= 604800000
      THEN ?7
      ELSE COALESCE(usage_7d, 0) + ?7
    END,
    window_7d_start = CASE
      WHEN window_7d_start IS NULL OR window_7d_start = '' OR julianday(window_7d_start) IS NULL
        OR ROUND((julianday(?8) - julianday(window_7d_start)) * 86400000.0) >= 604800000
      THEN ?8
      ELSE window_7d_start
    END,
    last_used_at = CASE
      WHEN last_used_at IS NULL OR ?8 > last_used_at THEN ?8
      ELSE last_used_at
    END,
    updated_at = ?8
  WHERE id = ?9 AND deleted_at IS NULL
`

const PG_MARK_QUOTA_EXHAUSTED_SQL = `
  UPDATE api_keys
  SET status = 'quota_exhausted', updated_at = $1::text
  WHERE id = $2 AND status = 'active' AND deleted_at IS NULL
  RETURNING *
`

const SQLITE_MARK_QUOTA_EXHAUSTED_SQL = `
  UPDATE api_keys
  SET status = 'quota_exhausted', updated_at = ?1
  WHERE id = ?2 AND status = 'active' AND deleted_at IS NULL
`

export class ApiKeysRepo {
  constructor(db = getDb(), { pgPool = null } = {}) {
    this.db = db
    this._pgPool = pgPool || null
    this._isPostgresDb = db?.engine === 'postgres'
    this._list = db.prepare('SELECT * FROM api_keys WHERE deleted_at IS NULL ORDER BY created_at')
    this._get = db.prepare('SELECT * FROM api_keys WHERE id = ? AND deleted_at IS NULL')
    this._getByKey = db.prepare('SELECT * FROM api_keys WHERE key = ? AND deleted_at IS NULL')
    this._getByHash = db.prepare('SELECT * FROM api_keys WHERE key_hash = ? AND deleted_at IS NULL')
    this._insert = db.prepare(`
      INSERT INTO api_keys (${COLUMNS.join(', ')})
      VALUES (${COLUMNS.map(() => '?').join(', ')})
    `)
    this._delete = db.prepare('DELETE FROM api_keys WHERE id = ?')
    this._recordUsage = db.prepare(this._isPostgresDb ? PG_RECORD_USAGE_SQL : SQLITE_RECORD_USAGE_SQL)
    this._markQuotaExhausted = db.prepare(
      this._isPostgresDb ? PG_MARK_QUOTA_EXHAUSTED_SQL : SQLITE_MARK_QUOTA_EXHAUSTED_SQL,
    )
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
    const params = COLUMNS.map((c) => toValue(rec, c))
    const poolRef = normalizeAdvisoryPoolRef(rec)
    const res = poolRef
      ? await withPgTransaction(pgPool, async (client) => {
          await client.query("SELECT pg_advisory_xact_lock(hashtext('vm2api:vm_pool_ref'), hashtext($1))", [poolRef])
          const existsRes = await client.query(
            'SELECT (EXISTS (SELECT 1 FROM vm_pools WHERE id = $1) OR EXISTS (SELECT 1 FROM scheduler_pools WHERE id = $1)) AS ok',
            [poolRef],
          )
          if (!existsRes?.rows?.[0]?.ok) {
            throw Object.assign(new Error('账号池不存在'), { code: 'vm_pool_unknown' })
          }
          return client.query(PG_INSERT_SQL, params)
        })
      : await pgPool.query(PG_INSERT_SQL, params)
    notifyPrimaryTablesMutated(this.db, ['api_keys'])
    return rowToRec(res?.rows?.[0] || null)
  }

  /** Full-row update from a record object (id immutable). */
  update(rec) {
    const sql = `UPDATE api_keys SET ${UPDATE_COLUMNS.map((c) => `${c} = ?`).join(', ')} WHERE id = ?`
    this.db.prepare(sql).run(...UPDATE_COLUMNS.map((c) => toValue(rec, c)), rec.id)
    return this.getById(rec.id)
  }

  async _updateColumnsAsync(rec, cols, pgSql, { resetQuota = false } = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this._updateColumnsSync(rec, cols, { resetQuota })
    const params = [
      ...cols.map((c) => (resetQuota && (c === 'quota_used' || c === 'quota_requests_used') ? 0 : toValue(rec, c))),
      rec.id,
    ]
    const poolRef = normalizeAdvisoryPoolRef(rec)
    const res = poolRef
      ? await withPgTransaction(pgPool, async (client) => {
          await client.query("SELECT pg_advisory_xact_lock(hashtext('vm2api:vm_pool_ref'), hashtext($1))", [poolRef])
          const existsRes = await client.query(
            `SELECT (
              EXISTS (SELECT 1 FROM vm_pools WHERE id = $1)
              OR EXISTS (SELECT 1 FROM scheduler_pools WHERE id = $1)
              OR EXISTS (SELECT 1 FROM api_keys WHERE id = $2 AND vm_pool_id = $1 AND deleted_at IS NULL)
            ) AS ok`,
            [poolRef, rec.id],
          )
          if (!existsRes?.rows?.[0]?.ok) {
            throw Object.assign(new Error('账号池不存在'), { code: 'vm_pool_unknown' })
          }
          return client.query(pgSql, params)
        })
      : await pgPool.query(pgSql, params)
    notifyPrimaryTablesMutated(this.db, ['api_keys'])
    return rowToRec(res?.rows?.[0] || null)
  }

  _updateColumnsSync(rec, cols, { resetQuota = false } = {}) {
    const sql = `UPDATE api_keys SET ${cols.map((c) => `${c} = ?`).join(', ')} WHERE id = ?`
    this.db
      .prepare(sql)
      .run(
        ...cols.map((c) => (resetQuota && (c === 'quota_used' || c === 'quota_requests_used') ? 0 : toValue(rec, c))),
        rec.id,
      )
    return this.getById(rec.id)
  }

  async updateAsync(rec) {
    return this._updateColumnsAsync(rec, UPDATE_COLUMNS, PG_UPDATE_SQL)
  }

  /**
   * Update non-usage metadata/config columns without clobbering concurrent billing increments.
   * Only zeroes `quota_used` and `quota_requests_used` when `resetQuota === true`.
   */
  updateMetadata(rec, { resetQuota = false } = {}) {
    const cols = resetQuota ? RESET_QUOTA_UPDATE_COLUMNS : METADATA_UPDATE_COLUMNS
    return this._updateColumnsSync(rec, cols, { resetQuota })
  }

  async updateMetadataAsync(rec, { resetQuota = false } = {}) {
    const cols = resetQuota ? RESET_QUOTA_UPDATE_COLUMNS : METADATA_UPDATE_COLUMNS
    const sql = resetQuota ? PG_UPDATE_METADATA_RESET_QUOTA_SQL : PG_UPDATE_METADATA_SQL
    return this._updateColumnsAsync(rec, cols, sql, { resetQuota })
  }

  /** Update only key secret/hash material (rotate or legacy plaintext migration). */
  updateKeyMaterial(rec) {
    const sql = `UPDATE api_keys SET ${KEY_MATERIAL_COLUMNS.map((c) => `${c} = ?`).join(', ')} WHERE id = ? AND deleted_at IS NULL`
    this.db.prepare(sql).run(...KEY_MATERIAL_COLUMNS.map((c) => toValue(rec, c)), rec.id)
    return this.getById(rec.id)
  }

  async updateKeyMaterialAsync(rec) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.updateKeyMaterial(rec)
    const params = [...KEY_MATERIAL_COLUMNS.map((c) => toValue(rec, c)), rec.id]
    const res = await pgPool.query(PG_UPDATE_KEY_MATERIAL_SQL, params)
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
    return {
      usage: (Number(rec[key.usage]) || 0) + cost,
      start: rec[key.start],
    }
  }

  recordUsage(
    id,
    {
      requests = 1,
      quota_requests_used = 1,
      tokens_in = 0,
      tokens_out = 0,
      cache_read_tokens = 0,
      cache_creation_tokens = 0,
      cost = 0,
      nowMs = Date.now(),
    } = {},
  ) {
    const now = new Date(Number.isFinite(Number(nowMs)) ? Number(nowMs) : Date.now()).toISOString()
    const usd = Number(cost) || 0
    const params = [
      Math.round(Number(requests) || 0),
      Math.round(Number(quota_requests_used) || 0),
      Math.round(Number(tokens_in) || 0),
      Math.round(Number(tokens_out) || 0),
      Math.round(Number(cache_read_tokens) || 0),
      Math.round(Number(cache_creation_tokens) || 0),
      usd,
      now,
      id,
    ]
    if (this._isPostgresDb) {
      const row = this._recordUsage.get(...params)
      if (!row) return null
      this.db._recordMutation?.(PG_RECORD_USAGE_SQL)
      return rowToRec(row)
    }
    const info = this._recordUsage.run(...params)
    if (!info?.changes) return null
    return this.getById(id)
  }

  /**
   * Atomically transition `status` from `'active'` to `'quota_exhausted'` without
   * a full-row `UPDATE` that could clobber concurrent async usage flushes or admin edits.
   */
  markQuotaExhausted(id, { nowMs = Date.now() } = {}) {
    const now = new Date(Number.isFinite(Number(nowMs)) ? Number(nowMs) : Date.now()).toISOString()
    if (this._isPostgresDb) {
      const row = this._markQuotaExhausted.get(now, id)
      if (row) {
        this.db._recordMutation?.(PG_MARK_QUOTA_EXHAUSTED_SQL)
        return rowToRec(row)
      }
      return this.getById(id)
    }
    this._markQuotaExhausted.run(now, id)
    return this.getById(id)
  }

  async recordUsageAsync(
    id,
    {
      requests = 1,
      quota_requests_used = 1,
      tokens_in = 0,
      tokens_out = 0,
      cache_read_tokens = 0,
      cache_creation_tokens = 0,
      cost = 0,
      nowMs = Date.now(),
    } = {},
  ) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) {
      return this.recordUsage(id, {
        requests,
        quota_requests_used,
        tokens_in,
        tokens_out,
        cache_read_tokens,
        cache_creation_tokens,
        cost,
        nowMs,
      })
    }
    const now = new Date(Number.isFinite(Number(nowMs)) ? Number(nowMs) : Date.now()).toISOString()
    const usd = Number(cost) || 0
    const res = await pgPool.query(PG_RECORD_USAGE_SQL, [
      Math.round(Number(requests) || 0),
      Math.round(Number(quota_requests_used) || 0),
      Math.round(Number(tokens_in) || 0),
      Math.round(Number(tokens_out) || 0),
      Math.round(Number(cache_read_tokens) || 0),
      Math.round(Number(cache_creation_tokens) || 0),
      usd,
      now,
      id,
    ])
    const updated = rowToRec(res?.rows?.[0] || null)
    if (!updated) return null
    // Routine per-request usage emits `api_keys:usage` to avoid L1/L2 eviction storms.
    notifyPrimaryTablesMutated(this.db, ['api_keys:usage'])
    return updated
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
