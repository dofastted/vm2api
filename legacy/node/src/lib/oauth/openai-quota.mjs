/**
 * ChatGPT / Codex quota + rate-limit-reset-credit.
 * Upstream via slot SOCKS5 only, without auto-reset, spark shadow, or
 * agent-identity recovery.
 */
import crypto from 'node:crypto'
import { getVm, syncCodexQuotaSchedule, patchVmRecord } from '../vm/vm-registry.mjs'
import { isCodexVm } from '../vm/vm-kind.mjs'
import { isLocalEgressProxy } from '../vm/egress.mjs'
import { hostProxyUrlForVm } from '../vm/slot-host.mjs'
import {
  readCodexAccounts,
  upsertCodexAccount,
  persistCodexQuotaSnapshot,
  persistCodexCredentialState,
  markCodexGrantDead,
  getCodexSlotTrackers,
} from '../vm/codex-slot.mjs'
import {
  buildCodexUsageView,
  extraToCodexSnapshot,
  hasSpendableCodexCredits,
  normalizeCodexCredits,
  normalizeCodexLimits,
} from '../protocol/codex-usage.mjs'
import { CODEX_OAUTH_ORIGINATOR, makeProxyFetch, refreshCodexAccessToken } from '../protocol/codex-models.mjs'
import { callCodexAccountOp } from '../transport/codex-kernel-client.mjs'
import {
  getCodexKernelMode,
  getSharedCodexAccountGen,
  getSharedCodexKernelInfo,
  upsertSharedCodexAccount,
} from '../transport/codex-kernel-supervisor.mjs'
import { openaiIdentityFromJwt } from './openai-jwt.mjs'
import { expiresAtToMs } from './oauth-credentials.mjs'
import { withCredentialRefreshLock } from '../transport/go-worker-client.mjs'
import { codexQuotaWindowReason, isCodexSlotParked } from '../pool/codex-slot-pool.mjs'
import { activeHoursOf, evaluateActiveHours } from '../pool/active-hours.mjs'
import { isLeftoverQuotaScheduleOff, isQuotaWindowReason } from '../pool/availability.mjs'
import { proxyBlockedReason } from '../vm/proxy-policy.mjs'

export const CHATGPT_USAGE_URL = 'https://chatgpt.com/backend-api/wham/usage'
export const CHATGPT_RESET_CREDITS_URL = 'https://chatgpt.com/backend-api/wham/rate-limit-reset-credits'
export const CHATGPT_RESET_CONSUME_URL = `${CHATGPT_RESET_CREDITS_URL}/consume`
export const OPENAI_QUOTA_TIMEOUT_MS = 20_000
export const CODEX_CREDITS_REFRESH_COOLDOWN_MS = 60_000
const CODEX_BETA = 'codex-1'
const HARD_UNAVAILABLE_STATUS = new Set(['dead', 'error', 'disabled'])
const staleCreditsRefreshState = new Map()

function num(value) {
  if (value == null || value === '') return null
  const n = Number(value)
  return Number.isFinite(n) ? n : null
}

function int(value) {
  const n = num(value)
  return n == null ? null : Math.trunc(n)
}

function firstString(...values) {
  for (const value of values) {
    const text = String(value || '').trim()
    if (text) return text
  }
  return ''
}

function accountIdFromToken(accessToken) {
  return firstString(openaiIdentityFromJwt(accessToken).chatgpt_account_id)
}

export function buildOpenaiQuotaHeaders({ accessToken, accountId, fedRamp = false, userAgent = '' } = {}) {
  const headers = {
    authorization: `Bearer ${String(accessToken || '').trim()}`,
    accept: 'application/json',
    'openai-beta': CODEX_BETA,
    'oai-language': 'zh-CN',
    originator: CODEX_OAUTH_ORIGINATOR,
    'sec-fetch-site': 'none',
    'sec-fetch-mode': 'no-cors',
    'sec-fetch-dest': 'empty',
    priority: 'u=4, i',
  }
  const account = firstString(accountIdFromToken(accessToken), accountId)
  if (account) headers['chatgpt-account-id'] = account
  if (fedRamp) headers['x-openai-fedramp'] = 'true'
  // Panel `codex.user_agent` override; `auto` sends none, as before.
  if (userAgent) headers['user-agent'] = userAgent
  return headers
}

function windowMinutes(window = {}) {
  const seconds = num(window.limit_window_seconds ?? window.limitWindowSeconds)
  if (seconds == null) return null
  return Math.max(0, Math.round(seconds / 60))
}

function resetAtIso(window = {}, now = Date.now()) {
  const raw = window.reset_at ?? window.resetAt
  const n = num(raw)
  if (n != null && n > 0) {
    const ms = n < 1e12 ? n * 1000 : n
    return new Date(ms).toISOString()
  }
  const after = num(window.reset_after_seconds ?? window.resetAfterSeconds)
  if (after == null) return null
  return new Date(now + after * 1000).toISOString()
}

function pickWindow(window, now = Date.now()) {
  if (!window || typeof window !== 'object') return null
  return {
    used_percent: num(window.used_percent ?? window.usedPercent),
    reset_after_seconds: int(window.reset_after_seconds ?? window.resetAfterSeconds),
    window_minutes: windowMinutes(window),
    reset_at: resetAtIso(window, now),
  }
}

