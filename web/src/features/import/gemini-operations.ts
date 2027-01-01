import {
  keepPreviousData,
  queryOptions,
  useIsMutating,
  useMutation,
  useQueryClient,
  type QueryClient,
  type UseMutationOptions,
} from '@tanstack/react-query'
import type { ProxyBindingInfo } from '@/types/panel-proxy'
import type { ProxyGeo } from '@/types/panel-vm'
import { api, isApiError } from '@/lib/api'
import { untilNextPoll } from '@/lib/query-poll'
import {
  bindingReason,
  seatUsage,
  verifyProxy,
} from '@/features/proxies/proxy-binding'
import { PROXIES_QUERY_KEY } from '@/features/proxies/queries'
import type { GeminiOAuthImportPayload } from './gemini-account-import'
import type { GeminiEnvironment, GeminiInventory } from './gemini-environments'

export const GEMINI_ROOT = '/api/panel/gemini'
export const GEMINI_INVENTORY_KEY = ['panel', 'gemini-environments'] as const
const mutationFilter = { mutationKey: ['panel', 'gemini-operation'] }

const TRANSIENT_GEMINI_INVENTORY_ERRORS = new Set([
  'gemini_host_timeout',
  'gemini_host_socket_refused',
  'gemini_host_socket_missing',
])

export const GEMINI_AUTH_POLL_MS = 1500
export const GEMINI_NORMAL_POLL_MS = 5000

export function geminiInventoryRefetchInterval(
  status: string,
  inventory?: GeminiInventory,
  normalPollMs = GEMINI_NORMAL_POLL_MS
): number | false {
  if (status === 'error') return normalPollMs
  if (!inventory?.available) {
    return inventory?.host_error &&
      TRANSIENT_GEMINI_INVENTORY_ERRORS.has(inventory.host_error)
      ? normalPollMs
      : false
  }
  if (
    inventory.environments.some(
      (environment) => environment.auth_state === 'authorizing'
    )
  ) {
    return GEMINI_AUTH_POLL_MS
  }
  return normalPollMs
}

export function geminiInventoryOptions(normalPollMs = GEMINI_NORMAL_POLL_MS) {
  return queryOptions({
    queryKey: GEMINI_INVENTORY_KEY,
    queryFn: ({ signal }) => api<GeminiInventory>(GEMINI_ROOT, { signal }),
    placeholderData: keepPreviousData,
    refetchOnWindowFocus: false,
    retry: false,
    refetchInterval: ({ state }) => {
      const interval = geminiInventoryRefetchInterval(
        state.status,
        state.data,
        normalPollMs
      )
      return interval && untilNextPoll(state, interval)
    },
  })
}

export function geminiResource(id: string) {
  return `${GEMINI_ROOT}/environments/${encodeURIComponent(id)}`
}

export type GeminiProxy = ProxyBindingInfo & {
  id: string
  label?: string | null
  host?: string | null
  port?: number | string | null
  latency_ms?: number | null
  geo?: ProxyGeo | null
  geo_v6?: ProxyGeo | null
  enabled: boolean
  kind: string
  address_family?: number | null
  status: string
  owner_user_id?: string | null
  blocked_reason?: string | null
}

export const geminiProxyOptions = queryOptions({
  queryKey: PROXIES_QUERY_KEY,
  queryFn: ({ signal }) =>
    api<{
      proxies: GeminiProxy[]
      config?: {
        bind_limit?: number | null
        degraded_pool_ids?: string[]
      }
    }>('/api/panel/proxies', { signal }),
})

const GEMINI_PROXY_KINDS = new Set(['socks5', 'socks5h', 'http'])

