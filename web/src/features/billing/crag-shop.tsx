import {
  Suspense,
  lazy,
  useEffect,
  useRef,
  useState,
  type ReactNode,
} from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { VIEW_TITLES } from '@/config/nav'
import type { StatusTone } from '@/types/status'
import { Check, Copy, RefreshCw } from 'lucide-react'
import { IconTelegram } from '@/assets/brand-icons'
import { api, cragDeviceApi, isApiError } from '@/lib/api'
import { randomUUID } from '@/lib/random-uuid'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Skeleton } from '@/components/ui/skeleton'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { PageHeader } from '@/components/page-header'
import { StatusMark } from '@/components/status-mark'
import {
  describeCragOrderActivationFailure,
  type CragOrderActivationRecovery,
} from '@/features/vm/crag-subscription-errors'
import type { CragHostStatus } from '@/features/vm/queries'
import {
  formatPlanDetails,
  monthlyPrice,
  planMonths,
  termLabel,
  yuan,
  type CommerceRules,
  type CragPlan,
  type Presentation,
} from './crag-catalog'
import {
  CragCommerce,
  CragPaymentButtons,
  paymentLabels as methods,
  quoteProblem,
  type CommerceSelection,
  type PaymentMethod as Method,
} from './crag-commerce'
import { normalizeLayout, ordersSideClass } from './crag-layout'
import { CragPlanPicker } from './crag-plan-picker'

export { formatPlanDetails, termLabel } from './crag-catalog'
export type { CragPlan, Presentation } from './crag-catalog'

const LazyCragSubscriptionPage = lazy(() =>
  import('./crag-subscription-view').then((mod) => ({
    default: mod.CragSubscriptionPage,
  }))
)

export function CragSubscriptionPage() {
  return (
    <Suspense
      fallback={
        <div
          role='status'
          aria-busy='true'
          aria-label='正在加载订阅页面'
          className='mx-auto max-w-7xl space-y-4 px-4 py-6 sm:px-6'
        >
          <Skeleton className='h-28 w-full rounded-xl' aria-hidden='true' />
          <Skeleton className='h-48 w-full rounded-xl' aria-hidden='true' />
        </div>
      }
    >
      <LazyCragSubscriptionPage />
    </Suspense>
  )
}

export const shopRoot = '/api/panel/crag-shop'
export const geminiShopRoot = '/api/panel/gemini/crag-shop'
export const hostRoot = '/api/panel/crag-subscription'
export const geminiHostRoot = '/api/panel/gemini/crag-subscription'
export type ShopProduct = 'crag-v2' | 'craggemini'
const catalogIntervalMs = 60_000
const catalogTimeoutMs = 15_000
const catalogFocusMinGapMs = 10_000
const catalogCachePrefix = 'vm2api:crag-shop:catalog:v1:'
type Catalog = {
  plans: CragPlan[]
  payment_methods: Method[]
  commerce?: CommerceRules
  presentation?: Presentation
  revision?: number
  catalog_hash?: string
  stale?: boolean
}
type CatalogResponse =
  | Catalog
  | {
      unchanged: true
      catalog_hash?: string
      stale?: boolean
    }
type CatalogState =
  | { status: 'loading' }
  | { status: 'ready'; data: Catalog }
  | { status: 'error' }

const isCatalogHash = (value: unknown): value is string =>
  typeof value === 'string' && /^[a-f0-9]{64}$/.test(value)

function catalogStorageKey(device: boolean, product: ShopProduct = 'crag-v2') {
  const scope = device ? 'device' : 'panel'
  return product === 'craggemini'
    ? `${catalogCachePrefix}${scope}:craggemini`
    : `${catalogCachePrefix}${scope}`
}

function readCachedCatalog(
  device: boolean,
  product: ShopProduct = 'crag-v2'
): Catalog | null {
  try {
    if (typeof localStorage === 'undefined') return null
    const raw = localStorage.getItem(catalogStorageKey(device, product))
    if (!raw) return null
    const parsed = JSON.parse(raw) as unknown
    if (
      !parsed ||
      typeof parsed !== 'object' ||
      Array.isArray(parsed) ||
      !Array.isArray((parsed as Catalog).plans) ||
      !Array.isArray((parsed as Catalog).payment_methods)
    ) {
      return null
    }
    return parsed as Catalog
  } catch {
    return null
  }
}

function writeCachedCatalog(
  device: boolean,
  data: Catalog,
  product: ShopProduct = 'crag-v2'
) {
  try {
    if (typeof localStorage === 'undefined') return
    const { stale: _stale, ...snapshot } = data
    localStorage.setItem(
      catalogStorageKey(device, product),
      JSON.stringify(snapshot)
    )
  } catch {
    // Ignore storage quota or restricted browser mode failures.
  }
}

function defaultPlanSku(data: Catalog): string | undefined {
  const visiblePlans = data.plans.filter((plan) => plan.enabled !== false)
  if (!visiblePlans.length && !data.commerce) return undefined
  return (
    visiblePlans.find((plan) => plan.remaining !== 0)?.sku ??
    (data.commerce && data.commerce.custom_enabled !== false
      ? 'custom'
      : visiblePlans[0]?.sku)
  )
}
type Order = {
  sku: string
  term: CragPlan['term'] | null
  months?: number
  amount_minor: CragPlan['amount_minor'] | null
  slot_limit: CragPlan['slot_limit'] | null
  order_id: string
  created_at: number
  request_id?: string
  expected_amount_minor?: number
  payment_method: Method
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
    vm_id?: string
    error_code?: string
    recovery?: CragOrderActivationRecovery
    authority_request_id?: string
  }
}
type Checkout = Order & { url?: string; data?: Record<string, string> }
type OrderPage = { orders: Order[]; next_offset: number | null }
type ApplicationFeedback = {
  state: 'applying' | 'checking' | 'error' | 'unconfirmed' | 'success'
  text: string
}
type Intent = CommerceSelection & {
  payment_method: Method
  request_id: string
  expected_amount_minor?: number
  activation_target?: { vm_id: string }
}
type PendingPurchase = {
  selection: CommerceSelection
  paymentMethod: Method
  price?: number
  planLabel: string
  amountLabel: string
  deliveryLabel: string
}
const dateTime = new Intl.DateTimeFormat('zh-CN', {
  dateStyle: 'medium',
  timeStyle: 'short',
})
const orderSteps = [
  { label: '建单', done: '已建单' },
  { label: '付款', done: '已付款' },
  { label: '发码', done: '可领取兑换码' },
] as const
const completedSteps: Record<Order['status'], number> = {
  reserved: 0,
  pending: 1,
  paid: 2,
  fulfilled: 3,
  cancelled: 0,
}
const orderTones: Record<Order['status'], StatusTone> = {
  reserved: { key: 'reserved', cls: 'none', text: '待确认订单' },
  pending: { key: 'pending', cls: 'caution', text: '待支付' },
  paid: { key: 'paid', cls: 'caution', text: '已付款，发码中' },
  fulfilled: { key: 'fulfilled', cls: 'ok', text: '已发码' },
  cancelled: { key: 'cancelled', cls: 'none', text: '已取消' },
}
const activationTones: Record<
  NonNullable<Order['activation']>['state'],
  StatusTone
> = {
  manual: { key: 'manual', cls: 'none', text: '手动激活' },
  awaiting_fulfillment: {
    key: 'awaiting_fulfillment',
    cls: 'none',
    text: '等待交付后自动激活',
  },
  activating: { key: 'activating', cls: 'caution', text: '正在自动激活' },
  active: { key: 'active', cls: 'ok', text: '原订单已完成激活' },
  needs_attention: { key: 'needs_attention', cls: 'bad', text: '激活待处理' },
  ready_to_apply: {
    key: 'ready_to_apply',
    cls: 'caution',
    text: '待应用到本机',
  },
}

function automaticOrder(order: Order) {
  return (
    !!order.activation &&
    (order.activation.state !== 'manual' || !!order.activation.vm_id)
  )
}

export function SubscriptionTime({ seconds }: { seconds: number }) {
  const date = new Date(seconds * 1000)
  if (!Number.isFinite(date.getTime())) return <>—</>
  return <time dateTime={date.toISOString()}>{dateTime.format(date)}</time>
}

