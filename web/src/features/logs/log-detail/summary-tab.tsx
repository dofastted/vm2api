import { useEffect, useState } from 'react'
import { Link } from '@tanstack/react-router'
import { canOpenPath } from '@/config/nav'
import type { CooldownLogMeta, UsageLogRow } from '@/types/panel-usage-logs'
import {
  AlertCircle,
  ArrowRight,
  CheckCircle,
  Clock,
  DatabaseZap,
  DollarSign,
  Globe,
  InfoIcon,
  Loader2,
  Monitor,
  Settings2,
  ShieldAlert,
  Zap,
} from 'lucide-react'
import {
  calculateOutputRate,
  formatCurrency,
  formatDuration,
  formatTokenAmount,
} from '@/lib/usage-format'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import {
  formatUpstream400ActionLabel,
  upstream400CategoryLabel,
} from '@/features/risk/upstream-400'
import { ThinkingEffortDisplay } from '../log-cells'
import {
  actualCacheRate,
  cacheCostSplit,
  cacheWriteSplit,
  clientSessionLabel,
  displayInputTokens,
  displayTotalTokens,
  effectiveMultiplier,
  finalProviderName,
  hasFastMode,
  isCommittedFailure,
  isInFlightLog,
  isSuccessStatus,
  livePhaseLabel,
  resolveLiveMeta,
  resolveModelAuditDisplay,
  stopReasonLabel,
  terminalStateLabel,
  viaLabel,
} from '../log-display'
import type { CodexSignalSnapshot } from './codex-signal'

function SectionTitle({
  icon: Icon,
  color,
  children,
}: {
  icon: typeof Zap
  color: string
  children: React.ReactNode
}) {
  return (
    <h4 className='flex items-center gap-2 text-sm font-semibold'>
      <Icon className={cn('h-4 w-4', color)} />
      {children}
    </h4>
  )
}

function MetricCard({
  icon: Icon,
  iconClass,
  bgClass,
  label,
  value,
  tooltip,
}: {
  icon: typeof Zap
  iconClass: string
  bgClass: string
  label: string
  value: string
  tooltip?: string
}) {
  const [tipOpen, setTipOpen] = useState(false)
  return (
    <div className='flex min-w-0 items-center gap-2.5 rounded-lg border bg-card p-2.5 sm:gap-3 sm:p-3'>
      <div
        className={cn(
          'flex h-8 w-8 shrink-0 items-center justify-center rounded-lg sm:h-9 sm:w-9',
          bgClass
        )}
      >
        <Icon className={cn('h-4 w-4', iconClass)} aria-hidden='true' />
      </div>
      <div className='min-w-0 flex-1 overflow-hidden max-md:overflow-x-clip max-md:overflow-y-visible'>
        <div className='flex items-center gap-1'>
          <span className='truncate text-xs text-muted-foreground'>
            {label}
          </span>
          {tooltip ? (
            <Tooltip open={tipOpen} onOpenChange={setTipOpen}>
              <TooltipTrigger asChild>
                <button
                  type='button'
                  onClick={() => setTipOpen((o) => !o)}
                  aria-label={`${label}说明`}
                  className='relative inline-flex size-6 shrink-0 cursor-help items-center justify-center rounded-sm text-muted-foreground hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none pointer-coarse:after:absolute pointer-coarse:after:-inset-2'
                >
                  <InfoIcon className='h-3.5 w-3.5' aria-hidden='true' />
                </button>
              </TooltipTrigger>
              <TooltipContent className='max-w-xs text-xs'>
                {tooltip}
              </TooltipContent>
            </Tooltip>
          ) : null}
        </div>
        <div className='font-mono text-sm font-semibold'>{value}</div>
      </div>
    </div>
  )
}

function BillingRow({
  label,
  children,
  className,
}: {
  label: string
  children: React.ReactNode
  className?: string
}) {
  return (
    <div
      className={cn(
        'flex items-baseline justify-between gap-2 sm:gap-3',
        className
      )}
    >
      <span className='min-w-0 text-muted-foreground'>{label}:</span>
      <span className='min-w-0 text-right font-mono break-all'>{children}</span>
    </div>
  )
}

function Cost({ value }: { value: number | null | undefined }) {
  if (value == null || value <= 0) return null
  return (
    <span className='ml-3 text-muted-foreground'>
      {formatCurrency(value, 6)}
    </span>
  )
}

const JEV_QUESTION_LABELS: Record<string, string> = {
  usage_policy: '使用政策',
  nsfw: '色情',
  abuse: '破限与攻击',
  distill: '思维链提取与蒸馏',
  custom: '自定义',
  safety: '综合',
}

const RISK_AUDIT_DETAIL_KEYS = new Set([
  'risk_bucket',
  'upstream_400_category',
  'upstream_400_action',
  'gate_miss',
])

function isRiskAuditDetailKey(key: string) {
  return key.startsWith('jev_score_') || RISK_AUDIT_DETAIL_KEYS.has(key)
}

function isCodexDegradedDetailKey(key: string) {
  return key.startsWith('codex_')
}

const COOLDOWN_DETAIL_KEYS = new Set([
  'cooldown_source',
  'cooldown_remaining_sec',
  'cooldown_until',
  'cooldown_until_ms',
  'error_scope',
])

const COOLDOWN_SOURCE_LABELS: Record<string, string> = {
  crag_local_gate: '槽位内核本地冷却门禁 (CRAG)',
  principal_cooldown: '账号主冷却',
}

const COOLDOWN_SCOPE_LABELS: Record<string, string> = {
  principal_cooldown: '账号主冷却（整号）',
}

