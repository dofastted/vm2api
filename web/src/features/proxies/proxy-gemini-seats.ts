import type { ProxyPoolRow } from '@/types/panel-proxy'
import type { VmProxySnap } from '@/types/panel-vm'
import {
  type GeminiSeats,
  geminiInventoryOptions,
  geminiSeats,
  geminiSeatsOf,
} from '@/features/import/gemini-operations'
import {
  type ProxyFilter,
  proxyHealthKey,
  proxyIsInvalid,
  proxyIsLocal,
  proxyMatchesQuery,
} from './proxy-sort'

export function proxiesGeminiInventoryQueryOptions(enabled: boolean) {
  return {
    ...geminiInventoryOptions(),
    enabled,
    refetchInterval: false as const,
  }
}

export function proxyPageGeminiSeats(
  canManage: boolean,
  bindLimit: unknown,
  inventory:
    | {
        available?: boolean
        environments?: readonly {
          id: string
          name?: string | null
          proxy_id?: string | null
          auth_state?: string
        }[]
      }
    | null
    | undefined
): GeminiSeats | null {
  if (!canManage || bindLimit == null || !inventory?.available) {
    return null
  }
  return geminiSeats(Number(bindLimit), inventory.environments)
}

export function proxyTakesGemini(prx: VmProxySnap): boolean {
  return (
    !proxyIsLocal(prx) &&
    prx.address_family !== 6 &&
    ['socks5', 'socks5h', 'http'].includes(prx.kind || prx.scheme || 'socks5')
  )
}

export function canBindGemini(prx: ProxyPoolRow) {
  return (
    prx.eligibility?.gemini?.selectable ??
    (proxyTakesGemini(prx) && !proxyIsInvalid(prx))
  )
}

export function geminiNotConfigured(status?: {
  available: boolean
  host_installed?: boolean | null
  host_syncing?: boolean
  service?: { installed: boolean }
  payload?: { state: string }
  job?: { status: string } | null
}): boolean {
  if (!status) return false
  if (!status.available)
    return status.host_installed === false && !status.host_syncing
  return (
    status.service?.installed === false &&
    status.payload?.state === 'not_configured' &&
    status.job?.status !== 'running'
  )
}

export function proxyInGeminiFilter(
  prx: ProxyPoolRow,
  filter: ProxyFilter,
  seats: GeminiSeats
): boolean {
  if (filter === 'all') return true
  const usage = geminiSeatsOf(prx, seats)
  if (filter === 'open') return !!usage?.free && canBindGemini(prx)
  if (filter === 'full') return usage?.free === 0
  return proxyHealthKey(prx) === filter
}

export function geminiReferences(id: string, seats?: GeminiSeats | null) {
  return [...(seats?.use.get(id) ?? []), ...(seats?.inactive.get(id) ?? [])]
}

export function proxyMatchesAccount(
  prx: VmProxySnap,
  query: string,
  vmName: (id: string) => string,
  seats?: GeminiSeats | null
) {
  return (
    proxyMatchesQuery(prx, query, vmName) ||
    geminiReferences(prx.id || '', seats).some((id) =>
      [id, seats?.names.get(id)].some((s) => s?.toLowerCase().includes(query))
    )
  )
}
