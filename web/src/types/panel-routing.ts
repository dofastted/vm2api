import type { MainPoolStrategy } from '@/types/panel-pools'
import type { RuntimeType } from '@/types/panel-vm'

export type PoolStrategy = MainPoolStrategy

/** `routing.compatibility.persona_preset`。PUT 严格匹配，不做别名归一化。 */
export type PersonaPreset = 'official' | 'official_full' | 'zero' | 'custom'

/** `routing.compatibility.craggemini_usage_passthrough_presets`。缺省关闭。 */
export type CragGeminiUsageMaskPresets = Partial<
  Record<'official_full' | 'zero', boolean>
>

/** `routing.compatibility.overlay_preset`。`off` 没有模板体。 */
export type OverlayPreset = 'off' | 'official' | 'minimal' | 'custom'

/**
 * `routing.inference.session_idle_ttl_seconds`。
 * kernel 原生 sticky 槽空闲秒数，不是流空闲，也不是池账号绑定 TTL。
 */
export const SESSION_IDLE_TTL_SECONDS_MIN = 1
export const SESSION_IDLE_TTL_SECONDS_MAX = 86400
export const SESSION_IDLE_TTL_SECONDS_DEFAULT = 600

/**
 * `routing.inference.mode_b_builder_profile` 与 `mode_b_max_builders`。
 * CRAG 6.0.3+ Mode B 匿名 Builder 自适应并发策略与最大并发上限（null 表示跟随策略自动调整）。
 */
export const MODE_B_BUILDER_PROFILES = [
  'auto',
  'eco',
  'balanced',
  'performance',
] as const
export type ModeBBuilderProfile = (typeof MODE_B_BUILDER_PROFILES)[number]
export const DEFAULT_MODE_B_BUILDER_PROFILE: ModeBBuilderProfile = 'auto'
export const MODE_B_MAX_BUILDERS_MIN = 1
export const MODE_B_MAX_BUILDERS_MAX = 20

/**
 * `routing.compatibility.tool_result_prune_cache_mib`。
 * 控制面进程内「工具调用历史」原文缓存上限档位（MiB），默认 32。
 */
export const TOOL_RESULT_PRUNE_CACHE_MIB_OPTIONS = [16, 32, 64, 128] as const
export type ToolResultPruneCacheMib =
  (typeof TOOL_RESULT_PRUNE_CACHE_MIB_OPTIONS)[number]
export const TOOL_RESULT_PRUNE_CACHE_MIB_DEFAULT: ToolResultPruneCacheMib = 32

/**
 * `routing.compatibility.count_tokens_mode`。
 * 固定为 `local`：纯本地 CJK 感知与结构化开销估算，不发起上游请求、不选号、不绑定 sticky、不计费；
 * 兼容读取历史 `calibrated` / `passthrough` 等旧值并在保存时归一化为 `local`。
 */
export const COUNT_TOKENS_MODES = ['local'] as const
export type CountTokensMode = (typeof COUNT_TOKENS_MODES)[number]
export const DEFAULT_COUNT_TOKENS_MODE: CountTokensMode = 'local'

/**
 * persona / overlay 模板的一个 system 块。
 * `id` / `note` / `drop_if_empty` / `hide` 是 meta，渲染时被剥离；
 * 只有 `type` / `text` / `cache_control` 会到达 Anthropic。
 */
export type PersonaBlock = {
  id?: string
  note?: string
  /** persona 只能是 'text'（或缺省）；overlay 必须是 'wrapper' 或 'body'。 */
  type?: 'text' | 'wrapper' | 'body'
  text: string
  /** 任一块为 true → 对调用方遮罩这部分 usage。 */
  hide?: boolean
  /** 渲染后 text.trim() 为空则整块丢弃。 */
  drop_if_empty?: boolean
  cache_control?: { type?: string; ttl?: string; [key: string]: unknown }
  [key: string]: unknown
}
export type BackupDbEngine = 'postgres' | 'sqlite'

export type BackupIncludes = {
  db?: boolean
  engine?: BackupDbEngine
  format?: string
  vms?: number
  config?: number
}

export type BackupItem = {
  id: string
  created_at?: string
  kind?: string
  status?: string
  file_name?: string | null
  size?: number
  size_bytes?: number | null
  file_exists?: boolean
  includes?: BackupIncludes | null
  error?: string | null
  note?: string | null
}

