import type {
  ComputerCapabilities,
  CreateOptionDatabase,
  CreateOptionSpec,
} from '@/types/panel-computer-specs'
import type { SupplierTag } from '@/features/afo/types'
import type { GeminiEnvironment } from '@/features/import/gemini-environments'
import type {
  MainPoolKind,
  MainPoolLiveSummary,
  PoolAvailabilityState,
  PoolBriefRef,
} from './panel-pools'
import type { WindowEstimate } from './panel-pricing'

export type CredentialHealthMode = 'off' | 'shadow' | 'enforce'

export type HealthScope =
  | { kind: 'account' }
  | { kind: 'model'; id: string }
  | { kind: 'quota_group'; id: string }

export type HealthStrikeProgress = {
  count: number
  threshold: number
  window_ms: number
}

export type HealthEvidenceItem = {
  source: string
  code: string
  observed_at_ms: number
}

export type HealthRecovery =
  | 'manual'
  | {
      kind: 'auto' | 'probe' | 'user_action' | 'manual' | (string & {})
      until_ms?: number | null
      next_probe_at?: number | null
      at_ms?: number | null
      action?: string | null
    }

export type HealthFinding = {
  axis: 'credential' | 'capacity' | 'path' | 'operator'
  code: string
  severity: 'temporary' | 'action_required' | 'terminal'
  scope: HealthScope
  since: number
  recovery?: HealthRecovery | null
  evidence?: HealthEvidenceItem[]
  http_status?: number
  message?: string
  action_url?: string
  strikes?: HealthStrikeProgress
}

export type HealthUserActionKind =
  | 'reauth'
  | 'verify_account'
  | 'change_location'
  | 'change_client'
  | 'check_eligibility'
  | 'new_credential'

export type HealthCredentialAxis =
  | { kind: 'unknown' | 'valid' | 'revoked' | 'banned' }
  | { kind: 'suspected_ban'; until_ms: number; confirm_deadline_ms: number }
  | { kind: 'needs_user_action'; action: HealthUserActionKind | (string & {}) }

export type HealthCapacityEntry =
  | { kind: 'ok'; scope?: HealthScope; until_ms?: number }
  | {
      kind: 'rate_limited' | 'quota_exhausted'
      scope: HealthScope
      until_ms: number
    }
  | { kind: 'overloaded'; scope?: HealthScope; until_ms: number }

export type HealthPathAxis =
  | { kind: 'ok' }
  | {
      kind: 'fault'
      fault:
        | 'kernel_busy'
        | 'host_admission'
        | 'proxy_egress'
        | 'timeout'
        | 'transport'
        | 'breaker_open'
        | (string & {})
    }

export type HealthVerdict = {
  credential: HealthCredentialAxis
  quarantined?: boolean
  capacity: HealthCapacityEntry[]
  path: HealthPathAxis
  operator_pause?: { since: number; until_ms: number } | null
  schedulability:
    | { kind: 'eligible' }
    | { kind: 'blocked' }
    | { kind: 'restricted'; scopes: HealthScope[] }
  findings: HealthFinding[]
}

export type LiveModelCooldown = {
  model_scope: string
  reason: string
  cooldown_until_ms: number
  cooldown_left_ms: number
}

/**
 * 出站认证头方案。gateway 规范化后只有这两个值。
 *
 * 未显式设置时 `Vm.auth_scheme` 为 `null`，表示「跟随 credential_mode 默认」
 * （`apikey` → `x_api_key`，其余 → `authorization_bearer`），不是异常态。
 */
export type AuthScheme = 'x_api_key' | 'authorization_bearer'

/**
 * `POST /vms/:id/oauth/generate-auth-url` 的 `flavor`（**下划线**风格）。
 *
 * 与 `credential_mode`（连字符）和 `/vms/import` 的 `type` 是三套互不通用的词汇表，
 * 不可互相赋值。
 */
export type OauthFlavor = 'cai' | 'claude_code' | 'setup_token'

/** SIWC 账号的非敏感信息，后端不返回任何 token。 */
export type VmSiwc = {
  enabled?: boolean
  client_id?: string
  subject?: string
  email?: string | null
  scopes?: string[]
  /** access token 到期时间（毫秒），约 1 小时，不代表授权失效。 */
  expires_at?: number | null
  refreshed_at?: string | null
  earliest_refresh_at?: number | null
  /** `reauth_required`：授权已失效；`unavailable`：上次没刷新成，凭证还在。 */
  refresh_error?: 'reauth_required' | 'unavailable' | null
}

/** 代理出口节点的地理位置。`checked_at` 有值而 `ip` 为空即检测失败，见 `error`。 */
export type ProxyGeo = {
  ip?: string | null
  country?: string | null
  country_code?: string | null
  region?: string | null
  city?: string | null
  isp?: string | null
  /** IANA 时区，绑定后槽位默认跟随它。 */
  timezone?: string | null
  checked_at?: string | null
  error?: string | null
}

/**
 * 经代理到 `api.anthropic.com:443` 的 TLS 握手检测结果。纯信息：不参与代理健康判定，
 * 不改 `status` / `latency_ms` / `last_error`。`mode: 'direct'` 是控制面本机直连，没有经过代理。
 */
export type ProxyAnthropicProbe = {
  ok: boolean
  /** 连代理开始到 TLS 握手完成的总耗时；失败为 null。 */
  latency_ms: number | null
  /** 失败时的稳定错误码，见 `proxy-anthropic.ts` 的 `ANTHROPIC_PROBE_CODES`。 */
  code: string | null
  error: string | null
  mode: 'proxy' | 'direct'
  /** ISO 时间。 */
  checked_at: string
}

export type VmProxySnap = {
  id?: string
  host?: string
  port?: number | string
  /** 代理名称，运维手写（如对应哪台机器）；未填为 null。 */
  label?: string | null
  status?: string
  enabled?: boolean
  blocked_reason?: 'ipv6_disabled' | null
  address_family?: 4 | 6 | null
  latency_ms?: number
  /** `latency_ms` 是谁测的：机器所在节点，还是控制面。 */
  latency_scope?: 'node' | 'control' | null
  last_error?: string
  last_probe_at?: string
  /** 是否配了账密。账密本身永不出现在列表响应里，见 api-contract.md。 */
  has_auth?: boolean
  consecutive_failures?: number
  bound_vm_ids?: string[]
  bound_vm_id?: string
  bound_count?: number
  bind_limit?: number
  created_at?: string
  kind?: 'local' | 'socks5' | string
  scheme?: string
  /** 透明 TCP 把唯一 DNS 应答改写成 SOCKS 主机名。默认关。 */
  domain_forward?: boolean
  /** 让 SVCB(64)/HTTPS(65) 返回空答案，屏蔽 HTTP/3 与加密 SNI 探测。按条生效，默认关。 */
  dns_disable_svcb_https?: boolean
  /** 出口地理位置（IPv4）；从未检测过为 null。 */
  geo?: ProxyGeo | null
  /** 公网 IPv6 出口地理位置；从未检测过为 null。 */
  geo_v6?: ProxyGeo | null
  /** Anthropic 连通检测结果。null / 缺省 = 本进程内未检测，或代理被编辑后结果已失效。 */
  anthropic?: ProxyAnthropicProbe | null
  /** 本地代理所在节点：池行是它那台 VPS（控制面为 null），槽位视图是槽所在节点。 */
  node_id?: string | null
  /**
   * 节点显示名。Admin 本地代理槽位视图：控制面为 null，节点为标签。
   * 字段出现即允许展示节点名；租户响应省略该字段。
   */
  node_name?: string | null
}

