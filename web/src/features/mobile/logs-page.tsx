import {
  useCallback,
  useEffect,
  useMemo,
  useState,
  type ComponentProps,
  type ReactNode,
  type Ref,
} from 'react'
import { useQuery } from '@tanstack/react-query'
import { canOpenPath } from '@/config/nav'
import type { UsageLogRow } from '@/types/panel-usage-logs'
import {
  Download,
  Expand,
  Pause,
  Play,
  RefreshCw,
  SlidersHorizontal,
  X,
} from 'lucide-react'
import { toast } from 'sonner'
import {
  formatCurrency,
  formatDuration,
  formatTokenAmount,
  isNonBillingEndpoint,
} from '@/lib/usage-format'
import { Button } from '@/components/ui/button'
import { Main } from '@/components/layout/main'
import { meQueryOptions } from '@/features/auth/queries'
import { UsageLogsFilters } from '@/features/logs/filters/usage-logs-filters'
import {
  displayInputTokens,
  finalProviderName,
  isCommittedFailure,
  isInFlightLog,
  livePhaseLabel,
  liveProviderName,
  resolveLiveMeta,
  resolveModelAuditDisplay,
} from '@/features/logs/log-display'
import type { LogsAppearancePrefs } from '@/features/logs/logs-display-prefs'
import { RelativeTime } from '@/features/logs/relative-time'
import { activeFilterCount, type LogsFilterState } from '@/features/logs/search'
import {
  imageAmount,
  LiveElapsedDuration,
  rowInlineError,
  type LogCard,
  type OpenDetail,
  type VirtualizedLogsTable,
} from '@/features/logs/virtualized-logs-table'
import { useVmSlots } from '@/features/vm/use-vm-slots'
import { useVmListDialogs } from '@/features/vm/vm-list-dialogs'
import { BottomSheet } from './bottom-sheet'
import { HeaderActions } from './header-slot'
import { SlotStage } from './slot-stage'

/** 一行文字的高度，跟着日志自己的字号走；和 mobile.css 的 --log-line 对应。 */
const LINE: Record<LogsAppearancePrefs['fontSize'], number> = {
  xs: 19,
  sm: 20,
  md: 22,
  lg: 24,
}
/** 上下留白、行间距和底边线。 */
const ROW_CHROME = 29
const OPEN_EXTRA = 124

function cost(row: UsageLogRow): string {
  if (row.costBreakdown?.imageBilling) return imageAmount(row)
  if (isNonBillingEndpoint(row.endpoint)) return '不计费'
  if (row.costUsd == null) return ''
  return formatCurrency(row.actualCostUsd ?? row.costUsd, 4)
}

/** 日志里的 Gemini 编号带前缀，虚拟机清单里不带。 */
const slotIdOf = (row: UsageLogRow) =>
  String(resolveLiveMeta(row).vmId || row.vmId || '').replace(
    /^gemini:(?=gemini-)/i,
    ''
  )

function LogRow({
  row,
  open,
  timeMode,
  onToggle,
  onOpenDetail,
  onOpenVm,
}: {
  row: UsageLogRow
  open: boolean
  timeMode: 'relative' | 'absolute'
  onToggle: () => void
  onOpenDetail: OpenDetail
  onOpenVm?: (id: string) => void
}) {
  const inFlight = isInFlightLog(row)
  const live = inFlight ? resolveLiveMeta(row) : null
  const failed =
    !inFlight &&
    ((row.statusCode ?? 0) >= 400 ||
      isCommittedFailure(row.statusCode, row.finalState))
  const error = rowInlineError(row, inFlight)
  const slot = inFlight ? liveProviderName(row) : finalProviderName(row)
  const vmId = slotIdOf(row)
  const ttft = live?.ttftMs ?? row.ttftMs
  return (
    <div className='m-log'>
      <button type='button' aria-expanded={open} onClick={onToggle}>
        <span className='l1'>
          <b data-state={inFlight ? 'run' : failed ? 'bad' : 'ok'}>
            {inFlight
              ? livePhaseLabel(live?.phase)
              : (row.statusCode ?? '未知')}
          </b>
          <span className='model'>
            {resolveModelAuditDisplay(row).primaryBillingModel ||
              row.endpoint ||
              '-'}
          </span>
          <RelativeTime date={row.createdAt} mode={timeMode} fallback='-' />
        </span>
        <span className='l2'>
          <span className='ve-ell'>{row.keyName || row.userName || '—'}</span>
          <span className='flex-none'>{slot}</span>
          <span className='flex-none'>
            {live?.startedAtMs != null ? (
              <LiveElapsedDuration
                startedAtMs={live.startedAtMs}
                fallbackDurationMs={row.durationMs}
              />
            ) : (
              formatDuration(row.durationMs)
            )}
          </span>
          <b>{cost(row)}</b>
        </span>
        {error ? <span className='err ve-ell'>{error}</span> : null}
      </button>
      {open ? (
        <div className='more'>
          <dl>
            {(
              [
                ['首字', ttft ? formatDuration(ttft) : '—'],
                ['输入', formatTokenAmount(displayInputTokens(row))],
                ['输出', formatTokenAmount(row.outputTokens)],
                ['缓存读', formatTokenAmount(row.cacheReadInputTokens)],
              ] as const
            ).map(([label, value]) => (
              <div key={label}>
                <dt>{label}</dt>
                <dd>{value}</dd>
              </div>
            ))}
          </dl>
          <div className='flex gap-2'>
            {onOpenVm && vmId ? (
              <Button
                type='button'
                variant='outline'
                onClick={() => onOpenVm(vmId)}
              >
                <span className='ve-ell'>打开 {slot}</span>
              </Button>
            ) : null}
            <Button
              type='button'
              variant='outline'
              onClick={(event) =>
                onOpenDetail(row, { event, triggerEl: event.currentTarget })
              }
            >
              完整详情
            </Button>
          </div>
        </div>
      ) : null}
    </div>
  )
}

