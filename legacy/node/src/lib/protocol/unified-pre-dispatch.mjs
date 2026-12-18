/**
 * @deprecated (legacy; planned removal after v1.5.150)
 * Unified pre-dispatch JEV intercept gate (SSOT).
 *
 * Every public inference, generation, search, and Responses WebSocket frame
 * must pass through `runUnifiedPreDispatch` BEFORE any VM/Gemini/API slot
 * reservation. Metadata and token-counting routes (`/v1/models`, `/v1beta/models`,
 * `/v1/messages/count_tokens`) stay on their own non-inference handlers.
 *
 * Security invariant: `jev_downgrade_pool_id` is produced exclusively by
 * trusted server-side JEV / risk_audit_policy evaluation and stamped with an
 * unforgeable Symbol tag; caller headers or body fields can never inject it.
 */
import { keyAllowsVm, vmGroupType } from '../admin/key-scope.mjs'
import { findAccount } from '../admin/panel-api.mjs'
import { vmMatchesOwnerScope } from '../admin/resource-owner.mjs'
import { getCacheRuntime } from '../cache/index.mjs'
import { makePolicyBlockError, POLICY_BLOCK_MESSAGE } from '../core/errors.mjs'
import {
  REFUSAL_DEVICE_BLOCK_SETTING,
  REFUSAL_GEMINI_429_BLOCK_SETTING,
  REFUSAL_GUARD_SETTING,
  REFUSAL_SESSION_BLOCK_SETTING,
  REFUSAL_SIMILARITY_SETTING,
  REFUSAL_SIMILARITY_VALUE_SETTING,
  REFUSAL_UPSTREAM_400_BLOCK_SETTING,
  RISK_AUDIT_SETTING,
  refusalAuditIdentity,
  refusalGuardPolicy,
  requestTrustsInboundDevice,
  resolveAuditSessionIdentity,
  riskPrincipal,
} from '../core/refusal-guard.mjs'
import { DB_INSTANCE_ID, getDb, getPgPool, isDbOpen } from '../db/database.mjs'
import { RefusalDeviceBlocksRepo } from '../db/repos/refusal-device-blocks-repo.mjs'
import { RefusalGuardsRepo } from '../db/repos/refusal-guards-repo.mjs'
import { RefusalSessionBlocksRepo } from '../db/repos/refusal-session-blocks-repo.mjs'
import { SettingsRepo } from '../db/repos/settings-repo.mjs'
import { listVms } from '../vm/vm-registry.mjs'
import { normalizeJevProfile, runProtocolIntercept } from './intercept-gate.mjs'
import { JEV_SETTING, readJevConfig, scopeAccountFromGeminiEnv, scopeAccountFromVm } from './jev-intercept.mjs'

const TRUSTED_DECISION_TAG = Symbol('vm2api.trusted_pre_dispatch')
const SETTING_MISSING = Symbol('vm2api.setting_missing')

const REFUSAL_POLICY_SETTING_KEYS = Object.freeze([
  REFUSAL_GUARD_SETTING,
  REFUSAL_SIMILARITY_SETTING,
  REFUSAL_SIMILARITY_VALUE_SETTING,
  REFUSAL_DEVICE_BLOCK_SETTING,
  REFUSAL_SESSION_BLOCK_SETTING,
  REFUSAL_GEMINI_429_BLOCK_SETTING,
  REFUSAL_UPSTREAM_400_BLOCK_SETTING,
  RISK_AUDIT_SETTING,
])

const cachedSettingsRepos = new WeakMap()
const cachedRefusalGuardsRepos = new WeakMap()
const cachedRefusalDeviceRepos = new WeakMap()
const cachedRefusalSessionRepos = new WeakMap()

function resolveTargetDb(db = null) {
  if (db) return db
  return isDbOpen() ? getDb() : null
}

function getCachedRepo(cacheMap, Factory, db = null) {
  try {
    const targetDb = resolveTargetDb(db)
    if (!targetDb) return null
    let repo = cacheMap.get(targetDb)
    if (!repo) {
      repo = new Factory(targetDb)
      cacheMap.set(targetDb, repo)
    }
    return repo
  } catch {
    return null
  }
}

export function getCachedSettingsRepo(db = null) {
  return getCachedRepo(cachedSettingsRepos, SettingsRepo, db)
}

