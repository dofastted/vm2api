import {
  lazy,
  Suspense,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
} from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import type {
  AutoStopSummary,
  CredentialHealthMode,
  CredentialLifecycleAggregate,
  CredentialLifecycleSummary,
  HealthVerdict,
  LiveModelCooldown,
  Vm,
  VmCircuit,
  VmProxySnap,
} from '@/types/panel-vm'
import {
  Check,
  Copy,
  Download,
  ExternalLink,
  KeyRound,
  Upload,
} from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { NO_AUTOFILL_INPUT_PROPS } from '@/lib/autofill'
import { copyText } from '@/lib/clipboard'
import type { GeminiPanelEvidence } from '@/lib/gemini-account-status'
import {
  type GeminiModelCatalogEntry,
  geminiAccountErrorText,
  geminiAuthorizationLabel,
  geminiEligibilityNotice,
  geminiLastTest,
  geminiInferenceErrorAction,
  geminiInferenceLabel,
  geminiInferenceErrorLabel,
  geminiModelAvailability,
  isGeminiQuotaUnprobeable,
  geminiUnschedulableLabel,
  safeGoogleAppealUrl,
  safeGoogleValidationUrl,
} from '@/lib/gemini-account-status'
import { geminiPlanLabel } from '@/lib/gemini-plan'
import { isGeminiHostIssue } from '@/lib/gemini-recovery'
import {
  GEMINI_AUTH_LINK_TIMEOUT_MS,
  geminiAuthWaitMessage,
  loginAuthCode,
} from '@/lib/login-terminal'
import { consumeSubmitEnter } from '@/lib/submit-enter'
import { resolveSubscriptionExpiry } from '@/lib/subscription-expiry'
import { cn } from '@/lib/utils'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Progress } from '@/components/ui/progress'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { Textarea } from '@/components/ui/textarea'
import { ConfirmDialog } from '@/components/confirm-dialog'
import {
  type LoginTerminalHandle,
  WsTerminal,
} from '@/components/ws-terminal-lazy'
import type { SupplierTag } from '@/features/afo/types'
import { usePendingLogin } from '@/features/auth/pending-login'
import { GeminiRedeemDialog } from '@/features/billing/gemini-redeem-dialog'
import {
  buildNodePoolsIndex,
  NodePoolBadges,
} from '@/features/pools/node-pool-badges'
import { WeightTierBadge } from '@/features/pools/pool-badges'
import { schedulerPoolsQueryOptions } from '@/features/pools/queries'
import {
  PROXY_RANDOM,
  geminiProxySelection,
  randomProxyIds,
  resolveAccountProxy,
} from '@/features/proxies/account-proxy'
import { verifyProxy } from '@/features/proxies/proxy-binding'
import { useGeminiSeatRetry } from '@/features/proxies/proxy-gemini-seats'
import { GeminiMaintenanceLink } from '@/features/settings/gemini-maintenance-link'
import { usersQueryOptions } from '@/features/users/queries'
import { AutoStopBadge } from '@/features/vm/auto-stop-badge'
import { CredentialLifecyclePanel } from '@/features/vm/credential-lifecycle-panel'
import { geminiSlot } from '@/features/vm/gemini-slot'
import { resolveOwnerUsername } from '@/features/vm/vm-owner'
import { useVmPerms } from '@/features/vm/vm-perms'
import {
  GEMINI_IMPORT_FORMAT_LABELS,
  type GeminiOAuthImportPayload,
  type ParsedGeminiImportResult,
  parseGeminiAccountImportText,
  readGeminiAccountImportFile,
} from './gemini-account-import'
import { GeminiImportProxy } from './gemini-import-proxy'
import {
  GeminiOnboardingNotice,
  GeminiOnboardingProgress,
  type GeminiOnboarding,
} from './gemini-onboarding'
import {
  GEMINI_INVENTORY_KEY as QUERY_KEY,
  GEMINI_ROOT as ROOT,
  type PAYLOAD_ISSUES,
  defaultGeminiEnvName,
  enableGeminiEnvironment,
  ensureGeminiOAuthImport,
  fetchGeminiCredentialJson,
  geminiBatchProxyIds,
  geminiInventoryOptions,
  geminiPayloadIssue,
  geminiProxyOptionLabel,
  geminiProxyOptions,
  type GeminiOAuthDraft,
  type GeminiProxy,
  geminiSeats,
  type GeminiSeats,
  geminiError,
  importGeminiProxyText,
  probeGeminiEnvironmentUsage,
  reauthorizeGeminiWithRt,
  syncGeminiEnvironment,
  triggerGeminiCredentialJsonDownload,
  unwrapGeminiEnvironment,
  useGeminiBusy,
  useGeminiMutation,
} from './gemini-operations'
import { GeminiProxyPanel } from './gemini-proxy-panel'

const GoogleAiPlanAccountCard = lazy(() =>
  import('@/features/settings/google-ai-plan-section').then((m) => ({
    default: m.GoogleAiPlanAccountCard,
  }))
)
const SubscriptionExpiryDialog = lazy(() =>
  import('@/features/vm/subscription-expiry-dialog').then((m) => ({
    default: m.SubscriptionExpiryDialog,
  }))
)
const VmPackageDialog = lazy(() =>
  import('@/features/vm/vm-package-dialog').then((m) => ({
    default: m.VmPackageDialog,
  }))
)
const GeminiTestPanel = lazy(() =>
  import('./gemini-test-panel').then((m) => ({ default: m.GeminiTestPanel }))
)

type QuotaReading = {
  remaining_fraction: number | null
  reset_at: string | null
}

export type GeminiInferenceStatus = {
  state: 'running' | 'completed' | 'failed' | 'cancelled'
  model: string
  started_at: string
  finished_at: string | null
  error_code: string | null
  error_detail?: string | null
  upstream_reason?: string | null
  validation_url?: string | null
  appeal_url?: string | null
}

export type GeminiCragLicense = {
  product: string
  status: string
  valid: boolean
  seat_required?: boolean
  scope?: string | null
  seat?: number | null
  payload_key_id?: string | null
  sync_pending?: boolean
  expires_at?: number | null
  code?: string | null
  message?: string | null
}

export type GeminiCragSubscription = {
  configured: boolean
  active: boolean
  product: string
  host_id: string | null
  sync_pending: boolean
  version: number | null
  revision: number | null
  issued_at: number | null
  expires_at: number | null
  slot_limit: number | 'unlimited'
  used_slots: number | null
  available_slots: number | null
  reclaim_supported: boolean
}

export type GeminiEnvironmentUsage = {
  today_cost: number
  today_requests: number
  today_tokens: number
  today_input_tokens: number
  today_output_tokens: number
  today_cache_read_tokens: number
  today_cache_creation_tokens: number
  cache_hit_rate: number | null
  window_5h_cost: number
  window_5h_requests: number
  window_5h_tokens: number
  window_7d_cost: number
  window_7d_requests: number
  window_7d_success: number
  window_7d_errors: number
  window_7d_tokens: number
  requests?: number
  total_cost: number
  total_tokens: number
  health_24h: Array<[number, number]> | null
}

export type GeminiEnvironmentRestriction = {
  reason: string
  text: string
  until: number | null
}

export type GeminiEnvironmentUnschedulable = {
  reason: string
  detail?: string
  at?: string
  upstream_status?: number
  error_code?: string
  upstream_reason?: string | null
  validation_url?: string | null
  appeal_url?: string | null
  permanent?: boolean
}

export type GeminiComputerGeo = {
  country?: string | null
  iso3166?: string | null
  region?: string | null
  region_code?: string | null
  city?: string | null
  timezone?: string | null
  locale?: string | null
  source?: string | null
}

export type GeminiComputerProfile = {
  schema_version?: number | null
  platform?: string | null
  fingerprint_rev?: number | null
  created_at?: string | null
  updated_at?: string | null
  egress?: {
    bound_ip?: string | null
    request_ip_address?: string | null
    use_client_ip_as_quota_user?: boolean | null
    block_in_embargoed_countries?: boolean | null
    geo?: GeminiComputerGeo | null
  } | null
  device?: {
    hostname?: string | null
    mac_address?: string | null
    machine_id?: string | null
    hardware_uuid?: string | null
    hardware_identifier?: string | null
    device_fingerprint?: string | null
    installation_id?: string | null
    clearcut_device_id?: string | null
    source_profile?: string | null
    os_name?: string | null
    os_version?: string | null
    timezone?: string | null
    locale?: string | null
  } | null
  account?: {
    principal_email?: string | null
    oauth_client_id?: string | null
    tos_accepted?: boolean | null
    is_gcp_tos?: boolean | null
    has_firebase_id_token?: boolean | null
  } | null
  telemetry?: {
    enabled?: boolean | null
    mode?: string | null
    clearcut_per_device_sampling?: boolean | null
  } | null
}

export type GeminiEnvironment = GeminiPanelEvidence & {
  plan_hidden?: boolean
  proxy_view?: VmProxySnap | null
  id: string
  slot_code?: string | null
  slot_seq?: number | null
  email?: string | null
  name: string
  proxy_id: string | null
  telemetry_enabled?: boolean | null
  effective_telemetry_enabled?: boolean
  computer_profile?: GeminiComputerProfile | null
  owner_user_id?: string | null
  supplier?: SupplierTag | null
  supplier_id?: string | null
  supplier_name?: string | null
  subscription_expires_at?: string | null
  subscription_expires_source?: 'manual' | 'oauth' | null
  mock?: boolean
  experimental?: boolean
  status?: string | null
  google_account_status?: string | null
  account_health?:
    import('@/lib/gemini-account-status').GeminiAccountHealth | null
  operator_disabled?: boolean
  schedule_state?: 'on' | 'off' | 'unschedulable'
  validation_url?: string | null
  appeal_url?: string | null
  disabled_reason?: string | null
  schedule_disabled_reason?: string | null
  last_error?: string | null
  schedulable?: boolean
  availability_state?: 'available' | 'unavailable'
  restricted?: boolean
  restrict_reasons?: string[]
  unavailable_reasons?: string[]
  health_mode?: CredentialHealthMode | null
  health_verdict?: HealthVerdict | null
  model_cooldowns?: LiveModelCooldown[]
  schedule_level?: number
  schedule_level_mode?: 'auto' | 'manual'
  weight?: number
  unschedulable?: GeminiEnvironmentUnschedulable | null
  unschedulable_reason?: string | null
  unschedulable_detail?: string | null
  unschedulable_at?: string | null
  restriction?: GeminiEnvironmentRestriction | null
  circuit?: VmCircuit | null
  auth_state:
    'unverified' | 'authorizing' | 'authorized' | 'reauth_required' | 'disabled'
  runtime_ready: boolean
  billing_ready: boolean
  proxy_ready?: boolean
  auth_method: 'oauth' | 'api_key'
  oauth_imported?: boolean
  kernel_version: string | null
  max_concurrency?: number
  concurrency_override?: boolean
  max_sessions?: number
  max_sessions_override?: boolean
  effective_max_concurrency?: number
  sticky_overflow?: number
  sticky_overflow_usable?: number
  sticky_overflow_limit?: Vm['sticky_overflow_limit']
  active_slots?: number
  active_sessions?: number
  inflight?: number
  queue_depth?: number
  rpm?: number
  usage?: GeminiEnvironmentUsage | null
  lifetime_usage?: { cost: number; tokens: number; requests?: number } | null
  credential_lifecycle?: CredentialLifecycleSummary | null
  credential_aggregate?: CredentialLifecycleAggregate | null
  credential_history?: CredentialLifecycleSummary[]
  auto_stop?: AutoStopSummary | null
  created_at: string | null
  updated_at: string | null
  models: string[]
  models_discovered?: boolean
  model_efforts?: Record<
    string,
    { supported_efforts: string[]; default_effort: string }
  >
  last_inference?: GeminiInferenceStatus | null
  crag_license?: GeminiCragLicense | null
  onboarding?: GeminiOnboarding | null
  account: {
    state: 'ok' | 'partial' | 'error' | 'reauth_required'
    checked_at: string | null
    data_at?: string | null
    usage_source?: string | null
    email: string | null
    principal_email?: string | null
    project_id: string | null
    region: string | null
    plan: string | null
    plan_id?: string | null
    expires_at: string | null
    eligibility?:
      | 'verification_required'
      | 'location_unsupported'
      | 'client_unsupported'
      | 'ineligible'
      | null
    upstream_reason?: string | null
    validation_url?: string | null
    appeal_url?: string | null
    error_code?: string | null
    error_message?: string | null
    http_status?: number | null
    model_catalog?: GeminiModelCatalogEntry[]
    quotas: (QuotaReading & { model: string })[]
    quota_groups?: {
      name: string
      windows: (QuotaReading & { id: string; period: '5h' | 'weekly' })[]
    }[]
    usage_groups?: {
      name: string
      description?: string | null
      buckets: unknown[]
    }[]
    credits: { type: string; amount: string }[]
  } | null
}

export type GeminiInventory = {
  available: boolean
  mock?: boolean
  experimental?: boolean
  stale?: boolean
  stale_age_ms?: number
  host_error?: string | null
  host_message?: string
  payload_state?:
    | 'installed'
    | 'install_on_create'
    | 'awaiting_redemption'
    | 'not_configured'
    | 'invalid'
    | 'unknown'
  payload_mode?: 'legacy_release' | 'crag_subscription' | 'experimental_mock'
  payload_issue?: keyof typeof PAYLOAD_ISSUES | null
  release_activated?: boolean | null
  oauth_runtime_issue?: keyof typeof OAUTH_ISSUES | null
  crag_subscription?: GeminiCragSubscription | null
  environments: GeminiEnvironment[]
}

const CRAG_LICENSE_SANDBOX_CODES = new Set([
  'gemini_sandbox_apparmor_restricted',
  'gemini_sandbox_unavailable',
  'gemini_crag_host_dir_permission_denied',
  'gemini_crag_host_dir_missing',
])

const CRAG_LICENSE_HOST_RESOURCE_CODES = new Set([
  'gemini_host_resource_exhausted',
])

function cragLicenseSeatActionBlocked(code?: string | null) {
  if (!code) return false
  return (
    CRAG_LICENSE_SANDBOX_CODES.has(code) ||
    CRAG_LICENSE_HOST_RESOURCE_CODES.has(code)
  )
}

const OAUTH_ISSUES = {
  gemini_oauth_tools_missing: '宿主缺少 Google 授权所需工具。',
  gemini_egress_unavailable: '宿主缺少可用的 kin-egress。',
  gemini_ipv4_forwarding_unavailable: '宿主 IPv4 转发未就绪。',
  gemini_sandbox_apparmor_restricted:
    '宿主机 AppArmor 限制了非特权 user namespace，导致 Gemini 沙箱无法启动，请前往「设置 › Google › 宿主」修复或在宿主机运行 prepare-gemini。',
  gemini_sandbox_unavailable:
    '宿主机非特权沙箱（bwrap）不可用，无法启动 Gemini 隔离进程。',
  gemini_crag_host_dir_permission_denied:
    '宿主机沙箱无权访问 CRAGGemini 公共授权目录，请保持 data/private 私有权限并同步最新 Gemini 宿主脚本后重试。',
  gemini_crag_host_dir_missing:
    '宿主机 CRAGGemini 公共授权目录缺失或无效，请前往「设置 › Google › 宿主」诊断修复。',
}

