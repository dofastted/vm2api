import { CORE_ROLES, extensionForRole, extensions } from '@/extensions/registry'
import type { WebExtension } from '@/extensions/types'
import type { FileRoutesById } from '@/routeTree.gen'
import { isMobileViewport } from '@/lib/mobile-viewport'

export type ViewId =
  | 'overview'
  | 'cluster'
  | 'machines'
  | 'vm'
  | 'import'
  | 'pools'
  | 'specs'
  | 'billing'
  | 'crag-subscription'
  | 'proxies'
  | 'models'
  | 'risk'
  | 'system'
  | 'keys'
  | 'api'
  | 'anthropic'
  | 'logs'
  | 'statistics'
  | 'database'
  | 'settings'
  | 'plugins'
  | 'users'
  | 'wrap'
  | 'lifecycles'

export const VIEW_TITLES: Record<ViewId, string> = {
  overview: '总览',
  cluster: '集群',
  machines: '机器',
  vm: '虚拟机',
  import: '导入',
  pools: '分组池',
  specs: '规格',
  billing: '计费',
  'crag-subscription': '订阅 CRAG',
  proxies: '代理池',
  models: '模型',
  risk: '风险审计',
  system: 'system提示词',
  keys: '密钥',
  api: 'API 渠道',
  anthropic: 'Anthropic',
  logs: '日志',
  statistics: '统计',
  database: '数据库',
  settings: '设置',
  plugins: '插件',
  users: '用户',
  wrap: '内核',
  lifecycles: '账号生命周期',
}

// 监控组四页的职责边界，避免同一块数据在多页重复出现。
export const VIEW_DESCRIPTIONS: Partial<Record<ViewId, string>> = {
  overview: '集群健康、账号可用性与近 1 小时服务质量',
  statistics: '今日与历史的请求、费用、Token 和缓存；租户可按每台可用 VM 查看',
  logs: '逐条请求记录，支持筛选、导出与查看详情',
  lifecycles: '每个账号从上号到下线的记录',
}

type AuthenticatedPath<T = keyof FileRoutesById> =
  T extends `/_authenticated/${infer Head}/${string}`
    ? `/${Head}`
    : T extends `/_authenticated/${infer Head}`
      ? `/${Head}`
      : never

/**
 * Console page → panel view (`ROLE_VIEWS` in src/lib/admin/panel-acl.mjs).
 * Keyed by the first path segment, so nested pages (`/vm/$id`,
 * `/settings/$tab`) follow their parent. `null` = any signed-in user.
 * The sidebar and the route guard both read this table.
 */
export const ROUTE_VIEWS = {
  '/': null,
  // 账号安全（两步验证）对任何已登录账号开放，不受角色视图限制。
  '/account': null,
  // 手机版的「待办」和「更多」。待办的数据全部来自虚拟机列表，权限跟着它走。
  '/todo': 'vm',
  '/more': null,
  '/overview': 'overview',
  '/statistics': 'statistics',
  '/logs': 'logs',
  '/cluster': 'cluster',
  '/machines': 'machines',
  '/vm': 'vm',
  // 账号生命周期是独立视图（admin / super / user，租户后端按归属隔离）。后端还没有单独
  // 下发它，normalizeMeViews 让它跟随 `vm`；扩展可以按自己的角色收紧。
  '/lifecycles': 'lifecycles',
  '/import': 'import',
  '/pools': 'pools',
  '/specs': 'specs',
  '/proxies': 'proxies',
  '/billing': 'billing',
  '/crag-subscription': 'crag-subscription',
  '/models': 'models',
  '/risk': 'risk',
  '/system': 'system',
  '/api': 'api',
  '/anthropic': 'anthropic',
  '/keys': 'keys',
  '/settings': 'settings',
  '/plugins': 'plugins',
  '/wrap': 'wrap',
  '/database': 'database',
  '/users': 'users',
  // 扩展页面的路由壳也在 _authenticated 下，由 extensionViews 认领，不写进这张表。
} as const satisfies Partial<Record<AuthenticatedPath, ViewId | null>>

/** 不经登录的公开页面；扩展视图不能占用这些路由。 */
const PUBLIC_ROUTES: ReadonlySet<string> = new Set([
  '/login',
  '/welcome',
  '/crag-preview',
  '/crag-purchase',
])

/**
 * 路由匹配大小写不敏感（`/VM/one` 也能进页面），鉴权按同一口径比较：
 * 去掉查询串和锚点、转小写、合并重复斜杠、去掉末尾斜杠。
 */
