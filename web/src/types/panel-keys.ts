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

export type ApiKeyItem = {
  key_mode?: 'standard' | 'image_only'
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
