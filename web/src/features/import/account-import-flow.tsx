import { useState, type ChangeEvent } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import type {
  AccountImportAuthUrlResponse,
  AccountImportCommitResponse,
  AccountImportExchangeResponse,
  Vm,
  VmProxySnap,
} from '@/types/panel-vm'
import {
  ArrowRight,
  Calendar,
  CheckCircle2,
  ChevronDown,
  Clock,
  Copy,
  ExternalLink,
  Globe,
  KeyRound,
  RefreshCw,
  ShieldCheck,
  Sparkles,
  Upload,
  UserPlus,
  Wrench,
} from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { fmtExpiresAt } from '@/lib/format'
import {
  formatLocalCalendarDate,
  shiftCalendarDate,
} from '@/lib/subscription-expiry'
import { cn } from '@/lib/utils'
import { isCodexVm, slotCodeOf, slotDisplayTitle } from '@/lib/vm-kind'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@/components/ui/collapsible'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import { ChoiceTiles, Segmented } from '@/components/choice-tiles'
import { usePendingLogin } from '@/features/auth/pending-login'
import { dashboardQueryOptions } from '@/features/overview/queries'
import {
  vmProxySelection,
  PROXY_RANDOM,
  resolveAccountProxy,
} from '@/features/proxies/account-proxy'
import { ProxySelect } from '@/features/proxies/proxy-select'
import { proxyLabel } from '@/features/proxies/proxy-sort'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import { vmsListQueryOptions } from '@/features/vm/queries'
import {
  INITIAL_ACCOUNT_IMPORT_FORM,
  applyAuthExchangeToForm,
  buildAccountImportCommitPayload,
  validateAccountImportForm,
  type AccountImportEntryMode,
  type AccountImportFormState,
  type AccountImportPlatform,
  type AccountImportTargetMode,
  type ClaudeManualKind,
  type CodexManualKind,
} from './account-import-model'
import {
  batchProxyDisplayLabel,
  extractBatchProxyPool,
  verifyProxy,
} from './batch-proxy'
import { ClaudeImport } from './claude-import'
import { BatchSteps } from './import-setup'

const WEEKDAYS = [
  [0, '日'],
  [1, '一'],
  [2, '二'],
  [3, '三'],
  [4, '四'],
  [5, '五'],
  [6, '六'],
] as const

function formatCountdownMinSec(ms: number): string {
  const sec = Math.max(0, Math.floor(ms / 1000))
  const m = Math.floor(sec / 60)
  const s = sec % 60
  return `${m}分${String(s).padStart(2, '0')}秒`
}

function tierDisplayFromProfile(state: AccountImportFormState): {
  label: string
  badgeCls: string
} {
  const raw = String(
    state.draft?.profile?.tier || state.draft?.profile?.plan_type || ''
  )
    .trim()
    .toLowerCase()
  if (state.platform === 'openai') {
    const label = raw ? raw.toUpperCase() : 'CODEX'
    return {
      label,
      badgeCls:
        'bg-[color:var(--tier-codex-solid)] text-[color:var(--tier-codex-solid-fg)]',
    }
  }
  if (raw.includes('max')) {
    return {
      label: raw.toUpperCase(),
      badgeCls:
        'bg-[color:var(--tier-max-solid)] text-[color:var(--tier-max-solid-fg)]',
    }
  }
  if (raw.includes('pro')) {
    return {
      label: 'PRO',
      badgeCls:
        'bg-[color:var(--tier-pro-solid)] text-[color:var(--tier-pro-solid-fg)]',
    }
  }
  return {
    label: raw ? raw.toUpperCase() : 'CLAUDE',
    badgeCls: 'bg-primary text-primary-foreground',
  }
}

function PreviewCapsule({ label, value }: { label: string; value: string }) {
  return (
    <span className='inline-flex min-w-0 items-center overflow-hidden rounded-md border border-border/75 bg-muted/30 text-[11px] leading-none tabular-nums'>
      <span className='border-r border-border/70 bg-muted/60 px-2 py-1 text-muted-foreground'>
        {label}
      </span>
      <span className='truncate px-2 py-1 font-mono font-medium text-foreground'>
        {value}
      </span>
    </span>
  )
}

function PreviewGauge({
  label,
  value,
  fillPct,
}: {
  label: string
  value: string
  fillPct: number
}) {
  return (
    <div className='grid grid-cols-[minmax(4.2rem,auto)_1fr_auto] items-center gap-2 text-xs'>
      <span className='truncate text-muted-foreground'>{label}</span>
      <div className='h-1.5 overflow-hidden rounded-full bg-muted'>
        <div
          className='h-full rounded-full bg-[color:var(--status-ok)] transition-all'
          style={{ width: `${Math.max(8, Math.min(100, fillPct))}%` }}
        />
      </div>
      <span className='font-mono text-[11.5px] font-semibold tabular-nums'>
        {value}
      </span>
    </div>
  )
}

