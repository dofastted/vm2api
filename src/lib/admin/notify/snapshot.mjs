/**
 * SSOT operational snapshot aggregator for notifications & dashboard preview.
 *
 * Unifies:
 * - Three-platform account status (`anthropic`, `openai`, `google`) across 5 states:
 *   `valid`, `limited`, `invalid`, `today_revoked`, `recoverable`
 * - Spend (USD) and error summaries across daily / weekly / monthly windows
 * - Anthropic 400 dual metrics: upstream total (`request_attempts.upstream_status=400`)
 *   and risk-audit (`usage_logs.upstream_status=400`)
 * - Live RPM (total + per-platform) from `concurrency-cache` with cold-start DB fallback
 * - Local + cluster node CPU / MEM / DISK status (zero extra SSH)
 * - Threshold & platform anomaly signal generation for the 7-stage noise engine
 */
import { getDb } from '../../db/database.mjs'
import { ERROR_PRED, SLA_ERROR_PRED } from '../../db/repos/usage-log-preds.mjs'
import { CREDENTIAL_REFRESH_FAIL } from '../../pool/availability.mjs'
import { normalizeVmKind } from '../../vm/vm-kind.mjs'

const PLATFORMS = Object.freeze(['anthropic', 'openai', 'google'])

const GEMINI_RECOVERABLE_REASONS = new Set([
  'reauth_required',
  'verification_required',
  'location_unsupported',
  'ineligible',
  'in_cooldown',
  'probe_in_flight',
])

const PERMANENT_BAN_RE = /permanent_ban|account_suspended|account_tos_disabled|tos_disabled|permanently_banned/i

function emptyPlatformCounts() {
  return {
    total: 0,
    with_token: 0,
    valid: 0,
    limited: 0,
    invalid: 0,
    today_revoked: 0,
    recoverable: 0,
    no_token: 0,
    auto_cooldown: 0,
    reauth_recoverable: 0,
  }
}

export function normalizeProviderKey(raw) {
  const s = String(raw || '')
    .trim()
    .toLowerCase()
  if (s === 'openai' || s === 'codex') return 'openai'
  if (s === 'google' || s === 'gemini' || s === 'agy') return 'google'
  return 'anthropic'
}

export function dayStartIsoInTz(now = Date.now(), timeZone = 'Asia/Shanghai') {
  try {
    const day = new Intl.DateTimeFormat('en-CA', {
      timeZone,
      year: 'numeric',
      month: '2-digit',
      day: '2-digit',
    }).format(new Date(now))
    // Compute timezone offset at midnight by comparing UTC vs local representation
    const utcGuess = Date.parse(`${day}T00:00:00Z`)
    const localAtGuess = new Intl.DateTimeFormat('en-GB', {
      timeZone,
      hour12: false,
      year: 'numeric',
      month: '2-digit',
      day: '2-digit',
      hour: '2-digit',
      minute: '2-digit',
      second: '2-digit',
    }).formatToParts(new Date(utcGuess))
    const p = Object.fromEntries(localAtGuess.map((x) => [x.type, Number(x.value)]))
    const renderedMs = Date.UTC(p.year, p.month - 1, p.day, p.hour % 24, p.minute, p.second)
    const offsetMs = renderedMs - utcGuess
    return new Date(utcGuess - offsetMs).toISOString()
  } catch {
    const day = new Date(now).toISOString().slice(0, 10)
    return `${day}T00:00:00.000Z`
  }
}

