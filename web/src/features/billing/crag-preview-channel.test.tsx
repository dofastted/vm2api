import type { ReactElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { CragPreviewPage, PreviewCanvas } from './crag-preview'
import type { PreviewField } from './crag-preview-field'

const state = vi.hoisted(() => ({
  values: [] as unknown[],
  refs: [] as Array<{ current: unknown }>,
  cursor: 0,
  refCursor: 0,
  effects: [] as Array<() => void | (() => void)>,
  layouts: [] as Array<() => void | (() => void)>,
  fields: [] as Array<Parameters<typeof PreviewField>[0]>,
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
  useRef: (initial: unknown) => {
    const index = state.refCursor++
    state.refs[index] ??= { current: initial }
    return state.refs[index]
  },
  useEffect: (effect: () => void | (() => void)) => state.effects.push(effect),
  useLayoutEffect: (effect: () => void | (() => void)) =>
    state.layouts.push(effect),
}))
vi.mock('./crag-preview-field', () => ({
  PreviewField: (props: Parameters<typeof PreviewField>[0]) => {
    state.fields.push(props)
    return props.value || props.fallback
  },
}))
vi.mock('@/lib/api', () => {
  throw new Error('Preview must not import purchase APIs')
})

const origin = 'https://admin.example'
const draft = {
  type: 'crag-preview:draft',
  theme: 'dark',
  edit: true,
  seq: 1,
  selected: 'draft-1',
  draft: {
    plans: [
      {
        sku: 'draft-1',
        term: '1m',
        amount_minor: 100,
        slot_limit: 1,
        name: '已应用名称',
      },
    ],
  },
}
const parent = { postMessage: vi.fn() }
const listeners = new Map<string, (event: MessageEvent) => void>()
let classes: Set<string>
let html = ''
let cleanup: void | (() => void)

function render() {
  state.cursor = 0
  state.refCursor = 0
  state.effects = []
  state.layouts = []
  state.fields = []
  const element = CragPreviewPage()
  html = renderToStaticMarkup(element)
  return element as ReactElement<Parameters<typeof PreviewCanvas>[0]>
}

function receive(
  data: unknown = draft,
  source: unknown = parent,
  from = origin
) {
  listeners.get('message')?.({ data, source, origin: from } as MessageEvent)
}

beforeEach(() => {
  state.values = []
  state.refs = []
  listeners.clear()
  classes = new Set(['light', 'unrelated-class'])
  parent.postMessage.mockReset()
  vi.stubGlobal('window', {
    parent,
    location: { ancestorOrigins: [origin, 'https://outer.example'] },
    addEventListener: (type: string, listener: (event: MessageEvent) => void) =>
      listeners.set(type, listener),
    removeEventListener: (type: string) => listeners.delete(type),
  })
  vi.stubGlobal('document', {
    referrer: '',
    documentElement: {
      style: { colorScheme: '' },
      classList: {
        contains: (name: string) => classes.has(name),
        add: (...names: string[]) => names.forEach((name) => classes.add(name)),
        remove: (...names: string[]) =>
          names.forEach((name) => classes.delete(name)),
      },
    },
  })
  vi.stubGlobal(
    'fetch',
    vi.fn(() => {
      throw new Error('No preview network requests')
    })
  )
  render()
  const initialLayoutCleanup = state.layouts[0]?.()
  const effectCleanup = state.effects[0]?.()
  cleanup = () => {
    effectCleanup?.()
    initialLayoutCleanup?.()
  }
})

afterEach(() => {
  cleanup?.()
  expect(fetch).not.toHaveBeenCalled()
  vi.unstubAllGlobals()
})

describe('preview parent channel', () => {
  it('acknowledges only after rendering and the commit effect, then restores theme', () => {
    expect(parent.postMessage).toHaveBeenCalledExactlyOnceWith(
      {
        type: 'crag-preview:ready',
        caps: ['layout-1', 'reorder-1', 'product-1'],
      },
      '*'
    )
    receive()
    expect(parent.postMessage).toHaveBeenCalledTimes(1)
    render()
    expect(html).toContain('已应用名称')
    expect(parent.postMessage).toHaveBeenCalledTimes(1)
    parent.postMessage.mockImplementation((data) => {
      if (data.type !== 'crag-preview:applied') return
      expect(html).toContain('已应用名称')
      expect(classes.has('dark')).toBe(true)
    })
    state.layouts.forEach((effect) => effect())
    expect(parent.postMessage).toHaveBeenLastCalledWith(
      { type: 'crag-preview:applied', seq: 1 },
      origin
    )
    cleanup?.()
    cleanup = undefined
    expect(classes).toEqual(new Set(['light', 'unrelated-class']))
    expect(listeners.size).toBe(0)
  })

  it('rejects foreign sources, non-ancestor origins, malformed drafts and stale sequences', () => {
    receive(draft, {})
    receive(draft, parent, 'null')
    receive(draft, parent, 'https://outer.example')
    receive({ ...draft, theme: 'system' })
    render()
    expect(html).toContain('等待后台')
    receive({ ...draft, seq: 4 })
    receive({ ...draft, seq: 5 }, parent, 'https://stranger.example')
    receive({ ...draft, seq: 3 })
    receive({ ...draft, seq: 4, edit: false })
    receive({ ...draft, seq: undefined })
    expect(render().props.edit).toBe(true)
    state.layouts.forEach((effect) => effect())
    expect(parent.postMessage).toHaveBeenLastCalledWith(
      { type: 'crag-preview:applied', seq: 4 },
      origin
    )
  })

  it('pins the first valid parent origin when ancestor/referrer metadata is unavailable', () => {
    cleanup?.()
    Object.defineProperty(window, 'location', { value: {}, configurable: true })
    render()
    cleanup = state.effects[0]()
    receive({ bad: true }, parent, 'https://invalid.example')
    receive()
    receive({ ...draft, edit: false, seq: 2 }, parent, 'https://other.example')
    const canvas = render()
    expect(canvas.props.edit).toBe(true)
    canvas.props.onPick('draft-1')
    expect(parent.postMessage).toHaveBeenLastCalledWith(
      { type: 'crag-preview:select', sku: 'draft-1' },
      origin
    )
  })

  it('pins the accepted source for incoming drafts and outgoing messages', () => {
    receive()
    const replacement = { postMessage: vi.fn() }
    Object.defineProperty(window, 'parent', {
      value: replacement,
      configurable: true,
    })
    receive({ ...draft, seq: 2, edit: false }, replacement)
    const canvas = render()
    expect(canvas.props.edit).toBe(true)
    canvas.props.onPick('draft-1')
    expect(parent.postMessage).toHaveBeenLastCalledWith(
      { type: 'crag-preview:select', sku: 'draft-1' },
      origin
    )
    state.layouts.forEach((effect) => effect())
    expect(parent.postMessage).toHaveBeenLastCalledWith(
      { type: 'crag-preview:applied', seq: 1 },
      origin
    )
    expect(replacement.postMessage).not.toHaveBeenCalled()
  })

  it('applies successive dark and light drafts before acknowledging their sequence', () => {
    receive()
    render()
    state.layouts.forEach((effect) => effect())
    expect(classes).toEqual(new Set(['dark', 'unrelated-class']))
    receive({ ...draft, seq: 2, theme: 'light' })
    expect(classes.has('dark')).toBe(true)
    render()
    state.layouts.forEach((effect) => effect())
    expect(classes).toEqual(new Set(['light', 'unrelated-class']))
    expect(parent.postMessage).toHaveBeenLastCalledWith(
      { type: 'crag-preview:applied', seq: 2 },
      origin
    )
  })

  it('sends exact select, focus and edit envelopes and honors edit=false', () => {
    receive()
    const canvas = render()
    canvas.props.onPick('draft-1')
    expect(parent.postMessage).toHaveBeenLastCalledWith(
      { type: 'crag-preview:select', sku: 'draft-1' },
      origin
    )
    canvas.props.onFocus?.({ sku: 'draft-1', field: 'price' })
    expect(parent.postMessage).toHaveBeenLastCalledWith(
      { type: 'crag-preview:focus', sku: 'draft-1', field: 'price' },
      origin
    )
    state.fields.find((field) => field.label === '页面标题')?.onSave('新标题')
    expect(parent.postMessage).toHaveBeenLastCalledWith(
      {
        type: 'crag-preview:edit',
        target: 'copy',
        key: 'title',
        value: '新标题',
      },
      origin
    )
    state.fields.find((field) => field.label === '套餐名称')?.onSave('新名称')
    expect(parent.postMessage).toHaveBeenLastCalledWith(
      {
        type: 'crag-preview:edit',
        target: 'plan',
        sku: 'draft-1',
        field: 'name',
        value: '新名称',
      },
      origin
    )
    expect(state.fields.some((field) => field.label === '套餐说明')).toBe(false)
    canvas.props.onToggle?.('detail')
    render()
    state.fields.find((field) => field.label === '套餐说明')?.onSave('新说明')
    expect(parent.postMessage).toHaveBeenLastCalledWith(
      {
        type: 'crag-preview:edit',
        target: 'plan',
        sku: 'draft-1',
        field: 'description',
        value: '新说明',
      },
      origin
    )
    receive({ ...draft, seq: 2, edit: false })
    const readOnly = render()
    parent.postMessage.mockClear()
    readOnly.props.onEdit?.({ target: 'copy', key: 'title', value: '不允许' })
    expect(parent.postMessage).not.toHaveBeenCalled()
  })

  it('relays product switch messages', () => {
    receive({ ...draft, caps: ['product-1'], product: 'craggemini' })
    const canvas = render()
    expect(canvas.props.product).toBe('craggemini')
    canvas.props.onSwitchProduct?.('crag-v2')
    expect(parent.postMessage).toHaveBeenLastCalledWith(
      { type: 'crag-preview:product', product: 'crag-v2' },
      origin
    )
  })

  it.each([[undefined], [['layout-1', 'reorder-1']]])(
    'never sends a product switch when the editor declares caps %j',
    (caps) => {
      receive({ ...draft, caps, product: 'craggemini' })
      const canvas = render()
      expect(canvas.props.product).toBe('craggemini')
      parent.postMessage.mockClear()
      canvas.props.onSwitchProduct?.('crag-v2')
      expect(parent.postMessage).not.toHaveBeenCalled()
    }
  )

  it('applies an incoming layout draft instead of dropping the whole message', () => {
    receive({
      ...draft,
      draft: {
        ...draft.draft,
        presentation: {
          layout: {
            plan_columns: 3,
            card_density: 'compact',
            orders_position: 'below',
            featured_sku: 'draft-1',
            featured_label: '最超值',
          },
        },
      },
    })
    render()
    expect(html).toContain('sm:grid-cols-2 xl:grid-cols-3')
    expect(html).toContain('data-density="compact"')
    expect(html).toContain('data-featured="true"')
    expect(html).toContain('最超值')
    expect(html).toContain('展开订单与高级工具')
  })

  it('renders the shared default arrangement when the draft carries no layout', () => {
    receive()
    render()
    // 缺省语义与正式买家页一致：2 列、订单区在下方。
    expect(html).toMatch(/data-plan-grid="" class="[^"]*sm:grid-cols-2"/)
    expect(html).toContain('展开订单与高级工具')
    expect(html).not.toContain('xl:grid-cols-3')
    expect(html).not.toContain('data-featured')
  })

  it('sends featured_label edits on the channel the parent actually reads', () => {
    receive({
      ...draft,
      draft: {
        ...draft.draft,
        presentation: { layout: { featured_sku: 'draft-1' } },
      },
    })
    render()
    const field = state.fields.find((entry) => entry.label === '推荐角标')
    expect(field).toBeDefined()
    expect(field?.fallback).toBe('推荐')
    expect(field?.maxLength).toBe(12)
    field?.onSave('最超值')
    // 父页的 crag-preview:layout 只认 plan_columns / orders_position /
    // featured_sku，featured_label 必须走 edit 通道的 target:'layout'，
    // 否则会命中父页的 else return 被静默丢弃。
    expect(parent.postMessage).toHaveBeenLastCalledWith(
      {
        type: 'crag-preview:edit',
        target: 'layout',
        key: 'featured_label',
        value: '最超值',
      },
      origin
    )
  })

  it('does not send the featured_label edit while editing is off', () => {
    receive({
      ...draft,
      edit: false,
      draft: {
        ...draft.draft,
        presentation: { layout: { featured_sku: 'draft-1' } },
      },
    })
    const readOnly = render()
    expect(state.fields.some((entry) => entry.label === '推荐角标')).toBe(false)
    parent.postMessage.mockClear()
    readOnly.props.onEdit?.({
      target: 'layout',
      key: 'featured_label',
      value: '不允许',
    })
    expect(parent.postMessage).not.toHaveBeenCalled()
  })

  it('applies CRAG Gemini commerce.access_pass drafts and relays access_pass selection', () => {
    receive({
      ...draft,
      product: 'craggemini',
      selected: 'custom',
      draft: {
        plans: [],
        commerce: {
          unit_amount_minor: 2000,
          max_amount_minor: 999900,
          min_slots: 1,
          max_slots: 100,
          min_months: 1,
          max_months: 12,
          custom_enabled: true,
          custom_renewable: true,
          access_pass: {
            enabled: true,
            amount_minor: 10000,
            bonus_slots: 2,
            bonus_days: 30,
            name: '一次性使用权',
          },
        },
      },
    })
    const canvas = render()
    expect(html).toContain('本机还没有，一起开通，只需一次')
    expect(html).toContain('¥100')
    expect(html).toContain('¥120')
    state.layouts.forEach((effect) => effect())
    expect(parent.postMessage).toHaveBeenLastCalledWith(
      { type: 'crag-preview:applied', seq: 1 },
      origin
    )
    canvas.props.onPick('access_pass')
    expect(parent.postMessage).toHaveBeenLastCalledWith(
      { type: 'crag-preview:select', sku: 'access_pass' },
      origin
    )
    canvas.props.onFocus?.({ sku: 'access_pass', field: 'price' })
    expect(parent.postMessage).toHaveBeenLastCalledWith(
      { type: 'crag-preview:focus', sku: 'access_pass', field: 'price' },
      origin
    )
    canvas.props.onToggle?.('detail')
    render()
    state.fields
      .find((field) => field.label === '使用权名称')
      ?.onSave('新使用权')
    expect(parent.postMessage).toHaveBeenLastCalledWith(
      {
        type: 'crag-preview:edit',
        target: 'access_pass',
        field: 'name',
        value: '新使用权',
      },
      origin
    )
    state.fields
      .find((field) => field.label === '使用权说明')
      ?.onSave('新门槛说明')
    expect(parent.postMessage).toHaveBeenLastCalledWith(
      {
        type: 'crag-preview:edit',
        target: 'access_pass',
        field: 'description',
        value: '新门槛说明',
      },
      origin
    )
  })

  const two = {
    ...draft,
    caps: ['layout-1', 'reorder-1', 'product-1'],
    draft: {
      plans: [
        draft.draft.plans[0],
        { ...draft.draft.plans[0], sku: 'draft-2', name: '第二个' },
        { ...draft.draft.plans[0], sku: 'off', enabled: false },
      ],
    },
  }

  it('sends exact layout envelopes, including clearing the featured plan', () => {
    receive(two)
    const canvas = render()
    expect(canvas.props.canLayout).toBe(true)
    for (const change of [
      { key: 'plan_columns', value: 3 },
      { key: 'orders_position', value: 'side' },
      { key: 'featured_sku', value: 'draft-2' },
      { key: 'featured_sku', value: null },
    ] as const) {
      canvas.props.onLayout?.(change)
      expect(parent.postMessage).toHaveBeenLastCalledWith(
        { type: 'crag-preview:layout', ...change },
        origin
      )
    }
    canvas.props.onFocus?.({ target: 'layout' })
    expect(parent.postMessage).toHaveBeenLastCalledWith(
      { type: 'crag-preview:focus', target: 'layout' },
      origin
    )
  })

  it('moves a plan by keyboard, then announces and refocuses it once the parent applies the order', () => {
    const focus = vi.fn()
    const querySelector = vi.fn(() => ({ focus }))
    Object.assign(document, { querySelector })
    vi.stubGlobal('CSS', { escape: (value: string) => value })
    receive({ ...two, seq: 7 })
    const canvas = render()
    // 直接取卡片上的移动按钮，走真实的按键处理。
    const tree = PreviewCanvas(canvas.props) as ReactElement<{
      children: ReactElement[]
    }>
    const frame = tree.props.children[1] as ReactElement<{
      buy: ReactElement<{
        editor: {
          tools: (
            plan: unknown,
            featured: boolean
          ) => ReactElement<{ children: ReactElement[] }>
        }
      }>
    }>
    const grip = frame.props.buy.props.editor.tools(two.draft.plans[0], false)
      .props.children[0] as ReactElement<{
      'data-grip': string
      onKeyDown: (event: unknown) => void
    }>
    expect(grip.props['data-grip']).toBe('draft-1')
    const preventDefault = vi.fn()
    parent.postMessage.mockClear()
    grip.props.onKeyDown({ key: 'ArrowLeft', preventDefault })
    expect(parent.postMessage).not.toHaveBeenCalled()
    grip.props.onKeyDown({ key: 'ArrowRight', preventDefault })
    expect(preventDefault).toHaveBeenCalledOnce()
    // 只在上架套餐之间排序：移到最后时 before 为 null，不会指向下架套餐。
    expect(parent.postMessage).toHaveBeenCalledExactlyOnceWith(
      { type: 'crag-preview:reorder', sku: 'draft-1', before: null, base: 7 },
      origin
    )
    const [first, second, off] = two.draft.plans
    receive({ ...two, seq: 8, draft: { plans: [second, first, off] } })
    render()
    state.layouts.forEach((effect) => effect())
    expect(html).toContain('已应用名称已移到第 2 位，共 2 个')
    expect(querySelector).toHaveBeenCalledWith('[data-grip="draft-1"]')
    expect(focus).toHaveBeenCalledOnce()
  })

  it('stays usable with an older editor and never sends changes while read-only', () => {
    receive({ ...two, caps: undefined })
    const old = render()
    expect(old.props.canLayout).toBe(false)
    expect(old.props.canReorder).toBe(false)
    expect(html).not.toContain('data-grip')
    receive({ ...two, seq: 2, edit: false })
    const readOnly = render()
    parent.postMessage.mockClear()
    readOnly.props.onReorder?.({ sku: 'draft-1', before: null }, false)
    readOnly.props.onLayout?.({ key: 'plan_columns', value: 1 })
    readOnly.props.onFocus?.({ target: 'layout' })
    expect(parent.postMessage).not.toHaveBeenCalled()
  })

  it('opens the fold that holds what the parent just edited', () => {
    receive(two)
    render()
    expect(html).not.toContain('这一单怎么算')
    receive({
      ...two,
      seq: 2,
      draft: {
        plans: two.draft.plans.map((plan) => ({
          ...plan,
          description: '后台新说明',
        })),
      },
    })
    render()
    expect(html).toContain('这一单怎么算')
    expect(html).toContain('后台新说明')
  })

  it('applies hash ?theme=light and color-scheme on initial layout before message arrives and removes animate-pulse', () => {
    expect(html).not.toContain('animate-pulse')
    cleanup?.()
    classes = new Set(['dark'])
    Object.defineProperty(window, 'location', {
      value: {
        ancestorOrigins: [origin],
        search: '',
        hash: '#/crag-preview?theme=light',
      },
      configurable: true,
    })
    render()
    const cleanLayout = state.layouts[0]?.()
    expect(classes.has('light')).toBe(true)
    expect(classes.has('dark')).toBe(false)
    expect(document.documentElement.style.colorScheme).toBe('light')
    cleanLayout?.()
    expect(classes.has('dark')).toBe(true)
  })
})
