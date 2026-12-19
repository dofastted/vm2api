import type {
  CredentialLifecycleSummary,
  Vm,
  VmProxySnap,
} from '@/types/panel-vm'
import { credTypeLabel, credTypeOf } from '@/lib/cred-type'
import { fmtResetClock } from '@/lib/fable-status'
import { isCodexVm } from '@/lib/vm-kind'
import { restrictReasonLabel } from '@/lib/vm-status'
import { latestProbe, probeOutcome } from '@/features/vm/probe-status'

export type RecentEventTone = 'ok' | 'info' | 'caution' | 'warn' | 'bad'
export type RecentEventKind =
  'quota' | 'test' | 'credential' | 'health' | 'proxy' | 'stop'

export type VmRecentEvent = {
  id: string
  kind: RecentEventKind
  tone: RecentEventTone
  title: string
  detail: string
  timeMs: number
  timeText: string
}

export type SessionTestRecord = {
  ok: boolean
  model: string
  durationMs: number
  ttftMs?: number | null
  errorMessage?: string
  atMs: number
}

function parseTs(value: unknown): number | null {
  if (typeof value === 'number') {
    if (!Number.isFinite(value) || value <= 0) return null
    return value > 1e12 ? value : value * 1000
  }
  if (typeof value === 'string' && value.trim()) {
    const ms = Date.parse(value)
    return Number.isFinite(ms) ? ms : null
  }
  return null
}

function fmtClock(ms: number): string {
  return fmtResetClock(new Date(ms).toISOString()) || '—'
}

/**
 * 基于现有接口已返回的时间戳拼装近期事件时间线；
 * 不编造缺失时间戳，缺数据时少显示。
 */
