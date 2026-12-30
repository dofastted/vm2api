import type {
  AggregatedDeviceBanState,
  AggregatedRiskCluster,
  AggregatedRiskSource,
  AggregatedRiskStage,
  AggregatedSessionBanState,
  JevEndpointKey,
  JevProviderId,
  JevScopeAccount,
  RefusalGuardConfig,
  RiskDynamicRuleStatus,
} from '@/types/panel-routing'
import type { UsageLogRow } from '@/types/panel-usage-logs'
import type { StatusTone } from '@/types/status'
import { fmtCountdown } from '@/lib/format'

export type PreflightRule = 'distill' | 'hard-regex' | 'refusal'
type StageId = PreflightRule | 'jev'
export type RiskView = 'logs' | 'bans' | 'policy'
export type PolicySection =
  'tier1' | 'tier2' | 'tier3' | 'copy' | 'distill' | 'hard-regex' | 'refusal'

const POLICY_SECTIONS = new Set<PolicySection>([
  'tier1',
  'tier2',
  'tier3',
  'copy',
  'distill',
  'hard-regex',
  'refusal',
])

export const PREFLIGHT_RULES = [
  {
    id: 'distill',
    name: '蒸馏',
    does: '识别收割模板、结构特征和题目指纹，命中不出站。',
  },
  {
    id: 'hard-regex',
    name: '硬正则',
    does: '按类别和自定义正则拦截。系统提示词改写可在前置策略单独开关。',
  },
  {
    id: 'refusal',
    name: '拒答与封禁',
    does: '配置拒答指纹、设备和会话封禁、禁用工具与上游拒答短语。',
  },
] as const

export function isPreflightRule(value: unknown): value is PreflightRule {
  return PREFLIGHT_RULES.some((rule) => rule.id === value)
}

function isPolicySection(value: unknown): value is PolicySection {
  return (
    typeof value === 'string' && POLICY_SECTIONS.has(value as PolicySection)
  )
}

export function riskSearch(search: Record<string, unknown>): {
  view: RiskView
  section?: PolicySection
} {
  if (search.view === 'bans') return { view: 'bans' }
  if (search.view === 'policy') {
    return isPolicySection(search.section)
      ? { view: 'policy', section: search.section }
      : { view: 'policy' }
  }
  if (isPreflightRule(search.view)) {
    return { view: 'policy', section: search.view }
  }
  if (search.view === 'preflight') {
    return {
      view: 'policy',
      section: isPreflightRule(search.rule) ? search.rule : 'distill',
    }
  }
  if (search.view === 'jev') return { view: 'policy', section: 'tier3' }
  if (search.view === 'copy') return { view: 'policy', section: 'copy' }
  return { view: 'logs' }
}

export const PASS_REASONS: Record<string, { label: string; hint: string }> = {
  'jev-only-key': {
    label: '单 Key 仅豁免 JEV',
    hint: '通过本地风控后，按单 Key 设置跳过语义审核',
  },
  jev: { label: '模型判安全', hint: '决策模型打过分' },
  'jev-downgrade': {
    label: 'JEV 命中降级放行',
    hint: '分组池设为仅降级，命中后改走降级目标继续出站',
  },
  regex: { label: '正则未命中', hint: '决策模型关闭或跳过' },
  'fail-open': { label: '模型故障放行', hint: '打分失败，按失败放行出站' },
  'user-empty': {
    label: '无用户输入豁免',
    hint: '本轮无新增用户文本（如纯工具结果续写），跳过模型打分',
  },
  classifier: {
    label: '内置分类器豁免',
    hint: '自动模式分类器侧请求，跳过内容规则与模型审核',
  },
  trusted: {
    label: '可信分组豁免',
    hint: '分组池配置为可信豁免，跳过前置内容检查与 JEV 审核',
  },
  unchecked: { label: '未检查', hint: '没有任何规则在跑' },
  platform: {
    label: 'OpenAI 平台未接入',
    hint: 'GPT / Codex 请求，「OpenAI 平台」开关关闭',
  },
  scope: {
    label: '账号不在范围',
    hint: '请求落到的账号不在风控范围内，不拦截也不记录',
  },
  'scope-wait': {
    label: '等待账号判定',
    hint: '范围含这个平台或指定了账号，等到槽位确定后再判',
  },
  unknown: {
    label: '未经关卡',
    hint: '鉴权、请求体等错误在关卡前结束，或升级前的旧日志',
  },
}