function classifyVmForPlatform(v = {}, dayStartMs = 0) {
  const av = v.availability || {}
  const cred = v.cred_status || {}
  const hasToken = Boolean(v.has_token)
  const key = hasToken ? String(av.key || cred.key || 'ok') : 'none'
  const reason = String(av.reason || cred.reason || '')
  const statusText = String(av.text || cred.text || '')
  const blob = [reason, statusText, v.schedule_disabled_reason, v.worker_credential?.last_error]
    .filter(Boolean)
    .join(' ')

  const isLimited = hasToken && (key === 'quota' || key === 'cool' || key === 'warn' || key === 'caution')
  const isValid = hasToken && (key === 'ok' || key === 'drain' || (av.usable === true && !isLimited))
  const isPermanentBan = PERMANENT_BAN_RE.test(blob)
  const isRevoked =
    hasToken && !isValid && !isLimited && (CREDENTIAL_REFRESH_FAIL.test(blob) || /吊销|revoke/i.test(blob))
  const isInvalid = !isValid && !isLimited
  const isRecoverable = isLimited || (hasToken && isInvalid && !isPermanentBan && !isRevoked && key !== 'off')

  const probedAtMs = Date.parse(av.probed_at || v.last_probe?.at || v.refreshed_at || '')
  const fallbackTodayRevoked = isRevoked && Number.isFinite(probedAtMs) && probedAtMs >= dayStartMs

  return {
    platform: normalizeProviderKey(normalizeVmKind(v).platform),
    hasToken,
    isValid,
    isLimited,
    isInvalid,
    isRevoked,
    isRecoverable,
    isAutoCooldown: isLimited,
    isReauthRecoverable: isRecoverable && !isLimited,
    fallbackTodayRevoked,
  }
}

function classifyGeminiEnv(env = {}, restrictionInfo = null, dayStartMs = 0) {
  const acc = env.account || env
  const authState = String(
    env.auth_state || acc.auth_state || (env.enabled === false ? 'disabled' : 'authorized'),
  ).toLowerCase()
  const restriction = restrictionInfo?.restriction || env.restriction || null
  const restrictionReason = String(
    restriction?.reason || restriction?.kind || env.unschedulable_reason || '',
  ).toLowerCase()
  const isPermanent = Boolean(restriction?.permanent || PERMANENT_BAN_RE.test(restrictionReason))
  const isAuthorized = authState === 'authorized' || (env.enabled !== false && env.healthy !== false && !authState)

  const quotaAllExhausted =
    Boolean(env.quota_exhausted) ||
    String(env.quota_status || '').toLowerCase() === 'exhausted' ||
    (acc.quota_summary && acc.quota_summary.all_exhausted === true)

  const isInCooldown =
    Boolean(restriction && !isPermanent) &&
    (restrictionReason === 'in_cooldown' ||
      restrictionReason === 'probe_in_flight' ||
      restriction?.kind === 'cooldown' ||
      restriction?.kind === 'rate_limit')

  const isUnschedulable = env.schedulable === false && !isInCooldown && !quotaAllExhausted
  const hasToken = authState !== 'none' && authState !== 'unauthorized'

  let state = 'valid'
  if (!isAuthorized || isPermanent || isUnschedulable) {
    state = 'invalid'
  } else if (isInCooldown || quotaAllExhausted) {
    state = 'limited'
  }

  const isAutoCooldown = state === 'limited'
  const isReauthRecoverable = state === 'invalid' && !isPermanent && GEMINI_RECOVERABLE_REASONS.has(restrictionReason)
  const isRecoverable = isAutoCooldown || isReauthRecoverable
  const isRevoked = state === 'invalid' && (isPermanent || /revoke|ban|suspend|disabled/i.test(restrictionReason))
  const updatedMs = Date.parse(env.updated_at || env.last_checked_at || '')
  const fallbackTodayRevoked = isRevoked && Number.isFinite(updatedMs) && updatedMs >= dayStartMs

  return {
    hasToken,
    isValid: state === 'valid',
    isLimited: state === 'limited',
    isInvalid: state === 'invalid',
    isRecoverable,
    isAutoCooldown,
    isReauthRecoverable,
    fallbackTodayRevoked,
  }
}

