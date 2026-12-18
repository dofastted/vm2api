import { useEffect, useLayoutEffect, useRef, useState } from 'react'
import {
  ArrowRightLeft,
  Check,
  Download,
  Eye,
  EyeOff,
  Info,
  KeyRound,
  Lock,
  ReceiptText,
  RefreshCw,
  ShieldCheck,
} from 'lucide-react'
import { IconTelegram } from '@/assets/brand-icons'
import { NO_AUTOFILL_INPUT_PROPS } from '@/lib/autofill'
import {
  copyDefaults,
  copyLabels,
  formatPlanDetails,
  monthlyFor,
  termLabel,
  yuan,
  type CopyKey,
  type CragProduct,
  type DraftPlan,
} from './crag-catalog'
import {
  FEATURED_LABEL_MAX,
  densityClass,
  featuredFallback,
  join,
  normalizeLayout,
  ordersSideClass,
  pickerColumnClass,
} from './crag-layout'
import {
  CommercePlanContent,
  CommerceRulesSummary,
  PickerPlanContent,
} from './crag-plan-content'
import { PreviewField } from './crag-preview-field'
import {
  ancestorOrigin,
  parseDraftMessage,
  validOrigin,
  type DraftMessage,
  type PreviewDraft,
  type PreviewEdit,
} from './crag-preview-protocol'

export type PreviewViewerMode = 'new' | 'grandfathered'

const COARSE_TAP =
  'relative pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:size-full pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2'

function readPreviewTheme(): 'light' | 'dark' | null {
  if (typeof window === 'undefined' || !window.location) return null
  const searchTheme =
    typeof window.location.search === 'string'
      ? new URLSearchParams(window.location.search).get('theme')
      : null
  if (searchTheme === 'dark' || searchTheme === 'light') return searchTheme
  const hash =
    typeof window.location.hash === 'string' ? window.location.hash : ''
  const queryStart = hash.indexOf('?')
  if (queryStart >= 0) {
    const hashTheme = new URLSearchParams(hash.slice(queryStart)).get('theme')
    if (hashTheme === 'dark' || hashTheme === 'light') return hashTheme
  }
  return null
}

export function CragPreviewPage() {
  const [message, setMessage] = useState<DraftMessage | null>(null)
  const [selected, setSelected] = useState<string | null>(null)
  const [viewerMode, setViewerMode] = useState<PreviewViewerMode>('new')
  const parentOrigin = useRef<string | undefined>(undefined)
  const parentSource = useRef<Window | null>(null)
  const latestSeq = useRef<number | undefined>(undefined)

  useLayoutEffect(() => {
    document.title = 'CRAG 订阅预览 · vm2api'
    const root = document.documentElement
    const originalThemes = ['light', 'dark'].filter((theme) =>
      root.classList.contains(theme)
    )
    const originalColorScheme = root.style?.colorScheme ?? ''
    const initialTheme = readPreviewTheme()
    if (initialTheme) {
      root.classList.remove('light', 'dark')
      root.classList.add(initialTheme)
      if (root.style) root.style.colorScheme = initialTheme
    }
    return () => {
      root.classList.remove('light', 'dark')
      root.classList.add(...originalThemes)
      if (root.style) root.style.colorScheme = originalColorScheme
    }
  }, [])

  useEffect(() => {
    const expectedOrigin = ancestorOrigin(window.location, document.referrer)
    function onMessage(event: MessageEvent) {
      if (
        window.parent === window ||
        event.source !== window.parent ||
        (parentSource.current && event.source !== parentSource.current) ||
        !validOrigin(event.origin)
      )
        return
      if (
        (expectedOrigin && event.origin !== expectedOrigin) ||
        (parentOrigin.current && event.origin !== parentOrigin.current)
      )
        return
      const incoming = parseDraftMessage(event.data)
      if (
        !incoming ||
        (latestSeq.current !== undefined &&
          (incoming.seq === undefined || incoming.seq <= latestSeq.current))
      )
        return
      parentOrigin.current = event.origin
      parentSource.current = event.source as Window
      latestSeq.current = incoming.seq
      setMessage(incoming)
      setSelected(incoming.selected ?? null)
    }
    window.addEventListener('message', onMessage)
    if (window.parent !== window)
      window.parent.postMessage(
        { type: 'crag-preview:ready', caps: ['layout-1', 'product-1'] },
        '*'
      )
    return () => {
      window.removeEventListener('message', onMessage)
    }
  }, [])

  useLayoutEffect(() => {
    if (!message || !parentOrigin.current || !parentSource.current) return
    const root = document.documentElement
    root.classList.remove('light', 'dark')
    root.classList.add(message.theme)
    if (root.style) root.style.colorScheme = message.theme
    parentSource.current.postMessage(
      { type: 'crag-preview:applied', seq: message.seq },
      parentOrigin.current
    )
  }, [message])

  function send(data: object) {
    if (parentOrigin.current && parentSource.current)
      parentSource.current.postMessage(data, parentOrigin.current)
  }

  if (!message)
    return (
      <main
        id='main-content'
        tabIndex={-1}
        aria-busy='true'
        className='min-h-svh bg-muted/40 p-6 text-sm text-muted-foreground outline-none'
      >
        <div className='mx-auto max-w-6xl space-y-5'>
          <h1 className='sr-only'>CRAG 订阅预览</h1>
          <p
            role='status'
            className='text-center text-xs text-muted-foreground'
          >
            等待后台推送草稿…
          </p>
          <div className='h-24 rounded-xl border bg-card/60' />
          <div className='grid gap-3 sm:grid-cols-2'>
            <div className='h-36 rounded-xl border bg-card/60' />
            <div className='h-36 rounded-xl border bg-card/60' />
          </div>
        </div>
      </main>
    )

  return (
    <PreviewCanvas
      draft={message.draft}
      product={message.product}
      selected={selected}
      edit={message.edit}
      viewerMode={viewerMode}
      onViewerModeChange={setViewerMode}
      onPick={(sku) => {
        setSelected(sku)
        send({ type: 'crag-preview:select', sku })
      }}
      onFocus={(sku) =>
        send({ type: 'crag-preview:focus', sku, field: 'price' })
      }
      onEdit={(change) => {
        if (message.edit) send({ type: 'crag-preview:edit', ...change })
      }}
      onSwitchProduct={(product) =>
        send({ type: 'crag-preview:product', product })
      }
    />
  )
}

