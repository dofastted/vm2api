/**
 * 滚动日志页的纯展示逻辑（不含组件），移植自 claude-code-hub 的
 * `model-audit-display.ts` / `thinking-effort-badge.tsx` / 表格内联计算，
 * 并按 vm2api 的 `ProviderChainItem`（request_attempts 直出）改写供应商链部分。
 */
import type {
  CacheTtlApplied,
  ProviderChainItem,
  UsageLogRow,
} from '@/types/panel-usage-logs'
import { toast } from 'sonner'
import { parseSlotCode } from '@/lib/vm-name'

export async function copyText(text: string) {
  try {
    await navigator.clipboard.writeText(text)
    toast.success('已复制')
  } catch {
    toast.error('复制失败')
  }
}

// ---------- 状态码 ----------

/** 状态 badge 配色（hub `getStatusBadgeClassName`）。null = 无状态码。 */
const COMMITTED_FAILURE_BADGE =
  'bg-orange-100 text-orange-800 border-orange-300 dark:bg-orange-900/30 dark:text-orange-300 dark:border-orange-700'

const OK_FINAL_STATES = new Set([
  'verified',
  'health-cache',
  'warmup-intercept',
  'desktop-connection-probe',
])

/**
 * Downstream already committed HTTP 2xx, but the stream ended in a failed
 * terminal — `incomplete`, or a `rejected` the gateway only learned about
 * mid-stream (a local kernel queue timeout, say). Same success/failure cut as
 * `chainItemStatus`: `verified` (plus historical local 200 short-circuits that
 * wrote their `via` tag into `final_state`) passes, any other recorded terminal
 * does not. An unrecorded terminal keeps the plain status colour, so older rows
 * that never stored one are not reclassified as failures.
 */
export function isCommittedFailure(
  statusCode: number | null,
  finalState: string | null | undefined
): boolean {
  return (
    statusCode != null &&
    statusCode >= 200 &&
    statusCode < 300 &&
    finalState != null &&
    finalState !== '' &&
    !OK_FINAL_STATES.has(finalState)
  )
}

export function statusBadgeClass(
  statusCode: number | null,
  finalState: string | null | undefined = null
): string {
  if (isCommittedFailure(statusCode, finalState)) return COMMITTED_FAILURE_BADGE
  if (statusCode != null) {
    if (statusCode >= 200 && statusCode < 300)
      return 'bg-green-100 text-green-800 border-green-300 dark:bg-green-900/30 dark:text-green-300 dark:border-green-700'
    if (statusCode >= 300 && statusCode < 400)
      return 'bg-blue-100 text-blue-800 border-blue-300 dark:bg-blue-900/30 dark:text-blue-300 dark:border-blue-700'
    if (statusCode >= 400 && statusCode < 500)
      return 'bg-yellow-100 text-yellow-800 border-yellow-300 dark:bg-yellow-900/30 dark:text-yellow-300 dark:border-yellow-700'
    if (statusCode >= 500)
      return 'bg-red-100 text-red-800 border-red-300 dark:bg-red-900/30 dark:text-red-300 dark:border-red-700'
  }
  return 'bg-gray-100 text-gray-800 border-gray-300 dark:bg-gray-800 dark:text-gray-300 dark:border-gray-600'
}

export function statusBadgeTooltip(
  statusCode: number | null,
  finalState: string | null | undefined,
  errorCode: string | null | undefined,
  errorLabel?: string | null
): string | null {
  if (isCommittedFailure(statusCode, finalState)) {
    const state = terminalStateLabel(finalState ?? null) || '响应未完整结束'
    return errorCode ? `${state}（${errorCode}）` : state
  }
  if (statusCode != null && statusCode >= 400) {
    const primary =
      errorLabel ||
      terminalStateLabel(finalState ?? null) ||
      `HTTP ${statusCode}`
    return errorCode && errorCode !== primary
      ? `${primary}（${errorCode}）`
      : primary
  }
  return null
}

export function statusTooltip(
  row: Pick<
    UsageLogRow,
    'statusCode' | 'finalState' | 'errorCode' | 'errorLabel'
  >,
  inFlight: boolean,
  live: Pick<ResolvedLiveMeta, 'phase' | 'attemptCount'> | null
): string | null {
  if (inFlight) {
    const phaseText = livePhaseLabel(live?.phase)
    return live?.attemptCount != null && live.attemptCount > 1
      ? `请求进行中 · ${phaseText}（第 ${live.attemptCount} 次尝试）`
      : `请求进行中 · ${phaseText}`
  }
  return statusBadgeTooltip(
    row.statusCode,
    row.finalState,
    row.errorCode,
    row.errorLabel
  )
}

export function isSuccessStatus(statusCode: number | null): boolean {
  return statusCode != null && statusCode >= 200 && statusCode < 300
}

// ---------- 在飞态（In-Flight）与稳定行键 ----------

const LIVE_PHASE_LABELS: Record<string, string> = {
  routing: '路由中',
  queued: '排队中',
  upstream: '请求中',
  retrying: '重试中',
  streaming: '输出中',
  finalizing: '收尾中',
}