export type InferenceEngine = 'auto' | 'go' | 'rust'

export type VmCodexCredits = {
  has_credits?: boolean
  unlimited?: boolean
  balance?: string | number | null
  fetched_at?: string | number | null
}

/** Built-in `openai-degraded` plugin state for an OpenAI/Codex slot (`plugin_slot_states`). */
export type OpenAiDegradationState = {
  status: 'unknown' | 'normal' | 'degraded'
  consecutive_degraded: number
  last_probe_at?: string | null
  last_probe_result?: 'normal' | 'degraded' | 'error' | null
  last_probe_detail?: string | null
  last_error?: string | null
  last_error_at?: string | null
  last_model?: string | null
  last_action?: string | null
  detection_source?:
    'passive' | 'audio_probe' | 'manual_recover' | string | null
  last_signals?: Record<string, unknown> | null
  restricted?: boolean
  restricted_at?: string | null
  restricted_reason?: string | null
  /** 下一轮定时检测是否会探测该槽位（normal 槽位仅手动测试）。 */
  scheduled_eligible?: boolean
  next_scheduled_probe_at?: string | null
  /** 连续降智信号达到该次数后判为降级，按配置限制调度。 */
  degraded_threshold?: number
  /** 受限期间生图专属密钥仍可调用该槽位。 */
  image_key_available?: boolean
  warmup_max_concurrency?: number | null
  warmup_until?: string | null
  warmup_until_ms?: number | null
  manual_hold?: boolean | null
}

export type CragLicenseStatus = {
  status:
    | 'unlicensed'
    | 'valid'
    | 'expired'
    | 'not_yet_valid'
    | 'invalid'
    | 'unconfigured'
  valid: boolean
  vm_id: string
  /** offline: CRAGU1 universal code. online: device-bound CRAGL1. */
  kind?: 'offline' | 'online'
  /** kernel: all slots; device: one VM; host: one subscription seat. */
  scope?: 'kernel' | 'device' | 'host'
  seat?: number
  license_id?: string
  term?: '1m' | '3m' | '6m' | '1y'
  /** Signed UTC epoch seconds, not browser-local timestamps. */
  issued_at?: number
  not_before?: number
  expires_at?: number
  code?: string
  message?: string
}

export type CragLicenseResponse = {
  license: CragLicenseStatus
  machine_code: string
  payload_key_id?: string
  /** The host grant is not confirmed inside this KVM guest yet (retried every 15 s). Says
   * nothing about the host-side license above. */
  guest_sync?: { state: 'unverified' | 'failed' | 'blocked'; code: string }
}

export type VmTelemetryState = {
  enabled: boolean
  state:
    | 'disabled'
    | 'idle'
    | 'waiting_credentials'
    | 'waiting_egress'
    | 'uploading'
    | 'error'
    | 'unsupported'
  pending_events: number
  last_upload_at: string | null
  last_error: string | null
}

export type CragTelemetryRuntimeStatus = {
  enabled: boolean
  opted_out: boolean
  upload_confirmed: boolean
  last_upload_at: string | null
  last_attempt_at: string | null
  last_error: string | null
  audit_write_error: string | null
  pending_events: number
  sent_events_total: number
  failed_batches_total: number
}

export type CragTelemetryState = {
  state: 'launch_policy'
  enabled: boolean | null
  opted_out?: boolean
  error: string | null
  upload_confirmed: boolean
  upload_supported?: boolean
  last_upload_at?: string | null
  last_attempt_at?: string | null
  last_error?: string | null
  audit_write_error?: string | null
  pending_events?: number | null
  sent_events_total?: number | null
  failed_batches_total?: number | null
  upload_interval_seconds?: number | null
}

export type VmKernelHealth = {
  reachable?: boolean
  process_up?: boolean
  status?: string | number | null
  version?: string | null
  worker_version?: string | null
  engine?: string | null
  provider?: string | null
  /** ABI 2 多账号共享守护 (`shared`) 或 ABI 1 单槽进程 (`per-slot`). */
  mode?: 'shared' | 'per-slot' | string | null
  abi?: 1 | 2 | number | null
  /** ABI 2 账号登錄表状态 (`empty` | `reconciling` | `ready`). */
  registry_state?: 'empty' | 'reconciling' | 'ready' | string | null
  ready_slots?: number | null
  cli_pid?: number | null
  error_code?: string | null
  proxy_ok?: boolean | null
  accounts?:
    number | { total?: number; ready?: number; failing?: number } | null
  vm_id?: string | null
  vm_telemetry?: boolean
  telemetry_ready?: boolean
  telemetry?: VmTelemetryState | null
  crag_telemetry?: CragTelemetryRuntimeStatus | null
}
export type VmKernelSnapshot = {
  credential_owner?: string | null
  credential_state?: string | null
  proxy_state?: string | null
  telemetry?: VmTelemetryState | CragTelemetryState | null
  process_topology?: {
    rust_pid1?: boolean
  } | null
  configured_engine?: 'go' | 'rust' | null
  resolved_engine?: 'go' | 'rust' | null
  active_engine?: 'go' | 'rust' | null
  rust_health?: VmKernelHealth | null
  codex_health?: VmKernelHealth | null
}

export type VmCircuit = {
  account_id?: string
  state: 'closed' | 'open' | 'half_open'
  failures: number
  threshold: number
  /** 毫秒时间戳；仅 open 时有值 */
  open_until: number | null
  open_ms: number
}

/** 槽位执行形态。Codex 宿主机首选 `host`，旧槽缺省按 `docker` 展示。 */
export type RuntimeType = 'host' | 'docker' | 'kvm'

/** 统一物理机特征档案地理信息（后端脱敏结构，见 `vm2-slot/src/identity/unified.rs`）。 */
export type VmComputerGeo = {
  country?: string | null
  iso3166?: string | null
  region?: string | null
  region_code?: string | null
  city?: string | null
  timezone?: string | null
  locale?: string | null
  source?: string | null
}

/** `GET /vms/:id` 脱敏后的宿主机物理机特征档案（`sanitizeComputerProfileForApi`）。 */
export type VmComputerProfile = {
  schema_version?: number | null
  provider?: 'codex' | 'gemini' | string | null
  platform?: string | null
  fingerprint_rev?: number | null
  created_at?: string | null
  updated_at?: string | null
  egress?: {
    bound_ip?: string | null
    request_ip_address?: string | null
    geo?: VmComputerGeo | null
  } | null
  device?: {
    hostname?: string | null
    mac_address?: string | null
    machine_id?: string | null
    hardware_uuid?: string | null
    hardware_identifier?: string | null
    device_fingerprint?: string | null
    installation_id?: string | null
    source_profile?: string | null
    os_id?: string | null
    os_name?: string | null
    os_version?: string | null
    os_release?: {
      id?: string | null
      version_id?: string | null
    } | null
    machine?: string | null
    term?: string | null
    timezone?: string | null
    locale?: string | null
  } | null
  account?: {
    email?: string | null
    principal_email?: string | null
    chatgpt_account_id?: string | null
  } | null
  telemetry?: {
    enabled?: boolean | null
    mode?: string | null
  } | null
}

