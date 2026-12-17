/**
 * General-purpose Integration API (`/api/integration/v1/*`) and admin management routes
 * (`/api/panel/integration/*`).
 *
 * Exposes an explicit, scope-gated subset of vm2api capabilities for external control planes:
 *   - Overview metrics (sanitized dashboard snapshot)
 *   - VM & Gemini environment lifecycle (list / get / create / start / stop / delete)
 *   - SOCKS5 / HTTP proxy pool (list / import / probe / bind / unbind / delete)
 *   - Account credential onboarding (OAuth auth URL / code exchange / import / Gemini OAuth)
 *   - Official API key endpoints (list / create / update / delete / manage upstream keys)
 *   - Scoped inference API keys (list / create / update / delete)
 *
 * Non-whitelisted routes (system upgrades, kernels, cluster SSH, DB metrics, backups,
 * panel users, secret reveal endpoints, interactive shells) are strictly unreachable.
 */

import { hasIntegrationScope, INTEGRATION_SCOPES } from './integration-tokens.mjs'
import { AfoBackendModeStore } from '../afo/backend-mode.mjs'
import { AFO_VM_CREATE_EXTRA_FIELDS, matchAfoIntegrationRoute } from '../afo/integration-ext.mjs'
import { afoBuyerOwnerId, reconcileAfoFormatCategory } from '../afo/key-meta.mjs'
import {
  keyTierPolicyFromRecord,
  normalizeGroupType,
  normalizeKeyCategory,
  normalizePermissionTier,
  parseAllowedIds,
  parseAllowedVms,
} from './key-scope.mjs'
import { normalizeOwnerId } from './resource-owner.mjs'
import { createHash } from 'node:crypto'
import { promisify } from 'node:util'
import zlib from 'node:zlib'
import { negotiateEncoding } from '../http/respond.mjs'

export const INTEGRATION_API_PREFIX = '/api/integration/v1'
export const INTEGRATION_DELEGATED = Symbol.for('vm2api.integrationDelegated')
/** Id of the integration token behind a delegated panel call (slot ownership stamp/check). */
export const INTEGRATION_TOKEN_ID = Symbol.for('vm2api.integrationTokenId')

const MAX_JSON_BODY = 2 * 1024 * 1024
const ID_PART = '([^/]+)'
const PACKAGE_RESPONSE_SECRET_KEYS = new Set([
  'password',
  'pass',
  'access_token',
  'accessToken',
  'refresh_token',
  'refreshToken',
  'api_key',
  'apiKey',
  'id_token',
  'idToken',
  'session_key',
  'sessionKey',
  'firebase_id_token',
  'client_secret',
])

function stripPackageResponseSecrets(value, depth = 0) {
  if (depth > 8 || value == null || typeof value !== 'object') return value
  if (Array.isArray(value)) return value.map((item) => stripPackageResponseSecrets(item, depth + 1))
  const out = {}
  for (const [key, val] of Object.entries(value)) {
    if (PACKAGE_RESPONSE_SECRET_KEYS.has(key)) continue
    out[key] = stripPackageResponseSecrets(val, depth + 1)
  }
  return out
}

function packageBodyHasInlineProxy(rawBody) {
  if (!rawBody || typeof rawBody !== 'object' || Array.isArray(rawBody)) return false
  const isEnvelope = Boolean(rawBody.package && typeof rawBody.package === 'object' && !Array.isArray(rawBody.package))
  if (isEnvelope) {
    if (typeof rawBody.proxy_id === 'string' && rawBody.proxy_id.trim()) return false
    if (rawBody.auto_allocate_proxy === true) return false
  }
  const pkg = isEnvelope ? rawBody.package : rawBody
  const proxy = pkg?.proxy
  if (!proxy || typeof proxy !== 'object' || Array.isArray(proxy)) return false
  const kind = String(proxy.kind || proxy.scheme || proxy.protocol || '')
    .trim()
    .toLowerCase()
  const host = String(proxy.host || '').trim()
  if (!host || kind === 'local' || host.toLowerCase() === 'local') return false
  return true
}

function errBody(code, message, extra = null) {
  const error = { code, message }
  if (extra && typeof extra === 'object') Object.assign(error, extra)
  return { ok: false, error }
}

function projectOverview(raw, backendModeView = null) {
  if (!raw || typeof raw !== 'object') return raw
  const vms = Array.isArray(raw.vms)
    ? raw.vms.map((v) => ({
        id: v.id,
        name: v.name,
        owner_user_id: v.owner_user_id ?? null,
        supplier: v.supplier ?? null,
        supplier_id: v.supplier_id ?? v.supplier?.supplier_id ?? null,
        supplier_name: v.supplier_name ?? v.supplier?.supplier_name ?? null,
        platform: v.platform || null,
        family: v.family || null,
        kernel: v.kernel || null,
        runtime_type: v.runtime_type || null,
        status: v.status || 'unknown',
        schedulable: v.schedulable !== false,
        schedule_state: v.schedule_state || null,
        schedule_disabled_reason: v.schedule_disabled_reason || null,
        has_token: Boolean(v.has_token),
        has_refresh: Boolean(v.has_refresh),
        inflight: Number(v.inflight) || 0,
        active_requests: Number(v.active_requests) || 0,
        fable_inflight: Number(v.fable_inflight) || 0,
        queue_depth: Number(v.queue_depth) || 0,
        proxy_configured: Boolean(v.proxy_configured),
        proxy: v.proxy
          ? {
              id: v.proxy.id || null,
              host: v.proxy.host || null,
              port: v.proxy.port ?? null,
              status: v.proxy.status || null,
            }
          : null,
      }))
    : []

  const billing = raw.billing
    ? {
        today: raw.billing.today || null,
        total: raw.billing.total || null,
      }
    : null

  const proxyPool =
    raw.proxy_pool && typeof raw.proxy_pool === 'object'
      ? {
          ...raw.proxy_pool,
          enabled: raw.proxy_pool.enabled ?? raw.proxy_pool.total ?? 0,
          online: raw.proxy_pool.online ?? raw.proxy_pool.ok ?? 0,
          offline: raw.proxy_pool.offline ?? raw.proxy_pool.dead ?? 0,
          bound_vms: raw.proxy_pool.bound_vms ?? raw.proxy_pool.bound ?? 0,
        }
      : null

  return {
    ...(backendModeView || {}),
    health: raw.health
      ? {
          status: raw.health.status || 'ok',
          service: raw.health.service || 'vm2api',
        }
      : { status: 'ok', service: 'vm2api' },
    summary: raw.summary || {},
    proxy_pool: proxyPool,
    vms,
    billing,
    ops: raw.ops || null,
    gateway_stats: raw.gateway_stats || null,
  }
}

