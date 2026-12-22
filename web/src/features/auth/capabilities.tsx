import { createContext, useContext, useMemo, type ReactNode } from 'react'
import { useQuery } from '@tanstack/react-query'
import { extensionForRole, extensions, isCoreRole } from '@/extensions/registry'
import type { PanelCapabilities, WebExtension } from '@/extensions/types'
import type { MeResponse } from '@/types/panel-auth'
import { meQueryOptions } from './queries'

/** 身份不明（`/me` 未返回、缺角色、谁都不认识的角色）时的能力：只读、不显示节点、不能导出。 */
export const FAIL_CLOSED_CAPABILITIES: PanelCapabilities = Object.freeze({
  readOnly: true,
  revealNode: false,
  canExport: false,
})

/**
 * 扩展给出的能力逐字段合并：只有严格的 `false` 才能放开只读，只有严格的 `true` 才能
 * 打开节点显示与导出。缺字段、`undefined`、`null` 或任何非布尔值都回落到 fail-closed。
 */
function mergeExtensionCapabilities(
  partial: Partial<PanelCapabilities> | null | undefined
): PanelCapabilities {
  const p: Partial<Record<keyof PanelCapabilities, unknown>> =
    partial && typeof partial === 'object' ? partial : {}
  return {
    readOnly: p.readOnly !== false,
    revealNode: p.revealNode === true,
    canExport: p.canExport === true,
  }
}

/**
 * 当前账号的页面能力：
 * - admin / super / user 可写、可导出，admin / super 能看到节点；
 * - 扩展认领的角色以 fail-closed 为底，再合并扩展的 `capabilities(me)`；
 * - 其余情况一律 fail-closed。
 */
export function capabilitiesFor(
  me: MeResponse | null | undefined,
  exts: readonly WebExtension[] = extensions
): PanelCapabilities {
  const role = me?.role
  if (!me || typeof role !== 'string') return FAIL_CLOSED_CAPABILITIES
  const ext = extensionForRole(role, exts)
  if (ext) return mergeExtensionCapabilities(ext.capabilities?.(me))
  if (!isCoreRole(role) || role !== role.trim().toLowerCase()) {
    return FAIL_CLOSED_CAPABILITIES
  }
  return {
    readOnly: false,
    revealNode: role === 'admin' || role === 'super',
    canExport: true,
  }
}

/**
 * 没有 Provider 时的能力（单测、独立渲染）：可写，与主干原来的行为一致。
 * 登录后布局总会挂 PanelCapabilitiesProvider，角色判断与 fail-closed 都在那里。
 */
export const DEFAULT_CAPABILITIES: PanelCapabilities = Object.freeze({
  readOnly: false,
  revealNode: false,
  canExport: true,
})

export const PanelCapabilitiesContext =
  createContext<PanelCapabilities>(DEFAULT_CAPABILITIES)

/** 登录后布局挂一次；页面与每行组件都从这里读能力，不再各自订阅 `/me`。 */
export function PanelCapabilitiesProvider({
  children,
}: {
  children: ReactNode
}) {
  const me = useQuery(meQueryOptions())
  const value = useMemo(() => capabilitiesFor(me.data), [me.data])
  return (
    <PanelCapabilitiesContext.Provider value={value}>
      {children}
    </PanelCapabilitiesContext.Provider>
  )
}

/** 当前页面能力。 */
export function usePanelCapabilities(): PanelCapabilities {
  return useContext(PanelCapabilitiesContext)
}