/** `GET /cluster/local` 与 `GET /vms/create-options` 的 KVM 探测。 */
export type KvmProbe = {
  ok: boolean
  accel: 'kvm' | 'tcg' | null
  error: string | null
}

/** `GET /api/panel/vms/create-options` 剥壳后的 payload（`api()` 已拆 `data`）。 */
export type VmCreateOptions = {
  vm: unknown
  kvm: KvmProbe
  /** CRAG support for this machine only; cluster nodes use their placement preflight. */
  crag_supported: boolean
  /** 当前用户可选的自定义规格（本人 + 管理员共享）。旧后端缺省。 */
  custom_specs?: CreateOptionSpec[]
  /** 当前用户可选的自有真机库（本人 + 管理员共享）。旧后端缺省。 */
  /** 系统唯一的共享真机数据库（条目统计）；未启用时为 null。 */
  computer_database?: CreateOptionDatabase | null
  /** `kin-computer capabilities` 返回的内置备份库能力与条目计数。 */
  computer_capabilities?: ComputerCapabilities | null
}

export type VmSmbios = {
  manufacturer?: string
  product?: string
  version?: string
  family?: string
  serial?: string
  uuid?: string
}

/** 创建时固化到槽位的机器规格。旧槽可能缺省。 */
export type VmMachine = {
  memory?: string
  /** Optional Docker hard CPU quota. Missing/zero = unlimited; separate from KVM vcpus. */
  docker_cpus?: number
  vcpus?: number
  disk_gb?: number
  cpu_model?: string
  mac?: string
  smbios?: VmSmbios
  disk_serial?: string
}

/** `GET /vms/:id` 的脱敏客户机特征。不含 machine-id / token / 代理账密。 */
export type VmPhysicalDmi = {
  manufacturer?: string | null
  product?: string | null
  version?: string | null
  family?: string | null
  serial?: string | null
  uuid?: string | null
}

export type VmPhysicalFeatures = {
  observed_at?: string | null
  runtime_type?: RuntimeType | string | null
  hostname?: string | null
  os_id?: string | null
  os_pretty?: string | null
  kernel_release?: string | null
  arch?: string | null
  machine_id_present?: boolean
  timezone?: string | null
  locale?: string | null
  cpu_model?: string | null
  cpu_cores?: number | null
  memory_bytes?: number | null
  root_disk?: string | null
  mac?: string | null
  dmi?: VmPhysicalDmi | null
  shell?: string | null
  package_managers?: string | null
  runtimes?: string | null
}

/** 单台 VM 上一个被 client session 占住的槽位。 */
export type SeatOccupant = {
  is_primary?: boolean
  parent_session_id?: string | null
  index: number
  session_id: string
  state: 'active' | 'held' | 'idle' | string
  inflight: number
  held_until?: number | null
  subagents_running?: number
  subagents_queued?: number
  subagents_max?: number | null
}

export type ScheduleState = 'on' | 'off' | 'unschedulable' | 'restricted'

export type QuotaObservation = {
  utilization: number | null
  status: string | null
  reset: string | null
  sampled_at: string | null
  stale: boolean
}

export type ActiveUsageRetentionReason =
  | 'settle_window'
  | 'inflight'
  | 'newer_headers'
  | 'reset_boundary'
  | 'official_leftover_limit'

export type ActiveUsageRetainedWindow = {
  window: '5h' | '7d' | '7d_oi'
  reason: ActiveUsageRetentionReason
  official_utilization: number | null
  retained_utilization: number | null
  official_updated_at: string | null
  header_sampled_at: string | null
  settle_remaining_ms: number
}

export type ActiveUsageQueryResult = {
  vm_id: string
  source: string
  probed_at?: string | null
  five_hour?: {
    utilization?: number | null
    status?: string | null
    resets_at?: string | null
  } | null
  seven_day?: {
    utilization?: number | null
    status?: string | null
    resets_at?: string | null
  } | null
  seven_day_oi?: {
    utilization?: number | null
    status?: string | null
    resets_at?: string | null
  } | null
  reconciled?: boolean
  force_reconcile?: boolean
  reconciled_windows?: Array<'5h' | '7d' | '7d_oi'>
  retained_windows?: ActiveUsageRetainedWindow[]
  can_force_reconcile?: boolean
  settle_remaining_ms?: number
}

export type AutoStopSummary = {
  state: 'pending' | 'completed' | 'cancelled'
  reason: string
  detected_at: string
  due_at: string
  remaining_sec: number | null
  stopped_at: string | null
  cancelled_at: string | null
  attempts: number
  last_error: string | null
}

export type AutoStopCancelResponse = {
  cancelled: boolean
  auto_stop: AutoStopSummary | null
}

export type CredentialLifecycleProvider = 'anthropic' | 'openai' | 'gemini'

export type CredentialLifecycleProviderCounts = {
  total: number
  active: number
  dead: number
  unloaded: number
}

export type CredentialLifecycleOverviewSummary = {
  total_imported: number
  distinct_accounts: number
  by_status: {
    active: number
    swapped: number
    unloaded: number
    revoked: number
    banned: number
    disabled: number
    deleted: number
    migrated: number
  }
  dead_total: number
  by_provider: Record<
    CredentialLifecycleProvider,
    CredentialLifecycleProviderCounts
  >
  totals: {
    requests: number
    success_requests: number
    error_requests: number
    input_tokens: number
    output_tokens: number
    cache_read_tokens: number
    cache_creation_tokens: number
    total_tokens: number
    total_cost: number
    actual_cost: number
    active_ms: number
  }
}

export type CredentialLifecycleSummary = {
  /** 部分累计从本凭证加载后保留的请求日志补算，历史清理部分可能未计入。 */
  usage_source?: 'retained_logs'
  lifecycle_id: string
  credential_key: string
  provider: string
  auth_method?: string | null
  slot_id?: string | null
  display_slot_code?: string | null
  slot_code?: string | null
  email?: string | null
  owner_user_id?: string | null
  load_source?: string | null
  status: string
  last_state?: string | null
  last_reason?: string | null
  last_detail?: string | null
  current_health_reason?: string | null
  current_health_detail?: string | null
  current_availability?: string | null
  loaded_at: string | null
  first_used_at?: string | null
  last_used_at?: string | null
  ended_at?: string | null
  end_reason?: string | null
  end_detail?: string | null
  actor?: string | null
  active_ms?: number | null
  total_ms?: number | null
  refresh_count?: number
  refresh_fail_count?: number
  last_refreshed_at?: string | null
  requests: number
  success_requests: number
  error_requests: number
  status_429_count?: number
  status_401_count?: number
  status_403_count?: number
  status_5xx_count?: number
  status_529_count?: number
  attempt_errors?: number
  input_tokens?: number
  output_tokens?: number
  cache_read_tokens?: number
  cache_creation_tokens?: number
  total_tokens: number
  total_cost: number
  actual_cost?: number
  avg_duration_ms?: number | null
  avg_ttft_ms?: number | null
}

