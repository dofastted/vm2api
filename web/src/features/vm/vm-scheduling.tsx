import { Fragment, useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { SlidersHorizontal } from 'lucide-react'
import { toast } from 'sonner'
import {
  graduateVmWarmup,
  patchVm,
  startVmWarmup,
  type VmPatch,
} from '@/lib/api'
import { fmtExpiresAt } from '@/lib/format'
import { cn } from '@/lib/utils'
import { isCodexVm } from '@/lib/vm-kind'
import {
  requestLimit,
  requestLimitNote,
  seatStateLabel,
  seatTitle,
  sessionBreakdown,
  vmSessionOccupancy,
  warmupPhaseLabel,
} from '@/lib/vm-status'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { SeatCells } from '@/components/scheduler-viz'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { NodePoolBadges } from '@/features/pools/node-pool-badges'
import { WeightTierBadge } from '@/features/pools/pool-badges'
import {
  DAILY_SESSION_LIMIT_MAX,
  DAILY_SESSION_STEPS,
  sessionLimitMax,
} from '@/features/settings/quota-values'
import {
  ChipGroup,
  FamilyLimitSelect,
  StepperSetting,
} from '@/features/settings/scheduler-controls'
import { vmQueryOptions, vmsListQueryOptions } from '@/features/vm/queries'
import {
  CONC_STEPS,
  RATIO_STEPS,
  RPM_STEPS,
  SEAT_CAP_STEPS,
  withCurrent,
} from '@/features/vm/scheduling-steps'
import { useVmPerms } from '@/features/vm/vm-perms'
import { VmPoolMembershipEditor } from '@/features/vm/vm-pool-membership'
import {
  DAY_LABELS,
  DAY_PRESET_DAYS,
  DEFAULT_SLOT_WEIGHT,
  HHMM,
  LEVELS,
  QUOTA_FIELDS,
  quotaBaseOf,
  quotaFieldsOf,
  SLOT_WEIGHT_MAX,
  SLOT_WEIGHT_MIN,
  WEIGHT_STEPS,
  dayPreset,
  draftOf,
  fmtQuota,
  overrideCount,
  patchOf,
  sortedDays,
  type Draft,
  type Knob,
  type QuotaKey,
} from './vm-scheduling-model'

const warmReasons: Record<string, string> = {
  http: '只用 HTTP 或 WS 已关闭',
  concurrency: '账号并发',
  sessions: '账号会话位',
  primary: '账号主会话位',
  quota_sessions: '全局会话位',
  pool_primary: '账号池主会话位',
  pool_concurrency: '账号池并发',
  idle_limit: '共享空闲连接上限',
  proxy_connections: '代理连接上限',
}

function warmDescription(vm: Vm) {
  const reasons = vm.ws_warm_reasons
    ?.map((key) => warmReasons[key] ?? key)
    .join('、')
  return `套餐 ${vm.scheduling_inherited?.ws_warm_target ?? '—'}，账号目标 ${vm.ws_warm_target ?? '—'}，有效上限 ${vm.ws_warm_effective ?? '—'}${reasons ? `（受限于${reasons}）` : ''}`
}

function shortSession(id: string) {
  if (id.length <= 18) return id
  return `${id.slice(0, 8)}…${id.slice(-4)}`
}

function SeatSessionList({ sessions }: { sessions: Vm['seat_sessions'] }) {
  const rows = Array.isArray(sessions) ? [...sessions] : []
  if (!rows.length) return null
  rows.sort((a, b) => Number(a.index) - Number(b.index))
  return (
    <ul className='space-y-0.5 font-mono text-[10px] leading-4 text-muted-foreground'>
      {rows.map((seat) => (
        <li
          key={`${seat.index}:${seat.session_id}`}
          className='truncate'
          title={shortSession(String(seat.session_id || ''))}
        >
          #{Number(seat.index)}{' '}
          {shortSession(String(seat.session_id || '')) || '—'}
          <span className='ms-1 font-sans'>
            {seatStateLabel(seat.state)}
            {Number(seat.inflight) > 1 ? ` ×${seat.inflight}` : ''}
            {!seat.parent_session_id &&
            (seat.subagents_max != null ||
              seat.subagents_running ||
              seat.subagents_queued)
              ? ` · 子代理 ${seat.subagents_running ?? 0}/${seat.subagents_max ?? '不限'} · 排队 ${seat.subagents_queued ?? 0}`
              : ''}
          </span>
        </li>
      ))}
    </ul>
  )
}

function Tile({
  label,
  value,
  own,
  title,
}: {
  label: string
  value: React.ReactNode
  own?: boolean
  title?: string
}) {
  return (
    <div
      title={title}
      className={cn(
        'flex min-w-0 items-baseline justify-between gap-2 rounded border px-2 py-1 text-xs',
        own
          ? 'border-primary/40 bg-background'
          : 'border-border/70 bg-background/60'
      )}
    >
      <span className='truncate text-muted-foreground'>{label}</span>
      <span
        className={cn(
          'shrink-0 whitespace-nowrap tabular-nums',
          own && 'font-medium text-primary'
        )}
      >
        {value}
      </span>
    </div>
  )
}

export function VmSchedulingBlock({
  vm,
  conc,
  rpm,
}: {
  vm: Vm
  conc?: { inf: number; max: number }
  rpm?: { n: number; max: number } | null
}) {
  const codex = isCodexVm(vm)
  const inherited = vm.scheduling_inherited
  const inf = conc?.inf ?? (Number(vm.inflight) || 0)
  const concMax = conc?.max ?? requestLimit(vm)
  const rpmMax = rpm?.max ?? Number(vm.max_rpm ?? 0)
  const rpmNow = rpm?.n ?? (Number(vm.rpm) || 0)
  const occ = vmSessionOccupancy(vm)
  const seatsMax = codex
    ? (occ?.max ?? '不限')
    : (vm.seats_max ?? vm.session_slots ?? '—')
  const queued = Number(vm.queue_depth) || 0
  const custom = overrideCount(vm)
  const policy = codex
    ? vm.openai_quota_inherited && { ...quotaBaseOf(vm), ...vm.quota_override }
    : vm.quota_policy
  const quotaOverride = vm.quota_override || {}
  const level = Number(vm.schedule_level)
  const hasLevel = Number.isInteger(level) && level >= 1 && level <= 10
  const canEdit = useVmPerms().admin
  const qc = useQueryClient()

  const warmupMutation = useMutation({
    meta: { vmWrite: true },
    mutationFn: (kind: 'start' | 'graduate') =>
      kind === 'start' ? startVmWarmup(vm.id) : graduateVmWarmup(vm.id),
    onSuccess: async (_data, kind) => {
      toast.success(
        kind === 'start' ? '已开始预热' : '已关闭预热，RPM 上限恢复跟随分档'
      )
      await qc.invalidateQueries()
    },
    onError: (error) => toast.error(String((error as Error)?.message || error)),
  })

  return (
    <div className='space-y-2 rounded-md border border-primary/30 bg-primary/5 px-2.5 py-2'>
      {!codex && vm.warmup ? (
        <div className='flex items-center justify-between gap-2 rounded-sm bg-sky-100 px-1.5 py-1 dark:bg-sky-400/10'>
          <div className='min-w-0 text-xs text-sky-900 dark:text-sky-300'>
            <strong>{warmupPhaseLabel[vm.warmup.phase]}</strong>
            {` · 已累计 ${vm.warmup.accumulated_minutes} 分钟 · 目标 ${vm.warmup.target_rpm} RPM`}
            <div>
              开始于 {fmtExpiresAt(vm.warmup.started_at)} · 当前上限{' '}
              {rpmMax ? `${rpmMax} RPM` : '不限'}
            </div>
            {vm.warmup.phase === 'abnormal' && (
              <div>
                最近一次严重错误 {fmtExpiresAt(vm.warmup.last_fatal_at)}
              </div>
            )}
            {vm.warmup.phase === 'paused' && (
              <div>实例暂停调度，预热计时已暂停</div>
            )}
          </div>
          {canEdit ? (
            <button
              type='button'
              className='shrink-0 rounded border border-sky-600 px-2 py-1 text-xs font-medium text-sky-800 hover:bg-sky-200 disabled:opacity-50 dark:text-sky-200 dark:hover:bg-sky-800'
              disabled={warmupMutation.isPending}
              onClick={() => warmupMutation.mutate('graduate')}
              title='立即转正并恢复分档 RPM 上限'
            >
              关闭预热
            </button>
          ) : null}
        </div>
      ) : null}
      <div className='flex items-center justify-between gap-2'>
        <div className='min-w-0'>
          <div className='text-xs font-medium'>调度</div>
          <div
            className={cn(
              'text-[11px]',
              custom ? 'text-primary' : 'text-muted-foreground'
            )}
          >
            {custom ? `已自定义 ${custom} 项` : '全部跟随默认'}
          </div>
          {!codex && canEdit && !vm.warmup ? (
            <button
              type='button'
              className='shrink-0 rounded-[3px] border border-sky-400/60 px-1.5 py-0.5 text-[10px] font-semibold text-sky-700 hover:bg-sky-100 disabled:opacity-50 dark:text-sky-300 dark:hover:bg-sky-400/10'
              disabled={warmupMutation.isPending}
              onClick={() => warmupMutation.mutate('start')}
              title='按预热设置限制本槽每分钟的请求数'
            >
              开始预热
            </button>
          ) : null}
        </div>
        {canEdit ? <VmSchedulingEditor vm={vm} /> : null}
      </div>

      {occ ? (
        <div className='space-y-1' title={seatTitle(vm)}>
          <div className='flex items-baseline justify-between gap-2 text-xs'>
            <span className='text-muted-foreground'>{occ.label}</span>
            <span className='tabular-nums'>
              {occ.used ?? '—'}/{occ.max ?? '不限'}
              {queued ? (
                <span className='text-[color:var(--status-warn)]'>
                  {' '}
                  · 排队 {queued}
                </span>
              ) : null}
            </span>
          </div>
          {occ.used != null && occ.max != null && occ.max > 0 ? (
            <SeatCells used={occ.used} max={occ.max} size='sm' />
          ) : null}
          {sessionBreakdown(vm) && (
            <div className='text-xs text-muted-foreground'>
              {sessionBreakdown(vm)}
            </div>
          )}
          <SeatSessionList sessions={occ.sessions} />
        </div>
      ) : null}

      {codex && (
        <p className='text-xs text-muted-foreground'>
          WS 预热 · {warmDescription(vm)}
        </p>
      )}
      <div className='grid grid-cols-2 gap-1.5'>
        <Tile
          label='同时请求数'
          value={`${inf}/${concMax || '不限'}`}
          own={vm.concurrency_override}
          title={[
            vm.concurrency_override
              ? `已自定义，套餐默认值 ${inherited?.max_concurrency ?? '—'}`
              : '跟随套餐默认值',
            requestLimitNote(vm),
          ]
            .filter(Boolean)
            .join('；')}
        />
        <Tile
          label='每分钟请求数'
          value={rpmMax ? `${rpmNow}/${rpmMax}` : '不限'}
          own={vm.rpm_override}
          title={
            vm.rpm_override
              ? `当前实例单独指定；${codex ? 'OpenAI 全局' : '分档'}值 ${inherited?.max_rpm || '不限'}`
              : codex
                ? '跟随 OpenAI 全局默认'
                : '跟随分档'
          }
        />
        {codex ? null : (
          <Tile
            label='会话占位上限'
            value={vm.session_slots ?? '—'}
            own={vm.session_slots_override}
            title={
              vm.session_slots_override
                ? `当前实例单独指定；全局 ${inherited?.session_slots ?? '—'}`
                : '跟随全局'
            }
          />
        )}

        <Tile
          label='主会话上限'
          value={vm.max_primary_sessions ?? seatsMax}
          own={vm.max_primary_sessions_override}
          title={
            vm.max_primary_sessions_override
              ? `当前实例单独指定；全局 ${inherited?.max_primary_sessions ?? seatsMax}`
              : '跟随全局；未设置全局时等于会话占位上限'
          }
        />

        <div className='col-span-2'>
          <Tile
            label='每个主会话的子代理上限'
            value={vm.max_subagents_per_session ?? '不限（共享主会话占位）'}
            own={vm.max_subagents_per_session_override}
            title={
              vm.max_subagents_per_session_override
                ? `当前实例单独指定；全局 ${inherited?.max_subagents_per_session ?? '不限'}`
                : vm.max_subagents_per_session == null
                  ? '跟随全局，留空时子代理并发仅受实例容量限制'
                  : `跟随全局；每个主会话最多 ${vm.max_subagents_per_session} 个`
            }
          />
        </div>
        {codex ? (
          <Tile
            label='活跃对话窗口上限'
            value={vm.max_sessions ? vm.max_sessions : '不限'}
            own={vm.max_sessions_override}
            title={
              vm.max_sessions_override
                ? `当前实例单独指定；全局 ${inherited?.max_sessions ?? '不限'}`
                : '跟随 OpenAI 全局默认'
            }
          />
        ) : null}
        <Tile
          label='调度优先级'
          value={(() => {
            const savedManual = Number(vm.schedule_level_manual)
            const hasSavedManual =
              Number.isInteger(savedManual) &&
              savedManual >= 1 &&
              savedManual <= 10
            if (vm.schedule_level_mode === 'fixed' && hasSavedManual) {
              return `已设 P${savedManual}，降智期间按 1`
            }
            return Number.isInteger(level) && level >= 1 && level <= 10
              ? `${level} · ${vm.schedule_level_mode === 'fixed' ? '降智固定' : vm.schedule_level_mode === 'manual' ? '手动' : '自动'}`
              : '—'
          })()}
          own={
            vm.schedule_level_mode === 'manual' ||
            (vm.schedule_level_mode === 'fixed' &&
              Number.isInteger(Number(vm.schedule_level_manual)) &&
              Number(vm.schedule_level_manual) >= 1 &&
              Number(vm.schedule_level_manual) <= 10)
          }
          title={(() => {
            const savedManual = Number(vm.schedule_level_manual)
            const hasSavedManual =
              Number.isInteger(savedManual) &&
              savedManual >= 1 &&
              savedManual <= 10
            if (vm.schedule_level_mode === 'fixed' && hasSavedManual) {
              return `已设 P${savedManual}，降智期间按 1，恢复后自动回到 P${savedManual}`
            }
            return codex
              ? '权重等级 1–10，数值越大越优先；手动 1–10，自动按 7D 重置倒计时计算（1–7），降智期间固定为 1'
              : '权重等级 1–10，数值越大越优先；manual 为手动固定，auto 按 7D 重置倒计时计算（1–7）'
          })()}
        />
        <Tile
          label='同级权重'
          value={
            typeof vm.weight === 'number' &&
            Number.isInteger(vm.weight) &&
            vm.weight >= SLOT_WEIGHT_MIN &&
            vm.weight <= SLOT_WEIGHT_MAX
              ? vm.weight
              : DEFAULT_SLOT_WEIGHT
          }
          own={
            typeof vm.weight === 'number' && vm.weight !== DEFAULT_SLOT_WEIGHT
          }
          title='同优先级内按权重分配（1–100，默认 10）；不跨优先级倒挂'
        />
        <Tile
          label='工作时段'
          value={
            vm.active_hours_active === false
              ? '休息中'
              : vm.active_hours
                ? `${vm.active_hours.start}–${vm.active_hours.end}`
                : '全天'
          }
          own={!!vm.active_hours}
          title={
            vm.active_hours
              ? `${vm.active_hours_timezone || vm.timezone || 'UTC'}` +
                (vm.active_hours.days?.length
                  ? ` · 星期${vm.active_hours.days.map((d) => DAY_LABELS[d]).join('')}`
                  : ' · 每天') +
                (vm.active_hours_active === false
                  ? ' · 当前在窗口外，不接单'
                  : ' · 当前在窗口内')
              : '跟随全局：24h 接单'
          }
        />
        {!policy
          ? null
          : quotaFieldsOf(vm).map(({ key, label }) => {
              const dailyInfo =
                key === 'daily_session_limit' &&
                vm.daily_sessions &&
                vm.daily_sessions.source !== 'unsupported'
                  ? vm.daily_sessions
                  : null
              const daily =
                dailyInfo && (dailyInfo.enabled || dailyInfo.active)
                  ? dailyInfo
                  : null
              const tileValue = daily
                ? `${daily.used}/${daily.limit > 0 ? daily.limit : '不限'}`
                : fmtQuota(key, policy[key])
              const tzHint = daily
                ? ` · ${daily.timezone}`
                : dailyInfo
                  ? ' · 全局闸门未启用'
                  : ''
              const tile = (
                <Tile
                  key={key}
                  label={label}
                  value={tileValue}
                  own={quotaOverride[key] != null}
                  title={
                    quotaOverride[key] != null
                      ? `全局 ${fmtQuota(key, quotaBaseOf(vm)?.[key])}${tzHint}`
                      : `跟随全局${tzHint}`
                  }
                />
              )
              if (!daily?.hourly_active) return tile
              return (
                <Fragment key={key}>
                  {tile}
                  <Tile
                    label='每小时新会话'
                    value={
                      <span
                        className={
                          daily.hourly_blocked
                            ? 'text-[color:var(--status-caution)]'
                            : undefined
                        }
                      >
                        {daily.hourly_used ?? 0}/{daily.hourly_limit}
                      </span>
                    }
                    title='滚动 60 分钟内新建会话数（含在途），跟随全局等级上限'
                  />
                </Fragment>
              )
            })}
      </div>
      {hasLevel || vm.pools?.length || canEdit ? (
        <div className='flex flex-wrap items-center justify-between gap-2 border-t border-border/60 pt-2 text-[11px]'>
          {hasLevel ? (
            <div className='flex flex-wrap items-center gap-1.5'>
              <span className='text-muted-foreground'>权重模式</span>
              <WeightTierBadge
                tier={level}
                mode={vm.schedule_level_mode ?? 'auto'}
                manualTier={vm.schedule_level_manual}
              />
            </div>
          ) : (
            <span className='text-muted-foreground'>所属分组池</span>
          )}
          <div className='flex flex-wrap items-center gap-2'>
            <NodePoolBadges pools={vm.pools} maxVisible={3} />
            {canEdit ? <VmPoolMembershipEditor key={vm.id} vm={vm} /> : null}
          </div>
        </div>
      ) : null}
    </div>
  )
}

function KnobRow({
  label,
  desc,
  inheritedText,
  own,
  onOwnChange,
  children,
  disabled,
}: {
  label: string
  desc?: string
  inheritedText: string
  own: boolean
  onOwnChange: (own: boolean) => void
  children: React.ReactNode
  disabled?: boolean
}) {
  return (
    <div
      className={cn(
        'space-y-2 rounded-lg border p-3 transition-colors duration-150',
        own ? 'border-primary/50 bg-primary/5' : 'bg-muted/20'
      )}
    >
      <div className='flex flex-wrap items-start justify-between gap-2'>
        <div className='min-w-0 space-y-0.5'>
          <Label>{label}</Label>
          {desc ? (
            <p className='text-[11px] leading-4 text-muted-foreground'>
              {desc}
            </p>
          ) : null}
        </div>
        <ChipGroup
          label={`${label}来源`}
          value={own ? 'own' : 'inherit'}
          options={[
            ['inherit', `跟随 · ${inheritedText}`],
            ['own', own ? '已自定义' : '自定义'],
          ]}
          onChange={(v) => onOwnChange(v === 'own')}
          disabled={disabled}
        />
      </div>
      {own ? children : null}
    </div>
  )
}

export function VmSchedulingEditor({ vm }: { vm: Vm }) {
  const qc = useQueryClient()
  const [open, setOpen] = useState(false)
  const [base, setBase] = useState(vm)
  const [draft, setDraft] = useState(() => draftOf(vm))
  const codex = isCodexVm(vm)
  const inherited = vm.scheduling_inherited
  const quotaBase = quotaBaseOf(vm)

  const save = useMutation({
    meta: { vmWrite: true },
    mutationFn: (body: VmPatch) =>
      patchVm<{ ws_warm_reload?: { status: string } }>(vm.id, body),
    onSuccess: async (receipt, body) => {
      const status = receipt.ws_warm_reload?.status
      const affectsWarm =
        codex &&
        [
          'ws_warm_target',
          'max_sessions',
          'max_primary_sessions',
          'max_concurrency',
        ].some((key) => key in body)
      if (affectsWarm && status !== 'applied') {
        toast.warning(
          status === 'unsupported'
            ? '配置已保存，共享内核不支持按账号预热，请升级后同步。'
            : status === 'not_running'
              ? '配置已保存，账号注册时生效。'
              : '配置已保存，未确认预热生效，请在 OpenAI 设置中重新同步。'
        )
      } else toast.success('调度配置已热更新')
      await Promise.all([
        qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
        qc.invalidateQueries({ queryKey: vmQueryOptions(vm.id).queryKey }),
        qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
      ])
      setOpen(false)
    },
    onError: (error: Error) => toast.error(error.message || '更新失败'),
  })

  const submit = () => {
    if (
      codex &&
      draft.warm.own &&
      (!Number.isInteger(draft.warm.value) ||
        draft.warm.value < 0 ||
        draft.warm.value > 128)
    ) {
      toast.error('WS 预热数必须是 0 到 128 的整数')
      return
    }
    if (
      draft.hours.own &&
      !(HHMM.test(draft.hours.start) && HHMM.test(draft.hours.end))
    ) {
      toast.error('请填写完整的开工与收工时间')
      return
    }
    if (draft.hours.own && draft.hours.start === draft.hours.end) {
      toast.error('开工与收工时间不能相同')
      return
    }
    if (draft.hours.own && !draft.hours.days.length) {
      toast.error('至少保留一个工作日')
      return
    }
    const body = patchOf(base, draft)
    if (!Object.keys(body).length) {
      setOpen(false)
      return
    }
    save.mutate(body)
  }

  const setQuota = (key: QuotaKey, next: Partial<Knob<number | boolean>>) =>
    setDraft({
      ...draft,
      quota: { ...draft.quota, [key]: { ...draft.quota[key], ...next } },
    })

  const allInherit = () =>
    setDraft({
      ...draft,
      seats: { ...draft.seats, own: false },
      warm: { ...draft.warm, own: false },
      primary: { ...draft.primary, own: false },
      subagents: { ...draft.subagents, own: false },
      conc: { ...draft.conc, own: false },
      rpm: { ...draft.rpm, own: false },
      sessions: { ...draft.sessions, own: false },
      level: 'auto',
      hours: { ...draft.hours, own: false },
      quota: Object.fromEntries(
        QUOTA_FIELDS.map(({ key }) => [
          key,
          { ...draft.quota[key], own: false },
        ])
      ) as Draft['quota'],
    })

  const pending = save.isPending

  return (
    <>
      <Button
        size='sm'
        className='h-7 shrink-0 cursor-pointer gap-1 px-2.5 text-xs shadow-sm'
        onClick={() => {
          setBase(vm)
          setDraft(draftOf(vm))
          setOpen(true)
        }}
      >
        <SlidersHorizontal className='size-3.5' aria-hidden />
        调度配置
      </Button>
      <Dialog open={open} onOpenChange={(v) => !pending && setOpen(v)}>
        <DialogContent className='max-h-[88vh] overflow-y-auto sm:max-w-2xl'>
          <DialogHeader>
            <DialogTitle>调度配置 · {vm.name || vm.id}</DialogTitle>
            <DialogDescription>
              自定义值优先于套餐默认值。选择「跟随」可恢复跟随默认。
            </DialogDescription>
          </DialogHeader>

          <div className='space-y-4'>
            <section className='space-y-2'>
              <h4 className='text-xs font-medium text-muted-foreground'>
                会话占位与流量
              </h4>
              {codex ? null : (
                <KnobRow
                  label='会话占位上限'
                  desc='控制每台 VM 的会话占位数。只有正在执行的会话占位，结束后立即释放；老会话回到原实例时可以超过上限，超出个数按套餐默认值。主会话与子代理共享一个会话占位。'
                  inheritedText={String(inherited?.session_slots ?? '—')}
                  own={draft.seats.own}
                  onOwnChange={(own) =>
                    setDraft({ ...draft, seats: { ...draft.seats, own } })
                  }
                  disabled={pending}
                >
                  <ChipGroup
                    label='会话占位上限'
                    value={draft.seats.value}
                    options={withCurrent(
                      SEAT_CAP_STEPS.map((n): [number, string] => [
                        n,
                        String(n),
                      ]),
                      draft.seats.value
                    )}
                    onChange={(value) =>
                      setDraft({ ...draft, seats: { own: true, value } })
                    }
                    disabled={pending}
                  />
                  <SeatCells
                    used={Number(vm.seats_used) || 0}
                    max={draft.seats.value}
                  />
                </KnobRow>
              )}

              <KnobRow
                label='主会话上限'
                desc='每台 VM 同时占用的主会话数。留空全局时默认跟随会话占位上限。'
                inheritedText={String(
                  inherited?.max_primary_sessions ?? vm.session_slots ?? '—'
                )}
                own={draft.primary.own}
                onOwnChange={(own) =>
                  setDraft({ ...draft, primary: { ...draft.primary, own } })
                }
                disabled={pending}
              >
                <FamilyLimitSelect
                  label='主会话上限'
                  min={1}
                  max={sessionLimitMax(codex)}
                  value={draft.primary.value}
                  onChange={(value) =>
                    value != null &&
                    setDraft({
                      ...draft,
                      primary: { own: true, value },
                    })
                  }
                  disabled={pending}
                />
              </KnobRow>

              <KnobRow
                label='每个主会话的子代理上限'
                desc='每个主会话可同时运行的子代理数。0 表示本机禁止子代理，留空时仅受实例容量限制。'
                inheritedText={
                  inherited?.max_subagents_per_session == null
                    ? '不限（共享主会话占位）'
                    : String(inherited.max_subagents_per_session)
                }
                own={draft.subagents.own}
                onOwnChange={(own) =>
                  setDraft({
                    ...draft,
                    subagents: { ...draft.subagents, own },
                  })
                }
                disabled={pending}
              >
                <FamilyLimitSelect
                  label='每个主会话的子代理上限'
                  min={0}
                  max={sessionLimitMax(codex)}
                  value={draft.subagents.value}
                  onChange={(value) =>
                    value != null &&
                    setDraft({
                      ...draft,
                      subagents: { own: true, value },
                    })
                  }
                  disabled={pending}
                />
              </KnobRow>
              <KnobRow
                label='同时请求数'
                desc={
                  codex
                    ? '同时在飞的 OpenAI 请求数；执行满时按账号池等待或借执行，保留会话绑定。'
                    : '同时执行的请求数。满了以后，新会话去别的账号，老会话按「原账号忙时」的设置处理。内核只开「会话占位上限 + 老会话可超出」个槽，设得更高不会生效。'
                }
                inheritedText={
                  inherited ? String(inherited.max_concurrency || '不限') : '—'
                }
                own={draft.conc.own}
                onOwnChange={(own) =>
                  setDraft({ ...draft, conc: { ...draft.conc, own } })
                }
                disabled={pending}
              >
                <ChipGroup
                  label='同时请求数'
                  value={draft.conc.value}
                  options={withCurrent(CONC_STEPS, draft.conc.value)}
                  onChange={(value) =>
                    setDraft({ ...draft, conc: { own: true, value } })
                  }
                  disabled={pending}
                />
              </KnobRow>
              {codex ? (
                <KnobRow
                  label='活跃对话窗口上限'
                  desc='每个 OpenAI 账号同时保留的活跃对话窗口；0 表示不限。窗口满了只拦新会话，老会话回来可以超出，个数和执行位相同。'
                  inheritedText={
                    inherited ? String(inherited.max_sessions || '不限') : '—'
                  }
                  own={draft.sessions.own}
                  onOwnChange={(own) =>
                    setDraft({ ...draft, sessions: { ...draft.sessions, own } })
                  }
                  disabled={pending}
                >
                  <ChipGroup
                    label='活跃对话窗口上限'
                    value={draft.sessions.value}
                    options={withCurrent(
                      [0, 1, 2, 4, 8, 16, 32, 64, 128, 256].map(
                        (n): [number, string] => [
                          n,
                          n === 0 ? '不限' : String(n),
                        ]
                      ),
                      draft.sessions.value
                    )}
                    onChange={(value) =>
                      setDraft({
                        ...draft,
                        sessions: { own: true, value },
                      })
                    }
                    disabled={pending}
                  />
                </KnobRow>
              ) : null}
              {codex && (
                <KnobRow
                  label='WS 预热数'
                  desc={`当前${warmDescription(vm)}。填 0 仅关闭主动预热，保留连接复用和会话粘性。`}
                  inheritedText={`套餐 ${inherited?.ws_warm_target ?? '—'}`}
                  own={draft.warm.own}
                  onOwnChange={(own) =>
                    setDraft({ ...draft, warm: { ...draft.warm, own } })
                  }
                  disabled={pending}
                >
                  <Input
                    type='number'
                    min={0}
                    max={128}
                    step={1}
                    aria-label='账号 WS 预热数'
                    disabled={pending}
                    value={
                      Number.isFinite(draft.warm.value) ? draft.warm.value : ''
                    }
                    onChange={(event) =>
                      setDraft({
                        ...draft,
                        warm: { own: true, value: event.target.valueAsNumber },
                      })
                    }
                  />
                </KnobRow>
              )}
              <KnobRow
                label='每分钟请求数上限'
                desc='每分钟请求数。满了以后，新会话去别的账号，老会话按「原账号忙时」的设置处理。'
                inheritedText={
                  inherited ? String(inherited.max_rpm || '不限') : '—'
                }
                own={draft.rpm.own}
                onOwnChange={(own) =>
                  setDraft({ ...draft, rpm: { ...draft.rpm, own } })
                }
                disabled={pending}
              >
                <ChipGroup
                  label='每分钟请求数上限'
                  value={draft.rpm.value}
                  options={withCurrent(RPM_STEPS, draft.rpm.value)}
                  onChange={(value) =>
                    setDraft({ ...draft, rpm: { own: true, value } })
                  }
                  disabled={pending}
                />
              </KnobRow>
              <div className='space-y-2 rounded-lg border p-3'>
                <div className='space-y-0.5'>
                  <Label>调度优先级</Label>
                  <p className='text-[11px] leading-4 text-muted-foreground'>
                    {(() => {
                      const savedManual = Number(vm.schedule_level_manual)
                      const hasSavedManual =
                        Number.isInteger(savedManual) &&
                        savedManual >= 1 &&
                        savedManual <= 10
                      if (
                        codex &&
                        vm.schedule_level_mode === 'fixed' &&
                        hasSavedManual
                      ) {
                        return `已设 P${savedManual}，降智期间按 1，恢复后自动回到 P${savedManual}。数值越大越优先；自动按 7D 重置倒计时计算（1–7），手动 1–10。`
                      }
                      if (codex && vm.schedule_level_mode === 'fixed') {
                        return '当前降智固定为 1，恢复后按所选优先级生效。数值越大越优先；自动按 7D 重置倒计时计算（1–7），手动 1–10。'
                      }
                      return codex
                        ? '数值越大越优先。自动按 7D 重置倒计时计算（1–7）；手动 1–10；降智期间固定为 1。'
                        : '数值越大越优先。自动按 7D 重置倒计时计算（1–7）；手动 1–10。'
                    })()}
                  </p>
                </div>
                <ChipGroup
                  label='调度优先级'
                  value={draft.level}
                  options={[
                    [
                      'auto',
                      vm.schedule_level_mode === 'auto' &&
                      Number.isInteger(Number(vm.schedule_level))
                        ? `自动（当前 ${vm.schedule_level}）`
                        : '自动',
                    ] as ['auto' | number, string],
                    ...LEVELS.map((level): ['auto' | number, string] => [
                      level,
                      String(level),
                    ]),
                  ]}
                  onChange={(level) => setDraft({ ...draft, level })}
                  disabled={pending}
                />
              </div>
              <KnobRow
                label='同优先级权重'
                desc='同一调度优先级内按权重分配流量（1–100，默认 10）；高优先级始终先于低优先级，不受权重倒挂。'
                inheritedText={`默认 ${DEFAULT_SLOT_WEIGHT}`}
                own={draft.weight.own}
                onOwnChange={(own) =>
                  setDraft({ ...draft, weight: { ...draft.weight, own } })
                }
                disabled={pending}
              >
                <div className='flex flex-wrap items-center gap-2'>
                  <ChipGroup
                    label='同优先级权重常用值'
                    value={draft.weight.value}
                    options={withCurrent([...WEIGHT_STEPS], draft.weight.value)}
                    onChange={(value) =>
                      setDraft({ ...draft, weight: { own: true, value } })
                    }
                    disabled={pending}
                  />
                  <Input
                    type='number'
                    min={SLOT_WEIGHT_MIN}
                    max={SLOT_WEIGHT_MAX}
                    step={1}
                    aria-label='同优先级权重'
                    className='h-8 w-24 font-mono tabular-nums'
                    value={draft.weight.value}
                    disabled={pending}
                    onChange={(event) => {
                      const raw = Math.round(Number(event.target.value))
                      if (!Number.isFinite(raw)) return
                      setDraft({
                        ...draft,
                        weight: {
                          own: true,
                          value: Math.min(
                            SLOT_WEIGHT_MAX,
                            Math.max(SLOT_WEIGHT_MIN, raw)
                          ),
                        },
                      })
                    }}
                  />
                </div>
              </KnobRow>
              <KnobRow
                label='工作时段'
                desc='只在此时段内接单，窗口外此号不参与调度（模拟真人作息）。开始晚于结束 = 跨夜班次；时区跟随实例。'
                inheritedText='全天'
                own={draft.hours.own}
                onOwnChange={(own) =>
                  setDraft({ ...draft, hours: { ...draft.hours, own } })
                }
                disabled={pending}
              >
                <div className='flex flex-wrap items-center gap-2'>
                  <Input
                    type='time'
                    aria-label='开工时间'
                    className='h-8 w-28'
                    value={draft.hours.start}
                    disabled={pending}
                    onChange={(event) =>
                      setDraft({
                        ...draft,
                        hours: {
                          ...draft.hours,
                          start: event.target.value,
                        },
                      })
                    }
                  />
                  <span className='text-xs text-muted-foreground'>至</span>
                  <Input
                    type='time'
                    aria-label='收工时间'
                    className='h-8 w-28'
                    value={draft.hours.end}
                    disabled={pending}
                    onChange={(event) =>
                      setDraft({
                        ...draft,
                        hours: {
                          ...draft.hours,
                          end: event.target.value,
                        },
                      })
                    }
                  />
                  <span className='text-[11px] text-muted-foreground'>
                    {vm.active_hours_timezone || vm.timezone || 'UTC'}
                  </span>
                </div>
                <ChipGroup
                  label='工作日预设'
                  value={dayPreset(draft.hours.days)}
                  options={[
                    ['all', '每天'],
                    ['weekday', '工作日'],
                    ['weekend', '周末'],
                    ['custom', '自定义'],
                  ]}
                  onChange={(preset) => {
                    if (preset === 'custom') return
                    setDraft({
                      ...draft,
                      hours: { ...draft.hours, days: DAY_PRESET_DAYS[preset] },
                    })
                  }}
                  disabled={pending}
                />
                <div className='flex flex-wrap gap-1.5'>
                  {DAY_LABELS.map((label, day) => {
                    const on = draft.hours.days.includes(day)
                    return (
                      <button
                        key={day}
                        type='button'
                        disabled={
                          pending || (on && draft.hours.days.length === 1)
                        }
                        onClick={() =>
                          setDraft({
                            ...draft,
                            hours: {
                              ...draft.hours,
                              days: on
                                ? draft.hours.days.filter((v) => v !== day)
                                : sortedDays([...draft.hours.days, day]),
                            },
                          })
                        }
                        className={cn(
                          'h-7 min-w-8 cursor-pointer rounded-md border px-2 text-xs transition-colors duration-150 outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50 disabled:cursor-not-allowed disabled:opacity-50 max-md:min-w-11',
                          on
                            ? 'border-primary bg-primary text-primary-foreground'
                            : 'border-border bg-background text-muted-foreground hover:border-primary/50 hover:text-foreground'
                        )}
                      >
                        {label}
                      </button>
                    )
                  })}
                </div>
              </KnobRow>
            </section>

            {!quotaBase ? null : (
              <section className='space-y-2'>
                <h4 className='text-xs font-medium text-muted-foreground'>
                  配额闸
                </h4>
                <div className='grid gap-2 sm:grid-cols-2'>
                  {quotaFieldsOf(vm).map(({ key, kind, label, desc }) => {
                    const k = draft.quota[key]
                    const row = (
                      <KnobRow
                        key={key}
                        label={label}
                        desc={desc}
                        inheritedText={fmtQuota(key, quotaBase[key])}
                        own={k.own}
                        onOwnChange={(own) => setQuota(key, { own })}
                        disabled={pending}
                      >
                        {kind === 'ratio' ? (
                          <ChipGroup
                            label={label}
                            value={Number(k.value)}
                            options={withCurrent(
                              RATIO_STEPS.map((p): [number, string] => [
                                p,
                                `${p}%`,
                              ]),
                              Number(k.value)
                            )}
                            onChange={(value) => setQuota(key, { value })}
                            disabled={pending}
                          />
                        ) : kind === 'int' ? (
                          <fieldset
                            disabled={pending}
                            className='min-w-0 space-y-2 border-0 p-0'
                          >
                            <StepperSetting
                              id={`vm-quota-${key}`}
                              label='每日上限'
                              value={Number(k.value)}
                              min={0}
                              max={DAILY_SESSION_LIMIT_MAX}
                              unit='个'
                              fallback={0}
                              onChange={(value) => setQuota(key, { value })}
                            />
                            <ChipGroup
                              label={`${label}常用值`}
                              value={Number(k.value)}
                              options={withCurrent(
                                DAILY_SESSION_STEPS,
                                Number(k.value)
                              )}
                              onChange={(value) => setQuota(key, { value })}
                              disabled={pending}
                            />
                          </fieldset>
                        ) : (
                          <ChipGroup
                            label={label}
                            value={k.value ? 'on' : 'off'}
                            options={[
                              ['on', '开'],
                              ['off', '关'],
                            ]}
                            onChange={(v) =>
                              setQuota(key, { value: v === 'on' })
                            }
                            disabled={pending}
                          />
                        )}
                      </KnobRow>
                    )
                    return kind === 'int' ? (
                      <div key={key} className='sm:col-span-2'>
                        {row}
                      </div>
                    ) : (
                      row
                    )
                  })}
                </div>
              </section>
            )}
          </div>

          <DialogFooter className='sm:justify-between'>
            <Button
              size='sm'
              variant='outline'
              className='cursor-pointer'
              disabled={pending}
              onClick={allInherit}
            >
              全部改回跟随
            </Button>
            <div className='flex gap-2'>
              <Button
                size='sm'
                variant='outline'
                className='cursor-pointer'
                disabled={pending}
                onClick={() => setOpen(false)}
              >
                取消
              </Button>
              <Button
                size='sm'
                className='cursor-pointer'
                disabled={pending}
                onClick={submit}
              >
                {pending ? '保存中…' : '保存'}
              </Button>
            </div>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </>
  )
}
