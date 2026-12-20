import type { ReactElement, ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { api } from '@/lib/api'
import { geminiSlot } from './gemini-slot'
import { VmQuotaActions } from './usage-windows'
import { VmActionsContext, type VmActions } from './vm-actions-context'
import { VmActionsProvider } from './vm-actions-provider'
import { VmHeatmapMatrix } from './vm-heatmap-matrix'
import { VmTable } from './vm-list-table'
import { VmRack } from './vm-rack'
import { VmRowDetail } from './vm-row-detail'

// 记录所有 useQuery 的选项与 `['panel','me']` 的订阅次数（真实 react-query 照常执行）。
const seen = vi.hoisted(() => ({
  queries: [] as Array<{ queryKey?: readonly unknown[]; enabled?: unknown }>,
  meSubscriptions: 0,
}))
vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: ((opts: {
      queryKey?: readonly unknown[]
      enabled?: unknown
      subscribed?: boolean
    }) => {
      seen.queries.push(opts)
      if (
        opts.queryKey?.[0] === 'panel' &&
        opts.queryKey?.[1] === 'me' &&
        opts.subscribed !== false
      ) {
        seen.meSubscriptions += 1
      }
      return actual.useQuery(opts as never)
    }) as typeof actual.useQuery,
  }
})
vi.mock('@/lib/api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/api')>()),
  api: vi.fn(() => new Promise(() => {})),
}))
vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: ReactNode }) => <a>{children}</a>,
  useNavigate: () => vi.fn(),
}))
vi.mock('@/hooks/use-mobile', () => ({ useIsMobile: () => false }))

afterEach(() => {
  vi.mocked(api).mockClear()
  seen.queries.length = 0
  seen.meSubscriptions = 0
})

const VIEWERS = ['gemini_viewer', 'pool_viewer'] as const
const QUOTA_BUTTONS = ['探测额度', '刷新数据', '拉取模型']
const CALLOUT_BUTTONS = [
  '重新授权',
  '去拉取模型',
  '管理环境',
  '去授权',
  '配置密钥',
  '刷新并探测',
]

function gem(
  id: string,
  over: Partial<Parameters<typeof geminiSlot>[0]> = {}
): Vm {
  return geminiSlot({
    id,
    name: `Gem ${id}`,
    proxy_id: 'px-1',
    proxy_ready: true,
    auth_state: 'authorized',
    auth_method: 'oauth',
    runtime_ready: true,
    billing_ready: true,
    kernel_version: '0.6.1',
    models_discovered: true,
    models: ['gemini-4-flash'],
    created_at: '2026-12-02T00:00:00Z',
    updated_at: '2026-12-02T00:00:00Z',
    account: null,
    ...over,
  })
}

/** 一个已授权、一个需重新授权（失效卡片会出「重新授权」）、一个待授权。 */
const SLOTS: Vm[] = [
  gem('g-1'),
  gem('g-2', { auth_state: 'reauth_required' }),
  gem('g-3', { auth_state: 'unverified' }),
]

function client(role: string) {
  const c = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  c.setQueryData(['panel', 'me'], {
    user: 'cust',
    role,
    views: ['vm', 'logs'],
  })
  return c
}

function page(role: string, body: ReactElement) {
  return renderToStaticMarkup(
    <QueryClientProvider client={client(role)}>
      <VmActionsProvider slots={SLOTS}>{body}</VmActionsProvider>
    </QueryClientProvider>
  )
}

/**
 * 渲染期间发出的非 GET 请求。配合「按钮根本不渲染」的断言：没有入口可点，
 * 渲染本身也没有写请求。
 */
function mutatingCalls() {
  return vi
    .mocked(api)
    .mock.calls.filter(([, init]) => {
      const method = (init as RequestInit | undefined)?.method
      return method != null && method !== 'GET'
    })
    .map(([url]) => String(url))
}

