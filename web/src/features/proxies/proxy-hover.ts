import { useSyncExternalStore } from 'react'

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

export function findLocateTargetIndex(
  request: ProxyLocateRequest | null | undefined,
  rows: readonly { id?: string }[],
  handledSeq: number
): number {
  if (!request || request.seq <= handledSeq) return -1
  return rows.findIndex((p) => p.id === request.id)
}

export function scheduleLocateRequest(
  request: ProxyLocateRequest | null | undefined,
  rows: readonly { id?: string }[],
  handledSeqRef: { current: number },
  onLocate: (index: number, id: string) => boolean | void,
  scheduleFrame: (cb: () => void) => number = requestAnimationFrame,
  cancelFrame: (id: number) => void = cancelAnimationFrame
): (() => void) | undefined {
  const index = findLocateTargetIndex(request, rows, handledSeqRef.current)
  if (index < 0 || !request) return undefined
  const { id, seq } = request
  const frame = scheduleFrame(() => {
    if (seq <= handledSeqRef.current) return
    if (onLocate(index, id) === false) return
    handledSeqRef.current = seq
  })
  return () => cancelFrame(frame)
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
