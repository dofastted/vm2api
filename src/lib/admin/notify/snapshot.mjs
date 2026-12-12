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
import { safeSlotAlias } from '../../core/errors.mjs'
import { getDb, getPgPool, isDbOpen } from '../../db/database.mjs'
import { sanitizePgParams, translateSqliteToPg } from '../../db/pg/sql-compat.mjs'
import { ERROR_PRED, SLA_ERROR_PRED } from '../../db/repos/usage-log-preds.mjs'
import { readAll, usagePoolEnabled } from '../../db/sqlite-pool.mjs'
import { CREDENTIAL_REFRESH_FAIL } from '../../pool/availability.mjs'
import { normalizeSubscriptionAccountKey, resolveEffectiveSubscriptionExpiry } from '../../vm/subscription-expiry.mjs'
import { normalizeVmKind } from '../../vm/vm-kind.mjs'

// Enriched VM records stay internal while snapshots are copied for checks and reports.
export function copyNotifySnapshot(snapshot, fields = {}) {
  const copy = { ...snapshot, ...fields }
  if (Array.isArray(snapshot?.raw_vms)) {
    Object.defineProperty(copy, 'raw_vms', {
      value: snapshot.raw_vms,
      enumerable: false,
      configurable: true,
    })
  }
  return copy
}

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

export const PLATFORM_DISPLAY_LABELS = Object.freeze({
  anthropic: 'Anthropic',
  openai: 'OpenAI',
  google: 'Google',
})

export function formatPlatformDisplayLabel(raw) {
  return PLATFORM_DISPLAY_LABELS[normalizeProviderKey(raw)] || 'Anthropic'
}

function normalizePlanToken(raw) {
  const s = String(raw || '').trim()
  if (!s) return null
  const low = s.toLowerCase()
  if (low === 'unknown' || low === 'null' || low === 'none' || low === 'default' || low === 'n/a') return null
  if (/max.*20x|20x.*max/i.test(low)) return 'Max 20x'
  if (/max.*5x|5x.*max/i.test(low)) return 'Max 5x'
  if (/\bmax\b|claude_max/i.test(low)) return 'Max'
  if (/ai_ultra|\bultra\b/i.test(low)) return 'Ultra'
  if (/ai_pro|\bpro\b|claude_pro/i.test(low)) return 'Pro'
  if (/\bplus\b/i.test(low)) return 'Plus'
  if (/\bteam\b/i.test(low)) return 'Team'
  if (/enterprise/i.test(low)) return 'Enterprise'
  if (/business/i.test(low)) return 'Business'
  if (/\bfree\b/i.test(low)) return 'Free'
  if (/\bgo\b/i.test(low)) return 'Go'
  return s.length <= 24 ? s.replace(/^[a-z]/, (ch) => ch.toUpperCase()) : null
}

/**
 * Resolve normalized plan tier for Anthropic / OpenAI / Google without slot prefixes.
 */
export function resolveAccountPlanLabel(v = {}) {
  if (!v || typeof v !== 'object') return null
  const candidates = [
    v.plan,
    v.verified_subscription?.subscription_type,
    v.subscription_type,
    v.verified_subscription?.rate_limit_tier,
    v.rate_limit_tier,
    v.plan_type,
    v.chatgpt_plan_type,
    v.codex?.plan_type,
    v.codex?.chatgpt_plan_type,
    v.codex_usage?.plan_type,
    v.plan_id,
    v.account?.plan,
    v.account?.plan_id,
    v.account_tier,
    v.tier,
  ]
  for (const cand of candidates) {
    const label = normalizePlanToken(cand)
    if (label) return label
  }
  return null
}

export function formatCompactAccountLabel(a = {}) {
  const email = String(a?.email || '').trim()
  const plan = resolveAccountPlanLabel(a)
  if (email) return plan ? `${email} (${plan})` : email
  const plat = formatPlatformDisplayLabel(a.platform || normalizeVmKind(a).platform)
  return plan ? `${plat} (${plan})` : plat
}

export function summarizePoolOverviewText(pool = {}) {
  const accounts = Array.isArray(pool?.accounts) ? pool.accounts : []
  const total = Number(pool?.count ?? accounts.length) || 0
  if (!total) return ''
  const available =
    pool?.available != null
      ? Number(pool.available)
      : accounts.filter((a) => a?.state === 'valid' || a?.usable === true).length
  return `${available}/${total} 可用`
}

export function resolveAccountIssueAt(v = {}) {
  if (!v || typeof v !== 'object') return null
  const candidates = [
    v.issue_at,
    v.revoked_at,
    v.invalid_at,
    v.refresh_error_at,
    v.unschedulable_at,
    v.unschedulable?.at,
    v.restriction?.at,
    v.availability?.probed_at,
    v.availability?.since,
    v.last_probe?.at,
    v.worker_credential?.observed_at,
    v.updated_at,
    v.last_checked_at,
    v.refreshed_at,
  ]
  for (const c of candidates) {
    if (!c) continue
    if (typeof c === 'number' && Number.isFinite(c) && c > 0) return new Date(c).toISOString()
    const ms = Date.parse(String(c))
    if (Number.isFinite(ms)) return new Date(ms).toISOString()
  }
  return null
}

