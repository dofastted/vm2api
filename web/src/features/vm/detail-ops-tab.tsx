import { useState } from 'react'
import type { Vm, VmKernelSnapshot, VmProxySnap } from '@/types/panel-vm'
import { type CredType, credTypeLabel } from '@/lib/cred-type'
import {
  isCodexVm,
  isHostRuntimeVm,
  isLegacyContainerCodexVm,
} from '@/lib/vm-kind'
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
  AlertDialogTrigger,
} from '@/components/ui/alert-dialog'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Separator } from '@/components/ui/separator'
import { TabsContent } from '@/components/ui/tabs'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { ChoiceTiles } from '@/components/choice-tiles'
import { isActiveVmPointer } from '@/features/vm/active-vm'
import { Field } from '@/features/vm/detail-section-primitives'
import { VmEngineEditor } from '@/features/vm/engine-editor'
import { VmEnvironmentCard } from '@/features/vm/environment-card'
import { NodeChip } from '@/features/vm/node-chip'
import { VmPhysicalFeaturesCard } from '@/features/vm/physical-features-card'
import { isRemoteVm, REMOTE_UNSUPPORTED_TEXT } from '@/features/vm/placement'
import { RuntimeChip } from '@/features/vm/runtime-chip'
import { VmOwnerAdminCard } from '@/features/vm/vm-owner-admin-card'
import { VmShellCard } from '@/features/vm/vm-shell-card'

