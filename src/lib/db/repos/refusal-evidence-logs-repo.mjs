/**
 * Persistent evidence snapshots (`refusal_evidence_logs`) for requests referenced
 * by active ban/refusal records (`refusal_guards`, `refusal_device_blocks`,
 * `refusal_session_blocks`).
 *
 * Archiving happens before retention pruning (`UsageLogsRepo.cleanup` /
 * `runRetentionCleanupAsync`) so:
 * 1. The request hot path pays zero extra DB writes and never races with async
 *    `PgLogWriter` flushes.
 * 2. `usage_logs` retention, `account_lifetime_usage_archive` accounting, and
 *    `request_log_debug` byte budgets remain completely undisturbed.
 * 3. Orphaned snapshots are garbage-collected once no refusal/ban table still
 *    references their `source_request_id`.
 */
import { getDb } from '../database.mjs'

const ACTIVE_REFUSAL_SOURCE_IDS_SQL = `
  SELECT source_request_id AS request_id FROM refusal_guards
    WHERE source_request_id IS NOT NULL AND source_request_id != ''
  UNION
  SELECT source_request_id AS request_id FROM refusal_device_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id != ''
  UNION
  SELECT source_request_id AS request_id FROM refusal_session_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id != ''
`

const PG_ARCHIVE_REFERENCED_SQL = `
WITH active_ids AS (
  SELECT source_request_id AS request_id FROM refusal_guards
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
  UNION
  SELECT source_request_id AS request_id FROM refusal_device_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
  UNION
  SELECT source_request_id AS request_id FROM refusal_session_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
),
summaries AS (
  SELECT u.request_id, row_to_json(u)::text AS summary_json
  FROM usage_logs u
  JOIN active_ids a ON a.request_id = u.request_id
  LEFT JOIN refusal_evidence_logs e ON e.request_id = u.request_id
  WHERE e.summary_json IS NULL
),
debugs AS (
  SELECT d.request_id, d.record_json AS debug_json
  FROM request_log_debug d
  JOIN active_ids a ON a.request_id = d.request_id
  LEFT JOIN refusal_evidence_logs e ON e.request_id = d.request_id
  WHERE e.debug_json IS NULL
),
live_attempts AS (
  SELECT ra.request_id,
         ra.attempt_no::bigint AS attempt_no,
         COALESCE(ra.id::bigint, 0) AS sort_id,
         to_jsonb(ra) AS row_json,
         1 AS prio
  FROM request_attempts ra
  JOIN active_ids a ON a.request_id = ra.request_id
),
archived_attempts AS (
  SELECT e.request_id,
         COALESCE((elem->>'attempt_no')::bigint, 0) AS attempt_no,
         COALESCE((elem->>'id')::bigint, 0) AS sort_id,
         elem AS row_json,
         2 AS prio
  FROM refusal_evidence_logs e
  JOIN active_ids a ON a.request_id = e.request_id
  CROSS JOIN LATERAL jsonb_array_elements(e.attempts_json::jsonb) AS elem
  WHERE e.attempts_json IS NOT NULL
    AND e.attempts_json <> ''
    AND EXISTS (SELECT 1 FROM live_attempts la WHERE la.request_id = e.request_id)
),
dedup_attempts AS (
  SELECT DISTINCT ON (request_id, attempt_no)
    request_id, attempt_no, sort_id, row_json
  FROM (
    SELECT * FROM live_attempts
    UNION ALL
    SELECT * FROM archived_attempts
  ) combined
  ORDER BY request_id, attempt_no, prio ASC, sort_id ASC
),
attempts AS (
  SELECT request_id,
         json_agg(row_json ORDER BY attempt_no ASC, sort_id ASC)::text AS attempts_json
  FROM dedup_attempts
  GROUP BY request_id
),
attempts_changed AS (
  SELECT at.request_id, at.attempts_json
  FROM attempts at
  LEFT JOIN refusal_evidence_logs e ON e.request_id = at.request_id
  WHERE e.attempts_json IS DISTINCT FROM at.attempts_json
),
merged AS (
  SELECT
    a.request_id,
    s.summary_json,
    d.debug_json,
    at.attempts_json
  FROM active_ids a
  LEFT JOIN summaries s ON s.request_id = a.request_id
  LEFT JOIN debugs d ON d.request_id = a.request_id
  LEFT JOIN attempts_changed at ON at.request_id = a.request_id
  WHERE s.summary_json IS NOT NULL
     OR d.debug_json IS NOT NULL
     OR at.attempts_json IS NOT NULL
)
INSERT INTO refusal_evidence_logs (
  request_id, summary_json, debug_json, attempts_json, created_at, updated_at
)
SELECT request_id, summary_json, debug_json, attempts_json, $1, $1
FROM merged
ON CONFLICT (request_id) DO UPDATE SET
  summary_json = COALESCE(EXCLUDED.summary_json, refusal_evidence_logs.summary_json),
  debug_json = COALESCE(EXCLUDED.debug_json, refusal_evidence_logs.debug_json),
  attempts_json = COALESCE(EXCLUDED.attempts_json, refusal_evidence_logs.attempts_json),
  updated_at = EXCLUDED.updated_at
`

