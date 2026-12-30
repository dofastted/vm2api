import type { ProxyPoolPayload } from '@/types/panel-proxy'
import type { VmProxySnap } from '@/types/panel-vm'
import type { LocalProxyLabelOpts } from '@/lib/vm-status'
import {
  proxyBindLimit,
  proxyBoundIds,
  proxyIsLocal,
  proxyLabel,
  proxyLocalNodeId,
  proxyOptionLabel,
  proxyRemaining,
  readPositive,
  sortedProxiesByAvailability,
} from '@/features/proxies/proxy-sort'

/** 逐账号出口的默认哨兵：从当前可用、对 Codex 开放、有空位的外部代理里随机分散选取。 */
export const PROXY_RANDOM = '__random__'

export type BatchProxyChoice = typeof PROXY_RANDOM | string

export const NO_RANDOM_PROXY_MESSAGE =
  '没有可用的随机代理（对 Codex 开放的外部代理已绑满或不可用，不会自动直连）'

export type BatchProxySnap = VmProxySnap & {
  owner_user_id?: string | null
}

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
  const proxies = (payload?.proxies ?? []) as BatchProxySnap[]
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

/** 代理是否对平台 Codex 批量导入开放（排除租户专属代理、降级插件专属池和远端节点本地代理）。 */
export function isCodexOpenPlatformProxy(
  prx: BatchProxySnap,
  pool: BatchProxyPool
): boolean {
  if (!prx.id) return false
  if (prx.owner_user_id) return false
  if (pool.degradedPoolIds.has(prx.id)) return false
  if (proxyIsLocal(prx) && proxyLocalNodeId(prx)) return false
  return true
}

/** 是否可被“随机代理”自动选中：必须是可用、对 Codex 开放、有空位的非本地代理（绝不悄悄直连）。 */
export function isCodexRandomEligible(
  prx: BatchProxySnap,
  pool: BatchProxyPool
): boolean {
  if (!isCodexOpenPlatformProxy(prx, pool)) return false
  if (proxyIsLocal(prx)) return false
  if (prx.enabled === false || prx.blocked_reason) return false
  if (prx.status === 'dead' || prx.status === 'fail') return false
  return proxyRemaining(prx, '', pool.poolLimit) > 0
}

/** 手动下拉可见的选项：可用的外部代理 + 本机本地代理（明确标出直连）；已满但健康的也保留便于查看，但满额时后端/结果会明确提示。 */
export function codexSelectableProxies(pool: BatchProxyPool): {
  selectable: VmProxySnap[]
  randomEligible: VmProxySnap[]
  randomSeats: number
} {
  const open = pool.proxies.filter(
    (p) =>
      isCodexOpenPlatformProxy(p, pool) &&
      p.enabled !== false &&
      !p.blocked_reason &&
      p.status !== 'dead' &&
      p.status !== 'fail'
  )
  // 外部代理排前，本地代理放最后，避免误选直连。
  const sorted = sortedProxiesByAvailability(open, '', pool.poolLimit).sort(
    (a, b) => Number(proxyIsLocal(a)) - Number(proxyIsLocal(b))
  )
  const randomEligible = sorted.filter((p) => isCodexRandomEligible(p, pool))
  const randomSeats = randomEligible.reduce(
    (sum, p) => sum + proxyRemaining(p, '', pool.poolLimit),
    0
  )
  return { selectable: sorted, randomEligible, randomSeats }
}

export function batchProxyOptionLabel(
  prx: VmProxySnap,
  poolLimit: number,
  labelOpts?: LocalProxyLabelOpts | null
): string {
  const base = proxyOptionLabel(prx, poolLimit, labelOpts)
  const rem = proxyRemaining(prx, '', poolLimit)
  const full = rem <= 0 ? ' · 已满' : ''
  if (proxyIsLocal(prx)) {
    return `${base}（本机直连）${full}`
  }
  return `${base}${full}`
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
  const remaining = new Map<string, number>()
  const limitById = new Map<string, number>()
  const batchAssigned = new Map<string, number>()

  for (const p of pool.proxies) {
    if (!p.id) continue
    byId.set(p.id, p)
    const limit = proxyBindLimit(p, pool.poolLimit)
    const used = proxyBoundIds(p).length
    limitById.set(p.id, limit)
    remaining.set(p.id, Math.max(0, limit - used))
    batchAssigned.set(p.id, 0)
  }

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
    const rem = remaining.get(explicitId) ?? 0
    if (rem > 0) {
      remaining.set(explicitId, rem - 1)
    }
    batchAssigned.set(explicitId, (batchAssigned.get(explicitId) ?? 0) + 1)
    out.set(req.key, {
      proxyId: explicitId,
      proxyLabel: label,
      source,
    })
  }

  // Step 2: 随机代理分散分配（仅可用、对 Codex 开放、非本地、有空位）
  const eligible = pool.proxies.filter(
    (p) =>
      p.id &&
      isCodexOpenPlatformProxy(p, pool) &&
      !proxyIsLocal(p) &&
      p.enabled !== false &&
      !p.blocked_reason &&
      p.status !== 'dead' &&
      p.status !== 'fail'
  )

  for (const req of randomPending) {
    const candidates = eligible.filter((p) => (remaining.get(p.id!) ?? 0) > 0)
    if (candidates.length === 0) {
      out.set(req.key, {
        proxyId: null,
        proxyLabel: '无可用代理',
        source: 'random',
        error: NO_RANDOM_PROXY_MESSAGE,
      })
      continue
    }
    const minBatch = Math.min(
      ...candidates.map((p) => batchAssigned.get(p.id!) ?? 0)
    )
    const leastBatch = candidates.filter(
      (p) => (batchAssigned.get(p.id!) ?? 0) === minBatch
    )
    const totalUsed = (p: VmProxySnap) =>
      (limitById.get(p.id!) ?? pool.poolLimit) - (remaining.get(p.id!) ?? 0)
    const minTotal = Math.min(...leastBatch.map(totalUsed))
    const ties = leastBatch.filter((p) => totalUsed(p) === minTotal)
    const picked = ties[Math.floor(rng() * ties.length)] ?? ties[0]
    const pid = picked.id!
    remaining.set(pid, Math.max(0, (remaining.get(pid) ?? 0) - 1))
    batchAssigned.set(pid, (batchAssigned.get(pid) ?? 0) + 1)
    out.set(req.key, {
      proxyId: pid,
      proxyLabel: batchProxyDisplayLabel(picked, pid, labelOpts),
      source: 'random',
    })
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
