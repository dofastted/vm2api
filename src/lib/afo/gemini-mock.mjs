/**
 * Experimental opt-in Gemini Mock Mode (`afo_mode.gemini_mock === true`).
 *
 * When enabled (via `VM2API_AFO_GEMINI_MOCK=1` or `afo_mode.gemini_mock: true`
 * while `backend_mode === 'afo'`), stores mock Gemini environments in
 * SettingsRepo (`afo_mock_gemini_envs`) so SQLite & PostgreSQL have 100% parity
 * with zero schema migrations and zero mutations to the real `vm2api-gemini` host
 * daemon. Every returned mock environment explicitly carries:
 *   `mock: true, experimental: true`
 */

import crypto from 'node:crypto'
import { getDb, isDbOpen } from '../db/database.mjs'
import { SettingsRepo } from '../db/repos/settings-repo.mjs'
import { normalizeOwnerId } from '../admin/resource-owner.mjs'
import { calculateCost } from '../admin/pricing.mjs'
import { normalizeGeminiOAuthImport } from '../gemini/oauth-import.mjs'
import { parseGeminiDisplayName, parseGeminiScheduleLevel } from '../gemini/slot-prefs.mjs'
import {
  normalizeSubscriptionAccountKey,
  parseSubscriptionExpiresAt,
  resolveEffectiveSubscriptionExpiry,
} from '../vm/subscription-expiry.mjs'
import { attachSupplierFields } from './supplier-tags.mjs'

export const AFO_MOCK_GEMINI_ENVS_KEY = 'afo_mock_gemini_envs'

const ID_RE = /^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$/
const API_KEY_RE = /^[A-Za-z0-9_-]{20,256}$/
const MAX_CONCURRENCY = 64

export const DEFAULT_MOCK_GEMINI_MODELS = Object.freeze(['gemini-2.5-pro', 'gemini-2.5-flash', 'gemini-3-pro-high'])

const MOCK_MODEL_CATALOG = Object.freeze([
  { id: 'gemini-2.5-pro', provider: 'google', quota_group: 'gemini_pro' },
  { id: 'gemini-2.5-flash', provider: 'google', quota_group: 'gemini_flash' },
  { id: 'gemini-3-pro-high', provider: 'google', quota_group: 'gemini_pro' },
])

function nowIso() {
  return new Date().toISOString()
}

function validId(value) {
  return typeof value === 'string' && ID_RE.test(value)
}

function parseConcurrency(value) {
  return Number.isSafeInteger(value) && value >= 1 && value <= MAX_CONCURRENCY ? value : null
}

function extractImportEmail(raw) {
  if (!raw || typeof raw !== 'object') return null
  const email =
    raw.email ??
    raw.account?.email ??
    raw.credentials?.email ??
    (Array.isArray(raw) ? raw[0]?.email : null) ??
    (Array.isArray(raw.accounts) ? raw.accounts[0]?.email : null)
  if (typeof email !== 'string') return null
  const trimmed = email.trim()
  return trimmed && trimmed.length <= 254 ? trimmed : null
}

function defaultMockAccount({ id, authMethod, email = null, projectId = null }) {
  const checkedAt = nowIso()
  const reset5h = new Date(Date.now() + 5 * 3600_000).toISOString()
  const reset7d = new Date(Date.now() + 7 * 24 * 3600_000).toISOString()
  return {
    state: 'ok',
    checked_at: checkedAt,
    data_at: checkedAt,
    email: email || (authMethod === 'oauth' ? `${id}@mock.gemini.local` : null),
    project_id: projectId || `mock-project-${id.slice(-6)}`,
    region: 'US',
    plan: authMethod === 'oauth' ? 'Gemini Pro (Mock)' : 'API Key (Mock)',
    expires_at: new Date(Date.now() + 30 * 24 * 3600_000).toISOString(),
    model_catalog: [...MOCK_MODEL_CATALOG],
    quotas: DEFAULT_MOCK_GEMINI_MODELS.map((model) => ({
      model,
      remaining_fraction: 0.92,
      reset_at: reset5h,
    })),
    quota_groups: [
      {
        name: 'Gemini Shared (Mock)',
        windows: [
          { id: 'gemini-5h', period: '5h', remaining_fraction: 0.92, reset_at: reset5h },
          { id: 'gemini-weekly', period: 'weekly', remaining_fraction: 0.96, reset_at: reset7d },
        ],
      },
    ],
    credits: [],
  }
}

function normalizeProxyIp(value) {
  if (typeof value !== 'string') return ''
  return value.trim().toLowerCase()
}

export function pickAutoGeminiProxyId(
  proxyPool,
  {
    ownerUserId = null,
    allowPlatformFallback = true,
    usedProxyCounts = null,
    usedProxyIds = null,
    usedEgressIps = null,
    requireUnique = false,
  } = {},
) {
  const pool = typeof proxyPool === 'function' ? proxyPool() : proxyPool
  if (!pool?.snapshot) return null
  const owner = normalizeOwnerId(ownerUserId)

  const geminiCounts = new Map()
  if (usedProxyCounts instanceof Map) {
    for (const [pid, count] of usedProxyCounts.entries()) {
      const key = typeof pid === 'string' ? pid.trim() : ''
      const n = Number(count)
      if (key && Number.isFinite(n) && n > 0) geminiCounts.set(key, (geminiCounts.get(key) || 0) + Math.floor(n))
    }
  } else if (usedProxyCounts && typeof usedProxyCounts === 'object') {
    for (const [pid, count] of Object.entries(usedProxyCounts)) {
      const key = pid.trim()
      const n = Number(count)
      if (key && Number.isFinite(n) && n > 0) geminiCounts.set(key, (geminiCounts.get(key) || 0) + Math.floor(n))
    }
  }
  if (usedProxyIds && typeof usedProxyIds[Symbol.iterator] === 'function') {
    for (const pid of usedProxyIds) {
      const key = typeof pid === 'string' ? pid.trim() : ''
      if (key && !geminiCounts.has(key)) geminiCounts.set(key, 1)
    }
  }

  const usedIps = new Set()
  if (usedEgressIps && typeof usedEgressIps[Symbol.iterator] === 'function') {
    for (const ip of usedEgressIps) {
      const norm = normalizeProxyIp(ip)
      if (norm) usedIps.add(norm)
    }
  }

  const listFor = (targetOwner) =>
    (pool.snapshot({ ownerUserId: targetOwner })?.proxies || []).filter((p) => {
      if (!p?.id || !p.enabled) return false
      if (p.kind === 'local' || String(p.id).startsWith('px-local')) return false
      if (p.status === 'dead' || p.status === 'fail' || p.blocked_reason) return false
      const pOwner = normalizeOwnerId(p.owner_user_id)
      return pOwner === targetOwner
    })

  const collectUsedPoolIps = (list) => {
    for (const p of list) {
      if ((geminiCounts.get(p.id) || 0) <= 0) continue
      const ip = normalizeProxyIp(p.geo_ip || p.geo?.ip || '')
      if (ip) usedIps.add(ip)
    }
  }

  const score = (p) => (p.status === 'ok' ? 0 : p.status === 'unknown' ? 1 : 2)
  const geminiCountOf = (p) => geminiCounts.get(p.id) || 0
  const vmCountOf = (p) => (Array.isArray(p.bound_vm_ids) ? p.bound_vm_ids.length : Number(p.bound_count || 0))
  const ipOf = (p) => normalizeProxyIp(p.geo_ip || p.geo?.ip || '')
  const ipUsed = (p) => {
    const ip = ipOf(p)
    return Boolean(ip && usedIps.has(ip))
  }
  const selectFrom = (rawList) => {
    collectUsedPoolIps(rawList)
    const filtered = requireUnique ? rawList.filter((p) => geminiCountOf(p) === 0 && !ipUsed(p)) : rawList
    return filtered.slice().sort((a, b) => {
      const ga = geminiCountOf(a)
      const gb = geminiCountOf(b)
      const usedDiff = (ga > 0 ? 1 : 0) - (gb > 0 ? 1 : 0)
      if (usedDiff !== 0) return usedDiff
      const ipDiff = (ipUsed(a) ? 1 : 0) - (ipUsed(b) ? 1 : 0)
      if (ipDiff !== 0) return ipDiff
      const sd = score(a) - score(b)
      if (sd !== 0) return sd
      const totalDiff = ga + vmCountOf(a) - (gb + vmCountOf(b))
      if (totalDiff !== 0) return totalDiff
      if (ga !== gb) return ga - gb
      return String(a.id).localeCompare(String(b.id))
    })
  }

  if (owner) {
    const owned = selectFrom(listFor(owner))
    if (owned.length) return owned[0].id
    if (!allowPlatformFallback) return null
  }
  const platform = selectFrom(listFor(null))
  return platform[0]?.id || null
}

