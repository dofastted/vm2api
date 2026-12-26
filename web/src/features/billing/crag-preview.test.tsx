import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { copyDefaults, copyLabels } from './crag-catalog'
import { PreviewCanvas, dropBefore, keyBefore, revealFor } from './crag-preview'
import {
  ancestorOrigin,
  parentSupports,
  type DraftMessage,
  type PreviewDraft,
  parseDraftMessage,
  validOrigin,
} from './crag-preview-protocol'

const plan = {
  sku: 'draft-1',
  term: '1m',
  amount_minor: 100,
  slot_limit: 1,
}
const message = {
  type: 'crag-preview:draft',
  draft: { plans: [plan] },
  theme: 'light',
  edit: true,
  seq: 1,
  selected: 'draft-1',
}

describe('CRAG draft boundary', () => {
  it('accepts unfinished prices and slots without presenting a free plan', () => {
    expect(
      parseDraftMessage({
        ...message,
        draft: { plans: [{ ...plan, amount_minor: null, slot_limit: null }] },
      })
    ).not.toBeNull()
    const html = renderToStaticMarkup(
      <PreviewCanvas
        draft={{ plans: [{ ...plan, amount_minor: 0, slot_limit: 0 }] }}
        selected={null}
        onPick={vi.fn()}
      />
    )
    expect(html).toContain('未定价')
    expect(html).toContain('槽位待填写')
    expect(html).not.toContain('¥0')
  })

  it('shows the Telegram group on the preview canvas', () => {
    const html = renderToStaticMarkup(
      <PreviewCanvas
        draft={{ plans: [plan] }}
        selected={null}
        onPick={vi.fn()}
      />
    )
    expect(html).toContain('href="https://t.me/vm2api"')
    expect(html).toContain('TG 群')
  })

  it('rejects invalid theme, edit and duplicate draft ids', () => {
    expect(parseDraftMessage({ ...message, theme: 'system' })).toBeNull()
    expect(parseDraftMessage({ ...message, edit: 'true' })).toBeNull()
    expect(
      parseDraftMessage({ ...message, draft: { plans: [plan, plan] } })
    ).toBeNull()
  })

  it.each([
    null,
    [],
    'draft',
    {},
    { ...message, draft: null },
    { ...message, draft: { plans: {} } },
    { ...message, seq: -1 },
    { ...message, seq: 0.5 },
    { ...message, selected: {} },
    { ...message, theme: undefined },
    { ...message, edit: undefined },
  ])('rejects malformed envelopes: %j', (invalid) => {
    expect(parseDraftMessage(invalid)).toBeNull()
  })

  it.each([
    { sku: '' },
    { sku: 'custom' },
    { term: 'forever' },
    { name: 'a'.repeat(121) },
    { description: 'a'.repeat(501) },
    { amount_minor: -1 },
    { amount_minor: Number.MAX_SAFE_INTEGER + 1 },
    { amount_minor: '100' },
    { slot_limit: -1 },
    { slot_limit: {} },
    { remaining: -1 },
    { stock: 0.5 },
    { renewable: 'false' },
    { enabled: 0 },
    { months: 0 },
  ])('rejects invalid plan values: %j', (invalid) => {
    expect(
      parseDraftMessage({
        ...message,
        draft: { plans: [{ ...plan, ...invalid }] },
      })
    ).toBeNull()
  })

  it('bounds the catalogue and validates copy without permitting unknown keys', () => {
    const plans = Array.from({ length: 128 }, (_, index) => ({
      ...plan,
      sku: `draft-${index}`,
    }))
    expect(parseDraftMessage({ ...message, draft: { plans } })).not.toBeNull()
    expect(
      parseDraftMessage({
        ...message,
        draft: { plans: [...plans, { ...plan, sku: 'overflow' }] },
      })
    ).toBeNull()
    for (const presentation of [
      { title: {} },
      { title: 'a'.repeat(121) },
      { description: 'a'.repeat(501) },
      { unknown: 'copy' },
    ]) {
      expect(
        parseDraftMessage({ ...message, draft: { plans: [], presentation } })
      ).toBeNull()
    }
    expect(
      parseDraftMessage({
        ...message,
        seq: undefined,
        draft: { plans: [], presentation: copyDefaults, commerce: null },
      })
    ).not.toBeNull()
  })

  it('accepts presentation.layout instead of discarding the whole draft', () => {
    for (const layout of [
      {},
      null,
      { plan_columns: 3, orders_position: 'side' },
      { card_density: 'compact', show_monthly_price: false },
      { featured_sku: 'quarter', featured_label: '最超值' },
      // 取值非法与未知键都交 normalizeLayout 兜底，不该让草稿整条失效。
      { plan_columns: 9 },
      { orders_position: 'float' },
      { hero_video: 'x' },
    ]) {
      const parsed = parseDraftMessage({
        ...message,
        draft: { plans: [], presentation: { title: '订阅', layout } },
      })
      expect(parsed).not.toBeNull()
      expect(parsed?.draft.presentation?.layout).toEqual(layout)
    }
  })

  it('still rejects a layout that is not an object', () => {
    for (const layout of ['side', 3, true, []]) {
      expect(
        parseDraftMessage({
          ...message,
          draft: { plans: [], presentation: { layout } },
        })
      ).toBeNull()
    }
  })

  it('validates commerce without fabricating limits', () => {
    const commerce = {
      unit_amount_minor: 125,
      max_amount_minor: 999900,
      min_slots: 7,
      max_slots: 250,
      min_months: 3,
      max_months: 60,
    }
    expect(
      parseDraftMessage({ ...message, draft: { plans: [], commerce } })?.draft
        .commerce
    ).toEqual(commerce)
    for (const invalid of [
      {},
      { ...commerce, min_slots: 251 },
      { ...commerce, min_months: 61 },
      { ...commerce, unit_amount_minor: 0 },
      { ...commerce, custom_enabled: 'true' },
    ]) {
      expect(
        parseDraftMessage({
          ...message,
          draft: { plans: [], commerce: invalid },
        })
      ).toBeNull()
    }
    const html = renderToStaticMarkup(
      <PreviewCanvas
        draft={{ plans: [], commerce }}
        selected='custom'
        onPick={vi.fn()}
      />
    )
    expect(html).toContain('7–250')
    expect(html).toContain('3–60')
    expect(html).toContain('7 个槽位 · 3 个月')
  })

  it('uses the first legal ancestor, with referrer fallback only when needed', () => {
    const location = {
      ancestorOrigins: [
        'null',
        'https://admin.example',
        'https://outer.example',
      ],
    } as unknown as Location
    expect(ancestorOrigin(location, 'https://other.example/page')).toBe(
      'https://admin.example'
    )
    expect(
      ancestorOrigin({} as Location, 'https://fallback.example/page')
    ).toBe('https://fallback.example')
    expect(ancestorOrigin({} as Location, '')).toBeUndefined()
    for (const origin of ['null', '*', 'file://', 'https://admin.example/path'])
      expect(validOrigin(origin)).toBe(false)
    expect(validOrigin('http://localhost:8080')).toBe(true)
  })
})

