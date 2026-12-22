import { useEffect, useLayoutEffect, useRef, useState } from 'react'
import {
  DEFAULT_VIRTUAL_WINDOW_RECT,
  useElementScrollMargin,
  useWindowVirtualizer,
} from '@/hooks/use-virtualizer'
import type { ZoneRows, ZoneRowsProps } from '@/features/vm/vm-rack'

const GAP = 8

/** 机架分区的按行虚拟化：自己不画东西，只把该画哪些行交回 `vm-rack`。 */
export function VirtualZoneRows({
  containerRef,
  rowCount,
  cols,
  rowHeight,
  onRows,
}: Omit<ZoneRowsProps, 'children'> & { onRows: (rows: ZoneRows) => void }) {
  const scrollMargin = useElementScrollMargin(containerRef, true)
  // 接管时行已经画在页面上：用实测行高起算，否则首次测量会把滚动位置拽走。
  const [estimate, setEstimate] = useState(
    () =>
      containerRef.current?.querySelector<HTMLElement>('[data-virtual-row]')
        ?.offsetHeight || rowHeight
  )
  const [lastRowHeight, setLastRowHeight] = useState(rowHeight)
  if (lastRowHeight !== rowHeight) {
    setLastRowHeight(rowHeight)
    setEstimate(rowHeight)
  }
  const virtualizer = useWindowVirtualizer<HTMLElement>({
    count: rowCount,
    estimateSize: () => estimate,
    gap: GAP,
    overscan: 3,
    scrollMargin,
    initialRect: DEFAULT_VIRTUAL_WINDOW_RECT,
  })
  const virtualizerRef = useRef(virtualizer)
  virtualizerRef.current = virtualizer
  useEffect(() => {
    virtualizerRef.current.measure()
  }, [cols, rowHeight])
  const rows = virtualizer.getVirtualItems()
  const total = virtualizer.getTotalSize()
  const { measureElement } = virtualizer
  useLayoutEffect(() => {
    onRows({
      top: rows.length ? Math.max(0, rows[0].start - scrollMargin) : 0,
      bottom: rows.length
        ? Math.max(0, total - (rows[rows.length - 1].end - scrollMargin))
        : 0,
      rows: rows.map((row) => ({
        index: row.index,
        key: row.key as React.Key,
      })),
      measure: measureElement as (el: Element | null) => void,
    })
  }, [rows, total, scrollMargin, measureElement, onRows])
  return null
}