export type CredentialLifecyclesResponse = {
  lifecycles: CredentialLifecycleSummary[]
  total: number
  summary?: CredentialLifecycleOverviewSummary | null
}

export type CredentialLifecycleEvent = {
  event_id: string
  lifecycle_id: string | null
  credential_key: string | null
  provider: string
  slot_id: string
  display_slot_code?: string | null
  slot_code: string | null
  email: string | null
  owner_user_id: string | null
  event_type: string
  reason: string | null
  detail: string | null
  actor: string
  meta: Record<string, unknown> | null
  created_at: string
}

export type CredentialLifecycleEventsResponse = {
  events: CredentialLifecycleEvent[]
  total: number
  by_event_type: Record<string, number>
}

export type CredentialLifecycleAggregate = {
  credential_key: string
  lifecycles_count: number
  requests: number
  success_requests: number
  error_requests: number
  total_tokens: number
  input_tokens?: number
  output_tokens?: number
  cache_read_tokens?: number
  cache_creation_tokens?: number
  total_cost: number
  actual_cost?: number
  active_ms?: number | null
  first_loaded_at?: string | null
  last_used_at?: string | null
}

export type Vm = {
  id: string
  /** 服务端隐藏了订阅类型（受限视图），档位一律不显示。 */
  plan_hidden?: boolean
  display_slot_code?: string | null
  display_slot_seq?: number | null
  slot_code?: string | null
  slot_seq?: number | null
  gemini?: GeminiEnvironment
  name?: string
  owner_user_id?: string | null
  supplier?: SupplierTag | null
  supplier_id?: string | null
  supplier_name?: string | null
  /** 所在集群节点；null / 缺省 = 本机。 */
  node_id?: string | null
  /** linux Docker 节点可切 CRAG；darwin 是 macOS 原生槽，不能切。 */
  node_platform?: 'linux' | 'darwin' | null
  /** Admin-only cluster node label for `node_id`. Tenants never receive this. */
  node_name?: string | null
  origin?: string | null
  email?: string
  status?: string
  /** 用 ChatGPT 登录（SIWC）上号的账号。`enabled` 控制是否加入 SIWC 推理号池。 */
  siwc?: VmSiwc | null
  has_token?: boolean
  has_refresh?: boolean
  cred_status?: string | { text?: string; key?: string; tone?: string }
  /**
   * 凭证类型的权威字段（`oauth` / `setup-token` / `official-setup-token` / `apikey` / `siwc`）。
   * gateway 的三个 Vm 序列化函数只产出这一个。
   */
  credential_mode?: string
  /** 仅为兼容旧数据保留 —— gateway 侧只有一处读取兜底，零写入点。新代码勿依赖。 */
  claude_mode?: string
  /** 可经 `PATCH /vms/:id` 热改；重置为默认要发空串 `''`，发 `null` 会 400。 */
  auth_scheme?: string
  availability?: {
    /**
     * 后端 `handlers/slots/availability.rs` 实际产出 8 种：
     * `none` / `bad` / `off` / `quota` / `cool` / `drain` / `rest` / `ok`。
     * `rest`：`policy.active_hours` 工作时段外，休息中不接单。
     * `drain`：5h/7d 进入闸线前 `critical_band` 到闸线 + `gate_overshoot` 之间，
     * 仍接单（一次一个），但不再是单纯的「可用」。
     * 注意 `off` 的 `usable` 为 false，判断顺序上必须先于 `!usable`。
     */
    key: 'ok' | 'none' | 'bad' | 'off' | 'quota' | 'cool' | 'drain' | 'rest'
    usable: boolean
    text?: string
    reason?: string
  }
  proxy_configured?: boolean
  can_import_credential?: boolean
  proxy?: VmProxySnap
  proxy_id?: string
  schedulable?: boolean
  schedule_manual?: boolean
  /**
   * 四态：调度开 / 调度关（仅操作员）/ 不可调度（确定性错误，人工开回）/
   * 受限（自动恢复）。由后端 `resolveSlotState` 给出，前端不再自行推断。
   */
  schedule_state?: ScheduleState
  restriction_reason?: string | null
  /** 受限原因文案（后端归因表）。 */
  restriction_text?: string | null
  restriction_until?: number | null
  /** `new_session`：只拦新会话，已入座会话照常（会话占位已满、临近闸线）。 */
  restriction_scope?: 'slot' | 'new_session' | null
  /** 软受限：全池没有「开」的槽时新会话仍可落上来。 */
  restriction_soft?: boolean
  unschedulable_reason?: string | null
  unschedulable_text?: string | null
  unschedulable_detail?: Record<string, unknown> | null
  /** 进入不可调度（含吊销）的时刻，ISO 字符串 */
  unschedulable_at?: string | null
  schedule_off?: boolean
  schedule_hold?: {
    reason: string
    detail?: Record<string, unknown> | null
  } | null
  /** Claude 单元熔断（Codex 为 null）。连续 400/403/5xx 达阈值后打开，到期只放 1 个探测。 */
  circuit?: VmCircuit | null
  cooldown_until?: number
  cooldown_reason?: string
  /** Mutable stored quota state: official windows may be reconciled from headers. */
  quota_observations?: {
    official:
      | ({ updated_at: string | null } & Record<
          '5h' | '7d',
          QuotaObservation | null
        >)
      | null
    passive: Record<'5h' | '7d', QuotaObservation | null>
  } | null
  utilization_5h?: number | null
  utilization_7d?: number | null
  utilization_7d_oi?: number
  utilization_7d_sonnet?: number
  status_5h?: string
  status_7d?: string
  reset_5h?: string
  reset_7d?: string
  reset_7d_oi?: string
  reset_7d_sonnet?: string
  codex_usage?: {
    windows?: Array<{
      id?: string
      label?: string
      used_percent?: number | null
      reset_at?: string | null
      reset_after_seconds?: number | null
      window_minutes?: number | null
    }>
    quota?: {
      utilization_5h?: number | null
      utilization_7d?: number | null
      reset_5h?: string | null
      reset_7d?: string | null
    }
  } | null
  /** Raw OpenAI `plan_type` from wham/usage (GPT slots only). */
  plan_type?: string | null
  /** ChatGPT subscription end from OAuth `id_token` (`chatgpt_subscription_active_until`). */
  chatgpt_subscription_active_until?: string | null
  /** Effective subscription expiry across platforms (manual override or OAuth claim). */
  subscription_expires_at?: string | null
  subscription_expires_source?: 'manual' | 'oauth' | null
  /** Plan label fallback from OAuth `id_token` when `plan_type` from usage is absent. */
  chatgpt_plan_type?: string | null
  reset_credits?: {
    available_count?: number
    credits?: Array<{ expires_at?: string }>
    fetched_at?: string
  } | null
  codex_credits?: VmCodexCredits | null
  /** OpenAI/Codex model degradation state reported by the `openai-degraded` plugin. */
  openai_degradation?: OpenAiDegradationState | null
  /** 限额重置按钮。setup-token 标签但 scope 含 user:profile 时也为 true。 */
  can_claude_reset?: boolean
  claude_reset_credits?: {
    eligible?: boolean
    available_count?: number
    /** Cards shown to the operator: ready or cooling down, not withheld by upstream. */
    held_count?: number
    credits?: Array<{
      /** Opaque per-slot card handle used to pick the card to spend. */
      ref?: string
      kind?: 'session' | 'weekly' | 'fable' | 'full'
      state?: 'ready' | 'cooldown' | 'unavailable'
      gives_back_weekly?: boolean
      label?: string
      resets_left?: number
      starts_at?: string
      expires_at?: string
      clears?: string[]
      redeemable?: boolean
    }>
    cooldown_until?: string
    weekly_resets_at?: string
    fetched_at?: string
  } | null
  near_limit?: boolean
  fable?: Record<string, unknown>
  weekly_split?: Record<string, unknown>
  account_tier?: string
  /** Official OAuth subscription metadata, independent of model availability. */
  verified_subscription?: {
    subscription_type: string
    rate_limit_tier?: string | null
    seat_tier?: string | null
    organization_role?: string | null
  } | null
  subscription_type?: string | null
  rate_limit_tier?: string | null
  /** Whether official usage lists a Fable window; not a subscription identifier. */
  usage_has_fable?: boolean | null
  /** 套餐限制生效时，只有 Max 和 Team Premium 可以调度 Fable。 */
  fable_requires_max?: boolean
  /** 上游回「Usage credits are required」后 Fable 暂停调度到此槽，`until` 前有效。 */
  fable_credits_required?: {
    model?: string | null
    at?: string | null
    until?: string | null
  } | null
  /** anthropic | openai。缺省按 Claude 槽展示。 */
  platform?: string | null
  /** claude | codex */
  family?: string | null
  codex_kernel?: boolean
  inference_engine?: 'go' | 'rust' | null
  resolved_inference_engine?: 'go' | 'rust' | null
  persona_preset?: string | null
  resolved_persona_preset?: string | null
  prompt_mask_override?: 'inherit' | 'on' | 'off' | string | null
  dataplane?: 'wrap' | 'cc' | 'crag' | null
  resolved_dataplane?: 'wrap' | 'cc' | 'crag' | null
  crag_kernel_version?: 'legacy' | 'v2' | null
  resolved_crag_kernel_version?: 'legacy' | 'v2' | null
  kernel?: string
  /** host | docker | kvm。缺省按 docker 展示。 */
  runtime_type?: RuntimeType | null
  /** 创建时固化的机器规格；旧槽或宿主机槽可能缺省。 */
  machine?: VmMachine | null
  /** 观测到的客户机特征；列表也可能带上。缺省按未采集展示。 */
  physical_features?: VmPhysicalFeatures | null
  /** 宿主机统一物理机特征档案（Codex 等宿主机路线，经脱敏白名单返回）。 */
  computer_profile?: VmComputerProfile | null

  region?: string
  /** 槽位环境时区（容器 `TZ` + persona `# Environment`）。 */
  timezone?: string | null
  /** `manual` = 手动钉住，绑定代理不会覆盖；`proxy_geo` = 跟随代理出口。 */
  timezone_source?: 'auto' | 'manual' | 'proxy_geo' | string
  zone?: string
  active?: boolean
  max_concurrency?: number
  max_rpm?: number
  /** OpenAI conversation-window cap; 0 means unlimited. */
  max_sessions?: number | null
  /** true = 本槽钉住并发；false = 跟随本平台全局默认。 */
  concurrency_override?: boolean
  /** true = 本槽钉住 RPM；false = 跟随本平台全局默认。 */
  rpm_override?: boolean
  max_sessions_override?: boolean
  ws_warm_target?: number
  ws_warm_target_override?: boolean
  ws_warm_effective?: number
  ws_warm_reasons?: string[]
  /** Claude CLI native 会话占位热准入上限，也是预调度的会话占位上限；内核固定预开 20。 */
  session_slots?: number | null
  session_slots_override?: boolean
  /** Claude family mode root-session cap. */
  max_primary_sessions?: number | null
  max_primary_sessions_override?: boolean
  /** null = family mode disabled, children keep their own seats. */
  max_subagents_per_session?: number | null
  max_subagents_per_session_override?: boolean
  /** 去掉本槽覆盖（PATCH 字段传 null）后会落回的值。 */
  scheduling_inherited?: VmSchedulingInherited | null
  /** 单槽位配额覆盖；缺字段 = 跟随全局 `settings/quota`。GPT 槽位恒为 null。 */
  quota_override?: VmQuotaOverride | null
  /** 覆盖后实际生效的配额。 */
  quota_policy?: VmQuotaView | null
  /** 不含覆盖、按全局分档算出的配额，供「跟随全局」展示。 */
  quota_inherited?: VmQuotaView | null
  openai_quota_inherited?: Pick<
    VmQuotaView,
    'limit_5h' | 'limit_7d' | 'daily_image_limit'
  >
  /** 单账号每日新建主会话闸门实时状态（仅 Claude 槽；Codex 为 null）。 */
  daily_sessions?: VmDailySessionsView | null
  /** OpenAI 的生效额度与限制原因；不包含 Claude 分档/weekly split。 */
  openai_quota_policy?:
    | (OpenAIQuotaPolicy & {
        reason: string | null
        restricted_until: number | null
        concurrency_override: boolean
        rpm_override: boolean
        sessions_override: boolean
      })
    | null
  /** 所属三主池（anthropic / openai / google），由 Rust SSOT 投影。 */
  main_pool?: MainPoolKind
  /** 顶层二态（available / unavailable）：受限账号保留在 available 内并自动沉底。 */
  availability_state?: PoolAvailabilityState
  /** 是否处于受限态（unavailable 时恒为 false）。 */
  restricted?: boolean
  /** 受限原因列表（seats_full / concurrency_full / sessions_full / rpm_full / kernel_busy / rate_limited_429 / upstream_overloaded / quota_gate_reached / new_sessions_blocked / active_hours_rest）。 */
  restrict_reasons?: string[]
  /** 不可用原因列表（disabled / permanent_ban / ban_suspected / auth_dead / offline / proxy_not_ready / license_invalid / hard_fault_cooldown）。 */
  unavailable_reasons?: string[]
  /** Rust credential-health 状态机模式（off / shadow / enforce）。 */
  health_mode?: CredentialHealthMode | null
  /** Enforce/Shadow 下的统一三轴裁决投影（off 模式通常为 null）。 */
  health_verdict?: HealthVerdict | null
  /** 模型 / 配额组粒度的活动冷却列表（例如 group:fable、model:xxx）。 */
  model_cooldowns?: LiveModelCooldown[]
  /** 当前有效调度等级；自动模式范围 1～7，手动模式范围 1～10。 */
  schedule_level?: number
  /** 调度等级来源；缺失时按自动模式展示。 */
  schedule_level_mode?: 'auto' | 'manual' | 'fixed'
  schedule_level_manual?: number | null
  /** 所属统一分组池列表（前端聚合或后端附带）。 */
  pools?: PoolBriefRef[]
  /** 本槽工作时段；null / 缺省 = 24h 接单。窗口外不参与调度。 */
  active_hours?: VmActiveHours | null
  /** 工作时段实际使用的时区（自身钉住 → 槽位时区 → UTC）。 */
  active_hours_timezone?: string | null
  /** 此刻是否在工作时段内；未设时段为 null。独立于 availability（它可能被冷却/额度盖住）。 */
  active_hours_active?: boolean | null
  rpm?: number
  /** 同优先级权重（1–100，默认 10；用于同级内按权重平衡/填充/缓存优先调度）。 */
  weight?: number
  inflight?: number
  allowed_models?: string[] | null
  requests?: number
  tokens_in?: number
  tokens_out?: number
  cache_read_tokens?: number
  cache_creation_tokens?: number
  cache_hit_rate?: number | null
  today_cost?: number
  today_requests?: number
  today_tokens?: number
  today_input_tokens?: number
  today_output_tokens?: number
  today_cache_read_tokens?: number
  today_cache_creation_tokens?: number
  total_cost?: number
  /** 累计 token（含缓存），与 total_cost 同源。 */
  total_tokens?: number
  /** 当前槽位是否刚切换到新的账号或租户，切换后只展示当前生命周期。 */
  billing_restarted?: boolean
  lifetime_usage?: { cost: number; tokens: number; requests?: number } | null
  credential_lifecycle?: CredentialLifecycleSummary | null
  credential_aggregate?: CredentialLifecycleAggregate | null
  credential_history?: CredentialLifecycleSummary[]
  auto_stop?: AutoStopSummary | null
  expires_at?: string
  refreshed_at?: string
  oauth_source?: string
  oauth_registration?: 'console' | 'oauth' | null
  account_uuid?: string
  org_uuid?: string
  access_preview?: string
  refresh_preview?: string
  last_probe?: {
    at?: string
    ok?: boolean
    error?: unknown
    source?: string
    transport?: boolean
    rate_limited?: boolean
  }
  last_probe_check?: {
    at?: string
    ok?: boolean
    source?: string
    via?: string
    error?: unknown
    data_at?: string | null
  } | null
  probe_source?: string
  /** 最近一次刷票失败的原因。与 `last_probe.error` 是两条独立的失效来源。 */
  refresh_error?: string
  /** 最近一次刷票失败时间（ISO 字符串）。 */
  refresh_error_at?: string | null
  /** 操作员备注。 */
  note?: string | null
  extra_usage?: unknown
  runtime?: Record<string, unknown>
  fingerprint?: Record<string, unknown>
  worker_credential?: Record<string, unknown>
  seed_policy?: Record<string, unknown>
  fable_cooldown_until?: number
  fable_cooldown_reason?: string
  fable_inflight?: number
  /** 兼容旧面板的字段。Fable 与其他模型共用账号并发。 */
  fable_max?: number
  schedule_disabled_reason?: string
  container?: string
  official_cc?: OfficialCcStatus
  /**
   * Codex 会话上限快照；`session_active`/`session_max` 是它的扁平化镜像。
   * Claude 行不带这三项，会话占位看 `seats_*`。
   */
  sessions?: {
    active?: number
    max?: number
    idle_min?: number
    items?: SeatOccupant[]
  }
  session_active?: number
  session_max?: number
  /** Warm-up ramp segment summary; null when the slot is not warming (codex rows are null). */
  warmup?: {
    phase: 'warming' | 'paused' | 'abnormal'
    started_at: string
    accumulated_minutes: number
    target_rpm: number
    last_fatal_at: string | null
  } | null
  /** 预调度会话占位簿：正在占用槽位的 client session 数。对话结束即释放，粘性 TTL 不占槽（Codex 为 null）。 */
  online_sessions?: number
  held_sessions?: number
  /** 调度器现在执行的同时请求数上限；内核放不下时低于 `max_concurrency`。 */
  effective_max_concurrency?: number
  /** 老会话回原账号时可超出上限的个数：配置值、现在实际可用、少于配置时的原因。 */
  sticky_overflow?: number
  sticky_overflow_usable?: number
  sticky_overflow_limit?:
    'kernel_capacity' | 'kernel_not_reloaded' | 'kernel_pressure' | null
  seats_used?: number | null
  /** 会话占位上限（VM 覆盖 → 套餐默认值）。 */
  seats_max?: number | null
  /** 这台 VM 上实际占着槽位的 session。缺省表示旧快照没有逐席明细。 */
  seat_sessions?: SeatOccupant[] | null
  /** 只能等这台 VM 的请求数；别的 VM 也能接的只计入全局排队。 */
  queue_depth?: number | null
  /** Rust 调度器给出的实时候选排序名次（1 为下一席，null 表示未入池 / 不可用）。 */
  schedule_rank?: number | null
  /** Rust 调度器给出的实时排序/排除原因。 */
  schedule_rank_reason?: string | null
  status_7d_oi?: string
  window_5h_cost?: number
  window_5h_requests?: number
  window_5h_tokens?: number
  window_7d_cost?: number
  window_7d_requests?: number
  window_7d_success?: number
  window_7d_errors?: number
  window_7d_tokens?: number
  /** 近 24h 每 30 分钟 [成功, 失败]，最后一格是当前；无请求为 null。 */
  health_24h?: Array<[number, number]> | null
  window_fable_cost?: number
  estimate_5h?: WindowEstimate
  estimate_7d?: WindowEstimate
  estimate_fable?: WindowEstimate | null
  [key: string]: unknown
}

