import { describe, expect, it } from 'vitest'
import {
  activationDiagnostics,
  canRetryActivation,
  countOrders,
  orderTone,
  progressOrder,
  watchedOrder,
  type ShopOrder,
} from './crag-order-model'

const NOW = 1_800_000_000
const ID = '6945109e-80be-4d23-9793-68ba195765ce'

function order(
  activation?: ShopOrder['activation'],
  extra: Partial<ShopOrder> = {}
): ShopOrder {
  return {
    order_id: 'order-1',
    sku: 'quarter',
    term: '3m',
    amount_minor: 600,
    slot_limit: 2,
    created_at: NOW - 60,
    payment_method: 'alipay',
    status: 'fulfilled',
    ...(activation ? { activation } : {}),
    ...extra,
  }
}

describe('手动重试', () => {
  const admin = { device: false, isAdmin: true }
  const buyer = { device: false, isAdmin: false }

  it('只看服务端的 retryable，缺失按不可重试处理', () => {
    const state = 'needs_attention' as const
    expect(canRetryActivation(order({ state, retryable: true }), buyer)).toBe(
      true
    )
    expect(canRetryActivation(order({ state, retryable: false }), admin)).toBe(
      false
    )
    expect(canRetryActivation(order({ state }), admin)).toBe(false)
    expect(canRetryActivation(order(), admin)).toBe(false)
  })

  it('指定槽的订单还要求管理员，免登录订单不走这个接口', () => {
    const pinned = order({
      state: 'needs_attention',
      retryable: true,
      vm_id: 'vm-a',
    })
    expect(canRetryActivation(pinned, admin)).toBe(true)
    expect(canRetryActivation(pinned, buyer)).toBe(false)
    expect(
      canRetryActivation(order({ state: 'manual', retryable: true }), {
        device: true,
        isAdmin: false,
      })
    ).toBe(false)
  })
})

describe('失败诊断', () => {
  it('保留错误码、请求 ID，并区分「不再自动重试」和「没有记录」', () => {
    const base = {
      state: 'needs_attention' as const,
      error_code: 'auth_forbidden',
      recovery: 'failed' as const,
      authority_request_id: ID,
    }
    expect(
      activationDiagnostics(order({ ...base, next_retry_at: null }))
    ).toEqual({
      code: 'auth_forbidden',
      recovery: 'failed',
      requestId: ID,
      nextRetryAt: null,
    })
    expect(
      activationDiagnostics(order({ ...base, next_retry_at: NOW }))?.nextRetryAt
    ).toBe(NOW)
    expect(activationDiagnostics(order(base))?.nextRetryAt).toBeUndefined()
  })

  it('形状不对的上游文本不进入页面，已到账的不报错', () => {
    const secret = `CRAGR1.${'x'.repeat(43)}`
    expect(
      activationDiagnostics(
        order({
          state: 'needs_attention',
          error_code: secret,
          authority_request_id: secret,
          next_retry_at: -1,
        })
      )
    ).toEqual({
      code: undefined,
      recovery: undefined,
      requestId: undefined,
      nextRetryAt: undefined,
    })
    expect(
      activationDiagnostics(
        order({ state: 'active', error_code: 'auth_forbidden' })
      )
    ).toBeNull()
    // 直充订单失败后仍是 manual，靠错误码识别。
    expect(
      orderTone(order({ state: 'manual', error_code: 'auth_forbidden' })).text
    ).toBe('到账待处理')
  })
})

describe('付款后的进度', () => {
  it('显示最近一笔已付款的订单，关闭后不再出现', () => {
    const paid = order({ state: 'activating' }, { status: 'paid' })
    const list = [order(undefined, { status: 'pending' }), paid]
    expect(progressOrder(list, undefined, NOW)).toBe(paid)
    expect(progressOrder(list, 'order-1', NOW)).toBeUndefined()
    expect(progressOrder(undefined, undefined, NOW)).toBeUndefined()
  })

  it('旧订单和以前的兑换码订单不占首屏', () => {
    const at = (age: number, activation: ShopOrder['activation']) =>
      progressOrder(
        [order(activation, { created_at: NOW - age })],
        undefined,
        NOW
      )
    expect(at(60, { state: 'manual' })).toBeDefined()
    expect(at(3600, { state: 'manual' })).toBeUndefined()
    expect(
      at(3600, { state: 'manual', error_code: 'auth_forbidden' })
    ).toBeDefined()
    expect(at(90_000, { state: 'needs_attention' })).toBeUndefined()
    expect(at(3600, { state: 'active' })).toBeUndefined()
  })

  it('只轮询还没有结果的订单', () => {
    const pending = order(undefined, { status: 'pending' })
    expect(watchedOrder([pending], NOW)).toBe('order-1')
    expect(
      watchedOrder([{ ...pending, created_at: NOW - 3600 }], NOW)
    ).toBeUndefined()
    expect(watchedOrder([order({ state: 'activating' })], NOW)).toBe('order-1')
    for (const state of ['active', 'ready_to_apply'] as const)
      expect(watchedOrder([order({ state })], NOW)).toBeUndefined()
  })
})

it('订单摘要分别数待付款和待处理，已取消的只计入总数', () => {
  expect(
    countOrders([
      order(undefined, { status: 'pending' }),
      order(undefined, { status: 'reserved' }),
      order({ state: 'ready_to_apply' }),
      order({ state: 'needs_attention' }),
      order({ state: 'needs_attention' }, { status: 'cancelled' }),
    ])
  ).toEqual({ total: 5, pending: 2, attention: 2 })
})
