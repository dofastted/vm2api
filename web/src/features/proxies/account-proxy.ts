import type { ProxyPoolRow } from '@/types/panel-proxy'
import type { LocalProxyLabelOpts } from '@/lib/vm-status'
import {
  geminiProxyOptionLabel,
  geminiProxyReason,
  geminiSeatsOf,
  type GeminiProxy,
  type GeminiSeats,
} from '@/features/import/gemini-operations'
import { bindingReason } from './proxy-binding'
import {
  proxyHealthText,
  type ProxyAction,
  type ProxyChoice,
} from './proxy-choices'
import {
  localProxyFitsNode,
  vmSeatsOf,
  proxyBoundIds,
  proxyIsInvalid,
  proxyIsLocal,
  proxyLabel,
} from './proxy-sort'

export const PROXY_RANDOM = '__random__'
export const NO_RANDOM_PROXY_MESSAGE =
  '没有可用的外部代理，请添加代理或释放名额。随机代理不会自动直连。'

export type AccountProxyOption = {
  id: string
  label: string
  used: number | null
  remaining: number | undefined
  local: boolean
  latency: number
  random: boolean
}

function sorted(options: AccountProxyOption[]) {
  return options.sort(
    (a, b) =>
      Number(a.local) - Number(b.local) ||
      (b.remaining ?? 0) - (a.remaining ?? 0) ||
      a.latency - b.latency ||
      a.id.localeCompare(b.id)
  )
}

function randomAction(options: readonly AccountProxyOption[]): ProxyAction {
  return {
    id: PROXY_RANDOM,
    label: '随机代理',
    reason: options.some((p) => p.random)
      ? undefined
      : '无可用外部代理，不会直连',
  }
}

export function vmProxySelection(
  rows: readonly ProxyPoolRow[],
  limit: number,
  {
    platform = 'claude',
    vmId,
    nodeId,
    owner,
    dedicated,
    labelOpts,
    excludeId,
  }: {
    platform?: 'claude' | 'codex'
    vmId?: string
    nodeId?: string | null
    owner?: string | null
    dedicated?: ReadonlySet<string>
    labelOpts?: LocalProxyLabelOpts | null
    excludeId?: string
  } = {}
) {
  const options: AccountProxyOption[] = []
  const choices: ProxyChoice[] = []
  const actions: ProxyAction[] = []
  for (const row of rows) {
    if (
      !row.id ||
      (row.owner_user_id && row.owner_user_id !== owner) ||
      !localProxyFitsNode(row, nodeId)
    )
      continue
    const { used, free: remaining } = vmSeatsOf(row, limit)
    const current = !!vmId && proxyBoundIds(row).includes(vmId)
    const local = proxyIsLocal(row)
    let reason: string | undefined
    if (row.id === excludeId) reason = '当前使用'
    else if (!local && !current && row.eligibility?.[platform])
      reason = bindingReason(row, platform)
    else if (proxyIsInvalid(row)) reason = proxyHealthText(row)
    else if (!current && used === null) reason = '名额未知'
    else if (!current && !remaining) reason = '名额已满'
    const label = local
      ? `${proxyLabel(row, labelOpts)}（直连）`
      : geminiProxyOptionLabel(row)
    if (local)
      actions.push({
        id: row.id,
        label: `${label} · ${proxyHealthText(row)} · ${remaining == null ? '名额未知' : `余 ${remaining}`}`,
        reason,
      })
    else
      choices.push({ id: row.id, row, remaining, reason, description: label })
    if (reason) continue
    options.push({
      id: row.id,
      label,
      used,
      remaining,
      local,
      latency: row.latency_ms ?? Infinity,
      random:
        !local && !current && row.status !== 'fail' && !dedicated?.has(row.id),
    })
  }
  actions.unshift(randomAction(options))
  return { options: sorted(options), choices, actions }
}

export function vmProxyOptions(...args: Parameters<typeof vmProxySelection>) {
  return vmProxySelection(...args).options
}

export function geminiProxySelection(
  rows: readonly GeminiProxy[],
  seats: GeminiSeats | null | undefined,
  {
    dedicated,
    ownerUserId,
    envId,
    boundId,
  }: {
    dedicated?: readonly string[]
    ownerUserId?: string | null
    envId?: string | null
    boundId?: string | null
  } = {}
) {
  const reserved = new Set(dedicated)
  const choices: ProxyChoice[] = []
  const options: AccountProxyOption[] = []
  const openExits: GeminiProxy[] = []
  let fullLimit: number | undefined
  let hasOtherRestrictions = false
  for (const proxy of rows) {
    const { id, host, port, latency_ms, label, geo, kind, enabled, status } =
      proxy
    const restriction = geminiProxyReason(proxy, { ownerUserId, seats, envId })
    if (!id || restriction === 'hidden' || proxyIsLocal({ id, kind })) continue
    const usage = geminiSeatsOf(proxy, seats)
    const reason = id === boundId ? '当前使用' : restriction
    if (id !== boundId) {
      if (
        usage?.free === 0 &&
        (proxy.eligibility?.gemini || reason === '名额已满')
      )
        fullLimit = usage.limit
      else if (proxy.eligibility?.gemini) hasOtherRestrictions = true
    }
    const description = geminiProxyOptionLabel(proxy)
    choices.push({
      id,
      description,
      reason,
      remaining: usage?.free,
      row: {
        id,
        host: host ?? undefined,
        port: port ?? undefined,
        latency_ms: latency_ms ?? undefined,
        label: label || (geo?.ip && geo.ip !== host ? `出口 ${geo.ip}` : id),
        geo,
        geo_v6: proxy.geo_v6,
        scheme: kind,
        enabled,
        status,
      },
    })
    if (reason) continue
    openExits.push(proxy)
    options.push({
      id,
      label: description,
      used: usage?.used ?? null,
      remaining: usage?.free,
      local: false,
      latency: latency_ms ?? Infinity,
      random: !reserved.has(id) && (!usage || !!usage.free),
    })
  }
  return {
    choices,
    actions: [randomAction(options)],
    options: sorted(options),
    openExits,
    fullLimit:
      !openExits.length && !hasOtherRestrictions ? fullLimit : undefined,
  }
}

export function randomProxyIds(
  options: readonly AccountProxyOption[],
  count: number,
  rng = Math.random,
  assigned: ReadonlyMap<string, number> = new Map()
) {
  const candidates = options
    .filter((p) => p.random)
    .map((p) => ({ ...p, assigned: assigned.get(p.id) ?? 0 }))
  return Array.from({ length: count }, () => {
    let best: typeof candidates = []
    for (const p of candidates) {
      if (p.remaining !== undefined && p.assigned >= p.remaining) continue
      const first = best[0]
      const order = first
        ? p.assigned - first.assigned ||
          (p.used ?? Number.MAX_SAFE_INTEGER) -
            (first.used ?? Number.MAX_SAFE_INTEGER)
        : -1
      if (order < 0) best = [p]
      if (order === 0) best.push(p)
    }
    if (!best.length) return null
    const picked = best[Math.floor(rng() * best.length)]
    picked.assigned++
    return picked.id
  })
}

export function resolveAccountProxy(
  value: string,
  options: readonly AccountProxyOption[]
) {
  if (value && value !== PROXY_RANDOM) {
    if (!options.some((p) => p.id === value))
      throw new Error('所选代理已满或不可用，请重新选择。')
    return value
  }
  const [id] = randomProxyIds(options, 1)
  if (!id) throw new Error(NO_RANDOM_PROXY_MESSAGE)
  return id
}