/** 全局排队：各账号池排队请求数之和，与各池排队上限里最大的一个。 */
export type PoolQueueSummary = {
  global_queue_depth: number
  claude_queue_depth?: number
  queue_max: number
}

/** `GET /api/panel/vms` 响应体。 */
export type VmsListResponse = {
  items?: Vm[]
  active_vm?: string | null
  total?: number
  proxy_pool?: Record<string, unknown>
  pool_queue?: PoolQueueSummary
  main_pools?: Partial<Record<MainPoolKind, MainPoolLiveSummary>>
  /** 受限视图：当前账号自己 Key 的消耗（今日按北京时间，7 天滚动）。 */
  viewer_usage?: ViewerUsage | null
}

export type ViewerUsage = {
  keys: number
  today_cost: number
  today_requests: number
  today_tokens: number
  week_cost: number
  week_requests: number
  week_success: number
  week_errors: number
}

/** 单台 VM 的实时会话占位；缺席的 VM 表示空闲（全 0）。 */
export type PoolSeatLive = Pick<
  Vm,
  | 'effective_max_concurrency'
  | 'sticky_overflow'
  | 'sticky_overflow_usable'
  | 'sticky_overflow_limit'
> & {
  restriction_until_ms?: number
  online_sessions?: number
  held_sessions?: number
  seats_used: number
  seats_max: number
  queue_depth: number
  schedule_rank?: number | null
  schedule_rank_reason?: string | null
  availability_state?: PoolAvailabilityState
  restricted?: boolean
  restrict_reasons?: string[]
  unavailable_reasons?: string[]
  /** 正在这台 VM 上执行的请求数（含无会话占位探测与 pin）。 */
  inflight?: number
  /** 当前 60s 滑动窗口 RPM（来自 Rust 调度器实时快照）。 */
  rpm?: number
  /** 当前活跃会话数（Gemini / Codex 实时快照）。 */
  active_sessions?: number
  /** Rust 调度器当前生效权重等级（1–10，自动模式实时投影）。 */
  weight_tier?: number
  openai_degraded?: boolean
  /** 占着槽位的 session；旧帧可能没有。 */
  sessions?: SeatOccupant[]
}

