import type { ElementType, ReactNode } from 'react'
import type * as JsxDevRuntime from 'react/jsx-dev-runtime'
import type * as JsxRuntime from 'react/jsx-runtime'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { ApiError, api } from '@/lib/api'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import type { CragCloudOrdersResponse } from '@/features/vm/queries'
import { CragCloudOrdersPanel } from './crag-cloud-orders'
import GeminiRedeemPanel from './gemini-redeem-panel'

const HOST_ID = 'a1'.repeat(32)

const mockResponse = vi.hoisted(() => ({
  data: undefined as CragCloudOrdersResponse | undefined,
  isError: false,
  harness: false,
  values: [] as unknown[],
  refs: [] as Array<{ current: unknown }>,
  cursor: 0,
  refCursor: 0,
  rebuildConfirm: undefined as
    | {
        open: boolean
        destructive?: boolean
        isLoading?: boolean
        handleConfirm?: () => void
        children?: unknown
      }
    | undefined,
  redeemSubmit: undefined as
    ((event: { preventDefault: () => void }) => void) | undefined,
  migrateConfirm: undefined as
    { open: boolean; destructive?: boolean } | undefined,
}))

function captureFormSubmit<Rest extends unknown[], Result>(
  jsx: (type: ElementType, props: unknown, ...rest: Rest) => Result
) {
  return (type: ElementType, props: unknown, ...rest: Rest) => {
    if (
      type === 'form' &&
      mockResponse.harness &&
      props &&
      typeof (props as { onSubmit?: unknown }).onSubmit === 'function'
    ) {
      mockResponse.redeemSubmit = (
        props as { onSubmit: (event: { preventDefault: () => void }) => void }
      ).onSubmit
    }
    return jsx(type, props, ...rest)
  }
}

vi.mock('react/jsx-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof JsxRuntime>()
  return {
    ...actual,
    jsx: captureFormSubmit(actual.jsx),
    jsxs: captureFormSubmit(actual.jsxs),
  }
})
vi.mock('react/jsx-dev-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof JsxDevRuntime>()
  return { ...actual, jsxDEV: captureFormSubmit(actual.jsxDEV) }
})

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!mockResponse.harness) return actual.useState(initial)
      const idx = mockResponse.cursor++
      if (idx >= mockResponse.values.length) mockResponse.values[idx] = initial
      return [
        mockResponse.values[idx],
        (next: unknown) => {
          mockResponse.values[idx] =
            typeof next === 'function' ? next(mockResponse.values[idx]) : next
        },
      ]
    },
    useRef: (initial: unknown) => {
      if (!mockResponse.harness) return actual.useRef(initial)
      const idx = mockResponse.refCursor++
      mockResponse.refs[idx] ??= { current: initial }
      return mockResponse.refs[idx]
    },
    useEffect: (fn: () => void, deps?: unknown[]) => {
      if (!mockResponse.harness) return actual.useEffect(fn, deps)
    },
  }
})
vi.mock('@tanstack/react-router', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@tanstack/react-router')>()),
  useBlocker: vi.fn(),
}))
vi.mock('@/lib/api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/api')>()),
  api: vi.fn(),
}))
vi.mock('@/components/confirm-dialog', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@/components/confirm-dialog')>()
  return {
    ...actual,
    ConfirmDialog: (props: {
      title: string
      open: boolean
      destructive?: boolean
      isLoading?: boolean
      handleConfirm?: () => void
      children?: unknown
    }) => {
      if (props.title === '重建 CRAGGemini 设备标识？')
        mockResponse.rebuildConfirm = props
      if (props.title === '把旧机器迁移到本机？')
        mockResponse.migrateConfirm = props
      return null
    },
  }
})
vi.mock('@/components/ui/dialog', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/components/ui/dialog')>()
  return {
    ...actual,
    Dialog: ({ open, children }: { open?: boolean; children?: ReactNode }) => (
      <div>{open || !mockResponse.harness ? children : null}</div>
    ),
    DialogTrigger: ({ children }: { children?: ReactNode }) => <>{children}</>,
    DialogContent: ({ children }: { children?: ReactNode }) => (
      <div>{children}</div>
    ),
    DialogHeader: ({ children }: { children?: ReactNode }) => (
      <div>{children}</div>
    ),
    DialogTitle: ({ children }: { children?: ReactNode }) => (
      <h2>{children}</h2>
    ),
    DialogDescription: ({ children }: { children?: ReactNode }) => (
      <p>{children}</p>
    ),
    DialogFooter: ({ children }: { children?: ReactNode }) => (
      <div>{children}</div>
    ),
    DialogClose: ({ children }: { children?: ReactNode }) => <>{children}</>,
  }
})