export function buildVmRecentEvents(params: {
  vm: Vm
  acc?: Record<string, unknown>
  proxy?: VmProxySnap
  lifecycle?: CredentialLifecycleSummary | null
  sessionTest?: SessionTestRecord | null
}): VmRecentEvent[] {
  const { vm, acc = {}, proxy, lifecycle, sessionTest } = params
  const events: VmRecentEvent[] = []
  const gpt = isCodexVm(vm)
  const credType = credTypeOf(vm)
  const credName =
    credType === 'none' ? '凭据' : gpt ? 'Codex OAuth' : credTypeLabel(credType)

  if (sessionTest) {
    const latency =
      sessionTest.ttftMs != null
        ? `首字耗时 ${sessionTest.ttftMs} ms`
        : `耗时 ${sessionTest.durationMs} ms`
    events.push({
      id: `session-test-${sessionTest.atMs}`,
      kind: 'test',
      tone: sessionTest.ok ? 'info' : 'bad',
      title: sessionTest.ok ? '连接测试通过' : '连接测试失败',
      detail: sessionTest.ok
        ? `${sessionTest.model || '默认模型'} · ${latency}`
        : sessionTest.errorMessage || '请检查凭据与出口链路',
      timeMs: sessionTest.atMs,
      timeText: fmtClock(sessionTest.atMs),
    })
  }

  const probe = latestProbe(
    acc.last_probe_check as Parameters<typeof latestProbe>[0],
    vm.last_probe_check,
    acc.last_probe as Parameters<typeof latestProbe>[0],
    vm.last_probe
  )
  const probeAt =
    parseTs(probe.at) ??
    parseTs(probe.probed_at) ??
    parseTs(vm.quota_observations?.official?.updated_at) ??
    parseTs(vm.codex_credits?.fetched_at) ??
    parseTs(vm.reset_credits?.fetched_at)
  if (probeAt != null) {
    const ok = probe.ok !== false
    const u7 =
      vm.utilization_7d != null ? Math.round(vm.utilization_7d * 100) : null
    const tone: RecentEventTone = !ok
      ? 'bad'
      : u7 != null && u7 >= 85
        ? 'caution'
        : 'ok'
    events.push({
      id: `probe-${probeAt}`,
      kind: 'quota',
      tone,
      title: ok ? '额度已更新' : '额度探测异常',
      detail: ok
        ? u7 != null && u7 >= 85
          ? `7 天额度已用 ${u7}%，请留意余量。`
          : '已同步可用窗口与采样状态。'
        : probeOutcome(probe),
      timeMs: probeAt,
      timeText: fmtClock(probeAt),
    })
  }

  const degAt =
    parseTs(vm.openai_degradation?.last_probe_at) ??
    parseTs(vm.openai_degradation?.last_error_at)
  if (gpt && degAt != null && vm.openai_degradation) {
    const degraded = vm.openai_degradation.status === 'degraded'
    events.push({
      id: `codex-deg-${degAt}`,
      kind: 'health',
      tone: degraded ? 'warn' : 'ok',
      title: degraded ? '检测到模型降级' : 'Codex 内核检查正常',
      detail:
        vm.openai_degradation.last_probe_detail ||
        vm.openai_degradation.last_error ||
        (degraded ? '模型响应异常' : '未发现降级'),
      timeMs: degAt,
      timeText: fmtClock(degAt),
    })
  }

  const refreshAt =
    parseTs(vm.refreshed_at) ?? parseTs(lifecycle?.last_refreshed_at)
  if (refreshAt != null) {
    const hasErr = Boolean(vm.refresh_error)
    events.push({
      id: `refresh-${refreshAt}`,
      kind: 'credential',
      tone: hasErr ? 'bad' : 'ok',
      title: hasErr ? '凭据刷新失败' : '凭据刷新成功',
      detail: hasErr ? String(vm.refresh_error) : `${credName} · 有效期已更新`,
      timeMs: refreshAt,
      timeText: fmtClock(refreshAt),
    })
  } else {
    const loadedAt = parseTs(lifecycle?.loaded_at)
    if (loadedAt != null) {
      events.push({
        id: `loaded-${loadedAt}`,
        kind: 'credential',
        tone: 'info',
        title: '凭据已导入',
        detail: lifecycle?.load_source
          ? `${credName} · 来源 ${lifecycle.load_source}`
          : credName,
        timeMs: loadedAt,
        timeText: fmtClock(loadedAt),
      })
    }
  }

  const proxyProbeAt =
    parseTs(proxy?.last_probe_at) ?? parseTs(proxy?.anthropic?.checked_at)
  if (proxyProbeAt != null && proxy) {
    const ok = proxy.status === 'ok' || proxy.anthropic?.ok === true
    events.push({
      id: `proxy-${proxyProbeAt}`,
      kind: 'proxy',
      tone: ok ? 'ok' : 'warn',
      title: ok ? '代理出口探测通过' : '代理出口异常',
      detail:
        ok && proxy.latency_ms != null
          ? `${proxy.label || proxy.id || '出口'} · ${proxy.latency_ms} ms`
          : proxy.last_error || proxy.anthropic?.error || '请检查出口连通性',
      timeMs: proxyProbeAt,
      timeText: fmtClock(proxyProbeAt),
    })
  }

  const unschedAt = parseTs(vm.unschedulable_at)
  if (unschedAt != null) {
    events.push({
      id: `unsched-${unschedAt}`,
      kind: 'health',
      tone: 'bad',
      title: '槽位不可调度',
      detail:
        vm.unschedulable_text ||
        (vm.unschedulable_reason
          ? restrictReasonLabel(vm.unschedulable_reason)
          : '需人工处理后恢复'),
      timeMs: unschedAt,
      timeText: fmtClock(unschedAt),
    })
  }

  const autoStopAt =
    parseTs(vm.auto_stop?.stopped_at) ?? parseTs(vm.auto_stop?.detected_at)
  if (autoStopAt != null && vm.auto_stop) {
    events.push({
      id: `autostop-${autoStopAt}`,
      kind: 'stop',
      tone: vm.auto_stop.state === 'completed' ? 'warn' : 'caution',
      title:
        vm.auto_stop.state === 'completed'
          ? '自动关机已执行'
          : '已安排自动关机',
      detail: vm.auto_stop.reason || '异常保护触发',
      timeMs: autoStopAt,
      timeText: fmtClock(autoStopAt),
    })
  }

  const fableReqAt = parseTs(vm.fable_credits_required?.at)
  if (fableReqAt != null) {
    events.push({
      id: `fable-req-${fableReqAt}`,
      kind: 'quota',
      tone: 'caution',
      title: 'Fable 暂停调度',
      detail: '上游提示需要 Usage Credits',
      timeMs: fableReqAt,
      timeText: fmtClock(fableReqAt),
    })
  }

  const warmupAt = parseTs(vm.warmup?.started_at)
  if (warmupAt != null) {
    events.push({
      id: `warmup-${warmupAt}`,
      kind: 'health',
      tone: 'info',
      title: '进入预热阶段',
      detail: `目标 ${vm.warmup?.target_rpm ?? 0} RPM`,
      timeMs: warmupAt,
      timeText: fmtClock(warmupAt),
    })
  }

  return events.sort((a, b) => b.timeMs - a.timeMs)
}

export const EVENT_DOT_CLS: Record<VmRecentEvent['tone'], string> = {
  ok: 'bg-[color:var(--status-ok-bg)] text-[color:var(--status-ok)]',
  info: 'bg-[color:var(--select-surface)] text-[color:var(--select-fg)]',
  caution:
    'bg-[color:var(--status-caution-bg)] text-[color:var(--status-caution)]',
  warn: 'bg-[color:var(--status-warn-bg)] text-[color:var(--status-warn)]',
  bad: 'bg-[color:var(--status-bad-bg)] text-[color:var(--status-bad)]',
}

export type RingTone = 'ok' | 'caution' | 'warn' | 'bad' | 'none'

export function ringToneForPct(pct: number | null): RingTone {
  if (pct == null || !Number.isFinite(pct)) return 'none'
  if (pct >= 100) return 'bad'
  if (pct >= 95) return 'warn'
  if (pct >= 85) return 'caution'
  return 'ok'
}
