import crypto from 'node:crypto'
import { resolveStoreDb } from '../db/database.mjs'
import { ApiEndpointsRepo } from '../db/repos/api-endpoints-repo.mjs'
import {
  geminiModelsUrl,
  mergeModelLists,
  modelsUrl,
  parseUpstreamModels,
  resolvePreset,
  trimBaseUrl,
  upstreamAuthHeaders,
} from '../pool/api-presets.mjs'
import { forwardPanelApi, readApiJson } from '../transport/api-kernel-client.mjs'
import {
  AUTH_SCHEME_GOOG_API_KEY,
  AUTH_SCHEME_X_API_KEY,
  normalizeAuthScheme,
  resolveAuthScheme,
} from '../oauth/auth-scheme.mjs'

function nowIso() {
  return new Date().toISOString()
}

function nid(prefix) {
  return prefix + crypto.randomBytes(6).toString('hex')
}

function trimUrl(url) {
  return trimBaseUrl(url)
}

function riskReviewEnabled(value) {
  if (value !== undefined && typeof value !== 'boolean') {
    throw Object.assign(new Error('risk_review_enabled must be a boolean'), { code: 'invalid_risk_review' })
  }
  return value === true
}

const BODY_POLICIES = ['caller', 'persona']

/**
 * How an API endpoint treats the caller's request body.
 * `caller` (default) forwards the caller's own body as-is without persona/system injection,
 * for upstreams that read those blocks themselves. `persona` replaces the caller's
 * identity and billing blocks with the configured subscription persona (#1321).
 */
function bodyPolicy(value) {
  if (value === undefined) return BODY_POLICIES[0]
  if (typeof value !== 'string' || !BODY_POLICIES.includes(value)) {
    throw Object.assign(new Error(`body_policy must be one of ${BODY_POLICIES.join(', ')}`), {
      code: 'invalid_body_policy',
    })
  }
  return value
}

function maskUpstreamKey(key) {
  const s = String(key || '')
  if (s.length <= 8) return s.slice(0, 2) + '…'
  return s.slice(0, 4) + '…' + s.slice(-4)
}

function endpointAuthScheme(ep = {}, fallbackProtocol = '') {
  const protocol = resolvePreset(ep.kind, ep).protocol || fallbackProtocol
  if (protocol === 'openai') return 'authorization_bearer'
  if (protocol === 'gemini') {
    return (
      normalizeAuthScheme(ep.auth_scheme || ep.headers?.auth_scheme || ep.headers?.anthropic_apikey_auth_scheme) ||
      AUTH_SCHEME_GOOG_API_KEY
    )
  }
  return (
    resolveAuthScheme({
      mode: 'apikey',
      auth_scheme: ep.auth_scheme || ep.headers?.auth_scheme || ep.headers?.anthropic_apikey_auth_scheme,
    }) || AUTH_SCHEME_X_API_KEY
  )
}

function isPlainHeadersObject(headers) {
  return Boolean(headers) && typeof headers === 'object' && !Array.isArray(headers)
}

function rawStoredAuthScheme(headers) {
  if (!isPlainHeadersObject(headers)) return ''
  return headers.auth_scheme || headers.authScheme || headers.anthropic_apikey_auth_scheme || ''
}

function stripAuthSchemeHeader(headers = {}) {
  const next = isPlainHeadersObject(headers) ? { ...headers } : {}
  delete next.auth_scheme
  delete next.authScheme
  delete next.anthropic_apikey_auth_scheme
  return next
}

function headersWithAuthScheme(headers = {}, scheme) {
  const next = stripAuthSchemeHeader(headers)
  const trimmed = scheme == null ? '' : String(scheme).trim()
  if (trimmed) next.auth_scheme = trimmed
  return next
}

function normalizeModelRows(models = []) {
  return models
    .map((m, i) => ({
      id: m.id || nid('em_'),
      sort: i,
      name: String(m.name || m.upstream_name || '').trim(),
      alias: String(m.alias || m.name || '').trim(),
      image: !!m.image,
      thinking: m.thinking,
    }))
    .filter((m) => m.name && m.alias)
}

function normalizeKeyRows(endpointId, entries = [], createdAt = nowIso()) {
  return entries.map((input) => {
    const api_key = String(input?.api_key || '').trim()
    if (api_key.length < 4) throw Object.assign(new Error('api_key too short'), { code: 'key_too_short' })
    return {
      id: nid('ek_'),
      endpoint_id: endpointId,
      api_key,
      proxy_url: String(input?.proxy_url || '').trim(),
      proxy_id: String(input?.proxy_id || '').trim(),
      disabled: !!input?.disabled,
      cooldown_until: null,
      created_at: createdAt,
    }
  })
}

