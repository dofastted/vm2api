import type { ReactElement, ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { renderToReadableStream, renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { api } from '@/lib/api'
import { geminiSlot } from './gemini-slot'
import { VmQuotaActions } from './usage-windows'
import { VmActionsContext, type VmActions } from './vm-actions-context'
import { VmActionsProvider } from './vm-actions-provider'
import { VmBriefList } from './vm-brief-list'
import { groupSlots } from './vm-brief-model'
import { VmDrawerBody } from './vm-drawer'
import { VmTable } from './vm-list-table'
import { useTableColumns } from './vm-table-columns'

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

function Table({ vms, scope = 'all' }: { vms: Vm[]; scope?: string }) {
  return (
    <VmTable
      vms={vms}
      scope={scope}
      columns={useTableColumns(scope)}
      sort={[]}
      onSortChange={() => {}}
      onPageChange={() => {}}
      onOpen={() => {}}
    />
  )
}

const LAYOUTS = {
  list: () => <Table vms={SLOTS} />,
  google: () => <Table scope='gemini' vms={SLOTS} />,
} as const

describe('P1-1 viewers never see or fire Gemini quota writes', () => {
  for (const role of VIEWERS) {
    for (const [name, layout] of Object.entries({
      ...LAYOUTS,
      brief: () => (
        <VmBriefList
          groups={groupSlots(SLOTS, false)}
          showSlotCode
          openId={null}
          onOpen={() => {}}
        />
      ),
    })) {
      it(`${role} · ${name}: no quota / callout actions, no row menu, no switch`, () => {
        const html = page(role, layout())
        for (const label of [...QUOTA_BUTTONS, ...CALLOUT_BUTTONS]) {
          expect(html, label).not.toContain(`>${label}<`)
        }
        expect(html).not.toContain('更多操作')
        expect(html).not.toMatch(/打开 [^"]+ 详情页|查看 [^"]+ 详情/)
        expect(html).not.toContain('role="switch"')
        expect(mutatingCalls()).toEqual([])
      })
    }

    it(`${role} · expanded row detail: no quota actions, no /health, no full-detail link`, () => {
      const html = page(
        role,
        <VmDrawerBody vm={SLOTS[0]} now={Date.parse('2026-12-20T00:00:00Z')} />
      )
      for (const label of QUOTA_BUTTONS) {
        expect(html, label).not.toContain(`>${label}<`)
      }
      expect(html).not.toContain('打开完整管理')
      expect(html).not.toContain('请求健康')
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

  it('admin keeps the quota actions, scheduling and full-detail link', async () => {
    const list = page('admin', LAYOUTS.google())
    expect(list).toContain('更多操作')
    expect(list).toContain('role="switch"')
    const stream = await renderToReadableStream(
      <QueryClientProvider client={client('admin')}>
        <VmActionsProvider slots={SLOTS}>
          <VmDrawerBody
            vm={SLOTS[0]}
            now={Date.parse('2026-12-20T00:00:00Z')}
          />
        </VmActionsProvider>
      </QueryClientProvider>
    )
    await stream.allReady
    const detail = await new Response(stream).text()
    for (const label of QUOTA_BUTTONS) expect(detail).toContain(label)
    expect(detail).toContain('打开完整管理')
    expect(detail).toContain('请求健康')
  })
})

describe('account and quick-look triggers', () => {
  for (const [name, layout] of Object.entries(LAYOUTS)) {
    it.each([...VIEWERS, 'admin'])(
      `%s · ${name} keeps accessible quick looks`,
      (role) => {
        const html = page(role, layout())
        for (const vm of SLOTS)
          expect(html).toContain(`data-vm-open="${vm.id}"`)
        expect(mutatingCalls()).toEqual([])
      }
    )
  }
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
            <Table vms={vms} />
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

  it('collapsed rows do not subscribe to /me per slot', () => {
    const [one, thirty] = measure('user', (v) => <Table vms={v} />)
    expect(thirty).toBe(one)
  })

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
