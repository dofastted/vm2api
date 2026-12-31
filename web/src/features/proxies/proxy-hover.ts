import { useSyncExternalStore } from 'react'

/**
 * 左侧槽位绑定图与右侧列表共享的悬停目标。
 *
 * 不放页面 state：指针划过时每秒能变十几次，页面 state 会让整张列表跟着重渲。
 * 外部 store + 布尔 selector 只唤醒「命中状态真正翻转」的那一列 / 那一行。
 */
export type ProxyHover = {
  get: () => string
  set: (id: string) => void
  subscribe: (fn: () => void) => () => void
}

export function createProxyHover(): ProxyHover {
  let current = ''
  const subs = new Set<() => void>()
  return {
    get: () => current,
    set: (id) => {
      if (id === current) return
      current = id
      subs.forEach((fn) => fn())
    },
    subscribe: (fn) => {
      subs.add(fn)
      return () => {
        subs.delete(fn)
      }
    },
  }
}

export function useProxyHovered(hover: ProxyHover, id: string): boolean {
  return useSyncExternalStore(hover.subscribe, () => hover.get() === id)
}

export function useProxyHoverId(hover: ProxyHover): string {
  return useSyncExternalStore(hover.subscribe, hover.get)
}

export const PROXY_DESKTOP_ROW_HEIGHT = 56
export const PROXY_MOBILE_ROW_HEIGHT = 124

export type ProxyLocateRequest = { id: string; seq: number }

export function consumeLocateRequest(
  request: ProxyLocateRequest | null | undefined,
  rows: readonly { id?: string }[],
  handledSeqRef: { current: number }
): number {
  if (!request || request.seq <= handledSeqRef.current) return -1
  const index = rows.findIndex((p) => p.id === request.id)
  if (index < 0) return -1
  handledSeqRef.current = request.seq
  return index
}

type DragCleanupTarget = {
  addEventListener: (type: string, fn: (e: Event) => void) => void
  removeEventListener: (type: string, fn: (e: Event) => void) => void
}

export function bindVmDragCleanup(
  target: DragCleanupTarget,
  onClear: () => void
): () => void {
  const onEnd = () => onClear()
  const onKeyDown = (e: Event) => {
    if ((e as KeyboardEvent).key === 'Escape') onClear()
  }
  const onPointerMove = (e: Event) => {
    if ((e as PointerEvent).buttons === 0) onClear()
  }
  target.addEventListener('dragend', onEnd)
  target.addEventListener('drop', onEnd)
  target.addEventListener('keydown', onKeyDown)
  target.addEventListener('pointermove', onPointerMove)
  return () => {
    target.removeEventListener('dragend', onEnd)
    target.removeEventListener('drop', onEnd)
    target.removeEventListener('keydown', onKeyDown)
    target.removeEventListener('pointermove', onPointerMove)
  }
}
