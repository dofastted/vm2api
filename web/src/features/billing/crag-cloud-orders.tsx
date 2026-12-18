import { useId, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { Check, Copy, RefreshCw } from 'lucide-react'
import { api, isApiError } from '@/lib/api'
import { copyText as copyToClipboard } from '@/lib/clipboard'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { GEMINI_INVENTORY_KEY } from '@/features/import/gemini-operations'
import {
  cragHostMigrateErrors,
  cragSubscriptionErrors,
} from '@/features/vm/crag-subscription-errors'
import {
  cragHostOrdersQueryOptions,
  cragHostStatusQueryOptions,
  geminiCragOrdersQueryOptions,
  geminiCragSubscriptionQueryOptions,
  type CragCloudOrder,
  type CragCloudOrdersResponse,
  type CragHostStatus,
  type GeminiHostStatus,
} from '@/features/vm/queries'
import { paymentLabels, yuan, type PaymentMethod } from './crag-plan-content'

const dateTime = new Intl.DateTimeFormat('zh-CN', {
  dateStyle: 'medium',
  timeStyle: 'short',
})

function formatSeconds(seconds?: number | null) {
  if (!seconds) return '—'
  const date = new Date(seconds * 1000)
  return Number.isFinite(date.getTime()) ? dateTime.format(date) : '—'
}

function validHostOrUuid(value: string) {
  const trimmed = value.trim().toLowerCase()
  if (/^[a-f0-9]{64}$/.test(trimmed)) return true
  const flat = trimmed.replace(/-/g, '')
  return /^[a-f0-9]{32}$/.test(flat) && !/^(0{32}|f{32})$/.test(flat)
}

function validMigrationProof(value: string) {
  const trimmed = value.trim()
  return trimmed.startsWith('CRAGR1.')
    ? trimmed.length > 7
    : /^[0-9a-zA-Z_-]{1,64}$/.test(trimmed)
}

function channelLabel(method: string) {
  if (method === 'alipay') return paymentLabels.alipay
  if (method === 'wxpay') return paymentLabels.wxpay
  if (method === 'voucher') return '兑换券'
  return method || '—'
}

function orderEffectiveExpiry(order: CragCloudOrder) {
  return order.grant_expires_at ?? order.expires_at
}

function remainingDaysLabel(expiresAt?: number | null) {
  if (!expiresAt) return ''
  const diff = expiresAt - Math.floor(Date.now() / 1000)
  if (diff <= 0) return ''
  const days = Math.max(1, Math.ceil(diff / 86_400))
  return `剩 ${days} 天`
}

function orderStatusBadge(order: CragCloudOrder) {
  const now = Math.floor(Date.now() / 1000)
  if (order.status === 'revoked')
    return { label: '已吊销', variant: 'destructive' as const, expired: true }
  const expiry = orderEffectiveExpiry(order)
  if (order.active === false || (expiry > 0 && expiry <= now))
    return { label: '已到期', variant: 'secondary' as const, expired: true }
  const days = remainingDaysLabel(expiry)
  return {
    label: days ? `生效中 · ${days}` : '生效中',
    variant: 'default' as const,
    expired: false,
  }
}

type LockedRenewalQuote = {
  sku: string
  months: number
  slot_limit: number | 'unlimited'
  subtotal_minor: number
  discount_minor: number
  amount_minor: number
  renew_order_id?: string
}

export function CragCloudOrdersPanel({
  product = 'crag-v2',
  host,
  hostIdOverride,
  channels,
  busy,
  onRenewOrder,
  onHostChanged,
}: {
  product?: 'crag-v2' | 'craggemini'
  host?: CragHostStatus
  hostIdOverride?: string | null
  channels: readonly PaymentMethod[]
  busy: boolean
  onRenewOrder: (
    orderId: string,
    amountMinor: number,
    method: PaymentMethod
  ) => void
  onHostChanged: () => void
}) {
  const isGemini = product === 'craggemini'
  const qc = useQueryClient()
  const ordersQuery = useQuery({
    queryKey: isGemini
      ? geminiCragOrdersQueryOptions().queryKey
      : cragHostOrdersQueryOptions().queryKey,
    queryFn: ({ signal }) =>
      api<CragCloudOrdersResponse>(
        isGemini
          ? '/api/panel/gemini/crag-subscription/orders?limit=50&offset=0'
          : '/api/panel/crag-subscription/orders?limit=50&offset=0',
        { signal }
      ),
    retry: false,
  })
  const migrateFormId = useId()
  const fromHostInputId = useId()
  const migrateProofInputId = useId()
  const [copiedId, setCopiedId] = useState<string>()
  const [copyFailedId, setCopyFailedId] = useState<string>()
  const [migrateOpen, setMigrateOpen] = useState(false)
  const [fromHostId, setFromHostId] = useState('')
  const [migrateProof, setMigrateProof] = useState('')
  const [migrating, setMigrating] = useState(false)
  const [migrateError, setMigrateError] = useState('')
  const [notice, setNotice] = useState<{ text: string; error?: boolean }>()
  const [renewTarget, setRenewTarget] = useState<CragCloudOrder>()
  const [renewQuote, setRenewQuote] = useState<LockedRenewalQuote>()
  const [renewLoading, setRenewLoading] = useState(false)
  const [renewError, setRenewError] = useState('')

  const hostId = ordersQuery.data?.host_id || hostIdOverride || host?.host_id
  const unitLabel = isGemini ? '授权名额' : '槽位'
  const orders = ordersQuery.data?.orders ?? []
  const vouchers = ordersQuery.data?.vouchers ?? []
  const activeVouchers = vouchers.filter(
    (v) => v.active === true || v.status === 'active'
  ).length
  const orderCodeIds = new Set(
    orders.map((o) => o.code_id).filter((id): id is string => Boolean(id))
  )
  const extraActiveVouchers = vouchers.filter(
    (v) =>
      (v.active === true || v.status === 'active') &&
      !orderCodeIds.has(v.code_id)
  )
  const trimmedFrom = fromHostId.trim()
  const trimmedProof = migrateProof.trim()
  const canMigrate =
    validHostOrUuid(trimmedFrom) &&
    trimmedFrom.toLowerCase() !== hostId &&
    validMigrationProof(trimmedProof)

  async function handleCopyText(id: string, value: string) {
    const ok = await copyToClipboard(value)
    if (ok) {
      setCopyFailedId(undefined)
      setCopiedId(id)
    } else {
      setCopiedId(undefined)
      setCopyFailedId(id)
    }
  }

  async function submitMigration() {
    if (!canMigrate || migrating) return
    setMigrating(true)
    setMigrateError('')
    setNotice(undefined)
    try {
      const result = await api<{
        from_host_id: string
        to_host_id: string
        migrated_vouchers: number
        migrated_orders: number
        status?: CragHostStatus | GeminiHostStatus
      }>(
        isGemini
          ? '/api/panel/gemini/crag-subscription/migrate'
          : '/api/panel/crag-subscription/migrate',
        {
          method: 'POST',
          body: JSON.stringify({
            from_host_id: trimmedFrom,
            proof: trimmedProof,
          }),
        }
      )
      setMigrateOpen(false)
      setFromHostId('')
      setMigrateProof('')
      setMigrateError('')
      if (isGemini) {
        if (result.status) {
          qc.setQueryData(
            geminiCragSubscriptionQueryOptions().queryKey,
            result.status as GeminiHostStatus
          )
        }
        await qc.invalidateQueries({
          queryKey: GEMINI_INVENTORY_KEY,
        })
      } else {
        if (result.status) {
          qc.setQueryData(
            cragHostStatusQueryOptions().queryKey,
            result.status as CragHostStatus
          )
        }
        await Promise.all([
          qc.invalidateQueries({
            queryKey: cragHostStatusQueryOptions().queryKey,
          }),
          qc.invalidateQueries({
            queryKey: cragHostOrdersQueryOptions().queryKey,
          }),
        ])
      }
      onHostChanged()
      setNotice({
        text: `已迁移 ${result.migrated_vouchers} 张兑换券与 ${result.migrated_orders} 笔历史订单到当前宿主机，原宿主机已自动解绑。`,
      })
    } catch (error) {
      setMigrateError(
        (isApiError(error) &&
          (cragHostMigrateErrors[error.code] ||
            cragSubscriptionErrors[error.code] ||
            error.message)) ||
          '迁移失败，请核对原宿主机 ID 后重试。'
      )
    } finally {
      setMigrating(false)
    }
  }

  async function openLockedRenewal(order: CragCloudOrder) {
    setRenewTarget(order)
    setRenewQuote(undefined)
    setRenewError('')
    setRenewLoading(true)
    try {
      const quote = await api<LockedRenewalQuote>(
        isGemini
          ? '/api/panel/gemini/crag-shop/quote'
          : '/api/panel/crag-shop/quote',
        {
          method: 'POST',
          body: JSON.stringify({
            sku: 'renewal',
            renew_order_id: order.order_id,
          }),
          cache: 'no-store',
        }
      )
      setRenewQuote(quote)
    } catch (error) {
      setRenewError(
        isApiError(error) && error.code === 'shop_renewal_unavailable'
          ? '该订单当前无法锁定原价续费，请刷新历史订单核对状态。'
          : '获取原价续费报价失败，请稍后重试。'
      )
    } finally {
      setRenewLoading(false)
    }
  }

  return (
    <section
      id='crag-atomic-orders'
      tabIndex={-1}
      aria-labelledby='crag-cloud-ledger-heading'
      className='scroll-mt-20 space-y-3 rounded-xl border bg-card p-3.5 focus-visible:outline-2 focus-visible:outline-offset-4 focus-visible:outline-ring sm:p-4'
    >
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <div className='min-w-0'>
          <h2 id='crag-cloud-ledger-heading' className='text-sm font-semibold'>
            {isGemini
              ? 'CRAGGemini 原子订单与宿主机身份'
              : '原子订单与宿主机身份'}
          </h2>
          <p className='mt-0.5 text-xs text-muted-foreground'>
            每笔购买与兑换券独立按 30
            天周期计时，有效期内可按原价/券价一键续费；超过 30
            天已到期订单不支持续费。
          </p>
        </div>
        <div className='flex flex-wrap items-center gap-1.5'>
          <Button
            type='button'
            size='sm'
            variant='destructive-outline'
            className='h-8 text-xs'
            disabled={busy || migrating}
            onClick={() => {
              setFromHostId('')
              setMigrateProof('')
              setMigrateError('')
              setMigrateOpen(true)
            }}
          >
            迁移宿主机 ID
          </Button>
          <Button
            type='button'
            size='sm'
            variant='ghost'
            className='h-8 text-xs'
            loading={ordersQuery.isFetching}
            disabled={ordersQuery.isFetching || migrating}
            onClick={() => void ordersQuery.refetch()}
          >
            <RefreshCw className='size-3.5' aria-hidden='true' />
            刷新云端记录
          </Button>
        </div>
      </div>

      {hostId ? (
        <div className='flex flex-wrap items-center justify-between gap-x-3 gap-y-1 rounded-lg border border-border/70 bg-muted/25 px-3 py-1.5 text-xs'>
          <div className='flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5'>
            <span className='font-medium text-muted-foreground'>
              当前宿主机 ID
            </span>
            <code className='min-w-0 font-mono text-[11px] break-all select-all'>
              {hostId}
            </code>
            <Button
              type='button'
              size='sm'
              variant='ghost'
              aria-label={`复制宿主机 ID ${hostId}`}
              className='h-6 px-1.5 text-[11px]'
              onClick={() => void handleCopyText('host_id', hostId)}
            >
              {copiedId === 'host_id' ? (
                <Check className='size-3' aria-hidden='true' />
              ) : (
                <Copy className='size-3' aria-hidden='true' />
              )}
              {copyFailedId === 'host_id'
                ? '复制失败'
                : copiedId === 'host_id'
                  ? '已复制'
                  : '复制'}
            </Button>
          </div>
          {vouchers.length > 0 ? (
            <span className='text-[11px] text-muted-foreground tabular-nums'>
              已绑定兑换券 {activeVouchers} 张有效 / 共 {vouchers.length} 张
            </span>
          ) : null}
        </div>
      ) : null}

      {notice ? (
        <p
          role={notice.error ? 'alert' : 'status'}
          className={notice.error ? 'text-xs text-destructive' : 'text-xs'}
        >
          {notice.text}
        </p>
      ) : null}

      {ordersQuery.isError ? (
        <p className='text-xs text-muted-foreground'>
          暂时无法读取云端历史订单，请点击「刷新云端记录」重试。
        </p>
      ) : orders.length === 0 && extraActiveVouchers.length === 0 ? (
        <p className='rounded-lg border border-dashed bg-muted/15 px-3 py-3 text-xs leading-relaxed text-muted-foreground'>
          当前宿主机暂无云端订阅订单记录。购买付款或兑换券到账后将自动按每笔 30
          天周期记录金额、槽位与有效期；若从旧服务器换机，可点右上角「迁移宿主机
          ID」一键迁入。
        </p>
      ) : (
        <ul className='divide-y rounded-lg border border-border/80'>
          {orders.map((order) => {
            const badge = orderStatusBadge(order)
            const slotText =
              order.slot_limit === 'unlimited'
                ? `不限${unitLabel}`
                : `${order.slot_limit} ${unitLabel}`
            const isAccessPassOrder = order.order_kind === 'access_pass'
            const isVoucherOrder = order.payment_method === 'voucher'
            const renewalAmount =
              order.renewal_amount_minor ??
              (isAccessPassOrder
                ? 0
                : order.access_pass_amount_minor &&
                    order.access_pass_amount_minor > 0
                  ? Math.max(
                      0,
                      order.subtotal_minor - order.access_pass_amount_minor
                    )
                  : order.amount_minor)
            const canRenewThis =
              !isAccessPassOrder &&
              !badge.expired &&
              order.renewable !== false &&
              order.status !== 'revoked' &&
              renewalAmount > 0 &&
              channels.length > 0
            return (
              <li
                key={order.order_id}
                className='px-3.5 py-2.5 text-sm transition-colors hover:bg-muted/25'
              >
                <div className='flex flex-wrap items-center justify-between gap-2'>
                  <div className='min-w-0 space-y-1'>
                    <div className='flex flex-wrap items-center gap-1.5'>
                      <Badge
                        variant={
                          order.order_kind === 'renewal'
                            ? 'secondary'
                            : 'outline'
                        }
                        className='text-[11px]'
                      >
                        {order.order_kind === 'renewal'
                          ? '原价续费'
                          : isAccessPassOrder
                            ? '一次性使用权'
                            : isVoucherOrder
                              ? '兑换券'
                              : '新购'}
                      </Badge>
                      <span className='font-semibold tabular-nums'>
                        {yuan(order.amount_minor)}
                      </span>
                      <span className='text-xs text-muted-foreground tabular-nums'>
                        {isAccessPassOrder
                          ? `· 赠送 ${slotText}（30 天免费，不计续费）`
                          : `· ${slotText} · ${order.months * 30} 天（${order.months} 期）`}
                      </span>
                      <Badge variant={badge.variant} className='text-[11px]'>
                        {badge.label}
                      </Badge>
                    </div>
                    {!isAccessPassOrder &&
                    order.access_pass_amount_minor &&
                    order.access_pass_amount_minor > 0 ? (
                      <p className='text-[11px] text-muted-foreground'>
                        含一次性使用权 {yuan(order.access_pass_amount_minor)}
                        （赠送槽位不计费；续费仅按扩展槽位原价{' '}
                        {yuan(renewalAmount)} 计算）
                      </p>
                    ) : null}
                    <div className='flex flex-wrap items-center gap-x-2.5 gap-y-0.5 text-[11px] text-muted-foreground tabular-nums'>
                      <span>
                        套餐 {order.sku} · {channelLabel(order.payment_method)}{' '}
                        · {isVoucherOrder ? '兑换' : '付款'}{' '}
                        {formatSeconds(order.paid_at)} · 有效期至{' '}
                        {formatSeconds(orderEffectiveExpiry(order))}
                      </span>
                      <span className='inline-flex items-center gap-1'>
                        <span className='font-mono break-all select-all'>
                          订单号 {order.order_id}
                        </span>
                        <Button
                          type='button'
                          size='sm'
                          variant='ghost'
                          aria-label={`复制订单号 ${order.order_id}`}
                          className='h-6 px-1.5 text-[11px]'
                          onClick={() =>
                            void handleCopyText(order.order_id, order.order_id)
                          }
                        >
                          {copiedId === order.order_id ? (
                            <Check className='size-3' aria-hidden='true' />
                          ) : (
                            <Copy className='size-3' aria-hidden='true' />
                          )}
                          {copyFailedId === order.order_id
                            ? '复制失败'
                            : copiedId === order.order_id
                              ? '已复制'
                              : '复制'}
                        </Button>
                      </span>
                      {order.renewed_from_order_id ? (
                        <span className='font-mono'>
                          续费来源 {order.renewed_from_order_id.slice(0, 8)}…
                        </span>
                      ) : null}
                    </div>
                  </div>
                  {canRenewThis ? (
                    <Button
                      type='button'
                      size='sm'
                      variant='outline'
                      className='h-8 shrink-0 text-xs tabular-nums'
                      disabled={busy || migrating}
                      onClick={() => void openLockedRenewal(order)}
                    >
                      {isVoucherOrder
                        ? `按券价续费 (${yuan(renewalAmount)})`
                        : `一键原价续费 (${yuan(renewalAmount)})`}
                    </Button>
                  ) : !isAccessPassOrder && badge.expired ? (
                    <span className='shrink-0 text-[11px] text-muted-foreground'>
                      已过期（不可续费）
                    </span>
                  ) : null}
                </div>
              </li>
            )
          })}
          {extraActiveVouchers.map((v) => {
            const slotText =
              v.slot_limit === 'unlimited'
                ? `不限${unitLabel}`
                : `${v.slot_limit} ${unitLabel}`
            const isBonus =
              v.label === 'access_pass_bonus' || v.sku === 'access_pass'
            const days = remainingDaysLabel(v.expires_at)
            return (
              <li
                key={`voucher-${v.code_id}`}
                className='px-3.5 py-2.5 text-sm transition-colors hover:bg-muted/25'
              >
                <div className='flex flex-wrap items-center justify-between gap-2'>
                  <div className='min-w-0 space-y-0.5'>
                    <div className='flex flex-wrap items-center gap-1.5'>
                      <Badge variant='outline' className='text-[11px]'>
                        {isBonus ? '赠席额度' : '特权兑换券'}
                      </Badge>
                      <span className='text-xs font-medium tabular-nums'>
                        {slotText}
                        {v.duration_days
                          ? ` · ${v.duration_days} 天`
                          : v.months
                            ? ` · ${v.months * 30} 天`
                            : ''}
                      </span>
                      <Badge variant='default' className='text-[11px]'>
                        {days ? `生效中 · ${days}` : '生效中'}
                      </Badge>
                    </div>
                    <p className='text-[11px] text-muted-foreground tabular-nums'>
                      有效期至 {formatSeconds(v.expires_at)} · 凭据 ID{' '}
                      <span className='font-mono'>{v.code_id}</span>
                    </p>
                  </div>
                  <span className='shrink-0 text-[11px] text-muted-foreground'>
                    {isBonus ? '赠送额度不计续费' : '不计续费'}
                  </span>
                </div>
              </li>
            )
          })}
        </ul>
      )}

      <ConfirmDialog
        open={migrateOpen}
        onOpenChange={(open) => {
          if (!open && !migrating) {
            setMigrateOpen(false)
            setMigrateError('')
          }
        }}
        destructive
        isLoading={migrating}
        disabled={!canMigrate}
        title='迁移宿主机 ID'
        confirmText='一键迁移到本机'
        cancelBtnText='取消'
        form={migrateFormId}
        desc={
          <div className='space-y-2 text-sm'>
            <p>
              粘贴<strong>原宿主机 ID（64 位十六进制）或设备 UUID</strong>
              ，并填写原宿主机下任一<strong>历史订单号或原兑换码</strong>
              作为归属验证，即可将全部使用权、有效槽位与兑换券、剩余有效期及云端历史订单一键迁移到当前宿主机。
            </p>
            <p className='text-muted-foreground'>
              迁移后原宿主机自动解绑，本机立即接管权益，无冷却期限制。
            </p>
          </div>
        }
      >
        <form
          id={migrateFormId}
          autoComplete='off'
          className='space-y-3'
          onSubmit={(event) => {
            event.preventDefault()
            void submitMigration()
          }}
        >
          <div className='space-y-1.5'>
            <Label htmlFor={fromHostInputId}>原宿主机 ID</Label>
            <Input
              id={fromHostInputId}
              value={fromHostId}
              onChange={(event) => {
                setFromHostId(event.target.value)
                if (migrateError) setMigrateError('')
              }}
              placeholder='原宿主机 ID（64 位十六进制）或设备 UUID'
              autoComplete='off'
              spellCheck={false}
              aria-invalid={Boolean(migrateError)}
              aria-describedby={
                migrateError ? `${migrateFormId}-error` : undefined
              }
            />
          </div>
          <div className='space-y-1.5'>
            <Label htmlFor={migrateProofInputId}>归属验证凭证</Label>
            <Input
              id={migrateProofInputId}
              value={migrateProof}
              onChange={(event) => {
                setMigrateProof(event.target.value)
                if (migrateError) setMigrateError('')
              }}
              placeholder='归属验证：原宿主机任一订单号或 CRAGR1 兑换码'
              autoComplete='off'
              spellCheck={false}
              aria-invalid={Boolean(migrateError)}
              aria-describedby={
                migrateError ? `${migrateFormId}-error` : undefined
              }
            />
          </div>
          {migrateError ? (
            <p
              id={`${migrateFormId}-error`}
              role='alert'
              className='text-xs text-destructive'
            >
              {migrateError}
            </p>
          ) : null}
        </form>
      </ConfirmDialog>

      <Dialog
        open={!!renewTarget}
        onOpenChange={(open) => {
          if (!open && !busy && !renewLoading) {
            setRenewTarget(undefined)
            setRenewQuote(undefined)
            setRenewError('')
          }
        }}
      >
        <DialogContent
          showCloseButton={!busy && !renewLoading}
          onEscapeKeyDown={(event) => {
            if (busy || renewLoading) event.preventDefault()
          }}
          onPointerDownOutside={(event) => {
            if (busy || renewLoading) event.preventDefault()
          }}
        >
          <DialogHeader>
            <DialogTitle>一键原价续费</DialogTitle>
            <DialogDescription>
              按原订单购买时的实付价格锁定续费，不受后续套餐涨价或下架影响；仅顺延该订单有效期，不额外增加槽位。
            </DialogDescription>
          </DialogHeader>
          {renewTarget ? (
            <div className='space-y-2 text-sm'>
              <dl className='grid grid-cols-[auto_1fr] gap-x-3 gap-y-1 rounded-md border bg-muted/30 p-2.5 text-xs tabular-nums'>
                <dt className='text-muted-foreground'>原订单号</dt>
                <dd className='font-mono break-all'>{renewTarget.order_id}</dd>
                <dt className='text-muted-foreground'>锁定价格</dt>
                <dd className='font-semibold'>
                  {renewQuote
                    ? yuan(renewQuote.amount_minor)
                    : yuan(renewTarget.amount_minor)}
                </dd>
                <dt className='text-muted-foreground'>延长时长</dt>
                <dd>{renewQuote?.months ?? renewTarget.months} 个月</dd>
                <dt className='text-muted-foreground'>当前到期</dt>
                <dd>{formatSeconds(orderEffectiveExpiry(renewTarget))}</dd>
              </dl>
              {renewLoading ? (
                <p role='status' className='text-xs text-muted-foreground'>
                  正在向授权服务确认原价锁单…
                </p>
              ) : renewError ? (
                <p role='alert' className='text-xs text-destructive'>
                  {renewError}
                </p>
              ) : null}
            </div>
          ) : null}
          <DialogFooter className='flex-wrap gap-2'>
            <Button
              type='button'
              size='sm'
              variant='outline'
              disabled={busy || renewLoading}
              onClick={() => {
                setRenewTarget(undefined)
                setRenewQuote(undefined)
                setRenewError('')
              }}
            >
              关闭
            </Button>
            {renewTarget && renewQuote
              ? channels.map((channel, index) => (
                  <Button
                    key={channel}
                    type='button'
                    size='sm'
                    variant={index === 0 ? 'default' : 'outline'}
                    disabled={busy || renewLoading}
                    onClick={() => {
                      const targetId = renewTarget.order_id
                      const lockedPrice = renewQuote.amount_minor
                      setRenewTarget(undefined)
                      setRenewQuote(undefined)
                      onRenewOrder(targetId, lockedPrice, channel)
                    }}
                  >
                    {paymentLabels[channel]} · {yuan(renewQuote.amount_minor)}
                  </Button>
                ))
              : null}
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </section>
  )
}
