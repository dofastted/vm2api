import {
  createContext,
  useContext,
  useLayoutEffect,
  useMemo,
  useRef,
} from 'react'
import {
  keepPreviousData,
  queryOptions,
  useIsMutating,
  useMutation,
  useQueryClient,
  type QueryClient,
  type UseMutationOptions,
} from '@tanstack/react-query'
import { api, isApiError } from '@/lib/api'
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

/** 常规推理态不再降到 1.5s；仅短时交互授权态保持 1.5s，>50 账号时退避到 10s（实时在途由 SSE 推送）。 */
export const GEMINI_AUTH_POLL_MS = 1500
export const GEMINI_NORMAL_POLL_MS = 5000
export const GEMINI_LARGE_POOL_POLL_MS = 10_000
export const GEMINI_LARGE_POOL_THRESHOLD = 50

export function geminiInventoryRefetchInterval(
  status: string,
  inventory?: GeminiInventory
): number | false {
  if (status === 'error') return GEMINI_NORMAL_POLL_MS
  if (!inventory?.available) {
    return inventory?.host_error &&
      TRANSIENT_GEMINI_INVENTORY_ERRORS.has(inventory.host_error)
      ? GEMINI_NORMAL_POLL_MS
      : false
  }
  if (
    inventory.environments.some(
      (environment) => environment.auth_state === 'authorizing'
    )
  ) {
    return GEMINI_AUTH_POLL_MS
  }
  return inventory.environments.length > GEMINI_LARGE_POOL_THRESHOLD
    ? GEMINI_LARGE_POOL_POLL_MS
    : GEMINI_NORMAL_POLL_MS
}

export function geminiInventoryOptions() {
  return queryOptions({
    queryKey: GEMINI_INVENTORY_KEY,
    queryFn: ({ signal }) => api<GeminiInventory>(GEMINI_ROOT, { signal }),
    placeholderData: keepPreviousData,
    refetchOnWindowFocus: false,
    retry: false,
    refetchInterval: (query) =>
      geminiInventoryRefetchInterval(query.state.status, query.state.data),
  })
}

export function geminiResource(id: string) {
  return `${GEMINI_ROOT}/environments/${encodeURIComponent(id)}`
}

export type GeminiProxy = {
  id: string
  label?: string | null
  host?: string | null
  port?: number | string | null
  latency_ms?: number | null
  geo?: {
    ip?: string | null
    country?: string | null
    country_code?: string | null
  } | null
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
      /** `bind_limit_gemini` is present when the server caps Gemini environments per row. */
      config?: { bind_limit_gemini?: number | null }
    }>('/api/panel/proxies', { signal }),
})

const GEMINI_PROXY_KINDS = new Set(['socks5', 'socks5h', 'http'])

export function isGeminiProxy(
  proxy: GeminiProxy,
  options?: { ownerUserId?: string | null; allowFail?: boolean }
) {
  const kind = String(proxy.kind || '')
    .trim()
    .toLowerCase()
  const targetOwner = options?.ownerUserId?.trim() || null
  const proxyOwner = proxy.owner_user_id?.trim() || null
  // Mirror `src/lib/gemini/routes.mjs` (`proxyFor`):
  // - Platform Gemini environments (`targetOwner == null`) may only use platform proxies.
  // - Tenant-owned Gemini environments may use platform proxies OR their own tenant proxies.
  const ownerAllowed = targetOwner
    ? !proxyOwner || proxyOwner === targetOwner
    : !proxyOwner
  return (
    proxy.enabled &&
    GEMINI_PROXY_KINDS.has(kind) &&
    proxy.address_family !== 6 &&
    ownerAllowed &&
    !proxy.blocked_reason &&
    proxy.status !== 'dead' &&
    (options?.allowFail ? true : proxy.status !== 'fail')
  )
}

/** Public proxy address (`host:port`) without ever reading credentials. */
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

/**
 * Human-readable proxy option label for Gemini selectors & summary cards.
 * Shows label (if set), `host:port`, distinct probed exit IP, region, latency,
 * and proxy ID so unlabeled `px-*` entries remain immediately identifiable.
 */