export function getCachedRefusalGuardsRepo(db = null) {
  return getCachedRepo(cachedRefusalGuardsRepos, RefusalGuardsRepo, db)
}

export function getCachedRefusalDeviceBlocksRepo(db = null) {
  return getCachedRepo(cachedRefusalDeviceRepos, RefusalDeviceBlocksRepo, db)
}

export function getCachedRefusalSessionBlocksRepo(db = null) {
  return getCachedRepo(cachedRefusalSessionRepos, RefusalSessionBlocksRepo, db)
}

function resolveEntityCache(cache = null) {
  if (cache) {
    if (cache.entity && typeof cache.entity.getSetting === 'function') {
      return { entity: cache.entity, enabled: cache.client?.enabled !== false }
    }
    if (typeof cache.getSetting === 'function') {
      return { entity: cache, enabled: cache.cache?.enabled !== false }
    }
    return null
  }
  try {
    const rt = getCacheRuntime()
    if (!rt?.entity) return null
    return { entity: rt.entity, enabled: rt.client?.enabled !== false }
  } catch {
    return null
  }
}

function settingCacheKey(db, key) {
  return db?.engine === 'postgres' ? String(key) : `${db?.[DB_INSTANCE_ID] || 'sqlite'}:${key}`
}

function isCachedSettingFound(wrapped) {
  if (!wrapped || typeof wrapped !== 'object') return false
  if (wrapped.__missing || wrapped.found === false) return false
  return wrapped.found === true || Object.hasOwn(wrapped, 'value')
}

async function loadSettingWrappedAsync(targetDb, repo, key) {
  const pool = targetDb?.pgPool || (targetDb?.engine === 'postgres' ? getPgPool() : null)
  if (pool && typeof pool.query === 'function') {
    try {
      const res = await pool.query('SELECT value FROM settings WHERE key = $1', [key])
      const row = res?.rows?.[0]
      if (!row) return { found: false, value: null }
      try {
        return { found: true, value: JSON.parse(row.value) }
      } catch {
        return { found: false, value: null }
      }
    } catch {
      // Fall back to sync SettingsRepo if async pool query fails
    }
  }
  const val = repo.get(key, SETTING_MISSING)
  return val === SETTING_MISSING ? { found: false, value: null } : { found: true, value: val }
}

/**
 * Sync EntityCache-backed setting reader (L1 + fire-and-forget L2 write).
 * Seamlessly falls back to `SettingsRepo.get` when cache is unavailable/disabled.
 */
export function readCachedSettingSync(key, fallback = null, { settings = null, db = null, cache = null } = {}) {
  if (settings) return settings.get(key, fallback)
  const targetDb = resolveTargetDb(db)
  if (!targetDb) return fallback
  const repo = getCachedSettingsRepo(targetDb)
  if (!repo) return fallback
  const ec = resolveEntityCache(cache)
  if (!ec || !ec.enabled || typeof ec.entity.getSettingSync !== 'function') {
    return repo.get(key, fallback)
  }
  const wrapped = ec.entity.getSettingSync(settingCacheKey(targetDb, key), () => {
    const val = repo.get(key, SETTING_MISSING)
    return val === SETTING_MISSING ? { found: false, value: null } : { found: true, value: val }
  })
  if (!isCachedSettingFound(wrapped)) return fallback
  return wrapped.value
}

/**
 * Async EntityCache-backed setting reader (L1 + Redis L2 + singleflight + async pgPool).
 * Seamlessly falls back to `SettingsRepo.get` when cache is unavailable/disabled.
 */
export async function readCachedSettingAsync(key, fallback = null, { settings = null, db = null, cache = null } = {}) {
  if (settings) return settings.get(key, fallback)
  const targetDb = resolveTargetDb(db)
  if (!targetDb) return fallback
  const repo = getCachedSettingsRepo(targetDb)
  if (!repo) return fallback
  const ec = resolveEntityCache(cache)
  if (!ec || !ec.enabled || typeof ec.entity.getSetting !== 'function') {
    const wrapped = await loadSettingWrappedAsync(targetDb, repo, key)
    return !isCachedSettingFound(wrapped) ? fallback : wrapped.value
  }
  const wrapped = await ec.entity.getSetting(settingCacheKey(targetDb, key), () =>
    loadSettingWrappedAsync(targetDb, repo, key),
  )
  if (!isCachedSettingFound(wrapped)) return fallback
  return wrapped.value
}

