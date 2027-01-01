import type { AuthScheme } from './panel-vm'

export type ApiKeyEntry = {
  id: string
  // SECURITY: plaintext only in POST create/append response; never put in title/console/toast.
  api_key: string
  key_suffix?: string
  proxy_url?: string
  proxy_id?: string
  disabled?: boolean
  cooldown_until?: number | string | null
}

export type ApiModelEntry = {
  id?: string
  name: string
  alias: string
  image?: boolean
  thinking?: { levels: string[] }
}

export type ApiEndpointPreset = {
  kind: string
  label: string
  base_url: string
  protocol: string
}

export type ApiEndpointAuthScheme = AuthScheme | 'x_goog_api_key'

export type ApiEndpoint = {
  id: string
  name?: string
  base_url?: string
  prefix?: string
  priority?: number
  max_concurrency?: number
  disabled?: boolean
  disable_cooling?: boolean
  kind?: 'claude' | 'openai' | 'gemini' | 'custom'
  protocol?: 'anthropic' | 'openai' | 'gemini'
  risk_review_enabled?: boolean
  body_policy?: 'persona' | 'caller'
  auth_scheme?: ApiEndpointAuthScheme
  headers?: Record<string, string>
  api_key_entries?: ApiKeyEntry[]
  models?: ApiModelEntry[]
}

export type ApiEndpointsPayload = {
  items?: ApiEndpoint[]
  presets?: ApiEndpointPreset[]
}
