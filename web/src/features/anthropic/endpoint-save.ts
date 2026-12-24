import type {
  ApiEndpoint,
  ApiEndpointsPayload,
} from '@/types/panel-api-endpoints'

export const DEFAULT_URL = 'https://api.anthropic.com'
export const DIRECT = '__direct__'
export type ApiProtocol = 'anthropic' | 'openai' | 'gemini'
export const API_DEFAULTS = {
  anthropic: { baseUrl: DEFAULT_URL, authScheme: 'x_api_key' },
  openai: {
    baseUrl: 'https://api.openai.com',
    authScheme: 'authorization_bearer',
  },
  gemini: {
    baseUrl: 'https://generativelanguage.googleapis.com',
    authScheme: 'x_goog_api_key',
  },
} as const

export type AuthScheme = 'x_api_key' | 'authorization_bearer' | 'x_goog_api_key'

/** 地址如何处理调用方正文：`caller` 原样转发（默认），`persona` 套用配置的人设。 */
export type BodyPolicy = 'persona' | 'caller'

export function asBodyPolicy(value: unknown): BodyPolicy {
  return value === 'persona' ? 'persona' : 'caller'
}

export const DEFAULT_MAX_CONCURRENCY = '20'
export const MAX_CONCURRENCY_ERR = '并发上限必须是 1 到 1024 的整数'

export function parseMaxConcurrency(raw: string): number | null {
  const text = raw.trim()
  const n = Number(text)
  return /^\d+$/.test(text) && n >= 1 && n <= 1024 ? n : null
}

export function endpointBodyPolicyRequest(
  storedId: string,
  bodyPolicy: BodyPolicy
): { method: 'PATCH'; path: string; body: { body_policy: BodyPolicy } } {
  return {
    method: 'PATCH',
    path: `/api/panel/api-endpoints/${encodeURIComponent(storedId)}`,
    body: { body_policy: bodyPolicy },
  }
}

export function endpointDeleteRequest(item: EndpointDraft) {
  if (!item.storedId) return null
  return {
    method: 'DELETE' as const,
    path: `/api/panel/api-endpoints/${encodeURIComponent(item.storedId)}`,
    storedId: item.storedId,
  }
}

export function removeEndpointRow(
  rows: EndpointDraft[],
  id: string,
  fresh: (protocol: ApiProtocol) => EndpointDraft
) {
  const target = rows.find((row) => row.id === id)
  if (!target) return rows
  const remaining = rows.filter((row) => row.id !== id)
  const kind = target.protocol ?? 'anthropic'
  if (!remaining.some((row) => (row.protocol ?? 'anthropic') === kind)) {
    remaining.push(fresh(kind))
  }
  return remaining
}

export function patchCachedApiEndpoint(
  payload: ApiEndpointsPayload | undefined,
  saved: ApiEndpoint | undefined
): ApiEndpointsPayload | undefined {
  if (!payload || !saved?.id) return payload
  const items = payload.items || []
  const exists = items.some((entry) => entry.id === saved.id)
  return {
    ...payload,
    items: exists
      ? items.map((entry) => (entry.id === saved.id ? saved : entry))
      : [...items, saved],
  }
}

export type StoredApiKeyEntry = {
  id?: string
  key_suffix?: string
  proxy_id?: string
  disabled?: boolean
  cooldown_until?: number | string | null
}

export type ActiveKeyCooldown = {
  keyId: string
  keySuffix: string
  untilMs: number
  label: string
}

export function parseCooldownUntilMs(
  value: number | string | null | undefined
): number | null {
  if (typeof value === 'number')
    return Number.isFinite(value) && value > 0 ? value : null
  if (typeof value === 'string') {
    const trimmed = value.trim()
    if (!trimmed) return null
    const asNum = Number(trimmed)
    if (Number.isFinite(asNum) && asNum > 0) return asNum
    const parsed = Date.parse(trimmed)
    return Number.isFinite(parsed) && parsed > 0 ? parsed : null
  }
  return null
}

export function formatRemainingCooldown(
  untilMs: number,
  now = Date.now()
): string {
  const diffSec = Math.max(1, Math.ceil((untilMs - now) / 1000))
  if (diffSec < 60) return `${diffSec} 秒后恢复`
  const mins = Math.ceil(diffSec / 60)
  return `约 ${mins} 分钟后恢复`
}

