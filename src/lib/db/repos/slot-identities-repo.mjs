/**
 * Dual-DB repository for persistent slot code identities (`slot_identities`).
 *
 * Maps physical slot IDs (`vm-01`, `gemini:gemini-<24hex>`) to stable,
 * human-readable provider-scoped slot codes (`vm-a-01`, `vm-c-01`, `g-01`)
 * and cached email/display metadata so logs, panel lists, and background read
 * workers resolve slot identities without IPC to host daemons.
 *
 * Historical / replaced / deleted rows stay persisted with `active = 0` so
 * historical usage logs keep resolving to their original slot code forever.
 */
import { notifyDbTablesMutated } from '../../cache/index.mjs'
import { getDb, getPgPool, withTransaction } from '../database.mjs'
import { notifyPrimaryTablesMutated, resolveRepoPgPool, withPgTransaction } from '../pg/repo-helper.mjs'

const SELECT_COLS = `slot_id, raw_id, provider, slot_seq, slot_code, email, display_name, active, created_at, updated_at`

const SELECT_BY_SLOT_ID_SQL = `SELECT ${SELECT_COLS} FROM slot_identities WHERE slot_id = ?`
const SELECT_BY_RAW_ID_SQL = `SELECT ${SELECT_COLS} FROM slot_identities WHERE raw_id = ? ORDER BY active DESC, updated_at DESC LIMIT 1`
const SELECT_BY_CODE_ALL_SQL = `SELECT ${SELECT_COLS} FROM slot_identities WHERE slot_code = ? ORDER BY active DESC, updated_at DESC LIMIT 1`
const SELECT_BY_CODE_ACTIVE_SQL = `SELECT ${SELECT_COLS} FROM slot_identities WHERE slot_code = ? AND active = 1 ORDER BY updated_at DESC LIMIT 1`
const SELECT_MAX_SEQ_SQL = `SELECT provider, MAX(slot_seq) AS max_seq FROM slot_identities GROUP BY provider`

const SQLITE_UPSERT_SQL = `INSERT INTO slot_identities (
  slot_id, raw_id, provider, slot_seq, slot_code, email, display_name, active, created_at, updated_at
) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
ON CONFLICT (slot_id) DO UPDATE SET
  raw_id = excluded.raw_id,
  provider = excluded.provider,
  slot_seq = excluded.slot_seq,
  slot_code = excluded.slot_code,
  email = COALESCE(excluded.email, slot_identities.email),
  display_name = COALESCE(excluded.display_name, slot_identities.display_name),
  active = excluded.active,
  updated_at = excluded.updated_at`

const SQLITE_UPSERT_REPLACE_META_SQL = `INSERT INTO slot_identities (
  slot_id, raw_id, provider, slot_seq, slot_code, email, display_name, active, created_at, updated_at
) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
ON CONFLICT (slot_id) DO UPDATE SET
  raw_id = excluded.raw_id,
  provider = excluded.provider,
  slot_seq = excluded.slot_seq,
  slot_code = excluded.slot_code,
  email = excluded.email,
  display_name = excluded.display_name,
  active = excluded.active,
  updated_at = excluded.updated_at`

const PG_UNNEST_UPSERT_SQL = `INSERT INTO slot_identities (
  slot_id, raw_id, provider, slot_seq, slot_code, email, display_name, active, created_at, updated_at
)
SELECT * FROM UNNEST(
  $1::text[],
  $2::text[],
  $3::text[],
  $4::integer[],
  $5::text[],
  $6::text[],
  $7::text[],
  $8::integer[],
  $9::text[],
  $10::text[]
)
ON CONFLICT (slot_id) DO UPDATE SET
  raw_id = EXCLUDED.raw_id,
  provider = EXCLUDED.provider,
  slot_seq = EXCLUDED.slot_seq,
  slot_code = EXCLUDED.slot_code,
  email = COALESCE(EXCLUDED.email, slot_identities.email),
  display_name = COALESCE(EXCLUDED.display_name, slot_identities.display_name),
  active = EXCLUDED.active,
  updated_at = EXCLUDED.updated_at`

