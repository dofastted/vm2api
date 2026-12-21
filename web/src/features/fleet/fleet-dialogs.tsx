import { useState, type RefObject } from 'react'
import { useMutation } from '@tanstack/react-query'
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
import { BlockLeave } from '@/components/block-leave'
import { ChoiceTiles } from '@/components/choice-tiles'
import { ConfirmDialog } from '@/components/confirm-dialog'
import type { WrapSyncReport } from '@/features/wrap/queries'
import {
  syncReportFromError,
  syncReportSummary,
} from '@/features/wrap/sync-report'

export type FleetDialogKind = 'fleet' | 'kernel'

type FleetAction = 'roll' | 'collect'

type FleetReport = {
  action?: FleetAction
  total?: number
  ok_count?: number
  items?: { id?: string; ok?: boolean }[]
}

export function FleetDialogs({
  open,
  onClose,
  returnFocusRef,
  moreBtnRef,
  invalidate,
}: {
  open: FleetDialogKind | null
  onClose: () => void
  returnFocusRef: RefObject<HTMLButtonElement | null>
  moreBtnRef: RefObject<HTMLButtonElement | null>
  invalidate: () => Promise<unknown>
}) {
  const [kernelMode, setKernelMode] = useState<'keep' | 'traits'>('keep')
  const [confirmTraits, setConfirmTraits] = useState(false)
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
      onClose()
      await invalidate()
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
      onClose()
    },
    onError: (error: Error) => {
      // 部分槽失败时网关回 400，正文仍是逐槽报告。
      const report = syncReportFromError(error)
      toast.error(
        report ? `kernel 重装 ${syncReportSummary(report)}` : error.message
      )
    },
    onSettled: () => invalidate(),
  })

  const stopBusy = (e: Event) => {
    if (fleet.isPending || wrapSync.isPending) e.preventDefault()
  }
  const dialogProps = {
    onCloseAutoFocus: (e: Event) => {
      e.preventDefault()
      const t = returnFocusRef.current
      ;(t?.offsetParent ? t : moreBtnRef.current)?.focus()
    },
    onEscapeKeyDown: stopBusy,
    onPointerDownOutside: stopBusy,
  }

  return (
    <>
      {fleet.isPending || wrapSync.isPending ? <BlockLeave /> : null}
      <Dialog
        open={open === 'fleet'}
        onOpenChange={(next) => {
          if (!next && !fleet.isPending) onClose()
        }}
      >
        <DialogContent {...dialogProps}>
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
              onClick={() => onClose()}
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
        open={open === 'kernel'}
        onOpenChange={(next) => {
          if (!next && !wrapSync.isPending) onClose()
        }}
      >
        <DialogContent {...dialogProps}>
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
              onClick={() => onClose()}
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
    </>
  )
}