export class GeminiMockStore {
  constructor({ db = null, settings = null } = {}) {
    this._db = db || null
    this._settings = settings || null
    this._memory = {}
    this._attempts = new Map()
    this._runs = new Map()
  }

  _repo() {
    if (this._settings) return this._settings
    if (this._db) return new SettingsRepo(this._db)
    if (isDbOpen()) return new SettingsRepo(getDb())
    return null
  }

  _readAll() {
    const repo = this._repo()
    if (!repo) return { ...this._memory }
    try {
      const raw = repo.get(AFO_MOCK_GEMINI_ENVS_KEY, {})
      return raw && typeof raw === 'object' && !Array.isArray(raw) ? { ...raw } : {}
    } catch {
      return { ...this._memory }
    }
  }

  _writeAll(next) {
    this._memory = { ...next }
    const repo = this._repo()
    if (repo) repo.set(AFO_MOCK_GEMINI_ENVS_KEY, next)
  }

  list() {
    return Object.values(this._readAll()).sort((a, b) =>
      String(a?.created_at || '').localeCompare(String(b?.created_at || '')),
    )
  }

  get(id) {
    const all = this._readAll()
    return all[id] ? { ...all[id] } : null
  }

  save(env) {
    const all = this._readAll()
    all[env.id] = { ...env }
    this._writeAll(all)
    return all[env.id]
  }

  remove(id) {
    const all = this._readAll()
    if (!Object.hasOwn(all, id)) return false
    delete all[id]
    this._writeAll(all)
    return true
  }

  createAttempt(envId) {
    const attemptId = `mock_${crypto.randomBytes(6).toString('hex')}`
    const state = crypto.randomBytes(12).toString('hex')
    const challenge = crypto.randomBytes(16).toString('base64url')
    const url =
      `https://accounts.google.com/o/oauth2/auth?client_id=mock-antigravity` +
      `&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback` +
      `&response_type=code&code_challenge_method=S256&code_challenge=${challenge}&state=${state}`
    this._attempts.set(attemptId, { envId, state, createdAt: Date.now() })
    return { attempt_id: attemptId, url }
  }

  consumeAttempt(envId, attemptId) {
    const entry = this._attempts.get(attemptId)
    if (!entry || entry.envId !== envId) return false
    this._attempts.delete(attemptId)
    return true
  }

  createRun(envId, model, prompt) {
    const runId = crypto.randomBytes(16).toString('hex')
    const record = {
      envId,
      state: 'completed',
      text: `[mock:${model}] Echo: ${String(prompt || '').slice(0, 120)}`,
      usage: { input_tokens: 12, output_tokens: 16, total_tokens: 28 },
    }
    this._runs.set(runId, record)
    return { run_id: runId, record }
  }

  getRun(envId, runId) {
    const entry = this._runs.get(runId)
    if (!entry || entry.envId !== envId) return null
    return { state: entry.state, text: entry.text, usage: entry.usage }
  }

  cancelRun(envId, runId) {
    const entry = this._runs.get(runId)
    if (!entry || entry.envId !== envId) return false
    this._runs.delete(runId)
    return true
  }
}