const PG_UNNEST_UPSERT_REPLACE_META_SQL = `INSERT INTO slot_identities (
  slot_id, raw_id, provider, slot_seq, slot_code, email, display_name, active, created_at, updated_at
)
SELECT * FROM UNNEST(
  $1::text[],
  $2::text[],
  $3::text[],
  $4::integer[],
  $5::text[],
  $6::text[],
  $7::text[],
  $8::integer[],
  $9::text[],
  $10::text[]
)
ON CONFLICT (slot_id) DO UPDATE SET
  raw_id = EXCLUDED.raw_id,
  provider = EXCLUDED.provider,
  slot_seq = EXCLUDED.slot_seq,
  slot_code = EXCLUDED.slot_code,
  email = EXCLUDED.email,
  display_name = EXCLUDED.display_name,
  active = EXCLUDED.active,
  updated_at = EXCLUDED.updated_at`

const PG_SINGLE_UPSERT_SQL = `INSERT INTO slot_identities (
  slot_id, raw_id, provider, slot_seq, slot_code, email, display_name, active, created_at, updated_at
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
ON CONFLICT (slot_id) DO UPDATE SET
  raw_id = EXCLUDED.raw_id,
  provider = EXCLUDED.provider,
  slot_seq = EXCLUDED.slot_seq,
  slot_code = EXCLUDED.slot_code,
  email = COALESCE(EXCLUDED.email, slot_identities.email),
  display_name = COALESCE(EXCLUDED.display_name, slot_identities.display_name),
  active = EXCLUDED.active,
  updated_at = EXCLUDED.updated_at
RETURNING ${SELECT_COLS}`

const PG_SINGLE_UPSERT_REPLACE_META_SQL = `INSERT INTO slot_identities (
  slot_id, raw_id, provider, slot_seq, slot_code, email, display_name, active, created_at, updated_at
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
ON CONFLICT (slot_id) DO UPDATE SET
  raw_id = EXCLUDED.raw_id,
  provider = EXCLUDED.provider,
  slot_seq = EXCLUDED.slot_seq,
  slot_code = EXCLUDED.slot_code,
  email = EXCLUDED.email,
  display_name = EXCLUDED.display_name,
  active = EXCLUDED.active,
  updated_at = EXCLUDED.updated_at
RETURNING ${SELECT_COLS}`

const PG_INT32_MAX = 2_147_483_647
const VALID_PROVIDERS = new Set(['anthropic', 'openai', 'gemini'])

function cleanStr(val) {
  if (val == null) return null
  const s = String(val).trim()
  return s || null
}

function cleanProvider(val) {
  const s = String(val || '')
    .trim()
    .toLowerCase()
  if (VALID_PROVIDERS.has(s)) return s
  if (s === 'claude') return 'anthropic'
  if (s === 'codex' || s === 'chatgpt' || s === 'gpt') return 'openai'
  if (s === 'google' || s === 'antigravity') return 'gemini'
  return ''
}

function cleanPositiveInt(val) {
  if (val == null || typeof val === 'boolean') return null
  if (typeof val === 'string' && val.trim() === '') return null
  const n = Number(val)
  if (!Number.isFinite(n) || n < 1) return null
  const seq = Math.floor(n)
  return seq <= PG_INT32_MAX ? seq : null
}

function toActiveBit(val, fallback = 1) {
  if (val === undefined) return fallback
  if (typeof val === 'boolean') return val ? 1 : 0
  if (typeof val === 'number') return val === 1 ? 1 : 0
  if (typeof val === 'string') {
    const s = val.trim().toLowerCase()
    if (s === '1' || s === 'true') return 1
    if (!s || s === '0' || s === 'false') return 0
  }
  return 0
}

