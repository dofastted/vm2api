export type OpenAiDegradationStatus = 'unknown' | 'normal' | 'degraded'

export type OpenAiDegradationSignals = {
  source?: string | null
  degraded?: boolean
  model?: string | null
  response_model?: string | null
  model_class?: string | null
  transport?: string | null
  safety_buffering_enabled?: boolean | null
  safety_buffering_faster_model?: string | null
  observed_top_p?: number | null
  request_specified_top_p?: boolean
  reason?: string | null
  detail?: string | null
  html?: string | null
  svg_truncated?: boolean | null
  manual_verdict?: 'normal' | 'degraded' | 'clear' | null
  has_svg?: boolean | null
  sample?: string | null
  char_count?: number | null
  duration_ms?: number | null
  normal_score?: number | null
  dumbed_score?: number | null
  hits?: Array<{
    word: string
    side: 'normal' | 'dumbed'
    count: number
  }> | null
  inherited_from?: string | null
  top_model?: string | null
  top_model_name?: string | null
  top_display_name?: string | null
  display_name?: string | null
  target_model?: string | null
  valid?: number | null
  top_model_family?: string | null
  top_probability?: number | null
  target_rank?: number | null
  target_probability?: number | null
  valid_samples?: number | null
  candidates?: number | null
  bank?: string | null
  method?: string | null
  code?: string | null
  confidence?: number | null
  reported_model?: string | null
  prediction?: string | null
  synced_openai_degraded?: boolean | null
}

export type DubiasFingerprintConfig = {
  interval_sec: number
  model: string
  min_confidence: number
  concurrency: number
  sync_manual_suspect: boolean
}

export type PelicanBicycleConfig = {
  interval_sec: number
  model: string
  reasoning_effort: string
  prompt: string
  keywords_dumbed: string[]
  keywords_normal: string[]
  sample_paragraphs: number
  sample_max_chars: number
  timeout_ms: number
  concurrency: number
}

export type ProbeQuestion = {
  name: string
  prompt: string
  answer: string
}

export type ProbeAudioKind = 'minimal' | 'digits' | 'custom'

/** The uploaded clip without its audio. */
export type CustomProbeAudio = {
  filename: string
  bytes: number
  duration_ms: number
  answer: string
  prompt: string
  updated_at: string
}

export type OpenAiDegradedConfig = {
  interval_sec: number
  model: string
  degraded_threshold: number
  max_busy_retries: number
  auto_switch_proxy: boolean
  passive_detect_enabled: boolean
  scheduled_probe_enabled?: boolean
  restrict_on_degraded: boolean
  restrict_images_on_degraded?: boolean
  recovery_warmup_concurrency?: number
  recovery_warmup_hours?: number
  test_question_on_normal?: boolean
  custom_question?: ProbeQuestion | null
  /** Unset on rows saved before the choice existed, which means `digits`. */
  probe_audio?: ProbeAudioKind
  timeout_ms: number
  concurrency: number
}

export type PluginStats = {
  total_slots: number
  running_slots: number
  normal: number
  degraded: number
  unknown: number
  with_error: number
  restricted?: number
}

export type PluginLastRunSummary = {
  probes?: Array<{ vm_id: string; source: string | null; detail: string }>
  method?: string
  model?: string
  total?: number
  normal?: number
  degraded?: number
  error?: number
  switched_count?: number
  switched?: Array<{
    vm_id?: string
    from?: string
    to?: string
    to_host?: string
    detail?: string
  }>
}

/** A built-in plugin as the list shows it; each plugin has its own config and stats shape. */
export type PluginSummary<
  Config = OpenAiDegradedConfig,
  Stats = PluginStats,
> = {
  id: string
  name: string
  description: string
  version: string
  category: string
  builtin: boolean
  enabled: boolean
  running: boolean
  config: Config
  default_config: Config
  last_run_at: string | null
  last_run_summary: PluginLastRunSummary | null
  updated_at: string | null
  /** 下一轮定时检测的时间；定时探针停用时为 null。 */
  next_scheduled_run_at?: string | null
  /** 下一轮定时检测会探测的槽位数（降级、受限、未探测且运行中）。 */
  scheduled_target_count?: number
  stats: Stats
}

export type ClaudeTranslationMode = 'zh-en' | 'en-zh' | 'zh-zh' | 's2t' | 't2s'

/** Chinese vocabulary the provider aims at; `default` leaves the prompt untouched. */
export type ClaudeTranslationStyle = 'default' | 'mainland' | 'sg_my'

/** Counters since the gateway process started. */
export type ClaudeTranslationStats = {
  /** Current turns rewritten. */
  translated: number
  /** Reply blocks translated back (the bilingual transcript's response side). */
  replies?: number
  /** Reply blocks passed through untranslated (failure, timeout or budget exhausted). */
  reply_fallbacks?: number
  /** Requests whose history carried verifiable segments and was projected. */
  projected?: number
  /** Token/cost counters of the reply side. */
  reply_input_tokens?: number
  reply_output_tokens?: number
  reply_cost?: number
  /** Translation failed and the original text was sent on. */
  degraded: number
  /** Translation failed and the request was rejected (`on_failure: 'reject'`). */
  failed: number
  retries: number
  no_input: number
  tool_result: number
  english: number
  unchanged: number
  /** Blocks of earlier requests sent again in their translation. */
  recalled: number
  input_tokens: number
  output_tokens: number
  /** Estimate from `input_price` / `output_price`; `0` while they are unset. */
  cost: number
  /** Failures by code. */
  errors: Record<string, number>
  average_ms: number
  p95_ms: number
}

export type ClaudeTranslationRules = Record<
  string,
  ClaudeTranslationMode | 'off'