export function createGeminiMockPanelHandler({
  mockStore,
  backendModeStore,
  supplierTagStore,
  geminiOwnersRepo = null,
  proxyPool = null,
  panelUsers = null,
  json,
  readBody,
}) {
  const PANEL_PATH = '/api/panel/gemini'

  const envView = (raw) => {
    const ownerUserId = geminiOwnersRepo?.getOwner?.(raw.id) ?? raw.owner_user_id ?? null
    const tag = supplierTagStore?.get?.('gemini', raw.id) || null
    const effectiveSubscription = resolveEffectiveSubscriptionExpiry({
      manualAt: raw.subscription_expires_at ?? null,
      manualAccount: raw.subscription_expires_account ?? null,
      currentAccount: normalizeSubscriptionAccountKey(raw.account?.email),
      oauthAt: null,
    })
    return attachSupplierFields(
      {
        id: raw.id,
        proxy_id: raw.proxy_id || 'px-mock',
        ...(ownerUserId ? { owner_user_id: ownerUserId } : {}),
        ...(effectiveSubscription.subscription_expires_at ? effectiveSubscription : {}),
        proxy_ready: true,
        name: raw.name || raw.id,
        auth_state: raw.auth_state || 'unverified',
        auth_method: raw.auth_method === 'api_key' ? 'api_key' : 'oauth',
        schedulable: raw.schedulable !== false,
        schedule_level: Number.isSafeInteger(raw.schedule_level) ? raw.schedule_level : 5,
        schedule_level_mode: raw.schedule_level_mode === 'manual' ? 'manual' : 'auto',
        ...(raw.oauth_imported ? { oauth_imported: true } : {}),
        kernel_version: 'mock-experimental',
        runtime_ready: raw.auth_state === 'authorized',
        max_concurrency: parseConcurrency(raw.max_concurrency) ?? 10,
        active_slots: 0,
        inflight: 0,
        models: Array.isArray(raw.models) ? raw.models : [],
        models_discovered: Array.isArray(raw.models) && raw.models.length > 0,
        account: raw.account || null,
        last_inference: raw.last_inference || null,
        created_at: raw.created_at,
        updated_at: raw.updated_at,
        billing_ready: false,
        mock: true,
        experimental: true,
      },
      tag,
    )
  }

  return async function handleGeminiMockPanel(req, res, pathname) {
    const ok = (data) => json(res, 200, { ok: true, data })
    const fail = (status, code, message = code) => json(res, status, { ok: false, error: { code, message } })
    res.setHeader?.('Cache-Control', 'no-store')

    const afoCfg = backendModeStore?.getConfig?.() || {
      enabled: true,
      allow_platform_proxy_fallback: true,
      allow_external_owner_ids: true,
    }

    // GET /api/panel/gemini — list mock environments
    if (req.method === 'GET' && pathname === PANEL_PATH) {
      const reqUrl = new URL(req.url || PANEL_PATH, 'http://127.0.0.1')
      const filterOwnerRaw = reqUrl.searchParams.get('owner_user_id')
      const filterOwner = filterOwnerRaw != null && filterOwnerRaw !== '' ? normalizeOwnerId(filterOwnerRaw) : null
      const filterSupplierRaw = reqUrl.searchParams.get('supplier_id')
      const filterSupplier =
        filterSupplierRaw != null && filterSupplierRaw !== '' ? String(filterSupplierRaw).trim() : null

      let envs = mockStore.list().map(envView)
      if (filterOwner) envs = envs.filter((e) => normalizeOwnerId(e.owner_user_id) === filterOwner)
      if (filterSupplier) envs = envs.filter((e) => e.supplier_id === filterSupplier)

      return ok({
        available: true,
        mock: true,
        experimental: true,
        payload_state: 'installed',
        payload_mode: 'experimental_mock',
        payload_issue: null,
        release_activated: true,
        oauth_runtime_issue: null,
        environments: envs,
      })
    }

    // POST /api/panel/gemini/environments — create mock environment
    if (req.method === 'POST' && pathname === `${PANEL_PATH}/environments`) {
      const body = await readBody(req, 64 * 1024).catch(() => null)
      if (!body || typeof body !== 'object' || Array.isArray(body)) {
        return fail(400, 'invalid_json', 'Request body must be a JSON object')
      }
      const name = typeof body.name === 'string' ? body.name.trim() : ''
      const method = body.auth_method ?? 'oauth'
      if (!name || name.length > 80 || !['oauth', 'api_key'].includes(method)) {
        return fail(400, 'gemini_invalid_environment', '无效的 Gemini 环境名称或认证方式')
      }
      const apiKey = typeof body.api_key === 'string' ? body.api_key.trim() : ''
      if ((method === 'api_key' && !API_KEY_RE.test(apiKey)) || (method === 'oauth' && body.api_key != null)) {
        return fail(400, 'gemini_invalid_api_key', '请提供有效格式的 Gemini API Key')
      }
      const hasConcurrency = body.max_concurrency !== undefined
      const maxConcurrency = hasConcurrency ? parseConcurrency(body.max_concurrency) : 10
      if (hasConcurrency && maxConcurrency == null) {
        return fail(400, 'gemini_invalid_concurrency', '并发数必须为 1 到 64 的整数')
      }
      const imported = body.oauth_account
      const accountIndex = body.oauth_account_index !== undefined ? body.oauth_account_index : 0
      const normalizedImport = imported != null ? normalizeGeminiOAuthImport(imported, { accountIndex }) : null
      if (imported != null && (method !== 'oauth' || !normalizedImport)) {
        return fail(400, 'gemini_oauth_import_invalid', 'Google 账号文件中的凭据格式无效')
      }

      const ownerUserId = normalizeOwnerId(body.owner_user_id)
      let proxyId = typeof body.proxy_id === 'string' ? body.proxy_id.trim() : ''
      if (proxyId && !validId(proxyId)) {
        return fail(400, 'gemini_invalid_proxy_id', '代理 ID 格式无效')
      }
      if (!proxyId) {
        const usedProxyCounts = new Map()
        for (const existing of mockStore.list()) {
          const pid = typeof existing?.proxy_id === 'string' ? existing.proxy_id.trim() : ''
          if (pid) usedProxyCounts.set(pid, (usedProxyCounts.get(pid) || 0) + 1)
        }
        proxyId =
          pickAutoGeminiProxyId(proxyPool, {
            ownerUserId,
            allowPlatformFallback: afoCfg.allow_platform_proxy_fallback,
            usedProxyCounts,
          }) || 'px-mock'
      }

      const envId =
        typeof body.id === 'string' && validId(body.id.trim())
          ? body.id.trim()
          : `gmock-${crypto.randomBytes(5).toString('hex')}`
      if (mockStore.get(envId)) {
        return fail(409, 'gemini_environment_conflict', 'Gemini 环境 ID 已存在')
      }

      const ts = nowIso()
      const hasImmediateAuth = method === 'api_key' || normalizedImport != null
      const email = extractImportEmail(imported)
      const record = {
        id: envId,
        name,
        proxy_id: proxyId,
        owner_user_id: ownerUserId,
        auth_method: method,
        auth_state: hasImmediateAuth ? 'authorized' : 'unverified',
        oauth_imported: Boolean(normalizedImport),
        schedulable: true,
        schedule_level: 5,
        schedule_level_mode: 'auto',
        max_concurrency: maxConcurrency ?? 10,
        models: hasImmediateAuth ? [...DEFAULT_MOCK_GEMINI_MODELS] : [],
        account: hasImmediateAuth
          ? defaultMockAccount({ id: envId, authMethod: method, email, projectId: normalizedImport?.project_id })
          : null,
        last_inference: null,
        created_at: ts,
        updated_at: ts,
      }
      mockStore.save(record)
      if (ownerUserId && geminiOwnersRepo?.setOwner) {
        geminiOwnersRepo.setOwner(envId, ownerUserId)
      }
      if (supplierTagStore?.applyFromBody) {
        try {
          supplierTagStore.applyFromBody('gemini', envId, body, {
            fallbackOwnerId: ownerUserId,
            afoMode: afoCfg.enabled,
            defaultSource: afoCfg.enabled ? 'afo' : 'manual',
          })
        } catch (err) {
          mockStore.remove(envId)
          geminiOwnersRepo?.remove?.(envId)
          return fail(err?.status || 400, err?.code || 'invalid_supplier_tag', String(err?.message || err))
        }
      }
      return ok(envView(record))
    }

    const match =
      /^\/api\/panel\/gemini\/environments\/([A-Za-z0-9_-]{1,64})(?:\/(authorization|concurrency|disable|refresh|schedulable|prefs|recover|owner|supplier|import|proxy\/probe|proxy|models|test-chat)(?:\/([^/]+))?)?$/.exec(
        pathname,
      )
    if (!match || !validId(match[1])) return fail(404, 'not_found')
    const [, id, action, runId] = match

    const existing = mockStore.get(id)
    if (!existing) return fail(404, 'gemini_environment_not_found', 'Gemini 环境不存在')

    // GET /api/panel/gemini/environments/:id
    if (!action && runId === undefined && req.method === 'GET') {
      return ok(envView(existing))
    }

    // DELETE /api/panel/gemini/environments/:id
    if (!action && runId === undefined && req.method === 'DELETE') {
      mockStore.remove(id)
      geminiOwnersRepo?.remove?.(id)
      supplierTagStore?.remove?.('gemini', id)
      return ok({ deleted: true, id, mock: true, experimental: true })
    }

    // PATCH /api/panel/gemini/environments/:id (composite update) or /prefs
    if (((!action && req.method === 'PATCH') || (action === 'prefs' && req.method === 'PATCH')) && !runId) {
      const body = await readBody(req, 16 * 1024).catch(() => null)
      if (!body || typeof body !== 'object' || Array.isArray(body)) {
        return fail(400, 'invalid_request', '无效的配置请求')
      }
      const next = { ...existing }
      if (Object.hasOwn(body, 'name')) {
        const parsedName = parseGeminiDisplayName(body.name)
        if (!parsedName.ok) return fail(400, 'gemini_invalid_name', '环境名称长度不能超过 80 个字符')
        if (parsedName.value) next.name = parsedName.value
      }
      if (Object.hasOwn(body, 'schedule_level')) {
        const parsedLevel = parseGeminiScheduleLevel(body.schedule_level)
        if (!parsedLevel.ok) return fail(400, 'gemini_invalid_schedule_level', '调度优先级必须为 1–10 的整数或自动')
        next.schedule_level = parsedLevel.value ?? 5
        next.schedule_level_mode = parsedLevel.value != null ? 'manual' : 'auto'
      }
      if (Object.hasOwn(body, 'schedulable')) {
        if (typeof body.schedulable !== 'boolean') return fail(400, 'invalid_request', 'schedulable 必须为布尔值')
        next.schedulable = body.schedulable
      }
      if (Object.hasOwn(body, 'subscription_expires_at')) {
        const parsedSub = parseSubscriptionExpiresAt(body.subscription_expires_at)
        if (!parsedSub.ok) {
          return fail(400, 'invalid_subscription_expires_at', parsedSub.error)
        }
        if (parsedSub.value != null) {
          next.subscription_expires_at = parsedSub.value
          const acct = normalizeSubscriptionAccountKey(next.account?.email)
          if (acct) next.subscription_expires_account = acct
          else delete next.subscription_expires_account
        } else {
          delete next.subscription_expires_at
          delete next.subscription_expires_account
        }
      }
      if (Object.hasOwn(body, 'max_concurrency') && body.max_concurrency !== undefined) {
        const c = parseConcurrency(body.max_concurrency)
        if (c == null) return fail(400, 'gemini_invalid_concurrency', '并发数必须为 1 到 64 的整数')
        next.max_concurrency = c
      }
      if (Object.hasOwn(body, 'proxy_id') && body.proxy_id != null && body.proxy_id !== '') {
        if (!validId(body.proxy_id)) return fail(400, 'gemini_invalid_proxy_id', '代理 ID 格式无效')
        next.proxy_id = body.proxy_id
      }
      if (Object.hasOwn(body, 'owner_user_id') || Object.hasOwn(body, 'user_id')) {
        const raw = Object.hasOwn(body, 'user_id') ? body.user_id : body.owner_user_id
        const nextOwner = raw === null || raw === '' ? null : normalizeOwnerId(raw)
        if (nextOwner && !afoCfg.allow_external_owner_ids && panelUsers?.getById && !panelUsers.getById(nextOwner)) {
          return fail(404, 'user_not_found', 'user not found')
        }
        next.owner_user_id = nextOwner
        if (nextOwner) geminiOwnersRepo?.setOwner?.(id, nextOwner)
        else geminiOwnersRepo?.remove?.(id)
      }
      if (supplierTagStore?.applyFromBody) {
        try {
          supplierTagStore.applyFromBody('gemini', id, body, {
            fallbackOwnerId: next.owner_user_id || null,
            afoMode: false,
            defaultSource: afoCfg.enabled ? 'afo' : 'manual',
          })
        } catch (err) {
          return fail(err?.status || 400, err?.code || 'invalid_supplier_tag', String(err?.message || err))
        }
      }
      next.updated_at = nowIso()
      mockStore.save(next)
      return ok(envView(next))
    }

    // PATCH / PUT /api/panel/gemini/environments/:id/supplier
    if (action === 'supplier' && !runId && (req.method === 'PATCH' || req.method === 'PUT')) {
      const body = await readBody(req, 16 * 1024).catch(() => null)
      if (!body || typeof body !== 'object' || Array.isArray(body)) {
        return fail(400, 'invalid_json', 'Request body must be a JSON object')
      }
      const next = { ...existing }
      if (Object.hasOwn(body, 'owner_user_id') || Object.hasOwn(body, 'user_id')) {
        const raw = Object.hasOwn(body, 'user_id') ? body.user_id : body.owner_user_id
        const nextOwner = raw === null || raw === '' ? null : normalizeOwnerId(raw)
        if (nextOwner && !afoCfg.allow_external_owner_ids && panelUsers?.getById && !panelUsers.getById(nextOwner)) {
          return fail(404, 'user_not_found', 'user not found')
        }
        next.owner_user_id = nextOwner
        if (nextOwner) geminiOwnersRepo?.setOwner?.(id, nextOwner)
        else geminiOwnersRepo?.remove?.(id)
        next.updated_at = nowIso()
        mockStore.save(next)
      }
      try {
        supplierTagStore?.applyFromBody?.('gemini', id, body, {
          fallbackOwnerId: next.owner_user_id || null,
          afoMode: false,
          defaultSource: afoCfg.enabled ? 'afo' : 'manual',
        })
      } catch (err) {
        return fail(err?.status || 400, err?.code || 'invalid_supplier_tag', String(err?.message || err))
      }
      const view = envView(next)
      return ok({
        id,
        supplier: view.supplier,
        supplier_id: view.supplier_id,
        supplier_name: view.supplier_name,
        owner_user_id: view.owner_user_id ?? null,
        environment: view,
      })
    }

    // PATCH /api/panel/gemini/environments/:id/owner
    if (action === 'owner' && !runId && req.method === 'PATCH') {
      const body = await readBody(req, 4096).catch(() => ({}))
      const raw = Object.hasOwn(body || {}, 'user_id') ? body.user_id : body?.owner_user_id
      const nextOwner = raw === null || raw === '' || raw === undefined ? null : normalizeOwnerId(raw)
      if (nextOwner && !afoCfg.allow_external_owner_ids && panelUsers?.getById && !panelUsers.getById(nextOwner)) {
        return fail(404, 'user_not_found', 'user not found')
      }
      const next = { ...existing, owner_user_id: nextOwner, updated_at: nowIso() }
      mockStore.save(next)
      if (nextOwner) geminiOwnersRepo?.setOwner?.(id, nextOwner)
      else geminiOwnersRepo?.remove?.(id)
      return ok({ id, owner_user_id: nextOwner })
    }

    // POST /api/panel/gemini/environments/:id/import
    if (action === 'import' && !runId && req.method === 'POST') {
      const body = await readBody(req, 64 * 1024).catch(() => null)
      if (!body || typeof body !== 'object' || Array.isArray(body)) {
        return fail(400, 'invalid_json', 'Request body must be a JSON object')
      }
      const method = body.auth_method ?? (body.api_key ? 'api_key' : 'oauth')
      if (!['oauth', 'api_key'].includes(method)) {
        return fail(400, 'gemini_invalid_environment', '不支持的认证方式')
      }
      const next = { ...existing, auth_method: method }
      delete next.subscription_expires_at
      delete next.subscription_expires_account
      if (method === 'api_key') {
        const apiKey = typeof body.api_key === 'string' ? body.api_key.trim() : ''
        if (!API_KEY_RE.test(apiKey)) {
          return fail(400, 'gemini_invalid_api_key', '请提供有效格式的 Gemini API Key')
        }
        next.auth_state = 'authorized'
        next.oauth_imported = false
        next.models = [...DEFAULT_MOCK_GEMINI_MODELS]
        next.account = defaultMockAccount({ id, authMethod: 'api_key' })
      } else {
        const imported = body.oauth_account ?? body.credentials ?? body
        const accountIndex = body.oauth_account_index !== undefined ? body.oauth_account_index : 0
        const normalizedImport = normalizeGeminiOAuthImport(imported, { accountIndex })
        if (!normalizedImport) {
          return fail(400, 'gemini_oauth_import_invalid', 'Google 账号文件中的凭据格式无效')
        }
        next.auth_state = 'authorized'
        next.oauth_imported = true
        next.models = [...DEFAULT_MOCK_GEMINI_MODELS]
        next.account = defaultMockAccount({
          id,
          authMethod: 'oauth',
          email: extractImportEmail(imported),
          projectId: normalizedImport.project_id,
        })
      }
      next.updated_at = nowIso()
      mockStore.save(next)
      return ok(envView(next))
    }

    // POST / PUT /api/panel/gemini/environments/:id/authorization
    if (action === 'authorization' && !runId) {
      if (req.method === 'POST') {
        const next = { ...existing, auth_state: 'authorizing', updated_at: nowIso() }
        mockStore.save(next)
        return ok(mockStore.createAttempt(id))
      }
      if (req.method === 'PUT') {
        const body = await readBody(req, 4096).catch(() => null)
        const attemptId = typeof body?.attempt_id === 'string' ? body.attempt_id.trim() : ''
        const code = typeof body?.code === 'string' ? body.code.trim() : ''
        if (!attemptId || !code) {
          return fail(400, 'gemini_invalid_authorization_code', '请输入 Google 授权码或完整回调链接')
        }
        if (!mockStore.consumeAttempt(id, attemptId)) {
          return fail(409, 'gemini_environment_conflict', '授权尝试已失效，请重新发起')
        }
        const next = {
          ...existing,
          auth_method: 'oauth',
          auth_state: 'authorized',
          oauth_imported: false,
          models: [...DEFAULT_MOCK_GEMINI_MODELS],
          account: defaultMockAccount({ id, authMethod: 'oauth' }),
          updated_at: nowIso(),
        }
        mockStore.save(next)
        return ok(envView(next))
      }
    }

    // PUT /api/panel/gemini/environments/:id/proxy
    if (action === 'proxy' && !runId && req.method === 'PUT') {
      const body = await readBody(req, 4096).catch(() => null)
      if (!validId(body?.proxy_id)) return fail(400, 'gemini_invalid_proxy_id', '代理 ID 格式无效')
      const next = { ...existing, proxy_id: body.proxy_id, updated_at: nowIso() }
      mockStore.save(next)
      return ok(envView(next))
    }

    // POST /api/panel/gemini/environments/:id/proxy/probe
    if (action === 'proxy/probe' && !runId && req.method === 'POST') {
      return ok({ ok: true, latency_ms: 42, mock: true, experimental: true })
    }

    // PUT /api/panel/gemini/environments/:id/concurrency
    if (action === 'concurrency' && !runId && req.method === 'PUT') {
      const body = await readBody(req, 1024).catch(() => null)
      const c = parseConcurrency(body?.max_concurrency)
      if (c == null) return fail(400, 'gemini_invalid_concurrency', '并发数必须为 1 到 64 的整数')
      const next = { ...existing, max_concurrency: c, updated_at: nowIso() }
      mockStore.save(next)
      return ok(envView(next))
    }

    // POST /api/panel/gemini/environments/:id/models
    if (action === 'models' && !runId && req.method === 'POST') {
      const next = {
        ...existing,
        models: [...DEFAULT_MOCK_GEMINI_MODELS],
        updated_at: nowIso(),
      }
      mockStore.save(next)
      return ok(envView(next))
    }

    // POST /api/panel/gemini/environments/:id/refresh
    if (action === 'refresh' && !runId && req.method === 'POST') {
      const next = {
        ...existing,
        models: existing.models?.length ? existing.models : [...DEFAULT_MOCK_GEMINI_MODELS],
        account: defaultMockAccount({
          id,
          authMethod: existing.auth_method,
          email: existing.account?.email || null,
          projectId: existing.account?.project_id || null,
        }),
        updated_at: nowIso(),
      }
      mockStore.save(next)
      return ok(envView(next))
    }

    // POST /api/panel/gemini/environments/:id/schedulable
    if (action === 'schedulable' && !runId && req.method === 'POST') {
      const body = await readBody(req, 1024).catch(() => null)
      if (typeof body?.schedulable !== 'boolean') {
        return fail(400, 'invalid_request', 'schedulable 必须为布尔值')
      }
      const next = { ...existing, schedulable: body.schedulable, updated_at: nowIso() }
      mockStore.save(next)
      return ok({ id, schedulable: next.schedulable, schedule_level: next.schedule_level, mock: true })
    }

    // POST /api/panel/gemini/environments/:id/recover
    if (action === 'recover' && !runId && req.method === 'POST') {
      const next = { ...existing, updated_at: nowIso() }
      if (next.auth_state === 'disabled') next.auth_state = 'authorized'
      mockStore.save(next)
      return ok({ id, cleared: true, mock: true })
    }

    // POST /api/panel/gemini/environments/:id/disable
    if (action === 'disable' && !runId && req.method === 'POST') {
      const next = { ...existing, auth_state: 'disabled', schedulable: false, updated_at: nowIso() }
      mockStore.save(next)
      return ok({ disabled: true, mock: true })
    }

    // POST / GET / DELETE /api/panel/gemini/environments/:id/test-chat[/:runId]
    if (action === 'test-chat') {
      if (req.method === 'POST' && !runId) {
        const body = await readBody(req, 32 * 1024).catch(() => null)
        const model =
          typeof body?.model === 'string' && body.model.trim() ? body.model.trim() : DEFAULT_MOCK_GEMINI_MODELS[0]
        const prompt = typeof body?.prompt === 'string' && body.prompt.trim() ? body.prompt : ''
        if (!prompt) return fail(400, 'gemini_test_invalid_input', '请输入有效的测试内容')
        const { run_id } = mockStore.createRun(id, model, prompt)
        const ts = nowIso()
        mockStore.save({
          ...existing,
          last_inference: { state: 'completed', model, started_at: ts, finished_at: ts, error_code: null },
          updated_at: ts,
        })
        return ok({ run_id, mock: true, experimental: true })
      }
      if (req.method === 'GET' && runId) {
        const run = mockStore.getRun(id, runId)
        if (!run) return fail(404, 'gemini_run_not_found', '测试会话不存在或已过期')
        return ok(run)
      }
      if (req.method === 'DELETE' && runId) {
        mockStore.cancelRun(id, runId)
        return ok({ cancelled: true })
      }
    }

    return fail(404, 'not_found')
  }
}

