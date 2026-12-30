import type {
  Vm,
  VmArchivedCycleSummary,
  VmBillingPeriod,
  VmClosedWindow,
  VmCycleDelta,
  VmCyclePair,
  VmDetailPayload,
  VmWindowProjection,
} from '@/types/panel-vm'
import { credTypeOf } from '@/lib/cred-type'
import { fmtResetClock, resetCountdown } from '@/lib/fable-status'
import { fmtNum } from '@/lib/format'
import { fmtWindowSpan } from '@/lib/vm-usage'
import { codexWindowMode, vmWindows } from '@/features/vm/vm-rack-model'
import {
  projectionView,
  type ProjectionView,
} from '@/features/vm/vm-stats-model'

export function compactTokens(n: number): string {
  if (!Number.isFinite(n) || n <= 0) return '0'
  if (n >= 1e9) return `${(n / 1e9).toFixed(2)}B`
  if (n >= 1e6) return `${(n / 1e6).toFixed(2)}M`
  if (n >= 1e3) return `${(n / 1e3).toFixed(1)}K`
  return fmtNum(n)
}

function periodTotalTokens(p: VmBillingPeriod | null | undefined): number {
  if (!p) return 0
  return (
    (Number(p.input_tokens) || 0) +
    (Number(p.output_tokens) || 0) +
    (Number(p.cache_read_tokens) || 0) +
    (Number(p.cache_creation_tokens) || 0)
  )
}

function clampPct(v: number | null | undefined): number | null {
  if (v == null || !Number.isFinite(v)) return null
  return Math.max(0, Math.min(100, v))
}

function pctFromRatio(ratio: number | null | undefined): number | null {
  if (ratio == null || !Number.isFinite(ratio)) return null
  return clampPct(ratio * 100)
}

function shortCredentialTag(
  credentialKey: string | null | undefined,
  vm: Vm
): string | null {
  const email = String(vm.email || '').trim()
  if (email) return email
  const key = String(credentialKey || '').trim()
  if (!key) return null
  if (key.length <= 24) return key
  const idx = key.indexOf(':')
  if (idx > 0 && idx < 16) {
    const prefix = key.slice(0, idx + 1)
    const rest = key.slice(idx + 1)
    return `${prefix}${rest.slice(0, 8)}…${rest.slice(-4)}`
  }
  return `${key.slice(0, 10)}…${key.slice(-6)}`
}

export type CyclePreviousView = {
  hasRecord: boolean
  span: string
  usedPct: number | null
  cost: number
  tokens: number
  requests: number
  estimatedTotalUsd: number | null
  coverageComplete: boolean
  sourceLabel: string
}

export type CycleCurrentView = {
  span: string
  resetClock: string | null
  resetCountdown: string | null
  usedPct: number | null
  cost: number
  tokens: number
  requests: number
  estimatedTotalUsd: number | null
  remainingUsd: number | null
  coverageComplete: boolean
}

export type CycleDeltaView = {
  costDiffUsd: number
  costDiffPct: number | null
  ratioDiffPct: number | null
  tokensDiff: number
  requestsDiff: number
  estimatedTotalDiffUsd: number | null
}

export type ArchivedCycleRowView = {
  start: string
  end: string
  span: string
  usedPct: number | null
  cost: number
  tokens: number
  requests: number
  estimatedTotalUsd: number | null
  coverageComplete: boolean
}

export type CycleCardView = {
  kind: '5h' | '7d'
  title: string
  subtitle: string
  prevHeading: string
  curHeading: string
  previous: CyclePreviousView
  current: CycleCurrentView
  projection: ProjectionView
  delta: CycleDeltaView | null
  recentCycles: ArchivedCycleRowView[]
}

export type CycleComparisonView = {
  applicable: boolean
  weeklyOnly: boolean
  credentialTag: string | null
  storageSummaryOnly: boolean
  cycles: CycleCardView[]
}

function sourceTag(source: string | undefined): string {
  if (source === 'persisted') return '持久化摘要'
  if (source === 'merged') return '摘要 + 实时'
  return '周期统计'
}

/** 仅当上一周期完整覆盖、已用 >= 5%、无未计价请求且有真实花费时才推算满额容量。 */
function previousEstimatedTotalUsd(
  prev: VmClosedWindow | null | undefined
): number | null {
  if (!prev) return null
  if (prev.unpriced > 0 || prev.coverage_complete === false) return null
  if (
    prev.estimated_total_usd != null &&
    Number.isFinite(prev.estimated_total_usd) &&
    prev.estimated_total_usd > 0
  ) {
    return prev.estimated_total_usd
  }
  const cost = Number(prev.total_cost) || 0
  if (prev.used_ratio >= 0.05 && cost > 0) {
    return cost / Math.min(1, prev.used_ratio)
  }
  return null
}

