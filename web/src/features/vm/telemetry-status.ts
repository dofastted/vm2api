import type { CragTelemetryState, VmKernelSnapshot } from '@/types/panel-vm'

type NativeTelemetry = VmKernelSnapshot['telemetry']

export const TELEMETRY_DEFAULT_INTERVAL_SECONDS = 600

export type TelemetryStatusOptions = {
  now?: number
  uploadIntervalSeconds?: number | null
}

export type CragUploadHealth =
  | { kind: 'disabled' }
  | { kind: 'unconfirmed'; message: string }
  | { kind: 'opted_out' }
  | { kind: 'upload_error'; error: string }
  | { kind: 'audit_write_error'; error: string }
  | { kind: 'stalled_backlog'; pending: number; ageMs: number | null }
  | { kind: 'verified' }
  | { kind: 'waiting'; pending: number }
  | { kind: 'legacy_unverified' }

export function cragStaleThresholdMs(
  telemetry: CragTelemetryState,
  opts: TelemetryStatusOptions = {}
): number {
  const raw = opts.uploadIntervalSeconds ?? telemetry.upload_interval_seconds
  const intervalSec =
    typeof raw === 'number' && Number.isFinite(raw) && raw > 0
      ? raw
      : TELEMETRY_DEFAULT_INTERVAL_SECONDS
  return (intervalSec * 2 + 120) * 1000
}

/**
 * Classify a CRAG `launch_policy` observation into an unambiguous health state.
 * Idle slots (`pending_events === 0`, no error, no audit write error) stay verified
 * because CRAG does not emit empty heartbeat batches when there is zero traffic.
 * Priority: opt-out contradiction -> policy mismatch -> last_error -> audit_write_error ->
 * stalled backlog -> verified -> waiting / legacy_unverified.
 */
export function classifyCragTelemetry(
  telemetry: CragTelemetryState,
  desired: boolean | null = null,
  opts: TelemetryStatusOptions = {}
): CragUploadHealth {
  if (
    telemetry.opted_out === true &&
    desired !== false &&
    (telemetry.enabled === true || desired === true)
  ) {
    return { kind: 'opted_out' }
  }
  if (
    telemetry.enabled === null ||
    (desired !== null && telemetry.enabled !== desired)
  ) {
    return {
      kind: 'unconfirmed',
      message: telemetry.error || 'CRAG 启动策略待确认',
    }
  }
  if (!telemetry.enabled) return { kind: 'disabled' }
  if (telemetry.last_error) {
    return { kind: 'upload_error', error: telemetry.last_error }
  }
  if (telemetry.audit_write_error) {
    return { kind: 'audit_write_error', error: telemetry.audit_write_error }
  }
  const thresholdMs = cragStaleThresholdMs(telemetry, opts)
  const nowMs =
    typeof opts.now === 'number' && Number.isFinite(opts.now)
      ? opts.now
      : Date.now()
  const lastUploadMs = telemetry.last_upload_at
    ? Date.parse(telemetry.last_upload_at)
    : Number.NaN
  const ageMs = Number.isFinite(lastUploadMs)
    ? Math.max(0, nowMs - lastUploadMs)
    : null
  const hasAttempt =
    typeof telemetry.last_attempt_at === 'string' &&
    Number.isFinite(Date.parse(telemetry.last_attempt_at))
  const pending =
    typeof telemetry.pending_events === 'number' && telemetry.pending_events > 0
      ? telemetry.pending_events
      : 0

  if (
    pending > 0 &&
    ((ageMs !== null && ageMs > thresholdMs) ||
      (ageMs === null && (telemetry.upload_confirmed || hasAttempt)))
  ) {
    return { kind: 'stalled_backlog', pending, ageMs }
  }
  if (telemetry.upload_confirmed) {
    return { kind: 'verified' }
  }
  if (telemetry.upload_supported) {
    return { kind: 'waiting', pending }
  }
  return { kind: 'legacy_unverified' }
}

/** A saved switch is not the VM's acknowledgement or proof of a cleared queue. */
export function telemetryPolicyConfirmed(
  telemetry: NativeTelemetry,
  enabled: boolean
): boolean {
  if (!telemetry || telemetry.state === 'unsupported') return false
  if (telemetry.state === 'launch_policy') {
    if (enabled && telemetry.opted_out === true) return false
    return telemetry.enabled === enabled
  }
  if (enabled) return telemetry.enabled && telemetry.state !== 'disabled'
  return (
    !telemetry.enabled &&
    telemetry.state === 'disabled' &&
    telemetry.pending_events === 0
  )
}

export function telemetryStatusLabel(
  telemetry: NativeTelemetry,
  desired: boolean | null = null,
  opts: TelemetryStatusOptions = {}
): string {
  if (telemetry?.state === 'unsupported') return '此运行环境不支持'
  if (telemetry?.state === 'launch_policy') {
    const health = classifyCragTelemetry(telemetry, desired, opts)
    switch (health.kind) {
      case 'unconfirmed':
        return health.message
      case 'disabled':
        return 'CRAG 已确认关闭启动策略'
      case 'opted_out':
        return 'CRAG 遥测被槽内设置禁用'
      case 'upload_error':
        return `CRAG 上传失败 · ${health.error}`
      case 'audit_write_error':
        return `CRAG 日志写入异常 · ${health.error}`
      case 'stalled_backlog':
        return `CRAG 上传停滞 · 积压 ${health.pending} 条`
      case 'verified':
        return 'CRAG 已确认开启 · 已验证上传'
      case 'waiting':
        return health.pending > 0
          ? `CRAG 已确认开启 · 等待首次上传（待发 ${health.pending} 条）`
          : 'CRAG 已确认开启 · 等待首次上传'
      case 'legacy_unverified':
        return 'CRAG 已确认开启 · 未验证上传'
    }
  }
  if (desired !== null && !telemetryPolicyConfirmed(telemetry, desired)) {
    return desired
      ? '已配置开启 · 等待 VM 确认'
      : '已配置关闭 · 等待 VM 停采集并清队列'
  }
  if (!telemetry) return '状态未知'
  switch (telemetry.state) {
    case 'disabled':
      return '原生已确认关闭 · 队列已清空'
    case 'waiting_credentials':
      return '等待有效凭证'
    case 'waiting_egress':
      return '等待当前出口信息'
    case 'uploading':
      return '上传中'
    case 'error':
      return '上传失败'
    case 'idle':
      return telemetry.pending_events
        ? `待发送 · ${telemetry.pending_events} 条`
        : '空闲 · 无待发事件'
  }
}
