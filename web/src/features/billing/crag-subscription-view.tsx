import {
  Suspense,
  lazy,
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
import { RefreshCw } from 'lucide-react'
import { IconTelegram } from '@/assets/brand-icons'
import { api, isApiError } from '@/lib/api'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Skeleton } from '@/components/ui/skeleton'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { PageHeader } from '@/components/page-header'
import { meQueryOptions } from '@/features/auth/queries'
import { GEMINI_INVENTORY_KEY } from '@/features/import/gemini-operations'
import {
  cragCredentialRecoveryFaults,
  cragSubscriptionErrors,
} from '@/features/vm/crag-subscription-errors'
import {
  cragHostStatusQueryOptions,
  type CragHostStatus,
} from '@/features/vm/queries'
import { ArtifactDownload } from '@/features/wrap/artifact-download'
import type { CragPlan } from './crag-catalog'
import { CragCloudOrdersPanel } from './crag-cloud-orders'
import {
  ShopOrders,
  SubscriptionTime,
  hostRedemptionError,
  hostRoot,
  quotaLabel,
  shopRoot,
  type ShopProduct,
} from './crag-shop'
import { GeminiRedeemDialog } from './gemini-redeem-dialog'

const LazyGeminiSubscriptionView = lazy(() =>
  import('./crag-gemini-subscription-view').then((mod) => ({
    default: mod.GeminiSubscriptionView,
  }))
)

const cragHostStatusLabels: Record<CragHostStatus['state'], string> = {
  unavailable: '暂不可用',
  unredeemed: '尚未兑换',
  active: '订阅有效',
  expired: '已到期',
  sync_pending: '等待同步',
}

const cragHostStatusVariant: Record<
  CragHostStatus['state'],
  'default' | 'secondary' | 'destructive' | 'outline'
> = {
  unavailable: 'outline',
  unredeemed: 'secondary',
  active: 'default',
  expired: 'destructive',
  sync_pending: 'secondary',
}