export function activeKeyCooldowns(
  entries: readonly StoredApiKeyEntry[] | undefined | null,
  now = Date.now()
): ActiveKeyCooldown[] {
  if (!Array.isArray(entries)) return []
  const out: ActiveKeyCooldown[] = []
  for (const entry of entries) {
    if (!entry || entry.disabled) continue
    const untilMs = parseCooldownUntilMs(entry.cooldown_until)
    if (untilMs == null || untilMs <= now) continue
    const keySuffix = String(entry.key_suffix || '').trim()
    const prefix = keySuffix ? `…${keySuffix} ` : ''
    out.push({
      keyId: String(entry.id || ''),
      keySuffix,
      untilMs,
      label: `${prefix}冷却中 · ${formatRemainingCooldown(untilMs, now)}`,
    })
  }
  return out
}

/** 载入时的服务端值；保存已存地址只发和它不同的字段。 */
export type StoredSnapshot = {
  protocol?: ApiProtocol
  riskReviewEnabled?: boolean
  bodyPolicy?: BodyPolicy
  maxConcurrency?: string
  baseUrl: string
  authScheme: AuthScheme
  proxyId: string
  headers?: Record<string, string>
}

export type EndpointDraft = {
  protocol?: ApiProtocol
  riskReviewEnabled?: boolean
  bodyPolicy?: BodyPolicy
  /** 输入框原文，保存时才转成数字。 */
  maxConcurrency?: string
  fetchedModels?: string[]
  savedModels?: string[]
  keyEntries?: StoredApiKeyEntry[]
  id: string
  storedId?: string
  keyId?: string
  baseUrl: string
  authScheme: AuthScheme
  apiKey: string
  proxyId: string
  stored?: StoredSnapshot
}

type StoredItem = {
  id: string
  protocol?: ApiProtocol
  risk_review_enabled?: boolean
  body_policy?: string
  max_concurrency?: number
  base_url?: string
  auth_scheme?: string
  headers?: Record<string, string>
  api_key_entries?: StoredApiKeyEntry[]
  models?: { id?: string; name?: string; alias?: string }[]
}
export function draftFromStored(item: StoredItem): EndpointDraft {
  const key =
    item.api_key_entries?.find((entry) => !entry.disabled) ||
    item.api_key_entries?.[0]
  const protocol: ApiProtocol =
    item.protocol === 'openai' || item.protocol === 'gemini'
      ? item.protocol
      : 'anthropic'
  const authScheme: AuthScheme =
    protocol === 'openai'
      ? 'authorization_bearer'
      : protocol === 'gemini'
        ? item.auth_scheme === 'authorization_bearer' ||
          item.auth_scheme === 'x_api_key'
          ? item.auth_scheme
          : 'x_goog_api_key'
        : item.auth_scheme === 'authorization_bearer'
          ? 'authorization_bearer'
          : 'x_api_key'
  const stored: StoredSnapshot = {
    protocol,
    riskReviewEnabled: item.risk_review_enabled === true,
    bodyPolicy: asBodyPolicy(item.body_policy),
    maxConcurrency: String(item.max_concurrency ?? DEFAULT_MAX_CONCURRENCY),
    baseUrl: item.base_url || API_DEFAULTS[protocol].baseUrl,
    authScheme,
    proxyId: key?.proxy_id || DIRECT,
    headers: item.headers,
  }
  const existingModels = (item.models || [])
    .map((m) => (m.alias || m.name || m.id || '').trim())
    .filter(Boolean)
  return {
    id: item.id,
    storedId: item.id,
    keyId: key?.id || '',
    keyEntries: item.api_key_entries,
    apiKey: '',
    savedModels: existingModels,
    ...stored,
    stored,
  }
}

function kindOf(baseUrl: string, protocol: ApiProtocol) {
  if (protocol === 'anthropic' && baseUrl === DEFAULT_URL) return 'claude'
  if (protocol === 'openai' && baseUrl === API_DEFAULTS.openai.baseUrl)
    return 'openai'
  if (protocol === 'gemini' && baseUrl === API_DEFAULTS.gemini.baseUrl)
    return 'gemini'
  return 'custom'
}

