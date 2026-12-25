import { parseNumbers } from '../../../../vendor/dubias/fingerprint-core.js'
import type { Challenge, Output } from '../../../../vendor/dubias/types'
import type { TestChatResult } from '../test-chat-types'

export type FingerprintReply = Pick<
  TestChatResult,
  'ok' | 'vm_id' | 'model' | 'text' | 'error' | 'stop_reason' | 'status'
> & {
  round?: string
  binding?: string
  request_model?: string
  reported_model?: string | null
}
export type SampleContext = {
  slot: string
  model: string
  effort: string
  round: string
  binding?: string
  reported?: string
}
export const maxChars = 16_384

export function sampleStatus({ expected_count: n, text }: Output) {
  const numbers = text.length <= maxChars ? parseNumbers(text) : []
  const minimum = Math.max(80, Math.ceil(0.55 * n))
  const valid = Number.isSafeInteger(n) && n >= 80 && n <= 1000
  const accepted = valid && text.length <= maxChars && numbers.length >= minimum
  return {
    count: numbers.length,
    minimum,
    valid,
    accepted,
    signature: accepted ? numbers.slice(0, n).join(',') : '',
  }
}

export function sampleProblem(samples: Output[]) {
  if (samples.length < 1 || samples.length > 3)
    return '每轮使用 1 至 3 组数字。'
  const filled = samples.filter((s) => s.text.trim())
  const stats = filled.map(sampleStatus)
  if (stats.some((s) => !s.valid))
    return '请填原题要求的数字个数（80 至 1000）。'
  if (filled.some((x) => x.text.length > maxChars)) return '单组回复太长。'
  const usable = stats.filter((s) => s.accepted)
  if (!usable.length) return '请至少提供一组有效数字。'
  if (
    usable.some((s, i) =>
      usable
        .slice(0, i)
        .some(
          (v) =>
            s.signature === v.signature ||
            s.signature.startsWith(v.signature + ',') ||
            v.signature.startsWith(s.signature + ',')
        )
    )
  )
    return '两组数字相同或为同一组的截取，请使用独立回答。'
  return ''
}

export function requestBody(ctx: SampleContext, c: Challenge) {
  return {
    model: ctx.model,
    reasoning_effort: ctx.effort,
    prompt: c.prompt,
    fingerprint: {
      method: 'dubias-v1',
      round: ctx.round,
      ...(ctx.binding ? { binding: ctx.binding } : {}),
    },
  }
}

export function acceptReply(ctx: SampleContext, reply: FingerprintReply) {
  if (!reply.ok) {
    switch (reply.error?.code) {
      case 'fingerprint_quota_exhausted':
        throw Error('5h/7d 额度已用尽（100%），本次没有采样。')
      case 'fingerprint_cooldown':
        throw Error('槽位处于冷却期，本次没有采样。')
      case 'fingerprint_timeout':
        throw Error('单次采样超时（流空闲超过 75 秒或总耗时超 360 秒）。')
      case 'fingerprint_output_overflow':
        throw Error('模型输出失控超长，已自动中止。')
      case 'fingerprint_unavailable':
        throw Error('槽位忙碌、额度不足、冷却中或未就绪，本次没有采样。')
      case 'fingerprint_stale':
        throw Error('授权或服务已变化，请新开一轮。')
      case 'fingerprint_incomplete':
        throw Error('未取得完整最终回答，未计入样本。')
      default:
        throw Error('采样失败，未自动重试。请检查该槽位状态。')
    }
  }
  if (
    reply.vm_id !== ctx.slot ||
    reply.model !== ctx.model ||
    reply.round !== ctx.round ||
    !reply.binding ||
    !/^[0-9a-f]{64}$/.test(reply.binding) ||
    (ctx.binding && ctx.binding !== reply.binding)
  )
    throw Error('槽位、授权或模型已变化，请新开一轮。')
  if (
    !reply.status ||
    reply.status < 200 ||
    reply.status >= 300 ||
    reply.stop_reason !== 'completed' ||
    typeof reply.text !== 'string' ||
    !reply.text.trim() ||
    reply.text.length > maxChars
  )
    throw Error('本次回答不完整，未计入样本。')
  if (reply.request_model && reply.request_model !== ctx.model)
    throw Error('网关选用的模型与请求不符，请核对模型配置。')
  const reported = reply.reported_model || ''
  if (ctx.binding && ctx.reported !== reported)
    throw Error('本轮报告的模型名发生变化，未合并样本。')
  return { binding: reply.binding, reported, text: reply.text }
}

export function confidence(p: number | null) {
  if (p === null) return '—'
  if (p > 0.999) return '>99.9%'
  if (p < 0.001) return '<0.1%'
  return (p * 100).toFixed(1) + '%'
}
