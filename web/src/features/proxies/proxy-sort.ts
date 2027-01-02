import type { ProxyPoolRow } from '@/types/panel-proxy'
import type { VmProxySnap } from '@/types/panel-vm'
import { type LocalProxyLabelOpts, proxyHostLabel } from '@/lib/vm-status'
import { seatUsage } from './proxy-binding'

export type ProxySortKey =
  'status' | 'latency' | 'seats' | 'geo' | 'host' | 'label'

export const PROXY_HEALTH_KEYS = [
  'ok',
  'unknown',
  'fail',
  'dead',
  'off',
] as const
export type ProxyHealthKey = (typeof PROXY_HEALTH_KEYS)[number]

export function proxyHealthKey(prx: VmProxySnap): ProxyHealthKey {
  if (prx.blocked_reason) return 'off'
  if (prx.enabled === false) return 'off'
  if (prx.status === 'dead') return 'dead'
  if (prx.status === 'fail') return 'fail'
  if (prx.status === 'ok') return 'ok'
  return 'unknown'
}

export function proxyIsLocal(prx: VmProxySnap): boolean {
  return (
    prx.kind === 'local' ||
    prx.scheme === 'local' ||
    prx.id === 'px-local' ||
    String(prx.id || '').startsWith('px-local-')
  )
}

export function proxyIsControlLocal(prx: VmProxySnap): boolean {
  return proxyIsLocal(prx) && !proxyLocalNodeId(prx)
}

export function proxyLocalNodeId(prx: VmProxySnap): string | null {
  return prx.node_id || null
}

export const LOCAL_PROXY_HINT = '本地代理'

export function localProxyExitText(prx: VmProxySnap): string {
  return proxyLocalNodeId(prx) ? '出口为该节点本机' : '控制面本机出口'
}

export function localProxyProbeText(prx: VmProxySnap): string {
  return proxyLocalNodeId(prx) ? '经节点本机探测' : '控制面本机探测'
}

function localFirst(a: VmProxySnap, b: VmProxySnap): number {
  return (proxyIsLocal(b) ? 1 : 0) - (proxyIsLocal(a) ? 1 : 0)
}

export function proxyHostText(
  prx: VmProxySnap,
  opts?: LocalProxyLabelOpts | string | null
): string {
  if (proxyIsLocal(prx)) return proxyHostLabel(prx, opts)
  if (!prx.host) return `?:${prx.port ?? '?'}`
  const endpoint = proxyHostLabel(prx)
  return prx.port == null ? `${endpoint}:?` : endpoint
}

export function proxyLabel(
  prx: VmProxySnap,
  opts?: LocalProxyLabelOpts | string | null
): string {
  const host = proxyHostText(prx, opts)
  if (proxyIsLocal(prx)) return host
  const name = prx.label?.trim()
  return name ? `${name} · ${host}` : host
}

export function proxyBindable(
  prx: ProxyPoolRow,
  platform?: 'claude' | 'codex'
): boolean {
  if (!proxyIsLocal(prx) && prx.eligibility) {
    const { claude, codex } = prx.eligibility
    const selectable = platform
      ? prx.eligibility[platform]?.selectable
      : claude?.selectable || codex?.selectable
    if (selectable != null) return selectable
  }
  return !prx.blocked_reason && prx.enabled !== false && prx.status !== 'dead'
}

export function vmUsedSeats(row: ProxyPoolRow) {
  const seats = row.seats?.claude_codex
  return seats ? seats.used : proxyBoundIds(row).length
}

export function vmSeatsOf(row: ProxyPoolRow, fallback: number) {
  return seatUsage({
    used: vmUsedSeats(row),
    limit: proxyBindLimit(row, fallback),
  })
}

export function vmFreeSeats(row: ProxyPoolRow, fallback: number) {
  return proxyBindable(row) ? (vmSeatsOf(row, fallback).free ?? 0) : 0
}

export function proxyBoundIds(prx: VmProxySnap | undefined): string[] {
  if (!prx) return []
  if (Array.isArray(prx.bound_vm_ids) && prx.bound_vm_ids.length) {
    return prx.bound_vm_ids.filter(Boolean)
  }
  return prx.bound_vm_id ? [prx.bound_vm_id] : []
}

export function proxyBindLimit(
  prx: ProxyPoolRow | undefined,
  fallback: number
): number {
  const n = Number(
    prx?.seats?.claude_codex?.limit ?? (prx?.bind_limit || fallback || 5)
  )
  return Number.isFinite(n) && n > 0 ? n : 5
}

export function proxyIsInvalid(prx: VmProxySnap | undefined): boolean {
  if (!prx) return true
  return (
    !!prx.blocked_reason ||
    prx.enabled === false ||
    prx.status === 'dead' ||
    prx.status === 'fail'
  )
}

