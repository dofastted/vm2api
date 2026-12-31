import type { VmUsageStatsDay, VmUsageStatsRank } from '@/types/panel-vm'

export type ImageBilling =
  | { mode: 'actual' }
  | {
      mode: 'per_image' | 'per_request'
      unit_price_usd?: number
      model_prices_usd?: Record<string, number>
    }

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

export type KeyScopeConversion = KeyScopeChange & {
  access_mode: KeyAccessMode
  platforms: KeyPlatform[]
  allowed_pool_ids: string[]
  default_pool_id: string | null
  requires_selection: boolean
  equivalent: boolean
  reason: KeyConversionReason | null
}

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
  pools: {
    id: string
    account_count: number
    channel_count: number
    accounts_extra: number
    channels_extra: number
  }[]
  change: KeyScopeChange | null
}

export type ApiKeyItem = {
  key_mode?: 'standard' | 'image_only'
  access_mode?: KeyAccessMode | null
  platforms?: KeyPlatform[] | null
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
  prefix?: string
  key_prefix?: string
  key_suffix?: string
  // SECURITY: plaintext only in create/reveal/rotate response; never render in list/title/toast/console.
  key?: string
  revealable?: boolean
  status?: string
  category?: 'oauth' | 'api' | 'all'
  api_endpoint_id?: string | null
  permission_tier?: 'platform' | 'tenant' | 'resource'
  owner_id?: string | null
  allowed_endpoints?: string[]
  allowed_gemini_envs?: string[]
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
  group_type?: 'all' | 'anthropic' | 'openai' | 'gemini'
  allowed_vms?: string[]
  pool_binding_mode?: 'strict_pool' | 'legacy_scope' | ImagePoolBindingMode
  default_pool_id?: string | null
  default_pool_name?: string | null
  allowed_pool_ids?: string[]
  vm_pool_id?: string | null
  vm_pool_name?: string | null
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
