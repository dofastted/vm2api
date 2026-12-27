import type {
  ApiEndpoint,
  ApiEndpointAuthScheme,
  ApiKeyEntry,
  ApiModelEntry,
} from '@/types/panel-api-endpoints'
import type { ApiKeyItem, KeyPlatform } from '@/types/panel-keys'
import type { SchedulerPool } from '@/types/panel-pools'
import type { VmProxySnap } from '@/types/panel-vm'
import { keyIsDead } from '@/features/keys/key-format'
import { proxyIsLocal, proxyLabel } from '@/features/proxies/proxy-sort'
import { type FailKind, FAILS } from './failures'

export type Protocol = 'anthropic' | 'openai' | 'gemini'

export const PROTOCOLS: Record<
  Protocol,
  {
    name: string
    url: string
    auths: ApiEndpointAuthScheme[]
    platform: KeyPlatform
    keyHint: string
    modelHint: string
  }
> = {
  anthropic: {
    name: 'Anthropic',
    url: 'https://api.anthropic.com',
    auths: ['x_api_key', 'authorization_bearer'],
    platform: 'anthropic',
    keyHint: 'sk-ant-…',
    modelHint: 'claude-sonnet-5-6',
  },
  openai: {
    name: 'OpenAI',
    url: 'https://api.openai.com',
    auths: ['authorization_bearer'],
    platform: 'openai',
    keyHint: 'sk-…',
    modelHint: 'gpt-5.4',
  },
  gemini: {
    name: 'Gemini',
    url: 'https://generativelanguage.googleapis.com',
    auths: ['x_goog_api_key', 'x_api_key', 'authorization_bearer'],
    platform: 'google',
    keyHint: 'AIza…',
    modelHint: 'gemini-2.5-flash',
  },
}

export const AUTH_LABELS: Record<ApiEndpointAuthScheme, string> = {
  x_api_key: 'x-api-key',
  authorization_bearer: 'Bearer',
  x_goog_api_key: 'x-goog-api-key',
}

export function protocolOf(ep: Pick<ApiEndpoint, 'protocol'>): Protocol {
  return ep.protocol === 'openai' || ep.protocol === 'gemini'
    ? ep.protocol
    : 'anthropic'
}

export function authOf(ep: ApiEndpoint): ApiEndpointAuthScheme {
  const { auths } = PROTOCOLS[protocolOf(ep)]
  return ep.auth_scheme && auths.includes(ep.auth_scheme)
    ? ep.auth_scheme
    : auths[0]
}

export function hostOf(url: string): string {
  try {
    return new URL(url.trim()).host
  } catch {
    return url.trim() || '这个地址'
  }
}

export function trimUrl(url: string): string {
  return url.trim().replace(/\/+$/, '')
}

export function channelName(ep: ApiEndpoint): string {
  return ep.name?.trim() || defaultName(protocolOf(ep), ep.base_url || '')
}

export function defaultName(protocol: Protocol, url: string): string {
  const p = PROTOCOLS[protocol]
  return !url.trim() || trimUrl(url) === p.url ? `${p.name} 官方` : hostOf(url)
}

export const DEFAULT_MAX_CONCURRENCY = 20

export function parseMaxConcurrency(raw: string): number | null {
  const text = raw.trim()
  const n = Number(text)
  return /^\d+$/.test(text) && n >= 1 && n <= 1024 ? n : null
}

export type ConnectionErrors = { base_url?: string; max?: string }

export function checkConnection(form: {
  base_url: string
  max: string
}): ConnectionErrors {
  const err: ConnectionErrors = {}
  if (!/^https?:\/\/[^\s/]+/i.test(form.base_url.trim()))
    err.base_url = '地址要以 https:// 或 http:// 开头'
  if (parseMaxConcurrency(form.max) == null) err.max = '填 1 到 1024 之间的整数'
  return err
}

// ── 上游密钥输入 ────────────────────────────────────────────────

export type ParsedKeys = {
  list: string[]
  blank: number
  dup: number
  /** 不像密钥的行号，从 1 开始。 */
  bad: number[]
}

