import { useEffect, useRef, useState, type ReactNode } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import type { Vm } from '@/types/panel-vm'
import { Check, RefreshCw } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { credTypeOf } from '@/lib/cred-type'
import { importErrorMessage } from '@/lib/import-errors'
import { cn } from '@/lib/utils'
import { isCodexVm, isHostRuntimeVm, vmHasAccount } from '@/lib/vm-kind'
import { siwcTone } from '@/lib/vm-status'
import { Button } from '@/components/ui/button'
import { ChoiceTiles, Segmented } from '@/components/choice-tiles'
import { PlatformChip } from '@/components/platform-chip'
import { StatusMark } from '@/components/status-mark'
import { JumpBar } from '@/features/mobile/jump-bar'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { proxyLabel } from '@/features/proxies/proxy-sort'
import { routingQueryOptions } from '@/features/settings/queries'
import {
  CRAG_DEBIAN13_SLOT_NOTICE,
  isCragDebian13Kernel,
  kernelProfile,
} from '@/features/vm/create-options'
import {
  CreateVmForm,
  SpecSheet,
  draftSpecRows,
  machineLine,
  useCreateVmDraft,
  type SpecRow,
} from '@/features/vm/create-vm-form'
import {
  CredentialPanel,
  type CommitResult,
} from '@/features/vm/credential-panel'
import { runtimeTypeOf } from '@/features/vm/machine-spec'
import { NodeChip } from '@/features/vm/node-chip'
import {
  OfficialCcFacts,
  OfficialCcTrack,
  officialCcErrorHint,
  officialCcStepLabel,
} from '@/features/vm/official-cc-card'
import { officialCcBootstrapQueryOptions } from '@/features/vm/queries'
import { RuntimeChip } from '@/features/vm/runtime-chip'
import { verifyProxy } from './batch-proxy'
import { ImportProxyStep } from './import-proxy-step'

type Bootstrap = { scheduled?: boolean; reason?: string } | null
type Source = 'new' | 'existing'

const STEPS = [
  { n: 1, label: '槽位' },
  { n: 2, label: '出口' },
  { n: 3, label: '账号' },
  { n: 4, label: '上线' },
] as const

function canImportOauth(vm: Vm | null): boolean {
  if (!vm?.id) return false
  if (vm.can_import_credential != null) return !!vm.can_import_credential
  return !!(vm.proxy?.host || vm.proxy_id)
}

function bootstrapOk(bs: Bootstrap) {
  if (!bs) return false
  if (bs.scheduled) return true
  return bs.reason === 'already_initialized'
}

function bootstrapReason(bs: Bootstrap) {
  const reason = bs?.reason || 'unknown'
  const map: Record<string, string> = {
    disabled: '官方初装在路由配置中被关闭',
    already_running: '该槽已有初装任务在跑',
    credential_edit: '本次只改了凭证，未触发初装',
    credential_mode_unsupported:
      '此槽为 Setup Token / Console API Key 凭证，官方初装仅支持完整 OAuth',
    mock: '网关处于 mock 模式',
    'vmId required': '网关未收到槽位 ID',
  }
  return map[reason] || `原因：${reason}`
}

