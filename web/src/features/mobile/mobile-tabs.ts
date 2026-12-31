import {
  VIEW_TITLES,
  canOpenPath,
  canonicalPath,
  normalizeMeViews,
} from '@/config/nav'

/** 底部导航的五个入口。图标在导航组件里配，这里只管去哪和叫什么。 */
export const MOBILE_TABS = [
  { to: '/todo', title: '待办' },
  { to: '/vm', title: VIEW_TITLES.vm },
  { to: '/logs', title: VIEW_TITLES.logs },
  { to: '/keys', title: VIEW_TITLES.keys },
  { to: '/more', title: '更多' },
] as const
export type MobileTab = (typeof MOBILE_TABS)[number]

/** 当前账号能打开的入口；`/me` 还没回来时一个也不显示。 */
export function mobileTabs(
  me:
    | { role?: string | null; views?: readonly string[] | null }
    | null
    | undefined
): MobileTab[] {
  if (!me) return []
  const views = normalizeMeViews(me.role, me.views)
  return MOBILE_TABS.filter((tab) => canOpenPath(views, tab.to))
}

/** 页面归在哪个入口下。没有自己入口的页面都从「更多」进。 */
export function activeTab(pathname: string): MobileTab['to'] {
  const head = `/${canonicalPath(pathname).split('/')[1] ?? ''}`
  return MOBILE_TABS.find((tab) => tab.to === head)?.to ?? '/more'
}

export function badgeText(count: number): string | null {
  return count <= 0 ? null : count > 99 ? '99+' : String(count)
}

const DASHBOARD_BACKED_ROUTES = new Set([
  '/overview',
  '/proxies',
  '/cluster',
  '/machines',
  '/import',
  '/models',
  '/system',
  '/wrap',
])

export function shouldReuseDashboardForTodoBadge(
  pathname: string,
  role?: string | null
): boolean {
  if (role !== 'admin' && role !== 'super') return false
  const head = `/${canonicalPath(pathname).split('/')[1] ?? ''}`
  return DASHBOARD_BACKED_ROUTES.has(head)
}
