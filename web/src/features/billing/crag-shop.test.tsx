import type {
  ButtonHTMLAttributes,
  ComponentProps,
  ElementType,
  FormHTMLAttributes,
  InputHTMLAttributes,
  ReactNode,
} from 'react'
import { useEffect } from 'react'
import type * as JsxDevRuntime from 'react/jsx-dev-runtime'
import type * as JsxRuntime from 'react/jsx-runtime'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiError, api, cragDeviceApi } from '@/lib/api'
import type { CragHostStatus, GeminiHostStatus } from '@/features/vm/queries'
import type { CragCommerce } from './crag-commerce'
import { CragDevicePurchasePage, type ShopTool } from './crag-shop'
import type { CragShopSlots } from './crag-shop-slots'
import { CragSubscriptionPage } from './crag-subscription-view'

type ConfirmProps = ComponentProps<
  typeof import('@/components/confirm-dialog').ConfirmDialog
>

const state = vi.hoisted(() => ({
  values: [] as unknown[],
  refs: [] as Array<{ current: unknown }>,
  cursor: 0,
  refCursor: 0,
  role: 'admin',
  user: 'alice',
  authenticated: true,
  loading: false,
  meError: undefined as Error | undefined,
  meRefetch: vi.fn(),
  targetResult: {} as Record<string, unknown>,
  hostStatus: undefined as CragHostStatus | undefined,
  geminiHostStatus: undefined as GeminiHostStatus | undefined,
  clusterLocal: undefined as
    { docker?: { managed_containers?: number | null } } | undefined,
  slots: {} as { data?: CragShopSlots; isError?: boolean; error?: Error },
  hostRefetch: vi.fn(),
  upgradeConfirm: undefined as ConfirmProps | undefined,
  recoveryConfirm: undefined as ConfirmProps | undefined,
  setQueryData: vi.fn(),
  getQueryData: vi.fn(),
  invalidateQueries: vi.fn(),
  hostForm: undefined as FormHTMLAttributes<HTMLFormElement> | undefined,
  hostInput: undefined as InputHTMLAttributes<HTMLInputElement> | undefined,
  claimConfirm: undefined as ConfirmProps | undefined,
  confirmCancel: undefined as (() => void) | undefined,
  cancelConfirm: undefined as ConfirmProps | undefined,
  rebuildConfirm: undefined as ConfirmProps | undefined,
  recoverConfirm: undefined as ConfirmProps | undefined,
  purchaseConfirm: undefined as ConfirmProps | undefined,
  queries: [] as Array<{
    queryKey: readonly unknown[]
    enabled?: boolean
    queryFn: (context: { signal: AbortSignal }) => Promise<unknown>
  }>,
  /** 每个查询键最近一次渲染时是否启用。 */
  enabled: {} as Record<string, boolean>,
  buttons: [] as ButtonHTMLAttributes<HTMLButtonElement>[],
  commerce: undefined as Parameters<typeof CragCommerce>[0] | undefined,
}))

// Capture the host form handlers without a browser DOM.
function captureHostControls<Rest extends unknown[], Result>(
  jsx: (type: ElementType, props: unknown, ...rest: Rest) => Result
) {
  return (type: ElementType, props: unknown, ...rest: Rest) => {
    if (type === 'form') {
      const form = props as FormHTMLAttributes<HTMLFormElement>
      if (form['aria-label'] === '取回或恢复订阅') state.hostForm = form
    } else if (type === 'button') {
      // 分段选择、产品卡、折叠行和工具列表用的是原生按钮；下面 mock 的 Button 不带
      // onClick，不会重复记录。
      const button = props as ButtonHTMLAttributes<HTMLButtonElement>
      if (button.onClick) state.buttons.push(button)
    } else if (type === 'input') {
      const input = props as InputHTMLAttributes<HTMLInputElement>
      if (
        input['aria-describedby'] === 'crag-host-redeem-code-help' ||
        input['aria-describedby'] === 'gemini-host-redeem-code-help'
      )
        state.hostInput = input
    }
    return jsx(type, props, ...rest)
  }
}

vi.mock('react/jsx-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof JsxRuntime>()
  return {
    ...actual,
    jsx: captureHostControls(actual.jsx),
    jsxs: captureHostControls(actual.jsxs),
  }
})
vi.mock('react/jsx-dev-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof JsxDevRuntime>()
  return { ...actual, jsxDEV: captureHostControls(actual.jsxDEV) }
})

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    Suspense: ({ children }: { children: ReactNode }) => <>{children}</>,
    lazy: (loader: () => Promise<{ default: unknown }>) => {
      let Loaded: ((props: Record<string, unknown>) => ReactNode) | undefined
      void loader().then((mod) => {
        Loaded = mod.default as typeof Loaded
      })
      return (props: Record<string, unknown>) =>
        Loaded ? <Loaded {...props} /> : null
    },
    useState: (initial: unknown) => {
      const index = state.cursor++
      const existing = state.values[index]
      const incompatible =
        index >= 30 &&
        initial !== undefined &&
        existing !== undefined &&
        (Array.isArray(initial) !== Array.isArray(existing) ||
          typeof existing !== typeof initial)
      if (index >= state.values.length || incompatible)
        state.values[index] = initial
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
    useEffect: vi.fn(),
  }
})
vi.mock('@tanstack/react-query', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@tanstack/react-query')>()),
  useQueryClient: () => ({
    setQueryData: state.setQueryData,
    getQueryData: state.getQueryData,
    invalidateQueries: state.invalidateQueries,
  }),
  useQuery: (options: {
    queryKey: readonly unknown[]
    enabled?: boolean
    initialData?: unknown
  }) => {
    state.enabled[options.queryKey.join('/')] = options.enabled !== false
    if (options.queryKey.includes('me'))
      return {
        data: state.authenticated
          ? { user: state.user, role: state.role }
          : undefined,
        isError: !state.authenticated && !state.loading,
        error:
          !state.authenticated && !state.loading ? state.meError : undefined,
        isLoading: state.loading,
        refetch: state.meRefetch,
      }
    if (options.queryKey.includes('activation-targets')) {
      state.queries.push(options as (typeof state.queries)[number])
      return { refetch: vi.fn(), ...state.targetResult }
    }
    if (options.queryKey[0] === 'crag-host-subscription')
      return {
        data: options.enabled === false ? undefined : state.hostStatus,
        refetch: state.hostRefetch,
      }
    if (
      options.queryKey.join('/') ===
      'panel/gemini-environments/crag-subscription'
    )
      return {
        data: options.enabled === false ? undefined : state.geminiHostStatus,
        isError: false,
        isFetching: false,
        refetch: vi.fn(),
      }
    if (options.queryKey.join('/') === 'panel/crag-shop/slots')
      return {
        refetch: vi.fn(),
        ...(options.enabled === false ? {} : state.slots),
      }
    if (options.queryKey.join('/') === 'panel/cluster/local')
      return {
        data: options.enabled === false ? undefined : state.clusterLocal,
        isError: false,
        isFetching: false,
        refetch: vi.fn(),
      }
    return {
      data: options.initialData,
      isError: false,
      isFetching: false,
      refetch: vi.fn(),
    }
  },
}))
vi.mock('@tanstack/react-router', () => ({
  Link: ({ children, to }: { children: ReactNode; to: string }) => (
    <a href={to}>{children}</a>
  ),
}))
vi.mock('@/components/confirm-dialog', () => ({
  ConfirmDialog: (props: ConfirmProps) => {
    if (props.title === '启用本机槽位回收？') state.upgradeConfirm = props
    if (props.title === '使用当前发行包恢复原兑换？')
      state.recoveryConfirm = props
    if (props.title === '取消这笔订单？') {
      state.cancelConfirm = props
      if (props.open) state.confirmCancel = props.handleConfirm
    }
    if (
      props.title === '重建本机设备标识？' ||
      props.title === '重建 CRAG Gemini 设备标识？'
    )
      state.rebuildConfirm = props
    if (props.title === '用订单号找回订单') state.recoverConfirm = props
    if (props.title === '确认购买订阅') state.purchaseConfirm = props
    if (props.title === '确认取回这笔订单？') state.claimConfirm = props
    return null
  },
}))
vi.mock('@/components/ui/button', () => ({
  Button: (props: ButtonHTMLAttributes<HTMLButtonElement>) => {
    state.buttons.push(props)
    return <button disabled={props.disabled}>{props.children}</button>
  },
}))
vi.mock('@/lib/api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/api')>()),
  api: vi.fn(),
  cragDeviceApi: vi.fn(),
}))
vi.mock('./crag-commerce', async (importOriginal) => ({
  ...(await importOriginal<typeof import('./crag-commerce')>()),
  CragCommerce: (props: Parameters<typeof CragCommerce>[0]) => {
    state.commerce = props
    return <div aria-label='报价组件' />
  },
}))

const plan = {
  sku: 'quarter',
  term: '3m',
  amount_minor: 600,
  slot_limit: 2,
  name: '发布套餐',
}
const catalog = { plans: [plan], payment_methods: ['alipay'] }
const rules = {
  unit_amount_minor: 100,
  max_amount_minor: 999900,
  max_slots: 10,
  max_months: 12,
  custom_enabled: false,
}
const order = {
  ...plan,
  order_id: 'order-1',
  request_id: 'request-1',
  created_at: 1700000000,
  payment_method: 'alipay',
  status: 'fulfilled',
}

function render(device = false) {
  state.cursor = 0
  state.refCursor = 0
  state.buttons = []
  state.queries = []
  state.enabled = {}
  state.commerce = undefined
  state.hostForm = undefined
  state.hostInput = undefined
  state.claimConfirm = undefined
  state.upgradeConfirm = undefined
  state.recoveryConfirm = undefined
  state.confirmCancel = undefined
  state.cancelConfirm = undefined
  state.rebuildConfirm = undefined
  state.recoverConfirm = undefined
  state.purchaseConfirm = undefined
  return renderToStaticMarkup(
    device ? <CragDevicePurchasePage /> : <CragSubscriptionPage />
  )
}

function textOf(node: unknown): string {
  if (typeof node === 'string' || typeof node === 'number') return String(node)
  if (Array.isArray(node)) return node.map(textOf).join('')
  if (node && typeof node === 'object' && 'props' in node) {
    return textOf((node as { props?: { children?: unknown } }).props?.children)
  }
  return ''
}

function findInputProps(
  node: unknown
): { onChange?: (event: unknown) => void } | undefined {
  if (!node || typeof node !== 'object') return undefined
  if (Array.isArray(node)) {
    for (const item of node) {
      const found = findInputProps(item)
      if (found) return found
    }
    return undefined
  }
  const el = node as { props?: Record<string, unknown> }
  if (el.props?.id === 'crag-recover-order-id') {
    return el.props as { onChange?: (event: unknown) => void }
  }
  return el.props?.children ? findInputProps(el.props.children) : undefined
}

/** useState 的顺序下标，见 ShopOrders。 */
const FOLDS = 25
const TOOL = 29

/** 直接打开「高级工具」里的某一项。 */
function openTool(tool: ShopTool) {
  state.values[TOOL] = tool
}

function chooseProduct(product: string) {
  const button = state.buttons.find(
    (button) =>
      (button as Record<string, unknown>)['data-product-choice'] === product
  )
  expect(button).toBeDefined()
  button?.onClick?.({} as never)
}

/** 有多种支付方式时先选一种，再点付款按钮。 */
function payWith(label: string) {
  const method = state.buttons.find((button) => button.children === label)
  if (method) {
    method.onClick?.({} as never)
    render()
  }
  click(`${label}付款`)
}

/** 摘要里的槽位总数。 */
const capacity = (value: number) =>
  new RegExp(`当前 <b[^>]*>${value}</b> 个执行位`)

const historyOf = (html: string) =>
  html.slice(html.indexOf('id="crag-order-history"'))

const refreshedHost = [{ queryKey: ['crag-host-subscription'] }]
const refreshedSlots = [{ queryKey: ['panel', 'crag-shop', 'slots'] }]

function click(label: string) {
  const button = state.buttons.find(
    (button) => textOf(button.children).trim() === label
  )
  expect(button).toBeDefined()
  button?.onClick?.({} as never)
}

