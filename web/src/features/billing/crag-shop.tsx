import { useEffect, useRef, useState, type ReactNode } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { RefreshCw, RotateCcw } from 'lucide-react'
import { api, cragDeviceApi, isApiError } from '@/lib/api'
import { randomUUID } from '@/lib/random-uuid'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Skeleton } from '@/components/ui/skeleton'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { Main } from '@/components/layout/main'
import type { CragHostStatus } from '@/features/vm/queries'
import {
  BuyPanel,
  buildBill,
  defaultSku,
  passFallbackName,
  planName,
} from './crag-buy-panel'
import {
  defaultCopy,
  paymentLabels as methods,
  productNames,
  termLabel,
  yuan,
  type CommerceRules,
  type CopyKey,
  type CragPlan,
  type PaymentMethod as Method,
  type Presentation,
} from './crag-catalog'
import {
  CragCommerce,
  quoteProblem,
  type CommerceSelection,
} from './crag-commerce'
import { normalizeLayout } from './crag-layout'
import {
  OrderItem,
  OrderLive,
  SubscriptionTime,
  type OrderActions,
} from './crag-order-item'
import {
  automaticOrder,
  countOrders,
  isOrderId,
  progressOrder,
  watchedOrder,
  type ApplicationFeedback,
  type ShopOrder as Order,
} from './crag-order-model'
import {
  cragShopSlotsQueryOptions,
  type CragShopSlots,
} from './crag-shop-slots'
import {
  StoreFolds,
  StoreFrame,
  StoreOrders,
  StoreSideOrders,
  ordersSummary,
  type FoldId,
  type OpenFolds,
  type SlotsSummary,
} from './crag-store-view'

export { formatPlanDetails, termLabel } from './crag-catalog'
export type { CragPlan, Presentation } from './crag-catalog'

export const shopRoot = '/api/panel/crag-shop'
export const geminiShopRoot = '/api/panel/gemini/crag-shop'
export const hostRoot = '/api/panel/crag-subscription'
export const geminiHostRoot = '/api/panel/gemini/crag-subscription'
export type ShopProduct = 'crag-v2' | 'craggemini'
const catalogIntervalMs = 60_000
const catalogTimeoutMs = 15_000
const catalogFocusMinGapMs = 10_000
const orderPollMs = 5_000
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
  return defaultSku(
    visiblePlans,
    !!data.commerce && data.commerce.custom_enabled !== false,
    normalizeLayout(data.presentation?.layout).featuredSku
  )
}
type Checkout = Order & { url?: string; data?: Record<string, string> }
type OrderPage = { orders: Order[]; next_offset: number | null }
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

export function quotaLabel(value: number | 'unlimited' | null | undefined) {
  return value === 'unlimited' ? '不限' : (value ?? '待核对')
}

export function CragDevicePurchasePage() {
  return <ShopOrders device owner='' isAdmin={false} />
}

export type ShopContext = {
  channels: readonly Method[]
  busy: boolean
  orders: readonly Order[] | undefined
  onUpdated: () => void
  onRenewOrder: (orderId: string, amountMinor: number, method: Method) => void
  /** 滚回选购区，补买槽位时用。 */
  onBuyMore: () => void
  tool: ShopTool | undefined
  /** 选中一个高级工具；折叠着时一并展开。 */
  onTool: (tool: ShopTool) => void
}

export type ShopTool =
  | 'renew'
  | 'voucher'
  | 'claim'
  | 'migrate'
  | 'device'
  | 'unbind'
  | 'status'
  | 'reclaim'
  | 'identity'

export type ShopSlots = {
  summary: SlotsSummary
  /** 运行中的 cli-node 槽数量，用户勾选确认后才会切换。 */
  switchable?: number
  body: (ctx: ShopContext, focusSwitch: boolean) => ReactNode
}