export const JEV_PROVIDER_LABELS: Record<string, string> = {
  jev: 'Jev (TypeSafe)',
  laya: 'Laya',
  modernbert: 'ModernBERT',
  safe_jev: 'Safe-JEV（测试用）',
}

export const JEV_PROVIDER_OPTIONS: ReadonlyArray<{
  id: JevProviderId
  label: string
  badge?: string
  defaultBaseUrl: string
  defaultModel: string
  hint: string
}> = [
  {
    id: 'jev',
    label: 'Jev (TypeSafe)',
    defaultBaseUrl: 'https://api.typesafe.ai',
    defaultModel: 'jev-latest',
    hint: '官方或兼容 /v1/systemone，常用 jev-latest',
  },
  {
    id: 'laya',
    label: 'Laya',
    defaultBaseUrl: 'http://127.0.0.1:8000',
    defaultModel: '',
    hint: '本地或自建 Laya 服务，模型可留空',
  },
  {
    id: 'modernbert',
    label: 'ModernBERT',
    defaultBaseUrl: 'http://127.0.0.1:8000',
    defaultModel: 'english',
    hint: '本地或自建 ModernBERT，常用 english',
  },
  {
    id: 'safe_jev',
    label: 'Safe-JEV（测试用）',
    badge: '测试用',
    defaultBaseUrl: 'https://jevtest.tersemind.cn',
    defaultModel: 'M84',
    hint: '第三方测试服务，默认 M84（最多 16 题）',
  },
]

export function jevProviderLabel(provider: string | undefined): string {
  if (!provider) return JEV_PROVIDER_LABELS.jev
  return JEV_PROVIDER_LABELS[provider] || provider
}

export function isSafeJevHost(base: string): boolean {
  try {
    const url = new URL(base.trim())
    return (
      (url.protocol === 'https:' || url.protocol === 'http:') &&
      url.hostname.toLowerCase() === 'jevtest.tersemind.cn'
    )
  } catch {
    return false
  }
}

export function defaultBaseUrlForProvider(provider: JevProviderId): string {
  return (
    JEV_PROVIDER_OPTIONS.find((opt) => opt.id === provider)?.defaultBaseUrl ??
    'https://api.typesafe.ai'
  )
}

export function defaultModelForProvider(provider: JevProviderId): string {
  return (
    JEV_PROVIDER_OPTIONS.find((opt) => opt.id === provider)?.defaultModel ?? ''
  )
}

/**
 * Validate that all endpoint URLs and bound key lines match the selected provider.
 * Safe-JEV (`jevtest.tersemind.cn`) and other JEV providers are mutually exclusive.
 */
export function validateJevProviderEndpoints(
  provider: JevProviderId,
  endpoints: ReadonlyArray<{ base_url: string; keys?: ReadonlyArray<string> }>
): string | null {
  let hasSafeJev = false
  let hasOther = false

  const observe = (raw: string) => {
    const text = raw.trim()
    if (!text) return
    if (isSafeJevHost(text)) {
      hasSafeJev = true
    } else {
      hasOther = true
    }
  }

  for (const row of endpoints) {
    observe(row.base_url)
    for (const line of row.keys ?? []) {
      const head = line.trim().split(/\s+/, 1)[0] || ''
      if (/^https?:\/\//i.test(head)) {
        observe(head)
      }
    }
  }

  if (hasSafeJev && hasOther) {
    return '同一组地址不能混用 Safe-JEV 与其他 JEV 服务商，请分开配置'
  }
  if (provider === 'safe_jev' && hasOther) {
    return '已选择 Safe-JEV（测试用），所有地址必须指向 jevtest.tersemind.cn，不能混用其他 JEV 服务商'
  }
  if (provider !== 'safe_jev' && hasSafeJev) {
    return '当前未选择 Safe-JEV，地址中不能包含 jevtest.tersemind.cn；如需使用 Safe-JEV 请先切换判定服务商'
  }
  return null
}

export interface SafeJevConsentInput {
  consent_accepted: boolean
  consent_version: string
  consent_required_version: string
  feedback_enabled: boolean
  feedback_api_key_ids: string[]
}