function ownerMatchesGeminiScope(ownerUserId, ownerScope) {
  const owner = normalizeOwnerId(ownerUserId)
  if (!ownerScope || ownerScope.type === 'any') return true
  if (ownerScope.type === 'none') return false
  if (ownerScope.type === 'platform') return owner === null
  if (ownerScope.type === 'user') return owner !== null && owner === normalizeOwnerId(ownerScope.userId)
  return false
}

function extractPromptText(body, protocol) {
  if (!body || typeof body !== 'object') return ''
  if (protocol === 'gemini' && Array.isArray(body.contents)) {
    const parts = []
    for (const c of body.contents) {
      if (!Array.isArray(c?.parts)) continue
      for (const p of c.parts) {
        if (typeof p?.text === 'string' && p.text.trim()) parts.push(p.text.trim())
      }
    }
    return parts.join(' ').slice(0, 400)
  }
  if (Array.isArray(body.messages)) {
    const parts = []
    for (const m of body.messages) {
      if (typeof m?.content === 'string' && m.content.trim()) {
        parts.push(m.content.trim())
      } else if (Array.isArray(m?.content)) {
        for (const blk of m.content) {
          if (typeof blk?.text === 'string' && blk.text.trim()) parts.push(blk.text.trim())
        }
      }
    }
    return parts.join(' ').slice(0, 400)
  }
  if (typeof body.input === 'string') return body.input.trim().slice(0, 400)
  if (typeof body.prompt === 'string') return body.prompt.trim().slice(0, 400)
  return ''
}

