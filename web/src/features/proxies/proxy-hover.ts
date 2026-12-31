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
