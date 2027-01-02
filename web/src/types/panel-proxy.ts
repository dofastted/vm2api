import type { VmProxySnap } from './panel-vm'

export type ProxySeats = { used: number | null; limit: number }
export type ProxyPlatform = 'claude' | 'codex' | 'gemini'
export type ProxyBindingInfo = {
  seats?: { claude_codex: ProxySeats; gemini: ProxySeats }
  eligibility?: Record<
    ProxyPlatform,
    { selectable: boolean; reason: string | null }
  >
}

export type ProxyPoolRow = VmProxySnap &
  ProxyBindingInfo & {
    owner_user_id?: string | null
    bound_codex_vm_ids?: string[]
    bound_claude_count?: number
    bound_codex_count?: number
  }

export type ProxyPoolPayload = {
  proxies?: ProxyPoolRow[]
  totals?: Record<string, unknown>
  config?: {
    bind_limit?: number | null
    degraded_pool_ids?: string[]
    [key: string]: unknown
  }
  error?: string
}