export function classifyPlatformAccounts({
  vms = [],
  geminiEnvs = [],
  geminiScheduler = null,
  todayRevokedByPlatform = null,
  now = Date.now(),
  timeZone = 'Asia/Shanghai',
} = {}) {
  const dayStartMs = Date.parse(dayStartIsoInTz(now, timeZone))
  const out = {
    anthropic: emptyPlatformCounts(),
    openai: emptyPlatformCounts(),
    google: emptyPlatformCounts(),
  }

  for (const vm of vms || []) {
    const c = classifyVmForPlatform(vm, dayStartMs)
    const bucket = out[c.platform]
    bucket.total += 1
    if (c.hasToken) bucket.with_token += 1
    else bucket.no_token += 1
    if (c.isValid) bucket.valid += 1
    else if (c.isLimited) bucket.limited += 1
    else bucket.invalid += 1
    if (c.isRecoverable) bucket.recoverable += 1
    if (c.isAutoCooldown) bucket.auto_cooldown += 1
    if (c.isReauthRecoverable) bucket.reauth_recoverable += 1
    if (c.fallbackTodayRevoked) bucket.today_revoked += 1
  }

  for (const env of geminiEnvs || []) {
    let restrictionInfo = null
    if (geminiScheduler && typeof geminiScheduler.environmentRestriction === 'function' && env?.id) {
      try {
        restrictionInfo = geminiScheduler.environmentRestriction(env.id, now)
      } catch {}
    }
    const c = classifyGeminiEnv(env, restrictionInfo, dayStartMs)
    const bucket = out.google
    bucket.total += 1
    if (c.hasToken) bucket.with_token += 1
    else bucket.no_token += 1
    if (c.isValid) bucket.valid += 1
    else if (c.isLimited) bucket.limited += 1
    else bucket.invalid += 1
    if (c.isRecoverable) bucket.recoverable += 1
    if (c.isAutoCooldown) bucket.auto_cooldown += 1
    if (c.isReauthRecoverable) bucket.reauth_recoverable += 1
    if (c.fallbackTodayRevoked) bucket.today_revoked += 1
  }

  // Override `today_revoked` with credential_lifecycles SSOT when available
  if (todayRevokedByPlatform && typeof todayRevokedByPlatform === 'object') {
    for (const p of PLATFORMS) {
      if (todayRevokedByPlatform[p] != null) {
        out[p].today_revoked = Math.max(0, Number(todayRevokedByPlatform[p]) || 0)
      }
    }
  }

  return out
}

export function queryTodayRevokedByPlatform({ db = null, dayStartIso }) {
  try {
    const conn = db || getDb()
    const rows = conn
      .prepare(
        `SELECT provider, COUNT(DISTINCT credential_key) AS revoked_cnt
         FROM credential_lifecycles
         WHERE status = 'revoked' AND ended_at >= ?
         GROUP BY provider`,
      )
      .all(dayStartIso)
    const out = { anthropic: 0, openai: 0, google: 0 }
    for (const row of rows || []) {
      const key = normalizeProviderKey(row.provider)
      out[key] = (out[key] || 0) + Number(row.revoked_cnt || 0)
    }
    return out
  } catch {
    return null
  }
}

function qualifyPred(pred, alias = 'u') {
  return pred.replace(/\bstatus\b/g, `${alias}.status`).replace(/\berror_code\b/g, `${alias}.error_code`)
}