function projectProxyPool(raw) {
  if (!raw || typeof raw !== 'object') return raw
  const config = raw.config && typeof raw.config === 'object' ? { ...raw.config } : undefined
  if (config) {
    delete config.dns_primary
    delete config.dns_disable_svcb_https
  }
  return {
    ...raw,
    ...(config ? { config } : {}),
  }
}

function sanitizeVmCreateBody(body = {}) {
  const allowed = [
    'id',
    'name',
    'owner_user_id',
    'platform',
    'family',
    'proxy_id',
    'runtime_type',
    'kernel',
    'locale',
    'region',
    'timezone',
    'machine',
    'start',
    'status',
    'max_concurrency',
    'max_rpm',
    'max_sessions',
    'dataplane',
    ...AFO_VM_CREATE_EXTRA_FIELDS,
  ]
  const out = {}
  for (const key of allowed) {
    if (Object.hasOwn(body, key)) out[key] = body[key]
  }
  return out
}

function sanitizeApiEndpointWriteBody(body = {}) {
  const allowed = [
    'name',
    'kind',
    'protocol',
    'base_url',
    'prefix',
    'priority',
    'headers',
    'models',
    'api_key',
    'api_key_entries',
    'key_id',
    'proxy_id',
    'proxy_url',
    'auth_scheme',
    'body_policy',
    'disable_cooling',
    'disabled',
    'risk_review_enabled',
    'owner_user_id',
    'fetched_models',
    'supplier',
    'supplier_id',
    'supplier_name',
    'supplier_email',
    'supplier_tier',
    'external_source',
  ]
  const out = {}
  for (const key of allowed) {
    if (Object.hasOwn(body, key)) out[key] = body[key]
  }
  return out
}

function stripEndpointSecrets(ep) {
  if (!ep || typeof ep !== 'object') return ep
  const copy = { ...ep }
  if (Array.isArray(copy.api_key_entries)) {
    copy.api_key_entries = copy.api_key_entries.map((entry) => {
      if (!entry || typeof entry !== 'object') return entry
      const safe = { ...entry }
      delete safe.api_key
      return safe
    })
  }
  return copy
}

function keyWriteError(status, code, message) {
  return Object.assign(new Error(message), { status, code })
}

// A pool binding (legacy `vm_pool_id`, unified `default_pool_id`, or `strict_pool`) narrows the VMs a key reaches.
function keyHasPoolPin(rec, policy) {
  return Boolean(
    policy.vm_pool_id || normalizeOwnerId(rec?.default_pool_id) || rec?.pool_binding_mode === 'strict_pool',
  )
}

// `platform` + `group_type: 'all'` reaches every platform VM, endpoint and Gemini env (a pool narrows VMs only).
function isGlobalPlatformKey(rec) {
  const policy = keyTierPolicyFromRecord(rec)
  return policy.permission_tier === 'platform' && policy.group_type === 'all'
}

/**
 * Effective-scope rules a token without `keys:global` must satisfy, checked on the final key
 * (the create body, or the stored key merged with the patch):
 * - `resource` keeps at least one non-empty pin;
 * - `platform` never targets every platform resource (`group_type: 'all'`) and keeps the pin of its service.
 */
function assertScopedKeyRecord(rec) {
  const policy = keyTierPolicyFromRecord(rec)
  const poolPin = keyHasPoolPin(rec, policy)
  if (policy.permission_tier === 'resource') {
    const pinned =
      poolPin ||
      policy.allowed_vms.length > 0 ||
      policy.allowed_endpoints.length > 0 ||
      Boolean(policy.api_endpoint_id) ||
      policy.allowed_gemini_envs.length > 0
    if (!pinned) {
      throw keyWriteError(
        400,
        'key_resources_required',
        'resource permission_tier requires at least one pinned VM, API endpoint, or Gemini environment',
      )
    }
    return
  }
  if (policy.permission_tier !== 'platform') return
  if (policy.group_type === 'all') {
    throw keyWriteError(
      403,
      'scope_denied',
      'Global unscoped platform API keys require the keys:global integration scope; specify permission_tier/owner_id or group_type and allowed_vms',
    )
  }
  if (policy.group_type === 'gemini') {
    if (policy.allowed_gemini_envs.length === 0) {
      throw keyWriteError(
        400,
        'key_resources_required',
        'allowed_gemini_envs is required for scoped platform gemini keys',
      )
    }
  } else if (policy.category === 'api') {
    if (policy.allowed_endpoints.length === 0 && !policy.api_endpoint_id) {
      throw keyWriteError(
        400,
        'key_resources_required',
        'allowed_endpoints or api_endpoint_id is required for scoped api keys',
      )
    }
  } else if (policy.allowed_vms.length === 0 && !poolPin) {
    throw keyWriteError(400, 'key_vms_required', 'allowed_vms must be a non-empty list of VM IDs')
  }
}

/** PATCH by a token without `keys:global`: judge the stored key merged with the patch, not the patch alone. */
function assertScopedKeyPatch(existing, out, { hasTier, tier, groupType, category }) {
  if (isGlobalPlatformKey(existing)) {
    throw keyWriteError(
      403,
      'scope_denied',
      'Global unscoped platform API keys can only be modified with the keys:global integration scope',
    )
  }
  const currentOwner = normalizeOwnerId(existing.owner_id)
  if (Object.hasOwn(out, 'owner_id') && normalizeOwnerId(out.owner_id) !== currentOwner) {
    throw keyWriteError(
      403,
      'scope_denied',
      'owner_id of an existing API key can only be changed with the keys:global integration scope',
    )
  }
  if (hasTier && tier === 'platform' && currentOwner) {
    throw keyWriteError(400, 'invalid_permission_tier', 'platform permission_tier cannot bind a tenant owner_id')
  }
  const merged = { ...existing, owner_id: currentOwner }
  if (hasTier) merged.permission_tier = tier
  if (groupType) merged.group_type = groupType
  if (category) merged.category = category
  for (const key of ['allowed_vms', 'allowed_endpoints', 'allowed_gemini_envs', 'api_endpoint_id']) {
    if (Object.hasOwn(out, key)) merged[key] = out[key]
  }
  const policy = keyTierPolicyFromRecord(merged)
  if (policy.permission_tier === 'tenant' && !policy.owner_id && !normalizeOwnerId(existing.user_id)) {
    throw keyWriteError(400, 'key_owner_required', 'tenant permission_tier requires a non-empty owner_id')
  }
  assertScopedKeyRecord(merged)
}

