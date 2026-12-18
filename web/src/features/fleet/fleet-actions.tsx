import { useRef, useState } from 'react'
import {
  useMutation,
  useQuery,
  useQueryClient,
  type QueryClient,
} from '@tanstack/react-query'
import { RefreshCw } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { wrapSyncKernelFails } from '@/lib/wrap-health'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { ChoiceTiles } from '@/components/choice-tiles'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { meQueryOptions } from '@/features/auth/queries'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import { vmsListQueryOptions } from '@/features/vm/queries'
import type { WrapSyncReport } from '@/features/wrap/queries'
import {
  syncReportFromError,
  syncReportSummary,
} from '@/features/wrap/sync-report'

type FleetAction = 'roll' | 'collect'

type FleetReport = {
  action?: FleetAction
  total?: number
  ok_count?: number
  items?: { id?: string; ok?: boolean }[]
}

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
  const [fleetOpen, setFleetOpen] = useState(false)
  const [kernelOpen, setKernelOpen] = useState(false)
  const [kernelMode, setKernelMode] = useState<'keep' | 'traits'>('keep')
  const [confirmTraits, setConfirmTraits] = useState(false)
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
  const fleet = useMutation({
    mutationFn: (action: FleetAction) =>
      api<FleetReport>('/api/panel/vms/fleet-update', {
        method: 'POST',
        body: JSON.stringify({ action, concurrency: 4 }),
      }),
    onSuccess: async (report) => {
      const items = report.items || []
      const total = report.total ?? items.length
      const ok = report.ok_count ?? items.filter((x) => x?.ok).length
      const failed = items.filter((x) => x && !x.ok).map((x) => x.id || '?')
      const label = report.action === 'collect' ? '仅采集' : '重载并采集'
      if (failed.length) {
        toast.error(`${label} ${ok}/${total} · 失败 ${failed.join('、')}`)
      } else {
        toast.success(`${label} ${ok}/${total}`)
      }
      setFleetOpen(false)
      await invalidateFleet(qc)
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const wrapSync = useMutation({
    mutationFn: (mode: 'keep' | 'traits') =>
      api<WrapSyncReport>('/api/panel/wrap-cli/sync', {
        method: 'POST',
        body: JSON.stringify({ restart: true, mode }),
      }),
    onSuccess: (report) => {
      const total = report.total ?? 0
      const ok = report.ok_count ?? 0
      const kernelFail = wrapSyncKernelFails(report.items)
      if ((report.failed_count || 0) > 0) {
        toast.error(`kernel 重装 ${syncReportSummary(report)}`)
      } else if (kernelFail > 0) {
        toast.error(`kernel 文件 ${ok}/${total}，进程未起来 ${kernelFail}`)
      } else {
        toast.success(`kernel 重装 ${ok}/${total}`)
      }
      setConfirmTraits(false)
      setKernelOpen(false)
    },
    onError: (error: Error) => {
      // 部分槽失败时网关回 400，正文仍是逐槽报告。
      const report = syncReportFromError(error)
      toast.error(
        report ? `kernel 重装 ${syncReportSummary(report)}` : error.message
      )
    },
    onSettled: () => invalidateFleet(qc),
  })

  const extraActions: [string, boolean, () => void][] = [
    ['额度探测', probe.isPending, () => probe.mutate()],
    ['全槽更新', fleet.isPending, () => setFleetOpen(true)],
    ['重装当前内核', wrapSync.isPending, () => setKernelOpen(true)],
  ]
  const stopBusy = (e: Event) => {
    if (fleet.isPending || wrapSync.isPending) e.preventDefault()
  }
  const restoreFocus = (e: Event) => {
    e.preventDefault()
    const t = returnFocusRef.current
    ;(t?.offsetParent !== null || !moreBtnRef.current?.offsetParent
      ? t
      : moreBtnRef.current
    )?.focus()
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
                className='size-8 md:hidden'
              >
                <span aria-hidden='true' className='text-base leading-none'>
                  ⋯
                </span>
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

      <Dialog
        open={fleetOpen}
        onOpenChange={(open) => !fleet.isPending && setFleetOpen(open)}
      >
        <DialogContent
          onCloseAutoFocus={restoreFocus}
          onEscapeKeyDown={stopBusy}
          onPointerDownOutside={stopBusy}
        >
          <DialogHeader>
            <DialogTitle>全槽更新</DialogTitle>
            <DialogDescription>
              全槽更新只重载已在跑的 runtime 并采集特征，不换二进制。KVM
              槽在适配器未接线时会失败并跳过。
            </DialogDescription>
          </DialogHeader>
          <p className='text-sm text-muted-foreground'>
            重装当前内核：本地槽换挂载的 kernel / cli-node
            并重启进程；集群槽用同一份 kernel、cli-node 和 Go
            遥测重建镜像，再换容器。凭证和指纹保留。
          </p>
          <DialogFooter>
            <Button
              variant='outline'
              onClick={() => setFleetOpen(false)}
              disabled={fleet.isPending}
            >
              取消
            </Button>
            <Button
              variant='outline'
              loading={fleet.isPending}
              onClick={() => fleet.mutate('collect')}
            >
              只采集
            </Button>
            <Button
              loading={fleet.isPending}
              onClick={() => fleet.mutate('roll')}
            >
              重载并采集
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
      <Dialog
        open={kernelOpen}
        onOpenChange={(open) => !wrapSync.isPending && setKernelOpen(open)}
      >
        <DialogContent
          onCloseAutoFocus={restoreFocus}
          onEscapeKeyDown={stopBusy}
          onPointerDownOutside={stopBusy}
        >
          <DialogHeader>
            <DialogTitle>重装当前内核</DialogTitle>
            <DialogDescription>
              本地槽和集群槽都换成当前 kernel、cli-node 与 Go 遥测。Codex
              槽不参与。
            </DialogDescription>
          </DialogHeader>
          <ChoiceTiles
            label='更新方式'
            value={kernelMode}
            onChange={setKernelMode}
            choices={[
              {
                value: 'keep',
                title: '保留原数据重建',
                detail: '留下凭证、指纹和统计，只换服务并重启运行中的槽。',
              },
              {
                value: 'traits',
                title: '重建新特征',
                detail: '本机槽清家目录并重抽计算机身份；集群槽仍只换镜像。',
              },
            ]}
          />
          <DialogFooter>
            <Button
              variant='outline'
              onClick={() => setKernelOpen(false)}
              disabled={wrapSync.isPending}
            >
              取消
            </Button>
            <Button
              disabled={wrapSync.isPending}
              loading={kernelMode === 'keep' && wrapSync.isPending}
              variant={
                kernelMode === 'traits' ? 'destructive-outline' : 'default'
              }
              onClick={() =>
                kernelMode === 'traits'
                  ? setConfirmTraits(true)
                  : wrapSync.mutate('keep')
              }
            >
              {kernelMode === 'keep' ? '保留原数据重建' : '重建新特征'}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
      <ConfirmDialog
        open={confirmTraits}
        onOpenChange={setConfirmTraits}
        title='重建新特征？'
        desc='清本机槽家目录并重抽特征，重启运行中槽位。'
        confirmText='确认重建'
        destructive
        isLoading={wrapSync.isPending}
        handleConfirm={() => wrapSync.mutate('traits')}
      />
    </div>
  )
}
