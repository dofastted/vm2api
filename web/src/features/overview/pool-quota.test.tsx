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
    expect(html).toContain('title="paid · 已用 42% · 全周期总消耗 $33.50"')
    expect(html).toContain('title="paid · 未探测 · 全周期总消耗 $33.50"')
    expect(html).toContain('title="zero · 已用 0%"')
  })
})
