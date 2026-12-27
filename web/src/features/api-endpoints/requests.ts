import type {
  ApiEndpoint,
  ApiEndpointAuthScheme,
  ApiEndpointsPayload,
} from '@/types/panel-api-endpoints'
import type { ApiKeyItem, ApiKeysPayload } from '@/types/panel-keys'
import type { SchedulerPool } from '@/types/panel-pools'
import { ApiError, api, isApiError } from '@/lib/api'
import { apiBase } from '@/lib/session'
import { plaintextFromPayload } from '@/features/keys/key-format'
import { keyDraftOf, keyPayload } from '@/features/keys/key-payload'
import {
  createSchedulerPool,
  getSchedulerPool,
  listSchedulerPools,
  replacePoolMembers,
} from '@/features/pools/api'
import {
  buildPoolPayload,
  createDefaultPoolDraft,
  toMemberInputs,
} from '@/features/pools/pool-rules'
import {
  callersOf,
  defaultName,
  keyPoolIds,
  type Protocol,
  protocolOf,
  PROTOCOLS,
  soloPool,
  trimUrl,
} from './channel-model'
import { classifyFailure, type Failure, PANEL_LIMIT } from './failures'
import type { GuideForm } from './stored'

const ROOT = '/api/panel/api-endpoints'
const epPath = (id: string) => `${ROOT}/${encodeURIComponent(id)}`
const keyPath = (id: string, keyId: string) =>
  `${epPath(id)}/keys/${encodeURIComponent(keyId)}`

const send = <T>(
  method: string,
  path: string,
  body?: unknown,
  signal?: AbortSignal
) =>
  api<T>(path, {
    method,
    signal,
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  })

export function failureOf(error: unknown): Failure {
  if (isApiError(error)) return classifyFailure(error)
  return {
    kind: 'other',
    raw: `没连上面板：${error instanceof Error ? error.message : '未知原因'}`,
  }
}

/** 官方地址有各自的类型，其他地址算自定义。 */
export function kindOf(protocol: Protocol, baseUrl: string) {
  if (trimUrl(baseUrl) !== PROTOCOLS[protocol].url) return 'custom'
  return protocol === 'anthropic' ? 'claude' : protocol
}

// ── 渠道 ───────────────────────────────────────────────────────

type ModelsPayload = {
  models?: { name?: string; alias?: string }[]
  item?: ApiEndpoint
}

const namesOf = (data: ModelsPayload) => [
  ...new Set(
    (data.models ?? [])
      .map((m) => (m.alias || m.name || '').trim())
      .filter(Boolean)
  ),
]

type Connection = {
  protocol: Protocol
  base_url: string
  auth: ApiEndpointAuthScheme
}

/** 用没保存的地址去取模型。`key` 是明文，`keyId` 是已保存的那把。 */
export async function fetchModels(
  conn: Connection,
  source: { key: string; proxy_id: string } | { keyId: string },
  options: { headers?: Record<string, string>; signal?: AbortSignal } = {}
): Promise<string[]> {
  const data = await send<ModelsPayload>(
    'POST',
    `${ROOT}/fetch-models`,
    {
      kind: kindOf(conn.protocol, conn.base_url),
      protocol: conn.protocol,
      base_url: trimUrl(conn.base_url),
      auth_scheme: conn.auth,
      headers: options.headers,
      ...('key' in source
        ? { api_key: source.key, proxy_id: source.proxy_id }
        : { key_id: source.keyId }),
    },
    options.signal
  )
  return namesOf(data)
}

/** 已保存的渠道重新获取，后端直接并进模型列表。 */
export async function refreshModels(epId: string, keyId: string) {
  const data = await send<ModelsPayload>(
    'POST',
    `${epPath(epId)}/fetch-models`,
    { key_id: keyId }
  )
  return namesOf(data)
}

export function createChannelBody(
  form: GuideForm,
  keys: string[],
  models: string[]
) {
  const baseUrl = trimUrl(form.base_url)
  return {
    kind: kindOf(form.protocol, baseUrl),
    protocol: form.protocol,
    ...(form.protocol === 'anthropic'
      ? { risk_review_enabled: false, body_policy: 'caller' }
      : {}),
    name: form.name.trim() || defaultName(form.protocol, baseUrl),
    base_url: baseUrl,
    auth_scheme: form.auth,
    max_concurrency: Number(form.max),
    models: models.map((name) => ({ name, alias: name })),
    // 每把都写明走哪里，空的就是直连。
    api_key_entries: keys.map((api_key) => ({
      api_key,
      proxy_id: form.proxy_id,
    })),
  }
}

export async function createChannel(
  body: ReturnType<typeof createChannelBody>
): Promise<ApiEndpoint> {
  const { item } = await send<{ item?: ApiEndpoint }>('POST', ROOT, body)
  if (!item?.id) throw new ApiError('没有收到渠道编号，请刷新页面核对')
  return item
}

export const patchChannel = (id: string, body: Record<string, unknown>) =>
  send<{ item?: ApiEndpoint }>('PATCH', epPath(id), body)