export function extraFromRateLimit(rateLimit = {}, now = Date.now()) {
  const primary = pickWindow(rateLimit.primary_window || rateLimit.primaryWindow, now)
  const secondary = pickWindow(rateLimit.secondary_window || rateLimit.secondaryWindow, now)
  const extra = {
    codex_usage_updated_at: new Date(now).toISOString(),
  }
  if (primary) {
    extra.codex_primary_used_percent = primary.used_percent
    extra.codex_primary_reset_after_seconds = primary.reset_after_seconds
    extra.codex_primary_window_minutes = primary.window_minutes
    extra.codex_primary_reset_at = primary.reset_at
  }
  if (secondary) {
    extra.codex_secondary_used_percent = secondary.used_percent
    extra.codex_secondary_reset_after_seconds = secondary.reset_after_seconds
    extra.codex_secondary_window_minutes = secondary.window_minutes
    extra.codex_secondary_reset_at = secondary.reset_at
  }
  const limits = normalizeCodexLimits(extraToCodexSnapshot(extra))
  extra.codex_5h_used_percent = limits.used_5h_percent
  extra.codex_7d_used_percent = limits.used_7d_percent
  extra.codex_5h_reset_after_seconds = limits.reset_5h_seconds
  extra.codex_7d_reset_after_seconds = limits.reset_7d_seconds
  extra.codex_5h_window_minutes = limits.window_5h_minutes
  extra.codex_7d_window_minutes = limits.window_7d_minutes
  extra.codex_5h_reset_at = limits.reset_5h_at
  extra.codex_7d_reset_at = limits.reset_7d_at
  return extra
}

function creditExpiresAt(row = {}) {
  return firstString(row.expires_at, row.expiresAt)
}

function creditResetType(row = {}) {
  return firstString(row.reset_type, row.resetType)
}

function creditStatus(row = {}) {
  return firstString(row.status)
}

function isCodexResetCredit(row) {
  if (!row || typeof row !== 'object') return false
  const type = creditResetType(row)
  if (type && type.toLowerCase() !== 'codex_rate_limits') return false
  const status = creditStatus(row)
  if (status && status.toLowerCase() !== 'available') return false
  return true
}

function asCreditList(value) {
  if (Array.isArray(value)) return value.filter((item) => item && typeof item === 'object')
  return []
}

export function parseResetCreditDetails(body) {
  const empty = { available_count: 0, credits: [], list_present: false }
  if (body == null) return empty
  let raw = body
  if (typeof raw === 'string') {
    const text = raw.trim()
    if (!text) return empty
    try {
      raw = JSON.parse(text)
    } catch {
      return empty
    }
  }
  if (Array.isArray(raw)) {
    const credits = raw
      .filter(isCodexResetCredit)
      .map((row) => ({ expires_at: creditExpiresAt(row) }))
      .filter((row) => row.expires_at)
    return { available_count: credits.length, credits, list_present: true }
  }
  if (!raw || typeof raw !== 'object') return empty
  const listed = asCreditList(raw.credits || raw.rate_limit_reset_credits || raw.items || raw.data)
  const listPresent = !!(raw.credits || raw.rate_limit_reset_credits || raw.items || raw.data)
  const filtered = listed.filter(isCodexResetCredit)
  const credits = filtered.map((row) => ({ expires_at: creditExpiresAt(row) })).filter((row) => row.expires_at)
  const counted = num(raw.available_count ?? raw.availableCount)
  return {
    available_count: counted != null && counted >= 0 ? Math.trunc(counted) : filtered.length,
    credits,
    list_present: listPresent,
  }
}

export function mergeResetCredits(usageCredits, detailCredits) {
  const usage = usageCredits && typeof usageCredits === 'object' ? usageCredits : null
  const details = detailCredits && typeof detailCredits === 'object' ? detailCredits : null
  const merged = {
    available_count: Number(usage?.available_count) || 0,
    credits: Array.isArray(usage?.credits) ? usage.credits.filter((row) => row?.expires_at) : [],
  }
  if (details) {
    if (details.list_present) merged.credits = details.credits || []
    if (details.available_count != null && Number.isFinite(Number(details.available_count))) {
      merged.available_count = Math.trunc(Number(details.available_count))
    } else if (details.list_present) {
      merged.available_count = (details.credits || []).length
    }
  }
  if (merged.available_count > 0 && !merged.credits.length && details?.credits?.length) {
    merged.credits = details.credits
  }
  return {
    available_count: Math.max(0, merged.available_count || 0),
    credits: merged.credits,
    fetched_at: new Date().toISOString(),
  }
}

export function redeemRequestId() {
  return crypto.randomUUID()
}

async function readJson(res) {
  if (res && typeof res.json === 'function') {
    try {
      return await res.json()
    } catch {
      return null
    }
  }
  if (res && typeof res.text === 'function') {
    const text = await res.text()
    try {
      return text ? JSON.parse(text) : null
    } catch {
      return null
    }
  }
  return res?.body && typeof res.body === 'object' ? res.body : null
}

function mapUpstreamStatus(status) {
  if (status === 401 || status === 403 || status === 429) return status
  return 502
}

function fail(code, message, status = 400, extra = {}) {
  return { ok: false, error: code, message, status, ...extra }
}

async function loadSlot(projectRoot, vmId) {
  const vm = getVm(projectRoot, vmId)
  if (!vm) return { ok: false, error: 'vm_not_found', message: 'VM not found', status: 404 }
  if (!isCodexVm(vm)) {
    return { ok: false, error: 'not_gpt_slot', message: '只有 GPT 槽支持重置券', status: 400 }
  }
  const first = readCodexAccounts(projectRoot, vmId)[0] || {}
  const access = firstString(first.access_token, vm.codex?.access_token)
  const refresh = firstString(first.refresh_token, vm.codex?.refresh_token)
  if (!access && !refresh) {
    return { ok: false, error: 'no_oauth_token', message: 'GPT 槽没有 OAuth 凭证', status: 400 }
  }
  const proxyUrl = hostProxyUrlForVm(vm)
  return {
    ok: true,
    vm,
    first,
    access,
    refresh,
    accountId: firstString(first.chatgpt_account_id, vm.codex?.chatgpt_account_id),
    proxyUrl,
    direct: isLocalEgressProxy(vm.proxy),
  }
}

