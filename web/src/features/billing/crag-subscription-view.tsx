import { Suspense, lazy, useSyncExternalStore, type ReactNode } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { api, isApiError } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Skeleton } from '@/components/ui/skeleton'
import { Main } from '@/components/layout/main'
import { meQueryOptions } from '@/features/auth/queries'
import { clusterLocalQueryOptions } from '@/features/cluster/queries'
import { GEMINI_INVENTORY_KEY } from '@/features/import/gemini-operations'
import {
  cragCredentialRecoveryFaults,
  cragSubscriptionErrors,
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
  artifactCatalogQueryKey,
} from '@/features/wrap/artifact-download'
import {
  ShopOrders,
  geminiShopRoot,
  shopRoot,
  type ShopContext,
  type ShopProduct,
  type ShopTool,
} from './crag-shop'
import {
  cragShopSlotsQueryOptions,
  cragSlotsSummary,
  geminiSlotsSummary,
} from './crag-shop-slots'

// 折叠区展开后才下载，首屏不带槽位表、工具表单和内核下载。
const CragSlotsPanel = lazy(() => import('./crag-slots-panel'))
const CragShopTools = lazy(() => import('./crag-shop-tools'))

const HOST_POLL_OPTS = {
  refetchInterval: 10_000,
  refetchIntervalInBackground: false,
} as const

const loadingFold = (
  <div role='status' aria-busy='true' aria-label='正在加载'>
    <Skeleton aria-hidden='true' className='h-32 w-full' />
  </div>
)

const kvmSyncLabels: Record<
  NonNullable<CragHostStatus['kvm_sync_pending']>[number]['state'],
  string
> = {
  failed: '同步失败，自动重试中',
  unverified: '待核对',
  blocked: '授权无效，已暂停',
}

function invalidateGeminiOrders(qc: ReturnType<typeof useQueryClient>) {
  return Promise.all([
    qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY }),
    qc.invalidateQueries({
      queryKey: geminiCragOrdersQueryOptions().queryKey,
    }),
  ])
}

function Alert({
  children,
  action,
  secondaryAction,
}: {
  children: ReactNode
  action?: { label: string; onClick: () => void }
  secondaryAction?: { label: string; onClick: () => void }
}) {
  return (
    <div
      role='alert'
      className='flex flex-wrap items-center justify-between gap-x-3 gap-y-2 rounded-lg border border-destructive/30 bg-destructive/5 px-3.5 py-2.5 text-sm text-destructive'
    >
      <div className='min-w-0 flex-1 basis-64'>{children}</div>
      {action || secondaryAction ? (
        <div className='flex flex-wrap items-center gap-2'>
          {action ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='min-h-9 pointer-coarse:min-h-11'
              onClick={action.onClick}
            >
              {action.label}
            </Button>
          ) : null}
          {secondaryAction ? (
            <Button
              type='button'
              size='sm'
              variant='ghost'
              className='min-h-9 pointer-coarse:min-h-11'
              onClick={secondaryAction.onClick}
            >
              {secondaryAction.label}
            </Button>
          ) : null}
        </div>
      ) : null}
    </div>
  )
}

