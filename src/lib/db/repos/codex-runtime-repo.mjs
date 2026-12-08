/**
 * Dedicated Codex slot runtime repository (`codex_slot_runtime`).
 *
 * Stores high-frequency Codex quota/window/park/restriction/refresh-health state
 * and non-secret identity metadata (`chatgpt_account_id`, `email`, `plan_type`).
 * OAuth `access_token`, `refresh_token`, and `id_token` are NEVER persisted here.
 */
import { getDb, withTransaction } from '../database.mjs'

const SELECT_ALL_SQL = `SELECT
  vm_id, chatgpt_account_id, email, plan_type, chatgpt_plan_type,
  subscription_active_until, extra_json, credits_json, reset_credits_json,
  window_history_json, used_5h_pct, used_7d_pct, reset_5h_at, reset_7d_at,
  limited_until_ms, temp_unschedulable_until_ms, temp_unschedulable_reason,
  refresh_error, refresh_error_at, usage_updated_at, updated_at
FROM codex_slot_runtime
ORDER BY vm_id`

const SELECT_ONE_SQL = `SELECT
  vm_id, chatgpt_account_id, email, plan_type, chatgpt_plan_type,
  subscription_active_until, extra_json, credits_json, reset_credits_json,
  window_history_json, used_5h_pct, used_7d_pct, reset_5h_at, reset_7d_at,
  limited_until_ms, temp_unschedulable_until_ms, temp_unschedulable_reason,
  refresh_error, refresh_error_at, usage_updated_at, updated_at
FROM codex_slot_runtime
WHERE vm_id = ?`

const SQLITE_UPSERT_SQL = `INSERT INTO codex_slot_runtime (
  vm_id, chatgpt_account_id, email, plan_type, chatgpt_plan_type,
  subscription_active_until, extra_json, credits_json, reset_credits_json,
  window_history_json, used_5h_pct, used_7d_pct, reset_5h_at, reset_7d_at,
  limited_until_ms, temp_unschedulable_until_ms, temp_unschedulable_reason,
  refresh_error, refresh_error_at, usage_updated_at, updated_at
) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
ON CONFLICT(vm_id) DO UPDATE SET
  chatgpt_account_id = excluded.chatgpt_account_id,
  email = excluded.email,
  plan_type = excluded.plan_type,
  chatgpt_plan_type = excluded.chatgpt_plan_type,
  subscription_active_until = excluded.subscription_active_until,
  extra_json = excluded.extra_json,
  credits_json = excluded.credits_json,
  reset_credits_json = excluded.reset_credits_json,
  window_history_json = excluded.window_history_json,
  used_5h_pct = excluded.used_5h_pct,
  used_7d_pct = excluded.used_7d_pct,
  reset_5h_at = excluded.reset_5h_at,
  reset_7d_at = excluded.reset_7d_at,
  limited_until_ms = excluded.limited_until_ms,
  temp_unschedulable_until_ms = excluded.temp_unschedulable_until_ms,
  temp_unschedulable_reason = excluded.temp_unschedulable_reason,
  refresh_error = excluded.refresh_error,
  refresh_error_at = excluded.refresh_error_at,
  usage_updated_at = excluded.usage_updated_at,
  updated_at = excluded.updated_at
WHERE codex_slot_runtime.updated_at <= excluded.updated_at`

const PG_UNNEST_UPSERT_SQL = `INSERT INTO codex_slot_runtime (
  vm_id, chatgpt_account_id, email, plan_type, chatgpt_plan_type,
  subscription_active_until, extra_json, credits_json, reset_credits_json,
  window_history_json, used_5h_pct, used_7d_pct, reset_5h_at, reset_7d_at,
  limited_until_ms, temp_unschedulable_until_ms, temp_unschedulable_reason,
  refresh_error, refresh_error_at, usage_updated_at, updated_at
)
SELECT * FROM UNNEST(
  $1::text[],
  $2::text[],
  $3::text[],
  $4::text[],
  $5::text[],
  $6::text[],
  $7::text[],
  $8::text[],
  $9::text[],
  $10::text[],
  $11::double precision[],
  $12::double precision[],
  $13::text[],
  $14::text[],
  $15::bigint[],
  $16::bigint[],
  $17::text[],
  $18::text[],
  $19::text[],
  $20::text[],
  $21::text[]
)
ON CONFLICT (vm_id) DO UPDATE SET
  chatgpt_account_id = EXCLUDED.chatgpt_account_id,
  email = EXCLUDED.email,
  plan_type = EXCLUDED.plan_type,
  chatgpt_plan_type = EXCLUDED.chatgpt_plan_type,
  subscription_active_until = EXCLUDED.subscription_active_until,
  extra_json = EXCLUDED.extra_json,
  credits_json = EXCLUDED.credits_json,
  reset_credits_json = EXCLUDED.reset_credits_json,
  window_history_json = EXCLUDED.window_history_json,
  used_5h_pct = EXCLUDED.used_5h_pct,
  used_7d_pct = EXCLUDED.used_7d_pct,
  reset_5h_at = EXCLUDED.reset_5h_at,
  reset_7d_at = EXCLUDED.reset_7d_at,
  limited_until_ms = EXCLUDED.limited_until_ms,
  temp_unschedulable_until_ms = EXCLUDED.temp_unschedulable_until_ms,
  temp_unschedulable_reason = EXCLUDED.temp_unschedulable_reason,
  refresh_error = EXCLUDED.refresh_error,
  refresh_error_at = EXCLUDED.refresh_error_at,
  usage_updated_at = EXCLUDED.usage_updated_at,
  updated_at = EXCLUDED.updated_at
WHERE codex_slot_runtime.updated_at <= EXCLUDED.updated_at`