export function geminiProxyReason(
  proxy: GeminiProxy,
  options?: {
    ownerUserId?: string | null
    allowFail?: boolean
    seats?: GeminiSeats | null
    envId?: string | null
  }
) {
  const kind = String(proxy.kind || '')
    .trim()
    .toLowerCase()
  const targetOwner = options?.ownerUserId?.trim() || null
  const proxyOwner = proxy.owner_user_id?.trim() || null
  const ownerAllowed = targetOwner
    ? !proxyOwner || proxyOwner === targetOwner
    : !proxyOwner
  if (!ownerAllowed || kind === 'local') return 'hidden'
  const usage = geminiSeatsOf(proxy, options?.seats)
  const current = options?.envId && usage?.ids.includes(options.envId)
  if (!current && !options?.allowFail && proxy.eligibility?.gemini)
    return bindingReason(proxy, 'gemini')
  if (proxy.address_family === 6) return '不支持 IPv6'
  if (!GEMINI_PROXY_KINDS.has(kind)) return '协议不支持'
  if (proxy.blocked_reason) return '出口受限'
  if (!proxy.enabled) return '已停用'
  if (
    proxy.status === 'dead' ||
    (!options?.allowFail && proxy.status === 'fail')
  )
    return '不通'
  if (!current && !options?.allowFail && usage) {
    if (usage.used === null) return '名额未知'
    if (!usage.free) return '名额已满'
  }
}

export function isGeminiProxy(...args: Parameters<typeof geminiProxyReason>) {
  return !geminiProxyReason(...args)
}

export function geminiProxyAddress(
  proxy: Pick<GeminiProxy, 'host' | 'port'> | null | undefined
): string | null {
  const rawHost = String(proxy?.host || '').trim()
  if (!rawHost) return null
  const host =
    rawHost.includes(':') && !rawHost.startsWith('[') ? `[${rawHost}]` : rawHost
  const port = proxy?.port
  return port != null && String(port).trim() !== '' ? `${host}:${port}` : host
}

export function geminiProxyOptionLabel(proxy: Partial<GeminiProxy>): string {
  const parts: string[] = []
  const id = String(proxy.id || '').trim()
  const label = String(proxy.label || '').trim()
  const rawHost = String(proxy.host || '').trim()
  const address = geminiProxyAddress(proxy)
  const exitIp = String(proxy.geo?.ip || '').trim()
  const region = String(
    proxy.geo?.country_code || proxy.geo?.country || ''
  ).trim()
  const latency =
    proxy.latency_ms != null && Number.isFinite(Number(proxy.latency_ms))
      ? `${Math.round(Number(proxy.latency_ms))}ms`
      : ''

  if (label && label !== id) parts.push(label)
  if (address && address !== label) parts.push(address)
  if (exitIp && exitIp !== rawHost && exitIp !== address && exitIp !== label) {
    parts.push(`出口 ${exitIp}`)
  }
  if (region) parts.push(region)
  if (latency) parts.push(latency)
  if (id && !parts.includes(id)) parts.push(id)
  return parts.join(' · ') || id
}

export type GeminiSeats = {
  limit: number
  use: ReadonlyMap<string, string[]>
  inactive: ReadonlyMap<string, string[]>
  names: ReadonlyMap<string, string>
}

export function geminiSeats(
  limit: number | null | undefined,
  environments:
    | readonly {
        id: string
        name?: string | null
        proxy_id?: string | null
        auth_state?: string
      }[]
    | null
    | undefined
): GeminiSeats | null {
  const cap = Number(limit)
  if (limit == null || !Number.isInteger(cap) || cap < 1 || !environments) {
    return null
  }
  const use = new Map<string, string[]>()
  const inactive = new Map<string, string[]>()
  const names = new Map<string, string>()
  for (const env of environments) {
    if (env.name) names.set(env.id, env.name)
    const proxyId = env.proxy_id?.trim()
    if (!proxyId) continue
    const group = env.auth_state === 'disabled' ? inactive : use
    group.set(proxyId, [...(group.get(proxyId) ?? []), env.id])
  }
  return { limit: cap, use, inactive, names }
}

