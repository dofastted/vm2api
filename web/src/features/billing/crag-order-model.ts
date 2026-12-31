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
    retryable?: boolean
    vm_id?: string
    error_code?: string
    recovery?: CragOrderActivationRecovery
    authority_request_id?: string
    next_retry_at?: number | null
  }
}

export type ApplicationFeedback = {
  state: 'applying' | 'checking' | 'error' | 'unconfirmed' | 'success'
  text: string
}

export function isOrderId(value: string) {
  return /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/i.test(
    value
  )
}

export function automaticOrder(order: ShopOrder) {
  return (
    !!order.activation &&
    (order.activation.state !== 'manual' || !!order.activation.vm_id)
  )
}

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
