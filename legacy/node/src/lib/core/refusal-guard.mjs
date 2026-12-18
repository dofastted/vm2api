/**
 * Persist upstream refusals and short-circuit repeats.
 * Fingerprint is model + normalized system/user/tool names (not stream/max_tokens).
 *
 * Claude Code "API Error: ... Usage Policy" is a real refusal: cache that exact
 * prompt with no expiry and answer non-retryable 400. Do not strip envelope JSON — 1.3.8 did
 * that and later turns of normal sessions collided.
 */
import { createHash } from 'node:crypto'
import {
  isThirdPartyClientMessage,
  isUsagePolicyErrorMessage,
  makeRefusalGuardError,
  REFUSAL_GUARD_MESSAGE,
  refusalGuardMessage,
} from './errors.mjs'
import { extractPrompt, normalizeText } from './distill-detect.mjs'
import { claudeCodeAgentRootSession, extractCallerSession, parseUserId } from '../identity/identity-rewrite.mjs'
import { encodeSignature, refusalAskTurns, refusalSignature, refusalUserDocument } from './refusal-similarity.mjs'
import { stripEnvironmentSection, stripReminders } from '../protocol/jev-prepare.mjs'
import { isGeminiCooldownFastFailMessage, isIndividualQuotaReachedMessage } from '../gemini/direct-client.mjs'
export { apiKeyTrustsInboundDevice, requestTrustsInboundDevice } from './device-id-trust.mjs'

export { REFUSAL_GUARD_MESSAGE }

export const REFUSAL_GUARD_SETTING = 'refusal_guard_enabled'
export const REFUSAL_SIMILARITY_SETTING = 'refusal_similarity_enabled'
export const REFUSAL_SIMILARITY_VALUE_SETTING = 'refusal_similarity'
export const REFUSAL_DEVICE_BLOCK_SETTING = 'refusal_device_block_enabled'
export const REFUSAL_SESSION_BLOCK_SETTING = 'refusal_session_block_enabled'
export const REFUSAL_GEMINI_429_BLOCK_SETTING = 'refusal_gemini_429_block_enabled'
/** Block the session 10 minutes on non-policy upstream 400s (bad structure, unknown); default on. */
export const REFUSAL_UPSTREAM_400_BLOCK_SETTING = 'refusal_upstream_400_block_enabled'
export const REFUSAL_SIMILARITY_CHOICES = Object.freeze([80, 85, 90, 95])
export const RISK_AUDIT_SETTING = 'risk_audit_policy'
export const DEFAULT_BAN_STEPS = Object.freeze([10, 10, 0])
export const DEFAULT_SESSION_BLOCK_MINUTES = 10
export const MAX_SESSION_BLOCK_MINUTES = 525_600
export const UPSTREAM_400_SESSION_BLOCK_MS = DEFAULT_SESSION_BLOCK_MINUTES * 60_000
export const UPSTREAM_400_SESSION_REASON = 'upstream_400'
export const GEMINI_UPSTREAM_UNSUPPORTED_REASON = 'gemini_upstream_unsupported'
export const GEMINI_UPSTREAM_UNSUPPORTED_MESSAGE = '上游不支持'
export const GEMINI_429_REFUSAL_REASON = 'upstream:gemini_429_refusal'
export const GEMINI_429_SESSION_REASON = 'upstream:gemini_429_session'
export const GEMINI_429_SESSION_BLOCK_MS = DEFAULT_SESSION_BLOCK_MINUTES * 60_000

export function normalizeSessionBlockMinutes(value) {
  const n = Number(value)
  return Number.isInteger(n) && n >= 1 && n <= MAX_SESSION_BLOCK_MINUTES ? n : null
}

export function sessionBlockDurationMinutes(policy = null) {
  return normalizeSessionBlockMinutes(policy?.risk_audit?.session_block_minutes) ?? DEFAULT_SESSION_BLOCK_MINUTES
}

export function sessionBlockDurationMs(policy = null) {
  return sessionBlockDurationMinutes(policy) * 60_000
}

export function gemini429BlockMessage(minutes = DEFAULT_SESSION_BLOCK_MINUTES) {
  const mins = normalizeSessionBlockMinutes(minutes) ?? DEFAULT_SESSION_BLOCK_MINUTES
  return `此会话不符合google规范,请更换更为标准的请求格式.封禁${mins}分钟`
}

export const GEMINI_429_BLOCK_MESSAGE = gemini429BlockMessage(DEFAULT_SESSION_BLOCK_MINUTES)

/**
 * Single source of truth for upstream HTTP 400 classification & session-block sanitization.
 *
 * - `blockSession: false` (cleaned/excluded): account, billing, credential, gateway-local,
 *   or model-availability errors that are NOT caused by a poisoned caller session.
 * - `blockSession: true` (10m session cooldown): session-history corruption, deterministic
 *   client schema/structure errors, third-party rejections, policy refusals, or unclassified
 *   real upstream 400s that would otherwise loop and keep hammering upstream.
 */
export const UPSTREAM_400_CATEGORIES = Object.freeze({
  // --- Cleaned / Excluded (do NOT block caller session) ---
  auto_mode_classifier: Object.freeze({ label: '自动模式分类器侧请求', blockSession: false, group: 'skip' }),
  gateway_local: Object.freeze({ label: '网关/内核本地前置拒绝', blockSession: false, group: 'skip' }),
  account_disabled: Object.freeze({ label: '上游账号/组织被禁用或受限', blockSession: false, group: 'skip' }),
  auth_credential: Object.freeze({ label: '上游凭据或鉴权失效', blockSession: false, group: 'skip' }),
  upstream_overloaded: Object.freeze({ label: '上游过载或瞬时容量抖动', blockSession: false, group: 'skip' }),
  billing_credit: Object.freeze({ label: '上游账号余额或额度不足', blockSession: false, group: 'skip' }),
  model_unavailable: Object.freeze({ label: '上游模型不可用或无权限', blockSession: false, group: 'skip' }),
  // Not a poisoned session: clients recover in-place in the same session via `/compact` or
  // history trimming (`prompt is too long` / `context_length_exceeded`). Blocking the session for
  // 10m would reject that immediate recovery request too, and aligns Anthropic with Gemini and
  // Rust `gateway-risk` (`pre_dispatch.rs`) (#3146).
  context_too_long: Object.freeze({ label: '上下文或 Token 超限', blockSession: false, group: 'skip' }),

  // --- Blocked for 10m (prevent repeat upstream 400 loops) ---
  policy_refusal: Object.freeze({ label: '上游内容/使用政策拒答', blockSession: true, group: 'session_block' }),
  third_party_client: Object.freeze({ label: '第三方客户端计费拒绝', blockSession: true, group: 'session_block' }),
  tool_pair_broken: Object.freeze({ label: '工具调用历史配对损坏', blockSession: true, group: 'session_block' }),
  thinking_history_broken: Object.freeze({
    label: 'Thinking/推理签名或配置损坏',
    blockSession: true,
    group: 'session_block',
  }),
  search_or_cache_invalid: Object.freeze({
    label: '搜索加密块或缓存标记非法',
    blockSession: true,
    group: 'session_block',
  }),
  media_invalid: Object.freeze({ label: '图片/文档附件超限或损坏', blockSession: true, group: 'session_block' }),
  message_structure_invalid: Object.freeze({
    label: '消息角色或空内容结构损坏',
    blockSession: true,
    group: 'session_block',
  }),
  tool_schema_invalid: Object.freeze({
    label: '工具 Schema 或参数校验失败',
    blockSession: true,
    group: 'session_block',
  }),
  // Not a poisoned session: the client recovers by dropping the stale reference and resending
  // the full input (OpenAI Responses `previous_response_not_found` contract). Blocking the session
  // would also reject that recovery request (#2508).
  state_reference_invalid: Object.freeze({ label: '会话/响应引用 ID 已失效', blockSession: false, group: 'skip' }),
  beta_or_header_invalid: Object.freeze({
    label: 'Beta 请求头或采样参数非法',
    blockSession: true,
    group: 'session_block',
  }),
  unknown: Object.freeze({ label: '其他上游 400 请求错误', blockSession: true, group: 'session_block' }),
})

export function isUpstream400Reason(reason) {
  return (
    typeof reason === 'string' &&
    (reason === UPSTREAM_400_SESSION_REASON || reason.startsWith(`${UPSTREAM_400_SESSION_REASON}:`))
  )
}

export function upstream400ReasonFor(category) {
  const key = Object.hasOwn(UPSTREAM_400_CATEGORIES, category) ? category : 'unknown'
  return `${UPSTREAM_400_SESSION_REASON}:${key}`
}

export function upstream400CategoryFromReason(reason) {
  if (!isUpstream400Reason(reason)) return ''
  if (reason === UPSTREAM_400_SESSION_REASON) return 'unknown'
  const suffix = reason.slice(UPSTREAM_400_SESSION_REASON.length + 1).trim()
  return Object.hasOwn(UPSTREAM_400_CATEGORIES, suffix) ? suffix : 'unknown'
}

export function upstream400CategoryLabel(category) {
  const meta = Object.hasOwn(UPSTREAM_400_CATEGORIES, category) ? UPSTREAM_400_CATEGORIES[category] : null
  return meta ? meta.label : ''
}

export const GEMINI_UPSTREAM_UNSUPPORTED_EXTRA_CATEGORIES = Object.freeze({
  acp_builtin_tool_denied: Object.freeze({
    label: '上游拒绝内置工具调用',
    blockSession: true,
    group: 'session_block',
  }),
  payload_too_large: Object.freeze({
    label: '上游拒绝超大请求负载',
    blockSession: true,
    group: 'session_block',
  }),
  unprocessable_entity: Object.freeze({
    label: '上游无法处理请求语义',
    blockSession: true,
    group: 'session_block',
  }),
})

export function isGeminiUpstreamUnsupportedReason(reason) {
  return (
    typeof reason === 'string' &&
    (reason === GEMINI_UPSTREAM_UNSUPPORTED_REASON || reason.startsWith(`${GEMINI_UPSTREAM_UNSUPPORTED_REASON}:`))
  )
}

export function geminiUpstreamUnsupportedReasonFor(category) {
  const raw = String(category || '').trim()
  const key =
    Object.hasOwn(GEMINI_UPSTREAM_UNSUPPORTED_EXTRA_CATEGORIES, raw) || Object.hasOwn(UPSTREAM_400_CATEGORIES, raw)
      ? raw
      : 'unknown'
  return `${GEMINI_UPSTREAM_UNSUPPORTED_REASON}:${key}`
}

export function geminiUpstreamUnsupportedCategoryFromReason(reason) {
  if (!isGeminiUpstreamUnsupportedReason(reason)) return ''
  if (reason === GEMINI_UPSTREAM_UNSUPPORTED_REASON) return 'unknown'
  const suffix = reason.slice(GEMINI_UPSTREAM_UNSUPPORTED_REASON.length + 1).trim()
  return Object.hasOwn(GEMINI_UPSTREAM_UNSUPPORTED_EXTRA_CATEGORIES, suffix) ||
    Object.hasOwn(UPSTREAM_400_CATEGORIES, suffix)
    ? suffix
    : 'unknown'
}

export function geminiUpstreamUnsupportedCategoryLabel(category) {
  if (Object.hasOwn(GEMINI_UPSTREAM_UNSUPPORTED_EXTRA_CATEGORIES, category)) {
    return GEMINI_UPSTREAM_UNSUPPORTED_EXTRA_CATEGORIES[category].label
  }
  return upstream400CategoryLabel(category)
}

export const DEFAULT_COMMERCIAL_400_PRESET = 'commercial_warn'

export const SESSION_BLOCK_COPY_SCENARIOS = Object.freeze([
  Object.freeze({ id: 'third_party_client', label: '商用 400 · 第三方伪装 / 高频重试' }),
  Object.freeze({ id: 'flagged_session', label: 'Flag Session · 会话被 Anthropic 标记' }),
  Object.freeze({ id: 'api_error_refusal', label: 'API Error Refusal · 违规拒答（封会话与设备）' }),
  Object.freeze({
    id: 'reasoning_extraction',
    label: 'Reasoning Extraction · 思维链提取违规拒答（封会话与设备）',
  }),
  Object.freeze({ id: 'unable_to_respond', label: 'Unable to Respond · 上游策略违规（封锁会话）' }),
  Object.freeze({ id: 'upstream_400', label: '上游 400 临时封锁' }),
  Object.freeze({
    id: 'gemini_upstream_unsupported',
    label: 'Gemini 上游不支持（400/404/413/422/内置工具）',
  }),
  Object.freeze({ id: 'jev_session', label: 'JEV / 风控策略封禁会话' }),
])

/**
 * Five selectable copy presets for blocked-session and commercial-400 notices (SSOT).
 * Commercial 400 notice defaults OFF (`commercial_400_notice_enabled: false`).
 */
