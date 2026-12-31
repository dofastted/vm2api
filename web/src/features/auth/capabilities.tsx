import { createContext, useContext, useMemo, type ReactNode } from 'react'
import { useQuery } from '@tanstack/react-query'
import { extensionForRole, extensions, isCoreRole } from '@/extensions/registry'
import type { PanelCapabilities, WebExtension } from '@/extensions/types'
import type { MeResponse } from '@/types/panel-auth'
import { meQueryOptions } from './queries'

export const FAIL_CLOSED_CAPABILITIES: PanelCapabilities = Object.freeze({
  readOnly: true,
  revealNode: false,
  canExport: false,
})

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

export const DEFAULT_CAPABILITIES: PanelCapabilities = Object.freeze({
  readOnly: false,
  revealNode: false,
  canExport: true,
})

export const PanelCapabilitiesContext =
  createContext<PanelCapabilities>(DEFAULT_CAPABILITIES)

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

export function usePanelCapabilities(): PanelCapabilities {
  return useContext(PanelCapabilitiesContext)
}