export type BackupScheduleConfig = {
  enabled: boolean
  interval_hours: number
  retention: number
}

export type BackupConfigPayload = {
  ok?: boolean
  config?: BackupScheduleConfig
  next_auto_at?: string | null
}
/** `GET/PUT /api/panel/distill`。协议入口蒸馏拦截规则。 */
export type DistillRules = {
  enabled: boolean
  skip_official: boolean
  skip_zero: boolean
  error: {
    status: number
    type: string
    code: string
    message: string
  }
  structure: {
    min_max_tokens: number
    require_no_tools: boolean
    require_single_turn: boolean
    /** 结构收割用的赛题正则。空字符串表示不做这项。 */
    contest_pattern: string
  }
  /** 官方客户端和 0注入也拦。面板删掉即停，不会被代码补回。 */
  hard_needles: string[]
  needles: string[]
  /** Extra regexes. Built-in distillation / CoT patterns live on the hard rules. */
  patterns: string[]
  fingerprints: string[]
}

/** `GET/PUT /api/panel/refusal-guards`。上游 AUP 指纹缓存，独立于蒸馏拦截。 */
export type RefusalGuardItem = {
  fingerprint: string
  model: string
  first_seen_at: string
  last_seen_at: string
  hit_count: number
  source_request_id: string | null
  error_message: string | null
  preview: string | null
}

export type RefusalDeviceBlock = {
  device_id: string
  first_seen_at: string
  last_seen_at: string
  hit_count: number
  source_request_id: string | null
  fingerprint: string | null
  reason: string | null
  subject_kind: 'device' | 'session'
  identity_value: string
  session_id: string | null
  violations: number
  expires_at: string | null
}

export type SessionBlockCopyScenarioId =
  | 'third_party_client'
  | 'flagged_session'
  | 'api_error_refusal'
  | 'reasoning_extraction'
  | 'unable_to_respond'
  | 'upstream_400'
  | 'gemini_upstream_unsupported'
  | 'jev_session'

export type SessionBlockCopyPresetId =
  'commercial_warn' | 'gentle' | 'concise' | 'support' | 'bilingual'

export type SessionBlockCopyPreset = {
  id: SessionBlockCopyPresetId
  label: string
  description: string
  messages: Record<SessionBlockCopyScenarioId, string>
}

export type SessionBlockCopyScenario = {
  id: SessionBlockCopyScenarioId
  label: string
}

export type HardRulesPolicy = {
  distill_enabled?: boolean
  nsfw_enabled?: boolean
  malicious_enabled?: boolean
  rpm_enabled?: boolean
  concurrency_enabled?: boolean
  duplicate_enabled?: boolean
  max_rpm?: number
  max_concurrency?: number
  duplicate_window_sec?: number
  duplicate_max_repeats?: number
  [key: string]: unknown
}

export type RiskAuditPolicy = {
  ban_steps: number[]
  session_block_minutes?: number
  blocked_tools: { name: string; message: string }[]
  block_system_prompt_rewrite: boolean
  upstream_policy_phrases: string[]
  downgrade_pool: string
  downgrade_endpoint: string
  downgrade_model: string
  route_margin: number
  model_margin: number
  commercial_400_notice_enabled?: boolean
  commercial_400_preset?: SessionBlockCopyPresetId
  hard_rules_enabled?: boolean
  hard_rules?: HardRulesPolicy
  auto_backfill_enabled?: boolean
}

export type RiskDynamicRuleCategory =
  'distill' | 'nsfw' | 'malicious' | (string & {})

export type RiskDynamicRuleSourceKind =
  'cluster_3a' | 'jev_3b' | 'manual' | (string & {})

export type RiskDynamicRuleStatus =
  'active' | 'shadow' | 'circuit_broken' | 'disabled'

export type RiskDynamicRule = {
  rule_id: string
  category: RiskDynamicRuleCategory
  source_kind: RiskDynamicRuleSourceKind
  status: RiskDynamicRuleStatus
  phrases: string[]
  confidence: number
  distinct_principals: number
  source_request_id: string | null
  upstream_error_preview: string | null
  sample_preview: string | null
  hit_count: number
  shadow_hit_count: number
  created_at: string
  updated_at: string
  promoted_at: string | null
  expires_at: string | null
}