export function GeminiStartupStatus({
  inventory,
}: {
  inventory: GeminiInventory
}) {
  if (!inventory.available)
    return (
      <div className='space-y-2'>
        <p role='status' className='text-sm'>
          {inventory.host_message || '未检测到可用的 Gemini 宿主服务。'}
        </p>
        <GeminiMaintenanceLink />
      </div>
    )
  const payloadIssue = geminiPayloadIssue(inventory)
  return (
    <div className='space-y-1 text-sm'>
      {payloadIssue ? <p role='status'>{payloadIssue}</p> : null}
      {inventory.payload_state === 'awaiting_redemption' ? (
        <p role='status'>
          CRAGGemini 内核已安装，等待兑换。请前往{' '}
          <Link to='/crag-subscription' className='text-primary underline'>
            订阅 CRAG
          </Link>{' '}
          兑换当前版本的 CRAGGemini 内核。
        </p>
      ) : null}
      {inventory.payload_state === 'install_on_create' ? (
        <p role='status'>首次创建时自动校验并安装 Gemini 内核和官方 CLI。</p>
      ) : null}
      {inventory.payload_mode === 'crag_subscription' ? (
        inventory.crag_subscription?.active ? (
          <p role='status'>
            CRAGGemini 宿主订阅已激活（授权名额{' '}
            {inventory.crag_subscription.used_slots ?? 0} /{' '}
            {inventory.crag_subscription.slot_limit === 'unlimited'
              ? '不限'
              : inventory.crag_subscription.slot_limit}
            ，剩余 {inventory.crag_subscription.available_slots ?? '—'}
            {inventory.crag_subscription.expires_at
              ? ` · 到期 ${localTime(new Date(inventory.crag_subscription.expires_at * 1000).toISOString())}`
              : ''}
            ）。
          </p>
        ) : inventory.crag_subscription?.sync_pending ? (
          <p role='status'>
            CRAGGemini
            宿主订阅正在同步上次变更（已兑换记录仍保留），请点击「继续同步订阅」或稍候自动恢复。
          </p>
        ) : (
          <p role='status'>
            CRAGGemini 宿主订阅未激活：OAuth
            环境需先兑换订阅码并绑定授权名额后方可调度与测试。
          </p>
        )
      ) : null}
      {inventory.oauth_runtime_issue ? (
        <p role='status'>{OAUTH_ISSUES[inventory.oauth_runtime_issue]}</p>
      ) : null}
      {payloadIssue || inventory.oauth_runtime_issue ? (
        <GeminiMaintenanceLink />
      ) : null}
    </div>
  )
}

const ACCOUNT_LABELS = {
  ok: '已读取',
  partial: '部分数据未返回',
  error: '读取失败，可能显示上次成功的数据',
  reauth_required: '凭据已失效，可能显示上次成功的数据',
}

function localTime(value?: string | null) {
  if (!value) return '—'
  const date = new Date(value)
  return Number.isNaN(date.getTime()) || date.getTime() <= 0
    ? '—'
    : date.toLocaleString()
}

const percent = new Intl.NumberFormat(undefined, {
  style: 'percent',
  maximumFractionDigits: 2,
})

function QuotaRow({
  label,
  reading,
  badge,
}: {
  label: string
  reading: QuotaReading
  badge?: { text: string; tone: 'ok' | 'bad' | 'muted' } | null
}) {
  const remaining = reading.remaining_fraction
  return (
    <li className='grid gap-x-4 gap-y-1 py-2.5 text-sm sm:grid-cols-[minmax(0,1fr)_auto]'>
      <span className='flex flex-wrap items-center gap-1.5 break-all'>
        <span>{label}</span>
        {badge ? (
          <span
            className={cn(
              'rounded px-1.5 py-0.5 text-[11px] font-medium',
              badge.tone === 'bad'
                ? 'bg-destructive/15 text-destructive'
                : badge.tone === 'ok'
                  ? 'bg-emerald-500/15 text-emerald-700 dark:text-emerald-300'
                  : 'bg-muted text-muted-foreground'
            )}
          >
            {badge.text}
          </span>
        ) : null}
      </span>
      <span className='tabular-nums'>
        {remaining === null
          ? '未提供比例'
          : `已用 ${percent.format(1 - remaining)} · 剩余 ${percent.format(remaining)}`}
      </span>
      <span className='text-xs text-muted-foreground'>
        重置 {localTime(reading.reset_at)}
      </span>
      {remaining === null ? null : (
        <Progress
          aria-hidden='true'
          className='my-auto h-1.5'
          value={(1 - remaining) * 100}
        />
      )}
    </li>
  )
}

function AntigravityUsage({ environment }: { environment: GeminiEnvironment }) {
  const account = environment.account
  const isOAuth = environment.auth_method === 'oauth'
  const isStale =
    account?.state === 'error' ||
    account?.state === 'reauth_required' ||
    environment.quota_status?.snapshot_state === 'stale'
  const unprobeable = isGeminiQuotaUnprobeable(environment)
  const showQuota =
    isOAuth &&
    !unprobeable &&
    environment.quota_status?.snapshot_state !== 'stale'
  const groups = showQuota
    ? (account?.quota_groups?.filter((group) => group.windows.length) ?? [])
    : []
  const modelAvailability = showQuota
    ? geminiModelAvailability(environment)
    : null
  const modelRows = modelAvailability?.models ?? []
  return (
    <section className='space-y-3 border-b pb-4' aria-label='额度与使用分析'>
      <h3 className='text-base font-semibold'>
        {isOAuth ? 'Antigravity 额度与使用分析' : 'Gemini 使用分析'}
      </h3>
      {isOAuth ? (
        <>
          {isStale && account ? (
            <p role='status' className='text-sm text-muted-foreground'>
              {account.state === 'error' || account.state === 'reauth_required'
                ? ACCOUNT_LABELS[account.state]
                : '额度快照已过期，待刷新'}{' '}
              · 数据时间 {localTime(account.data_at || account.checked_at)}
            </p>
          ) : null}
          {groups.length ? (
            <div className='space-y-3'>
              <p className='text-sm text-muted-foreground'>
                上游共享额度，同组模型不重复合计。
              </p>
              {groups.map((group) => (
                <div key={group.windows[0].id} className='space-y-1'>
                  <h4 className='text-sm font-medium break-words'>
                    {group.name}
                  </h4>
                  <ul className='divide-y border-y'>
                    {group.windows.map((window) => (
                      <QuotaRow
                        key={window.id}
                        label={window.period === '5h' ? '5 小时' : '每周'}
                        reading={window}
                      />
                    ))}
                  </ul>
                </div>
              ))}
            </div>
          ) : (
            <p className='text-sm text-muted-foreground'>
              {unprobeable
                ? '当前计划不支持前置额度探测，额度可用性按实际请求上游返回判定。'
                : '共享额度窗口未提供。'}
            </p>
          )}
          {modelRows.length ? (
            <details open={!groups.length}>
              <summary className='cursor-pointer text-sm font-medium'>
                按模型查看（可用 {modelAvailability!.availableCount}/
                {modelRows.length}）
              </summary>
              <p className='mt-1 text-xs text-muted-foreground'>
                与下方可用模型列表采用同一策略折叠口径，模型读数不与共享窗口叠加。
              </p>
              <ul className='mt-1 divide-y border-y'>
                {modelRows.map((item) => (
                  <QuotaRow
                    key={item.publicId}
                    label={item.publicId}
                    reading={{
                      remaining_fraction: item.remainingFraction,
                      reset_at: item.resetAt,
                    }}
                    badge={
                      item.exhausted
                        ? { text: '已耗尽', tone: 'bad' }
                        : item.remainingFraction != null
                          ? { text: '可用', tone: 'ok' }
                          : { text: '未上报额度', tone: 'muted' }
                    }
                  />
                ))}
              </ul>
            </details>
          ) : null}
          <p className='text-sm break-words'>
            <span className='text-muted-foreground'>
              AI Credits 余额（不等同于费用）：
            </span>
            {account?.credits
              .map((credit) => `${credit.type}: ${credit.amount}`)
              .join('、') || '未提供'}
          </p>
        </>
      ) : (
        <p className='text-sm text-muted-foreground'>
          Gemini API Key 不提供 Antigravity 订阅额度。
        </p>
      )}
      <p className='text-xs text-muted-foreground'>
        {environment.billing_ready
          ? '本地逐回合用量已接入请求日志与计费统计；上方额度窗口仅反映上游订阅余量。'
          : '本地逐回合用量尚不可用；请求数、Token 和费用不从额度变化推算。'}
      </p>
      <CredentialLifecyclePanel
        lifecycle={environment.credential_lifecycle}
        aggregate={environment.credential_aggregate}
        history={environment.credential_history}
        compact
      />
    </section>
  )
}

export function GeminiBasicPrefs({
  environment,
  busy,
}: {
  environment: GeminiEnvironment
  busy: boolean
}) {
  const client = useQueryClient()
  const users = useQuery(usersQueryOptions())
  const poolsQ = useQuery({
    ...schedulerPoolsQueryOptions(),
    retry: false,
  })
  const belongingPools = buildNodePoolsIndex(poolsQ.data).get(environment.id)
  const [name, setName] = useState(environment.name || '')
  const effectiveConcurrency = environment.effective_max_concurrency
  const savedConcurrency = String(
    environment.max_concurrency ?? effectiveConcurrency ?? ''
  )
  const [concurrency, setConcurrency] = useState(savedConcurrency)
  const savedSessions = String(environment.max_sessions ?? '')
  const ownConcurrency =
    environment.concurrency_override ?? environment.max_concurrency != null
  const ownSessions = environment.max_sessions_override === true
  const [sessions, setSessions] = useState(savedSessions)
  const [customConcurrency, setCustomConcurrency] = useState(ownConcurrency)
  const [customSessions, setCustomSessions] = useState(ownSessions)
  const [weight, setWeight] = useState(
    environment.weight != null ? String(environment.weight) : ''
  )
  const [levelMode, setLevelMode] = useState<'auto' | 'manual'>(
    environment.schedule_level_mode === 'manual' ? 'manual' : 'auto'
  )
  const [level, setLevel] = useState<number>(
    typeof environment.schedule_level === 'number' &&
      environment.schedule_level >= 1 &&
      environment.schedule_level <= 10
      ? environment.schedule_level
      : 5
  )

  useEffect(() => {
    setName(environment.name || '')
    setConcurrency(savedConcurrency)
    setSessions(savedSessions)
    setCustomConcurrency(ownConcurrency)
    setCustomSessions(ownSessions)
    setWeight(environment.weight != null ? String(environment.weight) : '')
    setLevelMode(
      environment.schedule_level_mode === 'manual' ? 'manual' : 'auto'
    )
    setLevel(
      typeof environment.schedule_level === 'number' &&
        environment.schedule_level >= 1 &&
        environment.schedule_level <= 10
        ? environment.schedule_level
        : 5
    )
  }, [
    environment.id,
    environment.name,
    savedConcurrency,
    savedSessions,
    ownConcurrency,
    ownSessions,
    environment.weight,
    environment.schedule_level,
    environment.schedule_level_mode,
  ])

  const save = useGeminiMutation({
    mutationFn: async () => {
      const payload: Record<string, unknown> = {
        name: name.trim(),
        schedule_level: levelMode === 'manual' ? level : null,
      }
      if (!customConcurrency && ownConcurrency) payload.max_concurrency = null
      if (
        customConcurrency &&
        (!ownConcurrency || concurrency !== savedConcurrency)
      ) {
        const parsed = Number(concurrency.trim())
        if (!Number.isSafeInteger(parsed) || parsed < 1 || parsed > 64) {
          throw new Error('同时请求数上限必须为 1 到 64 的整数')
        }
        payload.max_concurrency = parsed
      }
      if (!customSessions && ownSessions) payload.max_sessions = null
      if (customSessions && (!ownSessions || sessions !== savedSessions)) {
        const parsed = Number(sessions.trim())
        if (!Number.isSafeInteger(parsed) || parsed < 1 || parsed > 256) {
          throw new Error('会话位必须为 1 到 256 的整数')
        }
        payload.max_sessions = parsed
      }
      if (weight.trim() === '') {
        if (environment.weight != null && environment.weight !== 10) {
          payload.weight = null
        }
      } else {
        const parsedWeight = Number(weight.trim())
        if (
          !Number.isSafeInteger(parsedWeight) ||
          parsedWeight < 1 ||
          parsedWeight > 100
        ) {
          throw new Error('同级权重必须为 1 到 100 的整数')
        }
        if (parsedWeight !== environment.weight) {
          payload.weight = parsedWeight
        }
      }
      const updated = await api<GeminiEnvironment>(
        `${ROOT}/environments/${encodeURIComponent(environment.id)}/prefs`,
        {
          method: 'PATCH',
          body: JSON.stringify(payload),
        }
      )
      await syncGeminiEnvironment(client, updated)
    },
    onSuccess: () => toast.success('已保存基础与调度配置'),
    onError: (err: Error) => toast.error(err.message),
  })

  const ownerLabel = resolveOwnerUsername(
    environment.owner_user_id,
    users.data?.items
  )

  return (
    <details className='rounded-lg border border-border/70 px-3.5 py-2.5'>
      <summary className='flex cursor-pointer flex-wrap items-center justify-between gap-2 text-sm font-medium'>
        <span>基础与调度配置</span>
        <span className='text-xs font-normal text-muted-foreground'>
          {environment.name} · {levelMode === 'manual' ? `P${level}` : '自动'} ·
          权重 {environment.weight ?? 10} · 属主 {ownerLabel}
        </span>
      </summary>
      <div className='mt-3 space-y-3 border-t pt-3' aria-label='基础与调度配置'>
        <div className='grid gap-3 sm:grid-cols-3'>
          <div className='space-y-1.5'>
            <Label htmlFor={`gemini-pref-name-${environment.id}`}>
              显示名称
            </Label>
            <Input
              id={`gemini-pref-name-${environment.id}`}
              maxLength={80}
              value={name}
              disabled={busy || save.isPending}
              onChange={(e) => setName(e.target.value)}
            />
          </div>
          <div className='space-y-1.5'>
            <Label htmlFor={`gemini-pref-conc-${environment.id}`}>
              同时请求数上限（1–64）·{' '}
              {customConcurrency ? '已自定义' : '跟随默认'}
            </Label>
            <Input
              id={`gemini-pref-conc-${environment.id}`}
              type='number'
              min={1}
              max={64}
              step={1}
              placeholder={savedConcurrency ? '请输入 1–64' : '使用池默认值'}
              value={concurrency}
              disabled={busy || save.isPending || !customConcurrency}
              onChange={(e) => setConcurrency(e.target.value)}
            />
            <Button
              size='sm'
              variant='outline'
              disabled={busy || save.isPending}
              onClick={() => setCustomConcurrency(!customConcurrency)}
            >
              {customConcurrency ? '恢复跟随并发默认值' : '自定义并发'}
            </Button>
            {effectiveConcurrency != null &&
            effectiveConcurrency !== environment.max_concurrency ? (
              <p className='text-[11px] text-muted-foreground'>
                当前生效上限：{effectiveConcurrency}
              </p>
            ) : null}
          </div>
          <div className='space-y-1.5'>
            <Label htmlFor={`gemini-pref-sessions-${environment.id}`}>
              会话位（1–256）· {customSessions ? '已自定义' : '跟随默认'}
            </Label>
            <Input
              id={`gemini-pref-sessions-${environment.id}`}
              type='number'
              min={1}
              max={256}
              value={sessions}
              disabled={busy || save.isPending || !customSessions}
              onChange={(event) => setSessions(event.target.value)}
            />
            <Button
              size='sm'
              variant='outline'
              disabled={busy || save.isPending}
              onClick={() => setCustomSessions(!customSessions)}
            >
              {customSessions ? '恢复跟随会话默认值' : '自定义会话位'}
            </Button>
          </div>
          <div className='space-y-1.5'>
            <Label htmlFor={`gemini-pref-weight-${environment.id}`}>
              同级权重（1–100）
            </Label>
            <Input
              id={`gemini-pref-weight-${environment.id}`}
              type='number'
              min={1}
              max={100}
              step={1}
              placeholder='默认（10）'
              value={weight}
              disabled={busy || save.isPending}
              onChange={(e) => setWeight(e.target.value)}
            />
          </div>
        </div>
        <div className='space-y-1.5'>
          <div className='flex flex-wrap items-center justify-between gap-2 text-sm'>
            <span className='font-medium'>权重模式与权重等级（1–10）</span>
            <div className='flex flex-wrap items-center gap-1.5'>
              <WeightTierBadge
                tier={levelMode === 'manual' ? level : 5}
                mode={levelMode}
              />
              <span className='text-xs text-muted-foreground'>
                {levelMode === 'manual' ? `P${level} · manual` : 'P5 · auto'}
              </span>
            </div>
          </div>
          <div
            role='radiogroup'
            aria-label='Gemini 调度优先级'
            className='flex flex-wrap items-center gap-1'
          >
            <button
              type='button'
              role='radio'
              aria-checked={levelMode === 'auto'}
              disabled={busy || save.isPending}
              onClick={() => setLevelMode('auto')}
              className={cn(
                'h-7 rounded-md border px-2 text-xs font-medium transition-colors',
                levelMode === 'auto'
                  ? 'border-primary bg-primary text-primary-foreground'
                  : 'border-border bg-background text-muted-foreground hover:bg-muted'
              )}
            >
              自动
            </button>
            {[1, 2, 3, 4, 5, 6, 7, 8, 9, 10].map((n) => (
              <button
                key={n}
                type='button'
                role='radio'
                aria-checked={levelMode === 'manual' && level === n}
                disabled={busy || save.isPending}
                onClick={() => {
                  setLevelMode('manual')
                  setLevel(n)
                }}
                className={cn(
                  'h-7 w-7 rounded-md border font-mono text-xs font-semibold tabular-nums transition-colors',
                  levelMode === 'manual' && level === n
                    ? 'border-primary bg-primary text-primary-foreground'
                    : 'border-border bg-background text-muted-foreground hover:bg-muted'
                )}
              >
                {n}
              </button>
            ))}
          </div>
        </div>
        <div className='flex flex-wrap items-center justify-between gap-2 text-xs'>
          <div className='flex flex-wrap items-center gap-1.5'>
            <span className='text-muted-foreground'>所属分组池：</span>
            {belongingPools?.length ? (
              <NodePoolBadges pools={belongingPools} maxVisible={4} />
            ) : (
              <span className='text-muted-foreground'>未加入分组池</span>
            )}
          </div>
          <Link
            to='/pools'
            className='m-tap text-primary underline underline-offset-4'
          >
            管理分组池 →
          </Link>
        </div>
        <div className='flex items-center gap-2'>
          <Button
            type='button'
            size='sm'
            disabled={busy || save.isPending}
            onClick={() => save.mutate(undefined)}
          >
            {save.isPending ? '保存中…' : '保存配置'}
          </Button>
        </div>
      </div>
    </details>
  )
}