function sanitizeApiKeyWriteBody(body = {}, { isCreate = false, allowGlobal = false, afoEnabled = false, existing = null } = {}) {
  const allowed = [
    'name',
    'status',
    'category',
    'permission_tier',
    'owner_id',
    'group_type',
    'allowed_vms',
    'api_endpoint_id',
    'allowed_endpoints',
    'allowed_gemini_envs',
    'allowed_models',
    'max_concurrency',
    'rpm',
    'rate_limit_rpm',
    'quota',
    'quota_usd',
    'quota_requests',
    'rate_limit_5h',
    'rate_limit_1d',
    'rate_limit_7d',
    'expires_at',
    'expires_in_days',
    'afo_key_role',
    'afo_user_id',
    'exclude_from_consumption',
    'format',
    'dynamic_afo_pool',
  ]
  const out = {}
  for (const key of allowed) {
    if (Object.hasOwn(body, key)) out[key] = body[key]
  }

  const afoRole =
    typeof out.afo_key_role === 'string' && out.afo_key_role.trim() ? out.afo_key_role.trim().toLowerCase() : null
  if (afoRole && !afoEnabled) {
    throw Object.assign(new Error('afo_key_role requires backend_mode=afo'), {
      status: 403,
      code: 'afo_mode_required',
    })
  }
  if (afoRole === 'buyer') {
    if (
      body?.vm_pool_id ||
      body?.default_pool_id ||
      (Array.isArray(body?.allowed_pool_ids) && body.allowed_pool_ids.length > 0)
    ) {
      throw Object.assign(new Error('AFO 买家密钥不能绑定平台调度池或 VM 池'), {
        status: 403,
        code: 'scope_owner_mismatch',
      })
    }
    const buyerUid = normalizeOwnerId(out.afo_user_id)
    if (!buyerUid) {
      throw Object.assign(new Error('buyer key requires a non-empty afo_user_id'), {
        status: 400,
        code: 'key_owner_required',
      })
    }
    // Fail-closed storage: store buyer keys as tenant keys under `afo-buyer:<uid>` so
    // disabling afo mode or hitting any non-AFO route can never leak platform VMs.
    out.owner_id = afoBuyerOwnerId(buyerUid)
    out.permission_tier = 'tenant'
    if (isCreate && !Object.hasOwn(out, 'exclude_from_consumption')) {
      out.exclude_from_consumption = false
    }
  } else if (afoRole === 'supplier_self') {
    if (isCreate && !Object.hasOwn(out, 'exclude_from_consumption')) {
      out.exclude_from_consumption = true
    }
  }

  const hasType = out.group_type != null && String(out.group_type).trim() !== ''
  const groupType = hasType ? normalizeGroupType(out.group_type, { fallback: null }) : isCreate ? 'all' : null
  if (hasType && !groupType) {
    throw Object.assign(new Error('group_type must be one of all, anthropic, openai, gemini'), {
      status: 400,
      code: 'invalid_group_type',
    })
  }

  const hasFormat = Object.hasOwn(out, 'format')
  const hasCat = out.category != null && String(out.category).trim() !== ''
  const formatCat = reconcileAfoFormatCategory({
    format: out.format,
    hasFormat,
    category: out.category,
    hasCategory: hasCat,
  })
  if (formatCat.autoSelected) {
    out.category = formatCat.category
  }
  const effectiveHasCat = out.category != null && String(out.category).trim() !== ''
  const category = effectiveHasCat ? normalizeKeyCategory(out.category, { fallback: null }) : isCreate ? 'oauth' : null
  if (effectiveHasCat && !category) {
    throw Object.assign(new Error('category must be one of oauth, api, all'), {
      status: 400,
      code: 'invalid_key_category',
    })
  }

  const ownerId = normalizeOwnerId(out.owner_id)
  const hasTier = out.permission_tier != null && String(out.permission_tier).trim() !== ''
  const tier = hasTier
    ? normalizePermissionTier(out.permission_tier, { fallback: null })
    : ownerId
      ? 'tenant'
      : 'platform'
  if (hasTier && !tier) {
    throw Object.assign(new Error('permission_tier must be one of platform, tenant, resource'), {
      status: 400,
      code: 'invalid_permission_tier',
    })
  }
  // A guarded PATCH judges tier and owner on the stored key merged with the patch (below), not on the patch alone.
  const guardedPatch = !isCreate && !allowGlobal
  if (guardedPatch && !existing) {
    throw keyWriteError(404, 'not_found', 'api key not found')
  }
  if (!guardedPatch) {
    if (tier === 'tenant' && !ownerId) {
      throw keyWriteError(400, 'key_owner_required', 'tenant permission_tier requires a non-empty owner_id')
    }
    if (tier === 'platform' && ownerId) {
      throw keyWriteError(400, 'invalid_permission_tier', 'platform permission_tier cannot bind a tenant owner_id')
    }
  }

  const vms = parseAllowedVms(out.allowed_vms)
  const endpoints = parseAllowedIds(out.allowed_endpoints)
  const geminiEnvs = parseAllowedIds(out.allowed_gemini_envs)
  const pinnedEndpointId = normalizeOwnerId(out.api_endpoint_id)

  // Without `keys:global` the final key must stay inside a tenant owner or a non-empty pin set:
  // - create: the body itself is the final key;
  // - patch: the stored key merged with the patch, so clearing pins, widening group_type/category,
  //   moving owner_id, or touching a global key cannot widen an existing scoped key.
  if (!allowGlobal) {
    if (isCreate) {
      assertScopedKeyRecord({
        permission_tier: tier,
        owner_id: ownerId,
        group_type: groupType,
        category,
        allowed_vms: vms,
        allowed_endpoints: endpoints,
        allowed_gemini_envs: geminiEnvs,
        api_endpoint_id: pinnedEndpointId,
      })
    } else {
      assertScopedKeyPatch(existing, out, { hasTier, tier, groupType, category })
    }
  }
  if (Object.hasOwn(out, 'allowed_vms')) out.allowed_vms = vms
  if (Object.hasOwn(out, 'allowed_endpoints')) out.allowed_endpoints = endpoints
  if (Object.hasOwn(out, 'allowed_gemini_envs')) out.allowed_gemini_envs = geminiEnvs
  return out
}