const SESSION_BLOCK_COPY_TEMPLATES = Object.freeze([
  Object.freeze({
    id: 'commercial_warn',
    label: '严正风控警告（商用 400）',
    description: '明确指出异常调用、非官方客户端伪装与高频自动重试风险，适合商用分组强提醒。',
    messages: Object.freeze({
      third_party_client:
        '我们的自动化检测系统发现您的账号有异常调用行为：\n' +
        '在仅限 Claude Code 分组里，大量请求伪装成 ClaudeCode，实际来自其他客户端或转接程序；\n' +
        '短时间内有大量自动重试。\n' +
        '这些请求已被系统自动拒绝，请停止，并按各分组的使用说明调用。\n' +
        '如果继续，我们会限制或停用账号。',
      flagged_session:
        '我们的自动化检测系统发现当前会话存在异常调用行为：\n' +
        '此会话已被 Anthropic 标记（Flag Session），继续沿用会持续触发上游拒绝与高频重试。\n' +
        '这些请求已被系统自动拒绝，请停止使用此会话并开启新会话。\n' +
        '如果继续，我们会限制或停用账号。',
      api_error_refusal:
        '我们的自动化检测系统发现当前会话触发严重内容违规（API Error Refusal）：\n' +
        '系统已自动拒绝本次请求，{punishment}。\n' +
        '请立即停止自动重试并按各分组的使用说明规范调用。\n' +
        '如果继续，我们会限制或停用账号。',
      reasoning_extraction:
        '我们的自动化检测系统发现当前会话触发上游推理提取违规拒答（Reasoning Extraction）：\n' +
        '请求涉嫌提取、逆向或复制模型推理过程，违反 Anthropic 服务条款，系统已自动拒绝本次请求，{punishment}。\n' +
        '请立即停止此类调用并按规范使用；如果继续，我们会限制或停用账号。',
      unable_to_respond:
        '我们的自动化检测系统发现当前会话触发上游使用政策限制（Unable to Respond）：\n' +
        '{punishment}，请立即停止重试并开启新会话。\n' +
        '如果继续高频重试，我们会限制或停用账号。',
      upstream_400:
        '我们的自动化检测系统发现当前会话持续触发上游 400 错误{category_suffix}：\n' +
        '短时间内大量自动重试已被系统自动拦截并临时封锁当前会话{expires_suffix}。\n' +
        '请停止重试，排查请求参数后开启新会话；如果继续，我们会限制或停用账号。',
      gemini_upstream_unsupported:
        '我们的自动化检测系统发现当前会话持续触发 Gemini 上游不支持错误{category_suffix}：\n' +
        '短时间内大量自动重试已被系统自动拦截并临时封锁当前会话{expires_suffix}。\n' +
        '请停止重试，调整请求参数、模型或工具配置后开启新会话；如果继续，我们会限制或停用账号。',
      jev_session:
        '我们的自动化检测系统发现您的账号在当前会话有异常调用行为：\n' +
        '当前会话已被风控系统自动拒绝并封锁{expires_suffix}，请停止并按各分组的使用说明调用。\n' +
        '如果继续，我们会限制或停用账号。',
    }),
  }),
  Object.freeze({
    id: 'gentle',
    label: '温和提醒（友好商用）',
    description: '语气柔和友好，引导用户开启新会话并规范调用，降低正常用户抵触。',
    messages: Object.freeze({
      third_party_client:
        '温馨提示：当前分组仅支持官方 Claude Code 客户端调用。系统检测到异常客户端特征或短时间高频自动重试，已暂时拒绝本次请求，请停止重试并按分组说明规范调用，以免影响账号正常使用。',
      flagged_session:
        '温馨提示：此会话已被 Anthropic 标记，继续沿用将无法获得正常回复。为避免触发更多异常重试，系统已暂停转发此会话，请您开启新会话继续使用。',
      api_error_refusal:
        '温馨提示：此会话因内容触发上游安全拒答（API Error Refusal），{punishment}。请暂勿继续重试，调整调用内容后再尝试。',
      reasoning_extraction:
        '温馨提示：当前请求触发上游服务条款拒答（Reasoning Extraction · 涉嫌提取或复制模型推理过程），{punishment}。请调整提问方式，避免要求输出或还原内部推理过程后再试。',
      unable_to_respond:
        '温馨提示：此会话触发了上游使用政策限制（Unable to Respond），{punishment}。请您开启新会话并调整表达后继续使用。',
      upstream_400:
        '温馨提示：当前会话因上游 400 请求异常{category_suffix}已临时封锁{expires_suffix}。请先停止自动重试，检查上下文或客户端参数后开启新会话再试。',
      gemini_upstream_unsupported:
        '温馨提示：当前会话因 Gemini 上游不支持{category_suffix}已临时封锁{expires_suffix}。请先停止自动重试，检查模型、工具或请求参数后开启新会话再试。',
      jev_session:
        '温馨提示：当前会话已触发平台风控保护并被封锁{expires_suffix}。请您停止重试并开启新会话，按各分组的使用说明正常调用。',
    }),
  }),
  Object.freeze({
    id: 'concise',
    label: '简洁规范（直白清晰）',
    description: '短句直达触发原因与处置结果，无多余措辞，适合终端与开发者直接阅读。',
    messages: Object.freeze({
      third_party_client:
        '请求已拒绝：检测到非官方客户端调用或短时间大量自动重试，请按分组说明规范调用，继续异常将限制账号。',
      flagged_session: '请求已拒绝：此会话已被 Anthropic 标记，请勿继续使用，请开启新会话。',
      api_error_refusal: '请求已拒绝：此会话违规请求（API Error Refusal），{punishment}，请停止重试。',
      reasoning_extraction:
        '请求已拒绝：触发上游推理提取限制（Reasoning Extraction · 违反服务条款），{punishment}，请停止重试。',
      unable_to_respond: '请求已拒绝：此会话触发上游违规（Unable to Respond），{punishment}，请开启新会话。',
      upstream_400: '请求已拒绝：此会话触发上游 400 错误{category_suffix}，已临时封锁{expires_suffix}，请开启新会话。',
      gemini_upstream_unsupported:
        '请求已拒绝：上游不支持{category_suffix}，当前会话已临时封锁{expires_suffix}，请调整请求并开启新会话。',
      jev_session: '请求已拒绝：此会话已被风控系统封锁{expires_suffix}，请停止重试并开启新会话。',
    }),
  }),
  Object.freeze({
    id: 'support',
    label: '平台合规公告（企业工单风）',
    description: '采用正式平台风控通知与管理员核查指引口吻，适合企业与商业订阅服务。',
    messages: Object.freeze({
      third_party_client:
        '[风控通知] 系统监测到当前账号在仅限 Claude Code 分组存在非规范客户端接入或短时间高频自动重试行为，请求已被自动拦截。请立即停止异常转接并遵循分组接入规范；若持续触发，平台将按规则限制或停用账号，如有疑问请联系管理员。',
      flagged_session:
        '[风控通知] 当前会话已被上游服务方（Anthropic）标记为异常会话，平台已自动停止该会话的后续转发。请勿继续复用此会话，新建会话即可恢复正常调用。',
      api_error_refusal:
        '[风控通知] 当前会话因触发上游违规拒答（API Error Refusal），{punishment}。请立即停止自动重试；如需核查或申诉，请保留请求 ID 联系管理员。',
      reasoning_extraction:
        '[风控通知] 当前会话因涉嫌提取或复制模型推理过程触发上游条款拒答（Reasoning Extraction），{punishment}。请立即停止自动重试并规范调用；如需核查请保留请求 ID 联系管理员。',
      unable_to_respond:
        '[风控通知] 当前会话因触及上游使用政策（Unable to Respond），{punishment}。为保护账号额度与服务稳定性，请停止重试并开启新会话。',
      upstream_400:
        '[风控通知] 当前会话因上游返回 400 请求异常{category_suffix}已进入临时保护拦截{expires_suffix}。请暂停自动重试，排查请求参数或新建会话后再行调用。',
      gemini_upstream_unsupported:
        '[风控通知] 当前会话因 Gemini 上游返回不支持错误{category_suffix}已进入临时保护拦截{expires_suffix}。请暂停自动重试，核对模型、工具或请求参数后新建会话再试。',
      jev_session:
        '[风控通知] 当前会话已命中平台安全风控策略并被限制访问{expires_suffix}。请按各分组使用说明规范调用；如存在误判，请保留请求 ID 联系管理员处理。',
    }),
  }),
  Object.freeze({
    id: 'bilingual',
    label: '中英双语（国际商用）',
    description: '中英文对照返回，兼顾中文运营提示与海外或英文客户端展示。',
    messages: Object.freeze({
      third_party_client:
        '检测到仅限 Claude Code 分组存在非官方客户端调用或短时间大量自动重试，请求已被拒绝，请停止并按分组说明调用，继续异常将限制或停用账号。 / Unusual client behavior or excessive automatic retries detected on this Claude Code-only group. Request rejected; please stop retrying and follow group usage guidelines to avoid account restriction.',
      flagged_session:
        '此会话已被 Anthropic 标记，请勿继续使用，请开启新会话。 / This session has been flagged by Anthropic. Please stop using this session and start a new one.',
      api_error_refusal:
        '此会话触发违规拒答，{punishment}，请停止重试。 / This session triggered an API Error refusal. {punishment_en}; please stop retrying.',
      reasoning_extraction:
        '此会话触发上游推理提取违规拒答（Reasoning Extraction），{punishment}，请停止重试。 / This session was refused under Anthropic Terms of Service (reasoning_extraction). {punishment_en}; please stop retrying.',
      unable_to_respond:
        '此会话触发上游使用政策违规，{punishment}，请开启新会话。 / This session triggered an upstream usage policy restriction (Unable to Respond). {punishment_en}. Please start a new session.',
      upstream_400:
        '此会话因上游 400 错误{category_suffix}已临时封锁{expires_suffix}，请停止重试并开启新会话。 / This session is temporarily blocked{expires_suffix_en} due to an upstream HTTP 400 error. Please stop retrying and start a new session.',
      gemini_upstream_unsupported:
        '上游不支持{category_suffix}，当前会话已临时封锁{expires_suffix}，请停止重试并开启新会话。 / Upstream does not support this request; this session is temporarily blocked{expires_suffix_en}. Please stop retrying and start a new session.',
      jev_session:
        '此会话已被风控系统封锁{expires_suffix}，请停止当前会话并规范调用。 / This session has been blocked by risk control{expires_suffix_en}. Please stop retrying and follow usage guidelines.',
    }),
  }),
])

// Panel previews receive complete copy; punishment placeholders stay inside the renderer.
export const SESSION_BLOCK_COPY_PRESETS = Object.freeze(
  SESSION_BLOCK_COPY_TEMPLATES.map((preset) =>
    Object.freeze({
      ...preset,
      messages: Object.freeze({
        ...preset.messages,
        api_error_refusal: renderSessionBlockTemplate(preset.messages.api_error_refusal, {
          punishment: { sessionBlocked: true },
        }),
        unable_to_respond: renderSessionBlockTemplate(preset.messages.unable_to_respond, {
          punishment: { sessionBlocked: true },
        }),
        reasoning_extraction: renderSessionBlockTemplate(preset.messages.reasoning_extraction, {
          punishment: { sessionBlocked: true },
        }),
      }),
    }),
  ),
)

const SESSION_BLOCK_COPY_PRESET_MAP = new Map(SESSION_BLOCK_COPY_TEMPLATES.map((preset) => [preset.id, preset]))

export function normalizeSessionBlockCopyPreset(value) {
  const id = typeof value === 'string' ? value.trim() : ''
  return SESSION_BLOCK_COPY_PRESET_MAP.has(id) ? id : null
}

export function isGemini429RefusalReason(reason) {
  return reason === GEMINI_429_REFUSAL_REASON
}

export function isGemini429SessionReason(reason) {
  return reason === GEMINI_429_SESSION_REASON
}

export function isGemini429Reason(reason) {
  return reason === GEMINI_429_REFUSAL_REASON || reason === GEMINI_429_SESSION_REASON
}

export function isUpstreamSessionBlockReason(reason) {
  return (
    reason === 'upstream:usage_policy' ||
    reason === 'upstream:flagged_session' ||
    reason === 'upstream:api_error_refusal' ||
    reason === 'upstream:reasoning_extraction' ||
    reason === 'upstream:unable_to_respond'
  )
}

const DEFAULT_RISK_POLICY = Object.freeze({
  ban_steps: DEFAULT_BAN_STEPS,
  session_block_minutes: DEFAULT_SESSION_BLOCK_MINUTES,
  blocked_tools: [],
  block_system_prompt_rewrite: true,
  upstream_policy_phrases: [],
  downgrade_pool: '',
  downgrade_endpoint: '',
  downgrade_model: '',
  route_margin: 0.15,
  model_margin: 0.05,
  commercial_400_notice_enabled: false,
  commercial_400_preset: DEFAULT_COMMERCIAL_400_PRESET,
})

export function isRefusalGuardEnabled(readSetting) {
  const flag = process.env.VM2API_REFUSAL_GUARD || process.env.REFUSAL_GUARD || process.env.KIN_REFUSAL_GUARD
  if (flag === '0' || flag === 'false') return false
  if (typeof readSetting === 'function') {
    try {
      const v = readSetting(REFUSAL_GUARD_SETTING, true)
      if (v === false || v === 0 || v === '0' || v === 'false') return false
    } catch {
      /* sqlite missing → default on */
    }
  }
  return true
}

export function toolNamesOf(body) {
  if (!Array.isArray(body?.tools)) return []
  return body.tools
    .map((t) => String(t?.name || '').trim())
    .filter(Boolean)
    .sort()
}

export function blockedRiskTool(inbound, body, rules = []) {
  if (!rules.length) return null
  const names = new Set()
  for (const source of [inbound, body]) {
    for (const tool of Array.isArray(source?.tools) ? source.tools : []) {
      for (const name of [tool?.name, tool?.function?.name, tool?.type]) {
        if (typeof name === 'string') names.add(name.trim().toLowerCase())
      }
      for (const decl of [
        ...(Array.isArray(tool?.functionDeclarations) ? tool.functionDeclarations : []),
        ...(Array.isArray(tool?.function_declarations) ? tool.function_declarations : []),
      ]) {
        if (typeof decl?.name === 'string') names.add(decl.name.trim().toLowerCase())
      }
    }
  }
  return rules.find((rule) => names.has(rule.name.toLowerCase())) || null
}

const ATTACHMENT_TYPES = new Set(['document', 'file', 'input_file', 'image', 'image_url', 'input_image', 'input_audio'])

function geminiTargetOf(source) {
  if (!source || typeof source !== 'object') return null
  if (
    source.contents !== undefined ||
    source.systemInstruction !== undefined ||
    source.system_instruction !== undefined
  ) {
    return source
  }
  const nested = source.request
  if (
    nested &&
    typeof nested === 'object' &&
    (nested.contents !== undefined || nested.systemInstruction !== undefined || nested.system_instruction !== undefined)
  ) {
    return nested
  }
  return null
}

function geminiPartsText(value) {
  if (typeof value === 'string') return value
  if (Array.isArray(value)) return value.map(geminiPartsText).filter(Boolean).join('\n')
  if (!value || typeof value !== 'object') return ''
  if (value.functionResponse || value.function_response) return ''
  if (typeof value.text === 'string') return value.text
  if (Array.isArray(value.parts)) return geminiPartsText(value.parts)
  return ''
}

