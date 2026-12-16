import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import type { CragCloudOrdersResponse } from '@/features/vm/queries'
import { CragCloudOrdersPanel } from './crag-cloud-orders'

const HOST_ID = 'a1'.repeat(32)

const mockResponse = vi.hoisted(() => ({
  data: undefined as CragCloudOrdersResponse | undefined,
  isError: false,
}))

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

    expect(html).toContain(HOST_ID)
    expect(html).toContain('迁移宿主机 ID')
    expect(html).toContain('已绑定兑换券 1 张有效 / 共 2 张')
    expect(html).toContain('ord-buy-001')
    expect(html).toContain('新购')
    expect(html).toContain('原价续费')
    expect(html).toContain('一键原价续费 (¥29)')
    expect(html).toContain('支付宝')
    expect(html).toContain('微信支付')
  })

  it('renders CRAGGemini ledger heading and seat unit when product=craggemini', () => {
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

    expect(html).toContain('CRAGGemini 原子订单与宿主机身份')
    expect(html).toContain('10 授权名额')
    expect(html).toContain('ord-gem-001')
    expect(html).toContain('一键原价续费 (¥99)')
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
    expect(html).not.toContain('一键原价续费 (¥20)')
    expect(html).toContain('赠席额度')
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
    expect(html).toContain('一键原价续费 (¥60)')
    expect(html).not.toContain('一键原价续费 (¥100)')
    expect(html).not.toContain('一键原价续费 (¥140)')
  })
})