const SECRET_KEYS = new Set(['access_token', 'refresh_token', 'id_token', 'accessToken', 'refreshToken', 'idToken'])

function cleanStr(val) {
  if (val == null) return null
  const s = String(val).trim()
  return s || null
}

function cleanPct(val) {
  if (val == null || val === '' || typeof val === 'boolean') return null
  const n = Number(val)
  if (!Number.isFinite(n) || n < 0) return null
  return Math.max(0, Math.min(100, Math.round(n * 10) / 10))
}

function cleanMs(val) {
  if (val == null || val === '' || typeof val === 'boolean') return null
  const n = Number(val)
  if (Number.isFinite(n) && n > 0) return Math.floor(n)
  if (typeof val === 'string') {
    const parsed = Date.parse(val)
    if (Number.isFinite(parsed) && parsed > 0) return Math.floor(parsed)
  }
  return null
}

const FORBIDDEN_JSON_KEYS = new Set(['__proto__', 'constructor', 'prototype'])
const MAX_JSON_SANITIZE_DEPTH = 12

function sanitizeJsonValue(val, depth = 0, seen = new WeakSet()) {
  if (depth > MAX_JSON_SANITIZE_DEPTH) return null
  if (val == null || typeof val !== 'object') return val
  if (seen.has(val)) return null
  seen.add(val)
  try {
    if (Array.isArray(val)) {
      return val.map((item) => sanitizeJsonValue(item, depth + 1, seen))
    }
    const out = {}
    for (const [k, v] of Object.entries(val)) {
      if (SECRET_KEYS.has(k) || FORBIDDEN_JSON_KEYS.has(k)) continue
      out[k] = sanitizeJsonValue(v, depth + 1, seen)
    }
    return out
  } finally {
    seen.delete(val)
  }
}

function sanitizeJsonObject(value, fallback = null) {
  if (value == null) return fallback
  let obj = value
  if (typeof value === 'string') {
    try {
      obj = JSON.parse(value)
    } catch {
      return fallback
    }
  }
  if (!obj || typeof obj !== 'object' || Array.isArray(obj)) return fallback
  return sanitizeJsonValue(obj, 0)
}

function parseJson(raw, fallback = null) {
  if (raw == null || raw === '') return fallback
  if (typeof raw === 'object') return sanitizeJsonObject(raw, fallback)
  try {
    return sanitizeJsonObject(JSON.parse(String(raw)), fallback)
  } catch {
    return fallback
  }
}

export function decodeCodexRuntimeRow(row) {
  if (!row?.vm_id) return null
  return {
    vm_id: String(row.vm_id),
    chatgpt_account_id: cleanStr(row.chatgpt_account_id),
    email: cleanStr(row.email),
    plan_type: cleanStr(row.plan_type),
    chatgpt_plan_type: cleanStr(row.chatgpt_plan_type),
    subscription_active_until: cleanStr(row.subscription_active_until),
    extra: parseJson(row.extra_json ?? row.extra, {}) || {},
    credits: parseJson(row.credits_json ?? row.credits, null),
    reset_credits: parseJson(row.reset_credits_json ?? row.reset_credits, null),
    window_history: parseJson(row.window_history_json ?? row.window_history, null),
    used_5h_pct: cleanPct(row.used_5h_pct),
    used_7d_pct: cleanPct(row.used_7d_pct),
    reset_5h_at: cleanStr(row.reset_5h_at),
    reset_7d_at: cleanStr(row.reset_7d_at),
    limited_until_ms: cleanMs(row.limited_until_ms),
    temp_unschedulable_until_ms: cleanMs(row.temp_unschedulable_until_ms),
    temp_unschedulable_reason: cleanStr(row.temp_unschedulable_reason),
    refresh_error: cleanStr(row.refresh_error),
    refresh_error_at: cleanStr(row.refresh_error_at),
    usage_updated_at: cleanStr(row.usage_updated_at),
    updated_at: cleanStr(row.updated_at) || new Date().toISOString(),
  }
}

