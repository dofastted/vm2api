import { describe, expect, it } from 'vitest'
import { navGroupsFor } from '@/components/layout/data/sidebar-data'
import {
  ROUTE_VIEWS,
  canOpenPath,
  hasPanelView,
  viewForPath,
  type ViewId,
} from './nav'

// Every page file under _authenticated, as the path the router serves.
const PAGE_PATHS = Object.keys(
  import.meta.glob('/src/routes/_authenticated/**/*.tsx')
)
  .map((file) =>
    file.replace('/src/routes/_authenticated', '').replace(/\.tsx$/, '')
  )
  .filter((path) => !path.endsWith('/route'))
  .map((path) => path.replace(/\/index$/, '') || '/')
  .sort()

// Mirror of ROLE_VIEWS in src/lib/admin/panel-acl.mjs.
const PANEL_VIEWS: ViewId[] = [
  'overview',
  'cluster',
  'vm',
  'import',
  'pools',
  'specs',
  'proxies',
  'models',
  'risk',
  'system',
  'keys',
  'api',
  'anthropic',
  'logs',
  'statistics',
  'database',
  'settings',
  'plugins',
  'users',
  'wrap',
  'billing',
  'crag-subscription',
  'gemini-audit',
  'lifecycles',
  'slots',
]
const ROLE_VIEWS: Record<
  'admin' | 'super' | 'user' | 'gemini_viewer' | 'pool_viewer',
  ViewId[]
> = {
  admin: PANEL_VIEWS,
  super: [
    'overview',
    'cluster',
    'logs',
    'statistics',
    'vm',
    'lifecycles',
    'specs',
    'crag-subscription',
  ],
  user: [
    'vm',
    'lifecycles',
    'specs',
    'proxies',
    'keys',
    'billing',
    'logs',
    'statistics',
    'crag-subscription',
  ],
  // 只读客户（gemini_viewer / pool_viewer）共用 VIEWER_VIEWS（vm2-panel acl.rs）。
  gemini_viewer: ['vm', 'logs'],
  pool_viewer: ['vm', 'logs'],
}

const concrete = (path: string) =>
  path
    .replace('$id', 'vm-01')
    .replace('$poolId', 'pool_12345678')
    .replace('$tab', 'about')
const openPages = (views: string[] | null) =>
  PAGE_PATHS.filter((path) => canOpenPath(views, concrete(path)))

describe('route ↔ view table', () => {
  it('finds the page files', () => {
    expect(PAGE_PATHS).toContain('/')
    expect(PAGE_PATHS).toContain('/vm/$id')
    expect(PAGE_PATHS).toContain('/pools')
    expect(PAGE_PATHS).toContain('/pools/$poolId')
    expect(PAGE_PATHS).toContain('/settings/$tab')
    expect(PAGE_PATHS).not.toContain('/route')
  })

  it('assigns every page under _authenticated to a view', () => {
    expect(
      PAGE_PATHS.filter((path) => viewForPath(path) === undefined)
    ).toEqual([])
  })

  it('has no entry without a page', () => {
    const heads = new Set(PAGE_PATHS.map((path) => `/${path.split('/')[1]}`))
    expect(Object.keys(ROUTE_VIEWS).filter((key) => !heads.has(key))).toEqual(
      []
    )
  })

  it('only names views the backend defines', () => {
    const named = Object.values(ROUTE_VIEWS).filter((view) => view !== null)
    expect(named.filter((view) => !PANEL_VIEWS.includes(view))).toEqual([])
    expect([...new Set(named)].sort()).toEqual([...PANEL_VIEWS].sort())
  })

  it('maps every sidebar link through the same table', () => {
    const urls = navGroupsFor(null).flatMap((group) =>
      group.items.map((item) => String(item.url))
    )
    expect(urls.filter((url) => !viewForPath(url))).toEqual([])
  })
})