const LIVE_PHASE_BADGE_STYLES: Record<string, string> = {
  routing:
    'bg-blue-100 text-blue-700 border-blue-300 dark:bg-blue-900/30 dark:text-blue-300 dark:border-blue-700',
  queued:
    'bg-slate-100 text-slate-700 border-slate-300 dark:bg-slate-900/40 dark:text-slate-300 dark:border-slate-700',
  upstream:
    'bg-cyan-100 text-cyan-800 border-cyan-300 dark:bg-cyan-900/30 dark:text-cyan-300 dark:border-cyan-700',
  retrying:
    'bg-amber-100 text-amber-800 border-amber-300 dark:bg-amber-900/30 dark:text-amber-300 dark:border-amber-700',
  streaming:
    'bg-sky-100 text-sky-700 border-sky-300 dark:bg-sky-900/30 dark:text-sky-300 dark:border-sky-700',
  finalizing:
    'bg-indigo-100 text-indigo-700 border-indigo-300 dark:bg-indigo-900/30 dark:text-indigo-300 dark:border-indigo-700',
}

const DEFAULT_LIVE_PHASE_STYLE = LIVE_PHASE_BADGE_STYLES.routing

export type ResolvedLiveMeta = {
  phase: string | null
  attemptCount: number | null
  startedAtMs: number | null
  ttftMs: number | null
  vmId: string | null
  vmCode: string | null
  accountId: string | null
  activeProvider: string | null
}

/**
 * 虚拟列表与行组件共用的稳定键：优先 `requestId`（含兼容蛇形 `request_id`），
 * 防止同一请求从 Redis 在飞临时态切换为 PG 正式记录时因 `id` 变化导致整行卸载闪烁。
 */
export function logRowKey(
  row: Pick<UsageLogRow, 'id' | 'requestId'> & { request_id?: string | null }
): string {
  const reqId = row.requestId || row.request_id
  if (reqId) return `req:${reqId}`
  if (row.id != null && String(row.id) !== '') return `id:${String(row.id)}`
  return ''
}

/** 列表展平后按稳定键去重（保留首次/最新出现项）。 */
export function dedupeUsageLogs(rows: readonly UsageLogRow[]): UsageLogRow[] {
  if (rows.length <= 1) return [...rows]
  const seen = new Set<string>()
  const out: UsageLogRow[] = []
  for (const row of rows) {
    const key = logRowKey(row)
    if (key) {
      if (seen.has(key)) continue
      seen.add(key)
    }
    out.push(row)
  }
  return out
}

/** 判定是否为进行中（在飞）请求行。 */
export function isInFlightLog(
  row: Pick<UsageLogRow, 'in_flight' | 'inFlight' | 'statusCode' | '_live'>
): boolean {
  if (row.in_flight === true || row.inFlight === true) return true
  if (row.in_flight === false || row.inFlight === false) return false
  return row.statusCode == null && row._live != null
}

function finiteNumberOrNull(value: unknown): number | null {
  if (typeof value !== 'number' || !Number.isFinite(value)) return null
  return value
}

/** 解析在飞请求的实时元数据（兼容蛇形与驼峰字段）。 */
export function resolveLiveMeta(
  row: Pick<
    UsageLogRow,
    | 'createdAt'
    | 'attemptCount'
    | 'ttftMs'
    | 'vmId'
    | 'vmCode'
    | 'accountId'
    | '_live'
  >
): ResolvedLiveMeta {
  const live = row._live
  const rawPhase = typeof live?.phase === 'string' ? live.phase.trim() : ''
  const attemptCount =
    finiteNumberOrNull(live?.attempt_count) ??
    finiteNumberOrNull(live?.attemptCount) ??
    finiteNumberOrNull(row.attemptCount)
  const rawStarted = live?.started_at ?? live?.startedAt
  let startedAtMs: number | null = null
  if (
    typeof rawStarted === 'number' &&
    Number.isFinite(rawStarted) &&
    rawStarted > 0
  ) {
    startedAtMs = rawStarted < 1e12 ? rawStarted * 1000 : rawStarted
  } else if (typeof rawStarted === 'string' && rawStarted) {
    const parsed = Date.parse(rawStarted)
    if (Number.isFinite(parsed)) startedAtMs = parsed
  } else if (row.createdAt) {
    const parsed = Date.parse(row.createdAt)
    if (Number.isFinite(parsed)) startedAtMs = parsed
  }
  const ttftMs =
    finiteNumberOrNull(row.ttftMs) ??
    finiteNumberOrNull(live?.ttft_ms) ??
    finiteNumberOrNull(live?.ttftMs)
  const vmId = live?.vm_id ?? live?.vmId ?? row.vmId ?? null
  const vmCode = live?.vm_code ?? live?.vmCode ?? null
  const accountId = live?.account_id ?? live?.accountId ?? row.accountId ?? null
  const activeProvider = live?.active_provider ?? live?.activeProvider ?? null
  return {
    phase: rawPhase || null,
    attemptCount,
    startedAtMs,
    ttftMs,
    vmId,
    vmCode,
    accountId,
    activeProvider,
  }
}

export function livePhaseLabel(phase: string | null | undefined): string {
  if (!phase) return '进行中'
  const key = phase.trim().toLowerCase()
  return LIVE_PHASE_LABELS[key] ?? phase
}

export function livePhaseBadgeClass(phase: string | null | undefined): string {
  if (!phase) return DEFAULT_LIVE_PHASE_STYLE
  return (
    LIVE_PHASE_BADGE_STYLES[phase.trim().toLowerCase()] ??
    DEFAULT_LIVE_PHASE_STYLE
  )
}