function EnvironmentData({
  environment,
  proxy,
  now,
}: {
  environment: GeminiEnvironment
  proxy?: GeminiProxy | null
  now?: number
}) {
  const account = environment.account
  const perms = useVmPerms()
  const [subDialogOpen, setSubDialogOpen] = useState(false)
  const envVm = useMemo(() => geminiSlot(environment), [environment])
  const subExpiry = resolveSubscriptionExpiry(envVm, now)
  const lastTest = geminiLastTest(environment)
  return (
    <dl className='grid gap-2 text-sm sm:grid-cols-2 lg:grid-cols-3'>
      <div>
        <dt className='text-muted-foreground'>凭证</dt>
        <dd>{geminiAuthorizationLabel(environment)}</dd>
      </div>
      <div>
        <dt className='text-muted-foreground'>绑定代理</dt>
        <dd>
          {proxy
            ? geminiProxyOptionLabel(proxy)
            : (environment.proxy_id ?? '未绑定')}
          {environment.proxy_id && environment.proxy_ready === false
            ? ' · 不可用'
            : null}
        </dd>
      </div>
      <div>
        <dt className='text-muted-foreground'>最近测试模型</dt>
        <dd>{geminiInferenceLabel(environment)}</dd>
        {lastTest ? (
          <dd className='text-xs [overflow-wrap:anywhere] text-muted-foreground'>
            {lastTest.model} ·{' '}
            {localTime(lastTest.finished_at || lastTest.started_at)}
            {lastTest.state === 'failed'
              ? ` · ${geminiInferenceErrorLabel(
                  lastTest.error_code,
                  lastTest.upstream_reason
                )}`
              : ''}
          </dd>
        ) : null}
        {lastTest?.state === 'failed' && lastTest.error_detail ? (
          <dd className='mt-1 rounded border border-destructive/20 bg-destructive/5 px-2 py-1 font-mono text-xs [overflow-wrap:anywhere] text-foreground/90'>
            {lastTest.upstream_reason ? `${lastTest.upstream_reason}: ` : ''}
            {lastTest.error_detail}
          </dd>
        ) : null}
        {lastTest?.state === 'failed' &&
        geminiInferenceErrorAction(
          lastTest.error_code,
          lastTest.upstream_reason
        ) ? (
          <dd className='mt-0.5 text-xs text-muted-foreground'>
            {geminiInferenceErrorAction(
              lastTest.error_code,
              lastTest.upstream_reason
            )}
          </dd>
        ) : null}
        {lastTest?.state === 'failed' &&
        (safeGoogleAppealUrl(lastTest.appeal_url ?? lastTest.validation_url) ||
          safeGoogleValidationUrl(lastTest.validation_url)) ? (
          <dd className='mt-1'>
            {(() => {
              const appeal = safeGoogleAppealUrl(
                lastTest.appeal_url ?? lastTest.validation_url
              )
              const verify = safeGoogleValidationUrl(lastTest.validation_url)
              const href = appeal || verify
              if (!href) return null
              return (
                <a
                  href={href}
                  target='_blank'
                  rel='noopener noreferrer'
                  className='inline-flex items-center gap-1 text-xs font-medium text-primary underline underline-offset-4'
                >
                  {appeal ? '打开 Google 申诉页' : '打开 Google 验证页'}
                  <ExternalLink className='size-3' />
                </a>
              )
            })()}
          </dd>
        ) : null}
      </div>
      {environment.auth_method === 'oauth' && environment.crag_license ? (
        <div>
          <dt className='text-muted-foreground'>CRAGGemini 授权名额</dt>
          <dd>
            {environment.crag_license.valid
              ? environment.crag_license.seat
                ? `已绑定授权名额 #${environment.crag_license.seat}`
                : '许可有效'
              : geminiInferenceErrorLabel(
                  environment.crag_license.code ?? 'license_required'
                )}
          </dd>
          {!environment.crag_license.valid &&
          geminiInferenceErrorAction(
            environment.crag_license.code ?? 'license_required'
          ) ? (
            <dd className='mt-0.5 text-xs text-muted-foreground'>
              {geminiInferenceErrorAction(
                environment.crag_license.code ?? 'license_required'
              )}
            </dd>
          ) : null}
        </div>
      ) : null}
      <div>
        <dt className='text-muted-foreground'>账号</dt>
        <dd className='break-all'>{account?.email || '未提供'}</dd>
      </div>
      <div>
        <dt className='text-muted-foreground'>项目 / 地区 / 订阅</dt>
        <dd>
          {account?.project_id || '—'} / {account?.region || '—'} /{' '}
          {geminiPlanLabel(account) || '—'}
        </dd>
      </div>
      <div>
        <dt className='text-muted-foreground'>凭据有效期</dt>
        <dd>{localTime(account?.expires_at)}</dd>
      </div>
      <div>
        <dt className='text-muted-foreground'>订阅到期</dt>
        <dd className='flex flex-wrap items-center gap-1.5'>
          <span
            className={cn(
              subExpiry?.tone === 'bad' && 'text-[color:var(--status-bad)]',
              subExpiry?.tone === 'warn' && 'text-[color:var(--status-warn)]',
              subExpiry?.tone === 'caution' &&
                'text-[color:var(--status-caution)]',
              !subExpiry && 'text-muted-foreground'
            )}
            title={subExpiry?.title}
          >
            {subExpiry ? subExpiry.detailText : '—'}
          </span>
          {subExpiry ? (
            <span className='rounded bg-muted px-1 py-0.5 text-[10px] text-muted-foreground'>
              {subExpiry.source === 'manual' ? '手工' : '凭证'}
            </span>
          ) : null}
          {perms.admin ? (
            <>
              <Button
                type='button'
                size='sm'
                variant='ghost'
                className='h-5 px-1.5 text-xs text-primary'
                onClick={() => setSubDialogOpen(true)}
              >
                {subExpiry ? '修改' : '设置'}
              </Button>
              {subDialogOpen ? (
                <Suspense fallback={null}>
                  <SubscriptionExpiryDialog
                    vm={envVm}
                    open={subDialogOpen}
                    onOpenChange={setSubDialogOpen}
                  />
                </Suspense>
              ) : null}
            </>
          ) : null}
        </dd>
      </div>
      <div className='sm:col-span-2 lg:col-span-3'>
        <dt className='text-muted-foreground'>数据状态</dt>
        <dd>
          {account
            ? `${ACCOUNT_LABELS[account.state]} · 最近检查 ${localTime(account.checked_at)}`
            : '尚未读取'}
        </dd>
        {account &&
        (account.state === 'error' ||
          account.state === 'reauth_required' ||
          account.error_message ||
          account.error_code) ? (
          <dd className='mt-1 text-xs text-destructive'>
            {geminiAccountErrorText(account)}
          </dd>
        ) : null}
      </div>
      {environment.onboarding &&
      environment.onboarding.status !== 'completed' ? (
        <div className='sm:col-span-2 lg:col-span-3'>
          <GeminiOnboardingNotice environment={environment} />
        </div>
      ) : null}
      {(() => {
        const notice = geminiEligibilityNotice(
          environment.account_health,
          account?.validation_url
        )
        const fallbackAppealUrl = !notice
          ? safeGoogleAppealUrl(
              environment.appeal_url ?? environment.unschedulable?.appeal_url
            )
          : null
        const fallbackValidationUrl =
          !notice && !fallbackAppealUrl
            ? safeGoogleValidationUrl(
                environment.validation_url ??
                  environment.unschedulable?.validation_url
              )
            : null
        return (
          <>
            {environment.unschedulable ? (
              <div className='space-y-1 rounded-md border border-destructive/40 bg-destructive/10 p-3 sm:col-span-2 lg:col-span-3'>
                <dt className='font-medium text-destructive'>
                  不可调度 ·{' '}
                  {geminiUnschedulableLabel(
                    environment.unschedulable.reason,
                    environment.unschedulable.detail
                  )}
                </dt>
                {environment.unschedulable.detail ? (
                  <dd className='text-xs text-muted-foreground'>
                    {environment.unschedulable.detail}
                  </dd>
                ) : null}
                {fallbackAppealUrl ? (
                  <dd className='flex flex-wrap items-center gap-2 pt-0.5'>
                    <a
                      href={fallbackAppealUrl}
                      target='_blank'
                      rel='noopener noreferrer'
                      className='inline-flex items-center gap-1 text-xs font-medium text-primary underline underline-offset-4'
                    >
                      打开 Google 申诉页
                      <ExternalLink className='size-3' />
                    </a>
                    <Button
                      type='button'
                      variant='outline'
                      size='sm'
                      className='h-6 px-2 text-xs'
                      onClick={async () => {
                        if (await copyText(fallbackAppealUrl)) {
                          toast.success('已复制 Google 申诉链接')
                        } else {
                          toast.error('复制失败，请点击链接直接打开')
                        }
                      }}
                    >
                      <Copy className='mr-1 size-3' />
                      复制申诉链接
                    </Button>
                  </dd>
                ) : fallbackValidationUrl ? (
                  <dd className='flex flex-wrap items-center gap-2 pt-0.5'>
                    <a
                      href={fallbackValidationUrl}
                      target='_blank'
                      rel='noopener noreferrer'
                      className='inline-flex items-center gap-1 text-xs font-medium text-primary underline underline-offset-4'
                    >
                      打开 Google 验证页
                      <ExternalLink className='size-3' />
                    </a>
                    <Button
                      type='button'
                      variant='outline'
                      size='sm'
                      className='h-6 px-2 text-xs'
                      onClick={async () => {
                        if (await copyText(fallbackValidationUrl)) {
                          toast.success('已复制 Google 验证链接')
                        } else {
                          toast.error('复制失败，请点击链接直接打开')
                        }
                      }}
                    >
                      <Copy className='mr-1 size-3' />
                      复制验证链接
                    </Button>
                  </dd>
                ) : null}
                <dd className='text-xs text-muted-foreground'>
                  触发时间：{localTime(environment.unschedulable.at)} ·
                  可在账号操作菜单点击「恢复状态」或点击「刷新」恢复调度。
                </dd>
              </div>
            ) : null}
            {environment.auto_stop?.state === 'pending' ||
            environment.auto_stop?.state === 'completed' ? (
              <div className='sm:col-span-2 lg:col-span-3'>
                <AutoStopBadge
                  vmId={environment.id}
                  isGemini
                  autoStop={environment.auto_stop}
                  canCancel={Boolean(perms.power || perms.admin)}
                />
              </div>
            ) : null}
            {notice ? (
              <div
                className={
                  notice.advisory
                    ? 'space-y-1.5 rounded-md border border-border bg-muted/40 p-3 sm:col-span-2 lg:col-span-3'
                    : 'space-y-1.5 rounded-md border border-amber-500/40 bg-amber-500/10 p-3 sm:col-span-2 lg:col-span-3'
                }
              >
                <dt
                  className={
                    notice.advisory
                      ? 'font-medium text-foreground'
                      : 'font-medium text-amber-700 dark:text-amber-300'
                  }
                >
                  {notice.advisory
                    ? notice.label
                    : `上游资格状态 · ${notice.label}`}
                </dt>
                <dd className='text-xs text-muted-foreground'>
                  {notice.action}
                </dd>
                {notice.detail ? (
                  <dd className='rounded border border-border/60 bg-background/60 px-2 py-1 font-mono text-xs [overflow-wrap:anywhere] text-foreground/90'>
                    {notice.detail}
                  </dd>
                ) : null}
                {notice.appealUrl ? (
                  <dd className='flex flex-wrap items-center gap-2 pt-0.5'>
                    <a
                      href={notice.appealUrl}
                      target='_blank'
                      rel='noopener noreferrer'
                      className='inline-flex items-center gap-1 text-xs font-medium text-primary underline underline-offset-4'
                    >
                      打开 Google 申诉页
                      <ExternalLink className='size-3' />
                    </a>
                    <Button
                      type='button'
                      variant='outline'
                      size='sm'
                      className='h-6 px-2 text-xs'
                      onClick={async () => {
                        if (await copyText(notice.appealUrl!)) {
                          toast.success('已复制 Google 申诉链接')
                        } else {
                          toast.error('复制失败，请点击链接直接打开')
                        }
                      }}
                    >
                      <Copy className='mr-1 size-3' />
                      复制申诉链接
                    </Button>
                  </dd>
                ) : notice.validationUrl ? (
                  <dd className='flex flex-wrap items-center gap-2 pt-0.5'>
                    <a
                      href={notice.validationUrl}
                      target='_blank'
                      rel='noopener noreferrer'
                      className='inline-flex items-center gap-1 text-xs font-medium text-primary underline underline-offset-4'
                    >
                      打开 Google 验证页
                      <ExternalLink className='size-3' />
                    </a>
                    <Button
                      type='button'
                      variant='outline'
                      size='sm'
                      className='h-6 px-2 text-xs'
                      onClick={async () => {
                        if (await copyText(notice.validationUrl!)) {
                          toast.success('已复制 Google 验证链接')
                        } else {
                          toast.error('复制失败，请点击链接直接打开')
                        }
                      }}
                    >
                      <Copy className='mr-1 size-3' />
                      复制验证链接
                    </Button>
                  </dd>
                ) : null}
              </div>
            ) : null}
          </>
        )
      })()}
      <div className='sm:col-span-2 lg:col-span-3'>
        <dt className='text-muted-foreground'>模型</dt>
        <dd className='break-words'>
          {(() => {
            const availability = geminiModelAvailability(environment)
            const groups = availability.groups
            if (!groups.length) {
              return environment.models_discovered ? '未提供' : '尚未拉取模型'
            }
            const formatItem = (item: (typeof availability.models)[number]) =>
              item.exhausted
                ? `${item.publicId}（已耗尽）`
                : item.remainingFraction != null
                  ? `${item.publicId}（余 ${percent.format(item.remainingFraction)}）`
                  : item.publicId
            if (groups.length === 1 && groups[0].provider === 'google') {
              return groups[0].models.map(formatItem).join('、')
            }
            return (
              <div className='mt-1 space-y-1.5'>
                {groups.map((group) => {
                  const availCount = group.models.filter(
                    (m) => m.available
                  ).length
                  const totalCount = group.models.length
                  return (
                    <div key={group.provider} className='text-xs'>
                      <span className='font-medium text-muted-foreground'>
                        {group.label}（
                        {availCount < totalCount
                          ? `${availCount}/${totalCount}`
                          : totalCount}
                        ）：
                      </span>
                      <span className='break-words'>
                        {group.models.map(formatItem).join('、')}
                      </span>
                    </div>
                  )
                })}
              </div>
            )
          })()}
        </dd>
      </div>
    </dl>
  )
}