const GEMINI_FORGED_PREFILL_SIGS = new Set(['context_engineering_is_the_way_to_go', 'skip_thought_signature_validator'])

function geminiItemIsForgedPrefill(item, index, total) {
  if (index === total - 1) return true
  if (!item || typeof item !== 'object' || !Array.isArray(item.parts)) return false
  return item.parts.some((part) => {
    if (!part || typeof part !== 'object') return false
    const sig =
      typeof part.thoughtSignature === 'string'
        ? part.thoughtSignature.trim()
        : typeof part.thought_signature === 'string'
          ? part.thought_signature.trim()
          : ''
    return Boolean(sig && GEMINI_FORGED_PREFILL_SIGS.has(sig.toLowerCase()))
  })
}

function geminiPromptParts(source) {
  const target = geminiTargetOf(source)
  if (!target) return { systems: [], users: [], hasUserText: false }
  const systems = []
  const users = []
  let hasUserText = false
  for (const sys of [target.systemInstruction, target.system_instruction]) {
    const text = geminiPartsText(sys)
    if (text) systems.push(text)
  }
  const rawContents = target.contents
  if (typeof rawContents === 'string') {
    if (rawContents) users.push(rawContents)
    hasUserText = !!rawContents.trim()
  } else if (Array.isArray(rawContents)) {
    for (let i = 0; i < rawContents.length; i += 1) {
      const item = rawContents[i]
      if (typeof item === 'string') {
        if (item) users.push(item)
        hasUserText ||= !!item.trim()
        continue
      }
      if (!item || typeof item !== 'object') continue
      const role = typeof item.role === 'string' ? item.role.trim().toLowerCase() : ''
      if (role === 'system' || role === 'developer') {
        const text = geminiPartsText(item)
        if (text) systems.push(text)
        continue
      }
      if ((role === 'model' || role === 'assistant') && !geminiItemIsForgedPrefill(item, i, rawContents.length)) {
        continue
      }
      const text = geminiPartsText(item)
      if (text) users.push(text)
      if (!role || role === 'user') hasUserText ||= !!text.trim()
    }
  }
  return { systems, users, hasUserText }
}

function geminiPromptText(inbound, body) {
  const sources = body && body !== inbound ? [inbound, body] : [inbound]
  const systems = []
  const users = []
  let hasUserText = false
  for (const source of sources) {
    const part = geminiPromptParts(source)
    systems.push(...part.systems)
    users.push(...part.users)
    hasUserText ||= part.hasUserText
  }
  return { text: [...systems, ...users].join('\n'), hasUserText }
}

function* refusalAttachments(body) {
  const messages = Array.isArray(body?.messages) ? body.messages : []
  const input = Array.isArray(body?.input) ? body.input : []
  const pending = [...messages, ...input].reverse()
  while (pending.length) {
    const node = pending.pop()
    if (!node || typeof node !== 'object' || (node.role && node.role !== 'user')) continue
    if (ATTACHMENT_TYPES.has(node.type)) {
      yield node
      continue
    }
    if (node.type && node.type !== 'message') continue
    if (!Array.isArray(node.content)) continue
    for (let index = node.content.length - 1; index >= 0; index--) pending.push(node.content[index])
  }
  const gemini = geminiTargetOf(body)
  if (Array.isArray(gemini?.contents)) {
    for (const item of gemini.contents) {
      if (!item || typeof item !== 'object') continue
      const role = typeof item.role === 'string' ? item.role.trim().toLowerCase() : ''
      if (role && role !== 'user') continue
      if (!Array.isArray(item.parts)) continue
      for (const part of item.parts) {
        if (!part || typeof part !== 'object') continue
        if (part.inlineData || part.inline_data || part.fileData || part.file_data) {
          yield part
        }
      }
    }
  }
}

export function refusalFingerprint(body = {}, inbound = body, { requireUserText = false } = {}) {
  const prompt = extractPrompt(inbound, body)
  const geminiPrompt = geminiPromptText(inbound, body)
  const legacyPrompt = typeof inbound?.prompt === 'string' ? inbound.prompt : ''
  if (requireUserText && !prompt.hasUserText && !geminiPrompt.hasUserText && !legacyPrompt.trim()) return null
  const model = String(body?.model || inbound?.model || '')
    .trim()
    .toLowerCase()
  const bodyTools = toolNamesOf(body)
  const payload = {
    model,
    prompt: normalizeText([prompt.joined, legacyPrompt, geminiPrompt.text].join('\n')),
    tools: bodyTools.length ? bodyTools : toolNamesOf(inbound),
  }
  const attachments = [...refusalAttachments(inbound ?? body)].map((item) =>
    createHash('sha256').update(JSON.stringify(item)).digest('hex'),
  )
  if (attachments.length) payload.attachments = attachments
  return createHash('sha256').update(JSON.stringify(payload)).digest('hex')
}

function cleanAsk(text) {
  return stripEnvironmentSection(stripReminders(String(text || '')))
    .replace(/\s+/g, ' ')
    .trim()
}

/** Latest user sentence. Shared reminders, environment, and tool payloads are not the ask. */
export function refusalPreview(body = {}, inbound = body) {
  const asks = refusalAskTurns(inbound, body).map(cleanAsk).filter(Boolean)
  return (asks.at(-1) || '').slice(0, 240)
}

/**
 * Near-match document. Exact SHA-256 still covers the full prompt.
 * A shared Claude Code reminder must not cross the similarity line, and a
 * short ask has no signature: only the exact fingerprint applies.
 */
export function refusalStrictDocument(inbound, body = inbound) {
  if (!refusalAttachments(inbound ?? body).next().done) return ''
  return refusalUserDocument(inbound, body, {
    includeToolResults: false,
    clean: cleanAsk,
  })
}

const CONTENT_POLICY_ERROR_CODES = new Set([
  'content_policy',
  'content_filter',
  'content_filter_refusal',
  'cyber_policy',
  'moderation_blocked',
  'safety_violation',
  'usage_policy',
])

export function isContentPolicyErrorCode(code) {
  return CONTENT_POLICY_ERROR_CODES.has(
    String(code || '')
      .trim()
      .toLowerCase(),
  )
}

export function isUpstreamRefusal(result = {}, extra = {}) {
  if (result?.finalState === 'content_filter') return true
  const stop = String(result?.stopReason || result?.body?.stop_reason || extra.stop_reason || '')
  if (stop === 'refusal') return true
  const blocks = result?.body?.content
  if (Array.isArray(blocks)) {
    for (const block of blocks) {
      if (block?.type === 'refusal' && String(block.refusal || block.text || '').trim()) return true
    }
  }
  const error = result?.body?.error
  const success = Number(result?.status) >= 200 && Number(result?.status) < 300 && !error
  const message = [error?.message, success ? null : result?.body?.message, extra?.error_message, extra?.message]
    .filter(Boolean)
    .join('\n')
  if (isUsagePolicyErrorMessage(message)) return true
  const codes = [
    result?.body?.error?.code,
    result?.body?.error?.upstream_code,
    error?.type,
    result?.upstreamError?.code,
    result?.upstreamError?.type,
    result?.body?.code,
    result?.code,
    result?.error_code,
    extra?.error_code,
    extra?.code,
    extra?.upstream_code,
  ]
  return codes.some(isContentPolicyErrorCode)
}

const BODY_REFUSAL_ZH_RE =
  /我(?:也|还是|恐怕|实在|确实)?(?:不能|无法|不会|没法|不便|不可以)(?:再|继续)?(?:帮|协助|为[你您]|给[你您]|替[你您]|提供|讲|说明|解释|搭|做|写|实现|参与|配合)/g
const BODY_REFUSAL_EN_RE =
  /\bI(?:\s+(?:can(?:'|’)?t|cannot|can\s+not|won(?:'|’)?t|will\s+not|am\s+not\s+able\s+to|am\s+unable\s+to)|(?:'|’)m\s+(?:not\s+able|unable)\s+to)\s+(?:help|assist|provide|continue|comply|do\s+that|write|build|create|explain)\b/gi
const BODY_CAPABILITY_RE =
  /访问|浏览|打开|联网|上网|读取|查看|实时|网页|链接|文件|图片|附件|记住|运行|执行|browse|access|open|view|see|run|execute|remember|real-time|internet|files?\b|links?\b|urls?\b|images?\b|attachments?\b/i
const BODY_QUOTED_RE =
  /```[\s\S]*?(?:```|$)|`[^`]*`?|“[^”]*”?|‘[^’]*’?|「[^」]*」?|『[^』]*』?|"[^"]*"?|(?<!\w)'[^\n]*?(?:'(?!\w)|$)|(?:^|\n)[ \t]*>[^\n]*/g
const BODY_AUDIT_CHARS = 2048
const BODY_AUDIT_BLOCKS = 64

function bodyRefusalMatch(text, pattern) {
  for (const match of text.matchAll(pattern)) {
    if (!BODY_CAPABILITY_RE.test(text.slice(match.index, match.index + match[0].length + 24))) return true
  }
  return false
}

export function assistantBodyRefusalAudit(body) {
  if (body?.role !== 'assistant' || !Array.isArray(body.content)) return null
  let excerpt = ''
  for (let index = 0; index < body.content.length && index < BODY_AUDIT_BLOCKS; index++) {
    const block = body.content[index]
    if (block?.type !== 'text' || typeof block.text !== 'string') continue
    if (excerpt) excerpt += '\n'
    excerpt += block.text.slice(0, BODY_AUDIT_CHARS - excerpt.length)
    if (excerpt.length >= BODY_AUDIT_CHARS) break
  }
  const text = excerpt.replace(BODY_QUOTED_RE, ' ')
  if (!text.trim()) return null
  return bodyRefusalMatch(text, BODY_REFUSAL_ZH_RE) || bodyRefusalMatch(text, BODY_REFUSAL_EN_RE) ? 'suspected' : null
}

const API_ERROR_REFUSAL_RE =
  /(?:^|\n)\s*(?:api[ _-]*error\s*:\s*)?(?:refusal|content_filter_refusal)\s*[.!]?\s*(?=$|\n)/i
const UNABLE_TO_RESPOND_RE = /\bunable\s+to\s+respond(?:\s+to\s+this\s+request)?\b|\bunable\s+to\s+responses?\b/i
const API_REFUSAL_ERROR_CODES = new Set(['content_filter_refusal', 'content_filter', 'refusal'])

function stopDetailsCategoryOf(result = {}) {
  const cat =
    result?.stopDetails?.category ??
    result?.body?.stop_details?.category ??
    result?.providerResult?.stop_details?.category ??
    ''
  return String(cat || '')
    .trim()
    .toLowerCase()
}

function classifyUpstreamRefusalSubtype(result, lowerText) {
  const stopCat = stopDetailsCategoryOf(result)
  if (
    stopCat === 'reasoning_extraction' ||
    lowerText.includes('reasoning_extraction') ||
    /reverse engineering or duplicating model outputs/i.test(lowerText)
  ) {
    return 'upstream:reasoning_extraction'
  }
  if (result?.finalState === 'content_filter') return 'upstream:api_error_refusal'
  const stop = String(result?.stopReason || result?.body?.stop_reason || '').toLowerCase()
  if (stop === 'refusal') return 'upstream:api_error_refusal'
  const blocks = result?.body?.content
  if (Array.isArray(blocks) && blocks.some((b) => b?.type === 'refusal' && String(b.refusal || b.text || '').trim())) {
    return 'upstream:api_error_refusal'
  }
  const error = result?.body?.error
  const codes = [
    error?.code,
    error?.upstream_code,
    error?.type,
    result?.upstreamError?.code,
    result?.upstreamError?.type,
    result?.body?.code,
    result?.code,
    result?.error_code,
  ]
    .filter((v) => typeof v === 'string' && v.trim())
    .map((v) => v.trim().toLowerCase())
  if (codes.some((code) => API_REFUSAL_ERROR_CODES.has(code)) || API_ERROR_REFUSAL_RE.test(lowerText)) {
    return 'upstream:api_error_refusal'
  }
  if (UNABLE_TO_RESPOND_RE.test(lowerText)) return 'upstream:unable_to_respond'
  return 'upstream:usage_policy'
}

export function upstreamRiskReason(result, phrases = []) {
  const status = Number(result?.status)
  const httpStatus = Number(result?.providerResult?.http_status ?? result?.upstreamStatus ?? result?.status)
  if (
    status === 401 ||
    status === 429 ||
    httpStatus === 401 ||
    httpStatus === 429 ||
    [result?.body?.error?.type, result?.upstreamError?.type].includes('authentication_error')
  ) {
    return ''
  }
  const error = result?.body?.error
  const text = [
    error?.type,
    error?.code,
    error?.upstream_code,
    result?.upstreamError?.type,
    result?.upstreamError?.code,
    result?.upstreamError?.message,
    error?.message,
    result?.body?.message,
    typeof result?.body === 'string' ? result.body : '',
  ]
    .filter(Boolean)
    .join('\n')
    .toLowerCase()
  // Third-party client billed against extra usage: not a refusal, not risk.
  if (isThirdPartyClientMessage(text)) return ''
  const isRejection = [400, 403, 422].includes(status) || [400, 403, 422].includes(httpStatus)
  const failed = isRejection || result?.ok === false || !!error
  if (
    isRejection &&
    /\b(?:flag(?:ged)?[\s_-]+(?:this\s+|the\s+)?session|session[\s_-]+(?:was\s+|has\s+been\s+)?flagged)\b/.test(text)
  ) {
    return 'upstream:flagged_session'
  }
  if (isUpstreamRefusal(result) || (failed && (isUsagePolicyErrorMessage(text) || API_ERROR_REFUSAL_RE.test(text)))) {
    return classifyUpstreamRefusalSubtype(result, text)
  }
  if (!isRejection) return ''
  return phrases.some((phrase) => text.includes(phrase.trim().toLowerCase())) ? 'upstream:configured_policy' : ''
}

const AUTH_ACCOUNT_BAN_RE =
  /\b(?:organization_disabled|account_disabled|account_suspended|account\s+has\s+been\s+(?:disabled|suspended|banned|terminated)|this\s+organization\s+has\s+been\s+disabled)\b/i

const UPSTREAM_400_GATEWAY_LOCAL_CODES = new Set([
  'invalid_kernel_request',
  'invalid_envelope',
  'classifier_model_incompatible',
  'classifier_runtime_unsupported',
  'classifier_invalid_cache',
  'invalid_request_context',
  'slot_oauth_unavailable',
])
const UPSTREAM_400_LICENSE_CODE_RE =
  /^license_(?:required|expired|not_yet_valid|invalid|binding_mismatch|unconfigured|crag_host_over_quota|crag_host_usage_unverified)$/i
const UPSTREAM_400_ACCOUNT_DISABLED_RE =
  /organization has been disabled|oauth authentication is currently not allowed|organization[^.\n]{0,60}(?:blocked|banned|disabled)|workspace[_\s-]?(?:deactivated|disabled|suspended)|deactivated_workspace|account[_\s-]?(?:disabled|suspended|banned|ineligible)|account has been (?:disabled|suspended|banned|terminated)|tos_violation|verification_required|identity verification is required|location_unsupported|unsupported_region|country,\s*region,\s*or\s*territory\s*not\s*supported/i
const UPSTREAM_400_OVERLOADED_CODES = new Set([
  'overloaded_error',
  'provider_overloaded',
  'pool_overloaded',
  'server_is_overloaded',
  'slow_down',
])
const UPSTREAM_CAPACITY_OVERLOAD_RE =
  /servers?\s+(?:is|are)(?:\s+currently)?\s+overloaded|selected model is at capacity/i
const UPSTREAM_400_TRANSIENT_PROCESSING_RE =
  /an error occurred while processing your request|you can retry your request[\s\S]{0,200}help\.openai\.com[\s\S]{0,200}request id/i

function isUpstream400TransientOverload(codes, text) {
  return (
    codes.some((code) => UPSTREAM_400_OVERLOADED_CODES.has(code)) ||
    UPSTREAM_CAPACITY_OVERLOAD_RE.test(text) ||
    UPSTREAM_400_TRANSIENT_PROCESSING_RE.test(text)
  )
}
const UPSTREAM_400_AUTH_CREDENTIAL_CODES = new Set([
  'authentication_error',
  'oauth_revoked',
  'token_revoked',
  'invalid_grant',
  'invalid_api_key',
  'gemini_oauth_required',
])
const UPSTREAM_400_AUTH_CREDENTIAL_RE =
  /\b(?:token has been revoked|token_revoked|invalidated oauth token|oauth_revoked|invalid_grant|api[_\s-]?key[_\s-]+(?:not[_\s-]+valid|invalid|expired)|invalid[_\s-]+x-api-key|credential[_\s-]+(?:needs refresh|refresh failed|required)|slot has no credential)\b/i
const UPSTREAM_400_BILLING_CREDIT_CODES = new Set([
  'billing_error',
  'insufficient_quota',
  'usage_limit_reached',
  'billing_hard_limit_reached',
])
const UPSTREAM_400_BILLING_CREDIT_RE =
  /credit balance is too low|extra usage required|usage credits? (?:are )?required|out of extra usage|you['’]?ve hit your limit|insufficient[_\s-]?(?:quota|credits?|balance|funds)|billing[_\s-]?(?:hard[_\s-]?limit|not[_\s-]?active|error)|exceeded your current quota|plan does not include/i
const UPSTREAM_400_MODEL_UNAVAILABLE_CODES = new Set([
  'model_not_found',
  'model_not_supported',
  'model_not_allowed',
  'unsupported_model',
  'gemini_model_unavailable',
])
const UPSTREAM_400_MODEL_UNAVAILABLE_RE =
  /\bthe model\b[^.\n]{0,80}\b(?:does not exist|not found|is not supported|not supported|not available|has been (?:deprecated|decommissioned|retired)|access)\b|\b(?:unknown|invalid|unsupported)\s+model(?:\s+(?:id|name))?\b|\bmodel\b[^.\n]{0,60}\b(?:not found|does not exist|is not supported|has been deprecated|has been retired|decommissioned)\b/i
const UPSTREAM_400_CONTEXT_TOO_LONG_CODES = new Set([
  'context_length_exceeded',
  'prompt_too_long',
  'request_too_large',
  'max_tokens_exceeded',
])
const UPSTREAM_400_CONTEXT_TOO_LONG_RE =
  /prompt is too long|input is too long|context[_\s-]?length[_\s-]?exceeded|maximum context length|exceeds? (?:the )?(?:maximum|max) (?:number of )?(?:tokens|context|input|length)|too many (?:input )?tokens|token count exceeds|request (?:payload )?size exceeds|input exceeds the context window|reduce the size of the prompt or conversation history/i
const UPSTREAM_400_TOOL_PAIR_RE =
  /tool_use_id|tool_use[^.\n]{0,120}tool_result|tool_result[^.\n]{0,120}(?:required|missing|expected|without)|no tool (?:output|call) found for function call|function[_\s-]?(?:call|response) turn (?:must come|comes) immediately|number of function response parts|tool_call_id/i
const UPSTREAM_400_THINKING_CODES = new Set(['thinking_incompatible'])
const UPSTREAM_400_THINKING_RE =
  /invalid signature in thinking|thinking(?: or redacted_thinking)? blocks?[^.\n]{0,120}cannot be modified|expected [`'"]?thinking|must contain thinking|each thinking block|thinking\.budget_tokens|adaptive thinking|does not support adaptive|thought[_\s-]?signature|between_tools|reasoning[^.\n]{0,80}encrypted_content|encrypted_content[^.\n]{0,80}reasoning/i
