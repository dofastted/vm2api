import { useEffect, useId, useState, type ReactNode } from 'react'
import { api, cragDeviceApi, isApiError } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import {
  monthlyFor,
  yuan,
  type AccessPassStatus,
  type CommerceRules,
  type CragPlan as Plan,
} from './crag-catalog'
import {
  commerceColumnClass,
  densityClass,
  featuredFallback,
  type ResolvedLayout,
} from './crag-layout'
import { CommercePlanContent, CommerceRulesSummary } from './crag-plan-content'

export type { CommerceRules } from './crag-catalog'

export type CommerceSelection = {
  sku: string
  slots?: number
  months?: number
  coupon?: string
  renew_order_id?: string
  include_access_pass?: boolean
}

export const paymentLabels = { wxpay: '微信支付', alipay: '支付宝' }
export type PaymentMethod = keyof typeof paymentLabels

export function CragPaymentButtons({
  channels,
  disabled,
  onPay,
}: {
  channels: readonly PaymentMethod[]
  disabled: boolean
  onPay: (channel: PaymentMethod) => void
}) {
  return (
    <div
      role='group'
      aria-label='付款方式'
      className='grid grid-cols-2 gap-2 sm:flex sm:flex-wrap'
    >
      {channels.map((channel, index) => (
        <Button
          key={channel}
          type='button'
          className='min-h-10 min-w-24 flex-1'
          variant={index === 0 ? 'default' : 'outline'}
          disabled={disabled}
          onClick={() => onPay(channel)}
        >
          {paymentLabels[channel]}
        </Button>
      ))}
    </div>
  )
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
    return '新用户需先开通一次性使用权（含赠送槽位），或一次结账同时开通使用权与扩展槽位。'
  if (code === 'shop_access_pass_already_owned')
    return '当前宿主机已拥有使用权，无需重复购买，请直接选购月度扩展槽位。'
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
  customTitle,
  device = false,
  quoteEndpoint,
  accessPassEndpoint,
  paymentMethods,
  deliveryOptions,
  onOrder,
  layout,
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
  customTitle?: string
  device?: boolean
  quoteEndpoint?: string
  accessPassEndpoint?: string
  paymentMethods: readonly PaymentMethod[]
  deliveryOptions?: ReactNode
  onOrder: (
    selection: CommerceSelection,
    price: number,
    method: PaymentMethod
  ) => void
  /** 目录声明的排版，已由 normalizeLayout 解析，缺省即缺省排版。 */
  layout: ResolvedLayout
}) {
  const id = useId()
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
  const showCustomRangeError =
    effectiveSku === 'custom' && (slotsInvalid || monthsInvalid)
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
  const extensionEstimate =
    effectiveSku === 'custom' && customEnabled && slotsCount && monthsCount
      ? slotsCount * monthsCount * rules.unit_amount_minor
      : effectiveSku === 'access_pass'
        ? 0
        : plan?.amount_minor
  const estimate =
    effectiveSku === 'access_pass'
      ? accessPassPolicy?.amount_minor
      : extensionEstimate != null
        ? extensionEstimate +
          (includeAccessPass ? (accessPassPolicy?.amount_minor ?? 0) : 0)
        : undefined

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

  const density = layout.cardDensity
  const space = densityClass[density]
  const visiblePlans = plans.filter((plan) => plan.enabled !== false)
  const featuredSku =
    layout.featuredSku &&
    visiblePlans.some((plan) => plan.sku === layout.featuredSku)
      ? layout.featuredSku
      : null

  return (
    <div className='grid gap-4 lg:grid-cols-[minmax(0,1fr)_20.5rem] lg:items-start'>
      <div className='min-w-0 space-y-3'>
        {accessPassPolicy ? (
          ownsAccessPass ? (
            <div
              role='status'
              className='flex flex-wrap items-baseline justify-between gap-x-3 gap-y-1 rounded-xl border border-emerald-500/25 bg-emerald-500/5 px-3.5 py-2.5 text-sm'
            >
              <p className='font-medium text-emerald-700 dark:text-emerald-300'>
                已拥有 {accessPassPolicy.name ?? 'CRAGGemini 使用权'}（
                {accessPassStatus?.source === 'legacy_grandfathered'
                  ? '老用户豁免'
                  : '永久有效'}
                ）
              </p>
              <p className='text-xs text-muted-foreground'>
                无需支付一次性使用权费用；可直接单独购买月度扩展槽位（
                {yuan(rules.unit_amount_minor)}
                /槽/月），历史订单继续按原锁定价格续费，支持一键切机带走全部权益。
              </p>
            </div>
          ) : accessPassError ? (
            <div
              role='alert'
              className='flex flex-wrap items-center justify-between gap-2 rounded-xl border border-destructive/30 bg-destructive/5 px-3.5 py-2.5 text-sm'
            >
              <p className='text-destructive'>{accessPassError}</p>
              <Button
                type='button'
                size='sm'
                variant='outline'
                onClick={() => setRefresh((n) => n + 1)}
              >
                重试核验
              </Button>
            </div>
          ) : !accessPassChecking ? (
            <fieldset
              className='space-y-1.5 rounded-xl border border-primary/30 bg-primary/[0.03] px-3.5 py-2.5 has-checked:border-primary has-checked:bg-primary/[0.06] has-checked:ring-1 has-checked:ring-primary/25'
              disabled={busy}
            >
              <legend className='px-1 text-xs font-semibold text-primary'>
                首次开通使用权（一次性门槛）
              </legend>
              <label
                htmlFor={`${id}-access-pass`}
                className='flex cursor-pointer items-start gap-2.5 text-sm'
              >
                <input
                  id={`${id}-access-pass`}
                  type='radio'
                  name={id}
                  className='mt-0.5 accent-primary'
                  checked={effectiveSku === 'access_pass'}
                  onChange={() => onSelect('access_pass')}
                />
                <span className='space-y-0.5'>
                  <span className='block font-semibold tabular-nums'>
                    {accessPassPolicy.name ?? 'CRAGGemini 一次性使用权'} ·{' '}
                    {yuan(accessPassPolicy.amount_minor)}
                    （赠送 {accessPassPolicy.bonus_slots} 个槽位 ·{' '}
                    {accessPassPolicy.bonus_days} 天有效）
                  </span>
                  <span className='block text-xs leading-relaxed text-muted-foreground'>
                    {accessPassPolicy.description ??
                      `一次性支付使用权门槛费，免费赠送 ${accessPassPolicy.bonus_slots} 个槽位使用 ${accessPassPolicy.bonus_days} 天（赠送槽位不计入月度续费）；也可选择下方扩展槽位一次结账同时开通。`}
                  </span>
                </span>
              </label>
            </fieldset>
          ) : (
            <p role='status' className='text-xs text-muted-foreground'>
              正在核验本机使用权状态…
            </p>
          )
        ) : null}
        {plans.length > 0 || allowRenewal ? (
          <fieldset
            className={`grid ${space.grid} ${commerceColumnClass[layout.planColumns]}`}
            disabled={busy}
          >
            <legend className='mb-1.5 text-xs font-medium text-muted-foreground'>
              固定套餐{allowRenewal ? '与续费' : ''}
            </legend>
            {visiblePlans.map((plan) => {
              const planInputId = `${id}-plan-${plan.sku}`
              return (
                <label
                  key={plan.sku}
                  htmlFor={planInputId}
                  data-density={density}
                  data-featured={plan.sku === featuredSku || undefined}
                  className={`flex items-center gap-2.5 rounded-xl border bg-card ${space.card} text-sm text-card-foreground transition-colors has-checked:border-primary has-checked:bg-primary/[0.06] has-checked:ring-1 has-checked:ring-primary/30 has-focus-visible:outline-2 has-focus-visible:outline-offset-2 has-focus-visible:outline-ring has-enabled:cursor-pointer has-enabled:hover:border-primary/50 has-disabled:opacity-60`}
                >
                  <input
                    id={planInputId}
                    type='radio'
                    name={id}
                    className='accent-primary'
                    checked={effectiveSku === plan.sku}
                    disabled={plan.remaining === 0}
                    onChange={() => onSelect(plan.sku)}
                  />
                  <CommercePlanContent
                    plan={plan}
                    density={density}
                    featured={
                      plan.sku === featuredSku
                        ? (layout.featuredLabel ?? featuredFallback)
                        : undefined
                    }
                    monthly={monthlyFor(
                      layout,
                      plan.amount_minor,
                      plan.term,
                      plan.months
                    )}
                  />
                </label>
              )
            })}
            {allowRenewal ? (
              <label
                htmlFor={`${id}-renewal`}
                className='flex cursor-pointer items-center gap-2.5 rounded-xl border bg-card px-3.5 py-3 text-sm font-medium transition-colors hover:border-primary/50 has-checked:border-primary has-checked:bg-primary/[0.06] has-checked:ring-1 has-checked:ring-primary/30'
              >
                <input
                  id={`${id}-renewal`}
                  type='radio'
                  name={id}
                  className='accent-primary'
                  checked={effectiveSku === 'renewal'}
                  onChange={() => onSelect('renewal')}
                />{' '}
                续费本机当前套餐
              </label>
            ) : null}
          </fieldset>
        ) : null}
        {customEnabled ? (
          <fieldset
            className='space-y-2.5 rounded-xl border bg-card px-3.5 py-3 transition-colors has-checked:border-primary has-checked:bg-primary/[0.03] has-checked:ring-1 has-checked:ring-primary/25'
            disabled={busy}
          >
            <legend className='px-1 text-xs font-medium text-muted-foreground'>
              {needsAccessPass
                ? '一次结账：使用权 + 加购月度扩展槽位'
                : (customTitle ??
                  (accessPassPolicy ? '月度槽位扩展' : '自定义槽位和时长'))}
            </legend>
            <label
              htmlFor={`${id}-custom-radio`}
              className='flex cursor-pointer items-center gap-2 text-sm font-medium'
            >
              <input
                id={`${id}-custom-radio`}
                type='radio'
                name={id}
                className='accent-primary'
                checked={effectiveSku === 'custom'}
                onChange={() => onSelect('custom')}
              />
              {needsAccessPass && accessPassPolicy
                ? `开通使用权（${yuan(accessPassPolicy.amount_minor)}，送 ${accessPassPolicy.bonus_slots} 槽 ${accessPassPolicy.bonus_days} 天）+ 扩展槽位`
                : accessPassPolicy
                  ? '选择自定义槽位扩展'
                  : '自定义槽位和时长'}
            </label>
            {effectiveSku === 'custom' ? (
              <div className='space-y-2.5 pt-0.5'>
                <CommerceRulesSummary rules={rules} />
                <div className='grid max-w-md grid-cols-2 gap-2.5'>
                  <div className='grid gap-1'>
                    <label
                      htmlFor={`${id}-slots`}
                      className='text-xs font-medium text-muted-foreground'
                    >
                      {needsAccessPass ? '额外扩展槽位数' : '槽位数'}
                    </label>
                    <Input
                      id={`${id}-slots`}
                      className='h-9 bg-background tabular-nums'
                      value={slots}
                      inputMode='numeric'
                      maxLength={8}
                      aria-invalid={slotsInvalid}
                      aria-describedby={
                        showCustomRangeError ? `${id}-custom-error` : undefined
                      }
                      onBlur={() => setSlotsTouched(true)}
                      onChange={(e) => setSlots(e.target.value)}
                    />
                  </div>
                  <div className='grid gap-1'>
                    <label
                      htmlFor={`${id}-months`}
                      className='text-xs font-medium text-muted-foreground'
                    >
                      月数
                    </label>
                    <Input
                      id={`${id}-months`}
                      className='h-9 bg-background tabular-nums'
                      value={months}
                      inputMode='numeric'
                      maxLength={3}
                      aria-invalid={monthsInvalid}
                      aria-describedby={
                        showCustomRangeError ? `${id}-custom-error` : undefined
                      }
                      onBlur={() => setMonthsTouched(true)}
                      onChange={(e) => setMonths(e.target.value)}
                    />
                  </div>
                </div>
                {showCustomRangeError ? (
                  <p
                    id={`${id}-custom-error`}
                    role='alert'
                    className='text-xs text-destructive'
                  >
                    槽位数须为 {rules.min_slots ?? 1}–{rules.max_slots} 的整数，
                    月份须为 {rules.min_months ?? 1}–{rules.max_months} 的整数。
                  </p>
                ) : null}
              </div>
            ) : null}
          </fieldset>
        ) : null}
        {effectiveSku === 'renewal' ? (
          <p className='rounded-lg border border-border/60 bg-muted/30 px-3 py-2 text-xs text-muted-foreground'>
            续费保留本机当前槽位额度，从现有到期日或今天（已到期时）延长；按当前售价，不占首批库存。
          </p>
        ) : null}
      </div>

      <aside className='min-w-0 space-y-3 rounded-xl border bg-muted/25 p-3.5 lg:sticky lg:top-4'>
        <div className='flex items-center justify-between gap-2'>
          <h3 className='text-xs font-semibold tracking-wide text-muted-foreground'>
            结算清单
          </h3>
          {current?.quote ? (
            <span className='text-[11px] text-emerald-600 dark:text-emerald-400'>
              报价已核验
            </span>
          ) : null}
        </div>
        {enabled ? (
          <div className='space-y-1'>
            <label
              htmlFor={`${id}-coupon`}
              className='text-xs font-medium text-muted-foreground'
            >
              优惠码（选填）
            </label>
            <div className='flex gap-1.5'>
              <Input
                id={`${id}-coupon`}
                className='h-8 min-w-0 bg-background text-xs'
                value={coupon}
                autoComplete='off'
                spellCheck={false}
                maxLength={64}
                placeholder='输入优惠码'
                onChange={(e) => setCoupon(e.target.value)}
              />
              <Button
                type='button'
                size='sm'
                variant='outline'
                className='h-8 shrink-0 px-2.5 text-xs'
                disabled={!needsApply || busy}
                onClick={() => setAppliedCoupon(coupon.trim())}
              >
                应用
              </Button>
            </div>
          </div>
        ) : null}
        <div className='space-y-2 border-t pt-2.5' aria-live='polite'>
          <dl className='grid grid-cols-[1fr_auto] gap-x-3 gap-y-1 text-xs tabular-nums'>
            {current?.quote &&
            current.quote.access_pass_amount_minor != null &&
            current.quote.access_pass_amount_minor > 0 ? (
              <>
                <dt className='text-muted-foreground'>
                  一次性使用权（送 {current.quote.bonus_slots ?? 0} 槽 ·{' '}
                  {current.quote.bonus_days ?? 30} 天）
                </dt>
                <dd>{yuan(current.quote.access_pass_amount_minor)}</dd>
                {current.quote.extension_amount_minor != null &&
                current.quote.extension_amount_minor > 0 ? (
                  <>
                    <dt className='text-muted-foreground'>
                      月度扩展槽位（{slotsCount ?? current.quote.slot_limit} 槽
                      × {monthsCount ?? current.quote.months} 个月）
                    </dt>
                    <dd>{yuan(current.quote.extension_amount_minor)}</dd>
                  </>
                ) : null}
              </>
            ) : null}
            <dt className='text-muted-foreground'>
              {current?.quote ? '优惠前' : '参考小计'}
            </dt>
            <dd>
              {current?.quote
                ? yuan(current.quote.subtotal_minor)
                : estimate != null
                  ? yuan(estimate)
                  : '—'}
            </dd>
            {current?.quote && current.quote.discount_minor > 0 ? (
              <>
                <dt className='text-muted-foreground'>
                  {current.quote.access_pass_amount_minor
                    ? '优惠（整单抵扣）'
                    : '优惠'}
                </dt>
                <dd className='text-emerald-600 dark:text-emerald-400'>
                  −{yuan(current.quote.discount_minor)}
                </dd>
              </>
            ) : null}
            <dt className='pt-1 text-sm font-medium'>应付金额</dt>
            <dd className='pt-1 text-lg font-bold tracking-tight'>
              {current?.quote ? yuan(current.quote.amount_minor) : '—'}
            </dd>
          </dl>
          {current?.quote &&
          current.quote.access_pass_amount_minor != null &&
          current.quote.access_pass_amount_minor > 0 ? (
            <p className='text-[11px] leading-relaxed text-muted-foreground'>
              {current.quote.extension_amount_minor &&
              current.quote.extension_amount_minor > 0
                ? `赠送的 ${current.quote.bonus_slots ?? 0} 个槽位 ${current.quote.bonus_days ?? 30} 天后到期不收费；后续续费仅按扩展槽位锁定原价（${yuan(current.quote.extension_amount_minor)}）计算。`
                : `一次性永久使用权；赠送的 ${current.quote.bonus_slots ?? 0} 个槽位 ${current.quote.bonus_days ?? 30} 天后到期不收费，后续可按需单独购买月度扩展槽位（${yuan(rules.unit_amount_minor)}/槽/月）。`}
            </p>
          ) : null}
          {current?.error ? (
            <div className='flex flex-wrap items-center gap-2'>
              <p className='text-xs text-destructive'>{current.error}</p>
              <Button
                size='sm'
                variant='outline'
                onClick={() => setRefresh((n) => n + 1)}
              >
                重新报价
              </Button>
            </div>
          ) : canQuote && !current ? (
            <p className='text-xs text-muted-foreground'>正在向供应方核价…</p>
          ) : needsApply ? (
            <p className='text-xs text-muted-foreground'>
              点击「应用」核对优惠码。
            </p>
          ) : null}
          {selectionUnavailable ? (
            <p className='text-xs text-muted-foreground'>
              此购买选项当前不可用，请重新选择。
            </p>
          ) : null}
        </div>
        {effectiveSku !== 'renewal' ? deliveryOptions : null}
        <CragPaymentButtons
          channels={paymentMethods}
          disabled={!canQuote || !current?.quote || busy}
          onPay={(method) => {
            if (!canQuote || busy || !current?.quote) return
            const selection: CommerceSelection = {
              sku: effectiveSku,
              ...(effectiveSku === 'custom' &&
              slotsCount !== null &&
              monthsCount !== null
                ? { slots: slotsCount, months: monthsCount }
                : {}),
              ...(includeAccessPass ? { include_access_pass: true } : {}),
              ...(appliedCoupon ? { coupon: appliedCoupon } : {}),
            }
            onOrder(selection, current.quote.amount_minor, method)
          }}
        />
      </aside>
    </div>
  )
}
