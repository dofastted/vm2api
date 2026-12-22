import { describe, expect, it } from 'vitest'
import { navGroupsFor } from '@/components/layout/data/sidebar-data'
import {
  ROUTE_VIEWS,
  backendSupportsViewerRoles,
  canOpenPath,
  canonicalPath,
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

  // Round 2 P1-1：TanStack 路由大小写不敏感，鉴权按同一规范路径查表。
  it.each([
    ['/VM/one', 'vm'],
    ['/Vm', 'vm'],
    ['/vm/one/', 'vm'],
    ['//vm//one', 'vm'],
    ['/Slot-Lifecycle', 'slots'],
    ['/SLOT-LIFECYCLE/', 'slots'],
    ['/Gemini-Audit', 'gemini-audit'],
    ['/Gemini-Audit?tab=bindings', 'gemini-audit'],
    ['/Users', 'users'],
  ] as const)('matches %s case-insensitively → %s', (path, view) => {
    expect(viewForPath(path)).toBe(view)
  })

  it('canonicalizes paths the way the router matches them', () => {
    expect(canonicalPath('/VM/One/')).toBe('/vm/one')
    expect(canonicalPath('/Overview?x=1#y')).toBe('/overview')
    expect(canonicalPath('//vm//a//')).toBe('/vm/a')
    expect(canonicalPath('/')).toBe('/')
    expect(canonicalPath('')).toBe('/')
  })

  it.each(['gemini_viewer', 'pool_viewer'] as const)(
    '%s cannot reach admin pages through mixed-case paths',
    (role) => {
      const views = normalizeMeViews(role, ['vm', 'logs'])!
      expect(canOpenPath(views, '/Slot-Lifecycle')).toBe(false)
      expect(canOpenPath(views, '/Gemini-Audit')).toBe(false)
      expect(canOpenPath(views, '/USERS')).toBe(false)
      expect(canOpenPath(views, '/VM')).toBe(true)
      expect(canOpenPath(views, '/Logs/')).toBe(true)
    }
  )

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

// 与后端 `/api/panel/me` 实际下发的 views 逐字对齐（vm2-panel `acl.rs`），
// 不用上面那张提前加了新视图的镜像表，免得掩盖新旧后端差异（P1-3）。
const BASELINE_PANEL_VIEWS = [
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
]
/** 基线 feat-afo-runway（edea91bbd）`acl.rs`：没有 lifecycles / gemini-audit / slots，也没有 viewer 角色。 */
const BASELINE_ME_VIEWS = {
  admin: BASELINE_PANEL_VIEWS,
  super: [
    'overview',
    'cluster',
    'logs',
    'statistics',
    'vm',
    'specs',
    'crag-subscription',
  ],
  user: [
    'vm',
    'specs',
    'keys',
    'billing',
    'logs',
    'statistics',
    'crag-subscription',
  ],
}
/** 配套后端 #4645 `acl.rs`：PANEL_VIEWS 加 slots / gemini-audit / lifecycles，USER / SUPER 加 lifecycles。 */
const PR4645_ME_VIEWS = {
  admin: [...BASELINE_PANEL_VIEWS, 'slots', 'gemini-audit', 'lifecycles'],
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
    'keys',
    'billing',
    'logs',
    'statistics',
    'crag-subscription',
  ],
  gemini_viewer: ['vm', 'logs'],
  pool_viewer: ['vm', 'logs'],
}

describe('/me views from the baseline backend (no AFO ACL yet)', () => {
  it.each(['admin', 'super', 'user'] as const)(
    '%s keeps 账号生命周期 on the sidebar and through the guard',
    (role) => {
      const views = normalizeMeViews(role, BASELINE_ME_VIEWS[role])!
      expect(views).toContain('lifecycles')
      expect(canOpenPath(views, '/lifecycles')).toBe(true)
      const urls = navGroupsFor(views).flatMap((g) =>
        g.items.map((i) => String(i.url))
      )
      expect(urls).toContain('/lifecycles')
    }
  )

  it('does not invent the AFO admin pages on the baseline backend', () => {
    const views = normalizeMeViews('admin', BASELINE_ME_VIEWS.admin)!
    expect(canOpenPath(views, '/gemini-audit')).toBe(false)
    expect(canOpenPath(views, '/slot-lifecycle')).toBe(false)
    expect(backendSupportsViewerRoles(BASELINE_ME_VIEWS.admin)).toBe(false)
  })

  it('never grants 账号生命周期 to a role without the vm view', () => {
    expect(normalizeMeViews('user', ['logs'])).toEqual(['logs'])
  })
})

