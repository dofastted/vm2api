import type { PanelRole } from '@/types/panel-auth'
import type { ProxyPoolRow } from '@/types/panel-proxy'
import type { ProxyAnthropicProbe, VmProxySnap, Vm } from '@/types/panel-vm'
import { api } from '@/lib/api'
import { isCodexVm } from '@/lib/vm-kind'
import type { GeminiSeats } from '@/features/import/gemini-operations'
import { anthropicFailureText } from '@/features/proxies/proxy-anthropic'
import {
  proxyBoundIds,
  proxyIsLocal,
  proxyLabel,
} from '@/features/proxies/proxy-sort'
import { geminiReferences, proxyTakesGemini } from './proxy-gemini-seats'

export type ProxyBatchAction =
  'probe' | 'anthropic' | 'geo' | 'enable' | 'disable' | 'delete'

export type ProxyBatchSelection = {
  selectedIds: ReadonlySet<string>
  onToggle: (id: string, shiftKey?: boolean) => void
  onToggleMany?: (ids: string[], selected: boolean) => void
}

export type ProxyBatchPermissions = {
  probe: boolean
  geo: boolean
  toggle: boolean
  delete: boolean
}

/**
 * 对齐后端 `vm2-panel/src/acl.rs`：代理池管理接口（测通 / 测 Anthropic / 测地理 / 启停 / 删除）
 * 仅对 admin 开放；super / user 均无代理接口写权限。测 Anthropic 与测通同属 `probe`，不另设权限键。
 */
export function proxyBatchPermissions(
  role: PanelRole | string | null | undefined
): ProxyBatchPermissions {
  if (role === 'admin') {
    return { probe: true, geo: true, toggle: true, delete: true }
  }
  return { probe: false, geo: false, toggle: false, delete: false }
}

export function canUseProxyBatch(
  role: PanelRole | string | null | undefined
): boolean {
  const p = proxyBatchPermissions(role)
  return p.probe || p.geo || p.toggle || p.delete
}

/**
 * 探测失败或因连续失败自动下线的代理（不含策略屏蔽与运维手动禁用）。
 * 对齐 `proxy-core` 的 `manual_disable`：手动禁用会把 status 设为 dead 且清空 last_error，
 * 连续探测失败下线则会保留 last_error。
 */
export function isProxyFailedOrDead(proxy: VmProxySnap): boolean {
  if (proxy.blocked_reason) return false
  if (proxy.status === 'fail') return true
  if (proxy.status === 'dead') {
    return proxy.enabled !== false || Boolean(proxy.last_error)
  }
  return false
}

export function isProxyIdleExternal(
  proxy: VmProxySnap,
  gemini?: GeminiSeats | null
): boolean {
  return (
    !proxyIsLocal(proxy) &&
    proxyBoundIds(proxy).length === 0 &&
    (gemini !== null || !proxyTakesGemini(proxy)) &&
    geminiReferences(proxy.id || '', gemini).length === 0
  )
}

export type ProxyBatchPartition = {
  eligible: VmProxySnap[]
  skipped: { proxy: VmProxySnap; reason: string }[]
}

/** 按操作语义拆分可执行代理与自动跳过代理，避免向不可用或状态已匹配的条目发冗余请求。 */
export function partitionProxyBatchTargets(
  action: ProxyBatchAction,
  selected: readonly VmProxySnap[]
): ProxyBatchPartition {
  const eligible: VmProxySnap[] = []
  const skipped: { proxy: VmProxySnap; reason: string }[] = []

  for (const proxy of selected) {
    if (!proxy.id) {
      skipped.push({ proxy, reason: '缺少代理 ID' })
      continue
    }
    if (action === 'probe' || action === 'anthropic' || action === 'geo') {
      if (proxy.blocked_reason) {
        skipped.push({
          proxy,
          reason:
            proxy.blocked_reason === 'ipv6_disabled'
              ? 'IPv6 出口已关闭'
              : '受策略限制，暂不支持检测',
        })
      } else {
        eligible.push(proxy)
      }
      continue
    }
    if (action === 'enable') {
      if (proxy.enabled !== false) {
        skipped.push({ proxy, reason: '已处于启用状态' })
      } else {
        eligible.push(proxy)
      }
      continue
    }
    if (action === 'disable') {
      if (proxy.enabled === false) {
        skipped.push({ proxy, reason: '已处于禁用状态' })
      } else {
        eligible.push(proxy)
      }
      continue
    }
    eligible.push(proxy)
  }

  return { eligible, skipped }
}