export type AggregatedRiskStage =
  | 'tier1_refusal'
  | 'tier2_hard'
  | 'tier2_auto'
  | 'tier3_jev'
  | 'upstream_400_refusal'
  | 'upstream_400_exempt'

export type AggregatedRiskSource =
  | 'all'
  | 'upstream_400_refusal'
  | 'upstream_400_other'
  | 'tier1'
  | 'tier2'
  | 'tier3'

export type AggregatedDeviceBanState = {
  active: boolean
  subject_key: string | null
  violations: number
  tier_label: string | null
  expires_at: string | null
  reason: string | null
}

export type AggregatedSessionBanState = {
  active: boolean
  expires_at: string | null
  reason: string | null
}

export type AggregatedRiskCluster = {
  cluster_id: string
  stage: AggregatedRiskStage
  category: string
  category_label: string
  hit_count: number
  first_seen_at: string
  last_seen_at: string
  sample_request_id: string | null
  ban_reason: string | null
  content_preview: string | null
  upstream_error_message: string | null
  device_id: string | null
  device_ban: AggregatedDeviceBanState | null
  session_id: string | null
  session_ban: AggregatedSessionBanState | null
  auto_rule_id: string | null
  auto_rule_status: RiskDynamicRuleStatus | (string & {}) | null
  model: string | null
  user_label: string | null
}

export type AggregatedRiskLogsResponse = {
  ok?: boolean
  since: string
  total_events: number
  truncated: boolean
  clusters: AggregatedRiskCluster[]
}

export type DynamicRuleMutationRequest =
  | {
      op: 'set_status'
      rule_id: string
      status: 'active' | 'shadow' | 'disabled'
    }
  | { op: 'delete'; rule_id: string }
  | { op: 'clear'; confirm: true }
  | {
      op: 'create'
      category: 'distill' | 'nsfw' | 'malicious'
      phrases: string[]
      status?: 'active' | 'shadow'
    }

export type ManualDeviceBlockRequest = {
  device_id: string
  duration_minutes?: number | null
  reason?: string
}

export type ManualSessionBlockRequest = {
  session_id: string
  duration_minutes?: number | null
  reason?: string
}

export type RefusalSessionBlock = {
  session_id: string
  first_seen_at: string
  last_seen_at: string
  hit_count: number
  source_request_id: string | null
  account_id: string | null
  model: string | null
  preview: string | null
  reason: string | null
}

export type RefusalGuardConfig = {
  enabled: boolean
  similarity_enabled: boolean
  /** 80、85、90 或 95。 */
  similarity: number
  device_block_enabled: boolean
  risk_audit: RiskAuditPolicy
  /** 独立于 enabled：上游拒答过的会话永久停止转发。 */
  session_block_enabled: boolean
  /** Google/Gemini 上游 429 止损与临时会话封禁，默认 false（不拦截）。 */
  gemini_429_block_enabled?: boolean
  session_block_copy_presets?: SessionBlockCopyPreset[]
  session_block_copy_scenarios?: SessionBlockCopyScenario[]
  count: number
  items: RefusalGuardItem[]
  device_count: number
  devices: RefusalDeviceBlock[]
  session_count: number
  sessions: RefusalSessionBlock[]
  dynamic_rules_count?: number
  dynamic_rules?: RiskDynamicRule[]
}

export type PolicyQuestion = {
  id: string
  label: string
  summary: string
  instructions: string
  enabled: boolean
  builtin?: boolean
}

export type PolicyRule = {
  category: string
  source: string
  enabled: boolean
}

/** 账号范围里的一个可选项：`3` 是当前槽位数，`none` 表示「没有该字段」。 */
export type JevScopeOption = {
  id: string
  label: string
  count: number
}

/** 面板用来算「当前范围命中几个槽位」的槽位清单（`GET /api/panel/jev-intercept`）。 */
export type JevScopeAccount = {
  id: string
  account_id?: string | null
  email: string | null
  name: string | null
  platform: string | null
  plan_type: string | null
  account_tier?: string | null
  /** `claude:max` / `google:ultra` / `gpt:plus`. The chip id. */
  scope_key?: string
  schedulable: boolean
}

export type JevScopeInventory = {
  account_platform_plan_options?: JevScopeOption[]
  accounts_total: number
  accounts: JevScopeAccount[]
}

