import { createContext, useContext } from 'react'
import type { Vm } from '@/types/panel-vm'
import type { VmPerms } from '@/features/vm/vm-perms'

/** 列表页所有行 / 卡片共用的槽位操作；由 VmActionsProvider 提供。 */
export type VmActions = {
  openDetail: (vm: Vm) => void
  openTest: (vm: Vm, trigger?: HTMLElement | null) => void
  openStats: (vm: Vm, trigger?: HTMLElement | null) => void
  openReauth: (vm: Vm, trigger?: HTMLElement | null) => void
  openRecovery: (vm: Vm, trigger?: HTMLElement | null) => void
  openProxy?: (vm: Vm) => void
  openPackage?: (vm: Vm, trigger?: HTMLElement | null) => void
  refreshToken: (vm: Vm) => void
  probeGeminiUsage?: (vm: Vm) => void
  pullModels?: (vm: Vm) => void
  downloadGeminiJson?: (vm: Vm) => void
  disableGemini?: (vm: Vm, trigger?: HTMLElement | null) => void
  enableGemini?: (vm: Vm) => void
  recover: (vm: Vm, trigger?: HTMLElement | null) => void
  recoverAllowed: boolean
  /** 正在刷新令牌 / 恢复状态的槽位 id，用于禁用重复点击。 */
  refreshingId: string | null
  probingUsageId?: string | null
  pullingModelsId?: string | null
  downloadingJsonId?: string | null
  disablingId?: string | null
  enablingId?: string | null
  recoveringId: string | null
  /** 未提供时菜单不渲染对应项。 */
  reset?: (vm: Vm, trigger?: HTMLElement | null) => void
  remove?: (vm: Vm, trigger?: HTMLElement | null) => void
  /** 设为全局活跃槽（`POST …/activate`）。 */
  activate?: (vm: Vm) => void
  /** 取消全局活跃槽，不影响调度。 */
  deactivate?: (vm: Vm) => void
  activatingId?: string | null
  activatingIds?: string[]
  /** admin：打开分配租户对话框 / 收回确认 / 供应商标记 / 订阅到期。 */
  openAssignOwner?: (vm: Vm, trigger?: HTMLElement | null) => void
  reclaimOwner?: (vm: Vm, trigger?: HTMLElement | null) => void
  openSupplierTag?: (vm: Vm, trigger?: HTMLElement | null) => void
  openSubscriptionExpiry?: (vm: Vm, trigger?: HTMLElement | null) => void
  ownerBusyId?: string | null
  /** 页面级透传的身份与权限，避免每行重复订阅 `useQuery(meQueryOptions())`。 */
  isAdmin?: boolean
  isAfoMode?: boolean
  perms?: VmPerms
}

export const VmActionsContext = createContext<VmActions | null>(null)

export function useVmActions(): VmActions {
  const ctx = useContext(VmActionsContext)
  if (!ctx) throw new Error('useVmActions 必须在 VmActionsProvider 内使用')
  return ctx
}