export type ProxyBatchImpact = {
  boundProxies: number
  totalBoundVms: number
  accounts: string[]
  localCount: number
}

export function codexIds(
  proxy: ProxyPoolRow,
  vmById?: ReadonlyMap<string, Vm>
) {
  return new Set(
    proxy.bound_codex_vm_ids ??
      proxyBoundIds(proxy).filter((id) => {
        const vm = vmById?.get(id)
        return vm && isCodexVm(vm)
      })
  )
}

export function summarizeProxyBatchImpact(
  targets: readonly VmProxySnap[],
  gemini?: GeminiSeats | null,
  vmById?: ReadonlyMap<string, Vm>
): ProxyBatchImpact {
  let boundProxies = 0
  let localCount = 0
  const vms = new Map<string, string>()
  const environments = new Map<string, string>()
  for (const proxy of targets) {
    if (proxyIsLocal(proxy)) localCount += 1
    const ids = proxyBoundIds(proxy)
    const codex = codexIds(proxy, vmById)
    const envs = geminiReferences(proxy.id || '', gemini)
    if (ids.length || envs.length) boundProxies += 1
    for (const id of ids) {
      const name = vmById?.get(id)?.name
      vms.set(
        id,
        `${codex.has(id) ? 'Codex' : 'Claude'} · ${name && name !== id ? `${name} (${id})` : id}`
      )
    }
    for (const id of envs) {
      const name = gemini?.names.get(id)
      const inactive = gemini?.inactive.get(proxy.id || '')?.includes(id)
      environments.set(
        id,
        `Gemini · ${name && name !== id ? `${name} (${id})` : id}${inactive ? '（已停用，保留绑定）' : ''}`
      )
    }
  }
  return {
    boundProxies,
    totalBoundVms: vms.size,
    accounts: [...vms.values(), ...environments.values()],
    localCount,
  }
}

/** 支持普通单选切换与 Shift+点击区间连选。 */
export function toggleProxyRangeSelection(
  orderedIds: readonly string[],
  current: ReadonlySet<string>,
  clickedId: string,
  anchorId: string | null,
  shiftKey = false
): Set<string> {
  const next = new Set(current)
  if (shiftKey && anchorId) {
    const from = orderedIds.indexOf(anchorId)
    const to = orderedIds.indexOf(clickedId)
    if (from >= 0 && to >= 0) {
      const targetChecked = !current.has(clickedId)
      const [start, end] = from <= to ? [from, to] : [to, from]
      for (let i = start; i <= end; i += 1) {
        if (targetChecked) next.add(orderedIds[i])
        else next.delete(orderedIds[i])
      }
      return next
    }
  }
  if (next.has(clickedId)) next.delete(clickedId)
  else next.add(clickedId)
  return next
}

/** 快捷勾选：返回当前可见列表中「失败/失效」或「空闲外部代理」的 ID。 */
export function quickSelectProxyIds(
  visible: readonly VmProxySnap[],
  kind: 'failed' | 'idle',
  gemini?: GeminiSeats | null
): string[] {
  return visible
    .filter(
      (proxy) =>
        Boolean(proxy.id) &&
        (kind === 'failed'
          ? isProxyFailedOrDead(proxy)
          : isProxyIdleExternal(proxy, gemini))
    )
    .map((proxy) => proxy.id as string)
}

export function proxyBatchConfirmPhrase(
  action: ProxyBatchAction,
  count: number
): string | null {
  if (action === 'delete') return `DELETE ${count}`
  return null
}

export function matchesProxyBatchConfirmPhrase(
  action: ProxyBatchAction,
  count: number,
  input: string
): boolean {
  const expected = proxyBatchConfirmPhrase(action, count)
  if (!expected) return true
  return input.trim().toUpperCase().replace(/\s+/g, ' ') === expected
}