describe('父页能力声明', () => {
  it('旧编辑器不带 caps 时草稿照常可用，只是没有扩展能力', () => {
    const parsed = parseDraftMessage(message)
    expect(parsed).not.toBeNull()
    for (const cap of ['layout-1', 'reorder-1', 'product-1'] as const)
      expect(parentSupports(parsed!, cap)).toBe(false)
  })

  it('只认父页明确声明的能力，未知能力忽略', () => {
    const parsed = parseDraftMessage({
      ...message,
      caps: ['reorder-1', 'future-9'],
    })
    expect(parentSupports(parsed!, 'reorder-1')).toBe(true)
    expect(parentSupports(parsed!, 'layout-1')).toBe(false)
  })

  it.each([
    'reorder-1',
    [1],
    ['a'.repeat(65)],
    Array.from({ length: 33 }, () => 'x'),
  ])('拒绝形状不对的 caps：%j', (caps) => {
    expect(parseDraftMessage({ ...message, caps })).toBeNull()
  })
})

describe('套餐排序', () => {
  const order = ['a', 'b', 'c']

  it('方向键挪一位，Home/End 到头尾，到边不动', () => {
    expect(keyBefore(order, 'a', 'ArrowRight')).toBe('c')
    expect(keyBefore(order, 'b', 'ArrowDown')).toBeNull()
    expect(keyBefore(order, 'c', 'ArrowLeft')).toBe('b')
    expect(keyBefore(order, 'c', 'Home')).toBe('a')
    expect(keyBefore(order, 'a', 'End')).toBeNull()
    for (const [sku, key] of [
      ['a', 'ArrowUp'],
      ['a', 'Home'],
      ['c', 'ArrowRight'],
      ['c', 'End'],
      ['b', 'Enter'],
      ['missing', 'End'],
    ])
      expect(keyBefore(order, sku, key)).toBeUndefined()
  })

  it('拖动按落点插入，落回原位不算改动', () => {
    expect(dropBefore(order, 'c', 'a', false)).toBe('a')
    expect(dropBefore(order, 'a', 'b', true)).toBe('c')
    expect(dropBefore(order, 'a', 'c', true)).toBeNull()
    expect(dropBefore(order, 'a', 'a', true)).toBeUndefined()
    expect(dropBefore(order, 'a', 'b', false)).toBeUndefined()
    expect(dropBefore(order, 'b', 'a', true)).toBeUndefined()
    expect(dropBefore(order, 'a', 'missing', true)).toBeUndefined()
  })
})

