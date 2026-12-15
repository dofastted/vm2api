/**
 * Dual-DB (SQLite + PostgreSQL) repository for notification delivery audit logs
 * (`notify_deliveries`) and persistent active incident state (`notify_incident_state`).
 *
 * Uses ANSI-compatible SQL (`?` placeholders translated automatically by `pg-sync-db`)
 * and performs time-bucket aggregation in JS so SQLite and PostgreSQL return identical
 * efficiency series and breakdowns.
 */
import { randomUUID } from 'node:crypto'
import { getDb } from '../database.mjs'
import { notifyPrimaryTablesMutated, resolveRepoPgPool } from '../pg/repo-helper.mjs'

export const NOTIFY_DECISIONS = Object.freeze([
  'sent',
  'suppressed_debounce',
  'suppressed_dedup',
  'suppressed_cooldown',
  'suppressed_quiet_hours',
  'merged',
  'skipped_healthy',
  'failed',
])

const SUPPRESSED_DECISIONS = new Set([
  'suppressed_debounce',
  'suppressed_dedup',
  'suppressed_cooldown',
  'suppressed_quiet_hours',
])

const REPORT_CATEGORIES = new Set(['daily', 'weekly', 'monthly'])

const RANGE_SPECS = Object.freeze({
  '24h': { hours: 24, bucketMs: 3600_000, bucketCount: 24, mode: 'hour' },
  '7d': { hours: 24 * 7, bucketMs: 86_400_000, bucketCount: 7, mode: 'day' },
  '30d': { hours: 24 * 30, bucketMs: 86_400_000, bucketCount: 30, mode: 'day' },
})

function safeStr(value, maxLen = 500) {
  if (value == null) return null
  const s = String(value)
  return s.length > maxLen ? s.slice(0, maxLen) : s
}

function parseJsonSafe(raw) {
  if (!raw) return null
  try {
    return JSON.parse(raw)
  } catch {
    return null
  }
}

function normalizeFiniteNumber(raw) {
  if (raw == null || raw === '') return null
  const n = Number(raw)
  return Number.isFinite(n) ? n : null
}

function mapIncidentRow(row) {
  if (!row) return null
  return {
    fingerprint: row.fingerprint,
    event_type: row.event_type,
    severity: row.severity,
    platform: row.platform || 'all',
    state: row.state,
    first_seen_at: row.first_seen_at,
    last_seen_at: row.last_seen_at,
    last_sent_at: row.last_sent_at || null,
    last_sent_value: normalizeFiniteNumber(row.last_sent_value),
    sent_count: Number(row.sent_count || 0),
    resolved_at: row.resolved_at || null,
    meta: parseJsonSafe(row.meta_json),
  }
}

function mapDeliveryRow(row) {
  if (!row) return null
  return {
    id: row.id,
    created_at: row.created_at,
    category: row.category,
    event_type: row.event_type,
    severity: row.severity,
    platform: row.platform || 'all',
    fingerprint: row.fingerprint,
    decision: row.decision,
    channel: row.channel,
    merged_count: Number(row.merged_count || 1),
    reason: row.reason || null,
    title: row.title || null,
    payload_preview: row.payload_preview || null,
    latency_ms: row.latency_ms == null ? null : Number(row.latency_ms),
    error_message: row.error_message || null,
  }
}

function formatBucketLabel(ms, mode) {
  const d = new Date(ms)
  const mm = String(d.getUTCMonth() + 1).padStart(2, '0')
  const dd = String(d.getUTCDate()).padStart(2, '0')
  if (mode === 'hour') {
    const hh = String(d.getUTCHours()).padStart(2, '0')
    return `${hh}:00`
  }
  return `${mm}-${dd}`
}