/** 一行一把：去掉空行和重复，坏的行说清是第几行。 */
export function parseKeys(text: string): ParsedKeys {
  const out: ParsedKeys = { list: [], blank: 0, dup: 0, bad: [] }
  if (!text.trim()) return out
  text
    .trimEnd()
    .split(/\r?\n/)
    .forEach((line, i) => {
      const v = line.trim()
      if (!v) out.blank++
      else if (v.length < 4 || /\s/.test(v)) out.bad.push(i + 1)
      else if (out.list.includes(v)) out.dup++
      else out.list.push(v)
    })
  return out
}

export function droppedText(p: ParsedKeys): string {
  return [p.dup ? `${p.dup} 把重复的` : '', p.blank ? `${p.blank} 个空行` : '']
    .filter(Boolean)
    .join('、')
}

export function keysError(p: ParsedKeys): string {
  if (p.bad.length)
    return `第 ${p.bad.join('、')} 行不像密钥（太短，或者中间有空格）`
  return p.list.length ? '' : '先粘贴上游给你的 API Key'
}

// ── 代理 ───────────────────────────────────────────────────────

export const DIRECT = '__direct__'
export const CUSTOM = '__custom__'

/** 这把密钥走哪里。和真实请求同一条规则：先看 proxy_id，再看旧的地址，都没有就直连。 */
export type KeyProxy =
  | { kind: 'direct' }
  | { kind: 'custom'; address: string }
  | { kind: 'proxy'; id: string; label: string }
  | { kind: 'gone'; id: string }
  | { kind: 'off'; id: string; label: string }
  /** 代理列表还没读到，不能说它被删了。 */
  | { kind: 'unknown'; id: string }

export function shortProxyLabel(prx: VmProxySnap): string {
  return prx.label?.trim() || proxyLabel(prx)
}

/**
 * 人工停用的。探测连续失败也会把 `enabled` 关掉，但会留下 `last_error`；
 * 那只是探测的判断，真实请求仍按它的地址试。
 */
function proxyIsOff(prx: VmProxySnap): boolean {
  return prx.enabled === false && !prx.last_error
}

export function keyProxy(
  key: Pick<ApiKeyEntry, 'proxy_id' | 'proxy_url'>,
  proxies: VmProxySnap[] | undefined
): KeyProxy {
  const id = key.proxy_id?.trim() || ''
  if (id) {
    const local = id.startsWith('px-local')
    if (!proxies) return local ? { kind: 'direct' } : { kind: 'unknown', id }
    const found = proxies.find((p) => p.id === id)
    if (!found) return { kind: 'gone', id }
    if (proxyIsOff(found))
      return { kind: 'off', id, label: shortProxyLabel(found) }
    if (local) return { kind: 'direct' }
    return { kind: 'proxy', id, label: shortProxyLabel(found) }
  }
  const address = key.proxy_url?.trim() || ''
  return address ? { kind: 'custom', address } : { kind: 'direct' }
}

export function proxyValue(p: KeyProxy): string {
  if (p.kind === 'direct') return DIRECT
  if (p.kind === 'custom') return CUSTOM
  return p.id
}

/** 测试结果里写的「走哪里」。 */
export function proxyRoute(p: KeyProxy): string {
  if (p.kind === 'direct') return '直连'
  if (p.kind === 'custom') return '走自定义代理地址'
  return 'label' in p ? `走 ${p.label}` : ''
}

/** 能选的代理：停用的不列，直连由「直连」这一项代表。 */
export function selectableProxies(proxies: VmProxySnap[] | undefined) {
  return (proxies ?? [])
    .filter((p) => p.id && !proxyIsOff(p) && !proxyIsLocal(p))
    .map((p) => ({
      id: p.id!,
      short: shortProxyLabel(p),
      full: proxyLabel(p),
      dead: p.status === 'dead',
    }))
}

// ── 状态 ───────────────────────────────────────────────────────

/** 一次测试的结果。只有不含上游原话的部分会记到浏览器里。 */
export type TestResult = {
  ok: boolean
  kind?: FailKind
  status?: number
  ms?: number
  model: string
  /** 当时走了哪里。 */
  route: string
  at: number
  /** 用的是没保存的地址或认证。 */
  trial?: boolean
  /** 上游原话，只在内存里。 */
  raw?: string
  text?: string
}

export type Tone = 'ok' | 'warn' | 'caution' | 'bad' | 'none'
export type Status = {
  id: string
  tone: Tone
  label: string
  until?: number
}

