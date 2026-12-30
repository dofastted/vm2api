import { useEffect, useRef, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import {
  AlertCircle,
  CheckCircle2,
  Circle,
  ExternalLink,
  Loader2,
  RotateCcw,
} from 'lucide-react'
import { api, isApiError } from '@/lib/api'
import {
  safeGeminiDetail,
  safeGoogleAppealUrl,
  safeGoogleValidationUrl,
} from '@/lib/gemini-account-status'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import type { GeminiEnvironment } from './gemini-environments'
import {
  GEMINI_INVENTORY_KEY,
  geminiResource,
  trackVmWrite,
} from './gemini-operations'

export type GeminiOnboardingStepName =
  'token_exchange' | 'init' | 'probe_models' | 'smoke_chat'
export type GeminiOnboardingStatus =
  'pending' | 'running' | 'completed' | 'failed'

export type GeminiOnboardingStep = {
  status: GeminiOnboardingStatus
  started_at?: string | null
  finished_at?: string | null
  error_code?: string | null
  error_message?: string | null
  upstream_reason?: string | null
  validation_url?: string | null
  appeal_url?: string | null
  email?: string | null
  plan?: string | null
  plan_id?: string | null
  project_id?: string | null
  seat_bound?: boolean | null
  models_count?: number | null
  models_sample?: string[]
  model?: string | null
  reply_preview?: string | null
  usage?: {
    input_tokens?: number
    output_tokens?: number
    total_tokens?: number
  } | null
  latency_ms?: number | null
}

export type GeminiOnboarding = {
  run_id?: string
  status: GeminiOnboardingStatus
  current_step: GeminiOnboardingStepName | null
  started_at?: string | null
  updated_at?: string | null
  completed_at?: string | null
  steps: Record<GeminiOnboardingStepName, GeminiOnboardingStep>
}

export type GeminiOnboardingResponse = {
  environment: GeminiEnvironment
  onboarding: GeminiOnboarding | null
  running?: boolean
}

export type GeminiOnboardingRetryResponse = {
  started: boolean
  onboarding: GeminiOnboarding | null
  environment: GeminiEnvironment
}

export const ONBOARDING_STEPS: {
  key: GeminiOnboardingStepName
  label: string
}[] = [
  { key: 'token_exchange', label: '授权换票' },
  { key: 'init', label: '初始化' },
  { key: 'probe_models', label: '探测模型' },
  { key: 'smoke_chat', label: '首次对话验证' },
]

const ERROR_TEXT: Record<string, string> = {
  gemini_account_verification_required:
    'Google 要求先完成账号验证（VALIDATION_REQUIRED）',
  gemini_location_unsupported: '代理出口地区不受支持（UNSUPPORTED_REGION）',
  gemini_account_ineligible: '账号不具备 Antigravity 使用资格',
  gemini_account_suspended: '账号已被 Google 停用',
  gemini_client_unsupported: 'Google 拒绝当前客户端（UNSUPPORTED_CLIENT）',
  gemini_oauth_required: 'Google OAuth 凭据已失效，需要重新授权',
  gemini_onboarding_seat_unavailable: 'CRAG 订阅没有可用名额或名额绑定失败',
  gemini_sandbox_apparmor_restricted:
    '宿主机 AppArmor 限制了 Gemini 非特权沙箱',
  gemini_sandbox_unavailable: '宿主机非特权沙箱（bwrap）不可用',
  gemini_crag_host_dir_permission_denied:
    '宿主机沙箱无权访问 CRAGGemini 公共授权目录',
  gemini_crag_host_dir_missing: '宿主机 CRAGGemini 公共授权目录缺失或无效',
  gemini_host_resource_exhausted: '宿主机文件描述符耗尽（EMFILE/ENFILE）',
  gemini_onboarding_project_missing:
    'Google 未返回 Code Assist 项目（onboardUser 未完成）',
  gemini_onboarding_interrupted: '流程被中断，请从该步骤重试',
  gemini_models_empty: '账号没有可用模型',
  gemini_model_unavailable: '没有可用于验证的文本模型',
  gemini_inference_timeout: '首次对话超时',
  gemini_inference_invalid_output: '首次对话没有返回有效文本',
  gemini_quota_exhausted: '额度已耗尽',
  gemini_proxy_error: '绑定代理连接失败',
  gemini_proxy_unavailable: '需要绑定可用的 SOCKS5 / HTTP 代理',
  gemini_proxy_calibration_mismatch: '绑定代理已变化，请刷新后重试',
  gemini_account_read_failed: '账号初始化请求失败',
  gemini_authorization_unavailable: '未能完成 Google 授权换票',
}

export function onboardingErrorText(step: GeminiOnboardingStep): string {
  const message = step.error_message?.trim()
  if (message) return safeGeminiDetail(message)
  return (step.error_code && ERROR_TEXT[step.error_code]) || '该步骤失败'
}

/** The onboarding state of an environment as the list shows it (`null` = not gated). */
export function onboardingNotice(
  environment: Pick<GeminiEnvironment, 'onboarding'>
): { tone: 'progress' | 'failed'; text: string } | null {
  const ob = environment.onboarding
  if (!ob || ob.status === 'completed') return null
  const index = ONBOARDING_STEPS.findIndex((s) => s.key === ob.current_step)
  const label = index >= 0 ? ONBOARDING_STEPS[index].label : null
  if (ob.status === 'failed') {
    const step = ob.current_step ? ob.steps[ob.current_step] : undefined
    const reason = step ? onboardingErrorText(step) : '接入验证失败'
    return {
      tone: 'failed',
      text: `接入验证失败${label ? `（${label}）` : ''}：${reason}`,
    }
  }
  return {
    tone: 'progress',
    text: `接入验证中（第 ${index >= 0 ? index + 1 : 1}/${ONBOARDING_STEPS.length} 步${label ? `：${label}` : ''}），完成前不参与调度`,
  }
}

function stepDetail(key: GeminiOnboardingStepName, step: GeminiOnboardingStep) {
  if (step.status !== 'completed') return null
  if (key === 'init') {
    const parts = [
      step.email,
      step.plan,
      step.project_id && `项目 ${step.project_id}`,
    ]
    return parts.filter(Boolean).join(' · ') || null
  }
  if (key === 'probe_models' && typeof step.models_count === 'number') {
    return `发现 ${step.models_count} 个可用模型`
  }
  if (key === 'smoke_chat' && step.model) {
    const reply = step.reply_preview ? `，回复：${step.reply_preview}` : ''
    return `${step.model}${reply}`
  }
  return null
}

function StepIcon({ status }: { status: GeminiOnboardingStatus }) {
  if (status === 'completed')
    return (
      <CheckCircle2 className='size-4 text-emerald-600' aria-hidden='true' />
    )
  if (status === 'failed')
    return (
      <AlertCircle className='size-4 text-destructive' aria-hidden='true' />
    )
  if (status === 'running')
    return (
      <Loader2
        className='size-4 animate-spin text-primary'
        aria-hidden='true'
      />
    )
  return <Circle className='size-4 text-muted-foreground' aria-hidden='true' />
}

const STATUS_TEXT: Record<GeminiOnboardingStatus, string> = {
  pending: '等待中',
  running: '进行中',
  completed: '已完成',
  failed: '失败',
}

function allowsFallbackActionUrl(
  errorCode: string | null | undefined
): boolean {
  return (
    errorCode === 'gemini_account_verification_required' ||
    errorCode === 'gemini_account_suspended' ||
    errorCode === 'gemini_account_ineligible'
  )
}

/** The 4-step list with the failed step's reason and its verification / appeal links. */
export function GeminiOnboardingSteps({
  onboarding,
  fallbackValidationUrl,
  fallbackAppealUrl,
}: {
  onboarding: GeminiOnboarding
  fallbackValidationUrl?: string | null
  fallbackAppealUrl?: string | null
}) {
  return (
    <ol className='space-y-2' aria-label='接入验证步骤'>
      {ONBOARDING_STEPS.map(({ key, label }, index) => {
        const step = onboarding.steps[key] ?? { status: 'pending' as const }
        const shown =
          step.status === 'pending' &&
          onboarding.status === 'running' &&
          onboarding.current_step === key
            ? 'running'
            : step.status
        const detail = stepDetail(key, step)
        const allowFallback =
          shown === 'failed' && allowsFallbackActionUrl(step.error_code)
        const validation =
          safeGoogleValidationUrl(step.validation_url) ??
          (allowFallback
            ? safeGoogleValidationUrl(fallbackValidationUrl)
            : null)
        const appeal =
          safeGoogleAppealUrl(step.appeal_url) ??
          (allowFallback ? safeGoogleAppealUrl(fallbackAppealUrl) : null)
        return (
          <li
            key={key}
            data-step={key}
            data-status={shown}
            className={cn(
              'rounded-md border px-3 py-2 text-sm',
              shown === 'failed'
                ? 'border-destructive/60 bg-destructive/5'
                : 'border-border/80'
            )}
          >
            <div className='flex items-center gap-2'>
              <StepIcon status={shown} />
              <span className='font-medium'>
                {index + 1}. {label}
              </span>
              <span
                className={cn(
                  'ml-auto text-xs',
                  shown === 'failed'
                    ? 'text-destructive'
                    : 'text-muted-foreground'
                )}
              >
                {STATUS_TEXT[shown]}
              </span>
            </div>
            {detail ? (
              <p className='mt-1 text-xs text-muted-foreground'>
                {safeGeminiDetail(detail)}
              </p>
            ) : null}
            {shown === 'failed' ? (
              <div className='mt-1 space-y-2'>
                <p role='alert' className='text-xs text-destructive'>
                  {onboardingErrorText(step)}
                  {step.error_code ? (
                    <span className='ml-1 font-mono'>
                      ({safeGeminiDetail(step.error_code)})
                    </span>
                  ) : null}
                </p>
                {validation || appeal ? (
                  <div className='flex flex-wrap gap-2'>
                    {validation ? (
                      <Button asChild size='sm' variant='outline'>
                        <a href={validation} target='_blank' rel='noreferrer'>
                          <ExternalLink className='size-4' aria-hidden='true' />
                          前往 Google 验证
                        </a>
                      </Button>
                    ) : null}
                    {appeal ? (
                      <Button asChild size='sm' variant='outline'>
                        <a href={appeal} target='_blank' rel='noreferrer'>
                          <ExternalLink className='size-4' aria-hidden='true' />
                          提交申诉
                        </a>
                      </Button>
                    ) : null}
                  </div>
                ) : null}
              </div>
            ) : null}
          </li>
        )
      })}
    </ol>
  )
}

export function retryGeminiOnboarding(id: string, fromFailed = true) {
  return api<GeminiOnboardingRetryResponse>(
    `${geminiResource(id)}/onboarding/retry`,
    { method: 'POST', body: JSON.stringify({ from_failed: fromFailed }) }
  )
}

export function fetchGeminiOnboarding(id: string, signal?: AbortSignal) {
  return api<GeminiOnboardingResponse>(`${geminiResource(id)}/onboarding`, {
    signal,
    method: 'GET',
    cache: 'no-store',
  })
}

function retryErrorText(error: unknown) {
  if (isApiError(error) && error.code === 'gemini_oauth_required') {
    return '已保存的 Google 凭据不可用，请重新启动授权终端完成登录'
  }
  if (isApiError(error) && error.code === 'gemini_operation_busy') {
    return '接入验证正在进行中，请稍候'
  }
  return isApiError(error) && error.message
    ? safeGeminiDetail(error.message)
    : '重试失败，请稍后再试'
}

export function onboardingFailedSyncKey(
  onboarding: GeminiOnboarding | null | undefined,
  environment:
    | (Pick<GeminiEnvironment, 'validation_url' | 'appeal_url'> & {
        account?: {
          validation_url?: string | null
          appeal_url?: string | null
        } | null
      })
    | null
    | undefined,
  runId?: string
): string | null {
  if (!onboarding || onboarding.status !== 'failed') return null
  const failedStepObj = onboarding.current_step
    ? onboarding.steps[onboarding.current_step]
    : undefined
  const hasValidation = Boolean(
    safeGoogleValidationUrl(
      failedStepObj?.validation_url ??
        environment?.validation_url ??
        environment?.account?.validation_url
    )
  )
  const hasAppeal = Boolean(
    safeGoogleAppealUrl(
      failedStepObj?.appeal_url ??
        environment?.appeal_url ??
        environment?.account?.appeal_url
    )
  )
  return `${runId ?? onboarding.run_id ?? ''}:${onboarding.current_step ?? ''}:${hasValidation}:${hasAppeal}`
}

export const ONBOARDING_POLL_MS = 1500

/**
 * After a terminal login: polls the onboarding until it completes (then `onDone`) or fails
 * (stays, with retry / restart-terminal actions).
 */
export function GeminiOnboardingProgress({
  environmentId,
  initial,
  onDone,
  onRestartTerminal,
}: {
  environmentId: string
  initial?: GeminiOnboarding | null
  onDone?: (environment: GeminiEnvironment) => void
  onRestartTerminal?: () => void
}) {
  const client = useQueryClient()
  const [retryError, setRetryError] = useState<string | null>(null)
  const [retrying, setRetrying] = useState(false)
  // 按钮重新渲染成禁用之前，也要拦住连点。
  const retryPending = useRef(false)
  const [attempt, setAttempt] = useState(initial)
  const [generation, setGeneration] = useState(0)
  const [polledRun, setPolledRun] = useState<{
    environmentId: string
    generation: number
    runId: string
  } | null>(null)
  const doneRef = useRef(false)
  const syncedFailureKeyRef = useRef<string | null>(null)
  const query = useQuery({
    queryKey: [
      'panel',
      'gemini-onboarding',
      environmentId,
      attempt?.run_id,
      generation,
    ],
    queryFn: ({ signal }) => fetchGeminiOnboarding(environmentId, signal),
    refetchOnMount: 'always',
    retry: false,
    refetchInterval: (q) => {
      if (q.state.error) return ONBOARDING_POLL_MS
      const status = q.state.data?.onboarding?.status
      return status === 'completed' || status === 'failed'
        ? false
        : ONBOARDING_POLL_MS
    },
  })
  const fresh =
    query.isFetchedAfterMount &&
    !query.isError &&
    query.data?.environment.id === environmentId
  const polledRunId = fresh ? query.data?.onboarding?.run_id : undefined
  useEffect(() => {
    if (!polledRunId) return
    setPolledRun((previous) => {
      if (
        previous?.environmentId === environmentId &&
        previous.generation === generation
      ) {
        return previous
      }
      return { environmentId, generation, runId: polledRunId }
    })
  }, [environmentId, generation, polledRunId])
  // Legacy hosts omit run_id and reuse started_at across retries.
  const runId =
    attempt?.run_id ||
    (polledRun?.environmentId === environmentId &&
    polledRun.generation === generation
      ? polledRun.runId
      : undefined)
  const stale = fresh && runId && query.data?.onboarding?.run_id !== runId
  const current = fresh && !stale ? query.data : undefined
  const onboarding = current?.onboarding ?? attempt ?? null
  const environment = current?.environment
  const confirmed =
    runId &&
    current?.onboarding?.status === 'completed' &&
    current.onboarding.run_id === runId &&
    environment?.onboarding?.status === 'completed' &&
    environment.onboarding.run_id === runId
      ? environment
      : undefined

  useEffect(() => {
    if (confirmed && !doneRef.current) {
      doneRef.current = true
      void client.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
      onDone?.(confirmed)
    }
  }, [confirmed, onDone, client])

  const failedSyncKey = onboardingFailedSyncKey(
    current?.onboarding,
    current?.environment,
    runId
  )

  useEffect(() => {
    if (failedSyncKey && syncedFailureKeyRef.current !== failedSyncKey) {
      syncedFailureKeyRef.current = failedSyncKey
      void client.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
    }
  }, [failedSyncKey, client])

  const retry = async () => {
    if (retryPending.current) return
    retryPending.current = true
    syncedFailureKeyRef.current = null
    setRetrying(true)
    setRetryError(null)
    try {
      const reset = await trackVmWrite(client, () =>
        retryGeminiOnboarding(environmentId, true)
      )
      setAttempt(reset.onboarding)
      setGeneration((previous) => previous + 1)
    } catch (error) {
      setRetryError(retryErrorText(error))
    } finally {
      retryPending.current = false
      setRetrying(false)
    }
  }

  if (onboarding?.status === 'completed' && !confirmed) {
    return (
      <p role='status' className='text-sm'>
        无法确认本次授权的验证结果，请重新打开账号详情核对。
      </p>
    )
  }

  return (
    <GeminiOnboardingPanel
      onboarding={onboarding}
      fallbackValidationUrl={
        current?.environment?.validation_url ??
        current?.environment?.account?.validation_url
      }
      fallbackAppealUrl={
        current?.environment?.appeal_url ??
        current?.environment?.account?.appeal_url
      }
      retrying={retrying}
      retryError={
        retryError ??
        (query.isError
          ? '接入进度读取失败，正在重新查询'
          : stale
            ? '授权流程已更换，请重新打开账号详情'
            : null)
      }
      resumable={current?.running === false && onboarding?.status === 'pending'}
      onRetry={retry}
      onRestartTerminal={onRestartTerminal}
    />
  )
}

/** Presentational half of [`GeminiOnboardingProgress`]. */
export function GeminiOnboardingPanel({
  onboarding,
  fallbackValidationUrl,
  fallbackAppealUrl,
  retrying = false,
  retryError = null,
  resumable = false,
  onRetry,
  onRestartTerminal,
}: {
  onboarding: GeminiOnboarding | null
  fallbackValidationUrl?: string | null
  fallbackAppealUrl?: string | null
  retrying?: boolean
  retryError?: string | null
  resumable?: boolean
  onRetry?: () => void
  onRestartTerminal?: () => void
}) {
  const failed = onboarding?.status === 'failed'
  const completed = onboarding?.status === 'completed'
  return (
    <div data-gemini-onboarding='' className='space-y-3'>
      <p role='status' className='text-sm'>
        {completed
          ? '接入验证已完成，账号已放行参与调度。'
          : failed
            ? '接入验证未通过，账号暂不参与调度；已保存的授权凭据保留，可直接从失败步骤重试。'
            : '授权已完成，正在进行接入验证（完成前不参与调度）…'}
      </p>
      {onboarding ? (
        <GeminiOnboardingSteps
          onboarding={onboarding}
          fallbackValidationUrl={fallbackValidationUrl}
          fallbackAppealUrl={fallbackAppealUrl}
        />
      ) : null}
      {failed || resumable ? (
        <div className='flex flex-wrap gap-2'>
          <Button type='button' size='sm' disabled={retrying} onClick={onRetry}>
            <RotateCcw className='size-4' aria-hidden='true' />
            {retrying ? '重试中…' : resumable ? '继续接入验证' : '从失败步重试'}
          </Button>
          {onRestartTerminal ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              disabled={retrying}
              onClick={onRestartTerminal}
            >
              重新启动授权终端
            </Button>
          ) : null}
        </div>
      ) : null}
      {retryError ? (
        <p role='alert' className='text-xs text-destructive'>
          {retryError}
        </p>
      ) : null}
    </div>
  )
}

