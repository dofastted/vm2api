import { useEffect, useState, type ReactNode } from 'react'
import { api, cragDeviceApi, isApiError } from '@/lib/api'
import { Button } from '@/components/ui/button'
import {
  BuyPanel,
  CouponRow,
  buildBill,
  type PassState,
} from './crag-buy-panel'
import type {
  AccessPassStatus,
  CommerceRules,
  CopyKey,
  CragPlan as Plan,
  PaymentMethod,
} from './crag-catalog'
import type { ResolvedLayout } from './crag-layout'
import type { FoldId } from './crag-store-view'

export type { CommerceRules, PaymentMethod } from './crag-catalog'

export type CommerceSelection = {
  sku: string
  slots?: number
  months?: number
  coupon?: string
  renew_order_id?: string
  include_access_pass?: boolean
}

type Quote = {
  sku: string
  months: number
  slot_limit: Plan['slot_limit']
  subtotal_minor: number
  discount_minor: number
  amount_minor: number
  access_pass_amount_minor?: number
  extension_amount_minor?: number
  bonus_slots?: number
  bonus_days?: number
}

function count(value: string, min: number, max: number) {
  if (!/^\d+$/.test(value)) return null
  const quantity = Number(value)
  return Number.isSafeInteger(quantity) && quantity >= min && quantity <= max
    ? quantity
    : null
}

export function quoteProblem(error: unknown) {
  if (!isApiError(error)) return '暂时无法确认报价，请重试。'
  const code = error.code ?? ''
  if (code === 'shop_device_unavailable')
    return '无法读取本机宿主设备 ID，请让管理员检查宿主 ID 文件和 Docker 只读挂载，再操作原订单。'
  if (code === 'shop_host_identity_changed')
    return '当前宿主设备 ID 与原订阅不一致。请恢复原宿主 ID 配置，不要重复下单或付款。'
  if (code === 'shop_private_storage_unavailable')
    return '订单私有存储不可用。请让管理员检查数据目录和原收据密钥，再操作原订单。'
  if (code === 'shop_device_checkout_required')
    return '请允许浏览器 Cookie，刷新设备购买页后重试。'
  if (code === 'shop_order_recover_conflict')
    return '本浏览器已有一笔来自同一次结账的订单。请在另一个浏览器找回，或联系管理员核对这两笔订单。'
  if (code === 'shop_access_pass_required')
    return '本机还没有一次性使用权，请和槽位一起结账，或先只开通使用权。'
  if (code === 'shop_access_pass_already_owned')
    return '本机已有一次性使用权，不用再买，请直接选槽位。'
  if (code.includes('coupon'))
    return '优惠码不可用、次数已用完，或优惠后金额低于 ¥0.01。'
  if (/stock|sold_out|inventory/.test(code)) return '此档首批名额已售罄。'
  if (/renew/.test(code))
    return '无法为本机当前套餐续费。请刷新订阅并核对套餐续费设置。'
  if (/limit|amount|price|cap/.test(code))
    return '应付金额超出允许范围，或报价已变动。请调整组合或重新报价。'
  return '暂时无法确认报价，请重试。'
}