export function KernelRepairChoices({
  remote,
  kernelMode,
  setKernelMode,
  onCancel,
  onConfirm,
}: {
  remote: boolean
  kernelMode: 'keep' | 'traits'
  setKernelMode: (mode: 'keep' | 'traits') => void
  onCancel: () => void
  onConfirm: (mode: 'keep' | 'traits') => void
}) {
  return (
    <>
      <DialogHeader>
        <DialogTitle>重装 kernel</DialogTitle>
      </DialogHeader>
      {remote ? (
        <DialogDescription>
          更新 kernel；不会清空家目录或重建身份。
        </DialogDescription>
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
      <DialogFooter>
        <Button variant='outline' onClick={onCancel}>
          取消
        </Button>
        <Button
          variant={
            !remote && kernelMode === 'traits' ? 'destructive' : 'default'
          }
          onClick={() => onConfirm(remote ? 'keep' : kernelMode)}
        >
          {remote
            ? '确认'
            : kernelMode === 'keep'
              ? '保留原数据重建'
              : '重建新特征'}
        </Button>
      </DialogFooter>
    </>
  )
}

type VmOpsTabProps = {
  vm: Vm
  kernel?: VmKernelSnapshot | null
  proxy: VmProxySnap
  officialCc: boolean
  credType: CredType
  canRefresh: boolean
  refreshBlocked: string
  savingTimezone: boolean
  onAction: (path: string, body?: unknown) => void
  /** 该路径的操作正在进行。 */
  busy: (path: string) => boolean
  /** 终端快捷指令执行后刷新详情。 */
  onRefresh: () => void
  onTimezoneSave: (timezone: string) => void
  onTimezoneFollowProxy: () => void
  onReset: () => void
  onDelete: () => void
}

export function VmOpsTab(props: VmOpsTabProps) {
  const [kernelOpen, setKernelOpen] = useState(false)
  const [kernelMode, setKernelMode] = useState<'keep' | 'traits'>('keep')
  const [migrateOpen, setMigrateOpen] = useState(false)
  const {
    vm,
    proxy,
    officialCc,
    credType,
    canRefresh,
    refreshBlocked,
    savingTimezone,
    onAction,
    busy,
    onRefresh,
    onTimezoneSave,
    onTimezoneFollowProxy,
    onReset,
    onDelete,
  } = props

  const gpt = isCodexVm(vm)
  const hostRuntime = isHostRuntimeVm(vm)
  const legacyContainerCodex = isLegacyContainerCodexVm(vm)
  const remote = isRemoteVm(vm)
  const migrating = busy('/migrate-host')
  return (
    <TabsContent value='ops' className='space-y-3 pt-4'>
      <VmOwnerAdminCard vm={vm} />
      {!gpt ? (
        <VmEngineEditor id={vm.id} vm={vm} kernel={props.kernel} />
      ) : null}
      {legacyContainerCodex ? (
        <Card className='border-amber-500/40 bg-amber-500/5'>
          <CardHeader className='flex flex-row flex-wrap items-center justify-between gap-2 space-y-0 pb-2'>
            <CardTitle className='text-sm'>宿主机迁移</CardTitle>
            <AlertDialog open={migrateOpen} onOpenChange={setMigrateOpen}>
              <AlertDialogTrigger asChild>
                <Button
                  type='button'
                  size='sm'
                  variant='outline'
                  className='h-7 text-xs'
                  loading={migrating}
                  disabled={migrating}
                >
                  迁移至宿主机并清理空壳容器
                </Button>
              </AlertDialogTrigger>
              <AlertDialogContent>
                <AlertDialogHeader>
                  <AlertDialogTitle>
                    确认迁移至宿主机并清理空壳容器？
                  </AlertDialogTitle>
                  <AlertDialogDescription>
                    将把存量 Codex 实例「{vm.name || vm.id}
                    」切换为宿主机 Rust 内核运行形态（runtime.type =
                    host），并安全停用、清理原空壳{' '}
                    {vm.runtime_type === 'kvm' ? 'KVM 虚拟机' : 'Docker 容器'}；
                    已绑定的 OAuth 凭证、代理节点、历史统计与原有
                    installation_id 均会完整保留。
                  </AlertDialogDescription>
                </AlertDialogHeader>
                <AlertDialogFooter>
                  <AlertDialogCancel disabled={migrating}>
                    取消
                  </AlertDialogCancel>
                  <AlertDialogAction
                    disabled={migrating}
                    onClick={(event) => {
                      event.preventDefault()
                      setMigrateOpen(false)
                      onAction('/migrate-host')
                    }}
                  >
                    {migrating ? '迁移中…' : '确认迁移'}
                  </AlertDialogAction>
                </AlertDialogFooter>
              </AlertDialogContent>
            </AlertDialog>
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
            <Field label='服务器'>
              <NodeChip nodeId={vm.node_id} className='text-[11px]' />
            </Field>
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
            <Field label='服务器'>
              <NodeChip nodeId={vm.node_id} className='text-[11px]' />
            </Field>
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
            isActiveVmPointer(vm)
              ? '清空面板默认实例，不影响调度'
              : '写入 vms/active.json，面板默认接口指向当前实例'
          }
          onClick={() =>
            onAction(isActiveVmPointer(vm) ? '/deactivate' : '/activate')
          }
        >
          {isActiveVmPointer(vm) ? '取消活跃' : '设为活跃'}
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
            loading={busy('/collect-identity')}
            onClick={() => onAction('/collect-identity')}
          >
            采集特征
          </Button>
        )}
        {gpt ? null : (
          <>
            <Tooltip>
              <TooltipTrigger asChild>
                <span>
                  <Button
                    size='sm'
                    variant='outline'
                    disabled={!officialCc || remote}
                    loading={busy('/official-cc-bootstrap')}
                    onClick={() =>
                      onAction('/official-cc-bootstrap', {
                        force: true,
                        manual: true,
                      })
                    }
                  >
                    执行官方初装
                  </Button>
                </span>
              </TooltipTrigger>
              {remote ? (
                <TooltipContent>{REMOTE_UNSUPPORTED_TEXT}</TooltipContent>
              ) : !officialCc ? (
                <TooltipContent>
                  官方初装只支持完整 OAuth 凭证，当前实例为{' '}
                  {credTypeLabel(credType)}
                </TooltipContent>
              ) : null}
            </Tooltip>
            <Button
              size='sm'
              variant='outline'
              loading={busy('/reconcile-fingerprint')}
              onClick={() => onAction('/reconcile-fingerprint', {})}
            >
              对齐官方指纹
            </Button>
          </>
        )}
        <Tooltip>
          <TooltipTrigger asChild>
            <span>
              <Button
                size='sm'
                variant='outline'
                disabled={!canRefresh}
                loading={busy('/oauth/refresh')}
                onClick={() => onAction('/oauth/refresh', {})}
              >
                刷新凭证
              </Button>
            </span>
          </TooltipTrigger>
          {refreshBlocked ? (
            <TooltipContent>{refreshBlocked}</TooltipContent>
          ) : null}
        </Tooltip>
      </div>
      {gpt ? null : (
        <>
          <Separator />
          <div className='flex flex-wrap items-center gap-2'>
            <div className='space-y-1'>
              <Button
                size='sm'
                variant='outline'
                disabled={remote}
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
            <Button
              size='sm'
              variant='outline'
              loading={busy('/wrap-cli/repair')}
              onClick={() => setKernelOpen(true)}
            >
              重装 kernel
            </Button>
          </div>
        </>
      )}
      {gpt ? null : <VmShellCard vm={vm} onChanged={onRefresh} />}
      <Separator />
      <div className='flex flex-wrap gap-2'>
        <Button size='sm' variant='outline' onClick={onReset}>
          重置
        </Button>
        <Button size='sm' variant='destructive' onClick={onDelete}>
          删除此实例
        </Button>
      </div>
      <Dialog open={kernelOpen} onOpenChange={setKernelOpen}>
        <DialogContent>
          <KernelRepairChoices
            remote={remote}
            kernelMode={kernelMode}
            setKernelMode={setKernelMode}
            onCancel={() => setKernelOpen(false)}
            onConfirm={(mode) => {
              setKernelOpen(false)
              onAction('/wrap-cli/repair', { mode })
            }}
          />
        </DialogContent>
      </Dialog>
    </TabsContent>
  )
}