export async function deleteChannel(id: string) {
  const { deleted } = await send<{ deleted?: string }>('DELETE', epPath(id))
  if (deleted !== id) throw new ApiError('没有收到删除确认，请刷新页面核对')
}

export function putChannel(
  payload: ApiEndpointsPayload | undefined,
  saved: ApiEndpoint
): ApiEndpointsPayload | undefined {
  if (!payload) return payload
  const items = payload.items ?? []
  return {
    ...payload,
    items: items.some((e) => e.id === saved.id)
      ? items.map((e) => (e.id === saved.id ? saved : e))
      : [...items, saved],
  }
}

// ── 上游密钥 ───────────────────────────────────────────────────

export const patchKey = (
  epId: string,
  keyId: string,
  body: { api_key?: string; proxy_id?: string; disabled?: boolean }
) => send('PATCH', keyPath(epId, keyId), body)

export const deleteKey = (epId: string, keyId: string) =>
  send('DELETE', keyPath(epId, keyId))

/** 逐把添加。中途失败时返回加了几把，已经加上的不会再加一遍。 */
export async function addKeys(
  epId: string,
  keys: string[],
  proxyId: string,
  add: (body: { api_key: string; proxy_id: string }) => Promise<unknown> = (
    body
  ) => send('POST', `${epPath(epId)}/keys`, body)
): Promise<{ added: number; error?: unknown }> {
  let added = 0
  for (const api_key of keys) {
    try {
      await add({ api_key, proxy_id: proxyId })
    } catch (error) {
      return { added, error }
    }
    added++
  }
  return { added }
}

export type TestContent = { model: string; message: string; max_tokens: number }
type ConsoleReply = {
  ok?: boolean
  status?: number
  text?: string
  error?: string
}
export type TestReply =
  | { ok: true; status: number; ms: number; text: string }
  | ({ ok: false } & Failure)

/** 面板限速按每秒 1 次恢复；密钥多时等一下再发，不能把没发出去的算成没通过。 */
export async function waitForPanel<T>(
  work: () => Promise<T>,
  wait = () => new Promise<void>((done) => setTimeout(done, 3000)),
  tries = 20
): Promise<T> {
  for (;;) {
    try {
      return await work()
    } catch (error) {
      if (!isApiError(error) || error.code !== PANEL_LIMIT || --tries <= 0)
        throw error
      await wait()
    }
  }
}

/** 只测一把。`trial` 是没保存的地址和认证；代理始终用这把已保存的。 */
export async function testKey(
  keyId: string,
  content: TestContent,
  trial?: { base_url: string; auth: ApiEndpointAuthScheme }
): Promise<TestReply> {
  let started = 0
  try {
    const r = await waitForPanel(() => {
      started = performance.now()
      return send<ConsoleReply>('POST', '/api/panel/api/messages', {
        ...content,
        key_id: keyId,
        ...(trial
          ? { base_url: trimUrl(trial.base_url), auth_scheme: trial.auth }
          : {}),
      })
    })
    if (r.ok)
      return {
        ok: true,
        status: r.status ?? 200,
        ms: Math.round(performance.now() - started),
        text: r.text ?? '',
      }
    return {
      ok: false,
      ...classifyFailure({ status: r.status, message: r.error }),
    }
  } catch (error) {
    return { ok: false, ...failureOf(error) }
  }
}

/** 最多同时跑 `limit` 个；一个做完马上接下一个。 */
export async function runLimited<T>(
  items: T[],
  limit: number,
  work: (item: T) => Promise<void>
) {
  const queue = [...items]
  await Promise.all(
    Array.from({ length: Math.min(limit, queue.length) }, async () => {
      while (queue.length) await work(queue.shift()!)
    })
  )
}

// ── 调用密钥 ───────────────────────────────────────────────────

const listKeys = async () =>
  (await api<ApiKeysPayload>('/api/panel/api-keys')).keys ?? []

export type CreatedCaller = { id: string; name: string; secret: string }

export type CallerSteps = {
  listPools: () => Promise<SchedulerPool[]>
  listKeys: () => Promise<ApiKeyItem[]>
  createPool: (body: Record<string, unknown>) => Promise<SchedulerPool>
  createKey: (body: Record<string, unknown>) => Promise<unknown>
}

const CALLER_STEPS: CallerSteps = {
  listPools: () => listSchedulerPools(undefined, true),
  listKeys,
  createPool: createSchedulerPool,
  createKey: (body) => send('POST', '/api/panel/api-keys', body),
}

/**
 * 建池，再建只能用这个池的调用密钥。
 * 动手前先看上次做到哪：池建好了就接着用，密钥也建好了就直接用那一把，不会多建。
 */
