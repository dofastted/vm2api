import { lazy, Suspense, useMemo, useRef, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import type {
  AutoStopSummary,
  CredentialHealthMode,
  CredentialLifecycleAggregate,
  CredentialLifecycleSummary,
  HealthVerdict,
  LiveModelCooldown,
  VmCircuit,
  VmProxySnap,
} from '@/types/panel-vm'
import { Check, Copy, ExternalLink, KeyRound, Upload } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { NO_AUTOFILL_INPUT_PROPS } from '@/lib/autofill'
import { copyText } from '@/lib/clipboard'
import type { GeminiPanelEvidence } from '@/lib/gemini-account-status'
import {
  type GeminiModelCatalogEntry,
  geminiAuthorizationLabel,
  geminiInferenceErrorAction,
} from '@/lib/gemini-account-status'
import { isGeminiHostIssue } from '@/lib/gemini-recovery'
import { loginAuthCode } from '@/lib/login-terminal'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Textarea } from '@/components/ui/textarea'
import {
  type LoginTerminalHandle,
  WsTerminal,
} from '@/components/ws-terminal-lazy'
import type { SupplierTag } from '@/features/afo/types'
import { GeminiMaintenanceLink } from '@/features/settings/gemini-maintenance-link'
import { VmDialogActions } from '@/features/vm/vm-dialog-actions'
import { useVmPerms } from '@/features/vm/vm-perms'
import {
  GEMINI_IMPORT_FORMAT_LABELS,
  type GeminiOAuthImportPayload,
  type ParsedGeminiImportResult,
  parseGeminiAccountImportText,
  readGeminiAccountImportFile,
} from './gemini-account-import'
import { geminiBatchProxyIds } from './gemini-batch-proxy'
import { GeminiImportProxy } from './gemini-import-proxy'
import {
  GeminiOnboardingProgress,
  type GeminiOnboarding,
  type GeminiOnboardingGate,
} from './gemini-onboarding'
import {
  GEMINI_INVENTORY_KEY as QUERY_KEY,
  GEMINI_ROOT as ROOT,
  type PAYLOAD_ISSUES,
  defaultGeminiEnvName,
  ensureGeminiOAuthImport,
  geminiInventoryOptions,
  geminiProxyHasSeat,
  geminiProxyOptionLabel,
  geminiProxyOptions,
  type GeminiOAuthDraft,
  type GeminiProxy,
  geminiSeats,
  geminiError,
  importGeminiProxyText,
  isGeminiProxy,
  syncGeminiEnvironment,
  useGeminiBusy,
  useGeminiMutation,
  useGeminiWrite,
  type BeginGeminiWrite,
} from './gemini-operations'
import { GeminiStartupStatus, OAUTH_ISSUES } from './gemini-startup-status'

