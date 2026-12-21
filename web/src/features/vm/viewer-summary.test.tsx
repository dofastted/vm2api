import type { ReactNode } from 'react'
import type { ViewerUsage, Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { VmOverview } from './vm-overview'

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
  {
    id: 'g-1',
    has_token: true,
    today_cost: 999,
    lifetime_usage: { cost: 999, tokens: 1 },
  },
]

const text = (html: string) => html.replace(/<[^>]*>/g, ' ')

describe('viewer summary labels and sources', () => {
  it('7-day Key cost and Key success/error, no lifetime label', () => {
    const html = text(
      renderToStaticMarkup(
        <VmOverview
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

  it('unknown Key usage shows unknown, not zero success', () => {
    const html = text(
      renderToStaticMarkup(
        <VmOverview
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

  // Round 2 P2-4：`viewer_usage=null`（未上报）与真实的 0 必须分开显示。
  const ZERO: ViewerUsage = {
    keys: 1,
    today_cost: 0,
    today_requests: 0,
    today_tokens: 0,
    week_cost: 0,
    week_requests: 0,
    week_success: 0,
    week_errors: 0,
  }
  const pulse = (u: ViewerUsage | null) =>
    text(
      renderToStaticMarkup(
        <VmOverview
          vms={SLOTS}
          filter='all'
          onFilter={() => {}}
          viewerUsage={u}
        />
      )
    )
  it('null usage reads as unreported, never $0 / 0 req', () => {
    const html = pulse(null)
    expect(html).toContain('我的 Key 今日消耗')
    expect(html).toContain('网关未上报用量')
    expect(html).not.toContain('$0')
    expect(html).not.toContain('0 req')
    expect(html).not.toContain('0 tok')
    expect(html).not.toContain('$999')
  })

  it('a genuine zero shows $0 and 0 req · 0 tok', () => {
    const html = pulse(ZERO)
    expect(html).toContain('近 7 天消耗 $0')
    expect(html).toContain('0 req · 0 tok')
    expect(html).not.toContain('网关未上报用量')
    expect(html).not.toContain('近 7 天消耗 —')
  })

  it('operators see slot costs and 24-hour requests', () => {
    const html = text(
      renderToStaticMarkup(
        <VmOverview vms={SLOTS} filter='all' onFilter={() => {}} />
      )
    )
    expect(html).toContain('今日费用')
    expect(html).toContain('$999')
    expect(html).toContain('近 24 小时请求')
    expect(html).not.toContain('我的 Key')
  })
})