function synthesizeDelta(
  curCost: number,
  curTokens: number,
  curReqs: number,
  curRatio: number | null,
  curEst: number | null,
  prev: VmClosedWindow | null | undefined,
  backendDelta: VmCycleDelta | null | undefined
): CycleDeltaView | null {
  if (backendDelta) {
    return {
      costDiffUsd: Number(backendDelta.cost_diff_usd) || 0,
      costDiffPct:
        backendDelta.cost_diff_pct == null
          ? null
          : Number(backendDelta.cost_diff_pct),
      ratioDiffPct:
        backendDelta.used_ratio_diff == null
          ? null
          : Number(backendDelta.used_ratio_diff) * 100,
      tokensDiff: Number(backendDelta.tokens_diff) || 0,
      requestsDiff: Number(backendDelta.requests_diff) || 0,
      estimatedTotalDiffUsd:
        backendDelta.estimated_total_diff_usd == null
          ? null
          : Number(backendDelta.estimated_total_diff_usd),
    }
  }
  if (!prev) return null
  const prevCost = Number(prev.total_cost) || 0
  const costDiffUsd = curCost - prevCost
  const costDiffPct =
    prevCost > 0 ? ((curCost - prevCost) / prevCost) * 100 : null
  const ratioDiffPct =
    curRatio != null && Number.isFinite(prev.used_ratio)
      ? (curRatio - prev.used_ratio) * 100
      : null
  const prevEst = previousEstimatedTotalUsd(prev)
  return {
    costDiffUsd,
    costDiffPct,
    ratioDiffPct,
    tokensDiff: curTokens - (Number(prev.tokens) || 0),
    requestsDiff: curReqs - (Number(prev.requests) || 0),
    estimatedTotalDiffUsd:
      curEst != null && prevEst != null ? curEst - prevEst : null,
  }
}

function archivedEstimatedTotalUsd(row: VmArchivedCycleSummary): number | null {
  if ((Number(row.unpriced) || 0) > 0 || row.coverage_complete === false) {
    return null
  }
  if (
    row.estimated_total_usd != null &&
    Number.isFinite(row.estimated_total_usd) &&
    row.estimated_total_usd > 0
  ) {
    return row.estimated_total_usd
  }
  const cost = Number(row.total_cost) || 0
  if (row.used_ratio >= 0.05 && cost > 0) {
    return cost / Math.min(1, row.used_ratio)
  }
  return null
}

function mapRecentCycles(
  rows: VmArchivedCycleSummary[] | null | undefined
): ArchivedCycleRowView[] {
  if (!Array.isArray(rows) || rows.length === 0) return []
  return rows.slice(0, 12).map((row) => ({
    start: row.start,
    end: row.end,
    span: fmtWindowSpan(row.start, row.end),
    usedPct: pctFromRatio(row.used_ratio),
    cost: Number(row.total_cost) || 0,
    tokens: Number(row.tokens) || 0,
    requests: Number(row.requests) || 0,
    estimatedTotalUsd: archivedEstimatedTotalUsd(row),
    coverageComplete: row.coverage_complete !== false,
  }))
}

