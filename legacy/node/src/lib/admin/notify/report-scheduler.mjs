/**
 * Cron-based report scheduler for daily / weekly / monthly operational reports.
 * Uses `croner` with timezone support and persistent period watermarks so
 * process restarts never double-send the same period report.
 */
import { Cron } from 'croner'

export const REPORT_TYPES = Object.freeze(['daily', 'weekly', 'monthly'])

function periodKeyFor(type, nowMs = Date.now(), timeZone = 'Asia/Shanghai') {
  try {
    const parts = new Intl.DateTimeFormat('en-CA', {
      timeZone,
      year: 'numeric',
      month: '2-digit',
      day: '2-digit',
    }).formatToParts(new Date(nowMs))
    const y = parts.find((p) => p.type === 'year')?.value || '2026'
    const m = parts.find((p) => p.type === 'month')?.value || '01'
    const d = parts.find((p) => p.type === 'day')?.value || '01'
    if (type === 'monthly') return `${y}-${m}`
    if (type === 'weekly') {
      // ISO week bucket derived from local date
      const dt = new Date(Date.UTC(Number(y), Number(m) - 1, Number(d)))
      const dayNum = dt.getUTCDay() || 7
      dt.setUTCDate(dt.getUTCDate() + 4 - dayNum)
      const yearStart = new Date(Date.UTC(dt.getUTCFullYear(), 0, 1))
      const weekNo = Math.ceil(((dt - yearStart) / 86_400_000 + 1) / 7)
      return `${dt.getUTCFullYear()}-W${String(weekNo).padStart(2, '0')}`
    }
    return `${y}-${m}-${d}`
  } catch {
    const iso = new Date(nowMs).toISOString()
    if (type === 'monthly') return iso.slice(0, 7)
    return iso.slice(0, 10)
  }
}

export function isValidCronExpr(expr) {
  const s = String(expr || '').trim()
  if (!s) return false
  try {
    const job = new Cron(s, { paused: true })
    job.stop()
    return true
  } catch {
    return false
  }
}

export function createReportScheduler({ onTrigger, repo = null, now = () => Date.now() } = {}) {
  const jobs = new Map()
  const memWatermarks = new Map()
  let currentCfg = null

  const getWatermark = (type) => {
    const fp = `report_watermark:${type}`
    if (repo) {
      try {
        const st = repo.getIncidentState(fp)
        if (st?.meta?.period_key) return st.meta.period_key
      } catch {}
    }
    return memWatermarks.get(type) || null
  }

  const setWatermark = (type, periodKey, nowMs) => {
    memWatermarks.set(type, periodKey)
    if (!repo) return
    const nowIso = new Date(nowMs).toISOString()
    try {
      repo.upsertIncidentState({
        fingerprint: `report_watermark:${type}`,
        event_type: `report_${type}`,
        severity: 'info',
        platform: 'all',
        state: 'resolved',
        first_seen_at: nowIso,
        last_seen_at: nowIso,
        last_sent_at: nowIso,
        sent_count: 1,
        resolved_at: nowIso,
        meta: { period_key: periodKey },
      })
    } catch {}
  }

  const stop = () => {
    for (const job of jobs.values()) {
      try {
        job.stop()
      } catch {}
    }
    jobs.clear()
  }

  const runReport = async (type, { force = false } = {}) => {
    if (!REPORT_TYPES.includes(type)) throw new Error(`invalid_report_type:${type}`)
    const nowMs = now()
    const tz = currentCfg?.timezone || 'Asia/Shanghai'
    const periodKey = periodKeyFor(type, nowMs, tz)
    if (!force && getWatermark(type) === periodKey) {
      return { ok: true, skipped: true, reason: 'already_sent_for_period', period_key: periodKey }
    }
    const result =
      typeof onTrigger === 'function' ? await onTrigger(type, { force, periodKey, now: nowMs }) : { ok: false }
    if (result?.ok || result?.skipped) {
      setWatermark(type, periodKey, nowMs)
    }
    return result
  }

  const start = (cfg) => {
    stop()
    currentCfg = cfg
    if (!cfg?.enabled) return { started: false, jobs: [] }
    const tz = cfg.timezone || 'Asia/Shanghai'
    const startedJobs = []
    for (const type of REPORT_TYPES) {
      const spec = cfg?.reports?.[type]
      if (!spec?.enabled || !spec?.cron) continue
      try {
        const job = new Cron(
          spec.cron,
          {
            timezone: tz,
            protect: true,
            unref: true,
          },
          () => {
            runReport(type, { force: false }).catch(() => {})
          },
        )
        jobs.set(type, job)
        startedJobs.push(type)
      } catch {
        // Invalid cron expression; ignore cleanly without crashing monitor
      }
    }
    return { started: startedJobs.length > 0, jobs: startedJobs }
  }

  const nextRuns = () => {
    const out = {}
    for (const type of REPORT_TYPES) {
      const job = jobs.get(type)
      const next = job?.nextRun?.()
      out[type] = next instanceof Date ? next.toISOString() : null
    }
    return out
  }

  return {
    start,
    stop,
    triggerReport: (type, opts = {}) => runReport(type, { force: true, ...opts }),
    nextRuns,
    periodKeyFor,
  }
}