export type ProxyBatchItemStatus = 'succeeded' | 'failed' | 'cancelled'

export type ProxyBatchItemOutcome = {
  id: string
  label: string
  status: ProxyBatchItemStatus
  warning?: string
  error?: string
}

export type ProxyBatchProgress = {
  total: number
  completed: number
  currentId: string | null
  outcomes: ProxyBatchItemOutcome[]
}

export type ProxyProbeApiResponse = {
  probe?: {
    ok?: boolean
    error?: string | null
    scope?: string
    latency_ms?: number | null
  }
}

export type ProxyAnthropicApiResponse = {
  proxy?: VmProxySnap
  anthropic?: ProxyAnthropicProbe | null
}

export type ProxyGeoApiResponse = {
  geo?: {
    country?: string | null
    country_code?: string | null
    timezone?: string | null
  } | null
}

export type ProxyBatchExecutor = {
  probe: (proxy: VmProxySnap) => Promise<ProxyProbeApiResponse>
  anthropic: (proxy: VmProxySnap) => Promise<ProxyAnthropicApiResponse>
  geo: (proxy: VmProxySnap) => Promise<ProxyGeoApiResponse>
  setEnabled: (proxy: VmProxySnap, enabled: boolean) => Promise<unknown>
  remove: (proxy: VmProxySnap) => Promise<unknown>
}

/** 单条检测与批量共用同一个请求，避免两处各拼一遍地址。 */
export function probeProxyAnthropic(id: string) {
  return api<ProxyAnthropicApiResponse>(
    `/api/panel/proxies/${encodeURIComponent(id)}/anthropic-probe`,
    { method: 'POST' }
  )
}

export const defaultProxyBatchExecutor: ProxyBatchExecutor = {
  probe: (proxy) =>
    api<ProxyProbeApiResponse>(
      `/api/panel/proxies/${encodeURIComponent(proxy.id || '')}/probe`,
      { method: 'POST' }
    ),
  anthropic: (proxy) => probeProxyAnthropic(proxy.id || ''),
  geo: (proxy) =>
    api<ProxyGeoApiResponse>(
      `/api/panel/proxies/${encodeURIComponent(proxy.id || '')}/geo`,
      {
        method: 'POST',
        body: JSON.stringify({ force: true }),
      }
    ),
  setEnabled: (proxy, enabled) =>
    api(
      `/api/panel/proxies/${encodeURIComponent(proxy.id || '')}/${enabled ? 'enable' : 'disable'}`,
      { method: 'POST' }
    ),
  remove: (proxy) =>
    api(`/api/panel/proxies/${encodeURIComponent(proxy.id || '')}`, {
      method: 'DELETE',
    }),
}

function errorMessageOf(err: unknown): string {
  if (err instanceof Error && err.message) return err.message
  return String(err || '操作失败')
}

export function proxyDisplayTitle(proxy: VmProxySnap): string {
  return proxyLabel(proxy) || proxy.id || ''
}

/**
 * 代理批量执行器：
 * - 测通 / 测 Anthropic / 测地理 / 启停：限流并发 3，兼顾速度与单进程控制面负载。
 * - 删除：严格串行（并发 1），逐条解绑槽位、停出口容器并落盘，避免并发写冲突。
 * - 测通返回 HTTP 200 但 `probe.ok === false` 时记为失败并保留勾选，便于直接禁用或删除。
 * - 测 Anthropic 同样是 HTTP 200 + `anthropic.ok === false` 记失败；响应里没有 `anthropic`
 *   不能证明连通，也记失败。它只是信息，失败不意味着代理该被禁用。
 */