function notifyPoolMutated(pgPool) {
  if (pgPool && pgPool === getPgPool()) {
    notifyDbTablesMutated(['slot_identities'])
  }
}

export function decodeSlotIdentityRow(row) {
  const slotId = cleanStr(row?.slot_id)
  if (!slotId) return null
  const provider = cleanProvider(row.provider)
  const slotSeq = cleanPositiveInt(row.slot_seq)
  const slotCode = cleanStr(row.slot_code)
  if (!provider || !slotSeq || !slotCode) return null
  return {
    slot_id: slotId,
    raw_id: cleanStr(row.raw_id) || slotId,
    provider,
    slot_seq: slotSeq,
    slot_code: slotCode,
    email: cleanStr(row.email),
    display_name: cleanStr(row.display_name),
    active: toActiveBit(row.active, 0) === 1,
    created_at: cleanStr(row.created_at) || new Date().toISOString(),
    updated_at: cleanStr(row.updated_at) || new Date().toISOString(),
  }
}

export function normalizeSlotIdentityRecord(record, nowIso = new Date().toISOString()) {
  if (!record || typeof record !== 'object') return null
  const slotId = cleanStr(record.slot_id ?? record.slotId)
  const rawId = cleanStr(record.raw_id ?? record.rawId) || slotId
  const provider = cleanProvider(record.provider)
  const slotSeq = cleanPositiveInt(record.slot_seq ?? record.slotSeq)
  const slotCode = cleanStr(record.slot_code ?? record.slotCode)
  if (!slotId || !rawId || !provider || !slotSeq || !slotCode) return null
  const activeFlag = toActiveBit(record.active, 1)
  return {
    slot_id: slotId,
    raw_id: rawId,
    provider,
    slot_seq: slotSeq,
    slot_code: slotCode,
    email: cleanStr(record.email),
    display_name: cleanStr(record.display_name ?? record.displayName),
    active: activeFlag,
    created_at: cleanStr(record.created_at ?? record.createdAt) || nowIso,
    updated_at: cleanStr(record.updated_at ?? record.updatedAt) || nowIso,
  }
}

function toOrderedParams(norm) {
  return [
    norm.slot_id,
    norm.raw_id,
    norm.provider,
    norm.slot_seq,
    norm.slot_code,
    norm.email,
    norm.display_name,
    norm.active,
    norm.created_at,
    norm.updated_at,
  ]
}

/**
 * Async PostgreSQL loader (`0 Atomics.wait`) for slot identities.
 * @param {import('pg').Pool|null} pgPool
 * @param {{ provider?: string|null, activeOnly?: boolean }} [opts]
 * @returns {Promise<object[]>}
 */
export async function listAllSlotIdentitiesPgAsync(pgPool, { provider = null, activeOnly = false } = {}) {
  if (!pgPool || typeof pgPool.query !== 'function') return []
  const where = []
  const params = []
  const p = cleanProvider(provider)
  if (p) {
    params.push(p)
    where.push(`provider = $${params.length}`)
  }
  if (activeOnly) {
    where.push('active = 1')
  }
  const sql = `SELECT ${SELECT_COLS} FROM slot_identities${where.length ? ` WHERE ${where.join(' AND ')}` : ''} ORDER BY provider ASC, active DESC, slot_seq ASC, created_at ASC`
  const res = await pgPool.query(sql, params)
  return (res?.rows || []).map(decodeSlotIdentityRow).filter(Boolean)
}

/**
 * Async PostgreSQL lookup by a list of `slot_id` or `raw_id` values (`0 Atomics.wait`).
 * Useful for read workers hydrating `usage_logs` pages in a single round-trip.
 * @param {import('pg').Pool|null} pgPool
 * @param {string[]} ids
 * @returns {Promise<Map<string, object>>}
 */
