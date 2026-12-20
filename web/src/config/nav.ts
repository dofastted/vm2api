import type { FileRoutesById } from '@/routeTree.gen'

export type ViewId =
  | 'overview'
  | 'cluster'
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
  | 'gemini-audit'
  | 'lifecycles'
  | 'slots'

export const VIEW_TITLES: Record<ViewId, string> = {
  overview: '总览',
  cluster: '集群',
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
  api: 'API',
  anthropic: 'Anthropic',
  logs: '日志',
  statistics: '统计',
  database: '数据库',
  settings: '设置',
  plugins: '插件',
  users: '用户',
  wrap: '内核',
  'gemini-audit': '只读客户',
  lifecycles: '账号生命周期',
  slots: '槽位生命周期',
}

// 监控组四页的职责边界，避免同一块数据在多页重复出现。
export const VIEW_DESCRIPTIONS: Partial<Record<ViewId, string>> = {
  overview: '集群健康、账号可用性与近 1 小时服务质量',
  statistics: '今日与历史的请求、费用、Token 和缓存；租户可按每台可用 VM 查看',
  logs: '逐条请求记录，支持筛选、导出与查看详情',
  'gemini-audit': '只读客户的 Key 绑定与预览',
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
  '/overview': 'overview',
  '/statistics': 'statistics',
  '/logs': 'logs',
  '/cluster': 'cluster',
  '/vm': 'vm',
  // 账号生命周期独立成 lifecycles 视图（admin / super / user），租户后端按归属隔离；只读客户不开放。
  '/lifecycles': 'lifecycles',
  // 槽位生命周期（隔离、退役、对账）只给管理员。
  '/slot-lifecycle': 'slots',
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
  '/gemini-audit': 'gemini-audit',
} as const satisfies Record<AuthenticatedPath, ViewId | null>

/**
 * 路由匹配大小写不敏感（`/VM/one`、`/Slot-Lifecycle` 都能进页面），鉴权也按同一口径：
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

/** `undefined` = not a console page (left to the not-found route). */
export function viewForPath(path: string): ViewId | null | undefined {
  const head = `/${canonicalPath(path).split('/').find(Boolean) ?? ''}`
  return head in ROUTE_VIEWS
    ? ROUTE_VIEWS[head as keyof typeof ROUTE_VIEWS]
    : undefined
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
  view: ViewId
): boolean {
  if (views == null) return true
  return views.some((v) => canonicalViewId(v) === view)
}

export function canOpenPath(
  views: readonly unknown[] | null | undefined,
  path: string
): boolean {
  const view = viewForPath(path)
  return view == null || hasPanelView(views, view)
}

/** 只读客户（gemini_viewer / pool_viewer）最多能看的视图，与 vm2-panel acl.rs `VIEWER_VIEWS` 一致。 */
const VIEWER_MAX_VIEWS: readonly string[] = ['vm', 'logs']

/**
 * 只有新版 ACL（#4645 起）才会下发、且只给管理员的视图。`lifecycles` 不算：
 * 前端会给老后端补上它，拿它判断新旧会把老后端误认成新版。
 */
const AFO_ACL_VIEWS: readonly string[] = ['gemini-audit', 'slots']

/** 后端是否已认识只读客户角色（`/me` 下发了 gemini-audit 或 slots）。 */
export function backendSupportsViewerRoles(
  views: readonly unknown[] | null | undefined
): boolean {
  return (views ?? []).some((v) => AFO_ACL_VIEWS.includes(canonicalViewId(v)))
}

const WRITABLE_ROLES: readonly string[] = ['admin', 'super', 'user']

/**
 * `/me` 的 `views` 字段转成去重的裸 ID 列表。`null` / 缺省返回 `undefined`（旧后端没有
 * 角色表）；显式下发但不是数组时按空表处理；数组里不是字符串或为空的元素直接丢弃。
 */
function viewIdsOf(views: unknown): string[] | undefined {
  if (views == null) return undefined
  if (!Array.isArray(views)) return []
  return [...new Set(views.map(canonicalViewId).filter(Boolean))]
}

/**
 * 把 `/api/panel/me` 下发的视图归一成前端守卫、侧栏共用的那一份（可重复调用，结果不变）：
 * - 视图 ID 去掉前导斜杠并去重，非字符串元素丢弃（异常响应不能让整个 `/me` 失败）；
 * - 只读客户无论后端给没给 `views`，最多只能看 `vm` / `logs`；
 * - 角色缺失或不认识（`undefined`、空串、`guest`…）一律收紧为空表，后端给了什么
 *   `views` 都不认：身份不明时不能进任何控制台页面；
 * - admin / super / user 缺 `views` 时保持 `undefined`（没有角色表的服务端，全部放行）；
 *   显式下发但全部不合法时是空表，不能退回这个全放行分支；
 * - 老后端（`views` 不含任何新版 AFO 视图）里，有 `vm` 的 admin / super / user
 *   继续能打开账号生命周期（旧版 `/lifecycles` 跟随 `vm` 视图）。
 */
export function normalizeMeViews(
  role: unknown,
  views: unknown
): string[] | undefined {
  const ids = viewIdsOf(views)
  if (role === 'gemini_viewer' || role === 'pool_viewer') {
    if (ids == null) return [...VIEWER_MAX_VIEWS]
    return ids.filter((v) => VIEWER_MAX_VIEWS.includes(v))
  }
  if (typeof role !== 'string' || !WRITABLE_ROLES.includes(role)) return []
  if (ids == null) return undefined
  if (
    !backendSupportsViewerRoles(ids) &&
    ids.includes('vm') &&
    !ids.includes('lifecycles')
  ) {
    ids.push('lifecycles')
  }
  return ids
}