export function queryPeriodStats({ db = null, sinceIso, label = '今日' }) {
  const empty = {
    label,
    since: sinceIso,
    cost_total: 0,
    cost_by_platform: { anthropic: 0, openai: 0, google: 0 },
    requests_total: 0,
    requests_by_platform: { anthropic: 0, openai: 0, google: 0 },
    errors_total: 0,
    errors_by_platform: { anthropic: 0, openai: 0, google: 0 },
    sla_errors_total: 0,
    sla_errors_by_platform: { anthropic: 0, openai: 0, google: 0 },
    sla_pct: null,
    status_429: 0,
    status_529: 0,
    status_5xx: 0,
    anthropic_400: {
      upstream_total: 0,
      risk_audit: 0,
      downstream_total: 0,
    },
  }

  try {
    const conn = db || getDb()
    const errPred = qualifyPred(ERROR_PRED, 'u')
    const slaErrPred = qualifyPred(SLA_ERROR_PRED, 'u')

    const rows = conn
      .prepare(
        `SELECT
           CASE
             WHEN si.provider = 'anthropic' THEN 'anthropic'
             WHEN si.provider = 'openai' THEN 'openai'
             WHEN si.provider = 'gemini' THEN 'google'
             WHEN COALESCE(u.vm_id, '') LIKE 'gemini:%' OR LOWER(COALESCE(u.model, '')) LIKE 'gemini%' THEN 'google'
             WHEN LOWER(COALESCE(u.model, '')) LIKE 'gpt%'
               OR LOWER(COALESCE(u.model, '')) LIKE 'codex%'
               OR LOWER(COALESCE(u.model, '')) LIKE 'o1%'
               OR LOWER(COALESCE(u.model, '')) LIKE 'o3%'
               OR LOWER(COALESCE(u.model, '')) LIKE 'o4%' THEN 'openai'
             ELSE 'anthropic'
           END AS provider,
           COUNT(*) AS requests,
           SUM(COALESCE(u.total_cost, 0)) AS total_cost,
           SUM(CASE WHEN ${errPred} THEN 1 ELSE 0 END) AS errors,
           SUM(CASE WHEN ${slaErrPred} THEN 1 ELSE 0 END) AS sla_errors,
           SUM(CASE WHEN u.status = 429 THEN 1 ELSE 0 END) AS status_429,
           SUM(CASE WHEN u.status = 529 THEN 1 ELSE 0 END) AS status_529,
           SUM(CASE WHEN u.status >= 500 THEN 1 ELSE 0 END) AS status_5xx,
           SUM(CASE WHEN u.upstream_status = 400 THEN 1 ELSE 0 END) AS audit_400,
           SUM(CASE WHEN u.status = 400 THEN 1 ELSE 0 END) AS downstream_400
         FROM usage_logs u
         LEFT JOIN slot_identities si ON si.slot_id = u.vm_id
         WHERE u.ts >= ?
         GROUP BY 1`,
      )
      .all(sinceIso)

    for (const row of rows || []) {
      const p = normalizeProviderKey(row.provider)
      const reqs = Number(row.requests || 0)
      const cost = Number(row.total_cost || 0)
      const errs = Number(row.errors || 0)
      const slaErrs = Number(row.sla_errors || 0)
      empty.requests_total += reqs
      empty.requests_by_platform[p] += reqs
      empty.cost_total += cost
      empty.cost_by_platform[p] += cost
      empty.errors_total += errs
      empty.errors_by_platform[p] += errs
      empty.sla_errors_total += slaErrs
      empty.sla_errors_by_platform[p] += slaErrs
      empty.status_429 += Number(row.status_429 || 0)
      empty.status_529 += Number(row.status_529 || 0)
      empty.status_5xx += Number(row.status_5xx || 0)
      if (p === 'anthropic') {
        empty.anthropic_400.risk_audit += Number(row.audit_400 || 0)
        empty.anthropic_400.downstream_total += Number(row.downstream_400 || 0)
      }
    }

    empty.cost_total = Number(empty.cost_total.toFixed(4))
    for (const p of PLATFORMS) {
      empty.cost_by_platform[p] = Number(empty.cost_by_platform[p].toFixed(4))
    }
    if (empty.requests_total > 0) {
      empty.sla_pct = Number(
        (((empty.requests_total - empty.sla_errors_total) / empty.requests_total) * 100).toFixed(2),
      )
    }

    // Query request_attempts for full upstream Anthropic 400 count
    try {
      const raRow = conn
        .prepare(
          `SELECT COUNT(*) AS cnt
           FROM request_attempts ra
           LEFT JOIN slot_identities si ON si.slot_id = ra.vm_id
           WHERE ra.started_at >= ?
             AND ra.upstream_status = 400
             AND (
               si.provider = 'anthropic'
               OR LOWER(COALESCE(ra.model, '')) LIKE 'claude%'
               OR LOWER(COALESCE(ra.model, '')) LIKE '%sonnet%'
               OR LOWER(COALESCE(ra.model, '')) LIKE '%opus%'
               OR LOWER(COALESCE(ra.model, '')) LIKE '%haiku%'
               OR LOWER(COALESCE(ra.model, '')) LIKE '%fable%'
             )`,
        )
        .get(sinceIso)
      empty.anthropic_400.upstream_total = Math.max(Number(raRow?.cnt || 0), empty.anthropic_400.risk_audit)
    } catch {
      empty.anthropic_400.upstream_total = empty.anthropic_400.risk_audit
    }

    return empty
  } catch {
    return empty
  }
}