export type JevEndpointKey = {
  number: number
  masked_key: string
  key_fingerprint: string
  retired: boolean
  paused_reason?: 'auth' | 'rate_limited' | 'overloaded' | null
  seconds_left?: number | null
  status?: string
  last_http_status?: number | null
}

export type JevEndpoint = {
  base_url: string
  keys: JevEndpointKey[]
}

export interface JevPrescreenConfig {
  enabled: boolean
  base_url: string
  api_key?: string
  api_key_set?: boolean
  clear_api_key?: boolean
  model: string
  system_prompt: string
  timeout_ms: number
}

/** `GET/PUT /api/panel/jev-intercept`。决策模型与硬正则。密钥只回 api_key_set。 */
export type JevInterceptConfig = {
  enabled: boolean
  hard_regex_enabled: boolean
  /** 没设账号范围时，OpenAI / Codex 账号是否过拦截关卡，默认 false。 */
  openai_platform_enabled: boolean
  /** 没设账号范围时，Google / Gemini 账号是否过拦截关卡，默认 true。 */
  google_platform_enabled?: boolean
  /** 账号范围。空 = 默认检查 Anthropic 和 Google 账号（以平台开关为准）。平台+套餐与指定账号取并集。 */
  account_platform_plans: string[]
  account_types: string[]
  account_plan_types: string[]
  account_ids: string[]
  /** Single server-authenticated API Key record exempt from hard regex, distill, and JEV. */
  bypass_api_key_id?: string
  account_scope?: JevScopeInventory
  provider: 'jev' | 'laya' | 'modernbert'
  providers?: {
    id: string
    label: string
    default_model: string
    default_base_url?: string
  }[]
  defaults?: {
    safety_instruction: string
    question_ids: string[]
    safety_threshold: number
    block_if_below: boolean
    fail_open: boolean
    dedup_sec: number
    typesafe_long_context?: boolean
    max_state_chars: number
    expand_base64: boolean
    strip_reminders: boolean
    openai_platform_enabled: boolean
    google_platform_enabled?: boolean
    timeout_ms: number
    prescreen?: {
      enabled: boolean
      base_url: string
      model: string
      system_prompt: string
      timeout_ms: number
    }
  }
  base_url: string
  model: string
  timeout_ms: number
  api_key_set: boolean
  api_key_count: number
  endpoints?: JevEndpoint[]
  safety_instruction: string
  question_ids: string[]
  question_bank?: PolicyQuestion[]
  builtin_questions?: PolicyQuestion[]
  safety_threshold: number
  block_if_below: boolean
  fail_open: boolean
  dedup_sec: number
  typesafe_long_context?: boolean
  max_state_chars: number
  expand_base64: boolean
  strip_reminders: boolean
  categories: string[]
  builtin_rules?: PolicyRule[]
  rules?: PolicyRule[]
  rules_customized?: boolean
  patterns: string[]
  prescreen?: JevPrescreenConfig
}

export type NotifyQuotaScope = 'all' | 'hard_only'
export type NotifyPoolQuotaMode = 'exhausted' | 'ratio' | 'min_available'

export type NotifyEvents = {
  pool_empty: boolean
  pool_low: boolean
  pool_recovered: boolean
  digest: boolean
  revoked: boolean
  invalid: boolean
  account_down: boolean
  account_up: boolean
  account_quota_5h: boolean
  account_quota_7d: boolean
  account_quota_5h_recovered: boolean
  account_quota_7d_recovered: boolean
  pool_quota_5h: boolean
  pool_quota_7d: boolean
  pool_quota_5h_recovered: boolean
  pool_quota_7d_recovered: boolean
  vm_down: boolean
  jev_paused: boolean
  jev_resumed: boolean
  jev_http_400_burst: boolean
  anthropic_400_burst?: boolean
  account_upstream_error_burst?: boolean
  platform_error_spike?: boolean
  server_resource_high?: boolean
  subscription_expiring?: boolean
  api_key_expiring?: boolean
  crag_license_expiring?: boolean
}

export type NotifyQuietHoursConfig = {
  enabled: boolean
  start: string
  end: string
  allow_p0: boolean
}

