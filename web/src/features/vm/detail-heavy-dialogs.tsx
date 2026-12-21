import { lazy, Suspense, useState, type RefObject } from 'react'
import { useQuery } from '@tanstack/react-query'
import type {
  Vm,
  VmKernelSnapshot,
  VmProxySnap,
  VmSeedSettings,
} from '@/types/panel-vm'
import { isRemoteVm } from '@/lib/vm-kind'
import { Button } from '@/components/ui/button'
import { vmCragLicenseQueryOptions } from '@/features/vm/queries'
import { isActiveVmPointer } from './active-vm'
import { NodeChip } from './node-chip'
import { useSessionPanel } from './use-session-panel'
import { VmDialog } from './vm-dialog'
import { VmDialogPending } from './vm-dialog-actions'
import { shellBindings } from './vm-shell-bindings'

const CragLicenseEditor = lazy(() =>
  import('./crag-license-editor').then((m) => ({
    default: m.CragLicenseEditor,
  }))
)
const VmMaintenance = lazy(() => import('./detail-maintenance'))
const VmDesktopCard = lazy(() =>
  import('./vm-desktop-card').then((m) => ({ default: m.VmDesktopCard }))
)
const SeedPolicyCard = lazy(() =>
  import('./seed-policy-card').then((m) => ({ default: m.SeedPolicyCard }))
)
const VmShellCard = lazy(() =>
  import('./vm-shell-card').then((m) => ({ default: m.VmShellCard }))
)

export type VmHeavyModalKind = 'ops' | 'seed' | 'license' | 'desktop' | 'shell'

function LicenseDialogBody({ vm, onClose }: { vm: Vm; onClose: () => void }) {
  const licenseQuery = useQuery({
    ...vmCragLicenseQueryOptions(vm.id),
    enabled: vm.node_platform !== 'darwin',
  })
  return (
    <CragLicenseEditor
      slotDialog
      vmId={vm.id}
      data={licenseQuery.data}
      loading={licenseQuery.isFetching}
      loadError={licenseQuery.error}
      onRefresh={() => void licenseQuery.refetch()}
      onClose={onClose}
    />
  )
}

