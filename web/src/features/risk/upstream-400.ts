import type { HardRulesPolicy, RiskAuditPolicy } from '@/types/panel-routing'

/**
 * Mirrors `UPSTREAM_400_CATEGORIES` in `vm2-risk/src/upstream.rs`.
 */
export const UPSTREAM_400_CATEGORY_LABELS: Record<string, string> = {
  // Cleaned / Excluded (do NOT block caller session or device)
  auto_mode_classifier: '自动模式分类器侧请求',
  gateway_local: '网关/内核本地前置拒绝',
  account_disabled: '上游账号/组织被禁用或受限',
  auth_credential: '上游凭据或鉴权失效',
  upstream_overloaded: '上游过载或瞬时容量抖动',
  billing_credit: '上游账号余额或额度不足',
  model_unavailable: '上游模型不可用或无权限',
  context_too_long: '上下文或 Token 超限',
  state_reference_invalid: '会话/响应引用 ID 已失效',
  encrypted_content_invalid: '加密推理内容校验失败',
  advisor_result_invalid: 'Advisor 工具结果不可回放',
  required_beta_missing: '缺少必需的 Beta 请求头',
  capability_unsupported: '模型不支持该输入或能力',
  unknown: '其他上游 400 请求错误',

  // Blocked (escalates 10m -> 30m -> 1440m -> permanent for policy refusals, or 10m replay cooldown)
  policy_refusal: '上游内容/使用政策拒答',
  third_party_client: '第三方客户端计费拒绝',
  tool_pair_broken: '工具调用历史配对损坏',
  thinking_history_broken: 'Thinking/推理签名或配置损坏',
  search_or_cache_invalid: '搜索加密块或缓存标记非法',
  media_invalid: '图片/文档附件超限或损坏',
  message_structure_invalid: '消息角色或空内容结构损坏',
  tool_schema_invalid: '工具 Schema 或参数校验失败',
  beta_or_header_invalid: 'Beta 请求头或采样参数非法',
}

/**
 * Mirrors `GEMINI_UPSTREAM_UNSUPPORTED_EXTRA_CATEGORIES` in `vm2-risk/src/upstream.rs`.
 */
export const GEMINI_UPSTREAM_UNSUPPORTED_CATEGORY_LABELS: Record<
  string,
  string
> = {
  acp_builtin_tool_denied: '上游拒绝内置工具调用',
  payload_too_large: '上游拒绝超大请求负载',
  unprocessable_entity: '上游无法处理请求语义',
}

export const DEFAULT_SESSION_BLOCK_MINUTES = 10
export const DEFAULT_BAN_STEPS = [10, 30, 1440, 0] as const
export const DEFAULT_UPSTREAM_400_SIMILARITY_THRESHOLD = 95
export const UPSTREAM_400_SIMILARITY_MIN = 60
export const UPSTREAM_400_SIMILARITY_MAX = 100
export const UPSTREAM_400_SIMILARITY_PRESETS = [80, 85, 90, 95, 100] as const

export const DEFAULT_HIGH_RISK_MAX_RPM = 20
export const HIGH_RISK_MAX_RPM_MIN = 1
export const HIGH_RISK_MAX_RPM_MAX = 100_000
export const DEFAULT_HIGH_RISK_RPM_WINDOW_SEC = 60
export const HIGH_RISK_RPM_WINDOW_MIN = 1
export const HIGH_RISK_RPM_WINDOW_MAX = 3_600

export function validateUpstream400SimilarityThreshold(value: number): boolean {
  return (
    Number.isInteger(value) &&
    value >= UPSTREAM_400_SIMILARITY_MIN &&
    value <= UPSTREAM_400_SIMILARITY_MAX
  )
}

export function resolveUpstream400SimilarityThreshold(
  value?: number | null
): number {
  const n = Number(value)
  return validateUpstream400SimilarityThreshold(n)
    ? n
    : DEFAULT_UPSTREAM_400_SIMILARITY_THRESHOLD
}

