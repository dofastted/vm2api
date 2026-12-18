import { useEffect, useState } from 'react'
import type { Vm } from '@/types/panel-vm'
import { credExpiry } from '@/lib/vm-status'

/**
 * 收集会影响凭证有效性的未来过期时间戳（复用 `credExpiry`，涵盖
 * `worker_credential.expires_at` 与 `expires_at`），用于按截止点失效聚合缓存。
 */
export function credExpiryDeadlines(vms: readonly Vm[]): number[] {
  const deadlines: number[] = []
  for (const vm of vms) {
    if (!vm.has_token || vm.gemini) continue
    const exp = credExpiry(vm)
    if (exp.ms != null && exp.cls !== 'bad') {
      deadlines.push(exp.ms)
    }
  }
  return deadlines
}

/**
 * 仅在下一个截止点到来时触发一次刷新，返回已跨过的截止点计数 `passed`
 * （作 `useMemo` 失效键）与未到期的剩余计数 `active`；普通心跳不触发失效。
 */
export function useDeadlineCountdown(deadlines: readonly number[]): {
  passed: number
  active: number
} {
  const [, setTick] = useState(0)
  const now = Date.now()
  let passed = 0
  let active = 0
  let next = Number.POSITIVE_INFINITY
  for (const at of deadlines) {
    if (at <= now) {
      passed += 1
    } else {
      active += 1
      if (at < next) next = at
    }
  }
  useEffect(() => {
    if (!Number.isFinite(next)) return
    const delay = Math.min(Math.max(next - Date.now(), 1), 2_147_483_647)
    const id = setTimeout(() => setTick((n) => n + 1), delay)
    return () => clearTimeout(id)
  }, [next])
  return { passed, active }
}