export function ShopOrders({
  device = false,
  product = 'crag-v2',
  shopApiRoot,
  onProduct,
  onFulfilledActive,
  onApplyRenewal,
  alerts,
  slots: slotsFor,
  tools,
  isAdmin,
  host,
  owner,
}: {
  device?: boolean
  product?: ShopProduct
  shopApiRoot?: string
  onProduct?: (product: ShopProduct) => void
  onFulfilledActive?: () => void
  onApplyRenewal?: (orderId: string) => Promise<void>
  /** 只有异常时才出现，正常时返回 null。 */
  alerts?: (ctx: ShopContext) => ReactNode
  /** 折叠区收起时不读运行中的槽，参数为 undefined，摘要只用宿主数据。 */
  slots?: (running?: CragShopSlots) => ShopSlots
  tools?: (ctx: ShopContext) => ReactNode
  isAdmin: boolean
  host?: CragHostStatus
  owner: string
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
  const [cancelProblem, setCancelProblem] = useState('')
  const [folds, setFolds] = useState<OpenFolds>({})
  const [payMethod, setPayMethod] = useState<Method>()
  const [dismissedOrder, setDismissedOrder] = useState<string>()
  const [focusSwitch, setFocusSwitch] = useState(false)
  const [tool, setTool] = useState<ShopTool>()
  const prevProduct = useRef(product)
  if (prevProduct.current !== product) {
    prevProduct.current = product
    intent.current = null
    setApplied([])
    setCatalog(
      cachedCatalog
        ? { status: 'ready', data: cachedCatalog }
        : { status: 'loading' }
    )
    setCatalogRevision(0)
    setOrders(undefined)
    setOffset(0)
    setNextOffset(null)
    setStaleOrders([])
    setOrdersFailed(false)
    setLoading(true)
    setPlanSku(cachedCatalog ? defaultPlanSku(cachedCatalog) : undefined)
    setProblem('')
    setNotice('')
    setOrdersProblem('')
  }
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
  const slotsOpen = folds.slots === true
  const runningSlots = useQuery({
    ...cragShopSlotsQueryOptions(),
    enabled: isAdmin && !isGemini && slotsOpen,
  })
  // 收起后不再轮询，缓存里的旧数字也不用。
  const slots = slotsFor?.(
    isAdmin && !isGemini && slotsOpen && !runningSlots.isError
      ? runningSlots.data
      : undefined
  )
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

  const watchedId = watchedOrder(orders)
  useEffect(() => {
    if (!watchedId) return
    const controller = new AbortController()
    // 只更新这一单，不走整页刷新，免得按钮每隔几秒闪一次禁用。
    const interval = window.setInterval(() => {
      if (document.visibilityState === 'hidden') return
      void request<Order>(`${root}/orders/${encodeURIComponent(watchedId)}`, {
        signal: controller.signal,
      }).then(
        (updated) => {
          if (controller.signal.aborted || updated.order_id !== watchedId)
            return
          setOrders((prior) =>
            prior?.map((item) =>
              item.order_id === updated.order_id ? updated : item
            )
          )
          if (updated.activation?.state === 'active') onFulfilledActive?.()
        },
        () => {
          // 下一轮会再读；列表里仍是上次确认的状态。
        }
      )
    }, orderPollMs)
    return () => {
      window.clearInterval(interval)
      controller.abort()
    }
    // onFulfilledActive 每次渲染都是新函数，放进依赖会让计时器一直重来。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [request, root, watchedId])

  function resolveActionProblem(error: unknown, fallback: string) {
    if (!isApiError(error)) return fallback
    const code = error.code
    const mapped =
      code === 'shop_order_paid'
        ? '此订单已完成支付，不能取消。请刷新查看交付状态。'
        : code === 'shop_order_cannot_cancel'
          ? '订单状态已变化，无法取消。请刷新订单核对状态。'
          : code === 'shop_device_package_unready'
            ? '本机缺少可用的 CRAG 发行包。请让管理员从内核页拉取后，重试应用原订单。'
            : undefined
    if (mapped) return mapped
    if (
      /^shop_(device_(unavailable|checkout_required)|host_identity_changed|private_storage_unavailable|order_recover_conflict)$/.test(
        code
      )
    )
      return quoteProblem(error)
    if (error.status === 401) return '登录已过期，请重新登录后查看历史订单。'
    if (code === 'shop_claim_not_ready')
      return '这笔订单还没有确认付款，请稍后刷新再试。'
    if (code === 'shop_activation_not_pinned')
      return '这是一笔兑换码订单，不需要重试。请领取兑换码后兑换到本机。'
    if (code === 'shop_direct_credit_no_voucher')
      return '这笔订单直接充入本机，没有单独的兑换码。'
    if (code === 'shop_activation_target_unavailable')
      return '所选槽位暂不可用。请先核对历史订单，再刷新目标或改为不指定槽位。'
    if (code === 'shop_activation_disabled')
      return '当前实例已暂停自动激活（VM2API_CRAG_SHOP_AUTO_ACTIVATION=0）。请先恢复自动激活配置后再重试原订单。'
    return /access_pass|coupon|stock|sold_out|inventory|renew|price|amount|cap/.test(
      code ?? ''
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
        text: '额度已加入这台服务器。请由管理员在面板里查看槽位并启用 CRAG。',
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
                : '订单已交付，额度由后台自动充入本机。'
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
  const closed =
    catalog.status === 'ready' && hasPurchaseOptions && !channels.length
  const method =
    payMethod && channels.includes(payMethod) ? payMethod : channels[0]

  function resolveOrderIntent(
    selection: CommerceSelection,
    paymentMethod: Method,
    price?: number
  ): (Omit<Intent, 'request_id'> & { request_id?: string }) | null {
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
        '指定的槽位暂不可用。请先核对历史订单，再刷新目标或改为不指定槽位。'
      )
      return null
    }
    return same
      ? last
      : {
          ...selection,
          payment_method: paymentMethod,
          ...(price !== undefined ? { expected_amount_minor: price } : {}),
          ...(activation_target ? { activation_target } : {}),
        }
  }

  function createOrder(
    selection: CommerceSelection,
    paymentMethod: Method,
    price?: number
  ) {
    const draft = resolveOrderIntent(selection, paymentMethod, price)
    if (!draft) return Promise.resolve()
    const next: Intent = draft.request_id
      ? (draft as Intent)
      : { ...draft, request_id: randomUUID() }
    return start(next)
  }

  function requestPurchaseConfirm(
    selection: CommerceSelection,
    paymentMethod: Method,
    price?: number
  ) {
    const next = resolveOrderIntent(selection, paymentMethod, price)
    if (!next) return
    const matchedPlan = allPlans.find((plan) => plan.sku === selection.sku)
    const pass = commerce?.access_pass
    const passGift = `送 ${pass?.bonus_slots ?? 0} 个槽位 ${pass?.bonus_days ?? 0} 天`
    const passName = pass?.name || passFallbackName
    const planLabel =
      selection.sku === 'access_pass'
        ? `${passName}（${passGift}）`
        : `${selection.include_access_pass ? `${passName}（${passGift}）+ ` : ''}${
            selection.sku === 'custom'
              ? `自定义 ${selection.slots ?? '—'} 个槽位 · ${selection.months ?? '—'} 个月`
              : selection.sku === 'renewal'
                ? '续费当前套餐'
                : matchedPlan
                  ? `${planName(matchedPlan)} · ${termLabel(matchedPlan.term, matchedPlan.sku, matchedPlan.months)} · ${quotaLabel(matchedPlan.slot_limit)} 个槽位`
                  : selection.sku
          }`
    const resolvedAmount = price ?? matchedPlan?.amount_minor
    const amountLabel =
      resolvedAmount != null ? yuan(resolvedAmount) : '以收银台账单为准'
    const deliveryLabel = device
      ? '付款后应用到本机'
      : selection.sku === 'renewal'
        ? '延长本机订阅'
        : targetVmId && !isGemini
          ? `激活到 ${targetVmId}`
          : '直接充入本机，自动激活并匹配'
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

  async function cancelOrder(order: Order) {
    if (operating.current) return
    operating.current = true
    setBusy(true)
    setCancelProblem('')
    setProblem('')
    setNotice('')
    try {
      const updated = await request<Order>(
        `${root}/orders/${encodeURIComponent(order.order_id)}/cancel`,
        {
          method: 'POST',
          body: '{}',
        }
      )
      if (updated.order_id !== order.order_id || updated.status !== 'cancelled')
        throw new Error('order cancellation mismatch')
      if (intent.current?.request_id === updated.request_id)
        intent.current = null
      setOrders((prior) =>
        prior?.map((item) =>
          item.order_id === updated.order_id ? updated : item
        )
      )
      setCancelTarget(undefined)
      setCancelProblem('')
      refresh((value) => value + 1)
      setNotice('已关闭该订单。')
    } catch (error) {
      setCancelProblem(
        resolveActionProblem(error, '未能确认取消，请刷新历史订单。')
      )
      refresh((value) => value + 1)
    } finally {
      operating.current = false
      setBusy(false)
    }
  }

  async function retryOrder(order: Order) {
    await run(async () => {
      const updated = await request<Order>(
        `${root}/orders/${encodeURIComponent(order.order_id)}/retry-activation`,
        { method: 'POST', body: '{}' }
      )
      if (updated.order_id !== order.order_id) throw new Error('order mismatch')
      setOrders((prior) =>
        prior?.map((item) =>
          item.order_id === updated.order_id ? updated : item
        )
      )
      // 接口返回 200 不代表成功，以返回的 activation 为准。
      const state = updated.activation?.state
      if (state === 'active') {
        onFulfilledActive?.()
        setNotice('额度已到账，后台会自动匹配在用的槽位。')
      } else if (state === 'needs_attention' || updated.activation?.error_code)
        setProblem('这次仍没有成功，原因见这笔订单。付款和订单都已保留。')
      else setNotice('已重新安排，后台会继续处理，不用停留在此页。')
      refresh((n) => n + 1)
    }, '没有收到重试结果，请刷新订单后再试，不要重复购买。')
  }

  async function claimOrder(order: Order) {
    await run(async () => {
      setClaim(undefined)
      setCopiedVoucher(null)
      // `request`, not `api`: on the device page there is no panel session, so `api`
      // would reject this locally with a 401 before it was ever sent.
      const code = await request<{ order_id: string; redemption_code: string }>(
        `${root}/orders/${encodeURIComponent(order.order_id)}/claim`,
        { method: 'POST', body: '{}' }
      )
      if (code.order_id !== order.order_id) throw new Error('order mismatch')
      setClaim(code)
    }, '暂时无法领取，请刷新订单后重试。')
  }

  async function copyClaim(order: Order) {
    let ok = true
    try {
      await navigator.clipboard.writeText(claim?.redemption_code ?? '')
    } catch {
      ok = false
    }
    setCopiedVoucher({ orderId: order.order_id, ok })
  }

  async function applyRenewalOrder(order: Order) {
    await run(async () => {
      if (!onApplyRenewal) return
      await onApplyRenewal(order.order_id)
      setApplied((prior) => [...prior, order.order_id])
      setNotice('续费已应用到本机。')
    }, '暂未确认续费，请刷新本机订阅后重试同一笔订单。')
  }

  function toggleFold(id: FoldId) {
    setFolds((prior) => ({ ...prior, [id]: !prior[id] }))
  }

  function openFold(id: FoldId) {
    setFolds((prior) => ({ ...prior, [id]: true }))
    scrollToSection(`crag-${id}`)
  }

  const deliveryOptions =
    isAdmin && !isGemini ? (
      <section className='min-w-0 space-y-2 text-sm'>
        <h3 className='text-sm font-semibold'>指定槽位（可选）</h3>
        <p className='text-[13px] text-muted-foreground'>
          不指定时，额度直接充入本机，并按运行时间自动匹配缺许可的 CRAG
          槽。只有要固定给某一个槽时才需要选。
        </p>
        <div className='flex flex-wrap items-center gap-2'>
          <label htmlFor='crag-activation-target' className='sr-only'>
            指定槽位
          </label>
          <select
            id='crag-activation-target'
            className='min-h-10 max-w-full min-w-56 rounded-md border bg-background px-2 focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring pointer-coarse:min-h-11'
            value={targetVmId}
            disabled={busy}
            onChange={(event) => setTargetVmId(event.target.value)}
          >
            <option value=''>不指定，自动匹配</option>
            {targetVmId &&
            !eligibleTargets.some((target) => target.vm_id === targetVmId) ? (
              <option value={targetVmId} disabled>
                所选目标暂不可用：{targetVmId}
              </option>
            ) : null}
            {eligibleTargets.map((target) => (
              <option key={target.vm_id} value={target.vm_id}>
                激活到 {target.vm_id}
              </option>
            ))}
          </select>
          <Button
            type='button'
            variant='ghost'
            size='sm'
            disabled={busy}
            loading={targets.isFetching}
            onClick={() => void targets.refetch()}
          >
            <RefreshCw aria-hidden='true' />
            刷新目标
          </Button>
          <span role='status' className='text-[13px] text-muted-foreground'>
            {targets.isError
              ? '没有读到可选槽位，可以刷新或不指定。'
              : targets.isFetching
                ? '正在查询…'
                : eligibleTargets.length
                  ? ''
                  : '现在没有可指定的槽位。'}
          </span>
        </div>
      </section>
    ) : null

  const copy = (key: CopyKey) =>
    device && key === 'title'
      ? `免登录购买 ${productNames[product]}`
      : device && key === 'description'
        ? '付款后应用到本机。请用同一个浏览器查看订单，付款前后不要清除 Cookie。'
        : presentation?.[key] || defaultCopy(key, product)
  const pageTitle = copy('title')
  useEffect(() => {
    if (typeof document !== 'undefined')
      document.title = `${pageTitle} · vm2api`
  }, [pageTitle])

  const ctx: ShopContext = {
    channels,
    busy,
    orders,
    onUpdated: () => refresh((n) => n + 1),
    onRenewOrder: (orderId, amountMinor, channel) =>
      void createOrder(
        { sku: 'renewal', renew_order_id: orderId },
        channel,
        amountMinor
      ),
    onBuyMore: () => scrollToSection('crag-buy'),
    tool,
    onTool: (next) => {
      setTool(next)
      setFolds((prior) => ({
        ...prior,
        [ordersSide ? 'tools' : 'orders']: true,
      }))
      scrollToSection('crag-tool')
    },
  }
  const orderActions: OrderActions = {
    onRetry: (order) => void retryOrder(order),
    onApply: (order, checkOnly) => void applyDeviceOrder(order, checkOnly),
  }
  const current = progressOrder(orders, dismissedOrder)
  const live = current ? (
    <OrderLive
      order={current}
      product={product}
      device={device}
      isAdmin={isAdmin}
      disabled={busy}
      missing={slots?.summary.missing ?? undefined}
      feedback={applications[current.order_id]}
      actions={orderActions}
      onDismiss={() => setDismissedOrder(current.order_id)}
      onBuyMore={ctx.onBuyMore}
    />
  ) : null

  const ordersBody = () => (
    <StoreOrders
      copy={copy}
      empty={!!orders && !orders.length && !device}
      actions={
        <div className='flex flex-wrap items-center gap-1'>
          {device ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              disabled={busy}
              onClick={() => {
                setRecoverId('')
                setRecoverProblem('')
                setRecoverOpen(true)
              }}
            >
              <RotateCcw aria-hidden='true' />
              找回订单
            </Button>
          ) : null}
          <Button
            type='button'
            size='sm'
            variant='ghost'
            disabled={busy}
            loading={loading}
            onClick={() => refresh((n) => n + 1)}
          >
            <RefreshCw aria-hidden='true' />
            刷新订单
          </Button>
        </div>
      }
    >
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
      {device && orders && !orders.length ? (
        <p className='text-sm text-muted-foreground'>
          这个浏览器没有订单记录。免登录订单按浏览器保存，换浏览器或清过 Cookie
          后这里就是空的——用下单时的订单号点「找回订单」即可取回，已付款的订单不会丢。
        </p>
      ) : null}
      {activeOrders?.length ? (
        <ul className='divide-y rounded-lg border'>
          {activeOrders.map((order) => (
            <OrderItem
              key={order.order_id}
              order={order}
              device={device}
              isAdmin={isAdmin}
              disabled={busy}
              loading={loading}
              stale={staleOrders.includes(order.order_id)}
              feedback={applications[order.order_id]}
              claimed={
                claim?.order_id === order.order_id
                  ? claim.redemption_code
                  : undefined
              }
              copied={
                copiedVoucher?.orderId === order.order_id
                  ? copiedVoucher
                  : undefined
              }
              renewalApplied={applied.includes(order.order_id)}
              canApplyRenewal={!!onApplyRenewal}
              actions={orderActions}
              onResume={continueOrder}
              onCancel={(target) => {
                setCancelProblem('')
                setCancelTarget(target)
              }}
              onClaim={(target) => void claimOrder(target)}
              onCopyClaim={(target) => void copyClaim(target)}
              onApplyRenewal={(target) => void applyRenewalOrder(target)}
            />
          ))}
        </ul>
      ) : null}
      {closedOrders?.length ? (
        <details className='rounded-lg border px-3.5 text-sm'>
          <summary className='cursor-pointer py-2.5 text-muted-foreground'>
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
                  · 下单 <SubscriptionTime seconds={order.created_at} />
                </span>
                <span>· 已取消</span>
                <span className='w-full break-all'>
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
            type='button'
            size='sm'
            variant='outline'
            disabled={loading || busy || offset === 0}
            onClick={() => setOffset(0)}
          >
            回到最新订单
          </Button>
          <Button
            type='button'
            size='sm'
            variant='outline'
            disabled={loading || busy || typeof nextOffset !== 'number'}
            onClick={() => {
              if (typeof nextOffset === 'number') setOffset(nextOffset)
            }}
          >
            查看更早订单
          </Button>
        </div>
      ) : null}
      {device ? (
        <p className='text-[13px] text-muted-foreground'>
          换机器：先在已交付的订单上「导出迁移凭据」，再到新机器面板的「高级工具
          → 整机迁移」里粘贴，剩余时间不变。
        </p>
      ) : null}
    </StoreOrders>
  )
  const orderSection = {
    summary: ordersFailed ? (
      <span className='text-destructive'>没有读到订单，展开后可以重试</span>
    ) : (
      ordersSummary(orders && countOrders(orders))
    ),
    // 有槽位摘要时进度跟着槽位走，免登录页没有槽位摘要，跟着订单走。
    live: slots ? null : live,
    body: ordersBody,
  }
  const side = ordersSide ? (
    <StoreSideOrders open={folds} onToggle={toggleFold} orders={orderSection} />
  ) : undefined

  const buy =
    catalog.status === 'loading' ? (
      <div
        role='status'
        aria-busy='true'
        aria-label='正在加载订阅套餐'
        className='grid gap-2 rounded-xl border bg-card p-4 sm:grid-cols-2'
      >
        {[0, 1, 2, 3].map((key) => (
          <Skeleton key={key} aria-hidden='true' className='h-20 w-full' />
        ))}
      </div>
    ) : catalog.status === 'error' ? (
      <div
        role='alert'
        className='grid justify-items-start gap-2 rounded-xl border bg-card p-4 text-sm'
      >
        <p>暂时读不到可售套餐。已有订阅不受影响，订单仍可以查看。</p>
        <Button
          type='button'
          size='sm'
          variant='outline'
          onClick={() => {
            setCatalog({ status: 'loading' })
            refreshCatalog.current?.(true)
          }}
        >
          <RefreshCw aria-hidden='true' />
          刷新套餐
        </Button>
      </div>
    ) : commerce && hasPurchaseOptions ? (
      <CragCommerce
        // 单价和上下限按产品分开，换产品时槽位数、月数和优惠码都要重来。
        key={product}
        rules={commerce}
        plans={plans}
        sku={commerceSku}
        onSelect={setPlanSku}
        allowRenewal={canRenew}
        enabled={canOrder}
        busy={busy}
        initialQuoteKey={revision + catalogRevision}
        catalogKey={JSON.stringify(catalog.data)}
        copy={copy}
        device={device}
        quoteEndpoint={`${root}/quote`}
        accessPassEndpoint={
          !device && isGemini ? `${root}/access-pass` : undefined
        }
        paymentMethods={channels}
        method={method}
        onMethod={setPayMethod}
        deliveryOptions={deliveryOptions}
        layout={layout}
        detailOpen={folds.detail === true}
        onToggle={toggleFold}
        side={side}
        onOrder={(selection, price, channel) =>
          requestPurchaseConfirm(selection, channel, price)
        }
      />
    ) : (
      <BuyPanel
        copy={copy}
        plans={plans}
        layout={layout}
        sku={selectedPlan?.sku}
        onSelect={setPlanSku}
        pass='none'
        custom={{ slots: '1', months: '1' }}
        bill={buildBill({
          sku: selectedPlan?.sku ?? '',
          plans,
          slots: null,
          months: null,
          includePass: false,
        })}
        status={
          plans.length && !selectedPlan ? (
            <p role='status' className='text-[13px] text-muted-foreground'>
              套餐已更新，请重新选择。
            </p>
          ) : null
        }
        pay={{
          methods: channels,
          method,
          onMethod: setPayMethod,
          disabled:
            busy ||
            !canOrder ||
            !method ||
            !selectedPlan ||
            selectedPlan.remaining === 0,
          busy,
          closedText: canOrder ? undefined : '暂不可下单',
          onPay: () => {
            if (!method || !selectedPlan || selectedPlan.remaining === 0) return
            requestPurchaseConfirm({ sku: selectedPlan.sku }, method)
          },
        }}
        disabled={busy}
        detailOpen={folds.detail === true}
        onToggle={toggleFold}
        detailExtra={deliveryOptions}
        side={side}
      />
    )

  return (
    <Main>
      <StoreFrame
        product={product}
        products={device ? ['crag-v2'] : ['crag-v2', 'craggemini']}
        onProduct={onProduct}
        productExtra={
          device ? (
            <Link
              to='/crag-subscription'
              search={{ product: 'craggemini' }}
              className='flex min-h-14 min-w-0 flex-wrap content-center items-baseline gap-x-3.5 rounded-xl border-[1.5px] border-dashed px-4 py-2 outline-none hover:border-foreground/40 focus-visible:ring-[3px] focus-visible:ring-ring/50'
            >
              <strong className='text-lg leading-snug font-semibold tracking-tight max-sm:basis-full'>
                {productNames.craggemini}
              </strong>
              <span className='text-sm text-muted-foreground'>
                登录面板后购买
              </span>
            </Link>
          ) : null
        }
        copy={copy}
        closed={closed}
        notice={
          <>
            {alerts?.(ctx)}
            {problem ? (
              <p
                role='alert'
                className='rounded-lg border border-destructive/30 bg-destructive/5 px-3.5 py-2 text-sm text-destructive'
              >
                {problem}
              </p>
            ) : null}
            {notice ? (
              <p
                role='status'
                className='rounded-lg border bg-muted/40 px-3.5 py-2 text-sm'
              >
                {notice}
              </p>
            ) : null}
          </>
        }
        buy={buy}
        folds={
          <StoreFolds
            product={product}
            device={device}
            ordersSide={ordersSide}
            open={folds}
            onToggle={toggleFold}
            slots={
              slots && {
                summary: slots.summary,
                switchable: slots.switchable,
                live,
                onSwitch: () => {
                  setFocusSwitch(true)
                  openFold('slots')
                },
                body: () => slots.body(ctx, focusSwitch),
              }
            }
            orders={orderSection}
            tools={tools && { body: () => tools(ctx) }}
          />
        }
        footer={
          <>
            {isGemini ? null : (
              <Link
                to={device ? '/login' : '/crag-purchase'}
                className='inline-flex min-h-8 items-center rounded-md outline-none hover:text-foreground focus-visible:ring-[3px] focus-visible:ring-ring/50 pointer-coarse:min-h-11'
              >
                {device ? '登录控制台' : '免登录购买到本机'}
              </Link>
            )}
          </>
        }
      />
      <ConfirmDialog
        open={!!cancelTarget}
        onOpenChange={(open) => {
          if (!open && !busy) {
            setCancelTarget(undefined)
            setCancelProblem('')
          }
        }}
        title='取消这笔订单？'
        desc='将核对商城状态并关闭未支付订单；已支付订单不受影响，不涉及退款或关闭收银台。'
        confirmText='取消订单'
        cancelBtnText='返回'
        destructive
        isLoading={busy}
        handleConfirm={() => {
          if (cancelTarget) void cancelOrder(cancelTarget)
        }}
      >
        {cancelProblem ? (
          <p role='alert' className='text-xs text-destructive'>
            {cancelProblem}
          </p>
        ) : null}
      </ConfirmDialog>
      <ConfirmDialog
        open={recoverOpen}
        onOpenChange={(open) => {
          if (!open && !busy) {
            setRecoverOpen(false)
            setRecoverProblem('')
          }
        }}
        title='用订单号找回订单'
        desc='输入下单时的订单号即可把订单取回到当前浏览器，付款与权益不受影响。订单号即凭据，请妥善保存勿外传。'
        confirmText='找回订单'
        cancelBtnText='返回'
        disabled={!isOrderId(recoverId.trim())}
        isLoading={busy}
        handleConfirm={() => {
          void submitRecoverOrder()
        }}
      >
        <form
          id='crag-recover-order-form'
          autoComplete='off'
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
              <dl className='grid grid-cols-[auto_1fr] gap-x-3 gap-y-1.5 rounded-md border bg-muted/30 p-3 text-sm tabular-nums'>
                <dt className='text-muted-foreground'>产品</dt>
                <dd className='font-medium'>{productNames[product]}</dd>
                <dt className='text-muted-foreground'>方案</dt>
                <dd>{pendingPurchase.planLabel}</dd>
                {pendingPurchase.selection.coupon ? (
                  <>
                    <dt className='text-muted-foreground'>优惠码</dt>
                    <dd className='font-mono'>
                      {pendingPurchase.selection.coupon}
                    </dd>
                  </>
                ) : null}
                <dt className='text-muted-foreground'>到账方式</dt>
                <dd>{pendingPurchase.deliveryLabel}</dd>
                <dt className='text-muted-foreground'>支付方式</dt>
                <dd>{methods[pendingPurchase.paymentMethod]}</dd>
                <dt className='text-muted-foreground'>应付</dt>
                <dd className='font-semibold'>{pendingPurchase.amountLabel}</dd>
              </dl>
              <p className='text-[13px] text-muted-foreground'>
                确认后跳转到收银台。如果没有跳转，请先查看订单或从原订单继续支付，不要重复付款。
              </p>
            </div>
          ) : (
            ''
          )
        }
      />
    </Main>
  )
}

/** 折叠区可能刚打开，等这一帧画完再滚动。 */
function scrollToSection(id: string) {
  if (typeof requestAnimationFrame !== 'function') return
  requestAnimationFrame(() => {
    const section = document.getElementById(id)
    section?.focus({ preventScroll: true })
    section?.scrollIntoView({ block: 'start' })
  })
}
