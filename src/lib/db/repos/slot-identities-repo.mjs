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
import { getDb, withTransaction } from '../database.mjs'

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
  const n = Number(val)
  if (!Number.isFinite(n) || n < 1) return null
  return Math.floor(n)
}

export function decodeSlotIdentityRow(row) {
  if (!row || !row.slot_id) return null
  const provider = cleanProvider(row.provider)
  const slotSeq = cleanPositiveInt(row.slot_seq)
  const slotCode = cleanStr(row.slot_code)
  if (!provider || !slotSeq || !slotCode) return null
  return {
    slot_id: String(row.slot_id),
    raw_id: cleanStr(row.raw_id) || String(row.slot_id),
    provider,
    slot_seq: slotSeq,
    slot_code: slotCode,
    email: cleanStr(row.email),
    display_name: cleanStr(row.display_name),
    active: row.active === true || Number(row.active) === 1,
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
  const activeFlag = record.active === undefined ? 1 : record.active ? 1 : 0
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
  if (!pgPool || typeof pgPool.query !== 'function' || !slotId) return null
  const res = await pgPool.query(`SELECT ${SELECT_COLS} FROM slot_identities WHERE slot_id = $1`, [String(slotId)])
  return decodeSlotIdentityRow(res?.rows?.[0] || null)
}

/**
 * Fixed-parameter PostgreSQL `UNNEST` batch upsert for `slot_identities`.
 * @param {import('pg').Pool|null} pgPool
 * @param {object[]} records
 * @returns {Promise<number>}
 */
export async function upsertSlotIdentitiesBatchPgAsync(pgPool, records = []) {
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
  await pgPool.query(PG_UNNEST_UPSERT_SQL, cols)
  return byId.size
}

export async function markSlotIdentityInactivePgAsync(pgPool, slotId, nowIso = new Date().toISOString()) {
  if (!pgPool || typeof pgPool.query !== 'function' || !slotId) return false
  const res = await pgPool.query('UPDATE slot_identities SET active = 0, updated_at = $1 WHERE slot_id = $2', [
    nowIso,
    String(slotId),
  ])
  return Number(res?.rowCount || 0) > 0
}

export class SlotIdentitiesRepo {
  constructor(db = getDb()) {
    this.db = db
    this._bySlotId = db.prepare(SELECT_BY_SLOT_ID_SQL)
    this._byRawId = db.prepare(SELECT_BY_RAW_ID_SQL)
    this._byCodeAll = db.prepare(SELECT_BY_CODE_ALL_SQL)
    this._byCodeActive = db.prepare(SELECT_BY_CODE_ACTIVE_SQL)
    this._maxSeq = db.prepare(SELECT_MAX_SEQ_SQL)
    this._upsert = db.prepare(SQLITE_UPSERT_SQL)
    this._upsertReplaceMeta = db.prepare(SQLITE_UPSERT_REPLACE_META_SQL)
    this._markInactive = db.prepare('UPDATE slot_identities SET active = 0, updated_at = ? WHERE slot_id = ?')
    this._retarget = db.prepare('UPDATE slot_identities SET slot_id = ?, raw_id = ?, updated_at = ? WHERE slot_id = ?')
  }

  get(slotId) {
    if (!slotId) return null
    return decodeSlotIdentityRow(this._bySlotId.get(String(slotId)))
  }

  getByRawId(rawId) {
    if (!rawId) return null
    return decodeSlotIdentityRow(this._byRawId.get(String(rawId)))
  }

  getByCode(slotCode, { activeOnly = false } = {}) {
    if (!slotCode) return null
    const stmt = activeOnly ? this._byCodeActive : this._byCodeAll
    return decodeSlotIdentityRow(stmt.get(String(slotCode).trim()))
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

  listMap(opts = {}) {
    const map = new Map()
    for (const row of this.list(opts)) {
      map.set(row.slot_id, row)
    }
    return map
  }

  maxSeqByProvider() {
    const out = { anthropic: 0, openai: 0, gemini: 0 }
    for (const row of this._maxSeq.all()) {
      const p = cleanProvider(row?.provider)
      const seq = Number(row?.max_seq) || 0
      if (p && seq > (out[p] || 0)) out[p] = seq
    }
    return out
  }

  upsert(record, { replaceMetadata = false } = {}) {
    const norm = normalizeSlotIdentityRecord(record)
    if (!norm) return null
    const stmt = replaceMetadata ? this._upsertReplaceMeta : this._upsert
    stmt.run(...toOrderedParams(norm))
    return this.get(norm.slot_id)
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
    return list.length
  }

  updateMetadata(slotId, { email, display_name, displayName, updated_at } = {}) {
    if (!slotId) return null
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
    if (!sets.length) return this.get(slotId)
    sets.push('updated_at = ?')
    params.push(cleanStr(updated_at) || new Date().toISOString())
    params.push(String(slotId))
    this.db.prepare(`UPDATE slot_identities SET ${sets.join(', ')} WHERE slot_id = ?`).run(...params)
    return this.get(slotId)
  }

  markInactive(slotId, nowIso = new Date().toISOString()) {
    if (!slotId) return false
    const res = this._markInactive.run(nowIso, String(slotId))
    return Number(res?.changes || 0) > 0
  }

  retargetSlotId(fromSlotId, toSlotId, { rawId = null, nowIso = new Date().toISOString() } = {}) {
    if (!fromSlotId || !toSlotId || fromSlotId === toSlotId) return false
    const res = this._retarget.run(String(toSlotId), cleanStr(rawId) || String(toSlotId), nowIso, String(fromSlotId))
    return Number(res?.changes || 0) > 0
  }
}