/** 在日志上面直接打开那台机器。点了才取虚拟机清单。 */
function LogSlot({ id, onClose }: { id: string; onClose: () => void }) {
  const [opened, setOpened] = useState<{ id: string } | null>({ id })
  // 面板关掉后不再按 5 秒一次刷新。
  const data = useVmSlots({ live: opened != null })
  const dialogs = useVmListDialogs()
  const missing = data.loaded && !data.slots.some((vm) => vm.id === id)
  useEffect(() => {
    if (!missing) return
    toast.error('这台虚拟机已经不在列表里')
    onClose()
  }, [missing, onClose])
  return data.loaded && !missing ? (
    <SlotStage
      data={data}
      dialogs={dialogs}
      order={[]}
      opened={opened}
      onOpen={setOpened}
    >
      {null}
    </SlotStage>
  ) : null
}

/** 手机版日志。数据、实时更新和各个弹窗都在 `LogsPage`，这里只管排版。 */
export function MobileLogs({
  filters,
  filterCount,
  isAdmin,
  updating,
  onUpdatingChange,
  liveBadge,
  menuRef,
  appearance,
  sessions,
  errors,
  stats,
  appearanceControls,
  renderTable,
  onApply,
  onReset,
  onOpenDetail,
  onExport,
  onFullscreen,
  onRefresh,
}: {
  filters: LogsFilterState
  filterCount: number
  isAdmin: boolean
  updating: boolean
  onUpdatingChange: (updating: boolean) => void
  liveBadge: ReactNode
  /** 退出全屏后焦点回到这个按钮。 */
  menuRef: Ref<HTMLButtonElement>
  appearance: LogsAppearancePrefs
  sessions: ReactNode
  errors: ReactNode
  stats: ReactNode
  appearanceControls: ReactNode
  renderTable: (
    extra: Pick<
      ComponentProps<typeof VirtualizedLogsTable>,
      'card' | 'inFlightOnly' | 'bodyClassName'
    >
  ) => ReactNode
  onApply: (filters: LogsFilterState) => void
  onReset: () => void
  onOpenDetail: OpenDetail
  /** 没有导出权限时不传。 */
  onExport?: () => void
  onFullscreen: () => void
  onRefresh: () => void
}) {
  const me = useQuery(meQueryOptions())
  const canOpenVm = me.data != null && canOpenPath(me.data.views, '/vm')
  const [panel, setPanel] = useState(false)
  const [running, setRunning] = useState(false)
  const [openKey, setOpenKey] = useState<string | null>(null)
  const [slot, setSlot] = useState<{ id: string; seq: number } | null>(null)
  useEffect(() => {
    document.title = '日志 · vm2api'
  }, [])
  // 在面板里点了会话、错误类或虚拟机，筛选就变了：收起面板，露出结果。
  const [seen, setSeen] = useState(filters)
  if (filters !== seen) {
    setSeen(filters)
    setPanel(false)
  }
  const line = LINE[appearance.fontSize]
  const openVm = useCallback(
    (id: string) => setSlot((prev) => ({ id, seq: (prev?.seq ?? 0) + 1 })),
    []
  )
  const closeVm = useCallback(() => setSlot(null), [])
  const card = useMemo<LogCard>(
    () => ({
      height: (row) =>
        ROW_CHROME +
        line * 2 +
        (rowInlineError(row, isInFlightLog(row)) ? line + 4 : 0) +
        (row.id === openKey ? OPEN_EXTRA : 0),
      render: (row, timeMode) => (
        <LogRow
          row={row}
          open={row.id === openKey}
          timeMode={timeMode}
          onToggle={() => setOpenKey(row.id === openKey ? null : row.id)}
          onOpenDetail={onOpenDetail}
          onOpenVm={canOpenVm ? openVm : undefined}
        />
      ),
    }),
    [line, openKey, onOpenDetail, canOpenVm, openVm]
  )
  const view = running ? 'run' : filters.failedOnly ? 'fail' : 'all'
  const show = (next: typeof view) => {
    setRunning(next === 'run')
    const failedOnly = next === 'fail' || undefined
    if (failedOnly !== (filters.failedOnly || undefined))
      onApply({ ...filters, failedOnly })
  }
  // 「只看失败」已经在上面那排显示了，不重复算。
  const extra = activeFilterCount({ ...filters, failedOnly: undefined })
  const act = (run: () => void) => () => {
    setPanel(false)
    run()
  }

  return (
    <Main fluid className='vm-ed ve-page m-page m-logs'>
      <h1 className='sr-only'>日志</h1>
      <HeaderActions>
        <button
          type='button'
          className='m-act'
          onClick={() => onUpdatingChange(!updating)}
        >
          {updating ? <Pause aria-hidden /> : <Play aria-hidden />}
          {updating ? '暂停更新' : '继续更新'}
        </button>
        <button
          ref={menuRef}
          type='button'
          className='m-x'
          aria-label='筛选和操作'
          onClick={() => setPanel(true)}
        >
          <SlidersHorizontal aria-hidden />
        </button>
      </HeaderActions>
      <div className='m-stick'>
        <div role='group' aria-label='日志范围' className='m-seg'>
          {(
            [
              ['all', '全部'],
              ['fail', '只看失败'],
              ['run', '进行中'],
            ] as const
          ).map(([key, label]) => (
            <button
              key={key}
              type='button'
              aria-pressed={view === key}
              onClick={() => show(key)}
            >
              {label}
            </button>
          ))}
        </div>
        {extra ? (
          <button
            type='button'
            className='m-chip'
            onClick={() => onApply({ failedOnly: filters.failedOnly })}
          >
            正在按 {extra} 项条件筛选
            <X aria-hidden />
            <span className='sr-only'>清除</span>
          </button>
        ) : null}
      </div>
      <div className='m-logbox'>
        {renderTable({
          card,
          inFlightOnly: running,
          bodyClassName: 'h-auto! min-h-0 flex-1',
        })}
      </div>
      <BottomSheet
        open={panel}
        onOpenChange={setPanel}
        title='筛选和操作'
        className='m-tall'
      >
        <div className='m-body m-logpanel'>
          <ul className='m-acts'>
            <li>
              <button type='button' onClick={act(onRefresh)}>
                <RefreshCw aria-hidden />
                刷新日志
              </button>
            </li>
            {onExport ? (
              <li>
                <button type='button' onClick={act(onExport)}>
                  <Download aria-hidden />
                  导出
                </button>
              </li>
            ) : null}
            <li>
              <button type='button' onClick={act(onFullscreen)}>
                <Expand aria-hidden />
                全屏显示
              </button>
            </li>
          </ul>
          {liveBadge ? (
            <div className='m-line'>
              <span>实时更新</span>
              {liveBadge}
            </div>
          ) : null}
          {stats ? <section>{stats}</section> : null}
          <section>
            <h3>筛选{filterCount ? `（${filterCount} 项）` : ''}</h3>
            <UsageLogsFilters
              isAdmin={isAdmin}
              filters={filters}
              onApply={(next) => {
                setPanel(false)
                onApply(next)
              }}
              onReset={() => {
                setPanel(false)
                onReset()
              }}
            />
          </section>
          <section className='grid gap-3'>
            {sessions}
            {errors}
          </section>
          <section>
            <h3>日志外观</h3>
            {appearanceControls}
          </section>
        </div>
      </BottomSheet>
      {slot ? <LogSlot key={slot.seq} id={slot.id} onClose={closeVm} /> : null}
    </Main>
  )
}
