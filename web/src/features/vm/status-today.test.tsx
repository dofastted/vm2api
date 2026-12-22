import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { concInfo } from '@/lib/fable-status'
import { Tabs } from '@/components/ui/tabs'
import { VmOverviewTab } from './detail-overview-tab'
import { VmStatusBoard } from './detail-status-board'

vi.mock('./persona-editor', () => ({ VmPersonaEditor: () => null }))

const vm = {
  id: 'vm-01',
  today_cost: 1.25,
  today_requests: 4,
} as Vm

describe('status board today cost wording', () => {
  it.each(['anthropic', 'openai'] as const)(
    'renders the detail lifecycle in the %s overview',
    (platform) => {
      const html = renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <Tabs defaultValue='overview'>
            <VmOverviewTab
              vm={{
                ...vm,
                platform,
                lifetime_usage: { cost: 91.5, tokens: 890 },
              }}
              lifecycle={{
                lifecycle_id: 'detail',
                credential_key: 'credential',
                provider: platform,
                status: 'active',
                loaded_at: null,
                requests: 3,
                success_requests: 2,
                error_requests: 1,
                total_cost: 18.75,
                total_tokens: 600,
              }}
              acc={{}}
              proxy={{}}
              now={0}
              cost={{ today: 0, w: 0, tok: 0, total: 0, req: 0 }}
              split={null}
              conc={{
                max: 1,
                inf: 0,
                cooling: false,
                title: '',
              }}
              rpm={null}
              today={{ requests: 0, input: 0, output: 0 }}
            />
          </Tabs>
        </QueryClientProvider>
      )
      expect(html).toContain('全生命周期总消耗')
      expect(html).toContain('凭证全生命周期统计')
      expect(html).not.toContain('$91.50')
      expect(html.match(/3 req · 600 tok · 凭证累计/g)).toHaveLength(
        platform === 'openai' ? 2 : 1
      )
      if (platform === 'openai') {
        expect(html).toContain('>全生命周期</div>')
        expect(html).toContain('sm:grid-cols-4')
      }
    }
  )

  it('names Shanghai-calendar spend as Beijing time', () => {
    const html = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmStatusBoard
          vm={vm}
          acc={{ today_cost: 1.25 }}
          proxy={{}}
          now={0}
          cost={{ today: 0, w: 0, tok: 0, total: 0, req: 0 }}
          split={null}
          conc={{
            max: 1,
            inf: 0,
            cooling: false,
            title: '',
          }}
          rpm={null}
          today={{ requests: 4, input: 0, output: 0 }}
        />
      </QueryClientProvider>
    )

    expect(html).toContain('今日 · 北京时间')
    expect(html).toContain('$1.25')
    expect(html).not.toContain('>今日<')
    expect(html).not.toContain('Go telemetry')
    expect(html).not.toContain('cc-node')
  })

  it('renders daily new-session usage, timezone, and reset hint on Claude slots', () => {
    const html = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmStatusBoard
          vm={{
            ...vm,
            daily_sessions: {
              enabled: true,
              active: true,
              used: 50,
              pending: 1,
              limit: 50,
              remaining: 0,
              blocked: true,
              day_key: '2026-12-01',
              timezone: 'Asia/Shanghai',
              reset_at: '2026-12-01T16:00:00.000Z',
              reset_at_ms: Date.parse('2026-12-01T16:00:00.000Z'),
              tier_key: 'max_5x',
              source: 'tier',
            },
          }}
          acc={{ today_cost: 1.25 }}
          proxy={{}}
          now={Date.parse('2026-12-01T12:00:00.000Z')}
          cost={{ today: 0, w: 0, tok: 0, total: 0, req: 0 }}
          split={null}
          conc={{
            max: 1,
            inf: 0,
            cooling: false,
            title: '',
          }}
          rpm={null}
          today={{ requests: 4, input: 0, output: 0 }}
        />
      </QueryClientProvider>
    )

    expect(html).toContain('今日新会话')
    expect(html).toContain('50 / 50')
    expect(html).toContain('在途 1')
    expect(html).toContain('Asia/Shanghai')
    expect(html).toContain('重置')
  })
})

it('shows Fable usage and the shared account limit without a Fable cap', () => {
  const slot: Vm = {
    ...vm,
    platform: 'anthropic',
    utilization_7d_oi: 0.25,
    inflight: 7,
    max_concurrency: 12,
    fable_inflight: 6,
    fable_max: 4,
  }
  const html = renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <VmStatusBoard
        vm={slot}
        acc={{}}
        proxy={{}}
        now={0}
        cost={{ today: 0, w: 0, tok: 0, total: 0, req: 0 }}
        split={null}
        conc={concInfo(slot)}
        rpm={null}
        today={{ requests: 0, input: 0, output: 0 }}
      />
    </QueryClientProvider>
  )

  expect(html).toContain('Fable 已用')
  expect(html).not.toContain('并发 6/4')
  expect(html).toContain('同时请求数')
  expect(html).toContain('7/12')
})
