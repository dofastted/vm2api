import type { ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { ProxyPoolRow } from '@/types/panel-proxy'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { geminiSeats } from '@/features/import/gemini-operations'
import { isProxyIdleExternal } from './proxy-batch-model'
import {
  geminiNotConfigured,
  geminiSeatRetryDelay,
  proxyMatchesAccount,
  proxyInGeminiFilter,
  proxyPageGeminiSeats,
  proxyTakesGemini,
} from './proxy-gemini-seats'
import { createProxyHover } from './proxy-hover'
import { ProxyList } from './proxy-list'
import { ProxyManagePanel } from './proxy-manage-panel'
import { ProxyOverview } from './proxy-overview'
import { regionGroups } from './proxy-region'
import { type ProxyFilter, proxyInFilter } from './proxy-sort'

vi.mock('./proxy-hover', async (importOriginal) => {
  const actual = await importOriginal<typeof import('./proxy-hover')>()
  return { ...actual, useProxyHovered: () => false, useProxyHoverId: () => '' }
})

vi.mock('@tanstack/react-router', () => ({
  Link: ({
    children,
    to,
    search,
  }: {
    children: ReactNode
    to: string
    search?: { tab?: string }
  }) => (
    <a href={`${to}${search?.tab ? `?tab=${search.tab}` : ''}`}>{children}</a>
  ),
}))

const rows: ProxyPoolRow[] = [
  {
    id: 'px-local',
    kind: 'local',
    scheme: 'local',
    host: 'local',
    status: 'ok',
    enabled: true,
    bound_vm_ids: ['vm-1'],
  },
  {
    id: 'px-a',
    label: 'Line-A',
    host: '198.51.100.11',
    port: 1080,
    status: 'ok',
    enabled: true,
    bound_vm_ids: ['vm-2', 'vm-3'],
    bound_codex_vm_ids: ['vm-3'],
    geo: { country_code: 'JP', city: 'Tokyo' },
  },
  {
    id: 'px-b',
    label: 'Line-B',
    host: '198.51.100.12',
    port: 1080,
    status: 'ok',
    enabled: true,
    bound_vm_ids: [],
  },
  {
    id: 'px-c',
    label: 'Line-C',
    host: '198.51.100.13',
    port: 1080,
    status: 'dead',
    enabled: false,
    bound_vm_ids: [],
  },
]

const seats = geminiSeats(1, [
  { id: 'gemini-one', name: 'Gemini One', proxy_id: 'px-a' },
])!

const noop = () => undefined

function render(
  gemini?: Parameters<typeof ProxyList>[0]['gemini'],
  list = rows
) {
  return renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <ProxyList
        all={list}
        rows={list}
        vms={[]}
        vmById={new Map()}
        ownerOf={new Map()}
        poolLimit={5}
        query=''
        onQuery={noop}
        filter='all'
        onFilter={noop}
        regionText=''
        onClearRegion={noop}
        sortKey='status'
        sortDir='asc'
        onSort={noop}
        onSortKey={noop}
        onSortDir={noop}
        hover={createProxyHover()}
        dragVm=''
        pending={{
          probe: '',
          anthropic: '',
          geo: '',
          copy: '',
          toggle: '',
          binding: false,
        }}
        actions={{
          onCopy: noop,
          onEdit: noop,
          onDelete: noop,
          onVmDragChange: noop,
        }}
        gemini={gemini}
      />
    </QueryClientProvider>
  )
}