describe('后台改了折叠区里的内容时自动展开', () => {
  const base = {
    ...message,
    draft: { plans: [plan], presentation: {} },
  } as unknown as DraftMessage
  const change = (
    draft: Partial<PreviewDraft>,
    extra: Partial<DraftMessage> = {}
  ): DraftMessage => ({ ...base, ...extra, draft: { ...base.draft, ...draft } })

  it('套餐说明、续费设置和折合月价开关在明细里', () => {
    for (const next of [
      change({ plans: [{ ...plan, description: '新说明' }] }),
      change({ plans: [{ ...plan, renewable: true }] }),
      change({ presentation: { layout: { show_monthly_price: false } } }),
    ])
      expect(revealFor(base, next).folds).toEqual({ detail: true })
  })

  it('订单文案展开订单区，停售和空状态文案切到对应状态', () => {
    expect(
      revealFor(base, change({ presentation: { orders_title: '我的订单' } }))
        .folds
    ).toEqual({ orders: true })
    expect(
      revealFor(base, change({ presentation: { unavailable_text: '维护中' } }))
        .scene
    ).toBe('closed')
    expect(
      revealFor(base, change({ presentation: { empty_orders_text: '没有' } }))
    ).toMatchObject({ folds: { orders: true }, scene: 'empty' })
    expect(
      revealFor(base, change({ presentation: { custom_title: '自己选' } })).sku
    ).toBe('custom')
  })

  it('选中一次性使用权时展开明细', () => {
    expect(
      revealFor(base, change({}, { selected: 'access_pass' })).folds
    ).toEqual({ detail: true })
  })

  it('首屏能看到的改动、切换产品和只读预览都不展开', () => {
    expect(
      revealFor(base, change({ plans: [{ ...plan, amount_minor: 200 }] })).folds
    ).toEqual({})
    const described = change({ plans: [{ ...plan, description: '新说明' }] })
    expect(revealFor(null, described).folds).toEqual({})
    expect(
      revealFor(base, { ...described, product: 'craggemini' }).folds
    ).toEqual({})
    expect(revealFor(base, { ...described, edit: false }).folds).toEqual({})
  })
})

