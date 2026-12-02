import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { VmStatsDialog } from './vm-stats-dialog'

const state = { isLoading: false, isError: false, data: undefined as unknown }
vi.mock('./queries', () => ({
  vmQueryOptions: () => ({ queryKey: ['vm'], queryFn: async () => state.data }),
  vmStatsDetailQueryOptions: () => ({
    queryKey: ['vm-stats'],
    queryFn: async () => state.data,
  }),
}))
vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return { ...actual, useQuery: () => state }
})
vi.mock('@/components/ui/dialog', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/components/ui/dialog')>()
  const Pass = ({ children }: { children?: React.ReactNode }) => <>{children}</>
  return { ...actual, DialogContent: Pass }
})

function renderDialog() {
  return renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <VmStatsDialog
        vm={{ id: 'vm-a', name: 'VM A' } as never}
        onOpenChange={() => {}}
      />
    </QueryClientProvider>
  )
}

describe('VM stats error wording', () => {
  it('renders a failed first load separately from an empty result', () => {
    state.isLoading = false
    state.isError = true
    state.data = undefined
    const failed = renderDialog()
    expect(failed).toContain('VM 统计加载失败')
    expect(failed).not.toContain('暂无统计数据')

    state.isError = false
    state.data = { billing: { usage_stats: null } }
    const empty = renderDialog()
    expect(empty).toContain('暂无统计数据')
    expect(empty).not.toContain('VM 统计加载失败')
  })

  it('renders credential full-lifecycle panel with aggregate and history when present', () => {
    state.isLoading = false
    state.isError = false
    state.data = {
      billing: { usage_stats: null },
      credential_lifecycle: {
        lifecycle_id: 'lc-cur',
        credential_key: 'anthropic:u1',
        provider: 'anthropic',
        slot_code: 'vm-a-01',
        email: 'user@example.com',
        status: 'active',
        loaded_at: '2026-11-20T08:00:00Z',
        active_ms: 86_400_000,
        requests: 100,
        success_requests: 98,
        error_requests: 2,
        status_429_count: 2,
        total_tokens: 500_000,
        total_cost: 12.34,
      },
      credential_aggregate: {
        credential_key: 'anthropic:u1',
        lifecycles_count: 2,
        requests: 250,
        success_requests: 245,
        error_requests: 5,
        total_tokens: 1_200_000,
        total_cost: 30.0,
      },
      credential_history: [
        {
          lifecycle_id: 'lc-prev',
          credential_key: 'anthropic:u0',
          provider: 'anthropic',
          email: 'old@example.com',
          status: 'swapped',
          loaded_at: '2026-11-01T00:00:00Z',
          ended_at: '2026-11-19T23:59:00Z',
          end_reason: 'account_swapped',
          active_ms: 172_800_000,
          requests: 150,
          success_requests: 147,
          error_requests: 3,
          total_tokens: 700_000,
          total_cost: 17.66,
        },
        {
          lifecycle_id: 'lc-rev',
          credential_key: 'anthropic:u-rev',
          provider: 'anthropic',
          email: 'revoked@example.com',
          status: 'revoked',
          loaded_at: '2026-10-01T00:00:00Z',
          ended_at: '2026-10-10T00:00:00Z',
          end_reason: 'oauth_revoked',
          active_ms: 86_400_000,
          requests: 20,
          success_requests: 18,
          error_requests: 2,
          total_tokens: 50_000,
          total_cost: 1.25,
        },
      ],
    }
    const html = renderDialog()
    expect(html).toContain('当前凭证全生命周期')
    expect(html).toContain('vm-a-01')
    expect(html).toContain('429 限流 2')
    expect(html).toContain('同凭证跨槽位合计（共 2 段生命周期）')
    expect(html).toContain('历史凭证统计（2）')
    expect(html).toContain('old@example.com')
    expect(html).toContain('换号替换')
    expect(html).toContain('OAuth 吊销')
  })
})
