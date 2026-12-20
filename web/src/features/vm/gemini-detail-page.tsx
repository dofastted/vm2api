import {
  lazy,
  Suspense,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import {
  Link,
  useBlocker,
  useNavigate,
  useParams,
  useSearch,
} from '@tanstack/react-router'
import Gemini from '@lobehub/icons/es/Gemini/components/Color'
import {
  Activity,
  CircleX,
  Copy,
  Fingerprint,
  KeyRound,
  Monitor,
  MoreHorizontal,
  Network,
  Play,
  Power,
  RefreshCw,
  Trash2,
} from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { copyText } from '@/lib/clipboard'
import { geminiPlanLabel } from '@/lib/gemini-plan'
import { slotCodeOf } from '@/lib/vm-kind'
import { poolStatus } from '@/lib/vm-status'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { QueryGate } from '@/components/query-gate'
import { StatusMark } from '@/components/status-mark'
import { meQueryOptions } from '@/features/auth/queries'
import { GeminiRedeemDialog } from '@/features/billing/gemini-redeem-dialog'
import type { GeminiOAuthImportPayload } from '@/features/import/gemini-account-import'
import {
  AntigravityUsage,
  cragLicenseSeatActionBlocked,
  EnvironmentData,
  GeminiBasicPrefs,
  GeminiTerminal,
} from '@/features/import/gemini-account-panels'
import {
  type GeminiEnvironment,
  type GeminiInventory,
  GeminiOperationError,
  GeminiReauthPanel,
} from '@/features/import/gemini-environments'
import {
  classifyGeoSource,
  formatGeminiGeoLocation,
} from '@/features/import/gemini-identity-section'
import {
  enableGeminiEnvironment,
  fetchGeminiCredentialJson,
  GEMINI_INVENTORY_KEY,
  GEMINI_ROOT,
  geminiInventoryOptions,
  geminiProxyAddress,
  geminiProxyOptions,
  geminiResource,
  geminiSeats,
  GeminiWriteContext,
  probeGeminiEnvironmentUsage,
  triggerGeminiCredentialJsonDownload,
  useGeminiBusy,
  useGeminiMutation,
  useGeminiWrite,
} from '@/features/import/gemini-operations'
import {
  GeminiProxyBindingStatus,
  GeminiProxyPanel,
} from '@/features/import/gemini-proxy-panel'
import {
  GeminiStartupStatus,
  OAUTH_ISSUES,
} from '@/features/import/gemini-startup-status'
import { dashboardQueryOptions } from '@/features/overview/queries'
import {
  GoogleAiPlanAccountCard,
  type GoogleAiPlanCredentialStatus,
  googleAiPlanStatusQueryOptions,
  isGoogleAiPlanUnsupported,
} from '@/features/settings/google-ai-plan-section'
import { clearVmRestriction } from './clear-restriction'
import { VmDetailSkeleton } from './detail-skeleton'
import { GeminiDeleteDialog } from './gemini-delete-dialog'
import { GeminiMetrics, GeminiOverview } from './gemini-detail-summary'
import { geminiCapacity, geminiPayloadReady, geminiSlot } from './gemini-slot'
import { vmSchedulableProps } from './schedulable-switch'
import { reauthorizeGeminiWithRt, useGeminiWrites } from './use-gemini-writes'
import { usePoolSeatStream } from './use-pool-seat-stream'
import { useSessionPanel } from './use-session-panel'
import { batchActionPermissions } from './vm-action-permissions'
import { VmConfirmDialog } from './vm-confirm-dialog'
import { VmDialog } from './vm-dialog'
import { VmDialogActions } from './vm-dialog-actions'
import { VmOwnerAdminCard } from './vm-owner-admin-card'
import { VmPackageDialog } from './vm-package-dialog'
import { vmPermsFor } from './vm-perms'
import { VmSeats } from './vm-rack-blade'
import { geminiSnapshotStale } from './vm-stats-model'

const GeminiTestPanel = lazy(() =>
  import('@/features/import/gemini-test-panel').then((m) => ({
    default: m.GeminiTestPanel,
  }))
)
const StatsBody = lazy(() =>
  import('./vm-stats-dialog').then((m) => ({ default: m.StatsBody }))
)

type Entry = 'test' | 'proxy' | 'reauth'
type Modal =
  | Entry
  | 'prefs'
  | 'plan'
  | 'json'
  | 'stats'
  | 'package'
  | 'maintenance'
  | 'subscription'
  | 'owner'
  | 'delete'
  | 'release'
  | 'disable'
  | 'pause'
  | 'recover'
type Operation =
  | 'usage'
  | 'refresh'
  | 'sync'
  | 'bind'
  | 'release'
  | 'disable'
  | 'enable'
  | 'pause'
  | 'resume'
  | 'recover'
  | 'json'

function terminalEscape(event: KeyboardEvent) {
  if (
    event.target instanceof HTMLTextAreaElement &&
    event.target.closest(
      '[data-gemini-terminal], [data-gemini-cli-login] .xterm'
    )
  )
    event.preventDefault()
}

const confirmations = {
  release: [
    '释放 CRAG 授权名额',
    '释放当前宿主授权名额后，需重新绑定才能使用 CRAGGemini 推理。',
  ],
  disable: ['停用环境', '环境将退出调度，启用后才可恢复使用。'],
  pause: ['停用调度', '暂停分配新请求，已在进行中的请求不受影响。'],
  recover: [
    '清除冷却 / 熔断',
    '清除当前限制并尝试恢复调度。上游仍可能拒绝请求。',
  ],
} as const

const operationLabels = {
  usage: '刷新额度',
  refresh: '刷新数据',
  sync: '同步宿主订阅',
  bind: '绑定 CRAG 授权名额',
  release: '释放 CRAG 授权名额',
  enable: '启用环境',
  disable: '停用环境',
  pause: '停用调度',
  resume: '启用调度',
  recover: '清除冷却 / 熔断',
  json: undefined, // 只读下载
} satisfies Record<Operation, string | undefined>

function GeminiPlan({
  id,
  credential,
  onRegularReauth,
}: {
  id: string
  credential?: GoogleAiPlanCredentialStatus
  onRegularReauth?: () => void
}) {
  const begin = useGeminiWrite()
  const pending = useRef(false)
  const [saving, setSaving] = useState(false)
  const [unbind, setUnbind] = useState<{
    credential?: GoogleAiPlanCredentialStatus
    perform: () => Promise<boolean>
  } | null>(null)
  const [unbinding, setUnbinding] = useState(false)
  const changed = Boolean(
    unbind &&
    (!credential?.bound ||
      credential.email !== unbind.credential?.email ||
      credential.updated_at_ms !== unbind.credential?.updated_at_ms)
  )
  useEffect(() => {
    if (!changed || unbinding) return
    setUnbind(null)
    toast.warning('官方凭证已变化，请核对后重新解绑。')
  }, [changed, unbinding])
  return (
    <>
      <div
        onClickCapture={(event) => {
          // 账号卡的 busyAction 要到下一次渲染才会禁用操作。
          if (
            pending.current &&
            event.target instanceof Element &&
            event.target.closest('button')
          )
            event.stopPropagation()
        }}
      >
        <GoogleAiPlanAccountCard
          envId={id}
          onRegularReauth={onRegularReauth}
          beginWrite={(action) => {
            pending.current = true
            setSaving(true)
            const finish = begin?.(action)
            return (result) => {
              pending.current = false
              setSaving(false)
              finish?.(result)
            }
          }}
          onRequestUnbind={({ perform }) => setUnbind({ credential, perform })}
        />
      </div>
      <VmDialogActions pending={saving && !unbinding}>{null}</VmDialogActions>
      <ConfirmDialog
        open={!!unbind}
        onOpenChange={(next) => {
          if (!next && !pending.current) setUnbind(null)
        }}
        title={`解绑 Google AI Plan OAuth（${id}）`}
        desc={`清除 ${id} 本地 OAuth 凭证与 DPoP 密钥；解绑后官方转发不可用，需重新授权。`}
        confirmText='确认解绑 OAuth'
        destructive
        disabled={changed}
        isLoading={unbinding}
        handleConfirm={async () => {
          if (!unbind || changed || pending.current) return
          setUnbinding(true)
          try {
            if (await unbind.perform()) setUnbind(null)
          } finally {
            setUnbinding(false)
          }
        }}
      />
    </>
  )
}

export function GeminiDetailPage() {
  const from = '/_authenticated/vm/gemini/$id'
  const { id } = useParams({ from })
  const { action } = useSearch({ from })
  return <GeminiDetail key={id} id={id} action={action} />
}

export function GeminiDetail({ id, action }: { id: string; action?: Entry }) {
  const writes = useGeminiWrites(id)
  const me = useQuery(meQueryOptions())
  const perms = vmPermsFor(me.data?.role)
  const inventory = useQuery({
    ...geminiInventoryOptions(),
    enabled: perms.admin,
  })
  const host = inventory.data
  const env = host?.environments?.find((item) => item.id === id)
  useEffect(() => {
    document.title = `${(perms.admin && env?.name) || 'Gemini 宿主环境'} · vm2api`
  }, [env?.name, perms.admin])
  return (
    <main
      id='main-content'
      tabIndex={-1}
      onBlurCapture={({ target, relatedTarget }) => {
        // 页内表单和经 Portal 挂载的面板共用此边界。确认框与 VmDialog 自行管理焦点。
        if (
          relatedTarget ||
          !target.matches(':disabled') ||
          target.closest('[role=alertdialog], [role=dialog][aria-busy=true]')
        )
          return
        target.parentElement
          ?.closest<HTMLElement>('[tabindex="-1"]')
          ?.focus({ preventScroll: true })
      }}
      data-layout='auto'
      className='mx-auto w-full max-w-[1160px] min-w-0 space-y-5 px-3 pt-4 pb-6 [overflow-wrap:anywhere] outline-none sm:px-4 sm:pt-6'
    >
      <Button variant='ghost' size='sm' className='h-8 gap-1.5 px-2' asChild>
        <Link to='/vm'>← 虚拟机列表</Link>
      </Button>
      <QueryGate
        loading={me.isPending || (perms.admin && inventory.isPending)}
        error={me.error || (perms.admin && !host ? inventory.error : null)}
        skeleton={<VmDetailSkeleton />}
        onRetry={() => void (me.error ? me.refetch() : inventory.refetch())}
      >
        {!perms.admin ? (
          <h1>仅管理员可查看 Gemini 宿主环境</h1>
        ) : !host?.available || !env ? (
          <section className='space-y-3'>
            <h1>Gemini 环境已删除或不可用。</h1>
            {host && !host.available ? (
              <GeminiStartupStatus inventory={host} />
            ) : null}
            <Button variant='outline' onClick={() => void inventory.refetch()}>
              重试
            </Button>
          </section>
        ) : (
          <GeminiWriteContext.Provider value={writes.begin}>
            <GeminiWorkspace
              key={id}
              writing={writes.pending}
              role={me.data?.role}
              env={env}
              host={host}
              action={action}
              stale={Boolean(host.stale || inventory.isError)}
            />
          </GeminiWriteContext.Provider>
        )}
      </QueryGate>
    </main>
  )
}

function GeminiWorkspace({
  writing,
  role,
  env,
  host,
  action,
  stale,
}: {
  writing: boolean
  role?: string
  env: GeminiEnvironment
  host: GeminiInventory
  action?: Entry
  stale: boolean
}) {
  const client = useQueryClient()
  const navigate = useNavigate()
  const now = useNow(60_000)
  const busy = useGeminiBusy()
  const proxies = useQuery(geminiProxyOptions)
  const proxy = proxies.data?.proxies?.find((item) => item.id === env.proxy_id)
  const seats = geminiSeats(
    proxies.data?.config?.bind_limit_gemini,
    host.environments
  )
  const vm = geminiSlot(env, host, undefined, now)
  const { id } = env
  const perms = vmPermsFor(role)
  const actions = batchActionPermissions(role)
  const oauth = env.auth_method === 'oauth'
  const authorized = env.auth_state === 'authorized'
  const reauthRequired = env.auth_state === 'reauth_required'
  const disabled = env.auth_state === 'disabled'
  const needsAuth =
    oauth &&
    perms.credential &&
    !disabled &&
    (!authorized || Boolean(env.oauth_imported))
  const reauthLabel = env.oauth_imported
    ? '完成官方 Google 授权'
    : authorized || reauthRequired
      ? '重新授权'
      : 'Google 授权'
  const proxyReady = Boolean(env.proxy_id) && env.proxy_ready !== false
  const payloadReady = geminiPayloadReady(host)
  const planStatus = useQuery(googleAiPlanStatusQueryOptions())
  const planSupported =
    planStatus.isSuccess &&
    planStatus.data != null &&
    planStatus.data.ok !== false &&
    !isGoogleAiPlanUnsupported(planStatus.data)
  const runtimeIssue = host.oauth_runtime_issue
    ? OAUTH_ISSUES[host.oauth_runtime_issue]
    : null
  const loginIssue =
    runtimeIssue ||
    (!payloadReady && host.payload_state !== 'install_on_create'
      ? '请先安装并激活 Gemini 载荷后再使用 agy CLI 终端授权。'
      : null)
  const subscription = host.payload_mode === 'crag_subscription'
  const sub = host.crag_subscription
  const license = env.crag_license
  const canRelease =
    subscription &&
    oauth &&
    license?.valid &&
    license.scope === 'host' &&
    sub?.reclaim_supported
  const canBind =
    subscription &&
    oauth &&
    !license?.valid &&
    !cragLicenseSeatActionBlocked(license?.code)
  const canTerminal =
    oauth &&
    authorized &&
    !env.oauth_imported &&
    proxyReady &&
    payloadReady &&
    !runtimeIssue
  const canRefresh =
    payloadReady &&
    proxyReady &&
    (authorized || env.auth_state === 'reauth_required')
  const canProbe =
    perms.usageQuery && oauth && authorized && proxyReady && payloadReady
  const canTest =
    perms.test &&
    authorized &&
    proxyReady &&
    payloadReady &&
    (!oauth ||
      (!env.oauth_imported &&
        (license ? license.valid === true : !subscription)))
  const sched = vmSchedulableProps(vm)
  // 调度开关与账号可用性分开上报，操作以手工开关为准。
  const scheduleEnabled = env.schedulable ?? sched.schedulable
  const egress = env.computer_profile?.egress
  const geo = egress?.geo
  const ip = egress?.request_ip_address || egress?.bound_ip
  const [tab, setTab] = useState(
    action === 'proxy'
      ? 'network'
      : action === 'reauth'
        ? 'account'
        : 'overview'
  )
  const [modal, setModal] = useState<Modal | null>(
    action === 'test' && canTest
      ? 'test'
      : action === 'proxy' || (action === 'reauth' && oauth && perms.credential)
        ? action
        : null
  )
  const [confirmedTarget, setConfirmedTarget] = useState('')
  const targetOf = (kind: Modal) => {
    if (kind === 'release' || kind === 'disable')
      return JSON.stringify([
        sub?.host_id,
        license?.scope,
        license?.seat,
        license?.payload_key_id,
      ])
    if (kind === 'recover')
      return JSON.stringify([
        env.restriction?.reason,
        env.restriction?.until,
        env.unschedulable_at,
        env.circuit?.open_until,
      ])
    return ''
  }
  const syncTrigger = useRef<HTMLButtonElement>(null)
  const [prefsDirty, setPrefsDirty] = useState(false)
  const [redeemDirty, setRedeemDirty] = useState(false)
  const dirty = prefsDirty || redeemDirty
  const leave = useBlocker({
    disabled: !dirty || writing,
    enableBeforeUnload: dirty,
    withResolver: true,
    shouldBlockFn: ({ current, next }) => current.pathname !== next.pathname,
  })
  const [jump, setJump] = useState<'account' | 'quota' | null>(null)
  const authTrigger = useRef<HTMLButtonElement>(null)
  const [authSession, setAuthSession] = useState(modal === 'reauth')
  const proxyTrigger = useRef<HTMLButtonElement>(null)
  const account = useRef<HTMLElement>(null)
  const quota = useRef<HTMLElement>(null)
  const more = useRef<HTMLButtonElement>(null)
  const test = useRef<HTMLButtonElement>(null)
  const trigger = useRef<HTMLElement | null>(null)
  const open = (next: Modal, from?: HTMLElement) => {
    setConfirmedTarget(targetOf(next))
    trigger.current = from ?? more.current
    if (next === 'reauth') setAuthSession(true)
    if (!operation.isPending) operation.reset()
    setModal(next)
  }
  const close = () => setModal(null)
  // 还焦时库存可能已移除页头或概览的入口。直达授权时回账号区。
  const authReturn = {
    get current() {
      const source = trigger.current ?? authTrigger.current
      return source?.isConnected ? source : more.current
    },
  }
  usePoolSeatStream()
  useLayoutEffect(() => {
    if (!jump) return
    const target = jump === 'account' ? account.current : quota.current
    target?.focus({ preventScroll: true })
    target?.scrollIntoView({ block: 'start' })
    setJump(null)
  }, [jump])
  const showAccount = (area: 'account' | 'quota') => {
    setTab('account')
    setJump(area)
  }
  const refresh = () =>
    client.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
  const login = useGeminiMutation({
    write: 'RT 重新授权',
    mutationFn: (value: GeminiOAuthImportPayload) =>
      reauthorizeGeminiWithRt(id, value),
    onSettled: refresh,
    onSuccess: () => toast.success('已通过 RT 完成重新授权'),
  })
  const operation = useGeminiMutation({
    write: (kind: Operation) => operationLabels[kind],
    mutationFn: async (kind: Operation) => {
      const post = (path: string) =>
        api(`${geminiResource(id)}/${path}`, { method: 'POST' })
      switch (kind) {
        case 'json': {
          const payload = await fetchGeminiCredentialJson(id)
          const file = triggerGeminiCredentialJsonDownload(payload, id)
          toast.success(
            `已下载原始 JSON（${payload.has_refresh_token ? '含' : '不含'} RT）：${file}`
          )
          return
        }
        case 'usage':
          await probeGeminiEnvironmentUsage(id)
          break
        case 'sync':
          await api(`${GEMINI_ROOT}/crag-subscription/sync`, { method: 'POST' })
          break
        case 'bind':
        case 'release':
          await post(`crag-license/${kind}`)
          break
        case 'enable':
          await enableGeminiEnvironment(id)
          break
        case 'pause':
        case 'resume':
          await api(`${geminiResource(id)}/schedulable`, {
            method: 'POST',
            body: JSON.stringify({ schedulable: kind === 'resume' }),
          })
          break
        case 'recover':
          await clearVmRestriction(vm)
          break
        case 'refresh':
        case 'disable':
          await post(kind)
          break
      }
    },
    onSuccess: (_, kind) => {
      if (kind === 'json') return
      toast.success(
        kind === 'usage' ? '已通过 agy /usage 更新额度' : 'Gemini 环境已更新'
      )
    },
    onSettled: async (_, __, kind) => {
      if (kind !== 'json')
        await Promise.all([
          refresh(),
          client.invalidateQueries({
            queryKey: dashboardQueryOptions().queryKey,
          }),
        ])
    },
  })
  // 失效查询刷新完毕、触发按钮解除禁用后，再关闭确认框并还焦。
  const run = (kind: Operation) =>
    operation.mutate(kind, {
      onSuccess: () =>
        setModal((current) => (current === kind ? null : current)),
    })
  const confirm =
    modal && modal in confirmations
      ? (modal as keyof typeof confirmations)
      : null
  const releaseNotice =
    confirm === 'disable' && subscription && oauth && license?.scope === 'host'
      ? '停用时将尝试释放宿主授权名额。若已释放，恢复推理需有效订阅并重新绑定名额。'
      : ''
  const testing = useSessionPanel(
    <Suspense fallback={<p role='status'>正在加载测试表单…</p>}>
      <GeminiTestPanel
        key={env.proxy_id}
        environment={env}
        blocked={!canTest}
      />
    </Suspense>
  )
  const terminal = useSessionPanel(
    canTerminal ? (
      <GeminiTerminal key={env.proxy_id} environmentId={id} busy={busy} />
    ) : null
  )
  const owner = useSessionPanel(<VmOwnerAdminCard vm={vm} />)
  const canConfirm = {
    release: canRelease,
    disable: !disabled,
    pause: actions.schedule && scheduleEnabled && !disabled,
    recover:
      actions.recover &&
      !disabled &&
      (sched.restricted || vm.unschedulable_text),
  }
  const invalidConfirmation = Boolean(
    confirm && (!canConfirm[confirm] || confirmedTarget !== targetOf(confirm))
  )
  useEffect(() => {
    if (!invalidConfirmation || operation.isPending) return
    setModal(null)
    toast.warning('环境状态已变化，请核对后重新操作。')
  }, [invalidConfirmation, operation.isPending])
  const snapshotStale = stale || geminiSnapshotStale(env)
  const scheduling =
    env.schedulable == null
      ? '调度状态未知'
      : env.schedulable
        ? '调度已开启'
        : '调度已关闭'
  const error = operation.error ? (
    <GeminiOperationError error={operation.error} />
  ) : null
  return (
    <>
      <header
        tabIndex={-1}
        className='flex flex-wrap items-start justify-between gap-4'
      >
        <div className='flex min-w-0 items-center gap-4'>
          <span
            aria-hidden
            className='grid size-12 shrink-0 place-items-center rounded-xl bg-[color:var(--tier-gemini-surface-hover)]'
          >
            <Gemini size={28} />
          </span>
          <div className='min-w-0'>
            <div className='flex flex-wrap items-center gap-2.5'>
              <h1 className='text-2xl font-bold tracking-tight sm:text-[28px]'>
                {env.name || id}
              </h1>
              {snapshotStale ? (
                <span role='status'>
                  {stale ? '宿主数据已过期' : '额度快照待刷新'}
                </span>
              ) : (
                <StatusMark tone={poolStatus(vm)} variant='pill' />
              )}
            </div>
            <div className='mt-1 flex flex-wrap items-center gap-x-3 gap-y-1 text-[13px] text-muted-foreground'>
              <span className='inline-flex min-w-0 items-center gap-1'>
                <code>{id}</code>
                <Button
                  variant='ghost'
                  size='icon'
                  aria-label='复制槽位 ID'
                  title='复制槽位 ID'
                  className='size-7 pointer-coarse:size-11'
                  onClick={async () => {
                    if (await copyText(id)) toast.success('已复制槽位 ID')
                    else toast.error('复制失败，请手动复制')
                  }}
                >
                  <Copy aria-hidden />
                </Button>
              </span>
              {slotCodeOf(vm) && slotCodeOf(vm) !== id ? (
                <span>{slotCodeOf(vm)}</span>
              ) : null}
              <span>
                {oauth
                  ? geminiPlanLabel(env.account) || 'Google OAuth'
                  : 'API Key'}
              </span>
              <span>Gemini 宿主环境 · {disabled ? '已停用' : scheduling}</span>
            </div>
          </div>
        </div>
        <div className='flex flex-wrap items-center gap-2'>
          {needsAuth ? (
            <Button onClick={(e) => open('reauth', e?.currentTarget)}>
              <KeyRound aria-hidden />
              {reauthLabel}
            </Button>
          ) : null}
          {canTest ? (
            <Button ref={test} onClick={(e) => open('test', e.currentTarget)}>
              <Play aria-hidden />
              测试连接
            </Button>
          ) : null}
          {canProbe ? (
            <Button
              variant='outline'
              disabled={busy}
              loading={operation.isPending && operation.variables === 'usage'}
              title='探测额度 (agy /usage)'
              onClick={() => run('usage')}
            >
              <RefreshCw aria-hidden />
              刷新额度
            </Button>
          ) : null}
          <DropdownMenu>
            <DropdownMenuTrigger asChild>
              <Button ref={more} variant='outline'>
                <MoreHorizontal aria-hidden />
                更多操作
              </Button>
            </DropdownMenuTrigger>
            <DropdownMenuContent
              align='end'
              className='max-h-[65dvh] w-56 overflow-y-auto'
              onCloseAutoFocus={(event) => {
                if (modal) event.preventDefault()
              }}
            >
              <DropdownMenuItem onSelect={() => open('prefs')}>
                编辑名称与调度
              </DropdownMenuItem>
              <DropdownMenuItem onSelect={() => open('owner')}>
                管理归属
              </DropdownMenuItem>
              <DropdownMenuItem onSelect={() => open('package')}>
                导出完整包
              </DropdownMenuItem>
              {oauth ? (
                <DropdownMenuItem disabled={busy} onSelect={() => open('json')}>
                  <Fingerprint aria-hidden />
                  下载原始 JSON（含凭据）
                </DropdownMenuItem>
              ) : null}
              {canTerminal || geo || ip ? (
                <DropdownMenuItem onSelect={() => open('maintenance')}>
                  <Monitor />
                  查看运行维护{canTerminal ? '与终端' : ''}
                </DropdownMenuItem>
              ) : null}
              {planSupported ? (
                <DropdownMenuItem onSelect={() => open('plan')}>
                  编辑转发链路
                </DropdownMenuItem>
              ) : null}
              {subscription || host.payload_state === 'awaiting_redemption' ? (
                <DropdownMenuItem onSelect={() => open('subscription')}>
                  管理宿主订阅
                </DropdownMenuItem>
              ) : null}
              {disabled ? (
                <DropdownMenuItem
                  disabled={busy}
                  onSelect={() => run('enable')}
                >
                  启用环境
                </DropdownMenuItem>
              ) : null}
              <DropdownMenuSeparator />
              {actions.recover &&
              !disabled &&
              (sched.restricted || vm.unschedulable_text) ? (
                <DropdownMenuItem onSelect={() => open('recover')}>
                  清除冷却 / 熔断
                </DropdownMenuItem>
              ) : null}
              {canRelease ? (
                <DropdownMenuItem
                  variant='destructive'
                  onSelect={() => open('release')}
                >
                  <CircleX aria-hidden />
                  释放 CRAG 授权名额
                </DropdownMenuItem>
              ) : null}
              {!disabled ? (
                <DropdownMenuItem
                  variant='destructive'
                  onSelect={() => open('disable')}
                >
                  <Power />
                  停用环境
                </DropdownMenuItem>
              ) : null}
              {actions.delete && perms.remove ? (
                <DropdownMenuItem
                  variant='destructive'
                  onSelect={() => open('delete')}
                >
                  <Trash2 />
                  删除环境
                </DropdownMenuItem>
              ) : null}
            </DropdownMenuContent>
          </DropdownMenu>
        </div>
      </header>
      {!confirm && modal !== 'subscription' && modal !== 'json' ? error : null}
      {planSupported ? (
        <VmDialog
          vm={vm}
          title='编辑转发链路'
          wide
          keepAlive
          open={modal === 'plan'}
          onOpenChange={close}
          returnFocusRef={more}
        >
          <GeminiPlan
            id={id}
            credential={planStatus.data?.accounts?.[id]?.credential}
            onRegularReauth={
              oauth && perms.credential ? () => open('reauth') : undefined
            }
          />
        </VmDialog>
      ) : null}
      <GeminiMetrics
        env={env}
        now={now}
        stale={snapshotStale}
        onQuota={() => showAccount('quota')}
        onStats={(el) => open('stats', el)}
      />
      <Tabs value={tab} onValueChange={setTab} className='min-w-0'>
        <TabsList
          aria-label='Gemini 环境详情'
          className='w-full justify-start sm:w-fit'
        >
          <TabsTrigger value='overview'>
            <Activity className='hidden sm:block' />
            运行概览
          </TabsTrigger>
          <TabsTrigger value='account'>
            <KeyRound className='hidden sm:block' />
            账号与授权
          </TabsTrigger>
          <TabsTrigger value='network'>
            <Network className='hidden sm:block' />
            网络与调度
          </TabsTrigger>
        </TabsList>
        <TabsContent value='overview' className='pt-4'>
          <GeminiOverview
            vm={vm}
            env={env}
            stale={snapshotStale}
            onAccount={() => showAccount('account')}
            onReauth={
              needsAuth ? (e) => open('reauth', e?.currentTarget) : undefined
            }
            reauthLabel={reauthLabel}
          />
        </TabsContent>
        <TabsContent
          value='account'
          forceMount
          className='space-y-4 pt-4 data-[state=inactive]:hidden'
        >
          <section
            tabIndex={-1}
            ref={account}
            className='scroll-mt-16 space-y-4 rounded-xl border bg-card p-5'
          >
            <h2 className='text-[17px] font-semibold'>账号与授权</h2>
            <GeminiStartupStatus inventory={host} />
            {reauthRequired && oauth && perms.credential ? (
              <p
                role='status'
                data-gemini-reauth-banner=''
                className='rounded-md border border-destructive/35 bg-destructive/5 px-3 py-2 text-xs text-destructive'
              >
                当前账号 OAuth 凭据已失效，请点击下方「{reauthLabel}」通过 agy
                CLI 终端或 RT / JSON 完成常规 Antigravity / CRAGGemini
                重新授权。
              </p>
            ) : null}
            <div className='flex flex-wrap gap-2'>
              {oauth && perms.credential ? (
                <Button
                  ref={authTrigger}
                  variant={needsAuth ? 'default' : 'outline'}
                  size='sm'
                  onClick={(e) => open('reauth', e.currentTarget)}
                >
                  <KeyRound aria-hidden />
                  {reauthLabel}
                </Button>
              ) : null}
              {canRefresh ? (
                <Button
                  variant='outline'
                  size='sm'
                  disabled={busy}
                  onClick={() => run('refresh')}
                >
                  刷新数据
                </Button>
              ) : null}
              {subscription && sub?.sync_pending ? (
                <Button
                  variant='outline'
                  size='sm'
                  disabled={busy}
                  onClick={() => run('sync')}
                >
                  继续同步订阅
                </Button>
              ) : null}
              {canBind ? (
                <Button
                  variant='outline'
                  size='sm'
                  disabled={busy || !sub?.active || !payloadReady}
                  onClick={() => run('bind')}
                >
                  {license?.code && license.code !== 'license_required'
                    ? '重新绑定 CRAG 授权名额'
                    : '绑定 CRAG 授权名额'}
                </Button>
              ) : null}
            </div>
            <EnvironmentData environment={env} proxy={proxy} now={now} />
          </section>
          <section
            ref={quota}
            tabIndex={-1}
            className='scroll-mt-16 rounded-xl border bg-card p-5'
          >
            <AntigravityUsage environment={env} stale={snapshotStale} />
          </section>
        </TabsContent>
        <TabsContent
          value='network'
          forceMount
          className='grid grid-cols-1 gap-4 pt-4 data-[state=inactive]:hidden lg:grid-cols-2'
        >
          <section className='min-w-0 space-y-4 rounded-xl border bg-card p-5'>
            <h2 className='text-[17px] font-semibold'>出口代理</h2>
            <p className='text-sm'>
              {(proxy && geminiProxyAddress(proxy)) || env.proxy_id || '未绑定'}{' '}
              · <GeminiProxyBindingStatus environment={env} bound={proxy} />
            </p>
            <Button
              ref={proxyTrigger}
              variant='outline'
              size='sm'
              onClick={() => open('proxy')}
            >
              更换代理
            </Button>
          </section>
          <section
            tabIndex={-1}
            className='min-w-0 space-y-4 rounded-xl border bg-card p-5'
          >
            <h2 className='text-[17px] font-semibold'>基础与调度配置</h2>
            <p className='text-sm'>
              {scheduling} ·{' '}
              {vm.seats_max != null ? (
                <VmSeats vm={{ ...vm, queue_depth: undefined }} />
              ) : (
                `在途 ${geminiCapacity(vm)}`
              )}{' '}
              · 排队 {vm.queue_depth ?? '—'}
            </p>
            <p className='text-sm text-muted-foreground'>
              同级权重（1–100） {env.weight ?? '默认'} ·{' '}
              {env.schedule_level_mode === 'manual' &&
              env.schedule_level != null
                ? `P${env.schedule_level}`
                : '自动'}
            </p>
            <div className='flex flex-wrap gap-2'>
              <Button
                size='sm'
                variant='outline'
                onClick={(e) => open('prefs', e.currentTarget)}
              >
                编辑名称与调度{prefsDirty ? '（未保存）' : ''}
              </Button>
              {actions.schedule && !disabled ? (
                <Button
                  size='sm'
                  variant={scheduleEnabled ? 'destructive-outline' : 'outline'}
                  disabled={busy}
                  onClick={(e) =>
                    scheduleEnabled
                      ? open('pause', e.currentTarget)
                      : run('resume')
                  }
                >
                  <Power />
                  {scheduleEnabled ? '停用调度' : '启用调度'}
                </Button>
              ) : null}
            </div>
          </section>
        </TabsContent>
      </Tabs>
      <VmDialog
        vm={vm}
        title='编辑名称与调度'
        open={modal === 'prefs'}
        keepAlive
        onOpenChange={close}
        returnFocusRef={trigger}
      >
        <GeminiBasicPrefs
          environment={env}
          busy={busy}
          onDirtyChange={setPrefsDirty}
          onSaved={() =>
            setModal((current) => (current === 'prefs' ? null : current))
          }
        />
      </VmDialog>
      <VmDialog
        vm={vm}
        title='更换代理'
        open={modal === 'proxy'}
        keepAlive
        onOpenChange={close}
        returnFocusRef={proxyTrigger}
      >
        <GeminiProxyPanel
          environment={env}
          active={modal === 'proxy'}
          seats={seats}
        />
      </VmDialog>
      {authSession && oauth && perms.credential ? (
        <VmDialog
          vm={vm}
          title='重新授权'
          wide
          keepAlive
          open={modal === 'reauth'}
          onOpenChange={close}
          returnFocusRef={authReturn}
          onEscapeKeyDown={terminalEscape}
        >
          <GeminiReauthPanel
            key={env.proxy_id}
            environmentId={id}
            busy={busy}
            proxyReady={proxyReady}
            oauthAvailable={!loginIssue}
            oauthBlockedReason={loginIssue}
            submittingRt={login.isPending}
            defaultMode={!authorized || env.oauth_imported ? 'oauth' : 'rt'}
            onLoggedIn={() => void refresh()}
            onSubmitRt={(value) =>
              login.mutate(value, {
                onSuccess: () => {
                  // 完成后销毁保活容器，避免旧库存让隐藏面板重新启动 agy。
                  setAuthSession(false)
                  setModal((current) => (current === 'reauth' ? null : current))
                },
              })
            }
          />
          {login.error ? <GeminiOperationError error={login.error} /> : null}
        </VmDialog>
      ) : null}
      <VmDialog
        vm={vm}
        title='下载原始 JSON'
        open={modal === 'json' && oauth}
        onOpenChange={close}
        returnFocusRef={more}
      >
        <p>
          文件包含账号凭据，可能含 Refresh
          Token。请只保存在受信任的位置。需要设备与代理信息时，请选择「导出完整包」。
        </p>
        {error}
        <VmDialogActions
          pending={operation.isPending && operation.variables === 'json'}
        >
          <Button
            disabled={busy}
            loading={operation.isPending && operation.variables === 'json'}
            onClick={() => run('json')}
          >
            下载原始 JSON
          </Button>
        </VmDialogActions>
      </VmDialog>
      {testing.panel}
      {terminal.panel}
      {owner.panel}
      <VmDialog
        vm={vm}
        title='测试连接'
        wide
        open={modal === 'test'}
        onOpenChange={close}
        returnFocusRef={test}
      >
        <p className='text-muted-foreground'>开始测试会消耗少量配额。</p>
        {testing.outlet}
      </VmDialog>
      <VmDialog
        vm={vm}
        wide
        open={
          modal === 'stats' ||
          modal === 'subscription' ||
          modal === 'maintenance' ||
          modal === 'owner'
        }
        onOpenChange={close}
        returnFocusRef={trigger}
        onEscapeKeyDown={terminalEscape}
        title={
          modal === 'stats'
            ? '查看统计'
            : modal === 'owner'
              ? '管理归属'
              : modal === 'subscription'
                ? '管理宿主订阅'
                : '运行维护'
        }
      >
        <Suspense fallback={<p role='status'>正在加载…</p>}>
          {modal === 'stats' ? (
            <StatsBody vm={vm} stale={snapshotStale} />
          ) : null}
          {modal === 'owner' ? owner.outlet : null}
        </Suspense>
        {modal === 'subscription' ? (
          <>
            <GeminiStartupStatus inventory={host} />
            <VmDialogActions
              pending={operation.isPending && operation.variables === 'sync'}
            >
              {null}
            </VmDialogActions>
            {error}
            <div className='flex flex-wrap gap-2'>
              {sub?.sync_pending ? (
                <Button
                  ref={syncTrigger}
                  disabled={busy}
                  onClick={() => run('sync')}
                >
                  继续同步订阅
                </Button>
              ) : null}
              <GeminiRedeemDialog
                confirmDiscard
                hostId={sub?.host_id}
                onDirtyChange={setRedeemDirty}
                syncPending={sub?.sync_pending}
                returnFocusTo={syncTrigger}
                mode={subscription ? 'crag_subscription' : 'legacy_release'}
                triggerLabel={
                  sub?.active ? '叠加/续费 CRAGGemini 订阅' : undefined
                }
                onRedeemed={() => void refresh()}
              />
              {subscription && !sub?.sync_pending ? (
                <Button asChild variant='outline' size='sm'>
                  <Link
                    to='/crag-subscription'
                    search={{ product: 'craggemini' }}
                  >
                    购买 CRAGGemini 订阅
                  </Link>
                </Button>
              ) : null}
            </div>
          </>
        ) : null}
        {modal === 'maintenance' ? (
          <>
            {ip ? <p>出口 IP {ip}</p> : null}
            {geo ? (
              <p>
                出口 {formatGeminiGeoLocation(geo)} ·{' '}
                {classifyGeoSource(geo.source)?.label || '来源未知'} ·{' '}
                {geo.timezone || '时区未知'}
              </p>
            ) : null}
            {canTerminal ? terminal.outlet : null}
          </>
        ) : null}
      </VmDialog>
      <ConfirmDialog
        open={leave.status === 'blocked'}
        title='放弃未保存的修改？'
        desc={
          redeemDirty
            ? prefsDirty
              ? '离开详情页后，未提交的兑换码和未保存的名称与调度配置将丢失。'
              : '离开详情页后，未提交的兑换码将被清空。'
            : '离开详情页后，未保存的名称和调度配置将丢失。'
        }
        cancelBtnText='继续编辑'
        confirmText='放弃并离开'
        destructive
        onOpenChange={(open) => {
          if (!open) leave.reset?.()
        }}
        handleConfirm={() => leave.proceed?.()}
      />
      {modal === 'package' ? (
        <VmPackageDialog
          kind='gemini'
          vmId={id}
          open
          returnFocusRef={more}
          onOpenChange={(next) => {
            if (!next) close()
          }}
        />
      ) : null}
      <VmConfirmDialog
        vm={vm}
        open={!!confirm}
        title={confirm ? confirmations[confirm][0] : ''}
        desc={
          confirm
            ? `${id}${license?.seat != null && (confirm === 'release' || confirm === 'disable') ? ` · 名额 #${license.seat}` : ''} · ${confirmations[confirm][1]}${releaseNotice}`
            : ''
        }
        confirmText={confirm ? confirmations[confirm][0] : ''}
        destructive
        isLoading={operation.isPending}
        disabled={busy || invalidConfirmation}
        returnFocusRef={trigger}
        onOpenChange={(next) => {
          if (!next) {
            operation.reset()
            close()
          }
        }}
        handleConfirm={() => {
          if (confirm && !invalidConfirmation) run(confirm)
        }}
      >
        {error}
      </VmConfirmDialog>
      {actions.delete && perms.remove ? (
        <GeminiDeleteDialog
          vm={vm}
          open={modal === 'delete'}
          onClose={close}
          onDeleted={() =>
            void navigate({ to: '/vm', replace: true, ignoreBlocker: true })
          }
          returnFocusRef={more}
        />
      ) : null}
    </>
  )
}
