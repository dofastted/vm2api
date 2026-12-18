import {
  useEffect,
  useRef,
  useState,
  useSyncExternalStore,
  type ReactNode,
} from 'react'
import {
  useQuery,
  useQueryClient,
  type UseQueryResult,
} from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { VIEW_TITLES } from '@/config/nav'
import type { StatusTone } from '@/types/status'
import { IconTelegram } from '@/assets/brand-icons'
import { api, cragDeviceApi, isApiError } from '@/lib/api'
import { randomUUID } from '@/lib/random-uuid'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Skeleton } from '@/components/ui/skeleton'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { PageHeader } from '@/components/page-header'
import { StatusMark } from '@/components/status-mark'
import { meQueryOptions } from '@/features/auth/queries'
import { geminiInventoryOptions } from '@/features/import/gemini-environments'
import {
  cragHostStatusLabels,
  cragHostStatusVariant,
  cragSlotsInUse,
} from '@/features/vm/crag-runtime-counts'
import {
  cragCredentialRecoveryFaults,
  cragSubscriptionErrors,
  describeCragOrderActivationFailure,
  type CragOrderActivationRecovery,
} from '@/features/vm/crag-subscription-errors'
import {
  cragHostStatusQueryOptions,
  geminiCragOrdersQueryOptions,
  geminiCragSubscriptionQueryOptions,
  type CragHostStatus,
  type GeminiHostStatus,
} from '@/features/vm/queries'
import {
  ARTIFACT_ACCESS_QUERY_KEY,
  ArtifactDownload,
  artifactCatalogQueryKey,
} from '@/features/wrap/artifact-download'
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
import { CragCloudOrdersPanel } from './crag-cloud-orders'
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
import { GeminiRedeemDialog } from './gemini-redeem-dialog'

export { formatPlanDetails, termLabel } from './crag-catalog'
export type { CragPlan, Presentation } from './crag-catalog'

const shopRoot = '/api/panel/crag-shop'
const geminiShopRoot = '/api/panel/gemini/crag-shop'
const hostRoot = '/api/panel/crag-subscription'
const geminiHostRoot = '/api/panel/gemini/crag-subscription'
type ShopProduct = 'crag-v2' | 'craggemini'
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

function SubscriptionTime({ seconds }: { seconds: number }) {
  const date = new Date(seconds * 1000)
  if (!Number.isFinite(date.getTime())) return <>—</>
  return <time dateTime={date.toISOString()}>{dateTime.format(date)}</time>
}

