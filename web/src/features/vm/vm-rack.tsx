import { lazy, Suspense, useEffect, useMemo, useRef, useState } from 'react'
import type { UsageAccountRow } from '@/types/panel-usage'
import type { Vm } from '@/types/panel-vm'
import { Plus, Server } from 'lucide-react'
import { fmtNum, fmtUsd } from '@/lib/format'
import { cn } from '@/lib/utils'
import { isCodexVm } from '@/lib/vm-kind'
import type { FleetGroup } from '@/lib/vm-status'
import { useNow } from '@/hooks/use-now'
import {
  DEFAULT_VIRTUAL_WINDOW_RECT,
  LIST_VIRTUALIZE_THRESHOLD,
  useResponsiveGridColumns,
} from '@/hooks/virtual-layout'
import { StatusMark } from '@/components/status-mark'
import { usePanelCapabilities } from '@/features/auth/capabilities'
import type { VmBatchSelection } from '@/features/vm/vm-batch-selection'
import type { VmPageTheme } from '@/features/vm/vm-page-theme'
import { VmBlade, type RackSize } from '@/features/vm/vm-rack-blade'
import {
  buildRacks,
  rackTotals,
  type Rack,
  type VmZoneFilter,
} from '@/features/vm/vm-rack-model'
import { VmUnit } from '@/features/vm/vm-rack-unit'

/** 机架头仅展示顶层二态（可用 / 不可用），受限归属可用并自动沉底。 */
const GROUP_SWATCH: { key: FleetGroup; label: string; color: string }[] = [
  { key: 'available', label: '可用', color: 'var(--status-ok-solid)' },
  { key: 'unavailable', label: '不可用', color: 'var(--status-bad-solid)' },
]

const BLADE_MIN: Record<RackSize, string> = {
  s: '168px',
  m: '300px',
  l: '380px',
}

const BLADE_MIN_PX: Record<RackSize, number> = {
  s: 168,
  m: 300,
  l: 380,
}

const BLADE_ROW_HEIGHT_PX: Record<RackSize, number> = {
  s: 144,
  m: 260,
  l: 300,
}

export type ZoneRows = {
  /** 已滚出视口上方、下方的占位高度。 */
  top: number
  bottom: number
  rows: { index: number; key: React.Key }[]
  measure?: (el: Element | null) => void
}

export type ZoneRowsProps = {
  containerRef: React.RefObject<HTMLDivElement | null>
  rowCount: number
  cols: number
  rowHeight: number
  children: (state: ZoneRows) => React.ReactNode
}

const ROW_GAP = 8

const VirtualZoneRows = lazy(() =>
  import('@/features/vm/vm-rack-virtual').then((m) => ({
    default: m.VirtualZoneRows,
  }))
)

/** 滚动前只画首屏几行，其余按估高占位；第一次滚动才下载虚拟化库。接管时只换要画的行，
 * 已有卡片不重新挂载，键盘焦点和打开的菜单都不丢。 */
function ZoneRowsSlot(props: ZoneRowsProps) {
  const [scrolled, setScrolled] = useState(false)
  const [live, setLive] = useState<ZoneRows | null>(null)
  useEffect(() => {
    // capture：弹窗里的滚动区不冒泡到 window，也要接到。
    const start = () => setScrolled(true)
    const options = { capture: true, once: true, passive: true }
    window.addEventListener('scroll', start, options)
    window.addEventListener('resize', start, options)
    return () => {
      window.removeEventListener('scroll', start, options)
      window.removeEventListener('resize', start, options)
    }
  }, [])
  const { rowCount, rowHeight, children } = props
  const shown = Math.min(
    rowCount,
    Math.ceil(
      Math.max(
        DEFAULT_VIRTUAL_WINDOW_RECT.height,
        typeof window === 'undefined' ? 0 : window.innerHeight
      ) / rowHeight
    ) + 3
  )
  const first: ZoneRows = {
    top: 0,
    bottom: (rowCount - shown) * (rowHeight + ROW_GAP),
    rows: Array.from({ length: shown }, (_, index) => ({ index, key: index })),
  }
  return (
    <>
      {children(live ?? first)}
      {scrolled ? (
        <Suspense fallback={null}>
          <VirtualZoneRows {...props} onRows={setLive} />
        </Suspense>
      ) : null}
    </>
  )
}

