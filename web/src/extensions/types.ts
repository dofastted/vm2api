import type { ComponentType } from 'react'
import type { MeResponse } from '@/types/panel-auth'
import type { Vm, VmsListResponse } from '@/types/panel-vm'
import type { NavItem } from '@/components/layout/types'

/** 页面级能力。主干组件只读这里，不认识任何角色名。 */
export type PanelCapabilities = {
  /** 只读视图：不出现任何写操作入口，也不挂载写操作弹窗。 */
  readOnly: boolean
  /** 能看到槽位所在节点（本地代理按节点名显示）。 */
  revealNode: boolean
  /** 日志页可以导出。 */
  canExport: boolean
}

/** 扩展追加的控制台页面视图；`route` 是该页面路径的第一段（如 `/foo`）。 */
export type ExtensionView = {
  id: string
  route: `/${string}`
}

/** VM 列表概览右侧的统计区插槽。 */
export type VmSummarySlotProps = {
  vms: Vm[]
  list: Pick<VmsListResponse, 'viewer_usage'> | undefined
}

/**
 * 前端扩展。`dev` 的注册表为空，主干行为与没有扩展时完全一致。
 *
 * 角色归属：`roles` 里列出的角色由该扩展全权负责——视图收紧走 `normalizeViews`，
 * 页面能力走 `capabilities`，插槽只对这些角色生效。扩展没提供对应函数时按
 * fail-closed 处理（没有页面、只读、不能导出）。
 */
export type WebExtension = {
  id: string
  /** 追加的页面视图（路由守卫、侧栏共用）。 */
  views?: readonly ExtensionView[]
  /** 侧栏条目，按 `group` 标题追加到已有分组末尾，没有同名分组时新建。 */
  nav?: readonly { group: string; item: NavItem }[]
  /** 该扩展认领的角色，同时作为用户管理页的角色选项。 */
  roles?: readonly { value: string; label: string }[]
  /** 认领角色的 `/me` 视图归一；`views` 为 `undefined` 表示后端没有下发。 */
  normalizeViews?: (role: string, views: string[] | undefined) => string[]
  /** 认领角色的页面能力；缺省字段按 fail-closed 取值。 */
  capabilities?: (me: MeResponse) => Partial<PanelCapabilities>
  /** 认领角色的页面插槽。 */
  slots?: {
    vmSummary?: ComponentType<VmSummarySlotProps>
  }
}
