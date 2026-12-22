import { createContext, useContext } from 'react'
import type { Vm } from '@/types/panel-vm'
import type { VmPerms } from '@/features/vm/vm-perms'

/** 列表页所有行 / 卡片共用的槽位操作；由 VmActionsProvider 提供。 */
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
  /** admin：打开分配租户对话框 / 收回确认 / 供应商标记 / 订阅到期。 */
  openAssignOwner?: (vm: Vm) => void
  reclaimOwner?: (vm: Vm) => void
  openSupplierTag?: (vm: Vm) => void
  openSubscriptionExpiry?: (vm: Vm) => void
  ownerBusyId?: string | null
  /** 页面级透传的身份与权限，避免每行重复订阅 `useQuery(meQueryOptions())`。 */
  isAdmin?: boolean
  isAfoMode?: boolean
  perms?: VmPerms
  /**
   * 只读视图：行菜单、调度开关、额度操作一律不渲染。可选，缺省可写；
   * VmActionsProvider 按页面能力（`capabilitiesFor(me).readOnly`）显式给出 `true`。
   */
  readOnly?: boolean
}

export const VmActionsContext = createContext<VmActions | null>(null)

export function useVmActions(): VmActions {
  const ctx = useContext(VmActionsContext)
  if (!ctx) throw new Error('useVmActions 必须在 VmActionsProvider 内使用')
  return ctx
}