function GeminiTerminal({
  environmentId,
  busy,
}: {
  environmentId: string
  busy: boolean
}) {
  const [open, setOpen] = useState(false)
  const resource = `${ROOT}/environments/${encodeURIComponent(environmentId)}`
  const terminalId = `gemini-terminal-${environmentId}`

  return (
    <div className='min-w-0 space-y-2 border-t pt-3'>
      <div className='flex flex-wrap items-center gap-x-3 gap-y-2'>
        <Button
          type='button'
          variant='outline'
          disabled={busy && !open}
          aria-expanded={open}
          aria-controls={open ? terminalId : undefined}
          onClick={() => setOpen((current) => !current)}
        >
          {open ? '关闭 Gemini 终端' : '启动 Gemini'}
        </Button>
        <p className='text-sm text-muted-foreground'>
          通过绑定代理以 Plan 模式运行 Antigravity CLI，不启用 API 推理。
        </p>
        <GeminiMaintenanceLink />
      </div>
      {open ? (
        <div
          id={terminalId}
          role='region'
          aria-label='Gemini 终端'
          className='h-[min(420px,65dvh)]'
        >
          <WsTerminal
            ticketPath={`${resource}/terminal-ticket`}
            socketPath={`${resource}/terminal/ws`}
          />
        </div>
      ) : null}
    </div>
  )
}

export { geminiInventoryOptions, geminiPayloadIssue }

function GeminiDetails({
  environment,
  initialTab = 'account',
  seats,
  children,
}: {
  environment: GeminiEnvironment
  initialTab?: 'account' | 'proxy' | 'test'
  seats?: GeminiSeats | null
  children: React.ReactNode
}) {
  const [tab, setTab] = useState<'account' | 'proxy' | 'test'>(initialTab)
  return (
    <Tabs
      value={tab}
      onValueChange={(next) => setTab(next as 'account' | 'proxy' | 'test')}
      className='min-w-0'
    >
      <TabsList aria-label='Gemini 环境详情'>
        <TabsTrigger value='account'>账号</TabsTrigger>
        <TabsTrigger value='proxy'>代理</TabsTrigger>
        {environment.auth_method !== 'api_key' ? (
          <TabsTrigger value='test'>测试</TabsTrigger>
        ) : null}
      </TabsList>
      <TabsContent
        forceMount
        value='account'
        className='pt-2 data-[state=inactive]:hidden'
      >
        {children}
      </TabsContent>
      <TabsContent
        forceMount
        value='proxy'
        className='pt-2 data-[state=inactive]:hidden'
      >
        <GeminiProxyPanel
          environment={environment}
          active={tab === 'proxy'}
          seats={seats}
        />
      </TabsContent>
      <TabsContent
        forceMount
        value='test'
        className='pt-2 data-[state=inactive]:hidden'
      >
        <Suspense fallback={null}>
          <GeminiTestPanel
            key={JSON.stringify([environment.id, environment.proxy_id])}
            environment={environment}
          />
        </Suspense>
      </TabsContent>
    </Tabs>
  )
}

export function GeminiLogin({
  environmentId,
  oauthAvailable,
  oauthBlockedReason,
  proxyReady,
  busy = false,
  initialAuthUrl = '',
  onLoggedIn,
}: {
  environmentId: string
  oauthAvailable: boolean
  oauthBlockedReason?: string | null
  proxyReady: boolean
  busy?: boolean
  initialAuthUrl?: string
  onLoggedIn?: (environment?: GeminiEnvironment | null) => void
}) {
  const [authUrl, setAuthUrl] = useState(initialAuthUrl)
  const [codeInput, setCodeInput] = useState('')
  const [codeError, setCodeError] = useState<string | null>(null)
  const [copyState, setCopyState] = useState<'copied' | 'failed' | null>(null)
  const [connected, setConnected] = useState(false)
  const [submitted, setSubmitted] = useState(false)
  const [loggedIn, setLoggedIn] = useState(false)
  const [credentialStepStarted, setCredentialStepStarted] = useState(false)
  const [authWaitTimedOut, setAuthWaitTimedOut] = useState(false)
  const [connectionError, setConnectionError] = useState('')
  const [attempt, setAttempt] = useState(0)
  const linkPanel = useRef<HTMLDivElement>(null)
  const linkText = useRef<HTMLTextAreaElement>(null)
  const [onboarding, setOnboarding] = useState<{
    initial: GeminiOnboarding | null
  } | null>(null)
  const terminalRef = useRef<LoginTerminalHandle>(null)
  const resource = `${ROOT}/environments/${encodeURIComponent(environmentId)}`
  const canStart = oauthAvailable && proxyReady && !busy

  const handleCopy = async () => {
    if (!authUrl) return
    if (await copyText(authUrl)) {
      setCopyState('copied')
      setCredentialStepStarted(true)
      toast.success('已复制授权链接')
    } else {
      setCopyState('failed')
      toast.error('复制失败，请选中输入框中的链接手动复制')
    }
  }

  const handleSubmitCode = () => {
    const parsed = loginAuthCode(codeInput, 'gemini')
    if (!parsed) {
      setCodeError(
        '授权码格式不正确，请粘贴 Google 回调链接中的 code，或粘贴完整回调链接'
      )
      return
    }
    if (!terminalRef.current?.paste(parsed)) {
      setCodeError('终端尚未就绪或已断开，请先重连 agy CLI 终端')
      return
    }
    setCodeError(null)
    setCodeInput('')
    setCredentialStepStarted(true)
    setSubmitted(true)
    toast.success('授权码已回填到 agy CLI 终端，等待登录完成')
  }

  const resetConnection = () => {
    setAttempt((value) => value + 1)
    setConnected(false)
    setConnectionError('')
    setCodeInput('')
    setAuthWaitTimedOut(false)
    setAuthUrl('')
    setCodeError(null)
    setCopyState(null)
    setSubmitted(false)
    setLoggedIn(false)
    setCredentialStepStarted(false)
  }

  const restartTerminal = () => {
    setAuthWaitTimedOut(false)
    if (terminalRef.current?.reconnect) {
      terminalRef.current.reconnect()
    } else {
      resetConnection()
    }
  }

  useEffect(() => {
    const field = linkText.current
    if (!authUrl || !field) return
    const fit = () => {
      field.style.height = 'auto'
      field.style.height = `${field.scrollHeight + 2}px`
    }
    fit()
    linkPanel.current?.scrollIntoView({ block: 'start' })
    const observer = new ResizeObserver(fit)
    if (field.parentElement) observer.observe(field.parentElement)
    return () => observer.disconnect()
  }, [authUrl])

  useEffect(() => {
    if (!canStart || connectionError || authUrl || loggedIn) {
      setAuthWaitTimedOut(false)
      return
    }
    const timer = window.setTimeout(
      () => setAuthWaitTimedOut(true),
      GEMINI_AUTH_LINK_TIMEOUT_MS
    )
    return () => window.clearTimeout(timer)
  }, [attempt, authUrl, canStart, connectionError, loggedIn])

  const loginStep = loggedIn
    ? 4
    : credentialStepStarted || submitted || codeInput.trim()
      ? 3
      : authUrl
        ? 2
        : 1
  const interrupted = !!connectionError || authWaitTimedOut || !canStart
  usePendingLogin(
    !loggedIn && !interrupted && (connected || !!authUrl || submitted)
  )
  const status = interrupted
    ? '授权已暂停，请检查提示后重试。'
    : submitted
      ? '已回填授权码，正在等待登录完成。'
      : loginStep === 3
        ? '请粘贴回调链接或授权码。'
        : authUrl
          ? '请打开链接登录 Google 账号。'
          : '正在准备 Google 授权链接…'

  if (onboarding) {
    return (
      <div data-gemini-cli-login='' className='space-y-3'>
        <GeminiOnboardingProgress
          environmentId={environmentId}
          initial={onboarding.initial}
          onDone={(environment) => {
            toast.success('Gemini 账号接入验证完成，已放行调度')
            onLoggedIn?.(environment)
          }}
          onRestartTerminal={() => {
            setOnboarding(null)
            resetConnection()
          }}
        />
      </div>
    )
  }

  return (
    <div data-gemini-cli-login='' className='space-y-3'>
      <p
        role='status'
        aria-label='Google 授权进度'
        data-gemini-login-step={loginStep}
        className='text-sm font-medium'
      >
        {status}
      </p>
      {oauthBlockedReason ? (
        <p role='alert' className='text-xs text-destructive'>
          {oauthBlockedReason}
        </p>
      ) : null}
      {!proxyReady ? (
        <p role='alert' className='text-xs text-destructive'>
          当前环境绑定的代理不可用，请先修复或更换代理后再启动终端授权。
        </p>
      ) : null}

      {authUrl ? (
        <div
          ref={linkPanel}
          className='scroll-my-20 space-y-2 rounded-lg border border-primary/50 bg-primary/5 p-3 max-sm:scroll-mt-52'
        >
          <div className='flex flex-wrap items-center justify-between gap-2'>
            <Label htmlFor={`gemini-auth-url-${environmentId}`}>
              Google 授权链接
            </Label>
            <div className='flex flex-wrap items-center gap-2'>
              <Button asChild className='max-sm:min-h-11'>
                <a
                  href={authUrl}
                  target='_blank'
                  rel='noreferrer'
                  onClick={() => setCredentialStepStarted(true)}
                >
                  <ExternalLink className='size-4' aria-hidden='true' />
                  打开 Google 授权页
                </a>
              </Button>
              <Button
                type='button'
                className='max-sm:min-h-11'
                variant='outline'
                onClick={handleCopy}
              >
                {copyState === 'copied' ? (
                  <Check className='size-4' aria-hidden='true' />
                ) : (
                  <Copy className='size-4' aria-hidden='true' />
                )}
                {copyState === 'copied' ? '已复制链接' : '复制链接'}
              </Button>
            </div>
          </div>
          <textarea
            ref={linkText}
            id={`gemini-auth-url-${environmentId}`}
            readOnly
            autoComplete='off'
            spellCheck={false}
            value={authUrl}
            className='block w-full resize-none rounded-md border border-input bg-background px-3 py-2 font-mono text-xs break-all'
            onFocus={(event) => event.currentTarget.select()}
          />
          {copyState === 'copied' ? (
            <p role='status' className='text-xs text-muted-foreground'>
              已复制授权链接，请在使用此环境绑定代理的浏览器中打开。
            </p>
          ) : copyState === 'failed' ? (
            <p role='alert' className='text-xs text-destructive'>
              复制失败，请选中上方输入框中的链接手动复制。
            </p>
          ) : (
            <p role='status' className='text-xs text-muted-foreground'>
              请在使用此环境绑定代理的浏览器中打开链接。登录完成后回到此页面，粘贴回调链接或授权码。
            </p>
          )}
        </div>
      ) : canStart ? (
        <div
          role={authWaitTimedOut || connectionError ? 'alert' : 'status'}
          className='flex flex-wrap items-center gap-2 text-xs text-muted-foreground'
        >
          <span>
            {connectionError ||
              geminiAuthWaitMessage(connected, authWaitTimedOut)}
          </span>
        </div>
      ) : null}

      <form
        autoComplete='off'
        className='space-y-2'
        onSubmit={(event) => {
          event.preventDefault()
          handleSubmitCode()
        }}
      >
        <Label htmlFor={`gemini-code-${environmentId}`}>
          浏览器显示的授权码或完整回调链接
        </Label>
        <div className='flex flex-wrap items-center gap-2'>
          <Input
            id={`gemini-code-${environmentId}`}
            {...NO_AUTOFILL_INPUT_PROPS}
            type='password'
            maxLength={3500}
            value={codeInput}
            placeholder='粘贴 https://antigravity.google/oauth-callback?code=... 或授权码'
            disabled={!connected || submitted || loggedIn}
            className='min-w-0 flex-1 basis-56 font-mono text-xs max-sm:min-h-11'
            onChange={(event) => {
              setCodeInput(event.target.value)
              if (event.target.value.trim()) setCredentialStepStarted(true)
              setCodeError(null)
            }}
          />
          <Button
            type='submit'
            size='sm'
            disabled={!connected || submitted || loggedIn || !codeInput.trim()}
          >
            {submitted && !loggedIn ? '等待确认…' : '回填授权码'}
          </Button>
          <Button
            type='button'
            size='sm'
            variant='outline'
            disabled={!canStart || loggedIn}
            onClick={restartTerminal}
          >
            重启终端
          </Button>
        </div>
        {codeError ? (
          <p role='alert' className='text-xs text-destructive'>
            {codeError}
          </p>
        ) : null}
      </form>

      {canStart ? (
        <details className='rounded-md border px-3'>
          <summary className='cursor-pointer py-3 text-sm font-medium'>
            查看终端
          </summary>
          <p className='pb-2 text-xs text-muted-foreground'>
            agy CLI 自动生成链接。仅在需要检查连接或手动操作时使用终端。
          </p>
          <div
            aria-label='agy CLI 授权终端'
            className='h-[min(360px,55dvh)] rounded-md border border-border/80 bg-black/95 p-1'
          >
            <WsTerminal
              key={environmentId}
              ref={terminalRef}
              officialLogin
              authProvider='gemini'
              ticketPath={`${resource}/terminal-ticket`}
              socketPath={`${resource}/terminal/ws`}
              canReconnect={canStart && !loggedIn}
              onReconnect={resetConnection}
              onAuthUrl={(url) => {
                if (url) {
                  setCodeInput('')
                  setCodeError(null)
                  setCopyState(null)
                  setConnectionError('')
                  setAuthWaitTimedOut(false)
                  setAuthUrl(url)
                  setCredentialStepStarted(false)
                  setSubmitted(false)
                }
              }}
              onAuthError={(message) => {
                setConnectionError(message)
                setAuthUrl('')
                setCodeInput('')
                setCredentialStepStarted(false)
                setAuthWaitTimedOut(false)
                setSubmitted(false)
                setCodeError(null)
              }}
              onConnectionChange={(next) => {
                setConnected(next)
                if (next) setConnectionError('')
                if (!next) {
                  setAuthWaitTimedOut(false)
                  if (connected && !loggedIn) setAuthUrl('')
                  setSubmitted(false)
                }
              }}
              onLogin={(result) => {
                setSubmitted(false)
                setLoggedIn(true)
                toast.success('已完成 Google 授权换票，开始接入验证')
                const updated =
                  result?.environment &&
                  typeof result.environment === 'object' &&
                  'id' in result.environment
                    ? (result.environment as GeminiEnvironment)
                    : null
                setOnboarding({ initial: updated?.onboarding ?? null })
              }}
            />
          </div>
        </details>
      ) : null}
    </div>
  )
}

