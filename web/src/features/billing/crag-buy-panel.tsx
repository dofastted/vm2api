import { useId, type ReactNode } from 'react'
import { Minus, Plus } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import {
  monthlyPrice,
  paymentLabels,
  planMonths,
  yuan,
  type AccessPassPolicy,
  type CommerceRules,
  type CopyKey,
  type DraftPlan,
  type PaymentMethod,
} from './crag-catalog'
import {
  densityClass,
  featuredFallback,
  join,
  planColumnClass,
  type ResolvedLayout,
} from './crag-layout'
import { StoreFold, StoreSegment, type FoldId } from './crag-store-view'

/*
 * 选购面板：左边选方案，右边应付金额，下面折叠计价明细。
 * 正式页传服务端报价，画布传草稿估价；排版与文案只在这里写一次。
 */

export type SpecialSku = 'custom' | 'access_pass' | 'renewal'

/** none=目录没开；needed=要一起开通；owned=本机已有。 */
export type PassState = 'none' | 'checking' | 'error' | 'needed' | 'owned'

export type Bill = {
  label: string
  spec: string
  lines: Array<{ key: string; title: string; note: string; amount: number }>
  discount: number
  total?: number
}

type QuoteAmounts = {
  subtotal_minor: number
  discount_minor: number
  amount_minor: number
  access_pass_amount_minor?: number
}

/** 画布的可编辑插槽。正式页不传，对应位置就是纯文本。 */
export type PlanEditor = {
  name: (plan: DraftPlan) => ReactNode
  description: (plan: DraftPlan) => ReactNode
  price: (plan: DraftPlan, text: string) => ReactNode
  featured: (label: string) => ReactNode
  tools?: (plan: DraftPlan, featured: boolean) => ReactNode
  passName: (pass: AccessPassPolicy) => ReactNode
  passDescription: (pass: AccessPassPolicy) => ReactNode
  passPrice: (pass: AccessPassPolicy, text: string) => ReactNode
}

export const passFallbackName = '一次性使用权'
export const passFallbackDescription =
  '首次使用前开通一次，之后只按槽位付款。默认和套餐一起结账。'

const slotCount = (limit: DraftPlan['slot_limit']) =>
  limit === 'unlimited' ? '不限槽' : limit ? `${limit} 槽` : '槽位待填写'

const monthsText = (months: number) =>
  months % 12 === 0 ? `${months / 12} 年` : `${months} 个月`

/** 草稿里 0 或负数表示还没填，不能显示成 ¥0。 */
const priced = (amount: number | null) =>
  amount != null && amount > 0 ? amount : null

export function planName(plan: DraftPlan) {
  return (
    plan.name ||
    `${slotCount(plan.slot_limit)} · ${monthsText(planMonths(plan.term, plan.months))}`
  )
}

/** 默认选中：推荐套餐优先，其次第一个有货的。两边用同一条规则。 */
export function defaultSku(
  plans: readonly DraftPlan[],
  customEnabled: boolean,
  featuredSku: string | null
): string | undefined {
  const sellable = plans.filter(
    (plan) => plan.enabled !== false && plan.remaining !== 0
  )
  return (
    sellable.find((plan) => plan.sku === featuredSku)?.sku ??
    sellable[0]?.sku ??
    (customEnabled
      ? 'custom'
      : plans.find((plan) => plan.enabled !== false)?.sku)
  )
}

