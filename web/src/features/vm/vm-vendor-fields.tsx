import { useMemo, type ReactNode } from 'react'
import type { Vm } from '@/types/panel-vm'
import { CircleHelp, Ticket } from 'lucide-react'
import { expiresAtToMs } from '@/lib/fable-status'
import { fmtAgo } from '@/lib/format'
import {
  geminiBusinessEvidenceValid,
  geminiEvidenceDetail,
  isGeminiQuotaUnprobeable,
} from '@/lib/gemini-account-status'
import { geminiPlanLabel } from '@/lib/gemini-plan'
import { summarizeGeminiQuotaFamilies } from '@/lib/gemini-quota-groups'
import { cn } from '@/lib/utils'
import { claudeTier } from '@/lib/vm-status'
import { useNow } from '@/hooks/use-now'
import { describeCodexCredits } from './openai-credits'
import type { ColumnId } from './vm-list-columns'
import type { VmKindFilter } from './vm-table'
import {
  codexWindowEvidence,
  vmWindows,
  type WindowReadout,
} from './vm-windows'

type Vendor = Exclude<VmKindFilter, 'all'>

export function ListPlan({ vm, mobile = false }: { vm: Vm; mobile?: boolean }) {
  const { key, text } = claudeTier(vm)
  if (key === 'none') return mobile ? null : '—'
  const pro = key === 'pro' || (key === 'codex' && text.startsWith('Pro '))
  return (
    <span
      className={cn(
        'rounded px-1.5 py-1 font-semibold',
        mobile
          ? 'max-w-[60%] truncate text-[11px] @min-[920px]/vms:hidden'
          : 'inline-block max-w-full text-xs wrap-anywhere',
        key === 'max'
          ? 'bg-[color:var(--tier-max-badge-bg)] text-[color:var(--tier-max-fg)]'
          : pro
            ? 'bg-[color:var(--tier-pro-badge-bg)] text-[color:var(--tier-pro-fg)]'
            : 'bg-muted text-muted-foreground'
      )}
    >
      {text}
    </span>
  )
}

function googleReadings(vm: Vm, now: number) {
  const env = vm.gemini
  if (
    !env ||
    env.auth_method === 'api_key' ||
    isGeminiQuotaUnprobeable(env) ||
    env.quota_status?.snapshot_state === 'stale'
  )
    return []
  return summarizeGeminiQuotaFamilies(env, now).filter(
    (family) => family.remainingPct != null
  )
}

function distribution(kind: Vendor, vms: Vm[], now: number) {
  if (kind === 'claude') {
    const counts = new Map([
      ['Max', 0],
      ['Pro', 0],
      ['Team', 0],
    ])
    let cards: number | null = null
    for (const vm of vms) {
      const tier = claudeTier(vm)
      const name = tier.key === 'none' ? '未知' : tier.text.split(' ')[0]
      counts.set(name, (counts.get(name) ?? 0) + 1)
      const available = vm.claude_reset_credits?.available_count
      if (available != null) cards = (cards ?? 0) + available
    }
    return {
      title: '订阅分布',
      headline: cards == null ? '重置卡未查询' : `已查到 ${cards} 张可用重置卡`,
      counts,
      colors: [
        'tier-max-solid',
        'tier-pro-solid',
        'chart-3',
        'chart-1',
        'chart-2',
        'chart-4',
        'muted-foreground',
      ],
    }
  }
  if (kind === 'gpt') {
    const counts = { 双窗口: 0, 单周: 0, 自定义: 0, 未确认: 0 }
    const modes = {
      standard: '双窗口',
      weekly_only: '单周',
      custom: '自定义',
      unconfirmed: '未确认',
    } as const
    for (const vm of vms) {
      const evidence = vm.has_token ? codexWindowEvidence(vm) : 'unconfirmed'
      counts[modes[evidence]]++
    }
    return {
      title: '额度窗口',
      headline: `${counts.单周} 个单周账号`,
      counts: new Map(
        Object.entries(counts).filter(
          ([label, count]) => label !== '未确认' || count > 0
        )
      ),
      colors: ['chart-2', 'chart-1', 'chart-3', 'muted-foreground'],
    }
  }
  const counts = { 有读数: 0, 未知: 0, 密钥: 0 }
  for (const vm of vms) {
    if (vm.gemini?.auth_method === 'api_key') counts.密钥++
    else if (googleReadings(vm, now).length) counts.有读数++
    else counts.未知++
  }
  return {
    title: '额度探测',
    headline: `${counts.未知} 个额度未知`,
    counts: new Map(Object.entries(counts)),
    colors: ['chart-1', 'chart-3', 'chart-2'],
  }
}