function hostRedemptionError(error: unknown) {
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

function quotaLabel(value: number | 'unlimited' | null | undefined) {
  return value === 'unlimited' ? '不限' : (value ?? '待核对')
}

function HostSummary({
  status,
  plans,
}: {
  status?: CragHostStatus
  plans: CragPlan[]
}) {
  const runtime = status?.runtime
  const sku = status?.sku
  const planName = sku
    ? sku === 'custom'
      ? '自定义'
      : (plans.find((plan) => plan.sku === sku)?.name ?? sku)
    : status?.state === 'unredeemed'
      ? '未订阅'
      : status
        ? '未返回套餐'
        : '待核对'
  // 用户侧只看两个数字：使用中的槽位 与 充值可用槽位。满了就继续充。
  //
  // 「使用中」只取真值 —— 真正运行中的 CRAG 内核数，与准入强制同源
  // （crag-runtime-inventory.mjs 的同一个 hostRunning 既喂该字段又喂
  // host_over_limit）。切换到 CRAG 内核不受额度限制，只有真正要调度才需要槽位凭证。
  //
  // 刻意砍掉的：CRAG 运行数、当前 VM 总数、待回收绑定 —— 三个看起来都像
  // 「在用多少」的计数，对用户没有行动价值；过期绑定本就不在运行数里，
  // 不需要用户去回收一个数字。也不再渲染 CragRuntimeCounts（与本网格同源）。
  const fields: Array<[string, ReactNode]> = [
    [
      '订阅状态',
      <Badge variant={status ? cragHostStatusVariant[status.state] : 'outline'}>
        {status ? cragHostStatusLabels[status.state] : '状态待核对'}
      </Badge>,
    ],
    ['订阅套餐', planName],
    ['使用中的槽位', cragSlotsInUse(status) ?? '待核对'],
    ['充值可用槽位', quotaLabel(status?.slot_limit)],
    [
      '到期',
      status?.expires_at == null ? (
        '—'
      ) : (
        <SubscriptionTime seconds={status.expires_at} />
      ),
    ],
  ]
  return (
    <section
      aria-label='CRAG 订阅与运行概况'
      className='overflow-hidden rounded-xl border bg-card'
    >
      <dl className='grid grid-cols-2 gap-px bg-border/70 sm:grid-cols-3 lg:grid-cols-5'>
        {fields.map(([label, value]) => (
          <div key={label} className='min-w-0 bg-card px-3.5 py-2.5'>
            <dt className='text-[11px] font-medium text-muted-foreground'>
              {label}
            </dt>
            <dd className='mt-0.5 text-sm font-semibold wrap-anywhere tabular-nums'>
              {value}
            </dd>
          </div>
        ))}
      </dl>
      {runtime?.host_over_limit === true ? (
        <p
          role='alert'
          className='border-t border-destructive/20 bg-destructive/5 px-3.5 py-1.5 text-xs font-medium text-destructive'
        >
          宿主订阅超额，仅超额槽暂停调度
        </p>
      ) : null}
      <div className='flex flex-wrap items-center justify-between gap-x-4 gap-y-1 border-t bg-muted/20 px-3.5 py-1.5 text-xs'>
        <p className='min-w-0 text-muted-foreground'>
          本机与集群的 Docker、KVM 槽共享同一份订阅额度
        </p>
        <Button size='sm' variant='link' className='h-6 px-0 text-xs' asChild>
          <Link to='/wrap'>前往内核页切换 VM 内核</Link>
        </Button>
      </div>
    </section>
  )
}

const CRAGR1_VOUCHER_RE = /^CRAGR1\.[A-Za-z0-9_-]{43}$/

type GeminiSubscriptionRedeemResult = {
  active: boolean
  slot_limit: number | 'unlimited'
  available_slots?: number | null
  quota_grants?: Array<{ expires_at: number; slot_limit?: number | null }>
}

const GEMINI_FALLBACK_DISPLAYABLE_ERRORS = new Set([
  'host_redeem_conflict',
  'issuer_mismatch',
  'payload_key_unknown',
  'payload_key_conflict',
  'auth_forbidden',
  'slot_limit_reached',
  'renewal_unavailable',
  'host_transfer_cooldown',
  'request_conflict',
  'invalid_request',
  'not_found',
  'gemini_subscription_busy',
  'gemini_subscription_sync_pending',
  'gemini_subscription_package_unready',
  'gemini_subscription_authority_unavailable',
  'gemini_subscription_invalid_entitlement',
  'gemini_subscription_invalid_voucher',
  'license_unconfigured',
  'license_invalid',
])

function isGeminiSubscriptionRedeemResult(
  value: unknown
): value is GeminiSubscriptionRedeemResult {
  return (
    Boolean(value) &&
    typeof value === 'object' &&
    typeof (value as { active?: unknown }).active === 'boolean' &&
    ((value as { slot_limit?: unknown }).slot_limit === 'unlimited' ||
      typeof (value as { slot_limit?: unknown }).slot_limit === 'number')
  )
}

function formatGeminiRedeemSuccess(result: GeminiSubscriptionRedeemResult) {
  const limitLabel =
    result.slot_limit === 'unlimited' ? '不限' : String(result.slot_limit)
  const availableLabel =
    result.available_slots != null ? String(result.available_slots) : '—'
  const stackedSuffix =
    result.quota_grants && result.quota_grants.length > 1
      ? `，当前已叠加 ${result.quota_grants.length} 张有效兑换码`
      : ''
  return `已自动识别为 CRAGGemini 兑换码：宿主订阅已激活（授权额度 ${limitLabel}，可用授权名额 ${availableLabel}${stackedSuffix}），不占用 Claude CRAG 槽位。请为需要的 Google OAuth 环境绑定授权名额。`
}

function HostOverview({
  host,
  onUpdated,
}: {
  host: UseQueryResult<CragHostStatus>
  onUpdated: () => void
}) {
  const qc = useQueryClient()
  const [confirmUpgrade, setConfirmUpgrade] = useState(false)
  const [upgradeFailed, setUpgradeFailed] = useState(false)
  const [code, setCode] = useState('')
  const [notice, setNotice] = useState<{ text: string; error?: true }>()
  const [action, setAction] = useState<
    'redeem' | 'recover' | 'upgrade' | 'rebuild-identity'
  >()
  const [packageChanged, setPackageChanged] = useState(false)
  const [confirmRecovery, setConfirmRecovery] = useState(false)
  const operating = useRef(false)
  const status = host.isError ? undefined : host.data
  const syncPending = host.data?.state === 'sync_pending'
  const reclaimPending = (status?.reclaim_pending_count ?? 0) > 0
  const canRecover =
    syncPending || (status?.reclaim_supported && reclaimPending)
  const upgrading = action === 'upgrade'

  async function updateHost(
    operation: 'redeem' | 'recover',
    useCurrentPackage = false
  ) {
    const redemptionCode = code.trim()
    if (operating.current) return
    if (operation === 'redeem' && redemptionCode.startsWith('CGG1-')) {
      operating.current = true
      setAction('redeem')
      setNotice(undefined)
      try {
        const result = await api<{ kernel_version: string }>(
          '/api/panel/gemini/payload/redeem',
          {
            method: 'POST',
            body: JSON.stringify({ redemption_code: redemptionCode }),
          }
        )
        setCode('')
        setNotice({
          text: `CRAGGemini ${result.kernel_version} 已激活。Google 账号仍需单独授权。`,
        })
        await qc.invalidateQueries({
          queryKey: geminiInventoryOptions().queryKey,
        })
      } catch (error) {
        setNotice({
          text:
            isApiError(error) && error.code?.startsWith('gemini_')
              ? error.message
              : '无法确认 CRAGGemini 兑换结果，请重试。',
          error: true,
        })
      } finally {
        operating.current = false
        setAction(undefined)
      }
      return
    }
    if (operation === 'redeem' && (!redemptionCode || syncPending)) return
    if (operation === 'recover' && !canRecover) return
    operating.current = true
    setAction(operation)
    setNotice(undefined)
    const { queryKey } = cragHostStatusQueryOptions()
    let handledByGemini = false
    try {
      const next = await api<CragHostStatus>(`${hostRoot}/${operation}`, {
        method: 'POST',
        body:
          operation === 'redeem'
            ? JSON.stringify({ redemption_code: redemptionCode })
            : useCurrentPackage
              ? JSON.stringify({ use_current_package: true })
              : '{}',
      })
      qc.setQueryData(queryKey, next)
      if (next.state === 'active' || next.state === 'expired') {
        setPackageChanged(false)
        setConfirmRecovery(false)
        onUpdated()
        setCode('')
        setNotice({
          text:
            operation === 'redeem'
              ? '充值可用槽位已更新，未自动把 VM 切到 CRAG'
              : (next.reclaim_pending_count ?? 0) > 0
                ? '仍有绑定待回收确认'
                : '订阅状态已同步',
        })
      } else if (next.state !== 'sync_pending') {
        setNotice({
          text: '授权结果尚未安装，请刷新本机订阅并核对状态。',
          error: true,
        })
      }
    } catch (error) {
      const canFallbackToGemini =
        operation === 'redeem' &&
        CRAGR1_VOUCHER_RE.test(redemptionCode) &&
        isApiError(error) &&
        (error.code === 'redeem_unavailable' ||
          error.code === 'crag_subscription_host_package_unready' ||
          error.code === 'crag_subscription_host_identity_unavailable' ||
          error.code === 'crag_subscription_storage_unavailable' ||
          error.code === 'crag_subscription_authority_unavailable' ||
          error.code === 'crag_subscription_sync_pending' ||
          error.code === 'auth_forbidden')
      if (canFallbackToGemini) {
        try {
          const geminiResult = await api<GeminiSubscriptionRedeemResult>(
            '/api/panel/gemini/crag-subscription/redeem',
            {
              method: 'POST',
              body: JSON.stringify({ redemption_code: redemptionCode }),
            }
          )
          if (isGeminiSubscriptionRedeemResult(geminiResult)) {
            handledByGemini = true
            setPackageChanged(false)
            setConfirmRecovery(false)
            setCode('')
            setNotice({ text: formatGeminiRedeemSuccess(geminiResult) })
            await qc.invalidateQueries({
              queryKey: geminiInventoryOptions().queryKey,
            })
          }
        } catch (geminiError) {
          if (
            isApiError(geminiError) &&
            geminiError.code &&
            GEMINI_FALLBACK_DISPLAYABLE_ERRORS.has(geminiError.code)
          ) {
            handledByGemini = true
            setPackageChanged(false)
            setConfirmRecovery(false)
            setNotice({ text: geminiError.message, error: true })
          }
        }
      }
      if (!handledByGemini) {
        setPackageChanged(
          isApiError(error) &&
            error.code === 'crag_subscription_host_package_changed'
        )
        setConfirmRecovery(false)
        setNotice({ text: hostRedemptionError(error), error: true })
      }
    } finally {
      if (!handledByGemini) {
        await qc.invalidateQueries({ queryKey })
      }
      operating.current = false
      setAction(undefined)
    }
  }

  async function upgrade() {
    if (operating.current) return
    operating.current = true
    setAction('upgrade')
    setUpgradeFailed(false)
    try {
      await api(`${hostRoot}/upgrade`, {
        method: 'POST',
        body: '{}',
      })
      setConfirmUpgrade(false)
    } catch {
      setUpgradeFailed(true)
    } finally {
      await host.refetch()
      operating.current = false
      setAction(undefined)
    }
  }
  async function rebuildIdentity() {
    if (operating.current) return
    operating.current = true
    setAction('rebuild-identity')
    setNotice(undefined)
    const { queryKey } = cragHostStatusQueryOptions()
    try {
      const next = await api<CragHostStatus>(`${hostRoot}/rebuild-identity`, {
        method: 'POST',
        body: '{}',
      })
      qc.setQueryData(queryKey, next)
      setNotice({
        text: '已为本机重建设备标识。请重新提交原兑换码或使用原订单号迁移恢复订阅。',
      })
      onUpdated()
    } catch (error) {
      setNotice({ text: hostRedemptionError(error), error: true })
    } finally {
      await qc.invalidateQueries({ queryKey })
      operating.current = false
      setAction(undefined)
    }
  }

  const probeFailed = status?.target_probe_failed && !status.ready
  return (
    <section
      aria-labelledby='crag-host-overview'
      className='space-y-2.5 rounded-xl border bg-card p-3.5 sm:px-4'
    >
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <div className='flex flex-wrap items-center gap-2'>
          <h2 id='crag-host-overview' className='text-sm font-semibold'>
            本机订阅
          </h2>
          <span className='text-xs text-muted-foreground'>
            快捷兑换使用券与同步本机权益
          </span>
        </div>
        <div className='flex flex-wrap items-center gap-1.5'>
          {canRecover ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='h-7 text-xs'
              disabled={!!action}
              onClick={() => void updateHost('recover')}
            >
              {action === 'recover' ? '正在同步…' : '继续同步'}
            </Button>
          ) : null}
          {syncPending && packageChanged ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='h-7 text-xs'
              disabled={!!action}
              onClick={() => setConfirmRecovery(true)}
            >
              使用当前发行包恢复原兑换
            </Button>
          ) : null}
          {status?.upgrade_available && !status.reclaim_supported ? (
            <Button
              size='sm'
              variant='outline'
              className='h-7 text-xs'
              disabled={!!action}
              onClick={() => setConfirmUpgrade(true)}
            >
              启用槽位回收
            </Button>
          ) : null}
          <Button
            size='sm'
            variant='ghost'
            className='h-7 text-xs'
            disabled={host.isFetching || !!action}
            onClick={() => void host.refetch()}
          >
            刷新本机订阅
          </Button>
        </div>
      </div>

      {status?.credential_recovery ? (
        <div className='flex flex-wrap items-center justify-between gap-2 rounded-lg border border-destructive/30 bg-destructive/5 px-3 py-2'>
          <p role='alert' className='text-xs text-destructive'>
            {cragCredentialRecoveryFaults[status.credential_recovery] ??
              cragSubscriptionErrors.auth_forbidden}
          </p>
          {status.credential_recovery === 'host_id_collision' ||
          status.credential_recovery === 'not_activated' ? (
            <Button
              type='button'
              variant='outline'
              size='sm'
              className='h-7 shrink-0 text-xs'
              disabled={host.isFetching || !!action}
              onClick={() => void rebuildIdentity()}
            >
              {action === 'rebuild-identity' ? '重建中…' : '重建设备标识'}
            </Button>
          ) : null}
        </div>
      ) : null}

      {!syncPending ? (
        <form
          autoComplete='off'
          aria-label='兑换订阅使用券'
          className='space-y-1.5 rounded-lg border border-border/70 bg-muted/25 p-2.5'
          onSubmit={(event) => {
            event.preventDefault()
            void updateHost('redeem')
          }}
        >
          <div className='flex flex-col gap-2 sm:flex-row sm:items-end'>
            <label className='grid min-w-0 flex-1 gap-1 text-xs font-medium'>
              <span>订阅使用券</span>
              <Input
                type='password'
                autoComplete='off'
                className='h-9 bg-background font-mono text-xs'
                placeholder='粘贴 CRAGR1.… 或 CGG1-…（自动识别 Claude CRAG / CRAGGemini）'
                value={code}
                disabled={!!action}
                aria-describedby='crag-host-redeem-help'
                onChange={(event) => {
                  setCode(event.target.value)
                  setNotice(undefined)
                }}
              />
            </label>
            <Button
              type='submit'
              size='sm'
              className='h-9 shrink-0 px-4'
              disabled={!code.trim() || !!action}
            >
              {action === 'redeem' ? '正在兑换…' : '兑换到本机'}
            </Button>
          </div>
          <p
            id='crag-host-redeem-help'
            className='text-[11px] leading-relaxed text-muted-foreground'
          >
            每张码从兑换时独立计时，未到期额度相加；不绑定、不启动 VM。Claude
            订阅码增加本机槽位；CRAGGemini 兑换码（CRAGR1.… 或旧版
            CGG1-，支持多码叠加）也可直接在此自动识别兑换，不占用 Claude 槽位。
          </p>
        </form>
      ) : null}

      {notice ? (
        <p
          role={notice.error ? 'alert' : 'status'}
          className={
            notice.error
              ? 'rounded-md border border-destructive/30 bg-destructive/5 px-3 py-1.5 text-xs text-destructive'
              : 'rounded-md border border-emerald-500/25 bg-emerald-500/5 px-3 py-1.5 text-xs text-emerald-700 dark:text-emerald-300'
          }
        >
          {notice.text}
        </p>
      ) : null}

      {probeFailed ? (
        <p role='status' className='text-xs text-muted-foreground'>
          槽位探测失败。请点击「刷新本机订阅」重试探测。
        </p>
      ) : null}
      <p className='text-xs text-muted-foreground empty:sr-only'>
        {syncPending
          ? '继续同步会核对原码；新码请等原兑换确认后再提交。'
          : host.isError || status?.state === 'unavailable'
            ? '无法确认本机权益，请刷新后重试。'
            : probeFailed
              ? ''
              : status && !status.ready
                ? '切换 VM 内核到 CRAG 不受额度限制；只有真正调度运行时才占用槽位。本机与集群的 VM 共享同一份槽位。'
                : '充值只增加可用槽位，不会自动把 VM 切到 CRAG。切换内核随时可做，到内核页为目标 VM 操作即可。'}
      </p>

      {status ? (
        <div className='space-y-2 border-t pt-2.5'>
          <dl className='grid grid-cols-2 gap-x-4 gap-y-2 text-xs tabular-nums sm:grid-cols-3 lg:grid-cols-6 [&_dd]:font-medium [&_dd]:wrap-anywhere [&_dt]:text-[11px] [&_dt]:text-muted-foreground'>
            <div>
              <dt>套餐编号 / 每期时长</dt>
              <dd>
                {status.sku ?? '—'} /{' '}
                {status.months != null ? `${status.months} 个月` : '—'}
              </dd>
            </div>
            <div>
              <dt>下次额度到期</dt>
              <dd>
                {status.expires_at == null ? (
                  '—'
                ) : (
                  <SubscriptionTime seconds={status.expires_at} />
                )}
              </dd>
            </div>
            <div>
              <dt>订阅总额度 / 已占用</dt>
              <dd>
                {quotaLabel(status.slot_limit)} /{' '}
                {quotaLabel(status.used_slots)}
              </dd>
            </div>
            <div>
              <dt>适用 VM / 已启用</dt>
              <dd>
                {quotaLabel(status.total_slots)} /{' '}
                {quotaLabel(status.enabled_slots)}
              </dd>
            </div>
            <div>
              <dt>订阅槽运行 / 还可运行</dt>
              <dd>
                {quotaLabel(status.runtime?.host_running_vms)} /{' '}
                {quotaLabel(status.runtime?.host_runtime_available)}
              </dd>
            </div>
            <div>
              <dt>权益修订号</dt>
              <dd>{status.revision ?? '—'}</dd>
            </div>
          </dl>
          <div className='flex flex-wrap items-center justify-between gap-2 text-[11px] text-muted-foreground'>
            <span>
              {reclaimPending && !status.reclaim_supported
                ? '旧订阅的已删除绑定待启用槽位回收。'
                : status.reclaim_supported
                  ? '删除槽位或切回 cli-node 后，经回收确认释放绑定额度。仅停止不立即回收。'
                  : ''}
            </span>
            <details className='w-full rounded-md border border-border/70 px-2.5 text-xs'>
              <summary className='cursor-pointer py-1.5 font-medium text-muted-foreground hover:text-foreground'>
                原始状态数据（JSON）
              </summary>
              <p className='text-[11px] text-muted-foreground'>
                仅显示面板状态响应，不含签名权益、兑换码或密钥。可能包含 VM ID。
              </p>
              <pre className='my-2 max-h-60 overflow-auto rounded bg-muted p-2.5 text-[11px] wrap-anywhere whitespace-pre-wrap'>
                {JSON.stringify(status, null, 2)}
              </pre>
            </details>
          </div>
        </div>
      ) : null}

      <ConfirmDialog
        open={confirmUpgrade}
        onOpenChange={(open) => {
          if (!upgrading) {
            setConfirmUpgrade(open)
            setUpgradeFailed(false)
          }
        }}
        title='启用本机槽位回收？'
        confirmText='启用回收'
        cancelBtnText='取消'
        desc={
          upgradeFailed
            ? '未确认升级。请刷新本机订阅后检查状态。'
            : '启用后，本机订阅仅支持具备槽位回收能力的新版内核；旧内核不会接受新版宿主权益。'
        }
        isLoading={upgrading}
        handleConfirm={() => void upgrade()}
      />
      <ConfirmDialog
        open={confirmRecovery}
        onOpenChange={(open) => {
          if (!action) setConfirmRecovery(open)
        }}
        title='使用当前发行包恢复原兑换？'
        desc='将核对原兑换和当前发行包，再继续同一张使用券的兑换。无法安全恢复时会保留原记录并显示具体原因，无需重新购买。'
        confirmText='确认恢复原兑换'
        cancelBtnText='取消'
        isLoading={action === 'recover'}
        handleConfirm={() => void updateHost('recover', true)}
      />
    </section>
  )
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

