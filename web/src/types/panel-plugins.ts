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
}

export type ProbeQuestion = {
  name: string
  prompt: string
  answer: string
}

export type OpenAiDegradedConfig = {
  interval_sec: number
  model: string
  degraded_threshold: number
  max_busy_retries: number
  auto_switch_proxy: boolean
  passive_detect_enabled: boolean
  restrict_on_degraded: boolean
  test_question_on_normal?: boolean
  custom_question?: ProbeQuestion | null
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

export type PluginSummary = {
  id: string
  name: string
  description: string
  version: string
  category: string
  builtin: boolean
  enabled: boolean
  running: boolean
  config: OpenAiDegradedConfig
  default_config: OpenAiDegradedConfig
  last_run_at: string | null
  last_run_summary: PluginLastRunSummary | null
  updated_at: string | null
  /** 下一轮定时检测的时间；定时探针停用时为 null。 */
  next_scheduled_run_at?: string | null
  /** 下一轮定时检测会探测的槽位数（降级、受限、未探测且运行中）。 */
  scheduled_target_count?: number
  stats: PluginStats
}

export type PluginListResponse = {
  plugins: PluginSummary[]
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
  last_probe_result: 'normal' | 'degraded' | 'error' | null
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

export type PluginDetail = PluginSummary & {
  slots: PluginSlotState[]
  runs: PluginRunRecord[]
}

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
