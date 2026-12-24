import { extensions } from '@/extensions/registry'
import { describe, expect, it } from 'vitest'
import { navGroupsFor } from '@/components/layout/data/sidebar-data'
import {
  ROUTE_VIEWS,
  canOpenPath,
  canonicalPath,
  canonicalViewId,
  consoleEntry,
  extensionViews,
  hasPanelView,
  normalizeMeViews,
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

// Mirror of PANEL_VIEWS in crates/control-plane/vm2-panel/src/acl.rs.
const BACKEND_VIEWS: ViewId[] = [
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
  'machines',
]
// 前端独立出来、后端还没单独下发的视图：由 normalizeMeViews 跟随 `vm` 补上。
const FRONTEND_VIEWS: ViewId[] = ['lifecycles']
const PANEL_VIEWS: ViewId[] = [...BACKEND_VIEWS, ...FRONTEND_VIEWS]
// `/me` 归一之后各角色的视图（后端视图 + 跟随 `vm` 的 lifecycles）。
const ROLE_VIEWS: Record<'admin' | 'super' | 'user', ViewId[]> = {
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

  it('only names views the backend defines or the frontend derives', () => {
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
    // 管理员另有已登记扩展的视图（扩展后端一并下发给管理员）。
    const extViews = extensions.flatMap((e) =>
      extensionViews(e).map((v) => v.id)
    )
    expect(openPages([...ROLE_VIEWS.admin, ...extViews])).toEqual(PAGE_PATHS)
  })

  it('super opens monitoring, subscriptions and the VM pages', () => {
    expect(openPages(ROLE_VIEWS.super)).toEqual([
      '/',
      '/account',
      '/cluster',
      '/crag-subscription',
      '/lifecycles',
      '/logs',
      '/more',
      '/overview',
      '/specs',
      '/statistics',
      '/todo',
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
      '/more',
      '/proxies',
      '/specs',
      '/statistics',
      '/todo',
      '/vm',
      '/vm/$id',
    ])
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
    expect(openPages([])).toEqual(['/', '/account', '/more'])
    expect(hasPanelView(['/keys'], 'keys')).toBe(true)
  })
})

describe('mobile pages', () => {
  it('ties 待办 to the vm view and leaves 更多 open to every account', () => {
    expect(viewForPath('/todo')).toBe('vm')
    expect(viewForPath('/more')).toBeNull()
    expect(canOpenPath(['keys', 'logs'], '/todo')).toBe(false)
  })

  it('enters the console on 待办 on a phone and on 总览 elsewhere', () => {
    expect(consoleEntry(true)).toBe('/todo')
    expect(consoleEntry(false)).toBe('/overview')
  })
})

describe('canonical paths and view ids', () => {
  it.each([
    ['/VM/one', '/vm/one'],
    ['//vm//one/', '/vm/one'],
    ['/Logs?x=1#top', '/logs'],
    ['vm', '/vm'],
    ['/', '/'],
    ['', '/'],
  ])('%s → %s', (path, canonical) => {
    expect(canonicalPath(path)).toBe(canonical)
  })

  it('does not let case or slashes bypass the guard', () => {
    const user = ROLE_VIEWS.user
    expect(canOpenPath(user, '/USERS')).toBe(false)
    expect(canOpenPath(user, '//users/')).toBe(false)
    expect(canOpenPath(user, '/Settings/about')).toBe(false)
    expect(viewForPath('/VM/one')).toBe('vm')
  })

  it('strips leading slashes and ignores non-string view ids', () => {
    expect(canonicalViewId('/keys')).toBe('keys')
    expect(canonicalViewId('//keys')).toBe('keys')
    expect(canonicalViewId(42)).toBe('')
    expect(canonicalViewId(null)).toBe('')
    expect(hasPanelView([42, null, '/users'], 'users')).toBe(true)
    expect(hasPanelView([42, null], 'users')).toBe(false)
  })
})

describe('normalizeMeViews', () => {
  it('keeps a server without role tables unrestricted for core roles', () => {
    for (const role of ['admin', 'super', 'user']) {
      expect(normalizeMeViews(role, undefined)).toBeUndefined()
      expect(normalizeMeViews(role, null)).toBeUndefined()
    }
  })

  it('fails closed for missing or unknown roles whatever views arrive', () => {
    for (const role of [undefined, null, '', 'guest', 'ADMIN', 7]) {
      expect(normalizeMeViews(role, ['overview', 'users'])).toEqual([])
      expect(normalizeMeViews(role, undefined)).toEqual([])
    }
  })

  it('treats a malformed views field as an empty list, not as unrestricted', () => {
    expect(normalizeMeViews('admin', 'users')).toEqual([])
    expect(normalizeMeViews('admin', [1, '', null])).toEqual([])
  })

  it('canonicalises, dedupes, and lets lifecycles follow vm', () => {
    expect(normalizeMeViews('user', ['/vm', 'vm', 'keys'])).toEqual([
      'vm',
      'keys',
      'lifecycles',
    ])
    expect(normalizeMeViews('super', ['logs'])).toEqual(['logs'])
    expect(normalizeMeViews('admin', ['vm', 'lifecycles'])).toEqual([
      'vm',
      'lifecycles',
    ])
  })

  it('is idempotent', () => {
    const once = normalizeMeViews('user', ['/vm', 'keys'])
    expect(normalizeMeViews('user', once)).toEqual(once)
  })
})
