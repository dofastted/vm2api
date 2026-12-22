import type { PoolAvailabilityState } from '@/types/panel-pools'
import type { StatusTone } from '@/types/status'
import { isGeminiHostIssue } from '@/lib/gemini-recovery'

type Authorization = {
  auth_state:
    'unverified' | 'authorizing' | 'authorized' | 'reauth_required' | 'disabled'
  auth_method: 'oauth' | 'api_key'
  oauth_imported?: boolean
  /** Post-login onboarding; absent on environments authorized before it existed. */
  onboarding?: { status: 'pending' | 'running' | 'completed' | 'failed' } | null
}

type LastInference = {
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

export type GeminiPanelEvidence = {
  last_business_success?: {
    model: string
    source: 'business'
    finished_at: string
    expires_at: string
    valid: boolean
  } | null
  quota_status?: {
    state: 'available' | 'partial' | 'exhausted' | 'unknown' | 'unprobeable'
    probe_supported?: boolean
    model_count: number
    available_count?: number
    exhausted_models: string[]
    unknown_count: number
    unknown_models?: string[]
    reset_at: string | null
    checked_at: string | null
    snapshot_state?: 'fresh' | 'stale' | 'unknown'
  }
}
type InferenceEvidence = GeminiPanelEvidence & {
  last_inference?: LastInference | null
}

const UNPROBEABLE_PLAN_ID_RE =
  /(?:^|[-_])(?:ws|workspace|teams?|business|enterprise)(?:[-_]|$)/i
const UNPROBEABLE_PLAN_NAME_RE =
  /(?:^|[^a-z0-9])(?:workspace|teams?|business|enterprise)(?:[^a-z0-9]|$)/i

export function isGeminiAuxTabModel(model?: string | null): boolean {
  return /^tab_/i.test(String(model || '').trim())
}

/**
 * Business / Workspace Team plans (e.g. `ws-gemini-teams-premium-tier`) do not expose
 * proactive quota buckets; availability is determined reactively from actual upstream responses.
 */
export function isGeminiQuotaUnprobeable(
  environment?: {
    auth_method?: 'oauth' | 'api_key'
    quota_status?: {
      state?: string | null
      probe_supported?: boolean
    } | null
    account?: {
      plan?: string | null
      plan_id?: string | null
      usage_source?: string | null
      quotas?: ReadonlyArray<{
        model?: string | null
        remaining_fraction?: number | null
      }>
      quota_groups?: ReadonlyArray<{
        windows?: ReadonlyArray<{
          remaining_fraction?: number | null
        }>
      }>
      usage_groups?: ReadonlyArray<{
        buckets?: readonly unknown[]
      }>
    } | null
  } | null
): boolean {
  if (!environment || environment.auth_method === 'api_key') return false
  if (
    environment.quota_status?.state === 'unprobeable' ||
    environment.quota_status?.probe_supported === false
  ) {
    return true
  }
  const account = environment.account
  if (!account) return false
  const hasGroupWindow = (account.quota_groups ?? []).some((g) =>
    (g.windows ?? []).some(
      (w) =>
        typeof w.remaining_fraction === 'number' &&
        Number.isFinite(w.remaining_fraction) &&
        w.remaining_fraction >= 0 &&
        w.remaining_fraction <= 1
    )
  )
  if (hasGroupWindow) return false
  const hasChatQuota = (account.quotas ?? []).some(
    (q) =>
      !isGeminiAuxTabModel(q.model) &&
      typeof q.remaining_fraction === 'number' &&
      Number.isFinite(q.remaining_fraction) &&
      q.remaining_fraction >= 0 &&
      q.remaining_fraction <= 1
  )
  if (hasChatQuota) return false
  const planId = String(account.plan_id ?? '').trim()
  if (planId && UNPROBEABLE_PLAN_ID_RE.test(planId)) return true
  const plan = String(account.plan ?? '').trim()
  if (plan && UNPROBEABLE_PLAN_NAME_RE.test(plan)) return true
  if (
    account.usage_source === 'agy_usage' &&
    Array.isArray(account.usage_groups) &&
    account.usage_groups.length > 0 &&
    account.usage_groups.every(
      (g) => Array.isArray(g.buckets) && g.buckets.length === 0
    )
  ) {
    return true
  }
  return false
}

export function geminiBusinessEvidenceValid(
  environment: GeminiPanelEvidence
): boolean {
  const evidence = environment.last_business_success
  return (
    evidence?.valid === true && Date.parse(evidence.expires_at) > Date.now()
  )
}

export function geminiQuotaLabel(
  environment: GeminiPanelEvidence
): string | null {
  const quota = environment.quota_status
  if (!quota) return null
  if (quota.state === 'unprobeable' || quota.probe_supported === false)
    return '不支持额度探测 · 按实际请求判定'
  if (quota.state === 'exhausted')
    return quota.snapshot_state === 'stale'
      ? '额度仍受限，快照已过期待刷新'
      : '额度耗尽，等待恢复'
  if (quota.state === 'partial')
    return `部分模型受限（${quota.exhausted_models.length}/${quota.model_count}）`
  if (quota.state === 'available' && quota.snapshot_state === 'stale')
    return '额度快照已过期，待刷新'
  if (quota.state === 'unknown')
    return quota.snapshot_state === 'stale'
      ? '额度快照已过期，待刷新'
      : '额度状态未知'
  return null
}

export function geminiEvidenceDetail(
  environment: InferenceEvidence
): string | null {
  const evidence = environment.last_business_success
  return evidence
    ? `最近业务请求完成：${evidence.model} · ${evidence.finished_at}${
        geminiBusinessEvidenceValid(environment)
          ? ''
          : '（证据已过期或绑定已变更）'
      }；仅表示上游协议返回成功`
    : null
}

type CragLicense = {
  product?: string
  valid: boolean
  status?: string
  code?: string | null
  seat?: number | null
  scope?: string | null
  seat_required?: boolean
}

type AccountRestriction = {
  reason: string
  text: string
  until: number | null
}

type AccountCircuit = {
  state: 'closed' | 'open' | 'half_open'
  failures: number
  threshold: number
  open_until: number | null
  open_ms: number
}

type AccountUnschedulable = {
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

type AccountCheckMeta = {
  state?: 'ok' | 'partial' | 'error' | 'reauth_required'
  checked_at?: string | null
  error_code?: string | null
  error_message?: string | null
  http_status?: number | null
  eligibility?: string | null
  upstream_reason?: string | null
  validation_url?: string | null
  appeal_url?: string | null
}

export type GoogleAccountStatusKind =
  'online' | 'verification_required' | 'banned' | 'unavailable'

export type GoogleAccountBadge = {
  kind: 'verification_required' | 'banned'
  label: '需验证' | '已封禁'
  url: string | null
  urlLabel: string | null
  title: string
}

type Account = Authorization &
  InferenceEvidence & {
    status?: string | null
    google_account_status?: GoogleAccountStatusKind | null
    validation_url?: string | null
    appeal_url?: string | null
    disabled_reason?: string | null
    models_discovered?: boolean
    models: readonly string[]
    proxy_ready?: boolean
    schedulable?: boolean
    unschedulable?: AccountUnschedulable | null
    unschedulable_reason?: string | null
    unschedulable_detail?: string | null
    restriction?: AccountRestriction | null
    circuit?: AccountCircuit | null
    crag_license?: CragLicense | null
    account?: AccountCheckMeta | null
    availability_state?: PoolAvailabilityState
    restricted?: boolean
    restrict_reasons?: string[]
    unavailable_reasons?: string[]
  }

type InventoryPrerequisites = {
  available: boolean
  payload_state?: string
  release_activated?: boolean | null
  oauth_runtime_issue?: string | null
}

const OAUTH_RUNTIME_LABELS: Readonly<Record<string, string>> = {
  gemini_oauth_tools_missing: '宿主缺少 Google 授权所需工具',
  gemini_egress_unavailable: '宿主缺少可用的 kin-egress',
  gemini_ipv4_forwarding_unavailable: '宿主 IPv4 转发未就绪',
  gemini_sandbox_apparmor_restricted: '宿主 AppArmor 限制了 Gemini 沙箱',
  gemini_sandbox_unavailable: '宿主非特权沙箱（bwrap）不可用',
}

export function geminiHostBlocker(
  environment: Pick<Authorization, 'auth_method'>,
  inventory?: InventoryPrerequisites,
  payloadIssue?: string | null
): string | null {
  if (inventory?.available === false) return 'Gemini 宿主服务不可用'
  if (payloadIssue) return payloadIssue
  if (inventory?.payload_state === 'install_on_create')
    return '宿主尚未安装签名载荷'
  if (
    inventory?.payload_state === 'awaiting_redemption' ||
    inventory?.release_activated === false
  ) {
    return '请先兑换 CRAGGemini 内核'
  }
  if (environment.auth_method === 'oauth' && inventory?.oauth_runtime_issue) {
    const code = inventory.oauth_runtime_issue
    return Object.prototype.hasOwnProperty.call(OAUTH_RUNTIME_LABELS, code)
      ? OAUTH_RUNTIME_LABELS[code]
      : '宿主 OAuth 运行条件未满足'
  }
  return null
}

export function geminiAuthorizationLabel(environment: Authorization): string {
  const apiKey = environment.auth_method === 'api_key'
  switch (environment.auth_state) {
    case 'disabled':
      return '已停用'
    case 'reauth_required':
      return apiKey ? '需要重新配置 API Key' : '需要重新授权'
    case 'authorizing':
      return apiKey ? '等待配置 API Key' : '等待 Google 授权'
    case 'authorized':
      if (apiKey) return '已配置 API Key'
      if (environment.oauth_imported) return '已导入 OAuth 凭证'
      if (environment.onboarding?.status === 'failed')
        return '已授权 · 接入验证未通过（不可调度）'
      if (
        environment.onboarding &&
        environment.onboarding.status !== 'completed'
      )
        return '已授权 · 接入验证中（暂不可调度）'
      return '已完成官方 Google 授权'
    default:
      return apiKey ? '未配置 API Key' : '未授权'
  }
}

const INFERENCE_TONES = {
  unknown: { key: 'unknown', cls: 'none', text: '尚无测试或推理记录' },
  running: { key: 'running', cls: 'none', text: '连通推理进行中' },
  completed: { key: 'completed', cls: 'ok', text: '最近连通测试通过' },
  failed: { key: 'failed', cls: 'caution', text: '最近连通测试失败' },
  cancelled: { key: 'cancelled', cls: 'none', text: '最近连通测试已取消' },
} satisfies Record<LastInference['state'] | 'unknown', StatusTone>

function inferenceTone(environment: InferenceEvidence): StatusTone {
  return INFERENCE_TONES[environment.last_inference?.state ?? 'unknown']
}

export function geminiInferenceLabel(environment: InferenceEvidence): string {
  return inferenceTone(environment).text
}

const INFERENCE_ERROR_LABELS: Readonly<Record<string, string>> = {
  gemini_location_unsupported: 'Google 403：地区不受支持或账号受限',
  gemini_account_verification_required: 'Google 账号需完成身份验证',
  gemini_client_unsupported: 'Google 拒绝当前客户端版本（UNSUPPORTED_CLIENT）',
  gemini_account_ineligible: 'Google 账号不符合资格或可能已停用',
  gemini_account_suspended: 'Google 已停用或封禁该账号（403）',
  gemini_auth_failed: 'Google 拒绝账号认证凭据（403）',
  gemini_proxy_error: '代理连接错误',
  gemini_proxy_unavailable: '绑定代理不可用',
  gemini_model_unavailable: '所选模型不可用',
  gemini_models_empty: '未发现可调用模型',
  gemini_oauth_required: 'Google 登录状态无效，需要重新授权',
  gemini_api_key_invalid: 'Gemini API Key 无效或被拒绝',
  gemini_api_key_rejected: 'Gemini API Key 无效或被拒绝',
  gemini_quota_exhausted: '上游配额已耗尽（429）',
  gemini_pool_overloaded: 'Google 号池暂无可用账号（429）',
  gemini_upstream_unavailable: 'Google 上游暂时不可用（503）',
  gemini_content_rejected: '请求内容触发上游安全过滤（429）',
  gemini_inference_failed: '上游请求失败',
  gemini_inference_timeout: '上游响应超时（504）',
  gemini_inference_bad_input: '输入内容不受支持',
  gemini_inference_invalid_output: '上游响应异常或中断',
  gemini_inference_output_limit: '回复超过长度上限',
  gemini_inference_tool_blocked: '当前测试不支持工具调用',
  gemini_inference_start_failed: '本地运行进程启动失败',
  gemini_native_worker_unavailable: 'CRAGGemini 常驻内核未就绪',
  gemini_native_config_invalid: 'CRAGGemini 配置校验未通过',
  gemini_native_tty_unavailable: '宿主机虚拟终端资源不足',
  gemini_native_bridge_timeout: 'CRAGGemini 通道握手超时',
  gemini_authorization_unavailable: 'Google 授权服务暂不可用',
  gemini_terminal_unavailable: '宿主机终端服务不可用',
  gemini_host_unavailable: 'Gemini 宿主服务暂不可用',
  gemini_host_protocol_error: 'Gemini 宿主服务协议不兼容',
  gemini_host_socket_missing: '找不到 Gemini 控制 socket',
  gemini_host_socket_refused: 'Gemini 控制 socket 拒绝连接',
  gemini_host_socket_denied: 'Gemini 控制 socket 无访问权限',
  gemini_host_timeout: 'Gemini 宿主服务响应超时',
  gemini_host_unsupported_platform: 'Gemini 宿主服务不支持当前平台',
  gemini_host_invalid_socket: 'Gemini 控制 socket 路径无效',
  gemini_sandbox_apparmor_restricted: '宿主 AppArmor 限制了 Gemini 沙箱',
  gemini_sandbox_unavailable: '宿主非特权沙箱不可用',
  gemini_host_resource_exhausted: '宿主机文件描述符耗尽（EMFILE/ENFILE）',
  license_required: '未绑定 CRAGGemini 订阅授权名额',
  license_expired: 'CRAGGemini 订阅许可已过期',
  license_not_yet_valid: 'CRAGGemini 许可尚未生效',
  license_invalid: 'CRAGGemini 许可无效',
  license_binding_mismatch: 'CRAGGemini 许可绑定不匹配',
  license_payload_key_mismatch: 'CRAGGemini 许可与当前载荷版本不匹配',
  license_unconfigured: 'CRAGGemini 订阅未配置',
  gemini_subscription_sync_pending: 'CRAGGemini 宿主订阅同步中',
}

export const DEFAULT_GEMINI_TEST_PROMPT = 'hello'
export const ANTIGRAVITY_MODEL_PREFIX = 'ag-'
export const ANTIGRAVITY_CLAUDE_PREFIX = 'anti-'
export const GEMINI_EFFORT_ORDER = [
  'minimal',
  'low',
  'medium',
  'high',
  'xhigh',
] as const

const GEMINI_EFFORT_RANK = new Map<string, number>(
  GEMINI_EFFORT_ORDER.map((tier, idx) => [tier, idx])
)
const GOOGLE_GEMINI_BASE_RE = /^gemini-[a-z0-9]/i
const ANTIGRAVITY_CLAUDE_BASE_RE = /^(?:anti-|ag-)?claude-[a-z0-9]/i
const ANTIGRAVITY_CLAUDE_DOTTED_RE =
  /^(claude-(?:opus|sonnet|haiku)-)(\d+)\.(\d+)(?=$|[-()])/i
const GOOGLE_GEMINI_PAREN_TIER_RE =
  /\((minimal|low|medium|high|xhigh|extra-high|max)\)$/i
const GOOGLE_GEMINI_DASH_TIER_RE =
  /-(minimal|low|medium|high|xhigh|extra-high|max)$/i

function normalizeGeminiEffortToken(raw: string | undefined | null): string {
  const s = String(raw || '')
    .trim()
    .toLowerCase()
    .replace(/^thinking_level_/, '')
  if (s === 'max' || s === 'extra-high' || s === 'extra_high') return 'xhigh'
  return GEMINI_EFFORT_RANK.has(s) ? s : ''
}

export function sortGeminiEfforts(tiers: readonly string[]): string[] {
  const seen = new Set<string>()
  for (const tier of tiers) {
    const norm = normalizeGeminiEffortToken(tier)
    if (norm) seen.add(norm)
  }
  return [...seen].sort(
    (a, b) =>
      (GEMINI_EFFORT_RANK.get(a) ?? 99) - (GEMINI_EFFORT_RANK.get(b) ?? 99)
  )
}

export function isGoogleGeminiBase(modelId: string): boolean {
  const stripped = String(modelId || '')
    .trim()
    .replace(/^models\//i, '')
  return GOOGLE_GEMINI_BASE_RE.test(stripped)
}

export function isAntigravityClaudeBase(modelId: string): boolean {
  const stripped = String(modelId || '')
    .trim()
    .replace(/^models\//i, '')
  return ANTIGRAVITY_CLAUDE_BASE_RE.test(stripped)
}

function stripAntigravityDisplayPrefix(rawId: string): string {
  const trimmed = String(rawId || '').trim()
  const lower = trimmed.toLowerCase()
  if (lower.startsWith(ANTIGRAVITY_CLAUDE_PREFIX)) {
    const rest = trimmed.slice(ANTIGRAVITY_CLAUDE_PREFIX.length)
    return /^claude-/i.test(rest) ? rest : trimmed
  }
  if (lower.startsWith(ANTIGRAVITY_MODEL_PREFIX)) {
    return trimmed.slice(ANTIGRAVITY_MODEL_PREFIX.length)
  }
  return trimmed
}

export function abstractAntigravityClaudeId(rawId: string): {
  baseId: string
  publicId: string
  effort: string | null
  isTiered: boolean
} {
  const stripped = String(rawId || '')
    .trim()
    .replace(/^models\//i, '')
  const unprefixed = stripAntigravityDisplayPrefix(stripped)
  let work = unprefixed.replace(ANTIGRAVITY_CLAUDE_DOTTED_RE, '$1$2-$3')
  let effort: string | null = null
  let isTiered = false

  const parenMatch = GOOGLE_GEMINI_PAREN_TIER_RE.exec(work)
  if (parenMatch && parenMatch.index > 0) {
    const parsed = normalizeGeminiEffortToken(parenMatch[1])
    if (parsed) {
      work = work.slice(0, parenMatch.index)
      effort = parsed
      isTiered = true
    }
  } else {
    const dashMatch = GOOGLE_GEMINI_DASH_TIER_RE.exec(work)
    if (dashMatch && dashMatch.index > 0) {
      const parsed = normalizeGeminiEffortToken(dashMatch[1])
      if (parsed) {
        work = work.slice(0, dashMatch.index)
        effort = parsed
        isTiered = true
      }
    }
  }

  if (/-thinking$/i.test(work) && work.length > '-thinking'.length) {
    work = work.slice(0, -'-thinking'.length)
  }

  if (!isTiered) {
    const dashMatch = GOOGLE_GEMINI_DASH_TIER_RE.exec(work)
    if (dashMatch && dashMatch.index > 0) {
      const parsed = normalizeGeminiEffortToken(dashMatch[1])
      if (parsed) {
        work = work.slice(0, dashMatch.index)
        effort = parsed
        isTiered = true
      }
    }
  }

  return {
    baseId: work,
    publicId: `${ANTIGRAVITY_CLAUDE_PREFIX}${work}`,
    effort,
    isTiered,
  }
}

export function abstractGoogleGeminiId(rawId: string): {
  baseId: string
  effort: string | null
  isTiered: boolean
} {
  const stripped = String(rawId || '')
    .trim()
    .replace(/^models\//i, '')
  if (!isGoogleGeminiBase(stripped)) {
    return { baseId: stripped, effort: null, isTiered: false }
  }
  const parenMatch = GOOGLE_GEMINI_PAREN_TIER_RE.exec(stripped)
  if (parenMatch && parenMatch.index > 0) {
    const effort = normalizeGeminiEffortToken(parenMatch[1])
    if (effort) {
      return {
        baseId: stripped.slice(0, parenMatch.index),
        effort,
        isTiered: true,
      }
    }
  }
  const dashMatch = GOOGLE_GEMINI_DASH_TIER_RE.exec(stripped)
  if (dashMatch && dashMatch.index > 0) {
    const effort = normalizeGeminiEffortToken(dashMatch[1])
    if (effort) {
      return {
        baseId: stripped.slice(0, dashMatch.index),
        effort,
        isTiered: true,
      }
    }
  }
  return { baseId: stripped, effort: null, isTiered: false }
}

export type GeminiModelProvider = 'google' | 'anthropic' | 'openai'

export type GeminiModelCatalogEntry = {
  id: string
  provider: GeminiModelProvider
  quota_group: string
}

export type GeminiGroupedModel = {
  rawId: string
  publicId: string
  provider: GeminiModelProvider
  quotaGroup: string
  efforts: string[]
}

export type GeminiModelGroup = {
  provider: GeminiModelProvider
  label: string
  models: GeminiGroupedModel[]
}

const MODEL_GROUP_LABELS: Readonly<Record<GeminiModelProvider, string>> = {
  google: 'Google Gemini',
  anthropic: 'Anthropic（API 前缀 anti-）',
  openai: 'OpenAI / 第三方（API 前缀 ag-）',
}

function inferModelProvider(rawId: string): GeminiModelProvider {
  const base = stripAntigravityDisplayPrefix(rawId).toLowerCase()
  if (base.startsWith('claude-')) return 'anthropic'
  if (/^(gpt-|o[1-9]|chatgpt|codex-)/.test(base)) return 'openai'
  return 'google'
}

export function groupGeminiModels(
  models: readonly string[],
  catalog?: readonly GeminiModelCatalogEntry[] | null
): GeminiModelGroup[] {
  const catalogMap = new Map<string, GeminiModelCatalogEntry>()
  for (const entry of catalog ?? []) {
    if (entry?.id) catalogMap.set(entry.id, entry)
  }
  const buckets: Record<GeminiModelProvider, GeminiGroupedModel[]> = {
    google: [],
    anthropic: [],
    openai: [],
  }
  const googleByBase = new Map<
    string,
    { entry: GeminiGroupedModel; efforts: string[] }
  >()
  const claudeByBase = new Map<
    string,
    { entry: GeminiGroupedModel; efforts: string[] }
  >()
  const seenNonGoogle = new Set<string>()
  for (const raw of models) {
    const rawId = raw?.trim()
    if (!rawId) continue
    const rawMeta = catalogMap.get(rawId)
    const preliminaryProvider: GeminiModelProvider =
      rawMeta?.provider === 'google' ||
      rawMeta?.provider === 'anthropic' ||
      rawMeta?.provider === 'openai'
        ? rawMeta.provider
        : inferModelProvider(rawId)
    if (preliminaryProvider === 'google' && isGoogleGeminiBase(rawId)) {
      const abs = abstractGoogleGeminiId(rawId)
      const baseId = abs.baseId
      const baseKey = baseId.toLowerCase()
      const meta = rawMeta ?? catalogMap.get(baseId)
      const quotaGroup =
        meta?.quota_group ||
        (baseKey.includes('argon') ? 'gemini-argon-wtu' : 'gemini')
      let existing = googleByBase.get(baseKey)
      if (!existing) {
        const groupedEntry: GeminiGroupedModel = {
          rawId: baseId,
          publicId: baseId,
          provider: 'google',
          quotaGroup,
          efforts: [],
        }
        existing = { entry: groupedEntry, efforts: [] }
        googleByBase.set(baseKey, existing)
        buckets.google.push(groupedEntry)
      }
      if (abs.isTiered && abs.effort) {
        existing.efforts.push(abs.effort)
        existing.entry.efforts = sortGeminiEfforts(existing.efforts)
      }
      continue
    }
    if (preliminaryProvider === 'anthropic' && isAntigravityClaudeBase(rawId)) {
      const abs = abstractAntigravityClaudeId(rawId)
      const baseKey = abs.publicId.toLowerCase()
      const meta =
        rawMeta ?? catalogMap.get(abs.baseId) ?? catalogMap.get(abs.publicId)
      const quotaGroup = meta?.quota_group || '3p'
      let existing = claudeByBase.get(baseKey)
      if (!existing) {
        const groupedEntry: GeminiGroupedModel = {
          rawId: abs.baseId,
          publicId: abs.publicId,
          provider: 'anthropic',
          quotaGroup,
          efforts: [],
        }
        existing = { entry: groupedEntry, efforts: [] }
        claudeByBase.set(baseKey, existing)
        buckets.anthropic.push(groupedEntry)
      }
      if (abs.isTiered && abs.effort) {
        existing.efforts.push(abs.effort)
        existing.entry.efforts = sortGeminiEfforts(existing.efforts)
      }
      continue
    }
    if (seenNonGoogle.has(rawId)) continue
    seenNonGoogle.add(rawId)
    const provider = preliminaryProvider
    const publicId =
      provider === 'google'
        ? rawId
        : provider === 'anthropic'
          ? rawId.toLowerCase().startsWith(ANTIGRAVITY_CLAUDE_PREFIX)
            ? rawId
            : `${ANTIGRAVITY_CLAUDE_PREFIX}${rawId.replace(/^ag-/i, '')}`
          : rawId.toLowerCase().startsWith(ANTIGRAVITY_MODEL_PREFIX)
            ? rawId
            : `${ANTIGRAVITY_MODEL_PREFIX}${rawId}`
    const quotaGroup =
      rawMeta?.quota_group ||
      (provider !== 'google'
        ? '3p'
        : rawId.toLowerCase().includes('argon')
          ? 'gemini-argon-wtu'
          : 'gemini')
    buckets[provider].push({
      rawId,
      publicId,
      provider,
      quotaGroup,
      efforts: [],
    })
  }
  return (['google', 'anthropic', 'openai'] as const)
    .filter((provider) => buckets[provider].length > 0)
    .map((provider) => ({
      provider,
      label: MODEL_GROUP_LABELS[provider],
      models: buckets[provider],
    }))
}

export type GeminiModelQuotaEntry = {
  model: string
  remaining_fraction: number | null
  reset_at?: string | null
}

export type GeminiQuotaGroupEntry = {
  name: string
  windows: ReadonlyArray<{
    id: string
    period: '5h' | 'weekly'
    remaining_fraction: number | null
    reset_at?: string | null
  }>
}

export type GeminiModelAvailabilityEntry = GeminiGroupedModel & {
  remainingFraction: number | null
  resetAt: string | null
  exhausted: boolean
  available: boolean
}

export type GeminiModelAvailabilityGroup = {
  provider: GeminiModelProvider
  label: string
  models: GeminiModelAvailabilityEntry[]
}

export type GeminiModelAvailabilitySummary = {
  groups: GeminiModelAvailabilityGroup[]
  models: GeminiModelAvailabilityEntry[]
  total: number
  availableCount: number
  exhaustedCount: number
}

function canonicalModelMatchKey(rawId: string): string {
  const trimmed = String(rawId || '')
    .trim()
    .replace(/^models\//i, '')
  if (!trimmed) return ''
  const unprefixed = stripAntigravityDisplayPrefix(trimmed)
  if (
    inferModelProvider(unprefixed) === 'google' &&
    isGoogleGeminiBase(unprefixed)
  ) {
    return abstractGoogleGeminiId(unprefixed).baseId.toLowerCase()
  }
  if (
    inferModelProvider(unprefixed) === 'anthropic' &&
    isAntigravityClaudeBase(unprefixed)
  ) {
    return abstractAntigravityClaudeId(unprefixed).baseId.toLowerCase()
  }
  return unprefixed.toLowerCase()
}

function isQuotaFraction(value: unknown): value is number {
  return (
    typeof value === 'number' &&
    Number.isFinite(value) &&
    value >= 0 &&
    value <= 1
  )
}

function parseValidResetMs(resetAt: string | null | undefined): number {
  if (!resetAt) return NaN
  const ms = Date.parse(resetAt)
  return Number.isFinite(ms) && ms > 0 ? ms : NaN
}

function isFutureOrOpenReset(
  resetAt: string | null | undefined,
  now: number
): boolean {
  const ms = parseValidResetMs(resetAt)
  return !Number.isFinite(ms) || ms > now
}

/**
 * Single source of truth for per-model availability & tightest quota reading across
 * VM list cells and Gemini environment detail drawers.
 */
export function geminiModelAvailability(
  environment: {
    models?: readonly string[]
    account?: {
      model_catalog?: readonly GeminiModelCatalogEntry[]
      quotas?: readonly GeminiModelQuotaEntry[]
      quota_groups?: readonly GeminiQuotaGroupEntry[]
    } | null
    quota_status?: {
      exhausted_models?: readonly string[]
    } | null
  },
  now = Date.now()
): GeminiModelAvailabilitySummary {
  const rawModels =
    environment.models && environment.models.length > 0
      ? environment.models
      : (environment.account?.quotas ?? []).map((q) => q.model)
  const baseGroups = groupGeminiModels(
    rawModels,
    environment.account?.model_catalog
  )
  const exhaustedSet = new Set(
    (environment.quota_status?.exhausted_models ?? [])
      .map(canonicalModelMatchKey)
      .filter(Boolean)
  )
  const quotasByKey = new Map<string, GeminiModelQuotaEntry[]>()
  for (const quota of environment.account?.quotas ?? []) {
    const key = canonicalModelMatchKey(quota?.model)
    if (!key) continue
    const list = quotasByKey.get(key)
    if (list) list.push(quota)
    else quotasByKey.set(key, [quota])
  }
  const groupWindows = (environment.account?.quota_groups ?? []).flatMap(
    (g) => g?.windows ?? []
  )

  const groups: GeminiModelAvailabilityGroup[] = baseGroups.map((group) => ({
    provider: group.provider,
    label: group.label,
    models: group.models.map((entry) => {
      const matchKey = canonicalModelMatchKey(entry.publicId)
      const applicableGroups = new Set<string>([entry.quotaGroup])
      if (entry.quotaGroup === 'gemini-argon-wtu')
        applicableGroups.add('gemini')

      const candidates: Array<{
        remaining_fraction: number | null
        reset_at?: string | null
      }> = []
      for (const q of quotasByKey.get(matchKey) ?? []) {
        if (isFutureOrOpenReset(q.reset_at, now)) candidates.push(q)
      }
      for (const win of groupWindows) {
        const match = /^(gemini-argon-wtu|gemini|3p)-(5h|weekly)$/.exec(
          win?.id ?? ''
        )
        if (
          match &&
          applicableGroups.has(match[1]) &&
          isFutureOrOpenReset(win.reset_at, now)
        ) {
          candidates.push(win)
        }
      }

      let minRemaining: number | null = null
      let resetAt: string | null = null
      for (const c of candidates) {
        if (!isQuotaFraction(c.remaining_fraction)) continue
        const cReset = Number.isFinite(parseValidResetMs(c.reset_at))
          ? (c.reset_at ?? null)
          : null
        if (minRemaining == null || c.remaining_fraction < minRemaining) {
          minRemaining = c.remaining_fraction
          resetAt = cReset
        } else if (
          c.remaining_fraction === minRemaining &&
          !resetAt &&
          cReset
        ) {
          resetAt = cReset
        }
      }
      if (minRemaining == null) {
        resetAt =
          candidates.find((c) => Number.isFinite(parseValidResetMs(c.reset_at)))
            ?.reset_at ?? null
      }

      const exhausted =
        exhaustedSet.has(matchKey) ||
        (minRemaining != null && minRemaining <= 0)
      return {
        ...entry,
        remainingFraction: minRemaining,
        resetAt,
        exhausted,
        available: !exhausted,
      }
    }),
  }))

  const models = groups.flatMap((g) => g.models)
  const exhaustedCount = models.filter((m) => m.exhausted).length
  return {
    groups,
    models,
    total: models.length,
    availableCount: models.length - exhaustedCount,
    exhaustedCount,
  }
}

function isBlockedTestModel(id: string): boolean {
  const lower = id.trim().toLowerCase()
  return (
    !lower ||
    lower.endsWith('-disabled') ||
    lower.startsWith('tab_') ||
    lower.includes('-tiered') ||
    lower.endsWith('-sonar')
  )
}

export function defaultGeminiTestModel(models: readonly string[]): string {
  const clean = models.filter(Boolean)
  if (!clean.length) return ''
  const usable = clean.filter((id) => !isBlockedTestModel(id))
  const pool = usable.length ? usable : clean
  const foldedPool: string[] = []
  const seen = new Set<string>()
  for (const rawId of pool) {
    const trimmed = rawId.trim()
    const provider = inferModelProvider(trimmed)
    const candidate =
      provider === 'google' && isGoogleGeminiBase(trimmed)
        ? abstractGoogleGeminiId(trimmed).baseId
        : trimmed
    if (!candidate || seen.has(candidate)) continue
    seen.add(candidate)
    foldedPool.push(candidate)
  }
  return (
    foldedPool.find((id) => id === 'gemini-4-neon') ??
    foldedPool.find((id) => id.startsWith('gemini-4-neon')) ??
    foldedPool.find((id) => id === 'gemini-helium') ??
    foldedPool.find((id) => id.startsWith('gemini-helium')) ??
    foldedPool.find((id) => id.startsWith('gemini-4-')) ??
    foldedPool.find((id) => id === 'gemini-3.8-flash') ??
    foldedPool.find((id) => id.startsWith('gemini-3.8-flash')) ??
    foldedPool.find((id) => id === 'gemini-3.1-flash-image') ??
    foldedPool.find((id) => id.startsWith('gemini-')) ??
    foldedPool[0] ??
    ''
  )
}

const INFERENCE_ERROR_ACTIONS: Readonly<Record<string, string>> = {
  gemini_account_verification_required:
    '处理方式：在对应 Google 账号已登录的浏览器中打开「账号」页的验证链接完成核验，随后刷新账号并重新测试。',
  gemini_location_unsupported:
    '处理方式：Google 返回 403 拒绝 Antigravity，可能因出口地区不受支持（UNSUPPORTED_REGION），也可能因账号已停用；资格查询或模型列表有时仍显示正常，请以实际对话测试为准。若为地区限制，请在「代理」页更换支持地区（如美国住宅）的代理后刷新或重测；若账号已停用，请提交申诉或更换账号。',
  gemini_client_unsupported:
    '处理方式：Google 拒绝当前 Antigravity 客户端版本或指纹标识（403 UNSUPPORTED_CLIENT），并非账号订阅失效；请先前往「设置 → Gemini 维护」更新 CRAGGemini 与官方 CLI 基准，再刷新账号或重新测试。',
  gemini_account_ineligible:
    '处理方式：Google 判定该账号不符合 Antigravity 资格或可能已被停用（403）；资格查询不一定及时反映停用状态，请以实际对话测试确认。若上游提示 TOS_VIOLATION，请在 Google 侧提交申诉或更换账号。',
  gemini_account_suspended:
    '处理方式：Google 已停用或封禁该账号的 Antigravity 服务（403），请在 Google 侧提交申诉或更换其他健康账号。',
  gemini_auth_failed:
    '处理方式：Google 拒绝了该账号的认证凭据（403），请在「账号」页重新授权或更换账号。',
  gemini_oauth_required:
    '处理方式：Antigravity 未识别到有效的 Google 登录（可能是凭据过期、被吊销，或导入的账号类型与凭据不符）。请在「账号」页重新完成官方 Google 授权；若通过 RT / JSON 导入，请导入 AGY 导出的完整 JSON（保留 auth_method 与 unified 字段）。授权浏览器需与绑定代理出口地区一致。',
  gemini_api_key_invalid:
    '处理方式：请在 Google AI Studio 核对 API Key 有效性、计费状态与项目权限后重新填写。',
  gemini_api_key_rejected:
    '处理方式：请在 Google AI Studio 核对 API Key 有效性、计费状态与项目权限后重新填写。',
  gemini_quota_exhausted:
    '处理方式：上游模型配额已耗尽（429 RESOURCE_EXHAUSTED），请等待配额窗口重置、切换其他模型，或交由调度器自动切换可用账号。',
  gemini_pool_overloaded:
    '处理方式：当前没有可调度的健康 Gemini 账号（可能全部处于冷却、限流或未就绪状态），请检查账号状态与额度或稍后重试。',
  gemini_upstream_unavailable:
    '处理方式：Google 上游返回 503 临时不可用，调度器已自动保留常驻通道并热切号重试，无需手动重启。',
  gemini_content_rejected:
    '处理方式：请求内容触发 Google 上游安全过滤（429），账号配额与健康度未受影响，请精简或调整提示词后重试。',
  gemini_proxy_error:
    '处理方式：无法通过绑定代理连接 Google 上游，请在「代理」页测通检查 SOCKS5 / HTTP 节点连通性与出口稳定性，或更换代理后重试。',
  gemini_proxy_unavailable:
    '处理方式：当前绑定的代理不可用，请在「代理」页重新绑定健康可用的 SOCKS5 / HTTP 代理（支持 IPv4 或域名）。',
  gemini_model_unavailable:
    '处理方式：上游暂不支持或未对该账号开放所选模型（404），请先点击「拉取模型」刷新可用目录后再选。',
  gemini_models_empty:
    '处理方式：上游未返回可调用模型，请检查代理连通性、账号资格或重新授权后再拉取模型。',
  gemini_inference_timeout:
    '处理方式：Google 上游响应超时（504），可能是代理延迟过高或模型负载波动，请检查代理节点延迟后重试。',
  gemini_inference_bad_input: '处理方式：请缩短提示词或改用纯文本内容后重试。',
  gemini_inference_invalid_output:
    '处理方式：上游返回空回复或流式传输中途中断，请稍后重试或切换其他模型确认。',
  gemini_inference_output_limit:
    '处理方式：模型回复超出本次测试输出长度上限，请精简提示词或要求简短回答后重试。',
  gemini_inference_tool_blocked:
    '处理方式：连通性测试通道仅支持文本对话验证，请改用纯文本提示词重试。',
  gemini_inference_failed:
    '处理方式：上游返回瞬态错误（如 502/520），调度器会自动热切号重试；若持续失败请检查绑定代理连通性与宿主日志。',
  gemini_native_worker_unavailable:
    '处理方式：CRAGGemini 常驻内核正在预热或异常退出，请稍候重试，或前往「设置 → Gemini 维护」检查载荷与宿主服务。',
  gemini_native_config_invalid:
    '处理方式：CRAGGemini 拒绝了当前运行配置（版本或字段不兼容），请前往「设置 → Gemini 维护」对齐宿主脚本与签名载荷版本后重试。',
  gemini_native_tty_unavailable:
    '处理方式：宿主机可用虚拟终端资源不足，请检查并重启宿主机 vm2api-gemini 服务。',
  gemini_native_bridge_timeout:
    '处理方式：CRAGGemini 本地通信通道握手超时，请稍候重试或检查宿主机 vm2api-gemini 服务日志。',
  gemini_authorization_unavailable:
    '处理方式：宿主服务在线但未能拉起授权进程，请检查宿主机日志与绑定代理的出口连通性。',
  gemini_sandbox_apparmor_restricted:
    '处理方式：宿主机 AppArmor 限制了非特权 user namespace，请前往「设置 → Gemini 维护」执行「修复安装」或在宿主机运行 prepare-gemini。',
  gemini_sandbox_unavailable:
    '处理方式：宿主机非特权沙箱（bwrap）不可用，请前往「设置 → Gemini 维护」诊断宿主并检查 bubblewrap 与服务日志。',
  gemini_host_resource_exhausted:
    '处理方式：宿主机文件描述符耗尽（EMFILE/ENFILE），请重启 vm2api-gemini 服务并检查 Unix 控制连接池是否泄漏。',
  license_required:
    '处理方式：请在「账号」页为当前环境绑定可用的 CRAGGemini 订阅授权名额。',
  license_expired:
    '处理方式：CRAGGemini 订阅已过期，请前往订阅页续费或兑换新码后再试。',
  license_not_yet_valid:
    '处理方式：请核对宿主机系统时间与 CRAGGemini 许可生效时间。',
  license_invalid:
    '处理方式：请确认 CRAGGemini 宿主订阅已激活且未处于同步中，然后在「账号」页点击「重新绑定 CRAG 授权名额」，或前往「设置 → Gemini 维护」检查载荷与宿主订阅目录。',
  license_binding_mismatch:
    '处理方式：许可与当前环境设备或宿主机名单不一致，请在「账号」页点击「重新绑定 CRAG 授权名额」。',
  license_payload_key_mismatch:
    '处理方式：CRAGGemini 载荷密钥已更新，请在「账号」页点击「重新绑定 CRAG 授权名额」以换签当前版本许可。',
  license_unconfigured:
    '处理方式：请先在「订阅 CRAG」或「导入 → Gemini」完成 CRAGGemini 兑换与激活。',
  gemini_subscription_sync_pending:
    '处理方式：宿主机上次订阅变更尚未完成同步，请点击「继续同步订阅」或稍候等待自动恢复。',
}

export function geminiInferenceErrorLabel(
  code?: string | null,
  upstreamReason?: string | null
): string {
  if (
    code === 'gemini_account_ineligible' &&
    upstreamReason?.trim().toUpperCase() === 'TOS_VIOLATION'
  ) {
    return 'Google 因违反服务条款已停用该账号（TOS_VIOLATION）'
  }
  if (
    code &&
    Object.prototype.hasOwnProperty.call(INFERENCE_ERROR_LABELS, code)
  )
    return INFERENCE_ERROR_LABELS[code]
  return isGeminiHostIssue(code) ? '宿主运行环境故障' : '未知原因'
}

export function geminiInferenceErrorAction(
  code?: string | null,
  upstreamReason?: string | null
): string | null {
  if (
    code === 'gemini_account_ineligible' &&
    upstreamReason?.trim().toUpperCase() === 'TOS_VIOLATION'
  ) {
    return '处理方式：Google 因违反服务条款已停用该账号的 Antigravity 服务（403 TOS_VIOLATION），请通过申诉链接提交复核或更换其他健康账号。'
  }
  if (
    code &&
    Object.prototype.hasOwnProperty.call(INFERENCE_ERROR_ACTIONS, code)
  )
    return INFERENCE_ERROR_ACTIONS[code]
  return isGeminiHostIssue(code)
    ? '处理方式：请前往「设置 → Gemini 维护」检查宿主机服务、签名载荷与日志。'
    : null
}

const SAFE_FORMS_PATH = /^\/[A-Za-z0-9_-]{6,64}$/

export function safeGeminiDetail(value: string): string {
  const plain = value.replace(/\\\//g, '/')
  if (/%[a-f\d]{2}|\\u[a-f\d]{4}/i.test(plain)) return '[redacted]'
  return plain.replace(
    /bearer\s+\S+|(?:ya29\.|1\/\/|4\/0|AIza|eyJ[\w-]+\.)[^\s"'<>]*|postgres(?:ql)?:\/\/[^\s"'<>]+|[a-z][a-z\d+.-]*:\/\/[^\s/"'<>]*@[^\s"'<>]*|(?:code|access[_-]?token|refresh[_-]?token|id[_-]?token|client_secret|password)[\\"']*\s*[:=]\s*.*/gi,
    '[redacted]'
  )
}

const URL_SECRET_RE =
  /bearer\s+\S+|(?:ya29\.|1\/\/|4\/0|AIza|eyJ[\w-]+\.)[^\s"'<>]*|postgres(?:ql)?:\/\/[^\s"'<>]+|[a-z][a-z\d+.-]*:\/\/[^\s/"'<>]*@[^\s"'<>]*/i

const FORBIDDEN_ACTION_QUERY_KEYS = new Set([
  'code',
  'access_token',
  'refresh_token',
  'id_token',
  'client_secret',
  'password',
  'token',
  'oauth_token',
  'redirect_uri',
  'redirect',
  'redirect_url',
  'return_to',
  'next',
  'dest',
  'destination',
  'url',
  'target',
  'callback',
  'post_logout_redirect_uri',
])

const ALLOWED_ACTION_ORIGINS = new Set([
  'https://accounts.google.com',
  'https://support.google.com',
  'https://forms.gle',
])

const UNICODE_ESCAPE_RE = /\\u[0-9a-fA-F]{4}/
const ACTION_PATH_RE = /^\/[A-Za-z0-9._~/-]+$/
const CONTINUE_PATH_RE = /^\/[A-Za-z0-9._~/-]*$/
const RAW_QUERY_KEY_RE = /^[A-Za-z0-9._~+%-]+$/
const RAW_QUERY_VAL_RE = /^[A-Za-z0-9._~:/?@!$'()*+,;=%-]+$/
const DECODED_QUERY_KEY_RE = /^[A-Za-z][A-Za-z0-9_.-]{0,63}$/

function hasControlChar(s: string): boolean {
  for (let i = 0; i < s.length; i += 1) {
    const code = s.charCodeAt(i)
    if (code <= 0x1f || code === 0x7f) return true
  }
  return false
}

function percentDecodeOnceStrict(s: string): string | null {
  try {
    const decoded = decodeURIComponent(s)
    if (hasControlChar(decoded)) return null
    return decoded
  } catch {
    return null
  }
}

function hasUrlSecretOrBadEncoding(value: string): boolean {
  let cur = value
  for (let i = 0; i < 3; i += 1) {
    if (URL_SECRET_RE.test(cur)) return true
    const nxt = percentDecodeOnceStrict(cur)
    if (nxt === null) return true
    if (nxt === cur) break
    cur = nxt
  }
  return URL_SECRET_RE.test(cur)
}

function hasExplicitAuthorityPortOrCred(rawHttpsUrl: string): boolean {
  if (!rawHttpsUrl.startsWith('https://')) return true
  const rest = rawHttpsUrl.slice('https://'.length)
  const match = rest.search(/[/?#]/)
  const auth = match === -1 ? rest : rest.slice(0, match)
  return !auth || auth.includes('@') || auth.includes(':')
}

function validateActionPath(path: string, allowEmpty: boolean): boolean {
  if (!path) return allowEmpty
  const re = allowEmpty ? CONTINUE_PATH_RE : ACTION_PATH_RE
  return (
    re.test(path) &&
    !path.includes('//') &&
    !path.includes('\\') &&
    !path.split('/').includes('..')
  )
}

function isGoogleContinueHost(host: string): boolean {
  const h = host.toLowerCase()
  return (
    h === 'google.com' || h.endsWith('.google.com') || h.endsWith('.google')
  )
}

function validateGoogleActionQuery(query: string, depth: number): boolean {
  if (!query) return true
  for (const segment of query.split('&')) {
    const eq = segment.indexOf('=')
    if (eq === -1) {
      if (segment.toLowerCase() === 'authuser') continue
      return false
    }
    if (eq === 0) return false
    const rawKey = segment.slice(0, eq)
    const rawVal = segment.slice(eq + 1)
    if (!rawVal) {
      if (rawKey.toLowerCase() === 'authuser') continue
      return false
    }
    if (!RAW_QUERY_KEY_RE.test(rawKey) || !RAW_QUERY_VAL_RE.test(rawVal)) {
      return false
    }
    let decodedKey = rawKey
    for (let i = 0; i < 3; i += 1) {
      const nxt = percentDecodeOnceStrict(decodedKey)
      if (nxt === null) return false
      if (nxt === decodedKey) break
      decodedKey = nxt
    }
    if (!DECODED_QUERY_KEY_RE.test(decodedKey)) return false
    const lowerKey = decodedKey.toLowerCase()
    if (FORBIDDEN_ACTION_QUERY_KEYS.has(lowerKey)) return false
    if (lowerKey === 'continue' || lowerKey === 'followup') {
      if (depth >= 2) return false
      const target = percentDecodeOnceStrict(rawVal)
      if (
        !target ||
        target.includes('#') ||
        /\s/.test(target) ||
        hasControlChar(target) ||
        UNICODE_ESCAPE_RE.test(target) ||
        !target.startsWith('https://') ||
        hasExplicitAuthorityPortOrCred(target)
      ) {
        return false
      }
      let sub: URL
      try {
        sub = new URL(target)
      } catch {
        return false
      }
      if (
        sub.protocol !== 'https:' ||
        sub.username ||
        sub.password ||
        sub.port ||
        sub.hash ||
        !isGoogleContinueHost(sub.hostname) ||
        !validateActionPath(sub.pathname, true) ||
        hasUrlSecretOrBadEncoding(target)
      ) {
        return false
      }
      const qIdx = target.indexOf('?')
      const rawSubQuery = qIdx === -1 ? '' : target.slice(qIdx + 1)
      if (!validateGoogleActionQuery(rawSubQuery, depth + 1)) return false
    } else {
      const rounds = [rawVal]
      let cur = rawVal
      for (let i = 0; i < 3; i += 1) {
        const nxt = percentDecodeOnceStrict(cur)
        if (nxt === null) return false
        rounds.push(nxt)
        if (nxt === cur) break
        cur = nxt
      }
      for (const item of rounds) {
        const lower = item.toLowerCase()
        if (
          lower.includes('http://') ||
          lower.includes('https://') ||
          lower.includes('//') ||
          lower.includes('javascript:') ||
          lower.includes('data:') ||
          URL_SECRET_RE.test(item)
        ) {
          return false
        }
      }
    }
  }
  return true
}

function passiveGoogleAction(value: string) {
  const s = value.trim()
  if (
    !s ||
    s.length > 2048 ||
    s.includes('#') ||
    /\s/.test(s) ||
    hasControlChar(s) ||
    UNICODE_ESCAPE_RE.test(s) ||
    !s.startsWith('https://') ||
    hasExplicitAuthorityPortOrCred(s)
  ) {
    return false
  }
  let parsed: URL
  try {
    parsed = new URL(s)
  } catch {
    return false
  }
  if (
    parsed.protocol !== 'https:' ||
    parsed.username ||
    parsed.password ||
    parsed.port ||
    parsed.hash ||
    !ALLOWED_ACTION_ORIGINS.has(parsed.origin) ||
    parsed.pathname.toLowerCase().startsWith('/o/oauth2/') ||
    !validateActionPath(parsed.pathname, false) ||
    hasUrlSecretOrBadEncoding(s)
  ) {
    return false
  }
  const qIdx = s.indexOf('?')
  const rawQuery = qIdx === -1 ? '' : s.slice(qIdx + 1)
  return validateGoogleActionQuery(rawQuery, 0)
}

export function safeGoogleValidationUrl(value?: string | null): string | null {
  if (typeof value !== 'string' || !value || value.length > 2048) return null
  if (!passiveGoogleAction(value)) return null
  try {
    const parsed = new URL(value.trim())
    if (
      parsed.origin !== 'https://accounts.google.com' ||
      parsed.username ||
      parsed.password ||
      parsed.hash
    )
      return null
    return parsed.href
  } catch {
    return null
  }
}

export function safeGoogleAppealUrl(value?: string | null): string | null {
  if (typeof value !== 'string' || !value || value.length > 2048) return null
  if (!passiveGoogleAction(value)) return null
  try {
    const parsed = new URL(value.trim())
    if (parsed.username || parsed.password || parsed.hash) return null
    if (
      parsed.origin === 'https://forms.gle' &&
      SAFE_FORMS_PATH.test(parsed.pathname) &&
      !parsed.search
    ) {
      return parsed.href
    }
    if (parsed.origin === 'https://support.google.com') {
      return parsed.href
    }
    return null
  } catch {
    return null
  }
}

/**
 * 上游资格提示。`lastInference` 是比账号检查更新的成功宿主推理时，
 * 说明验证已完成，旧的资格结论不再提示。
 */
export function geminiEligibilityNotice(
  account?: {
    eligibility?: string | null
    upstream_reason?: string | null
    error_message?: string | null
    validation_url?: string | null
    appeal_url?: string | null
    checked_at?: string | null
  } | null,
  lastInference?: Pick<LastInference, 'state' | 'finished_at'> | null
): {
  label: string
  action: string
  validationUrl: string | null
  appealUrl?: string | null
  detail?: string | null
  advisory: boolean
} | null {
  if (lastInference?.state === 'completed' && lastInference.finished_at) {
    const checked = account?.checked_at ? Date.parse(account.checked_at) : NaN
    const finished = Date.parse(lastInference.finished_at)
    // 抑制提示需要证明这次推理比资格结论更新。缺失或无法解析的 checked_at
    // 不是证明（面板的 checked_at 没有兜底，缺字段就下发 null），而误抑制会
    // 连一键验证链接一起藏掉，此时后端仍按 eligibility 冷却该账号。
    if (
      Number.isFinite(checked) &&
      Number.isFinite(finished) &&
      finished >= checked
    )
      return null
  }
  const detail = account?.error_message?.trim() || null
  const reason = account?.upstream_reason?.trim().toUpperCase() || null
  const appealUrl = safeGoogleAppealUrl(
    account?.appeal_url ?? account?.validation_url
  )
  switch (account?.eligibility) {
    case 'verification_required':
      return {
        label: 'Google 要求先完成账号身份验证（VALIDATION_REQUIRED）',
        action:
          '请在对应 Google 账号浏览器打开下方验证链接完成核验，随后返回刷新账号状态即可恢复对话。',
        validationUrl: safeGoogleValidationUrl(account.validation_url),
        appealUrl: null,
        detail,
        advisory: false,
      }
    case 'location_unsupported':
      return {
        label: 'Google 返回 403：地区不受支持或账号已停用',
        action:
          '资格查询或模型列表有时仍显示正常，请以实际对话测试为准。若为地区限制（UNSUPPORTED_REGION），请在「代理」页更换支持地区（如美国住宅）的代理后刷新或重测；若账号已停用，请提交申诉或更换账号。',
        validationUrl: null,
        appealUrl,
        detail,
        advisory: false,
      }
    case 'client_unsupported':
      return {
        label: 'Google 拒绝当前客户端版本或指纹标识（UNSUPPORTED_CLIENT）',
        action:
          '这通常与客户端版本或指纹标识有关，不代表账号订阅失效；请前往「设置 → Gemini 维护」更新最新 CRAGGemini 与官方 CLI 基准，再刷新账号或重新测试验证。',
        validationUrl: null,
        appealUrl: null,
        detail,
        advisory: false,
      }
    case 'ineligible':
      if (reason === 'TOS_VIOLATION') {
        return {
          label: 'Google 因违反服务条款已停用该账号（TOS_VIOLATION）',
          action:
            '该账号的 Antigravity 服务已被 Google 停用；如确认误判可打开下方申诉表单提交申诉，或更换其他健康账号。',
          validationUrl: null,
          appealUrl,
          detail,
          advisory: false,
        }
      }
      if (reason === 'ACCOUNT_SUSPENDED') {
        return {
          label: 'Google 已停用或封禁该账号（ACCOUNT_SUSPENDED）',
          action:
            '该账号的 Antigravity 服务已被 Google 停用，请在 Google 侧申诉或更换其他健康账号。',
          validationUrl: null,
          appealUrl,
          detail,
          advisory: false,
        }
      }
      return {
        label: 'Google 账号不符合资格或可能已被停用',
        action:
          '若以实际对话确认不可用，请核对订阅/年龄限制或更换账号；若上游原因为 TOS_VIOLATION，请在 Google 侧申诉。资格查询不一定反映停用状态，请以实际对话测试为准。',
        validationUrl: null,
        appealUrl,
        detail,
        advisory: false,
      }
    default: {
      const validationUrl = safeGoogleValidationUrl(account?.validation_url)
      return validationUrl
        ? {
            label: 'Google 返回了账号核验链接（不代表当前账号不可用）',
            action:
              '若对话提示需要身份核验，请在对应 Google 账号浏览器打开链接，完成核验后重试。',
            validationUrl,
            appealUrl: null,
            detail: null,
            advisory: true,
          }
        : null
    }
  }
}

const PENDING_TONE: StatusTone = { key: 'pending', cls: 'none', text: '待验证' }

const UNSCHEDULABLE_REASON_LABELS: Readonly<Record<string, string>> = {
  upstream_502: '上游 502 异常 · 已暂停调度',
  proxy_502: '代理 502 异常 · 已暂停调度',
  reauth_required: 'OAuth 凭证失效 · 需重新授权',
  verification_required: '需验证',
  account_verification_required: '需验证',
  location_unsupported: '地区不受支持 · 请更换代理节点',
  ineligible: '账号资格受限',
  account_suspended: '已封禁 · 账号已停用',
  account_tos_disabled: '已封禁 · 违反服务条款',
  permanent_ban: '已永久封禁',
  quota_exhausted_paused: '配额耗尽 · 已暂停调度',
  tos_violation: '已封禁 · 违反服务条款',
  suspended: '已封禁 · 账号已停用',
  env_not_ready: '宿主环境未就绪 · 已暂停调度',
  quota_restricted: '配额受限 · 已暂停调度',
  client_unsupported: '客户端版本不受支持 · 已暂停调度',
  error: '账号检查失败 · 已暂停调度',
  partial: '账号信息不完整 · 已暂停调度',
  onboarding_in_progress: '接入验证中（暂不可调度）',
  onboarding_failed: '接入验证未通过（不可调度）',
}

const BANNED_UNSCHEDULABLE_REASONS = new Set([
  'account_tos_disabled',
  'tos_violation',
  'account_suspended',
  'suspended',
  'permanent_ban',
])

const TOS_BANNED_TEXT_RE =
  /terms of service|service has been disabled in this account|违反服务条款|因违反服务条款已停用/i

const TOS_BANNED_FULL_COPY =
  'Google 因违反服务条款已停用该账号的 Antigravity 服务（403 TOS_VIOLATION），请通过申诉链接提交复核或更换其他健康账号 (gemini_account_ineligible)'

function accountCheckSupersededByInference(
  account?: AccountCheckMeta | null,
  lastInference?: Pick<LastInference, 'state' | 'finished_at'> | null
): boolean {
  if (lastInference?.state !== 'completed' || !lastInference.finished_at) {
    return false
  }
  const checked = account?.checked_at ? Date.parse(account.checked_at) : NaN
  const finished = Date.parse(lastInference.finished_at)
  return (
    Number.isFinite(checked) && Number.isFinite(finished) && finished >= checked
  )
}

/**
 * SSOT for Google account status badges (`需验证` / `已封禁`) displayed across
 * the VM table, heatmap matrix, rack blade, and expanded detail views.
 */
export function geminiGoogleAccountBadge(
  environment?: Pick<
    Account,
    | 'google_account_status'
    | 'status'
    | 'unschedulable'
    | 'unschedulable_reason'
    | 'validation_url'
    | 'appeal_url'
    | 'disabled_reason'
    | 'account'
    | 'last_inference'
  > | null
): GoogleAccountBadge | null {
  if (!environment) return null
  const reason = String(
    environment.unschedulable?.reason || environment.unschedulable_reason || ''
  )
    .trim()
    .toLowerCase()
  const statusKind = String(
    environment.google_account_status || environment.status || ''
  )
    .trim()
    .toLowerCase()
  const superseded = accountCheckSupersededByInference(
    environment.account,
    environment.last_inference
  )
  const acctEligibility = superseded ? null : environment.account?.eligibility
  const acctUpstreamReason = String(
    environment.account?.upstream_reason ||
      environment.unschedulable?.upstream_reason ||
      ''
  )
    .trim()
    .toUpperCase()
  const acctErrMsg = String(
    environment.account?.error_message ||
      environment.unschedulable?.detail ||
      environment.disabled_reason ||
      ''
  ).trim()

  const isVerify =
    statusKind === 'verification_required' ||
    reason === 'verification_required' ||
    reason === 'account_verification_required' ||
    acctEligibility === 'verification_required'

  if (isVerify) {
    const url = safeGoogleValidationUrl(
      environment.validation_url ??
        environment.unschedulable?.validation_url ??
        environment.account?.validation_url ??
        environment.last_inference?.validation_url
    )
    return {
      kind: 'verification_required',
      label: '需验证',
      url,
      urlLabel: url ? '去验证' : null,
      title:
        'Google 要求完成账号身份验证（403 VALIDATION_REQUIRED），当前不可调用',
    }
  }

  const isTosOrSuspendedFromAccount =
    acctEligibility === 'ineligible' &&
    (acctUpstreamReason === 'TOS_VIOLATION' ||
      acctUpstreamReason === 'ACCOUNT_SUSPENDED' ||
      environment.account?.error_code === 'gemini_account_suspended' ||
      TOS_BANNED_TEXT_RE.test(acctErrMsg))

  const isBanned =
    statusKind === 'banned' ||
    BANNED_UNSCHEDULABLE_REASONS.has(reason) ||
    environment.unschedulable?.permanent === true ||
    isTosOrSuspendedFromAccount

  if (isBanned) {
    const url = safeGoogleAppealUrl(
      environment.appeal_url ??
        environment.unschedulable?.appeal_url ??
        environment.account?.appeal_url ??
        environment.last_inference?.appeal_url ??
        environment.unschedulable?.validation_url ??
        environment.account?.validation_url
    )
    const isTos =
      reason === 'account_tos_disabled' ||
      reason === 'tos_violation' ||
      acctUpstreamReason === 'TOS_VIOLATION' ||
      TOS_BANNED_TEXT_RE.test(acctErrMsg)
    return {
      kind: 'banned',
      label: '已封禁',
      url,
      urlLabel: url ? '申诉' : null,
      title: isTos
        ? TOS_BANNED_FULL_COPY
        : environment.disabled_reason ||
          'Google 已停用或封禁该账号的 Antigravity 服务（403），当前不可调用',
    }
  }

  return null
}

export function geminiUnschedulableLabel(
  reason?: string | null,
  detail?: string | null
): string {
  if (
    reason &&
    Object.prototype.hasOwnProperty.call(UNSCHEDULABLE_REASON_LABELS, reason)
  ) {
    return UNSCHEDULABLE_REASON_LABELS[reason]
  }
  if (detail && detail.trim()) return detail.trim()
  return '不可调度'
}

export function geminiAccountErrorText(
  account?: AccountCheckMeta | null
): string | null {
  if (!account) return null
  if (account.error_message && account.error_message.trim()) {
    const statusSuffix =
      typeof account.http_status === 'number' && account.http_status > 0
        ? ` (HTTP ${account.http_status})`
        : ''
    return `${account.error_message.trim()}${
      account.error_message.includes(String(account.http_status ?? ''))
        ? ''
        : statusSuffix
    }`
  }
  if (account.error_code) {
    return geminiInferenceErrorLabel(account.error_code)
  }
  if (account.state === 'reauth_required') return '需要重新完成 Google 授权'
  if (account.state === 'error') return '定时状态检查失败，请检查代理或刷新账号'
  return null
}

const RETRYABLE_INFRA_INFERENCE_ERRORS = new Set([
  'gemini_proxy_error',
  'gemini_proxy_unavailable',
  'gemini_upstream_unavailable',
  'gemini_inference_timeout',
  'gemini_operation_busy',
  'gemini_host_unavailable',
  'gemini_host_timeout',
  'gemini_native_worker_unavailable',
  'gemini_native_bridge_timeout',
  'gemini_inference_start_failed',
])

function candidateBlocker(
  environment: Account,
  hostBlocker?: string | null
): string | null {
  if (environment.auth_state !== 'authorized') return null
  if (environment.unschedulable?.reason) {
    return geminiUnschedulableLabel(
      environment.unschedulable.reason,
      environment.unschedulable.detail
    )
  }
  if (environment.onboarding && environment.onboarding.status !== 'completed') {
    return environment.onboarding.status === 'failed'
      ? UNSCHEDULABLE_REASON_LABELS.onboarding_failed
      : UNSCHEDULABLE_REASON_LABELS.onboarding_in_progress
  }
  const googleBadge = geminiGoogleAccountBadge(environment)
  if (googleBadge) {
    return googleBadge.label
  }
  if (environment.auth_method === 'oauth' && environment.oauth_imported) {
    return '需完成官方 Google 授权'
  }
  if (environment.proxy_ready === false) return '绑定代理不可用'
  if (hostBlocker) return hostBlocker
  if (
    environment.auth_method === 'oauth' &&
    environment.crag_license &&
    environment.crag_license.valid === false
  ) {
    const code = environment.crag_license.code
    return code &&
      Object.prototype.hasOwnProperty.call(INFERENCE_ERROR_LABELS, code)
      ? INFERENCE_ERROR_LABELS[code]
      : '未绑定 CRAGGemini 订阅授权名额'
  }
  if (environment.models_discovered !== true) return '尚未拉取模型，不能调度'
  if (!environment.models.length) return '未发现可调用模型'
  return null
}

type GeminiGroup = PoolAvailabilityState

/**
 * Gemini 账号二态归类（可用 / 不可用）：
 * 额度耗尽、熔断、冷却均归属「可用」并标注 `restricted: true` 自动沉底；
 * 仅停用、手动关闭、需重新授权、阻断器、未配置归「不可用」。
 */
export function geminiAccountStatus(
  environment: Account,
  hostBlocker?: string | null
) {
  const { auth_state: auth } = environment
  const authorization: StatusTone = {
    key: auth,
    cls:
      auth === 'reauth_required' ? 'bad' : auth === 'disabled' ? 'off' : 'none',
    text: geminiAuthorizationLabel(environment),
  }
  const modelsLabel =
    environment.models_discovered !== true
      ? '尚未拉取模型'
      : environment.models.length
        ? `已发现 ${environment.models.length} 个模型`
        : '未发现可调用模型'
  const blocker = candidateBlocker(environment, hostBlocker)
  const inference = geminiBusinessEvidenceValid(environment)
    ? ({ key: 'completed', cls: 'ok', text: '最近业务请求完成' } as StatusTone)
    : inferenceTone(environment)
  let availability: PoolAvailabilityState
  let restricted = false
  let restrictReason: string | null = null
  let tone = authorization
  const activeRestriction =
    environment.restriction &&
    (!environment.restriction.until ||
      environment.restriction.until > Date.now())
      ? environment.restriction
      : null
  const activeCircuit =
    environment.circuit && environment.circuit.state !== 'closed'
      ? environment.circuit
      : null
  const quotaExhausted = environment.quota_status?.state === 'exhausted'

  const googleBadge = geminiGoogleAccountBadge(environment)
  const onboardingGated = Boolean(
    environment.onboarding && environment.onboarding.status !== 'completed'
  )

  // A persisted ban / verification block / onboarding gate wins over 调度关: see geminiSlot.
  if (
    environment.schedulable === false &&
    !(
      auth === 'authorized' &&
      (environment.unschedulable?.reason || googleBadge || onboardingGated)
    )
  ) {
    availability = 'unavailable'
    tone = { key: 'off', cls: 'off', text: '调度关' }
  } else {
    switch (auth) {
      case 'disabled':
        availability = 'unavailable'
        break
      case 'reauth_required':
        availability = 'unavailable'
        break
      case 'authorizing':
        availability = 'unavailable'
        tone = PENDING_TONE
        break
      case 'authorized':
        if (blocker) {
          availability = 'unavailable'
          tone = { key: 'unschedulable', cls: 'bad', text: blocker }
        } else if (quotaExhausted) {
          availability = 'available'
          restricted = true
          restrictReason = '额度耗尽，等待恢复'
          tone = {
            key: 'quota_exhausted',
            cls: 'caution',
            text: restrictReason,
          }
        } else if (activeCircuit) {
          availability = 'available'
          restricted = true
          restrictReason =
            activeCircuit.state === 'open' ? '熔断中' : '熔断探测'
          tone =
            activeCircuit.state === 'open'
              ? { key: 'circuit', cls: 'bad', text: restrictReason }
              : { key: 'circuit', cls: 'caution', text: restrictReason }
        } else if (activeRestriction) {
          availability = 'available'
          restricted = true
          restrictReason = activeRestriction.text || '冷却中'
          tone = {
            key: 'cool',
            cls: 'caution',
            text: restrictReason,
          }
        } else if (inference.key === 'completed') {
          availability = 'available'
          tone = { key: 'pool', cls: 'ok', text: '可用' }
        } else if (
          inference.key === 'failed' &&
          !RETRYABLE_INFRA_INFERENCE_ERRORS.has(
            environment.last_inference?.error_code ?? ''
          )
        ) {
          availability = 'available'
          tone = inference
        } else if (inference.key === 'running') {
          availability = 'available'
          tone = inference
        } else if (
          (environment.quota_status?.state === 'available' ||
            environment.quota_status?.state === 'partial' ||
            environment.quota_status?.state === 'unprobeable') &&
          environment.quota_status?.snapshot_state === 'fresh'
        ) {
          availability = 'available'
          tone = { key: 'pool', cls: 'ok', text: '可用' }
        } else {
          availability = 'available'
          tone = PENDING_TONE
        }
        break
      default:
        availability = 'unavailable'
    }
  }

  // Honor authoritative Rust SSOT fields when backend projects them.
  if (
    environment.availability_state === 'available' ||
    environment.availability_state === 'unavailable'
  ) {
    availability = environment.availability_state
  }
  if (availability === 'unavailable') {
    restricted = false
    restrictReason = null
  } else if (
    environment.restricted === true ||
    (environment.restrict_reasons?.length ?? 0) > 0
  ) {
    restricted = true
    if (!restrictReason) {
      restrictReason =
        activeRestriction?.text ||
        (environment.restrict_reasons?.includes('quota_gate_reached')
          ? '额度触线'
          : environment.restrict_reasons?.includes('rate_limited_429')
            ? '429 限流'
            : environment.restrict_reasons?.includes('concurrency_full')
              ? '同时请求数已满'
              : environment.restrict_reasons?.includes('kernel_busy')
                ? '内核会话槽已满'
                : environment.restrict_reasons?.includes('rpm_full')
                  ? '每分钟请求数已满'
                  : environment.restrict_reasons?.includes('sessions_full')
                    ? '对话窗口满'
                    : environment.restrict_reasons?.includes('seats_full')
                      ? '环境名额已满'
                      : '受限')
    }
    if (tone.cls === 'ok' || tone.cls === 'none') {
      tone = { key: 'cool', cls: 'caution', text: restrictReason }
    }
  }
  const group: GeminiGroup = availability
  return {
    authorization,
    modelsLabel,
    accountCheck: environment.account?.checked_at
      ? `账号检查：${environment.account.state === 'ok' ? '正常' : environment.account.state === 'partial' ? '部分信息' : environment.account.state === 'reauth_required' ? '需重新授权' : '失败'} · ${environment.account.checked_at}`
      : '尚无账号检查记录',
    blocker,
    inference,
    lastInference: environment.last_inference,
    availability,
    restricted,
    restrictReason,
    group,
    tone,
  }
}