function normalizeEnvelope(status, payload, { project = null, unwrapItem = false } = {}) {
  if (payload && typeof payload === 'object' && payload.ok === false) {
    return { status, body: payload }
  }
  if (status >= 400) {
    if (payload && typeof payload === 'object' && payload.error) {
      return { status, body: { ok: false, error: payload.error } }
    }
    return { status, body: errBody('request_failed', 'Request failed') }
  }
  let data = payload
  if (payload && typeof payload === 'object') {
    if (Object.hasOwn(payload, 'data')) {
      data = payload.data
    } else if (unwrapItem && Object.hasOwn(payload, 'item')) {
      data = payload.item
    } else if (payload.ok === true) {
      const copy = { ...payload }
      delete copy.ok
      data = copy
    }
  }
  if (typeof project === 'function') {
    data = project(data)
  }
  return { status, body: { ok: true, data } }
}

/**
 * Resolve an incoming `/api/integration/v1/*` path + method against the strict allowlist.
 * Returns null if the route is not exposed.
 */
export function matchIntegrationRoute(method, pathname) {
  const m = String(method || 'GET').toUpperCase()
  const p = String(pathname || '')
  if (!p.startsWith(INTEGRATION_API_PREFIX)) return null
  const sub = p.slice(INTEGRATION_API_PREFIX.length) || '/'

  if (m === 'GET' && (sub === '/ping' || sub === '/meta')) {
    return { kind: 'ping', scope: null }
  }

  // 1. Overview / dashboard metrics
  if (m === 'GET' && (sub === '/overview' || sub === '/dashboard')) {
    return {
      kind: 'delegate',
      scope: 'overview:read',
      panelPath: '/api/panel/dashboard',
      project: projectOverview,
    }
  }

  // 2. VM lifecycle & Gemini environments
  if (m === 'GET' && sub === '/vms') {
    return { kind: 'delegate', scope: 'vms:read', panelPath: '/api/panel/vms' }
  }
  if (m === 'POST' && sub === '/vms') {
    return {
      kind: 'delegate',
      scope: 'vms:write',
      panelPath: '/api/panel/vms/create',
      sanitizeBody: (body) => sanitizeVmCreateBody(body),
    }
  }
  if (m === 'POST' && sub === '/vms/import') {
    return { kind: 'delegate', scope: 'credentials:write', panelPath: '/api/panel/vms/import' }
  }
  if (m === 'POST' && sub === '/vms/package') {
    return {
      kind: 'delegate',
      scopes: ['vms:write', 'credentials:write'],
      requireProxyWriteWhenInline: true,
      panelPath: '/api/panel/vms/package',
      project: stripPackageResponseSecrets,
    }
  }
  let match = new RegExp(`^/vms/${ID_PART}$`).exec(sub)
  if (match) {
    const id = match[1]
    if (m === 'GET') return { kind: 'delegate', scope: 'vms:read', panelPath: `/api/panel/vms/${id}` }
    if (m === 'DELETE') return { kind: 'delegate', scope: 'vms:write', panelPath: `/api/panel/vms/${id}` }
  }
  match = new RegExp(`^/vms/${ID_PART}/(start|stop)$`).exec(sub)
  if (match && m === 'POST') {
    return { kind: 'delegate', scope: 'vms:write', panelPath: `/api/panel/vms/${match[1]}/${match[2]}` }
  }

  // 3. Account OAuth onboarding
  match = new RegExp(`^/vms/${ID_PART}/oauth/auth-url$`).exec(sub)
  if (match && m === 'POST') {
    return {
      kind: 'delegate',
      scope: 'credentials:write',
      panelPath: `/api/panel/vms/${match[1]}/oauth/generate-auth-url`,
    }
  }
  match = new RegExp(`^/vms/${ID_PART}/oauth/exchange$`).exec(sub)
  if (match && m === 'POST') {
    return {
      kind: 'delegate',
      scope: 'credentials:write',
      panelPath: `/api/panel/vms/${match[1]}/oauth/exchange-code`,
    }
  }

  // Gemini environments & OAuth (import-only package endpoint; GET .../package is intentionally unexposed)
  if (m === 'POST' && sub === '/gemini/package') {
    return {
      kind: 'delegate',
      scopes: ['vms:write', 'credentials:write'],
      requireProxyWriteWhenInline: true,
      panelPath: '/api/panel/gemini/package',
      project: stripPackageResponseSecrets,
    }
  }
  if (sub === '/gemini/environments') {
    if (m === 'GET') return { kind: 'delegate', scope: 'vms:read', panelPath: '/api/panel/gemini' }
    if (m === 'POST') return { kind: 'delegate', scope: 'vms:write', panelPath: '/api/panel/gemini/environments' }
  }
  match = new RegExp(`^/gemini/environments/${ID_PART}$`).exec(sub)
  if (match) {
    if (m === 'GET')
      return { kind: 'delegate', scope: 'vms:read', panelPath: `/api/panel/gemini/environments/${match[1]}` }
    if (m === 'DELETE')
      return { kind: 'delegate', scope: 'vms:write', panelPath: `/api/panel/gemini/environments/${match[1]}` }
  }
  match = new RegExp(`^/gemini/environments/${ID_PART}/authorization$`).exec(sub)
  if (match && (m === 'POST' || m === 'PUT')) {
    return {
      kind: 'delegate',
      scope: 'credentials:write',
      panelPath: `/api/panel/gemini/environments/${match[1]}/authorization`,
    }
  }

  // 3b. Official API key channels (tenant-isolated, never returns plaintext upstream keys)
  if (m === 'GET' && sub === '/api-endpoints') {
    return {
      kind: 'delegate',
      scope: 'endpoints:read',
      panelPath: '/api/panel/api-endpoints',
      project: (d) => ({
        items: Array.isArray(d?.items) ? d.items.map(stripEndpointSecrets) : [],
      }),
    }
  }
  if (m === 'POST' && sub === '/api-endpoints') {
    return {
      kind: 'delegate',
      scope: 'endpoints:write',
      panelPath: '/api/panel/api-endpoints',
      unwrapItem: true,
      sanitizeBody: (body) => sanitizeApiEndpointWriteBody(body),
      project: stripEndpointSecrets,
    }
  }
  match = new RegExp(`^/api-endpoints/${ID_PART}$`).exec(sub)
  if (match) {
    if (m === 'PATCH') {
      return {
        kind: 'delegate',
        scope: 'endpoints:write',
        panelPath: `/api/panel/api-endpoints/${match[1]}`,
        unwrapItem: true,
        sanitizeBody: (body) => sanitizeApiEndpointWriteBody(body),
        project: stripEndpointSecrets,
      }
    }
    if (m === 'DELETE') {
      return { kind: 'delegate', scope: 'endpoints:write', panelPath: `/api/panel/api-endpoints/${match[1]}` }
    }
  }
  match = new RegExp(`^/api-endpoints/${ID_PART}/keys$`).exec(sub)
  if (match && m === 'POST') {
    return {
      kind: 'delegate',
      scope: 'endpoints:write',
      panelPath: `/api/panel/api-endpoints/${match[1]}/keys`,
      unwrapItem: true,
      project: (entry) => {
        if (!entry || typeof entry !== 'object') return entry
        const safe = { ...entry }
        delete safe.api_key
        return safe
      },
    }
  }
  match = new RegExp(`^/api-endpoints/${ID_PART}/keys/${ID_PART}$`).exec(sub)
  if (match && m === 'DELETE') {
    return {
      kind: 'delegate',
      scope: 'endpoints:write',
      panelPath: `/api/panel/api-endpoints/${match[1]}/keys/${match[2]}`,
    }
  }

  // 4. SOCKS5 / HTTP proxy pool (explicitly excludes /reveal)
  if (m === 'GET' && sub === '/proxies') {
    return {
      kind: 'delegate',
      scope: 'proxies:read',
      panelPath: '/api/panel/proxies',
      project: projectProxyPool,
    }
  }
  if (m === 'POST' && sub === '/proxies/import') {
    return { kind: 'delegate', scope: 'proxies:write', panelPath: '/api/panel/proxies/import' }
  }
  match = new RegExp(`^/proxies/${ID_PART}/(probe|bind|unbind)$`).exec(sub)
  if (match && m === 'POST') {
    return { kind: 'delegate', scope: 'proxies:write', panelPath: `/api/panel/proxies/${match[1]}/${match[2]}` }
  }
  match = new RegExp(`^/proxies/${ID_PART}$`).exec(sub)
  if (match && m === 'DELETE') {
    return { kind: 'delegate', scope: 'proxies:write', panelPath: `/api/panel/proxies/${match[1]}` }
  }

  // 5. Scoped inference API keys (explicitly excludes /reveal)
  if (m === 'GET' && sub === '/api-keys') {
    return {
      kind: 'delegate',
      scope: 'keys:read',
      panelPath: '/api/panel/api-keys',
      project: (d) => ({
        items: Array.isArray(d?.keys) ? d.keys : Array.isArray(d?.items) ? d.items : [],
        total: Number(d?.total) || 0,
        active: Number(d?.active) || 0,
      }),
    }
  }
  if (m === 'POST' && sub === '/api-keys') {
    return {
      kind: 'delegate',
      scope: 'keys:write',
      panelPath: '/api/panel/api-keys',
      unwrapItem: true,
      sanitizeBody: (body, token, opts) =>
        sanitizeApiKeyWriteBody(body, {
          isCreate: true,
          allowGlobal: hasIntegrationScope(token, 'keys:global'),
          afoEnabled: Boolean(opts?.afoEnabled),
        }),
    }
  }
  match = new RegExp(`^/api-keys/${ID_PART}$`).exec(sub)
  if (match) {
    if (m === 'PATCH') {
      return {
        kind: 'delegate',
        scope: 'keys:write',
        panelPath: `/api/panel/api-keys/${match[1]}`,
        unwrapItem: true,
        existingKeyId: match[1],
        sanitizeBody: (body, token, opts) =>
          sanitizeApiKeyWriteBody(body, {
            isCreate: false,
            allowGlobal: hasIntegrationScope(token, 'keys:global'),
            afoEnabled: Boolean(opts?.afoEnabled),
            existing: opts?.existing ?? null,
          }),
      }
    }
    if (m === 'DELETE') {
      return { kind: 'delegate', scope: 'keys:write', panelPath: `/api/panel/api-keys/${match[1]}` }
    }
  }

  return matchAfoIntegrationRoute(m, sub)
}