/** 账单行。有服务端报价就以报价为准，否则按目录价估算。 */
export function buildBill({
  sku,
  plans,
  rules,
  slots,
  months,
  includePass,
  quote,
}: {
  sku: string
  plans: readonly DraftPlan[]
  rules?: CommerceRules | null
  slots: number | null
  months: number | null
  includePass: boolean
  quote?: QuoteAmounts
}): Bill {
  const pass = rules?.access_pass?.enabled ? rules.access_pass : undefined
  const lines: Bill['lines'] = []
  let label = '还没有选择'
  let spec = ''
  let base: number | undefined
  const plan = plans.find((item) => item.sku === sku && item.enabled !== false)
  if (sku === 'custom' && rules && rules.custom_enabled !== false) {
    label = '自定义'
    if (slots && months) {
      spec = `${slots} 个槽位 · ${months} 个月`
      base = slots * months * rules.unit_amount_minor
      lines.push({
        key: 'custom',
        title: '自定义槽位',
        note: `${slots} 槽 × ${months} 个月 × ${yuan(rules.unit_amount_minor)}`,
        amount: base,
      })
    }
  } else if (sku === 'renewal') {
    label = '续费当前套餐'
    spec = '槽位不变，到期时间顺延'
    if (quote) {
      base = quote.subtotal_minor
      lines.push({
        key: 'renewal',
        title: '续费当前套餐',
        note: '按现在的售价，不占首批库存',
        amount: base,
      })
    }
  } else if (sku === 'access_pass' && pass) {
    label = pass.name || passFallbackName
    spec = `送 ${pass.bonus_slots} 个槽位 ${pass.bonus_days} 天`
    base = 0
  } else if (plan) {
    const term = monthsText(planMonths(plan.term, plan.months))
    label = planName(plan)
    spec = `${plan.slot_limit === 'unlimited' ? '不限槽位' : plan.slot_limit ? `${plan.slot_limit} 个槽位` : '槽位待填写'} · ${term}`
    const amount = priced(plan.amount_minor)
    if (amount != null) {
      base = amount
      lines.push({ key: plan.sku, title: label, note: spec, amount })
    }
  }
  if (pass && base != null && (includePass || sku === 'access_pass'))
    lines.push({
      key: 'access_pass',
      title: pass.name || passFallbackName,
      note: `送 ${pass.bonus_slots} 个槽位 ${pass.bonus_days} 天，只需开通一次`,
      amount: quote?.access_pass_amount_minor ?? pass.amount_minor,
    })
  // 核价后槽位那一行也以服务端为准，避免逐项金额和应付对不上。
  if (quote && lines[0] && lines[0].key !== 'access_pass')
    lines[0].amount =
      quote.subtotal_minor -
      (lines.length > 1 ? (quote.access_pass_amount_minor ?? 0) : 0)
  const sum = lines.reduce((total, line) => total + line.amount, 0)
  return {
    label,
    spec,
    lines,
    discount: quote?.discount_minor ?? 0,
    total:
      quote?.amount_minor ??
      (lines.length && Number.isSafeInteger(sum) ? sum : undefined),
  }
}

function Stepper({
  id,
  label,
  value,
  min,
  max,
  invalid,
  describedBy,
  onChange,
  onBlur,
}: {
  id: string
  label: string
  value: string
  min: number
  max: number
  invalid: boolean
  describedBy?: string
  onChange?: (value: string) => void
  onBlur?: () => void
}) {
  const current = /^\d+$/.test(value) ? Number(value) : min
  const move = (next: number) =>
    onChange?.(String(Math.min(max, Math.max(min, next))))
  const step = (delta: number, name: string, icon: ReactNode) => (
    <button
      type='button'
      aria-label={`${label}${name}`}
      disabled={!onChange || (delta < 0 ? current <= min : current >= max)}
      className='grid size-10 shrink-0 cursor-pointer place-items-center rounded-md border bg-background transition-colors outline-none hover:bg-accent focus-visible:ring-[3px] focus-visible:ring-ring/50 disabled:cursor-default disabled:opacity-45 pointer-coarse:size-11'
      onClick={() => move(current + delta)}
    >
      {icon}
    </button>
  )
  return (
    <div className='flex items-center gap-3'>
      <label htmlFor={id} className='w-14 shrink-0 text-sm font-medium'>
        {label}
      </label>
      <div className='flex items-center gap-1.5'>
        {step(-1, '减 1', <Minus aria-hidden className='size-4' />)}
        <Input
          id={id}
          className='h-10 w-20 bg-background text-center tabular-nums'
          value={value}
          inputMode='numeric'
          autoComplete='off'
          maxLength={8}
          readOnly={!onChange}
          aria-invalid={invalid}
          aria-describedby={describedBy}
          onBlur={onBlur}
          onChange={(event) => onChange?.(event.target.value)}
        />
        {step(1, '加 1', <Plus aria-hidden className='size-4' />)}
      </div>
      <span className='text-[13px] text-muted-foreground tabular-nums'>
        {min}–{max}
      </span>
    </div>
  )
}