function confirmPurchase() {
  render()
  expect(state.purchaseConfirm?.open).toBe(true)
  state.purchaseConfirm?.handleConfirm?.()
}

function fillHostCode(value: string) {
  expect(state.hostInput).toBeDefined()
  state.hostInput?.onChange?.({ target: { value } } as never)
  return render()
}

function submitHostCode() {
  expect(state.hostForm).toBeDefined()
  state.hostForm?.onSubmit?.({ preventDefault: vi.fn() } as never)
}

async function settle() {
  await Promise.resolve()
  await Promise.resolve()
  await Promise.resolve()
  await Promise.resolve()
}

afterEach(() => {
  vi.unstubAllGlobals()
  vi.useRealTimers()
})

beforeEach(async () => {
  await vi.dynamicImportSettled()
  vi.mocked(useEffect).mockClear()
  state.role = 'admin'
  state.user = 'alice'
  state.authenticated = true
  state.loading = false
  state.meError = undefined
  state.meRefetch.mockReset()
  state.refs = []
  state.hostStatus = undefined
  state.geminiHostStatus = undefined
  state.slots = {}
  state.hostRefetch.mockReset()
  state.hostRefetch.mockResolvedValue(undefined)
  state.setQueryData.mockReset()
  state.setQueryData.mockImplementation((_key, data: CragHostStatus) => {
    state.hostStatus = data
  })
  state.getQueryData.mockReset()
  state.invalidateQueries.mockReset()
  state.targetResult = {
    data: { targets: [{ vm_id: 'vm-a' }] },
    isError: false,
    isFetching: false,
  }
  state.values = [
    [],
    { status: 'ready', data: catalog },
    0,
    [],
    0,
    null,
    [],
    false,
    false,
    0,
    'quarter',
    false,
    '',
    '',
    undefined,
    undefined,
    '',
    {},
    '',
    false,
    '',
    undefined,
    '',
    null,
    '',
    // 多数用例要看折叠区里的内容，默认收起的首屏单独测。
    { detail: true, orders: true },
    undefined,
    undefined,
    false,
    undefined,
  ]
  vi.mocked(api).mockReset()
  vi.mocked(cragDeviceApi).mockReset()
  vi.mocked(api).mockResolvedValue({ ...order, status: 'paid' })
})

