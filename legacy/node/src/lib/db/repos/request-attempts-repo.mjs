import { getDb } from '../database.mjs'
import {
  archiveReferencedRefusalEvidence,
  archiveReferencedRefusalEvidencePgAsync,
} from './refusal-evidence-logs-repo.mjs'
import { resolveRepoPgPool } from '../pg/repo-helper.mjs'
import { enqueueWrite, writeBehindArmed } from '../write-behind.mjs'
import { getPgLogWriter } from '../pg/pg-log-writer.mjs'
import { sanitizeErrorDetailsForLog, sanitizeErrorToken } from '../../core/errors.mjs'
import { correlationIdForLog } from '../../protocol/log-fields.mjs'

function parse(value, fallback = null) {
  if (value == null) return fallback
  try {
    return JSON.parse(value)
  } catch {
    return fallback
  }
}

export function normalizeCooldownUntilMs(value) {
  if (value == null || value === '') return null
  if (typeof value === 'bigint') return Number(value)
  if (typeof value === 'number') return Number.isFinite(value) ? Math.trunc(value) : null
  if (typeof value === 'string') {
    const trimmed = value.trim()
    if (!trimmed) return null
    if (/^-?\d+(\.\d+)?$/.test(trimmed)) {
      const n = Number(trimmed)
      return Number.isFinite(n) ? Math.trunc(n) : null
    }
    const parsed = Date.parse(trimmed)
    return Number.isFinite(parsed) ? Math.trunc(parsed) : null
  }
  return null
}

function normalizeProviderAttemptId(value) {
  if (value == null || value === '') return null
  if (typeof value === 'bigint') {
    const n = Number(value)
    return Number.isSafeInteger(n) && n >= 0 ? n : null
  }
  if (typeof value === 'number') return Number.isSafeInteger(value) && value >= 0 ? value : null
  if (typeof value === 'string' && /^\d+$/.test(value.trim())) {
    const n = Number(value.trim())
    return Number.isSafeInteger(n) && n >= 0 ? n : null
  }
  return null
}

function normalizeAttemptInt(value, { nonNegative = false } = {}) {
  if (value == null || value === '') return null
  if (typeof value === 'bigint') {
    const n = Number(value)
    if (!Number.isFinite(n)) return null
    return nonNegative && n < 0 ? 0 : n
  }
  if (typeof value === 'number') {
    if (!Number.isFinite(value)) return null
    const n = Math.round(value)
    return nonNegative && n < 0 ? 0 : n
  }
  if (typeof value === 'string') {
    const trimmed = value.trim()
    if (!trimmed || !/^-?\d+(\.\d+)?$/.test(trimmed)) return null
    const n = Math.round(Number(trimmed))
    if (!Number.isFinite(n)) return null
    return nonNegative && n < 0 ? 0 : n
  }
  return null
}

/** Tenants can read these rows: selection_notes_json names other accounts, so it stays in the database. */
export function rowToAttempt(row) {
  if (!row) return null
  const errorDetails = parse(row.error_details_json)
  return {
    id: normalizeAttemptInt(row.id),
    request_id: row.request_id,
    attempt_no: normalizeAttemptInt(row.attempt_no),
    vm_id: row.vm_id,
    account_id: row.account_id,
    model: row.model,
    selection_reason: row.selection_reason,
    started_at: row.started_at,
    completed_at: row.completed_at,
    upstream_status: normalizeAttemptInt(row.upstream_status),
    error_scope: row.error_scope,
    error_code: row.error_code ?? null,
    upstream_type: row.upstream_type ?? errorDetails?.upstream_type ?? null,
    error_details: errorDetails,
    action: row.action,
    cooldown_until: normalizeCooldownUntilMs(row.cooldown_until),
    downstream_committed: row.downstream_committed === true || Number(row.downstream_committed) === 1,
    terminal_state: row.terminal_state,
    usage: parse(row.usage_json),
    hop_request_id: row.hop_request_id ?? null,
    provider_run_id: row.provider_run_id ?? null,
    provider_turn_id: row.provider_turn_id ?? null,
    provider_attempt_id: normalizeProviderAttemptId(row.provider_attempt_id),
    provider_request_id: row.provider_request_id ?? null,
    wait_ms: normalizeAttemptInt(row.wait_ms, { nonNegative: true }),
    queue_wait_ms: normalizeAttemptInt(row.queue_wait_ms, { nonNegative: true }),
    scheduling_ms: normalizeAttemptInt(row.scheduling_ms, { nonNegative: true }),
    ttft_ms: normalizeAttemptInt(row.ttft_ms, { nonNegative: true }),
    latency_ms: normalizeAttemptInt(row.latency_ms, { nonNegative: true }),
  }
}