describe('two independent allowances in one proxy list', () => {
  const unknown = {
    ...rows[2],
    seats: {
      claude_codex: { used: 0, limit: 5 },
      gemini: { used: null, limit: 5 },
    },
  }

  it('stops refreshing after a number arrives and skips missing hosts and legacy rows', () => {
    const known = {
      ...unknown,
      seats: { ...unknown.seats, gemini: { used: 0, limit: 5 } },
    }
    expect(geminiSeatRetryDelay([known, unknown], true, 0)).toBe(500)
    expect(geminiSeatRetryDelay([known], true, 1)).toBe(false)
    expect(geminiSeatRetryDelay([unknown], false, 0)).toBe(false)
    expect(geminiSeatRetryDelay(rows, true, 0)).toBe(false)
  })

  it('backs off on persistent null usage and then waits for manual refresh', () => {
    expect(
      [0, 1, 2, 3, 4].map((n) => geminiSeatRetryDelay([unknown], true, n))
    ).toEqual([500, 1000, 2000, 'manual', 'manual'])
  })

  it('ignores null Gemini usage only when absence is confirmed and never ignores an actual binding', () => {
    expect(isProxyIdleExternal(unknown, undefined)).toBe(true)
    expect(isProxyIdleExternal(unknown, null)).toBe(false)
    expect(isProxyIdleExternal(unknown, seats)).toBe(false)
    const occupied = {
      ...unknown,
      seats: { ...unknown.seats, gemini: { used: 1, limit: 5 } },
    }
    expect(isProxyIdleExternal(occupied, undefined)).toBe(false)
    expect(render(undefined, [unknown])).not.toContain('名额未知')
    expect(render(undefined, [unknown])).toContain('未安装')
    expect(render(null, [unknown])).toContain('名额未知')
  })

  it.each([undefined, null, seats])(
    'only reports unknown usage in overview and settings when Gemini may be installed (%j)',
    (gemini) => {
      const html = renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <ProxyOverview
            proxies={[unknown]}
            vms={[]}
            ownerOf={new Map()}
            gemini={gemini}
            poolLimit={5}
            slotsUsed={0}
            slotsCap={5}
            probeMin={10}
            filter='all'
            onFilter={noop}
            regions={[]}
            region={{ country: '', city: '' }}
            onRegion={noop}
            hover={createProxyHover()}
            visible={() => true}
            onLocate={noop}
            onVmDragChange={noop}
          />
          <ProxyManagePanel
            proxies={[unknown]}
            gemini={gemini}
            bindLimit={5}
            probeMin={10}
            dnsPrimary='auto'
            followProxyTimezone
            seatCells={() => null}
          />
        </QueryClientProvider>
      )
      expect(html.includes('Gemini 独立名额')).toBe(gemini !== undefined)
      expect(html.includes('部分代理名额未知')).toBe(gemini !== undefined)
    }
  )

  it('uses panel counts for hidden bindings, regional totals and filters', () => {
    const deny = { selectable: false, reason: '代理名额已满' }
    const proxy = {
      ...rows[2],
      seats: {
        claude_codex: { used: 4, limit: 4 },
        gemini: { used: null, limit: 4 },
      },
      eligibility: {
        claude: deny,
        codex: deny,
        gemini: { selectable: false, reason: '清单不可用' },
      },
    }
    expect(proxyInFilter(proxy, 'full', 5)).toBe(true)
    expect(proxyInGeminiFilter(proxy, 'open', seats)).toBe(false)
    expect(proxyInGeminiFilter(proxy, 'full', seats)).toBe(false)
    expect(regionGroups([proxy], 5, () => true)[0].free).toBe(0)
    const html = render(seats, [proxy])
    expect(html).toContain('Claude 和 Codex 共用 4 / 4')
    expect(html).toContain('名额未知')
    expect(html).toContain('清单不可用')
    expect(
      isProxyIdleExternal(
        { ...proxy, seats: { ...proxy.seats, gemini: { used: 0, limit: 4 } } },
        seats
      )
    ).toBe(false)
    const occupied = {
      ...proxy,
      address_family: 6 as const,
      seats: {
        claude_codex: { used: 0, limit: 4 },
        gemini: { used: 1, limit: 4 },
      },
    }
    expect(isProxyIdleExternal(occupied, seats)).toBe(false)
  })
  it('requires explicit installation state before treating Gemini as not configured', () => {
    expect(geminiNotConfigured()).toBe(false)
    const unavailable = { available: false }
    for (const host_installed of [undefined, null, true])
      expect(geminiNotConfigured({ ...unavailable, host_installed })).toBe(
        false
      )
    expect(
      geminiNotConfigured({
        ...unavailable,
        host_installed: false,
        host_syncing: true,
      })
    ).toBe(false)
    expect(geminiNotConfigured({ ...unavailable, host_installed: false })).toBe(
      true
    )
    const empty = {
      available: true,
      service: { installed: false },
      payload: { state: 'not_configured' },
    }
    expect(geminiNotConfigured(empty)).toBe(true)
    expect(
      geminiNotConfigured({ ...empty, service: { installed: true } })
    ).toBe(false)
    expect(geminiNotConfigured({ ...empty, job: { status: 'running' } })).toBe(
      false
    )
    expect(
      geminiNotConfigured({ ...empty, payload: { state: 'installed' } })
    ).toBe(false)
  })
  it('renders each proxy once, with both counts, status, region and linked environments', () => {
    const html = render(
      geminiSeats(5, [
        { id: 'gemini-one', name: 'Gemini One', proxy_id: 'px-a' },
      ])
    )
    expect(html.match(/role="table"/g)).toHaveLength(1)
    for (const row of rows)
      expect(html.split(`id="proxy-row-${row.id}"`)).toHaveLength(2)
    const mixed = html
      .split('id="proxy-row-px-a"')[1]
      .split('id="proxy-row-px-b"')[0]
    for (const text of [
      'Claude <b>1</b>',
      'Codex <b>1</b>',
      '2/5 · 余 3',
      'Gemini <b>1</b>',
      '1/5 · 余 4',
      'Gemini One',
      'href="/import?tab=gemini"',
      'JP',
    ])
      expect(mixed).toContain(text)
    for (const label of [
      '节点',
      '地区',
      '状态',
      '延迟',
      '绑定名额 · 分开计算',
      '已绑账号',
    ])
      expect(html).toContain(label)
    expect(html).toContain('已禁用')
    expect(render(null)).toContain('占用未知')
    expect(proxyTakesGemini(rows[0])).toBe(false)
    expect(proxyTakesGemini({ ...rows[1], address_family: 6 })).toBe(false)
  })
  it('searches environments without duplicating rows or losing the seat filter', () => {
    const matching = (query: string, filter: ProxyFilter) =>
      rows
        .filter(
          (p) =>
            proxyInGeminiFilter(p, filter, seats) &&
            proxyMatchesAccount(p, query, () => '', seats)
        )
        .map((p) => p.id)
    expect(matching('', 'open')).toEqual(['px-b'])
    expect(matching('', 'full')).toEqual(['px-a'])
    expect(matching('gemini one', 'all')).toEqual(['px-a'])
    expect(matching('gemini one', 'open')).toEqual([])
    expect(matching('line-b', 'all')).toEqual(['px-b'])
    expect(matching(rows[3].host!, 'all')).toEqual(['px-c'])
    expect(matching(rows[3].host!, 'open')).toEqual([])
    expect(matching(rows[1].host!, 'ok')).toEqual(['px-a'])
    expect(
      proxyInGeminiFilter(
        rows[1],
        'open',
        geminiSeats(2, [{ id: 'gemini-one', proxy_id: 'px-a' }])!
      )
    ).toBe(true)
  })
  it('needs an admin, a reported cap and an available Gemini inventory', () => {
    const inventory = {
      available: true,
      environments: [{ id: 'gemini-one', proxy_id: 'px-a' }],
    }
    expect(proxyPageGeminiSeats(true, 1, inventory)?.limit).toBe(1)
    expect(proxyPageGeminiSeats(false, 1, inventory)).toBeNull()
    expect(proxyPageGeminiSeats(true, undefined, inventory)).toBeNull()
    expect(
      proxyPageGeminiSeats(true, 1, { ...inventory, available: false })
    ).toBeNull()
    expect(proxyPageGeminiSeats(true, 1, undefined)).toBeNull()
  })
})
