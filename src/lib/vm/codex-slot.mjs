/**
 * Codex slot metadata. Tokens stay in vms/<id>/codex-credentials.json.
 */
import fs from 'node:fs'
import path from 'node:path'
import { atomicWriteJson, readJsonCached } from './vm-file.mjs'
import { isCodexVm } from '../protocol/codex-route.mjs'
import {
  buildCodexUsageView,
  codexQuotaPark,
  extraToCodexSnapshot,
  hasSpendableCodexCredits,
} from '../protocol/codex-usage.mjs'
import { openaiClaimsFromIdToken, openaiIdentityFromOauthTokens } from '../oauth/openai-jwt.mjs'
import { applyUnschedulable } from '../pool/schedule-state.mjs'
import { buildCodexRuntimeFromVm, getActiveCodexRuntimeStore } from '../pool/codex-runtime-store.mjs'
import { createUnifiedComputerIdentity, readComputerProfile } from '../identity/unified-identity.mjs'
import { RUNTIME_HOST, runtimeKind } from './runtime-kind.mjs'
import {
  applyAutoStopPending,
  clearPendingAutoStop,
  normalizeDeadSlotReapConfig,
  sanitizeAutoStop,
} from './dead-slot-reaper.mjs'

const HARD_DOWN_VM_STATUSES = new Set(['stopped', 'dead', 'error', 'disabled'])

export { isCodexVm }

let activeCodexLifecycleTracker = null
let activeCodexSlotRegistry = null
let activeCodexDeadSlotReapConfigGetter = null

export function setCodexSlotTrackers(opts = {}) {
  if (!opts || typeof opts !== 'object') return
  if (Object.hasOwn(opts, 'slotRegistry')) activeCodexSlotRegistry = opts.slotRegistry || null
  if (Object.hasOwn(opts, 'lifecycleTracker')) activeCodexLifecycleTracker = opts.lifecycleTracker || null
  if (Object.hasOwn(opts, 'getDeadSlotReapConfig')) {
    activeCodexDeadSlotReapConfigGetter =
      typeof opts.getDeadSlotReapConfig === 'function' ? opts.getDeadSlotReapConfig : null
  }
}

export function getCodexSlotTrackers() {
  return {
    slotRegistry: activeCodexSlotRegistry,
    lifecycleTracker: activeCodexLifecycleTracker,
    getDeadSlotReapConfig: activeCodexDeadSlotReapConfigGetter,
  }
}

export function openaiUsageAccountId(accountId) {
  return accountId ? `openai:${accountId}` : null
}

export function codexCredentialPath(projectRoot, vmId) {
  return path.join(projectRoot, 'vms', vmId, 'codex-credentials.json')
}

export function readCodexAccounts(projectRoot, vmId) {
  const file = codexCredentialPath(projectRoot, vmId)
  try {
    const raw = readJsonCached(file)
    return Array.isArray(raw?.accounts) ? raw.accounts : []
  } catch {
    return []
  }
}

export function writeCodexAccounts(projectRoot, vmId, accounts) {
  if (!projectRoot || !vmId) throw new Error('projectRoot and vmId required')
  const file = codexCredentialPath(projectRoot, vmId)
  fs.mkdirSync(path.dirname(file), { recursive: true })
  atomicWriteJson(
    file,
    { accounts: Array.isArray(accounts) ? accounts.map(enrichCodexAccountIdentity) : [] },
    { mode: 0o600 },
  )
}

function firstString(...values) {
  for (const value of values) {
    const text = String(value || '').trim()
    if (text) return text
  }
  return ''
}

function looksLikeClaudeSecret(text) {
  return /^sk-ant-/i.test(String(text || '').trim())
}

function extractOauthTokens(value) {
  let access = ''
  let refresh = ''
  let idToken = ''
  const pending = [value]
  const seen = new Set()
  while (pending.length) {
    const current = pending.pop()
    if (!current || typeof current !== 'object') continue
    if (seen.has(current)) continue
    seen.add(current)
    if (Array.isArray(current)) {
      pending.push(...current)
      continue
    }
    for (const [key, nested] of Object.entries(current)) {
      if (key === 'accessToken' || key === 'access_token') {
        if (!access) access = firstString(nested)
        continue
      }
      if (key === 'refreshToken' || key === 'refresh_token') {
        if (!refresh) refresh = firstString(nested)
        continue
      }
      if (key === 'idToken' || key === 'id_token') {
        if (!idToken) idToken = firstString(nested)
        continue
      }
      if (nested && typeof nested === 'object') pending.push(nested)
    }
  }
  return { access, refresh, idToken }
}