export type StatusContext = {
  proxies: VmProxySnap[] | undefined
  results: Record<string, TestResult>
  testing: Record<string, 'wait' | 'run'>
  now: number
}

export function parseTime(
  value: number | string | null | undefined
): number | null {
  if (value == null || value === '') return null
  const n = typeof value === 'number' ? value : Number(value)
  const t = Number.isFinite(n) ? n : Date.parse(String(value))
  return Number.isFinite(t) && t > 0 ? t : null
}

export function cooldownUntil(key: ApiKeyEntry, now: number): number | null {
  const until = parseTime(key.cooldown_until)
  return until != null && until > now ? until : null
}

/** 一把上游密钥现在怎样。 */
export function keyStatus(key: ApiKeyEntry, ctx: StatusContext): Status {
  const running = ctx.testing[key.id]
  if (running)
    return {
      id: 'testing',
      tone: 'none',
      label: running === 'wait' ? '排队中' : '正在测',
    }
  if (key.disabled) return { id: 'off', tone: 'none', label: '已停用' }
  const proxy = keyProxy(key, ctx.proxies)
  if (proxy.kind === 'gone')
    return { id: 'proxy_gone', tone: 'bad', label: FAILS.proxy_gone.short }
  if (proxy.kind === 'off')
    return { id: 'proxy_off', tone: 'bad', label: FAILS.proxy_off.short }
  const until = cooldownUntil(key, ctx.now)
  if (until) return { id: 'cool', tone: 'warn', label: '冷却中', until }
  const r = ctx.results[key.id]
  if (!r) return { id: 'untested', tone: 'none', label: '还没测过' }
  if (!r.ok) {
    // 代理的状态以代理页现在的为准，上次测试时的说法已经过时。
    const kind = r.kind ?? 'other'
    if (kind === 'proxy_gone' || kind === 'proxy_off')
      return { id: 'untested', tone: 'none', label: '还没测过' }
    return { id: kind, tone: 'bad', label: FAILS[kind].short }
  }
  return { id: 'ok', tone: 'ok', label: '正常' }
}

export function keyUsable(key: ApiKeyEntry, ctx: StatusContext): boolean {
  return ['ok', 'untested'].includes(keyStatus(key, { ...ctx, testing: {} }).id)
}

export function keysOf(ep: ApiEndpoint): ApiKeyEntry[] {
  return ep.api_key_entries ?? []
}

export function countText(ep: ApiEndpoint, ctx: StatusContext): string {
  const keys = keysOf(ep)
  const usable = keys.filter((k) => keyUsable(k, ctx)).length
  return usable === keys.length
    ? `${keys.length} 把都可用`
    : `${keys.length} 把里 ${usable} 把可用`
}

export type Health = Status & { group: 'fix' | 'watch' | 'ok' }

/** 整个渠道现在怎样。只坏一把不算渠道坏。 */
export function channelHealth(
  ep: ApiEndpoint,
  ctx: StatusContext,
  extra: { inflight?: number; hasCallers?: boolean }
): Health {
  const keys = keysOf(ep)
  const on = keys.filter((k) => !k.disabled)
  const many = keys.length > 1
  if (!ep.models?.length)
    return { id: 'nomodel', tone: 'bad', group: 'fix', label: '没有模型' }
  if (!keys.length)
    return { id: 'noup', tone: 'bad', group: 'fix', label: '没有上游密钥' }
  if (ep.disabled || !on.length)
    return {
      id: 'alloff',
      tone: 'none',
      group: 'fix',
      label: ep.disabled || !many ? '已停用' : '密钥全停用',
    }
  if (!on.some((k) => keyUsable(k, ctx))) {
    const cool = on
      .map((k) => cooldownUntil(k, ctx.now))
      .filter((t): t is number => t != null)
    if (cool.length)
      return {
        id: 'cool',
        tone: 'warn',
        group: 'watch',
        label: many ? '全部冷却' : '冷却中',
        until: Math.min(...cool),
      }
    if (!many)
      return { ...keyStatus(on[0], { ...ctx, testing: {} }), group: 'fix' }
    return {
      id: 'allbad',
      tone: 'bad',
      group: 'fix',
      label: '密钥都不能用',
    }
  }
  if (extra.hasCallers === false)
    return { id: 'nokey', tone: 'none', group: 'fix', label: '还没接完' }
  if (extra.inflight != null && extra.inflight >= maxOf(ep))
    return { id: 'full', tone: 'caution', group: 'watch', label: '并发已满' }
  if (on.every((k) => !ctx.results[k.id]))
    return { id: 'untested', tone: 'none', group: 'watch', label: '还没测过' }
  return { id: 'ok', tone: 'ok', group: 'ok', label: '正常' }
}

