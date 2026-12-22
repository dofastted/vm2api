/** AFO 只读客户角色（vm2-panel acl.rs），用户管理页按这里的文案显示。 */
export const VIEWER_ROLES = [
  { value: 'gemini_viewer', label: 'Gemini 只读客户' },
  { value: 'pool_viewer', label: '号池只读（商务站）' },
] as const

/** 只读客户最多能看的页面视图（vm2-panel acl.rs `VIEWER_VIEWS`）。 */
export const VIEWER_MAX_VIEWS: readonly string[] = ['vm', 'logs']

/** 只按精确值判断。 */
export function isViewerRole(role: string | null | undefined): boolean {
  return VIEWER_ROLES.some((r) => r.value === role)
}

/** 后端没下发时按上限给；下发了也不能超出上限。 */
export function viewerViews(views: string[] | undefined): string[] {
  return (views ?? [...VIEWER_MAX_VIEWS]).filter((view) =>
    VIEWER_MAX_VIEWS.includes(view)
  )
}
