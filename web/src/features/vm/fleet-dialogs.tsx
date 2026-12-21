import { useRef, useState, type RefObject } from 'react'
import { useMutation } from '@tanstack/react-query'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { wrapSyncKernelFails } from '@/lib/wrap-health'
import { Button } from '@/components/ui/button'
import { ChoiceTiles } from '@/components/choice-tiles'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { VmDialog } from '@/features/vm/vm-dialog'
import { VmDialogActions } from '@/features/vm/vm-dialog-actions'
import type { WrapSyncReport } from '@/features/wrap/queries'
import {
  syncReportFromError,
  syncReportSummary,
} from '@/features/wrap/sync-report'
import { PendingVmWrite } from './pending-vm-write'

type FleetAction = 'roll' | 'collect'

type FleetReport = {
  action?: FleetAction
  total?: number
  ok_count?: number
  items?: { id?: string; ok?: boolean }[]
}

export default function FleetDialogs({
  kind,
  onClose,
  moreBtnRef,
  mutationKey,
  canSubmit,
  invalidate,
}: {
  kind: 'fleet' | 'kernel'
  onClose: () => void
  moreBtnRef: RefObject<HTMLButtonElement | null>
  mutationKey: string[]
  canSubmit: () => boolean
  invalidate: () => Promise<void>
}) {
  const fleetOpen = kind === 'fleet'
  const kernelOpen = kind === 'kernel'
  const [kernelMode, setKernelMode] = useState<'keep' | 'traits'>('keep')
  const [confirmTraits, setConfirmTraits] = useState(false)
  const kernelButton = useRef<HTMLButtonElement>(null)
  const confirmReturn = useRef<HTMLButtonElement>(null)
  const fleet = useMutation({
    mutationKey,
    mutationFn: (action: FleetAction) =>
      api<FleetReport>('/api/panel/vms/fleet-update', {
        method: 'POST',
        body: JSON.stringify({ action, concurrency: 4 }),
      }),
    onSuccess: async (report, action) => {
      const items = report.items || []
      const total = report.total ?? items.length
      const ok = report.ok_count ?? items.filter((x) => x?.ok).length
      const failed = items.filter((x) => x && !x.ok).map((x) => x.id || '?')
      const label =
        (report.action ?? action) === 'collect' ? '仅采集' : '重载并采集'
      if (failed.length) {
        toast.error(`${label} ${ok}/${total} · 失败 ${failed.join('、')}`)
      } else {
        toast.success(`${label} ${ok}/${total}`)
      }
      await invalidate()
    },
    onError: (error: Error, action) =>
      toast.error(
        `全槽${action === 'collect' ? '采集' : '重载并采集'}失败 · ${error.message}`
      ),
  })
  const wrapSync = useMutation({
    mutationKey,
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
      // 成功时两层同时关闭，确认框也要回到全局菜单按钮。
      confirmReturn.current = moreBtnRef.current
    },
    onError: (error: Error, mode) => {
      // 部分槽失败时网关回 400，正文仍是逐槽报告。
      const report = syncReportFromError(error)
      toast.error(
        report
          ? `kernel 重装 ${syncReportSummary(report)}`
          : `重装内核（${mode === 'traits' ? '新特征' : '保留原数据'}）失败 · ${error.message}`
      )
    },
    onSettled: invalidate,
  })

  const pending = fleet.isPending || wrapSync.isPending
  const update = (action: FleetAction) => {
    if (fleetOpen && canSubmit()) fleet.mutate(action, { onSuccess: onClose })
  }
  const reinstall = () => {
    if (!kernelOpen || !canSubmit()) return
    if (kernelMode === 'traits' && !confirmTraits) {
      confirmReturn.current = kernelButton.current
      return setConfirmTraits(true)
    }
    wrapSync.mutate(kernelMode, { onSuccess: onClose })
  }

  return (
    <>
      {pending ? (
        <PendingVmWrite action={fleetOpen ? '全槽更新' : '重装当前内核'} />
      ) : null}
      <VmDialog
        open={fleetOpen}
        onOpenChange={onClose}
        returnFocusRef={moreBtnRef}
        title='全槽更新'
        description='全局操作 · 运行中的槽位'
        closeLabel='取消'
      >
        <p>
          只采集特征，或先重载运行中的 runtime 再采集。两种操作均保留二进制。KVM
          槽在适配器未接线时会失败并跳过。
        </p>
        <p className='text-sm text-muted-foreground'>
          重装当前内核：本地槽换挂载的 kernel / cli-node
          并重启进程；集群槽用同一份 kernel、cli-node 和 Go
          遥测重建镜像，再换容器。凭证和指纹保留。
        </p>
        {fleet.error ? (
          <p role='alert' className='text-destructive'>
            {fleet.error.message}
          </p>
        ) : null}
        <VmDialogActions pending={fleet.isPending}>
          <Button
            variant='outline'
            disabled={pending}
            loading={fleet.isPending && fleet.variables === 'collect'}
            onClick={() => update('collect')}
          >
            只采集
          </Button>
          <Button
            disabled={pending}
            loading={fleet.isPending && fleet.variables === 'roll'}
            onClick={() => update('roll')}
          >
            重载并采集
          </Button>
        </VmDialogActions>
      </VmDialog>
      <VmDialog
        open={kernelOpen}
        onOpenChange={onClose}
        returnFocusRef={moreBtnRef}
        title='重装当前内核'
        description='全局操作 · 本机和集群槽位，排除 Codex'
        closeLabel='取消'
      >
        <p>
          本地槽和集群槽都换成当前 kernel、cli-node 与 Go
          遥测。运行中的槽位将重启。集群槽仅更新镜像并更换容器。
        </p>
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
        {wrapSync.error && !confirmTraits ? (
          <p role='alert' className='text-destructive'>
            {wrapSync.error.message}
          </p>
        ) : null}
        <VmDialogActions pending={wrapSync.isPending && !confirmTraits}>
          <Button
            ref={kernelButton}
            disabled={pending}
            loading={!confirmTraits && wrapSync.isPending}
            variant={
              kernelMode === 'traits' ? 'destructive-outline' : 'default'
            }
            onClick={reinstall}
          >
            {kernelMode === 'keep' ? '保留原数据重建' : '重建新特征'}
          </Button>
        </VmDialogActions>
      </VmDialog>
      <ConfirmDialog
        open={kernelOpen && kernelMode === 'traits' && confirmTraits}
        returnFocusRef={confirmReturn}
        onOpenChange={setConfirmTraits}
        title='重建新特征？'
        desc='本机槽将清空家目录和凭据，重新生成设备特征。集群槽只换镜像，运行中槽位将重启。Codex 槽不参与。'
        confirmText='确认重建'
        destructive
        isLoading={wrapSync.isPending}
        handleConfirm={reinstall}
      >
        {wrapSync.error ? (
          <p role='alert' className='text-destructive'>
            {wrapSync.error.message}
          </p>
        ) : null}
      </ConfirmDialog>
    </>
  )
}
