import { useRef, useState, type ReactNode } from 'react'
import type { Vm, VmKernelSnapshot, VmProxySnap } from '@/types/panel-vm'
import { X } from 'lucide-react'
import {
  isCodexVm,
  isHostRuntimeVm,
  isLegacyContainerCodexVm,
  isRemoteVm,
} from '@/lib/vm-kind'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { Separator } from '@/components/ui/separator'
import { ChoiceTiles } from '@/components/choice-tiles'
import { Field } from '@/features/vm/detail-section-primitives'
import { VmEngineEditor } from '@/features/vm/engine-editor'
import { VmEnvironmentCard } from '@/features/vm/environment-card'
import { VmPersonaEditor } from '@/features/vm/persona-editor'
import { VmPhysicalFeaturesCard } from '@/features/vm/physical-features-card'
import { RuntimeChip } from '@/features/vm/runtime-chip'
import { useBoundConfirm } from './use-vm-write'
import { VmConfirmDialog } from './vm-confirm-dialog'
import type { VmDialog as Shell } from './vm-dialog'
import { VmDialogActions } from './vm-dialog-actions'
import { VmMemoryBlockInner } from './vm-memory-editor'

export function KernelRepairChoices({
  remote,
  kernelMode,
  setKernelMode,
  busy = false,
  onCancel,
  onConfirm,
}: {
  remote: boolean
  kernelMode: 'keep' | 'traits'
  setKernelMode: (mode: 'keep' | 'traits') => void
  busy?: boolean
  onCancel: () => void
  onConfirm: (mode: 'keep' | 'traits') => void
}) {
  return (
    <>
      {remote ? (
        <p>更新 kernel；不会清空家目录或重建身份。</p>
      ) : (
        <ChoiceTiles
          label='更新方式'
          value={kernelMode}
          onChange={setKernelMode}
          choices={[
            {
              value: 'keep',
              title: '保留原数据重建',
              detail:
                '留下凭证、指纹和统计，只换 kernel、cli-node 与 kin-worker / kin-egress。',
            },
            {
              value: 'traits',
              title: '重建新特征',
              detail: '清家目录并重抽计算机身份。',
            },
          ]}
        />
      )}
      <VmDialogActions pending={busy}>
        <Button variant='outline' disabled={busy} onClick={onCancel}>
          <X />
          取消
        </Button>
        <Button
          variant={
            !remote && kernelMode === 'traits'
              ? 'destructive-outline'
              : 'default'
          }
          disabled={busy}
          loading={busy && (remote || kernelMode === 'keep')}
          onClick={() => onConfirm(remote ? 'keep' : kernelMode)}
        >
          {remote
            ? '更新 kernel'
            : kernelMode === 'keep'
              ? '保留原数据重建'
              : '重建新特征'}
        </Button>
      </VmDialogActions>
    </>
  )
}

export type VmOpsProps = {
  vm: Vm
  kernel?: VmKernelSnapshot | null
  proxy: VmProxySnap
  savingTimezone: boolean
  onAction: (path: string, body?: unknown) => Promise<boolean> | void
  /** 该路径的操作正在进行。 */
  busy: (path: string) => boolean
  onTimezoneSave: (timezone: string) => void
  onTimezoneFollowProxy: () => void
  onReset: () => void
  onDelete: () => void
}

type VmMaintenanceProps = VmOpsProps & {
  VmDialog: typeof Shell
  active: boolean
  node: ReactNode
}