/** `GET /api/panel/pool/stream` 的 `event: seats` 负载。 */
export type PoolSeatSnapshot = PoolQueueSummary & {
  seats: Record<string, PoolSeatLive>
  codex_seats?: Record<string, PoolSeatLive>
  gemini_seats?: Record<string, PoolSeatLive>
  main_pools?: Partial<Record<MainPoolKind, MainPoolLiveSummary>>
  ts: number
}

/** 单台 VM 绑定的 SOCKS5 实时健康，随每次探测推送。 */
export type PoolProxyLive = Pick<
  VmProxySnap,
  | 'id'
  | 'status'
  | 'enabled'
  | 'blocked_reason'
  | 'latency_ms'
  | 'last_error'
  | 'last_probe_at'
>

/** `GET /api/panel/pool/stream` 的 `event: proxy` 负载；键为 VM id。 */
export type PoolProxySnapshot = {
  proxies: Record<string, PoolProxyLive>
  ts: number
}

/** `billing.by_model` 一行：同一上游模型按计费档位（tier / speed / 长上下文）拆开。 */
export type VmBillingModelRow = {
  model: string
  /** 规范化后的 OpenAI 档位：`fast`（含 priority）、`flex` 或其它原值；标准档为 null */
  service_tier?: string | null
  /** Anthropic fast 模式为 `fast`，否则 null */
  speed?: string | null
  long_context?: number
  requests: number
  unpriced_requests?: number
  input_tokens: number
  output_tokens: number
  cache_read_tokens: number
  cache_creation_tokens: number
  total_cost: number
}

