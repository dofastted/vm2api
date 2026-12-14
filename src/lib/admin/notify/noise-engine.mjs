/**
 * 7-stage anti-noise engine for operational notifications.
 *
 * Stages:
 * 1. Debounce (`suppressed_debounce`) — requires persistence >= debounce_sec
 * 2. Fingerprint Dedup (`suppressed_dedup`) — suppresses steady-state duplicates
 * 3. Cooldown & Escalation (`suppressed_cooldown`) — allows re-alert on severity
 *    jump (P1->P0) or >= escalation_multiplier worsening
 * 4. Quiet Hours / DND (`suppressed_quiet_hours`) — suppresses P1/P2 during DND;
 *    P0 bypasses when `allow_p0` is true
 * 5. Batch Coalescing (`merged`) — merges simultaneous firing alerts into 1 card
 * 6. Paired Recovery (`recovery`) — only emits recovery for fingerprints with
 *    `sent_count > 0` (never "recovered without ever alerting")
 * 7. Healthy / Unchanged Skip (`skipped_healthy`) — records skipped healthy runs
 */

const SEVERITY_RANK = Object.freeze({
  info: 0,
  p2: 1,
  p1: 2,
  p0: 3,
})

function parseClockMinutes(hhmm) {
  const m = /^(\d{1,2}):(\d{2})$/.exec(String(hhmm || '').trim())
  if (!m) return null
  const h = Number(m[1])
  const min = Number(m[2])
  if (h < 0 || h > 23 || min < 0 || min > 59) return null
  return h * 60 + min
}

function minutesOfDayInTz(nowMs, timeZone = 'Asia/Shanghai') {
  try {
    const parts = new Intl.DateTimeFormat('en-GB', {
      timeZone,
      hour12: false,
      hour: '2-digit',
      minute: '2-digit',
    }).formatToParts(new Date(nowMs))
    const h = Number(parts.find((p) => p.type === 'hour')?.value || 0) % 24
    const m = Number(parts.find((p) => p.type === 'minute')?.value || 0)
    return h * 60 + m
  } catch {
    const d = new Date(nowMs)
    return d.getUTCHours() * 60 + d.getUTCMinutes()
  }
}

export function isWithinQuietHours(nowMs, quietHours = {}, timeZone = 'Asia/Shanghai') {
  if (!quietHours?.enabled) return false
  const start = parseClockMinutes(quietHours.start)
  const end = parseClockMinutes(quietHours.end)
  if (start == null || end == null || start === end) return false
  const cur = minutesOfDayInTz(nowMs, timeZone)
  if (start < end) return cur >= start && cur < end
  // Overnight window, e.g., 23:00 -> 07:00
  return cur >= start || cur < end
}

class InMemoryStateStore {
  constructor() {
    this.states = new Map()
    this.deliveries = []
  }

  getIncidentState(fp) {
    return this.states.get(fp) || null
  }

  listIncidentStates({ state = null } = {}) {
    const all = [...this.states.values()]
    return state ? all.filter((r) => r.state === state) : all
  }

  upsertIncidentState(row) {
    const copy = { ...row }
    this.states.set(row.fingerprint, copy)
    return copy
  }

  recordDelivery(entry) {
    const row = {
      id: entry.id || `mem-${this.deliveries.length + 1}`,
      created_at: entry.created_at || new Date().toISOString(),
      ...entry,
    }
    this.deliveries.push(row)
    return row
  }
}

