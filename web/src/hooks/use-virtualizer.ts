import * as React from 'react'
import {
  type PartialKeys,
  type VirtualizerOptions,
  Virtualizer,
  elementScroll,
  observeElementOffset,
  observeElementRect,
  observeWindowOffset,
  observeWindowRect,
  windowScroll,
} from '@tanstack/virtual-core'

const useIsomorphicLayoutEffect =
  typeof document !== 'undefined' ? React.useLayoutEffect : React.useEffect

const scheduleRerender = (rerender: React.DispatchWithoutAction) => {
  if (typeof queueMicrotask === 'function') {
    queueMicrotask(rerender)
    return
  }
  Promise.resolve().then(rerender)
}

function useVirtualizerBase<
  TScrollElement extends Element | Window,
  TItemElement extends Element,
>(
  options: VirtualizerOptions<TScrollElement, TItemElement>
): Virtualizer<TScrollElement, TItemElement> {
  const rerender = React.useReducer(() => ({}), {})[1]

  const resolvedOptions: VirtualizerOptions<TScrollElement, TItemElement> = {
    ...options,
    onChange: (instance, sync) => {
      if (sync) {
        scheduleRerender(rerender)
      } else {
        rerender()
      }
      options.onChange?.(instance, sync)
    },
  }

  const [instance] = React.useState(
    () => new Virtualizer<TScrollElement, TItemElement>(resolvedOptions)
  )

  instance.setOptions(resolvedOptions)

  useIsomorphicLayoutEffect(() => {
    return instance._didMount()
  }, [instance])

  useIsomorphicLayoutEffect(() => {
    return instance._willUpdate()
  })

  return instance
}

export function useVirtualizer<
  TScrollElement extends Element,
  TItemElement extends Element,
>(
  options: PartialKeys<
    VirtualizerOptions<TScrollElement, TItemElement>,
    'observeElementRect' | 'observeElementOffset' | 'scrollToFn'
  >
): Virtualizer<TScrollElement, TItemElement> {
  return useVirtualizerBase<TScrollElement, TItemElement>({
    observeElementRect,
    observeElementOffset,
    scrollToFn: elementScroll,
    ...options,
  })
}

export function useWindowVirtualizer<TItemElement extends Element>(
  options: PartialKeys<
    VirtualizerOptions<Window, TItemElement>,
    | 'getScrollElement'
    | 'observeElementRect'
    | 'observeElementOffset'
    | 'scrollToFn'
  >
): Virtualizer<Window, TItemElement> {
  return useVirtualizerBase<Window, TItemElement>({
    getScrollElement: () => (typeof document !== 'undefined' ? window : null),
    observeElementRect: observeWindowRect,
    observeElementOffset: observeWindowOffset,
    scrollToFn: windowScroll,
    initialOffset: () => (typeof document !== 'undefined' ? window.scrollY : 0),
    ...options,
  })
}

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