function useHostStatus(enabled: boolean) {
  return useQuery({
    ...cragHostStatusQueryOptions(),
    enabled,
    refetchInterval: 10_000,
    refetchIntervalInBackground: false,
  })
}

function useGeminiHostStatus(enabled: boolean) {
  return useQuery({
    ...geminiCragSubscriptionQueryOptions(),
    enabled,
    refetchInterval: 10_000,
    refetchIntervalInBackground: false,
  })
}

let selectedProductState: ShopProduct | null = null
const productListeners = new Set<() => void>()

function readProductFromUrl(): ShopProduct {
  if (typeof window === 'undefined') return 'crag-v2'
  try {
    const param = new URLSearchParams(window.location?.search ?? '').get(
      'product'
    )
    return param === 'craggemini' ? 'craggemini' : 'crag-v2'
  } catch {
    return 'crag-v2'
  }
}

function getSelectedProduct(): ShopProduct {
  return selectedProductState ?? readProductFromUrl()
}

function setSelectedProduct(next: ShopProduct) {
  selectedProductState = next
  if (
    typeof window !== 'undefined' &&
    typeof window.history?.replaceState === 'function'
  ) {
    try {
      const url = new URL(window.location.href)
      if (next === 'craggemini') url.searchParams.set('product', 'craggemini')
      else url.searchParams.delete('product')
      window.history.replaceState(
        null,
        '',
        `${url.pathname}${url.search}${url.hash}`
      )
    } catch {
      // Ignore non-browser test environments.
    }
  }
  for (const listener of productListeners) listener()
}