function AccountImportPreviewCard({
  state,
  selectedProxy,
  selectedVm,
  now,
}: {
  state: AccountImportFormState
  selectedProxy: VmProxySnap | null
  selectedVm: Vm | null
  now: number
}) {
  const isCodex = state.platform === 'openai'
  const tier = tierDisplayFromProfile(state)
  const email =
    String(state.draft?.profile?.email || '').trim() ||
    state.manualEmail.trim() ||
    (state.targetMode === 'existing' ? String(selectedVm?.email || '') : '') ||
    '等待 OAuth 自动识别或手输'
  const displayName =
    state.name.trim() ||
    (state.targetMode === 'existing' ? selectedVm?.name || '' : '') ||
    (state.draft?.profile?.suggested_name ?? '')
  const slotTitle =
    state.targetMode === 'existing' && selectedVm
      ? slotCodeOf(selectedVm) || selectedVm.id
      : isCodex
        ? 'NEW-CODEX'
        : 'NEW-CLAUDE'
  const shiftZone = state.activeHoursEnabled
    ? state.activeHoursTimezone.trim() ||
      (state.timezoneFollowProxy ? '跟随代理' : state.timezone.trim() || 'UTC')
    : state.timezoneFollowProxy
      ? '跟随代理'
      : state.timezone.trim() || 'UTC'

  const draftRemainingMs = state.draft ? state.draft.expires_at - now : 0
  const expiryDaysLeft = (() => {
    if (!state.subscriptionExpiresAt.trim()) return null
    const target = Date.parse(`${state.subscriptionExpiresAt.trim()}T23:59:59`)
    if (!Number.isFinite(target)) return null
    return Math.ceil((target - now) / 86_400_000)
  })()

  return (
    <aside className='space-y-3 xl:sticky xl:top-6'>
      <div className='overflow-hidden rounded-xl border border-border/85 bg-card shadow-xs'>
        <div className='border-b border-border/75 bg-gradient-to-b from-muted/35 to-transparent p-4'>
          <div className='flex items-start justify-between gap-2'>
            <div className='min-w-0'>
              <div className='flex flex-wrap items-center gap-1.5 text-xs text-muted-foreground'>
                <span className='font-mono font-medium text-foreground/80'>
                  {slotTitle}
                </span>
                {displayName ? (
                  <span className='truncate' title={displayName}>
                    {displayName}
                  </span>
                ) : null}
              </div>
              <div className='mt-1 truncate text-base font-bold tracking-tight text-foreground'>
                {email}
              </div>
            </div>
            <span
              className={cn(
                'shrink-0 rounded-md px-2.5 py-1 text-xs font-bold tracking-wide uppercase',
                tier.badgeCls
              )}
            >
              {tier.label}
            </span>
          </div>

          <div className='mt-2.5 flex flex-wrap items-center gap-1.5'>
            <span className='inline-flex items-center gap-1.5 rounded-full border border-[color:var(--status-ok-border)] bg-[color:var(--status-ok-bg)] px-2 py-0.5 text-[11px] font-medium text-[color:var(--status-ok)]'>
              <span
                aria-hidden
                className='size-1.5 rounded-full bg-[color:var(--status-ok)]'
              />
              {state.activeHoursEnabled
                ? `班次 ${state.activeHoursStart}→${state.activeHoursEnd}`
                : '全天'}
            </span>
            <span className='inline-flex items-center gap-1 rounded-full border border-border/80 bg-muted/45 px-2 py-0.5 text-[11px] font-medium text-foreground/85'>
              {state.entryMode === 'oauth'
                ? state.draft
                  ? 'OAuth 已认证'
                  : '待 OAuth 认证'
                : '手动配置'}
            </span>
            <span
              className={cn(
                'inline-flex items-center rounded-full border px-2 py-0.5 text-[11px] font-medium',
                state.schedulable
                  ? 'border-[color:var(--status-ok-border)] bg-[color:var(--status-ok-bg)] text-[color:var(--status-ok)]'
                  : 'border-border/80 bg-muted/45 text-muted-foreground'
              )}
            >
              {state.schedulable ? '导入后可调度' : '暂不参与调度'}
            </span>
            {expiryDaysLeft != null ? (
              <span
                className={cn(
                  'inline-flex items-center gap-1 rounded-full border px-2 py-0.5 text-[11px] font-medium tabular-nums',
                  expiryDaysLeft <= 3
                    ? 'border-[color:var(--status-bad-border)] bg-[color:var(--status-bad-bg)] text-[color:var(--status-bad)]'
                    : 'border-border/80 bg-muted/45 text-muted-foreground'
                )}
              >
                <Calendar className='size-3' aria-hidden />
                {expiryDaysLeft <= 0
                  ? '订阅已到期'
                  : `订阅剩 ${expiryDaysLeft} 天`}
              </span>
            ) : null}
          </div>

          <div className='mt-2.5 flex items-center gap-1.5 text-[11.5px] text-muted-foreground tabular-nums'>
            <Clock className='size-3.5' aria-hidden />
            <span>
              上班{' '}
              <strong className='font-mono text-foreground'>
                {state.activeHoursEnabled ? state.activeHoursStart : '00:00'}
              </strong>{' '}
              → 下班{' '}
              <strong className='font-mono text-foreground'>
                {state.activeHoursEnabled ? state.activeHoursEnd : '23:59'}
              </strong>{' '}
              · {shiftZone}
            </span>
          </div>

          <div className='mt-2 flex flex-wrap gap-1.5'>
            <PreviewCapsule
              label='目标'
              value={
                state.targetMode === 'new'
                  ? '新建槽位'
                  : selectedVm
                    ? selectedVm.id
                    : '未选槽位'
              }
            />
            {state.subscriptionExpiresAt ? (
              <PreviewCapsule
                label='订阅'
                value={`~${state.subscriptionExpiresAt.slice(5)}`}
              />
            ) : null}
            {state.draft ? (
              <PreviewCapsule
                label='凭证'
                value={
                  state.draft.profile.has_refresh
                    ? 'OAuth · 可刷新'
                    : '单次令牌'
                }
              />
            ) : null}
            {state.supplierName.trim() ? (
              <PreviewCapsule
                label='供应商'
                value={state.supplierName.trim()}
              />
            ) : null}
          </div>

          <div className='mt-2.5 flex flex-wrap items-center gap-x-2 gap-y-1 text-xs text-muted-foreground'>
            <span>{isCodex ? 'OpenAI / Codex' : 'Anthropic / Claude'}</span>
            <span>·</span>
            <span>
              {state.runtimeType === 'kvm'
                ? 'KVM'
                : state.runtimeType === 'host'
                  ? '宿主机'
                  : state.runtimeType === 'docker'
                    ? '容器'
                    : isCodex
                      ? '默认宿主机'
                      : '默认容器'}
            </span>
            <span>·</span>
            <span className='inline-flex items-center gap-1 rounded-full border border-border/75 bg-muted/40 px-2 py-0.5 font-mono text-[11px] text-foreground/85'>
              <Globe className='size-3 text-muted-foreground' aria-hidden />
              {selectedProxy
                ? proxyLabel(selectedProxy)
                : state.draft?.profile?.proxy_hint || '自动分配出口'}
            </span>
          </div>
        </div>

        <div className='space-y-3 p-4'>
          <div className='text-xs font-semibold text-foreground'>
            即将写入的调度与闸门配置
          </div>
          <div className='grid grid-cols-1 gap-2 sm:grid-cols-2 xl:grid-cols-1'>
            <PreviewGauge
              label='同时请求'
              value={state.maxConcurrency.trim() || '跟随默认'}
              fillPct={state.maxConcurrency.trim() ? 65 : 30}
            />
            <PreviewGauge
              label='RPM'
              value={state.maxRpm.trim() || '跟随默认'}
              fillPct={state.maxRpm.trim() ? 55 : 30}
            />
            <PreviewGauge
              label={isCodex ? '对话上限' : '会话占位'}
              value={
                (isCodex ? state.maxSessions : state.sessionSlots).trim() ||
                '跟随默认'
              }
              fillPct={
                (isCodex ? state.maxSessions : state.sessionSlots).trim()
                  ? 60
                  : 30
              }
            />
            <PreviewGauge
              label='5H / 7D 闸门'
              value={`${state.limit5h.trim() ? `${state.limit5h}%` : '默认'} / ${state.limit7d.trim() ? `${state.limit7d}%` : '默认'}`}
              fillPct={Number(state.limit5h) || Number(state.limit7d) || 85}
            />
            <PreviewGauge
              label={isCodex ? '每日生图' : '每日新会话'}
              value={
                (isCodex
                  ? state.dailyImageLimit
                  : state.dailySessionLimit
                ).trim() || '跟随默认'
              }
              fillPct={
                (isCodex
                  ? state.dailyImageLimit
                  : state.dailySessionLimit
                ).trim()
                  ? 50
                  : 25
              }
            />
          </div>

          {state.draft ? (
            <div className='rounded-lg border border-[color:var(--status-ok-border)] bg-[color:var(--status-ok-bg)] px-3 py-2 text-[11.5px] text-[color:var(--status-ok)]'>
              <div className='flex items-center justify-between gap-2 font-medium'>
                <span className='inline-flex items-center gap-1'>
                  <ShieldCheck className='size-3.5' aria-hidden />
                  服务端草稿就绪
                </span>
                <span className='font-mono tabular-nums'>
                  {draftRemainingMs > 0
                    ? `余 ${formatCountdownMinSec(draftRemainingMs)}`
                    : '已过期'}
                </span>
              </div>
              <p className='mt-0.5 text-[11px] opacity-90'>
                令牌仅保存在服务端内存，提交时一次性写入新槽位。
              </p>
            </div>
          ) : (
            <p className='rounded-lg border border-border/60 bg-muted/25 px-3 py-2 text-[11px] leading-4 text-muted-foreground'>
              支持先执行 OAuth
              认证自动回填，再修改任何细节；也支持直接全项手动录入。提交前服务端会一次性校验全部配置。
            </p>
          )}
        </div>
      </div>
    </aside>
  )
}

