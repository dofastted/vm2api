import { useRef, useState, type KeyboardEvent } from 'react'
import type { Vm } from '@/types/panel-vm'
import { Activity, Clock3, Eye } from 'lucide-react'
import { fmtNum, fmtUsd } from '@/lib/format'
import { cn } from '@/lib/utils'
import { fmtHealthPct, healthBuckets, healthSummary } from '@/lib/vm-health'
import {
  slotCodeOf,
  slotCustomName,
  slotRawEmail,
  slotUnboundLabel,
} from '@/lib/vm-kind'
import {
  MAIN_POOL_LABELS,
  mainPoolOf,
  restrictionBadgeText,
  unavailableReasonLabel,
  poolStatus,
} from '@/lib/vm-status'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import { VmActionMenu } from './vm-action-menu'
import { useVmActions } from './vm-actions-context'
import type { VmBatchSelection } from './vm-batch-model'
import { VendorIcon } from './vm-overview'
import { VmRowDetail } from './vm-row-detail'
import { VM_STATES, vmListState } from './vm-table'

function HourlyHealth({ vm }: { vm: Vm }) {
  const buckets = healthBuckets(vm.health_24h)
  const { pct, req, err } = healthSummary(buckets)
  const hours = Array.from({ length: 24 }, (_, i) => {
    const [firstOk, firstFailed] = buckets[2 * i]
    const [secondOk, secondFailed] = buckets[2 * i + 1]
    const failures = firstFailed + secondFailed
    const count = firstOk + secondOk + failures
    const rate = count ? failures / count : 0
    return { count, tone: rate >= 0.2 ? 'bad' : rate >= 0.05 ? 'warn' : 'ok' }
  })
  const peak = Math.max(1, ...hours.map((h) => h.count))
  return (
    <div
      role='cell'
      className='col-span-full flex items-center gap-2 border-y py-2 @min-[920px]/vms:col-span-1 @min-[920px]/vms:border-0'
      title={req ? `近 24 小时 ${req} 次请求，失败 ${err} 次` : '24h 无请求'}
    >
      <span className='text-xs text-muted-foreground @min-[920px]/vms:sr-only'>
        24 小时成功率
      </span>
      <div
        aria-hidden
        className='flex h-5 flex-1 items-end gap-0.5 @min-[920px]/vms:h-6 @min-[920px]/vms:max-w-40'
      >
        {hours.map(({ count, tone }, i) => (
          <i
            key={i}
            className='min-h-[3px] flex-1 rounded-t-xs bg-muted'
            style={{
              height: `${(100 * count) / peak}%`,
              backgroundColor: count
                ? `var(--status-${tone}-solid)`
                : undefined,
            }}
          />
        ))}
      </div>
      <b className='min-w-12 text-end font-semibold'>{fmtHealthPct(pct)}</b>
    </div>
  )
}

function SlotStatus({ vm }: { vm: Vm }) {
  const key = vmListState(vm)
  const { tone, label } = VM_STATES[key]
  const reason =
    key === 'unavailable'
      ? vm.unschedulable_text ||
        vm.unavailable_reasons?.map(unavailableReasonLabel).join(' / ') ||
        poolStatus(vm).text
      : restrictionBadgeText(vm)
  return (
    <div
      role='cell'
      className='min-w-0 text-end text-xs @min-[920px]/vms:text-start'
    >
      <span
        className='inline-flex items-center gap-1.5 rounded-full px-2.5 py-1 font-semibold'
        style={{
          color: `var(--status-${tone})`,
          background: `var(--status-${tone}-bg)`,
        }}
      >
        <i className='size-1.5 rounded-full bg-current' />
        {label}
      </span>
      {reason && reason !== label && (
        <span
          className='mt-1 block truncate text-muted-foreground'
          title={reason}
        >
          {reason}
        </span>
      )}
    </div>
  )
}

function Account({ vm, onDetail }: { vm: Vm; onDetail: () => void }) {
  const pool = mainPoolOf(vm)
  const email = slotRawEmail(vm)
  const code = slotCodeOf(vm)
  const name = slotCustomName(vm) || code || vm.id
  return (
    <button
      type='button'
      data-vm-name
      onClick={onDetail}
      className='flex min-h-11 min-w-0 items-center gap-2 rounded text-start hover:text-primary focus-visible:outline-ring sm:gap-3'
      title={[name, code === name ? null : code, email]
        .filter(Boolean)
        .join(' · ')}
    >
      <span
        role='img'
        aria-label={MAIN_POOL_LABELS[pool]}
        className={cn(
          'grid size-9 shrink-0 place-items-center rounded-xl',
          pool === 'google'
            ? 'bg-chart-2/10'
            : pool === 'openai'
              ? 'bg-chart-1/10'
              : 'bg-brand-anthropic/15'
        )}
      >
        <VendorIcon pool={pool} className='size-[22px]' />
      </span>
      <span className='min-w-0 space-y-1'>
        <span className='flex items-baseline gap-2'>
          <strong className='truncate text-sm font-semibold'>{name}</strong>
          {code && name !== code && (
            <span className='shrink-0 font-mono text-xs text-muted-foreground'>
              {code}
            </span>
          )}
        </span>
        <span className='block truncate text-xs text-muted-foreground'>
          {email || slotUnboundLabel(vm)}
        </span>
      </span>
    </button>
  )
}