/** 在飞请求当前尝试节点展示名：优先槽位短编号。 */
export function liveProviderName(row: UsageLogRow): string {
  const live = resolveLiveMeta(row)
  if (live.vmCode) return live.vmCode
  if (row.vmCode && (!live.vmId || live.vmId === row.vmId)) return row.vmCode
  if (live.activeProvider) return live.activeProvider
  if (live.vmId && live.vmId === row.vmId && row.vmName) return row.vmName
  if (live.vmId) {
    return slotCodeFromLog({ vmId: live.vmId })
  }
  if (row.vmName || row.vmId || row.providerName) {
    return slotCodeFromLog({
      vmCode: row.vmCode,
      vmId: row.vmId,
      vmName: row.vmName,
      providerName: row.providerName,
    })
  }
  if (live.accountId) return live.accountId
  const last = finalChainItem(row.providerChain ?? [])
  if (last) return chainItemName(last)
  return '调度中...'
}

// ---------- 相对时间 ----------

/** hub `common.relativeTimeShort`：刚刚 / N秒前 / N分前 / … / N年前。 */
export function formatShortDistance(date: Date, now: Date): string {
  if (Number.isNaN(date.getTime())) return '-'
  if (date > now) return '刚刚'
  const seconds = Math.floor((now.getTime() - date.getTime()) / 1000)
  const minutes = Math.floor(seconds / 60)
  const hours = Math.floor(minutes / 60)
  const days = Math.floor(hours / 24)
  if (days >= 365) return `${Math.floor(days / 365)}年前`
  if (days >= 30) return `${Math.floor(days / 30)}月前`
  if (days >= 7) return `${Math.floor(days / 7)}周前`
  if (days > 0) return `${days}天前`
  if (hours > 0) return `${hours}时前`
  if (minutes > 0) return `${minutes}分前`
  if (seconds > 0) return `${seconds}秒前`
  return '刚刚'
}

// ---------- 缓存 ----------

/**
 * 缓存写入按 TTL 拆分（表格 tooltip / 详情计费行共用）。
 * 有 5m/1h 明细就用明细；只有合计时按 `cacheTtlApplied` 归到一侧。
 */
export function cacheWriteSplit(input: {
  total: number | null
  fiveM: number
  oneH: number
  ttl: CacheTtlApplied
}): { fiveM: number; oneH: number } {
  return {
    fiveM:
      input.fiveM > 0
        ? input.fiveM
        : input.ttl !== '1h'
          ? (input.total ?? 0)
          : 0,
    oneH:
      input.oneH > 0 ? input.oneH : input.ttl === '1h' ? (input.total ?? 0) : 0,
  }
}

/**
 * 缓存写入费用拆分。后端只给合计 `cacheCreation`：`mixed` 按 token 占比分摊，
 * `1h` 全归 1h，其余归 5m（hub `resolveCacheCreationSplit` 的 legacy 分支）。
 */
export function cacheCostSplit(
  cost: number | null,
  tokens: { fiveM: number; oneH: number },
  ttl: CacheTtlApplied
): { fiveM: number; oneH: number } {
  if (cost == null || cost <= 0) return { fiveM: 0, oneH: 0 }
  if (ttl === 'mixed') {
    const sum = tokens.fiveM + tokens.oneH
    if (sum <= 0) return { fiveM: cost, oneH: 0 }
    const fiveM = (cost * tokens.fiveM) / sum
    return { fiveM, oneH: cost - fiveM }
  }
  if (ttl === '1h') return { fiveM: 0, oneH: cost }
  return { fiveM: cost, oneH: 0 }
}

/** 单价 `@ $x / 1M`：金额 × 1e6 / token 数，两位小数；无 token 返回 null。 */
export function unitPricePerMillion(
  amount: number,
  tokens: number
): string | null {
  if (!(tokens > 0) || !(amount > 0)) return null
  return ((amount * 1e6) / tokens).toFixed(2)
}

/** 实际缓存率 = 读取 / (输入 + 读取 + 写入)，0-1；无输入侧 token 返回 null。 */
export function actualCacheRate(row: UsageLogRow): number | null {
  const total =
    row.inputTokens +
    row.cacheReadInputTokens +
    (row.cacheCreationInputTokens ?? 0)
  return total > 0 ? row.cacheReadInputTokens / total : null
}

export type CacheReadTokenTier =
  | 'none'
  | 'low'
  | 't100k'
  | 't200k'
  | 't300k'
  | 't400k'
  | 't500k'
  | 't750k'
  | 't1m'
  | 't2m'

export interface CacheReadTokenStyle {
  tier: CacheReadTokenTier
  className: string
  label: string
}

const CACHE_READ_TOKEN_STYLES: Record<CacheReadTokenTier, CacheReadTokenStyle> =
  {
    none: {
      tier: 'none',
      label: '0',
      className: 'text-muted-foreground',
    },
    low: {
      tier: 'low',
      label: '<100K',
      className: 'text-foreground/80',
    },
    t100k: {
      tier: 't100k',
      label: '100K+',
      className: 'text-teal-600 dark:text-teal-400',
    },
    t200k: {
      tier: 't200k',
      label: '200K+',
      className: 'text-sky-600 dark:text-sky-400 font-medium',
    },
    t300k: {
      tier: 't300k',
      label: '300K+',
      className: 'text-indigo-600 dark:text-indigo-400 font-medium',
    },
    t400k: {
      tier: 't400k',
      label: '400K+',
      className: 'text-amber-600 dark:text-amber-400 font-semibold',
    },
    t500k: {
      tier: 't500k',
      label: '500K+',
      className: 'text-orange-600 dark:text-orange-400 font-semibold',
    },
    t750k: {
      tier: 't750k',
      label: '750K+',
      className: 'text-rose-600 dark:text-rose-400 font-semibold',
    },
    t1m: {
      tier: 't1m',
      label: '1M+',
      className:
        'text-fuchsia-700 dark:text-fuchsia-300 font-bold rounded bg-fuchsia-100/75 px-1 dark:bg-fuchsia-950/55',
    },
    t2m: {
      tier: 't2m',
      label: '2M+',
      className:
        'text-purple-800 dark:text-purple-200 font-bold rounded bg-purple-100/85 px-1 ring-1 ring-purple-400/50 dark:bg-purple-950/70 dark:ring-purple-500/50',
    },
  }