export class RequestAttemptsRepo {
  constructor(db = getDb(), { pgLogWriter = null, forceSyncWrite = false, pgPool = null } = {}) {
    this.db = db
    this._pgLogWriter = pgLogWriter
    this._forceSyncWrite = !!forceSyncWrite
    this._pgPool = pgPool
    this._insert = db.prepare(`
      INSERT INTO request_attempts (
        request_id, attempt_no, vm_id, account_id, model, selection_reason,
        started_at, completed_at, upstream_status, error_scope, action,
        cooldown_until, downstream_committed, terminal_state, usage_json,
        wait_ms, ttft_ms, latency_ms, queue_wait_ms, scheduling_ms,
        error_code, upstream_type, error_details_json,
        hop_request_id, provider_run_id, provider_turn_id, provider_attempt_id, provider_request_id,
        selection_notes_json
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
      ON CONFLICT (request_id, attempt_no) DO UPDATE SET
        vm_id = COALESCE(excluded.vm_id, request_attempts.vm_id),
        account_id = COALESCE(excluded.account_id, request_attempts.account_id),
        model = COALESCE(excluded.model, request_attempts.model),
        selection_reason = COALESCE(excluded.selection_reason, request_attempts.selection_reason),
        selection_notes_json = COALESCE(excluded.selection_notes_json, request_attempts.selection_notes_json),
        completed_at = COALESCE(excluded.completed_at, request_attempts.completed_at),
        upstream_status = COALESCE(excluded.upstream_status, request_attempts.upstream_status),
        error_scope = COALESCE(excluded.error_scope, request_attempts.error_scope),
        action = COALESCE(excluded.action, request_attempts.action),
        cooldown_until = COALESCE(excluded.cooldown_until, request_attempts.cooldown_until),
        downstream_committed = CASE
          WHEN excluded.downstream_committed > request_attempts.downstream_committed THEN excluded.downstream_committed
          ELSE request_attempts.downstream_committed
        END,
        terminal_state = CASE
          WHEN excluded.terminal_state IS NOT NULL AND excluded.terminal_state <> 'started' THEN excluded.terminal_state
          ELSE COALESCE(request_attempts.terminal_state, excluded.terminal_state)
        END,
        usage_json = COALESCE(excluded.usage_json, request_attempts.usage_json),
        wait_ms = COALESCE(excluded.wait_ms, request_attempts.wait_ms),
        ttft_ms = COALESCE(excluded.ttft_ms, request_attempts.ttft_ms),
        latency_ms = COALESCE(excluded.latency_ms, request_attempts.latency_ms),
        queue_wait_ms = COALESCE(excluded.queue_wait_ms, request_attempts.queue_wait_ms),
        scheduling_ms = COALESCE(excluded.scheduling_ms, request_attempts.scheduling_ms),
        error_code = COALESCE(excluded.error_code, request_attempts.error_code),
        upstream_type = COALESCE(excluded.upstream_type, request_attempts.upstream_type),
        error_details_json = COALESCE(excluded.error_details_json, request_attempts.error_details_json),
        hop_request_id = COALESCE(excluded.hop_request_id, request_attempts.hop_request_id),
        provider_run_id = COALESCE(excluded.provider_run_id, request_attempts.provider_run_id),
        provider_turn_id = COALESCE(excluded.provider_turn_id, request_attempts.provider_turn_id),
        provider_attempt_id = COALESCE(excluded.provider_attempt_id, request_attempts.provider_attempt_id),
        provider_request_id = COALESCE(excluded.provider_request_id, request_attempts.provider_request_id)
    `)
    this._complete = db.prepare(`
      UPDATE request_attempts SET
        completed_at = ?, upstream_status = ?, error_scope = ?, action = ?,
        cooldown_until = ?, downstream_committed = ?, terminal_state = ?,
        usage_json = ?, ttft_ms = ?, latency_ms = ?,
        error_code = ?, upstream_type = ?, error_details_json = ?,
        hop_request_id = ?, provider_run_id = ?, provider_turn_id = ?,
        provider_attempt_id = ?, provider_request_id = ?
      WHERE request_id = ? AND attempt_no = ?
    `)
    this._list = db.prepare(`
      SELECT * FROM request_attempts WHERE request_id = ? ORDER BY attempt_no
    `)
    this._removeByRequestId = db.prepare(`
      DELETE FROM request_attempts WHERE request_id = ?
    `)
    this._removeOld = db.prepare(`
      DELETE FROM request_attempts WHERE started_at < ?
    `)
  }