export function geminiSeatsOf(
  proxy: ProxyBindingInfo & { id?: string },
  seats?: GeminiSeats | null
) {
  const reported = proxy.seats?.gemini
  const ids = seats?.use.get(proxy.id || '') ?? []
  if (reported) return { ids, ...seatUsage(reported) }
  if (!seats) return null
  return { ids, ...seatUsage({ used: ids.length, limit: seats.limit }) }
}

export function geminiSeatsFullText(limit: number) {
  return `每条代理的 Gemini 环境名额都已占用（每条 ${limit} 个）。`
}

export function geminiBatchProxyIds(
  chosenId: string,
  rows: readonly GeminiProxy[],
  count: number,
  seats: GeminiSeats | null | undefined,
  dedicatedIds: readonly string[] = []
): (string | null)[] {
  const chosen = rows.find((proxy) => proxy.id === chosenId)
  if (!chosen || bindingReason(chosen, 'gemini'))
    return Array.from({ length: count }, () => null)
  if (!seats && !chosen.seats?.gemini)
    return Array.from({ length: count }, () => chosenId)
  const others = rows.filter(
    (proxy) => proxy.id !== chosenId && !dedicatedIds.includes(proxy.id)
  )
  const out: (string | null)[] = []
  for (const proxy of [chosen, ...others]) {
    if (bindingReason(proxy, 'gemini')) continue
    const usage = geminiSeatsOf(proxy, seats)
    if (!usage?.free) continue
    for (let taken = 0; taken < usage.free && out.length < count; taken += 1) {
      out.push(proxy.id)
    }
  }
  while (out.length < count) out.push(null)
  return out
}

export function useGeminiBusy() {
  return useIsMutating(mutationFilter) > 0
}

export function useGeminiMutation<T, V>(
  options: UseMutationOptions<T, Error, V>
) {
  const client = useQueryClient()
  const mutation = useMutation({
    ...options,
    ...mutationFilter,
    networkMode: 'always',
    retry: false,
  })
  return {
    ...mutation,
    mutate: (variables: V) => {
      if (!client.isMutating(mutationFilter)) mutation.mutate(variables)
    },
  }
}

export function trackVmWrite<T>(client: QueryClient, run: () => Promise<T>) {
  const started = run()
  return client
    .getMutationCache()
    .build<T, Error, void, unknown>(client, {
      mutationFn: () => started,
      meta: { vmWrite: true },
      networkMode: 'always',
      retry: false,
    })
    .execute()
}

export async function syncGeminiEnvironment(
  client: QueryClient,
  environment: GeminiEnvironment
) {
  await client.cancelQueries({ queryKey: GEMINI_INVENTORY_KEY })
  client.setQueryData<GeminiInventory>(
    GEMINI_INVENTORY_KEY,
    (inventory) =>
      inventory && {
        ...inventory,
        environments: inventory.environments.map((item) =>
          item.id === environment.id ? environment : item
        ),
      }
  )
  await Promise.all([
    client.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY }),
    client.invalidateQueries({ queryKey: PROXIES_QUERY_KEY }),
  ])
}

export type GeminiEnvironmentMutationResponse =
  | GeminiEnvironment
  | {
      ok?: boolean
      environment?: GeminiEnvironment | null
    }

export type GeminiUsageProbeResponse = {
  ok?: boolean
  id?: string
  source?: string
  environment?: GeminiEnvironment | null
  probe?: Record<string, unknown> | null
}

export function unwrapGeminiEnvironment(
  payload:
    | GeminiEnvironmentMutationResponse
    | GeminiUsageProbeResponse
    | null
    | undefined
): GeminiEnvironment | null {
  if (!payload || typeof payload !== 'object') return null
  if ('environment' in payload) {
    return payload.environment &&
      typeof payload.environment === 'object' &&
      typeof payload.environment.id === 'string'
      ? payload.environment
      : null
  }
  if ('probe' in payload) return null
  if ('id' in payload && typeof payload.id === 'string') {
    return payload as GeminiEnvironment
  }
  return null
}

