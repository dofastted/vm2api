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
      expect(html).toContain('当前凭证 · 使用中')
      expect(html).toContain('3 请求 (66.7%)')
      expect(html).toContain('累计消耗 $18.75')
      expect(html).toContain('$91.50')
      expect(html).toContain('890 tok · 账号总计')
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
  const board = (vm: Vm) =>
    renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmStatusBoard
          vm={vm}
          acc={{}}
          proxy={{}}
          now={0}
          cost={{ today: 0, w: 0, tok: 0, total: 0, req: 0 }}
          split={null}
          conc={concInfo(vm)}
          rpm={null}
          today={{ requests: 0, input: 0, output: 0 }}
        />
      </QueryClientProvider>
    )
  const html = board(slot)

  expect(html).toContain('Fable 已用')
  expect(html).not.toContain('并发 6/4')
  expect(html).toContain('同时请求数')
  expect(html).toContain('7/12')

  const lowered = board({ ...slot, effective_max_concurrency: 10 })
  expect(lowered).toContain('7/10')
  expect(lowered).toContain('设置为 12，运行中的内核现在最多 10')
})

it('降智账号在现状和调度状态里写受限原因，不说「可以接推理」', () => {
  const board = (slot: Vm) =>
    renderToStaticMarkup(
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
    ).replace(/<[^>]+>/g, '')
  const codex: Vm = {
    id: 'vm-cx',
    platform: 'openai',
    has_token: true,
    schedulable: true,
    proxy_id: 'px-1',
    availability_state: 'available',
    availability: { key: 'ok', usable: true, text: '可用' },
  }
  const restricted = board({
    ...codex,
    health_mode: 'enforce',
    health_verdict: {
      credential: { kind: 'valid' },
      capacity: [],
      path: { kind: 'ok' },
      schedulability: { kind: 'eligible' },
      findings: [],
    },
    openai_degradation: {
      status: 'normal',
      consecutive_degraded: 0,
      restricted: true,
    },
  })
  expect(restricted).not.toContain('这槽现在可以接推理')
  expect(restricted).toContain('受限 · 模型降级')
  const degraded = board({
    ...codex,
    openai_degradation: { status: 'degraded', consecutive_degraded: 1 },
  })
  expect(degraded).toContain('受限 · 降级，仍在接单')
  expect(board(codex)).toContain('这槽现在可以接推理')
})
