import * as React from 'react'

export const useIsomorphicLayoutEffect =
  typeof document !== 'undefined' ? React.useLayoutEffect : React.useEffect

export const LIST_VIRTUALIZE_THRESHOLD = 40

export const DEFAULT_VIRTUAL_WINDOW_RECT = { width: 1280, height: 800 } as const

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