function subscribeSelectedProduct(listener: () => void) {
  productListeners.add(listener)
  if (
    typeof window !== 'undefined' &&
    typeof window.addEventListener === 'function'
  ) {
    const onPopState = () => {
      selectedProductState = null
      listener()
    }
    window.addEventListener('popstate', onPopState)
    return () => {
      productListeners.delete(listener)
      window.removeEventListener('popstate', onPopState)
    }
  }
  return () => {
    productListeners.delete(listener)
  }
}

function GeminiHostSummary({ status }: { status?: GeminiHostStatus }) {
  const nowSec = Math.floor(Date.now() / 1000)
  const expired =
    status != null &&
    !status.active &&
    status.expires_at != null &&
    status.expires_at <= nowSec
  const badgeText = !status
    ? '状态待核对'
    : !status.configured
      ? '载荷未就绪'
      : status.sync_pending
        ? '同步待确认'
        : status.active
          ? '订阅有效'
          : expired
            ? '已到期'
            : '未订阅'
  const badgeVariant: 'default' | 'secondary' | 'destructive' | 'outline' =
    !status
      ? 'outline'
      : status.active
        ? 'default'
        : status.sync_pending || expired || !status.configured
          ? 'destructive'
          : 'secondary'
  const fields: Array<[string, ReactNode]> = [
    ['订阅状态', <Badge variant={badgeVariant}>{badgeText}</Badge>],
    ['授权额度', quotaLabel(status?.slot_limit)],
    ['已占用授权名额', quotaLabel(status?.used_slots)],
    ['可用授权名额', quotaLabel(status?.available_slots)],
    [
      '到期',
      status?.expires_at == null ? (
        '—'
      ) : (
        <SubscriptionTime seconds={status.expires_at} />
      ),
    ],
  ]
  return (
    <section
      aria-label='CRAGGemini 订阅与授权名额概况'
      className='overflow-hidden rounded-xl border bg-card'
    >
      <dl className='grid grid-cols-2 gap-px bg-border/70 sm:grid-cols-3 lg:grid-cols-5'>
        {fields.map(([label, value]) => (
          <div key={label} className='min-w-0 bg-card px-3.5 py-2.5'>
            <dt className='text-[11px] font-medium text-muted-foreground'>
              {label}
            </dt>
            <dd className='mt-0.5 text-sm font-semibold wrap-anywhere tabular-nums'>
              {value}
            </dd>
          </div>
        ))}
      </dl>
      <div className='flex flex-wrap items-center justify-between gap-x-4 gap-y-1 border-t bg-muted/20 px-3.5 py-1.5 text-xs'>
        <p className='min-w-0 text-muted-foreground'>
          CRAGGemini 订阅与 Claude CRAG 互相独立，仅用于本机 Google OAuth Gemini
          环境授权名额，不占用 Claude 槽位。
        </p>
        <Button size='sm' variant='link' className='h-6 px-0 text-xs' asChild>
          <Link to='/import' search={{ tab: 'gemini' }}>
            前往 Gemini 宿主环境管理授权名额
          </Link>
        </Button>
      </div>
    </section>
  )
}

