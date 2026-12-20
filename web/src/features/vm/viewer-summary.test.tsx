import type { ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { ViewerUsage, Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { FleetPulse } from './fleet-pulse'
import { VmOpsSummaryStrip } from './vm-list-table'

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: ReactNode }) => <a>{children}</a>,
}))

// P2-6：viewer_usage 是客户绑定 Key 的「北京时间今日」与「滚动 7 天」口径，
// 不能标成「全周期总消耗」，7 天成败也取 Key 的 week_success / week_errors。
const USAGE: ViewerUsage = {
  keys: 1,
  today_cost: 1.5,
  today_requests: 3,
  today_tokens: 1200,
  week_cost: 123.45,
  week_requests: 13,
  week_success: 11,
  week_errors: 2,
}
// 槽位本身没有成败字段、全周期花费 999：viewer 视图不能拿它冒充。
const SLOTS: Vm[] = [
  { id: 'g-1', has_token: true, lifetime_usage: { cost: 999, tokens: 1 } },
]

const text = (html: string) => html.replace(/<[^>]*>/g, ' ')

describe('viewer summary labels and sources', () => {
  it('standard theme: 7-day Key cost and Key success/error, no lifetime label', () => {
    const html = text(
      renderToStaticMarkup(
        <FleetPulse
          vms={SLOTS}
          filter='all'
          onFilter={() => {}}
          viewerUsage={USAGE}
        />
      )
    )
    expect(html).toContain('我的 Key 今日消耗')
    expect(html).toContain('近 7 天消耗 $123.45')
    expect(html).not.toContain('全周期总消耗')
    expect(html).not.toContain('$999')
    expect(html).toContain('我的 Key 近 7 天成败')
    expect(html).toContain('11 成 · 2 败')
    expect(html).toContain('84.6%')
    expect(html).not.toContain('网关未上报成败')
  })

  it('standard theme: unknown Key usage shows unknown, not zero success', () => {
    const html = text(
      renderToStaticMarkup(
        <FleetPulse
          vms={SLOTS}
          filter='all'
          onFilter={() => {}}
          viewerUsage={null}
        />
      )
    )
    expect(html).toContain('近 7 天消耗 —')
    expect(html).toContain('网关未上报成败')
    expect(html).not.toContain('全周期总消耗')
  })

  it('heatmap (ops) summary: labels week_cost as the Key 7-day cost', () => {
    const html = text(
      renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <VmOpsSummaryStrip vms={SLOTS} viewerUsage={USAGE} />
        </QueryClientProvider>
      )
    )
    expect(html).toContain('我的 Key 近 7 天消耗')
    expect(html).toContain('$123.45')
    expect(html).not.toContain('全周期总消耗')
  })

  it('operators keep the lifetime labels (control)', () => {
    const pulse = text(
      renderToStaticMarkup(
        <FleetPulse vms={SLOTS} filter='all' onFilter={() => {}} />
      )
    )
    expect(pulse).toContain('全周期总消耗 $999')
    expect(pulse).toContain('7 天窗口成败')
    const strip = text(
      renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <VmOpsSummaryStrip vms={SLOTS} />
        </QueryClientProvider>
      )
    )
    expect(strip).toContain('全周期总消耗')
  })
})