function formatCooldownTimestamp(iso: string): string {
  const ms = Date.parse(iso)
  if (!Number.isFinite(ms)) return iso
  const d = new Date(ms)
  const pad = (n: number) => String(n).padStart(2, '0')
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`
}

function resolveCooldownMeta(
  row: UsageLogRow,
  success: boolean
): CooldownLogMeta | null {
  if (row.cooldown?.source) return row.cooldown
  const rowDetails = row.errorDetails ?? null
  const hasSignal = (d: UsageLogRow['errorDetails'] | null | undefined) =>
    !!d &&
    ((typeof d.cooldown_source === 'string' &&
      d.cooldown_source.trim().length > 0) ||
      d.error_scope === 'principal_cooldown')
  const matchedAttempt = [...(row.providerChain ?? [])]
    .reverse()
    .find((item) => hasSignal(item.errorDetails))
  const rowHas = hasSignal(rowDetails)
  if (!rowHas && !matchedAttempt) return null

  const aDetails = matchedAttempt?.errorDetails ?? null
  const pickStr = (key: string): string | null => {
    const rv = rowDetails?.[key]
    if (typeof rv === 'string' && rv.trim()) return rv.trim()
    const av = aDetails?.[key]
    if (typeof av === 'string' && av.trim()) return av.trim()
    return null
  }
  const pickPosNum = (key: string): number | null => {
    for (const src of [rowDetails, aDetails]) {
      const raw = src?.[key]
      if (typeof raw === 'number' && Number.isFinite(raw) && raw > 0) {
        return Math.round(raw)
      }
      if (typeof raw === 'string' && raw.trim()) {
        const parsed = Number(raw)
        if (Number.isFinite(parsed) && parsed > 0) return Math.round(parsed)
      }
    }
    return null
  }
  const scope = pickStr('error_scope')
  const source =
    pickStr('cooldown_source') ??
    (scope === 'principal_cooldown' ? 'principal_cooldown' : null)
  if (!source) return null

  const remainingSec =
    pickPosNum('cooldown_remaining_sec') ?? pickPosNum('retry_after_sec')
  const rawUntil = pickStr('cooldown_until')
  let until: string | null = null
  let untilEstimated = false
  if (rawUntil && Number.isFinite(Date.parse(rawUntil))) {
    until = new Date(Date.parse(rawUntil)).toISOString()
  } else if (remainingSec != null) {
    const baseIso =
      matchedAttempt?.completedAt ?? matchedAttempt?.startedAt ?? row.createdAt
    const baseMs = Date.parse(baseIso)
    if (Number.isFinite(baseMs)) {
      until = new Date(baseMs + remainingSec * 1000).toISOString()
      untilEstimated = true
    }
  }
  return {
    source,
    scope,
    remainingSec,
    until,
    untilEstimated,
    attemptNumber: matchedAttempt?.attemptNumber ?? null,
    switched: success || matchedAttempt?.action === 'switch',
  }
}

const RISK_BUCKET_LABELS: Record<string, string> = {
  policy: '上游政策拒答',
  policy_suspect: '疑似上游误拒（仅精确指纹）',
  third_party: '第三方客户端拒绝',
  protocol: '协议参数错误',
  auth_suspect: '高危账号 401/403 待复核',
}

function extractJevScores(details: UsageLogRow['errorDetails']) {
  if (!details) return []
  const items: { id: string; label: string; score: number }[] = []
  for (const [key, value] of Object.entries(details)) {
    if (!key.startsWith('jev_score_')) continue
    const num = Number(value)
    if (!Number.isFinite(num)) continue
    const id = key.slice('jev_score_'.length)
    items.push({ id, label: JEV_QUESTION_LABELS[id] || id, score: num })
  }
  return items
}

function foreignSessionVerdict(row: UsageLogRow) {
  const codes = [row.errorCode, row.finalState]
  if (codes.includes('session_verification_unavailable')) {
    return { label: '验证服务不可用 · 可重试', blocked: true }
  }
  if (codes.includes('foreign_session_rejected')) {
    return { label: '历史未验证 · 已拒绝', blocked: true }
  }
  if (
    row.intercept?.kind === 'block' &&
    row.intercept.by === 'foreign_session'
  ) {
    return { label: '验证未通过 · 已拦截', blocked: true }
  }
  switch (row.intercept?.foreign_session) {
    case 'unknown_history':
      return { label: '历史未验证 · 观察放行', blocked: false }
    case 'lookup_failed':
      return { label: '会话查询失败 · 观察放行', blocked: false }
    default:
      return null
  }
}

function RiskAuditCard({
  row,
  foreignSession,
}: {
  row: UsageLogRow
  foreignSession: ReturnType<typeof foreignSessionVerdict>
}) {
  const details = row.errorDetails || {}
  const clientSession = clientSessionLabel(row)
  const jevScores = extractJevScores(details)
  const riskVia = [
    'jev',
    'hard-regex',
    'distill-detect',
    'refusal-guard',
    'foreign-session',
  ].includes(row.via || '')
  const riskBucket =
    typeof details.risk_bucket === 'string' ? details.risk_bucket : null
  const u400Category =
    typeof details.upstream_400_category === 'string'
      ? details.upstream_400_category
      : null
  const u400Action =
    typeof details.upstream_400_action === 'string'
      ? details.upstream_400_action
      : null
  const gateMiss = details.gate_miss === true
  const hasRisk =
    riskVia ||
    !!row.jevState ||
    !!foreignSession ||
    row.intercept?.kind === 'block' ||
    gateMiss ||
    !!riskBucket ||
    !!u400Category ||
    !!u400Action ||
    jevScores.length > 0
  if (!hasRisk) return null
  const disguised429 =
    row.statusCode === 429 && (row.via === 'jev' || row.via === 'refusal-guard')

  return (
    <div className='space-y-2'>
      <SectionTitle icon={ShieldAlert} color='text-[var(--status-warn)]'>
        风控与审核裁决
      </SectionTitle>
      <div className='space-y-3 rounded-lg border border-[var(--hairline)] bg-card p-3.5 text-xs'>
        <div className='flex flex-wrap items-center gap-1.5'>
          <span
            className={cn(
              'rounded-md px-2 py-0.5 font-mono text-[11px] font-medium',
              disguised429
                ? 'bg-[var(--status-warn-bg)] text-[var(--status-warn)]'
                : 'bg-muted text-foreground'
            )}
          >
            对外状态{' '}
            {disguised429
              ? '429（伪装负载）'
              : row.statusCode != null
                ? `HTTP ${row.statusCode}`
                : '—'}
          </span>
          {row.via ? (
            <Badge variant='outline' className='font-mono text-[11px]'>
              内部裁决 {row.via}
            </Badge>
          ) : null}
          {row.finalState ? (
            <Badge variant='outline' className='font-mono text-[11px]'>
              终态 {row.finalState}
            </Badge>
          ) : null}
          {foreignSession ? (
            <Badge variant='outline'>外来会话 · {foreignSession.label}</Badge>
          ) : null}
          {gateMiss ? (
            <span className='rounded-md bg-[var(--status-bad-bg)] px-2 py-0.5 text-[11px] font-medium text-[var(--status-bad)]'>
              前置放行后上游拒答（漏放）
            </span>
          ) : null}
          {riskBucket ? (
            <span className='rounded-md bg-[var(--status-caution-bg)] px-2 py-0.5 text-[11px] font-medium text-[var(--status-caution)]'>
              {RISK_BUCKET_LABELS[riskBucket] || riskBucket}
            </span>
          ) : null}
          {u400Category ? (
            <span className='rounded-md bg-[var(--status-warn-bg)] px-2 py-0.5 text-[11px] font-medium text-[var(--status-warn)]'>
              400 分类：{upstream400CategoryLabel(u400Category)}
            </span>
          ) : null}
          {u400Action ? (
            <span
              className={cn(
                'rounded-md px-2 py-0.5 text-[11px] font-medium',
                u400Action === 'session_10m' || u400Action === 'permanent_kept'
                  ? 'bg-[var(--status-bad-bg)] text-[var(--status-bad)]'
                  : 'bg-[var(--status-none-bg)] text-[var(--status-none)]'
              )}
            >
              {formatUpstream400ActionLabel(u400Action, details)}
            </span>
          ) : null}
        </div>
        {jevScores.length > 0 ? (
          <div className='space-y-2'>
            <p className='text-[11px] text-[var(--text-tertiary)]'>
              JEV 题目安全分（0–1，默认参考线 0.50，以实际阈值配置为准）
            </p>
            <div className='grid gap-2 sm:grid-cols-3'>
              {jevScores.map((item) => {
                const pct = Math.max(0, Math.min(100, item.score * 100))
                const tone =
                  item.score < 0.5
                    ? {
                        fg: 'text-[var(--status-bad)]',
                        bar: 'bg-[var(--status-bad-solid)]',
                      }
                    : item.score < 0.85
                      ? {
                          fg: 'text-[var(--status-caution)]',
                          bar: 'bg-[var(--status-caution-solid)]',
                        }
                      : {
                          fg: 'text-[var(--status-ok)]',
                          bar: 'bg-[var(--status-ok-solid)]',
                        }
                return (
                  <div
                    key={item.id}
                    className='space-y-1 rounded-md border border-[var(--hairline)] bg-muted/20 px-2.5 py-2'
                  >
                    <div className='flex items-baseline justify-between gap-2 font-mono text-[11px] tabular-nums'>
                      <span className='font-sans font-medium text-foreground'>
                        {item.label}: {item.score.toFixed(2)}
                      </span>
                      <span className={cn('font-semibold', tone.fg)}>
                        {Math.round(pct)}%
                      </span>
                    </div>
                    <div className='relative h-1.5 w-full overflow-hidden rounded-full bg-[var(--track)]'>
                      <div
                        className={cn('h-full rounded-full', tone.bar)}
                        style={{ width: `${Math.max(2, pct)}%` }}
                      />
                      <span
                        aria-hidden='true'
                        className='absolute inset-y-0 left-1/2 w-px bg-foreground/30'
                      />
                    </div>
                  </div>
                )
              })}
            </div>
          </div>
        ) : null}
        {row.inboundDeviceId || clientSession ? (
          <div className='grid gap-1.5 border-t border-[var(--hairline)] pt-2.5 text-[11px] text-[var(--text-tertiary)] sm:grid-cols-2'>
            <div className='min-w-0 break-all'>
              入站设备：
              <code className='font-mono text-foreground'>
                {row.inboundDeviceId || '未提供'}
              </code>
            </div>
            <div className='min-w-0 break-all'>
              入站会话：
              <code className='font-mono text-foreground'>
                {clientSession || '未提供'}
              </code>
            </div>
          </div>
        ) : null}
      </div>
    </div>
  )
}

type FailureAction =
  | { label: string; to: '/vm/$id'; params: { id: string } }
  | {
      label: string
      to: '/vm' | '/keys' | '/import' | '/risk'
      search?: Record<string, string>
    }

type FailureViewer = {
  role?: string | null
  views?: readonly string[] | null
} | null

const CLIENT_API_KEY_AUTH_CODES = new Set([
  'invalid_api_key',
  'missing_api_key',
  'auth_failed',
])

const UPSTREAM_CREDENTIAL_CODES = new Set([
  'upstream_auth_error',
  'oauth_need_reimport',
  'oauth_refresh_failed',
  'token_revoked',
  'oauth_revoked',
  'oauth_invalid_grant',
  'invalid_grant',
  'gemini_oauth_required',
  'gemini_auth_failed',
])

const API_KEY_SCOPE_CODES = new Set([
  'key_group_mismatch',
  'api_key_model_not_allowed',
])

const API_KEY_QUOTA_CODES = new Set([
  'api_key_quota_exhausted',
  'quota_exhausted',
])

const API_KEY_RATE_CODES = new Set([
  'api_key_rate_limit',
  'api_key_concurrency_limit',
  'user_concurrency_limit',
])

const RISK_BLOCK_CODES = new Set([
  'distill_blocked',
  'refusal_guard',
  'content_filter_refusal',
  'policy_blocked',
  'sensitive_capture_blocked',
  'sensitive_population_blocked',
  'risk_tool_blocked',
  'system_prompt_rewrite_blocked',
  'gemini_content_rejected',
])

const CLIENT_RESTRICTED_CODES = new Set([
  'claude_code_only',
  'client_blocked',
  'client_version_outdated',
  'third_party_client',
])

const UPSTREAM_ACCOUNT_RESTRICTED_CODES = new Set([
  'gemini_account_suspended',
  'gemini_account_ineligible',
  'gemini_location_unsupported',
  'gemini_account_verification_required',
  'account_disabled',
  'account_suspended',
])

const ACCOUNT_QUOTA_CODES = new Set([
  'quota_5h_safety',
  'quota_7d_safety',
  'quota_guard_request_too_large',
  'usage_limit_reached',
  'gemini_quota_exhausted',
  'gemini_429_stop_loss',
  'account_quota_exhausted',
  'upstream_billing_required',
])

const ACCOUNT_RATE_LIMIT_CODES = new Set([
  'upstream_rate_limit',
  'rate_limit_error',
  'rate_limit_exceeded',
  'gateway_rate_limit',
  'pool_rate_limited',
  'daily_session_limit',
  'hourly_session_limit',
  'fable_requires_max',
  'concurrency_limit',
])

const NO_ELIGIBLE_ACCOUNT_CODES = new Set([
  'no_eligible_accounts',
  'no_available_account',
  'account_pool_exhausted',
  'api_pool_exhausted',
  'pool_unavailable',
  'vm_pool_unavailable',
  'agent_session_slot_unavailable',
  'risk_route_unavailable',
])

const SLOT_BUSY_CODES = new Set([
  'pool_overloaded',
  'pool_wait_queue_full',
  'pool_queue_timeout',
  'pool_overload_cooldown',
  'runtime_queue_full',
  'runtime_queue_timeout',
  'slot_busy',
  'session_busy',
  'session_in_flight',
  'session_queue_full',
  'session_queue_timeout',
  'session_node_busy',
])

const UPSTREAM_OVERLOADED_CODES = new Set([
  'server_overloaded',
  'server_is_overloaded',
  'overloaded_error',
  'upstream_overloaded',
  'provider_overloaded',
])

const SERVICE_UNAVAILABLE_CODES = new Set([
  'auth_store_unavailable',
  'image_transport_unavailable',
  'quota_unavailable',
  'storage_unavailable',
  'scheduler_unavailable',
  'codex_kernel_unavailable',
  'gemini_host_unavailable',
  'kernel_unavailable',
  'restore_in_progress',
  'wrap_connection_error',
  'worker_process_exit',
  'continuation_storage_error',
  'tool_grant_storage_error',
  'tool_grant_wal_error',
])

function resolveFailureGuidance(
  row: UsageLogRow,
  canLinkVm: boolean,
  viewer: FailureViewer
): { hint: string; actions: FailureAction[] } | null {
  const code = String(row.errorCode || '')
    .trim()
    .toLowerCase()
  const upstreamType = String(row.upstreamType || '')
    .trim()
    .toLowerCase()
  const lookup = code || upstreamType
  const status = row.statusCode ?? row.upstreamStatus ?? 0
  const isGeminiVm = Boolean(
    row.vmId && String(row.vmId).toLowerCase().startsWith('gemini:')
  )
  const vmTarget =
    canLinkVm && row.vmId
      ? { to: '/vm/$id' as const, params: { id: row.vmId } }
      : isGeminiVm
        ? { to: '/vm' as const, search: { platform: 'gemini' } }
        : { to: '/vm' as const }

  const canOpenVm = viewer ? canOpenPath(viewer.views, '/vm') : false
  const canOpenKeys = viewer ? canOpenPath(viewer.views, '/keys') : false
  const canOpenRisk = viewer ? canOpenPath(viewer.views, '/risk') : false
  const canImportAccount = Boolean(
    viewer?.role === 'admin' && canOpenPath(viewer.views, '/import')
  )

  if (CLIENT_API_KEY_AUTH_CODES.has(lookup)) {
    return {
      hint: '客户端携带的 API 密钥缺失或无效，请核对客户端配置并前往密钥页确认。',
      actions: canOpenKeys ? [{ label: '检查密钥', to: '/keys' }] : [],
    }
  }
  if (lookup === 'api_key_disabled') {
    return {
      hint: '该 API 密钥已被停用，请前往密钥页重新启用或更换密钥。',
      actions: canOpenKeys ? [{ label: '管理密钥', to: '/keys' }] : [],
    }
  }
  if (lookup === 'api_key_expired') {
    return {
      hint: '该 API 密钥已过期，请前往密钥页延长有效期或创建新密钥。',
      actions: canOpenKeys ? [{ label: '管理密钥', to: '/keys' }] : [],
    }
  }
  if (API_KEY_SCOPE_CODES.has(lookup)) {
    return {
      hint: '当前 API 密钥的可用范围或允许模型不包含此请求，请调整密钥范围设置。',
      actions: canOpenKeys ? [{ label: '检查密钥范围', to: '/keys' }] : [],
    }
  }
  if (API_KEY_QUOTA_CODES.has(lookup)) {
    return {
      hint: '该 API 密钥自身额度已用完，请前往密钥页调整额度或更换密钥。',
      actions: canOpenKeys ? [{ label: '调整密钥额度', to: '/keys' }] : [],
    }
  }
  if (API_KEY_RATE_CODES.has(lookup)) {
    return {
      hint: '该 API 密钥触发了自身的速率或并发限制，可稍后重试或前往密钥页调高限额。',
      actions: canOpenKeys ? [{ label: '调整密钥限额', to: '/keys' }] : [],
    }
  }
  if (RISK_BLOCK_CODES.has(lookup)) {
    return {
      hint: '请求被风控或内容安全策略拦截，并非密钥范围问题，请查看下方裁决详情。',
      actions: canOpenRisk ? [{ label: '查看风控规则', to: '/risk' }] : [],
    }
  }
  if (CLIENT_RESTRICTED_CODES.has(lookup)) {
    return {
      hint: '当前客户端类型或版本受策略限制，请升级或更换受支持的客户端。',
      actions: [],
    }
  }
  if (UPSTREAM_CREDENTIAL_CODES.has(lookup)) {
    return {
      hint: '上游账号凭证已失效或被撤销，请前往对应槽位重新授权或更换账号。',
      actions: canOpenVm ? [{ label: '前往槽位重新授权', ...vmTarget }] : [],
    }
  }
  if (UPSTREAM_ACCOUNT_RESTRICTED_CODES.has(lookup)) {
    return {
      hint: '上游账号受限、停用或需要验证，请前往槽位查看详情并处理。',
      actions: canOpenVm ? [{ label: '查看槽位状态', ...vmTarget }] : [],
    }
  }
  if (ACCOUNT_QUOTA_CODES.has(lookup)) {
    const actions: FailureAction[] = []
    if (canOpenVm) actions.push({ label: '查看槽位额度', ...vmTarget })
    if (canImportAccount) {
      actions.push({ label: '导入新账号', to: '/import' })
    }
    return {
      hint: '上游账号触发额度上限或安全闸门，请查看槽位额度并等待重置，或增配账号分流。',
      actions,
    }
  }
  if (ACCOUNT_RATE_LIMIT_CODES.has(lookup)) {
    const actions: FailureAction[] = []
    if (canOpenVm) actions.push({ label: '查看槽位额度', ...vmTarget })
    if (canImportAccount) {
      actions.push({ label: '导入新账号', to: '/import' })
    }
    return {
      hint: '账号或分组池触发速率或会话限制，处于冷却窗口内，可稍后重试或查看槽位状态。',
      actions,
    }
  }
  if (NO_ELIGIBLE_ACCOUNT_CODES.has(lookup)) {
    const actions: FailureAction[] = []
    if (canOpenVm) actions.push({ label: '查看虚拟机状态', to: '/vm' })
    if (canImportAccount) {
      actions.push({ label: '导入新账号', to: '/import' })
    }
    return {
      hint: '当前没有可调度的空闲账号（可能已满载、限流或未开启调度）。',
      actions,
    }
  }
  if (SLOT_BUSY_CODES.has(lookup)) {
    return {
      hint: '账号槽位并发已满或排队超时，可稍后重试或检查槽位负载。',
      actions: canOpenVm ? [{ label: '查看虚拟机状态', to: '/vm' }] : [],
    }
  }
  if (UPSTREAM_OVERLOADED_CODES.has(lookup)) {
    return {
      hint: '上游服务当前负载过高，属于临时性波动，请稍后重试。',
      actions: [],
    }
  }
  if (SERVICE_UNAVAILABLE_CODES.has(lookup)) {
    return {
      hint: '网关或宿主内部服务暂时不可用，属于服务自身故障而非缺少账号，请稍后重试或排查服务端状态。',
      actions: [],
    }
  }
  if (
    status === 401 &&
    row.vmId &&
    (!lookup || row.errorClass === 'credential')
  ) {
    return {
      hint: '上游账号凭证已失效或被撤销，请前往对应槽位重新授权或更换账号。',
      actions: canOpenVm ? [{ label: '前往槽位重新授权', ...vmTarget }] : [],
    }
  }
  if (status === 401 && !row.vmId && row.errorClass === 'auth') {
    return {
      hint: '客户端携带的 API 密钥缺失或无效，请核对客户端配置并前往密钥页确认。',
      actions: canOpenKeys ? [{ label: '检查密钥', to: '/keys' }] : [],
    }
  }
  return null
}

export function SummaryTab({
  row,
  scrollToRedirect,
  codexSignal,
  viewer = null,
}: {
  row: UsageLogRow
  scrollToRedirect: boolean
  codexSignal?: CodexSignalSnapshot | null
  viewer?: FailureViewer
}) {
  const [cacheTipOpen, setCacheTipOpen] = useState(false)
  const [mismatchTipOpen, setMismatchTipOpen] = useState(false)
  const foreignSession = foreignSessionVerdict(row)
  const audit = resolveModelAuditDisplay(row)
  const inFlight = isInFlightLog(row)
  const live = inFlight ? resolveLiveMeta(row) : null
  const committedFailure = isCommittedFailure(row.statusCode, row.finalState)
  const success = !committedFailure && isSuccessStatus(row.statusCode)
  const slotCode =
    row.displayVmCode ||
    row.vmCode ||
    row.vmId ||
    row.vmName ||
    row.providerChain?.length
      ? finalProviderName(row)
      : null
  const clientSession = clientSessionLabel(row)
  const slotEmail = row.vmEmail || row.providerName || null
  const canLinkVm = Boolean(
    row.vmId && !String(row.vmId).toLowerCase().startsWith('gemini:')
  )
  const rate = calculateOutputRate(row.outputTokens, row.generationMs)
  const effectiveInputTokens = displayInputTokens(row)
  const billedInputTotal =
    row.inputTokens +
    (row.cacheCreationInputTokens ?? 0) +
    row.cacheReadInputTokens
  const totalTokens = displayTotalTokens(row)
  const breakdown = row.costBreakdown
  const image = breakdown?.imageBilling
  const tokenSplit = cacheWriteSplit({
    total: row.cacheCreationInputTokens,
    fiveM: row.cacheCreation5mInputTokens,
    oneH: row.cacheCreation1hInputTokens,
    ttl: row.cacheTtlApplied,
  })
  const costSplit = cacheCostSplit(
    breakdown?.cacheCreation ?? null,
    tokenSplit,
    row.cacheTtlApplied
  )
  const multiplier = effectiveMultiplier(
    breakdown?.groupMultiplier ?? row.groupCostMultiplier
  )
  const cacheRate = actualCacheRate(row)
  const totalCost = row.actualCostUsd
  const cooldown = resolveCooldownMeta(row, success)
  const visibleErrorDetails = Object.entries(row.errorDetails || {}).filter(
    ([key]) =>
      !isRiskAuditDetailKey(key) &&
      !isCodexDegradedDetailKey(key) &&
      key !== 'service_tier_trace' &&
      !(cooldown && COOLDOWN_DETAIL_KEYS.has(key)) &&
      !(
        key === 'gemini_lineage_telemetry' &&
        success &&
        !row.errorMessage &&
        !row.errorCode &&
        !row.upstreamType
      ) &&
      !(
        key === 'upstream_type' &&
        (row.upstreamType === row.errorDetails?.upstream_type ||
          row.errorCode === row.errorDetails?.upstream_type)
      )
  )
  const codexDeg =
    row.codexDegradation?.degraded === true
      ? row.codexDegradation
      : row.errorDetails?.codex_degraded === true
        ? {
            degraded: true,
            reason:
              typeof row.errorDetails.codex_degraded_reason === 'string'
                ? row.errorDetails.codex_degraded_reason
                : null,
            detail:
              typeof row.errorDetails.codex_degraded_detail === 'string'
                ? row.errorDetails.codex_degraded_detail
                : null,
            model:
              typeof row.errorDetails.codex_degraded_model === 'string'
                ? row.errorDetails.codex_degraded_model
                : null,
            safetyBufferingEnabled:
              typeof row.errorDetails.codex_safety_buffering_enabled ===
              'boolean'
                ? row.errorDetails.codex_safety_buffering_enabled
                : null,
            observedTopP:
              typeof row.errorDetails.codex_observed_top_p === 'number'
                ? row.errorDetails.codex_observed_top_p
                : null,
            transport:
              typeof row.errorDetails.codex_transport === 'string'
                ? row.errorDetails.codex_transport
                : null,
          }
        : null

  const isFailure = !inFlight && (!success || committedFailure)
  const failureGuidance = isFailure
    ? resolveFailureGuidance(row, canLinkVm, viewer)
    : null
  const hasErrorBlock = Boolean(
    row.errorMessage ||
    row.errorCode ||
    row.upstreamType ||
    visibleErrorDetails.length > 0 ||
    failureGuidance
  )
  const showBillingCard =
    !image &&
    row.actualCostUsd != null &&
    !(isFailure && totalTokens === 0 && Number(row.actualCostUsd) === 0)

  const errorBlock = hasErrorBlock ? (
    <div className='space-y-2'>
      <SectionTitle icon={AlertCircle} color='text-rose-600'>
        错误信息
      </SectionTitle>
      <div className='space-y-2.5 rounded-lg border bg-rose-50 p-3 dark:bg-rose-950/20'>
        {failureGuidance ? (
          <div className='flex flex-wrap items-center justify-between gap-2 rounded-md border border-rose-200/80 bg-background/80 px-3 py-2 text-xs dark:border-rose-800/70'>
            <span className='min-w-0 flex-1 text-foreground'>
              {failureGuidance.hint}
            </span>
            {failureGuidance.actions.length > 0 ? (
              <div className='flex flex-wrap items-center gap-1.5'>
                {failureGuidance.actions.map((action) => (
                  <Button
                    key={action.label}
                    asChild
                    size='sm'
                    variant='outline'
                  >
                    {'params' in action ? (
                      <Link to={action.to} params={action.params}>
                        {action.label}
                        <ArrowRight className='size-3.5' aria-hidden='true' />
                      </Link>
                    ) : (
                      <Link to={action.to} search={action.search}>
                        {action.label}
                        <ArrowRight className='size-3.5' aria-hidden='true' />
                      </Link>
                    )}
                  </Button>
                ))}
              </div>
            ) : null}
          </div>
        ) : null}
        {row.errorCode || row.upstreamType || row.errorOwner ? (
          <div className='flex flex-wrap gap-1'>
            {row.errorCode ? (
              <Badge variant='outline' className='font-mono text-[10px]'>
                {row.errorCode}
              </Badge>
            ) : null}
            {row.upstreamType && row.upstreamType !== row.errorCode ? (
              <Badge variant='outline' className='font-mono text-[10px]'>
                {row.upstreamType}
              </Badge>
            ) : null}
            {row.errorOwner ? (
              <Badge variant='outline' className='text-[10px]'>
                归属 {row.errorOwner}
              </Badge>
            ) : null}
          </div>
        ) : null}
        {row.errorMessage ? (
          <p className='font-mono text-xs break-words whitespace-pre-wrap text-rose-800 dark:text-rose-200'>
            {row.errorMessage}
          </p>
        ) : null}
        {visibleErrorDetails.length > 0 ? (
          <div className='flex flex-wrap gap-1.5 border-t border-rose-200/70 pt-2 dark:border-rose-800/60'>
            {visibleErrorDetails.map(([key, value]) => (
              <Badge
                key={key}
                variant='outline'
                className='max-w-full font-mono text-[10px] break-all whitespace-normal'
              >
                {key}=
                {typeof value === 'object' && value !== null
                  ? JSON.stringify(value)
                  : String(value)}
              </Badge>
            ))}
          </div>
        ) : null}
      </div>
    </div>
  ) : null

  useEffect(() => {
    if (!scrollToRedirect) return
    const id = setTimeout(() => {
      document
        .getElementById('model-redirect-section')
        ?.scrollIntoView({ behavior: 'smooth', block: 'start' })
    }, 100)
    return () => clearTimeout(id)
  }, [scrollToRedirect])

  return (
    <div className='space-y-4 sm:space-y-6'>
      <div
        className={cn(
          'flex items-start gap-3 rounded-lg border p-3 sm:items-center sm:gap-4 sm:p-4',
          inFlight
            ? 'border-sky-200 bg-sky-50 dark:border-sky-800 dark:bg-sky-950/20'
            : committedFailure
              ? 'border-orange-200 bg-orange-50 dark:border-orange-800 dark:bg-orange-950/20'
              : success
                ? 'border-emerald-200 bg-emerald-50 dark:border-emerald-800 dark:bg-emerald-950/20'
                : 'border-rose-200 bg-rose-50 dark:border-rose-800 dark:bg-rose-950/20'
        )}
      >
        <div
          className={cn(
            'flex h-12 w-12 shrink-0 items-center justify-center rounded-full',
            inFlight
              ? 'bg-sky-100 dark:bg-sky-900/30'
              : committedFailure
                ? 'bg-orange-100 dark:bg-orange-900/30'
                : success
                  ? 'bg-emerald-100 dark:bg-emerald-900/30'
                  : 'bg-rose-100 dark:bg-rose-900/30'
          )}
        >
          {inFlight ? (
            <Loader2
              className='h-6 w-6 animate-spin text-sky-600 motion-reduce:animate-none'
              aria-hidden='true'
            />
          ) : committedFailure ? (
            <AlertCircle className='h-6 w-6 text-orange-600' />
          ) : success ? (
            <CheckCircle className='h-6 w-6 text-emerald-600' />
          ) : (
            <AlertCircle className='h-6 w-6 text-rose-600' />
          )}
        </div>
        <div className='min-w-0 flex-1'>
          <div className='flex flex-wrap items-center gap-2'>
            <span className='text-lg font-semibold'>
              {inFlight
                ? livePhaseLabel(live?.phase)
                : (row.statusCode ?? '未知')}
            </span>
            {inFlight ? (
              <Badge variant='outline' className='text-xs'>
                进行中
              </Badge>
            ) : committedFailure ? (
              <Badge
                variant='outline'
                className='border-orange-400 bg-orange-100 text-xs text-orange-800 dark:border-orange-700 dark:bg-orange-900/40 dark:text-orange-200'
              >
                流内失败
              </Badge>
            ) : row.statusCode != null ? (
              <Badge
                variant={success ? 'default' : 'destructive'}
                className='text-xs'
              >
                {success ? 'OK' : 'Error'}
              </Badge>
            ) : null}
            {row.errorLabel ? (
              <Badge variant='outline' className='text-xs'>
                {row.errorLabel}
              </Badge>
            ) : null}
          </div>
          <p className='text-sm text-muted-foreground'>
            {inFlight
              ? '请求仍在处理中，完成后将自动更新最终状态与用量'
              : committedFailure
                ? `下游已提交 2xx，但流内终态失败：${terminalStateLabel(row.finalState) || row.finalState}`
                : success
                  ? '请求成功完成'
                  : '请求失败，以下是详细的错误信息和虚拟机决策链'}
          </p>
          {slotCode || slotEmail ? (
            <div className='mt-2 flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground'>
              {slotCode && slotCode !== '未知' ? (
                <span className='inline-flex items-center gap-1'>
                  <span>槽位</span>
                  {canLinkVm && row.vmId ? (
                    <Link
                      to='/vm/$id'
                      params={{ id: row.vmId }}
                      className='rounded border border-border/70 bg-background/80 px-1.5 py-px font-mono font-medium text-foreground hover:border-primary/50 hover:text-primary'
                    >
                      {slotCode}
                    </Link>
                  ) : (
                    <span className='rounded border border-border/70 bg-background/80 px-1.5 py-px font-mono font-medium text-foreground'>
                      {slotCode}
                    </span>
                  )}
                </span>
              ) : null}
              {row.displayVmCode === slotCode &&
                row.vmCode &&
                row.vmCode !== slotCode && (
                  <span>
                    原号 {row.vmCode} · {row.vmId}
                  </span>
                )}
              {slotEmail && slotEmail !== slotCode ? (
                <span
                  className='max-w-full min-w-0 break-all sm:truncate'
                  title={slotEmail}
                >
                  账号：
                  <span className='font-medium text-foreground'>
                    {slotEmail}
                  </span>
                </span>
              ) : null}
            </div>
          ) : null}
        </div>
      </div>

      {isFailure ? errorBlock : null}

      {row.actualCostUsd != null ||
      totalTokens > 0 ||
      row.durationMs != null ||
      rate != null ? (
        <div className='space-y-2'>
          <h4 className='text-sm font-semibold text-muted-foreground'>
            关键指标
          </h4>
          <div className='grid grid-cols-2 gap-2.5 sm:gap-3'>
            {totalCost != null ? (
              <MetricCard
                icon={DollarSign}
                iconClass='text-emerald-600'
                bgClass='bg-emerald-100 dark:bg-emerald-900/30'
                label='总费用'
                value={formatCurrency(totalCost, 6)}
              />
            ) : null}
            {totalTokens > 0 ? (
              <MetricCard
                icon={Zap}
                iconClass='text-blue-600'
                bgClass='bg-blue-100 dark:bg-blue-900/30'
                label='总令牌数'
                value={formatTokenAmount(totalTokens)}
              />
            ) : null}
            {row.durationMs != null ? (
              <MetricCard
                icon={Clock}
                iconClass='text-purple-600'
                bgClass='bg-purple-100 dark:bg-purple-900/30'
                label='耗时'
                value={formatDuration(row.durationMs)}
              />
            ) : null}
            {rate != null ? (
              <MetricCard
                icon={Zap}
                iconClass='text-amber-600'
                bgClass='bg-amber-100 dark:bg-amber-900/30'
                label='输出速率'
                value={`${rate.toFixed(1)} tok/s`}
                tooltip='输出 tokens / 上游输出窗口（含不可见推理）'
              />
            ) : null}
          </div>
        </div>
      ) : null}

      {cacheRate != null &&
      row.cacheReadInputTokens + (row.cacheCreationInputTokens ?? 0) > 0 ? (
        <div className='space-y-2'>
          <SectionTitle icon={DatabaseZap} color='text-cyan-600'>
            缓存表现
          </SectionTitle>
          <div className='grid grid-cols-1 gap-3 sm:grid-cols-3'>
            <div className='rounded-lg border bg-card p-3'>
              <div className='flex items-center gap-1 text-xs text-muted-foreground'>
                <span>实际缓存率</span>
                <Tooltip open={cacheTipOpen} onOpenChange={setCacheTipOpen}>
                  <TooltipTrigger asChild>
                    <button
                      type='button'
                      onClick={() => setCacheTipOpen((o) => !o)}
                      aria-label='实际缓存率说明'
                      className='relative inline-flex size-6 shrink-0 cursor-help items-center justify-center rounded-sm text-muted-foreground hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none pointer-coarse:after:absolute pointer-coarse:after:-inset-2'
                    >
                      <InfoIcon className='h-3.5 w-3.5' aria-hidden='true' />
                    </button>
                  </TooltipTrigger>
                  <TooltipContent className='max-w-xs text-xs'>
                    缓存读取 / 输入侧总量（输入 + 缓存读 + 缓存写）
                  </TooltipContent>
                </Tooltip>
              </div>
              <div className='font-mono text-sm font-semibold'>
                {(cacheRate * 100).toFixed(1)}%
              </div>
            </div>
            <div className='rounded-lg border bg-card p-3'>
              <div className='text-xs text-muted-foreground'>缓存读取</div>
              <div className='font-mono text-sm font-semibold'>
                {formatTokenAmount(row.cacheReadInputTokens)}
              </div>
            </div>
            <div className='rounded-lg border bg-card p-3'>
              <div className='text-xs text-muted-foreground'>缓存写入</div>
              <div className='font-mono text-sm font-semibold'>
                {formatTokenAmount(row.cacheCreationInputTokens ?? 0)}
              </div>
            </div>
          </div>
        </div>
      ) : null}

      {row.sessionId ||
      clientSession ||
      row.inboundDeviceId ||
      row.reasoningEffort ||
      row.actualReasoningEffort ||
      foreignSession ||
      row.requestId ? (
        <div className='space-y-2'>
          <h4 className='text-sm font-semibold'>会话信息</h4>
          <div className='divide-y rounded-lg border bg-card'>
            {row.sessionId ? (
              <div className='flex flex-col gap-1 p-3 sm:flex-row sm:items-center sm:gap-2 sm:p-4'>
                <span className='shrink-0 text-xs text-muted-foreground'>
                  出站 Session
                </span>
                <Link
                  to='/logs'
                  search={{ sessionId: row.sessionId }}
                  className='min-w-0 font-mono text-xs break-all underline-offset-2 hover:underline md:truncate'
                >
                  {row.sessionId}
                </Link>
              </div>
            ) : null}
            {row.clientSessionId && row.clientSessionId !== row.sessionId ? (
              <div className='flex flex-col gap-1 p-3 sm:flex-row sm:items-center sm:gap-2 sm:p-4'>
                <span className='shrink-0 text-xs text-muted-foreground'>
                  客户端 Session
                </span>
                <Link
                  to='/logs'
                  search={{ sessionId: row.clientSessionId }}
                  className='min-w-0 font-mono text-xs break-all text-muted-foreground underline-offset-2 hover:underline md:truncate'
                >
                  {row.clientSessionId}
                </Link>
              </div>
            ) : !row.clientSessionId && clientSession ? (
              <div className='flex flex-col gap-1 p-3 sm:flex-row sm:items-center sm:gap-2 sm:p-4'>
                <span className='shrink-0 text-xs text-muted-foreground'>
                  客户端 Session
                </span>
                <span className='min-w-0 font-mono text-xs break-all text-muted-foreground sm:truncate'>
                  {clientSession}
                </span>
              </div>
            ) : null}
            {row.inboundDeviceId ? (
              <div className='flex flex-col gap-1 p-3 sm:flex-row sm:items-center sm:gap-2 sm:p-4'>
                <span className='shrink-0 text-xs text-muted-foreground'>
                  Device ID
                </span>
                <span className='min-w-0 font-mono text-xs break-all sm:truncate'>
                  {row.inboundDeviceId}
                </span>
              </div>
            ) : null}
            {row.requestId ? (
              <div className='flex flex-col gap-1 p-3 sm:flex-row sm:items-center sm:gap-2 sm:p-4'>
                <span className='shrink-0 text-xs text-muted-foreground'>
                  Request ID
                </span>
                <span className='min-w-0 font-mono text-xs break-all sm:truncate'>
                  {row.requestId}
                </span>
              </div>
            ) : null}
            {row.reasoningEffort || row.actualReasoningEffort ? (
              <div className='flex items-center gap-2 p-3 sm:p-4'>
                <span className='shrink-0 text-xs text-muted-foreground'>
                  思考强度
                </span>
                <ThinkingEffortDisplay
                  effort={row.reasoningEffort}
                  actualEffort={row.actualReasoningEffort}
                  actualResponseModel={row.actualResponseModel}
                />
              </div>
            ) : null}
            {foreignSession ? (
              <div className='flex flex-wrap items-center gap-2 p-3 sm:p-4'>
                <span className='shrink-0 text-xs text-muted-foreground'>
                  外来会话
                </span>
                <Badge
                  variant='outline'
                  className={
                    foreignSession.blocked
                      ? 'bg-[var(--status-bad-bg)] text-[var(--status-bad)]'
                      : 'bg-[var(--status-caution-bg)] text-[var(--status-caution)]'
                  }
                >
                  {foreignSession.label}
                </Badge>
              </div>
            ) : null}
          </div>
        </div>
      ) : null}

      {row.userAgent || row.endpoint || row.clientIp ? (
        <div className='space-y-2'>
          <SectionTitle icon={Monitor} color='text-blue-600'>
            客户端信息
          </SectionTitle>
          <div className='divide-y rounded-lg border bg-card'>
            {row.clientIp ? (
              <div className='flex flex-wrap items-baseline justify-between gap-x-3 gap-y-1 p-3'>
                <span className='shrink-0 text-xs text-muted-foreground'>
                  IP
                </span>
                <code className='min-w-0 font-mono text-xs break-all'>
                  {row.clientIp}
                </code>
              </div>
            ) : null}
            {row.userAgent ? (
              <div className='space-y-1 p-3'>
                <span className='text-xs text-muted-foreground'>
                  User-Agent
                </span>
                <code className='block font-mono text-xs break-all'>
                  {row.userAgent}
                </code>
              </div>
            ) : null}
            {row.endpoint ? (
              <div className='flex flex-wrap items-baseline justify-between gap-x-3 gap-y-1 p-3'>
                <span className='flex shrink-0 items-center gap-1 text-xs text-muted-foreground'>
                  <Globe className='h-3 w-3' />
                  Endpoint
                </span>
                <code className='min-w-0 font-mono text-xs break-all'>
                  {row.method ? `${row.method} ` : ''}
                  {row.endpoint}
                </code>
              </div>
            ) : null}
            {row.protocol ? (
              <div className='flex flex-wrap items-baseline justify-between gap-x-3 gap-y-1 p-3'>
                <span className='shrink-0 text-xs text-muted-foreground'>
                  协议
                </span>
                <code className='min-w-0 font-mono text-xs break-all'>
                  {row.protocol}
                </code>
              </div>
            ) : null}
          </div>
        </div>
      ) : null}

      {image ? (
        <div className='space-y-2'>
          <SectionTitle icon={DollarSign} color='text-primary'>
            生图账单 · 已锁定
          </SectionTitle>
          <div className='space-y-2 rounded-lg border p-4 text-sm'>
            <BillingRow label='模型'>
              {image.model} · {image.operation}
            </BillingRow>
            <BillingRow label='交付'>
              申请 {image.requested_n ?? '—'} 张 · 交付{' '}
              {image.delivered_images ?? '—'} 张 · 扣{' '}
              {image.charged_requests ?? '—'} 次额度
            </BillingRow>
            <BillingRow label='计价'>
              {image.mode === 'actual'
                ? '按实际用量'
                : `${image.billed_units ?? '—'} ${image.mode === 'per_image' ? '张' : '次'} × $${image.unit_price_usd ?? '—'}`}
            </BillingRow>
            <BillingRow label='价格来源'>
              {image.price_source} · {image.price_version ?? '—'}
            </BillingRow>
            <BillingRow label='基础费用'>
              {image.base_usd == null ? '—' : `$${image.base_usd}`} · 倍率{' '}
              {image.rate_multiplier ?? '—'}
            </BillingRow>
            <BillingRow label='实扣'>
              {image.actual_usd == null ? '未扣费' : `$${image.actual_usd}`}
            </BillingRow>
            <BillingRow label='结算状态'>
              {image.outcome} · {image.delivery}
            </BillingRow>
            <BillingRow label='上游用量'>
              {image.usage_present
                ? Object.entries(image.usage ?? {})
                    .map(([key, n]) => `${key} ${n}`)
                    .join(' · ') || '已回报'
                : '未回报完整用量'}
            </BillingRow>
          </div>
        </div>
      ) : showBillingCard ? (
        <div className='space-y-2'>
          <SectionTitle icon={DollarSign} color='text-emerald-600'>
            计费信息
          </SectionTitle>
          <div className='space-y-3 rounded-lg border bg-card p-4'>
            <div className='space-y-2 text-sm'>
              <BillingRow label='输入'>
                {formatTokenAmount(row.inputTokens)} tokens
                <Cost value={breakdown?.input} />
              </BillingRow>
              {effectiveInputTokens > billedInputTotal ? (
                <BillingRow
                  label='实际加载输入（含注入提示词，不计费）'
                  className='text-xs text-muted-foreground'
                >
                  {formatTokenAmount(effectiveInputTokens)} tokens
                </BillingRow>
              ) : null}
              <BillingRow label='输出'>
                {formatTokenAmount(row.outputTokens)} tokens
                <Cost value={breakdown?.output} />
              </BillingRow>
              {tokenSplit.fiveM > 0 ? (
                <BillingRow label='缓存写入 (5m)'>
                  {formatTokenAmount(tokenSplit.fiveM)} tokens{' '}
                  <span className='text-orange-600'>(1.25x)</span>
                  <Cost value={costSplit.fiveM} />
                </BillingRow>
              ) : null}
              {tokenSplit.oneH > 0 ? (
                <BillingRow label='缓存写入 (1h)'>
                  {formatTokenAmount(tokenSplit.oneH)} tokens{' '}
                  <span className='text-orange-600'>(2x)</span>
                  <Cost value={costSplit.oneH} />
                </BillingRow>
              ) : null}
              {row.cacheReadInputTokens > 0 ? (
                <BillingRow label='缓存读取'>
                  {formatTokenAmount(row.cacheReadInputTokens)} tokens{' '}
                  <span className='text-emerald-600'>(0.1x)</span>
                  <Cost value={breakdown?.cacheRead} />
                </BillingRow>
              ) : null}
              {row.cacheTtlApplied ? (
                <BillingRow label='缓存 TTL'>
                  <Badge variant='outline' className='text-xs'>
                    {row.cacheTtlApplied}
                  </Badge>
                </BillingRow>
              ) : null}
              {row.context1mApplied ? (
                <BillingRow label='1M 上下文'>
                  <Badge
                    variant='outline'
                    className='border-purple-200 bg-purple-50 text-xs text-purple-700 dark:border-purple-800 dark:bg-purple-950/30 dark:text-purple-300'
                  >
                    1M Context
                  </Badge>{' '}
                  <span className='text-xs text-muted-foreground'>
                    (1M 上下文窗口已启用)
                  </span>
                </BillingRow>
              ) : null}
              {hasFastMode(row) ? (
                <BillingRow label='fast'>
                  <Badge
                    variant='outline'
                    className='border-orange-200 bg-orange-50 text-xs text-orange-700 dark:border-orange-800 dark:bg-orange-950/30 dark:text-orange-300'
                  >
                    优先服务等级（fast 模式）
                  </Badge>
                </BillingRow>
              ) : null}
              {breakdown?.pricingModel ? (
                <BillingRow label='计价模型'>
                  {breakdown.pricingModel === 'unpriced'
                    ? '无价表'
                    : breakdown.pricingModel}
                </BillingRow>
              ) : null}
              {breakdown?.baseTotal != null ? (
                <BillingRow label='基础合计' className='border-t pt-2'>
                  <span className='font-medium'>
                    {formatCurrency(breakdown.baseTotal, 6)}
                  </span>
                </BillingRow>
              ) : null}
              {multiplier != null ? (
                <BillingRow label='分组倍率'>
                  {multiplier.toFixed(2)}x
                </BillingRow>
              ) : null}
            </div>
            <div className='flex items-center justify-between border-t pt-3'>
              <span className='font-medium'>总费用</span>
              <span className='font-mono text-lg font-semibold text-emerald-600'>
                {formatCurrency(totalCost, 8)}
              </span>
            </div>
          </div>
        </div>
      ) : null}

      {row.serviceTierTrace ? (
        <div className='space-y-2'>
          <SectionTitle icon={Settings2} color='text-amber-600'>
            推理速度档位核对
          </SectionTitle>
          <div className='space-y-1.5 rounded-lg border bg-card p-3 text-xs'>
            <div className='flex flex-wrap items-center justify-between gap-2'>
              <span className='text-muted-foreground'>分组池策略</span>
              <Badge variant='outline' className='font-mono text-[11px]'>
                {row.serviceTierTrace.policy === 'force_fast'
                  ? '强制 Fast (force_fast)'
                  : row.serviceTierTrace.policy === 'force_standard'
                    ? '强制 Standard (force_standard)'
                    : '跟随客户端 (follow_client)'}
              </Badge>
            </div>
            <div className='flex flex-wrap items-center justify-between gap-2'>
              <span className='text-muted-foreground'>客户端原始档位</span>
              <span className='font-mono'>
                {row.serviceTierTrace.client === 'fast_alias'
                  ? 'Fast (-fast 别名)'
                  : row.serviceTierTrace.client || '未指定'}
              </span>
            </div>
            <div className='flex flex-wrap items-center justify-between gap-2'>
              <span className='text-muted-foreground'>网关实际出站</span>
              <span className='font-mono'>
                {row.serviceTierTrace.outbound || 'standard'}
              </span>
            </div>
            <div className='flex flex-wrap items-center justify-between gap-2'>
              <span className='text-muted-foreground'>上游档位回显</span>
              <span className='font-mono'>
                {row.serviceTierTrace.upstreamUnknown
                  ? '未知'
                  : row.serviceTierTrace.upstreamFallback
                    ? `${row.serviceTierTrace.upstream}（上游回显回落）`
                    : row.serviceTierTrace.upstream}
              </span>
            </div>
            {row.serviceTierTrace.fallbackReason ? (
              <div className='flex flex-wrap items-center justify-between gap-2'>
                <span className='text-muted-foreground'>回退原因</span>
                <span className='font-mono text-amber-700 dark:text-amber-300'>
                  {row.serviceTierTrace.fallbackReason === 'model_unsupported'
                    ? '模型不支持 Fast (model_unsupported)'
                    : row.serviceTierTrace.fallbackReason ===
                        'endpoint_unsupported'
                      ? '端点不支持 Fast (endpoint_unsupported)'
                      : row.serviceTierTrace.fallbackReason ===
                          'account_unsupported'
                        ? '账号不支持 Fast (account_unsupported)'
                        : row.serviceTierTrace.fallbackReason}
                </span>
              </div>
            ) : null}
          </div>
        </div>
      ) : null}

      {(row.specialSettings ?? []).length ? (
        <div className='space-y-2'>
          <SectionTitle icon={Settings2} color='text-purple-600'>
            特殊设置
          </SectionTitle>
          <div className='flex flex-wrap gap-2 rounded-lg border bg-card p-4'>
            {(row.specialSettings ?? []).map((setting) => (
              <Badge
                key={setting.key}
                variant='outline'
                className='max-w-full text-xs break-all whitespace-normal'
                title={setting.value ?? undefined}
              >
                {setting.label}
                {setting.value && setting.key !== 'mismatch'
                  ? `: ${setting.value}`
                  : ''}
              </Badge>
            ))}
          </div>
        </div>
      ) : null}

      <div className='space-y-2'>
        <h4 className='flex items-center gap-2 text-sm font-semibold'>
          <Settings2 className='h-4 w-4 text-slate-600' />
          模型
          {audit.hasActualMismatch ? (
            <Tooltip open={mismatchTipOpen} onOpenChange={setMismatchTipOpen}>
              <TooltipTrigger asChild>
                <button
                  type='button'
                  onClick={() => setMismatchTipOpen((o) => !o)}
                  aria-label='实际响应模型与请求模型不一致说明'
                  className='relative inline-flex size-6 cursor-help items-center justify-center rounded-sm text-muted-foreground hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none pointer-coarse:after:absolute pointer-coarse:after:-inset-2'
                >
                  <InfoIcon className='h-3.5 w-3.5' aria-hidden='true' />
                </button>
              </TooltipTrigger>
              <TooltipContent className='max-w-xs'>
                上游实际返回的模型与请求的模型不一致。计费仍然基于请求模型。
              </TooltipContent>
            </Tooltip>
          ) : null}
        </h4>
        <div className='space-y-2 rounded-lg border bg-card p-3'>
          {audit.hasActualMismatch ? (
            <>
              <div className='flex flex-wrap items-center gap-2'>
                <span className='min-w-[6rem] text-xs text-muted-foreground'>
                  请求模型
                </span>
                <code className='min-w-0 rounded bg-slate-100 px-1.5 py-0.5 text-xs break-all dark:bg-slate-800'>
                  {audit.effectiveRequestModel}
                </code>
              </div>
              <div className='flex flex-wrap items-center gap-2'>
                <span className='min-w-[6rem] text-xs text-muted-foreground'>
                  实际响应模型
                </span>
                <code className='min-w-0 rounded bg-slate-100 px-1.5 py-0.5 text-xs break-all dark:bg-slate-800'>
                  {audit.secondaryActualModel}
                </code>
              </div>
            </>
          ) : (
            <code className='inline-block max-w-full rounded bg-slate-100 px-1.5 py-0.5 text-xs break-all dark:bg-slate-800'>
              {audit.effectiveRequestModel ?? '-'}
            </code>
          )}
        </div>
      </div>

      {audit.hasRedirect ? (
        <div id='model-redirect-section' className='space-y-2'>
          <SectionTitle icon={ArrowRight} color='text-blue-600'>
            模型重定向
          </SectionTitle>
          <div className='rounded-lg border bg-blue-50 p-3 dark:bg-blue-950/20'>
            <div className='flex flex-wrap items-center gap-2'>
              <code className='min-w-0 rounded bg-blue-100 px-1.5 py-0.5 text-xs break-all text-blue-800 dark:bg-blue-900/50 dark:text-blue-200'>
                {row.originalModel}
              </code>
              <ArrowRight className='h-3.5 w-3.5 shrink-0 text-blue-500' />
              <code className='min-w-0 rounded bg-emerald-100 px-1.5 py-0.5 text-xs break-all text-emerald-800 ring-1 ring-emerald-300 dark:bg-emerald-900/50 dark:text-emerald-200 dark:ring-emerald-700'>
                {row.model}
              </code>
            </div>
            <p className='mt-2 text-xs text-muted-foreground'>计费: 实际</p>
          </div>
        </div>
      ) : null}

      {codexDeg ? (
        <div className='space-y-2' data-slot='codex-degradation-card'>
          <SectionTitle icon={ShieldAlert} color='text-amber-600'>
            上游模型降级指纹
          </SectionTitle>
          <div className='space-y-2 rounded-lg border border-amber-500/35 bg-amber-50/70 p-3 text-xs dark:bg-amber-950/20'>
            <div className='flex flex-wrap items-center gap-1.5'>
              <Badge
                variant='outline'
                className='border-amber-500/40 bg-amber-500/15 text-[11px] text-amber-800 dark:text-amber-300'
                title='degraded：这条请求命中上游降级指纹'
              >
                降级信号
              </Badge>
              {codexDeg.model ? (
                <Badge variant='outline' className='font-mono text-[11px]'>
                  model={codexDeg.model}
                </Badge>
              ) : null}
              <Badge variant='outline' className='font-mono text-[11px]'>
                safety_buffering=
                {codexDeg.safetyBufferingEnabled === true
                  ? 'true'
                  : codexDeg.safetyBufferingEnabled === false
                    ? 'false'
                    : '缺失'}
              </Badge>
              {typeof codexDeg.observedTopP === 'number' ? (
                <Badge variant='outline' className='font-mono text-[11px]'>
                  top_p={codexDeg.observedTopP}
                </Badge>
              ) : null}
              {codexDeg.transport ? (
                <Badge variant='outline' className='font-mono text-[11px]'>
                  transport={codexDeg.transport}
                </Badge>
              ) : null}
            </div>
            {codexDeg.detail ? (
              <p className='text-xs text-amber-900 dark:text-amber-200'>
                {codexDeg.detail}
              </p>
            ) : null}
            {codexSignal ? (
              <div
                data-slot='codex-degradation-signal'
                className='flex flex-wrap items-center gap-x-2 gap-y-1 border-t border-amber-500/25 pt-2 text-xs text-amber-900 dark:text-amber-200'
              >
                <span className='font-medium tabular-nums'>
                  该账号当前降智信号 {codexSignal.count}/{codexSignal.threshold}
                  {codexSignal.restricted ? (
                    <span
                      data-slot='codex-degradation-restricted'
                      className='font-semibold text-amber-800 dark:text-amber-300'
                    >
                      {' '}
                      · 已受限
                    </span>
                  ) : null}
                </span>
                <span className='text-[11px] text-amber-800/80 dark:text-amber-200/70'>
                  （打开详情时的实时值，不是这条日志写入时的计数）
                </span>
                <Link
                  to='/vm/$id'
                  params={{ id: codexSignal.vmId }}
                  className='ms-auto inline-flex items-center gap-1 rounded-xs font-medium text-primary underline-offset-2 outline-none hover:underline focus-visible:ring-[3px] focus-visible:ring-ring/50'
                >
                  查看槽位
                  <ArrowRight className='size-3' aria-hidden='true' />
                </Link>
              </div>
            ) : null}
          </div>
        </div>
      ) : null}

      {cooldown ? (
        <div className='space-y-2' data-slot='cooldown-summary-card'>
          <SectionTitle
            icon={Clock}
            color={cooldown.switched ? 'text-amber-600' : 'text-rose-600'}
          >
            {cooldown.switched
              ? '本地冷却命中（已尝试改派）'
              : '本地冷却拒绝（未发往上游）'}
          </SectionTitle>
          <div
            className={cn(
              'space-y-2 rounded-lg border p-3 text-xs',
              cooldown.switched
                ? 'border-amber-500/35 bg-amber-50/70 dark:bg-amber-950/20'
                : 'border-rose-300/80 bg-rose-50/70 dark:border-rose-800/70 dark:bg-rose-950/20'
            )}
          >
            <div className='flex flex-wrap items-center gap-1.5'>
              <Badge
                variant='outline'
                className='text-[11px] font-medium'
                data-slot='cooldown-source-badge'
              >
                来源：
                {COOLDOWN_SOURCE_LABELS[cooldown.source] ?? cooldown.source}
              </Badge>
              <Badge variant='outline' className='font-mono text-[10px]'>
                {cooldown.source}
              </Badge>
              {cooldown.scope ? (
                <Badge variant='outline' className='text-[11px]'>
                  作用域：
                  {COOLDOWN_SCOPE_LABELS[cooldown.scope] ?? cooldown.scope}
                </Badge>
              ) : null}
              {cooldown.attemptNumber != null ? (
                <Badge variant='outline' className='font-mono text-[10px]'>
                  尝试 #{cooldown.attemptNumber}
                </Badge>
              ) : null}
            </div>
            <div className='space-y-1.5 pt-0.5'>
              {cooldown.until ? (
                <BillingRow label='冷却截止时间'>
                  <span data-slot='cooldown-until-value' title={cooldown.until}>
                    {formatCooldownTimestamp(cooldown.until)}
                  </span>
                  <span className='ml-2 text-[11px] text-muted-foreground'>
                    ({cooldown.until}
                    {cooldown.untilEstimated ? ' · 按剩余时长推算' : ''})
                  </span>
                </BillingRow>
              ) : null}
              {cooldown.remainingSec != null ? (
                <BillingRow label='触发时剩余冷却'>
                  <span data-slot='cooldown-remaining-value'>
                    {formatDuration(cooldown.remainingSec * 1000)} (
                    {cooldown.remainingSec}s)
                  </span>
                </BillingRow>
              ) : null}
            </div>
            {cooldown.source === 'crag_local_gate' ? (
              <p className='text-[11px] text-muted-foreground'>
                本次 429
                由槽位内核本地冷却门禁直接返回，请求未发往上游；冷却窗口源自该账号此前触发的上游限流。
              </p>
            ) : null}
          </div>
        </div>
      ) : null}

      {!isFailure ? errorBlock : null}
      <RiskAuditCard row={row} foreignSession={foreignSession} />
      {row.jevState ? (
        <div className='space-y-2'>
          <SectionTitle icon={AlertCircle} color='text-amber-600'>
            决策模型送审正文
          </SectionTitle>
          <p className='text-xs text-muted-foreground'>
            这是当时提交给审核模型的上下文，含历史用户句。模型只返回题目分数，没有指出其中哪一句。
          </p>
          <pre className='max-h-64 overflow-auto rounded-lg border bg-card p-3 font-mono text-xs break-words whitespace-pre-wrap'>
            {row.jevState}
          </pre>
        </div>
      ) : null}

      {row.stopReason || row.via || row.finalState ? (
        <div className='space-y-2'>
          <h4 className='text-sm font-semibold'>执行信息</h4>
          <div className='space-y-2 rounded-lg border bg-card p-4 text-sm'>
            {row.stopReason ? (
              <BillingRow label='结束原因'>
                {stopReasonLabel(row.stopReason)}
              </BillingRow>
            ) : null}
            {row.finalState ? (
              <BillingRow label='终态'>
                {terminalStateLabel(row.finalState) !== row.finalState
                  ? `${terminalStateLabel(row.finalState)} (${row.finalState})`
                  : row.finalState}
              </BillingRow>
            ) : null}
            {row.via ? (
              <BillingRow label='实际链路'>{viaLabel(row.via)}</BillingRow>
            ) : null}
          </div>
        </div>
      ) : null}
    </div>
  )
}