export function canonicalPath(path: string): string {
  const bare = path
    .split(/[?#]/)[0]
    .toLowerCase()
    .replace(/\/{2,}/g, '/')
  const trimmed = bare.replace(/\/+$/, '')
  return trimmed.startsWith('/') ? trimmed || '/' : `/${trimmed}`
}

/** 进控制台先到哪一页：手机是待办，电脑是总览。没有权限时由路由守卫改去能看的页面。 */
export function consoleEntry(
  mobile = isMobileViewport()
): '/todo' | '/overview' {
  return mobile ? '/todo' : '/overview'
}

/** `undefined` = not a console page (left to the not-found route). */
export function viewForPath(
  path: string,
  exts: readonly WebExtension[] = extensions
): string | null | undefined {
  const head = `/${canonicalPath(path).split('/').find(Boolean) ?? ''}`
  if (head in ROUTE_VIEWS) return ROUTE_VIEWS[head as keyof typeof ROUTE_VIEWS]
  for (const ext of exts) {
    const view = extensionViews(ext).find((v) => v.route.toLowerCase() === head)
    if (view) return view.id
  }
  return undefined
}

const CORE_VIEW_IDS: ReadonlySet<string> = new Set(Object.keys(VIEW_TITLES))

/**
 * 扩展登记的视图里可以生效的那些：路由必须是一段路径，且不能占用主干的路由或视图 ID
 * （否则扩展可以把 `/users` 改挂到自己的视图上，或让自己的页面跟随 `users` 权限）。
 */
export function extensionViews(
  ext: WebExtension
): NonNullable<WebExtension['views']> {
  return (ext.views ?? []).filter((v) => {
    const id = canonicalViewId(v.id)
    const route = canonicalPath(String(v.route ?? ''))
    return (
      id !== '' &&
      id === v.id &&
      !CORE_VIEW_IDS.has(id) &&
      /^\/[^/]+$/.test(route) &&
      !(route in ROUTE_VIEWS) &&
      !PUBLIC_ROUTES.has(route)
    )
  })
}

/**
 * 视图 ID 统一成不带前导斜杠的裸 ID（后端历史上两种写法都下发过）。
 * 不是字符串的元素（异常 `/me`）记为空串，不会匹配任何视图，也不会抛错。
 */
export function canonicalViewId(view: unknown): string {
  return typeof view === 'string' ? view.replace(/^\/+/, '') : ''
}

/** Missing views list = server without panel roles (show everything). */
export function hasPanelView(
  views: readonly unknown[] | null | undefined,
  view: ViewId | (string & {})
): boolean {
  if (views == null) return true
  return views.some((v) => canonicalViewId(v) === view)
}

export function canOpenPath(
  views: readonly unknown[] | null | undefined,
  path: string,
  exts: readonly WebExtension[] = extensions
): boolean {
  const view = viewForPath(path, exts)
  return view == null || hasPanelView(views, view)
}

export { CORE_ROLES }

/**
 * `/me` 的 `views` 字段转成去重的裸 ID 列表。`null` / 缺省返回 `undefined`（旧后端没有
 * 角色表）；显式下发但不是数组时按空表处理；不是字符串或为空的元素直接丢弃。
 */
function viewIdsOf(views: unknown): string[] | undefined {
  if (views == null) return undefined
  if (!Array.isArray(views)) return []
  return [...new Set(views.map(canonicalViewId).filter(Boolean))]
}

/**
 * 把 `/api/panel/me` 下发的视图归一成守卫、侧栏共用的那一份（可重复调用，结果不变）：
 * - 视图 ID 去掉前导斜杠并去重，非字符串元素丢弃；
 * - 扩展认领的角色交给该扩展的 `normalizeViews`，扩展没提供时为空表；
 * - 角色缺失或谁都不认识（`undefined`、空串、`guest`…）一律为空表（fail closed），
 *   后端给了什么 `views` 都不认；
 * - admin / super / user 缺 `views` 时保持 `undefined`（没有角色表的服务端，全部放行）；
 * - admin / super / user 有 `vm` 时补上 `lifecycles`：后端还没有单独下发账号生命周期视图，
 *   沿用它一直跟随 `vm` 的口径。
 */
export function normalizeMeViews(
  role: unknown,
  views: unknown,
  exts: readonly WebExtension[] = extensions
): string[] | undefined {
  const ids = viewIdsOf(views)
  const ext = extensionForRole(role, exts)
  if (ext) {
    if (!ext.normalizeViews) return []
    return viewIdsOf(ext.normalizeViews(role as string, ids)) ?? []
  }
  if (typeof role !== 'string' || !CORE_ROLES.includes(role)) return []
  if (ids == null) return undefined
  if (ids.includes('vm') && !ids.includes('lifecycles')) ids.push('lifecycles')
  return ids
}