>

export type ClaudeTranslationConfig = {
  enabled: boolean
  /**
   * `zh-en` and `en-zh` call DeepSeek; `zh-zh` calls it only with a regional `zh_style`;
   * `s2t` and `t2s` are converted locally.
   */
  mode: ClaudeTranslationMode
  /** Wording of translations into Chinese; a no-op in every other direction. */
  zh_style: ClaudeTranslationStyle
  /** Extra wording guidance sent with every provider request (empty = none). */
  custom_prompt: string
  /** `forward`: send the original text when the translation fails; `reject`: fail the request. */
  on_failure: 'forward' | 'reject'
  model: string
  /** Root of a custom translation endpoint (empty = the built-in DeepSeek one). */
  api_base: string
  /** Wire protocol of the endpoint: `openai` (`/chat/completions`) or `anthropic` (`/v1/messages`). */
  protocol: 'openai' | 'anthropic'
  /** What selects the direction: `mode` for everything, or one kind of rule. */
  rule_scope: 'global' | 'api_key' | 'account'
  /** Without a rule of its own a request takes `mode`, or is not translated. */
  rule_fallback: 'global' | 'off'
  /** By internal key ID, never by credential. */
  api_key_rules: ClaudeTranslationRules
  /** By slot ID: one slot holds one Claude account. */
  account_rules: ClaudeTranslationRules
  timeout_ms: number
  adaptive_prompt: boolean
  split_prompt: boolean
  /** Also translate Claude's replies back (the bilingual transcript's response side). */
  translate_replies: boolean
  /** 仅正常结束且无工具调用时合译整轮正文。 */
  final_only: boolean
  /** With a script-only mode, first translate the English reply into Simplified Chinese. */
  english_fallback: boolean
  prompt_window_ms: number
  reply_reserve_ms: number
  max_retries: number
  input_price: number
  output_price: number
  has_key: boolean
  key_source: 'environment' | 'database' | 'none'
  /** A saved key the gateway can no longer decrypt (its database secret changed or is gone). */
  key_locked?: boolean
  /** A key can be saved only while the database secret is configured. */
  can_store?: boolean
}

export type ClaudeTranslationPlugin = PluginSummary<
  ClaudeTranslationConfig,
  ClaudeTranslationStats
>

export type AnyPluginSummary =
  PluginSummary<OpenAiDegradedConfig, PluginStats> | ClaudeTranslationPlugin

export function isClaudeTranslation(
  plugin: AnyPluginSummary | null | undefined
): plugin is ClaudeTranslationPlugin {
  return plugin?.id === 'claude-translation'
}

export type PluginListResponse = {
  plugins: AnyPluginSummary[]
}

export type PluginSwitchRecord = {
  at: string
  from: string
  to: string
  to_host?: string
  to_label?: string | null
}

export type PluginSlotState = {
  vm_id: string
  vm_name: string
  email: string | null
  vm_status: string
  schedulable: boolean
  proxy_id: string | null
  proxy_host: string | null
  proxy_port: number | null
  proxy_label: string | null
  schedule_level: number | null
  plan_type: string | null
  status: OpenAiDegradationStatus
  consecutive_degraded: number
  last_probe_at: string | null
  last_probe_result: 'normal' | 'degraded' | 'inconclusive' | 'error' | null
  last_probe_detail: string | null
  last_error: string | null
  last_error_at: string | null
  last_model: string | null
  last_action: string | null
  detection_source?:
    'passive' | 'audio_probe' | 'manual_recover' | string | null
  last_signals?: OpenAiDegradationSignals | null
  restricted?: boolean
  restricted_at?: string | null
  restricted_reason?: string | null
  tried_proxies: string[]
  switches: PluginSwitchRecord[]
  updated_at: string | null
  /** 下一轮定时检测是否会探测该槽位；normal 槽位只在手动测试时探测。 */
  scheduled_eligible?: boolean
  next_scheduled_probe_at?: string | null
  degraded_threshold?: number
  /** 受限期间生图专属密钥仍可调用该槽位。 */
  image_key_available?: boolean
  warmup_max_concurrency?: number | null
  warmup_until?: string | null
  warmup_until_ms?: number | null
  suspected_recovered?: boolean | null
  automatic_rest?: boolean | null
}

export type PluginRunRecord = {
  id: string
  plugin_id: string
  trigger_kind: 'scheduled' | 'manual' | 'single' | string
  vm_id: string | null
  started_at: string
  finished_at: string
  total: number
  normal_count: number
  degraded_count: number
  error_count: number
  switched_count: number
  summary: PluginLastRunSummary
}

export type PluginDetail<
  Config = OpenAiDegradedConfig,
  Stats = PluginStats,
> = PluginSummary<Config, Stats> & {
  custom_audio?: CustomProbeAudio | null
  slots: PluginSlotState[]
  runs: PluginRunRecord[]
}

/** What `GET /api/panel/plugins/:id` returns: `claude-translation` has no slots and no runs. */
export type PluginDetailResponse = PluginDetail | ClaudeTranslationPlugin

export type PluginRunSlotResult = {
  vm_id: string
  vm_name: string
  email: string | null
  result: 'normal' | 'degraded' | 'error'
  status: OpenAiDegradationStatus
  detail: string
  consecutive_degraded: number
  threshold: number
  action: string
  last_error: string | null
}

export type PluginRunResponse = {
  plugin_id: string
  run: PluginRunRecord
  results: PluginRunSlotResult[]
}

export type DubiasRunResponse = {
  plugin_id: string
  started?: boolean
  async?: boolean
  total?: number
  concurrency?: number
  run?: PluginRunRecord
  results: PluginRunSlotResult[]
}