describe('画布的参考账单', () => {
  const fixed = {
    ...plan,
    sku: 'fixed',
    name: '固定月卡',
    amount_minor: 50000,
    renewable: true,
  }
  const rules = {
    unit_amount_minor: 2000,
    max_amount_minor: 999900,
    max_slots: 100,
    max_months: 12,
    custom_enabled: true,
    custom_renewable: true,
    access_pass: {
      enabled: true,
      amount_minor: 10000,
      bonus_slots: 2,
      bonus_days: 30,
    },
  }
  function render({
    plans = [fixed],
    commerce = rules,
    selected = 'fixed',
  }: {
    plans?: PreviewDraft['plans']
    commerce?: NonNullable<PreviewDraft['commerce']>
    selected?: string | null
  } = {}) {
    const html = renderToStaticMarkup(
      <PreviewCanvas
        draft={{ plans, commerce }}
        product='craggemini'
        selected={selected}
        folds={{ detail: true }}
        onPick={vi.fn()}
      />
    )
    const bill = html.match(
      /<aside aria-label="应付金额与付款"[\s\S]*?<\/aside>/
    )
    expect(bill).not.toBeNull()
    return { html, bill: bill![0] }
  }

  it.each([true, false])(
    'uses the fixed price when custom_enabled=%s',
    (custom_enabled) => {
      const { html, bill } = render({ commerce: { ...rules, custom_enabled } })
      expect(bill).toContain('固定月卡')
      expect(bill).toContain('参考价')
      expect(bill).toContain('¥600')
      expect(bill).not.toContain('¥120')
      expect(html).toContain('续费只算槽位，不再收取')
      expect(html).not.toMatch(/[新老]用户/)
    }
  )

  it.each([
    { plan: { ...fixed, amount_minor: null }, sku: 'fixed' },
    { plan: { ...fixed, enabled: false }, sku: 'fixed' },
    { plan: { ...fixed, enabled: false }, sku: 'removed' },
  ])('does not price unfinished or unavailable selections: %j', (item) => {
    const { bill } = render({
      plans: [item.plan],
      selected: item.sku,
      commerce: { ...rules, custom_enabled: false },
    })
    expect(bill).toContain('>—</strong>')
    expect(bill).not.toContain('¥600')
    expect(bill).not.toContain('¥500')
  })

  it('defaults to the featured plan, then the first in-stock one, and prices what it highlights', () => {
    const sold = { ...fixed, sku: 'empty', remaining: 0 }
    const { html, bill } = render({ selected: null, plans: [sold, fixed] })
    expect(html).toContain('data-sku="fixed" data-active="true"')
    expect(html.match(/data-active="true"/g)).toHaveLength(1)
    expect(bill).toContain('¥600')
    const custom = render({ selected: null, plans: [] })
    expect(custom.html).toContain('槽位数')
    expect(custom.bill).toContain('¥120')
  })

  it('compares the total to the order cap, permitting exact equality', () => {
    expect(
      render({ commerce: { ...rules, max_amount_minor: 60000 } }).bill
    ).not.toContain('超过单笔最高')
    const withPass = render({ commerce: { ...rules, max_amount_minor: 59999 } })
    expect(withPass.bill).toContain('和一次性使用权一起结账超过单笔最高')
    const alone = render({ commerce: { ...rules, max_amount_minor: 49999 } })
    expect(alone.bill).toContain('买家无法下单')
  })

  it('states whether the selection can be renewed in the comparison table', () => {
    expect(render({ plans: [{ ...fixed, renewable: false }] }).html).toMatch(
      /固定月卡[\s\S]*?不可续费/
    )
    expect(
      render({ commerce: { ...rules, custom_renewable: false } }).html
    ).toMatch(/槽位和月数自己定[\s\S]*?不可续费/)
  })
})