/** 本机订阅异常。正常时什么都不显示，首屏只留选购。 */
function HostAlerts({
  host,
  geminiHost,
  managedContainers = 0,
  onTool,
}: {
  host?: CragHostStatus
  geminiHost?: GeminiHostStatus
  managedContainers?: number
  onTool: (tool: ShopTool) => void
}) {
  const fault = host?.credential_recovery ?? geminiHost?.credential_recovery
  const syncing = host?.state === 'sync_pending' || geminiHost?.sync_pending
  const hasQuota = host
    ? host.state === 'active' || host.state === 'expired'
    : geminiHost
      ? geminiHost.active || geminiHost.revision != null
      : false
  const canAutoRecover =
    !hasQuota && (fault === 'host_id_collision' || fault === 'not_activated')
  return (
    <>
      {managedContainers > 0 ? (
        <Alert>
          检测到本机 Docker 存在 {managedContainers}{' '}
          个由其他主控托管的集群容器：本机当前作为集群节点运行。同一主控下的集群节点会自动共用主控的
          CRAG 额度，请前往主控面板购买、续费或兑换，不要在节点上重复操作。
        </Alert>
      ) : null}
      {fault ? (
        <Alert
          action={
            canAutoRecover
              ? { label: '去取回订阅', onClick: () => onTool('claim') }
              : { label: '去处理', onClick: () => onTool('identity') }
          }
          secondaryAction={
            canAutoRecover
              ? { label: '手动重建标识', onClick: () => onTool('identity') }
              : undefined
          }
        >
          {canAutoRecover
            ? '检测到本机设备标识与其他机器冲突（常见于克隆镜像未重置 /etc/machine-id）。直接点「去取回订阅」输入原订单号或兑换码，系统会自动更换本机标识并完成取回。'
            : (cragCredentialRecoveryFaults[fault] ??
              cragSubscriptionErrors.auth_forbidden)}
        </Alert>
      ) : null}
      {syncing ? (
        <Alert
          action={{
            label: '去继续同步',
            onClick: () => onTool('status'),
          }}
        >
          上次的订阅变更还没同步完。已在运行的不受影响，同步完成后再兑换新码。
        </Alert>
      ) : null}
      {host?.runtime?.host_over_limit === true ? (
        <Alert>
          运行数超过槽位数，只暂停超出的那几个槽。补买槽位后自动恢复。
        </Alert>
      ) : null}
      {host?.kvm_sync_pending?.length ? (
        <Alert>
          <p>
            以下 KVM 槽里的授权还没和本机订阅同步，可能拒绝请求。系统每 15
            秒自动重试。
          </p>
          <ul className='mt-1 space-y-0.5'>
            {host.kvm_sync_pending.map((entry) => (
              <li key={entry.vm_id} className='wrap-anywhere'>
                <code className='font-mono text-xs'>{entry.vm_id}</code>{' '}
                {kvmSyncLabels[entry.state] ?? entry.state}（{entry.code}）
              </li>
            ))}
          </ul>
        </Alert>
      ) : null}
    </>
  )
}

function useHostStatus(enabled: boolean) {
  return useQuery({
    ...cragHostStatusQueryOptions(),
    enabled,
    ...HOST_POLL_OPTS,
  })
}

function useGeminiHostStatus(enabled: boolean) {
  return useQuery({
    ...geminiCragSubscriptionQueryOptions(),
    enabled,
    ...HOST_POLL_OPTS,
  })
}

let selectedProductState: ShopProduct | null = null
const productListeners = new Set<() => void>()

/** 面板用 hash 路由：站内链接的参数在 # 后面，旧书签的在 # 前面，两种都认。 */
function productInHash(): string | null {
  const hash = window.location?.hash ?? ''
  const start = hash.indexOf('?')
  return start < 0
    ? null
    : new URLSearchParams(hash.slice(start)).get('product')
}

