import { normalizeMeViews } from '@/config/nav'
import { describe, expect, it } from 'vitest'
import { homePathFor, navGroupsFor, visibleNavGroups } from './sidebar-data'

describe('sidebar permissions', () => {
  it('does not treat an explicit empty view list as unrestricted', () => {
    expect(navGroupsFor([])).toEqual([])
  })

  it('shows only routes named by the panel capability list', () => {
    const groups = navGroupsFor(['overview', 'logs'])
    const urls = groups.flatMap((group) => group.items.map((item) => item.url))

    expect(urls).toEqual(['/overview', '/logs'])
  })

  it('keeps the monitoring pages together in hub order', () => {
    // A stale `usage` capability from an older server must not resurrect the removed page.
    const groups = navGroupsFor([
      'usage',
      'logs',
      'statistics',
      'overview',
      'vm',
      'lifecycles',
    ])

    expect(groups[0].title).toBe('监控')
    expect(groups[0].items.map((item) => item.url)).toEqual([
      '/overview',
      '/statistics',
      '/logs',
    ])
    // 账号生命周期是独立视图：裸 `vm` 不再带出它，归一后的 `/me` 会补上。
    expect(groups[1].items.map((item) => item.url)).toEqual(['/vm'])
    expect(
      navGroupsFor(['vm', 'lifecycles'])[0].items.map((item) => item.url)
    ).toEqual(['/vm', '/lifecycles'])
  })

  it('shows read-only viewers (gemini_viewer / pool_viewer) only 日志 and 虚拟机', () => {
    const groups = navGroupsFor(['vm', 'logs'])
    expect(groups.map((group) => group.title)).toEqual(['监控', '资源'])
    expect(
      groups.flatMap((group) => group.items.map((item) => item.url))
    ).toEqual(['/logs', '/vm'])
    expect(homePathFor(['vm', 'logs'])).toBe('/vm')
  })

  it('places the AFO admin pages in 监控 and 资源 for admin', () => {
    const groups = navGroupsFor(null)
    expect(groups[0].items.map((item) => item.url)).toContain('/gemini-audit')
    const resources = groups[1].items.map((item) => item.url)
    expect(resources.indexOf('/slot-lifecycle')).toBe(
      resources.indexOf('/lifecycles') + 1
    )
    const nonAdmin = navGroupsFor([
      'overview',
      'statistics',
      'logs',
      'vm',
      'lifecycles',
    ]).flatMap((group) => group.items.map((item) => item.url))
    expect(nonAdmin).not.toContain('/gemini-audit')
    expect(nonAdmin).not.toContain('/slot-lifecycle')
  })

  // P2-2：`/me` 未返回（store 里 me === null）时不渲染任何分组，不能先闪出全部管理入口。
  it('defers every privileged link while /me is pending', () => {
    expect(visibleNavGroups(null)).toEqual([])
    expect(visibleNavGroups(undefined)).toEqual([])
    const all = navGroupsFor(null).flatMap((g) => g.items.map((i) => i.url))
    expect(all).toContain('/gemini-audit')
    expect(all).toContain('/slot-lifecycle')
    // 已知可写角色、后端没给 views（旧服务端）仍按原规则全部放行。
    for (const role of ['admin', 'super', 'user']) {
      expect(visibleNavGroups({ role, views: undefined })).toEqual(
        navGroupsFor(null)
      )
    }
  })

  // Round 2 P2-1：角色缺失或不认识、又没有 views 时不显示任何管理分组。
  it.each([undefined, null, '', 'guest'])(
    'shows nothing for role %j when /me omits views',
    (role) => {
      expect(visibleNavGroups({ role, views: undefined })).toEqual([])
      expect(visibleNavGroups({ role, views: null })).toEqual([])
      expect(visibleNavGroups({ views: undefined })).toEqual([])
    }
  )

  // Round 3 P2：缺角色或未知角色带显式管理视图，侧栏同样一项不出。
  it.each([undefined, null, '', 'guest'])(
    'shows nothing for role %j even with explicit admin views',
    (role) => {
      for (const views of [
        ['slots'],
        ['/gemini-audit'],
        ['slots', 'gemini-audit', 'users', 'overview'],
      ]) {
        expect(visibleNavGroups({ role, views })).toEqual([])
      }
    }
  )

  it('drops non-string view entries instead of throwing', () => {
    const me = {
      role: 'pool_viewer',
      views: ['vm', null, 'logs'] as unknown as string[],
    }
    const urls = visibleNavGroups(me).flatMap((g) => g.items.map((i) => i.url))
    expect(urls).toEqual(['/logs', '/vm'])
    expect(
      visibleNavGroups({ role: 'admin', views: [null] as unknown as string[] })
    ).toEqual([])
  })

  it('normalizes slashed view IDs before filtering the sidebar', () => {
    const urls = visibleNavGroups({
      role: 'pool_viewer',
      views: ['/vm', '/logs'],
    }).flatMap((g) => g.items.map((i) => i.url))
    expect(urls).toEqual(['/logs', '/vm'])
  })

  it('caps a known viewer to 日志 / 虚拟机 even when /me omits views', () => {
    for (const role of ['gemini_viewer', 'pool_viewer']) {
      // 与 meQueryOptions 的 queryFn 用同一个归一化。
      const me = { role, views: normalizeMeViews(role, undefined) }
      expect(me.views).toEqual(['vm', 'logs'])
      const urls = visibleNavGroups(me).flatMap((g) =>
        g.items.map((i) => i.url)
      )
      expect(urls).toEqual(['/logs', '/vm'])
    }
  })

  it('lands each role on 总览, else 虚拟机, else its first page', () => {
    expect(homePathFor(null)).toBe('/overview')
    expect(homePathFor(['overview', 'cluster', 'logs', 'vm'])).toBe('/overview')
    expect(homePathFor(['vm', 'proxies', 'keys', 'logs'])).toBe('/vm')
    expect(homePathFor(['keys', 'logs'])).toBe('/logs')
    expect(homePathFor(['billing'])).toBe('/welcome')
    expect(homePathFor([])).toBe('/welcome')
  })

  it('shows nothing until /me arrives and nothing for an unknown role', () => {
    expect(visibleNavGroups(null)).toEqual([])
    expect(visibleNavGroups(undefined)).toEqual([])
    expect(visibleNavGroups({ role: 'guest', views: ['overview'] })).toEqual([])
    expect(visibleNavGroups({ views: null })).toEqual([])
  })

  it('normalises /me before filtering the sidebar', () => {
    const urls = visibleNavGroups({
      role: 'user',
      views: ['/vm', 'keys'],
    }).flatMap((group) => group.items.map((item) => item.url))
    expect(urls).toEqual(['/vm', '/lifecycles', '/keys'])
    expect(visibleNavGroups({ role: 'admin', views: null })).toEqual(
      navGroupsFor(null)
    )
  })
})
