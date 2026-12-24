import { useEffect, useMemo, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type {
  MemberRole,
  PoolNodeType,
  SchedulerPool,
  SchedulerPoolMember,
  SchedulerPoolMemberInput,
} from '@/types/panel-pools'
import type { Vm } from '@/types/panel-vm'
import { Network, Save } from 'lucide-react'
import { toast } from 'sonner'
import { cn } from '@/lib/utils'
import { isCodexVm } from '@/lib/vm-kind'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { replacePoolMembers } from '@/features/pools/api'
import {
  candidateMatchesProviderScope,
  normalizePromptMaskOverride,
} from '@/features/pools/pool-rules'
import {
  SCHEDULER_POOLS_KEY,
  schedulerPoolsQueryOptions,
} from '@/features/pools/queries'
import { vmsListQueryOptions } from '@/features/vm/queries'

/**
 * 槽位抽屉「调度与占位」节的分组池归属编辑器：
 * 勾选目标池 → 对每个有变化的池整表回写成员（读现成员 → 增/删本节点 → PUT）。
 * 复用 /pools 页的同一后端入口与校验（独占池硬拦、Prompt 冲突警告），不新增接口。
 */

/** 与 /pools 成员页同一序列化口径（toMemberInputs 的本地副本，保持字段一一对应）。 */
function memberInputsOf(
  members: SchedulerPoolMember[]
): SchedulerPoolMemberInput[] {
  return members.map((m, index) => ({
    node_type: m.node_type,
    node_id: m.node_id,
    enabled: m.enabled !== false,
    member_role: (m.member_role === 'standby'
      ? 'standby'
      : 'active') as MemberRole,
    weight_tier_override: m.weight_tier_override ?? null,
    sub_weight_override: m.sub_weight_override ?? null,
    prompt_mask_override: normalizePromptMaskOverride(m.prompt_mask_override),
    member_order: Number.isFinite(m.member_order) ? m.member_order : index,
  }))
}

function nodeTypeOf(vm: Vm): PoolNodeType {
  if (vm.gemini) return 'gemini_env'
  return isCodexVm(vm) ? 'codex_vm' : 'claude_vm'
}

/** 本槽在各池的归属快照：pool.id → member（enabled 才算在池）。 */
export function buildMembershipMap(
  pools: SchedulerPool[] | undefined,
  nodeType: PoolNodeType,
  nodeId: string
): Map<string, SchedulerPoolMember> {
  const map = new Map<string, SchedulerPoolMember>()
  if (!pools?.length) return map
  for (const pool of pools) {
    for (const member of pool.members || []) {
      if (
        member.node_type === nodeType &&
        member.node_id === nodeId &&
        member.enabled !== false
      ) {
        map.set(pool.id, member)
        break
      }
    }
  }
  return map
}

type PendingChange = {
  pool: SchedulerPool
  action: 'add' | 'remove'
}

function pendingChangesOf(
  pools: SchedulerPool[],
  selected: Set<string>,
  membership: Map<string, SchedulerPoolMember>
): PendingChange[] {
  const out: PendingChange[] = []
  for (const pool of pools) {
    const isIn = membership.has(pool.id)
    const willBeIn = selected.has(pool.id)
    if (isIn === willBeIn) continue
    out.push({ pool, action: willBeIn ? 'add' : 'remove' })
  }
  return out
}

export function VmPoolMembershipEditor({
  vm,
  permsAdmin,
}: {
  vm: Vm
  permsAdmin: boolean
}) {
  const qc = useQueryClient()
  const [open, setOpen] = useState(false)
  const [selected, setSelected] = useState<Set<string>>(() => new Set())
  const [confirmRemove, setConfirmRemove] = useState<PendingChange[] | null>(
    null
  )

  const poolsQ = useQuery({
    ...schedulerPoolsQueryOptions(),
    enabled: open && permsAdmin,
    retry: false,
  })

  const nodeType = nodeTypeOf(vm)
  const candidate = useMemo(
    () => ({
      node_type: nodeType,
      protocol:
        nodeType === 'codex_vm'
          ? 'openai'
          : nodeType === 'claude_vm'
            ? 'anthropic'
            : 'gemini',
    }),
    [nodeType]
  )
  const allPools = useMemo(
    () => (Array.isArray(poolsQ.data) ? poolsQ.data : []),
    [poolsQ.data]
  )
  // 目标池只列本槽类型可加入的（provider_scope 兼容过滤，与 /pools 建池弹窗同规则）。
  const pools = useMemo(
    () =>
      allPools.filter(
        (p) =>
          p.enabled !== false &&
          candidateMatchesProviderScope(candidate, p.provider_scope)
      ),
    [allPools, candidate]
  )
  const membership = useMemo(
    () => buildMembershipMap(allPools, nodeType, vm.id),
    [allPools, nodeType, vm.id]
  )

  // 打开时按当前归属初始化勾选；打开期间后台数据变化不动本地勾选（有保存中的写入）。
  useEffect(() => {
    if (!open) return
    setSelected(new Set(membership.keys()))
    setConfirmRemove(null)
    // 只在打开瞬间初始化一次，避免轮询刷新把用户勾选抹掉。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, vm.id])

  const saveMut = useMutation({
    meta: { vmWrite: true },
    mutationFn: async (changes: PendingChange[]) => {
      // 逐池串行整表回写；后端每次 PUT 都跑完整校验，任一池失败即停（已成功的池保留变更）。
      for (const change of changes) {
        const pool = change.pool
        const currentMembers = (
          allPools.find((p) => p.id === pool.id)?.members || []
        ).slice()
        const next =
          change.action === 'remove'
            ? currentMembers.filter(
                (m) => !(m.node_type === nodeType && m.node_id === vm.id)
              )
            : [
                ...currentMembers,
                {
                  pool_id: pool.id,
                  node_type: nodeType,
                  node_id: vm.id,
                  enabled: true,
                  member_role: 'active',
                  weight_tier_override: null,
                  sub_weight_override: null,
                  prompt_mask_override: null,
                  member_order: currentMembers.length,
                } as SchedulerPoolMember,
              ]
        await replacePoolMembers(pool.id, memberInputsOf(next))
      }
    },
    onSuccess: async (_void, changes) => {
      const added = changes.filter((c) => c.action === 'add').length
      const removed = changes.filter((c) => c.action === 'remove').length
      toast.success(
        `分组池归属已更新${added ? `（加入 ${added} 个池）` : ''}${removed ? `（移出 ${removed} 个池）` : ''}`
      )
      setConfirmRemove(null)
      setOpen(false)
      await Promise.all([
        qc.invalidateQueries({ queryKey: SCHEDULER_POOLS_KEY }),
        qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
        qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
      ])
    },
    onError: (error: Error) => {
      // 后端校验失败（独占池/Prompt 冲突/成员不存在等）直接透传给用户。
      toast.error(error.message || '保存失败')
    },
  })

  if (!permsAdmin) return null

  const pending = pendingChangesOf(pools, selected, membership)
  const removing = pending.filter((c) => c.action === 'remove')

  const submit = () => {
    if (removing.length) {
      setConfirmRemove(removing)
      return
    }
    if (pending.length) saveMut.mutate(pending)
    else setOpen(false)
  }

  return (
    <>
      <Button
        type='button'
        size='sm'
        variant='outline'
        className='h-7 shrink-0 cursor-pointer gap-1 px-2.5 text-xs'
        onClick={() => {
          setSelected(new Set(membership.keys()))
          setOpen(true)
        }}
        title='把本槽加入或移出分组池'
      >
        <Network className='size-3.5' aria-hidden />
        分配分组池
      </Button>
      <Dialog
        open={open}
        onOpenChange={(v) => !saveMut.isPending && setOpen(v)}
      >
        <DialogContent className='max-h-[88vh] overflow-y-auto sm:max-w-lg'>
          <DialogHeader>
            <DialogTitle>分配分组池 · {vm.slot_code || vm.id}</DialogTitle>
            <DialogDescription>
              勾选要加入的分组池，取消勾选即移出。保存后逐池回写成员，规则校验（独占池、提示词冲突）与分组池页面一致。
            </DialogDescription>
          </DialogHeader>
          <div className='space-y-1.5'>
            {poolsQ.isLoading ? (
              <p className='py-6 text-center text-sm text-muted-foreground'>
                正在读取分组池…
              </p>
            ) : poolsQ.isError ? (
              <p className='py-6 text-center text-sm text-[color:var(--status-bad)]'>
                {(poolsQ.error as Error)?.message || '分组池读取失败'}
              </p>
            ) : !pools.length ? (
              <p className='rounded-xl border border-dashed p-6 text-center text-sm text-muted-foreground'>
                暂无可加入的分组池。可先在「分组池」页面创建。
              </p>
            ) : (
              pools.map((pool) => {
                const checked = selected.has(pool.id)
                const member = membership.get(pool.id)
                return (
                  <label
                    key={pool.id}
                    className={cn(
                      'flex cursor-pointer items-start justify-between gap-2 rounded-lg border p-2.5 transition-colors',
                      checked
                        ? 'border-primary/50 bg-primary/5'
                        : 'bg-muted/20 hover:border-primary/30'
                    )}
                  >
                    <div className='min-w-0'>
                      <div className='flex items-center gap-1.5 text-sm font-medium'>
                        <Checkbox
                          checked={checked}
                          onCheckedChange={(v) =>
                            setSelected((prev) => {
                              const next = new Set(prev)
                              if (v) next.add(pool.id)
                              else next.delete(pool.id)
                              return next
                            })
                          }
                          disabled={saveMut.isPending}
                          aria-label={`加入 ${pool.name}`}
                        />
                        <span className='truncate'>{pool.name}</span>
                        {member?.member_role === 'standby' ? (
                          <span className='rounded bg-muted px-1 py-0.5 text-[10px] text-muted-foreground'>
                            备用
                          </span>
                        ) : null}
                      </div>
                      <p className='mt-0.5 line-clamp-1 text-[11px] text-muted-foreground'>
                        {pool.total_members ?? pool.members?.length ?? 0} 个成员
                        {member ? ' · 本槽已在池内' : ''}
                      </p>
                    </div>
                    <span className='shrink-0 text-[10px] text-muted-foreground uppercase'>
                      {pool.provider_scope}
                    </span>
                  </label>
                )
              })
            )}
          </div>
          <DialogFooter>
            <Button
              size='sm'
              variant='outline'
              className='cursor-pointer'
              disabled={saveMut.isPending}
              onClick={() => setOpen(false)}
            >
              取消
            </Button>
            <Button
              size='sm'
              className='cursor-pointer'
              disabled={saveMut.isPending || poolsQ.isLoading}
              loading={saveMut.isPending}
              onClick={submit}
            >
              <Save className='size-3.5' aria-hidden />
              {pending.length ? `保存（${pending.length} 项变更）` : '保存'}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <Dialog
        open={!!confirmRemove}
        onOpenChange={(v) => {
          if (v || saveMut.isPending) return
          setConfirmRemove(null)
        }}
      >
        <DialogContent className='sm:max-w-md'>
          <DialogHeader>
            <DialogTitle>确认移出分组池</DialogTitle>
            <DialogDescription>
              保存后立即停止向本槽调度这些池的流量：
              {confirmRemove?.map((c) => c.pool.name).join('、')}
              。若该池正承载生产流量，可用节点会立即减少一个。
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button
              size='sm'
              variant='outline'
              className='cursor-pointer'
              disabled={saveMut.isPending}
              onClick={() => setConfirmRemove(null)}
            >
              取消
            </Button>
            <Button
              size='sm'
              variant='destructive'
              className='cursor-pointer'
              disabled={saveMut.isPending}
              loading={saveMut.isPending}
              onClick={() => pending.length && saveMut.mutate(pending)}
            >
              确认移出
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </>
  )
}
