import { lazy, Suspense, useRef, useState } from 'react'
import {
  useMutation,
  useQuery,
  useQueryClient,
  type QueryClient,
} from '@tanstack/react-query'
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
import type { FleetDialogKind } from './fleet-dialogs'

// 维护弹窗点开才下载；提交期间弹窗不能关闭，所以按钮不用再显示加载态。
const FleetDialogs = lazy(() =>
  import('./fleet-dialogs').then((m) => ({ default: m.FleetDialogs }))
)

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
  const [dialog, setDialog] = useState<FleetDialogKind | null>(null)
  const [opened, setOpened] = useState(false)
  const openDialog = (kind: FleetDialogKind) => {
    setOpened(true)
    setDialog(kind)
  }
  const moreBtnRef = useRef<HTMLButtonElement>(null)
  const returnFocusRef = useRef<HTMLButtonElement | null>(null)
  const refresh = useMutation({
    mutationFn: () => Promise.all([invalidateFleet(qc), onRefresh?.(qc)]),
    onSuccess: () => toast.success('已刷新'),
  })
  const probe = useMutation({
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
    onError: (error: Error) => toast.error(error.message),
  })
  const extraActions: [string, boolean, () => void][] = [
    ['额度探测', probe.isPending, () => probe.mutate()],
    ['全槽更新', false, () => openDialog('fleet')],
    ['重装当前内核', false, () => openDialog('kernel')],
  ]
  return (
    <div className='flex items-center md:gap-2'>
      <Button
        variant='outline'
        size='sm'
        aria-label='刷新'
        title='刷新'
        className='max-md:size-11 max-md:border-0 max-md:bg-transparent max-md:px-0 max-md:shadow-none max-md:dark:bg-transparent'
        onClick={() => refresh.mutate()}
        loading={refresh.isPending}
      >
        <RefreshCw aria-hidden='true' className='size-4 md:hidden' />
        <span className='hidden md:inline'>刷新</span>
      </Button>
      {canManage ? (
        <>
          {extraActions.map(([label, pending, run]) => (
            <Button
              key={label}
              variant='outline'
              size='sm'
              className='hidden md:inline-flex'
              onClick={(e) => {
                returnFocusRef.current = e?.currentTarget ?? null
                run()
              }}
              loading={pending}
            >
              {label}
            </Button>
          ))}
          <DropdownMenu>
            <DropdownMenuTrigger asChild>
              <Button
                ref={moreBtnRef}
                variant='outline'
                size='icon'
                aria-label='更多全局操作'
                title='更多全局操作'
                className='size-11 border-0 bg-transparent text-base leading-none shadow-none md:hidden dark:bg-transparent'
              >
                ⋯
              </Button>
            </DropdownMenuTrigger>
            <DropdownMenuContent align='end'>
              {extraActions.map(([label, pending, run]) => (
                <DropdownMenuItem
                  key={label}
                  disabled={pending}
                  onSelect={() => {
                    returnFocusRef.current = moreBtnRef.current
                    run()
                  }}
                >
                  {label}
                </DropdownMenuItem>
              ))}
            </DropdownMenuContent>
          </DropdownMenu>
        </>
      ) : null}

      {opened ? (
        <Suspense fallback={null}>
          <FleetDialogs
            open={dialog}
            onClose={() => setDialog(null)}
            returnFocusRef={returnFocusRef}
            moreBtnRef={moreBtnRef}
            invalidate={() => invalidateFleet(qc)}
          />
        </Suspense>
      ) : null}
    </div>
  )
}