function mergeUpdatedHeaders(currentHeaders, patch) {
  let baseHeaders = isPlainHeadersObject(currentHeaders) ? currentHeaders : {}
  const prevScheme = rawStoredAuthScheme(baseHeaders)
  if (patch.headers != null) {
    if (!isPlainHeadersObject(patch.headers)) {
      throw Object.assign(new Error('headers must be an object'), { code: 'invalid_headers' })
    }
    const inlineScheme = rawStoredAuthScheme(patch.headers)
    baseHeaders = headersWithAuthScheme(patch.headers, inlineScheme || prevScheme)
  }
  const hasExplicitScheme = Object.hasOwn(patch, 'auth_scheme') || Object.hasOwn(patch, 'authScheme')
  if (hasExplicitScheme) {
    const explicit = Object.hasOwn(patch, 'auth_scheme') ? patch.auth_scheme : patch.authScheme
    baseHeaders = headersWithAuthScheme(baseHeaders, explicit)
  }
  return baseHeaders
}

export function publicEndpointView(ep, { reveal = false } = {}) {
  if (!ep) return null
  return {
    id: ep.id,
    name: ep.name,
    disabled: !!ep.disabled,
    prefix: ep.prefix || '',
    kind: resolvePreset(ep.kind, ep).kind,
    protocol: resolvePreset(ep.kind, ep).protocol,
    risk_review_enabled: ep.risk_review_enabled === true,
    body_policy: BODY_POLICIES.includes(ep.body_policy) ? ep.body_policy : BODY_POLICIES[0],
    base_url: resolvePreset(ep.kind, ep).base_url || ep.base_url,
    headers: stripAuthSchemeHeader(ep.headers),
    auth_scheme: endpointAuthScheme(ep),
    disable_cooling: !!ep.disable_cooling,
    priority: Number(ep.priority) || 0,
    owner_user_id: ep.owner_user_id ? String(ep.owner_user_id).trim() || null : null,
    created_at: ep.created_at,
    updated_at: ep.updated_at,
    api_key_entries: (ep.api_key_entries || []).map((k) => ({
      id: k.id,
      proxy_url: k.proxy_url || '',
      proxy_id: k.proxy_id || '',
      disabled: !!k.disabled,
      cooldown_until: k.cooldown_until || null,
      api_key: reveal ? k.api_key : maskUpstreamKey(k.api_key),
      key_suffix: String(k.api_key || '').slice(-4),
    })),
    models: (ep.models || []).map((m) => ({
      id: m.id,
      name: m.name,
      alias: m.alias,
      image: !!m.image,
      thinking: m.thinking,
    })),
  }
}

export class ApiEndpointStore {
  constructor({ dataDir, db, pgPool = null } = {}) {
    this.db = resolveStoreDb({ db, dataDir })
    this._pgPool = pgPool
    this.repo = new ApiEndpointsRepo(this.db, { pgPool })
  }

  rebind(db, { pgPool = null } = {}) {
    this.db = db
    this._pgPool = pgPool
    this.repo = new ApiEndpointsRepo(db, { pgPool })
  }

  list({ reveal = false } = {}) {
    return this.repo.listHydrated().map((ep) => publicEndpointView(ep, { reveal }))
  }

  listRaw() {
    return this.repo.listHydrated()
  }

  getRaw(id) {
    return this.repo.getHydrated(id)
  }