export function normalizeCodexRuntimeRecord(record, nowIso = new Date().toISOString()) {
  if (!record?.vm_id) return null
  const decoded = decodeCodexRuntimeRow({
    ...record,
    updated_at: record.updated_at || nowIso,
  })
  if (!decoded) return null
  return {
    ...decoded,
    extra_json: JSON.stringify(decoded.extra || {}),
    credits_json: decoded.credits ? JSON.stringify(decoded.credits) : null,
    reset_credits_json: decoded.reset_credits ? JSON.stringify(decoded.reset_credits) : null,
    window_history_json: decoded.window_history ? JSON.stringify(decoded.window_history) : null,
  }
}

function rowToOrderedParams(norm) {
  return [
    norm.vm_id,
    norm.chatgpt_account_id,
    norm.email,
    norm.plan_type,
    norm.chatgpt_plan_type,
    norm.subscription_active_until,
    norm.extra_json,
    norm.credits_json,
    norm.reset_credits_json,
    norm.window_history_json,
    norm.used_5h_pct,
    norm.used_7d_pct,
    norm.reset_5h_at,
    norm.reset_7d_at,
    norm.limited_until_ms,
    norm.temp_unschedulable_until_ms,
    norm.temp_unschedulable_reason,
    norm.refresh_error,
    norm.refresh_error_at,
    norm.usage_updated_at,
    norm.updated_at,
  ]
}

/**
 * Async PostgreSQL loader for all Codex slot runtime records (`0 Atomics.wait`).
 * @param {import('pg').Pool|null} pgPool
 * @returns {Promise<Map<string, object>>}
 */
export async function listAllCodexRuntimeAsync(pgPool) {
  const map = new Map()
  if (!pgPool || typeof pgPool.query !== 'function') return map
  const res = await pgPool.query(SELECT_ALL_SQL)
  for (const row of res?.rows || []) {
    const decoded = decodeCodexRuntimeRow(row)
    if (decoded?.vm_id) map.set(decoded.vm_id, decoded)
  }
  return map
}

/**
 * Fixed-parameter PostgreSQL `UNNEST` batch upsert for `codex_slot_runtime`.
 * Deduplicates by `vm_id` keeping the latest entry in the batch.
 * @param {import('pg').Pool|null} pgPool
 * @param {object[]} records
 * @returns {Promise<number>}
 */
export async function upsertCodexRuntimeBatchPgAsync(pgPool, records = []) {
  if (!pgPool || typeof pgPool.query !== 'function') return 0
  const byId = new Map()
  const nowIso = new Date().toISOString()
  for (const rec of records || []) {
    const norm = normalizeCodexRuntimeRecord(rec, nowIso)
    if (!norm) continue
    const prev = byId.get(norm.vm_id)
    if (!prev || prev.updated_at <= norm.updated_at) {
      byId.set(norm.vm_id, norm)
    }
  }
  if (!byId.size) return 0
  const cols = Array.from({ length: 21 }, () => [])
  for (const norm of byId.values()) {
    const ordered = rowToOrderedParams(norm)
    for (let i = 0; i < 21; i += 1) cols[i].push(ordered[i])
  }
  await pgPool.query(PG_UNNEST_UPSERT_SQL, cols)
  return byId.size
}

export async function deleteCodexRuntimePgAsync(pgPool, vmId) {
  if (!pgPool || typeof pgPool.query !== 'function' || !vmId) return false
  const res = await pgPool.query('DELETE FROM codex_slot_runtime WHERE vm_id = $1', [String(vmId)])
  return Number(res?.rowCount || 0) > 0
}

export class CodexRuntimeRepo {
  constructor(db = getDb()) {
    this.db = db
    this._all = db.prepare(SELECT_ALL_SQL)
    this._one = db.prepare(SELECT_ONE_SQL)
    this._upsert = db.prepare(SQLITE_UPSERT_SQL)
    this._delete = db.prepare('DELETE FROM codex_slot_runtime WHERE vm_id = ?')
  }

  get(vmId) {
    if (!vmId) return null
    const row = this._one.get(String(vmId))
    return decodeCodexRuntimeRow(row)
  }

  list() {
    return this._all.all().map(decodeCodexRuntimeRow).filter(Boolean)
  }

  listMap() {
    const map = new Map()
    for (const row of this.list()) map.set(row.vm_id, row)
    return map
  }

  upsert(record) {
    const norm = normalizeCodexRuntimeRecord(record)
    if (!norm) return null
    this._upsert.run(...rowToOrderedParams(norm))
    return decodeCodexRuntimeRow(norm)
  }

  upsertBatch(records = []) {
    const list = []
    const nowIso = new Date().toISOString()
    for (const rec of records || []) {
      const norm = normalizeCodexRuntimeRecord(rec, nowIso)
      if (norm) list.push(norm)
    }
    if (!list.length) return 0
    withTransaction(this.db, () => {
      for (const norm of list) {
        this._upsert.run(...rowToOrderedParams(norm))
      }
    })
    return list.length
  }

  delete(vmId) {
    if (!vmId) return false
    const info = this._delete.run(String(vmId))
    return Number(info?.changes || 0) > 0
  }
}