export async function listSlotIdentitiesByIdsPgAsync(pgPool, ids = []) {
  const map = new Map()
  if (!pgPool || typeof pgPool.query !== 'function') return map
  const cleaned = [...new Set((ids || []).map((v) => cleanStr(v)).filter(Boolean))]
  if (!cleaned.length) return map
  const res = await pgPool.query(
    `SELECT ${SELECT_COLS} FROM slot_identities WHERE slot_id = ANY($1::text[]) OR raw_id = ANY($1::text[]) ORDER BY active DESC, updated_at DESC`,
    [cleaned],
  )
  const decodedRows = (res?.rows || []).map(decodeSlotIdentityRow).filter(Boolean)
  // Exact `slot_id` matches take precedence over `raw_id` fallback matches
  // (mirrors `resolveSlotIdentity`: `getBySlotId(key) || getByRawId(key)`).
  for (const decoded of decodedRows) {
    if (!map.has(decoded.slot_id)) map.set(decoded.slot_id, decoded)
  }
  for (const decoded of decodedRows) {
    if (!map.has(decoded.raw_id)) map.set(decoded.raw_id, decoded)
  }
  return map
}

export async function getSlotIdentityPgAsync(pgPool, slotId) {
  const id = cleanStr(slotId)
  if (!pgPool || typeof pgPool.query !== 'function' || !id) return null
  const res = await pgPool.query(`SELECT ${SELECT_COLS} FROM slot_identities WHERE slot_id = $1`, [id])
  return decodeSlotIdentityRow(res?.rows?.[0] || null)
}

/**
 * Fixed-parameter PostgreSQL `UNNEST` batch upsert for `slot_identities`.
 * @param {import('pg').Pool|null} pgPool
 * @param {object[]} records
 * @param {{ replaceMetadata?: boolean }} [opts]
 * @returns {Promise<number>}
 */
export async function upsertSlotIdentitiesBatchPgAsync(pgPool, records = [], { replaceMetadata = false } = {}) {
  if (!pgPool || typeof pgPool.query !== 'function') return 0
  const byId = new Map()
  const nowIso = new Date().toISOString()
  for (const rec of records || []) {
    const norm = normalizeSlotIdentityRecord(rec, nowIso)
    if (norm) byId.set(norm.slot_id, norm)
  }
  if (!byId.size) return 0
  const cols = Array.from({ length: 10 }, () => [])
  for (const norm of byId.values()) {
    const ordered = toOrderedParams(norm)
    for (let i = 0; i < 10; i += 1) cols[i].push(ordered[i])
  }
  const sql = replaceMetadata ? PG_UNNEST_UPSERT_REPLACE_META_SQL : PG_UNNEST_UPSERT_SQL
  await pgPool.query(sql, cols)
  notifyPoolMutated(pgPool)
  return byId.size
}

export async function markSlotIdentityInactivePgAsync(pgPool, slotId, nowIso = new Date().toISOString()) {
  const id = cleanStr(slotId)
  if (!pgPool || typeof pgPool.query !== 'function' || !id) return false
  const effectiveNow = cleanStr(nowIso) || new Date().toISOString()
  const res = await pgPool.query('UPDATE slot_identities SET active = 0, updated_at = $1 WHERE slot_id = $2', [
    effectiveNow,
    id,
  ])
  const changed = Number(res?.rowCount || 0) > 0
  if (changed) notifyPoolMutated(pgPool)
  return changed
}

