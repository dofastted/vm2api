import { keepPreviousData, queryOptions } from '@tanstack/react-query'
import type {
  BackupConfigPayload,
  BackupsPayload,
  NotifyDeliveriesPayload,
  NotifyEfficiencyPayload,
  NotifyStatus,
} from '@/types/panel-routing'
import { api } from '@/lib/api'
import type { GoogleAiPlanStatusResponse } from './google-ai-plan-section'
import type { RoutingReceipt } from './settings-model'

export type ChangelogEntry = {
  version: string
  tag: string | null
  date: string | null
  heading: string
  title: string
  body: string
  bullets: string[]
  needs_wrap_cli_sync: boolean
}

export type ReleaseStatus = {
  current: string
  current_tag: string
  latest: string | null
  latest_tag: string | null
  update_available: boolean | null
  check_status: 'ok' | 'failed'
  html_url: string
  published_at: string | null
  name: string | null
  notes: string
  changelog: ChangelogEntry[]
  needs_wrap_cli_sync: boolean
  db_engine?: string
  upgrade_command: string
  check_command: string
  repo: string
  source_error?: string | null
  started?: boolean
  target?: string
  command?: string
  message?: string
  maintenance?: {
    mode: 'off' | 'manual' | 'upgrade'
    lease_expired?: boolean
    in_flight: number
    busy_slots: string[]
    timed_out: boolean
    message: string
    bluegreen?: boolean
  }
  upgrade?: {
    state: 'running' | 'succeeded' | 'failed'
    target: string
    exit_code: number | null
    log_command: string
  }
}

export type ChangelogPayload = {
  current: string
  current_tag: string
  entries: ChangelogEntry[]
}

export function routingQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'routing'] as const,
    queryFn: () => api<Record<string, unknown>>('/api/panel/routing'),
  })
}

export const ACCOUNT_KEYS = [
  ['panel', 'vms'],
  ['panel', 'vm'],
  ['panel', 'gemini-environments'],
  ['panel', 'gemini-stats'],
] as const

export function updatePanelRouting(body: Record<string, unknown>) {
  return api<RoutingReceipt>('/api/panel/routing', {
    method: 'PUT',
    body: JSON.stringify(body),
  })
}

export function notifyQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'notify'] as const,
    queryFn: () => api<NotifyStatus>('/api/panel/notify'),
  })
}

export function notifyEfficiencyQueryOptions(
  range: '24h' | '7d' | '30d' = '24h'
) {
  return queryOptions({
    queryKey: ['panel', 'notify', 'efficiency', range] as const,
    queryFn: () =>
      api<NotifyEfficiencyPayload>(
        `/api/panel/notify/efficiency?range=${encodeURIComponent(range)}`
      ),
    placeholderData: keepPreviousData,
  })
}

export function notifyDeliveriesQueryOptions(
  params: {
    decision?: string
    category?: string
    channel?: string
    limit?: number
    cursor?: string
  } = {}
) {
  return queryOptions({
    queryKey: ['panel', 'notify', 'deliveries', params] as const,
    queryFn: () => {
      const qs = new URLSearchParams()
      if (params.decision) qs.set('decision', params.decision)
      if (params.category) qs.set('category', params.category)
      if (params.channel) qs.set('channel', params.channel)
      if (params.limit) qs.set('limit', String(params.limit))
      if (params.cursor) qs.set('cursor', params.cursor)
      const suffix = qs.toString() ? `?${qs.toString()}` : ''
      return api<NotifyDeliveriesPayload>(
        `/api/panel/notify/deliveries${suffix}`
      )
    },
    placeholderData: keepPreviousData,
  })
}

export function backupsQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'backups'] as const,
    queryFn: () => api<BackupsPayload>('/api/panel/backups'),
  })
}

export function backupConfigQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'backups-config'] as const,
    queryFn: () => api<BackupConfigPayload>('/api/panel/backups/config'),
  })
}

export function fetchVersionStatus(opts?: { refresh?: boolean }) {
  return api<ReleaseStatus>(
    opts?.refresh ? '/api/panel/version?refresh=1' : '/api/panel/version'
  )
}

export function versionQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'version'] as const,
    queryFn: () => fetchVersionStatus(),
    staleTime: 60_000,
  })
}

export function changelogQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'changelog'] as const,
    queryFn: () => api<ChangelogPayload>('/api/panel/changelog'),
    staleTime: 60_000,
  })
}

export type HealthProbePlatform = 'anthropic' | 'openai' | 'google'

export type HealthCatalogModel = {
  id: string
  label: string
  family?: string
  online?: boolean
  probe_id?: string
}

export type HealthModelSnapshotView = {
  ok: boolean
  at: string | null
  stale: boolean
  vm_id: string | null
  model: string | null
  message_id?: string | null
  text?: string | null
  status?: number
  error: string | null
  last_error?: string | null
  last_failed_at?: string | null
  duration_ms?: number | null
  age_ms: number | null
  next_at?: string | null
  cache_ttl_sec?: number
}

