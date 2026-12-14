import { useEffect, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import type { PoolStrategy } from '@/types/panel-routing'
import {
  Cpu,
  Fingerprint,
  Gauge,
  Layers,
  Plus,
  RefreshCw,
  RotateCcw,
  ShieldAlert,
  ShieldBan,
  ShieldCheck,
  Sparkles,
  Wrench,
  X,
} from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { fmtDuration } from '@/lib/format'
import { GEMINI_MAINTENANCE_SECTION_ID } from '@/lib/gemini-recovery'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { SettingRow } from '@/components/setting-row'
import { geminiInventoryOptions } from '@/features/import/gemini-environments'
import { GEMINI_INVENTORY_KEY } from '@/features/import/gemini-operations'
import { GoogleAiPlanConfigSection } from './google-ai-plan-section'
import {
  GEMINI_CONFIG_KEY,
  geminiConfigQueryOptions,
  geminiDaemonStatusQueryOptions,
  patchGeminiConfig,
  type GeminiConfig,
  type GeminiDaemonStatus,
} from './queries'
import { normalizePoolStrategy } from './routing-draft'
import {
  ChipGroup,
  PaneSection,
  SliderSetting,
  StepperSetting,
} from './scheduler-controls'

type Block = Record<string, unknown>
type Strategy = PoolStrategy
type GeminiProtocolMode = 'native' | 'convert' | 'reject'
export type GeminiPerformanceTier = 'low' | 'medium' | 'high'

export const GEMINI_PERFORMANCE_TIERS: readonly {
  id: GeminiPerformanceTier
  title: string
  desc: string
  shm: {
    require_shm: true
    request_mb: number
    response_mb: number
  }
}[] = [
  {
    id: 'low',
    title: '初',
    desc: '轻量内存占用，适合常规请求与内存偏紧的宿主机。',
    shm: { require_shm: true, request_mb: 2, response_mb: 8 },
  },
  {
    id: 'medium',
    title: '中',
    desc: '性能与内存均衡，适合绝大多数并发与流式场景。',
    shm: { require_shm: true, request_mb: 16, response_mb: 16 },
  },
  {
    id: 'high',
    title: '高',
    desc: '大吞吐缓冲，适合高并发、大上下文与长流式输出场景。',
    shm: { require_shm: true, request_mb: 16, response_mb: 64 },
  },
]

export function resolveGeminiPerformanceTier(shm: {
  require_shm?: boolean
  request_mb: number
  response_mb: number
}): GeminiPerformanceTier | null {
  if (shm.require_shm === false) return null
  const matched = GEMINI_PERFORMANCE_TIERS.find(
    (tier) =>
      tier.shm.request_mb === shm.request_mb &&
      tier.shm.response_mb === shm.response_mb
  )
  return matched?.id ?? null
}

export function resolveGeminiProtocolPatch(
  existing: Block,
  defaultMode: 'native' | 'convert',
  enabled: boolean
): Block {
  const rawMode = existing.mode
  const mode: GeminiProtocolMode =
    rawMode === 'native' || rawMode === 'convert'
      ? rawMode
      : rawMode === 'reject' && !enabled
        ? 'reject'
        : defaultMode
  return {
    ...existing,
    mode,
    enabled,
  }
}

export function normalizeUsageProbeIntervalSecs(
  raw: number | string,
  fallback = GEMINI_DEFAULTS.pool.usage_probe_interval_secs
): number {
  const n = Number(raw)
  if (!Number.isFinite(n)) return fallback
  const rounded = Math.round(n)
  if (rounded <= 0) return 0
  return Math.min(3600, Math.max(15, rounded))
}

export function normalizeUsageProbeAccountIds(raw: unknown): string[] {
  if (!Array.isArray(raw)) return []
  const seen = new Set<string>()
  const out: string[] = []
  for (const item of raw) {
    const id = typeof item === 'string' ? item.trim() : ''
    if (!id || seen.has(id)) continue
    seen.add(id)
    out.push(id)
  }
  return out
}

export function toggleUsageProbeAccountId(
  current: readonly string[],
  accountId: string
): string[] {
  const id = accountId.trim()
  if (!id) return [...current]
  const list = normalizeUsageProbeAccountIds(current)
  return list.includes(id) ? list.filter((item) => item !== id) : [...list, id]
}

export const DEFAULT_GEMINI_SIDE_REQUEST_BLOCK_LIST: readonly string[] = [
  '/v1internal:writeTrajectoryAcls',
]
export const MAX_GEMINI_SIDE_REQUEST_BLOCK_LIST = 64
const MAX_GEMINI_SIDE_REQUEST_PATH_LEN = 256

export function validateSideRequestPath(raw: string): string | null {
  const trimmed = raw.trim()
  if (!trimmed) return '请输入以 / 开头的旁路路径'
  if (!trimmed.startsWith('/')) return '旁路路径必须以 / 开头'
  if (trimmed.length > MAX_GEMINI_SIDE_REQUEST_PATH_LEN) {
    return `旁路路径长度不能超过 ${MAX_GEMINI_SIDE_REQUEST_PATH_LEN} 个字符`
  }
  if (
    /\s/.test(trimmed) ||
    Array.from(trimmed).some((ch) => {
      const code = ch.charCodeAt(0)
      return code <= 0x1f || code === 0x7f
    })
  ) {
    return '旁路路径不能包含空白或控制字符'
  }
  if (trimmed === '/internal' || trimmed.startsWith('/internal/')) {
    return '不允许拦截 /internal/* 内部控制路径'
  }
  return null
}

export function normalizeSideRequestBlockList(raw: unknown): string[] {
  if (!Array.isArray(raw)) return [...DEFAULT_GEMINI_SIDE_REQUEST_BLOCK_LIST]
  const seen = new Set<string>()
  const out: string[] = []
  for (const item of raw) {
    if (typeof item !== 'string') continue
    if (validateSideRequestPath(item) !== null) continue
    const trimmed = item.trim()
    if (seen.has(trimmed)) continue
    seen.add(trimmed)
    out.push(trimmed)
    if (out.length >= MAX_GEMINI_SIDE_REQUEST_BLOCK_LIST) break
  }
  return out
}

export function addSideRequestPath(
  current: readonly string[],
  rawPath: string
): { next: string[]; error: string | null } {
  const list = normalizeSideRequestBlockList(current)
  const err = validateSideRequestPath(rawPath)
  if (err) return { next: list, error: err }
  const trimmed = rawPath.trim()
  if (list.includes(trimmed)) {
    return { next: list, error: '该旁路路径已在拦截列表中' }
  }
  if (list.length >= MAX_GEMINI_SIDE_REQUEST_BLOCK_LIST) {
    return {
      next: list,
      error: `最多可配置 ${MAX_GEMINI_SIDE_REQUEST_BLOCK_LIST} 条旁路拦截路径`,
    }
  }
  return { next: [...list, trimmed], error: null }
}

export function removeSideRequestPath(
  current: readonly string[],
  targetPath: string
): string[] {
  return normalizeSideRequestBlockList(current).filter(
    (item) => item !== targetPath
  )
}

export const GEMINI_DEFAULTS = {
  attach_native_side_requests: true,
  intercept_side_requests: true,
  side_request_block_list: [...DEFAULT_GEMINI_SIDE_REQUEST_BLOCK_LIST],
  pool: {
    strategy: 'balanced' as Strategy,
    accounts_per_daemon: 50,
    daemon_fault_isolation: true,
    max_concurrency_per_account: 10,
    max_sessions_per_account: 10,
    min_warm_slots: 1,
    session_idle_ttl_secs: 1800,
    max_queue: 32,
    queue_timeout_ms: 20_000,
    timeout_ms: 300_000,
    first_byte_timeout_ms: 90_000,
    idle_timeout_ms: 180_000,
    circuit_failure_threshold: 0,
    circuit_open_ms: 30_000,
    eligibility_probe_interval_secs: 180,
    account_check_interval_secs: 300,
    usage_probe_interval_secs: 60,
    usage_probe_concurrency: 2,
    usage_probe_timeout_ms: 20_000,
    usage_probe_account_ids: [] as string[],
  },
  sticky: {
    enabled: true,
    ttl_seconds: 1800,
  },
  failover: {
    max_account_switches: 3,
    quota_cooldown_ms: 60_000,
    unschedulable_on_502: false,
  },
  shm: {
    require_shm: true,
    request_mb: 16,
    response_mb: 16,
  },
}

const STRATEGIES: {
  id: Strategy
  title: string
  desc: string
}[] = [
  {
    id: 'balanced',
    title: '平衡',
    desc: '同优先级内按权重平衡分摊并发与配额消耗，兼顾稳定性与缓存命中；旧 round_robin 配置自动归入平衡。',
  },
  {
    id: 'fill',
    title: '填充',
    desc: '同优先级内优先按高权重填满已预热账号，减少空闲账号唤醒与冷切换。',
  },
  {
    id: 'cache_first',
    title: '缓存优先',
    desc: '同优先级内优先复用本机与会话缓存命中的账号，最大化 Prompt Cache 命中率；未命中或受限时按权重分配。',
  },
]

const PROTOCOL_ITEMS: {
  key: string
  label: string
  desc: string
  mode: 'native' | 'convert'
}[] = [
  {
    key: 'google.gemini',
    label: 'Google 原生 (/v1beta/models)',
    desc: '原生 Gemini generateContent / streamGenerateContent 入口。',
    mode: 'native',
  },
  {
    key: 'anthropic.messages',
    label: 'Anthropic Messages (/v1/messages)',
    desc: '将 Anthropic Messages 协议中的 Gemini 模型请求转换并调度至 Google / Antigravity 账号池。',
    mode: 'convert',
  },
  {
    key: 'openai.chat',
    label: 'OpenAI Chat (/v1/chat/completions)',
    desc: '兼容 OpenAI Chat Completions 客户端，将请求转换并调度至 Google / Antigravity 账号池。',
    mode: 'convert',
  },
  {
    key: 'openai.responses',
    label: 'OpenAI Responses (/v1/responses)',
    desc: '兼容 OpenAI Responses API 客户端，将请求转换并调度至 Google / Antigravity 账号池。',
    mode: 'convert',
  },
  {
    key: 'google.gemini.session',
    label: 'Gemini 会话 (/v1/gemini/sessions)',
    desc: '独立会话入口，支持多轮上下文粘性绑定与自动续接。',
    mode: 'native',
  },
]

function asBlock(value: unknown): Block {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? (value as Block)
    : {}
}

function numOf(source: Block, key: string, fallback: number): number {
  const n = Number(source[key] ?? fallback)
  return Number.isFinite(n) ? n : fallback
}

function fmtBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 B'
  if (bytes >= 1024 * 1024 * 1024)
    return `${(bytes / (1024 * 1024 * 1024)).toFixed(1)} GiB`
  if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(1)} KiB`
  return `${bytes} B`
}

function DaemonLivePanel({
  status,
  loading,
  onRefresh,
  onAction,
  actionPending,
}: {
  status: GeminiDaemonStatus | undefined
  loading: boolean
  onRefresh: () => void
  onAction: (payload: Record<string, unknown>) => void
  actionPending: boolean
}) {
  const available = status?.available === true
  const shards = status?.shards ?? []
  const shm = status?.shm_ring_stats ?? null

  return (
    <PaneSection
      icon={Cpu}
      title='CRAGGemini 守护进程与运行状态'
      desc='实时查看单进程分片托管的多账号运行状态、并发槽位水位与通道吞吐。'
      aside={
        <div className='flex items-center gap-1.5'>
          <Badge variant={available ? 'default' : 'secondary'}>
            {available
              ? status?.mode === 'sharded'
                ? `分片接管 · ${status?.accounts_per_daemon ?? 50}/进程`
                : '单账号隔离'
              : loading
                ? '读取中'
                : '宿主未连接'}
          </Badge>
          <Button
            type='button'
            size='sm'
            variant='outline'
            className='h-7 gap-1 px-2 text-xs'
            onClick={onRefresh}
            disabled={loading}
          >
            <RefreshCw className={cn('size-3', loading && 'animate-spin')} />
            刷新
          </Button>
          <Button
            type='button'
            size='sm'
            variant='ghost'
            className='h-7 gap-1 px-2 text-xs'
            asChild
          >
            <Link
              to='/settings/$tab'
              params={{ tab: 'gemini' }}
              hash={GEMINI_MAINTENANCE_SECTION_ID}
            >
              <Wrench className='size-3' />
              Gemini 维护
            </Link>
          </Button>
        </div>
      }
    >
      {!available ? (
        <div className='flex flex-wrap items-center justify-between gap-2 rounded-md border bg-muted/30 px-3 py-2.5 text-xs text-muted-foreground'>
          <span>
            {status?.host_message ||
              '未检测到在线的 Gemini 宿主机服务；下方配置仍可保存，宿主启动后自动生效。'}
          </span>
        </div>
      ) : (
        <div className='space-y-3'>
          <div className='grid grid-cols-2 gap-2.5 sm:grid-cols-4'>
            <div className='rounded-md border bg-muted/25 px-3 py-2'>
              <div className='text-[11px] text-muted-foreground'>
                活跃分片 / 规划
              </div>
              <div className='mt-0.5 text-sm font-semibold tabular-nums'>
                {shards.length} / {status?.planned_shards ?? 0}
              </div>
            </div>
            <div className='rounded-md border bg-muted/25 px-3 py-2'>
              <div className='text-[11px] text-muted-foreground'>
                接管账号 / 已授权
              </div>
              <div className='mt-0.5 text-sm font-semibold tabular-nums'>
                {status?.total_accounts ?? 0} /{' '}
                {status?.authorized_oauth_accounts ?? 0}
              </div>
            </div>
            <div className='rounded-md border bg-muted/25 px-3 py-2'>
              <div className='text-[11px] text-muted-foreground'>
                并发槽位 (活跃/空闲)
              </div>
              <div className='mt-0.5 text-sm font-semibold tabular-nums'>
                {status?.total_active_slots ?? '—'} /{' '}
                {status?.total_idle_slots ?? '—'}
              </div>
            </div>
            <div className='rounded-md border bg-muted/25 px-3 py-2'>
              <div className='text-[11px] text-muted-foreground'>
                通道请求 / 校验异常
              </div>
              <div className='mt-0.5 text-sm font-semibold tabular-nums'>
                {shm
                  ? `${shm.requests_total} / ${shm.crc_errors_total}`
                  : '待建立'}
              </div>
            </div>
          </div>

          {shm ? (
            <div className='flex flex-wrap items-center gap-x-4 gap-y-1 rounded-md border bg-muted/20 px-3 py-2 text-[11px] text-muted-foreground tabular-nums'>
              <span>通道入站：{fmtBytes(shm.request_bytes_total)}</span>
              <span>通道出站：{fmtBytes(shm.response_bytes_total)}</span>
              <span>响应帧：{shm.responses_total}</span>
              <span>背压等待：{shm.backpressure_waits_total}</span>
            </div>
          ) : null}

          {shards.length > 0 ? (
            <div className='divide-y rounded-md border'>
              {shards.map((shard) => (
                <div
                  key={shard.shard_id}
                  className='flex flex-wrap items-center justify-between gap-2 px-3 py-2 text-xs'
                >
                  <div className='flex flex-wrap items-center gap-2'>
                    <span className='font-mono font-medium'>
                      {shard.shard_id}
                    </span>
                    <Badge
                      variant={
                        shard.fault_isolated
                          ? 'destructive'
                          : shard.ready
                            ? 'secondary'
                            : 'outline'
                      }
                    >
                      {shard.fault_isolated
                        ? '已故障隔离'
                        : shard.ready
                          ? '就绪'
                          : shard.alive
                            ? '预热中'
                            : '已停止'}
                    </Badge>
                    <span className='text-muted-foreground tabular-nums'>
                      账号 {shard.account_count}/{shard.capacity} · 槽位{' '}
                      {shard.active_slots ?? '—'} 忙 / {shard.idle_slots ?? '—'}{' '}
                      闲
                      {shard.circuit_open_accounts > 0
                        ? ` · 熔断 ${shard.circuit_open_accounts}`
                        : ''}
                    </span>
                  </div>
                  {shard.kind === 'shard' ? (
                    <Button
                      type='button'
                      size='sm'
                      variant='ghost'
                      className='h-6 gap-1 px-2 text-[11px]'
                      disabled={actionPending}
                      onClick={() =>
                        onAction({
                          action: 'restart_shard',
                          shard_id: shard.shard_id,
                        })
                      }
                    >
                      <RotateCcw className='size-3' />
                      重启此分片
                    </Button>
                  ) : null}
                </div>
              ))}
            </div>
          ) : null}

          <div className='flex flex-wrap items-center justify-end gap-2'>
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='h-7 gap-1 px-2.5 text-xs'
              disabled={actionPending}
              onClick={() => onAction({ action: 'rebalance' })}
            >
              <Layers className='size-3' />
              重平衡分片
            </Button>
          </div>
        </div>
      )}
    </PaneSection>
  )
}

export function GeminiConfigPane({
  value,
  onChange,
  saving = false,
}: {
  value: Block
  onChange: (next: Block) => void
  saving?: boolean
}) {
  const qc = useQueryClient()
  const daemonQuery = useQuery(geminiDaemonStatusQueryOptions())
  const configQuery = useQuery(geminiConfigQueryOptions())
  const inventoryQuery = useQuery(geminiInventoryOptions())
  const daemonAction = useMutation({
    mutationFn: (payload: Record<string, unknown>) =>
      api('/api/panel/gemini/daemon-action', {
        method: 'POST',
        body: JSON.stringify(payload),
      }),
    onSuccess: async () => {
      toast.success('守护进程操作已执行')
      await qc.invalidateQueries({
        queryKey: geminiDaemonStatusQueryOptions().queryKey,
      })
    },
    onError: (err: Error) => toast.error(err.message || '操作失败'),
  })
  const telemetryMutation = useMutation({
    mutationFn: (telemetry_enabled: boolean) =>
      patchGeminiConfig(telemetry_enabled),
    onSuccess: async (data, telemetry_enabled) => {
      const nextEnabled =
        typeof data?.telemetry_enabled === 'boolean'
          ? data.telemetry_enabled
          : telemetry_enabled
      qc.setQueryData<GeminiConfig>(GEMINI_CONFIG_KEY, (prev) => ({
        default_platform: 'windows',
        fallback_geos: ['New York', 'Los Angeles', 'Oregon'],
        ...prev,
        ...data,
        telemetry_enabled: nextEnabled,
      }))
      toast.success(
        nextEnabled ? '已开启全局 Clearcut 遥测' : '已关闭全局 Clearcut 遥测'
      )
      await Promise.all([
        qc.invalidateQueries({ queryKey: GEMINI_CONFIG_KEY }),
        qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY }),
      ])
    },
    onError: (err: Error) =>
      toast.error(err.message || '更新全局 Clearcut 遥测配置失败'),
  })

  const globalTelemetryEnabled = configQuery.data?.telemetry_enabled ?? true
  const defaultPlatform =
    configQuery.data?.default_platform?.toLowerCase() === 'windows' ||
    !configQuery.data?.default_platform
      ? 'Windows'
      : configQuery.data.default_platform
  const fallbackGeos = configQuery.data?.fallback_geos?.length
    ? configQuery.data.fallback_geos
    : ['New York', 'Los Angeles', 'Oregon']

  const root = asBlock(value)
  const routeOn = root.enabled !== false
  const attachNativeSideRequests = root.attach_native_side_requests !== false
  const interceptSideRequests = root.intercept_side_requests !== false
  const sideRequestBlockList = Object.prototype.hasOwnProperty.call(
    root,
    'side_request_block_list'
  )
    ? normalizeSideRequestBlockList(root.side_request_block_list)
    : [...DEFAULT_GEMINI_SIDE_REQUEST_BLOCK_LIST]
  const sideRequestListIsDefault =
    sideRequestBlockList.length ===
      DEFAULT_GEMINI_SIDE_REQUEST_BLOCK_LIST.length &&
    sideRequestBlockList.every(
      (item, idx) => item === DEFAULT_GEMINI_SIDE_REQUEST_BLOCK_LIST[idx]
    )
  const [sidePathDraft, setSidePathDraft] = useState('')
  const [sidePathError, setSidePathError] = useState<string | null>(null)
  const protocols = asBlock(root.protocols)
  const pool = asBlock(root.pool)
  const sticky = asBlock(root.sticky)
  const failover = asBlock(root.failover)
  const shm = asBlock(root.shm)

  const strategy: Strategy = normalizePoolStrategy(pool.strategy)
  const accountsPerDaemon = numOf(
    pool,
    'accounts_per_daemon',
    GEMINI_DEFAULTS.pool.accounts_per_daemon
  )
  const daemonFaultIsolation = pool.daemon_fault_isolation !== false
  const maxConc = numOf(
    pool,
    'max_concurrency_per_account',
    GEMINI_DEFAULTS.pool.max_concurrency_per_account
  )
  const maxSessions = numOf(
    pool,
    'max_sessions_per_account',
    GEMINI_DEFAULTS.pool.max_sessions_per_account
  )
  const minWarm = Math.min(
    maxConc,
    numOf(pool, 'min_warm_slots', GEMINI_DEFAULTS.pool.min_warm_slots)
  )
  const eligibilityProbeInterval = numOf(
    pool,
    'eligibility_probe_interval_secs',
    GEMINI_DEFAULTS.pool.eligibility_probe_interval_secs
  )
  const accountCheckInterval = numOf(
    pool,
    'account_check_interval_secs',
    GEMINI_DEFAULTS.pool.account_check_interval_secs
  )
  const usageProbeInterval = normalizeUsageProbeIntervalSecs(
    numOf(
      pool,
      'usage_probe_interval_secs',
      GEMINI_DEFAULTS.pool.usage_probe_interval_secs
    )
  )
  const usageProbeAccountIds = normalizeUsageProbeAccountIds(
    pool.usage_probe_account_ids
  )
  const [usageIntervalDraft, setUsageIntervalDraft] = useState(() =>
    String(usageProbeInterval)
  )
  useEffect(() => {
    setUsageIntervalDraft(String(usageProbeInterval))
  }, [usageProbeInterval])
  const oauthAccounts = (
    Array.isArray(inventoryQuery.data?.environments)
      ? inventoryQuery.data.environments
      : []
  ).filter(
    (env) => env.auth_method === 'oauth' && env.auth_state === 'authorized'
  )
  const oauthAccountIdSet = new Set(oauthAccounts.map((env) => env.id))
  const orphanSelectedAccountIds = usageProbeAccountIds.filter(
    (id) => !oauthAccountIdSet.has(id)
  )
  const idleTtlSecs = numOf(
    pool,
    'session_idle_ttl_secs',
    GEMINI_DEFAULTS.pool.session_idle_ttl_secs
  )
  const maxQueue = numOf(pool, 'max_queue', GEMINI_DEFAULTS.pool.max_queue)
  const queueTimeoutMs = numOf(
    pool,
    'queue_timeout_ms',
    GEMINI_DEFAULTS.pool.queue_timeout_ms
  )
  const timeoutMs = numOf(pool, 'timeout_ms', GEMINI_DEFAULTS.pool.timeout_ms)
  const firstByteTimeoutMs = numOf(
    pool,
    'first_byte_timeout_ms',
    GEMINI_DEFAULTS.pool.first_byte_timeout_ms
  )
  const idleTimeoutMs = numOf(
    pool,
    'idle_timeout_ms',
    GEMINI_DEFAULTS.pool.idle_timeout_ms
  )
  const circuitThreshold = numOf(
    pool,
    'circuit_failure_threshold',
    GEMINI_DEFAULTS.pool.circuit_failure_threshold
  )
  const circuitOpenMs = numOf(
    pool,
    'circuit_open_ms',
    GEMINI_DEFAULTS.pool.circuit_open_ms
  )
  const stickyEnabled = sticky.enabled !== false
  const stickyTtlSecs = numOf(
    sticky,
    'ttl_seconds',
    GEMINI_DEFAULTS.sticky.ttl_seconds
  )
  const maxSwitches = numOf(
    failover,
    'max_account_switches',
    GEMINI_DEFAULTS.failover.max_account_switches
  )
  const quotaCooldownMs = numOf(
    failover,
    'quota_cooldown_ms',
    GEMINI_DEFAULTS.failover.quota_cooldown_ms
  )
  const unschedulableOn502 = failover.unschedulable_on_502 === true
  const shmRequire = shm.require_shm !== false
  const shmReqMb = numOf(shm, 'request_mb', GEMINI_DEFAULTS.shm.request_mb)
  const shmRespMb = numOf(shm, 'response_mb', GEMINI_DEFAULTS.shm.response_mb)
  const perfTier = resolveGeminiPerformanceTier({
    require_shm: shmRequire,
    request_mb: shmReqMb,
    response_mb: shmRespMb,
  })

  const update = (patch: Block) => onChange({ ...root, ...patch })
  const updatePool = (patch: Block) => {
    const nextPool = { ...pool, ...patch }
    if (
      typeof nextPool.max_concurrency_per_account === 'number' &&
      typeof nextPool.min_warm_slots === 'number' &&
      nextPool.min_warm_slots > nextPool.max_concurrency_per_account
    ) {
      nextPool.min_warm_slots = nextPool.max_concurrency_per_account
    }
    update({ pool: nextPool })
  }
  const updateSticky = (patch: Block) =>
    update({ sticky: { ...sticky, ...patch } })
  const updateFailover = (patch: Block) =>
    update({ failover: { ...failover, ...patch } })
  const updateShm = (patch: Block) => update({ shm: { ...shm, ...patch } })
  const setProtocol = (
    key: string,
    defaultMode: 'native' | 'convert',
    enabled: boolean
  ) =>
    update({
      protocols: {
        ...protocols,
        [key]: resolveGeminiProtocolPatch(
          asBlock(protocols[key]),
          defaultMode,
          enabled
        ),
      },
    })

  const handleAddSideRequestPath = () => {
    const res = addSideRequestPath(sideRequestBlockList, sidePathDraft)
    if (res.error) {
      setSidePathError(res.error)
      return
    }
    setSidePathDraft('')
    setSidePathError(null)
    update({ side_request_block_list: res.next })
  }

  return (
    <div className='space-y-4'>
      <DaemonLivePanel
        status={daemonQuery.data}
        loading={daemonQuery.isFetching}
        onRefresh={() => void daemonQuery.refetch()}
        onAction={(payload) => daemonAction.mutate(payload)}
        actionPending={daemonAction.isPending}
      />

      <GoogleAiPlanConfigSection />

      <PaneSection
        icon={Fingerprint}
        title='身份指纹与 Clearcut 遥测'
        desc='统一管理每账号独立原生电脑指纹与全局 Clearcut 遥测默认策略；开关变更立即保存并同步。'
        aside={
          <Badge variant={globalTelemetryEnabled ? 'default' : 'secondary'}>
            {globalTelemetryEnabled ? '全局开启' : '全局关闭'}
          </Badge>
        }
      >
        <div className='space-y-3'>
          <SettingRow
            label='Clearcut 遥测'
            desc='基于每账号独立原生 Windows 电脑指纹与 installation_id 聚合，可在单个账号单独覆写。'
          >
            <Switch
              id='gemini-global-telemetry'
              checked={globalTelemetryEnabled}
              disabled={telemetryMutation.isPending}
              onCheckedChange={(checked) => telemetryMutation.mutate(checked)}
              aria-label='全局 Clearcut 遥测'
            />
          </SettingRow>
          <div className='flex flex-wrap items-center gap-x-4 gap-y-1.5 rounded-md border bg-muted/20 px-3 py-2 text-xs text-muted-foreground'>
            <span>
              默认硬件平台：
              <span className='font-medium text-foreground'>
                {defaultPlatform}
              </span>
            </span>
            <span>
              缺省地理兜底：
              <span className='font-medium text-foreground'>
                {fallbackGeos.join(' · ')}
              </span>
            </span>
          </div>
          {configQuery.isError ? (
            <p role='status' className='text-xs text-muted-foreground'>
              未能读取实时遥测配置，当前按默认开启显示；切换开关后将尝试重新保存。
            </p>
          ) : null}
        </div>
      </PaneSection>

      <PaneSection
        icon={ShieldCheck}
        title='入口与协议准入'
        desc={
          routeOn
            ? '控制 Gemini 总开关及各协议入口是否允许调度至 CRAGGemini。'
            : '已关闭：所有 Gemini 公共入口返回 403（gemini_disabled），不消耗账号配额。'
        }
        aside={
          <Switch
            checked={routeOn}
            disabled={saving}
            onCheckedChange={(enabled) => update({ enabled })}
            aria-label='启用 Gemini 入口路由'
          />
        }
      >
        <div
          className={cn(
            'divide-y transition-opacity duration-200',
            !routeOn && 'opacity-55'
          )}
        >
          {PROTOCOL_ITEMS.map((item) => {
            const entry = asBlock(protocols[item.key])
            const activeMode: GeminiProtocolMode =
              entry.mode === 'native' ||
              entry.mode === 'convert' ||
              entry.mode === 'reject'
                ? entry.mode
                : item.mode
            const enabled = entry.enabled !== false && activeMode !== 'reject'
            return (
              <SettingRow key={item.key} label={item.label} desc={item.desc}>
                <div className='flex items-center gap-2'>
                  {activeMode !== item.mode ? (
                    <Badge variant='outline' className='font-mono text-[11px]'>
                      {activeMode}
                    </Badge>
                  ) : null}
                  <Switch
                    checked={enabled}
                    disabled={saving}
                    onCheckedChange={(checked) =>
                      setProtocol(item.key, item.mode, checked)
                    }
                    aria-label={item.label}
                  />
                </div>
              </SettingRow>
            )
          })}
          <SettingRow
            label='官方 Gemini 请求体透传'
            desc={
              root.official_passthrough !== false
                ? '开：经校验的原生 Google Gemini 请求体直接走官方透传链路（保留规范化与提示词安全处理）；非官方或跨协议请求自动走统一协议转换。'
                : '关：原生 Gemini 请求也统一经标准化协议转换处理，不直接透传原始请求体。'
            }
          >
            <Switch
              checked={root.official_passthrough !== false}
              disabled={saving}
              onCheckedChange={(official_passthrough) =>
                update({ official_passthrough })
              }
              aria-label='官方 Gemini 请求体透传'
            />
          </SettingRow>
        </div>
      </PaneSection>

      <PaneSection
        icon={ShieldBan}
        title='旁路请求拦截'
        desc='保存后热更新至支持相应功能的在线分片。旧内核沿用原有拦截策略。'
      >
        <div className='space-y-2'>
          <SettingRow
            label='附加完整原生旁路请求'
            desc='默认开启。执行完整的 Google / Antigravity 会话激活流程，启用云端工具 search_web、generate_image、原生标题和 Clearcut 遥测。宿主本地工具仍禁用。关闭后重新抑制原生标题和遥测，按每次请求的权限开放工具。'
          >
            <Switch
              data-testid='gemini-attach-native-side-requests-switch'
              checked={attachNativeSideRequests}
              disabled={saving}
              onCheckedChange={(attach_native_side_requests) =>
                update({ attach_native_side_requests })
              }
              aria-label='附加完整原生旁路请求'
            />
          </SettingRow>
          <details className='text-xs leading-5 text-muted-foreground'>
            <summary className='cursor-pointer'>查看原生会话激活顺序</summary>
            <p className='mt-1 font-mono wrap-anywhere'>
              userinfo → avatar（头像） → loadCodeAssist → fetchAdminControls →
              fetchUserInfo → fetchAvailableModels → retrieveUserQuotaSummary →
              listExperiments → fetchConfig
            </p>
          </details>
        </div>
        <SettingRow
          label='拦截旁路请求'
          desc={
            !interceptSideRequests
              ? '已关闭：CRAGGemini 不拦截旁路请求，所有路径按原样处理。'
              : attachNativeSideRequests
                ? '原生模式下暂停本地拦截，仍可编辑列表。关闭上方开关后，命中列表的请求将由本地直接返回 200 OK。'
                : 'CRAGGemini 对命中列表的非推理旁路请求在本地直接返回 200 OK（{"status":"ok"}），不再转发给上游。'
          }
        >
          <div className='flex items-center gap-2'>
            <Badge
              variant={
                interceptSideRequests && !attachNativeSideRequests
                  ? 'default'
                  : 'secondary'
              }
            >
              {!interceptSideRequests
                ? '已关闭'
                : attachNativeSideRequests
                  ? '已暂停'
                  : '已开启'}
            </Badge>
            <Switch
              id='gemini-intercept-side-requests'
              checked={interceptSideRequests}
              disabled={saving}
              onCheckedChange={(intercept_side_requests) =>
                update({ intercept_side_requests })
              }
              aria-label='拦截旁路请求'
            />
          </div>
        </SettingRow>
        <div
          className={cn(
            'space-y-3 transition-opacity duration-200',
            !interceptSideRequests && 'opacity-55'
          )}
        >
          <div className='flex flex-wrap items-center justify-between gap-2'>
            <div className='flex items-center gap-2'>
              <Label htmlFor='gemini-side-request-path' className='text-sm'>
                拦截路径列表
              </Label>
              <Badge variant='outline' className='font-mono text-[11px]'>
                {sideRequestBlockList.length} 条
              </Badge>
            </div>
            {!sideRequestListIsDefault ? (
              <Button
                type='button'
                size='sm'
                variant='ghost'
                className='h-7 cursor-pointer gap-1 px-2 text-xs text-muted-foreground'
                disabled={saving || !interceptSideRequests}
                onClick={() => {
                  setSidePathError(null)
                  update({
                    side_request_block_list: [
                      ...DEFAULT_GEMINI_SIDE_REQUEST_BLOCK_LIST,
                    ],
                  })
                }}
                title='恢复默认拦截路径列表'
              >
                <RotateCcw className='size-3' aria-hidden />
                恢复默认
              </Button>
            ) : null}
          </div>

          {sideRequestBlockList.length > 0 ? (
            <div
              role='list'
              aria-label='旁路请求拦截路径列表'
              className='flex flex-wrap gap-1.5'
            >
              {sideRequestBlockList.map((path) => (
                <span
                  key={path}
                  role='listitem'
                  className='inline-flex items-center gap-1 rounded-md border bg-muted/40 py-1 pr-1.5 pl-2.5 font-mono text-xs text-foreground'
                >
                  <span className='max-w-72 truncate'>{path}</span>
                  <button
                    type='button'
                    disabled={saving || !interceptSideRequests}
                    aria-label={`移除旁路拦截路径 ${path}`}
                    onClick={() => {
                      setSidePathError(null)
                      update({
                        side_request_block_list: removeSideRequestPath(
                          sideRequestBlockList,
                          path
                        ),
                      })
                    }}
                    className='inline-flex size-4 cursor-pointer items-center justify-center rounded-sm text-muted-foreground transition-colors hover:bg-destructive/15 hover:text-destructive focus-visible:ring-2 focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-50'
                  >
                    <X className='size-3' aria-hidden />
                  </button>
                </span>
              ))}
            </div>
          ) : (
            <p className='text-xs text-muted-foreground'>
              当前拦截列表为空，不会拦截任何旁路路径；可在下方添加路径或点击「恢复默认」。
            </p>
          )}

          <div className='flex flex-wrap items-center gap-2'>
            <Input
              id='gemini-side-request-path'
              aria-label='新增旁路拦截路径'
              placeholder='/v1internal:writeTrajectoryAcls'
              value={sidePathDraft}
              disabled={saving || !interceptSideRequests}
              className='h-8 max-w-sm font-mono text-xs'
              onChange={(event) => {
                setSidePathDraft(event.target.value)
                if (sidePathError) setSidePathError(null)
              }}
              onKeyDown={(event) => {
                if (event.key === 'Enter') {
                  event.preventDefault()
                  handleAddSideRequestPath()
                }
              }}
            />
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='h-8 cursor-pointer gap-1 px-2.5 text-xs'
              disabled={saving || !interceptSideRequests}
              onClick={handleAddSideRequestPath}
            >
              <Plus className='size-3.5' aria-hidden />
              添加路径
            </Button>
          </div>

          {sidePathError ? (
            <p role='status' className='text-xs text-destructive'>
              {sidePathError}
            </p>
          ) : (
            <p className='text-xs text-muted-foreground'>
              仅支持以 <code>/</code> 开头且不含空白的路径；禁止拦截{' '}
              <code>/internal/*</code> 内部控制接口。
            </p>
          )}
        </div>
      </PaneSection>

      <PaneSection
        icon={Sparkles}
        title='调度策略与粘性会话'
        desc='控制 Google / Antigravity 账号池的选号策略、会话粘性绑定与限流后行为；保存后热更新至在线 CRAGGemini 分片与网关调度器。'
      >
        <div
          role='radiogroup'
          aria-label='Gemini 调度策略'
          className='grid gap-3 sm:grid-cols-3'
        >
          {STRATEGIES.map((item) => {
            const selected = item.id === strategy
            return (
              <button
                key={item.id}
                type='button'
                role='radio'
                aria-checked={selected}
                disabled={saving}
                onClick={() => updatePool({ strategy: item.id })}
                className={cn(
                  'flex cursor-pointer flex-col gap-1.5 rounded-lg border p-3 text-left transition-colors duration-150 outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50 disabled:cursor-not-allowed disabled:opacity-50',
                  selected
                    ? 'border-primary bg-primary/5 ring-1 ring-primary/30'
                    : 'hover:border-primary/40 hover:bg-accent/40'
                )}
              >
                <div className='flex items-center justify-between gap-2'>
                  <span className='text-sm font-semibold'>{item.title}</span>
                  <span
                    aria-hidden
                    className={cn(
                      'grid size-4 place-items-center rounded-full border',
                      selected ? 'border-primary' : 'border-muted-foreground/40'
                    )}
                  >
                    {selected ? (
                      <span className='size-2 rounded-full bg-primary' />
                    ) : null}
                  </span>
                </div>
                <p className='text-xs leading-5 text-muted-foreground'>
                  {item.desc}
                </p>
              </button>
            )
          })}
        </div>

        <div className='divide-y border-t pt-3'>
          <SettingRow
            label='会话粘性绑定'
            desc='同一会话在保留期内优先回到原 Google 账号与对应并发槽位，提升 Prompt Cache 命中率与上下文连续性。'
          >
            <Switch
              checked={stickyEnabled}
              disabled={saving}
              onCheckedChange={(enabled) => updateSticky({ enabled })}
              aria-label='会话粘性绑定'
            />
          </SettingRow>
          <div className='pt-3'>
            <SliderSetting
              id='gemini-sticky-ttl'
              label='粘性保留时长'
              desc='超时未活跃后自动释放会话与账号的粘性绑定；设为 0 时不保留跨请求粘性绑定。'
              value={stickyTtlSecs}
              min={0}
              max={604800}
              step={60}
              format={(s) => (s === 0 ? '不保留' : fmtDuration(s * 1000))}
              fallback={GEMINI_DEFAULTS.sticky.ttl_seconds}
              presets={[300, 1800, 3600, 86400, 604800]}
              onChange={(ttl_seconds) => updateSticky({ ttl_seconds })}
            />
          </div>
        </div>
      </PaneSection>

      <PaneSection
        icon={Layers}
        title='单 CRAGGemini 多账号接管与并发'
        desc='每个 CRAGGemini 分片进程通过独立代理出口与隔离目录管理多个 Google 账号生命周期；按分片上限自动隔离故障域。'
      >
        <div className='space-y-4'>
          <div className='space-y-2'>
            <StepperSetting
              id='gemini-accounts-per-daemon'
              label='单 CRAGGemini 接管账号上限'
              desc='默认 50 账号/分片；超过上限自动分配新分片进程。设为 1 时退化为单账号独立守护进程隔离。'
              value={accountsPerDaemon}
              min={1}
              max={256}
              unit='个'
              fallback={GEMINI_DEFAULTS.pool.accounts_per_daemon}
              onChange={(accounts_per_daemon) =>
                updatePool({ accounts_per_daemon })
              }
            />
            <ChipGroup
              label='分片容量常用值'
              value={accountsPerDaemon}
              disabled={saving}
              options={[
                [1, '1 (单账号隔离)'],
                [10, '10'],
                [25, '25'],
                [50, '50 (推荐)'],
                [100, '100'],
              ]}
              onChange={(accounts_per_daemon) =>
                updatePool({ accounts_per_daemon })
              }
            />
          </div>

          <SettingRow
            label='分片故障域隔离与自动回退'
            desc='单个 CRAGGemini 分片异常或崩溃时仅隔离该分片并自动重启/回退，不影响同宿主其他分片账号。'
          >
            <Switch
              checked={daemonFaultIsolation}
              disabled={saving}
              onCheckedChange={(daemon_fault_isolation) =>
                updatePool({ daemon_fault_isolation })
              }
              aria-label='分片故障域隔离与自动回退'
            />
          </SettingRow>

          <div className='grid gap-4 border-t pt-4 sm:grid-cols-3'>
            <StepperSetting
              id='gemini-max-concurrency'
              label='API Key 默认并发槽位'
              desc='单个 Google API Key 模式可同时处理的最大并发请求槽位数（默认 20）；OAuth / Antigravity 由调度器固定为单账号 1 在途隔离。'
              value={maxConc}
              min={1}
              max={64}
              unit='并发'
              fallback={GEMINI_DEFAULTS.pool.max_concurrency_per_account}
              onChange={(max_concurrency_per_account) =>
                updatePool({ max_concurrency_per_account })
              }
            />
            <StepperSetting
              id='gemini-max-sessions'
              label='单账号默认会话上限'
              desc='单账号可同时保持粘性绑定的活跃会话上限（默认 20，最高 256，与并发槽位解耦以容纳长会话与工具挂起）。'
              value={maxSessions}
              min={1}
              max={256}
              unit='会话'
              fallback={GEMINI_DEFAULTS.pool.max_sessions_per_account}
              onChange={(max_sessions_per_account) =>
                updatePool({ max_sessions_per_account })
              }
            />
            <StepperSetting
              id='gemini-min-warm-slots'
              label='每账号最小常驻热槽'
              desc='预先保活的低延迟常驻槽位数，可降低首字等待延迟（不可超过单账号并发上限）。'
              value={minWarm}
              min={0}
              max={Math.min(16, maxConc)}
              unit='槽'
              fallback={GEMINI_DEFAULTS.pool.min_warm_slots}
              onChange={(min_warm_slots) => updatePool({ min_warm_slots })}
            />
          </div>

          <div className='grid gap-4 border-t pt-4 sm:grid-cols-2'>
            <StepperSetting
              id='gemini-max-queue'
              label='分片最大排队长度'
              desc='单账号并发槽位占满时可排队的请求数量（0 表示直接拒绝）。'
              value={maxQueue}
              min={0}
              max={64}
              unit='个'
              fallback={GEMINI_DEFAULTS.pool.max_queue}
              onChange={(max_queue) => updatePool({ max_queue })}
            />
            <StepperSetting
              id='gemini-idle-ttl'
              label='突发槽位空闲回收'
              desc='超出常驻热槽的突发并发槽位空闲超时后自动回收，释放内存资源（0 表示不回收）。'
              value={idleTtlSecs}
              min={0}
              max={86400}
              step={60}
              unit='秒'
              fallback={GEMINI_DEFAULTS.pool.session_idle_ttl_secs}
              onChange={(session_idle_ttl_secs) =>
                updatePool({
                  session_idle_ttl_secs:
                    session_idle_ttl_secs > 0 && session_idle_ttl_secs < 10
                      ? 10
                      : session_idle_ttl_secs,
                })
              }
            />
          </div>

          <div className='grid gap-4 border-t pt-4 sm:grid-cols-2'>
            <SliderSetting
              id='gemini-queue-timeout'
              label='排队等待超时'
              desc='账号并发槽位占满时，新请求在分片队列中的最大等待时长。'
              value={queueTimeoutMs}
              min={1000}
              max={600000}
              step={1000}
              format={fmtDuration}
              fallback={GEMINI_DEFAULTS.pool.queue_timeout_ms}
              presets={[3000, 10000, 30000, 60000, 180000]}
              onChange={(queue_timeout_ms) => updatePool({ queue_timeout_ms })}
            />
            <SliderSetting
              id='gemini-first-byte-timeout'
              label='首字节超时'
              desc='等待上游返回首个响应字节的最大容忍时间（含深度思考与 Prefill 阶段）。'
              value={firstByteTimeoutMs}
              min={5000}
              max={600000}
              step={5000}
              format={fmtDuration}
              fallback={GEMINI_DEFAULTS.pool.first_byte_timeout_ms}
              presets={[30000, 60000, 90000, 180000, 300000]}
              onChange={(first_byte_timeout_ms) =>
                updatePool({ first_byte_timeout_ms })
              }
            />
            <SliderSetting
              id='gemini-turn-timeout'
              label='单轮总超时'
              desc='单轮请求从进入通道到完成输出的最大端到端超时预算。'
              value={timeoutMs}
              min={10000}
              max={600000}
              step={10000}
              format={fmtDuration}
              fallback={GEMINI_DEFAULTS.pool.timeout_ms}
              presets={[60000, 120000, 300000, 600000]}
              onChange={(timeout_ms) => updatePool({ timeout_ms })}
            />
            <SliderSetting
              id='gemini-stream-idle-timeout'
              label='流式空闲超时'
              desc='持续流式输出过程中相邻数据块的最大允许静默间隔，超时后安全截断收尾。'
              value={idleTimeoutMs}
              min={5000}
              max={600000}
              step={5000}
              format={fmtDuration}
              fallback={GEMINI_DEFAULTS.pool.idle_timeout_ms}
              presets={[30000, 60000, 180000, 300000, 600000]}
              onChange={(idle_timeout_ms) => updatePool({ idle_timeout_ms })}
            />
          </div>
        </div>
      </PaneSection>

      <PaneSection
        icon={Gauge}
        title='CRAGGemini 性能配置'
        desc='按宿主机内存与并发负载选择运行性能等级，保存后应用到 CRAGGemini 数据通道。'
        aside={
          perfTier === null ? (
            <Badge variant='outline' className='font-mono text-xs'>
              {shmRequire
                ? `自定义 · ${shmReqMb} / ${shmRespMb} MiB`
                : `自定义 · 标准通道 (${shmReqMb} / ${shmRespMb} MiB)`}
            </Badge>
          ) : null
        }
      >
        <div
          role='radiogroup'
          aria-label='CRAGGemini 性能配置'
          className='grid gap-3 sm:grid-cols-3'
        >
          {GEMINI_PERFORMANCE_TIERS.map((tier) => {
            const selected = tier.id === perfTier
            return (
              <button
                key={tier.id}
                type='button'
                role='radio'
                aria-checked={selected}
                disabled={saving}
                onClick={() => {
                  if (!selected) updateShm({ ...tier.shm })
                }}
                className={cn(
                  'flex cursor-pointer flex-col gap-1.5 rounded-lg border p-3 text-left transition-colors duration-150 outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50 disabled:cursor-not-allowed disabled:opacity-50',
                  selected
                    ? 'border-primary bg-primary/5 ring-1 ring-primary/30'
                    : 'hover:border-primary/40 hover:bg-accent/40'
                )}
              >
                <div className='flex items-center justify-between gap-2'>
                  <div className='flex items-center gap-1.5'>
                    <span className='text-sm font-semibold'>{tier.title}</span>
                    <span className='font-mono text-[11px] text-muted-foreground'>
                      {tier.shm.request_mb}/{tier.shm.response_mb} MiB
                    </span>
                    {tier.id === 'medium' ? (
                      <Badge
                        variant='secondary'
                        className='h-4 px-1.5 text-[10px]'
                      >
                        默认
                      </Badge>
                    ) : null}
                  </div>
                  <span
                    aria-hidden
                    className={cn(
                      'grid size-4 place-items-center rounded-full border',
                      selected ? 'border-primary' : 'border-muted-foreground/40'
                    )}
                  >
                    {selected ? (
                      <span className='size-2 rounded-full bg-primary' />
                    ) : null}
                  </span>
                </div>
                <p className='text-xs leading-5 text-muted-foreground'>
                  {tier.desc}
                </p>
              </button>
            )
          })}
        </div>
      </PaneSection>

      <PaneSection
        icon={ShieldAlert}
        title='故障切号与熔断保护'
        desc='单账号遇到 400/403/429/5xx 或代理异常时自动触发冷却隔离并热切换至可用账号，保护同分片其余账号稳定。'
      >
        <div className='space-y-4'>
          <div className='grid gap-4 sm:grid-cols-2'>
            <StepperSetting
              id='gemini-max-switches'
              label='单次请求最大切号次数'
              desc='遇到 429 限流或账号/代理异常时，单次请求最多自动热切换候选账号的次数。'
              value={maxSwitches}
              min={0}
              max={20}
              unit='次'
              fallback={GEMINI_DEFAULTS.failover.max_account_switches}
              onChange={(max_account_switches) =>
                updateFailover({ max_account_switches })
              }
            />
            <StepperSetting
              id='gemini-circuit-threshold'
              label='分片内单账号熔断阈值'
              desc='单账号连续失败达到该次数后自动进入临时熔断隔离，避免向异常账号持续派发（0 表示关闭单账号熔断）。'
              value={circuitThreshold}
              min={0}
              max={20}
              unit='次'
              fallback={GEMINI_DEFAULTS.pool.circuit_failure_threshold}
              onChange={(circuit_failure_threshold) =>
                updatePool({ circuit_failure_threshold })
              }
            />
          </div>

          <div className='grid gap-4 border-t pt-4 sm:grid-cols-2'>
            <SliderSetting
              id='gemini-circuit-open'
              label='熔断冷却时长'
              desc='单账号触发连续失败熔断后的临时隔离时长，到期后自动放行探测恢复。'
              value={circuitOpenMs}
              min={1000}
              max={600000}
              step={1000}
              format={fmtDuration}
              fallback={GEMINI_DEFAULTS.pool.circuit_open_ms}
              presets={[15000, 30000, 60000, 300000]}
              onChange={(circuit_open_ms) => updatePool({ circuit_open_ms })}
            />
            <SliderSetting
              id='gemini-quota-cooldown'
              label='配额 429 冷却'
              desc='上游返回 429 配额耗尽或限流且未明确指定等待时长时的默认冷却时间。'
              value={quotaCooldownMs}
              min={5000}
              max={3600000}
              step={5000}
              format={fmtDuration}
              fallback={GEMINI_DEFAULTS.failover.quota_cooldown_ms}
              presets={[30000, 60000, 180000, 600000, 1800000]}
              onChange={(quota_cooldown_ms) =>
                updateFailover({ quota_cooldown_ms })
              }
            />
          </div>

          <div className='border-t pt-4'>
            <SettingRow
              label='502 自动打入不可调度'
              desc='默认关闭：遇到上游 502/520 等瞬态服务故障时直接热切号重试并进入短冷却，不会因偶发 502 永久摘除健康账号。'
            >
              <Switch
                id='gemini-unschedulable-502'
                checked={unschedulableOn502}
                disabled={saving}
                onCheckedChange={(unschedulable_on_502) =>
                  updateFailover({ unschedulable_on_502 })
                }
              />
            </SettingRow>
          </div>

          <div className='grid gap-4 border-t pt-4 sm:grid-cols-2'>
            <SliderSetting
              id='gemini-account-check-interval'
              label='账号定时状态检查间隔'
              desc='定期巡检所有已启用 Gemini 账号的凭证、资格与额度状态，自动刷新错误归因并在额度恢复时解除冷却（0 表示关闭）。'
              value={accountCheckInterval}
              min={0}
              max={3600}
              step={60}
              format={(s) => (s === 0 ? '关闭' : fmtDuration(s * 1000))}
              fallback={GEMINI_DEFAULTS.pool.account_check_interval_secs}
              presets={[60, 300, 600, 1800]}
              onChange={(account_check_interval_secs) =>
                updatePool({
                  account_check_interval_secs:
                    account_check_interval_secs > 0 &&
                    account_check_interval_secs < 60
                      ? 60
                      : account_check_interval_secs,
                })
              }
            />
            <SliderSetting
              id='gemini-eligibility-probe'
              label='资格警告定时探测间隔'
              desc='对标记 VALIDATION_REQUIRED 等上游受限状态的账号定期探测；一旦能够成功推理即自动清除警告并恢复调度（0 表示关闭定时探测）。'
              value={eligibilityProbeInterval}
              min={0}
              max={3600}
              step={30}
              format={(s) => (s === 0 ? '关闭' : fmtDuration(s * 1000))}
              fallback={GEMINI_DEFAULTS.pool.eligibility_probe_interval_secs}
              presets={[60, 180, 300, 900]}
              onChange={(eligibility_probe_interval_secs) =>
                updatePool({
                  eligibility_probe_interval_secs:
                    eligibility_probe_interval_secs > 0 &&
                    eligibility_probe_interval_secs < 30
                      ? 30
                      : eligibility_probe_interval_secs,
                })
              }
            />
          </div>

          <div className='space-y-4 border-t pt-4'>
            <div className='space-y-2.5'>
              <div className='flex flex-wrap items-start justify-between gap-3'>
                <div className='min-w-0 space-y-0.5'>
                  <Label htmlFor='gemini-usage-probe-interval'>
                    agy /usage 额度探测间隔
                  </Label>
                  <p className='text-xs leading-5 text-muted-foreground'>
                    通过隔离探测（<code>agy -p /usage</code>
                    ）实时获取 Google 账号官方剩余配额（5 小时 / 7
                    天窗口）作为调度基准；默认 60 秒，设为 0
                    关闭自动轮询，支持自定义 15–3600 秒。
                  </p>
                </div>
                <div className='flex shrink-0 items-center gap-1'>
                  {usageProbeInterval !==
                  GEMINI_DEFAULTS.pool.usage_probe_interval_secs ? (
                    <Button
                      type='button'
                      size='sm'
                      variant='ghost'
                      className='h-6 cursor-pointer gap-1 px-1.5 text-[11px] text-muted-foreground'
                      disabled={saving}
                      onClick={() =>
                        updatePool({
                          usage_probe_interval_secs:
                            GEMINI_DEFAULTS.pool.usage_probe_interval_secs,
                        })
                      }
                      title='恢复默认 60 秒'
                    >
                      <RotateCcw className='size-3' aria-hidden />
                      默认 1 分钟
                    </Button>
                  ) : null}
                  <span className='rounded-md bg-muted px-2 py-0.5 text-sm font-semibold tabular-nums'>
                    {usageProbeInterval === 0
                      ? '关闭'
                      : fmtDuration(usageProbeInterval * 1000)}
                  </span>
                </div>
              </div>

              <div className='flex flex-wrap items-center gap-3'>
                <ChipGroup
                  label='agy /usage 额度探测间隔常用值'
                  value={usageProbeInterval}
                  disabled={saving}
                  options={[
                    [0, '关闭 (0s)'],
                    [30, '30 秒'],
                    [60, '60 秒 (默认)'],
                    [120, '2 分钟'],
                    [300, '5 分钟'],
                  ]}
                  onChange={(usage_probe_interval_secs) =>
                    updatePool({ usage_probe_interval_secs })
                  }
                />
                <div className='flex items-center gap-1.5'>
                  <Label
                    htmlFor='gemini-usage-probe-interval'
                    className='text-xs text-muted-foreground'
                  >
                    自定义秒数
                  </Label>
                  <Input
                    id='gemini-usage-probe-interval'
                    aria-label='agy /usage 自定义探测间隔（秒）'
                    type='number'
                    min={0}
                    max={3600}
                    step={1}
                    disabled={saving}
                    value={usageIntervalDraft}
                    className='h-7 w-24 text-xs tabular-nums'
                    onChange={(event) => {
                      const raw = event.target.value
                      setUsageIntervalDraft(raw)
                      if (raw.trim() === '') return
                      const parsed = Number(raw)
                      if (
                        Number.isFinite(parsed) &&
                        (parsed === 0 || (parsed >= 15 && parsed <= 3600))
                      ) {
                        updatePool({
                          usage_probe_interval_secs: Math.round(parsed),
                        })
                      }
                    }}
                    onBlur={() => {
                      const next =
                        usageIntervalDraft.trim() === ''
                          ? GEMINI_DEFAULTS.pool.usage_probe_interval_secs
                          : normalizeUsageProbeIntervalSecs(usageIntervalDraft)
                      setUsageIntervalDraft(String(next))
                      if (next !== usageProbeInterval) {
                        updatePool({ usage_probe_interval_secs: next })
                      }
                    }}
                  />
                  <span className='text-xs text-muted-foreground'>秒</span>
                </div>
              </div>
            </div>

            <div className='space-y-2 border-t pt-3'>
              <div className='flex flex-wrap items-start justify-between gap-2'>
                <div className='min-w-0 space-y-0.5'>
                  <p className='text-sm font-medium'>指定轮询账号</p>
                  <p className='text-xs leading-5 text-muted-foreground'>
                    {usageProbeAccountIds.length === 0
                      ? '默认轮询全部已授权 OAuth 账号；点击下方账号可限定仅自动轮询指定账号。'
                      : `已指定 ${usageProbeAccountIds.length} 个账号，仅自动轮询选中账号。`}
                  </p>
                </div>
                {usageProbeAccountIds.length > 0 ? (
                  <Button
                    type='button'
                    size='sm'
                    variant='ghost'
                    className='h-6 cursor-pointer px-2 text-xs text-muted-foreground'
                    disabled={saving}
                    onClick={() => updatePool({ usage_probe_account_ids: [] })}
                  >
                    清空（恢复全部）
                  </Button>
                ) : null}
              </div>

              {oauthAccounts.length > 0 ||
              orphanSelectedAccountIds.length > 0 ? (
                <div
                  role='group'
                  aria-label='指定轮询账号'
                  className='flex flex-wrap gap-1.5'
                >
                  {oauthAccounts.map((env) => {
                    const selected = usageProbeAccountIds.includes(env.id)
                    const label = env.name || env.account?.email || env.id
                    const sub =
                      env.account?.email && env.account.email !== label
                        ? env.account.email
                        : null
                    return (
                      <button
                        key={env.id}
                        type='button'
                        aria-pressed={selected}
                        disabled={saving}
                        onClick={() =>
                          updatePool({
                            usage_probe_account_ids: toggleUsageProbeAccountId(
                              usageProbeAccountIds,
                              env.id
                            ),
                          })
                        }
                        className={cn(
                          'inline-flex h-7 cursor-pointer items-center gap-1.5 rounded-md border px-2.5 text-xs transition-colors duration-150 outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50 disabled:cursor-not-allowed disabled:opacity-50',
                          selected
                            ? 'border-primary bg-primary text-primary-foreground'
                            : 'border-border bg-background text-muted-foreground hover:border-primary/50 hover:text-foreground'
                        )}
                      >
                        <span className='max-w-44 truncate font-medium'>
                          {label}
                        </span>
                        {sub ? (
                          <span
                            className={cn(
                              'max-w-40 truncate text-[11px]',
                              selected
                                ? 'text-primary-foreground/80'
                                : 'text-muted-foreground'
                            )}
                          >
                            {sub}
                          </span>
                        ) : null}
                      </button>
                    )
                  })}
                  {orphanSelectedAccountIds.map((id) => (
                    <button
                      key={id}
                      type='button'
                      aria-pressed={true}
                      disabled={saving}
                      onClick={() =>
                        updatePool({
                          usage_probe_account_ids: toggleUsageProbeAccountId(
                            usageProbeAccountIds,
                            id
                          ),
                        })
                      }
                      className='inline-flex h-7 cursor-pointer items-center gap-1 rounded-md border border-primary bg-primary px-2.5 text-xs text-primary-foreground transition-colors duration-150 outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50 disabled:cursor-not-allowed disabled:opacity-50'
                    >
                      <span className='font-mono'>{id}</span>
                    </button>
                  ))}
                </div>
              ) : (
                <p className='text-xs text-muted-foreground'>
                  当前暂无已授权 OAuth Gemini
                  账号；完成授权后可在此指定单账号轮询。
                </p>
              )}
            </div>
          </div>
        </div>
      </PaneSection>
    </div>
  )
}