export function validateHighRiskRpmConfig(
  maxRpm: number,
  windowSec: number
): boolean {
  return (
    Number.isInteger(maxRpm) &&
    maxRpm >= HIGH_RISK_MAX_RPM_MIN &&
    maxRpm <= HIGH_RISK_MAX_RPM_MAX &&
    Number.isInteger(windowSec) &&
    windowSec >= HIGH_RISK_RPM_WINDOW_MIN &&
    windowSec <= HIGH_RISK_RPM_WINDOW_MAX
  )
}

export type Tier2Draft = {
  hard_rules_enabled: boolean
  block_system_prompt_rewrite: boolean
  hard_rules: Required<
    Pick<
      HardRulesPolicy,
      | 'distill_enabled'
      | 'nsfw_enabled'
      | 'malicious_enabled'
      | 'rpm_enabled'
      | 'concurrency_enabled'
      | 'duplicate_enabled'
      | 'max_rpm'
      | 'max_concurrency'
      | 'duplicate_window_sec'
      | 'duplicate_max_repeats'
      | 'high_risk_rpm_enabled'
      | 'high_risk_max_rpm'
      | 'high_risk_rpm_window_sec'
    >
  >
}

export function tier2DraftOf(policy: RiskAuditPolicy): Tier2Draft {
  const hr = policy.hard_rules ?? {}
  const highRiskMaxRpm =
    typeof hr.high_risk_max_rpm === 'number' &&
    Number.isInteger(hr.high_risk_max_rpm) &&
    hr.high_risk_max_rpm >= HIGH_RISK_MAX_RPM_MIN &&
    hr.high_risk_max_rpm <= HIGH_RISK_MAX_RPM_MAX
      ? hr.high_risk_max_rpm
      : DEFAULT_HIGH_RISK_MAX_RPM
  const highRiskWindowSec =
    typeof hr.high_risk_rpm_window_sec === 'number' &&
    Number.isInteger(hr.high_risk_rpm_window_sec) &&
    hr.high_risk_rpm_window_sec >= HIGH_RISK_RPM_WINDOW_MIN &&
    hr.high_risk_rpm_window_sec <= HIGH_RISK_RPM_WINDOW_MAX
      ? hr.high_risk_rpm_window_sec
      : DEFAULT_HIGH_RISK_RPM_WINDOW_SEC
  return {
    hard_rules_enabled: policy.hard_rules_enabled !== false,
    block_system_prompt_rewrite: policy.block_system_prompt_rewrite !== false,
    hard_rules: {
      distill_enabled: hr.distill_enabled !== false,
      nsfw_enabled: hr.nsfw_enabled !== false,
      malicious_enabled: hr.malicious_enabled !== false,
      rpm_enabled: hr.rpm_enabled !== false,
      concurrency_enabled: hr.concurrency_enabled !== false,
      duplicate_enabled: hr.duplicate_enabled !== false,
      max_rpm: typeof hr.max_rpm === 'number' ? hr.max_rpm : 120,
      max_concurrency:
        typeof hr.max_concurrency === 'number' ? hr.max_concurrency : 16,
      duplicate_window_sec:
        typeof hr.duplicate_window_sec === 'number'
          ? hr.duplicate_window_sec
          : 60,
      duplicate_max_repeats:
        typeof hr.duplicate_max_repeats === 'number'
          ? hr.duplicate_max_repeats
          : 5,
      high_risk_rpm_enabled: hr.high_risk_rpm_enabled === true,
      high_risk_max_rpm: highRiskMaxRpm,
      high_risk_rpm_window_sec: highRiskWindowSec,
    },
  }
}

export function validateBanSteps(steps: readonly number[]): boolean {
  if (!Array.isArray(steps) || steps.length === 0 || steps.length > 10) {
    return false
  }
  return steps.every((minutes, index) => {
    if (!Number.isInteger(minutes) || minutes < 0 || minutes > 525_600) {
      return false
    }
    if (minutes === 0) {
      return index === steps.length - 1
    }
    return index === 0 || minutes >= steps[index - 1]
  })
}

export function formatBanStepLabel(
  minutes: number,
  isPermanent = minutes === 0
): string {
  if (isPermanent || minutes === 0) return '永久封禁'
  if (minutes >= 1440 && minutes % 1440 === 0) {
    return `${minutes / 1440} 天（${minutes} 分钟）`
  }
  if (minutes >= 60 && minutes % 60 === 0) return `${minutes / 60} 小时`
  return `${minutes} 分钟`
}

