import { type ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { useCreateExit } from './create-exit-field'
import { VmDetailBody, VmDetailPage } from './detail-page'
import { VmListEmptyState, VmListPage } from './list-page'
import {
  officialCcBootstrapQueryOptions,
  vmSeedQueryOptions,
  vmSeedUploadLogQueryOptions,
} from './queries'
import { VmActionsProvider } from './vm-actions-provider'

const recordedQueries = vi.hoisted(
  () =>
    [] as Array<{
      queryKey?: readonly unknown[]
      refetchInterval?: unknown
      enabled?: boolean
    }>
)

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: ((opts: {
      queryKey?: readonly unknown[]
      refetchInterval?: unknown
    }) => {
      recordedQueries.push(opts)
      return actual.useQuery(opts as never)
    }) as typeof actual.useQuery,
  }
})

vi.mock('@/lib/api', () => ({ api: vi.fn(), isApiError: () => false }))
vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: ReactNode }) => <a>{children}</a>,
  useNavigate: () => vi.fn(),
  useParams: () => ({ id: 'vm-01' }),
}))
vi.mock('@/features/vm/create-vm-dialog', () => ({
  CreateVmDialog: () => null,
}))
vi.mock('@/features/vm/use-pool-seat-stream', () => ({
  usePoolSeatStream: () => undefined,
}))
vi.mock('@/features/vm/use-vm-test-chat', () => ({
  useVmTestChat: () => ({}),
}))
vi.mock('@/components/ui/select', () => ({
  Select: ({ children }: { children?: ReactNode }) => <>{children}</>,
  SelectTrigger: ({ children }: { children?: ReactNode }) => (
    <button type='button'>{children}</button>
  ),
  SelectValue: () => null,
  SelectContent: ({ children }: { children?: ReactNode }) => (
    <div>{children}</div>
  ),
  SelectItem: ({ children }: { children?: ReactNode }) => (
    <div role='option'>{children}</div>
  ),
}))