/** Strict Safe-JEV consent check: requires both opt-in and an explicit matching version. */
export function hasValidSafeJevConsent(
  sj: Pick<
    SafeJevConsentInput,
    'consent_accepted' | 'consent_version' | 'consent_required_version'
  >
): boolean {
  const version = (sj.consent_version || '').trim()
  const required = (sj.consent_required_version || '').trim()
  return Boolean(
    sj.consent_accepted && version && required && version === required
  )
}

/** Build the PUT `safe_jev` payload, always sending an explicit `consent_version`. */
export function buildSafeJevSavePayload(
  sj: SafeJevConsentInput,
  usesSafeJev: boolean
) {
  const accepted = hasValidSafeJevConsent(sj)
  return {
    consent_accepted: accepted,
    consent_version: accepted ? sj.consent_required_version : '',
    feedback_enabled: usesSafeJev && accepted && sj.feedback_enabled,
    feedback_api_key_ids: sj.feedback_api_key_ids,
  }
}

export const JEV_KEY_STATUS: Record<string, StatusTone> = {
  normal: { key: 'ok', cls: 'ok', text: '正常' },
  unrequested: { key: 'none', cls: 'none', text: '未请求' },
  paused: { key: 'bad', cls: 'bad', text: '已暂停（需人工）' },
  cooling: { key: 'warn', cls: 'warn', text: '冷却中' },
  auth_error: { key: 'bad', cls: 'bad', text: '鉴权失败' },
  insufficient_balance: { key: 'bad', cls: 'bad', text: '余额不足' },
  rate_limited: { key: 'warn', cls: 'warn', text: '限流' },
  request_error: { key: 'caution', cls: 'caution', text: '异常' },
  unsupported: { key: 'caution', cls: 'caution', text: '无余额接口' },
}

const UNKNOWN_KEY_STATUS: StatusTone = {
  key: 'caution',
  cls: 'caution',
  text: '未知状态',
}

export function jevKeyStatusTone(
  status: string | undefined,
  row?: Pick<JevEndpointKey, 'seconds_left'>
): StatusTone {
  if (status === 'cooling' && row?.seconds_left != null) {
    return {
      key: 'warn',
      cls: 'warn',
      text: `冷却中 · 剩余 ${row.seconds_left} 秒`,
    }
  }
  return JEV_KEY_STATUS[status || ''] || UNKNOWN_KEY_STATUS
}

/** 风控的账号范围。一对是 `claude:max` / `google:all` 这种平台+套餐。 */
export type AccountScope = {
  account_platform_plans: string[]
  account_ids: string[]
  /** 两个平台开关只在没设账号范围时生效。 */
  openai_platform_enabled?: boolean
  google_platform_enabled?: boolean
}

export function scopeConfigured(scope: AccountScope) {
  return scope.account_platform_plans.length > 0 || scope.account_ids.length > 0
}

/** 没设账号范围时的生效说明。 */
export function defaultScopeCopy(scope: AccountScope) {
  const extra = [
    scope.openai_platform_enabled ? 'OpenAI' : '',
    scope.google_platform_enabled ? 'Google' : '',
  ].filter(Boolean)
  return extra.length
    ? `默认对 Anthropic（Claude）账号生效，另开启 ${extra.join('、')} 平台`
    : '默认仅对 Anthropic（Claude）账号生效'
}

/**
 * 与后端 `jev_account_in_scope` 同一套判断：平台+套餐和指定账号取并集；
 * 全空时只有 Anthropic 账号，加上单独开启的平台。
 */
function accountInScope(scope: AccountScope, account: JevScopeAccount) {
  const key = (account.scope_key || '').trim().toLowerCase()
  const platform = key.split(':')[0]
  if (!scopeConfigured(scope)) {
    if (platform === 'gpt') return scope.openai_platform_enabled === true
    if (platform === 'google') return scope.google_platform_enabled === true
    return platform === 'claude'
  }
  const wanted = scope.account_ids.map((item) => item.trim().toLowerCase())
  const named = [account.id, account.account_id, account.email, account.name]
    .map((item) => (item || '').trim().toLowerCase())
    .filter(Boolean)
  return (
    named.some((item) => wanted.includes(item)) ||
    scope.account_platform_plans.includes(key) ||
    scope.account_platform_plans.includes(`${platform}:all`)
  )
}