  _activePgLogWriter() {
    if (this._forceSyncWrite) return null
    if (this._pgLogWriter) {
      return this._pgLogWriter.stats?.().closed ? null : this._pgLogWriter
    }
    if (this.db?.engine !== 'postgres') return null
    const writer = getPgLogWriter()
    return writer && !writer.stats?.().closed ? writer : null
  }

  begin({
    requestId,
    attemptNo,
    vmId,
    accountId,
    model,
    selectionReason,
    selectionNotes = null,
    waitMs = 0,
    queueWaitMs = null,
    schedulingMs = null,
    hopRequestId = null,
  }) {
    const safeAttemptNo = normalizeAttemptInt(attemptNo)
    if (!requestId || safeAttemptNo == null) return null
    const safeWaitMs = normalizeAttemptInt(waitMs, { nonNegative: true }) ?? 0
    const safeQueueWaitMs = normalizeAttemptInt(queueWaitMs, { nonNegative: true })
    const safeSchedulingMs = normalizeAttemptInt(schedulingMs, { nonNegative: true })
    const startedAt = new Date().toISOString()
    const safeHopRequestId = correlationIdForLog(hopRequestId)
    const notesJson = Array.isArray(selectionNotes) && selectionNotes.length > 0 ? JSON.stringify(selectionNotes) : null
    const pgWriter = this._activePgLogWriter()
    if (pgWriter) {
      pgWriter.enqueueAttempt({
        request_id: requestId,
        attempt_no: safeAttemptNo,
        vm_id: vmId ?? null,
        account_id: accountId ?? null,
        model: model ?? null,
        selection_reason: selectionReason ?? null,
        selection_notes_json: notesJson,
        started_at: startedAt,
        completed_at: null,
        upstream_status: null,
        error_scope: null,
        action: null,
        cooldown_until: null,
        downstream_committed: 0,
        terminal_state: 'started',
        usage_json: null,
        wait_ms: safeWaitMs,
        ttft_ms: null,
        latency_ms: null,
        queue_wait_ms: safeQueueWaitMs,
        scheduling_ms: safeSchedulingMs,
        error_code: null,
        upstream_type: null,
        error_details_json: null,
        hop_request_id: safeHopRequestId,
        provider_run_id: null,
        provider_turn_id: null,
        provider_attempt_id: null,
        provider_request_id: null,
      })
      return null
    }
    const write = () => {
      this._insert.run(
        requestId,
        safeAttemptNo,
        vmId ?? null,
        accountId ?? null,
        model ?? null,
        selectionReason ?? null,
        startedAt,
        null,
        null,
        null,
        null,
        null,
        0,
        'started',
        null,
        safeWaitMs,
        null,
        null,
        safeQueueWaitMs,
        safeSchedulingMs,
        null,
        null,
        null,
        safeHopRequestId,
        null,
        null,
        null,
        null,
        notesJson,
      )
    }
    if (writeBehindArmed()) {
      enqueueWrite(write)
      return null
    }
    write()
    return this.list(requestId).find((item) => item.attempt_no === safeAttemptNo) || null
  }

