import { VIEW_TITLES, type ViewId } from '@/config/nav'
import { describe, expect, it } from 'vitest'
import { homePathFor, navGroupsFor, visibleNavGroups } from './sidebar-data'

describe('sidebar permissions', () => {
  it('uses the page titles for built-in navigation and search', () => {
    for (const group of navGroupsFor(null, [])) {
      for (const item of group.items) {
        const view = String(item.url).slice(1) as ViewId
        expect(item.title).toBe(VIEW_TITLES[view])
      }
    }
  })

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

  it('lands each role on 总览, else 虚拟机, else its first page', () => {
    expect(homePathFor(null)).toBe('/overview')
    expect(homePathFor(['overview', 'cluster', 'logs', 'vm'])).toBe('/overview')
    expect(homePathFor(['vm', 'proxies', 'keys', 'logs'])).toBe('/vm')
    expect(homePathFor(['keys', 'logs'])).toBe('/logs')
    expect(homePathFor(['billing'])).toBe('/welcome')
    expect(homePathFor([])).toBe('/welcome')
  })

  it('lands a phone on 待办 when the account can see it', () => {
    expect(homePathFor(['overview', 'vm'], true)).toBe('/todo')
    expect(homePathFor(['vm', 'keys'], true)).toBe('/todo')
    expect(homePathFor(['overview', 'logs'], true)).toBe('/overview')
    expect(homePathFor(['keys', 'logs'], true)).toBe('/logs')
    expect(homePathFor([], true)).toBe('/welcome')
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