export function scopeMatches(scope: AccountScope, accounts: JevScopeAccount[]) {
  return accounts.filter((account) => accountInScope(scope, account))
}

/** `upstream` = passed every gate and the upstream refused it. */
export type FeedKind = StageId | 'upstream'

export function feedKindOf(row: UsageLogRow): FeedKind {
  const state = row.finalState || ''
  const via = row.via || ''
  if (state === 'distill_blocked' || via === 'distill-detect') return 'distill'
  if (via === 'hard-regex') return 'hard-regex'
  if (via === 'jev') return 'jev'
  if (state.startsWith('refusal_') || via === 'refusal-guard') return 'refusal'
  return 'upstream'
}

const REFUSAL_MATCH: Record<string, string> = {
  refusal_guard: '精确指纹',
  refusal_similar: '近似正文',
  refusal_device: '设备或会话封禁',
  refusal_session: '封禁会话',
}

/** The part of the stored block message that says why: `nsfw: 关键词`. */
export function evidenceOf(row: UsageLogRow): string {
  const kind = feedKindOf(row)
  if (kind === 'refusal') return REFUSAL_MATCH[row.finalState || ''] || '拒答'
  const text = String(row.errorMessage || row.blockedReason || '').trim()
  if (kind === 'upstream') return text
  const at = text.search(/[:：]/)
  return at >= 0 ? text.slice(at + 1).trim() : text
}

export function share(part: number, whole: number) {
  if (!whole || !part) return '0%'
  const value = (part / whole) * 100
  if (value < 0.1) return '<0.1%'
  return `${value < 10 ? value.toFixed(1) : Math.round(value)}%`
}

export const AGGREGATED_SOURCE_OPTIONS: ReadonlyArray<{
  id: AggregatedRiskSource
  label: string
}> = [
  { id: 'all', label: '全部' },
  { id: 'upstream_400_refusal', label: '400 拒答/封锁' },
  { id: 'upstream_400_other', label: '400 清洗豁免' },
  { id: 'tier1', label: 'Tier 1 拒答' },
  { id: 'tier2', label: 'Tier 2 硬/自动规则' },
  { id: 'tier3', label: 'Tier 3 JEV' },
]

export const AGGREGATED_STAGE_META: Record<
  AggregatedRiskStage,
  {
    label: string
    badgeCls: string
  }
> = {
  tier1_refusal: {
    label: 'Tier 1 · Refuse Guide',
    badgeCls: 'bg-[var(--status-bad-bg)] text-[var(--status-bad)]',
  },
  tier2_hard: {
    label: 'Tier 2 · 硬规则',
    badgeCls: 'bg-[var(--status-warn-bg)] text-[var(--status-warn)]',
  },
  tier2_auto: {
    label: 'Tier 2 · 自动回填',
    badgeCls: 'bg-select-surface text-select-fg',
  },
  tier3_jev: {
    label: 'Tier 3 · JEV',
    badgeCls: 'bg-[var(--status-caution-bg)] text-[var(--status-caution)]',
  },
  upstream_400_refusal: {
    label: '上游 400 · 拒答封锁',
    badgeCls: 'bg-[var(--status-bad-bg)] text-[var(--status-bad)]',
  },
  upstream_400_exempt: {
    label: '上游 400 · 清洗豁免',
    badgeCls: 'bg-[var(--status-none-bg)] text-[var(--status-none)]',
  },
}

export const QUICK_BAN_TIERS = [
  { minutes: 10, label: '10分钟' },
  { minutes: 30, label: '30分钟' },
  { minutes: 1440, label: '1天' },
  { minutes: 0, label: '永久' },
] as const

export const DYNAMIC_RULE_STATUS_META: Record<
  RiskDynamicRuleStatus,
  {
    label: string
    tone: StatusTone
    badgeCls: string
  }
