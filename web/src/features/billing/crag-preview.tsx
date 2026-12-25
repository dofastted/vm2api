import {
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type KeyboardEvent,
  type PointerEvent,
} from 'react'
import { Eye, GripVertical, Star } from 'lucide-react'
import { Button } from '@/components/ui/button'
import {
  BuyPanel,
  CouponRow,
  buildBill,
  defaultSku,
  passFallbackDescription,
  passFallbackName,
  planName,
  type PlanEditor,
} from './crag-buy-panel'
import {
  copyLabels,
  defaultCopy,
  yuan,
  type CopyKey,
  type CragProduct,
  type DraftPlan,
  type PaymentMethod,
} from './crag-catalog'
import {
  FEATURED_LABEL_MAX,
  featuredFallback,
  join,
  normalizeLayout,
} from './crag-layout'
import { PreviewField } from './crag-preview-field'
import {
  ancestorOrigin,
  parentSupports,
  parseDraftMessage,
  previewCaps,
  validOrigin,
  type DraftMessage,
  type PreviewDraft,
  type PreviewEdit,
  type PreviewFocus,
  type PreviewLayout,
  type PreviewReorder,
} from './crag-preview-protocol'
import {
  StoreFolds,
  StoreFrame,
  StoreOrders,
  StoreSegment,
  StoreSideOrders,
  ordersSummary,
  type FoldId,
  type OpenFolds,
} from './crag-store-view'

export type PreviewScene = 'normal' | 'closed' | 'empty'

const scenes = [
  ['normal', '正常'],
  ['closed', '停售'],
  ['empty', '空状态'],
] as const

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

/**
 * 后台改了折叠区里的内容，或选中了折叠区里的项目时，画布要自己展开，
 * 否则编辑的人看不到变化。返回要展开的折叠区和要切到的页面状态。
 */
export function revealFor(
  previous: DraftMessage | null,
  next: DraftMessage
): { folds: OpenFolds; scene?: PreviewScene; sku?: string } {
  const folds: OpenFolds = {}
  if (!next.edit) return { folds }
  if (next.selected === 'access_pass' && previous?.selected !== 'access_pass')
    folds.detail = true
  if (!previous || previous.product !== next.product) return { folds }

  const before = previous.draft
  const after = next.draft
  const plans = new Map(before.plans.map((plan) => [plan.sku, plan]))
  if (
    after.plans.some((plan) => {
      const old = plans.get(plan.sku)
      return (
        !!old &&
        (old.description !== plan.description ||
          old.renewable !== plan.renewable)
      )
    }) ||
    before.commerce?.access_pass?.description !==
      after.commerce?.access_pass?.description ||
    normalizeLayout(before.presentation?.layout).showMonthlyPrice !==
      normalizeLayout(after.presentation?.layout).showMonthlyPrice
  )
    folds.detail = true

  const changed = (key: CopyKey) =>
    (before.presentation?.[key] ?? '') !== (after.presentation?.[key] ?? '')
  if (changed('orders_title') || changed('empty_orders_text'))
    folds.orders = true
  const scene: PreviewScene | undefined = changed('unavailable_text')
    ? 'closed'
    : changed('empty_plans_text') || changed('empty_orders_text')
      ? 'empty'
      : previous.selected !== next.selected ||
          JSON.stringify(before.plans) !== JSON.stringify(after.plans)
        ? 'normal'
        : undefined
  return {
    folds,
    ...(scene ? { scene } : {}),
    ...(changed('custom_title') ? { sku: 'custom' } : {}),
  }
}