export type NotifyAntiNoiseConfig = {
  debounce_sec: number
  aggregate_window_sec: number
  escalation_multiplier: number
  skip_healthy_digest: boolean
  quiet_hours: NotifyQuietHoursConfig
}

export type NotifyThresholdsConfig = {
  anthropic_400_window_min: number
  anthropic_400_threshold: number
  account_error_window_min?: number
  account_error_threshold?: number
  platform_error_rate_pct: number
  platform_error_min_req: number
  cpu_pct: number
  mem_pct: number
  disk_pct: number
  subscription_expiry_warn_days?: number
  api_key_expiry_warn_days?: number
  crag_license_expiry_warn_days?: number
}

export type NotifyReportSchedule = {
  enabled: boolean
  cron: string
  skip_if_unchanged: boolean
}

export type NotifyReportsConfig = {
  daily: NotifyReportSchedule
  weekly: NotifyReportSchedule
  monthly: NotifyReportSchedule
}

export type NotifyTelegramConfig = {
  enabled: boolean
  /** GET 永远为空；保存后只通过 bot_token_set 表示已配置，禁止回显。 */
  bot_token: string
  bot_token_set?: boolean
  chat_id: string
  thread_id?: string
  parse_mode?: 'HTML' | 'TEXT'
  proxy_url?: string
  proxy_url_set?: boolean
  proxy_url_has_auth?: boolean
  clear_proxy_url?: boolean
  disable_notification_low?: boolean
}

export type NotifyWecomConfig = {
  enabled: boolean
  /** 企业微信群机器人 webhook 地址或 key；GET 永远为空，仅以 webhook_set 表示已配置。 */
  webhook: string
  webhook_set?: boolean
  mention_all: boolean
}

export type NotifyFeishuConfig = {
  enabled: boolean
  webhook: string
  webhook_set?: boolean
  secret: string
  secret_set?: boolean
  clear_secret?: boolean
}

export type NotifyDingtalkConfig = {
  enabled: boolean
  webhook: string
  webhook_set?: boolean
  secret: string
  secret_set?: boolean
  clear_secret?: boolean
  mention_all: boolean
}

export type NotifyEmailConfig = {
  enabled: boolean
  host: string
  port: number
  secure: boolean
  user: string
  /** GET 永远为空；保存后只通过 pass_set 表示已配置，禁止回显。 */
  pass: string
  pass_set?: boolean
  from: string
  to: string[]
}

/** `GET /routing -> notify` 与 `GET /notify -> config` 的脱敏通知配置。 */
export type NotifyConfig = {
  enabled: boolean
  timezone?: string
  interval_sec: number
  cooldown_sec: number
  digest_sec: number
  min_available: number
  quota_scope?: NotifyQuotaScope
  pool_quota_mode?: NotifyPoolQuotaMode
  pool_quota_ratio_pct?: number
  pool_quota_min_available?: number
  run_on_start: boolean
  console_url: string
  anti_noise?: NotifyAntiNoiseConfig
  thresholds?: NotifyThresholdsConfig
  reports?: NotifyReportsConfig
  events: NotifyEvents
  telegram: NotifyTelegramConfig
  wecom: NotifyWecomConfig
  feishu: NotifyFeishuConfig
  dingtalk: NotifyDingtalkConfig
  email?: NotifyEmailConfig
}

export type NotifyEfficiencyKpi = {
  total_evaluated: number
  sent: number
  failed: number
  suppressed: number
  suppressed_debounce: number
  suppressed_dedup: number
  suppressed_cooldown: number
  suppressed_quiet_hours: number
  merged: number
  skipped_healthy: number
  noise_reduced: number
  noise_reduction_rate: number
  delivery_success_rate: number
  effective_signal_rate: number
  debounce_suppression_rate: number
  active_incidents: number
}

export type NotifyIncidentItem = {
  fingerprint: string
  event_type: string
  severity: string
  platform: string
  state: string
  first_seen_at: string
  last_seen_at: string
  last_sent_at: string | null
  last_sent_value: number | null
  sent_count: number
  resolved_at: string | null
  meta?: { title?: string } | null
}