export function proxyStatusLabel(prx: VmProxySnap): string {
  if (prx.blocked_reason === 'ipv6_disabled') return 'IPv6 已关闭'
  if (prx.enabled === false || prx.status === 'dead') return '失效'
  if (prx.status === 'fail') return '失败'
  if (prx.status === 'ok') return '正常'
  return '未测'
}

export function localProxyFitsNode(
  prx: VmProxySnap,
  vmNodeId: string | null | undefined
): boolean {
  if (vmNodeId === undefined || !proxyIsLocal(prx)) return true
  return proxyLocalNodeId(prx) === (vmNodeId || null)
}

function cmp(
  a: string | number,
  b: string | number,
  dir: 'asc' | 'desc'
): number {
  if (a < b) return dir === 'asc' ? -1 : 1
  if (a > b) return dir === 'asc' ? 1 : -1
  return 0
}

export const PROXY_SORT_DEFAULT_DIR: Record<ProxySortKey, 'asc' | 'desc'> = {
  status: 'asc',
  latency: 'asc',
  seats: 'desc',
  geo: 'asc',
  host: 'asc',
  label: 'asc',
}

const labelOrder = new Intl.Collator('zh-CN', {
  numeric: true,
  sensitivity: 'base',
})

export function sortedProxies(
  list: VmProxySnap[],
  key: ProxySortKey,
  dir: 'asc' | 'desc',
  seatCount = vmUsedSeats
): VmProxySnap[] {
  const rows = list.slice()
  rows.sort((a, b) => {
    const pinned = localFirst(a, b)
    if (pinned) return pinned
    const ia = proxyIsInvalid(a) ? 1 : 0
    const ib = proxyIsInvalid(b) ? 1 : 0
    if (ia !== ib) return ia - ib
    const byHost = cmp(proxyHostText(a), proxyHostText(b), 'asc')
    const byLatency = (d: 'asc' | 'desc') => {
      const la = a.latency_ms
      const lb = b.latency_ms
      if (la == null || lb == null) {
        return (la == null ? 1 : 0) - (lb == null ? 1 : 0)
      }
      return cmp(la, lb, d)
    }
    if (key === 'label') {
      const left = a.label?.trim() || ''
      const right = b.label?.trim() || ''
      if (!left || !right) return Number(!left) - Number(!right) || byHost
      return (
        labelOrder.compare(left, right) * (dir === 'asc' ? 1 : -1) || byHost
      )
    }
    if (key === 'host') return cmp(proxyHostText(a), proxyHostText(b), dir)
    if (key === 'status') {
      const ra = PROXY_HEALTH_KEYS.indexOf(proxyHealthKey(a))
      const rb = PROXY_HEALTH_KEYS.indexOf(proxyHealthKey(b))
      return cmp(ra, rb, dir) || byLatency('asc') || byHost
    }
    if (key === 'latency') return byLatency(dir) || byHost
    if (key === 'seats') {
      const sa = seatCount(a)
      const sb = seatCount(b)
      if (sa == null || sb == null)
        return Number(sa == null) - Number(sb == null) || byHost
      return cmp(sa, sb, dir) || byHost
    }
    const ga = a.geo?.country_code || a.geo?.country || '\uffff'
    const gb = b.geo?.country_code || b.geo?.country || '\uffff'
    return cmp(ga, gb, dir) || byHost
  })
  return rows
}

export const PROXY_HEALTH_LABEL: Record<ProxyHealthKey, string> = {
  ok: '正常',
  unknown: '未测',
  fail: '失败',
  dead: '失效',
  off: '已禁用',
}

export type ProxyFilter = 'all' | ProxyHealthKey | 'open' | 'full'

export function proxyInFilter(
  prx: VmProxySnap,
  filter: ProxyFilter,
  poolBindLimit: number
): boolean {
  if (filter === 'all') return true
  if (filter === 'open') return vmFreeSeats(prx, poolBindLimit) > 0
  if (filter === 'full') return vmSeatsOf(prx, poolBindLimit).free === 0
  return proxyHealthKey(prx) === filter
}