vi.mock('@tanstack/react-query', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@tanstack/react-query')>()),
  useQueryClient: () => ({
    setQueryData: vi.fn(),
    invalidateQueries: vi.fn(),
  }),
  useQuery: () => ({
    data: mockResponse.data,
    isError: mockResponse.isError,
    isFetching: false,
    refetch: vi.fn(),
  }),
}))

describe('CragCloudOrdersPanel', () => {
  it('displays full copyable host_id, bound voucher count, cloud orders and one-click locked renewal', () => {
    mockResponse.isError = false
    mockResponse.data = {
      host_id: HOST_ID,
      product: 'crag-v2',
      total: 2,
      limit: 50,
      offset: 0,
      vouchers: [
        {
          code_id: 'v-1',
          sku: 'starter-1m',
          slot_limit: 2,
          months: 1,
          active: true,
        },
        {
          code_id: 'v-2',
          sku: 'starter-1m',
          slot_limit: 2,
          months: 1,
          active: false,
        },
      ],
      orders: [
        {
          order_id: 'ord-buy-001',
          product: 'crag-v2',
          sku: 'starter-1m',
          order_kind: 'purchase',
          slot_limit: 2,
          months: 1,
          amount_minor: 2900,
          subtotal_minor: 2900,
          discount_minor: 0,
          payment_method: 'alipay',
          original_host_id: HOST_ID,
          current_host_id: HOST_ID,
          status: 'active',
          paid_at: 1700000000,
          granted_at: 1700000000,
          expires_at: 1999999999,
          created_at: 1700000000,
        },
        {
          order_id: 'ord-ren-002',
          product: 'crag-v2',
          sku: 'starter-1m',
          order_kind: 'renewal',
          slot_limit: 2,
          months: 1,
          amount_minor: 2900,
          subtotal_minor: 2900,
          discount_minor: 0,
          payment_method: 'wxpay',
          renewed_from_order_id: 'ord-buy-001',
          original_host_id: HOST_ID,
          current_host_id: HOST_ID,
          status: 'active',
          paid_at: 1700100000,
          granted_at: 1700100000,
          expires_at: 2002591999,
          created_at: 1700100000,
        },
      ],
    }

    const html = renderToStaticMarkup(
      <CragCloudOrdersPanel
        host={{ ready: true, state: 'active', host_id: HOST_ID }}
        channels={['alipay', 'wxpay']}
        busy={false}
        onRenewOrder={() => {}}
        onHostChanged={() => {}}
      />
    )

    expect(html).not.toContain('从旧机器迁入')
    // 本机 ID 和迁入入口在「整机迁移」里，同一个面板换一个视图。
    const migrate = renderToStaticMarkup(
      <CragCloudOrdersPanel
        view='migrate'
        host={{ ready: true, state: 'active', host_id: HOST_ID }}
        channels={['alipay', 'wxpay']}
        busy={false}
        onRenewOrder={() => {}}
        onHostChanged={() => {}}
      />
    )
    expect(migrate).toContain(HOST_ID)
    expect(migrate).toContain('从旧机器迁入…')
    expect(migrate).toContain('兑换券 1 张有效 / 共 2 张')
    expect(migrate).not.toContain('原价续费 (')
    expect(html).toContain('ord-buy-001')
    expect(html).toContain('新购')
    expect(html).toContain('原价续费')
    expect(html).toContain('原价续费 (¥29)')
    expect(html).toContain('支付宝')
    expect(html).toContain('微信支付')
  })

  it('counts CRAG Gemini orders in slots when product=craggemini', () => {
    mockResponse.isError = false
    mockResponse.data = {
      host_id: HOST_ID,
      product: 'craggemini',
      total: 1,
      limit: 50,
      offset: 0,
      vouchers: [],
      orders: [
        {
          order_id: 'ord-gem-001',
          product: 'craggemini',
          sku: 'gemini-monthly',
          order_kind: 'purchase',
          slot_limit: 10,
          months: 1,
          amount_minor: 9900,
          subtotal_minor: 9900,
          discount_minor: 0,
          payment_method: 'alipay',
          original_host_id: HOST_ID,
          current_host_id: HOST_ID,
          status: 'active',
          paid_at: 1700000000,
          granted_at: 1700000000,
          expires_at: 1999999999,
          created_at: 1700000000,
        },
      ],
    }

    const html = renderToStaticMarkup(
      <CragCloudOrdersPanel
        product='craggemini'
        hostIdOverride={HOST_ID}
        channels={['alipay']}
        busy={false}
        onRenewOrder={() => {}}
        onHostChanged={() => {}}
      />
    )

    expect(html).toContain('10 个槽位')
    expect(html).not.toContain('授权名额')
    expect(html).toContain('ord-gem-001')
    expect(html).toContain('原价续费 (¥99)')
  })

  it('renders voucher orders with voucher-price renewal, hides renewal for expired orders, and lists extra bonus vouchers', () => {
    mockResponse.isError = false
    mockResponse.data = {
      host_id: HOST_ID,
      product: 'craggemini',
      total: 2,
      limit: 50,
      offset: 0,
      vouchers: [
        {
          code_id: 'bonus-code-1',
          label: 'access_pass_bonus',
          sku: 'access_pass',
          slot_limit: 2,
          months: 1,
          duration_days: 30,
          expires_at: 1999999999,
          active: true,
        },
      ],
      orders: [
        {
          order_id: 'v_code-paid-1',
          code_id: 'code-paid-1',
          product: 'craggemini',
          sku: 'custom',
          order_kind: 'purchase',
          slot_limit: 2,
          months: 1,
          amount_minor: 3800,
          subtotal_minor: 3800,
          discount_minor: 0,
          renewable: true,
          renewal_amount_minor: 3800,
          payment_method: 'voucher',
          original_host_id: HOST_ID,
          current_host_id: HOST_ID,
          status: 'active',
          paid_at: 1700000000,
          granted_at: 1700000000,
          expires_at: 1999999999,
          created_at: 1700000000,
        },
        {
          order_id: 'ord-expired-2',
          product: 'craggemini',
          sku: 'custom',
          order_kind: 'purchase',
          slot_limit: 1,
          months: 1,
          amount_minor: 2000,
          subtotal_minor: 2000,
          discount_minor: 0,
          active: false,
          renewable: false,
          renewal_amount_minor: 2000,
          payment_method: 'alipay',
          original_host_id: HOST_ID,
          current_host_id: HOST_ID,
          status: 'active',
          paid_at: 1700000000,
          granted_at: 1700000000,
          expires_at: 1702592000,
          created_at: 1700000000,
        },
      ],
    }

    const html = renderToStaticMarkup(
      <CragCloudOrdersPanel
        product='craggemini'
        hostIdOverride={HOST_ID}
        channels={['alipay']}
        busy={false}
        onRenewOrder={() => {}}
        onHostChanged={() => {}}
      />
    )

    expect(html).toContain('兑换券')
    expect(html).toContain('按券价续费 (¥38)')
    expect(html).toContain('已过期（不可续费）')
    expect(html).not.toContain('原价续费 (¥20)')
    expect(html).toContain('赠送额度')
    expect(html).toContain('赠送额度不计续费')
  })

  it('marks pure access_pass orders non-renewable and uses renewal_amount_minor for combined orders', () => {
    mockResponse.isError = false
    mockResponse.data = {
      host_id: HOST_ID,
      product: 'craggemini',
      total: 2,
      limit: 50,
      offset: 0,
      vouchers: [],
      orders: [
        {
          order_id: 'ord-pass-001',
          product: 'craggemini',
          sku: 'access_pass',
          order_kind: 'access_pass',
          slot_limit: 2,
          months: 1,
          amount_minor: 10000,
          subtotal_minor: 10000,
          discount_minor: 0,
          access_pass_amount_minor: 10000,
          renewable: false,
          renewal_amount_minor: 0,
          payment_method: 'alipay',
          original_host_id: HOST_ID,
          current_host_id: HOST_ID,
          status: 'active',
          paid_at: 1700000000,
          granted_at: 1700000000,
          expires_at: 1999999999,
          created_at: 1700000000,
        },
        {
          order_id: 'ord-combo-002',
          product: 'craggemini',
          sku: 'custom',
          order_kind: 'purchase',
          slot_limit: 3,
          months: 1,
          amount_minor: 14000,
          subtotal_minor: 16000,
          discount_minor: 2000,
          access_pass_amount_minor: 10000,
          renewable: true,
          renewal_amount_minor: 6000,
          payment_method: 'alipay',
          original_host_id: HOST_ID,
          current_host_id: HOST_ID,
          status: 'active',
          paid_at: 1700000100,
          granted_at: 1700000100,
          expires_at: 1999999999,
          created_at: 1700000100,
        },
      ],
    }

    const html = renderToStaticMarkup(
      <CragCloudOrdersPanel
        product='craggemini'
        hostIdOverride={HOST_ID}
        channels={['alipay']}
        busy={false}
        onRenewOrder={() => {}}
        onHostChanged={() => {}}
      />
    )

    expect(html).toContain('一次性使用权')
    expect(html).toContain('赠送槽位不计费；续费仅按扩展槽位原价 ¥60 计算')
    expect(html).toContain('含一次性使用权 ¥100')
    expect(html).toContain('原价续费 (¥60)')
    expect(html).not.toContain('原价续费 (¥100)')
    expect(html).not.toContain('原价续费 (¥140)')
    renderToStaticMarkup(
      <CragCloudOrdersPanel
        view='migrate'
        product='craggemini'
        hostIdOverride={HOST_ID}
        channels={['alipay']}
        busy={false}
        onRenewOrder={() => {}}
        onHostChanged={() => {}}
      />
    )
    expect(mockResponse.migrateConfirm?.destructive).toBe(true)
  })
})