export function slotSpecRows(vm: Vm): SpecRow[] {
  const runtime = runtimeTypeOf(vm)
  const isHost = runtime === 'host'
  return [
    { label: '槽位', value: vm.name || vm.id },
    { label: '平台', value: <PlatformChip vm={vm} /> },
    {
      label: '形态',
      value: isHost
        ? '宿主机服务（无容器 / KVM）'
        : runtime === 'kvm'
          ? '虚拟机 (KVM)'
          : '容器 (Docker)',
    },
    ...(!isHost
      ? [
          {
            label: '系统',
            value: isCragDebian13Kernel(vm.kernel)
              ? `${kernelProfile(vm.kernel)?.name || vm.kernel}（占用 CRAG 槽位）`
              : kernelProfile(vm.kernel)?.name || vm.kernel || '—',
          },
          {
            label: '规格',
            value: vm.machine
              ? machineLine(
                  runtime,
                  vm.machine.memory,
                  vm.machine.vcpus,
                  vm.machine.disk_gb
                )
              : '—',
          },
        ]
      : []),
    { label: '放置', value: <NodeChip nodeId={vm.node_id} /> },
    {
      label: '出口',
      value: vm.proxy?.host ? (
        proxyLabel(vm.proxy)
      ) : (
        <span className='text-muted-foreground'>未绑定</span>
      ),
    },
    {
      label: '账号',
      value: vm.email || (
        <span className='text-muted-foreground'>
          {vmHasAccount(vm) ? '已导入' : '未导入'}
        </span>
      ),
    },
  ]
}

function Stepper({
  current,
  natural,
  captions,
  onGo,
  layout,
}: {
  current: number
  natural: number
  captions: Record<number, ReactNode>
  onGo: (n: number) => void
  layout: 'rail' | 'inline'
}) {
  return (
    <ol
      aria-label={`上线流程，共 ${STEPS.length} 步，当前第 ${current} 步`}
      className={
        layout === 'rail'
          ? 'relative space-y-0'
          : 'flex flex-wrap items-center gap-x-4 gap-y-1'
      }
    >
      {STEPS.map((s, i) => {
        const done = s.n < natural && s.n !== current
        const active = s.n === current
        const canGo = s.n < natural || (s.n === natural && current !== natural)
        const mark = (
          <span
            aria-hidden='true'
            className={cn(
              'relative z-10 inline-flex size-5 shrink-0 items-center justify-center rounded-full border text-[11px] font-semibold tabular-nums transition-colors duration-150',
              active &&
                'border-select-solid bg-select-solid text-select-solid-fg max-md:border-select-fg max-md:bg-select-fg',
              done && 'border-select-border bg-background text-select-fg',
              !active && !done && 'bg-background text-muted-foreground'
            )}
          >
            {done ? <Check className='size-3' strokeWidth={3} /> : s.n}
          </span>
        )
        const text = (
          <span className='min-w-0'>
            <span
              className={cn(
                'block text-sm leading-5',
                active
                  ? 'font-semibold text-foreground'
                  : 'text-muted-foreground',
                done && 'text-foreground'
              )}
            >
              {s.label}
            </span>
            {layout === 'rail' && captions[s.n] ? (
              <span className='block truncate text-xs text-muted-foreground'>
                {captions[s.n]}
              </span>
            ) : null}
            <span className='sr-only'>
              {done ? '（已完成）' : active ? '（当前步）' : '（未开始）'}
            </span>
          </span>
        )
        const body = (
          <>
            {mark}
            {text}
          </>
        )
        const cls = cn(
          'relative flex min-h-6 min-w-0 items-start gap-2.5 rounded-md text-left pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:size-full pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2',
          layout === 'rail' && 'w-full py-2',
          canGo && 'hover:[&>span:last-child>span:first-child]:text-foreground'
        )
        return (
          <li
            key={s.n}
            aria-current={active ? 'step' : undefined}
            className='relative'
          >
            {layout === 'rail' && i < STEPS.length - 1 ? (
              <span
                aria-hidden='true'
                className={cn(
                  'absolute top-7 bottom-0 left-[9.5px] w-px',
                  s.n < natural ? 'bg-select-border/70' : 'bg-border'
                )}
              />
            ) : null}
            {canGo ? (
              <button type='button' className={cls} onClick={() => onGo(s.n)}>
                {body}
              </button>
            ) : (
              <span className={cls}>{body}</span>
            )}
          </li>
        )
      })}
    </ol>
  )
}