function RackZoneGrid({
  zoneVms,
  accounts,
  size,
  now,
  showSlotCode,
  theme,
  selectedIds,
  onToggleSelect,
}: {
  zoneVms: Vm[]
  accounts?: UsageAccountRow[]
  size: RackSize
  now: number
  showSlotCode: boolean
  theme: VmPageTheme
  selectedIds?: ReadonlySet<string>
  onToggleSelect?: (id: string, shiftKey: boolean) => void
}) {
  const containerRef = useRef<HTMLDivElement | null>(null)
  const shouldVirtualize = zoneVms.length > LIST_VIRTUALIZE_THRESHOLD
  const cols = useResponsiveGridColumns(
    containerRef,
    BLADE_MIN_PX[size],
    8,
    shouldVirtualize
  )
  const renderCard = (vm: Vm) =>
    size === 's' ? (
      <VmUnit
        key={vm.id}
        vm={vm}
        accounts={accounts}
        now={now}
        showSlotCode={showSlotCode}
        theme={theme}
        selected={selectedIds?.has(vm.id)}
        onToggleSelect={onToggleSelect}
      />
    ) : (
      <VmBlade
        key={vm.id}
        vm={vm}
        accounts={accounts}
        size={size}
        now={now}
        showSlotCode={showSlotCode}
        theme={theme}
        selected={selectedIds?.has(vm.id)}
        onToggleSelect={onToggleSelect}
      />
    )

  if (!shouldVirtualize) {
    return (
      <div
        ref={containerRef}
        className='grid gap-2 p-2 sm:px-3 sm:pt-2.5 sm:pb-3'
        style={{
          gridTemplateColumns: `repeat(auto-fill, minmax(min(100%, ${BLADE_MIN[size]}), 1fr))`,
        }}
      >
        {zoneVms.map(renderCard)}
      </div>
    )
  }

  return (
    <div className='p-2 sm:px-3 sm:pt-2.5 sm:pb-3'>
      <ZoneRowsSlot
        containerRef={containerRef}
        rowCount={Math.ceil(zoneVms.length / cols)}
        cols={cols}
        rowHeight={BLADE_ROW_HEIGHT_PX[size]}
      >
        {({ top, bottom, rows, measure }) => (
          <div
            ref={containerRef}
            data-virtualized='true'
            className='flex flex-col gap-2'
            style={{ paddingTop: `${top}px`, paddingBottom: `${bottom}px` }}
          >
            {rows.map((row) => (
              <div
                key={row.key}
                ref={measure}
                data-index={row.index}
                data-virtual-row={row.index}
                className='grid gap-2'
                style={{
                  gridTemplateColumns: `repeat(${cols}, minmax(0, 1fr))`,
                }}
              >
                {zoneVms
                  .slice(row.index * cols, (row.index + 1) * cols)
                  .map(renderCard)}
              </div>
            ))}
          </div>
        )}
      </ZoneRowsSlot>
    </div>
  )
}

/** 机架标题：不允许看节点时按顺序编号，不显示节点名或节点 ID。 */
function rackLabel(rack: Rack, revealNode: boolean): string {
  if (revealNode) return rack.label
  return rack.nodeId ? '机架' : '本机'
}