async function quotaFetch(url, { method = 'GET', headers, body, proxyUrl, fetchImpl, timeoutMs, direct = false } = {}) {
  const fetchFn = fetchImpl || makeProxyFetch(proxyUrl, timeoutMs || OPENAI_QUOTA_TIMEOUT_MS)
  if (!fetchImpl && !proxyUrl && !direct)
    return { ok: false, error: 'proxy_required', message: 'GPT 槽未绑定 SOCKS5', status: 400 }
  try {
    const res = await fetchFn(url, {
      method,
      headers,
      ...(body === undefined ? {} : { body }),
    })
    const status = Number(res?.status) || 0
    const payload = await readJson(res)
    return { ok: status > 0 && status < 400, status, payload }
  } catch (e) {
    const aborted = e?.name === 'AbortError' || /aborted/i.test(String(e?.message || e))
    return {
      ok: false,
      error: aborted ? 'timeout' : 'fetch_failed',
      message: aborted ? '上游超时' : '上游请求失败',
      status: 502,
    }
  }
}

async function rotateIfNeeded(
  slot,
  projectRoot,
  vmId,
  fetchImpl,
  { slotRegistry = null, lifecycleTracker = null, userAgent = undefined } = {},
) {
  if (!slot.refresh) return slot
  const trackers = getCodexSlotTrackers()
  const resolvedSlotRegistry = slotRegistry || trackers.slotRegistry
  const resolvedLifecycleTracker = lifecycleTracker || trackers.lifecycleTracker
  // 共锁（key=codex:<vmId>）且锁内重读凭证：等待期间并发方（面板刷新/search）
  // 轮换出的新票直接采用；本方成功后也用锁内快照落盘，不用锁外捕获的
  // slot.first 旧元数据覆盖别人的新票。
  let tok
  try {
    tok = await withCredentialRefreshLock(`codex:${vmId}`, async () => {
      const live = readCodexAccounts(projectRoot, vmId)[0] || {}
      const liveRefresh = String(live.refresh_token || slot.refresh || '').trim()
      if (!liveRefresh) return { ok: false, error: 'missing_refresh_token' }
      if (live.access_token && slot.access && live.access_token !== slot.access) {
        return {
          ok: true,
          rotatedBy: 'concurrent',
          access_token: live.access_token,
          refresh_token: liveRefresh,
        }
      }
      const result = await refreshCodexAccessToken({
        refreshToken: liveRefresh,
        proxyUrl: slot.proxyUrl,
        fetchImpl,
        timeoutMs: OPENAI_QUOTA_TIMEOUT_MS,
        userAgent,
      })
      if (!result?.ok) return result
      const latest = readCodexAccounts(projectRoot, vmId)[0] || {}
      if (latest.refresh_token && latest.refresh_token !== liveRefresh) {
        // 并发方已轮换：内存态采用其新票，本方轮换结果作废（不再写盘）。
        return {
          ok: true,
          rotatedBy: 'concurrent',
          access_token: latest.access_token,
          refresh_token: latest.refresh_token,
        }
      }
      const expiresAt = result.expires_at || latest.expires_at || slot.first.expires_at
      const saved = upsertCodexAccount(projectRoot, vmId, {
        access_token: result.access_token,
        refresh_token: result.refresh_token,
        id_token: result.id_token || latest.id_token,
        expires_at: expiresAt,
      })
      // 凭证文件是过期时间真值；vm.json 的 codex.expires_at 是导入时快照，
      // 不镜像会让面板读到「过期 14 天」的假死票。best-effort。
      try {
        if (expiresAt || saved?.email || saved?.chatgpt_account_id) {
          patchVmRecord(projectRoot, vmId, (vm) => {
            vm.codex = vm.codex && typeof vm.codex === 'object' ? { ...vm.codex } : {}
            if (expiresAt) vm.codex.expires_at = expiresAt
            if (saved?.email) vm.codex.email = saved.email
            if (saved?.chatgpt_account_id) vm.codex.chatgpt_account_id = saved.chatgpt_account_id
            if (saved?.chatgpt_plan_type) vm.codex.chatgpt_plan_type = saved.chatgpt_plan_type
            if (saved?.chatgpt_subscription_active_until) {
              vm.codex.chatgpt_subscription_active_until = saved.chatgpt_subscription_active_until
            }
          })
        }
      } catch {}
      return { ...result, _savedEmail: saved?.email || null, _savedAccountId: saved?.chatgpt_account_id || null }
    })
  } catch (err) {
    if (err?.code === 'oauth_refresh_lock_busy') {
      const latest = readCodexAccounts(projectRoot, vmId)[0] || {}
      if (latest.access_token && slot.access && latest.access_token !== slot.access) {
        return { ...slot, access: latest.access_token, refresh: latest.refresh_token || slot.refresh }
      }
      tok = { ok: false, error: 'refresh_lock_busy', status: 503 }
    } else {
      throw err
    }
  }
  if (tok.ok && tok.rotatedBy === 'concurrent') {
    return { ...slot, access: tok.access_token, refresh: tok.refresh_token }
  }
  if (!tok.ok) {
    try {
      resolvedLifecycleTracker?.onCredentialRefresh?.({
        slotId: vmId,
        provider: 'openai',
        ok: false,
      })
    } catch {}
    // Surface dead credentials (refresh_rejected / refresh_empty / missing_refresh_token)
    // on the vm ticket instead of failing silently in memory. Transient errors
    // (timeout / fetch_failed) and ambiguous upstream 4xx/5xx stay unmarked; the
    // next successful quota snapshot clears the mark again.
    const structural = ['refresh_rejected', 'refresh_empty', 'missing_refresh_token', 'oauth_revoked'].includes(
      tok.error,
    )
    if (structural) {
      try {
        persistCodexCredentialState(projectRoot, vmId, { error: tok.error })
        // 吊销是 grant 死亡：与 claude 池同落点写四态 unschedulable（仅操作员可清），
        // 面板立刻显示「不可调度 · 凭证吊销」而不是笼统受限。
        if (tok.error === 'oauth_revoked') {
          markCodexGrantDead(projectRoot, vmId, tok, { lifecycleTracker: resolvedLifecycleTracker })
        }
      } catch {
        // Persistence is best-effort; the in-memory rotateError still propagates.
      }
    }
    return { ...slot, rotateError: tok.error || 'refresh_failed' }
  }
  try {
    resolvedLifecycleTracker?.onCredentialRefresh?.({
      slotId: vmId,
      provider: 'openai',
      ok: true,
    })
    if (tok._savedEmail) {
      resolvedSlotRegistry?.syncSlotMetadata?.({ rawId: vmId, provider: 'openai', email: tok._savedEmail })
      const active = resolvedLifecycleTracker?.getSlotLifecycleSummary?.(vmId)
      if (active && (!active.email || active.email !== tok._savedEmail)) {
        resolvedLifecycleTracker?.onCredentialLoaded?.({
          slotId: vmId,
          provider: 'openai',
          credentialKey: active.credential_key,
          authMethod: active.auth_method,
          externalAccountId: tok._savedAccountId || null,
          email: tok._savedEmail,
        })
      }
    }
  } catch {}
  return { ...slot, access: tok.access_token, refresh: tok.refresh_token || slot.refresh }
}