export function createNoiseEngine({ repo = null } = {}) {
  const store = repo || new InMemoryStateStore()

  const safeRecord = (entry) => {
    try {
      return store.recordDelivery(entry)
    } catch {
      return null
    }
  }

  const safeUpsert = (state) => {
    try {
      return store.upsertIncidentState(state)
    } catch {
      return state
    }
  }

  const safeListAll = () => {
    try {
      return store.listIncidentStates()
    } catch {
      return []
    }
  }

  const safeGet = (fp) => {
    try {
      return store.getIncidentState(fp)
    } catch {
      return null
    }
  }

  /**
   * Evaluate a batch of active anomaly signals against the 7-stage pipeline.
   * Returns:
   * - `sendBatches`: array of `{ events, mergedCount, severity }` to dispatch
   * - `recoveries`: array of paired recovery events to dispatch
   * - `decisions`: array of audit entries recorded in this evaluation
   */
  function evaluate(signals = [], { cfg = {}, now = Date.now(), unavailableEventTypes = [] } = {}) {
    const nowIso = new Date(now).toISOString()
    const antiNoise = cfg?.anti_noise || {}
    const defaultDebounceSec = Number(antiNoise.debounce_sec ?? 120)
    const defaultCooldownSec = Number(cfg?.cooldown_sec ?? 300)
    const escalationMultiplier = Math.max(1.1, Number(antiNoise.escalation_multiplier ?? 1.5))
    const aggregateEnabled = Number(antiNoise.aggregate_window_sec ?? 30) > 0
    const tz = cfg?.timezone || 'Asia/Shanghai'
    const inQuietHours = isWithinQuietHours(now, antiNoise.quiet_hours, tz)
    const allowP0InQuiet = antiNoise.quiet_hours?.allow_p0 !== false

    const decisions = []
    const readyToSend = []
    const seenFingerprints = new Set()

    for (const rawSig of signals || []) {
      if (!rawSig?.fingerprint) continue
      const sig = {
        fingerprint: String(rawSig.fingerprint),
        event_type: String(rawSig.event_type || 'incident'),
        severity: String(rawSig.severity || 'p1'),
        platform: String(rawSig.platform || 'all'),
        title: String(rawSig.title || rawSig.event_type || '运行异常'),
        value: rawSig.value == null ? null : Number(rawSig.value),
        debounce_sec:
          rawSig.debounce_sec != null
            ? Math.max(0, Number(rawSig.debounce_sec))
            : rawSig.severity === 'p0'
              ? 0
              : Math.max(0, defaultDebounceSec),
        cooldown_sec:
          rawSig.cooldown_sec != null ? Math.max(30, Number(rawSig.cooldown_sec)) : Math.max(30, defaultCooldownSec),
        escalation_delta: rawSig.escalation_delta == null ? null : Number(rawSig.escalation_delta),
        repeat_on_cooldown: rawSig.repeat_on_cooldown === true,
        supports_recovery: rawSig.supports_recovery !== false,
        details: rawSig.details || [],
        metrics: rawSig.metrics || null,
        reason: rawSig.reason || null,
        issue_accounts: Array.isArray(rawSig.issue_accounts) ? rawSig.issue_accounts : null,
      }

      if (seenFingerprints.has(sig.fingerprint)) continue
      seenFingerprints.add(sig.fingerprint)

      const existing = safeGet(sig.fingerprint)
      const isActive = existing && (existing.state === 'pending_debounce' || existing.state === 'firing')

      // Stage 1: Debounce
      if (!isActive) {
        if (sig.debounce_sec > 0) {
          safeUpsert({
            fingerprint: sig.fingerprint,
            event_type: sig.event_type,
            severity: sig.severity,
            platform: sig.platform,
            state: 'pending_debounce',
            first_seen_at: nowIso,
            last_seen_at: nowIso,
            last_sent_at: null,
            last_sent_value: null,
            sent_count: 0,
            resolved_at: null,
            meta: { title: sig.title, supports_recovery: sig.supports_recovery },
          })
          const rec = safeRecord({
            created_at: nowIso,
            category: 'incident',
            event_type: sig.event_type,
            severity: sig.severity,
            platform: sig.platform,
            fingerprint: sig.fingerprint,
            decision: 'suppressed_debounce',
            channel: 'all',
            reason: `等待防抖持续 ${sig.debounce_sec}s`,
            title: sig.title,
          })
          if (rec) decisions.push(rec)
          continue
        }
      } else if (existing.state === 'pending_debounce') {
        const firstSeenMs = Date.parse(existing.first_seen_at)
        const elapsedMs = Number.isFinite(firstSeenMs) ? now - firstSeenMs : 0
        if (elapsedMs < sig.debounce_sec * 1000) {
          safeUpsert({
            ...existing,
            severity: sig.severity,
            last_seen_at: nowIso,
            meta: { ...(existing.meta || {}), title: sig.title, supports_recovery: sig.supports_recovery },
          })
          const rec = safeRecord({
            created_at: nowIso,
            category: 'incident',
            event_type: sig.event_type,
            severity: sig.severity,
            platform: sig.platform,
            fingerprint: sig.fingerprint,
            decision: 'suppressed_debounce',
            channel: 'all',
            reason: `防抖观察中（已持续 ${Math.round(elapsedMs / 1000)}s / ${sig.debounce_sec}s）`,
            title: sig.title,
          })
          if (rec) decisions.push(rec)
          continue
        }
      } else if (existing.state === 'firing' && Number(existing.sent_count || 0) > 0) {
        // Stage 2 & 3: Fingerprint Dedup + Cooldown & Escalation (only after at least 1 delivery;
        // incidents held back solely by quiet_hours have sent_count === 0 and must fire once DND ends)
        const prevRank = SEVERITY_RANK[existing.severity] ?? 1
        const nextRank = SEVERITY_RANK[sig.severity] ?? 1
        const severityEscalated = nextRank > prevRank

        const prevVal = existing.last_sent_value
        const valueEscalated =
          sig.value != null &&
          prevVal != null &&
          ((prevVal > 0 && sig.value >= prevVal * escalationMultiplier) ||
            (sig.escalation_delta != null && sig.value >= prevVal + sig.escalation_delta))

        const escalated = severityEscalated || valueEscalated
        const lastSentMs = existing.last_sent_at ? Date.parse(existing.last_sent_at) : 0
        const cooldownElapsed = !lastSentMs || now - lastSentMs >= sig.cooldown_sec * 1000

        if (!escalated) {
          if (!cooldownElapsed) {
            const valueIncreased = sig.value != null && prevVal != null && sig.value > prevVal
            const decision = valueIncreased ? 'suppressed_cooldown' : 'suppressed_dedup'
            const reason = valueIncreased
              ? `冷却期内未达 ${escalationMultiplier}× 升级阈值（${prevVal} → ${sig.value}）`
              : '同指纹事故持续中且未恶化，已去重'
            safeUpsert({
              ...existing,
              last_seen_at: nowIso,
            })
            const rec = safeRecord({
              created_at: nowIso,
              category: 'incident',
              event_type: sig.event_type,
              severity: sig.severity,
              platform: sig.platform,
              fingerprint: sig.fingerprint,
              decision,
              channel: 'all',
              reason,
              title: sig.title,
            })
            if (rec) decisions.push(rec)
            continue
          }
          if (!sig.repeat_on_cooldown) {
            safeUpsert({
              ...existing,
              last_seen_at: nowIso,
            })
            const rec = safeRecord({
              created_at: nowIso,
              category: 'incident',
              event_type: sig.event_type,
              severity: sig.severity,
              platform: sig.platform,
              fingerprint: sig.fingerprint,
              decision: 'suppressed_dedup',
              channel: 'all',
              reason: '事故持续中且未恶化，跳过重复推送',
              title: sig.title,
            })
            if (rec) decisions.push(rec)
            continue
          }
        }
      }

      // Stage 4: Quiet Hours / DND
      if (inQuietHours && !(sig.severity === 'p0' && allowP0InQuiet)) {
        safeUpsert({
          fingerprint: sig.fingerprint,
          event_type: sig.event_type,
          severity: sig.severity,
          platform: sig.platform,
          state: 'firing',
          first_seen_at: existing?.first_seen_at || nowIso,
          last_seen_at: nowIso,
          last_sent_at: existing?.last_sent_at || null,
          last_sent_value: existing?.last_sent_value ?? null,
          sent_count: existing?.sent_count || 0,
          resolved_at: null,
          meta: { ...(existing?.meta || {}), title: sig.title, supports_recovery: sig.supports_recovery },
        })
        const rec = safeRecord({
          created_at: nowIso,
          category: 'incident',
          event_type: sig.event_type,
          severity: sig.severity,
          platform: sig.platform,
          fingerprint: sig.fingerprint,
          decision: 'suppressed_quiet_hours',
          channel: 'all',
          reason: `静默时段 (${antiNoise.quiet_hours?.start}–${antiNoise.quiet_hours?.end}) 已抑制非 P0 告警`,
          title: sig.title,
        })
        if (rec) decisions.push(rec)
        continue
      }

      readyToSend.push({ sig, existing })
    }

    // Stage 5: Batch Coalescing
    const sendBatches = []
    if (readyToSend.length > 0) {
      if (aggregateEnabled && readyToSend.length > 1) {
        const events = readyToSend.map((item) => item.sig)
        const highestSev = events.some((e) => e.severity === 'p0')
          ? 'p0'
          : events.some((e) => e.severity === 'p1')
            ? 'p1'
            : 'p2'
        sendBatches.push({
          events,
          mergedCount: events.length,
          severity: highestSev,
        })
        // Record merged audit rows for secondary items
        for (const { sig } of readyToSend.slice(1)) {
          const rec = safeRecord({
            created_at: nowIso,
            category: 'incident',
            event_type: sig.event_type,
            severity: sig.severity,
            platform: sig.platform,
            fingerprint: sig.fingerprint,
            decision: 'merged',
            channel: 'all',
            merged_count: events.length,
            reason: `同窗聚合合并至主事故卡（共 ${events.length} 项）`,
            title: sig.title,
          })
          if (rec) decisions.push(rec)
        }
      } else {
        for (const { sig } of readyToSend) {
          sendBatches.push({
            events: [sig],
            mergedCount: 1,
            severity: sig.severity,
          })
        }
      }

      // Update incident state for all firing items
      for (const { sig, existing } of readyToSend) {
        safeUpsert({
          fingerprint: sig.fingerprint,
          event_type: sig.event_type,
          severity: sig.severity,
          platform: sig.platform,
          state: 'firing',
          first_seen_at: existing?.first_seen_at || nowIso,
          last_seen_at: nowIso,
          last_sent_at: nowIso,
          last_sent_value: sig.value,
          sent_count: (existing?.sent_count || 0) + 1,
          resolved_at: null,
          meta: { ...(existing?.meta || {}), title: sig.title, supports_recovery: sig.supports_recovery },
        })
      }
    }

    // Stage 6: Paired Recovery
    const recoveries = []
    const allStates = safeListAll()
    for (const st of allStates) {
      if (st.fingerprint.startsWith('report_watermark:')) continue
      if (st.state !== 'pending_debounce' && st.state !== 'firing') continue
      if (seenFingerprints.has(st.fingerprint) || unavailableEventTypes.includes(st.event_type)) continue

      // Condition cleared
      safeUpsert({
        ...st,
        state: 'resolved',
        resolved_at: nowIso,
        last_seen_at: nowIso,
      })

      if (st.state === 'pending_debounce' || Number(st.sent_count || 0) <= 0) {
        // Self-healed before ever sending an alert — do NOT send recovery
        if (st.state === 'pending_debounce') {
          const rec = safeRecord({
            created_at: nowIso,
            category: 'incident',
            event_type: st.event_type,
            severity: st.severity,
            platform: st.platform,
            fingerprint: st.fingerprint,
            decision: 'suppressed_debounce',
            channel: 'all',
            reason: '瞬时抖动在防抖期内自愈，未发送告警与恢复通知',
            title: st.meta?.title || st.event_type,
          })
          if (rec) decisions.push(rec)
        }
        continue
      }

      if (st.meta?.supports_recovery === false) continue

      const firstMs = Date.parse(st.first_seen_at)
      const durationMs = Number.isFinite(firstMs) ? Math.max(0, now - firstMs) : 0
      recoveries.push({
        fingerprint: st.fingerprint,
        event_type: st.event_type,
        severity: 'info',
        platform: st.platform,
        title: st.meta?.title || st.event_type,
        duration_ms: durationMs,
      })
    }

    return { sendBatches, recoveries, decisions }
  }

  function recordDeliveryOutcome({
    category = 'incident',
    event_type = 'incident',
    severity = 'p1',
    platform = 'all',
    fingerprint = 'default',
    channel = 'all',
    merged_count = 1,
    ok = true,
    reason = null,
    title = null,
    payload_preview = null,
    latency_ms = null,
    error_message = null,
    now = Date.now(),
  }) {
    return safeRecord({
      created_at: new Date(now).toISOString(),
      category,
      event_type,
      severity,
      platform,
      fingerprint,
      decision: ok ? 'sent' : 'failed',
      channel,
      merged_count,
      reason,
      title,
      payload_preview,
      latency_ms,
      error_message,
    })
  }

  function recordHealthySkip({
    category = 'digest',
    event_type = 'digest',
    platform = 'all',
    fingerprint = 'healthy_skip',
    reason = '全部指标正常，跳过冗余推送',
    title = null,
    now = Date.now(),
  }) {
    return safeRecord({
      created_at: new Date(now).toISOString(),
      category,
      event_type,
      severity: 'info',
      platform,
      fingerprint,
      decision: 'skipped_healthy',
      channel: 'all',
      reason,
      title,
    })
  }

  return {
    evaluate,
    recordDeliveryOutcome,
    recordHealthySkip,
    getState: safeGet,
    listStates: safeListAll,
  }
}