export function hostRedemptionError(error: unknown) {
  switch (isApiError(error) ? error.code : undefined) {
    case 'crag_subscription_invalid_request':
      return '请输入有效的订阅使用券'
    case 'crag_subscription_origin_denied':
      return '当前页面来源校验未通过，请刷新面板或检查反向代理 Host 头配置后重试。'
    case 'redeem_unavailable':
      return '此码不可用于本机订阅或已失效'
    case 'host_redeem_conflict':
      return '此码与当前宿主机或订阅不匹配'
    case 'crag_subscription_host_package_unready':
      return '请先在内核页拉取可信 CRAG 发行包'
    case 'crag_subscription_host_package_changed':
      return '未完成的兑换对应另一版 CRAG 发行包。请由管理员在本机订阅中确认使用当前发行包恢复原兑换。'
    case 'crag_subscription_recovery_unverified':
      return '尚无法确认原兑换结果。原记录已保留，请联系管理员核对原订单，不要重复购买或重置凭据。'
    case 'crag_subscription_invalid_redemption_receipt':
      return '本机保存的兑换确认记录未通过校验。请联系管理员核对原订单和订阅数据，不要删除记录或重新购买。'
    case 'payload_key_unknown':
      return '授权服务已不再提供原兑换记录的 CRAG 发行包密钥。原记录已保留，请核对原订单，不要重复兑换或重置凭据。'
    case 'issuer_mismatch':
      return '原兑换记录的 CRAG 签发者与授权服务不一致。请恢复匹配的可信发行包后再重试。'
    case 'auth_forbidden': {
      const details = isApiError(error) ? error.details : undefined
      const id = (details as { authority_request_id?: unknown } | undefined)
        ?.authority_request_id
      const recovery = (details as { recovery?: unknown } | undefined)?.recovery
      const validId =
        typeof id === 'string' &&
        /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/i.test(
          id
        )
      const reason =
        recovery === 'host_id_collision'
          ? '授权服务拒绝了这台宿主机的兑换请求（检测到宿主设备标识冲突，常见于克隆镜像未重置 /etc/machine-id）。'
          : recovery === 'not_activated'
            ? '授权服务拒绝了这台宿主机的身份与凭据（本机尚无已签名的宿主授权记录）。'
            : '授权服务拒绝了这台宿主机的兑换请求。'
      return `${reason}请联系管理员核对原订单，不要重置宿主凭据。${validId ? `请求 ID：${id}` : ''}`
    }
    case 'crag_subscription_sync_pending':
      return '上一笔兑换待同步。请点「继续同步」核对原码，不要提交新码。'
    case 'crag_subscription_busy':
      return '另一项宿主订阅操作正在处理，请稍后再试。'
    case 'crag_subscription_authority_unavailable':
      return '未收到授权服务的确认。若显示待同步，请点「继续同步」核对原码，不要重新购买。'
    case 'crag_subscription_host_identity_changed':
      return '本机身份与已保存的订阅不一致。请恢复原实例的身份配置，不要重置凭据。'
    case 'crag_subscription_invalid_entitlement':
      return '未能验证返回的订阅权益。请保留原码并继续同步，不要重新购买。'
    default:
      return '兑换尚未确认，请刷新或继续同步'
  }
}

function applicationError(
  error: unknown,
  unconfirmed = '未能确认本机订阅到账，请核对原订单，不要重复购买。'
) {
  const code = isApiError(error) ? error.code : ''
  let text: string
  if (code === 'shop_device_package_unready') {
    text =
      '本机缺少可用的 CRAG 发行包。请让管理员在内核页拉取后，重试应用原订单。'
  } else if (code === 'host_redeem_conflict') {
    text =
      '原订单的使用券与本机订阅不匹配。请联系管理员核对绑定的服务器，不要重新购买。'
  } else if (code === 'redeem_unavailable') {
    text =
      '授权服务未接受原订单的使用券。请联系管理员或供应方核对该订单，不要重新购买。'
  } else if (code === 'payload_key_unknown') {
    text =
      '授权服务已不再提供原兑换记录的 CRAG 发行包密钥。原记录已保留，请联系管理员核对原订单，不要重复购买或重置凭据。'
  } else if (code === 'issuer_mismatch') {
    text =
      '原兑换记录的 CRAG 签发者与授权服务不一致。请让管理员恢复匹配的可信发行包后，再重试应用原订单。'
  } else if (code === 'shop_redemption_changed') {
    text =
      '供应方为同一订单返回了不同的使用券，应用已停止。请联系管理员核对原订单，不要另行兑换或重新购买。'
  } else if (
    code.startsWith('crag_subscription_') ||
    code === 'auth_forbidden'
  ) {
    text = hostRedemptionError(error)
  } else if (
    /^shop_(device_(unavailable|checkout_required)|host_identity_changed|private_storage_unavailable|order_recover_conflict)$/.test(
      code
    )
  ) {
    text = quoteProblem(error)
  } else if (code === 'shop_session_stale') {
    // Not the same as being signed out: the session is valid but predates the buyer
    // binding, so "please sign in" would be advice the user is already following.
    text = '登录状态需要刷新才能读取订单。请重新登录一次，不要重复购买。'
  } else if (isApiError(error) && error.status === 401) {
    text = '登录已过期，请重新登录后核对原订单。'
  } else {
    text = unconfirmed
  }
  const details = isApiError(error) ? error.details : undefined
  const requestId = (details as { authority_request_id?: unknown } | undefined)
    ?.authority_request_id
  if (
    code !== 'auth_forbidden' &&
    typeof requestId === 'string' &&
    /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/i.test(
      requestId
    )
  )
    text += ` 请求 ID：${requestId}`
  return text
}

// Order ids are randomUUID v4, which is also what makes one usable as the buyer's own
// proof when recovering an order: it cannot be guessed or enumerated.
function isOrderId(value: string) {
  return /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/i.test(
    value
  )
}

export function quotaLabel(value: number | 'unlimited' | null | undefined) {
  return value === 'unlimited' ? '不限' : (value ?? '待核对')
}

function OrderProgress({
  status,
  automatic,
}: {
  status: Order['status']
  automatic: boolean
}) {
  const done = completedSteps[status]
  return (
    <ol aria-label='订单交付进度' className='grid grid-cols-3 gap-2 text-xs'>
      {orderSteps.map((step, index) => (
        <li
          key={step.label}
          aria-current={index === done ? 'step' : undefined}
          className='min-w-0'
        >
          <span
            aria-hidden='true'
            className={`mb-1.5 block h-1 rounded-full ${index < done ? 'bg-primary' : index === done ? 'bg-primary/45' : 'bg-border'}`}
          />
          <span
            className={index <= done ? 'font-medium' : 'text-muted-foreground'}
          >
            {index < done
              ? automatic && index === 2
                ? '已交付'
                : step.done
              : step.label}
          </span>
        </li>
      ))}
    </ol>
  )
}

function planTerms(plan: Pick<Order, 'amount_minor' | 'slot_limit'>) {
  if (plan.amount_minor === null || plan.slot_limit === null)
    return '金额与额度待确认'
  const { price, quota } = formatPlanDetails(plan.amount_minor, plan.slot_limit)
  return `${price} · ${quota}`
}

export function CragDevicePurchasePage() {
  return (
    <div className='mx-auto max-w-7xl px-4 py-6 sm:px-6'>
      <ShopOrders device owner='' isAdmin={false} overview={null} />
    </div>
  )
}

export type OverviewContext = {
  channels: readonly Method[]
  busy: boolean
  onRenewOrder: (orderId: string, amountMinor: number, method: Method) => void
}

