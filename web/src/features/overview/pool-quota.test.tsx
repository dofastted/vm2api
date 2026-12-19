import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import { PoolQuota } from './pool-quota'

describe('overview pool quota', () => {
  it('adds the credential lifetime cost to each bar without changing quota readings', () => {
    const html = renderToStaticMarkup(
      <PoolQuota
        vms={[
          {
            id: 'paid',
            has_token: true,
            utilization_5h: 0.42,
            lifetime_usage: { cost: 33.5, tokens: 33 },
          },
          { id: 'zero', has_token: true, utilization_5h: 0, total_cost: 0 },
        ]}
      />
    )
    expect(html).toContain('role="group"')
    expect(html).toContain('aria-label="paid · 已用 42% · 全周期总消耗 $33.50"')
    expect(html).toContain('aria-label="paid · 未探测 · 全周期总消耗 $33.50"')
    expect(html).toContain('aria-label="zero · 已用 0%"')
    expect(html).not.toContain('title=')
    expect(html).toContain('scaleY(')
    expect(html).toContain('motion-reduce:transition-none')
    expect(html).not.toContain('transition-[height]')
  })

  it('uses Fable empty wording only for Fable and credential wording for 5h/7d', () => {
    const html = renderToStaticMarkup(<PoolQuota vms={[]} />)
    expect(html.match(/无 Fable 窗口数据/g)).toHaveLength(1)
    expect(html.match(/暂无有效凭证/g)).toHaveLength(2)
    expect(html.match(/mt-2 h-9/g)).toHaveLength(3)
  })
})