export async function collectLiveRpm({ concurrency = null, db = null, now = Date.now() } = {}) {
  const byPlatform = { anthropic: 0, openai: 0, google: 0 }
  let gotFromCache = false

  if (concurrency && typeof concurrency.getBatchRpmCounts === 'function') {
    try {
      const map = await concurrency.getBatchRpmCounts('platform', ['anthropic', 'openai', 'google'], 60)
      for (const p of PLATFORMS) {
        const v = Number(map?.get(p) || 0)
        byPlatform[p] = v
        if (v > 0) gotFromCache = true
      }
    } catch {}
  }

  // Cold-start fallback: count last 60s from usage_logs
  if (!gotFromCache) {
    try {
      const sinceIso = new Date(now - 60_000).toISOString()
      const recent = queryPeriodStats({ db, sinceIso, label: '1m' })
      for (const p of PLATFORMS) {
        byPlatform[p] = recent.requests_by_platform[p] || 0
      }
    } catch {}
  }

  const total = byPlatform.anthropic + byPlatform.openai + byPlatform.google
  return { total, by_platform: byPlatform }
}

export function collectServerSnapshot({ hostStatsFn = null, localDiskFn = null, clusterManager = null } = {}) {
  const nodes = []
  try {
    const localHost = typeof hostStatsFn === 'function' ? hostStatsFn() : null
    const localDisk = typeof localDiskFn === 'function' ? localDiskFn() : null
    if (localHost) {
      nodes.push({
        id: 'local',
        name: 'local',
        local: true,
        online: true,
        stale: false,
        cpu_pct: Number(localHost.cpu_pct ?? 0),
        mem_pct: Number(localHost.mem_pct ?? 0),
        disk_pct: localDisk?.pct != null ? Number(localDisk.pct) : 0,
      })
    }
  } catch {}

  if (clusterManager && typeof clusterManager.list === 'function') {
    try {
      const listed = clusterManager.list() || []
      for (const node of listed) {
        if (!node || node.local) continue
        const h = node.health?.host || {}
        nodes.push({
          id: String(node.id || node.name || 'node'),
          name: String(node.name || node.id || 'node'),
          local: false,
          online: node.online !== false && node.status !== 'offline',
          stale: Boolean(node.stale || node.health?.stale),
          cpu_pct: Number(h.cpu_pct ?? 0),
          mem_pct: Number(h.mem_pct ?? 0),
          disk_pct: Number(h.disk_pct ?? 0),
        })
      }
    } catch {}
  }

  return {
    count: nodes.length,
    offline_count: nodes.filter((n) => n.online === false).length,
    nodes,
  }
}