function Step({
  n,
  title,
  lead,
  step,
  done,
  children,
}: {
  n: number
  title: string
  lead?: ReactNode
  step: number
  done: boolean
  children?: ReactNode
}) {
  const cur = step === n
  return (
    <section
      aria-labelledby={`onboard-step-${n}`}
      className='border-t py-6 first:border-t-0 first:pt-0 last:pb-0'
    >
      <div className='mb-1 flex items-center gap-2.5'>
        <span
          aria-hidden='true'
          className={cn(
            'inline-flex size-5 shrink-0 items-center justify-center rounded-full border text-[11px] font-semibold tabular-nums',
            cur &&
              'border-select-solid bg-select-solid text-select-solid-fg max-md:border-select-fg max-md:bg-select-fg',
            done && !cur && 'border-select-border text-select-fg',
            !cur && !done && 'text-muted-foreground'
          )}
        >
          {done && !cur ? <Check className='size-3' strokeWidth={3} /> : n}
        </span>
        <h2
          id={`onboard-step-${n}`}
          className={cn(
            'text-base',
            cur || done
              ? 'font-semibold text-foreground'
              : 'font-medium text-muted-foreground'
          )}
        >
          {title}
        </h2>
      </div>
      {lead ? (
        <p className='mb-4 ml-[30px] max-w-[60ch] text-xs leading-relaxed text-muted-foreground'>
          {lead}
        </p>
      ) : null}
      {children ? <div className='sm:ml-[30px]'>{children}</div> : null}
    </section>
  )
}

function SlotReceipt({ vm, onChange }: { vm: Vm; onChange?: () => void }) {
  return (
    <div className='flex flex-wrap items-center gap-x-2.5 gap-y-1.5 rounded-lg border px-3 py-2.5'>
      <span className='text-sm font-semibold'>{vm.name || vm.id}</span>
      <PlatformChip vm={vm} />
      <RuntimeChip vm={vm} />
      <NodeChip nodeId={vm.node_id} />
      {!isHostRuntimeVm(vm) && vm.kernel ? (
        <span className='text-xs text-muted-foreground'>
          {kernelProfile(vm.kernel)?.name || vm.kernel}
        </span>
      ) : null}
      {!isHostRuntimeVm(vm) && isCragDebian13Kernel(vm.kernel) ? (
        <span
          className='text-xs text-[color:var(--status-caution)]'
          title={CRAG_DEBIAN13_SLOT_NOTICE}
        >
          使用会占用 CRAG 槽位
        </span>
      ) : null}
      {onChange ? (
        <Button
          size='sm'
          variant='ghost'
          className='ms-auto px-2 text-xs'
          onClick={onChange}
        >
          <RefreshCw className='size-3.5' aria-hidden='true' />
          更换槽位
        </Button>
      ) : null}
    </div>
  )
}