export function probeGeminiEnvironmentUsage(id: string) {
  return api<GeminiUsageProbeResponse>(`${geminiResource(id)}/usage`, {
    method: 'POST',
  })
}

export type GeminiEnableResponse = {
  enabled?: boolean
  already_enabled?: boolean
  environment?: GeminiEnvironment | null
}

export function enableGeminiEnvironment(id: string) {
  return api<GeminiEnableResponse>(`${geminiResource(id)}/enable`, {
    method: 'POST',
  })
}

export type GeminiCredentialJsonResponse = {
  id: string
  slot_code?: string | null
  auth_method: string
  format: string
  has_refresh_token: boolean
  credential: Record<string, unknown>
}

export function fetchGeminiCredentialJson(id: string) {
  return api<GeminiCredentialJsonResponse>(
    `${geminiResource(id)}/credential-json`,
    {
      method: 'GET',
      cache: 'no-store',
    }
  )
}

export function buildGeminiCredentialFilename(
  slotCode?: string | null,
  envId?: string | null
): string {
  const raw = String(slotCode || envId || 'slot')
    .trim()
    .replace(/[^A-Za-z0-9._-]+/g, '-')
    .replace(/^-+|-+$/g, '')
  const slug = raw || 'slot'
  return slug.toLowerCase().startsWith('gemini-')
    ? `${slug}-credential.json`
    : `gemini-${slug}-credential.json`
}

export function triggerGeminiCredentialJsonDownload(
  payload: GeminiCredentialJsonResponse,
  fallbackId?: string
): string {
  const filename = buildGeminiCredentialFilename(
    payload.slot_code,
    payload.id || fallbackId
  )
  const text = `${JSON.stringify(payload.credential, null, 2)}\n`
  const url = URL.createObjectURL(
    new Blob([text], { type: 'application/json;charset=utf-8' })
  )
  const anchor = document.createElement('a')
  anchor.href = url
  anchor.download = filename
  anchor.click()
  URL.revokeObjectURL(url)
  return filename
}

export function fetchGeminiPackage(id: string) {
  return api<Record<string, unknown>>(`${geminiResource(id)}/package`, {
    method: 'GET',
    cache: 'no-store',
  })
}

export function reauthorizeGeminiWithRt(
  id: string,
  oauthAccount: GeminiOAuthImportPayload
) {
  return api<GeminiEnvironment>(`${geminiResource(id)}/authorization`, {
    method: 'PUT',
    body: JSON.stringify({
      mode: 'refresh_token',
      oauth_account: oauthAccount,
    }),
  })
}

export type GeminiError = {
  code?: string
  message: string
  detail?: string | null
  upstream_reason?: string | null
  validation_url?: string | null
  appeal_url?: string | null
}

export function geminiError(error: unknown, fallback: string): GeminiError {
  return isApiError(error)
    ? { code: error.code, message: error.message || fallback }
    : { message: fallback }
}

export function defaultGeminiEnvName(
  proxy?: Pick<GeminiProxy, 'id' | 'label' | 'host' | 'port'> | null,
  suggestedName?: string | null
): string {
  const suggested = String(suggestedName || '').trim()
  if (suggested) return suggested.slice(0, 80)

  const rawHint = String(
    proxy?.label || geminiProxyAddress(proxy) || proxy?.id || ''
  ).trim()
  const slug = rawHint
    .replace(/[^\p{L}\p{N}._-]+/gu, '-')
    .replace(/^-+|-+$/g, '')
    .slice(0, 32)
  const now = new Date()
  const pad = (n: number) => String(n).padStart(2, '0')
  const stamp = `${pad(now.getMonth() + 1)}${pad(now.getDate())}-${pad(now.getHours())}${pad(now.getMinutes())}${pad(now.getSeconds())}`
  const base = slug ? `gemini-${slug}-${stamp}` : `gemini-${stamp}`
  return base.slice(0, 80)
}