export function VendorSummary({ kind, vms }: { kind: Vendor; vms: Vm[] }) {
  const now = useNow(30_000, kind === 'gemini')
  const { title, headline, counts, colors } = useMemo(
    () => distribution(kind, vms, now),
    [kind, vms, now]
  )
  const parts = Array.from(counts, ([label, count], index) => ({
    label,
    count,
    background: `var(--${colors[index]})`,
  }))
  return (
    <div className='col-span-full flex items-center justify-between gap-2 border-t pt-2 @min-[920px]/vms:col-span-1 @min-[920px]/vms:block @min-[920px]/vms:border-0 @min-[920px]/vms:ps-[8%] @min-[920px]/vms:pt-0'>
      <div className='flex shrink-0 flex-wrap items-center justify-between gap-1'>
        <span className='text-muted-foreground'>{title}</span>
        <b className='sr-only font-semibold @min-[920px]/vms:not-sr-only'>
          {headline}
        </b>
      </div>
      <div
        aria-hidden
        className='my-3 hidden h-2.5 gap-0.5 overflow-hidden rounded bg-muted @min-[920px]/vms:flex'
      >
        {parts
          .filter(({ count }) => count > 0)
          .map(({ label, count, background }) => (
            <i key={label} style={{ background, flex: count }} />
          ))}
      </div>
      <div className='flex flex-wrap justify-end gap-x-2 gap-y-1 text-xs text-muted-foreground @min-[920px]/vms:justify-between'>
        {parts.map(({ label, count, background }) => (
          <span key={label} className='inline-flex items-center gap-1'>
            <i
              aria-hidden
              className='size-2 rounded-xs'
              style={{ background }}
            />
            {label}
            <b className='text-foreground'>{count}</b>
          </span>
        ))}
      </div>
    </div>
  )
}

function Meter({
  value,
  remaining = false,
}: {
  value: number
  remaining?: boolean
}) {
  const used = remaining ? 100 - value : value
  const tone = used >= 95 ? 'bad' : used >= 80 ? 'warn' : 'ok'
  return (
    <div
      className='flex min-w-0 flex-1 items-center gap-1 text-xs font-semibold'
      style={{ color: `var(--status-${tone})` }}
    >
      <span
        aria-hidden
        className='h-1.5 flex-1 overflow-hidden rounded bg-muted'
      >
        <i
          className='block h-full rounded'
          style={{
            width: `${value}%`,
            background: `var(--status-${tone}-solid)`,
          }}
        />
      </span>
      <span className='min-w-8 text-end'>{Math.round(value)}%</span>
    </div>
  )
}

function WindowUsage({
  reading,
  now,
  inline = false,
}: {
  reading?: WindowReadout
  now: number
  inline?: boolean
}) {
  const minutes = Math.ceil((expiresAtToMs(reading?.reset) - now) / 60000)
  const hours = Math.floor(minutes / 60)
  const countdown =
    hours >= 24
      ? `${Math.floor(hours / 24)}天${hours % 24}时`
      : `${hours ? `${hours}时` : ''}${minutes % 60}分`
  return (
    <div
      className={cn(
        'text-xs text-muted-foreground',
        inline ? 'flex items-center gap-2' : 'space-y-1'
      )}
    >
      {inline && (
        <b className='w-8 wrap-anywhere text-foreground'>{reading?.label}</b>
      )}
      {reading?.pct != null ? (
        <Meter value={reading.pct} />
      ) : (
        <span className='block flex-1 wrap-anywhere'>
          {reading?.note || '未查询'}
        </span>
      )}
      {minutes > 0 && (
        <span className={cn('block', inline && 'min-w-22 text-end')}>
          {countdown}后重置
        </span>
      )}
    </div>
  )
}

function Sessions({ vm }: { vm: Vm }) {
  const used = vm.session_active ?? vm.sessions?.active
  const max = vm.session_max ?? vm.sessions?.max
  return (
    <>
      {used ?? '—'} / {max === 0 ? '不限' : (max ?? '—')}
      {used != null && max != null && max > 0 && (
        <div
          aria-hidden
          className='mt-1 hidden h-1.5 max-w-28 gap-0.5 @min-[920px]/vms:flex'
        >
          {Array.from({ length: Math.min(max, 20) }, (_, i) => (
            <i
              key={i}
              className={cn(
                'flex-1 rounded-xs',
                i < (used / max) * Math.min(max, 20) ? 'bg-chart-2' : 'bg-muted'
              )}
            />
          ))}
        </div>
      )}
    </>
  )
}

const mobileLabel =
  'block text-xs text-muted-foreground @min-[920px]/vms:hidden'
const wide =
  'col-span-full space-y-1.5 border-y py-2 @min-[920px]/vms:col-span-1 @min-[920px]/vms:border-0 @min-[920px]/vms:py-0'

