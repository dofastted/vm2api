import { useRef, useState, type ReactNode } from 'react'
import {
  useQuery,
  useQueryClient,
  type UseQueryResult,
} from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { RefreshCw } from 'lucide-react'
import { api, isApiError } from '@/lib/api'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { GEMINI_INVENTORY_KEY } from '@/features/import/gemini-operations'
import {
  geminiCragOrdersQueryOptions,
  geminiCragSubscriptionQueryOptions,
  type GeminiHostStatus,
} from '@/features/vm/queries'
import {
  ARTIFACT_ACCESS_QUERY_KEY,
  ArtifactDownload,
  artifactCatalogQueryKey,
} from '@/features/wrap/artifact-download'
import { CragCloudOrdersPanel } from './crag-cloud-orders'
import {
  ShopOrders,
  SubscriptionTime,
  geminiHostRoot,
  geminiShopRoot,
  quotaLabel,
} from './crag-shop'

function useGeminiHostStatus(enabled: boolean) {
  return useQuery({
    ...geminiCragSubscriptionQueryOptions(),
    enabled,
    refetchInterval: 10_000,
    refetchIntervalInBackground: false,
  })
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
  const [confirmRebuild, setConfirmRebuild] = useState(false)
  const [rebuildError, setRebuildError] = useState('')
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
      await qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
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
    setRebuildError('')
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
      await qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
      await qc.invalidateQueries({
        queryKey: geminiCragOrdersQueryOptions().queryKey,
      })
      setConfirmRebuild(false)
      setRebuildError('')
      onUpdated()
      setNotice({
        text: '已为本机重建 CRAGGemini 设备标识。请重新提交原兑换码或使用原订单号取回订阅。',
      })
    } catch (error) {
      setRebuildError(
        isApiError(error) ? error.message : '重建设备标识失败，请稍后重试。'
      )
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
      await qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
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
      await qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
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
          disabled={!!action && action !== 'sync'}
          loading={host.isFetching || action === 'sync'}
          onClick={() => void syncHost()}
        >
          <RefreshCw className='size-3.5' aria-hidden='true' />
          刷新并同步订阅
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
            <label
              htmlFor='gemini-host-redeem-code'
              className='grid min-w-0 flex-1 gap-1 text-xs font-medium'
            >
              <span>CRAGGemini 兑换码</span>
              <Input
                id='gemini-host-redeem-code'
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
            <label
              htmlFor='gemini-host-claim-order-id'
              className='grid min-w-0 flex-1 gap-1 text-xs font-medium'
            >
              <span>换机凭订单号取回订阅</span>
              <Input
                id='gemini-host-claim-order-id'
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

      <ConfirmDialog
        open={confirmRebuild}
        onOpenChange={(open) => {
          if (!action) {
            setConfirmRebuild(open)
            if (!open) setRebuildError('')
          }
        }}
        title='重建 CRAGGemini 设备标识？'
        desc='将重新生成本机 CRAGGemini 设备标识并刷新凭证。重建后请重新提交原兑换码或凭原订单号取回订阅。'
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

export function GeminiSubscriptionView({
  owner,
  isAdmin,
}: {
  owner: string
  isAdmin: boolean
}) {
  const qc = useQueryClient()
  const geminiHost = useGeminiHostStatus(isAdmin)
  const refreshArtifacts = () => {
    void qc.invalidateQueries({ queryKey: ARTIFACT_ACCESS_QUERY_KEY })
    void qc.invalidateQueries({
      queryKey: artifactCatalogQueryKey('craggemini'),
    })
  }
  const invalidateFulfilled = () => {
    void qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
    void qc.invalidateQueries({
      queryKey: geminiCragSubscriptionQueryOptions().queryKey,
    })
    void qc.invalidateQueries({
      queryKey: geminiCragOrdersQueryOptions().queryKey,
    })
    refreshArtifacts()
  }
  return (
    <ShopOrders
      embedded
      product='craggemini'
      shopApiRoot={geminiShopRoot}
      owner={owner}
      isAdmin={isAdmin}
      onFulfilledActive={invalidateFulfilled}
      onApplyRenewal={async (orderId) => {
        const status = await api<GeminiHostStatus>(
          `${geminiShopRoot}/orders/${encodeURIComponent(orderId)}/apply-renewal`,
          { method: 'POST', body: '{}' }
        )
        qc.setQueryData(geminiCragSubscriptionQueryOptions().queryKey, status)
        await qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
        await qc.invalidateQueries({
          queryKey: geminiCragOrdersQueryOptions().queryKey,
        })
      }}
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