function GeminiHostOverview({
  host,
  onUpdated,
}: {
  host: UseQueryResult<GeminiHostStatus>
  onUpdated: () => void
}) {
  const qc = useQueryClient()
  const [code, setCode] = useState('')
  const [claimOrderId, setClaimOrderId] = useState('')
  const [notice, setNotice] = useState<{
    text: string
    error?: true
    collision?: true
  }>()
  const [action, setAction] = useState<
    'sync' | 'redeem' | 'claim' | 'rebuild-identity'
  >()
  const operating = useRef(false)
  const status = host.isError ? undefined : host.data

  async function syncHost() {
    if (operating.current) return
    operating.current = true
    setAction('sync')
    setNotice(undefined)
    try {
      const next = await api<GeminiHostStatus>(`${geminiHostRoot}/sync`, {
        method: 'POST',
        body: '{}',
      })
      qc.setQueryData(geminiCragSubscriptionQueryOptions().queryKey, next)
      await qc.invalidateQueries({
        queryKey: geminiInventoryOptions().queryKey,
      })
      await qc.invalidateQueries({
        queryKey: geminiCragOrdersQueryOptions().queryKey,
      })
      onUpdated()
      setNotice({ text: 'CRAGGemini 宿主机订阅状态已同步。' })
    } catch (error) {
      setNotice({
        text: isApiError(error)
          ? error.message
          : '无法同步 CRAGGemini 宿主机订阅，请稍后重试。',
        error: true,
      })
    } finally {
      operating.current = false
      setAction(undefined)
    }
  }

  async function rebuildIdentity() {
    if (operating.current) return
    operating.current = true
    setAction('rebuild-identity')
    setNotice(undefined)
    try {
      const next = await api<GeminiHostStatus>(
        `${geminiHostRoot}/rebuild-identity`,
        {
          method: 'POST',
          body: '{}',
        }
      )
      qc.setQueryData(geminiCragSubscriptionQueryOptions().queryKey, next)
      await qc.invalidateQueries({
        queryKey: geminiInventoryOptions().queryKey,
      })
      await qc.invalidateQueries({
        queryKey: geminiCragOrdersQueryOptions().queryKey,
      })
      onUpdated()
      setNotice({
        text: '已为本机重建 CRAGGemini 设备标识。请重新提交原兑换码或使用原订单号取回订阅。',
      })
    } catch (error) {
      setNotice({
        text: isApiError(error)
          ? error.message
          : '重建设备标识失败，请稍后重试。',
        error: true,
      })
    } finally {
      operating.current = false
      setAction(undefined)
    }
  }

  async function redeemVoucher() {
    const trimmed = code.trim()
    if (operating.current || !trimmed) return
    operating.current = true
    setAction('redeem')
    setNotice(undefined)
    try {
      if (trimmed.startsWith('CGG1-')) {
        const result = await api<{ kernel_version: string }>(
          '/api/panel/gemini/payload/redeem',
          {
            method: 'POST',
            body: JSON.stringify({ redemption_code: trimmed }),
          }
        )
        setCode('')
        setNotice({
          text: `CRAGGemini ${result.kernel_version} 已激活。Google 账号仍需单独授权。`,
        })
      } else {
        const result = await api<GeminiHostStatus>(`${geminiHostRoot}/redeem`, {
          method: 'POST',
          body: JSON.stringify({ redemption_code: trimmed }),
        })
        qc.setQueryData(geminiCragSubscriptionQueryOptions().queryKey, result)
        setCode('')
        const limitLabel =
          result.slot_limit === 'unlimited' ? '不限' : String(result.slot_limit)
        const availLabel =
          result.available_slots != null ? String(result.available_slots) : '—'
        setNotice({
          text: `CRAGGemini 兑换成功（授权额度 ${limitLabel}，可用授权名额 ${availLabel}）。`,
        })
      }
      await qc.invalidateQueries({
        queryKey: geminiInventoryOptions().queryKey,
      })
      await qc.invalidateQueries({
        queryKey: geminiCragOrdersQueryOptions().queryKey,
      })
      onUpdated()
    } catch (error) {
      const details = isApiError(error)
        ? (error.details as
            { recovery?: unknown; authority_request_id?: unknown } | undefined)
        : undefined
      const collision =
        isApiError(error) &&
        error.code === 'auth_forbidden' &&
        details?.recovery === 'host_id_collision'
      const requestId =
        typeof details?.authority_request_id === 'string'
          ? `（请求 ID：${details.authority_request_id}）`
          : ''
      setNotice({
        text: collision
          ? `检测到本机 CRAGGemini 设备标识与其他主机冲突（常见于克隆镜像未重置 machine-id）。请点击「重建设备标识」后重新兑换。${requestId}`
          : isApiError(error)
            ? `${error.message}${requestId}`
            : 'CRAGGemini 兑换失败，请检查兑换码后重试。',
        error: true,
        ...(collision ? { collision: true as const } : {}),
      })
    } finally {
      operating.current = false
      setAction(undefined)
    }
  }

  async function claimOrder() {
    const trimmed = claimOrderId.trim()
    if (operating.current || !trimmed) return
    operating.current = true
    setAction('claim')
    setNotice(undefined)
    try {
      const next = await api<GeminiHostStatus>(
        `${geminiHostRoot}/claim-by-order`,
        {
          method: 'POST',
          body: JSON.stringify({ order_id: trimmed }),
        }
      )
      qc.setQueryData(geminiCragSubscriptionQueryOptions().queryKey, next)
      await qc.invalidateQueries({
        queryKey: geminiInventoryOptions().queryKey,
      })
      await qc.invalidateQueries({
        queryKey: geminiCragOrdersQueryOptions().queryKey,
      })
      setClaimOrderId('')
      onUpdated()
      setNotice({ text: '已通过订单号将 CRAGGemini 订阅取回到当前宿主机。' })
    } catch (error) {
      setNotice({
        text: isApiError(error)
          ? error.message
          : '无法通过该订单号取回 CRAGGemini 订阅，请核对订单号后重试。',
        error: true,
      })
    } finally {
      operating.current = false
      setAction(undefined)
    }
  }

  return (
    <section
      aria-labelledby='crag-gemini-host-overview'
      className='space-y-2.5 rounded-xl border bg-card p-3.5 sm:px-4'
    >
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <div className='flex flex-wrap items-center gap-2'>
          <h2 id='crag-gemini-host-overview' className='text-sm font-semibold'>
            本机 CRAGGemini 订阅
          </h2>
          <span className='text-xs text-muted-foreground'>
            快捷兑换使用券与换机取回
          </span>
        </div>
        <Button
          size='sm'
          variant='ghost'
          className='h-7 text-xs'
          disabled={host.isFetching || !!action}
          onClick={() => void syncHost()}
        >
          {action === 'sync' ? '正在同步…' : '刷新并同步订阅'}
        </Button>
      </div>
      {status?.credential_recovery === 'host_id_collision' ||
      notice?.collision ? (
        <div className='flex flex-wrap items-center justify-between gap-2 rounded-lg border border-destructive/30 bg-destructive/5 px-3 py-2'>
          <p role='alert' className='text-xs text-destructive'>
            CRAGGemini
            授权中心检测到本机设备标识与其他宿主机冲突（常见于克隆镜像未重置
            /etc/machine-id）。重建本机标识后即可重新兑换或凭订单号取回权益。
          </p>
          <Button
            type='button'
            variant='outline'
            size='sm'
            className='h-7 shrink-0 text-xs'
            disabled={host.isFetching || !!action}
            onClick={() => void rebuildIdentity()}
          >
            {action === 'rebuild-identity' ? '重建中…' : '重建设备标识'}
          </Button>
        </div>
      ) : null}

      <div className='grid gap-2.5 lg:grid-cols-2'>
        <form
          autoComplete='off'
          aria-label='兑换 CRAGGemini 订阅码'
          className='space-y-1.5 rounded-lg border border-border/70 bg-muted/25 p-2.5'
          onSubmit={(event) => {
            event.preventDefault()
            void redeemVoucher()
          }}
        >
          <div className='flex flex-col gap-2 sm:flex-row sm:items-end'>
            <label className='grid min-w-0 flex-1 gap-1 text-xs font-medium'>
              <span>CRAGGemini 兑换码</span>
              <Input
                type='password'
                autoComplete='off'
                className='h-9 bg-background font-mono text-xs'
                value={code}
                disabled={!!action}
                placeholder='输入 CRAGR1.… 或 CGG1-… 兑换码'
                onChange={(event) => {
                  setCode(event.target.value)
                  setNotice(undefined)
                }}
              />
            </label>
            <Button
              type='submit'
              size='sm'
              className='h-9 shrink-0 px-3.5'
              disabled={!code.trim() || !!action}
            >
              {action === 'redeem' ? '正在兑换…' : '兑换 CRAGGemini'}
            </Button>
          </div>
          <p className='text-[11px] text-muted-foreground'>
            支持一次性使用权券、月度授权名额券（CRAGR1.…，可多码叠加）与旧版内核授权码（CGG1-…）。
          </p>
        </form>

        <form
          autoComplete='off'
          aria-label='用订单号取回 CRAGGemini 订阅'
          className='space-y-1.5 rounded-lg border border-border/70 bg-muted/25 p-2.5'
          onSubmit={(event) => {
            event.preventDefault()
            void claimOrder()
          }}
        >
          <div className='flex flex-col gap-2 sm:flex-row sm:items-end'>
            <label className='grid min-w-0 flex-1 gap-1 text-xs font-medium'>
              <span>换机凭订单号取回订阅</span>
              <Input
                autoComplete='off'
                spellCheck={false}
                className='h-9 bg-background font-mono text-xs'
                value={claimOrderId}
                disabled={!!action}
                placeholder='输入原购买订单号（UUID）'
                onChange={(event) => {
                  setClaimOrderId(event.target.value)
                  setNotice(undefined)
                }}
              />
            </label>
            <Button
              type='submit'
              size='sm'
              variant='outline'
              className='h-9 shrink-0 px-3'
              disabled={!claimOrderId.trim() || !!action}
            >
              {action === 'claim' ? '正在取回…' : '按订单号取回订阅'}
            </Button>
          </div>
          <p className='text-[11px] text-muted-foreground'>
            旧服务器重装或损毁时，凭原订单号即可取回对应 CRAGGemini
            剩余时长与授权名额。
          </p>
        </form>
      </div>

      {notice ? (
        <p
          role={notice.error ? 'alert' : 'status'}
          className={
            notice.error
              ? 'rounded-md border border-destructive/30 bg-destructive/5 px-3 py-1.5 text-xs text-destructive'
              : 'rounded-md border border-emerald-500/25 bg-emerald-500/5 px-3 py-1.5 text-xs text-emerald-700 dark:text-emerald-300'
          }
        >
          {notice.text}
        </p>
      ) : null}

      {status ? (
        <dl className='grid grid-cols-2 gap-x-4 gap-y-2 border-t pt-2.5 text-xs tabular-nums sm:grid-cols-4 [&_dd]:font-medium [&_dd]:wrap-anywhere [&_dt]:text-[11px] [&_dt]:text-muted-foreground'>
          <div>
            <dt>加密载荷状态</dt>
            <dd>{status.configured ? '已就绪' : '未安装或校验失败'}</dd>
          </div>
          <div>
            <dt>下次额度到期</dt>
            <dd>
              {status.expires_at == null ? (
                '—'
              ) : (
                <SubscriptionTime seconds={status.expires_at} />
              )}
            </dd>
          </div>
          <div>
            <dt>授权总额度 / 已占用 / 可用</dt>
            <dd>
              {quotaLabel(status.slot_limit)} / {quotaLabel(status.used_slots)}{' '}
              / {quotaLabel(status.available_slots)}
            </dd>
          </div>
          <div>
            <dt>权益修订号</dt>
            <dd>{status.revision ?? '—'}</dd>
          </div>
        </dl>
      ) : null}
    </section>
  )
}

