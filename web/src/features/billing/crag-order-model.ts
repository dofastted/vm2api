import type { StatusTone } from '@/types/status'
import type { CragOrderActivationRecovery } from '@/features/vm/crag-subscription-errors'
import type { CragPlan, PaymentMethod } from './crag-catalog'

export type ShopOrder = {
  sku: string
  term: CragPlan['term'] | null
  months?: number
  amount_minor: CragPlan['amount_minor'] | null
  slot_limit: CragPlan['slot_limit'] | null
  order_id: string
  created_at: number
  request_id?: string
  expected_amount_minor?: number
  payment_method: PaymentMethod
  status: 'reserved' | 'pending' | 'paid' | 'fulfilled' | 'cancelled'
  cancelable?: boolean
  activation?: {
    state:
      | 'manual'
      | 'awaiting_fulfillment'
      | 'activating'
      | 'active'
      | 'needs_attention'
      | 'ready_to_apply'
    /** 旧后端不返回；缺失时按不可重试处理。 */
    retryable?: boolean
    /** 仅指定槽的订单返回。 */
    vm_id?: string
    error_code?: string
    recovery?: CragOrderActivationRecovery
    authority_request_id?: string
    /** Unix 秒；null 表示不再自动重试；缺失表示没有失败记录。 */
    next_retry_at?: number | null
  }
}

export type ApplicationFeedback = {
  state: 'applying' | 'checking' | 'error' | 'unconfirmed' | 'success'
  text: string
}

// Order ids are randomUUID v4, which is also what makes one usable as the buyer's own
// proof when recovering an order: it cannot be guessed or enumerated.
export function isOrderId(value: string) {
  return /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/i.test(
    value
  )
}

/**
 * 由服务端负责激活、不提供兑换码的订单。没有指定槽且仍是 manual 的订单可能是
 * 等待直充，也可能是以前的兑换码订单，光看状态分不出来，所以不算在内。
 */
export function automaticOrder(order: ShopOrder) {
  return (
    !!order.activation &&
    (order.activation.state !== 'manual' || !!order.activation.vm_id)
  )
}

/**
 * 能不能手动重试只看服务端给的 retryable。指定槽的订单接口另外要求管理员本人；
 * 免登录订单用「应用到本机」重试。
 */
export function canRetryActivation(
  order: ShopOrder,
  { device, isAdmin }: { device: boolean; isAdmin: boolean }
) {
  return (
    !device &&
    order.activation?.retryable === true &&
    (!order.activation.vm_id || isAdmin)
  )
}

/** 只放行形状合法的诊断字段，避免把上游的任意文本带到页面上。 */
export function activationDiagnostics(order: ShopOrder) {
  const activation = order.activation
  if (!activation || activation.state === 'active') return null
  const code =
    typeof activation.error_code === 'string' &&
    /^[a-z][a-z0-9_]{1,63}$/.test(activation.error_code)
      ? activation.error_code
      : undefined
  if (!code && activation.state !== 'needs_attention') return null
  const recovery =
    code &&
    (activation.recovery === 'not_activated' ||
      activation.recovery === 'host_id_collision' ||
      activation.recovery === 'failed')
      ? activation.recovery
      : undefined
  const requestId =
    typeof activation.authority_request_id === 'string' &&
    isOrderId(activation.authority_request_id)
      ? activation.authority_request_id
      : undefined
  const at = activation.next_retry_at
  const nextRetryAt =
    at === null
      ? null
      : typeof at === 'number' && Number.isSafeInteger(at) && at > 0
        ? at
        : undefined
  return { code, recovery, requestId, nextRetryAt }
}

export function orderTone(order: ShopOrder): StatusTone {
  const activation = order.activation?.state
  if (order.status === 'cancelled')
    return { key: 'cancelled', cls: 'none', text: '已取消' }
  if (activation === 'active')
    return {
      key: 'active',
      cls: 'ok',
      text: order.activation?.vm_id ? '已激活' : '额度已到账',
    }
  if (order.status === 'reserved')
    return { key: 'reserved', cls: 'none', text: '待确认订单' }
  if (order.status === 'pending')
    return { key: 'pending', cls: 'caution', text: '待付款' }
  if (activationDiagnostics(order))
    return { key: 'needs_attention', cls: 'bad', text: '到账待处理' }
  if (activation === 'activating')
    return { key: 'activating', cls: 'caution', text: '正在激活' }
  if (activation === 'ready_to_apply')
    return { key: 'ready_to_apply', cls: 'caution', text: '待应用到本机' }
  return order.status === 'paid'
    ? { key: 'paid', cls: 'caution', text: '已付款，等待到账' }
    : { key: 'fulfilled', cls: 'none', text: '已交付' }
}

export function countOrders(orders: readonly ShopOrder[]) {
  const live = orders.filter((order) => order.status !== 'cancelled')
  return {
    total: orders.length,
    pending: live.filter(
      (order) => order.status === 'pending' || order.status === 'reserved'
    ).length,
    attention: live.filter(
      (order) =>
        order.activation?.state === 'ready_to_apply' ||
        !!activationDiagnostics(order)
    ).length,
  }
}

const MINUTE = 60
const DAY = 24 * 60 * MINUTE

/**
 * 付款后要在摘要下方展示进度的那一单（最近一笔）。
 *
 * 后台的到账重试窗口是 24 小时，更早的订单只留在订单列表里。没有失败记录的
 * manual 订单可能是兑换码订单，只在刚付款的十分钟内当作「正在到账」。
 */
export function progressOrder(
  orders: readonly ShopOrder[] | undefined,
  dismissed: string | undefined,
  now = Math.floor(Date.now() / 1000)
) {
  return orders?.find((order) => {
    if (order.status !== 'paid' && order.status !== 'fulfilled') return false
    if (order.order_id === dismissed) return false
    const age = now - order.created_at
    const state = order.activation?.state
    if (state === 'active') return age < 30 * MINUTE
    if (age >= DAY) return false
    if (order.sku === 'renewal' && order.status === 'fulfilled') return false
    if (!order.activation) return false
    return (
      state !== 'manual' || !!activationDiagnostics(order) || age < 10 * MINUTE
    )
  })
}

/** 需要在后台轮询的一单：刚下单待付款，或已付款还没到账。 */
export function watchedOrder(
  orders: readonly ShopOrder[] | undefined,
  now = Math.floor(Date.now() / 1000)
) {
  const current = progressOrder(orders, undefined, now)
  if (
    current &&
    current.activation?.state !== 'active' &&
    current.activation?.state !== 'ready_to_apply'
  )
    return current.order_id
  return orders?.find(
    (order) =>
      order.status === 'pending' && now - order.created_at < 30 * MINUTE
  )?.order_id
}