export type HealthSnapshotView = HealthModelSnapshotView & {
  platform?: HealthProbePlatform
  enabled?: boolean
  realtime_probe?: boolean
  cache_default_enabled?: boolean
  all_models?: boolean
  probing?: boolean
  total_models?: number
  ok_models?: number
  failed_models?: number
  stale_models?: number
  models?: HealthModelSnapshotView[]
}

export type HealthProbePayload = {
  config: Record<string, unknown>
  snapshot: HealthSnapshotView | null
  snapshots: {
    anthropic: HealthSnapshotView
    openai: HealthSnapshotView
    google?: HealthSnapshotView
    gemini?: HealthSnapshotView
  } | null
  catalog?: Partial<Record<HealthProbePlatform, HealthCatalogModel[]>>
}

export function healthProbeQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'health-probe'] as const,
    queryFn: () => api<HealthProbePayload>('/api/panel/health-probe'),
    refetchInterval: 30_000,
    refetchIntervalInBackground: false,
  })
}

export function runHealthProbe(
  platform: 'all' | HealthProbePlatform | 'gemini' = 'all',
  model?: string
) {
  return api<HealthProbePayload>('/api/panel/health-probe', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      platform,
      ...(model ? { model } : {}),
    }),
  })
}

export type OutboundProfile = {
  preset: string
  cli_version: string
  user_agent: string
  cc_entrypoint: string
  anthropic_beta: string
  beta_sample_model: string
}

export function outboundProfileQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'outbound-profile'] as const,
    queryFn: () =>
      api<{ profile: OutboundProfile }>('/api/panel/outbound-profile'),
  })
}

export type ClientReleaseChannelStatus = {
  latest: string | null
  previous: string | null
  effective_required: string | null
  embedded_floor?: string | null
  embedded_cli_floor?: string | null
  in_grace_window: boolean
  pub_date?: string | null
  source: string | null
  fetched_at: string | null
  last_error: string | null
}

export type ClientReleasesPayload = {
  config: Record<string, unknown>
  claude_cli: ClientReleaseChannelStatus
  claude_desktop: ClientReleaseChannelStatus
}

export function clientReleasesQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'client-releases'] as const,
    queryFn: () => api<ClientReleasesPayload>('/api/panel/client-releases'),
  })
}

export function refreshClientReleases() {
  return api<ClientReleasesPayload>('/api/panel/client-releases/refresh', {
    method: 'POST',
  })
}

export type GeminiShmRingStats = {
  requests_total: number
  responses_total: number
  request_bytes_total: number
  response_bytes_total: number
  crc_errors_total: number
  backpressure_waits_total: number
}

export type GeminiDaemonShardView = {
  shard_id: string
  kind: 'shard' | 'per_account'
  alive: boolean
  ready: boolean
  pid: number | null
  capacity: number
  account_count: number
  account_ids: string[]
  active_slots: number | null
  idle_slots: number | null
  total_slots: number | null
  circuit_open_accounts: number
  shm_enabled: boolean
  shm_ring_stats: GeminiShmRingStats | null
  fault_isolated: boolean
  restart_count: number
}

export type GeminiDaemonStatus = {
  available: boolean
  host_error?: string
  host_message?: string
  mode?: 'sharded' | 'per_account'
  accounts_per_daemon?: number
  daemon_fault_isolation?: boolean
  planned_shards?: number
  authorized_oauth_accounts?: number
  total_accounts?: number
  total_active_slots?: number | null
  total_idle_slots?: number | null
  shm_ring_stats?: GeminiShmRingStats | null
  shards: GeminiDaemonShardView[]
}

export function geminiDaemonStatusQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'gemini', 'daemon-status'] as const,
    queryFn: () => api<GeminiDaemonStatus>('/api/panel/gemini/daemon-status'),
    refetchInterval: 15_000,
    refetchIntervalInBackground: false,
  })
}

export type GeminiConfig = {
  ok?: boolean
  telemetry_enabled: boolean
}

export const GEMINI_CONFIG_KEY = ['panel', 'gemini', 'config'] as const

export function geminiConfigQueryOptions() {
  return queryOptions({
    queryKey: GEMINI_CONFIG_KEY,
    queryFn: () => api<GeminiConfig>('/api/panel/gemini/config'),
  })
}

export function patchGeminiConfig(telemetry_enabled: boolean) {
  return api<GeminiConfig>('/api/panel/gemini/config', {
    method: 'PATCH',
    body: JSON.stringify({ telemetry_enabled }),
  })
}

export const GOOGLE_AI_PLAN_STATUS_KEY = [
  'panel',
  'gemini',
  'google-ai-plan',
  'status',
] as const

export function googleAiPlanStatusQueryOptions() {
  return {
    queryKey: GOOGLE_AI_PLAN_STATUS_KEY,
    queryFn: ({ signal }: { signal: AbortSignal }) =>
      api<GoogleAiPlanStatusResponse>(
        '/api/panel/gemini/google-ai-plan/status',
        {
          signal,
        }
      ),
    retry: false,
    staleTime: 10_000,
  }
}