function showSection(id: string) {
  const section = document.getElementById(id)
  section?.focus({ preventScroll: true })
  section?.scrollIntoView({ block: 'start' })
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
  const fields: Array<[string, ReactNode]> = [
    [
      '订阅状态',
      <Badge variant={status ? cragHostStatusVariant[status.state] : 'outline'}>
        {status ? cragHostStatusLabels[status.state] : '状态待核对'}
      </Badge>,
    ],
    ['订阅套餐', planName],
    ['使用中的槽位', status?.runtime?.host_running_vms ?? '待核对'],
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
  const [confirmRebuild, setConfirmRebuild] = useState(false)
  const [rebuildError, setRebuildError] = useState('')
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
        await qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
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
            await qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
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
    setRebuildError('')
    setNotice(undefined)
    const { queryKey } = cragHostStatusQueryOptions()
    try {
      const next = await api<CragHostStatus>(`${hostRoot}/rebuild-identity`, {
        method: 'POST',
        body: '{}',
      })
      qc.setQueryData(queryKey, next)
      setConfirmRebuild(false)
      setRebuildError('')
      setNotice({
        text: '已为本机重建设备标识。请重新提交原兑换码或使用原订单号迁移恢复订阅。',
      })
      onUpdated()
    } catch (error) {
      setRebuildError(hostRedemptionError(error))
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
            disabled={!!action}
            loading={host.isFetching}
            onClick={() => void host.refetch()}
          >
            <RefreshCw className='size-3.5' aria-hidden='true' />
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
              variant='destructive-outline'
              size='sm'
              className='h-7 shrink-0 text-xs'
              disabled={host.isFetching || !!action}
              onClick={() => {
                setRebuildError('')
                setConfirmRebuild(true)
              }}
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
            <label
              htmlFor='crag-host-redeem-code'
              className='grid min-w-0 flex-1 gap-1 text-xs font-medium'
            >
              <span>订阅使用券</span>
              <Input
                id='crag-host-redeem-code'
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
      <ConfirmDialog
        open={confirmRebuild}
        onOpenChange={(open) => {
          if (!action) {
            setConfirmRebuild(open)
            if (!open) setRebuildError('')
          }
        }}
        title='重建本机设备标识？'
        desc='将重新生成本机标识并刷新授权凭证。重建后需要重新提交原兑换码或使用原订单号恢复订阅。'
        confirmText='重建设备标识'
        cancelBtnText='取消'
        destructive
        isLoading={action === 'rebuild-identity'}
        handleConfirm={() => void rebuildIdentity()}
      >
        {rebuildError ? (
          <p role='alert' className='text-xs text-destructive'>
            {rebuildError}
          </p>
        ) : null}
      </ConfirmDialog>
    </section>
  )
}

function useHostStatus(enabled: boolean) {
  return useQuery({
    ...cragHostStatusQueryOptions(),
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

export function CragSubscriptionPage() {
  const qc = useQueryClient()
  const me = useQuery(meQueryOptions())
  const product = useSyncExternalStore(
    subscribeSelectedProduct,
    getSelectedProduct,
    getSelectedProduct
  )
  const isGemini = product === 'craggemini'
  const isAdmin = me.data?.role === 'admin' && !me.isError
  const host = useHostStatus(isAdmin && !isGemini)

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

  return (
    <PageHeader
      title={isGemini ? 'CRAGGemini 订阅' : VIEW_TITLES['crag-subscription']}
      description={
        isGemini
          ? '购买或续费 CRAGGemini 宿主机订阅，付款后自动到账并支持云端历史订单与原价续费。'
          : '查看订阅套餐和本人历史订单。付款、交付与激活状态分别确认。'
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
          {isAdmin ? (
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
              <Link to='/crag-purchase'>免登录购买到本机</Link>
            </Button>
          ) : null}
          {isAdmin ? (
            <GeminiRedeemDialog
              onRedeemed={() => {
                void qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
              }}
            />
          ) : null}
        </div>
      }
    >
      <Tabs
        value={product}
        onValueChange={(value) => {
          if (value === 'crag-v2' || value === 'craggemini') {
            setSelectedProduct(value)
          }
        }}
      >
        <div className='flex flex-wrap items-center justify-between gap-2'>
          <TabsList aria-label='订阅产品'>
            <TabsTrigger value='crag-v2'>Claude CRAG</TabsTrigger>
            <TabsTrigger value='craggemini'>CRAGGemini</TabsTrigger>
          </TabsList>
          <p className='text-xs text-muted-foreground'>
            {isGemini
              ? 'CRAGGemini 独立订阅 · Google OAuth 授权名额计费'
              : 'Claude CRAG 宿主订阅 · Docker / KVM 槽位共享额度'}
          </p>
        </div>
        <TabsContent
          value='crag-v2'
          forceMount
          className='mt-0 grid min-w-0 gap-4 data-[state=inactive]:hidden'
        >
          {!isGemini ? (
            <ShopOrders
              embedded
              key={`${me.data.user}:${me.data.role}`}
              owner={me.data.user}
              isAdmin={isAdmin}
              host={host.isError ? undefined : host.data}
              onFulfilledActive={() => {
                void qc.invalidateQueries({
                  queryKey: cragHostStatusQueryOptions().queryKey,
                })
              }}
              onApplyRenewal={async (orderId) => {
                const status = await api<CragHostStatus>(
                  `${shopRoot}/orders/${encodeURIComponent(orderId)}/apply-renewal`,
                  { method: 'POST', body: '{}' }
                )
                const { queryKey } = cragHostStatusQueryOptions()
                qc.setQueryData(queryKey, status)
                await qc.invalidateQueries({ queryKey })
              }}
              summary={
                isAdmin
                  ? (allPlans) => (
                      <HostSummary
                        status={host.isError ? undefined : host.data}
                        plans={allPlans}
                      />
                    )
                  : null
              }
              hostDeck={
                isAdmin
                  ? (onUpdated) => (
                      <HostOverview host={host} onUpdated={onUpdated} />
                    )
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
          ) : null}
        </TabsContent>
        <TabsContent
          value='craggemini'
          forceMount
          className='mt-0 grid min-w-0 gap-4 data-[state=inactive]:hidden'
        >
          {isGemini ? (
            <Suspense
              fallback={
                <div
                  role='status'
                  aria-busy='true'
                  aria-label='正在加载 CRAGGemini 订阅'
                  className='space-y-4'
                >
                  <Skeleton
                    className='h-28 w-full rounded-xl'
                    aria-hidden='true'
                  />
                  <Skeleton
                    className='h-48 w-full rounded-xl'
                    aria-hidden='true'
                  />
                </div>
              }
            >
              <LazyGeminiSubscriptionView
                key={`gemini:${me.data.user}:${me.data.role}`}
                owner={me.data.user}
                isAdmin={isAdmin}
              />
            </Suspense>
          ) : null}
        </TabsContent>
      </Tabs>
    </PageHeader>
  )
}