export function AccountImportFlow({
  mode = 'account',
  active = true,
}: {
  mode?: 'account' | 'manual' | 'claude'
  active?: boolean
}) {
  const guided = mode === 'claude'
  const qc = useQueryClient()
  const now = useNow(1000)
  const [state, setState] = useState<AccountImportFormState>({
    ...INITIAL_ACCOUNT_IMPORT_FORM,
    entryMode: mode === 'manual' ? 'manual' : 'oauth',
  })
  const [authSession, setAuthSession] = useState<
    (AccountImportAuthUrlResponse & { previousProxyId?: string | null }) | null
  >(null)
  const [callbackInput, setCallbackInput] = useState('')
  const [advancedOpen, setAdvancedOpen] = useState(false)
  const [commitResult, setCommitResult] =
    useState<AccountImportCommitResponse | null>(null)

  const proxiesQ = useQuery(proxiesQueryOptions())
  const vmsQ = useQuery({ ...vmsListQueryOptions(), enabled: !guided })

  const proxies = proxiesQ.data?.proxies ?? []
  const matchingVms = (vmsQ.data?.items ?? []).filter((vm) =>
    state.platform === 'openai'
      ? isCodexVm(vm) && !vm.gemini
      : !isCodexVm(vm) && !vm.gemini
  )
  const selectedProxy = proxies.find((p) => p.id === state.proxyId) ?? null
  const selectedVm = matchingVms.find((v) => v.id === state.targetVmId) ?? null
  const currentProxyId = selectedVm?.proxy_id || selectedVm?.proxy?.id

  const patch = (partial: Partial<AccountImportFormState>) =>
    setState((prev) => ({ ...prev, ...partial }))

  const changeExit = (partial: Partial<AccountImportFormState>) => {
    setAuthSession(null)
    setCallbackInput('')
    patch(state.platform === 'openai' ? { ...partial, draft: null } : partial)
  }

  const isCodex = state.platform === 'openai'

  const existing = state.targetMode === 'existing'
  const target =
    isCodex && existing
      ? {
          target_vm_id: state.targetVmId,
          previous_proxy_id: currentProxyId ?? null,
        }
      : undefined
  const pool = extractBatchProxyPool(proxiesQ.data)
  const selection = vmProxySelection(proxies, pool.poolLimit, {
    platform: isCodex ? 'codex' : 'claude',
    vmId: existing ? selectedVm?.id : undefined,
    nodeId: existing ? (selectedVm?.node_id ?? null) : state.nodeId || null,
    owner: existing ? selectedVm?.owner_user_id : null,
    dedicated: pool.degradedPoolIds,
  })
  const resolveExit = () => {
    if (existing && !state.proxyId) {
      if (!currentProxyId)
        throw new Error('目标槽位没有绑定代理，请先选择代理。')
      return currentProxyId
    }
    return resolveAccountProxy(state.proxyId, selection.options)
  }

  const startAuth = useMutation({
    gcTime: 0,
    meta: { vmWrite: true },
    mutationFn: async () => {
      const proxyId = resolveExit()
      if (isCodex && existing && !selectedVm) throw new Error('请选择目标槽位')
      const session = await api<AccountImportAuthUrlResponse>(
        '/api/panel/vms/account-import/auth-url',
        {
          method: 'POST',
          body: JSON.stringify({
            platform: state.platform,
            flavor: isCodex ? undefined : state.oauthFlavor,
            proxy_id: proxyId,
            ...target,
          }),
        }
      )
      if (isCodex || guided) verifyProxy(proxyId, session.proxy_id)
      if (!Number.isFinite(session.expires_at))
        throw new Error('未收到有效的授权链接过期时间，请重新生成')
      return { ...session, previousProxyId: target?.previous_proxy_id }
    },
    onSuccess: (res) => {
      if ((isCodex || guided) && res.proxy_id) patch({ proxyId: res.proxy_id })
      setAuthSession(res)
      setCallbackInput('')
      if (guided) return
      toast.success('已生成 OAuth 授权链接，请在浏览器登录后粘贴回调链接')
    },
    onError: (err: Error) => toast.error(err.message || '生成授权链接失败'),
  })

  const exchangeAuth = useMutation({
    gcTime: 0,
    meta: { vmWrite: true },
    mutationFn: async () => {
      const code = callbackInput.trim()
      if (!code) throw new Error('请先粘贴授权回调链接或授权码')
      if (authSession && authSession.expires_at <= Date.now())
        throw new Error('授权链接已过期，请重新生成')
      if (isCodex || guided) verifyProxy(state.proxyId, authSession?.proxy_id)
      if (target && target.previous_proxy_id !== authSession?.previousProxyId)
        throw new Error('目标槽位已换绑，请重新生成授权链接')
      const exchanged = await api<AccountImportExchangeResponse>(
        '/api/panel/vms/account-import/exchange',
        {
          method: 'POST',
          body: JSON.stringify({
            platform: state.platform,
            flavor: isCodex ? undefined : state.oauthFlavor,
            draft_scope_id: authSession?.draft_scope_id,
            session_id: authSession?.session_id,
            proxy_id: authSession?.proxy_id || resolveExit(),
            ...target,
            code,
          }),
        }
      )
      if (isCodex || guided)
        verifyProxy(state.proxyId, exchanged.profile.proxy_id)
      return exchanged
    },
    onSuccess: (res) => {
      setState((prev) =>
        applyAuthExchangeToForm(
          prev.proxyId === PROXY_RANDOM ? { ...prev, proxyId: '' } : prev,
          res
        )
      )
      setCallbackInput('')
      if (guided) return
      toast.success(
        res.profile.email
          ? `已认证 ${res.profile.email} 并自动回填配置，请核对细节后提交`
          : 'OAuth 认证成功并已自动回填配置'
      )
    },
    onError: (err: Error) => toast.error(err.message || 'OAuth 认证换票失败'),
  })

  const commit = useMutation({
    meta: { vmWrite: true },
    mutationFn: async () => {
      const valid = validateAccountImportForm(state, Date.now())
      if (!valid.ok) throw new Error(valid.error)
      if (guided) verifyProxy(state.proxyId, state.draft?.profile.proxy_id)
      if (
        target &&
        state.entryMode === 'oauth' &&
        target.previous_proxy_id !== authSession?.previousProxyId
      )
        throw new Error('目标槽位已换绑，请重新认证')
      const payload = buildAccountImportCommitPayload(
        existing && !state.proxyId
          ? state
          : { ...state, proxyId: resolveExit() }
      )
      return api<AccountImportCommitResponse>(
        '/api/panel/vms/account-import/commit',
        {
          method: 'POST',
          body: JSON.stringify({ ...payload, ...target }),
        }
      )
    },
    onSuccess: async (res) => {
      setCommitResult(res)
      setAuthSession(null)
      if (!guided)
        toast.success(
          res.created_new
            ? `账号已创建并导入到 ${res.vm.id}`
            : `已更新并导入账号到 ${res.vm.id}`
        )
      await Promise.all([
        qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
        qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
        qc.invalidateQueries({ queryKey: proxiesQueryOptions().queryKey }),
      ])
    },
    onError: (err: Error) => toast.error(err.message || '提交账号导入失败'),
  })

  const generateLink = () => {
    exchangeAuth.reset()
    commit.reset()
    startAuth.mutate()
  }

  const busy = startAuth.isPending || exchangeAuth.isPending || commit.isPending
  const expired =
    (state.draft?.expires_at ?? authSession?.expires_at ?? Infinity) <= now
  const failure = startAuth.error ?? exchangeAuth.error ?? commit.error
  usePendingLogin(
    active &&
      !isCodex &&
      state.entryMode === 'oauth' &&
      !commitResult &&
      (busy || (!expired && !failure && !!(state.draft || authSession)))
  )

  const handleJsonFileUpload = (e: ChangeEvent<HTMLInputElement>) => {
    const file = e.target.files?.[0]
    if (!file) return
    const reader = new FileReader()
    reader.onload = () => {
      const text = typeof reader.result === 'string' ? reader.result : ''
      if (text.trim()) {
        patch({ manualSecret: text.trim() })
        toast.success(`已载入 ${file.name}`)
      }
    }
    reader.readAsText(file)
    e.target.value = ''
  }

  const toggleDay = (d: number) => {
    const next = state.activeHoursDays.includes(d)
      ? state.activeHoursDays.filter((x) => x !== d)
      : [...state.activeHoursDays, d].sort((a, b) => a - b)
    patch({ activeHoursDays: next })
  }

  const resetForNext = () => {
    startAuth.reset()
    exchangeAuth.reset()
    commit.reset()
    setState({
      ...INITIAL_ACCOUNT_IMPORT_FORM,
      platform: state.platform,
      entryMode: state.entryMode,
    })
    setAuthSession(null)
    setCallbackInput('')
    setCommitResult(null)
  }

  if (commitResult) {
    const vm = commitResult.vm
    const bound = commitResult.created_new
      ? commitResult.allocated_proxy
      : vm.proxy
    const running =
      vm.status === 'running' &&
      commitResult.credential_committed &&
      !commitResult.start_error &&
      !commitResult.proxy_error
    return (
      <div className='max-w-3xl space-y-4'>
        {guided ? <BatchSteps label='Claude 导入进度' step={4} /> : null}
        <div
          className={cn(
            'rounded-xl border bg-card p-6',
            guided && !running
              ? 'border-[color:var(--status-caution-border)]'
              : 'border-[color:var(--status-ok-border)]'
          )}
        >
          <div className='flex items-start gap-3'>
            <span
              className={cn(
                'grid size-10 shrink-0 place-items-center rounded-lg',
                guided && !running
                  ? 'bg-[color:var(--status-caution-bg)] text-[color:var(--status-caution)]'
                  : 'bg-[color:var(--status-ok-bg)] text-[color:var(--status-ok)]'
              )}
            >
              {guided && !running ? (
                <Clock className='size-5' aria-hidden />
              ) : (
                <CheckCircle2 className='size-5' aria-hidden />
              )}
            </span>
            <div className='min-w-0 flex-1'>
              <h2 className='text-lg font-semibold'>
                {commitResult.created_new
                  ? '账号已创建并导入'
                  : '账号配置与凭证已更新'}
              </h2>
              <p className='mt-1 text-sm wrap-anywhere text-muted-foreground'>
                槽位{' '}
                <span className='font-mono font-medium text-foreground'>
                  {vm.id}
                </span>
                {commitResult.oauth_email
                  ? ` · ${commitResult.oauth_email}`
                  : ''}
                {commitResult.credential_committed
                  ? ' · 凭证已安全写入'
                  : ' · 已创建配置（未写凭证）'}
              </p>
              {guided ? (
                <p role='status' className='mt-2 text-sm'>
                  {running
                    ? '槽位已启动，可在详情页测试账号。'
                    : '尚未确认上线，请到详情页核对。'}
                  {commitResult.proxy_error}
                </p>
              ) : null}
              {(isCodex || guided) &&
              !commitResult.proxy_error &&
              (bound || vm.proxy_id) ? (
                <p className='mt-1 text-sm text-muted-foreground'>
                  已绑定代理{' '}
                  {batchProxyDisplayLabel(
                    bound ?? undefined,
                    vm.proxy_id ?? null
                  )}
                </p>
              ) : null}
              {commitResult.start_error ? (
                <p className='mt-2 rounded-md border border-[color:var(--status-caution-border)] bg-[color:var(--status-caution-bg)] px-3 py-2 text-xs text-[color:var(--status-caution)]'>
                  自动开机未完成：{commitResult.start_error}
                  （可在详情页核对配置后手动启动）
                </p>
              ) : null}
              <div className='mt-4 flex flex-wrap items-center gap-2'>
                <Button asChild>
                  <Link to='/vm/$id' params={{ id: vm.id }}>
                    打开账号详情页
                    <ArrowRight className='size-4' aria-hidden />
                  </Link>
                </Button>
                <Button variant='outline' onClick={resetForNext}>
                  继续导入下一个账号
                </Button>
              </div>
            </div>
          </div>
        </div>
      </div>
    )
  }

  if (guided)
    return (
      <ClaudeImport
        state={state}
        selection={selection}
        status={proxiesQ.status}
        onRefresh={() => void proxiesQ.refetch()}
        patch={patch}
        link={authSession?.auth_url}
        busy={busy}
        expired={expired}
        callback={callbackInput}
        setCallback={setCallbackInput}
        error={failure?.message}
        generate={generateLink}
        exchange={() => exchangeAuth.mutate()}
        submit={() => commit.mutate()}
        edit={() => {
          resetForNext()
          patch({ proxyId: state.proxyId, runtimeType: state.runtimeType })
        }}
      />
    )

  return (
    <div className='grid grid-cols-1 gap-6 xl:grid-cols-[minmax(0,1.45fr)_minmax(20rem,0.95fr)]'>
      <div className='min-w-0 space-y-4'>
        <section className='rounded-xl border border-border/80 bg-card p-4 sm:p-5'>
          <div className='flex flex-wrap items-center justify-between gap-2'>
            <div>
              <h2 className='text-sm font-semibold'>1. 账号来源与目标</h2>
              <p className='mt-0.5 text-xs text-muted-foreground'>
                支持通过 OAuth
                认证自动识别并填充配置，也支持全程手动输入所有配置与凭证。
              </p>
            </div>
            <Segmented<AccountImportEntryMode>
              label='导入方式'
              value={state.entryMode}
              onChange={(entryMode) => patch({ entryMode })}
              options={[
                { value: 'oauth', label: 'OAuth 认证自动填充' },
                { value: 'manual', label: '手动输入配置' },
              ]}
            />
          </div>

          <div className='mt-4 grid gap-4 sm:grid-cols-2'>
            <div className='space-y-1.5'>
              <Label>账号平台</Label>
              <ChoiceTiles<AccountImportPlatform>
                label='账号平台'
                value={state.platform}
                onChange={(platform) => {
                  setAuthSession(null)
                  patch({
                    platform,
                    targetVmId: '',
                    draft:
                      state.draft && state.draft.platform === platform
                        ? state.draft
                        : null,
                  })
                }}
                choices={[
                  {
                    value: 'anthropic',
                    title: 'Claude',
                    detail: 'OAuth / Setup Token / API Key',
                  },
                  {
                    value: 'openai',
                    title: 'Codex',
                    detail: 'ChatGPT OAuth / auth.json',
                  },
                ]}
              />
            </div>

            <div className='space-y-1.5'>
              <Label>落地目标</Label>
              <ChoiceTiles<AccountImportTargetMode>
                label='落地目标'
                value={state.targetMode}
                onChange={(targetMode) => changeExit({ targetMode })}
                choices={[
                  {
                    value: 'new',
                    title: '新建槽位',
                    detail: '自动建槽并绑定配置',
                  },
                  {
                    value: 'existing',
                    title: '已有槽位',
                    detail: '写入指定空槽或替换凭证',
                  },
                ]}
              />
            </div>
          </div>

          <div className='mt-4 grid gap-3 sm:grid-cols-2'>
            {state.targetMode === 'existing' ? (
              <div className='space-y-1.5'>
                <Label htmlFor='ai-target-vm'>选择目标槽位</Label>
                <Select
                  value={state.targetVmId}
                  onValueChange={(v) => changeExit({ targetVmId: v })}
                >
                  <SelectTrigger id='ai-target-vm'>
                    <SelectValue placeholder='请选择匹配平台的槽位' />
                  </SelectTrigger>
                  <SelectContent>
                    {matchingVms.length === 0 ? (
                      <SelectItem value='__none__' disabled>
                        暂无可匹配的槽位
                      </SelectItem>
                    ) : (
                      matchingVms.map((vm) => (
                        <SelectItem key={vm.id} value={vm.id}>
                          {slotCodeOf(vm) ? `[${slotCodeOf(vm)}] ` : ''}
                          {slotDisplayTitle(vm)}
                          {vm.has_token ? ' (已有凭证)' : ' (空槽)'}
                        </SelectItem>
                      ))
                    )}
                  </SelectContent>
                </Select>
              </div>
            ) : null}

            <div
              className={cn(
                'space-y-1.5',
                state.targetMode === 'new' && 'sm:col-span-2'
              )}
            >
              <Label htmlFor='ai-proxy'>
                出口代理（用于 OAuth 换票与账号绑定）
              </Label>
              <ProxySelect
                id='ai-proxy'
                label='选择代理'
                disabled={
                  startAuth.isPending ||
                  exchangeAuth.isPending ||
                  commit.isPending
                }
                value={state.proxyId || (existing ? '' : PROXY_RANDOM)}
                currentId={existing ? currentProxyId : state.proxyId}
                choices={selection.choices}
                status={proxiesQ.status}
                actions={
                  existing
                    ? [
                        {
                          id: '',
                          label: '保持当前代理',
                          reason: currentProxyId ? undefined : '当前未绑定',
                        },
                        ...selection.actions,
                      ]
                    : selection.actions
                }
                onChange={(v) => {
                  changeExit({
                    proxyId: v === PROXY_RANDOM && !existing ? '' : v,
                  })
                }}
              />
              {existing &&
                currentProxyId &&
                state.proxyId &&
                state.proxyId !== currentProxyId && (
                  <p className='text-xs text-muted-foreground'>
                    提交时会更换 {selectedVm?.name || state.targetVmId}{' '}
                    的出口代理。
                  </p>
                )}
            </div>
          </div>
        </section>

        <section className='rounded-xl border border-border/80 bg-card p-4 sm:p-5'>
          <div className='flex flex-wrap items-center justify-between gap-2'>
            <div className='flex items-center gap-2'>
              {state.entryMode === 'oauth' ? (
                <Sparkles className='size-4 text-primary' aria-hidden />
              ) : (
                <KeyRound className='size-4 text-primary' aria-hidden />
              )}
              <h2 className='text-sm font-semibold'>
                {state.entryMode === 'oauth'
                  ? '2. OAuth 认证并自动回填'
                  : '2. 手动凭证录入（可选）'}
              </h2>
            </div>
            {state.entryMode === 'oauth' && state.draft ? (
              <Button
                type='button'
                size='sm'
                variant='ghost'
                onClick={() => {
                  patch({ draft: null })
                  setAuthSession(null)
                }}
              >
                <RefreshCw className='size-3.5' aria-hidden />
                重新认证
              </Button>
            ) : null}
          </div>

          {state.entryMode === 'oauth' ? (
            <div className='mt-3 space-y-3'>
              {!isCodex ? (
                <div className='flex flex-wrap items-center gap-2'>
                  <span className='text-xs text-muted-foreground'>
                    授权类型：
                  </span>
                  <Segmented<'cai' | 'setup_token'>
                    label='Claude OAuth 类型'
                    value={state.oauthFlavor}
                    onChange={(oauthFlavor) => {
                      setAuthSession(null)
                      patch({ oauthFlavor })
                    }}
                    options={[
                      { value: 'cai', label: '标准 OAuth（含额度与刷新）' },
                      { value: 'setup_token', label: 'Setup Token（仅推理）' },
                    ]}
                  />
                </div>
              ) : null}

              {state.draft ? (
                <div className='rounded-lg border border-[color:var(--status-ok-border)] bg-[color:var(--status-ok-bg)] p-3.5'>
                  <div className='flex flex-wrap items-center justify-between gap-2'>
                    <div className='flex items-center gap-2 text-sm font-semibold text-[color:var(--status-ok)]'>
                      <CheckCircle2 className='size-4' aria-hidden />
                      <span>
                        已认证：
                        {state.draft.profile.email || '账号元数据已读取'}
                      </span>
                    </div>
                    <span className='rounded-full border border-[color:var(--status-ok-border)] bg-background/70 px-2 py-0.5 font-mono text-[11px] text-foreground'>
                      {state.draft.credential_kind}
                    </span>
                  </div>
                  <dl className='mt-2 grid grid-cols-2 gap-x-4 gap-y-1 text-xs sm:grid-cols-3'>
                    <div>
                      <dt className='text-muted-foreground'>识别套餐</dt>
                      <dd className='font-medium text-foreground'>
                        {state.draft.profile.tier ||
                          state.draft.profile.plan_type ||
                          '自动识别'}
                      </dd>
                    </div>
                    <div>
                      <dt className='text-muted-foreground'>刷新能力</dt>
                      <dd className='font-medium text-foreground'>
                        {state.draft.profile.has_refresh
                          ? '支持自动刷新'
                          : '无 refresh_token'}
                      </dd>
                    </div>
                    <div>
                      <dt className='text-muted-foreground'>令牌到期</dt>
                      <dd className='font-mono text-foreground tabular-nums'>
                        {state.draft.profile.token_expires_at
                          ? fmtExpiresAt(state.draft.profile.token_expires_at)
                          : '—'}
                      </dd>
                    </div>
                  </dl>
                  <p className='mt-2 text-[11px] text-muted-foreground'>
                    下方名称、订阅到期日和出口代理已按认证结果自动填充，你可以继续自由修改任意配置细节。
                  </p>
                </div>
              ) : (
                <>
                  <div className='flex flex-wrap items-center gap-2'>
                    <Button
                      type='button'
                      size='sm'
                      loading={startAuth.isPending}
                      disabled={exchangeAuth.isPending || commit.isPending}
                      onClick={generateLink}
                    >
                      <ExternalLink className='size-3.5' aria-hidden />
                      生成 {isCodex ? 'Codex' : 'Claude'} OAuth 授权链接
                    </Button>
                    {authSession?.proxy_hint ? (
                      <span className='text-xs text-muted-foreground'>
                        换票出口：{authSession.proxy_hint}
                      </span>
                    ) : null}
                  </div>

                  {authSession && expired ? (
                    <p role='alert' className='text-sm'>
                      授权已过期，请重新生成链接。
                    </p>
                  ) : authSession ? (
                    <div className='space-y-2.5 rounded-lg border border-border/80 bg-muted/20 p-3'>
                      <div className='flex flex-wrap items-center gap-2'>
                        <Input
                          readOnly
                          value={authSession.auth_url}
                          className='min-w-0 flex-1 font-mono text-xs'
                          aria-label='OAuth 授权链接'
                        />
                        <Button
                          type='button'
                          size='sm'
                          variant='outline'
                          onClick={async () => {
                            try {
                              if (!navigator.clipboard?.writeText) {
                                toast.error(
                                  '当前页面不支持一键复制，请手动全选复制授权链接'
                                )
                                return
                              }
                              await navigator.clipboard.writeText(
                                authSession.auth_url
                              )
                              toast.success('已复制授权链接')
                            } catch {
                              toast.error('复制失败，请手动选中上方链接后复制')
                            }
                          }}
                        >
                          <Copy className='size-3.5' aria-hidden />
                          复制
                        </Button>
                        <Button
                          type='button'
                          size='sm'
                          variant='outline'
                          asChild
                        >
                          <a
                            href={authSession.auth_url}
                            target='_blank'
                            rel='noopener noreferrer'
                          >
                            打开
                            <ExternalLink className='size-3.5' aria-hidden />
                          </a>
                        </Button>
                      </div>

                      <div className='space-y-1.5'>
                        <Label htmlFor='ai-oauth-callback'>
                          粘贴登录完成后的回调链接或授权码
                        </Label>
                        <div className='flex flex-col gap-2 sm:flex-row'>
                          <Input
                            id='ai-oauth-callback'
                            value={callbackInput}
                            onChange={(e) => setCallbackInput(e.target.value)}
                            onKeyDown={(e) => {
                              if (
                                e.key === 'Enter' &&
                                !e.nativeEvent.isComposing &&
                                callbackInput.trim() &&
                                !exchangeAuth.isPending
                              ) {
                                e.preventDefault()
                                exchangeAuth.mutate()
                              }
                            }}
                            placeholder={
                              isCodex
                                ? '粘贴 http://localhost:1455/auth/callback?code=... 或授权码'
                                : '粘贴回调 URL、code#state 或 sk-ant-oat01-...'
                            }
                            className='min-w-0 flex-1 font-mono text-xs'
                          />
                          <Button
                            type='button'
                            loading={exchangeAuth.isPending}
                            disabled={!callbackInput.trim()}
                            onClick={() => exchangeAuth.mutate()}
                          >
                            认证并自动填充
                          </Button>
                        </div>
                      </div>
                    </div>
                  ) : null}
                </>
              )}
            </div>
          ) : (
            <div className='mt-3 space-y-3'>
              {isCodex ? (
                <Segmented<CodexManualKind>
                  label='Codex 手动凭证类型'
                  value={state.codexManualKind}
                  onChange={(codexManualKind) =>
                    patch({ codexManualKind, manualSecret: '' })
                  }
                  options={[
                    { value: 'auth_json', label: 'auth.json' },
                    { value: 'refresh_token', label: 'Refresh Token' },
                    { value: 'none', label: '暂不填凭证（仅配槽）' },
                  ]}
                />
              ) : (
                <Segmented<ClaudeManualKind>
                  label='Claude 手动凭证类型'
                  value={state.claudeManualKind}
                  onChange={(claudeManualKind) =>
                    patch({ claudeManualKind, manualSecret: '' })
                  }
                  options={[
                    { value: 'apikey', label: 'API Key' },
                    { value: 'session_key', label: 'Session Key' },
                    { value: 'token', label: 'Token' },
                    { value: 'export_json', label: '导出 JSON' },
                    { value: 'none', label: '暂不填凭证' },
                  ]}
                />
              )}

              {(isCodex && state.codexManualKind === 'auth_json') ||
              (!isCodex && state.claudeManualKind === 'export_json') ? (
                <div className='space-y-1.5'>
                  <div className='flex items-center justify-between gap-2'>
                    <Label htmlFor='ai-manual-json'>
                      {isCodex ? 'Codex auth.json 内容' : '账号导出 JSON 内容'}
                    </Label>
                    <label className='inline-flex cursor-pointer items-center gap-1 rounded-md border border-border px-2 py-1 text-xs font-medium hover:bg-muted'>
                      <Upload className='size-3.5' aria-hidden />
                      选择 JSON 文件
                      <input
                        type='file'
                        accept='.json,application/json'
                        className='sr-only'
                        onChange={handleJsonFileUpload}
                      />
                    </label>
                  </div>
                  <Textarea
                    id='ai-manual-json'
                    rows={4}
                    value={state.manualSecret}
                    onChange={(e) => patch({ manualSecret: e.target.value })}
                    placeholder={
                      isCodex
                        ? '{"tokens": {"access_token": "...", "refresh_token": "..."}}'
                        : '{"credentials": {"access_token": "...", "refresh_token": "..."}}'
                    }
                    className='font-mono text-xs'
                  />
                </div>
              ) : (isCodex && state.codexManualKind === 'none') ||
                (!isCodex && state.claudeManualKind === 'none') ? (
                <p className='text-xs text-muted-foreground'>
                  将只创建/更新槽位与下方各项配置细节，凭证可稍后在账号详情页再补充导入。
                </p>
              ) : (
                <div className='grid gap-3 sm:grid-cols-2'>
                  <div className='space-y-1.5 sm:col-span-2'>
                    <Label htmlFor='ai-manual-secret'>
                      {isCodex
                        ? 'Refresh Token'
                        : state.claudeManualKind === 'apikey'
                          ? 'Console API Key'
                          : state.claudeManualKind === 'session_key'
                            ? 'Claude Session Key (sk-ant-sid01-…)'
                            : 'Access Token / Setup Token'}
                    </Label>
                    <Input
                      id='ai-manual-secret'
                      type='password'
                      autoComplete='off'
                      value={state.manualSecret}
                      onChange={(e) => patch({ manualSecret: e.target.value })}
                      placeholder={
                        isCodex
                          ? 'rt_...'
                          : state.claudeManualKind === 'apikey'
                            ? 'sk-ant-api03-...'
                            : state.claudeManualKind === 'session_key'
                              ? 'sk-ant-sid01-...'
                              : 'sk-ant-oat01-...'
                      }
                      className='font-mono text-xs'
                    />
                  </div>
                  {!isCodex && state.claudeManualKind === 'token' ? (
                    <>
                      <div className='space-y-1.5'>
                        <Label htmlFor='ai-manual-refresh'>
                          Refresh Token（可选）
                        </Label>
                        <Input
                          id='ai-manual-refresh'
                          type='password'
                          autoComplete='off'
                          value={state.manualRefresh}
                          onChange={(e) =>
                            patch({ manualRefresh: e.target.value })
                          }
                          placeholder='sk-ant-ort01-...'
                          className='font-mono text-xs'
                        />
                      </div>
                      <div className='space-y-1.5'>
                        <Label htmlFor='ai-manual-email'>
                          账号邮箱（可选）
                        </Label>
                        <Input
                          id='ai-manual-email'
                          type='email'
                          value={state.manualEmail}
                          onChange={(e) =>
                            patch({ manualEmail: e.target.value })
                          }
                          placeholder='user@example.com'
                        />
                      </div>
                    </>
                  ) : null}
                  {!isCodex &&
                  (state.claudeManualKind === 'session_key' ||
                    state.claudeManualKind === 'token') ? (
                    <label className='flex items-center gap-2 text-xs text-muted-foreground sm:col-span-2'>
                      <Switch
                        checked={state.manualInferenceOnly}
                        onCheckedChange={(v) =>
                          patch({ manualInferenceOnly: v })
                        }
                      />
                      作为仅推理 Setup Token 导入
                    </label>
                  ) : null}
                </div>
              )}
            </div>
          )}
        </section>

        <section className='rounded-xl border border-border/80 bg-card p-4 sm:p-5'>
          <div className='flex items-center gap-2'>
            <Wrench className='size-4 text-primary' aria-hidden />
            <h2 className='text-sm font-semibold'>3. 账号配置细节</h2>
            <span className='text-xs text-muted-foreground'>
              （留空项自动跟随全局与套餐默认）
            </span>
          </div>

          <div className='mt-4 grid gap-3 sm:grid-cols-2'>
            <div className='space-y-1.5'>
              <Label htmlFor='ai-name'>显示名称</Label>
              <Input
                id='ai-name'
                value={state.name}
                onChange={(e) => patch({ name: e.target.value })}
                placeholder='例如 jp-max-01（OAuth 认证后会自动建议）'
              />
            </div>

            <div className='space-y-1.5'>
              <div className='flex items-center justify-between gap-2'>
                <Label htmlFor='ai-expiry'>订阅到期日</Label>
                <div className='flex items-center gap-1'>
                  {[30, 90].map((days) => (
                    <button
                      key={days}
                      type='button'
                      onClick={() =>
                        patch({
                          subscriptionExpiresAt: shiftCalendarDate(
                            state.subscriptionExpiresAt ||
                              formatLocalCalendarDate(new Date()),
                            days
                          ),
                        })
                      }
                      className='rounded border border-border px-1.5 py-0.5 text-[10.5px] text-muted-foreground hover:bg-muted hover:text-foreground'
                    >
                      +{days}天
                    </button>
                  ))}
                </div>
              </div>
              <Input
                id='ai-expiry'
                type='date'
                value={state.subscriptionExpiresAt}
                onChange={(e) =>
                  patch({ subscriptionExpiresAt: e.target.value })
                }
              />
            </div>

            <div className='space-y-1.5'>
              <Label htmlFor='ai-supplier'>供应商标签（可选）</Label>
              <Input
                id='ai-supplier'
                value={state.supplierName}
                onChange={(e) => patch({ supplierName: e.target.value })}
                placeholder='例如 自营 / 外部渠道名'
              />
            </div>

            <div className='space-y-1.5'>
              <Label htmlFor='ai-note'>备注（可选）</Label>
              <Input
                id='ai-note'
                value={state.note}
                onChange={(e) => patch({ note: e.target.value })}
                placeholder='批次、用途或注意事项'
              />
            </div>
          </div>

          <div className='mt-4 space-y-3 border-t border-border/60 pt-4'>
            <div className='flex flex-wrap items-center justify-between gap-2'>
              <div>
                <div className='text-xs font-semibold'>工作时段与时区</div>
                <p className='text-[11px] text-muted-foreground'>
                  关闭时默认 24 小时全天接单；开启后仅在指定班次内参与调度。
                </p>
              </div>
              <label className='flex items-center gap-2 text-xs'>
                <Switch
                  checked={state.activeHoursEnabled}
                  onCheckedChange={(v) => patch({ activeHoursEnabled: v })}
                />
                启用工作时段
              </label>
            </div>

            {state.activeHoursEnabled ? (
              <div className='grid gap-3 rounded-lg border border-border/70 bg-muted/20 p-3 sm:grid-cols-3'>
                <div className='space-y-1'>
                  <Label htmlFor='ai-ah-start' className='text-xs'>
                    上班时间
                  </Label>
                  <Input
                    id='ai-ah-start'
                    type='time'
                    value={state.activeHoursStart}
                    onChange={(e) =>
                      patch({ activeHoursStart: e.target.value })
                    }
                  />
                </div>
                <div className='space-y-1'>
                  <Label htmlFor='ai-ah-end' className='text-xs'>
                    下班时间
                  </Label>
                  <Input
                    id='ai-ah-end'
                    type='time'
                    value={state.activeHoursEnd}
                    onChange={(e) => patch({ activeHoursEnd: e.target.value })}
                  />
                </div>
                <div className='space-y-1'>
                  <Label htmlFor='ai-ah-tz' className='text-xs'>
                    班次时区（可选）
                  </Label>
                  <Input
                    id='ai-ah-tz'
                    value={state.activeHoursTimezone}
                    onChange={(e) =>
                      patch({ activeHoursTimezone: e.target.value })
                    }
                    placeholder='留空跟随槽位时区'
                  />
                </div>
                <div className='flex flex-wrap items-center gap-1.5 sm:col-span-3'>
                  <span className='mr-1 text-xs text-muted-foreground'>
                    工作日：
                  </span>
                  {WEEKDAYS.map(([d, label]) => {
                    const on = state.activeHoursDays.includes(d)
                    return (
                      <button
                        key={d}
                        type='button'
                        aria-pressed={on}
                        onClick={() => toggleDay(d)}
                        className={cn(
                          'size-7 rounded-md border text-xs font-medium transition-colors',
                          on
                            ? 'border-primary bg-primary text-primary-foreground'
                            : 'border-border bg-background text-muted-foreground hover:text-foreground'
                        )}
                      >
                        {label}
                      </button>
                    )
                  })}
                </div>
              </div>
            ) : null}

            <div className='grid gap-3 sm:grid-cols-2'>
              <div className='space-y-1.5'>
                <Label htmlFor='ai-tz'>环境时区（IANA）</Label>
                <Input
                  id='ai-tz'
                  disabled={state.timezoneFollowProxy}
                  value={state.timezone}
                  onChange={(e) => patch({ timezone: e.target.value })}
                  placeholder='例如 Asia/Tokyo、America/Los_Angeles'
                />
              </div>
              <div className='flex items-end pb-2'>
                <label className='flex items-center gap-2 text-xs text-muted-foreground'>
                  <Switch
                    checked={state.timezoneFollowProxy}
                    onCheckedChange={(v) => patch({ timezoneFollowProxy: v })}
                  />
                  自动跟随所绑代理出口地理位置时区
                </label>
              </div>
            </div>
          </div>

          <div className='mt-4 space-y-3 border-t border-border/60 pt-4'>
            <div className='text-xs font-semibold'>调度容量与配额闸门</div>
            <div className='grid gap-3 sm:grid-cols-3'>
              <div className='space-y-1'>
                <Label htmlFor='ai-conc' className='text-xs'>
                  同时请求数 (1–256)
                </Label>
                <Input
                  id='ai-conc'
                  inputMode='numeric'
                  value={state.maxConcurrency}
                  onChange={(e) => patch({ maxConcurrency: e.target.value })}
                  placeholder='跟随套餐默认'
                />
              </div>
              <div className='space-y-1'>
                <Label htmlFor='ai-rpm' className='text-xs'>
                  每分钟请求 RPM
                </Label>
                <Input
                  id='ai-rpm'
                  inputMode='numeric'
                  value={state.maxRpm}
                  onChange={(e) => patch({ maxRpm: e.target.value })}
                  placeholder='跟随分档默认'
                />
              </div>
              <div className='space-y-1'>
                <Label htmlFor='ai-slots' className='text-xs'>
                  {isCodex ? '活跃对话上限 (0=不限)' : '会话占位上限 (1–20)'}
                </Label>
                <Input
                  id='ai-slots'
                  inputMode='numeric'
                  value={isCodex ? state.maxSessions : state.sessionSlots}
                  onChange={(e) =>
                    patch(
                      isCodex
                        ? { maxSessions: e.target.value }
                        : { sessionSlots: e.target.value }
                    )
                  }
                  placeholder='跟随默认'
                />
              </div>
              <div className='space-y-1'>
                <Label htmlFor='ai-l5' className='text-xs'>
                  5H 配额闸门 (30–100%)
                </Label>
                <Input
                  id='ai-l5'
                  inputMode='decimal'
                  value={state.limit5h}
                  onChange={(e) => patch({ limit5h: e.target.value })}
                  placeholder='30–100，如 95'
                />
              </div>
              <div className='space-y-1'>
                <Label htmlFor='ai-l7' className='text-xs'>
                  7D 配额闸门 (30–100%)
                </Label>
                <Input
                  id='ai-l7'
                  inputMode='decimal'
                  value={state.limit7d}
                  onChange={(e) => patch({ limit7d: e.target.value })}
                  placeholder='30–100，如 95'
                />
              </div>
              <div className='space-y-1'>
                <Label htmlFor='ai-daily' className='text-xs'>
                  {isCodex
                    ? '每日生图上限 (0=不限)'
                    : '每日新会话上限 (0=不限)'}
                </Label>
                <Input
                  id='ai-daily'
                  inputMode='numeric'
                  value={
                    isCodex ? state.dailyImageLimit : state.dailySessionLimit
                  }
                  onChange={(e) =>
                    patch(
                      isCodex
                        ? { dailyImageLimit: e.target.value }
                        : { dailySessionLimit: e.target.value }
                    )
                  }
                  placeholder='跟随全局'
                />
              </div>
              {!isCodex ? (
                <div className='space-y-1'>
                  <Label htmlFor='ai-level' className='text-xs'>
                    调度优先级 (1–10)
                  </Label>
                  <Input
                    id='ai-level'
                    inputMode='numeric'
                    value={state.scheduleLevel}
                    onChange={(e) => patch({ scheduleLevel: e.target.value })}
                    placeholder='留空按 7D 自动'
                  />
                </div>
              ) : null}
              <div className='space-y-1'>
                <Label htmlFor='ai-weight' className='text-xs'>
                  同级权重 (1–100)
                </Label>
                <Input
                  id='ai-weight'
                  inputMode='numeric'
                  value={state.weight}
                  onChange={(e) => patch({ weight: e.target.value })}
                  placeholder='10'
                />
              </div>
            </div>
          </div>

          <Collapsible
            open={advancedOpen}
            onOpenChange={setAdvancedOpen}
            className='mt-4 border-t border-border/60 pt-3'
          >
            <CollapsibleTrigger asChild>
              <button
                type='button'
                className='flex w-full items-center justify-between text-xs font-semibold text-muted-foreground hover:text-foreground'
              >
                <span>高级运行与上线选项</span>
                <ChevronDown
                  className={cn(
                    'size-4 transition-transform',
                    advancedOpen && 'rotate-180'
                  )}
                  aria-hidden
                />
              </button>
            </CollapsibleTrigger>
            <CollapsibleContent className='mt-3 space-y-3'>
              <div className='grid gap-3 sm:grid-cols-2'>
                {state.targetMode === 'new' ? (
                  <div className='space-y-1'>
                    <Label htmlFor='ai-runtime' className='text-xs'>
                      运行形态
                    </Label>
                    <Select
                      value={state.runtimeType || '__default__'}
                      onValueChange={(v) =>
                        patch({
                          runtimeType:
                            v === '__default__'
                              ? ''
                              : (v as 'docker' | 'kvm' | 'host'),
                        })
                      }
                    >
                      <SelectTrigger id='ai-runtime'>
                        <SelectValue />
                      </SelectTrigger>
                      <SelectContent>
                        <SelectItem value='__default__'>
                          跟随平台默认
                        </SelectItem>
                        {isCodex ? (
                          <SelectItem value='host'>宿主机 (推荐)</SelectItem>
                        ) : null}
                        <SelectItem value='docker'>容器 (Docker)</SelectItem>
                        <SelectItem value='kvm'>虚拟机 (KVM)</SelectItem>
                      </SelectContent>
                    </Select>
                  </div>
                ) : null}

                {!isCodex ? (
                  <div className='space-y-1'>
                    <Label htmlFor='ai-scheme' className='text-xs'>
                      出站认证头方案
                    </Label>
                    <Select
                      value={state.authScheme || '__default__'}
                      onValueChange={(v) =>
                        patch({
                          authScheme:
                            v === '__default__'
                              ? ''
                              : (v as 'authorization_bearer' | 'x_api_key'),
                        })
                      }
                    >
                      <SelectTrigger id='ai-scheme'>
                        <SelectValue />
                      </SelectTrigger>
                      <SelectContent>
                        <SelectItem value='__default__'>
                          跟随凭证类型默认
                        </SelectItem>
                        <SelectItem value='authorization_bearer'>
                          Authorization: Bearer
                        </SelectItem>
                        <SelectItem value='x_api_key'>x-api-key</SelectItem>
                      </SelectContent>
                    </Select>
                  </div>
                ) : null}
              </div>

              <div className='flex flex-wrap gap-5 pt-1 text-xs'>
                <label className='flex items-center gap-2'>
                  <Switch
                    checked={state.schedulable}
                    onCheckedChange={(v) => patch({ schedulable: v })}
                  />
                  导入后允许参与调度
                </label>
                {state.targetMode === 'new' ? (
                  <label className='flex items-center gap-2'>
                    <Switch
                      checked={state.autoStart}
                      onCheckedChange={(v) => patch({ autoStart: v })}
                    />
                    创建并导入后自动启动槽位
                  </label>
                ) : null}
              </div>
            </CollapsibleContent>
          </Collapsible>
        </section>

        <div className='flex flex-wrap items-center justify-between gap-3 rounded-xl border border-border/80 bg-card px-4 py-3'>
          <p className='text-xs text-muted-foreground'>
            {state.entryMode === 'oauth'
              ? state.draft
                ? 'OAuth 草稿已就绪，点击即可原子写入配置与凭证。'
                : '请先在上方完成 OAuth 认证，或切到「手动输入配置」。'
              : '提交前将校验所有配置项，失败时自动回滚新建槽位。'}
          </p>
          <Button
            type='button'
            loading={commit.isPending}
            onClick={() => commit.mutate()}
          >
            <UserPlus className='size-4' aria-hidden />
            {state.targetMode === 'new' ? '创建并导入账号' : '应用配置并导入'}
          </Button>
        </div>
      </div>

      <AccountImportPreviewCard
        state={state}
        selectedProxy={selectedProxy}
        selectedVm={selectedVm}
        now={now}
      />
    </div>
  )
}