export async function createCaller(
  ep: ApiEndpoint,
  input: { name: string; days: number },
  steps: CallerSteps = CALLER_STEPS
): Promise<CreatedCaller> {
  const pools = await steps.listPools()
  let pool = soloPool(pools, ep.id)
  if (pool) {
    const id = pool.id
    const done = callersOf(ep.id, await steps.listKeys(), [pool]).find(
      (k) =>
        k.revealable && k.name === input.name && keyPoolIds(k).join() === id
    )
    if (done) return { id: done.id, name: input.name, secret: '' }
  } else {
    const name = `${ep.name || PROTOCOLS[protocolOf(ep)].name}`.slice(0, 40)
    pool = await steps.createPool({
      ...buildPoolPayload(
        createDefaultPoolDraft({
          name: `${name}-${ep.id.slice(-4)}`,
          slug: `api-${ep.id}`.toLowerCase().replace(/[^a-z0-9_-]/g, '-'),
          provider_scope: PROTOCOLS[protocolOf(ep)].platform,
          // 客户端发来的提示词不改写。
          system_prompt_mode: 'passthrough',
          prompt_mask_mode: 'off',
        })
      ),
      members: [
        {
          node_type: 'api_endpoint',
          node_id: ep.id,
          enabled: true,
          member_role: 'active',
          weight_tier_override: null,
          sub_weight_override: null,
          member_order: 0,
        },
      ],
    })
  }
  const data = await steps.createKey(
    keyPayload(
      {
        ...keyDraftOf(),
        name: input.name,
        expires_in_days: input.days,
        scope: {
          access_mode: 'scoped',
          platforms: [],
          allowed_pool_ids: [pool.id],
          default_pool_id: pool.id,
          owner_id: null,
        },
      },
      { isAdmin: true }
    )
  )
  const made = data as { id?: string; item?: { id?: string } } | null
  const id = made?.item?.id ?? made?.id
  if (!id) throw new ApiError('没有收到调用密钥的编号')
  return {
    id,
    name: input.name,
    secret: plaintextFromPayload(data),
  }
}

/**
 * 加进这个渠道后的池成员；已经在里面就返回 null。
 * 删渠道时后端不清池成员，而保存时每个 id 都要存在，所以顺手去掉已删的渠道。
 */
export function membersWith(
  pool: SchedulerPool,
  epId: string,
  channels: ApiEndpoint[]
) {
  const members = toMemberInputs(pool.members ?? [])
  if (members.some((m) => m.node_type === 'api_endpoint' && m.node_id === epId))
    return null
  const known = new Set(channels.map((c) => c.id))
  const live = members.filter(
    (m) => m.node_type !== 'api_endpoint' || known.has(m.node_id)
  )
  return [
    ...live,
    {
      node_type: 'api_endpoint' as const,
      node_id: epId,
      enabled: true,
      member_role: 'active' as const,
      weight_tier_override: null,
      sub_weight_override: null,
      member_order: live.length,
    },
  ]
}

/** 把渠道加进一个已有的池；成员和渠道先取最新的再改，不覆盖别人刚加的。 */
export async function joinPool(poolId: string, epId: string) {
  const [pool, listed] = await Promise.all([
    getSchedulerPool(poolId, undefined, true),
    api<ApiEndpointsPayload>(ROOT),
  ])
  const members = membersWith(pool, epId, listed.items ?? [])
  if (members) await replacePoolMembers(poolId, members)
}

export async function revealCaller(id: string): Promise<string> {
  const secret = plaintextFromPayload(
    await send('POST', `/api/panel/api-keys/${encodeURIComponent(id)}/reveal`)
  )
  if (!secret) throw new ApiError('面板没有返回这把调用密钥的原文')
  return secret
}

/** 用调用密钥走一遍网关，和真实客户端发的请求一样。 */
export async function testCaller(
  protocol: Protocol,
  secret: string,
  model: string,
  fresh: boolean
): Promise<TestReply> {
  const [path, headers, body]: [string, Record<string, string>, unknown] =
    protocol === 'gemini'
      ? [
          `/v1beta/models/${encodeURIComponent(model)}:generateContent`,
          { 'x-goog-api-key': secret },
          { contents: [{ role: 'user', parts: [{ text: 'Hi' }] }] },
        ]
      : protocol === 'openai'
        ? [
            '/v1/responses',
            { Authorization: `Bearer ${secret}` },
            { model, input: 'Hi', max_output_tokens: 256 },
          ]
        : [
            '/v1/messages',
            {
              Authorization: `Bearer ${secret}`,
              'anthropic-version': '2023-06-01',
            },
            {
              model,
              max_tokens: 256,
              messages: [{ role: 'user', content: 'Hi' }],
            },
          ]
  const started = performance.now()
  try {
    const res = await fetch(`${apiBase() || ''}${path}`, {
      method: 'POST',
      credentials: 'omit',
      headers: { 'content-type': 'application/json', ...headers },
      body: JSON.stringify(body),
    })
    const data = (await res.json().catch(() => null)) as {
      error?: { message?: string; code?: string }
    } | null
    if (res.ok && data)
      return {
        ok: true,
        status: res.status,
        ms: Math.round(performance.now() - started),
        text: '',
      }
    // 刚建好的密钥，网关还没认得它。
    if (fresh && res.status === 401)
      return {
        ok: false,
        kind: 'syncing',
        status: 401,
        raw: data?.error?.message ?? 'HTTP 401',
      }
    return {
      ok: false,
      ...classifyFailure({
        status: res.status,
        message: data?.error?.message,
        code: data?.error?.code,
      }),
    }
  } catch (error) {
    return { ok: false, ...failureOf(error) }
  }
}