function collectImportCandidates(doc) {
  if (!doc || typeof doc !== 'object') return []
  if (Array.isArray(doc.documents)) {
    const out = []
    for (const entry of doc.documents) {
      if (!entry || typeof entry !== 'object') continue
      const provider = String(entry.provider || '')
        .trim()
        .toLowerCase()
      if (provider && provider !== 'openai' && provider !== 'codex') continue
      if (entry.document && typeof entry.document === 'object') out.push(...collectImportCandidates(entry.document))
    }
    return out
  }
  if (Array.isArray(doc.accounts)) return doc.accounts.filter((item) => item && typeof item === 'object')
  if (Array.isArray(doc)) return doc.filter((item) => item && typeof item === 'object')
  return [doc]
}

function isOpenaiApiKeyOnly(doc) {
  if (!doc || typeof doc !== 'object' || Array.isArray(doc)) return false
  const apiKey = firstString(doc.OPENAI_API_KEY, doc.openai_api_key, doc.api_key)
  if (!apiKey) return false
  const tokens = extractOauthTokens(doc)
  return !tokens.access && !tokens.refresh
}

function accountFromTokens(source, access, refresh, idToken) {
  const nested =
    source && typeof source === 'object' && !Array.isArray(source)
      ? source.credentials && typeof source.credentials === 'object'
        ? source.credentials
        : source
      : {}
  const chatgptAccountId = firstString(
    source?.chatgpt_account_id,
    nested.chatgpt_account_id,
    source?.account_id,
    nested.account_id,
    source?.accountId,
    nested.accountId,
  )
  const email = firstString(source?.email, nested.email)
  const expiresAt = Number(source?.expires_at || nested.expires_at || 0)
  const rpm = Number(source?.rpm ?? nested.rpm)
  const conc = Number(source?.max_concurrency ?? nested.max_concurrency)
  const account = enrichCodexAccountIdentity({
    access_token: access,
    refresh_token: refresh,
    id_token: idToken,
    expires_at: Number.isFinite(expiresAt) ? expiresAt : 0,
    chatgpt_account_id: chatgptAccountId,
    email: email || null,
    rpm: Number.isFinite(rpm) && rpm > 0 ? rpm : 0,
    max_concurrency: Number.isFinite(conc) && conc > 0 ? conc : 0,
  })
  // Older kernel exports used the email as their account id. Other ids are not emails.
  const legacyId = firstString(nested.id)
  if (!account.email && /^[^\s@]+@[^\s@]+$/.test(legacyId)) account.email = legacyId
  return { ...account, id: account.email || account.chatgpt_account_id || 'codex' }
}

function parseTokenList(text, mode) {
  const tokens = String(text || '')
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean)
  if (!tokens.length) return { ok: false, error: 'empty', message: '凭证不能为空' }
  const first = tokens[0]
  if (looksLikeClaudeSecret(first)) {
    return {
      ok: false,
      error: 'credential_kind_mismatch',
      message: '不能导入 Claude 凭证。GPT 槽需要 ChatGPT/Codex OAuth。',
    }
  }
  const access = mode === 'refresh_token' ? '' : first
  const refresh = mode === 'refresh_token' ? first : ''
  if (!access && !refresh) return { ok: false, error: 'missing_token', message: '需要 access_token 或 refresh_token' }
  return {
    ok: true,
    account: accountFromTokens({}, access, refresh, ''),
    extra_count: Math.max(0, tokens.length - 1),
  }
}

/**
 * Parse Codex CLI auth.json, ChatGPT OAuth JSON, CPR openai document, AT/RT paste.
 * Does not accept Claude sessionKey / Setup Token / Console API Key / OPENAI_API_KEY-only.
 */