  create(input = {}) {
    const preset = resolvePreset(input.kind, input)
    const base_url = preset.base_url
    if (!/^https?:\/\//i.test(base_url)) {
      throw Object.assign(new Error('base_url must be http(s)'), { code: 'invalid_base_url' })
    }
    if (input.headers != null && !isPlainHeadersObject(input.headers)) {
      throw Object.assign(new Error('headers must be an object'), { code: 'invalid_headers' })
    }
    const now = nowIso()
    const id = nid('ep_')
    const rawHeaders = isPlainHeadersObject(input.headers) ? input.headers : {}
    const hasExplicitScheme = Object.hasOwn(input, 'auth_scheme') || Object.hasOwn(input, 'authScheme')
    const effectiveScheme = hasExplicitScheme
      ? Object.hasOwn(input, 'auth_scheme')
        ? input.auth_scheme
        : input.authScheme
      : rawStoredAuthScheme(rawHeaders)
    const rec = {
      id,
      name:
        String(preset.name || 'api')
          .trim()
          .slice(0, 80) || 'api',
      disabled: !!input.disabled,
      prefix: String(input.prefix || '').trim(),
      base_url,
      kind: preset.kind,
      protocol: preset.protocol,
      risk_review_enabled: riskReviewEnabled(input.risk_review_enabled),
      body_policy: bodyPolicy(input.body_policy),
      headers: headersWithAuthScheme(rawHeaders, effectiveScheme),
      disable_cooling: !!input.disable_cooling,
      priority: Number(input.priority) || 0,
      owner_user_id: input.owner_user_id ? String(input.owner_user_id).trim() || null : null,
      created_at: now,
      updated_at: now,
    }
    const models = Array.isArray(input.models) ? normalizeModelRows(input.models) : []
    const keys = Array.isArray(input.api_key_entries) ? normalizeKeyRows(id, input.api_key_entries, now) : []
    return this.repo.createEndpointBundle(rec, models, keys)
  }

  update(id, patch = {}) {
    const rec = this.repo.getHydrated(id)
    if (!rec) return null
    if (patch.name != null) rec.name = String(patch.name).trim().slice(0, 80) || rec.name
    if (patch.disabled != null) rec.disabled = !!patch.disabled
    if (patch.risk_review_enabled !== undefined) rec.risk_review_enabled = riskReviewEnabled(patch.risk_review_enabled)
    if (patch.body_policy !== undefined) rec.body_policy = bodyPolicy(patch.body_policy)
    if (patch.prefix != null) rec.prefix = String(patch.prefix).trim()
    if (patch.kind != null || patch.protocol != null || patch.base_url != null) {
      const preset = resolvePreset(patch.kind ?? rec.kind, {
        ...rec,
        ...patch,
        base_url: patch.base_url != null ? patch.base_url : rec.base_url,
      })
      rec.kind = preset.kind
      rec.protocol = preset.protocol
      rec.base_url = preset.base_url
      if (!/^https?:\/\//i.test(rec.base_url)) {
        throw Object.assign(new Error('base_url must be http(s)'), { code: 'invalid_base_url' })
      }
    }
    rec.headers = mergeUpdatedHeaders(rec.headers, patch)
    if (patch.disable_cooling != null) rec.disable_cooling = !!patch.disable_cooling
    if (patch.priority != null) rec.priority = Number(patch.priority) || 0
    if (Object.prototype.hasOwnProperty.call(patch, 'owner_user_id')) {
      rec.owner_user_id = patch.owner_user_id ? String(patch.owner_user_id).trim() || null : null
    }
    rec.updated_at = nowIso()
    const models = Array.isArray(patch.models) ? normalizeModelRows(patch.models) : null
    return this.repo.updateEndpointBundle(rec, models)
  }

  remove(id) {
    return this.repo.removeEndpoint(id)
  }

  addKey(endpointId, input = {}) {
    const ep = this.repo.getHydrated(endpointId)
    if (!ep) throw Object.assign(new Error('endpoint not found'), { code: 'endpoint_not_found' })
    const api_key = String(input.api_key || '').trim()
    if (api_key.length < 4) throw Object.assign(new Error('api_key too short'), { code: 'key_too_short' })
    return this.repo.insertKey({
      id: nid('ek_'),
      endpoint_id: endpointId,
      api_key,
      proxy_url: String(input.proxy_url || '').trim(),
      proxy_id: String(input.proxy_id || '').trim(),
      disabled: !!input.disabled,
      cooldown_until: null,
      created_at: nowIso(),
    })
  }

  removeKey(id) {
    return this.repo.removeKey(id)
  }

  updateKey(id, patch = {}) {
    return this.repo.updateKey(id, patch)
  }

  replaceModels(endpointId, models = []) {
    return this.repo.replaceModels(endpointId, normalizeModelRows(models))
  }

  setKeyCooldown(id, untilIso) {
    this.repo.setKeyCooldown(id, untilIso)
  }

  mergeFetchedModels(endpointId, fetched = []) {
    const ep = this.repo.getHydrated(endpointId)
    if (!ep) return null
    return this.replaceModels(endpointId, mergeModelLists(ep.models, fetched))
  }

  async listAsync({ reveal = false } = {}) {
    return (await this.repo.listHydratedAsync()).map((ep) => publicEndpointView(ep, { reveal }))
  }