export function isTrustedGateDecision(decision) {
  return Boolean(decision && typeof decision === 'object' && decision[TRUSTED_DECISION_TAG] === true)
}

/**
 * Extract strictly client-safe error fields from a blocking `GateDecision`.
 * Never exposes internal log fields (`decision.error_code`, `decision.message`,
 * `decision.error_details` / `jev_score_*`); falls back to a disguised 429
 * overload error if `decision.error.body` is absent.
 */
export function clientBlockErrorOf(decision) {
  const err = decision?.error?.body?.error
  if (err && typeof err === 'object') {
    const hasDetails = Boolean(err.details && typeof err.details === 'object' && Object.keys(err.details).length)
    return {
      status: Number(decision?.error?.status) || Number(decision?.status) || 400,
      type: err.type || 'api_error',
      code: err.code || 'api_error',
      message: err.message || POLICY_BLOCK_MESSAGE,
      details: hasDetails ? err.details : undefined,
      requestId: err.request_id || undefined,
      body: decision.error.body,
    }
  }
  const fallback = makePolicyBlockError({ requestId: decision?.audit_id || undefined })
  return {
    status: fallback.status,
    type: fallback.body.error.type,
    code: fallback.body.error.code,
    message: fallback.body.error.message,
    details: undefined,
    requestId: fallback.body.error.request_id || undefined,
    body: fallback.body,
  }
}

export function readRuntimeJevConfig(settings = null, opts = {}) {
  try {
    return readJevConfig((key, fallback) => readCachedSettingSync(key, fallback, { settings, ...opts }))
  } catch {
    return readJevConfig()
  }
}

export async function readRuntimeJevConfigAsync(settings = null, opts = {}) {
  if (settings) return readRuntimeJevConfig(settings, opts)
  try {
    const val = await readCachedSettingAsync(JEV_SETTING, SETTING_MISSING, opts)
    return readJevConfig((_key, fallback) => (val === SETTING_MISSING ? fallback : val))
  } catch {
    return readJevConfig()
  }
}

export function readRuntimeRefusalPolicy(settings = null, opts = {}) {
  try {
    return refusalGuardPolicy((key, fallback) => readCachedSettingSync(key, fallback, { settings, ...opts }))
  } catch {
    return refusalGuardPolicy()
  }
}

export async function readRuntimeRefusalPolicyAsync(settings = null, opts = {}) {
  if (settings) return readRuntimeRefusalPolicy(settings, opts)
  try {
    const entries = await Promise.all(
      REFUSAL_POLICY_SETTING_KEYS.map(async (key) => [key, await readCachedSettingAsync(key, SETTING_MISSING, opts)]),
    )
    const values = new Map(entries)
    return refusalGuardPolicy((key, fallback) => {
      const val = values.get(key)
      return val === undefined || val === SETTING_MISSING ? fallback : val
    })
  } catch {
    return refusalGuardPolicy()
  }
}

export function resolveRiskRepos({
  settings = null,
  refusalGuards = null,
  refusalDevices = null,
  refusalSessions = null,
  db = null,
  cache = null,
} = {}) {
  return {
    policy: readRuntimeRefusalPolicy(settings, { db, cache }),
    repo: refusalGuards || getCachedRefusalGuardsRepo(db),
    devices: refusalDevices || getCachedRefusalDeviceBlocksRepo(db),
    sessions: refusalSessions || getCachedRefusalSessionBlocksRepo(db),
  }
}

export async function resolveRiskReposAsync({
  settings = null,
  refusalGuards = null,
  refusalDevices = null,
  refusalSessions = null,
  db = null,
  cache = null,
} = {}) {
  return {
    policy: await readRuntimeRefusalPolicyAsync(settings, { db, cache }),
    repo: refusalGuards || getCachedRefusalGuardsRepo(db),
    devices: refusalDevices || getCachedRefusalDeviceBlocksRepo(db),
    sessions: refusalSessions || getCachedRefusalSessionBlocksRepo(db),
  }
}

/**
 * Statically project eligible VMs for the current request's key/owner/platform
 * scope so legacy `jev.account_ids` / `account_platform_plans` are decided
 * BEFORE slot reservation instead of deferring to Phase 3 `scope-wait`.
 */