/** 按缓存读取 token 数量返回单调递进的视觉档位（SSOT）。 */
export function cacheReadTokenTier(
  tokens: number | null | undefined
): CacheReadTokenTier {
  if (tokens == null || !Number.isFinite(tokens) || tokens <= 0) return 'none'
  if (tokens < 100_000) return 'low'
  if (tokens < 200_000) return 't100k'
  if (tokens < 300_000) return 't200k'
  if (tokens < 400_000) return 't300k'
  if (tokens < 500_000) return 't400k'
  if (tokens < 750_000) return 't500k'
  if (tokens < 1_000_000) return 't750k'
  if (tokens < 2_000_000) return 't1m'
  return 't2m'
}

/** 返回缓存读取 token 档位、可读标签及高对比度（明暗双主题 AA）样式类。 */
export function cacheReadTokenStyle(
  tokens: number | null | undefined
): CacheReadTokenStyle {
  return CACHE_READ_TOKEN_STYLES[cacheReadTokenTier(tokens)]
}

/** 返回缓存读取 token 对应的 Tailwind 颜色样式类。 */
export function cacheReadTokenClass(tokens: number | null | undefined): string {
  return cacheReadTokenStyle(tokens).className
}

/**
 * 面板展示用「实际输入 Token」：包含未缓存输入、缓存写入、缓存读取，
 * 以及后端从上游原始 usage 还原的注入提示词 token（仅展示，不动计费）。
 */
export function displayInputTokens(
  row: Pick<
    UsageLogRow,
    | 'inputTokens'
    | 'cacheCreationInputTokens'
    | 'cacheReadInputTokens'
    | 'actualInputTokens'
  >
): number {
  const fromBilled =
    (row.inputTokens || 0) +
    (row.cacheCreationInputTokens ?? 0) +
    (row.cacheReadInputTokens || 0)
  const fromUpstream =
    typeof row.actualInputTokens === 'number' &&
    Number.isFinite(row.actualInputTokens)
      ? Math.max(0, row.actualInputTokens)
      : 0
  return Math.max(fromBilled, fromUpstream)
}

/** 面板展示用「总令牌数」：在计费 totalTokens 与实际加载总输入 + 输出之间取大值。 */
export function displayTotalTokens(
  row: Pick<
    UsageLogRow,
    | 'totalTokens'
    | 'inputTokens'
    | 'outputTokens'
    | 'cacheCreationInputTokens'
    | 'cacheReadInputTokens'
    | 'actualInputTokens'
  >
): number {
  const billedTotal =
    typeof row.totalTokens === 'number' && Number.isFinite(row.totalTokens)
      ? Math.max(0, row.totalTokens)
      : 0
  return Math.max(
    billedTotal,
    displayInputTokens(row) + (row.outputTokens || 0)
  )
}

// ---------- 倍率 / 特殊开关 ----------

/** 分组倍率 ≠ 1 才显示；返回有限数或 null。 */
export function effectiveMultiplier(value: number | null): number | null {
  return value != null && Number.isFinite(value) && value > 0 && value !== 1
    ? value
    : null
}

/** fast：Anthropic speed=fast 或 OpenAI service_tier=priority/fast。 */
export function hasFastMode(row: UsageLogRow): boolean {
  return (
    row.speed === 'fast' ||
    row.serviceTier === 'priority' ||
    row.serviceTier === 'fast'
  )
}

const MULTIPLIER_UP =
  'bg-orange-50 text-orange-700 border-orange-200 dark:bg-orange-950/30 dark:text-orange-300 dark:border-orange-800'
const MULTIPLIER_DOWN =
  'bg-green-50 text-green-700 border-green-200 dark:bg-green-950/30 dark:text-green-300 dark:border-green-800'

export function multiplierBadgeClass(multiplier: number): string {
  return multiplier > 1 ? MULTIPLIER_UP : MULTIPLIER_DOWN
}

// ---------- 模型 ----------

const GEMINI_MODEL_PREFIX_RE = /^gemini-/i
const GEMINI_PAREN_EFFORT_RE = /\(([^()]+)\)$/
const GEMINI_TIER_SUFFIX_RE =
  /-(minimal|low|medium|high|xhigh|extra-high|extra_high|max|ultra)$/i

function normalizeGeminiTierToken(raw: string): string | null {
  const s = raw
    .trim()
    .toLowerCase()
    .replace(/^thinking_level_/, '')
  if (!s) return null
  if (s === 'none' || s === 'off' || s === 'disabled' || s === '0')
    return 'none'
  if (s === 'minimal' || s === 'min') return 'minimal'
  if (s === 'low') return 'low'
  if (s === 'medium' || s === 'med' || s === 'auto' || s === 'adaptive')
    return 'medium'
  if (s === 'high') return 'high'
  if (
    s === 'xhigh' ||
    s === 'extra_high' ||
    s === 'extra-high' ||
    s === 'max' ||
    s === 'ultra'
  )
    return 'xhigh'
  if (/^\d+$/.test(s)) {
    const n = Number(s)
    if (n === 0) return 'none'
    if (n <= 1024) return 'minimal'
    if (n <= 4096) return 'low'
    if (n <= 12288) return 'medium'
    if (n <= 24576) return 'high'
    return 'xhigh'
  }
  return null
}

