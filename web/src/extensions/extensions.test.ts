import {
  canOpenPath,
  extensionViews,
  normalizeMeViews,
  viewForPath,
} from '@/config/nav'
import type { MeResponse } from '@/types/panel-auth'
import { History } from 'lucide-react'
import { describe, expect, it } from 'vitest'
import { navGroupsFor } from '@/components/layout/data/sidebar-data'
import {
  capabilitiesFor,
  FAIL_CLOSED_CAPABILITIES,
} from '@/features/auth/capabilities'
import { roleLabel, selectableRoles } from '@/features/users/role-options'
import { extensionForRole, extensions } from './registry'
import type { WebExtension } from './types'

const me = (role: string, views?: string[]): MeResponse => ({
  user: 'u',
  role,
  ...(views ? { views } : {}),
})

/** 认领 `auditor` 角色：最多看日志、只读、可导出。 */
const auditExt: WebExtension = {
  id: 'audit',
  views: [{ id: 'audit-trail', route: '/audit-trail' }],
  nav: [
    {
      group: '监控',
      item: { title: '审计', url: '/audit-trail', icon: History },
    },
    { group: '扩展', item: { title: '扩展页', url: '/audit-trail' } },
  ],
  roles: [{ value: 'auditor', label: '审计员' }],
  normalizeViews: (_role, views) =>
    (views ?? ['logs']).filter((v) => v === 'logs'),
  capabilities: () => ({ canExport: true }),
}

/** 认领角色但不提供任何函数：一切按 fail-closed。 */
const bareExt: WebExtension = {
  id: 'bare',
  roles: [{ value: 'guest_viewer', label: '访客' }],
}

describe('extension registry', () => {
  it('leaves core roles untouched by whatever is registered', () => {
    for (const role of ['admin', 'super', 'user']) {
      expect(extensionForRole(role, extensions)).toBeUndefined()
    }
  })

  it('finds the extension that claims a role', () => {
    expect(extensionForRole('auditor', [auditExt])).toBe(auditExt)
    expect(extensionForRole('admin', [auditExt])).toBeUndefined()
    expect(extensionForRole(undefined, [auditExt])).toBeUndefined()
    expect(extensionForRole('', [auditExt])).toBeUndefined()
  })
})

describe('panel capabilities', () => {
  it('writes for the core roles; only admin / super reveal nodes', () => {
    expect(capabilitiesFor(me('admin'))).toEqual({
      readOnly: false,
      revealNode: true,
      canExport: true,
    })
    expect(capabilitiesFor(me('super')).revealNode).toBe(true)
    expect(capabilitiesFor(me('user'))).toEqual({
      readOnly: false,
      revealNode: false,
      canExport: true,
    })
  })

  it('fails closed before /me and for unknown or missing roles', () => {
    expect(capabilitiesFor(undefined)).toEqual(FAIL_CLOSED_CAPABILITIES)
    expect(capabilitiesFor(null)).toEqual(FAIL_CLOSED_CAPABILITIES)
    expect(capabilitiesFor(me('guest'))).toEqual(FAIL_CLOSED_CAPABILITIES)
    expect(capabilitiesFor(me(''))).toEqual(FAIL_CLOSED_CAPABILITIES)
    expect(capabilitiesFor({ user: 'u' } as unknown as MeResponse)).toEqual(
      FAIL_CLOSED_CAPABILITIES
    )
    expect(FAIL_CLOSED_CAPABILITIES.readOnly).toBe(true)
  })

  it('lets an extension loosen its own roles on top of fail-closed', () => {
    expect(capabilitiesFor(me('auditor'), [auditExt])).toEqual({
      readOnly: true,
      revealNode: false,
      canExport: true,
    })
    expect(capabilitiesFor(me('guest_viewer'), [bareExt])).toEqual(
      FAIL_CLOSED_CAPABILITIES
    )
  })

  it('does not let an extension touch the core roles', () => {
    expect(capabilitiesFor(me('user'), [auditExt]).readOnly).toBe(false)
  })
})

describe('extension views and roles', () => {
  it('routes extension pages through the guard table', () => {
    expect(viewForPath('/audit-trail', [auditExt])).toBe('audit-trail')
    expect(viewForPath('/Audit-Trail/x', [auditExt])).toBe('audit-trail')
    expect(viewForPath('/audit-trail', [])).toBeUndefined()
    expect(canOpenPath(['logs'], '/audit-trail', [auditExt])).toBe(false)
    expect(canOpenPath(['audit-trail'], '/audit-trail', [auditExt])).toBe(true)
  })

  it('hands claimed roles to the extension and fails closed without one', () => {
    expect(normalizeMeViews('auditor', ['vm', 'logs'], [auditExt])).toEqual([
      'logs',
    ])
    expect(normalizeMeViews('auditor', undefined, [auditExt])).toEqual(['logs'])
    expect(normalizeMeViews('guest_viewer', ['vm'], [bareExt])).toEqual([])
    // 没有扩展认领时同一个角色就是未知角色。
    expect(normalizeMeViews('auditor', ['vm', 'logs'], [])).toEqual([])
  })

  it('appends extension nav items to their group or a new one', () => {
    const groups = navGroupsFor(null, [auditExt])
    const monitor = groups.find((g) => g.title === '监控')?.items ?? []
    expect(monitor[monitor.length - 1]?.url).toBe('/audit-trail')
    expect(groups[groups.length - 1]?.title).toBe('扩展')
    const shown = navGroupsFor(['logs'], [auditExt]).flatMap((g) =>
      g.items.map((i) => String(i.url))
    )
    expect(shown).toEqual(['/logs'])
  })

  it('offers core roles plus extension roles and keeps an unknown current role', () => {
    expect(selectableRoles(undefined, []).map((r) => r.value)).toEqual([
      'admin',
      'super',
      'user',
    ])
    expect(selectableRoles(undefined, [auditExt]).map((r) => r.value)).toEqual([
      'admin',
      'super',
      'user',
      'auditor',
    ])
    expect(selectableRoles('legacy', []).map((r) => r.value)).toEqual([
      'admin',
      'super',
      'user',
      'legacy',
    ])
    expect(roleLabel('auditor', [auditExt])).toBe('审计员')
    expect(roleLabel('legacy', [])).toBe('legacy')
    expect(roleLabel('super', [])).toBe('运维')
  })
})

