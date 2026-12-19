import type { VmProxySnap } from './panel-vm'

export type ProxyPoolPayload = {
  proxies?: VmProxySnap[]
  totals?: Record<string, unknown>
  config?: {
    bind_limit_gemini?: number | null
    [key: string]: unknown
  }
  error?: string
}