describe('nested pages follow their parent view', () => {
  it.each([
    ['/vm/vm-01', 'vm'],
    ['/vm/vm-01?tab=usage', 'vm'],
    ['/vm/', 'vm'],
    ['/pools/pool_12345678', 'pools'],
    ['/pools/', 'pools'],
    ['/settings/about', 'settings'],
    ['/settings/', 'settings'],
    ['/', null],
  ] as const)('%s → %s', (path, view) => {
    expect(viewForPath(path)).toBe(view)
  })

  it('leaves unknown paths to the not-found page', () => {
    expect(viewForPath('/nope')).toBeUndefined()
    expect(canOpenPath(ROLE_VIEWS.user, '/nope')).toBe(true)
  })

  it('blocks a child exactly when its parent is blocked', () => {
    for (const views of Object.values(ROLE_VIEWS)) {
      expect(canOpenPath(views, '/vm/vm-01')).toBe(canOpenPath(views, '/vm'))
      expect(canOpenPath(views, '/pools/pool_12345678')).toBe(
        canOpenPath(views, '/pools')
      )
      expect(canOpenPath(views, '/settings/about')).toBe(
        canOpenPath(views, '/settings')
      )
    }
  })
})

describe('pages each role can open', () => {
  it('admin opens every page', () => {
    expect(openPages(ROLE_VIEWS.admin)).toEqual(PAGE_PATHS)
  })

  it('super opens monitoring, subscriptions and the VM pages', () => {
    expect(openPages(ROLE_VIEWS.super)).toEqual([
      '/',
      '/account',
      '/cluster',
      '/crag-subscription',
      '/lifecycles',
      '/logs',
      '/overview',
      '/specs',
      '/statistics',
      '/vm',
      '/vm/$id',
    ])
  })

  it('user opens its tenant pages only', () => {
    expect(openPages(ROLE_VIEWS.user)).toEqual([
      '/',
      '/account',
      '/billing',
      '/crag-subscription',
      '/keys',
      '/lifecycles',
      '/logs',
      '/proxies',
      '/specs',
      '/statistics',
      '/vm',
      '/vm/$id',
    ])
  })

  it('gemini viewer opens the stock VM and logs pages only', () => {
    expect(openPages(ROLE_VIEWS.gemini_viewer)).toEqual([
      '/',
      '/account',
      '/logs',
      '/vm',
      '/vm/$id',
    ])
  })

  it('pool viewer opens the same stock VM and logs pages as gemini viewer', () => {
    expect(openPages(ROLE_VIEWS.pool_viewer)).toEqual(
      openPages(ROLE_VIEWS.gemini_viewer)
    )
  })

  it('keeps the AFO admin pages (只读客户 / 槽位生命周期) admin-only', () => {
    for (const role of [
      'super',
      'user',
      'gemini_viewer',
      'pool_viewer',
    ] as const) {
      expect(canOpenPath(ROLE_VIEWS[role], '/gemini-audit')).toBe(false)
      expect(canOpenPath(ROLE_VIEWS[role], '/slot-lifecycle')).toBe(false)
    }
    expect(canOpenPath(ROLE_VIEWS.admin, '/gemini-audit')).toBe(true)
    expect(canOpenPath(ROLE_VIEWS.admin, '/slot-lifecycle')).toBe(true)
    expect(viewForPath('/gemini-audit')).toBe('gemini-audit')
    expect(viewForPath('/slot-lifecycle')).toBe('slots')
    expect(viewForPath('/lifecycles')).toBe('lifecycles')
  })

  it('keeps the sidebar and the guard in agreement', () => {
    const all = navGroupsFor(null).flatMap((group) =>
      group.items.map((item) => String(item.url))
    )
    for (const views of Object.values(ROLE_VIEWS)) {
      const shown = navGroupsFor(views).flatMap((group) =>
        group.items.map((item) => String(item.url))
      )
      expect(all.filter((url) => canOpenPath(views, url))).toEqual(shown)
    }
  })

  it('treats a missing view list as unrestricted and an empty one as none', () => {
    expect(openPages(null)).toEqual(PAGE_PATHS)
    expect(openPages([])).toEqual(['/', '/account'])
    expect(hasPanelView(['/keys'], 'keys')).toBe(true)
  })
})
