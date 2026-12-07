import type { VmProxySnap } from '@/types/panel-vm'
import {
  type GeminiSeats,
  geminiSeats,
  geminiSeatsOf,
} from '@/features/import/gemini-operations'
import {
  type ProxyFilter,
  proxyBindable,
  proxyHealthKey,
  proxyIsLocal,
  proxyMatchesQuery,
} from './proxy-sort'

/**
 * Gemini seats for the proxy page, or `null` when the Gemini table stays hidden:
 * not an admin (the Gemini inventory is admin-only), an older server that does
 * not report `bind_limit_gemini`, or no Gemini host.
 */
export function proxyPageGeminiSeats(
  canManage: boolean,
  bindLimitGemini: unknown,
  inventory:
    | {
        available?: boolean
        environments?: readonly {
          id: string
          name?: string | null
          proxy_id?: string | null
        }[]
      }
    | null
    | undefined
): GeminiSeats | null {
  if (!canManage || bindLimitGemini == null || !inventory?.available) {
    return null
  }
  return geminiSeats(Number(bindLimitGemini), inventory.environments)
}

/** The Gemini table's rows: every row except local egress, which Gemini does not use. */
export function proxyTakesGemini(prx: VmProxySnap): boolean {
  return !proxyIsLocal(prx)
}

/** List filter for the Gemini table: 「有空位 / 已满」 count Gemini seats; health filters as usual. */
export function proxyInGeminiFilter(
  prx: VmProxySnap,
  filter: ProxyFilter,
  seats: GeminiSeats
): boolean {
  if (filter === 'all') return true
  const { used, limit } = geminiSeatsOf(prx.id || '', seats)
  if (filter === 'open') return proxyBindable(prx) && used < limit
  if (filter === 'full') return used >= limit
  return proxyHealthKey(prx) === filter
}

/**
 * Rows of the Gemini table, in the main list's order. Region and health filters
 * apply as in the main table; 「有空位 / 已满」 and a search (which, as above,
 * keeps only rows with room) use Gemini seats. A search also matches the names
 * of the Gemini environments on a row. `query` must be trimmed and lower-case.
 */
export function proxyGeminiRows(
  sorted: VmProxySnap[],
  seats: GeminiSeats,
  {
    filter,
    query,
    inRegion,
    vmName,
  }: {
    filter: ProxyFilter
    query: string
    inRegion: (prx: VmProxySnap) => boolean
    vmName: (id: string) => string
  }
): VmProxySnap[] {
  return sorted.filter((prx) => {
    if (!proxyTakesGemini(prx) || !inRegion(prx)) return false
    if (!proxyInGeminiFilter(prx, filter, seats)) return false
    if (!query) return true
    if (!proxyInGeminiFilter(prx, 'open', seats)) return false
    return (
      proxyMatchesQuery(prx, query, vmName) ||
      geminiSeatsOf(prx.id || '', seats).ids.some((id) =>
        [id, seats.names.get(id)].some(
          (s) => !!s && s.toLowerCase().includes(query)
        )
      )
    )
  })
}