export function parseCodexCredentialInput(input, opts = {}) {
  const mode = String(opts.mode || '')
    .trim()
    .toLowerCase()
  if (mode === 'access_token' || mode === 'refresh_token') {
    if (typeof input === 'string') return parseTokenList(input, mode)
    const tokens = extractOauthTokens(input)
    const access = mode === 'access_token' ? tokens.access : ''
    const refresh = mode === 'refresh_token' ? tokens.refresh : tokens.refresh
    if (mode === 'access_token' && !tokens.access) {
      return { ok: false, error: 'missing_token', message: '请粘贴 Access Token' }
    }
    if (mode === 'refresh_token' && !tokens.refresh) {
      return { ok: false, error: 'missing_token', message: '请粘贴 Refresh Token' }
    }
    return {
      ok: true,
      account: accountFromTokens(
        input && typeof input === 'object' ? input : {},
        tokens.access,
        tokens.refresh,
        tokens.idToken,
      ),
    }
  }

  let doc = input
  if (typeof input === 'string') {
    const text = input.trim()
    if (!text) return { ok: false, error: 'empty', message: '凭证不能为空' }
    try {
      doc = JSON.parse(text)
    } catch {
      return {
        ok: false,
        error: 'invalid_json',
        message: '不是合法 JSON。请上传 auth.json / 账号文件，或改用 AT/RT 粘贴。',
      }
    }
  }
  if (!doc || typeof doc !== 'object') {
    return { ok: false, error: 'invalid_json', message: '需要 ChatGPT/Codex OAuth JSON' }
  }
  if (isOpenaiApiKeyOnly(doc)) {
    return {
      ok: false,
      error: 'not_oauth_account',
      message: 'OPENAI_API_KEY 客户端配置不是 OAuth 账号。请导入 auth.json / AT / RT。',
    }
  }
  const candidates = collectImportCandidates(doc)
  for (const candidate of candidates) {
    const tokens = extractOauthTokens(candidate)
    if (!tokens.access && !tokens.refresh) continue
    if (looksLikeClaudeSecret(tokens.access) || looksLikeClaudeSecret(tokens.refresh)) {
      return {
        ok: false,
        error: 'credential_kind_mismatch',
        message: '不能导入 Claude 凭证。GPT 槽需要 ChatGPT/Codex OAuth。',
      }
    }
    return { ok: true, account: accountFromTokens(candidate, tokens.access, tokens.refresh, tokens.idToken) }
  }
  return {
    ok: false,
    error: 'missing_token',
    message: '需要 ChatGPT/Codex OAuth（access_token 或 refresh_token）。不能导入 Claude 凭证。',
  }
}

export function parseCodexImportPayload(body = {}) {
  const mode = String(body.mode || body.import_mode || '')
    .trim()
    .toLowerCase()
  const raw = body.auth_json ?? body.raw ?? body.text ?? body.data
  if (raw != null && raw !== '') return parseCodexCredentialInput(raw, { mode })
  return parseCodexCredentialInput(body, { mode })
}

export function enrichCodexAccountIdentity(account = {}) {
  const next = { ...account }
  const idToken = firstString(next.id_token, next.idToken)
  if (idToken) {
    const idClaims = openaiClaimsFromIdToken(idToken)
    if (idClaims.has_chatgpt_subscription_active_until) {
      next.chatgpt_subscription_active_until = idClaims.chatgpt_subscription_active_until
    }
    if (idClaims.has_chatgpt_plan_type) {
      next.chatgpt_plan_type = idClaims.chatgpt_plan_type
    }
  }
  const fromTokens = openaiIdentityFromOauthTokens(next)
  if (!firstString(next.email)) next.email = fromTokens.email || null
  if (!firstString(next.chatgpt_account_id)) {
    next.chatgpt_account_id = fromTokens.chatgpt_account_id || null
  }
  if (!idToken && !firstString(next.chatgpt_subscription_active_until)) {
    next.chatgpt_subscription_active_until = fromTokens.chatgpt_subscription_active_until || null
  }
  return next
}

export function upsertCodexAccount(projectRoot, vmId, patch = {}, { replaceCredentials = false } = {}) {
  const accounts = readCodexAccounts(projectRoot, vmId)
  const previous = { ...(accounts[0] || {}) }
  // Importing another account must not inherit the previous account's tokens or identity.
  // Refreshes still retain metadata when the provider omits it from the response.
  if (replaceCredentials) {
    for (const key of [
      'id',
      'email',
      'chatgpt_account_id',
      'chatgpt_subscription_active_until',
      'chatgpt_plan_type',
      'access_token',
      'refresh_token',
      'id_token',
      'expires_at',
    ]) {
      delete previous[key]
    }
  }
  const cur = enrichCodexAccountIdentity({ ...previous, ...patch })
  if (!cur.id) cur.id = cur.email || cur.chatgpt_account_id || 'codex'
  if (!accounts.length) accounts.push(cur)
  else accounts[0] = cur
  writeCodexAccounts(projectRoot, vmId, accounts)
  const store = getActiveCodexRuntimeStore()
  if (store) {
    let baseVm = null
    try {
      baseVm = readJsonCached(path.join(projectRoot, 'vms', `${vmId}.json`))
    } catch {}
    store.patch(
      vmId,
      baseVm,
      (draft) => {
        draft.email = cur.email || (replaceCredentials ? null : draft.email)
        draft.chatgpt_account_id = cur.chatgpt_account_id || (replaceCredentials ? null : draft.chatgpt_account_id)
        draft.chatgpt_plan_type = cur.chatgpt_plan_type || (replaceCredentials ? null : draft.chatgpt_plan_type)
        draft.subscription_active_until =
          cur.chatgpt_subscription_active_until || (replaceCredentials ? null : draft.subscription_active_until)
        if (replaceCredentials) {
          draft.refresh_error = null
          draft.refresh_error_at = null
        }
      },
      { critical: replaceCredentials },
    )
  }
  if (cur.email && activeCodexSlotRegistry) {
    try {
      activeCodexSlotRegistry.syncSlotMetadata?.({ rawId: vmId, provider: 'openai', email: cur.email })
    } catch {}
  }
  return cur
}

