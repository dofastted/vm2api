import type { ComponentProps } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { BuyPanel, buildBill, defaultSku } from './crag-buy-panel'
import { defaultCopy, type CommerceRules, type DraftPlan } from './crag-catalog'
import { normalizeLayout } from './crag-layout'

const plan = (sku: string, extra: Partial<DraftPlan> = {}): DraftPlan => ({
  sku,
  term: '1m',
  amount_minor: 1000,
  slot_limit: 1,
  name: `套餐${sku}`,
  ...extra,
})
const rules: CommerceRules = {
  unit_amount_minor: 1000,
  max_amount_minor: 999900,
  max_slots: 10,
  max_months: 12,
  access_pass: {
    enabled: true,
    amount_minor: 9900,
    bonus_slots: 2,
    bonus_days: 7,
  },
}

function render(props: Partial<ComponentProps<typeof BuyPanel>> = {}) {
  const plans = props.plans ?? [plan('a'), plan('b')]
  return renderToStaticMarkup(
    <BuyPanel
      copy={(key) => defaultCopy(key, 'crag-v2')}
      plans={plans}
      rules={rules}
      layout={normalizeLayout({})}
      sku='a'
      onSelect={vi.fn()}
      pass='none'
      custom={{ slots: '1', months: '1' }}
      bill={buildBill({
        sku: 'a',
        plans,
        rules,
        slots: 1,
        months: 1,
        includePass: false,
      })}
      pay={{ methods: ['wxpay'], method: 'wxpay', disabled: false }}
      detailOpen={false}
      onToggle={vi.fn()}
      {...props}
    />
  )
}

describe('选购面板', () => {
  it('按目录顺序排，推荐角标只加在指定套餐上', () => {
    const html = render({
      plans: [plan('b'), plan('a')],
      layout: normalizeLayout({ featured_sku: 'a', featured_label: '最划算' }),
    })
    expect(html.indexOf('data-sku="b"')).toBeLessThan(
      html.indexOf('data-sku="a"')
    )
    expect(html.match(/data-featured="true"/g)).toHaveLength(1)
    expect(html).toContain('最划算')
    expect(
      render({ layout: normalizeLayout({ featured_sku: 'missing' }) })
    ).not.toContain('data-featured')
  })

  it('售完的套餐看得到但选不了', () => {
    const html = render({ plans: [plan('a', { remaining: 0 }), plan('b')] })
    expect(html).toContain('首批已售完')
    expect(html).toMatch(/<input[^>]*disabled=""[^>]*value="a"/)
    expect(html).not.toMatch(/<input[^>]*disabled=""[^>]*value="b"/)
  })

  it('一次性使用权只在本机需要时出现，续费只在允许时出现', () => {
    expect(render({ pass: 'needed' })).toContain('只开使用权')
    for (const pass of ['none', 'owned', 'checking', 'error'] as const)
      expect(render({ pass })).not.toContain('只开使用权')
    expect(render()).not.toContain('>续费</button>')
    expect(render({ allowRenewal: true })).toContain('>续费</button>')
  })

  it('原来选的方式被关闭后回到套餐列表', () => {
    const html = render({
      sku: 'custom',
      rules: { ...rules, custom_enabled: false },
    })
    expect(html).toContain('需要几个槽位')
    expect(html).toContain('data-sku="a"')
    expect(html).not.toContain('槽位数')
    expect(render({ sku: 'renewal' })).not.toContain('续费本机当前套餐')
  })
})

describe('默认选中', () => {
  it('推荐优先，其次第一个有货的，都没有时用自定义', () => {
    const plans = [
      plan('off', { enabled: false }),
      plan('sold', { remaining: 0 }),
      plan('a'),
      plan('b'),
    ]
    expect(defaultSku(plans, true, 'b')).toBe('b')
    expect(defaultSku(plans, true, 'sold')).toBe('a')
    expect(defaultSku(plans, true, null)).toBe('a')
    expect(defaultSku(plans.slice(0, 2), true, null)).toBe('custom')
    expect(defaultSku(plans.slice(0, 2), false, null)).toBe('sold')
    expect(defaultSku([], false, null)).toBeUndefined()
  })
})

describe('账单', () => {
  const base = {
    sku: 'custom',
    plans: [],
    rules,
    slots: 3,
    months: 2,
    includePass: true,
  }

  it('没有报价时按目录价估算，逐项相加等于合计', () => {
    const bill = buildBill(base)
    expect(bill.lines.map(({ amount }) => amount)).toEqual([6000, 9900])
    expect(bill.total).toBe(15900)
  })

  it('有报价后每一行都以服务端为准，加减后等于应付', () => {
    const bill = buildBill({
      ...base,
      quote: {
        subtotal_minor: 15000,
        discount_minor: 1000,
        amount_minor: 14000,
        access_pass_amount_minor: 9000,
      },
    })
    expect(bill.lines.map(({ amount }) => amount)).toEqual([6000, 9000])
    expect(
      bill.lines.reduce((sum, line) => sum + line.amount, 0) - bill.discount
    ).toBe(bill.total)
  })

  it('没定价或已下架的套餐不给合计', () => {
    for (const extra of [
      { amount_minor: null },
      { amount_minor: 0 },
      { enabled: false },
    ])
      expect(
        buildBill({
          ...base,
          sku: 'a',
          plans: [plan('a', extra)],
          includePass: true,
        }).total
      ).toBeUndefined()
  })
})