const GeminiRedeemDialog = lazy(() =>
  import('@/features/billing/gemini-redeem-dialog').then((m) => ({
    default: m.GeminiRedeemDialog,
  }))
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
  /** 只读客户视图：服务端已去掉订阅类型。 */
  plan_hidden?: boolean
  /** 只读客户视图：服务端附带的代理（没有代理池可查时用）。 */
  proxy_view?: VmProxySnap | null
  id: string
  slot_code?: string | null
  slot_seq?: number | null
  email?: string | null
  name: string
  proxy_id: string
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
  google_account_status?:
    'online' | 'verification_required' | 'banned' | 'unavailable' | null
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
  effective_max_concurrency?: number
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
  /** Post-login onboarding (absent on environments authorized before it existed). */
  onboarding?: GeminiOnboarding | null
  onboarding_gate?: GeminiOnboardingGate | null
  account: {
    state: 'ok' | 'partial' | 'error' | 'reauth_required'
    checked_at: string | null
    data_at?: string | null
    usage_probed_at?: string | null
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
  // After the login frame the panel shows the onboarding progress instead of the terminal.
  const [onboarding, setOnboarding] = useState<{
    initial: GeminiOnboarding | null
  } | null>(null)
  const terminalRef = useRef<LoginTerminalHandle>(null)
  const begin = useGeminiWrite()
  const loginWrite = useRef<ReturnType<BeginGeminiWrite> | undefined>(undefined)
  const resource = `${ROOT}/environments/${encodeURIComponent(environmentId)}`
  const canStart = oauthAvailable && proxyReady && !busy

  const handleCopy = async () => {
    if (!authUrl) return
    if (await copyText(authUrl)) {
      setCopyState('copied')
      toast.success('已复制授权链接')
    } else {
      setCopyState('failed')
      toast.error('复制失败，请选中输入框中的链接手动复制')
    }
  }

  const handleSubmitCode = () => {
    if (!connected || submitted || loggedIn || loginWrite.current) return
    const parsed = loginAuthCode(codeInput, 'gemini')
    if (!parsed) {
      setCodeError('请输入有效的 Google 授权码或完整回调链接')
      return
    }
    if (!terminalRef.current?.paste(parsed)) {
      setCodeError('终端尚未就绪或已断开，请先重连 agy CLI 终端')
      return
    }
    setCodeError(null)
    setCodeInput('')
    loginWrite.current = begin?.('agy CLI 授权换票')
    setSubmitted(true)
    toast.success('授权码已回填到 agy CLI 终端，等待登录完成')
  }

  const resetConnection = () => {
    loginWrite.current?.('unknown', true)
    loginWrite.current = undefined
    setConnected(false)
    setAuthUrl(initialAuthUrl)
    setCodeError(null)
    setCopyState(null)
    setSubmitted(false)
    setLoggedIn(false)
  }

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
      <p className='text-xs text-muted-foreground'>
        在隔离沙箱中运行 <span className='font-mono'>agy</span> CLI 终端完成
        Google OAuth
        授权：终端输出授权链接后在浏览器打开登录，再把回调链接或授权码回填回终端。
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
        <div className='space-y-2 rounded-md border border-border/80 bg-background/80 p-3'>
          <Label htmlFor={`gemini-auth-url-${environmentId}`}>
            Google 授权链接
          </Label>
          <Input
            id={`gemini-auth-url-${environmentId}`}
            readOnly
            value={authUrl}
            className='font-mono text-xs'
            onFocus={(event) => event.currentTarget.select()}
          />
          <div className='flex flex-wrap items-center gap-2'>
            <Button
              type='button'
              size='sm'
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
            <Button asChild size='sm' variant='outline'>
              <a href={authUrl} target='_blank' rel='noreferrer'>
                <ExternalLink className='size-4' aria-hidden='true' />
                打开 Google 授权页
              </a>
            </Button>
          </div>
          {copyState === 'copied' ? (
            <p role='status' className='text-xs text-muted-foreground'>
              已复制授权链接，请在使用此环境绑定代理的浏览器中打开。
            </p>
          ) : copyState === 'failed' ? (
            <p role='alert' className='text-xs text-destructive'>
              复制失败，请选中上方输入框中的链接手动复制。
            </p>
          ) : null}
        </div>
      ) : canStart ? (
        <p role='status' className='text-xs text-muted-foreground'>
          {connected
            ? '正在等待 agy CLI 终端输出 Google 授权链接…'
            : '正在连接 agy CLI 授权终端…'}
        </p>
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
            disabled={submitted || loggedIn}
            className='min-w-0 flex-1 font-mono text-xs'
            onChange={(event) => {
              setCodeInput(event.target.value)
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
            onClick={() => {
              if (terminalRef.current?.reconnect) {
                terminalRef.current.reconnect()
              } else {
                resetConnection()
              }
            }}
          >
            重启终端
          </Button>
        </div>
        {codeError ? (
          <p role='alert' className='text-xs text-destructive'>
            {codeError}
          </p>
        ) : submitted && !loggedIn ? (
          <p role='status' className='text-xs text-muted-foreground'>
            已将授权码回填至 agy CLI 终端，正在等待凭据落地与环境同步…
          </p>
        ) : null}
      </form>

      {canStart ? (
        <div
          aria-label='agy CLI 授权终端'
          className='h-[min(360px,55dvh)] rounded-md border border-border/80 bg-black/95 p-1'
        >
          <WsTerminal
            key={environmentId}
            beginWrite={begin}
            ref={terminalRef}
            officialLogin
            authProvider='gemini'
            ticketPath={`${resource}/terminal-ticket`}
            socketPath={`${resource}/terminal/ws`}
            canReconnect={canStart && !loggedIn}
            onReconnect={resetConnection}
            onAuthUrl={(url) => {
              if (url) {
                loginWrite.current?.('unknown', true)
                loginWrite.current = undefined
                setAuthUrl(url)
                setSubmitted(false)
              }
            }}
            onConnectionChange={(next) => {
              setConnected(next)
              if (!next) {
                loginWrite.current?.('unknown', true)
                loginWrite.current = undefined
                setSubmitted(false)
              }
            }}
            onLogin={(result) => {
              loginWrite.current?.('success')
              loginWrite.current = undefined
              setSubmitted(false)
              setLoggedIn(true)
              toast.success('已完成 Google 授权换票，开始接入验证')
              const updated =
                result?.environment &&
                typeof result.environment === 'object' &&
                'id' in result.environment
                  ? (result.environment as GeminiEnvironment)
                  : null
              // Not released yet: init -> probe models -> first chat run before scheduling.
              setOnboarding({ initial: updated?.onboarding ?? null })
            }}
          />
        </div>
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
  const [startedOAuth, setStartedOAuth] = useState(defaultMode === 'oauth')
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
    if (busy || submittingRt || !proxyReady) return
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
            disabled={submittingRt}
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
            disabled={submittingRt}
            onClick={() => {
              setStartedOAuth(true)
              setMode('oauth')
            }}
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
          id={`gemini-rt-form-${environmentId}`}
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
                aria-label='选择重新授权 JSON 文件'
                type='file'
                disabled={busy || submittingRt}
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
          <VmDialogActions pending={submittingRt}>
            <Button
              type='submit'
              form={`gemini-rt-form-${environmentId}`}
              loading={submittingRt}
              disabled={busy || !proxyReady || !selectedAccount}
            >
              使用 RT 重新授权
            </Button>
          </VmDialogActions>
        </form>
      ) : null}
      {startedOAuth ? (
        <div hidden={mode !== 'oauth'}>
          <GeminiLogin
            key={environmentId}
            environmentId={environmentId}
            oauthAvailable={oauthAvailable}
            oauthBlockedReason={oauthBlockedReason}
            proxyReady={proxyReady}
            busy={busy}
            onLoggedIn={onLoggedIn}
          />
        </div>
      ) : null}
    </div>
  )
}

type OAuthImportAccount = Extract<
  ParsedGeminiImportResult['accounts'][number],
  { kind: 'oauth' }
>

type OAuthImportResult = Omit<ParsedGeminiImportResult, 'accounts'> & {
  accounts: OAuthImportAccount[]
}

function extractOAuthImportResult(
  result: ParsedGeminiImportResult
): OAuthImportResult {
  const accounts = result.accounts.filter(
    (item): item is OAuthImportAccount => item.kind === 'oauth'
  )
  if (!accounts.length) {
    throw new Error(
      '未解析到有效的 OAuth 账号 JSON 或 Refresh Token（1//...）。'
    )
  }
  return { ...result, accounts }
}

export function GeminiEnvironments() {
  const client = useQueryClient()
  const perms = useVmPerms()
  const inventory = useQuery(geminiInventoryOptions())
  const proxies = useQuery({
    ...geminiProxyOptions,
    enabled: inventory.data?.available === true,
  })
  const proxyPool = useMemo(
    () => proxies.data?.proxies ?? [],
    [proxies.data?.proxies]
  )
  const exits = useMemo(
    () => proxyPool.filter((proxy) => isGeminiProxy(proxy)),
    [proxyPool]
  )
  // Gemini seats per row (`bind_limit_gemini`), counted from this inventory.
  // A new environment is only offered rows with a free seat.
  const seats = useMemo(
    () =>
      geminiSeats(
        proxies.data?.config?.bind_limit_gemini,
        inventory.data?.environments
      ),
    [proxies.data?.config?.bind_limit_gemini, inventory.data?.environments]
  )
  const busy = useGeminiBusy()
  const [proxyId, setProxyId] = useState('')
  const [proxyPasteText, setProxyPasteText] = useState('')
  const [authMethod, setAuthMethod] = useState<'oauth' | 'oauth_file'>('oauth')
  const [accountFile, setAccountFile] = useState<File | null>(null)
  const [accountText, setAccountText] = useState('')
  const [accountImport, setAccountImport] = useState<OAuthImportResult | null>(
    null
  )
  const [accountImportIndex, setAccountImportIndex] = useState(0)
  const [batchImport, setBatchImport] = useState(false)
  const [batchImportSummary, setBatchImportSummary] = useState<string | null>(
    null
  )
  const [accountImportError, setAccountImportError] = useState<string | null>(
    null
  )
  const [accountImportParsedAt, setAccountImportParsedAt] = useState(0)
  // Environment whose agy CLI login terminal is open inside the import flow.
  const [loginEnvId, setLoginEnvId] = useState<string | null>(null)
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

  const selectedId = createdId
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
  // While an OAuth import is mid-flight/retrying, keep its own seat selectable so
  // retrying with the same proxy or switching to another free proxy both work.
  const retrySeatEnvId =
    createdDraft && environment?.auth_state !== 'authorized'
      ? createdDraft.id
      : null
  const openExits = useMemo(
    () =>
      exits.filter((proxy) =>
        geminiProxyHasSeat(proxy.id, seats, retrySeatEnvId)
      ),
    [exits, seats, retrySeatEnvId]
  )

  // Accounts a batch import would skip for want of a free Gemini seat.
  const batchSeatsShort =
    batchImport && proxyId && accountImport && accountImport.accounts.length > 1
      ? geminiBatchProxyIds(
          proxyId,
          openExits,
          accountImport.accounts.length,
          seats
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
    // The open terminal is bound to the old proxy; close it so the next
    // start rebinds the environment before a new terminal opens.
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
        setAccountImport(extractOAuthImportResult(parsed))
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
      const parsed = extractOAuthImportResult(
        parseGeminiAccountImportText(rawText)
      )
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
    const chosen = openExits.find((proxy) => proxy.id === proxyId)
    if (!chosen) {
      throw new Error('请先配置或选择一条可用的出口代理。')
    }
    return chosen
  }

  const operation = useGeminiMutation({
    mutationFn: async (action: {
      type: 'start_oauth_import' | 'create' | 'sync_subscription'
    }) => {
      const resource = `${ROOT}/environments`
      if (action.type === 'start_oauth_import') {
        const chosenProxy = await resolveProxyForImport()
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
        const chosenProxy = await resolveProxyForImport()
        let parsedResult = accountImport
        if (!parsedResult) {
          const rawParsed = accountFile
            ? await readGeminiAccountImportFile(accountFile)
            : accountText.trim()
              ? parseGeminiAccountImportText(accountText)
              : null
          parsedResult = rawParsed ? extractOAuthImportResult(rawParsed) : null
        }
        if (batchImport && parsedResult && parsedResult.accounts.length > 1) {
          const created: GeminiEnvironment[] = []
          const failures: string[] = []
          // Each account takes its own Gemini seat, starting with the chosen row.
          const itemProxyIds = geminiBatchProxyIds(
            chosenProxy.id,
            openExits,
            parsedResult.accounts.length,
            seats
          )
          for (let idx = 0; idx < parsedResult.accounts.length; idx += 1) {
            const item = parsedResult.accounts[idx]
            const itemName = defaultGeminiEnvName(
              chosenProxy,
              item.suggestedName || `gemini-${idx + 1}`
            )
            const itemProxyId = itemProxyIds[idx]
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
      if (action.type === 'sync_subscription')
        await api(`${ROOT}/crag-subscription/sync`, { method: 'POST' })
    },
    onSettled: () => client.invalidateQueries({ queryKey: QUERY_KEY }),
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
              to='/settings'
              search={{ tab: 'gemini-config' }}
              hash='gemini-google-ai-plan'
              className='text-primary underline'
            >
              设置 → Gemini → 官方转发链路
            </Link>
            。
          </p>
        ) : null}
      </div>
    )
  const awaitingRedemption =
    inventory.data.payload_state === 'awaiting_redemption'
  const isCragSubscription = inventory.data.payload_mode === 'crag_subscription'
  const cragSub = inventory.data.crag_subscription
  const payloadReady =
    inventory.data.payload_state === 'installed' &&
    inventory.data.release_activated !== false
  const canInstall =
    payloadReady || inventory.data.payload_state === 'install_on_create'
  const isOAuthInProgress =
    authMethod === 'oauth' &&
    Boolean(createdId) &&
    (loginEnvId === createdId ||
      environment?.auth_state !== 'authorized' ||
      (environment.onboarding != null &&
        environment.onboarding.status !== 'completed'))
  const importCompleted =
    Boolean(batchImportSummary) || (Boolean(createdId) && !isOAuthInProgress)

  const hasValidProxyInput =
    openExits.some((proxy) => proxy.id === proxyId) ||
    Boolean(proxyPasteText.trim())

  const oauthBlockedReason = inventory.data.oauth_runtime_issue
    ? OAUTH_ISSUES[inventory.data.oauth_runtime_issue]
    : !canInstall
      ? '请先安装并激活 Gemini 载荷后再使用 agy CLI 终端授权。'
      : null
  // Keep the login terminal mounted until the authorized environment is in the
  // cache, so the import summary replaces it without flashing the start form.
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

  return (
    <section
      className='max-w-3xl min-w-0 space-y-4'
      aria-label='Gemini 宿主环境'
    >
      <p className='text-sm text-muted-foreground'>
        在宿主机导入 Gemini 账号，不创建虚拟机。已有账号在{' '}
        <Link to='/vm' className='text-primary underline'>
          虚拟机
        </Link>{' '}
        管理。
      </p>
      <GeminiStartupStatus inventory={inventory.data} />
      {isCragSubscription && cragSub?.sync_pending ? (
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
      {awaitingRedemption || isCragSubscription ? (
        <div className='flex flex-wrap items-center gap-2'>
          <Suspense fallback={<span role='status'>正在加载兑换入口…</span>}>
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
          </Suspense>
          {isCragSubscription ? (
            <Button type='button' size='sm' variant='outline' asChild>
              <Link to='/crag-subscription' search={{ product: 'craggemini' }}>
                购买 CRAGGemini 订阅
              </Link>
            </Button>
          ) : null}
        </div>
      ) : null}
      {importCompleted ? (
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
                    : environment.proxy_id}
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
          <GeminiImportProxy
            exits={exits}
            openExits={openExits}
            seats={seats}
            proxyId={proxyId}
            onSelectProxy={handleSelectProxy}
            pasteText={proxyPasteText}
            onPasteTextChange={setProxyPasteText}
            disabled={busy}
            proxiesError={proxies.isError}
            createdId={createdId}
          />
          <section
            aria-label='步骤 2：授权与导入账号'
            className='space-y-3 rounded-lg border border-border/80 bg-card/50 p-4'
          >
            <div className='flex flex-wrap items-center justify-between gap-2'>
              <div className='flex items-center gap-2'>
                <span className='inline-flex size-5 items-center justify-center rounded-full bg-primary/12 text-xs font-semibold text-primary tabular-nums'>
                  2
                </span>
                <h3 className='text-sm font-semibold'>授权与导入账号</h3>
              </div>
            </div>
            <fieldset className='space-y-2'>
              <legend className='sr-only'>导入方式</legend>
              <div className='flex flex-wrap gap-4 text-sm'>
                <label className='flex items-center gap-2'>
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
                <label className='flex items-center gap-2'>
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

            {authMethod === 'oauth' ? (
              createdId && loginEnvId === createdId ? (
                <div className='space-y-3'>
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
                  <p className='text-sm text-muted-foreground'>
                    通过所选代理在隔离沙箱中启动 agy CLI
                    终端，输出官方授权链接并在浏览器登录后，回填授权码或回调链接即可完成导入。
                  </p>
                  <div className='flex flex-wrap items-center gap-2'>
                    <Button
                      type='submit'
                      loading={
                        operation.isPending &&
                        operation.variables?.type === 'start_oauth_import'
                      }
                      disabled={busy || !canInstall || !hasValidProxyInput}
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
                            {seats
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
                        {!batchImport && selectedImportAccount.oauth_client_key
                          ? ` · 客户端 ${selectedImportAccount.oauth_client_key}`
                          : ''}
                        {accountImport.skippedNonGemini > 0
                          ? `（已忽略 ${accountImport.skippedNonGemini} 个非 Gemini/Antigravity 账号）`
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
      )}
      {operation.isError ? (
        <GeminiOperationError error={operation.error} />
      ) : null}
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