const LAYOUTS = {
  'rack s': () => <VmRack vms={SLOTS} filter='all' size='s' />,
  'rack m': () => <VmRack vms={SLOTS} filter='all' size='m' />,
  'rack l': () => <VmRack vms={SLOTS} filter='all' size='l' />,
  list: () => <VmTable vms={SLOTS} />,
  heatmap: () => <VmHeatmapMatrix vms={SLOTS} />,
} as const

describe('P1-1 viewers never see or fire Gemini quota writes', () => {
  for (const role of VIEWERS) {
    for (const [name, layout] of Object.entries(LAYOUTS)) {
      it(`${role} · ${name}: no quota / callout actions, no row menu, no switch`, () => {
        const html = page(role, layout())
        for (const label of [...QUOTA_BUTTONS, ...CALLOUT_BUTTONS]) {
          expect(html, label).not.toContain(`>${label}<`)
        }
        expect(html).not.toContain('更多操作')
        expect(html).not.toContain('role="switch"')
        expect(mutatingCalls()).toEqual([])
      })
    }

    it(`${role} · list / heatmap expanded row detail: no quota actions, no /health, no full-detail link`, () => {
      for (const theme of ['default', 'ops'] as const) {
        const html = page(
          role,
          <VmRowDetail
            id='d'
            vm={SLOTS[0]}
            now={Date.parse('2026-12-20T00:00:00Z')}
            theme={theme}
            onOpenDetail={() => {}}
          />
        )
        for (const label of QUOTA_BUTTONS) {
          expect(html, label).not.toContain(`>${label}<`)
        }
        expect(html).not.toContain('打开完整详情')
        expect(html).not.toContain('请求健康')
      }
      // P2-4：viewer 不允许读 `/health`，不能挂这个查询。
      expect(
        seen.queries.filter((q) => q.queryKey?.includes('health'))
      ).toEqual([])
      expect(vi.mocked(api).mock.calls.map(([u]) => String(u))).not.toEqual(
        expect.arrayContaining([expect.stringContaining('/health')])
      )
      expect(mutatingCalls()).toEqual([])
    })
  }

  it('admin keeps the quota actions, callouts and full-detail link (control)', () => {
    const rack = page('admin', LAYOUTS['rack l']())
    for (const label of [
      '探测额度',
      '刷新数据',
      '拉取模型',
      '重新授权',
      '去授权',
    ]) {
      expect(rack, label).toContain(`>${label}<`)
    }
    expect(rack).toContain('更多操作')
    expect(rack).toContain('role="switch"')
    const detail = page(
      'admin',
      <VmRowDetail
        id='d'
        vm={SLOTS[0]}
        now={Date.parse('2026-12-20T00:00:00Z')}
        onOpenDetail={() => {}}
      />
    )
    expect(detail).toContain('打开完整详情')
    expect(detail).toContain('请求健康')
  })
})

// Round 2 P2-3：只读客户没有详情页，列表 / 矩阵的「打开…详情页」、机架整卡的
// 「查看…详情」都不渲染，Shift+Enter 提示也不出现；行 / 卡片的展开明细照常可用。
describe('Round 2 P2-3 viewers get no detail-page triggers', () => {
  const DETAIL_LABELS = (id: string) => [
    `打开 ${id} 详情页`,
    `查看 ${id} 详情`,
    `打开 Gem ${id} 详情页`,
  ]
  const EXPANDABLE = new Set(['list', 'heatmap'])
  for (const role of VIEWERS) {
    for (const [name, layout] of Object.entries(LAYOUTS)) {
      it(`${role} · ${name}: no detail button or overlay, expansion kept`, () => {
        const html = page(role, layout())
        for (const vm of SLOTS) {
          for (const label of DETAIL_LABELS(vm.id)) {
            expect(html, label).not.toContain(label)
          }
        }
        expect(html).not.toContain('打开详情页')
        expect(html).not.toContain('详情页，')
        if (EXPANDABLE.has(name)) {
          // 行 / 卡片主按钮仍是展开开关。
          expect(html).toContain('aria-expanded="false"')
        }
        expect(mutatingCalls()).toEqual([])
      })
    }
  }

  it.each(Object.keys(LAYOUTS))(
    'admin keeps the detail trigger on %s (control)',
    (name) => {
      const html = page('admin', LAYOUTS[name as keyof typeof LAYOUTS]())
      const hits = SLOTS.filter((vm) =>
        DETAIL_LABELS(vm.id).some((label) => html.includes(label))
      )
      expect(hits.length, name).toBe(SLOTS.length)
    }
  )
})