export function projectCandidateAccounts({
  projectRoot = '',
  keyScope = null,
  ownerScope = null,
  platform = '',
  accountQuota = null,
} = {}) {
  if (!projectRoot) return []
  let vms
  try {
    vms = listVms(projectRoot)
  } catch {
    return []
  }
  if (!Array.isArray(vms) || !vms.length) return []
  const wantPlatform = String(platform || '')
    .trim()
    .toLowerCase()
  const accounts = []
  for (const vm of vms) {
    if (!vm || vm.disabled || vm.schedulable === false) continue
    if (ownerScope && !vmMatchesOwnerScope(vm, ownerScope)) continue
    if (keyScope && !keyAllowsVm(keyScope, vm)) continue
    if (wantPlatform && wantPlatform !== 'all') {
      const vmType = vmGroupType(vm)
      if (wantPlatform === 'openai' || wantPlatform === 'gpt' || wantPlatform === 'codex') {
        if (vmType !== 'openai') continue
      } else if (wantPlatform === 'anthropic' || wantPlatform === 'claude') {
        if (vmType !== 'anthropic') continue
      }
    }
    const unified = accountQuota ? findAccount(accountQuota, vm)?.unified : null
    const account = scopeAccountFromVm(vm, unified)
    if (account) accounts.push(account)
  }
  return accounts
}

export function projectGeminiCandidateAccounts(geminiEnvs = [], { allowedEnvIds = null, ownerScope = null } = {}) {
  const allowed =
    allowedEnvIds instanceof Set ? allowedEnvIds : Array.isArray(allowedEnvIds) ? new Set(allowedEnvIds) : null
  const accounts = []
  for (const env of Array.isArray(geminiEnvs) ? geminiEnvs : []) {
    if (!env || typeof env !== 'object') continue
    if (env.schedulable === false || env.enabled === false) continue
    if (env.auth_state && env.auth_state !== 'authorized') continue
    const envId = String(env.id || env.env_id || '').trim()
    if (!envId) continue
    if (allowed && !allowed.has(envId)) continue
    if (ownerScope && !vmMatchesOwnerScope(env, ownerScope)) continue
    const account = scopeAccountFromGeminiEnv(env)
    if (account) accounts.push(account)
  }
  return accounts
}

function sealDecision(decision) {
  Object.defineProperty(decision, TRUSTED_DECISION_TAG, {
    value: true,
    enumerable: false,
    configurable: false,
    writable: false,
  })
  return Object.freeze(decision)
}

/**
 * Normalize raw `runProtocolIntercept` verdict into Architecture v4 §2.2
 * `GateDecision`: `allow | block | downgrade`.
 */
export function toGateDecision(rawDecision, { requestId = '', backend = '' } = {}) {
  const decisionBackend = backend ? String(backend) : ''
  if (!rawDecision || rawDecision.action === 'pass') {
    const route = rawDecision?.route || null
    if (route && typeof route === 'object' && route.target) {
      return sealDecision({
        action: 'downgrade',
        ...(decisionBackend ? { backend: decisionBackend } : {}),
        ...(route.kind === 'pool' ? { jev_downgrade_pool_id: String(route.target) } : {}),
        ...(route.kind === 'model' ? { override_model: String(route.target) } : {}),
        ...(route.kind === 'endpoint' ? { override_endpoint_id: String(route.target) } : {}),
        reason: rawDecision.downgradeReason || `jev:${route.kind || 'downgrade'}`,
        route,
        jev_state: rawDecision.jevState || '',
        scores: rawDecision.jevScores || null,
        audit_id: String(requestId || ''),
        intercept: rawDecision.intercept || null,
        jev_passed: rawDecision.jevPassed === true,
        raw: rawDecision,
      })
    }
    return sealDecision({
      action: 'allow',
      ...(decisionBackend ? { backend: decisionBackend } : {}),
      jev_state: rawDecision?.jevState || '',
      scores: rawDecision?.jevScores || null,
      audit_id: String(requestId || ''),
      intercept: rawDecision?.intercept || null,
      jev_passed: rawDecision?.jevPassed === true,
      raw: rawDecision || null,
    })
  }

  const status = Number(rawDecision.error?.status) || 400
  const retryAfterSec = Number(rawDecision.error?.retryAfterSec)
  return sealDecision({
    action: 'block',
    status,
    error_code: rawDecision.logErrorCode || rawDecision.error?.body?.error?.code || 'policy_blocked',
    message: rawDecision.errorMessage || rawDecision.error?.body?.error?.message || '请求被协议拦截',
    ...(Number.isFinite(retryAfterSec) && retryAfterSec > 0 ? { retry_after_sec: retryAfterSec } : {}),
    error: rawDecision.error,
    via: rawDecision.via || 'jev',
    final_state: rawDecision.final_state || 'policy_blocked',
    intercept: rawDecision.intercept || null,
    jev_state: rawDecision.jevState || null,
    error_details: rawDecision.errorDetails || null,
    raw: rawDecision,
  })
}