function publicUsage(extra, resetCredits, credits, usagePayload = {}) {
  const view = buildCodexUsageView(extraToCodexSnapshot(extra))
  return {
    usage: view,
    quota: view.quota,
    windows: view.windows,
    reset_credits: resetCredits,
    credits,
    plan_type: usagePayload.plan_type || usagePayload.planType || null,
    email: usagePayload.email || null,
  }
}

function refreshStateKey(projectRoot, vmId) {
  return `${String(projectRoot || '')}\0${String(vmId || '')}`
}

function slotRefreshIdentity(projectRoot, vmId) {
  const vm = getVm(projectRoot, vmId)
  const first = readCodexAccounts(projectRoot, vmId)[0] || {}
  const accountId = firstString(first.chatgpt_account_id, vm?.codex?.chatgpt_account_id)
  const email = firstString(first.email, vm?.codex?.email)
  const access = firstString(first.access_token, vm?.codex?.access_token)
  const refresh = firstString(first.refresh_token, vm?.codex?.refresh_token)
  const tokenHash =
    access || refresh ? crypto.createHash('sha256').update(`${access}\0${refresh}`).digest('hex').slice(0, 16) : ''
  return `${vm?.created_at || ''}\0${accountId}\0${email}\0${tokenHash}`
}

function clearRefreshCooldown(projectRoot, vmId) {
  const entry = staleCreditsRefreshState.get(refreshStateKey(projectRoot, vmId))
  if (entry) entry.cooldownUntil = 0
}

export function resetStaleCodexCreditsRefreshState(vmId = null) {
  if (vmId == null) {
    staleCreditsRefreshState.clear()
    return
  }
  const target = String(vmId)
  const suffix = `\0${target}`
  for (const key of staleCreditsRefreshState.keys()) {
    if (key === target || key.endsWith(suffix)) staleCreditsRefreshState.delete(key)
  }
}

/**
 * True iff a Codex slot is otherwise enabled/ready and inside its working hours,
 * has no active failure/429 hold, previously recorded spendable credits
 * (`unlimited` or `has_credits`), its credits reading expired past TTL, and the
 * slot would currently be parked/restricted by 5h/7d exhaustion or local quota gate.
 */
export function needsStaleCodexCreditsRefresh(vm, policy = null, now = Date.now()) {
  if (!vm || !isCodexVm(vm)) return false
  if (proxyBlockedReason(vm.proxy)) return false
  if (vm.schedule_off === true || vm.unschedulable || vm.schedule_hold) return false
  if (vm.schedulable === false && !isLeftoverQuotaScheduleOff(vm)) return false
  const status = String(vm.status || '').toLowerCase()
  if (HARD_UNAVAILABLE_STATUS.has(status)) return false
  const hasToken =
    vm.has_token !== undefined
      ? Boolean(vm.has_token)
      : Boolean(vm.codex?.has_access || vm.codex?.has_refresh || vm.codex?.access_token || vm.codex?.refresh_token)
  if (!hasToken) return false
  const hasRefresh = Boolean(vm.has_refresh ?? vm.codex?.has_refresh ?? vm.codex?.refresh_token)
  const expMs = expiresAtToMs(vm.expires_at || vm.codex?.expires_at)
  if (expMs && expMs <= now && !hasRefresh) return false
  if (!evaluateActiveHours(activeHoursOf(vm), now, vm.timezone).active) return false
  if (Number(vm.node_cooldown?.until) > now) return false
  const tempReason =
    vm?.claude?.temp_unschedulable_reason || vm?.temp_unschedulable_reason || vm?.cooldown_reason || null
  const tempUntil = Number(
    vm?.claude?.temp_unschedulable_until || vm?.temp_unschedulable_until || vm?.cooldown_until || 0,
  )
  if (tempReason && !isQuotaWindowReason(tempReason) && tempUntil > now) return false
  const credits = vm?.codex?.credits ?? vm?.codex_credits
  if (!credits || (credits.unlimited !== true && credits.has_credits !== true)) return false
  if (hasSpendableCodexCredits(vm, now)) return false
  const summaryQuotaBlocked =
    isQuotaWindowReason(vm?.quota_policy?.reason) &&
    (vm.quota_policy?.restricted_until == null || Number(vm.quota_policy.restricted_until) > now)
  return Boolean(isCodexSlotParked(vm, now, policy) || codexQuotaWindowReason(vm, now) || summaryQuotaBlocked)
}