const PG_PRUNE_ORPHANED_SQL = `
DELETE FROM refusal_evidence_logs
WHERE request_id NOT IN (
  SELECT source_request_id FROM refusal_guards
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
  UNION
  SELECT source_request_id FROM refusal_device_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
  UNION
  SELECT source_request_id FROM refusal_session_blocks
    WHERE source_request_id IS NOT NULL AND source_request_id <> ''
)
`

function isMissingTableError(err) {
  if (!err) return false
  if (err.code === '42P01') return true
  const msg = String(err.message || '')
  return /no such table|does not exist/i.test(msg)
}

function safeJsonParse(raw) {
  if (raw == null || raw === '') return null
  try {
    return JSON.parse(raw)
  } catch {
    return null
  }
}

function attemptMergeKey(row, idx) {
  if (row && row.attempt_no != null) return `no:${row.attempt_no}`
  if (row && row.id != null) return `id:${row.id}`
  return `idx:${idx}`
}

function mergeAttemptRows(archivedRows, liveRows) {
  const byKey = new Map()
  if (Array.isArray(archivedRows)) {
    for (let i = 0; i < archivedRows.length; i += 1) {
      const row = archivedRows[i]
      if (row && typeof row === 'object') byKey.set(attemptMergeKey(row, i), row)
    }
  }
  if (Array.isArray(liveRows)) {
    for (let i = 0; i < liveRows.length; i += 1) {
      const row = liveRows[i]
      if (row && typeof row === 'object') byKey.set(attemptMergeKey(row, i), row)
    }
  }
  return [...byKey.values()].sort((a, b) => {
    const na = Number(a?.attempt_no ?? 0)
    const nb = Number(b?.attempt_no ?? 0)
    if (na !== nb) return na - nb
    return Number(a?.id ?? 0) - Number(b?.id ?? 0)
  })
}

/**
 * Collect distinct non-empty `source_request_id` values across all three
 * refusal/ban tables. Tolerates partial schemas in isolated unit tests.
 */
function listReferencedRequestIds(db) {
  const ids = new Set()
  const tables = ['refusal_guards', 'refusal_device_blocks', 'refusal_session_blocks']
  for (const table of tables) {
    try {
      const rows = db
        .prepare(
          `SELECT DISTINCT source_request_id AS request_id FROM ${table} WHERE source_request_id IS NOT NULL AND source_request_id != ''`,
        )
        .all()
      for (const r of rows) {
        if (r?.request_id) ids.add(String(r.request_id))
      }
    } catch (err) {
      if (!isMissingTableError(err)) throw err
    }
  }
  return [...ids]
}

/**
 * Snapshot summary, debug payload, and attempts for every currently referenced
 * refusal/ban `source_request_id` that is missing any of those fields in
 * `refusal_evidence_logs`.
 */
export function archiveReferencedRefusalEvidence(db = getDb(), { nowIso = new Date().toISOString() } = {}) {
  if (!db || typeof db.prepare !== 'function') return 0
  const ids = listReferencedRequestIds(db)
  if (!ids.length) return 0

  let getExisting
  let upsert
  try {
    getExisting = db.prepare(
      'SELECT summary_json, debug_json, attempts_json FROM refusal_evidence_logs WHERE request_id = ?',
    )
    upsert = db.prepare(`
      INSERT INTO refusal_evidence_logs (
        request_id, summary_json, debug_json, attempts_json, created_at, updated_at
      ) VALUES (?, ?, ?, ?, ?, ?)
      ON CONFLICT(request_id) DO UPDATE SET
        summary_json = COALESCE(excluded.summary_json, refusal_evidence_logs.summary_json),
        debug_json = COALESCE(excluded.debug_json, refusal_evidence_logs.debug_json),
        attempts_json = COALESCE(excluded.attempts_json, refusal_evidence_logs.attempts_json),
        updated_at = excluded.updated_at
    `)
  } catch (err) {
    if (isMissingTableError(err)) return 0
    throw err
  }

  const getUsage = db.prepare('SELECT * FROM usage_logs WHERE request_id = ?')
  const getDebug = db.prepare('SELECT record_json FROM request_log_debug WHERE request_id = ?')
  let getAttempts = null
  try {
    getAttempts = db.prepare('SELECT * FROM request_attempts WHERE request_id = ? ORDER BY attempt_no')
  } catch (err) {
    if (!isMissingTableError(err)) throw err
  }

  let archived = 0
  for (const requestId of ids) {
    const existing = getExisting.get(requestId) || null
    let summaryJson = null
    let debugJson = null
    let attemptsJson = null

    if (!existing?.summary_json) {
      const row = getUsage.get(requestId)
      if (row) summaryJson = JSON.stringify(row)
    }
    if (!existing?.debug_json) {
      const row = getDebug.get(requestId)
      if (row?.record_json) debugJson = row.record_json
    }
    if (getAttempts) {
      const rows = getAttempts.all(requestId)
      if (rows && rows.length > 0) {
        const prev = safeJsonParse(existing?.attempts_json)
        const merged = mergeAttemptRows(Array.isArray(prev) ? prev : [], rows)
        const serialized = JSON.stringify(merged)
        if (serialized !== existing?.attempts_json) attemptsJson = serialized
      }
    }

    if (summaryJson !== null || debugJson !== null || attemptsJson !== null) {
      upsert.run(requestId, summaryJson, debugJson, attemptsJson, nowIso, nowIso)
      archived += 1
    }
  }
  return archived
}