export function BuyPanel({
  copy,
  plans,
  rules,
  layout,
  sku,
  onSelect,
  allowRenewal = false,
  pass,
  passNotice,
  custom,
  bill,
  quoted = true,
  status,
  coupon,
  pay,
  disabled = false,
  detailOpen,
  onToggle,
  detailExtra,
  hiddenPlan,
  side,
  editor,
}: {
  copy: (key: CopyKey) => ReactNode
  /** 只含上架的套餐，按目录顺序。 */
  plans: readonly DraftPlan[]
  rules?: CommerceRules | null
  layout: ResolvedLayout
  sku: string | undefined
  onSelect: (sku: string) => void
  allowRenewal?: boolean
  pass: PassState
  passNotice?: ReactNode
  custom: {
    slots: string
    months: string
    slotsInvalid?: boolean
    monthsInvalid?: boolean
    onSlots?: (value: string) => void
    onMonths?: (value: string) => void
    onSlotsBlur?: () => void
    onMonthsBlur?: () => void
  }
  bill: Bill
  /** false 时金额只是参考价，还没有服务端报价。 */
  quoted?: boolean
  status?: ReactNode
  coupon?: ReactNode
  pay: {
    methods: readonly PaymentMethod[]
    method: PaymentMethod | undefined
    onMethod?: (method: PaymentMethod) => void
    onPay?: () => void
    disabled: boolean
    busy?: boolean
    closedText?: string
  }
  disabled?: boolean
  detailOpen: boolean
  onToggle: (id: FoldId) => void
  detailExtra?: ReactNode
  /** 画布专用：正在编辑的下架套餐。 */
  hiddenPlan?: DraftPlan
  side?: ReactNode
  editor?: PlanEditor
}) {
  const id = useId()
  const customEnabled = !!rules && rules.custom_enabled !== false
  const policy = rules?.access_pass?.enabled ? rules.access_pass : undefined
  // 目录刷新后原来选的方式可能已经关闭，此时回到套餐列表重新选。
  const mode: 'plan' | SpecialSku =
    (sku === 'custom' && customEnabled) ||
    (sku === 'access_pass' && policy) ||
    (sku === 'renewal' && allowRenewal)
      ? sku
      : 'plan'
  const featuredSku =
    layout.featuredSku && plans.some((plan) => plan.sku === layout.featuredSku)
      ? layout.featuredSku
      : null
  const featuredLabel = layout.featuredLabel ?? featuredFallback
  const modes: Array<readonly ['plan' | SpecialSku, string]> = []
  if (plans.length || !customEnabled) modes.push(['plan', '套餐'])
  if (customEnabled) modes.push(['custom', '自定义'])
  if (policy && pass === 'needed') modes.push(['access_pass', '只开使用权'])
  if (allowRenewal) modes.push(['renewal', '续费'])

  function chooseMode(next: 'plan' | SpecialSku) {
    if (next !== 'plan') onSelect(next)
    else {
      const first = defaultSku(plans, false, featuredSku)
      if (first) onSelect(first)
    }
  }

  function card(plan: DraftPlan, hidden = false) {
    const soldOut = plan.remaining === 0
    const active = !hidden && plan.sku === sku
    const months = planMonths(plan.term, plan.months)
    const amount = priced(plan.amount_minor)
    const priceText = amount == null ? '未定价' : yuan(amount)
    const featured = plan.sku === featuredSku
    const inputId = `${id}-${plan.sku}`
    return (
      <div
        key={plan.sku}
        data-sku={plan.sku}
        data-active={active || undefined}
        data-density={layout.cardDensity}
        data-featured={featured || undefined}
        className={join(
          'relative grid min-w-0 content-center rounded-lg border bg-background transition-colors has-focus-visible:outline-2 has-focus-visible:outline-offset-2 has-focus-visible:outline-ring',
          densityClass[layout.cardDensity].card,
          active
            ? 'border-select-border bg-select-surface ring-1 ring-select-border ring-inset'
            : 'has-enabled:hover:border-foreground/40',
          soldOut && !editor ? 'opacity-55' : ''
        )}
      >
        {!hidden ? editor?.tools?.(plan, featured) : null}
        <input
          id={inputId}
          type='radio'
          name={`${id}-plan`}
          value={plan.sku}
          checked={active}
          disabled={disabled || (soldOut && !editor)}
          onChange={() => onSelect(plan.sku)}
          className='sr-only'
        />
        <label
          htmlFor={inputId}
          className='absolute inset-0 cursor-pointer rounded-lg has-disabled:cursor-default'
        >
          <span className='sr-only'>
            {`${planName(plan)}，${slotCount(plan.slot_limit)}，${monthsText(months)}，${priceText}`}
          </span>
        </label>
        <div
          aria-hidden={editor ? undefined : true}
          className='pointer-events-none grid min-w-0 grid-cols-[minmax(0,1fr)_auto] items-center gap-x-3'
        >
          <div className='min-w-0'>
            <p className='flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5 text-sm font-semibold wrap-anywhere'>
              {editor ? editor.name(plan) : planName(plan)}
              {featured ? (
                <span className='rounded-[5px] bg-primary px-1.5 text-xs leading-5 font-semibold text-primary-foreground'>
                  {editor ? editor.featured(featuredLabel) : featuredLabel}
                </span>
              ) : null}
            </p>
            <p className='text-[13px] text-muted-foreground tabular-nums'>
              {slotCount(plan.slot_limit)} × {monthsText(months)}
              {plan.remaining != null ? (
                <span className='ms-2 text-warn-3'>
                  {soldOut ? '首批已售完' : `首批剩 ${plan.remaining}`}
                </span>
              ) : null}
            </p>
          </div>
          <div className='text-end text-lg font-semibold tracking-tight tabular-nums'>
            {editor ? editor.price(plan, priceText) : priceText}
          </div>
        </div>
      </div>
    )
  }

  const total = bill.total == null ? '—' : yuan(bill.total)
  const payText = pay.closedText
    ? pay.closedText
    : pay.method
      ? `${paymentLabels[pay.method]}付款`
      : '付款'
  const payButton = (className: string) => (
    <Button
      type='button'
      className={className}
      disabled={pay.disabled || !pay.onPay}
      loading={pay.busy}
      onClick={() => pay.onPay?.()}
    >
      {payText}
    </Button>
  )
  const rangeError =
    rules && (custom.slotsInvalid || custom.monthsInvalid)
      ? `槽位数须为 ${rules.min_slots ?? 1}–${rules.max_slots} 的整数，月份须为 ${rules.min_months ?? 1}–${rules.max_months} 的整数。`
      : ''

  return (
    <>
      <div
        id='crag-buy'
        className='min-w-0 overflow-hidden rounded-xl border bg-card text-card-foreground'
      >
        <div className='grid lg:grid-cols-[minmax(0,1fr)_20rem]'>
          <section
            aria-label='选择方案'
            className='grid min-w-0 content-start gap-3 p-4'
          >
            <div className='flex min-h-10 flex-wrap items-center justify-between gap-x-4 gap-y-2'>
              <h2 className='text-base font-semibold'>
                {mode === 'custom'
                  ? copy('custom_title')
                  : mode === 'access_pass'
                    ? '只开通一次性使用权'
                    : mode === 'renewal'
                      ? '续费本机当前套餐'
                      : copy('plans_title')}
              </h2>
              {modes.length > 1 ? (
                <StoreSegment
                  label='购买方式'
                  value={mode}
                  items={modes}
                  disabled={disabled}
                  onChange={chooseMode}
                />
              ) : null}
            </div>
            {passNotice}
            {mode === 'plan' ? (
              plans.length ? (
                <fieldset disabled={disabled} className='m-0 min-w-0 p-0'>
                  <legend className='sr-only'>选择套餐</legend>
                  <div
                    data-plan-grid=''
                    className={join(
                      'grid min-w-0',
                      densityClass[layout.cardDensity].grid,
                      planColumnClass[layout.planColumns]
                    )}
                  >
                    {plans.map((plan) => card(plan))}
                  </div>
                </fieldset>
              ) : (
                <p className='rounded-lg border border-dashed px-4 py-6 text-center text-sm text-muted-foreground'>
                  {copy('empty_plans_text')}
                </p>
              )
            ) : mode === 'custom' && rules ? (
              <div className='grid gap-2.5 py-1'>
                <Stepper
                  id={`${id}-slots`}
                  label='槽位数'
                  value={custom.slots}
                  min={rules.min_slots ?? 1}
                  max={rules.max_slots}
                  invalid={!!custom.slotsInvalid}
                  describedBy={rangeError ? `${id}-custom-error` : undefined}
                  onChange={custom.onSlots}
                  onBlur={custom.onSlotsBlur}
                />
                <Stepper
                  id={`${id}-months`}
                  label='月数'
                  value={custom.months}
                  min={rules.min_months ?? 1}
                  max={rules.max_months}
                  invalid={!!custom.monthsInvalid}
                  describedBy={rangeError ? `${id}-custom-error` : undefined}
                  onChange={custom.onMonths}
                  onBlur={custom.onMonthsBlur}
                />
                <p className='text-[13px] text-muted-foreground tabular-nums'>
                  每槽每月 {yuan(rules.unit_amount_minor)}，单笔最高{' '}
                  {yuan(rules.max_amount_minor)}
                </p>
                {rangeError ? (
                  <p
                    id={`${id}-custom-error`}
                    role='alert'
                    className='text-[13px] text-destructive'
                  >
                    {rangeError}
                  </p>
                ) : null}
              </div>
            ) : mode === 'access_pass' && policy ? (
              <div
                data-sku='access_pass'
                data-active
                className='flex items-center justify-between gap-3 rounded-lg border border-select-border bg-select-surface px-4 py-3'
              >
                <div className='min-w-0'>
                  <p className='text-sm font-semibold'>
                    {editor
                      ? editor.passName(policy)
                      : policy.name || passFallbackName}
                  </p>
                  <p className='text-[13px] text-muted-foreground'>
                    送 {policy.bonus_slots} 个槽位，可用 {policy.bonus_days}{' '}
                    天；之后随时再买槽位。
                  </p>
                </div>
                <div className='shrink-0 text-lg font-semibold tabular-nums'>
                  {editor
                    ? editor.passPrice(policy, yuan(policy.amount_minor))
                    : yuan(policy.amount_minor)}
                </div>
              </div>
            ) : mode === 'renewal' ? (
              <p className='rounded-lg border border-select-border bg-select-surface px-4 py-3 text-sm'>
                保留现有槽位，从现有到期日延长；已到期的从今天算。按现在的售价，不占首批库存。
                <span className='block text-[13px] text-muted-foreground'>
                  想按原订单价格续费，请到「订单与高级工具」里选那一笔订单。
                </span>
              </p>
            ) : null}
            {hiddenPlan ? (
              <section
                aria-label='下架套餐编辑区'
                className='grid gap-2 rounded-lg border border-dashed bg-muted/40 p-3'
              >
                <h3 className='text-xs font-medium text-muted-foreground'>
                  已下架，只在画布里编辑，买家看不到
                </h3>
                {card(hiddenPlan, true)}
              </section>
            ) : null}
          </section>

          <aside
            aria-label='应付金额与付款'
            className='grid min-w-0 content-start gap-3 border-t p-4 lg:border-s lg:border-t-0'
          >
            <div className='min-w-0'>
              <p className='text-sm font-semibold wrap-anywhere'>
                {bill.label}
              </p>
              <p className='text-[13px] text-muted-foreground tabular-nums'>
                {bill.spec}
              </p>
            </div>
            {policy && pass === 'needed' && mode !== 'access_pass' ? (
              <div className='flex items-center justify-between gap-3 rounded-lg border bg-background px-3 py-1.5 text-sm'>
                <p className='min-w-0'>
                  <span className='font-medium'>{passFallbackName}</span>
                  <span className='block text-[13px] text-muted-foreground'>
                    本机还没有，一起开通，只需一次
                  </span>
                </p>
                <span className='shrink-0 font-semibold tabular-nums'>
                  {editor
                    ? editor.passPrice(policy, yuan(policy.amount_minor))
                    : yuan(policy.amount_minor)}
                </span>
              </div>
            ) : null}
            <div aria-live='polite' className='grid gap-1 max-sm:sr-only'>
              <p className='flex items-baseline justify-between gap-3'>
                <span className='text-sm'>
                  {quoted ? '应付' : '参考价'}
                  {bill.discount > 0 ? (
                    <span className='ms-2 text-[13px] text-ok-3'>
                      已减 {yuan(bill.discount)}
                    </span>
                  ) : null}
                </span>
                <strong className='text-3xl leading-tight font-semibold tracking-tight tabular-nums'>
                  {total}
                </strong>
              </p>
            </div>
            {pay.methods.length > 1 ? (
              <StoreSegment
                full
                label='支付方式'
                value={pay.method}
                disabled={disabled}
                items={pay.methods.map(
                  (method) => [method, paymentLabels[method]] as const
                )}
                onChange={pay.onMethod}
              />
            ) : null}
            {status}
            {payButton('h-11 w-full text-sm font-semibold max-sm:hidden')}
            {coupon}
            {side}
          </aside>
        </div>
        <div className='border-t'>
          <StoreFold
            id='detail'
            label='详细方案与计价明细'
            open={detailOpen}
            onToggle={onToggle}
            summary='套餐对比、折合月价、逐项金额'
          >
            {() => (
              <>
                <PlanTable
                  plans={plans}
                  rules={rules}
                  showMonthly={layout.showMonthlyPrice}
                  sku={sku}
                  editor={editor}
                />
                {hiddenPlan && editor ? (
                  <p className='text-sm text-muted-foreground'>
                    {planName(hiddenPlan)}（已下架）：
                    {editor.description(hiddenPlan)}
                  </p>
                ) : null}
                <div className='grid gap-x-9 gap-y-5 md:grid-cols-2'>
                  <BillLines bill={bill} quoted={quoted} />
                  <PassSection
                    pass={pass}
                    policy={policy}
                    editor={editor}
                    onOnly={
                      mode === 'access_pass'
                        ? undefined
                        : () => onSelect('access_pass')
                    }
                  />
                </div>
                {detailExtra}
              </>
            )}
          </StoreFold>
        </div>
      </div>
      <div className='sticky bottom-[var(--bottom-inset,0px)] z-10 -mx-3 flex items-center justify-between gap-3 border-t bg-card px-4 py-2 sm:hidden'>
        <p className='min-w-0'>
          <span className='block text-xs text-muted-foreground'>
            {quoted ? '应付' : '参考价'}
          </span>
          <strong className='text-xl leading-tight font-semibold tabular-nums'>
            {total}
          </strong>
        </p>
        {payButton('h-11 min-w-36 text-sm font-semibold')}
      </div>
    </>
  )
}