export function computeEfficiencyKpi(rows = [], activeIncidentsCount = 0) {
  let sent = 0
  let failed = 0
  let suppressedDebounce = 0
  let suppressedDedup = 0
  let suppressedCooldown = 0
  let suppressedQuietHours = 0
  let merged = 0
  let skippedHealthy = 0
  let sentHighValue = 0
  let incidentEvaluated = 0

  for (const row of rows) {
    const d = row.decision
    if (row.category === 'incident') incidentEvaluated += 1
    switch (d) {
      case 'sent':
        sent += 1
        if (
          row.severity === 'p0' ||
          row.severity === 'p1' ||
          REPORT_CATEGORIES.has(row.category) ||
          row.category === 'recovery'
        ) {
          sentHighValue += 1
        }
        break
      case 'failed':
        failed += 1
        break
      case 'suppressed_debounce':
        suppressedDebounce += 1
        break
      case 'suppressed_dedup':
        suppressedDedup += 1
        break
      case 'suppressed_cooldown':
        suppressedCooldown += 1
        break
      case 'suppressed_quiet_hours':
        suppressedQuietHours += 1
        break
      case 'merged':
        merged += 1
        break
      case 'skipped_healthy':
        skippedHealthy += 1
        break
      default:
        break
    }
  }

  const suppressed = suppressedDebounce + suppressedDedup + suppressedCooldown + suppressedQuietHours
  const noiseReduced = suppressed + merged + skippedHealthy
  const totalEvaluated = sent + failed + noiseReduced
  const attemptedDeliveries = sent + failed
  const noiseReductionRate = totalEvaluated > 0 ? noiseReduced / totalEvaluated : 0
  const deliverySuccessRate = attemptedDeliveries > 0 ? sent / attemptedDeliveries : 1
  const effectiveSignalRate = attemptedDeliveries > 0 ? sentHighValue / attemptedDeliveries : 0
  const debounceSuppressionRate = incidentEvaluated > 0 ? suppressedDebounce / incidentEvaluated : 0

  return {
    total_evaluated: totalEvaluated,
    sent,
    failed,
    suppressed,
    suppressed_debounce: suppressedDebounce,
    suppressed_dedup: suppressedDedup,
    suppressed_cooldown: suppressedCooldown,
    suppressed_quiet_hours: suppressedQuietHours,
    merged,
    skipped_healthy: skippedHealthy,
    noise_reduced: noiseReduced,
    noise_reduction_rate: Number(noiseReductionRate.toFixed(4)),
    delivery_success_rate: Number(deliverySuccessRate.toFixed(4)),
    effective_signal_rate: Number(effectiveSignalRate.toFixed(4)),
    debounce_suppression_rate: Number(debounceSuppressionRate.toFixed(4)),
    active_incidents: Number(activeIncidentsCount || 0),
  }
}

function buildEfficiencyResult({ normRange, spec, startMs, startIso, endIso, rows, activeIncidents }) {
  const kpi = computeEfficiencyKpi(rows, activeIncidents.length)

  const buckets = Array.from({ length: spec.bucketCount }, (_, idx) => {
    const bucketMs = startMs + idx * spec.bucketMs
    return {
      bucket: new Date(bucketMs).toISOString(),
      label: formatBucketLabel(bucketMs, spec.mode),
      sent: 0,
      suppressed: 0,
      merged: 0,
      skipped_healthy: 0,
      failed: 0,
    }
  })

  const decisionCounts = new Map(NOTIFY_DECISIONS.map((d) => [d, 0]))
  const eventMap = new Map()
  const platformMap = new Map()

  for (const row of rows) {
    const ts = Date.parse(row.created_at)
    if (Number.isFinite(ts)) {
      const idx = Math.floor((ts - startMs) / spec.bucketMs)
      if (idx >= 0 && idx < buckets.length) {
        const b = buckets[idx]
        if (row.decision === 'sent') b.sent += 1
        else if (row.decision === 'failed') b.failed += 1
        else if (row.decision === 'merged') b.merged += 1
        else if (row.decision === 'skipped_healthy') b.skipped_healthy += 1
        else if (SUPPRESSED_DECISIONS.has(row.decision)) b.suppressed += 1
      }
    }

    decisionCounts.set(row.decision, (decisionCounts.get(row.decision) || 0) + 1)

    const evKey = row.event_type || 'unknown'
    const ev = eventMap.get(evKey) || { event_type: evKey, sent: 0, suppressed: 0, merged: 0, failed: 0, total: 0 }
    ev.total += 1
    if (row.decision === 'sent') ev.sent += 1
    else if (row.decision === 'failed') ev.failed += 1
    else if (row.decision === 'merged') ev.merged += 1
    else ev.suppressed += 1
    eventMap.set(evKey, ev)

    const pKey = row.platform || 'all'
    const pf = platformMap.get(pKey) || { platform: pKey, sent: 0, suppressed: 0, failed: 0, total: 0 }
    pf.total += 1
    if (row.decision === 'sent') pf.sent += 1
    else if (row.decision === 'failed') pf.failed += 1
    else pf.suppressed += 1
    platformMap.set(pKey, pf)
  }

  const total = Math.max(1, kpi.total_evaluated)
  const byDecision = NOTIFY_DECISIONS.map((decision) => {
    const count = decisionCounts.get(decision) || 0
    return { decision, count, pct: Number((count / total).toFixed(4)) }
  })

  const byEventType = [...eventMap.values()].sort((a, b) => b.total - a.total).slice(0, 12)
  const byPlatform = [...platformMap.values()].sort((a, b) => b.total - a.total)

  return {
    range: normRange,
    window_start: startIso,
    window_end: endIso,
    kpi,
    series: buckets,
    by_decision: byDecision,
    by_event_type: byEventType,
    by_platform: byPlatform,
    active_incidents: activeIncidents,
  }
}