/** Drop stale manual parks when window caps no longer apply; same contract as persistCodexUsage. */
function reconcileCodexLimitedUntil(vm, now = Date.now()) {
  if (!vm.codex?.extra || typeof vm.codex.extra !== 'object') return
  const parked = codexQuotaPark({ ...vm.codex.extra, codex_limited_until: null }, now, {
    waiveWindowCaps: hasSpendableCodexCredits(vm, now),
  })
  vm.codex.extra = { ...vm.codex.extra }
  if (parked.limited) vm.codex.extra.codex_limited_until = new Date(parked.until).toISOString()
  else delete vm.codex.extra.codex_limited_until
}

/**
 * Persist codex OAuth refresh health onto the vm ticket. Without this, a dead
 * credential lived only in scheduler memory: vm.codex.has_access/has_refresh are
 * import-time snapshots, so a revoked slot kept looking healthy on the panel for
 * days (its quota snapshot just went stale). Writing the top-level refresh_error
 * reuses the panel / availability fallback chains that already read it, and the
 * next successful quota snapshot clears the mark again. Only structural OAuth
 * failures should be marked — transient network/upstream errors stay unmarked.
 */
export function persistCodexCredentialState(
  projectRoot,
  vmId,
  { error = null, at = null, lifecycleTracker = null, actor = 'system' } = {},
) {
  if (!projectRoot || !vmId) return null
  const file = path.join(projectRoot, 'vms', `${vmId}.json`)
  let rawVm
  try {
    rawVm = readJsonCached(file)
  } catch {
    return null
  }
  if (!rawVm || typeof rawVm !== 'object') return null
  const store = getActiveCodexRuntimeStore()
  const bypassVmJson = Boolean(store?.shouldBypassVmJsonHotWrite?.())
  const vm = store ? structuredClone(store.mergeVm(rawVm)) : { ...rawVm }
  const code = error ? String(error) : null
  const prevPendingAutoStop = !code ? sanitizeAutoStop(rawVm.auto_stop || vm.auto_stop) : null
  const clearedPendingAutoStop = prevPendingAutoStop?.state === 'pending'
  if (!clearedPendingAutoStop && (vm.refresh_error || null) === code && (vm.codex?.refresh_error || null) === code) {
    return vm
  }
  vm.codex = vm.codex && typeof vm.codex === 'object' ? { ...vm.codex } : {}
  const errorAt = code ? at || new Date().toISOString() : null
  if (code) {
    vm.refresh_error = code
    vm.codex.refresh_error = code
    vm.codex.refresh_error_at = errorAt
  } else {
    delete vm.refresh_error
    delete vm.codex.refresh_error
    delete vm.codex.refresh_error_at
    if (clearedPendingAutoStop) clearPendingAutoStop(vm)
  }
  if (bypassVmJson && !clearedPendingAutoStop) {
    store.noteVmJsonWriteAvoided(1)
    store.patch(
      vmId,
      vm,
      (draft) => {
        draft.refresh_error = code
        draft.refresh_error_at = errorAt
      },
      { critical: true },
    )
  } else {
    atomicWriteJson(file, vm, { mode: 0o600 })
    if (store) {
      store.patch(
        vmId,
        vm,
        (draft) => {
          draft.refresh_error = code
          draft.refresh_error_at = errorAt
        },
        { critical: true },
      )
    }
  }
  if (clearedPendingAutoStop) {
    const tracker = lifecycleTracker || activeCodexLifecycleTracker
    try {
      tracker?.recordEvent?.({
        slotId: vmId,
        provider: 'openai',
        slotCode: vm.slot_code || null,
        email: vm.codex?.email || vm.email || null,
        ownerUserId: vm.owner_user_id || null,
        eventType: 'auto_close_cancelled',
        reason: 'refresh_recovered',
        detail: prevPendingAutoStop.reason,
        actor: actor || 'system',
        meta: {
          death_reason: prevPendingAutoStop.reason,
          detected_at: prevPendingAutoStop.detected_at,
          previous_due_at: prevPendingAutoStop.due_at,
        },
        idempotencyKey: `auto_close_cancelled:${vmId}:${prevPendingAutoStop.detected_at}:refresh_recovered`,
      })
    } catch {}
  }
  return vm
}

