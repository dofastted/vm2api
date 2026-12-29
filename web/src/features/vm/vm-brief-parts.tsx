import type { Vm } from '@/types/panel-vm'
import { credTypeOf } from '@/lib/cred-type'
import { expiresAtToMs } from '@/lib/fable-status'
import { compactGeminiPlanBadge, slotGeminiPlanLabel } from '@/lib/gemini-plan'
import { tierVisual } from '@/lib/tier-visual'
import {
  healthBuckets,
  slotState,
  type HealthTone,
  type SlotState,
} from '@/lib/vm-health'
import { claudeTier } from '@/lib/vm-status'
import { Button } from '@/components/ui/button'
import { usePanelCapabilities } from '@/features/auth/capabilities'
import { slotKernel } from './dataplane-contract'
import {
  codexCreditSnapshot,
  codexCreditsFresh,
  describeCodexCredits,
  hasCodexQuota,
  resetCreditsText,
} from './openai-credits'
import { useVmActions } from './vm-actions-context'
import {
  quotaLevel,
  quotaTip,
  shortWait,
  slotQuota,
  USAGE_LEVELS,
  usageLevel,
  weekTimeLeft,
  type QuotaReading,
  type SlotAction,
} from './vm-brief-model'
import type { VmListState } from './vm-rack-model'

/** 抽屉打开后要停在哪一段。 */
export type SlotSection = 'load' | 'actions'
export type OpenSlot = (vm: Vm, section?: SlotSection) => void

/** 状态标记：颜色之外再用形状区分，旁边必须有文字。 */
export function StateMark({ state }: { state: VmListState }) {
  return <i aria-hidden className={`ve-mk ${state}`} />
}

/** 成功率的文字颜色：95% 以上不着色，免得一屏都像在报警。 */
export const RATE_FG: Record<HealthTone, string> = {
  ok: '',
  caution: '',
  warn: 'text-[color:var(--status-warn)]',
  bad: 'text-[color:var(--status-bad)]',
  none: 'text-[color:var(--text-tertiary)]',
}

/** 套餐徽章。等级是分类，用淡底，颜色留给状态。 */
export function TierBadge({ vm }: { vm: Vm }) {
  const plan = slotGeminiPlanLabel(vm)
  const byKey = vm.gemini
    ? vm.gemini.auth_method === 'api_key'
    : credTypeOf(vm) === 'apikey'
  const label = byKey
    ? 'API Key'
    : vm.gemini
      ? compactGeminiPlanBadge(plan)
      : claudeTier(vm).label
  if (!label || label === '—') return null
  const tone =
    tierVisual(vm).accent ??
    (/Max|Ultra/.test(label) ? 'max' : /Pro/.test(label) ? 'pro' : undefined)
  return (
    <span className='ve-tier' data-tone={tone} title={plan ?? undefined}>
      {label}
    </span>
  )
}

/** 状态旁边的推理内核。 */
export function KernelTag({ vm }: { vm: Vm }) {
  const { label, title } = slotKernel(vm)
  return (
    <span data-slot-kernel={label} className='ve-kern' title={title}>
      {label}
    </span>
  )
}

/**
 * 剩余额度条，颜色按实际用量分四档；`left` 为 null 时画虚线槽，不冒充 0% 或 100%。
 * `week` 是七日条：按天分成七格，`timeLeft` 处的竖线是窗口剩余时间。
 */
export function LeftTrack({
  left,
  week = false,
  timeLeft = null,
}: {
  left: number | null
  week?: boolean
  timeLeft?: number | null
}) {
  if (left == null) return <div aria-hidden className='ve-tr' data-void='' />
  const track = (
    <div aria-hidden className='ve-tr' data-week={week ? '' : undefined}>
      <i data-use={usageLevel(left)} style={{ width: `${left}%` }} />
    </div>
  )
  if (timeLeft == null) return track
  return (
    <div aria-hidden className='ve-wk'>
      {track}
      <em style={{ left: `${timeLeft}%` }} />
    </div>
  )
}

/** 额度条颜色的图例。 */
export function UsageLegend() {
  return (
    <div className='ve-lg' aria-label='额度条颜色'>
      {USAGE_LEVELS.map(([level, label]) => (
        <span key={level}>
          <i data-use={level} />
          {label}
        </span>
      ))}
    </div>
  )
}

function QuotaMeter({ item, now }: { item: QuotaReading; now: number }) {
  const { label, left, note, reset } = item
  const wait =
    left != null && expiresAtToMs(reset) > now ? shortWait(reset, now) : null
  return (
    <div className='ve-mt' title={quotaTip(item, now)}>
      <div className='a'>
        <span>
          {label}
          <span className='sr-only'> 剩余</span>
        </span>
        {left == null ? (
          <span>{note}</span>
        ) : (
          <b data-level={quotaLevel(left)}>{Math.round(left)}%</b>
        )}
      </div>
      <LeftTrack
        left={left}
        week={item.key === '7d'}
        timeLeft={item.key === '7d' ? weekTimeLeft(reset, now) : null}
      />
      <div className='ve-ell'>{wait ? `${wait}后重置` : ' '}</div>
    </div>
  )
}