describe('draft canvas shared presentation', () => {
  it('keeps sold-out plans editable and isolates the selected delisted plan', () => {
    const draft = {
      plans: [
        { ...plan, remaining: 0 },
        { ...plan, sku: 'hidden', enabled: false, name: '下架套餐' },
      ],
    }
    const editor = renderToStaticMarkup(
      <PreviewCanvas draft={draft} selected='hidden' edit onPick={vi.fn()} />
    )
    expect(editor).toContain('首批已售完')
    expect(editor).toContain('下架套餐编辑区')
    expect(editor).toContain('买家看不到')
    expect(editor).not.toMatch(/<input[^>]*type="radio"[^>]*disabled/)
    expect(editor).toContain('仅预览，不可购买')
    const readOnly = renderToStaticMarkup(
      <PreviewCanvas draft={draft} selected={null} onPick={vi.fn()} />
    )
    expect(readOnly).not.toContain('下架套餐')
    expect(readOnly).toMatch(/<input[^>]*type="radio"[^>]*disabled=""/)
  })

  it('every copy field is editable somewhere and draft text is escaped', () => {
    const draft = {
      plans: [
        { ...plan, name: '<b>名称</b>', description: '<script>说明</script>' },
      ],
      commerce: {
        unit_amount_minor: 100,
        max_amount_minor: 10000,
        max_slots: 10,
        max_months: 12,
      },
      presentation: { title: '<img src=x>' },
    }
    const show = (props: Partial<Parameters<typeof PreviewCanvas>[0]>) =>
      renderToStaticMarkup(
        <PreviewCanvas
          draft={draft}
          selected={null}
          edit
          folds={{ detail: true, orders: true }}
          onPick={vi.fn()}
          {...props}
        />
      )
    const html = show({})
    const all =
      html +
      show({ selected: 'custom' }) +
      show({ scene: 'closed' }) +
      show({ scene: 'empty' })
    for (const label of Object.values(copyLabels))
      expect(all).toContain(`编辑${label}`)
    expect(html).toContain('&lt;img src=x&gt;')
    expect(html).toContain('&lt;b&gt;名称&lt;/b&gt;')
    expect(html).toContain('&lt;script&gt;说明&lt;/script&gt;')
    expect(html).not.toContain('<script>')
    expect(html).not.toContain('contenteditable')
  })

  it('shows the same frame, folds and terms as the buyer page for both products', () => {
    for (const [product, name] of [
      ['crag-v2', '订阅 CRAG'],
      ['craggemini', '订阅 CRAG Gemini'],
    ] as const) {
      const html = renderToStaticMarkup(
        <PreviewCanvas
          draft={{ plans: [plan] }}
          product={product}
          selected={null}
          onPick={vi.fn()}
        />
      )
      expect(html).toContain(name)
      expect(html).toContain('知识产权')
      for (const label of [
        '展开详细方案与计价明细',
        '展开槽位与激活详情',
        '展开购买教程与计量说明',
        '展开订单与高级工具',
      ])
        expect(html).toContain(label)
      expect(html).toContain('微信支付')
      expect(html).toContain('支付宝')
      expect(html).not.toMatch(/授权名额|CRAGGemini|[新老]用户/)
    }
  })

  it('rejects unknown products and malformed access passes', () => {
    expect(
      parseDraftMessage({ ...message, product: 'unknown-product' })
    ).toBeNull()
    expect(
      parseDraftMessage({
        ...message,
        draft: { plans: [{ ...plan, product: 'unknown-product' }] },
      })
    ).toBeNull()
    const access_pass = {
      enabled: true,
      amount_minor: 10000,
      bonus_slots: 2,
      bonus_days: 30,
      name: '一次性使用权',
      description: '只需开通一次',
    }
    const commerce = {
      unit_amount_minor: 2000,
      max_amount_minor: 999900,
      max_slots: 100,
      max_months: 12,
      access_pass,
    }
    const parse = (pass: unknown) =>
      parseDraftMessage({
        ...message,
        product: 'craggemini',
        draft: { plans: [], commerce: { ...commerce, access_pass: pass } },
      })
    expect(parse(access_pass)?.draft.commerce?.access_pass).toEqual(access_pass)
    for (const bad of [
      null,
      'yes',
      { ...access_pass, enabled: 'true' },
      { ...access_pass, amount_minor: 0 },
      { ...access_pass, bonus_slots: -1 },
      { ...access_pass, bonus_days: 0 },
      { ...access_pass, name: 'a'.repeat(121) },
      { ...access_pass, description: 'a'.repeat(501) },
    ])
      expect(parse(bad)).toBeNull()

    const only = renderToStaticMarkup(
      <PreviewCanvas
        draft={{
          plans: [],
          commerce: { ...commerce, custom_enabled: false },
        }}
        product='craggemini'
        selected='access_pass'
        edit
        folds={{ detail: true }}
        onPick={vi.fn()}
      />
    )
    expect(only).toContain('data-sku="access_pass" data-active="true"')
    expect(only).toContain('只开通一次性使用权')
    expect(only).toContain('编辑使用权名称')
    expect(only).toContain('编辑使用权说明')
    expect(only).toContain('aria-label="编辑使用权价格，¥100"')
  })

  it('shows layout and reorder controls only when the parent can handle them', () => {
    const plans = [plan, { ...plan, sku: 'draft-2' }]
    const show = (props: Partial<Parameters<typeof PreviewCanvas>[0]>) =>
      renderToStaticMarkup(
        <PreviewCanvas
          draft={{ plans }}
          selected={null}
          onPick={vi.fn()}
          {...props}
        />
      )
    const full = show({ edit: true, canLayout: true, canReorder: true })
    expect(full.match(/data-grip=/g)).toHaveLength(2)
    expect(full).toContain('按方向键调整顺序')
    expect(full).toContain('aria-label="每行套餐数"')
    expect(full).toContain('aria-label="推荐1 槽 · 1 个月"')
    for (const props of [
      { edit: true },
      { edit: false, canLayout: true, canReorder: true },
    ]) {
      const html = show(props)
      expect(html).not.toContain('data-grip')
      expect(html).not.toContain('每行套餐数')
      expect(html).not.toContain('更多布局')
    }
    expect(
      show({
        draft: { plans: [plan] },
        edit: true,
        canReorder: true,
      })
    ).not.toContain('data-grip')
  })
})