/** Integration GETs answered from the shared list cache: the full lists pollers read. */
export const INTEGRATION_CACHED_LISTS = new Set(['/api/panel/vms', '/api/panel/gemini', '/api/panel/dashboard'])

/**
 * Shared copies of the integration list reads, by panel path and query (every integration token reads
 * them as the panel admin, so one copy serves all callers that passed the scope check).
 * - younger than `freshMs`: answered as is;
 * - younger than `staleMs`: answered as is, and one background rebuild is started;
 * - older or missing: the caller waits for the rebuild (concurrent callers share it).
 * A rebuild that fails keeps the last copy until it is `staleMs` old. `refresh=1` always rebuilds.
 */
export function createIntegrationReadCache({
  enabled = process.env.KIN_INTEGRATION_READ_CACHE !== '0',
  freshMs = 10_000,
  staleMs = 120_000,
  now = Date.now,
  paths = INTEGRATION_CACHED_LISTS,
} = {}) {
  const entries = new Map() // key -> { at, status, body }
  const inflight = new Map() // key -> Promise<{ status, body }>
  let generation = 0

  const keyOf = (panelPath, url) => {
    const q = new URLSearchParams(url.search)
    q.delete('refresh')
    q.delete('fields') // a field list is cut from the one full copy, not built apart
    q.sort()
    const qs = q.toString()
    return qs ? `${panelPath}?${qs}` : panelPath
  }

  const rebuild = (key, load) => {
    let p = inflight.get(key)
    if (p) return p
    const gen = generation
    p = Promise.resolve()
      .then(load)
      .then((answer) => {
        if (answer?.status >= 200 && answer.status < 300 && gen === generation) {
          entries.set(key, { at: now(), status: answer.status, body: answer.body })
        }
        return answer
      })
      .finally(() => {
        if (inflight.get(key) === p) inflight.delete(key)
      })
    inflight.set(key, p)
    return p
  }

  return {
    covers: (panelPath) => enabled && paths.has(panelPath),
    clear() {
      generation += 1
      entries.clear()
      inflight.clear()
    },
    async read(panelPath, url, load) {
      const key = keyOf(panelPath, url)
      const force = url.searchParams.get('refresh') === '1'
      const entry = entries.get(key)
      const age = entry ? Math.max(0, now() - entry.at) : null
      if (entry && !force && age < staleMs) {
        if (age >= freshMs) rebuild(key, load).catch(() => {})
        return { ...entry, entry, cache: age < freshMs ? 'hit' : 'stale', age }
      }
      let answer
      try {
        answer = await rebuild(key, load)
      } catch (err) {
        answer = { status: 502, body: errBody('request_failed', String(err?.message || err || 'Request failed')) }
      }
      if (!(answer?.status >= 200 && answer.status < 300) && entry && age < staleMs) {
        return { ...entry, entry, cache: 'stale-error', age }
      }
      const fresh = entries.get(key)
      const own = fresh && fresh.body === answer.body ? fresh : { status: answer.status, body: answer.body }
      return { status: answer.status, body: answer.body, entry: own, cache: force ? 'bypass' : 'miss', age: null }
    },
  }
}