  complete(requestId, attemptNo, result = {}) {
    const safeAttemptNo = normalizeAttemptInt(attemptNo)
    if (!requestId || safeAttemptNo == null) return null
    const safeUpstreamStatus = normalizeAttemptInt(result.upstreamStatus)
    const safeTtftMs = normalizeAttemptInt(result.ttftMs, { nonNegative: true })
    const safeLatencyMs = normalizeAttemptInt(result.latencyMs, { nonNegative: true })
    const completedAt = new Date().toISOString()
    const errorCode = sanitizeErrorToken(result.errorCode, 128)
    const upstreamType = sanitizeErrorToken(result.upstreamType ?? result.errorDetails?.upstream_type, 128)
    const errorDetails = sanitizeErrorDetailsForLog(result.errorDetails, {
      status: safeUpstreamStatus,
      upstreamType,
    })
    const hopRequestId = correlationIdForLog(result.hopRequestId)
    const providerRunId = correlationIdForLog(result.providerRunId)
    const providerTurnId = correlationIdForLog(
      typeof result.providerTurnId === 'number' &&
        Number.isSafeInteger(result.providerTurnId) &&
        result.providerTurnId >= 0
        ? String(result.providerTurnId)
        : result.providerTurnId,
    )
    const providerAttemptId = normalizeProviderAttemptId(result.providerAttemptId)
    const providerRequestId = correlationIdForLog(result.providerRequestId)
    const cooldownUntil = normalizeCooldownUntilMs(result.cooldownUntil)
    const usageJson = result.usage != null ? JSON.stringify(result.usage) : null
    const errorDetailsJson = errorDetails ? JSON.stringify(errorDetails) : null
    const pgWriter = this._activePgLogWriter()
    if (pgWriter) {
      pgWriter.enqueueAttempt({
        request_id: requestId,
        attempt_no: safeAttemptNo,
        completed_at: completedAt,
        upstream_status: safeUpstreamStatus,
        error_scope: result.errorScope ?? null,
        action: result.action ?? null,
        cooldown_until: cooldownUntil,
        downstream_committed: result.downstreamCommitted ? 1 : 0,
        terminal_state: result.terminalState ?? null,
        usage_json: usageJson,
        ttft_ms: safeTtftMs,
        latency_ms: safeLatencyMs,
        error_code: errorCode,
        upstream_type: upstreamType,
        error_details_json: errorDetailsJson,
        hop_request_id: hopRequestId,
        provider_run_id: providerRunId,
        provider_turn_id: providerTurnId,
        provider_attempt_id: providerAttemptId,
        provider_request_id: providerRequestId,
      })
      return null
    }
    const write = () => {
      this._complete.run(
        completedAt,
        safeUpstreamStatus,
        result.errorScope ?? null,
        result.action ?? null,
        cooldownUntil,
        result.downstreamCommitted ? 1 : 0,
        result.terminalState ?? null,
        usageJson,
        safeTtftMs,
        safeLatencyMs,
        errorCode,
        upstreamType,
        errorDetailsJson,
        hopRequestId,
        providerRunId,
        providerTurnId,
        providerAttemptId,
        providerRequestId,
        requestId,
        safeAttemptNo,
      )
    }
    if (writeBehindArmed()) {
      enqueueWrite(write)
      return null
    }
    write()
    return this.list(requestId).find((item) => item.attempt_no === safeAttemptNo) || null
  }

