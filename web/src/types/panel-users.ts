import type { PanelRole } from './panel-auth'

export type PanelUser = {
  id: string
  username: string
  role: PanelRole
  enabled: boolean
  vm_create_quota?: number
  /** 该用户所有 Key 的在途请求合计上限；管理员不受限。 */
  concurrency?: number
  /** 该账号是否已开启两步验证（只读，管理员可重置）。 */
  two_factor?: boolean
  created_at?: string
  last_login_at?: string
}

export type PanelUsersPayload = {
  items?: PanelUser[]
}

/** A VM or owned Gemini environment inside a row of `GET /api/panel/users/vms`. */
export type UserVmEntry = {
  kind: 'vm' | 'gemini'
  id: string
  name?: string
  email?: string | null
  platform?: string | null
  status?: string
  schedulable?: boolean
  has_token?: boolean
  origin?: string
  account_tier?: string | null
  account_tier_source?: string | null
  subscription_type?: string | null
  verified_subscription?: {
    subscription_type: string
    rate_limit_tier?: string | null
    seat_tier?: string | null
  } | null
  rate_limit_tier?: string | null
  plan_type?: string | null
  chatgpt_plan_type?: string | null
}

/** One user and every VM they own. `missing_user`: owner id no longer exists; `platform`: unowned VMs. */
export type UserVmRow = {
  user_id: string
  username: string | null
  role?: PanelRole
  enabled?: boolean
  missing_user?: boolean
  platform?: boolean
  vm_count: number
  vms: UserVmEntry[]
}

/** `GET /api/panel/users/vms`: paged by user. */
export type UserVmDirectoryPayload = {
  items: UserVmRow[]
  total: number
  total_vms: number
  limit: number
  offset: number
}