export function GeminiReauthPanel({
  environmentId,
  oauthAvailable,
  oauthBlockedReason,
  proxyReady,
  busy,
  submittingRt,
  defaultMode = 'rt',
  onLoggedIn,
  onSubmitRt,
  onClose,
}: {
  environmentId: string
  oauthAvailable: boolean
  oauthBlockedReason?: string | null
  proxyReady: boolean
  busy: boolean
  submittingRt: boolean
  defaultMode?: 'oauth' | 'rt'
  onLoggedIn?: (environment?: GeminiEnvironment | null) => void
  onSubmitRt: (oauthAccount: GeminiOAuthImportPayload) => void
  onClose?: () => void
}) {
  const [mode, setMode] = useState<'oauth' | 'rt'>(defaultMode)
  const [rtText, setRtText] = useState('')
  const [parsed, setParsed] = useState<ParsedGeminiImportResult | null>(null)
  const [selectedIdx, setSelectedIdx] = useState(0)
  const [parseError, setParseError] = useState<string | null>(null)
  const fileRef = useRef<HTMLInputElement>(null)
  const parseSeq = useRef(0)

  const rtAccounts = (parsed?.accounts ?? []).filter(
    (item): item is Extract<typeof item, { kind: 'oauth' }> =>
      item.kind === 'oauth' &&
      item.hasRefreshToken &&
      'refresh_token' in item.oauth_account
  )
  const selectedAccount = rtAccounts[selectedIdx] ?? rtAccounts[0] ?? null

  const applyParsedResult = (result: ParsedGeminiImportResult) => {
    const validRt = result.accounts.filter(
      (item) =>
        item.kind === 'oauth' &&
        item.hasRefreshToken &&
        'refresh_token' in item.oauth_account
    )
    setParsed(result)
    setSelectedIdx(0)
    if (!validRt.length) {
      setParseError(
        '未解析到有效的 Refresh Token（1//...）。请直接粘贴 RT 或包含 refresh_token 的原始 JSON。'
      )
    } else {
      setParseError(null)
    }
  }

  const handleTextChange = (raw: string) => {
    parseSeq.current += 1
    setRtText(raw)
    setParsed(null)
    setSelectedIdx(0)
    setParseError(null)
    if (!raw.trim()) return
    try {
      applyParsedResult(parseGeminiAccountImportText(raw))
    } catch (error) {
      setParseError(
        error instanceof Error ? error.message : 'Refresh Token / JSON 解析失败'
      )
    }
  }

  const handleFileChange = (file: File | null) => {
    const seq = ++parseSeq.current
    setParsed(null)
    setSelectedIdx(0)
    setParseError(null)
    if (!file) return
    void readGeminiAccountImportFile(file)
      .then((result) => {
        if (parseSeq.current !== seq) return
        setRtText('')
        applyParsedResult(result)
      })
      .catch((error: unknown) => {
        if (parseSeq.current !== seq) return
        setParseError(
          error instanceof Error ? error.message : '账号 JSON 文件解析失败'
        )
      })
  }

  const handleRtSubmit = (event: React.FormEvent) => {
    event.preventDefault()
    if (
      !selectedAccount ||
      !('refresh_token' in selectedAccount.oauth_account)
    ) {
      if (rtText.trim()) {
        handleTextChange(rtText)
      } else {
        setParseError(
          '请输入 Refresh Token（1//...）或选择包含 RT 的原始 JSON 文件。'
        )
      }
      return
    }
    onSubmitRt(selectedAccount.oauth_account)
  }

  return (
    <div
      data-gemini-reauth-panel=''
      className='space-y-3 rounded-lg border border-border/80 bg-muted/25 p-3.5'
    >
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <div
          role='tablist'
          aria-label='重新授权方式'
          className='inline-flex rounded-md border border-border/80 bg-background p-0.5'
        >
          <button
            type='button'
            role='tab'
            aria-selected={mode === 'rt'}
            onClick={() => setMode('rt')}
            className={cn(
              'inline-flex items-center gap-1.5 rounded px-2.5 py-1 text-xs font-medium transition-colors',
              mode === 'rt'
                ? 'bg-primary text-primary-foreground'
                : 'text-muted-foreground hover:text-foreground'
            )}
          >
            <KeyRound className='size-3.5' aria-hidden='true' />
            RT / JSON 登录
          </button>
          <button
            type='button'
            role='tab'
            aria-selected={mode === 'oauth'}
            onClick={() => setMode('oauth')}
            className={cn(
              'inline-flex items-center gap-1.5 rounded px-2.5 py-1 text-xs font-medium transition-colors',
              mode === 'oauth'
                ? 'bg-primary text-primary-foreground'
                : 'text-muted-foreground hover:text-foreground'
            )}
          >
            <ExternalLink className='size-3.5' aria-hidden='true' />
            agy CLI 终端授权
          </button>
        </div>
        {onClose ? (
          <Button
            type='button'
            size='sm'
            variant='ghost'
            className='h-7 px-2 text-xs text-muted-foreground'
            disabled={busy}
            onClick={onClose}
          >
            收起
          </Button>
        ) : null}
      </div>

      {mode === 'rt' ? (
        <form
          autoComplete='off'
          className='space-y-3'
          onSubmit={handleRtSubmit}
        >
          <div className='flex flex-wrap items-center justify-between gap-2'>
            <Label
              htmlFor={`gemini-rt-input-${environmentId}`}
              className='text-xs'
            >
              粘贴 Refresh Token（1//...）或原始凭据 JSON
            </Label>
            <div className='flex items-center gap-2'>
              <input
                ref={fileRef}
                type='file'
                accept='.json,application/json,text/plain'
                className='sr-only'
                onChange={(e) => {
                  const file = e.target.files?.[0] ?? null
                  handleFileChange(file)
                  e.target.value = ''
                }}
              />
              <Button
                type='button'
                size='sm'
                variant='outline'
                className='h-7 gap-1 px-2 text-xs'
                disabled={busy}
                onClick={() => fileRef.current?.click()}
              >
                <Upload className='size-3.5' aria-hidden='true' />
                选择 JSON 文件
              </Button>
            </div>
          </div>
          <Textarea
            id={`gemini-rt-input-${environmentId}`}
            rows={4}
            spellCheck={false}
            placeholder='粘贴 1//... Refresh Token，或粘贴此前下载的原始 JSON（支持 Antigravity / CPA / sub2api 格式）'
            className='font-mono text-xs leading-relaxed'
            value={rtText}
            onChange={(e) => handleTextChange(e.target.value)}
            disabled={busy}
          />
          {rtAccounts.length > 1 ? (
            <div className='space-y-1'>
              <Label
                htmlFor={`gemini-rt-account-select-${environmentId}`}
                className='text-xs'
              >
                检测到多个含 RT 账号，请选择要写入当前槽位的账号
              </Label>
              <select
                id={`gemini-rt-account-select-${environmentId}`}
                className='h-8 w-full rounded-md border border-input bg-background px-2 text-xs'
                value={selectedIdx}
                onChange={(e) => setSelectedIdx(Number(e.target.value) || 0)}
                disabled={busy}
              >
                {rtAccounts.map((acc, idx) => (
                  <option key={`${acc.label}-${idx}`} value={idx}>
                    {acc.label}
                  </option>
                ))}
              </select>
            </div>
          ) : null}
          {selectedAccount ? (
            <p
              role='status'
              className='rounded border border-[color:var(--status-ok)]/30 bg-[color:var(--status-ok-bg)] px-2.5 py-1.5 text-xs text-[color:var(--status-ok)]'
            >
              已解析有效 Refresh Token（
              {GEMINI_IMPORT_FORMAT_LABELS[selectedAccount.format]}
              {selectedAccount.email ? ` · ${selectedAccount.email}` : ''}
              ），提交后将原地刷新并写入当前槽位，不改变槽位 ID、归属与配置。
            </p>
          ) : null}
          {parseError ? (
            <p role='alert' className='text-xs text-destructive'>
              {parseError}
            </p>
          ) : null}
          {!proxyReady ? (
            <p role='alert' className='text-xs text-destructive'>
              当前绑定的代理不可用，请先修复或更换代理再进行 RT 重新授权。
            </p>
          ) : null}
          <div className='flex flex-wrap items-center gap-2'>
            <Button
              type='submit'
              size='sm'
              loading={submittingRt}
              disabled={busy || !proxyReady || !selectedAccount}
            >
              使用 RT 重新授权
            </Button>
          </div>
        </form>
      ) : (
        <GeminiLogin
          key={environmentId}
          environmentId={environmentId}
          oauthAvailable={oauthAvailable}
          oauthBlockedReason={oauthBlockedReason}
          proxyReady={proxyReady}
          busy={busy}
          onLoggedIn={onLoggedIn}
        />
      )}
    </div>
  )
}