function awaitWithBounds(promise, { signal = null, deadline = null, now = Date.now() } = {}) {
  if (signal?.aborted) return Promise.resolve({ bounded: 'aborted' })
  const remainingMs = Number.isFinite(deadline) ? Number(deadline) - now : null
  if (remainingMs != null && remainingMs <= 0) return Promise.resolve({ bounded: 'deadline' })
  if (!signal && remainingMs == null) return promise.then((value) => ({ bounded: null, value }))
  return new Promise((resolve) => {
    let settled = false
    let timer = null
    const cleanup = () => {
      if (timer != null) clearTimeout(timer)
      signal?.removeEventListener?.('abort', onAbort)
    }
    const finish = (outcome) => {
      if (settled) return
      settled = true
      cleanup()
      resolve(outcome)
    }
    const onAbort = () => finish({ bounded: 'aborted' })
    if (signal) {
      if (signal.aborted) return finish({ bounded: 'aborted' })
      signal.addEventListener('abort', onAbort, { once: true })
    }
    if (remainingMs != null) {
      timer = setTimeout(() => finish({ bounded: 'deadline' }), Math.max(1, remainingMs))
      timer.unref?.()
    }
    promise.then(
      (value) => finish({ bounded: null, value }),
      (error) => finish({ bounded: 'error', error }),
    )
  })
}

export async function refreshStaleCodexCreditsForVm(
  projectRoot,
  vmId,
  {
    policy = null,
    fetchImpl,
    rotate = true,
    now,
    signal = null,
    deadline = null,
    cooldownMs = CODEX_CREDITS_REFRESH_COOLDOWN_MS,
    userAgent = '',
  } = {},
) {
  if (!projectRoot || !vmId) return { ok: false, refreshed: false, spendable: false, error: 'invalid_args' }
  if (signal?.aborted) return { ok: false, refreshed: false, spendable: false, aborted: true }
  const currentNow = () => (Number.isFinite(now) ? Number(now) : Date.now())
  const startNow = currentNow()
  if (Number.isFinite(deadline) && Number(deadline) <= startNow) {
    return { ok: false, refreshed: false, spendable: false, timedOut: true }
  }
  const key = refreshStateKey(projectRoot, vmId)
  let entry = staleCreditsRefreshState.get(key)
  if (!entry) {
    entry = { inflight: null, cooldownUntil: 0, identity: '' }
    staleCreditsRefreshState.set(key, entry)
  }
  const currentIdentity = slotRefreshIdentity(projectRoot, vmId)
  if (!entry.inflight && entry.identity && entry.identity !== currentIdentity) {
    entry.cooldownUntil = 0
    entry.identity = currentIdentity
  }
  if (!entry.inflight && entry.cooldownUntil > startNow) {
    return {
      ok: false,
      refreshed: false,
      spendable: false,
      skipped: 'cooldown',
      cooldownUntil: entry.cooldownUntil,
    }
  }
  if (!entry.inflight) {
    const duration =
      Number.isFinite(cooldownMs) && cooldownMs >= 0 ? Number(cooldownMs) : CODEX_CREDITS_REFRESH_COOLDOWN_MS
    entry.inflight = (async () => {
      try {
        const result = await queryOpenaiQuota({
          projectRoot,
          vmId,
          fetchImpl,
          rotate,
          policy,
          now,
          userAgent,
        })
        const finishNow = currentNow()
        const vmAfter = getVm(projectRoot, vmId)
        const spendable = Boolean(result?.ok && hasSpendableCodexCredits(vmAfter, finishNow))
        entry.identity = slotRefreshIdentity(projectRoot, vmId)
        if (spendable) {
          entry.cooldownUntil = 0
          return { ok: true, refreshed: true, spendable: true, cooldownUntil: 0, result }
        }
        entry.cooldownUntil = finishNow + duration
        return {
          ok: Boolean(result?.ok),
          refreshed: Boolean(result?.ok),
          spendable: false,
          cooldownUntil: entry.cooldownUntil,
          error: result?.ok
            ? result?.credits == null
              ? 'credits_missing'
              : 'credits_exhausted'
            : result?.error || 'refresh_failed',
          result,
        }
      } catch (err) {
        const finishNow = currentNow()
        entry.identity = slotRefreshIdentity(projectRoot, vmId)
        entry.cooldownUntil = finishNow + duration
        return {
          ok: false,
          refreshed: false,
          spendable: false,
          cooldownUntil: entry.cooldownUntil,
          error: err?.code || 'refresh_failed',
        }
      } finally {
        entry.inflight = null
      }
    })()
  }
  const raced = await awaitWithBounds(entry.inflight, { signal, deadline, now: startNow })
  if (raced.bounded === 'aborted') return { ok: false, refreshed: false, spendable: false, aborted: true }
  if (raced.bounded === 'deadline') return { ok: false, refreshed: false, spendable: false, timedOut: true }
  return raced.value
}

