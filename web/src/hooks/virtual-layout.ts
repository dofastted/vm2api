import * as React from 'react'

// 不依赖虚拟化库的部分：首屏只要这些，库等到真的滚动才下载。
export const useIsomorphicLayoutEffect =
  typeof document !== 'undefined' ? React.useLayoutEffect : React.useEffect

/** 列表放进自带滚动区的弹窗时，提供滚动元素；为 null 时按整页滚动。 */
export const VirtualScrollerContext = React.createContext<HTMLElement | null>(
  null
)

/** 超过该条目阈值时启用窗口虚拟化；小列表直接全量渲染以零侵入兼容既有视图与单测。 */
export const LIST_VIRTUALIZE_THRESHOLD = 40

/** SSR / 无布局测试环境下的窗口尺寸兜底，确保大列表首屏 DOM 数量受控。 */
export const DEFAULT_VIRTUAL_WINDOW_RECT = { width: 1280, height: 800 } as const

/** 测量列表容器距滚动区顶部的偏移量，供 `useWindowVirtualizer` 作为 `scrollMargin`。 */
export function useElementScrollMargin(
  ref: React.RefObject<HTMLElement | null>,
  enabled: boolean
): number {
  const scroller = React.useContext(VirtualScrollerContext)
  const [margin, setMargin] = React.useState(0)
  useIsomorphicLayoutEffect(() => {
    if (!enabled) {
      setMargin(0)
      return
    }
    const el = ref.current
    if (!el || typeof window === 'undefined') return
    const sync = () => {
      const rectTop = el.getBoundingClientRect().top
      const top = Math.max(
        0,
        scroller
          ? rectTop - scroller.getBoundingClientRect().top + scroller.scrollTop
          : rectTop + window.scrollY
      )
      setMargin((prev) => (Math.abs(prev - top) > 1 ? top : prev))
    }
    sync()
    if (typeof ResizeObserver === 'undefined') return
    const ro = new ResizeObserver(sync)
    ro.observe(scroller?.firstElementChild ?? document.documentElement)
    window.addEventListener('resize', sync)
    return () => {
      ro.disconnect()
      window.removeEventListener('resize', sync)
    }
  }, [ref, enabled, scroller])
  return margin
}

/** 根据容器内容区宽度（扣除左右 padding）与卡片最小宽度推算响应式 CSS Grid 的实际列数，供按行虚拟化使用。 */
export function useResponsiveGridColumns(
  ref: React.RefObject<HTMLElement | null>,
  minCardWidth: number,
  gap: number,
  enabled: boolean,
  fallbackWidth = 1200
): number {
  const calc = (width: number) =>
    Math.max(1, Math.floor((width + gap) / (minCardWidth + gap)))
  const [cols, setCols] = React.useState(() => calc(fallbackWidth))
  useIsomorphicLayoutEffect(() => {
    if (!enabled) return
    const el = ref.current
    if (!el) return
    const sync = () => {
      const raw = el.clientWidth || el.getBoundingClientRect().width
      if (raw > 0) {
        const style =
          typeof window !== 'undefined' &&
          typeof window.getComputedStyle === 'function'
            ? window.getComputedStyle(el)
            : null
        const padX = style
          ? (parseFloat(style.paddingLeft) || 0) +
            (parseFloat(style.paddingRight) || 0)
          : 0
        const contentWidth = raw - padX
        const next = calc(contentWidth > 0 ? contentWidth : raw)
        setCols((prev) => (prev === next ? prev : next))
      }
    }
    sync()
    if (typeof ResizeObserver === 'undefined') return
    const ro = new ResizeObserver(sync)
    ro.observe(el)
    return () => ro.disconnect()
  }, [ref, minCardWidth, gap, enabled])
  return cols
}
