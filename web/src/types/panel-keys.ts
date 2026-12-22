import type { VmUsageStatsDay, VmUsageStatsRank } from '@/types/panel-vm'

export type ImageBilling =
  | { mode: 'actual' }
  | {
      mode: 'per_image' | 'per_request'
      unit_price_usd?: number
      model_prices_usd?: Record<string, number>
    }

/** all_resources = 全部可用资源（含内置虚拟池），不绑定账号池。 */
export type ImagePoolBindingMode = 'all_resources' | 'strict_pool'

export type ImagePolicy = {
  key_mode: 'image_only'
  permission_tier: 'platform' | 'tenant'
  owner_id: string | null
  group_id: number
  pool_binding_mode: ImagePoolBindingMode
  default_pool_id: string | null
  allowed_pool_ids: string[]
  allowed_models: string[]
  image_billing: ImageBilling
}

export type KeyPlatform = 'anthropic' | 'openai' | 'google'
export type KeyAccessMode = 'all' | 'scoped'

/** 保存范围时提交的字段；预览接口收同一组。`all` 时 platforms 必须为空。 */
export type KeyScope = {
  access_mode: KeyAccessMode
  platforms: KeyPlatform[]
  allowed_pool_ids: string[]
  default_pool_id: string | null
  owner_id: string | null
}

export type KeyScopeChange = {
  accounts_added: number
  accounts_removed: number
  channels_added: number
  channels_removed: number
}

export type KeyConversionReason =
  | 'channel_only'
  | 'pinned_resources'
  | 'no_resources'
  | 'multiple_pools'
  | 'pool_missing'
  | 'pool_with_platform'
  | 'google_included'
  | 'downgrade_channels'
  | 'scope_differs'

/** 旧密钥改用新规则的建议范围。equivalent = 与现在的实际范围完全一致。 */
export type KeyScopeConversion = KeyScopeChange & {
  access_mode: KeyAccessMode
  platforms: KeyPlatform[]
  allowed_pool_ids: string[]
  default_pool_id: string | null
  requires_selection: boolean
  equivalent: boolean
  reason: KeyConversionReason | null
}

/** 后端算出的实际范围。数量为 null 表示暂时不知道，不能当成 0。 */
export type KeyScopeSummary = {
  kind: 'new' | 'legacy' | 'image_only'
  access_mode: KeyAccessMode | null
  platforms: KeyPlatform[] | null
  owner_id: string | null
  pool_ids: string[]
  pools?: { id: string; name: string; is_default: boolean }[]
  account_count: number | null
  channel_count: number | null
  conversion: KeyScopeConversion | null
}

export type KeyScopePreview = {
  account_count: number | null
  channel_count: number | null
  platforms: Partial<Record<KeyPlatform, number | null>>
  /** extra = 相对其余选择多出的数量。 */
  pools: {
    id: string
    account_count: number
    channel_count: number
    accounts_extra: number
    channels_extra: number
  }[]
  /** 仅预览已有密钥时返回。 */
  change: KeyScopeChange | null
}

export type ApiKeyItem = {
  afo_key_role?: 'buyer' | 'supplier_self' | null
  afo_meta?: Record<string, unknown> | null
  key_mode?: 'standard' | 'image_only'
  access_mode?: KeyAccessMode | null
  platforms?: KeyPlatform[] | null
  /** 读取分组池失败时后端会省略，不能当成「全部可用」。 */
  scope_summary?: KeyScopeSummary
  user_id?: string | null
  rate_limit_5h?: number
  rate_limit_1d?: number
  rate_limit_7d?: number
  usage_5h?: number
  usage_1d?: number
  usage_7d?: number
  image_config_version?: string
  image_billing?: ImageBilling
  group_id?: number
  id: string
  name?: string
  /** 旧字段别名。列表请用 `key_prefix` / `maskApiKeyItem()`。 */
  prefix?: string
  key_prefix?: string
  key_suffix?: string
  /**
   * 列表接口返回掩码（含 `…`）。明文只出现在 create / reveal / rotate 的一次性响应里，
   * 不得渲染到列表、title、toast、console。
   */
  key?: string
  revealable?: boolean
  status?: string
  category?: 'oauth' | 'api' | 'all'
  api_endpoint_id?: string | null
  permission_tier?: 'platform' | 'tenant' | 'resource'
  owner_id?: string | null
  allowed_endpoints?: string[]
  allowed_gemini_envs?: string[]
  /**
   * 入站 device_id 是否可信（默认 trusted）。untrusted = 中转 Key：多个终端用户共用中转的
   * device_id，风控不按它写/查设备封禁，会话封禁、拒答指纹、相似拦截照常。仅管理员可改。
   */
  device_id_trust?: 'trusted' | 'untrusted'
  max_concurrency?: number
  quota_requests?: number
  quota_used?: number
  quota_usd?: number
  quota_usd_used?: number
  rpm?: number
  expires_at?: string | null
  created_at?: string
  updated_at?: string
  last_used_at?: string
  requests?: number
  inflight?: number
  /** all = 全局可调度。anthropic / openai 必须带 allowed_vms。 */
  group_type?: 'all' | 'anthropic' | 'openai' | 'gemini'
  allowed_vms?: string[]
  /** 新版统一分组池绑定字段（兼容旧 vm_pool_id / vm_pool_name）。 */
  pool_binding_mode?: 'strict_pool' | 'legacy_scope' | ImagePoolBindingMode
  default_pool_id?: string | null
  default_pool_name?: string | null
  allowed_pool_ids?: string[]
  vm_pool_id?: string | null
  vm_pool_name?: string | null
  /** 允许的模型（按客户端请求里的名字精确匹配，不分大小写）。空 = 不限。 */
  allowed_models?: string[]
}

export type VmPool = {
  id: string
  name: string
  enabled: boolean
  vm_ids: string[]
}

export type ApiKeysPayload = {
  keys?: ApiKeyItem[]
  total?: number
  active?: number
  /** 创建时不填并发所用的系统默认值。 */
  default_key_concurrency?: number
}

export type KeyUsageStats = {
  days: number
  since: string | null
  history: VmUsageStatsDay[]
  models: VmUsageStatsRank[]
  vms: VmUsageStatsRank[]
}

export type KeyStatsPayload = {
  item?: ApiKeyItem
  usage_stats?: KeyUsageStats | null
}