const IPV4 = /^(?:(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(?:\.(?!$)|$)){4}$/

function canonicalIpv6(host: string): string | null {
  if (!/^[0-9a-f.]*:[0-9a-f:.]*$/.test(host)) return null
  try {
    return new URL(`http://[${host}]`).hostname.slice(1, -1)
  } catch {
    return null
  }
}

function importLineEndpoint(line: string): string | null {
  if (line.split(':').every((g) => /^[0-9a-f]{0,4}$/.test(g))) return null
  if (line.startsWith('#')) return null

  const isPort = (s: string) => {
    const n = Number(s)
    return Number.isInteger(n) && n >= 1 && n <= 65535
  }
  const isHost = (s: string) => !!s.trim() && !/^\d+$/.test(s.trim())
  const endpoint = (rawHost: string, port: string) => {
    if (!isPort(port)) return null
    const v6 = canonicalIpv6(rawHost.replace(/^\[(.*)\]$/, '$1'))
    if (v6) return `[${v6}]:${Number(port)}`
    const host = rawHost.trim()
    if (!isHost(host) || /[\s[\]:/@?#\\]/.test(host)) return null
    const text = `${host}:${Number(port)}`
    return host.includes('.') || line.includes(text) ? text : null
  }

  const first = line.match(/^(\[[^\]]+\]|[^:]+):(\d+):[^:]*:/)
  if (first && (IPV4.test(first[1]) || first[1].startsWith('['))) {
    return endpoint(first[1], first[2])
  }
  const at = line.lastIndexOf('@')
  if (at > 0) {
    const m = line.slice(at + 1).match(/^(\[[^\]]+\]|[^:]+):(\d+)$/)
    return m ? endpoint(m[1], m[2]) : null
  }
  if (/[[\]]/.test(line)) {
    const m = line.match(/^\[([^\]]+)\]:(\d+)(?::.*)?$/)
    return m && canonicalIpv6(m[1]) ? endpoint(m[1], m[2]) : null
  }
  if (canonicalIpv6(line.slice(0, line.lastIndexOf(':')))) return null
  const parts = line.split(':')
  const n = parts.length
  if (n === 2) return endpoint(parts[0], parts[1])
  if (n >= 3 && isHost(parts[0]) && isPort(parts[1])) {
    return endpoint(parts[0], parts[1])
  }
  if (n >= 4 && isHost(parts[n - 2]) && isPort(parts[n - 1])) {
    return endpoint(parts[n - 2], parts[n - 1])
  }
  return null
}

function proxySearchInput(q: string) {
  const text = q.replace(/^['"\s]+|['"\s]+$/g, '')
  const uri = text.match(/^[a-z][a-z0-9+.-]*:\/\/([^/?#]*)/)
  const uriHost = uri && uri[1].slice(uri[1].lastIndexOf('@') + 1)
  return { candidate: uriHost ?? text, uriHost }
}

export function proxySearchEndpoint(query: string) {
  if (!query.includes(':')) return null
  return importLineEndpoint(proxySearchInput(query.toLowerCase()).candidate)
}

export function normalizeProxySearchTerms(rawQuery: string): string[] {
  const q = rawQuery.trim().toLowerCase()
  if (!q) return []
  const { candidate, uriHost } = proxySearchInput(q)
  if (!candidate) return [q]

  const host = candidate.slice(candidate.lastIndexOf('@') + 1)
  if (IPV4.test(host)) return [host]
  const bare = /^\[.*\]$/.test(host) ? host.slice(1, -1) : candidate
  const v6 = canonicalIpv6(bare)
  if (v6) return bare === v6 ? [v6] : [bare, v6]

  return [importLineEndpoint(candidate) || uriHost || q]
}

export function proxyMatchesQuery(
  prx: VmProxySnap,
  query: string,
  vmName: (id: string) => string
): boolean {
  const terms = normalizeProxySearchTerms(query)
  if (!terms.length) return true
  const hay = [
    prx.id,
    prx.host,
    proxyHostText(prx),
    prx.label,
    ...proxyBoundIds(prx).flatMap((id) => [id, vmName(id)]),
    prx.node_name,
    prx.node_id,
    proxyIsLocal(prx) ? proxyHostText(prx) : null,
    prx.geo?.ip,
    prx.geo?.country,
    prx.geo?.country_code,
    prx.geo?.city,
    prx.geo?.region,
    prx.geo?.timezone,
    prx.geo?.isp,
    prx.geo_v6?.ip,
    prx.geo_v6?.country,
    prx.geo_v6?.country_code,
    prx.geo_v6?.city,
    prx.geo_v6?.region,
    prx.geo_v6?.timezone,
    prx.geo_v6?.isp,
  ]
  return hay.some((s) => {
    if (!s) return false
    const lower = s.toLowerCase()
    return terms.some((term) =>
      term.startsWith('[') && term.includes(']:')
        ? lower === term
        : lower.includes(term)
    )
  })
}

export function readPositive(
  rec: Record<string, unknown>,
  key: string,
  fallback: number
): number {
  const n = Number(rec[key])
  return Number.isFinite(n) && n > 0 ? n : fallback
}