function RackHeader({
  rack,
  accounts,
}: {
  rack: Rack
  accounts?: UsageAccountRow[]
}) {
  const { revealNode } = usePanelCapabilities()
  const t = rackTotals(rack.vms, accounts)
  const groups = GROUP_SWATCH.filter((g) => t.groups[g.key] > 0)
  return (
    <header className='grid items-center gap-x-6 gap-y-2.5 border-b border-[color:var(--hairline)] px-3 py-2.5 sm:px-4 sm:py-3 md:grid-cols-[minmax(160px,auto)_minmax(200px,1fr)] xl:grid-cols-[minmax(180px,auto)_minmax(220px,1fr)_auto]'>
      <div className='grid gap-0.5'>
        <h2 className='m-0 flex items-center gap-2 text-sm font-[620] tracking-[-0.01em]'>
          <Server className='size-4 text-muted-foreground' aria-hidden='true' />
          {rackLabel(rack, revealNode)}
        </h2>
        {revealNode ? (
          <span className='ps-6 font-mono text-[11.5px] text-[color:var(--text-tertiary)]'>
            {rack.nodeId ? rack.nodeId : '控制面本机'}
          </span>
        ) : null}
      </div>
      <div className='grid min-w-0 gap-1.5'>
        <div className='flex h-2 gap-0.5 overflow-hidden rounded-[3px]'>
          {groups.map((g) => (
            <i
              key={g.key}
              title={`${g.label} ${t.groups[g.key]}`}
              className='min-w-1'
              style={{
                flexGrow: t.groups[g.key],
                flexBasis: 0,
                backgroundColor: g.color,
              }}
            />
          ))}
        </div>
        <div className='flex flex-wrap gap-x-3 gap-y-0.5 text-[11.5px] text-muted-foreground'>
          {groups.map((g) => (
            <span key={g.key} className='inline-flex items-center gap-1.5'>
              <span
                aria-hidden='true'
                className='size-[7px] rounded-[2px]'
                style={{ backgroundColor: g.color }}
              />
              {g.label}
              <b className='font-semibold text-foreground tabular-nums'>
                {t.groups[g.key]}
              </b>
            </span>
          ))}
        </div>
      </div>
      <dl className='m-0 flex flex-wrap gap-x-4 gap-y-1.5 sm:gap-x-5 md:col-span-2 xl:col-span-1'>
        {t.seatsMax > 0 ? (
          <div className='grid min-w-16 gap-0.5'>
            <dt className='text-[11.5px] text-muted-foreground'>
              {rack.vms.every((vm) => vm.gemini || isCodexVm(vm))
                ? '在途请求'
                : '会话占位/在途'}
            </dt>
            <dd className='m-0 text-[15px] font-[620] tracking-[-0.015em] tabular-nums'>
              {t.seatsUnknown ? '—' : t.seatsUsed}/{t.seatsMax}
            </dd>
            {t.seatsUnknown ? null : (
              <dd className='m-0 mt-0.5 h-1 overflow-hidden rounded-full bg-[color:var(--track)]'>
                <i
                  className='block h-full rounded-full bg-[color:var(--status-ok-solid)]'
                  style={{
                    width: `${Math.min(100, (t.seatsUsed / t.seatsMax) * 100)}%`,
                  }}
                />
              </dd>
            )}
          </div>
        ) : null}
        {t.ledger.map((r) => (
          <div key={r.key} className='grid min-w-16 gap-0.5'>
            <dt className='text-[11.5px] text-muted-foreground'>{r.label}</dt>
            <dd className='m-0 text-[15px] font-[620] tracking-[-0.015em] tabular-nums'>
              {fmtUsd(r.cost, r.cost >= 100 ? 0 : 2)}
            </dd>
            <dd className='m-0 font-mono text-[11px] text-[color:var(--text-tertiary)] tabular-nums'>
              {fmtNum(r.tokens)} tok
            </dd>
          </div>
        ))}
      </dl>
    </header>
  )
}

/**
 * 机架地图。服务器是一级结构，状态分区是二级结构；三档尺寸共用同一套分段。
 * 入参 `vms` 已经过搜索、平台筛选与排序；`filter` 是顶部分区条的选择，
 * 机架头只统计筛选后可见的槽位。
 */