export function resolveSessionBlockMinutes(minutes?: number | null) {
  const n = Number(minutes)
  return Number.isInteger(n) && n >= 1 && n <= 525_600
    ? n
    : DEFAULT_SESSION_BLOCK_MINUTES
}

export function formatDurationMinutes(minutes?: number | null) {
  const n = resolveSessionBlockMinutes(minutes)
  if (n >= 1440 && n % 1440 === 0) return `${n / 1440} 天`
  if (n >= 60 && n % 60 === 0) return `${n / 60} 小时`
  return `${n} 分钟`
}

export function formatDurationMinutesEn(minutes?: number | null) {
  const n = resolveSessionBlockMinutes(minutes)
  return n === 1 ? '1 minute' : `${n} minutes`
}

export const UPSTREAM_400_ACTION_LABELS: Record<string, string> = {
  session_10m: '已封锁会话 10 分钟',
  skipped: '已清洗跳过封锁',
  no_session: '无会话标识未封锁',
  permanent_kept: '维持永久封禁',
}

export function formatUpstream400ActionLabel(
  action: string | null | undefined,
  errorDetails?: Record<string, unknown> | null
) {
  const key = String(action || '').trim()
  if (!key) return ''
  if (key === 'session_10m') {
    const rawMins = errorDetails?.session_block_minutes
    const mins =
      typeof rawMins === 'number' && Number.isInteger(rawMins) && rawMins >= 1
        ? rawMins
        : DEFAULT_SESSION_BLOCK_MINUTES
    return `已封锁会话 ${formatDurationMinutes(mins)}`
  }
  return UPSTREAM_400_ACTION_LABELS[key] || key
}

export function upstream400CategoryLabel(category: string | null | undefined) {
  if (!category) return ''
  return UPSTREAM_400_CATEGORY_LABELS[category] || category
}

const UPSTREAM_REFUSAL_REASON_LABELS: Record<string, string> = {
  'upstream:flagged_session': 'Flag Session · 上游已标记会话',
  'upstream:api_error_refusal': 'API Error Refusal · 上游违规拒答',
  'upstream:reasoning_extraction':
    'Reasoning Extraction · 涉嫌提取模型推理过程违规拒答',
  'upstream:unable_to_respond': 'Unable to Respond · 上游策略违规',
  'upstream:usage_policy': 'Usage Policy · 上游使用政策拒答',
  'upstream:configured_policy': '自定义上游拒答短语',
  'upstream:gemini_429_refusal':
    'Google 429 拒答 · Resource has been exhausted（仅拦 Google/Gemini）',
  'upstream:gemini_429_session': 'Google 429 会话封禁（仅拦 Google/Gemini）',
  upstream_refusal: '上游拒答封锁',
}

export function formatBanReasonLabel(reason: string | null | undefined) {
  const raw = String(reason || '').trim()
  if (!raw) return 'refusal_guard'
  if (UPSTREAM_REFUSAL_REASON_LABELS[raw]) {
    return `${UPSTREAM_REFUSAL_REASON_LABELS[raw]} (${raw})`
  }
  if (raw === 'upstream_400') return '上游 400 · 其他请求错误 (upstream_400)'
  if (raw.startsWith('upstream_400:')) {
    const cat = raw.slice('upstream_400:'.length)
    const label = UPSTREAM_400_CATEGORY_LABELS[cat]
    return label ? `上游 400 · ${label} (${raw})` : raw
  }
  if (raw === 'gemini_upstream_unsupported') {
    return '上游不支持 · Gemini 上游请求错误 (gemini_upstream_unsupported)'
  }
  if (raw.startsWith('gemini_upstream_unsupported:')) {
    const cat = raw.slice('gemini_upstream_unsupported:'.length)
    const label =
      GEMINI_UPSTREAM_UNSUPPORTED_CATEGORY_LABELS[cat] ||
      UPSTREAM_400_CATEGORY_LABELS[cat]
    return label ? `上游不支持 · ${label} (${raw})` : `上游不支持 (${raw})`
  }
  return raw
}