  async listRawAsync() {
    return this.repo.listHydratedAsync()
  }

  async getRawAsync(id) {
    return this.repo.getHydratedAsync(id)
  }

  async createAsync(input = {}) {
    const preset = resolvePreset(input.kind, input)
    const base_url = preset.base_url
    if (!/^https?:\/\//i.test(base_url)) {
      throw Object.assign(new Error('base_url must be http(s)'), { code: 'invalid_base_url' })
    }
    if (input.headers != null && !isPlainHeadersObject(input.headers)) {
      throw Object.assign(new Error('headers must be an object'), { code: 'invalid_headers' })
    }
    const now = nowIso()
    const id = nid('ep_')
    const rawHeaders = isPlainHeadersObject(input.headers) ? input.headers : {}
    const hasExplicitScheme = Object.hasOwn(input, 'auth_scheme') || Object.hasOwn(input, 'authScheme')
    const effectiveScheme = hasExplicitScheme
      ? Object.hasOwn(input, 'auth_scheme')
        ? input.auth_scheme
        : input.authScheme
      : rawStoredAuthScheme(rawHeaders)
    const rec = {
      id,
      name:
        String(preset.name || 'api')
          .trim()
          .slice(0, 80) || 'api',
      disabled: !!input.disabled,
      prefix: String(input.prefix || '').trim(),
      base_url,
      kind: preset.kind,
      protocol: preset.protocol,
      risk_review_enabled: riskReviewEnabled(input.risk_review_enabled),
      body_policy: bodyPolicy(input.body_policy),
      headers: headersWithAuthScheme(rawHeaders, effectiveScheme),
      disable_cooling: !!input.disable_cooling,
      priority: Number(input.priority) || 0,
      owner_user_id: input.owner_user_id ? String(input.owner_user_id).trim() || null : null,
      created_at: now,
      updated_at: now,
    }
    const models = Array.isArray(input.models) ? normalizeModelRows(input.models) : []
    const keys = Array.isArray(input.api_key_entries) ? normalizeKeyRows(id, input.api_key_entries, now) : []
    return this.repo.createEndpointBundleAsync(rec, models, keys)
  }

  async updateAsync(id, patch = {}) {
    const rec = await this.repo.getHydratedAsync(id)
    if (!rec) return null
    if (patch.name != null) rec.name = String(patch.name).trim().slice(0, 80) || rec.name
    if (patch.disabled != null) rec.disabled = !!patch.disabled
    if (patch.risk_review_enabled !== undefined) rec.risk_review_enabled = riskReviewEnabled(patch.risk_review_enabled)
    if (patch.body_policy !== undefined) rec.body_policy = bodyPolicy(patch.body_policy)
    if (patch.prefix != null) rec.prefix = String(patch.prefix).trim()
    if (patch.kind != null || patch.protocol != null || patch.base_url != null) {
      const preset = resolvePreset(patch.kind ?? rec.kind, {
        ...rec,
        ...patch,
        base_url: patch.base_url != null ? patch.base_url : rec.base_url,
      })
      rec.kind = preset.kind
      rec.protocol = preset.protocol
      rec.base_url = preset.base_url
      if (!/^https?:\/\//i.test(rec.base_url)) {
        throw Object.assign(new Error('base_url must be http(s)'), { code: 'invalid_base_url' })
      }
    }
    rec.headers = mergeUpdatedHeaders(rec.headers, patch)
    if (patch.disable_cooling != null) rec.disable_cooling = !!patch.disable_cooling
    if (patch.priority != null) rec.priority = Number(patch.priority) || 0
    if (Object.prototype.hasOwnProperty.call(patch, 'owner_user_id')) {
      rec.owner_user_id = patch.owner_user_id ? String(patch.owner_user_id).trim() || null : null
    }
    rec.updated_at = nowIso()
    const models = Array.isArray(patch.models) ? normalizeModelRows(patch.models) : null
    return this.repo.updateEndpointBundleAsync(rec, models)
  }

  async removeAsync(id) {
    return this.repo.removeEndpointAsync(id)
  }

  async addKeyAsync(endpointId, input = {}) {
    const ep = await this.repo.getHydratedAsync(endpointId)
    if (!ep) throw Object.assign(new Error('endpoint not found'), { code: 'endpoint_not_found' })
    const api_key = String(input.api_key || '').trim()
    if (api_key.length < 4) throw Object.assign(new Error('api_key too short'), { code: 'key_too_short' })
    return this.repo.insertKeyAsync({
      id: nid('ek_'),
      endpoint_id: endpointId,
      api_key,
      proxy_url: String(input.proxy_url || '').trim(),
      proxy_id: String(input.proxy_id || '').trim(),
      disabled: !!input.disabled,
      cooldown_until: null,
      created_at: nowIso(),
    })
  }