function GoogleQuota({ vm, now }: { vm: Vm; now: number }) {
  const env = vm.gemini
  if (env?.auth_method === 'api_key')
    return <span className='text-muted-foreground'>无订阅窗口</span>
  if (isGeminiQuotaUnprobeable(env))
    return (
      <span className='flex items-center gap-2 text-muted-foreground'>
        <CircleHelp className='size-4 shrink-0' />
        额度未知，按实际请求判断
      </span>
    )
  const readings = googleReadings(vm, now)
  if (!readings.length)
    return (
      <span className='text-muted-foreground'>
        {env?.quota_status?.snapshot_state === 'stale'
          ? '额度快照已过期，待刷新'
          : '额度未知'}
      </span>
    )
  return (
    <>
      <span className={mobileLabel}>模型系列剩余</span>
      {readings.map(({ key, label, remainingPct }) => (
        <div key={key} className='flex items-center gap-2 text-xs'>
          <span className='w-12'>{label}</span>
          <Meter value={remainingPct!} remaining />
        </div>
      ))}
    </>
  )
}

export type MiddleCells = Partial<Record<ColumnId, ReactNode>>

export function vendorCells(kind: Vendor, vm: Vm, now: number): MiddleCells {
  if (kind === 'gemini') {
    const env = vm.gemini
    const last = env?.last_business_success
    const valid = env && last && geminiBusinessEvidenceValid(env)
    return {
      access: (
        <div
          role='cell'
          className='col-span-full min-w-0 wrap-anywhere @min-[920px]/vms:col-span-1'
        >
          {!env ? (
            '—'
          ) : env.auth_method === 'api_key' ? (
            'API 密钥'
          ) : (
            <>
              {geminiPlanLabel(env?.account) || '—'}{' '}
              <span className='text-xs text-muted-foreground @min-[920px]/vms:block'>
                OAuth
              </span>
            </>
          )}
        </div>
      ),
      families: (
        <div role='cell' className={cn(wide, 'order-1')}>
          <GoogleQuota vm={vm} now={now} />
        </div>
      ),
      success: (
        <div
          role='cell'
          className='order-2 col-span-5 min-w-0 space-y-1 @min-[920px]/vms:col-span-1'
          title={env ? (geminiEvidenceDetail(env) ?? undefined) : undefined}
        >
          <span className={mobileLabel}>最近业务成功</span>
          {valid
            ? fmtAgo(last.finished_at, now) || '—'
            : last
              ? '记录已失效'
              : '暂无记录'}
          {valid && (
            <span className='hidden truncate text-xs text-muted-foreground @min-[920px]/vms:block'>
              {last.model}
            </span>
          )}
        </div>
      ),
    }
  }
  const windows = vmWindows(vm, now)
  const plan = (
    <div role='cell' className='hidden min-w-0 @min-[920px]/vms:block'>
      <ListPlan vm={vm} />
    </div>
  )
  if (kind === 'gpt') {
    const credits = describeCodexCredits(vm, now)
    const snapshot = vm.codex_credits
    const hasBalance =
      snapshot &&
      (snapshot.unlimited ||
        snapshot.has_credits != null ||
        snapshot.balance != null)
    return {
      plan,
      windows: (
        <div role='cell' className={wide}>
          <span className={mobileLabel}>额度已用</span>
          {windows.map((reading) => (
            <WindowUsage key={reading.key} reading={reading} now={now} inline />
          ))}
        </div>
      ),
      credits: (
        <div
          role='cell'
          className='order-1 min-w-0 space-y-1 wrap-anywhere @min-[920px]/vms:text-end'
          title={[credits.statusText, credits.agoText]
            .filter(Boolean)
            .join(' · ')}
        >
          <span className={mobileLabel}>积分余额</span>
          {hasBalance ? credits.balanceText.replace(/ 积分$/, '') : '未查询'}
        </div>
      ),
      sessions: (
        <div role='cell' className='order-2 space-y-1'>
          <span className={mobileLabel}>活跃会话</span>
          <Sessions vm={vm} />
        </div>
      ),
    }
  }
  const cards = vm.claude_reset_credits?.available_count
  const cells: MiddleCells = {
    subscription: plan,
    cards: (
      <div
        role='cell'
        className='order-4 col-span-5 space-y-1 @min-[920px]/vms:col-span-1'
      >
        <span className={mobileLabel}>可用重置卡</span>
        <span className='flex items-center gap-1.5'>
          <Ticket className='hidden size-4 text-muted-foreground @min-[920px]/vms:block' />
          {cards == null ? '未查询' : `${cards} 张`}
        </span>
      </div>
    ),
  }
  for (const key of ['5h', '7d', 'fable'] as const) {
    const reading = windows.find((w) => w.key === key)
    const noWindow =
      key === 'fable' &&
      vm.usage_has_fable === false &&
      reading?.note === '未探测'
    cells[key] = (
      <div
        role='cell'
        className={cn(
          'col-span-4 min-w-0 space-y-1 self-stretch @min-[920px]/vms:col-span-1 @min-[920px]/vms:self-center',
          key === '5h' ? 'order-1' : key === '7d' ? 'order-2' : 'order-3'
        )}
      >
        <span className={mobileLabel}>
          {key === 'fable' ? 'Fable' : key.toUpperCase()} 已用
        </span>
        {noWindow ? (
          <span className='text-xs text-muted-foreground'>无独立窗口</span>
        ) : (
          <WindowUsage reading={reading} now={now} />
        )}
      </div>
    )
  }
  return cells
}