export async function runProxyBatchOperation(opts: {
  action: ProxyBatchAction
  targets: readonly VmProxySnap[]
  shouldStop?: () => boolean
  onProgress?: (progress: ProxyBatchProgress) => void
  executor?: ProxyBatchExecutor
}): Promise<ProxyBatchProgress> {
  const {
    action,
    shouldStop = () => false,
    onProgress,
    executor = defaultProxyBatchExecutor,
  } = opts

  const queue = opts.targets.filter((proxy) => Boolean(proxy.id))
  const total = queue.length
  const outcomes: ProxyBatchItemOutcome[] = []
  let completed = 0

  const emit = (currentId: string | null) => {
    onProgress?.({
      total,
      completed,
      currentId,
      outcomes: outcomes.filter(Boolean),
    })
  }

  emit(queue[0]?.id ?? null)

  const runOne = async (proxy: VmProxySnap): Promise<ProxyBatchItemOutcome> => {
    const id = proxy.id || ''
    const label = proxyDisplayTitle(proxy)
    try {
      if (action === 'probe') {
        const res = await executor.probe(proxy)
        if (res?.probe && res.probe.ok === false) {
          return {
            id,
            label,
            status: 'failed',
            error: res.probe.error || '连接失败',
          }
        }
        return { id, label, status: 'succeeded' }
      }
      if (action === 'anthropic') {
        const res = await executor.anthropic(proxy)
        if (!res?.anthropic) {
          return { id, label, status: 'failed', error: '未返回检测结果' }
        }
        if (!res.anthropic.ok) {
          return {
            id,
            label,
            status: 'failed',
            error: anthropicFailureText(res.anthropic),
          }
        }
        return { id, label, status: 'succeeded' }
      }
      if (action === 'geo') {
        await executor.geo(proxy)
        return { id, label, status: 'succeeded' }
      }
      if (action === 'enable' || action === 'disable') {
        await executor.setEnabled(proxy, action === 'enable')
        return { id, label, status: 'succeeded' }
      }
      await executor.remove(proxy)
      return { id, label, status: 'succeeded' }
    } catch (err) {
      return {
        id,
        label,
        status: 'failed',
        error: errorMessageOf(err),
      }
    }
  }

  const concurrency = action === 'delete' ? 1 : 3
  let cursor = 0

  const worker = async () => {
    while (cursor < queue.length) {
      const idx = cursor
      cursor += 1
      const proxy = queue[idx]
      const id = proxy.id || ''
      const label = proxyDisplayTitle(proxy)
      if (shouldStop()) {
        outcomes[idx] = { id, label, status: 'cancelled' }
        completed += 1
        emit(null)
        continue
      }
      emit(id)
      const outcome = await runOne(proxy)
      outcomes[idx] = outcome
      completed += 1
      const nextPending = queue[cursor]?.id ?? null
      emit(shouldStop() ? null : nextPending)
    }
  }

  const workers = Array.from(
    { length: Math.min(concurrency, Math.max(1, queue.length)) },
    () => worker()
  )
  await Promise.all(workers)

  const finalProgress: ProxyBatchProgress = {
    total,
    completed,
    currentId: null,
    outcomes: outcomes.filter(Boolean),
  }
  emit(null)
  return finalProgress
}

/** 汇总页底部提示：失败项保持勾选后能做什么。测 Anthropic 失败不应引导去禁用 / 删除代理。 */
export function proxyBatchKeepSelectedHint(action: ProxyBatchAction): string {
  if (action === 'probe') {
    return '探测失败或未执行的代理仍保持勾选状态，可直接批量禁用或删除。'
  }
  if (action === 'anthropic') {
    return '检测失败或未执行的代理仍保持勾选状态，可直接重试。该检测不影响代理的健康状态与槽位绑定。'
  }
  return '失败或未执行的代理仍保持勾选状态，可直接重试。'
}

export type ProxyBatchSummaryCounts = {
  succeeded: number
  warned: number
  failed: number
  cancelled: number
}

export function summarizeProxyBatchOutcomes(
  outcomes: readonly ProxyBatchItemOutcome[]
): ProxyBatchSummaryCounts {
  let succeeded = 0
  let warned = 0
  let failed = 0
  let cancelled = 0
  for (const item of outcomes) {
    if (item.status === 'succeeded') {
      succeeded += 1
      if (item.warning) warned += 1
    } else if (item.status === 'failed') {
      failed += 1
    } else if (item.status === 'cancelled') {
      cancelled += 1
    }
  }
  return { succeeded, warned, failed, cancelled }
}