describe('CRAG buyer presentation and activation wire', () => {
  it('keeps the subscription voucher form when the catalogue is down', () => {
    state.values[1] = { status: 'error' }
    openTool('voucher')
    const html = render()
    expect(html).toContain('暂时读不到可售套餐')
    expect(html).toContain('已有订阅不受影响')
    expect(html).toContain('aria-label="取回或恢复订阅"')
    expect(html).toContain('取回到本机')
    expect(html).not.toContain('手动激活')
    expect(html).not.toContain('CRAG 激活码')
    expect(api).not.toHaveBeenCalled()
  })

  it('opens the matching fold and scrolls to it when a summary shortcut is used', () => {
    state.values[FOLDS] = {}
    state.hostStatus = {
      state: 'active',
      ready: true,
      slot_limit: 2,
      credential_recovery: 'host_id_collision',
    }
    const section = { focus: vi.fn(), scrollIntoView: vi.fn() }
    const getElementById = vi.fn(() => section)
    vi.stubGlobal('document', { getElementById })
    vi.stubGlobal('requestAnimationFrame', (run: () => void) => run())
    expect(render()).not.toContain('id="crag-tool"')
    click('去处理')
    expect(getElementById).toHaveBeenCalledExactlyOnceWith('crag-tool')
    expect(section.focus).toHaveBeenCalledExactlyOnceWith({
      preventScroll: true,
    })
    expect(section.scrollIntoView).toHaveBeenCalledExactlyOnceWith({
      block: 'start',
    })
    const html = render()
    expect(html).toContain('id="crag-tool"')
    expect(html).toContain('重建本机标识')
  })

  it('links the Telegram group from both purchase pages', () => {
    for (const device of [false, true]) {
      const page = render(device)
      expect(page).toContain('href="https://t.me/vm2api"')
      expect(page).toContain('TG 群')
      expect(page).toContain('Telegram 群 @vm2api')
    }
  })

  it('shows device orders and applies the paid entitlement without a panel login or a voucher', async () => {
    state.authenticated = false
    state.values[3] = [{ ...order, activation: { state: 'ready_to_apply' } }]
    vi.mocked(cragDeviceApi).mockResolvedValue({
      ...order,
      activation: { state: 'active' },
    })
    const page = render(true)
    expect(page).toContain('免登录购买')
    expect(page).toContain('收起订单')
    expect(page).not.toContain('领取兑换码')
    expect(page).not.toContain('手动激活')
    click('应用到本机')
    await settle()
    expect(cragDeviceApi).toHaveBeenCalledExactlyOnceWith(
      '/orders/order-1/apply',
      expect.objectContaining({
        method: 'POST',
        body: '{}',
        signal: expect.any(AbortSignal),
      })
    )
    expect(api).not.toHaveBeenCalled()
    expect(render(true)).toContain('额度已加入这台服务器')
    expect(render(true)).toContain('请由管理员在面板里查看槽位')
    expect(state.invalidateQueries).toHaveBeenCalledWith({
      queryKey: ['crag-host-subscription'],
    })
  })

  it('shows applying beside the order and rejects repeated clicks while the request is pending', async () => {
    state.values[3] = [{ ...order, activation: { state: 'ready_to_apply' } }]
    let finish: (value: unknown) => void = () => undefined
    vi.mocked(cragDeviceApi).mockImplementation(
      () =>
        new Promise((resolve) => {
          finish = resolve
        })
    )
    render(true)
    click('应用到本机')
    click('应用到本机')
    expect(cragDeviceApi).toHaveBeenCalledTimes(1)
    const html = render(true)
    expect(html).toContain('正在应用…')
    expect(html).toContain('正在将订阅额度充入此服务器')
    expect(
      state.buttons.find((button) => button.children === '正在应用…')?.disabled
    ).toBe(true)
    finish({ ...order, activation: { state: 'active' } })
    await settle()
  })

  it('offers recovery by order id and explains why this browser may list nothing', async () => {
    // An order bought in another browser leaves this listing empty, and the old copy read
    // like "you never ordered anything" — so a paid order looked lost instead of findable.
    state.values[3] = []
    const empty = render(true)
    expect(empty).toContain('这个浏览器没有订单记录')
    expect(empty).toContain('已付款的订单不会丢')
    expect(empty).toContain('找回订单')
    // A panel buyer's orders are owned by the account, so recovery is not theirs to use.
    expect(render(false)).not.toContain('找回订单')

    render(true)
    click('找回订单')
    render(true)
    expect(state.recoverConfirm?.open).toBe(true)
    // A malformed id is refused before the request: the server could only answer 404,
    // which reads as "no such order" and would send the buyer looking for a lost order.
    expect(state.recoverConfirm?.disabled).toBe(true)

    const id = '6945109e-80be-4d23-9793-68ba195765ce'
    const field = findInputProps(state.recoverConfirm?.children)
    field?.onChange?.({ target: { value: id } })
    render(true)
    expect(state.recoverConfirm?.disabled).toBe(false)

    vi.mocked(cragDeviceApi).mockResolvedValue({ ...order, order_id: id })
    state.recoverConfirm?.handleConfirm?.()
    await settle()
    expect(cragDeviceApi).toHaveBeenCalledWith(
      `/orders/${id}/recover`,
      expect.objectContaining({ method: 'POST' })
    )
  })

  it('says which recovery failure is worth acting on when one order id is already held', async () => {
    const id = '6945109e-80be-4d23-9793-68ba195765ce'
    state.values[3] = []
    render(true)
    click('找回订单')
    render(true)
    const field = findInputProps(state.recoverConfirm?.children)
    field?.onChange?.({ target: { value: id } })
    render(true)
    vi.mocked(cragDeviceApi).mockRejectedValue(
      new ApiError('refused', 409, { code: 'shop_order_recover_conflict' })
    )
    state.recoverConfirm?.handleConfirm?.()
    await settle()
    // The UNIQUE(owner, request_id) collision is the one recovery refusal left, and
    // retrying in this browser never clears it — the actionable part is saying so.
    render(true)
    expect(renderToStaticMarkup(state.recoverConfirm?.children)).toContain(
      '本浏览器已有一笔来自同一次结账的订单'
    )
  })

  it('keeps a safe actionable package error beside its order, including the authority request id', async () => {
    state.values[3] = [{ ...order, activation: { state: 'ready_to_apply' } }]
    const id = '6945109e-80be-4d23-9793-68ba195765ce'
    vi.mocked(cragDeviceApi).mockRejectedValue(
      new ApiError('private supplier payload', 409, {
        code: 'crag_subscription_host_package_changed',
        details: { authority_request_id: id },
      })
    )
    render(true)
    click('应用到本机')
    await settle()
    const html = render(true)
    const history = html.slice(html.indexOf('id="crag-order-history"'))
    expect(history).toContain('role="alert"')
    expect(history).toContain('另一版 CRAG 发行包')
    expect(history).toContain(id)
    expect(history).toContain('href="/crag-subscription"')
    expect(history).toContain('核对原订单')
    expect(html).not.toContain('private supplier payload')
    expect(cragDeviceApi).toHaveBeenCalledTimes(1)
  })

  it('confirms a lost application response by reading the same order without repeating the POST', async () => {
    state.values[3] = [{ ...order, activation: { state: 'ready_to_apply' } }]
    vi.mocked(cragDeviceApi)
      .mockRejectedValueOnce(new TypeError('network lost'))
      .mockResolvedValueOnce({ ...order, activation: { state: 'active' } })
    render(true)
    click('应用到本机')
    await settle()
    await settle()
    expect(cragDeviceApi).toHaveBeenCalledTimes(2)
    expect(cragDeviceApi).toHaveBeenNthCalledWith(
      2,
      '/orders/order-1',
      expect.objectContaining({ signal: expect.any(AbortSignal) })
    )
    expect(render(true)).toContain('额度已加入这台服务器')
    expect(render(true)).not.toContain('未能确认本机订阅到账')
  })

  it.each([
    ['crag_subscription_invalid_redemption_receipt', '兑换确认记录未通过校验'],
    ['host_redeem_conflict', '使用券与本机订阅不匹配'],
    ['redeem_unavailable', '授权服务未接受原订单的使用券'],
    ['shop_redemption_changed', '同一订单返回了不同的使用券'],
  ])(
    'explains application error %s beside the original order',
    async (code, expected) => {
      state.values[3] = [{ ...order, activation: { state: 'ready_to_apply' } }]
      vi.mocked(cragDeviceApi).mockRejectedValue(
        new ApiError('private supplier payload', 409, code)
      )
      render(true)
      click('应用到本机')
      await settle()
      const html = render(true)
      const history = html.slice(html.indexOf('id="crag-order-history"'))
      expect(history).toContain(expected)
      expect(history).toContain('重新购买')
      expect(history).not.toContain('private supplier payload')
      expect(cragDeviceApi).toHaveBeenCalledTimes(1)
    }
  )

  it.each(['error', 'unconfirmed'] as const)(
    'hides obsolete %s feedback when refreshed history confirms the order is active',
    async (status) => {
      state.values[3] = [{ ...order, activation: { state: 'ready_to_apply' } }]
      vi.mocked(cragDeviceApi).mockRejectedValue(
        status === 'error'
          ? new ApiError(
              'package changed',
              409,
              'crag_subscription_host_package_changed'
            )
          : new TypeError('network lost')
      )
      render(true)
      click('应用到本机')
      await settle()
      await settle()
      expect(render(true)).toContain('核对原订单')
      click('刷新订单')
      // The existing SSR harness does not run effects. Supply the confirmed list
      // response here, as the history fetch or successful host recovery would.
      state.values[3] = [{ ...order, activation: { state: 'active' } }]
      const html = render(true)
      expect(html).toContain('额度已到账')
      expect(html).not.toContain('本订单应用结果')
      expect(html).not.toContain('核对原订单')
      expect(html).not.toContain('另一版 CRAG 发行包')
      expect(html).not.toContain('未能确认本机订阅到账')
    }
  )

  it('times out an application, then preserves an unconfirmed result until the original order confirms it', async () => {
    state.values[3] = [{ ...order, activation: { state: 'ready_to_apply' } }]
    vi.mocked(cragDeviceApi)
      .mockImplementationOnce(
        (_path, opts) =>
          new Promise((_resolve, reject) => {
            const signal = opts?.signal
            signal?.addEventListener('abort', () => reject(signal.reason))
          })
      )
      .mockRejectedValueOnce(new TypeError('offline'))
    render(true)
    const nativeTimeout = AbortSignal.timeout
    const timeout = vi
      .spyOn(AbortSignal, 'timeout')
      .mockImplementationOnce(() => nativeTimeout(1))
    try {
      click('应用到本机')
      expect(timeout).toHaveBeenCalledWith(15_000)
    } finally {
      timeout.mockRestore()
    }
    await vi.waitFor(() => {
      expect(render(true)).toContain('未能确认本机订阅到账')
    })
    const html = render(true)
    expect(html).toContain('核对原订单')
    expect(html).not.toContain('额度已加入这台服务器')
    vi.mocked(cragDeviceApi).mockResolvedValueOnce({
      ...order,
      activation: { state: 'active' },
    })
    click('核对原订单')
    await settle()
    await settle()
    expect(
      vi
        .mocked(cragDeviceApi)
        .mock.calls.filter(([, opts]) => opts?.method === 'POST')
    ).toHaveLength(1)
    expect(render(true)).toContain('额度已加入这台服务器')
  })

  it('explains an unverifiable receipt when history reconciliation fails closed', async () => {
    vi.mocked(cragDeviceApi).mockRejectedValue(
      new ApiError(
        'private supplier path',
        409,
        'crag_subscription_invalid_redemption_receipt'
      )
    )
    render(true)
    // Run the history loading effect in the otherwise static render harness.
    const effects = vi.mocked(useEffect).mock.calls
    const cleanup = effects[2]?.[0]()
    await settle()
    const html = render(true)
    expect(html).toContain('兑换确认记录未通过校验')
    expect(html).toContain('核对原订单和订阅数据')
    expect(html).not.toContain('private supplier path')
    expect(cragDeviceApi).toHaveBeenCalledExactlyOnceWith(
      '/orders?offset=0',
      expect.objectContaining({ signal: expect.any(AbortSignal) })
    )
    if (typeof cleanup === 'function') cleanup()
  })

  it('does not accept a different order response as proof of redemption', async () => {
    state.values[3] = [{ ...order, activation: { state: 'ready_to_apply' } }]
    vi.mocked(cragDeviceApi).mockResolvedValue({
      ...order,
      order_id: 'different-order',
      activation: { state: 'active' },
    })
    render(true)
    click('应用到本机')
    await settle()
    await settle()
    const html = render(true)
    expect(html).not.toContain('额度已加入这台服务器')
    expect(html).toContain('未能确认本机订阅到账')
    expect(state.invalidateQueries).not.toHaveBeenCalled()
  })

  it('requires explicit confirmation before recovering the original voucher with the current package', async () => {
    state.hostStatus = { state: 'sync_pending', ready: false }
    openTool('voucher')
    vi.mocked(api).mockRejectedValueOnce(
      new ApiError(
        'package changed',
        409,
        'crag_subscription_host_package_changed'
      )
    )
    render()
    click('继续同步')
    await settle()
    expect(render()).toContain('使用当前发行包恢复原兑换')
    click('使用当前发行包恢复原兑换')
    render()
    expect(state.recoveryConfirm?.open).toBe(true)
    expect(api).toHaveBeenCalledTimes(1)
    vi.mocked(api).mockResolvedValueOnce({
      state: 'active',
      ready: true,
      slot_limit: 1,
    })
    state.recoveryConfirm?.handleConfirm?.()
    await settle()
    expect(api).toHaveBeenLastCalledWith(
      '/api/panel/crag-subscription/recover',
      {
        method: 'POST',
        body: JSON.stringify({ use_current_package: true }),
      }
    )
    expect(render()).toContain('订阅状态已同步')
    expect(render()).not.toContain('使用当前发行包恢复原兑换')
    expect(state.values[9]).toBe(1)
  })

  it('shows the slot probe failure without hiding the signed entitlement', () => {
    for (const [status, label] of [
      ['active', '订阅有效'],
      ['expired', '已到期'],
    ] as const) {
      state.hostStatus = {
        state: status,
        ready: false,
        target_probe_failed: true,
      }
      openTool('status')
      const html = render()
      expect(html).toContain(label)
      expect(html).toContain('探测失败')
      expect(html).toContain('刷新本机订阅」重试探测')
      expect(html).not.toContain('当前没有可绑定的 CRAG 槽位')
    }
  })

  it('shows only the shared remaining capacity, not separate per-license counts', () => {
    state.hostStatus = {
      state: 'active',
      ready: false,
      // state=active 意味着有 claims，真实 API 必带 slot_limit
      // （crag-subscription.mjs 的 `...(claims && { slot_limit })`）。
      slot_limit: 2,
      available_seats: 1,
      activated_slots: [
        { vm_id: 'vm-licensed', scope: 'device', expires_at: 1_900_000_000 },
      ],
    }
    openTool('status')
    const html = render()
    // 这份响应只有绑定数据、没有运行态，所以摘要不写运行数，明细写待核对 ——
    // 真值只认真正运行中的 CRAG 内核，不从绑定数反推。
    expect(html).toMatch(capacity(2))
    expect(html).not.toMatch(/运行中 <b/)
    expect(html).toMatch(/运行中 \/ 还可运行<\/dt><dd[^>]*>待核对/)
    expect(html).toContain('诊断信息（原始状态数据）')
    expect(html).toContain('vm-licensed')
    expect(html).not.toContain('以下 KVM 槽')
  })

  it('lists KVM slots whose guest license is not in sync with the host', () => {
    state.hostStatus = {
      state: 'active',
      ready: true,
      slot_limit: 8,
      kvm_sync_pending: [
        {
          vm_id: 'vm-a',
          state: 'failed',
          code: 'crag_subscription_projection_failed',
        },
      ],
    }
    const html = render()
    expect(html).toContain('以下 KVM 槽里的授权还没和本机订阅同步')
    expect(html).toContain('vm-a')
    expect(html).toContain('同步失败，自动重试中')
    expect(html).toContain('crag_subscription_projection_failed')
  })

  it('redeems a trimmed host code without a ready slot or checkout target', async () => {
    state.hostStatus = { state: 'unredeemed', ready: false }
    state.targetResult = { data: { targets: [] } }
    const active: CragHostStatus = {
      state: 'active',
      ready: false,
      slot_limit: 2,
      used_slots: 0,
      available_slots: 2,
      available_seats: 2,
    }
    vi.mocked(api).mockResolvedValueOnce(active)

    openTool('voucher')
    const html = render()
    expect(html).toContain('还没有执行位（槽位）')
    expect(html).toContain('支持付款订单号')
    fillHostCode('   ')
    expect(
      state.buttons.find((button) => button.children === '取回到本机')?.disabled
    ).toBe(true)
    submitHostCode()
    expect(api).not.toHaveBeenCalled()

    const code = `CRAGR1.${'a'.repeat(43)}`
    fillHostCode(` ${code} `)
    expect(state.hostInput?.type).toBe('text')
    expect((state.hostInput as Record<string, unknown>)['data-masked']).toBe(
      'true'
    )
    expect(state.hostInput?.className).toContain('masked-input')
    expect(state.hostInput?.autoComplete).toBe('chrome-off')
    expect(
      state.buttons.find((button) => button.children === '取回到本机')?.disabled
    ).toBe(false)
    submitHostCode()
    submitHostCode()
    expect(api).toHaveBeenCalledExactlyOnceWith(
      '/api/panel/crag-subscription/redeem',
      { method: 'POST', body: JSON.stringify({ redemption_code: code }) }
    )
    expect(render()).toContain('正在兑换…')
    expect(state.hostInput?.disabled).toBe(true)

    await settle()
    const updated = render()
    expect(updated).toContain('额度已充入本机')
    expect(updated).toContain('cli-node 槽不会动')
    expect(updated).toMatch(capacity(2))
    expect(updated).not.toMatch(/运行中 <b/)
    expect(updated).not.toContain(code)
    expect(state.hostInput?.value).toBe('')
    expect(state.setQueryData).toHaveBeenCalledExactlyOnceWith(
      ['crag-host-subscription'],
      active
    )
    expect(state.invalidateQueries.mock.calls).toEqual([
      refreshedSlots,
      refreshedHost,
    ])
  })

  it('keeps deleted H1 bindings pending until an explicit upgrade refresh confirms capacity', async () => {
    state.hostStatus = {
      state: 'active',
      ready: true,
      reclaim_supported: false,
      upgrade_available: true,
      slot_limit: 1,
      available_seats: 0,
      reclaim_pending_count: 1,
    }
    state.hostRefetch.mockImplementationOnce(async () => {
      state.hostStatus = {
        ...state.hostStatus!,
        reclaim_supported: true,
        upgrade_available: false,
        available_seats: 1,
        reclaim_pending_count: 0,
      }
    })
    openTool('reclaim')
    const pending = render()
    expect(pending).toMatch(capacity(1))
    expect(pending).toContain('旧订阅的已删除绑定待启用槽位回收')
    expect(pending).not.toContain('继续同步')
    expect(api).not.toHaveBeenCalled()
    click('启用槽位回收')
    render()
    expect(state.upgradeConfirm?.open).toBe(true)
    state.upgradeConfirm?.handleConfirm?.()
    await settle()
    expect(api).toHaveBeenCalledExactlyOnceWith(
      '/api/panel/crag-subscription/upgrade',
      { method: 'POST', body: '{}' }
    )
    expect(state.hostRefetch).toHaveBeenCalledTimes(1)
    const updated = render()
    expect(updated).toMatch(capacity(1))
    expect(updated).toContain('会立即让出槽位，不需要手动处理')
    expect(updated).not.toContain('旧订阅的已删除绑定')
  })

  it('can recover confirmed deletion records on an active H2 subscription without redeeming again', async () => {
    state.hostStatus = {
      state: 'active',
      ready: true,
      reclaim_supported: true,
      slot_limit: 1,
      available_seats: 0,
      reclaim_pending_count: 1,
    }
    vi.mocked(api).mockResolvedValueOnce({
      ...state.hostStatus,
      available_seats: 1,
      reclaim_pending_count: 0,
    })
    openTool('voucher')
    expect(render()).toContain('继续同步')
    expect(state.hostInput).toBeDefined()
    click('继续同步')
    await settle()
    expect(api).toHaveBeenCalledExactlyOnceWith(
      '/api/panel/crag-subscription/recover',
      { method: 'POST', body: '{}' }
    )
    const updated = render()
    expect(updated).toMatch(capacity(1))
    expect(updated).not.toContain('继续同步')
    expect(updated).toContain('订阅状态已同步')
    expect(state.invalidateQueries.mock.calls).toEqual([
      refreshedSlots,
      refreshedHost,
    ])
  })

  it('does not describe a successful H1 sync as reclaiming deleted bindings', async () => {
    state.hostStatus = {
      state: 'sync_pending',
      ready: true,
      reclaim_supported: false,
      reclaim_pending_count: 1,
    }
    vi.mocked(api).mockResolvedValueOnce({
      ...state.hostStatus,
      state: 'active',
      slot_limit: 1,
      available_seats: 0,
    })
    openTool('voucher')
    render()
    click('继续同步')
    await settle()
    const updated = render()
    expect(updated).toContain('仍有绑定待回收确认')
    expect(updated).toMatch(capacity(1))
    expect(updated).not.toContain('订阅状态已同步')
  })

  it.each([
    ['crag_subscription_invalid_request', '输入格式不正确'],
    ['crag_subscription_origin_denied', '当前页面来源校验未通过'],
    ['redeem_unavailable', '这张兑换码无效、已过期或已被使用'],
    ['host_redeem_conflict', '这张兑换码已经绑定在另一台机器上了'],
    ['crag_subscription_host_package_unready', '本机还没有安装可用的'],
    ['unknown', '暂时未能确认取回结果，你的订单和额度都没有丢'],
  ])(
    'keeps the code for retry and reports a safe error for %s',
    async (error, message) => {
      vi.mocked(api).mockRejectedValueOnce(
        new ApiError('private response', 409, error)
      )
      openTool('voucher')
      render()
      const code = `CRAGR1.${'b'.repeat(43)}`
      fillHostCode(code)
      submitHostCode()
      await settle()
      const html = render()
      expect(html).toMatch(/role="alert"[^>]*>/)
      expect(html).toContain(message)
      expect(html).toContain('查看错误详情')
      expect(html).not.toContain('private response')
      expect(state.hostInput?.value).toBe(code)
      expect(state.hostInput?.disabled).toBe(false)
      expect(state.setQueryData).not.toHaveBeenCalled()
      expect(state.invalidateQueries).toHaveBeenCalledExactlyOnceWith({
        queryKey: ['crag-host-subscription'],
      })
    }
  )

  it('auto-detects CRAG Gemini CRAGR1 vouchers when Claude redemption returns redeem_unavailable', async () => {
    const code = `CRAGR1.${'g'.repeat(43)}`
    vi.mocked(api)
      .mockRejectedValueOnce(
        new ApiError('not a claude code', 404, 'redeem_unavailable')
      )
      .mockResolvedValueOnce({
        active: true,
        slot_limit: 10,
        used_slots: 0,
        available_slots: 10,
      })

    openTool('voucher')
    render()
    fillHostCode(code)
    submitHostCode()
    await settle()

    expect(api).toHaveBeenNthCalledWith(
      1,
      '/api/panel/crag-subscription/redeem',
      {
        method: 'POST',
        body: JSON.stringify({ redemption_code: code }),
      }
    )
    expect(api).toHaveBeenNthCalledWith(
      2,
      '/api/panel/gemini/crag-subscription/redeem',
      {
        method: 'POST',
        body: JSON.stringify({ redemption_code: code }),
      }
    )
    const html = render()
    expect(html).toContain('已自动识别为 CRAG Gemini 兑换码')
    expect(html).toContain('共 10 个槽位，空闲 10 个')
    expect(html).not.toContain(code)
    expect(state.hostInput?.value).toBe('')
    expect(state.setQueryData).not.toHaveBeenCalled()
    expect(state.invalidateQueries).toHaveBeenCalledExactlyOnceWith({
      queryKey: ['panel', 'gemini-environments'],
    })
  })

  it('auto-detects CRAG Gemini CRAGR1 vouchers even when Claude package is unready', async () => {
    const code = `CRAGR1.${'h'.repeat(43)}`
    vi.mocked(api)
      .mockRejectedValueOnce(
        new ApiError(
          'no claude pkg',
          409,
          'crag_subscription_host_package_unready'
        )
      )
      .mockResolvedValueOnce({
        active: true,
        slot_limit: 10,
        used_slots: 0,
        available_slots: 10,
      })

    openTool('voucher')
    render()
    fillHostCode(code)
    submitHostCode()
    await settle()

    expect(api).toHaveBeenCalledTimes(2)
    expect(render()).toContain('已自动识别为 CRAG Gemini 兑换码')
    expect(state.hostInput?.value).toBe('')
    expect(state.invalidateQueries).toHaveBeenCalledExactlyOnceWith({
      queryKey: ['panel', 'gemini-environments'],
    })
  })

  it('surfaces CRAG Gemini-specific error when fallback identifies a conflicting Gemini voucher', async () => {
    const code = `CRAGR1.${'k'.repeat(43)}`
    vi.mocked(api)
      .mockRejectedValueOnce(
        new ApiError('not claude', 404, 'redeem_unavailable')
      )
      .mockRejectedValueOnce(
        new ApiError(
          '该 CRAGR1 兑换码已绑定到其他宿主机。',
          409,
          'host_redeem_conflict'
        )
      )

    openTool('voucher')
    render()
    fillHostCode(code)
    submitHostCode()
    await settle()

    const html = render()
    expect(html).toContain('这张兑换码已经绑定在另一台机器上了')
    expect(state.hostInput?.value).toBe(code)
  })

  it('surfaces gemini_subscription_package_unready instead of masking it with Claude redeem_unavailable', async () => {
    const code = `CRAGR1.${'p'.repeat(43)}`
    vi.mocked(api)
      .mockRejectedValueOnce(
        new ApiError('not claude', 404, 'redeem_unavailable')
      )
      .mockRejectedValueOnce(
        new ApiError(
          'CRAGGemini 加密载荷或发行公钥未通过校验，请前往「设置 → Gemini 维护」修复后再试。',
          409,
          'gemini_subscription_package_unready'
        )
      )

    openTool('voucher')
    render()
    fillHostCode(code)
    submitHostCode()
    await settle()

    const html = render()
    expect(html).toContain('本机还没有安装可用的 CRAG Gemini 内核发行包')
    expect(html).not.toContain('此码不可用于本机订阅或已失效')
    expect(state.hostInput?.value).toBe(code)
  })

  it('does not try CRAG Gemini fallback when Claude already recognizes the voucher as conflicting', async () => {
    const code = `CRAGR1.${'m'.repeat(43)}`
    vi.mocked(api).mockRejectedValueOnce(
      new ApiError('claude conflict', 409, 'host_redeem_conflict')
    )

    openTool('voucher')
    render()
    fillHostCode(code)
    submitHostCode()
    await settle()

    expect(api).toHaveBeenCalledTimes(1)
    expect(render()).toContain('这张兑换码已经绑定在另一台机器上了')
  })

  it('falls back to CRAG Gemini redemption when Claude rejects with auth_forbidden', async () => {
    const code = `CRAGR1.${'q'.repeat(43)}`
    vi.mocked(api)
      .mockRejectedValueOnce(
        new ApiError('claude forbidden', 403, 'auth_forbidden')
      )
      .mockResolvedValueOnce({
        active: true,
        slot_limit: 10,
        used_slots: 0,
        available_slots: 10,
      })

    openTool('voucher')
    render()
    fillHostCode(code)
    submitHostCode()
    await settle()

    expect(api).toHaveBeenNthCalledWith(
      2,
      '/api/panel/gemini/crag-subscription/redeem',
      {
        method: 'POST',
        body: JSON.stringify({ redemption_code: code }),
      }
    )
    expect(render()).toContain('已自动识别为 CRAG Gemini 兑换码')
    expect(state.invalidateQueries).toHaveBeenCalledExactlyOnceWith({
      queryKey: ['panel', 'gemini-environments'],
    })
  })

  it('lets only admins recover a pending host sync without resubmitting a code', async () => {
    const pending = { state: 'sync_pending', ready: false } as const
    state.hostStatus = pending
    state.role = 'user'
    openTool('voucher')
    const buyer = render()
    expect(buyer).not.toContain('高级工具')
    expect(buyer).not.toContain('取回到本机')
    expect(buyer).not.toContain('继续同步')
    expect(api).not.toHaveBeenCalled()

    state.role = 'admin'
    vi.mocked(api).mockResolvedValueOnce(pending)
    expect(render()).not.toContain('取回到本机')
    click('继续同步')
    await settle()
    const waiting = render()
    expect(api).toHaveBeenCalledExactlyOnceWith(
      '/api/panel/crag-subscription/recover',
      { method: 'POST', body: '{}' }
    )
    expect(waiting).not.toContain('宿主机额度已更新')

    const active = { state: 'active', ready: false, slot_limit: 3 }
    vi.mocked(api).mockResolvedValueOnce(active)
    click('继续同步')
    await settle()
    const recovered = render()
    expect(recovered).toContain('订阅状态已同步')
    expect(recovered).not.toContain('继续同步')
    expect(recovered).toContain('取回到本机')
    expect(state.setQueryData).toHaveBeenLastCalledWith(
      ['crag-host-subscription'],
      active
    )
    expect(state.invalidateQueries.mock.calls).toEqual([
      refreshedHost,
      refreshedSlots,
      refreshedHost,
    ])
  })

  it('puts feedback above the buy panel, then slots, guide and orders in one fixed order', () => {
    state.values[12] = '付款反馈'
    state.values[13] = '订单错误'
    const html = render()
    const order = [
      '选择内核',
      '付款反馈',
      'aria-label="选择方案"',
      'aria-label="应付金额与付款"',
      'data-fold="detail"',
      'data-fold="slots"',
      'data-fold="guide"',
      'data-fold="orders"',
      'aria-label="高级工具"',
    ].map((text) => html.indexOf(text))
    expect(order).not.toContain(-1)
    expect(order).toEqual([...order].sort((a, b) => a - b))
    expect(html.indexOf('订单错误')).toBeLessThan(order[2])
    expect(html).toMatch(/<option value="" selected="">不指定，自动匹配/)
  })

  it('keeps the first screen to choosing, paying and one-line summaries until a fold is opened', () => {
    state.values[FOLDS] = {}
    state.values[3] = [order]
    state.hostStatus = {
      state: 'active',
      ready: true,
      slot_limit: 5,
      available_seats: 1,
    }
    state.slots = {
      data: {
        available_seats: 1,
        crag_matched: 3,
        crag_missing: 0,
        cli_node: 2,
        slots: [],
      },
    }
    const html = render()
    expect(html).toContain('知识产权')
    expect(html).toContain('发布套餐')
    expect(html).toContain('支付宝付款')
    expect(html).toMatch(capacity(5))
    expect(html).toMatch(/空闲 <b[^>]*>1<\/b> 个/)
    expect(html).not.toContain('cli-node 槽可切换')
    expect(html).toContain('1 笔订单')
    for (const hidden of [
      'id="crag-order-history"',
      '订单号 order-1',
      'aria-label="高级工具"',
      '套餐对比</caption>',
      '指定槽位（可选）',
      '怎么买，怎么激活',
      '每个槽的状态',
      '激活进度',
    ])
      expect(html).not.toContain(hidden)
    expect(html.match(/aria-expanded="false"/g)).toHaveLength(4)
    click('展开购买教程与计量说明')
    expect(render()).toContain('怎么买，怎么激活')
    expect(html).not.toMatch(/授权名额|CRAGGemini|[新老]用户/)
  })

  it('offers renewal only when this host already has a renewable plan', () => {
    const data = { ...catalog, commerce: rules }
    const renewable = {
      ...data,
      plans: [{ ...plan, renewable: true }],
    }
    const show = (value: typeof data, host?: CragHostStatus) => {
      state.values[1] = { status: 'ready', data: value }
      state.hostStatus = host
      render()
      return state.commerce?.allowRenewal
    }
    const active: CragHostStatus = {
      state: 'active',
      ready: true,
      sku: 'quarter',
    }
    expect(show(renewable, active)).toBe(true)
    expect(show(renewable, { ...active, state: 'expired' })).toBe(true)
    expect(show(data, active)).toBe(false)
    expect(show(renewable)).toBe(false)
    expect(show(renewable, { state: 'unredeemed', ready: false })).toBe(false)
    state.role = 'user'
    expect(show(renewable, active)).toBe(false)
  })

  it('renders presentation as plain text without rewriting historical snapshots', () => {
    state.values[1] = {
      status: 'ready',
      data: {
        ...catalog,
        plans: [{ ...plan, amount_minor: 999999 }],
        presentation: {
          title: '<b>标题</b>',
          description: '<script>说明</script>',
          plans_title: '已发布套餐',
          orders_title: '购买历史',
        },
      },
    }
    state.values[3] = [order]
    const html = render()
    expect(html).toContain('&lt;b&gt;标题&lt;/b&gt;')
    expect(html).toContain('&lt;script&gt;说明&lt;/script&gt;')
    expect(html).not.toContain('<script>')
    expect(html).toContain('已发布套餐')
    const history = historyOf(html)
    expect(history).toContain('购买历史')
    expect(history).toContain('¥6')
    expect(history).not.toContain('9,999')
    expect(history).toContain('领取兑换码')
    expect(history).toContain('如果这是以前的兑换码订单')
  })

  it('uses commerce for fixed plans when custom is disabled and keeps renewal metadata independent', () => {
    state.values[1] = {
      status: 'ready',
      data: {
        ...catalog,
        commerce: rules,
        revision: 4,
        presentation: { custom_title: '自选套餐' },
      },
    }
    render()
    expect(state.commerce?.rules.custom_enabled).toBe(false)
    expect(state.commerce?.sku).toBe('quarter')
    expect(state.commerce?.copy('custom_title')).toBe('自选套餐')
    expect(state.commerce?.catalogKey).toContain('"revision":4')
    state.commerce?.onOrder({ sku: 'quarter' }, 555, 'alipay')
    expect(api).not.toHaveBeenCalled()
    confirmPurchase()
    const body = JSON.parse(String(vi.mocked(api).mock.calls[0][1]?.body))
    expect(body.expected_amount_minor).toBe(555)
    expect(body.activation_target).toBeUndefined()
  })

  it('opens a purchase confirmation modal on payment click and creates no order if cancelled', () => {
    state.values[1] = {
      status: 'ready',
      data: { ...catalog, payment_methods: ['alipay', 'wxpay'] },
    }
    render()
    payWith('微信支付')
    expect(api).not.toHaveBeenCalled()
    render()
    expect(state.purchaseConfirm?.open).toBe(true)
    expect(state.purchaseConfirm?.confirmText).toBe('确认并前往付款')
    const modalHtml = renderToStaticMarkup(state.purchaseConfirm?.desc)
    expect(modalHtml).toMatch(/产品<\/dt><dd[^>]*>CRAG<\/dd>/)
    expect(modalHtml).toContain('发布套餐')
    expect(modalHtml).toContain('微信支付')
    expect(modalHtml).toContain('¥6')
    state.purchaseConfirm?.onOpenChange(false)
    render()
    expect(state.purchaseConfirm?.open).toBe(false)
    expect(api).not.toHaveBeenCalled()
  })

  it.each([
    ['支付宝', 'alipay'],
    ['微信支付', 'wxpay'],
  ])(
    'opens confirmation dialog first and posts the form to %s only after confirming',
    async (label, channel) => {
      state.values[1] = {
        status: 'ready',
        data: { ...catalog, payment_methods: ['alipay', 'wxpay'] },
      }
      const submit = vi.fn()
      const form = {
        append: vi.fn(),
        remove: vi.fn(),
        action: '',
        method: '',
        target: '',
      }
      const append = vi.fn()
      vi.stubGlobal('document', {
        body: { append },
        createElement: (tag: string) => (tag === 'form' ? form : {}),
      })
      vi.stubGlobal('HTMLFormElement', { prototype: { submit } })
      vi.mocked(api).mockResolvedValue({
        ...order,
        status: 'pending',
        payment_method: channel,
        url: 'https://pay.example.test/submit.php',
        data: { type: channel, out_trade_no: order.order_id },
      })
      render()
      payWith(label)
      expect(api).not.toHaveBeenCalled()
      confirmPurchase()
      await settle()
      expect(
        JSON.parse(String(vi.mocked(api).mock.calls[0][1]?.body)).payment_method
      ).toBe(channel)
      expect(form).toMatchObject({
        action: 'https://pay.example.test/submit.php',
        method: 'POST',
        target: '_self',
      })
      expect(form.append).toHaveBeenCalledWith(
        expect.objectContaining({ name: 'type', value: channel })
      )
      expect(append).toHaveBeenCalledWith(form)
      expect(submit).toHaveBeenCalledTimes(1)
      expect(form.remove).toHaveBeenCalledTimes(1)
      const afterHtml = render()
      expect(state.purchaseConfirm?.open).toBe(false)
      expect(afterHtml).not.toContain('订单收银台')
    }
  )

  it('cancels only an eligible reservation after confirmation and files it under closed history', async () => {
    state.values[3] = [
      { ...order, status: 'reserved', cancelable: true },
      { ...order, order_id: 'pending', status: 'pending' },
    ]
    render()
    expect(
      state.buttons.filter(
        (button) => textOf(button.children).trim() === '取消订单'
      )
    ).toHaveLength(1)
    click('取消订单')
    expect(api).not.toHaveBeenCalled()
    vi.mocked(api).mockResolvedValue({ ...order, status: 'cancelled' })
    render()
    state.confirmCancel?.()
    await settle()
    expect(api).toHaveBeenCalledExactlyOnceWith(
      '/api/panel/crag-shop/orders/order-1/cancel',
      { method: 'POST', body: '{}' }
    )
    // The cancelled order leaves the main list for collapsed history, so it stops
    // competing with the order the buyer is actually waiting on.
    const html = render()
    expect(html).toContain('显示 1 笔已关闭订单')
    expect(html).toContain('已取消')
    expect(html).toContain('订单号 order-1')
    expect(html).not.toContain('取消订单')
  })

  it('fetches targets only as admin through the scoped wrapper query', async () => {
    render()
    expect(state.queries[0].enabled).toBe(true)
    expect(state.enabled['crag-host-subscription']).toBe(true)
    expect(state.queries[0].queryKey).toContain('alice')
    const controller = new AbortController()
    await state.queries[0].queryFn({ signal: controller.signal })
    expect(api).toHaveBeenCalledWith(
      '/api/panel/crag-shop/activation-targets',
      { signal: controller.signal, cache: 'no-store' }
    )
    state.role = 'user'
    state.values[FOLDS] = { slots: true }
    const buyer = render()
    expect(buyer).not.toContain('激活到 vm-a')
    expect(buyer).toContain('槽位数量由管理员查看')
    // 管理员接口对普通用户一律 403，所以根本不该发。
    expect(state.queries[0].enabled).toBe(false)
    expect(state.enabled).toMatchObject({
      'panel/crag-shop/slots': false,
      'crag-host-subscription': false,
    })
    state.authenticated = false
    const unauthHtml = render()
    expect(unauthHtml).toContain('加载失败')
    expect(unauthHtml).toContain('获取用户信息失败')
    expect(unauthHtml).toContain('重试')
    expect(state.queries).toHaveLength(0)
  })

  it('shows skeleton while /me is loading and error with retry button when /me fails', () => {
    state.authenticated = false
    state.loading = true
    const loadingHtml = render()
    expect(loadingHtml).toContain('aria-busy="true"')
    expect(loadingHtml).not.toContain('加载失败')

    state.loading = false
    state.meError = new Error('网络异常')
    const errorHtml = render()
    expect(errorHtml).toContain('加载失败')
    expect(errorHtml).toContain('网络异常')
    click('重试')
    expect(state.meRefetch).toHaveBeenCalledOnce()
  })

  it('renders only one <main> landmark on CragDevicePurchasePage', () => {
    const html = render(true)
    expect(html.match(/<main\b/g) || []).toHaveLength(1)
  })

  it('keeps code-only checkout available without automatic targets', () => {
    for (const targetResult of [
      { isFetching: true },
      { isError: true },
      { data: { targets: [] } },
    ]) {
      state.targetResult = targetResult
      render()
      expect(
        state.buttons.find((button) => button.children === '支付宝付款')
          ?.disabled
      ).toBe(false)
    }
  })

  it('never silently converts an explicit stale target to manual', () => {
    state.values[16] = 'vm-a'
    state.targetResult = {
      data: { targets: [] },
      isError: false,
      isFetching: false,
    }
    const html = render()
    expect(html).toContain('所选目标暂不可用：vm-a')
    expect(html).toMatch(/<option value="vm-a" disabled="" selected="">/)
    click('支付宝付款')
    expect(api).not.toHaveBeenCalled()
    expect(render()).toContain('指定的槽位暂不可用')
    expect(state.purchaseConfirm?.open).toBe(false)
  })

  it('creates an order when crypto.randomUUID is unavailable on HTTP', async () => {
    vi.stubGlobal('crypto', {
      getRandomValues: globalThis.crypto.getRandomValues.bind(
        globalThis.crypto
      ),
    })
    render()
    click('支付宝付款')
    expect(api).not.toHaveBeenCalled()
    confirmPurchase()
    await settle()
    expect(api).toHaveBeenCalledWith(
      '/api/panel/crag-shop/orders',
      expect.objectContaining({ method: 'POST' })
    )
    const body = JSON.parse(String(vi.mocked(api).mock.calls[0][1]?.body))
    expect(body.request_id).toMatch(
      /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i
    )
  })

  it.each([
    ['shop_device_unavailable', '无法读取本机宿主设备 ID'],
    ['shop_host_identity_changed', '当前宿主设备 ID 与原订阅不一致'],
    ['shop_private_storage_unavailable', '订单私有存储不可用'],
    ['shop_invalid_reply', '未能确认下单结果。请先查看历史订单'],
  ])(
    'explains checkout failure %s without assuming a changed price',
    async (code, message) => {
      vi.mocked(api).mockRejectedValue(
        new ApiError('opaque failure', 503, code)
      )
      render()
      click('支付宝付款')
      confirmPurchase()
      await settle()
      const html = render()
      expect(state.purchaseConfirm?.open).toBe(false)
      expect(html).toContain(message)
      expect(html).not.toContain('opaque failure')
    }
  )

  it('adds only explicitly selected targets to new intents and matches them when retrying', async () => {
    state.values[16] = 'vm-a'
    vi.mocked(api).mockRejectedValue(new Error('unconfirmed'))
    render()
    click('支付宝付款')
    confirmPurchase()
    await settle()
    const first = JSON.parse(String(vi.mocked(api).mock.calls[0][1]?.body))
    expect(first.activation_target).toEqual({ vm_id: 'vm-a' })
    state.targetResult = {
      data: { targets: [] },
      isError: false,
      isFetching: false,
    }
    render()
    click('支付宝付款')
    confirmPurchase()
    await settle()
    expect(JSON.parse(String(vi.mocked(api).mock.calls[1][1]?.body))).toEqual(
      first
    )
    state.values[16] = ''
    render()
    click('支付宝付款')
    confirmPurchase()
    await settle()
    const manual = JSON.parse(String(vi.mocked(api).mock.calls[2][1]?.body))
    expect(manual.activation_target).toBeUndefined()
    expect(manual.request_id).not.toBe(first.request_id)
  })

  it('keeps targets out of renewals and resume bodies, including reserved automatic orders', async () => {
    state.values[16] = 'vm-a'
    state.values[1] = { status: 'ready', data: { ...catalog, commerce: rules } }
    render()
    state.commerce?.onOrder({ sku: 'renewal' }, 600, 'alipay')
    confirmPurchase()
    expect(
      JSON.parse(String(vi.mocked(api).mock.calls[0][1]?.body))
        .activation_target
    ).toBeUndefined()
    await settle()
    vi.mocked(api).mockClear()
    state.values[3] = [
      {
        ...order,
        expected_amount_minor: 600,
        status: 'reserved',
        activation: { state: 'awaiting_fulfillment', vm_id: 'vm-a' },
      },
    ]
    render()
    click('继续支付')
    expect(api).toHaveBeenCalledWith(
      '/api/panel/crag-shop/orders/order-1/resume',
      { method: 'POST', body: '{}' }
    )
  })

  it('shows activation separately and never offers manual recovery for targeted orders', () => {
    for (const [activation, label] of [
      ['awaiting_fulfillment', '由后台自动激活'],
      ['activating', '正在激活'],
      ['active', '已激活'],
      ['needs_attention', '到账待处理'],
    ]) {
      state.values[3] = [
        { ...order, activation: { state: activation, vm_id: 'vm-a' } },
      ]
      const history = historyOf(render())
      expect(history).toContain(label)
      expect(history).toContain('指定槽位 vm-a')
      expect(history).not.toContain('领取兑换码')
      expect(api).not.toHaveBeenCalled()
    }
  })

  it('offers retry only when the server says retryable, and only to admins for a pinned slot', () => {
    const offered = (
      activation: Record<string, unknown>,
      role: 'admin' | 'user'
    ) => {
      state.role = role
      state.values[3] = [
        { ...order, activation: { state: 'needs_attention', ...activation } },
      ]
      const html = render()
      return /重试(自动激活|同步)/.test(historyOf(html))
        ? state.buttons
            .map((button) => textOf(button.children))
            .find((text) => text.startsWith('重试'))
        : undefined
    }
    expect(offered({ retryable: true }, 'user')).toBe('重试同步')
    expect(offered({ retryable: true }, 'admin')).toBe('重试同步')
    expect(offered({ retryable: true, vm_id: 'vm-a' }, 'admin')).toBe(
      '重试自动激活'
    )
    expect(offered({ retryable: true, vm_id: 'vm-a' }, 'user')).toBeUndefined()
    // 旧后端不返回 retryable，不能从状态猜。
    expect(offered({}, 'admin')).toBeUndefined()
    expect(offered({ vm_id: 'vm-a' }, 'admin')).toBeUndefined()
    expect(offered({ retryable: false }, 'admin')).toBeUndefined()
  })

  it('allows an admin to requeue only the original paused activation', async () => {
    const pinned = {
      ...order,
      activation: { state: 'needs_attention', vm_id: 'vm-a', retryable: true },
    }
    state.values[3] = [pinned]
    vi.mocked(api).mockResolvedValue({
      ...pinned,
      activation: {
        ...pinned.activation,
        state: 'activating',
        retryable: false,
      },
    })
    render()
    click('重试自动激活')
    await settle()
    expect(api).toHaveBeenCalledExactlyOnceWith(
      '/api/panel/crag-shop/orders/order-1/retry-activation',
      { method: 'POST', body: '{}' }
    )
    expect(render()).toContain('正在激活')
    expect(
      state.buttons.some((button) => button.children === '重试自动激活')
    ).toBe(false)
  })

  it('reads the retry result from activation, not from HTTP 200', async () => {
    const now = Math.floor(Date.now() / 1000)
    const failed = {
      ...order,
      created_at: now,
      activation: {
        state: 'needs_attention',
        retryable: true,
        error_code: 'crag_subscription_authority_unavailable',
        next_retry_at: now + 60,
      },
    }
    state.role = 'user'
    state.values[FOLDS] = {}
    state.values[3] = [failed]
    const html = render()
    // 折叠着也能看到失败原因并原地重试。
    expect(html).toContain('aria-label="激活进度"')
    expect(html).toContain('授权服务暂时没有回应')
    expect(html).toContain('下次自动重试：')
    expect(html).toContain('错误码：crag_subscription_authority_unavailable')
    vi.mocked(api).mockResolvedValueOnce(failed)
    click('重试同步')
    await settle()
    const still = render()
    expect(still).toContain('这次仍没有成功')
    expect(still).not.toContain('额度已到账')
    expect(state.buttons.some((b) => b.children === '重试同步')).toBe(true)

    vi.mocked(api).mockResolvedValueOnce({
      ...failed,
      activation: { state: 'active', retryable: false },
    })
    click('重试同步')
    await settle()
    const done = render()
    expect(done).toContain('额度已到账，后台会自动匹配在用的槽位')
    expect(done).toContain('额度已到本机')
    // 没读过槽位列表就不知道有没有缺槽位，不能标成已完成。
    expect(done).toMatch(/data-step="doing"(?:(?!<li).)*自动匹配在用的槽位/s)
    expect(done).not.toContain('这次仍没有成功')
    expect(state.buttons.some((b) => b.children === '重试同步')).toBe(false)
  })

  it.each([
    ['shop_claim_not_ready', '还没有确认付款'],
    ['shop_activation_not_pinned', '这是一笔兑换码订单'],
    ['shop_direct_credit_no_voucher', '没有单独的兑换码'],
    ['shop_activation_disabled', '当前实例已暂停自动激活'],
    ['whatever', '没有收到重试结果'],
  ])('explains a refused retry: %s', async (code, message) => {
    state.values[3] = [
      { ...order, activation: { state: 'needs_attention', retryable: true } },
    ]
    vi.mocked(api).mockRejectedValueOnce(new ApiError('opaque', 409, code))
    render()
    click('重试同步')
    await settle()
    const html = render()
    expect(html).toContain(message)
    expect(html).not.toContain('opaque')
  })

  it('renders sanitized diagnostics and order-preservation guidance for auth_forbidden needs_attention while keeping pinned restrictions', () => {
    const reqId = '6945109e-80be-4d23-9793-68ba195765ce'
    state.values[3] = [
      {
        ...order,
        activation: {
          state: 'needs_attention',
          vm_id: 'vm-a',
          retryable: true,
          error_code: 'auth_forbidden',
          recovery: 'not_activated',
          authority_request_id: reqId,
        },
      },
    ]
    const html = render()
    const history = historyOf(html)
    expect(history).toContain('到账待处理')
    expect(history).toContain('错误码：auth_forbidden (not_activated)')
    expect(history).toContain(`请求 ID：${reqId}`)
    expect(history).toContain('order_id')
    expect(history).toContain('device_uuid')
    expect(history).toContain('crag-shop-private/receipt.key')
    expect(history).toContain('credential')
    expect(history).not.toContain('请先完成兑换')
    expect(history).not.toContain('领取兑换码')
    expect(
      state.buttons.some((button) => button.children === '重试自动激活')
    ).toBe(true)

    // Non-admin buyer sees safe contact-admin guidance without retry or manual claim buttons.
    state.role = 'user'
    const userHtml = render()
    const userHistory = historyOf(userHtml)
    expect(userHistory).toContain('错误码：auth_forbidden (not_activated)')
    expect(userHistory).toContain(`请求 ID：${reqId}`)
    expect(userHistory).not.toContain('重试自动激活')
    expect(userHistory).not.toContain('领取兑换码')

    // Untrusted values are stripped on the client as defense-in-depth.
    state.role = 'admin'
    const voucherLeak = `CRAGR1.${'x'.repeat(43)}`
    state.values[3] = [
      {
        ...order,
        activation: {
          state: 'needs_attention',
          vm_id: 'vm-a',
          error_code: voucherLeak,
          recovery: 'not_activated',
          authority_request_id: voucherLeak,
        },
      },
    ]
    const stripped = render()
    expect(stripped).not.toContain(voucherLeak)
  })

  it('surfaces a credential_recovery fault on the first screen and leads to the rebuild tool', () => {
    state.hostStatus = {
      state: 'active',
      ready: true,
      slot_limit: 2,
      credential_recovery: 'host_id_collision',
    }
    const html = render()
    const alert = html.slice(html.indexOf('role="alert"'))
    expect(alert).toContain('/etc/machine-id')
    expect(html.indexOf('/etc/machine-id')).toBeLessThan(
      html.indexOf('aria-label="选择方案"')
    )
    click('去处理')
    render()
    expect(
      state.buttons.find((b) => textOf(b.children) === '重建本机标识…')
        ?.disabled
    ).toBe(false)
  })

  it('requests the slots list only while its fold is open and uses host data otherwise', () => {
    state.hostStatus = {
      state: 'active',
      ready: true,
      slot_limit: 5,
      available_seats: 4,
    }
    state.slots = {
      data: {
        available_seats: 1,
        crag_matched: 3,
        crag_missing: 0,
        cli_node: 2,
        slots: [],
      },
    }
    const closed = render()
    expect(state.enabled['panel/crag-shop/slots']).toBe(false)
    expect(closed).toMatch(capacity(5))
    expect(closed).toMatch(/空闲 <b[^>]*>4<\/b> 个/)
    expect(closed).not.toContain('cli-node 槽可切换')

    click('展开槽位与激活详情')
    const open = render()
    expect(state.enabled['panel/crag-shop/slots']).toBe(true)
    expect(open).toMatch(/运行中 <b[^>]*>3<\/b> 个/)
    expect(open).toMatch(/空闲 <b[^>]*>1<\/b> 个/)
    expect(open).toContain('2 个 cli-node 槽可切换')

    // 收起后停止轮询，也不再显示已经不更新的数字。
    click('收起槽位与激活详情')
    const again = render()
    expect(state.enabled['panel/crag-shop/slots']).toBe(false)
    expect(again).toMatch(/空闲 <b[^>]*>4<\/b> 个/)
    expect(again).not.toContain('cli-node 槽可切换')
  })

  it('falls back to the signed quota when the slots endpoint is missing on an older backend', () => {
    render()
    state.values[FOLDS] = { slots: true }
    state.hostStatus = {
      state: 'active',
      ready: true,
      slot_limit: 4,
      available_seats: 3,
    }
    state.slots = {
      isError: true,
      error: new ApiError('not found', 404, 'not_found'),
    }
    const html = render()
    expect(html).toMatch(capacity(4))
    expect(html).toMatch(/空闲 <b[^>]*>3<\/b> 个/)
    expect(html).not.toContain('cli-node 槽可切换')
  })

  it('says how many running CRAG slots are short of a slot', () => {
    render()
    state.values[FOLDS] = { slots: true }
    state.hostStatus = { state: 'active', ready: true, slot_limit: 2 }
    state.slots = {
      data: {
        available_seats: 0,
        crag_matched: 2,
        crag_missing: 1,
        cli_node: 0,
        slots: [],
      },
    }
    const html = render()
    expect(html).toMatch(/运行中 <b[^>]*>3<\/b> 个/)
    expect(html).toContain('1 个缺槽位')
    expect(html).not.toContain('cli-node 槽可切换')
  })
})