describe('VM today sort wording and query convergence', () => {
  beforeEach(() => {
    recordedQueries.length = 0
  })

  it('names the Shanghai-calendar sort as Beijing time and does not poll /usage for admin', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client.setQueryData(['panel', 'vms'], {
      items: [
        {
          id: 'vm-01',
          today_tokens: 1500,
          today_input_tokens: 100,
          today_cache_read_tokens: 900,
          today_cache_creation_tokens: 200,
        },
      ],
    })

    const html = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmListPage />
      </QueryClientProvider>
    )

    expect(html).toContain('今日花费 · 北京时间')
    expect(html).not.toContain('>今日花费<')
    expect(html).toContain('全周期总消耗')
    expect(html).not.toContain('7 天窗口费用')
    expect(html).not.toContain('7D 费用')
    expect(client.getQueryCache().find({ queryKey: ['panel', 'usage'] })).toBe(
      undefined
    )
  })

  it('uses non-polling vms list instead of dashboard polling on VmDetailPage for admin', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client.setQueryData(['panel', 'vms'], {
      items: [{ id: 'vm-01', name: 'slot-01' }],
    })
    client.setQueryData(['panel', 'vm', 'vm-01'], {
      vm: { id: 'vm-01', name: 'slot-01' },
    })

    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmDetailPage />
      </QueryClientProvider>
    )

    expect(
      client.getQueryCache().find({ queryKey: ['panel', 'dashboard'] })
    ).toBe(undefined)
    const vmsQuery = client.getQueryCache().find({ queryKey: ['panel', 'vms'] })
    expect(vmsQuery).toBeDefined()
    expect(vmsQuery?.observers[0]?.options.refetchInterval).toBeUndefined()
  })

  it('polls VmDetailBody seed tab queries at 4s instead of 2s', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client.setQueryData(['panel', 'vms'], {
      items: [{ id: 'vm-01', name: 'slot-01' }],
    })
    client.setQueryData(['panel', 'vm', 'vm-01'], {
      vm: { id: 'vm-01', name: 'slot-01' },
    })

    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmDetailBody id='vm-01' tab='seed' onTabChange={() => {}} />
      </QueryClientProvider>
    )

    const findQuery = (key: readonly unknown[]) =>
      recordedQueries.find(
        (q) => JSON.stringify(q.queryKey) === JSON.stringify(key)
      )

    expect(findQuery(['panel', 'vm', 'vm-01'])?.refetchInterval).toBe(4_000)
    expect(
      findQuery(vmSeedQueryOptions('vm-01').queryKey)?.refetchInterval
    ).toBe(4_000)
    expect(
      findQuery(vmSeedUploadLogQueryOptions('vm-01').queryKey)?.refetchInterval
    ).toBe(false)

    recordedQueries.length = 0
    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmDetailBody id='vm-01' tab='overview' onTabChange={() => {}} />
      </QueryClientProvider>
    )
    expect(findQuery(['panel', 'vm', 'vm-01'])?.refetchInterval).toBe(false)
    expect(
      findQuery(vmSeedQueryOptions('vm-01').queryKey)?.refetchInterval
    ).toBe(false)
  })

  it('unifies official-cc-bootstrap queryKey under panel/vm/:id/official-cc', () => {
    expect(officialCcBootstrapQueryOptions('vm-01').queryKey).toEqual([
      'panel',
      'vm',
      'vm-01',
      'official-cc',
    ])
  })

  // #4052 (@dumplin233): the desktop tab follows the server's capability, so a
  // Docker-backed GPT slot can host a companion. A GPT slot on host runtime —
  // and an older server that sends no `desktop_supported` at all — must keep
  // the tab hidden rather than offering an entry that 409s `no_container`.
  it('shows the desktop tab for a GPT slot only when the server reports support', () => {
    const renderTabs = (detail: Record<string, unknown>) => {
      const client = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      })
      client.setQueryData(['panel', 'me'], { role: 'admin' })
      client.setQueryData(['panel', 'vms'], {
        items: [{ id: 'vm-01', name: 'slot-01' }],
      })
      client.setQueryData(['panel', 'vm', 'vm-01'], detail)
      return renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <VmDetailBody id='vm-01' tab='overview' onTabChange={() => {}} />
        </QueryClientProvider>
      )
    }
    const gpt = { id: 'vm-01', name: 'slot-01', platform: 'openai' }

    // Docker-backed GPT slot, server says supported -> tab is offered.
    expect(renderTabs({ vm: gpt, desktop_supported: true })).toContain('桌面')
    // Host-runtime GPT slot, server says unsupported -> no tab.
    expect(renderTabs({ vm: gpt, desktop_supported: false })).not.toContain(
      '桌面'
    )
    // Older server omits the field -> fall back to the pre-#4052 rule.
    expect(renderTabs({ vm: gpt })).not.toContain('桌面')
    expect(
      renderTabs({
        vm: { id: 'vm-01', name: 'slot-01', platform: 'anthropic' },
      })
    ).toContain('桌面')
  })

  it('gates hidden account and desktop tab queries by active tab while keeping unified desktop queryKey', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client.setQueryData(['panel', 'vms'], {
      items: [{ id: 'vm-01', name: 'slot-01', platform: 'anthropic' }],
    })
    client.setQueryData(['panel', 'vm', 'vm-01'], {
      vm: {
        id: 'vm-01',
        name: 'slot-01',
        platform: 'anthropic',
        credential_mode: 'oauth',
        has_token: true,
        has_refresh: true,
      },
    })

    const findQuery = (key: readonly unknown[]) =>
      recordedQueries.find(
        (q) => JSON.stringify(q.queryKey) === JSON.stringify(key)
      )

    recordedQueries.length = 0
    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmDetailBody id='vm-01' tab='overview' onTabChange={() => {}} />
      </QueryClientProvider>
    )
    expect(findQuery(['panel', 'vm', 'vm-01', 'official-cc'])?.enabled).toBe(
      false
    )
    expect(findQuery(['panel', 'model-policy', 'anthropic'])?.enabled).toBe(
      false
    )
    expect(findQuery(['panel', 'vm', 'vm-01', 'desktop'])?.enabled).toBe(false)

    recordedQueries.length = 0
    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmDetailBody id='vm-01' tab='account' onTabChange={() => {}} />
      </QueryClientProvider>
    )
    expect(findQuery(['panel', 'vm', 'vm-01', 'official-cc'])?.enabled).toBe(
      true
    )
    expect(findQuery(['panel', 'model-policy', 'anthropic'])?.enabled).toBe(
      true
    )
    expect(findQuery(['panel', 'vm', 'vm-01', 'desktop'])?.enabled).toBe(false)

    recordedQueries.length = 0
    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmDetailBody id='vm-01' tab='desktop' onTabChange={() => {}} />
      </QueryClientProvider>
    )
    expect(findQuery(['panel', 'vm', 'vm-01', 'desktop'])?.enabled).toBe(true)
    expect(findQuery(['panel', 'vm', 'vm-01', 'official-cc'])?.enabled).toBe(
      false
    )
  })

  it('gates /api/panel/proxies in useCreateExit to admin users only', () => {
    function Probe() {
      const exit = useCreateExit('')
      return <span>{exit.visible ? 'admin' : 'auto'}</span>
    }

    const renderWithRole = (role: string) => {
      recordedQueries.length = 0
      const client = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      })
      client.setQueryData(['panel', 'me'], { role })
      const html = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <Probe />
        </QueryClientProvider>
      )
      return {
        html,
        proxiesQuery: recordedQueries.find(
          (q) =>
            JSON.stringify(q.queryKey) === JSON.stringify(['panel', 'proxies'])
        ),
      }
    }

    const userRes = renderWithRole('user')
    expect(userRes.html).toContain('auto')
    expect(userRes.proxiesQuery?.enabled).toBe(false)

    const adminRes = renderWithRole('admin')
    expect(adminRes.html).toContain('admin')
    expect(adminRes.proxiesQuery?.enabled).toBe(true)
  })

  it('skips duplicate vms query subscription in VmActionsProvider when slots are provided', () => {
    const renderProvider = (withSlots: boolean) => {
      recordedQueries.length = 0
      const client = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      })
      client.setQueryData(['panel', 'me'], { role: 'admin' })
      renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <VmActionsProvider slots={withSlots ? [{ id: 'vm-01' }] : undefined}>
            <span>ok</span>
          </VmActionsProvider>
        </QueryClientProvider>
      )
      return recordedQueries.find(
        (q) => JSON.stringify(q.queryKey) === JSON.stringify(['panel', 'vms'])
      )
    }

    expect(renderProvider(true)?.enabled).toBe(false)
    expect(renderProvider(false)?.enabled).toBe(true)
  })

  it('distinguishes empty VM list from empty filter results with clear-filter action', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client.setQueryData(['panel', 'vms'], { items: [] })

    const noDataPage = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmListPage />
      </QueryClientProvider>
    )
    expect(noDataPage).toContain('暂无槽位，创建一个开始使用。')
    expect(noDataPage).toContain('>创建<')
    expect(noDataPage).not.toContain('清除筛选')

    const filteredEmpty = renderToStaticMarkup(
      <VmListEmptyState
        hasSlots
        canCreate
        onClearFilters={() => {}}
        onCreate={() => {}}
      />
    )
    expect(filteredEmpty).toContain('没有符合当前筛选的槽位。')
    expect(filteredEmpty).toContain('>清除筛选<')
    expect(filteredEmpty).not.toContain('>创建<')
  })
})