/**
 * Remove `refusal_evidence_logs` rows no longer referenced by any refusal/ban table.
 */
export function pruneOrphanedRefusalEvidence(db = getDb()) {
  if (!db || typeof db.prepare !== 'function') return 0
  try {
    const res = db
      .prepare(`DELETE FROM refusal_evidence_logs WHERE request_id NOT IN (${ACTIVE_REFUSAL_SOURCE_IDS_SQL})`)
      .run()
    return Number(res?.changes || 0)
  } catch (err) {
    if (!isMissingTableError(err)) throw err
    // Fallback for partial test schemas where only a subset of refusal tables exist:
    try {
      const activeIds = listReferencedRequestIds(db)
      if (!activeIds.length) {
        return Number(db.prepare('DELETE FROM refusal_evidence_logs').run()?.changes || 0)
      }
      const placeholders = activeIds.map(() => '?').join(', ')
      return Number(
        db.prepare(`DELETE FROM refusal_evidence_logs WHERE request_id NOT IN (${placeholders})`).run(...activeIds)
          ?.changes || 0,
      )
    } catch (innerErr) {
      if (isMissingTableError(innerErr)) return 0
      throw innerErr
    }
  }
}

/**
 * Async PostgreSQL version of `archiveReferencedRefusalEvidence` for `runRetentionCleanupAsync`.
 */
export async function archiveReferencedRefusalEvidencePgAsync(runner, { nowIso = new Date().toISOString() } = {}) {
  if (!runner || typeof runner.query !== 'function') return 0
  try {
    const res = await runner.query(PG_ARCHIVE_REFERENCED_SQL, [nowIso])
    return Number(res?.rowCount || 0)
  } catch (err) {
    if (isMissingTableError(err)) return 0
    throw err
  }
}

/**
 * Async PostgreSQL version of `pruneOrphanedRefusalEvidence` for `runRetentionCleanupAsync`.
 */
export async function pruneOrphanedRefusalEvidencePgAsync(runner) {
  if (!runner || typeof runner.query !== 'function') return 0
  try {
    const res = await runner.query(PG_PRUNE_ORPHANED_SQL)
    return Number(res?.rowCount || 0)
  } catch (err) {
    if (isMissingTableError(err)) return 0
    throw err
  }
}

export function getRefusalEvidence(db = getDb(), requestId) {
  if (!db || typeof db.prepare !== 'function' || !requestId) return null
  try {
    const row = db
      .prepare(
        'SELECT request_id, summary_json, debug_json, attempts_json, created_at, updated_at FROM refusal_evidence_logs WHERE request_id = ?',
      )
      .get(requestId)
    if (!row) return null
    const summary = safeJsonParse(row.summary_json)
    const debug = safeJsonParse(row.debug_json)
    const parsedAttempts = safeJsonParse(row.attempts_json)
    const attempts = Array.isArray(parsedAttempts) ? parsedAttempts : []
    return {
      request_id: row.request_id,
      summary: summary && typeof summary === 'object' ? summary : null,
      debug: debug && typeof debug === 'object' ? debug : null,
      attempts,
      created_at: row.created_at,
      updated_at: row.updated_at,
    }
  } catch (err) {
    if (isMissingTableError(err)) return null
    throw err
  }
}

export function getRefusalEvidenceSummary(db = getDb(), requestId) {
  return getRefusalEvidence(db, requestId)?.summary || null
}

export function getRefusalEvidenceDebug(db = getDb(), requestId) {
  return getRefusalEvidence(db, requestId)?.debug || null
}

export function getRefusalEvidenceAttempts(db = getDb(), requestId) {
  return getRefusalEvidence(db, requestId)?.attempts || []
}

/**
 * Check whether an archived `usage_logs` summary row belongs to `ownerUserId`
 * using the exact same ownership semantics as `ownerPred` in `usage-log-preds.mjs`:
 * own `user_id`, one of their live (`deleted_at IS NULL`) API keys, or `vm_owner_user_id`.
 */
export function evidenceSummaryBelongsToOwner(db, summaryRow, ownerUserId) {
  if (!summaryRow || typeof summaryRow !== 'object') return false
  const owner = String(ownerUserId || '').trim()
  if (!owner) return true
  if (summaryRow.user_id != null && String(summaryRow.user_id) === owner) return true
  if (summaryRow.vm_owner_user_id != null && String(summaryRow.vm_owner_user_id) === owner) return true
  if (summaryRow.api_key_id && db && typeof db.prepare === 'function') {
    try {
      const hit = db
        .prepare('SELECT 1 AS ok FROM api_keys WHERE id = ? AND user_id = ? AND deleted_at IS NULL LIMIT 1')
        .get(summaryRow.api_key_id, owner)
      if (hit) return true
    } catch {}
  }
  return false
}