function PlanTable({
  plans,
  rules,
  showMonthly,
  sku,
  editor,
}: {
  plans: readonly DraftPlan[]
  rules?: CommerceRules | null
  showMonthly: boolean
  sku: string | undefined
  editor?: PlanEditor
}) {
  const customEnabled = !!rules && rules.custom_enabled !== false
  if (!plans.length && !customEnabled) return null
  const head = 'py-2 pe-4 text-start font-normal whitespace-nowrap'
  const cell = 'py-2 pe-4 align-top whitespace-nowrap'
  return (
    <div className='min-w-0 overflow-x-auto'>
      <table className='w-full min-w-[40rem] text-sm tabular-nums'>
        <caption className='sr-only'>套餐对比</caption>
        <thead className='text-[13px] text-muted-foreground'>
          <tr className='border-b'>
            <th className={`${head} ps-3`}>套餐</th>
            <th className={head}>适合</th>
            <th className={head}>槽位</th>
            <th className={head}>时长</th>
            <th className={head}>价格</th>
            {showMonthly ? (
              <>
                <th className={head}>折合每月</th>
                <th className={head}>每槽每月</th>
              </>
            ) : null}
            <th className={head}>续费</th>
          </tr>
        </thead>
        <tbody>
          {plans.map((plan) => {
            const months = planMonths(plan.term, plan.months)
            const amount = priced(plan.amount_minor)
            return (
              <tr
                key={plan.sku}
                className={`border-b last:border-b-0 ${plan.sku === sku ? 'bg-select-surface' : ''}`}
              >
                <th
                  scope='row'
                  className={`${cell} ps-3 text-start font-medium`}
                >
                  {planName(plan)}
                </th>
                <td className='min-w-40 py-2 pe-4 align-top whitespace-pre-line text-muted-foreground'>
                  {editor ? editor.description(plan) : (plan.description ?? '')}
                </td>
                <td className={cell}>
                  {plan.slot_limit === 'unlimited'
                    ? '不限'
                    : plan.slot_limit || '待填写'}
                </td>
                <td className={cell}>{monthsText(months)}</td>
                <td className={cell}>
                  {amount == null ? '未定价' : yuan(amount)}
                </td>
                {showMonthly ? (
                  <>
                    <td className={cell}>
                      {amount == null
                        ? '—'
                        : (monthlyPrice(amount, months) ?? yuan(amount))}
                    </td>
                    <td className={cell}>
                      {amount == null || typeof plan.slot_limit !== 'number'
                        ? '—'
                        : plan.slot_limit > 0
                          ? yuan(Math.round(amount / months / plan.slot_limit))
                          : '—'}
                    </td>
                  </>
                ) : null}
                <td className={cell}>
                  {plan.renewable === undefined
                    ? '—'
                    : plan.renewable
                      ? '可续费'
                      : '不可续费'}
                </td>
              </tr>
            )
          })}
          {customEnabled && rules ? (
            <tr className={sku === 'custom' ? 'bg-select-surface' : ''}>
              <th scope='row' className={`${cell} ps-3 text-start font-medium`}>
                自定义
              </th>
              <td className='min-w-40 py-2 pe-4 align-top text-muted-foreground'>
                槽位和月数自己定，单笔最高 {yuan(rules.max_amount_minor)}
              </td>
              <td className={cell}>
                {rules.min_slots ?? 1}–{rules.max_slots}
              </td>
              <td className={cell}>
                {rules.min_months ?? 1}–{rules.max_months} 个月
              </td>
              <td className={cell}>按数量</td>
              {showMonthly ? (
                <>
                  <td className={cell}>按数量</td>
                  <td className={cell}>{yuan(rules.unit_amount_minor)}</td>
                </>
              ) : null}
              <td className={cell}>
                {rules.custom_renewable === true ? '可续费' : '不可续费'}
              </td>
            </tr>
          ) : null}
        </tbody>
      </table>
    </div>
  )
}