/**
 * Codex grant 死亡（token_revoked / invalidated oauth token）：对齐 claude 池
 * markVmRefreshError 的落点，复用 schedule-state 权威 mutator 写四态
 * unschedulable（仅操作员导入可清）并停调度。上游吊销文案靠 5 分钟内存 hold
 * 挡不住，必须落盘摘池，面板才能显示「不可调度 · 凭证吊销」。
 * 已有其他 unschedulable 诊断（如 organization_disabled）不覆盖，保留原判词。
 */
export function markCodexGrantDead(
  projectRoot,
  vmId,
  detail = null,
  { tokenVersion = null, lifecycleTracker = null, deadSlotReapConfig = null, actor = 'system' } = {},
) {
  if (!projectRoot || !vmId) return null
  const file = path.join(projectRoot, 'vms', `${vmId}.json`)
  let vm
  try {
    vm = readJsonCached(file)
  } catch {
    return null
  }
  if (!vm || typeof vm !== 'object') return null
  if (vm.unschedulable?.reason) return vm
  // 磁盘票在本次 401 之后被操作员换新（重导入/revive）：迟到 park 不得打死新票。
  if (tokenVersion != null && vm.codex?._token_version != null && Number(vm.codex._token_version) > tokenVersion) {
    return vm
  }
  const message = String(detail?.description || detail?.error || detail || '').slice(0, 300) || null
  // 复用四态权威 mutator：字段推导（schedulable/schedule_manual/…）与 claude 池同源。
  applyUnschedulable(vm, 'oauth_revoked', { message, upstream: detail?.status || null })
  if (String(vm.status || '').toLowerCase() === 'running') vm.status = 'paused'
  const reapCfg = normalizeDeadSlotReapConfig(deadSlotReapConfig ?? activeCodexDeadSlotReapConfigGetter?.() ?? {})
  const isHardDown = HARD_DOWN_VM_STATUSES.has(String(vm.status || '').toLowerCase())
  let newlyArmed = false
  let armedStop = null
  if (reapCfg.enabled && !isHardDown) {
    const existingStop = sanitizeAutoStop(vm.auto_stop)
    const nextStop = applyAutoStopPending(existingStop, {
      reason: 'oauth_revoked',
      detail: message,
      delaySec: reapCfg.delay_sec,
      unschedulableAt: vm.unschedulable?.at || null,
    })
    const unchanged =
      nextStop.state !== 'pending' ||
      (existingStop?.state === 'pending' &&
        existingStop.detected_at === nextStop.detected_at &&
        existingStop.due_at === nextStop.due_at)
    if (!unchanged) {
      vm.auto_stop = nextStop
      newlyArmed = true
      armedStop = nextStop
    }
  }
  atomicWriteJson(file, vm, { mode: 0o600 })
  const store = getActiveCodexRuntimeStore()
  if (store) {
    store.patch(
      vmId,
      vm,
      (draft) => {
        draft.refresh_error = 'oauth_revoked'
        draft.refresh_error_at = new Date().toISOString()
      },
      { critical: true },
    )
  }
  const tracker = lifecycleTracker || activeCodexLifecycleTracker
  if (tracker) {
    try {
      tracker.onCredentialEnded?.({
        slotId: vmId,
        provider: 'openai',
        status: 'revoked',
        reason: 'oauth_revoked',
        endDetail: message,
        actor: actor || 'system',
      })
    } catch {}
    if (newlyArmed && armedStop) {
      try {
        tracker.recordEvent?.({
          slotId: vmId,
          provider: 'openai',
          slotCode: vm.slot_code || null,
          email: vm.codex?.email || vm.email || null,
          ownerUserId: vm.owner_user_id || null,
          eventType: 'auto_close_scheduled',
          reason: 'oauth_revoked',
          detail: message,
          actor: actor || 'system',
          meta: {
            detected_at: armedStop.detected_at,
            due_at: armedStop.due_at,
            delay_sec: armedStop.delay_sec,
          },
          idempotencyKey: `auto_close_scheduled:${vmId}:${armedStop.detected_at}:oauth_revoked`,
        })
      } catch {}
    }
  }
  return vm
}