export function DetailHeavyDialogs(props: {
  modal: VmHeavyModalKind | null
  onClose: () => void
  returnFocusRef?: RefObject<HTMLElement | null>
  vm: Vm
  kernel?: VmKernelSnapshot | null
  proxy: VmProxySnap
  seed?: VmSeedSettings
  seedError?: string | null
  seedDebug: boolean
  onSeedDebug: (debug: boolean) => void
  seedUploadLog?: string[]
  seedUploadLoading: boolean
  seedUploadError?: string | null
  onSaveSeed: (next: Record<string, unknown>) => Promise<unknown>
  savingSeed: boolean
  savingOps: boolean
  savingTimezone: boolean
  onTimezoneSave: (timezone: string) => void
  onTimezoneFollowProxy: () => void
  onAction: (path: string, body?: unknown) => Promise<boolean> | void
  busy: (key: string) => boolean
  onRefresh: () => void
  onReset: () => void
  onDelete: () => void
  onSwitchToReauth?: () => void
  desktopSupported: boolean
}) {
  const {
    modal,
    onClose,
    returnFocusRef,
    vm,
    kernel,
    proxy,
    seed,
    seedError,
    seedDebug,
    onSeedDebug,
    seedUploadLog,
    seedUploadLoading,
    seedUploadError,
    onSaveSeed,
    savingSeed,
    savingTimezone,
    onTimezoneSave,
    onTimezoneFollowProxy,
    onAction,
    busy,
    onRefresh,
    onReset,
    onDelete,
    onSwitchToReauth,
    desktopSupported,
  } = props

  const remote = isRemoteVm(vm)
  const [desktopPending, setDesktopPending] = useState(false)
  const desktop = useSessionPanel(
    desktopSupported ? (
      <Suspense fallback={<p role='status'>正在加载浏览器桌面…</p>}>
        <VmDesktopCard
          vm={vm}
          fill
          active={modal === 'desktop'}
          onPendingChange={setDesktopPending}
        />
      </Suspense>
    ) : null,
    // 弹窗正文是弹性列，出口跟着撑满，画面区才能吃掉剩余高度
    'flex min-h-0 flex-1 flex-col'
  )
  const cragTelemetry =
    kernel?.telemetry?.state === 'launch_policy' ||
    vm.resolved_dataplane === 'crag'
  const locale =
    typeof vm.locale === 'string'
      ? vm.locale
      : vm.locale === null
        ? null
        : undefined
  const seedSlot = {
    timezone: vm.timezone,
    timezone_source: vm.timezone_source,
    locale,
  }

  return (
    <>
      <VmDialog
        vm={vm}
        expanded
        open={modal === 'ops'}
        keepAlive
        onOpenChange={(open) => !open && onClose()}
        title='运行维护'
        returnFocusRef={returnFocusRef}
      >
        <VmDialogPending pending={props.savingOps || savingTimezone} />
        <VmMaintenance
          VmDialog={VmDialog}
          vm={vm}
          kernel={kernel}
          proxy={proxy}
          savingTimezone={savingTimezone}
          onAction={onAction}
          busy={busy}
          active={isActiveVmPointer(vm)}
          node={<NodeChip nodeId={vm.node_id} className='text-[11px]' />}
          onTimezoneSave={onTimezoneSave}
          onTimezoneFollowProxy={onTimezoneFollowProxy}
          onReset={onReset}
          onDelete={onDelete}
        />
      </VmDialog>

      <VmDialog
        vm={vm}
        expanded
        open={modal === 'seed'}
        keepAlive
        onOpenChange={(open) => !open && onClose()}
        title='初始化配置'
        returnFocusRef={returnFocusRef}
      >
        <VmDialogPending pending={savingSeed} />
        {seed ? (
          <SeedPolicyCard
            vmId={vm.id}
            key={vm.id}
            seed={seed}
            slot={seedSlot}
            telemetry={kernel?.telemetry}
            cragTelemetry={cragTelemetry}
            saving={savingSeed}
            readError={seedError ?? null}
            debug={seedDebug}
            onDebug={onSeedDebug}
            uploadLog={seedUploadLog}
            uploadLoading={seedUploadLoading}
            uploadError={seedUploadError ?? null}
            proxyTimezone={proxy.geo?.timezone || ''}
            onSave={onSaveSeed}
          />
        ) : (
          <p className='py-6 text-center text-sm text-muted-foreground'>
            {seedError ? '种子策略读取失败' : '读取种子策略…'}
          </p>
        )}
      </VmDialog>

      <VmDialog
        vm={vm}
        expanded
        keepAlive
        open={modal === 'license'}
        onOpenChange={(open) => !open && onClose()}
        title='管理宿主订阅'
        returnFocusRef={returnFocusRef}
      >
        {vm.node_platform === 'darwin' ? (
          <p className='text-sm text-muted-foreground'>
            macOS 原生节点不运行 CRAG v2 授权。
          </p>
        ) : (
          <LicenseDialogBody vm={vm} onClose={onClose} />
        )}
      </VmDialog>

      <VmDialog
        vm={vm}
        expanded
        resizable='kin.vm.desktop-dialog-size'
        open={modal === 'desktop'}
        onOpenChange={(open) => !open && onClose()}
        title='浏览器桌面'
        returnFocusRef={returnFocusRef}
      >
        {onSwitchToReauth ? (
          <Button
            type='button'
            size='sm'
            className='self-start'
            variant='outline'
            onClick={onSwitchToReauth}
          >
            返回重新授权
          </Button>
        ) : null}
        <VmDialogPending pending={desktopPending} />
        {desktop.outlet}
      </VmDialog>
      {desktop.panel}

      <VmDialog
        vm={vm}
        expanded
        open={modal === 'shell'}
        keepAlive
        onOpenChange={(open) => !open && onClose()}
        title={remote ? '远端槽位终端' : '槽位终端'}
        onEscapeKeyDown={(event) => {
          if (
            event.target instanceof HTMLTextAreaElement &&
            event.target.closest('[data-shell-connected]')
          )
            event.preventDefault()
        }}
        returnFocusRef={returnFocusRef}
      >
        <VmShellCard {...shellBindings} vm={vm} onChanged={onRefresh} />
      </VmDialog>
    </>
  )
}