export class SlotIdentitiesRepo {
  constructor(db = getDb(), { pgPool = null } = {}) {
    this.db = db
    this._pgPool = pgPool || null
    this._bySlotId = db.prepare(SELECT_BY_SLOT_ID_SQL)
    this._byRawId = db.prepare(SELECT_BY_RAW_ID_SQL)
    this._byCodeAll = db.prepare(SELECT_BY_CODE_ALL_SQL)
    this._byCodeActive = db.prepare(SELECT_BY_CODE_ACTIVE_SQL)
    this._maxSeq = db.prepare(SELECT_MAX_SEQ_SQL)
    this._upsert = db.prepare(SQLITE_UPSERT_SQL)
    this._upsertReplaceMeta = db.prepare(SQLITE_UPSERT_REPLACE_META_SQL)
    this._markInactive = db.prepare('UPDATE slot_identities SET active = 0, updated_at = ? WHERE slot_id = ?')
    this._deleteInactiveBySlotId = db.prepare('DELETE FROM slot_identities WHERE slot_id = ? AND active = 0')
    this._retarget = db.prepare('UPDATE slot_identities SET slot_id = ?, raw_id = ?, updated_at = ? WHERE slot_id = ?')
  }

  _resolvePgPool() {
    return resolveRepoPgPool(this.db, this._pgPool)
  }

  _notifyMutated() {
    notifyPrimaryTablesMutated(this.db, ['slot_identities'])
  }

  get(slotId) {
    const id = cleanStr(slotId)
    if (!id) return null
    return decodeSlotIdentityRow(this._bySlotId.get(id))
  }

  async getAsync(slotId) {
    const id = cleanStr(slotId)
    if (!id) return null
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.get(id)
    return getSlotIdentityPgAsync(pgPool, id)
  }

  getByRawId(rawId) {
    const id = cleanStr(rawId)
    if (!id) return null
    return decodeSlotIdentityRow(this._byRawId.get(id))
  }

  async getByRawIdAsync(rawId) {
    const id = cleanStr(rawId)
    if (!id) return null
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.getByRawId(id)
    const res = await pgPool.query(
      `SELECT ${SELECT_COLS} FROM slot_identities WHERE raw_id = $1 ORDER BY active DESC, updated_at DESC LIMIT 1`,
      [id],
    )
    return decodeSlotIdentityRow(res?.rows?.[0] || null)
  }

  getByCode(slotCode, { activeOnly = false } = {}) {
    const code = cleanStr(slotCode)
    if (!code) return null
    const stmt = activeOnly ? this._byCodeActive : this._byCodeAll
    return decodeSlotIdentityRow(stmt.get(code))
  }

  async getByCodeAsync(slotCode, { activeOnly = false } = {}) {
    const code = cleanStr(slotCode)
    if (!code) return null
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.getByCode(code, { activeOnly })
    const sql = activeOnly
      ? `SELECT ${SELECT_COLS} FROM slot_identities WHERE slot_code = $1 AND active = 1 ORDER BY updated_at DESC LIMIT 1`
      : `SELECT ${SELECT_COLS} FROM slot_identities WHERE slot_code = $1 ORDER BY active DESC, updated_at DESC LIMIT 1`
    const res = await pgPool.query(sql, [code])
    return decodeSlotIdentityRow(res?.rows?.[0] || null)
  }

  list({ provider = null, activeOnly = false } = {}) {
    const where = []
    const params = []
    const p = cleanProvider(provider)
    if (p) {
      where.push('provider = ?')
      params.push(p)
    }
    if (activeOnly) {
      where.push('active = 1')
    }
    const sql = `SELECT ${SELECT_COLS} FROM slot_identities${where.length ? ` WHERE ${where.join(' AND ')}` : ''} ORDER BY provider ASC, active DESC, slot_seq ASC, created_at ASC`
    return this.db
      .prepare(sql)
      .all(...params)
      .map(decodeSlotIdentityRow)
      .filter(Boolean)
  }

  async listAsync({ provider = null, activeOnly = false } = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.list({ provider, activeOnly })
    return listAllSlotIdentitiesPgAsync(pgPool, { provider, activeOnly })
  }

  listMap(opts = {}) {
    const map = new Map()
    for (const row of this.list(opts)) {
      map.set(row.slot_id, row)
    }
    return map
  }

  async listMapAsync(opts = {}) {
    const map = new Map()
    for (const row of await this.listAsync(opts)) {
      map.set(row.slot_id, row)
    }
    return map
  }