export function CragPreviewPage() {
  const [message, setMessage] = useState<DraftMessage | null>(null)
  const [selected, setSelected] = useState<string | null>(null)
  const [folds, setFolds] = useState<OpenFolds>({})
  const [scene, setScene] = useState<PreviewScene>('normal')
  const [announcement, setAnnouncement] = useState('')
  const parentOrigin = useRef<string | undefined>(undefined)
  const parentSource = useRef<Window | null>(null)
  const latestSeq = useRef<number | undefined>(undefined)
  const latest = useRef<DraftMessage | null>(null)
  /** 刚用键盘移动过的套餐。等后台回传新顺序后播报，并把焦点还给它。 */
  const moved = useRef<string | null>(null)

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
      const reveal = revealFor(latest.current, incoming)
      latest.current = incoming
      setMessage(incoming)
      setSelected(reveal.sku ?? incoming.selected ?? null)
      if (Object.keys(reveal.folds).length)
        setFolds((open) => ({ ...open, ...reveal.folds }))
      if (reveal.scene) setScene(reveal.scene)
      if (moved.current) {
        const visible = incoming.draft.plans.filter(
          (plan) => plan.enabled !== false
        )
        const index = visible.findIndex((plan) => plan.sku === moved.current)
        if (index >= 0)
          setAnnouncement(
            `${planName(visible[index])}已移到第 ${index + 1} 位，共 ${visible.length} 个`
          )
      }
    }
    window.addEventListener('message', onMessage)
    if (window.parent !== window)
      window.parent.postMessage(
        { type: 'crag-preview:ready', caps: [...previewCaps] },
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
    if (moved.current) {
      document
        .querySelector<HTMLButtonElement>(
          `[data-grip="${CSS.escape(moved.current)}"]`
        )
        ?.focus({ preventScroll: true })
      moved.current = null
    }
  }, [message])

  function send(data: object) {
    if (parentOrigin.current && parentSource.current)
      parentSource.current.postMessage(data, parentOrigin.current)
  }

  /** 会改草稿的消息只在编辑模式下发。 */
  function sendEdit(data: object) {
    if (message?.edit) send(data)
  }

  if (!message)
    return (
      <main
        id='main-content'
        tabIndex={-1}
        aria-busy='true'
        className='min-h-svh bg-background p-6 text-sm text-muted-foreground outline-none'
      >
        <div className='mx-auto max-w-[68rem] space-y-5'>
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
      canLayout={parentSupports(message, 'layout-1')}
      canReorder={parentSupports(message, 'reorder-1')}
      folds={folds}
      scene={scene}
      announcement={announcement}
      onToggle={(id) => setFolds((open) => ({ ...open, [id]: !open[id] }))}
      onScene={setScene}
      onPick={(sku) => {
        setSelected(sku)
        send({ type: 'crag-preview:select', sku })
      }}
      onFocus={(focus) => sendEdit({ type: 'crag-preview:focus', ...focus })}
      onEdit={(change) => sendEdit({ type: 'crag-preview:edit', ...change })}
      onLayout={(change) =>
        sendEdit({ type: 'crag-preview:layout', ...change })
      }
      onReorder={(change, byKeyboard) => {
        if (byKeyboard) moved.current = change.sku
        sendEdit({
          type: 'crag-preview:reorder',
          ...change,
          base: message.seq ?? 0,
        })
      }}
      onSwitchProduct={
        parentSupports(message, 'product-1')
          ? (product) => send({ type: 'crag-preview:product', product })
          : undefined
      }
    />
  )
}

/** 拖动时按指针位置算插到谁前面；落在原位返回 undefined。 */
export function dropBefore(
  order: readonly string[],
  sku: string,
  over: string,
  after: boolean
): string | null | undefined {
  if (over === sku) return undefined
  const index = order.indexOf(over)
  const from = order.indexOf(sku)
  if (index < 0 || from < 0) return undefined
  const target = after ? index + 1 : index
  if (target === from || target === from + 1) return undefined
  return order[target] ?? null
}

/** 键盘移动：方向键挪一位，Home/End 到头尾。到边了返回 undefined。 */
export function keyBefore(
  order: readonly string[],
  sku: string,
  key: string
): string | null | undefined {
  const index = order.indexOf(sku)
  if (index < 0) return undefined
  const last = order.length - 1
  if ((key === 'ArrowUp' || key === 'ArrowLeft') && index > 0)
    return order[index - 1]
  if ((key === 'ArrowDown' || key === 'ArrowRight') && index < last)
    return order[index + 2] ?? null
  if (key === 'Home' && index > 0) return order[0]
  if (key === 'End' && index < last) return null
  return undefined
}

function dropTarget(
  event: PointerEvent,
  order: readonly string[],
  sku: string
) {
  const card = document
    .elementsFromPoint(event.clientX, event.clientY)
    .map((element) => element.closest<HTMLElement>('[data-plan-grid] > *'))
    .find((element) => element?.dataset.sku)
  if (!card?.dataset.sku) return undefined
  const box = card.getBoundingClientRect()
  const single =
    box.width > (card.parentElement?.getBoundingClientRect().width ?? 0) * 0.9
  return dropBefore(
    order,
    sku,
    card.dataset.sku,
    single
      ? event.clientY > box.top + box.height / 2
      : event.clientX > box.left + box.width / 2
  )
}

const editSpot = 'pointer-events-auto relative z-10'
const priceButton =
  'pointer-events-auto relative z-10 cursor-pointer rounded-sm decoration-primary/60 decoration-dashed underline-offset-4 outline-none hover:underline focus-visible:underline focus-visible:ring-[3px] focus-visible:ring-ring/50 pointer-coarse:min-h-11'
