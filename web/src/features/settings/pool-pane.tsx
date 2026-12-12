import { useEffect, useRef, useState } from 'react'
import { Link } from '@tanstack/react-router'
import type { PoolStrategy } from '@/types/panel-routing'
import {
  ArrowRightLeft,
  Armchair,
  Hourglass,
  Layers,
  Link2,
  type LucideIcon,
} from 'lucide-react'
import { fmtDuration } from '@/lib/format'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { SEAT_CAP_MAX, SeatCells } from '@/components/scheduler-viz'
import { SEAT_CAP_STEPS, withCurrent } from '@/features/vm/scheduling-steps'
import { PoolLivePanel } from './pool-live-panel'
import {
  FAILOVER_DEFAULTS,
  POOL_DEFAULTS,
  effectiveSeatCap,
  normalizeModeBBuilderProfile,
  normalizeModeBMaxBuilders,
  normalizePoolStrategy,
  type ModeBBuilderProfile,
} from './routing-draft'
import {
  ChipGroup,
  FamilyLimitSelect,
  SliderSetting,
  StepperSetting,
} from './scheduler-controls'

type Obj = Record<string, unknown>
type PoolDialog = 'strategy' | 'seats' | 'queue' | 'retry'

type PoolPaneProps = {
  pool: Obj
  failover: Obj
  inference: Obj
  onPoolChange: (patch: Obj) => void
  onFailoverChange: (patch: Obj) => void
  onInferenceChange: (patch: Obj) => void
  saving?: boolean
  pending?: boolean
  pendingCards?: Partial<Record<'strategy' | 'seats' | 'queue', boolean>>
}

const MODE_B_BUILDER_PROFILE_OPTIONS: readonly {
  value: ModeBBuilderProfile
  label: string
}[] = [
  { value: 'auto', label: '自动（按服务器 CPU 与内存压力动态调整）' },
  { value: 'eco', label: '节能单路（固定 1 路，最低内存占用）' },
  { value: 'balanced', label: '均衡多路（最高 3 路，承压时自动回退单路）' },
  { value: 'performance', label: '高性能多路（积极并发，临界时自动回退）' },
]

function numOf(source: Obj, key: string, fallback: number): number {
  const n = Number(source[key] ?? fallback)
  return Number.isFinite(n) ? n : fallback
}

const STRATEGY_LABEL: Record<PoolStrategy, string> = {
  balanced: '平衡',
  fill: '填充',
  cache_first: '缓存优先',
}

const STRATEGIES: {
  id: PoolStrategy
  title: string
  desc: string
  demo: number[]
  next: number
}[] = [
  {
    id: 'balanced',
    title: '平衡',
    desc: '同优先级内按权重加权平滑分摊请求，各账号额度消耗更均匀。',
    demo: [2, 1, 3],
    next: 1,
  },
  {
    id: 'fill',
    title: '填充',
    desc: '同优先级内优先按权重填满在线账号，再启用下一账号，减少空闲账号唤醒。',
    demo: [4, 3, 1],
    next: 1,
  },
  {
    id: 'cache_first',
    title: '缓存优先',
    desc: '同优先级内优先复用已有会话或本地缓存命中的账号，未命中再按权重分配。',
    demo: [3, 2, 1],
    next: 0,
  },
]

function StrategyCards({
  value,
  onChange,
}: {
  value: PoolStrategy
  onChange: (next: PoolStrategy) => void
}) {
  return (
    <div
      role='radiogroup'
      aria-label='分配策略'
      className='grid gap-3 sm:grid-cols-3'
    >
      {STRATEGIES.map((strategy) => {
        const selected = strategy.id === value
        return (
          <button
            key={strategy.id}
            type='button'
            role='radio'
            aria-checked={selected}
            onClick={() => onChange(strategy.id)}
            className={cn(
              'flex cursor-pointer flex-col gap-3 rounded-lg border p-3 text-left transition-colors duration-150 outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50',
              selected
                ? 'border-primary bg-primary/5 ring-1 ring-primary/30'
                : 'hover:border-primary/40 hover:bg-accent/40'
            )}
          >
            <div className='flex items-center justify-between gap-2'>
              <span className='text-sm font-semibold'>{strategy.title}</span>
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
              {strategy.desc}
            </p>
            <div className='grid grid-cols-3 gap-2 rounded-md bg-muted/40 p-2'>
              {strategy.demo.map((used, index) => (
                <div key={index} className='space-y-1'>
                  <div
                    className={cn(
                      'text-[10px] text-muted-foreground',
                      index === strategy.next && 'font-medium text-foreground'
                    )}
                  >
                    VM {String.fromCharCode(65 + index)}
                    {index === strategy.next ? ' ← 优先分配' : ''}
                  </div>
                  <SeatCells
                    used={used}
                    max={4}
                    next={index === strategy.next}
                    size='sm'
                  />
                </div>
              ))}
            </div>
          </button>
        )
      })}
    </div>
  )
}