export function maxOf(ep: ApiEndpoint): number {
  return ep.max_concurrency ?? DEFAULT_MAX_CONCURRENCY
}

export function clockText(ms: number): string {
  const s = Math.max(0, Math.ceil(ms / 1000))
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}`
}

export function agoText(at: number, now: number): string {
  const m = Math.floor((now - at) / 60_000)
  if (m < 1) return '刚刚'
  if (m < 60) return `${m} 分钟前`
  if (m < 1440) return `${Math.floor(m / 60)} 小时前`
  return `${Math.floor(m / 1440)} 天前`
}

// ── 分组池和调用密钥 ────────────────────────────────────────────

function poolMember(pool: SchedulerPool, epId: string) {
  return pool.members?.find(
    (m) => m.node_type === 'api_endpoint' && m.node_id === epId
  )
}

export function poolsWith(pools: SchedulerPool[], epId: string) {
  return pools.filter((p) => poolMember(p, epId))
}

/** 渠道正在处理几个请求。不在任何池里时没有这个数。 */
export function inflightOf(
  pools: SchedulerPool[] | undefined,
  epId: string
): number | undefined {
  const seen = (pools ?? [])
    .map((p) => poolMember(p, epId)?.inflight)
    .filter((n): n is number => typeof n === 'number')
  return seen.length ? Math.max(...seen) : undefined
}

export function keyPoolIds(key: ApiKeyItem): string[] {
  const ids = [
    ...(key.scope_summary?.pool_ids ?? []),
    ...(key.allowed_pool_ids ?? []),
    key.default_pool_id ?? '',
    key.vm_pool_id ?? '',
  ]
  return [...new Set(ids.filter(Boolean))]
}

/** 现在能走这个渠道的调用密钥；停用、过期、额度用完的不算。 */
export function callersOf(
  epId: string,
  keys: ApiKeyItem[],
  pools: SchedulerPool[]
): ApiKeyItem[] {
  const ids = new Set(
    poolsWith(pools, epId)
      .filter((p) => p.enabled && poolMember(p, epId)?.enabled !== false)
      .map((p) => p.id)
  )
  return keys.filter((k) => {
    if (k.key_mode === 'image_only' || keyIsDead(k)) return false
    if (keyPoolIds(k).some((id) => ids.has(id))) return true
    // 旧配置：密钥直接指定渠道，没指定就是全部渠道。
    if (k.access_mode || (k.category !== 'api' && k.category !== 'all'))
      return false
    const pinned = [k.api_endpoint_id, ...(k.allowed_endpoints ?? [])].filter(
      Boolean
    )
    return pinned.length ? pinned.includes(epId) : true
  })
}

/** 只放了这一个渠道的池。上次建了池、没建成密钥时，重试要接着用它。 */
export function soloPool(
  pools: SchedulerPool[],
  epId: string
): SchedulerPool | undefined {
  return poolsWith(pools, epId).find(
    (p) =>
      p.enabled &&
      p.members?.length === 1 &&
      p.system_prompt_mode === 'passthrough'
  )
}

// ── 模型 ───────────────────────────────────────────────────────

/** 客户端用的名字。 */
export function modelNames(ep: Pick<ApiEndpoint, 'models'>): string[] {
  return (ep.models ?? [])
    .map((m) => (m.alias || m.name || '').trim())
    .filter(Boolean)
}

/** 面板测试直接问上游，要用上游的名字。 */
export function upstreamModel(ep: ApiEndpoint, name: string): string {
  return ep.models?.find((m) => m.alias === name)?.name || name
}

/** 保存时整张替换：留下的保持原样（别名、图片标记不丢），新加的名字和别名相同。 */
export function modelEntries(
  ep: Pick<ApiEndpoint, 'models'>,
  names: string[]
): ApiModelEntry[] {
  return names.map(
    (name) =>
      ep.models?.find((m) => (m.alias || m.name) === name) ?? {
        name,
        alias: name,
      }
  )
}
