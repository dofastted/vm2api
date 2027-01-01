import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { Network, Save } from 'lucide-react'
import { toast } from 'sonner'
import { cn } from '@/lib/utils'
import { slotActionLabel } from '@/lib/vm-kind'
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
import {
  SCHEDULER_POOLS_KEY,
  schedulerPoolsQueryOptions,
} from '@/features/pools/queries'
import { vmQueryOptions, vmsListQueryOptions } from '@/features/vm/queries'
import {
  membershipRows,
  saveMemberships,
  type MembershipChange,
} from './vm-pool-changes'

export function VmPoolMembershipEditor({ vm }: { vm: Vm }) {
  const qc = useQueryClient()
  const [open, setOpen] = useState(false)
  const [edits, setEdits] = useState(new Map<string, boolean>())
  const [confirmation, setConfirmation] = useState<MembershipChange[] | null>(
    null
  )
  const poolsQ = useQuery({
    ...schedulerPoolsQueryOptions(),
    enabled: open,
    retry: false,
    staleTime: 0,
  })
  const rows = membershipRows(vm, poolsQ.data ?? [], edits)
  const pending = rows.filter((row) => row.changed)
  const saveMut = useMutation({
    meta: { vmWrite: true },
    mutationFn: (changes: MembershipChange[]) =>
      saveMemberships(vm, changes, (message) => toast.warning(message)),
    onSuccess: () => {
      toast.success('分组池归属已更新')
      setOpen(false)
    },
    onError: (error: Error) => toast.error(error.message),
    onSettled: async () => {
      setConfirmation(null)
      await Promise.all([
        qc.invalidateQueries({ queryKey: SCHEDULER_POOLS_KEY }),
        qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
        qc.invalidateQueries({ queryKey: vmQueryOptions(vm.id).queryKey }),
        qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
      ])
    },
  })
  const submit = () => {
    if (pending.some((c) => !c.checked)) setConfirmation(pending)
    else if (pending.length) saveMut.mutate(pending)
  }

  return (
    <>
      <Button
        type='button'
        size='sm'
        variant='outline'
        className='h-7 shrink-0 cursor-pointer gap-1 px-2.5 text-xs'
        onClick={() => {
          setEdits(new Map())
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
            <DialogTitle>分配分组池 · {slotActionLabel(vm)}</DialogTitle>
            <DialogDescription>
              勾选要加入的分组池，取消勾选即移出。逐池保存，先加入再移出，失败时已保存的变更不会回滚。独占池请先单独移出再加入。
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
            ) : !rows.length ? (
              <p className='rounded-xl border border-dashed p-6 text-center text-sm text-muted-foreground'>
                暂无可加入的分组池。可先在「分组池」页面创建。
              </p>
            ) : (
              rows.map(({ pool, checked, member, active }) => {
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
                            setEdits((prev) => {
                              const next = new Map(prev)
                              if ((v === true) === active) next.delete(pool.id)
                              else next.set(pool.id, v === true)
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
                        {active
                          ? ' · 本槽已在池内'
                          : member
                            ? ' · 已停用，勾选后重新启用'
                            : ''}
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
              disabled={
                saveMut.isPending ||
                poolsQ.isFetching ||
                poolsQ.isError ||
                !pending.length
              }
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
        open={!!confirmation}
        onOpenChange={(v) => {
          if (v || saveMut.isPending) return
          setConfirmation(null)
        }}
      >
        <DialogContent className='sm:max-w-md'>
          <DialogHeader>
            <DialogTitle>确认移出分组池</DialogTitle>
            <DialogDescription>
              将从以下分组池移出本槽：
              {confirmation
                ?.filter((c) => !c.checked)
                .map((c) => c.pool.name)
                .join('、')}
              。这些池的可用节点可能减少。
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button
              size='sm'
              variant='outline'
              className='cursor-pointer'
              disabled={saveMut.isPending}
              onClick={() => setConfirmation(null)}
            >
              取消
            </Button>
            <Button
              size='sm'
              variant='destructive'
              className='cursor-pointer'
              disabled={
                saveMut.isPending || poolsQ.isError || poolsQ.isFetching
              }
              loading={saveMut.isPending}
              onClick={() => confirmation && saveMut.mutate(confirmation)}
            >
              确认移出
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </>
  )
}
