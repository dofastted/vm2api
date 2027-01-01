import type { ProxyPoolPayload, ProxyPoolRow } from '@/types/panel-proxy'
import type { VmProxySnap } from '@/types/panel-vm'
import type { LocalProxyLabelOpts } from '@/lib/vm-status'
import {
  PROXY_RANDOM,
  NO_RANDOM_PROXY_MESSAGE,
  randomProxyIds,
  vmProxyOptions,
} from '@/features/proxies/account-proxy'
import { bindingReason } from '@/features/proxies/proxy-binding'
import {
  proxyBoundIds,
  proxyIsLocal,
  proxyLabel,
  readPositive,
} from '@/features/proxies/proxy-sort'

export { PROXY_RANDOM, NO_RANDOM_PROXY_MESSAGE }

export type BatchProxyChoice = typeof PROXY_RANDOM | string

export { verifyProxy } from '@/features/proxies/proxy-binding'

export type BatchProxySnap = ProxyPoolRow

export type BatchProxyPool = {
  proxies: BatchProxySnap[]
  poolLimit: number
  degradedPoolIds: Set<string>
}

export type BatchProxyResolution = {
  proxyId: string | null
  proxyLabel: string
  source: 'manual' | 'random'
  error?: string
}

export function extractBatchProxyPool(
  payload: ProxyPoolPayload | undefined
): BatchProxyPool {
  const proxies = payload?.proxies ?? []
  const tot = (payload?.totals ?? {}) as Record<string, unknown>
  const cfg = (payload?.config ?? {}) as Record<string, unknown>
  const poolLimit = readPositive(
    tot,
    'bind_limit',
    readPositive(cfg, 'bind_limit', 5)
  )
  const rawDegraded = payload?.config?.degraded_pool_ids
  const degradedPoolIds = new Set(
    Array.isArray(rawDegraded)
      ? rawDegraded.filter((id): id is string => typeof id === 'string' && !!id)
      : []
  )
  return { proxies, poolLimit, degradedPoolIds }
}

export function batchProxyDisplayLabel(
  prx: VmProxySnap | undefined,
  fallbackId: string | null,
  labelOpts?: LocalProxyLabelOpts | null
): string {
  if (!prx) return fallbackId || '—'
  if (proxyIsLocal(prx)) return `${proxyLabel(prx, labelOpts)}（直连）`
  if (!prx.host) return prx.label || prx.id || fallbackId || '—'
  return proxyLabel(prx, labelOpts) || prx.id || fallbackId || '—'
}

export function currentBatchProxy(
  row: { vmId?: string; proxyLabel: string; proxyId: string | null },
  pool: BatchProxyPool
) {
  const { vmId } = row
  if (!vmId) return row.proxyLabel
  const bound = pool.proxies.filter((p) => proxyBoundIds(p).includes(vmId))
  if (!bound.length) return pool.proxies.length ? '未绑定代理' : row.proxyLabel
  if (bound.length > 1) return '代理绑定冲突，请核对'
  const label = batchProxyDisplayLabel(bound[0], bound[0].id ?? null)
  return bound[0].id === row.proxyId ? label : `${label}（与所选代理不一致）`
}

export type BatchProxyRequest = {
  key: string
  choice: BatchProxyChoice
  stickyProxyId?: string | null
}

export function resolveBatchProxies(
  requests: readonly BatchProxyRequest[],
  pool: BatchProxyPool,
  opts?: { rng?: () => number; labelOpts?: LocalProxyLabelOpts | null }
): Map<string, BatchProxyResolution> {
  const rng = opts?.rng ?? Math.random
  const labelOpts = opts?.labelOpts ?? null
  const byId = new Map<string, BatchProxySnap>()
  const batchAssigned = new Map<string, number>()
  for (const p of pool.proxies) if (p.id) byId.set(p.id, p)

  const out = new Map<string, BatchProxyResolution>()
  const randomPending: BatchProxyRequest[] = []

  for (const req of requests) {
    const explicitId =
      req.choice !== PROXY_RANDOM ? req.choice : (req.stickyProxyId ?? null)
    if (!explicitId) {
      randomPending.push(req)
      continue
    }
    const prx = byId.get(explicitId)
    const source: 'manual' | 'random' =
      req.choice === PROXY_RANDOM ? 'random' : 'manual'
    const label = batchProxyDisplayLabel(prx, explicitId, labelOpts)
    const reason = prx && !proxyIsLocal(prx) && bindingReason(prx, 'codex')
    if (reason) {
      out.set(req.key, {
        proxyId: null,
        proxyLabel: label,
        source,
        error: reason,
      })
      continue
    }
    batchAssigned.set(explicitId, (batchAssigned.get(explicitId) ?? 0) + 1)
    out.set(req.key, {
      proxyId: explicitId,
      proxyLabel: label,
      source,
    })
  }

  const eligible = vmProxyOptions(pool.proxies, pool.poolLimit, {
    platform: 'codex',
    dedicated: pool.degradedPoolIds,
    nodeId: null,
  })
  const picked = randomProxyIds(
    eligible,
    randomPending.length,
    rng,
    batchAssigned
  )
  for (const [index, req] of randomPending.entries()) {
    const pid = picked[index]
    out.set(
      req.key,
      pid
        ? {
            proxyId: pid,
            proxyLabel: batchProxyDisplayLabel(byId.get(pid), pid, labelOpts),
            source: 'random',
          }
        : {
            proxyId: null,
            proxyLabel: '无可用代理',
            source: 'random',
            error: NO_RANDOM_PROXY_MESSAGE,
          }
    )
  }
  return out
}

export function formatCreateProxyError(
  proxyLabelText: string,
  code: string | undefined,
  fallback: string
): string {
  const name = proxyLabelText || '所选代理'
  if (code === 'proxy_bind_limit') {
    return `${name} 已达绑定上限，请更换代理后重试`
  }
  if (code === 'proxy_required') {
    return NO_RANDOM_PROXY_MESSAGE
  }
  return fallback
}