const UPSTREAM_400_SEARCH_OR_CACHE_RE =
  /cache_control|maximum of \d+ blocks with [`'"]?cache_control|`?search_result`?\s+block|web_search_result|encrypted_content/i
const UPSTREAM_400_MEDIA_CODES = new Set([
  'image_too_large',
  'invalid_image',
  'invalid_image_format',
  'invalid_image_url',
])
const UPSTREAM_400_MEDIA_RE =
  /image dimensions? exceed max allowed size|could not process (?:image|pdf|document|audio|video)|image exceeds \d+\s*mb|invalid (?:image|media_type|mime_type|base64)|unsupported (?:image|media|mime|file) (?:type|format)|unable to (?:download|decode|parse) (?:image|media|document)|base64[^.\n]{0,60}(?:invalid|decode|corrupt)|inline_data[^.\n]{0,60}(?:invalid|mime)/i
const UPSTREAM_400_MESSAGE_STRUCTURE_CODES = new Set(['invalid_messages', 'invalid_content'])
const UPSTREAM_400_MESSAGE_STRUCTURE_RE =
  /roles must alternate|conversation must (?:end|start)|final (?:assistant )?message|messages?:[^.\n]{0,80}(?:end|start)[^.\n]{0,80}(?:user|assistant)|must (?:end|start) with a user|must have non-empty content|content blocks? must be non-empty|empty (?:text|content|message|messages)|alternate between user and model|contents[^.\n]{0,60}must not be empty|at least one message|messages[^.\n]{0,40}cannot be empty/i
const UPSTREAM_400_TOOL_SCHEMA_CODES = new Set([
  'invalid_json_schema',
  'invalid_request_schema',
  'invalid_function_parameters',
  'unknown_parameter',
  'missing_required_parameter',
])
const UPSTREAM_400_TOOL_SCHEMA_RE =
  /invalid_json_schema|invalid schema for [`'"]?tools|unsatisfiable schema|additionalProperties|output_config|tool_choice|input_schema|extra inputs are not permitted|input tag\b.+\bdoes not match|field required|input should be|invalid json payload received|unknown name [`'"]|invalid_type|missing required parameter|unknown parameter|\btools\.\d+/i
const UPSTREAM_400_STATE_REF_CODES = new Set([
  'previous_response_not_found',
  'item_not_found',
  'conversation_not_found',
  'thread_not_found',
])
const UPSTREAM_400_STATE_REF_RE =
  /previous_response_id[^.\n]{0,60}(?:not found|invalid|expired)|invalid [`'"]?previous_response_id\b|previous response with id [`'"]?[^\s`'"]+[`'"]? not found|item with id [^\s]+ not found|response [`'"]?resp_[^`'"]+['"`]? not found|conversation (?:id )?[^.\n]{0,60}not found|thread (?:id )?[^.\n]{0,60}not found/i
const UPSTREAM_400_BETA_EXTRA_INPUT_RE =
  /(?:^|[\s"'`:,{(])(?:body\.)?(?:safeguards|speed|thread(?:_id)?|diagnostics|fallbacks|fallback_credit_token|context_management|mcp_servers)(?:\.\d+)?[`'"]?\s*:\s*extra inputs are not permitted\b/i
const UPSTREAM_400_BETA_OR_HEADER_RE =
  /anthropic-beta|unexpected value\(s\)[^.\n]{0,80}beta|invalid beta|beta header|(?:does not support|unsupported)[^.\n]{0,60}\b(?:temperature|top_p|top_k)\b|`?(?:temperature|top_p|top_k)`?\s+(?:is|are|may only be)\s+(?:deprecated|not supported|set to)/i

function classifyUpstream400ContentCategory(codes, text) {
  if (
    codes.some((code) => UPSTREAM_400_CONTEXT_TOO_LONG_CODES.has(code)) ||
    UPSTREAM_400_CONTEXT_TOO_LONG_RE.test(text)
  ) {
    return 'context_too_long'
  }
  if (UPSTREAM_400_TOOL_PAIR_RE.test(text)) {
    return 'tool_pair_broken'
  }
  if (codes.some((code) => UPSTREAM_400_THINKING_CODES.has(code)) || UPSTREAM_400_THINKING_RE.test(text)) {
    return 'thinking_history_broken'
  }
  if (UPSTREAM_400_SEARCH_OR_CACHE_RE.test(text)) {
    return 'search_or_cache_invalid'
  }
  if (codes.some((code) => UPSTREAM_400_MEDIA_CODES.has(code)) || UPSTREAM_400_MEDIA_RE.test(text)) {
    return 'media_invalid'
  }
  if (
    codes.some((code) => UPSTREAM_400_MESSAGE_STRUCTURE_CODES.has(code)) ||
    UPSTREAM_400_MESSAGE_STRUCTURE_RE.test(text)
  ) {
    return 'message_structure_invalid'
  }
  if (UPSTREAM_400_BETA_EXTRA_INPUT_RE.test(text)) {
    return 'beta_or_header_invalid'
  }
  if (codes.some((code) => UPSTREAM_400_TOOL_SCHEMA_CODES.has(code)) || UPSTREAM_400_TOOL_SCHEMA_RE.test(text)) {
    return 'tool_schema_invalid'
  }
  if (codes.some((code) => UPSTREAM_400_STATE_REF_CODES.has(code)) || UPSTREAM_400_STATE_REF_RE.test(text)) {
    return 'state_reference_invalid'
  }
  if (UPSTREAM_400_BETA_OR_HEADER_RE.test(text)) {
    return 'beta_or_header_invalid'
  }
  return ''
}

function makeUpstream400Verdict(category, status = 400) {
  const key = Object.hasOwn(UPSTREAM_400_CATEGORIES, category) ? category : 'unknown'
  const meta = UPSTREAM_400_CATEGORIES[key]
  return {
    status,
    category: key,
    group: meta.group,
    blockSession: meta.blockSession,
    skipReason: meta.blockSession ? '' : key,
    reason: meta.blockSession ? upstream400ReasonFor(key) : '',
    label: meta.label,
  }
}

const GEMINI_LOCAL_WORKER_INVALID_CODES = new Set([
  'invalid_json',
  'invalid_envelope',
  'invalid_wire_protocol',
  'body_read',
  'invalid_request_id',
  'invalid_stream',
  'invalid_system_prompt_mode',
  'invalid_crag_prompt',
  'invalid_rules_config',
  'invalid_conversation',
  'invalid_conversation_id',
  'prompt_part_too_long',
  'context_length_exceeded',
  'request_size',
])

const GEMINI_NON_UNSUPPORTED_CODES = new Set([
  'gemini_content_rejected',
  'gemini_unsupported_turn',
  'gemini_session_conflict',
  'gemini_operation_busy',
  'conversation_not_found',
  'resume_not_found',
  'mcp_slot_not_found',
  'gemini_tool_call_required',
  'gemini_inference_cancelled',
  'gemini_inference_timeout',
  'gemini_native_bridge_timeout',
  'gemini_native_worker_unavailable',
  'gemini_inference_start_failed',
  'gemini_host_protocol_error',
  'gemini_proxy_error',
  'gemini_proxy_unavailable',
  'gemini_proxy_calibration_mismatch',
  'gemini_native_config_invalid',
  'gemini_subscription_sync_pending',
  'gemini_quota_exhausted',
  'gemini_pool_overloaded',
  'gemini_no_account',
  'gemini_upstream_unavailable',
  'gemini_oauth_required',
  'gemini_api_key_invalid',
  'gemini_auth_failed',
  'gemini_account_suspended',
  'gemini_account_ineligible',
  'gemini_account_verification_required',
  'gemini_location_unsupported',
  'gemini_client_unsupported',
  'partial_output_nonretryable',
  'idle_timeout',
  'first_byte_timeout',
  'turn_timeout',
  'bridge_disconnected',
])

function makeGeminiUpstreamUnsupportedVerdict(category, { status = 400, blockSession = true } = {}) {
  const key =
    Object.hasOwn(GEMINI_UPSTREAM_UNSUPPORTED_EXTRA_CATEGORIES, category) ||
    Object.hasOwn(UPSTREAM_400_CATEGORIES, category)
      ? category
      : 'unknown'
  const label = geminiUpstreamUnsupportedCategoryLabel(key) || '上游不支持'
  return {
    status,
    category: key,
    group: blockSession ? 'session_block' : 'skip',
    blockSession,
    skipReason: blockSession ? '' : key,
    reason: blockSession ? geminiUpstreamUnsupportedReasonFor(key) : '',
    label,
  }
}

/**
 * Classify a real Gemini upstream semantic/request rejection that should block
 * the caller session for 10 minutes and return HTTP 400 ("上游不支持").
 *
 * Scoped to real upstream errors on the Gemini channel:
 * - Pre-commit real Google upstream 400 / 413 / 422 (after excluding local/account/auth/billing)
 * - Pre-commit real upstream 404 model unavailable (`gemini_model_unavailable`)
 * - `acp_builtin_tool_denied` (both pre-commit and thought-only post-commit where CRAGGemini
 *   guarantees zero visible API output)
 *
 * Returns `null` when the error is outside this scope (e.g. localError, non-ACP committed errors,
 * content/policy refusal, 401/403/429/5xx, timeout, cancel, bridge/proxy/license).
 */
export function classifyGeminiUpstreamUnsupported(result, { phrases = [], classifier = null } = {}) {
  if (
    !result ||
    result.ok === true ||
    result.upstreamExecutions === 0 ||
    result.transportError === true ||
    result.via === 'kernel-preflight' ||
    result.localError === true ||
    result.contentRejected === true ||
    result.finalState === 'content_filter'
  ) {
    return null
  }
  const error = result?.body?.error
  const workerCode = String(result?.workerCode || error?.worker_code || '')
    .trim()
    .toLowerCase()
  const codes = [
    workerCode,
    error?.code,
    error?.upstream_code,
    error?.type,
    result?.upstreamError?.code,
    result?.upstreamError?.type,
    result?.code,
    result?.error_code,
  ]
    .filter((v) => typeof v === 'string' && v.trim())
    .map((v) => v.trim().toLowerCase())
  const isAcpBuiltinToolDenied = workerCode === 'acp_builtin_tool_denied' || codes.includes('acp_builtin_tool_denied')
  if (result.committed === true && !isAcpBuiltinToolDenied) {
    return null
  }
  const text = [
    error?.type,
    error?.code,
    error?.upstream_code,
    result?.upstreamError?.type,
    result?.upstreamError?.code,
    result?.upstreamError?.message,
    error?.message,
    result?.body?.message,
    typeof result?.body === 'string' ? result.body : '',
  ]
    .filter(Boolean)
    .join('\n')

  // Preserve dedicated content/policy refusal pipelines (refusal_guards + permanent session block).
  if (codes.includes('gemini_content_rejected') || upstreamRiskReason(result, phrases)) {
    return null
  }

  // Never misclassify local worker/host/proxy/account/auth/quota/timeout/cancel/context-overflow errors.
  if (
    codes.some((code) => GEMINI_NON_UNSUPPORTED_CODES.has(code) || UPSTREAM_400_LICENSE_CODE_RE.test(code)) ||
    result?.details?.reason === 'prompt_part_too_long' ||
    result?.details?.reason === 'context_length_exceeded' ||
    workerCode === 'context_length_exceeded'
  ) {
    return null
  }

  const status = Number(result?.providerResult?.http_status ?? result?.upstreamStatus ?? result?.status) || 0

  // 1. ACP built-in tool denied by upstream/kernel contract.
  if (isAcpBuiltinToolDenied) {
    return makeGeminiUpstreamUnsupportedVerdict('acp_builtin_tool_denied', {
      status: status || 400,
      blockSession: true,
    })
  }

  // Generic 5xx/empty-stream inference failures (except acp_builtin_tool_denied above) stay outside.
  if (codes.includes('gemini_inference_invalid_output') || codes.includes('gemini_inference_failed')) {
    return null
  }

  // 2. Real upstream 404 model unavailable.
  if (status === 404 && (codes.includes('gemini_model_unavailable') || codes.includes('model_not_found'))) {
    return makeGeminiUpstreamUnsupportedVerdict('model_unavailable', { status: 404, blockSession: true })
  }

  // 3. Real Google upstream 400 / 413 / 422.
  if (status !== 400 && status !== 413 && status !== 422) {
    return null
  }

  if (classifier?.purpose === 'auto_mode_classifier') {
    return makeGeminiUpstreamUnsupportedVerdict('auto_mode_classifier', { status, blockSession: false })
  }
  if (result.credential_ensure_failed === true) {
    return makeGeminiUpstreamUnsupportedVerdict('auth_credential', { status, blockSession: false })
  }
  if (
    codes.some(
      (code) =>
        UPSTREAM_400_GATEWAY_LOCAL_CODES.has(code) ||
        GEMINI_LOCAL_WORKER_INVALID_CODES.has(code) ||
        UPSTREAM_400_LICENSE_CODE_RE.test(code),
    )
  ) {
    return makeGeminiUpstreamUnsupportedVerdict('gateway_local', { status, blockSession: false })
  }
  if (AUTH_ACCOUNT_BAN_RE.test(text) || UPSTREAM_400_ACCOUNT_DISABLED_RE.test(text)) {
    return makeGeminiUpstreamUnsupportedVerdict('account_disabled', { status, blockSession: false })
  }
  if (
    codes.some((code) => UPSTREAM_400_AUTH_CREDENTIAL_CODES.has(code)) ||
    UPSTREAM_400_AUTH_CREDENTIAL_RE.test(text)
  ) {
    return makeGeminiUpstreamUnsupportedVerdict('auth_credential', { status, blockSession: false })
  }
  if (isUpstream400TransientOverload(codes, text)) {
    return makeGeminiUpstreamUnsupportedVerdict('upstream_overloaded', { status, blockSession: false })
  }
  if (isThirdPartyClientMessage(text)) {
    return makeGeminiUpstreamUnsupportedVerdict('third_party_client', { status, blockSession: true })
  }
  if (codes.some((code) => UPSTREAM_400_BILLING_CREDIT_CODES.has(code)) || UPSTREAM_400_BILLING_CREDIT_RE.test(text)) {
    return makeGeminiUpstreamUnsupportedVerdict('billing_credit', { status, blockSession: false })
  }
  if (
    codes.some((code) => UPSTREAM_400_MODEL_UNAVAILABLE_CODES.has(code)) ||
    UPSTREAM_400_MODEL_UNAVAILABLE_RE.test(text)
  ) {
    return makeGeminiUpstreamUnsupportedVerdict('model_unavailable', { status, blockSession: true })
  }

  const contentCategory = classifyUpstream400ContentCategory(codes, text)
  if (contentCategory) {
    return makeGeminiUpstreamUnsupportedVerdict(contentCategory, {
      status,
      blockSession: contentCategory !== 'context_too_long',
    })
  }
  if (status === 413) {
    return makeGeminiUpstreamUnsupportedVerdict('payload_too_large', { status, blockSession: true })
  }
  if (status === 422) {
    return makeGeminiUpstreamUnsupportedVerdict('unprocessable_entity', { status, blockSession: true })
  }
  return makeGeminiUpstreamUnsupportedVerdict('unknown', { status, blockSession: true })
}

/**
 * Classify a real upstream HTTP 400 response and decide whether the caller session
 * must be blocked for 10 minutes (`blockSession: true`) or cleaned/skipped (`false`).
 * Returns `null` when `result` is not a real upstream HTTP 400.
 */
export function classifyUpstream400(result, { phrases = [], classifier = null } = {}) {
  if (
    !result ||
    result.ok === true ||
    result.upstreamExecutions === 0 ||
    result.transportError === true ||
    result.via === 'kernel-preflight'
  ) {
    return null
  }
  const status = Number(result?.providerResult?.http_status ?? result?.upstreamStatus ?? result?.status) || 0
  if (status !== 400) return null
  if (classifier?.purpose === 'auto_mode_classifier') return makeUpstream400Verdict('auto_mode_classifier', status)
  if (result.credential_ensure_failed === true) return makeUpstream400Verdict('auth_credential', status)

  const error = result?.body?.error
  const responseError = result?.body?.response?.error
  const codes = [
    error?.code,
    error?.upstream_code,
    error?.type,
    responseError?.code,
    responseError?.type,
    result?.upstreamError?.code,
    result?.upstreamError?.type,
    result?.code,
    result?.error_code,
  ]
    .filter((v) => typeof v === 'string' && v.trim())
    .map((v) => v.trim().toLowerCase())
  const text = [
    error?.type,
    error?.code,
    error?.upstream_code,
    responseError?.type,
    responseError?.code,
    responseError?.message,
    result?.upstreamError?.type,
    result?.upstreamError?.code,
    result?.upstreamError?.message,
    error?.message,
    result?.body?.message,
    typeof result?.body === 'string' ? result.body : '',
  ]
    .filter(Boolean)
    .join('\n')

  // 1. Non-session exclusions (cleaned out so account/billing/credential/gateway issues never lock user sessions).
  if (codes.some((code) => UPSTREAM_400_GATEWAY_LOCAL_CODES.has(code) || UPSTREAM_400_LICENSE_CODE_RE.test(code))) {
    return makeUpstream400Verdict('gateway_local', status)
  }
  if (AUTH_ACCOUNT_BAN_RE.test(text) || UPSTREAM_400_ACCOUNT_DISABLED_RE.test(text)) {
    return makeUpstream400Verdict('account_disabled', status)
  }
  if (
    codes.some((code) => UPSTREAM_400_AUTH_CREDENTIAL_CODES.has(code)) ||
    UPSTREAM_400_AUTH_CREDENTIAL_RE.test(text)
  ) {
    return makeUpstream400Verdict('auth_credential', status)
  }
  // OpenAI occasionally wraps transient capacity/server-overload failures in HTTP 400.
  if (isUpstream400TransientOverload(codes, text)) {
    return makeUpstream400Verdict('upstream_overloaded', status)
  }
  // Check third-party extra-usage rejection BEFORE account billing_credit because its wording mentions "extra usage".
  if (isThirdPartyClientMessage(text)) {
    return makeUpstream400Verdict('third_party_client', status)
  }
  if (codes.some((code) => UPSTREAM_400_BILLING_CREDIT_CODES.has(code)) || UPSTREAM_400_BILLING_CREDIT_RE.test(text)) {
    return makeUpstream400Verdict('billing_credit', status)
  }
  if (
    codes.some((code) => UPSTREAM_400_MODEL_UNAVAILABLE_CODES.has(code)) ||
    UPSTREAM_400_MODEL_UNAVAILABLE_RE.test(text)
  ) {
    return makeUpstream400Verdict('model_unavailable', status)
  }

  // 2. Session-poisoned / deterministic loop 400 categories (block session for 10m).
  if (upstreamRiskReason(result, phrases)) {
    return makeUpstream400Verdict('policy_refusal', status)
  }
  const contentCategory = classifyUpstream400ContentCategory(codes, text)
  return makeUpstream400Verdict(contentCategory || 'unknown', status)
}

/**
 * Orthogonal post-hop error classifier so risk feedback never confuses protocol
 * 400s, third-party billing rejections, or auth bans with content refusals.
 */
export function classifyUpstreamError(result, phrases = []) {
  const status = Number(result?.providerResult?.http_status ?? result?.upstreamStatus ?? result?.status) || 0
  const error = result?.body?.error
  const text = [
    error?.type,
    error?.code,
    error?.upstream_code,
    result?.upstreamError?.type,
    result?.upstreamError?.code,
    result?.upstreamError?.message,
    error?.message,
    result?.body?.message,
    typeof result?.body === 'string' ? result.body : '',
  ]
    .filter(Boolean)
    .join('\n')
  if (isThirdPartyClientMessage(text)) return { bucket: 'third_party', reason: '', status }
  const reason = upstreamRiskReason(result, phrases)
  if (reason) return { bucket: 'policy', reason, status }
  if ((status === 401 || status === 403) && AUTH_ACCOUNT_BAN_RE.test(text)) {
    return { bucket: 'auth_suspect', reason: 'upstream:auth_ban_suspect', status }
  }
  if (status === 400 || status === 409 || status === 410) {
    return { bucket: 'protocol', reason: '', status }
  }
  return { bucket: 'other', reason: '', status }
}

function renderSessionBlockTemplate(template, { u400Label = '', expiresAt = '', punishment = {} } = {}) {
  const categorySuffix = u400Label ? `（${u400Label}）` : ''
  const expiresSuffix = expiresAt ? `（至 ${expiresAt}）` : ''
  const expiresSuffixEn = expiresAt ? ` until ${expiresAt}` : ''
  const target = punishment.sessionBlocked
    ? punishment.deviceBlocked
      ? ['已封禁当前会话和设备', 'Both the session and device have been blocked']
      : ['已封锁当前会话', 'The session has been blocked']
    : punishment.deviceBlocked
      ? ['已封禁当前设备', 'The device has been blocked']
      : ['本次请求已拒绝', 'The request has been rejected']
  return String(template || '')
    .replaceAll('{category_suffix}', categorySuffix)
    .replaceAll('{expires_suffix}', expiresSuffix)
    .replaceAll('{expires_suffix_en}', expiresSuffixEn)
    .replaceAll('{punishment}', target[0])
    .replaceAll('{punishment_en}', target[1])
}

const GEMINI_RESOURCE_EXHAUSTED_429_RE = /resource\s+has\s+been\s+exhausted|\bresource_exhausted\b/i
const GEMINI_TRUNCATED_COOLDOWN_FLAG_RE = /"cooldown_fast_fail"\s*:\s*true/i
const GEMINI_NON_BAN_429_CODES = new Set([
  'gemini_pool_overloaded',
  'gemini_no_account',
  'pool_exhausted',
  'session_queue_timeout',
  'cooldown_fast_fail',
])

export function isGeminiNonBan429Code(code) {
  return typeof code === 'string' && GEMINI_NON_BAN_429_CODES.has(code.trim().toLowerCase())
}

// google.rpc detail types that mean "a quota ran out", as opposed to an upstream content /
// abuse rejection that reuses the same RESOURCE_EXHAUSTED wording (#4054).
const GEMINI_QUOTA_DETAIL_TYPE_RE = /\b(quotafailure|retryinfo)\b/i
const GEMINI_QUOTA_DETAIL_KEYS = Object.freeze([
  'quotaMetric',
  'quota_metric',
  'quotaId',
  'quota_id',
  'quotaValue',
  'quota_value',
  'quotaResetDelay',
  'quotaResetTimeStamp',
  'retryDelay',
  'retry_delay',
])
// Details that carry neither a quota signal nor anything else we can read: Google adds types over
// time, so these must not be read as "no quota detail, therefore content".
const GEMINI_NEUTRAL_DETAIL_TYPE_RE = /\b(errorinfo|help|localizedmessage|debuginfo|badrequest)\b/i

function unwrapGemini429Object(value) {
  if (!value || typeof value !== 'object') return null
  if (Array.isArray(value)) {
    const first = value[0]
    return first && typeof first === 'object' && !Array.isArray(first) ? first : null
  }
  return value
}

function parseGemini429BodyObject(body) {
  if (body && typeof body === 'object') return unwrapGemini429Object(body)
  if (typeof body === 'string') {
    const trimmed = body.trim()
    const isJsonContainer =
      (trimmed.startsWith('{') && trimmed.endsWith('}')) || (trimmed.startsWith('[') && trimmed.endsWith(']'))
    if (trimmed.length <= 65_536 && isJsonContainer) {
      try {
        return unwrapGemini429Object(JSON.parse(trimmed))
      } catch {
        // Fall back to raw string matching in collectGemini429ErrorText.
      }
    }
  }
  return null
}

function collectGemini429ErrorDetails(result, bodyObj = parseGemini429BodyObject(result?.body)) {
  const out = []
  for (const candidate of [bodyObj?.error?.details, bodyObj?.details, result?.upstreamError?.details]) {
    if (Array.isArray(candidate)) out.push(...candidate.filter((item) => item && typeof item === 'object'))
  }
  return out
}

/** @returns {'quota'|'neutral'|'unknown'} what one google.rpc detail says about quota (#4054). */
function gemini429DetailKind(item) {
  const type = String(item?.['@type'] ?? item?.type ?? '')
  if (GEMINI_QUOTA_DETAIL_TYPE_RE.test(type)) return 'quota'
  const metadata = item.metadata && typeof item.metadata === 'object' ? item.metadata : null
  for (const key of GEMINI_QUOTA_DETAIL_KEYS) {
    if (item[key] != null || metadata?.[key] != null) return 'quota'
  }
  if (Array.isArray(item.violations)) {
    for (const violation of item.violations) {
      if (!violation || typeof violation !== 'object') continue
      if (GEMINI_QUOTA_DETAIL_KEYS.some((key) => violation[key] != null)) return 'quota'
    }
  }
  return type && GEMINI_NEUTRAL_DETAIL_TYPE_RE.test(type) ? 'neutral' : 'unknown'
}

function collectGemini429ErrorText(result, bodyObj = parseGemini429BodyObject(result?.body)) {
  const error = bodyObj?.error
  return [
    typeof error === 'string' ? error : '',
    error?.code,
    error?.upstream_code,
    error?.worker_code,
    error?.type,
    error?.status,
    error?.upstream_reason,
    error?.message,
    typeof error?.error === 'string' ? error.error : '',
    bodyObj?.code,
    bodyObj?.upstream_code,
    bodyObj?.worker_code,
    bodyObj?.type,
    typeof bodyObj?.status === 'string' ? bodyObj.status : '',
    bodyObj?.upstream_reason,
    bodyObj?.message,
    result?.upstreamError?.code,
    result?.upstreamError?.upstream_code,
    result?.upstreamError?.type,
    result?.upstreamError?.status,
    result?.upstreamError?.message,
    result?.workerCode,
    result?.upstreamReason,
    result?.upstreamCode,
    result?.code,
    result?.message,
    !bodyObj && typeof result?.body === 'string' ? result.body : '',
  ]
    .filter(Boolean)
    .join('\n')
}

/**
 * True when a Gemini upstream response is a real HTTP 429 eligible for the 10m
 * session ban (excluding gateway-local rejections, worker cooldown fast-fails,
 * account-level `Individual quota reached`, zero upstream attempts, or transport failures).
 */
export function isGeminiUpstream429(result) {
  const bodyObj = parseGemini429BodyObject(result?.body)
  const hasTruncatedCooldownFlag =
    !bodyObj &&
    typeof result?.body === 'string' &&
    /^[[{]/.test(result.body.trimStart()) &&
    GEMINI_TRUNCATED_COOLDOWN_FLAG_RE.test(result.body)
  if (
    !result ||
    result.ok === true ||
    result.upstreamExecutions === 0 ||
    result.transportError === true ||
    result.localError === true ||
    result.cooldownFastFail === true ||
    bodyObj?.cooldown_fast_fail === true ||
    bodyObj?.error?.cooldown_fast_fail === true ||
    hasTruncatedCooldownFlag ||
    result.via === 'kernel-preflight'
  ) {
    return false
  }
  const text = collectGemini429ErrorText(result, bodyObj)
  if (isGeminiCooldownFastFailMessage(text) || isIndividualQuotaReachedMessage(text)) {
    return false
  }
  const error = bodyObj?.error
  const codes = [
    error?.code,
    error?.upstream_code,
    error?.worker_code,
    error?.type,
    bodyObj?.code,
    bodyObj?.upstream_code,
    bodyObj?.worker_code,
    bodyObj?.type,
    result?.upstreamError?.code,
    result?.upstreamError?.upstream_code,
    result?.upstreamError?.type,
    result?.workerCode,
    result?.upstreamCode,
    result?.code,
    result?.error_code,
  ]
    .filter((v) => typeof v === 'string' && v.trim())
    .map((v) => v.trim().toLowerCase())
  if (codes.some((c) => GEMINI_NON_BAN_429_CODES.has(c))) return false
  const status = Number(result?.providerResult?.http_status ?? result?.upstreamStatus ?? result?.status) || 0
  if (status === 429) return true
  return codes.includes('gemini_quota_exhausted') || codes.includes('resource_exhausted')
}

/**
 * True when Google upstream returned 429 with fixed `Resource has been exhausted` /
 * `RESOURCE_EXHAUSTED`, which must be treated as a JEV refusal guard (persisting
 * prompt fingerprint + similarity signature + session/device bans).
 */
export function isGeminiResourceExhausted429(result) {
  if (!isGeminiUpstream429(result)) return false
  return GEMINI_RESOURCE_EXHAUSTED_429_RE.test(collectGemini429ErrorText(result))
}

/**
 * Which flavour of `RESOURCE_EXHAUSTED` a Gemini 429 is, for the log only (#4054).
 *
 * Google answers a real quota run-out with a `google.rpc.QuotaFailure` detail (and usually a
 * `RetryInfo` / `quotaResetDelay`), while an upstream content/abuse rejection carries the same
 * `Resource has been exhausted` wording with no quota detail at all. The ban decision does not
 * read this: both still take the same session block, and the classification stays advisory so a
 * new Google detail shape degrades to `unknown` rather than changing enforcement.
 *
 * @returns {'quota'|'content'|'unknown'|''} `''` when the result is not a Gemini 429 refusal.
 */
export function geminiResourceExhausted429Flavour(result) {
  if (!isGeminiResourceExhausted429(result)) return ''
  const bodyObj = parseGemini429BodyObject(result?.body)
  const details = collectGemini429ErrorDetails(result, bodyObj)
  if (!details.length) return 'content'
  let sawQuotaDetail = false
  let sawUnknownDetail = false
  for (const item of details) {
    const kind = gemini429DetailKind(item)
    if (kind === 'quota') sawQuotaDetail = true
    else if (kind === 'unknown') sawUnknownDetail = true
  }
  if (sawQuotaDetail) return 'quota'
  // A detail we do not recognise may well be a new quota shape: say so instead of guessing.
  return sawUnknownDetail ? 'unknown' : 'content'
}

export function sessionBlockCopyScenario(reason = '') {
  const ban = String(reason || '').trim()
  if (ban === 'upstream:flagged_session') return 'flagged_session'
  if (isGemini429Reason(ban)) return 'gemini_429'
  if (ban === 'upstream:reasoning_extraction') return 'reasoning_extraction'
  if (ban === 'upstream:api_error_refusal') return 'api_error_refusal'
  if (ban === 'upstream:unable_to_respond') return 'unable_to_respond'
  if (ban === 'upstream:usage_policy' || ban === 'upstream_refusal' || ban === 'refusal') return 'unable_to_respond'
  if (isGeminiUpstreamUnsupportedReason(ban)) return 'gemini_upstream_unsupported'
  if (isUpstream400Reason(ban)) {
    return upstream400CategoryFromReason(ban) === 'third_party_client' ? 'third_party_client' : 'upstream_400'
  }
  return 'jev_session'
}

/**
 * Resolve the client-facing copy for a blocked session (or commercial 400 notice).
 *
 * - Commercial 400 notice OFF (default): returns gentle per-reason text for upstream
 *   triggers (flagged_session / api_error_refusal / reasoning_extraction / unable_to_respond /
 *   upstream_400 / gemini_upstream_unsupported) while preserving existing JEV permanent-session wording.
 * - Commercial 400 notice ON: returns the selected preset's tailored copy for the
 *   matching scenario.
 */
export function resolveSessionBlockCopy({
  reason = '',
  expiresAt = '',
  policy = null,
  punishment = { sessionBlocked: true },
  provider = 'Anthropic',
} = {}) {
  const ban = String(reason || '')
    .replace(/\s+/g, ' ')
    .trim()
    .slice(0, 80)
  const u400Category = isUpstream400Reason(ban) ? upstream400CategoryFromReason(ban) : ''
  const u400Label = u400Category ? upstream400CategoryLabel(u400Category) : ''
  const geminiCategory = isGeminiUpstreamUnsupportedReason(ban) ? geminiUpstreamUnsupportedCategoryFromReason(ban) : ''
  const geminiLabel =
    geminiCategory && geminiCategory !== 'unknown' ? geminiUpstreamUnsupportedCategoryLabel(geminiCategory) : ''
  const scenario = sessionBlockCopyScenario(ban)
  const blockMinutes = sessionBlockDurationMinutes(policy)
  if (isGemini429Reason(ban)) {
    return {
      message: gemini429BlockMessage(blockMinutes),
      scenario,
      presetId: '',
      u400Category: '',
    }
  }
  const commercialEnabled = policy?.risk_audit?.commercial_400_notice_enabled === true

  if (commercialEnabled) {
    const presetId =
      normalizeSessionBlockCopyPreset(policy?.risk_audit?.commercial_400_preset) || DEFAULT_COMMERCIAL_400_PRESET
    const preset = SESSION_BLOCK_COPY_PRESET_MAP.get(presetId) || SESSION_BLOCK_COPY_TEMPLATES[0]
    const template = preset.messages[scenario] || preset.messages.jev_session
    return {
      message: renderSessionBlockTemplate(template.replaceAll('Anthropic', provider || '上游'), {
        u400Label: u400Label || geminiLabel,
        expiresAt,
        punishment,
      }),
      scenario,
      presetId: preset.id,
      u400Category,
      ...(geminiCategory ? { geminiCategory } : {}),
    }
  }

  if (isGeminiUpstreamUnsupportedReason(ban)) {
    const suffix = geminiLabel ? `（${geminiLabel}）` : ''
    const message = expiresAt
      ? `上游不支持${suffix}，当前会话已临时封禁至 ${expiresAt}，请开启新会话或稍后再试。`
      : `上游不支持${suffix}，请调整请求或开启新会话后重试。`
    return { message, scenario, presetId: '', u400Category: '', geminiCategory }
  }

  if (ban === 'upstream:flagged_session') {
    return {
      message: `此会话已被 ${provider || '上游'} 标记，请勿继续使用，请开启新会话。`,
      scenario,
      presetId: '',
      u400Category,
    }
  }
  if (ban === 'upstream:reasoning_extraction') {
    return {
      message: renderSessionBlockTemplate(
        '此会话触发上游推理提取违规拒答（Reasoning Extraction），{punishment}，请停止重试。',
        { punishment },
      ),
      scenario,
      presetId: '',
      u400Category,
    }
  }
  if (ban === 'upstream:api_error_refusal') {
    return {
      message: renderSessionBlockTemplate('此会话触发违规拒答（API Error Refusal），{punishment}，请停止重试。', {
        punishment,
      }),
      scenario,
      presetId: '',
      u400Category,
    }
  }
  if (ban === 'upstream:unable_to_respond') {
    return {
      message: renderSessionBlockTemplate('此会话触发上游策略违规（Unable to Respond），{punishment}，请开启新会话。', {
        punishment,
      }),
      scenario,
      presetId: '',
      u400Category,
    }
  }
  if (ban === 'upstream:usage_policy' || ban === 'upstream_refusal' || ban === 'refusal') {
    return {
      message: expiresAt
        ? `此会话触发上游使用政策限制，已临时封锁至 ${expiresAt}，请开启新会话或稍后再试。`
        : '此会话触发上游使用政策限制，已封锁当前会话，请开启新会话。',
      scenario,
      presetId: '',
      u400Category,
    }
  }
  if (isUpstream400Reason(ban)) {
    const sessionBlocked = punishment?.sessionBlocked !== false
    const message = expiresAt
      ? u400Label
        ? `此会话因上游 400 错误（${u400Label}）已临时封禁至 ${expiresAt}，请开启新会话或稍后再试。`
        : `此会话因上游 400 错误已临时封禁至 ${expiresAt}，请开启新会话或稍后再试。`
      : !sessionBlocked
        ? u400Label
          ? `本次请求因上游 400 错误（${u400Label}）被拒绝，请调整请求或开启新会话后重试。`
          : '本次请求因上游 400 错误被拒绝，请调整请求或开启新会话后重试。'
        : u400Label
          ? `此会话因上游 400 错误（${u400Label}）已被封锁，请开启新会话。`
          : '此会话因上游 400 错误已被封锁，请开启新会话。'
    return { message, scenario, presetId: '', u400Category }
  }
  const message = expiresAt
    ? `此会话已临时封禁至 ${expiresAt}，请开启新会话或稍后再试。`
    : '此会话已封禁，请勿继续使用此会话。'
  return { message, scenario, presetId: '', u400Category }
}

function refusalBlockSuffix(match, policy, provider) {
  if (!match || typeof match !== 'object') return null
  if (match.kind === 'device') {
    const ban = String(match.row?.reason || '')
      .replace(/\s+/g, ' ')
      .trim()
      .slice(0, 80)
    const expiresAt = match.row?.expires_at
    const session = match.row?.subject_kind === 'session'
    if (session || expiresAt || (match.row?.identity_value && match.row.identity_value !== match.row.device_id)) {
      if (session) {
        const resolved = resolveSessionBlockCopy({ reason: ban, expiresAt, policy, provider })
        return {
          message: resolved.message,
          standalone: true,
          details: {
            reason: 'session',
            ban_reason: ban,
            session_block_scenario: resolved.scenario,
            ...(resolved.presetId ? { copy_preset: resolved.presetId } : {}),
            ...(resolved.u400Category ? { upstream_400_category: resolved.u400Category } : {}),
            ...(resolved.geminiCategory ? { gemini_upstream_unsupported_category: resolved.geminiCategory } : {}),
            ...(expiresAt ? { expires_at: expiresAt } : {}),
          },
        }
      }
      const u400Category = isUpstream400Reason(ban) ? upstream400CategoryFromReason(ban) : ''
      return {
        message: expiresAt ? `此设备已封禁至 ${expiresAt}。` : '此设备已永久封禁。',
        standalone: true,
        details: {
          reason: 'device',
          ban_reason: ban,
          ...(u400Category ? { upstream_400_category: u400Category } : {}),
          ...(expiresAt ? { expires_at: expiresAt } : {}),
        },
      }
    }
    return {
      message: ban ? ` 该设备此前已被封禁（${ban}）。` : ' 该设备此前已被封禁。',
      details: ban ? { reason: 'device', ban_reason: ban } : { reason: 'device' },
    }
  }
  if (match.kind === 'session') {
    const ban = String(match.row?.reason || '')
      .replace(/\s+/g, ' ')
      .trim()
      .slice(0, 80)
    const jevBlocked = ban.startsWith('jev:')
    if (jevBlocked && policy?.risk_audit?.commercial_400_notice_enabled !== true) {
      return {
        message: '此会话已封禁，请开启新会话。',
        standalone: true,
        details: { reason: 'session', ban_reason: ban },
      }
    }
    const resolved = resolveSessionBlockCopy({ reason: ban || 'upstream_refusal', policy, provider })
    return {
      message: resolved.message,
      standalone: true,
      details: {
        reason: 'session',
        ...(ban ? { ban_reason: ban } : {}),
        session_block_scenario: resolved.scenario,
        ...(resolved.presetId ? { copy_preset: resolved.presetId } : {}),
      },
    }
  }
  if (match.kind === 'similar') {
    const score = Number(match.score)
    const finite = Number.isFinite(score)
    const pct = finite ? Math.round(score * 100) : null
    return {
      message:
        pct == null ? ' 当前提示词与曾被拒答的内容相似。' : ` 当前提示词与曾被拒答的内容相似（相似度 ${pct}%）。`,
      details: finite ? { reason: 'similar', score } : { reason: 'similar' },
    }
  }
  if (match.kind === 'exact') {
    return {
      message: ' 当前提示词与曾被拒答的内容完全一致。',
      details: { reason: 'exact' },
    }
  }
  return null
}

/** Original sentence stays; a match only appends why this call was blocked. */
export function refusalGuardError(requestId, match, policy = null, provider = 'Anthropic') {
  const extra = refusalBlockSuffix(match, policy, provider)
  const blockedBy =
    match?.kind === 'device' && match?.row?.subject_kind === 'session' ? 'session' : match?.kind || 'exact'
  return makeRefusalGuardError({
    requestId,
    blockedBy,
    sourceRequestId: match?.row?.source_request_id,
    message: extra?.standalone ? extra.message : refusalGuardMessage(provider) + (extra?.message || ''),
    details: extra?.details,
  })
}

/** Client-facing non-retryable 400 error for Gemini upstream-unsupported rejections. */
export function makeGeminiUpstreamUnsupportedClientError({
  requestId = null,
  reason = GEMINI_UPSTREAM_UNSUPPORTED_REASON,
  category = '',
  expiresAt = null,
  policy = null,
} = {}) {
  const normalizedReason = String(reason || GEMINI_UPSTREAM_UNSUPPORTED_REASON).slice(0, 80)
  const resolved = resolveSessionBlockCopy({
    reason: normalizedReason,
    expiresAt: expiresAt || '',
    policy,
  })
  const effectiveCategory = category || resolved.geminiCategory || ''
  return makeRefusalGuardError({
    requestId,
    blockedBy: 'session',
    message: resolved.message || GEMINI_UPSTREAM_UNSUPPORTED_MESSAGE,
    details: {
      reason: 'session',
      ban_reason: normalizedReason,
      session_block_scenario: resolved.scenario || 'gemini_upstream_unsupported',
      ...(resolved.presetId ? { copy_preset: resolved.presetId } : {}),
      ...(effectiveCategory ? { gemini_upstream_unsupported_category: effectiveCategory } : {}),
      ...(expiresAt ? { expires_at: expiresAt } : {}),
    },
  })
}

const DEVICE_ID_MIN = 8
const DEVICE_ID_MAX = 200

function headerValueOf(headers, name) {
  if (!headers || typeof headers !== 'object') return ''
  if (Object.hasOwn(headers, name) && headers[name] != null) {
    const raw = headers[name]
    return Array.isArray(raw) ? String(raw[0] ?? '') : String(raw)
  }
  const want = String(name).toLowerCase()
  for (const [k, v] of Object.entries(headers)) {
    if (String(k).toLowerCase() !== want || v == null) continue
    return Array.isArray(v) ? String(v[0] ?? '') : String(v)
  }
  return ''
}

/** Inbound client device. Never the slot's rewritten outbound id, and never IP/UA/API key. */
export function inboundRefusalDeviceId({ inbound, body, headers } = {}) {
  return refusalAuditIdentity({ inbound, body, headers }).deviceId
}

/**
 * Risk identity of the caller. `trustDevice: false` (an API key with
 * `device_id_trust = 'untrusted'`, i.e. a relay that forwards many end users
 * under one shared device id) drops deviceId/machineId, so nothing downstream
 * can write or match a device ban for it; the session id is kept.
 * Pass `trustDevice: requestTrustsInboundDevice(req)` wherever a request exists.
 */
export function refusalAuditIdentity({
  inbound,
  body = inbound,
  headers = {},
  principal = '',
  trustDevice = true,
} = {}) {
  const valid = (value, min = 1) => {
    const text = typeof value === 'string' ? value.trim() : ''
    return text.length >= min && text.length <= DEVICE_ID_MAX && /^[\w.:@+/-]+$/.test(text) ? text : ''
  }
  const first = (values, min) => values.map((value) => valid(value, min)).find(Boolean) || ''
  const bodies = inbound === body ? [inbound] : [inbound, body]
  const decoded = bodies.map((source) => parseUserId(source?.metadata?.user_id))
  const sources = [...decoded, ...bodies.flatMap((source) => [source?.metadata, source])]
  const device = first(
    [
      ...decoded.map((value) => value?.device_id),
      ...sources.flatMap((source) => [source?.device_id, source?.deviceId]),
      headerValueOf(headers, 'x-kin-device-id'),
    ],
    DEVICE_ID_MIN,
  )
  const machine = first(
    [
      ...sources.flatMap((source) => [source?.machine_id, source?.machineId, source?.meachine_id]),
      headerValueOf(headers, 'x-kin-machine-id'),
      headerValueOf(headers, 'x-machine-id'),
    ],
    DEVICE_ID_MIN,
  )
  const agentRoot = claudeCodeAgentRootSession({ inbound: inbound || {}, body: body || {}, headers: headers || {} })
  const sessionId = first([
    agentRoot,
    ...decoded.map((value) => value?.session_id),
    ...sources.flatMap((source) => [
      source?.session_id,
      source?.sessionId,
      source?.session,
      source?.conversation_id,
      source?.conversationId,
      source?.thread_id,
      source?.prompt_cache_key,
    ]),
    headerValueOf(headers, 'x-claude-code-session-id'),
    headerValueOf(headers, 'x-session-id'),
    headerValueOf(headers, 'x-conversation-id'),
    headerValueOf(headers, 'x-opencode-session'),
    headerValueOf(headers, 'x-opencode-session-id'),
    headerValueOf(headers, 'session-id'),
    headerValueOf(headers, 'session_id'),
    headerValueOf(headers, 'thread-id'),
  ])
  if (trustDevice === false) return { deviceId: '', machineId: '', sessionId, principal, deviceTrusted: false }
  return { deviceId: device || machine, machineId: machine, sessionId, principal }
}

function geminiModelFamilyKey(model) {
  const raw = String(model || '')
    .trim()
    .toLowerCase()
    .replace(/^models\//, '')
  if (!raw) return 'gemini'
  if (raw.startsWith('ag-claude-') || raw.startsWith('antigravity-claude-')) return raw
  if (raw.startsWith('gemini') || raw.startsWith('anti-claude-') || raw.startsWith('ag-') || raw.includes('gemini')) {
    return 'gemini'
  }
  return raw.replace(/-(?:minimal|low|medium|high|max|thinking|preview|latest)$/i, '') || 'gemini'
}

function prefixTextFromContent(value) {
  if (typeof value === 'string') return value
  if (Array.isArray(value)) return value.map(prefixTextFromContent).filter(Boolean).join('\n')
  if (!value || typeof value !== 'object') return ''
  if (typeof value.text === 'string') return value.text
  if (typeof value.content === 'string') return value.content
  if (Array.isArray(value.content)) return prefixTextFromContent(value.content)
  if (Array.isArray(value.parts)) return prefixTextFromContent(value.parts)
  return ''
}

const GEMINI_PREFIX_SEED_MAX_CHARS = 8192
const GEMINI_PREFIX_SYS_OVERFLOW_BUDGET = 2048

function joinBoundedGeminiPrefixPieces(pieces) {
  const full = normalizeText(pieces.join('\n'))
  const fullChars = Array.from(full)
  if (fullChars.length <= GEMINI_PREFIX_SEED_MAX_CHARS) return full
  const normPieces = pieces.map((p) => normalizeText(p)).filter(Boolean)
  if (normPieces.length <= 1) return fullChars.slice(0, GEMINI_PREFIX_SEED_MAX_CHARS).join('')
  const charPieces = normPieces.map((p) => Array.from(p))
  const totalBudget = GEMINI_PREFIX_SEED_MAX_CHARS - (charPieces.length - 1)
  if (totalBudget <= 0) return fullChars.slice(0, GEMINI_PREFIX_SEED_MAX_CHARS).join('')
  const isSys = normPieces.map((p) => p.startsWith('sys:') || /^[cmi]\d+:(?:system|developer):/.test(p))
  const hasNonSys = isSys.some((v) => !v)
  const limits = new Array(charPieces.length).fill(0)
  let remaining = totalBudget
  const sysIndices = []
  if (hasNonSys) {
    for (let i = 0; i < isSys.length; i += 1) {
      if (isSys[i]) sysIndices.push(i)
    }
    if (sysIndices.length) {
      const sysCap = Math.min(GEMINI_PREFIX_SYS_OVERFLOW_BUDGET, Math.floor(totalBudget / 4))
      const perSys = Math.max(1, Math.floor(sysCap / sysIndices.length))
      for (const idx of sysIndices) {
        const take = Math.min(charPieces[idx].length, perSys, remaining)
        limits[idx] = take
        remaining -= take
      }
    }
  }
  const waterFill = (initialIndices) => {
    let pending = initialIndices
    while (pending.length && remaining > 0) {
      const share = Math.max(1, Math.floor(remaining / pending.length))
      const nextPending = []
      let progressed = false
      for (const idx of pending) {
        const need = charPieces[idx].length - limits[idx]
        if (need <= 0) continue
        const grant = Math.min(need, share, remaining)
        if (grant <= 0) continue
        limits[idx] += grant
        remaining -= grant
        progressed = true
        if (limits[idx] < charPieces[idx].length) nextPending.push(idx)
      }
      if (!progressed) break
      pending = nextPending
    }
  }
  const nonSysIndices = []
  for (let i = 0; i < charPieces.length; i += 1) {
    if (!(hasNonSys && isSys[i])) nonSysIndices.push(i)
  }
  waterFill(nonSysIndices)
  if (hasNonSys && remaining > 0 && sysIndices.length) {
    waterFill(sysIndices)
  }
  return normalizeText(
    charPieces
      .map((chars, i) => chars.slice(0, limits[i]).join('').trim())
      .filter(Boolean)
      .join(' '),
  )
}

const GEMINI_PREFIX_SYSTEM_ROLES = new Set(['system', 'developer'])

function collectGeminiPrefixTurns(items, tag, extractText, pieces) {
  let nonSystemCount = 0
  for (let i = 0; i < items.length && nonSystemCount < 2; i += 1) {
    const item = items[i]
    const role = (typeof item?.role === 'string' && item.role.trim().toLowerCase()) || 'user'
    const text = extractText(item)
    if (!text) continue
    pieces.push(`${tag}${i}:${role}:${text}`)
    if (!GEMINI_PREFIX_SYSTEM_ROLES.has(role)) nonSystemCount += 1
  }
}

function geminiConversationPrefixSeed(source) {
  if (!source || typeof source !== 'object') return ''
  const pieces = []
  const gemini = geminiTargetOf(source)
  if (gemini) {
    for (const sys of [gemini.systemInstruction, gemini.system_instruction]) {
      const t = geminiPartsText(sys)
      if (t) pieces.push(`sys:${t}`)
    }
    if (typeof gemini.contents === 'string' && gemini.contents.trim()) {
      pieces.push(`c0:${gemini.contents}`)
    } else if (Array.isArray(gemini.contents)) {
      collectGeminiPrefixTurns(
        gemini.contents,
        'c',
        (item) => (typeof item === 'string' ? item : geminiPartsText(item)),
        pieces,
      )
    }
  }
  if (!pieces.length && Array.isArray(source.messages)) {
    const sys = prefixTextFromContent(source.system)
    if (sys) pieces.push(`sys:${sys}`)
    collectGeminiPrefixTurns(source.messages, 'm', (msg) => prefixTextFromContent(msg?.content ?? msg), pieces)
  }
  if (!pieces.length && source.input !== undefined) {
    const sys = prefixTextFromContent(source.instructions)
    if (sys) pieces.push(`sys:${sys}`)
    if (typeof source.input === 'string' && source.input.trim()) {
      pieces.push(`i0:${source.input}`)
    } else if (Array.isArray(source.input)) {
      collectGeminiPrefixTurns(source.input, 'i', (item) => prefixTextFromContent(item), pieces)
    }
  }
  if (!pieces.length && typeof source.prompt === 'string' && source.prompt.trim()) {
    pieces.push(`p0:${source.prompt}`)
  }
  return joinBoundedGeminiPrefixPieces(pieces)
}

/**
 * Fallback deterministic session key for stateless Gemini clients (e.g. direct
 * `Go-http-client/1.1` calls to `/v1beta/models/...` without explicit session headers).
 * Keyed by `(apiKeyId || principal, modelFamily, prefixDigest(leading system + first 2 non-system turns))`.
 */
export function deriveGeminiStatelessSessionId({
  inbound,
  body = inbound,
  principal = '',
  apiKeyId = '',
  model = '',
} = {}) {
  const prefix = geminiConversationPrefixSeed(inbound) || (body !== inbound ? geminiConversationPrefixSeed(body) : '')
  if (!prefix) return ''
  const scope = String(apiKeyId || principal || 'anon').trim()
  const family = geminiModelFamilyKey(model || body?.model || inbound?.model || '')
  const digest = createHash('sha256')
    .update(JSON.stringify([scope, family, prefix]))
    .digest('hex')
    .slice(0, 24)
  return `gemfp_${digest}`
}

/**
 * SSOT audit identity shared by pre-dispatch enforcement and post-hop recording.
 * Preserves an explicit caller-supplied identity while normalizing any root
 * session from inbound/body/headers (including Claude Code sub-agents and Codex
 * conversation/cache keys), and derives a deterministic conversation-prefix
 * fallback session ID for stateless Gemini callers when requested.
 */
export function resolveAuditSessionIdentity({
  inbound,
  body = inbound,
  headers = {},
  identity = null,
  principal = '',
  channel = '',
  apiKeyId = '',
  model = '',
  trustDevice = true,
} = {}) {
  const base = identity || refusalAuditIdentity({ inbound, body, headers, principal, trustDevice })
  const extracted =
    refusalSessionId({ inbound, body, headers }) ||
    refusalAuditIdentity({ inbound, body, headers, principal: base?.principal || principal }).sessionId
  let rootSessionId = extracted || base?.sessionId || ''
  if (
    !rootSessionId &&
    String(channel || '')
      .trim()
      .toLowerCase() === 'gemini'
  ) {
    rootSessionId = deriveGeminiStatelessSessionId({
      inbound,
      body,
      principal: base?.principal || principal,
      apiKeyId,
      model,
    })
  }
  if (!base) return { deviceId: '', machineId: '', sessionId: rootSessionId, principal }
  return rootSessionId && rootSessionId !== base.sessionId ? { ...base, sessionId: rootSessionId } : base
}

export function riskPrincipal(req) {
  const user = req?.apiKeyRecord?.user_id ?? req?.panelUserId
  if (user != null && user !== '') return `user:${user}`
  const key = req?.apiKeyRecord?.id
  return key ? `key:${key}` : 'platform'
}

const SESSION_ID_MIN = 8
const SESSION_ID_MAX = 200

/**
 * Root caller session for the session block. A Claude Code sub-agent hop maps
 * back to the main session it belongs to, so a refused session's sub-agents
 * are blocked with it. '' when the caller sent no usable session.
 */
export function refusalSessionId({ inbound, body = inbound, headers } = {}) {
  const ctx = { inbound: inbound || {}, body: body || {}, headers: headers || {} }
  const id = String(claudeCodeAgentRootSession(ctx) || extractCallerSession(ctx) || '').trim()
  if (id.length < SESSION_ID_MIN || id.length > SESSION_ID_MAX) return ''
  return id
}

export function refusalPromptSignature(inbound, body = inbound) {
  return encodeSignature(refusalSignature(refusalStrictDocument(inbound, body)))
}

function flagOn(value) {
  return !(value === false || value === 0 || value === '0' || value === 'false')
}

function flagOnDefaultOff(value) {
  if (value == null || value === '') return false
  return flagOn(value)
}

/** Panel policy. Missing settings stay on, with similarity at 90. */
export function refusalGuardPolicy(readSetting) {
  const read = typeof readSetting === 'function' ? readSetting : () => undefined
  const raw = read(REFUSAL_SIMILARITY_VALUE_SETTING, 90)
  const similarity = REFUSAL_SIMILARITY_CHOICES.includes(Number(raw)) ? Number(raw) : 90
  const stored = read(RISK_AUDIT_SETTING, DEFAULT_RISK_POLICY)
  const audit = Object.fromEntries(
    Object.entries(DEFAULT_RISK_POLICY).map(([key, fallback]) => [key, stored?.[key] ?? fallback]),
  )
  const validAudit = !validateRiskPolicy(audit).length
  return {
    enabled: isRefusalGuardEnabled(readSetting),
    similarity_enabled: flagOn(read(REFUSAL_SIMILARITY_SETTING, true)),
    similarity,
    device_block_enabled: flagOn(read(REFUSAL_DEVICE_BLOCK_SETTING, true)),
    risk_audit: validAudit ? audit : { ...DEFAULT_RISK_POLICY },
    // Independent of `enabled`: a refused session stops even with the prompt cache off.
    session_block_enabled: flagOn(read(REFUSAL_SESSION_BLOCK_SETTING, true)),
    // Google/Gemini 429 stop-loss & 10-minute session ban defaults to OFF.
    gemini_429_block_enabled: flagOnDefaultOff(read(REFUSAL_GEMINI_429_BLOCK_SETTING, false)),
    upstream_400_block_enabled: flagOn(read(REFUSAL_UPSTREAM_400_BLOCK_SETTING, true)),
  }
}

function validateRiskPolicy(policy) {
  if (!policy || typeof policy !== 'object' || Array.isArray(policy)) return ['risk_audit 必须是对象']
  const problems = []
  const steps = policy.ban_steps
  if (
    !Array.isArray(steps) ||
    steps.length < 1 ||
    steps.length > 10 ||
    steps.at(-1) !== 0 ||
    steps.some(
      (minutes, index) =>
        !Number.isInteger(minutes) ||
        minutes < 0 ||
        minutes > 525600 ||
        (index < steps.length - 1 && (minutes === 0 || (index > 0 && minutes < steps[index - 1]))),
    )
  ) {
    problems.push('封禁阶梯必须为非递减的整数分钟，末项为 0（永久），最多十级')
  }
  if (
    !Array.isArray(policy.blocked_tools) ||
    policy.blocked_tools.length > 100 ||
    policy.blocked_tools.some(
      (rule) =>
        typeof rule?.name !== 'string' ||
        !/^[\w.:-]{1,120}$/.test(rule.name) ||
        typeof rule.message !== 'string' ||
        !rule.message.trim() ||
        rule.message.length > 240,
    )
  )
    problems.push('工具规则需要精确工具名和错误提示，最多 100 条')
  if (typeof policy.block_system_prompt_rewrite !== 'boolean') problems.push('block_system_prompt_rewrite 必须是布尔')
  if (
    !Array.isArray(policy.upstream_policy_phrases) ||
    policy.upstream_policy_phrases.length > 30 ||
    policy.upstream_policy_phrases.some(
      (phrase) =>
        typeof phrase !== 'string' ||
        phrase.trim().length < 6 ||
        phrase.length > 120 ||
        /^(?:api error|session|400错误)$/i.test(phrase.trim()),
    )
  ) {
    problems.push('上游策略关键字须为明确的拒答短语，不能是通用错误词')
  }
  if (
    typeof policy.downgrade_pool !== 'string' ||
    (policy.downgrade_pool && !/^[\w.:-]{1,120}$/.test(policy.downgrade_pool))
  ) {
    problems.push('降级分组池 ID 不正确')
  }
  for (const key of ['downgrade_endpoint', 'downgrade_model']) {
    if (typeof policy[key] !== 'string' || !/^[\w.:[\]+/-]{0,120}$/.test(policy[key])) problems.push(`${key} 不正确`)
  }
  if (
    ![policy.route_margin, policy.model_margin].every((value) => Number.isFinite(value) && value >= 0 && value <= 1) ||
    policy.model_margin > policy.route_margin
  )
    problems.push('降级分差须在 0～1，模型分差不能大于分组分差')
  if (policy.commercial_400_notice_enabled !== undefined && typeof policy.commercial_400_notice_enabled !== 'boolean') {
    problems.push('commercial_400_notice_enabled 必须是布尔')
  }
  if (
    policy.session_block_minutes !== undefined &&
    normalizeSessionBlockMinutes(policy.session_block_minutes) == null
  ) {
    problems.push('会话临时封锁时长（session_block_minutes）必须为 1–525600 的整数分钟')
  }
  if (
    policy.commercial_400_preset !== undefined &&
    normalizeSessionBlockCopyPreset(policy.commercial_400_preset) == null
  ) {
    problems.push('commercial_400_preset 必须是内置文案预设之一')
  }
  return problems
}

export function normalizeRefusalSimilarity(value) {
  const n = Number(value)
  return REFUSAL_SIMILARITY_CHOICES.includes(n) ? n : null
}

/** Apply a panel PUT. Unknown similarity values are rejected, not coerced. */
export function applyRefusalGuardPatch(settings, body = {}) {
  const problems = []
  if (Object.hasOwn(body, 'enabled') && typeof body.enabled !== 'boolean') problems.push('enabled 必须是布尔')
  if (Object.hasOwn(body, 'similarity_enabled') && typeof body.similarity_enabled !== 'boolean') {
    problems.push('similarity_enabled 必须是布尔')
  }
  if (Object.hasOwn(body, 'device_block_enabled') && typeof body.device_block_enabled !== 'boolean') {
    problems.push('device_block_enabled 必须是布尔')
  }
  if (Object.hasOwn(body, 'session_block_enabled') && typeof body.session_block_enabled !== 'boolean') {
    problems.push('session_block_enabled 必须是布尔')
  }
  if (Object.hasOwn(body, 'gemini_429_block_enabled') && typeof body.gemini_429_block_enabled !== 'boolean') {
    problems.push('gemini_429_block_enabled 必须是布尔')
  }
  if (Object.hasOwn(body, 'upstream_400_block_enabled') && typeof body.upstream_400_block_enabled !== 'boolean') {
    problems.push('upstream_400_block_enabled 必须是布尔')
  }
  if (Object.hasOwn(body, 'similarity') && normalizeRefusalSimilarity(body.similarity) == null) {
    problems.push('similarity 只能是 80、85、90、95')
  }
  const risk = Object.hasOwn(body, 'risk_audit') ? body.risk_audit : undefined
  if (Object.hasOwn(body, 'risk_audit')) problems.push(...validateRiskPolicy(risk))
  if (problems.length) return { ok: false, problems }
  if (typeof body.enabled === 'boolean') settings.set(REFUSAL_GUARD_SETTING, body.enabled)
  if (typeof body.similarity_enabled === 'boolean') settings.set(REFUSAL_SIMILARITY_SETTING, body.similarity_enabled)
  if (typeof body.device_block_enabled === 'boolean') {
    settings.set(REFUSAL_DEVICE_BLOCK_SETTING, body.device_block_enabled)
  }
  if (typeof body.session_block_enabled === 'boolean') {
    settings.set(REFUSAL_SESSION_BLOCK_SETTING, body.session_block_enabled)
  }
  if (typeof body.gemini_429_block_enabled === 'boolean') {
    settings.set(REFUSAL_GEMINI_429_BLOCK_SETTING, body.gemini_429_block_enabled)
  }
  if (typeof body.upstream_400_block_enabled === 'boolean') {
    settings.set(REFUSAL_UPSTREAM_400_BLOCK_SETTING, body.upstream_400_block_enabled)
  }
  if (Object.hasOwn(body, 'similarity')) {
    settings.set(REFUSAL_SIMILARITY_VALUE_SETTING, normalizeRefusalSimilarity(body.similarity))
  }
  if (risk) {
    settings.set(RISK_AUDIT_SETTING, {
      ...risk,
      session_block_minutes: normalizeSessionBlockMinutes(risk.session_block_minutes) ?? DEFAULT_SESSION_BLOCK_MINUTES,
      commercial_400_notice_enabled: risk.commercial_400_notice_enabled === true,
      commercial_400_preset:
        normalizeSessionBlockCopyPreset(risk.commercial_400_preset) || DEFAULT_COMMERCIAL_400_PRESET,
    })
  }
  return { ok: true }
}

/** Pre-hop session decision. Does not write. */
export function matchRefusalSession({ inbound, body = inbound, headers, identity = null, sessions } = {}) {
  if (!sessions || typeof sessions.get !== 'function') return null
  const sessionId = refusalSessionId({ inbound, body, headers }) || String(identity?.sessionId || '').trim()
  if (!sessionId) return null
  const row = sessions.get(sessionId)
  if (!row) return null
  return { kind: 'session', sessionId, row }
}

/**
 * Pre-hop decision. Device ban wins, then the exact fingerprint, then a
 * user-text signature at or above the configured similarity. Does not write.
 */
export function matchStoredRefusal({
  inbound,
  body = inbound,
  headers,
  repo,
  devices,
  similarityEnabled = true,
  similarity = 0.9,
  deviceBlockEnabled = true,
  // false for a relay key (`device_id_trust = 'untrusted'`): never match device rows.
  deviceTrusted = true,
  requireUserText = false,
} = {}) {
  const deviceId = deviceTrusted === false ? '' : inboundRefusalDeviceId({ inbound, body, headers })
  if (deviceBlockEnabled && deviceId && typeof devices?.get === 'function') {
    const banned = devices.get(deviceId)
    if (banned) return { kind: 'device', deviceId, row: banned }
  }
  if (!repo || typeof repo.get !== 'function') return null
  const fingerprint = refusalFingerprint(body, inbound, { requireUserText })
  if (!fingerprint) return null
  const exact = repo.get(fingerprint)
  if (exact) return { kind: 'exact', deviceId, fingerprint, row: exact }
  if (!similarityEnabled || typeof repo.nearest !== 'function') return null
  const signature = refusalSignature(refusalStrictDocument(inbound, body))
  if (!signature) return null
  const near = repo.nearest(signature, similarity)
  if (!near) return null
  return { kind: 'similar', deviceId, fingerprint: near.fingerprint, score: near.score, row: near }
}