function parseGeminiModelForAudit(
  raw: string
): { base: string; effort: string | null } | null {
  let work = raw.trim().split('/').filter(Boolean).pop() ?? ''
  if (!work) return null
  work = work.replace(/\[1m\]$/i, '').toLowerCase()
  if (!GEMINI_MODEL_PREFIX_RE.test(work)) return null
  let effort: string | null = null
  const paren = GEMINI_PAREN_EFFORT_RE.exec(work)
  if (paren && paren.index > 0) {
    const parsed = normalizeGeminiTierToken(paren[1])
    if (parsed) {
      effort = parsed
      work = work.slice(0, paren.index)
    }
  }
  work = work.replace(/-thinking$/i, '')
  const suffix = GEMINI_TIER_SUFFIX_RE.exec(work)
  if (suffix && suffix.index > 0) {
    if (!effort) effort = normalizeGeminiTierToken(suffix[1])
    work = work.slice(0, suffix.index)
  }
  work = work.replace(/-thinking$/i, '')
  if (work === 'gemini-4-helium') work = 'gemini-helium'
  return { base: work, effort }
}

/**
 * Gemini 请求通常带思考档位后缀（如 `gemini-4-neon-high` / `gemini-4-neon(high)`），
 * 上游 `modelVersion` 只回显基础模型名（`gemini-4-neon`）。基础模型一致且未出现显式
 * 档位冲突（如 `high` 降成 `low`）时视为同一模型，不作为响应模型不一致告警。
 */
export function isGeminiTierEquivalentModel(
  requested: string | null | undefined,
  actual: string | null | undefined
): boolean {
  if (!requested || !actual) return false
  const norm = (m: string) =>
    (m.trim().split('/').filter(Boolean).pop() ?? '')
      .replace(/\[1m\]$/i, '')
      .toLowerCase()
  const normReq = norm(requested)
  const normAct = norm(actual)
  if (normReq === normAct) return true
  const reqGemini = parseGeminiModelForAudit(normReq)
  const actGemini = parseGeminiModelForAudit(normAct)
  if (!reqGemini || !actGemini || reqGemini.base !== actGemini.base)
    return false
  return (
    !reqGemini.effort ||
    !actGemini.effort ||
    reqGemini.effort === actGemini.effort
  )
}

export type ModelAuditDisplay = {
  /** 列表主显示 / 计费模型。 */
  primaryBillingModel: string | null
  hasRedirect: boolean
  hasActualMismatch: boolean
  secondaryActualModel: string | null
  effectiveRequestModel: string | null
}

/**
 * hub `resolveModelAuditDisplay`，计费口径固定为「重定向后」：vm2api 的
 * `model` 就是计价用的生效模型（`requested_model` 是客户端原值）。
 */
export function resolveModelAuditDisplay(row: {
  originalModel: string | null
  model: string | null
  actualResponseModel: string | null
}): ModelAuditDisplay {
  const effectiveRequestModel = row.model ?? row.originalModel
  const hasActualMismatch = Boolean(
    row.actualResponseModel &&
    effectiveRequestModel &&
    row.actualResponseModel !== effectiveRequestModel &&
    !isGeminiTierEquivalentModel(effectiveRequestModel, row.actualResponseModel)
  )
  return {
    primaryBillingModel: effectiveRequestModel,
    hasRedirect: Boolean(
      row.originalModel &&
      row.model &&
      row.originalModel !== row.model &&
      !isGeminiTierEquivalentModel(row.originalModel, row.model)
    ),
    hasActualMismatch,
    secondaryActualModel: hasActualMismatch ? row.actualResponseModel : null,
    effectiveRequestModel,
  }
}

// ---------- 思考强度 ----------

const THINKING_EFFORT_BADGE_STYLES: Record<string, string> = {
  none: 'border-zinc-200 bg-zinc-50 text-zinc-600 dark:border-zinc-700 dark:bg-zinc-900/40 dark:text-zinc-300',
  minimal:
    'border-stone-200 bg-stone-50 text-stone-700 dark:border-stone-700 dark:bg-stone-900/40 dark:text-stone-300',
  auto: 'border-sky-300 bg-gradient-to-r from-cyan-50 via-sky-50 to-indigo-50 text-sky-800 dark:border-sky-700 dark:from-cyan-950/40 dark:via-sky-950/40 dark:to-indigo-950/40 dark:text-sky-200',
  low: 'border-slate-200 bg-slate-50 text-slate-700 dark:border-slate-700 dark:bg-slate-900/40 dark:text-slate-300',
  medium:
    'border-amber-200 bg-amber-50 text-amber-700 dark:border-amber-800 dark:bg-amber-950/30 dark:text-amber-300',
  high: 'border-rose-200 bg-rose-50 text-rose-700 dark:border-rose-800 dark:bg-rose-950/30 dark:text-rose-300',
  // xhigh 介于 high 与 max 之间，独立样式维持强度等级的视觉顺序。
  xhigh:
    'border-red-200 bg-red-50 text-red-700 dark:border-red-800 dark:bg-red-950/30 dark:text-red-300',
  max: 'border-red-300 bg-red-100 text-red-800 dark:border-red-700 dark:bg-red-950/40 dark:text-red-200',
  ultra:
    'border-purple-300 bg-purple-100 text-purple-800 dark:border-purple-700 dark:bg-purple-950/40 dark:text-purple-200',
}