function BillLines({ bill, quoted }: { bill: Bill; quoted: boolean }) {
  return (
    <section className='min-w-0'>
      <h3 className='mb-1.5 text-sm font-semibold'>这一单怎么算</h3>
      <dl className='grid text-sm tabular-nums'>
        {bill.lines.map((line) => (
          <div
            key={line.key}
            className='flex justify-between gap-4 border-b py-2'
          >
            <dt className='min-w-0'>
              {line.title}
              <span className='block text-[13px] text-muted-foreground'>
                {line.note}
              </span>
            </dt>
            <dd className='shrink-0'>{yuan(line.amount)}</dd>
          </div>
        ))}
        {bill.discount > 0 ? (
          <div className='flex justify-between gap-4 border-b py-2'>
            <dt>优惠（整单抵扣）</dt>
            <dd className='shrink-0 text-ok-3'>−{yuan(bill.discount)}</dd>
          </div>
        ) : null}
        <div className='flex justify-between gap-4 py-2 font-semibold'>
          <dt>{quoted ? '应付' : '参考价，以核价结果为准'}</dt>
          <dd className='shrink-0'>
            {bill.total == null ? '—' : yuan(bill.total)}
          </dd>
        </div>
      </dl>
    </section>
  )
}

function PassSection({
  pass,
  policy,
  editor,
  onOnly,
}: {
  pass: PassState
  policy?: AccessPassPolicy
  editor?: PlanEditor
  onOnly?: () => void
}) {
  return (
    <section className='min-w-0 space-y-1.5 text-sm text-muted-foreground'>
      <h3 className='text-sm font-semibold text-foreground'>
        {passFallbackName}
      </h3>
      {!policy ? (
        <p>这个产品目前不需要，直接买槽位即可。</p>
      ) : pass === 'owned' ? (
        <p>这台机器已有一次性使用权，不用再买，只按槽位付款。</p>
      ) : pass === 'needed' ? (
        <>
          <p className='whitespace-pre-line'>
            {editor
              ? editor.passDescription(policy)
              : policy.description || passFallbackDescription}
          </p>
          <p className='tabular-nums'>
            {yuan(policy.amount_minor)}，送 {policy.bonus_slots} 个槽位，可用{' '}
            {policy.bonus_days} 天。到期后赠送的槽位收回，不会扣费。
          </p>
          <p>使用权跟着机器走，整机迁移时一起带走；续费只算槽位，不再收取。</p>
          {onOnly ? (
            <Button type='button' size='sm' variant='outline' onClick={onOnly}>
              只开通使用权
            </Button>
          ) : null}
        </>
      ) : (
        <p>正在核对本机是否已有使用权。</p>
      )}
    </section>
  )
}

