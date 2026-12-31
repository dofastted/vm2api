import type { VmProxySnap } from '@/types/panel-vm'
import type { GeminiSeats } from '../import/gemini-operations'
import { proxyInGeminiFilter } from './proxy-gemini-seats'
import {
  proxyBindLimit,
  proxyBindable,
  proxyBoundIds,
  proxyIsLocal,
} from './proxy-sort'

export const REGION_LOCAL = 'local'
export const REGION_NONE = 'none'

export type ProxyRegionFilter = { country: string; city: string }

export const REGION_ANY: ProxyRegionFilter = { country: '', city: '' }

export function proxyRegion(prx: VmProxySnap): ProxyRegionFilter {
  if (proxyIsLocal(prx)) return { country: REGION_LOCAL, city: '' }
  const geo = prx.geo
  const country =
    (geo?.country_code || '').trim().toUpperCase() ||
    (geo?.country || '').trim()
  if (!country) return { country: REGION_NONE, city: '' }
  return { country, city: (geo?.city || '').trim() }
}

export function proxyInRegion(
  prx: VmProxySnap,
  filter: ProxyRegionFilter
): boolean {
  if (!filter.country) return true
  const r = proxyRegion(prx)
  if (r.country !== filter.country) return false
  return !filter.city || r.city === filter.city
}

let regionNames: Intl.DisplayNames | null | undefined

export function regionLabel(country: string): string {
  if (country === REGION_LOCAL) return '本地出口'
  if (country === REGION_NONE) return '未测地理'
  if (!/^[A-Z]{2}$/.test(country)) return country
  if (regionNames === undefined) {
    try {
      regionNames = new Intl.DisplayNames(['zh-CN'], { type: 'region' })
    } catch {
      regionNames = null
    }
  }
  try {
    return regionNames?.of(country) || country
  } catch {
    return country
  }
}

export function regionShort(country: string): string {
  if (country === REGION_LOCAL) return '本地'
  if (country === REGION_NONE) return '未测'
  if (/^[A-Z]{2}$/.test(country)) return country
  return country.slice(0, 3)
}

export type RegionTally = {
  count: number
  free: number
}

export type RegionCity = RegionTally & { city: string }

export type RegionGroup = RegionTally & {
  country: string
  label: string
  total: number
  cities: RegionCity[]
}

function freeSeats(prx: VmProxySnap, poolLimit: number): number {
  if (!proxyBindable(prx)) return 0
  return Math.max(0, proxyBindLimit(prx, poolLimit) - proxyBoundIds(prx).length)
}

export function regionGroups(
  list: VmProxySnap[],
  poolLimit: number,
  matches: (prx: VmProxySnap) => boolean,
  gemini?: GeminiSeats | null
): RegionGroup[] {
  const groups = new Map<
    string,
    RegionGroup & { byCity: Map<string, RegionCity> }
  >()
  for (const prx of list) {
    const { country, city } = proxyRegion(prx)
    let g = groups.get(country)
    if (!g) {
      g = {
        country,
        label: regionLabel(country),
        total: 0,
        count: 0,
        free: 0,
        cities: [],
        byCity: new Map(),
      }
      groups.set(country, g)
    }
    g.total += 1
    let c = city ? g.byCity.get(city) : undefined
    if (city && !c) {
      c = { city, count: 0, free: 0 }
      g.byCity.set(city, c)
    }
    if (!matches(prx)) continue
    const free = gemini
      ? proxyInGeminiFilter(prx, 'open', gemini)
        ? gemini.limit - (gemini.use.get(prx.id || '')?.length ?? 0)
        : 0
      : freeSeats(prx, poolLimit)
    g.count += 1
    g.free += free
    if (c) {
      c.count += 1
      c.free += free
    }
  }
  const rank = (country: string) =>
    country === REGION_LOCAL ? 0 : country === REGION_NONE ? 2 : 1
  return [...groups.values()]
    .map(({ byCity, ...g }) => ({
      ...g,
      cities:
        byCity.size > 1
          ? [...byCity.values()].sort(
              (a, b) => b.count - a.count || a.city.localeCompare(b.city)
            )
          : [],
    }))
    .sort(
      (a, b) =>
        rank(a.country) - rank(b.country) ||
        b.total - a.total ||
        a.label.localeCompare(b.label, 'zh-CN')
    )
}
