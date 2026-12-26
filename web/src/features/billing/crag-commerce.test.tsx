import type { ButtonHTMLAttributes, InputHTMLAttributes } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { api, ApiError } from '@/lib/api'
import { defaultCopy } from './crag-catalog'
import { CragCommerce, type CommerceRules } from './crag-commerce'
import { normalizeLayout } from './crag-layout'

const state = vi.hoisted(() => ({
  values: [] as unknown[],
  cursor: 0,
  effects: [] as Array<() => void | (() => void)>,
  buttons: [] as ButtonHTMLAttributes<HTMLButtonElement>[],
  inputs: [] as InputHTMLAttributes<HTMLInputElement>[],
}))

vi.mock('react', async (importOriginal) => ({
  ...(await importOriginal<typeof import('react')>()),
  useState: (initial: unknown) => {
    const index = state.cursor++
    if (index >= state.values.length) state.values[index] = initial
    return [
      state.values[index],
      (next: unknown) => {
        state.values[index] =
          typeof next === 'function' ? next(state.values[index]) : next
      },
    ]
  },
  useEffect: (effect: () => void | (() => void)) => state.effects.push(effect),
}))
vi.mock('@/lib/api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/api')>()),
  api: vi.fn(),
}))
vi.mock('@/components/ui/button', () => ({
  Button: (props: ButtonHTMLAttributes<HTMLButtonElement>) => {
    state.buttons.push(props)
    return <button disabled={props.disabled}>{props.children}</button>
  },
}))
vi.mock('@/components/ui/input', () => ({
  Input: (props: InputHTMLAttributes<HTMLInputElement>) => {
    state.inputs.push(props)
    return <input {...props} />
  },
}))

const rules: CommerceRules = {
  unit_amount_minor: 100,
  max_amount_minor: 999900,
  max_slots: 10,
  max_months: 12,
}
const fixed = {
  sku: 'quarter',
  term: '3m',
  months: 3,
  slot_limit: 2,
  amount_minor: 600,
}
const onOrder = vi.fn()
const cleanups: Array<() => void> = []

function render(overrides: Partial<Parameters<typeof CragCommerce>[0]> = {}) {
  state.cursor = 0
  state.effects = []
  state.buttons = []
  state.inputs = []
  return renderToStaticMarkup(
    <CragCommerce
      rules={rules}
      plans={[fixed]}
      sku='custom'
      onSelect={vi.fn()}
      allowRenewal={false}
      enabled
      busy={false}
      initialQuoteKey={0}
      copy={(key) => defaultCopy(key, 'crag-v2')}
      paymentMethods={['alipay', 'wxpay']}
      method='wxpay'
      onMethod={vi.fn()}
      onOrder={onOrder}
      layout={normalizeLayout({})}
      detailOpen={false}
      onToggle={vi.fn()}
      {...overrides}
    />
  )
}

async function quote() {
  for (const effect of state.effects) {
    const cleanup = effect()
    if (cleanup) cleanups.push(cleanup)
  }
  await vi.advanceTimersByTimeAsync(300)
}

beforeEach(() => {
  vi.useFakeTimers()
  vi.stubGlobal('window', { setTimeout, clearTimeout })
  state.values = []
  vi.mocked(api).mockReset()
  onOrder.mockReset()
  vi.mocked(api).mockResolvedValue({
    sku: 'custom',
    months: 1,
    slot_limit: 1,
    subtotal_minor: 900,
    discount_minor: 123,
    amount_minor: 777,
  })
})

afterEach(() => {
  cleanups.splice(0).forEach((cleanup) => cleanup())
  vi.unstubAllGlobals()
  vi.useRealTimers()
})

const lastButton = () => state.buttons[state.buttons.length - 1]

