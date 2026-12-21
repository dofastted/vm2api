import { type ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { concInfo, vmCost } from '@/lib/fable-status'
import { Tabs } from '@/components/ui/tabs'
import { VmOverviewTab } from './detail-overview-tab'
import { VmStatsDialog } from './vm-stats-dialog'

vi.mock('@/lib/api', () => ({
  api: vi.fn(async () => ({
    billing: {
      usage_stats: { days: 30, history: [], models: [], endpoints: [] },
    },
  })),
}))
vi.mock('@/components/ui/dialog', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/components/ui/dialog')>()),
  DialogContent: ({ children }: { children: ReactNode }) => <>{children}</>,
}))

const vm = {
  id: 'vm-01',
  window_7d_requests: 8,
  window_7d_success: 7,
  window_7d_errors: 1,
} as Vm

describe('VM stats window wording', () => {
  it('shows only the weekly quota in Codex stats and overview without a 5h reading', () => {
    const weekly: Vm = {
      ...vm,
      platform: 'openai',
      plan_type: 'prolite',
      has_token: true,
      utilization_7d: 0.42,
      window_7d_cost: 12.34,
      window_7d_tokens: 789,
    }
    const client = new QueryClient()
    client.setQueryData(['panel', 'vm', weekly.id], { vm: weekly, billing: {} })
    const html = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmStatsDialog vm={weekly} onOpenChange={() => undefined} />
        <Tabs defaultValue='overview'>
          <VmOverviewTab
            vm={weekly}
            acc={{}}
            proxy={{}}
            now={0}
            cost={vmCost(weekly)}
            split={null}
            conc={concInfo(weekly, undefined, 0)}
            rpm={null}
            today={{ requests: 0, input: 0, output: 0 }}
          />
        </Tabs>
      </QueryClientProvider>
    )
    const text = html.replace(/<[^>]+>/g, ' ')
    expect(text).not.toMatch(/5h|5 小时/i)
    expect(text).toMatch(/上个窗口.*7D\s+暂无记录/)
    expect(text).toMatch(/当前窗口.*7D\s+42%/)
    expect(text.match(/官方价 · 7 天、今日和全生命周期/g)).toHaveLength(2)
    expect(text).toMatch(/7d 窗口\s+\$12\.34\s+789 tok/)
  })

  it('names quota outcomes separately from the Shanghai usage trend', async () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    await client.prefetchQuery({
      queryKey: ['panel', 'vm', vm.id],
      queryFn: async () => ({
        billing: {
          usage_stats: { days: 30, history: [], models: [], endpoints: [] },
        },
      }),
    })
    const html = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmStatsDialog vm={vm} onOpenChange={() => undefined} />
      </QueryClientProvider>
    )

    expect(html).toContain('7 天额度窗口请求')
    expect(html).toContain('按上海自然日')
    expect(html).not.toContain('7D 请求')
  })
})