export function endpointModelRequest(item: EndpointDraft) {
  const protocol = item.protocol || 'anthropic'
  const baseUrl = item.baseUrl.trim() || API_DEFAULTS[protocol].baseUrl
  const saved = item.stored
  const apiKey = item.apiKey.trim()
  const proxyChanged = item.proxyId !== saved?.proxyId
  const apply =
    !!item.storedId &&
    !!saved &&
    !apiKey &&
    !proxyChanged &&
    baseUrl === saved.baseUrl &&
    protocol === saved.protocol &&
    item.authScheme === saved.authScheme
  const path = '/api/panel/api-endpoints'
  return {
    apply,
    path: apply
      ? `${path}/${encodeURIComponent(item.storedId!)}/fetch-models`
      : `${path}/fetch-models`,
    body: apply
      ? { key_id: item.keyId }
      : {
          kind: kindOf(baseUrl, protocol),
          protocol,
          base_url: baseUrl,
          api_key: apiKey,
          key_id: item.keyId,
          auth_scheme: item.authScheme,
          headers: saved?.headers,
          ...(proxyChanged
            ? { proxy_id: item.proxyId === DIRECT ? '' : item.proxyId }
            : {}),
        },
  }
}

/**
 * 新地址整条创建；已存地址只发密钥和改过的字段。后端 PATCH 对 name / models
 * 是整体覆盖，因此只发送 fetched_models 让服务端合并，不覆盖名称或已有别名。
 */
export function endpointSaveRequest(
  item: EndpointDraft,
  model: string
): { method: 'POST' | 'PATCH'; path: string; body: Record<string, unknown> } {
  const protocol = item.protocol || 'anthropic'
  const baseUrl = item.baseUrl.trim() || API_DEFAULTS[protocol].baseUrl
  const apiKey = item.apiKey.trim()
  const proxyId = item.proxyId === DIRECT ? '' : item.proxyId
  const maxConcurrency = parseMaxConcurrency(
    item.maxConcurrency ?? DEFAULT_MAX_CONCURRENCY
  )
  if (maxConcurrency == null) throw new Error(MAX_CONCURRENCY_ERR)
  if (!item.storedId) {
    const names = item.fetchedModels?.length
      ? item.fetchedModels
      : model.trim()
        ? [model.trim()]
        : []
    if (!names.length) throw new Error('先获取模型或填写模型再保存')
    return {
      method: 'POST',
      path: '/api/panel/api-endpoints',
      body: {
        kind: kindOf(baseUrl, protocol),
        protocol,
        ...(protocol === 'anthropic'
          ? {
              risk_review_enabled: item.riskReviewEnabled === true,
              body_policy: asBodyPolicy(item.bodyPolicy),
            }
          : {}),
        name: baseUrl,
        base_url: baseUrl,
        auth_scheme: item.authScheme,
        proxy_id: proxyId,
        max_concurrency: maxConcurrency,
        key_id: item.keyId || '',
        api_key: apiKey,
        models: names.map((name) => ({ name, alias: name })),
        api_key_entries: apiKey ? [{ api_key: apiKey }] : [],
      },
    }
  }
  const was = item.stored
  const body: Record<string, unknown> = { key_id: item.keyId || '' }
  if (apiKey) body.api_key = apiKey
  if (
    protocol === 'anthropic' &&
    item.riskReviewEnabled !== undefined &&
    (!was || item.riskReviewEnabled !== (was.riskReviewEnabled === true))
  )
    body.risk_review_enabled = item.riskReviewEnabled
  if (
    protocol === 'anthropic' &&
    item.bodyPolicy !== undefined &&
    (!was || asBodyPolicy(item.bodyPolicy) !== asBodyPolicy(was.bodyPolicy))
  )
    body.body_policy = asBodyPolicy(item.bodyPolicy)
  if (
    item.maxConcurrency !== undefined &&
    String(maxConcurrency) !== was?.maxConcurrency
  )
    body.max_concurrency = maxConcurrency
  if (!was || item.proxyId !== was.proxyId) body.proxy_id = proxyId
  if (!was || item.authScheme !== was.authScheme)
    body.auth_scheme = item.authScheme
  if (
    was &&
    (baseUrl !== was.baseUrl || protocol !== (was.protocol || 'anthropic'))
  ) {
    body.kind = kindOf(baseUrl, protocol)
    body.base_url = baseUrl
    if (protocol !== (was.protocol || 'anthropic')) body.protocol = protocol
  }
  if (item.fetchedModels?.length) {
    body.fetched_models = item.fetchedModels.map((name) => ({
      name,
      alias: name,
    }))
  }
  return {
    method: 'PATCH',
    path: `/api/panel/api-endpoints/${encodeURIComponent(item.storedId)}`,
    body,
  }
}
