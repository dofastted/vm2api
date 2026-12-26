import type { PresentationLayout } from './crag-layout'

export type AccessPassPolicy = {
  enabled: boolean
  amount_minor: number
  bonus_slots: number
  bonus_days: number
  name?: string
  description?: string
}

export type AccessPassStatus = {
  host_id?: string
  required: boolean
  owned: boolean
  source?: 'purchased' | 'legacy_grandfathered' | 'admin_granted' | string
  bonus_slots: number
  bonus_expires_at?: number
  granted_at?: number
  order_id?: string
}

export type CommerceRules = {
  unit_amount_minor: number
  max_amount_minor: number
  min_months?: number
  max_months: number
  min_slots?: number
  max_slots: number
  custom_enabled?: boolean
  custom_renewable?: boolean
  access_pass?: AccessPassPolicy
}

export type CragProduct = 'crag-v2' | 'craggemini'

export type CragPlan = {
  sku: string
  term: string
  amount_minor: number
  slot_limit: number | 'unlimited'
  remaining?: number | null
  stock?: number
  renewable?: boolean
  name?: string
  description?: string
  enabled?: boolean
  months?: number
  product?: CragProduct
  stackable?: boolean
}

export type DraftPlan = Omit<CragPlan, 'amount_minor' | 'slot_limit'> & {
  amount_minor: number | null
  slot_limit: number | 'unlimited' | null
}

/** 界面上的产品名。接口、错误码和查询参数里的产品标识不变。 */
export const productNames: Record<CragProduct, string> = {
  'crag-v2': 'CRAG',
  craggemini: 'CRAG Gemini',
}

export const copyDefaults = {
  title: '订阅 CRAG',
  description: '同时跑几个槽，就买几个槽位。',
  plans_title: '需要几个槽位',
  orders_title: '订单',
  custom_title: '自定义槽位和时长',
  unavailable_text: '当前暂停收款。可以先比较套餐，已有订阅不受影响。',
  empty_plans_text: '暂时没有可购买的套餐，已有订阅不受影响。',
  empty_orders_text: '还没有订单。付款后，订单和到期时间会出现在这里。',
}
export type CopyKey = keyof typeof copyDefaults
export const copyLabels: Record<CopyKey, string> = {
  title: '页面标题',
  description: '页面说明',
  plans_title: '套餐区标题',
  orders_title: '订单区标题',
  custom_title: '自定义购买标题',
  unavailable_text: '停售提示',
  empty_plans_text: '无套餐提示',
  empty_orders_text: '无历史订单提示',
}
/** 目录没有给文案时的缺省值。正式页与画布都从这里取，两边不会各写一份。 */
export function defaultCopy(key: CopyKey, product: CragProduct): string {
  if (product === 'craggemini') {
    if (key === 'title') return '订阅 CRAG Gemini'
    if (key === 'description') return '接入几个 OAuth 环境，就买几个槽位。'
  }
  return copyDefaults[key]
}

export const paymentLabels = { wxpay: '微信支付', alipay: '支付宝' } as const
export type PaymentMethod = keyof typeof paymentLabels

export type Presentation = Partial<Record<CopyKey, string>> & {
  layout?: PresentationLayout | null
}

const money = new Intl.NumberFormat('zh-CN', {
  style: 'currency',
  currency: 'CNY',
  maximumFractionDigits: 2,
  minimumFractionDigits: 0,
})
export const yuan = (minor: number) => money.format(minor / 100)

const terms = { '1m': '月卡', '3m': '季卡', '1y': '年卡' }
export function termLabel(term: string | null, sku: string, months?: number) {
  if (sku === 'access_pass') return '一次性使用权'
  if (months != null)
    return `${sku === 'renewal' ? '续费 · ' : ''}${months} 个月`
  const duration =
    term &&
    (/^[1-9][0-9]*m$/.test(term)
      ? `${term.slice(0, -1)} 个月`
      : terms[term as keyof typeof terms])
  if (sku === 'renewal') return duration ? `续费 · ${duration}` : '续费'
  return (term && terms[term as keyof typeof terms]) || duration || sku
}

export function formatPlanDetails(
  amountMinor: number | null,
  slotLimit: DraftPlan['slot_limit']
) {
  return {
    price: amountMinor != null ? yuan(amountMinor) : '未定价',
    quota:
      slotLimit === 'unlimited'
        ? '不限槽位'
        : slotLimit != null
          ? `${slotLimit} 个槽位`
          : '槽位待填写',
  }
}

/**
 * 套餐覆盖的月数。沿用既有推导：显式 months 优先，否则从 term 解析，
 * 无法判定时按 1 个月处理（折合月价因此不会显示）。
 */
export function planMonths(term: string | null, months?: number): number {
  if (months != null && Number.isSafeInteger(months) && months >= 1)
    return months
  if (term === '1y') return 12
  if (term && /^[1-9][0-9]*m$/.test(term)) return Number(term.slice(0, -1))
  return 1
}

/**
 * 折合月价。只对跨月套餐有意义：月卡（months <= 1）或未定价时返回 null，
 * 由调用方决定不渲染。
 */
export function monthlyPrice(
  amountMinor: number | null,
  months: number
): string | null {
  if (amountMinor == null || months <= 1) return null
  return yuan(amountMinor / months)
}