function GeminiSubscriptionView({
  owner,
  isAdmin,
  productSwitcher,
}: {
  owner: string
  isAdmin: boolean
  productSwitcher: ReactNode
}) {
  const qc = useQueryClient()
  const geminiHost = useGeminiHostStatus(isAdmin)
  const refreshArtifacts = () => {
    void qc.invalidateQueries({ queryKey: ARTIFACT_ACCESS_QUERY_KEY })
    void qc.invalidateQueries({
      queryKey: artifactCatalogQueryKey('craggemini'),
    })
  }
  return (
    <ShopOrders
      product='craggemini'
      shopApiRoot={geminiShopRoot}
      owner={owner}
      isAdmin={isAdmin}
      productSwitcher={productSwitcher}
      summary={
        isAdmin ? (
          <GeminiHostSummary
            status={geminiHost.isError ? undefined : geminiHost.data}
          />
        ) : null
      }
      hostDeck={
        isAdmin
          ? (onUpdated) => {
              const handleUpdated = () => {
                onUpdated()
                refreshArtifacts()
              }
              return (
                <GeminiHostOverview
                  host={geminiHost}
                  onUpdated={handleUpdated}
                />
              )
            }
          : null
      }
      overview={
        isAdmin
          ? (onUpdated, ctx) => {
              const handleUpdated = () => {
                onUpdated()
                refreshArtifacts()
              }
              return (
                <div className='space-y-4'>
                  <CragCloudOrdersPanel
                    product='craggemini'
                    hostIdOverride={
                      geminiHost.isError ? undefined : geminiHost.data?.host_id
                    }
                    channels={ctx.channels}
                    busy={ctx.busy}
                    onRenewOrder={ctx.onRenewOrder}
                    onHostChanged={handleUpdated}
                  />
                  <ArtifactDownload
                    product='craggemini'
                    variant='card'
                    showVersionPicker
                    hideSubscribeLink
                    refreshSignal={
                      geminiHost.isError
                        ? null
                        : `${geminiHost.data?.active ? '1' : '0'}:${geminiHost.data?.revision ?? ''}`
                    }
                  />
                </div>
              )
            }
          : null
      }
    />
  )
}