export function VmOpsContent(
  props: VmMaintenanceProps & {
    owner?: ReactNode
    shell?: ReactNode
  }
) {
  const kernelTrigger = useRef<HTMLButtonElement>(null)
  const [kernelMode, setKernelMode] = useState<'keep' | 'traits'>('keep')

  const {
    vm,
    proxy,
    savingTimezone,
    onAction,
    busy,
    onTimezoneSave,
    onTimezoneFollowProxy,
    onReset,
    onDelete,
    active,
  } = props

  const gpt = isCodexVm(vm)
  const hostRuntime = isHostRuntimeVm(vm)
  const legacyContainerCodex = isLegacyContainerCodexVm(vm)
  const remote = isRemoteVm(vm)
  const migrating = busy('/migrate-host')
  const repairingKernel = busy('/wrap-cli/repair')
  const identity = [
    vm.id,
    vm.runtime_type,
    vm.node_id,
    vm.runtime?.container,
    vm.resolved_dataplane,
    vm.status,
  ]
  const { VmDialog } = props
  const [kernelOpen, setKernelOpen] = useBoundConfirm(identity, repairingKernel)
  const [confirmKernelTraits, setConfirmKernelTraits] = useBoundConfirm(
    [identity, kernelMode, remote],
    repairingKernel
  )
  const [migrateOpen, setMigrateOpen] = useBoundConfirm(
    [identity, legacyContainerCodex],
    migrating
  )
  const runThen = (p: Promise<boolean> | void, onOk: () => void) =>
    void Promise.resolve(p).then((ok) => ok !== false && onOk())
  const runKernelRepair = (mode: 'keep' | 'traits') =>
    runThen(onAction('/wrap-cli/repair', { mode }), () => {
      setConfirmKernelTraits(false)
      setKernelOpen(false)
    })
  return (
    <div className='space-y-3'>
      {props.owner}
      {!gpt ? (
        <VmEngineEditor id={vm.id} vm={vm} kernel={props.kernel} />
      ) : null}
      {legacyContainerCodex ? (
        <Card className='border-[var(--status-warn)]'>
          <CardHeader className='flex flex-row flex-wrap items-center justify-between gap-2 space-y-0 pb-2'>
            <CardTitle className='text-sm'>宿主机迁移</CardTitle>
            <Button
              type='button'
              size='sm'
              variant='destructive-outline'
              className='h-7 text-xs'
              loading={migrating}
              onClick={() => setMigrateOpen(true)}
            >
              迁移至宿主机并清理空壳容器
            </Button>
          </CardHeader>
          <CardContent className='pt-0 text-xs text-muted-foreground'>
            该 Codex 实例当前仍登记为旧版{' '}
            {vm.runtime_type === 'kvm' ? 'KVM' : 'Docker'}{' '}
            容器形态。推理已优先走宿主机 Rust
            内核，可一键清理旧空壳容器释放内存并固化为宿主机形态。
          </CardContent>
        </Card>
      ) : null}
      {hostRuntime ? (
        <Card>
          <CardHeader className='pb-2'>
            <CardTitle className='text-sm'>宿主机运行形态</CardTitle>
          </CardHeader>
          <CardContent className='divide-y pt-0'>
            <Field label='形态'>
              <RuntimeChip vm={vm} />
            </Field>
            <Field label='服务器'>{props.node}</Field>
            <Field label='主机名'>
              <span className='font-mono text-xs'>
                {String(
                  vm.computer_profile?.device?.hostname ||
                    (vm.fingerprint as Record<string, unknown> | undefined)
                      ?.hostname ||
                    '—'
                )}
              </span>
            </Field>
          </CardContent>
        </Card>
      ) : (
        <Card>
          <CardHeader className='pb-2'>
            <CardTitle className='text-sm'>容器</CardTitle>
          </CardHeader>
          <CardContent className='divide-y pt-0'>
            <Field label='服务器'>{props.node}</Field>
            <Field label='容器'>
              <span className='font-mono text-xs'>
                {String(
                  (vm.runtime as Record<string, unknown> | undefined)
                    ?.container ||
                    vm.container ||
                    '—'
                )}
              </span>
            </Field>
            {(vm.runtime as Record<string, unknown> | undefined)
              ?.egress_container ? (
              <Field label='出口容器'>
                <span className='font-mono text-xs'>
                  {String(
                    (vm.runtime as Record<string, unknown>).egress_container
                  )}
                </span>
              </Field>
            ) : null}
            <Field label='guest'>
              <span className='font-mono text-xs'>
                {String(
                  (vm.fingerprint as Record<string, unknown> | undefined)
                    ?.hostname || '未采集'
                )}
              </span>
            </Field>
          </CardContent>
        </Card>
      )}
      <VmPhysicalFeaturesCard
        vm={vm}
        proxy={proxy}
        collecting={busy('/collect-identity')}
        resetting={busy('/fingerprint/reset')}
        onCollect={() => onAction('/collect-identity')}
        onResetFingerprint={() => onAction('/fingerprint/reset', {})}
      />
      <VmEnvironmentCard
        vm={vm}
        proxy={proxy}
        saving={savingTimezone}
        onSave={onTimezoneSave}
        onFollowProxy={onTimezoneFollowProxy}
      />
      <div className='flex flex-wrap gap-2'>
        <Button
          size='sm'
          variant='outline'
          disabled={busy('/activate') || busy('/deactivate')}
          loading={busy('/activate') || busy('/deactivate')}
          title={
            active
              ? '清空面板默认实例，不影响调度'
              : '写入 vms/active.json，面板默认接口指向当前实例'
          }
          onClick={() => onAction(active ? '/deactivate' : '/activate')}
        >
          {active ? '取消活跃' : '设为活跃'}
        </Button>
        <Button
          size='sm'
          variant='outline'
          loading={busy('/reload')}
          onClick={() => onAction('/reload')}
        >
          {gpt ? '重载 Codex kernel' : '重载内核进程'}
        </Button>
        {gpt ? null : (
          <Button
            size='sm'
            variant='outline'
            loading={busy('/reconcile-fingerprint')}
            onClick={() => onAction('/reconcile-fingerprint', {})}
          >
            对齐官方指纹
          </Button>
        )}
      </div>
      {gpt ? null : (
        <>
          <Separator />
          <div className='flex flex-wrap items-center gap-2'>
            {remote ? null : (
              <div className='space-y-1'>
                <Button
                  size='sm'
                  variant='outline'
                  loading={busy('/wrap-cli/promote')}
                  aria-describedby='wrap-template-help'
                  onClick={() => onAction('/wrap-cli/promote')}
                >
                  设为 Wrap CLI 模板
                </Button>
                <p
                  id='wrap-template-help'
                  className='text-xs text-muted-foreground'
                >
                  用当前实例的 Wrap CLI 文件替换现有模板。
                </p>
              </div>
            )}
            <Button
              size='sm'
              variant='outline'
              loading={busy('/wrap-cli/repair')}
              ref={kernelTrigger}
              onClick={() => setKernelOpen(true)}
            >
              重装 kernel
            </Button>
          </div>
        </>
      )}
      {props.shell}
      <Separator />
      <div className='flex flex-wrap gap-2'>
        <Button size='sm' variant='destructive-outline' onClick={onReset}>
          重置槽位
        </Button>
        <Button size='sm' variant='destructive-outline' onClick={onDelete}>
          删除此实例
        </Button>
      </div>
      <VmDialog
        vm={vm}
        title='重装 kernel'
        open={kernelOpen && !gpt}
        onOpenChange={setKernelOpen}
        returnFocusRef={kernelTrigger}
      >
        <KernelRepairChoices
          remote={remote}
          kernelMode={kernelMode}
          setKernelMode={setKernelMode}
          busy={repairingKernel}
          onCancel={() => setKernelOpen(false)}
          onConfirm={(mode) =>
            mode === 'traits'
              ? setConfirmKernelTraits(true)
              : void runKernelRepair('keep')
          }
        />
      </VmDialog>
      <VmConfirmDialog
        vm={vm}
        open={
          confirmKernelTraits &&
          !remote &&
          kernelOpen &&
          kernelMode === 'traits'
        }
        onOpenChange={setConfirmKernelTraits}
        title='重建新特征？'
        desc={`清空 ${vm.id} 家目录与凭证并重抽身份。`}
        confirmText='确认重建'
        destructive
        isLoading={repairingKernel}
        handleConfirm={() => void runKernelRepair('traits')}
      />
      <VmConfirmDialog
        vm={vm}
        open={migrateOpen && legacyContainerCodex}
        onOpenChange={setMigrateOpen}
        title='确认迁移至宿主机并清理空壳容器？'
        desc={`把 ${vm.name || vm.id} 切为宿主机 Rust 内核并清理原 ${vm.runtime_type === 'kvm' ? 'KVM' : 'Docker'} 容器；凭证、代理与统计保留。`}
        confirmText='确认迁移'
        isLoading={migrating}
        handleConfirm={() =>
          runThen(onAction('/migrate-host'), () => setMigrateOpen(false))
        }
      />
    </div>
  )
}

export default function VmMaintenance(props: VmMaintenanceProps) {
  const { vm } = props
  return (
    <div className='space-y-3'>
      <VmOpsContent {...props} />
      <VmMemoryBlockInner vm={vm} VmDialog={props.VmDialog} />
      {isCodexVm(vm) ? null : <VmPersonaEditor id={vm.id} vm={vm} />}
    </div>
  )
}