export function persistCodexQuotaSnapshot(
  projectRoot,
  vmId,
  { extra, resetCredits, credits, planType, email, now, slotRegistry = null, lifecycleTracker = null } = {},
) {
  if (!projectRoot || !vmId) throw new Error('projectRoot and vmId required')
  const stampNow = Number.isFinite(now) ? Number(now) : Date.now()
  const file = path.join(projectRoot, 'vms', `${vmId}.json`)
  let rawVm
  try {
    rawVm = readJsonCached(file)
  } catch {
    return null
  }
  if (!rawVm || typeof rawVm !== 'object') return null
  const store = getActiveCodexRuntimeStore()
  const bypassVmJson = Boolean(store?.shouldBypassVmJsonHotWrite?.())
  const vm = store ? structuredClone(store.mergeVm(rawVm)) : { ...rawVm }
  vm.codex = vm.codex && typeof vm.codex === 'object' ? { ...vm.codex } : {}
  if (extra && typeof extra === 'object') {
    vm.codex.extra = { ...(vm.codex.extra || {}), ...extra }
    vm.codex.usage = buildCodexUsageView(extraToCodexSnapshot(vm.codex.extra))
  }
  if (credits) vm.codex.credits = credits
  if (extra && typeof extra === 'object') {
    reconcileCodexLimitedUntil(vm, stampNow)
  } else if (credits && hasSpendableCodexCredits(vm, stampNow) && vm.codex.extra?.codex_limited_until) {
    vm.codex.extra = { ...vm.codex.extra }
    delete vm.codex.extra.codex_limited_until
  }
  const plan = String(planType || '').trim()
  if (plan) vm.codex.plan_type = plan
  const cleanEmail = firstString(email)
  if (cleanEmail && cleanEmail !== firstString(vm.codex.email)) {
    vm.codex.email = cleanEmail
  }
  if (resetCredits && typeof resetCredits === 'object') {
    vm.codex.reset_credits = {
      available_count: Math.max(0, Number(resetCredits.available_count) || 0),
      credits: Array.isArray(resetCredits.credits)
        ? resetCredits.credits
            .map((row) => ({ expires_at: String(row?.expires_at || '').trim() }))
            .filter((row) => row.expires_at)
        : [],
      fetched_at: resetCredits.fetched_at || new Date().toISOString(),
    }
  }
  // A live quota sample means the credential just worked: clear any stale refresh mark.
  if (vm.refresh_error || vm.codex?.refresh_error) {
    delete vm.refresh_error
    vm.codex = { ...vm.codex }
    delete vm.codex.refresh_error
    delete vm.codex.refresh_error_at
  }
  vm.updated_at = new Date(stampNow).toISOString()
  if (bypassVmJson) {
    store.noteVmJsonWriteAvoided(1)
    store.put(vmId, buildCodexRuntimeFromVm(vm, { now: stampNow }), { critical: true, now: stampNow })
  } else {
    atomicWriteJson(file, vm, { mode: 0o600 })
    if (store) {
      store.put(vmId, buildCodexRuntimeFromVm(vm, { now: stampNow }), { critical: true, now: stampNow })
    }
  }
  if (cleanEmail) {
    try {
      const accounts = readCodexAccounts(projectRoot, vmId)
      if (accounts.length && firstString(accounts[0]?.email) !== cleanEmail) {
        const nextFirst = { ...accounts[0], email: cleanEmail }
        if (!nextFirst.id || nextFirst.id === 'codex') nextFirst.id = cleanEmail
        accounts[0] = nextFirst
        writeCodexAccounts(projectRoot, vmId, accounts)
      }
    } catch {}
    const reg = slotRegistry || activeCodexSlotRegistry
    const tracker = lifecycleTracker || activeCodexLifecycleTracker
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
          externalAccountId: vm?.codex?.chatgpt_account_id || null,
          email: cleanEmail,
        })
      }
    } catch {}
  }
  return vm
}

export function summarizeCodexSlot(projectRoot, rawVm = {}) {
  const store = getActiveCodexRuntimeStore()
  const vm = store && rawVm?.id ? store.mergeVm(rawVm) : rawVm
  const accounts = projectRoot && vm?.id ? readCodexAccounts(projectRoot, vm.id) : []
  const first = enrichCodexAccountIdentity(accounts[0] || {})
  const extra = vm.codex?.extra || vm.codex_extra || {}
  // extra is the source of truth; the stored view is only a fallback for slots without extra.
  const usage = buildCodexUsageView(Object.keys(extra).length ? extraToCodexSnapshot(extra) : vm.codex?.usage || {})
  const hasAccess = !!(first.access_token || vm.codex?.has_access)
  const hasRefresh = !!(first.refresh_token || vm.codex?.has_refresh)
  return {
    platform: 'openai',
    family: 'codex',
    has_token: hasAccess || hasRefresh,
    has_refresh: hasRefresh,
    email: first.email || vm.codex?.email || vm.email || null,
    expires_at: first.expires_at || vm.codex?.expires_at || null,
    chatgpt_account_id: first.chatgpt_account_id || vm.codex?.chatgpt_account_id || null,
    chatgpt_subscription_active_until:
      first.chatgpt_subscription_active_until || vm.codex?.chatgpt_subscription_active_until || null,
    chatgpt_plan_type: first.chatgpt_plan_type || vm.codex?.chatgpt_plan_type || null,
    account_count: accounts.length,
    usage,
    reset_credits: vm.codex?.reset_credits || null,
    credits: vm.codex?.credits || null,
    plan_type: vm.codex?.plan_type || null,
    // 凭证健康状态透出：oauth_revoked=吊销 / refresh_rejected=刷新被拒 / null=健康。
    // 面板据此显示具体状态而非笼统「受限」。
    refresh_error: vm.codex?.refresh_error || vm.refresh_error || null,
    refresh_error_at: vm.codex?.refresh_error_at || null,
  }
}

