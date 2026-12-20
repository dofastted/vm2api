import { useCallback, useEffect, useId, useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import {
  Check,
  Copy,
  ExternalLink,
  KeyRound,
  Link2,
  Plus,
  RefreshCw,
  Send,
  ShieldCheck,
  Trash2,
  Unlink,
  Wifi,
} from 'lucide-react'
import { toast } from 'sonner'
import { api, isApiError } from '@/lib/api'
import { copyText } from '@/lib/clipboard'
import { consumeSubmitEnter } from '@/lib/submit-enter'
import { cn } from '@/lib/utils'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { SettingRow } from '@/components/setting-row'
import type { BeginGeminiWrite } from '@/features/import/gemini-operations'
import { flushStepperCommits } from './int-input'
import { ChipGroup, DraftIntInput, PaneSection } from './scheduler-controls'

export type GoogleAiPlanDefaultTransport =
  'craggemini' | 'google_ai_plan' | 'auto_fallback'

export type GoogleAiPlanTransportMode =
  'inherit' | 'craggemini' | 'google_ai_plan' | 'auto_fallback'

export type GoogleAiPlanSystemPromptMode =
  'passthrough' | 'prepend' | 'append' | 'override'

export type GoogleAiPlanConfigView = {
  enabled: boolean
  default_transport: GoogleAiPlanDefaultTransport
  base_url: string
  oauth_client_id: string
  oauth_client_secret: string
  oauth_client_configured?: boolean
  using_default_oauth_client: boolean
  has_custom_oauth_secret: boolean
  user_agent: string
  custom_headers: Record<string, string>
  system_prompt_mode: GoogleAiPlanSystemPromptMode
  system_prompt_text: string
  header_timeout_ms: number
  stream_idle_timeout_ms: number
  oauth_timeout_ms: number
}

export type GoogleAiPlanCredentialStatus = {
  bound: boolean
  ready: boolean
  email?: string | null
  expires_at_ms?: number | null
  reauth_required: boolean
  last_error?: string | null
  updated_at_ms?: number | null
  has_dpop_key: boolean
  granted_scopes?: string[]
}

export type GoogleAiPlanAccountSummary = {
  credential: GoogleAiPlanCredentialStatus
  transport_mode: GoogleAiPlanTransportMode
  effective_transport: GoogleAiPlanDefaultTransport
  standalone: boolean
}

export type GoogleAiPlanStandaloneEnv = {
  id: string
  name: string
  proxy_id?: string | null
  proxy_configured: boolean
  schedulable: boolean
  schedule_level: number
  schedule_level_mode?: 'auto' | 'manual'
  weight: number
  standalone: true
  transport_mode: GoogleAiPlanTransportMode
  effective_transport: GoogleAiPlanDefaultTransport
  credential: GoogleAiPlanCredentialStatus
}

export type GoogleAiPlanModelSpec = {
  id: string
  display_name: string
  context_window: number
  max_tokens: number
  thinking_levels: string[]
  input_modalities: string[]
}

export type GoogleAiPlanStatusResponse = {
  ok: boolean
  runtime: string
  config: GoogleAiPlanConfigView
  models: GoogleAiPlanModelSpec[]
  ready_account_count: number
  endpoints: {
    base: string
    anthropic_messages: string
    openai_chat: string
    openai_responses: string
    gemini_v1beta: string
    interactions: string
    interactions_root: string
    models: string
  }
  accounts: Record<string, GoogleAiPlanAccountSummary>
  standalone_environments: GoogleAiPlanStandaloneEnv[]
}

type OAuthSessionView = {
  session_id: string
  env_id: string
  auth_url: string
  redirect_uri: string
  state: 'pending' | 'completed' | 'failed' | 'expired'
  error?: string | null
  email?: string | null
  expires_at_ms: number
}

type TestChatResponse = {
  ok: boolean
  env_id: string
  model: string
  transport: string
  latency_ms: number
  text?: string | null
  thinking?: string | null
  usage?: Record<string, number> | null
  status?: number | null
  error?: string | null
}

type ProbeResponse = {
  ok: boolean
  env_id: string
  proxy_configured?: boolean | null
  latency_ms: number
  status?: number | null
  error?: string | null
}

export const GOOGLE_AI_PLAN_STATUS_KEY = [
  'panel',
  'gemini',
  'google-ai-plan',
  'status',
] as const

export const DEFAULT_GOOGLE_AI_PLAN_CONFIG: GoogleAiPlanConfigView = {
  enabled: false,
  default_transport: 'craggemini',
  base_url: 'https://generativelanguage.googleapis.com/v1beta',
  oauth_client_id: '',
  oauth_client_secret: '',
  oauth_client_configured: false,
  using_default_oauth_client: false,
  has_custom_oauth_secret: false,
  user_agent: 'pi/0.68.0',
  custom_headers: {},
  system_prompt_mode: 'passthrough',
  system_prompt_text: '',
  header_timeout_ms: 180_000,
  stream_idle_timeout_ms: 180_000,
  oauth_timeout_ms: 600_000,
}

export const GOOGLE_AI_PLAN_DEFAULT_MODELS: readonly GoogleAiPlanModelSpec[] = [
  {
    id: 'gemini-helium',
    display_name: 'Gemini Helium',
    context_window: 1_048_576,
    max_tokens: 65_536,
    thinking_levels: ['minimal', 'low', 'medium', 'high', 'xhigh'],
    input_modalities: ['text', 'image'],
  },
  {
    id: 'gemini-4-hydrogen',
    display_name: 'Gemini 4 Hydrogen',
    context_window: 1_048_576,
    max_tokens: 65_536,
    thinking_levels: ['low', 'medium', 'high', 'xhigh'],
    input_modalities: ['text', 'image'],
  },
  {
    id: 'gemini-4-neon',
    display_name: 'Gemini 4 Neon',
    context_window: 1_048_576,
    max_tokens: 65_536,
    thinking_levels: ['low', 'medium', 'high', 'xhigh'],
    input_modalities: ['text', 'image'],
  },
  {
    id: 'gemini-4-carbon',
    display_name: 'Gemini 4 Carbon',
    context_window: 1_048_576,
    max_tokens: 65_536,
    thinking_levels: ['low', 'medium', 'high'],
    input_modalities: ['text', 'image'],
  },
  {
    id: 'gemini-3.5-flash-lite',
    display_name: 'Gemini 3.5 Flash-Lite',
    context_window: 1_048_576,
    max_tokens: 65_536,
    thinking_levels: ['minimal', 'low', 'medium', 'high'],
    input_modalities: ['text', 'image'],
  },
]

const TRANSPORT_LABELS: Record<GoogleAiPlanTransportMode, string> = {
  inherit: '继承全局默认',
  craggemini: '原生 CRAGGemini',
  google_ai_plan: '官方 Google AI Plan',
  auto_fallback: '优先官方（失败自动回退 CRAGGemini）',
}

const DEFAULT_TRANSPORT_OPTIONS: [GoogleAiPlanDefaultTransport, string][] = [
  ['craggemini', '原生 CRAGGemini'],
  ['google_ai_plan', '官方 Google AI Plan'],
  ['auto_fallback', '优先官方自动回退'],
]

const ACCOUNT_TRANSPORT_OPTIONS: [GoogleAiPlanTransportMode, string][] = [
  ['inherit', '继承全局'],
  ['craggemini', '原生 CRAGGemini'],
  ['google_ai_plan', '官方 Google AI Plan'],
  ['auto_fallback', '优先官方自动回退'],
]

const SYSTEM_PROMPT_MODE_OPTIONS: [GoogleAiPlanSystemPromptMode, string][] = [
  ['passthrough', '透传原样'],
  ['prepend', '前置拼接'],
  ['append', '末尾追加'],
  ['override', '完全覆盖'],
]

export function googleAiPlanStatusQueryOptions() {
  return {
    queryKey: GOOGLE_AI_PLAN_STATUS_KEY,
    queryFn: ({ signal }: { signal: AbortSignal }) =>
      api<GoogleAiPlanStatusResponse>(
        '/api/panel/gemini/google-ai-plan/status',
        {
          signal,
        }
      ),
    retry: false,
    staleTime: 10_000,
  }
}

/** Node-only installs (kin-gateway disabled) answer `{ supported: false }`. */
export function isGoogleAiPlanUnsupported(raw: unknown): boolean {
  return (
    !!raw &&
    typeof raw === 'object' &&
    (raw as { supported?: unknown }).supported === false
  )
}

export function formatGoogleAiPlanHeadersJson(
  customHeaders: Record<string, string> | undefined
): string {
  return customHeaders && Object.keys(customHeaders).length > 0
    ? JSON.stringify(customHeaders, null, 2)
    : '{}'
}

export function mergeGoogleAiPlanDraft(
  currentDraft: GoogleAiPlanConfigView,
  prevServer: GoogleAiPlanConfigView,
  nextServer: GoogleAiPlanConfigView,
  acceptServer = false
): GoogleAiPlanConfigView {
  if (acceptServer) return nextServer
  return {
    enabled:
      currentDraft.enabled === prevServer.enabled
        ? nextServer.enabled
        : currentDraft.enabled,
    default_transport:
      currentDraft.default_transport === prevServer.default_transport
        ? nextServer.default_transport
        : currentDraft.default_transport,
    base_url:
      currentDraft.base_url === prevServer.base_url
        ? nextServer.base_url
        : currentDraft.base_url,
    oauth_client_id:
      currentDraft.oauth_client_id === prevServer.oauth_client_id
        ? nextServer.oauth_client_id
        : currentDraft.oauth_client_id,
    oauth_client_secret:
      currentDraft.oauth_client_secret === prevServer.oauth_client_secret
        ? nextServer.oauth_client_secret
        : currentDraft.oauth_client_secret,
    oauth_client_configured: nextServer.oauth_client_configured,
    using_default_oauth_client: nextServer.using_default_oauth_client,
    has_custom_oauth_secret: nextServer.has_custom_oauth_secret,
    user_agent:
      currentDraft.user_agent === prevServer.user_agent
        ? nextServer.user_agent
        : currentDraft.user_agent,
    custom_headers: nextServer.custom_headers,
    system_prompt_mode:
      currentDraft.system_prompt_mode === prevServer.system_prompt_mode
        ? nextServer.system_prompt_mode
        : currentDraft.system_prompt_mode,
    system_prompt_text:
      currentDraft.system_prompt_text === prevServer.system_prompt_text
        ? nextServer.system_prompt_text
        : currentDraft.system_prompt_text,
    header_timeout_ms:
      currentDraft.header_timeout_ms === prevServer.header_timeout_ms
        ? nextServer.header_timeout_ms
        : currentDraft.header_timeout_ms,
    stream_idle_timeout_ms:
      currentDraft.stream_idle_timeout_ms === prevServer.stream_idle_timeout_ms
        ? nextServer.stream_idle_timeout_ms
        : currentDraft.stream_idle_timeout_ms,
    oauth_timeout_ms:
      currentDraft.oauth_timeout_ms === prevServer.oauth_timeout_ms
        ? nextServer.oauth_timeout_ms
        : currentDraft.oauth_timeout_ms,
  }
}

export function isGoogleAiPlanOAuthConfigured(
  config?: GoogleAiPlanConfigView | null
): boolean {
  if (!config) return false
  if (typeof config.oauth_client_configured === 'boolean') {
    return config.oauth_client_configured
  }
  return Boolean(
    config.using_default_oauth_client ||
    (config.oauth_client_id.trim().length > 0 &&
      (config.has_custom_oauth_secret ||
        config.oauth_client_secret.trim().length > 0))
  )
}

export function normalizeGoogleAiPlanStatus(
  raw: unknown
): GoogleAiPlanStatusResponse | null {
  if (!raw || typeof raw !== 'object') return null
  const obj = raw as Partial<GoogleAiPlanStatusResponse>
  if (!obj.config || typeof obj.config !== 'object') return null
  const rawConfig = obj.config as Partial<GoogleAiPlanConfigView>
  const mergedConfig: GoogleAiPlanConfigView = {
    ...DEFAULT_GOOGLE_AI_PLAN_CONFIG,
    ...rawConfig,
  }
  if (typeof rawConfig.oauth_client_configured !== 'boolean') {
    mergedConfig.oauth_client_configured = Boolean(
      mergedConfig.using_default_oauth_client ||
      (mergedConfig.oauth_client_id.trim().length > 0 &&
        (mergedConfig.has_custom_oauth_secret ||
          mergedConfig.oauth_client_secret.trim().length > 0))
    )
  }
  return {
    ok: obj.ok !== false,
    runtime: typeof obj.runtime === 'string' ? obj.runtime : 'rust',
    config: mergedConfig,
    models: Array.isArray(obj.models)
      ? obj.models
      : [...GOOGLE_AI_PLAN_DEFAULT_MODELS],
    ready_account_count:
      typeof obj.ready_account_count === 'number' ? obj.ready_account_count : 0,
    endpoints: {
      base: obj.endpoints?.base || '/v1/google-ai-plan',
      anthropic_messages:
        obj.endpoints?.anthropic_messages || '/v1/google-ai-plan/v1/messages',
      openai_chat:
        obj.endpoints?.openai_chat || '/v1/google-ai-plan/v1/chat/completions',
      openai_responses:
        obj.endpoints?.openai_responses || '/v1/google-ai-plan/v1/responses',
      gemini_v1beta:
        obj.endpoints?.gemini_v1beta ||
        '/v1/google-ai-plan/v1beta/models/{model}:streamGenerateContent',
      interactions:
        obj.endpoints?.interactions ||
        '/v1/google-ai-plan/v1beta/interactions:createPerUserQuota',
      interactions_root:
        obj.endpoints?.interactions_root ||
        '/v1beta/interactions:createPerUserQuota',
      models: obj.endpoints?.models || '/v1/google-ai-plan/v1/models',
    },
    accounts:
      obj.accounts && typeof obj.accounts === 'object' ? obj.accounts : {},
    standalone_environments: Array.isArray(obj.standalone_environments)
      ? obj.standalone_environments
      : [],
  }
}

export function formatTransportLabel(mode: GoogleAiPlanTransportMode): string {
  return TRANSPORT_LABELS[mode] ?? mode
}

export type OAuthPollOutcome =
  | { kind: 'pending' }
  | { kind: 'completed' }
  | { kind: 'failed'; message: string }
  | { kind: 'expired'; message: string }

/**
 * Resolves OAuth loopback polling transitions strictly from the active `session.state`
 * (never from `credential.ready`, which may already be true during re-authentication).
 */
export function resolveOAuthPollOutcome(
  session: Pick<OAuthSessionView, 'state' | 'error'> | null | undefined
): OAuthPollOutcome {
  if (!session || session.state === 'pending') return { kind: 'pending' }
  if (session.state === 'completed') return { kind: 'completed' }
  if (session.state === 'expired') {
    return {
      kind: 'expired',
      message: session.error || 'Google AI Plan 授权会话已超时，请重新发起',
    }
  }
  return {
    kind: 'failed',
    message: session.error || 'Google AI Plan 授权失败，请重试',
  }
}

function errorMessage(err: unknown, fallback: string): string {
  if (isApiError(err)) return err.message || fallback
  if (err instanceof Error && err.message) return err.message
  return fallback
}

function CopyableEndpoint({ label, value }: { label: string; value: string }) {
  const [copied, setCopied] = useState(false)
  const fullValue =
    typeof window !== 'undefined' && value.startsWith('/')
      ? `${window.location.origin}${value}`
      : value
  const handleCopy = async () => {
    const ok = await copyText(fullValue)
    if (ok) {
      setCopied(true)
      toast.success(`已复制 ${label}`)
      setTimeout(() => setCopied(false), 1500)
    } else {
      toast.error('复制失败')
    }
  }
  return (
    <div className='flex items-center justify-between gap-2 rounded-md border bg-muted/30 px-2.5 py-1.5 text-xs'>
      <div className='min-w-0 flex-1'>
        <span className='mr-2 font-medium text-muted-foreground'>{label}</span>
        <code className='font-mono text-[11px] break-all text-foreground'>
          {fullValue}
        </code>
      </div>
      <Button
        type='button'
        variant='ghost'
        size='sm'
        className='h-6 px-2 text-xs'
        onClick={handleCopy}
        aria-label={`复制 ${label}`}
      >
        {copied ? (
          <Check className='size-3.5' />
        ) : (
          <Copy className='size-3.5' />
        )}
      </Button>
    </div>
  )
}

type UnbindRequest = {
  envId: string
  perform: () => Promise<boolean>
}

type ConfirmTarget =
  | { kind: 'delete_standalone'; id: string }
  | ({ kind: 'unbind_oauth' } & UnbindRequest)

const unbindConfirmTitle = (envId: string) =>
  `解绑 Google AI Plan OAuth（${envId}）`

const unbindConfirmDesc = (envId: string) =>
  `清除 ${envId} 本地 OAuth 凭证与 DPoP 密钥；解绑后官方转发不可用，需重新授权。`

const GAP_TIMEOUT_FIELDS = [
  [
    'header_timeout_ms',
    'gap-hdr-timeout',
    '首响应头超时 (ms)',
    '未单独设置时跟随 Gemini「首字节超时」（默认 180s）',
    5000,
    600000,
    180_000,
  ],
  [
    'stream_idle_timeout_ms',
    'gap-idle-timeout',
    '流式空闲超时 (ms)',
    null,
    10000,
    3600000,
    180_000,
  ],
  [
    'oauth_timeout_ms',
    'gap-oauth-timeout',
    'OAuth 回调超时 (ms)',
    null,
    30000,
    900000,
    600_000,
  ],
] as const

/**
 * Per-account Google AI Plan transport selector + OAuth PKCE/DPoP binding + proxy probe + test chat.
 * Works identically for BOTH shared CRAGGemini accounts and standalone Google AI Plan accounts.
 */
type GoogleAiPlanAccountCardProps = {
  envId: string
  beginWrite?: BeginGeminiWrite
  standalone?: boolean
  title?: string
  onDeleteStandalone?: (id: string) => void
  onRequestUnbind?: (request: UnbindRequest) => void
  onRegularReauth?: () => void
}

export function GoogleAiPlanAccountCard(props: GoogleAiPlanAccountCardProps) {
  const statusQuery = useQuery(googleAiPlanStatusQueryOptions())
  if (isGoogleAiPlanUnsupported(statusQuery.data)) return null
  return <GoogleAiPlanAccountCardBody {...props} />
}

function GoogleAiPlanAccountCardBody({
  envId,
  beginWrite,
  standalone = false,
  title,
  onDeleteStandalone,
  onRequestUnbind,
  onRegularReauth,
}: GoogleAiPlanAccountCardProps) {
  const queryClient = useQueryClient()
  const statusQuery = useQuery(googleAiPlanStatusQueryOptions())
  const status = normalizeGoogleAiPlanStatus(statusQuery.data)
  const oauthClientMissing = status
    ? !isGoogleAiPlanOAuthConfigured(status.config)
    : false
  const summary = status?.accounts[envId]
  const credential: GoogleAiPlanCredentialStatus = summary?.credential ?? {
    bound: false,
    ready: false,
    reauth_required: false,
    has_dpop_key: false,
  }
  const currentMode: GoogleAiPlanTransportMode =
    summary?.transport_mode ?? (standalone ? 'google_ai_plan' : 'inherit')
  const effectiveTransport: GoogleAiPlanDefaultTransport =
    summary?.effective_transport ??
    (standalone ? 'google_ai_plan' : 'craggemini')

  const [session, setSession] = useState<OAuthSessionView | null>(null)
  const [callbackUrl, setCallbackUrl] = useState('')
  const [testModel, setTestModel] = useState('gemini-4-hydrogen')
  const [testPrompt, setTestPrompt] = useState('Reply with a single word: OK')
  const [testResult, setTestResult] = useState<TestChatResponse | null>(null)
  const [probeResult, setProbeResult] = useState<ProbeResponse | null>(null)
  const [busyAction, setBusyAction] = useState<string | null>(null)
  const [standaloneUnbindConfirm, setStandaloneUnbindConfirm] = useState(false)

  const refreshStatus = useCallback(() => {
    void queryClient.invalidateQueries({ queryKey: GOOGLE_AI_PLAN_STATUS_KEY })
  }, [queryClient])

  const sessionId = session?.session_id
  const sessionState = session?.state

  // Poll loopback OAuth session while pending.
  useEffect(() => {
    if (!sessionId || sessionState !== 'pending') return
    let cancelled = false
    const timer = setInterval(() => {
      void api<{
        ok: boolean
        session: OAuthSessionView | null
        credential: GoogleAiPlanCredentialStatus
      }>(
        `/api/panel/gemini/google-ai-plan/environments/${encodeURIComponent(envId)}/oauth/status`
      )
        .then((res) => {
          if (cancelled) return
          if (res.session) setSession(res.session)
          const outcome = resolveOAuthPollOutcome(res.session)
          if (outcome.kind === 'completed') {
            toast.success('Google AI Plan 授权已完成')
            refreshStatus()
          } else if (outcome.kind === 'failed' || outcome.kind === 'expired') {
            toast.error(outcome.message)
          }
        })
        .catch(() => {})
    }, 2500)
    return () => {
      cancelled = true
      clearInterval(timer)
    }
  }, [sessionId, sessionState, envId, refreshStatus])

  const setTransport = async (mode: GoogleAiPlanTransportMode) => {
    const finish = beginWrite?.('切换官方转发链路')
    setBusyAction('transport')
    try {
      await api(
        `/api/panel/gemini/google-ai-plan/environments/${encodeURIComponent(envId)}/transport`,
        {
          method: 'PATCH',
          body: JSON.stringify({ transport_mode: mode }),
        }
      )
      finish?.('success')
      toast.success(`已切换请求链路：${formatTransportLabel(mode)}`)
      refreshStatus()
    } catch (err) {
      finish?.('error')
      toast.error(errorMessage(err, '切换请求链路失败'))
    } finally {
      setBusyAction(null)
    }
  }

  const startOAuth = async () => {
    if (oauthClientMissing) {
      toast.info(
        'Google AI Plan OAuth 未配置（仅用于独立 Google AI Plan 模式，不影响常规 Antigravity / CRAGGemini 授权）'
      )
      return
    }
    const finish = beginWrite?.('生成官方 OAuth 授权链接')
    setBusyAction('oauth_start')
    setTestResult(null)
    try {
      const res = await api<{ ok: boolean; session: OAuthSessionView }>(
        `/api/panel/gemini/google-ai-plan/environments/${encodeURIComponent(envId)}/oauth/start`,
        { method: 'POST', body: JSON.stringify({}) }
      )
      finish?.(res.ok === false ? 'error' : 'success')
      setSession(res.session)
      setCallbackUrl('')
      toast.success('已生成官方 OAuth + PKCE + DPoP 授权链接')
    } catch (err) {
      finish?.('error')
      toast.error(errorMessage(err, '启动 Google AI Plan 授权失败'))
    } finally {
      setBusyAction(null)
    }
  }

  const completeOAuth = async () => {
    const trimmed = callbackUrl.trim()
    if (!trimmed) {
      toast.error('请粘贴浏览器跳转后的完整回调 URL')
      return
    }
    setBusyAction('oauth_complete')
    const finish = beginWrite?.('完成官方 OAuth 授权')
    try {
      const res = await api<{
        ok: boolean
        session: OAuthSessionView
        credential: GoogleAiPlanCredentialStatus
      }>(
        `/api/panel/gemini/google-ai-plan/environments/${encodeURIComponent(envId)}/oauth/complete`,
        {
          method: 'POST',
          body: JSON.stringify({
            callback_url: trimmed,
            ...(session?.session_id ? { session_id: session.session_id } : {}),
          }),
        }
      )
      finish?.(res.ok === false ? 'error' : 'success')
      setSession(res.session)
      setCallbackUrl('')
      toast.success(
        `已完成 Google AI Plan 授权${res.credential?.email ? ` (${res.credential.email})` : ''}`
      )
      refreshStatus()
    } catch (err) {
      finish?.('error')
      toast.error(errorMessage(err, '完成授权失败'))
    } finally {
      setBusyAction(null)
    }
  }

  const refreshToken = async () => {
    if (oauthClientMissing) {
      toast.info(
        'Google AI Plan OAuth 未配置，请先在「设置 → Gemini → 官方转发链路」配置 OAuth Client ID 与 Secret'
      )
      return
    }
    const finish = beginWrite?.('刷新官方访问令牌')
    setBusyAction('oauth_refresh')
    try {
      await api(
        `/api/panel/gemini/google-ai-plan/environments/${encodeURIComponent(envId)}/oauth/refresh`,
        { method: 'POST', body: JSON.stringify({}) }
      )
      finish?.('success')
      toast.success('已通过 ES256 DPoP 刷新访问令牌')
      refreshStatus()
    } catch (err) {
      finish?.('error')
      toast.error(errorMessage(err, '刷新令牌失败'))
    } finally {
      setBusyAction(null)
    }
  }

  const unbindOAuth = async (): Promise<boolean> => {
    const finish = beginWrite?.('解绑官方 OAuth')
    setBusyAction('oauth_unbind')
    try {
      await api(
        `/api/panel/gemini/google-ai-plan/environments/${encodeURIComponent(envId)}/oauth`,
        { method: 'DELETE' }
      )
      finish?.('success')
      setSession(null)
      setTestResult(null)
      setStandaloneUnbindConfirm(false)
      toast.success('已解绑 Google AI Plan 凭证')
      refreshStatus()
      return true
    } catch (err) {
      finish?.('error')
      toast.error(errorMessage(err, '解绑失败'))
      return false
    } finally {
      setBusyAction(null)
    }
  }

  const requestUnbind = () => {
    if (onRequestUnbind) {
      onRequestUnbind({ envId, perform: unbindOAuth })
      return
    }
    setStandaloneUnbindConfirm(true)
  }

  const runProbe = async () => {
    const finish = beginWrite?.('探测官方代理')
    setBusyAction('probe')
    try {
      const res = await api<ProbeResponse>(
        `/api/panel/gemini/google-ai-plan/environments/${encodeURIComponent(envId)}/probe`,
        { method: 'POST', body: JSON.stringify({}) }
      )
      finish?.(res.ok ? 'success' : 'error')
      setProbeResult(res)
      if (res.ok) {
        toast.success(`代理探测连通（${res.latency_ms}ms）`)
      } else {
        toast.error(res.error || '代理探测失败')
      }
    } catch (err) {
      finish?.('error')
      const msg = errorMessage(err, '代理探测失败')
      setProbeResult({
        ok: false,
        env_id: envId,
        latency_ms: 0,
        status: isApiError(err) ? err.status || null : null,
        error: msg,
      })
      toast.error(msg)
    } finally {
      setBusyAction(null)
    }
  }

  const runTestChat = async () => {
    const finish = beginWrite?.('测试官方链路')
    setBusyAction('test_chat')
    setTestResult(null)
    try {
      const res = await api<TestChatResponse>(
        `/api/panel/gemini/google-ai-plan/environments/${encodeURIComponent(envId)}/test-chat`,
        {
          method: 'POST',
          body: JSON.stringify({
            model: testModel,
            prompt: testPrompt.trim() || 'Reply with a single word: OK',
          }),
        }
      )
      finish?.(res.ok ? 'success' : 'error')
      setTestResult(res)
      if (res.ok) toast.success(`官方链路测试成功（${res.latency_ms}ms）`)
      else toast.error(res.error || '测试失败')
    } catch (err) {
      finish?.('error')
      const msg = errorMessage(err, '官方链路测试失败')
      setTestResult({
        ok: false,
        env_id: envId,
        model: testModel,
        transport: 'google_ai_plan',
        latency_ms: 0,
        status: isApiError(err) ? err.status || null : null,
        error: msg,
      })
      toast.error(msg)
    } finally {
      setBusyAction(null)
    }
  }

  const models = status?.models ?? GOOGLE_AI_PLAN_DEFAULT_MODELS

  return (
    <div className='space-y-3 rounded-lg border bg-card p-4'>
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <div className='flex flex-wrap items-center gap-2'>
          <ShieldCheck className='size-4 text-primary' />
          <span className='text-sm font-medium'>
            {title || '官方 Google AI Plan 转发链路（pi 协议 · Rust）'}
          </span>
          {standalone ? (
            <Badge variant='secondary'>独立接入账号</Badge>
          ) : (
            <Badge variant='outline'>与 CRAGGemini 共用账号</Badge>
          )}
          {credential.ready ? (
            <Badge variant='default'>
              已就绪{credential.email ? ` · ${credential.email}` : ''}
            </Badge>
          ) : credential.reauth_required ? (
            <Badge variant='destructive'>需重新授权</Badge>
          ) : oauthClientMissing ? (
            <Badge variant='outline'>未配置 OAuth 客户端</Badge>
          ) : (
            <Badge variant='outline'>未绑定官方 OAuth</Badge>
          )}
        </div>
        {standalone && onDeleteStandalone ? (
          <Button
            type='button'
            variant='destructive-outline'
            size='sm'
            className='h-7 text-xs'
            onClick={() => onDeleteStandalone(envId)}
            disabled={busyAction !== null}
          >
            <Trash2 className='mr-1 size-3.5' aria-hidden />
            删除账号
          </Button>
        ) : null}
      </div>

      {/* Per-account transport mode switcher */}
      {!standalone ? (
        <div className='space-y-1.5'>
          <div className='flex flex-wrap items-center justify-between gap-2 text-xs'>
            <Label className='text-xs font-medium'>
              本账号请求链路（生效：{effectiveTransport}）
            </Label>
            <span className='text-muted-foreground'>
              独立接入点 /v1/google-ai-plan/* 始终走官方链路
            </span>
          </div>
          <ChipGroup
            label='本账号请求链路'
            value={currentMode}
            options={ACCOUNT_TRANSPORT_OPTIONS}
            disabled={busyAction !== null}
            onChange={(val) => {
              void setTransport(val)
            }}
          />
        </div>
      ) : null}

      {credential.last_error ? (
        <p className='rounded-md border border-destructive/30 bg-destructive/5 px-2.5 py-1.5 text-xs text-destructive'>
          最近错误：{credential.last_error}
        </p>
      ) : null}

      {oauthClientMissing ? (
        <div
          role='status'
          data-google-ai-plan-oauth-unconfigured=''
          className='flex flex-wrap items-center justify-between gap-2 rounded-md border border-amber-500/35 bg-amber-500/5 px-2.5 py-2 text-xs text-amber-800 dark:text-amber-200'
        >
          <p className='min-w-0 flex-1 leading-relaxed'>
            Google AI Plan OAuth 未配置（仅用于独立 Google AI Plan
            模式，不影响常规 Antigravity / craggemini 授权）。
            {standalone
              ? '请先在上方填写并保存 OAuth Client ID / Client Secret，或通过环境变量 VM2API_GOOGLE_AI_PLAN_OAUTH_CLIENT_ID / VM2API_GOOGLE_AI_PLAN_OAUTH_CLIENT_SECRET 注入后再授权。'
              : '常规 Antigravity / craggemini 账号请使用页面顶部或「账号与授权」中的「重新授权」入口；如需启用官方 Google AI Plan 模式，请先在「设置 → Gemini → 官方转发链路」或通过 VM2API_GOOGLE_AI_PLAN_OAUTH_CLIENT_ID / VM2API_GOOGLE_AI_PLAN_OAUTH_CLIENT_SECRET 配置。'}
          </p>
          {!standalone && onRegularReauth ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='h-7 shrink-0 text-xs'
              onClick={onRegularReauth}
            >
              前往常规重新授权
            </Button>
          ) : null}
        </div>
      ) : null}

      {/* OAuth Actions */}
      <div className='flex flex-wrap gap-2'>
        <Button
          type='button'
          size='sm'
          variant={
            credential.ready || oauthClientMissing ? 'outline' : 'default'
          }
          onClick={startOAuth}
          disabled={busyAction !== null || oauthClientMissing}
          title={
            oauthClientMissing
              ? 'Google AI Plan OAuth 未配置（仅用于独立 Google AI Plan 模式，不影响常规 Antigravity / craggemini 授权）'
              : undefined
          }
        >
          <KeyRound className='mr-1.5 size-3.5' />
          {credential.bound
            ? '重新进行官方 OAuth 授权'
            : '开始 Google AI Plan 授权'}
        </Button>
        {credential.bound ? (
          <>
            <Button
              type='button'
              size='sm'
              variant='outline'
              onClick={refreshToken}
              disabled={busyAction !== null || oauthClientMissing}
              title={
                oauthClientMissing
                  ? '需先配置 Google AI Plan OAuth Client ID 与 Secret 才可刷新官方令牌'
                  : undefined
              }
            >
              <RefreshCw
                aria-hidden
                className={cn(
                  'mr-1.5 size-3.5',
                  busyAction === 'oauth_refresh' && 'motion-safe:animate-spin'
                )}
              />
              刷新 Token
            </Button>
            <Button
              type='button'
              size='sm'
              variant='outline'
              onClick={runProbe}
              disabled={busyAction !== null}
            >
              <Wifi className='mr-1.5 size-3.5' aria-hidden />
              探测代理
            </Button>
            <Button
              type='button'
              size='sm'
              variant='destructive-outline'
              onClick={requestUnbind}
              disabled={busyAction !== null}
            >
              <Unlink className='mr-1.5 size-3.5' aria-hidden />
              解绑 OAuth
            </Button>
          </>
        ) : null}
      </div>

      {/* Active OAuth Session Box (Loopback + Remote Pasted URL) */}
      {session && session.state === 'pending' ? (
        <div className='space-y-2.5 rounded-md border bg-muted/30 p-3 text-xs'>
          <div className='flex flex-wrap items-center justify-between gap-2'>
            <span className='font-medium'>
              等待 Google 授权完成（支持本机自动回跳或远程粘贴回调 URL）
            </span>
            <div className='flex items-center gap-1.5'>
              <Button
                type='button'
                size='sm'
                variant='outline'
                className='h-7 text-xs'
                onClick={() =>
                  void copyText(session.auth_url).then((ok) =>
                    ok
                      ? toast.success('已复制授权链接')
                      : toast.error('复制失败')
                  )
                }
              >
                <Copy className='mr-1 size-3' aria-hidden />
                复制链接
              </Button>
              <a
                href={session.auth_url}
                target='_blank'
                rel='noopener noreferrer'
                className='inline-flex h-7 items-center gap-1 rounded-md bg-primary px-2.5 text-xs font-medium text-primary-foreground hover:bg-primary/90'
              >
                打开 Google 登录
                <ExternalLink className='size-3' aria-hidden />
                <span className='sr-only'>（在新标签页打开）</span>
              </a>
            </div>
          </div>
          <p className='text-[11px] text-muted-foreground'>
            如果浏览器运行在另一台机器上，登录同意后将地址栏跳转到{' '}
            <code className='font-mono'>
              {session.redirect_uri}?state=...&code=...
            </code>{' '}
            的完整 URL 粘贴到下方：
          </p>
          <div className='flex gap-2'>
            <Input
              aria-label='OAuth 回调 URL'
              value={callbackUrl}
              onChange={(e) => setCallbackUrl(e.target.value)}
              placeholder={`${session.redirect_uri}?state=...&code=...`}
              className='h-8 font-mono text-xs'
            />
            <Button
              type='button'
              size='sm'
              className='h-8 shrink-0'
              onClick={completeOAuth}
              disabled={busyAction !== null}
            >
              提交回调 URL
            </Button>
          </div>
        </div>
      ) : session &&
        (session.state === 'failed' || session.state === 'expired') ? (
        <p className='rounded-md border border-destructive/30 bg-destructive/5 px-2.5 py-1.5 text-xs text-destructive'>
          {session.state === 'expired'
            ? session.error || 'Google AI Plan 授权会话已超时，请重新点击授权'
            : `授权失败：${session.error || '未知错误'}`}
        </p>
      ) : null}

      {probeResult ? (
        <p
          className={cn(
            'rounded-md border px-2.5 py-1.5 text-xs',
            probeResult.ok
              ? 'border-emerald-500/30 bg-emerald-500/5 text-emerald-700 dark:text-emerald-300'
              : 'border-destructive/30 bg-destructive/5 text-destructive'
          )}
        >
          探测结果：
          {probeResult.ok
            ? `连通 (${probeResult.latency_ms}ms, HTTP ${probeResult.status ?? '-'})`
            : probeResult.error}
          {probeResult.proxy_configured ? ' · 已走账号绑定代理' : ' · 直连'}
        </p>
      ) : null}

      {/* Inline Test Chat when OAuth credential is ready */}
      {credential.ready ? (
        <div className='space-y-2 rounded-md border bg-muted/20 p-3'>
          <div className='flex flex-wrap items-center gap-2'>
            <Label className='text-xs font-medium'>官方链路快速测试</Label>
            <select
              aria-label='测试模型'
              value={testModel}
              onChange={(e) => setTestModel(e.target.value)}
              className='h-7 rounded-md border bg-background px-2 text-xs'
            >
              {models.map((m) => (
                <option key={m.id} value={m.id}>
                  {m.id}
                </option>
              ))}
            </select>
            <Input
              aria-label='测试提示词'
              value={testPrompt}
              onChange={(e) => setTestPrompt(e.target.value)}
              placeholder='测试提示词'
              className='h-7 min-w-44 flex-1 text-xs'
            />
            <Button
              type='button'
              size='sm'
              className='h-7 text-xs'
              onClick={runTestChat}
              disabled={busyAction !== null}
            >
              <Send className='mr-1 size-3' />
              发送测试
            </Button>
          </div>
          {testResult ? (
            <div
              className={cn(
                'rounded-md border p-2 text-xs',
                testResult.ok
                  ? 'border-emerald-500/30 bg-emerald-500/5'
                  : 'border-destructive/30 bg-destructive/5 text-destructive'
              )}
            >
              {testResult.ok ? (
                <div className='space-y-1'>
                  <div className='font-medium text-emerald-700 dark:text-emerald-300'>
                    通过 · {testResult.model} · {testResult.latency_ms}ms
                  </div>
                  {testResult.text ? (
                    <pre className='font-mono text-[11px] whitespace-pre-wrap'>
                      {testResult.text}
                    </pre>
                  ) : null}
                </div>
              ) : (
                <div>
                  失败{testResult.status ? ` (HTTP ${testResult.status})` : ''}
                  ：{testResult.error}
                </div>
              )}
            </div>
          ) : null}
        </div>
      ) : null}
      {!onRequestUnbind ? (
        <ConfirmDialog
          open={standaloneUnbindConfirm}
          onOpenChange={(open) => {
            if (!open && busyAction !== 'oauth_unbind') {
              setStandaloneUnbindConfirm(false)
            }
          }}
          title={unbindConfirmTitle(envId)}
          desc={unbindConfirmDesc(envId)}
          confirmText='确认解绑 OAuth'
          cancelBtnText='取消'
          destructive
          isLoading={busyAction === 'oauth_unbind'}
          handleConfirm={() => void unbindOAuth()}
        />
      ) : null}
    </div>
  )
}

const GOOGLE_AI_PLAN_SECTION_TITLE = '官方转发链路（Google AI Plan / pi 协议）'
const GOOGLE_AI_PLAN_SECTION_DESC =
  '纯 Rust 网关实现 Google Interactions API (:createPerUserQuota) 与 PKCE + ES256 DPoP 授权，可作为独立接入点使用，也支持每个 Gemini 账号独立选择官方转发或原生 CRAGGemini。'

function StaticSkeleton({
  className,
  ...props
}: React.ComponentProps<typeof Skeleton>) {
  return <Skeleton className={cn('animate-none', className)} {...props} />
}

function GoogleAiPlanLoadingSkeleton() {
  return (
    <div
      id='gemini-google-ai-plan'
      role='status'
      aria-busy='true'
      aria-label='正在加载官方转发链路配置'
    >
      <PaneSection
        icon={Link2}
        title={GOOGLE_AI_PLAN_SECTION_TITLE}
        desc={GOOGLE_AI_PLAN_SECTION_DESC}
        aside={
          <div className='flex items-center gap-1.5'>
            <Badge variant='secondary'>Rust Native</Badge>
            <StaticSkeleton className='h-5 w-16 rounded-full' />
          </div>
        }
      >
        <div className='space-y-4'>
          <div className='space-y-2 rounded-lg border bg-background/60 p-3'>
            <div className='flex flex-wrap items-center justify-between gap-2'>
              <StaticSkeleton className='h-4 w-72 max-w-full' />
              <StaticSkeleton className='h-4 w-56 max-w-full' />
            </div>
            <div className='grid gap-1.5'>
              {Array.from({ length: 6 }).map((_, index) => (
                <div
                  key={`gap-endpoint-skeleton-${index}`}
                  className='flex items-center justify-between gap-2 rounded-md border bg-muted/30 px-2.5 py-1.5'
                >
                  <StaticSkeleton className='h-4 w-64 max-w-full' />
                  <StaticSkeleton className='h-6 w-12 shrink-0' />
                </div>
              ))}
            </div>
          </div>

          <div className='flex flex-wrap items-center justify-between gap-x-6 gap-y-2 py-3'>
            <div className='min-w-32 flex-1 space-y-1.5'>
              <StaticSkeleton className='h-4 w-28' />
              <StaticSkeleton className='h-4 w-96 max-w-full' />
            </div>
            <StaticSkeleton className='ms-auto h-5 w-9 shrink-0 rounded-full' />
          </div>

          <div className='flex flex-wrap items-center justify-between gap-x-6 gap-y-2 py-3'>
            <div className='min-w-32 flex-1 space-y-1.5'>
              <StaticSkeleton className='h-4 w-28' />
              <StaticSkeleton className='h-4 w-72 max-w-full' />
            </div>
            <div className='ms-auto flex flex-wrap gap-1.5'>
              <StaticSkeleton className='h-7 w-24' />
              <StaticSkeleton className='h-7 w-24' />
              <StaticSkeleton className='h-7 w-24' />
            </div>
          </div>

          <div className='grid gap-3 md:grid-cols-2'>
            {Array.from({ length: 4 }).map((_, index) => (
              <div key={`gap-field-skeleton-${index}`} className='space-y-1.5'>
                <StaticSkeleton className='h-4 w-44 max-w-full' />
                <StaticSkeleton className='h-8 w-full' />
              </div>
            ))}
          </div>

          <div className='space-y-2'>
            <StaticSkeleton className='h-4 w-36' />
            <div className='flex flex-wrap gap-1.5'>
              <StaticSkeleton className='h-7 w-20' />
              <StaticSkeleton className='h-7 w-20' />
              <StaticSkeleton className='h-7 w-20' />
              <StaticSkeleton className='h-7 w-20' />
            </div>
          </div>

          <div className='space-y-1.5'>
            <StaticSkeleton className='h-4 w-64 max-w-full' />
            <StaticSkeleton className='h-16 w-full' />
          </div>

          <div className='grid gap-3 md:grid-cols-3'>
            <div className='space-y-1'>
              <StaticSkeleton className='h-4 w-28' />
              <StaticSkeleton className='h-3.5 w-48 max-w-full' />
              <StaticSkeleton className='h-8 w-full' />
            </div>
            <div className='space-y-1'>
              <StaticSkeleton className='h-4 w-28' />
              <StaticSkeleton className='h-8 w-full' />
            </div>
            <div className='space-y-1'>
              <StaticSkeleton className='h-4 w-28' />
              <StaticSkeleton className='h-8 w-full' />
            </div>
          </div>

          <div className='flex justify-end'>
            <StaticSkeleton className='h-8 w-32' />
          </div>

          <div className='space-y-3 border-t pt-4'>
            <div className='space-y-1.5'>
              <StaticSkeleton className='h-5 w-72 max-w-full' />
              <StaticSkeleton className='h-4 w-96 max-w-full' />
              <StaticSkeleton className='h-14 w-full rounded-md' />
            </div>
            <div className='flex flex-wrap gap-2'>
              <StaticSkeleton className='h-8 min-w-44 flex-1' />
              <StaticSkeleton className='h-8 min-w-60 flex-1' />
              <StaticSkeleton className='h-8 w-28' />
            </div>
          </div>
        </div>
      </PaneSection>
    </div>
  )
}

/**
 * Settings pane section for Google AI Plan (`pi` protocol / Rust Interactions gateway):
 * - Displays standalone access point endpoints
 * - Configures global forwarding, UA, custom headers, OAuth client, system prompt rewrites, timeouts
 * - Manages standalone Google AI Plan accounts (usable with zero CRAGGemini host dependency)
 */
export function GoogleAiPlanConfigSection() {
  const statusQuery = useQuery(googleAiPlanStatusQueryOptions())
  const hasCachedStatus = statusQuery.data !== undefined
  if (statusQuery.isLoading && !hasCachedStatus) {
    return <GoogleAiPlanLoadingSkeleton />
  }
  if (statusQuery.isError && !hasCachedStatus) {
    return (
      <div id='gemini-google-ai-plan'>
        <PaneSection
          icon={Link2}
          title={GOOGLE_AI_PLAN_SECTION_TITLE}
          desc={GOOGLE_AI_PLAN_SECTION_DESC}
        >
          <Alert variant='destructive'>
            <AlertTitle>无法读取官方转发链路状态</AlertTitle>
            <AlertDescription className='flex flex-wrap items-center justify-between gap-2'>
              <span>
                {errorMessage(statusQuery.error, '请检查控制面状态后重试')}
              </span>
              <Button
                type='button'
                size='sm'
                variant='outline'
                onClick={() => void statusQuery.refetch()}
              >
                重试
              </Button>
            </AlertDescription>
          </Alert>
        </PaneSection>
      </div>
    )
  }
  if (isGoogleAiPlanUnsupported(statusQuery.data)) return null
  return (
    <GoogleAiPlanConfigSectionBody
      data={statusQuery.data}
      dataUpdatedAt={statusQuery.dataUpdatedAt}
      refreshError={statusQuery.isError ? statusQuery.error : null}
      isRefreshing={statusQuery.isFetching}
      onRetry={() => void statusQuery.refetch()}
    />
  )
}

function GoogleAiPlanConfigSectionBody({
  data,
  dataUpdatedAt,
  refreshError,
  isRefreshing,
  onRetry,
}: {
  data: unknown
  dataUpdatedAt: number
  refreshError?: unknown
  isRefreshing?: boolean
  onRetry?: () => void
}) {
  const queryClient = useQueryClient()
  const status = normalizeGoogleAiPlanStatus(data)
  const serverCfg = status?.config ?? DEFAULT_GOOGLE_AI_PLAN_CONFIG
  const initialHeadersJson = formatGoogleAiPlanHeadersJson(
    serverCfg.custom_headers
  )

  const [draft, setDraft] = useState<GoogleAiPlanConfigView>(serverCfg)
  const [headersJson, setHeadersJson] = useState(initialHeadersJson)
  const [headersError, setHeadersError] = useState<string | null>(null)
  const [newEnvName, setNewEnvName] = useState('')
  const [newEnvProxyUrl, setNewEnvProxyUrl] = useState('')
  const [creatingEnv, setCreatingEnv] = useState(false)
  const prevServerCfgRef = useRef<GoogleAiPlanConfigView>(serverCfg)
  const prevHeadersJsonRef = useRef<string>(initialHeadersJson)
  const headersJsonRef = useRef<string>(initialHeadersJson)
  const pendingSubmitSnapshotRef = useRef<{
    draft: GoogleAiPlanConfigView
    headersJson: string
  } | null>(null)
  const [confirmTarget, setConfirmTarget] = useState<ConfirmTarget | null>(null)
  const [unbindPending, setUnbindPending] = useState(false)
  const [deleteInput, setDeleteInput] = useState('')
  const deleteInputId = useId()
  const deleteInputRef = useRef<HTMLInputElement | null>(null)

  useEffect(() => {
    const nextStatus = normalizeGoogleAiPlanStatus(data)
    if (!nextStatus) return
    const nextCfg = nextStatus.config
    const nextHeadersJson = formatGoogleAiPlanHeadersJson(
      nextCfg.custom_headers
    )
    const pendingSnapshot = pendingSubmitSnapshotRef.current
    pendingSubmitSnapshotRef.current = null
    const prevCfg = pendingSnapshot?.draft ?? prevServerCfgRef.current
    const prevHeaders =
      pendingSnapshot?.headersJson ?? prevHeadersJsonRef.current

    setDraft((current) => mergeGoogleAiPlanDraft(current, prevCfg, nextCfg))
    if (headersJsonRef.current === prevHeaders) {
      headersJsonRef.current = nextHeadersJson
      setHeadersJson(nextHeadersJson)
      setHeadersError(null)
    }
    prevServerCfgRef.current = nextCfg
    prevHeadersJsonRef.current = nextHeadersJson
  }, [data, dataUpdatedAt])

  const saveMutation = useMutation({
    mutationFn: async ({
      payload,
    }: {
      payload: Record<string, unknown>
      snapshot: { draft: GoogleAiPlanConfigView; headersJson: string }
    }) =>
      api<{ ok: boolean; config: GoogleAiPlanConfigView }>(
        '/api/panel/gemini/google-ai-plan/config',
        {
          method: 'PUT',
          body: JSON.stringify(payload),
        }
      ),
    onSuccess: (res, { snapshot }) => {
      toast.success('Google AI Plan 官方转发配置已保存（Rust 网关实时生效）')
      if (res?.config) {
        const mergedCfg = { ...DEFAULT_GOOGLE_AI_PLAN_CONFIG, ...res.config }
        const mergedHeadersJson = formatGoogleAiPlanHeadersJson(
          mergedCfg.custom_headers
        )
        pendingSubmitSnapshotRef.current = null
        prevServerCfgRef.current = mergedCfg
        prevHeadersJsonRef.current = mergedHeadersJson
        setDraft((current) =>
          mergeGoogleAiPlanDraft(current, snapshot.draft, mergedCfg)
        )
        if (headersJsonRef.current === snapshot.headersJson) {
          headersJsonRef.current = mergedHeadersJson
          setHeadersJson(mergedHeadersJson)
          setHeadersError(null)
        }
      } else {
        pendingSubmitSnapshotRef.current = snapshot
      }
      void queryClient.invalidateQueries({
        queryKey: GOOGLE_AI_PLAN_STATUS_KEY,
      })
    },
    onError: (err) => {
      toast.error(errorMessage(err, '保存 Google AI Plan 配置失败'))
    },
  })

  const handleSave = () => {
    flushStepperCommits()
    let parsedHeaders: Record<string, string> = {}
    try {
      const trimmed = headersJson.trim()
      if (trimmed) {
        const parsed = JSON.parse(trimmed)
        if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
          setHeadersError(
            'custom_headers 必须是 JSON 对象，例如 {"X-App": "demo"}'
          )
          return
        }
        parsedHeaders = parsed as Record<string, string>
      }
      setHeadersError(null)
    } catch {
      setHeadersError('custom_headers 不是合法的 JSON')
      return
    }

    const confirmedServerCfg =
      pendingSubmitSnapshotRef.current?.draft ?? prevServerCfgRef.current
    saveMutation.mutate({
      payload: {
        enabled: draft.enabled,
        default_transport: draft.default_transport,
        base_url: draft.base_url.trim(),
        oauth_client_id: draft.oauth_client_id.trim(),
        oauth_client_secret: draft.oauth_client_secret.trim(),
        user_agent: draft.user_agent.trim(),
        custom_headers: parsedHeaders,
        system_prompt_mode: draft.system_prompt_mode,
        system_prompt_text: draft.system_prompt_text,
        // Unchanged = keep following Gemini 首字节超时 (gemini.pool.first_byte_timeout_ms).
        ...(Number(draft.header_timeout_ms) !==
        confirmedServerCfg.header_timeout_ms
          ? { header_timeout_ms: Number(draft.header_timeout_ms) || 180_000 }
          : {}),
        stream_idle_timeout_ms: Number(draft.stream_idle_timeout_ms) || 180_000,
        oauth_timeout_ms: Number(draft.oauth_timeout_ms) || 600_000,
      },
      snapshot: { draft: { ...draft }, headersJson },
    })
  }

  const handleCreateStandalone = async () => {
    setCreatingEnv(true)
    try {
      await api('/api/panel/gemini/google-ai-plan/environments', {
        method: 'POST',
        body: JSON.stringify({
          name: newEnvName.trim() || undefined,
          proxy_url: newEnvProxyUrl.trim() || undefined,
        }),
      })
      setNewEnvName('')
      setNewEnvProxyUrl('')
      toast.success('已创建独立 Google AI Plan 账号，请点击授权完成登录')
      void queryClient.invalidateQueries({
        queryKey: GOOGLE_AI_PLAN_STATUS_KEY,
      })
    } catch (err) {
      toast.error(errorMessage(err, '创建独立账号失败'))
    } finally {
      setCreatingEnv(false)
    }
  }

  const deleteStandaloneMutation = useMutation({
    mutationFn: (id: string) =>
      api(
        `/api/panel/gemini/google-ai-plan/environments/${encodeURIComponent(id)}`,
        { method: 'DELETE' }
      ),
    onSuccess: (_data, id) => {
      toast.success(`已删除独立账号 ${id}`)
      setConfirmTarget(null)
      setDeleteInput('')
      void queryClient.invalidateQueries({
        queryKey: GOOGLE_AI_PLAN_STATUS_KEY,
      })
    },
    onError: (err) => {
      toast.error(errorMessage(err, '删除独立账号失败'))
    },
  })

  const endpoints = status?.endpoints ?? {
    base: '/v1/google-ai-plan',
    anthropic_messages: '/v1/google-ai-plan/v1/messages',
    openai_chat: '/v1/google-ai-plan/v1/chat/completions',
    openai_responses: '/v1/google-ai-plan/v1/responses',
    gemini_v1beta:
      '/v1/google-ai-plan/v1beta/models/{model}:streamGenerateContent',
    interactions: '/v1/google-ai-plan/v1beta/interactions:createPerUserQuota',
    interactions_root: '/v1beta/interactions:createPerUserQuota',
    models: '/v1/google-ai-plan/v1/models',
  }

  const standaloneEnvs = status?.standalone_environments ?? []
  const openDeleteDialog = (id: string) => {
    setConfirmTarget({ kind: 'delete_standalone', id })
    setDeleteInput('')
  }
  const deleteTargetId =
    confirmTarget?.kind === 'delete_standalone' ? confirmTarget.id : ''
  const deleteIdMatched =
    Boolean(deleteTargetId) && deleteInput.trim() === deleteTargetId
  const deleteConfirm =
    confirmTarget?.kind === 'delete_standalone' ? confirmTarget : null
  const unbindConfirm =
    confirmTarget?.kind === 'unbind_oauth' ? confirmTarget : null
  const confirmLoading = deleteConfirm
    ? deleteStandaloneMutation.isPending
    : unbindConfirm
      ? unbindPending
      : false
  const submitConfirmTarget = () => {
    if (confirmLoading) return
    if (deleteConfirm) {
      if (deleteIdMatched) deleteStandaloneMutation.mutate(deleteConfirm.id)
      return
    }
    if (!unbindConfirm) return
    setUnbindPending(true)
    void unbindConfirm.perform().then((ok) => {
      setUnbindPending(false)
      if (ok) setConfirmTarget(null)
    })
  }

  return (
    <div id='gemini-google-ai-plan'>
      <PaneSection
        icon={Link2}
        title={GOOGLE_AI_PLAN_SECTION_TITLE}
        desc={GOOGLE_AI_PLAN_SECTION_DESC}
        aside={
          <div className='flex items-center gap-1.5'>
            <Badge variant='secondary'>Rust Native</Badge>
            <Badge
              variant={status?.ready_account_count ? 'default' : 'outline'}
            >
              就绪账号 {status?.ready_account_count ?? 0}
            </Badge>
          </div>
        }
      >
        <div className='space-y-4'>
          {refreshError ? (
            <Alert variant='destructive'>
              <AlertTitle>刷新官方转发链路状态失败</AlertTitle>
              <AlertDescription className='flex flex-wrap items-center justify-between gap-2'>
                <span>
                  {errorMessage(
                    refreshError,
                    '当前保留已加载数据与未保存输入，请检查控制面状态后重试'
                  )}
                </span>
                {onRetry ? (
                  <Button
                    type='button'
                    size='sm'
                    variant='outline'
                    disabled={isRefreshing}
                    onClick={onRetry}
                  >
                    {isRefreshing ? '重试中…' : '重试'}
                  </Button>
                ) : null}
              </AlertDescription>
            </Alert>
          ) : null}
          {/* Standalone Access Point Endpoints */}
          <div className='space-y-2 rounded-lg border bg-background/60 p-3'>
            <div className='flex items-center justify-between gap-2'>
              <span className='text-xs font-semibold'>
                独立接入点地址（强制仅走官方 Google AI Plan，不回退 CRAGGemini）
              </span>
              <span className='text-[11px] text-muted-foreground'>
                支持模型：gemini-helium / gemini-4-hydrogen / neon / carbon /
                gemini-3.5-flash-lite
              </span>
            </div>
            <div className='grid gap-1.5'>
              <CopyableEndpoint label='独立基址' value={endpoints.base} />
              <CopyableEndpoint
                label='pi 原生 Interactions'
                value={endpoints.interactions}
              />
              <CopyableEndpoint
                label='Anthropic Messages'
                value={endpoints.anthropic_messages}
              />
              <CopyableEndpoint
                label='OpenAI Chat'
                value={endpoints.openai_chat}
              />
              <CopyableEndpoint
                label='OpenAI Responses'
                value={endpoints.openai_responses}
              />
              <CopyableEndpoint label='模型列表' value={endpoints.models} />
            </div>
          </div>

          {/* Global forwarding toggles & rewrite settings */}
          <SettingRow
            label='启用全局官方转发'
            desc='开启后，链路设为「继承全局」的 Gemini 账号将按下方默认策略路由；独立接入点与单账号显式指定始终可用。'
          >
            <Switch
              aria-label='启用全局官方转发'
              checked={draft.enabled}
              onCheckedChange={(checked) =>
                setDraft((prev) => ({ ...prev, enabled: checked }))
              }
            />
          </SettingRow>

          <SettingRow
            label='全局默认请求链路'
            desc='控制「继承全局」账号在普通接入点上的默认路由方式。'
          >
            <ChipGroup
              label='全局默认请求链路'
              value={draft.default_transport}
              options={DEFAULT_TRANSPORT_OPTIONS}
              onChange={(val) =>
                setDraft((prev) => ({
                  ...prev,
                  default_transport: val,
                }))
              }
            />
          </SettingRow>

          <div className='grid gap-3 md:grid-cols-2'>
            <div className='space-y-1.5'>
              <Label htmlFor='gap-base-url' className='text-xs'>
                Interactions API Base URL
              </Label>
              <Input
                id='gap-base-url'
                value={draft.base_url}
                onChange={(e) =>
                  setDraft((prev) => ({ ...prev, base_url: e.target.value }))
                }
                className='h-8 font-mono text-xs'
              />
            </div>
            <div className='space-y-1.5'>
              <Label htmlFor='gap-user-agent' className='text-xs'>
                User-Agent（应用身份改写）
              </Label>
              <Input
                id='gap-user-agent'
                value={draft.user_agent}
                onChange={(e) =>
                  setDraft((prev) => ({ ...prev, user_agent: e.target.value }))
                }
                placeholder='pi/0.68.0'
                className='h-8 font-mono text-xs'
              />
            </div>
            <div className='space-y-1.5'>
              <Label htmlFor='gap-client-id' className='text-xs'>
                OAuth Client ID（面板配置或由
                VM2API_GOOGLE_AI_PLAN_OAUTH_CLIENT_ID 注入）
              </Label>
              <Input
                id='gap-client-id'
                value={draft.oauth_client_id}
                onChange={(e) =>
                  setDraft((prev) => ({
                    ...prev,
                    oauth_client_id: e.target.value,
                  }))
                }
                placeholder='xxx.apps.googleusercontent.com'
                className='h-8 font-mono text-xs'
              />
            </div>
            <div className='space-y-1.5'>
              <Label htmlFor='gap-client-secret' className='text-xs'>
                OAuth Client Secret（保持 ******** 则保留原密钥，或由
                VM2API_GOOGLE_AI_PLAN_OAUTH_CLIENT_SECRET 注入）
              </Label>
              <Input
                id='gap-client-secret'
                type='password'
                value={draft.oauth_client_secret}
                onChange={(e) =>
                  setDraft((prev) => ({
                    ...prev,
                    oauth_client_secret: e.target.value,
                  }))
                }
                className='h-8 font-mono text-xs'
              />
            </div>
          </div>

          <div className='space-y-2'>
            <Label className='text-xs'>System Prompt 改写模式</Label>
            <ChipGroup
              label='System Prompt 改写模式'
              value={draft.system_prompt_mode}
              options={SYSTEM_PROMPT_MODE_OPTIONS}
              onChange={(val) =>
                setDraft((prev) => ({
                  ...prev,
                  system_prompt_mode: val,
                }))
              }
            />
            {draft.system_prompt_mode !== 'passthrough' ? (
              <Textarea
                aria-label='System Prompt 改写内容'
                value={draft.system_prompt_text}
                onChange={(e) =>
                  setDraft((prev) => ({
                    ...prev,
                    system_prompt_text: e.target.value,
                  }))
                }
                rows={3}
                placeholder='输入要前置、追加或覆盖的系统提示词内容…'
                className='font-mono text-xs'
              />
            ) : null}
          </div>

          <div className='space-y-1.5'>
            <Label htmlFor='gap-custom-headers' className='text-xs'>
              自定义请求头（JSON 对象，禁止覆盖 Authorization / DPoP / Host）
            </Label>
            <Textarea
              id='gap-custom-headers'
              aria-invalid={Boolean(headersError)}
              aria-describedby={
                headersError ? 'gap-custom-headers-error' : undefined
              }
              value={headersJson}
              onChange={(e) => {
                headersJsonRef.current = e.target.value
                setHeadersJson(e.target.value)
                if (headersError) setHeadersError(null)
              }}
              rows={2}
              className='font-mono text-xs'
            />
            {headersError ? (
              <p
                id='gap-custom-headers-error'
                role='alert'
                className='text-xs text-destructive'
              >
                {headersError}
              </p>
            ) : null}
          </div>

          <div className='grid gap-3 md:grid-cols-3'>
            {GAP_TIMEOUT_FIELDS.map(
              ([field, inputId, labelText, hint, min, max, fallback]) => (
                <div key={inputId} className='space-y-1'>
                  <Label htmlFor={inputId} className='text-xs'>
                    {labelText}
                  </Label>
                  {hint ? (
                    <p className='text-[11px] text-muted-foreground'>{hint}</p>
                  ) : null}
                  <DraftIntInput
                    id={inputId}
                    min={min}
                    max={max}
                    fallback={fallback}
                    commitOnType
                    value={draft[field]}
                    onCommit={(val) =>
                      setDraft((prev) => ({ ...prev, [field]: val }))
                    }
                    className='h-8 font-mono text-xs'
                  />
                </div>
              )
            )}
          </div>

          <div className='flex justify-end'>
            <Button
              type='button'
              size='sm'
              onClick={handleSave}
              disabled={saveMutation.isPending}
            >
              {saveMutation.isPending ? '保存中…' : '保存官方转发配置'}
            </Button>
          </div>

          {/* Standalone Google AI Plan Accounts */}
          <div className='space-y-3 border-t pt-4'>
            <div className='space-y-1'>
              <h4 className='text-sm font-medium'>
                独立 Google AI Plan 账号（无需启动 CRAGGemini 宿主即可使用）
              </h4>
              <p className='text-xs text-muted-foreground'>
                已有 CRAGGemini
                账号可在各自「账号详情」页直接绑定并切换链路；也可在此创建独立账号专供官方转发接入点。
              </p>
              <p className='rounded-md border bg-muted/40 px-2.5 py-1.5 text-xs text-muted-foreground'>
                调度范围提示：独立 Google AI Plan
                账号目前仅参与内置虚拟池调度，暂不支持加入自建分组池；与{' '}
                <code className='font-mono'>strict_pool</code> 密钥配合使用{' '}
                <code className='font-mono'>/v1/google-ai-plan</code>{' '}
                时，请为目标分组池内的 CRAGGemini 账号绑定 Google AI Plan
                授权，或将密钥切回{' '}
                <code className='font-mono'>legacy_scope</code>。
              </p>
            </div>
            <div className='flex flex-wrap gap-2'>
              <Input
                aria-label='独立账号名称'
                value={newEnvName}
                onChange={(e) => setNewEnvName(e.target.value)}
                placeholder='账号名称（如 Ultra-01）'
                className='h-8 min-w-44 flex-1 text-xs'
              />
              <Input
                aria-label='独立账号代理 URL'
                value={newEnvProxyUrl}
                onChange={(e) => setNewEnvProxyUrl(e.target.value)}
                placeholder='可选代理 URL（socks5://user:pass@host:port）'
                className='h-8 min-w-60 flex-1 font-mono text-xs'
              />
              <Button
                type='button'
                size='sm'
                variant='outline'
                className='h-8'
                onClick={handleCreateStandalone}
                disabled={creatingEnv}
              >
                <Plus className='mr-1 size-3.5' aria-hidden />
                新增独立账号
              </Button>
            </div>
            {standaloneEnvs.length > 0 ? (
              <div className='space-y-2.5'>
                {standaloneEnvs.map((env) => (
                  <GoogleAiPlanAccountCard
                    key={env.id}
                    envId={env.id}
                    standalone
                    title={`${env.name} (${env.id})`}
                    onDeleteStandalone={openDeleteDialog}
                    onRequestUnbind={(request) =>
                      setConfirmTarget({ kind: 'unbind_oauth', ...request })
                    }
                  />
                ))}
              </div>
            ) : null}
          </div>
        </div>
      </PaneSection>
      <ConfirmDialog
        open={confirmTarget !== null}
        onOpenChange={(open) => {
          if (!open && !confirmLoading) {
            setConfirmTarget(null)
            setDeleteInput('')
          }
        }}
        title={
          deleteConfirm
            ? `删除独立账号 ${deleteConfirm.id}`
            : unbindConfirm
              ? unbindConfirmTitle(unbindConfirm.envId)
              : ''
        }
        desc={
          deleteConfirm
            ? `永久移除独立账号 ${deleteConfirm.id} 的本地 OAuth 凭证、DPoP 密钥与转发绑定，不可撤销。`
            : unbindConfirm
              ? unbindConfirmDesc(unbindConfirm.envId)
              : ''
        }
        confirmText={deleteConfirm ? '删除账号' : '确认解绑 OAuth'}
        cancelBtnText='取消'
        destructive
        disabled={deleteConfirm ? !deleteIdMatched : false}
        isLoading={confirmLoading}
        initialFocusRef={deleteConfirm ? deleteInputRef : undefined}
        handleConfirm={submitConfirmTarget}
      >
        {deleteConfirm ? (
          <div className='space-y-1.5'>
            <Label
              htmlFor={deleteInputId}
              className='text-xs text-muted-foreground'
            >
              输入独立账号 ID{' '}
              <code className='font-mono text-foreground'>
                {deleteConfirm.id}
              </code>{' '}
              确认删除
            </Label>
            <Input
              ref={deleteInputRef}
              id={deleteInputId}
              autoComplete='off'
              spellCheck={false}
              placeholder={deleteConfirm.id}
              aria-label='确认 ID'
              value={deleteInput}
              onChange={(e) => setDeleteInput(e.target.value)}
              onKeyDown={(event) => {
                if (
                  deleteIdMatched &&
                  !confirmLoading &&
                  consumeSubmitEnter(event)
                ) {
                  submitConfirmTarget()
                }
              }}
            />
          </div>
        ) : null}
      </ConfirmDialog>
    </div>
  )
}