const DEFAULT_EFFORT_STYLE =
  'border-muted-foreground/20 bg-muted/40 text-muted-foreground dark:border-muted-foreground/30 dark:bg-muted/20'

export function thinkingEffortBadgeClass(effort: string): string {
  return (
    THINKING_EFFORT_BADGE_STYLES[effort.trim().toLowerCase()] ??
    DEFAULT_EFFORT_STYLE
  )
}

export type ThinkingEffortDisplayInfo = {
  /** 客户端传入（或默认补齐）的思考强度。 */
  requested: string
  /** 实际发往槽位/上游的思考强度；未映射或未知时等于 requested。 */
  actual: string
  /** 展示文本：一致时为单值（如 xhigh），映射/夹紧时为「传入/实际」（如 ultra/xhigh）。 */
  label: string
  /** 徽标着色使用的强度等级（以实际生效强度为准）。 */
  badgeEffort: string
  /** 是否发生了传入强度与实际强度的映射/夹紧。 */
  isMapped: boolean
}

function cleanEffortToken(raw: string | null | undefined): string {
  return typeof raw === 'string' ? raw.trim().toLowerCase() : ''
}

/**
 * 解析日志中的「传入强度 / 实际强度」展示语义：
 * 1. 优先使用后端记录的 `actualReasoningEffort`；
 * 2. 历史行缺该字段且未显式关闭思考（`none`）时，若 `actualResponseModel` 带显式
 *    Gemini 档位后缀（如 `gemini-4-hydrogen-xhigh`、`gemini-4-carbon-high`），回退提取；
 * 3. 二者不同时展示 `requested/actual`（如 `ultra/xhigh`、`ultra/high`），并按实际强度着色。
 */
export function resolveThinkingEffortDisplay(row: {
  reasoningEffort: string | null | undefined
  actualReasoningEffort?: string | null | undefined
  actualResponseModel?: string | null | undefined
}): ThinkingEffortDisplayInfo | null {
  let requested = cleanEffortToken(row.reasoningEffort)
  const explicitActual = cleanEffortToken(row.actualReasoningEffort)
  if (!requested && !explicitActual) return null

  let actual = explicitActual
  if (!actual && requested && requested !== 'none' && row.actualResponseModel) {
    const parsed = parseGeminiModelForAudit(row.actualResponseModel)
    if (parsed?.effort) actual = parsed.effort
  }
  if (!actual) actual = requested
  if (!requested) requested = actual

  const isMapped = requested !== actual
  return {
    requested,
    actual,
    label: isMapped ? `${requested}/${actual}` : actual,
    badgeEffort: actual,
    isMapped,
  }
}

// ---------- 供应商链 ----------

const STICKY_SELECTION_REASONS = new Set([
  'sticky',
  'session_hit',
  'session_hit_after_wait',
  'session_stand_in_hit',
])

export function isStickySelectionReason(
  reason: string | null | undefined
): boolean {
  return reason != null && STICKY_SELECTION_REASONS.has(reason)
}

const SELECTION_REASON_LABELS: Record<string, string> = {
  sticky: '粘性会话',
  session_hit: '粘性会话',
  session_hit_after_wait: '粘性会话（排队后命中）',
  session_stand_in_hit: '粘性会话（替代节点）',
  'sticky-spill': '粘性溢出',
  'family-affinity': '家族亲和',
  'device-affinity': '设备 / machine 所在 VM',
  'priority-load': '优先级负载',
  'seat-held': '占用会话占位',
  balanced: '平衡',
  fill: '填充',
  queued: '排队授予',
  peek: '单候选',
  failover: '故障切换',
  'rust-scheduler': 'Rust 调度器',
  cooldown_fallback: '冷却兜底',
  // 预调度之前的轮询策略已删除，但 request_attempts 里的历史行仍带这两个值。
  'round-robin': '轮询',
  'weighted-round-robin': '加权轮询',
}

export function selectionReasonLabel(reason: string | null): string | null {
  if (!reason) return null
  return SELECTION_REASON_LABELS[reason] ?? reason
}

const TERMINAL_STATE_LABELS: Record<string, string> = {
  verified: '成功',
  success: '成功',
  started: '已启动',
  incomplete: '响应未完整结束',
  transport_error: '传输错误',
  cancelled: '已取消',
  exhausted: '候选耗尽',
  rejected: '被拒绝',
  failed_retryable: '可重试失败',
  upstream_error: '上游错误',
  policy_blocked: '策略拦截',
  refusal_device: '设备风控拦截',
  refusal_session: '会话风控拦截',
  error: '错误',
  unknown: '未知',
}

export function terminalStateLabel(state: string | null): string | null {
  if (!state) return null
  return TERMINAL_STATE_LABELS[state] ?? state
}

const STOP_REASON_LABELS: Record<string, string> = {
  end_turn: '正常结束 (end_turn)',
  tool_use: '工具调用 (tool_use)',
  max_tokens: '达到最大长度 (max_tokens)',
  stop_sequence: '命中停止词 (stop_sequence)',
  completed: '已完成 (completed)',
  incomplete: '未完整结束 (incomplete)',
  STOP: '正常结束 (STOP)',
  MAX_TOKENS: '达到最大长度 (MAX_TOKENS)',
}