const toolButton =
  'pointer-events-auto grid size-8 cursor-pointer place-items-center rounded-md text-muted-foreground outline-none hover:bg-accent hover:text-foreground focus-visible:ring-[3px] focus-visible:ring-ring/50 pointer-coarse:size-11'

const noop = () => {}

export function PreviewCanvas({
  draft,
  product,
  selected,
  edit = false,
  canLayout = false,
  canReorder = false,
  folds = {},
  scene = 'normal',
  announcement = '',
  onToggle = noop,
  onScene,
  onPick,
  onFocus,
  onEdit,
  onLayout,
  onReorder,
  onSwitchProduct,
}: {
  draft: PreviewDraft
  product?: CragProduct
  selected: string | null
  edit?: boolean
  /** 父页声明过对应能力才显示排版和排序控件。 */
  canLayout?: boolean
  canReorder?: boolean
  folds?: OpenFolds
  scene?: PreviewScene
  announcement?: string
  onToggle?: (id: FoldId) => void
  onScene?: (scene: PreviewScene) => void
  onPick: (sku: string) => void
  onFocus?: (focus: PreviewFocus) => void
  onEdit?: (change: PreviewEdit) => void
  onLayout?: (change: PreviewLayout) => void
  onReorder?: (change: PreviewReorder, byKeyboard: boolean) => void
  onSwitchProduct?: (product: CragProduct) => void
}) {
  const presentation = draft.presentation ?? {}
  const layout = normalizeLayout(presentation.layout)
  const activeProduct: CragProduct =
    product ??
    (draft.plans.some((plan) => plan.product === 'craggemini')
      ? 'craggemini'
      : 'crag-v2')
  const empty = scene === 'empty'
  const plans = empty
    ? []
    : draft.plans.filter((plan) => plan.enabled !== false)
  const rules = empty ? null : draft.commerce
  const hiddenPlan = empty
    ? undefined
    : draft.plans.find(
        (plan) => plan.sku === selected && plan.enabled === false
      )
  const customEnabled = !!rules && rules.custom_enabled !== false
  const pass = rules?.access_pass?.enabled ? rules.access_pass : undefined
  const minSlots = rules?.min_slots ?? 1
  const minMonths = rules?.min_months ?? 1
  const [slots, setSlots] = useState<string | null>(null)
  const [months, setMonths] = useState<string | null>(null)
  const [method, setMethod] = useState<PaymentMethod>('wxpay')
  const [couponOpen, setCouponOpen] = useState(false)
  const [drag, setDrag] = useState<{
    sku: string
    before: string | null | undefined
  } | null>(null)

  const sku =
    selected &&
    (plans.some((plan) => plan.sku === selected) ||
      (selected === 'custom' && customEnabled) ||
      (selected === 'access_pass' && pass))
      ? selected
      : defaultSku(plans, customEnabled, layout.featuredSku)
  const whole = (value: string, min: number, max: number) => {
    const number = /^\d+$/.test(value) ? Number(value) : NaN
    return number >= min && number <= max ? number : null
  }
  const slotText = slots ?? String(minSlots)
  const monthText = months ?? String(minMonths)
  const slotCount = rules ? whole(slotText, minSlots, rules.max_slots) : null
  const monthCount = rules
    ? whole(monthText, minMonths, rules.max_months)
    : null
  const bill = buildBill({
    sku: sku ?? '',
    plans,
    rules,
    slots: slotCount,
    months: monthCount,
    includePass: !!pass,
  })
  const overCap =
    !!rules && bill.total != null && bill.total > rules.max_amount_minor
  const passOnlyOver =
    overCap &&
    !!pass &&
    sku !== 'access_pass' &&
    bill.total! - pass.amount_minor <= rules.max_amount_minor

  function copy(key: CopyKey) {
    const maxLength = key.includes('title') ? 120 : 500
    return (
      <PreviewField
        key={key}
        label={copyLabels[key]}
        value={presentation[key] ?? ''}
        fallback={defaultCopy(key, activeProduct)}
        editable={edit}
        maxLength={maxLength}
        multiline={maxLength === 500}
        onSave={(value) => onEdit?.({ target: 'copy', key, value })}
      />
    )
  }

  const order = plans.map((plan) => plan.sku)
  const canDrag = edit && canReorder && order.length > 1

  function gripKeyDown(event: KeyboardEvent, target: string) {
    if (event.key === 'Escape') {
      setDrag(null)
      return
    }
    const before = keyBefore(order, target, event.key)
    if (before === undefined) return
    event.preventDefault()
    onReorder?.({ sku: target, before }, true)
  }

  function cardTools(plan: DraftPlan, featured: boolean) {
    if (!canDrag && !(edit && canLayout)) return null
    const name = planName(plan)
    const last = order[order.length - 1]
    const marker =
      drag && drag.before === plan.sku
        ? 'before'
        : drag && drag.before === null && plan.sku === last
          ? 'after'
          : undefined
    return (
      <div
        data-drop={marker}
        className={join(
          'pointer-events-none relative z-10 -mx-2 mb-1 flex items-center justify-between',
          marker === 'before'
            ? 'before:absolute before:-inset-x-2 before:-top-2 before:h-1 before:rounded-full before:bg-primary'
            : marker === 'after'
              ? 'before:absolute before:-inset-x-2 before:-top-2 before:h-1 before:rounded-full before:bg-primary/40'
              : ''
        )}
      >
        {canDrag ? (
          <button
            type='button'
            data-grip={plan.sku}
            aria-label={`移动${name}，按方向键调整顺序`}
            title='拖动排序，或按方向键'
            className={join(
              toolButton,
              'touch-none',
              drag?.sku === plan.sku ? 'cursor-grabbing' : 'cursor-grab'
            )}
            onKeyDown={(event) => gripKeyDown(event, plan.sku)}
            onPointerDown={(event) => {
              if (event.button !== 0) return
              event.currentTarget.setPointerCapture(event.pointerId)
              setDrag({ sku: plan.sku, before: undefined })
            }}
            onPointerMove={(event) => {
              if (drag?.sku !== plan.sku) return
              const before = dropTarget(event, order, plan.sku)
              if (before !== drag.before) setDrag({ sku: plan.sku, before })
            }}
            onPointerUp={(event) => {
              if (drag?.sku !== plan.sku) return
              const before = dropTarget(event, order, plan.sku)
              setDrag(null)
              if (before !== undefined)
                onReorder?.({ sku: plan.sku, before }, false)
            }}
            onPointerCancel={() => setDrag(null)}
          >
            <GripVertical aria-hidden className='size-4' />
          </button>
        ) : (
          <span />
        )}
        {canLayout ? (
          <button
            type='button'
            aria-pressed={featured}
            aria-label={featured ? `取消推荐${name}` : `推荐${name}`}
            title={featured ? '取消推荐' : '设为推荐'}
            className={toolButton}
            onClick={() =>
              onLayout?.({
                key: 'featured_sku',
                value: featured ? null : plan.sku,
              })
            }
          >
            <Star
              aria-hidden
              className={join(
                'size-4',
                featured ? 'fill-primary text-primary' : ''
              )}
            />
          </button>
        ) : null}
      </div>
    )
  }

  const editor: PlanEditor | undefined = edit
    ? {
        name: (plan) => (
          <span className={editSpot}>
            <PreviewField
              label='套餐名称'
              value={plan.name ?? ''}
              fallback={planName({ ...plan, name: undefined })}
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
        description: (plan) => (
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
        ),
        price: (plan, text) => (
          <button
            type='button'
            aria-label={`编辑价格，${text}`}
            title='在属性栏修改售价'
            className={priceButton}
            onClick={() => onFocus?.({ sku: plan.sku, field: 'price' })}
          >
            {text}
          </button>
        ),
        featured: () => (
          <span className={editSpot}>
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
          </span>
        ),
        tools: cardTools,
        passName: (policy) => (
          <PreviewField
            label='使用权名称'
            value={policy.name ?? ''}
            fallback={passFallbackName}
            editable
            maxLength={120}
            onSave={(value) =>
              onEdit?.({ target: 'access_pass', field: 'name', value })
            }
          />
        ),
        passDescription: (policy) => (
          <PreviewField
            label='使用权说明'
            value={policy.description ?? ''}
            fallback={passFallbackDescription}
            editable
            multiline
            maxLength={500}
            onSave={(value) =>
              onEdit?.({ target: 'access_pass', field: 'description', value })
            }
          />
        ),
        passPrice: (_policy, text) => (
          <button
            type='button'
            aria-label={`编辑使用权价格，${text}`}
            title='在属性栏修改一次性使用权价格'
            className={priceButton}
            onClick={() => onFocus?.({ sku: 'access_pass', field: 'price' })}
          >
            {text}
          </button>
        ),
      }
    : undefined

  const ordersSide = layout.ordersPosition === 'side'
  const orders = {
    summary: empty
      ? ordersSummary({ total: 0, pending: 0, attention: 0 })
      : '订单在正式页显示',
    body: () => (
      <StoreOrders copy={copy} empty>
        <p className='text-[13px] text-muted-foreground'>
          画布里没有真实订单，这里只能改标题和空状态文案。
        </p>
      </StoreOrders>
    ),
  }

  return (
    <main
      id='main-content'
      tabIndex={-1}
      className='min-h-svh bg-background px-3 py-4 text-foreground outline-none sm:px-6'
    >
      <div
        role='region'
        aria-label='画布工具'
        className='mx-auto mb-4 flex w-full max-w-[68rem] flex-wrap items-center gap-x-4 gap-y-2 rounded-lg border border-dashed bg-muted/40 px-3 py-2 text-[13px] text-muted-foreground'
      >
        <p role='note' className='flex min-w-0 items-center gap-1.5'>
          <Eye aria-hidden className='size-4 shrink-0' />
          未发布草稿，仅预览，不可购买
        </p>
        <div className='flex flex-wrap items-center gap-2 md:ms-auto'>
          {edit && canLayout ? (
            <>
              <StoreSegment
                label='每行套餐数'
                value={layout.planColumns}
                items={[
                  [1, '1 列'],
                  [2, '2 列'],
                  [3, '3 列'],
                ]}
                onChange={(value) => onLayout?.({ key: 'plan_columns', value })}
              />
              <StoreSegment
                label='订单区位置'
                value={layout.ordersPosition}
                items={[
                  ['below', '订单在下方'],
                  ['side', '订单在侧栏'],
                ]}
                onChange={(value) =>
                  onLayout?.({ key: 'orders_position', value })
                }
              />
              <Button
                type='button'
                size='sm'
                variant='ghost'
                onClick={() => onFocus?.({ target: 'layout' })}
              >
                更多布局
              </Button>
            </>
          ) : null}
          {onScene ? (
            <StoreSegment
              label='页面状态'
              value={scene}
              items={scenes}
              onChange={onScene}
            />
          ) : null}
        </div>
        <p aria-live='polite' className='sr-only'>
          {announcement}
        </p>
      </div>
      <StoreFrame
        product={activeProduct}
        products={['crag-v2', 'craggemini']}
        onProduct={onSwitchProduct}
        copy={copy}
        closed={scene === 'closed'}
        buy={
          <BuyPanel
            copy={copy}
            plans={plans}
            rules={rules}
            layout={layout}
            sku={sku}
            onSelect={onPick}
            pass={pass ? 'needed' : 'none'}
            custom={{
              slots: slotText,
              months: monthText,
              slotsInvalid: !!rules && slotCount === null,
              monthsInvalid: !!rules && monthCount === null,
              onSlots: setSlots,
              onMonths: setMonths,
            }}
            bill={bill}
            quoted={false}
            status={
              overCap && rules ? (
                <p role='status' className='text-[13px] text-destructive'>
                  {passOnlyOver
                    ? `和一次性使用权一起结账超过单笔最高 ${yuan(rules.max_amount_minor)}，还没有使用权的机器无法下单。`
                    : `超过单笔最高 ${yuan(rules.max_amount_minor)}，买家无法下单。`}
                </p>
              ) : null
            }
            coupon={
              rules ? (
                <CouponRow
                  open={couponOpen}
                  value=''
                  applied=''
                  disabled
                  onOpen={() => setCouponOpen(true)}
                />
              ) : null
            }
            pay={{
              methods: scene === 'closed' ? [] : ['wxpay', 'alipay'],
              method,
              onMethod: setMethod,
              disabled: true,
              closedText:
                scene === 'closed' ? '暂不可下单' : '仅预览，不可购买',
            }}
            detailOpen={folds.detail === true}
            onToggle={onToggle}
            hiddenPlan={hiddenPlan}
            side={
              ordersSide ? (
                <StoreSideOrders
                  open={folds}
                  onToggle={onToggle}
                  orders={orders}
                />
              ) : undefined
            }
            editor={editor}
          />
        }
        folds={
          <StoreFolds
            product={activeProduct}
            ordersSide={ordersSide}
            open={folds}
            onToggle={onToggle}
            slots={{
              summary: empty
                ? { capacity: 0 }
                : { capacity: 5, running: 4, free: 1 },
              body: () => (
                <p className='text-sm text-muted-foreground'>
                  摘要里是示例数字。正式页在这里显示到期水位、每个槽位的状态和激活记录，数据来自买家本机，不在套餐目录里。
                </p>
              ),
            }}
            orders={orders}
            tools={{
              body: () => (
                <p className='text-sm text-muted-foreground'>
                  高级工具不在套餐目录里，画布中不显示。
                </p>
              ),
            }}
          />
        }
      />
    </main>
  )
}
