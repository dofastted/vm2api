import type {
  CredentialLifecycleSummary,
  Vm,
  VmProxySnap,
} from '@/types/panel-vm'
import { credTypeLabel, credTypeOf } from '@/lib/cred-type'
import { fmtResetClock } from '@/lib/fable-status'
import { isCodexVm } from '@/lib/vm-kind'
import { restrictReasonLabel } from '@/lib/vm-status'
import {
  latestProbe,
  probeOutcome,
  type ProbeCheck,
} from '@/features/vm/probe-status'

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
  durationMs: number | null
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

export function quotaEvidence(vm: Vm, acc: Record<string, unknown>) {
  const probes: (ProbeCheck | undefined | null)[] = [
    acc.last_probe_check as ProbeCheck | undefined,
    vm.last_probe_check,
    acc.last_probe as ProbeCheck | undefined,
    vm.last_probe,
  ]
  const observations = vm.quota_observations
  let passiveAt = 0
  let officialAt = parseTs(observations?.official?.updated_at) ?? 0
  for (const key of ['5h', '7d'] as const) {
    passiveAt = Math.max(
      passiveAt,
      parseTs(observations?.passive?.[key]?.sampled_at) ?? 0
    )
    officialAt = Math.max(
      officialAt,
      parseTs(observations?.official?.[key]?.sampled_at) ?? 0
    )
  }
  for (const probe of probes) {
    if (!probe || probe.ok === false || probe.error) continue
    if (
      probe.via === 'passive-headers' ||
      probe.source === 'messages-headers'
    ) {
      // at 是读取缓存的时间，只有 data_at 才是用量样本的时间。
      passiveAt = Math.max(passiveAt, parseTs(probe.data_at) ?? 0)
    } else if (probe.ok === true) {
      officialAt = Math.max(
        officialAt,
        parseTs(probe.at) ?? parseTs(probe.probed_at) ?? 0
      )
    }
  }
  const sampledAt = Math.max(passiveAt, officialAt)
  return {
    probe: latestProbe(...probes),
    passiveAt,
    sampledAt,
    passive: passiveAt > officialAt,
  }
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
      sessionTest.ttftMs != null && Number.isFinite(sessionTest.ttftMs)
        ? `首字耗时 ${sessionTest.ttftMs} ms`
        : sessionTest.durationMs != null &&
            Number.isFinite(sessionTest.durationMs)
          ? `耗时 ${sessionTest.durationMs} ms`
          : null
    events.push({
      id: `session-test-${sessionTest.atMs}`,
      kind: 'test',
      tone: sessionTest.ok ? 'info' : 'bad',
      title: sessionTest.ok ? '连接测试通过' : '连接测试失败',
      detail: sessionTest.ok
        ? [sessionTest.model || '默认模型', latency].filter(Boolean).join(' · ')
        : sessionTest.errorMessage || '请检查凭据与出口链路',
      timeMs: sessionTest.atMs,
      timeText: fmtClock(sessionTest.atMs),
    })
  }

  const { probe, sampledAt, passive } = quotaEvidence(vm, acc)
  const probeAt = parseTs(probe.at) ?? parseTs(probe.probed_at)
  if (probeAt && (probe.ok === false || probe.error)) {
    events.push({
      id: `probe-error-${probeAt}`,
      kind: 'quota',
      tone: 'bad',
      title: '额度探测异常',
      detail: probeOutcome({ ...probe, ok: false }),
      timeMs: probeAt,
      timeText: fmtClock(probeAt),
    })
  }
  if (sampledAt) {
    events.push({
      id: `quota-${sampledAt}`,
      kind: 'quota',
      tone: 'info',
      title: passive ? '额度被动采样' : '额度采样记录',
      detail: passive ? '请求响应头' : '官方用量探测',
      timeMs: sampledAt,
      timeText: fmtClock(sampledAt),
    })
  }

  const deg = vm.openai_degradation
  const lastProbeAt = parseTs(deg?.last_probe_at)
  const lastErrorAt = parseTs(deg?.last_error_at)
  const errorIsLatest =
    lastErrorAt && (!lastProbeAt || lastErrorAt > lastProbeAt)
  const degAt = errorIsLatest ? lastErrorAt : lastProbeAt
  const result = errorIsLatest ? 'error' : deg?.last_probe_result
  if (
    gpt &&
    degAt &&
    deg &&
    (result === 'normal' || result === 'degraded' || result === 'error')
  ) {
    events.push({
      id: `codex-deg-${degAt}`,
      kind: 'health',
      tone: result === 'normal' ? 'ok' : 'warn',
      title:
        result === 'error'
          ? 'Codex 降级检查失败'
          : result === 'degraded'
            ? '检测到模型降级'
            : 'Codex 降级检查正常',
      detail: errorIsLatest
        ? deg.last_error || ''
        : deg.last_probe_detail ||
          (result === 'error' && lastErrorAt === lastProbeAt
            ? deg.last_error || ''
            : ''),
      timeMs: degAt,
      timeText: fmtClock(degAt),
    })
  }

  const slotRefreshAt = parseTs(vm.refreshed_at)
  const refreshAt = Math.max(
    slotRefreshAt ?? 0,
    parseTs(lifecycle?.last_refreshed_at) ?? 0
  )
  if (refreshAt) {
    const hasErr = refreshAt === slotRefreshAt && Boolean(vm.refresh_error)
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

  const proxyAt = parseTs(proxy?.last_probe_at)
  const anthropicAt = parseTs(proxy?.anthropic?.checked_at)
  const useAnthropic = anthropicAt && (!proxyAt || anthropicAt > proxyAt)
  const proxyProbeAt = useAnthropic ? anthropicAt : proxyAt
  if (proxyProbeAt && proxy) {
    const ok = useAnthropic ? proxy.anthropic?.ok : proxy.status === 'ok'
    const error = ok
      ? null
      : useAnthropic
        ? proxy.anthropic?.error
        : proxy.last_error
    events.push({
      id: `proxy-${proxyProbeAt}`,
      kind: 'proxy',
      tone: ok ? 'ok' : error ? 'warn' : 'info',
      title: ok
        ? '代理出口探测通过'
        : error
          ? '代理出口异常'
          : '代理出口探测记录',
      detail:
        error ||
        [
          proxy.label || proxy.id || '出口',
          !useAnthropic && proxy.latency_ms != null && `${proxy.latency_ms} ms`,
        ]
          .filter(Boolean)
          .join(' · '),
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
    const targetRpm = vm.warmup?.target_rpm
    events.push({
      id: `warmup-${warmupAt}`,
      kind: 'health',
      tone: 'info',
      title: '进入预热阶段',
      detail:
        typeof targetRpm === 'number' && targetRpm > 0
          ? `目标 ${targetRpm} RPM`
          : '预热运行中',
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
