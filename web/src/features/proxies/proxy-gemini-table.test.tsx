import type { ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { VmProxySnap } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { geminiSeats } from '@/features/import/gemini-operations'
import {
  proxyGeminiRows,
  proxyInGeminiFilter,
  proxyPageGeminiSeats,
  proxyTakesGemini,
} from './proxy-gemini-seats'
import { createProxyHover } from './proxy-hover'
import { ProxyList } from './proxy-list'
import type { ProxyFilter } from './proxy-sort'

vi.mock('./proxy-hover', async (importOriginal) => {
  const actual = await importOriginal<typeof import('./proxy-hover')>()
  return { ...actual, useProxyHovered: () => false }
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

const rows: VmProxySnap[] = [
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

function render(gemini?: Parameters<typeof ProxyList>[0]['gemini']) {
  return renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <ProxyList
        all={rows}
        rows={rows}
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

function geminiPart(html: string) {
  const at = html.indexOf('aria-label="Gemini 代理环境名额"')
  return at < 0 ? '' : html.slice(at)
}

function geminiTable(filter: ProxyFilter = 'all', query = '') {
  const all = rows.filter(proxyTakesGemini)
  return {
    seats,
    all,
    rows: proxyGeminiRows(rows, seats, {
      filter,
      query,
      inRegion: () => true,
      vmName: () => '',
    }),
  }
}

describe('Gemini table on the proxy page', () => {
  it('lists seats per row and the Gemini environment on it; local egress is left out', () => {
    const gemini = geminiPart(render(geminiTable()))
    expect(gemini).toContain('Gemini · 环境名额 1/3')
    expect(gemini).toContain('data-gemini-proxy="px-a"')
    expect(gemini).toContain('data-gemini-proxy="px-b"')
    expect(gemini).toContain('data-gemini-proxy="px-c"')
    expect(gemini).not.toContain('data-gemini-proxy="px-local"')
    expect(gemini).toContain('aria-valuetext="已绑 1 / 1"')
    expect(gemini).toContain('aria-valuetext="已绑 0 / 1"')
    expect(gemini).toContain('Gemini One')
    expect(gemini).toContain('href="/import?tab=gemini"')
    expect(gemini).toContain('空 1')
    expect(gemini).toContain('已禁用')
    // Same columns as the main table, where they apply.
    for (const label of [
      '节点',
      '地区',
      '状态',
      '延迟',
      '环境名额',
      '已绑 Gemini',
    ]) {
      expect(gemini).toContain(`>${label}<`)
    }
    expect(gemini).toContain('JP')
    // The main table above stays as it was.
    expect(render(geminiTable())).toContain('id="proxy-row-px-a"')
  })

  it('is not shown without Gemini seats', () => {
    expect(render()).not.toContain('Gemini 代理环境名额')
    expect(render(null)).not.toContain('Gemini 代理环境名额')
  })

  it('「有空位 / 已满」 use Gemini seats in the Gemini table', () => {
    const open = geminiTable('open').rows.map((p) => p.id)
    expect(open).toEqual(['px-b'])
    const full = geminiTable('full').rows.map((p) => p.id)
    expect(full).toEqual(['px-a'])
    const openHtml = geminiPart(render(geminiTable('open')))
    expect(openHtml).toContain('data-gemini-proxy="px-b"')
    expect(openHtml).not.toContain('data-gemini-proxy="px-a"')
    // Claude seats do not decide it: px-a has Claude room, px-b none of its Gemini seat used.
    expect(proxyInGeminiFilter(rows[1], 'open', seats)).toBe(false)
    expect(proxyInGeminiFilter(rows[2], 'open', seats)).toBe(true)
    // Health filters work as in the main table.
    expect(geminiTable('ok').rows.map((p) => p.id)).toEqual(['px-a', 'px-b'])
  })

  it('a search respects the active filter and finds full/disabled proxies by IP or environment name', () => {
    expect(geminiTable('all', 'line-b').rows.map((p) => p.id)).toEqual(['px-b'])
    // Under `all`, searching by IP or environment name finds full and disabled proxies too.
    expect(geminiTable('all', 'gemini one').rows.map((p) => p.id)).toEqual([
      'px-a',
    ])
    expect(geminiTable('all', '198.51.100.11').rows.map((p) => p.id)).toEqual([
      'px-a',
    ])
    expect(geminiTable('all', '198.51.100.13').rows.map((p) => p.id)).toEqual([
      'px-c',
    ])
    // Under `open`, full and disabled proxies stay filtered out.
    expect(geminiTable('open', 'gemini one').rows).toEqual([])
    expect(geminiTable('open', '198.51.100.13').rows).toEqual([])
    const roomy = geminiSeats(2, [
      { id: 'gemini-one', name: 'Gemini One', proxy_id: 'px-a' },
    ])!
    expect(
      proxyGeminiRows(rows, roomy, {
        filter: 'open',
        query: 'gemini one',
        inRegion: () => true,
        vmName: () => '',
      }).map((p) => p.id)
    ).toEqual(['px-a'])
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