/**
 * Single pre-dispatch JEV entry shared by Anthropic, OpenAI HTTP/WS, Gemini,
 * `/v1/alpha/search`, and `/v1/images/*`.
 *
 * Never reads `jev_downgrade_pool_id` or `jev_profile` from caller headers.
 */
export async function runUnifiedPreDispatch({
  req = null,
  inbound,
  body = inbound,
  headers = req?.headers || {},
  identity = null,
  official = false,
  classifier = null,
  zeroInject = false,
  distillRules = null,
  policy = null,
  jev = undefined,
  settings = null,
  repo = null,
  devices = null,
  sessions = null,
  requestId = '',
  account = null,
  scopeMatched = false,
  candidateAccounts = null,
  poolJevProfile = null,
  channel = 'anthropic',
  skipDistill = undefined,
  enforceHardAndJev = undefined,
  bodyCtx = null,
  interceptSession = null,
  mandatoryOnly = false,
  skipMandatory = false,
  backend = 'oauth',
  openaiPlatform = undefined,
  fetchImpl = undefined,
  now = undefined,
} = {}) {
  const effectiveChannel = String(channel || 'anthropic')
    .trim()
    .toLowerCase()
  const effectiveProfile = normalizeJevProfile(poolJevProfile)
  const baseIdentity =
    identity ||
    refusalAuditIdentity({
      inbound,
      body,
      headers,
      principal: req ? riskPrincipal(req) : '',
      trustDevice: requestTrustsInboundDevice(req),
    })
  const resolvedIdentity =
    effectiveChannel === 'gemini' && !baseIdentity?.sessionId
      ? resolveAuditSessionIdentity({
          inbound,
          body,
          headers,
          identity: baseIdentity,
          principal: baseIdentity?.principal || (req ? riskPrincipal(req) : ''),
          channel: 'gemini',
          apiKeyId: req?.apiKeyRecord?.id || '',
          model: body?.model || inbound?.model || '',
        })
      : baseIdentity
  const [resolvedJev, resolvedPolicy] = await Promise.all([
    mandatoryOnly ? null : jev !== undefined ? jev : readRuntimeJevConfigAsync(settings),
    policy || readRuntimeRefusalPolicyAsync(settings),
  ])

  // Public non-Claude generation/search/Gemini endpoints must never be skipped
  // by `openai_platform_enabled=false`.
  const forceGate =
    enforceHardAndJev !== undefined
      ? enforceHardAndJev === true
      : effectiveChannel === 'search' || effectiveChannel === 'images'
  const effectiveSkipDistill =
    skipDistill !== undefined ? skipDistill === true : effectiveChannel === 'search' || effectiveChannel === 'images'

  const rawDecision = await runProtocolIntercept({
    inbound,
    body,
    headers,
    apiKeyId: req?.apiKeyRecord?.id || '',
    identity: resolvedIdentity,
    official,
    classifier,
    zeroInject,
    distillRules,
    policy: resolvedPolicy,
    jev: resolvedJev,
    repo,
    devices,
    sessions,
    requestId,
    account,
    scopeMatched,
    candidateAccounts,
    jevProfile: effectiveProfile,
    preDispatch: true,
    skipDistill: effectiveSkipDistill,
    enforceHardAndJev: forceGate,
    bodyCtx,
    interceptSession,
    mandatoryOnly,
    skipMandatory,
    backend,
    channel: effectiveChannel,
    ...(openaiPlatform !== undefined ? { openaiPlatform } : {}),
    ...(fetchImpl !== undefined ? { fetchImpl } : {}),
    ...(now !== undefined ? { now } : {}),
  })

  return toGateDecision(rawDecision, { requestId, backend })
}