export function CragCommerce({
  rules,
  plans,
  sku,
  onSelect,
  allowRenewal,
  enabled,
  busy,
  initialQuoteKey,
  catalogKey,
  copy,
  device = false,
  quoteEndpoint,
  accessPassEndpoint,
  paymentMethods,
  method,
  onMethod,
  deliveryOptions,
  onOrder,
  layout,
  detailOpen,
  onToggle,
  side,
}: {
  rules: CommerceRules
  plans: Plan[]
  sku: string
  onSelect: (sku: string) => void
  allowRenewal: boolean
  enabled: boolean
  busy: boolean
  initialQuoteKey: number
  catalogKey?: string
  copy: (key: CopyKey) => ReactNode
  device?: boolean
  quoteEndpoint?: string
  accessPassEndpoint?: string
  paymentMethods: readonly PaymentMethod[]
  method: PaymentMethod | undefined
  onMethod: (method: PaymentMethod) => void
  deliveryOptions?: ReactNode
  onOrder: (
    selection: CommerceSelection,
    price: number,
    method: PaymentMethod
  ) => void
  /** 目录声明的排版，已由 normalizeLayout 解析，缺省即缺省排版。 */
  layout: ResolvedLayout
  detailOpen: boolean
  onToggle: (id: FoldId) => void
  side?: ReactNode
}) {
  const [slots, setSlots] = useState(String(rules.min_slots ?? 1))
  const [months, setMonths] = useState(String(rules.min_months ?? 1))
  const [coupon, setCoupon] = useState('')
  const [appliedCoupon, setAppliedCoupon] = useState('')
  const [refresh, setRefresh] = useState(0)
  const [result, setResult] = useState<{
    key: string
    quote?: Quote
    error?: string
  }>()
  const [accessPassState, setAccessPassState] = useState<{
    key: string
    status?: AccessPassStatus
    error?: string
  }>()
  // Keep these after existing useState calls so unit tests indexing hook state remain aligned.
  const [slotsTouched, setSlotsTouched] = useState(false)
  const [monthsTouched, setMonthsTouched] = useState(false)
  const [couponOpen, setCouponOpen] = useState(false)
  const accessPassPolicy = rules.access_pass?.enabled
    ? rules.access_pass
    : undefined
  const accessPassFetchKey =
    accessPassPolicy && accessPassEndpoint && !device
      ? `${accessPassEndpoint}:${initialQuoteKey}:${refresh}`
      : ''
  useEffect(() => {
    if (!accessPassFetchKey || !accessPassEndpoint) return
    const controller = new AbortController()
    void api<AccessPassStatus>(accessPassEndpoint, {
      signal: controller.signal,
      cache: 'no-store',
    }).then(
      (status) => {
        if (!controller.signal.aborted) {
          setAccessPassState({ key: accessPassFetchKey, status })
        }
      },
      (error: unknown) => {
        if (!controller.signal.aborted) {
          setAccessPassState({
            key: accessPassFetchKey,
            error: quoteProblem(error),
          })
        }
      }
    )
    return () => controller.abort()
  }, [accessPassEndpoint, accessPassFetchKey])

  const accessPassStatus =
    accessPassFetchKey && accessPassState?.key === accessPassFetchKey
      ? accessPassState.status
      : undefined
  const accessPassError =
    accessPassFetchKey && accessPassState?.key === accessPassFetchKey
      ? accessPassState.error
      : undefined
  const accessPassChecking =
    Boolean(accessPassFetchKey) && accessPassState?.key !== accessPassFetchKey
  const ownsAccessPass = Boolean(accessPassStatus?.owned)
  const needsAccessPass =
    Boolean(accessPassPolicy) &&
    !accessPassChecking &&
    !accessPassError &&
    !ownsAccessPass

  const customEnabled = rules.custom_enabled !== false
  const effectiveSku =
    accessPassPolicy && sku === 'access_pass' && ownsAccessPass
      ? customEnabled
        ? 'custom'
        : (plans.find((p) => p.enabled !== false)?.sku ?? '')
      : sku
  const includeAccessPass =
    needsAccessPass &&
    effectiveSku !== 'access_pass' &&
    effectiveSku !== 'renewal'
  const slotsCount = count(slots, rules.min_slots ?? 1, rules.max_slots)
  const monthsCount = count(months, rules.min_months ?? 1, rules.max_months)
  const slotsInvalid = slotsTouched && slotsCount === null
  const monthsInvalid = monthsTouched && monthsCount === null
  const plan = plans.find(
    (plan) => plan.sku === effectiveSku && plan.enabled !== false
  )
  const authorizedRenewal = effectiveSku === 'renewal' && allowRenewal
  const available =
    authorizedRenewal ||
    (effectiveSku === 'access_pass'
      ? needsAccessPass
      : effectiveSku === 'custom'
        ? customEnabled && slotsCount !== null && monthsCount !== null
        : !!plan && plan.remaining !== 0)
  const needsApply = coupon.trim() !== appliedCoupon
  const body = JSON.stringify({
    sku: effectiveSku,
    ...(effectiveSku === 'custom'
      ? { slots: slotsCount, months: monthsCount }
      : {}),
    ...(includeAccessPass ? { include_access_pass: true } : {}),
    ...(appliedCoupon ? { coupon: appliedCoupon } : {}),
  })
  const key = JSON.stringify([
    body,
    refresh,
    initialQuoteKey,
    catalogKey,
    plan,
    rules,
    ownsAccessPass,
  ])
  const current =
    result?.key === key && !needsApply && available ? result : undefined
  const canQuote =
    enabled &&
    available &&
    !needsApply &&
    !accessPassChecking &&
    !accessPassError
  const quote = current?.quote

  useEffect(() => {
    if (!canQuote) return
    const controller = new AbortController()
    const timer = window.setTimeout(() => {
      const quoteRequest = device ? cragDeviceApi<Quote> : api<Quote>
      void quoteRequest(
        device ? '/quote' : (quoteEndpoint ?? '/api/panel/crag-shop/quote'),
        {
          method: 'POST',
          body,
          signal: controller.signal,
          cache: 'no-store',
        }
      ).then(
        (quote) => {
          if (controller.signal.aborted) return
          if (
            quote.sku !== effectiveSku ||
            !Number.isSafeInteger(quote.amount_minor) ||
            quote.amount_minor < 1 ||
            quote.amount_minor > rules.max_amount_minor ||
            !Number.isSafeInteger(quote.subtotal_minor) ||
            !Number.isSafeInteger(quote.discount_minor) ||
            quote.discount_minor < 0 ||
            quote.subtotal_minor - quote.discount_minor !== quote.amount_minor
          ) {
            setResult({ key, error: '报价不完整，请重试。' })
            return
          }
          setResult({ key, quote })
        },
        (error: unknown) => {
          if (!controller.signal.aborted)
            setResult({ key, error: quoteProblem(error) })
        }
      )
    }, 300)
    return () => {
      window.clearTimeout(timer)
      controller.abort()
    }
  }, [
    body,
    canQuote,
    device,
    effectiveSku,
    key,
    quoteEndpoint,
    rules.max_amount_minor,
  ])

  const selectionUnavailable =
    !available &&
    !accessPassChecking &&
    (effectiveSku !== 'custom' || !customEnabled)

  const visiblePlans = plans.filter((plan) => plan.enabled !== false)
  const pass: PassState = !accessPassPolicy
    ? 'none'
    : accessPassChecking
      ? 'checking'
      : accessPassError
        ? 'error'
        : ownsAccessPass
          ? 'owned'
          : 'needed'
  const bill = buildBill({
    sku: effectiveSku,
    plans: visiblePlans,
    rules,
    slots: slotsCount,
    months: monthsCount,
    includePass: includeAccessPass,
    quote,
  })
  const canPay = canQuote && !!quote && !busy && !!method

  const message = accessPassError ? (
    <Problem
      text={accessPassError}
      action='重试核验'
      onRetry={() => setRefresh((n) => n + 1)}
    />
  ) : current?.error ? (
    <Problem
      text={current.error}
      action='重新报价'
      onRetry={() => setRefresh((n) => n + 1)}
    />
  ) : (
    <p role='status' className='text-[13px] text-muted-foreground empty:hidden'>
      {accessPassChecking
        ? '正在核对本机的使用权…'
        : selectionUnavailable
          ? '此购买选项当前不可用，请重新选择。'
          : canQuote && !current
            ? '正在向供应方核价…'
            : needsApply && enabled
              ? '点「使用」核对优惠码后再付款。'
              : null}
    </p>
  )

  return (
    <BuyPanel
      copy={copy}
      plans={visiblePlans}
      rules={rules}
      layout={layout}
      sku={effectiveSku}
      onSelect={onSelect}
      allowRenewal={allowRenewal}
      pass={pass}
      custom={{
        slots,
        months,
        slotsInvalid: effectiveSku === 'custom' && slotsInvalid,
        monthsInvalid: effectiveSku === 'custom' && monthsInvalid,
        onSlots: setSlots,
        onMonths: setMonths,
        onSlotsBlur: () => setSlotsTouched(true),
        onMonthsBlur: () => setMonthsTouched(true),
      }}
      bill={bill}
      quoted={!!quote}
      status={message}
      coupon={
        enabled ? (
          <CouponRow
            open={couponOpen || !!coupon || !!appliedCoupon}
            value={coupon}
            applied={appliedCoupon}
            disabled={busy}
            onOpen={() => setCouponOpen(true)}
            onChange={setCoupon}
            onApply={() => setAppliedCoupon(coupon.trim())}
            onRemove={() => {
              setCoupon('')
              setAppliedCoupon('')
            }}
          />
        ) : null
      }
      pay={{
        methods: paymentMethods,
        method,
        onMethod,
        disabled: !canPay,
        busy,
        closedText: enabled ? undefined : '暂不可下单',
        onPay: () => {
          if (!canPay || !quote || !method) return
          onOrder(
            {
              sku: effectiveSku,
              ...(effectiveSku === 'custom' &&
              slotsCount !== null &&
              monthsCount !== null
                ? { slots: slotsCount, months: monthsCount }
                : {}),
              ...(includeAccessPass ? { include_access_pass: true } : {}),
              ...(appliedCoupon ? { coupon: appliedCoupon } : {}),
            },
            quote.amount_minor,
            method
          )
        },
      }}
      disabled={busy}
      detailOpen={detailOpen}
      onToggle={onToggle}
      detailExtra={effectiveSku !== 'renewal' ? deliveryOptions : null}
      side={side}
    />
  )
}

function Problem({
  text,
  action,
  onRetry,
}: {
  text: string
  action: string
  onRetry: () => void
}) {
  return (
    <div role='alert' className='grid justify-items-start gap-1.5'>
      <p className='text-[13px] text-destructive'>{text}</p>
      <Button type='button' size='sm' variant='outline' onClick={onRetry}>
        {action}
      </Button>
    </div>
  )
}