const CODEX_UUID_V4_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i

function validCodexInstallationId(value) {
  const s = String(value || '')
    .trim()
    .toLowerCase()
  return CODEX_UUID_V4_RE.test(s) ? s : ''
}

function readLegacyCodexInstallationId(vm, projectRoot, existingProfile = null) {
  const fromProfile = validCodexInstallationId(existingProfile?.device?.installation_id)
  if (fromProfile) return fromProfile
  const fromCodex = validCodexInstallationId(vm?.codex?.installation_id)
  if (fromCodex) return fromCodex
  if (projectRoot && vm?.id) {
    try {
      const file = path.join(projectRoot, 'vms', vm.id, 'run', 'codex-installation-id')
      const fromFile = validCodexInstallationId(fs.readFileSync(file, 'utf8'))
      if (fromFile) return fromFile
    } catch {}
  }
  const fromDevice = validCodexInstallationId(vm?.device_id)
  if (fromDevice) return fromDevice
  return ''
}

function proxyBoundIpOf(vm) {
  const host = String(vm?.proxy?.exit_ip || vm?.proxy?.geo?.ip || vm?.proxy?.host || '').trim()
  if (!host || host.toLowerCase() === 'local') return null
  return host
}

function stripStaleContainerFields(record, { oldType, migratedAt, installationId } = {}) {
  const next = { ...record }
  const running = String(next.status || '').toLowerCase() === 'running'
  next.runtime = {
    type: RUNTIME_HOST,
    migrated_from: oldType,
    migrated_at: migratedAt,
    stopped: !running,
  }
  if (oldType === 'docker' && record.desktop) {
    // Keep the original volume address for explicit reset/delete, never for host startup.
    next.runtime.desktop_profile = { container: record.runtime?.container || null }
  }
  delete next.runtime_type
  delete next.container
  delete next.machine
  delete next.desktop
  if (installationId) {
    next.codex = {
      ...(next.codex && typeof next.codex === 'object' ? next.codex : {}),
      installation_id: installationId,
    }
  }
  next.updated_at = migratedAt
  return next
}

/**
 * Migrate a legacy Docker/KVM Codex slot to host runtime (`runtime.type = 'host'`).
 *
 * - Idempotent: if already `host`, returns `{ ok: true, already_host: true }`.
 * - Stops and removes any real legacy shell container without touching
 *   `vms/<id>/codex-credentials.json`, `vm.json` credentials/proxy/stats.
 * - Preserves legacy `installation_id` (priority: existing `computer-profile.json`
 *   -> `vm.codex.installation_id` -> `vms/<id>/run/codex-installation-id` -> `vm.device_id`)
 *   when creating `data/computers/<id>/`.
 * - Switches `vm.runtime` to `{ type: 'host', migrated_from, migrated_at }` and clears
 *   stale container metadata.
 */