const LIST_ARRAYS = ['items', 'environments', 'vms']
const COMPRESS_MIN_BYTES = 1024
const gzipAsync = promisify(zlib.gzip)
const brotliAsync = promisify(zlib.brotliCompress)

/** `?fields=a,b` → sorted unique list (id always kept); '' when absent. */
export function integrationFieldsParam(url) {
  const raw = url.searchParams.get('fields')
  if (!raw) return ''
  const set = new Set(
    raw
      .split(',')
      .map((f) => f.trim())
      .filter((f) => /^[A-Za-z0-9_]+$/.test(f)),
  )
  if (set.size === 0) return ''
  set.add('id')
  return [...set].sort().join(',')
}

/** Keeps only the listed top-level keys of each list item; the rest of the envelope stays. */
export function projectListFields(body, fields) {
  if (!fields || !body?.data || typeof body.data !== 'object') return body
  const keep = fields.split(',')
  const data = { ...body.data }
  let cut = false
  for (const k of LIST_ARRAYS) {
    if (!Array.isArray(data[k])) continue
    cut = true
    data[k] = data[k].map((it) => {
      if (!it || typeof it !== 'object') return it
      const out = {}
      for (const f of keep) if (Object.hasOwn(it, f)) out[f] = it[f]
      return out
    })
  }
  return cut ? { ...body, data } : body
}

/**
 * One cached answer as it goes on the wire: projected once per field list, serialized once, with a
 * weak ETag, and compressed once per encoding off the main thread. Kept on the cache entry, so it is
 * dropped with it.
 */
export function integrationListVariant(entry, fields = '') {
  if (!entry.variants) entry.variants = new Map()
  let v = entry.variants.get(fields)
  if (!v) {
    const body = projectListFields(entry.body, fields)
    const raw = Buffer.from(JSON.stringify(body), 'utf8')
    const etag = `W/"${createHash('sha1').update(raw).digest('base64url').slice(0, 22)}"`
    v = { body, raw, etag, enc: new Map() }
    entry.variants.set(fields, v)
  }
  return v
}

