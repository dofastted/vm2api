import type {
  ProxyBindingInfo,
  ProxyPlatform,
  ProxySeats,
} from '@/types/panel-proxy'

export function bindingReason(row: ProxyBindingInfo, platform: ProxyPlatform) {
  const decision = row.eligibility?.[platform]
  if (decision && !decision.selectable) return decision.reason || '不可选'
  const usage = row.seats?.[platform === 'gemini' ? 'gemini' : 'claude_codex']
  if (usage?.used === null) return '名额未知'
}

export function seatUsage({ used, limit }: ProxySeats) {
  return {
    used,
    limit,
    free: used === null ? undefined : Math.max(0, limit - used),
  }
}

export function verifyProxy(expected: string | null, actual?: string | null) {
  if (!expected || expected !== actual) {
    throw new Error(
      `代理不一致（所选 ${expected || '未知'}，实际 ${actual || '未绑定'}），已停止。请核对绑定后重新生成链接或重试。`
    )
  }
}