function estimateTokens(text, floor = 12) {
  const s = String(text || '').trim()
  if (!s) return floor
  return Math.max(floor, Math.ceil(s.length / 3.5))
}

function parseMockGoogleGeneratePath(pathname) {
  const m = /^\/v1beta\/models\/([^/:]+):(generateContent|streamGenerateContent)$/.exec(String(pathname || ''))
  if (!m) return null
  return { model: decodeURIComponent(m[1]), stream: m[2] === 'streamGenerateContent' }
}

function parseMockModelGetPath(pathname) {
  let m = /^\/v1beta\/models\/([^/:]+)$/.exec(String(pathname || ''))
  if (m) return { version: 'v1beta', model: decodeURIComponent(m[1]) }
  m = /^\/v1\/models\/([^/:]+)$/.exec(String(pathname || ''))
  if (m) return { version: 'v1', model: decodeURIComponent(m[1]) }
  return null
}

function mockProtocolError(protocol, status, code, message) {
  if (protocol === 'gemini') {
    return { error: { code: status, message, status: code.toUpperCase() } }
  }
  if (protocol === 'anthropic') {
    return { type: 'error', error: { type: code, message } }
  }
  return { error: { message, type: 'invalid_request_error', code } }
}

function writeSseEvent(res, eventName, dataObj) {
  if (eventName) res.write(`event: ${eventName}\n`)
  res.write(`data: ${typeof dataObj === 'string' ? dataObj : JSON.stringify(dataObj)}\n\n`)
}

