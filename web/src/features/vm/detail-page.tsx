import { lazy, Suspense, useEffect, useMemo, useState } from 'react'
import {
  useMutation,
  useMutationState,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import { Link, useNavigate, useParams } from '@tanstack/react-router'
import type {
  Vm,
  VmKernelSnapshot,
  VmProxySnap,
  VmSeedSettings,
} from '@/types/panel-vm'
import { toast } from 'sonner'
import { api, isApiError } from '@/lib/api'
import {
  canRefreshCredential,
  credTypeOf,
  supportsOfficialCc,
} from '@/lib/cred-type'
import {
  concInfo,
  fableCap,
  rpmInfo,
  vmCost,
  weeklySplitInfo,
} from '@/lib/fable-status'
import { consumeSubmitEnter } from '@/lib/submit-enter'
import { isCodexVm, slotCodeOf, slotDisplayTitle } from '@/lib/vm-kind'
import {
  accountStatus,
  claudeTier,
  poolStatus,
  restrictionCopy,
  vmRunning,
} from '@/lib/vm-status'
import { cacheHitPct } from '@/lib/vm-usage'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { ChoiceTiles } from '@/components/choice-tiles'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { PageHeader } from '@/components/page-header'
import { PlatformChip, SlotIdentity } from '@/components/platform-chip'
import { QueryGate } from '@/components/query-gate'
import { StatusMark } from '@/components/status-mark'
import { dashboardQueryOptions } from '@/features/overview/queries'
import {
  buildNodePoolsIndex,
  NodePoolBadges,
} from '@/features/pools/node-pool-badges'
import { schedulerPoolsQueryOptions } from '@/features/pools/queries'
import { proxiesForVmBind } from '@/features/proxies/proxy-sort'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import {
  planDeleteActiveVm,
  type DeleteActiveVmPlan,
} from '@/features/vm/active-vm'
import { ActiveVmBadge } from '@/features/vm/active-vm-badge'
import { AutoStopBadge } from '@/features/vm/auto-stop-badge'
import {
  DeleteActiveVmHint,
  NodeGoneDeleteOption,
} from '@/features/vm/delete-active-hint'
import {
  completeVmDeletion,
  useNodeGone,
  vmDeletePath,
  type VmDeleteResult,
} from '@/features/vm/delete-vm'
import { VmOpsTab } from '@/features/vm/detail-ops-tab'
import { VmOverviewTab } from '@/features/vm/detail-overview-tab'
import { VmProxyTab } from '@/features/vm/detail-proxy-tab'
import { VmDetailSkeleton } from '@/features/vm/detail-skeleton'
import { bootOutcome, vmTodayCounts } from '@/features/vm/detail-today'
import { NodeChip } from '@/features/vm/node-chip'
import { OpenAiDegradationBadge } from '@/features/vm/openai-degradation-badge'
import { probeOutcome, type ProbeCheck } from '@/features/vm/probe-status'
import {
  vmQueryOptions,
  vmSeedQueryOptions,
  vmSeedUploadLogQueryOptions,
  vmsListQueryOptions,
} from '@/features/vm/queries'
import { RuntimeChip } from '@/features/vm/runtime-chip'
import {
  SchedulableSwitch,
  vmSchedulableProps,
} from '@/features/vm/schedulable-switch'
import { seedSaveState } from '@/features/vm/seed-settings'
import { usePoolSeatStream } from '@/features/vm/use-pool-seat-stream'
import { useVmTestChat } from '@/features/vm/use-vm-test-chat'
import { VmDesktopCard } from '@/features/vm/vm-desktop-card'
import { VmNameField } from '@/features/vm/vm-name-field'
import {
  pickBindTarget,
  useVmPerms,
  visibleTab,
  vmDetailTabs,
} from '@/features/vm/vm-perms'
import { readListPlatform } from '@/features/vm/vm-platform'
import { VmWriteGuard } from '@/features/vm/vm-write-guard'
import {
  markListViewReturnOnNavigate,
  trackDetailEntry,
} from './list-view-state'
import { resetNotice } from './reset-start-copy'

function postVm<T = unknown>(id: string, path: string, body?: unknown) {
  return api<T>(`/api/panel/vms/${encodeURIComponent(id)}${path}`, {
    method: 'POST',
    body: body === undefined ? undefined : JSON.stringify(body),
  })
}

type VmJob = {
  key: string
  run: () => Promise<unknown>
  done?: (data: unknown) => void
}

/** 页签留在外层：切槽位时主体按 id 重挂清掉上一个槽的输入，但停在同一页签。 */
export function VmDetailPage() {
  const { id } = useParams({ from: '/_authenticated/vm/$id' })
  const [tab, setTab] = useState('overview')
  // 「列表」算不算回来，看这串详情页是不是从槽位列表点进来的：进到详情页时看一次；
  // 本页不重挂，之后 id 变了都是详情页里切换节点，把「从列表来的」带到新的条目上。
  useEffect(() => trackDetailEntry(true), [])
  useEffect(() => trackDetailEntry(false), [id])
  return <VmDetailBody key={id} id={id} tab={tab} onTabChange={setTab} />
}

const SeedPolicyCard = lazy(() =>
  import('./seed-policy-card').then((m) => ({ default: m.SeedPolicyCard }))
)
const VmTestTab = lazy(() =>
  import('./detail-test-tab').then((m) => ({ default: m.VmTestTab }))
)
const VmTestSchedule = lazy(() =>
  import('./vm-test-schedule').then((m) => ({ default: m.VmTestSchedule }))
)
const VmAccountTab = lazy(() =>
  import('./detail-account-tab').then((m) => ({ default: m.VmAccountTab }))
)

const SEED_TAB_POLL_MS = 4_000

export function VmDetailBody({
  id,
  tab: wantedTab,
  onTabChange,
}: {
  id: string
  tab: string
  onTabChange: (tab: string) => void
}) {
  const navigate = useNavigate()
  // 第一次进入账号页签后保持挂载，切换到桌面登录时保留授权链接和输入。
  const [accountOpened, setAccountOpened] = useState(wantedTab === 'account')
  const [seedDebug, setSeedDebug] = useState(false)
  const qc = useQueryClient()
  const perms = useVmPerms()
  const slots = useQuery({
    ...vmsListQueryOptions(),
    enabled: perms.known,
  })
  const proxies = useQuery({ ...proxiesQueryOptions(), enabled: perms.admin })
  const schedulerPools = useQuery({
    ...schedulerPoolsQueryOptions(),
    enabled: perms.admin,
    retry: false,
  })
  const detail = useQuery({
    ...vmQueryOptions(id),
    refetchInterval: wantedTab === 'seed' ? SEED_TAB_POLL_MS : false,
  })
  const seed = useQuery({
    ...vmSeedQueryOptions(id),
    enabled: perms.admin && wantedTab === 'seed',
    refetchInterval: wantedTab === 'seed' ? SEED_TAB_POLL_MS : false,
  })
  const cragTelemetry =
    detail.data?.kernel?.telemetry?.state === 'launch_policy' ||
    detail.data?.vm?.resolved_dataplane === 'crag'
  const seedUploadLog = useQuery({
    ...vmSeedUploadLogQueryOptions(id),
    enabled: perms.admin && wantedTab === 'seed' && seedDebug,
    refetchInterval:
      seedDebug && wantedTab === 'seed' ? SEED_TAB_POLL_MS : false,
  })
  usePoolSeatStream()

  const desktopSupported =
    detail.data?.desktop_supported ??
    (!!detail.data?.vm && !isCodexVm(detail.data.vm))
  const tabs = vmDetailTabs(perms).filter(
    (t) => t !== 'desktop' || desktopSupported
  )
  const tab = visibleTab(wantedTab, tabs)

  const [bindId, setBindId] = useState('')
  const [confirmDel, setConfirmDel] = useState(false)
  const [deleteInput, setDeleteInput] = useState('')
  const [forceDel, setForceDel] = useState(false)
  const [confirmReset, setConfirmReset] = useState(false)
  const [resetMode, setResetMode] = useState<'keep' | 'traits'>('keep')
  const [resetInput, setResetInput] = useState('')
  const data = detail.data || {}
  const slotList: Vm[] = slots.data?.items || []
  const listVm = slotList.find((v) => v.id === id)
  const detailVm = data.vm as Vm | undefined
  const rawVm = useMemo(
    () => (detailVm || listVm || { id }) as Vm,
    [detailVm, listVm, id]
  )
  const nodePools = useMemo(
    () =>
      buildNodePoolsIndex(perms.admin ? schedulerPools.data : undefined).get(
        id
      ),
    [perms.admin, schedulerPools.data, id]
  )
  const vm = useMemo(
    () => (nodePools?.length ? { ...rawVm, pools: nodePools } : rawVm),
    [rawVm, nodePools]
  )
  const kernel = (data.kernel as VmKernelSnapshot | undefined) || null
  const acc = (data.account as Record<string, unknown> | undefined) || {}
  const proxy = ((data.proxy as VmProxySnap | undefined) ||
    vm.proxy ||
    {}) as VmProxySnap
  const seedSlot = useMemo(() => {
    const locale =
      typeof vm.locale === 'string'
        ? vm.locale
        : vm.locale === null
          ? null
          : undefined
    return {
      timezone: vm.timezone,
      timezone_source: vm.timezone_source,
      locale,
    }
  }, [vm.timezone, vm.timezone_source, vm.locale])
  const test = useVmTestChat(vm, tab === 'test')
  const refreshAll = async () => {
    await Promise.all([
      qc.invalidateQueries({ queryKey: vmQueryOptions(id).queryKey }),
      qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: proxiesQueryOptions().queryKey }),
    ])
  }
  // 每个按钮按自己的 key 记进行中，可同时跑多个而互不覆盖。
  const jobKey = ['panel', 'vm-detail-job', id] as const
  const job = useMutation({
    meta: { vmWrite: true },
    mutationKey: jobKey,
    mutationFn: (j: VmJob) => j.run(),
    onSuccess: async (data, j) => {
      j.done?.(data)
      await refreshAll()
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const pendingKeys = useMutationState({
    filters: { mutationKey: jobKey, status: 'pending' },
    select: (m) => (m.state.variables as VmJob | undefined)?.key ?? '',
  })
  const busy = (key: string) => pendingKeys.includes(key)
  const runJob = (j: VmJob): Promise<boolean> => {
    if (busy(j.key)) return Promise.resolve(false)
    return job.mutateAsync(j).then(
      () => true,
      () => false
    )
  }
  const act = (path: string, body?: unknown) =>
    runJob({
      key: path,
      run: () => postVm(id, path, body),
      done: (data) => {
        if (path === '/probe') {
          const probe = data as ProbeCheck
          if (probe.ok === true) toast.success(probeOutcome(probe))
          else toast.error(probeOutcome({ ...probe, ok: false }))
        } else if (path === '/start') {
          const boot = bootOutcome(data)
          if (boot.ok) toast.success(boot.message)
          else toast.warning(boot.message)
        } else if (path === '/stop') {
          toast.success('已关机，调度已关闭')
        } else if (path === '/deactivate') {
          toast.success('已取消活跃')
        } else if (path === '/activate') {
          toast.success('已设为活跃槽')
        } else {
          toast.success('已执行 ' + path)
        }
      },
    })
  const saveTimezone = useMutation({
    meta: { vmWrite: true },
    mutationFn: (body: Record<string, unknown>) =>
      api(`/api/panel/vms/${encodeURIComponent(id)}`, {
        method: 'PATCH',
        body: JSON.stringify(body),
      }),
    onSuccess: async (saved, body) => {
      const sync = (
        saved as { timezone_sync?: { kernel_hot?: boolean } } | undefined
      )?.timezone_sync
      const hot = sync?.kernel_hot ? ' · 已热更新 kernel.json' : ''
      toast.success(
        (body.timezone_follow_proxy ? '已跟随代理时区' : '已保存时区') + hot
      )
      await refreshAll()
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const saveName = useMutation({
    meta: { vmWrite: true },
    mutationFn: (name: string) =>
      api(`/api/panel/vms/${encodeURIComponent(id)}`, {
        method: 'PATCH',
        body: JSON.stringify({ name }),
      }),
    onSuccess: async () => {
      toast.success('已保存名称')
      await refreshAll()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const saveSeed = useMutation({
    meta: { vmWrite: true },
    mutationFn: (body: Record<string, unknown>) =>
      api<VmSeedSettings>(
        `/api/panel/vms/${encodeURIComponent(id)}/seed-settings`,
        {
          method: 'PUT',
          body: JSON.stringify(body),
        }
      ),
    onSuccess: async (result) => {
      const state = seedSaveState(result)
      if (state === 'applied') toast.success('播种已发布，VM 已确认生效')
      else if (state === 'published')
        toast.info('播种文件已发布，等待 VM 启动或确认')
      else if (state === 'unsupported')
        toast.warning('播种已保存；此环境不支持 VM 原生遥测')
      else toast.warning('策略已保存，原生生效状态尚未确认')
      await refreshAll()
      await qc.invalidateQueries({
        queryKey: ['panel', 'vm', id, 'seed'],
      })
      await qc.invalidateQueries({
        queryKey: ['panel', 'vm', id, 'seed-upload-log'],
      })
    },
    onError: async (error: Error) => {
      const state = seedSaveState(isApiError(error) ? error.data : null)
      if (state !== 'unknown')
        toast.warning(`策略已保存，发布或原生确认未完成：${error.message}`)
      else toast.error(`播种失败：${error.message}`)
      await refreshAll()
      await qc.invalidateQueries({ queryKey: ['panel', 'vm', id, 'seed'] })
    },
  })
  const deletePlan: DeleteActiveVmPlan = planDeleteActiveVm(vm, slotList)
  const nodeGone = useNodeGone(confirmDel ? vm : null)
  const remove = useMutation({
    meta: { vmWrite: true },
    mutationFn: async (force: boolean) => {
      if (deletePlan.kind === 'switch') {
        await api(
          `/api/panel/vms/${encodeURIComponent(deletePlan.replacement.id)}/activate`,
          { method: 'POST' }
        )
      }
      return api<VmDeleteResult>(vmDeletePath(id, force), {
        method: 'DELETE',
      })
    },
    onSuccess: async (data) => {
      setConfirmDel(false)
      setDeleteInput('')
      setForceDel(false)
      await completeVmDeletion(
        qc,
        data,
        deletePlan.kind === 'switch'
          ? `已切换活跃到 ${deletePlan.replacement.id} 并删除 ${id}`
          : '已删除'
      )
      navigate({
        to: '/vm',
        search: { platform: readListPlatform() },
        // 此时删除请求还没收尾，不能被自己的离开拦截挡住。
        ignoreBlocker: true,
      })
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const resetVm = useMutation({
    meta: { vmWrite: true },
    mutationFn: (mode: 'keep' | 'traits') => postVm(id, '/reset', { mode }),
    onSuccess: async (data, mode) => {
      const notice = resetNotice(mode, id, data)
      toast[notice.level](notice.message)
      setConfirmReset(false)
      setResetInput('')
      await refreshAll()
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const pool = proxies.data?.proxies || []
  const boundId = String(proxy.id || vm.proxy_id || '')
  // 本地代理固定第一。已绑到本槽的留在下拉里，否则正在用它时列表里没有。
  const free = proxiesForVmBind(pool, id, 5, vm.node_id ?? null)
  const bindTarget = pickBindTarget(bindId, free)
  const tierKey = claudeTier(vm).key
  const now = useNow()
  const cost = vmCost(vm)
  const split = weeklySplitInfo(
    (acc.weekly_split ? acc : vm) as Record<string, unknown>
  )
  const conc = concInfo(vm, undefined, fableCap(undefined))
  const rpm = rpmInfo(vm, acc)
  const todayReadCache = Number(
    acc.today_cache_read_tokens ?? vm.today_cache_read_tokens ?? 0
  )
  const todayWriteCache = Number(
    acc.today_cache_creation_tokens ?? vm.today_cache_creation_tokens ?? 0
  )
  const todayInput = Number(
    acc.today_input_tokens ??
      vm.today_input_tokens ??
      acc.tokens_in ??
      vm.tokens_in ??
      0
  )
  const todayHit = cacheHitPct(todayInput, todayReadCache, todayWriteCache)
  const today = vmTodayCounts(vm, data.billing)
  const credType = credTypeOf(vm)
  const officialCc = supportsOfficialCc(vm)
  const canRefresh = canRefreshCredential(vm)
  // gateway 的 credential_mode_unsupported 在「手动初装」与「刷新凭证」下
  // 语义不同，这里按各自来源给文案，提前禁用而不是等 400。
  const refreshBlocked =
    credType === 'apikey'
      ? 'Console API Key 不能刷新'
      : credType === 'setup-token' && !vm.has_refresh
        ? '官方 Setup Token（无 refresh）不能刷新'
        : ''

  const submitDelete = () =>
    !remove.isPending &&
    deletePlan.kind !== 'blocked' &&
    deleteInput.trim() === id &&
    remove.mutate(forceDel && !!nodeGone)
  const submitReset = () =>
    !resetVm.isPending && resetInput.trim() === id && resetVm.mutate(resetMode)

  return (
    <PageHeader title={slotDisplayTitle(vm)} fluid>
      <VmWriteGuard />
      <QueryGate
        loading={detail.isLoading && !listVm}
        error={detail.error}
        skeleton={<VmDetailSkeleton />}
      >
        <div className='mb-4 flex min-w-0 flex-wrap items-center gap-2'>
          <Button variant='ghost' size='sm' asChild>
            <Link
              to='/vm'
              search={{ platform: readListPlatform() }}
              onClick={markListViewReturnOnNavigate}
            >
              列表
            </Link>
          </Button>
          {slotList.length > 1 ? (
            <Select
              value={id}
              onValueChange={(next) =>
                navigate({ to: '/vm/$id', params: { id: next } })
              }
            >
              <SelectTrigger
                className='h-8 w-full min-w-0 sm:w-[220px]'
                aria-label='切换节点'
              >
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {slotList.map((v) => (
                  <SelectItem key={v.id} value={v.id} className='max-w-[280px]'>
                    <SlotIdentity vm={v} compact showSlotCode />
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          ) : null}
          {slotCodeOf(vm) ? (
            <span className='rounded border border-border/70 bg-muted/60 px-1.5 py-0.5 font-mono text-xs font-medium text-muted-foreground tabular-nums'>
              {slotCodeOf(vm)}
            </span>
          ) : null}
          <PlatformChip vm={vm} />
          <ActiveVmBadge vm={vm} className='text-[11px]' />
          <RuntimeChip vm={vm} className='text-[11px]' />
          <NodeChip nodeId={vm.node_id} className='text-[11px]' />
          <NodePoolBadges pools={vm.pools} maxVisible={4} />
          <StatusMark tone={accountStatus(vm)} variant='pill' />
          {isCodexVm(vm) ? <OpenAiDegradationBadge vm={vm} /> : null}
          {claudeTier(vm).key !== 'none' ? (
            <StatusMark tone={claudeTier(vm)} variant='pill' />
          ) : null}
          <Tooltip>
            <TooltipTrigger asChild>
              <span>
                <StatusMark tone={poolStatus(vm)} variant='pill' />
              </span>
            </TooltipTrigger>
            <TooltipContent>{restrictionCopy(vm)}</TooltipContent>
          </Tooltip>
          <span className='text-sm text-muted-foreground'>
            {vmRunning(vm) ? '运行' : '停止'}
          </span>
          <div className='flex items-center gap-1.5 rounded-md border px-2 py-1 text-sm text-muted-foreground'>
            调度
            <SchedulableSwitch {...vmSchedulableProps(vm)} />
          </div>
          {perms.power ? (
            <div className='flex flex-wrap gap-2 sm:ms-auto'>
              <Tooltip>
                <TooltipTrigger asChild>
                  <span>
                    {vmRunning(vm) ? (
                      <Button
                        size='sm'
                        variant='outline'
                        loading={busy('/stop')}
                        disabled={busy('/start')}
                        onClick={() => act('/stop')}
                      >
                        关机
                      </Button>
                    ) : (
                      <Button
                        size='sm'
                        loading={busy('/start')}
                        disabled={busy('/stop')}
                        onClick={() => act('/start')}
                      >
                        开机
                      </Button>
                    )}
                  </span>
                </TooltipTrigger>
                <TooltipContent>
                  {vmRunning(vm)
                    ? '关机会同时关闭调度'
                    : '有凭证时开机会重新开启调度'}
                </TooltipContent>
              </Tooltip>
              <Button
                size='sm'
                variant='outline'
                loading={busy('/probe')}
                onClick={() => act('/probe', {})}
              >
                探测
              </Button>
            </div>
          ) : null}
        </div>
        {vm.auto_stop?.state === 'pending' ||
        vm.auto_stop?.state === 'completed' ? (
          <AutoStopBadge
            vmId={vm.id}
            isGemini={Boolean(vm.gemini)}
            autoStop={vm.auto_stop}
            canCancel={Boolean(perms.power || perms.admin)}
            className='mb-3'
          />
        ) : null}
        <VmNameField
          vm={vm}
          canEdit={perms.admin}
          saving={saveName.isPending}
          onSave={(name) => saveName.mutate(name)}
        />
        <Tabs
          value={tab}
          onValueChange={(next) => {
            if (next === 'account') setAccountOpened(true)
            onTabChange(next)
          }}
          className='min-w-0'
        >
          <TabsList className='w-full justify-start sm:w-fit'>
            <TabsTrigger value='overview'>概览</TabsTrigger>
            <TabsTrigger value='account'>账号</TabsTrigger>
            <TabsTrigger value='proxy'>代理</TabsTrigger>
            {tabs.includes('test') ? (
              <TabsTrigger value='test'>测试</TabsTrigger>
            ) : null}
            {tabs.includes('ops') ? (
              <TabsTrigger value='ops'>运维</TabsTrigger>
            ) : null}
            {tabs.includes('desktop') ? (
              <TabsTrigger value='desktop'>桌面</TabsTrigger>
            ) : null}
            {tabs.includes('seed') ? (
              <TabsTrigger value='seed'>种子</TabsTrigger>
            ) : null}
          </TabsList>
          <VmOverviewTab
            kernel={kernel}
            vm={vm}
            lifecycle={data.credential_lifecycle ?? vm.credential_lifecycle}
            acc={acc}
            proxy={proxy}
            now={now}
            cost={cost}
            split={split}
            conc={conc}
            rpm={rpm}
            today={today}
            costByModel={data.billing?.by_model}
            billing={data.billing}
          />
          {accountOpened && (
            <Suspense
              fallback={
                tab === 'account' ? <p role='status'>正在加载账号…</p> : null
              }
            >
              <VmAccountTab
                id={id}
                vm={vm}
                acc={acc}
                active={tab === 'account'}
                credType={credType}
                officialCc={officialCc}
                tierKey={tierKey}
                todayReadCache={todayReadCache}
                todayWriteCache={todayWriteCache}
                todayHit={todayHit}
                today={today}
                lifecycle={data.credential_lifecycle ?? vm.credential_lifecycle}
                aggregate={data.credential_aggregate ?? vm.credential_aggregate}
                history={data.credential_history ?? vm.credential_history}
                canRefresh={canRefresh}
                refreshBlocked={refreshBlocked}
                busy={busy}
                onNeedProxy={() => onTabChange('proxy')}
                onAction={act}
                onCredentialCommitted={async (_data, _target, what) => {
                  toast.success(what)
                  await refreshAll()
                }}
              />
            </Suspense>
          )}
          <VmProxyTab
            vm={vm}
            proxy={proxy}
            boundId={boundId}
            free={free}
            pool={pool}
            bindId={bindTarget}
            canManage={perms.admin}
            busy={busy}
            onBindIdChange={setBindId}
            onUnbind={() =>
              runJob({
                key: 'proxy:unbind',
                run: () =>
                  api(`/api/panel/proxies/${boundId}/unbind`, {
                    method: 'POST',
                    body: JSON.stringify({ vm_id: id }),
                  }),
                done: () => toast.success('已解绑'),
              })
            }
            onAllocate={() => act('/allocate-proxy')}
            onBind={() =>
              runJob({
                key: 'proxy:bind',
                run: () =>
                  api(`/api/panel/proxies/${bindTarget}/bind`, {
                    method: 'POST',
                    body: JSON.stringify({ vm_id: id }),
                  }),
                done: () => toast.success('已绑定'),
              })
            }
            onProbe={() =>
              runJob({
                key: 'proxy:probe',
                run: () =>
                  api(`/api/panel/proxies/${boundId}/probe`, {
                    method: 'POST',
                  }),
                done: () => toast.success('探测完成'),
              })
            }
            onGeo={() =>
              runJob({
                key: 'proxy:geo',
                run: () =>
                  api(`/api/panel/proxies/${boundId}/geo`, { method: 'POST' }),
                done: (data) => {
                  const geo = (
                    data as {
                      geo?: {
                        timezone?: string | null
                        country?: string | null
                      }
                    }
                  )?.geo
                  const where = [geo?.country, geo?.timezone]
                    .filter(Boolean)
                    .join(' · ')
                  toast.success(where ? `出口位置 ${where}` : '已检测')
                },
              })
            }
          />
          {perms.test && tab === 'test' ? (
            <Suspense fallback={<p role='status'>正在加载测试…</p>}>
              <VmTestTab
                {...test}
                vm={vm}
                credType={credType}
                isCodex={isCodexVm(vm)}
                dataplane={vm.resolved_dataplane}
                cragKernelVersion={vm.resolved_crag_kernel_version}
                schedule={<VmTestSchedule key={vm.id} vm={vm} {...test} />}
              />
            </Suspense>
          ) : null}
          {perms.admin ? (
            <>
              <VmOpsTab
                vm={vm}
                kernel={kernel}
                proxy={proxy}
                savingTimezone={saveTimezone.isPending}
                onAction={act}
                busy={busy}
                onRefresh={() => void refreshAll()}
                onTimezoneSave={(timezone) => saveTimezone.mutate({ timezone })}
                onTimezoneFollowProxy={() =>
                  saveTimezone.mutate({ timezone_follow_proxy: true })
                }
                onReset={() => {
                  setResetInput('')
                  setConfirmReset(true)
                }}
                onDelete={() => setConfirmDel(true)}
              />
              {tabs.includes('desktop') ? (
                // forceMount：桌面连接跨 tab 保活，配合账号 tab 可在授权与
                // 桌面浏览器之间来回切换而不重连
                <TabsContent
                  value='desktop'
                  forceMount
                  className='pt-4 data-[state=inactive]:hidden'
                >
                  <VmDesktopCard vm={vm} active={tab === 'desktop'} />
                </TabsContent>
              ) : null}
              <TabsContent value='seed' className='pt-4'>
                {seed.data ? (
                  <Suspense fallback={<p role='status'>正在加载种子策略…</p>}>
                    <SeedPolicyCard
                      key={id}
                      seed={seed.data}
                      slot={seedSlot}
                      telemetry={kernel?.telemetry}
                      cragTelemetry={cragTelemetry}
                      saving={saveSeed.isPending}
                      readError={seed.isError ? seed.error.message : null}
                      debug={seedDebug}
                      onDebug={setSeedDebug}
                      uploadLog={seedUploadLog.data}
                      uploadLoading={seedUploadLog.isPending && seedDebug}
                      uploadError={
                        seedUploadLog.isError
                          ? seedUploadLog.error.message
                          : null
                      }
                      proxyTimezone={proxy.geo?.timezone || ''}
                      onSave={(next) => saveSeed.mutateAsync(next)}
                    />
                  </Suspense>
                ) : (
                  <p className='text-sm text-muted-foreground'>
                    {seed.isError ? '种子策略读取失败' : '读取种子策略…'}
                  </p>
                )}
              </TabsContent>
            </>
          ) : null}
        </Tabs>
        <ConfirmDialog
          open={confirmDel}
          onOpenChange={(open) => {
            if (!open && remove.isPending) return
            setConfirmDel(open)
            if (!open) {
              setDeleteInput('')
              setForceDel(false)
            }
          }}
          title={confirmDel ? `删除 ${id}` : ''}
          desc={
            confirmDel ? (
              <DeleteActiveVmHint
                target={vm}
                vms={slotList}
                force={forceDel && !!nodeGone}
              />
            ) : (
              ''
            )
          }
          confirmText={
            deletePlan.kind === 'switch' ? '切换活跃并删除' : '删除槽位'
          }
          destructive
          disabled={deletePlan.kind === 'blocked' || deleteInput.trim() !== id}
          isLoading={remove.isPending}
          handleConfirm={submitDelete}
        >
          {confirmDel ? (
            <>
              <NodeGoneDeleteOption
                gone={nodeGone}
                checked={forceDel}
                onCheckedChange={setForceDel}
              />
              <Input
                autoComplete='off'
                spellCheck={false}
                placeholder={id}
                aria-label='确认 ID'
                value={deleteInput}
                onChange={(e) => setDeleteInput(e.target.value)}
                onKeyDown={(event) => {
                  if (consumeSubmitEnter(event)) submitDelete()
                }}
              />
            </>
          ) : null}
        </ConfirmDialog>
        <ConfirmDialog
          open={confirmReset}
          onOpenChange={(open) => {
            setConfirmReset(open)
            if (!open) setResetInput('')
          }}
          title='重建槽位'
          desc={
            <>
              <p>
                {vm.name && vm.name !== id ? `${vm.name} · ` : ''}
                {id}
              </p>
              <p className='mt-2'>换用当前 kernel、cli-node 与 Go 遥测容器。</p>
            </>
          }
          confirmText={resetMode === 'keep' ? '保留原数据重建' : '重建新特征'}
          destructive={resetMode === 'traits'}
          disabled={resetInput.trim() !== id}
          isLoading={resetVm.isPending}
          handleConfirm={submitReset}
        >
          <ChoiceTiles
            label='重建方式'
            value={resetMode}
            onChange={setResetMode}
            choices={[
              {
                value: 'keep',
                title: '保留原数据重建',
                detail: '留下凭证、指纹、主机名和统计，只换容器里的服务。',
              },
              {
                value: 'traits',
                title: '重建新特征',
                detail:
                  '清掉凭证和家目录，重新生成主机名、machine-id 和设备特征。',
              },
            ]}
          />
          <Input
            autoComplete='off'
            spellCheck={false}
            placeholder={id}
            aria-label='确认 ID'
            value={resetInput}
            onChange={(e) => setResetInput(e.target.value)}
            onKeyDown={(event) => {
              if (consumeSubmitEnter(event)) submitReset()
            }}
          />
        </ConfirmDialog>
      </QueryGate>
    </PageHeader>
  )
}