  maxSeqByProvider() {
    const out = { anthropic: 0, openai: 0, gemini: 0 }
    for (const row of this._maxSeq.all()) {
      const p = cleanProvider(row?.provider)
      const seq = cleanPositiveInt(row?.max_seq) || 0
      if (p && seq > (out[p] || 0)) out[p] = seq
    }
    return out
  }

  async maxSeqByProviderAsync() {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.maxSeqByProvider()
    const out = { anthropic: 0, openai: 0, gemini: 0 }
    const res = await pgPool.query(SELECT_MAX_SEQ_SQL)
    for (const row of res?.rows || []) {
      const p = cleanProvider(row?.provider)
      const seq = cleanPositiveInt(row?.max_seq) || 0
      if (p && seq > (out[p] || 0)) out[p] = seq
    }
    return out
  }

  upsert(record, { replaceMetadata = false } = {}) {
    const norm = normalizeSlotIdentityRecord(record)
    if (!norm) return null
    const stmt = replaceMetadata ? this._upsertReplaceMeta : this._upsert
    const res = stmt.run(...toOrderedParams(norm))
    if (Number(res?.changes || 0) > 0) this._notifyMutated()
    return this.get(norm.slot_id)
  }

  async upsertAsync(record, { replaceMetadata = false } = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.upsert(record, { replaceMetadata })
    const norm = normalizeSlotIdentityRecord(record)
    if (!norm) return null
    const sql = replaceMetadata ? PG_SINGLE_UPSERT_REPLACE_META_SQL : PG_SINGLE_UPSERT_SQL
    const res = await pgPool.query(sql, toOrderedParams(norm))
    if (Number(res?.rowCount || 0) > 0) this._notifyMutated()
    return decodeSlotIdentityRow(res?.rows?.[0] || null)
  }

  upsertMany(records = [], opts = {}) {
    const list = []
    const nowIso = new Date().toISOString()
    for (const rec of records || []) {
      const norm = normalizeSlotIdentityRecord(rec, nowIso)
      if (norm) list.push(norm)
    }
    if (!list.length) return 0
    const stmt = opts.replaceMetadata ? this._upsertReplaceMeta : this._upsert
    withTransaction(this.db, () => {
      for (const norm of list) {
        stmt.run(...toOrderedParams(norm))
      }
    })
    this._notifyMutated()
    return list.length
  }

  async upsertManyAsync(records = [], opts = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.upsertMany(records, opts)
    const count = await upsertSlotIdentitiesBatchPgAsync(pgPool, records, opts)
    if (count > 0 && pgPool !== getPgPool()) {
      this._notifyMutated()
    }
    return count
  }

  updateMetadata(slotId, { email, display_name, displayName, updated_at } = {}) {
    const id = cleanStr(slotId)
    if (!id) return null
    const sets = []
    const params = []
    if (email !== undefined) {
      sets.push('email = ?')
      params.push(cleanStr(email))
    }
    const nextDisplay = display_name !== undefined ? display_name : displayName
    if (nextDisplay !== undefined) {
      sets.push('display_name = ?')
      params.push(cleanStr(nextDisplay))
    }
    if (!sets.length) return this.get(id)
    sets.push('updated_at = ?')
    params.push(cleanStr(updated_at) || new Date().toISOString())
    params.push(id)
    const res = this.db.prepare(`UPDATE slot_identities SET ${sets.join(', ')} WHERE slot_id = ?`).run(...params)
    if (Number(res?.changes || 0) > 0) this._notifyMutated()
    return this.get(id)
  }