export function ShopOrders({
  device = false,
  product = 'crag-v2',
  shopApiRoot,
  renderProductTabs,
  onFulfilledActive,
  extraAction,
  onApplyRenewal,
  summary,
  hostDeck,
  isAdmin,
  host,
  owner,
  overview,
}: {
  device?: boolean
  product?: ShopProduct
  shopApiRoot?: string
  renderProductTabs?: (content: ReactNode) => ReactNode
  onFulfilledActive?: () => void
  extraAction?: ReactNode
  onApplyRenewal?: (orderId: string) => Promise<void>
  summary?: ((plans: CragPlan[]) => ReactNode) | ReactNode | null
  hostDeck?: ((onUpdated: () => void) => ReactNode) | null
  isAdmin: boolean
  host?: CragHostStatus
  owner: string
  overview: ((onUpdated: () => void, ctx: OverviewContext) => ReactNode) | null
}) {
  const isGemini = product === 'craggemini'
  const qc = useQueryClient()
  const request = device ? cragDeviceApi : api
  const root = device ? '' : (shopApiRoot ?? shopRoot)
  const cachedCatalog = readCachedCatalog(device, product)
  const [applied, setApplied] = useState<string[]>([])
  const [catalog, setCatalog] = useState<CatalogState>(
    cachedCatalog
      ? { status: 'ready', data: cachedCatalog }
      : { status: 'loading' }
  )
  const [catalogRevision, setCatalogRevision] = useState(0)
  const refreshCatalog = useRef<((force?: boolean) => void) | null>(null)
  const [orders, setOrders] = useState<Order[]>()
  const [offset, setOffset] = useState(0)
  const [nextOffset, setNextOffset] = useState<number | null>(null)
  const [staleOrders, setStaleOrders] = useState<string[]>([])
  const [ordersFailed, setOrdersFailed] = useState(false)
  const [loading, setLoading] = useState(true)
  const [revision, refresh] = useState(0)
  const [planSku, setPlanSku] = useState<string | undefined>(
    cachedCatalog ? defaultPlanSku(cachedCatalog) : undefined
  )
  const [busy, setBusy] = useState(false)
  const [notice, setNotice] = useState('')
  const [problem, setProblem] = useState('')
  const [cancelTarget, setCancelTarget] = useState<Order>()
  const [claim, setClaim] = useState<{
    order_id: string
    redemption_code: string
  }>()
  const intent = useRef<Intent | null>(null)
  const operating = useRef(false)
  const [targetVmId, setTargetVmId] = useState('')
  const [applications, setApplications] = useState<
    Record<string, ApplicationFeedback>
  >({})
  const [ordersProblem, setOrdersProblem] = useState('')
  // Keep these last: the unit tests inject state by useState call order, so inserting a
  // hook above shifts every index after it and silently rewires unrelated assertions.
  const [recoverOpen, setRecoverOpen] = useState(false)
  const [recoverId, setRecoverId] = useState('')
  const [pendingPurchase, setPendingPurchase] = useState<PendingPurchase>()
  const [recoverProblem, setRecoverProblem] = useState('')
  const [copiedVoucher, setCopiedVoucher] = useState<{
    orderId: string
    ok: boolean
  } | null>(null)
  // A cancelled or expired checkout is history, not work. It stays reachable, but the
  // order the buyer came for should not have to be found among closed ones.
  const activeOrders = orders?.filter((order) => order.status !== 'cancelled')
  const closedOrders = orders?.filter((order) => order.status === 'cancelled')
  const targets = useQuery({
    queryKey: ['panel', 'crag-shop', 'activation-targets', owner],
    queryFn: ({ signal }) =>
      api<{ targets: { vm_id: string }[] }>(`${shopRoot}/activation-targets`, {
        signal,
        cache: 'no-store',
      }),
    enabled: isAdmin && !isGemini,
    retry: false,
    refetchInterval: catalogIntervalMs,
    refetchIntervalInBackground: false,
  })
  const eligibleTargets =
    isAdmin && !targets.isError ? (targets.data?.targets ?? []) : []
  const targetAvailable =
    !targetVmId ||
    (isAdmin &&
      !targets.isFetching &&
      !targets.isError &&
      eligibleTargets.some((target) => target.vm_id === targetVmId))

  useEffect(() => {
    function afterCheckout(event: PageTransitionEvent) {
      if (event.persisted) refresh((value) => value + 1)
    }
    window.addEventListener('pageshow', afterCheckout)
    return () => window.removeEventListener('pageshow', afterCheckout)
  }, [])

  useEffect(() => {
    let active: { controller: AbortController; timeout: number } | undefined
    const initial = readCachedCatalog(device, product)
    let currentHash = isCatalogHash(initial?.catalog_hash)
      ? initial.catalog_hash
      : undefined
    let hasReady = initial !== null
    let lastCheckedAt = 0

    function loadCatalog(force = false) {
      // Focus, interval and manual refresh share one bounded request.
      if (active) return
      const now = Date.now()
      if (
        !force &&
        hasReady &&
        lastCheckedAt > 0 &&
        now - lastCheckedAt < catalogFocusMinGapMs
      ) {
        return
      }
      const controller = new AbortController()
      const timeout = window.setTimeout(() => {
        active = undefined
        controller.abort()
        setCatalog((current) =>
          current.status === 'ready' ? current : { status: 'error' }
        )
      }, catalogTimeoutMs)
      const catalogRequest = { controller, timeout }
      active = catalogRequest

      const params = new URLSearchParams()
      if (currentHash) params.set('hash', currentHash)
      if (force) params.set('refresh', '1')
      const suffix = params.toString() ? `?${params.toString()}` : ''

      void request<CatalogResponse>(`${root}/plans${suffix}`, {
        signal: controller.signal,
        cache: 'no-store',
      })
        .then((data) => {
          if (active !== catalogRequest) return
          lastCheckedAt = Date.now()
          if (
            data &&
            typeof data === 'object' &&
            'unchanged' in data &&
            data.unchanged === true
          ) {
            if (isCatalogHash(data.catalog_hash)) {
              currentHash = data.catalog_hash
            }
            return
          }
          const catalogData = data as Catalog
          if (
            !Array.isArray(catalogData?.plans) ||
            !Array.isArray(catalogData?.payment_methods)
          ) {
            setCatalog((current) =>
              current.status === 'ready' ? current : { status: 'error' }
            )
            return
          }
          const nextHash = isCatalogHash(catalogData.catalog_hash)
            ? catalogData.catalog_hash
            : undefined
          if (hasReady && nextHash && nextHash === currentHash) {
            return
          }
          currentHash = nextHash
          hasReady = true
          writeCachedCatalog(device, catalogData, product)
          setCatalog({ status: 'ready', data: catalogData })
          setCatalogRevision((current) => current + 1)
          const fallbackSku = defaultPlanSku(catalogData)
          if (fallbackSku !== undefined) {
            // Keep the buyer's choice across refreshes, even while payment is closed.
            setPlanSku((sku) => sku ?? fallbackSku)
          }
        })
        .catch(() => {
          if (active === catalogRequest) {
            setCatalog((current) =>
              current.status === 'ready' ? current : { status: 'error' }
            )
          }
        })
        .finally(() => {
          window.clearTimeout(timeout)
          if (active === catalogRequest) active = undefined
        })
    }

    function onVisible() {
      if (document.visibilityState === 'visible') loadCatalog(false)
    }

    function onFocus() {
      loadCatalog(false)
    }

    refreshCatalog.current = (force = false) => loadCatalog(force)
    loadCatalog(false)
    const interval = window.setInterval(() => {
      if (
        typeof document === 'undefined' ||
        document.visibilityState !== 'hidden'
      ) {
        loadCatalog(false)
      }
    }, catalogIntervalMs)
    window.addEventListener('focus', onFocus)
    document.addEventListener('visibilitychange', onVisible)
    return () => {
      refreshCatalog.current = null
      window.clearInterval(interval)
      window.removeEventListener('focus', onFocus)
      document.removeEventListener('visibilitychange', onVisible)
      if (active) {
        window.clearTimeout(active.timeout)
        active.controller.abort()
        active = undefined
      }
    }
  }, [device, product, request, root])

  useEffect(() => {
    const controller = new AbortController()
    const { signal } = controller
    setLoading(true)
    void request<OrderPage>(`${root}/orders?offset=${offset}`, { signal })
      .then(async (page) => {
        const visible = page.orders.slice()
        const stale: string[] = []
        const pending = visible
          .map((order, index) => ({ order, index }))
          .filter(
            ({ order }) =>
              order.status !== 'cancelled' &&
              (order.status !== 'fulfilled' ||
                (automaticOrder(order) && order.activation?.state !== 'active'))
          )
        for (let i = 0; i < pending.length && !signal.aborted; i += 4) {
          await Promise.all(
            pending.slice(i, i + 4).map(async ({ order, index }) => {
              try {
                visible[index] = await request<Order>(
                  `${root}/orders/${encodeURIComponent(order.order_id)}`,
                  { signal }
                )
              } catch {
                stale.push(order.order_id)
              }
            })
          )
        }
        return { ...page, orders: visible, stale }
      })
      .then(
        (mine) => {
          if (signal.aborted) return
          setOrders(mine.orders)
          setNextOffset(mine.next_offset)
          setStaleOrders(mine.stale)
          setOrdersFailed(false)
          setOrdersProblem('')
          setLoading(false)
          if (
            isAdmin &&
            mine.orders.some(
              (item) =>
                item.status === 'fulfilled' &&
                item.activation?.state === 'active'
            )
          ) {
            onFulfilledActive?.()
          }
        },
        (error: unknown) => {
          if (signal.aborted) return
          setOrders(undefined)
          setNextOffset(null)
          setStaleOrders([])
          setOrdersFailed(true)
          setOrdersProblem(
            applicationError(
              error,
              '暂时无法读取历史订单，请刷新重试；到账结果以原订单确认为准。'
            )
          )
          setLoading(false)
        }
      )
    return () => controller.abort()
  }, [offset, request, revision, root])

  function resolveActionProblem(error: unknown, fallback: string) {
    return isApiError(error) &&
      (error.code === 'shop_order_paid' ||
        error.code === 'shop_order_cannot_cancel')
      ? error.code === 'shop_order_paid'
        ? '此订单已完成支付，不能取消。请刷新查看交付状态。'
        : '订单状态已变化，无法取消。请刷新订单核对状态。'
      : isApiError(error) && error.code === 'shop_device_package_unready'
        ? '本机缺少可用的 CRAG 发行包。请让管理员从内核页拉取后，重试应用原订单。'
        : isApiError(error) &&
            /^shop_(device_(unavailable|checkout_required)|host_identity_changed|private_storage_unavailable|order_recover_conflict)$/.test(
              error.code
            )
          ? quoteProblem(error)
          : isApiError(error) && error.status === 401
            ? '登录已过期，请重新登录后查看历史订单。'
            : isApiError(error) &&
                error.code === 'shop_activation_target_unavailable'
              ? '所选槽位暂不可用。请先核对历史订单，再刷新激活目标或选择仅领取兑换码。'
              : isApiError(error) && error.code === 'shop_activation_disabled'
                ? '当前实例已暂停自动激活（VM2API_CRAG_SHOP_AUTO_ACTIVATION=0）。请先恢复自动激活配置后再重试原订单。'
                : isApiError(error) &&
                    /access_pass|coupon|stock|sold_out|inventory|renew|price|amount|cap/.test(
                      error.code ?? ''
                    )
                  ? quoteProblem(error)
                  : fallback
  }

  async function run(action: () => Promise<void>, fallback: string) {
    if (operating.current) return
    operating.current = true
    setBusy(true)
    setProblem('')
    setNotice('')
    try {
      await action()
    } catch (error) {
      setProblem(resolveActionProblem(error, fallback))
    } finally {
      operating.current = false
      setBusy(false)
    }
  }

  async function submitRecoverOrder() {
    const id = recoverId.trim()
    if (!isOrderId(id) || operating.current) return
    operating.current = true
    setBusy(true)
    setRecoverProblem('')
    setProblem('')
    setNotice('')
    try {
      const recovered = await request<Order>(
        `${root}/orders/${encodeURIComponent(id)}/recover`,
        { method: 'POST', body: '{}' }
      )
      if (recovered.order_id !== id) throw new Error('order mismatch')
      setRecoverOpen(false)
      setRecoverId('')
      setRecoverProblem('')
      refresh((n) => n + 1)
      setNotice('已找回该订单，请在历史订单中核对支付与激活状态。')
    } catch (error) {
      setRecoverProblem(
        resolveActionProblem(error, '未能找回该订单，请核对订单号后重试。')
      )
    } finally {
      operating.current = false
      setBusy(false)
    }
  }

  async function applyDeviceOrder(order: Order, checkOnly = false) {
    if (operating.current) return
    operating.current = true
    setBusy(true)
    const feedback = (value: ApplicationFeedback) =>
      setApplications((prior) => ({ ...prior, [order.order_id]: value }))
    const requestOrder = async (apply: boolean) => {
      const updated = await request<Order>(
        `${root}/orders/${encodeURIComponent(order.order_id)}${apply ? '/apply' : ''}`,
        {
          ...(apply ? { method: 'POST', body: '{}' } : {}),
          signal: AbortSignal.timeout(15_000),
        }
      )
      if (updated.order_id !== order.order_id) throw new Error('order mismatch')
      setOrders((prior) =>
        prior?.map((item) =>
          item.order_id === updated.order_id ? updated : item
        )
      )
      return updated
    }
    const confirm = async (updated: Order) => {
      if (updated.activation?.state !== 'active') return false
      feedback({
        state: 'success',
        text: '订阅额度已加入此服务器。请在内核页选择槽位并启用 CRAG。',
      })
      await qc.invalidateQueries({
        queryKey: ['crag-host-subscription'],
      })
      return true
    }
    feedback({
      state: checkOnly ? 'checking' : 'applying',
      text: checkOnly
        ? '正在核对原订单的到账结果…'
        : '正在将订阅额度充入此服务器…',
    })
    try {
      const updated = await requestOrder(!checkOnly)
      if (!(await confirm(updated)))
        feedback({
          state: 'unconfirmed',
          text: '原订单尚未确认到账。请继续核对原订单，或重试同一订单的应用；不要重复购买。',
        })
    } catch (error) {
      const uncertain =
        !isApiError(error) || error.status === 0 || error.status >= 500
      if (!checkOnly && uncertain) {
        feedback({ state: 'checking', text: '应用结果待确认，正在核对原订单…' })
        try {
          if (await confirm(await requestOrder(false))) return
        } catch {
          // A failed status request cannot establish whether redemption succeeded.
        }
      }
      feedback({
        state: uncertain || checkOnly ? 'unconfirmed' : 'error',
        text: applicationError(error),
      })
    } finally {
      operating.current = false
      setBusy(false)
    }
  }

  function start(input: Intent, resumeId?: string) {
    return run(
      async () => {
        if (!resumeId) intent.current = input
        const order = await request<Checkout>(
          resumeId
            ? `${root}/orders/${encodeURIComponent(resumeId)}/resume`
            : `${root}/orders`,
          {
            method: 'POST',
            body: resumeId ? '{}' : JSON.stringify(input),
          }
        ).catch((error: unknown) => {
          refresh((n) => n + 1)
          if (
            isApiError(error) &&
            error.code === 'shop_activation_target_unavailable'
          )
            void targets.refetch()
          refreshCatalog.current?.(true)
          throw error
        })
        if (order.status === 'pending' && order.url && order.data) {
          if (
            order.payment_method !== input.payment_method ||
            (resumeId && order.order_id !== resumeId)
          )
            throw new Error('checkout order mismatch')
          pay(order.url, order.data)
        } else if (order.status === 'cancelled')
          setNotice('该订单已取消，请选择套餐重新下单。')
        else if (order.status === 'paid')
          setNotice('已付款，等待交付，请勿重复支付。')
        else if (order.status === 'fulfilled')
          setNotice(
            device
              ? '订单已交付，请在历史订单中应用到本机。'
              : automaticOrder(order)
                ? '订单已交付，请查看原订单的激活状态。'
                : '兑换码已就绪，请在原订单领取。'
          )
        else setNotice('当前无法打开收银台，请稍后从原订单重试。')
        if (intent.current?.request_id === input.request_id)
          intent.current = null
        refresh((n) => n + 1)
        setOffset(0)
      },
      resumeId
        ? '未能恢复原订单的付款信息。请先刷新历史订单，不要重复付款。'
        : '未能确认下单结果。请先查看历史订单，或重试同一订单，不要重复付款。'
    )
  }

  function pay(action: string, data: Record<string, string>) {
    const url = new URL(action)
    if (url.protocol !== 'https:' || url.username || url.password || url.hash)
      throw new Error('invalid checkout URL')
    const form = document.createElement('form')
    form.hidden = true
    form.action = url.href
    form.method = 'POST'
    form.target = '_self'
    form.rel = 'noreferrer'
    for (const [key, value] of Object.entries(data)) {
      const field = document.createElement('input')
      field.type = 'hidden'
      field.name = key
      field.value = value
      form.append(field)
    }
    document.body.append(form)
    try {
      HTMLFormElement.prototype.submit.call(form)
    } finally {
      form.remove()
    }
    setNotice('正在前往收银台。支付后返回此页刷新历史订单。')
  }

  const allPlans = catalog.status === 'ready' ? catalog.data.plans : []
  const plans = allPlans.filter((plan) => plan.enabled !== false)
  const presentation =
    catalog.status === 'ready' ? catalog.data.presentation : undefined
  // 纯函数，不包 useMemo：预览页的测试 mock 对 hook 调用顺序敏感，两边保持同一写法。
  const layout = normalizeLayout(presentation?.layout)
  // 目录没有 layout 时等同于全默认排版（crag-auth 在布局等于默认时直接不写该键），
  // 所以订单区位置一律由 orders_position 决定，不再看 isAdmin。
  const ordersSide = layout.ordersPosition === 'side'
  const commerce =
    catalog.status === 'ready' ? catalog.data.commerce : undefined
  const canRenew = !!(
    isAdmin &&
    host?.sku &&
    (host.state === 'active' || host.state === 'expired') &&
    (host.sku === 'custom'
      ? commerce?.custom_renewable === true
      : allPlans.some(
          (plan) => plan.sku === host.sku && plan.renewable === true
        ))
  )
  const commerceSku =
    planSku ?? (commerce?.custom_enabled !== false ? 'custom' : '')
  const channels =
    catalog.status === 'ready' ? catalog.data.payment_methods : []
  const selectedPlan = plans.find((plan) => plan.sku === planSku)
  const hasPurchaseOptions =
    plans.length > 0 ||
    (!!commerce &&
      (commerce.custom_enabled !== false ||
        commerce.access_pass?.enabled === true ||
        canRenew))
  const canOrder = hasPurchaseOptions && channels.length > 0
  const catalogMessage =
    catalog.status === 'loading'
      ? '正在查询套餐…'
      : catalog.status === 'error'
        ? '暂时无法确认可售套餐，请刷新套餐重试。仍可查看历史订单。'
        : !hasPurchaseOptions
          ? (presentation?.empty_plans_text ??
            '暂无可购买的套餐，仍可查看历史订单。')
          : !channels.length
            ? (presentation?.unavailable_text ??
              '当前未开放收款。可以选择和比较套餐，暂不能创建订单。')
            : !commerce && !selectedPlan
              ? '套餐已更新，请重新选择。'
              : ''
  function resolveOrderIntent(
    selection: CommerceSelection,
    paymentMethod: Method,
    price?: number
  ): Intent | null {
    const lockedOrderRenewal =
      selection.sku === 'renewal' && !!selection.renew_order_id
    if (
      (!canOrder && !lockedOrderRenewal) ||
      !channels.includes(paymentMethod) ||
      busy
    )
      return null
    const activation_target =
      isAdmin && !isGemini && selection.sku !== 'renewal' && targetVmId
        ? { vm_id: targetVmId }
        : undefined
    const last = intent.current
    // Keep a retry on the exact original request even if the target has since gone offline.
    const same =
      last &&
      last.sku === selection.sku &&
      last.slots === selection.slots &&
      last.months === selection.months &&
      last.coupon === selection.coupon &&
      last.renew_order_id === selection.renew_order_id &&
      last.include_access_pass === selection.include_access_pass &&
      last.payment_method === paymentMethod &&
      last.expected_amount_minor === price &&
      last.activation_target?.vm_id === activation_target?.vm_id
    if (!same && activation_target && !targetAvailable) {
      setProblem(
        '所选自动激活目标暂不可用。请先核对历史订单，再刷新激活目标或选择仅领取兑换码。'
      )
      return null
    }
    return same
      ? last
      : {
          ...selection,
          payment_method: paymentMethod,
          request_id: randomUUID(),
          ...(price !== undefined ? { expected_amount_minor: price } : {}),
          ...(activation_target ? { activation_target } : {}),
        }
  }

  function createOrder(
    selection: CommerceSelection,
    paymentMethod: Method,
    price?: number
  ) {
    const next = resolveOrderIntent(selection, paymentMethod, price)
    if (!next) return Promise.resolve()
    return start(next)
  }

  function requestPurchaseConfirm(
    selection: CommerceSelection,
    paymentMethod: Method,
    price?: number
  ) {
    const next = resolveOrderIntent(selection, paymentMethod, price)
    if (!next) return
    const unitLabel = isGemini ? '授权名额' : '槽位'
    const matchedPlan = allPlans.find((plan) => plan.sku === selection.sku)
    const accessPassBonus = commerce?.access_pass?.bonus_slots ?? 2
    const accessPassDays = commerce?.access_pass?.bonus_days ?? 30
    const planLabel =
      selection.sku === 'access_pass'
        ? `${commerce?.access_pass?.name ?? 'CRAGGemini 一次性使用权'}（赠送 ${accessPassBonus} ${unitLabel} · ${accessPassDays} 天）`
        : selection.sku === 'custom'
          ? selection.include_access_pass
            ? `一次性使用权（送 ${accessPassBonus} ${unitLabel} · ${accessPassDays} 天）+ 扩展 ${selection.slots ?? '—'} ${unitLabel} · ${selection.months ?? '—'} 个月`
            : `自定义套餐（${selection.slots ?? '—'} ${unitLabel} · ${selection.months ?? '—'} 个月）`
          : selection.sku === 'renewal'
            ? '续费当前套餐'
            : matchedPlan
              ? `${selection.include_access_pass ? '一次性使用权 + ' : ''}${matchedPlan.name ? `${matchedPlan.name} · ` : ''}${termLabel(matchedPlan.term, matchedPlan.sku, matchedPlan.months)} · ${quotaLabel(matchedPlan.slot_limit)} ${unitLabel}`
              : selection.sku
    const resolvedAmount = price ?? matchedPlan?.amount_minor
    const amountLabel =
      resolvedAmount != null ? yuan(resolvedAmount) : '以收银台账单为准'
    const deliveryLabel = isGemini
      ? '充入当前 CRAGGemini 宿主机'
      : device
        ? '直接充入本机宿主机'
        : selection.sku === 'renewal'
          ? '延长当前宿主机订阅'
          : targetVmId
            ? `自动激活到 ${targetVmId}`
            : '下单宿主机直充 / 领取兑换码'
    setPendingPurchase({
      selection,
      paymentMethod,
      price,
      planLabel,
      amountLabel,
      deliveryLabel,
    })
  }

  function continueOrder(order: Order) {
    if (!order.request_id) return
    const original = intent.current
    if (
      order.status === 'reserved' &&
      original?.request_id === order.request_id
    ) {
      start(original)
      return
    }
    const vmId = order.activation?.vm_id
    const fixedLegacy =
      order.expected_amount_minor == null &&
      order.sku !== 'custom' &&
      order.sku !== 'renewal'
    start(
      {
        sku: order.sku,
        payment_method: order.payment_method,
        request_id: order.request_id,
        ...(vmId ? { activation_target: { vm_id: vmId } } : {}),
      },
      order.status === 'reserved' &&
        fixedLegacy &&
        (!automaticOrder(order) || !!vmId)
        ? undefined
        : order.order_id
    )
  }

  function cancelOrder(order: Order) {
    void run(async () => {
      const updated = await request<Order>(
        `${root}/orders/${encodeURIComponent(order.order_id)}/cancel`,
        {
          method: 'POST',
          body: '{}',
        }
      ).finally(() => {
        setCancelTarget(undefined)
        refresh((value) => value + 1)
      })
      if (updated.order_id !== order.order_id || updated.status !== 'cancelled')
        throw new Error('order cancellation mismatch')
      if (intent.current?.request_id === updated.request_id)
        intent.current = null
      setOrders((prior) =>
        prior?.map((item) =>
          item.order_id === updated.order_id ? updated : item
        )
      )
      setNotice('已关闭该订单。')
    }, '未能确认取消，请刷新历史订单。')
  }

  function showSection(id: string) {
    const section = document.getElementById(id)
    section?.focus({ preventScroll: true })
    section?.scrollIntoView({ block: 'start' })
  }

  const deliveryOptions =
    isAdmin && !isGemini ? (
      <details className='rounded-md border px-3 text-sm'>
        <summary className='cursor-pointer py-2 font-medium'>
          自动激活（新订单）
          <span className='ms-2 font-normal text-muted-foreground'>
            {targetVmId || '未启用，仅领取兑换码'}
          </span>
        </summary>
        <div className='flex flex-wrap items-end gap-2 pb-3'>
          <label
            htmlFor='crag-activation-target'
            className='grid min-w-0 flex-1 gap-1'
          >
            交付目标
            <select
              id='crag-activation-target'
              className='min-h-11 min-w-0 rounded-md border bg-background px-2 focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring'
              value={targetVmId}
              disabled={busy}
              onChange={(event) => setTargetVmId(event.target.value)}
            >
              <option value=''>仅领取兑换码（不自动激活）</option>
              {targetVmId &&
              !eligibleTargets.some((target) => target.vm_id === targetVmId) ? (
                <option value={targetVmId} disabled>
                  所选目标暂不可用：{targetVmId}
                </option>
              ) : null}
              {eligibleTargets.map((target) => (
                <option key={target.vm_id} value={target.vm_id}>
                  自动激活到 {target.vm_id}
                </option>
              ))}
            </select>
          </label>
          <Button
            type='button'
            variant='ghost'
            size='sm'
            disabled={targets.isFetching || busy}
            onClick={() => void targets.refetch()}
          >
            刷新激活目标
          </Button>
          <p role='status' className='basis-full text-muted-foreground'>
            {targets.isError
              ? '未能读取目标，可刷新或改为仅领码。'
              : targets.isFetching
                ? '正在查询目标…'
                : !eligibleTargets.length
                  ? '暂无可用目标，可先领码。'
                  : '交付后自动兑换并绑定，不更改 VM 的内核选择。'}
          </p>
        </div>
      </details>
    ) : null

  return (
    <PageHeader
      title={
        presentation?.title ??
        (isGemini ? 'CRAGGemini 订阅' : VIEW_TITLES['crag-subscription'])
      }
      description={
        device
          ? '免登录购买，权益仅应用到此面板所在宿主机。请用同一浏览器查看订单，付款前后不要清除 Cookie。'
          : (presentation?.description ??
            (isGemini
              ? '购买或续费 CRAGGemini 宿主机订阅，付款后自动到账并支持云端历史订单与原价续费。'
              : '查看订阅套餐和本人历史订单。付款、交付与激活状态分别确认。'))
      }
      extra={
        <div className='flex flex-wrap items-center gap-2'>
          <a
            href='https://t.me/vm2api'
            target='_blank'
            rel='noreferrer'
            title='Telegram 群 @vm2api'
            className='inline-flex h-8 items-center gap-1.5 rounded-md border border-[#229ED9]/40 bg-[#229ED9]/10 px-2.5 text-sm font-medium text-[#229ED9] outline-hidden transition-colors hover:bg-[#229ED9]/18 focus-visible:ring-2 focus-visible:ring-ring'
          >
            <IconTelegram aria-hidden className='size-4 shrink-0' />
            TG 群
          </a>
          <Button
            size='sm'
            variant='outline'
            onClick={() => showSection('crag-order-history')}
          >
            查看订单
          </Button>
          {isAdmin && !device ? (
            <Button
              size='sm'
              variant='outline'
              onClick={() => showSection('crag-atomic-orders')}
            >
              原子订单与续费
            </Button>
          ) : null}
          {!isGemini ? (
            <Button size='sm' variant='outline' asChild>
              {device ? (
                <Link to='/login'>登录控制台</Link>
              ) : (
                <Link to='/crag-purchase'>免登录购买到本机</Link>
              )}
            </Button>
          ) : null}
          {extraAction}
        </div>
      }
    >
      {(() => {
        const resolvedSummary =
          typeof summary === 'function' ? summary(allPlans) : summary
        const body = (
          <div className='grid min-w-0 gap-4'>
            {resolvedSummary}
            {hostDeck?.(() => refresh((n) => n + 1))}
            {problem ? (
              <p
                role='alert'
                className='rounded-lg border border-destructive/30 bg-destructive/5 px-3.5 py-2 text-xs text-destructive'
              >
                {problem}
              </p>
            ) : null}
            {notice ? (
              <p
                role='status'
                className='rounded-lg border border-border/70 bg-muted/30 px-3.5 py-2 text-xs text-muted-foreground'
              >
                {notice}
              </p>
            ) : null}
            <ConfirmDialog
              open={!!cancelTarget}
              onOpenChange={(open) => {
                if (!open && !busy) setCancelTarget(undefined)
              }}
              title='取消这笔订单？'
              desc='未支付的订单会在核对商城状态后关闭。已支付的订单不会被取消。此操作不退款，也不会关闭已打开的收银台。'
              confirmText='取消订单'
              cancelBtnText='返回'
              destructive
              isLoading={busy}
              handleConfirm={() => {
                if (cancelTarget) cancelOrder(cancelTarget)
              }}
            />
            <ConfirmDialog
              open={recoverOpen}
              onOpenChange={(open) => {
                if (!open && !busy) {
                  setRecoverOpen(false)
                  setRecoverProblem('')
                }
              }}
              title='用订单号找回订单'
              desc='免登录订单按浏览器保存，换浏览器或清除 Cookie 后就看不到了。输入下单时的订单号即可把它取回到这个浏览器，付款和已到账的权益都不受影响。订单号就是这笔订单的凭据——持有它的人就能把订单取到自己的浏览器，请妥善保存、不要外传。'
              confirmText='找回'
              cancelBtnText='返回'
              disabled={!isOrderId(recoverId.trim())}
              isLoading={busy}
              handleConfirm={() => {
                void submitRecoverOrder()
              }}
            >
              <form
                id='crag-recover-order-form'
                className='grid gap-2'
                onSubmit={(event) => {
                  event.preventDefault()
                  void submitRecoverOrder()
                }}
              >
                <label
                  htmlFor='crag-recover-order-id'
                  className='text-xs font-medium'
                >
                  订单号
                </label>
                <Input
                  id='crag-recover-order-id'
                  value={recoverId}
                  onChange={(event) => {
                    setRecoverId(event.target.value)
                    setRecoverProblem('')
                  }}
                  placeholder='订单号，例如 3f8a1c2e-...'
                  autoComplete='off'
                  spellCheck={false}
                  aria-label='订单号'
                  aria-invalid={!!recoverProblem}
                  aria-describedby={
                    recoverProblem ? 'crag-recover-order-error' : undefined
                  }
                />
                {recoverProblem ? (
                  <p
                    id='crag-recover-order-error'
                    role='alert'
                    className='text-xs text-destructive'
                  >
                    {recoverProblem}
                  </p>
                ) : null}
              </form>
            </ConfirmDialog>
            <ConfirmDialog
              open={!!pendingPurchase}
              onOpenChange={(open) => {
                if (!open && !busy) setPendingPurchase(undefined)
              }}
              title='确认购买订阅'
              confirmText='确认并前往付款'
              cancelBtnText='取消'
              isLoading={busy}
              handleConfirm={() => {
                if (!pendingPurchase || busy) return
                const target = pendingPurchase
                void createOrder(
                  target.selection,
                  target.paymentMethod,
                  target.price
                ).finally(() => {
                  setPendingPurchase(undefined)
                })
              }}
              desc={
                pendingPurchase ? (
                  <div className='space-y-3 text-sm'>
                    <dl className='grid grid-cols-[auto_1fr] gap-x-3 gap-y-1.5 rounded-md border bg-muted/30 p-3 text-xs tabular-nums'>
                      <dt className='text-muted-foreground'>订阅产品</dt>
                      <dd className='font-medium'>
                        {isGemini ? 'CRAGGemini' : 'Claude CRAG'}
                      </dd>
                      <dt className='text-muted-foreground'>购买方案</dt>
                      <dd>{pendingPurchase.planLabel}</dd>
                      {pendingPurchase.selection.coupon ? (
                        <>
                          <dt className='text-muted-foreground'>优惠码</dt>
                          <dd className='font-mono'>
                            {pendingPurchase.selection.coupon}
                          </dd>
                        </>
                      ) : null}
                      <dt className='text-muted-foreground'>交付方式</dt>
                      <dd>{pendingPurchase.deliveryLabel}</dd>
                      <dt className='text-muted-foreground'>支付方式</dt>
                      <dd>{methods[pendingPurchase.paymentMethod]}</dd>
                      <dt className='text-muted-foreground'>应付金额</dt>
                      <dd className='font-semibold'>
                        {pendingPurchase.amountLabel}
                      </dd>
                    </dl>
                    <p className='text-xs text-muted-foreground'>
                      点击确认后将生成支付账单并跳转至收银台。若未跳转或未能确认下单结果，请先查看历史订单或重试原订单，不要重复付款。
                    </p>
                  </div>
                ) : (
                  ''
                )
              }
            />
            <div className='grid min-w-0 gap-4'>
              <section
                aria-label={presentation?.plans_title ?? '订阅套餐'}
                className='min-w-0 space-y-3.5 rounded-xl border bg-card p-3.5 sm:p-4'
              >
                <header className='flex flex-wrap items-center justify-between gap-2 border-b pb-2.5'>
                  <div className='min-w-0'>
                    <h2 className='text-sm font-semibold'>
                      {presentation?.plans_title ?? '购买订阅'}
                    </h2>
                    <p className='mt-0.5 text-xs text-muted-foreground'>
                      选择套餐后点击付款方式，核对确认弹窗即可前往收银台。
                    </p>
                  </div>
                  <Button
                    type='button'
                    size='sm'
                    variant='ghost'
                    className='h-7 text-xs'
                    onClick={() => refreshCatalog.current?.(true)}
                  >
                    <RefreshCw className='size-3.5' aria-hidden='true' />
                    刷新套餐
                  </Button>
                </header>
                <div
                  role='status'
                  className='text-sm text-muted-foreground empty:sr-only'
                >
                  {catalogMessage}
                </div>
                {catalog.status === 'loading' ? (
                  <div
                    role='status'
                    aria-busy='true'
                    aria-label='正在加载订阅套餐'
                    className='grid gap-3 sm:grid-cols-2 lg:grid-cols-3'
                  >
                    <Skeleton aria-hidden='true' className='h-24 w-full' />
                    <Skeleton aria-hidden='true' className='h-24 w-full' />
                    <Skeleton aria-hidden='true' className='h-24 w-full' />
                  </div>
                ) : null}
                {plans.length > 0 && !commerce ? (
                  <CragPlanPicker
                    plans={plans.map((plan) => ({
                      sku: plan.sku,
                      term: termLabel(plan.term, plan.sku, plan.months),
                      name: plan.name,
                      description: plan.description,
                      remaining: plan.remaining,
                      renewable: plan.renewable,
                      product: plan.product,
                      stackable: plan.stackable,
                      monthly: monthlyPrice(
                        plan.amount_minor,
                        planMonths(plan.term, plan.months)
                      ),
                      ...formatPlanDetails(plan.amount_minor, plan.slot_limit),
                    }))}
                    selectedSku={selectedPlan?.sku}
                    onSelect={setPlanSku}
                    disabled={busy}
                    layout={layout}
                  />
                ) : null}
                {!commerce ? deliveryOptions : null}
                {canOrder && !commerce ? (
                  <CragPaymentButtons
                    channels={channels}
                    disabled={
                      busy || !selectedPlan || selectedPlan.remaining === 0
                    }
                    onPay={(channel) => {
                      if (!selectedPlan || selectedPlan.remaining === 0) return
                      requestPurchaseConfirm({ sku: selectedPlan.sku }, channel)
                    }}
                  />
                ) : null}
                {commerce && hasPurchaseOptions ? (
                  <CragCommerce
                    rules={commerce}
                    plans={plans}
                    sku={commerceSku}
                    onSelect={setPlanSku}
                    allowRenewal={canRenew}
                    enabled={canOrder}
                    busy={busy}
                    initialQuoteKey={revision + catalogRevision}
                    catalogKey={
                      catalog.status === 'ready'
                        ? JSON.stringify(catalog.data)
                        : undefined
                    }
                    customTitle={presentation?.custom_title}
                    device={device}
                    quoteEndpoint={`${root}/quote`}
                    accessPassEndpoint={
                      !device && isGemini ? `${root}/access-pass` : undefined
                    }
                    paymentMethods={channels}
                    deliveryOptions={deliveryOptions}
                    layout={layout}
                    onOrder={(selection, price, channel) =>
                      requestPurchaseConfirm(selection, channel, price)
                    }
                  />
                ) : null}
                {plans.length > 0 && !canOrder && !commerce ? (
                  <Button type='button' disabled>
                    暂不可下单
                  </Button>
                ) : null}
              </section>
              <div
                className={`grid min-w-0 items-start gap-4 ${ordersSide ? ordersSideClass : ''}`}
              >
                <section
                  aria-label={presentation?.orders_title ?? '历史订单'}
                  id='crag-order-history'
                  tabIndex={-1}
                  className='min-w-0 scroll-mt-20 space-y-3 rounded-xl border bg-card p-3.5 focus-visible:outline-2 focus-visible:outline-offset-4 focus-visible:outline-ring sm:p-4'
                >
                  <div className='flex flex-wrap items-center justify-between gap-2'>
                    <h2 className='text-sm font-semibold'>
                      {presentation?.orders_title ?? '历史订单'}
                    </h2>
                    <div className='flex flex-wrap items-center gap-1'>
                      {isAdmin && !device ? (
                        <Button
                          size='sm'
                          variant='ghost'
                          className='h-7 text-xs'
                          onClick={() => showSection('crag-atomic-orders')}
                        >
                          查看 30 天原子订单与续费
                        </Button>
                      ) : null}
                      {device ? (
                        <Button
                          size='sm'
                          variant='ghost'
                          className='h-7 text-xs'
                          disabled={busy}
                          onClick={() => {
                            setRecoverId('')
                            setRecoverProblem('')
                            setRecoverOpen(true)
                          }}
                        >
                          找回订单
                        </Button>
                      ) : null}
                      <Button
                        size='sm'
                        variant='ghost'
                        className='h-7 text-xs'
                        disabled={loading || busy}
                        onClick={() => refresh((n) => n + 1)}
                      >
                        <RefreshCw
                          className={`size-3.5 ${loading ? 'animate-spin' : ''}`}
                          aria-hidden='true'
                        />
                        刷新订单
                      </Button>
                    </div>
                  </div>
                  {loading && !orders && !ordersFailed ? (
                    <div
                      role='status'
                      aria-busy='true'
                      aria-label='正在读取历史订单'
                      className='space-y-2'
                    >
                      <Skeleton aria-hidden='true' className='h-14 w-full' />
                      <Skeleton aria-hidden='true' className='h-14 w-full' />
                    </div>
                  ) : null}
                  {ordersFailed ? (
                    <p role='alert' className='text-sm text-destructive'>
                      {ordersProblem || '暂时无法读取历史订单，请刷新重试。'}
                    </p>
                  ) : null}
                  {staleOrders.length ? (
                    <p className='text-sm text-muted-foreground'>
                      部分订单暂未同步，显示上次确认的状态。付款后请先刷新，不要重复支付。
                    </p>
                  ) : null}
                  {activeOrders?.length === 0 ? (
                    <p className='text-sm text-muted-foreground'>
                      {closedOrders?.length
                        ? '没有进行中的订单。已关闭的订单在下方。'
                        : device
                          ? '这个浏览器没有订单记录。免登录订单按浏览器保存，换浏览器或清过 Cookie 后这里就是空的——用下单时的订单号点「找回订单」即可取回，已付款的订单不会丢。'
                          : (presentation?.empty_orders_text ??
                            '还没有订阅订单。下单后可以在这里查看支付和激活状态。')}
                    </p>
                  ) : null}
                  {activeOrders?.length ? (
                    <ul className='divide-y rounded-md border'>
                      {activeOrders.map((order) => (
                        <li
                          key={order.order_id}
                          className='space-y-3 px-4 py-4 text-sm'
                        >
                          <div className='flex flex-wrap items-center justify-between gap-2'>
                            <div className='min-w-0'>
                              <div className='flex flex-wrap items-center gap-2'>
                                <p className='font-semibold'>
                                  {termLabel(
                                    order.term,
                                    order.sku,
                                    order.months
                                  )}{' '}
                                  · {planTerms(order)}
                                </p>
                                <StatusMark
                                  tone={orderTones[order.status]}
                                  variant='pill'
                                />
                              </div>
                              <p className='mt-1 text-xs text-muted-foreground'>
                                {methods[order.payment_method]} · 下单{' '}
                                <SubscriptionTime seconds={order.created_at} />
                              </p>
                              <p className='mt-1 text-xs break-all text-muted-foreground'>
                                订单号 {order.order_id}
                              </p>
                            </div>
                            {order.cancelable ? (
                              <Button
                                variant='destructive-outline'
                                size='sm'
                                disabled={busy || loading}
                                onClick={() => setCancelTarget(order)}
                              >
                                取消订单
                              </Button>
                            ) : null}
                            {order.status === 'fulfilled' &&
                            order.sku !== 'renewal' &&
                            !automaticOrder(order) ? (
                              <Button
                                variant='outline'
                                size='sm'
                                disabled={busy}
                                onClick={() =>
                                  void run(async () => {
                                    setClaim(undefined)
                                    // `request`, not `api`: on the device page there is no
                                    // panel session, so `api` would reject this locally with
                                    // a 401 before it was ever sent.
                                    const code = await request<{
                                      order_id: string
                                      redemption_code: string
                                    }>(
                                      `${root}/orders/${encodeURIComponent(order.order_id)}/claim`,
                                      { method: 'POST', body: '{}' }
                                    )
                                    if (code.order_id !== order.order_id)
                                      throw new Error('order mismatch')
                                    setClaim(code)
                                  }, '暂时无法领取，请刷新订单后重试。')
                                }
                              >
                                {device ? '导出迁移凭据' : '领取兑换码'}
                              </Button>
                            ) : null}
                            {device &&
                            order.activation?.state === 'ready_to_apply' ? (
                              <Button
                                size='sm'
                                disabled={busy || loading}
                                onClick={() => void applyDeviceOrder(order)}
                              >
                                {applications[order.order_id]?.state ===
                                'applying'
                                  ? '正在应用…'
                                  : applications[order.order_id]?.state ===
                                      'checking'
                                    ? '正在核对…'
                                    : '应用到本机'}
                              </Button>
                            ) : null}
                            {order.status === 'pending' ||
                            order.status === 'reserved' ? (
                              <Button
                                variant='outline'
                                size='sm'
                                disabled={
                                  busy ||
                                  loading ||
                                  !order.request_id ||
                                  staleOrders.includes(order.order_id)
                                }
                                onClick={() => continueOrder(order)}
                              >
                                继续支付
                              </Button>
                            ) : null}
                          </div>
                          {device &&
                          applications[order.order_id] &&
                          (order.activation?.state !== 'active' ||
                            applications[order.order_id].state ===
                              'success') ? (
                            <div
                              className='space-y-2'
                              aria-label='本订单应用结果'
                            >
                              <p
                                role={
                                  applications[order.order_id].state === 'error'
                                    ? 'alert'
                                    : 'status'
                                }
                                className={
                                  applications[order.order_id].state === 'error'
                                    ? 'break-words text-destructive'
                                    : 'break-words text-muted-foreground'
                                }
                              >
                                {applications[order.order_id].text}
                              </p>
                              {['error', 'unconfirmed'].includes(
                                applications[order.order_id].state
                              ) ? (
                                <div className='flex flex-wrap gap-2'>
                                  <Button
                                    size='sm'
                                    variant='outline'
                                    disabled={busy || loading}
                                    onClick={() =>
                                      void applyDeviceOrder(order, true)
                                    }
                                  >
                                    核对原订单
                                  </Button>
                                  <Button size='sm' variant='outline' asChild>
                                    <Link to='/crag-subscription'>
                                      管理员核对本机订阅
                                    </Link>
                                  </Button>
                                </div>
                              ) : null}
                            </div>
                          ) : null}
                          {order.status !== 'cancelled' ? (
                            <OrderProgress
                              status={order.status}
                              automatic={device || automaticOrder(order)}
                            />
                          ) : null}
                          {order.activation ? (
                            <div
                              className='space-y-1'
                              aria-label='订单激活状态'
                            >
                              <div className='flex flex-wrap items-center gap-2'>
                                <span>{device ? '到账状态' : '激活状态'}</span>
                                <StatusMark
                                  tone={
                                    order.activation.state === 'active' &&
                                    (device || !order.activation.vm_id)
                                      ? {
                                          key: 'active',
                                          cls: 'ok',
                                          text: '额度已到账',
                                        }
                                      : device &&
                                          order.activation.state ===
                                            'awaiting_fulfillment'
                                        ? {
                                            key: 'awaiting_fulfillment',
                                            cls: 'caution',
                                            text: '等待交付',
                                          }
                                        : activationTones[
                                            order.activation.state
                                          ]
                                  }
                                  variant='pill'
                                />
                                {order.activation.vm_id ? (
                                  <span>
                                    目标槽位：{order.activation.vm_id}
                                  </span>
                                ) : null}
                              </div>
                              {device &&
                              order.activation.state === 'ready_to_apply' ? (
                                <p className='text-muted-foreground'>
                                  本机指运行此面板的服务器。应用后额度充入此服务器，再由管理员选择槽位并启用
                                  CRAG。
                                </p>
                              ) : order.activation.state ===
                                'needs_attention' ? (
                                (() => {
                                  const validErrorCode =
                                    typeof order.activation.error_code ===
                                      'string' &&
                                    /^[a-z][a-z0-9_]{1,63}$/.test(
                                      order.activation.error_code
                                    )
                                      ? order.activation.error_code
                                      : undefined
                                  const validRecovery =
                                    validErrorCode &&
                                    (order.activation.recovery ===
                                      'not_activated' ||
                                      order.activation.recovery ===
                                        'host_id_collision' ||
                                      order.activation.recovery === 'failed')
                                      ? order.activation.recovery
                                      : undefined
                                  const validRequestId =
                                    typeof order.activation
                                      .authority_request_id === 'string' &&
                                    isOrderId(
                                      order.activation.authority_request_id
                                    )
                                      ? order.activation.authority_request_id
                                      : undefined
                                  return (
                                    <div className='space-y-2'>
                                      <p
                                        role={
                                          validErrorCode ? 'alert' : undefined
                                        }
                                        className={
                                          validErrorCode
                                            ? 'break-words text-destructive'
                                            : 'text-muted-foreground'
                                        }
                                      >
                                        {describeCragOrderActivationFailure({
                                          errorCode: validErrorCode,
                                          recovery: validRecovery,
                                          isAdmin,
                                        })}
                                      </p>
                                      {validErrorCode || validRequestId ? (
                                        <p className='flex flex-wrap gap-x-3 gap-y-1 font-mono text-xs text-muted-foreground'>
                                          {validErrorCode ? (
                                            <span>
                                              错误码：{validErrorCode}
                                              {validRecovery
                                                ? ` (${validRecovery})`
                                                : ''}
                                            </span>
                                          ) : null}
                                          {validRequestId ? (
                                            <span>
                                              请求 ID：{validRequestId}
                                            </span>
                                          ) : null}
                                        </p>
                                      ) : null}
                                      {isAdmin ? (
                                        <Button
                                          type='button'
                                          variant='outline'
                                          size='sm'
                                          disabled={busy || loading}
                                          onClick={() =>
                                            void run(async () => {
                                              const updated = await api<Order>(
                                                `${root}/orders/${encodeURIComponent(order.order_id)}/retry-activation`,
                                                { method: 'POST', body: '{}' }
                                              )
                                              if (
                                                updated.order_id !==
                                                order.order_id
                                              )
                                                throw new Error(
                                                  'order mismatch'
                                                )
                                              setOrders((prior) =>
                                                prior?.map((item) =>
                                                  item.order_id ===
                                                  updated.order_id
                                                    ? updated
                                                    : item
                                                )
                                              )
                                              refresh((n) => n + 1)
                                              setNotice(
                                                '已刷新原订单的激活状态，请在历史订单查看。'
                                              )
                                            }, '无法重试自动激活，请刷新历史订单后重试。')
                                          }
                                        >
                                          重试自动激活
                                        </Button>
                                      ) : null}
                                    </div>
                                  )
                                })()
                              ) : order.activation.state === 'active' ? (
                                <div className='space-y-2'>
                                  <p className='text-muted-foreground'>
                                    {device
                                      ? '订阅额度已加入本机。请由管理员在内核页选择槽位并启用 CRAG。'
                                      : '这里只记录原订单的激活结果。当前使用权限以本机权益和目标槽位的授权状态为准。'}
                                  </p>
                                  {device ? (
                                    <Button size='sm' variant='outline' asChild>
                                      <Link to='/wrap'>前往内核页启用槽位</Link>
                                    </Button>
                                  ) : null}
                                </div>
                              ) : !device && automaticOrder(order) ? (
                                <p className='text-muted-foreground'>
                                  由服务端在交付后处理，无需保持页面打开。支付成功不等于激活完成。
                                </p>
                              ) : null}
                            </div>
                          ) : null}
                          {claim?.order_id === order.order_id &&
                          !automaticOrder(order) ? (
                            <div className='space-y-2'>
                              <p className='text-muted-foreground'>
                                {device
                                  ? '请勿公开分享。保存这串凭据即可在新机器上迁移本订单的额度，剩余时长照旧带走。'
                                  : '请勿公开分享，下方是本订单的完整兑换码。'}
                              </p>
                              <code className='block rounded bg-muted px-2 py-1 break-all'>
                                {claim.redemption_code}
                              </code>
                              <div className='flex flex-wrap items-center gap-2'>
                                <Button
                                  variant='outline'
                                  size='sm'
                                  onClick={() => {
                                    void (async () => {
                                      try {
                                        await navigator.clipboard.writeText(
                                          claim.redemption_code
                                        )
                                        setCopiedVoucher({
                                          orderId: order.order_id,
                                          ok: true,
                                        })
                                        setNotice('已复制订阅使用券。')
                                      } catch {
                                        setCopiedVoucher({
                                          orderId: order.order_id,
                                          ok: false,
                                        })
                                      }
                                    })()
                                  }}
                                >
                                  {copiedVoucher?.orderId === order.order_id &&
                                  copiedVoucher.ok ? (
                                    <Check
                                      className='size-3.5 text-emerald-600'
                                      aria-hidden='true'
                                    />
                                  ) : (
                                    <Copy
                                      className='size-3.5'
                                      aria-hidden='true'
                                    />
                                  )}
                                  复制订阅使用券
                                </Button>
                                {copiedVoucher?.orderId === order.order_id ? (
                                  <span
                                    role={copiedVoucher.ok ? 'status' : 'alert'}
                                    className={
                                      copiedVoucher.ok
                                        ? 'text-xs text-emerald-700 dark:text-emerald-300'
                                        : 'text-xs text-destructive'
                                    }
                                  >
                                    {copiedVoucher.ok
                                      ? '已复制'
                                      : '无法访问剪贴板，请手动选中上方兑换码复制。'}
                                  </span>
                                ) : null}
                              </div>
                            </div>
                          ) : null}
                          {order.status === 'paid' ? (
                            <p className='text-sm text-muted-foreground'>
                              {device
                                ? '请勿重复支付。交付后可将额度应用到本机。'
                                : automaticOrder(order)
                                  ? '请勿重复支付。交付后由服务端向所选目标自动激活。'
                                  : '请勿重复支付。发码完成后可在原订单领码。'}
                            </p>
                          ) : null}
                          {order.status === 'fulfilled' &&
                          !device &&
                          !automaticOrder(order) ? (
                            <div className='space-y-2 border-t pt-3 text-sm'>
                              {order.sku === 'renewal' ? (
                                isAdmin ? (
                                  <div className='space-y-2'>
                                    <p>
                                      此续费仅适用于下单时的宿主机。应用后新增独立计时的额度，原有槽位绑定不变。
                                    </p>
                                    <Button
                                      size='sm'
                                      disabled={
                                        busy ||
                                        applied.includes(order.order_id) ||
                                        !onApplyRenewal
                                      }
                                      onClick={() =>
                                        void run(async () => {
                                          if (!onApplyRenewal) return
                                          await onApplyRenewal(order.order_id)
                                          setApplied((prior) => [
                                            ...prior,
                                            order.order_id,
                                          ])
                                          setNotice('续费已应用到本机。')
                                        }, '暂未确认续费，请刷新本机订阅后重试同一笔订单。')
                                      }
                                    >
                                      {applied.includes(order.order_id)
                                        ? '已应用续费'
                                        : '应用续费到本机'}
                                    </Button>
                                  </div>
                                ) : (
                                  <p>请由下单宿主机的管理员应用续费。</p>
                                )
                              ) : (
                                <>
                                  <p className='font-medium'>
                                    怎样使用订阅使用券
                                  </p>
                                  <ol className='list-decimal space-y-1 ps-5 text-muted-foreground'>
                                    <li>
                                      点击「领取兑换码」，复制以{' '}
                                      <code>CRAGR1.</code>{' '}
                                      开头的整串码。再次领取返回同一码。
                                    </li>
                                    <li>
                                      {isAdmin
                                        ? '在本页「订阅使用券」输入框兑换到本机。兑换只增加宿主机额度，不绑定、不启动 VM。'
                                        : '请将券私下交给目标宿主机的管理员，在该机面板的订阅页用「订阅使用券」兑换。'}
                                    </li>
                                    <li>
                                      兑换后到内核页，为目标 VM 管理 CRAG
                                      授权并切换内核。
                                    </li>
                                  </ol>
                                  <p className='text-xs text-muted-foreground'>
                                    每码仅能在一台宿主机兑换，不可转移。它不是调用
                                    API 的 Key，也不是旧授权注册码。
                                  </p>
                                  {isAdmin ? (
                                    <Button
                                      size='sm'
                                      variant='link'
                                      className='h-auto p-0'
                                      asChild
                                    >
                                      <Link to='/wrap'>打开内核页</Link>
                                    </Button>
                                  ) : null}
                                </>
                              )}
                            </div>
                          ) : null}
                        </li>
                      ))}
                    </ul>
                  ) : null}
                  {closedOrders?.length ? (
                    <details className='rounded-md border px-3 text-sm'>
                      <summary className='cursor-pointer py-2 text-muted-foreground'>
                        显示 {closedOrders.length} 笔已关闭订单
                      </summary>
                      <ul className='divide-y border-t text-muted-foreground'>
                        {closedOrders.map((order) => (
                          <li
                            key={order.order_id}
                            className='flex flex-wrap items-center gap-x-2 gap-y-1 py-2 text-xs'
                          >
                            <span className='font-medium'>
                              {termLabel(order.term, order.sku, order.months)}
                            </span>
                            <span>· {methods[order.payment_method]}</span>
                            <span>
                              · 下单{' '}
                              <SubscriptionTime seconds={order.created_at} />
                            </span>
                            <StatusMark
                              tone={orderTones[order.status]}
                              variant='pill'
                            />
                            <span className='w-full truncate'>
                              订单号 {order.order_id}
                            </span>
                          </li>
                        ))}
                      </ul>
                    </details>
                  ) : null}
                  {offset > 0 || typeof nextOffset === 'number' ? (
                    <div className='flex justify-end gap-2'>
                      <Button
                        size='sm'
                        variant='outline'
                        disabled={loading || busy || offset === 0}
                        onClick={() => setOffset(0)}
                      >
                        回到最新订单
                      </Button>
                      <Button
                        size='sm'
                        variant='outline'
                        disabled={
                          loading || busy || typeof nextOffset !== 'number'
                        }
                        onClick={() => {
                          if (typeof nextOffset === 'number')
                            setOffset(nextOffset)
                        }}
                      >
                        查看更早订单
                      </Button>
                    </div>
                  ) : null}
                </section>
                {overview?.(() => refresh((n) => n + 1), {
                  channels,
                  busy,
                  onRenewOrder: (orderId, amountMinor, method) =>
                    createOrder(
                      { sku: 'renewal', renew_order_id: orderId },
                      method,
                      amountMinor
                    ),
                })}
              </div>
            </div>
          </div>
        )
        return !device && renderProductTabs ? renderProductTabs(body) : body
      })()}
    </PageHeader>
  )
}