export type NotifyEfficiencyPayload = {
  range: '24h' | '7d' | '30d'
  window_start?: string
  window_end?: string
  kpi: NotifyEfficiencyKpi | null
  series: {
    bucket: string
    label: string
    sent: number
    suppressed: number
    merged: number
    skipped_healthy: number
    failed: number
  }[]
  by_decision: { decision: string; count: number; pct: number }[]
  by_event_type: {
    event_type: string
    sent: number
    suppressed: number
    merged: number
    failed: number
    total: number
  }[]
  by_platform: {
    platform: string
    sent: number
    suppressed: number
    failed: number
    total: number
  }[]
  active_incidents: NotifyIncidentItem[]
}

export type NotifyDeliveryItem = {
  id: string
  created_at: string
  category: string
  event_type: string
  severity: string
  platform: string
  fingerprint: string
  decision: string
  channel: string
  merged_count: number
  reason: string | null
  title: string | null
  payload_preview: string | null
  latency_ms: number | null
  error_message: string | null
}

export type NotifyDeliveriesPayload = {
  items: NotifyDeliveryItem[]
  next_cursor: string | null
  has_more: boolean
}

export type NotifyPreviewType =
  'daily' | 'weekly' | 'monthly' | 'incident' | 'recovery'

export type NotifyPreviewPayload = {
  type: NotifyPreviewType
  title: string
  html: string
  text: string
  parse_mode: 'HTML' | 'TEXT'
  char_count: number
  max_chars: number
  chunks: number
}

export type NotifyPlatformAccountStats = {
  total: number
  with_token: number
  valid: number
  limited: number
  invalid: number
  today_revoked: number
  recoverable: number
  no_token: number
  available?: number
  restricted?: number
  unavailable?: number
}

export type NotifyOperationalSnapshot = Record<string, unknown> & {
  platforms?: {
    anthropic?: NotifyPlatformAccountStats
    openai?: NotifyPlatformAccountStats
    google?: NotifyPlatformAccountStats
  }
  periods?: {
    daily?: {
      cost_total?: number
      cost_by_platform?: Record<string, number>
      requests_total?: number
      errors_total?: number
      errors_by_platform?: Record<string, number>
      sla_pct?: number | null
      anthropic_400?: {
        upstream_total?: number
        risk_audit?: number
        downstream_total?: number
      }
    }
  }
  rpm?: {
    total?: number
    by_platform?: Record<string, number>
  }
  anthropic_400_recent?: {
    upstream_total?: number
    risk_audit?: number
    downstream_total?: number
  }
  servers?: {
    count?: number
    offline_count?: number
    nodes?: {
      id: string
      name: string
      local?: boolean
      online?: boolean
      stale?: boolean
      cpu_pct: number
      mem_pct: number
      disk_pct: number
      disks?: {
        mount: string
        total?: number | null
        used?: number | null
        pct: number
      }[]
    }[]
  }
  issue_accounts?: {
    platform: string
    plan?: string | null
    email?: string | null
    status?: string
    revoked?: boolean
    invalid?: boolean
    issue_at?: string | null
  }[]
  pools_summary?: {
    name: string
    count: number
    accounts: {
      platform: string
      plan?: string | null
      email?: string | null
      state?: string
    }[]
  }[]
}

export type NotifyStatus = {
  config: NotifyConfig
  snapshot?: NotifyOperationalSnapshot | null
  last_events?: { type?: string; title?: string }[]
  last_error?: string | null
  last_run_at?: string | null
  summary_24h?: NotifyEfficiencyKpi | null
  active_incidents?: number
  next_reports?: {
    daily?: string | null
    weekly?: string | null
    monthly?: string | null
  }
  channels?: {
    email?: boolean
    telegram?: boolean
    wecom?: boolean
    feishu?: boolean
    dingtalk?: boolean
    any?: boolean
  }
}

export type BackupsPayload = {
  engine?: BackupDbEngine
  items?: BackupItem[]
}

/** `routing.vm`：槽位默认形态与机器规格。创建时覆盖 memory/vcpus/disk_gb 后固化到槽。 */
export type VmRoutingSmbios = {
  manufacturer: string
  product: string
  version: string
  family: string
}

export type VmDefaultPlatform = 'anthropic' | 'openai'
export type VmDefaultDataplane = 'wrap' | 'crag'
/** 槽位模拟的计算机系统；`auto` 按槽位 3-OS 抽签落到三者之一。 */
export type ComputerOsOption = 'macos' | 'linux' | 'windows' | 'auto'

