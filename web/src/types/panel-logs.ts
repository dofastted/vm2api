export type RequestLogLiveMeta = {
  phase?: string
  attempt_count?: number
  started_at?: number
  ttft_ms?: number | null
  vm_id?: string | null
  account_id?: string | null
  active_provider?: string | null
}

export type RequestLogItem = {
  request_id?: string
  id?: string
  ts?: string
  created_at?: string
  status?: number | string
  in_flight?: boolean
  _live?: RequestLogLiveMeta | null
  model?: string
  requested_model?: string
  upstream_model?: string
  model_mismatch?: number | boolean | null
  input_tokens?: number
  output_tokens?: number
  cache_read_tokens?: number
  cache_creation_tokens?: number | null
  first_token_ms?: number
  first_byte_ms?: number | null
  generation_ms?: number | null
  stop_reason?: string
  error_class?: string
  error_label?: string
  error_owner?: ErrorOwner
  error_code?: string
  error_message?: string
  upstream_type?: string | null
  error_details?: Record<string, string | number | boolean> | null
  vm_id?: string
  duration_ms?: number
  attempt_count?: number
  account_id?: string
  upstream_status?: number | string
  protocol?: string
  stream?: boolean | number
  total_cost?: number
  actual_cost?: number
  rate_multiplier?: number
  // SECURITY: unmasked attacker-controlled key; must pass maskPresentedKey(), never render in title/copy/console/toast.
  api_key_presented?: string | null
  ip?: string
  response?: DebugResponseCapture | null
  outbound_headers?: Record<string, unknown> | null
  outbound_headers_source?: 'cli_final' | 'unavailable' | null
  worker_envelope_headers?: Record<string, unknown> | null
  _truncated?: boolean
  _original_bytes?: number
  _max_bytes?: number
  preview?: string
  [key: string]: unknown
}

export type DebugResponseCapture = {
  status: number | null
  headers: Record<string, unknown> | null
  body: unknown
  bytes: number
  truncated: boolean
}

export type ErrorOwner = 'client' | 'provider' | 'platform'

export type ErrorClassBucket = {
  id: string
  label: string
  owner: ErrorOwner
  count: number
}

export type ErrorCodeBucket = {
  error_class: string
  error_label: string
  error_owner: ErrorOwner
  error_code: string
  count: number
  last_ts?: string | null
  last_message?: string | null
  last_status?: number | null
  last_model?: string | null
  last_vm_id?: string | null
  last_vm_code?: string | null
  last_display_vm_code?: string | null
  top_vms?: Array<{
    vm_id: string
    vm_code?: string | null
    count: number
  }>
}

export type IngressHit = {
  api_key_presented: string
  ip: string
  count: number
  last_ts?: string | null
  error_code?: string | null
}

export type ErrorCollection = {
  total?: number
  by_class?: ErrorClassBucket[]
  by_code?: ErrorCodeBucket[]
  recent?: RequestLogItem[]
  ingress_hits?: IngressHit[]
}

export type RequestLogDetailPayload = {
  item?: RequestLogItem
}