function etagMatches(header, etag) {
  if (!header) return false
  const bare = etag.replace(/^W\//, '')
  return String(header)
    .split(',')
    .some((t) => {
      const x = t.trim()
      return x === '*' || x.replace(/^W\//, '') === bare
    })
}

async function encodedBytes(v, encoding) {
  let p = v.enc.get(encoding)
  if (!p) {
    p =
      encoding === 'br'
        ? brotliAsync(v.raw, {
            params: {
              [zlib.constants.BROTLI_PARAM_QUALITY]: 5,
              [zlib.constants.BROTLI_PARAM_MODE]: zlib.constants.BROTLI_MODE_TEXT,
              [zlib.constants.BROTLI_PARAM_SIZE_HINT]: v.raw.byteLength,
            },
          })
        : gzipAsync(v.raw, { level: 6 })
    p = p.catch(() => null)
    v.enc.set(encoding, p)
  }
  return p
}

/** Writes a cached list: 304 when the caller has it, else the stored bytes. False: not a raw response. */
async function sendListVariant(req, res, status, v) {
  if (typeof res?.writeHead !== 'function' || typeof res?.end !== 'function' || !req?.headers) return false
  const headers = {
    'content-type': 'application/json; charset=utf-8',
    'cache-control': 'no-cache',
    etag: v.etag,
    vary: 'Accept-Encoding',
  }
  if (res._kinRequestId) headers['x-request-id'] = res._kinRequestId
  if (typeof res.removeHeader === 'function') res.removeHeader('Cache-Control')
  if (etagMatches(req.headers['if-none-match'], v.etag)) {
    res.writeHead(304, headers)
    res.end()
    return true
  }
  let bytes = v.raw
  const encoding = v.raw.byteLength > COMPRESS_MIN_BYTES ? negotiateEncoding(req.headers['accept-encoding']) : null
  if (encoding === 'br' || encoding === 'gzip') {
    const packed = await encodedBytes(v, encoding)
    if (packed && packed.byteLength < bytes.byteLength) {
      bytes = packed
      headers['content-encoding'] = encoding
    }
  }
  headers['content-length'] = String(bytes.byteLength)
  res.writeHead(status, headers)
  res.end(bytes)
  return true
}

/**
 * Handler for `/api/integration/v1/*`.
 */
export function createIntegrationHandler({
  tokenStore,
  backendModeStore = null,
  apiKeyStore = null,
  handlePanel,
  json,
  readBody,
  readCache = {},
}) {
  const modeStore = backendModeStore || new AfoBackendModeStore({ env: tokenStore?.env })
  const lists = createIntegrationReadCache(readCache)

  // Runs a delegated GET on a request and response of its own and returns what the panel answered,
  // so a list can be read after (or apart from) the caller's response.
  async function readDelegated(route, url, auth) {
    const mappedUrl = new URL(url.href)
    mappedUrl.pathname = route.panelPath
    mappedUrl.searchParams.delete('refresh')
    const req = {
      method: 'GET',
      url: `${mappedUrl.pathname}${mappedUrl.search}`,
      headers: { host: url.host, accept: 'application/json' },
      socket: { remoteAddress: '127.0.0.1' },
      [INTEGRATION_DELEGATED]: true,
      [INTEGRATION_TOKEN_ID]: auth.token?.id || null,
    }
    let answer = null
    const headers = {}
    const res = {
      headersSent: false,
      statusCode: 200,
      setHeader(k, v) {
        headers[String(k).toLowerCase()] = v
      },
      getHeader: (k) => headers[String(k).toLowerCase()],
      removeHeader(k) {
        delete headers[String(k).toLowerCase()]
      },
      writeHead(status) {
        this.statusCode = status
        this.headersSent = true
        return this
      },
      write: () => true,
      end() {
        this.headersSent = true
      },
      on() {
        return this
      },
      once() {
        return this
      },
      _integrationJson: (_target, status, payload) => {
        const projectFn =
          route.project === projectOverview ? (d) => projectOverview(d, modeStore.getView()) : route.project
        answer = normalizeEnvelope(status, payload, { project: projectFn, unwrapItem: route.unwrapItem })
      },
    }
    const handled = await handlePanel(req, res, mappedUrl)
    if (answer) return answer
    if (handled === false) {
      return { status: 404, body: errBody('not_found', `integration endpoint unavailable: GET ${url.pathname}`) }
    }
    return { status: 502, body: errBody('request_failed', 'Request failed') }
  }

  return async function handleIntegration(req, res, url) {
    const p = url.pathname
    if (!p.startsWith('/api/integration')) return false

    if (typeof res?.setHeader === 'function') {
      res.setHeader('Cache-Control', 'no-store')
    }

    const auth = tokenStore.authenticate(req)
    if (!auth.ok) {
      json(res, auth.status || 401, errBody(auth.code, auth.message))
      return true
    }

    const route = matchIntegrationRoute(req.method, p)
    if (!route) {
      json(res, 404, errBody('not_found', `integration endpoint not found: ${req.method} ${p}`))
      return true
    }

    const requiredScopes = Array.isArray(route.scopes) ? route.scopes : route.scope ? [route.scope] : []
    for (const scope of requiredScopes) {
      if (!hasIntegrationScope(auth.token, scope)) {
        json(
          res,
          403,
          errBody('scope_denied', `Integration token lacks required scope '${scope}'`, {
            required_scope: scope,
          }),
        )
        return true
      }
    }

    if (route.kind === 'ping') {
      json(res, 200, {
        ok: true,
        data: {
          service: 'vm2api',
          api_version: 'v1',
          ...modeStore.getView(),
          token: {
            id: auth.token.id,
            name: auth.token.name,
            scopes: auth.token.scopes,
          },
          available_scopes: [...INTEGRATION_SCOPES],
          policy: {
            allow_remote: auth.config.allow_remote,
          },
        },
      })
      return true
    }

    // Full lists are read by pollers (AFO) every few seconds, and each panel build is heavy: answer from
    // one shared copy, refreshed in the background, and keep it through a failed rebuild.
    if (route.kind === 'delegate' && req.method === 'GET' && lists.covers(route.panelPath)) {
      const out = await lists.read(route.panelPath, url, () => readDelegated(route, url, auth))
      if (typeof res?.setHeader === 'function') {
        res.setHeader('X-Integration-Cache', out.cache)
        if (out.age != null) res.setHeader('X-Integration-Cache-Age', String(Math.round(out.age / 1000)))
      }
      if (!(out.status >= 200 && out.status < 300)) {
        json(res, out.status, out.body)
        return true
      }
      // Pollers ask with If-None-Match and `fields=`: an unchanged list costs a 304, and a page that
      // needs a few fields no longer receives the whole slot record.
      const v = integrationListVariant(out.entry, integrationFieldsParam(url))
      if (!(await sendListVariant(req, res, out.status, v))) json(res, out.status, v.body)
      return true
    }
    if (req.method !== 'GET') lists.clear() // what was just changed shows on the next read

    // Pre-parse and sanitize body when the route requires write-boundary filtering or inline-proxy scope checks.
    let sanitizedBody = null
    let hasSanitizedBody = false
    if (typeof route.sanitizeBody === 'function' || route.requireProxyWriteWhenInline) {
      let rawBody
      try {
        rawBody = await readBody(req, MAX_JSON_BODY)
      } catch (err) {
        json(res, err?.status || 400, errBody(err?.code || 'invalid_json', err?.message || 'Invalid JSON body'))
        return true
      }
      if (!rawBody || typeof rawBody !== 'object' || Array.isArray(rawBody)) {
        json(res, 400, errBody('invalid_json', 'Request body must be a JSON object'))
        return true
      }
      if (route.requireProxyWriteWhenInline && packageBodyHasInlineProxy(rawBody)) {
        if (!hasIntegrationScope(auth.token, 'proxies:write')) {
          json(
            res,
            403,
            errBody('scope_denied', "Integration token lacks required scope 'proxies:write'", {
              required_scope: 'proxies:write',
            }),
          )
          return true
        }
      }
      // A PATCH by a token without keys:global is judged against the stored key it would change.
      let existing = null
      if (route.existingKeyId && !hasIntegrationScope(auth.token, 'keys:global')) {
        if (!apiKeyStore) {
          json(res, 503, errBody('key_store_unavailable', 'API key store is not available for scope checks'))
          return true
        }
        try {
          existing =
            typeof apiKeyStore.getByIdAsync === 'function'
              ? await apiKeyStore.getByIdAsync(route.existingKeyId)
              : apiKeyStore.getById(route.existingKeyId)
        } catch {
          json(res, 500, errBody('request_failed', 'Request failed'))
          return true
        }
        if (!existing) {
          // Same answer the delegated panel PATCH gives for an unknown key.
          json(res, 404, { ok: false, error: { message: 'api key not found' } })
          return true
        }
      }
      if (typeof route.sanitizeBody === 'function') {
        try {
          sanitizedBody = route.sanitizeBody(rawBody, auth.token, {
            afoEnabled: modeStore.getConfig().enabled,
            existing,
          })
          hasSanitizedBody = true
        } catch (err) {
          json(res, err?.status || 400, errBody(err?.code || 'invalid_request', err?.message || 'Invalid request body'))
          return true
        }
      } else {
        sanitizedBody = rawBody
        hasSanitizedBody = true
      }
    }

    const mappedUrl = new URL(url.href)
    mappedUrl.pathname = route.panelPath

    const prevDelegated = req[INTEGRATION_DELEGATED]
    const prevTokenId = req[INTEGRATION_TOKEN_ID]
    const prevReadBody = req._integrationReadBody
    const prevJson = res._integrationJson
    const prevRole = req.panelRole
    const prevUser = req.panelUser
    const prevApiKeyKind = req.apiKeyKind

    req[INTEGRATION_DELEGATED] = true
    req[INTEGRATION_TOKEN_ID] = auth.token?.id || null
    if (hasSanitizedBody) {
      req._integrationReadBody = async () => sanitizedBody
    }
    res._integrationJson = (targetRes, status, payload) => {
      const projectFn =
        route.project === projectOverview ? (d) => projectOverview(d, modeStore.getView()) : route.project
      const normalized = normalizeEnvelope(status, payload, {
        project: projectFn,
        unwrapItem: route.unwrapItem,
      })
      return json(targetRes, normalized.status, normalized.body)
    }

    try {
      const handled = await handlePanel(req, res, mappedUrl)
      if (handled === false && !res.headersSent) {
        json(res, 404, errBody('not_found', `integration endpoint unavailable: ${req.method} ${p}`))
      }
      return true
    } finally {
      // Clear again once the write has run: the pre-write clear alone leaves a window in which a read
      // landing while the write is still in flight re-caches the pre-write list for a full freshMs.
      if (req.method !== 'GET') lists.clear()
      if (prevDelegated === undefined) delete req[INTEGRATION_DELEGATED]
      else req[INTEGRATION_DELEGATED] = prevDelegated
      if (prevTokenId === undefined) delete req[INTEGRATION_TOKEN_ID]
      else req[INTEGRATION_TOKEN_ID] = prevTokenId
      if (prevReadBody === undefined) delete req._integrationReadBody
      else req._integrationReadBody = prevReadBody
      if (prevJson === undefined) delete res._integrationJson
      else res._integrationJson = prevJson
      if (prevRole === undefined) delete req.panelRole
      else req.panelRole = prevRole
      if (prevUser === undefined) delete req.panelUser
      else req.panelUser = prevUser
      if (prevApiKeyKind === undefined) delete req.apiKeyKind
      else req.apiKeyKind = prevApiKeyKind
    }
  }
}

/**
 * Admin-only management routes under `/api/panel/integration/*`.
 * Caller must already be authenticated and authorized as panel `admin`.
 */
export async function handleIntegrationAdminRoute(req, res, pathname, { tokenStore, json, readBody }) {
  if (!pathname.startsWith('/api/panel/integration')) return false

  if (req.method === 'GET' && pathname === '/api/panel/integration/config') {
    json(res, 200, { ok: true, data: tokenStore.getConfig() })
    return true
  }
  if (req.method === 'PUT' && pathname === '/api/panel/integration/config') {
    const body = await readBody(req, 16 * 1024).catch(() => null)
    if (!body || typeof body !== 'object' || Array.isArray(body)) {
      json(res, 400, errBody('invalid_json', 'Request body must be a JSON object'))
      return true
    }
    try {
      const updated = tokenStore.updateConfig(body)
      json(res, 200, { ok: true, data: updated })
    } catch (e) {
      json(res, 400, errBody(e.code || 'invalid_config', String(e.message || e)))
    }
    return true
  }
  if (req.method === 'GET' && pathname === '/api/panel/integration/tokens') {
    json(res, 200, {
      ok: true,
      data: {
        items: tokenStore.listTokens(),
        available_scopes: [...INTEGRATION_SCOPES],
      },
    })
    return true
  }
  if (req.method === 'POST' && pathname === '/api/panel/integration/tokens') {
    const body = await readBody(req, 16 * 1024).catch(() => null)
    if (!body || typeof body !== 'object' || Array.isArray(body)) {
      json(res, 400, errBody('invalid_json', 'Request body must be a JSON object'))
      return true
    }
    try {
      const created = tokenStore.createToken(body)
      json(res, 201, {
        ok: true,
        data: {
          item: created.item,
          token: created.token,
        },
        note: 'Plaintext integration token is shown only once; store it securely.',
      })
    } catch (e) {
      json(res, 400, errBody(e.code || 'create_failed', String(e.message || e)))
    }
    return true
  }
  const tokenMatch = /^\/api\/panel\/integration\/tokens\/([^/]+)$/.exec(pathname)
  if (tokenMatch) {
    const id = decodeURIComponent(tokenMatch[1])
    if (req.method === 'PATCH') {
      const body = await readBody(req, 16 * 1024).catch(() => null)
      if (!body || typeof body !== 'object' || Array.isArray(body)) {
        json(res, 400, errBody('invalid_json', 'Request body must be a JSON object'))
        return true
      }
      try {
        const updated = tokenStore.updateToken(id, body)
        if (!updated) {
          json(res, 404, errBody('not_found', 'Integration token not found'))
          return true
        }
        json(res, 200, { ok: true, data: { item: updated } })
      } catch (e) {
        const status = e.code === 'env_token_immutable' ? 409 : 400
        json(res, status, errBody(e.code || 'update_failed', String(e.message || e)))
      }
      return true
    }
    if (req.method === 'DELETE') {
      try {
        const deleted = tokenStore.deleteToken(id)
        if (!deleted) {
          json(res, 404, errBody('not_found', 'Integration token not found'))
          return true
        }
        json(res, 200, { ok: true, data: { deleted: id } })
      } catch (e) {
        const status = e.code === 'env_token_immutable' ? 409 : 400
        json(res, status, errBody(e.code || 'delete_failed', String(e.message || e)))
      }
      return true
    }
  }
  return false
}