export function OnboardFlow() {
  const dash = useQuery(dashboardQueryOptions())
  const routing = useQuery(routingQueryOptions())
  const qc = useQueryClient()

  const [source, setSource] = useState<Source>('new')
  const [vmId, setVmId] = useState('')
  const [pinnedId, setPinnedId] = useState('')
  const [loginProxy, setLoginProxy] = useState<string>()
  const [backTo, setBackTo] = useState<number | null>(null)
  const [pendingBootstrap, setPendingBootstrap] = useState('')
  const bootSeen = useRef('')

  const draft = useCreateVmDraft({
    pinnedAfter: 'idle',
    onCreated: (id) => {
      setVmId(id)
      setBackTo(null)
    },
  })

  const vms: Vm[] = dash.data?.vms || []
  const empty = vms.filter((v) => !vmHasAccount(v))
  const pinned = pinnedId ? vms.find((v) => v.id === pinnedId) || null : null
  const current = pinned || vms.find((v) => v.id === vmId) || null
  const activeId = pinned ? pinnedId : current ? vmId : ''
  const hasProxy = canImportOauth(current)

  const natural = pinned
    ? 4
    : !current
      ? 1
      : !hasProxy
        ? 2
        : vmHasAccount(current)
          ? 4
          : 3
  const step = backTo != null && backTo < natural ? backTo : natural

  useEffect(() => {
    if (backTo != null && natural <= backTo) setBackTo(null)
  }, [natural, backTo])

  const stillEmpty =
    !!vmId && vms.some((v) => v.id === vmId && !vmHasAccount(v))
  useEffect(() => {
    if (pinnedId) return
    if (vmId && !stillEmpty) setVmId('')
  }, [pinnedId, vmId, stillEmpty])

  const boot = useQuery(
    officialCcBootstrapQueryOptions(
      activeId,
      !!activeId && !!current?.has_token && !isCodexVm(current)
    )
  )
  const bootStatus = boot.data?.status || null
  const bootDone = bootStatus?.status === 'ok'

  useEffect(() => {
    const st = bootStatus?.status
    if (!st || st === 'running') {
      if (st === 'running') bootSeen.current = 'running'
      return
    }
    if (bootSeen.current !== 'running') return
    bootSeen.current = st
    if (st === 'ok') {
      toast.success(
        '官方初装完成' +
          (bootStatus?.account_tier ? ` · ${bootStatus.account_tier}` : '') +
          (bootStatus?.telemetry_official ? ' · 遥测已对齐' : '')
      )
    } else if (st === 'error') {
      const hint = officialCcErrorHint(bootStatus?.error)
      toast.error(
        (bootStatus?.error || '官方初装失败') + (hint ? `。${hint}` : '')
      )
    }
  }, [bootStatus])

  const bootstrap = useMutation({
    mutationFn: (target: string) =>
      api<Bootstrap>(
        `/api/panel/vms/${encodeURIComponent(target)}/official-cc-bootstrap`,
        { method: 'POST', body: JSON.stringify({ force: true, manual: true }) }
      ),
    onSuccess: async (data) => {
      if (bootstrapOk(data)) {
        setPendingBootstrap('')
        toast.success('已重新触发官方初装')
      } else {
        toast.error(`官方初装仍未启动。${bootstrapReason(data)}`)
      }
      await qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey })
      await boot.refetch()
    },
    onError: (error: Error) => toast.error(importErrorMessage(error)),
  })

  const start = useMutation({
    mutationFn: async (target: string) => {
      const result = await api<{ allocated_proxy?: { id?: string } }>(
        `/api/panel/vms/${encodeURIComponent(target)}/start`,
        {
          method: 'POST',
          body: loginProxy
            ? JSON.stringify({ expected_proxy_id: loginProxy })
            : undefined,
        }
      )
      if (loginProxy) verifyProxy(loginProxy, result.allocated_proxy?.id)
    },
    onSuccess: async () => {
      toast.success('已开机')
      await qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey })
    },
    onError: (error: Error) => toast.error(importErrorMessage(error)),
  })

  async function afterCommit(data: CommitResult, target: string, ok: string) {
    const vm = vms.find((item) => item.id === target) || current
    setBackTo(null)
    setPinnedId(target)
    if (isCodexVm(vm ?? undefined)) {
      setLoginProxy(vm?.proxy_id || vm?.proxy?.id)
      setPendingBootstrap('')
      toast.success(ok)
      await qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey })
      return
    }
    const bs = data?.official_cc_bootstrap ?? null
    if (bootstrapOk(bs)) {
      setPendingBootstrap('')
      toast.success(ok)
    } else if (bs?.reason === 'credential_mode_unsupported') {
      setPendingBootstrap('')
      toast.success(`${ok}。${bootstrapReason(bs)}`)
    } else {
      setPendingBootstrap(target)
      toast.warning(`${ok}，但官方初装未启动。${bootstrapReason(bs)}`)
    }
    await qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey })
    await qc.invalidateQueries({
      queryKey: officialCcBootstrapQueryOptions(target).queryKey,
    })
  }

  function restart() {
    setPinnedId('')
    setLoginProxy(undefined)
    setVmId('')
    setBackTo(null)
    setPendingBootstrap('')
    bootSeen.current = ''
  }

  function finishWithoutImport() {
    toast.success('槽已就绪，可稍后导入账号')
    restart()
  }

  function stepBack(n: number) {
    if (pinnedId) {
      restart()
      return
    }
    if (n <= 1) {
      setVmId('')
      setBackTo(null)
      return
    }
    setBackTo(n === natural ? null : n)
  }

  const credType = credTypeOf(current ?? undefined)
  const autoOff =
    (routing.data?.official_cc as { enabled?: boolean } | undefined)
      ?.enabled === false
  const running = pinned?.status === 'running'

  const bootTone = bootDone
    ? { key: 'bootstrap', text: '初装完成', cls: 'ok' }
    : bootStatus?.status === 'error'
      ? { key: 'bootstrap', text: '初装失败', cls: 'bad' }
      : { key: 'bootstrap', text: '初装进行中', cls: 'warn' }

  const captions: Record<number, ReactNode> = {
    1: current
      ? current.name || current.id
      : source === 'new'
        ? '新建一台'
        : '从空槽里选',
    2: current ? (hasProxy ? '已绑出口' : '待绑定') : null,
    3: pinned || vmHasAccount(current) ? current?.email || '已导入' : null,
    4: pinned
      ? isCodexVm(pinned) || credType !== 'oauth'
        ? running
          ? '运行中'
          : '待开机'
        : bootTone.text
      : null,
  }

  const sheetRows = current
    ? slotSpecRows(current)
    : source === 'new'
      ? draftSpecRows(draft)
      : null

  return (
    <div className='grid items-start gap-x-10 gap-y-6 lg:grid-cols-[minmax(0,1fr)_17rem]'>
      <div className='min-w-0'>
        <div className='mb-6 lg:hidden'>
          <Stepper
            layout='inline'
            current={step}
            natural={natural}
            captions={captions}
            onGo={stepBack}
          />
        </div>

        <Step
          n={1}
          step={step}
          done={!!current}
          title='槽位'
          lead={
            current
              ? undefined
              : source === 'new'
                ? '新建一台空槽：定平台与运行形态（GPT 默认宿主机服务，无需容器 / KVM）。账号在后面两步再接。'
                : '只列出还没有账号的槽。'
          }
        >
          {current ? (
            <SlotReceipt
              vm={current}
              onChange={pinned ? undefined : () => stepBack(1)}
            />
          ) : (
            <div className='space-y-5'>
              <Segmented
                label='槽位来源'
                value={source}
                onChange={setSource}
                options={[
                  { value: 'new', label: '新建' },
                  {
                    value: 'existing',
                    label: (
                      <span className='inline-flex items-center gap-1.5'>
                        已有空槽
                        <span className='text-xs text-muted-foreground tabular-nums'>
                          {empty.length}
                        </span>
                      </span>
                    ),
                  },
                ]}
              />
              {source === 'new' ? (
                <>
                  <JumpBar
                    items={[
                      { id: 'jump-slot-platform', label: '平台' },
                      ...(draft.platform === 'anthropic' ||
                      draft.runtimeType !== 'host'
                        ? [
                            { id: 'jump-slot-os', label: '系统' },
                            { id: 'jump-slot-size', label: '规格' },
                          ]
                        : []),
                      { id: 'jump-slot-env', label: '环境' },
                      { id: 'jump-slot-name', label: '名称和创建' },
                    ]}
                  />
                  <CreateVmForm draft={draft} variant='flow' />
                </>
              ) : empty.length ? (
                <ChoiceTiles
                  label='待导入的空槽'
                  layout='list'
                  value={vmId}
                  onChange={(id) => {
                    setVmId(id)
                    setBackTo(null)
                  }}
                  choices={empty.map((vm) => ({
                    value: vm.id,
                    title: (
                      <span className='inline-flex items-center gap-2'>
                        <span>{vm.name || vm.id}</span>
                        <PlatformChip vm={vm} />
                        <RuntimeChip vm={vm} />
                        <NodeChip nodeId={vm.node_id} />
                      </span>
                    ),
                    detail: [
                      isHostRuntimeVm(vm)
                        ? '宿主机服务（无容器 / KVM）'
                        : kernelProfile(vm.kernel)?.name || vm.kernel,
                      !isHostRuntimeVm(vm) && isCragDebian13Kernel(vm.kernel)
                        ? '使用会占用 CRAG 槽位'
                        : null,
                      !isHostRuntimeVm(vm) && vm.machine
                        ? machineLine(
                            runtimeTypeOf(vm),
                            vm.machine.memory,
                            vm.machine.vcpus,
                            vm.machine.disk_gb
                          )
                        : null,
                      canImportOauth(vm) ? '已绑出口' : '未绑出口',
                    ]
                      .filter(Boolean)
                      .join(' · '),
                  }))}
                />
              ) : (
                <div className='rounded-lg border border-dashed px-4 py-6 text-center'>
                  <p className='text-sm'>没有空槽</p>
                  <p className='mt-1 text-xs text-muted-foreground'>
                    每台槽都已有账号。新建一台，或在虚拟机页卸下某台的凭证。
                  </p>
                  <Button
                    size='sm'
                    variant='outline'
                    className='mt-3'
                    onClick={() => setSource('new')}
                  >
                    新建一台
                  </Button>
                </div>
              )}
            </div>
          )}
        </Step>

        <Step
          n={2}
          step={step}
          done={!!current && hasProxy}
          title='出口'
          lead={
            !current
              ? '槽位就绪后绑一条 SOCKS5，换票与转发都走它。'
              : hasProxy
                ? '已绑到本槽。改选或粘贴新行会盖掉这条。'
                : '转发必须走槽上的出口。选一条现成的，或粘贴一行新的。'
          }
        >
          {current && !pinned ? (
            <ImportProxyStep
              vmId={current.id}
              nodeId={current.node_id}
              platform={isCodexVm(current) ? 'codex' : 'claude'}
            />
          ) : null}
        </Step>

        <Step
          n={3}
          step={step}
          done={!!pinned || vmHasAccount(current)}
          title={current && isCodexVm(current) ? '导入 GPT 账号' : '账号'}
          lead={
            !current || !hasProxy
              ? '出口绑好后在这里换票：Cookie、授权链接或官方 Claude Code。'
              : isCodexVm(current)
                ? 'Codex OAuth、账号文件（auth.json），或用 ChatGPT 登录（SIWC）。不要用 Setup Token / Console Key。'
                : 'Cookie、授权链接或官方 Claude Code，都经刚绑的出口。成功后留在本页看初装。'
          }
        >
          {current && hasProxy && !pinned ? (
            <div className='space-y-3'>
              <CredentialPanel
                vm={current}
                onCommitted={(data, target, what) =>
                  void afterCommit(data, target, what)
                }
              />
              <Button size='sm' variant='ghost' onClick={finishWithoutImport}>
                先到这里，稍后导入账号
              </Button>
            </div>
          ) : null}
        </Step>

        <Step
          n={4}
          step={step}
          done={false}
          title='上线'
          lead={
            pinned
              ? undefined
              : '账号写入后：Claude OAuth 槽自动跑官方初装，完成即可调度。'
          }
        >
          {pinned ? (
            <div className='space-y-4'>
              <div className='flex flex-wrap items-center gap-3 rounded-lg border px-3 py-2.5'>
                <StatusMark
                  variant='pill'
                  tone={
                    running
                      ? { key: 'run', text: '运行中', cls: 'ok' }
                      : { key: 'run', text: '未开机', cls: 'none' }
                  }
                />
                <span className='min-w-0 text-sm break-all'>
                  {pinned.email ||
                    (isCodexVm(pinned) ? 'GPT OAuth 已写入' : '凭证已写入')}
                </span>
                <div className='ms-auto flex items-center gap-2'>
                  {!running ? (
                    <Button
                      size='sm'
                      variant='outline'
                      onClick={() => start.mutate(pinned.id)}
                      disabled={start.isPending}
                      loading={start.isPending}
                    >
                      开机
                    </Button>
                  ) : null}
                </div>
              </div>

              {pinned.siwc ? (
                <p className='text-xs text-muted-foreground'>
                  {siwcTone(pinned)?.text}
                </p>
              ) : isCodexVm(pinned) ? (
                <p className='text-xs text-muted-foreground'>
                  {isHostRuntimeVm(pinned)
                    ? 'GPT 宿主机服务槽无需容器 / KVM，也不跑 Claude 官方初装。'
                    : 'GPT 槽不跑 Claude 官方初装。'}
                </p>
              ) : credType === 'oauth' ? (
                <div className='space-y-2 rounded-lg border p-3'>
                  {autoOff ? (
                    <p className='text-xs text-muted-foreground'>
                      设置里关闭了换票后自动初装，可在下面手动执行。
                    </p>
                  ) : null}
                  <div className='flex items-center gap-2'>
                    <StatusMark tone={bootTone} variant='pill' />
                    {bootStatus?.step ? (
                      <span className='text-xs text-muted-foreground'>
                        {officialCcStepLabel(bootStatus.step)}
                      </span>
                    ) : null}
                  </div>
                  <OfficialCcTrack cc={bootStatus} />
                  <OfficialCcFacts cc={bootStatus} />
                  {bootStatus?.error ? (
                    <div className='space-y-1 text-xs'>
                      <p className='text-[color:var(--status-bad)]'>
                        {bootStatus.error}
                      </p>
                      {officialCcErrorHint(bootStatus.error) ? (
                        <p className='text-muted-foreground'>
                          {officialCcErrorHint(bootStatus.error)}
                        </p>
                      ) : null}
                    </div>
                  ) : null}
                  {pendingBootstrap || bootStatus?.status === 'error' ? (
                    <Button
                      size='sm'
                      variant='outline'
                      onClick={() =>
                        bootstrap.mutate(pendingBootstrap || pinnedId)
                      }
                      disabled={bootstrap.isPending}
                      loading={bootstrap.isPending}
                    >
                      重试官方初装
                    </Button>
                  ) : null}
                  {boot.error ? (
                    <p className='text-xs text-[color:var(--status-bad)]'>
                      {importErrorMessage(boot.error)}
                    </p>
                  ) : null}
                </div>
              ) : (
                <p className='text-xs text-muted-foreground'>
                  {credType === 'apikey'
                    ? 'Console Key 不跑官方初装。'
                    : 'Setup Token 不跑官方初装。'}
                </p>
              )}

              <div className='flex flex-wrap items-center gap-2 border-t pt-4'>
                <Button size='sm' onClick={restart}>
                  再上线一台
                </Button>
                <Button size='sm' variant='ghost' asChild>
                  <Link to='/vm/$id' params={{ id: pinned.id }}>
                    打开槽位详情
                  </Link>
                </Button>
              </div>
            </div>
          ) : null}
        </Step>
      </div>

      <aside
        aria-label='进度与规格'
        className='sticky top-20 hidden space-y-6 lg:block'
      >
        <Stepper
          layout='rail'
          current={step}
          natural={natural}
          captions={captions}
          onGo={stepBack}
        />
        {sheetRows ? (
          <div className='space-y-3 border-t pt-5'>
            <h2 className='text-xs font-medium text-muted-foreground'>
              {current ? '这台槽' : '将要创建'}
            </h2>
            <SpecSheet rows={sheetRows} />
          </div>
        ) : null}
      </aside>
    </div>
  )
}