export function stopReasonLabel(reason: string | null): string | null {
  if (!reason) return null
  return STOP_REASON_LABELS[reason] ?? reason
}

const VIA_LABELS: Record<string, string> = {
  'go-worker-pool': 'Go 调度池 (go-worker-pool)',
  'rust-kernel': 'Rust 内核 (rust-kernel)',
  'crag-kernel': 'CRAG 内核 (crag-kernel)',
  'crag-uds': 'CRAG 内核 (crag-uds)',
  'codex-uds': 'Codex 内核 (codex-uds)',
  'api-direct': 'API 直连 (api-direct)',
  craggemini: 'CRAGGemini (craggemini)',
  'crag-gemini': 'CRAGGemini (crag-gemini)',
  gemini_api_key: 'Gemini API Key (gemini_api_key)',
  'codex-search': 'Codex 搜索 (codex-search)',
  'codex-images': 'Codex 图像 (codex-images)',
  jev: '风控审核 (jev)',
  'hard-regex': '硬规则拦截 (hard-regex)',
  'refusal-guard': '拒答守护 (refusal-guard)',
  'distill-detect': '蒸馏检测 (distill-detect)',
}

export function viaLabel(via: string | null): string | null {
  if (!via) return null
  return VIA_LABELS[via] ?? via
}

/**
 * 日志表/链条的槽位短编号（SSOT）：
 * 优先后端 `vmCode`（`vm-a-01` / `vm-c-01` / `g-01`），
 * 缺失时规范化 `vmId`（去除冗余 `gemini:gemini-` 前缀），或回落 `vmName` / `vmId` / `providerName`。
 */
export function slotCodeFromLog(input: {
  vmCode?: string | null
  vmId?: string | null
  vmName?: string | null
  providerName?: string | null
}): string {
  const code = String(input.vmCode || '').trim()
  if (code) return code
  const vmId = String(input.vmId || '').trim()
  const vmName = String(input.vmName || '').trim()
  if (vmName) {
    const parsedName = parseSlotCode(vmName)
    if (parsedName && parsedName.prefix !== 'vm') return parsedName.code
    return vmName.replace(/^gemini:(?=gemini-)/i, '')
  }
  if (vmId) {
    const parsedId = parseSlotCode(vmId)
    if (parsedId && parsedId.prefix !== 'vm') return parsedId.code
    return vmId.replace(/^gemini:(?=gemini-)/i, '')
  }
  return String(input.providerName || '').trim() || '未知'
}

/**
 * 客户端会话的显示文字。Gemini 请求没带会话时库里为空，这里显示「第三方」；
 * 其它平台返回 null。它不是可筛选的 id，链接只用 `clientSessionId`。
 */
export function clientSessionLabel(
  row: Pick<UsageLogRow, 'clientSessionId' | 'vmId' | 'model' | 'originalModel'>
): string | null {
  if (row.clientSessionId) return row.clientSessionId
  const isGemini =
    row.vmId?.startsWith('gemini:') ||
    /^(models\/)?(gemini|anti-claude-|ag-)/i.test(
      row.originalModel ?? row.model ?? ''
    )
  return isGemini ? '第三方' : null
}

/** 按槽位编号前缀返回平台色点样式，供日志表紧凑区分 Claude / Codex / Gemini。 */
export function providerDotClass(
  code: string | null | undefined
): string | null {
  const s = String(code || '')
    .trim()
    .toLowerCase()
  if (!s) return null
  if (s.startsWith('vm-a-')) return 'bg-[color:var(--tier-pro-solid)]'
  if (s.startsWith('vm-c-') || s.startsWith('vm-codex-')) {
    return 'bg-[color:var(--tier-codex-solid)]'
  }
  if (/^g-\d+/.test(s) || s.startsWith('gemini')) {
    return 'bg-[color:var(--tier-gemini-solid)]'
  }
  return null
}

export type ChainItemStatus = 'success' | 'failure' | 'pending'

/** 已提交给下游或上游 2xx = 成功；上游 ≥400 或终态非成功 = 失败；其余待定。 */
export function chainItemStatus(item: ProviderChainItem): ChainItemStatus {
  if (item.downstreamCommitted) return 'success'
  if (item.upstreamStatus != null) {
    return isSuccessStatus(item.upstreamStatus) ? 'success' : 'failure'
  }
  if (item.terminalState && OK_FINAL_STATES.has(item.terminalState)) {
    return 'success'
  }
  if (item.terminalState) return 'failure'
  return 'pending'
}

/** 尝试的展示名（仅槽位编号）：vmCode → vmName → 槽位 id → 账号。 */
export function chainItemName(item: ProviderChainItem): string {
  return slotCodeFromLog(item)
}

/** 最终服务方：已提交下游的那次，否则最后一次。 */
export function finalChainItem(
  chain: readonly ProviderChainItem[]
): ProviderChainItem | null {
  for (let i = chain.length - 1; i >= 0; i--) {
    if (chain[i].downstreamCommitted) return chain[i]
  }
  return chain.length ? chain[chain.length - 1] : null
}

/** 行级虚拟机编号：优先最终尝试的编号 → 行上的编号/名称 → 未知。 */
export function finalProviderName(row: UsageLogRow): string {
  const last = finalChainItem(row.providerChain ?? [])
  if (last) {
    if (last.vmCode) return last.vmCode
    if (row.vmCode && (!last.vmId || last.vmId === row.vmId)) return row.vmCode
    return chainItemName(last)
  }
  return slotCodeFromLog(row)
}

