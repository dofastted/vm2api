import { useCallback, useEffect, useId, useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import {
  Check,
  Copy,
  ExternalLink,
  KeyRound,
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
import { NO_AUTOFILL_INPUT_PROPS } from '@/lib/autofill'
import { copyText } from '@/lib/clipboard'
import { consumeSubmitEnter } from '@/lib/submit-enter'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Skeleton } from '@/components/ui/skeleton'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { trackVmWrite } from '@/features/import/gemini-operations'
import {
  GOOGLE_AI_PLAN_STATUS_KEY,
  googleAiPlanStatusQueryOptions,
} from './queries'
import { ChipGroup } from './scheduler-controls'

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
  header_timeout_ms: number | null
  stream_idle_timeout_ms: number | null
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
  header_timeout_ms: null,
  stream_idle_timeout_ms: null,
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

const ACCOUNT_TRANSPORT_OPTIONS: [GoogleAiPlanTransportMode, string][] = [
  ['inherit', '继承全局'],
  ['craggemini', '原生 CRAGGemini'],
  ['google_ai_plan', '官方 Google AI Plan'],
  ['auto_fallback', '优先官方自动回退'],
]

/** Node-only installs (kin-gateway disabled) answer `{ supported: false }`. */
export function isGoogleAiPlanUnsupported(raw: unknown): boolean {
  return (
    !!raw &&
    typeof raw === 'object' &&
    (raw as { supported?: unknown }).supported === false
  )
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

/**
 * Per-account Google AI Plan transport selector + OAuth PKCE/DPoP binding + proxy probe + test chat.
 * Works identically for BOTH shared CRAGGemini accounts and standalone Google AI Plan accounts.
 */
type GoogleAiPlanAccountCardProps = {
  envId: string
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
    setBusyAction('transport')
    try {
      await trackVmWrite(queryClient, () =>
        api(
          `/api/panel/gemini/google-ai-plan/environments/${encodeURIComponent(envId)}/transport`,
          {
            method: 'PATCH',
            body: JSON.stringify({ transport_mode: mode }),
          }
        )
      )
      toast.success(`已切换请求链路：${formatTransportLabel(mode)}`)
      refreshStatus()
    } catch (err) {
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
    setBusyAction('oauth_start')
    setTestResult(null)
    try {
      const res = await trackVmWrite(queryClient, () =>
        api<{ ok: boolean; session: OAuthSessionView }>(
          `/api/panel/gemini/google-ai-plan/environments/${encodeURIComponent(envId)}/oauth/start`,
          { method: 'POST', body: JSON.stringify({}) }
        )
      )
      setSession(res.session)
      setCallbackUrl('')
      toast.success('已生成官方 OAuth + PKCE + DPoP 授权链接')
    } catch (err) {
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
    try {
      const res = await trackVmWrite(queryClient, () =>
        api<{
          ok: boolean
          session: OAuthSessionView
          credential: GoogleAiPlanCredentialStatus
        }>(
          `/api/panel/gemini/google-ai-plan/environments/${encodeURIComponent(envId)}/oauth/complete`,
          {
            method: 'POST',
            body: JSON.stringify({
              callback_url: trimmed,
              ...(session?.session_id
                ? { session_id: session.session_id }
                : {}),
            }),
          }
        )
      )
      setSession(res.session)
      setCallbackUrl('')
      toast.success(
        `已完成 Google AI Plan 授权${res.credential?.email ? ` (${res.credential.email})` : ''}`
      )
      refreshStatus()
    } catch (err) {
      toast.error(errorMessage(err, '完成授权失败'))
    } finally {
      setBusyAction(null)
    }
  }

  const refreshToken = async () => {
    if (oauthClientMissing) {
      toast.info(
        'Google AI Plan OAuth 未配置，请先在「设置 › Google › 官方转发」填写 OAuth Client ID 和 Secret'
      )
      return
    }
    setBusyAction('oauth_refresh')
    try {
      await trackVmWrite(queryClient, () =>
        api(
          `/api/panel/gemini/google-ai-plan/environments/${encodeURIComponent(envId)}/oauth/refresh`,
          { method: 'POST', body: JSON.stringify({}) }
        )
      )
      toast.success('已通过 ES256 DPoP 刷新访问令牌')
      refreshStatus()
    } catch (err) {
      toast.error(errorMessage(err, '刷新令牌失败'))
    } finally {
      setBusyAction(null)
    }
  }

  const unbindOAuth = async (): Promise<boolean> => {
    setBusyAction('oauth_unbind')
    try {
      await trackVmWrite(queryClient, () =>
        api(
          `/api/panel/gemini/google-ai-plan/environments/${encodeURIComponent(envId)}/oauth`,
          { method: 'DELETE' }
        )
      )
      setSession(null)
      setTestResult(null)
      setStandaloneUnbindConfirm(false)
      toast.success('已解绑 Google AI Plan 凭证')
      refreshStatus()
      return true
    } catch (err) {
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
    setBusyAction('probe')
    try {
      const res = await trackVmWrite(queryClient, () =>
        api<ProbeResponse>(
          `/api/panel/gemini/google-ai-plan/environments/${encodeURIComponent(envId)}/probe`,
          { method: 'POST', body: JSON.stringify({}) }
        )
      )
      setProbeResult(res)
      if (res.ok) {
        toast.success(`代理探测连通（${res.latency_ms}ms）`)
      } else {
        toast.error(res.error || '代理探测失败')
      }
    } catch (err) {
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
    setBusyAction('test_chat')
    setTestResult(null)
    try {
      const res = await trackVmWrite(queryClient, () =>
        api<TestChatResponse>(
          `/api/panel/gemini/google-ai-plan/environments/${encodeURIComponent(envId)}/test-chat`,
          {
            method: 'POST',
            body: JSON.stringify({
              model: testModel,
              prompt: testPrompt.trim() || 'Reply with a single word: OK',
            }),
          }
        )
      )
      setTestResult(res)
      if (res.ok) toast.success(`官方链路测试成功（${res.latency_ms}ms）`)
      else toast.error(res.error || '测试失败')
    } catch (err) {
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
              ? '请先在本页「详细设置 › 连接」填写并保存 OAuth Client ID / Client Secret，或通过环境变量 VM2API_GOOGLE_AI_PLAN_OAUTH_CLIENT_ID / VM2API_GOOGLE_AI_PLAN_OAUTH_CLIENT_SECRET 注入后再授权。'
              : '常规 Antigravity / craggemini 账号请使用页面顶部或「账号与授权」中的「重新授权」入口；如需启用官方 Google AI Plan 模式，请先在「设置 › Google › 官方转发」或通过 VM2API_GOOGLE_AI_PLAN_OAUTH_CLIENT_ID / VM2API_GOOGLE_AI_PLAN_OAUTH_CLIENT_SECRET 配置。'}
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

/** 读官方转发的状态；没读到时说明原因，不拿默认值顶上。 */
function useForwardStatus() {
  const query = useQuery(googleAiPlanStatusQueryOptions())
  const status = normalizeGoogleAiPlanStatus(query.data)
  const notice = status ? (
    query.isError ? (
      <p role='alert' className='set-error'>
        刷新失败，下面是上次读到的内容。
      </p>
    ) : null
  ) : query.isLoading ? (
    <Skeleton className='h-16 w-full' />
  ) : (
    <div className='flex flex-wrap items-center justify-between gap-2'>
      <p role='alert' className='set-error'>
        {isGoogleAiPlanUnsupported(query.data)
          ? '当前网关不支持官方转发。'
          : `没有读到官方转发：${errorMessage(query.error, '请稍后重试')}`}
      </p>
      <Button
        type='button'
        size='sm'
        variant='outline'
        loading={query.isFetching}
        onClick={() => void query.refetch()}
      >
        重试
      </Button>
    </div>
  )
  return { status, notice }
}

export function ForwardEndpoints() {
  const { status, notice } = useForwardStatus()
  if (!status) return notice
  const { endpoints } = status
  return (
    <div className='grid gap-1.5'>
      {notice}
      <p className='set-hint'>这些地址只走官方转发，不会改用本地宿主。</p>
      <CopyableEndpoint label='基础地址' value={endpoints.base} />
      <CopyableEndpoint label='Interactions' value={endpoints.interactions} />
      <CopyableEndpoint
        label='Anthropic Messages'
        value={endpoints.anthropic_messages}
      />
      <CopyableEndpoint label='OpenAI Chat' value={endpoints.openai_chat} />
      <CopyableEndpoint
        label='OpenAI Responses'
        value={endpoints.openai_responses}
      />
      <CopyableEndpoint label='模型列表' value={endpoints.models} />
    </div>
  )
}

/** 只用于官方转发的账号：新建、授权、解绑、删除都直接执行。 */
export function ForwardAccounts() {
  const queryClient = useQueryClient()
  const { status, notice } = useForwardStatus()
  const [name, setName] = useState('')
  const [proxyUrl, setProxyUrl] = useState('')
  const [confirmTarget, setConfirmTarget] = useState<ConfirmTarget | null>(null)
  const [unbindPending, setUnbindPending] = useState(false)
  const [deleteInput, setDeleteInput] = useState('')
  const deleteInputId = useId()
  const deleteInputRef = useRef<HTMLInputElement | null>(null)
  const refresh = () =>
    queryClient.invalidateQueries({ queryKey: GOOGLE_AI_PLAN_STATUS_KEY })

  const create = useMutation({
    mutationFn: () =>
      api('/api/panel/gemini/google-ai-plan/environments', {
        method: 'POST',
        body: JSON.stringify({
          name: name.trim() || undefined,
          proxy_url: proxyUrl.trim() || undefined,
        }),
      }),
    onSuccess: async () => {
      setName('')
      setProxyUrl('')
      toast.success('已新建转发账号，点「授权」完成登录')
      await refresh()
    },
    onError: (err) => toast.error(errorMessage(err, '新建转发账号失败')),
  })
  const remove = useMutation({
    mutationFn: (id: string) =>
      api(
        `/api/panel/gemini/google-ai-plan/environments/${encodeURIComponent(id)}`,
        { method: 'DELETE' }
      ),
    onSuccess: async (_data, id) => {
      toast.success(`已删除转发账号 ${id}`)
      setConfirmTarget(null)
      setDeleteInput('')
      await refresh()
    },
    onError: (err) => toast.error(errorMessage(err, '删除转发账号失败')),
  })

  if (!status) return notice

  const deleting =
    confirmTarget?.kind === 'delete_standalone' ? confirmTarget : null
  const unbinding =
    confirmTarget?.kind === 'unbind_oauth' ? confirmTarget : null
  const deleteMatched = deleting !== null && deleteInput.trim() === deleting.id
  const pending = deleting ? remove.isPending : unbindPending
  const submit = () => {
    if (pending) return
    if (deleting) {
      if (deleteMatched) remove.mutate(deleting.id)
      return
    }
    if (!unbinding) return
    setUnbindPending(true)
    void unbinding.perform().then((ok) => {
      setUnbindPending(false)
      if (ok) setConfirmTarget(null)
    })
  }

  return (
    <div className='space-y-3'>
      {notice}
      <p className='set-hint'>
        {status.ready_account_count} 个可用。这里的账号不能加入分组池。
      </p>
      <div className='flex flex-wrap gap-2'>
        <Input
          {...NO_AUTOFILL_INPUT_PROPS}
          aria-label='账号名称'
          value={name}
          onChange={(event) => setName(event.target.value)}
          placeholder='账号名称'
          className='min-w-40 flex-1'
        />
        <Input
          {...NO_AUTOFILL_INPUT_PROPS}
          aria-label='代理地址，可不填'
          value={proxyUrl}
          onChange={(event) => setProxyUrl(event.target.value)}
          placeholder='代理地址，可不填'
          className='min-w-52 flex-1'
        />
        <Button
          type='button'
          variant='outline'
          loading={create.isPending}
          onClick={() => create.mutate()}
        >
          <Plus aria-hidden />
          新建账号
        </Button>
      </div>
      {status.standalone_environments.length ? (
        status.standalone_environments.map((env) => (
          <GoogleAiPlanAccountCard
            key={env.id}
            envId={env.id}
            standalone
            title={env.name === env.id ? env.id : `${env.name}（${env.id}）`}
            onDeleteStandalone={(id) => {
              setConfirmTarget({ kind: 'delete_standalone', id })
              setDeleteInput('')
            }}
            onRequestUnbind={(request) =>
              setConfirmTarget({ kind: 'unbind_oauth', ...request })
            }
          />
        ))
      ) : (
        <p className='set-hint'>还没有转发账号。</p>
      )}
      <ConfirmDialog
        open={confirmTarget !== null}
        onOpenChange={(open) => {
          if (!open && !pending) {
            setConfirmTarget(null)
            setDeleteInput('')
          }
        }}
        title={
          deleting
            ? `删除转发账号 ${deleting.id}`
            : unbinding
              ? unbindConfirmTitle(unbinding.envId)
              : ''
        }
        desc={
          deleting
            ? '授权和转发设置会一起删除，不能恢复。'
            : unbinding
              ? unbindConfirmDesc(unbinding.envId)
              : ''
        }
        confirmText={deleting ? '删除账号' : '解绑授权'}
        cancelBtnText='取消'
        destructive
        disabled={deleting ? !deleteMatched : false}
        isLoading={pending}
        initialFocusRef={deleting ? deleteInputRef : undefined}
        handleConfirm={submit}
      >
        {deleting ? (
          <div className='space-y-1.5'>
            <Label htmlFor={deleteInputId}>输入 {deleting.id} 确认删除</Label>
            <Input
              {...NO_AUTOFILL_INPUT_PROPS}
              ref={deleteInputRef}
              id={deleteInputId}
              placeholder={deleting.id}
              value={deleteInput}
              onChange={(event) => setDeleteInput(event.target.value)}
              onKeyDown={(event) => {
                if (consumeSubmitEnter(event)) submit()
              }}
            />
          </div>
        ) : null}
      </ConfirmDialog>
    </div>
  )
}