/** The list / detail notice of a gated environment with a retry action for a failed one. */
export function GeminiOnboardingNotice({
  environment,
}: {
  environment: Pick<GeminiEnvironment, 'id' | 'onboarding'> & {
    validation_url?: string | null
    appeal_url?: string | null
    account?: {
      validation_url?: string | null
      appeal_url?: string | null
    } | null
  }
}) {
  const client = useQueryClient()
  const [busy, setBusy] = useState(false)
  const retryPending = useRef(false)
  const [error, setError] = useState<string | null>(null)
  const notice = onboardingNotice(environment)
  if (!notice) return null
  const ob = environment.onboarding
  const failedStep =
    ob?.status === 'failed' && ob.current_step
      ? ob.steps[ob.current_step]
      : undefined
  const allowFallback =
    notice.tone === 'failed' && allowsFallbackActionUrl(failedStep?.error_code)
  const validation =
    notice.tone === 'failed'
      ? (safeGoogleValidationUrl(failedStep?.validation_url) ??
        (allowFallback
          ? safeGoogleValidationUrl(
              environment.validation_url ?? environment.account?.validation_url
            )
          : null))
      : null
  const appeal =
    notice.tone === 'failed'
      ? (safeGoogleAppealUrl(failedStep?.appeal_url) ??
        (allowFallback
          ? safeGoogleAppealUrl(
              environment.appeal_url ?? environment.account?.appeal_url
            )
          : null))
      : null
  const retry = async () => {
    if (retryPending.current) return
    retryPending.current = true
    setBusy(true)
    setError(null)
    try {
      await trackVmWrite(client, () =>
        retryGeminiOnboarding(environment.id, true)
      )
      await client.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
    } catch (e) {
      setError(retryErrorText(e))
    } finally {
      retryPending.current = false
      setBusy(false)
    }
  }
  return (
    <div
      data-gemini-onboarding-notice={notice.tone}
      className={cn(
        'flex flex-wrap items-center gap-2 rounded-md border px-3 py-2 text-xs',
        notice.tone === 'failed'
          ? 'border-destructive/60 text-destructive'
          : 'border-border/80 text-muted-foreground'
      )}
    >
      <span role={notice.tone === 'failed' ? 'alert' : 'status'}>
        {notice.text}
      </span>
      {validation ? (
        <Button asChild size='sm' variant='outline'>
          <a href={validation} target='_blank' rel='noreferrer'>
            <ExternalLink className='size-4' aria-hidden='true' />
            前往 Google 验证
          </a>
        </Button>
      ) : null}
      {appeal ? (
        <Button asChild size='sm' variant='outline'>
          <a href={appeal} target='_blank' rel='noreferrer'>
            <ExternalLink className='size-4' aria-hidden='true' />
            提交申诉
          </a>
        </Button>
      ) : null}
      {notice.tone === 'failed' ||
      environment.onboarding?.status === 'pending' ? (
        <Button
          type='button'
          size='sm'
          variant='outline'
          className='ml-auto'
          disabled={busy}
          onClick={retry}
        >
          <RotateCcw className='size-4' aria-hidden='true' />
          {busy ? '重试中…' : '从失败步重试'}
        </Button>
      ) : null}
      {error ? <span role='alert'>{error}</span> : null}
    </div>
  )
}
