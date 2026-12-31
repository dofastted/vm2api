import { createContext, useContext } from 'react'
import type { Vm } from '@/types/panel-vm'
import type { VmPerms } from '@/features/vm/vm-perms'

export type VmActions = {
  openDetail: (vm: Vm) => void
  openTest: (vm: Vm) => void
  openStats: (vm: Vm) => void
  openReauth: (vm: Vm, trigger?: HTMLElement | null) => void
  openRecovery: (vm: Vm) => void
  openProxy?: (vm: Vm) => void
  openPackage?: (vm: Vm) => void
  refreshToken: (vm: Vm) => void
  probeGeminiUsage?: (vm: Vm) => void
  pullModels?: (vm: Vm) => void
  downloadGeminiJson?: (vm: Vm) => void
  disableGemini?: (vm: Vm, trigger?: HTMLElement | null) => void
  enableGemini?: (vm: Vm) => void
  recover: (vm: Vm, trigger?: HTMLElement | null) => void
  refreshingId: string | null
  probingUsageId?: string | null
  pullingModelsId?: string | null
  downloadingJsonId?: string | null
  disablingId?: string | null
  enablingId?: string | null
  recoveringId: string | null
  reset?: (vm: Vm, trigger?: HTMLElement | null) => void
  remove?: (vm: Vm, trigger?: HTMLElement | null) => void
  activate?: (vm: Vm) => void
  deactivate?: (vm: Vm) => void
  activatingId?: string | null
  openAssignOwner?: (vm: Vm) => void
  reclaimOwner?: (vm: Vm) => void
  openSupplierTag?: (vm: Vm) => void
  openSubscriptionExpiry?: (vm: Vm) => void
  ownerBusyId?: string | null
  isAdmin?: boolean
  isAfoMode?: boolean
  perms?: VmPerms
  readOnly?: boolean
}

export const VmActionsContext = createContext<VmActions | null>(null)

export function useVmActions(): VmActions {
  const ctx = useContext(VmActionsContext)
  if (!ctx) throw new Error('useVmActions 必须在 VmActionsProvider 内使用')
  return ctx
}