async function resolveSharedQuotaContext(
  slot,
  projectRoot,
  vmId,
  { fetchImpl, sharedKernel = null, callAccountOp = null } = {},
) {
  if (sharedKernel && typeof sharedKernel === 'object') {
    const envGen = Number(sharedKernel.envGeneration ?? sharedKernel.env_generation ?? 0)
    if (sharedKernel.socketPath && envGen >= 1) {
      return {
        target: {
          mode: 'shared',
          socketPath: sharedKernel.socketPath,
          tokenPath: sharedKernel.tokenPath,
          token: sharedKernel.token,
        },
        ref: String(sharedKernel.accountRef || sharedKernel.ref || vmId),
        envGeneration: envGen,
        explicit: true,
        upsertShared: typeof sharedKernel.upsertShared === 'function' ? sharedKernel.upsertShared : null,
        callOp: callAccountOp || callCodexAccountOp,
      }
    }
  }
  if (fetchImpl && !callAccountOp) return null
  if (getCodexKernelMode() !== 'shared') return null
  const info = getSharedCodexKernelInfo({ projectRoot })
  if (!info.running || !info.socketPath) return null
  let envGen = getSharedCodexAccountGen(vmId)
  let token = ''
  if (!(envGen >= 1)) {
    const up = await upsertSharedCodexAccount(slot.vm, {
      projectRoot,
      proxyUrl: slot.direct ? '' : slot.proxyUrl,
      proxyRequired: !slot.direct || !!slot.proxyUrl,
    }).catch(() => null)
    if (!up?.ok || !(Number(up.envGeneration) >= 1)) return null
    envGen = Number(up.envGeneration)
    token = up.token || ''
  }
  return {
    target: {
      mode: 'shared',
      socketPath: info.socketPath,
      tokenPath: info.tokenPath,
      ...(token ? { token } : {}),
    },
    ref: String(vmId),
    envGeneration: envGen,
    explicit: false,
    callOp: callAccountOp || callCodexAccountOp,
  }
}

async function runSharedQuotaOp(ctx, slot, projectRoot, op, body = null) {
  const execOp = (gen) =>
    ctx.callOp(ctx.target, ctx.ref, op, body, {
      env_generation: gen,
      timeoutMs: OPENAI_QUOTA_TIMEOUT_MS,
    })
  let res = await execOp(ctx.envGeneration)
  if (
    !res.ok &&
    Number(res.status) === 409 &&
    String(res.code || res.body?.error?.code || '') === 'account_generation_mismatch' &&
    String(res.upstreamSent || '') === '0' &&
    (!ctx.explicit || typeof ctx.upsertShared === 'function')
  ) {
    const syncFn =
      typeof ctx.upsertShared === 'function'
        ? () => ctx.upsertShared(slot.vm, { projectRoot, force: true })
        : () =>
            upsertSharedCodexAccount(slot.vm, {
              projectRoot,
              proxyUrl: slot.direct ? '' : slot.proxyUrl,
              proxyRequired: !slot.direct || !!slot.proxyUrl,
              force: true,
            })
    const synced = await Promise.resolve()
      .then(syncFn)
      .catch(() => null)
    if (synced?.ok && Number(synced.envGeneration) >= 1) {
      ctx.envGeneration = Number(synced.envGeneration)
      res = await execOp(ctx.envGeneration)
    }
  }
  return res
}

function handleSharedReauthDead(projectRoot, vmId, res, { lifecycleTracker = null } = {}) {
  const trackers = getCodexSlotTrackers()
  const resolvedLifecycleTracker = lifecycleTracker || trackers.lifecycleTracker
  try {
    persistCodexCredentialState(projectRoot, vmId, { error: 'oauth_revoked' })
    markCodexGrantDead(
      projectRoot,
      vmId,
      { status: 401, description: res?.error || 'reauth_required' },
      { lifecycleTracker: resolvedLifecycleTracker },
    )
  } catch {}
  return fail('oauth_revoked', 'GPT OAuth 凭证已被吊销，需重新授权导入', 502, { reauth_required: true })
}