type OverviewContext = {
  channels: readonly Method[]
  busy: boolean
  onRenewOrder: (orderId: string, amountMinor: number, method: Method) => void
}

export function CragSubscriptionPage() {
  const me = useQuery(meQueryOptions())
  const isAdmin = me.data?.role === 'admin' && !me.isError
  const host = useHostStatus(isAdmin)
  const product = useSyncExternalStore(
    subscribeSelectedProduct,
    getSelectedProduct,
    getSelectedProduct
  )
  if (!me.data || me.isError) {
    if (me.isError && isApiError(me.error) && me.error.status === 401) {
      return null
    }
    return (
      <PageHeader
        title={VIEW_TITLES['crag-subscription']}
        description='查看订阅套餐和本人历史订单。付款、交付与激活状态分别确认。'
      >
        {!me.isError ? (
          <div aria-busy='true' className='space-y-4'>
            <div className='grid gap-3 sm:grid-cols-2 xl:grid-cols-3'>
              <Skeleton className='h-28 w-full rounded-xl' />
              <Skeleton className='h-28 w-full rounded-xl' />
              <Skeleton className='h-28 w-full rounded-xl' />
            </div>
            <Skeleton className='h-48 w-full rounded-xl' />
          </div>
        ) : (
          <div
            role='alert'
            className='space-y-2 rounded-lg border border-destructive/30 bg-destructive/5 p-4 text-sm text-destructive'
          >
            <p className='font-medium'>加载失败</p>
            <p className='text-destructive/90'>
              {me.error instanceof Error
                ? me.error.message
                : '获取用户信息失败'}
            </p>
            <Button
              type='button'
              variant='outline'
              size='sm'
              onClick={() => void me.refetch?.()}
            >
              重试
            </Button>
          </div>
        )}
      </PageHeader>
    )
  }
  const productSwitcher = (
    <div
      role='tablist'
      aria-label='订阅产品'
      className='inline-flex w-fit items-center gap-1 rounded-lg border bg-muted/40 p-1'
    >
      <Button
        type='button'
        role='tab'
        size='sm'
        aria-selected={product === 'crag-v2'}
        variant={product === 'crag-v2' ? 'default' : 'ghost'}
        onClick={() => setSelectedProduct('crag-v2')}
      >
        Claude CRAG
      </Button>
      <Button
        type='button'
        role='tab'
        size='sm'
        aria-selected={product === 'craggemini'}
        variant={product === 'craggemini' ? 'default' : 'ghost'}
        onClick={() => setSelectedProduct('craggemini')}
      >
        CRAGGemini
      </Button>
    </div>
  )
  if (product === 'craggemini') {
    return (
      <GeminiSubscriptionView
        key={`gemini:${me.data.user}:${me.data.role}`}
        owner={me.data.user}
        isAdmin={isAdmin}
        productSwitcher={productSwitcher}
      />
    )
  }
  return (
    <ShopOrders
      key={`${me.data.user}:${me.data.role}`}
      owner={me.data.user}
      isAdmin={isAdmin}
      host={host.isError ? undefined : host.data}
      productSwitcher={productSwitcher}
      hostDeck={
        isAdmin
          ? (onUpdated) => <HostOverview host={host} onUpdated={onUpdated} />
          : null
      }
      overview={
        isAdmin
          ? (onUpdated, ctx) => (
              <div className='space-y-4'>
                <CragCloudOrdersPanel
                  host={host.isError ? undefined : host.data}
                  channels={ctx.channels}
                  busy={ctx.busy}
                  onRenewOrder={ctx.onRenewOrder}
                  onHostChanged={onUpdated}
                />
                <ArtifactDownload
                  product='crag'
                  variant='card'
                  showVersionPicker
                  hideSubscribeLink
                  refreshSignal={
                    host.isError
                      ? null
                      : `${host.data?.state ?? ''}:${host.data?.revision ?? ''}`
                  }
                />
              </div>
            )
          : null
      }
    />
  )
}

export function CragDevicePurchasePage() {
  return (
    <div className='mx-auto max-w-7xl px-4 py-6 sm:px-6'>
      <ShopOrders device owner='' isAdmin={false} overview={null} />
    </div>
  )
}