/** `billing.usage_stats`：近 N 个上海自然日的槽位用量（统计弹窗）。`endpoints` 是入站路径。 */
export type VmUsageStatsDay = {
  /** 上海时区 `YYYY-MM-DD`，与 `billing.today` 同一天界。 */
  day: string
  requests: number
  errors: number
  input_tokens: number
  output_tokens: number
  cache_read_tokens: number
  cache_creation_tokens: number
  total_cost: number
  duration_ms_sum: number
  duration_n: number
}

export type VmUsageStatsRank = {
  name: string
  requests: number
  tokens: number
  total_cost: number
}

export type VmUsageStats = {
  days: number
  since: string | null
  history: VmUsageStatsDay[]
  models: VmUsageStatsRank[]
  endpoints: VmUsageStatsRank[]
}

/** `billing.window_5h` / `window_7d`：本窗口实扣汇总。 */
export type VmBillingPeriod = {
  requests: number
  input_tokens: number
  output_tokens: number
  cache_read_tokens: number
  cache_creation_tokens: number
  total_cost: number
}

/** `billing.prev_window_5h` / `prev_window_7d`：上一个已结束的额度窗口，花费按窗口起止从日志或持久化统计摘要汇总。 */
export type VmClosedWindow = VmBillingPeriod & {
  start: string
  end: string
  /** 窗口结束前最后一次读到的已用比例（0–1）。 */
  used_ratio: number
  /** 含缓存的 token 合计。 */
  tokens: number
  unpriced: number
  /** 窗口统计是否完整覆盖窗口起点（独立于原始请求日志保留期）。 */
  coverage_complete?: boolean
  /** 该已结束窗口按 `total_cost / used_ratio` 推算出的满额容量（USD）。 */
  estimated_total_usd?: number | null
  /** 数据来源：`logs` / `persisted` / `merged`。 */
  source?: 'logs' | 'persisted' | 'merged' | string
}

/** `billing.window_5h_projection` / `window_7d_projection`：本窗口预计剩余。`source` 是总额度按哪个窗口推算，null 为算不出。 */
export type VmWindowProjection = {
  source: 'current' | 'previous' | null
  total_usd: number | null
  remaining_usd: number | null
}

/** 单凭证某周期（5H / 7D）当前窗口的统计快照（仅统计结果，不保留明细日志）。 */
export type VmCycleSnapshot = VmBillingPeriod & {
  start: string | null
  end: string | null
  used_ratio: number | null
  tokens: number
  unpriced: number
  estimated_total_usd?: number | null
  remaining_usd?: number | null
  estimate_status?: string | null
  coverage_complete?: boolean
}

/** 当前周期相对上一周期的差值统计。 */
export type VmCycleDelta = {
  cost_diff_usd: number
  cost_diff_pct: number | null
  tokens_diff: number
  requests_diff: number
  used_ratio_diff: number | null
  estimated_total_diff_usd: number | null
}

/** 已归档的历史周期统计摘要（仅汇总统计结果，不包含原始请求明细）。 */
export type VmArchivedCycleSummary = {
  start: string
  end: string
  status?: 'closed' | 'open' | string
  used_ratio: number
  requests: number
  tokens: number
  total_cost: number
  unpriced: number
  estimated_total_usd?: number | null
  coverage_complete?: boolean
  closed_at?: string | null
}

export type VmCyclePair = {
  current: VmCycleSnapshot
  previous: VmClosedWindow | null
  projection: VmWindowProjection | null
  delta: VmCycleDelta | null
}

export type VmCycleComparison = {
  credential_key: string | null
  storage: 'summary_only' | string
  window_5h: VmCyclePair
  window_7d: VmCyclePair
  recent_cycles_5h?: VmArchivedCycleSummary[]
  recent_cycles_7d?: VmArchivedCycleSummary[]
}

export type AccountImportDraftProfile = {
  email?: string | null
  suggested_name?: string | null
  account_uuid?: string | null
  org_uuid?: string | null
  tier?: string | null
  plan_type?: string | null
  subscription_expires_at?: string | null
  has_refresh?: boolean
  token_expires_at?: string | number | null
  scope?: string | null
  auth_scheme?: string | null
  proxy_id?: string | null
  proxy_hint?: string | null
  source?: string | null
}

export type AccountImportAuthUrlResponse = {
  auth_url: string
  session_id: string
  draft_scope_id: string
  expires_at: number
  platform: 'anthropic' | 'openai'
  flavor?: string
  proxy_id?: string | null
  proxy_hint?: string | null
}

export type AccountImportExchangeResponse = {
  draft_id: string
  expires_at: number
  platform: 'anthropic' | 'openai'
  credential_kind: string
  profile: AccountImportDraftProfile
}