export function detectOperationalSignals(snapshot = {}, cfg = {}, now = Date.now()) {
  const signals = []
  const eventsCfg = cfg?.events || {}
  const th = cfg?.thresholds || {}
  const minAvailable = Number(cfg?.min_available ?? 1)
  const platforms = snapshot?.platforms || {}

  // 1. Per-platform pool empty / low / ban burst
  for (const p of PLATFORMS) {
    const info = platforms[p]
    if (!info || info.with_token <= 0) continue

    if (eventsCfg.pool_empty !== false && info.valid === 0) {
      signals.push({
        fingerprint: `pool_empty:${p}`,
        event_type: 'platform_pool_empty',
        severity: 'p0',
        platform: p,
        title: `${p.toUpperCase()} 账号池无可用账号`,
        value: info.with_token,
        debounce_sec: 0,
        cooldown_sec: Math.max(300, Number(cfg?.cooldown_sec || 1800)),
        repeat_on_cooldown: true,
        details: [`有效账号 0 / 受限 ${info.limited} / 无效 ${info.invalid} / 可恢复 ${info.recoverable}`],
      })
    } else if (eventsCfg.pool_low !== false && info.valid < minAvailable) {
      signals.push({
        fingerprint: `pool_low:${p}`,
        event_type: 'platform_pool_low',
        severity: 'p1',
        platform: p,
        title: `${p.toUpperCase()} 有效账号低于阈值`,
        value: minAvailable - info.valid,
        debounce_sec: Number(cfg?.anti_noise?.debounce_sec ?? 120),
        cooldown_sec: Math.max(300, Number(cfg?.cooldown_sec || 1800)),
        details: [`当前有效 ${info.valid}（阈值 ${minAvailable}），受限 ${info.limited}，可恢复 ${info.recoverable}`],
      })
    }

    if (eventsCfg.revoked !== false && info.today_revoked >= 2) {
      const dayKey = dayStartIsoInTz(now, cfg?.timezone || 'Asia/Shanghai').slice(0, 10)
      signals.push({
        fingerprint: `ban_burst:${p}:${dayKey}`,
        event_type: 'platform_ban_burst',
        severity: 'p1',
        platform: p,
        title: `${p.toUpperCase()} 今日封禁/吊销突增`,
        value: info.today_revoked,
        debounce_sec: 60,
        cooldown_sec: 3600,
        escalation_delta: 3,
        supports_recovery: false,
        details: [`今日累计封禁/吊销 ${info.today_revoked} 个唯一凭证，当前有效 ${info.valid}`],
      })
    }
  }

  // 2. Anthropic 400 burst (triggers on UPSTREAM TOTAL per Owner Decision #2)
  const a400Threshold = Math.max(1, Number(th.anthropic_400_threshold ?? 20))
  const a400WindowMin = Math.max(1, Number(th.anthropic_400_window_min ?? 10))
  const a400Recent = snapshot?.anthropic_400_recent || {}
  const a400Upstream = Number(a400Recent.upstream_total || 0)
  if (eventsCfg.anthropic_400_burst !== false && a400Upstream >= a400Threshold) {
    const hourBucket = new Date(now).toISOString().slice(0, 13)
    signals.push({
      fingerprint: `anthropic_400:${hourBucket}`,
      event_type: 'anthropic_400_burst',
      severity: a400Upstream >= a400Threshold * 2 ? 'p0' : 'p1',
      platform: 'anthropic',
      title: 'Anthropic 上游 400 突增',
      value: a400Upstream,
      debounce_sec: 60,
      cooldown_sec: 1800,
      metrics: {
        window_min: a400WindowMin,
        upstream_total: a400Upstream,
        risk_audit: Number(a400Recent.risk_audit || 0),
        threshold: a400Threshold,
        valid_accounts: platforms.anthropic?.valid ?? 0,
        rpm: snapshot?.rpm?.by_platform?.anthropic ?? 0,
      },
    })
  }

  // 3. Platform 5m error rate spike
  const errRatePct = Number(th.platform_error_rate_pct ?? 15)
  const errMinReq = Number(th.platform_error_min_req ?? 30)
  const recent5m = snapshot?.recent_5m
  if (eventsCfg.platform_error_spike !== false && recent5m) {
    for (const p of PLATFORMS) {
      const reqs = Number(recent5m.requests_by_platform?.[p] || 0)
      const errs = Number(recent5m.sla_errors_by_platform?.[p] ?? recent5m.errors_by_platform?.[p] ?? 0)
      if (reqs < errMinReq) continue
      const ratePct = (errs / reqs) * 100
      if (ratePct >= errRatePct) {
        signals.push({
          fingerprint: `err_spike:${p}`,
          event_type: 'platform_error_spike',
          severity: ratePct >= 40 ? 'p0' : 'p1',
          platform: p,
          title: `${p.toUpperCase()} 错误率飙升`,
          value: Number(ratePct.toFixed(1)),
          debounce_sec: 120,
          cooldown_sec: 1200,
          details: [`近 5m 错误率 ${ratePct.toFixed(1)}%（${errs}/${reqs}，阈值 ${errRatePct}%）`],
        })
      }
    }
  }

  // 4. Server CPU / MEM / DISK high
  const cpuTh = Number(th.cpu_pct ?? 90)
  const memTh = Number(th.mem_pct ?? 90)
  const diskTh = Number(th.disk_pct ?? 85)
  const nodes = snapshot?.servers?.nodes || []
  if (eventsCfg.server_resource_high !== false) {
    for (const node of nodes) {
      if (node.online === false) {
        signals.push({
          fingerprint: `node_down:${node.id}`,
          event_type: 'node_or_vm_down',
          severity: 'p0',
          platform: 'system',
          title: `集群节点失联 · ${node.name}`,
          value: 1,
          debounce_sec: 30,
          cooldown_sec: 1800,
          details: [`节点 ${node.name} 当前处于离线状态`],
        })
        continue
      }
      const checks = [
        { metric: 'cpu', label: 'CPU', val: Number(node.cpu_pct || 0), th: cpuTh },
        { metric: 'mem', label: '内存', val: Number(node.mem_pct || 0), th: memTh },
        { metric: 'disk', label: '磁盘', val: Number(node.disk_pct || 0), th: diskTh },
      ]
      for (const c of checks) {
        if (c.val >= c.th) {
          signals.push({
            fingerprint: `host_${c.metric}:${node.id}`,
            event_type: 'server_resource_high',
            severity: c.val >= 95 ? 'p0' : c.metric === 'disk' ? 'p1' : 'p2',
            platform: 'system',
            title: `主机${c.label}高水位 · ${node.name}`,
            value: Number(c.val.toFixed(1)),
            debounce_sec: 180,
            cooldown_sec: 3600,
            details: [
              `${c.label} ${c.val.toFixed(1)}%（阈值 ${c.th}%）· CPU ${Math.round(node.cpu_pct)}% · MEM ${Math.round(node.mem_pct)}% · DISK ${Math.round(node.disk_pct)}%`,
            ],
          })
        }
      }
    }
  }

  return signals
}