export function GeminiEnvironments({
  environmentId,
  initialTab,
  initialReauthOpen = false,
  onDisable,
}: {
  environmentId?: string
  initialTab?: 'account' | 'proxy' | 'test'
  initialReauthOpen?: boolean
  onDisable?: (trigger: HTMLElement) => void
}) {
  const isImport = !environmentId
  const client = useQueryClient()
  const perms = useVmPerms()
  const [exportPackId, setExportPackId] = useState<string | null>(null)
  const inventory = useQuery(geminiInventoryOptions())
  const proxies = useQuery({
    ...geminiProxyOptions,
    enabled: inventory.data?.available === true,
  })
  const retryGemini = useGeminiSeatRetry(
    proxies,
    isImport &&
      inventory.data?.available === true &&
      inventory.data.payload_state !== 'not_configured'
  )
  const proxyPool = useMemo(
    () => proxies.data?.proxies ?? [],
    [proxies.data?.proxies]
  )
  const seats = useMemo(
    () =>
      geminiSeats(
        proxies.data?.config?.bind_limit,
        inventory.data?.environments
      ),
    [proxies.data?.config?.bind_limit, inventory.data?.environments]
  )
  const busy = useGeminiBusy()
  const now = useNow(60_000, !isImport)
  const [proxyId, setProxyId] = useState(PROXY_RANDOM)
  const [proxyPasteText, setProxyPasteText] = useState('')
  const [authMethod, setAuthMethod] = useState<'oauth' | 'oauth_file'>('oauth')
  const [accountFile, setAccountFile] = useState<File | null>(null)
  const [accountText, setAccountText] = useState('')
  const [accountImport, setAccountImport] =
    useState<ParsedGeminiImportResult | null>(null)
  const [accountImportIndex, setAccountImportIndex] = useState(0)
  const [batchImport, setBatchImport] = useState(false)
  const [batchImportSummary, setBatchImportSummary] = useState<string | null>(
    null
  )
  const [accountImportError, setAccountImportError] = useState<string | null>(
    null
  )
  const [accountImportParsedAt, setAccountImportParsedAt] = useState(0)
  const [reauthOpen, setReauthOpen] = useState(initialReauthOpen)
  const [loginEnvId, setLoginEnvId] = useState<string | null>(null)
  const [deleteId, setDeleteId] = useState<string | null>(null)
  const [deleteInput, setDeleteInput] = useState('')
  const deleteInputId = useId()
  const [createdId, setCreatedId] = useState<string | null>(null)
  const [createdDraft, setCreatedDraft] = useState<GeminiOAuthDraft | null>(
    null
  )
  const createdDraftRef = useRef<GeminiOAuthDraft | null>(null)
  const accountParseSeq = useRef(0)

  const updateCreatedDraft = (next: GeminiOAuthDraft | null) => {
    createdDraftRef.current = next
    setCreatedDraft(next)
    setCreatedId(next?.id ?? null)
  }

  const selectedId = environmentId || createdId
  const environment = inventory.data?.environments.find(
    (item) => item.id === selectedId
  )
  const boundProxy = useMemo(
    () =>
      environment
        ? (proxyPool.find((item) => item.id === environment.proxy_id) ?? null)
        : null,
    [environment, proxyPool]
  )
  const retrySeatEnvId =
    isImport && createdDraft && environment?.auth_state !== 'authorized'
      ? createdDraft.id
      : null
  const selection = useMemo(
    () =>
      geminiProxySelection(proxyPool, seats, {
        envId: retrySeatEnvId,
        dedicated: proxies.data?.config?.degraded_pool_ids,
      }),
    [proxyPool, seats, retrySeatEnvId, proxies.data?.config?.degraded_pool_ids]
  )
  const { openExits, options: proxyOptions } = selection
  const randomReady = proxyOptions.some((option) => option.random)
  const batchCount = batchImport ? (accountImport?.accounts.length ?? 0) : 0
  const randomSeats = proxyOptions.reduce(
    (total, p) => (p.random ? total + (p.remaining ?? batchCount) : total),
    0
  )
  const batchSeatsShort =
    batchCount > 1
      ? proxyId === PROXY_RANDOM
        ? Math.max(0, batchCount - randomSeats)
        : geminiBatchProxyIds(
            proxyId,
            openExits,
            batchCount,
            seats,
            proxies.data?.config?.degraded_pool_ids
          ).filter((id) => !id).length
      : 0

  const selectedImportAccount =
    accountImport?.accounts[accountImportIndex] ??
    accountImport?.accounts[0] ??
    null

  const resetAccountImport = () => {
    accountParseSeq.current += 1
    setAccountFile(null)
    setAccountText('')
    setAccountImport(null)
    setAccountImportIndex(0)
    setBatchImport(false)
    setBatchImportSummary(null)
    setAccountImportError(null)
    setAccountImportParsedAt(0)
  }

  const handleResetImportFlow = () => {
    updateCreatedDraft(null)
    setLoginEnvId(null)
    resetAccountImport()
    operation.reset()
  }

  const handleSelectProxy = (nextProxyId: string) => {
    setProxyId(nextProxyId)
    setProxyPasteText('')
    if (
      loginEnvId &&
      createdDraftRef.current &&
      createdDraftRef.current.proxyId !== nextProxyId
    ) {
      setLoginEnvId(null)
    }
  }

  const handleAccountFileChange = (file: File | null) => {
    const seq = ++accountParseSeq.current
    setAccountFile(file)
    if (file) setAccountText('')
    setAccountImport(null)
    setAccountImportIndex(0)
    setBatchImport(false)
    setBatchImportSummary(null)
    setAccountImportError(null)
    setAccountImportParsedAt(0)
    if (!file) return
    void readGeminiAccountImportFile(file)
      .then((parsed) => {
        if (accountParseSeq.current !== seq) return
        setAccountImport(parsed)
        setAccountImportIndex(0)
        setAccountImportParsedAt(Date.now())
      })
      .catch((error: unknown) => {
        if (accountParseSeq.current !== seq) return
        setAccountImportError(
          error instanceof Error ? error.message : '账号文件解析失败。'
        )
      })
  }

  const handleAccountTextChange = (rawText: string) => {
    accountParseSeq.current += 1
    setAccountText(rawText)
    if (rawText.trim()) setAccountFile(null)
    setAccountImport(null)
    setAccountImportIndex(0)
    setBatchImport(false)
    setBatchImportSummary(null)
    setAccountImportError(null)
    setAccountImportParsedAt(0)
    if (!rawText.trim()) return
    try {
      const parsed = parseGeminiAccountImportText(rawText)
      setAccountImport(parsed)
      setAccountImportIndex(0)
      setAccountImportParsedAt(Date.now())
    } catch (error: unknown) {
      setAccountImportError(
        error instanceof Error ? error.message : '导入内容解析失败。'
      )
    }
  }

  const resolveProxyForImport = async (): Promise<GeminiProxy> => {
    if (proxyPasteText.trim()) {
      const { proxy, reused } = await importGeminiProxyText({
        client,
        text: proxyPasteText,
        seats,
        createdId: createdDraftRef.current?.id,
      })
      setProxyId(proxy.id)
      setProxyPasteText('')
      toast.success(reused ? '该代理已在池中，已自动选中' : '已导入代理并选中')
      return proxy
    }
    const chosenId = resolveAccountProxy(proxyId, proxyOptions)
    const chosen = openExits.find((proxy) => proxy.id === chosenId)
    if (!chosen) {
      throw new Error('请先配置或选择一条可用的出口代理。')
    }
    return chosen
  }

  const operation = useGeminiMutation({
    mutationFn: async (action: {
      type:
        | 'start_oauth_import'
        | 'create'
        | 'authorize_rt'
        | 'download_json'
        | 'enable'
        | 'delete'
        | 'refresh'
        | 'usage'
        | 'bind_seat'
        | 'release_seat'
        | 'sync_subscription'
      id?: string
      oauthAccount?: GeminiOAuthImportPayload
    }) => {
      const resource = `${ROOT}/environments${action.id ? `/${encodeURIComponent(action.id)}` : ''}`
      if (action.type === 'start_oauth_import') {
        const chosenProxy = await resolveProxyForImport()
        setProxyId(chosenProxy.id)
        const result = await ensureGeminiOAuthImport({
          client,
          proxy: chosenProxy,
          draft: createdDraftRef.current,
          onDraft: updateCreatedDraft,
        })
        setLoginEnvId(result.environmentId)
        return
      }
      if (action.type === 'create') {
        let parsedResult = accountImport
        if (!parsedResult) {
          const rawParsed = accountFile
            ? await readGeminiAccountImportFile(accountFile)
            : accountText.trim()
              ? parseGeminiAccountImportText(accountText)
              : null
          parsedResult = rawParsed
        }
        if (batchImport && parsedResult && parsedResult.accounts.length > 1) {
          const created: GeminiEnvironment[] = []
          const failures: string[] = []
          const automatic = proxyId === PROXY_RANDOM && !proxyPasteText.trim()
          const chosen = automatic ? null : await resolveProxyForImport()
          const candidates =
            chosen && !openExits.some((p) => p.id === chosen.id)
              ? [chosen, ...openExits]
              : openExits
          const itemProxyIds = chosen
            ? geminiBatchProxyIds(
                chosen.id,
                candidates,
                parsedResult.accounts.length,
                seats,
                proxies.data?.config?.degraded_pool_ids
              )
            : randomProxyIds(proxyOptions, parsedResult.accounts.length)
          const byId = new Map(candidates.map((p) => [p.id, p]))
          for (let idx = 0; idx < parsedResult.accounts.length; idx++) {
            const item = parsedResult.accounts[idx]
            const itemProxyId = itemProxyIds[idx]
            const itemProxy = itemProxyId ? byId.get(itemProxyId) : null
            const itemName = itemProxy
              ? defaultGeminiEnvName(
                  itemProxy,
                  item.suggestedName || `gemini-${idx + 1}`
                )
              : `gemini-${idx + 1}`
            if (!itemProxyId) {
              failures.push(`${itemName}: 没有空的 Gemini 代理环境名额`)
              continue
            }
            try {
              const env = await api<GeminiEnvironment>(resource, {
                method: 'POST',
                body: JSON.stringify({
                  name: itemName,
                  proxy_id: itemProxyId,
                  auth_method: 'oauth',
                  telemetry_enabled: null,
                  oauth_account: item.oauth_account,
                }),
              })
              verifyProxy(itemProxyId, env?.proxy_id)
              created.push(env)
              client.setQueryData<GeminiInventory>(
                QUERY_KEY,
                (current) =>
                  current && {
                    ...current,
                    payload_state: 'installed',
                    environments: [...current.environments, env],
                  }
              )
            } catch (err) {
              const reason = err instanceof Error ? err.message : '导入失败'
              failures.push(`${itemName}: ${reason}`)
            }
          }
          if (!created.length) {
            throw new Error(
              failures[0] || '批量导入失败，请检查账号凭据与代理状态。'
            )
          }
          createdDraftRef.current = null
          setCreatedDraft(null)
          setCreatedId(created[created.length - 1].id)
          if (!failures.length) {
            resetAccountImport()
            const msg = `已批量导入 ${created.length} 个账号。`
            setBatchImportSummary(msg)
            toast.success(msg)
          } else {
            const msg = `已导入 ${created.length} / ${parsedResult.accounts.length} 个账号；${failures.length} 个失败（${failures[0]}）。`
            setBatchImportSummary(msg)
            toast.error(msg)
          }
          return
        }
        const importedAccount =
          selectedImportAccount ??
          parsedResult?.accounts[accountImportIndex] ??
          parsedResult?.accounts[0] ??
          null
        if (!importedAccount) {
          throw new Error('请选择有效的账号 JSON 文件或粘贴 Refresh Token。')
        }
        const chosenProxy = await resolveProxyForImport()
        const env = await api<GeminiEnvironment>(resource, {
          method: 'POST',
          body: JSON.stringify({
            name: defaultGeminiEnvName(
              chosenProxy,
              importedAccount.suggestedName
            ),
            proxy_id: chosenProxy.id,
            auth_method: 'oauth',
            telemetry_enabled: null,
            oauth_account: importedAccount.oauth_account,
          }),
        })
        verifyProxy(chosenProxy.id, env?.proxy_id)
        client.setQueryData<GeminiInventory>(
          QUERY_KEY,
          (current) =>
            current && {
              ...current,
              payload_state: 'installed',
              environments: [...current.environments, env],
            }
        )
        resetAccountImport()
        updateCreatedDraft({ id: env.id, proxyId: chosenProxy.id })
        return
      }
      if (action.type === 'authorize_rt' && action.id && action.oauthAccount) {
        const updated = await reauthorizeGeminiWithRt(
          action.id,
          action.oauthAccount
        )
        if (updated && typeof updated === 'object' && 'id' in updated) {
          await syncGeminiEnvironment(client, updated)
        }
        setReauthOpen(false)
        toast.success('已通过 RT 完成重新授权')
      }
      if (action.type === 'download_json' && action.id) {
        const payload = await fetchGeminiCredentialJson(action.id)
        const filename = triggerGeminiCredentialJsonDownload(payload, action.id)
        toast.success(
          payload.has_refresh_token
            ? `已下载原始 JSON（含 RT）：${filename}`
            : `已下载原始 JSON（不含 RT）：${filename}`
        )
        return
      }
      if (action.type === 'enable' && action.id) {
        const payload = await enableGeminiEnvironment(action.id)
        const updated = unwrapGeminiEnvironment(payload)
        if (updated) await syncGeminiEnvironment(client, updated)
        toast.success('已启用 Gemini 环境')
      }
      if (action.type === 'refresh')
        await api(`${resource}/refresh`, { method: 'POST' })
      if (action.type === 'usage' && action.id) {
        const payload = await probeGeminiEnvironmentUsage(action.id)
        const updated = unwrapGeminiEnvironment(payload)
        if (updated) await syncGeminiEnvironment(client, updated)
        toast.success('已通过 agy /usage 更新额度')
      }
      if (action.type === 'bind_seat')
        await api(`${resource}/crag-license/bind`, { method: 'POST' })
      if (action.type === 'release_seat')
        await api(`${resource}/crag-license/release`, { method: 'POST' })
      if (action.type === 'sync_subscription')
        await api(`${ROOT}/crag-subscription/sync`, { method: 'POST' })
      if (action.type === 'delete') {
        await api(resource, { method: 'DELETE' })
        toast.success('已删除 Gemini 环境')
      }
      setDeleteId(null)
      setDeleteInput('')
    },
    onSettled: async (_, __, action) => {
      await client.invalidateQueries({ queryKey: QUERY_KEY })
      if (
        ['create', 'start_oauth_import', 'enable', 'delete'].includes(
          action.type
        )
      ) {
        await client.invalidateQueries({
          queryKey: geminiProxyOptions.queryKey,
        })
      }
    },
  })

  if (inventory.isPending)
    return <p role='status'>正在检测 Gemini 宿主机服务…</p>
  if (inventory.isError && !inventory.data)
    return (
      <div className='space-y-2'>
        <p role='alert'>读取 Gemini 环境失败。</p>
        <GeminiMaintenanceLink />
      </div>
    )
  if (!inventory.data) return null
  if (!inventory.data.available)
    return (
      <div className='space-y-3'>
        <GeminiStartupStatus inventory={inventory.data} />
        {perms.admin ? (
          <p className='text-xs text-muted-foreground'>
            无需 CRAGGemini 宿主也可直接使用官方 Google AI Plan
            独立接入点与独立账号，请前往{' '}
            <Link
              to='/settings/$tab'
              params={{ tab: 'google-forward' }}
              className='text-primary underline'
            >
              设置 › Google › 官方转发
            </Link>
            。
          </p>
        ) : null}
      </div>
    )
  const deletingEnvironment = Boolean(
    deleteId &&
    operation.isPending &&
    operation.variables?.type === 'delete' &&
    operation.variables?.id === deleteId
  )
  const deleteTarget = deleteId
    ? (inventory.data.environments.find((item) => item.id === deleteId) ?? null)
    : null
  const deleteIdMatched = Boolean(deleteId) && deleteInput.trim() === deleteId
  const submitDeleteEnvironment = () => {
    if (deleteId && deleteIdMatched && !deletingEnvironment) {
      operation.mutate({ type: 'delete', id: deleteId })
    }
  }
  const awaitingRedemption =
    inventory.data.payload_state === 'awaiting_redemption'
  const isCragSubscription = inventory.data.payload_mode === 'crag_subscription'
  const cragSub = inventory.data.crag_subscription
  const payloadReady =
    inventory.data.payload_state === 'installed' &&
    inventory.data.release_activated !== false
  const canInstall =
    payloadReady || inventory.data.payload_state === 'install_on_create'
  const terminalUnavailable = environment?.oauth_imported
    ? '已导入 OAuth 凭据，仍需完成官方 Google 授权。'
    : environment?.proxy_ready === false
      ? '绑定的 SOCKS5 / HTTP 代理不可用。'
      : geminiPayloadIssue(inventory.data) ||
        (inventory.data.oauth_runtime_issue
          ? OAUTH_ISSUES[inventory.data.oauth_runtime_issue]
          : awaitingRedemption
            ? '请先兑换 CRAGGemini 内核。'
            : null)

  const isOAuthInProgress =
    isImport &&
    authMethod === 'oauth' &&
    Boolean(createdId) &&
    (loginEnvId === createdId ||
      environment?.auth_state !== 'authorized' ||
      (environment.onboarding != null &&
        environment.onboarding.status !== 'completed'))
  const importCompleted =
    isImport &&
    (Boolean(batchImportSummary) || (Boolean(createdId) && !isOAuthInProgress))
  const authorizing = Boolean(createdId && loginEnvId === createdId)

  const hasValidProxyInput =
    (proxyId === PROXY_RANDOM && randomReady) ||
    openExits.some((proxy) => proxy.id === proxyId) ||
    Boolean(proxyPasteText.trim())

  const oauthBlockedReason = inventory.data.oauth_runtime_issue
    ? OAUTH_ISSUES[inventory.data.oauth_runtime_issue]
    : !canInstall
      ? '请先安装并激活 Gemini 载荷后再使用 agy CLI 终端授权。'
      : null
  const importStep =
    importCompleted || (authorizing && environment?.auth_state === 'authorized')
      ? 4
      : authorizing || hasValidProxyInput
        ? 3
        : 2
  const handleLoggedIn = (updated?: GeminiEnvironment | null) => {
    if (
      updated?.onboarding?.status !== 'completed' ||
      updated.id !== loginEnvId
    )
      return
    const synced = updated
      ? syncGeminiEnvironment(client, updated)
      : client.invalidateQueries({ queryKey: QUERY_KEY })
    void synced.finally(() =>
      setLoginEnvId((id) => (id === updated.id ? null : id))
    )
  }

  const detailAccount =
    !isImport && environment ? (
      <div className='space-y-4'>
        <EnvironmentData
          environment={environment}
          proxy={boundProxy}
          now={now}
        />
        <div className='flex flex-wrap gap-2'>
          {environment.auth_method !== 'api_key' ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              disabled={busy || environment.proxy_ready === false}
              onClick={() => setReauthOpen((open) => !open)}
            >
              {environment.oauth_imported
                ? '完成官方 Google 授权'
                : environment.auth_state === 'authorized' ||
                    environment.auth_state === 'reauth_required'
                  ? '重新授权'
                  : 'Google 授权'}
            </Button>
          ) : null}
          {environment.auth_method !== 'api_key' ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              disabled={busy}
              loading={
                operation.isPending &&
                operation.variables?.type === 'download_json' &&
                operation.variables?.id === environment.id
              }
              title='下载宿主机当前保存的原始 OAuth 凭据 JSON（含 Refresh Token）'
              onClick={() =>
                operation.mutate({ type: 'download_json', id: environment.id })
              }
            >
              <Download className='size-4' aria-hidden='true' />
              下载原始 JSON
            </Button>
          ) : null}
          {perms.admin ? (
            <>
              <Button
                type='button'
                size='sm'
                variant='outline'
                disabled={busy}
                title='导出包含环境指纹、代理与凭据的无状态 v2 完整包（OAuth / API Key 均支持）'
                onClick={() => setExportPackId(environment.id)}
              >
                <Download className='size-4' aria-hidden='true' />
                导出完整包
              </Button>
              {exportPackId === environment.id ? (
                <Suspense fallback={null}>
                  <VmPackageDialog
                    kind='gemini'
                    vmId={environment.id}
                    open
                    onOpenChange={(open) => {
                      if (!open) setExportPackId(null)
                    }}
                  />
                </Suspense>
              ) : null}
            </>
          ) : null}
          {environment.auth_method === 'oauth' &&
          environment.auth_state === 'authorized' ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              disabled={
                busy || !payloadReady || environment.proxy_ready === false
              }
              loading={
                operation.isPending &&
                operation.variables?.type === 'usage' &&
                operation.variables?.id === environment.id
              }
              title='立即通过隔离通道查询该 Google 账号最新的官方配额（5 小时 / 7 天窗口）'
              onClick={() =>
                operation.mutate({ type: 'usage', id: environment.id })
              }
            >
              探测额度 (agy /usage)
            </Button>
          ) : null}
          {environment.auth_method !== 'api_key' &&
          (environment.auth_state === 'authorized' ||
            environment.auth_state === 'reauth_required') ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              disabled={
                busy || !payloadReady || environment.proxy_ready === false
              }
              onClick={() =>
                operation.mutate({ type: 'refresh', id: environment.id })
              }
            >
              刷新数据
            </Button>
          ) : null}
          {isCragSubscription && cragSub?.sync_pending ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              disabled={busy}
              onClick={() => operation.mutate({ type: 'sync_subscription' })}
            >
              继续同步订阅
            </Button>
          ) : null}
          {isCragSubscription &&
          environment.auth_method === 'oauth' &&
          !environment.crag_license?.valid &&
          !cragLicenseSeatActionBlocked(environment.crag_license?.code) ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              disabled={busy || !payloadReady || !cragSub?.active}
              onClick={() =>
                operation.mutate({ type: 'bind_seat', id: environment.id })
              }
            >
              {environment.crag_license?.code &&
              environment.crag_license.code !== 'license_required'
                ? '重新绑定 CRAG 授权名额'
                : '绑定 CRAG 授权名额'}
            </Button>
          ) : null}
          {isCragSubscription &&
          environment.auth_method === 'oauth' &&
          environment.crag_license?.valid &&
          environment.crag_license.scope === 'host' &&
          cragSub?.reclaim_supported ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              disabled={busy}
              onClick={() =>
                operation.mutate({ type: 'release_seat', id: environment.id })
              }
            >
              释放 CRAG 授权名额
            </Button>
          ) : null}
          {isCragSubscription && !cragSub?.sync_pending ? (
            <>
              <GeminiRedeemDialog
                mode='crag_subscription'
                triggerLabel={
                  cragSub?.active ? '叠加/续费 CRAGGemini 订阅' : undefined
                }
                onRedeemed={() => {
                  void client.invalidateQueries({ queryKey: QUERY_KEY })
                }}
              />
              <Button type='button' size='sm' variant='outline' asChild>
                <Link
                  to='/crag-subscription'
                  search={{ product: 'craggemini' }}
                >
                  购买 CRAGGemini 订阅
                </Link>
              </Button>
            </>
          ) : null}
          {environment.auth_method !== 'api_key' &&
          environment.auth_state === 'disabled' ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              disabled={busy}
              onClick={() =>
                operation.mutate({ type: 'enable', id: environment.id })
              }
            >
              启用
            </Button>
          ) : null}
          {onDisable ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              disabled={busy || environment.auth_state === 'disabled'}
              onClick={(event) => onDisable(event.currentTarget)}
            >
              停用
            </Button>
          ) : null}
          <Button
            type='button'
            size='sm'
            variant='outline'
            disabled={busy}
            onClick={() => {
              setDeleteId(environment.id)
              setDeleteInput('')
            }}
          >
            删除
          </Button>
        </div>
        {environment.auth_method !== 'api_key' && reauthOpen ? (
          <GeminiReauthPanel
            environmentId={environment.id}
            oauthAvailable={canInstall && !inventory.data.oauth_runtime_issue}
            oauthBlockedReason={
              inventory.data.oauth_runtime_issue
                ? OAUTH_ISSUES[inventory.data.oauth_runtime_issue]
                : !canInstall
                  ? '请先安装并激活 Gemini 载荷后再使用 agy CLI 终端授权。'
                  : null
            }
            proxyReady={environment.proxy_ready !== false}
            busy={busy}
            submittingRt={
              operation.isPending &&
              operation.variables?.type === 'authorize_rt' &&
              operation.variables?.id === environment.id
            }
            defaultMode={
              environment.auth_state !== 'authorized' ||
              environment.oauth_imported
                ? 'oauth'
                : 'rt'
            }
            onLoggedIn={(updated) => {
              setReauthOpen(false)
              if (updated) {
                void syncGeminiEnvironment(client, updated)
              } else {
                void client.invalidateQueries({ queryKey: QUERY_KEY })
              }
            }}
            onSubmitRt={(oauthAccount) =>
              operation.mutate({
                type: 'authorize_rt',
                id: environment.id,
                oauthAccount,
              })
            }
            onClose={() => setReauthOpen(false)}
          />
        ) : null}
        <AntigravityUsage environment={environment} />
        <GeminiBasicPrefs environment={environment} busy={busy} />
        {perms.admin ? (
          <Suspense fallback={null}>
            <GoogleAiPlanAccountCard
              envId={environment.id}
              onRegularReauth={
                environment.auth_method === 'oauth'
                  ? () => setReauthOpen(true)
                  : undefined
              }
            />
          </Suspense>
        ) : null}
        {environment.auth_method === 'oauth' &&
        environment.auth_state === 'authorized' ? (
          terminalUnavailable ? (
            <p role='status' className='text-sm text-muted-foreground'>
              暂时无法启动 Gemini：{terminalUnavailable}
            </p>
          ) : (
            <GeminiTerminal
              key={environment.id}
              environmentId={environment.id}
              busy={busy}
            />
          )
        ) : null}
      </div>
    ) : null

  return (
    <section
      className='max-w-3xl min-w-0 space-y-4'
      aria-label='Gemini 宿主环境'
    >
      {isImport ? (
        <div className='space-y-3'>
          <ol
            aria-label='Gemini 导入进度'
            className='grid grid-cols-4 gap-1 rounded-lg border bg-card p-1 text-xs sm:text-sm'
          >
            {['账号', '代理和规格', '登录', '上线验证'].map((label, index) => (
              <li
                key={label}
                className='flex flex-col items-center gap-1 rounded-md p-2 text-center text-muted-foreground aria-[current=step]:bg-accent aria-[current=step]:font-medium aria-[current=step]:text-accent-foreground sm:flex-row sm:gap-2'
                aria-current={importStep === index + 1 ? 'step' : undefined}
              >
                <span className='inline-flex size-5 items-center justify-center rounded-full border bg-background text-foreground'>
                  {index + 1}
                </span>
                {label}
              </li>
            ))}
          </ol>
          <p className='text-sm text-muted-foreground'>
            在宿主机导入 Gemini 账号，不创建虚拟机。已有账号在{' '}
            <Link to='/vm' className='text-primary underline'>
              虚拟机
            </Link>{' '}
            管理。
          </p>
        </div>
      ) : null}
      <GeminiStartupStatus inventory={inventory.data} />
      {isImport && isCragSubscription && cragSub?.sync_pending ? (
        <div>
          <Button
            type='button'
            size='sm'
            variant='outline'
            disabled={busy}
            onClick={() => operation.mutate({ type: 'sync_subscription' })}
          >
            继续同步订阅
          </Button>
        </div>
      ) : null}
      {isImport && (awaitingRedemption || isCragSubscription) ? (
        <div className='flex flex-wrap items-center gap-2'>
          <GeminiRedeemDialog
            mode={isCragSubscription ? 'crag_subscription' : 'legacy_release'}
            triggerVisible={awaitingRedemption || isCragSubscription}
            onRedeemed={() => {
              if (!isCragSubscription) {
                client.setQueryData<GeminiInventory>(
                  QUERY_KEY,
                  (current) =>
                    current && {
                      ...current,
                      payload_state: 'installed',
                      payload_issue: null,
                      release_activated: true,
                    }
                )
              }
              void client.invalidateQueries({ queryKey: QUERY_KEY })
            }}
          />
          {isCragSubscription ? (
            <Button type='button' size='sm' variant='outline' asChild>
              <Link to='/crag-subscription' search={{ product: 'craggemini' }}>
                购买 CRAGGemini 订阅
              </Link>
            </Button>
          ) : null}
        </div>
      ) : null}
      {isImport ? (
        importCompleted ? (
          <section
            aria-label='导入完成摘要'
            className='space-y-3 rounded-lg border border-border/80 bg-card/50 p-4'
          >
            <div className='flex flex-wrap items-center justify-between gap-2'>
              <h3 className='text-sm font-semibold'>
                {batchImportSummary
                  ? '批量导入完成'
                  : environment?.auth_state === 'authorized'
                    ? '已授权并完成导入'
                    : '已导入账号凭据'}
              </h3>
              {environment ? (
                <span className='rounded bg-muted px-2 py-0.5 text-xs text-muted-foreground'>
                  {geminiAuthorizationLabel(environment)}
                </span>
              ) : null}
            </div>
            {batchImportSummary ? (
              <p role='status' className='text-sm text-muted-foreground'>
                {batchImportSummary}
              </p>
            ) : null}
            {environment ? (
              <dl className='grid gap-2 text-sm sm:grid-cols-2'>
                <div>
                  <dt className='text-xs text-muted-foreground'>账号 / 环境</dt>
                  <dd className='break-all'>
                    {environment.account?.email || environment.name}
                  </dd>
                </div>
                <div>
                  <dt className='text-xs text-muted-foreground'>绑定代理</dt>
                  <dd>
                    {boundProxy
                      ? geminiProxyOptionLabel(boundProxy)
                      : (environment.proxy_id ?? '未绑定')}
                  </dd>
                </div>
              </dl>
            ) : null}
            {environment &&
            environment.auth_method !== 'api_key' &&
            (loginEnvId === environment.id ||
              environment.auth_state !== 'authorized') ? (
              <div className='space-y-2 border-t pt-3'>
                {loginEnvId === environment.id ? (
                  <GeminiLogin
                    key={environment.id}
                    environmentId={environment.id}
                    oauthAvailable={
                      canInstall && !inventory.data.oauth_runtime_issue
                    }
                    oauthBlockedReason={oauthBlockedReason}
                    proxyReady={environment.proxy_ready !== false}
                    busy={busy}
                    onLoggedIn={handleLoggedIn}
                  />
                ) : (
                  <div className='flex flex-wrap items-center gap-2'>
                    <Button
                      type='button'
                      size='sm'
                      variant='outline'
                      disabled={
                        busy || !canInstall || environment.proxy_ready === false
                      }
                      onClick={() => setLoginEnvId(environment.id)}
                    >
                      启动 Google 授权终端
                    </Button>
                    <span className='text-xs text-muted-foreground'>
                      该凭据尚未完成官方 Google 授权，可直接打开 agy CLI
                      终端完成授权。
                    </span>
                  </div>
                )}
              </div>
            ) : null}
            <div className='flex flex-wrap items-center gap-2 pt-1'>
              <Button
                type='button'
                size='sm'
                disabled={busy}
                onClick={handleResetImportFlow}
              >
                继续导入下一个
              </Button>
              <Button type='button' size='sm' variant='outline' asChild>
                <Link to='/vm'>前往虚拟机管理</Link>
              </Button>
            </div>
          </section>
        ) : (
          <div className='space-y-4'>
            {!authorizing ? (
              <>
                <fieldset className='space-y-2'>
                  <legend className='text-sm font-semibold'>
                    1. 选择账号导入方式
                  </legend>
                  <div className='flex flex-wrap gap-2 text-sm'>
                    <label className='flex min-h-11 cursor-pointer items-center gap-2 rounded-md border px-3 has-checked:border-primary has-checked:bg-accent'>
                      <input
                        type='radio'
                        name='gemini-auth-method'
                        checked={authMethod === 'oauth'}
                        disabled={busy}
                        onChange={() => {
                          setAuthMethod('oauth')
                          resetAccountImport()
                        }}
                      />
                      Google 授权
                    </label>
                    <label className='flex min-h-11 cursor-pointer items-center gap-2 rounded-md border px-3 has-checked:border-primary has-checked:bg-accent'>
                      <input
                        type='radio'
                        name='gemini-auth-method'
                        checked={authMethod === 'oauth_file'}
                        disabled={busy}
                        onChange={() => {
                          setAuthMethod('oauth_file')
                          updateCreatedDraft(null)
                          setLoginEnvId(null)
                        }}
                      />
                      使用 RT 或者 JSON 格式导入
                    </label>
                  </div>
                </fieldset>
                <GeminiImportProxy
                  onRetry={retryGemini}
                  selection={selection}
                  seats={seats}
                  proxyId={proxyId}
                  onSelectProxy={handleSelectProxy}
                  pasteText={proxyPasteText}
                  onPasteTextChange={setProxyPasteText}
                  disabled={busy}
                  status={proxies.status}
                  createdId={createdId}
                />
              </>
            ) : null}
            <section
              aria-label='步骤 3：授权与导入账号'
              className='space-y-3 rounded-lg border border-border/80 bg-card/50 p-4'
            >
              {authMethod === 'oauth' ? (
                createdId && loginEnvId === createdId ? (
                  <div className='space-y-3'>
                    <div className='flex flex-wrap items-center justify-between gap-2'>
                      <div className='min-w-0 space-y-1 wrap-anywhere'>
                        <h3 className='text-sm font-semibold'>
                          {environment?.account?.email ||
                            environment?.name ||
                            createdId}
                        </h3>
                        <p className='text-xs text-muted-foreground'>
                          Gemini 宿主 ·{' '}
                          {boundProxy
                            ? geminiProxyOptionLabel(boundProxy)
                            : (environment?.proxy_id ?? '正在核对代理')}
                        </p>
                      </div>
                      {environment?.auth_state !== 'authorized' ? (
                        <Button
                          type='button'
                          variant='outline'
                          disabled={busy}
                          onClick={() => setLoginEnvId(null)}
                        >
                          返回修改代理
                        </Button>
                      ) : null}
                    </div>
                    <GeminiLogin
                      key={createdId}
                      environmentId={createdId}
                      oauthAvailable={
                        canInstall && !inventory.data.oauth_runtime_issue
                      }
                      oauthBlockedReason={oauthBlockedReason}
                      proxyReady={environment?.proxy_ready !== false}
                      busy={busy}
                      onLoggedIn={handleLoggedIn}
                    />
                    <div className='flex flex-wrap items-center gap-2 border-t pt-2'>
                      <Button
                        type='button'
                        size='sm'
                        variant='ghost'
                        disabled={busy}
                        onClick={handleResetImportFlow}
                      >
                        重新开始
                      </Button>
                    </div>
                  </div>
                ) : (
                  <form
                    autoComplete='off'
                    className='space-y-3'
                    onSubmit={(event) => {
                      event.preventDefault()
                      if (canInstall) {
                        operation.mutate({ type: 'start_oauth_import' })
                      }
                    }}
                  >
                    <h3 className='text-sm font-semibold'>
                      3. 登录 Google 账号
                    </h3>
                    <p className='text-sm text-muted-foreground'>
                      每次授权一个账号。点击后会自动显示完整链接，无需操作终端。登录后粘贴回调链接或授权码，系统会自动验证接入。
                    </p>
                    <div className='flex flex-wrap items-center gap-2'>
                      <Button
                        type='submit'
                        loading={
                          operation.isPending &&
                          operation.variables?.type === 'start_oauth_import'
                        }
                        className='max-sm:min-h-11 max-sm:w-full'
                        disabled={
                          busy ||
                          !canInstall ||
                          !hasValidProxyInput ||
                          Boolean(inventory.data.oauth_runtime_issue)
                        }
                      >
                        {createdId
                          ? '重新启动 Google 授权终端'
                          : '启动 Google 授权终端并开始导入'}
                      </Button>
                      {createdId ? (
                        <Button
                          type='button'
                          size='sm'
                          variant='ghost'
                          disabled={busy}
                          onClick={handleResetImportFlow}
                        >
                          重新开始
                        </Button>
                      ) : null}
                    </div>
                  </form>
                )
              ) : (
                <form
                  autoComplete='off'
                  className='space-y-3'
                  onSubmit={(event) => {
                    event.preventDefault()
                    if (canInstall) operation.mutate({ type: 'create' })
                  }}
                >
                  <div className='space-y-2'>
                    <Label htmlFor='gemini-account-file'>
                      账号 JSON 文件（或 .txt）
                    </Label>
                    <Input
                      id='gemini-account-file'
                      key={`${createdId ?? ''}-${accountText.trim() ? 'pasted' : 'file'}`}
                      type='file'
                      accept='.json,.txt,application/json,text/plain'
                      required={!accountText.trim()}
                      disabled={operation.isPending}
                      aria-describedby='gemini-account-file-help'
                      onChange={(event) =>
                        handleAccountFileChange(
                          event.target.files?.item(0) ?? null
                        )
                      }
                    />
                    <div className='space-y-1.5'>
                      <Label htmlFor='gemini-account-paste'>
                        或直接粘贴账号 JSON / Refresh Token（1//...）
                      </Label>
                      <textarea
                        id='gemini-account-paste'
                        rows={3}
                        spellCheck={false}
                        {...NO_AUTOFILL_INPUT_PROPS}
                        disabled={operation.isPending}
                        placeholder='[{"email": "user@example.com", "refresh_token": "1//..."}] 或直接粘贴 1//...'
                        className='block w-full rounded-md border bg-background px-3 py-2 font-mono text-xs'
                        value={accountText}
                        onChange={(event) =>
                          handleAccountTextChange(event.target.value)
                        }
                      />
                    </div>
                    <p
                      id='gemini-account-file-help'
                      className='text-xs text-muted-foreground'
                    >
                      支持 Antigravity Manager / Antigravity2API、Antigravity
                      Tools、CLIProxyAPI（CPA）、sub2api 等导出的账号 JSON 及
                      Refresh Token（1//...）。
                    </p>
                    {accountImportError ? (
                      <p role='alert' className='text-sm text-destructive'>
                        {accountImportError}
                      </p>
                    ) : null}
                    {accountImport && selectedImportAccount ? (
                      <div className='space-y-2 rounded-md border bg-muted/30 p-3 text-sm'>
                        {accountImport.accounts.length > 1 ? (
                          <div className='space-y-2'>
                            <label className='flex items-center gap-2 text-sm font-medium'>
                              <input
                                type='checkbox'
                                checked={batchImport}
                                disabled={operation.isPending}
                                onChange={(event) =>
                                  setBatchImport(event.target.checked)
                                }
                              />
                              批量导入全部 {accountImport.accounts.length}{' '}
                              {seats || proxyPool.some((p) => p.seats?.gemini)
                                ? '个账号（每个账号各占一条代理的 Gemini 环境名额，从所选代理开始往下排）'
                                : '个账号（共用所选代理）'}
                            </label>
                            {batchImport && batchSeatsShort > 0 ? (
                              <p
                                role='status'
                                className='text-xs text-muted-foreground'
                              >
                                有空位的代理不够，最后 {batchSeatsShort}{' '}
                                个账号会跳过。
                              </p>
                            ) : null}
                            {!batchImport ? (
                              <div className='space-y-1.5'>
                                <Label htmlFor='gemini-import-account'>
                                  选择要导入的账号（共{' '}
                                  {accountImport.accounts.length} 个）
                                </Label>
                                <select
                                  id='gemini-import-account'
                                  className='block w-full rounded-md border bg-background p-2 text-sm'
                                  disabled={operation.isPending}
                                  value={String(accountImportIndex)}
                                  onChange={(event) => {
                                    const nextIndex = Number(event.target.value)
                                    if (
                                      Number.isInteger(nextIndex) &&
                                      nextIndex >= 0 &&
                                      nextIndex < accountImport.accounts.length
                                    ) {
                                      setAccountImportIndex(nextIndex)
                                    }
                                  }}
                                >
                                  {accountImport.accounts.map((item, idx) => (
                                    <option
                                      key={`${item.label}-${idx}`}
                                      value={idx}
                                    >
                                      {item.label}
                                    </option>
                                  ))}
                                </select>
                              </div>
                            ) : null}
                          </div>
                        ) : null}
                        <p
                          role='status'
                          className='text-xs text-muted-foreground'
                        >
                          已识别：
                          {
                            GEMINI_IMPORT_FORMAT_LABELS[accountImport.format]
                          } ·{' '}
                          {batchImport && accountImport.accounts.length > 1
                            ? `共 ${accountImport.accounts.length} 个账号将依次导入`
                            : selectedImportAccount.hasRefreshToken
                              ? 'OAuth Refresh Token（自动换票）'
                              : 'OAuth 短期访问令牌'}
                          {!batchImport && selectedImportAccount.email
                            ? ` · ${selectedImportAccount.email}`
                            : ''}
                          {!batchImport && selectedImportAccount.project_id
                            ? ` · 项目 ${selectedImportAccount.project_id}`
                            : ''}
                          {!batchImport &&
                          selectedImportAccount.oauth_client_key
                            ? ` · 客户端 ${selectedImportAccount.oauth_client_key}`
                            : ''}
                          {accountImport.skippedNonGemini > 0
                            ? `（已忽略 ${accountImport.skippedNonGemini} 个非 Gemini/Antigravity 账号）`
                            : ''}
                          {accountImport.skippedApiKey > 0
                            ? `（已跳过 ${accountImport.skippedApiKey} 个 API Key 账号，请改用 API 渠道）`
                            : ''}
                        </p>
                        {!selectedImportAccount.hasRefreshToken &&
                        accountImportParsedAt > 0 &&
                        selectedImportAccount.oauth_account.expiry_timestamp !=
                          null &&
                        selectedImportAccount.oauth_account.expiry_timestamp *
                          1000 <=
                          accountImportParsedAt ? (
                          <p className='text-xs text-amber-700 dark:text-amber-300'>
                            提示：文件中的访问令牌可能已过期，导入验证时可能会被
                            Google 拒绝；请提供含 Refresh Token 的文件或改用
                            Google 授权。
                          </p>
                        ) : null}
                      </div>
                    ) : null}
                  </div>
                  <Button
                    type='submit'
                    loading={
                      operation.isPending &&
                      operation.variables?.type === 'create'
                    }
                    disabled={
                      busy ||
                      !canInstall ||
                      !hasValidProxyInput ||
                      (!accountFile && !accountText.trim()) ||
                      Boolean(accountImportError) ||
                      !selectedImportAccount
                    }
                  >
                    {batchImport && (accountImport?.accounts.length ?? 0) > 1
                      ? `批量验证并导入 ${accountImport?.accounts.length ?? 0} 个账号`
                      : '验证并导入账号'}
                  </Button>
                </form>
              )}
            </section>
          </div>
        )
      ) : !environment ? (
        <p role='status' className='text-sm text-muted-foreground'>
          Gemini 环境已删除或不可用。
        </p>
      ) : null}
      {operation.isError ? (
        <GeminiOperationError error={operation.error} />
      ) : null}
      {environment && !isImport ? (
        <GeminiDetails
          environment={environment}
          initialTab={initialTab}
          seats={seats}
        >
          {detailAccount}
        </GeminiDetails>
      ) : null}
      <ConfirmDialog
        open={Boolean(deleteId)}
        onOpenChange={(open) => {
          if (!open && !deletingEnvironment) {
            setDeleteId(null)
            setDeleteInput('')
            if (operation.isError && operation.variables?.type === 'delete') {
              operation.reset()
            }
          }
        }}
        title={
          deleteId ? `删除 Gemini 环境 ${deleteTarget?.name || deleteId}` : ''
        }
        desc={
          deleteId
            ? `将移除环境 ${deleteId}${deleteTarget?.name ? `（${deleteTarget.name}）` : ''} 及其本地 OAuth 凭证、代理座位与调度绑定，操作不可撤销。`
            : ''
        }
        confirmText='删除环境'
        cancelBtnText='取消'
        destructive
        disabled={!deleteIdMatched}
        isLoading={deletingEnvironment}
        handleConfirm={submitDeleteEnvironment}
      >
        {deleteId ? (
          <>
            {operation.isError && operation.variables?.type === 'delete' ? (
              <GeminiOperationError error={operation.error} />
            ) : null}
            <div className='space-y-1.5'>
              <Label
                htmlFor={deleteInputId}
                className='text-xs text-muted-foreground'
              >
                输入环境 ID{' '}
                <code className='font-mono text-foreground'>{deleteId}</code>{' '}
                确认删除
              </Label>
              <Input
                id={deleteInputId}
                autoComplete='off'
                spellCheck={false}
                placeholder={deleteId}
                aria-label='确认 ID'
                value={deleteInput}
                onChange={(e) => setDeleteInput(e.target.value)}
                onKeyDown={(event) => {
                  if (
                    deleteIdMatched &&
                    !deletingEnvironment &&
                    consumeSubmitEnter(event)
                  ) {
                    submitDeleteEnvironment()
                  }
                }}
              />
            </div>
          </>
        ) : null}
      </ConfirmDialog>
    </section>
  )
}

export function GeminiOperationError({ error }: { error: Error }) {
  const parsed = geminiError(error, '')
  const action = geminiInferenceErrorAction(parsed.code)
  return (
    <div className='space-y-1'>
      <p role='alert' className='text-sm text-destructive'>
        {error.message}
      </p>
      {action ? (
        <p className='text-xs text-muted-foreground'>{action}</p>
      ) : null}
      {isGeminiHostIssue(parsed.code) ? <GeminiMaintenanceLink /> : null}
    </div>
  )
}
