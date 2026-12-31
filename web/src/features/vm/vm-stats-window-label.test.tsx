import { type ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { Vm, VmDetailPayload } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { concInfo, vmCost } from '@/lib/fable-status'
import { Tabs } from '@/components/ui/tabs'
import {
  FAIL_CLOSED_CAPABILITIES,
  PanelCapabilitiesContext,
} from '@/features/auth/capabilities'
import { VmAccountTab } from './detail-account-tab'
import { VmCycleComparisonCompact } from './detail-cycle-comparison'
import { VmOverviewTab } from './detail-overview-tab'
import { VmStatsDialog } from './vm-stats-dialog'

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: ReactNode }) => <a>{children}</a>,
}))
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
            conc={concInfo(weekly)}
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
    expect(text).toContain('实扣 · 7 天、今日和全生命周期')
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

  it('renders single-credential 5H/7D cycle comparison and respects revealNode=false in detail overview', () => {
    const now = Date.parse('2026-12-30T10:00:00Z')
    const slot: Vm = {
      id: 'vm-cc-01',
      slot_code: 'c-01',
      name: 'jp-max-01',
      email: 'alice@example.com',
      platform: 'anthropic',
      has_token: true,
      has_refresh: true,
      subscription_type: 'max',
      subscription_expires_at: '2027-01-05',
      node_id: 'node-secret-id',
      node_name: 'tokyo-secret-node',
      active_hours: { start: '08:00', end: '22:00', timezone: 'Asia/Tokyo' },
      utilization_5h: 0.4,
      utilization_7d: 0.5,
      reset_5h: '2026-12-30T13:00:00Z',
      reset_7d: '2027-01-03T10:00:00Z',
    }
    const billing: VmDetailPayload['billing'] = {
      window_5h_projection: {
        source: 'current',
        total_usd: 25,
        remaining_usd: 15,
      },
      window_7d_projection: {
        source: 'previous',
        total_usd: 200,
        remaining_usd: 120,
      },
      prev_window_5h: {
        start: '2026-12-30T03:00:00Z',
        end: '2026-12-30T08:00:00Z',
        used_ratio: 0.8,
        requests: 22,
        input_tokens: 1000,
        output_tokens: 500,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        tokens: 1500,
        total_cost: 20,
        unpriced: 0,
        coverage_complete: true,
        estimated_total_usd: 25,
        source: 'persisted',
      },
      prev_window_7d: {
        start: '2026-12-20T10:00:00Z',
        end: '2026-12-27T10:00:00Z',
        used_ratio: 0.6,
        requests: 150,
        input_tokens: 10000,
        output_tokens: 5000,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        tokens: 15000,
        total_cost: 120,
        unpriced: 0,
        coverage_complete: true,
        estimated_total_usd: 200,
        source: 'persisted',
      },
    }
    const html = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <PanelCapabilitiesContext.Provider value={FAIL_CLOSED_CAPABILITIES}>
          <Tabs defaultValue='overview'>
            <VmOverviewTab
              vm={slot}
              acc={{}}
              proxy={{ host: '203.0.113.5', port: 1080 }}
              now={now}
              cost={vmCost(slot)}
              split={null}
              conc={concInfo(slot)}
              rpm={null}
              today={{ requests: 5, input: 100, output: 50 }}
              billing={billing}
            />
          </Tabs>
          <VmCycleComparisonCompact vm={slot} billing={billing} now={now} />
        </PanelCapabilitiesContext.Provider>
      </QueryClientProvider>
    )
    expect(html).toContain('单凭证周期统计对比')
    expect(html).toContain('仅保留统计结果 · 独立于日志清理')
    expect(html).toContain('5 小时周期对比')
    expect(html).toContain('7 天周期对比')
    expect(html).toContain('下次重置周期')
    expect(html).toContain('$15.00')
    expect(html).toContain('$120.00')
    expect(html).toContain('上班')
    expect(html).toContain('08:00')
    expect(html).toContain('22:00')
    expect(html).toContain('Asia/Tokyo')
    expect(html).toContain('单凭证周期对比')
    expect(html).not.toContain('tokyo-secret-node')
    expect(html).not.toContain('node-secret-id')
    // Claude overview also renders 计费窗口 4-card breakdown (parity with Codex).
    expect(html).toContain('计费窗口')
    expect(html).toContain('实扣 · 5 小时、7 天、今日和全生命周期')
  })

  it('renders collapsible archived cycle summary strip and real backend account metadata cleanly', () => {
    const now = Date.parse('2026-12-30T10:00:00Z')
    const slot: Vm = {
      id: 'vm-cc-meta',
      slot_code: 'c-08',
      email: 'ops@example.com',
      platform: 'anthropic',
      has_token: true,
      has_refresh: true,
      credential_mode: 'oauth',
      oauth_registration: 'console',
      refreshed_at: '2026-12-30T09:00:00Z',
      refresh_error: 'invalid_grant',
      note: '高优主力账号',
      supplier: {
        supplier_id: 'sup-1',
        supplier_name: '自营渠道',
        supplier_tier: 'T1',
      },
      owner_user_id: 'u-admin-1',
      verified_subscription: {
        subscription_type: 'team',
        rate_limit_tier: 'default_claude_max_20x',
        seat_tier: 'premium',
        organization_role: 'primary_owner',
      },
      warmup: {
        phase: 'warming',
        started_at: '2026-12-30T08:00:00Z',
        accumulated_minutes: 45,
        target_rpm: 10,
        last_fatal_at: null,
      },
      schedule_rank: 2,
      schedule_rank_reason: 'eligible',
      model_cooldowns: [
        {
          model_scope: 'group:fable',
          reason: 'rate_limited_429',
          cooldown_until_ms: now + 600_000,
          cooldown_left_ms: 600_000,
        },
      ],
      utilization_5h: 0.35,
      utilization_7d: 0.4,
      reset_5h: '2026-12-30T13:00:00Z',
      reset_7d: '2027-01-03T10:00:00Z',
    }
    const billing: VmDetailPayload['billing'] = {
      cycle_comparison: {
        credential_key: 'anthropic:acct-meta',
        storage: 'summary_only',
        window_5h: {
          current: {
            start: '2026-12-30T08:00:00Z',
            end: '2026-12-30T13:00:00Z',
            used_ratio: 0.35,
            requests: 10,
            input_tokens: 1000,
            output_tokens: 500,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            tokens: 1500,
            total_cost: 7.0,
            unpriced: 0,
          },
          previous: null,
          projection: null,
          delta: null,
        },
        window_7d: {
          current: {
            start: '2026-12-27T10:00:00Z',
            end: '2027-01-03T10:00:00Z',
            used_ratio: 0.4,
            requests: 40,
            input_tokens: 5000,
            output_tokens: 2000,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            tokens: 7000,
            total_cost: 80.0,
            unpriced: 0,
          },
          previous: null,
          projection: null,
          delta: null,
        },
        recent_cycles_5h: [
          {
            start: '2026-12-30T03:00:00Z',
            end: '2026-12-30T08:00:00Z',
            used_ratio: 0.8,
            requests: 20,
            tokens: 4000,
            total_cost: 16.0,
            unpriced: 0,
            estimated_total_usd: 20.0,
            coverage_complete: true,
          },
          {
            start: '2026-12-29T22:00:00Z',
            end: '2026-12-30T03:00:00Z',
            used_ratio: 0.6,
            requests: 15,
            tokens: 3000,
            total_cost: 12.0,
            unpriced: 0,
            estimated_total_usd: 20.0,
            coverage_complete: true,
          },
        ],
        recent_cycles_7d: [],
      },
    }

    const html = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <Tabs defaultValue='overview'>
          <VmOverviewTab
            vm={slot}
            acc={{}}
            proxy={{}}
            now={now}
            cost={vmCost(slot)}
            split={null}
            conc={concInfo(slot)}
            rpm={null}
            today={{ requests: 2, input: 100, output: 50 }}
            billing={billing}
          />
        </Tabs>
        <Tabs defaultValue='account'>
          <VmAccountTab
            id={slot.id}
            vm={slot}
            acc={{}}
            credType='oauth'
            officialCc={false}
            tierKey='team'
            todayReadCache={0}
            todayWriteCache={0}
            todayHit={null}
            today={{ requests: 2, input: 100, output: 50 }}
            canRefresh={false}
            refreshBlocked=''
            busy={() => false}
            onNeedProxy={() => undefined}
            onAction={() => undefined}
            onCredentialCommitted={() => undefined}
          />
        </Tabs>
      </QueryClientProvider>
    )
    expect(html).toContain('历史周期统计摘要')
    expect(html).toContain('5H 2 期')
    expect(html).toContain('default_claude_max_20x')
    expect(html).toContain('primary_owner')
    expect(html).toContain('Console')
    expect(html).toContain('invalid_grant')
    expect(html).toContain('自营渠道')
    expect(html).toContain('高优主力账号')
    expect(html).toContain('#2')
    expect(html).toContain('模型冷却')
    expect(html).toContain('预热')

    // Respect plan_hidden: verified_subscription details MUST stay hidden.
    const hiddenHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <Tabs defaultValue='account'>
          <VmAccountTab
            id={slot.id}
            vm={{ ...slot, plan_hidden: true }}
            acc={{}}
            credType='oauth'
            officialCc={false}
            tierKey='none'
            todayReadCache={0}
            todayWriteCache={0}
            todayHit={null}
            today={{ requests: 0, input: 0, output: 0 }}
            canRefresh={false}
            refreshBlocked=''
            busy={() => false}
            onNeedProxy={() => undefined}
            onAction={() => undefined}
            onCredentialCommitted={() => undefined}
          />
        </Tabs>
      </QueryClientProvider>
    )
    expect(hiddenHtml).not.toContain('default_claude_max_20x')
    expect(hiddenHtml).not.toContain('primary_owner')

    // Unbound / API Key Claude slots MUST NOT show `注册方式: OAuth`.
    const unboundHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <Tabs defaultValue='account'>
          <VmAccountTab
            id={slot.id}
            vm={{ ...slot, has_token: false, oauth_registration: 'oauth' }}
            acc={{}}
            credType='none'
            officialCc={false}
            tierKey='none'
            todayReadCache={0}
            todayWriteCache={0}
            todayHit={null}
            today={{ requests: 0, input: 0, output: 0 }}
            canRefresh={false}
            refreshBlocked=''
            busy={() => false}
            onNeedProxy={() => undefined}
            onAction={() => undefined}
            onCredentialCommitted={() => undefined}
          />
        </Tabs>
      </QueryClientProvider>
    )
    expect(unboundHtml).not.toContain('注册方式')
  })
})