describe('/me views from the companion backend (#4645)', () => {
  it.each(['admin', 'super', 'user'] as const)(
    '%s gets 账号生命周期 exactly as advertised',
    (role) => {
      const views = normalizeMeViews(role, PR4645_ME_VIEWS[role])!
      expect(views).toEqual(PR4645_ME_VIEWS[role])
      expect(canOpenPath(views, '/lifecycles')).toBe(true)
    }
  )

  it('admin gets 只读客户 / 槽位生命周期 when advertised', () => {
    const views = normalizeMeViews('admin', PR4645_ME_VIEWS.admin)!
    expect(canOpenPath(views, '/gemini-audit')).toBe(true)
    expect(canOpenPath(views, '/slot-lifecycle')).toBe(true)
    expect(backendSupportsViewerRoles(PR4645_ME_VIEWS.admin)).toBe(true)
  })

  it.each(['gemini_viewer', 'pool_viewer'] as const)(
    '%s never opens /lifecycles, even if views are omitted or overbroad',
    (role) => {
      for (const raw of [
        PR4645_ME_VIEWS[role],
        undefined,
        null,
        [...BASELINE_PANEL_VIEWS, 'lifecycles', 'slots', 'gemini-audit'],
      ]) {
        const views = normalizeMeViews(role, raw)!
        expect(views.every((v) => v === 'vm' || v === 'logs')).toBe(true)
        expect(canOpenPath(views, '/lifecycles')).toBe(false)
        expect(canOpenPath(views, '/slot-lifecycle')).toBe(false)
        expect(canOpenPath(views, '/users')).toBe(false)
        expect(canOpenPath(views, '/vm')).toBe(true)
      }
    }
  )

  it('keeps a missing view list unrestricted only for non-viewer roles', () => {
    expect(normalizeMeViews('admin', undefined)).toBeUndefined()
    expect(normalizeMeViews('pool_viewer', undefined)).toEqual(['vm', 'logs'])
  })
})

// Round 2 P2-1：角色缺失或不认识又没有 views，不能退回「全部放行」。
describe('/me without a known role', () => {
  it.each([undefined, null, '', 'guest', 'Admin'])(
    'role %j without views gets no pages',
    (role) => {
      for (const raw of [undefined, null]) {
        const views = normalizeMeViews(role, raw)
        expect(views).toEqual([])
        expect(navGroupsFor(views)).toEqual([])
        for (const path of [
          '/slot-lifecycle',
          '/gemini-audit',
          '/users',
          '/settings',
          '/overview',
          '/vm',
        ]) {
          expect(canOpenPath(views, path)).toBe(false)
        }
      }
    }
  )

  // Round 3 P2：身份不明时 `/me` 给了什么视图都不认，管理视图更不能放行。
  it.each([undefined, null, '', 'guest', 'Admin', 42])(
    'role %j ignores even an explicit view list',
    (role) => {
      for (const raw of [
        ['slots'],
        ['/gemini-audit'],
        ['slots', 'gemini-audit'],
        ['overview', 'users', 'settings', 'vm', 'logs'],
        ['logs'],
      ]) {
        const views = normalizeMeViews(role, raw)
        expect(views).toEqual([])
        expect(navGroupsFor(views)).toEqual([])
        for (const path of [
          '/slot-lifecycle',
          '/gemini-audit',
          '/users',
          '/vm',
          '/vm/one',
          '/logs',
        ]) {
          expect(canOpenPath(views, path)).toBe(false)
        }
      }
    }
  )

  it('is idempotent, so the guard and the sidebar can re-apply it', () => {
    for (const [role, raw] of [
      ['admin', BASELINE_ME_VIEWS.admin],
      ['user', ['/vm', '/logs']],
      ['gemini_viewer', ['/vm', '/logs', '/users']],
      ['guest', undefined],
      ['admin', undefined],
    ] as const) {
      const once = normalizeMeViews(role, raw)
      expect(normalizeMeViews(role, once)).toEqual(once)
    }
  })
})

