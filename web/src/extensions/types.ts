import type { ComponentType } from 'react'
import type { MeResponse } from '@/types/panel-auth'
import type { Vm, VmsListResponse } from '@/types/panel-vm'
import type { NavItem } from '@/components/layout/types'

export type PanelCapabilities = {
  readOnly: boolean
  revealNode: boolean
  canExport: boolean
}

export type ExtensionView = {
  id: string
  route: `/${string}`
}

export type VmSummarySlotProps = {
  vms: Vm[]
  list: Pick<VmsListResponse, 'viewer_usage'> | undefined
}

export type WebExtension = {
  id: string
  views?: readonly ExtensionView[]
  nav?: readonly { group: string; item: NavItem }[]
  roles?: readonly { value: string; label: string }[]
  normalizeViews?: (role: string, views: string[] | undefined) => string[]
  capabilities?: (me: MeResponse) => Partial<PanelCapabilities>
  slots?: {
    vmSummary?: ComponentType<VmSummarySlotProps>
  }
}