async function queryUpstream(
  slot,
  {
    fetchImpl,
    rotate = true,
    projectRoot,
    vmId,
    policy = null,
    now,
    slotRegistry = null,
    lifecycleTracker = null,
    sharedKernel = null,
    callAccountOp = null,
    userAgent = '',
  } = {},
) {
  let pack = null
  const sharedCtx = await resolveSharedQuotaContext(slot, projectRoot, vmId, {
    fetchImpl,
    sharedKernel,
    callAccountOp,
  })
  if (sharedCtx) {
    const usageRes = await runSharedQuotaOp(sharedCtx, slot, projectRoot, 'usage', null)
    if (usageRes.reauthRequired || (Number(usageRes.status) === 401 && usageRes.code === 'reauth_required')) {
      return handleSharedReauthDead(projectRoot, vmId, usageRes, { lifecycleTracker })
    }
    if (!usageRes.ok && !usageRes.status) {
      return fail(usageRes.code || 'fetch_failed', usageRes.error || '上游请求失败', 502)
    }
    if (usageRes.status === 401 || usageRes.status === 403) {
      return fail('upstream_auth', 'GPT 凭证已失效，请重新导入', mapUpstreamStatus(usageRes.status), {
        upstream_status: usageRes.status,
      })
    }
    if (!usageRes.ok) {
      return fail('upstream_error', `上游返回 ${usageRes.status || 0}`, mapUpstreamStatus(usageRes.status), {
        upstream_status: usageRes.status,
      })
    }
    const detailsRes = await runSharedQuotaOp(sharedCtx, slot, projectRoot, 'reset_credits', null)
    pack = {
      usage: { ok: true, status: usageRes.status, payload: usageRes.body },
      details: { ok: detailsRes.ok, status: detailsRes.status, payload: detailsRes.body },
    }
  } else {
    if (!slot.proxyUrl && !fetchImpl && !slot.direct) {
      return fail('proxy_required', 'GPT 槽未绑定 SOCKS5', 400)
    }
    let current = slot
    const headersOf = (access) =>
      buildOpenaiQuotaHeaders({ accessToken: access, accountId: current.accountId, userAgent })

    const run = async (access) => {
      const usage = await quotaFetch(CHATGPT_USAGE_URL, {
        headers: headersOf(access),
        proxyUrl: current.proxyUrl,
        fetchImpl,
        direct: current.direct,
      })
      if (!usage.ok && usage.error) return usage
      if (usage.status === 401 || usage.status === 403) {
        return { ...usage, ok: false, error: 'upstream_auth' }
      }
      if (!usage.ok) {
        return fail('upstream_error', `上游返回 ${usage.status || 0}`, mapUpstreamStatus(usage.status), {
          upstream_status: usage.status,
        })
      }
      const details = await quotaFetch(CHATGPT_RESET_CREDITS_URL, {
        headers: headersOf(access),
        proxyUrl: current.proxyUrl,
        fetchImpl,
        direct: current.direct,
      })
      return { usage, details }
    }

    pack = await run(current.access)
    if (pack.error === 'upstream_auth' && rotate && current.refresh) {
      current = await rotateIfNeeded(current, projectRoot, vmId, fetchImpl, {
        slotRegistry,
        lifecycleTracker,
        userAgent,
      })
      if (!current.access || current.rotateError) {
        // 吊销（token_revoked）与普通刷新失败分开说，面板可据此显示具体状态。
        if (current.rotateError === 'oauth_revoked') {
          return fail('oauth_revoked', 'GPT OAuth 凭证已被吊销，需重新授权导入', 502)
        }
        return fail(current.rotateError || 'refresh_failed', 'GPT OAuth 刷新失败，请重新导入', 502)
      }
      pack = await run(current.access)
    }
    if (pack.error === 'upstream_auth') {
      return fail('upstream_auth', 'GPT 凭证已失效，请重新导入', mapUpstreamStatus(pack.status || 401), {
        upstream_status: pack.status,
      })
    }
    if (pack.ok === false || pack.error) return pack
  }

  const stampNow = Number.isFinite(now) ? Number(now) : Date.now()
  const extra = extraFromRateLimit(pack.usage.payload?.rate_limit || pack.usage.payload?.rateLimit || {}, stampNow)
  const usageCredits = pack.usage.payload?.rate_limit_reset_credits || pack.usage.payload?.rateLimitResetCredits
  const detailCredits = pack.details?.ok ? parseResetCreditDetails(pack.details.payload) : null
  const resetCredits = mergeResetCredits(
    usageCredits && typeof usageCredits === 'object'
      ? {
          available_count: num(usageCredits.available_count ?? usageCredits.availableCount) || 0,
          credits: asCreditList(usageCredits.credits)
            .map((row) => ({ expires_at: creditExpiresAt(row) }))
            .filter((row) => row.expires_at),
        }
      : null,
    detailCredits,
  )
  const persistable = resetCredits.available_count <= 0 || resetCredits.credits.length > 0 ? resetCredits : null
  const credits = normalizeCodexCredits(pack.usage.payload?.credits, stampNow)
  const cleanEmail = firstString(pack.usage.payload?.email)
  persistCodexQuotaSnapshot(projectRoot, vmId, {
    extra,
    credits,
    planType: pack.usage.payload?.plan_type || pack.usage.payload?.planType,
    // ABI 2 single-writer redline: persistCodexQuotaSnapshot backfills email into
    // codex-credentials.json via writeCodexAccounts, which would race with the
    // shared Rust daemon's credential writer. In shared mode, persist email only
    // to vm.json + slotRegistry + lifecycleTracker without touching credentials.
    email: sharedCtx ? null : cleanEmail || null,
    now: stampNow,
    slotRegistry,
    lifecycleTracker,
    ...(persistable ? { resetCredits: persistable } : {}),
  })
  if (sharedCtx && cleanEmail) {
    try {
      patchVmRecord(projectRoot, vmId, (vm) => {
        vm.codex = vm.codex && typeof vm.codex === 'object' ? { ...vm.codex } : {}
        vm.codex.email = cleanEmail
      })
    } catch {}
    const trackers = getCodexSlotTrackers()
    const reg = slotRegistry || trackers.slotRegistry
    const tracker = lifecycleTracker || trackers.lifecycleTracker
    try {
      reg?.syncSlotMetadata?.({ rawId: vmId, provider: 'openai', email: cleanEmail })
    } catch {}
    try {
      const active = tracker?.getSlotLifecycleSummary?.(vmId)
      if (active && (!active.email || active.email !== cleanEmail)) {
        tracker?.onCredentialLoaded?.({
          slotId: vmId,
          provider: 'openai',
          credentialKey: active.credential_key,
          authMethod: active.auth_method,
          externalAccountId: slot.accountId || null,
          email: cleanEmail,
        })
      }
    } catch {}
  }
  const syncedVm = getVm(projectRoot, vmId)
  syncCodexQuotaSchedule(projectRoot, syncedVm, {
    now: stampNow,
    policy,
  })
  if (credits && hasSpendableCodexCredits(syncedVm, stampNow)) {
    clearRefreshCooldown(projectRoot, vmId)
  }
  return {
    ok: true,
    ...publicUsage(extra, persistable || resetCredits, credits, pack.usage.payload || {}),
    fetched_at: resetCredits.fetched_at,
    warning: persistable ? undefined : 'reset_credit_cache_refresh_failed',
  }
}