export async function collectOperationalSnapshot({
  baseSnapshot = null,
  vms = null,
  geminiScheduler = null,
  concurrency = null,
  hostStatsFn = null,
  localDiskFn = null,
  clusterManager = null,
  auditRepo = null,
  cfg = {},
  db = null,
  now = Date.now(),
  includeLongPeriods = false,
} = {}) {
  const tz = cfg?.timezone || 'Asia/Shanghai'
  const dayStartIso = dayStartIsoInTz(now, tz)
  const a400WindowMin = Math.max(1, Number(cfg?.thresholds?.anthropic_400_window_min ?? 10))
  const a400SinceIso = new Date(now - a400WindowMin * 60_000).toISOString()
  const recent5mSinceIso = new Date(now - 5 * 60_000).toISOString()

  let geminiEnvs = []
  if (geminiScheduler && typeof geminiScheduler.listEnvironments === 'function') {
    try {
      geminiEnvs = geminiScheduler.listEnvironments() || []
    } catch {}
  }

  const todayRevokedByPlatform = queryTodayRevokedByPlatform({ db, dayStartIso })
  const vmList = Array.isArray(vms)
    ? vms
    : Array.isArray(baseSnapshot?.raw_vms)
      ? baseSnapshot.raw_vms
      : baseSnapshot?.accounts || []
  const platforms = classifyPlatformAccounts({
    vms: vmList,
    geminiEnvs,
    geminiScheduler,
    todayRevokedByPlatform,
    now,
    timeZone: tz,
  })

  const daily = queryPeriodStats({ db, sinceIso: dayStartIso, label: '今日' })
  const recent5m = queryPeriodStats({ db, sinceIso: recent5mSinceIso, label: '近 5m' })
  const recentA400Stats = queryPeriodStats({ db, sinceIso: a400SinceIso, label: `近 ${a400WindowMin}m` })

  const periods = { daily }
  if (includeLongPeriods) {
    periods.weekly = queryPeriodStats({ db, sinceIso: new Date(now - 7 * 86_400_000).toISOString(), label: '近 7 天' })
    periods.monthly = queryPeriodStats({
      db,
      sinceIso: new Date(now - 30 * 86_400_000).toISOString(),
      label: '近 30 天',
    })
  }

  const rpm = await collectLiveRpm({ concurrency, db, now })
  const servers = collectServerSnapshot({ hostStatsFn, localDiskFn, clusterManager })

  let efficiency24h = null
  if (auditRepo && typeof auditRepo.getSummary === 'function') {
    try {
      efficiency24h = auditRepo.getSummary({ range: '24h', now })
    } catch {}
  }

  return {
    ...(baseSnapshot || {}),
    at: new Date(now).toISOString(),
    platforms,
    periods,
    rpm,
    recent_5m: recent5m,
    anthropic_400_recent: recentA400Stats.anthropic_400,
    servers,
    efficiency_24h: efficiency24h,
  }
}