const pageSize = 20
export function pageRows(vms: Vm[], page: number) {
  const pages = Math.ceil(vms.length / pageSize)
  const current = Math.max(1, Math.min(page, pages))
  return {
    pages,
    current,
    rows: vms.slice((current - 1) * pageSize, current * pageSize),
  }
}
const grid =
  'grid items-center gap-x-2 @min-[920px]/vms:grid-cols-[minmax(190px,2fr)_minmax(80px,0.85fr)_1fr_minmax(145px,1.65fr)_0.85fr_1.1fr_0.9fr_88px] @min-[920px]/vms:gap-x-4 @min-[920px]/vms:px-5'
const headers = [
  '槽位与账号',
  '状态',
  '在途 / 排队',
  '近 24 小时成功率',
  '今日请求',
  '今日用量 · Token',
  '今日费用',
  '操作',
]
const mobileLabel =
  'block text-xs text-muted-foreground @min-[920px]/vms:hidden'

export function VmTable({
  vms,
  selection,
  maxTokens = 0,
  page = 1,
  onPage,
}: {
  vms: Vm[]
  selection?: VmBatchSelection
  maxTokens?: number
  page?: number
  onPage?: (page: number) => void
}) {
  const { openDetail } = useVmActions()
  const [expanded, setExpanded] = useState<string | null>(null)
  const now = useNow(30_000, expanded !== null)
  const table = useRef<HTMLDivElement>(null)
  const { pages, current, rows } = pageRows(vms, page)
  const selected = selection
    ? rows.filter((vm) => selection.selectedIds.has(vm.id)).length
    : 0
  function turn(next: number) {
    setExpanded(null)
    onPage?.(next)
    table.current?.scrollIntoView({ block: 'start' })
    table.current?.focus({ preventScroll: true })
  }
  function handleKey(e: KeyboardEvent<HTMLDivElement>, vm: Vm, index: number) {
    if (e.defaultPrevented || !e.currentTarget.contains(e.target as Node))
      return
    if (e.key === 'Escape' && expanded === vm.id) {
      e.preventDefault()
      setExpanded(null)
      e.currentTarget
        .querySelector<HTMLButtonElement>('[data-quick-look]')
        ?.focus()
      return
    }
    if (
      !(e.target instanceof Element) ||
      !e.target.closest('[data-vm-name],[data-quick-look]')
    )
      return
    if (e.key === 'Enter' && e.shiftKey) {
      e.preventDefault()
      openDetail(vm)
      return
    }
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault()
      table.current
        ?.querySelectorAll<HTMLButtonElement>('[data-vm-name]')
        [index + (e.key === 'ArrowDown' ? 1 : -1)]?.focus()
    }
  }
  return (
    <>
      <div
        role='table'
        ref={table}
        tabIndex={-1}
        aria-label='槽位列表'
        className='scroll-mt-[var(--vm-offset)] space-y-2.5 outline-none [--vm-offset:calc(var(--app-header-height)+var(--vm-toolbar-height,56px)+8px)] md:[--vm-offset:calc(72px+var(--vm-toolbar-height,56px))] @min-[920px]/vms:space-y-0 @min-[920px]/vms:[--vm-offset:112px] [&_button]:scroll-mt-[var(--vm-offset)]'
        onFocusCapture={(event) => {
          if (
            event.target !== event.currentTarget &&
            event.currentTarget.contains(event.target)
          ) {
            event.target.scrollIntoView({ block: 'nearest' })
          }
        }}
      >
        <div
          role='row'
          className={cn(
            grid,
            'sticky top-16 z-[1] hidden min-h-10 border-y bg-muted px-5 text-xs font-semibold text-muted-foreground @min-[920px]/vms:grid'
          )}
        >
          {headers.map((name, index) => (
            <div
              role='columnheader'
              key={name}
              className={cn(
                index >= 4 ? 'text-end' : 'flex items-center gap-2'
              )}
            >
              {!index && selection && (
                <Checkbox
                  checked={
                    selected === rows.length
                      ? true
                      : selected > 0
                        ? 'indeterminate'
                        : false
                  }
                  aria-label='全选本页槽位'
                  onCheckedChange={(checked) =>
                    selection.onToggleMany?.(
                      rows.map((vm) => vm.id),
                      checked === true
                    )
                  }
                />
              )}
              {name}
            </div>
          ))}
        </div>
        {rows.map((vm, index) => {
          const open = expanded === vm.id
          const checked = selection?.selectedIds.has(vm.id)
          const detailId = `vm-row-detail-${vm.id}`
          return (
            <div
              key={vm.id}
              role='rowgroup'
              onKeyDown={(event) => handleKey(event, vm, index)}
              className='rounded-xl border bg-card shadow-xs @min-[920px]/vms:rounded-none @min-[920px]/vms:border-0 @min-[920px]/vms:shadow-none @min-[920px]/vms:not-last:border-b'
            >
              <div
                role='row'
                data-vm-row
                aria-selected={checked}
                className={cn(
                  grid,
                  'grid-cols-[1fr_1fr_1fr_88px] gap-y-2 rounded-xl p-3 text-[13px] tabular-nums hover:bg-muted/30 aria-selected:bg-primary/5 @min-[920px]/vms:min-h-[75px] @min-[920px]/vms:rounded-none'
                )}
              >
                <div
                  role='cell'
                  className='col-span-3 flex min-w-0 items-center gap-2 @min-[920px]/vms:col-span-1'
                >
                  {selection && (
                    <Checkbox
                      checked={checked}
                      aria-label={`选择 ${vm.name || vm.id}`}
                      onClick={(event) =>
                        selection.onToggle(vm.id, event.shiftKey)
                      }
                    />
                  )}
                  <Account vm={vm} onDetail={() => openDetail(vm)} />
                </div>
                <SlotStatus vm={vm} />
                <div
                  role='cell'
                  className='hidden items-center gap-1.5 @min-[920px]/vms:flex'
                >
                  <Activity aria-hidden className='size-3.5 text-chart-2' />
                  <span className='sr-only'>在途</span>
                  {vm.inflight ?? '—'}{' '}
                  <Clock3
                    aria-hidden
                    className='ms-1 size-3 text-muted-foreground'
                  />
                  <span className='sr-only'>排队</span>
                  {vm.queue_depth ?? '—'}
                </div>
                <HourlyHealth vm={vm} />
                <div
                  role='cell'
                  className='space-y-1 @min-[920px]/vms:text-end'
                >
                  <span className={mobileLabel}>今日请求</span>
                  {vm.today_requests?.toLocaleString('en-US') ?? '—'}
                </div>
                <div
                  role='cell'
                  className='space-y-1 @min-[920px]/vms:text-end'
                  title={vm.today_tokens?.toLocaleString('en-US')}
                >
                  <span className={mobileLabel}>今日用量</span>
                  {vm.today_tokens == null ? '—' : fmtNum(vm.today_tokens)}
                  {vm.today_tokens != null && (
                    <div
                      aria-hidden
                      className='ms-auto mt-1.5 hidden h-1 max-w-28 overflow-hidden rounded bg-muted @min-[920px]/vms:block'
                    >
                      <div
                        className='h-full rounded bg-chart-2/80'
                        style={{
                          width: `${maxTokens ? (vm.today_tokens / maxTokens) * 100 : 0}%`,
                        }}
                      />
                    </div>
                  )}
                </div>
                <div
                  role='cell'
                  className='space-y-1 @min-[920px]/vms:text-end'
                >
                  <span className={mobileLabel}>今日费用</span>
                  <strong className='font-semibold'>
                    {vm.today_cost == null ? '—' : fmtUsd(vm.today_cost, 2)}
                  </strong>
                </div>
                <div
                  role='cell'
                  className='flex justify-end text-muted-foreground'
                >
                  <Button
                    variant='ghost'
                    size='icon'
                    className='size-11 sm:size-9'
                    data-quick-look
                    aria-expanded={open}
                    aria-controls={open ? detailId : undefined}
                    aria-label={`${open ? '收起' : '展开'} ${vm.id} 明细`}
                    title='快看'
                    onClick={() => setExpanded(open ? null : vm.id)}
                  >
                    <Eye />
                  </Button>
                  <VmActionMenu
                    vm={vm}
                    className='size-11 sm:size-9 pointer-coarse:size-11'
                  />
                </div>
              </div>
              {open && (
                <div role='row'>
                  <div role='cell' aria-colspan={headers.length}>
                    <VmRowDetail
                      id={detailId}
                      vm={vm}
                      now={now}
                      onOpenDetail={() => openDetail(vm)}
                    />
                  </div>
                </div>
              )}
            </div>
          )
        })}
      </div>
      {pages > 1 && (
        <nav
          aria-label='槽位分页'
          className='flex items-center justify-end gap-3 border-t p-3 text-sm'
        >
          <span aria-live='polite'>
            共 {vms.length} 个 · {current} / {pages}
          </span>
          <Button
            variant='outline'
            disabled={current === 1}
            onClick={() => turn(current - 1)}
          >
            上一页
          </Button>
          <Button
            variant='outline'
            disabled={current === pages}
            onClick={() => turn(current + 1)}
          >
            下一页
          </Button>
        </nav>
      )}
    </>
  )
}
