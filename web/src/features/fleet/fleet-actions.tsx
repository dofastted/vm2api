import { lazy, Suspense, useRef, useState } from 'react'
import {
  useMutation,
  useQuery,
  useQueryClient,
  type QueryClient,
} from '@tanstack/react-query'
import { Block } from '@tanstack/react-router'
import { RefreshCw } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { meQueryOptions } from '@/features/auth/queries'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import { vmsListQueryOptions } from '@/features/vm/queries'

const FleetDialogs = lazy(() => import('@/features/vm/fleet-dialogs'))

type ProbeItem = {
  vm_id?: string
  id?: string
  ok?: boolean
  error?: unknown
}

function errorText(value: unknown): string {
  if (!value) return ''
  if (typeof value === 'string') return value
  if (value instanceof Error) return value.message
  if (typeof value === 'object') {
    const rec = value as Record<string, unknown>
    const nested = rec.error as Record<string, unknown> | undefined
    return String(
      rec.message ||
        nested?.message ||
        rec.code ||
        nested?.code ||
        JSON.stringify(value)
    )
  }
  return String(value)
}

async function invalidateFleet(qc: QueryClient) {
  await Promise.all([
    qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
    qc.invalidateQueries({ queryKey: proxiesQueryOptions().queryKey }),
    qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
    qc.invalidateQueries({
      predicate: (q) =>
        Array.isArray(q.queryKey) &&
        q.queryKey[0] === 'panel' &&
        q.queryKey[1] === 'vm',
    }),
  ])
}

export function FleetActions({
  onRefresh,
}: {
  onRefresh?: (qc: QueryClient) => Promise<void> | void
} = {}) {
  const qc = useQueryClient()
  const me = useQuery(meQueryOptions())
  // 额度探测、全槽更新、重装内核都是管理员接口，其它角色点了只会 403。
  const canManage = me.data?.role === 'admin'
  const [dialog, setDialog] = useState<'fleet' | 'kernel' | null>(null)
  const moreBtnRef = useRef<HTMLButtonElement>(null)
  const mutationKey = ['panel', 'fleet-maintenance']
  const canSubmit = () => canManage && !qc.isMutating({ mutationKey })
  const refresh = useMutation({
    mutationFn: () => Promise.all([invalidateFleet(qc), onRefresh?.(qc)]),
    onSuccess: () => toast.success('已刷新'),
  })
  const probe = useMutation({
    mutationKey,
    mutationFn: () =>
      api<{ items?: ProbeItem[] }>('/api/panel/probe', {
        method: 'POST',
        body: JSON.stringify({ hop: true, force: true }),
      }),
    onSuccess: async (data) => {
      const items = data.items || []
      const ok = items.filter((x) => x && x.ok).length
      const failed = items.filter((x) => x && !x.ok)
      if (failed.length) {
        const reasons = failed
          .slice(0, 2)
          .map(
            (x) => `${x.vm_id || x.id || '?'} ${errorText(x.error) || '失败'}`
          )
          .join('；')
        toast.error(
          `探测 ${ok}/${items.length} · 失败 ${failed.length}${reasons ? ` · ${reasons}` : ''}`
        )
      } else {
        toast.success(`探测完成 ${ok}/${items.length}`)
      }
      await invalidateFleet(qc)
    },
    onError: (error: Error) =>
      toast.error(`全局额度探测失败 · ${error.message}`),
  })
  const pending = probe.isPending
  const probeAll = () => {
    if (!canSubmit()) return
    moreBtnRef.current?.focus({ preventScroll: true })
    probe.mutate()
  }
  return (
    <div className='flex items-center gap-2'>
      <Button
        variant='outline'
        size='sm'
        aria-label='刷新'
        title='刷新'
        className='max-md:size-8 max-md:px-0'
        onClick={() => refresh.mutate()}
        loading={refresh.isPending}
      >
        <RefreshCw aria-hidden='true' className='size-4 md:hidden' />
        <span className='hidden md:inline'>刷新</span>
      </Button>
      {canManage ? (
        <>
          <Button
            variant='outline'
            size='sm'
            className='hidden md:inline-flex'
            loading={probe.isPending}
            disabled={pending}
            onClick={probeAll}
          >
            额度探测
          </Button>
          <DropdownMenu>
            <DropdownMenuTrigger asChild>
              <Button
                ref={moreBtnRef}
                variant='outline'
                size='icon'
                aria-label='更多全局操作'
                onKeyDown={(event) => {
                  if (event.key === 'Escape' && dialog) setDialog(null)
                }}
                title='更多全局操作'
                className='size-8 text-base leading-none'
              >
                ⋯
              </Button>
            </DropdownMenuTrigger>
            <DropdownMenuContent align='end'>
              <DropdownMenuItem
                className='md:hidden'
                disabled={pending}
                onSelect={probeAll}
              >
                额度探测
              </DropdownMenuItem>
              <DropdownMenuItem
                disabled={pending}
                onSelect={() => setDialog('fleet')}
              >
                全槽更新
              </DropdownMenuItem>
              <DropdownMenuItem
                disabled={pending}
                onSelect={() => setDialog('kernel')}
              >
                重装当前内核
              </DropdownMenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
        </>
      ) : null}

      {pending ? (
        <Block
          enableBeforeUnload
          shouldBlockFn={() => {
            toast.info('全局额度探测有操作正在进行，请等待结果后再离开。')
            return true
          }}
        />
      ) : null}
      {canManage && dialog ? (
        <Suspense fallback={<span role='status'>正在加载维护操作…</span>}>
          <FleetDialogs
            kind={dialog}
            onClose={() => setDialog(null)}
            moreBtnRef={moreBtnRef}
            mutationKey={mutationKey}
            canSubmit={canSubmit}
            invalidate={() => invalidateFleet(qc)}
          />
        </Suspense>
      ) : null}
    </div>
  )
}