/** 优惠码：默认只有一行入口；填过或有提示时保持展开，不把原因藏起来。 */
export function CouponRow({
  open,
  value,
  applied,
  disabled = false,
  message,
  onOpen,
  onChange,
  onApply,
  onRemove,
}: {
  open: boolean
  value: string
  applied: string
  disabled?: boolean
  message?: ReactNode
  onOpen?: () => void
  onChange?: (value: string) => void
  onApply?: () => void
  onRemove?: () => void
}) {
  const id = useId()
  if (!open)
    return (
      <button
        type='button'
        className='justify-self-start rounded-md text-sm text-muted-foreground underline decoration-current/40 underline-offset-4 outline-none hover:text-foreground focus-visible:ring-[3px] focus-visible:ring-ring/50 enabled:cursor-pointer pointer-coarse:min-h-11'
        onClick={onOpen}
      >
        有优惠码？
      </button>
    )
  return (
    <div className='grid gap-1'>
      <label htmlFor={id} className='text-[13px] text-muted-foreground'>
        优惠码
      </label>
      <div className='flex gap-1.5'>
        <Input
          id={id}
          className='h-9 min-w-0 bg-background'
          value={value}
          autoComplete='off'
          spellCheck={false}
          maxLength={64}
          onChange={(event) => onChange?.(event.target.value)}
        />
        {applied && applied === value.trim() ? (
          <Button
            type='button'
            variant='ghost'
            disabled={disabled}
            onClick={onRemove}
          >
            移除
          </Button>
        ) : (
          <Button
            type='button'
            variant='outline'
            disabled={disabled || value.trim() === applied}
            onClick={onApply}
          >
            使用
          </Button>
        )}
      </div>
      {message}
    </div>
  )
}