export function normalizeProviderKey(raw) {
  const s = String(raw || '')
    .trim()
    .toLowerCase()
  if (!s) return 'anthropic'
  if (
    s === 'openai' ||
    s === 'codex' ||
    s === 'codex_vm' ||
    s === 'openai_oauth' ||
    s === 'gpt' ||
    s === 'chatgpt' ||
    s.includes('openai') ||
    s.includes('codex')
  ) {
    return 'openai'
  }
  if (
    s === 'google' ||
    s === 'gemini' ||
    s === 'gemini_env' ||
    s === 'agy' ||
    s === 'antigravity' ||
    s.includes('google') ||
    s.includes('gemini')
  ) {
    return 'google'
  }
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
  const key = hasToken ? String(av.key || cred.key || (v.usable === false ? 'bad' : 'ok')) : 'none'
  const reason = String(av.reason || cred.reason || v.reason || '')
  const statusText = String(av.text || cred.text || v.status || '')
  const blob = [reason, statusText, v.schedule_disabled_reason, v.worker_credential?.last_error]
    .filter(Boolean)
    .join(' ')

  const isTwoStateAvailable = v.availability_state === 'available'
  const isTwoStateRestricted = isTwoStateAvailable && (v.restricted === true || (v.restrict_reasons?.length ?? 0) > 0)
  const isLimited =
    hasToken &&
    (isTwoStateRestricted ||
      key === 'quota' ||
      key === 'cool' ||
      key === 'warn' ||
      key === 'caution' ||
      key === 'rest' ||
      (av.usable == null && v.limited === true))
  const explicitBad = v.revoked === true || v.invalid === true || (av.usable == null && v.usable === false)
  const isValid =
    hasToken &&
    !explicitBad &&
    ((isTwoStateAvailable && !isLimited) || key === 'ok' || key === 'drain' || (av.usable === true && !isLimited))
  const isPermanentBan = PERMANENT_BAN_RE.test(blob) || (v.unavailable_reasons || []).includes('permanent_ban')
  const isRevoked =
    Boolean(v.revoked) ||
    (hasToken && !isValid && !isLimited && (CREDENTIAL_REFRESH_FAIL.test(blob) || /吊销|revoke/i.test(blob)))
  const isInvalid = Boolean(v.invalid) || (!isValid && !isLimited)
  const isRecoverable = isLimited || (hasToken && isInvalid && !isPermanentBan && !isRevoked && key !== 'off')

  const issueAt = isRevoked || isInvalid ? resolveAccountIssueAt(v) : null
  const probedAtMs = Date.parse(issueAt || av.probed_at || v.last_probe?.at || v.refreshed_at || '')
  const fallbackTodayRevoked =
    Boolean(v.today_revoked) || (isRevoked && Number.isFinite(probedAtMs) && probedAtMs >= dayStartMs)
  const platform = normalizeProviderKey(v.platform || normalizeVmKind(v).platform)
  const plan = resolveAccountPlanLabel({ ...v, platform })

  return {
    id: v.id || null,
    platform,
    plan,
    hasToken,
    isValid,
    isLimited,
    isInvalid,
    isRevoked,
    isRecoverable,
    isAutoCooldown: isLimited,
    isReauthRecoverable: isRecoverable && !isLimited,
    fallbackTodayRevoked,
    issueAt,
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
  const isPermanent = Boolean(
    restriction?.permanent ||
      PERMANENT_BAN_RE.test(restrictionReason) ||
      (env.unavailable_reasons || []).includes('permanent_ban'),
  )
  const isAuthorized = authState === 'authorized' || (env.enabled !== false && env.healthy !== false && !authState)

  const quotaAllExhausted =
    Boolean(env.quota_exhausted) ||
    String(env.quota_status || '').toLowerCase() === 'exhausted' ||
    String(env.quota_status?.state || '').toLowerCase() === 'exhausted' ||
    (acc.quota_summary && acc.quota_summary.all_exhausted === true)

  const isInCooldown =
    Boolean(restriction && !isPermanent) &&
    (restrictionReason === 'in_cooldown' ||
      restrictionReason === 'probe_in_flight' ||
      restrictionReason === 'rate_limited_429' ||
      restrictionReason === 'quota_gate_reached' ||
      restriction?.kind === 'cooldown' ||
      restriction?.kind === 'rate_limit')

  const isTwoStateAvailable = env.availability_state === 'available'
  const isTwoStateUnavailable = env.availability_state === 'unavailable'
  const isTwoStateRestricted =
    isTwoStateAvailable && (env.restricted === true || (env.restrict_reasons?.length ?? 0) > 0)
  const isUnschedulable =
    (isTwoStateUnavailable || (env.schedulable === false && !isTwoStateAvailable)) &&
    !isInCooldown &&
    !quotaAllExhausted
  const hasToken = authState !== 'none' && authState !== 'unauthorized'

  let state = 'valid'
  if (!isAuthorized || isPermanent || isUnschedulable) {
    state = 'invalid'
  } else if (isTwoStateRestricted || isInCooldown || quotaAllExhausted) {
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

const _schemaCapsCache = new WeakMap()

const EMPTY_SCHEMA_CAPS = Object.freeze({
  hasSlotIdentities: false,
  hasCredentialLifecycles: false,
  hasRequestAttempts: false,
  hasUsageUpstreamType: false,
})

function buildCapsFromProbe(tblRows, colRows, isPg) {
  const tables = new Set((tblRows || []).map((r) => String(r?.table_name || '')).filter(Boolean))
  const hasUsageUpstreamType = isPg
    ? (colRows || []).some((r) => r?.column_name === 'upstream_type')
    : (colRows || []).some((r) => r?.name === 'upstream_type')
  return Object.freeze({
    hasSlotIdentities: tables.has('slot_identities'),
    hasCredentialLifecycles: tables.has('credential_lifecycles'),
    hasRequestAttempts: tables.has('request_attempts'),
    hasUsageUpstreamType,
  })
}

function probeSchemaCapsSync(conn) {
  if (!conn || typeof conn !== 'object') return EMPTY_SCHEMA_CAPS
  const cached = _schemaCapsCache.get(conn)
  if (cached) return cached
  const isPg = conn.engine === 'postgres'
  const tblSql = isPg
    ? `SELECT table_name FROM information_schema.tables
       WHERE table_schema = current_schema()
         AND table_name IN ('slot_identities', 'credential_lifecycles', 'request_attempts')`
    : `SELECT name AS table_name FROM sqlite_master
       WHERE type = 'table'
         AND name IN ('slot_identities', 'credential_lifecycles', 'request_attempts')`
  const colSql = isPg
    ? `SELECT column_name FROM information_schema.columns
       WHERE table_schema = current_schema()
         AND table_name = 'usage_logs'
         AND column_name = 'upstream_type'`
    : `PRAGMA table_info(usage_logs)`
  const tblRows = conn.prepare(tblSql).all()
  const colRows = conn.prepare(colSql).all()
  const caps = buildCapsFromProbe(tblRows, colRows, isPg)
  _schemaCapsCache.set(conn, caps)
  return caps
}

async function readRowsOffThread(dbArg, sql, params = []) {
  const conn = dbArg || getDb()
  if (!dbArg && isDbOpen() && conn === getDb()) {
    if (conn?.engine === 'postgres') {
      const pgPool = getPgPool()
      if (pgPool) {
        const translated = translateSqliteToPg(sql)
        if (translated.special?.kind === 'noop') return []
        if (translated.special?.kind === 'static') return translated.special.rows
        const res = await pgPool.query(translated.sql, sanitizePgParams(params))
        return res.rows
      }
    } else if (usagePoolEnabled()) {
      try {
        return await readAll(sql, params)
      } catch {}
    }
  }
  return conn.prepare(sql).all(...params)
}

async function probeSchemaCapsAsync(dbArg) {
  const conn = dbArg || getDb()
  if (!conn || typeof conn !== 'object') return EMPTY_SCHEMA_CAPS
  const cached = _schemaCapsCache.get(conn)
  if (cached) return cached
  const isPg = conn.engine === 'postgres'
  const tblSql = isPg
    ? `SELECT table_name FROM information_schema.tables
       WHERE table_schema = current_schema()
         AND table_name IN ('slot_identities', 'credential_lifecycles', 'request_attempts')`
    : `SELECT name AS table_name FROM sqlite_master
       WHERE type = 'table'
         AND name IN ('slot_identities', 'credential_lifecycles', 'request_attempts')`
  const colSql = isPg
    ? `SELECT column_name FROM information_schema.columns
       WHERE table_schema = current_schema()
         AND table_name = 'usage_logs'
         AND column_name = 'upstream_type'`
    : `PRAGMA table_info(usage_logs)`
  const [tblRows, colRows] = await Promise.all([readRowsOffThread(dbArg, tblSql), readRowsOffThread(dbArg, colSql)])
  const caps = buildCapsFromProbe(tblRows, colRows, isPg)
  _schemaCapsCache.set(conn, caps)
  return caps
}

// Only confirmed Codex overloads are written with this scope. Query by completion
// time: a long stream may have started before the notification window.
export async function queryAccountOverloadBursts({ db = null, sinceIso, untilIso, threshold }) {
  // Node writes a dedicated receipt with a hashed account_id. Rust tags an existing
  // attempt and keeps its original account_id for diagnostics. Never group by that raw ID.
  const rows = await readRowsOffThread(
    db,
    `SELECT COALESCE(error_details_json::json->>'overload_account', account_id) AS account_id,
         MIN(error_details_json::json->>'slot_label') AS label, MIN(vm_id) AS slot_id,
         COUNT(DISTINCT vm_id) AS slots, COUNT(*) AS attempts,
         COUNT(DISTINCT request_id) AS requests, MAX(completed_at) AS last_at
    FROM request_attempts
    WHERE error_scope = 'codex_upstream_overload' AND completed_at > ? AND completed_at <= ?
    GROUP BY 1 HAVING COUNT(*) >= ?
    ORDER BY COUNT(*) DESC, 1`,
    [sinceIso, untilIso, threshold],
  )
  return rows.map(({ label, slot_id, ...row }) => ({
    ...row,
    slot_label: safeSlotAlias(label) || safeSlotAlias(slot_id),
  }))
}

const TODAY_REVOKED_SQL = `SELECT provider, COUNT(DISTINCT credential_key) AS revoked_cnt
  FROM credential_lifecycles
  WHERE status IN ('revoked', 'banned') AND ended_at >= ?
  GROUP BY provider`

function reduceTodayRevokedRows(rows) {
  const out = { anthropic: 0, openai: 0, google: 0 }
  for (const row of rows || []) {
    const key = normalizeProviderKey(row.provider)
    out[key] = (out[key] || 0) + Number(row.revoked_cnt || 0)
  }
  return out
}

export function queryTodayRevokedByPlatform({ db = null, dayStartIso }) {
  try {
    const conn = db || getDb()
    const caps = probeSchemaCapsSync(conn)
    if (!caps.hasCredentialLifecycles) return null
    const rows = conn.prepare(TODAY_REVOKED_SQL).all(dayStartIso)
    return reduceTodayRevokedRows(rows)
  } catch {
    return null
  }
}

export async function queryTodayRevokedByPlatformAsync({ db = null, dayStartIso }) {
  try {
    const caps = await probeSchemaCapsAsync(db)
    if (!caps.hasCredentialLifecycles) return null
    const rows = await readRowsOffThread(db, TODAY_REVOKED_SQL, [dayStartIso])
    return reduceTodayRevokedRows(rows)
  } catch {
    return null
  }
}

function qualifyPred(pred, alias = 'u') {
  return pred.replace(/\bstatus\b/g, `${alias}.status`).replace(/\berror_code\b/g, `${alias}.error_code`)
}

function makeEmptyPeriodStats(sinceIso, label) {
  return {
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
}

function buildUsagePeriodSql(caps) {
  const errPred = qualifyPred(ERROR_PRED, 'u')
  const slaErrPred = qualifyPred(SLA_ERROR_PRED, 'u')
  const slotBranches = caps.hasSlotIdentities
    ? `WHEN si.provider = 'anthropic' THEN 'anthropic'
           WHEN si.provider = 'openai' THEN 'openai'
           WHEN si.provider = 'gemini' THEN 'google'`
    : ''
  const upstreamBranches = caps.hasUsageUpstreamType
    ? `WHEN LOWER(COALESCE(u.upstream_type, '')) IN ('google', 'gemini', 'craggemini', 'agy') THEN 'google'
           WHEN LOWER(COALESCE(u.upstream_type, '')) IN ('openai', 'codex') THEN 'openai'
           WHEN LOWER(COALESCE(u.upstream_type, '')) IN ('anthropic', 'claude') THEN 'anthropic'`
    : ''
  const slotJoin = caps.hasSlotIdentities ? 'LEFT JOIN slot_identities si ON si.slot_id = u.vm_id' : ''
  return `SELECT
         CASE
           ${slotBranches}
           ${upstreamBranches}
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
       ${slotJoin}
       WHERE u.created_at >= ?
       GROUP BY 1`
}

function buildAnthropic400AttemptsSql(caps) {
  const slotJoin = caps.hasSlotIdentities ? 'LEFT JOIN slot_identities si ON si.slot_id = ra.vm_id' : ''
  const slotCond = caps.hasSlotIdentities ? "si.provider = 'anthropic' OR " : ''
  return `SELECT COUNT(*) AS cnt
    FROM request_attempts ra
    ${slotJoin}
    WHERE ra.started_at >= ?
      AND ra.upstream_status = 400
      AND (
        ${slotCond}LOWER(COALESCE(ra.model, '')) LIKE 'claude%'
        OR LOWER(COALESCE(ra.model, '')) LIKE '%sonnet%'
        OR LOWER(COALESCE(ra.model, '')) LIKE '%opus%'
        OR LOWER(COALESCE(ra.model, '')) LIKE '%haiku%'
        OR LOWER(COALESCE(ra.model, '')) LIKE '%fable%'
      )`
}

function reducePeriodStats({ sinceIso, label, usageRows, raRow = null }) {
  const out = makeEmptyPeriodStats(sinceIso, label)
  for (const row of usageRows || []) {
    const p = normalizeProviderKey(row.provider)
    const reqs = Number(row.requests || 0)
    const cost = Number(row.total_cost || 0)
    const errs = Number(row.errors || 0)
    const slaErrs = Number(row.sla_errors || 0)
    out.requests_total += reqs
    out.requests_by_platform[p] += reqs
    out.cost_total += cost
    out.cost_by_platform[p] += cost
    out.errors_total += errs
    out.errors_by_platform[p] += errs
    out.sla_errors_total += slaErrs
    out.sla_errors_by_platform[p] += slaErrs
    out.status_429 += Number(row.status_429 || 0)
    out.status_529 += Number(row.status_529 || 0)
    out.status_5xx += Number(row.status_5xx || 0)
    if (p === 'anthropic') {
      out.anthropic_400.risk_audit += Number(row.audit_400 || 0)
      out.anthropic_400.downstream_total += Number(row.downstream_400 || 0)
    }
  }

  out.cost_total = Number(out.cost_total.toFixed(4))
  for (const p of PLATFORMS) {
    out.cost_by_platform[p] = Number(out.cost_by_platform[p].toFixed(4))
  }
  if (out.requests_total > 0) {
    out.sla_pct = Number((((out.requests_total - out.sla_errors_total) / out.requests_total) * 100).toFixed(2))
  }

  out.anthropic_400.upstream_total = Math.max(Number(raRow?.cnt || 0), out.anthropic_400.risk_audit)
  return out
}

export function queryPeriodStats({ db = null, sinceIso, label = '今日', includeAnthropic400 = true }) {
  try {
    const conn = db || getDb()
    const caps = probeSchemaCapsSync(conn)
    const usageRows = conn.prepare(buildUsagePeriodSql(caps)).all(sinceIso)
    let raRow = null
    if (includeAnthropic400 && caps.hasRequestAttempts) {
      try {
        raRow = conn.prepare(buildAnthropic400AttemptsSql(caps)).get(sinceIso)
      } catch {}
    }
    return reducePeriodStats({ sinceIso, label, usageRows, raRow })
  } catch {
    return makeEmptyPeriodStats(sinceIso, label)
  }
}

export async function queryPeriodStatsAsync({ db = null, sinceIso, label = '今日', includeAnthropic400 = true }) {
  try {
    const caps = await probeSchemaCapsAsync(db)
    const usagePromise = readRowsOffThread(db, buildUsagePeriodSql(caps), [sinceIso])
    const raPromise =
      includeAnthropic400 && caps.hasRequestAttempts
        ? readRowsOffThread(db, buildAnthropic400AttemptsSql(caps), [sinceIso])
            .then((rows) => rows?.[0] || null)
            .catch(() => null)
        : Promise.resolve(null)
    const [usageRows, raRow] = await Promise.all([usagePromise, raPromise])
    return reducePeriodStats({ sinceIso, label, usageRows, raRow })
  } catch {
    return makeEmptyPeriodStats(sinceIso, label)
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

  // Cold-start fallback: count last 60s from usage_logs off the main thread (skip request_attempts 400 scan)
  if (!gotFromCache) {
    try {
      const sinceIso = new Date(now - 60_000).toISOString()
      const recent = await queryPeriodStatsAsync({ db, sinceIso, label: '1m', includeAnthropic400: false })
      for (const p of PLATFORMS) {
        byPlatform[p] = recent.requests_by_platform[p] || 0
      }
    } catch {}
  }

  const total = byPlatform.anthropic + byPlatform.openai + byPlatform.google
  return { total, by_platform: byPlatform }
}

export function collectServerSnapshot({
  hostStatsFn = null,
  localDiskFn = null,
  localDisksFn = null,
  clusterManager = null,
} = {}) {
  const nodes = []
  try {
    const localHost = typeof hostStatsFn === 'function' ? hostStatsFn() : null
    const localDisk = typeof localDiskFn === 'function' ? localDiskFn() : null
    const rawDisks =
      Array.isArray(localHost?.disks) && localHost.disks.length
        ? localHost.disks
        : typeof localDisksFn === 'function'
          ? localDisksFn()
          : []
    const fallbackDiskPct =
      localDisk?.disk_pct != null ? Number(localDisk.disk_pct) : localDisk?.pct != null ? Number(localDisk.pct) : null
    const disks = (Array.isArray(rawDisks) ? rawDisks : [])
      .filter((d) => d && d.pct != null)
      .map((d) => ({
        mount: String(d.mount || '/'),
        total: d.total != null ? Number(d.total) : null,
        used: d.used != null ? Number(d.used) : null,
        pct: Number(d.pct),
      }))
    if (!disks.length && fallbackDiskPct != null) {
      disks.push({
        mount: '/',
        total: localDisk?.disk_total != null ? Number(localDisk.disk_total) : null,
        used: localDisk?.disk_used != null ? Number(localDisk.disk_used) : null,
        pct: fallbackDiskPct,
      })
    }
    const maxDiskPct = disks.length ? Math.max(...disks.map((d) => d.pct)) : Number(fallbackDiskPct ?? 0)
    if (localHost) {
      nodes.push({
        id: 'local',
        name: 'local',
        local: true,
        online: true,
        stale: false,
        cpu_pct: Number(localHost.cpu_pct ?? 0),
        mem_pct: Number(localHost.mem_pct ?? 0),
        disk_pct: Number(maxDiskPct),
        ...(disks.length ? { disks } : {}),
      })
    }
  } catch {}

  if (clusterManager && typeof clusterManager.list === 'function') {
    try {
      const listed = clusterManager.list() || []
      for (const node of listed) {
        if (!node || node.local) continue
        const h = node.health?.host || {}
        const disks = Array.isArray(h.disks)
          ? h.disks
              .filter((d) => d && d.pct != null)
              .map((d) => ({
                mount: String(d.mount || '/'),
                total: d.total != null ? Number(d.total) : null,
                used: d.used != null ? Number(d.used) : null,
                pct: Number(d.pct),
              }))
          : []
        const diskPct = disks.length
          ? Math.max(Number(h.disk_pct ?? 0), ...disks.map((d) => d.pct))
          : Number(h.disk_pct ?? 0)
        nodes.push({
          id: String(node.id || node.name || 'node'),
          name: String(node.name || node.id || 'node'),
          local: false,
          online: node.online !== false && node.status !== 'offline',
          stale: Boolean(node.stale || node.health?.stale),
          cpu_pct: Number(h.cpu_pct ?? 0),
          mem_pct: Number(h.mem_pct ?? 0),
          disk_pct: diskPct,
          ...(disks.length ? { disks } : {}),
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
      const issueAccounts = (snapshot?.issue_accounts || []).filter((a) => a.platform === p).slice(0, 8)
      const label = formatPlatformDisplayLabel(p)
      signals.push({
        fingerprint: `pool_empty:${p}`,
        event_type: 'platform_pool_empty',
        severity: 'p0',
        platform: p,
        title: `${label} 账号池无可用账号`,
        value: info.with_token,
        debounce_sec: 30,
        cooldown_sec: Math.max(300, Number(cfg?.cooldown_sec || 1800)),
        repeat_on_cooldown: false,
        issue_accounts: issueAccounts,
        details: [`有效账号 0 / 受限 ${info.limited} / 无效 ${info.invalid} / 可恢复 ${info.recoverable}`],
      })
    } else if (eventsCfg.pool_low !== false && info.valid < minAvailable) {
      const label = formatPlatformDisplayLabel(p)
      signals.push({
        fingerprint: `pool_low:${p}`,
        event_type: 'platform_pool_low',
        severity: 'p1',
        platform: p,
        title: `${label} 有效账号低于阈值`,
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

  if (eventsCfg.account_upstream_error_burst === true) {
    for (const row of snapshot?.account_overload_bursts || []) {
      if (!/^[a-f0-9]{64}$/.test(row.account_id)) continue
      const short = row.account_id.slice(0, 8)
      const label = row.slot_label || `账号 #${short}`
      signals.push({
        fingerprint: `account_upstream_error_burst:openai:${row.account_id}`,
        event_type: 'account_upstream_error_burst',
        platform: 'openai',
        severity: 'p1',
        title: `GPT 账号上游过载 · ${label}`,
        debounce_sec: 0,
        repeat_on_cooldown: false,
        supports_recovery: false,
        // Report the count in details, not as an escalation value: one card per incident.
        details: [
          `近 ${th.account_error_window_min ?? 5} 分钟：${row.attempts} 次上游过载，涉及 ${row.requests} 个请求（阈值 ${th.account_error_threshold ?? 5} 次）。`,
          `账号 #${short} · 涉及 ${row.slots} 个槽位 · 最近一次 ${row.last_at}`,
        ],
      })
    }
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
          const diskText =
            Array.isArray(node.disks) && node.disks.length
              ? `DISK ${node.disks.map((d) => `${d.mount} ${Math.round(d.pct)}%`).join(' · ')}`
              : `DISK ${Math.round(node.disk_pct)}%`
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
              `${c.label} ${c.val.toFixed(1)}%（阈值 ${c.th}%）· CPU ${Math.round(node.cpu_pct)}% · MEM ${Math.round(node.mem_pct)}% · ${diskText}`,
            ],
          })
        }
      }
    }
  }

  // 5. Expiry alerts (subscriptions, managed API keys, CRAG licenses)
  const tz = cfg?.timezone || 'Asia/Shanghai'
  const expiry = snapshot?.expiry || {}

  const subWarnDays = Math.max(1, Number(th.subscription_expiry_warn_days ?? 7))
  if (eventsCfg.subscription_expiring !== false) {
    for (const item of expiry.subscriptions || []) {
      const expiresAtMs = parseExpiryTimestampMs(item?.expires_at_ms ?? item?.expires_at, tz)
      if (expiresAtMs == null) continue
      const w = describeExpiryWindow(expiresAtMs, now, tz, subWarnDays)
      if (w.remainingMs > subWarnDays * EXPIRY_DAY_MS) continue
      const plat = item.platform || 'system'
      const label = String(item.label || item.id || '账号')
      const severity = w.isExpired || w.remainingMs <= EXPIRY_URGENT_DAYS * EXPIRY_DAY_MS ? 'p1' : 'p2'
      signals.push({
        fingerprint: `subscription_expiring:${plat}:${item.id || label}`,
        event_type: 'subscription_expiring',
        severity,
        platform: plat,
        title: w.isExpired ? `账号订阅已到期 · ${label}` : `账号订阅即将到期 · ${label}`,
        value: w.isExpired ? 0 : w.remainingDays,
        debounce_sec: 0,
        cooldown_sec: 86400,
        repeat_on_cooldown: !w.isExpired,
        stale_expired: w.isStale,
        supports_recovery: true,
        details: [`${formatPlatformDisplayLabel(plat)} · ${label} · ${w.timingText}`],
      })
    }
  }

  const keyWarnDays = Math.max(1, Number(th.api_key_expiry_warn_days ?? 7))
  if (eventsCfg.api_key_expiring !== false) {
    for (const item of expiry.api_keys || []) {
      const expiresAtMs = parseExpiryTimestampMs(item?.expires_at_ms ?? item?.expires_at, tz)
      if (expiresAtMs == null) continue
      const w = describeExpiryWindow(expiresAtMs, now, tz, keyWarnDays)
      if (w.remainingMs > keyWarnDays * EXPIRY_DAY_MS) continue
      const name = String(item.name || item.key_prefix || item.id || 'API Key')
      const prefixPart = item.key_prefix && item.key_prefix !== name ? ` (${item.key_prefix}…)` : ''
      const severity = w.isExpired || w.remainingMs <= EXPIRY_URGENT_DAYS * EXPIRY_DAY_MS ? 'p1' : 'p2'
      signals.push({
        fingerprint: `api_key_expiring:${item.id || name}`,
        event_type: 'api_key_expiring',
        severity,
        platform: 'system',
        title: w.isExpired ? `API Key 已到期 · ${name}` : `API Key 即将到期 · ${name}`,
        value: w.isExpired ? 0 : w.remainingDays,
        debounce_sec: 0,
        cooldown_sec: 86400,
        repeat_on_cooldown: !w.isExpired,
        stale_expired: w.isStale,
        supports_recovery: true,
        details: [`密钥 ${name}${prefixPart} · ${w.timingText}`],
      })
    }
  }

  const cragWarnDays = Math.max(1, Number(th.crag_license_expiry_warn_days ?? 14))
  if (eventsCfg.crag_license_expiring !== false) {
    for (const item of expiry.crag_licenses || []) {
      const expiresAtMs = parseExpiryTimestampMs(item?.expires_at_ms ?? item?.expires_at, tz)
      if (expiresAtMs == null) continue
      const w = describeExpiryWindow(expiresAtMs, now, tz, cragWarnDays)
      if (w.remainingMs > cragWarnDays * EXPIRY_DAY_MS) continue
      const label = String(item.label || item.license_id || item.id || 'CRAG')
      const vmIds = Array.isArray(item.vm_ids) ? item.vm_ids : []
      const scopePart = vmIds.length
        ? ` · 影响槽位 ${vmIds.length} 个（${vmIds.slice(0, 4).join(', ')}${vmIds.length > 4 ? '…' : ''}）`
        : ''
      const severity = w.isExpired ? 'p0' : w.remainingMs <= EXPIRY_URGENT_DAYS * EXPIRY_DAY_MS ? 'p1' : 'p2'
      signals.push({
        fingerprint: `crag_license_expiring:${item.license_id || item.id || label}`,
        event_type: 'crag_license_expiring',
        severity,
        platform: 'anthropic',
        title: w.isExpired ? `CRAG 授权已到期 · ${label}` : `CRAG 授权即将到期 · ${label}`,
        value: w.isExpired ? 0 : w.remainingDays,
        debounce_sec: 0,
        cooldown_sec: 86400,
        repeat_on_cooldown: !w.isExpired,
        supports_recovery: true,
        details: [`CRAG 授权 ${label}${scopePart} · ${w.timingText}`],
      })
    }
  }

  return signals
}

const EXPIRY_DAY_MS = 86_400_000
const EXPIRY_DATE_ONLY_RE = /^(\d{4})-(\d{2})-(\d{2})$/
const EXPIRY_URGENT_DAYS = 3
// An item that expired longer ago than this and was never alerted is not announced on first sight.
const EXPIRY_STALE_GRACE_DAYS = 1

function zoneOffsetMs(ms, timeZone) {
  const parts = new Intl.DateTimeFormat('en-US', {
    timeZone,
    hourCycle: 'h23',
    year: 'numeric',
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
  }).formatToParts(new Date(ms))
  const get = (t) => Number(parts.find((x) => x.type === t)?.value)
  return (
    Date.UTC(get('year'), get('month') - 1, get('day'), get('hour'), get('minute'), get('second')) - (ms - (ms % 1000))
  )
}

// A date-only value is "valid through the end of that calendar day" in the notify time zone,
// the same reading the panel gives it; Date.parse alone would roll 02-30 over into March.
function endOfCalendarDayMs(year, month, day, timeZone) {
  const wall = Date.UTC(year, month - 1, day, 23, 59, 59, 999)
  const check = new Date(wall)
  if (check.getUTCFullYear() !== year || check.getUTCMonth() !== month - 1) return null
  try {
    const first = wall - zoneOffsetMs(wall, timeZone)
    return wall - zoneOffsetMs(first, timeZone)
  } catch {
    return wall
  }
}

export function parseExpiryTimestampMs(value, timeZone = 'Asia/Shanghai') {
  if (value == null || value === '') return null
  if (typeof value === 'number' && Number.isFinite(value)) {
    if (value <= 0) return null
    return value < 1e12 ? Math.trunc(value * 1000) : Math.trunc(value)
  }
  if (typeof value === 'string') {
    const trimmed = value.trim()
    if (!trimmed) return null
    const dateOnly = EXPIRY_DATE_ONLY_RE.exec(trimmed)
    if (dateOnly) return endOfCalendarDayMs(Number(dateOnly[1]), Number(dateOnly[2]), Number(dateOnly[3]), timeZone)
    const ms = Date.parse(trimmed)
    return Number.isFinite(ms) ? ms : null
  }
  return null
}

function formatExpiryDateLabel(ms, timeZone = 'Asia/Shanghai') {
  try {
    const parts = new Intl.DateTimeFormat('en-CA', {
      timeZone,
      year: 'numeric',
      month: '2-digit',
      day: '2-digit',
    }).formatToParts(new Date(ms))
    const get = (t) => parts.find((x) => x.type === t)?.value || '00'
    return `${get('year')}-${get('month')}-${get('day')}`
  } catch {
    return new Date(ms).toISOString().slice(0, 10)
  }
}

function describeExpiryWindow(expiresAtMs, now, timeZone, warnDays) {
  const remainingMs = expiresAtMs - now
  const isExpired = remainingMs <= 0
  const remainingDays = isExpired ? 0 : Math.max(1, Math.ceil(remainingMs / EXPIRY_DAY_MS))
  const overdueDays = isExpired ? Math.max(0, Math.floor(-remainingMs / EXPIRY_DAY_MS)) : 0
  const dateLabel = formatExpiryDateLabel(expiresAtMs, timeZone)
  const timingText = isExpired
    ? overdueDays > 0
      ? `已过期 ${overdueDays} 天（到期日 ${dateLabel}）`
      : `已到期（到期日 ${dateLabel}）`
    : `剩余 ${remainingDays} 天（到期日 ${dateLabel}，预警阈值 ${warnDays} 天）`
  const isStale = isExpired && -remainingMs > EXPIRY_STALE_GRACE_DAYS * EXPIRY_DAY_MS
  return { remainingMs, isExpired, isStale, remainingDays, overdueDays, dateLabel, timingText }
}

export async function collectExpirySnapshot({
  vmList = [],
  geminiEnvs = [],
  geminiSlotPrefs = null,
  apiKeyStore = null,
  apiKeys = null,
  cragLicenses = null,
  cragLicensesFn = null,
  dayStartMs = 0,
  timeZone = 'Asia/Shanghai',
  events = {},
} = {}) {
  const subscriptions = []
  const seenSubKeys = new Set()

  const wantSubscriptions = events.subscription_expiring !== false
  for (const vm of wantSubscriptions ? vmList || [] : []) {
    if (!vm || vm.enabled === false || String(vm.status || '').toLowerCase() === 'deleted') continue
    const rawExpiry =
      vm.subscription_expires_at ?? vm.claude?.subscription_expires_at ?? vm.codex?.subscription_expires_at
    const expiresAtMs = parseExpiryTimestampMs(rawExpiry, timeZone)
    if (expiresAtMs == null) continue
    const c = classifyVmForPlatform(vm, dayStartMs)
    const email = String(vm?.email || vm?.claude?.email || vm?.codex?.email || '').trim() || null
    const id = String(vm.id || vm.name || email || subscriptions.length)
    const dedupKey = `${c.platform}:${id}`
    if (seenSubKeys.has(dedupKey)) continue
    seenSubKeys.add(dedupKey)
    const label = formatCompactAccountLabel({
      email,
      platform: c.platform,
      plan: c.plan,
      name: vm.name,
      id: vm.id,
    })
    subscriptions.push({
      id,
      label: label || String(vm.name || vm.id || id),
      platform: c.platform,
      expires_at: typeof rawExpiry === 'string' ? rawExpiry : new Date(expiresAtMs).toISOString(),
      expires_at_ms: expiresAtMs,
    })
  }

  for (const env of wantSubscriptions ? geminiEnvs || [] : []) {
    if (!env || String(env.auth_state || '').toLowerCase() === 'disabled') continue
    let rawExpiry = env.subscription_expires_at ?? null
    if (!rawExpiry && geminiSlotPrefs && typeof geminiSlotPrefs.get === 'function' && env.id) {
      try {
        const slotPref = geminiSlotPrefs.get(env.id)
        const currentAccount = normalizeSubscriptionAccountKey(
          env?.account?.email || env?.email || env?.account_id || env?.id,
        )
        const resolved = resolveEffectiveSubscriptionExpiry({
          manualAt: slotPref?.subscription_expires_at ?? null,
          manualAccount: slotPref?.subscription_expires_account ?? null,
          currentAccount,
          oauthAt: null,
        })
        rawExpiry = resolved.subscription_expires_at
      } catch {}
    }
    const expiresAtMs = parseExpiryTimestampMs(rawExpiry, timeZone)
    if (expiresAtMs == null) continue
    const id = String(env.id || env.email || env.account?.email || subscriptions.length)
    const dedupKey = `google:${id}`
    if (seenSubKeys.has(dedupKey)) continue
    seenSubKeys.add(dedupKey)
    const email = String(env?.email || env?.account?.email || '').trim() || null
    const plan = resolveAccountPlanLabel({ ...env, platform: 'google' })
    const label = formatCompactAccountLabel({ email, platform: 'google', plan })
    subscriptions.push({
      id,
      label: label || id,
      platform: 'google',
      expires_at: typeof rawExpiry === 'string' ? rawExpiry : new Date(expiresAtMs).toISOString(),
      expires_at_ms: expiresAtMs,
    })
  }

  let rawKeys = Array.isArray(apiKeys) ? apiKeys : null
  if (!rawKeys && apiKeyStore && events.api_key_expiring !== false) {
    try {
      rawKeys =
        typeof apiKeyStore.listAsync === 'function'
          ? await apiKeyStore.listAsync({ reveal: false })
          : typeof apiKeyStore.list === 'function'
            ? apiKeyStore.list({ reveal: false })
            : []
    } catch {
      rawKeys = []
    }
  }
  const apiKeyItems = []
  for (const key of rawKeys || []) {
    if (!key) continue
    if (String(key.status || 'active').toLowerCase() !== 'active') continue
    const expiresAtMs = parseExpiryTimestampMs(key.expires_at, timeZone)
    if (expiresAtMs == null) continue
    const id = String(key.id || key.key_prefix || key.name || apiKeyItems.length)
    apiKeyItems.push({
      id,
      name: String(key.name || key.key_prefix || id),
      key_prefix: key.key_prefix ? String(key.key_prefix) : null,
      expires_at: typeof key.expires_at === 'string' ? key.expires_at : new Date(expiresAtMs).toISOString(),
      expires_at_ms: expiresAtMs,
    })
  }

  let rawLicenses = Array.isArray(cragLicenses) ? cragLicenses : null
  if (!rawLicenses && typeof cragLicensesFn === 'function' && events.crag_license_expiring !== false) {
    try {
      rawLicenses = cragLicensesFn() || []
    } catch {
      rawLicenses = []
    }
  }
  const licenseGroups = new Map()
  for (const item of rawLicenses || []) {
    if (!item) continue
    const status = String(item.status || '').toLowerCase()
    if (status && status !== 'valid' && status !== 'expired') continue
    const expiresAtMs = parseExpiryTimestampMs(item.expires_at_ms ?? item.expires_at, timeZone)
    if (expiresAtMs == null) continue
    // A host subscription entitlement is one expiry for every seat, but each seat's license_id is
    // `<host>:<seat>`; group those by host so a renewal is one notice, not one per slot.
    const hostId = item.scope === 'host' ? String(item.host_id || '').trim() : ''
    const licenseId = hostId ? `host:${hostId.slice(0, 16)}` : String(item.license_id || '').trim() || null
    const groupKey = hostId
      ? `host:${hostId}`
      : licenseId || `exp:${expiresAtMs}:${String(item.vm_id || item.id || '')}`
    let group = licenseGroups.get(groupKey)
    if (!group) {
      group = {
        id: licenseId || String(item.vm_id || item.id || groupKey),
        license_id: licenseId,
        label: hostId
          ? `主机订阅 ${hostId.slice(0, 8)}`
          : licenseId || String(item.vm_name || item.vm_id || item.id || 'CRAG'),
        vm_ids: [],
        status: status || 'valid',
        valid: item.valid !== false && status !== 'expired',
        term: item.term ? String(item.term) : null,
        expires_at: new Date(expiresAtMs).toISOString(),
        expires_at_ms: expiresAtMs,
      }
      licenseGroups.set(groupKey, group)
    }
    const vmId = item.vm_id ? String(item.vm_id) : null
    if (vmId && !group.vm_ids.includes(vmId)) group.vm_ids.push(vmId)
    if (Array.isArray(item.vm_ids)) {
      for (const vid of item.vm_ids) {
        const s = String(vid || '').trim()
        if (s && !group.vm_ids.includes(s)) group.vm_ids.push(s)
      }
    }
  }
  const cragLicenseItems = Array.from(licenseGroups.values()).map((g) => ({
    ...g,
    slot_count: g.vm_ids.length,
  }))

  return {
    subscriptions,
    api_keys: apiKeyItems,
    crag_licenses: cragLicenseItems,
  }
}

/**
 * The CRAG license of every Claude slot, in the shape collectExpirySnapshot reads.
 * `getCragLicense(..., { initialize: false })` only reads license files (it never creates a device identity
 * or writes), but it does so synchronously for every slot, and a license only changes by a manual
 * activation, so the scan is reused for `ttlMs` instead of being repeated on every check.
 */
export function createCragLicenseScan({
  projectRoot,
  listVms,
  getVm,
  getCragLicense,
  isCodexVm,
  ttlMs = 300_000,
  now = Date.now,
}) {
  let cache = null
  return () => {
    const startedAt = now()
    if (cache && startedAt - cache.at < ttlMs) return cache.rows
    const rows = []
    for (const summary of listVms(projectRoot)) {
      if (!summary || isCodexVm(summary)) continue
      // The kernels panel reads the full record too: the list summary lacks fields the license check uses.
      const vm = getVm(projectRoot, summary.id)
      if (!vm) continue
      try {
        const { license } = getCragLicense(projectRoot, vm, { initialize: false })
        if (license && Number.isFinite(license.expires_at) && license.expires_at > 0) {
          rows.push({
            vm_id: vm.id,
            vm_name: vm.name || vm.id,
            license_id: license.license_id || null,
            scope: license.scope || null,
            host_id: license.host_id || null,
            status: license.status || null,
            valid: license.valid === true,
            expires_at: license.expires_at,
            term: license.term || null,
          })
        }
      } catch {}
    }
    cache = { at: startedAt, rows }
    return rows
  }
}

export async function collectOperationalSnapshot({
  baseSnapshot = null,
  vms = null,
  pools = null,
  geminiScheduler = null,
  geminiSlotPrefs = null,
  apiKeyStore = null,
  apiKeys = null,
  cragLicenses = null,
  cragLicensesFn = null,
  concurrency = null,
  hostStatsFn = null,
  localDiskFn = null,
  localDisksFn = null,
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

  const [todayRevokedByPlatform, daily, recent5m, recentA400Override, weekly, monthly, rpm, accountOverloadBursts] =
    await Promise.all([
      queryTodayRevokedByPlatformAsync({ db, dayStartIso }),
      queryPeriodStatsAsync({ db, sinceIso: dayStartIso, label: '今日' }),
      queryPeriodStatsAsync({ db, sinceIso: recent5mSinceIso, label: '近 5m' }),
      a400WindowMin === 5
        ? Promise.resolve(null)
        : queryPeriodStatsAsync({ db, sinceIso: a400SinceIso, label: `近 ${a400WindowMin}m` }),
      includeLongPeriods
        ? queryPeriodStatsAsync({ db, sinceIso: new Date(now - 7 * 86_400_000).toISOString(), label: '近 7 天' })
        : Promise.resolve(null),
      includeLongPeriods
        ? queryPeriodStatsAsync({ db, sinceIso: new Date(now - 30 * 86_400_000).toISOString(), label: '近 30 天' })
        : Promise.resolve(null),
      collectLiveRpm({ concurrency, db, now }),
      cfg.enabled === true && cfg.events?.account_upstream_error_burst === true
        ? queryAccountOverloadBursts({
            db,
            sinceIso: new Date(now - (cfg.thresholds?.account_error_window_min ?? 5) * 60000).toISOString(),
            untilIso: new Date(now).toISOString(),
            threshold: cfg.thresholds?.account_error_threshold ?? 5,
          }).catch(() => null) // Missing observations must not resolve a firing incident.
        : undefined,
    ])
  const recentA400Stats = recentA400Override || recent5m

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

  // Collect clean per-account projections (platform + plan + issue timestamps, NO slot prefix)
  // and scheduler pool membership summaries without leaking raw VM internals.
  const dayStartMs = Date.parse(dayStartIso)
  const classifiedById = new Map()
  const issueAccounts = []
  const pushAccountMeta = (id, item) => {
    if (id) classifiedById.set(String(id), item)
    if (item.revoked || item.invalid) {
      issueAccounts.push({
        platform: item.platform,
        plan: item.plan,
        email: item.email || null,
        revoked: item.revoked,
        invalid: item.invalid,
        status: item.revoked ? '已吊销' : '已失效',
        issue_at: item.issue_at,
      })
    }
  }
  for (const vm of vmList || []) {
    const c = classifyVmForPlatform(vm, dayStartMs)
    const email = String(vm?.email || vm?.claude?.email || vm?.codex?.email || '').trim() || null
    pushAccountMeta(vm?.id, {
      platform: c.platform,
      plan: c.plan,
      email,
      state: c.isValid ? 'valid' : c.isLimited ? 'limited' : 'invalid',
      revoked: c.isRevoked,
      invalid: c.isInvalid && !c.isRevoked,
      issue_at: c.issueAt,
    })
  }
  for (const env of geminiEnvs || []) {
    let restrictionInfo = null
    if (geminiScheduler && typeof geminiScheduler.environmentRestriction === 'function' && env?.id) {
      try {
        restrictionInfo = geminiScheduler.environmentRestriction(env.id, now)
      } catch {}
    }
    const c = classifyGeminiEnv(env, restrictionInfo, dayStartMs)
    const plan = resolveAccountPlanLabel({ ...env, platform: 'google' })
    const email = String(env?.email || env?.account?.email || '').trim() || null
    const issueAt =
      c.isInvalid || c.isRevoked ? resolveAccountIssueAt({ ...env, restriction: restrictionInfo?.restriction }) : null
    pushAccountMeta(env?.id, {
      platform: 'google',
      plan,
      email,
      state: c.isValid ? 'valid' : c.isLimited ? 'limited' : 'invalid',
      revoked: c.isRevoked,
      invalid: c.isInvalid && !c.isRevoked,
      issue_at: issueAt,
    })
  }
  issueAccounts.sort((a, b) => {
    const rankA = a.revoked ? 0 : 1
    const rankB = b.revoked ? 0 : 1
    if (rankA !== rankB) return rankA - rankB
    return (Date.parse(b.issue_at || '') || 0) - (Date.parse(a.issue_at || '') || 0)
  })

  const rawPools = Array.isArray(pools) ? pools : Array.isArray(baseSnapshot?.pools) ? baseSnapshot.pools : []
  const poolsSummary = rawPools
    .map((pool) => {
      const members = Array.isArray(pool?.all_members)
        ? pool.all_members
        : (pool?.member_ids || []).map((id) => ({ id, node_type: null }))
      const resolved = members
        .map((m) => {
          const hit = m?.id != null ? classifiedById.get(String(m.id)) : null
          if (hit) {
            return { platform: hit.platform, plan: hit.plan, email: hit.email || null, state: hit.state }
          }
          if (!m?.node_type) return null
          return {
            platform: normalizeProviderKey(m.node_type),
            plan: null,
            state: 'unknown',
          }
        })
        .filter(Boolean)
      return {
        name: String(pool?.name || pool?.slug || pool?.id || '默认池'),
        count: resolved.length,
        available: resolved.filter((a) => a.state === 'valid').length,
        accounts: resolved,
      }
    })
    .filter((p) => p.count > 0)

  const periods = { daily }
  if (includeLongPeriods) {
    periods.weekly = weekly
    periods.monthly = monthly
  }

  const servers = collectServerSnapshot({ hostStatsFn, localDiskFn, localDisksFn, clusterManager })
  const expiry = await collectExpirySnapshot({
    vmList,
    geminiEnvs,
    geminiSlotPrefs,
    apiKeyStore,
    apiKeys,
    cragLicenses,
    cragLicensesFn,
    dayStartMs,
    timeZone: tz,
    events: cfg?.events || {},
  })

  let efficiency24h = null
  if (auditRepo) {
    try {
      if (typeof auditRepo.getSummaryAsync === 'function') {
        efficiency24h = await auditRepo.getSummaryAsync({ range: '24h', now })
      } else if (typeof auditRepo.getSummary === 'function') {
        efficiency24h = auditRepo.getSummary({ range: '24h', now })
      }
    } catch {}
  }

  return copyNotifySnapshot(baseSnapshot, {
    at: new Date(now).toISOString(),
    platforms,
    issue_accounts: issueAccounts,
    pools_summary: poolsSummary,
    periods,
    rpm,
    recent_5m: recent5m,
    ...(accountOverloadBursts !== undefined && { account_overload_bursts: accountOverloadBursts }),
    anthropic_400_recent: recentA400Stats.anthropic_400,
    servers,
    expiry,
    efficiency_24h: efficiency24h,
  })
}
