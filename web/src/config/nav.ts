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

export const ROUTE_VIEWS = {
  '/': null,
  '/account': null,
  '/todo': 'vm',
  '/more': null,
  '/overview': 'overview',
  '/statistics': 'statistics',
  '/logs': 'logs',
  '/cluster': 'cluster',
  '/machines': 'machines',
  '/vm': 'vm',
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
} as const satisfies Record<AuthenticatedPath, ViewId | null>

export function canonicalPath(path: string): string {
  const bare = path
    .split(/[?#]/)[0]
    .toLowerCase()
    .replace(/\/{2,}/g, '/')
  const trimmed = bare.replace(/\/+$/, '')
  return trimmed.startsWith('/') ? trimmed || '/' : `/${trimmed}`
}

export function consoleEntry(
  mobile = isMobileViewport()
): '/todo' | '/overview' {
  return mobile ? '/todo' : '/overview'
}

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
      !(route in ROUTE_VIEWS)
    )
  })
}

export function canonicalViewId(view: unknown): string {
  return typeof view === 'string' ? view.replace(/^\/+/, '') : ''
}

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

function viewIdsOf(views: unknown): string[] | undefined {
  if (views == null) return undefined
  if (!Array.isArray(views)) return []
  return [...new Set(views.map(canonicalViewId).filter(Boolean))]
}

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
