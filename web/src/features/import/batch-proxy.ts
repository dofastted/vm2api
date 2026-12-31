import type { ProxyPoolPayload, ProxyPoolRow } from '@/types/panel-proxy'
import type { VmProxySnap } from '@/types/panel-vm'
import type { LocalProxyLabelOpts } from '@/lib/vm-status'
import {
  PROXY_RANDOM,
  NO_RANDOM_PROXY_MESSAGE,
  randomProxyIds,
  vmProxyOptions,
} from '@/features/proxies/account-proxy'
import {
  proxyIsLocal,
  proxyLabel,
  readPositive,
} from '@/features/proxies/proxy-sort'

export { PROXY_RANDOM, NO_RANDOM_PROXY_MESSAGE }

export type BatchProxyChoice = typeof PROXY_RANDOM | string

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
  return proxyLabel(prx, labelOpts) || prx.id || fallbackId || '—'
}

export type BatchProxyRequest = {
  key: string
  choice: BatchProxyChoice
  /** 重试时在用户未改选的情况下沿用的上一次代理 ID。 */
  stickyProxyId?: string | null
}

/**
 * 为一批待导入账号分配代理：
 * 1. 先处理手动指定与重试沿用，扣减它们占用的空位，避免随机项抢占手动项的名额；
 * 2. 随机项只从当前可用、对 Codex 开放、非本地且有余位的代理里选，按「本批最少分配 → 总占用最少 → 随机打散」尽量分散；
 * 3. 无可用外部代理时不悄悄直连，直接返回明确错误。
 */
export function resolveBatchProxies(
  requests: readonly BatchProxyRequest[],
  pool: BatchProxyPool,
  opts?: { rng?: () => number; labelOpts?: LocalProxyLabelOpts | null }
): Map<string, BatchProxyResolution> {
  const rng = opts?.rng ?? Math.random
  const labelOpts = opts?.labelOpts ?? null
  const byId = new Map<string, VmProxySnap>()
  const batchAssigned = new Map<string, number>()
  for (const p of pool.proxies) if (p.id) byId.set(p.id, p)

  const out = new Map<string, BatchProxyResolution>()
  const randomPending: BatchProxyRequest[] = []

  // Step 1: 手动选择 & 重试沿用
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
    batchAssigned.set(explicitId, (batchAssigned.get(explicitId) ?? 0) + 1)
    out.set(req.key, {
      proxyId: explicitId,
      proxyLabel: label,
      source,
    })
  }

  // Step 2: 随机代理分散分配（仅可用、对 Codex 开放、非本地、有空位）
  const eligible = vmProxyOptions(pool.proxies, pool.poolLimit, {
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
