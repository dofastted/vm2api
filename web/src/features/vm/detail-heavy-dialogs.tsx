import { lazy, Suspense, type RefObject } from 'react'
import { useQuery } from '@tanstack/react-query'
import type {
  Vm,
  VmKernelSnapshot,
  VmProxySnap,
  VmSeedSettings,
} from '@/types/panel-vm'
import { isRemoteVm } from '@/lib/vm-kind'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { vmCragLicenseQueryOptions } from '@/features/vm/queries'
import { isActiveVmPointer } from './active-vm'
import { restoreDialogFocus } from './dialog-focus'
import { NodeChip } from './node-chip'
import { useSessionPanel } from './use-session-panel'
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

function HeavyModalShell({
  open,
  onOpenChange,
  title,
  description,
  returnFocusRef,
  keepAlive = false,
  children,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  title: string
  description: string
  returnFocusRef?: RefObject<HTMLElement | null>
  keepAlive?: boolean
  children: React.ReactNode
}) {
  const content = (
    <Suspense
      fallback={
        <p
          role='status'
          className='py-6 text-center text-sm text-muted-foreground'
        >
          正在加载{title}…
        </p>
      }
    >
      {children}
    </Suspense>
  )
  const session = useSessionPanel(content)
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent
        className='flex max-h-[88vh] flex-col gap-3 sm:max-w-3xl'
        onEscapeKeyDown={(event) => {
          // Radix 在捕获阶段关闭弹窗。保留传播，让 xterm 自己处理 Esc。
          if (
            event.target instanceof HTMLTextAreaElement &&
            event.target.closest('[data-shell-connected]')
          ) {
            event.preventDefault()
          }
        }}
        onCloseAutoFocus={restoreDialogFocus(returnFocusRef)}
      >
        <DialogHeader>
          <DialogTitle>{title}</DialogTitle>
          <DialogDescription>{description}</DialogDescription>
        </DialogHeader>
        <div className='-me-3 min-h-0 flex-1 overflow-y-auto pe-3 pb-1'>
          {keepAlive ? session.outlet : content}
        </div>
      </DialogContent>
      {keepAlive && session.panel}
    </Dialog>
  )
}

function LicenseDialogBody({ vm, onClose }: { vm: Vm; onClose: () => void }) {
  const licenseQuery = useQuery({
    ...vmCragLicenseQueryOptions(vm.id),
    enabled: vm.node_platform !== 'darwin',
  })
  return (
    <CragLicenseEditor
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
  const desktop = useSessionPanel(
    desktopSupported ? (
      <Suspense fallback={<p role='status'>正在加载浏览器桌面…</p>}>
        <VmDesktopCard vm={vm} active={modal === 'desktop'} />
      </Suspense>
    ) : null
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
      <HeavyModalShell
        open={modal === 'ops'}
        keepAlive
        onOpenChange={(open) => !open && onClose()}
        title='运行维护'
        description={`${vm.name || vm.id} · 容器/宿主机、内核、硬件特征与环境时区`}
        returnFocusRef={returnFocusRef}
      >
        <VmMaintenance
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
      </HeavyModalShell>

      <HeavyModalShell
        open={modal === 'seed'}
        keepAlive
        onOpenChange={(open) => !open && onClose()}
        title='初始化配置'
        description={`${vm.name || vm.id} · 种子策略、时区与遥测设置`}
        returnFocusRef={returnFocusRef}
      >
        {seed ? (
          <SeedPolicyCard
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
      </HeavyModalShell>

      <HeavyModalShell
        open={modal === 'license'}
        onOpenChange={(open) => !open && onClose()}
        title='管理宿主订阅'
        description={`${vm.name || vm.id} · CRAG 设备授权与宿主订阅`}
        returnFocusRef={returnFocusRef}
      >
        {vm.node_platform === 'darwin' ? (
          <p className='text-sm text-muted-foreground'>
            macOS 原生节点不运行 CRAG v2 授权。
          </p>
        ) : (
          <LicenseDialogBody vm={vm} onClose={onClose} />
        )}
      </HeavyModalShell>

      <HeavyModalShell
        open={modal === 'desktop'}
        onOpenChange={(open) => !open && onClose()}
        title='浏览器桌面'
        description={`${vm.name || vm.id} · 共享出口的远程浏览器`}
        returnFocusRef={returnFocusRef}
      >
        {onSwitchToReauth ? (
          <Button
            type='button'
            size='sm'
            className='mb-3'
            variant='outline'
            onClick={onSwitchToReauth}
          >
            返回重新授权
          </Button>
        ) : null}
        {desktop.outlet}
      </HeavyModalShell>
      {desktop.panel}

      <HeavyModalShell
        open={modal === 'shell'}
        keepAlive
        onOpenChange={(open) => !open && onClose()}
        title='槽位终端'
        description={`${vm.name || vm.id} · ${remote ? '远端容器' : '容器'}命令行与快捷指令`}
        returnFocusRef={returnFocusRef}
      >
        <VmShellCard {...shellBindings} vm={vm} onChanged={onRefresh} />
      </HeavyModalShell>
    </>
  )
}
