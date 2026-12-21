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
  /**
   * 只读客户（gemini_viewer / pool_viewer）或角色未知：行菜单、调度开关、
   * 额度操作一律不渲染。必填，缺省不会被当成可写。
   */
  readOnly: boolean
}

export const VmActionsContext = createContext<VmActions | null>(null)

/** 行内操作是否只读：只有 Provider 明确给出 `readOnly: false` 才可写（fail closed）。 */
export function isReadOnlyActions(
  actions: Pick<VmActions, 'readOnly'>
): boolean {
  return actions.readOnly !== false
}

/**
 * 不强制要求 Provider 的读取：额度操作、行展开明细等共用组件用它判断是否可写。
 * 拿不到上下文（不在 VmActionsProvider 内）时返回 `null`，调用方按只读处理。
 */
export function useOptionalVmActions(): VmActions | null {
  return useContext(VmActionsContext)
}

export function useVmActions(): VmActions {
  const ctx = useContext(VmActionsContext)
  if (!ctx) throw new Error('useVmActions 必须在 VmActionsProvider 内使用')
  return ctx
}