export type VmRoutingConfig = {
  default_platform: VmDefaultPlatform
  default_dataplane: VmDefaultDataplane
  default_runtime: RuntimeType
  default_computer_os?: ComputerOsOption
  default_kernel: string
  default_region: string
  default_locale: string
  memory: string
  vcpus: number
  disk_gb: number
  cpu_model: string
  smbios: VmRoutingSmbios
  mac_oui: string
  allow_tcg: boolean
}

/** `routing.websocket`：全局推理 WebSocket 总闸，不影响终端/集群 WS。 */
export type RoutingWebsocketConfig = {
  enabled: boolean
}

/** `routing.codex.upstream_transport`。任一 WS 闸关闭时实际强制 HTTP。 */
export type CodexUpstreamTransport = 'prefer_websocket' | 'http'

/** `routing.codex.client_features`：安装 UUID / client_metadata，默认关。 */
export type CodexClientFeatures = {
  enabled: boolean
}

/** `routing.codex.analytics`：官方 analytics-events，默认关。 */
export type CodexAnalyticsConfig = {
  enabled: boolean
}

/** `routing.codex.pool`：OpenAI 主池调度策略（null / 缺省回退全局 `routing.pool.strategy`）。 */
export type CodexRoutingPoolConfig = {
  strategy?: PoolStrategy | null
}

/** `routing.gemini.pool`：Gemini 账号池调度策略（null / 缺省回退全局 `routing.pool.strategy`）、并发、超时与 `agy /usage` 额度轮询配置。 */
export type GeminiRoutingPoolConfig = {
  strategy?: PoolStrategy | 'round_robin' | null
  accounts_per_daemon?: number
  daemon_fault_isolation?: boolean
  max_concurrency_per_account?: number
  max_sessions_per_account?: number
  min_warm_slots?: number
  session_idle_ttl_secs?: number
  max_queue?: number
  queue_timeout_ms?: number
  timeout_ms?: number
  first_byte_timeout_ms?: number
  idle_timeout_ms?: number
  circuit_failure_threshold?: number
  circuit_open_ms?: number
  eligibility_probe_interval_secs?: number
  account_check_interval_secs?: number
  /** `agy -p /usage` 自动轮询间隔（秒），默认 60；0 表示关闭；非 0 范围 15..3600。 */
  usage_probe_interval_secs?: number
  /** `agy -p /usage` 并发探测上限，默认 2（1..8）。 */
  usage_probe_concurrency?: number
  /** 单账号 `agy -p /usage` 超时（毫秒），默认 20000（5000..60000）。 */
  usage_probe_timeout_ms?: number
  /** 指定轮询的 Gemini 账号 ID 列表；空数组表示默认轮询全部已授权 OAuth 账号。 */
  usage_probe_account_ids?: string[]
}

/** `routing.failover`：全池共享的容灾与单请求账号总数上限（Web SSOT）。 */
export type RoutingFailoverConfig = {
  /** 单次请求最多尝试的不同账号总数（含首号，1..16，权威上限）。 */
  max_accounts_per_request?: number
  /** 切号次数上限（不含首号，受 `max_accounts_per_request - 1` 封顶）。 */
  max_account_switches?: number
  max_same_account_retries?: number
  same_account_retry_delay_ms?: number
  same_account_retry_max_hop_ms?: number
  max_total_attempts?: number
  total_retry_deadline_ms?: number
  oauth_401_cooldown_ms?: number
  signature_repair?: boolean
  delivery_mode?: 'realtime' | 'verified'
  stream_idle_timeout_ms?: number
  eager_tool_streaming?: boolean
}

/** `routing.gemini`：Gemini 路由与账号池配置。 */
export type GeminiRoutingConfig = {
  enabled?: boolean
  official_passthrough?: boolean
  default_google_search?: boolean
  attach_native_side_requests: boolean
  intercept_side_requests?: boolean
  side_request_block_list?: string[]
  protocols?: Record<string, boolean>
  pool?: GeminiRoutingPoolConfig
  sticky?: {
    enabled?: boolean
    ttl_seconds?: number
  }
  failover?: {
    max_accounts_per_request?: number
    max_account_switches?: number
    quota_cooldown_ms?: number
    unschedulable_on_502?: boolean
  }
  shm?: {
    require_shm?: boolean
    request_mb?: number
    response_mb?: number
  }
}
