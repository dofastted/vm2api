import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { Dashboard } from '@/types/panel-overview'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { ClusterPage } from './index'

const recordedQueries = vi.hoisted(
  () =>
    [] as Array<{ queryKey?: readonly unknown[]; refetchInterval?: unknown }>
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

vi.mock('@/lib/api', () => ({ api: vi.fn() }))
vi.mock('@/features/vm/create-vm-dialog', () => ({
  CreateVmDialog: () => null,
}))
vi.mock('@/features/cluster/join-dialog', () => ({ JoinVpsDialog: () => null }))
vi.mock('@/features/cluster/ssh-panel', () => ({ SshPanel: () => null }))
vi.mock('@/features/cluster/migrate-slot-dialog', () => ({
  MigrateSlotDialog: () => null,
}))

const dashboard = {
  billing: {
    today: { total_cost: 1.2 },
    total: { total_cost: 9.5 },
  },
  vms: [],
} as unknown as Dashboard

describe('cluster spend wording', () => {
  it('names today as Beijing time and the total as retained logs', () => {
    recordedQueries.length = 0
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['panel', 'dashboard'], dashboard)
    client.setQueryData(['panel', 'me'], { role: 'user' })
    client.setQueryData(['panel', 'cluster', 'nodes'], [])
    client.setQueryData(['panel', 'cluster', 'local'], null)
    client.setQueryData(['panel', 'vm-pools'], { pools: [] })

    const html = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <ClusterPage />
      </QueryClientProvider>
    )

    expect(html).toContain('今日花费 · 北京时间')
    expect(html).toContain('保留日志合计')
    expect(html).toContain('break-words')
    expect(html).not.toContain('累计 $')

    const dashOpts = recordedQueries.find(
      (q) =>
        q.queryKey?.[0] === 'panel' &&
        q.queryKey?.[1] === 'dashboard' &&
        q.queryKey.length === 2
    )
    expect(dashOpts).toBeDefined()
    expect(dashOpts?.refetchInterval).toBeUndefined()
    const nodesOpts = recordedQueries.find(
      (q) =>
        q.queryKey?.[0] === 'panel' &&
        q.queryKey?.[1] === 'cluster' &&
        q.queryKey?.[2] === 'nodes'
    )
    expect(nodesOpts?.refetchInterval).toBeTypeOf('function')
    const intervalFn = nodesOpts!.refetchInterval as (query: {
      state: { status: string; data?: unknown }
    }) => number | false
    expect(intervalFn({ state: { status: 'success', data: [] } })).toBe(20_000)
    expect(
      intervalFn({
        state: { status: 'success', data: [{ link: { state: 'connecting' } }] },
      })
    ).toBe(5000)
  })
})