  async removeKeyAsync(id) {
    return this.repo.removeKeyAsync(id)
  }

  async updateKeyAsync(id, patch = {}) {
    return this.repo.updateKeyAsync(id, patch)
  }

  async replaceModelsAsync(endpointId, models = []) {
    return this.repo.replaceModelsAsync(endpointId, normalizeModelRows(models))
  }

  async setKeyCooldownAsync(id, untilIso) {
    await this.repo.setKeyCooldownAsync(id, untilIso)
  }

  async mergeFetchedModelsAsync(endpointId, fetched = []) {
    const ep = await this.repo.getHydratedAsync(endpointId)
    if (!ep) return null
    return this.replaceModelsAsync(endpointId, mergeModelLists(ep.models, fetched))
  }
}

export { API_ENDPOINT_PRESETS, normalizeKind } from '../pool/api-presets.mjs'

export async function fetchUpstreamModels({
  cfg,
  kind,
  protocol,
  base_url,
  api_key,
  proxy_url = '',
  headers = {},
  auth_scheme,
  forward = forwardPanelApi,
} = {}) {
  const preset = resolvePreset(kind, { protocol, base_url })
  const key = String(api_key || '').trim()
  if (key.length < 4) {
    throw Object.assign(new Error('需要上游 key 才能获取模型'), { code: 'key_required' })
  }
  if (!/^https?:\/\//i.test(preset.base_url)) {
    throw Object.assign(new Error('base_url must be http(s)'), { code: 'invalid_base_url' })
  }

  const authHeaders = {
    accept: 'application/json',
    ...upstreamAuthHeaders(preset.protocol, key, {
      ...headers,
      auth_scheme: auth_scheme || headers.auth_scheme || headers.anthropic_apikey_auth_scheme,
    }),
  }

  const models = []
  if (preset.protocol === 'gemini') {
    let pageToken = ''
    let fallbackToV1 = false
    for (let page = 0; page < 8; page++) {
      const upstream = await forward({
        cfg,
        method: 'GET',
        url: geminiModelsUrl(preset.base_url, { pageToken, version: 'v1beta' }),
        headers: authHeaders,
        body: '',
        proxyUrl: proxy_url,
        timeoutMs: 30_000,
      })
      const status = Number(upstream.statusCode) || 502
      const payload = await readApiJson(upstream)
      const isJsonObject = payload != null && typeof payload === 'object'
      if (page === 0 && (!isJsonObject || status === 404 || status === 405)) {
        fallbackToV1 = true
        break
      }
      if (status >= 400) {
        const message = payload?.error?.message || payload?.message || `upstream ${status}`
        throw Object.assign(new Error(String(message).slice(0, 300)), {
          code: 'fetch_models_failed',
          status,
        })
      }
      models.push(...parseUpstreamModels(payload, 'gemini'))
      if (!payload?.nextPageToken) break
      pageToken = String(payload.nextPageToken)
    }
    if (!fallbackToV1) {
      return { kind: preset.kind, protocol: preset.protocol, base_url: preset.base_url, models }
    }
  }

  let afterId = ''
  for (let page = 0; page < 8; page++) {
    const upstream = await forward({
      cfg,
      method: 'GET',
      url: modelsUrl(preset.base_url, { afterId }),
      headers: authHeaders,
      body: '',
      proxyUrl: proxy_url,
      timeoutMs: 30_000,
    })
    const status = Number(upstream.statusCode) || 502
    const payload = await readApiJson(upstream)
    if (status >= 400) {
      const message = payload?.error?.message || payload?.message || `upstream ${status}`
      throw Object.assign(new Error(String(message).slice(0, 300)), {
        code: 'fetch_models_failed',
        status,
      })
    }
    if (payload == null || typeof payload !== 'object') {
      throw Object.assign(new Error('上游 /v1/models 未返回有效的 JSON 模型列表'), {
        code: 'fetch_models_failed',
        status: 502,
      })
    }
    models.push(...parseUpstreamModels(payload, preset.protocol))
    if (!payload?.has_more || !payload?.last_id) break
    afterId = payload.last_id
  }
  return { kind: preset.kind, protocol: preset.protocol, base_url: preset.base_url, models }
}