describe('P2-1 fail closed without an explicit writable context', () => {
  const ctx = (over: Partial<VmActions>) =>
    ({ ...over }) as unknown as VmActions

  it('renders no quota actions outside a provider, or with readOnly missing / true', () => {
    const render = (value: VmActions | null) =>
      renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <VmActionsContext.Provider value={value}>
            <VmQuotaActions vm={SLOTS[0]} now={0} />
          </VmActionsContext.Provider>
        </QueryClientProvider>
      )
    expect(render(null)).toBe('')
    expect(render(ctx({}))).toBe('')
    expect(render(ctx({ readOnly: true }))).toBe('')
    expect(render(ctx({ readOnly: false }))).toContain('刷新数据')
  })

  it.each([undefined, '', 'guest'])(
    'treats /me role %j as read-only on the list page',
    (role) => {
      const c = new QueryClient()
      c.setQueryData(['panel', 'me'], { user: 'x', role, views: ['vm'] })
      const vms: Vm[] = [{ id: 'vm-01', has_token: true, schedulable: true }]
      const html = renderToStaticMarkup(
        <QueryClientProvider client={c}>
          <VmActionsProvider slots={vms}>
            <VmTable vms={vms} />
          </VmActionsProvider>
        </QueryClientProvider>
      )
      expect(html).not.toContain('更多操作')
      expect(html).not.toContain('role="switch"')
    }
  )
})

describe('P2-3 schedulable switch does not subscribe to /me per row', () => {
  const rows = (n: number): Vm[] =>
    Array.from({ length: n }, (_, i) => ({
      id: `vm-${i}`,
      has_token: true,
      schedulable: true,
    }))
  const measure = (role: string, layout: (v: Vm[]) => ReactElement) => {
    const counts = [1, 30].map((n) => {
      seen.meSubscriptions = 0
      const c = new QueryClient()
      c.setQueryData(['panel', 'me'], { user: 'x', role, views: ['vm'] })
      const vms = rows(n)
      renderToStaticMarkup(
        <QueryClientProvider client={c}>
          <VmActionsProvider slots={vms}>{layout(vms)}</VmActionsProvider>
        </QueryClientProvider>
      )
      return seen.meSubscriptions
    })
    return counts
  }

  // 基线（未加只读判断前）：列表每行 2 个 `/me` 订阅（ProxyChip 内既有），
  // 中卡每行 5 个（ProxyChip ×2、VmRentedMark、额度按钮 ×2），矩阵与行数无关。
  // 调度开关从 VmActionsContext 取只读标志后，每行订阅数不能再增加。
  it.each([
    ['list', (v: Vm[]) => <VmTable vms={v} />, 2],
    ['rack m', (v: Vm[]) => <VmRack vms={v} filter='all' size='m' />, 5],
    ['heatmap', (v: Vm[]) => <VmHeatmapMatrix vms={v} />, 0],
  ] as const)(
    '%s: /me subscriptions per extra row stay at the baseline',
    (_name, layout, perRow) => {
      const [one, thirty] = measure('user', layout)
      expect(thirty - one).toBe(29 * perRow)
    }
  )

  it('switches render without any /me subscription of their own', async () => {
    const { SchedulableSwitch } = await import('./schedulable-switch')
    seen.meSubscriptions = 0
    const html = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <SchedulableSwitch vmId='vm-1' schedulable readOnly={false} />
        <SchedulableSwitch vmId='vm-2' schedulable readOnly={false} />
      </QueryClientProvider>
    )
    expect(html).toContain('role="switch"')
    expect(seen.meSubscriptions).toBe(0)
  })
})