/** Aggregate measured scheduling time across every attempt, including failed retries.
 * Older Rust rows omit waitMs and store the inclusive total in schedulingMs.
 */
export function chainTimings(chain: readonly ProviderChainItem[]) {
  const timings = chain.map((item) => {
    const wait = measuredNonNeg(item.waitMs)
    const queue = measuredNonNeg(item.queueWaitMs)
    const scheduling = measuredNonNeg(item.schedulingMs)
    if (wait == null) {
      return {
        waitMs: scheduling ?? queue,
        queueWaitMs: queue,
        schedulingMs:
          scheduling != null && queue != null && scheduling >= queue
            ? scheduling - queue
            : null,
      }
    }
    return { waitMs: wait, queueWaitMs: queue, schedulingMs: scheduling }
  })
  const sum = (key: 'waitMs' | 'queueWaitMs' | 'schedulingMs') => {
    if (!timings.length || timings.some((t) => t[key] == null)) return null
    return timings.reduce((total, t) => total + t[key]!, 0)
  }
  return {
    waitMs: sum('waitMs'),
    queueWaitMs: sum('queueWaitMs'),
    schedulingMs: sum('schedulingMs'),
  }
}

/** Actual queue residence across retries; missing measurements stay unknown. */
export function queueWaitMs(
  chain: readonly ProviderChainItem[]
): number | null {
  return chainTimings(chain).queueWaitMs
}

// ---------- 延迟分解 ----------

export type LatencySegment = {
  key:
    | 'wait'
    | 'scheduling'
    | 'prefill'
    | 'tokenWait'
    | 'generation'
    | 'finalization'
  label: string
  ms: number
  percent: number
  color: string
}

function measuredNonNeg(n: number | null | undefined): number | null {
  return n != null && Number.isFinite(n) && n >= 0 ? n : null
}

/**
 * 排队 → 上游响应等待（至 TTFB）→ 首 Token 等待（TTFB→TTFT）→ 内容输出 → 收尾。
 * 生成段只用实测 `generationMs`，终点 = firstByteMs + generationMs；
 * 缺窗口不把总耗时减 TTFT 当成生成。越界的排队只丢该段。
 */
export function latencySegments(input: {
  waitMs: number | null
  queueWaitMs?: number | null
  schedulingMs?: number | null
  firstByteMs: number | null
  ttftMs: number | null
  generationMs: number | null
  durationMs: number | null
}): LatencySegment[] | null {
  const durationMs = measuredNonNeg(input.durationMs)
  if (durationMs == null || durationMs <= 0) return null

  const firstByteMs = measuredNonNeg(input.firstByteMs)
  const ttftMs = measuredNonNeg(input.ttftMs)
  const generationMs = measuredNonNeg(input.generationMs)
  const waitMs = measuredNonNeg(input.waitMs)

  if (firstByteMs != null && firstByteMs > durationMs) return null
  if (ttftMs != null && ttftMs > durationMs) return null
  if (firstByteMs != null && ttftMs != null && ttftMs < firstByteMs) return null

  const cap = firstByteMs ?? ttftMs
  const queue = measuredNonNeg(input.queueWaitMs)
  const scheduling = measuredNonNeg(input.schedulingMs)
  const measuredWait =
    waitMs ?? (queue != null && scheduling != null ? queue + scheduling : null)
  const wait =
    measuredWait != null && cap != null && measuredWait <= cap
      ? measuredWait
      : 0
  const split =
    queue != null &&
    scheduling != null &&
    Math.abs(queue + scheduling - wait) <= 1
  const prefill = firstByteMs != null ? firstByteMs - wait : 0
  const tokenWait =
    firstByteMs != null && ttftMs != null
      ? ttftMs - firstByteMs
      : firstByteMs == null && ttftMs != null
        ? ttftMs - wait
        : 0

  let generation = 0
  let finalization = 0
  const windowMs =
    generationMs != null && generationMs > 0 ? generationMs : null
  if (firstByteMs != null && windowMs != null) {
    const endMs = firstByteMs + windowMs
    if (
      endMs <= durationMs &&
      (ttftMs == null || (ttftMs >= firstByteMs && ttftMs <= endMs))
    ) {
      const visibleStart = ttftMs != null ? ttftMs : firstByteMs
      generation = endMs - visibleStart
      finalization = durationMs - endMs
    }
  }

  const generationLabel =
    firstByteMs != null && ttftMs != null ? '内容输出' : '上游输出时间'
  const parts: Array<[LatencySegment['key'], string, number, string]> = [
    ['scheduling', '调度与容量等待', split ? scheduling : 0, 'bg-indigo-500'],
    [
      'wait',
      split ? '排队等待' : '调度与排队（未拆分）',
      split ? queue : wait,
      'bg-blue-500',
    ],
    ['prefill', '上游响应等待', prefill, 'bg-sky-500'],
    ['tokenWait', '首 Token 等待', tokenWait, 'bg-violet-500'],
    ['generation', generationLabel, generation, 'bg-emerald-500'],
    ['finalization', '收尾', finalization, 'bg-slate-400'],
  ]
  if (parts.every(([, , ms]) => ms <= 0)) return null
  return parts.map(([key, label, ms, color]) => ({
    key,
    label,
    ms,
    percent: (ms / durationMs) * 100,
    color,
  }))
}

/** 条宽：真实占比，非零段至少 3%，免得 1ms 段塌成 0 宽却仍出现在图例里。 */
export function segmentWidth(segment: LatencySegment): number {
  return segment.ms > 0 ? Math.max(segment.percent, 3) : 0
}