export async function queryOpenaiQuota({
  projectRoot,
  vmId,
  fetchImpl,
  rotate = true,
  policy = null,
  now,
  slotRegistry = null,
  lifecycleTracker = null,
  sharedKernel = null,
  callAccountOp = null,
  userAgent = '',
} = {}) {
  const slot = await loadSlot(projectRoot, vmId)
  if (!slot.ok) return slot
  return queryUpstream(slot, {
    userAgent,
    fetchImpl,
    rotate,
    projectRoot,
    vmId,
    policy,
    now,
    slotRegistry,
    lifecycleTracker,
    sharedKernel,
    callAccountOp,
  })
}

export async function resetOpenaiQuota({
  projectRoot,
  vmId,
  fetchImpl,
  rotate = true,
  policy = null,
  sharedKernel = null,
  callAccountOp = null,
  userAgent = '',
} = {}) {
  const slot = await loadSlot(projectRoot, vmId)
  if (!slot.ok) return slot
  const redeemId = redeemRequestId()
  const sharedCtx = await resolveSharedQuotaContext(slot, projectRoot, vmId, {
    fetchImpl,
    sharedKernel,
    callAccountOp,
  })

  let res
  let current = slot
  if (sharedCtx) {
    const consumeRes = await runSharedQuotaOp(sharedCtx, slot, projectRoot, 'consume_credit', {
      redeem_request_id: redeemId,
    })
    if (consumeRes.reauthRequired || (Number(consumeRes.status) === 401 && consumeRes.code === 'reauth_required')) {
      return handleSharedReauthDead(projectRoot, vmId, consumeRes)
    }
    res = {
      ok: consumeRes.ok,
      status: Number(consumeRes.status) || 0,
      payload: consumeRes.body,
      error: !consumeRes.ok && !consumeRes.status ? consumeRes.code || 'fetch_failed' : undefined,
      message: !consumeRes.ok && !consumeRes.status ? consumeRes.error || '上游请求失败' : undefined,
    }
  } else {
    if (!slot.proxyUrl && !fetchImpl && !slot.direct) return fail('proxy_required', 'GPT 槽未绑定 SOCKS5', 400)
    const headersOf = (access) => ({
      ...buildOpenaiQuotaHeaders({ accessToken: access, accountId: current.accountId, userAgent }),
      'content-type': 'application/json',
    })
    const consume = async (access) =>
      quotaFetch(CHATGPT_RESET_CONSUME_URL, {
        method: 'POST',
        headers: headersOf(access),
        body: JSON.stringify({ redeem_request_id: redeemId }),
        proxyUrl: current.proxyUrl,
        fetchImpl,
        direct: current.direct,
      })

    res = await consume(current.access)
    if ((res.status === 401 || res.status === 403) && rotate && current.refresh) {
      current = await rotateIfNeeded(current, projectRoot, vmId, fetchImpl, { userAgent })
      if (!current.access || current.rotateError) {
        if (current.rotateError === 'oauth_revoked') {
          return fail('oauth_revoked', 'GPT OAuth 凭证已被吊销，需重新授权导入', 502)
        }
        return fail(current.rotateError || 'refresh_failed', 'GPT OAuth 刷新失败，请重新导入', 502)
      }
      res = await consume(current.access)
    }
  }
  if (res.error && !res.status) return res
  if (res.status === 401 || res.status === 403) {
    return fail('upstream_auth', 'GPT 凭证已失效，请重新导入', mapUpstreamStatus(res.status), {
      upstream_status: res.status,
    })
  }
  if (!res.ok) {
    return fail('upstream_error', `消费重置券失败（${res.status || 0}）`, mapUpstreamStatus(res.status || 502), {
      upstream_status: res.status,
    })
  }

  const after = await queryUpstream(current, {
    userAgent,
    fetchImpl,
    rotate: false,
    projectRoot,
    vmId,
    policy,
    sharedKernel: sharedCtx
      ? {
          socketPath: sharedCtx.target.socketPath,
          tokenPath: sharedCtx.target.tokenPath,
          token: sharedCtx.target.token,
          accountRef: sharedCtx.ref,
          envGeneration: sharedCtx.envGeneration,
        }
      : sharedKernel,
    callAccountOp,
  })
  if (!after.ok) {
    return {
      ok: true,
      warning: 'reset_credit_cache_refresh_failed',
      code: res.payload?.code || 'ok',
      windows_reset: int(res.payload?.windows_reset ?? res.payload?.windowsReset) || 0,
      reset_credits: null,
      credits: null,
      usage: null,
      quota: null,
      windows: [],
    }
  }
  return {
    ok: true,
    code: res.payload?.code || 'ok',
    windows_reset: int(res.payload?.windows_reset ?? res.payload?.windowsReset) || 0,
    ...after,
  }
}