function readProductFromUrl(): ShopProduct {
  if (typeof window === 'undefined') return 'crag-v2'
  try {
    const param =
      productInHash() ??
      new URLSearchParams(window.location?.search ?? '').get('product')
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
      const start = url.hash.indexOf('?')
      if (start >= 0) {
        const params = new URLSearchParams(url.hash.slice(start))
        params.delete('product')
        const rest = params.toString()
        url.hash = `${url.hash.slice(0, start)}${rest ? `?${rest}` : ''}`
      }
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
    // 从带参数的站内链接进来时以链接为准，不沿用上次选的产品。
    if (productInHash()) selectedProductState = null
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
  const geminiHost = useGeminiHostStatus(isAdmin && isGemini)
  const localCluster = useQuery({
    ...clusterLocalQueryOptions(),
    enabled: isAdmin && !isGemini,
    refetchInterval: false,
  })

  if (!me.data || me.isError) {
    if (me.isError && isApiError(me.error) && me.error.status === 401) {
      return null
    }
    return (
      <Main>
        <div className='mx-auto w-full max-w-[68rem]'>
          {!me.isError ? (
            <div aria-busy='true' className='space-y-4'>
              <Skeleton className='h-14 w-full rounded-xl' />
              <Skeleton className='h-72 w-full rounded-xl' />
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
        </div>
      </Main>
    )
  }

  const cragHost = host.isError ? undefined : host.data
  const activeGeminiHost = geminiHost.isError ? undefined : geminiHost.data

  const refreshGeminiArtifacts = () => {
    void qc.invalidateQueries({ queryKey: ARTIFACT_ACCESS_QUERY_KEY })
    void qc.invalidateQueries({
      queryKey: artifactCatalogQueryKey('craggemini'),
    })
  }
  const refreshSlots = () =>
    void qc.invalidateQueries({
      queryKey: cragShopSlotsQueryOptions().queryKey,
    })

  return (
    <ShopOrders
      key={`${me.data.user}:${me.data.role}`}
      product={product}
      shopApiRoot={isGemini ? geminiShopRoot : shopRoot}
      onProduct={setSelectedProduct}
      owner={me.data.user}
      isAdmin={isAdmin}
      host={isGemini ? undefined : cragHost}
      onFulfilledActive={() => {
        if (isGemini) {
          void qc.invalidateQueries({
            queryKey: geminiCragSubscriptionQueryOptions().queryKey,
          })
          void invalidateGeminiOrders(qc)
          refreshGeminiArtifacts()
        } else {
          void qc.invalidateQueries({
            queryKey: cragHostStatusQueryOptions().queryKey,
          })
          refreshSlots()
        }
      }}
      onApplyRenewal={async (orderId) => {
        const path = `${isGemini ? geminiShopRoot : shopRoot}/orders/${encodeURIComponent(orderId)}/apply-renewal`
        if (isGemini) {
          const status = await api<GeminiHostStatus>(path, {
            method: 'POST',
            body: '{}',
          })
          qc.setQueryData(geminiCragSubscriptionQueryOptions().queryKey, status)
          await invalidateGeminiOrders(qc)
        } else {
          const status = await api<CragHostStatus>(path, {
            method: 'POST',
            body: '{}',
          })
          const { queryKey } = cragHostStatusQueryOptions()
          qc.setQueryData(queryKey, status)
          await qc.invalidateQueries({ queryKey })
        }
      }}
      alerts={
        isAdmin
          ? (ctx) => (
              <HostAlerts
                host={isGemini ? undefined : cragHost}
                geminiHost={isGemini ? activeGeminiHost : undefined}
                managedContainers={
                  isGemini || localCluster.isError
                    ? 0
                    : (localCluster.data?.docker?.managed_containers ?? 0)
                }
                onTool={ctx.onTool}
              />
            )
          : undefined
      }
      slots={(running) => {
        const summary = !isAdmin
          ? {}
          : isGemini
            ? geminiSlotsSummary(activeGeminiHost)
            : cragSlotsSummary(cragHost, running)
        return {
          summary,
          switchable: running?.cli_node,
          body: (ctx: ShopContext, focusSwitch) => (
            <Suspense fallback={loadingFold}>
              <CragSlotsPanel
                product={product}
                isAdmin={isAdmin}
                host={isGemini ? undefined : cragHost}
                geminiHost={isGemini ? activeGeminiHost : undefined}
                running={summary.running}
                ctx={ctx}
                focusSwitch={focusSwitch}
              />
            </Suspense>
          ),
        }
      }}
      tools={
        isAdmin
          ? (ctx) => (
              <Suspense fallback={loadingFold}>
                <CragShopTools
                  product={product}
                  host={host}
                  geminiHost={geminiHost}
                  ctx={ctx}
                  onHostChanged={() => {
                    ctx.onUpdated()
                    if (isGemini) refreshGeminiArtifacts()
                    else refreshSlots()
                  }}
                />
              </Suspense>
            )
          : undefined
      }
    />
  )
}