export function geminiProxyOptionLabel(proxy: GeminiProxy): string {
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

/**
 * Gemini seats per proxy row. The cap is the pool's `bind_limit_gemini`; the use
 * is counted from the Gemini inventory itself (nothing is stored on the row).
 */
export type GeminiSeats = {
  limit: number
  /** proxy id -> ids of the Gemini environments on that row */
  use: ReadonlyMap<string, string[]>
  /** environment id -> display name */
  names: ReadonlyMap<string, string>
}

/** `null` when the server reports no cap (older server) or the inventory is missing. */
export function geminiSeats(
  limit: number | null | undefined,
  environments:
    | readonly { id: string; name?: string | null; proxy_id?: string | null }[]
    | null
    | undefined
): GeminiSeats | null {
  const cap = Number(limit)
  if (limit == null || !Number.isInteger(cap) || cap < 1 || !environments) {
    return null
  }
  const use = new Map<string, string[]>()
  const names = new Map<string, string>()
  for (const env of environments) {
    if (env.name) names.set(env.id, env.name)
    const proxyId = env.proxy_id?.trim()
    if (!proxyId) continue
    use.set(proxyId, [...(use.get(proxyId) ?? []), env.id])
  }
  return { limit: cap, use, names }
}

/** One row's Gemini seats: the environments on it, the cap, and what is left. */
export function geminiSeatsOf(proxyId: string, seats: GeminiSeats) {
  const ids = seats.use.get(proxyId) ?? []
  return {
    ids,
    used: ids.length,
    limit: seats.limit,
    free: Math.max(0, seats.limit - ids.length),
  }
}

/**
 * May environment `envId` (omit for a new one) use this row? A free seat, or it
 * already holds one there. Unknown seats keep every row, as before.
 */
export function geminiProxyHasSeat(
  proxyId: string,
  seats: GeminiSeats | null | undefined,
  envId?: string | null
) {
  if (!seats) return true
  const holders = seats.use.get(proxyId) ?? []
  if (envId && holders.includes(envId)) return true
  return holders.length < seats.limit
}

/** Shown when every usable row's Gemini seats are taken. */
export function geminiSeatsFullText(limit: number) {
  return `每条代理的 Gemini 环境名额都已占用（每条 ${limit} 个）。`
}

export function useGeminiBusy() {
  return useIsMutating(mutationFilter) > 0
}

export type GeminiWriteResult = 'success' | 'error' | 'cancelled' | 'unknown'
export type BeginGeminiWrite = (
  action: string
) => (result: GeminiWriteResult, detached?: boolean) => void

export const GeminiWriteContext = createContext<BeginGeminiWrite | undefined>(
  undefined
)

/** 绑定到发起请求的面板实例。库存恢复后新挂载的同 ID 面板无法接收旧实例的结果。 */
export function useGeminiWrite() {
  const begin = useContext(GeminiWriteContext)
  const mounted = useRef(false)
  useLayoutEffect(() => {
    mounted.current = true
    return () => {
      mounted.current = false
    }
  }, [])
  return useMemo<BeginGeminiWrite | undefined>(() => {
    if (!begin) return
    return (action) => {
      const finish = begin(action)
      return (result, detached) => finish(result, detached || !mounted.current)
    }
  }, [begin])
}

type WriteOptions<T, V> = Omit<
  UseMutationOptions<T, Error, V, ReturnType<BeginGeminiWrite> | undefined>,
  'onMutate'
> & {
  write?: string | ((variables: V) => string | undefined)
}

// 使用 mutation 自身的生命周期，组件卸载后逐次 mutate 的回调不会再执行。
export function useTrackedGeminiMutation<T, V>({
  write,
  ...options
}: WriteOptions<T, V>) {
  const begin = useGeminiWrite()
  return useMutation<T, Error, V, ReturnType<BeginGeminiWrite> | undefined>({
    ...options,
    ...(begin && write
      ? {
          onMutate: (variables: V) => {
            const action =
              typeof write === 'function' ? write(variables) : write
            return action ? begin(action) : undefined
          },
          onSettled: async (data, error, variables, finish, context) => {
            try {
              await options.onSettled?.(data, error, variables, finish, context)
            } finally {
              const failed =
                error ||
                (data &&
                  typeof data === 'object' &&
                  'ok' in data &&
                  data.ok === false)
              finish?.(failed ? 'error' : 'success')
            }
          },
        }
      : {}),
  })
}

export function useGeminiMutation<T, V>(options: WriteOptions<T, V>) {
  const client = useQueryClient()
  const mutation = useTrackedGeminiMutation({
    ...options,
    ...mutationFilter,
    networkMode: 'always',
    retry: false,
  })
  return {
    ...mutation,
    mutate: (
      variables: V,
      callbacks?: Parameters<typeof mutation.mutate>[1]
    ) => {
      // The mutation cache marks pending synchronously, including before a UI rerender.
      if (!client.isMutating(mutationFilter))
        mutation.mutate(variables, callbacks)
    },
  }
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
  await client.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
}

export type GeminiTelemetryOverride = boolean | null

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

export function patchGeminiEnvironmentTelemetry(
  id: string,
  telemetry_enabled: GeminiTelemetryOverride
) {
  return api<GeminiEnvironmentMutationResponse>(geminiResource(id), {
    method: 'PATCH',
    body: JSON.stringify({ telemetry_enabled }),
  })
}

export function resetGeminiEnvironmentFingerprint(id: string) {
  return api<GeminiEnvironmentMutationResponse>(
    `${geminiResource(id)}/fingerprint/reset`,
    {
      method: 'POST',
    }
  )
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

/** Generate a clean, backend-compliant environment name without requiring user input. */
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

/** Extract `host` & `port` from the first non-empty proxy line for duplicate lookup. */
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

/**
 * Import a single SOCKS5 / HTTP proxy without binding a Claude/Codex VM,
 * falling back to matching an existing pool entry when the server reports `duplicate`.
 */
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
  if (addedItem?.id) {
    const resolved = pool.find((p) => p.id === addedItem.id) ?? addedItem
    if (!pool.some((p) => p.id === resolved.id)) {
      client.setQueryData<{
        proxies?: GeminiProxy[]
        config?: { bind_limit_gemini?: number | null }
      }>(geminiProxyOptions.queryKey, (current) =>
        current
          ? { ...current, proxies: [...(current.proxies ?? []), resolved] }
          : { proxies: [resolved] }
      )
    }
    if (!isGeminiProxy(resolved)) {
      throw new Error(
        '该代理不可用于 Gemini（仅支持启用的 IPv4 或域名 SOCKS5 / HTTP 平台代理）。'
      )
    }
    if (!geminiProxyHasSeat(resolved.id, seats, createdId)) {
      throw new Error('该代理的 Gemini 环境名额已满，请更换代理。')
    }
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
    if (!isGeminiProxy(existing)) {
      throw new Error(
        '该代理已在池中，但当前不可用于 Gemini（需启用的 IPv4 或域名 SOCKS5 / HTTP 平台代理）。'
      )
    }
    if (!geminiProxyHasSeat(existing.id, seats, createdId)) {
      throw new Error('该代理已在池中，但 Gemini 环境名额已满。')
    }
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

export function rebindGeminiProxy(id: string, proxyId: string) {
  return api<GeminiEnvironment>(`${geminiResource(id)}/proxy`, {
    method: 'PUT',
    body: JSON.stringify({ proxy_id: proxyId }),
  })
}

export type GeminiOAuthDraft = {
  id: string
  proxyId: string
}

/**
 * Idempotently ensure a Gemini OAuth environment exists (reusing `draft.id`
 * on retry and rebinding proxy if changed). The Google login itself runs in the
 * environment's agy CLI terminal, which the caller opens afterwards.
 */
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
  gemini_payload_source_missing: '缺少 Antigravity 签名载荷安装源。',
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
