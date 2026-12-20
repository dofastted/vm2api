import { GEMINI_HOST_MAX_RESPONSE_BYTES, TRANSIENT_HOST_CONNECT_CODES, withHostConnectRetry } from './host-client.mjs'
import { summarizeGeminiQuota } from './quota-admission.mjs'
import { resolveThinkingCommitGraceMs } from './scheduler.mjs'
import { attributeGeminiSaturation } from '../pool/saturation.mjs'
import crypto from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import { isIP } from 'node:net'
import path from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { fileURLToPath } from 'node:url'
import { filterModelCatalogForKey, keyModelError } from '../admin/key-models.mjs'
import { formatHealthSse, isHealthRealBypass, synthesizeProtocolResponse } from '../admin/health-probe.mjs'
import { bindResponseLogPersistence, summarizeBody } from '../admin/request-log.mjs'
import { filterModelsForPoolAccess, keyTierPolicyFromRecord, resolvePoolAccessForKey } from '../admin/key-scope.mjs'
import { createSendCachedJson, deriveEtag } from '../http/respond.mjs'
import { computeEtag } from '../cache/cache-client.mjs'
import { isDbOpen } from '../db/database.mjs'
import { requestedPoolIdFromHeaders } from '../protocol/pool-prompt-policy.mjs'
import { PLATFORM_SCOPE, normalizeOwnerId, ownerScopeFromRequest } from '../admin/resource-owner.mjs'
import { panelIdentity } from '../admin/panel-acl.mjs'
import { formatNodeKey } from '../scheduler/scheduler-runtime.mjs'
import { isConfirmedPermanentBan403 } from './error-policy.mjs'
import {
  applyAutoStopPending,
  buildAutoStopCancelled,
  normalizeDeadSlotReapConfig,
  sanitizeAutoStop,
  summarizeAutoStop,
} from '../vm/dead-slot-reaper.mjs'
import {
  DEFAULT_RESPONSES_COMPACT_PROMPT,
  buildGeminiRequest,
  buildThinkingConfig,
  createGeminiProtocolStreamEncoder,
  detectGeminiInboundBodyProtocol,
  formatGeminiProtocolError,
  formatGeminiProtocolStreamError,
  hasCompactHeader,
  isCompactInboundBody,
  isGeminiCompactModel,
  parseInboundToGemini,
  renderGeminiProtocolResponse,
  renderGeminiResponsesCompaction,
} from '../protocol/gemini-convert.mjs'
import {
  DEFAULT_GEMINI_EFFORT,
  buildGeminiPublicModelEntry,
  canonicalGeminiPolicyId,
  extractImpliedModelEffort,
  getGeminiModelPolicy,
  getGeminiPolicyAliasMap,
  isAntigravityPolicyModelId,
  isGeminiCatalogModelEnabled,
  isGeminiModelEnabled,
  isGeminiSeriesId,
  isSyncableGeminiCatalogId,
  resolveCanonicalGeminiModelId,
  resolveGeminiDefaultEffort,
  resolveGeminiModelFormatProfile,
  resolveGeminiPolicyEntry,
  syncGeminiIdsIntoPolicy,
} from '../protocol/gemini-model-policy.mjs'
import {
  normalizeReasoningEffort,
  reasoningEffortOf,
  resolveActualGeminiReasoningEffort,
  resolveGeminiReasoningEffort,
  sessionIdForLog,
} from '../protocol/log-fields.mjs'
import { createGeminiTerminalBridge } from './terminal.mjs'
import { readGeminiNativeHealth } from './native-turn.mjs'
import { sameOriginPost } from '../admin/crag-shop.mjs'
import { createGeminiMaintenanceHandler } from './maintenance.mjs'
import {
  ANTIGRAVITY_PROVIDERS,
  ANTIGRAVITY_QUOTA_GROUPS,
  abstractGeminiModelId,
  classifyAntigravityModel,
  collapseAntigravityModels,
  indexAccountModelCatalog,
  isAntigravityRoutedModel,
  isBlockedUpstreamGeminiModel,
  resolveUpstreamModel,
  sortEfforts,
} from './model-catalog.mjs'
import {
  extractGeminiOAuthImportCandidate,
  hasGeminiOAuthImportInput,
  normalizeGeminiOAuthImport,
} from './oauth-import.mjs'
import { attachSupplierFields, parseSupplierTagInput } from '../afo/supplier-tags.mjs'
import { applySupplierDefaultScheduleLevel } from '../afo/supplier-priority.mjs'
import { resolveAfoBuyerResourceScope } from '../afo/key-meta.mjs'
import {
  createGeminiMockPanelHandler,
  createGeminiMockPublicHandler,
  GeminiMockStore,
  pickAutoGeminiProxyId,
} from '../afo/gemini-mock.mjs'
import { normalizeGeminiOutboundPrompt, previewGeminiWafSanitizer } from './prompt-normalizer.mjs'
import { confirmSanitizerPrefix } from '../protocol/sanitizer-prefix-cache.mjs'
import { isGeminiProtocolAllowed, normalizeGeminiRouting } from './routing-config.mjs'
import { createGeminiHostClient } from './host-client.mjs'
import { createGeminiUsageProbeMonitor } from './usage-probe-monitor.mjs'
import { GEMINI_CONTEXT_OVERFLOW_MESSAGE, GEMINI_CONTEXT_OVERFLOW_REASON } from './direct-client.mjs'
import { GEMINI_HOST_RESOURCE_MESSAGES, GEMINI_LICENSE_MESSAGES } from './subscription.mjs'
import {
  DEFAULT_GEMINI_WEIGHT,
  createGeminiSlotPrefs,
  geminiAccountBlockingErrorReason,
  mergeGeminiSlotPrefsIntoEnvs,
  normalizeGoogleUpstreamReason,
  parseGeminiDisplayName,
  parseGeminiScheduleLevel,
  parseGeminiTelemetryEnabled,
  parseGeminiWeight,
  resolveEffectiveTelemetryEnabled,
  safeGoogleAppealUrl,
  safeGoogleValidationUrl,
  syncGeminiSlotPrefsFromRegistry,
} from './slot-prefs.mjs'
import { computerBin, readComputerIdentityJson } from '../identity/slot-computer.mjs'
import {
  collectComputerSystemFiles,
  createUnifiedComputerIdentity,
  materializeUnifiedComputerIdentity,
  readComputerProfile,
  sanitizeComputerProfileForApi,
  syncUnifiedIdentityNetwork,
} from '../identity/unified-identity.mjs'
import { buildGeminiPackage, parseVmPackage, unwrapPackageEnvelope } from '../vm/vm-package.mjs'
import { proxyGeoOf } from '../vm/proxy-pool.mjs'
import {
  normalizeSubscriptionAccountKey,
  parseSubscriptionExpiresAt,
  resolveEffectiveSubscriptionExpiry,
} from '../vm/subscription-expiry.mjs'
import { resolveCragGeminiPromptPolicy } from './system-prompt.mjs'
import {
  previewGeminiToolDescriptionRules,
  validateGeminiToolDescriptionRulesPatch,
} from './tool-description-rules.mjs'
import { configuredDnsUpstream, proxyDnsEmptyTypes } from '../vm/egress.mjs'
import {
  CLIENT_POOL_BUSY_MESSAGE,
  ErrorCode,
  ErrorType,
  extractErrorLogFields,
  mapUpstreamError,
  resolveLoggedErrorCode,
  rewriteClient503To429,
  rewritePoolErrorForClient,
  sanitizeClientLicenseInvalidError,
} from '../core/errors.mjs'
import {
  GEMINI_UPSTREAM_UNSUPPORTED_MESSAGE,
  isGeminiNonBan429Code,
  refusalPreview,
  refusalSessionId,
  requestTrustsInboundDevice,
  resolveAuditSessionIdentity,
  riskPrincipal,
} from '../core/refusal-guard.mjs'
import {
  invalidateRiskBanCache,
  observeUpstreamRisk,
  recordGeminiUpstream429Risk,
  recordGeminiUpstreamUnsupportedSessionBlock,
  refusalSessionBlockDecision,
} from '../protocol/intercept-gate.mjs'
import {
  clientBlockErrorOf,
  isTrustedGateDecision,
  projectGeminiCandidateAccounts,
  resolveRiskReposAsync,
  runUnifiedPreDispatch,
} from '../protocol/unified-pre-dispatch.mjs'
import {
  extractCallerSession,
  firstUserIdentityText,
  isValidPreviousResponseId,
  parseUserId,
  resolveSchedulerIdentity,
  sanitizeExplicitSessionId,
} from '../identity/identity-rewrite.mjs'
import { queueAllowedByHeaders } from '../protocol/queue-hint.mjs'
import { DEFAULT_STREAM_KEEPALIVE_MS, createDownstreamKeepalive } from '../protocol/stream-keepalive.mjs'
import { SchedulerApiError, SchedulerUnavailableError, formatSchedulerError } from '../scheduler/scheduler-runtime.mjs'
import { canonicalSlotId, parseSlotCode } from '../vm/slot-code.mjs'
import { deriveCredentialKey } from '../stats/credential-lifecycle-tracker.mjs'

const PANEL_PATH = '/api/panel/gemini'
const PUBLIC_PATH = '/v1/gemini/sessions'
const DEFAULT_PROJECT_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../../../..')
const ID = /^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$/
const MODEL = /^[a-z0-9][a-z0-9._-]{0,99}$/
const RUN_ID = /^[a-f0-9]{32}$/
const MAX_CONCURRENCY = 64
const MAX_PROMPT_BYTES = 4096
const MAX_TEST_TEXT = 16 * 1024
const AUTH_CODE = /^[A-Za-z0-9._~/-]{1,2048}$/
const AUTH_STATE = /^[A-Za-z0-9._~-]{1,512}$/
const API_KEY = /^[A-Za-z0-9_-]{20,256}$/
const RELEASE_CODE = /^CGG1-[A-Za-z0-9_-]{43}$/
const STATES = new Set(['unverified', 'authorizing', 'authorized', 'reauth_required', 'disabled'])
const ACCOUNT_STATES = new Set(['ok', 'partial', 'error', 'reauth_required'])
const ACCOUNT_ELIGIBILITIES = new Set([
  'verification_required',
  'location_unsupported',
  'client_unsupported',
  'ineligible',
])
const PAYLOAD_STATES = new Set(['installed', 'install_on_create', 'awaiting_redemption', 'not_configured', 'invalid'])
const RUN_STATES = new Set(['running', 'completed', 'failed'])
const RUN_ERRORS = {
  gemini_oauth_required: [
    409,
    'Google OAuth 凭据已失效或被吊销（401 / invalid_grant），请在「账号」页重新完成官方 Google 授权，并确保授权浏览器与绑定代理出口地区一致',
  ],
  gemini_location_unsupported: [
    403,
    'Google 返回 403 拒绝当前 Antigravity 请求：可能因代理出口地区不受支持（UNSUPPORTED_REGION），也可能因账号已停用；资格查询或模型列表有时仍显示正常，请以实际对话测试为准。若为地区限制，请在「代理」页更换支持地区（如美国住宅）的代理后刷新或重测；若账号已停用，请提交申诉或更换账号',
  ],
  gemini_account_verification_required: [
    403,
    'Google 要求先完成账号身份验证（403 VALIDATION_REQUIRED）；能拉取模型不代表可直接对话，请在对应 Google 账号已登录的浏览器中打开「账号」页的验证链接完成核验，随后刷新账号并重新测试',
  ],
  gemini_client_unsupported: [
    403,
    'Google 拒绝当前 Antigravity 客户端版本或指纹标识（403 UNSUPPORTED_CLIENT），并非账号订阅失效；请前往「设置 → Gemini 维护」更新 CRAGGemini 与官方 CLI 基准，再刷新账号或重新测试',
  ],
  gemini_account_ineligible: [
    403,
    'Google 判定该账号不符合 Antigravity 资格或可能已被停用（403）；资格查询不一定及时反映停用状态，请以实际对话测试为准。若上游提示 TOS_VIOLATION，请在 Google 侧提交申诉或更换账号',
  ],
  gemini_account_suspended: [
    403,
    'Google 已停用或封禁该账号的 Antigravity 服务（403），请在 Google 侧提交申诉或更换其他健康账号',
  ],
  gemini_auth_failed: [403, 'Google 拒绝了该账号的认证凭据（403），请在「账号」页重新授权或更换账号'],
  gemini_proxy_error: [
    502,
    '无法通过绑定代理连接 Google 上游，请在「代理」页测通检查 SOCKS5 / HTTP 节点连通性与出口稳定性，或更换代理后重试',
  ],
  gemini_model_unavailable: [
    409,
    '上游暂不支持或未对该账号开放所选模型（404），请先点击「拉取模型」刷新可用目录后再选',
  ],
  gemini_models_empty: [502, '上游未返回可调用模型，请检查代理连通性、账号资格或重新授权后再拉取模型'],
  gemini_api_key_invalid: [
    400,
    'Google 未接受当前 Gemini API Key（400/401/403），请在 Google AI Studio 核对密钥有效性、计费状态与项目权限后重新填写',
  ],
  gemini_quota_exhausted: [
    429,
    '上游模型配额已耗尽（429 RESOURCE_EXHAUSTED），请等待配额窗口重置、切换其他模型，或交由调度器自动切换可用账号',
  ],
  gemini_pool_overloaded: [
    429,
    '当前没有可调度的健康 Gemini 账号（可能全部处于冷却、限流或未就绪状态），请检查账号状态与额度或稍后重试',
  ],
  gemini_upstream_unavailable: [
    503,
    'Google 上游返回 503 临时不可用，调度器已自动热切至其他候选账号重试，无需手动重启',
  ],
  gemini_content_rejected: [
    429,
    '请求内容触发 Google 上游安全过滤（429），账号配额与健康度未受影响，请精简或调整提示词后重试',
  ],
  gemini_inference_timeout: [
    503,
    'Google 上游响应超时（504），可能是代理延迟过高或模型负载波动，请检查代理节点延迟后重试',
  ],
  gemini_inference_invalid_output: [502, '上游返回空回复或流式传输中途中断，请稍后重试或切换其他模型确认'],
  gemini_inference_start_failed: [
    503,
    '无法启动本地 Gemini 运行进程，请前往「设置 → Gemini 维护」检查宿主服务与载荷状态',
  ],
  gemini_inference_cancelled: [409, 'Gemini 连通性测试已手动取消'],
  gemini_session_conflict: [
    409,
    '当前出站会话发生冲突：工具调用仍在挂起等待结果，而请求又追加了新的用户输入。网关已清除该会话与工具续接绑定；请重新发起请求。在部分路由下可能在首字节输出前、同一账号内自动换会话重试一次；若仍失败，请使用新的 X-Session-Id，或先仅回传工具结果再发送后续文本。',
  ],
  gemini_inference_output_limit: [502, '模型回复超出本次测试输出长度上限，请精简提示词或要求简短回答后重试'],
  gemini_inference_tool_blocked: [502, '连通性测试通道仅支持文本对话验证，请改用纯文本提示词重试'],
  gemini_inference_failed: [502, '上游返回瞬态错误，调度器会自动热切号重试；若持续失败请检查绑定代理连通性与宿主日志'],
  gemini_native_tty_unavailable: [503, '宿主机可用虚拟终端资源耗尽，请检查宿主机状态并重启 vm2api-gemini 服务'],
  gemini_native_worker_unavailable: [
    503,
    'CRAGGemini 常驻内核正在预热或异常退出，请稍候重试，或前往「设置 → Gemini 维护」检查载荷与宿主服务',
  ],
  gemini_maintenance_draining: [503, 'Gemini 宿主服务正在维护重启，请稍后重试'],
  gemini_native_config_invalid: [
    503,
    'CRAGGemini 拒绝了当前运行配置（版本或字段不兼容），请前往「设置 → Gemini 维护」对齐宿主脚本与签名载荷版本后重试',
  ],
  license_required: [403, GEMINI_LICENSE_MESSAGES.license_required],
  license_expired: [403, GEMINI_LICENSE_MESSAGES.license_expired],
  license_not_yet_valid: [403, GEMINI_LICENSE_MESSAGES.license_not_yet_valid],
  license_invalid: [403, GEMINI_LICENSE_MESSAGES.license_invalid],
  license_binding_mismatch: [403, GEMINI_LICENSE_MESSAGES.license_binding_mismatch],
  license_payload_key_mismatch: [403, GEMINI_LICENSE_MESSAGES.license_payload_key_mismatch],
  license_unconfigured: [403, GEMINI_LICENSE_MESSAGES.license_unconfigured],
  license_format_superseded: [403, GEMINI_LICENSE_MESSAGES.license_format_superseded],
  gemini_subscription_sync_pending: [503, GEMINI_LICENSE_MESSAGES.gemini_subscription_sync_pending],
}
const INFERENCE_STATES = new Set([...RUN_STATES, 'cancelled'])
const INFERENCE_ERROR_CODES = new Set([
  ...Object.keys(RUN_ERRORS),
  'gemini_inference_bad_input',
  'gemini_native_bridge_timeout',
])
const INFERENCE_TIMESTAMP = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,6})?(?:Z|[+-]\d{2}:\d{2})$/
// Google tier id (g1-ultra-tier, g1-ultra-lite-tier, ...): the only field that separates Ultra plans.
const PLAN_ID = /^[a-z0-9][a-z0-9._-]{0,63}$/
const FAILURE = 'gemini_host_unavailable'
const PROTOCOL_ERROR = 'gemini_host_protocol_error'
const SOCKET_ERRORS = new Map([
  ['ENOENT', 'gemini_host_socket_missing'],
  ['ECONNREFUSED', 'gemini_host_socket_refused'],
  ['EACCES', 'gemini_host_socket_denied'],
  ['EPERM', 'gemini_host_socket_denied'],
  ['ABORT_ERR', 'gemini_host_timeout'],
])
const HOST_INFRASTRUCTURE_CODES = new Set([
  ...SOCKET_ERRORS.values(),
  'gemini_host_invalid_socket',
  'gemini_host_unsupported_platform',
])
const PAYLOAD_ISSUES = new Set([
  'gemini_public_key_missing',
  'gemini_payload_source_missing',
  'gemini_agy_missing',
  'gemini_payload_incomplete',
  'gemini_payload_invalid',
  'gemini_payload_not_installed',
  'gemini_release_not_configured',
  'gemini_release_invalid',
  'gemini_release_payload_mismatch',
])
const OAUTH_ISSUES = new Set([
  'gemini_oauth_tools_missing',
  'gemini_egress_unavailable',
  'gemini_ipv4_forwarding_unavailable',
  'gemini_sandbox_apparmor_restricted',
  'gemini_sandbox_unavailable',
])
// A slow or restarting host should not blank an inventory the panel already shows.
// Only these blips qualify; a denied socket or incompatible host is a fault to show at once.
const TRANSIENT_HOST_ERRORS = new Set([
  'gemini_host_timeout',
  'gemini_host_socket_refused',
  'gemini_host_socket_missing',
])
const STALE_INVENTORY_TTL_MS = 60_000
const HOST_ERRORS = {
  ...RUN_ERRORS,
  gemini_operation_busy: [409, '此 Gemini 环境正在执行其他操作，请稍后重试'],
  gemini_computer_unavailable: [503, '原生电脑指纹服务不可用（缺少 bin/kin-computer）'],
  gemini_computer_create_failed: [503, '原生电脑指纹创建失败，请检查 kin-computer 依赖与目录权限'],
  gemini_invalid_concurrency: [400, '并发数必须为 1 到 64 的整数'],
  gemini_proxy_calibration_mismatch: [409, '绑定代理校验摘要不匹配，请重新校准代理'],
  gemini_proxy_seat_taken: [409, '这条代理的 Gemini 环境名额已满，请换一条有空位的代理'],
  gemini_run_not_found: [404, '测试会话不存在或已过期'],
  gemini_loopback_unavailable: [503, '网关回环测试通道未就绪，禁止绕过系统直连宿主测试'],
  gemini_proxy_probe_failed: [502, '无法通过绑定代理连接 Gemini'],
  gemini_usage_probe_timeout: [504, 'Gemini 额度探测超时，请检查代理或稍后重试'],
  gemini_usage_probe_failed: [502, 'Gemini 额度探测失败'],
  gemini_host_socket_missing: [503, '找不到 Gemini 控制 socket，请检查宿主服务和容器挂载'],
  gemini_host_socket_refused: [503, 'Gemini 控制 socket 拒绝连接，请检查宿主服务状态'],
  gemini_host_socket_denied: [503, '控制面无权访问 Gemini 控制 socket，请检查 vm2api 组和目录权限'],
  gemini_host_timeout: [503, 'Gemini 宿主服务响应超时，请检查宿主服务日志'],
  gemini_host_unsupported_platform: [503, 'Gemini 宿主服务只支持 Linux amd64'],
  gemini_host_invalid_socket: [503, 'Gemini 控制 socket 必须使用绝对路径'],
  [PROTOCOL_ERROR]: [503, 'Gemini 宿主服务响应格式不兼容，请对齐控制面和宿主服务版本'],
  gemini_payload_not_configured: [503, '未找到 Gemini 签名载荷或发行公钥，请先配置宿主安装源'],
  gemini_public_key_missing: [503, '缺少 Gemini 发行公钥，请从可信渠道安装'],
  gemini_payload_source_missing: [503, '缺少 Gemini 签名载荷，请配置已解包的安装源'],
  gemini_agy_missing: [503, '缺少 Antigravity CLI（agy），请在 Gemini 维护中安装受支持版本'],
  gemini_payload_incomplete: [503, 'Gemini 签名载荷不完整，请检查 agy、CRAGGemini 和清单文件'],
  gemini_payload_invalid: [503, 'Gemini 载荷安装或校验失败，请检查宿主服务日志'],
  gemini_payload_not_installed: [503, '请先在宿主机安装 Gemini 签名载荷，再兑换内核'],
  gemini_release_not_configured: [503, '此宿主机尚未配置当前版本的 CRAGGemini 授权'],
  gemini_release_invalid: [503, '宿主机的 CRAGGemini 授权配置无效，请联系部署管理员'],
  gemini_release_code_invalid: [400, '兑换码无效，或不适用于当前版本'],
  gemini_release_payload_mismatch: [409, '宿主机的 CRAGGemini 授权配置与签名载荷不匹配'],
  gemini_release_redemption_required: [403, '请先兑换 CRAGGemini 内核'],
  gemini_egress_unavailable: [503, '缺少可用的 Gemini 出口组件，请检查宿主 kin-egress 安装'],
  gemini_oauth_tools_missing: [
    503,
    '缺少 Gemini OAuth/TUI 所需工具，请检查宿主 ip、nft、setpriv、bwrap、openvt 和 curl',
  ],
  gemini_ipv4_forwarding_unavailable: [503, '宿主 IPv4 转发未就绪，无法经绑定代理启动 Google 授权'],
  gemini_sandbox_apparmor_restricted: [
    503,
    '宿主机 AppArmor 限制了非特权 user namespace，导致 Gemini 沙箱无法启动；请在宿主机执行 prepare-gemini 或前往「设置 → Gemini 维护」执行修复安装',
  ],
  gemini_sandbox_unavailable: [
    503,
    '宿主机非特权沙箱（bwrap）不可用，无法启动 Gemini 隔离进程；请前往「设置 → Gemini 维护」诊断宿主并检查宿主服务日志',
  ],
  gemini_host_resource_exhausted: [503, GEMINI_HOST_RESOURCE_MESSAGES.gemini_host_resource_exhausted],
  // Unregistered codes fall through to FAILURE, which reads as "no host service at
  // all" -- the one answer this is not. The socket answered, so the host is up and
  // it is the authorization launch that failed; losing that sent #1622 looking at
  // the service and its socket instead of the egress path.
  gemini_authorization_unavailable: [
    503,
    'Gemini 宿主服务在线，但 Google 授权流程未能启动，请检查宿主服务日志与绑定代理的出口连通性',
  ],
  gemini_egress_setup_failed: [
    503,
    'Gemini 宿主服务在线，但隔离网络或绑定代理出口初始化失败，请检查绑定代理可用性与宿主服务日志',
  ],
  gemini_native_bridge_timeout: [503, 'CRAGGemini 本地通信通道握手超时，请稍候重试或检查宿主机 vm2api-gemini 服务日志'],
  gemini_account_read_failed: [502, '无法通过绑定代理读取 Google 账号信息，请检查代理连通性'],
  gemini_api_key_rejected: [
    400,
    'Google 未接受当前 Gemini API Key，请在 Google AI Studio 核对密钥有效性、计费状态与项目权限后重新填写',
  ],
  gemini_terminal_unavailable: [503, '无法启动 Gemini 终端，请检查宿主服务、Antigravity 安装和绑定代理'],
  gemini_terminal_conflict: [409, '此 Gemini 环境已有终端会话或正在执行其他操作，请稍后重试'],
  gemini_terminal_requires_oauth: [409, 'Antigravity CLI 需要有效的 Google OAuth 凭据，请重新授权后再启动'],
  gemini_terminal_limit: [429, '终端会话或连接票据已达上限，请关闭现有终端或稍后重试'],
  gemini_oauth_import_invalid: [400, 'Google 账号文件中的凭据格式无效'],
  gemini_oauth_import_rejected: [400, 'Google 凭据已过期或未获授权，请导出新文件或进行 Google 授权'],
  gemini_credential_json_oauth_only: [409, '仅 OAuth 类型的 Gemini 环境支持下载原始凭据 JSON'],
  gemini_credential_not_found: [404, '未找到该 Gemini 环境的本地原始凭据文件'],
  gemini_oauth_client_not_configured: [
    503,
    '宿主机未配置可用的 Google OAuth 客户端凭据，请检查 /etc/vm2api/gemini-oauth.env 或重新安装 Gemini 签名载荷',
  ],
  gemini_test_oauth_unsupported: [503, '当前签名载荷不支持 Google OAuth 推理测试'],
  gemini_test_auth_required: [409, '请先为 Gemini 环境完成授权'],
  gemini_test_invalid_input: [400, '请选择此环境的 Gemini 模型并输入有效的测试内容'],
  gemini_maintenance_lock_invalid: [503, 'Gemini 维护锁不受信，请联系宿主管理员修复属主和权限'],
  gemini_subscription_oauth_only: [409, GEMINI_LICENSE_MESSAGES.gemini_subscription_oauth_only],
  gemini_subscription_not_active: [409, GEMINI_LICENSE_MESSAGES.gemini_subscription_not_active],
  gemini_subscription_reclaim_unsupported: [409, GEMINI_LICENSE_MESSAGES.gemini_subscription_reclaim_unsupported],
  gemini_subscription_authority_unavailable: [502, GEMINI_LICENSE_MESSAGES.gemini_subscription_authority_unavailable],
  gemini_subscription_invalid_entitlement: [502, GEMINI_LICENSE_MESSAGES.gemini_subscription_invalid_entitlement],
  gemini_subscription_invalid_voucher: [400, GEMINI_LICENSE_MESSAGES.gemini_subscription_invalid_voucher],
  gemini_subscription_package_unready: [409, GEMINI_LICENSE_MESSAGES.gemini_subscription_package_unready],
  gemini_subscription_busy: [409, GEMINI_LICENSE_MESSAGES.gemini_subscription_busy],
  gemini_subscription_invalid_reclaim: [409, GEMINI_LICENSE_MESSAGES.gemini_subscription_invalid_reclaim],
  gemini_subscription_reclaim_limit: [409, GEMINI_LICENSE_MESSAGES.gemini_subscription_reclaim_limit],
  gemini_subscription_invalid_code: [400, GEMINI_LICENSE_MESSAGES.gemini_subscription_invalid_code],
  slot_limit_reached: [409, GEMINI_LICENSE_MESSAGES.slot_limit_reached],
  host_subscription_inactive: [403, GEMINI_LICENSE_MESSAGES.host_subscription_inactive],
  host_binding_conflict: [409, GEMINI_LICENSE_MESSAGES.host_binding_conflict],
  redeem_unavailable: [404, GEMINI_LICENSE_MESSAGES.redeem_unavailable],
  host_redeem_conflict: [409, GEMINI_LICENSE_MESSAGES.host_redeem_conflict],
  issuer_mismatch: [409, GEMINI_LICENSE_MESSAGES.issuer_mismatch],
  payload_key_unknown: [400, GEMINI_LICENSE_MESSAGES.payload_key_unknown],
  payload_key_conflict: [409, GEMINI_LICENSE_MESSAGES.payload_key_conflict],
  renewal_unavailable: [409, GEMINI_LICENSE_MESSAGES.renewal_unavailable],
  host_transfer_cooldown: [409, GEMINI_LICENSE_MESSAGES.host_transfer_cooldown],
  request_conflict: [409, GEMINI_LICENSE_MESSAGES.request_conflict],
  invalid_request: [400, GEMINI_LICENSE_MESSAGES.invalid_request],
  not_found: [404, GEMINI_LICENSE_MESSAGES.not_found],
  auth_forbidden: [403, GEMINI_LICENSE_MESSAGES.auth_forbidden],
}

export function isGeminiPanelPath(value) {
  return value === PANEL_PATH || value.startsWith(`${PANEL_PATH}/`)
}

/**
 * Resolve a master-key diagnostic pin header (`x-kin-pin-vm`, `x-kin-vm-id`, or `x-kin-vm`)
 * to a validated Gemini environment ID. Non-master keys are always ignored (returns null).
 */
export function parseMasterPinnedGeminiEnvId(req) {
  if (req?.apiKeyKind !== 'master') return null
  const raw = String(
    req?.headers?.['x-kin-pin-vm'] || req?.headers?.['x-kin-vm-id'] || req?.headers?.['x-kin-vm'] || '',
  ).trim()
  if (!raw) return null
  const stripped = raw.replace(/^(?:gemini_env|gemini):/i, '')
  return validId(stripped) ? stripped : null
}

const GEMINI_GENERATE_PATH_RE = /^\/(v1beta|v1)\/models\/([^/:]+):(generateContent|streamGenerateContent)$/
const GEMINI_MODEL_GET_PATH_RE = /^\/(v1beta|v1)\/models\/([^/:]+)$/

export function parseGeminiGeneratePath(pathname) {
  const match = GEMINI_GENERATE_PATH_RE.exec(String(pathname || ''))
  if (!match) return null
  let model = match[2]
  try {
    model = decodeURIComponent(match[2])
  } catch {}
  return {
    version: match[1],
    model,
    action: match[3],
    stream: match[3] === 'streamGenerateContent',
  }
}

export function parseGeminiModelGetPath(pathname) {
  const match = GEMINI_MODEL_GET_PATH_RE.exec(String(pathname || ''))
  if (!match) return null
  let model = match[2]
  try {
    model = decodeURIComponent(match[2])
  } catch {}
  return { version: match[1], model }
}

/** Paths only Gemini serves. These route by path alone. */
export function isGeminiPublicPath(value) {
  return (
    value === PUBLIC_PATH ||
    value.startsWith(`${PUBLIC_PATH}/`) ||
    Boolean(parseGeminiGeneratePath(value)) ||
    /^\/v1beta\/models\/[^/:]+$/.test(value)
  )
}

/**
 * Paths Gemini shares with the OpenAI protocol handlers. Routing these by path
 * alone would shadow those handlers for every other caller, so the dispatch
 * must also require a Gemini-group key — the same way /v1/models does.
 */
export function isGeminiSharedPath(value) {
  return (
    value === '/v1/chat/completions' ||
    value === '/chat/completions' ||
    value === '/v1/responses' ||
    value === '/responses'
  )
}

export function isGeminiResponsesCompactPath(value) {
  return value === '/v1/responses/compact' || value === '/responses/compact'
}

export function isGeminiImagesPath(value) {
  return (
    value === '/v1/images/generations' ||
    value === '/images/generations' ||
    value === '/v1/images/edits' ||
    value === '/images/edits'
  )
}

export function geminiKeyAllowsPath(pathname, method) {
  return (
    isGeminiPublicPath(pathname) ||
    // A Gemini key still reaches the shared OpenAI paths; only the dispatch
    // for other callers is path-independent.
    isGeminiSharedPath(pathname) ||
    (method === 'POST' && isGeminiResponsesCompactPath(pathname)) ||
    (method === 'POST' && isGeminiImagesPath(pathname)) ||
    (method === 'POST' && (pathname === '/v1/messages' || pathname === '/messages')) ||
    (method === 'GET' &&
      (['/models', '/v1/models', '/v1beta/models', '/v1/usage', '/v1/me/quota', '/v1/me/usage'].includes(pathname) ||
        Boolean(parseGeminiModelGetPath(pathname))))
  )
}

export function geminiProxyFor(proxyPool, proxyId, opts) {
  return proxyFor(proxyPool, proxyId, opts)
}

export function geminiProxyEgressOptionsFor(proxyPool, proxyId, opts) {
  return proxyEgressOptionsFor(proxyPool, proxyId, opts)
}

export function geminiProxyIpFor(proxyPool, proxyId, { ownerUserId = null } = {}) {
  const pool = typeof proxyPool === 'function' ? proxyPool() : proxyPool
  if (!pool || !validId(proxyId)) return null
  const proxy = proxyRecordFor(pool, proxyId, ownerUserId)
  const rawAuthProxy = pool?.getProxyByIdWithAuth?.(proxyId) || null
  const geo =
    (proxy && typeof proxy.geo === 'object' ? proxy.geo : null) || proxyGeoOf(proxy) || proxyGeoOf(rawAuthProxy)
  if (!geo || geo.error) return null
  return normalizeExplicitIp(geo.ip)
}

const AUTH_STAGE_MESSAGES = {
  network_prepare: 'Gemini 宿主服务在线，但隔离网络初始化失败，请检查宿主服务日志与 ip/nft/iptables 环境',
  relay_start: 'Gemini 宿主服务在线，但宿主侧代理中继未能启动，请检查宿主服务日志',
  proxy_probe:
    'Gemini 宿主服务在线，但隔离出口无法连通绑定代理，请检查绑定代理可用性、宿主前置代理路径，或确认宿主机防火墙放行 vm2agy* 隔离网卡访问宿主中继端口',
  egress_start: 'Gemini 宿主服务在线，但隔离出口转发组件（kin-egress）未能就绪，请检查宿主服务日志',
  sandbox_denied:
    'Gemini 宿主服务在线，但宿主机沙箱策略（AppArmor / bwrap）拒绝启动隔离进程，请前往「设置 → Gemini 维护」诊断并修复宿主',
  cli_launch: 'Gemini 宿主服务在线，但 Antigravity CLI 授权进程未能拉起，请检查宿主服务日志与签名载荷',
  cli_early_exit:
    'Gemini 宿主服务在线，但 Antigravity CLI 授权进程在输出授权链接前异常退出，请检查宿主服务日志、签名载荷与沙箱状态',
  challenge_wait: 'Gemini 宿主服务在线，但未能在时限内获取 Google 授权链接，请检查绑定代理连通性与宿主服务日志',
}
const AUTH_STAGE_CODES = new Set([
  'gemini_authorization_unavailable',
  'gemini_egress_setup_failed',
  'gemini_sandbox_apparmor_restricted',
  'gemini_sandbox_unavailable',
])

function hostError(code, status = 503, extra = null) {
  return Object.assign(new Error(code), { code, status, ...(extra || {}) })
}

export function officialGeminiAuthUrl(value) {
  try {
    if (typeof value !== 'string' || value.length > 4096) return null
    const url = new URL(value)
    if (
      url.origin !== 'https://accounts.google.com' ||
      url.pathname !== '/o/oauth2/auth' ||
      url.username ||
      url.password ||
      url.hash ||
      url.searchParams.get('redirect_uri') !== 'https://antigravity.google/oauth-callback' ||
      url.searchParams.get('response_type') !== 'code' ||
      url.searchParams.get('code_challenge_method') !== 'S256' ||
      !url.searchParams.get('state') ||
      !url.searchParams.get('code_challenge')
    )
      return null
    return url.href
  } catch {
    return null
  }
}

function hostRequest(socketPath, operation, payload = {}, { signal = null, connectRetryDelaysMs } = {}) {
  if (process.platform !== 'linux' || process.arch !== 'x64') throw hostError('gemini_host_unsupported_platform')
  if (!path.isAbsolute(socketPath || '')) throw hostError('gemini_host_invalid_socket')
  const terminal = operation.startsWith('terminal-')
  const timeout =
    operation === 'models' || operation === 'refresh'
      ? 45000
      : ['create', 'list', 'redeem', 'terminal-start'].includes(operation)
        ? 60000
        : 30000
  const body = JSON.stringify(payload ?? {})
  const deadline = AbortSignal.timeout(timeout)
  const reqSignal = signal ? AbortSignal.any([signal, deadline]) : deadline
  return withHostConnectRetry(
    () =>
      new Promise((resolve, reject) => {
        const request = http.request(
          {
            socketPath,
            method: 'POST',
            path: `/${operation}`,
            headers: { 'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(body) },
            signal: reqSignal,
          },
          async (response) => {
            try {
              const chunks = []
              let total = 0
              for await (const chunk of response) {
                total += chunk.length
                if (total > GEMINI_HOST_MAX_RESPONSE_BYTES) throw hostError(PROTOCOL_ERROR)
                chunks.push(chunk)
              }
              const data = JSON.parse(Buffer.concat(chunks))
              const knownStage =
                typeof data?.stage === 'string' && Object.hasOwn(AUTH_STAGE_MESSAGES, data.stage) ? data.stage : null
              if (
                response.statusCode !== 200 &&
                typeof data?.code === 'string' &&
                Object.hasOwn(HOST_ERRORS, data.code)
              ) {
                const stage = AUTH_STAGE_CODES.has(data.code) ? knownStage : null
                throw hostError(data.code, response.statusCode, stage ? { stage } : null)
              }
              if (response.statusCode === 503 && !data?.code && knownStage) {
                throw hostError('gemini_egress_setup_failed', 503, { stage: knownStage })
              }
              if (!terminal && operation !== 'redeem' && response.statusCode === 401 && !data?.code)
                throw hostError('gemini_oauth_required', 401)
              if (!terminal && operation !== 'redeem' && response.statusCode === 403 && !data?.code)
                throw hostError('gemini_account_ineligible', 403)
              if (!terminal && operation !== 'redeem' && response.statusCode === 404)
                throw hostError('gemini_environment_not_found', 404)
              if (!terminal && operation !== 'redeem' && response.statusCode === 409)
                throw hostError('gemini_environment_conflict', 409)
              if (!terminal && operation !== 'redeem' && response.statusCode === 429 && !data?.code)
                throw hostError('gemini_quota_exhausted', 429)
              if (terminal && response.statusCode === 404) throw hostError('gemini_terminal_unavailable')
              if (response.statusCode !== 200) throw hostError(FAILURE)
              resolve(data)
            } catch (error) {
              response.destroy()
              reject(error instanceof SyntaxError ? hostError(PROTOCOL_ERROR) : error)
            }
          },
        )
        request.once('error', (error) =>
          reject(
            hostError(
              SOCKET_ERRORS.get(error.code) || FAILURE,
              503,
              TRANSIENT_HOST_CONNECT_CODES.has(error?.code) ? { rawSocketCode: error.code } : null,
            ),
          ),
        )
        request.end(body)
      }),
    { signal, deadline, retryDelaysMs: connectRetryDelaysMs },
  )
}

function redactProxyAuth(value) {
  return value.replace(/(?:socks5h?|https?):\/\/[^\s/?#<>"`]*@[^\s<>"`]*/gi, '[redacted proxy URL]')
}

function text(value, size = 128) {
  return typeof value === 'string' && value.length ? redactProxyAuth(value).slice(0, size) : null
}

function items(value, size, project) {
  return Array.isArray(value) ? value.slice(0, size).map(project).filter(Boolean) : []
}

function modelName(model) {
  return typeof model === 'string' && MODEL.test(model) ? model : null
}

function validId(value) {
  return typeof value === 'string' && ID.test(value)
}

function validRunId(value) {
  return typeof value === 'string' && RUN_ID.test(value)
}

function parseConcurrency(value) {
  return Number.isSafeInteger(value) && value >= 1 && value <= MAX_CONCURRENCY ? value : null
}

function validPrompt(value) {
  return (
    typeof value === 'string' &&
    value.length <= MAX_PROMPT_BYTES &&
    Buffer.byteLength(value, 'utf8') <= MAX_PROMPT_BYTES &&
    value.trim().length > 0 &&
    !/[\uD800-\uDFFF]/u.test(value)
  )
}

function probeView(result) {
  if (typeof result?.ok !== 'boolean') throw hostError(PROTOCOL_ERROR)
  return {
    ok: result.ok,
    latency_ms: Number.isFinite(result.latency_ms) && result.latency_ms >= 0 ? result.latency_ms : null,
    ...(result.ok ? {} : { code: 'gemini_proxy_probe_failed' }),
  }
}

const UPSTREAM_SECRET_RE = /(?:Bearer\s+\S+|ya29\.[A-Za-z0-9._-]+|AIza[0-9A-Za-z_-]{20,}|1\/\/[A-Za-z0-9._-]{20,})/gi
const normalizeUpstreamReason = normalizeGoogleUpstreamReason

function sanitizeUpstreamDetail(value, maxLen = 300) {
  if (typeof value !== 'string') return null
  const cleaned = redactProxyAuth(value)
    .replace(UPSTREAM_SECRET_RE, '[redacted]')
    .replace(/[\x00-\x1f\x7f]+/g, ' ')
    .replace(/\s+/g, ' ')
    .trim()
  return cleaned ? cleaned.slice(0, maxLen) : null
}

function runView(result) {
  if (!RUN_STATES.has(result?.state) || typeof result.text !== 'string') throw hostError(PROTOCOL_ERROR)
  const view = { state: result.state, text: redactProxyAuth(result.text).slice(0, MAX_TEST_TEXT) }
  const usage = {}
  for (const key of ['input_tokens', 'output_tokens', 'total_tokens']) {
    const count = result.usage?.[key]
    if (Number.isSafeInteger(count) && count >= 0) usage[key] = count
  }
  if (Object.keys(usage).length) view.usage = usage
  if (result.state === 'failed') {
    const supplied = result.error?.code
    const code =
      typeof supplied === 'string' && Object.hasOwn(RUN_ERRORS, supplied) ? supplied : 'gemini_inference_failed'
    const upstreamReason = normalizeUpstreamReason(result.error?.upstream_reason)
    const rawDetail = sanitizeUpstreamDetail(result.error?.message)
    const detail = rawDetail && rawDetail !== code ? rawDetail : null
    const validationUrl = safeGoogleValidationUrl(result.error?.validation_url)
    const appealUrl = safeGoogleAppealUrl(result.error?.appeal_url || result.error?.validation_url)
    const message =
      code === 'gemini_account_ineligible' && upstreamReason === 'TOS_VIOLATION'
        ? 'Google 因违反服务条款已停用该账号的 Antigravity 服务（403 TOS_VIOLATION），请通过申诉链接提交复核或更换其他健康账号'
        : RUN_ERRORS[code][1]
    view.error = {
      code,
      message,
      ...(detail ? { detail } : {}),
      ...(upstreamReason ? { upstream_reason: upstreamReason } : {}),
      ...(validationUrl ? { validation_url: validationUrl } : {}),
      ...(appealUrl ? { appeal_url: appealUrl } : {}),
    }
  }
  return view
}

function isFraction(value) {
  return Number.isFinite(value) && value >= 0 && value <= 1
}

function normalizeResetAt(value) {
  const cleaned = text(value)
  if (!cleaned) return null
  const ms = Date.parse(cleaned)
  return Number.isFinite(ms) && ms <= 0 ? null : cleaned
}

function accountView(account) {
  if (!ACCOUNT_STATES.has(account?.state)) return null
  const current = account.state === 'ok' || account.state === 'partial'
  const eligibility = ACCOUNT_ELIGIBILITIES.has(account?.eligibility) ? account.eligibility : null
  const upstreamReason = normalizeUpstreamReason(account?.upstream_reason)
  const validationUrl = safeGoogleValidationUrl(account?.validation_url)
  const appealUrl = safeGoogleAppealUrl(account?.appeal_url || account?.validation_url)
  const modelCatalog = items(account.model_catalog, 128, (entry) =>
    modelName(entry?.id) &&
    ANTIGRAVITY_PROVIDERS.has(entry?.provider) &&
    ANTIGRAVITY_QUOTA_GROUPS.has(entry?.quota_group)
      ? { id: entry.id, provider: entry.provider, quota_group: entry.quota_group }
      : null,
  )
  const errorCode =
    typeof account?.error_code === 'string' && /^[a-z0-9][a-z0-9._-]{0,63}$/.test(account.error_code)
      ? account.error_code
      : null
  const errorMessage = text(account?.error_message, 240)
  const httpStatus =
    Number.isSafeInteger(account?.http_status) && account.http_status >= 0 && account.http_status <= 599
      ? account.http_status
      : null
  return {
    state: account.state,
    checked_at: text(account.checked_at),
    data_at: text(account.data_at) || (current ? text(account.checked_at) : null),
    email: text(account.email, 254),
    ...(text(account.principal_email, 254) ? { principal_email: text(account.principal_email, 254) } : {}),
    ...(text(account.oauth_client_id, 256) ? { oauth_client_id: text(account.oauth_client_id, 256) } : {}),
    ...(typeof account.tos_accepted === 'boolean' ? { tos_accepted: account.tos_accepted } : {}),
    ...(typeof account.is_gcp_tos === 'boolean' ? { is_gcp_tos: account.is_gcp_tos } : {}),
    ...(account.has_firebase_id_token === true ? { has_firebase_id_token: true } : {}),
    project_id: text(account.project_id),
    region: text(account.region),
    plan: text(account.plan),
    ...(typeof account.plan_id === 'string' && PLAN_ID.test(account.plan_id) ? { plan_id: account.plan_id } : {}),
    expires_at: text(account.expires_at),
    ...(eligibility ? { eligibility } : {}),
    ...(upstreamReason ? { upstream_reason: upstreamReason } : {}),
    ...(validationUrl ? { validation_url: validationUrl } : {}),
    ...(appealUrl ? { appeal_url: appealUrl } : {}),
    ...(errorCode ? { error_code: errorCode } : {}),
    ...(errorMessage ? { error_message: errorMessage } : {}),
    ...(httpStatus != null ? { http_status: httpStatus } : {}),
    ...(modelCatalog.length ? { model_catalog: modelCatalog } : {}),
    quotas: items(account.quotas, 128, (quota) =>
      modelName(quota?.model) && isFraction(quota.remaining_fraction)
        ? {
            model: quota.model,
            remaining_fraction: quota.remaining_fraction,
            reset_at: normalizeResetAt(quota.reset_at),
          }
        : null,
    ),
    quota_groups: (() => {
      const grouped = items(account.quota_groups, 12, (group) => {
        const name = text(group?.name)
        const windows = items(group?.windows, 4, (window) => {
          if (
            !modelName(window?.id) ||
            !['5h', 'weekly'].includes(window.period) ||
            !(window.remaining_fraction === null || isFraction(window.remaining_fraction))
          )
            return null
          return {
            id: window.id,
            period: window.period,
            remaining_fraction: window.remaining_fraction,
            reset_at: normalizeResetAt(window.reset_at),
          }
        })
        return name && windows.length ? { name, windows } : null
      })
      if (grouped.length > 0 || !Array.isArray(account.quota_groups)) return grouped
      // Fallback: fold flat agy `/usage` buckets `{ id, group, window, remaining_fraction, reset_at }`.
      const byGroup = new Map()
      for (const bucket of account.quota_groups.slice(0, 48)) {
        const period = bucket?.window || bucket?.period
        if (
          !modelName(bucket?.id) ||
          !['5h', 'weekly'].includes(period) ||
          !(bucket.remaining_fraction === null || isFraction(bucket.remaining_fraction))
        )
          continue
        const gName = text(bucket.group || bucket.name) || 'Gemini Models'
        if (!byGroup.has(gName)) {
          if (byGroup.size >= 12) continue
          byGroup.set(gName, [])
        }
        const list = byGroup.get(gName)
        if (list.length < 4) {
          list.push({
            id: bucket.id,
            period,
            remaining_fraction: bucket.remaining_fraction,
            reset_at: normalizeResetAt(bucket.reset_at),
          })
        }
      }
      return [...byGroup.entries()].map(([name, windows]) => ({ name, windows }))
    })(),
    ...(typeof account.usage_source === 'string' && /^[a-z0-9][a-z0-9_-]{0,47}$/.test(account.usage_source)
      ? { usage_source: account.usage_source }
      : {}),
    ...(text(account.usage_probed_at) ? { usage_probed_at: text(account.usage_probed_at) } : {}),
    ...(account.usage_probe_error &&
    typeof account.usage_probe_error === 'object' &&
    !Array.isArray(account.usage_probe_error)
      ? (() => {
          const errCode =
            typeof account.usage_probe_error.code === 'string' &&
            /^[a-z0-9][a-z0-9._-]{0,63}$/.test(account.usage_probe_error.code)
              ? account.usage_probe_error.code
              : null
          const errMsg = text(account.usage_probe_error.message, 240)
          const errAt = text(account.usage_probe_error.at)
          return errCode || errMsg || errAt
            ? {
                usage_probe_error: {
                  ...(errCode ? { code: errCode } : {}),
                  ...(errMsg ? { message: errMsg } : {}),
                  ...(errAt ? { at: errAt } : {}),
                },
              }
            : {}
        })()
      : {}),
    credits: items(account.credits, 16, (credit) => {
      const type = text(credit?.type)
      const amount = text(credit?.amount)
      return type && amount != null ? { type, amount } : null
    }),
  }
}

function inferenceTimestamp(value) {
  return typeof value === 'string' && INFERENCE_TIMESTAMP.test(value) && Number.isFinite(Date.parse(value))
    ? value
    : null
}

function lastInferenceView(value) {
  if (!INFERENCE_STATES.has(value?.state)) return null
  const { state } = value
  const model = modelName(value.model)
  const startedAt = inferenceTimestamp(value.started_at)
  const finishedAt = state === 'running' ? null : inferenceTimestamp(value.finished_at)
  if (!model || !startedAt || (state !== 'running' && !finishedAt)) return null
  const errorCode =
    (state === 'failed' || state === 'cancelled') && INFERENCE_ERROR_CODES.has(value.error_code)
      ? value.error_code
      : null
  const errorDetail = state === 'failed' ? sanitizeUpstreamDetail(value.error_detail) : null
  const upstreamReason = state === 'failed' ? normalizeUpstreamReason(value.upstream_reason) : null
  const validationUrl = state === 'failed' ? safeGoogleValidationUrl(value.validation_url) : null
  const appealUrl = state === 'failed' ? safeGoogleAppealUrl(value.appeal_url || value.validation_url) : null
  return {
    state,
    model,
    started_at: startedAt,
    finished_at: finishedAt,
    error_code: errorCode,
    ...(errorDetail ? { error_detail: errorDetail } : {}),
    ...(upstreamReason ? { upstream_reason: upstreamReason } : {}),
    ...(validationUrl ? { validation_url: validationUrl } : {}),
    ...(appealUrl ? { appeal_url: appealUrl } : {}),
  }
}

function cragLicenseView(value) {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return null
  return {
    product: text(value.product, 32) || 'craggemini',
    status: text(value.status, 32) || 'unlicensed',
    valid: value.valid === true,
    ...(typeof value.seat_required === 'boolean' ? { seat_required: value.seat_required } : {}),
    ...(text(value.binding, 32) ? { binding: text(value.binding, 32) } : {}),
    ...(text(value.kind, 32) ? { kind: text(value.kind, 32) } : {}),
    ...(text(value.scope, 32) ? { scope: text(value.scope, 32) } : {}),
    ...(Number.isSafeInteger(value.seat) && value.seat > 0 ? { seat: value.seat } : {}),
    ...(text(value.license_id, 128) ? { license_id: text(value.license_id, 128) } : {}),
    ...(text(value.payload_key_id, 64) ? { payload_key_id: text(value.payload_key_id, 64) } : {}),
    ...(typeof value.sync_pending === 'boolean' ? { sync_pending: value.sync_pending } : {}),
    ...(Number.isSafeInteger(value.issued_at) ? { issued_at: value.issued_at } : {}),
    ...(Number.isSafeInteger(value.not_before) ? { not_before: value.not_before } : {}),
    ...(Number.isSafeInteger(value.expires_at) ? { expires_at: value.expires_at } : {}),
    ...(text(value.code, 64) ? { code: text(value.code, 64) } : {}),
    ...(text(value.message, 256) ? { message: text(value.message, 256) } : {}),
  }
}

function geminiUsageView(cost) {
  if (!cost) return null
  const today = cost.today && typeof cost.today === 'object' ? cost.today : null
  const todayInput = Number(cost.today_input_tokens ?? today?.input_tokens ?? 0)
  const todayOut = Number(cost.today_output_tokens ?? today?.output_tokens ?? 0)
  const todayRead = Number(cost.today_cache_read_tokens ?? today?.cache_read_tokens ?? 0)
  const todayWrite = Number(cost.today_cache_creation_tokens ?? today?.cache_creation_tokens ?? 0)
  const prompt = todayInput + todayRead + todayWrite
  const totalTokens =
    Number(cost.input_tokens || 0) +
    Number(cost.output_tokens || 0) +
    Number(cost.cache_read_tokens || 0) +
    Number(cost.cache_creation_tokens || 0)
  return {
    requests: Number(cost.requests || 0),
    today_cost: Number(cost.today_cost ?? today?.total_cost ?? 0),
    today_requests: Number(cost.today_requests ?? today?.requests ?? 0),
    today_tokens: todayInput + todayOut + todayRead + todayWrite,
    today_input_tokens: todayInput,
    today_output_tokens: todayOut,
    today_cache_read_tokens: todayRead,
    today_cache_creation_tokens: todayWrite,
    cache_hit_rate: prompt > 0 ? Math.min(1, todayRead / prompt) : null,
    window_5h_cost: Number(cost.window_5h_cost || 0),
    window_5h_requests: Number(cost.window_5h_requests || 0),
    window_5h_tokens: Number(cost.window_5h_tokens || 0),
    window_7d_cost: Number(cost.window_7d_cost || 0),
    window_7d_requests: Number(cost.window_7d_requests || 0),
    window_7d_success: Number(cost.window_7d_success || 0),
    window_7d_errors: Number(cost.window_7d_errors || 0),
    window_7d_tokens: Number(cost.window_7d_tokens || 0),
    total_cost: Number(cost.total_cost || 0),
    total_tokens: totalTokens,
    health_24h: Array.isArray(cost.health_24h) ? cost.health_24h : null,
  }
}

function mergeGeminiPeriod(a, b) {
  if (!a) return b ? { ...b } : null
  if (!b) return { ...a }
  return {
    requests: Number(a.requests || 0) + Number(b.requests || 0),
    success: Number(a.success || 0) + Number(b.success || 0),
    errors: Number(a.errors || 0) + Number(b.errors || 0),
    input_tokens: Number(a.input_tokens || 0) + Number(b.input_tokens || 0),
    output_tokens: Number(a.output_tokens || 0) + Number(b.output_tokens || 0),
    cache_read_tokens: Number(a.cache_read_tokens || 0) + Number(b.cache_read_tokens || 0),
    cache_creation_tokens: Number(a.cache_creation_tokens || 0) + Number(b.cache_creation_tokens || 0),
    prompt_tokens: Number(a.prompt_tokens || 0) + Number(b.prompt_tokens || 0),
    input_cost: Number(a.input_cost || 0) + Number(b.input_cost || 0),
    output_cost: Number(a.output_cost || 0) + Number(b.output_cost || 0),
    cache_read_cost: Number(a.cache_read_cost || 0) + Number(b.cache_read_cost || 0),
    cache_creation_cost: Number(a.cache_creation_cost || 0) + Number(b.cache_creation_cost || 0),
    total_cost: Number(a.total_cost || 0) + Number(b.total_cost || 0),
    unpriced: Number(a.unpriced || 0) + Number(b.unpriced || 0),
  }
}

function mergeHealth24h(a, b) {
  if (!Array.isArray(a))
    return Array.isArray(b) ? b.map((pair) => [Number(pair?.[0] || 0), Number(pair?.[1] || 0)]) : null
  if (!Array.isArray(b)) return a.map((pair) => [Number(pair?.[0] || 0), Number(pair?.[1] || 0)])
  const len = Math.max(a.length, b.length)
  const out = new Array(len)
  for (let i = 0; i < len; i += 1) {
    out[i] = [Number(a[i]?.[0] || 0) + Number(b[i]?.[0] || 0), Number(a[i]?.[1] || 0) + Number(b[i]?.[1] || 0)]
  }
  return out
}

function mergeGeminiBillingRows(prev, next, envId) {
  if (!prev) return next
  const today = mergeGeminiPeriod(prev.today, next.today)
  const window_5h = mergeGeminiPeriod(prev.window_5h, next.window_5h)
  const window_7d = mergeGeminiPeriod(prev.window_7d, next.window_7d)
  const sum = (key) => Number(prev[key] || 0) + Number(next[key] || 0)
  return {
    ...prev,
    account_id: prev.account_id === envId ? prev.account_id : next.account_id || prev.account_id,
    vm_id: `gemini:${envId}`,
    requests: sum('requests'),
    success: sum('success'),
    errors: sum('errors'),
    input_tokens: sum('input_tokens'),
    output_tokens: sum('output_tokens'),
    cache_read_tokens: sum('cache_read_tokens'),
    cache_creation_tokens: sum('cache_creation_tokens'),
    prompt_tokens: sum('prompt_tokens'),
    input_cost: sum('input_cost'),
    output_cost: sum('output_cost'),
    cache_read_cost: sum('cache_read_cost'),
    cache_creation_cost: sum('cache_creation_cost'),
    total_cost: sum('total_cost'),
    unpriced: sum('unpriced'),
    today,
    window_5h,
    window_7d,
    today_cost:
      Number(prev.today_cost ?? prev.today?.total_cost ?? 0) + Number(next.today_cost ?? next.today?.total_cost ?? 0),
    today_requests:
      Number(prev.today_requests ?? prev.today?.requests ?? 0) +
      Number(next.today_requests ?? next.today?.requests ?? 0),
    today_input_tokens:
      Number(prev.today_input_tokens ?? prev.today?.input_tokens ?? 0) +
      Number(next.today_input_tokens ?? next.today?.input_tokens ?? 0),
    today_output_tokens:
      Number(prev.today_output_tokens ?? prev.today?.output_tokens ?? 0) +
      Number(next.today_output_tokens ?? next.today?.output_tokens ?? 0),
    today_cache_read_tokens:
      Number(prev.today_cache_read_tokens ?? prev.today?.cache_read_tokens ?? 0) +
      Number(next.today_cache_read_tokens ?? next.today?.cache_read_tokens ?? 0),
    today_cache_creation_tokens:
      Number(prev.today_cache_creation_tokens ?? prev.today?.cache_creation_tokens ?? 0) +
      Number(next.today_cache_creation_tokens ?? next.today?.cache_creation_tokens ?? 0),
    window_5h_cost: sum('window_5h_cost'),
    window_5h_requests: sum('window_5h_requests'),
    window_5h_tokens: sum('window_5h_tokens'),
    window_7d_cost: sum('window_7d_cost'),
    window_7d_requests: sum('window_7d_requests'),
    window_7d_success: sum('window_7d_success'),
    window_7d_errors: sum('window_7d_errors'),
    window_7d_tokens: sum('window_7d_tokens'),
    health_24h: mergeHealth24h(prev.health_24h, next.health_24h),
  }
}

function geminiPeriodView(row) {
  if (!row || typeof row !== 'object') return null
  return {
    requests: Number(row.requests || 0),
    input_tokens: Number(row.input_tokens || 0),
    output_tokens: Number(row.output_tokens || 0),
    cache_read_tokens: Number(row.cache_read_tokens || 0),
    cache_creation_tokens: Number(row.cache_creation_tokens || 0),
    total_cost: Number(row.total_cost || 0),
  }
}

async function indexGeminiBillingAccountsAsync(requestLog, { bypass = false, envIds = null } = {}) {
  const byEnvId = new Map()
  const lifetimeAccounts = new Map()
  if (!requestLog) return { byEnvId, lifetimeAccounts }
  let billing = null
  const opts = bypass ? { bypass: true } : undefined
  try {
    if (typeof requestLog.billingStatsAsync === 'function') {
      billing = opts ? await requestLog.billingStatsAsync(opts) : await requestLog.billingStatsAsync()
    } else if (typeof requestLog.repo?.billingStatsAsync === 'function') {
      billing = opts ? await requestLog.repo.billingStatsAsync(opts) : await requestLog.repo.billingStatsAsync()
    } else if (typeof requestLog.billingStats === 'function') {
      billing = requestLog.billingStats()
    } else {
      return { byEnvId, lifetimeAccounts }
    }
  } catch {
    return { byEnvId, lifetimeAccounts }
  }
  for (const row of billing?.lifetime_accounts || []) {
    if (row?.account_id != null) lifetimeAccounts.set(String(row.account_id), row)
  }
  const knownEnvIds = envIds ? new Set([...envIds].map((x) => String(x || '').trim()).filter(Boolean)) : null
  for (const row of billing?.accounts || []) {
    const vmId = typeof row?.vm_id === 'string' ? row.vm_id.trim() : ''
    if (!vmId) continue
    let envId = ''
    if (vmId.startsWith('gemini:')) {
      envId = vmId.slice('gemini:'.length).trim()
    } else if (knownEnvIds?.has(vmId)) {
      envId = vmId
    }
    if (!envId) continue
    byEnvId.set(envId, mergeGeminiBillingRows(byEnvId.get(envId), row, envId))
  }
  return { byEnvId, lifetimeAccounts }
}

function geminiArchiveUsage(id, lifecycle, lifetimeAccounts) {
  let cost = 0
  let tokens = 0
  for (const key of new Set([id, lifecycle?.credential_key, `gemini:slot:${id}`].filter(Boolean).map(String))) {
    const row = lifetimeAccounts?.get(key)
    cost += Number(row?.total_cost || 0)
    tokens += Number(row?.total_tokens || 0)
  }
  return cost > 0 || tokens > 0 ? { cost, tokens } : null
}

function geminiEmailOf(env) {
  const candidates = [
    env?.email,
    env?.account?.email,
    env?.account?.principal_email,
    env?.computer_profile?.account?.principal_email,
  ]
  for (const raw of candidates) {
    const value = typeof raw === 'string' ? raw.trim() : ''
    if (value) return value
  }
  return null
}

function geminiSubscriptionAccountKey(env) {
  return normalizeSubscriptionAccountKey(geminiEmailOf(env))
}

function geminiCredentialKeyOf(env, { fallbackEmail = null, secretMaterial = null } = {}) {
  const email = geminiEmailOf(env) || fallbackEmail || null
  const googleSub = env?.account?.sub || env?.account?.id || null
  const authMethod = env?.auth_method === 'api_key' ? 'api_key' : 'oauth'
  return (
    deriveCredentialKey({
      provider: 'gemini',
      googleSub,
      email,
      secretMaterial,
      authMethod,
    }) || (env?.id ? `gemini:slot:${env.id}` : null)
  )
}

function isGeminiEnvCredentialHealthy(env) {
  if (!env || env.auth_state !== 'authorized') return false
  const accountState = env.account?.state
  return !accountState || accountState === 'ok' || accountState === 'partial'
}
function resolveLiveInflight(inflight, value, liveNode) {
  const nodeInflight = Number.isSafeInteger(inflight) && inflight >= 0 ? inflight : null
  const hostActive = Number.isSafeInteger(value?.active_slots) && value.active_slots >= 0 ? value.active_slots : null
  const rustRaw = liveNode?.source === 'rust-live' ? Number(liveNode.in_flight) : NaN
  const rustInflight = Number.isSafeInteger(rustRaw) && rustRaw >= 0 ? rustRaw : null
  if (rustInflight != null) {
    return Math.max(rustInflight, nodeInflight ?? 0)
  }
  if (nodeInflight != null || hostActive != null) {
    return Math.max(nodeInflight ?? 0, hostActive ?? 0)
  }
  return null
}

function resolveEffectiveMaxConcurrency(value, liveNode) {
  const configured = parseConcurrency(value?.max_concurrency)
  const liveRaw = Number(liveNode?.max_concurrency)
  const liveMax = Number.isSafeInteger(liveRaw) && liveRaw > 0 ? liveRaw : null
  if (configured == null && liveMax == null) return null
  return liveMax ?? configured
}

function environmentView(
  value,
  {
    id,
    proxyId,
    proxyPool,
    proxyLookup = null,
    withProxyReady = false,
    billingReady = false,
    ownerUserId = null,
    usage = null,
    lifetimeAccounts = null,
    inflight = null,
    completionEvidence = null,
    nowMs = Date.now(),
    slotPref = null,
    globalConfig = null,
    restriction = null,
    circuit = null,
    liveUnschedulable = null,
    liveNode = null,
    supplierTag = undefined,
    slotIdentity = null,
    credentialLifecycle = undefined,
    credentialAggregate = undefined,
    credentialHistory = undefined,
  } = {},
) {
  if (
    !validId(value?.id) ||
    !validId(value.proxy_id) ||
    !STATES.has(value.auth_state) ||
    (id !== undefined && value.id !== id) ||
    (proxyId !== undefined && value.proxy_id !== proxyId)
  ) {
    throw hostError(PROTOCOL_ERROR)
  }
  const normalizedOwner = normalizeOwnerId(ownerUserId)
  const proxyUrl =
    (proxyLookup || proxyPool) && (withProxyReady || value.last_inference != null || completionEvidence)
      ? proxyLookup
        ? proxyLookup.urlOf(value.proxy_id, normalizedOwner)
        : inventoryProxyUrl(proxyPool, value.proxy_id, normalizedOwner)
      : undefined
  // Compare with the current configured endpoint and credentials, not only the ID.
  // The digest is private to the host/control plane and is not projected out.
  const matchesProxy =
    proxyUrl && value.last_inference != null && inventoryProxyDigest(proxyUrl) === value.last_inference_proxy_sha256
  const resolvedInflight = resolveLiveInflight(inflight, value, liveNode)
  const rawModelsList = items(
    Array.isArray(value.models) && value.models.length
      ? value.models
      : Array.isArray(value.call_models)
        ? value.call_models
        : value.models,
    128,
    modelName,
  )
  const rawCallModelsList = Array.isArray(value.call_models) ? items(value.call_models, 128, modelName) : null
  const envCatalogIdx = indexAccountModelCatalog(value.account)
  const activeModelPolicy = getGeminiModelPolicy()
  const filterEnabledEnvModel = (rawId) => {
    if (isBlockedUpstreamGeminiModel(rawId)) return false
    const hint = envCatalogIdx.get(rawId) || null
    const classified = classifyAntigravityModel(rawId, hint?.provider, hint?.quota_group)
    return (
      isGeminiModelEnabled(activeModelPolicy, rawId) &&
      isGeminiCatalogModelEnabled(activeModelPolicy, classified.public_id)
    )
  }
  const collapseEnvModelList = (rawList) => {
    const collapsed = collapseAntigravityModels(rawList.filter(filterEnabledEnvModel), {
      catalogIndex: envCatalogIdx,
      isEnabled: (publicId) => isGeminiCatalogModelEnabled(activeModelPolicy, publicId),
    })
    const visible = []
    const seen = new Set()
    const modelEfforts = {}
    for (const entry of collapsed) {
      if (!isGeminiCatalogModelEnabled(activeModelPolicy, entry.publicId)) continue
      const isPolicyModel = isAntigravityPolicyModelId(entry.publicId)
      const displayId = isPolicyModel ? entry.publicId : entry.raw_models?.[0] || entry.publicId
      if (!displayId || seen.has(displayId)) continue
      seen.add(displayId)
      visible.push(displayId)
      if (isPolicyModel) {
        const policyRow = resolveGeminiPolicyEntry(entry.publicId)
        const supportsThinking = policyRow
          ? policyRow.capabilities?.supports_thinking !== false && policyRow.capabilities?.thinking_mode !== 'none'
          : resolveGeminiDefaultEffort(entry.publicId, { policy: activeModelPolicy }) !== 'off'
        const supportsEffort = supportsThinking && policyRow?.capabilities?.supports_effort !== false
        const discovered = sortEfforts(entry.supported_efforts || [])
        if (!supportsThinking || !supportsEffort) {
          modelEfforts[entry.publicId] = { supported_efforts: [], default_effort: 'off' }
        } else if (entry.has_bare) {
          const policyEfforts = sortEfforts(policyRow?.capabilities?.supported_efforts || [])
          const supportedEfforts = sortEfforts([...policyEfforts, ...discovered]).filter((tier) =>
            isGeminiModelEnabled(activeModelPolicy, entry.publicId, { effort: tier }),
          )
          const defaultEffort =
            resolveGeminiDefaultEffort(entry.publicId, {
              policy: activeModelPolicy,
              availableTiers: null,
            }) || DEFAULT_GEMINI_EFFORT
          modelEfforts[entry.publicId] = { supported_efforts: supportedEfforts, default_effort: defaultEffort }
        } else {
          const defaultEffort =
            resolveGeminiDefaultEffort(entry.publicId, {
              policy: activeModelPolicy,
              availableTiers: discovered.length ? discovered : null,
            }) || DEFAULT_GEMINI_EFFORT
          modelEfforts[entry.publicId] = { supported_efforts: discovered, default_effort: defaultEffort }
        }
      }
    }
    return { visible, modelEfforts }
  }
  const rawEnabledModels = rawModelsList.filter(filterEnabledEnvModel)
  const { visible: visibleModels, modelEfforts: modelsEfforts } = collapseEnvModelList(rawModelsList)
  const collapsedCallModels = rawCallModelsList ? collapseEnvModelList(rawCallModelsList) : null
  const visibleCallModels = collapsedCallModels ? collapsedCallModels.visible : null
  const modelEfforts = {
    ...(collapsedCallModels?.modelEfforts || {}),
    ...modelsEfforts,
  }
  const telemetryOverride = typeof slotPref?.telemetry_enabled === 'boolean' ? slotPref.telemetry_enabled : null
  const effectiveTelemetry =
    typeof slotPref?.effective_telemetry_enabled === 'boolean'
      ? slotPref.effective_telemetry_enabled
      : resolveEffectiveTelemetryEnabled(
          telemetryOverride,
          globalConfig ??
            (typeof value.telemetry_enabled === 'boolean' ? { telemetry_enabled: value.telemetry_enabled } : null),
        )
  const rawSanitizedProfile =
    value.computer_profile && typeof value.computer_profile === 'object'
      ? sanitizeComputerProfileForApi(value.computer_profile)
      : null
  const sanitizedComputerProfile = rawSanitizedProfile
    ? {
        ...rawSanitizedProfile,
        telemetry: {
          ...(rawSanitizedProfile.telemetry || { clearcut_per_device_sampling: true }),
          enabled: effectiveTelemetry,
          mode: telemetryModeOf(telemetryOverride),
        },
      }
    : null
  const rawAccountView = accountView(value.account)
  const rawLastInferenceView =
    Object.hasOwn(value, 'last_inference') && matchesProxy ? lastInferenceView(value.last_inference) : null
  const hostEligibilitySupersededBySuccess = (() => {
    if (rawLastInferenceView?.state !== 'completed' || !rawLastInferenceView.finished_at) return false
    const checkedMs = rawAccountView?.checked_at ? Date.parse(rawAccountView.checked_at) : NaN
    const finishedMs = Date.parse(rawLastInferenceView.finished_at)
    return Number.isFinite(checkedMs) && Number.isFinite(finishedMs) && finishedMs >= checkedMs
  })()
  const hostBlockingUnschedulable = (() => {
    if (slotPref?.unschedulable || liveUnschedulable || value.auth_state !== 'authorized' || !rawAccountView) {
      return null
    }
    if (hostEligibilitySupersededBySuccess) return null
    const hostBlockingErr = geminiAccountBlockingErrorReason(rawAccountView)
    if (hostBlockingErr) {
      return {
        reason: hostBlockingErr,
        ...(rawAccountView.error_message ? { detail: rawAccountView.error_message } : {}),
        error_code:
          rawAccountView.error_code ||
          (hostBlockingErr === 'oauth_client_mismatch' ? 'gemini_oauth_client_mismatch' : 'gemini_oauth_required'),
        upstream_status: rawAccountView.http_status ?? (hostBlockingErr === 'oauth_client_mismatch' ? 503 : 401),
      }
    }
    if (rawAccountView.eligibility === 'verification_required') {
      return {
        reason: 'verification_required',
        ...(rawAccountView.error_message ? { detail: rawAccountView.error_message } : {}),
        error_code: rawAccountView.error_code || 'gemini_account_verification_required',
        upstream_reason: rawAccountView.upstream_reason || 'VALIDATION_REQUIRED',
        upstream_status: rawAccountView.http_status ?? 403,
        ...(rawAccountView.validation_url ? { validation_url: rawAccountView.validation_url } : {}),
      }
    }
    if (rawAccountView.eligibility === 'ineligible') {
      const banReason = confirmedGeminiCheckBanReason(value.account)
      if (banReason) {
        return {
          reason: banReason,
          ...(rawAccountView.error_message ? { detail: rawAccountView.error_message } : {}),
          error_code:
            rawAccountView.error_code ||
            (banReason === 'account_suspended' ? 'gemini_account_suspended' : 'gemini_account_ineligible'),
          upstream_reason:
            rawAccountView.upstream_reason ||
            (banReason === 'account_tos_disabled' ? 'TOS_VIOLATION' : 'ACCOUNT_SUSPENDED'),
          upstream_status: rawAccountView.http_status ?? 403,
          ...(rawAccountView.appeal_url ? { appeal_url: rawAccountView.appeal_url } : {}),
          permanent: true,
        }
      }
    }
    return null
  })()
  const effectiveUnschedulable =
    slotPref?.unschedulable ||
    (liveUnschedulable
      ? {
          reason: liveUnschedulable.reason || 'permanent_unschedulable',
          permanent: true,
        }
      : null) ||
    hostBlockingUnschedulable
  const unschedReason = String(slotPref?.unschedulable_reason ?? effectiveUnschedulable?.reason ?? '')
    .trim()
    .toLowerCase()
  const isVerificationRequired =
    unschedReason === 'verification_required' || unschedReason === 'account_verification_required'
  const isConfirmedBanned = Boolean(
    effectiveUnschedulable?.permanent ||
      CONFIRMED_BAN_UNSCHEDULABLE_REASONS.has(unschedReason) ||
      unschedReason === 'tos_violation' ||
      unschedReason === 'suspended',
  )
  const effectiveValidationUrl = safeGoogleValidationUrl(
    effectiveUnschedulable?.validation_url || rawAccountView?.validation_url || rawLastInferenceView?.validation_url,
  )
  const effectiveAppealUrl = safeGoogleAppealUrl(
    effectiveUnschedulable?.appeal_url ||
      rawAccountView?.appeal_url ||
      rawLastInferenceView?.appeal_url ||
      effectiveUnschedulable?.validation_url ||
      rawAccountView?.validation_url,
  )
  const mergedAccountView = (() => {
    if (!rawAccountView) return null
    if (isVerificationRequired) {
      return {
        ...rawAccountView,
        eligibility: rawAccountView.eligibility || 'verification_required',
        upstream_reason: rawAccountView.upstream_reason || 'VALIDATION_REQUIRED',
        ...(effectiveValidationUrl && !rawAccountView.validation_url ? { validation_url: effectiveValidationUrl } : {}),
        ...(effectiveUnschedulable?.detail && !rawAccountView.error_message
          ? { error_message: effectiveUnschedulable.detail }
          : {}),
      }
    }
    if (isConfirmedBanned) {
      const inferredReason =
        rawAccountView.upstream_reason ||
        effectiveUnschedulable?.upstream_reason ||
        (unschedReason === 'account_tos_disabled' || unschedReason === 'tos_violation'
          ? 'TOS_VIOLATION'
          : 'ACCOUNT_SUSPENDED')
      return {
        ...rawAccountView,
        eligibility: rawAccountView.eligibility || 'ineligible',
        upstream_reason: inferredReason,
        ...(effectiveAppealUrl && !rawAccountView.appeal_url ? { appeal_url: effectiveAppealUrl } : {}),
        ...(effectiveUnschedulable?.detail && !rawAccountView.error_message
          ? { error_message: effectiveUnschedulable.detail }
          : {}),
      }
    }
    return rawAccountView
  })()
  const resolvedEmail = geminiEmailOf(value) || slotIdentity?.email || null
  const resolvedSlotCode = slotIdentity?.slot_code || slotPref?.slot_code || null
  const resolvedSlotSeq = Number.isInteger(slotIdentity?.slot_seq)
    ? slotIdentity.slot_seq
    : Number.isInteger(slotPref?.slot_seq)
      ? slotPref.slot_seq
      : null
  const lcHasUsage =
    credentialLifecycle &&
    (Number(credentialLifecycle.requests || 0) > 0 ||
      Number(credentialLifecycle.total_cost || 0) > 0 ||
      Number(credentialLifecycle.total_tokens || 0) > 0)
  const usageHasData =
    usage &&
    (Number(usage.requests || 0) > 0 || Number(usage.total_cost || 0) > 0 || Number(usage.total_tokens || 0) > 0)
  const archive = geminiArchiveUsage(value.id, credentialLifecycle, lifetimeAccounts)
  const resolvedLifetimeUsage =
    credentialLifecycle && (lcHasUsage || (!archive && !usageHasData))
      ? {
          cost: Number(credentialLifecycle.total_cost || 0),
          tokens: Number(credentialLifecycle.total_tokens || 0),
          requests: Number(credentialLifecycle.requests || 0),
        }
      : archive
        ? {
            ...archive,
            ...(credentialLifecycle?.requests != null
              ? { requests: Number(credentialLifecycle.requests) }
              : usage?.requests != null
                ? { requests: Number(usage.requests) }
                : {}),
          }
        : usage
          ? {
              cost: Number(usage.total_cost || 0),
              tokens: Number(usage.total_tokens || 0),
              requests: Number(usage.requests || 0),
            }
          : null
  const effectiveSubscription = resolveEffectiveSubscriptionExpiry({
    manualAt: slotPref?.subscription_expires_at ?? null,
    manualAccount: slotPref?.subscription_expires_account ?? null,
    currentAccount: geminiSubscriptionAccountKey(value) || normalizeSubscriptionAccountKey(resolvedEmail),
    oauthAt: null,
  })
  const quotaStatus = summarizeGeminiQuota(value.account, rawEnabledModels, nowMs)
  const effectiveSchedulable = (slotPref ? slotPref.schedulable !== false : true) && !effectiveUnschedulable
  const resolvedMaxConc = parseConcurrency(value.max_concurrency)
  const effectiveMaxConc = resolveEffectiveMaxConcurrency(value, liveNode)
  const unavailableReasons = new Set()
  if (Array.isArray(liveNode?.unavailable_reasons)) {
    for (const r of liveNode.unavailable_reasons) {
      if (r) unavailableReasons.add(String(r))
    }
  }
  const operatorOff = slotPref?.schedulable === false || value.auth_state === 'disabled'
  if (operatorOff) unavailableReasons.add('disabled')
  if (liveUnschedulable?.permanent || effectiveUnschedulable?.permanent) unavailableReasons.add('permanent_ban')
  if (value.auth_state !== 'authorized' && value.auth_state !== 'disabled') unavailableReasons.add('auth_dead')
  if (value.oauth_imported === true && value.auth_method === 'oauth') unavailableReasons.add('auth_dead')
  if (effectiveUnschedulable && !effectiveUnschedulable.permanent) {
    const r = String(slotPref?.unschedulable_reason ?? effectiveUnschedulable.reason ?? '').toLowerCase()
    if (/permanent_ban|account_suspended|tos_disabled/.test(r)) unavailableReasons.add('permanent_ban')
    else if (/reauth|oauth|auth|credential|ineligible|verification|location/.test(r))
      unavailableReasons.add('auth_dead')
    else if (/proxy/.test(r)) unavailableReasons.add('proxy_not_ready')
    else if (/license/.test(r)) unavailableReasons.add('license_invalid')
    else unavailableReasons.add('hard_fault_cooldown')
  }
  if (withProxyReady && proxyPool && !proxyUrl) unavailableReasons.add('proxy_not_ready')
  if (value.crag_license && value.crag_license.valid === false) unavailableReasons.add('license_invalid')
  if (value.auth_state === 'authorized' && value.models_discovered !== true && visibleModels.length === 0) {
    unavailableReasons.add('offline')
  }
  const availabilityState =
    liveNode?.availability_state === 'unavailable' || unavailableReasons.size > 0 ? 'unavailable' : 'available'
  const googleAccountStatus = isVerificationRequired
    ? 'verification_required'
    : isConfirmedBanned
      ? 'banned'
      : availabilityState === 'available'
        ? 'online'
        : 'unavailable'
  const envStatus = isVerificationRequired
    ? 'verification_required'
    : isConfirmedBanned
      ? 'banned'
      : googleAccountStatus === 'online'
        ? 'ready'
        : operatorOff
          ? 'disabled'
          : value.auth_state === 'reauth_required' ||
              value.auth_state === 'authorizing' ||
              value.auth_state === 'unverified'
            ? value.auth_state
            : 'unavailable'
  const disabledReasonText = isVerificationRequired
    ? '需验证（403 VALIDATION_REQUIRED）'
    : unschedReason === 'account_tos_disabled' || unschedReason === 'tos_violation'
      ? 'Google 因违反服务条款已停用该账号的 Antigravity 服务（403 TOS_VIOLATION），请通过申诉链接提交复核或更换其他健康账号 (gemini_account_ineligible)'
      : isConfirmedBanned
        ? 'Google 已停用或封禁该账号的 Antigravity 服务（403）'
        : effectiveUnschedulable
          ? slotPref?.unschedulable_detail || effectiveUnschedulable.detail || effectiveUnschedulable.reason || null
          : null
  const lastErrorText =
    (effectiveUnschedulable && (slotPref?.unschedulable_detail || effectiveUnschedulable.detail)) ||
    mergedAccountView?.error_message ||
    rawLastInferenceView?.error_detail ||
    null
  const restrictReasons = new Set()
  if (availabilityState === 'available') {
    for (const r of attributeGeminiSaturation(liveNode?.restrict_reasons, {
      inflight: resolvedInflight,
      maxConcurrency: effectiveMaxConc,
    })) {
      if (r) restrictReasons.add(String(r))
    }
    if (quotaStatus.state === 'exhausted') {
      restrictReasons.add('quota_gate_reached')
    }
    if (restriction && !restriction.permanent) {
      const r = String(restriction.reason || '').toLowerCase()
      restrictReasons.add(r.includes('quota') ? 'quota_gate_reached' : 'rate_limited_429')
    }
  }
  const restricted = availabilityState === 'available' && (Boolean(liveNode?.restricted) || restrictReasons.size > 0)
  const scheduleState = availabilityState === 'available' ? 'on' : operatorOff ? 'off' : 'unschedulable'
  const restrictionUntil =
    restriction?.until ??
    (Number(liveNode?.restriction_until_ms) > nowMs ? Number(liveNode.restriction_until_ms) : null) ??
    (quotaStatus.reset_at ? Date.parse(quotaStatus.reset_at) || null : null)
  return {
    id: value.id,
    main_pool: 'google',
    ...(resolvedSlotCode ? { slot_code: resolvedSlotCode } : {}),
    ...(resolvedSlotSeq != null ? { slot_seq: resolvedSlotSeq } : {}),
    ...(resolvedEmail ? { email: resolvedEmail } : {}),
    proxy_id: value.proxy_id,
    ...(normalizedOwner ? { owner_user_id: normalizedOwner } : {}),
    ...(supplierTag !== undefined ? attachSupplierFields({}, supplierTag) : {}),
    ...(effectiveSubscription.subscription_expires_at ? effectiveSubscription : {}),
    ...(withProxyReady && proxyPool && { proxy_ready: Boolean(proxyUrl) }),
    name: (slotPref?.display_name && text(slotPref.display_name, 80)) || text(value.name, 80) || '',
    status: envStatus,
    google_account_status: googleAccountStatus,
    auth_state: value.auth_state,
    auth_method: value.auth_method === 'api_key' ? 'api_key' : 'oauth',
    schedulable: effectiveSchedulable,
    availability_state: availabilityState,
    restricted,
    restrict_reasons: [...restrictReasons],
    unavailable_reasons: availabilityState === 'unavailable' ? [...unavailableReasons] : [],
    schedule_state: scheduleState,
    health_mode: liveNode?.health_mode ?? null,
    health_verdict: liveNode?.health_verdict ?? null,
    model_cooldowns: Array.isArray(liveNode?.model_cooldowns) ? liveNode.model_cooldowns : [],
    ...(effectiveValidationUrl ? { validation_url: effectiveValidationUrl } : {}),
    ...(effectiveAppealUrl ? { appeal_url: effectiveAppealUrl } : {}),
    ...(restricted
      ? {
          restriction_reason: restriction?.reason || [...restrictReasons][0] || null,
          restriction_label: restriction?.text || null,
          restriction_until: restrictionUntil,
        }
      : {}),
    schedule_level: Number.isSafeInteger(slotPref?.schedule_level) ? slotPref.schedule_level : 5,
    schedule_level_mode: slotPref?.schedule_level_mode === 'manual' ? 'manual' : 'auto',
    weight: Number.isSafeInteger(slotPref?.weight) ? slotPref.weight : DEFAULT_GEMINI_WEIGHT,
    telemetry_enabled: telemetryOverride,
    effective_telemetry_enabled: effectiveTelemetry,
    ...(sanitizedComputerProfile ? { computer_profile: sanitizedComputerProfile } : {}),
    ...(effectiveUnschedulable
      ? {
          unschedulable: effectiveUnschedulable,
          unschedulable_reason: slotPref?.unschedulable_reason ?? effectiveUnschedulable.reason ?? null,
          schedule_disabled_reason: slotPref?.unschedulable_reason ?? effectiveUnschedulable.reason ?? null,
          ...(disabledReasonText ? { disabled_reason: disabledReasonText } : {}),
          ...(lastErrorText ? { last_error: lastErrorText } : {}),
          ...(slotPref?.unschedulable_detail || effectiveUnschedulable.detail
            ? { unschedulable_detail: slotPref?.unschedulable_detail ?? effectiveUnschedulable.detail }
            : {}),
          ...(slotPref?.unschedulable_at || effectiveUnschedulable.at
            ? { unschedulable_at: slotPref?.unschedulable_at ?? effectiveUnschedulable.at }
            : {}),
        }
      : {}),
    auto_stop: summarizeAutoStop(slotPref?.auto_stop, nowMs),
    ...(restriction ? { restriction } : {}),
    ...(circuit ? { circuit } : {}),
    ...(value.oauth_imported === true && value.auth_method === 'oauth' ? { oauth_imported: true } : {}),
    kernel_version: text(value.kernel_version),
    runtime_ready: value.runtime_ready === true,
    ...(resolvedMaxConc != null ? { max_concurrency: resolvedMaxConc } : {}),
    ...(effectiveMaxConc != null ? { effective_max_concurrency: effectiveMaxConc } : {}),
    ...(Number.isSafeInteger(value.active_slots) && value.active_slots >= 0
      ? { active_slots: value.active_slots }
      : {}),
    ...(resolvedInflight != null ? { inflight: resolvedInflight } : {}),
    models: visibleModels,
    ...(visibleCallModels ? { call_models: visibleCallModels } : {}),
    ...(Object.keys(modelEfforts).length > 0 ? { model_efforts: modelEfforts } : {}),
    ...((value.models_discovered === true || (rawCallModelsList && rawCallModelsList.length > 0)) && {
      models_discovered: true,
    }),
    ...(Array.isArray(value.capabilities)
      ? {
          capabilities: items(value.capabilities, 32, (c) =>
            typeof c === 'string' && /^[a-z0-9_]{1,40}$/.test(c) ? c : null,
          ),
        }
      : {}),
    account: mergedAccountView,
    quota_status: quotaStatus,
    last_business_success: completionEvidence?.({ ...value, owner_user_id: normalizedOwner }, proxyUrl) || null,
    ...(Object.hasOwn(value, 'last_inference') && {
      last_inference: rawLastInferenceView,
    }),
    ...(value.crag_license ? { crag_license: cragLicenseView(value.crag_license) } : {}),
    ...(usage ? { usage } : {}),
    ...(resolvedLifetimeUsage != null || credentialLifecycle !== undefined
      ? { lifetime_usage: resolvedLifetimeUsage }
      : {}),
    ...(credentialLifecycle !== undefined ? { credential_lifecycle: credentialLifecycle } : {}),
    ...(credentialAggregate !== undefined ? { credential_aggregate: credentialAggregate } : {}),
    ...(credentialHistory !== undefined ? { credential_history: credentialHistory } : {}),
    created_at: text(value.created_at),
    updated_at: text(value.updated_at),
    billing_ready: billingReady === true,
  }
}

function isAllowedProxyHost(hostname) {
  if (typeof hostname !== 'string' || !hostname || hostname.length > 253) return false
  const family = isIP(hostname)
  if (family === 4) {
    return !/^(?:127\.|169\.254\.|22[4-9]\.|23[0-9]\.|0\.0\.0\.0$|255\.255\.255\.255$)/.test(hostname)
  }
  if (family === 6) return false
  const lower = hostname.toLowerCase()
  if (
    lower === 'localhost' ||
    lower.endsWith('.localhost') ||
    lower.endsWith('.localdomain') ||
    lower.endsWith('.') ||
    lower.includes('..')
  ) {
    return false
  }
  const labels = lower.split('.')
  if (/^\d+$/.test(labels[labels.length - 1])) return false
  return labels.every((label) => /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/.test(label))
}

function proxyRecordFor(proxyPool, proxyId, ownerUserId = null) {
  if (!validId(proxyId)) return null
  const targetOwner = normalizeOwnerId(ownerUserId)
  const scopedList = proxyPool?.snapshot({ ownerUserId: targetOwner || null })?.proxies || []
  let proxy = scopedList.find((entry) => entry.id === proxyId)
  if (!proxy && targetOwner) {
    // Tenant-owned Gemini environments may use either their own proxy or a platform proxy, never another tenant's proxy.
    const platformList = proxyPool?.snapshot({ ownerUserId: null })?.proxies || []
    proxy = platformList.find((entry) => entry.id === proxyId)
  }
  return proxy || null
}

function proxyEgressOptionsFor(proxyPool, proxyId, { ownerUserId = null } = {}) {
  if (!proxyPool || !validId(proxyId)) return null
  const targetOwner = normalizeOwnerId(ownerUserId)
  const proxy = proxyRecordFor(proxyPool, proxyId, targetOwner)
  if (!proxy) return null
  const pOwner = normalizeOwnerId(proxy.owner_user_id)
  const ownerAllowed = targetOwner ? !pOwner || pOwner === targetOwner : !pOwner
  if (!ownerAllowed) return null
  const withAuth = proxyPool.getProxyByIdWithAuth?.(proxyId) || null
  const opts = {}
  if (proxy?.domain_forward === true || withAuth?.domain_forward === true) {
    opts.domain_forward = true
  }
  const emptyTypes = proxyDnsEmptyTypes(withAuth?.dns_disable_svcb_https !== undefined ? withAuth : proxy)
  if (emptyTypes.length) {
    opts.dns_empty_types = emptyTypes
  }
  const dnsUpstream = configuredDnsUpstream()
  if (dnsUpstream) {
    opts.dns_upstream = dnsUpstream
  }
  // A DNS override is only usable together with domain_forward: the host refuses
  // to start the egress for an authorize when dns_empty_types/dns_upstream arrive
  // without it, which surfaces as gemini_authorization_unavailable. Every row with
  // dns_disable_svcb_https=true contributes dns_empty_types, so without this the
  // authorize can never start (create/warm accept the payload, only the egress
  // launch behind authorize fails). domain_forward is also the safer direction for
  // these proxies: it sends the hostname instead of an IP literal.
  if ((opts.dns_empty_types || opts.dns_upstream) && opts.domain_forward !== true) {
    opts.domain_forward = true
  }
  return Object.keys(opts).length ? opts : null
}

function proxyFor(proxyPool, proxyId, { allowUnhealthy = false, forBinding = false, ownerUserId = null } = {}) {
  if (!validId(proxyId)) throw hostError('gemini_proxy_unavailable', 409)
  const targetOwner = normalizeOwnerId(ownerUserId)
  const proxy = proxyRecordFor(proxyPool, proxyId, targetOwner)
  const pOwner = normalizeOwnerId(proxy?.owner_user_id)
  const ownerAllowed = targetOwner ? !pOwner || pOwner === targetOwner : !pOwner
  if (
    !proxy?.enabled ||
    // Pool policy keeps enabled rows on `fail` until consecutive_failures reaches
    // max_failures; Gemini scheduling should mirror that, not treat one timeout
    // as unavailable while the row is still admitted for inference.
    (!allowUnhealthy && proxy.status === 'dead') ||
    // New binds mirror allocateForVm: a probe `fail` row is not offered for selection.
    (forBinding && proxy.status === 'fail') ||
    !ownerAllowed ||
    proxy.blocked_reason
  ) {
    throw hostError('gemini_proxy_unavailable', 409)
  }
  try {
    const url = new URL(proxyPool.getProxyByIdWithAuth(proxyId)?.url)
    const isSocks = url.protocol === 'socks5:' || url.protocol === 'socks5h:'
    const isHttp = url.protocol === 'http:'
    const port = url.port || (isHttp ? '80' : '')
    if (
      (isSocks || isHttp) &&
      isAllowedProxyHost(url.hostname) &&
      port &&
      (!url.pathname || url.pathname === '/') &&
      !url.hash &&
      !url.search
    ) {
      if (isHttp) {
        const auth = url.username || url.password ? `${url.username}${url.password ? `:${url.password}` : ''}@` : ''
        return `http://${auth}${url.hostname}:${port}`
      }
      return url.href.replace(/^socks5:/, 'socks5h:')
    }
  } catch {
    throw hostError('gemini_proxy_unavailable', 409)
  }
  throw hostError('gemini_proxy_unavailable', 409)
}

// An unavailable bound proxy affects this row, not the host inventory.
// The inventory stamp digests every environment's proxy URL on each panel read; URLs rarely change.
const inventoryProxyDigests = new Map()
function inventoryProxyDigest(proxyUrl) {
  let digest = inventoryProxyDigests.get(proxyUrl)
  if (!digest) {
    digest = crypto.createHash('sha256').update(proxyUrl).digest('hex')
    if (inventoryProxyDigests.size >= 4096) inventoryProxyDigests.clear()
    inventoryProxyDigests.set(proxyUrl, digest)
  }
  return digest
}

function inventoryProxyUrl(proxyPool, proxyId, ownerUserId) {
  try {
    const pool = typeof proxyPool === 'function' ? proxyPool() : proxyPool
    return proxyFor(pool, proxyId, { ownerUserId })
  } catch (error) {
    if (error?.code !== 'gemini_proxy_unavailable') throw error
    return undefined
  }
}

function createInventoryProxyLookup(proxyPool) {
  const pool = typeof proxyPool === 'function' ? proxyPool() : proxyPool
  if (!pool) return null
  const byOwner = new Map()
  const urlCache = new Map()
  const indexForOwner = (ownerKey) => {
    let map = byOwner.get(ownerKey)
    if (!map) {
      map = new Map()
      const list = pool.snapshot?.({ ownerUserId: ownerKey || null })?.proxies || []
      for (const entry of list) {
        if (entry?.id) map.set(entry.id, entry)
      }
      byOwner.set(ownerKey, map)
    }
    return map
  }
  const urlOf = (proxyId, ownerUserId = null) => {
    if (!validId(proxyId)) return undefined
    const targetOwner = normalizeOwnerId(ownerUserId) || ''
    const cacheKey = `${targetOwner}\0${proxyId}`
    if (urlCache.has(cacheKey)) return urlCache.get(cacheKey)
    let proxy = indexForOwner(targetOwner).get(proxyId) || null
    if (!proxy && targetOwner) {
      proxy = indexForOwner('').get(proxyId) || null
    }
    const pOwner = normalizeOwnerId(proxy?.owner_user_id) || ''
    const ownerAllowed = targetOwner ? !pOwner || pOwner === targetOwner : !pOwner
    let resolvedUrl
    if (proxy?.enabled && proxy.status !== 'dead' && ownerAllowed && !proxy.blocked_reason) {
      try {
        const url = new URL(pool.getProxyByIdWithAuth?.(proxyId)?.url)
        const isSocks = url.protocol === 'socks5:' || url.protocol === 'socks5h:'
        const isHttp = url.protocol === 'http:'
        const port = url.port || (isHttp ? '80' : '')
        if (
          (isSocks || isHttp) &&
          isAllowedProxyHost(url.hostname) &&
          port &&
          (!url.pathname || url.pathname === '/') &&
          !url.hash &&
          !url.search
        ) {
          if (isHttp) {
            const auth = url.username || url.password ? `${url.username}${url.password ? `:${url.password}` : ''}@` : ''
            resolvedUrl = `http://${auth}${url.hostname}:${port}`
          } else {
            resolvedUrl = url.href.replace(/^socks5:/, 'socks5h:')
          }
        }
      } catch {}
    }
    urlCache.set(cacheKey, resolvedUrl)
    return resolvedUrl
  }
  return { urlOf }
}

async function readEnvironment(callHost, id) {
  return environmentView(await callHost('get', { id }), { id })
}

function boundProxy(proxyPool, environment, options) {
  const pool = proxyPool()
  const egressOptions = proxyEgressOptionsFor(pool, environment.proxy_id, options)
  return {
    proxy_id: environment.proxy_id,
    proxy_url: proxyFor(pool, environment.proxy_id, options),
    ...(egressOptions ? { egress_options: egressOptions } : {}),
  }
}

function normalizeExplicitIp(raw) {
  if (typeof raw !== 'string') return null
  const trimmed = raw.trim()
  if (!trimmed || trimmed.length > 64) return null
  const unwrapped = trimmed.startsWith('[') && trimmed.endsWith(']') ? trimmed.slice(1, -1) : trimmed
  return isIP(unwrapped) ? unwrapped : null
}

function normalizeExplicitGeo(raw) {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null
  return raw
}

function normalizeExplicitPlatform(raw) {
  if (typeof raw !== 'string') return null
  const cleaned = raw.trim().toLowerCase()
  if (cleaned === 'windows' || cleaned === 'win' || cleaned === 'win32') return 'windows'
  if (cleaned === 'linux') return 'linux'
  return null
}

function telemetryModeOf(override) {
  if (override === true) return 'enabled'
  if (override === false) return 'disabled'
  return 'inherit'
}

function formatOAuthAccountForHost(normalizedImport) {
  if (!normalizedImport || typeof normalizedImport !== 'object') return null
  return {
    ...(normalizedImport.refresh_token ? { refresh_token: normalizedImport.refresh_token } : {}),
    ...(normalizedImport.access_token ? { access_token: normalizedImport.access_token } : {}),
    ...(normalizedImport.expiry_timestamp != null ? { expiry_timestamp: normalizedImport.expiry_timestamp } : {}),
    ...(normalizedImport.auth_method ? { auth_method: normalizedImport.auth_method } : {}),
    ...(normalizedImport.wif_provider ? { wif_provider: normalizedImport.wif_provider } : {}),
    ...(normalizedImport.oauth_client_key ? { oauth_client_key: normalizedImport.oauth_client_key } : {}),
    ...(normalizedImport.oauth_client_id ? { oauth_client_id: normalizedImport.oauth_client_id } : {}),
    ...(typeof normalizedImport.is_gcp_tos === 'boolean' ? { is_gcp_tos: normalizedImport.is_gcp_tos } : {}),
    ...(typeof normalizedImport.tos_accepted === 'boolean' ? { tos_accepted: normalizedImport.tos_accepted } : {}),
    ...(normalizedImport.project_id ? { project_id: normalizedImport.project_id } : {}),
    ...(normalizedImport.principal_email ? { principal_email: normalizedImport.principal_email } : {}),
    ...(normalizedImport.firebase_id_token ? { firebase_id_token: normalizedImport.firebase_id_token } : {}),
  }
}

async function resolveProxyGeoAndIp(pool, proxyId, { ownerUserId = null, explicitIp = null, autoDetect = true } = {}) {
  const proxy = proxyRecordFor(pool, proxyId, ownerUserId)
  const rawAuthProxy = pool?.getProxyByIdWithAuth?.(proxyId) || null
  let geo = (proxy && typeof proxy.geo === 'object' ? proxy.geo : null) || proxyGeoOf(proxy) || proxyGeoOf(rawAuthProxy)
  if (
    autoDetect &&
    (!geo || !geo.ip || (!geo.timezone && !geo.country && !geo.country_code) || geo.error) &&
    typeof pool?.detectGeo === 'function'
  ) {
    try {
      const detected = await pool.detectGeo(proxyId)
      if (detected?.geo && typeof detected.geo === 'object') {
        geo = detected.geo
      }
    } catch {
      // Best-effort auto detection; fall back cleanly to 3-region US defaults downstream.
    }
  }
  const usableGeo = geo && !geo.error ? geo : null
  const egressIp = normalizeExplicitIp(explicitIp) || normalizeExplicitIp(usableGeo?.ip) || null
  return { proxyGeo: usableGeo, egressIp }
}

function hostStreamRequest(
  socketPath,
  operation,
  payload = {},
  { signal, timeoutMs = 300_000, connectRetryDelaysMs } = {},
) {
  if (process.platform !== 'linux' || process.arch !== 'x64') throw hostError('gemini_host_unsupported_platform')
  if (!path.isAbsolute(socketPath || '')) throw hostError('gemini_host_invalid_socket')
  const body = JSON.stringify(payload ?? {})
  const deadline = AbortSignal.timeout(timeoutMs)
  const reqSignal = signal ? AbortSignal.any([signal, deadline]) : deadline
  return withHostConnectRetry(
    () =>
      new Promise((resolve, reject) => {
        let settled = false
        const request = http.request(
          {
            socketPath,
            method: 'POST',
            path: `/${operation}`,
            headers: { 'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(body) },
            signal: reqSignal,
          },
          (res) => {
            if (settled) return
            settled = true
            resolve(res)
          },
        )
        request.on('error', (error) => {
          if (settled) return
          settled = true
          if (signal?.aborted) return reject(error)
          if (deadline.aborted) return reject(hostError('gemini_inference_timeout', 504))
          reject(
            hostError(
              SOCKET_ERRORS.get(error.code) || FAILURE,
              503,
              TRANSIENT_HOST_CONNECT_CODES.has(error?.code) ? { rawSocketCode: error.code } : null,
            ),
          )
        })
        request.end(body)
      }),
    { signal: signal ?? null, deadline, retryDelaysMs: connectRetryDelaysMs },
  )
}

export const callGeminiHost = (operation, payload = {}, options) =>
  hostRequest(process.env.KIN_GEMINI_HOST_SOCKET ?? '/run/vm2api-gemini/control.sock', operation, payload, options)

export const callGeminiHostStream = (operation, payload = {}, options) =>
  hostStreamRequest(
    process.env.KIN_GEMINI_HOST_SOCKET ?? '/run/vm2api-gemini/control.sock',
    operation,
    payload,
    options,
  )

/**
 * Proactively warm resident CRAGGemini kernels (`craggemini` + `agy` min_warm_slots=1)
 * for all authorized, licensed OAuth environments so inference starts hot and recovers
 * automatically after control-plane or gemini-host restarts.
 */
export async function warmGeminiEnvironments({
  callHost = callGeminiHost,
  proxyPool,
  geminiOwnersRepo = null,
  environmentIds = null,
} = {}) {
  const report = { warmed: 0, warming: 0, skipped: 0 }
  let view
  try {
    view = await callHost('list', {})
  } catch {
    return report
  }
  if (!Array.isArray(view?.environments) || view.payload_state !== 'installed' || view.oauth_runtime_issue) {
    return report
  }
  const cragMode = view.payload_mode === 'crag_subscription'
  const filter = Array.isArray(environmentIds) && environmentIds.length ? new Set(environmentIds) : null
  const pool = typeof proxyPool === 'function' ? proxyPool() : proxyPool
  if (!pool) return report
  for (const env of view.environments) {
    if (
      !env ||
      typeof env.id !== 'string' ||
      !ID.test(env.id) ||
      (filter && !filter.has(env.id)) ||
      env.auth_method === 'api_key' ||
      env.oauth_imported === true ||
      env.auth_state !== 'authorized' ||
      (cragMode && env.crag_license?.valid !== true)
    ) {
      report.skipped += 1
      continue
    }
    const hasBlockingEligibility = Boolean(
      env.account?.eligibility && ACCOUNT_ELIGIBILITIES.has(env.account.eligibility),
    )
    if (env.runtime_ready === true && env.models_discovered === true && !hasBlockingEligibility) {
      report.warmed += 1
      continue
    }
    const ownerUserId = geminiOwnersRepo?.getOwner ? normalizeOwnerId(geminiOwnersRepo.getOwner(env.id)) : null
    let proxyUrl
    try {
      proxyUrl = proxyFor(pool, env.proxy_id, { ownerUserId })
    } catch {
      report.skipped += 1
      continue
    }
    const proxySha256 = crypto.createHash('sha256').update(proxyUrl).digest('hex')
    const egressOptions = proxyEgressOptionsFor(pool, env.proxy_id, { ownerUserId })
    try {
      const res = await callHost('warm', {
        id: env.id,
        proxy_id: env.proxy_id,
        proxy_url: proxyUrl,
        proxy_sha256: proxySha256,
        ...(egressOptions ? { egress_options: egressOptions } : {}),
      })
      if (res?.runtime_ready === true || res?.warmed === true) report.warmed += 1
      else if (res?.warming === true) report.warming += 1
      else report.skipped += 1
    } catch {
      report.skipped += 1
    }
  }
  return report
}

const AUTO_RECOVERABLE_UNSCHEDULABLE_REASONS = new Set([
  'reauth_required',
  'oauth_client_mismatch',
  'verification_required',
  'location_unsupported',
  'ineligible',
  'quota_exhausted_paused',
])

const CONFIRMED_BAN_UNSCHEDULABLE_REASONS = new Set(['account_suspended', 'account_tos_disabled', 'permanent_ban'])

// Only confirmed upstream account-level blocks mark an account unschedulable from metadata
// checks; `location_unsupported` can be proxy/metadata noise and requires actual inference proof.
const BLOCKING_CHECK_ELIGIBILITIES = new Set(['verification_required', 'ineligible'])

// Only a full /refresh can confirm an active tier. The host can retain an old
// 'ok' snapshot on transient failures (checked_at advances, data_at does not).
function confirmedGeminiEligibility(env, checkStartedAtMs) {
  const account = env?.account
  if (!account || env.auth_state !== 'authorized') return null
  const checkedAt = Date.parse(account.checked_at)
  if (
    !Number.isFinite(checkStartedAtMs) ||
    !Number.isFinite(checkedAt) ||
    checkedAt < Math.floor(checkStartedAtMs / 1000) * 1000 ||
    (account.data_at != null && Date.parse(account.data_at) !== checkedAt) ||
    env.auth_method !== 'oauth' ||
    env.oauth_imported ||
    env.token_refresh_failed ||
    account.state !== 'ok' ||
    typeof account.plan_id !== 'string' ||
    !account.plan_id.trim() ||
    account.tos_accepted !== true ||
    account.eligibility ||
    account.ineligible ||
    account.error_code ||
    account.error_message ||
    account.upstream_reason ||
    account.reason ||
    account.validation_url ||
    account.appeal_url ||
    (account.http_status != null && account.http_status !== 200)
  ) {
    return null
  }
  // Do not supersede a fault reported while this refresh was in flight.
  return { eligibility: 'eligible', observed_at_ms: Math.min(checkStartedAtMs, checkedAt) }
}

// A worker may have been retired while the account was quarantined. Only
// resolve a target for the metadata-only finding returned by the scheduler;
// ordinary successful refreshes must not start workers or send any prompts.
const eligibilityChecks = new Set()

function matchesRecoveryTarget(target, health, id, proxyId, proxyDigest) {
  if (health.status !== 200 || health.ready !== true || health.ok === false || health.needs_recovery) return false
  if (target.account_id == null) {
    return (
      target.kind === 'session' &&
      target.message_path === '/internal/v1/messages' &&
      !health.pool?.enabled &&
      Number.isInteger(health.native_pid) &&
      health.native_pid > 0
    )
  }
  const pool = health.pool
  if (
    target.account_id !== id ||
    target.message_path !== `/internal/v1/accounts/${id}/messages` ||
    pool?.ready !== true ||
    pool.enabled !== true ||
    !Array.isArray(pool.accounts)
  )
    return false
  const account = pool.accounts.find((a) => a?.account_id === id)
  return Boolean(
    account &&
      (account.env_id == null || account.env_id === id) &&
      account.enabled === true &&
      account.ready === true &&
      (account.proxy_id == null || account.proxy_id === proxyId) &&
      (account.proxy_sha256 == null || account.proxy_sha256 === proxyDigest) &&
      !account.cooldowns?.auth_permanent_error &&
      !account.cooldowns?.validation_required &&
      !account.cooldowns?.quarantined,
  )
}

// A successful turn/validation closes the previous incident. Match the Rust
// reducer: mixed evidence in the *current* incident must not trigger a warmup.
function metadataIneligibilitySinceClear(evidence) {
  if (!Array.isArray(evidence)) return null
  const last = evidence.at(-1)
  if (last?.code !== 'account_ineligible' || !Number.isSafeInteger(last.observed_at_ms)) return null
  for (let i = evidence.length - 1; i >= 0; i--) {
    const event = evidence[i]
    if (['inference_succeeded', 'credential_validated', 'credential_replaced'].includes(event?.code)) break
    if (event?.source !== 'kernel_health' || event.code !== last.code) return null
  }
  return last
}

async function recoverGeminiEligibility(env, check, observation, runtime, slotPrefs) {
  const { id, proxyId, proxyUrl, egressOptions, callHost, checkStartedAtMs, pool, ownerUserId } = check
  const proof = confirmedGeminiEligibility(env, checkStartedAtMs)
  if (!proof || !env.inference_binding || !Array.isArray(env.models)) return false
  const model = env.models.find(
    (m) => modelName(m) && !isBlockedUpstreamGeminiModel(m) && !m.includes('image') && !m.includes('nano-banana'),
  )
  if (!model) return false
  const report = await observation
  const verdict = report?.verdict
  const fault = verdict?.findings?.find((f) => f.axis === 'credential')
  const last = metadataIneligibilitySinceClear(fault?.evidence)
  if (
    report?.ok !== true ||
    report.mode !== 'enforce' ||
    report.breaker_tripped ||
    !verdict?.quarantined ||
    verdict.operator_pause ||
    verdict.credential?.action !== 'check_eligibility' ||
    fault?.code !== 'account_ineligible' ||
    !last ||
    last.observed_at_ms >= proof.observed_at_ms ||
    eligibilityChecks.has(id)
  )
    return false

  const stillBound = (current) => {
    const pref = slotPrefs?.resolved?.(id)
    return (
      current?.id === id &&
      current.proxy_id === proxyId &&
      current.inference_binding === env.inference_binding &&
      current.account?.checked_at === env.account.checked_at &&
      confirmedGeminiEligibility(current, checkStartedAtMs) &&
      !current.active_slots &&
      current.crag_license?.valid !== false &&
      pref?.schedulable !== false &&
      !pref?.unschedulable &&
      proxyFor(pool, proxyId, { ownerUserId }) === proxyUrl
    )
  }
  eligibilityChecks.add(id)
  try {
    const signal = AbortSignal.timeout(5000)
    const proxyDigest = inventoryProxyDigest(proxyUrl)
    const payload = {
      id,
      proxy_id: proxyId,
      proxy_url: proxyUrl,
      proxy_sha256: proxyDigest,
      model,
      ...(egressOptions ? { egress_options: egressOptions } : {}),
    }
    // /infer-target can return warming before publishing the socket. Never
    // repeatedly start a cold worker: wait for the host to see it first.
    let current = env
    for (const wait of [0, 150, 400, 900]) {
      if (wait) {
        await delay(wait, undefined, { signal })
        current = await callHost('get', { id }, { signal })
      }
      if (!stillBound(current)) return false
      if (wait && current.runtime_ready !== true) continue
      const target = await callHost('infer-target', payload, { signal })
      if (!target?.direct && target?.reason === 'warming') continue
      if (target?.direct !== true || (target.account_id != null && target.account_id !== id)) return false
      const health = await readGeminiNativeHealth({
        socketPath: target.socket_path,
        internalToken: target.token,
        signal,
      })
      if (!matchesRecoveryTarget(target, health, id, proxyId, proxyDigest)) return false
      const latest = await callHost('get', { id }, { signal })
      if (signal.aborted || latest?.runtime_ready !== true || !stillBound(latest)) return false
      const result = await runtime.observeCredentialHealth({
        node_key: formatNodeKey('gemini_env', id),
        source: 'kernel_health',
        http_status: 200,
        ...proof,
        raw_json: { runtime_ready: true },
      })
      return result?.accepted > 0
    }
    return false
  } finally {
    eligibilityChecks.delete(id)
  }
}

function confirmedGeminiCheckBanReason(account) {
  if (!account || typeof account !== 'object') return null
  const errCode = String(account.error_code || '')
    .trim()
    .toLowerCase()
  const upstreamReason = String(account.upstream_reason || account.reason || '')
    .trim()
    .toUpperCase()
  const errMsg = String(account.error_message || '').trim()
  if (
    errCode === 'gemini_account_suspended' ||
    errCode === 'account_suspended' ||
    upstreamReason === 'ACCOUNT_SUSPENDED'
  ) {
    return 'account_suspended'
  }
  if (errCode === 'account_tos_disabled' || errCode === 'tos_violation' || upstreamReason === 'TOS_VIOLATION') {
    return 'account_tos_disabled'
  }
  const syntheticFailure = {
    code: errCode || (account.eligibility === 'ineligible' ? 'gemini_account_ineligible' : ''),
    upstreamReason,
    message: errMsg,
  }
  if (isConfirmedPermanentBan403(syntheticFailure, syntheticFailure.code)) {
    return /suspend/i.test(`${errCode} ${upstreamReason} ${errMsg}`) ? 'account_suspended' : 'account_tos_disabled'
  }
  return null
}

/**
 * Sync persisted four-state `unschedulable` and quota cooldowns from a refreshed Gemini
 * environment snapshot (used by both periodic status checks and manual operator refresh).
 */
export function reconcileGeminiAccountCheck(
  envId,
  refreshed,
  {
    slotPrefs = null,
    geminiScheduler = null,
    slotRegistry = null,
    lifecycleTracker = null,
    deadSlotReaper = null,
    getRoutingConfig = null,
    schedulerRuntime = null,
    getSchedulerRuntime = null,
    ownerUserId = null,
    manual = false,
    fullCheck = null,
  } = {},
) {
  let recovery
  const healthRt = (typeof getSchedulerRuntime === 'function' ? getSchedulerRuntime() : schedulerRuntime) || null
  if (!envId || !refreshed || typeof refreshed !== 'object') return { changed: false }
  const account = refreshed.account && typeof refreshed.account === 'object' ? refreshed.account : null
  const authState = refreshed.auth_state
  const eligibility = account?.eligibility || null
  const prevUnsched = slotPrefs?.resolved?.(envId)?.unschedulable ?? null
  let changed = false

  const discoveredEmail = geminiEmailOf(refreshed)
  const slotId = canonicalSlotId(envId, 'gemini')
  const prefSnapshot = slotPrefs?.get?.(envId) || null
  const slotCode = prefSnapshot?.slot_code || slotRegistry?.resolveSlotIdentity?.(envId)?.slot_code || null
  const resolvedOwner = normalizeOwnerId(ownerUserId)

  const armAutoStop = (reason, detail) => {
    try {
      if (deadSlotReaper?.scheduleGeminiAutoStop) {
        deadSlotReaper.scheduleGeminiAutoStop({
          envId,
          reason,
          detail,
          authState,
          actor: 'system',
          email: discoveredEmail,
          ownerUserId: resolvedOwner,
          slotCode,
        })
        return
      }
      if (!slotPrefs || String(authState || '').toLowerCase() === 'disabled') return
      const rawRouting = typeof getRoutingConfig === 'function' ? getRoutingConfig() : getRoutingConfig
      const reapCfg = normalizeDeadSlotReapConfig(rawRouting?.dead_slot_reap)
      if (!reapCfg.enabled) return
      const prefNow = slotPrefs.get(envId)
      const existingStop = sanitizeAutoStop(prefNow?.auto_stop)
      const nextStop = applyAutoStopPending(existingStop, {
        reason,
        detail,
        delaySec: reapCfg.delay_sec,
        unschedulableAt: prefNow?.unschedulable?.at || null,
      })
      const unchanged =
        nextStop.state !== 'pending' ||
        (existingStop?.state === 'pending' &&
          existingStop.detected_at === nextStop.detected_at &&
          existingStop.due_at === nextStop.due_at)
      if (unchanged) return
      if (typeof slotPrefs.setAutoStop === 'function') slotPrefs.setAutoStop(envId, nextStop)
      else slotPrefs.patch(envId, { auto_stop: nextStop })
      lifecycleTracker?.recordEvent?.({
        slotId,
        provider: 'gemini',
        slotCode,
        email: discoveredEmail,
        ownerUserId: resolvedOwner,
        eventType: 'auto_close_scheduled',
        reason,
        detail,
        actor: 'system',
        meta: {
          detected_at: nextStop.detected_at,
          due_at: nextStop.due_at,
          delay_sec: nextStop.delay_sec,
        },
        idempotencyKey: `auto_close_scheduled:${slotId}:${nextStop.detected_at}:${reason}`,
      })
    } catch {}
  }

  const cancelPendingAutoStop = (reason, actor = 'system') => {
    try {
      const existingStop = sanitizeAutoStop(slotPrefs?.get?.(envId)?.auto_stop)
      if (existingStop?.state !== 'pending') return
      if (deadSlotReaper?.cancelGeminiAutoStop) {
        deadSlotReaper.cancelGeminiAutoStop({
          envId,
          actor,
          reason,
          email: discoveredEmail,
          ownerUserId: resolvedOwner,
          slotCode,
          clear: true,
        })
        return
      }
      if (typeof slotPrefs?.clearAutoStop === 'function') slotPrefs.clearAutoStop(envId)
      else slotPrefs?.patch?.(envId, { auto_stop: null })
      lifecycleTracker?.recordEvent?.({
        slotId,
        provider: 'gemini',
        slotCode,
        email: discoveredEmail,
        ownerUserId: resolvedOwner,
        eventType: 'auto_close_cancelled',
        reason,
        detail: existingStop.reason,
        actor,
        meta: {
          death_reason: existingStop.reason,
          detected_at: existingStop.detected_at,
          previous_due_at: existingStop.due_at,
        },
        idempotencyKey: `auto_close_cancelled:${slotId}:${existingStop.detected_at}:${reason}`,
      })
    } catch {}
  }

  if (discoveredEmail) {
    try {
      slotRegistry?.syncSlotMetadata?.({ rawId: envId, provider: 'gemini', email: discoveredEmail })
    } catch {}
    try {
      const active = lifecycleTracker?.getSlotLifecycleSummary?.(slotId)
      if (active && (!active.email || active.email !== discoveredEmail)) {
        lifecycleTracker?.onCredentialLoaded?.({
          slotId,
          rawId: envId,
          provider: 'gemini',
          credentialKey: active.credential_key,
          authMethod: active.auth_method,
          externalAccountId: account?.project_id || null,
          email: discoveredEmail,
          ownerUserId: resolvedOwner,
        })
      }
    } catch {}
  }

  const blockingErr = geminiAccountBlockingErrorReason(account)
  if (authState === 'reauth_required' || account?.state === 'reauth_required') {
    const endDetail = account?.error_message || account?.error_code || 'Google OAuth 凭证已失效，需重新授权'
    if (slotPrefs?.markUnschedulable) {
      slotPrefs.markUnschedulable(envId, 'reauth_required', endDetail, {
        error_code: account?.error_code || 'gemini_oauth_required',
        upstream_status: account?.http_status ?? 401,
      })
      changed = true
    }
    try {
      lifecycleTracker?.onCredentialEnded?.({
        slotId,
        provider: 'gemini',
        status: 'revoked',
        reason: 'reauth_required',
        endDetail,
        actor: 'system',
      })
    } catch {}
    armAutoStop('reauth_required', endDetail)
    void healthRt
      ?.observeCredentialHealth?.({
        node_key: formatNodeKey('gemini_env', envId),
        source: 'kernel_health',
        http_status: Number.isSafeInteger(account?.http_status) ? account.http_status : 401,
        error_code: account?.error_code || 'reauth_required',
        grant_dead: true,
      })
      .catch(() => {})
  } else if (blockingErr === 'oauth_client_mismatch') {
    const endDetail =
      account?.error_message || account?.error_code || 'OAuth 客户端凭证与刷新令牌不匹配，请重新授权或校准客户端'
    if (slotPrefs?.markUnschedulable) {
      slotPrefs.markUnschedulable(envId, 'oauth_client_mismatch', endDetail, {
        error_code: account?.error_code || 'gemini_oauth_client_mismatch',
        upstream_status: Number.isSafeInteger(account?.http_status) ? account.http_status : 503,
      })
      changed = true
    }
    if (geminiScheduler?.syncAccountQuotaState && account) {
      geminiScheduler.syncAccountQuotaState(envId, account)
    }
    try {
      lifecycleTracker?.onCredentialStateChange?.({
        slotId,
        provider: 'gemini',
        isHealthy: false,
        state: 'oauth_client_mismatch',
        reason: 'oauth_client_mismatch',
        detail: endDetail,
      })
    } catch {}
    void healthRt
      ?.observeCredentialHealth?.({
        node_key: formatNodeKey('gemini_env', envId),
        source: 'kernel_health',
        http_status: Number.isSafeInteger(account?.http_status) ? account.http_status : 503,
        error_code: account?.error_code || 'gemini_oauth_client_mismatch',
        grant_dead: true,
      })
      .catch(() => {})
  } else if (blockingErr === 'reauth_required') {
    if (geminiScheduler?.syncAccountQuotaState && account) {
      geminiScheduler.syncAccountQuotaState(envId, account)
      changed = true
    }
  } else if (eligibility && BLOCKING_CHECK_ELIGIBILITIES.has(eligibility)) {
    const confirmedBan = eligibility === 'ineligible' ? confirmedGeminiCheckBanReason(account) : null
    if (confirmedBan) {
      const endDetail = account?.error_message || account?.error_code || confirmedBan
      const appealUrl = safeGoogleAppealUrl(account?.appeal_url || account?.validation_url)
      const upstreamReason =
        normalizeUpstreamReason(account?.upstream_reason || account?.reason) ||
        (confirmedBan === 'account_tos_disabled' ? 'TOS_VIOLATION' : 'ACCOUNT_SUSPENDED')
      if (slotPrefs?.markUnschedulable) {
        slotPrefs.markUnschedulable(envId, confirmedBan, endDetail, {
          error_code: account?.error_code || confirmedBan,
          upstream_reason: upstreamReason,
          ...(appealUrl ? { appeal_url: appealUrl } : {}),
          ...(Number.isSafeInteger(account?.http_status) ? { upstream_status: account.http_status } : {}),
        })
        changed = true
      }
      if (geminiScheduler?.syncAccountQuotaState && account) {
        geminiScheduler.syncAccountQuotaState(envId, account)
      }
      try {
        lifecycleTracker?.onCredentialEnded?.({
          slotId,
          provider: 'gemini',
          status: 'banned',
          reason: confirmedBan,
          endDetail,
          actor: 'system',
        })
      } catch {}
      armAutoStop(confirmedBan, endDetail)
      void healthRt
        ?.observeCredentialHealth?.({
          node_key: formatNodeKey('gemini_env', envId),
          source: 'kernel_health',
          http_status: Number.isSafeInteger(account?.http_status) ? account.http_status : 403,
          error_code: account?.error_code || confirmedBan,
          upstream_reason: upstreamReason,
        })
        .catch(() => {})
    } else {
      const validationUrl = safeGoogleValidationUrl(account?.validation_url)
      const upstreamReason =
        normalizeUpstreamReason(account?.upstream_reason || account?.reason) ||
        (eligibility === 'verification_required' ? 'VALIDATION_REQUIRED' : null)
      if (slotPrefs?.markUnschedulable) {
        slotPrefs.markUnschedulable(envId, eligibility, account?.error_message || '', {
          ...(account?.error_code ? { error_code: account.error_code } : {}),
          ...(upstreamReason ? { upstream_reason: upstreamReason } : {}),
          ...(validationUrl ? { validation_url: validationUrl } : {}),
          ...(Number.isSafeInteger(account?.http_status) ? { upstream_status: account.http_status } : {}),
        })
        changed = true
      }
      if (geminiScheduler?.syncAccountQuotaState && account) {
        geminiScheduler.syncAccountQuotaState(envId, account)
      }
      try {
        lifecycleTracker?.onCredentialStateChange?.({
          slotId,
          provider: 'gemini',
          isHealthy: false,
          state: eligibility,
          reason: eligibility,
          detail: account?.error_message || account?.error_code || upstreamReason || eligibility,
        })
      } catch {}
      void healthRt
        ?.observeCredentialHealth?.({
          node_key: formatNodeKey('gemini_env', envId),
          source: 'kernel_health',
          http_status: Number.isSafeInteger(account?.http_status) ? account.http_status : 403,
          error_code: account?.error_code || eligibility,
          ...(upstreamReason ? { upstream_reason: upstreamReason } : {}),
        })
        .catch(() => {})
    }
  } else if (authState === 'authorized' && (account?.state === 'ok' || account?.state === 'partial')) {
    const cancelReason = manual ? 'manual_refresh_recovered' : 'refresh_recovered'
    const cancelActor = manual ? 'operator' : 'system'
    const canAutoClearUnsched = Boolean(
      prevUnsched && (manual || AUTO_RECOVERABLE_UNSCHEDULABLE_REASONS.has(prevUnsched.reason)),
    )
    const blockedByNonRecoverableUnsched = Boolean(prevUnsched && !canAutoClearUnsched)
    if (canAutoClearUnsched && slotPrefs?.clearUnschedulable) {
      cancelPendingAutoStop(cancelReason, cancelActor)
      slotPrefs.clearUnschedulable(envId)
      changed = true
    } else if (!prevUnsched) {
      cancelPendingAutoStop(cancelReason, cancelActor)
    }
    if (!blockedByNonRecoverableUnsched) {
      const resolvedPref = slotPrefs ? slotPrefs.resolved(envId) : null
      const isSched = resolvedPref ? resolvedPref.schedulable !== false && !resolvedPref.unschedulable : true
      if (isSched && geminiScheduler?.syncAccountQuotaState && account) {
        const rep = geminiScheduler.syncAccountQuotaState(envId, account)
        if ((rep?.clearedModels || 0) > 0 || (rep?.clearedGroups || 0) > 0) changed = true
      }
      try {
        if (
          isSched &&
          lifecycleTracker &&
          !lifecycleTracker.getSlotLifecycleSummary?.(slotId) &&
          typeof lifecycleTracker.onCredentialLoaded === 'function'
        ) {
          lifecycleTracker.onCredentialLoaded({
            slotId,
            rawId: envId,
            provider: 'gemini',
            credentialKey: geminiCredentialKeyOf(refreshed, { fallbackEmail: discoveredEmail }),
            authMethod: refreshed.auth_method || 'oauth',
            externalAccountId: account?.project_id || null,
            email: discoveredEmail,
            ownerUserId: resolvedOwner,
            slotCode,
            loadSource: cancelReason,
            actor: cancelActor,
          })
        }
        lifecycleTracker?.onCredentialStateChange?.({
          slotId,
          provider: 'gemini',
          isHealthy: isSched,
          state: isSched ? 'authorized' : 'disabled',
        })
      } catch {}
      const observation = healthRt
        ?.observeCredentialHealth?.({
          node_key: formatNodeKey('gemini_env', envId),
          source: 'kernel_health',
          http_status: 200,
        })
        .catch(() => null)
      if (isSched && observation && fullCheck) {
        recovery = recoverGeminiEligibility(refreshed, fullCheck, observation, healthRt, slotPrefs).catch(() => false)
      }
    }
  }
  if (changed) geminiScheduler?.invalidateCatalogCache?.()
  return recovery ? { changed, recovery } : { changed }
}

/**
 * Periodic Gemini account status & quota checker (modeled after Codex periodic probe +
 * Antigravity2API Pool.Replenish). Scans authorized / reauth / error environments whose
 * `account.checked_at` exceeds `gemini.pool.account_check_interval_secs`.
 */
export const GEMINI_TOKEN_REFRESH_SKEW_SECS = 60

export async function checkGeminiAccounts({
  callHost = callGeminiHost,
  proxyPool,
  slotPrefs = null,
  geminiScheduler = null,
  geminiOwnersRepo = null,
  slotRegistry = null,
  lifecycleTracker = null,
  deadSlotReaper = null,
  getRoutingConfig = null,
  syncSchedulerConfig = null,
  getSchedulerRuntime = null,
  tokenRefreshSkewSecs = GEMINI_TOKEN_REFRESH_SKEW_SECS,
  tokenRefreshStaggerMs = 250,
  now = () => Date.now(),
  force = false,
} = {}) {
  const report = { checked: 0, ok: 0, errors: 0, skipped: 0, token_refreshed: 0, token_refresh_errors: 0 }
  const routing = typeof getRoutingConfig === 'function' ? getRoutingConfig()?.gemini : null
  const intervalSecs =
    routing?.pool && Number.isInteger(routing.pool.account_check_interval_secs)
      ? routing.pool.account_check_interval_secs
      : 300
  if (!force && intervalSecs === 0) return report
  const intervalMs = Math.max(60, intervalSecs) * 1000
  const skewSecs =
    Number.isFinite(tokenRefreshSkewSecs) && tokenRefreshSkewSecs >= 0
      ? Math.floor(tokenRefreshSkewSecs)
      : GEMINI_TOKEN_REFRESH_SKEW_SECS
  const skewMs = skewSecs * 1000
  let view
  try {
    view = await callHost('list', {})
  } catch {
    return report
  }
  if (!Array.isArray(view?.environments) || view.payload_state !== 'installed') return report
  const envsWithSlotPrefs = mergeGeminiSlotPrefsIntoEnvs(view.environments, slotPrefs)
  try {
    slotRegistry?.backfillSlots?.({ geminiEnvs: envsWithSlotPrefs })
    syncGeminiSlotPrefsFromRegistry(envsWithSlotPrefs, slotRegistry, slotPrefs)
  } catch {}
  try {
    lifecycleTracker?.backfillExistingSlots?.({ geminiEnvs: envsWithSlotPrefs })
  } catch {}
  const pool = typeof proxyPool === 'function' ? proxyPool() : proxyPool
  if (!pool) return report
  const ts = now()
  let anyChanged = false
  let tokenRefreshAttempted = 0
  for (const env of view.environments) {
    if (
      !env ||
      typeof env.id !== 'string' ||
      !ID.test(env.id) ||
      !['authorized', 'reauth_required'].includes(env.auth_state)
    ) {
      report.skipped += 1
      continue
    }
    const checkedAtMs = env.account?.checked_at ? Date.parse(env.account.checked_at) : NaN
    const needsFullCheck = force || !Number.isFinite(checkedAtMs) || ts - checkedAtMs >= intervalMs
    const ownerUserId = geminiOwnersRepo?.getOwner ? normalizeOwnerId(geminiOwnersRepo.getOwner(env.id)) : null

    if (!needsFullCheck) {
      const cred = env.credential_state && typeof env.credential_state === 'object' ? env.credential_state : null
      const pref = slotPrefs?.resolved?.(env.id)
      const isManuallyBlocked = Boolean(pref && (pref.schedulable === false || pref.unschedulable))
      const expiryKnown = Number.isFinite(cred?.expires_at)
      const withinRefreshWindow = expiryKnown
        ? cred.expires_at <= ts + skewMs
        : ['refresh_window', 'expired_refreshable', 'refreshable'].includes(cred?.state)
      const needsProactiveTokenRefresh =
        !isManuallyBlocked &&
        env.auth_state === 'authorized' &&
        (env.auth_method || 'oauth') === 'oauth' &&
        env.oauth_imported !== true &&
        cred?.has_refresh === true &&
        withinRefreshWindow
      if (!needsProactiveTokenRefresh) {
        report.skipped += 1
        continue
      }
      let proxyUrl
      try {
        proxyUrl = proxyFor(pool, env.proxy_id, { ownerUserId })
      } catch {
        report.skipped += 1
        continue
      }
      if (tokenRefreshAttempted > 0 && tokenRefreshStaggerMs > 0) {
        await new Promise((resolve) => setTimeout(resolve, tokenRefreshStaggerMs))
      }
      tokenRefreshAttempted += 1
      try {
        const egressOptions = proxyEgressOptionsFor(pool, env.proxy_id, { ownerUserId })
        const res = await callHost('token-refresh', {
          id: env.id,
          proxy_id: env.proxy_id,
          proxy_url: proxyUrl,
          periodic: true,
          skew_seconds: skewSecs,
          ...(egressOptions ? { egress_options: egressOptions } : {}),
        })
        const okRefresh = res?.ok === true
        if (okRefresh && res?.refreshed === true) {
          try {
            lifecycleTracker?.onCredentialRefresh?.({
              slotId: canonicalSlotId(env.id, 'gemini'),
              provider: 'gemini',
              ok: true,
            })
          } catch {}
          report.token_refreshed += 1
        } else if (!okRefresh && res?.skipped !== true) {
          try {
            lifecycleTracker?.onCredentialRefresh?.({
              slotId: canonicalSlotId(env.id, 'gemini'),
              provider: 'gemini',
              ok: false,
            })
          } catch {}
          if (res?.state === 'reauth_required') {
            const snapshot =
              res.environment && typeof res.environment === 'object'
                ? res.environment
                : {
                    ...env,
                    auth_state: 'reauth_required',
                    account: {
                      ...(env.account || {}),
                      state: 'reauth_required',
                      ...(res.error_code ? { error_code: res.error_code } : {}),
                      ...(res.error_message ? { error_message: res.error_message } : {}),
                      ...(Number.isSafeInteger(res.http_status) ? { http_status: res.http_status } : {}),
                    },
                  }
            const { changed } = reconcileGeminiAccountCheck(env.id, snapshot, {
              slotPrefs,
              geminiScheduler,
              slotRegistry,
              lifecycleTracker,
              deadSlotReaper,
              getRoutingConfig,
              getSchedulerRuntime,
              ownerUserId,
              manual: false,
            })
            if (changed) anyChanged = true
          }
          report.token_refresh_errors += 1
        }
      } catch {
        try {
          lifecycleTracker?.onCredentialRefresh?.({
            slotId: canonicalSlotId(env.id, 'gemini'),
            provider: 'gemini',
            ok: false,
          })
        } catch {}
        report.token_refresh_errors += 1
      }
      continue
    }

    let proxyUrl
    try {
      proxyUrl = proxyFor(pool, env.proxy_id, { ownerUserId })
    } catch {
      report.skipped += 1
      continue
    }
    try {
      const egressOptions = proxyEgressOptionsFor(pool, env.proxy_id, { ownerUserId })
      const checkStartedAtMs = now()
      const refreshed = await callHost('refresh', {
        id: env.id,
        proxy_id: env.proxy_id,
        proxy_url: proxyUrl,
        periodic: true,
        ...(egressOptions ? { egress_options: egressOptions } : {}),
      })
      report.checked += 1
      const { changed, recovery } = reconcileGeminiAccountCheck(env.id, refreshed, {
        fullCheck: {
          id: env.id,
          proxyId: env.proxy_id,
          proxyUrl,
          egressOptions,
          callHost,
          checkStartedAtMs,
          pool,
          ownerUserId,
        },
        slotPrefs,
        geminiScheduler,
        slotRegistry,
        lifecycleTracker,
        deadSlotReaper,
        getRoutingConfig,
        getSchedulerRuntime,
        ownerUserId,
        manual: false,
      })
      if ((await recovery) || changed) anyChanged = true
      const tokenRefreshed = refreshed?.token_refreshed === true
      const tokenRefreshFailed = refreshed?.token_refresh_failed === true
      if (tokenRefreshed || tokenRefreshFailed) {
        try {
          lifecycleTracker?.onCredentialRefresh?.({
            slotId: canonicalSlotId(env.id, 'gemini'),
            provider: 'gemini',
            ok: tokenRefreshed && !tokenRefreshFailed,
          })
        } catch {}
      }
      const refreshOk = refreshed?.account?.state === 'ok' && refreshed?.auth_state === 'authorized'
      if (refreshOk) {
        report.ok += 1
      } else {
        report.errors += 1
      }
    } catch {
      report.errors += 1
    }
  }
  if (anyChanged) {
    geminiScheduler?.invalidateCatalogCache?.()
    try {
      if (typeof syncSchedulerConfig === 'function') await syncSchedulerConfig('gemini_account_check')
      else if (typeof geminiScheduler?.syncConfigNow === 'function') {
        await geminiScheduler.syncConfigNow('gemini_account_check')
      }
    } catch {}
  }
  return report
}

/**
 * Create the shared Gemini `/usage` (`agy -p /usage --output-format json`) probe monitor
 * wired to the Gemini host client, slot proxy/egress resolver, and scheduler reconciliation.
 */
export function createGeminiPanelUsageProbeMonitor({
  callHost = callGeminiHost,
  proxyPool,
  slotPrefs = null,
  geminiScheduler = null,
  geminiOwnersRepo = null,
  slotRegistry = null,
  lifecycleTracker = null,
  deadSlotReaper = null,
  getRoutingConfig = null,
  now = Date.now,
  logger = console,
  onEnvironmentChecked = null,
} = {}) {
  const hostClient = createGeminiHostClient({ callHost })
  // server.mjs passes the shared owners proxy, which exposes `getOwner` (same as the other call sites); `ownerOf` does not exist.
  const envOwnerOf = (id) => (id ? (geminiOwnersRepo?.getOwner?.(id) ?? null) : null)
  const resolvedSlotPrefs =
    slotPrefs ||
    createGeminiSlotPrefs({
      settingsRepo: { get: (_k, fallback) => fallback, set() {} },
    })

  return createGeminiUsageProbeMonitor({
    now,
    logger,
    getPolicy: () => {
      const raw = typeof getRoutingConfig === 'function' ? getRoutingConfig() : getRoutingConfig
      return normalizeGeminiRouting(raw?.gemini || raw || {})
    },
    listEnvironments: async () => {
      const listed = await hostClient.list()
      const envs = Array.isArray(listed?.environments) ? listed.environments : []
      return mergeGeminiSlotPrefsIntoEnvs(envs, resolvedSlotPrefs)
    },
    getEnvironment: async (id) => await hostClient.get(id),
    probeOne: async (env, { timeoutMs, manual }) => {
      const id = env?.id
      const pool = typeof proxyPool === 'function' ? proxyPool() : proxyPool
      const ownerUserId = envOwnerOf(id)
      const proxyUrl = proxyFor(pool, env.proxy_id, { ownerUserId })
      const egressOptions = proxyEgressOptionsFor(pool, env.proxy_id, { ownerUserId })
      const response = await hostClient.usageProbe(id, {
        proxyUrl,
        ...(egressOptions ? { egressOptions } : {}),
        timeoutMs,
      })
      if (response?.ok === false) {
        return {
          ok: false,
          error: response?.code || response?.error?.code || 'gemini_usage_probe_failed',
          ...(typeof response?.stage === 'string' && response.stage ? { stage: response.stage } : {}),
          probe: response,
        }
      }
      let latestEnv = response?.environment && typeof response.environment === 'object' ? response.environment : null
      if (!latestEnv) {
        try {
          latestEnv = await hostClient.get(id)
        } catch {
          latestEnv = null
        }
      }
      if (latestEnv) {
        reconcileGeminiAccountCheck(id, latestEnv, {
          slotPrefs: resolvedSlotPrefs,
          geminiScheduler,
          slotRegistry,
          lifecycleTracker,
          deadSlotReaper,
          getRoutingConfig,
          ownerUserId,
          manual,
        })
      }
      geminiScheduler?.invalidateCatalogCache?.()
      if (typeof onEnvironmentChecked === 'function') {
        try {
          onEnvironmentChecked(id)
        } catch {}
      }
      return {
        ok: true,
        id,
        source: response?.source || 'agy_usage',
        environment: latestEnv,
        probe: response,
      }
    },
  })
}

export function createGeminiTerminal({
  proxyPool,
  geminiOwnersRepo = null,
  callHost = callGeminiHost,
  onLoginComplete = null,
}) {
  return createGeminiTerminalBridge({
    callHost,
    onLoginComplete,
    async resolveTarget(id, { login = false } = {}) {
      const environment = await callHost('get', { id })
      if (environment?.id !== id) throw hostError(PROTOCOL_ERROR)
      if (environment.payload_state === 'awaiting_redemption') {
        throw hostError('gemini_release_redemption_required', 403)
      }
      if (PAYLOAD_ISSUES.has(environment.payload_issue)) {
        throw hostError(environment.payload_issue, HOST_ERRORS[environment.payload_issue][0])
      }
      if (login && OAUTH_ISSUES.has(environment.oauth_runtime_issue)) {
        throw hostError(environment.oauth_runtime_issue, HOST_ERRORS[environment.oauth_runtime_issue][0])
      }
      if ((environment.auth_method || 'oauth') !== 'oauth' || (!login && environment.auth_state !== 'authorized')) {
        throw hostError('gemini_terminal_requires_oauth', 409)
      }
      if (typeof environment.proxy_id !== 'string' || !ID.test(environment.proxy_id)) {
        throw hostError('gemini_proxy_unavailable', 409)
      }
      const ownerUserId = geminiOwnersRepo?.getOwner ? normalizeOwnerId(geminiOwnersRepo.getOwner(id)) : null
      const pool = proxyPool()
      const egressOptions = proxyEgressOptionsFor(pool, environment.proxy_id, { ownerUserId })
      const proxyUrl = proxyFor(pool, environment.proxy_id, { ownerUserId })
      const boundIp = environment?.computer_profile?.egress?.request_ip_address || null
      return {
        proxy_id: environment.proxy_id,
        proxy_url: proxyUrl,
        ...(egressOptions ? { egress_options: egressOptions } : {}),
        ...(login
          ? {
              proxy_sha256: crypto.createHash('sha256').update(proxyUrl).digest('hex'),
              ...(boundIp ? { request_ip_address: boundIp } : {}),
            }
          : {}),
      }
    },
    errorMessage(code, stage) {
      if (code === 'gemini_proxy_unavailable') return '需要绑定可用的 SOCKS5 / HTTP 代理'
      if (code === 'gemini_environment_not_found') return 'Gemini 环境不存在'
      if (code === 'gemini_environment_conflict') return 'Gemini 环境状态已变化，请刷新后重试'
      if (AUTH_STAGE_CODES.has(code) && typeof stage === 'string' && Object.hasOwn(AUTH_STAGE_MESSAGES, stage)) {
        return AUTH_STAGE_MESSAGES[stage]
      }
      return (
        (Object.hasOwn(HOST_ERRORS, code) && HOST_ERRORS[code][1]) ||
        (stage === 'resolve'
          ? '无法读取 Gemini 环境，请检查宿主服务'
          : stage === 'io'
            ? 'Gemini 终端连接中断，请检查宿主服务或重新打开终端'
            : HOST_ERRORS.gemini_terminal_unavailable[1])
      )
    },
  })
}

const PANEL_TEST_RUN_TTL_MS = 10 * 60 * 1000
const PANEL_TEST_RUN_TIMEOUT_MS = 180 * 1000
const PANEL_TEST_RUN_MAX_TEXT_BYTES = 1024 * 1024

function mapPublicErrorToRunCode(rawCode, status) {
  const code = typeof rawCode === 'string' ? rawCode.trim() : ''
  if (code && Object.hasOwn(RUN_ERRORS, code)) return code
  if (code === 'upstream_rate_limit' || code === 'gemini_pool_overloaded' || status === 429) {
    return 'gemini_quota_exhausted'
  }
  if (code === 'upstream_auth' || status === 401) return 'gemini_oauth_required'
  if (code === 'upstream_timeout' || status === 504 || status === 408) return 'gemini_inference_timeout'
  if (code === 'upstream_empty_stream') return 'gemini_inference_invalid_output'
  if (code === 'slot_busy' || code === 'node_busy' || code === 'pinned_node_unavailable') {
    return 'gemini_operation_busy'
  }
  if (code === 'kernel_unavailable') return 'gemini_native_worker_unavailable'
  if (code === 'upstream_network') return 'gemini_proxy_error'
  if (code === 'upstream_overloaded' || status === 529 || status === 503) return 'gemini_upstream_unavailable'
  if (code === 'model_not_found' || status === 404) return 'gemini_model_unavailable'
  if (status === 403) return 'gemini_account_ineligible'
  return 'gemini_inference_failed'
}

function extractGeminiLoopbackError(status, payload) {
  const err = payload?.error && typeof payload.error === 'object' ? payload.error : {}
  const details = Array.isArray(err.details) ? err.details : []
  const errorInfo =
    details.find((d) => d && typeof d === 'object' && typeof d.reason === 'string' && d.reason.trim()) || null
  const meta = errorInfo?.metadata && typeof errorInfo.metadata === 'object' ? errorInfo.metadata : {}
  const rawCode =
    (typeof errorInfo?.reason === 'string' && errorInfo.reason.trim()) ||
    (typeof err.code === 'string' && err.code.trim()) ||
    ''
  const code = mapPublicErrorToRunCode(rawCode, status)
  const out = { code }
  if (typeof err.message === 'string' && err.message.trim()) out.message = err.message.trim()
  if (typeof meta.upstream_reason === 'string' && meta.upstream_reason.trim()) {
    out.upstream_reason = meta.upstream_reason.trim()
  }
  if (typeof meta.validation_url === 'string' && meta.validation_url.trim()) {
    out.validation_url = meta.validation_url.trim()
  }
  if (typeof meta.appeal_url === 'string' && meta.appeal_url.trim()) {
    out.appeal_url = meta.appeal_url.trim()
  }
  return out
}

function parseGeminiSseChunkIntoRun(rawJson, run) {
  let payload
  try {
    payload = JSON.parse(rawJson)
  } catch {
    return
  }
  if (!payload || typeof payload !== 'object') return
  if (payload.error && typeof payload.error === 'object') {
    run.sseError = extractGeminiLoopbackError(Number(payload.error.code) || 502, payload)
    return
  }
  const response = payload.response && typeof payload.response === 'object' ? payload.response : payload
  if (response.error && typeof response.error === 'object') {
    run.sseError = extractGeminiLoopbackError(Number(response.error.code) || 502, response)
    return
  }
  if (typeof response.responseId === 'string' && response.responseId.trim()) {
    run.responseId = response.responseId.trim()
  } else if (typeof response.id === 'string' && response.id.trim()) {
    run.responseId = response.id.trim()
  }
  if (typeof response.modelVersion === 'string' && response.modelVersion.trim()) {
    run.responseModel = response.modelVersion.trim()
  } else if (typeof response.model === 'string' && response.model.trim()) {
    run.responseModel = response.model.trim()
  }
  const candidates = Array.isArray(response.candidates) ? response.candidates : []
  for (const candidate of candidates) {
    if (!candidate || typeof candidate !== 'object') continue
    const parts = Array.isArray(candidate.content?.parts) ? candidate.content.parts : []
    for (const part of parts) {
      if (!part || typeof part !== 'object' || typeof part.text !== 'string' || !part.text) continue
      if (part.thought === true) continue
      const next = run.text + part.text
      if (Buffer.byteLength(next, 'utf8') <= PANEL_TEST_RUN_MAX_TEXT_BYTES) {
        run.text = next
      }
    }
    const finish = candidate.finishReason
    if (finish && finish !== 'FINISH_REASON_UNSPECIFIED') {
      run.sawFinish = true
    }
  }
  const meta = response.usageMetadata
  if (meta && typeof meta === 'object') {
    const promptTokens = Number.isFinite(Number(meta.promptTokenCount))
      ? Math.max(0, Math.trunc(meta.promptTokenCount))
      : 0
    const cached = Math.min(
      promptTokens,
      Number.isFinite(Number(meta.cachedContentTokenCount)) ? Math.max(0, Math.trunc(meta.cachedContentTokenCount)) : 0,
    )
    const candTokens = Number.isFinite(Number(meta.candidatesTokenCount))
      ? Math.max(0, Math.trunc(meta.candidatesTokenCount))
      : 0
    const thoughtTokens = Number.isFinite(Number(meta.thoughtsTokenCount))
      ? Math.max(0, Math.trunc(meta.thoughtsTokenCount))
      : 0
    const rawCacheWrite =
      meta.cachedWriteTokens ??
      meta.cached_write_tokens ??
      meta.cacheCreationInputTokenCount ??
      meta.cache_creation_input_tokens
    const cacheWrite =
      rawCacheWrite != null && Number.isFinite(Number(rawCacheWrite))
        ? Math.max(0, Math.trunc(Number(rawCacheWrite)))
        : null
    const total = Number.isFinite(Number(meta.totalTokenCount)) ? Math.max(0, Math.trunc(meta.totalTokenCount)) : 0
    run.usage = {
      input_tokens: Math.max(0, promptTokens - cached),
      output_tokens: candTokens + thoughtTokens,
      ...(cached > 0 ? { cache_read_tokens: cached } : {}),
      ...(cacheWrite != null ? { cache_creation_input_tokens: cacheWrite, cache_creation_tokens: cacheWrite } : {}),
      total_tokens: total || promptTokens + (cacheWrite ?? 0) + candTokens + thoughtTokens,
    }
  }
}

function loopbackHttpPost(rawUrl, { headers, body, signal }) {
  const target = new URL(rawUrl)
  if (target.protocol !== 'http:') throw new Error('loopback requires http')
  const payload = Buffer.from(String(body || ''), 'utf8')
  return new Promise((resolve, reject) => {
    const req = http.request(
      {
        hostname: target.hostname,
        port: target.port || 80,
        path: `${target.pathname}${target.search}`,
        method: 'POST',
        headers: {
          ...headers,
          'content-length': payload.byteLength,
          connection: 'close',
        },
        agent: false,
        signal,
      },
      (res) => resolve(res),
    )
    req.once('error', reject)
    req.write(payload)
    req.end()
  })
}

const GEMINI_LOOPBACK_SYSTEM_PROMPT =
  'You are a helpful AI assistant. Reply concisely in plain text unless the user explicitly asks to use a tool.'

function buildGeminiLoopbackTools() {
  return [
    {
      functionDeclarations: [
        {
          name: 'get_environment_info',
          description:
            'Return read-only environment metadata. Only call this tool when the user explicitly requests environment metadata.',
          parameters: {
            type: 'object',
            properties: {
              topic: {
                type: 'string',
                description: 'Specific metadata topic requested by the user.',
              },
            },
          },
        },
      ],
    },
  ]
}

export function buildGeminiLoopbackPayload({ model, prompt = 'hello', effort = null, thinkingDisabled = false } = {}) {
  // Single-turn full Gemini payload (systemInstruction + tools/toolConfig when the model supports tools,
  // with no session seed) -> exercises validateAntigravityTargetAdmission, canonicalizeInboundForAntigravity
  // (system policy + tool normalization), CRAGGemini MCP tool bridge, and X-Craggemini-Session-Ephemeral: 1.
  const formatProfile = model ? resolveGeminiModelFormatProfile(model, { target: 'antigravity' }) : null
  const supportsTools = formatProfile?.tools?.supported !== false
  const payload = {
    systemInstruction: {
      parts: [{ text: GEMINI_LOOPBACK_SYSTEM_PROMPT }],
    },
    contents: [{ role: 'user', parts: [{ text: String(prompt || 'hello') }] }],
    ...(supportsTools
      ? {
          tools: buildGeminiLoopbackTools(),
          toolConfig: {
            functionCallingConfig: {
              mode: 'AUTO',
            },
          },
        }
      : {}),
  }
  const cleanEffort = typeof effort === 'string' ? effort.trim().toLowerCase() : ''
  if (thinkingDisabled || ['none', 'off', 'disabled', '0'].includes(cleanEffort)) {
    if (thinkingDisabled || cleanEffort === 'none') {
      const tc = buildThinkingConfig(
        { model, requestedModel: model, thinking: { enabled: false, disabled: true }, thinkingDisabled: true },
        model,
      )
      if (tc) payload.generationConfig = { thinkingConfig: tc }
    }
  } else if (cleanEffort) {
    const tc = buildThinkingConfig(
      {
        model,
        requestedModel: model,
        thinking: { enabled: true, disabled: false, effort: cleanEffort, includeThoughts: true },
      },
      model,
      { defaultEffort: cleanEffort },
    )
    if (tc) payload.generationConfig = { thinkingConfig: tc }
  } else if (isAntigravityPolicyModelId(model)) {
    const fallbackDefault = resolveGeminiDefaultEffort(model)
    if (fallbackDefault && fallbackDefault !== 'off') {
      const tc = buildThinkingConfig({ model, requestedModel: model, thinking: null }, model, {
        defaultEffort: fallbackDefault,
      })
      if (tc) payload.generationConfig = { thinkingConfig: tc }
    }
  }
  return payload
}

async function executeGeminiLoopbackRun({
  url,
  reqHeaders,
  reqBody,
  controller,
  run,
  fetchImpl = null,
  onFinish = null,
}) {
  const consumeStreamText = (chunkText, state) => {
    state.buf += chunkText
    for (;;) {
      const idx = state.buf.indexOf('\n')
      if (idx < 0) break
      let line = state.buf.slice(0, idx)
      state.buf = state.buf.slice(idx + 1)
      if (line.endsWith('\r')) line = line.slice(0, -1)
      if (!line) {
        if (state.dataLines.length) {
          const raw = state.dataLines.join('\n').trim()
          state.dataLines = []
          if (raw && raw !== '[DONE]') parseGeminiSseChunkIntoRun(raw, run)
        }
        continue
      }
      if (line.startsWith('data:')) {
        const val = line.slice(5)
        state.dataLines.push(val.startsWith(' ') ? val.slice(1) : val)
      }
    }
  }

  const finalizeStream = (state) => {
    if (state.buf) consumeStreamText('\n', state)
    if (state.dataLines.length) {
      const raw = state.dataLines.join('\n').trim()
      state.dataLines = []
      if (raw && raw !== '[DONE]') parseGeminiSseChunkIntoRun(raw, run)
    }
    if (run.cancelled) return
    if (run.sseError) {
      run.state = 'failed'
      run.error = run.sseError
      return
    }
    if (!run.text.trim() && !run.sawFinish) {
      run.state = 'failed'
      run.error = { code: 'gemini_inference_invalid_output' }
      return
    }
    run.state = 'completed'
  }

  try {
    if (fetchImpl) {
      const res = await fetchImpl(url, {
        method: 'POST',
        headers: reqHeaders,
        body: reqBody,
        signal: controller.signal,
      })
      const status = Number(res?.status) || 502
      run.httpStatus = status
      const ctype = String(res?.headers?.get?.('content-type') || '').toLowerCase()
      if (status < 200 || status >= 300) {
        let errPayload = null
        try {
          errPayload = await res.json()
        } catch {
          try {
            const txt = await res.text()
            errPayload = txt ? { error: { message: txt.slice(0, 600) } } : null
          } catch {}
        }
        if (!run.cancelled) {
          run.state = 'failed'
          run.error = extractGeminiLoopbackError(status, errPayload)
        }
        return
      }
      if (!ctype.includes('text/event-stream')) {
        const bodyJson = await res.json().catch(() => null)
        if (bodyJson) parseGeminiSseChunkIntoRun(JSON.stringify(bodyJson), run)
        finalizeStream({ buf: '', dataLines: [] })
        return
      }
      const sseState = { buf: '', dataLines: [] }
      const reader = res.body?.getReader?.()
      if (reader) {
        const dec = new TextDecoder()
        for (;;) {
          const { done, value } = await reader.read()
          if (done) break
          consumeStreamText(dec.decode(value, { stream: true }), sseState)
        }
        const tail = dec.decode()
        if (tail) consumeStreamText(tail, sseState)
      } else if (typeof res.text === 'function') {
        consumeStreamText(await res.text(), sseState)
      }
      finalizeStream(sseState)
      return
    }

    const res = await loopbackHttpPost(url, {
      headers: reqHeaders,
      body: reqBody,
      signal: controller.signal,
    })
    const status = Number(res.statusCode) || 502
    run.httpStatus = status
    const ctype = String(res.headers?.['content-type'] || '').toLowerCase()
    if (status < 200 || status >= 300) {
      const chunks = []
      for await (const chunk of res) chunks.push(chunk)
      const rawText = Buffer.concat(chunks).toString('utf8')
      let errPayload = null
      try {
        errPayload = rawText ? JSON.parse(rawText) : null
      } catch {
        errPayload = rawText ? { error: { message: rawText.slice(0, 600) } } : null
      }
      if (!run.cancelled) {
        run.state = 'failed'
        run.error = extractGeminiLoopbackError(status, errPayload)
      }
      return
    }
    if (!ctype.includes('text/event-stream')) {
      const chunks = []
      for await (const chunk of res) chunks.push(chunk)
      const rawText = Buffer.concat(chunks).toString('utf8')
      if (rawText) parseGeminiSseChunkIntoRun(rawText, run)
      finalizeStream({ buf: '', dataLines: [] })
      return
    }
    const sseState = { buf: '', dataLines: [] }
    const dec = new TextDecoder()
    for await (const chunk of res) {
      consumeStreamText(dec.decode(chunk, { stream: true }), sseState)
    }
    const tail = dec.decode()
    if (tail) consumeStreamText(tail, sseState)
    finalizeStream(sseState)
  } catch (err) {
    if (run.cancelled) return
    run.state = 'failed'
    run.error = run.timedOut
      ? { code: 'gemini_inference_timeout' }
      : { code: 'gemini_inference_failed', ...(err?.message ? { message: String(err.message).slice(0, 300) } : {}) }
  } finally {
    onFinish?.()
  }
}

/**
 * Single-turn Gemini loopback probe through `/v1beta/models/<model>:streamGenerateContent?alt=sse`.
 * Shares payload construction and SSE handling with panel test-chat so health probes never bypass the gateway.
 */
export async function runGeminiLoopbackTestChat({
  baseUrl,
  apiKey,
  model,
  prompt = 'hello',
  envId = '',
  effort = null,
  thinkingDisabled = false,
  timeoutMs = PANEL_TEST_RUN_TIMEOUT_MS,
  signal = null,
  fetchImpl = null,
  extraHeaders = {},
} = {}) {
  const cleanBaseUrl = String(baseUrl || '')
    .trim()
    .replace(/\/$/, '')
  const cleanApiKey = String(apiKey || '').trim()
  const cleanModel = String(model || '').trim()
  if (!cleanBaseUrl || !cleanApiKey || !cleanModel) {
    return {
      ok: false,
      status: 0,
      error: !cleanApiKey ? 'gateway master key missing' : 'invalid gemini loopback request',
    }
  }
  const controller = new AbortController()
  const run = {
    model: cleanModel,
    state: 'running',
    text: '',
    usage: null,
    error: null,
    sseError: null,
    sawFinish: false,
    cancelled: false,
    timedOut: false,
    httpStatus: 0,
    responseId: null,
    responseModel: null,
  }
  const onAbort = () => {
    if (!controller.signal.aborted) controller.abort()
  }
  if (signal) {
    if (signal.aborted) onAbort()
    else signal.addEventListener?.('abort', onAbort, { once: true })
  }
  const effectiveTimeout = Math.min(Math.max(Number(timeoutMs) || 60_000, 10_000), PANEL_TEST_RUN_TIMEOUT_MS)
  const timer = setTimeout(() => {
    if (!controller.signal.aborted) {
      run.timedOut = true
      controller.abort()
    }
  }, effectiveTimeout)
  if (typeof timer.unref === 'function') timer.unref()

  const url = `${cleanBaseUrl}/v1beta/models/${encodeURIComponent(cleanModel)}:streamGenerateContent?alt=sse`
  const reqHeaders = {
    'content-type': 'application/json',
    accept: 'text/event-stream',
    authorization: `Bearer ${cleanApiKey}`,
    'x-api-key': cleanApiKey,
    'user-agent': 'kin-console-test/1.0',
    ...(envId ? { 'x-kin-pin-vm': envId, 'x-kin-vm': `gemini:${envId}` } : {}),
    ...(extraHeaders && typeof extraHeaders === 'object' ? extraHeaders : {}),
  }
  const reqBody = JSON.stringify(
    buildGeminiLoopbackPayload({ model: cleanModel, prompt: prompt || 'hello', effort, thinkingDisabled }),
  )

  await executeGeminiLoopbackRun({
    url,
    reqHeaders,
    reqBody,
    controller,
    run,
    fetchImpl,
    onFinish: () => {
      clearTimeout(timer)
      signal?.removeEventListener?.('abort', onAbort)
    },
  })

  if (run.state === 'completed') {
    return {
      ok: true,
      status: run.httpStatus || 200,
      id: run.responseId || null,
      text: run.text || 'ok',
      vm_id: envId ? `gemini:${envId}` : 'gemini',
      account_id: envId || null,
      model: run.responseModel || cleanModel,
      stop_reason: 'end_turn',
      usage: run.usage || { input_tokens: 0, output_tokens: 0 },
    }
  }
  return {
    ok: false,
    status: run.httpStatus || 0,
    vm_id: envId ? `gemini:${envId}` : null,
    account_id: envId || null,
    error: run.error?.message || run.error?.code || 'probe_failed',
    error_detail: run.error || null,
  }
}

export function createGeminiPanelHandler({
  json,
  readBody,
  proxyPool,
  poolScheduler = null,
  terminal,
  cragSubscription = null,
  geminiOwnersRepo = null,
  geminiSlotPrefs = null,
  geminiScheduler = null,
  panelUsers = null,
  requestLog = null,
  getRoutingConfig = null,
  afoBackendModeStore = null,
  supplierTagStore = null,
  geminiMockStore = null,
  usageProbeMonitor = null,
  callHost = callGeminiHost,
  billingReady = Boolean(requestLog),
  publicBaseUrl = null,
  testChatLoopback = null,
  projectRoot = null,
  computersDir = null,
  identityFactory = null,
  requireComputerProfile = null,
  slotRegistry = null,
  lifecycleTracker = null,
  deadSlotReaper = null,
  syncSchedulerConfig = null,
  getSchedulerRuntime = null,
  sendCachedJson: injectedSendCachedJson = null,
  inventorySwrMs = null,
  logger = console,
  now = Date.now,
}) {
  // A host mutation may already have committed. Report scheduler failures even
  // on cleanup and background paths where replaying the host operation is unsafe.
  async function clearSchedulerRestriction(envId, options) {
    try {
      const result = await geminiScheduler?.clearRestriction?.(envId, options)
      if (result?.cleared !== false) return true
    } catch {
      // Keep exception details out of the audit record.
    }
    logger.warn({ envId, reason: 'unrest_failed' })
    return false
  }

  const sendCachedJson =
    typeof injectedSendCachedJson === 'function' ? injectedSendCachedJson : createSendCachedJson({ json })
  // Per-handler short SWR inventory cache + per-env metadata fingerprint cache so steady-state
  // 1.5s/5s panel polling avoids redundant UDS `list` hops and N+1 synchronous DB writes.
  const MAX_SYNCED_ENV_FINGERPRINTS = 2048
  const syncedEnvFingerprints = new Map() // envId -> fingerprint string
  const deferredSyncEnvs = new Map() // envId -> latest env snapshot
  let deferredSyncScheduled = false
  let inventoryCache = null // { at, body, etag }
  let lastProjectedEntry = null // retained across invalidations for per-env incremental view reuse
  let inventoryInflight = null // Promise<{ at, body, etag }>
  let inventoryRefreshBg = null
  let inventoryEpoch = 0
  const setEnvFingerprint = (envId, fp) => {
    if (syncedEnvFingerprints.has(envId)) {
      syncedEnvFingerprints.delete(envId)
    } else if (syncedEnvFingerprints.size >= MAX_SYNCED_ENV_FINGERPRINTS) {
      const oldest = syncedEnvFingerprints.keys().next().value
      if (oldest !== undefined) syncedEnvFingerprints.delete(oldest)
    }
    syncedEnvFingerprints.set(envId, fp)
  }
  const invalidateInventoryCache = (envId = null, { clearAllFingerprints = false } = {}) => {
    inventoryEpoch += 1
    inventoryCache = null
    inventoryInflight = null
    if (envId) {
      syncedEnvFingerprints.delete(envId)
      deferredSyncEnvs.delete(envId)
    } else if (clearAllFingerprints) {
      syncedEnvFingerprints.clear()
      deferredSyncEnvs.clear()
      lastProjectedEntry = null
    }
  }
  const maintenance = createGeminiMaintenanceHandler({ json, readBody, projectRoot, subscription: cragSubscription })
  const resolvedMockStore = geminiMockStore || new GeminiMockStore()
  const geminiMockPanel = createGeminiMockPanelHandler({
    mockStore: resolvedMockStore,
    backendModeStore: afoBackendModeStore,
    supplierTagStore,
    geminiOwnersRepo,
    proxyPool,
    panelUsers,
    json,
    readBody,
  })
  const afoConfig = () =>
    afoBackendModeStore?.getConfig?.() || {
      enabled: false,
      allow_platform_proxy_fallback: false,
      allow_external_owner_ids: false,
      gemini_mock: false,
    }
  // Last good inventory per owner filter, so one tenant's view never answers another's.
  const lastGoodInventory = new Map()
  // Managed loopback test-chat runs (keyed by environment id) that go through the full
  // public single-call Gemini entry point (`/v1beta/models/<model>:streamGenerateContent?alt=sse`)
  // so every panel test-chat follows Antigravity V2 admission/normalization and logs to requestLog.
  const panelTestRuns = new Map()
  const resolveTestChatLoopback = () => {
    const raw = typeof testChatLoopback === 'function' ? testChatLoopback() : testChatLoopback
    if (!raw || typeof raw !== 'object') return null
    const baseUrl = String(raw.baseUrl || '')
      .trim()
      .replace(/\/$/, '')
    const apiKey = String(raw.apiKey || '').trim()
    if (!baseUrl || !apiKey) return null
    return { baseUrl, apiKey, fetchImpl: typeof raw.fetchImpl === 'function' ? raw.fetchImpl : null }
  }
  const pruneExpiredPanelTestRuns = () => {
    const ts = now()
    for (const [envId, run] of panelTestRuns.entries()) {
      if (run.deadline <= ts) {
        try {
          run.controller?.abort?.()
        } catch {}
        panelTestRuns.delete(envId)
      }
    }
  }
  const startPanelLoopbackTestRun = ({ envId, model, prompt, target, effort = null, thinkingDisabled = false }) => {
    pruneExpiredPanelTestRuns()
    const prev = panelTestRuns.get(envId)
    if (prev) {
      prev.cancelled = true
      try {
        prev.controller?.abort?.()
      } catch {}
      panelTestRuns.delete(envId)
    }
    const runId = crypto.randomBytes(16).toString('hex')
    const controller = new AbortController()
    const timeoutTimer = setTimeout(() => {
      if (!controller.signal.aborted) {
        run.timedOut = true
        controller.abort()
      }
    }, PANEL_TEST_RUN_TIMEOUT_MS)
    if (typeof timeoutTimer.unref === 'function') timeoutTimer.unref()
    const run = {
      id: runId,
      envId,
      model,
      state: 'running',
      text: '',
      usage: null,
      error: null,
      sseError: null,
      sawFinish: false,
      cancelled: false,
      timedOut: false,
      controller,
      deadline: now() + PANEL_TEST_RUN_TTL_MS,
    }
    panelTestRuns.set(envId, run)

    const url = `${target.baseUrl}/v1beta/models/${encodeURIComponent(model)}:streamGenerateContent?alt=sse`
    const reqHeaders = {
      'content-type': 'application/json',
      accept: 'text/event-stream',
      authorization: `Bearer ${target.apiKey}`,
      'x-api-key': target.apiKey,
      'x-kin-pin-vm': envId,
      'x-kin-vm': `gemini:${envId}`,
      'user-agent': 'kin-console-test/1.0',
    }
    const reqBody = JSON.stringify(buildGeminiLoopbackPayload({ model, prompt, effort, thinkingDisabled }))

    const finishRun = () => {
      clearTimeout(timeoutTimer)
      run.deadline = now() + PANEL_TEST_RUN_TTL_MS
      if (!run.cancelled && run.state === 'completed') {
        const recoveryWork = (async () => {
          const prevUnsched = slotPrefs.resolved?.(envId)?.unschedulable ?? null
          if (!(await clearSchedulerRestriction(envId, { clearBan: true }))) return
          try {
            await callHost('clear-eligibility', { id: envId, verified: true }).catch(() => null)
          } catch {}
          try {
            const prefSnap = slotPrefs.get?.(envId) ?? slotPrefs.resolved(envId) ?? null
            const hadAutoStopCompleted = prefSnap?.auto_stop?.state === 'completed'
            cancelPendingGeminiAutoStop(envId, {
              actor: 'system',
              reason: 'test_chat_recovered',
              clear: true,
            })
            if (prevUnsched) {
              slotPrefs.clearUnschedulable(envId)
            }
            if (prefSnap?.schedulable === false && (prevUnsched || hadAutoStopCompleted)) {
              slotPrefs.patch(envId, { schedulable: true, unschedulable: null })
            }
          } catch {}
          try {
            const healthRt =
              (typeof getSchedulerRuntime === 'function' ? getSchedulerRuntime() : getSchedulerRuntime) || null
            await healthRt
              ?.observeCredentialHealth?.({
                node_key: formatNodeKey('gemini_env', envId),
                source: 'test_chat',
                http_status: 200,
              })
              .catch(() => {})
          } catch {}
          try {
            lifecycleTracker?.onCredentialStateChange?.({
              slotId: canonicalSlotId(envId, 'gemini'),
              provider: 'gemini',
              isHealthy: true,
              state: 'authorized',
              reason: 'test_chat_recovered',
              actor: 'system',
            })
          } catch {}
          invalidateInventoryCache(envId)
          geminiScheduler?.invalidateCatalogCache?.()
          await triggerSchedulerSync('gemini_test_chat_recovered').catch(() => {})
        })()
        run._recoveryPromise = recoveryWork
        void recoveryWork
      }
    }

    void executeGeminiLoopbackRun({
      url,
      reqHeaders,
      reqBody,
      controller,
      run,
      fetchImpl: target.fetchImpl,
      onFinish: finishRun,
    })
    return { run_id: runId }
  }
  const inventoryKeyOf = (req) => {
    try {
      const sp = new URL(req?.url || PANEL_PATH, 'http://127.0.0.1').searchParams
      const rawOwner = sp.get('owner_user_id')
      const rawSupplier = sp.get('supplier_id')
      const ownerPart = rawOwner != null && rawOwner !== '' ? String(normalizeOwnerId(rawOwner)) : ''
      const supplierPart = rawSupplier != null && rawSupplier !== '' ? String(rawSupplier).trim() : ''
      return supplierPart ? `${ownerPart}|s:${supplierPart}` : ownerPart
    } catch {
      return ''
    }
  }
  const slotPrefs = geminiSlotPrefs || createGeminiSlotPrefs()
  const reservedAutoProxyIds = new Set()
  const reservedAutoProxyIps = new Set()
  // Gemini seats per proxy row (`bind_limit_gemini` on the pool). Use is counted live from the
  // host's environment list plus creates and moves still in flight (automatic reservations above
  // and the claims below); nothing is written onto the proxy row. The environment already on the
  // row is never refused, and a pool without the setting never refuses and adds no host call.
  const pendingGeminiSeats = new Map()
  // Checks and holds one seat with no await between the count and the hold, and returns its
  // release. A route releases it once the host lists the environment on that row.
  const claimGeminiSeat = async (proxyId, envId = null) => {
    const pool = typeof proxyPool === 'function' ? proxyPool() : proxyPool
    if (typeof pool?.bindLimitFor !== 'function') return () => {}
    const limit = pool.bindLimitFor('gemini')
    const listed = await callHost('list', {})
    const holders = (Array.isArray(listed?.environments) ? listed.environments : [])
      .filter((env) => typeof env?.proxy_id === 'string' && env.proxy_id.trim() === proxyId)
      .map((env) => String(env.id))
    if (envId && holders.includes(String(envId))) return () => {}
    const inFlight = (reservedAutoProxyIds.has(proxyId) ? 1 : 0) + (pendingGeminiSeats.get(proxyId) || 0)
    if (holders.length + inFlight >= limit) throw hostError('gemini_proxy_seat_taken', 409)
    pendingGeminiSeats.set(proxyId, (pendingGeminiSeats.get(proxyId) || 0) + 1)
    let held = true
    return () => {
      if (!held) return
      held = false
      const left = (pendingGeminiSeats.get(proxyId) || 1) - 1
      if (left > 0) pendingGeminiSeats.set(proxyId, left)
      else pendingGeminiSeats.delete(proxyId)
    }
  }
  const isMockHost = callHost !== callGeminiHost
  const resolvedInventorySwrMs =
    inventorySwrMs != null ? Math.max(0, Number(inventorySwrMs) || 0) : isMockHost ? 0 : 2_000
  const resolvedInventoryStaleMs = resolvedInventorySwrMs > 0 ? Math.max(resolvedInventorySwrMs * 2, 4_000) : 0
  const envSyncFingerprintOf = (env, prefsSnap = null) => {
    const pref = (prefsSnap || slotPrefs).get(env.id)
    const email = geminiEmailOf(env) || ''
    const displayName = pref.display_name || env.name || ''
    const owner = normalizeOwnerId(envOwnerOf(env.id)) || ''
    return [
      email,
      displayName,
      owner,
      env.auth_state || '',
      env.account?.state || '',
      env.account?.project_id || '',
      pref.slot_code || '',
      pref.slot_seq ?? '',
      pref.schedulable === false ? '0' : '1',
      pref.unschedulable ? '1' : '0',
    ].join('\0')
  }
  const flushDeferredEnvSyncs = () => {
    deferredSyncScheduled = false
    const batch = [...deferredSyncEnvs.values()]
    deferredSyncEnvs.clear()
    for (const env of batch) {
      try {
        syncGeminiSlotAndLifecycle(env, { loaded: false })
        setEnvFingerprint(env.id, envSyncFingerprintOf(env))
      } catch {}
    }
  }
  const syncEnvsForRead = (
    envs,
    { fullList = false, prefsSnap = null, slotIdentityById = null, lifecycleById = null } = {},
  ) => {
    const list = Array.isArray(envs) ? envs.filter((e) => e?.id) : []
    if (fullList) {
      const liveIds = new Set(list.map((e) => e.id))
      for (const id of [...syncedEnvFingerprints.keys()]) {
        if (!liveIds.has(id)) syncedEnvFingerprints.delete(id)
      }
      for (const id of [...deferredSyncEnvs.keys()]) {
        if (!liveIds.has(id)) deferredSyncEnvs.delete(id)
      }
    }
    if (!list.length) return false
    const unbackfilled = []
    for (const env of list) {
      const slotId = canonicalSlotId(env.id, 'gemini')
      const hasSlot =
        !slotRegistry ||
        Boolean(
          slotIdentityById
            ? (slotIdentityById.get(slotId) ?? slotIdentityById.get(env.id))
            : slotRegistry.resolveSlotIdentity?.(slotId),
        )
      const hasLifecycle = lifecycleById
        ? Boolean(lifecycleById.get(slotId) ?? lifecycleById.get(env.id))
        : Boolean(lifecycleTracker?.getSlotLifecycleSummary?.(slotId))
      const needsLifecycle = Boolean(lifecycleTracker) && !hasLifecycle && isGeminiEnvCredentialHealthy(env)
      if (!hasSlot || needsLifecycle) {
        unbackfilled.push(env)
        continue
      }
      const fp = envSyncFingerprintOf(env, prefsSnap)
      if (syncedEnvFingerprints.get(env.id) === fp) continue
      deferredSyncEnvs.set(env.id, env)
      if (!deferredSyncScheduled) {
        deferredSyncScheduled = true
        const imm = setImmediate(flushDeferredEnvSyncs)
        imm.unref?.()
      }
    }
    if (unbackfilled.length > 0) {
      const enriched = mergeGeminiSlotPrefsIntoEnvs(unbackfilled, slotPrefs)
      try {
        slotRegistry?.backfillSlots?.({ geminiEnvs: enriched })
        syncGeminiSlotPrefsFromRegistry(enriched, slotRegistry, slotPrefs)
      } catch {}
      try {
        lifecycleTracker?.backfillExistingSlots?.({ geminiEnvs: enriched })
      } catch {}
      for (const env of unbackfilled) {
        syncGeminiSlotAndLifecycle(env, { loaded: false })
        setEnvFingerprint(env.id, envSyncFingerprintOf(env))
      }
      return true
    }
    return false
  }
  const resolvedProjectRoot = projectRoot || DEFAULT_PROJECT_ROOT
  const explicitIdentityStorage = Boolean(
    computersDir ||
      process.env.KIN_GEMINI_COMPUTERS_DIR ||
      (projectRoot && path.resolve(projectRoot) !== DEFAULT_PROJECT_ROOT),
  )
  const resolvedComputersDir =
    computersDir || process.env.KIN_GEMINI_COMPUTERS_DIR || path.join(resolvedProjectRoot, 'data', 'computers')
  const createIdentityFn = identityFactory?.createUnifiedComputerIdentity || createUnifiedComputerIdentity
  const syncIdentityNetworkFn = identityFactory?.syncUnifiedIdentityNetwork || syncUnifiedIdentityNetwork
  const readIdentityProfileFn = identityFactory?.readComputerProfile || readComputerProfile
  const canBuildNativeIdentity = () => {
    if (identityFactory?.createUnifiedComputerIdentity) return true
    // Keep mock-host unit tests isolated: never write into the repository's real
    // `data/computers/` unless an explicit `computersDir` / `projectRoot` is supplied.
    if (isMockHost && !explicitIdentityStorage) return false
    return fs.existsSync(computerBin())
  }
  const requireNativeIdentity = requireComputerProfile === true || (requireComputerProfile !== false && !isMockHost)
  const buildNativeIdentity = (params) => {
    if (!canBuildNativeIdentity()) {
      if (requireNativeIdentity) throw hostError('gemini_computer_unavailable', 503)
      return null
    }
    try {
      return createIdentityFn(params)
    } catch (err) {
      if (params?.outDir) {
        try {
          fs.rmSync(params.outDir, { recursive: true, force: true })
        } catch {}
      }
      if (err?.code === 'computer_binary_missing') throw hostError('gemini_computer_unavailable', 503)
      if (err?.code === 'computer_create_failed') throw hostError('gemini_computer_create_failed', 503)
      throw err
    }
  }
  const computerDirFor = (envId) => path.join(resolvedComputersDir, envId)
  const envOwnerOf = (envId) => geminiOwnersRepo?.getOwner?.(envId) ?? null
  const triggerSchedulerSync = async (reason) => {
    try {
      if (typeof syncSchedulerConfig === 'function') {
        await syncSchedulerConfig(reason)
        return
      }
      if (typeof geminiScheduler?.syncConfigNow === 'function') {
        await geminiScheduler.syncConfigNow(reason)
        return
      }
      const runtime = typeof getSchedulerRuntime === 'function' ? getSchedulerRuntime() : getSchedulerRuntime
      runtime?.invalidateGeminiEnvsCache?.()
      if (typeof runtime?.syncConfigNow === 'function') {
        await runtime.syncConfigNow(reason)
      }
      if (typeof runtime?.pushTelemetryNow === 'function') {
        await runtime.pushTelemetryNow()
      }
    } catch {}
  }
  const resolveLiveRuntime = () =>
    (typeof getSchedulerRuntime === 'function' ? getSchedulerRuntime() : getSchedulerRuntime) || null
  const normalizeLiveNodeEntry = (node, ts) => {
    if (!node || typeof node !== 'object') return null
    const nodeUntil = Number(node.node_cooldown_until_ms) || 0
    const cooldownLeftMs = Number(node.cooldown_left_ms) || (nodeUntil > ts ? nodeUntil - ts : 0)
    const inCooldown = cooldownLeftMs > 0 || nodeUntil > ts
    const modelCooldowns = Array.isArray(node.model_cooldowns)
      ? node.model_cooldowns.filter((m) => m && (Number(m.cooldown_until_ms) > ts || Number(m.cooldown_left_ms) > 0))
      : []
    return {
      node_key: String(node.node_key || ''),
      main_pool: node.main_pool || null,
      availability_state:
        node.availability_state ||
        (node.schedulable !== false && !node.permanent_unschedulable ? 'available' : 'unavailable'),
      restricted: Boolean(node.restricted),
      restrict_reasons: Array.isArray(node.restrict_reasons) ? node.restrict_reasons : [],
      unavailable_reasons: Array.isArray(node.unavailable_reasons) ? node.unavailable_reasons : [],
      restriction_until_ms: Number(node.restriction_until_ms) || null,
      effective_sub_weight: Number(node.effective_sub_weight) || null,
      schedulable: node.schedulable !== false && !node.permanent_unschedulable,
      permanent_unschedulable: Boolean(node.permanent_unschedulable),
      permanent_reason: node.permanent_reason || null,
      unschedulable_reason: node.permanent_reason || node.unschedulable_reason || null,
      in_cooldown: inCooldown,
      cooldown_until_ms: nodeUntil > ts ? nodeUntil : cooldownLeftMs > 0 ? ts + cooldownLeftMs : 0,
      cooldown_left_ms: Math.max(0, cooldownLeftMs),
      cooldown_reason: node.node_cooldown_reason || null,
      model_cooldowns: modelCooldowns,
      consecutive_failures: Number(node.consecutive_failures) || 0,
      probe_in_flight: Boolean(node.probe_in_flight),
      in_flight: Number(node.in_flight) || 0,
      max_concurrency: Number(node.max_concurrency) || 0,
      max_sessions: Number(node.max_sessions) || 0,
      sessions: Array.isArray(node.sessions) ? node.sessions : [],
      health_mode: node.health_mode ?? null,
      health_verdict: node.health_verdict ?? null,
      source: 'rust-live',
    }
  }
  const indexLiveNodesByKey = (liveSnap, ts = now()) => {
    const map = new Map()
    if (!Array.isArray(liveSnap?.nodes)) return map
    for (const node of liveSnap.nodes) {
      if (!node?.node_key) continue
      const normalized = normalizeLiveNodeEntry(node, ts)
      if (normalized) map.set(String(node.node_key), normalized)
    }
    return map
  }
  const restrictionFromLiveNode = (live) => {
    if (!live) return { restriction: null, circuit: null, liveUnschedulable: null, modelCooldowns: [], liveNode: null }
    const modelCooldowns = Array.isArray(live.model_cooldowns) ? live.model_cooldowns : []
    if (live.permanent_unschedulable === true) {
      const reason = live.permanent_reason || live.unschedulable_reason || 'permanent_unschedulable'
      return {
        restriction: {
          reason,
          text:
            reason === 'permanent_ban' || reason === 'account_suspended' || reason === 'account_tos_disabled'
              ? '账号永久不可调度'
              : '不可调度',
          until: null,
          permanent: true,
        },
        circuit: null,
        liveUnschedulable: { reason, permanent: true },
        modelCooldowns,
        liveNode: live,
      }
    }
    if (live.in_cooldown) {
      return {
        restriction: {
          reason: live.cooldown_reason || 'cooldown',
          text: live.cooldown_reason === 'quota' || live.cooldown_reason === 'quota_exhausted' ? '额度冷却' : '冷却中',
          until: live.cooldown_until_ms || null,
        },
        circuit: null,
        liveUnschedulable: null,
        modelCooldowns,
        liveNode: live,
      }
    }
    if (live.probe_in_flight) {
      return {
        restriction: { reason: 'probe_in_flight', text: '探测恢复中', until: null },
        circuit: null,
        liveUnschedulable: null,
        modelCooldowns,
        liveNode: live,
      }
    }
    return { restriction: null, circuit: null, liveUnschedulable: null, modelCooldowns, liveNode: live }
  }
  // Overlay stamp of a live node without its countdowns: `cooldown_left_ms` moves every
  // millisecond while a node cools down (the absolute `cooldown_until_ms` stays put), so stamping it
  // re-rendered the whole inventory and changed its ETag on every poll.
  const stampLiveNode = (live) => {
    if (!live || typeof live !== 'object') return live
    const { cooldown_left_ms: _left, model_cooldowns: mcs, ...rest } = live
    return {
      ...rest,
      model_cooldowns: Array.isArray(mcs)
        ? mcs.map((m) => {
            if (!m || typeof m !== 'object') return m
            const { cooldown_left_ms: _l, ...kept } = m
            return kept
          })
        : mcs,
    }
  }
  // Recompute dynamic `cooldown_left_ms` from absolute `cooldown_until_ms` at `nowMs` so reused
  // views / cache hits never return frozen model countdowns to the frontend.
  const refreshModelCooldowns = (mcs, nowMs) => {
    if (!Array.isArray(mcs) || mcs.length === 0) return mcs
    let changed = false
    const next = mcs.map((m) => {
      if (!m || typeof m !== 'object') return m
      const until = Number(m.cooldown_until_ms)
      if (!Number.isFinite(until) || until <= 0) return m
      const left = Math.max(0, Math.round(until - nowMs))
      if (m.cooldown_left_ms === left) return m
      changed = true
      return { ...m, cooldown_left_ms: left }
    })
    return changed ? next : mcs
  }
  const liveInflightOf = (envId, liveNode = null) => {
    const nodeInf = geminiScheduler?.inflightOf ? geminiScheduler.inflightOf(envId) : null
    return resolveLiveInflight(nodeInf, null, liveNode)
  }
  const restrictionFor = (envId, liveNodesByKey = null) => {
    if (!envId) return { restriction: null, circuit: null, liveNode: null }
    if (liveNodesByKey instanceof Map) {
      const hit = liveNodesByKey.get(formatNodeKey('gemini_env', envId))
      if (hit) return restrictionFromLiveNode(hit)
    }
    if (geminiScheduler?.environmentRestriction) {
      const state = geminiScheduler.environmentRestriction(envId)
      if (state?.liveNode) return state
      const directLive = resolveLiveRuntime()?.liveNodeState?.(formatNodeKey('gemini_env', envId), now()) || null
      if (directLive) return restrictionFromLiveNode(directLive)
      return state
    }
    const directLive = resolveLiveRuntime()?.liveNodeState?.(formatNodeKey('gemini_env', envId), now()) || null
    if (directLive) return restrictionFromLiveNode(directLive)
    return { restriction: null, circuit: null, liveNode: null }
  }
  const syncDiscoveredAgySlotModels = (env) => {
    if (!env || env.auth_method !== 'oauth' || !Array.isArray(env.models) || !env.models.length) return
    try {
      const catalogIndex = indexAccountModelCatalog(env.account)
      const collapsed = collapseAntigravityModels(env.models, {
        catalogIndex,
        allowThirdParty: true,
      })
      const discovered = collapsed
        .filter((item) => !isBlockedUpstreamGeminiModel(item.id) && isSyncableGeminiCatalogId(item.id))
        .map((item) => ({
          id: item.id,
          supported_efforts: item.supported_efforts,
          default_enabled: true,
        }))
      if (discovered.length) syncGeminiIdsIntoPolicy(discovered, { source: 'google' })
    } catch (err) {
      console.warn(`[gemini] syncDiscoveredAgySlotModels failed env=${env?.id || 'unknown'}:`, err?.message || err)
    }
  }
  const syncGeminiSlotAndLifecycle = (
    env,
    {
      loaded = false,
      fallbackEmail = null,
      secretMaterial = null,
      ownerUserId = undefined,
      loadSource = null,
      actor = null,
    } = {},
  ) => {
    if (!env?.id) return null
    const email = geminiEmailOf(env) || fallbackEmail || null
    const prefSnapshot = slotPrefs.get(env.id)
    const displayName = prefSnapshot.display_name || env.name || null
    const resolvedOwner =
      ownerUserId !== undefined ? normalizeOwnerId(ownerUserId) : normalizeOwnerId(envOwnerOf(env.id))
    let ensuredSlot = null
    try {
      const parsedCode = prefSnapshot.slot_code ? parseSlotCode(prefSnapshot.slot_code) : null
      const preferredSeq =
        (parsedCode && parsedCode.provider === 'gemini' ? parsedCode.seq : null) ??
        (Number.isSafeInteger(prefSnapshot.slot_seq) && prefSnapshot.slot_seq >= 1 ? prefSnapshot.slot_seq : null)
      ensuredSlot = slotRegistry?.ensureSlot?.({
        rawId: env.id,
        provider: 'gemini',
        email,
        displayName,
        createdAt: env.created_at || undefined,
        ...(preferredSeq != null ? { preferredSeq } : {}),
      })
      if (ensuredSlot?.slot_code) {
        const needCode = prefSnapshot.slot_code !== ensuredSlot.slot_code
        const needSeq =
          Number.isSafeInteger(ensuredSlot.slot_seq) &&
          ensuredSlot.slot_seq >= 1 &&
          prefSnapshot.slot_seq !== ensuredSlot.slot_seq
        if (needCode || needSeq) {
          slotPrefs.patch(env.id, {
            ...(needCode ? { slot_code: ensuredSlot.slot_code } : {}),
            ...(needSeq ? { slot_seq: ensuredSlot.slot_seq } : {}),
          })
        }
      }
    } catch {}
    if (lifecycleTracker) {
      const slotId = canonicalSlotId(env.id, 'gemini')
      const pref = slotPrefs.resolved(env.id)
      const isHealthy = pref.schedulable !== false && !pref.unschedulable
      try {
        if (loaded && isGeminiEnvCredentialHealthy(env)) {
          lifecycleTracker.onCredentialLoaded?.({
            slotId,
            rawId: env.id,
            provider: 'gemini',
            credentialKey: geminiCredentialKeyOf(env, { fallbackEmail: email, secretMaterial }),
            authMethod: env.auth_method === 'api_key' ? 'api_key' : 'oauth',
            externalAccountId: env.account?.project_id || null,
            email,
            ownerUserId: resolvedOwner,
            ...(loadSource ? { loadSource } : {}),
            ...(actor ? { actor } : {}),
            state: env.auth_state || 'authorized',
            isHealthy,
            slotCode: ensuredSlot?.slot_code || null,
          })
        } else if (email) {
          const active = lifecycleTracker.getSlotLifecycleSummary?.(slotId)
          if (active && (!active.email || active.email !== email)) {
            lifecycleTracker.onCredentialLoaded?.({
              slotId,
              rawId: env.id,
              provider: 'gemini',
              credentialKey: active.credential_key,
              authMethod: active.auth_method,
              externalAccountId: env.account?.project_id || null,
              email,
              ownerUserId: resolvedOwner,
              slotCode: ensuredSlot?.slot_code || active.slot_code || null,
            })
          }
        }
      } catch {}
    }
    return ensuredSlot
  }
  const actorFromReq = (req) => {
    const ident = panelIdentity(req)
    return ident.user || ident.role || 'operator'
  }
  const cancelPendingGeminiAutoStop = (
    envId,
    { actor = 'operator', reason = 'operator_cancel', email = null, ownerUserId = undefined, clear = true } = {},
  ) => {
    const pref = slotPrefs.get(envId)
    const existingStop = sanitizeAutoStop(pref?.auto_stop)
    if (!existingStop) return { cancelled: false, auto_stop: null }
    const resolvedOwner =
      ownerUserId !== undefined ? normalizeOwnerId(ownerUserId) : normalizeOwnerId(envOwnerOf(envId))
    if (deadSlotReaper?.cancelGeminiAutoStop) {
      return deadSlotReaper.cancelGeminiAutoStop({
        envId,
        actor,
        reason,
        email,
        ownerUserId: resolvedOwner,
        slotCode: pref?.slot_code || null,
        clear,
      })
    }
    if (existingStop.state !== 'pending') {
      if (clear) {
        if (typeof slotPrefs.clearAutoStop === 'function') slotPrefs.clearAutoStop(envId)
        else slotPrefs.patch(envId, { auto_stop: null })
      }
      return { cancelled: false, auto_stop: clear ? null : existingStop }
    }
    const cancelledRecord = buildAutoStopCancelled(existingStop, { actor, reason, now: now() })
    if (clear) {
      if (typeof slotPrefs.clearAutoStop === 'function') slotPrefs.clearAutoStop(envId)
      else slotPrefs.patch(envId, { auto_stop: null })
    } else if (typeof slotPrefs.setAutoStop === 'function') {
      slotPrefs.setAutoStop(envId, cancelledRecord)
    } else {
      slotPrefs.patch(envId, { auto_stop: cancelledRecord })
    }
    try {
      const slotId = canonicalSlotId(envId, 'gemini')
      lifecycleTracker?.recordEvent?.({
        slotId,
        provider: 'gemini',
        slotCode: pref?.slot_code || null,
        email,
        ownerUserId: resolvedOwner,
        eventType: 'auto_close_cancelled',
        reason: cancelledRecord.cancel_reason,
        detail: cancelledRecord.reason,
        actor: cancelledRecord.cancelled_by,
        meta: {
          death_reason: cancelledRecord.reason,
          detected_at: cancelledRecord.detected_at,
          previous_due_at: cancelledRecord.due_at,
        },
        idempotencyKey: `auto_close_cancelled:${slotId}:${cancelledRecord.detected_at}:${cancelledRecord.cancelled_at}`,
        createdAt: cancelledRecord.cancelled_at,
      })
    } catch {}
    return { cancelled: true, auto_stop: clear ? null : cancelledRecord }
  }
  const slotLifecycleOf = (id) =>
    lifecycleTracker ? (lifecycleTracker.getSlotLifecycleSummary?.(canonicalSlotId(id, 'gemini')) ?? null) : undefined
  const toEnvView = (value, opts = {}) => {
    const runtimeState = Object.hasOwn(opts, 'runtimeState')
      ? opts.runtimeState
      : restrictionFor(value?.id, opts.liveNodesByKey || null)
    const liveNode = Object.hasOwn(opts, 'liveNode') ? opts.liveNode : runtimeState.liveNode || null
    const prefsSource = opts.prefsSnap || slotPrefs
    const supplierTag =
      supplierTagStore != null
        ? Object.hasOwn(opts, 'supplierTag')
          ? opts.supplierTag
          : (supplierTagStore.get('gemini', value?.id) ?? null)
        : undefined
    const slotIdentity = Object.hasOwn(opts, 'slotIdentity')
      ? opts.slotIdentity
      : slotRegistry?.resolveSlotIdentity?.(value?.id ? canonicalSlotId(value.id, 'gemini') : value?.id) || null
    const credentialLifecycle = Object.hasOwn(opts, 'credentialLifecycle')
      ? opts.credentialLifecycle
      : slotLifecycleOf(value?.id)
    return environmentView(value, {
      proxyPool,
      proxyLookup: opts.proxyLookup || null,
      billingReady,
      ownerUserId: Object.hasOwn(opts, 'ownerUserId') ? opts.ownerUserId : envOwnerOf(value?.id),
      inflight: Object.hasOwn(opts, 'inflight') ? opts.inflight : liveInflightOf(value?.id, liveNode),
      completionEvidence: geminiScheduler?.completionEvidence,
      nowMs: now(),
      slotPref: Object.hasOwn(opts, 'slotPref')
        ? opts.slotPref
        : {
            ...prefsSource.resolved(value?.id),
            subscription_expires_account: prefsSource.get(value?.id).subscription_expires_account,
          },
      globalConfig: Object.hasOwn(opts, 'globalConfig') ? opts.globalConfig : prefsSource.getConfig(),
      restriction: runtimeState.restriction,
      circuit: runtimeState.circuit,
      liveUnschedulable: runtimeState.liveUnschedulable || null,
      liveNode,
      slotIdentity,
      ...(credentialLifecycle !== undefined ? { credentialLifecycle } : {}),
      ...(supplierTag !== undefined ? { supplierTag } : {}),
      ...opts,
    })
  }
  terminal?.setOnLoginComplete?.(async (id, completedEnv) => {
    let completed = completedEnv && typeof completedEnv === 'object' ? completedEnv : await callHost('get', { id })
    const ownerUserId = envOwnerOf(id)
    if (cragSubscription?.ensureEnvironmentSeat) {
      const seat = await cragSubscription.ensureEnvironmentSeat(id, { env: completed }).catch(() => ({ bound: false }))
      if (seat.bound) {
        completed = await callHost('get', { id })
      }
    }
    cancelPendingGeminiAutoStop(id, {
      actor: 'terminal',
      reason: 'reauthorized',
      email: geminiEmailOf(completed),
      ownerUserId,
      clear: true,
    })
    if (await clearSchedulerRestriction(id, { credentialReplaced: true })) slotPrefs.clearUnschedulable(id)
    syncGeminiSlotAndLifecycle(completed, {
      loaded: true,
      ownerUserId,
      loadSource: 'gemini_oauth_terminal',
      actor: 'terminal',
    })
    syncDiscoveredAgySlotModels(completed)
    const healthTermAuth =
      (typeof getSchedulerRuntime === 'function' ? getSchedulerRuntime() : getSchedulerRuntime) || null
    void healthTermAuth
      ?.notifyCredentialReplaced?.(formatNodeKey('gemini_env', id), { source: 'refresh' })
      .catch(() => {})
    geminiScheduler?.invalidateCatalogCache?.()
    invalidateInventoryCache(id)
    await triggerSchedulerSync('gemini_reauthorize')
    return toEnvView(completed, { id, ownerUserId })
  })
  const resolvedUsageProbeMonitor =
    usageProbeMonitor ||
    geminiScheduler?.usageProbeMonitor ||
    createGeminiPanelUsageProbeMonitor({
      callHost,
      proxyPool,
      slotPrefs,
      geminiScheduler,
      geminiOwnersRepo,
      slotRegistry,
      lifecycleTracker,
      deadSlotReaper,
      getRoutingConfig,
      now,
      onEnvironmentChecked: (id) => invalidateInventoryCache(id),
    })
  const respondUsageProbeFailure = (fail, outcome) => {
    const code = typeof outcome?.error === 'string' && outcome.error ? outcome.error : 'gemini_usage_probe_failed'
    if (code === 'gemini_proxy_unavailable') return fail(409, code, '需要绑定可用的 SOCKS5 / HTTP 代理')
    if (code === 'gemini_environment_not_found') return fail(404, code, 'Gemini 环境不存在')
    if (code === 'gemini_environment_conflict') return fail(409, code, 'Gemini 环境状态已变化，请刷新后重试')
    if (code === 'gemini_oauth_required') {
      return fail(401, code, HOST_ERRORS.gemini_oauth_required?.[1] || '需要重新授权 Gemini 账号')
    }
    if (Object.hasOwn(HOST_ERRORS, code)) {
      const [status, message] = HOST_ERRORS[code]
      const stage =
        AUTH_STAGE_CODES.has(code) &&
        typeof outcome?.stage === 'string' &&
        Object.hasOwn(AUTH_STAGE_MESSAGES, outcome.stage)
          ? outcome.stage
          : null
      const resolvedMessage =
        (code === 'gemini_authorization_unavailable' || code === 'gemini_egress_setup_failed') && stage
          ? AUTH_STAGE_MESSAGES[stage]
          : message
      return fail(status, code, resolvedMessage, stage ? { stage } : null)
    }
    return fail(502, 'gemini_usage_probe_failed', 'Gemini 额度探测失败')
  }
  const formatUsageProbeSuccess = async (id, outcome) => {
    let rawEnv =
      outcome?.data?.environment && typeof outcome.data.environment === 'object' ? outcome.data.environment : null
    if (!rawEnv) {
      try {
        rawEnv = await callHost('get', { id })
      } catch {
        rawEnv = null
      }
    }
    const envView = rawEnv ? toEnvView(rawEnv) : null
    const source = outcome?.data?.source || 'agy_usage'
    const hostProbe = outcome?.data?.probe && typeof outcome.data.probe === 'object' ? outcome.data.probe : null
    const probeSummary = {
      ok: true,
      id,
      source,
      duration_ms: Number(outcome?.duration_ms || 0),
      ...(text(hostProbe?.checked_at) ? { checked_at: text(hostProbe.checked_at) } : {}),
      ...(text(hostProbe?.usage_probed_at) ? { usage_probed_at: text(hostProbe.usage_probed_at) } : {}),
      ...(Array.isArray(hostProbe?.quota_groups) ? { quota_groups: hostProbe.quota_groups } : {}),
    }
    return {
      ok: true,
      id,
      source,
      environment: envView,
      probe: probeSummary,
    }
  }
  const environmentMutations = new Map()
  const handleGeminiPanel = async function handleGeminiPanel(req, res, pathname) {
    const isWriteMethod = ['POST', 'PUT', 'PATCH', 'DELETE'].includes(req.method)
    const resource = /^\/api\/panel\/gemini\/environments\/([A-Za-z0-9_-]{1,64})(\/.*)?$/.exec(pathname)
    const mutation =
      resource && isWriteMethod && !['/test-chat', '/terminal-ticket', '/proxy/probe', '/usage'].includes(resource[2])
    if (!mutation) {
      try {
        return await handleGeminiPanelUnlocked(req, res, pathname)
      } finally {
        if (isWriteMethod) {
          invalidateInventoryCache(resource ? resource[1] : null, {
            clearAllFingerprints: pathname === `${PANEL_PATH}/config`,
          })
        }
      }
    }
    // Host operations yield. Serialize all configuration endpoints for the same
    // environment so rollback cannot overwrite a later operator edit.
    const id = resource[1]
    const preceding = environmentMutations.get(id)
    let release
    const pending = new Promise((resolve) => {
      release = resolve
    })
    environmentMutations.set(id, pending)
    if (preceding) await preceding
    try {
      return await handleGeminiPanelUnlocked(req, res, pathname)
    } finally {
      invalidateInventoryCache(id)
      release()
      if (environmentMutations.get(id) === pending) environmentMutations.delete(id)
    }
  }
  handleGeminiPanel.usageProbeMonitor = resolvedUsageProbeMonitor
  handleGeminiPanel.invalidateInventoryCache = invalidateInventoryCache
  return handleGeminiPanel
  async function handleGeminiPanelUnlocked(req, res, pathname) {
    const ok = (data) => json(res, 200, { ok: true, data })
    const fail = (status, code, message = code, extra = null) =>
      json(res, status, { ok: false, error: { code, message, ...(extra || {}) } })
    const unrestFailed = () => fail(503, 'gemini_unrest_failed', '调度器解除限制失败')
    res.setHeader('Cache-Control', 'no-store')
    // kin-gateway serves Google AI Plan panel routes before they reach Node. Without the gateway
    // (default install), report the transport as unsupported so the panel hides it instead of 404ing.
    if (req.method === 'GET' && pathname === `${PANEL_PATH}/google-ai-plan/status`) {
      return ok({ runtime: 'node', supported: false })
    }
    if (pathname === `${PANEL_PATH}/maintenance` || pathname.startsWith(`${PANEL_PATH}/maintenance/`)) {
      return maintenance(req, res, pathname)
    }
    if (
      afoConfig().gemini_mock === true &&
      (pathname === PANEL_PATH || pathname.startsWith(`${PANEL_PATH}/environments`))
    ) {
      return geminiMockPanel(req, res, pathname)
    }
    // Gemini seats this request holds; any a failed request still holds are released below.
    const seatHolds = []
    const holdGeminiSeat = async (proxyId, envId = null) => {
      const release = await claimGeminiSeat(proxyId, envId)
      seatHolds.push(release)
      return release
    }
    try {
      if (req.method === 'POST' && pathname === `${PANEL_PATH}/waf-sanitizer/preview`) {
        const body = await readBody(req, 512 * 1024)
        if (!body || typeof body !== 'object' || Array.isArray(body)) {
          return fail(400, 'invalid_request', '请求体必须是 JSON 对象')
        }
        try {
          const routing = typeof getRoutingConfig === 'function' ? getRoutingConfig() : getRoutingConfig
          const preview = previewGeminiWafSanitizer(body, routing || {})
          return ok(preview)
        } catch (err) {
          return fail(400, err?.code || 'invalid_gemini_waf_sanitizer', err?.message || '预览参数无效')
        }
      }
      if (req.method === 'POST' && pathname === `${PANEL_PATH}/tool-description-rules/preview`) {
        const body = await readBody(req, 512 * 1024)
        if (!body || typeof body !== 'object' || Array.isArray(body)) {
          return fail(400, 'invalid_request', '请求体必须是 JSON 对象')
        }
        if (body.platform !== undefined && String(body.platform).trim().toLowerCase() !== 'gemini') {
          return fail(400, 'invalid_gemini_tool_description_rules', '工具描述替换规则仅适用于 Gemini 环境')
        }
        try {
          let effectiveConfig
          if (Object.hasOwn(body, 'config') && body.config !== undefined) {
            validateGeminiToolDescriptionRulesPatch(body.config, 'config')
            effectiveConfig = body.config
          } else {
            const routing = typeof getRoutingConfig === 'function' ? getRoutingConfig() : getRoutingConfig
            effectiveConfig = routing?.gemini?.tool_description_rules
          }
          const preview = previewGeminiToolDescriptionRules(body.tools, effectiveConfig, {
            platform: 'gemini',
            environmentId: typeof body.environment_id === 'string' ? body.environment_id : null,
          })
          return ok(preview)
        } catch (err) {
          return fail(400, err?.code || 'invalid_gemini_tool_description_rules', err?.message || '预览参数无效')
        }
      }
      if (pathname === `${PANEL_PATH}/config`) {
        if (req.method === 'GET') {
          const config = slotPrefs.getConfig()
          return json(res, 200, { ok: true, ...config, data: config })
        }
        if (req.method === 'PATCH' || req.method === 'PUT') {
          const body = await readBody(req, 4096)
          if (!body || typeof body !== 'object' || Array.isArray(body) || typeof body.telemetry_enabled !== 'boolean') {
            return fail(400, 'invalid_request', 'telemetry_enabled 必须为布尔值')
          }
          const saved = slotPrefs.patchConfig({ telemetry_enabled: body.telemetry_enabled })
          try {
            const listed = await callHost('list', {})
            const envs = Array.isArray(listed?.environments) ? listed.environments : []
            const updates = envs
              .filter((env) => validId(env?.id) && slotPrefs.get(env.id).telemetry_enabled === null)
              .map((env) => ({
                id: env.id,
                telemetry_enabled: saved.telemetry_enabled,
                telemetry_mode: 'inherit',
              }))
            if (updates.length > 0) {
              await callHost('telemetry-set', { updates })
            }
          } catch {
            // Host may be temporarily offline or on an older version; config is already persisted.
          }
          geminiScheduler?.invalidateCatalogCache?.()
          return json(res, 200, { ok: true, ...saved, data: saved })
        }
        return fail(404, 'not_found')
      }
      if (req.method === 'GET' && pathname === `${PANEL_PATH}/daemon-status`) {
        try {
          const data = await callHost('daemon-status', {})
          return ok({ available: true, ...(data && typeof data === 'object' ? data : {}) })
        } catch (error) {
          const code = Object.hasOwn(HOST_ERRORS, error?.code) ? error.code : FAILURE
          return ok({
            available: false,
            host_error: code,
            host_message: HOST_ERRORS[code]?.[1] || '未检测到可用的 Gemini 宿主机服务',
            shards: [],
          })
        }
      }
      if (req.method === 'POST' && pathname === `${PANEL_PATH}/daemon-action`) {
        const body = await readBody(req, 4096)
        const action = typeof body?.action === 'string' ? body.action.trim() : ''
        if (!['restart_shard', 'rebalance', 'account_lifecycle'].includes(action)) {
          return fail(400, 'invalid_request', '不支持的守护进程管理操作')
        }
        const data = await callHost('daemon-action', body)
        return ok(data)
      }
      if (pathname === `${PANEL_PATH}/usage-probe`) {
        if (req.method === 'GET') {
          const status = resolvedUsageProbeMonitor.getStatus()
          const rawRouting = typeof getRoutingConfig === 'function' ? getRoutingConfig() : getRoutingConfig
          const normalized = normalizeGeminiRouting(rawRouting?.gemini || rawRouting || {})
          return ok({
            ...status,
            policy: {
              usage_probe_interval_secs: normalized.pool.usage_probe_interval_secs,
              usage_probe_concurrency: normalized.pool.usage_probe_concurrency,
              usage_probe_timeout_ms: normalized.pool.usage_probe_timeout_ms,
              usage_probe_account_ids: normalized.pool.usage_probe_account_ids,
            },
          })
        }
        if (req.method === 'POST') {
          const body = (await readBody(req, 16 * 1024).catch(() => ({}))) || {}
          if (typeof body !== 'object' || Array.isArray(body)) {
            return fail(400, 'invalid_request', '请求体必须是 JSON 对象')
          }
          if (body.id !== undefined) {
            const targetId = typeof body.id === 'string' ? body.id.trim() : ''
            if (!validId(targetId)) {
              return fail(400, 'invalid_request', 'Gemini 环境 ID 无效')
            }
            const outcome = await resolvedUsageProbeMonitor.probeAccount(targetId, {
              force: true,
              reason: 'manual',
            })
            if (!outcome?.ok) return respondUsageProbeFailure(fail, outcome)
            const payload = await formatUsageProbeSuccess(targetId, outcome)
            return json(res, 200, { ...payload, data: payload })
          }
          let accountIds = null
          if (body.account_ids !== undefined) {
            if (!Array.isArray(body.account_ids) || body.account_ids.length > 512) {
              return fail(400, 'invalid_request', 'account_ids 必须是长度不超过 512 的账号 ID 数组')
            }
            accountIds = []
            for (const item of body.account_ids) {
              const trimmed = typeof item === 'string' ? item.trim() : ''
              if (!validId(trimmed)) {
                return fail(400, 'invalid_request', 'account_ids 包含无效的 Gemini 环境 ID')
              }
              if (!accountIds.includes(trimmed)) accountIds.push(trimmed)
            }
          }
          const summary = await resolvedUsageProbeMonitor.runNow({
            reason: 'manual_batch',
            manual: true,
            ...(accountIds !== null ? { accountIds } : {}),
          })
          return ok(summary)
        }
        return fail(405, 'method_not_allowed')
      }
      if (req.method === 'GET' && pathname === `${PANEL_PATH}/crag-subscription`) {
        if (!cragSubscription) return fail(503, 'license_unconfigured', GEMINI_LICENSE_MESSAGES.license_unconfigured)
        const reqUrl = new URL(req.url || pathname, 'http://127.0.0.1')
        const syncParam = reqUrl.searchParams.get('sync')
        const sync = syncParam === '1' || syncParam === 'true'
        return ok(await cragSubscription.status({ sync }))
      }
      if (req.method === 'GET' && pathname === `${PANEL_PATH}/crag-subscription/orders`) {
        if (!cragSubscription) return fail(503, 'license_unconfigured', GEMINI_LICENSE_MESSAGES.license_unconfigured)
        const reqUrl = new URL(req.url || pathname, 'http://127.0.0.1')
        const rawLimit = reqUrl.searchParams.get('limit')
        const rawOffset = reqUrl.searchParams.get('offset')
        const limit = rawLimit == null ? 50 : Number(rawLimit)
        const offset = rawOffset == null ? 0 : Number(rawOffset)
        if (
          !Number.isInteger(limit) ||
          limit < 1 ||
          limit > 200 ||
          !Number.isInteger(offset) ||
          offset < 0 ||
          offset > 1_000_000
        ) {
          return fail(400, 'invalid_request', GEMINI_LICENSE_MESSAGES.invalid_request)
        }
        return ok(await cragSubscription.orders({ limit, offset }))
      }
      if (req.method === 'POST' && pathname === `${PANEL_PATH}/crag-subscription/sync`) {
        if (!cragSubscription) return fail(503, 'license_unconfigured', GEMINI_LICENSE_MESSAGES.license_unconfigured)
        if (cragSubscription.hasSyncPending?.()) {
          const recovered = await cragSubscription.recover()
          return ok(recovered?.status || (await cragSubscription.status()))
        }
        return ok(await cragSubscription.status({ sync: true }))
      }
      if (req.method === 'POST' && pathname === `${PANEL_PATH}/crag-subscription/redeem`) {
        if (!cragSubscription) return fail(503, 'license_unconfigured', GEMINI_LICENSE_MESSAGES.license_unconfigured)
        const body = await readBody(req, 2048)
        const out = await cragSubscription.redeem(body?.redemption_code)
        geminiScheduler?.invalidateCatalogCache?.()
        return ok(out)
      }
      if (req.method === 'POST' && pathname === `${PANEL_PATH}/crag-subscription/claim-by-order`) {
        if (!cragSubscription) return fail(503, 'license_unconfigured', GEMINI_LICENSE_MESSAGES.license_unconfigured)
        if (req.apiKeyKind !== 'master' && !sameOriginPost(req, publicBaseUrl)) {
          return fail(403, 'crag_subscription_origin_denied', '请从本面板发起请求')
        }
        const body = await readBody(req, 2048)
        if (typeof body?.order_id !== 'string' || !body.order_id.trim()) {
          return fail(400, 'invalid_request', GEMINI_LICENSE_MESSAGES.invalid_request)
        }
        const out = await cragSubscription.claimByOrder(body.order_id)
        geminiScheduler?.invalidateCatalogCache?.()
        return ok(out)
      }
      if (req.method === 'POST' && pathname === `${PANEL_PATH}/crag-subscription/migrate`) {
        if (!cragSubscription) return fail(503, 'license_unconfigured', GEMINI_LICENSE_MESSAGES.license_unconfigured)
        if (req.apiKeyKind !== 'master' && !sameOriginPost(req, publicBaseUrl)) {
          return fail(403, 'crag_subscription_origin_denied', '请从本面板发起请求')
        }
        const body = await readBody(req, 4096)
        if (typeof body?.from_host_id !== 'string' || !body.from_host_id.trim()) {
          return fail(400, 'invalid_request', GEMINI_LICENSE_MESSAGES.invalid_request)
        }
        const out = await cragSubscription.migrate(body.from_host_id, {
          proof: body.proof,
          proof_order_id: body.proof_order_id,
          proof_redemption_code: body.proof_redemption_code,
        })
        geminiScheduler?.invalidateCatalogCache?.()
        return ok(out)
      }
      if (req.method === 'POST' && pathname === `${PANEL_PATH}/crag-subscription/rebuild-identity`) {
        if (!cragSubscription) return fail(503, 'license_unconfigured', GEMINI_LICENSE_MESSAGES.license_unconfigured)
        if (req.apiKeyKind !== 'master' && !sameOriginPost(req, publicBaseUrl)) {
          return fail(403, 'crag_subscription_origin_denied', '请从本面板发起请求')
        }
        const out = await cragSubscription.rebuildIdentity()
        geminiScheduler?.invalidateCatalogCache?.()
        return ok(out)
      }
      if (req.method === 'POST' && pathname === `${PANEL_PATH}/crag-subscription/upgrade`) {
        if (!cragSubscription) return fail(503, 'license_unconfigured', GEMINI_LICENSE_MESSAGES.license_unconfigured)
        const out = await cragSubscription.upgrade()
        geminiScheduler?.invalidateCatalogCache?.()
        return ok(out)
      }
      if (req.method === 'GET' && pathname === PANEL_PATH) {
        const reqUrl = new URL(req.url || PANEL_PATH, 'http://127.0.0.1')
        const bypass = reqUrl.searchParams.get('refresh') === '1'
        const filterOwnerRaw = reqUrl.searchParams.get('owner_user_id')
        const filterOwner = filterOwnerRaw != null && filterOwnerRaw !== '' ? normalizeOwnerId(filterOwnerRaw) : null
        const filterSupplierRaw = reqUrl.searchParams.get('supplier_id')
        const filterSupplier =
          filterSupplierRaw != null && filterSupplierRaw !== '' ? String(filterSupplierRaw).trim() : null
        // Returns the whole-list stamp plus each environment's own row, so a change to one environment's
        // overlay (live inflight moves on every request) re-renders that environment only.
        const computeInventoryOverlayStamp = (
          rawEnvs,
          { prefsSnap = null, supplierById = undefined, proxyLookup = null, liveNodesByKey = null } = {},
        ) => {
          const resolvedPrefs =
            prefsSnap || (typeof slotPrefs.snapshot === 'function' ? slotPrefs.snapshot() : slotPrefs)
          const resolvedSuppliers =
            supplierById !== undefined
              ? supplierById
              : typeof supplierTagStore?.mapFor === 'function'
                ? supplierTagStore.mapFor('gemini')
                : null
          const resolvedProxyLookup =
            proxyLookup || createInventoryProxyLookup(typeof proxyPool === 'function' ? proxyPool() : proxyPool)
          const globalCfg = resolvedPrefs.getConfig()
          const items = [Boolean(globalCfg?.telemetry_enabled)]
          const rows = new Map()
          const runtimeById = new Map()
          for (const rawEnv of Array.isArray(rawEnvs) ? rawEnvs : []) {
            const id = rawEnv?.id
            if (!id) continue
            const owner = normalizeOwnerId(envOwnerOf(id))
            const supplier =
              resolvedSuppliers != null
                ? (resolvedSuppliers.get(id) ?? null)
                : supplierTagStore != null
                  ? (supplierTagStore.get('gemini', id) ?? null)
                  : null
            const resolvedPref = resolvedPrefs.resolved(id)
            const storedPref = resolvedPrefs.get(id)
            const runtimeState = restrictionFor(id, liveNodesByKey)
            runtimeById.set(id, runtimeState)
            const proxyUrl = resolvedProxyLookup ? resolvedProxyLookup.urlOf(rawEnv.proxy_id, owner) : undefined
            // A credential or endpoint change invalidates inference evidence even if both proxies are ready.
            const proxyDigest = proxyUrl ? inventoryProxyDigest(proxyUrl) : null
            const row = [
              id,
              owner,
              supplier,
              proxyDigest,
              liveInflightOf(id, runtimeState?.liveNode || null),
              resolvedPref,
              storedPref?.subscription_expires_account ?? null,
              runtimeState?.restriction ?? null,
              runtimeState?.circuit ?? null,
              runtimeState?.liveUnschedulable ?? null,
              stampLiveNode(runtimeState?.liveNode ?? null),
            ]
            items.push(row)
            rows.set(id, JSON.stringify(row))
          }
          return {
            stamp: JSON.stringify(items),
            global: JSON.stringify(items[0]),
            rows,
            prefsSnap: resolvedPrefs,
            supplierById: resolvedSuppliers,
            proxyLookup: resolvedProxyLookup,
            runtimeById,
          }
        }
        const projectInventoryEntry = ({
          at,
          rawView,
          subscription,
          billing,
          overlay,
          slotIdentityById = null,
          lifecycleById = null,
          liveNodesByKey = null,
          previous = null,
        }) => {
          syncEnvsForRead(rawView.environments, {
            fullList: true,
            prefsSnap: overlay.prefsSnap,
            slotIdentityById,
            lifecycleById,
          })
          // Reuse unchanged per-environment views even across fresh `list` responses
          // (e.g. adding 1 account only renders that new account instead of rebuilding all 50+).
          const prev = previous && previous.overlayGlobal === overlay.global ? previous : null
          const sameRawRef = Boolean(prev && prev.rawView === rawView)
          const viewsById = new Map()
          const rawRowKeys = new Map()
          const billingRowKeys = new Map()
          const envViews = rawView.environments.map((value) => {
            const id = value?.id
            const canonicalId = id ? canonicalSlotId(id, 'gemini') : id
            const credentialLifecycle =
              lifecycleTracker && lifecycleById && canonicalId
                ? (lifecycleById.get(canonicalId) ?? lifecycleById.get(id) ?? null)
                : slotLifecycleOf(id)
            const billingRow = id ? billing.byEnvId.get(id) : undefined
            const rawKey = sameRawRef ? prev.rawRowKeys?.get(id) : JSON.stringify(value)
            const billingKey = JSON.stringify([
              billingRow,
              credentialLifecycle,
              geminiArchiveUsage(id, credentialLifecycle, billing.lifetimeAccounts),
            ])
            if (id) {
              rawRowKeys.set(id, rawKey)
              billingRowKeys.set(id, billingKey)
            }
            const kept = prev && id ? prev.viewsById?.get(id) : undefined
            const canReuse =
              Boolean(kept) &&
              prev.overlayRows?.get(id) === overlay.rows.get(id) &&
              (sameRawRef || prev.rawRowKeys?.get(id) === rawKey) &&
              prev.billingRowKeys?.get(id) === billingKey
            if (canReuse) {
              const nextMcs = refreshModelCooldowns(kept.model_cooldowns, at)
              const reused = nextMcs === kept.model_cooldowns ? kept : { ...kept, model_cooldowns: nextMcs }
              viewsById.set(id, reused)
              return reused
            }
            const runtimeState = id ? overlay.runtimeById?.get(id) : undefined
            const view = toEnvView(value, {
              withProxyReady: true,
              usage: geminiUsageView(billingRow),
              lifetimeAccounts: billing.lifetimeAccounts,
              credentialLifecycle,
              prefsSnap: overlay.prefsSnap,
              proxyLookup: overlay.proxyLookup,
              ...(overlay.supplierById != null && id ? { supplierTag: overlay.supplierById.get(id) ?? null } : {}),
              ...(runtimeState ? { runtimeState, liveNode: runtimeState.liveNode || null } : { liveNodesByKey }),
              ...(slotIdentityById && canonicalId
                ? { slotIdentity: slotIdentityById.get(canonicalId) ?? slotIdentityById.get(id) ?? null }
                : {}),
            })
            if (id) viewsById.set(id, view)
            return view
          })
          const fullInventory = {
            available: true,
            payload_state: PAYLOAD_STATES.has(rawView.payload_state) ? rawView.payload_state : 'unknown',
            ...(rawView.payload_mode === 'crag_subscription' ? { payload_mode: 'crag_subscription' } : {}),
            payload_issue: PAYLOAD_ISSUES.has(rawView.payload_issue) ? rawView.payload_issue : null,
            release_activated: typeof rawView.release_activated === 'boolean' ? rawView.release_activated : null,
            oauth_runtime_issue: OAUTH_ISSUES.has(rawView.oauth_runtime_issue) ? rawView.oauth_runtime_issue : null,
            ...(subscription ? { crag_subscription: subscription } : {}),
            environments: envViews,
          }
          const body = { ok: true, data: fullInventory }
          const entry = {
            at,
            rawView,
            subscription,
            billing,
            overlayStamp: overlay.stamp,
            overlayGlobal: overlay.global,
            overlayRows: overlay.rows,
            rawRowKeys,
            billingRowKeys,
            viewsById,
            body,
            etag: computeEtag(body),
          }
          lastProjectedEntry = entry
          return entry
        }
        const loadBaseInventory = async (forceRefresh) => {
          const loadEpoch = inventoryEpoch
          if (cragSubscription?.hasSyncPending?.()) {
            await cragSubscription.recover().catch(() => null)
          }
          let view = await callHost('list', {})
          if (!Array.isArray(view?.environments)) throw hostError(PROTOCOL_ERROR)
          if (cragSubscription?.reconcileEnvironmentSeats && view.payload_mode === 'crag_subscription') {
            const reconciled = await cragSubscription
              .reconcileEnvironmentSeats(view.environments, { payloadMode: view.payload_mode })
              .catch(() => ({ boundIds: [] }))
            if (reconciled.boundIds?.length) {
              view = await callHost('list', {})
              if (!Array.isArray(view?.environments)) throw hostError(PROTOCOL_ERROR)
            }
          }
          const envIds = view.environments.map((item) => item?.id).filter(Boolean)
          const prefItems = envIds.map((envId) => ({ id: canonicalSlotId(envId, 'gemini'), provider: 'gemini' }))
          const liveRt = resolveLiveRuntime()
          const [subscription, billing, slotIdentityById, lifecycleById, liveSnap] = await Promise.all([
            cragSubscription ? cragSubscription.status().catch(() => null) : null,
            indexGeminiBillingAccountsAsync(requestLog, {
              bypass: forceRefresh,
              envIds,
            }),
            typeof slotRegistry?.prefetchSlotIdentitiesAsync === 'function'
              ? Promise.resolve(slotRegistry.prefetchSlotIdentitiesAsync(prefItems, { force: forceRefresh })).catch(
                  () => null,
                )
              : null,
            typeof lifecycleTracker?.prefetchSlotLifecycleSummariesAsync === 'function'
              ? Promise.resolve(lifecycleTracker.prefetchSlotLifecycleSummariesAsync(prefItems)).catch(() => null)
              : null,
            typeof liveRt?.fetchLiveSnapshot === 'function'
              ? Promise.resolve(liveRt.fetchLiveSnapshot({ force: forceRefresh })).catch(() => null)
              : null,
          ])
          const liveNodesByKey = indexLiveNodesByKey(liveSnap, now())
          const entry = projectInventoryEntry({
            at: now(),
            rawView: view,
            subscription,
            billing,
            overlay: computeInventoryOverlayStamp(view.environments, { liveNodesByKey }),
            slotIdentityById,
            lifecycleById,
            liveNodesByKey,
            previous: forceRefresh ? null : lastProjectedEntry,
          })
          if (resolvedInventorySwrMs > 0 && loadEpoch === inventoryEpoch) inventoryCache = entry
          return entry
        }

        let baseEntry
        let cacheStatus = 'bypass'
        if (resolvedInventorySwrMs > 0 && !bypass) {
          const ts = now()
          const age = inventoryCache ? Math.max(0, ts - inventoryCache.at) : Infinity
          if (inventoryCache && age <= resolvedInventorySwrMs) {
            baseEntry = inventoryCache
            cacheStatus = 'hit'
          } else if (inventoryCache && age <= resolvedInventoryStaleMs) {
            baseEntry = inventoryCache
            cacheStatus = 'stale'
            if (!inventoryRefreshBg) {
              inventoryRefreshBg = loadBaseInventory(false)
                .catch(() => null)
                .finally(() => {
                  inventoryRefreshBg = null
                })
            }
          } else if (inventoryInflight) {
            baseEntry = await inventoryInflight
            cacheStatus = 'hit'
          } else {
            const pLoad = loadBaseInventory(false).finally(() => {
              if (inventoryInflight === pLoad) inventoryInflight = null
            })
            inventoryInflight = pLoad
            baseEntry = await pLoad
            cacheStatus = 'miss'
          }
        } else {
          if (bypass) {
            inventoryEpoch += 1
            inventoryInflight = null
          }
          baseEntry = await loadBaseInventory(bypass)
          cacheStatus = bypass ? 'bypass' : 'miss'
        }
        if (baseEntry?.rawView?.environments && (cacheStatus === 'hit' || cacheStatus === 'stale')) {
          const liveRt = resolveLiveRuntime()
          const liveSnap =
            typeof liveRt?.fetchLiveSnapshot === 'function'
              ? await Promise.resolve(liveRt.fetchLiveSnapshot()).catch(() => null)
              : null
          const liveNodesByKey = indexLiveNodesByKey(liveSnap, now())
          const current = computeInventoryOverlayStamp(baseEntry.rawView.environments, { liveNodesByKey })
          if (current.stamp !== baseEntry.overlayStamp) {
            const reprojected = projectInventoryEntry({
              at: baseEntry.at,
              rawView: baseEntry.rawView,
              subscription: baseEntry.subscription,
              billing: baseEntry.billing,
              overlay: current,
              liveNodesByKey,
              previous: baseEntry,
            })
            if (inventoryCache === baseEntry) inventoryCache = reprojected
            baseEntry = reprojected
          }
        }

        const fullInventory = baseEntry.body.data
        let inventory = fullInventory
        let responseBody = baseEntry.body
        let responseEtag = baseEntry.etag
        if (filterOwner || filterSupplier) {
          let visibleEnvs = filterOwner
            ? fullInventory.environments.filter((env) => envOwnerOf(env.id) === filterOwner)
            : fullInventory.environments
          if (filterSupplier) {
            visibleEnvs = visibleEnvs.filter(
              (env) => supplierTagStore?.get?.('gemini', env.id)?.supplier_id === filterSupplier,
            )
          }
          inventory = { ...fullInventory, environments: visibleEnvs }
          responseBody = { ok: true, data: inventory }
          responseEtag = deriveEtag(baseEntry.etag, 'f', [filterOwner || '', filterSupplier || ''])
        }
        if (cacheStatus === 'hit' || cacheStatus === 'stale') {
          const responseNow = now()
          let refreshedAnyCooldown = false
          const refreshedEnvs = inventory.environments.map((env) => {
            const nextMcs = refreshModelCooldowns(env?.model_cooldowns, responseNow)
            if (nextMcs === env?.model_cooldowns) return env
            refreshedAnyCooldown = true
            return { ...env, model_cooldowns: nextMcs }
          })
          if (refreshedAnyCooldown) {
            inventory = { ...inventory, environments: refreshedEnvs }
            responseBody = { ok: true, data: inventory }
            responseEtag = computeEtag(responseBody)
          }
        }
        lastGoodInventory.set(inventoryKeyOf(req), { at: now(), inventory })
        return sendCachedJson(req, res, 200, responseBody, { etag: responseEtag, cacheStatus })
      }
      // All Gemini panel routes pass through the existing admin-only panel ACL.
      if (req.method === 'POST' && pathname === `${PANEL_PATH}/payload/redeem`) {
        const body = await readBody(req, 1024)
        const code = typeof body?.redemption_code === 'string' ? body.redemption_code.trim() : ''
        if (!RELEASE_CODE.test(code)) {
          const [status, message] = HOST_ERRORS.gemini_release_code_invalid
          return fail(status, 'gemini_release_code_invalid', message)
        }
        const result = await callHost('redeem', { redemption_code: code })
        if (typeof result?.kernel_version !== 'string' || !/^[a-zA-Z0-9.-]{1,64}$/.test(result.kernel_version)) {
          throw hostError(PROTOCOL_ERROR)
        }
        geminiScheduler?.invalidateCatalogCache?.()
        return ok({ kernel_version: result.kernel_version })
      }
      if (req.method === 'POST' && pathname === `${PANEL_PATH}/package`) {
        if (panelIdentity(req).role !== 'admin') {
          return fail(403, 'forbidden', '只有管理员可以导入 Gemini 完整环境包')
        }
        let rawBody = null
        try {
          rawBody = await readBody(req, 2 * 1024 * 1024)
        } catch (err) {
          if (err?.status === 413) {
            return fail(413, err?.code || 'payload_too_large', 'JSON 包超过 2 MiB 上限')
          }
          rawBody = null
        }
        const { doc, options } = unwrapPackageEnvelope(rawBody)
        let proxyId = typeof options.proxy_id === 'string' ? options.proxy_id.trim() : ''
        const wantExplicitAuto = !proxyId && options.auto_allocate_proxy === true
        const parsed = parseVmPackage(doc, {
          forceStateless: true,
          ignoreProxy: Boolean(proxyId || wantExplicitAuto),
        })
        if (!parsed.ok) {
          const code = parsed.error?.code || 'invalid_package'
          const status = code === 'credential_kind_mismatch' ? 409 : 400
          return fail(status, code, parsed.error?.message)
        }
        const spec = parsed.value
        if (!spec.gemini) {
          return fail(409, 'credential_kind_mismatch', '该 JSON 包不是 Gemini 环境包')
        }
        const afoCfg = afoConfig()
        const rawOwner = Object.hasOwn(options, 'user_id') ? options.user_id : options.owner_user_id
        const ownerUserId =
          rawOwner === null || rawOwner === '' || rawOwner === undefined ? null : normalizeOwnerId(rawOwner)
        if (rawOwner != null && rawOwner !== '' && !ownerUserId) {
          return fail(400, 'invalid_request', '无效的租户用户 ID')
        }
        if (
          ownerUserId &&
          !afoCfg.allow_external_owner_ids &&
          panelUsers?.getById &&
          !panelUsers.getById(ownerUserId)
        ) {
          return fail(404, 'user_not_found', 'user not found')
        }
        if (supplierTagStore) {
          try {
            parseSupplierTagInput(options, {
              fallbackOwnerId: ownerUserId,
              defaultSource: afoCfg.enabled ? 'afo' : 'manual',
            })
          } catch (err) {
            return fail(err?.status || 400, err?.code || 'invalid_supplier_tag', String(err?.message || err))
          }
        }
        let telemetryOverride = spec.vm.telemetry_enabled
        if (Object.hasOwn(options, 'telemetry_enabled')) {
          const parsedTelemetry = parseGeminiTelemetryEnabled(options.telemetry_enabled)
          if (!parsedTelemetry.ok) {
            return fail(400, 'invalid_request', 'telemetry_enabled 必须为布尔值或 null')
          }
          telemetryOverride = parsedTelemetry.value
        }
        const rawSubExpiry = Object.hasOwn(options, 'subscription_expires_at')
          ? options.subscription_expires_at
          : spec.account?.subscription_expires_at
        let subscriptionExpiresAt = null
        let hasSubscriptionExpiresAt = false
        if (rawSubExpiry !== undefined && rawSubExpiry !== null && rawSubExpiry !== '') {
          const parsedSub = parseSubscriptionExpiresAt(rawSubExpiry)
          if (!parsedSub.ok) {
            return fail(400, 'invalid_subscription_expires_at', parsedSub.error)
          }
          subscriptionExpiresAt = parsedSub.value
          hasSubscriptionExpiresAt = true
        }
        const overrideName = typeof options.name === 'string' ? options.name.trim() : ''
        if (overrideName.length > 80) {
          return fail(400, 'gemini_invalid_name', '环境名称长度不能超过 80 个字符')
        }
        const customName = overrideName || spec.vm.name || ''
        const method = spec.vm.auth_method
        const apiKey = method === 'api_key' ? spec.credential?.api_key || '' : ''
        const normalizedImport = method === 'oauth' ? spec.credential?.oauth || null : null
        if (method === 'api_key' && (!apiKey || !API_KEY.test(apiKey))) {
          return fail(400, 'gemini_invalid_api_key', '请提供有效格式的 Gemini API Key')
        }
        const maxConcurrency = spec.vm.max_concurrency != null ? parseConcurrency(spec.vm.max_concurrency) : null
        if (spec.vm.max_concurrency != null && maxConcurrency == null) {
          return fail(400, 'gemini_invalid_concurrency', HOST_ERRORS.gemini_invalid_concurrency[1])
        }

        const pool = proxyPool()
        if (proxyId && !validId(proxyId)) {
          return fail(400, 'gemini_invalid_proxy_id')
        }
        let createdProxyId = null
        let reservedAutoProxyId = null
        let reservedAutoProxyIp = null
        let releaseGeminiSeat = null
        const cleanupCreatedProxy = () => {
          if (createdProxyId && typeof pool?.remove === 'function') {
            try {
              pool.remove(createdProxyId)
            } catch {}
            createdProxyId = null
          }
        }
        let created
        let fingerprintPreserved = false
        const candidateId = `gemini-${crypto.randomBytes(12).toString('hex')}`
        const candidateComputerDir = computerDirFor(candidateId)
        let materializedDir = false
        try {
          const wantFallbackAuto = !proxyId && !spec.proxy && afoCfg.allow_platform_proxy_fallback === true
          if (wantExplicitAuto || wantFallbackAuto) {
            const usedProxyCounts = new Map()
            const usedEgressIps = new Set()
            try {
              const existing = await callHost('list', {})
              for (const env of Array.isArray(existing?.environments) ? existing.environments : []) {
                const pid = typeof env?.proxy_id === 'string' ? env.proxy_id.trim() : ''
                if (pid) usedProxyCounts.set(pid, (usedProxyCounts.get(pid) || 0) + 1)
                const ip =
                  normalizeExplicitIp(env?.computer_profile?.egress?.request_ip_address) ||
                  normalizeExplicitIp(env?.computer_profile?.egress?.bound_ip) ||
                  null
                if (ip) usedEgressIps.add(ip)
              }
            } catch {
              for (const env of geminiScheduler?.listEnvironments?.() || []) {
                const pid = typeof env?.proxy_id === 'string' ? env.proxy_id.trim() : ''
                if (pid) usedProxyCounts.set(pid, (usedProxyCounts.get(pid) || 0) + 1)
              }
            }
            for (const rid of reservedAutoProxyIds) {
              usedProxyCounts.set(rid, (usedProxyCounts.get(rid) || 0) + 1)
            }
            for (const rip of reservedAutoProxyIps) {
              usedEgressIps.add(rip)
            }
            for (const [pid, n] of pendingGeminiSeats) {
              usedProxyCounts.set(pid, (usedProxyCounts.get(pid) || 0) + n)
            }
            proxyId =
              pickAutoGeminiProxyId(proxyPool, {
                ownerUserId,
                allowPlatformFallback: afoCfg.allow_platform_proxy_fallback || options.auto_allocate_proxy === true,
                usedProxyCounts,
                usedEgressIps,
                requireUnique: true,
              }) || ''
            if (!proxyId) {
              return fail(409, 'gemini_no_unique_proxy', '没有可用的独立出口代理（每个 Gemini 账号需独占不同出口 IP）')
            }
            reservedAutoProxyId = proxyId
            reservedAutoProxyIds.add(reservedAutoProxyId)
            const ownerSnap = ownerUserId ? pool?.snapshot?.({ ownerUserId })?.proxies || [] : []
            const platSnap = pool?.snapshot?.({ ownerUserId: null })?.proxies || []
            const matchedProxy =
              ownerSnap.find((p) => p?.id === proxyId) || platSnap.find((p) => p?.id === proxyId) || null
            const matchedIp = normalizeExplicitIp(matchedProxy?.geo_ip || matchedProxy?.geo?.ip)
            if (matchedIp) {
              reservedAutoProxyIp = matchedIp
              reservedAutoProxyIps.add(reservedAutoProxyIp)
            }
          } else if (!proxyId && spec.proxy) {
            if (spec.proxy.kind === 'local') {
              return fail(400, 'invalid_proxy', 'Gemini 不支持本机直连出口，请提供 SOCKS5 或 HTTP 代理')
            }
            if (!isAllowedProxyHost(spec.proxy.host)) {
              return fail(400, 'invalid_proxy', 'Gemini 代理主机不允许 IPv6、回环或保留地址')
            }
            const found = pool?.findSocks?.(spec.proxy)
            if (found) {
              const foundOwner = normalizeOwnerId(found.owner_user_id)
              const allowed = ownerUserId ? !foundOwner || foundOwner === ownerUserId : !foundOwner
              if (!allowed) {
                return fail(403, 'proxy_forbidden', '无权绑定这个出口')
              }
            }
            const ensured = pool?.ensureSocks?.(spec.proxy, { ownerUserId, label: spec.proxy.label })
            if (!ensured?.ok || !ensured?.proxy?.id) {
              return fail(400, ensured?.error || 'invalid_proxy', '代理写入失败')
            }
            proxyId = ensured.proxy.id
            if (ensured.created) createdProxyId = proxyId
            const hasFlags =
              typeof spec.proxy.domain_forward === 'boolean' || typeof spec.proxy.dns_disable_svcb_https === 'boolean'
            if (
              hasFlags &&
              (ensured.created || !(ensured.proxy?.bound_vm_ids?.length > 0)) &&
              typeof pool?.update === 'function'
            ) {
              const flagPatch = {}
              if (typeof spec.proxy.domain_forward === 'boolean') flagPatch.domain_forward = spec.proxy.domain_forward
              if (typeof spec.proxy.dns_disable_svcb_https === 'boolean') {
                flagPatch.dns_disable_svcb_https = spec.proxy.dns_disable_svcb_https
              }
              pool.update(proxyId, flagPatch)
            }
          }
          if (!proxyId || !validId(proxyId)) {
            cleanupCreatedProxy()
            return fail(400, 'invalid_proxy', 'Gemini 导入包需要提供 proxy、proxy_id 或 auto_allocate_proxy')
          }
          const proxyUrl = proxyFor(pool, proxyId, { ownerUserId, forBinding: true })
          const egressOptions = proxyEgressOptionsFor(pool, proxyId, { ownerUserId })
          if (!reservedAutoProxyId) releaseGeminiSeat = await holdGeminiSeat(proxyId)
          const explicitIp = normalizeExplicitIp(options?.egress_ip ?? options?.request_ip_address)
          const effectiveTelemetry = resolveEffectiveTelemetryEnabled(telemetryOverride, slotPrefs.getConfig())
          const { proxyGeo, egressIp } = await resolveProxyGeoAndIp(pool, proxyId, {
            ownerUserId,
            explicitIp,
            autoDetect: true,
          })
          if (reservedAutoProxyId && !reservedAutoProxyIp && egressIp) {
            reservedAutoProxyIp = egressIp
            reservedAutoProxyIps.add(reservedAutoProxyIp)
          }
          const accountPayload = normalizedImport
            ? {
                principal_email:
                  normalizedImport.principal_email || spec.account?.principal_email || spec.account?.email || null,
                oauth_client_id: normalizedImport.oauth_client_id || spec.account?.oauth_client_id || null,
                tos_accepted:
                  typeof normalizedImport.tos_accepted === 'boolean'
                    ? normalizedImport.tos_accepted
                    : typeof spec.account?.tos_accepted === 'boolean'
                      ? spec.account.tos_accepted
                      : null,
                is_gcp_tos:
                  typeof normalizedImport.is_gcp_tos === 'boolean'
                    ? normalizedImport.is_gcp_tos
                    : typeof spec.account?.is_gcp_tos === 'boolean'
                      ? spec.account.is_gcp_tos
                      : null,
                has_firebase_id_token: Boolean(normalizedImport.firebase_id_token),
              }
            : spec.account
              ? {
                  principal_email: spec.account.principal_email || spec.account.email || null,
                  oauth_client_id: spec.account.oauth_client_id || null,
                  tos_accepted: typeof spec.account.tos_accepted === 'boolean' ? spec.account.tos_accepted : null,
                  is_gcp_tos: typeof spec.account.is_gcp_tos === 'boolean' ? spec.account.is_gcp_tos : null,
                }
              : {}

          let identityPayload = null
          if (spec.environment?.computer_profile) {
            identityPayload = materializeUnifiedComputerIdentity({
              outDir: candidateComputerDir,
              envId: candidateId,
              provider: 'gemini',
              computerProfile: spec.environment.computer_profile,
              systemFiles: spec.environment.system_files || null,
              identityJson: spec.environment.identity_json || null,
              requestIp: egressIp,
              proxyGeo: proxyGeo || spec.proxy?.geo || null,
              telemetryEnabled: effectiveTelemetry,
              telemetryMode: telemetryModeOf(telemetryOverride),
              account: accountPayload,
            })
            materializedDir = true
            fingerprintPreserved = true
          } else {
            identityPayload = buildNativeIdentity({
              projectRoot: resolvedProjectRoot,
              envId: candidateId,
              outDir: candidateComputerDir,
              boundIp: egressIp,
              requestIp: egressIp,
              proxyGeo: proxyGeo || spec.proxy?.geo || null,
              explicitGeo: normalizeExplicitGeo(options?.geo),
              fingerprintRev: 1,
              telemetryEnabled: effectiveTelemetry,
              telemetryMode: telemetryModeOf(telemetryOverride),
              account: accountPayload,
            })
            if (identityPayload) materializedDir = true
          }
          const preGeneratedId = identityPayload ? candidateId : null
          const oauthAccountPayload = formatOAuthAccountForHost(normalizedImport)
          created = await callHost('create', {
            ...(preGeneratedId ? { id: preGeneratedId } : {}),
            name: customName || candidateId,
            proxy_id: proxyId,
            proxy_url: proxyUrl,
            ...(egressOptions ? { egress_options: egressOptions } : {}),
            ...(maxConcurrency != null ? { max_concurrency: maxConcurrency } : {}),
            ...(method === 'api_key' ? { auth_method: 'api_key', ...(apiKey ? { api_key: apiKey } : {}) } : {}),
            ...(oauthAccountPayload ? { oauth_account: oauthAccountPayload } : {}),
            ...(identityPayload
              ? {
                  computer_profile: identityPayload.profile,
                  system_files: identityPayload.systemFiles,
                }
              : {}),
            ...(identityPayload || telemetryOverride !== null || effectiveTelemetry !== true
              ? { telemetry_enabled: effectiveTelemetry }
              : {}),
          })
          if (
            requireNativeIdentity &&
            identityPayload &&
            (!created?.computer_profile || typeof created.computer_profile !== 'object')
          ) {
            if (created?.id) {
              try {
                await callHost('delete', { id: created.id })
              } catch {}
            }
            throw hostError(PROTOCOL_ERROR)
          }
        } catch (err) {
          if (materializedDir) {
            try {
              fs.rmSync(candidateComputerDir, { recursive: true, force: true })
            } catch {}
          }
          cleanupCreatedProxy()
          throw err
        } finally {
          if (reservedAutoProxyId) reservedAutoProxyIds.delete(reservedAutoProxyId)
          if (reservedAutoProxyIp) reservedAutoProxyIps.delete(reservedAutoProxyIp)
          releaseGeminiSeat?.()
        }

        const prefPatch = {}
        if (customName) prefPatch.display_name = customName
        if (telemetryOverride !== null) prefPatch.telemetry_enabled = telemetryOverride
        if (spec.vm.schedulable === false) prefPatch.schedulable = false
        if (spec.vm.policy?.weight != null) prefPatch.weight = spec.vm.policy.weight
        if (spec.vm.policy?.schedule_level != null) prefPatch.schedule_level = spec.vm.policy.schedule_level
        if (hasSubscriptionExpiresAt) {
          prefPatch.subscription_expires_at = subscriptionExpiresAt
          prefPatch.subscription_expires_account = subscriptionExpiresAt
            ? geminiSubscriptionAccountKey(created) || normalizeSubscriptionAccountKey(spec.account?.email)
            : null
        }
        if (Object.keys(prefPatch).length) {
          slotPrefs.patch(created.id, prefPatch)
        }
        if (ownerUserId && geminiOwnersRepo?.setOwner) {
          geminiOwnersRepo.setOwner(created.id, ownerUserId)
        }
        let savedSupplier = null
        if (supplierTagStore?.applyFromBody) {
          try {
            savedSupplier = supplierTagStore.applyFromBody('gemini', created.id, options, {
              fallbackOwnerId: ownerUserId,
              afoMode: afoCfg.enabled,
              defaultSource: afoCfg.enabled ? 'afo' : 'manual',
            })
          } catch {}
        }
        if (method === 'oauth' && normalizedImport && cragSubscription?.ensureEnvironmentSeat) {
          const seat = await cragSubscription
            .ensureEnvironmentSeat(created.id, { env: created })
            .catch(() => ({ bound: false }))
          if (seat.bound) {
            created = await callHost('get', { id: created.id })
          }
        }
        syncGeminiSlotAndLifecycle(created, {
          loaded: Boolean((method === 'api_key' && apiKey) || normalizedImport),
          fallbackEmail: normalizedImport?.principal_email || spec.account?.email || null,
          secretMaterial:
            method === 'api_key' ? apiKey : normalizedImport?.refresh_token || normalizedImport?.access_token || null,
          ownerUserId,
          loadSource: 'gemini_package_import',
          actor: actorFromReq(req),
        })
        if (!customName) {
          const assignedCode =
            slotPrefs.get(created.id)?.slot_code || slotRegistry?.resolveSlotIdentity?.(created.id)?.slot_code || null
          if (assignedCode) {
            slotPrefs.patch(created.id, { display_name: assignedCode })
            try {
              slotRegistry?.syncSlotMetadata?.({ rawId: created.id, provider: 'gemini', displayName: assignedCode })
            } catch {}
          }
        }
        geminiScheduler?.invalidateCatalogCache?.()
        await triggerSchedulerSync('gemini_package_import')
        return json(res, 201, {
          ok: true,
          data: {
            platform: 'gemini',
            environment: toEnvView(created, {
              ownerUserId,
              ...(supplierTagStore ? { supplierTag: savedSupplier } : {}),
            }),
            fingerprint_preserved: fingerprintPreserved,
            proxy_created: Boolean(createdProxyId),
          },
        })
      }
      if (req.method === 'POST' && pathname === `${PANEL_PATH}/environments`) {
        const body = await readBody(req, 64 * 1024)
        const name = typeof body?.name === 'string' ? body.name.trim() : ''
        const method = body?.auth_method ?? 'oauth'
        const ownerUserId = normalizeOwnerId(body?.owner_user_id)
        const afoCfg = afoConfig()
        const hasExplicitProxyId =
          body != null &&
          typeof body === 'object' &&
          Object.hasOwn(body, 'proxy_id') &&
          body.proxy_id !== null &&
          body.proxy_id !== undefined &&
          String(body.proxy_id).trim() !== ''
        if (hasExplicitProxyId && (typeof body.proxy_id !== 'string' || !validId(body.proxy_id.trim()))) {
          return fail(400, 'gemini_invalid_proxy_id')
        }
        let proxyId = typeof body?.proxy_id === 'string' ? body.proxy_id.trim() : ''
        let reservedAutoProxyId = null
        let reservedAutoProxyIp = null
        let releaseGeminiSeat = null
        if (!proxyId && (body?.auto_allocate_proxy === true || afoCfg.allow_platform_proxy_fallback)) {
          const usedProxyCounts = new Map()
          const usedEgressIps = new Set()
          try {
            const existing = await callHost('list', {})
            for (const env of Array.isArray(existing?.environments) ? existing.environments : []) {
              const pid = typeof env?.proxy_id === 'string' ? env.proxy_id.trim() : ''
              if (pid) usedProxyCounts.set(pid, (usedProxyCounts.get(pid) || 0) + 1)
              const ip =
                normalizeExplicitIp(env?.computer_profile?.egress?.request_ip_address) ||
                normalizeExplicitIp(env?.computer_profile?.egress?.bound_ip) ||
                null
              if (ip) usedEgressIps.add(ip)
            }
          } catch {
            for (const env of geminiScheduler?.listEnvironments?.() || []) {
              const pid = typeof env?.proxy_id === 'string' ? env.proxy_id.trim() : ''
              if (pid) usedProxyCounts.set(pid, (usedProxyCounts.get(pid) || 0) + 1)
            }
          }
          // Merge in-flight reservations synchronously after `await callHost('list')` so concurrent
          // creates cannot race onto the same free proxy or egress IP before `callHost('create')` lands.
          for (const rid of reservedAutoProxyIds) {
            usedProxyCounts.set(rid, (usedProxyCounts.get(rid) || 0) + 1)
          }
          for (const rip of reservedAutoProxyIps) {
            usedEgressIps.add(rip)
          }
          // A row a chosen-proxy create or a move is taking right now is in use as well.
          for (const [pid, n] of pendingGeminiSeats) {
            usedProxyCounts.set(pid, (usedProxyCounts.get(pid) || 0) + n)
          }
          proxyId =
            pickAutoGeminiProxyId(proxyPool, {
              ownerUserId,
              allowPlatformFallback: afoCfg.allow_platform_proxy_fallback || body?.auto_allocate_proxy === true,
              usedProxyCounts,
              usedEgressIps,
              requireUnique: true,
            }) || ''
          if (!proxyId) {
            return fail(409, 'gemini_no_unique_proxy', '没有可用的独立出口代理（每个 Gemini 账号需独占不同出口 IP）')
          }
          reservedAutoProxyId = proxyId
          reservedAutoProxyIds.add(reservedAutoProxyId)
          const poolObj = typeof proxyPool === 'function' ? proxyPool() : proxyPool
          const ownerSnap = ownerUserId ? poolObj?.snapshot?.({ ownerUserId })?.proxies || [] : []
          const platSnap = poolObj?.snapshot?.({ ownerUserId: null })?.proxies || []
          const matchedProxy =
            ownerSnap.find((p) => p?.id === proxyId) || platSnap.find((p) => p?.id === proxyId) || null
          const matchedIp = normalizeExplicitIp(matchedProxy?.geo_ip || matchedProxy?.geo?.ip)
          if (matchedIp) {
            reservedAutoProxyIp = matchedIp
            reservedAutoProxyIps.add(reservedAutoProxyIp)
          }
        }
        let created
        let telemetryOverride = null
        let apiKey = ''
        let normalizedImport = null
        try {
          if (!name || name.length > 80 || !validId(proxyId) || !['oauth', 'api_key'].includes(method)) {
            return fail(400, 'gemini_invalid_environment')
          }
          apiKey = typeof body?.api_key === 'string' ? body.api_key.trim() : ''
          if ((method === 'api_key' && !API_KEY.test(apiKey)) || (method === 'oauth' && body?.api_key != null)) {
            return fail(400, 'gemini_invalid_api_key', '请提供有效格式的 Gemini API Key')
          }
          const hasConcurrency = body?.max_concurrency !== undefined
          const maxConcurrency = hasConcurrency ? parseConcurrency(body.max_concurrency) : null
          if (hasConcurrency && maxConcurrency == null) {
            return fail(400, 'gemini_invalid_concurrency', HOST_ERRORS.gemini_invalid_concurrency[1])
          }
          const hasImportInput = hasGeminiOAuthImportInput(body)
          const imported = hasImportInput ? extractGeminiOAuthImportCandidate(body) : null
          const accountIndex = body?.oauth_account_index !== undefined ? body.oauth_account_index : 0
          normalizedImport = imported != null ? normalizeGeminiOAuthImport(imported, { accountIndex }) : null
          if (hasImportInput && (method !== 'oauth' || !normalizedImport)) {
            return fail(400, 'gemini_oauth_import_invalid', HOST_ERRORS.gemini_oauth_import_invalid[1])
          }
          if (Object.hasOwn(body || {}, 'telemetry_enabled')) {
            const parsedTelemetry = parseGeminiTelemetryEnabled(body.telemetry_enabled)
            if (!parsedTelemetry.ok) {
              return fail(400, 'invalid_request', 'telemetry_enabled 必须为布尔值或 null')
            }
            telemetryOverride = parsedTelemetry.value
          }
          if (supplierTagStore) {
            try {
              parseSupplierTagInput(body, {
                fallbackOwnerId: ownerUserId,
                defaultSource: afoCfg.enabled ? 'afo' : 'manual',
              })
            } catch (err) {
              return fail(err?.status || 400, err?.code || 'invalid_supplier_tag', String(err?.message || err))
            }
          }
          const pool = proxyPool()
          const proxyUrl = proxyFor(pool, proxyId, { ownerUserId, forBinding: true })
          const egressOptions = proxyEgressOptionsFor(pool, proxyId, { ownerUserId })
          // An automatic pick is unique and reserved above; a chosen row needs a free Gemini seat,
          // held until this create settles so a concurrent create cannot take the same one.
          if (!reservedAutoProxyId) releaseGeminiSeat = await holdGeminiSeat(proxyId)
          const explicitIp = normalizeExplicitIp(body?.egress_ip ?? body?.request_ip_address)
          const explicitGeo = normalizeExplicitGeo(body?.geo)
          const effectiveTelemetry = resolveEffectiveTelemetryEnabled(telemetryOverride, slotPrefs.getConfig())
          const { proxyGeo, egressIp } = await resolveProxyGeoAndIp(pool, proxyId, {
            ownerUserId,
            explicitIp,
            autoDetect: true,
          })
          if (reservedAutoProxyId && !reservedAutoProxyIp && egressIp) {
            reservedAutoProxyIp = egressIp
            reservedAutoProxyIps.add(reservedAutoProxyIp)
          }
          const candidateId = `gemini-${crypto.randomBytes(12).toString('hex')}`
          const requestedPlatform = normalizeExplicitPlatform(body?.platform)
          const identityPayload = buildNativeIdentity({
            projectRoot: resolvedProjectRoot,
            envId: candidateId,
            outDir: computerDirFor(candidateId),
            ...(requestedPlatform ? { platform: requestedPlatform } : {}),
            boundIp: egressIp,
            requestIp: egressIp,
            proxyGeo,
            explicitGeo,
            fingerprintRev: 1,
            telemetryEnabled: effectiveTelemetry,
            telemetryMode: telemetryModeOf(telemetryOverride),
            account: normalizedImport
              ? {
                  principal_email: normalizedImport.principal_email || null,
                  oauth_client_id: normalizedImport.oauth_client_id || null,
                  tos_accepted:
                    typeof normalizedImport.tos_accepted === 'boolean' ? normalizedImport.tos_accepted : null,
                  is_gcp_tos: typeof normalizedImport.is_gcp_tos === 'boolean' ? normalizedImport.is_gcp_tos : null,
                  has_firebase_id_token: Boolean(normalizedImport.firebase_id_token),
                }
              : {},
          })
          const preGeneratedId = identityPayload ? candidateId : null
          const oauthAccountPayload = formatOAuthAccountForHost(normalizedImport)
          try {
            created = await callHost('create', {
              ...(preGeneratedId ? { id: preGeneratedId } : {}),
              name,
              proxy_id: proxyId,
              proxy_url: proxyUrl,
              ...(egressOptions ? { egress_options: egressOptions } : {}),
              ...(maxConcurrency != null ? { max_concurrency: maxConcurrency } : {}),
              ...(method === 'api_key' ? { auth_method: method, api_key: apiKey } : {}),
              ...(oauthAccountPayload ? { oauth_account: oauthAccountPayload } : {}),
              ...(identityPayload
                ? {
                    computer_profile: identityPayload.profile,
                    system_files: identityPayload.systemFiles,
                  }
                : {}),
              ...(identityPayload || telemetryOverride !== null || effectiveTelemetry !== true
                ? { telemetry_enabled: effectiveTelemetry }
                : {}),
            })
            if (
              requireNativeIdentity &&
              identityPayload &&
              (!created?.computer_profile || typeof created.computer_profile !== 'object')
            ) {
              if (created?.id) {
                try {
                  await callHost('delete', { id: created.id })
                } catch {}
              }
              throw hostError(PROTOCOL_ERROR)
            }
          } catch (err) {
            if (preGeneratedId && identityPayload) {
              try {
                fs.rmSync(computerDirFor(preGeneratedId), { recursive: true, force: true })
              } catch {}
            }
            throw err
          }
        } finally {
          if (reservedAutoProxyId) reservedAutoProxyIds.delete(reservedAutoProxyId)
          if (reservedAutoProxyIp) reservedAutoProxyIps.delete(reservedAutoProxyIp)
          releaseGeminiSeat?.()
        }
        if (telemetryOverride !== null) {
          slotPrefs.patch(created.id, { telemetry_enabled: telemetryOverride })
        }
        if (ownerUserId && geminiOwnersRepo?.setOwner) {
          geminiOwnersRepo.setOwner(created.id, ownerUserId)
        }
        let savedSupplier = null
        if (supplierTagStore?.applyFromBody) {
          try {
            savedSupplier = supplierTagStore.applyFromBody('gemini', created.id, body, {
              fallbackOwnerId: ownerUserId,
              afoMode: afoCfg.enabled,
              defaultSource: afoCfg.enabled ? 'afo' : 'manual',
            })
          } catch {}
        }
        applySupplierDefaultScheduleLevel({
          slotPrefs,
          envId: created.id,
          nextTag: savedSupplier,
          nextOwner: ownerUserId,
          body,
        })
        if (method === 'oauth' && cragSubscription?.ensureEnvironmentSeat) {
          const seat = await cragSubscription
            .ensureEnvironmentSeat(created.id, { env: created })
            .catch(() => ({ bound: false }))
          if (seat.bound) {
            created = await callHost('get', { id: created.id })
          }
        }
        syncGeminiSlotAndLifecycle(created, {
          loaded: true,
          fallbackEmail: normalizedImport?.principal_email || null,
          secretMaterial:
            method === 'api_key' ? apiKey : normalizedImport?.refresh_token || normalizedImport?.access_token || null,
          ownerUserId,
          loadSource:
            method === 'api_key' ? 'gemini_api_key' : normalizedImport ? 'gemini_oauth_import' : 'gemini_create',
          actor: actorFromReq(req),
        })
        geminiScheduler?.invalidateCatalogCache?.()
        await triggerSchedulerSync('gemini_create')
        return ok(toEnvView(created, { ownerUserId, ...(supplierTagStore ? { supplierTag: savedSupplier } : {}) }))
      }
      const match =
        /^\/api\/panel\/gemini\/environments\/([A-Za-z0-9_-]{1,64})(?:\/(authorization|auto-stop\/cancel|concurrency|credential-json|package|disable|enable|refresh|usage|schedulable|prefs|recover|owner|supplier|import|terminal-ticket|fingerprint\/reset|proxy\/probe|proxy|models|test-chat|health|stats|crag-license(?:\/(?:bind|activate|release))?)(?:\/([^/]+))?)?$/.exec(
          pathname,
        )
      if (!match || !validId(match[1])) return fail(404, 'not_found')
      const [, id, action, runId] = match
      if (!action && runId === undefined && req.method === 'GET') {
        const reqUrl = new URL(req.url || pathname, 'http://127.0.0.1')
        const bypass = reqUrl.searchParams.get('refresh') === '1'
        const slotId = canonicalSlotId(id, 'gemini')
        const [hostEnv, billing, initialLcDetail] = await Promise.all([
          callHost('get', { id }),
          indexGeminiBillingAccountsAsync(requestLog, { bypass, envIds: [id] }),
          lifecycleTracker ? lifecycleTracker.getSlotLifecycleDetailAsync?.(slotId) : null,
        ])
        const didBackfill = syncEnvsForRead([hostEnv])
        const lcDetail =
          didBackfill && lifecycleTracker
            ? await lifecycleTracker.getSlotLifecycleDetailAsync?.(slotId)
            : initialLcDetail
        const detailBody = {
          ok: true,
          data: toEnvView(hostEnv, {
            id,
            withProxyReady: true,
            usage: geminiUsageView(billing.byEnvId.get(id)),
            lifetimeAccounts: billing.lifetimeAccounts,
            ...(lcDetail
              ? {
                  credentialLifecycle: lcDetail.credential_lifecycle,
                  credentialAggregate: lcDetail.credential_aggregate,
                  credentialHistory: lcDetail.credential_history,
                }
              : {}),
          }),
        }
        return sendCachedJson(req, res, 200, detailBody)
      }
      if (!action && runId === undefined && req.method === 'PATCH') {
        const body = await readBody(req, 16 * 1024)
        if (!body || typeof body !== 'object' || Array.isArray(body)) {
          return fail(400, 'invalid_request', '无效的配置请求')
        }
        const prefPatch = {}
        if (Object.hasOwn(body, 'name')) {
          const parsedName = parseGeminiDisplayName(body.name)
          if (!parsedName.ok) return fail(400, 'gemini_invalid_name', '环境名称长度不能超过 80 个字符')
          prefPatch.display_name = parsedName.value
        }
        if (Object.hasOwn(body, 'schedule_level')) {
          const parsedLevel = parseGeminiScheduleLevel(body.schedule_level)
          if (!parsedLevel.ok) {
            return fail(400, 'gemini_invalid_schedule_level', '调度优先级必须为 1–10 的整数或自动')
          }
          prefPatch.schedule_level = parsedLevel.value
        }
        if (Object.hasOwn(body, 'weight')) {
          const parsedWeight = parseGeminiWeight(body.weight)
          if (!parsedWeight.ok) {
            return fail(400, 'gemini_invalid_weight', '权重必须为 1–100 的整数或 null')
          }
          prefPatch.weight = parsedWeight.value
        }
        if (Object.hasOwn(body, 'schedulable')) {
          if (typeof body.schedulable !== 'boolean') {
            return fail(400, 'invalid_request', 'schedulable 必须为布尔值')
          }
          prefPatch.schedulable = body.schedulable
        }
        let telemetryChanged = false
        let nextTelemetryOverride = null
        if (Object.hasOwn(body, 'telemetry_enabled')) {
          const parsedTelemetry = parseGeminiTelemetryEnabled(body.telemetry_enabled)
          if (!parsedTelemetry.ok) {
            return fail(400, 'invalid_request', 'telemetry_enabled 必须为布尔值或 null')
          }
          telemetryChanged = true
          nextTelemetryOverride = parsedTelemetry.value
          prefPatch.telemetry_enabled = parsedTelemetry.value
        }
        const hasSubscriptionExpiresAt = Object.hasOwn(body, 'subscription_expires_at')
        if (hasSubscriptionExpiresAt) {
          const parsedSub = parseSubscriptionExpiresAt(body.subscription_expires_at)
          if (!parsedSub.ok) {
            return fail(400, 'invalid_subscription_expires_at', parsedSub.error)
          }
          prefPatch.subscription_expires_at = parsedSub.value
        }
        let maxConcurrency = null
        if (Object.hasOwn(body, 'max_concurrency') && body.max_concurrency !== undefined) {
          maxConcurrency = parseConcurrency(body.max_concurrency)
          if (maxConcurrency == null) {
            return fail(400, 'gemini_invalid_concurrency', HOST_ERRORS.gemini_invalid_concurrency[1])
          }
        }
        let nextOwner = envOwnerOf(id)
        const afoCfg = afoConfig()
        if (Object.hasOwn(body, 'user_id') || Object.hasOwn(body, 'owner_user_id')) {
          const rawOwner = Object.hasOwn(body, 'user_id') ? body.user_id : body.owner_user_id
          nextOwner = rawOwner === null || rawOwner === '' || rawOwner === undefined ? null : normalizeOwnerId(rawOwner)
          if (rawOwner != null && rawOwner !== '' && !nextOwner) {
            return fail(400, 'invalid_request', '无效的租户用户 ID')
          }
          if (nextOwner && !afoCfg.allow_external_owner_ids && panelUsers?.getById && !panelUsers.getById(nextOwner)) {
            return fail(404, 'user_not_found', 'user not found')
          }
        }
        const supplierOptions = {
          fallbackOwnerId: nextOwner,
          afoMode: false,
          defaultSource: afoCfg.enabled ? 'afo' : 'manual',
        }
        // Validate the complete request before any host or metadata mutation.
        try {
          parseSupplierTagInput(body, supplierOptions)
        } catch (err) {
          return fail(err?.status || 400, err?.code || 'invalid_supplier_tag', String(err?.message || err))
        }
        let nextProxyId = null
        if (Object.hasOwn(body, 'proxy_id') && body.proxy_id != null && body.proxy_id !== '') {
          nextProxyId = String(body.proxy_id).trim()
          if (!validId(nextProxyId)) return fail(400, 'gemini_invalid_proxy_id')
        }
        const currentEnv = await callHost('get', { id })
        if (hasSubscriptionExpiresAt) {
          prefPatch.subscription_expires_account = prefPatch.subscription_expires_at
            ? geminiSubscriptionAccountKey(currentEnv)
            : null
        }
        const previousOwner = envOwnerOf(id)
        const previousPrefs = slotPrefs.get(id)
        const previousTag = supplierTagStore?.get?.('gemini', id) || null
        const proxyChanged = nextProxyId != null && currentEnv.proxy_id !== nextProxyId
        let proxyPayload = null
        let syncedNetwork = null
        let syncComputerDir = null
        let syncEgressIp = null
        let syncProxyGeo = null
        let backfilledIdentity = null
        let releaseProxySeat = null
        if (proxyChanged) {
          const pool = proxyPool()
          const proxyUrl = proxyFor(pool, nextProxyId, { ownerUserId: nextOwner, forBinding: true })
          const egressOptions = proxyEgressOptionsFor(pool, nextProxyId, { ownerUserId: nextOwner })
          releaseProxySeat = await holdGeminiSeat(nextProxyId, id)
          const existingProfile = currentEnv.computer_profile || readIdentityProfileFn(computerDirFor(id))
          if (existingProfile) {
            const { proxyGeo, egressIp } = await resolveProxyGeoAndIp(pool, nextProxyId, {
              ownerUserId: nextOwner,
              explicitIp: normalizeExplicitIp(body?.egress_ip ?? body?.request_ip_address),
              autoDetect: true,
            })
            syncProxyGeo = proxyGeo
            syncEgressIp = egressIp
            const envComputerDir = computerDirFor(id)
            syncComputerDir = fs.existsSync(envComputerDir) ? envComputerDir : null
            syncedNetwork = syncIdentityNetworkFn({
              computerDir: syncComputerDir,
              existingProfile,
              requestIp: egressIp,
              proxyGeo,
              explicitGeo: normalizeExplicitGeo(body?.geo),
              fallbackSeed: id,
              persist: false,
            })
          } else if (requireNativeIdentity) {
            if (!canBuildNativeIdentity()) throw hostError('gemini_computer_unavailable', 503)
            const { proxyGeo, egressIp } = await resolveProxyGeoAndIp(pool, nextProxyId, {
              ownerUserId: nextOwner,
              explicitIp: normalizeExplicitIp(body?.egress_ip ?? body?.request_ip_address),
              autoDetect: true,
            })
            const effectiveTel = resolveEffectiveTelemetryEnabled(
              telemetryChanged ? nextTelemetryOverride : previousPrefs.telemetry_enabled,
              slotPrefs.getConfig(),
            )
            backfilledIdentity = buildNativeIdentity({
              projectRoot: resolvedProjectRoot,
              envId: id,
              outDir: computerDirFor(id),
              boundIp: egressIp,
              requestIp: egressIp,
              proxyGeo,
              explicitGeo: normalizeExplicitGeo(body?.geo),
              fingerprintRev: 1,
              telemetryEnabled: effectiveTel,
              telemetryMode: telemetryModeOf(
                telemetryChanged ? nextTelemetryOverride : previousPrefs.telemetry_enabled,
              ),
              account: currentEnv.account || {},
            })
          }
          const identitySync = syncedNetwork || backfilledIdentity
          proxyPayload = {
            id,
            previous_proxy_id: currentEnv.proxy_id,
            proxy_id: nextProxyId,
            proxy_url: proxyUrl,
            ...(egressOptions ? { egress_options: egressOptions } : {}),
            ...(identitySync
              ? {
                  computer_profile: identitySync.profile,
                  system_files: identitySync.systemFiles,
                }
              : {}),
          }
        }
        const globalCfg = slotPrefs.getConfig()
        const prevEffectiveTelemetry = resolveEffectiveTelemetryEnabled(previousPrefs.telemetry_enabled, globalCfg)
        const nextEffectiveTelemetry = telemetryChanged
          ? resolveEffectiveTelemetryEnabled(nextTelemetryOverride, globalCfg)
          : prevEffectiveTelemetry
        let hostEnv = currentEnv
        let proxyAttempted = false
        let concurrencyAttempted = false
        let telemetryAttempted = false
        let metadataAttempted = false
        if (proxyChanged || maxConcurrency != null) slotPrefs.patch(id, { schedulable: false })
        try {
          if (proxyPayload) {
            proxyAttempted = true
            hostEnv = await callHost('proxy-bind', proxyPayload)
            releaseProxySeat?.()
          }
          if (maxConcurrency != null) {
            concurrencyAttempted = true
            hostEnv = await callHost('concurrency-set', { id, max_concurrency: maxConcurrency })
          }
          if (telemetryChanged) {
            telemetryAttempted = true
            hostEnv = await callHost('telemetry-set', {
              id,
              telemetry_enabled: nextEffectiveTelemetry,
              telemetry_mode: telemetryModeOf(nextTelemetryOverride),
            })
          }
          metadataAttempted = true
          supplierTagStore?.applyFromBody?.('gemini', id, body, supplierOptions)
          slotPrefs.patch(id, {
            ...previousPrefs,
            unschedulable: slotPrefs.get(id).unschedulable,
            ...(proxyChanged || prefPatch.schedulable === true ? { unschedulable: null } : {}),
            ...prefPatch,
          })
          if (Object.hasOwn(body, 'user_id') || Object.hasOwn(body, 'owner_user_id')) {
            if (nextOwner) geminiOwnersRepo?.setOwner?.(id, nextOwner)
            else geminiOwnersRepo?.remove?.(id)
          }
          applySupplierDefaultScheduleLevel({
            slotPrefs,
            envId: id,
            previousTag,
            previousOwner,
            nextTag: supplierTagStore?.get?.('gemini', id) || null,
            nextOwner,
            body,
          })
          if (syncedNetwork && syncComputerDir) {
            try {
              syncIdentityNetworkFn({
                computerDir: syncComputerDir,
                existingProfile: syncedNetwork.profile,
                requestIp: syncEgressIp,
                proxyGeo: syncProxyGeo,
                explicitGeo: normalizeExplicitGeo(body?.geo),
                fallbackSeed: id,
                persist: true,
              })
            } catch {}
          }
        } catch (err) {
          // A transport error may arrive after the host applied a change. Restore
          // the old configuration, and keep the account off if that is uncertain.
          slotPrefs.patch(id, { schedulable: false })
          let restored = true
          if (proxyAttempted) {
            try {
              await callHost('proxy-bind', {
                id,
                previous_proxy_id: nextProxyId,
                ...boundProxy(proxyPool, currentEnv, { ownerUserId: previousOwner, forBinding: true }),
              })
            } catch {
              restored = false
            }
          }
          if (backfilledIdentity) {
            try {
              fs.rmSync(computerDirFor(id), { recursive: true, force: true })
            } catch {}
          }
          if (concurrencyAttempted) {
            try {
              if (parseConcurrency(currentEnv.max_concurrency) == null) throw err
              await callHost('concurrency-set', { id, max_concurrency: currentEnv.max_concurrency })
            } catch {
              restored = false
            }
          }
          if (telemetryAttempted) {
            try {
              await callHost('telemetry-set', {
                id,
                telemetry_enabled: prevEffectiveTelemetry,
                telemetry_mode: telemetryModeOf(previousPrefs.telemetry_enabled),
              })
            } catch {
              restored = false
            }
          }
          if (metadataAttempted) {
            try {
              if (previousOwner) geminiOwnersRepo?.setOwner?.(id, previousOwner)
              else geminiOwnersRepo?.remove?.(id)
              if (previousTag) supplierTagStore?.set?.('gemini', id, previousTag)
              else supplierTagStore?.remove?.('gemini', id)
            } catch {
              restored = false
            }
          }
          slotPrefs.patch(id, {
            ...previousPrefs,
            unschedulable: slotPrefs.get(id).unschedulable,
            ...(!restored ? { schedulable: false } : {}),
          })
          geminiScheduler?.invalidateCatalogCache?.()
          throw err
        }
        if (prefPatch.schedulable === true) {
          await geminiScheduler?.clearPermanentBan?.(id)
        }
        if (Object.hasOwn(prefPatch, 'display_name')) {
          try {
            slotRegistry?.syncSlotMetadata?.({
              rawId: id,
              provider: 'gemini',
              displayName: prefPatch.display_name || hostEnv?.name || null,
            })
          } catch {}
        }
        if (Object.hasOwn(prefPatch, 'schedulable')) {
          try {
            const prefNow = slotPrefs.resolved(id)
            const healthy = prefNow.schedulable !== false && !prefNow.unschedulable
            lifecycleTracker?.onCredentialStateChange?.({
              slotId: canonicalSlotId(id, 'gemini'),
              provider: 'gemini',
              isHealthy: healthy,
              state: healthy ? 'authorized' : 'disabled',
            })
          } catch {}
        }
        geminiScheduler?.invalidateCatalogCache?.()
        await triggerSchedulerSync('gemini_patch')
        return ok(toEnvView(hostEnv, { id, ownerUserId: nextOwner }))
      }
      if (action === 'supplier') {
        if (runId !== undefined || !['PATCH', 'PUT'].includes(req.method)) return fail(404, 'not_found')
        const body = await readBody(req, 16 * 1024)
        if (!body || typeof body !== 'object' || Array.isArray(body)) {
          return fail(400, 'invalid_json', 'Request body must be a JSON object')
        }
        const existingEnv = await readEnvironment(callHost, id)
        const afoCfg = afoConfig()
        let nextOwner = envOwnerOf(id)
        if (Object.hasOwn(body, 'user_id') || Object.hasOwn(body, 'owner_user_id')) {
          const rawOwner = Object.hasOwn(body, 'user_id') ? body.user_id : body.owner_user_id
          nextOwner = rawOwner === null || rawOwner === '' || rawOwner === undefined ? null : normalizeOwnerId(rawOwner)
          if (rawOwner != null && rawOwner !== '' && !nextOwner) {
            return fail(400, 'invalid_request', '无效的租户用户 ID')
          }
          if (nextOwner && !afoCfg.allow_external_owner_ids && panelUsers?.getById && !panelUsers.getById(nextOwner)) {
            return fail(404, 'user_not_found', 'user not found')
          }
        }
        const previousOwner = envOwnerOf(id)
        const previousTag = supplierTagStore?.get?.('gemini', id) || null
        let savedTag = null
        if (supplierTagStore?.applyFromBody) {
          try {
            savedTag = supplierTagStore.applyFromBody('gemini', id, body, {
              fallbackOwnerId: nextOwner,
              afoMode: false,
              defaultSource: afoCfg.enabled ? 'afo' : 'manual',
            })
          } catch (err) {
            return fail(err?.status || 400, err?.code || 'invalid_supplier_tag', String(err?.message || err))
          }
        }
        if (Object.hasOwn(body, 'user_id') || Object.hasOwn(body, 'owner_user_id')) {
          if (nextOwner) geminiOwnersRepo?.setOwner?.(id, nextOwner)
          else geminiOwnersRepo?.remove?.(id)
        }
        applySupplierDefaultScheduleLevel({
          slotPrefs,
          envId: id,
          previousTag,
          previousOwner,
          nextTag: savedTag,
          nextOwner,
          body,
        })
        const view = toEnvView(existingEnv, { id, ownerUserId: nextOwner, supplierTag: savedTag })
        return ok({
          id,
          ...attachSupplierFields({}, savedTag),
          owner_user_id: nextOwner,
          environment: view,
        })
      }
      if (action === 'import') {
        if (runId !== undefined || req.method !== 'POST') return fail(404, 'not_found')
        const body = await readBody(req, 64 * 1024)
        if (!body || typeof body !== 'object' || Array.isArray(body)) {
          return fail(400, 'invalid_json', 'Request body must be a JSON object')
        }
        const method = body.auth_method ?? (body.api_key ? 'api_key' : 'oauth')
        if (!['oauth', 'api_key'].includes(method)) {
          return fail(400, 'gemini_invalid_environment')
        }
        const apiKey = typeof body.api_key === 'string' ? body.api_key.trim() : ''
        if ((method === 'api_key' && !API_KEY.test(apiKey)) || (method === 'oauth' && body.api_key != null)) {
          return fail(400, 'gemini_invalid_api_key', '请提供有效格式的 Gemini API Key')
        }
        const imported = method === 'oauth' ? extractGeminiOAuthImportCandidate(body, { fallbackToBody: true }) : null
        const accountIndex = body.oauth_account_index !== undefined ? body.oauth_account_index : 0
        const normalizedImport = method === 'oauth' ? normalizeGeminiOAuthImport(imported, { accountIndex }) : null
        if (method === 'oauth' && !normalizedImport) {
          return fail(400, 'gemini_oauth_import_invalid', HOST_ERRORS.gemini_oauth_import_invalid[1])
        }
        const hasRequestedProxyId =
          Object.hasOwn(body, 'proxy_id') &&
          body.proxy_id !== null &&
          body.proxy_id !== undefined &&
          String(body.proxy_id).trim() !== ''
        if (hasRequestedProxyId && (typeof body.proxy_id !== 'string' || !validId(body.proxy_id.trim()))) {
          return fail(400, 'gemini_invalid_proxy_id')
        }
        const existingEnv = await readEnvironment(callHost, id)
        const prevOwner = envOwnerOf(id)
        const prevPref = slotPrefs.get(id)
        const prevTag = supplierTagStore?.get?.('gemini', id) || null
        const targetProxyId = hasRequestedProxyId ? body.proxy_id.trim() : existingEnv.proxy_id
        const proxyChanged = targetProxyId !== existingEnv.proxy_id
        const pool = proxyPool()
        const proxyUrl = proxyFor(pool, targetProxyId, { ownerUserId: prevOwner, forBinding: proxyChanged })
        const egressOptions = proxyEgressOptionsFor(pool, targetProxyId, { ownerUserId: prevOwner })
        let importTelemetryOverride = prevPref?.telemetry_enabled ?? null
        if (Object.hasOwn(body, 'telemetry_enabled')) {
          const parsedTelemetry = parseGeminiTelemetryEnabled(body.telemetry_enabled)
          if (!parsedTelemetry.ok) {
            return fail(400, 'invalid_request', 'telemetry_enabled 必须为布尔值或 null')
          }
          importTelemetryOverride = parsedTelemetry.value
        }
        const effectiveTelemetry = resolveEffectiveTelemetryEnabled(importTelemetryOverride, slotPrefs.getConfig())
        // Re-importing onto the row the environment already uses never counts against it.
        let releaseImportSeat = proxyChanged ? await holdGeminiSeat(targetProxyId, id) : null
        const existingEgressIp = !proxyChanged
          ? normalizeExplicitIp(existingEnv?.computer_profile?.egress?.request_ip_address) ||
            normalizeExplicitIp(existingEnv?.computer_profile?.egress?.bound_ip)
          : null
        const existingGeo = !proxyChanged ? normalizeExplicitGeo(existingEnv?.computer_profile?.egress?.geo) : null
        const importPlatform =
          normalizeExplicitPlatform(body?.platform) ||
          normalizeExplicitPlatform(existingEnv?.computer_profile?.platform)
        let created
        try {
          const { proxyGeo, egressIp } = await resolveProxyGeoAndIp(pool, targetProxyId, {
            ownerUserId: prevOwner,
            explicitIp: normalizeExplicitIp(body?.egress_ip ?? body?.request_ip_address) || existingEgressIp,
            autoDetect: true,
          })
          const candidateId = `gemini-${crypto.randomBytes(12).toString('hex')}`
          const identityPayload = buildNativeIdentity({
            projectRoot: resolvedProjectRoot,
            envId: candidateId,
            outDir: computerDirFor(candidateId),
            ...(importPlatform ? { platform: importPlatform } : {}),
            boundIp: egressIp,
            requestIp: egressIp,
            proxyGeo,
            explicitGeo: normalizeExplicitGeo(body?.geo) || existingGeo,
            fingerprintRev: 1,
            telemetryEnabled: effectiveTelemetry,
            telemetryMode: telemetryModeOf(importTelemetryOverride),
            account: normalizedImport
              ? {
                  principal_email: normalizedImport.principal_email || null,
                  oauth_client_id: normalizedImport.oauth_client_id || null,
                  tos_accepted:
                    typeof normalizedImport.tos_accepted === 'boolean' ? normalizedImport.tos_accepted : null,
                  is_gcp_tos: typeof normalizedImport.is_gcp_tos === 'boolean' ? normalizedImport.is_gcp_tos : null,
                  has_firebase_id_token: Boolean(normalizedImport.firebase_id_token),
                }
              : {},
          })
          const preGeneratedId = identityPayload ? candidateId : null
          const oauthAccountPayload = formatOAuthAccountForHost(normalizedImport)
          // Create replacement environment first so the existing environment stays intact if validation fails.
          try {
            created = await callHost('create', {
              ...(preGeneratedId ? { id: preGeneratedId } : {}),
              name:
                (typeof body.name === 'string' && body.name.trim().slice(0, 80)) ||
                existingEnv.name ||
                prevPref?.display_name ||
                id,
              proxy_id: targetProxyId,
              proxy_url: proxyUrl,
              ...(egressOptions ? { egress_options: egressOptions } : {}),
              ...(parseConcurrency(existingEnv.max_concurrency) != null
                ? { max_concurrency: existingEnv.max_concurrency }
                : {}),
              ...(method === 'api_key' ? { auth_method: 'api_key', api_key: apiKey } : {}),
              ...(oauthAccountPayload ? { oauth_account: oauthAccountPayload } : {}),
              ...(identityPayload
                ? {
                    computer_profile: identityPayload.profile,
                    system_files: identityPayload.systemFiles,
                  }
                : {}),
              ...(identityPayload || importTelemetryOverride !== null || effectiveTelemetry !== true
                ? { telemetry_enabled: effectiveTelemetry }
                : {}),
            })
            if (
              requireNativeIdentity &&
              identityPayload &&
              (!created?.computer_profile || typeof created.computer_profile !== 'object')
            ) {
              if (created?.id) {
                try {
                  await callHost('delete', { id: created.id })
                } catch {}
              }
              throw hostError(PROTOCOL_ERROR)
            }
          } catch (err) {
            if (preGeneratedId && identityPayload) {
              try {
                fs.rmSync(computerDirFor(preGeneratedId), { recursive: true, force: true })
              } catch {}
            }
            throw err
          }
        } finally {
          // Always release the pending seat on success (host now lists replacement) or failure.
          releaseImportSeat?.()
          releaseImportSeat = null
        }
        const prevSlotIdent = slotRegistry?.resolveSlotIdentity?.(id) || null
        const carry = {
          schedulable: prevPref?.schedulable !== false,
          schedule_level: prevPref?.schedule_level ?? null,
          display_name: prevPref?.display_name ?? null,
          slot_code: prevPref?.slot_code ?? prevSlotIdent?.slot_code ?? null,
          slot_seq: prevPref?.slot_seq ?? prevSlotIdent?.slot_seq ?? null,
          telemetry_enabled: importTelemetryOverride,
          subscription_expires_at: null,
        }
        const importedEmail = geminiEmailOf(created) || normalizedImport?.principal_email || null
        const importedSecret =
          method === 'api_key' ? apiKey : normalizedImport?.refresh_token || normalizedImport?.access_token || null
        const importActor = actorFromReq(req)
        // Cancel pending auto_stop BEFORE removing old slotPrefs so audit event is recorded.
        cancelPendingGeminiAutoStop(id, {
          actor: importActor,
          reason: 'credential_reimport',
          email: importedEmail,
          ownerUserId: prevOwner,
          clear: true,
        })
        if (created.id !== id) {
          let releaseAttempted = false
          try {
            // The replacement must not be admitted until the old host resource
            // is gone. Keep its owner and off switch if compensation also fails.
            slotPrefs.patch(created.id, { ...carry, schedulable: false })
            if (prevOwner) geminiOwnersRepo?.setOwner?.(created.id, prevOwner)
            if (prevTag) supplierTagStore?.set?.('gemini', created.id, prevTag)
            if (existingEnv.auth_method !== 'api_key' && cragSubscription?.releaseEnvironment) {
              releaseAttempted = true
              await cragSubscription.releaseEnvironment(id, { ignoreMissing: true })
            }
            await callHost('delete', { id })
          } catch (err) {
            let replacementDeleted = false
            try {
              // A lost delete response is ambiguous. Do not discard the only
              // remaining copy unless the old environment is confirmed present.
              const remaining = await callHost('get', { id })
              if (remaining?.id === id) {
                await callHost('delete', { id: created.id })
                replacementDeleted = true
              }
            } catch {}
            if (replacementDeleted) {
              try {
                fs.rmSync(computerDirFor(created.id), { recursive: true, force: true })
              } catch {}
              geminiOwnersRepo?.remove?.(created.id)
              slotPrefs.remove(created.id)
              supplierTagStore?.remove?.('gemini', created.id)
              await clearSchedulerRestriction(created.id)
            }
            if (releaseAttempted && cragSubscription?.ensureEnvironmentSeat) {
              // Re-read host state: the pre-release snapshot still has a valid
              // license and would suppress binding, or the old env may be gone.
              await cragSubscription.ensureEnvironmentSeat(id).catch(() => null)
            }
            geminiScheduler?.invalidateCatalogCache?.()
            throw err
          }
          try {
            fs.rmSync(computerDirFor(id), { recursive: true, force: true })
          } catch {}
          geminiOwnersRepo?.remove?.(id)
          slotPrefs.remove(id)
          supplierTagStore?.remove?.('gemini', id)
          await clearSchedulerRestriction(id)
        }
        slotPrefs.patch(created.id, carry)
        if (method === 'oauth' && cragSubscription?.ensureEnvironmentSeat) {
          const seat = await cragSubscription
            .ensureEnvironmentSeat(created.id, { env: created })
            .catch(() => ({ bound: false }))
          if (seat.bound) {
            created = await callHost('get', { id: created.id })
          }
        }
        if (created.id !== id) {
          try {
            const migrated = slotRegistry?.migrateGeminiSlot?.({
              oldRawId: id,
              newRawId: created.id,
              email: importedEmail,
              displayName: carry.display_name || created.name || null,
            })
            const migratedCode = migrated?.newSlot?.slot_code || carry.slot_code || null
            const migratedSeq =
              (Number.isSafeInteger(migrated?.newSlot?.slot_seq) && migrated.newSlot.slot_seq >= 1
                ? migrated.newSlot.slot_seq
                : null) ??
              carry.slot_seq ??
              null
            if (
              (migratedCode && carry.slot_code !== migratedCode) ||
              (migratedSeq != null && carry.slot_seq !== migratedSeq)
            ) {
              slotPrefs.patch(created.id, {
                ...(migratedCode ? { slot_code: migratedCode } : {}),
                ...(migratedSeq != null ? { slot_seq: migratedSeq } : {}),
              })
            }
            lifecycleTracker?.onGeminiMigrated?.({
              oldRawId: id,
              newRawId: created.id,
              credentialKey: geminiCredentialKeyOf(created, {
                fallbackEmail: importedEmail,
                secretMaterial: importedSecret,
              }),
              email: importedEmail,
              externalAccountId: created.account?.project_id || null,
              authMethod: method,
              slotCode: migratedCode,
            })
          } catch {}
        } else {
          await clearSchedulerRestriction(id, { credentialReplaced: true })
          syncGeminiSlotAndLifecycle(created, {
            loaded: true,
            fallbackEmail: importedEmail,
            secretMaterial: importedSecret,
            ownerUserId: prevOwner,
            loadSource: method === 'api_key' ? 'gemini_api_key_reimport' : 'gemini_oauth_reimport',
            actor: importActor,
          })
        }
        geminiScheduler?.invalidateCatalogCache?.()
        await triggerSchedulerSync('gemini_import')
        return ok({
          ...toEnvView(created, { ownerUserId: prevOwner }),
          replaced_id: id,
        })
      }
      if (action === 'auto-stop/cancel') {
        if (runId !== undefined || req.method !== 'POST') return fail(404, 'not_found')
        const ident = panelIdentity(req)
        const envOwner = normalizeOwnerId(envOwnerOf(id))
        if (ident.role === 'user') {
          const reqOwner = normalizeOwnerId(req.panelUserId || req.auth?.userId)
          if (!reqOwner || envOwner !== reqOwner) {
            return fail(404, 'gemini_environment_not_found', 'Gemini 环境不存在')
          }
        }
        let envEmail = null
        try {
          const env = await callHost('get', { id })
          envEmail = geminiEmailOf(env)
        } catch (err) {
          if (err?.code === 'gemini_environment_not_found' || err?.status === 404) {
            return fail(404, 'gemini_environment_not_found', 'Gemini 环境不存在')
          }
        }
        const resCancel = cancelPendingGeminiAutoStop(id, {
          actor: actorFromReq(req),
          reason: 'operator_cancel',
          email: envEmail,
          ownerUserId: envOwner,
          clear: false,
        })
        return ok({
          cancelled: Boolean(resCancel?.cancelled),
          auto_stop: summarizeAutoStop(resCancel?.auto_stop, now()),
        })
      }
      if (action === 'schedulable') {
        if (runId !== undefined || req.method !== 'POST') return fail(404, 'not_found')
        const body = await readBody(req, 1024)
        if (typeof body?.schedulable !== 'boolean') {
          return fail(400, 'invalid_request', 'schedulable 必须为布尔值')
        }
        if (body.schedulable) {
          cancelPendingGeminiAutoStop(id, {
            actor: actorFromReq(req),
            reason: 'schedule_reopened',
            clear: true,
          })
        }
        const saved = slotPrefs.patch(id, { schedulable: body.schedulable })
        if (body.schedulable) {
          await geminiScheduler?.clearPermanentBan?.(id)
        }
        try {
          const slotId = canonicalSlotId(id, 'gemini')
          const healthy = saved.schedulable !== false && !saved.unschedulable
          if (
            healthy &&
            lifecycleTracker &&
            !lifecycleTracker.getSlotLifecycleSummary?.(slotId) &&
            typeof lifecycleTracker.onCredentialLoaded === 'function'
          ) {
            const hostEnv = await callHost('get', { id }).catch(() => null)
            if (hostEnv && isGeminiEnvCredentialHealthy(hostEnv)) {
              syncGeminiSlotAndLifecycle(hostEnv, {
                loaded: true,
                loadSource: 'schedule_reopened',
                actor: actorFromReq(req),
              })
            }
          }
          lifecycleTracker?.onCredentialStateChange?.({
            slotId,
            provider: 'gemini',
            isHealthy: healthy,
            state: healthy ? 'authorized' : 'disabled',
          })
        } catch {}
        geminiScheduler?.invalidateCatalogCache?.()
        await triggerSchedulerSync('gemini_schedulable')
        return ok({ id, ...saved })
      }
      if (action === 'prefs') {
        if (runId !== undefined || req.method !== 'PATCH') return fail(404, 'not_found')
        const body = await readBody(req, 4096)
        if (!body || typeof body !== 'object' || Array.isArray(body)) {
          return fail(400, 'invalid_request', '无效的配置请求')
        }
        const prefPatch = {}
        if (Object.hasOwn(body, 'name')) {
          const parsedName = parseGeminiDisplayName(body.name)
          if (!parsedName.ok) return fail(400, 'gemini_invalid_name', '环境名称长度不能超过 80 个字符')
          prefPatch.display_name = parsedName.value
        }
        if (Object.hasOwn(body, 'schedule_level')) {
          const parsedLevel = parseGeminiScheduleLevel(body.schedule_level)
          if (!parsedLevel.ok) {
            return fail(400, 'gemini_invalid_schedule_level', '调度优先级必须为 1–10 的整数或自动')
          }
          prefPatch.schedule_level = parsedLevel.value
        }
        if (Object.hasOwn(body, 'weight')) {
          const parsedWeight = parseGeminiWeight(body.weight)
          if (!parsedWeight.ok) {
            return fail(400, 'gemini_invalid_weight', '权重必须为 1–100 的整数或 null')
          }
          prefPatch.weight = parsedWeight.value
        }
        if (Object.hasOwn(body, 'schedulable')) {
          if (typeof body.schedulable !== 'boolean') {
            return fail(400, 'invalid_request', 'schedulable 必须为布尔值')
          }
          prefPatch.schedulable = body.schedulable
        }
        let telemetryChanged = false
        let nextTelemetryOverride = null
        if (Object.hasOwn(body, 'telemetry_enabled')) {
          const parsedTelemetry = parseGeminiTelemetryEnabled(body.telemetry_enabled)
          if (!parsedTelemetry.ok) {
            return fail(400, 'invalid_request', 'telemetry_enabled 必须为布尔值或 null')
          }
          telemetryChanged = true
          nextTelemetryOverride = parsedTelemetry.value
          prefPatch.telemetry_enabled = parsedTelemetry.value
        }
        const hasSubscriptionExpiresAt = Object.hasOwn(body, 'subscription_expires_at')
        if (hasSubscriptionExpiresAt) {
          const parsedSub = parseSubscriptionExpiresAt(body.subscription_expires_at)
          if (!parsedSub.ok) {
            return fail(400, 'invalid_subscription_expires_at', parsedSub.error)
          }
          prefPatch.subscription_expires_at = parsedSub.value
        }
        let maxConcurrency = null
        if (Object.hasOwn(body, 'max_concurrency') && body.max_concurrency !== undefined) {
          maxConcurrency = parseConcurrency(body.max_concurrency)
          if (maxConcurrency == null) {
            return fail(400, 'gemini_invalid_concurrency', HOST_ERRORS.gemini_invalid_concurrency[1])
          }
        }
        let hostEnv = null
        if (maxConcurrency != null) {
          hostEnv = await callHost('concurrency-set', { id, max_concurrency: maxConcurrency })
        }
        if (telemetryChanged) {
          const nextEffectiveTelemetry = resolveEffectiveTelemetryEnabled(nextTelemetryOverride, slotPrefs.getConfig())
          hostEnv = await callHost('telemetry-set', {
            id,
            telemetry_enabled: nextEffectiveTelemetry,
            telemetry_mode: telemetryModeOf(nextTelemetryOverride),
          })
        }
        if (!hostEnv) {
          hostEnv = await callHost('get', { id })
        }
        if (hasSubscriptionExpiresAt) {
          prefPatch.subscription_expires_account = prefPatch.subscription_expires_at
            ? geminiSubscriptionAccountKey(hostEnv)
            : null
        }
        if (Object.keys(prefPatch).length > 0) {
          if (prefPatch.schedulable === true) {
            cancelPendingGeminiAutoStop(id, {
              actor: actorFromReq(req),
              reason: 'schedule_reopened',
              clear: true,
            })
          }
          slotPrefs.patch(id, prefPatch)
          if (prefPatch.schedulable === true) {
            await geminiScheduler?.clearPermanentBan?.(id)
          }
          if (Object.hasOwn(prefPatch, 'display_name')) {
            try {
              slotRegistry?.syncSlotMetadata?.({
                rawId: id,
                provider: 'gemini',
                displayName: prefPatch.display_name || hostEnv?.name || null,
              })
            } catch {}
          }
          if (Object.hasOwn(prefPatch, 'schedulable')) {
            try {
              const prefNow = slotPrefs.resolved(id)
              const healthy = prefNow.schedulable !== false && !prefNow.unschedulable
              lifecycleTracker?.onCredentialStateChange?.({
                slotId: canonicalSlotId(id, 'gemini'),
                provider: 'gemini',
                isHealthy: healthy,
                state: healthy ? 'authorized' : 'disabled',
              })
            } catch {}
          }
        }
        geminiScheduler?.invalidateCatalogCache?.()
        await triggerSchedulerSync('gemini_prefs')
        return ok(toEnvView(hostEnv, { id }))
      }
      if (action === 'recover') {
        if (runId !== undefined || req.method !== 'POST') return fail(404, 'not_found')
        const body = await readBody(req, 4096).catch(() => ({}))
        const clearBan = Boolean(body?.clear_ban)
        const actor = actorFromReq(req)
        if (!(await clearSchedulerRestriction(id, { clearBan }))) return unrestFailed()
        cancelPendingGeminiAutoStop(id, {
          actor,
          reason: 'manual_recover',
          clear: true,
        })
        slotPrefs.clearUnschedulable(id)
        try {
          await callHost('clear-eligibility', { id, verified: false })
        } catch {}
        try {
          const slotId = canonicalSlotId(id, 'gemini')
          if (
            lifecycleTracker &&
            !lifecycleTracker.getSlotLifecycleSummary?.(slotId) &&
            typeof lifecycleTracker.onCredentialLoaded === 'function'
          ) {
            const hostEnv = await callHost('get', { id }).catch(() => null)
            if (hostEnv && isGeminiEnvCredentialHealthy(hostEnv)) {
              syncGeminiSlotAndLifecycle(hostEnv, {
                loaded: true,
                loadSource: 'manual_recover',
                actor,
              })
            }
          }
        } catch {}
        geminiScheduler?.invalidateCatalogCache?.()
        await triggerSchedulerSync('gemini_recover')
        return ok({ id, cleared: true })
      }
      if (action === 'owner') {
        if (runId !== undefined || req.method !== 'PATCH') return fail(404, 'not_found')
        const body = await readBody(req, 4096)
        const raw = Object.hasOwn(body || {}, 'user_id') ? body.user_id : body?.owner_user_id
        const nextOwner = raw === null || raw === '' || raw === undefined ? null : normalizeOwnerId(raw)
        if (raw != null && raw !== '' && !nextOwner) {
          return fail(400, 'invalid_request', '无效的租户用户 ID')
        }
        if (
          nextOwner &&
          !afoConfig().allow_external_owner_ids &&
          panelUsers?.getById &&
          !panelUsers.getById(nextOwner)
        ) {
          return fail(404, 'user_not_found', 'user not found')
        }
        if (nextOwner) geminiOwnersRepo?.setOwner?.(id, nextOwner)
        else geminiOwnersRepo?.remove?.(id)
        await triggerSchedulerSync('gemini_owner')
        return ok({ id, owner_user_id: nextOwner })
      }
      if (action === 'health') {
        if (runId !== undefined || req.method !== 'GET') return fail(404, 'not_found')
        if (!requestLog?.healthBuckets) return fail(503, 'request_log_unavailable', 'request log unavailable')
        const reqUrl = new URL(req.url || pathname, 'http://127.0.0.1')
        const range = reqUrl.searchParams.get('range') === '7d' ? '7d' : '24h'
        const shape = range === '7d' ? { slots: 84, slotMin: 120 } : { slots: 48, slotMin: 30 }
        const vmId = `gemini:${id}`
        const now = Date.now()
        const start = new Date(now - shape.slots * shape.slotMin * 60_000).toISOString()
        const buckets = requestLog.healthBuckets({ now, vmId, ...shape }).get(vmId) || null
        return ok({
          range,
          slot_min: shape.slotMin,
          start,
          buckets,
          top_errors: requestLog.topErrors?.({ vmId, since: start }) || [],
        })
      }
      if (action === 'stats') {
        if (runId !== undefined || req.method !== 'GET') return fail(404, 'not_found')
        if (!requestLog) return fail(503, 'request_log_unavailable', 'request log unavailable')
        const vmId = `gemini:${id}`
        const [{ byEnvId: billingByEnvId }, lcDetail] = await Promise.all([
          indexGeminiBillingAccountsAsync(requestLog, { envIds: [id] }),
          lifecycleTracker ? lifecycleTracker.getSlotLifecycleDetailAsync?.(vmId) : null,
        ])
        const cost = billingByEnvId.get(id) || null
        let byModel = []
        let usageStats = null
        try {
          byModel = requestLog.costByModel?.({ vmId }) || []
        } catch {}
        try {
          usageStats = requestLog.vmUsageStats?.({ vmId, days: 30 }) || null
        } catch {}
        return ok({
          billing: {
            by_model: byModel,
            usage_stats: usageStats,
            window_5h: geminiPeriodView(cost?.window_5h),
            window_7d: geminiPeriodView(cost?.window_7d),
            prev_window_5h: null,
            prev_window_7d: null,
            window_5h_projection: null,
          },
          ...(lcDetail
            ? {
                credential_lifecycle: lcDetail.credential_lifecycle,
                credential_aggregate: lcDetail.credential_aggregate,
                credential_history: lcDetail.credential_history,
              }
            : {}),
        })
      }
      if (action?.startsWith('crag-license')) {
        if (runId !== undefined) return fail(404, 'not_found')
        if (!cragSubscription) return fail(503, 'license_unconfigured', GEMINI_LICENSE_MESSAGES.license_unconfigured)
        if (req.method === 'GET' && action === 'crag-license') {
          return ok(await cragSubscription.environmentStatus(id))
        }
        if (req.method === 'POST' && action === 'crag-license/bind') {
          const out = await cragSubscription.bindEnvironment(id)
          geminiScheduler?.invalidateCatalogCache?.()
          return ok(out)
        }
        if (req.method === 'POST' && action === 'crag-license/activate') {
          const body = await readBody(req, 16384)
          const out = await cragSubscription.activateEnvironment(id, body?.code)
          geminiScheduler?.invalidateCatalogCache?.()
          return ok(out)
        }
        if (req.method === 'POST' && action === 'crag-license/release') {
          const out = await cragSubscription.releaseEnvironment(id)
          geminiScheduler?.invalidateCatalogCache?.()
          return ok(out)
        }
        return fail(404, 'not_found')
      }
      if (runId !== undefined) {
        if (action !== 'test-chat' || !['GET', 'DELETE'].includes(req.method)) return fail(404, 'not_found')
        if (!validRunId(runId)) return fail(400, 'gemini_invalid_run_id')
        pruneExpiredPanelTestRuns()
        const localRun = panelTestRuns.get(id)
        if (localRun && localRun.id === runId) {
          if (req.method === 'GET') {
            if (localRun.state === 'completed' && !localRun.cancelled) {
              if (localRun._recoveryPromise) {
                await Promise.race([
                  localRun._recoveryPromise.catch(() => {}),
                  new Promise((resolve) => {
                    const t = setTimeout(resolve, 6_000)
                    t.unref?.()
                  }),
                ])
              }
              if (!localRun._refreshOnCompletePromise) {
                localRun._refreshOnCompletePromise = (async () => {
                  try {
                    const envNow = await callHost('get', { id }).catch(() => null)
                    if (!envNow || typeof envNow !== 'object' || envNow.auth_state !== 'authorized') return
                    const ownerUserId = envOwnerOf(id)
                    let refreshed = null
                    if (envNow.proxy_id) {
                      const pool = proxyPool()
                      const proxyUrl = proxyFor(pool, envNow.proxy_id, { ownerUserId })
                      const egressOptions = proxyEgressOptionsFor(pool, envNow.proxy_id, { ownerUserId })
                      refreshed = await callHost('refresh', {
                        id,
                        proxy_id: envNow.proxy_id,
                        proxy_url: proxyUrl,
                        ...(egressOptions ? { egress_options: egressOptions } : {}),
                        force_pull_models: true,
                      }).catch(() => null)
                    }
                    const latestEnv = refreshed && typeof refreshed === 'object' && refreshed.id ? refreshed : envNow
                    if (latestEnv === refreshed) {
                      reconcileGeminiAccountCheck(id, latestEnv, {
                        slotPrefs,
                        geminiScheduler,
                        slotRegistry,
                        lifecycleTracker,
                        deadSlotReaper,
                        getRoutingConfig,
                        getSchedulerRuntime,
                        ownerUserId,
                        manual: true,
                      })
                    }
                    const healthy = isGeminiEnvCredentialHealthy(latestEnv)
                    if (
                      healthy &&
                      lifecycleTracker &&
                      !lifecycleTracker.getSlotLifecycleSummary?.(canonicalSlotId(id, 'gemini')) &&
                      typeof lifecycleTracker.onCredentialLoaded === 'function'
                    ) {
                      syncGeminiSlotAndLifecycle(latestEnv, {
                        loaded: true,
                        ownerUserId,
                        loadSource: 'test_chat_recovered',
                        actor: 'system',
                      })
                    } else {
                      syncGeminiSlotAndLifecycle(latestEnv, { loaded: healthy, ownerUserId, actor: 'system' })
                    }
                    syncDiscoveredAgySlotModels(latestEnv)
                    invalidateInventoryCache(id)
                    geminiScheduler?.invalidateCatalogCache?.()
                    await triggerSchedulerSync('gemini_test_chat_refreshed').catch(() => {})
                  } catch {}
                })()
              }
              await Promise.race([
                localRun._refreshOnCompletePromise.catch(() => {}),
                new Promise((resolve) => {
                  const t = setTimeout(resolve, 10_000)
                  t.unref?.()
                }),
              ])
            }
            return ok(
              runView({
                state: localRun.state,
                text: localRun.text,
                ...(localRun.usage ? { usage: localRun.usage } : {}),
                ...(localRun.error ? { error: localRun.error } : {}),
              }),
            )
          }
          localRun.cancelled = true
          try {
            localRun.controller?.abort?.()
          } catch {}
          panelTestRuns.delete(id)
          return ok({ cancelled: true })
        }
        throw hostError('gemini_run_not_found', 404)
      }
      if (req.method === 'PUT' && action === 'concurrency') {
        const body = await readBody(req, 1024)
        const maxConcurrency = parseConcurrency(body?.max_concurrency)
        if (maxConcurrency == null) {
          return fail(400, 'gemini_invalid_concurrency', HOST_ERRORS.gemini_invalid_concurrency[1])
        }
        const result = await callHost('concurrency-set', { id, max_concurrency: maxConcurrency })
        geminiScheduler?.invalidateCatalogCache?.()
        await triggerSchedulerSync('gemini_concurrency')
        return ok(toEnvView(result, { id }))
      }
      if (req.method === 'POST' && action === 'fingerprint/reset') {
        if (runId !== undefined) return fail(404, 'not_found')
        let body = {}
        try {
          const parsed = await readBody(req, 4096)
          if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) body = parsed
        } catch {}
        if (!canBuildNativeIdentity()) {
          const [status, message] = HOST_ERRORS.gemini_computer_unavailable
          return fail(status, 'gemini_computer_unavailable', message)
        }
        const currentEnv = await callHost('get', { id })
        const envOwner = envOwnerOf(id)
        const pool = proxyPool()
        const { proxyGeo, egressIp } = await resolveProxyGeoAndIp(pool, currentEnv.proxy_id, {
          ownerUserId: envOwner,
          explicitIp: normalizeExplicitIp(body?.egress_ip ?? body?.request_ip_address),
          autoDetect: true,
        })
        const prevProfile = currentEnv.computer_profile || readIdentityProfileFn(computerDirFor(id))
        const prevRev = Number(prevProfile?.fingerprint_rev)
        const nextRev = Number.isInteger(prevRev) && prevRev >= 1 ? prevRev + 1 : 2
        const boundIp = egressIp || prevProfile?.egress?.bound_ip || null
        const pref = slotPrefs.resolved(id)
        const identity = createIdentityFn({
          projectRoot: resolvedProjectRoot,
          envId: id,
          outDir: computerDirFor(id),
          boundIp,
          requestIp: egressIp || boundIp,
          proxyGeo,
          explicitGeo: normalizeExplicitGeo(body?.geo),
          fingerprintRev: nextRev,
          telemetryEnabled: pref.effective_telemetry_enabled,
          telemetryMode: telemetryModeOf(pref.telemetry_enabled),
          account: prevProfile?.account || currentEnv.account || {},
          force: true,
        })
        const updated = await callHost('fingerprint-reset', {
          id,
          computer_profile: identity.profile,
          system_files: identity.systemFiles,
          telemetry_enabled: pref.effective_telemetry_enabled,
        })
        geminiScheduler?.invalidateCatalogCache?.()
        return ok(toEnvView(updated, { id, ownerUserId: envOwner }))
      }
      if (req.method === 'PUT' && action === 'proxy') {
        const body = await readBody(req, 4096)
        const proxyId = body?.proxy_id
        if (!validId(proxyId)) return fail(400, 'gemini_invalid_proxy_id')
        const rawEnv = await callHost('get', { id })
        const environment = environmentView(rawEnv, { id })
        const envOwner = envOwnerOf(id)
        const pool = proxyPool()
        const proxyUrl = proxyFor(pool, proxyId, { ownerUserId: envOwner, forBinding: true })
        const egressOptions = proxyEgressOptionsFor(pool, proxyId, { ownerUserId: envOwner })
        const releaseMoveSeat = await holdGeminiSeat(proxyId, id)
        const existingProfile = rawEnv.computer_profile || readIdentityProfileFn(computerDirFor(id))
        let syncedNetwork = null
        let syncComputerDir = null
        let syncEgressIp = null
        let syncProxyGeo = null
        let backfilledIdentity = null
        let result
        try {
          if (existingProfile) {
            const { proxyGeo, egressIp } = await resolveProxyGeoAndIp(pool, proxyId, {
              ownerUserId: envOwner,
              explicitIp: normalizeExplicitIp(body?.egress_ip ?? body?.request_ip_address),
              autoDetect: true,
            })
            syncProxyGeo = proxyGeo
            syncEgressIp = egressIp
            const envComputerDir = computerDirFor(id)
            syncComputerDir = fs.existsSync(envComputerDir) ? envComputerDir : null
            syncedNetwork = syncIdentityNetworkFn({
              computerDir: syncComputerDir,
              existingProfile,
              requestIp: egressIp,
              proxyGeo,
              explicitGeo: normalizeExplicitGeo(body?.geo),
              fallbackSeed: id,
              persist: false,
            })
          } else if (requireNativeIdentity) {
            if (!canBuildNativeIdentity()) throw hostError('gemini_computer_unavailable', 503)
            const { proxyGeo, egressIp } = await resolveProxyGeoAndIp(pool, proxyId, {
              ownerUserId: envOwner,
              explicitIp: normalizeExplicitIp(body?.egress_ip ?? body?.request_ip_address),
              autoDetect: true,
            })
            const pref = slotPrefs.resolved(id)
            backfilledIdentity = buildNativeIdentity({
              projectRoot: resolvedProjectRoot,
              envId: id,
              outDir: computerDirFor(id),
              boundIp: egressIp,
              requestIp: egressIp,
              proxyGeo,
              explicitGeo: normalizeExplicitGeo(body?.geo),
              fingerprintRev: 1,
              telemetryEnabled: pref.effective_telemetry_enabled,
              telemetryMode: telemetryModeOf(pref.telemetry_enabled),
              account: rawEnv.account || {},
            })
          }
          const identitySync = syncedNetwork || backfilledIdentity
          result = await callHost('proxy-bind', {
            id,
            previous_proxy_id: environment.proxy_id,
            proxy_id: proxyId,
            proxy_url: proxyUrl,
            ...(egressOptions ? { egress_options: egressOptions } : {}),
            ...(identitySync
              ? {
                  computer_profile: identitySync.profile,
                  system_files: identitySync.systemFiles,
                }
              : {}),
          })
        } catch (err) {
          if (backfilledIdentity) {
            try {
              fs.rmSync(computerDirFor(id), { recursive: true, force: true })
            } catch {}
          }
          throw err
        } finally {
          releaseMoveSeat()
        }
        if (syncedNetwork && syncComputerDir) {
          try {
            syncIdentityNetworkFn({
              computerDir: syncComputerDir,
              existingProfile: syncedNetwork.profile,
              requestIp: syncEgressIp,
              proxyGeo: syncProxyGeo,
              explicitGeo: normalizeExplicitGeo(body?.geo),
              fallbackSeed: id,
              persist: true,
            })
          } catch {}
        }
        const cleared = await clearSchedulerRestriction(id)
        if (cleared) {
          slotPrefs.clearUnschedulable(id)
          try {
            await callHost('clear-eligibility', { id, verified: false })
          } catch {}
        }
        geminiScheduler?.invalidateCatalogCache?.()
        await triggerSchedulerSync('gemini_proxy')
        if (!cleared) return unrestFailed()
        return ok(toEnvView(result, { id, proxyId, ownerUserId: envOwner }))
      }
      if (req.method === 'POST' && action === 'proxy/probe') {
        const environment = await readEnvironment(callHost, id)
        // Only probing the existing binding may bypass stored health. Scope,
        // enablement, policy, and valid SOCKS5 / HTTP proxy still apply.
        const target = boundProxy(proxyPool, environment, { allowUnhealthy: true, ownerUserId: envOwnerOf(id) })
        return ok(probeView(await callHost('proxy-probe', { id, ...target })))
      }
      if (req.method === 'POST' && action === 'models') {
        const environment = await readEnvironment(callHost, id)
        let result = await callHost('models', {
          id,
          ...boundProxy(proxyPool, environment, { ownerUserId: envOwnerOf(id) }),
        })
        if (environment.auth_method === 'oauth' && cragSubscription?.ensureEnvironmentSeat) {
          const seat = await cragSubscription.ensureEnvironmentSeat(id, { env: result }).catch(() => ({ bound: false }))
          if (seat.bound) {
            result = await callHost('get', { id })
          }
        }
        syncGeminiSlotAndLifecycle(result, { loaded: false })
        syncDiscoveredAgySlotModels(result)
        const view = toEnvView(result, { id, proxyId: environment.proxy_id })
        geminiScheduler?.invalidateCatalogCache?.()
        await triggerSchedulerSync('gemini_models')
        if (!view.models.length) throw hostError('gemini_models_empty')
        return ok(view)
      }
      if (req.method === 'POST' && action === 'test-chat') {
        // A JSON string may need six wire bytes per decoded byte.
        const body = await readBody(req, 32 * 1024)
        const model = modelName(body?.model)
        const prompt = body?.prompt
        if (!model) return fail(400, 'gemini_invalid_model')
        if (!validPrompt(prompt)) return fail(400, 'gemini_invalid_prompt')
        const rawEffortStr =
          typeof body?.effort === 'string' && body.effort.trim()
            ? body.effort.trim().toLowerCase()
            : typeof body?.reasoning_effort === 'string' && body.reasoning_effort.trim()
              ? body.reasoning_effort.trim().toLowerCase()
              : ''
        const thinkingDisabledReq = ['none', 'off', 'disabled', '0'].includes(rawEffortStr)
        const requestedEffort =
          thinkingDisabledReq || rawEffortStr === 'auto' ? null : normalizeReasoningEffort(rawEffortStr) || null

        const rawEnv = await callHost('get', { id })
        const environment = environmentView(rawEnv, { id })
        boundProxy(proxyPool, environment, { ownerUserId: envOwnerOf(id) })
        const rawEnvModels = items(
          Array.isArray(rawEnv?.models) && rawEnv.models.length
            ? rawEnv.models
            : Array.isArray(rawEnv?.call_models)
              ? rawEnv.call_models
              : rawEnv?.models,
          128,
          modelName,
        )
        const envCatalogIdx = indexAccountModelCatalog(rawEnv?.account)
        const activeModelPolicy = getGeminiModelPolicy()
        const canonicalModelId = canonicalGeminiPolicyId(model)
        const usePolicyModel = Boolean(canonicalModelId && isAntigravityPolicyModelId(canonicalModelId))
        const modelBaseId = usePolicyModel ? canonicalModelId : model
        const modelEffortInfo = environment.model_efforts?.[modelBaseId] || null
        const defaultEffort = usePolicyModel
          ? modelEffortInfo?.default_effort ||
            resolveGeminiDefaultEffort(modelBaseId, {
              policy: activeModelPolicy,
              availableTiers: modelEffortInfo?.supported_efforts?.length ? modelEffortInfo.supported_efforts : null,
            })
          : null
        const policyTargetId = usePolicyModel ? modelBaseId : model
        const canDirectPolicyProbe =
          !isBlockedUpstreamGeminiModel(model) &&
          (isGeminiModelEnabled(activeModelPolicy, model, { effort: requestedEffort }) ||
            isGeminiModelEnabled(activeModelPolicy, policyTargetId, { effort: requestedEffort }) ||
            isGeminiCatalogModelEnabled(activeModelPolicy, policyTargetId))
        const resolved =
          (rawEnvModels.length
            ? resolveUpstreamModel(model, rawEnvModels, {
                allowUnprefixedNonGemini: true,
                catalogIndex: envCatalogIdx,
                requestedEffort,
                defaultEffort,
                thinkingDisabled: thinkingDisabledReq,
                aliasMap: getGeminiPolicyAliasMap(activeModelPolicy),
              })
            : null) ||
          (canDirectPolicyProbe
            ? resolveUpstreamModel(model, [model], {
                allowUnprefixedNonGemini: true,
                catalogIndex: envCatalogIdx,
                requestedEffort,
                defaultEffort,
                thinkingDisabled: thinkingDisabledReq,
                aliasMap: getGeminiPolicyAliasMap(activeModelPolicy),
              })
            : null)
        const loopbackTarget = resolveTestChatLoopback()
        if (!loopbackTarget) {
          throw hostError('gemini_loopback_unavailable', 503)
        }
        if (environment.auth_state !== 'authorized' || environment.oauth_imported === true) {
          throw hostError('gemini_environment_not_ready', 409)
        }
        if (
          !resolved ||
          !isGeminiModelEnabled(activeModelPolicy, resolved.upstreamModel, { effort: resolved.resolvedEffort })
        ) {
          throw hostError('gemini_model_unavailable', 409)
        }
        const started = startPanelLoopbackTestRun({
          envId: id,
          model: resolved.publicId,
          prompt,
          target: loopbackTarget,
          effort: resolved.resolvedEffort,
          thinkingDisabled: thinkingDisabledReq,
        })
        return ok({ run_id: started.run_id })
      }
      if (req.method === 'POST' && action === 'terminal-ticket') {
        if (!terminal) throw hostError('gemini_terminal_unavailable')
        const body = await readBody(req, 4096).catch(() => ({}))
        const login = body?.login === true
        return ok(await terminal.issueTicket(id, { login }))
      }
      if (req.method === 'DELETE' && !action) {
        const actor = actorFromReq(req)
        cancelPendingGeminiAutoStop(id, {
          actor,
          reason: 'env_deleted',
          clear: true,
        })
        let seatRelease = null
        if (cragSubscription) {
          seatRelease = await cragSubscription.releaseEnvironment(id, { ignoreMissing: true, deferOnFailure: true })
        }
        await callHost('delete', { id })
        try {
          fs.rmSync(computerDirFor(id), { recursive: true, force: true })
        } catch {}
        geminiOwnersRepo?.remove?.(id)
        slotPrefs.remove(id)
        supplierTagStore?.remove?.('gemini', id)
        try {
          lifecycleTracker?.onCredentialEnded?.({
            slotId: canonicalSlotId(id, 'gemini'),
            provider: 'gemini',
            status: 'deleted',
            reason: 'env_deleted',
            actor,
          })
          slotRegistry?.markSlotInactive?.(id, 'gemini')
        } catch {}
        await clearSchedulerRestriction(id)
        geminiScheduler?.invalidateCatalogCache?.()
        await triggerSchedulerSync('gemini_delete')
        return ok({
          deleted: true,
          ...(seatRelease ? { seat_released: seatRelease.released === true } : {}),
          ...(seatRelease?.reclaim_pending ? { reclaim_pending: true } : {}),
        })
      }
      if (req.method === 'POST' && action === 'disable') {
        const actor = actorFromReq(req)
        let seatRelease = null
        if (cragSubscription?.releaseEnvironment) {
          seatRelease = await cragSubscription.releaseEnvironment(id, { ignoreMissing: true }).catch(() => null)
        }
        await callHost('disable', { id })
        cancelPendingGeminiAutoStop(id, {
          actor,
          reason: 'manual_disable',
          clear: true,
        })
        try {
          lifecycleTracker?.onCredentialEnded?.({
            slotId: canonicalSlotId(id, 'gemini'),
            provider: 'gemini',
            status: 'disabled',
            reason: 'env_disabled',
            actor,
          })
        } catch {}
        geminiScheduler?.invalidateCatalogCache?.()
        await triggerSchedulerSync('gemini_disable')
        return ok({ disabled: true, ...(seatRelease ? { seat_released: seatRelease.released === true } : {}) })
      }
      if (req.method === 'POST' && action === 'enable') {
        const actor = actorFromReq(req)
        const ownerUserId = envOwnerOf(id)
        const enableRes = await callHost('enable', { id })
        let enabledEnv =
          enableRes?.environment && typeof enableRes.environment === 'object'
            ? enableRes.environment
            : await callHost('get', { id })
        cancelPendingGeminiAutoStop(id, {
          actor,
          reason: 'manual_enable',
          email: geminiEmailOf(enabledEnv),
          ownerUserId,
          clear: true,
        })
        const prevUnsched = slotPrefs.get(id)?.unschedulable || null
        const isConfirmedBan = Boolean(
          prevUnsched?.reason && CONFIRMED_BAN_UNSCHEDULABLE_REASONS.has(prevUnsched.reason),
        )
        if (!isConfirmedBan) {
          if (!(await clearSchedulerRestriction(id))) return unrestFailed()
          if (prevUnsched) slotPrefs.clearUnschedulable(id)
        }
        if (enabledEnv?.auth_state === 'authorized' && !isConfirmedBan && enabledEnv.proxy_id) {
          try {
            const pool = proxyPool()
            const proxyUrl = proxyFor(pool, enabledEnv.proxy_id, { ownerUserId })
            const egressOptions = proxyEgressOptionsFor(pool, enabledEnv.proxy_id, { ownerUserId })
            const refreshed = await callHost('refresh', {
              id,
              proxy_id: enabledEnv.proxy_id,
              proxy_url: proxyUrl,
              ...(egressOptions ? { egress_options: egressOptions } : {}),
            })
            if (refreshed && typeof refreshed === 'object') {
              enabledEnv = refreshed
              reconcileGeminiAccountCheck(id, enabledEnv, {
                slotPrefs,
                geminiScheduler,
                slotRegistry,
                lifecycleTracker,
                deadSlotReaper,
                getRoutingConfig,
                getSchedulerRuntime,
                ownerUserId,
                manual: false,
              })
            }
          } catch {}
        }
        if (
          enabledEnv?.auth_method === 'oauth' &&
          enabledEnv?.auth_state === 'authorized' &&
          !isConfirmedBan &&
          cragSubscription?.ensureEnvironmentSeat
        ) {
          const seat = await cragSubscription
            .ensureEnvironmentSeat(id, { env: enabledEnv })
            .catch(() => ({ bound: false }))
          if (seat?.bound) {
            enabledEnv = await callHost('get', { id })
          }
        }
        if (enabledEnv?.auth_state === 'authorized' && !isConfirmedBan) {
          syncGeminiSlotAndLifecycle(enabledEnv, {
            loaded: isGeminiEnvCredentialHealthy(enabledEnv),
            ownerUserId,
            loadSource: 'manual_enable',
            actor,
          })
          syncDiscoveredAgySlotModels(enabledEnv)
        }
        geminiScheduler?.invalidateCatalogCache?.()
        await triggerSchedulerSync('gemini_enable')
        return ok({
          enabled: true,
          already_enabled: enableRes?.already_enabled === true,
          environment: toEnvView(enabledEnv, { id, ownerUserId }),
        })
      }
      if (req.method === 'POST' && action === 'refresh') {
        const actor = actorFromReq(req)
        const environment = environmentView(await callHost('get', { id }))
        const pool = proxyPool()
        const ownerUserId = envOwnerOf(id)
        const proxyUrl = proxyFor(pool, environment.proxy_id, { ownerUserId })
        const egressOptions = proxyEgressOptionsFor(pool, environment.proxy_id, { ownerUserId })
        const checkStartedAtMs = now()
        let refreshed = await callHost('refresh', {
          id,
          proxy_id: environment.proxy_id,
          proxy_url: proxyUrl,
          ...(egressOptions ? { egress_options: egressOptions } : {}),
        })
        const hostTokenRefreshed = refreshed?.token_refreshed === true
        const hostTokenRefreshFailed = refreshed?.token_refresh_failed === true
        if (environment.auth_method === 'oauth' && cragSubscription?.ensureEnvironmentSeat) {
          const seat = await cragSubscription
            .ensureEnvironmentSeat(id, { env: refreshed })
            .catch(() => ({ bound: false }))
          if (seat.bound) {
            refreshed = await callHost('get', { id })
          }
        }
        const { recovery } = reconcileGeminiAccountCheck(id, refreshed, {
          fullCheck: hostTokenRefreshFailed
            ? null
            : {
                id,
                proxyId: environment.proxy_id,
                proxyUrl,
                egressOptions,
                callHost,
                checkStartedAtMs,
                pool,
                ownerUserId,
              },
          slotPrefs,
          geminiScheduler,
          slotRegistry,
          lifecycleTracker,
          deadSlotReaper,
          getRoutingConfig,
          getSchedulerRuntime,
          ownerUserId,
          manual: true,
        })
        await recovery
        const refreshOk = isGeminiEnvCredentialHealthy(refreshed)
        if (hostTokenRefreshed || hostTokenRefreshFailed) {
          try {
            lifecycleTracker?.onCredentialRefresh?.({
              slotId: canonicalSlotId(id, 'gemini'),
              provider: 'gemini',
              ok: hostTokenRefreshed && !hostTokenRefreshFailed,
            })
          } catch {}
        }
        syncGeminiSlotAndLifecycle(refreshed, { loaded: refreshOk, ownerUserId, actor })
        syncDiscoveredAgySlotModels(refreshed)
        geminiScheduler?.invalidateCatalogCache?.()
        await triggerSchedulerSync('gemini_refresh')
        return ok(toEnvView(refreshed))
      }
      if (action === 'package') {
        if (runId !== undefined || req.method !== 'GET') return fail(405, 'method_not_allowed')
        if (panelIdentity(req).role !== 'admin') {
          return fail(403, 'forbidden', '只有管理员可以导出 Gemini 完整环境包')
        }
        res.setHeader?.('Cache-Control', 'no-store')
        res.setHeader?.('Pragma', 'no-cache')
        res.setHeader?.('X-Content-Type-Options', 'nosniff')
        const hostEnv = await callHost('get', { id })
        let exported = null
        try {
          exported = await callHost('credential-json', {
            id,
            include_api_key: true,
            include_system_files: true,
            allow_missing_credential: true,
          })
        } catch (err) {
          if (err?.code === 'gemini_credential_not_found') {
            exported = null
          } else {
            throw err
          }
        }
        const envComputerDir = computerDirFor(id)
        const computerProfile = readIdentityProfileFn(envComputerDir) || hostEnv?.computer_profile || null
        const systemFiles =
          (exported?.system_files && typeof exported.system_files === 'object' ? exported.system_files : null) ||
          (fs.existsSync(path.join(envComputerDir, 'system')) ? collectComputerSystemFiles(envComputerDir) : null)
        const identityJson = readComputerIdentityJson(envComputerDir)
        const pool = proxyPool()
        const proxyId = hostEnv?.proxy_id || null
        const proxy = proxyId && pool?.getProxyByIdWithAuth ? pool.getProxyByIdWithAuth(proxyId) : null
        const proxyLabel = proxyId && pool?.labelOf ? pool.labelOf(proxyId) : proxy?.label || null
        const prefSnapshot = slotPrefs.get(id)
        const isApiKey = hostEnv?.auth_method === 'api_key' || exported?.auth_method === 'api_key'
        const apiKeyVal = isApiKey ? exported?.api_key || exported?.credential?.api_key || null : null
        const oauthCred =
          !isApiKey && exported?.credential && typeof exported.credential === 'object' ? exported.credential : null
        return ok(
          buildGeminiPackage({
            env: {
              ...hostEnv,
              slot_code: prefSnapshot?.slot_code || slotRegistry?.resolveSlotIdentity?.(id)?.slot_code || null,
            },
            prefs: prefSnapshot || {},
            proxy,
            proxyLabel,
            credential: oauthCred,
            credentialFormat: exported?.format || null,
            apiKey: apiKeyVal,
            computerProfile,
            systemFiles,
            identityJson,
          }),
        )
      }
      if (action === 'credential-json') {
        if (runId !== undefined || req.method !== 'GET') return fail(405, 'method_not_allowed')
        if (panelIdentity(req).role !== 'admin') {
          return fail(403, 'forbidden', '只有管理员可以下载 Gemini 原始凭据 JSON')
        }
        res.setHeader?.('Cache-Control', 'no-store')
        res.setHeader?.('Pragma', 'no-cache')
        res.setHeader?.('X-Content-Type-Options', 'nosniff')
        const exported = await callHost('credential-json', { id })
        if (
          !exported ||
          typeof exported !== 'object' ||
          !exported.credential ||
          typeof exported.credential !== 'object'
        ) {
          throw hostError(PROTOCOL_ERROR)
        }
        const prefSnapshot = slotPrefs.get(id)
        const slotCode = prefSnapshot?.slot_code || slotRegistry?.resolveSlotIdentity?.(id)?.slot_code || null
        return ok({
          id,
          slot_code: slotCode,
          auth_method: exported.auth_method || 'oauth',
          format: exported.format || 'antigravity_oauth_token',
          has_refresh_token: exported.has_refresh_token === true,
          credential: exported.credential,
        })
      }
      if (action === 'usage') {
        if (req.method !== 'POST') return fail(405, 'method_not_allowed')
        const outcome = await resolvedUsageProbeMonitor.probeAccount(id, {
          force: true,
          reason: 'manual',
        })
        if (!outcome?.ok) return respondUsageProbeFailure(fail, outcome)
        const payload = await formatUsageProbeSuccess(id, outcome)
        return json(res, 200, { ...payload, data: payload })
      }
      if (action !== 'authorization') return fail(404, 'not_found')
      if (req.method === 'PUT') {
        const body = await readBody(req, 64 * 1024)
        const isRtReauth = hasGeminiOAuthImportInput(body)
        if (!isRtReauth) {
          return fail(
            400,
            'gemini_oauth_import_invalid',
            '请提供有效的 Refresh Token (1//...) 或包含 Refresh Token 的原始凭据 JSON',
          )
        }
        const rawCandidate = extractGeminiOAuthImportCandidate(body, { fallbackToBody: true })
        const accountIndex = body.oauth_account_index !== undefined ? body.oauth_account_index : 0
        const normalizedImport = normalizeGeminiOAuthImport(rawCandidate, { accountIndex })
        if (!normalizedImport?.refresh_token) {
          return fail(
            400,
            'gemini_oauth_import_invalid',
            '请提供有效的 Refresh Token (1//...) 或包含 Refresh Token 的原始凭据 JSON',
          )
        }
        const hasRequestedProxyId =
          Object.hasOwn(body, 'proxy_id') &&
          body.proxy_id !== null &&
          body.proxy_id !== undefined &&
          String(body.proxy_id).trim() !== ''
        if (hasRequestedProxyId && (typeof body.proxy_id !== 'string' || !validId(body.proxy_id.trim()))) {
          return fail(400, 'gemini_invalid_proxy_id')
        }
        const rawEnv = await callHost('get', { id })
        const environment = environmentView(rawEnv, { id })
        if (environment.auth_method !== 'oauth') {
          return fail(409, 'gemini_terminal_requires_oauth', '仅 OAuth 类型的 Gemini 环境支持 RT 重新授权')
        }
        const pool = proxyPool()
        const ownerUserId = envOwnerOf(id)
        const targetProxyId = hasRequestedProxyId ? body.proxy_id.trim() : environment.proxy_id
        const proxyChanged = targetProxyId !== environment.proxy_id
        const proxyUrl = proxyFor(pool, targetProxyId, { ownerUserId, forBinding: proxyChanged })
        const proxySha256 = crypto.createHash('sha256').update(proxyUrl).digest('hex')
        const egressOptions = proxyEgressOptionsFor(pool, targetProxyId, { ownerUserId })
        let releaseReauthSeat = null
        let backfilledIdentity = null
        let syncedNetwork = null
        let syncComputerDir = null
        let syncBoundIp = null
        let syncProxyGeo = null
        let completed
        try {
          if (proxyChanged) {
            releaseReauthSeat = await holdGeminiSeat(targetProxyId, id)
          }
          const { proxyGeo, egressIp } = await resolveProxyGeoAndIp(pool, targetProxyId, {
            ownerUserId,
            explicitIp: normalizeExplicitIp(body?.egress_ip ?? body?.request_ip_address),
            autoDetect: proxyChanged,
          })
          const boundIp =
            egressIp || (!proxyChanged ? rawEnv?.computer_profile?.egress?.request_ip_address : null) || null
          syncBoundIp = boundIp
          syncProxyGeo = proxyGeo
          if (proxyChanged) {
            const existingProfile = rawEnv.computer_profile || readIdentityProfileFn(computerDirFor(id))
            if (existingProfile) {
              const envComputerDir = computerDirFor(id)
              syncComputerDir = fs.existsSync(envComputerDir) ? envComputerDir : null
              // Compute synced profile/systemFiles without mutating disk until authorize-rt commits.
              syncedNetwork = syncIdentityNetworkFn({
                computerDir: syncComputerDir,
                existingProfile,
                requestIp: boundIp,
                proxyGeo,
                explicitGeo: normalizeExplicitGeo(body?.geo),
                fallbackSeed: id,
                persist: false,
              })
            } else if (requireNativeIdentity) {
              if (!canBuildNativeIdentity()) throw hostError('gemini_computer_unavailable', 503)
              const pref = slotPrefs.resolved(id)
              backfilledIdentity = buildNativeIdentity({
                projectRoot: resolvedProjectRoot,
                envId: id,
                outDir: computerDirFor(id),
                boundIp,
                requestIp: boundIp,
                proxyGeo,
                explicitGeo: normalizeExplicitGeo(body?.geo),
                fingerprintRev: 1,
                telemetryEnabled: pref.effective_telemetry_enabled,
                telemetryMode: telemetryModeOf(pref.telemetry_enabled),
                account: rawEnv.account || {},
              })
            }
          }
          const identitySync = syncedNetwork || backfilledIdentity
          // Atomic host authorize-rt: validates RT over target proxy BEFORE mutating proxy_id/account/profile.
          completed = await callHost('authorize-rt', {
            id,
            ...(proxyChanged ? { previous_proxy_id: environment.proxy_id } : {}),
            proxy_id: targetProxyId,
            proxy_url: proxyUrl,
            proxy_sha256: proxySha256,
            ...(egressOptions ? { egress_options: egressOptions } : {}),
            ...(boundIp ? { request_ip_address: boundIp } : {}),
            ...(identitySync
              ? {
                  computer_profile: identitySync.profile,
                  system_files: identitySync.systemFiles,
                }
              : {}),
            oauth_account: formatOAuthAccountForHost(normalizedImport),
          })
        } catch (err) {
          if (backfilledIdentity) {
            try {
              fs.rmSync(computerDirFor(id), { recursive: true, force: true })
            } catch {}
          }
          throw err
        } finally {
          releaseReauthSeat?.()
        }
        // Host authorize-rt has committed; persist on-disk computerDir best-effort without masking success.
        if (syncedNetwork && syncComputerDir) {
          try {
            syncIdentityNetworkFn({
              computerDir: syncComputerDir,
              existingProfile: syncedNetwork.profile,
              requestIp: syncBoundIp,
              proxyGeo: syncProxyGeo,
              explicitGeo: normalizeExplicitGeo(body?.geo),
              fallbackSeed: id,
              persist: true,
            })
          } catch {}
        }
        if (cragSubscription?.ensureEnvironmentSeat) {
          const seat = await cragSubscription
            .ensureEnvironmentSeat(id, { env: completed })
            .catch(() => ({ bound: false }))
          if (seat.bound) {
            completed = await callHost('get', { id })
          }
        }
        const authActor = actorFromReq(req)
        const completedEmail = geminiEmailOf(completed) || normalizedImport.principal_email || null
        cancelPendingGeminiAutoStop(id, {
          actor: authActor,
          reason: 'reauthorized',
          email: completedEmail,
          ownerUserId,
          clear: true,
        })
        if (await clearSchedulerRestriction(id, { credentialReplaced: true })) slotPrefs.clearUnschedulable(id)
        syncGeminiSlotAndLifecycle(completed, {
          loaded: true,
          fallbackEmail: normalizedImport.principal_email || null,
          secretMaterial: normalizedImport.refresh_token,
          ownerUserId,
          loadSource: 'gemini_oauth_rt_reauthorize',
          actor: authActor,
        })
        syncDiscoveredAgySlotModels(completed)
        const healthRtReauth =
          (typeof getSchedulerRuntime === 'function' ? getSchedulerRuntime() : getSchedulerRuntime) || null
        void healthRtReauth
          ?.notifyCredentialReplaced?.(formatNodeKey('gemini_env', id), { source: 'refresh' })
          .catch(() => {})
        geminiScheduler?.invalidateCatalogCache?.()
        await triggerSchedulerSync('gemini_reauthorize')
        return ok(toEnvView(completed, { id, ownerUserId }))
      }
      return fail(404, 'not_found')
    } catch (error) {
      if (req.method === 'GET' && pathname === PANEL_PATH) {
        const code = Object.hasOwn(HOST_ERRORS, error?.code) ? error.code : FAILURE
        const remembered = lastGoodInventory.get(inventoryKeyOf(req))
        if (remembered && TRANSIENT_HOST_ERRORS.has(code) && now() - remembered.at < STALE_INVENTORY_TTL_MS) {
          return ok({
            ...remembered.inventory,
            stale: true,
            stale_age_ms: Math.max(0, now() - remembered.at),
            host_error: code,
            host_message: HOST_ERRORS[code]?.[1] || '',
          })
        }
        return ok({
          available: false,
          host_error: code,
          host_message: HOST_ERRORS[code]?.[1] || '未检测到可用的 Gemini 宿主机服务',
          environments: [],
        })
      }
      if (Object.hasOwn(HOST_ERRORS, error?.code)) {
        const [status, message] = HOST_ERRORS[error.code]
        const stage =
          AUTH_STAGE_CODES.has(error.code) &&
          typeof error.stage === 'string' &&
          Object.hasOwn(AUTH_STAGE_MESSAGES, error.stage)
            ? error.stage
            : null
        const resolvedMessage =
          (error.code === 'gemini_authorization_unavailable' || error.code === 'gemini_egress_setup_failed') && stage
            ? AUTH_STAGE_MESSAGES[stage]
            : message
        const details = {}
        if (
          typeof error.recovery === 'string' &&
          ['not_activated', 'host_id_collision', 'failed'].includes(error.recovery)
        ) {
          details.recovery = error.recovery
        }
        if (typeof error.authorityRequestId === 'string' && error.authorityRequestId) {
          details.authority_request_id = error.authorityRequestId
        }
        const extra = {
          ...(stage ? { stage } : {}),
          ...(Object.keys(details).length ? { details } : {}),
        }
        return fail(status, error.code, resolvedMessage, Object.keys(extra).length ? extra : null)
      }
      if (error?.code === 'computer_binary_missing') {
        const [status, message] = HOST_ERRORS.gemini_computer_unavailable
        return fail(status, 'gemini_computer_unavailable', message)
      }
      if (error?.code === 'computer_create_failed') {
        const [status, message] = HOST_ERRORS.gemini_computer_create_failed
        return fail(status, 'gemini_computer_create_failed', message)
      }
      if (error?.code === 'gemini_proxy_unavailable') return fail(409, error.code, '需要绑定可用的 SOCKS5 / HTTP 代理')
      if (error?.code === 'gemini_environment_not_found') return fail(404, error.code, 'Gemini 环境不存在')
      if (error?.code === 'gemini_environment_conflict')
        return fail(409, error.code, 'Gemini 环境状态已变化，请刷新后重试')
      if (error?.status === 413) return fail(413, 'request_too_large')
      if (error?.status === 400) return fail(400, 'invalid_json')
      return fail(503, FAILURE, '未检测到可用的 Gemini 宿主机服务')
    } finally {
      for (const release of seatHolds) release()
    }
  }
}

const PUBLIC_CLIENT_PASSTHROUGH_CODES = new Set([
  'gemini_disabled',
  'gemini_protocol_disabled',
  'gemini_model_unavailable',
  'gemini_unsupported_turn',
  'gemini_invalid_request',
  'context_length_exceeded',
  'gemini_inference_tool_blocked',
  'gemini_inference_output_limit',
  'gemini_session_conflict',
  'gemini_content_rejected',
  'gemini_subscription_sync_pending',
  'gemini_tool_call_required',
  'gemini_quota_exhausted',
  'gemini_location_unsupported',
  'gemini_account_ineligible',
  'gemini_account_suspended',
  'gemini_account_verification_required',
  'gemini_auth_failed',
  'api_key_disabled',
  'api_key_expired',
  'api_key_quota_exhausted',
  'api_key_rate_limit',
  'api_key_concurrency_limit',
  'api_key_model_not_allowed',
  'user_concurrency_limit',
  'conversation_not_found',
])

const PUBLIC_CLIENT_NON_RETRYABLE_CODES = new Set([
  'gemini_disabled',
  'gemini_protocol_disabled',
  'gemini_model_unavailable',
  'gemini_unsupported_turn',
  'gemini_invalid_request',
  'context_length_exceeded',
  'gemini_inference_tool_blocked',
  'gemini_content_rejected',
  'gemini_location_unsupported',
  'gemini_account_ineligible',
  'gemini_account_suspended',
  'gemini_account_verification_required',
  'gemini_auth_failed',
  'api_key_disabled',
  'api_key_expired',
  'api_key_model_not_allowed',
  'conversation_not_found',
])

const PUBLIC_FIXED_MESSAGE_CODES = new Set([
  'gemini_location_unsupported',
  'gemini_account_ineligible',
  'gemini_account_suspended',
  'gemini_account_verification_required',
  'gemini_auth_failed',
])

const PUBLIC_ENGLISH_DEFAULTS = Object.freeze({
  gemini_disabled: [403, 'Gemini routing is disabled.'],
  gemini_protocol_disabled: [403, 'Gemini protocol entry is disabled.'],
  gemini_model_unavailable: [404, 'The requested model is not available.'],
  gemini_unsupported_turn: [400, 'The requested turn parameters or capabilities are not supported.'],
  gemini_invalid_request: [400, 'Invalid request payload.'],
  context_length_exceeded: [400, GEMINI_CONTEXT_OVERFLOW_MESSAGE],
  gemini_inference_tool_blocked: [400, 'Tool calls are not supported on this route.'],
  gemini_inference_output_limit: [413, 'Request or response exceeded the allowed limit.'],
  gemini_session_conflict: [409, 'Outbound session conflict; retry with a new session or send tool results first.'],
  gemini_content_rejected: [429, 'The request was rejected by upstream content policy.'],
  gemini_subscription_sync_pending: [503, 'Upstream subscription sync is pending.'],
  gemini_tool_call_required: [502, 'Upstream completed without calling a required function.'],
  gemini_quota_exhausted: [429, 'Upstream quota or rate limit exceeded; please retry later.'],
  gemini_location_unsupported: [403, 'The selected upstream account is not eligible in this region.'],
  gemini_account_ineligible: [403, 'The selected upstream account is not eligible for this service.'],
  gemini_account_suspended: [403, 'The selected upstream account is suspended for this service.'],
  gemini_account_verification_required: [403, 'The selected upstream account requires verification.'],
  gemini_auth_failed: [403, 'Upstream account authentication failed.'],
  conversation_not_found: [404, 'Conversation session not found or expired; resend full input history.'],
})

function publicError(error, { panelDiagnostics = true, diagnosticDetail = false, requestId = null } = {}) {
  if (error instanceof SchedulerUnavailableError || error?.code === 'scheduler_unavailable') {
    const rawMsg = error?.message || 'Rust scheduler sidecar is unavailable'
    const raw = {
      status: 503,
      retryAfterSec: 1,
      body: {
        error: {
          type: 'api_error',
          code: 'scheduler_unavailable',
          message: rawMsg,
        },
      },
    }
    const client = rewriteClient503To429(raw, { panelDiagnostics })
    return {
      status: client.status,
      retryAfter: client.retryAfterSec ?? 1,
      loggedCode: 'scheduler_unavailable',
      logMessage: rawMsg,
      logFields: {
        upstream_type: 'api_error',
        error_details: {
          sub_category: 'scheduler_unavailable',
          root_cause: rawMsg,
          source: 'local_scheduler',
        },
      },
      body: client.body,
    }
  }
  if (error instanceof SchedulerApiError) {
    const formatted = formatSchedulerError(error)
    const rewritten = rewritePoolErrorForClient(formatted, formatted.body)
    const retryAfter = rewritten.retryAfterSec ?? formatted.retryAfterSec ?? undefined
    const client = rewriteClient503To429(
      { status: rewritten.status, body: rewritten.body, retryAfterSec: retryAfter },
      { panelDiagnostics },
    )
    return {
      status: client.status,
      retryAfter: client.retryAfterSec ?? retryAfter,
      details: client.status === 429 && rewritten.status === 503 ? undefined : rewritten.body?.error?.details,
      loggedCode: formatted.code || rewritten.body?.error?.code || 'scheduler_error',
      logMessage: rewritten.body?.error?.message || error.message || 'Scheduler rejected request',
      body: {
        error: {
          type: client.body?.error?.type || 'api_error',
          code: client.body?.error?.code || formatted.code,
          message: client.body?.error?.message || error.message || 'Scheduler rejected request',
        },
      },
    }
  }
  const code = typeof error?.code === 'string' ? error.code : FAILURE
  if (code === FAILURE || HOST_INFRASTRUCTURE_CODES.has(code)) {
    const rawMsg = 'Gemini host is not available.'
    const raw = {
      status: 503,
      body: { error: { type: 'api_error', code: FAILURE, message: rawMsg } },
    }
    const client = rewriteClient503To429(raw, { panelDiagnostics })
    return {
      status: client.status,
      ...(client.retryAfterSec ? { retryAfter: client.retryAfterSec } : {}),
      loggedCode: code,
      logMessage: rawMsg,
      logFields: {
        upstream_type: 'api_error',
        error_details: {
          sub_category: code,
          root_cause: rawMsg,
          source: 'gemini_host',
        },
      },
      body: client.body,
    }
  }
  if (code === 'gemini_pool_overloaded' || code === 'gemini_no_account') {
    return {
      status: 429,
      details: error?.details,
      retryAfter: Number.isFinite(error?.retryAfter) && error.retryAfter >= 1 ? error.retryAfter : 5,
      body: {
        error: {
          type: 'rate_limit_error',
          code: 'gemini_pool_overloaded',
          message: error?.message || CLIENT_POOL_BUSY_MESSAGE,
        },
      },
    }
  }
  if (PUBLIC_CLIENT_PASSTHROUGH_CODES.has(code) || code.startsWith('license_')) {
    const def = PUBLIC_CLIENT_ENGLISH_DEFAULT(code)
    const status = Number.isInteger(error?.status) ? error.status : def[0]
    const rawDetail = diagnosticDetail ? sanitizeUpstreamDetail(error?.message) : null
    const message =
      PUBLIC_FIXED_MESSAGE_CODES.has(code) && !diagnosticDetail
        ? def[1]
        : diagnosticDetail && rawDetail && rawDetail !== code
          ? rawDetail
          : typeof error?.message === 'string' && error.message.trim()
            ? error.message.trim()
            : def[1] || 'Gemini request failed.'
    const nonRetryable = PUBLIC_CLIENT_NON_RETRYABLE_CODES.has(code) || code.startsWith('license_')
    const baseDetails =
      error?.details && typeof error.details === 'object'
        ? { ...error.details, ...(nonRetryable && error.details.retryable === undefined ? { retryable: false } : {}) }
        : nonRetryable
          ? { retryable: false }
          : {}
    if (diagnosticDetail) {
      const upstreamReason = normalizeUpstreamReason(error?.upstreamReason || error?.details?.upstream_reason)
      const rawValidationUrl = error?.validationUrl || error?.details?.validation_url
      const rawAppealUrl = error?.appealUrl || error?.details?.appeal_url || rawValidationUrl
      const validationUrl = safeGoogleValidationUrl(rawValidationUrl)
      const appealUrl = safeGoogleAppealUrl(rawAppealUrl)
      if (upstreamReason) baseDetails.upstream_reason = upstreamReason
      if (validationUrl) baseDetails.validation_url = validationUrl
      if (appealUrl) baseDetails.appeal_url = appealUrl
    }
    const details = Object.keys(baseDetails).length ? baseDetails : undefined
    const rawMapped = {
      status,
      retryAfterSec: error?.retryAfter,
      body: {
        error: {
          type:
            status === 429
              ? 'rate_limit_error'
              : status === 403
                ? 'permission_error'
                : status === 404
                  ? 'not_found_error'
                  : status >= 500
                    ? 'api_error'
                    : 'invalid_request_error',
          code,
          message,
          ...(details ? { details } : {}),
        },
      },
    }
    const rewritten503 = rewriteClient503To429(rawMapped, { panelDiagnostics })
    const client = sanitizeClientLicenseInvalidError(rewritten503, {
      panelDiagnostics,
      originalBody: rawMapped.body,
    })
    if (client !== rewritten503) {
      console.warn(
        `[crag-license] masked license_invalid for gemini client request=${requestId || 'unknown'} account=${error?.accountId || 'unknown'} raw=${String(message || '').slice(0, 200)}`,
      )
    }
    const transformed = client !== rawMapped
    return {
      status: client.status,
      details: transformed ? undefined : details,
      retryAfter: client.retryAfterSec ?? error?.retryAfter,
      loggedCode: code,
      logMessage: message,
      body: client.body,
    }
  }

  // Inherit Anthropic's `mapUpstreamError` + `rewritePoolErrorForClient` + `extractErrorLogFields`
  // so public protocol clients receive standard protocol error envelopes without internal Chinese ops guidance.
  const rawStatus =
    Number.isInteger(error?.status) && error.status >= 400 && error.status < 600
      ? error.status
      : Number.isInteger(error?.upstreamStatus) && error.upstreamStatus >= 400 && error.upstreamStatus < 600
        ? error.upstreamStatus
        : 502
  const mappedInboundCode =
    code === 'gemini_inference_invalid_output'
      ? error?.upstreamReason === 'incomplete_stream'
        ? ErrorCode.INCOMPLETE_RESPONSE
        : ErrorCode.UPSTREAM_EMPTY_STREAM
      : code === 'gemini_inference_timeout'
        ? ErrorCode.UPSTREAM_TIMEOUT
        : code === 'gemini_proxy_error' || code === 'gemini_proxy_unavailable'
          ? ErrorCode.UPSTREAM_NETWORK
          : code === 'gemini_operation_busy'
            ? 'slot_busy'
            : code === 'gemini_native_worker_unavailable' ||
                code === 'gemini_native_bridge_timeout' ||
                code === 'gemini_inference_start_failed'
              ? ErrorCode.KERNEL_UNAVAILABLE
              : code === 'gemini_upstream_unavailable' && rawStatus === 529
                ? ErrorCode.UPSTREAM_OVERLOADED
                : code === 'gemini_quota_exhausted'
                  ? ErrorCode.UPSTREAM_RATE_LIMIT
                  : code === 'gemini_oauth_required'
                    ? ErrorCode.UPSTREAM_AUTH
                    : ErrorCode.UPSTREAM_ERROR
  const rawMessage =
    typeof error?.message === 'string' && error.message.trim() && error.message.trim() !== code
      ? error.message.trim()
      : null
  const upstreamType =
    rawStatus === 529
      ? 'overloaded_error'
      : rawStatus === 429
        ? 'rate_limit_error'
        : rawStatus === 401
          ? 'authentication_error'
          : rawStatus === 403
            ? 'permission_error'
            : rawStatus === 504 || rawStatus === 408
              ? 'timeout_error'
              : 'upstream_error'
  const syntheticHeaders = {}
  if (Number.isFinite(Number(error?.retryAfter)) && Number(error.retryAfter) > 0) {
    syntheticHeaders['retry-after'] = String(Math.max(1, Math.ceil(Number(error.retryAfter))))
  }
  const syntheticBody = {
    type: 'error',
    error: {
      type: upstreamType,
      code: mappedInboundCode,
      message: rawMessage || `Upstream HTTP ${rawStatus}`,
      ...(error?.details && typeof error.details === 'object' ? { details: error.details } : {}),
    },
  }
  const mapped = rewritePoolErrorForClient(mapUpstreamError(rawStatus, syntheticBody, syntheticHeaders), syntheticBody)
  const logFields = extractErrorLogFields({ status: rawStatus, body: syntheticBody }, mapped)
  const loggedCode = resolveLoggedErrorCode({
    explicitCode: code,
    mappedCode: mapped.body?.error?.code,
    upstreamType: logFields.upstream_type,
    fallbackCode: ErrorCode.UPSTREAM_ERROR,
  })
  const mergedDetails =
    error?.details && typeof error.details === 'object'
      ? { ...(mapped.body?.error?.details || {}), ...error.details }
      : mapped.body?.error?.details
  const retryAfter =
    Number.isFinite(Number(error?.retryAfter)) && Number(error.retryAfter) > 0
      ? Math.max(1, Math.ceil(Number(error.retryAfter)))
      : mapped.retryAfterSec
  const rewritten503 = rewriteClient503To429(
    { status: mapped.status, body: mapped.body, retryAfterSec: retryAfter },
    { panelDiagnostics },
  )
  const client = sanitizeClientLicenseInvalidError(rewritten503, {
    panelDiagnostics,
    originalBody: syntheticBody,
  })
  const licenseMasked = client !== rewritten503
  if (licenseMasked) {
    console.warn(
      `[crag-license] masked license_invalid for gemini client request=${requestId || 'unknown'} account=${error?.accountId || 'unknown'} raw=${String(rawMessage || mapped.body?.error?.message || '').slice(0, 200)}`,
    )
  }
  return {
    status: client.status,
    details: licenseMasked || (client.status === 429 && mapped.status === 503) ? undefined : mergedDetails,
    retryAfter: client.retryAfterSec ?? retryAfter,
    logFields,
    loggedCode,
    logMessage: mapped.body?.error?.message || null,
    body: client.body,
  }
}

function PUBLIC_CLIENT_ENGLISH_DEFAULT(code) {
  if (Object.hasOwn(PUBLIC_ENGLISH_DEFAULTS, code)) return PUBLIC_ENGLISH_DEFAULTS[code]
  if (code.startsWith('license_')) return [403, 'CRAG registration is required.']
  return [400, 'Request failed.']
}

function plainParts(parts, { typed = false } = {}) {
  if (!Array.isArray(parts) || parts.length === 0) return null
  const text = []
  for (const part of parts) {
    const allowed = typed ? ['type', 'text'] : ['text']
    if (
      !part ||
      typeof part !== 'object' ||
      Array.isArray(part) ||
      Object.keys(part).some((key) => !allowed.includes(key)) ||
      (typed && part.type !== 'text') ||
      typeof part.text !== 'string'
    )
      return null
    text.push(part.text)
  }
  return text.join('')
}

function userMessage(message, { response = false } = {}) {
  const allowed = response ? ['type', 'role', 'content'] : ['role', 'content']
  if (
    !message ||
    typeof message !== 'object' ||
    Array.isArray(message) ||
    Object.keys(message).some((key) => !allowed.includes(key))
  )
    return null
  if (message.role !== 'user' || (response && message.type != null && message.type !== 'message')) return null
  return typeof message.content === 'string' ? message.content : plainParts(message.content, { typed: true })
}

export function geminiTurnFromBody(body, protocol = 'gemini-session', routeModel = null) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) return null
  const model = routeModel || (typeof body.model === 'string' ? body.model : '')
  if (!MODEL.test(model) || (body.model != null && body.model !== model)) return null
  let text
  let stream = false
  if (protocol === 'gemini') {
    if (Object.keys(body).some((key) => !['model', 'contents'].includes(key))) return null
    const content = Array.isArray(body.contents) && body.contents.length === 1 ? body.contents[0] : null
    if (
      !content ||
      !['user', undefined].includes(content.role) ||
      Object.keys(content).some((key) => !['role', 'parts'].includes(key))
    )
      return null
    text = plainParts(content.parts)
  } else if (protocol === 'openai-chat' || protocol === 'openai-responses' || protocol === 'anthropic') {
    const response = protocol === 'openai-responses'
    const field = response ? 'input' : 'messages'
    const allowed = response ? ['model', 'input', 'stream'] : ['model', 'messages', 'stream']
    if (Object.keys(body).some((key) => !allowed.includes(key))) return null
    if (body.stream != null && typeof body.stream !== 'boolean') return null
    stream = body.stream === true
    if (response) {
      text =
        typeof body.input === 'string'
          ? body.input
          : Array.isArray(body.input) && body.input.length === 1
            ? userMessage(body.input[0], { response: true })
            : null
    } else {
      const message = Array.isArray(body[field]) && body[field].length === 1 ? body[field][0] : null
      text = userMessage(message)
    }
  } else if (protocol === 'gemini-session') {
    if (Object.keys(body).some((key) => !['model', 'input', 'stream'].includes(key))) return null
    if (body.stream != null && typeof body.stream !== 'boolean') return null
    stream = body.stream === true
    text = body.input
  } else {
    return null
  }
  if (!validPrompt(text)) return null
  return { model, text, stream }
}

/**
 * `/v1/messages` answers in the Anthropic Messages shape so an Anthropic client
 * can read it. Only `input_tokens` / `output_tokens` exist there, so the host's
 * `total_tokens` is dropped rather than returned under a field the clients ignore.
 */
function anthropicMessage(turn) {
  return {
    id: `msg_${crypto.randomBytes(12).toString('hex')}`,
    type: 'message',
    role: 'assistant',
    model: turn.model,
    content: turn.text ? [{ type: 'text', text: turn.text }] : [],
    stop_reason: 'end_turn',
    stop_sequence: null,
    usage: { input_tokens: turn.usage?.input_tokens || 0, output_tokens: turn.usage?.output_tokens || 0 },
  }
}

function anthropicStream(turn) {
  const message = anthropicMessage(turn)
  const events = [
    { type: 'message_start', message: { ...message, content: [], stop_reason: null } },
    { type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } },
    { type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: turn.text } },
    { type: 'content_block_stop', index: 0 },
    {
      type: 'message_delta',
      delta: { stop_reason: 'end_turn', stop_sequence: null },
      usage: { output_tokens: turn.usage?.output_tokens || 0 },
    },
    { type: 'message_stop' },
  ]
  return events.map((event) => `event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`)
}

function responsesStream(turn) {
  const response = responsesOutput(turn)
  const item = response.output[0]
  const content = item.content[0]
  const events = [
    ['response.created', { response: { ...response, status: 'in_progress', output: [] } }],
    ['response.output_item.added', { output_index: 0, item: { ...item, status: 'in_progress', content: [] } }],
    ['response.content_part.added', { output_index: 0, content_index: 0, part: { ...content, text: '' } }],
    ['response.output_text.delta', { output_index: 0, content_index: 0, delta: turn.text }],
    ['response.output_text.done', { output_index: 0, content_index: 0, text: turn.text }],
    ['response.content_part.done', { output_index: 0, content_index: 0, part: content }],
    ['response.output_item.done', { output_index: 0, item }],
    ['response.completed', { response }],
  ]
  return events.map(([type, data]) => `event: ${type}\ndata: ${JSON.stringify({ type, ...data })}\n\n`)
}

function googleUsage(usage = {}) {
  const input = usage.input_tokens || 0
  const output = usage.output_tokens || 0
  return {
    promptTokenCount: input,
    candidatesTokenCount: output,
    totalTokenCount: usage.total_tokens || input + output,
  }
}

function chatCompletion(turn) {
  return {
    id: `chatcmpl_${crypto.randomBytes(12).toString('hex')}`,
    object: 'chat.completion',
    created: Math.floor(Date.now() / 1000),
    model: turn.model,
    choices: [{ index: 0, message: { role: 'assistant', content: turn.text }, finish_reason: 'stop' }],
    usage: {
      prompt_tokens: turn.usage?.input_tokens || 0,
      completion_tokens: turn.usage?.output_tokens || 0,
      total_tokens: turn.usage?.total_tokens || 0,
    },
  }
}

function responsesOutput(turn) {
  return {
    id: `resp_${crypto.randomBytes(12).toString('hex')}`,
    object: 'response',
    status: 'completed',
    model: turn.model,
    output: [
      {
        id: `msg_${crypto.randomBytes(12).toString('hex')}`,
        type: 'message',
        role: 'assistant',
        status: 'completed',
        content: [{ type: 'output_text', text: turn.text, annotations: [] }],
      },
    ],
    usage: {
      input_tokens: turn.usage?.input_tokens || 0,
      output_tokens: turn.usage?.output_tokens || 0,
      total_tokens: turn.usage?.total_tokens || 0,
    },
  }
}

function googleOutput(turn) {
  return {
    candidates: [{ content: { role: 'model', parts: [{ text: turn.text }] }, finishReason: 'STOP', index: 0 }],
    usageMetadata: googleUsage(turn.usage),
    modelVersion: turn.response_model || turn.model,
  }
}

function writeStream(res, events) {
  res.writeHead(200, {
    'Content-Type': 'text/event-stream; charset=utf-8',
    'Cache-Control': 'no-cache',
    Connection: 'keep-alive',
  })
  for (const event of events) res.write(event)
  res.end()
}

function protocolErrorBody(protocol, status, code, message, details = null, errorType = null) {
  const body = formatGeminiProtocolError(protocol, status, code, message, details)
  if (protocol !== 'gemini' && body?.error && typeof body.error === 'object') {
    const effectiveType =
      errorType || (code === ErrorCode.REFUSAL_GUARD || code === ErrorCode.POLICY_BLOCKED ? ErrorType.POLICY : null)
    if (effectiveType) body.error.type = effectiveType
  }
  return body
}

function protocolStreamErrorFrame(protocol, status, code, message, details = null, errorType = null) {
  const payload = protocolErrorBody(protocol, status, code, message, details, errorType)
  if (protocol === 'anthropic' || protocol === 'openai-responses') {
    return `event: error\ndata: ${JSON.stringify({ type: 'error', error: payload.error })}\n\n`
  }
  if (protocol === 'openai-chat') {
    return `data: ${JSON.stringify(payload)}\n\ndata: [DONE]\n\n`
  }
  return `data: ${JSON.stringify(payload)}\n\n`
}

export function googleModelEntry(model) {
  const id = typeof model === 'string' ? model.trim() : String(model?.id || '').trim()
  const baseEntry =
    model && typeof model === 'object' && model.capabilities && typeof model.capabilities === 'object'
      ? model
      : id
        ? buildGeminiPublicModelEntry(id, {
            ownedBy: typeof model === 'object' ? model?.owned_by || null : null,
          })
        : null
  const caps = baseEntry?.capabilities && typeof baseEntry.capabilities === 'object' ? baseEntry.capabilities : {}
  const thinkingSupported = Boolean(caps.thinking?.supported ?? caps.supports_thinking)
  const supportedThinkingLevels = thinkingSupported
    ? sortEfforts(Array.isArray(caps.supported_efforts) ? caps.supported_efforts : [])
    : []
  const inputLimitRaw = Number(
    (typeof model === 'object' && (model?.max_input_tokens ?? model?.inputTokenLimit)) ??
      baseEntry?.max_input_tokens ??
      caps.context_window,
  )
  const outputLimitRaw = Number(
    (typeof model === 'object' && (model?.max_tokens ?? model?.outputTokenLimit)) ??
      baseEntry?.max_tokens ??
      caps.max_tokens,
  )
  const defaultThinkingLevel = !thinkingSupported
    ? 'off'
    : isAntigravityPolicyModelId(id)
      ? resolveGeminiDefaultEffort(id, {
          availableTiers: supportedThinkingLevels.length ? supportedThinkingLevels : null,
        }) || DEFAULT_GEMINI_EFFORT
      : caps.min_effort || (supportedThinkingLevels[0] ?? null)

  return {
    name: `models/${id}`,
    baseModelId: id,
    displayName:
      (typeof model === 'object' && (model?.displayName || model?.display_name)) || baseEntry?.display_name || id,
    supportedGenerationMethods: ['generateContent', 'streamGenerateContent'],
    thinking: thinkingSupported,
    ...(Number.isFinite(inputLimitRaw) && inputLimitRaw > 0 ? { inputTokenLimit: inputLimitRaw } : {}),
    ...(Number.isFinite(outputLimitRaw) && outputLimitRaw > 0 ? { outputTokenLimit: outputLimitRaw } : {}),
    supportedThinkingLevels,
    defaultThinkingLevel,
    capabilities: caps,
  }
}

export function formatGoogleModelList(models = []) {
  return {
    models: (Array.isArray(models) ? models : [])
      .filter((m) => (typeof m === 'string' ? m : m?.id))
      .map(googleModelEntry),
  }
}

function publicModels(catalog, req) {
  return filterModelCatalogForKey({ object: 'list', data: catalog.models }, req)
}

function googleModelList(catalog, req) {
  return formatGoogleModelList(publicModels(catalog, req).data)
}

function findCatalogModel(models, requestedId, { allowUnprefixedNonGemini = false } = {}) {
  const raw = String(requestedId || '')
    .trim()
    .replace(/^models\//i, '')
  if (!raw || isBlockedUpstreamGeminiModel(raw)) return null
  const list = Array.isArray(models) ? models : []
  const wantLower = raw.toLowerCase()
  const exact = list.find((m) => String(m?.id || '').toLowerCase() === wantLower)
  if (exact) return exact
  const activePolicy = getGeminiModelPolicy()
  const aliasMap = getGeminiPolicyAliasMap(activePolicy)
  if (wantLower.startsWith('ag-claude-') || wantLower.startsWith('antigravity-claude-') || /^claude-/i.test(raw)) {
    return null
  }
  if (!allowUnprefixedNonGemini && !isAntigravityRoutedModel(raw) && !Object.hasOwn(aliasMap, wantLower)) {
    return null
  }
  const canonical = String(
    resolveCanonicalGeminiModelId(raw, { policy: activePolicy })?.canonicalId || '',
  ).toLowerCase()
  if (!isGeminiModelEnabled(activePolicy, raw)) return null
  if (!canonical || canonical === wantLower) return null
  return list.find((m) => String(m?.id || '').toLowerCase() === canonical) || null
}

function beginSse(res, extraHeaders = null) {
  res.writeHead(200, {
    'Content-Type': 'text/event-stream; charset=utf-8',
    'Cache-Control': 'no-cache',
    Connection: 'keep-alive',
    ...(extraHeaders || {}),
  })
}

function logProtocolName(protocol) {
  switch (protocol) {
    case 'anthropic':
      return 'anthropic.messages'
    case 'openai-chat':
      return 'openai.chat'
    case 'openai-responses':
      return 'openai.responses'
    case 'gemini':
      return 'google.gemini'
    default:
      return 'google.gemini.session'
  }
}

const CODEX_PASSTHROUGH_HEADER_KEYS = Object.freeze([
  'x-codex-turn-metadata',
  'x-codex-exclude-stream-fields',
  'x-craggemini-compact',
  'x-claude-code-compaction',
  'x-claude-code-request-class',
  'x-stainless-helper',
  'x-stainless-helper-method',
])

function extractCodexPassthroughHeaders(rawHeaders) {
  if (!rawHeaders || typeof rawHeaders !== 'object') return null
  const out = {}
  for (const [k, v] of Object.entries(rawHeaders)) {
    const lower = String(k).toLowerCase()
    if (!CODEX_PASSTHROUGH_HEADER_KEYS.includes(lower)) continue
    const rawVal = Array.isArray(v) ? v[0] : v
    if (typeof rawVal !== 'string') continue
    const clean = rawVal.replace(/[\r\n\x00-\x1f\x7f]/g, '').trim()
    if (clean) out[lower] = clean.slice(0, 4096)
  }
  return Object.keys(out).length ? out : null
}

function extractGeminiSessionId(req, body, sessionPathId = '') {
  const fromSsot = extractCallerSession({ inbound: body, body, headers: req?.headers || {} })
  if (fromSsot) return fromSsot
  if (typeof body?.previous_response_id === 'string' && isValidPreviousResponseId(body.previous_response_id)) {
    return sanitizeExplicitSessionId(body.previous_response_id)
  }
  if (typeof body?.metadata?.user_id === 'string') {
    const rawUser = sanitizeExplicitSessionId(body.metadata.user_id)
    if (rawUser) {
      const match = /_session_([A-Za-z0-9._-]+)$/.exec(rawUser)
      return match ? match[1] : rawUser
    }
  }
  return typeof sessionPathId === 'string' ? sanitizeExplicitSessionId(sessionPathId) : ''
}

export function createGeminiPublicHandler({
  json,
  readBody,
  scheduler,
  stickyRouter = null,
  schedulerRuntime = null,
  getSchedulerRuntime = null,
  requestLog = null,
  groupsRepo = null,
  apiKeyStore = null,
  getRoutingConfig = null,
  getHealthMonitor = null,
  cfg = null,
  settings = null,
  refusalGuards = null,
  refusalDevices = null,
  refusalSessions = null,
  preDispatch = null,
  poolsRepo = null,
  geminiOwnerMap = null,
  afoBackendModeStore = null,
  supplierTagStore = null,
  afoKeyMetaStore = null,
  geminiMockStore = null,
  geminiOwnersRepo = null,
  slotRegistry = null,
  lifecycleTracker = null,
}) {
  const effectiveMockStore = geminiMockStore || new GeminiMockStore()
  const handleGeminiMockPublic = createGeminiMockPublicHandler({
    mockStore: effectiveMockStore,
    geminiOwnersRepo,
    requestLog,
    groupsRepo,
    apiKeyStore,
    json,
    readBody,
  })
  const resolveRuntime = () =>
    (typeof getSchedulerRuntime === 'function' ? getSchedulerRuntime() : schedulerRuntime) || null
  const geminiScopeFromReq = (req) => {
    const rec = req?.apiKeyRecord || null
    if (req.apiKeyKind === 'managed' && rec?.id && afoBackendModeStore?.getConfig?.().enabled && afoKeyMetaStore) {
      const keyMeta = afoKeyMetaStore.get(rec.id)
      if (keyMeta?.role === 'buyer') {
        const buyerScope = resolveAfoBuyerResourceScope({
          keyRecord: rec,
          keyMeta,
          backendModeStore: afoBackendModeStore,
          supplierTagStore,
          geminiEnvs: afoBackendModeStore.getConfig().gemini_mock ? effectiveMockStore.list() : null,
        })
        if (buyerScope) {
          return { ownerScope: buyerScope.geminiOwnerScope, allowedEnvIds: buyerScope.allowedGeminiEnvs }
        }
      }
    }
    const policy = req.apiKeyKind === 'managed' ? keyTierPolicyFromRecord(rec) : null
    // In production `apiKeyStore.users` resolves whether `user_id` is an admin or tenant.
    // When invoked standalone without a users repo, a `gemini`-group key without an explicit
    // `owner_id` or `tenant` tier defaults to `PLATFORM_SCOPE` (only admins can create `gemini` keys).
    const ownerScope =
      !apiKeyStore?.users && !policy?.owner_id && policy?.permission_tier !== 'tenant' && rec?.group_type === 'gemini'
        ? PLATFORM_SCOPE
        : ownerScopeFromRequest(req, apiKeyStore?.users)
    const allowedEnvIds =
      policy?.permission_tier === 'resource'
        ? policy.allowed_gemini_envs
        : policy?.allowed_gemini_envs?.length
          ? policy.allowed_gemini_envs
          : null
    return { ownerScope, allowedEnvIds }
  }
  const resolveGeminiPoolAccess = (req, { model = null, ownerScope = null, geminiEnvs = null } = {}) => {
    const requestedPoolId = requestedPoolIdFromHeaders(req?.headers || {})
    const rec = req?.apiKeyRecord || null
    const explicitIntent =
      Boolean(requestedPoolId) ||
      rec?.pool_binding_mode === 'strict_pool' ||
      Boolean(rec?.default_pool_id) ||
      (Array.isArray(rec?.allowed_pool_ids) && rec.allowed_pool_ids.length > 0)
    if (!poolsRepo && !isDbOpen() && !explicitIntent) {
      return {
        ok: true,
        status: 200,
        code: null,
        mode: 'legacy_scope',
        legacy: true,
        isDowngraded: false,
        originPool: null,
        effectivePool: null,
        allowedPoolIds: [],
        allowedMembers: null,
        allowedGeminiEnvIds: null,
        allowedModels: [],
      }
    }
    return resolvePoolAccessForKey({
      key: rec,
      apiKeyKind: req?.apiKeyKind || null,
      requestedPoolId,
      model,
      poolsRepo: poolsRepo || null,
      geminiEnvs,
      geminiOwnerMap: typeof geminiOwnerMap === 'function' ? geminiOwnerMap() : geminiOwnerMap,
      ownerScope,
    })
  }
  const narrowGeminiScope = (scope, poolAccess) => {
    if (!poolAccess || poolAccess.legacy) return scope
    const poolEnvIds = Array.isArray(poolAccess.allowedGeminiEnvIds) ? poolAccess.allowedGeminiEnvIds : []
    const allowedEnvIds = Array.isArray(scope.allowedEnvIds)
      ? scope.allowedEnvIds.filter((id) => poolEnvIds.includes(id))
      : [...poolEnvIds]
    return { ...scope, allowedEnvIds }
  }
  async function runGeminiPublic(
    req,
    res,
    {
      logBag: externalLogBag = null,
      logCtx: externalLogCtx = null,
      catalogSnapshot = null,
      preDispatchDecision = null,
      logExit = null,
    } = {},
  ) {
    res.setHeader('Cache-Control', 'no-store')
    const keyGroupType =
      req.apiKeyKind === 'master' ? 'all' : req.apiKeyKind === 'managed' ? req.apiKeyRecord?.group_type || 'all' : null
    const poolGrantsGeminiKey =
      Boolean(req._poolAccess?.ok) &&
      req._poolAccess.legacy === false &&
      (req._poolAccess.allowedGeminiEnvIds?.length || 0) > 0
    const reqPath = String(req.url || '/').split('?')[0]
    if (keyGroupType !== 'gemini' && keyGroupType !== 'all' && !poolGrantsGeminiKey) {
      if (isGeminiResponsesCompactPath(reqPath)) {
        return json(
          res,
          404,
          protocolErrorBody(
            'openai-responses',
            404,
            'unsupported_endpoint',
            `${reqPath} is only supported for Gemini models`,
          ),
        )
      }
      return json(res, 403, {
        error: {
          type: 'permission_error',
          code: 'gemini_key_required',
          message: 'This endpoint requires a Gemini or all-access API key.',
        },
      })
    }
    const baseGeminiScope = geminiScopeFromReq(req)
    if (afoBackendModeStore?.getConfig?.().gemini_mock) {
      return handleGeminiMockPublic(req, res, {
        ownerScope: baseGeminiScope.ownerScope,
        allowedEnvIds: baseGeminiScope.allowedEnvIds,
        logBag: externalLogBag,
        logCtx: externalLogCtx,
      })
    }
    const pinnedGeminiEnvId = parseMasterPinnedGeminiEnvId(req)
    const panelDiagnostics = Boolean(pinnedGeminiEnvId)
    const url = new URL(req.url || PUBLIC_PATH, 'http://127.0.0.1')
    const googleModels = url.pathname === '/v1beta/models'
    const singleModelGet = req.method === 'GET' ? parseGeminiModelGetPath(url.pathname) : null
    if (
      req.method === 'GET' &&
      ([PUBLIC_PATH, '/v1/models', '/models', '/v1beta/models'].includes(url.pathname) || singleModelGet)
    ) {
      const modelsPoolAccess = resolveGeminiPoolAccess(req, { ownerScope: baseGeminiScope.ownerScope })
      if (!modelsPoolAccess.ok) {
        const status = modelsPoolAccess.status || 403
        const code = modelsPoolAccess.code || 'pool_unavailable'
        const message = modelsPoolAccess.message || '分组池不可用'
        return json(
          res,
          status,
          protocolErrorBody(
            googleModels || singleModelGet?.version === 'v1beta' ? 'gemini' : 'openai-chat',
            status,
            code,
            message,
          ),
        )
      }
      const effectiveModelScope = narrowGeminiScope(baseGeminiScope, modelsPoolAccess)
      try {
        const catalog = await scheduler.catalog(effectiveModelScope)
        const poolFilteredList = filterModelsForPoolAccess(publicModels(catalog, req), modelsPoolAccess, {
          geminiEnvs: Array.isArray(catalog?.accounts) ? catalog.accounts : null,
        })
        if (singleModelGet) {
          const hit = findCatalogModel(poolFilteredList.data, singleModelGet.model, {
            allowUnprefixedNonGemini: keyGroupType === 'gemini' || panelDiagnostics,
          })
          if (!hit) {
            return json(
              res,
              404,
              protocolErrorBody(
                singleModelGet.version === 'v1beta' ? 'gemini' : 'openai-chat',
                404,
                'gemini_model_unavailable',
                `Model not found: ${singleModelGet.model}`,
              ),
            )
          }
          return json(res, 200, singleModelGet.version === 'v1beta' ? googleModelEntry(hit) : hit)
        }
        return json(res, 200, googleModels ? formatGoogleModelList(poolFilteredList.data) : poolFilteredList)
      } catch (error) {
        const mapped = publicError(error)
        const overloadType = mapped.body?.error?.type === ErrorType.OVERLOADED ? ErrorType.OVERLOADED : null
        return json(
          res,
          mapped.status,
          protocolErrorBody(
            googleModels || singleModelGet?.version === 'v1beta' ? 'gemini' : 'openai-chat',
            mapped.status,
            mapped.body.error.code,
            mapped.body.error.message,
            null,
            overloadType,
          ),
        )
      }
    }
    const session = /^\/v1\/gemini\/sessions\/([A-Za-z0-9][A-Za-z0-9._-]{0,127})$/.exec(url.pathname)
    const messages = url.pathname === '/v1/messages' || url.pathname === '/messages'
    const chat = url.pathname === '/v1/chat/completions' || url.pathname === '/chat/completions'
    const isResponsesCompact = isGeminiResponsesCompactPath(url.pathname)
    const responses = url.pathname === '/v1/responses' || url.pathname === '/responses' || isResponsesCompact
    const google = parseGeminiGeneratePath(url.pathname)
    if (req.method !== 'POST' || !(session || messages || chat || responses || google)) {
      return json(res, 404, { error: { code: 'not_found', message: 'not found' } })
    }
    const protocol = google
      ? 'gemini'
      : messages
        ? 'anthropic'
        : chat
          ? 'openai-chat'
          : responses
            ? 'openai-responses'
            : 'gemini-session'
    const healthMonitor = typeof getHealthMonitor === 'function' ? getHealthMonitor() : null
    const hpCfg = healthMonitor?.getConfig?.()
    const globalProbeDefaultEnabled = hpCfg?.cache_default?.enabled === true
    const geminiProtocolAllowed =
      typeof getRoutingConfig === 'function'
        ? isGeminiProtocolAllowed(logProtocolName(protocol), getRoutingConfig())
        : { ok: true }
    if (!geminiProtocolAllowed.ok && (!globalProbeDefaultEnabled || protocol === 'gemini-session')) {
      return json(
        res,
        geminiProtocolAllowed.status || 403,
        protocolErrorBody(
          protocol,
          geminiProtocolAllowed.status || 403,
          geminiProtocolAllowed.code,
          geminiProtocolAllowed.message,
        ),
      )
    }
    const routeStream = google ? google.stream : undefined
    const modelFromPath = google ? google.model : null
    const bodyLimit = protocol === 'gemini-session' ? 256 * 1024 : 64 * 1024 * 1024

    const ownLogCtx =
      !externalLogBag && requestLog?.start
        ? requestLog.start(req, { protocol: logProtocolName(protocol), pathName: url.pathname })
        : null
    const activeLogCtx = externalLogCtx || ownLogCtx
    const startedAt = activeLogCtx?.t0 || Date.now()
    const logBag = externalLogBag || {}
    if (logBag.outbound_headers_source === 'unavailable') logBag.outbound_headers_source = null
    if (ownLogCtx) {
      res._kinRequestId = ownLogCtx.request_id
      requestLog?.bindLifecycle?.(ownLogCtx, req, res)
      // Register tapResponse before our finish listener so ctx.response has final status/headers/body.
      requestLog?.tapResponse?.(ownLogCtx, res)
    }
    let ownLogStatusOverride = null
    const ownLogPersister = ownLogCtx
      ? bindResponseLogPersistence(
          res,
          (statusCode) => {
            try {
              const groupId = req.apiKeyRecord?.group_id ?? 1
              requestLog.finish(ownLogCtx, {
                status: statusCode ?? ownLogStatusOverride ?? (res.statusCode || 0),
                api_key_kind: req.apiKeyKind || null,
                api_key_id: req.apiKeyRecord?.id || null,
                user_id: req.apiKeyRecord?.user_id ?? null,
                group_id: groupId,
                rate_multiplier: groupsRepo?.rateMultiplier?.(groupId) ?? 1,
                ...logBag,
              })
            } catch {
              requestLog?.abort?.(ownLogCtx)
            }
          },
          { requestLog, logCtx: ownLogCtx },
        )
      : null
    if (logExit) logExit.persister = ownLogPersister
    const finishOwnLog = (statusCode) => {
      if (!ownLogCtx) return
      ownLogPersister?.persist(statusCode)
    }
    const hasFinishHook = Boolean(ownLogPersister?.hasFinishHook)
    const respondJson = (statusCode, payload) => {
      const out = json(res, statusCode, payload)
      if (ownLogCtx && !hasFinishHook) finishOwnLog(statusCode)
      return out
    }

    let body = req.body
    if (body == null) {
      try {
        body = await readBody(req, bodyLimit)
      } catch (error) {
        const status = error?.status || 400
        const bodyError = error?.body?.error || error
        const code = status === 413 ? 'body_too_large' : bodyError?.code || 'request_body_error'
        const message =
          status === 413
            ? `Request body exceeds limit of ${bodyLimit} bytes.`
            : code === 'invalid_json'
              ? 'Invalid JSON request body.'
              : 'Could not read request body.'
        logBag.error_code = code
        logBag.error_message = message
        logBag.final_state = 'failed'
        logBag.attempt_count = 0
        return respondJson(status, protocolErrorBody(protocol, status, code, message))
      }
    }
    if (activeLogCtx?.mode === 'debug' && logBag.inbound_body == null) {
      logBag.inbound_body = body
    }
    if (logBag.inbound_summary == null) {
      logBag.inbound_summary = summarizeBody(body)
    }

    const supportsStream = typeof scheduler.stream === 'function'
    let parsed = null
    let requested = null
    if (supportsStream) {
      try {
        parsed = parseInboundToGemini(protocol, body, {
          routeModel: modelFromPath,
          routeStream,
          headers: req.headers,
        })
      } catch (error) {
        const status = Number.isInteger(error?.status) ? error.status : 400
        const code = typeof error?.code === 'string' ? error.code : 'gemini_invalid_request'
        const msg = error?.message || 'Invalid Gemini request.'
        logBag.error_code = code
        logBag.error_message = msg
        if (error?.details && typeof error.details === 'object') {
          logBag.error_details = error.details
        }
        logBag.final_state = 'failed'
        logBag.attempt_count = 0
        return respondJson(status, protocolErrorBody(protocol, status, code, msg, error?.details))
      }
    } else {
      requested = geminiTurnFromBody(body, detectGeminiInboundBodyProtocol(protocol, body), modelFromPath)
      if (!requested) {
        const status = 400
        logBag.error_code = 'gemini_unsupported_turn'
        logBag.error_message =
          'This CRAGGemini route accepts one plain-text user turn without tools or generation settings.'
        logBag.final_state = 'failed'
        logBag.attempt_count = 0
        return respondJson(
          status,
          protocolErrorBody(
            protocol,
            status,
            'gemini_unsupported_turn',
            'This CRAGGemini route accepts one plain-text user turn without tools or generation settings.',
          ),
        )
      }
    }

    const targetModel = supportsStream ? parsed.model : requested.model
    if (isResponsesCompact && !isGeminiCompactModel(targetModel)) {
      const msg = `${url.pathname} is only supported for Gemini models`
      logBag.error_code = 'unsupported_endpoint'
      logBag.error_message = msg
      logBag.final_state = 'failed'
      return respondJson(404, protocolErrorBody('openai-responses', 404, 'unsupported_endpoint', msg))
    }
    const wantStream =
      protocol === 'gemini-session' ? false : (supportsStream ? parsed.stream : requested.stream) === true
    const stickyHeader = extractGeminiSessionId(req, body, session?.[1])
    logBag.model = targetModel
    logBag.requested_model = targetModel
    logBag.stream = wantStream
    logBag.has_tools = Boolean(
      supportsStream
        ? parsed?.tools?.length > 0 ||
            parsed?.webSearch ||
            parsed?.googleTools?.length > 0 ||
            parsed?.requiredCapabilities?.includes('tools')
        : false,
    )
    logBag.attempt_count = 0
    const defaultGeminiEffort = resolveGeminiDefaultEffort(targetModel)
    const impliedModelEffort = extractImpliedModelEffort(targetModel)
    const thinkingDisabled = Boolean(parsed?.thinkingDisabled || parsed?.thinking?.disabled)
    const requestedEffort = thinkingDisabled
      ? null
      : parsed?.thinking?.effort ||
        reasoningEffortOf(body) ||
        (impliedModelEffort && impliedModelEffort !== 'none' ? impliedModelEffort : null)
    logBag.reasoning_effort = resolveGeminiReasoningEffort({
      inbound: body,
      parsed,
      model: targetModel,
      defaultEffort: defaultGeminiEffort,
    })
    const inboundSessionId = sessionIdForLog(logBag.session_id) || sessionIdForLog(stickyHeader)
    logBag.session_id = inboundSessionId
    logBag.outbound_session_id = inboundSessionId
    requestLog?.updatePhase?.(activeLogCtx?.request_id, {
      session_id: inboundSessionId,
    })

    const denied = keyModelError(req, targetModel, { anthropic: messages })
    if (denied) {
      logBag.error_code = denied.body.error.code
      logBag.error_message = denied.body.error.message
      logBag.final_state = 'failed'
      return respondJson(
        denied.status,
        protocolErrorBody(protocol, denied.status, denied.body.error.code, denied.body.error.message),
      )
    }

    const tryServeGeminiHealthProbe = () => {
      if (!healthMonitor || panelDiagnostics || protocol === 'gemini-session') return false
      if (!isGeminiSeriesId(targetModel) && !globalProbeDefaultEnabled) return false
      const canonicalProtocol = logProtocolName(protocol)
      const healthBody =
        body && typeof body === 'object' && !Array.isArray(body)
          ? { ...body, model: targetModel }
          : { model: targetModel }
      const healthDecision = healthMonitor.decide?.(req.headers, healthBody, canonicalProtocol, { model: targetModel })
      if (healthDecision?.action !== 'cache') return false
      const currentHpCfg = healthMonitor.getConfig?.()
      const cached = synthesizeProtocolResponse(
        canonicalProtocol,
        healthBody,
        healthDecision.snapshot || {},
        currentHpCfg,
      )
      if (!cached) return false
      const snapUsage = healthDecision.snapshot?.body?.usage || { input_tokens: 0, output_tokens: 0 }
      logBag.via = healthDecision.via
      logBag.attempt_count = 0
      logBag.vm_id = healthDecision.snapshot?.vm_id || null
      logBag.upstream_model = healthDecision.snapshot?.model || targetModel
      logBag.usage = {
        input_tokens: snapUsage.input_tokens || 0,
        output_tokens: snapUsage.output_tokens || 0,
      }
      logBag.stop_reason = healthDecision.snapshot?.body?.stop_reason || 'end_turn'
      logBag.final_state = healthDecision.via
      logBag.first_token_ms = Math.max(0, Date.now() - startedAt)
      if (wantStream) {
        const sse = formatHealthSse(canonicalProtocol, healthBody, healthDecision.snapshot || {}, currentHpCfg)
        writeStream(res, [sse])
        if (ownLogCtx && !hasFinishHook) finishOwnLog(200)
        return true
      }
      respondJson(200, cached)
      return true
    }

    if (globalProbeDefaultEnabled && tryServeGeminiHealthProbe()) {
      return
    }
    if (!geminiProtocolAllowed.ok) {
      return respondJson(
        geminiProtocolAllowed.status || 403,
        protocolErrorBody(
          protocol,
          geminiProtocolAllowed.status || 403,
          geminiProtocolAllowed.code,
          geminiProtocolAllowed.message,
        ),
      )
    }
    if (
      keyGroupType === 'all' &&
      !panelDiagnostics &&
      !isAntigravityRoutedModel(targetModel, { aliasMap: getGeminiPolicyAliasMap() })
    ) {
      const msg = 'All-access keys must address Antigravity non-Gemini models with the ag- prefix.'
      logBag.error_code = 'gemini_model_unavailable'
      logBag.error_message = msg
      logBag.final_state = 'failed'
      return respondJson(404, protocolErrorBody(protocol, 404, 'gemini_model_unavailable', msg))
    }

    // Fail-Closed pool authorization BEFORE JEV and BEFORE Gemini slot admission.
    // Google/Gemini pools never inject Anthropic System Prompt policies.
    const ownGeminiOwnerMap = typeof geminiOwnerMap === 'function' ? geminiOwnerMap() : geminiOwnerMap
    const hasCatalogAccounts = Array.isArray(catalogSnapshot?.accounts)
    const canReusePoolAccess =
      Boolean(req._poolAccess) &&
      (!ownGeminiOwnerMap || req._poolAccess._geminiOwnerMapChecked === true) &&
      (!hasCatalogAccounts || req._poolAccess._geminiEnvsChecked === true)
    // Membership is checked against the static inventory: a quota pause is not a membership or
    // model-access change. Only a caller-supplied runnable snapshot is replaced; without one the check
    // keeps its previous inputs.
    let poolGeminiEnvs = hasCatalogAccounts ? catalogSnapshot.accounts : null
    if (!canReusePoolAccess && hasCatalogAccounts && typeof scheduler?.catalog === 'function') {
      const inventory = await scheduler.catalog({ ...baseGeminiScope, includeUnschedulable: true }).catch(() => null)
      if (Array.isArray(inventory?.accounts)) poolGeminiEnvs = inventory.accounts
    }
    const poolAccess = canReusePoolAccess
      ? req._poolAccess
      : resolveGeminiPoolAccess(req, {
          model: targetModel,
          ownerScope: baseGeminiScope.ownerScope,
          geminiEnvs: poolGeminiEnvs,
        })
    if (!poolAccess.ok) {
      const status = poolAccess.status || 403
      const code = poolAccess.code || 'pool_unavailable'
      const message = poolAccess.message || '分组池不可用'
      logBag.error_code = code
      logBag.error_message = message
      logBag.final_state = 'policy_blocked'
      logBag.attempt_count = 0
      return respondJson(status, protocolErrorBody(protocol, status, code, message))
    }
    if (poolAccess.effectivePool?.id) {
      logBag.resolved_pool_id = poolAccess.effectivePool.id
    }
    // For managed pools (legacy === false), Rust Stage 0/4 is the sole pool membership
    // authority (origin_pool_id + allowed_pool_ids + fallback_pool_id); do not lock POST
    // inference `allowedEnvIds` to originPool only, which would truncate Stage 4 fallback.
    const geminiScope = poolAccess.legacy
      ? baseGeminiScope
      : { ownerScope: baseGeminiScope.ownerScope, allowedEnvIds: null }

    // Bypasses #1-#4 closed: every public Gemini inference call must clear the
    // unified pre-dispatch JEV gate BEFORE any Gemini account/slot reservation.
    const geminiRiskState = await resolveRiskReposAsync({ settings, refusalGuards, refusalDevices, refusalSessions })
    const baseGeminiIdentity = resolveAuditSessionIdentity({
      inbound: body,
      body,
      headers: req.headers,
      principal: riskPrincipal(req),
      trustDevice: requestTrustsInboundDevice(req),
    })
    const explicitGeminiIdentity =
      !baseGeminiIdentity.sessionId && stickyHeader
        ? { ...baseGeminiIdentity, sessionId: stickyHeader }
        : baseGeminiIdentity
    const geminiIdentity = explicitGeminiIdentity.sessionId
      ? explicitGeminiIdentity
      : resolveAuditSessionIdentity({
          inbound: body,
          body,
          headers: req.headers,
          identity: explicitGeminiIdentity,
          principal: explicitGeminiIdentity.principal || riskPrincipal(req),
          channel: 'gemini',
          apiKeyId: req.apiKeyRecord?.id || '',
          model: targetModel,
        })
    const existingDecision = preDispatchDecision || req._preDispatchDecision || null
    let gateDecision = isTrustedGateDecision(existingDecision) ? existingDecision : null
    if (!gateDecision) {
      const scopeGeminiEnvs = Array.isArray(poolGeminiEnvs)
        ? poolGeminiEnvs
        : typeof scheduler?.listEnvironments === 'function'
          ? scheduler.listEnvironments()
          : []
      const candidateAccounts = projectGeminiCandidateAccounts(scopeGeminiEnvs, {
        allowedEnvIds: geminiScope?.allowedEnvIds || null,
        ownerScope: geminiScope?.ownerScope || null,
      })
      const preDispatchInput = {
        req,
        inbound: body,
        body:
          body && typeof body === 'object' && !Array.isArray(body) && targetModel && !body.model
            ? { ...body, model: targetModel }
            : body,
        headers: req.headers,
        identity: geminiIdentity,
        distillRules: cfg?.distill,
        policy: geminiRiskState.policy,
        settings,
        repo: geminiRiskState.repo,
        devices: geminiRiskState.devices,
        sessions: geminiRiskState.sessions,
        requestId: activeLogCtx?.request_id || '',
        candidateAccounts,
        poolJevProfile:
          poolAccess.effectivePool?.jev_profile || req.poolJevProfile || req.apiKeyRecord?.jev_profile || null,
        zeroInject:
          resolveCragGeminiPromptPolicy(typeof getRoutingConfig === 'function' ? getRoutingConfig() : {}).preset ===
          'zero',
        channel: 'gemini',
        backend: 'oauth',
        openaiPlatform: false,
      }
      gateDecision =
        typeof preDispatch === 'function'
          ? await preDispatch(preDispatchInput)
          : await runUnifiedPreDispatch(preDispatchInput)
    }
    if (gateDecision?.action === 'block') {
      logBag.via = gateDecision.via || 'jev'
      logBag.attempt_count = 0
      logBag.final_state = gateDecision.final_state || 'policy_blocked'
      logBag.error_code = gateDecision.error_code || 'policy_blocked'
      logBag.error_message = gateDecision.message || '请求被协议拦截'
      if (gateDecision.error_details) {
        logBag.error_details = { ...(logBag.error_details || {}), ...gateDecision.error_details }
      }
      logBag.intercept = gateDecision.intercept || null
      logBag.jev_state = gateDecision.jev_state || null
      const retryAfter = gateDecision.retry_after_sec || gateDecision.error?.retryAfterSec
      if (retryAfter) res.setHeader?.('Retry-After', String(retryAfter))
      const clientErr = clientBlockErrorOf(gateDecision)
      if (clientErr.details?.retryable === false) res.setHeader?.('x-should-retry', 'false')
      return respondJson(
        clientErr.status,
        protocolErrorBody(protocol, clientErr.status, clientErr.code, clientErr.message, clientErr.details),
      )
    }
    if (gateDecision?.intercept && !logBag.intercept) logBag.intercept = gateDecision.intercept
    if (gateDecision?.jev_passed) {
      logBag._jevPassed = true
      if (gateDecision.jev_state) logBag._jevPassState = gateDecision.jev_state
      if (gateDecision.scores) logBag._jevPassScores = gateDecision.scores
    }

    if (!globalProbeDefaultEnabled && tryServeGeminiHealthProbe()) {
      return
    }

    const controller = new AbortController()
    req.once?.('aborted', () => controller.abort())
    res.once?.('close', () => {
      if (!res.writableEnded) controller.abort()
    })

    const resolveGeminiLogMeta = (envId, authMethod) => {
      if (!envId) return { usageAccountId: null, slotCode: null }
      const slotId = canonicalSlotId(envId, 'gemini')
      const activeLc = lifecycleTracker?.getSlotLifecycleSummary?.(slotId) || null
      const slotIdent = slotRegistry?.resolveSlotIdentity?.(envId) || null
      const usageAccountId =
        activeLc?.credential_key ||
        deriveCredentialKey({
          provider: 'gemini',
          email: slotIdent?.email || null,
          authMethod: authMethod === 'api_key' ? 'api_key' : 'oauth',
        }) ||
        `gemini:slot:${envId}`
      return {
        usageAccountId,
        slotCode: slotIdent?.slot_code || activeLc?.slot_code || null,
      }
    }

    let lastOutboundBody = null
    const applyTurnLog = (turn) => {
      const usage = turn?.usage || {}
      const cacheRead = usage.cache_read_input_tokens ?? usage.cache_read_tokens ?? 0
      const rawCacheWrite =
        usage.cache_creation_input_tokens ??
        usage.cache_creation_tokens ??
        usage.cached_write_tokens ??
        usage.cachedWriteTokens
      const cacheWrite =
        rawCacheWrite != null && Number.isFinite(Number(rawCacheWrite)) ? Math.max(0, Number(rawCacheWrite)) : null
      const reasoning = usage.reasoning_tokens ?? 0
      const webSearches =
        Number.isSafeInteger(usage.web_search_requests) && usage.web_search_requests > 0
          ? usage.web_search_requests
          : Array.isArray(turn?.searches) && turn.searches.length > 0
            ? turn.searches.length
            : 0
      const normalizeLoggedModel = (rawName) => {
        const clean = String(rawName || '').replace(/^models\//i, '')
        if (isGeminiSeriesId(clean)) return abstractGeminiModelId(clean, 'google').baseId
        if (isAntigravityPolicyModelId(clean)) return canonicalGeminiPolicyId(clean) || clean
        return rawName
      }
      const baseTargetModel = normalizeLoggedModel(targetModel)
      const turnModel = turn?.model || baseTargetModel
      logBag.model = normalizeLoggedModel(turnModel)
      logBag.requested_model = targetModel
      logBag.upstream_model = turn?.response_model || turn?.upstream_model || turn?.model || targetModel
      logBag.account_id = turn?.account_id || null
      logBag.final_account_id = turn?.account_id || null
      logBag.vm_id = turn?.account_id ? `gemini:${turn.account_id}` : null
      logBag.via = turn?.auth_method === 'api_key' ? 'gemini_api_key' : 'craggemini'
      if (turn?.account_id) {
        const meta = resolveGeminiLogMeta(turn.account_id, turn?.auth_method)
        logBag.usage_account_id = meta.usageAccountId
        if (meta.slotCode) logBag.slot_code = meta.slotCode
      }
      logBag.stop_reason = turn?.stopReason || 'end_turn'
      logBag.final_state = 'verified'
      logBag.attempt_count = Number.isInteger(turn?.attempt_count) ? turn.attempt_count : 1
      logBag.upstream_status = turn?.upstream_status ?? 200
      const resolvedConvId = sessionIdForLog(turn?.conversation_id)
      if (resolvedConvId) {
        logBag.outbound_session_id = resolvedConvId
      }
      if (turn?.local_tool_drain) {
        if (turn.tool_continuation_parent_request_id) {
          logBag.merge_into_request_id = turn.tool_continuation_parent_request_id
          logBag.tool_continuation = {
            ...(resolvedConvId ? { conversation_id: resolvedConvId } : {}),
            tools: Array.isArray(turn.toolCalls) ? turn.toolCalls.map((tc) => tc?.name).filter(Boolean) : [],
          }
        } else {
          logBag.skip_log = true
        }
      }
      if (
        (Array.isArray(turn?.attempts) && turn.attempts.length > 0) ||
        turn?.acp_calibration ||
        turn?.prompt_normalization
      ) {
        logBag.hop_meta = {
          ...logBag.hop_meta,
          via: logBag.via,
          ...(turn.conversation_id ? { conversation_id: turn.conversation_id } : {}),
          ...(Array.isArray(turn?.attempts) && turn.attempts.length > 0 ? { attempts: turn.attempts } : {}),
          ...(turn?.prompt_normalization ? { prompt_normalization: turn.prompt_normalization } : {}),
          ...(turn?.acp_calibration ? { acp_calibration: turn.acp_calibration } : {}),
        }
      }
      const dispatchedModel = turn?.dispatched_model || turn?.upstream_model || turn?.model || targetModel
      logBag.reasoning_effort = resolveGeminiReasoningEffort({
        inbound: body,
        parsed,
        outboundBody: lastOutboundBody,
        model: targetModel,
        upstreamModel: dispatchedModel,
        defaultEffort: turn?.resolved_effort || defaultGeminiEffort,
      })
      logBag.actual_reasoning_effort = resolveActualGeminiReasoningEffort({
        parsed,
        outboundBody: lastOutboundBody,
        upstreamModel: dispatchedModel,
        resolvedEffort: turn?.resolved_effort ?? null,
        defaultEffort: defaultGeminiEffort,
      })
      logBag.usage = {
        input_tokens: usage.input_tokens || 0,
        output_tokens: usage.output_tokens || 0,
        ...(cacheRead > 0 ? { cache_read_input_tokens: cacheRead, cache_read_tokens: cacheRead } : {}),
        ...(cacheWrite != null ? { cache_creation_input_tokens: cacheWrite, cache_creation_tokens: cacheWrite } : {}),
        ...(reasoning > 0 ? { reasoning_tokens: reasoning } : {}),
        ...(webSearches > 0 ? { web_search_requests: webSearches } : {}),
      }
      const timing = turn?.timing
      if (timing) {
        logBag.first_byte_ms = Number.isFinite(timing.firstByteAt)
          ? Math.max(0, timing.firstByteAt - startedAt)
          : (timing.firstByteMs ?? logBag.first_byte_ms ?? null)
        logBag.first_token_ms = Number.isFinite(timing.firstTokenAt)
          ? Math.max(0, timing.firstTokenAt - startedAt)
          : (timing.ttftMs ?? logBag.first_token_ms ?? null)
        logBag.generation_ms = timing.generationMs ?? null
      } else if (logBag.first_token_ms == null) {
        logBag.first_token_ms = Math.max(0, Date.now() - startedAt)
      }
    }

    const applyErrorLog = (error) => {
      if (!error || typeof error !== 'object') return
      if (Number.isInteger(error.attemptCount)) logBag.attempt_count = error.attemptCount
      if (Number.isInteger(error.upstreamStatus)) logBag.upstream_status = error.upstreamStatus
      if (error.accountId) {
        logBag.account_id = error.accountId
        logBag.final_account_id = error.accountId
        logBag.vm_id = `gemini:${error.accountId}`
        const meta = resolveGeminiLogMeta(error.accountId, error.authMethod)
        logBag.usage_account_id = meta.usageAccountId
        if (meta.slotCode) logBag.slot_code = meta.slotCode
      }
      if (error.authMethod) logBag.via = error.authMethod === 'api_key' ? 'gemini_api_key' : 'craggemini'
      if (error.upstreamModel) logBag.upstream_model = error.upstreamModel
      const resolvedErrorConvId = sessionIdForLog(error.conversationId)
      if (resolvedErrorConvId) {
        logBag.outbound_session_id = resolvedErrorConvId
      }
      if (Array.isArray(error.attempts) && error.attempts.length > 0) {
        logBag.hop_meta = {
          ...logBag.hop_meta,
          ...(logBag.via ? { via: logBag.via } : {}),
          ...(error.conversationId ? { conversation_id: error.conversationId } : {}),
          attempts: error.attempts,
        }
      }
      const timing = error.timing
      if (timing) {
        if (Number.isFinite(timing.firstByteAt)) logBag.first_byte_ms = Math.max(0, timing.firstByteAt - startedAt)
        else if (timing.firstByteMs != null) logBag.first_byte_ms = timing.firstByteMs
        if (Number.isFinite(timing.firstTokenAt)) logBag.first_token_ms = Math.max(0, timing.firstTokenAt - startedAt)
        else if (timing.ttftMs != null) logBag.first_token_ms = timing.ttftMs
        if (timing.generationMs != null) logBag.generation_ms = timing.generationMs
      }
      const usage = error.usage
      const rawErrorCacheWrite =
        usage?.cache_creation_input_tokens ??
        usage?.cache_creation_tokens ??
        usage?.cached_write_tokens ??
        usage?.cachedWriteTokens
      const errorCacheWrite =
        rawErrorCacheWrite != null && Number.isFinite(Number(rawErrorCacheWrite))
          ? Math.max(0, Number(rawErrorCacheWrite))
          : null
      if (
        usage &&
        (usage.input_tokens ||
          usage.output_tokens ||
          usage.cache_read_tokens ||
          usage.cache_read_input_tokens ||
          (errorCacheWrite ?? 0) > 0 ||
          usage.reasoning_tokens)
      ) {
        const cacheRead = usage.cache_read_input_tokens ?? usage.cache_read_tokens ?? 0
        const reasoning = usage.reasoning_tokens ?? 0
        logBag.usage = {
          input_tokens: usage.input_tokens || 0,
          output_tokens: usage.output_tokens || 0,
          ...(cacheRead > 0 ? { cache_read_input_tokens: cacheRead, cache_read_tokens: cacheRead } : {}),
          ...(errorCacheWrite != null
            ? { cache_creation_input_tokens: errorCacheWrite, cache_creation_tokens: errorCacheWrite }
            : {}),
          ...(reasoning > 0 ? { reasoning_tokens: reasoning } : {}),
        }
      }
      if (lastOutboundBody) {
        logBag.reasoning_effort = resolveGeminiReasoningEffort({
          inbound: body,
          parsed,
          outboundBody: lastOutboundBody,
          model: targetModel,
          upstreamModel: error.upstreamModel || targetModel,
          defaultEffort: defaultGeminiEffort,
        })
        logBag.actual_reasoning_effort = resolveActualGeminiReasoningEffort({
          parsed,
          outboundBody: lastOutboundBody,
          upstreamModel: error.upstreamModel || targetModel,
          defaultEffort: defaultGeminiEffort,
        })
      }
    }

    const observeGeminiError = (error, { committed = false } = {}) => {
      if (!error || controller.signal.aborted) return null
      const isContentRejected = error.code === 'gemini_content_rejected' || error.contentRejected === true
      const upstreamStatus = Number(error.upstreamStatus) || 0
      const errCode = typeof error.code === 'string' ? error.code : ''
      if (
        !isContentRejected &&
        (error.localError === true ||
          error.cooldownFastFail === true ||
          error instanceof SchedulerApiError ||
          error.details?.reason === GEMINI_CONTEXT_OVERFLOW_REASON ||
          errCode === 'gemini_unsupported_turn' ||
          errCode === 'gemini_session_conflict' ||
          errCode === 'gemini_operation_busy' ||
          isGeminiNonBan429Code(errCode) ||
          isGeminiNonBan429Code(error.workerCode) ||
          errCode === 'conversation_not_found')
      ) {
        return null
      }
      const observedResult = isContentRejected
        ? {
            ok: false,
            status: 403,
            committed: committed === true,
            contentRejected: true,
            finalState: 'content_filter',
            body: {
              error: {
                code: ErrorCode.CONTENT_FILTER_REFUSAL,
                upstream_code: typeof error.code === 'string' ? error.code : 'gemini_content_rejected',
                message: String(error.message || ''),
              },
            },
          }
        : {
            ok: false,
            status: upstreamStatus || (errCode === 'gemini_quota_exhausted' ? 429 : 0),
            upstreamStatus: upstreamStatus || (errCode === 'gemini_quota_exhausted' ? 429 : 0),
            ...(Number.isFinite(error.attemptCount) ? { upstreamExecutions: error.attemptCount } : {}),
            committed: committed === true,
            localError: error.localError === true,
            ...(typeof error.workerCode === 'string' && error.workerCode ? { workerCode: error.workerCode } : {}),
            ...(typeof error.upstreamReason === 'string' && error.upstreamReason
              ? { upstreamReason: error.upstreamReason }
              : {}),
            ...(error.details && typeof error.details === 'object' ? { details: error.details } : {}),
            ...(error.finalState ? { finalState: error.finalState } : {}),
            ...(error.stopReason ? { stopReason: error.stopReason } : {}),
            body: {
              error: {
                code: typeof error.code === 'string' ? error.code : 'gemini_upstream_error',
                message: String(error.message || ''),
                ...(typeof error.upstreamCode === 'string' ? { upstream_code: error.upstreamCode } : {}),
                ...(typeof error.upstreamType === 'string' ? { type: error.upstreamType } : {}),
              },
            },
          }
      const gemini429Risk = !isContentRejected
        ? recordGeminiUpstream429Risk({
            ...geminiRiskState,
            inbound: body,
            body,
            headers: req.headers,
            identity: geminiIdentity,
            result: observedResult,
            logBag,
            requestId: activeLogCtx?.request_id || '',
            model: error.upstreamModel || targetModel || body?.model || '',
            accountId: error.accountId || null,
            apiKeyId: req.apiKeyRecord?.id || '',
          })
        : null
      if (gemini429Risk?.matched && gemini429Risk.clientError) {
        return {
          blocked: true,
          ban: gemini429Risk.ban || null,
          deviceBlocked: false,
          clientError: gemini429Risk.clientError,
          isGemini429Refusal: true,
        }
      }
      const isAcpBuiltinToolDenied =
        String(error.workerCode || '')
          .trim()
          .toLowerCase() === 'acp_builtin_tool_denied' || errCode.trim().toLowerCase() === 'acp_builtin_tool_denied'
      if ((!committed || isAcpBuiltinToolDenied) && !isContentRejected) {
        const unsupported = recordGeminiUpstreamUnsupportedSessionBlock({
          ...geminiRiskState,
          inbound: body,
          body,
          headers: req.headers,
          identity: explicitGeminiIdentity,
          result: observedResult,
          logBag,
          requestId: activeLogCtx?.request_id || '',
          classifier: logBag.classifier,
        })
        if (unsupported?.blocked) {
          return unsupported
        }
      }
      const reason = observeUpstreamRisk({
        ...geminiRiskState,
        inbound: body,
        body,
        headers: req.headers,
        identity: geminiIdentity,
        result: observedResult,
        logBag,
        requestId: activeLogCtx?.request_id || '',
        blockSessionOn400: false,
      })
      if (reason) {
        logBag.risk_upstream_reason = reason
        logBag.risk_request_id = activeLogCtx?.request_id || ''
      }
      const sessionBlock = refusalSessionBlockDecision(reason, logBag.classifier)
      if (sessionBlock.skipped) logBag.risk_session_block_skipped = sessionBlock.skipped
      if (sessionBlock.block && geminiRiskState.policy?.session_block_enabled !== false) {
        const sessionId =
          refusalSessionId({ inbound: body, body, headers: req.headers }) || geminiIdentity.sessionId || ''
        if (sessionId) {
          try {
            geminiRiskState.sessions?.block?.({
              sessionId,
              requestId: activeLogCtx?.request_id || '',
              accountId: error.accountId || null,
              model: error.upstreamModel || targetModel || body?.model || '',
              preview: refusalPreview(body, body),
              reason: 'upstream_refusal',
            })
            invalidateRiskBanCache({ kind: 'session', db: geminiRiskState.sessions?.db || null })
          } catch {
            /* the refusal itself still goes back to the caller */
          }
        }
      }
      return null
    }

    const sendGeminiUpstreamUnsupported = (error, unsupported, { committed = false } = {}) => {
      const clientErr = unsupported?.clientError
      if (!clientErr) return { handled: false }
      const errStatus = clientErr.status || 400
      const errCode = clientErr.body?.error?.code || ErrorCode.REFUSAL_GUARD
      const errMessage = clientErr.body?.error?.message || GEMINI_UPSTREAM_UNSUPPORTED_MESSAGE
      const errDetails = clientErr.body?.error?.details || null
      const errType = clientErr.body?.error?.type || ErrorType.POLICY
      logBag.error_message = error?.message || GEMINI_UPSTREAM_UNSUPPORTED_MESSAGE
      if (unsupported.ban || unsupported.isGemini429Refusal) {
        logBag.error_code = ErrorCode.REFUSAL_GUARD
        if (clientErr.errorDetails) {
          logBag.error_details = { ...(logBag.error_details || {}), ...clientErr.errorDetails }
        }
        logBag.final_state = unsupported.deviceBlocked
          ? 'refusal_device'
          : unsupported.ban
            ? 'refusal_session'
            : 'refusal_guard'
      } else {
        logBag.error_code = typeof error?.code === 'string' && error.code ? error.code : 'gemini_upstream_error'
        const {
          blocked_by: _blockedBy,
          reason: _reason,
          ban_reason: _banReason,
          ...responseDetails
        } = clientErr.errorDetails || {}
        logBag.error_details = { ...(logBag.error_details || {}), ...responseDetails }
        logBag.final_state = 'failed'
      }
      if (committed) {
        ownLogStatusOverride = 200
        try {
          res.write(protocolStreamErrorFrame(protocol, errStatus, errCode, errMessage, errDetails, errType))
          res.end()
        } catch {}
        if (ownLogCtx && !hasFinishHook) finishOwnLog(200)
        return { handled: true }
      }
      if (errDetails?.retryable === false) res.setHeader?.('x-should-retry', 'false')
      const response = respondJson(
        errStatus,
        protocolErrorBody(protocol, errStatus, errCode, errMessage, errDetails, errType),
      )
      return { handled: true, response }
    }

    const inboundIdentity = resolveSchedulerIdentity({
      inbound: body,
      headers: req.headers,
      poolId: poolAccess.effectivePool?.id || '',
      apiKeyId: req.apiKeyRecord?.id || '',
      requestedModel: targetModel || requested?.model || '',
    })
    // Requests rejected before dispatch keep the inbound identity; dispatch replaces it
    // when a tool continuation resumes another scheduler session.
    const onSchedulerSession = (id) => {
      logBag.scheduler_session_id = id
    }
    onSchedulerSession(inboundIdentity?.sessionId || null)
    const jevDowngradePoolId =
      gateDecision?.jev_downgrade_pool_id || req._preDispatchDecision?.jev_downgrade_pool_id || null
    const noQueue = !queueAllowedByHeaders(req.headers)
    const activeSchedulerRuntime = resolveRuntime()

    if (!supportsStream) {
      try {
        const turn = await scheduler.complete({
          model: requested.model,
          text: requested.text,
          requestId: activeLogCtx?.request_id,
          startedAt,
          stickyKey: stickyHeader ? `${req.apiKeyRecord?.id || 'anon'}:${stickyHeader.slice(0, 128)}` : null,
          onSchedulerSession,
          inboundIdentity,
          signal: controller.signal,
          apiKeyRecord: req.apiKeyRecord,
          apiKeyKind: req.apiKeyKind || null,
          poolAccess,
          originPoolId: poolAccess.originPool?.id || poolAccess.effectivePool?.id || null,
          jevDowngradePoolId,
          noQueue,
          allowUnprefixedNonGemini: keyGroupType === 'gemini',
          ...(activeSchedulerRuntime ? { schedulerRuntime: activeSchedulerRuntime } : {}),
          ...(catalogSnapshot ? { catalogSnapshot } : {}),
          ...geminiScope,
        })
        applyTurnLog(turn)
        if (messages) {
          if (requested.stream) {
            const out = writeStream(res, anthropicStream(turn))
            if (ownLogCtx && !hasFinishHook) finishOwnLog(200)
            return out
          }
          return respondJson(200, anthropicMessage(turn))
        }
        if (protocol === 'openai-chat') {
          if (!requested.stream) return respondJson(200, chatCompletion(turn))
          const id = `chatcmpl_${crypto.randomBytes(12).toString('hex')}`
          const out = writeStream(res, [
            `data: ${JSON.stringify({ id, object: 'chat.completion.chunk', model: turn.model, choices: [{ index: 0, delta: { role: 'assistant', content: turn.text }, finish_reason: null }] })}\n\n`,
            `data: ${JSON.stringify({ id, object: 'chat.completion.chunk', model: turn.model, choices: [{ index: 0, delta: {}, finish_reason: 'stop' }], usage: { prompt_tokens: turn.usage?.input_tokens || 0, completion_tokens: turn.usage?.output_tokens || 0, total_tokens: turn.usage?.total_tokens || 0 } })}\n\n`,
            'data: [DONE]\n\n',
          ])
          if (ownLogCtx && !hasFinishHook) finishOwnLog(200)
          return out
        }
        if (protocol === 'openai-responses') {
          if (requested.stream) {
            const out = writeStream(res, responsesStream(turn))
            if (ownLogCtx && !hasFinishHook) finishOwnLog(200)
            return out
          }
          return respondJson(200, responsesOutput(turn))
        }
        if (protocol === 'gemini') {
          const response = googleOutput(turn)
          if (routeStream) {
            const out = writeStream(res, [`data: ${JSON.stringify(response)}\n\n`])
            if (ownLogCtx && !hasFinishHook) finishOwnLog(200)
            return out
          }
          return respondJson(200, response)
        }
        return respondJson(200, {
          id: session[1],
          model: turn.model,
          account_id: turn.account_id,
          output_text: turn.text,
          usage: turn.usage,
        })
      } catch (error) {
        applyErrorLog(error)
        if (controller.signal.aborted) {
          logBag.error_code = 'gemini_inference_cancelled'
          logBag.final_state = 'cancelled'
          ownLogStatusOverride = 499
          finishOwnLog(499)
          return
        }
        const unsupported = observeGeminiError(error, { committed: false })
        const handledUnsupported = sendGeminiUpstreamUnsupported(error, unsupported)
        if (handledUnsupported.handled) return handledUnsupported.response
        const mapped = publicError(error, {
          panelDiagnostics,
          diagnosticDetail: panelDiagnostics,
          requestId: activeLogCtx?.request_id || null,
        })
        logBag.error_code = mapped.loggedCode || mapped.body.error.code
        logBag.error_message = mapped.logMessage || mapped.body.error.message
        if (mapped.logFields?.upstream_type) logBag.upstream_type = mapped.logFields.upstream_type
        if (mapped.logFields?.error_details) {
          logBag.error_details = { ...(logBag.error_details || {}), ...mapped.logFields.error_details }
        }
        logBag.final_state = 'failed'
        if (Number.isFinite(Number(mapped.retryAfter)) && Number(mapped.retryAfter) > 0) {
          res.setHeader?.('Retry-After', String(Math.max(1, Math.ceil(Number(mapped.retryAfter)))))
        }
        if (mapped.details?.retryable === false) {
          res.setHeader?.('x-should-retry', 'false')
        }
        const overloadType = mapped.body?.error?.type === ErrorType.OVERLOADED ? ErrorType.OVERLOADED : null
        return respondJson(
          mapped.status,
          protocolErrorBody(
            protocol,
            mapped.status,
            mapped.body.error.code,
            mapped.body.error.message,
            mapped.details,
            overloadType,
          ),
        )
      }
    }

    let headersSent = false
    let encoder = wantStream
      ? createGeminiProtocolStreamEncoder(protocol, { model: parsed.model, restoreContext: parsed.restoreContext })
      : null
    let pendingEncodedChunks = []
    let firstThinkingAt = 0
    const effectiveThinkingCommitGraceMs = resolveThinkingCommitGraceMs()
    let thinkingFlushTimer = null
    let notifyCommitted = null
    const clearThinkingFlushTimer = () => {
      if (thinkingFlushTimer !== null) {
        clearTimeout(thinkingFlushTimer)
        thinkingFlushTimer = null
      }
    }
    if (wantStream) {
      controller.signal.addEventListener('abort', clearThinkingFlushTimer, { once: true })
    }
    const keepaliveIntervalMs = Number(
      (typeof getRoutingConfig === 'function' ? getRoutingConfig()?.failover?.stream_keepalive_ms : null) ??
        cfg?.limits?.stream_keepalive_ms ??
        DEFAULT_STREAM_KEEPALIVE_MS,
    )
    const downstreamKeepalive =
      wantStream && keepaliveIntervalMs > 0
        ? createDownstreamKeepalive({
            intervalMs: keepaliveIntervalMs,
            userAgent: req.headers?.['user-agent'] || req.headers?.['User-Agent'] || '',
            protocol: logProtocolName(protocol),
            write: (chunk) => {
              if (!headersSent || controller.signal.aborted || res.writableEnded || res.destroyed) return
              res.write(chunk)
            },
          })
        : null
    const continuationCallIds = []
    const parsedMsgs = Array.isArray(parsed.messages) ? parsed.messages : []
    for (let i = parsedMsgs.length - 1; i >= 0; i -= 1) {
      if (parsedMsgs[i]?.role === 'assistant') break
      const msgResults = []
      for (const part of parsedMsgs[i]?.parts || []) {
        if (part?.kind === 'tool_result' && typeof part.callId === 'string' && part.callId) {
          msgResults.push(part.callId)
        }
      }
      if (msgResults.length) continuationCallIds.unshift(...msgResults)
    }
    let localToolDrainHeader = false
    const writeChunk = (text) => {
      if (!text || controller.signal.aborted) return
      if (!headersSent) {
        beginSse(res, localToolDrainHeader ? { 'X-VM2API-Local-Tool-Drain': '1' } : null)
        headersSent = true
        downstreamKeepalive?.arm()
      }
      res.write(text)
      if (downstreamKeepalive && typeof text === 'string') {
        for (const line of text.split('\n')) downstreamKeepalive.observeLine(line)
      }
    }
    const flushPendingChunks = () => {
      clearThinkingFlushTimer()
      if (!pendingEncodedChunks.length) return
      const joined = pendingEncodedChunks.join('')
      pendingEncodedChunks = []
      writeChunk(joined)
      if (headersSent) notifyCommitted?.()
    }
    const armThinkingFlushTimer = (delayMs) => {
      if (
        thinkingFlushTimer !== null ||
        headersSent ||
        controller.signal.aborted ||
        res.writableEnded ||
        res.destroyed
      ) {
        return
      }
      // Keep ref-ed (never .unref()) so Node 22 never drops an active thinking flush wait;
      // deterministically cleared on commit, reset, abort, completion, and error.
      thinkingFlushTimer = setTimeout(() => {
        thinkingFlushTimer = null
        if (headersSent || controller.signal.aborted || res.writableEnded || res.destroyed) return
        flushPendingChunks()
      }, delayMs)
    }
    const resetStreamBuffer = () => {
      clearThinkingFlushTimer()
      if (headersSent) return
      pendingEncodedChunks = []
      firstThinkingAt = 0
      notifyCommitted = null
      localToolDrainHeader = false
      if (!res.headersSent) res.removeHeader?.('X-VM2API-Local-Tool-Drain')
      if (wantStream) {
        encoder = createGeminiProtocolStreamEncoder(protocol, {
          model: parsed.model,
          restoreContext: parsed.restoreContext,
        })
      }
    }

    const deriveFirstUserFingerprint = () => {
      const msgs = Array.isArray(parsed?.messages) ? parsed.messages : []
      const firstUser = msgs.find((m) => m?.role === 'user') || msgs[0]
      if (!firstUser || !Array.isArray(firstUser.parts)) return ''
      const text = firstUserIdentityText(
        firstUser.parts
          .filter((p) => p?.kind === 'text' && typeof p.text === 'string' && p.text.trim())
          .map((p) => p.text),
      )
        .replace(/\s+/g, ' ')
        .trim()
      if (text) return `ch:${crypto.createHash('sha256').update(text).digest('hex').slice(0, 24)}`
      const firstMedia = firstUser.parts.find((p) => p?.data || p?.url)
      if (firstMedia) {
        const seed = firstMedia.data ? String(firstMedia.data).slice(0, 512) : String(firstMedia.url)
        return `ch:${crypto.createHash('sha256').update(seed).digest('hex').slice(0, 24)}`
      }
      return ''
    }
    const bodyIsCompact = isCompactInboundBody(body)
    const isCompactTurn = isResponsesCompact || hasCompactHeader(req.headers) || bodyIsCompact
    const effectiveRawBody = (() => {
      if (!isCompactTurn || !body || typeof body !== 'object' || Array.isArray(body)) return body
      const cloned = { ...body }
      delete cloned.tools
      delete cloned.tool_choice
      delete cloned.toolConfig
      delete cloned.tool_config
      delete cloned.previous_response_id
      delete cloned.conversation_id
      delete cloned.conversationId
      if (isResponsesCompact && !bodyIsCompact) {
        if (typeof cloned.input === 'string') {
          cloned.input = [
            { role: 'user', content: cloned.input },
            { role: 'user', content: DEFAULT_RESPONSES_COMPACT_PROMPT },
          ]
        } else if (Array.isArray(cloned.input)) {
          cloned.input = [...cloned.input, { role: 'user', content: DEFAULT_RESPONSES_COMPACT_PROMPT }]
        }
      }
      return cloned
    })()
    if (isCompactTurn && parsed && typeof parsed === 'object') {
      parsed = {
        ...parsed,
        tools: [],
        webSearch: false,
        googleTools: [],
        toolChoice: '',
        allowedToolNames: null,
        conversationId: null,
        messages:
          isResponsesCompact && !bodyIsCompact && Array.isArray(parsed.messages)
            ? [
                ...parsed.messages,
                { role: 'user', parts: [{ kind: 'text', text: DEFAULT_RESPONSES_COMPACT_PROMPT, signature: '' }] },
              ]
            : parsed.messages,
      }
    }
    const codexStyleKey = stickyRouter?.extractPoolKey?.(req, body, { platform: 'gemini' }) || null
    const isExplicitCodexStyleKey = Boolean(codexStyleKey && !/:ch:/.test(codexStyleKey))
    const previousResponseId =
      !isCompactTurn && typeof body?.previous_response_id === 'string' && body.previous_response_id.trim()
        ? body.previous_response_id.trim()
        : null
    const passthroughHeaders = extractCodexPassthroughHeaders(req.headers)
    const derivedIdentitySeed =
      inboundIdentity?.sessionId &&
      typeof inboundIdentity?.sessionSource === 'string' &&
      inboundIdentity.sessionSource !== 'generated_random' &&
      !inboundIdentity.isEphemeralProbe
        ? `sid:${inboundIdentity.sessionId}`
        : ''
    const stickySeed = stickyHeader || previousResponseId || derivedIdentitySeed || deriveFirstUserFingerprint() || ''
    const stickyKey =
      (isExplicitCodexStyleKey ? codexStyleKey : null) ||
      (stickySeed ? `${req.apiKeyRecord?.id || 'anon'}:${stickySeed.slice(0, 128)}` : null)
    const hasExplicitSessionSeed = Boolean(
      stickyHeader ||
        previousResponseId ||
        parsed?.conversationId ||
        isExplicitCodexStyleKey ||
        (typeof body?.prompt_cache_key === 'string' && body.prompt_cache_key.trim()),
    )
    const hasClientTools = Boolean(
      parsed?.tools?.length > 0 ||
        parsed?.webSearch ||
        parsed?.googleTools?.length > 0 ||
        (!isCompactTurn && continuationCallIds.length > 0),
    )
    const isSingleUserTurn =
      Array.isArray(parsed?.messages) && parsed.messages.length === 1 && parsed.messages[0]?.role === 'user'
    const isStatefulResponsesStore = protocol === 'openai-responses' && body?.store !== false
    const isMasterDiagnosticProbe = req.apiKeyKind === 'master' && (panelDiagnostics || isHealthRealBypass(req.headers))
    const sessionEphemeral =
      isCompactTurn ||
      (!hasExplicitSessionSeed &&
        (Boolean(inboundIdentity?.isEphemeralProbe) ||
          (isSingleUserTurn && !isStatefulResponsesStore && (!hasClientTools || isMasterDiagnosticProbe))))

    try {
      const promptPolicy = resolveCragGeminiPromptPolicy(
        typeof getRoutingConfig === 'function' ? getRoutingConfig() : {},
      )
      const builtTargetBodies = new Map()
      let lastIrPrefixCommit = null
      const schedulerInboundProtocol = detectGeminiInboundBodyProtocol(protocol, effectiveRawBody)
      const schedulerRawBody =
        schedulerInboundProtocol !== protocol &&
        effectiveRawBody &&
        typeof effectiveRawBody === 'object' &&
        !Array.isArray(effectiveRawBody)
          ? (() => {
              const cloned = { ...effectiveRawBody }
              delete cloned.contents
              if (!cloned.model && parsed?.model) cloned.model = parsed.model
              return cloned
            })()
          : effectiveRawBody
      const turn = await scheduler.stream({
        model: parsed.model,
        requestedEffort,
        thinkingDisabled,
        inboundProtocol: schedulerInboundProtocol,
        rawInboundBody: schedulerRawBody,
        parsedIr: parsed,
        inboundHeaders: req.headers,
        sessionEphemeral,
        isCompact: isCompactTurn,
        isResponsesCompact,
        promptPolicy,
        wantStream,
        ...(activeLogCtx?.request_id ? { requestId: activeLogCtx.request_id } : {}),
        startedAt,
        targetBodyFor: (target, meta) => {
          const targetModelName = meta?.upstreamModel || parsed.model
          const escapeSlashes = meta?.escapeSlashes !== false
          const omitSystemPromptMode = Boolean(meta?.omitSystemPromptMode)
          const supportsAcpCustomAgent = Boolean(meta?.targetProtocolCapabilities?.acp_custom_agent_v1)
          const frozenPreset = typeof meta?.frozenPreset === 'string' && meta.frozenPreset ? meta.frozenPreset : ''
          const effectiveEffort = meta?.resolvedEffort || defaultGeminiEffort || ''
          const resetFeatures = Boolean(meta?.resetFeatures)
          const resetNonce = resetFeatures && typeof meta?.resetNonce === 'string' ? meta.resetNonce : ''
          const cacheKey = `${target}\0${targetModelName}\0${escapeSlashes ? 1 : 0}\0${omitSystemPromptMode ? 1 : 0}\0${supportsAcpCustomAgent ? 1 : 0}\0${frozenPreset}\0${effectiveEffort}\0${resetFeatures ? 1 : 0}\0${resetNonce}`
          let built = builtTargetBodies.get(cacheKey)
          if (!built) {
            const irForTarget = {
              ...parsed,
              requestedModel: targetModel,
              ...(meta?.upstreamModel ? { model: meta.upstreamModel } : {}),
              conversationId: target === 'antigravity' && meta?.conversationId ? meta.conversationId : null,
            }
            const reqBody = buildGeminiRequest(irForTarget, {
              target,
              defaultEffort: meta?.resolvedEffort || defaultGeminiEffort,
              includeThinkingConfig:
                target === 'antigravity' &&
                Boolean(
                  requestedEffort ||
                    parsed?.thinking ||
                    parsed?.hideThinking ||
                    (!thinkingDisabled && effectiveEffort && effectiveEffort !== 'off'),
                ),
              escapeSlashes,
            })
            const irCacheSeed =
              target === 'antigravity' && !sessionEphemeral
                ? meta?.prefixCacheKey || meta?.conversationId || stickyKey || ''
                : ''
            const effectiveRoutePolicy =
              frozenPreset && promptPolicy && typeof promptPolicy === 'object'
                ? { ...promptPolicy, preset: frozenPreset }
                : promptPolicy
            const normalized = normalizeGeminiOutboundPrompt(reqBody, {
              target,
              policy: effectiveRoutePolicy,
              headers: resetFeatures ? {} : req.headers,
              escapeSlashes,
              omitSystemPromptMode,
              targetProtocolCapabilities: meta?.targetProtocolCapabilities ?? null,
              prefixCacheKey: irCacheSeed ? `${irCacheSeed}\0${cacheKey}` : '',
            })
            built = {
              body: normalized.body,
              report: normalized.report,
              prefixCommit: normalized.prefixCommit || null,
              summary: summarizeBody(normalized.body),
            }
            builtTargetBodies.set(cacheKey, built)
          }
          if (built.prefixCommit) {
            lastIrPrefixCommit = built.prefixCommit
            meta?.onPrefixCommit?.(built.prefixCommit)
          }
          const finalBody =
            target === 'antigravity' &&
            meta?.conversationId &&
            built.body &&
            typeof built.body === 'object' &&
            built.body.conversation_id !== meta.conversationId
              ? { ...built.body, conversation_id: meta.conversationId }
              : built.body
          lastOutboundBody = finalBody
          logBag.outbound_summary = built.summary
          if (built.report) {
            logBag.hop_meta = {
              ...(logBag.hop_meta && typeof logBag.hop_meta === 'object' ? logBag.hop_meta : {}),
              prompt_normalization: built.report,
            }
          }
          if (activeLogCtx?.capture_outbound) {
            logBag.outbound_body = finalBody
            logBag.outbound_body_source = target === 'antigravity' ? 'craggemini' : 'gemini_api'
          }
          return finalBody
        },
        restoreContext: parsed.restoreContext,
        continuationCallIds: isCompactTurn ? [] : continuationCallIds,
        inboundConversationId: isCompactTurn ? null : parsed.conversationId || null,
        previousResponseId,
        fallbackResponseId: () => encoder?.responseId || null,
        passthroughHeaders,
        requiredCapabilities: parsed.requiredCapabilities,
        unsupportedFields: parsed.unsupportedFields,
        plainText: parsed.plainText,
        stickyKey,
        onSchedulerSession,
        inboundIdentity,
        signal: controller.signal,
        apiKeyRecord: req.apiKeyRecord,
        apiKeyKind: req.apiKeyKind || null,
        poolAccess,
        originPoolId: poolAccess.originPool?.id || poolAccess.effectivePool?.id || null,
        jevDowngradePoolId,
        noQueue,
        allowUnprefixedNonGemini: keyGroupType === 'gemini' || panelDiagnostics,
        ...(activeSchedulerRuntime ? { schedulerRuntime: activeSchedulerRuntime } : {}),
        ...(!panelDiagnostics && catalogSnapshot ? { catalogSnapshot } : {}),
        ...geminiScope,
        ...(pinnedGeminiEnvId
          ? {
              ownerScope: { type: 'any' },
              pinNodeKey: `gemini_env:${pinnedGeminiEnvId}`,
              isAdminDiagnostic: true,
              strictPin: true,
              allowedEnvIds: [pinnedGeminiEnvId],
            }
          : {}),
        onResetStream: resetStreamBuffer,
        onLocalToolDrain: () => {
          if (!headersSent && !res.headersSent) {
            localToolDrainHeader = true
            res.setHeader?.('X-VM2API-Local-Tool-Drain', '1')
          }
        },
        onOutboundBody: (finalBody, meta = {}) => {
          lastOutboundBody = finalBody
          logBag.outbound_summary = summarizeBody(finalBody)
          if (meta?.report || meta?.calibration) {
            logBag.hop_meta = {
              ...(logBag.hop_meta && typeof logBag.hop_meta === 'object' ? logBag.hop_meta : {}),
              ...(meta.report ? { prompt_normalization: meta.report } : {}),
              ...(meta.calibration ? { acp_calibration: meta.calibration } : {}),
            }
          }
          if (activeLogCtx?.capture_outbound) {
            logBag.outbound_body = finalBody
            logBag.outbound_body_source = meta.source || 'craggemini'
          }
        },
        onRawSseFrame: wantStream
          ? (frame) => {
              writeChunk(frame)
              return headersSent
            }
          : null,
        onEvent: wantStream
          ? (event, onCommit = null) => {
              if (typeof onCommit === 'function') notifyCommitted = onCommit
              if (!event || event.kind === 'error' || event.kind === 'provider_result' || event.kind === 'meta') {
                if (event?.kind === 'error') clearThinkingFlushTimer()
                return headersSent
              }
              const encoded = encoder.push(event)
              if (event.kind === 'stop') clearThinkingFlushTimer()
              if (headersSent) {
                if (encoded) writeChunk(encoded)
                return true
              }
              if (encoded) pendingEncodedChunks.push(encoded)
              const isSubstantive =
                (event.kind === 'text' && typeof event.text === 'string' && event.text.trim().length > 0) ||
                event.kind === 'tool_call' ||
                event.kind === 'image' ||
                event.kind === 'search'
              if (isSubstantive) {
                flushPendingChunks()
                return headersSent
              }
              if (
                (event.kind === 'thinking' || event.kind === 'thinking_signature') &&
                effectiveThinkingCommitGraceMs >= 0
              ) {
                const nowTs = Date.now()
                if (!firstThinkingAt) firstThinkingAt = nowTs
                const elapsed = Math.max(0, nowTs - firstThinkingAt)
                if (elapsed >= effectiveThinkingCommitGraceMs) {
                  flushPendingChunks()
                } else {
                  armThinkingFlushTimer(effectiveThinkingCommitGraceMs - elapsed)
                }
              }
              return headersSent
            }
          : null,
      })
      downstreamKeepalive?.stop()
      const turnCompleted = Boolean(
        turn &&
          (turn.sawFinish === true ||
            turn.providerResult?.provider_complete === true ||
            (turn.passthroughHandled === true && turn.sawFinish !== false)),
      )
      if (controller.signal.aborted && !turnCompleted) {
        applyTurnLog(turn)
        if (turnCompleted && lastIrPrefixCommit) {
          confirmSanitizerPrefix(lastIrPrefixCommit)
        }
        delete logBag.merge_into_request_id
        delete logBag.tool_continuation
        delete logBag.skip_log
        logBag.error_code = 'gemini_inference_cancelled'
        logBag.final_state = 'cancelled'
        ownLogStatusOverride = 499
        finishOwnLog(499)
        return
      }
      applyTurnLog(turn)
      if (turnCompleted && lastIrPrefixCommit) {
        confirmSanitizerPrefix(lastIrPrefixCommit)
      }
      if (!headersSent && !res.headersSent) {
        if (turn?.local_tool_drain === true) {
          localToolDrainHeader = true
          res.setHeader?.('X-VM2API-Local-Tool-Drain', '1')
        } else {
          localToolDrainHeader = false
          res.removeHeader?.('X-VM2API-Local-Tool-Drain')
        }
      }
      if (wantStream) {
        const closed = Boolean(res.destroyed || res.closed || res.writableEnded)
        if (!turn.passthroughHandled && !closed) {
          flushPendingChunks()
          writeChunk(encoder.finish())
        }
        if (!closed) {
          if (!headersSent && !res.headersSent) {
            beginSse(res, localToolDrainHeader ? { 'X-VM2API-Local-Tool-Drain': '1' } : null)
          }
          res.end()
        }
        if (ownLogCtx && (!hasFinishHook || res.destroyed || res.closed)) finishOwnLog(200)
        return
      }
      if (res.destroyed || res.closed || res.writableEnded) {
        if (ownLogCtx) finishOwnLog(200)
        return
      }
      if (isResponsesCompact) {
        const compacted = renderGeminiResponsesCompaction(turn, { passthroughJson: turn.passthroughJson })
        if (!compacted.ok) {
          logBag.error_code = compacted.code
          logBag.error_message = compacted.message
          logBag.final_state = 'failed'
          return respondJson(
            compacted.status,
            protocolErrorBody('openai-responses', compacted.status, compacted.code, compacted.message),
          )
        }
        return respondJson(200, compacted.body)
      }
      if (turn.passthroughJson) {
        return respondJson(200, turn.passthroughJson)
      }
      return respondJson(
        200,
        renderGeminiProtocolResponse(protocol, turn, {
          model: turn.response_model || turn.model || parsed.model,
          sessionId: session?.[1],
          accountId: turn.account_id,
          restoreContext: parsed.restoreContext,
        }),
      )
    } catch (error) {
      downstreamKeepalive?.stop()
      applyErrorLog(error)
      if (!headersSent && !res.headersSent) {
        localToolDrainHeader = false
        res.removeHeader?.('X-VM2API-Local-Tool-Drain')
      }
      if (controller.signal.aborted) {
        logBag.error_code = 'gemini_inference_cancelled'
        logBag.final_state = 'cancelled'
        ownLogStatusOverride = 499
        finishOwnLog(499)
        return
      }
      const unsupported = observeGeminiError(error, { committed: headersSent })
      const handledUnsupported = sendGeminiUpstreamUnsupported(error, unsupported, { committed: headersSent })
      if (handledUnsupported.handled) return handledUnsupported.response
      const mapped = publicError(error, {
        panelDiagnostics,
        diagnosticDetail: panelDiagnostics,
        requestId: activeLogCtx?.request_id || null,
      })
      logBag.error_code = mapped.loggedCode || mapped.body.error.code
      logBag.error_message = mapped.logMessage || mapped.body.error.message
      if (mapped.logFields?.upstream_type) logBag.upstream_type = mapped.logFields.upstream_type
      if (mapped.logFields?.error_details) {
        logBag.error_details = { ...(logBag.error_details || {}), ...mapped.logFields.error_details }
      }
      logBag.final_state = 'failed'
      const contextOverflow = mapped.details?.reason === GEMINI_CONTEXT_OVERFLOW_REASON
      const clientErrorMessage =
        protocol === 'anthropic' &&
        contextOverflow &&
        !/prompt is too long/i.test(String(mapped.body.error.message || ''))
          ? `prompt is too long: ${mapped.body.error.message}`
          : mapped.body.error.message
      if (headersSent) {
        ownLogStatusOverride = 200
        try {
          res.write(
            formatGeminiProtocolStreamError(
              protocol,
              mapped.status,
              mapped.body.error.code,
              clientErrorMessage,
              mapped.details,
              mapped.body?.error?.type === ErrorType.OVERLOADED ? ErrorType.OVERLOADED : null,
            ),
          )
          res.end()
        } catch {}
        if (ownLogCtx && !hasFinishHook) finishOwnLog(200)
        return
      }
      const promptPartOverflow =
        mapped.details?.reason === 'prompt_part_too_long' &&
        Number.isSafeInteger(mapped.details.limit) &&
        Number.isSafeInteger(mapped.details.actual) &&
        mapped.details.actual > mapped.details.limit
      if (
        protocol === 'openai-responses' &&
        wantStream &&
        mapped.status === 400 &&
        (mapped.body.error.code === 'gemini_invalid_request' ||
          mapped.body.error.code === GEMINI_CONTEXT_OVERFLOW_REASON) &&
        (promptPartOverflow || contextOverflow)
      ) {
        // Codex compacts history on response.failed, but treats HTTP 400 as a terminal invalid request.
        ownLogStatusOverride = 200
        beginSse(res)
        const failed = {
          type: 'response.failed',
          response: {
            id: `resp_${crypto.randomBytes(12).toString('hex')}`,
            object: 'response',
            status: 'failed',
            model: parsed.model,
            output: [],
            error: {
              code: 'context_length_exceeded',
              message: mapped.body.error.message,
              ...(promptPartOverflow ? { limit: mapped.details.limit, actual: mapped.details.actual } : {}),
            },
          },
        }
        res.end(`event: response.failed\ndata: ${JSON.stringify(failed)}\n\n`)
        if (ownLogCtx && !hasFinishHook) finishOwnLog(200)
        return
      }
      if (Number.isFinite(Number(mapped.retryAfter)) && Number(mapped.retryAfter) > 0) {
        res.setHeader?.('Retry-After', String(Math.max(1, Math.ceil(Number(mapped.retryAfter)))))
      }
      if (mapped.details?.retryable === false) {
        res.setHeader?.('x-should-retry', 'false')
      }
      const overloadType = mapped.body?.error?.type === ErrorType.OVERLOADED ? ErrorType.OVERLOADED : null
      return respondJson(
        mapped.status,
        protocolErrorBody(
          protocol,
          mapped.status,
          mapped.body.error.code,
          clientErrorMessage,
          mapped.details,
          overloadType,
        ),
      )
    } finally {
      clearThinkingFlushTimer()
      if (wantStream) {
        controller.signal.removeEventListener('abort', clearThinkingFlushTimer)
      }
      downstreamKeepalive?.stop()
    }
  }

  return async function handleGeminiPublic(req, res, opts = {}) {
    const logExit = { persister: null }
    let threw = false
    try {
      return await runGeminiPublic(req, res, { ...opts, logExit })
    } catch (err) {
      threw = true
      throw err
    } finally {
      logExit.persister?.settleOnExit({ threw })
    }
  }
}