> = {
  active: {
    label: 'Active',
    tone: { key: 'ok', cls: 'ok', text: 'Active' },
    badgeCls: 'bg-[var(--status-ok-bg)] text-[var(--status-ok)]',
  },
  shadow: {
    label: 'Shadow',
    tone: { key: 'caution', cls: 'caution', text: 'Shadow' },
    badgeCls: 'bg-[var(--status-caution-bg)] text-[var(--status-caution)]',
  },
  circuit_broken: {
    label: 'Circuit Broken',
    tone: { key: 'bad', cls: 'bad', text: 'Circuit Broken' },
    badgeCls: 'bg-[var(--status-bad-bg)] text-[var(--status-bad)]',
  },
  disabled: {
    label: 'Disabled',
    tone: { key: 'off', cls: 'off', text: 'Disabled' },
    badgeCls: 'bg-[var(--status-none-bg)] text-[var(--status-none)]',
  },
}

export const DYNAMIC_RULE_CATEGORY_LABELS: Record<string, string> = {
  distill: '蒸馏',
  nsfw: 'NSFW',
  malicious: '恶意请求',
}

export const DYNAMIC_RULE_SOURCE_LABELS: Record<string, string> = {
  cluster_3a: '3A 跨主体聚类',
  jev_3b: '3B JEV 提炼',
  manual: '人工规则',
}

export function formatDynamicRuleCategory(category: string): string {
  return DYNAMIC_RULE_CATEGORY_LABELS[category] || category || '未知类别'
}

export function formatDynamicRuleSource(sourceKind: string): string {
  return DYNAMIC_RULE_SOURCE_LABELS[sourceKind] || sourceKind || '未知来源'
}

export function matchesAggregatedSource(
  stage: AggregatedRiskStage,
  source: AggregatedRiskSource
): boolean {
  if (source === 'all') return true
  if (source === 'tier1') return stage === 'tier1_refusal'
  if (source === 'tier2')
    return stage === 'tier2_hard' || stage === 'tier2_auto'
  if (source === 'tier3') return stage === 'tier3_jev'
  if (source === 'upstream_400_refusal') return stage === 'upstream_400_refusal'
  if (source === 'upstream_400_other') return stage === 'upstream_400_exempt'
  return true
}

export function filterAggregatedClusters(
  clusters: ReadonlyArray<AggregatedRiskCluster>,
  source: AggregatedRiskSource,
  query: string
): AggregatedRiskCluster[] {
  const needle = query.trim().toLowerCase()
  return clusters.filter((cluster) => {
    if (!matchesAggregatedSource(cluster.stage, source)) return false
    if (!needle) return true
    return [
      cluster.category,
      cluster.category_label,
      cluster.ban_reason,
      cluster.content_preview,
      cluster.upstream_error_message,
      cluster.device_id,
      cluster.session_id,
      cluster.auto_rule_id,
      cluster.model,
      cluster.user_label,
      cluster.sample_request_id,
    ].some((value) =>
      String(value || '')
        .toLowerCase()
        .includes(needle)
    )
  })
}

export type BanStatusBadge = {
  active: boolean
  permanent: boolean
  label: string
  tone: 'none' | 'warn' | 'bad'
}

export function formatBanStatusBadge(
  ban:
    | Pick<AggregatedDeviceBanState, 'active' | 'expires_at'>
    | Pick<AggregatedSessionBanState, 'active' | 'expires_at'>
    | null
    | undefined,
  nowMs = Date.now()
): BanStatusBadge {
  if (!ban || !ban.active) {
    return { active: false, permanent: false, label: '未封禁', tone: 'none' }
  }
  if (!ban.expires_at) {
    return { active: true, permanent: true, label: '永久封禁', tone: 'bad' }
  }
  const expiresMs = Date.parse(ban.expires_at)
  if (!Number.isFinite(expiresMs)) {
    return { active: true, permanent: false, label: '冷却中', tone: 'warn' }
  }
  const leftMs = expiresMs - nowMs
  if (leftMs <= 0) {
    return { active: false, permanent: false, label: '已到期', tone: 'none' }
  }
  return {
    active: true,
    permanent: false,
    label: `封禁中 ${fmtCountdown(leftMs)}`,
    tone: 'warn',
  }
}

export function countActiveBans(
  config: RefusalGuardConfig | undefined,
  nowMs = Date.now()
): number {
  if (!config) return 0
  const activeDevices = (config.devices ?? []).filter(
    (item) => !item.expires_at || Date.parse(item.expires_at) > nowMs
  ).length
  return activeDevices + (config.sessions?.length ?? 0)
}