export async function migrateCodexSlotToHost(vm, deps = {}) {
  if (!vm || typeof vm !== 'object' || !vm.id) {
    return { ok: false, code: 'vm_required', error: 'vm required' }
  }
  if (!isCodexVm(vm)) {
    return { ok: false, code: 'not_codex_slot', error: 'only Codex slots can migrate to host runtime' }
  }
  const projectRoot = String(deps.projectRoot || '').trim()
  const computerDir = projectRoot ? path.join(projectRoot, 'data', 'computers', vm.id) : ''
  const readProfile = deps.readProfile || readComputerProfile
  const existingProfile = computerDir ? readProfile(computerDir) : null
  const oldType = runtimeKind(vm)

  if (oldType === RUNTIME_HOST) {
    const installationId = readLegacyCodexInstallationId(vm, projectRoot, existingProfile) || null
    return {
      ok: true,
      vm_id: vm.id,
      already_host: true,
      migrated: false,
      previous_runtime: RUNTIME_HOST,
      runtime: vm.runtime,
      installation_id: installationId,
      container_removed: false,
      computer_dir: computerDir || null,
      vm,
    }
  }

  if (vm.desktop && oldType === 'docker') {
    // End the companion before dropping its network namespace. Migration is
    // not deletion: retain the profile volume for a possible rollback.
    // Best effort, like every other desktop cleanup: an unreachable engine
    // leaves a stale companion behind (the netns goes with the slot container
    // anyway), it must not abort the migration half-way.
    const stopDesktop = deps.stopDesktop || (await import('./slot-desktop.mjs')).stopSlotDesktop
    try {
      await stopDesktop(vm)
    } catch (e) {
      console.warn('[codex-migrate-host]', vm.id, 'desktop stop failed:', e?.message || e)
    }
  }
  let containerRemoved = false
  if (typeof deps.stopCodexKernel === 'function') {
    await deps.stopCodexKernel(vm.id)
  }
  if (typeof deps.stopContainer === 'function' || typeof deps.destroyContainer === 'function') {
    if (typeof deps.stopContainer === 'function') {
      const stopped = await deps.stopContainer(vm)
      if (stopped?.ok === false) {
        return {
          ok: false,
          code: stopped.code || 'legacy_container_stop_failed',
          error: stopped.error || 'failed to stop legacy Codex container',
        }
      }
    }
    if (typeof deps.destroyContainer === 'function') {
      const destroyed = await deps.destroyContainer(vm)
      if (destroyed?.ok === false) {
        return {
          ok: false,
          code: destroyed.code || 'legacy_container_destroy_failed',
          error: destroyed.error || 'failed to destroy legacy Codex container',
        }
      }
      containerRemoved = destroyed?.action === 'removed' || destroyed?.removed === true
    }
  } else {
    const { slotHost } = await import('./slot-host.mjs')
    const host = slotHost(vm)
    const stopped = await host.stop(vm)
    if (stopped?.ok === false) {
      return {
        ok: false,
        code: stopped.code || 'legacy_container_stop_failed',
        error: stopped.error || 'failed to stop legacy Codex container',
      }
    }
    const destroyed = await host.destroy(vm, { requireConfirmation: false })
    if (destroyed?.ok === false) {
      return {
        ok: false,
        code: destroyed.code || 'legacy_container_destroy_failed',
        error: destroyed.error || 'failed to destroy legacy Codex container',
      }
    }
    containerRemoved = destroyed?.action === 'removed'
  }

  const preservedInstallationId = readLegacyCodexInstallationId(vm, projectRoot, existingProfile)
  const boundIp = deps.boundIp ?? proxyBoundIpOf(vm)
  const proxyGeo = deps.proxyGeo ?? (vm.proxy?.geo && typeof vm.proxy.geo === 'object' ? vm.proxy.geo : null)
  let identityResult = null
  const createIdentity = deps.createIdentity || (projectRoot ? createUnifiedComputerIdentity : null)
  if (typeof createIdentity === 'function') {
    identityResult = await createIdentity({
      projectRoot,
      envId: vm.id,
      outDir: computerDir || undefined,
      provider: 'codex',
      platform: 'linux',
      boundIp,
      requestIp: boundIp,
      proxyGeo,
      ...(preservedInstallationId ? { preserveInstallationId: preservedInstallationId } : {}),
    })
  }
  const installationId =
    validCodexInstallationId(identityResult?.profile?.device?.installation_id) || preservedInstallationId || null
  const migratedAt = typeof deps.now === 'function' ? deps.now() : new Date().toISOString()

  let persisted = null
  if (typeof deps.persistVm === 'function') {
    persisted = await deps.persistVm(vm.id, (current) =>
      stripStaleContainerFields(current || vm, { oldType, migratedAt, installationId }),
    )
  } else if (projectRoot) {
    const vmPath = path.join(projectRoot, 'vms', `${vm.id}.json`)
    let base = vm
    try {
      if (fs.existsSync(vmPath)) {
        const onDisk = readJsonCached(vmPath)
        if (onDisk && typeof onDisk === 'object') base = onDisk
      }
    } catch {}
    persisted = stripStaleContainerFields(base, { oldType, migratedAt, installationId })
    if (fs.existsSync(path.dirname(vmPath))) {
      atomicWriteJson(vmPath, persisted, { mode: 0o600 })
    }
  } else {
    persisted = stripStaleContainerFields(vm, { oldType, migratedAt, installationId })
  }

  return {
    ok: true,
    vm_id: vm.id,
    already_host: false,
    migrated: true,
    previous_runtime: oldType,
    migrated_from: oldType,
    migrated_at: migratedAt,
    runtime: persisted.runtime,
    installation_id: installationId,
    installation_id_preserved: Boolean(preservedInstallationId && installationId === preservedInstallationId),
    container_removed: containerRemoved,
    computer_dir: identityResult?.computerDir || computerDir || null,
    computer_profile: identityResult?.profile || existingProfile || null,
    vm: persisted,
  }
}