  /** Single-shot attempt upsert (accepts snake_case or camelCase fields). */
  record(attempt = {}) {
    if (!attempt || typeof attempt !== 'object') return null
    const requestId = attempt.request_id ?? attempt.requestId
    const attemptNo = normalizeAttemptInt(attempt.attempt_no ?? attempt.attemptNo)
    if (!requestId || attemptNo == null) return null
    const safeUpstreamStatus = normalizeAttemptInt(attempt.upstream_status ?? attempt.upstreamStatus)
    const safeWaitMs = normalizeAttemptInt(attempt.wait_ms ?? attempt.waitMs, { nonNegative: true })
    const safeTtftMs = normalizeAttemptInt(attempt.ttft_ms ?? attempt.ttftMs, { nonNegative: true })
    const safeLatencyMs = normalizeAttemptInt(attempt.latency_ms ?? attempt.latencyMs, { nonNegative: true })
    const safeQueueWaitMs = normalizeAttemptInt(attempt.queue_wait_ms ?? attempt.queueWaitMs, { nonNegative: true })
    const safeSchedulingMs = normalizeAttemptInt(attempt.scheduling_ms ?? attempt.schedulingMs, { nonNegative: true })
    const rawSelectionNotes =
      attempt.selection_notes_json !== undefined
        ? attempt.selection_notes_json
        : (attempt.selection_notes ?? attempt.selectionNotes)
    const selectionNotesJson =
      typeof rawSelectionNotes === 'string'
        ? rawSelectionNotes || null
        : Array.isArray(rawSelectionNotes) && rawSelectionNotes.length > 0
          ? JSON.stringify(rawSelectionNotes)
          : null
    const startedAt = attempt.started_at ?? attempt.startedAt ?? new Date().toISOString()
    const completedAt = attempt.completed_at ?? attempt.completedAt ?? null
    const errorCode = sanitizeErrorToken(attempt.error_code ?? attempt.errorCode, 128)
    const rawErrDetails = attempt.error_details ?? attempt.errorDetails
    const upstreamType = sanitizeErrorToken(
      attempt.upstream_type ?? attempt.upstreamType ?? rawErrDetails?.upstream_type,
      128,
    )
    const errorDetails = sanitizeErrorDetailsForLog(rawErrDetails, {
      status: safeUpstreamStatus,
      upstreamType,
    })
    const hopRequestId = correlationIdForLog(attempt.hop_request_id ?? attempt.hopRequestId)
    const providerRunId = correlationIdForLog(attempt.provider_run_id ?? attempt.providerRunId)
    const rawTurnId = attempt.provider_turn_id ?? attempt.providerTurnId
    const providerTurnId = correlationIdForLog(
      typeof rawTurnId === 'number' && Number.isSafeInteger(rawTurnId) && rawTurnId >= 0
        ? String(rawTurnId)
        : rawTurnId,
    )
    const providerAttemptId = normalizeProviderAttemptId(attempt.provider_attempt_id ?? attempt.providerAttemptId)
    const providerRequestId = correlationIdForLog(attempt.provider_request_id ?? attempt.providerRequestId)
    const cooldownUntil = normalizeCooldownUntilMs(attempt.cooldown_until ?? attempt.cooldownUntil)
    const rawUsage = attempt.usage_json !== undefined ? attempt.usage_json : attempt.usage
    const usageJson = rawUsage == null ? null : typeof rawUsage === 'string' ? rawUsage : JSON.stringify(rawUsage)
    const errorDetailsJson =
      attempt.error_details_json !== undefined
        ? attempt.error_details_json
        : errorDetails
          ? JSON.stringify(errorDetails)
          : null