export function parseGeminiProxyHint(
  text: string
): { host: string; port: string } | null {
  const line =
    String(text || '')
      .split(/\r?\n/)
      .map((s) => s.trim())
      .find(Boolean) || ''
  if (!line) return null
  try {
    if (/^(socks5h?|http):\/\//i.test(line)) {
      const url = new URL(line)
      return {
        host: url.hostname.replace(/^\[|\]$/g, ''),
        port: url.port || (url.protocol === 'http:' ? '80' : '1080'),
      }
    }
    const bracketed = line.match(/^(\[[^\]]+\]):(\d+)/)
    if (bracketed) {
      const url = new URL(`socks5://${bracketed[1]}:${bracketed[2]}`)
      return { host: url.hostname.slice(1, -1), port: url.port }
    }
  } catch {
    return null
  }
  const parts = line.split(':')
  if (parts.length >= 2 && parts[0] && /^\d+$/.test(parts[1])) {
    return { host: parts[0], port: parts[1] }
  }
  return null
}

type ProxyImportResponse = {
  added?: number
  skipped?: number
  items?: GeminiProxy[]
  skip_details?: Array<{ line?: string; reason?: string }>
}

export async function importGeminiProxyText({
  client,
  text,
  seats,
  createdId,
}: {
  client: QueryClient
  text: string
  seats?: GeminiSeats | null
  createdId?: string | null
}): Promise<{ proxy: GeminiProxy; reused: boolean }> {
  const trimmed = text.trim()
  if (!trimmed) {
    throw new Error('请先粘贴 SOCKS5 或 HTTP 代理地址。')
  }
  const resp = await api<ProxyImportResponse>('/api/panel/proxies/import', {
    method: 'POST',
    body: JSON.stringify({ text: trimmed }),
  })
  await client.invalidateQueries({ queryKey: ['panel', 'proxies'] })

  let pool: GeminiProxy[] = []
  try {
    const refreshed = await client.fetchQuery({
      ...geminiProxyOptions,
      staleTime: 0,
    })
    pool = refreshed?.proxies ?? []
  } catch {
    pool =
      client.getQueryData<{ proxies: GeminiProxy[] }>(
        geminiProxyOptions.queryKey
      )?.proxies ?? []
  }

  const addedItem = resp.items?.[0]
  function verifyImported(proxy: GeminiProxy) {
    const reason = geminiProxyReason(proxy, { seats, envId: createdId })
    if (!reason) return
    if (reason === 'hidden') throw new Error('该代理不可用于 Gemini。')
    if (!proxy.eligibility?.gemini && reason === '名额已满')
      throw new Error('该代理的 Gemini 环境名额已满，请更换代理。')
    throw new Error(reason)
  }
  if (addedItem?.id) {
    const resolved = pool.find((p) => p.id === addedItem.id) ?? addedItem
    if (!pool.some((p) => p.id === resolved.id)) {
      client.setQueryData<{
        proxies?: GeminiProxy[]
        config?: { bind_limit?: number | null }
      }>(geminiProxyOptions.queryKey, (current) =>
        current
          ? { ...current, proxies: [...(current.proxies ?? []), resolved] }
          : { proxies: [resolved] }
      )
    }
    verifyImported(resolved)
    return { proxy: resolved, reused: false }
  }

  const hint = parseGeminiProxyHint(trimmed)
  const existing = hint
    ? pool.find((p) => {
        const host = String(p.host || '')
          .replace(/^\[|\]$/g, '')
          .toLowerCase()
        const port = String(p.port ?? '').trim()
        return host === hint.host.toLowerCase() && port === hint.port
      })
    : undefined

  if (existing) {
    verifyImported(existing)
    return { proxy: existing, reused: true }
  }

  const reason = resp.skip_details?.[0]?.reason
  if (reason === 'duplicate') {
    throw new Error('该代理已在池中，但未在当前可用 Gemini 代理列表中找到。')
  }
  throw new Error(
    reason
      ? `未能导入代理（${reason}），请检查格式。`
      : '未能导入代理，请检查格式。'
  )
}