/** 一台槽的剩余额度。Fable 周额度放在抽屉和详细表里，这里只留主窗口。 */
export function QuotaSummary({ vm, now }: { vm: Vm; now: number }) {
  const quota = slotQuota(vm, now)
  if (quota.kind === 'text') {
    return (
      <div className='ve-note'>
        <b>{quota.title}</b>
        {quota.detail}
      </div>
    )
  }
  return (
    <div className='ve-qs'>
      {quota.items
        .filter((item) => item.key !== 'fable')
        .map((item) => (
          <QuotaMeter key={item.key} item={item} now={now} />
        ))}
      {quota.weeklyOnly ? (
        <div className='ve-mt'>
          <div className='ve-note'>
            <b>仅周额度</b>
            账号没有 5H 窗口
          </div>
        </div>
      ) : null}
    </div>
  )
}

/** 读数时效独立于可用状态，余额为零或上游限流时也要标明过期。 */
export function CodexBalance({ vm, now }: { vm: Vm; now: number }) {
  const { balanceText, fetchedAtMs, agoText } = describeCodexCredits(vm, now)
  const stale = codexCreditSnapshot(vm) && !codexCreditsFresh(fetchedAtMs, now)
  return (
    <>
      <span className='font-medium wrap-anywhere text-foreground'>
        {balanceText}
      </span>
      {stale || agoText ? (
        <span
          className={
            stale
              ? 'order-last text-[color:var(--status-warn)]'
              : 'order-last text-muted-foreground'
          }
          title={
            fetchedAtMs
              ? `查询时间 ${new Date(fetchedAtMs).toLocaleString()}`
              : undefined
          }
        >
          {stale ? '待刷新' : ''}
          {stale && agoText ? ' · ' : ''}
          {agoText}
        </span>
      ) : null}
    </>
  )
}

export function CodexCreditSummary({ vm, now }: { vm: Vm; now: number }) {
  if (usePanelCapabilities().readOnly || !hasCodexQuota(vm)) return null
  const credits = codexCreditSnapshot(vm)
  return (
    <span className='flex min-w-0 flex-wrap items-baseline gap-x-2 text-xs text-muted-foreground tabular-nums [.m-row_&]:ps-[18px]'>
      {!credits || credits.unlimited ? '积分 ' : null}
      <CodexBalance vm={vm} now={now} />
      <span className='whitespace-nowrap'>重置券 {resetCreditsText(vm)}</span>
    </span>
  )
}

/** 请求健康微柱：柱高是请求量（开方），颜色是错误率档位；没有请求只留底线刻度。 */
export function HealthPulse({
  raw,
  length = 48,
  height = 20,
}: {
  raw: ReadonlyArray<unknown> | null | undefined
  length?: number
  height?: number
}) {
  const buckets = healthBuckets(raw, length)
  const peak = Math.max(1, ...buckets.map(([ok, err]) => ok + err))
  const paths: Record<SlotState, string> = {
    ok: '',
    slow: '',
    down: '',
    none: '',
  }
  buckets.forEach((bucket, i) => {
    const n = bucket[0] + bucket[1]
    const bar = (n ? Math.max(4, Math.sqrt(n / peak) * height) : 1.5).toFixed(1)
    paths[slotState(bucket)] += `M${i * 4} ${height}v-${bar}h3v${bar}z`
  })
  return (
    <svg
      aria-hidden
      className='ve-pulse'
      viewBox={`0 0 ${length * 4 - 1} ${height}`}
      height={height}
      preserveAspectRatio='none'
    >
      {(Object.keys(paths) as SlotState[]).map((state) =>
        paths[state] ? (
          <path key={state} className={state} d={paths[state]} />
        ) : null
      )}
    </svg>
  )
}

/** 这台槽眼下最该做的一步。`switch` 由调用方放调度开关，不进这里。 */
export function SlotActionButton({
  vm,
  action,
  onOpen,
}: {
  vm: Vm
  action: Exclude<SlotAction, { kind: 'switch' }>
  onOpen: OpenSlot
}) {
  const actions = useVmActions()
  if (action.kind === 'link') {
    return (
      <Button asChild size='sm' variant='outline'>
        <a href={action.url} target='_blank' rel='noreferrer'>
          {action.label}
        </a>
      </Button>
    )
  }
  const busy =
    (action.kind === 'recover' && actions.recoveringId === vm.id) ||
    (action.kind === 'enable' && actions.enablingId === vm.id)
  const run = (trigger: HTMLElement) => {
    switch (action.kind) {
      case 'occupancy':
        return onOpen(vm, 'load')
      case 'recover':
        return actions.recover(vm, trigger)
      case 'service':
        return actions.openRecovery(vm)
      case 'reauth':
        return actions.openReauth(vm, trigger)
      case 'detail':
        return actions.openDetail(vm)
      case 'enable':
        return actions.enableGemini?.(vm)
    }
  }
  return (
    <Button
      type='button'
      size='sm'
      variant='outline'
      loading={busy}
      disabled={busy}
      data-slot-action={action.kind}
      onClick={(e) => run(e.currentTarget)}
    >
      {action.label}
    </Button>
  )
}