export class NotifyAuditRepo {
  constructor(db = null, { pgPool = null } = {}) {
    this._db = db
    this._pgPool = pgPool
  }

  _conn() {
    return this._db || getDb()
  }

  recordDelivery(entry = {}) {
    const db = this._conn()
    const id = entry.id || randomUUID()
    const createdAt = entry.created_at || new Date().toISOString()
    const row = {
      id,
      created_at: createdAt,
      category: String(entry.category || 'incident').slice(0, 40),
      event_type: String(entry.event_type || 'unknown').slice(0, 80),
      severity: String(entry.severity || 'info').slice(0, 16),
      platform: String(entry.platform || 'all').slice(0, 32),
      fingerprint: String(entry.fingerprint || entry.event_type || 'default').slice(0, 160),
      decision: String(entry.decision || 'sent').slice(0, 40),
      channel: String(entry.channel || 'all').slice(0, 32),
      merged_count: Math.max(1, Number(entry.merged_count || 1) || 1),
      reason: safeStr(entry.reason, 400),
      title: safeStr(entry.title, 240),
      payload_preview: safeStr(entry.payload_preview, 2000),
      latency_ms: entry.latency_ms == null ? null : Math.max(0, Math.round(Number(entry.latency_ms) || 0)),
      error_message: safeStr(entry.error_message, 400),
    }
    db.prepare(
      `INSERT INTO notify_deliveries (
        id, created_at, category, event_type, severity, platform, fingerprint,
        decision, channel, merged_count, reason, title, payload_preview, latency_ms, error_message
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
    ).run(
      row.id,
      row.created_at,
      row.category,
      row.event_type,
      row.severity,
      row.platform,
      row.fingerprint,
      row.decision,
      row.channel,
      row.merged_count,
      row.reason,
      row.title,
      row.payload_preview,
      row.latency_ms,
      row.error_message,
    )
    return row
  }

  pruneDeliveries({ retentionDays = 30, now = Date.now() } = {}) {
    const days = Math.max(1, Math.min(365, Math.round(Number(retentionDays) || 30)))
    const cutoffIso = new Date(now - days * 86_400_000).toISOString()
    const db = this._conn()
    const info = db.prepare(`DELETE FROM notify_deliveries WHERE created_at < ?`).run(cutoffIso)
    return { deleted: Number(info?.changes || 0), cutoff: cutoffIso }
  }

  getIncidentState(fingerprint) {
    const fp = fingerprint == null ? '' : String(fingerprint).trim()
    if (!fp) return null
    const db = this._conn()
    const row = db
      .prepare(
        `SELECT fingerprint, event_type, severity, platform, state, first_seen_at, last_seen_at,
                last_sent_at, last_sent_value, sent_count, resolved_at, meta_json
         FROM notify_incident_state
         WHERE fingerprint = ?`,
      )
      .get(fp)
    return mapIncidentRow(row)
  }

  listIncidentStates({ state = null } = {}) {
    const db = this._conn()
    const rows = state
      ? db
          .prepare(
            `SELECT fingerprint, event_type, severity, platform, state, first_seen_at, last_seen_at,
                    last_sent_at, last_sent_value, sent_count, resolved_at, meta_json
             FROM notify_incident_state
             WHERE state = ?
             ORDER BY last_seen_at DESC`,
          )
          .all(String(state))
      : db
          .prepare(
            `SELECT fingerprint, event_type, severity, platform, state, first_seen_at, last_seen_at,
                    last_sent_at, last_sent_value, sent_count, resolved_at, meta_json
             FROM notify_incident_state
             ORDER BY last_seen_at DESC`,
          )
          .all()
    return rows.map(mapIncidentRow)
  }

  listActiveIncidents() {
    return this.listIncidentStates({ state: 'firing' })
  }

  upsertIncidentState(state = {}) {
    const fingerprint = state?.fingerprint == null ? '' : String(state.fingerprint).trim()
    if (!fingerprint) return null
    const db = this._conn()
    const nowIso = new Date().toISOString()
    const explicitFirstSeenAt = state.first_seen_at ? String(state.first_seen_at) : null
    const metaJson =
      state.meta == null ? (typeof state.meta_json === 'string' ? state.meta_json : null) : JSON.stringify(state.meta)
    db.prepare(
      `INSERT INTO notify_incident_state (
        fingerprint, event_type, severity, platform, state, first_seen_at, last_seen_at,
        last_sent_at, last_sent_value, sent_count, resolved_at, meta_json
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
      ON CONFLICT (fingerprint) DO UPDATE SET
        event_type = excluded.event_type,
        severity = excluded.severity,
        platform = excluded.platform,
        state = excluded.state,
        first_seen_at = COALESCE(?, notify_incident_state.first_seen_at),
        last_seen_at = excluded.last_seen_at,
        last_sent_at = excluded.last_sent_at,
        last_sent_value = excluded.last_sent_value,
        sent_count = excluded.sent_count,
        resolved_at = excluded.resolved_at,
        meta_json = excluded.meta_json`,
    ).run(
      fingerprint,
      String(state.event_type || 'unknown'),
      String(state.severity || 'p1'),
      String(state.platform || 'all'),
      String(state.state || 'pending_debounce'),
      explicitFirstSeenAt || nowIso,
      state.last_seen_at || nowIso,
      state.last_sent_at || null,
      normalizeFiniteNumber(state.last_sent_value),
      Math.max(0, Math.round(Number(state.sent_count || 0) || 0)),
      state.resolved_at || null,
      metaJson,
      explicitFirstSeenAt,
    )
    return this.getIncidentState(fingerprint)
  }

  deleteIncidentState(fingerprint) {
    const fp = fingerprint == null ? '' : String(fingerprint).trim()
    if (!fp) return false
    const db = this._conn()
    const info = db.prepare(`DELETE FROM notify_incident_state WHERE fingerprint = ?`).run(fp)
    return Number(info?.changes || 0) > 0
  }

  listDeliveries({ decision = '', category = '', channel = '', limit = 50, cursor = '' } = {}) {
    const db = this._conn()
    const safeLimit = Math.max(1, Math.min(200, Math.round(Number(limit) || 50)))
    const clauses = []
    const params = []

    const dec = String(decision || '').trim()
    if (dec) {
      if (dec === 'suppressed') {
        clauses.push(
          `decision IN ('suppressed_debounce', 'suppressed_dedup', 'suppressed_cooldown', 'suppressed_quiet_hours')`,
        )
      } else {
        clauses.push(`decision = ?`)
        params.push(dec)
      }
    }

    const cat = String(category || '').trim()
    if (cat) {
      clauses.push(`category = ?`)
      params.push(cat)
    }

    const ch = String(channel || '').trim()
    if (ch) {
      clauses.push(`channel = ?`)
      params.push(ch)
    }

    const cur = String(cursor || '').trim()
    if (cur) {
      const sepIdx = cur.indexOf('|')
      if (sepIdx > 0) {
        const curTs = cur.slice(0, sepIdx)
        const curId = cur.slice(sepIdx + 1)
        clauses.push(`(created_at < ? OR (created_at = ? AND id < ?))`)
        params.push(curTs, curTs, curId)
      } else {
        clauses.push(`created_at < ?`)
        params.push(cur)
      }
    }

    const where = clauses.length ? `WHERE ${clauses.join(' AND ')}` : ''
    const rows = db
      .prepare(
        `SELECT id, created_at, category, event_type, severity, platform, fingerprint,
                decision, channel, merged_count, reason, title, payload_preview, latency_ms, error_message
         FROM notify_deliveries
         ${where}
         ORDER BY created_at DESC, id DESC
         LIMIT ?`,
      )
      .all(...params, safeLimit + 1)

    const hasMore = rows.length > safeLimit
    const slice = hasMore ? rows.slice(0, safeLimit) : rows
    const items = slice.map(mapDeliveryRow)
    const lastItem = hasMore && items.length ? items[items.length - 1] : null
    const nextCursor = lastItem ? `${lastItem.created_at}|${lastItem.id}` : null
    return { items, next_cursor: nextCursor, has_more: hasMore }
  }

  getSummary({ range = '24h', now = Date.now() } = {}) {
    const spec = RANGE_SPECS[range] || RANGE_SPECS['24h']
    const startIso = new Date(now - spec.hours * 3600_000).toISOString()
    const db = this._conn()
    const rows = db
      .prepare(
        `SELECT category, severity, decision
         FROM notify_deliveries
         WHERE created_at >= ?`,
      )
      .all(startIso)
    const activeRow = db.prepare(`SELECT COUNT(*) AS cnt FROM notify_incident_state WHERE state = 'firing'`).get()
    return computeEfficiencyKpi(rows, Number(activeRow?.cnt || 0))
  }

  getEfficiency({ range = '24h', now = Date.now() } = {}) {
    const normRange = Object.hasOwn(RANGE_SPECS, range) ? range : '24h'
    const spec = RANGE_SPECS[normRange]
    const endAligned = Math.floor(now / spec.bucketMs) * spec.bucketMs + spec.bucketMs
    const startMs = endAligned - spec.bucketCount * spec.bucketMs
    const startIso = new Date(startMs).toISOString()
    const endIso = new Date(now).toISOString()

    const db = this._conn()
    const rows = db
      .prepare(
        `SELECT created_at, category, event_type, severity, platform, decision, merged_count
         FROM notify_deliveries
         WHERE created_at >= ?
         ORDER BY created_at ASC`,
      )
      .all(startIso)

    const activeIncidents = this.listActiveIncidents()
    return buildEfficiencyResult({ normRange, spec, startMs, startIso, endIso, rows, activeIncidents })
  }

  _resolvePgPool() {
    return resolveRepoPgPool(this._conn(), this._pgPool)
  }

  async recordDeliveryAsync(entry = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.recordDelivery(entry)
    const id = entry.id || randomUUID()
    const createdAt = entry.created_at || new Date().toISOString()
    const row = {
      id,
      created_at: createdAt,
      category: String(entry.category || 'incident').slice(0, 40),
      event_type: String(entry.event_type || 'unknown').slice(0, 80),
      severity: String(entry.severity || 'info').slice(0, 16),
      platform: String(entry.platform || 'all').slice(0, 32),
      fingerprint: String(entry.fingerprint || entry.event_type || 'default').slice(0, 160),
      decision: String(entry.decision || 'sent').slice(0, 40),
      channel: String(entry.channel || 'all').slice(0, 32),
      merged_count: Math.max(1, Number(entry.merged_count || 1) || 1),
      reason: safeStr(entry.reason, 400),
      title: safeStr(entry.title, 240),
      payload_preview: safeStr(entry.payload_preview, 2000),
      latency_ms: entry.latency_ms == null ? null : Math.max(0, Math.round(Number(entry.latency_ms) || 0)),
      error_message: safeStr(entry.error_message, 400),
    }
    await pgPool.query(
      `INSERT INTO notify_deliveries (
        id, created_at, category, event_type, severity, platform, fingerprint,
        decision, channel, merged_count, reason, title, payload_preview, latency_ms, error_message
      ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)`,
      [
        row.id,
        row.created_at,
        row.category,
        row.event_type,
        row.severity,
        row.platform,
        row.fingerprint,
        row.decision,
        row.channel,
        row.merged_count,
        row.reason,
        row.title,
        row.payload_preview,
        row.latency_ms,
        row.error_message,
      ],
    )
    notifyPrimaryTablesMutated(this._conn(), ['notify_deliveries'])
    return row
  }

  async pruneDeliveriesAsync({ retentionDays = 30, now = Date.now() } = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.pruneDeliveries({ retentionDays, now })
    const days = Math.max(1, Math.min(365, Math.round(Number(retentionDays) || 30)))
    const cutoffIso = new Date(now - days * 86_400_000).toISOString()
    const res = await pgPool.query('DELETE FROM notify_deliveries WHERE created_at < $1', [cutoffIso])
    const deleted = Number(res.rowCount || 0)
    if (deleted > 0) notifyPrimaryTablesMutated(this._conn(), ['notify_deliveries'])
    return { deleted, cutoff: cutoffIso }
  }

  async getIncidentStateAsync(fingerprint) {
    const fp = fingerprint == null ? '' : String(fingerprint).trim()
    if (!fp) return null
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.getIncidentState(fp)
    const { rows } = await pgPool.query(
      `SELECT fingerprint, event_type, severity, platform, state, first_seen_at, last_seen_at,
              last_sent_at, last_sent_value, sent_count, resolved_at, meta_json
       FROM notify_incident_state
       WHERE fingerprint = $1`,
      [fp],
    )
    return mapIncidentRow(rows[0])
  }

  async listIncidentStatesAsync({ state = null } = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.listIncidentStates({ state })
    const { rows } = state
      ? await pgPool.query(
          `SELECT fingerprint, event_type, severity, platform, state, first_seen_at, last_seen_at,
                  last_sent_at, last_sent_value, sent_count, resolved_at, meta_json
           FROM notify_incident_state
           WHERE state = $1
           ORDER BY last_seen_at DESC`,
          [String(state)],
        )
      : await pgPool.query(
          `SELECT fingerprint, event_type, severity, platform, state, first_seen_at, last_seen_at,
                  last_sent_at, last_sent_value, sent_count, resolved_at, meta_json
           FROM notify_incident_state
           ORDER BY last_seen_at DESC`,
        )
    return rows.map(mapIncidentRow)
  }

  async listActiveIncidentsAsync() {
    return this.listIncidentStatesAsync({ state: 'firing' })
  }

  async upsertIncidentStateAsync(state = {}) {
    const fingerprint = state?.fingerprint == null ? '' : String(state.fingerprint).trim()
    if (!fingerprint) return null
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.upsertIncidentState(state)
    const nowIso = new Date().toISOString()
    const explicitFirstSeenAt = state.first_seen_at ? String(state.first_seen_at) : null
    const metaJson =
      state.meta == null ? (typeof state.meta_json === 'string' ? state.meta_json : null) : JSON.stringify(state.meta)
    const { rows } = await pgPool.query(
      `INSERT INTO notify_incident_state (
        fingerprint, event_type, severity, platform, state, first_seen_at, last_seen_at,
        last_sent_at, last_sent_value, sent_count, resolved_at, meta_json
      ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
      ON CONFLICT (fingerprint) DO UPDATE SET
        event_type = excluded.event_type,
        severity = excluded.severity,
        platform = excluded.platform,
        state = excluded.state,
        first_seen_at = COALESCE($13, notify_incident_state.first_seen_at),
        last_seen_at = excluded.last_seen_at,
        last_sent_at = excluded.last_sent_at,
        last_sent_value = excluded.last_sent_value,
        sent_count = excluded.sent_count,
        resolved_at = excluded.resolved_at,
        meta_json = excluded.meta_json
      RETURNING fingerprint, event_type, severity, platform, state, first_seen_at, last_seen_at,
                last_sent_at, last_sent_value, sent_count, resolved_at, meta_json`,
      [
        fingerprint,
        String(state.event_type || 'unknown'),
        String(state.severity || 'p1'),
        String(state.platform || 'all'),
        String(state.state || 'pending_debounce'),
        explicitFirstSeenAt || nowIso,
        state.last_seen_at || nowIso,
        state.last_sent_at || null,
        normalizeFiniteNumber(state.last_sent_value),
        Math.max(0, Math.round(Number(state.sent_count || 0) || 0)),
        state.resolved_at || null,
        metaJson,
        explicitFirstSeenAt,
      ],
    )
    notifyPrimaryTablesMutated(this._conn(), ['notify_incident_state'])
    return mapIncidentRow(rows[0])
  }

  async deleteIncidentStateAsync(fingerprint) {
    const fp = fingerprint == null ? '' : String(fingerprint).trim()
    if (!fp) return false
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.deleteIncidentState(fp)
    const res = await pgPool.query('DELETE FROM notify_incident_state WHERE fingerprint = $1', [fp])
    const removed = Number(res.rowCount || 0) > 0
    if (removed) notifyPrimaryTablesMutated(this._conn(), ['notify_incident_state'])
    return removed
  }

  async listDeliveriesAsync({ decision = '', category = '', channel = '', limit = 50, cursor = '' } = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.listDeliveries({ decision, category, channel, limit, cursor })
    const safeLimit = Math.max(1, Math.min(200, Math.round(Number(limit) || 50)))
    const clauses = []
    const params = []

    const dec = String(decision || '').trim()
    if (dec) {
      if (dec === 'suppressed') {
        clauses.push(
          `decision IN ('suppressed_debounce', 'suppressed_dedup', 'suppressed_cooldown', 'suppressed_quiet_hours')`,
        )
      } else {
        params.push(dec)
        clauses.push(`decision = $${params.length}`)
      }
    }

    const cat = String(category || '').trim()
    if (cat) {
      params.push(cat)
      clauses.push(`category = $${params.length}`)
    }

    const ch = String(channel || '').trim()
    if (ch) {
      params.push(ch)
      clauses.push(`channel = $${params.length}`)
    }

    const cur = String(cursor || '').trim()
    if (cur) {
      const sepIdx = cur.indexOf('|')
      if (sepIdx > 0) {
        const curTs = cur.slice(0, sepIdx)
        const curId = cur.slice(sepIdx + 1)
        params.push(curTs)
        const tsIdx = params.length
        params.push(curId)
        const idIdx = params.length
        clauses.push(`(created_at < $${tsIdx} OR (created_at = $${tsIdx} AND id < $${idIdx}))`)
      } else {
        params.push(cur)
        clauses.push(`created_at < $${params.length}`)
      }
    }

    const where = clauses.length ? `WHERE ${clauses.join(' AND ')}` : ''
    params.push(safeLimit + 1)
    const { rows } = await pgPool.query(
      `SELECT id, created_at, category, event_type, severity, platform, fingerprint,
              decision, channel, merged_count, reason, title, payload_preview, latency_ms, error_message
       FROM notify_deliveries
       ${where}
       ORDER BY created_at DESC, id DESC
       LIMIT $${params.length}`,
      params,
    )

    const hasMore = rows.length > safeLimit
    const slice = hasMore ? rows.slice(0, safeLimit) : rows
    const items = slice.map(mapDeliveryRow)
    const lastItem = hasMore && items.length ? items[items.length - 1] : null
    const nextCursor = lastItem ? `${lastItem.created_at}|${lastItem.id}` : null
    return { items, next_cursor: nextCursor, has_more: hasMore }
  }

  async getSummaryAsync({ range = '24h', now = Date.now() } = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.getSummary({ range, now })
    const spec = RANGE_SPECS[range] || RANGE_SPECS['24h']
    const startIso = new Date(now - spec.hours * 3600_000).toISOString()
    const [delivRes, activeRes] = await Promise.all([
      pgPool.query(
        `SELECT category, severity, decision
         FROM notify_deliveries
         WHERE created_at >= $1`,
        [startIso],
      ),
      pgPool.query(`SELECT COUNT(*) AS cnt FROM notify_incident_state WHERE state = 'firing'`),
    ])
    return computeEfficiencyKpi(delivRes.rows, Number(activeRes.rows[0]?.cnt || 0))
  }

  async getEfficiencyAsync({ range = '24h', now = Date.now() } = {}) {
    const pgPool = this._resolvePgPool()
    if (!pgPool) return this.getEfficiency({ range, now })
    const normRange = Object.hasOwn(RANGE_SPECS, range) ? range : '24h'
    const spec = RANGE_SPECS[normRange]
    const endAligned = Math.floor(now / spec.bucketMs) * spec.bucketMs + spec.bucketMs
    const startMs = endAligned - spec.bucketCount * spec.bucketMs
    const startIso = new Date(startMs).toISOString()
    const endIso = new Date(now).toISOString()

    const [delivRes, activeIncidents] = await Promise.all([
      pgPool.query(
        `SELECT created_at, category, event_type, severity, platform, decision, merged_count
         FROM notify_deliveries
         WHERE created_at >= $1
         ORDER BY created_at ASC`,
        [startIso],
      ),
      this.listActiveIncidentsAsync(),
    ])
    return buildEfficiencyResult({
      normRange,
      spec,
      startMs,
      startIso,
      endIso,
      rows: delivRes.rows,
      activeIncidents,
    })
  }
}
