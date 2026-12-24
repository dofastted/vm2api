import type {
  PoolNodeType,
  SchedulerPool,
  SchedulerPoolMember,
} from '@/types/panel-pools'
import type { Vm } from '@/types/panel-vm'
import { isCodexVm } from '@/lib/vm-kind'
import { getSchedulerPool, replacePoolMembers } from '@/features/pools/api'
import {
  candidateMatchesProviderScope,
  toMemberInputs,
} from '@/features/pools/pool-rules'

function nodeTypeOf(vm: Vm): PoolNodeType {
  if (vm.gemini) return 'gemini_env'
  return isCodexVm(vm) ? 'codex_vm' : 'claude_vm'
}

function accepts(pool: SchedulerPool, type: PoolNodeType) {
  return (
    pool.enabled !== false &&
    candidateMatchesProviderScope({ node_type: type }, pool.provider_scope)
  )
}

function memberOf(pool: SchedulerPool, type: PoolNodeType, id: string) {
  return pool.members?.find((m) => m.node_type === type && m.node_id === id)
}

// 只记录用户明确改过的池。首次异步加载、后台刷新都不能凭空产生移出操作。
export function membershipRows(
  vm: Vm,
  pools: SchedulerPool[],
  edits: ReadonlyMap<string, boolean>
) {
  const type = nodeTypeOf(vm)
  return pools
    .filter((pool) => accepts(pool, type))
    .map((pool) => {
      const member = memberOf(pool, type, vm.id)
      const active = !!member && member.enabled !== false
      const checked = edits.get(pool.id) ?? active
      return { pool, member, active, checked, changed: checked !== active }
    })
}

export type MembershipChange = { pool: SchedulerPool; checked: boolean }

export async function saveMemberships(
  vm: Vm,
  changes: MembershipChange[],
  warn: (message: string) => void
) {
  const type = nodeTypeOf(vm)
  let saved = 0
  // 先加后移；被独占规则拒绝时，不先拆掉原池的流量。
  for (const { pool, checked } of [...changes].sort(
    (a, b) => Number(b.checked) - Number(a.checked)
  )) {
    try {
      // PUT 替换整表。每次写前绕过快照读取，不把打开弹窗时的其他成员写回去。
      const fresh = await getSchedulerPool(pool.id, undefined, true)
      if (
        fresh.id !== pool.id ||
        !accepts(fresh, type) ||
        !Array.isArray(fresh.members) ||
        (fresh.total_members != null &&
          fresh.total_members !== fresh.members.length)
      ) {
        throw new Error('分组池状态已变化或成员列表不完整，请刷新后重试')
      }
      const member = memberOf(fresh, type, vm.id)
      if (checked === (!!member && member.enabled !== false)) continue
      let members: SchedulerPoolMember[]
      if (!checked) members = fresh.members.filter((m) => m !== member)
      else if (member)
        members = fresh.members.map((m) =>
          m === member ? { ...m, enabled: true } : m
        )
      else
        members = [
          ...fresh.members,
          {
            node_type: type,
            node_id: vm.id,
            enabled: true,
            member_role: 'active',
            weight_tier_override: null,
            sub_weight_override: null,
            member_order: fresh.members.length,
          },
        ]
      const result = await replacePoolMembers(
        pool.id,
        toMemberInputs(members),
        warn
      )
      const actual = memberOf(result, type, vm.id)
      if (
        result.id !== pool.id ||
        !result.members ||
        checked !== (!!actual && actual.enabled !== false)
      )
        throw new Error('未能确认成员变更，请刷新核对')
      saved++
    } catch (error) {
      const reason = error instanceof Error ? error.message : '保存失败'
      const message = `${saved ? `已保存 ${saved} 个池；` : ''}「${pool.name}」：${reason}`
      throw Object.assign(new Error(message), { cause: error })
    }
  }
}
