import { useRef, type ReactNode } from 'react'
import {
  DEFAULT_VIRTUAL_WINDOW_RECT,
  useElementScrollMargin,
  useWindowVirtualizer,
} from '@/hooks/use-virtualizer'

/** 一组槽位的窗口虚拟化。组头不在里面，由外层 section 负责吸顶。 */
export function VirtualRows({
  ids,
  rowHeight,
  render,
}: {
  ids: string[]
  /** 还没量过的行按这个高度估。 */
  rowHeight: number
  render: (index: number, measure: (el: Element | null) => void) => ReactNode
}) {
  const ref = useRef<HTMLDivElement>(null)
  const scrollMargin = useElementScrollMargin(ref, true)
  const virtualizer = useWindowVirtualizer<HTMLElement>({
    count: ids.length,
    estimateSize: () => rowHeight,
    getItemKey: (index) => ids[index] ?? index,
    overscan: 6,
    scrollMargin,
    initialRect: DEFAULT_VIRTUAL_WINDOW_RECT,
  })
  const items = virtualizer.getVirtualItems()
  const total = virtualizer.getTotalSize()
  const first = items[0]
  const last = items[items.length - 1]
  const before = first ? Math.max(0, first.start - scrollMargin) : 0
  const after = last ? Math.max(0, total - (last.end - scrollMargin)) : total
  return (
    <div ref={ref} role='list'>
      <div aria-hidden style={{ height: before }} />
      {items.map((item) =>
        render(
          item.index,
          virtualizer.measureElement as (el: Element | null) => void
        )
      )}
      <div aria-hidden style={{ height: after }} />
    </div>
  )
}