export function VmRack({
  vms,
  accounts,
  filter,
  size,
  showSlotCode = true,
  theme = 'default',
  onCreate,
  selection,
}: {
  vms: Vm[]
  accounts?: UsageAccountRow[]
  filter: VmZoneFilter
  size: RackSize
  showSlotCode?: boolean
  theme?: VmPageTheme
  onCreate?: () => void
  selection?: VmBatchSelection
}) {
  // 倒计时精度到分钟即可；整个机架共用一个时钟，不在每块刀片各起计时器。
  const now = useNow(60_000)
  const racks = useMemo(() => buildRacks(vms, filter), [vms, filter])
  const isOps = theme === 'ops'
  const { revealNode } = usePanelCapabilities()
  const onToggleSelect = selection?.onToggle
  return (
    <div className={cn('grid', isOps ? 'gap-2.5' : 'gap-3.5')}>
      {racks.map((rack) => (
        <section
          key={rack.nodeId ?? 'local'}
          aria-label={rackLabel(rack, revealNode)}
          className={cn(
            'border bg-card',
            isOps ? 'rounded-[8px] border-border' : 'rounded-xl'
          )}
        >
          <RackHeader rack={rack} accounts={accounts} />
          {rack.zones.map(({ zone, vms: zoneVms }) => {
            const zoneIds = zoneVms.map((vm) => vm.id)
            const zoneAllSelected =
              Boolean(selection) &&
              zoneIds.length > 0 &&
              zoneIds.every((id) => selection!.selectedIds.has(id))
            return (
              <div
                key={zone.key}
                className='border-[color:var(--hairline)] [&+&]:border-t'
              >
                <div className='flex items-center gap-2 px-3 pt-2.5 text-[12.5px] sm:px-4'>
                  <StatusMark
                    tone={{
                      cls: zone.tone,
                      key: zone.key,
                      label: zone.label,
                      text: zone.label,
                    }}
                    className='font-semibold'
                  />
                  <span className='font-mono text-xs font-semibold text-muted-foreground tabular-nums'>
                    {zoneVms.length}
                  </span>
                  <span className='hidden text-[11.5px] text-[color:var(--text-tertiary)] md:inline'>
                    {zone.hint}
                  </span>
                  <span
                    aria-hidden='true'
                    className='ms-1 h-px flex-1'
                    style={{
                      background: `linear-gradient(to right, color-mix(in oklch, ${zone.color} 45%, transparent), transparent 70%)`,
                    }}
                  />
                  {selection?.onToggleMany ? (
                    <button
                      type='button'
                      className='shrink-0 rounded px-1.5 py-0.5 text-[11px] font-medium text-primary hover:bg-primary/10 pointer-coarse:min-h-8 pointer-coarse:px-2'
                      onClick={() =>
                        selection.onToggleMany?.(zoneIds, !zoneAllSelected)
                      }
                    >
                      {zoneAllSelected ? '取消本区' : '全选本区'}
                    </button>
                  ) : null}
                </div>
                <RackZoneGrid
                  zoneVms={zoneVms}
                  accounts={accounts}
                  size={size}
                  now={now}
                  showSlotCode={showSlotCode}
                  theme={theme}
                  selectedIds={selection?.selectedIds}
                  onToggleSelect={onToggleSelect}
                />
              </div>
            )
          })}
          {onCreate ? (
            <div className='flex justify-end px-4 pb-3'>
              <button
                type='button'
                onClick={onCreate}
                className={cn(
                  'inline-flex h-7 items-center gap-1.5 rounded-lg border border-dashed px-2.5 text-xs text-muted-foreground transition-colors hover:bg-muted hover:text-foreground pointer-coarse:h-9 pointer-coarse:px-3'
                )}
              >
                <Plus className='size-3.5' aria-hidden='true' />
                创建槽位
              </button>
            </div>
          ) : null}
        </section>
      ))}
    </div>
  )
}
