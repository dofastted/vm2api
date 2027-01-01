import type { ProxyPoolRow } from '@/types/panel-proxy'
import type { LocalProxyLabelOpts } from '@/lib/vm-status'
import {
  geminiProxyOptionLabel,
  geminiSeatsOf,
  type GeminiProxy,
  type GeminiSeats,
} from '@/features/import/gemini-operations'
import {
  proxyHealthText,
  type ProxyAction,
  type ProxyChoice,
} from './proxy-choices'
import {
  localProxyFitsNode,
  proxyBindLimit,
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
  used: number
  limit: number | null
  local: boolean
  latency: number
  random: boolean
}

function sorted(options: AccountProxyOption[]) {
  const free = (p: AccountProxyOption) => Math.max(0, (p.limit ?? 0) - p.used)
  return options.sort(
    (a, b) =>
      Number(a.local) - Number(b.local) ||
      free(b) - free(a) ||
      a.latency - b.latency ||
      a.id.localeCompare(b.id)
  )
}

export function vmProxySelection(
  rows: readonly ProxyPoolRow[],
  limit: number,
  {
    vmId,
    nodeId,
    owner,
    dedicated,
    labelOpts,
    excludeId,
  }: {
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
    const ids = proxyBoundIds(row)
    const cap = proxyBindLimit(row, limit)
    const current = !!vmId && ids.includes(vmId)
    const local = proxyIsLocal(row)
    const remaining = Math.max(0, cap - ids.length)
    let reason: string | undefined
    if (row.id === excludeId) reason = '当前使用'
    else if (proxyIsInvalid(row)) reason = proxyHealthText(row)
    else if (!current && !remaining) reason = '名额已满'
    const label = local
      ? `${proxyLabel(row, labelOpts)}（直连）`
      : geminiProxyOptionLabel(row)
    if (local)
      actions.push({
        id: row.id,
        label: `${label} · ${proxyHealthText(row)} · 余 ${remaining}`,
        reason,
      })
    else choices.push({ id: row.id, row, remaining, reason })
    if (reason) continue
    options.push({
      id: row.id,
      label,
      used: ids.length,
      limit: cap,
      local,
      latency: row.latency_ms ?? Infinity,
      random: !local && !current && !dedicated?.has(row.id),
    })
  }
  actions.unshift({
    id: PROXY_RANDOM,
    label: '随机代理',
    reason: options.some((p) => p.random)
      ? undefined
      : '无可用外部代理，不会直连',
  })
  return { options: sorted(options), choices, actions }
}

export function vmProxyOptions(...args: Parameters<typeof vmProxySelection>) {
  return vmProxySelection(...args).options
}

export function geminiProxyChoices(
  rows: readonly GeminiProxy[],
  seats: GeminiSeats | null | undefined,
  dedicated: readonly string[] = []
) {
  const reserved = new Set(dedicated)
  return sorted(
    rows.map((row) => {
      const usage = seats && geminiSeatsOf(row.id, seats)
      return {
        id: row.id,
        label: geminiProxyOptionLabel(row),
        used: usage?.used ?? 0,
        limit: usage?.limit ?? null,
        local: false,
        latency: row.latency_ms ?? Infinity,
        random: !reserved.has(row.id) && (!usage || usage.free > 0),
      }
    })
  )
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
      if (p.limit !== null && p.used + p.assigned >= p.limit) continue
      const first = best[0]
      const order = first
        ? p.assigned - first.assigned || p.used - first.used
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