/** 订单区旁置时排在账单下方，也就是在「详细方案」折叠行之前。 */
const ordersAside = (html: string) =>
  html.indexOf('data-fold="orders"') < html.indexOf('data-fold="detail"')

const gridClass = (html: string) =>
  html.match(/data-plan-grid="" class="([^"]*)"/)?.[1]

function withLayout(layout?: Record<string, unknown>) {
  state.values[1] = {
    status: 'ready',
    data: {
      ...catalog,
      ...(layout ? { presentation: { layout } } : {}),
    },
  }
  return render()
}

describe('CRAG 买家页消费 presentation.layout', () => {
  it('无 layout 时按缺省排版处理，订单区在下方且不再看管理员身份', () => {
    for (const role of ['admin', 'user']) {
      state.role = role
      expect(ordersAside(withLayout())).toBe(false)
    }
  })

  it('orders_position="side" 对普通买家同样生效', () => {
    state.role = 'user'
    expect(ordersAside(withLayout({ orders_position: 'side' }))).toBe(true)
  })

  it('orders_position="below" 覆盖管理员的旁置视图', () => {
    state.role = 'admin'
    expect(ordersAside(withLayout({ orders_position: 'below' }))).toBe(false)
  })

  it('声明 layout 但不设 orders_position 时按缺省 below 处理', () => {
    state.role = 'admin'
    expect(ordersAside(withLayout({ plan_columns: 3 }))).toBe(false)
  })

  it('plan_columns 驱动套餐网格列数', () => {
    expect(gridClass(withLayout({ plan_columns: 3 }))).toContain(
      'sm:grid-cols-2 xl:grid-cols-3'
    )
    expect(gridClass(withLayout({ plan_columns: 1 }))).not.toContain(
      'grid-cols'
    )
    expect(gridClass(withLayout())).toMatch(/sm:grid-cols-2$/)
  })

  it('card_density 与 featured_sku 透传到套餐卡', () => {
    const html = withLayout({
      card_density: 'compact',
      featured_sku: 'quarter',
      featured_label: '最超值',
    })
    expect(html).toContain('data-density="compact"')
    expect(html).toContain('data-featured="true"')
    expect(html).toContain('最超值')
  })

  it('缺省排版就显示季卡折合月价，show_monthly_price=false 才关闭', () => {
    for (const html of [
      withLayout(),
      withLayout({ show_monthly_price: true }),
    ]) {
      expect(html).toContain('折合每月')
      expect(html).toContain('>¥2</td>')
    }
    const off = withLayout({ show_monthly_price: false })
    expect(off).not.toContain('折合每月')
    expect(off).not.toContain('>¥2</td>')
  })

  it('非法 layout 降级为缺省排版而不是让页面崩掉', () => {
    for (const layout of [
      { plan_columns: 9 },
      { orders_position: 'float' },
      { featured_sku: 'missing' },
    ]) {
      state.role = 'user'
      const html = withLayout(layout)
      expect(html).toContain('发布套餐')
      expect(ordersAside(html)).toBe(false)
      expect(html).not.toContain('data-featured')
    }
  })

  it('layout 透传给报价组件，固定套餐区与选择器排版一致', () => {
    state.values[1] = {
      status: 'ready',
      data: {
        ...catalog,
        commerce: rules,
        presentation: { layout: { plan_columns: 3, card_density: 'compact' } },
      },
    }
    render()
    expect(state.commerce?.layout).toMatchObject({
      planColumns: 3,
      cardDensity: 'compact',
    })
  })

  it('没有 layout 时报价组件收到缺省排版，而不是另一种状态', () => {
    state.values[1] = {
      status: 'ready',
      data: { ...catalog, commerce: rules },
    }
    render()
    expect(state.commerce?.layout).toEqual({
      planColumns: 2,
      cardDensity: 'regular',
      ordersPosition: 'below',
      showMonthlyPrice: true,
      featuredSku: null,
      featuredLabel: null,
    })
  })
})

