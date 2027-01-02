import type { ProxyPoolRow } from '@/types/panel-proxy'
import { proxyHostLabel } from '@/lib/vm-status'
import { regionLabel } from './proxy-region'
import { proxyHealthKey, proxySearchEndpoint } from './proxy-sort'

export type ProxyChoice = {
  id: string
  row: ProxyPoolRow
  description?: string
  remaining: number | null | undefined
  reason?: string
}

export type ProxyAction = { id: string; label: string; reason?: string }

export function proxyHealthText(row: ProxyPoolRow) {
  if (row.eligibility && row.enabled === false) return '已停用'
  if (row.blocked_reason) return 'IPv6 已关闭'
  const health = proxyHealthKey(row)
  if (health === 'off') return row.last_error ? '不通' : '已停用'
  if (health === 'fail' || health === 'dead') return '不通'
  return health === 'ok' ? '连通' : '未测'
}

export function proxySummary({ id, row, remaining, reason }: ProxyChoice) {
  const geo = row.geo ?? row.geo_v6
  const country = geo?.country_code
    ? regionLabel(geo.country_code)
    : geo?.country
  const region = [
    ...new Set([country, geo?.city || geo?.region].filter(Boolean)),
  ].join(' · ')
  const address = proxyHostLabel(row)
  const label = row.label?.trim()
  return {
    name: label || address,
    detail: label ? address : row.host ? id : '',
    region: region || '地区未知',
    address,
    status: proxyHealthText(row),
    capacity:
      reason ||
      (remaining === null
        ? '不占名额'
        : remaining === undefined
          ? '名额未知'
          : `还能绑 ${remaining} 个`),
  }
}

export function orderedProxies(
  choices: readonly ProxyChoice[],
  currentId?: string
) {
  return choices
    .map((choice) => {
      const { row } = choice
      const summary = proxySummary(choice)
      const search = [
        choice.id,
        summary.name,
        summary.address,
        summary.region,
        row.scheme,
        ...[row.geo, row.geo_v6].flatMap((geo) => [
          geo?.country,
          geo?.country_code,
          geo?.city,
          geo?.region,
          geo?.ip,
        ]),
      ]
        .join(' ')
        .toLowerCase()
      return { ...choice, ...summary, search }
    })
    .sort(
      (a, b) =>
        Number(b.id === currentId) - Number(a.id === currentId) ||
        Number(!!a.reason) - Number(!!b.reason) ||
        Number(b.status === '连通') - Number(a.status === '连通') ||
        (a.reason
          ? 0
          : Number(b.status === '未测') - Number(a.status === '未测')) ||
        (b.remaining ?? 0) - (a.remaining ?? 0) ||
        (a.row.latency_ms ?? Infinity) - (b.row.latency_ms ?? Infinity) ||
        a.id.localeCompare(b.id)
    )
}

export function matchingProxies(
  rows: ReturnType<typeof orderedProxies>,
  query: string
) {
  const endpoint = proxySearchEndpoint(query)
  if (endpoint)
    return rows.filter(
      ({ row, address }) =>
        row.host &&
        row.port != null &&
        proxySearchEndpoint(address) === endpoint
    )
  const words = query.trim().toLowerCase().split(/\s+/)
  return words[0]
    ? rows.filter((row) => words.every((word) => row.search.includes(word)))
    : rows
}