export function PreviewCanvas({
  draft,
  product,
  selected,
  edit = false,
  viewerMode = 'new',
  onViewerModeChange,
  onPick,
  onFocus,
  onEdit,
  onSwitchProduct,
}: {
  draft: PreviewDraft
  product?: CragProduct
  selected: string | null
  edit?: boolean
  viewerMode?: PreviewViewerMode
  onViewerModeChange?: (mode: PreviewViewerMode) => void
  onPick: (sku: string) => void
  onFocus?: (sku: string) => void
  onEdit?: (change: PreviewEdit) => void
  onSwitchProduct?: (product: CragProduct) => void
}) {
  const presentation = draft.presentation ?? {}
  const commerce = draft.commerce
  const plans = draft.plans.filter((plan) => plan.enabled !== false)
  const hiddenPlan = draft.plans.find(
    (plan) => plan.sku === selected && plan.enabled === false
  )
  const customEnabled = !!commerce && commerce.custom_enabled !== false
  const accessPass = commerce?.access_pass?.enabled
    ? commerce.access_pass
    : undefined
  const isNewViewer = viewerMode !== 'grandfathered'
  const availablePlanSku = plans.find((plan) => plan.remaining !== 0)?.sku
  // Default just as the buyer page does. Switching to an existing buyer hides
  // the pass card and must also change the active selection and the quote.
  const effectiveSku = !accessPass
    ? selected
    : selected === 'access_pass' && !isNewViewer
      ? customEnabled
        ? 'custom'
        : availablePlanSku
      : (selected ?? availablePlanSku ?? (customEnabled ? 'custom' : undefined))
  const quotedPlan = plans.find((plan) => plan.sku === effectiveSku)
  const empty = !plans.length && !customEnabled && !accessPass
  const activeProduct: CragProduct =
    product ??
    (draft.plans.some((plan) => plan.product === 'craggemini')
      ? 'craggemini'
      : 'crag-v2')
  const isGemini = activeProduct === 'craggemini'
  const minSlots = commerce?.min_slots ?? 1
  const minMonths = commerce?.min_months ?? 1
  const extensionEstimate =
    effectiveSku === 'custom'
      ? commerce && customEnabled
        ? minSlots * minMonths * commerce.unit_amount_minor
        : undefined
      : effectiveSku === 'access_pass'
        ? 0
        : quotedPlan?.remaining !== 0 &&
            quotedPlan?.amount_minor != null &&
            quotedPlan.amount_minor > 0
          ? quotedPlan.amount_minor
          : undefined
  const validAmount = (amount: number | undefined): amount is number =>
    amount != null &&
    Number.isSafeInteger(amount) &&
    amount > 0 &&
    !!commerce &&
    amount <= commerce.max_amount_minor
  const newTotal =
    extensionEstimate != null && accessPass
      ? accessPass.amount_minor + extensionEstimate
      : undefined
  const newTotalValid = validAmount(newTotal)
  const oldTotalValid = validAmount(extensionEstimate)
  const currentTotalValid = isNewViewer ? newTotalValid : oldTotalValid
  const extensionLabel =
    effectiveSku === 'custom'
      ? `月度扩展槽位（${minSlots} 槽 × ${minMonths} 个月）`
      : quotedPlan
        ? `固定套餐（${quotedPlan.name || termLabel(quotedPlan.term, quotedPlan.sku, quotedPlan.months)}）`
        : ''
  const extensionKind = effectiveSku === 'custom' ? '扩展槽位' : '套餐'
  const renewable =
    effectiveSku === 'custom'
      ? commerce?.custom_renewable === true
      : quotedPlan?.renewable === true

  // 纯函数，不包 useMemo：本文件的测试用手搓的 react mock 按调用顺序分配
  // useState/useRef/useEffect 游标，这里新增任何 hook 都会让既有断言错位。
  const layout = normalizeLayout(presentation.layout)
  const density = layout.cardDensity
  const space = densityClass[density]
  const featuredSku =
    layout.featuredSku && plans.some((plan) => plan.sku === layout.featuredSku)
      ? layout.featuredSku
      : null
  // 与正式买家页（crag-shop.tsx）走同一张表、同一套缺省语义与全新区块布局：
  // 顶栏操作 + 产品切换 + 宿主机概况 KPI 条 + 全宽购买订阅卡（含付款方式预览）
  // + 下方「历史订单」与「宿主机身份与云端历史订单 / 本机订阅」两栏（orders_position 控制）。
  const planGrid = join(
    'grid',
    space.grid,
    pickerColumnClass[layout.planColumns]
  )
  const ordersSide = layout.ordersPosition === 'side'

  const copyFallback = (key: CopyKey) => {
    if (isGemini && key === 'title') return 'CRAGGemini 订阅'
    if (isGemini && key === 'description')
      return accessPass && commerce
        ? `新用户首次使用需购买一次性永久授权 ${yuan(accessPass.amount_minor)}（买断永久有效，免费赠送 ${accessPass.bonus_slots} 个槽位体验 ${accessPass.bonus_days} 天）；后续按需加购月度扩展槽位 ${yuan(commerce.unit_amount_minor)}/槽/月，老用户豁免授权费并沿用原价续费，支持一键切机。`
        : '购买或续费 CRAGGemini 宿主机订阅，付款后自动到账并支持云端历史订单与原价续费。'
    if (key === 'plans_title') return '购买订阅'
    if (key === 'custom_title' && accessPass) return '月度槽位扩展'
    return copyDefaults[key]
  }

  function copy(key: CopyKey) {
    const maxLength = key.includes('title') ? 120 : 500
    return (
      <PreviewField
        key={key}
        label={copyLabels[key]}
        value={presentation[key] ?? ''}
        fallback={copyFallback(key)}
        editable={edit}
        maxLength={maxLength}
        multiline={maxLength === 500}
        onSave={(value) => onEdit?.({ target: 'copy', key, value })}
      />
    )
  }

  function card(plan: DraftPlan) {
    const displayPlan = {
      ...plan,
      amount_minor:
        plan.amount_minor != null && plan.amount_minor > 0
          ? plan.amount_minor
          : null,
      slot_limit:
        plan.slot_limit === 'unlimited' ||
        (plan.slot_limit != null && plan.slot_limit > 0)
          ? plan.slot_limit
          : null,
    }
    const details = formatPlanDetails(
      displayPlan.amount_minor,
      displayPlan.slot_limit
    )
    const option = {
      ...plan,
      ...details,
      term: termLabel(plan.term, plan.sku, plan.months),
    }
    const monthly = monthlyFor(
      layout,
      displayPlan.amount_minor,
      plan.term,
      plan.months
    )
    // 推荐角标是布局在画布上唯一有自然落点的可视元素，故只让它内联可编辑；
    // 列数 / 密度 / 订单区位置 / featured_sku 仍由父页属性栏负责。
    // 回传走 edit 通道的 target:'layout'，不是 crag-preview:layout —— 父页那条
    // 通道只认 plan_columns / orders_position / featured_sku，别的 key 会被丢弃。
    const featured =
      plan.sku === featuredSku ? (
        edit ? (
          <PreviewField
            label='推荐角标'
            value={layout.featuredLabel ?? ''}
            fallback={featuredFallback}
            editable
            maxLength={FEATURED_LABEL_MAX}
            onSave={(value) =>
              onEdit?.({ target: 'layout', key: 'featured_label', value })
            }
          />
        ) : (
          (layout.featuredLabel ?? featuredFallback)
        )
      ) : undefined
    const slots = edit
      ? {
          name: (
            <span className='relative z-10 inline-block max-w-full'>
              <PreviewField
                label='套餐名称'
                value={plan.name ?? ''}
                fallback={option.term}
                editable
                maxLength={120}
                onSave={(value) =>
                  onEdit?.({
                    target: 'plan',
                    sku: plan.sku,
                    field: 'name',
                    value,
                  })
                }
              />
            </span>
          ),
          description: (
            <span className='relative z-10 block text-[13px] leading-5 text-muted-foreground'>
              <PreviewField
                label='套餐说明'
                value={plan.description ?? ''}
                fallback='添加套餐说明'
                placeholder
                editable
                multiline
                maxLength={500}
                onSave={(value) =>
                  onEdit?.({
                    target: 'plan',
                    sku: plan.sku,
                    field: 'description',
                    value,
                  })
                }
              />
            </span>
          ),
          price: (
            <button
              type='button'
              aria-label='编辑价格'
              title='在属性栏修改售价'
              className={`${COARSE_TAP} z-10 cursor-pointer rounded-sm decoration-primary/60 decoration-dashed underline-offset-4 hover:underline focus-visible:underline focus-visible:outline-2 focus-visible:outline-ring`}
              onClick={() => onFocus?.(plan.sku)}
            >
              {details.price}
            </button>
          ),
        }
      : undefined
    const radioId = `preview-plan-${plan.sku}`
    const selectable = edit || plan.remaining !== 0
    return (
      <div
        key={plan.sku}
        data-sku={plan.sku}
        data-active={effectiveSku === plan.sku || undefined}
        className={`${commerce ? 'flex items-start gap-3 text-sm' : join('grid', space.minHeight, 'min-w-0 grid-cols-[auto_minmax(0,1fr)_auto] items-start gap-x-3')} relative rounded-xl border bg-card ${space.card} text-card-foreground shadow-xs transition-colors hover:border-primary/50 ${effectiveSku === plan.sku ? 'border-primary bg-primary/5 ring-2 ring-primary/20' : ''}`}
        data-density={density}
        data-featured={plan.sku === featuredSku || undefined}
      >
        <input
          id={radioId}
          type='radio'
          name='preview-plan'
          checked={effectiveSku === plan.sku}
          disabled={!selectable}
          onChange={() => onPick(plan.sku)}
          className='relative z-10 mt-1 size-4 shrink-0 accent-primary enabled:cursor-pointer'
        />
        <label
          htmlFor={radioId}
          className={
            selectable
              ? 'absolute inset-0 cursor-pointer select-none'
              : 'sr-only'
          }
        >
          <span className='sr-only'>选择{plan.name || option.term}</span>
        </label>
        {commerce ? (
          <CommercePlanContent
            plan={displayPlan}
            slots={slots}
            density={density}
            featured={
              edit && featured ? (
                <span className='relative z-10 inline-block'>{featured}</span>
              ) : (
                featured
              )
            }
            monthly={monthly}
          />
        ) : (
          <PickerPlanContent
            plan={option}
            slots={slots}
            density={density}
            featured={
              edit && featured ? (
                <span className='relative z-10 inline-block'>{featured}</span>
              ) : (
                featured
              )
            }
            monthly={monthly}
            duplicateTerm={
              plans.filter(
                (candidate) =>
                  termLabel(candidate.term, candidate.sku, candidate.months) ===
                  option.term
              ).length > 1
            }
          />
        )}
      </div>
    )
  }

  const selectedPlan = quotedPlan ?? plans[0]
  const unitLabel = isGemini ? '授权名额' : '槽位'
  const summaryFields: Array<[string, string]> = isGemini
    ? accessPass && commerce
      ? [
          [
            '授权状态',
            isNewViewer
              ? '待开通 · 需购买一次性授权'
              : '已享永久授权（老用户豁免）',
          ],
          ['一次性永久授权', `${yuan(accessPass.amount_minor)}（一次买断）`],
          [
            '首购免费赠送',
            `${accessPass.bonus_slots} 槽位 · ${accessPass.bonus_days} 天`,
          ],
          ['月度扩展槽位', `${yuan(commerce.unit_amount_minor)} / 槽 / 月`],
          ['换机权益', '支持一键迁移'],
        ]
      : [
          ['订阅状态', '订阅有效（预览）'],
          ['授权额度', '10'],
          ['已占用授权名额', '0'],
          ['可用授权名额', '10'],
          ['到期', '—'],
        ]
    : [
        ['订阅状态', '订阅有效（预览）'],
        [
          '订阅套餐',
          selectedPlan
            ? selectedPlan.name ||
              termLabel(
                selectedPlan.term,
                selectedPlan.sku,
                selectedPlan.months
              )
            : '待配置',
        ],
        ['使用中的槽位', '0'],
        [
          '充值可用槽位',
          selectedPlan?.slot_limit === 'unlimited'
            ? '不限'
            : selectedPlan?.slot_limit != null && selectedPlan.slot_limit > 0
              ? String(selectedPlan.slot_limit)
              : '—',
        ],
        ['到期', '—'],
      ]

  const previewChip =
    'inline-flex h-8 items-center gap-1.5 rounded-md border bg-background px-2.5 text-xs font-medium text-muted-foreground'

  return (
    <main
      id='main-content'
      tabIndex={-1}
      data-product={activeProduct}
      className='min-h-svh bg-muted/40 text-foreground outline-none'
    >
      <div className='mx-auto max-w-6xl space-y-5 px-4 py-5 sm:px-6 sm:py-7'>
        <div
          role='note'
          className='flex items-start gap-2 rounded-lg border border-amber-500/30 bg-amber-500/10 px-3 py-2 text-xs leading-5 text-amber-900 dark:text-amber-100'
        >
          <Eye className='mt-0.5 size-3.5 shrink-0' aria-hidden />
          <span>
            未发布草稿 · 仅预览，不可购买；库存为草稿配置，不是实时余量。
          </span>
        </div>

        <header className='flex flex-wrap items-start justify-between gap-3'>
          <div className='min-w-0'>
            <h1 className='text-2xl font-bold tracking-tight sm:text-3xl'>
              {copy('title')}
            </h1>
            <p className='mt-1.5 max-w-prose text-sm leading-6 text-muted-foreground'>
              {copy('description')}
            </p>
          </div>
          <div className='flex flex-wrap items-center gap-2'>
            <a
              href='https://t.me/vm2api'
              target='_blank'
              rel='noreferrer'
              title='Telegram 群 @vm2api'
              className='inline-flex h-8 shrink-0 items-center gap-1.5 rounded-md border border-[#229ED9]/40 bg-[#229ED9]/10 px-2.5 text-sm font-medium text-[#229ED9] outline-hidden transition-colors hover:bg-[#229ED9]/18 focus-visible:ring-2 focus-visible:ring-ring'
            >
              <IconTelegram aria-hidden className='size-4 shrink-0' />
              TG 群
            </a>
            <button
              type='button'
              disabled
              aria-disabled='true'
              className={previewChip}
            >
              查看订单
            </button>
            {!isGemini ? (
              <button
                type='button'
                disabled
                aria-disabled='true'
                className={previewChip}
              >
                免登录购买到本机
              </button>
            ) : null}
            <button
              type='button'
              disabled
              aria-disabled='true'
              className={previewChip}
            >
              <KeyRound className='size-3.5' aria-hidden />
              兑换 CRAGGemini
            </button>
          </div>
        </header>

        {/* 免登录预览页为守首屏预算保留自研 WAI-ARIA tablist，不引入 Radix Tabs（见 PR 说明）。 */}
        <div
          role='tablist'
          aria-label='订阅产品'
          className='inline-flex w-fit items-center gap-1 rounded-lg border bg-card p-1 shadow-xs'
        >
          {(
            [
              ['crag-v2', 'Claude CRAG'],
              ['craggemini', 'CRAGGemini'],
            ] as const
          ).map(([key, label]) => {
            const active = activeProduct === key
            const other = key === 'crag-v2' ? 'craggemini' : 'crag-v2'
            return (
              <button
                key={key}
                id={`preview-tab-${key}`}
                type='button'
                role='tab'
                aria-selected={active}
                aria-controls={`preview-panel-${key}`}
                tabIndex={active ? 0 : -1}
                onClick={() => {
                  if (!active) onSwitchProduct?.(key)
                }}
                onKeyDown={(event) => {
                  if (
                    event.key === 'ArrowRight' ||
                    event.key === 'ArrowLeft' ||
                    event.key === 'Home' ||
                    event.key === 'End'
                  ) {
                    event.preventDefault()
                    const target =
                      event.key === 'Home'
                        ? 'crag-v2'
                        : event.key === 'End'
                          ? 'craggemini'
                          : other
                    if (target !== activeProduct) onSwitchProduct?.(target)
                    document.getElementById(`preview-tab-${target}`)?.focus()
                  }
                }}
                className={`${COARSE_TAP} inline-flex h-8 items-center rounded-md px-3 text-sm font-medium transition-colors ${
                  active
                    ? 'bg-primary text-primary-foreground shadow-xs'
                    : 'text-muted-foreground hover:bg-muted hover:text-foreground'
                }`}
              >
                {label}
              </button>
            )
          })}
        </div>

        {(['crag-v2', 'craggemini'] as const).map((panelProduct) =>
          panelProduct === activeProduct ? (
            <div
              key={panelProduct}
              id={`preview-panel-${panelProduct}`}
              role='tabpanel'
              aria-labelledby={`preview-tab-${panelProduct}`}
              className='space-y-5'
            >
              <section
                aria-label={
                  isGemini
                    ? 'CRAGGemini 订阅与授权名额概况'
                    : 'CRAG 订阅与运行概况'
                }
                className='overflow-hidden rounded-xl border bg-card shadow-xs'
              >
                <dl className='grid grid-cols-2 gap-px bg-border sm:grid-cols-3 lg:grid-cols-5'>
                  {summaryFields.map(([label, value], index) => (
                    <div key={label} className='min-w-0 bg-card px-4 py-3'>
                      <dt className='text-xs text-muted-foreground'>{label}</dt>
                      <dd className='mt-1 font-semibold wrap-anywhere tabular-nums'>
                        {index === 0 ? (
                          <span
                            className={`inline-flex items-center rounded-full px-2 py-0.5 text-xs font-medium ${
                              isGemini && accessPass && isNewViewer
                                ? 'border border-amber-500/35 bg-amber-500/12 text-amber-900 dark:text-amber-200'
                                : isGemini && accessPass && !isNewViewer
                                  ? 'border border-emerald-500/35 bg-emerald-500/12 text-emerald-800 dark:text-emerald-200'
                                  : 'bg-primary/10 text-primary'
                            }`}
                          >
                            {value}
                          </span>
                        ) : (
                          value
                        )}
                      </dd>
                    </div>
                  ))}
                </dl>
                <div className='flex flex-wrap items-center justify-between gap-x-4 gap-y-1 border-t px-4 py-2 text-xs text-muted-foreground'>
                  <p className='min-w-0'>
                    {isGemini
                      ? 'CRAGGemini 订阅与 Claude CRAG 互相独立，仅用于本机 Google OAuth Gemini 环境授权名额，不占用 Claude 槽位。'
                      : '本机与集群的 Docker、KVM 槽共享同一份订阅额度'}
                  </p>
                  <span className='font-medium text-primary'>
                    {isGemini
                      ? '前往 Gemini 宿主环境管理授权名额'
                      : '前往内核页切换 VM 内核'}
                  </span>
                </div>
              </section>

              <section
                aria-label='购买订阅预览'
                className='min-w-0 space-y-4 rounded-xl border bg-card p-4 text-card-foreground shadow-xs sm:p-5'
              >
                <div className='flex flex-wrap items-start justify-between gap-3'>
                  <div className='min-w-0 flex-1 space-y-1'>
                    <h2 className='text-lg leading-6 font-semibold'>
                      {copy('plans_title')}
                    </h2>
                    <p className='text-sm text-muted-foreground'>
                      选择套餐后，点击付款方式并在确认弹窗中核对信息后进入收银台。
                    </p>
                  </div>
                  <div className='flex items-center gap-2'>
                    {plans.length ? (
                      <span className='shrink-0 rounded-full bg-muted px-2.5 py-0.5 text-xs leading-5 text-muted-foreground tabular-nums'>
                        {plans.length} 个套餐
                      </span>
                    ) : null}
                    <button
                      type='button'
                      disabled
                      aria-disabled='true'
                      className={previewChip}
                    >
                      <RefreshCw className='size-3' aria-hidden />
                      刷新套餐
                    </button>
                  </div>
                </div>

                {empty ? (
                  <p className='rounded-xl border border-dashed px-4 py-6 text-center text-sm text-muted-foreground'>
                    {copy('empty_plans_text')}
                  </p>
                ) : null}
                {commerce ? (
                  <CommerceRulesSummary rules={commerce} />
                ) : edit ? (
                  <p className='flex items-center gap-1.5 text-xs text-muted-foreground'>
                    <Info className='size-3.5 shrink-0' aria-hidden />
                    自定义计价未启用或规则未完整。
                  </p>
                ) : null}

                {accessPass && commerce ? (
                  <div className='space-y-3.5'>
                    <div className='flex flex-wrap items-center justify-between gap-2'>
                      <span className='text-xs font-medium text-muted-foreground'>
                        买家视角预览
                      </span>
                      <div
                        role='group'
                        aria-label='买家视角预览'
                        className='inline-flex items-center gap-1 rounded-lg border bg-muted/40 p-0.5 text-xs'
                      >
                        {(
                          [
                            ['new', '新用户（需开通永久授权）'],
                            ['grandfathered', '老用户（已享授权豁免）'],
                          ] as const
                        ).map(([mode, label]) => {
                          const active = viewerMode === mode
                          return (
                            <button
                              key={mode}
                              type='button'
                              aria-pressed={active}
                              onClick={() => onViewerModeChange?.(mode)}
                              className={`${COARSE_TAP} rounded-md px-2.5 py-1 font-medium transition-colors ${
                                active
                                  ? 'bg-primary text-primary-foreground shadow-xs'
                                  : 'text-muted-foreground hover:bg-muted hover:text-foreground'
                              }`}
                            >
                              {label}
                            </button>
                          )
                        })}
                      </div>
                    </div>
                    {!isNewViewer ? (
                      <div
                        role='status'
                        className='flex items-start gap-3 rounded-xl border border-emerald-500/35 bg-emerald-500/8 px-4 py-3.5 text-sm'
                      >
                        <ShieldCheck
                          className='mt-0.5 size-5 shrink-0 text-emerald-700 dark:text-emerald-300'
                          aria-hidden
                        />
                        <div className='min-w-0 space-y-1'>
                          <p className='font-semibold text-emerald-800 dark:text-emerald-200'>
                            已拥有{' '}
                            {accessPass.name || 'CRAGGemini 一次性永久授权'}
                            （老用户豁免）
                          </p>
                          <p className='text-xs leading-5 text-muted-foreground'>
                            无需支付一次性授权费；可直接单独购买月度扩展槽位（
                            {yuan(commerce.unit_amount_minor)}
                            /槽/月），历史订单继续按原锁定价格续费，支持一键切机带走全部权益。
                          </p>
                        </div>
                      </div>
                    ) : (
                      <fieldset
                        data-sku='access_pass'
                        data-active={
                          effectiveSku === 'access_pass' || undefined
                        }
                        className={`relative space-y-4 rounded-xl border-2 px-4 py-4 transition-colors sm:px-5 sm:py-5 ${
                          effectiveSku === 'access_pass'
                            ? 'border-primary bg-primary/[0.08] ring-2 ring-primary/20'
                            : 'border-primary/45 bg-primary/[0.03] hover:border-primary/75'
                        }`}
                      >
                        <legend className='inline-flex items-center gap-1.5 rounded-full bg-primary px-2.5 py-0.5 text-xs font-semibold text-primary-foreground'>
                          <ShieldCheck className='size-3.5' aria-hidden />
                          新用户首次必选 · 一次性永久授权
                        </legend>
                        <div className='flex flex-col gap-4 sm:flex-row sm:items-start sm:justify-between'>
                          <span className='flex min-w-0 flex-1 items-start gap-3'>
                            <input
                              id='preview-plan-access_pass'
                              type='radio'
                              name='preview-plan'
                              checked={effectiveSku === 'access_pass'}
                              onChange={() => onPick('access_pass')}
                              className='relative z-10 mt-1 size-4 shrink-0 cursor-pointer accent-primary'
                            />
                            <label
                              htmlFor='preview-plan-access_pass'
                              className='absolute inset-0 cursor-pointer select-none'
                            >
                              <span className='sr-only'>
                                选择一次性永久授权
                              </span>
                            </label>
                            <span className='min-w-0 flex-1 space-y-1.5'>
                              <span className='flex flex-wrap items-center gap-2'>
                                <span className='relative z-10 text-base leading-6 font-bold tracking-tight text-foreground sm:text-lg'>
                                  {edit ? (
                                    <PreviewField
                                      label='使用权名称'
                                      value={accessPass.name ?? ''}
                                      fallback='CRAGGemini 一次性永久授权'
                                      editable
                                      maxLength={120}
                                      onSave={(value) =>
                                        onEdit?.({
                                          target: 'access_pass',
                                          field: 'name',
                                          value,
                                        })
                                      }
                                    />
                                  ) : (
                                    accessPass.name ||
                                    'CRAGGemini 一次性永久授权'
                                  )}
                                </span>
                                <span className='inline-flex items-center rounded-full border border-primary/30 bg-primary/12 px-2 py-0.5 text-xs font-semibold text-primary'>
                                  一次买断 · 永久有效
                                </span>
                                <span className='inline-flex items-center rounded-full border border-emerald-500/35 bg-emerald-500/12 px-2 py-0.5 text-xs font-semibold text-emerald-800 tabular-nums dark:text-emerald-200'>
                                  赠送 {accessPass.bonus_slots} 个槽位 ·{' '}
                                  {accessPass.bonus_days} 天有效
                                </span>
                              </span>
                              <span className='relative z-10 block text-sm leading-6 text-muted-foreground'>
                                {edit ? (
                                  <PreviewField
                                    label='使用权说明'
                                    value={accessPass.description ?? ''}
                                    fallback={`首次使用 CRAGGemini 需一次性购买永久授权；开通即免费赠送 ${accessPass.bonus_slots} 个槽位体验 ${accessPass.bonus_days} 天（到期自动停止，不计入月度续费），也可直接与下方月度扩展槽位一次结账。`}
                                    placeholder
                                    editable
                                    multiline
                                    maxLength={500}
                                    onSave={(value) =>
                                      onEdit?.({
                                        target: 'access_pass',
                                        field: 'description',
                                        value,
                                      })
                                    }
                                  />
                                ) : (
                                  accessPass.description ||
                                  `首次使用 CRAGGemini 需一次性购买永久授权；开通即免费赠送 ${accessPass.bonus_slots} 个槽位体验 ${accessPass.bonus_days} 天（到期自动停止，不计入月度续费），也可直接与下方月度扩展槽位一次结账。`
                                )}
                              </span>
                            </span>
                          </span>
                          <span className='flex shrink-0 flex-col items-start border-t border-primary/15 pt-3 sm:items-end sm:border-t-0 sm:pt-0 sm:text-right'>
                            {edit ? (
                              <button
                                type='button'
                                aria-label='编辑使用权价格'
                                title='在属性栏修改一次性永久授权价格'
                                className={`${COARSE_TAP} z-10 cursor-pointer rounded-sm text-2xl leading-none font-bold tracking-tight text-primary tabular-nums decoration-primary/60 decoration-dashed underline-offset-4 hover:underline focus-visible:underline focus-visible:outline-2 focus-visible:outline-ring sm:text-3xl`}
                                onClick={() => onFocus?.('access_pass')}
                              >
                                {yuan(accessPass.amount_minor)}
                              </button>
                            ) : (
                              <span className='text-2xl leading-none font-bold tracking-tight text-primary tabular-nums sm:text-3xl'>
                                {yuan(accessPass.amount_minor)}
                              </span>
                            )}
                            <span className='mt-1 text-xs font-medium text-foreground/80'>
                              一次付费 · 永不续费
                            </span>
                          </span>
                        </div>

                        <ul
                          aria-label='一次性永久授权核心权益'
                          className='grid gap-2 border-t border-primary/15 pt-3 text-xs leading-5 text-foreground/90 sm:grid-cols-3'
                        >
                          <li className='flex items-start gap-1.5'>
                            <Check
                              className='mt-0.5 size-3.5 shrink-0 text-emerald-700 dark:text-emerald-300'
                              aria-hidden
                            />
                            <span>
                              立送{' '}
                              <strong className='font-semibold tabular-nums'>
                                {accessPass.bonus_slots} 个槽位 ·{' '}
                                {accessPass.bonus_days} 天
                              </strong>
                              ，到期不扣费
                            </span>
                          </li>
                          <li className='flex items-start gap-1.5'>
                            <Check
                              className='mt-0.5 size-3.5 shrink-0 text-emerald-700 dark:text-emerald-300'
                              aria-hidden
                            />
                            <span>开通即解锁云端专线一键安装与离线包下载</span>
                          </li>
                          <li className='flex items-start gap-1.5'>
                            <Check
                              className='mt-0.5 size-3.5 shrink-0 text-emerald-700 dark:text-emerald-300'
                              aria-hidden
                            />
                            <span>
                              授权永久有效，换机支持一键切机带走全部权益
                            </span>
                          </li>
                        </ul>

                        <div className='flex flex-wrap items-center justify-between gap-2 border-t border-primary/15 pt-3 text-xs'>
                          <span className='text-muted-foreground'>
                            仅需购买 1 次永久授权，后续如需更多授权名额可随时按{' '}
                            <span className='font-medium text-foreground tabular-nums'>
                              {yuan(commerce.unit_amount_minor)}/槽/月
                            </span>{' '}
                            加购
                          </span>
                          <span
                            className={`inline-flex items-center gap-1 rounded-md px-2.5 py-1 font-semibold tabular-nums ${
                              effectiveSku === 'access_pass'
                                ? 'bg-primary text-primary-foreground'
                                : 'border border-primary/35 bg-background text-primary'
                            }`}
                          >
                            <KeyRound className='size-3.5' aria-hidden />
                            {effectiveSku === 'access_pass'
                              ? `已选：单独开通一次性授权（${yuan(accessPass.amount_minor)}）`
                              : `选择仅开通一次性授权（${yuan(accessPass.amount_minor)}）`}
                          </span>
                        </div>
                      </fieldset>
                    )}
                  </div>
                ) : null}

                {plans.length > 0 ? (
                  <div className={planGrid}>{plans.map(card)}</div>
                ) : null}

                {customEnabled ? (
                  <fieldset
                    data-sku='custom'
                    data-active={effectiveSku === 'custom' || undefined}
                    className={`space-y-3 rounded-xl border bg-card px-4 py-3.5 shadow-xs ${effectiveSku === 'custom' ? 'border-primary bg-primary/5 ring-2 ring-primary/20' : ''}`}
                  >
                    <legend className='px-1 text-sm font-medium'>
                      {accessPass && isNewViewer
                        ? '可选加购：一次性授权 + 月度扩展槽位'
                        : copy('custom_title')}
                    </legend>
                    <label
                      htmlFor='preview-plan-custom'
                      className='flex cursor-pointer items-start gap-3 text-sm'
                    >
                      <input
                        id='preview-plan-custom'
                        type='radio'
                        name='preview-plan'
                        aria-label={
                          accessPass && isNewViewer
                            ? '选择一次性授权与月度扩展槽位'
                            : accessPass
                              ? '选择月度扩展槽位'
                              : '选择自定义套餐'
                        }
                        checked={effectiveSku === 'custom'}
                        onChange={() => onPick('custom')}
                        className='mt-0.5 size-4 accent-primary'
                      />
                      <span className='grid gap-0.5'>
                        <span className='font-medium'>
                          {accessPass && isNewViewer
                            ? `一次结账：永久授权（${yuan(accessPass.amount_minor)}，送 ${accessPass.bonus_slots} 槽 ${accessPass.bonus_days} 天）+ 同步加购月度扩展槽位`
                            : accessPass
                              ? '直接购买月度扩展槽位（老用户已豁免一次性授权费）'
                              : '选择自定义套餐'}
                        </span>
                        <span className='text-xs text-muted-foreground'>
                          {minSlots}–{commerce.max_slots} 槽位 · {minMonths}–
                          {commerce.max_months} 个月
                          {accessPass
                            ? ` · 扩展单价 ${yuan(commerce.unit_amount_minor)}/槽/月（赠送槽位不计入续费）`
                            : ''}
                        </span>
                      </span>
                    </label>
                    <div className='grid max-w-xl gap-3 sm:grid-cols-2'>
                      <div className='grid gap-1 text-xs text-muted-foreground'>
                        <span>
                          {accessPass && isNewViewer
                            ? `额外加购${unitLabel}数`
                            : `${unitLabel}数`}
                        </span>
                        <div className='flex h-9 items-center rounded-md border bg-muted/40 px-3 text-sm text-foreground tabular-nums'>
                          {minSlots}
                        </div>
                      </div>
                      <div className='grid gap-1 text-xs text-muted-foreground'>
                        <span>月数</span>
                        <div className='flex h-9 items-center rounded-md border bg-muted/40 px-3 text-sm text-foreground tabular-nums'>
                          {minMonths}
                        </div>
                      </div>
                    </div>
                  </fieldset>
                ) : null}

                {accessPass && commerce ? (
                  <div
                    aria-label='一次性授权与扩展槽位报价预览'
                    className='space-y-2.5 rounded-xl border bg-muted/30 px-4 py-3.5 text-sm'
                  >
                    <dl className='grid grid-cols-[1fr_auto] items-baseline gap-x-4 gap-y-1.5 tabular-nums'>
                      {!isNewViewer ? (
                        <>
                          <dt className='text-muted-foreground'>
                            一次性永久授权
                          </dt>
                          <dd className='font-medium text-emerald-700 dark:text-emerald-300'>
                            老用户豁免（¥0）
                          </dd>
                        </>
                      ) : (
                        <>
                          <dt className='text-muted-foreground'>
                            一次性永久授权（送 {accessPass.bonus_slots} 槽 ·{' '}
                            {accessPass.bonus_days} 天）
                          </dt>
                          <dd className='font-medium'>
                            {yuan(accessPass.amount_minor)}
                          </dd>
                        </>
                      )}
                      {extensionEstimate != null &&
                      Number.isSafeInteger(extensionEstimate) &&
                      extensionEstimate > 0 ? (
                        <>
                          <dt className='text-muted-foreground'>
                            {extensionLabel}
                          </dt>
                          <dd>{yuan(extensionEstimate)}</dd>
                          <dt className='text-muted-foreground'>优惠码</dt>
                          <dd className='text-xs text-muted-foreground'>
                            支持整单抵扣
                          </dd>
                          {isNewViewer && newTotalValid ? (
                            <>
                              <dt className='border-t pt-2 font-semibold'>
                                新用户首次合并结账应付（预览）
                              </dt>
                              <dd className='border-t pt-2 text-lg font-bold text-primary'>
                                {yuan(newTotal)}
                              </dd>
                            </>
                          ) : null}
                          {oldTotalValid ? (
                            <>
                              <dt
                                className={
                                  isNewViewer
                                    ? 'text-xs text-muted-foreground'
                                    : 'border-t pt-2 font-semibold'
                                }
                              >
                                老用户仅买
                                {effectiveSku === 'custom' ? '扩展' : '套餐'}
                                应付（预览）
                              </dt>
                              <dd
                                className={
                                  isNewViewer
                                    ? 'text-xs font-medium text-muted-foreground'
                                    : 'border-t pt-2 text-lg font-bold text-primary'
                                }
                              >
                                {yuan(extensionEstimate)}
                              </dd>
                            </>
                          ) : null}
                        </>
                      ) : extensionEstimate === 0 &&
                        isNewViewer &&
                        newTotalValid ? (
                        <>
                          <dt className='text-muted-foreground'>优惠码</dt>
                          <dd className='text-xs text-muted-foreground'>
                            支持整单抵扣
                          </dd>
                          <dt className='border-t pt-2 font-semibold'>
                            新用户首次开通应付（预览）
                          </dt>
                          <dd className='border-t pt-2 text-lg font-bold text-primary'>
                            {yuan(accessPass.amount_minor)}
                          </dd>
                        </>
                      ) : null}
                    </dl>
                    <p className='text-xs leading-5 text-muted-foreground'>
                      {extensionEstimate == null
                        ? '请选择可购买且已定价的套餐或使用权。'
                        : !currentTotalValid
                          ? '未使用优惠码时金额超过订单上限，请调整配置或使用符合条件的优惠码。'
                          : extensionEstimate > 0
                            ? `${isNewViewer ? `赠送的 ${accessPass.bonus_slots} 个槽位 ${accessPass.bonus_days} 天后到期不收费（老用户豁免授权费）` : '老用户豁免一次性永久授权费'}；${renewable ? `后续续费仅按${extensionKind}锁定原价（${yuan(extensionEstimate)}）计算，不再收取授权费` : '所选购买选项不支持续费'}，支持一键切机带走全部权益。`
                            : `一次付费永久有效；赠送的 ${accessPass.bonus_slots} 个槽位 ${accessPass.bonus_days} 天后到期不收费。${customEnabled ? `后续可按需单独购买月度扩展槽位（${yuan(commerce.unit_amount_minor)}/槽/月）。` : ''}`}
                    </p>
                  </div>
                ) : null}

                {!isGemini ? (
                  <details className='rounded-md border px-3 text-sm'>
                    <summary className='cursor-pointer py-2 font-medium'>
                      自动激活（新订单）
                      <span className='ms-2 font-normal text-muted-foreground'>
                        未启用，仅领取兑换码
                      </span>
                    </summary>
                    <p className='pb-3 text-xs text-muted-foreground'>
                      交付后可自动兑换并绑定到指定 VM 槽位，不更改 VM
                      的内核选择。
                    </p>
                  </details>
                ) : null}

                {!empty ? (
                  <div className='flex flex-wrap items-center justify-between gap-3 border-t pt-4'>
                    <div
                      role='group'
                      aria-label='付款方式'
                      className='flex flex-wrap gap-2'
                    >
                      <button
                        type='button'
                        disabled
                        aria-disabled='true'
                        className='inline-flex h-10 min-w-24 items-center justify-center rounded-md bg-primary/85 px-4 text-sm font-medium text-primary-foreground opacity-80'
                      >
                        微信支付
                      </button>
                      <button
                        type='button'
                        disabled
                        aria-disabled='true'
                        className='inline-flex h-10 min-w-24 items-center justify-center rounded-md border bg-background px-4 text-sm font-medium text-foreground opacity-80'
                      >
                        支付宝
                      </button>
                    </div>
                    <span className='text-xs text-muted-foreground'>
                      {commerce
                        ? '支持优惠码实时报价 · 点击后弹窗确认再跳转收银台'
                        : '付款后自动直充到当前宿主机并记录云端订单'}
                    </span>
                  </div>
                ) : null}

                {edit && hiddenPlan ? (
                  <section
                    aria-label='下架套餐编辑区'
                    className='space-y-3 rounded-xl border border-dashed bg-muted/40 p-3'
                  >
                    <h3 className='flex items-center gap-1.5 text-xs font-medium text-muted-foreground'>
                      <EyeOff className='size-3.5' aria-hidden />
                      已下架 · 仅编辑展示，不出现在买家页
                    </h3>
                    {card(hiddenPlan)}
                  </section>
                ) : null}
              </section>

              <div
                className={`grid min-w-0 items-start gap-5 ${ordersSide ? ordersSideClass : ''}`}
              >
                <section className='min-w-0 space-y-4 rounded-xl border bg-card p-4 text-card-foreground shadow-xs sm:p-5'>
                  <div className='flex items-center justify-between gap-2'>
                    <h2 className='text-base font-semibold'>
                      {copy('orders_title')}
                    </h2>
                    <button
                      type='button'
                      disabled
                      aria-disabled='true'
                      className={previewChip}
                    >
                      刷新订单
                    </button>
                  </div>
                  <div className='flex flex-col items-center gap-2 rounded-xl border border-dashed px-4 py-7 text-center'>
                    <ReceiptText
                      className='size-6 text-muted-foreground/70'
                      aria-hidden
                    />
                    <p className='max-w-xs text-sm leading-6 text-muted-foreground'>
                      {copy('empty_orders_text')}
                    </p>
                  </div>
                  <section
                    aria-label='状态文案预览'
                    className='space-y-2 border-t pt-4 text-sm leading-6 text-muted-foreground'
                  >
                    <h3 className='text-xs font-semibold text-foreground/70'>
                      状态文案预览 · 不代表实际收款状态
                    </h3>
                    <p>{copy('unavailable_text')}</p>
                    {edit && !empty ? <p>{copy('empty_plans_text')}</p> : null}
                    {edit && !customEnabled ? (
                      <p>{copy('custom_title')}</p>
                    ) : null}
                  </section>
                </section>

                <div className='min-w-0 space-y-4'>
                  {isGemini ? (
                    <section
                      aria-label='CRAGGemini 云端鉴权下载预览'
                      className='space-y-3 rounded-xl border bg-card p-4 text-card-foreground shadow-xs sm:p-5'
                    >
                      <div className='flex flex-wrap items-center justify-between gap-2'>
                        <div className='flex flex-wrap items-center gap-2'>
                          <h2 className='text-base font-semibold'>
                            CRAGGemini 云端鉴权下载
                          </h2>
                          {accessPass && isNewViewer ? (
                            <span className='inline-flex items-center gap-1 rounded-full border border-amber-500/35 bg-amber-500/12 px-2.5 py-0.5 text-xs font-medium text-amber-900 dark:text-amber-200'>
                              <Lock className='size-3' aria-hidden />
                              未解锁 · 需先开通永久授权（预览）
                            </span>
                          ) : (
                            <span className='inline-flex items-center rounded-full bg-primary/10 px-2.5 py-0.5 text-xs font-medium text-primary'>
                              已解锁 · CF 专线（预览）
                            </span>
                          )}
                        </div>
                        <button
                          type='button'
                          disabled
                          aria-disabled='true'
                          className={previewChip}
                        >
                          <RefreshCw className='size-3' aria-hidden />
                          刷新版本
                        </button>
                      </div>
                      {accessPass && isNewViewer ? (
                        <div className='space-y-3 rounded-xl border border-amber-500/35 bg-amber-500/8 p-3.5'>
                          <div className='flex flex-wrap items-start justify-between gap-3'>
                            <div className='min-w-0 flex-1 space-y-1'>
                              <p className='text-sm font-semibold text-foreground'>
                                开通一次性永久授权后即可解锁下载
                              </p>
                              <p className='text-xs leading-5 text-muted-foreground'>
                                新用户需先购买一次性永久授权（
                                {yuan(accessPass.amount_minor)}，赠送{' '}
                                {accessPass.bonus_slots} 槽{' '}
                                {accessPass.bonus_days} 天）或兑换有效
                                CRAGGemini
                                宿主机订阅，即可使用一键安装与离线包下载。
                              </p>
                            </div>
                            <button
                              type='button'
                              onClick={() => onPick('access_pass')}
                              className='inline-flex h-9 shrink-0 cursor-pointer items-center gap-1.5 rounded-md bg-primary px-3.5 text-xs font-semibold text-primary-foreground shadow-xs transition-colors hover:bg-primary/90 focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring'
                            >
                              <KeyRound className='size-3.5' aria-hidden />
                              立即开通一次性授权（
                              {yuan(accessPass.amount_minor)}）
                            </button>
                          </div>
                          <div className='flex flex-wrap items-center gap-2 opacity-60'>
                            <button
                              type='button'
                              disabled
                              aria-disabled='true'
                              className={previewChip}
                            >
                              <Lock className='size-3' aria-hidden />
                              一键下载并安装到系统（解锁后可用）
                            </button>
                            <button
                              type='button'
                              disabled
                              aria-disabled='true'
                              className={previewChip}
                            >
                              下载完整安装包 (.tar.gz)
                            </button>
                          </div>
                        </div>
                      ) : (
                        <>
                          <p className='text-xs leading-5 text-muted-foreground'>
                            购买或兑换有效 CRAGGemini
                            宿主机订阅后，支持在面板内一键下载、验签并安装/更新到系统（自动维护），也可直接下载完整离线安装包（.tar.gz），无需逐个挑选文件。
                          </p>
                          <div className='flex flex-wrap items-end gap-3'>
                            <div className='grid min-w-0 flex-1 gap-1 text-xs text-muted-foreground sm:max-w-xs'>
                              <span>选择版本（Cloudflare R2 专线）</span>
                              <div
                                aria-label='下载版本预览'
                                className='flex h-9 items-center rounded-md border bg-muted/40 px-3 text-sm text-foreground'
                              >
                                v0.6.18（最新）
                              </div>
                            </div>
                            <div className='flex flex-wrap items-center gap-2'>
                              <button
                                type='button'
                                disabled
                                aria-disabled='true'
                                className='inline-flex h-9 items-center gap-1.5 rounded-md bg-primary/85 px-3 text-xs font-medium text-primary-foreground opacity-85'
                              >
                                <Download className='size-3.5' aria-hidden />
                                一键下载并安装到系统
                              </button>
                              <button
                                type='button'
                                disabled
                                aria-disabled='true'
                                className={previewChip}
                              >
                                下载完整安装包 (.tar.gz)
                              </button>
                            </div>
                          </div>
                          <p className='text-xs text-muted-foreground'>
                            已安装时自动切换为「一键下载并更新到最新版本 /
                            重新校验并修复安装」维护模式。
                          </p>
                        </>
                      )}
                    </section>
                  ) : null}

                  <section
                    aria-label='宿主机身份与云端历史订单预览'
                    className='space-y-3 rounded-xl border bg-card p-4 text-card-foreground shadow-xs sm:p-5'
                  >
                    <div className='flex flex-wrap items-start justify-between gap-2'>
                      <div>
                        <h2 className='text-base font-semibold'>
                          {isGemini
                            ? 'CRAGGemini 宿主机身份与云端历史订单'
                            : '宿主机身份与云端历史订单'}
                        </h2>
                        <p className='mt-0.5 text-xs leading-5 text-muted-foreground'>
                          以宿主机 ID
                          为唯一认证身份；购买付款后自动追加额度，历史订单永久云端留痕并支持一键原价续费。
                        </p>
                      </div>
                      <div className='flex flex-wrap items-center gap-1.5'>
                        <button
                          type='button'
                          disabled
                          aria-disabled='true'
                          className={previewChip}
                        >
                          <ArrowRightLeft className='size-3' aria-hidden />
                          迁移宿主机 ID
                        </button>
                        <button
                          type='button'
                          disabled
                          aria-disabled='true'
                          className={previewChip}
                        >
                          刷新云端记录
                        </button>
                      </div>
                    </div>
                    <div className='flex flex-wrap items-center gap-x-2.5 gap-y-1 rounded-lg border bg-muted/30 px-3 py-2 text-xs'>
                      <span className='font-medium text-muted-foreground'>
                        当前宿主机 ID
                      </span>
                      <code className='font-mono text-foreground'>
                        00000000…（预览示例）
                      </code>
                    </div>
                    <p className='text-xs leading-5 text-muted-foreground'>
                      购买付款完成后自动记录实付金额、{unitLabel}
                      与有效期；旧机换新可点右上角「迁移宿主机
                      ID」一键无冷却迁入。
                    </p>
                  </section>

                  <section
                    aria-label={
                      isGemini ? '本机 CRAGGemini 订阅预览' : '本机订阅预览'
                    }
                    className='space-y-3 rounded-xl border bg-card p-4 text-card-foreground shadow-xs sm:p-5'
                  >
                    <div className='flex items-center justify-between gap-2'>
                      <h2 className='text-base font-semibold'>
                        {isGemini ? '本机 CRAGGemini 订阅' : '本机订阅'}
                      </h2>
                      <button
                        type='button'
                        disabled
                        aria-disabled='true'
                        className={previewChip}
                      >
                        {isGemini ? '刷新并同步订阅' : '刷新本机订阅'}
                      </button>
                    </div>
                    <div className='grid gap-2 sm:grid-cols-[minmax(0,1fr)_auto]'>
                      <label htmlFor='preview-redeem-input' className='sr-only'>
                        兑换码预览
                      </label>
                      <input
                        id='preview-redeem-input'
                        type='text'
                        readOnly
                        {...NO_AUTOFILL_INPUT_PROPS}
                        value=''
                        placeholder={
                          isGemini
                            ? '输入 CRAGR1.… CRAGGemini 宿主机兑换码（支持多码叠加）'
                            : '输入 CRAGR1.… 订阅使用券（自动识别 Claude / CRAGGemini）'
                        }
                        className='h-9 w-full rounded-md border bg-muted/40 px-3 text-sm text-foreground placeholder:text-muted-foreground'
                      />
                      <button
                        type='button'
                        disabled
                        aria-disabled='true'
                        className='inline-flex h-9 items-center justify-center rounded-md border bg-primary/10 px-4 text-sm font-medium text-primary'
                      >
                        {isGemini ? '兑换 CRAGGemini' : '兑换到本机'}
                      </button>
                    </div>
                    {isGemini ? (
                      <div className='grid gap-2 border-t pt-3 sm:grid-cols-[minmax(0,1fr)_auto]'>
                        <label
                          htmlFor='preview-claim-input'
                          className='sr-only'
                        >
                          按订单号取回预览
                        </label>
                        <input
                          id='preview-claim-input'
                          type='text'
                          readOnly
                          {...NO_AUTOFILL_INPUT_PROPS}
                          value=''
                          placeholder='换机凭订单号取回订阅（输入原购买订单号 UUID）'
                          className='h-9 w-full rounded-md border bg-muted/40 px-3 text-sm text-foreground placeholder:text-muted-foreground'
                        />
                        <button
                          type='button'
                          disabled
                          aria-disabled='true'
                          className={previewChip}
                        >
                          按订单号取回订阅
                        </button>
                      </div>
                    ) : (
                      <div className='rounded-md border border-sky-500/20 bg-sky-500/5 px-3 py-2 text-xs leading-5 text-muted-foreground'>
                        <strong className='font-medium text-foreground'>
                          CRAGGemini 兑换码说明：
                        </strong>
                        1 个月 / 10
                        槽兑换码（¥100，¥10/槽，支持多码叠加）；首批测试支持 7
                        天 / 10 槽测试兑换码（单码可用 100 次，不同宿主机各 1
                        次、同机幂等）。可直接在此输入兑换，或点右上角「兑换
                        CRAGGemini」完成兑换。
                      </div>
                    )}
                  </section>
                </div>
              </div>
            </div>
          ) : (
            <div
              key={panelProduct}
              id={`preview-panel-${panelProduct}`}
              role='tabpanel'
              aria-labelledby={`preview-tab-${panelProduct}`}
              hidden
            />
          )
        )}
      </div>
    </main>
  )
}