describe('CRAG 画布本地缓存、哈希跳过与防超时加载', () => {
  const hash1 = '1'.repeat(64)
  const hash2 = '2'.repeat(64)

  function makeStorage(initial: Record<string, string> = {}) {
    const store = new Map(Object.entries(initial))
    return {
      getItem: (key: string) => store.get(key) ?? null,
      setItem: (key: string, value: string) => {
        store.set(key, value)
      },
      removeItem: (key: string) => {
        store.delete(key)
      },
      snapshot: () => Object.fromEntries(store),
    }
  }

  function stubBrowserEnv() {
    vi.stubGlobal('window', {
      setTimeout,
      clearTimeout,
      setInterval,
      clearInterval,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    })
    vi.stubGlobal('document', {
      visibilityState: 'visible',
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    })
  }

  it('首屏直接从 localStorage 回填缓存画布，哈希不变时不覆盖状态也不刷新修订', async () => {
    state.values = []
    const storage = makeStorage({
      'vm2api:crag-shop:catalog:v1:panel': JSON.stringify({
        ...catalog,
        catalog_hash: hash1,
        presentation: { title: '缓存画布标题', plans_title: '缓存套餐区' },
      }),
    })
    vi.stubGlobal('localStorage', storage)
    stubBrowserEnv()
    vi.mocked(api).mockResolvedValueOnce({
      unchanged: true,
      catalog_hash: hash1,
    })

    // First render uses hydrated cache directly (no loading skeleton!).
    const html = render()
    expect(html).toContain('缓存画布标题')
    expect(html).toContain('缓存套餐区')
    expect(html).not.toContain('正在加载订阅套餐')

    // Run catalog effect (index 1: 0=pageshow, 1=catalog, 2=orders).
    const catalogEffect = vi.mocked(useEffect).mock.calls[1]?.[0]
    const cleanup = catalogEffect?.()
    await Promise.resolve()
    await Promise.resolve()

    expect(api).toHaveBeenCalledWith(
      `/api/panel/crag-shop/plans?hash=${hash1}`,
      expect.objectContaining({ signal: expect.any(AbortSignal) })
    )
    // Unchanged hash preserves catalog state and does not bump catalogRevision.
    expect(state.values[1]).toMatchObject({
      status: 'ready',
      data: { catalog_hash: hash1 },
    })
    expect(state.values[2]).toBe(0)
    if (typeof cleanup === 'function') cleanup()
  })

  it('已缓存画布在刷新超时或报错时不被清空，只有新哈希到来才更新本地缓存', async () => {
    vi.useFakeTimers()
    state.values = []
    const storage = makeStorage({
      'vm2api:crag-shop:catalog:v1:panel': JSON.stringify({
        ...catalog,
        catalog_hash: hash1,
        presentation: { title: '旧版缓存画布' },
      }),
    })
    vi.stubGlobal('localStorage', storage)
    stubBrowserEnv()

    // First fetch hangs and triggers catalog timeout.
    vi.mocked(api).mockImplementationOnce(
      (_path, opts) =>
        new Promise((_resolve, reject) => {
          opts?.signal?.addEventListener('abort', () =>
            reject(new DOMException('timeout', 'AbortError'))
          )
        })
    )
    render()
    const catalogEffect = vi.mocked(useEffect).mock.calls[1]?.[0]
    const cleanup = catalogEffect?.()
    await vi.advanceTimersByTimeAsync(15_000)

    // Timeout must NOT wipe out the already-rendered cached canvas.
    expect(state.values[1]).toMatchObject({
      status: 'ready',
      data: { presentation: { title: '旧版缓存画布' } },
    })
    expect(render()).toContain('旧版缓存画布')
    expect(render()).not.toContain('暂时读不到可售套餐')

    // The next poll updates the cache once the hash changes.
    vi.mocked(api).mockResolvedValueOnce({
      ...catalog,
      catalog_hash: hash2,
      presentation: { title: '新版发布画布' },
    })
    await vi.advanceTimersByTimeAsync(45_000)

    expect(api).toHaveBeenLastCalledWith(
      `/api/panel/crag-shop/plans?hash=${hash1}`,
      expect.objectContaining({ signal: expect.any(AbortSignal) })
    )
    expect(state.values[1]).toMatchObject({
      status: 'ready',
      data: { catalog_hash: hash2, presentation: { title: '新版发布画布' } },
    })
    expect(state.values[2]).toBe(1)
    expect(storage.snapshot()['vm2api:crag-shop:catalog:v1:panel']).toContain(
      '新版发布画布'
    )
    if (typeof cleanup === 'function') cleanup()
  })

  it('目录读取失败时可以就地重试，并跳过服务端缓存', async () => {
    state.values = []
    vi.stubGlobal('localStorage', makeStorage())
    stubBrowserEnv()
    vi.mocked(api).mockRejectedValueOnce(new TypeError('offline'))
    render()
    const cleanup = vi.mocked(useEffect).mock.calls[1]?.[0]?.()
    await settle()
    expect(render()).toContain('暂时读不到可售套餐')
    vi.mocked(api).mockResolvedValueOnce({ ...catalog, catalog_hash: hash1 })
    click('刷新套餐')
    await settle()
    expect(api).toHaveBeenLastCalledWith(
      '/api/panel/crag-shop/plans?refresh=1',
      expect.objectContaining({ signal: expect.any(AbortSignal) })
    )
    expect(render()).toContain('发布套餐')
    if (typeof cleanup === 'function') cleanup()
  })

  it('站内链接把产品写在 # 后面，也能直接打开 CRAG Gemini', async () => {
    vi.resetModules()
    const { CragSubscriptionPage: Fresh } =
      await import('./crag-subscription-view')
    for (const [location, title] of [
      [
        { search: '', hash: '#/crag-subscription?product=craggemini' },
        '订阅 CRAG Gemini',
      ],
      [
        { search: '?product=craggemini', hash: '#/crag-subscription' },
        '订阅 CRAG Gemini',
      ],
      [{ search: '', hash: '#/crag-subscription' }, '订阅 CRAG'],
    ] as const) {
      vi.stubGlobal('window', { location })
      state.values = []
      state.refs = []
      state.cursor = 0
      state.refCursor = 0
      expect(renderToStaticMarkup(<Fresh />)).toMatch(
        new RegExp(`<h1[^>]*>${title}</h1>`)
      )
    }
  })

  it('切换到 CRAG Gemini 标签页后走独立 /api/panel/gemini/crag-shop/plans 接口并展示 Gemini 的槽位与工具', async () => {
    const storage = makeStorage()
    vi.stubGlobal('localStorage', storage)
    stubBrowserEnv()
    vi.mocked(api).mockResolvedValueOnce({
      plans: [
        {
          sku: 'gemini-monthly',
          name: 'Gemini 月卡',
          term: '1m',
          amount_minor: 9900,
          slot_limit: 10,
          product: 'craggemini',
          stackable: true,
        },
      ],
      payment_methods: ['alipay'],
    })

    const initialHtml = render()
    expect(initialHtml).toContain('data-product-choice="crag-v2"')
    expect(initialHtml).toContain('data-product-choice="craggemini"')

    chooseProduct('craggemini')
    try {
      state.values = []
      state.refs = []
      state.queries = []
      vi.mocked(useEffect).mockClear()

      const geminiHtml = render()
      expect(geminiHtml).toContain('订阅 CRAG Gemini')
      expect(geminiHtml).toContain('Google OAuth 环境')
      // CRAG Gemini 没有免登录购买入口。
      expect(geminiHtml).not.toContain('免登录购买到本机')
      expect(geminiHtml).toMatch(
        /data-product-choice="craggemini" aria-pressed="true"/
      )
      expect(state.queries[0]?.enabled).toBe(false)
      expect(state.enabled).toMatchObject({
        'panel/crag-shop/slots': false,
        'crag-host-subscription': false,
      })

      const catalogEffect = vi.mocked(useEffect).mock.calls[1]?.[0]
      const cleanup = catalogEffect?.()
      await settle()
      expect(api).toHaveBeenCalledWith(
        '/api/panel/gemini/crag-shop/plans',
        expect.objectContaining({ signal: expect.any(AbortSignal) })
      )
      if (typeof cleanup === 'function') cleanup()

      state.values[FOLDS] = { orders: true }
      openTool('claim')
      expect(render()).toContain('aria-label="取回或恢复订阅"')
    } finally {
      chooseProduct('crag-v2')
    }
  })

  it('keeps the cancel dialog open with inline error when cancel returns HTTP 400', async () => {
    state.values[3] = [{ ...order, status: 'reserved', cancelable: true }]
    render()
    click('取消订单')
    render()
    expect(state.cancelConfirm?.open).toBe(true)

    vi.mocked(api).mockRejectedValueOnce(
      new ApiError('already paid', 400, { code: 'shop_order_paid' })
    )
    state.cancelConfirm?.handleConfirm?.()
    await settle()

    render()
    expect(state.cancelConfirm?.open).toBe(true)
    expect(renderToStaticMarkup(state.cancelConfirm?.children)).toContain(
      '此订单已完成支付，不能取消'
    )
  })

  it('keeps the host rebuild dialog open with specific cause and next step when rebuild-identity fails', async () => {
    state.hostStatus = {
      state: 'unredeemed',
      ready: false,
      credential_recovery: 'not_activated',
    } as CragHostStatus
    openTool('identity')
    const identityHtml = render()
    expect(identityHtml).toContain('重建本机标识')
    expect(identityHtml).toContain('凭订单号取回')
    expect(identityHtml).not.toContain('现在没有检测到标识冲突，不需要重建')
    click('重建本机标识…')
    render()
    expect(state.rebuildConfirm?.open).toBe(true)
    expect(state.rebuildConfirm?.destructive).toBe(true)

    vi.mocked(api).mockRejectedValueOnce(new Error('network boom'))
    state.rebuildConfirm?.handleConfirm?.()
    await settle()

    render()
    expect(state.rebuildConfirm?.open).toBe(true)
    const networkErrHtml = renderToStaticMarkup(state.rebuildConfirm?.children)
    expect(networkErrHtml).toContain('network boom')
    expect(networkErrHtml).toContain('重建本机标识')
    expect(networkErrHtml).not.toContain('兑换尚未确认')

    vi.mocked(api).mockRejectedValueOnce(
      new ApiError('crag_subscription_storage_unavailable', 503, {
        code: 'crag_subscription_storage_unavailable',
      })
    )
    state.rebuildConfirm?.handleConfirm?.()
    await settle()

    render()
    expect(state.rebuildConfirm?.open).toBe(true)
    const storageErrHtml = renderToStaticMarkup(state.rebuildConfirm?.children)
    expect(storageErrHtml).toContain('数据目录')
    expect(storageErrHtml).toContain('重建本机标识')
  })

  it('guides operators through unified order claim impact confirmation, auto-rebuild notice, errors, and duplicate-click guard', async () => {
    // 1. Cloned unactivated host: enter order id -> impact dialog shows slot counts without exposing other host id -> auto-rebuild notice on success.
    const otherHostId = 'deadbeef'.repeat(8)
    state.hostStatus = {
      state: 'unredeemed',
      ready: false,
      credential_recovery: 'not_activated',
    }
    state.getQueryData.mockReturnValue({
      host_id: '0'.repeat(64),
      product: 'crag-v2',
      orders: [
        {
          order_id: 'ord_move_1',
          slot_limit: 2,
          current_host_id: otherHostId,
          active: true,
        },
        {
          order_id: 'ord_stay_2',
          slot_limit: 3,
          current_host_id: otherHostId,
          active: true,
        },
      ],
      vouchers: [],
      total: 2,
      limit: 50,
      offset: 0,
    })
    render()
    fillHostCode('ord_move_1')
    submitHostCode()
    render()
    expect(state.claimConfirm?.open).toBe(true)
    const impactHtml = renderToStaticMarkup(state.claimConfirm?.desc)
    expect(impactHtml).toContain('2 个槽位')
    expect(impactHtml).toContain('3 个槽位')
    expect(impactHtml).toContain('自动为本机更换新标识')
    expect(impactHtml).not.toContain(otherHostId)

    // Duplicate-click guard: calling handleConfirm twice while request is in flight sends only 1 API call.
    let resolveClaim!: (value: unknown) => void
    vi.mocked(api).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveClaim = resolve
        })
    )
    state.claimConfirm?.handleConfirm?.()
    state.claimConfirm?.handleConfirm?.()
    expect(api).toHaveBeenCalledTimes(1)
    expect(api).toHaveBeenCalledWith(
      '/api/panel/crag-subscription/claim-by-order',
      {
        method: 'POST',
        body: JSON.stringify({ order_id: 'ord_move_1' }),
      }
    )

    resolveClaim({
      state: 'active',
      ready: true,
      slot_limit: 2,
      identity_rebuilt: true,
    })
    await settle()
    const successHtml = render()
    expect(successHtml).toContain('已自动更换本机标识')
    expect(successHtml).toContain('取回到本机')

    // 2. Normal new host without cached order details: explicitly warns slots will move from original host.
    state.getQueryData.mockReturnValue(undefined)
    state.hostStatus = { state: 'unredeemed', ready: false }
    render()
    fillHostCode('ord_unknown_details')
    submitHostCode()
    render()
    const fallbackImpact = renderToStaticMarkup(state.claimConfirm?.desc)
    expect(fallbackImpact).toContain('从原机器移走')
    expect(fallbackImpact).toContain('暂无法提前读取')

    // 3. Order not found -> plain language, error code only inside expandable details.
    vi.mocked(api).mockRejectedValueOnce(
      new ApiError('not_found', 404, { code: 'not_found' })
    )
    state.claimConfirm?.handleConfirm?.()
    await settle()
    const notFoundHtml = render()
    expect(notFoundHtml).toContain('没有找到这笔订单')
    expect(notFoundHtml).toContain('查看错误详情')
    expect(notFoundHtml).toContain('错误码：not_found')

    // 4. Shared combined quota window on original host -> plain language guiding to 「整机迁移」.
    fillHostCode('ord_shared_quota')
    submitHostCode()
    render()
    vi.mocked(api).mockRejectedValueOnce(
      new ApiError('redeem_unavailable', 404, { code: 'redeem_unavailable' })
    )
    state.claimConfirm?.handleConfirm?.()
    await settle()
    const sharedHtml = render()
    expect(sharedHtml).toContain('合并额度')
    expect(sharedHtml).toContain('打开整机迁移')

    // 5. Network failure -> reassuring message + retry guidance.
    fillHostCode('ord_net_fail')
    submitHostCode()
    render()
    vi.mocked(api).mockRejectedValueOnce(new TypeError('Failed to fetch'))
    state.claimConfirm?.handleConfirm?.()
    await settle()
    const netHtml = render()
    expect(netHtml).toContain('暂时连不上服务')
    expect(netHtml).toContain('订单和额度都没有丢')

    // 6. Activated host hitting auth_forbidden -> explains why identity is not auto-rebuilt + shortcut to rebuild.
    const reqId = '6945109e-80be-4d23-9793-68ba195765ce'
    state.hostStatus = { state: 'active', ready: true, slot_limit: 2 }
    render()
    fillHostCode('ord_active_collision')
    submitHostCode()
    render()
    expect(renderToStaticMarkup(state.claimConfirm?.desc)).toContain(
      '不会改动本机标识'
    )
    vi.mocked(api).mockRejectedValueOnce(
      new ApiError('auth_forbidden', 403, {
        code: 'auth_forbidden',
        details: { recovery: 'host_id_collision', authority_request_id: reqId },
      })
    )
    state.claimConfirm?.handleConfirm?.()
    await settle()
    const activeErrHtml = render()
    expect(activeErrHtml).toContain('不会自动更换标识')
    expect(activeErrHtml).toContain('去重建本机标识')
    expect(activeErrHtml).toContain('查看错误详情')
    expect(activeErrHtml).toContain(reqId)
    click('去重建本机标识')
    expect(state.values[TOOL]).toBe('identity')
  })

  it('enables Gemini identity rebuild on host_id_collision and supports unified Gemini order recovery', async () => {
    state.geminiHostStatus = {
      configured: true,
      active: false,
      product: 'craggemini',
      host_id: 'a'.repeat(64),
      sync_pending: false,
      version: null,
      revision: null,
      issued_at: null,
      expires_at: null,
      slot_limit: 0,
      used_slots: 0,
      available_slots: 0,
      reclaim_supported: false,
      credential_recovery: 'host_id_collision',
    }
    render()
    chooseProduct('craggemini')
    state.values[1] = { status: 'ready', data: catalog }
    state.values[FOLDS] = { detail: true, orders: true }
    const html = render()
    expect(html).toContain('/etc/machine-id')
    expect(html).toContain('去取回订阅')
    expect(html).toContain('手动重建标识')

    // Unified Gemini order recovery with impact confirmation and auto-rebuild notice.
    fillHostCode('ord_gemini_move_1')
    submitHostCode()
    render()
    expect(state.claimConfirm?.open).toBe(true)
    vi.mocked(api).mockResolvedValueOnce({
      ...state.geminiHostStatus,
      active: true,
      slot_limit: 10,
      credential_recovery: undefined,
      identity_rebuilt: true,
    })
    state.claimConfirm?.handleConfirm?.()
    await settle()
    expect(api).toHaveBeenCalledWith(
      '/api/panel/gemini/crag-subscription/claim-by-order',
      {
        method: 'POST',
        body: JSON.stringify({ order_id: 'ord_gemini_move_1' }),
      }
    )
    expect(render()).toContain('已自动更换 CRAG Gemini 设备标识')

    click('手动重建标识')
    const toolHtml = render()
    expect(toolHtml).not.toContain('现在没有检测到标识冲突，不需要重建')
    expect(
      state.buttons.find((b) => textOf(b.children) === '重建本机标识…')
        ?.disabled
    ).toBe(false)

    click('重建本机标识…')
    render()
    expect(state.rebuildConfirm?.open).toBe(true)

    vi.mocked(api).mockRejectedValueOnce(
      new ApiError('license_invalid', 503, { code: 'license_invalid' })
    )
    state.rebuildConfirm?.handleConfirm?.()
    await settle()

    render()
    expect(state.rebuildConfirm?.open).toBe(true)
    const errHtml = renderToStaticMarkup(state.rebuildConfirm?.children)
    expect(errHtml).toContain('数据目录')
    expect(errHtml).toContain('重建本机标识')
    chooseProduct('crag-v2')
  })

  it('标签页切到后台后跳过定时目录轮询', async () => {
    vi.useFakeTimers()
    state.values = []
    vi.stubGlobal('localStorage', makeStorage())
    stubBrowserEnv()
    ;(document as { visibilityState: string }).visibilityState = 'hidden'
    vi.mocked(api).mockResolvedValue(catalog)

    render()
    const catalogEffect = vi.mocked(useEffect).mock.calls[1]?.[0]
    const cleanup = catalogEffect?.()
    await Promise.resolve()
    await Promise.resolve()
    expect(api).toHaveBeenCalledTimes(1)

    await vi.advanceTimersByTimeAsync(120_000)
    expect(api).toHaveBeenCalledTimes(1)

    if (typeof cleanup === 'function') cleanup()
    vi.useRealTimers()
  })

  it('以 /plans 返回的 presentation 驱动唯一页头，切换产品时产品选择不消失也不残留旧文案', async () => {
    state.role = 'user'
    state.values = []
    vi.stubGlobal('localStorage', makeStorage())
    stubBrowserEnv()
    vi.mocked(api).mockImplementation((path) => {
      if (path === '/api/panel/crag-shop/plans') {
        return Promise.resolve({
          ...catalog,
          presentation: {
            title: 'CRAG 页头标题',
            description: 'CRAG 页头说明',
          },
        })
      }
      if (path === '/api/panel/gemini/crag-shop/plans') {
        return Promise.resolve({
          plans: [
            {
              sku: 'gemini-monthly',
              name: 'Gemini 月卡',
              term: '1m',
              amount_minor: 9900,
              slot_limit: 10,
              product: 'craggemini',
              stackable: true,
            },
          ],
          payment_methods: ['alipay'],
          presentation: {
            title: 'Gemini 页头标题',
            description: 'Gemini 页头说明',
          },
        })
      }
      return Promise.resolve({ orders: [] })
    })

    render()
    const firstCatalogEffect = vi.mocked(useEffect).mock.calls[1]?.[0]
    const firstCleanup = firstCatalogEffect?.()
    await settle()

    const cragHtml = render()
    expect(cragHtml.match(/<h1[^>]*>CRAG 页头标题<\/h1>/g)).toHaveLength(1)
    expect(cragHtml.split('CRAG 页头说明')).toHaveLength(2)
    expect(cragHtml).not.toContain('订阅 CRAG')
    expect(cragHtml).toContain('data-product-choice="crag-v2"')
    expect(cragHtml).toContain('data-product-choice="craggemini"')

    chooseProduct('craggemini')
    try {
      vi.mocked(useEffect).mockClear()
      render()
      const loadingGeminiHtml = render()
      expect(loadingGeminiHtml).toContain('data-product-choice="crag-v2"')
      expect(loadingGeminiHtml).not.toContain('CRAG 页头标题')
      expect(loadingGeminiHtml).not.toContain('CRAG 页头说明')

      const geminiCatalogEffect = vi.mocked(useEffect).mock.calls[1]?.[0]
      const secondCleanup = geminiCatalogEffect?.()
      await settle()

      const geminiHtml = render()
      expect(geminiHtml.match(/<h1[^>]*>Gemini 页头标题<\/h1>/g)).toHaveLength(
        1
      )
      expect(geminiHtml.split('Gemini 页头说明')).toHaveLength(2)
      expect(geminiHtml).not.toContain('CRAG 页头标题')
      expect(geminiHtml).not.toContain('CRAG 页头说明')

      const planCalls = vi
        .mocked(api)
        .mock.calls.filter(([path]) => String(path).endsWith('/plans'))
      expect(planCalls.map(([path]) => path)).toEqual([
        '/api/panel/crag-shop/plans',
        '/api/panel/gemini/crag-shop/plans',
      ])
      if (typeof secondCleanup === 'function') secondCleanup()
    } finally {
      chooseProduct('crag-v2')
      if (typeof firstCleanup === 'function') firstCleanup()
    }
  })

  it('检测到托管集群容器时在顶部提醒切回主控购买或兑换', () => {
    state.clusterLocal = { docker: { managed_containers: 2 } }
    try {
      const html = render()
      expect(html).toContain(
        '检测到本机 Docker 存在 2 个由其他主控托管的集群容器'
      )
      expect(html).toContain('请前往主控面板购买、续费或兑换')
      expect(html).toContain('节点上无需重复购买或兑换')
    } finally {
      state.clusterLocal = undefined
    }

    const cleanHtml = render()
    expect(cleanHtml).not.toContain('由其他主控托管的集群容器')
  })
})