export async function rebindGeminiProxy(id: string, proxyId: string) {
  const updated = await api<GeminiEnvironment>(`${geminiResource(id)}/proxy`, {
    method: 'PUT',
    body: JSON.stringify({ proxy_id: proxyId }),
  })
  verifyProxy(proxyId, updated?.proxy_id)
  return updated
}

export type GeminiOAuthDraft = {
  id: string
  proxyId: string
}

export async function ensureGeminiOAuthImport({
  client,
  proxy,
  draft,
  onDraft,
}: {
  client: QueryClient
  proxy: GeminiProxy
  draft: GeminiOAuthDraft | null
  onDraft: (next: GeminiOAuthDraft) => void
}): Promise<{ environmentId: string; proxyId: string }> {
  let envId = draft?.id ?? null
  if (envId) {
    if (draft!.proxyId !== proxy.id) {
      const rebound = await rebindGeminiProxy(envId, proxy.id)
      onDraft({ id: envId, proxyId: proxy.id })
      if (rebound && typeof rebound === 'object' && 'id' in rebound) {
        client.setQueryData<GeminiInventory>(
          GEMINI_INVENTORY_KEY,
          (current) =>
            current && {
              ...current,
              environments: current.environments.map((item) =>
                item.id === rebound.id ? rebound : item
              ),
            }
        )
      }
    }
  } else {
    const environment = await api<GeminiEnvironment>(
      `${GEMINI_ROOT}/environments`,
      {
        method: 'POST',
        body: JSON.stringify({
          name: defaultGeminiEnvName(proxy),
          proxy_id: proxy.id,
          auth_method: 'oauth',
          telemetry_enabled: null,
        }),
      }
    )
    verifyProxy(proxy.id, environment?.proxy_id)
    envId = environment.id
    onDraft({ id: envId, proxyId: proxy.id })
    client.setQueryData<GeminiInventory>(
      GEMINI_INVENTORY_KEY,
      (current) =>
        current && {
          ...current,
          payload_state: 'installed',
          environments: [...current.environments, environment],
        }
    )
  }

  return { environmentId: envId, proxyId: proxy.id }
}

export const PAYLOAD_ISSUES = {
  gemini_public_key_missing: '缺少 Gemini 发行公钥。',
  gemini_payload_source_missing:
    '尚未安装 CRAGGemini 内核，订阅后请到「设置 › Google › 宿主」下载安装。',
  gemini_agy_missing: '缺少 Antigravity CLI（agy）。',
  gemini_payload_incomplete: 'Antigravity 签名载荷不完整或不可执行。',
  gemini_payload_invalid: 'Gemini 载荷校验失败，请检查宿主服务日志。',
  gemini_payload_not_installed: '请先在宿主机安装签名载荷。',
  gemini_release_not_configured: '缺少 CRAGGemini 发行授权配置。',
  gemini_release_invalid: 'CRAGGemini 发行授权配置无效，请联系部署管理员。',
  gemini_release_payload_mismatch: 'CRAGGemini 发行授权配置与签名载荷不匹配。',
}

export function geminiPayloadIssue(inventory?: GeminiInventory) {
  if (inventory?.payload_issue) return PAYLOAD_ISSUES[inventory.payload_issue]
  if (inventory?.payload_state === 'invalid')
    return PAYLOAD_ISSUES.gemini_payload_invalid
  if (inventory?.payload_state === 'not_configured')
    return '缺少签名载荷安装源或发行公钥。'
  if (
    inventory?.available &&
    (!inventory.payload_state || inventory.payload_state === 'unknown')
  )
    return '宿主未报告可识别的载荷状态，请对齐版本。'
  return null
}