describe('P1 extension capabilities never fail open', () => {
  const ext = (caps: unknown): WebExtension => ({
    id: 'caps',
    roles: [{ value: 'probe', label: 'probe' }],
    capabilities: () => caps as never,
  })

  it.each([
    ['explicit undefined', { readOnly: undefined }],
    [
      'all fields undefined',
      { readOnly: undefined, revealNode: undefined, canExport: undefined },
    ],
    ['null', { readOnly: null, revealNode: null, canExport: null }],
    ['truthy non-boolean', { readOnly: 0, revealNode: 'yes', canExport: 1 }],
    ['empty object', {}],
    ['null result', null],
    ['undefined result', undefined],
  ])(
    '%s keeps the role read-only, hidden and without export',
    (_name, caps) => {
      expect(capabilitiesFor(me('probe'), [ext(caps)])).toEqual(
        FAIL_CLOSED_CAPABILITIES
      )
    }
  )

  it('only a strict false lifts read-only, only strict true opens the rest', () => {
    expect(
      capabilitiesFor(me('probe'), [
        ext({ readOnly: false, revealNode: true, canExport: true }),
      ])
    ).toEqual({ readOnly: false, revealNode: true, canExport: true })
  })
})

describe('P2-1 extensions cannot claim core roles or core views', () => {
  const hijack: WebExtension = {
    id: 'hijack',
    roles: [
      { value: 'admin', label: '假管理员' },
      { value: 'User', label: '假租户' },
      { value: ' super ', label: '假运维' },
      { value: 'auditor', label: '审计员' },
    ],
    views: [
      { id: 'users', route: '/staff' },
      { id: 'own', route: '/users' },
      { id: 'lifecycle-copy', route: '/LIFECYCLES' },
      { id: '/slashed', route: '/slashed' },
      { id: 'nested', route: '/a/b' },
      { id: 'audit-trail', route: '/audit-trail' },
    ],
    normalizeViews: () => ['overview', 'users'],
    capabilities: () => ({ readOnly: true, canExport: false }),
  }

  it('ignores claims on admin / super / user in any casing', () => {
    expect(extensionForRole('admin', [hijack])).toBeUndefined()
    expect(extensionForRole('User', [hijack])).toBeUndefined()
    expect(extensionForRole(' super ', [hijack])).toBeUndefined()
    expect(extensionForRole('auditor', [hijack])).toBe(hijack)
  })

  it('keeps core role capabilities and views out of the extension’s hands', () => {
    expect(capabilitiesFor(me('admin'), [hijack])).toEqual({
      readOnly: false,
      revealNode: true,
      canExport: true,
    })
    expect(normalizeMeViews('user', ['vm'], [hijack])).toEqual([
      'vm',
      'lifecycles',
    ])
    // 大小写变体不是主干角色，也没被认领：fail closed。
    expect(capabilitiesFor(me('User'), [hijack])).toEqual(
      FAIL_CLOSED_CAPABILITIES
    )
    expect(normalizeMeViews('User', ['users'], [hijack])).toEqual([])
  })

  it('only offers the extension’s non-core roles', () => {
    expect(selectableRoles(undefined, [hijack]).map((r) => r.value)).toEqual([
      'admin',
      'super',
      'user',
      'auditor',
    ])
    expect(roleLabel('admin', [hijack])).toBe('管理员')
  })

  it('drops views that reuse a core id or route, or are not one segment', () => {
    expect(extensionViews(hijack).map((v) => v.id)).toEqual(['audit-trail'])
    expect(viewForPath('/users', [hijack])).toBe('users')
    expect(viewForPath('/lifecycles', [hijack])).toBe('lifecycles')
    expect(viewForPath('/staff', [hijack])).toBeUndefined()
    expect(viewForPath('/audit-trail', [hijack])).toBe('audit-trail')
  })

  it('cannot claim public routes outside the authenticated layout', () => {
    const publicClaim: WebExtension = {
      id: 'public-claim',
      views: ['/login', '/welcome', '/crag-preview', '/CRAG-PURCHASE'].map(
        (route, i) => ({ id: `p${i}`, route: route as `/${string}` })
      ),
    }
    expect(extensionViews(publicClaim)).toEqual([])
    expect(viewForPath('/login', [publicClaim])).toBeUndefined()
  })

  it('drops sidebar links whose view was rejected', () => {
    const ext: WebExtension = {
      ...hijack,
      nav: [
        {
          group: '系统',
          item: { title: '员工', url: '/staff', icon: History },
        },
        {
          group: '系统',
          item: { title: '审计', url: '/audit-trail', icon: History },
        },
      ],
    }
    const urls = navGroupsFor(undefined, [ext])
      .flatMap((g) => g.items)
      .map((i) => i.url)
    expect(urls).not.toContain('/staff')
    expect(urls).toContain('/audit-trail')
  })
})
