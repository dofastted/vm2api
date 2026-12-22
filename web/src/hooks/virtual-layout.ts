import * as React from 'react'

// 不依赖虚拟化库的部分：首屏只要这些，库等到真的滚动才下载。
export const useIsomorphicLayoutEffect =
  typeof document !== 'undefined' ? React.useLayoutEffect : React.useEffect

/** 超过该条目阈值时启用窗口虚拟化；小列表直接全量渲染以零侵入兼容既有视图与单测。 */
export const LIST_VIRTUALIZE_THRESHOLD = 40

/** SSR / 无布局测试环境下的窗口尺寸兜底，确保大列表首屏 DOM 数量受控。 */
export const DEFAULT_VIRTUAL_WINDOW_RECT = { width: 1280, height: 800 } as const

/** 测量列表容器距文档顶部的偏移量，供 `useWindowVirtualizer` 作为 `scrollMargin`。 */
export function useElementScrollMargin(
  ref: React.RefObject<HTMLElement | null>,
  enabled: boolean
): number {
  const [margin, setMargin] = React.useState(0)
  useIsomorphicLayoutEffect(() => {
    if (!enabled) {
      setMargin(0)
      return
    }
    const el = ref.current
    if (!el || typeof window === 'undefined') return
    const sync = () => {
      const top = Math.max(0, el.getBoundingClientRect().top + window.scrollY)
      setMargin((prev) => (Math.abs(prev - top) > 1 ? top : prev))
    }
    sync()
    if (typeof ResizeObserver === 'undefined') return
    const ro = new ResizeObserver(sync)
    ro.observe(document.documentElement)
    window.addEventListener('resize', sync)
    return () => {
      ro.disconnect()
      window.removeEventListener('resize', sync)
    }
  }, [ref, enabled])
  return margin
}