describe('CragCommerce', () => {
  it('asks for slots and months only after 自定义 is chosen', () => {
    const fixedHtml = render({ sku: fixed.sku })
    expect(fixedHtml).toContain('自定义')
    expect(fixedHtml).toContain('需要几个槽位')
    expect(fixedHtml).not.toContain('槽位数')
    expect(fixedHtml).not.toContain('月数')
    const custom = render()
    expect(custom).toContain('自定义槽位和时长')
    expect(custom).toContain('槽位数')
    expect(custom).toContain('月数')
    expect(state.inputs.slice(0, 2).every((input) => !input.disabled)).toBe(
      true
    )
  })

  it('initializes published minima and quotes only within the UI ranges', async () => {
    const bounded = {
      ...rules,
      min_slots: 2,
      min_months: 3,
      max_slots: 4,
      max_months: 6,
    }
    render({ rules: bounded })
    expect(state.inputs.slice(0, 2).map((input) => input.value)).toEqual([
      '2',
      '3',
    ])
    await quote()
    expect(JSON.parse(String(vi.mocked(api).mock.calls[0][1]?.body))).toEqual({
      sku: 'custom',
      slots: 2,
      months: 3,
    })
    for (const [slots, months] of [
      ['1', '3'],
      ['2', '2'],
      ['5', '3'],
      ['2', '7'],
      ['2.5', '3'],
    ]) {
      state.values = [slots, months]
      vi.mocked(api).mockClear()
      expect(render({ rules: bounded })).not.toContain('槽位数须为')
      state.inputs[0]?.onBlur?.({} as never)
      state.inputs[1]?.onBlur?.({} as never)
      expect(render({ rules: bounded })).toContain('槽位数须为')
      await quote()
      expect(api).not.toHaveBeenCalled()
      expect(lastButton()?.disabled).toBe(true)
    }
    state.values[0] = '4'
    state.values[1] = '6'
    render({ rules: bounded })
    await quote()
    expect(JSON.parse(String(vi.mocked(api).mock.calls[0][1]?.body))).toEqual({
      sku: 'custom',
      slots: 4,
      months: 6,
    })
  })

  it('uses legacy defaults and the server quote rather than the displayed estimate', async () => {
    const html = render()
    expect(state.inputs.slice(0, 2).map((input) => input.value)).toEqual([
      '1',
      '1',
    ])
    expect(html).not.toContain('$6')
    await quote()
    render()
    expect(lastButton()?.disabled).toBe(false)
    lastButton()?.onClick?.({} as never)
    expect(onOrder).toHaveBeenCalledWith(
      { sku: 'custom', slots: 1, months: 1 },
      777,
      'wxpay'
    )
  })

  it('hides disabled custom selection and prevents a stale custom quote or order', async () => {
    render()
    await quote()
    vi.mocked(api).mockClear()
    const html = render({ rules: { ...rules, custom_enabled: false } })
    expect(html).not.toContain('自定义槽位和时长')
    expect(html).not.toContain('槽位数')
    expect(html).toContain('此购买选项当前不可用')
    await quote()
    expect(api).not.toHaveBeenCalled()
    expect(lastButton()?.disabled).toBe(true)
    lastButton()?.onClick?.({} as never)
    expect(onOrder).not.toHaveBeenCalled()
  })

  it('quotes fixed plans and renewal independently of the custom flag', async () => {
    for (const sku of ['quarter', 'renewal']) {
      vi.mocked(api).mockClear()
      render({
        rules: { ...rules, custom_enabled: false },
        sku,
        allowRenewal: true,
      })
      await quote()
      expect(JSON.parse(String(vi.mocked(api).mock.calls[0][1]?.body))).toEqual(
        { sku }
      )
    }
  })

  it('invalidates quoted prices after catalog refresh, changed metadata, or a disabled plan', async () => {
    vi.mocked(api).mockResolvedValue({
      sku: 'quarter',
      months: 3,
      slot_limit: 2,
      subtotal_minor: 600,
      discount_minor: 0,
      amount_minor: 600,
    })
    render({ sku: 'quarter', catalogKey: 'published-1' })
    await quote()
    render({ sku: 'quarter', catalogKey: 'published-1' })
    expect(lastButton()?.disabled).toBe(false)
    for (const overrides of [
      { catalogKey: 'published-2' },
      { initialQuoteKey: 1 },
      { plans: [{ ...fixed, months: 6 }] },
      { plans: [{ ...fixed, enabled: false }] },
      { plans: [{ ...fixed, remaining: 0 }] },
    ]) {
      render({ sku: 'quarter', catalogKey: 'published-1', ...overrides })
      expect(lastButton()?.disabled).toBe(true)
      lastButton()?.onClick?.({} as never)
    }
    expect(onOrder).not.toHaveBeenCalled()
  })

  it('renders fixed metadata as text in supplier order, including sold-out plans', () => {
    const html = render({
      sku: 'other',
      detailOpen: true,
      plans: [
        {
          ...fixed,
          name: '季度优先',
          description: '<b>说明</b>',
          renewable: false,
          remaining: 0,
        },
        { ...fixed, sku: 'hidden', name: '不展示', enabled: false },
        {
          ...fixed,
          sku: 'other',
          name: '后一套餐',
          renewable: true,
          remaining: null,
        },
      ],
    })
    expect(html.indexOf('季度优先')).toBeLessThan(html.indexOf('后一套餐'))
    expect(html).toContain('&lt;b&gt;说明&lt;/b&gt;')
    expect(html).toContain('3 个月')
    expect(html).toContain('首批已售完')
    expect(html).not.toContain('不展示')
  })

  it('offers the one-time access pass only while the host does not own it, however it was granted', async () => {
    const geminiRules: CommerceRules = {
      unit_amount_minor: 2000,
      max_amount_minor: 999900,
      min_slots: 1,
      max_slots: 100,
      min_months: 1,
      max_months: 12,
      custom_enabled: true,
      access_pass: {
        enabled: true,
        amount_minor: 10000,
        bonus_slots: 2,
        bonus_days: 30,
        name: 'CRAGGemini 使用权',
      },
    }

    // 1. New host (owned: false) -> combined custom checkout automatically includes access pass.
    vi.mocked(api).mockImplementation(async (path: string) => {
      if (path === '/api/panel/gemini/crag-shop/access-pass') {
        return {
          host_id: 'd'.repeat(64),
          required: true,
          owned: false,
          bonus_slots: 0,
        }
      }
      return {
        sku: 'custom',
        months: 1,
        slot_limit: 3,
        subtotal_minor: 16000,
        discount_minor: 2000,
        amount_minor: 14000,
        access_pass_amount_minor: 10000,
        extension_amount_minor: 6000,
        bonus_slots: 2,
        bonus_days: 30,
      }
    })
    render({
      rules: geminiRules,
      plans: [],
      sku: 'custom',
      quoteEndpoint: '/api/panel/gemini/crag-shop/quote',
      accessPassEndpoint: '/api/panel/gemini/crag-shop/access-pass',
      detailOpen: true,
    })
    await quote()
    const afterStatus = render({
      rules: geminiRules,
      plans: [],
      sku: 'custom',
      quoteEndpoint: '/api/panel/gemini/crag-shop/quote',
      accessPassEndpoint: '/api/panel/gemini/crag-shop/access-pass',
      detailOpen: true,
    })
    expect(afterStatus).toContain('只开使用权')
    expect(afterStatus).toContain('本机还没有，一起开通，只需一次')
    expect(afterStatus).toContain('¥100，送 2 个槽位，可用 30 天')

    await quote()
    const quoteCall = vi
      .mocked(api)
      .mock.calls.find(([p]) => p === '/api/panel/gemini/crag-shop/quote')
    expect(quoteCall).toBeDefined()
    expect(JSON.parse(String(quoteCall?.[1]?.body))).toEqual({
      sku: 'custom',
      slots: 1,
      months: 1,
      include_access_pass: true,
    })

    const quotedHtml = render({
      rules: geminiRules,
      plans: [],
      sku: 'custom',
      quoteEndpoint: '/api/panel/gemini/crag-shop/quote',
      accessPassEndpoint: '/api/panel/gemini/crag-shop/access-pass',
      detailOpen: true,
    })
    expect(quotedHtml).toContain('送 2 个槽位 30 天，只需开通一次')
    expect(quotedHtml).toMatch(/自定义槽位.*?<dd[^>]*>¥60<\/dd>/)
    expect(quotedHtml).toMatch(/优惠（整单抵扣）<\/dt><dd[^>]*>−¥20<\/dd>/)
    expect(quotedHtml).toContain('续费只算槽位，不再收取')

    lastButton()?.onClick?.({} as never)
    expect(onOrder).toHaveBeenCalledWith(
      { sku: 'custom', slots: 1, months: 1, include_access_pass: true },
      14000,
      'wxpay'
    )

    // 2. Host already owns the pass -> nothing to sell, no 新老用户 wording, slots only.
    state.values = []
    vi.mocked(api).mockReset()
    onOrder.mockReset()
    vi.mocked(api).mockImplementation(async (path: string) => {
      if (path === '/api/panel/gemini/crag-shop/access-pass') {
        return {
          host_id: 'd'.repeat(64),
          required: true,
          owned: true,
          source: 'legacy_grandfathered',
          bonus_slots: 0,
        }
      }
      return {
        sku: 'custom',
        months: 1,
        slot_limit: 1,
        subtotal_minor: 2000,
        discount_minor: 0,
        amount_minor: 2000,
      }
    })
    render({
      rules: geminiRules,
      plans: [],
      sku: 'custom',
      quoteEndpoint: '/api/panel/gemini/crag-shop/quote',
      accessPassEndpoint: '/api/panel/gemini/crag-shop/access-pass',
      detailOpen: true,
    })
    await quote()
    const legacyHtml = render({
      rules: geminiRules,
      plans: [],
      sku: 'custom',
      quoteEndpoint: '/api/panel/gemini/crag-shop/quote',
      accessPassEndpoint: '/api/panel/gemini/crag-shop/access-pass',
      detailOpen: true,
    })
    expect(legacyHtml).toContain('这台机器已有一次性使用权')
    expect(legacyHtml).not.toMatch(/[新老]用户/)
    expect(legacyHtml).not.toContain('只开使用权')
    expect(legacyHtml).not.toContain('一起开通')

    await quote()
    const legacyQuoteCall = vi
      .mocked(api)
      .mock.calls.find(([p]) => p === '/api/panel/gemini/crag-shop/quote')
    expect(JSON.parse(String(legacyQuoteCall?.[1]?.body))).toEqual({
      sku: 'custom',
      slots: 1,
      months: 1,
    })

    // 3. When access-pass status check fails (e.g. 503 shop_device_unavailable), surface
    // the actionable diagnostic with retry, do not misclassify as a new user, and do not
    // fire a broken quote request.
    state.values = []
    vi.mocked(api).mockReset()
    onOrder.mockReset()
    vi.mocked(api).mockImplementation(async (path: string) => {
      if (path === '/api/panel/gemini/crag-shop/access-pass') {
        throw new ApiError('host unavailable', 503, 'shop_device_unavailable')
      }
      throw new Error(`unexpected quote call: ${path}`)
    })
    render({
      rules: geminiRules,
      plans: [],
      sku: 'custom',
      quoteEndpoint: '/api/panel/gemini/crag-shop/quote',
      accessPassEndpoint: '/api/panel/gemini/crag-shop/access-pass',
      detailOpen: true,
    })
    await quote()
    const failedHtml = render({
      rules: geminiRules,
      plans: [],
      sku: 'custom',
      quoteEndpoint: '/api/panel/gemini/crag-shop/quote',
      accessPassEndpoint: '/api/panel/gemini/crag-shop/access-pass',
      detailOpen: true,
    })
    expect(failedHtml).toContain('无法读取本机宿主设备 ID')
    expect(failedHtml).toContain('重试核验')
    expect(failedHtml).not.toContain('只开使用权')
    expect(failedHtml).not.toContain('一起开通')
    await quote()
    expect(
      vi
        .mocked(api)
        .mock.calls.some(([p]) => p === '/api/panel/gemini/crag-shop/quote')
    ).toBe(false)
  })
})
