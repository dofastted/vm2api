import { useQuery } from '@tanstack/react-query'
import { meQueryOptions } from '@/features/auth/queries'

/** 只读客户（gemini_viewer）：原版页面照常显示，但不出现任何操作入口。 */
export const READ_ONLY_ROLE = 'gemini_viewer'

/** 已知的只读客户角色；只按精确值判断，用于取数范围（库存、客户用量）。 */
export const VIEWER_ROLES = ['gemini_viewer', 'pool_viewer'] as const

/** 只读客户最多能看的页面视图（vm2-panel acl.rs `VIEWER_VIEWS`）。 */
export const VIEWER_MAX_VIEWS = ['vm', 'logs'] as const

/** 可以出现写操作入口的角色。 */
const WRITABLE_ROLES = new Set(['admin', 'super', 'user'])

export function isViewerRole(role: string | null | undefined): boolean {
  return role === 'gemini_viewer' || role === 'pool_viewer'
}

/**
 * 是否隐藏操作入口。缺角色、未知角色一律按只读处理（fail closed），
 * 只有明确的 admin / super / user 才出现写操作。
 */
export function isReadOnlyRole(role: string | null | undefined): boolean {
  return !WRITABLE_ROLES.has(role ?? '')
}

export function useReadOnlyPanel(): boolean {
  const me = useQuery(meQueryOptions())
  return isReadOnlyRole(me.data?.role)
}
