import type { OpenAiDegradationState } from '@/types/panel-vm'
import { fmtAgo, fmtIn } from '@/lib/format'
import {
  DEGRADATION_EN,
  DEGRADATION_LABEL,
  RESTRICTED_CLEARED_TEXT,
  activeRecoveryWarmup,
  degradationKey,
} from './openai-degradation-state'

function sourceLabel(source?: string | null): string | null {
  switch (source) {
    case 'passive':
      return '被动流量检测'
    case 'audio_probe':
      return '音频探针'
    case 'audio_question':
      return '音频与答题'
    case 'manual_recover':
      return '手动恢复'
    default:
      return source || null
  }
}

/** 「模型降级」列的一行原因：对调度的影响、怎么测出来的、上游回了什么。没有异常返回 null。 */
export function degradationReason(
  deg: OpenAiDegradationState | null | undefined
): string | null {
  const key = degradationKey(deg ?? null)
  if (!deg || key === 'normal') return null
  if (key === 'unknown') {
    return deg.last_error ? `检测未完成：${deg.last_error}` : null
  }
  if (key === 'restricted' && deg.consecutive_degraded === 0) {
    return RESTRICTED_CLEARED_TEXT
  }
  return [
    key === 'restricted' ? '文本请求暂停' : '仍在接单',
    key === 'restricted' && deg.image_key_available === false && '生图暂停',
    sourceLabel(deg.detection_source),
    deg.last_probe_detail,
  ]
    .filter(Boolean)
    .join(' · ')
}

/** /vm 徽章 tooltip：状态、降智信号 x/阈值、受限与生图可用、下次定时检测。 */
export function degradationTooltip(
  deg: OpenAiDegradationState | null | undefined,
  now: number = Date.now()
): string {
  if (!deg) return `${DEGRADATION_LABEL.unknown}：尚未执行 OpenAI 降级探测`
  const lines: string[] = []
  const threshold = deg.degraded_threshold
  const key = degradationKey(deg)
  if (key === 'normal') {
    lines.push('正常（normal）')
  } else if (key === 'unknown') {
    lines.push(`${DEGRADATION_LABEL.unknown}（unknown）：尚未完成有效降级探测`)
  } else if (key === 'degraded') {
    lines.push(`${DEGRADATION_LABEL.degraded}（${DEGRADATION_EN.degraded}）`)
  } else {
    const probed = degradationKey({ status: deg.status })
    lines.push(
      `${DEGRADATION_LABEL.restricted}（${DEGRADATION_EN.restricted}）；最近探测：${DEGRADATION_LABEL[probed]}（${DEGRADATION_EN[probed]}）`
    )
  }
  if (threshold) {
    lines.push(`降智信号 ${deg.consecutive_degraded}/${threshold}`)
  } else if (deg.consecutive_degraded > 0) {
    lines.push(`降智信号：连续 ${deg.consecutive_degraded} 次`)
  }
  if (deg.restricted) {
    if (deg.consecutive_degraded === 0) lines.push(RESTRICTED_CLEARED_TEXT)
    lines.push('文本请求暂停，同轮通过音频和答题后自动解除，也可手动恢复')
    lines.push(
      deg.image_key_available === true
        ? '生图专属密钥仍可用'
        : deg.image_key_available === false
          ? '生图暂停'
          : '生图可用性未知'
    )
  }
  const warmup = activeRecoveryWarmup(deg, now)
  if (warmup) {
    lines.push(
      `恢复预热中：临时并发上限 ${warmup.maxConcurrency}，剩余 ${warmup.remainingLabel}（不改写槽位并发）`
    )
  }
  if (deg.scheduled_eligible === false) {
    lines.push('下次定时检测：仅手动（正常账号不参与定时）')
  } else if (deg.next_scheduled_probe_at) {
    lines.push(`下次定时检测：${fmtIn(deg.next_scheduled_probe_at, now)}`)
  } else if (deg.scheduled_eligible) {
    lines.push('下次定时检测：定时已停用')
  }
  const src = sourceLabel(deg.detection_source)
  if (src) lines.push(`检测来源：${src}`)
  if (deg.last_model) lines.push(`模型：${deg.last_model}`)
  if (deg.last_probe_detail) lines.push(`最近结果：${deg.last_probe_detail}`)
  if (deg.last_action && deg.last_action !== '-') {
    lines.push(`最近动作：${deg.last_action}`)
  }
  if (deg.last_probe_at) {
    lines.push(`最近检测：${fmtAgo(deg.last_probe_at)}`)
  }
  if (deg.last_error) {
    lines.push(
      `最近瞬时错误：${deg.last_error}${deg.last_error_at ? ` (${fmtAgo(deg.last_error_at)})` : ''}`
    )
  }
  return lines.join('\n')
}