// Round 3 P2：异常 `/me` 的 views 里混了非字符串，不能让整个 `/me` 查询失败，
// 也不能因为「全部不合法」退回旧后端缺 views 时的全放行分支。
describe('/me views with malformed entries', () => {
  it.each(['gemini_viewer', 'pool_viewer'] as const)(
    '%s drops non-string entries instead of throwing',
    (role) => {
      const raw = ['vm', null, 'logs', 42, {}, ['vm'], undefined, '']
      expect(() => normalizeMeViews(role, raw)).not.toThrow()
      expect(normalizeMeViews(role, raw)).toEqual(['vm', 'logs'])
      expect(normalizeMeViews(role, ['vm', null, 'logs'])).toEqual(
        normalizeMeViews(role, ['vm', 'logs'])
      )
    }
  )

  it('keeps the valid entries for known writable roles', () => {
    expect(normalizeMeViews('super', ['/overview', null, 'vm', 7])).toEqual(
      normalizeMeViews('super', ['overview', 'vm'])
    )
  })

  it.each(['admin', 'super', 'user', 'gemini_viewer', 'pool_viewer'] as const)(
    '%s with an all-invalid explicit list gets no pages, not "unrestricted"',
    (role) => {
      for (const raw of [[null], [1, {}, []], [''], 'vm', 42, { vm: true }]) {
        const views = normalizeMeViews(role, raw)
        expect(views).toEqual([])
        expect(canOpenPath(views, '/users')).toBe(false)
        expect(canOpenPath(views, '/slot-lifecycle')).toBe(false)
        expect(navGroupsFor(views)).toEqual([])
      }
    }
  )

  it('never throws from the view helpers on malformed lists', () => {
    const raw = ['vm', null, 3] as unknown as string[]
    expect(() => hasPanelView(raw, 'vm')).not.toThrow()
    expect(hasPanelView(raw, 'vm')).toBe(true)
    expect(canOpenPath(raw, '/logs')).toBe(false)
    expect(backendSupportsViewerRoles([null, 'slots'])).toBe(true)
  })
})

// Round 2 P2-2：`hasPanelView` 一直接受 `/vm` 写法，归一化也要先去掉前导斜杠。
describe('/me views with leading slashes', () => {
  it.each(['gemini_viewer', 'pool_viewer'] as const)(
    '%s with ["/vm","/logs"] behaves like bare IDs',
    (role) => {
      const views = normalizeMeViews(role, ['/vm', '/logs'])!
      expect(views).toEqual(['vm', 'logs'])
      expect(views).toEqual(normalizeMeViews(role, ['vm', 'logs']))
      expect(canOpenPath(views, '/vm')).toBe(true)
      expect(canOpenPath(views, '/logs')).toBe(true)
      expect(canOpenPath(views, '/lifecycles')).toBe(false)
      expect(navGroupsFor(views)).toEqual(navGroupsFor(['vm', 'logs']))
    }
  )

  it('caps slashed overbroad viewer lists the same way', () => {
    expect(
      normalizeMeViews('gemini_viewer', ['//vm', '/users', '/slots', 'logs'])
    ).toEqual(['vm', 'logs'])
  })

  it('legacy admin ["/overview","/vm","/logs"] keeps 账号生命周期', () => {
    const slashed = normalizeMeViews('admin', ['/overview', '/vm', '/logs'])!
    expect(slashed).toEqual(
      normalizeMeViews('admin', ['overview', 'vm', 'logs'])
    )
    expect(slashed).toContain('lifecycles')
    expect(canOpenPath(slashed, '/lifecycles')).toBe(true)
    expect(canOpenPath(slashed, '/overview')).toBe(true)
  })

  it('recognises slashed AFO views as the new backend', () => {
    expect(backendSupportsViewerRoles(['/slots'])).toBe(true)
    expect(backendSupportsViewerRoles(['/gemini-audit'])).toBe(true)
    // 新后端不补 lifecycles：它自己决定下发与否。
    expect(normalizeMeViews('super', ['/vm', '/slots'])).toEqual([
      'vm',
      'slots',
    ])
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
