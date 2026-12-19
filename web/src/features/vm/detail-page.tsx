import { lazy, Suspense, useEffect, useMemo, useRef, useState } from 'react'
import {
  useMutation,
  useMutationState,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import { Link, useNavigate, useParams } from '@tanstack/react-router'
import type {
  ActiveUsageQueryResult,
  ActiveUsageRetainedWindow,
  Vm,
  VmKernelSnapshot,
  VmProxySnap,
  VmSeedSettings,
} from '@/types/panel-vm'
import type { StatusTone } from '@/types/status'
import ClaudeColor from '@lobehub/icons/es/Claude/components/Color'
import OpenAI from '@lobehub/icons/es/OpenAI/components/Mono'
import {
  Activity,
  Archive,
  CalendarClock,
  Copy,
  Cpu,
  FileCog,
  Gauge,
  Globe,
  History,
  KeyRound,
  Users,
  LifeBuoy,
  Monitor,
  MoreHorizontal,
  Network,
  Pencil,
  Play,
  Power,
  RefreshCw,
  RotateCcw,
  Route,
  SlidersHorizontal,
  Ticket,
  Trash2,
} from 'lucide-react'
import { toast } from 'sonner'
import { api, isApiError } from '@/lib/api'
import { copyText } from '@/lib/clipboard'
import {
  canRefreshCredential,
  credTypeLabel,
  credTypeOf,
  supportsOfficialCc,
} from '@/lib/cred-type'
import { concInfo, fableCap, fableCardInfo, rpmInfo } from '@/lib/fable-status'
import { fmtExpiresAt, fmtNum } from '@/lib/format'
import { consumeSubmitEnter } from '@/lib/submit-enter'
import { resolveSubscriptionExpiry } from '@/lib/subscription-expiry'
import { cn } from '@/lib/utils'
import {
  isCodexVm,
  isRemoteVm,
  platformLabel,
  slotCodeOf,
  slotCustomName,
  slotDisplayTitle,
  slotRawEmail,
  vmRuntimeTypeOf,
} from '@/lib/vm-kind'
import {
  accountStatus,
  accountUsable,
  claudeTier,
  credExpiry,
  isRestrictedSchedule,
  poolStatus,
  proxyNamedLabel,
  restrictionBadgeText,
  scheduleStateLabel,
  vmRequestingCount,
  vmRunning,
  vmSessionOccupancy,
} from '@/lib/vm-status'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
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
import { SlotIdentity } from '@/components/platform-chip'
import { QueryGate } from '@/components/query-gate'
import { StatusMark } from '@/components/status-mark'
import { meQueryOptions } from '@/features/auth/queries'
import { dashboardQueryOptions } from '@/features/overview/queries'
import {
  buildNodePoolsIndex,
  NodePoolBadges,
} from '@/features/pools/node-pool-badges'
import { schedulerPoolsQueryOptions } from '@/features/pools/queries'
import {
  proxyIsLocal,
  proxiesForVmBind,
  proxyStatusLabel,
} from '@/features/proxies/proxy-sort'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import { usersQueryOptions } from '@/features/users/queries'
import {
  describeActiveUsageOutcome,
  formatQuotaRatioPct,
} from '@/features/vm/active-usage-model'
import {
  planDeleteActiveVm,
  type DeleteActiveVmPlan,
} from '@/features/vm/active-vm'
import { ActiveVmBadge } from '@/features/vm/active-vm-badge'
import { AllowedModelsCard } from '@/features/vm/allowed-models-card'
import { AuthSchemeEditor } from '@/features/vm/auth-scheme-editor'
import { AutoStopBadge } from '@/features/vm/auto-stop-badge'
import {
  clearVmRestriction,
  restrictionTitle,
} from '@/features/vm/clear-restriction'
import { ConvertOauthToSetupButton } from '@/features/vm/convert-oauth-button'
import { CredentialLifecyclePanel } from '@/features/vm/credential-lifecycle-panel'
import { kernelRouteLabel } from '@/features/vm/dataplane-contract'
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
import {
  buildVmRecentEvents,
  EVENT_DOT_CLS,
  type SessionTestRecord,
} from '@/features/vm/detail-events'
import {
  DetailHeavyDialogs,
  type VmHeavyModalKind,
} from '@/features/vm/detail-heavy-dialogs'
import { VmDetailMetrics } from '@/features/vm/detail-metrics'
import {
  DetailMoreDialogs,
  type VmDetailModalKind,
} from '@/features/vm/detail-more-dialogs'
import { VmDetailSkeleton } from '@/features/vm/detail-skeleton'
import { bootOutcome } from '@/features/vm/detail-today'
import { EventIcon } from '@/features/vm/detail-visuals'
import { OfficialCcCard } from '@/features/vm/official-cc-card'
import {
  describeCodexCredits,
  formatOpenaiQuotaRefreshToast,
  type OpenaiQuotaPayload,
} from '@/features/vm/openai-credits'
import { OpenAiDegradationBadge } from '@/features/vm/openai-degradation-badge'
import { OpenaiPlanBadge } from '@/features/vm/openai-plan-badge'
import { probeOutcome, type ProbeCheck } from '@/features/vm/probe-status'
import { proxyHealthOf } from '@/features/vm/proxy-health'
import {
  vmQueryOptions,
  vmSeedQueryOptions,
  vmSeedUploadLogQueryOptions,
  vmsListQueryOptions,
} from '@/features/vm/queries'
import { resetNotice } from '@/features/vm/reset-start-copy'
import { vmSchedulableProps } from '@/features/vm/schedulable-switch'
import { seedSaveState } from '@/features/vm/seed-settings'
import { usePoolSeatStream } from '@/features/vm/use-pool-seat-stream'
import { useVmTestChat } from '@/features/vm/use-vm-test-chat'
import { resolveOwnerUsername, vmOriginLabel } from '@/features/vm/vm-owner'
import { pickBindTarget, useVmPerms } from '@/features/vm/vm-perms'
import { vmWindows } from '@/features/vm/vm-rack-model'
import { VmSchedulingBlock } from '@/features/vm/vm-scheduling'
import { restoreDialogFocus } from './dialog-focus'
import {
  batchActionPermissions,
  supportsVmTerminal,
} from './vm-action-permissions'

const StatsBody = lazy(() =>
  import('@/features/vm/vm-stats-dialog').then((m) => ({
    default: m.StatsBody,
  }))
)

function isHeavyModal(
  kind: VmDetailModalKind | null
): kind is VmHeavyModalKind {
  return (
    kind === 'ops' ||
    kind === 'seed' ||
    kind === 'license' ||
    kind === 'desktop' ||
    kind === 'shell'
  )
}

const SEED_POLL_MS = 4_000

const RUNTIME_LABELS = {
  host: '宿主机',
  kvm: 'KVM',
  docker: 'Docker',
} as const

type DetailTab = 'overview' | 'account' | 'network'

function normalizeDetailTab(
  wanted: string,
  allowNetworkProxy: boolean
): DetailTab {
  if (wanted === 'account') return 'account'
  if (wanted === 'network' || (wanted === 'proxy' && allowNetworkProxy)) {
    return 'network'
  }
  return 'overview'
}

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

function KvRow({ label, value }: { label: string; value: React.ReactNode }) {
  return (
    <div className='grid grid-cols-[minmax(88px,auto)_1fr] items-baseline gap-4 py-2.5'>
      <dt className='text-sm text-muted-foreground'>{label}</dt>
      <dd className='min-w-0 text-right text-sm font-medium break-words'>
        {value}
      </dd>
    </div>
  )
}

/** 页签留在外层：切槽位时主体按 id 重挂清掉上一个槽的输入，但停在同一页签。 */
export function VmDetailPage() {
  const { id } = useParams({ from: '/_authenticated/vm/$id' })
  const [tab, setTab] = useState('overview')
  return <VmDetailBody key={id} id={id} tab={tab} onTabChange={setTab} />
}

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
  const qc = useQueryClient()
  const perms = useVmPerms()
  const me = useQuery(meQueryOptions())
  const [modal, setModal] = useState<VmDetailModalKind | null>(null)
  const [seedDebug, setSeedDebug] = useState(false)
  const [bindId, setBindId] = useState('')
  const [confirmDel, setConfirmDel] = useState(false)
  const [deleteInput, setDeleteInput] = useState('')
  const [forceDel, setForceDel] = useState(false)
  const [confirmReset, setConfirmReset] = useState(false)
  const [resetMode, setResetMode] = useState<'keep' | 'traits'>('keep')
  const [resetInput, setResetInput] = useState('')
  const [confirmStop, setConfirmStop] = useState(false)
  const [confirmPauseSched, setConfirmPauseSched] = useState(false)
  const [confirmClearRestriction, setConfirmClearRestriction] = useState(false)
  const [forceReconcileOpen, setForceReconcileOpen] = useState(false)
  const [retainedWindows, setRetainedWindows] = useState<
    ActiveUsageRetainedWindow[]
  >([])
  const [sessionTest, setSessionTest] = useState<SessionTestRecord | null>(null)

  const returnFocusRef = useRef<HTMLElement | null>(null)
  const moreBtnRef = useRef<HTMLButtonElement>(null)
  const testBtnRef = useRef<HTMLButtonElement>(null)
  const deleteInputRef = useRef<HTMLInputElement>(null)
  const resetInputRef = useRef<HTMLInputElement>(null)

  const openModal = (kind: VmDetailModalKind, trigger?: HTMLElement | null) => {
    returnFocusRef.current = trigger ?? moreBtnRef.current
    setModal(kind)
  }

  const slots = useQuery({
    ...vmsListQueryOptions(),
    enabled: perms.known,
  })
  const proxies = useQuery({ ...proxiesQueryOptions(), enabled: perms.admin })
  const users = useQuery({
    ...usersQueryOptions(),
    enabled: perms.admin,
    staleTime: 60_000,
  })
  const schedulerPools = useQuery({
    ...schedulerPoolsQueryOptions(),
    enabled: perms.admin,
    retry: false,
  })
  const seedPollActive = modal === 'seed' || wantedTab === 'seed'
  const detail = useQuery({
    ...vmQueryOptions(id),
    refetchInterval: seedPollActive ? SEED_POLL_MS : false,
  })
  const seed = useQuery({
    ...vmSeedQueryOptions(id),
    enabled: perms.admin && seedPollActive,
    refetchInterval: seedPollActive ? SEED_POLL_MS : false,
  })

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
  const acc = useMemo(
    () => (data.account as Record<string, unknown> | undefined) || {},
    [data.account]
  )
  const proxy = useMemo(
    () =>
      ((data.proxy as VmProxySnap | undefined) ||
        vm.proxy ||
        {}) as VmProxySnap,
    [data.proxy, vm.proxy]
  )

  const seedUploadLog = useQuery({
    ...vmSeedUploadLogQueryOptions(id),
    enabled: perms.admin && seedPollActive && seedDebug,
    refetchInterval: seedDebug && seedPollActive ? SEED_POLL_MS : false,
  })
  usePoolSeatStream()

  const tab = normalizeDetailTab(wantedTab, perms.proxy)
  const gpt = isCodexVm(vm)
  const remote = isRemoteVm(vm)
  const terminalSupported = supportsVmTerminal(vm)
  const desktopSupported =
    perms.admin &&
    (data.desktop_supported ??
      (!!detailVm &&
        !gpt &&
        terminalSupported &&
        vmRuntimeTypeOf(vm) === 'docker'))
  const now = useNow()

  const title = slotCustomName(vm) || slotDisplayTitle(vm)
  useEffect(() => {
    if (typeof document !== 'undefined' && title) {
      document.title = `${title} · vm2api`
    }
  }, [title])

  const refreshAll = async () => {
    await Promise.all([
      qc.invalidateQueries({ queryKey: vmQueryOptions(id).queryKey }),
      qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: proxiesQueryOptions().queryKey }),
    ])
  }

  const jobKey = ['panel', 'vm-detail-job', id] as const
  const job = useMutation({
    mutationKey: jobKey,
    mutationFn: (j: VmJob) => j.run(),
    onSuccess: async (res, j) => {
      j.done?.(res)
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
      done: (res) => {
        if (path === '/probe') {
          const probe = res as ProbeCheck | null
          if (probe?.ok === true) toast.success(probeOutcome(probe))
          else toast.error(probeOutcome({ ...probe, ok: false }))
        } else if (path === '/start') {
          const boot = bootOutcome(res)
          toast[boot.ok ? 'success' : 'warning'](boot.message)
        } else if (path === '/stop') {
          setConfirmStop(false)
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

  const refreshClaudeQuota = useMutation({
    mutationFn: (forceReconcile: boolean) =>
      api<ActiveUsageQueryResult>(
        `/api/panel/vms/${encodeURIComponent(id)}/usage/query`,
        {
          method: 'POST',
          ...(forceReconcile
            ? { body: JSON.stringify({ force_reconcile: true }) }
            : {}),
          signal: AbortSignal.timeout(75_000),
        }
      ),
    onSuccess: async (res, forceReconcile) => {
      await refreshAll()
      const outcome = describeActiveUsageOutcome(res, Boolean(forceReconcile))
      if (outcome.kind === 'reconciled') {
        setForceReconcileOpen(false)
        setRetainedWindows([])
        toast.success(outcome.message)
        return
      }
      setForceReconcileOpen(false)
      if (outcome.canForceReconcile && res) {
        setRetainedWindows(outcome.retainedWindows)
        toast.warning(outcome.message, {
          action: {
            label: '按官方校准',
            onClick: () => setForceReconcileOpen(true),
          },
        })
        return
      }
      toast.warning(outcome.message)
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const refreshCodexQuota = useMutation({
    mutationFn: () =>
      api<OpenaiQuotaPayload>(
        `/api/panel/vms/${encodeURIComponent(id)}/openai-quota/refresh`,
        { method: 'POST' }
      ),
    onSuccess: async (res) => {
      await refreshAll()
      toast.success(formatOpenaiQuotaRefreshToast(res))
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const saveTimezone = useMutation({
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
    mutationFn: (name: string) =>
      api(`/api/panel/vms/${encodeURIComponent(id)}`, {
        method: 'PATCH',
        body: JSON.stringify({ name }),
      }),
    onSuccess: async () => {
      toast.success('已保存名称')
      setModal((current) => (current === 'name' ? null : current))
      await refreshAll()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const toggleSched = useMutation({
    mutationFn: (schedulable: boolean) =>
      api(`/api/panel/vms/${encodeURIComponent(id)}/schedulable`, {
        method: 'POST',
        body: JSON.stringify({ schedulable }),
      }),
    onSuccess: async (_res, schedulable) => {
      setConfirmPauseSched(false)
      toast.success(schedulable ? '已启用调度' : '已停用调度')
      await refreshAll()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const clearRestrictionMut = useMutation({
    mutationFn: () => clearVmRestriction(vm),
    onSuccess: async () => {
      setConfirmClearRestriction(false)
      toast.success('已清除冷却 / 熔断并刷新状态')
      await refreshAll()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const saveSeed = useMutation({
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
      await qc.invalidateQueries({ queryKey: ['panel', 'vm', id, 'seed'] })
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
    onSuccess: async (res) => {
      setConfirmDel(false)
      setDeleteInput('')
      setForceDel(false)
      await completeVmDeletion(
        qc,
        res,
        deletePlan.kind === 'switch'
          ? `已切换活跃到 ${deletePlan.replacement.id} 并删除 ${id}`
          : '已删除'
      )
      navigate({ to: '/vm' })
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const resetVm = useMutation({
    mutationFn: (mode: 'keep' | 'traits') => postVm(id, '/reset', { mode }),
    onSuccess: async (res, mode) => {
      const notice = resetNotice(mode, id, res)
      toast[notice.level](notice.message)
      setConfirmReset(false)
      setResetInput('')
      await refreshAll()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const pool = proxies.data?.proxies || []
  const boundId = String(proxy.id || vm.proxy_id || '')
  const free = proxiesForVmBind(pool, id, 5, vm.node_id ?? null)
  const bindTarget = pickBindTarget(bindId, free)
  const credType = credTypeOf(vm)
  const officialCc = supportsOfficialCc(vm)
  const canRefreshCred = canRefreshCredential(vm)
  const refreshCredBlocked =
    credType === 'apikey'
      ? 'Console API Key 不能刷新'
      : credType === 'setup-token' && !vm.has_refresh
        ? '官方 Setup Token（无 refresh）不能刷新'
        : ''
  const claudeQuotaUnsupported =
    !gpt &&
    ['official-setup-token', 'apikey'].includes(vm.credential_mode || '')
  const canRefreshQuota = gpt ? perms.credential : perms.usageQuery
  const quotaRefreshing = gpt
    ? refreshCodexQuota.isPending
    : refreshClaudeQuota.isPending

  const lifecycle = data.credential_lifecycle ?? vm.credential_lifecycle
  const testChat = useVmTestChat(
    vm,
    modal === 'test' || modal === 'schedule-test',
    (res, model) => {
      setSessionTest({
        ok: res.ok,
        model,
        durationMs: res.duration_ms ?? null,
        errorMessage: res.error?.message,
        atMs: Date.now(),
      })
    }
  )
  const events = useMemo(
    () =>
      buildVmRecentEvents({
        vm,
        autoStop: data.auto_stop,
        acc,
        proxy,
        lifecycle,
        sessionTest,
      }),
    [vm, data.auto_stop, acc, proxy, lifecycle, sessionTest]
  )

  const subExpiry = resolveSubscriptionExpiry(vm, now)
  const tier = claudeTier(vm)
  const fable = !gpt ? fableCardInfo(vm, fableCap(undefined)) : null
  const creditView = gpt ? describeCodexCredits(vm, now) : null
  const occ = vmSessionOccupancy(vm)
  const queued = Number(vm.queue_depth) || 0
  const requesting = vmRequestingCount(vm)
  const runtimeLabel = RUNTIME_LABELS[vmRuntimeTypeOf(vm)]
  const nodeLabel = vm.node_name || vm.node_id || '本机'
  const restrictedTitleText = restrictionTitle(vm)
  const schedProps = vmSchedulableProps(vm)

  const proxyHealth = proxyHealthOf(vm, proxy)
  const hop = gpt ? kernel?.codex_health : kernel?.rust_health
  const hopReadyText =
    hop?.process_up === false
      ? '内核未运行'
      : hop?.reachable === false
        ? hop.process_up
          ? 'CLI 未就绪'
          : '内核不可达'
        : hop?.reachable === true
          ? '内核就绪'
          : '内核待确认'
  const pathTone: StatusTone = useMemo(() => {
    if (
      vm.has_token &&
      proxyHealth.score === 0 &&
      proxyHealth.tone.cls === 'bad'
    ) {
      return { key: 'bad', text: '出口不可用', cls: 'bad' }
    }
    if (
      hop?.process_up === false ||
      hop?.reachable === false ||
      hop?.proxy_ok === false
    ) {
      return { key: 'bad', text: '不可用', cls: 'bad' }
    }
    if (gpt && vm.openai_degradation?.status === 'degraded') {
      return { key: 'warn', text: '已降级', cls: 'warn' }
    }
    if (hop?.reachable !== true) {
      return { key: 'caution', text: '待确认', cls: 'caution' }
    }
    return { key: 'ok', text: '可用', cls: 'ok' }
  }, [vm.has_token, vm.openai_degradation?.status, proxyHealth, gpt, hop])

  const w7Pct = vmWindows(vm, now).find((w) => w.key === '7d')?.pct
  const capacityTone: StatusTone = useMemo(() => {
    if (w7Pct != null && w7Pct >= 85 && accountUsable(vm)) {
      return {
        key: 'caution',
        text: `周余 ${Math.max(0, Math.round(100 - w7Pct))}%`,
        cls: 'caution',
      }
    }
    if (isRestrictedSchedule(vm)) {
      return {
        key: 'caution',
        text: restrictionBadgeText(vm) || '受限',
        cls: 'caution',
      }
    }
    if (accountUsable(vm)) {
      return { key: 'ok', text: '充足', cls: 'ok' }
    }
    return poolStatus(vm)
  }, [vm, w7Pct])

  const submitDelete = () =>
    !remove.isPending &&
    deletePlan.kind !== 'blocked' &&
    deleteInput.trim() === id &&
    remove.mutate(forceDel && !!nodeGone)
  const submitReset = () =>
    !resetVm.isPending && resetInput.trim() === id && resetVm.mutate(resetMode)

  const canUseClaudeResetCards =
    !gpt &&
    perms.credential &&
    Boolean(vm.can_claude_reset || vm.claude_reset_credits?.eligible)
  const canUseCodexResetCredits = gpt && perms.credential
  const actions = batchActionPermissions(me.data?.role)
  // 内核故障的清理链还会调用 /recover，仅有调度权限时不能发起。
  const canRecover =
    actions.recover &&
    (vm.restriction_reason !== 'kernel_faulted' || perms.power)
  const canClear = canRecover && restrictedTitleText != null
  const hasRegularItems = perms.admin || perms.test || perms.power
  const hasDangerItems =
    canUseClaudeResetCards ||
    canUseCodexResetCredits ||
    canClear ||
    perms.admin ||
    (perms.power && vmRunning(vm)) ||
    perms.remove

  const isAdmin = perms.admin

  return (
    <main
      id='main-content'
      tabIndex={-1}
      data-layout='auto'
      className='mx-auto w-full max-w-[1160px] min-w-0 space-y-5 px-3 pt-4 pb-[calc(1rem+env(safe-area-inset-bottom,0px))] outline-none sm:px-4 sm:pt-6 sm:pb-[calc(1.5rem+env(safe-area-inset-bottom,0px))]'
    >
      <div className='flex flex-wrap items-center gap-2'>
        <Button variant='ghost' size='sm' className='h-8 gap-1.5 px-2' asChild>
          <Link to='/vm'>
            <span aria-hidden='true'>←</span>
            虚拟机列表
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
      </div>

      <QueryGate
        loading={detail.isLoading && !listVm}
        error={detail.error}
        skeleton={<VmDetailSkeleton />}
      >
        {/* 顶部身份条 */}
        <header className='flex flex-wrap items-start justify-between gap-4'>
          <div className='flex min-w-0 items-center gap-4'>
            <span
              aria-hidden='true'
              className={cn(
                'grid size-12 shrink-0 place-items-center rounded-xl',
                gpt
                  ? 'bg-[color:var(--tier-codex-surface-hover)] text-[color:var(--tier-codex-fg)]'
                  : 'bg-[color:color-mix(in_oklch,var(--brand-anthropic)_14%,var(--card))] text-[color:var(--brand-anthropic)]'
              )}
            >
              {gpt ? <OpenAI size={28} /> : <ClaudeColor size={28} />}
            </span>
            <div className='min-w-0'>
              <div className='flex flex-wrap items-center gap-2.5'>
                <h1 className='text-2xl font-bold tracking-tight text-balance break-words sm:text-[28px]'>
                  {title}
                </h1>
                <StatusMark tone={poolStatus(vm)} variant='pill' />
                {gpt ? <OpenAiDegradationBadge vm={vm} /> : null}
                <ActiveVmBadge vm={vm} className='text-[11px]' />
                <NodePoolBadges pools={vm.pools} maxVisible={4} />
              </div>
              <div className='mt-1 flex flex-wrap items-center gap-x-3 gap-y-1 text-[13px] text-muted-foreground'>
                <span className='inline-flex items-center gap-1'>
                  <code className='font-mono text-xs'>{vm.id}</code>
                  <Button
                    type='button'
                    size='icon'
                    variant='ghost'
                    className='size-7 text-muted-foreground pointer-coarse:size-11'
                    aria-label='复制槽位 ID'
                    title='复制槽位 ID'
                    onClick={() => {
                      void copyText(vm.id)
                      toast.success('已复制槽位 ID')
                    }}
                  >
                    <Copy className='size-3.5' aria-hidden='true' />
                  </Button>
                </span>
                {slotCodeOf(vm) && slotCodeOf(vm) !== vm.id ? (
                  <span className='border-l border-border pl-3 font-mono text-xs'>
                    {slotCodeOf(vm)}
                  </span>
                ) : null}
                <span className='border-l border-border pl-3'>
                  {gpt ? (
                    <OpenaiPlanBadge vm={vm} size='sm' />
                  ) : tier.key !== 'none' ? (
                    tier.text
                  ) : (
                    platformLabel(vm)
                  )}
                </span>
                <span className='border-l border-border pl-3'>
                  {runtimeLabel} · {nodeLabel} ·{' '}
                  {vmRunning(vm) ? '运行中' : '已停止'}
                </span>
              </div>
            </div>
          </div>

          <div className='flex w-full flex-wrap items-center gap-2 sm:w-auto sm:justify-end'>
            {!vmRunning(vm) && perms.power ? (
              <Button
                type='button'
                size='sm'
                variant='outline'
                loading={busy('/start')}
                disabled={busy('/stop')}
                onClick={() => void act('/start')}
              >
                <Power className='size-4' aria-hidden='true' />
                开机
              </Button>
            ) : null}
            {perms.test ? (
              <Button
                ref={testBtnRef}
                type='button'
                size='sm'
                variant='default'
                className='flex-1 sm:flex-initial'
                onClick={() => openModal('test', testBtnRef.current)}
              >
                <Play className='size-4' aria-hidden='true' />
                测试连接
              </Button>
            ) : null}
            {canRefreshQuota ? (
              claudeQuotaUnsupported ? (
                <Tooltip>
                  <TooltipTrigger asChild>
                    <span tabIndex={0} className='inline-flex'>
                      <Button
                        type='button'
                        size='sm'
                        variant='outline'
                        disabled
                      >
                        <RefreshCw className='size-4' aria-hidden='true' />
                        刷新额度
                      </Button>
                    </span>
                  </TooltipTrigger>
                  <TooltipContent>
                    {credTypeLabel(credType)} 不支持官方额度查询
                  </TooltipContent>
                </Tooltip>
              ) : (
                <Button
                  type='button'
                  size='sm'
                  variant='outline'
                  className='flex-1 sm:flex-initial'
                  loading={quotaRefreshing}
                  disabled={!vm.has_token}
                  onClick={() =>
                    gpt
                      ? refreshCodexQuota.mutate()
                      : refreshClaudeQuota.mutate(false)
                  }
                >
                  <RefreshCw className='size-4' aria-hidden='true' />
                  刷新额度
                </Button>
              )
            ) : null}

            {hasRegularItems || hasDangerItems ? (
              <DropdownMenu>
                <DropdownMenuTrigger asChild>
                  <Button
                    ref={moreBtnRef}
                    type='button'
                    size='sm'
                    variant='outline'
                  >
                    <MoreHorizontal className='size-4' aria-hidden='true' />
                    更多操作
                  </Button>
                </DropdownMenuTrigger>
                <DropdownMenuContent align='end' className='w-52'>
                  {isAdmin ? (
                    <DropdownMenuItem onSelect={() => openModal('name')}>
                      <Pencil />
                      编辑名称
                    </DropdownMenuItem>
                  ) : null}
                  {isAdmin ? (
                    <DropdownMenuItem onSelect={() => openModal('owner')}>
                      <Users />
                      管理归属
                    </DropdownMenuItem>
                  ) : null}
                  {isAdmin ? (
                    <DropdownMenuItem onSelect={() => openModal('package')}>
                      <Archive />
                      管理数据包
                    </DropdownMenuItem>
                  ) : null}
                  {isAdmin ? (
                    <DropdownMenuItem onSelect={() => openModal('ops')}>
                      <SlidersHorizontal />
                      运行维护
                    </DropdownMenuItem>
                  ) : null}
                  {isAdmin && !gpt ? (
                    <DropdownMenuItem onSelect={() => openModal('credential')}>
                      <KeyRound />
                      编辑凭据
                    </DropdownMenuItem>
                  ) : null}
                  {isAdmin && !gpt ? (
                    <DropdownMenuItem onSelect={() => openModal('seed')}>
                      <FileCog />
                      初始化配置
                    </DropdownMenuItem>
                  ) : null}
                  {perms.test ? (
                    <DropdownMenuItem
                      onSelect={() => openModal('schedule-test')}
                    >
                      <CalendarClock />
                      定时测试
                    </DropdownMenuItem>
                  ) : null}
                  {isAdmin && !gpt && vm.node_platform !== 'darwin' ? (
                    <DropdownMenuItem onSelect={() => openModal('license')}>
                      <Ticket />
                      管理宿主订阅
                    </DropdownMenuItem>
                  ) : null}
                  {desktopSupported ? (
                    <DropdownMenuItem onSelect={() => openModal('desktop')}>
                      <Monitor />
                      浏览器桌面
                    </DropdownMenuItem>
                  ) : null}
                  {isAdmin && !gpt && terminalSupported ? (
                    <DropdownMenuItem onSelect={() => openModal('shell')}>
                      <Cpu />
                      槽位终端
                    </DropdownMenuItem>
                  ) : null}
                  {perms.power ? (
                    <DropdownMenuItem
                      disabled={busy('/probe')}
                      onSelect={() => void act('/probe', {})}
                    >
                      <Activity />
                      探测槽位
                    </DropdownMenuItem>
                  ) : null}
                  {perms.power ? (
                    <DropdownMenuItem onSelect={() => openModal('recovery')}>
                      <LifeBuoy />
                      恢复服务
                    </DropdownMenuItem>
                  ) : null}
                  {hasRegularItems && hasDangerItems ? (
                    <DropdownMenuSeparator />
                  ) : null}
                  {canUseClaudeResetCards ? (
                    <DropdownMenuItem
                      variant='destructive'
                      onSelect={() => openModal('reset-cards')}
                    >
                      <RotateCcw />
                      使用重置卡
                    </DropdownMenuItem>
                  ) : null}
                  {canUseCodexResetCredits ? (
                    <DropdownMenuItem
                      variant='destructive'
                      onSelect={() => openModal('reset-cards')}
                    >
                      <RotateCcw />
                      使用重置券
                    </DropdownMenuItem>
                  ) : null}
                  {canClear ? (
                    <DropdownMenuItem
                      variant='destructive'
                      onSelect={() => {
                        returnFocusRef.current = moreBtnRef.current
                        setConfirmClearRestriction(true)
                      }}
                    >
                      <RotateCcw />
                      清除冷却 / 熔断
                    </DropdownMenuItem>
                  ) : null}
                  {isAdmin ? (
                    <DropdownMenuItem
                      variant='destructive'
                      onSelect={() => {
                        returnFocusRef.current = moreBtnRef.current
                        setResetInput('')
                        setConfirmReset(true)
                      }}
                    >
                      <RotateCcw />
                      重建槽位
                    </DropdownMenuItem>
                  ) : null}
                  {perms.power && vmRunning(vm) ? (
                    <DropdownMenuItem
                      variant='destructive'
                      onSelect={() => {
                        returnFocusRef.current = moreBtnRef.current
                        setConfirmStop(true)
                      }}
                    >
                      <Power />
                      关闭槽位
                    </DropdownMenuItem>
                  ) : null}
                  {perms.remove ? (
                    <DropdownMenuItem
                      variant='destructive'
                      onSelect={() => {
                        returnFocusRef.current = moreBtnRef.current
                        setConfirmDel(true)
                      }}
                    >
                      <Trash2 />
                      删除槽位
                    </DropdownMenuItem>
                  ) : null}
                </DropdownMenuContent>
              </DropdownMenu>
            ) : null}
          </div>
        </header>

        {vm.auto_stop?.state === 'pending' ||
        vm.auto_stop?.state === 'completed' ? (
          <AutoStopBadge
            vmId={vm.id}
            isGemini={Boolean(vm.gemini)}
            autoStop={vm.auto_stop}
            canCancel={Boolean(perms.power || perms.admin)}
          />
        ) : null}

        {/* 关键指标区 */}
        <VmDetailMetrics
          vm={vm}
          detail={data}
          now={now}
          onOpenQuotaDetail={(trigger) => openModal('quota', trigger)}
          onOpenStats={(trigger) => openModal('stats', trigger)}
        />

        {/* 三页签主体 */}
        <Tabs
          value={tab}
          onValueChange={(next) => onTabChange(next)}
          className='min-w-0'
        >
          <TabsList className='w-full justify-start sm:w-fit'>
            <TabsTrigger value='overview' className='gap-1.5'>
              <Activity className='size-4' aria-hidden='true' />
              运行概览
            </TabsTrigger>
            <TabsTrigger value='account' className='gap-1.5'>
              <KeyRound className='size-4' aria-hidden='true' />
              账号与授权
            </TabsTrigger>
            <TabsTrigger value='network' className='gap-1.5'>
              <Network className='size-4' aria-hidden='true' />
              网络与调度
            </TabsTrigger>
          </TabsList>

          {/* 1. 运行概览 */}
          <TabsContent value='overview' className='pt-4'>
            <div className='grid grid-cols-1 gap-4 lg:grid-cols-2'>
              <section className='min-w-0 rounded-xl border bg-card p-5'>
                <div className='mb-4 flex min-h-8 items-center justify-between gap-2'>
                  <h2 className='text-[17px] font-semibold'>健康检查</h2>
                  <Button
                    type='button'
                    variant='ghost'
                    size='sm'
                    className='h-8 gap-1.5 px-2 text-xs text-[color:var(--select-fg)] hover:bg-[color:var(--select-surface)] hover:text-[color:var(--select-fg)]'
                    onClick={(event) =>
                      openModal('diagnostics', event.currentTarget)
                    }
                  >
                    <Activity className='size-3.5' aria-hidden='true' />
                    查看诊断
                  </Button>
                </div>
                <ul className='divide-y divide-[color:var(--hairline)]'>
                  <li className='flex items-center gap-3 py-3 first:pt-0 last:pb-0'>
                    <span className='grid size-9 shrink-0 place-items-center rounded-md bg-muted text-muted-foreground'>
                      <KeyRound className='size-4' aria-hidden='true' />
                    </span>
                    <div className='min-w-0 flex-1'>
                      <strong className='block text-sm font-semibold'>
                        账号凭据
                      </strong>
                      <p className='mt-0.5 truncate text-xs text-muted-foreground'>
                        {credType === 'none'
                          ? '未绑定凭据'
                          : `${gpt ? 'Codex OAuth' : credTypeLabel(credType)} · ${slotRawEmail(vm) || '未绑定邮箱'}`}
                      </p>
                    </div>
                    <StatusMark tone={accountStatus(vm)} variant='pill' />
                  </li>
                  <li className='flex items-center gap-3 py-3 first:pt-0 last:pb-0'>
                    <span className='grid size-9 shrink-0 place-items-center rounded-md bg-muted text-muted-foreground'>
                      <Gauge className='size-4' aria-hidden='true' />
                    </span>
                    <div className='min-w-0 flex-1'>
                      <strong className='block text-sm font-semibold'>
                        调度容量
                      </strong>
                      <p className='mt-0.5 truncate text-xs text-muted-foreground tabular-nums'>
                        {gpt
                          ? `在途请求 ${requesting} / ${vm.max_concurrency ?? '不限'} · 排队 ${queued}`
                          : `会话占位 ${occ?.used ?? '—'} / ${occ?.max ?? '不限'} · 排队 ${queued}`}
                      </p>
                    </div>
                    <StatusMark tone={capacityTone} variant='pill' />
                  </li>
                  <li className='flex items-center gap-3 py-3 first:pt-0 last:pb-0'>
                    <span className='grid size-9 shrink-0 place-items-center rounded-md bg-muted text-muted-foreground'>
                      <Route className='size-4' aria-hidden='true' />
                    </span>
                    <div className='min-w-0 flex-1'>
                      <strong className='block text-sm font-semibold'>
                        请求链路
                      </strong>
                      <p className='mt-0.5 truncate text-xs text-muted-foreground tabular-nums'>
                        {gpt
                          ? 'Codex kernel'
                          : kernelRouteLabel(
                              vm.resolved_dataplane,
                              vm.resolved_crag_kernel_version
                            )}{' '}
                        · {hopReadyText}
                        {proxy.latency_ms != null
                          ? ` · ${proxy.latency_ms} ms`
                          : ''}
                      </p>
                    </div>
                    <StatusMark tone={pathTone} variant='pill' />
                  </li>
                </ul>
              </section>

              <section className='min-w-0 rounded-xl border bg-card p-5'>
                <div className='mb-4 flex min-h-8 items-center justify-between gap-2'>
                  <h2 className='text-[17px] font-semibold'>近期事件</h2>
                  <Button
                    type='button'
                    variant='ghost'
                    size='sm'
                    className='h-8 gap-1.5 px-2 text-xs text-[color:var(--select-fg)] hover:bg-[color:var(--select-surface)] hover:text-[color:var(--select-fg)]'
                    onClick={(event) =>
                      openModal('history', event.currentTarget)
                    }
                  >
                    <History className='size-3.5' aria-hidden='true' />
                    查看历史
                  </Button>
                </div>
                {events.length > 0 ? (
                  <ol className='space-y-4'>
                    {events.slice(0, 4).map((ev, idx, arr) => (
                      <li
                        key={ev.id}
                        className='relative flex items-start gap-3 text-sm'
                      >
                        {idx < arr.length - 1 ? (
                          <span
                            aria-hidden='true'
                            className='absolute top-8 bottom-[-14px] left-[13px] w-px bg-border'
                          />
                        ) : null}
                        <span
                          className={cn(
                            'relative z-[1] grid size-7 shrink-0 place-items-center rounded-full',
                            EVENT_DOT_CLS[ev.tone]
                          )}
                        >
                          <EventIcon kind={ev.kind} />
                        </span>
                        <div className='min-w-0 flex-1'>
                          <strong className='block text-sm font-semibold'>
                            {ev.title}
                          </strong>
                          <p className='mt-0.5 text-xs text-muted-foreground'>
                            {ev.detail}
                          </p>
                        </div>
                        <time className='shrink-0 pt-0.5 text-xs text-muted-foreground tabular-nums'>
                          {ev.timeText}
                        </time>
                      </li>
                    ))}
                  </ol>
                ) : (
                  <p className='py-6 text-center text-xs text-muted-foreground'>
                    暂无近期探测、凭据或诊断时间记录
                  </p>
                )}
              </section>
            </div>
          </TabsContent>

          {/* 2. 账号与授权（forceMount 保留授权草稿，无重复今日卡/探测卡） */}
          <TabsContent
            value='account'
            forceMount
            className='space-y-4 pt-4 data-[state=inactive]:hidden'
          >
            <div className='grid grid-cols-1 gap-4 lg:grid-cols-2'>
              <section className='min-w-0 rounded-xl border bg-card p-5'>
                <div className='mb-3 flex min-h-8 items-center justify-between gap-2'>
                  <h2 className='text-[17px] font-semibold'>账号与授权</h2>
                  {isAdmin ? (
                    <Button
                      type='button'
                      variant='ghost'
                      size='sm'
                      className='h-8 gap-1.5 px-2 text-xs text-[color:var(--select-fg)] hover:bg-[color:var(--select-surface)] hover:text-[color:var(--select-fg)]'
                      onClick={(event) =>
                        openModal('name', event.currentTarget)
                      }
                    >
                      <Pencil className='size-3.5' aria-hidden='true' />
                      编辑名称
                    </Button>
                  ) : null}
                </div>
                <dl className='divide-y divide-[color:var(--hairline)]'>
                  <KvRow label='账号' value={slotRawEmail(vm) || '—'} />
                  <KvRow
                    label='凭据类型'
                    value={credType === 'none' ? '—' : credTypeLabel(credType)}
                  />
                  <KvRow
                    label='凭据有效至'
                    value={
                      <span className='inline-flex items-center gap-1.5'>
                        <StatusMark tone={credExpiry(vm)} variant='pill' />
                        <span>{fmtExpiresAt(vm.expires_at)}</span>
                      </span>
                    }
                  />
                  <KvRow
                    label='订阅到期'
                    value={
                      subExpiry
                        ? `${subExpiry.detailText} · ${subExpiry.source === 'manual' ? '手工' : '凭证'}`
                        : '—'
                    }
                  />
                  {isAdmin ? (
                    <KvRow
                      label='租户'
                      value={`${resolveOwnerUsername(vm.owner_user_id, users.data?.items)} · ${vmOriginLabel(vm.origin)}`}
                    />
                  ) : null}
                </dl>
                <div className='mt-4 flex flex-wrap gap-2'>
                  {perms.credential ? (
                    <Button
                      type='button'
                      size='sm'
                      variant='outline'
                      onClick={(event) =>
                        openModal('reauth', event.currentTarget)
                      }
                    >
                      <KeyRound className='size-4' aria-hidden='true' />
                      重新授权
                    </Button>
                  ) : null}
                  {isAdmin ? (
                    <Button
                      type='button'
                      size='sm'
                      variant='outline'
                      onClick={(event) =>
                        openModal('expiry', event.currentTarget)
                      }
                    >
                      <CalendarClock className='size-4' aria-hidden='true' />
                      编辑到期日
                    </Button>
                  ) : null}
                </div>
              </section>

              <section className='min-w-0 rounded-xl border bg-card p-5'>
                <div className='mb-3 flex min-h-8 items-center justify-between gap-2'>
                  <h2 className='text-[17px] font-semibold'>
                    {gpt
                      ? '套餐与能力'
                      : tier.key !== 'none'
                        ? tier.text
                        : '套餐与能力'}
                  </h2>
                  <Button
                    type='button'
                    variant='ghost'
                    size='sm'
                    className='h-8 gap-1.5 px-2 text-xs text-[color:var(--select-fg)] hover:bg-[color:var(--select-surface)] hover:text-[color:var(--select-fg)]'
                    onClick={(event) => openModal('quota', event.currentTarget)}
                  >
                    <Gauge className='size-3.5' aria-hidden='true' />
                    查看额度
                  </Button>
                </div>
                {gpt ? (
                  <dl className='divide-y divide-[color:var(--hairline)]'>
                    <KvRow label='运行内核' value='Codex kernel' />
                    <KvRow
                      label='模型降级'
                      value={
                        <OpenAiDegradationBadge vm={vm} compact showUnknown />
                      }
                    />
                    <KvRow
                      label='积分余额'
                      value={creditView?.balanceText ?? '—'}
                    />
                    <KvRow
                      label='重置券'
                      value={
                        vm.reset_credits
                          ? `${Math.max(0, Number(vm.reset_credits.available_count) || 0)} 张`
                          : '未查询'
                      }
                    />
                    <KvRow
                      label='活跃对话'
                      value={`${vm.session_active ?? vm.sessions?.active ?? 0} / ${vm.session_max ?? vm.sessions?.max ?? '不限'}`}
                    />
                  </dl>
                ) : (
                  <dl className='divide-y divide-[color:var(--hairline)]'>
                    <KvRow
                      label='推理内核'
                      value={kernelRouteLabel(
                        vm.resolved_dataplane,
                        vm.resolved_crag_kernel_version
                      )}
                    />
                    <KvRow
                      label='调用方式'
                      value={
                        <span className='inline-flex items-center gap-1.5'>
                          <span>
                            {credType === 'none'
                              ? '—'
                              : credTypeLabel(credType)}
                          </span>
                          {perms.credential ? (
                            <AuthSchemeEditor vm={vm} />
                          ) : null}
                        </span>
                      }
                    />
                    {!remote ? (
                      <KvRow
                        label='官方初装'
                        value={
                          officialCc
                            ? vm.official_cc?.hello_ok
                              ? '已完成'
                              : vm.official_cc?.status || '待初装'
                            : '不支持'
                        }
                      />
                    ) : null}
                    <KvRow
                      label='Fable 周额度'
                      value={
                        fable?.usedPct != null
                          ? `已用 ${Math.round(fable.usedPct)}%`
                          : fable?.badgeText || '—'
                      }
                    />
                    <KvRow
                      label='会话占位'
                      value={
                        occ ? `${occ.used ?? '—'} / ${occ.max ?? '不限'}` : '—'
                      }
                    />
                  </dl>
                )}
                <div className='mt-4 flex flex-wrap items-center gap-2'>
                  {perms.credential ? (
                    <Tooltip>
                      <TooltipTrigger asChild>
                        <span tabIndex={canRefreshCred ? undefined : 0}>
                          <Button
                            type='button'
                            size='sm'
                            variant='outline'
                            disabled={!canRefreshCred}
                            loading={busy('/oauth/refresh')}
                            onClick={() => void act('/oauth/refresh', {})}
                          >
                            <RefreshCw className='size-4' aria-hidden='true' />
                            刷新凭据
                          </Button>
                        </span>
                      </TooltipTrigger>
                      {refreshCredBlocked ? (
                        <TooltipContent>{refreshCredBlocked}</TooltipContent>
                      ) : null}
                    </Tooltip>
                  ) : null}
                  {!gpt && perms.credential ? (
                    <ConvertOauthToSetupButton
                      vm={vm}
                      onCommitted={async (_d, _t, what) => {
                        toast.success(what)
                        await refreshAll()
                      }}
                    />
                  ) : null}
                </div>
              </section>
            </div>

            {gpt || !isAdmin || remote ? null : officialCc ? (
              <OfficialCcCard vmId={id} enabled={tab === 'account'} />
            ) : credType !== 'none' ? (
              <p className='text-xs text-muted-foreground'>
                官方 Claude Code 初装仅支持完整 OAuth 凭证，当前槽为{' '}
                {credTypeLabel(credType)}。
              </p>
            ) : null}

            <AllowedModelsCard vm={vm} enabled={tab === 'account'} />

            <CredentialLifecyclePanel
              lifecycle={lifecycle}
              aggregate={data.credential_aggregate ?? vm.credential_aggregate}
              history={data.credential_history ?? vm.credential_history}
              compact
            />
          </TabsContent>

          {/* 3. 网络与调度 */}
          <TabsContent value='network' className='pt-4'>
            <div
              className={cn(
                'grid grid-cols-1 gap-4',
                perms.proxy && 'lg:grid-cols-2'
              )}
            >
              {perms.proxy ? (
                <section className='min-w-0 rounded-xl border bg-card p-5'>
                  <div className='mb-3 flex min-h-8 items-center justify-between gap-2'>
                    <h2 className='text-[17px] font-semibold'>网络出口</h2>
                    {isAdmin ? (
                      <Button
                        type='button'
                        variant='ghost'
                        size='sm'
                        className='h-8 gap-1.5 px-2 text-xs text-[color:var(--select-fg)] hover:bg-[color:var(--select-surface)] hover:text-[color:var(--select-fg)]'
                        onClick={(event) =>
                          openModal('proxy', event.currentTarget)
                        }
                      >
                        <Pencil className='size-3.5' aria-hidden='true' />
                        编辑出口
                      </Button>
                    ) : null}
                  </div>
                  <dl className='divide-y divide-[color:var(--hairline)]'>
                    <KvRow
                      label='代理名称'
                      value={proxy.label || proxyNamedLabel(proxy) || '—'}
                    />
                    <KvRow
                      label='类型'
                      value={
                        boundId
                          ? proxyIsLocal(proxy)
                            ? '本地代理'
                            : 'SOCKS5'
                          : '未绑定'
                      }
                    />
                    <KvRow
                      label='往返延迟'
                      value={
                        proxy.latency_ms != null
                          ? `${proxy.latency_ms} ms`
                          : '—'
                      }
                    />
                    <KvRow
                      label='出口时区'
                      value={proxy.geo?.timezone || '未检测'}
                    />
                    <KvRow
                      label='绑定状态'
                      value={
                        boundId
                          ? proxyStatusLabel(proxy)
                          : vm.has_token
                            ? '缺 SOCKS5'
                            : '未绑定'
                      }
                    />
                  </dl>
                  {isAdmin && boundId ? (
                    <div className='mt-4 flex flex-wrap gap-2'>
                      <Button
                        type='button'
                        size='sm'
                        variant='outline'
                        loading={busy('proxy:probe')}
                        disabled={!!proxy.blocked_reason}
                        onClick={() =>
                          void runJob({
                            key: 'proxy:probe',
                            run: () =>
                              api(`/api/panel/proxies/${boundId}/probe`, {
                                method: 'POST',
                              }),
                            done: () => toast.success('探测完成'),
                          })
                        }
                      >
                        <Activity className='size-4' aria-hidden='true' />
                        探测出口
                      </Button>
                      <Button
                        type='button'
                        size='sm'
                        variant='outline'
                        loading={busy('proxy:geo')}
                        disabled={!!proxy.blocked_reason}
                        onClick={() =>
                          void runJob({
                            key: 'proxy:geo',
                            run: () =>
                              api(`/api/panel/proxies/${boundId}/geo`, {
                                method: 'POST',
                              }),
                            done: (res) => {
                              const geo = (
                                res as {
                                  geo?: {
                                    timezone?: string | null
                                    country?: string | null
                                  }
                                }
                              )?.geo
                              const where = [geo?.country, geo?.timezone]
                                .filter(Boolean)
                                .join(' · ')
                              toast.success(
                                where ? `出口位置 ${where}` : '已检测'
                              )
                            },
                          })
                        }
                      >
                        <Globe className='size-4' aria-hidden='true' />
                        测地理
                      </Button>
                    </div>
                  ) : null}
                </section>
              ) : null}

              <section className='min-w-0 rounded-xl border bg-card p-5'>
                <div className='mb-3 flex min-h-8 items-center justify-between gap-2'>
                  <h2 className='text-[17px] font-semibold'>调度配置</h2>
                </div>
                <VmSchedulingBlock
                  vm={vm}
                  conc={concInfo(vm, undefined, fableCap(undefined))}
                  rpm={rpmInfo(vm, acc)}
                />
                <dl className='divide-y divide-[color:var(--hairline)]'>
                  <KvRow label='调度状态' value={scheduleStateLabel(vm)} />
                  <KvRow label='排队请求' value={fmtNum(queued)} />
                </dl>
                {actions.schedule ? (
                  <div className='mt-4 flex flex-wrap gap-2'>
                    {schedProps.schedulable ? (
                      <Button
                        type='button'
                        size='sm'
                        variant='destructive-outline'
                        onClick={() => setConfirmPauseSched(true)}
                      >
                        <Power className='size-4' aria-hidden='true' />
                        停用调度
                      </Button>
                    ) : (
                      <Button
                        type='button'
                        size='sm'
                        variant='outline'
                        loading={toggleSched.isPending}
                        onClick={() => toggleSched.mutate(true)}
                      >
                        <Power className='size-4' aria-hidden='true' />
                        启用调度
                      </Button>
                    )}
                  </div>
                ) : null}
              </section>
            </div>
          </TabsContent>
        </Tabs>

        {/* 统计弹窗 & 更多弹窗（常驻 Dialog 外壳以便关闭时平滑还原焦点） */}
        <Dialog
          open={modal === 'stats'}
          onOpenChange={(open) => !open && setModal(null)}
        >
          <DialogContent
            className='flex max-h-[90dvh] flex-col gap-3 p-4 sm:max-h-[92vh] sm:max-w-4xl sm:p-6'
            onCloseAutoFocus={restoreDialogFocus(returnFocusRef)}
          >
            <DialogHeader>
              <DialogTitle className='flex items-center gap-2 text-base'>
                查看统计 <SlotIdentity vm={vm} compact showSlotCode />
              </DialogTitle>
              <DialogDescription className='sr-only'>
                近 30 天用量、费用与分布
              </DialogDescription>
            </DialogHeader>
            <div className='-me-3 min-h-0 flex-1 overflow-y-auto pe-3'>
              <Suspense fallback={<p role='status'>正在加载统计…</p>}>
                <StatsBody vm={vm} />
              </Suspense>
            </div>
          </DialogContent>
        </Dialog>

        {isAdmin && (
          <DetailHeavyDialogs
            desktopSupported={desktopSupported}
            onSwitchToReauth={
              perms.credential ? () => setModal('reauth') : undefined
            }
            modal={isHeavyModal(modal) ? modal : null}
            onClose={() => setModal(null)}
            returnFocusRef={returnFocusRef}
            vm={vm}
            kernel={kernel}
            proxy={proxy}
            seed={seed.data}
            seedError={seed.isError ? seed.error.message : null}
            seedDebug={seedDebug}
            onSeedDebug={setSeedDebug}
            seedUploadLog={seedUploadLog.data}
            seedUploadLoading={seedUploadLog.isPending && seedDebug}
            seedUploadError={
              seedUploadLog.isError ? seedUploadLog.error.message : null
            }
            onSaveSeed={(next) => saveSeed.mutateAsync(next)}
            savingSeed={saveSeed.isPending}
            savingTimezone={saveTimezone.isPending}
            onTimezoneSave={(timezone) => saveTimezone.mutate({ timezone })}
            onTimezoneFollowProxy={() =>
              saveTimezone.mutate({ timezone_follow_proxy: true })
            }
            onAction={act}
            busy={busy}
            onRefresh={() => void refreshAll()}
            onReset={() => {
              setModal(null)
              setResetInput('')
              setConfirmReset(true)
            }}
            onDelete={() => {
              setModal(null)
              setConfirmDel(true)
            }}
          />
        )}

        <DetailMoreDialogs
          modal={
            modal != null && modal !== 'stats' && !isHeavyModal(modal)
              ? modal
              : null
          }
          onClose={() =>
            setModal((current) => (current === modal ? null : current))
          }
          onSwitchModal={(next) => setModal(next)}
          returnFocusRef={returnFocusRef}
          vm={vm}
          detail={data}
          proxy={proxy}
          now={now}
          perms={perms}
          canRecover={canRecover}
          canResetCircuit={actions.recover}
          desktopSupported={desktopSupported}
          events={events}
          lifecycle={lifecycle}
          aggregate={data.credential_aggregate ?? vm.credential_aggregate}
          history={data.credential_history ?? vm.credential_history}
          savingName={saveName.isPending}
          onSaveName={(name) => saveName.mutate(name)}
          onAction={act}
          busy={busy}
          boundId={boundId}
          freeProxies={free}
          poolProxies={pool}
          bindTarget={bindTarget}
          onBindIdChange={setBindId}
          onProxyJob={(key, path, body, msg) =>
            runJob({
              key,
              run: () =>
                api(path, { method: 'POST', body: JSON.stringify(body) }),
              done: () => toast.success(msg),
            })
          }
          onGeoJob={() =>
            void runJob({
              key: 'proxy:geo',
              run: () =>
                api(`/api/panel/proxies/${boundId}/geo`, {
                  method: 'POST',
                }),
              done: (res) => {
                const geo = (
                  res as {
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
          testChat={testChat}
        />

        {/* 危险操作确认框（同步挂载，保焦点且不依赖 autoFocus） */}
        <ConfirmDialog
          open={confirmPauseSched}
          onOpenChange={setConfirmPauseSched}
          title='停用调度'
          desc={`停用 ${vm.id} 调度后，该槽位将不再接收新请求，已在进行中的请求不受影响。`}
          confirmText='停用调度'
          destructive
          isLoading={toggleSched.isPending}
          handleConfirm={() => toggleSched.mutate(false)}
        />

        <ConfirmDialog
          open={confirmStop}
          onOpenChange={setConfirmStop}
          title='关闭槽位'
          desc={`将对 ${vm.id} 执行关机并同时关闭调度，正在进行的请求会被中断。`}
          confirmText='关闭槽位'
          destructive
          isLoading={busy('/stop')}
          returnFocusRef={returnFocusRef}
          handleConfirm={() => void act('/stop')}
        />

        <ConfirmDialog
          open={confirmClearRestriction}
          onOpenChange={setConfirmClearRestriction}
          title='清除冷却 / 熔断'
          desc={`清除 ${vm.id} 当前冷却或熔断限制并恢复调度。`}
          confirmText='确认清除'
          destructive
          isLoading={clearRestrictionMut.isPending}
          returnFocusRef={returnFocusRef}
          handleConfirm={() => clearRestrictionMut.mutate()}
        />

        <ConfirmDialog
          open={forceReconcileOpen}
          onOpenChange={(open) => {
            if (!open && refreshClaudeQuota.isPending) return
            setForceReconcileOpen(open)
          }}
          title='确认按官方用量校准'
          desc={
            <div className='space-y-1 text-xs'>
              <p>以下窗口当前展示更高值，强制校准将覆盖为官方当前返回值：</p>
              {retainedWindows.map((item) => (
                <p key={item.window} className='font-mono'>
                  {item.window.toUpperCase()}：当前{' '}
                  {formatQuotaRatioPct(item.retained_utilization)} → 官方{' '}
                  {formatQuotaRatioPct(item.official_utilization)}
                </p>
              ))}
            </div>
          }
          confirmText='确认校准'
          destructive
          isLoading={refreshClaudeQuota.isPending}
          handleConfirm={() => refreshClaudeQuota.mutate(true)}
        />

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
          initialFocusRef={deleteInputRef}
          returnFocusRef={returnFocusRef}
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
                ref={deleteInputRef}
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
          initialFocusRef={resetInputRef}
          returnFocusRef={returnFocusRef}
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
            ref={resetInputRef}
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
    </main>
  )
}