export type AccountImportCommitResponse = {
  vm: Vm
  created_new: boolean
  credential_committed: boolean
  oauth_email?: string | null
  official_cc_bootstrap?: Record<string, unknown> | null
  allocated_proxy?: Record<string, unknown> | null
  start_error?: string | null
  proxy_error?: string | null
}

export type VmDetailPayload = {
  desktop_supported?: boolean
  vm?: Vm
  kernel?: VmKernelSnapshot | null
  proxy?: VmProxySnap | null
  account?: Record<string, unknown> | null
  credential_lifecycle?: CredentialLifecycleSummary | null
  credential_aggregate?: CredentialLifecycleAggregate | null
  credential_history?: CredentialLifecycleSummary[]
  auto_stop?: AutoStopSummary | null
  billing?:
    | (Record<string, unknown> & {
        by_model?: VmBillingModelRow[]
        usage_stats?: VmUsageStats | null
        window_5h?: VmBillingPeriod | null
        window_7d?: VmBillingPeriod | null
        window_5h_start?: string | null
        window_7d_start?: string | null
        prev_window_5h?: VmClosedWindow | null
        prev_window_7d?: VmClosedWindow | null
        window_5h_projection?: VmWindowProjection | null
        window_7d_projection?: VmWindowProjection | null
        cycle_comparison?: VmCycleComparison | null
      })
    | null
  [key: string]: unknown
}

export type VmSeedFileObservation = {
  ok: boolean
  source: 'local' | 'node'
  files: {
    settings_json: 'present' | 'missing' | 'error'
    claude_setting: 'present' | 'missing' | 'error'
    kin_seed: 'present' | 'missing' | 'error'
  }
  error?: string
}

/** `GET/PUT /api/panel/vms/:id/seed-settings` 剥壳后的 payload。不展示 `cli_home`。 */
export type VmSeedSettings = {
  vm_id?: string
  seed_policy?: Record<string, unknown>
  telemetry_enabled?: boolean
  telemetry_disabled?: boolean
  kill_keys?: string[]
  required_env?: Record<string, string>
  note?: string
  settings_json?: Record<string, unknown> | null
  claude_setting?: string | null
  kin_seed?: Record<string, unknown> | null
  seed_files?: VmSeedFileObservation
  telemetry_log?: string[]
  telemetry_log_error?: string | null
  telemetry_runtime?: CragTelemetryRuntimeStatus | null
  upload_interval_seconds?: number
  saved?: boolean
  published?: boolean
  applied?: boolean
  service?: {
    ok?: boolean
    wrote?: boolean
    published?: boolean
    applied?: boolean
    supported?: boolean
    state?: string
    code?: string
    error?: string
  }
  [key: string]: unknown
}

export type OfficialCcStatus = {
  status?: string
  step?: string
  hello_ok?: boolean
  usage_ok?: boolean
  account_tier?: string
  subscription_type?: string | null
  rate_limit_tier?: string | null
  /** `profile` = 官方 /api/oauth/profile；`usage` = /usage 推断兜底。 */
  account_tier_source?: string
  /** 槽内 GET /v1/models 返回的模型 id。 */
  available_models?: string[]
  exit_code?: number | null
  resident?: boolean
  resident_ok?: boolean
  resident_pid?: number | null
  bridge_port?: number | null
  error?: string | null
  force?: boolean
  stats_ok?: boolean
  telemetry_enabled?: boolean
  telemetry_official?: boolean
  [key: string]: unknown
}

export type DailySessionTierKey =
  'default' | 'pro' | 'max_5x' | 'max_20x' | 'team' | 'enterprise'

export type VmDailySessionsView = {
  enabled: boolean
  active: boolean
  used: number
  pending: number
  limit: number
  remaining: number | null
  blocked: boolean
  day_key: string
  timezone: string
  reset_at: string
  reset_at_ms: number
  tier_key: DailySessionTierKey
  source: 'override' | 'tier' | 'disabled' | 'unsupported'
  /** Rolling 60-minute gate (Claude only; absent on older servers). */
  hourly_active?: boolean
  hourly_used?: number
  hourly_limit?: number
  hourly_remaining?: number | null
  hourly_blocked?: boolean
  /** When the oldest session in the window ages out; set only while blocked. */
  hourly_release_at_ms?: number | null
}

export type VmQuotaView = {
  limit_5h: number
  limit_7d: number
  block_on_5h: boolean
  block_on_7d: boolean
  weekly_split: boolean
  /** 每日新建主会话上限；0 = 不限。 */
  daily_session_limit?: number
  /** OpenAI 槽每日最多生成图片张数；0 = 不限。 */
  daily_image_limit?: number
}

export type VmQuotaOverride = Omit<
  Partial<VmQuotaView>,
  'daily_session_limit' | 'daily_image_limit'
> & {
  /** null / 缺省 = 跟随全局分档；0 = 本槽覆盖不限；正整数 = 本槽每日上限。 */
  daily_session_limit?: number | null
  /** null / 缺省 = 跟随全局；0 = 本槽覆盖不限；正整数 = 本槽每日生图上限。 */
  daily_image_limit?: number | null
}

/** 单槽工作时段（`vm.policy.active_hours`）。start 晚于 end = 跨夜班次。 */
export type VmActiveHours = {
  /** 本地 'HH:MM' 开工时间。 */
  start: string
  /** 本地 'HH:MM' 收工时间；与 start 不允许相同。 */
  end: string
  /** IANA 时区钉住值；缺省跟随槽位时区（代理出口时区）。 */
  timezone?: string
  /** 允许窗口开始的星期，0 = 周日；缺省 = 每天。 */
  days?: number[]
}

/** VM 并发 / RPM / 会话占位上限跟随时的取值：并发与 Claude 会话占位来自套餐默认值，RPM 来自配额分档。 */
export type VmSchedulingInherited = {
  ws_warm_target?: number
  max_concurrency: number
  max_rpm: number
  /** OpenAI only; 0 means unlimited. */
  max_sessions?: number | null
  /** Codex 行为 null。 */
  session_slots: number | null
  max_primary_sessions?: number | null
  max_subagents_per_session?: number | null
}

export type OpenAIQuotaPolicy = {
  new_session_ratio?: number
  daily_session_limit?: number
  daily_image_limit?: number
  limit_5h: number
  limit_7d: number
  max_concurrency: number
  max_rpm: number
  max_sessions: number
}

export type QuotaTierPolicy = {
  max_concurrency?: number
  max_rpm?: number
  limit_5h?: number
  limit_7d?: number
  warn_ratio?: number
  [key: string]: unknown
}

export type VmCredentialResponse = {
  vm_id?: string
  has_token?: boolean
  source?: string | null
  export?: Record<string, unknown>
}

export type OfficialCcBootstrapPayload = {
  vm_id?: string
  status?: OfficialCcStatus
}

export type TestModelsPayload = {
  items?: { id: string; label?: string; family?: string }[]
  models?: { id: string; label?: string; family?: string }[]
  platform?: 'openai' | 'anthropic' | 'all'
  protocol?: 'openai.responses' | 'anthropic.messages' | null
  inbound_path?: '/v1/responses' | '/v1/messages' | null
  source?: string
}