  async updateMetadataAsync(slotId, { email, display_name, displayName, updated_at } = {}) {
    const id = cleanStr(slotId)
    if (!id) return null
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.updateMetadata(id, { email, display_name, displayName, updated_at })
    const sets = []
    const params = []
    if (email !== undefined) {
      params.push(cleanStr(email))
      sets.push(`email = $${params.length}`)
    }
    const nextDisplay = display_name !== undefined ? display_name : displayName
    if (nextDisplay !== undefined) {
      params.push(cleanStr(nextDisplay))
      sets.push(`display_name = $${params.length}`)
    }
    if (!sets.length) return this.getAsync(id)
    params.push(cleanStr(updated_at) || new Date().toISOString())
    sets.push(`updated_at = $${params.length}`)
    params.push(id)
    const res = await pgPool.query(
      `UPDATE slot_identities SET ${sets.join(', ')} WHERE slot_id = $${params.length} RETURNING ${SELECT_COLS}`,
      params,
    )
    if (Number(res?.rowCount || 0) > 0) this._notifyMutated()
    return decodeSlotIdentityRow(res?.rows?.[0] || null)
  }

  markInactive(slotId, nowIso = new Date().toISOString()) {
    const id = cleanStr(slotId)
    if (!id) return false
    const effectiveNow = cleanStr(nowIso) || new Date().toISOString()
    const res = this._markInactive.run(effectiveNow, id)
    const changed = Number(res?.changes || 0) > 0
    if (changed) this._notifyMutated()
    return changed
  }

  async markInactiveAsync(slotId, nowIso = new Date().toISOString()) {
    const id = cleanStr(slotId)
    if (!id) return false
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.markInactive(id, nowIso)
    const effectiveNow = cleanStr(nowIso) || new Date().toISOString()
    const res = await pgPool.query('UPDATE slot_identities SET active = 0, updated_at = $1 WHERE slot_id = $2', [
      effectiveNow,
      id,
    ])
    const changed = Number(res?.rowCount || 0) > 0
    if (changed) this._notifyMutated()
    return changed
  }

  retargetSlotId(fromSlotId, toSlotId, { rawId = null, nowIso = new Date().toISOString() } = {}) {
    const from = cleanStr(fromSlotId)
    const to = cleanStr(toSlotId)
    if (!from || !to || from === to) return false
    const effectiveNow = cleanStr(nowIso) || new Date().toISOString()
    const nextRaw = cleanStr(rawId) || to
    const changed = withTransaction(this.db, () => {
      if (!this._bySlotId.get(from)) return false
      if (this._bySlotId.get(to)) {
        const purged = Number(this._deleteInactiveBySlotId.run(to)?.changes || 0)
        if (!purged) return false
      }
      const res = this._retarget.run(to, nextRaw, effectiveNow, from)
      return Number(res?.changes || 0) > 0
    })
    if (changed) this._notifyMutated()
    return changed
  }

  async retargetSlotIdAsync(fromSlotId, toSlotId, { rawId = null, nowIso = new Date().toISOString() } = {}) {
    const from = cleanStr(fromSlotId)
    const to = cleanStr(toSlotId)
    if (!from || !to || from === to) return false
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.retargetSlotId(from, to, { rawId, nowIso })
    const effectiveNow = cleanStr(nowIso) || new Date().toISOString()
    const nextRaw = cleanStr(rawId) || to
    const changed = await withPgTransaction(pgPool, async (client) => {
      const src = await client.query('SELECT 1 FROM slot_identities WHERE slot_id = $1', [from])
      if (!src.rowCount) return false
      const conflict = await client.query('SELECT active FROM slot_identities WHERE slot_id = $1', [to])
      if (conflict.rowCount) {
        if (toActiveBit(conflict.rows[0]?.active, 0) === 1) return false
        await client.query('DELETE FROM slot_identities WHERE slot_id = $1 AND active = 0', [to])
      }
      const res = await client.query(
        'UPDATE slot_identities SET slot_id = $1, raw_id = $2, updated_at = $3 WHERE slot_id = $4',
        [to, nextRaw, effectiveNow, from],
      )
      return Number(res?.rowCount || 0) > 0
    })
    if (changed) this._notifyMutated()
    return changed
  }
}