function Segment({
  label,
  ms,
  total,
  className,
}: {
  label: string
  ms: number
  total: number
  className: string
}) {
  return (
    <div
      className={cn(
        'flex min-w-0 items-center justify-center overflow-hidden px-1 text-[10px] leading-5 font-medium whitespace-nowrap',
        className
      )}
      style={{ width: `${(ms / total) * 100}%` }}
      title={`${label} ${fmtDuration(ms)}`}
    >
      <span className='truncate'>
        {label} {fmtDuration(ms)}
      </span>
    </div>
  )
}

/** 一次请求最长能排多久：家 VM 忙时立即溢出到全局排队；整体被总重试时限截断。 */
function QueueTimeline({
  fallback,
  deadline,
}: {
  fallback: number
  deadline: number
}) {
  const total = Math.max(fallback, deadline, 1)
  const lanes: { title: string; segments: [string, number, string][] }[] = [
    {
      title: '排队请求',
      segments: [
        [
          '全局排队',
          fallback,
          'bg-[color:var(--status-caution-solid)] text-white',
        ],
      ],
    },
  ]
  return (
    <div className='space-y-2 rounded-md border bg-muted/30 p-2.5'>
      {lanes.map((lane) => (
        <div key={lane.title} className='space-y-1'>
          <div className='text-[11px] text-muted-foreground'>{lane.title}</div>
          <div className='relative flex h-5 overflow-hidden rounded bg-muted'>
            {lane.segments.map(([label, ms, className]) => (
              <Segment
                key={label}
                label={label}
                ms={ms}
                total={total}
                className={className}
              />
            ))}
            <span className='ml-1 self-center text-[10px] font-semibold text-[color:var(--status-bad)]'>
              529
            </span>
            <div
              aria-hidden
              className='absolute inset-y-0 w-0.5 bg-[color:var(--status-bad-solid)]'
              style={{ left: `${Math.min(100, (deadline / total) * 100)}%` }}
            />
          </div>
        </div>
      ))}
      <p className='text-[11px] leading-4 text-muted-foreground'>
        红线 = 总重试时限 {fmtDuration(deadline)}
        ，排队与重试等待均不会超过此时限；超时将返回 529（
        <code>pool_queue_timeout</code>）并附带 Retry-After。
      </p>
    </div>
  )
}

function SummaryButton({
  icon: Icon,
  title,
  value,
  desc,
  pending,
  onClick,
  buttonRef,
  disabled,
}: {
  icon: LucideIcon
  title: string
  value: string
  desc: string
  pending: boolean
  onClick: () => void
  buttonRef: (node: HTMLButtonElement | null) => void
  disabled: boolean
}) {
  return (
    <Button
      ref={buttonRef}
      type='button'
      variant='outline'
      disabled={disabled}
      className='h-auto min-h-24 min-w-0 justify-start gap-3 px-3 py-3 text-left'
      onClick={onClick}
    >
      <span className='grid size-8 shrink-0 place-items-center rounded-md bg-primary/10 text-primary'>
        <Icon className='size-4' aria-hidden />
      </span>
      <span className='min-w-0'>
        <span className='flex items-center gap-2 text-xs text-muted-foreground'>
          <span className='truncate'>{title}</span>
          {pending ? (
            <span className='shrink-0 rounded bg-[color:var(--status-caution)]/15 px-1.5 py-0.5 text-[10px] text-[color:var(--status-caution)]'>
              待保存
            </span>
          ) : null}
        </span>
        <span className='block truncate text-sm font-semibold'>{value}</span>
        <span className='block truncate text-xs font-normal text-muted-foreground'>
          {desc}
        </span>
      </span>
    </Button>
  )
}