function buildOneCycle(
  kind: '5h' | '7d',
  vm: Vm,
  billing: VmDetailPayload['billing'],
  now: number
): CycleCardView {
  const pair: VmCyclePair | null | undefined =
    kind === '5h'
      ? billing?.cycle_comparison?.window_5h
      : billing?.cycle_comparison?.window_7d
  const liveWindow = vmWindows(vm, now).find((w) => w.key === kind)
  const rawPeriod = kind === '5h' ? billing?.window_5h : billing?.window_7d
  const prevRaw: VmClosedWindow | null | undefined =
    pair?.previous ??
    (kind === '5h' ? billing?.prev_window_5h : billing?.prev_window_7d)
  const liveEstimate = kind === '5h' ? vm.estimate_5h : vm.estimate_7d
  const rawProjection: VmWindowProjection | null | undefined =
    pair?.projection ??
    (kind === '5h'
      ? billing?.window_5h_projection
      : billing?.window_7d_projection)

  const cur = pair?.current
  const curRatio =
    cur?.used_ratio != null
      ? Number(cur.used_ratio)
      : liveWindow?.pct != null
        ? liveWindow.pct / 100
        : null
  const curPct = pctFromRatio(curRatio)
  const curCost =
    cur != null
      ? Number(cur.total_cost) || 0
      : rawPeriod
        ? Number(rawPeriod.total_cost) || 0
        : Number(kind === '5h' ? vm.window_5h_cost : vm.window_7d_cost) || 0
  const curTokens =
    cur != null
      ? Number(cur.tokens) || 0
      : rawPeriod
        ? periodTotalTokens(rawPeriod)
        : Number(kind === '5h' ? vm.window_5h_tokens : vm.window_7d_tokens) || 0
  const curRequests =
    cur != null
      ? Number(cur.requests) || 0
      : rawPeriod
        ? Number(rawPeriod.requests) || 0
        : Number(
            kind === '5h' ? vm.window_5h_requests : vm.window_7d_requests
          ) || 0

  const startIso =
    cur?.start ??
    (kind === '5h' ? billing?.window_5h_start : billing?.window_7d_start) ??
    null
  const endIso =
    cur?.end ??
    (typeof liveWindow?.reset === 'string' ? liveWindow.reset : null) ??
    (kind === '5h' ? vm.reset_5h : vm.reset_7d) ??
    null
  const resetClock = vm.has_token ? fmtResetClock(endIso) : null
  const resetLeft = vm.has_token ? resetCountdown(endIso, now) : null
  const curSpan =
    startIso && endIso
      ? fmtWindowSpan(startIso, endIso)
      : resetClock
        ? `重置 ${resetClock}`
        : liveWindow?.note || '等待周期探测'

  const proj = projectionView(rawProjection, liveEstimate, Boolean(prevRaw))
  const curEst =
    cur?.estimated_total_usd != null && Number.isFinite(cur.estimated_total_usd)
      ? cur.estimated_total_usd
      : proj.total
  const curRemain =
    cur?.remaining_usd != null && Number.isFinite(cur.remaining_usd)
      ? cur.remaining_usd
      : proj.remaining

  const prevEst = previousEstimatedTotalUsd(prevRaw)

  const previous: CyclePreviousView = prevRaw
    ? {
        hasRecord: true,
        span: fmtWindowSpan(prevRaw.start, prevRaw.end),
        usedPct: pctFromRatio(prevRaw.used_ratio),
        cost: Number(prevRaw.total_cost) || 0,
        tokens: Number(prevRaw.tokens) || periodTotalTokens(prevRaw),
        requests: Number(prevRaw.requests) || 0,
        estimatedTotalUsd: prevEst,
        coverageComplete: prevRaw.coverage_complete !== false,
        sourceLabel: sourceTag(prevRaw.source),
      }
    : {
        hasRecord: false,
        span: '等待首次周期翻转后归档',
        usedPct: null,
        cost: 0,
        tokens: 0,
        requests: 0,
        estimatedTotalUsd: null,
        coverageComplete: false,
        sourceLabel: '暂无归档',
      }

  const current: CycleCurrentView = {
    span: curSpan,
    resetClock,
    resetCountdown: resetLeft,
    usedPct: curPct,
    cost: curCost,
    tokens: curTokens,
    requests: curRequests,
    estimatedTotalUsd: curEst,
    remainingUsd: curRemain,
    coverageComplete:
      cur?.coverage_complete ?? liveEstimate?.status !== 'log_gap',
  }

  const delta = synthesizeDelta(
    curCost,
    curTokens,
    curRequests,
    curRatio,
    curEst,
    prevRaw,
    pair?.delta
  )
  const recentCycles = mapRecentCycles(
    kind === '5h'
      ? billing?.cycle_comparison?.recent_cycles_5h
      : billing?.cycle_comparison?.recent_cycles_7d
  )

  return kind === '5h'
    ? {
        kind: '5h',
        title: '5 小时周期对比',
        subtitle: '上个 5 小时 vs 本次 5 小时',
        prevHeading: '上个 5 小时周期',
        curHeading: '本次 5 小时周期',
        previous,
        current,
        projection: proj,
        delta,
        recentCycles,
      }
    : {
        kind: '7d',
        title: '7 天周期对比',
        subtitle: '上个 7 天 vs 本次 7 天 / 下次重置周期',
        prevHeading: '上个 7 天周期',
        curHeading: '本次 7 天周期',
        previous,
        current,
        projection: proj,
        delta,
        recentCycles,
      }
}

/** 构建单凭证 5H / 7D 周期统计对比视图模型（纯函数，便于单测）。 */
export function buildCycleComparisonView(
  vm: Vm,
  billing: VmDetailPayload['billing'] | null | undefined,
  now: number
): CycleComparisonView {
  const metered = credTypeOf(vm) === 'apikey'
  const explicitlyUnbound = vm.has_token === false
  const hasBoundCredential =
    !explicitlyUnbound &&
    Boolean(
      vm.has_token ||
      billing?.cycle_comparison?.credential_key ||
      billing?.prev_window_5h ||
      billing?.prev_window_7d
    )
  if (vm.siwc || vm.gemini || metered || !hasBoundCredential) {
    return {
      applicable: false,
      weeklyOnly: false,
      credentialTag: null,
      storageSummaryOnly: true,
      cycles: [],
    }
  }
  const weeklyOnly = codexWindowMode(vm) === 'weekly_only'
  const cycles: CycleCardView[] = []
  if (!weeklyOnly) {
    cycles.push(buildOneCycle('5h', vm, billing, now))
  }
  cycles.push(buildOneCycle('7d', vm, billing, now))
  return {
    applicable: true,
    weeklyOnly,
    credentialTag: shortCredentialTag(
      billing?.cycle_comparison?.credential_key ??
        vm.credential_lifecycle?.credential_key,
      vm
    ),
    storageSummaryOnly:
      (billing?.cycle_comparison?.storage ?? 'summary_only') === 'summary_only',
    cycles,
  }
}
