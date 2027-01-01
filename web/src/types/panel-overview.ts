import type { HostMemoryPressure } from './panel-cluster'
import type { ErrorCollection } from './panel-logs'
import type { Vm } from './panel-vm'

export type HostStats = {
  cpu_count?: number
  load1?: number
  load5?: number
  load15?: number
  cpu_pct?: number
  mem_total?: number
  mem_free?: number
  mem_used?: number
  mem_pct?: number
  rss?: number
  uptime?: number
  proc_uptime?: number
  memory_pressure?: HostMemoryPressure | null
}

export type OpsModelRow = {
  model?: string
  requests?: number
  errors?: number
  ttft_samples?: number
  avg_first_token_ms?: number | null
  avg_duration_ms?: number | null
}

type LatencySummary = {
  samples?: number
  p50_ms?: number | null
  p90_ms?: number | null
  p95_ms?: number | null
  p99_ms?: number | null
  avg_ms?: number | null
  max_ms?: number | null
}

export type OpsWindow = {
  since?: string | null
  requests?: number
  success?: number
  errors?: number
  sla?: number
  error_rate?: number
  status_429?: number
  status_503?: number
  status_529?: number
  stream_requests?: number
  input_tokens?: number
  output_tokens?: number
  cache_read_tokens?: number
  cache_creation_tokens?: number
  total_cost?: number
  cache_hit_rate?: number | null
  sticky?: { selections?: number; hits?: number; rate?: number | null } | null
  qps?: { current?: number; peak?: number; avg?: number }
  tps?: { current?: number; peak?: number; avg?: number }
  duration?: LatencySummary
  ttft?: LatencySummary
  by_model?: OpsModelRow[]
  error_collection?: ErrorCollection | null
}

export type StatsBucket = {
  bucket: string
  requests?: number
  errors?: number
  input_tokens?: number
  output_tokens?: number
  cache_read_tokens?: number
  cache_creation_tokens?: number
  total_cost?: number
  avg_duration_ms?: number | null
  avg_first_token_ms?: number | null
}

export type RequestLogStats = {
  buckets?: StatsBucket[]
  window?: OpsWindow
  muted_error_classes?: string[]
  totals?: Record<string, unknown>
}

export type Dashboard = {
  vms?: Vm[]
  summary?: Record<string, unknown>
  health?: { base_url?: string }
  host?: HostStats
  ops?: OpsWindow | null
  muted_error_classes?: string[]
  billing?: {
    today?: { total_cost?: number }
    total?: { total_cost?: number }
  } | null
  error?: string
}