function ShopOrders({
  device = false,
  product = 'crag-v2',
  shopApiRoot,
  productSwitcher,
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
  productSwitcher?: ReactNode
  summary?: ReactNode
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
            if (isGemini) {
              void qc.invalidateQueries({
                queryKey: geminiInventoryOptions().queryKey,
              })
              void qc.invalidateQueries({
                queryKey: geminiCragSubscriptionQueryOptions().queryKey,
              })
              void qc.invalidateQueries({
                queryKey: geminiCragOrdersQueryOptions().queryKey,
              })
              void qc.invalidateQueries({ queryKey: ARTIFACT_ACCESS_QUERY_KEY })
              void qc.invalidateQueries({
                queryKey: artifactCatalogQueryKey('craggemini'),
              })
            } else {
              void qc.invalidateQueries({
                queryKey: cragHostStatusQueryOptions().queryKey,
              })
            }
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

  async function run(action: () => Promise<void>, fallback: string) {
    if (operating.current) return
    operating.current = true
    setBusy(true)
    setProblem('')
    setNotice('')
    try {
      await action()
    } catch (error) {
      setProblem(
        isApiError(error) &&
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
                  : isApiError(error) &&
                      error.code === 'shop_activation_disabled'
                    ? '当前实例已暂停自动激活（VM2API_CRAG_SHOP_AUTO_ACTIVATION=0）。请先恢复自动激活配置后再重试原订单。'
                    : isApiError(error) &&
                        /access_pass|coupon|stock|sold_out|inventory|renew|price|amount|cap/.test(
                          error.code ?? ''
                        )
                      ? quoteProblem(error)
                      : fallback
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
        queryKey: cragHostStatusQueryOptions().queryKey,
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
          <label className='grid min-w-0 flex-1 gap-1'>
            交付目标
            <select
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
          {isAdmin && !device ? (
            <GeminiRedeemDialog
              onRedeemed={() => {
                void qc.invalidateQueries({
                  queryKey: geminiInventoryOptions().queryKey,
                })
              }}
            />
          ) : null}
        </div>
      }
    >
      <div className='grid min-w-0 gap-4'>
        {!device && productSwitcher ? (
          <div className='flex flex-wrap items-center justify-between gap-2'>
            {productSwitcher}
            <p className='text-xs text-muted-foreground'>
              {isGemini
                ? 'CRAGGemini 独立订阅 · Google OAuth 授权名额计费'
                : 'Claude CRAG 宿主订阅 · Docker / KVM 槽位共享额度'}
            </p>
          </div>
        ) : null}
        {summary !== undefined ? (
          summary
        ) : isAdmin ? (
          <HostSummary status={host} plans={allPlans} />
        ) : null}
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
            if (!open && !busy) setRecoverOpen(false)
          }}
          title='用订单号找回订单'
          desc='免登录订单按浏览器保存，换浏览器或清除 Cookie 后就看不到了。输入下单时的订单号即可把它取回到这个浏览器，付款和已到账的权益都不受影响。订单号就是这笔订单的凭据——持有它的人就能把订单取到自己的浏览器，请妥善保存、不要外传。'
          confirmText='找回'
          cancelBtnText='返回'
          disabled={!isOrderId(recoverId.trim())}
          isLoading={busy}
          handleConfirm={() => {
            const id = recoverId.trim()
            if (!isOrderId(id)) return
            void run(async () => {
              const recovered = await request<Order>(
                `${root}/orders/${encodeURIComponent(id)}/recover`,
                { method: 'POST', body: '{}' }
              )
              if (recovered.order_id !== id) throw new Error('order mismatch')
              setRecoverOpen(false)
              setRecoverId('')
              refresh((n) => n + 1)
              setNotice('已找回该订单，请在历史订单中核对支付与激活状态。')
            }, '未能找回该订单，请核对订单号后重试。')
          }}
        >
          <Input
            value={recoverId}
            onChange={(event) => setRecoverId(event.target.value)}
            placeholder='订单号，例如 3f8a1c2e-...'
            autoComplete='off'
            spellCheck={false}
            aria-label='订单号'
          />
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
              <Skeleton aria-hidden='true' className='h-24 w-full' />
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
                disabled={busy || !selectedPlan || selectedPlan.remaining === 0}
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
                    刷新订单
                  </Button>
                </div>
              </div>
              {loading && !orders && !ordersFailed ? (
                <Skeleton className='h-12 w-full' />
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
                              {termLabel(order.term, order.sku, order.months)} ·{' '}
                              {planTerms(order)}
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
                            variant='outline'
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
                            {applications[order.order_id]?.state === 'applying'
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
                        applications[order.order_id].state === 'success') ? (
                        <div className='space-y-2' aria-label='本订单应用结果'>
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
                        <div className='space-y-1' aria-label='订单激活状态'>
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
                                    : activationTones[order.activation.state]
                              }
                              variant='pill'
                            />
                            {order.activation.vm_id ? (
                              <span>目标槽位：{order.activation.vm_id}</span>
                            ) : null}
                          </div>
                          {device &&
                          order.activation.state === 'ready_to_apply' ? (
                            <p className='text-muted-foreground'>
                              本机指运行此面板的服务器。应用后额度充入此服务器，再由管理员选择槽位并启用
                              CRAG。
                            </p>
                          ) : order.activation.state === 'needs_attention' ? (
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
                                typeof order.activation.authority_request_id ===
                                  'string' &&
                                isOrderId(order.activation.authority_request_id)
                                  ? order.activation.authority_request_id
                                  : undefined
                              return (
                                <div className='space-y-2'>
                                  <p
                                    role={validErrorCode ? 'alert' : undefined}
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
                                        <span>请求 ID：{validRequestId}</span>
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
                                            updated.order_id !== order.order_id
                                          )
                                            throw new Error('order mismatch')
                                          setOrders((prior) =>
                                            prior?.map((item) =>
                                              item.order_id === updated.order_id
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
                          <Button
                            variant='outline'
                            size='sm'
                            onClick={() =>
                              void run(async () => {
                                await navigator.clipboard.writeText(
                                  claim.redemption_code
                                )
                                setNotice('已复制订阅使用券。')
                              }, '无法访问剪贴板，请手动选中订阅使用券复制。')
                            }
                          >
                            复制订阅使用券
                          </Button>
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
                                    busy || applied.includes(order.order_id)
                                  }
                                  onClick={() =>
                                    void run(async () => {
                                      if (isGemini) {
                                        const status =
                                          await api<GeminiHostStatus>(
                                            `${root}/orders/${encodeURIComponent(order.order_id)}/apply-renewal`,
                                            { method: 'POST', body: '{}' }
                                          )
                                        qc.setQueryData(
                                          geminiCragSubscriptionQueryOptions()
                                            .queryKey,
                                          status
                                        )
                                        await qc.invalidateQueries({
                                          queryKey:
                                            geminiInventoryOptions().queryKey,
                                        })
                                        await qc.invalidateQueries({
                                          queryKey:
                                            geminiCragOrdersQueryOptions()
                                              .queryKey,
                                        })
                                      } else {
                                        const status =
                                          await api<CragHostStatus>(
                                            `${root}/orders/${encodeURIComponent(order.order_id)}/apply-renewal`,
                                            { method: 'POST', body: '{}' }
                                          )
                                        const { queryKey } =
                                          cragHostStatusQueryOptions()
                                        qc.setQueryData(queryKey, status)
                                        await qc.invalidateQueries({ queryKey })
                                      }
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
                              <p className='font-medium'>怎样使用订阅使用券</p>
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
                          · 下单 <SubscriptionTime seconds={order.created_at} />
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
                    disabled={loading || busy || typeof nextOffset !== 'number'}
                    onClick={() => {
                      if (typeof nextOffset === 'number') setOffset(nextOffset)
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
    </PageHeader>
  )
}