describe('Tabs forceMount and GeminiRedeemDialog safety', () => {
  afterEach(() => {
    mockResponse.harness = false
    mockResponse.values = []
    mockResponse.refs = []
    mockResponse.rebuildConfirm = undefined
    vi.mocked(api).mockReset()
  })

  it('keeps real Radix aria-controls pointing to mounted tabpanels with forceMount', () => {
    const html = renderToStaticMarkup(
      <Tabs value='crag-v2'>
        <TabsList aria-label='订阅产品'>
          <TabsTrigger value='crag-v2'>Claude CRAG</TabsTrigger>
          <TabsTrigger value='craggemini'>CRAGGemini</TabsTrigger>
        </TabsList>
        <TabsContent value='crag-v2' forceMount>
          claude
        </TabsContent>
        <TabsContent value='craggemini' forceMount>
          {null}
        </TabsContent>
      </Tabs>
    )
    const controls = [...html.matchAll(/aria-controls="([^"]+)"/g)].map(
      (m) => m[1]
    )
    const panelIds = [
      ...html.matchAll(
        /role="tabpanel"[^>]*id="([^"]+)"|id="([^"]+)"[^>]*role="tabpanel"/g
      ),
    ].map((m) => m[1] || m[2])
    expect(controls).toHaveLength(2)
    for (const id of controls) {
      expect(panelIds).toContain(id)
    }
  })

  it('blocks concurrent redeem during rebuild-identity and preserves dialog error on failure', async () => {
    mockResponse.harness = true
    mockResponse.values = [
      'CRAGR1.testtoken123456789012345678901234567890123', // code
      undefined, // successMessage
      {
        message: '设备冲突',
        code: 'auth_forbidden',
        recovery: 'host_id_collision',
      }, // error
      false, // pending
      false, // rebuilding
      true, // confirmRebuild
      null, // rebuildError
      undefined, // rebuildNotice
    ]
    const renderRedeem = () => {
      mockResponse.cursor = 0
      mockResponse.refCursor = 0
      return renderToStaticMarkup(
        <GeminiRedeemPanel
          open
          setOpen={() => {}}
          returnFocusRef={{ current: null }}
          onRedeemed={() => {}}
        />
      )
    }

    renderRedeem()
    expect(mockResponse.rebuildConfirm?.open).toBe(true)
    expect(mockResponse.rebuildConfirm?.destructive).toBe(true)

    let rejectRebuild!: (err: unknown) => void
    vi.mocked(api).mockImplementationOnce(
      () =>
        new Promise((_resolve, reject) => {
          rejectRebuild = reject
        })
    )

    mockResponse.rebuildConfirm?.handleConfirm?.()
    const duringHtml = renderRedeem()
    expect(mockResponse.rebuildConfirm?.isLoading).toBe(true)
    expect(duringHtml).toContain('disabled=""')
    expect(duringHtml).toContain('readOnly=""')
    mockResponse.redeemSubmit?.({ preventDefault: vi.fn() })
    expect(api).toHaveBeenCalledTimes(1)

    rejectRebuild(
      new ApiError('authority down', 503, {
        code: 'gemini_subscription_authority_unavailable',
      })
    )
    await Promise.resolve()
    await Promise.resolve()

    renderRedeem()
    expect(mockResponse.rebuildConfirm?.open).toBe(true)
    expect(
      renderToStaticMarkup(mockResponse.rebuildConfirm?.children as never)
    ).toContain('authority down')
  })
})