export function PoolPane({
  pool,
  failover,
  inference,
  onPoolChange,
  onFailoverChange,
  onInferenceChange,
  saving = false,
  pending = false,
  pendingCards,
}: PoolPaneProps) {
  const strategy = normalizePoolStrategy(pool.strategy)
  const resetPriority = pool.reset_priority !== false
  const physicalSlots = Math.min(
    SEAT_CAP_MAX,
    Math.max(1, numOf(inference, 'session_slots', SEAT_CAP_MAX))
  )
  const seatCap = effectiveSeatCap(pool, inference)
  const queueMax = numOf(pool, 'queue_max', POOL_DEFAULTS.queue_max)
  const fallbackWait = numOf(
    pool,
    'fallback_wait_timeout_ms',
    POOL_DEFAULTS.fallback_wait_timeout_ms
  )
  const deadline = numOf(
    failover,
    'total_retry_deadline_ms',
    FAILOVER_DEFAULTS.total_retry_deadline_ms
  )
  const [open, setOpen] = useState<PoolDialog | null>(null)
  const [drafts, setDrafts] = useState<{
    pool: Obj
    failover: Obj
    inference: Obj
  }>({ pool: {}, failover: {}, inference: {} })
  const triggerRefs = useRef<
    Partial<Record<PoolDialog, HTMLButtonElement | null>>
  >({})
  const previousOpen = useRef<PoolDialog | null>(null)

  useEffect(() => {
    if (previousOpen.current && !open) {
      triggerRefs.current[previousOpen.current]?.focus()
    }
    previousOpen.current = open
  }, [open])

  const begin = (kind: PoolDialog) => {
    const accountCap = Math.min(
      16,
      Math.max(
        1,
        numOf(
          failover,
          'max_accounts_per_request',
          FAILOVER_DEFAULTS.max_accounts_per_request
        ) || FAILOVER_DEFAULTS.max_accounts_per_request
      )
    )
    const maxSwitchesAllowed = Math.max(0, accountCap - 1)
    const rawSwitches = Math.max(
      0,
      Math.floor(
        numOf(
          failover,
          'max_account_switches',
          FAILOVER_DEFAULTS.max_account_switches
        )
      )
    )
    setDrafts({
      pool: { ...pool },
      failover: {
        ...failover,
        max_accounts_per_request: accountCap,
        max_account_switches: Math.min(rawSwitches, maxSwitchesAllowed),
      },
      inference: { ...inference },
    })
    setOpen(kind)
  }
  const close = () => {
    if (!saving) setOpen(null)
  }
  const updateDraft = (key: 'pool' | 'failover' | 'inference', patch: Obj) => {
    setDrafts((current) => ({
      ...current,
      [key]: { ...current[key], ...patch },
    }))
  }
  const apply = () => {
    if (!open || saving) return
    const poolDraft = drafts.pool
    const failoverDraft = drafts.failover
    const inferenceDraft = drafts.inference
    if (open === 'strategy') {
      const rawIdleWin = poolDraft.unbound_idle_first_window_seconds
      onPoolChange({
        strategy: poolDraft.strategy,
        reset_priority: poolDraft.reset_priority !== false,
        unbound_idle_first_window_seconds:
          rawIdleWin === undefined || rawIdleWin === null || rawIdleWin === ''
            ? null
            : Math.min(86400, Math.max(0, Math.round(Number(rawIdleWin) || 0))),
      })
    } else if (open === 'seats') {
      onInferenceChange({
        session_slots: inferenceDraft.session_slots,
        prewarm_enabled: inferenceDraft.prewarm_enabled === true,
        mode_b_builder_profile: normalizeModeBBuilderProfile(
          inferenceDraft.mode_b_builder_profile
        ),
        mode_b_max_builders: normalizeModeBMaxBuilders(
          inferenceDraft.mode_b_max_builders
        ),
      })
      onPoolChange({
        max_primary_sessions: poolDraft.max_primary_sessions ?? null,
        max_subagents_per_session: poolDraft.max_subagents_per_session ?? null,
      })
    } else if (open === 'queue') {
      onPoolChange({
        queue_max: poolDraft.queue_max,
        fallback_wait_timeout_ms: poolDraft.fallback_wait_timeout_ms,
      })
    } else {
      onFailoverChange({
        max_same_account_retries: failoverDraft.max_same_account_retries,
        same_account_retry_delay_ms: failoverDraft.same_account_retry_delay_ms,
        max_account_switches: failoverDraft.max_account_switches,
        max_accounts_per_request: failoverDraft.max_accounts_per_request,
        max_total_attempts: failoverDraft.max_total_attempts,
        total_retry_deadline_ms: failoverDraft.total_retry_deadline_ms,
        oauth_401_cooldown_ms: failoverDraft.oauth_401_cooldown_ms,
        same_account_retry_max_hop_ms:
          failoverDraft.same_account_retry_max_hop_ms,
        signature_repair: failoverDraft.signature_repair,
        delivery_mode: failoverDraft.delivery_mode,
        stream_idle_timeout_ms: failoverDraft.stream_idle_timeout_ms,
        eager_tool_streaming: failoverDraft.eager_tool_streaming !== false,
      })
    }
    setOpen(null)
  }

  const poolDraft = drafts.pool
  const failoverDraft = drafts.failover
  const inferenceDraft = drafts.inference
  const draftAccountCap = Math.min(
    16,
    Math.max(
      1,
      numOf(
        failoverDraft,
        'max_accounts_per_request',
        FAILOVER_DEFAULTS.max_accounts_per_request
      )
    )
  )
  const draftMaxSwitchesCap = Math.max(0, draftAccountCap - 1)
  const dialogTitle =
    open === 'strategy'
      ? '分配策略'
      : open === 'seats'
        ? '并发位容量'
        : open === 'queue'
          ? '排队等待'
          : '重试与切号'

  return (
    <div className='space-y-4'>
      <PoolLivePanel strategy={strategy} queueMax={queueMax} />
      <div className='grid grid-cols-1 gap-3 lg:grid-cols-3'>
        <SummaryButton
          icon={Layers}
          title='分配策略'
          value={`${STRATEGY_LABEL[strategy]}${
            strategy === 'cache_first'
              ? ` · 空闲窗口 ${numOf(
                  pool,
                  'unbound_idle_first_window_seconds',
                  POOL_DEFAULTS.unbound_idle_first_window_seconds
                )}s`
              : ''
          }${resetPriority ? ' · 临近重置优先' : ''}`}
          desc='全局账号池默认选号策略（Claude / OpenAI / Gemini 未单独覆盖时一并沿用）'
          pending={pendingCards ? !!pendingCards.strategy : pending}
          disabled={saving}
          buttonRef={(node) => {
            triggerRefs.current.strategy = node
          }}
          onClick={() => begin('strategy')}
        />
        <SummaryButton
          icon={Armchair}
          title='并发位容量'
          value={`${seatCap} 个 / 实例`}
          desc='按活跃会话占用，请求结束后即释放'
          pending={pendingCards ? !!pendingCards.seats : pending}
          disabled={saving}
          buttonRef={(node) => {
            triggerRefs.current.seats = node
          }}
          onClick={() => begin('seats')}
        />
        <SummaryButton
          icon={Hourglass}
          title='排队等待'
          value={`${queueMax} 个 · ${fmtDuration(fallbackWait)}`}
          desc={`全局 ${fmtDuration(fallbackWait)}`}
          pending={pendingCards ? !!pendingCards.queue : pending}
          disabled={saving}
          buttonRef={(node) => {
            triggerRefs.current.queue = node
          }}
          onClick={() => begin('queue')}
        />
      </div>
      <div className='flex flex-wrap items-center gap-x-4 gap-y-2 rounded-lg border px-3 py-2 text-xs'>
        <span className='font-medium'>辅助设置</span>
        <button
          type='button'
          disabled={saving}
          ref={(node) => {
            triggerRefs.current.retry = node
          }}
          className='inline-flex min-h-11 items-center gap-1 text-primary hover:underline disabled:cursor-not-allowed disabled:opacity-50'
          onClick={() => begin('retry')}
        >
          <ArrowRightLeft className='size-3.5' aria-hidden /> 重试与切号
        </button>
        <Link
          className='inline-flex min-h-11 items-center gap-1 text-primary hover:underline'
          to='/vm'
        >
          <Link2 className='size-3.5' aria-hidden /> 账号优先级 · VM 调度
        </Link>
        <Link
          className='inline-flex min-h-11 items-center gap-1 text-primary hover:underline'
          to='/settings/$tab'
          params={{ tab: 'sticky' }}
        >
          <Link2 className='size-3.5' aria-hidden /> 粘性设置
        </Link>
      </div>
      <Dialog
        open={open !== null}
        onOpenChange={(next) => {
          if (!next && !saving) close()
        }}
      >
        <DialogContent
          showCloseButton={!saving}
          className='flex max-h-[90dvh] flex-col overflow-hidden sm:max-w-2xl'
        >
          <DialogHeader>
            <DialogTitle>{dialogTitle}</DialogTitle>
            <DialogDescription>
              应用到草稿后，点击页面底部保存才会写入运行配置。
            </DialogDescription>
          </DialogHeader>
          <fieldset
            disabled={saving}
            className='min-h-0 flex-1 space-y-4 overflow-y-auto pr-1'
          >
            {open === 'strategy' ? (
              <>
                <StrategyCards
                  value={normalizePoolStrategy(poolDraft.strategy)}
                  onChange={(next) => updateDraft('pool', { strategy: next })}
                />
                <div className='flex items-center justify-between gap-4 rounded-md border px-3 py-2.5'>
                  <div>
                    <Label htmlFor='pool-reset-priority'>临近重置优先</Label>
                    <p className='text-xs leading-5 text-muted-foreground'>
                      开启：离周额度刷新越近的账号级别越高，先被用掉。关闭：所有自动级别的账号同一级，按上面的策略平均分配。手动级别不受影响。
                    </p>
                  </div>
                  <Switch
                    id='pool-reset-priority'
                    checked={poolDraft.reset_priority !== false}
                    onCheckedChange={(value) =>
                      updateDraft('pool', { reset_priority: value })
                    }
                  />
                </div>
                {normalizePoolStrategy(poolDraft.strategy) === 'cache_first' ? (
                  <div className='space-y-2 rounded-md border px-3 py-2.5'>
                    <div className='flex flex-wrap items-center justify-between gap-3'>
                      <div className='min-w-44 flex-1'>
                        <Label htmlFor='pool-idle-first-window'>
                          无绑定会话空闲优先窗口（秒）
                        </Label>
                        <p className='text-xs leading-5 text-muted-foreground'>
                          缓存优先下，无会话绑定的新请求优先避开此窗口内有异机活跃对话的节点（默认
                          300 秒，仅对 Claude / 混合池生效；设 0
                          关闭空闲优先，各分组池可独立覆盖）。
                        </p>
                      </div>
                      <input
                        id='pool-idle-first-window'
                        type='number'
                        min={0}
                        max={86400}
                        step={60}
                        className='h-9 w-32 rounded-md border bg-background px-2.5 font-mono text-sm tabular-nums'
                        value={numOf(
                          poolDraft,
                          'unbound_idle_first_window_seconds',
                          POOL_DEFAULTS.unbound_idle_first_window_seconds
                        )}
                        onChange={(event) => {
                          const raw = event.target.value.trim()
                          updateDraft('pool', {
                            unbound_idle_first_window_seconds:
                              raw === ''
                                ? POOL_DEFAULTS.unbound_idle_first_window_seconds
                                : Math.min(
                                    86400,
                                    Math.max(0, Math.round(Number(raw) || 0))
                                  ),
                          })
                        }}
                      />
                    </div>
                  </div>
                ) : null}
              </>
            ) : null}
            {open === 'seats' ? (
              <>
                <div className='space-y-2'>
                  <Label>每台实例并发位上限</Label>
                  <ChipGroup
                    label='每台实例并发位上限'
                    value={Math.min(
                      SEAT_CAP_MAX,
                      Math.max(
                        1,
                        numOf(inferenceDraft, 'session_slots', SEAT_CAP_MAX)
                      )
                    )}
                    options={withCurrent(
                      SEAT_CAP_STEPS.map((value): [number, string] => [
                        value,
                        String(value),
                      ]),
                      physicalSlots
                    )}
                    onChange={(value) =>
                      updateDraft('inference', { session_slots: value })
                    }
                  />
                  <SeatCells
                    used={0}
                    max={Math.min(
                      SEAT_CAP_MAX,
                      Math.max(
                        1,
                        numOf(inferenceDraft, 'session_slots', SEAT_CAP_MAX)
                      )
                    )}
                  />
                </div>
                <div className='flex items-center justify-between gap-4 rounded-md border px-3 py-2.5'>
                  <Label>主会话上限</Label>
                  <FamilyLimitSelect
                    label='主会话上限'
                    min={1}
                    emptyText='跟随实例物理并发位上限'
                    value={
                      typeof poolDraft.max_primary_sessions === 'number'
                        ? poolDraft.max_primary_sessions
                        : null
                    }
                    onChange={(value) =>
                      updateDraft('pool', { max_primary_sessions: value })
                    }
                  />
                </div>
                <div className='flex flex-wrap items-center justify-between gap-2 rounded-md border px-3 py-2.5'>
                  <Label>每会话子代理上限</Label>
                  <FamilyLimitSelect
                    label='每会话子代理上限'
                    min={0}
                    emptyText='不限（每个子代理单独占用 1 个并发位）'
                    value={
                      typeof poolDraft.max_subagents_per_session === 'number'
                        ? poolDraft.max_subagents_per_session
                        : null
                    }
                    onChange={(value) =>
                      updateDraft('pool', { max_subagents_per_session: value })
                    }
                  />
                </div>
                <div className='flex items-center justify-between gap-4 rounded-md border px-3 py-2.5'>
                  <div>
                    <Label htmlFor='crag-prewarm'>CRAG 原生会话预热</Label>
                    <p className='text-xs leading-5 text-muted-foreground'>
                      开启后提前预热可用实例的一半（向下取整），内存紧张时自动缩减；关闭仅停止新预热，不影响正常会话。保存后在实例空闲时生效。
                    </p>
                  </div>
                  <Switch
                    id='crag-prewarm'
                    checked={inferenceDraft.prewarm_enabled === true}
                    onCheckedChange={(value) =>
                      updateDraft('inference', { prewarm_enabled: value })
                    }
                  />
                </div>
                <div className='flex flex-wrap items-center justify-between gap-3 rounded-md border px-3 py-2.5'>
                  <div className='min-w-44 flex-1'>
                    <Label htmlFor='crag-mode-b-builder-profile'>
                      CRAG Mode B Builder 并发策略
                    </Label>
                    <p className='text-xs leading-5 text-muted-foreground'>
                      默认按服务器 CPU 与内存压力动态调节 Mode B Builder
                      并发数，资源吃紧时自动回退单路；保存后同步到各 Claude
                      实例并在空闲时生效。
                    </p>
                  </div>
                  <select
                    id='crag-mode-b-builder-profile'
                    aria-label='CRAG Mode B Builder 并发策略'
                    className='max-w-full rounded-md border bg-background px-2 py-1.5 text-sm'
                    value={normalizeModeBBuilderProfile(
                      inferenceDraft.mode_b_builder_profile
                    )}
                    onChange={(event) =>
                      updateDraft('inference', {
                        mode_b_builder_profile: normalizeModeBBuilderProfile(
                          event.target.value
                        ),
                      })
                    }
                  >
                    {MODE_B_BUILDER_PROFILE_OPTIONS.map((opt) => (
                      <option key={opt.value} value={opt.value}>
                        {opt.label}
                      </option>
                    ))}
                  </select>
                </div>
                <div className='flex flex-wrap items-center justify-between gap-3 rounded-md border px-3 py-2.5'>
                  <div className='min-w-44 flex-1'>
                    <Label>CRAG Mode B 最大 Builder 并发上限</Label>
                    <p className='text-xs leading-5 text-muted-foreground'>
                      可选 1–20
                      硬上限；留空则由上方策略结合服务器核数与负载自动决定。
                    </p>
                  </div>
                  <FamilyLimitSelect
                    label='CRAG Mode B 最大 Builder 并发上限'
                    min={1}
                    emptyText='跟随策略自动调整'
                    value={normalizeModeBMaxBuilders(
                      inferenceDraft.mode_b_max_builders
                    )}
                    onChange={(value) =>
                      updateDraft('inference', {
                        mode_b_max_builders: normalizeModeBMaxBuilders(value),
                      })
                    }
                  />
                </div>
              </>
            ) : null}
            {open === 'queue' ? (
              <>
                <SliderSetting
                  id='pool-queue-max'
                  label='允许排队数量'
                  desc='全池总排队请求上限；达到上限后新请求直接返回 529 过载保护。'
                  value={numOf(poolDraft, 'queue_max', POOL_DEFAULTS.queue_max)}
                  min={1}
                  max={999}
                  format={(value) => `${value} 个`}
                  fallback={POOL_DEFAULTS.queue_max}
                  presets={[10, 20, 50, 100, 200, 500]}
                  onChange={(value) =>
                    updateDraft('pool', { queue_max: value })
                  }
                />
                <SliderSetting
                  id='pool-fallback-wait'
                  label='全局等待'
                  desc='所有兼容账号均无空闲并发位时，新请求在全局队列中的最长等待时长；超时返回 529 并附带 Retry-After。'
                  value={numOf(
                    poolDraft,
                    'fallback_wait_timeout_ms',
                    POOL_DEFAULTS.fallback_wait_timeout_ms
                  )}
                  min={1000}
                  max={300000}
                  step={1000}
                  format={fmtDuration}
                  fallback={POOL_DEFAULTS.fallback_wait_timeout_ms}
                  presets={[10000, 30000, 60000, 120000, 300000]}
                  onChange={(value) =>
                    updateDraft('pool', {
                      fallback_wait_timeout_ms: value,
                    })
                  }
                />
                <QueueTimeline
                  fallback={numOf(
                    poolDraft,
                    'fallback_wait_timeout_ms',
                    POOL_DEFAULTS.fallback_wait_timeout_ms
                  )}
                  deadline={deadline}
                />
              </>
            ) : null}
            {open === 'retry' ? (
              <>
                <SliderSetting
                  id='failover-total-deadline'
                  label='总重试时限'
                  desc='单次请求在同号重试与跨号切换上的累计最长时间；超过后立即结束并返回最后一次错误。'
                  value={numOf(
                    failoverDraft,
                    'total_retry_deadline_ms',
                    FAILOVER_DEFAULTS.total_retry_deadline_ms
                  )}
                  min={10000}
                  max={600000}
                  step={5000}
                  format={fmtDuration}
                  fallback={FAILOVER_DEFAULTS.total_retry_deadline_ms}
                  presets={[60000, 120000, 300000, 600000]}
                  onChange={(value) =>
                    updateDraft('failover', {
                      total_retry_deadline_ms: value,
                    })
                  }
                />
                <SliderSetting
                  id='failover-stream-idle'
                  label='流空闲超时'
                  desc='上游流式响应连续无事件超过此时长即判定断开；大文件 Write 可能被上游整段缓冲，设得过短容易误断。未配置时读取 KIN_STREAM_IDLE_TIMEOUT（毫秒）；保存后实例将在无进行中请求时自动热重载新值。'
                  value={numOf(
                    failoverDraft,
                    'stream_idle_timeout_ms',
                    FAILOVER_DEFAULTS.stream_idle_timeout_ms
                  )}
                  min={30000}
                  max={3600000}
                  step={30000}
                  format={fmtDuration}
                  fallback={FAILOVER_DEFAULTS.stream_idle_timeout_ms}
                  presets={[180000, 300000, 600000, 900000, 1800000]}
                  onChange={(value) =>
                    updateDraft('failover', {
                      stream_idle_timeout_ms: value,
                    })
                  }
                />
                <div className='flex items-center justify-between gap-4 rounded-md border px-3 py-2.5'>
                  <div>
                    <Label htmlFor='failover-eager-tool-streaming'>
                      工具参数流式下发
                    </Label>
                    <p className='text-xs leading-5 text-muted-foreground'>
                      默认开启。为自定义工具附带 eager_input_streaming（与官方
                      Claude Code 直连时的细粒度工具流式形态一致），大文件 Write
                      边生成边下发，避免长时间静默触发空闲超时。关闭后恢复整段缓冲；客户端显式指定的值优先。
                    </p>
                  </div>
                  <Switch
                    id='failover-eager-tool-streaming'
                    checked={failoverDraft.eager_tool_streaming !== false}
                    onCheckedChange={(value) =>
                      updateDraft('failover', { eager_tool_streaming: value })
                    }
                  />
                </div>
                <SliderSetting
                  id='failover-oauth-cooldown'
                  label='OAuth 401 冷却'
                  desc='账号遇到 401 认证异常后暂停调度的冷却时长；期满后自动尝试恢复候选。'
                  value={numOf(
                    failoverDraft,
                    'oauth_401_cooldown_ms',
                    FAILOVER_DEFAULTS.oauth_401_cooldown_ms
                  )}
                  min={5000}
                  max={600000}
                  step={5000}
                  format={fmtDuration}
                  fallback={FAILOVER_DEFAULTS.oauth_401_cooldown_ms}
                  presets={[30000, 60000, 120000, 300000, 600000]}
                  onChange={(value) =>
                    updateDraft('failover', {
                      oauth_401_cooldown_ms: value,
                    })
                  }
                />
                <StepperSetting
                  id='failover-same-retries'
                  label='同 VM 重试'
                  desc='同一账号遇瞬态超时或连接抖动时的最大原地重试次数；设为 0 则直接切号。'
                  value={numOf(
                    failoverDraft,
                    'max_same_account_retries',
                    FAILOVER_DEFAULTS.max_same_account_retries
                  )}
                  min={0}
                  max={5}
                  unit='次'
                  fallback={FAILOVER_DEFAULTS.max_same_account_retries}
                  onChange={(value) =>
                    updateDraft('failover', {
                      max_same_account_retries: value,
                    })
                  }
                />
                <SliderSetting
                  id='failover-same-delay'
                  label='同 VM 重试间隔'
                  desc='同一账号原地重试前的等待间隔；设为 0 ms 表示立即重试。'
                  value={numOf(
                    failoverDraft,
                    'same_account_retry_delay_ms',
                    FAILOVER_DEFAULTS.same_account_retry_delay_ms
                  )}
                  min={0}
                  max={5000}
                  step={100}
                  format={(ms) => (ms ? fmtDuration(ms) : '立即')}
                  fallback={FAILOVER_DEFAULTS.same_account_retry_delay_ms}
                  presets={[0, 250, 500, 1000, 2000]}
                  onChange={(value) =>
                    updateDraft('failover', {
                      same_account_retry_delay_ms: value,
                    })
                  }
                />
                <SliderSetting
                  id='failover-same-hop'
                  label='同 VM 重试的上一轮耗时上限'
                  desc='仅限制按耗时判定的重试；设为 0 时不进行这类重试。'
                  value={numOf(
                    failoverDraft,
                    'same_account_retry_max_hop_ms',
                    FAILOVER_DEFAULTS.same_account_retry_max_hop_ms
                  )}
                  min={0}
                  max={30000}
                  step={500}
                  format={(ms) => (ms ? fmtDuration(ms) : '0 ms')}
                  fallback={FAILOVER_DEFAULTS.same_account_retry_max_hop_ms}
                  presets={[0, 5000, 10000, 20000, 30000]}
                  onChange={(value) =>
                    updateDraft('failover', {
                      same_account_retry_max_hop_ms: value,
                    })
                  }
                />
                <StepperSetting
                  id='failover-accounts'
                  label='单请求账号总数'
                  desc='包含首号，最多 16 个（Web 权威总上限，统一约束 Claude VM / API / Codex / Gemini 池）；达到上限直接返回最后一次错误，不再尝试新账号。'
                  value={draftAccountCap}
                  min={1}
                  max={16}
                  unit='个'
                  fallback={FAILOVER_DEFAULTS.max_accounts_per_request}
                  onChange={(value) => {
                    const nextCap = Math.min(16, Math.max(1, value))
                    const nextSwitchCap = Math.max(0, nextCap - 1)
                    const currentSwitches = Math.max(
                      0,
                      Math.floor(
                        numOf(
                          failoverDraft,
                          'max_account_switches',
                          FAILOVER_DEFAULTS.max_account_switches
                        )
                      )
                    )
                    updateDraft('failover', {
                      max_accounts_per_request: nextCap,
                      max_account_switches: Math.min(
                        currentSwitches,
                        nextSwitchCap
                      ),
                    })
                  }}
                />
                <StepperSetting
                  id='failover-switches'
                  label='切号上限'
                  desc='最多切号次数（不含首号，受上方「单请求账号总数 − 1」封顶）；上游 400 与拒答拦截直接返回，不切号。'
                  value={Math.min(
                    Math.max(
                      0,
                      numOf(
                        failoverDraft,
                        'max_account_switches',
                        draftMaxSwitchesCap
                      )
                    ),
                    draftMaxSwitchesCap
                  )}
                  min={0}
                  max={draftMaxSwitchesCap}
                  unit='次'
                  fallback={draftMaxSwitchesCap}
                  onChange={(value) =>
                    updateDraft('failover', {
                      max_account_switches: Math.min(
                        Math.max(0, value),
                        draftMaxSwitchesCap
                      ),
                    })
                  }
                />
                <StepperSetting
                  id='failover-total'
                  label='总尝试'
                  desc='单次请求含首号、同号重试与跨号切换在内的最大尝试次数上限。'
                  value={numOf(
                    failoverDraft,
                    'max_total_attempts',
                    FAILOVER_DEFAULTS.max_total_attempts
                  )}
                  min={1}
                  max={50}
                  unit='次'
                  fallback={FAILOVER_DEFAULTS.max_total_attempts}
                  onChange={(value) =>
                    updateDraft('failover', {
                      max_total_attempts: value,
                    })
                  }
                />
                <ChipGroup
                  label='流式交付'
                  value={
                    failoverDraft.delivery_mode === 'verified'
                      ? 'verified'
                      : 'realtime'
                  }
                  options={
                    [
                      ['realtime', 'realtime · 实时下发'],
                      ['verified', 'verified · 校验后下发'],
                    ] as ['realtime' | 'verified', string][]
                  }
                  onChange={(value) =>
                    updateDraft('failover', { delivery_mode: value })
                  }
                />
                <div className='flex items-center justify-between gap-4 rounded-md border px-3 py-2.5'>
                  <div>
                    <Label htmlFor='failover-signature-repair'>
                      思考签名自动修复
                    </Label>
                    <p className='text-xs leading-5 text-muted-foreground'>
                      当历史消息中的 thinking
                      签名损坏或跨账号不兼容且可修复时，自动清理异常块并重试一次。
                    </p>
                  </div>
                  <Switch
                    id='failover-signature-repair'
                    checked={failoverDraft.signature_repair === true}
                    onCheckedChange={(value) =>
                      updateDraft('failover', { signature_repair: value })
                    }
                  />
                </div>
              </>
            ) : null}
          </fieldset>
          <DialogFooter>
            <Button
              type='button'
              variant='outline'
              disabled={saving}
              className='min-h-11'
              onClick={close}
            >
              取消
            </Button>
            <Button
              type='button'
              disabled={saving}
              className='min-h-11'
              onClick={apply}
            >
              应用到草稿
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  )
}