    const pgWriter = this._activePgLogWriter()
    if (pgWriter) {
      pgWriter.enqueueAttempt({
        request_id: requestId,
        attempt_no: attemptNo,
        vm_id: attempt.vm_id ?? attempt.vmId ?? null,
        account_id: attempt.account_id ?? attempt.accountId ?? null,
        model: attempt.model ?? null,
        selection_reason: attempt.selection_reason ?? attempt.selectionReason ?? null,
        selection_notes_json: selectionNotesJson,
        started_at: startedAt,
        completed_at: completedAt,
        upstream_status: safeUpstreamStatus,
        error_scope: attempt.error_scope ?? attempt.errorScope ?? null,
        action: attempt.action ?? null,
        cooldown_until: cooldownUntil,
        downstream_committed: (attempt.downstream_committed ?? attempt.downstreamCommitted) ? 1 : 0,
        terminal_state: attempt.terminal_state ?? attempt.terminalState ?? 'started',
        usage_json: usageJson,
        wait_ms: safeWaitMs,
        ttft_ms: safeTtftMs,
        latency_ms: safeLatencyMs,
        queue_wait_ms: safeQueueWaitMs,
        scheduling_ms: safeSchedulingMs,
        error_code: errorCode,
        upstream_type: upstreamType,
        error_details_json: errorDetailsJson,
        hop_request_id: hopRequestId,
        provider_run_id: providerRunId,
        provider_turn_id: providerTurnId,
        provider_attempt_id: providerAttemptId,
        provider_request_id: providerRequestId,
      })
      return null
    }

    const write = () => {
      this._insert.run(
        requestId,
        attemptNo,
        attempt.vm_id ?? attempt.vmId ?? null,
        attempt.account_id ?? attempt.accountId ?? null,
        attempt.model ?? null,
        attempt.selection_reason ?? attempt.selectionReason ?? null,
        startedAt,
        completedAt,
        safeUpstreamStatus,
        attempt.error_scope ?? attempt.errorScope ?? null,
        attempt.action ?? null,
        cooldownUntil,
        (attempt.downstream_committed ?? attempt.downstreamCommitted) ? 1 : 0,
        attempt.terminal_state ?? attempt.terminalState ?? 'started',
        usageJson,
        safeWaitMs,
        safeTtftMs,
        safeLatencyMs,
        safeQueueWaitMs,
        safeSchedulingMs,
        errorCode,
        upstreamType,
        errorDetailsJson,
        hopRequestId,
        providerRunId,
        providerTurnId,
        providerAttemptId,
        providerRequestId,
        selectionNotesJson,
      )
    }
    if (writeBehindArmed()) {
      enqueueWrite(write)
      return null
    }
    write()
    return this.list(requestId).find((item) => item.attempt_no === attemptNo) || null
  }

  list(requestId) {
    return this._list.all(requestId).map(rowToAttempt)
  }

  removeByRequestId(requestId) {
    if (!requestId) return 0
    const write = () => this._removeByRequestId.run(requestId).changes
    if (writeBehindArmed()) {
      enqueueWrite(write)
      return 0
    }
    return write()
  }

  cleanup(retainDays = 7) {
    archiveReferencedRefusalEvidence(this.db)
    const days = Math.max(1, Number(retainDays) || 7)
    const cutoff = new Date(Date.now() - days * 86400_000).toISOString()
    return this._removeOld.run(cutoff).changes
  }

  _resolvePgPool() {
    return resolveRepoPgPool(this.db, this._pgPool)
  }

  async listAsync(requestId) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.list(requestId)
    const { rows } = await pgPool.query('SELECT * FROM request_attempts WHERE request_id = $1 ORDER BY attempt_no', [
      requestId,
    ])
    return rows.map(rowToAttempt)
  }

  async removeByRequestIdAsync(requestId) {
    if (!requestId) return 0
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.removeByRequestId(requestId)
    const res = await pgPool.query('DELETE FROM request_attempts WHERE request_id = $1', [requestId])
    return Number(res.rowCount || 0)
  }

  async cleanupAsync(retainDays = 7) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.cleanup(retainDays)
    await archiveReferencedRefusalEvidencePgAsync(pgPool)
    const days = Math.max(1, Number(retainDays) || 7)
    const cutoff = new Date(Date.now() - days * 86400_000).toISOString()
    const res = await pgPool.query('DELETE FROM request_attempts WHERE started_at < $1', [cutoff])
    return Number(res.rowCount || 0)
  }
}