/**
 * Experimental public inference handler for Gemini Mock Mode (`afo_mode.gemini_mock === true`).
 *
 * Serves real `/v1beta/models/*`, `/v1/models`, `/v1/chat/completions`, `/v1/messages`,
 * and `/v1/responses` traffic against mock Gemini environments with strict owner/buyer
 * scope isolation, real `usage_logs` recording, and `apiKeyStore.recordUsage(...)`.
 */
export function createGeminiMockPublicHandler({
  mockStore,
  geminiOwnersRepo = null,
  requestLog = null,
  groupsRepo = null,
  apiKeyStore = null,
  json,
  readBody,
}) {
  let rrCursor = 0

  const eligibleMockEnvs = ({ ownerScope, allowedEnvIds = null } = {}) => {
    const allowedSet = Array.isArray(allowedEnvIds) ? new Set(allowedEnvIds) : null
    return mockStore.list().filter((env) => {
      if (!env?.id) return false
      if (env.auth_state !== 'authorized' || env.schedulable === false) return false
      if (allowedSet && !allowedSet.has(env.id)) return false
      const owner = geminiOwnersRepo?.getOwner?.(env.id) ?? env.owner_user_id ?? null
      return ownerMatchesGeminiScope(owner, ownerScope)
    })
  }

  return async function handleGeminiMockPublic(
    req,
    res,
    { ownerScope = null, allowedEnvIds = null, logBag: externalLogBag = null, logCtx: externalLogCtx = null } = {},
  ) {
    res.setHeader?.('Cache-Control', 'no-store')
    res.setHeader?.('X-VM2API-Gemini-Mock', 'true')
    const url = new URL(req.url || '/v1beta/models', 'http://127.0.0.1')

    // GET model catalog endpoints
    const singleGet = req.method === 'GET' ? parseMockModelGetPath(url.pathname) : null
    if (
      req.method === 'GET' &&
      (['/v1beta/models', '/v1/models', '/models', '/v1/gemini/sessions'].includes(url.pathname) || singleGet)
    ) {
      const envs = eligibleMockEnvs({ ownerScope, allowedEnvIds })
      const modelSet = new Set()
      for (const env of envs) {
        const list = Array.isArray(env.models) && env.models.length ? env.models : DEFAULT_MOCK_GEMINI_MODELS
        for (const m of list) modelSet.add(m)
      }
      const models = [...modelSet].sort()
      if (singleGet) {
        if (!models.includes(singleGet.model)) {
          return json(
            res,
            404,
            mockProtocolError(
              singleGet.version === 'v1beta' ? 'gemini' : 'openai-chat',
              404,
              'gemini_model_unavailable',
              `Model not found: ${singleGet.model}`,
            ),
          )
        }
        return json(
          res,
          200,
          singleGet.version === 'v1beta'
            ? {
                name: `models/${singleGet.model}`,
                displayName: singleGet.model,
                supportedGenerationMethods: ['generateContent', 'streamGenerateContent'],
              }
            : { id: singleGet.model, object: 'model', created: 0, owned_by: 'google-mock' },
        )
      }
      if (url.pathname === '/v1beta/models') {
        return json(res, 200, {
          models: models.map((id) => ({
            name: `models/${id}`,
            displayName: id,
            supportedGenerationMethods: ['generateContent', 'streamGenerateContent'],
          })),
        })
      }
      return json(res, 200, {
        object: 'list',
        data: models.map((id) => ({ id, object: 'model', created: 0, owned_by: 'google-mock' })),
      })
    }

    const google = parseMockGoogleGeneratePath(url.pathname)
    const messages = url.pathname === '/v1/messages' || url.pathname === '/messages'
    const chat = url.pathname === '/v1/chat/completions' || url.pathname === '/chat/completions'
    const responses = url.pathname === '/v1/responses' || url.pathname === '/responses'
    if (req.method !== 'POST' || !(google || messages || chat || responses)) {
      return json(res, 404, { error: { code: 'not_found', message: 'not found' } })
    }

    const protocol = google ? 'gemini' : messages ? 'anthropic' : chat ? 'openai-chat' : 'openai-responses'
    const logProtocol =
      protocol === 'gemini'
        ? 'google.gemini'
        : protocol === 'anthropic'
          ? 'anthropic.messages'
          : protocol === 'openai-responses'
            ? 'openai.responses'
            : 'openai.chat'

    const ownLogCtx =
      !externalLogBag && requestLog?.start
        ? requestLog.start(req, { protocol: logProtocol, pathName: url.pathname })
        : null
    const startedAt = externalLogCtx?.t0 || ownLogCtx?.t0 || Date.now()
    const logBag = externalLogBag || {}
    let ownLogFlushed = false
    const finishOwnLog = (statusCode) => {
      if (!ownLogCtx || ownLogFlushed) return
      ownLogFlushed = true
      try {
        const groupId = req.apiKeyRecord?.group_id ?? 1
        requestLog.finish(ownLogCtx, {
          status: statusCode ?? (res.statusCode || 200),
          api_key_kind: req.apiKeyKind || null,
          api_key_id: req.apiKeyRecord?.id || null,
          user_id: req.apiKeyRecord?.user_id ?? null,
          group_id: groupId,
          rate_multiplier: groupsRepo?.rateMultiplier?.(groupId) ?? 1,
          ...logBag,
        })
      } catch {}
    }

    let body = req.body
    if (body == null) {
      try {
        body = await readBody(req, 4 * 1024 * 1024)
      } catch {
        logBag.error_code = 'invalid_json'
        logBag.error_message = 'Invalid JSON request body.'
        logBag.final_state = 'failed'
        json(res, 400, mockProtocolError(protocol, 400, 'invalid_json', 'Invalid JSON request body.'))
        finishOwnLog(400)
        return
      }
    }

    const requestedModel = String(google?.model || body?.model || DEFAULT_MOCK_GEMINI_MODELS[0]).trim()
    const stream = google ? google.stream : Boolean(body?.stream)
    logBag.model = requestedModel
    logBag.requested_model = requestedModel
    logBag.upstream_model = requestedModel
    logBag.stream = stream

    const managedKey = req.apiKeyKind === 'managed' && req.apiKeyRecord ? req.apiKeyRecord : null
    let acquiredManagedKey = false
    if (managedKey && (typeof apiKeyStore?.acquireAsync === 'function' || typeof apiKeyStore?.acquire === 'function')) {
      const gate =
        typeof apiKeyStore.acquireAsync === 'function'
          ? await apiKeyStore.acquireAsync(managedKey)
          : apiKeyStore.acquire(managedKey)
      if (!gate?.ok) {
        const status = Number(gate?.status) || 429
        const code = String(gate?.code || 'api_key_rate_limit')
        const message = String(gate?.message || 'API key limit exceeded')
        logBag.error_code = code
        logBag.error_message = message
        logBag.final_state = 'failed'
        logBag.attempt_count = 0
        if (gate?.retry_after) res.setHeader?.('Retry-After', String(gate.retry_after))
        json(res, status, mockProtocolError(protocol, status, code, message))
        finishOwnLog(status)
        return
      }
      acquiredManagedKey = true
    }

    try {
      const candidates = eligibleMockEnvs({ ownerScope, allowedEnvIds })
      if (candidates.length === 0) {
        logBag.error_code = 'gemini_no_available_account'
        logBag.error_message = 'No authorized mock Gemini environment available in key scope.'
        logBag.final_state = 'failed'
        logBag.attempt_count = 0
        json(
          res,
          503,
          mockProtocolError(
            protocol,
            503,
            'gemini_no_available_account',
            'No authorized mock Gemini environment available in key scope.',
          ),
        )
        finishOwnLog(503)
        return
      }

      const selected = candidates[rrCursor % candidates.length]
      rrCursor = (rrCursor + 1) >>> 0
      const selectedOwner = geminiOwnersRepo?.getOwner?.(selected.id) ?? selected.owner_user_id ?? null
      const promptText = extractPromptText(body, protocol)
      const replyText = `[gemini-mock:${selected.id}:${requestedModel}] ${promptText ? `Ack: ${promptText.slice(0, 140)}` : 'Mock inference completed.'}`

      const inputTokens = estimateTokens(promptText, 16)
      const outputTokens = estimateTokens(replyText, 24)
      const totalTokens = inputTokens + outputTokens
      const usageObj = { input_tokens: inputTokens, output_tokens: outputTokens, total_tokens: totalTokens }

      let officialCost = 0
      let inputCost = 0
      let outputCost = 0
      let priceSource = 'gemini_mock'
      try {
        const c = calculateCost(usageObj, requestedModel)
        if (c?.known && Number.isFinite(c.total_cost)) {
          officialCost = c.total_cost
          inputCost = Number(c.input_cost) || 0
          outputCost = Number(c.output_cost) || 0
          priceSource = c.source || 'catalog'
        }
      } catch {}
      if (!officialCost) {
        // Fallback realistic Gemini 2.5 Pro approximate pricing ($1.25/M in, $10/M out)
        inputCost = Math.round(((inputTokens * 1.25) / 1_000_000) * 1e8) / 1e8
        outputCost = Math.round(((outputTokens * 10) / 1_000_000) * 1e8) / 1e8
        officialCost = Math.round((inputCost + outputCost) * 1e8) / 1e8
      }
      const groupId = req.apiKeyRecord?.group_id ?? 1
      const rateMultiplier = groupsRepo?.rateMultiplier?.(groupId) ?? 1
      const actualCost = Math.round(officialCost * rateMultiplier * 1e8) / 1e8
      const finishedIso = nowIso()
      const durationMs = Math.max(1, Date.now() - startedAt)

      logBag.vm_id = selected.id
      logBag.vm_owner_user_id = selectedOwner
      logBag.account_id = selected.account?.email || selected.id
      logBag.final_account_id = selected.account?.email || selected.id
      logBag.usage_account_id = selected.id
      logBag.usage = usageObj
      logBag.input_tokens = inputTokens
      logBag.output_tokens = outputTokens
      logBag.input_cost = inputCost
      logBag.output_cost = outputCost
      logBag.total_cost = officialCost
      logBag.actual_cost = actualCost
      logBag.pricing_model = requestedModel
      logBag.price_source = priceSource
      logBag.price_version = 'mock-1'
      logBag.via = 'gemini_mock'
      logBag.upstream_type = 'gemini_mock'
      logBag.final_state = 'completed'
      logBag.attempt_count = 1
      logBag.duration_ms = durationMs
      logBag.stop_reason = 'stop'

      try {
        mockStore.save({
          ...selected,
          last_inference: {
            state: 'completed',
            model: requestedModel,
            started_at: new Date(startedAt).toISOString(),
            finished_at: finishedIso,
            error_code: null,
          },
          updated_at: finishedIso,
        })
      } catch {}

      if (managedKey && apiKeyStore?.recordUsage) {
        try {
          apiKeyStore.recordUsage(managedKey, usageObj, {
            model: requestedModel,
            rateMultiplier,
            officialCost,
          })
        } catch {}
      }

      res.setHeader?.('X-VM2API-Slot', selected.id)
      const msgId = `gmock_${crypto.randomBytes(8).toString('hex')}`

      if (stream) {
        res.writeHead(200, {
          'Content-Type': 'text/event-stream; charset=utf-8',
          'Cache-Control': 'no-cache, no-store',
          Connection: 'keep-alive',
          'X-VM2API-Gemini-Mock': 'true',
          'X-VM2API-Slot': selected.id,
        })
        if (protocol === 'gemini') {
          writeSseEvent(res, null, {
            candidates: [
              {
                content: { role: 'model', parts: [{ text: replyText }] },
                finishReason: 'STOP',
                index: 0,
              },
            ],
            usageMetadata: {
              promptTokenCount: inputTokens,
              candidatesTokenCount: outputTokens,
              totalTokenCount: totalTokens,
            },
            modelVersion: requestedModel,
          })
        } else if (protocol === 'anthropic') {
          writeSseEvent(res, 'message_start', {
            type: 'message_start',
            message: {
              id: msgId,
              type: 'message',
              role: 'assistant',
              model: requestedModel,
              content: [],
              stop_reason: null,
              usage: { input_tokens: inputTokens, output_tokens: 0 },
            },
          })
          writeSseEvent(res, 'content_block_start', {
            type: 'content_block_start',
            index: 0,
            content_block: { type: 'text', text: '' },
          })
          writeSseEvent(res, 'content_block_delta', {
            type: 'content_block_delta',
            index: 0,
            delta: { type: 'text_delta', text: replyText },
          })
          writeSseEvent(res, 'content_block_stop', { type: 'content_block_stop', index: 0 })
          writeSseEvent(res, 'message_delta', {
            type: 'message_delta',
            delta: { stop_reason: 'end_turn' },
            usage: { output_tokens: outputTokens },
          })
          writeSseEvent(res, 'message_stop', { type: 'message_stop' })
        } else {
          const created = Math.floor(Date.now() / 1000)
          writeSseEvent(res, null, {
            id: msgId,
            object: 'chat.completion.chunk',
            created,
            model: requestedModel,
            choices: [{ index: 0, delta: { role: 'assistant', content: replyText }, finish_reason: null }],
          })
          writeSseEvent(res, null, {
            id: msgId,
            object: 'chat.completion.chunk',
            created,
            model: requestedModel,
            choices: [{ index: 0, delta: {}, finish_reason: 'stop' }],
            usage: { prompt_tokens: inputTokens, completion_tokens: outputTokens, total_tokens: totalTokens },
          })
          res.write('data: [DONE]\n\n')
        }
        res.end()
        finishOwnLog(200)
        return
      }

      if (protocol === 'gemini') {
        json(res, 200, {
          candidates: [
            {
              content: { role: 'model', parts: [{ text: replyText }] },
              finishReason: 'STOP',
              index: 0,
            },
          ],
          usageMetadata: {
            promptTokenCount: inputTokens,
            candidatesTokenCount: outputTokens,
            totalTokenCount: totalTokens,
          },
          modelVersion: requestedModel,
        })
      } else if (protocol === 'anthropic') {
        json(res, 200, {
          id: msgId,
          type: 'message',
          role: 'assistant',
          model: requestedModel,
          content: [{ type: 'text', text: replyText }],
          stop_reason: 'end_turn',
          usage: { input_tokens: inputTokens, output_tokens: outputTokens },
        })
      } else if (protocol === 'openai-responses') {
        json(res, 200, {
          id: msgId,
          object: 'response',
          status: 'completed',
          model: requestedModel,
          output: [
            {
              type: 'message',
              role: 'assistant',
              content: [{ type: 'output_text', text: replyText }],
            },
          ],
          usage: { input_tokens: inputTokens, output_tokens: outputTokens, total_tokens: totalTokens },
        })
      } else {
        json(res, 200, {
          id: msgId,
          object: 'chat.completion',
          created: Math.floor(Date.now() / 1000),
          model: requestedModel,
          choices: [{ index: 0, message: { role: 'assistant', content: replyText }, finish_reason: 'stop' }],
          usage: { prompt_tokens: inputTokens, completion_tokens: outputTokens, total_tokens: totalTokens },
        })
      }
      finishOwnLog(200)
    } finally {
      if (acquiredManagedKey && apiKeyStore?.release) {
        try {
          apiKeyStore.release(managedKey)
        } catch {}
      }
    }
  }
}
