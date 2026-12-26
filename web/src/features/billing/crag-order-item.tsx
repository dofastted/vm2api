import type { ReactNode } from 'react'
import { Link } from '@tanstack/react-router'
import { Check, Copy } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { StatusMark } from '@/components/status-mark'
import { dateTime } from '@/features/vm/crag-runtime-counts'
import {
  describeCragCreditSyncFailure,
  describeCragOrderActivationFailure,
} from '@/features/vm/crag-subscription-errors'
import {
  formatPlanDetails,
  paymentLabels,
  termLabel,
  type CragProduct,
} from './crag-catalog'
import {
  activationDiagnostics,
  automaticOrder,
  canRetryActivation,
  orderTone,
  type ApplicationFeedback,
  type ShopOrder,
} from './crag-order-model'
import { StoreSteps, type StepState } from './crag-store-view'

export function SubscriptionTime({ seconds }: { seconds: number }) {
  const date = new Date(seconds * 1000)
  if (!Number.isFinite(date.getTime())) return <>—</>
  return <time dateTime={date.toISOString()}>{dateTime.format(date)}</time>
}

function planTerms(order: ShopOrder) {
  if (order.amount_minor === null || order.slot_limit === null)
    return '金额与额度待确认'
  const { price, quota } = formatPlanDetails(
    order.amount_minor,
    order.slot_limit
  )
  return `${price} · ${quota}`
}

/** 失败原因、错误码、请求 ID 和下次自动重试时间。 */
function ActivationProblem({
  order,
  isAdmin,
}: {
  order: ShopOrder
  isAdmin: boolean
}) {
  const detail = activationDiagnostics(order)
  if (!detail) return null
  const { code, recovery, requestId, nextRetryAt } = detail
  return (
    <div className='space-y-1'>
      <p
        role={code ? 'alert' : undefined}
        className={
          code ? 'break-words text-destructive' : 'text-muted-foreground'
        }
      >
        {order.activation?.vm_id
          ? describeCragOrderActivationFailure({
              errorCode: code,
              recovery,
              isAdmin,
            })
          : describeCragCreditSyncFailure({ errorCode: code, recovery })}
      </p>
      {nextRetryAt !== undefined ? (
        <p className='text-[13px] text-muted-foreground'>
          {nextRetryAt === null ? (
            '已停止自动重试，请手动重试。'
          ) : (
            <>
              下次自动重试：
              <SubscriptionTime seconds={nextRetryAt} />
            </>
          )}
        </p>
      ) : null}
      {code || requestId ? (
        <p className='flex flex-wrap gap-x-3 gap-y-1 font-mono text-xs text-muted-foreground'>
          {code ? (
            <span>
              错误码：{code}
              {recovery ? ` (${recovery})` : ''}
            </span>
          ) : null}
          {requestId ? <span>请求 ID：{requestId}</span> : null}
        </p>
      ) : null}
    </div>
  )
}

function RetryButton({
  order,
  disabled,
  onRetry,
}: {
  order: ShopOrder
  disabled: boolean
  onRetry: (order: ShopOrder) => void
}) {
  return (
    <Button
      type='button'
      variant='outline'
      size='sm'
      disabled={disabled}
      onClick={() => onRetry(order)}
    >
      {order.activation?.vm_id ? '重试自动激活' : '重试同步'}
    </Button>
  )
}

function applyLabel(feedback?: ApplicationFeedback) {
  if (feedback?.state === 'applying') return '正在应用…'
  if (feedback?.state === 'checking') return '正在核对…'
  return '应用到本机'
}

export type OrderActions = {
  onRetry: (order: ShopOrder) => void
  onApply: (order: ShopOrder, checkOnly?: boolean) => void
}

/** 付款后显示在摘要下方的三步进度。失败时留在原处，可以直接重试。 */
export function OrderLive({
  order,
  product,
  device,
  isAdmin,
  disabled,
  missing,
  feedback,
  actions,
  onDismiss,
  onBuyMore,
}: {
  order: ShopOrder
  product: CragProduct
  device: boolean
  isAdmin: boolean
  disabled: boolean
  /** 还缺槽位的数量；读不到时为 undefined。 */
  missing?: number
  feedback?: ApplicationFeedback
  actions: OrderActions
  onDismiss: () => void
  onBuyMore: () => void
}) {
  const state = order.activation?.state
  const active = state === 'active'
  const problem = activationDiagnostics(order)
  const vmId = order.activation?.vm_id
  const credit: StepState = active ? 'done' : problem ? 'bad' : 'doing'
  const who = product === 'craggemini' ? '个 OAuth 环境' : '个槽'
  const match: StepState = !active
    ? 'todo'
    : device
      ? 'todo'
      : missing
        ? 'warn'
        : vmId || missing === 0
          ? 'done'
          : 'doing'
  return (
    <div role='status' aria-label='激活进度' className='grid gap-3'>
      <StoreSteps
        steps={[
          {
            title: '已收到付款',
            state: 'done',
            text: (
              <>
                {planTerms(order)}
                <span className='block break-all'>订单号 {order.order_id}</span>
              </>
            ),
          },
          {
            title: device ? '额度充入本机' : '额度直充本机',
            state: credit,
            text: active
              ? '额度已到本机。'
              : state === 'ready_to_apply'
                ? '额度已备好，点「应用到本机」完成。'
                : problem
                  ? '没有同步成功，付款和订单都已保留。'
                  : '正在同步额度，关掉页面也会继续。',
          },
          {
            title: '自动匹配在用的槽位',
            state: match,
            text: !active
              ? '等待上一步完成。'
              : vmId
                ? `已激活到 ${vmId}。`
                : device
                  ? '由管理员在面板里查看和启用。'
                  : missing
                    ? `还有 ${missing} ${who}因槽位不足没有匹配。`
                    : missing === 0
                      ? '在用的都已匹配，多出的槽位先留着。'
                      : '后台会自动匹配在用的槽位。',
          },
        ]}
      />
      <div className='text-sm'>
        <ActivationProblem order={order} isAdmin={isAdmin} />
      </div>
      {feedback && !active ? (
        <p
          className={
            feedback.state === 'error'
              ? 'text-sm break-words text-destructive'
              : 'text-sm break-words text-muted-foreground'
          }
        >
          {feedback.text}
        </p>
      ) : null}
      <div className='flex flex-wrap gap-2 empty:hidden'>
        {canRetryActivation(order, { device, isAdmin }) ? (
          <RetryButton
            order={order}
            disabled={disabled}
            onRetry={actions.onRetry}
          />
        ) : null}
        {device && state === 'ready_to_apply' ? (
          <Button
            type='button'
            size='sm'
            disabled={disabled}
            onClick={() => actions.onApply(order)}
          >
            {applyLabel(feedback)}
          </Button>
        ) : null}
        {active && missing && !device ? (
          <Button type='button' size='sm' variant='outline' onClick={onBuyMore}>
            再买 {missing} 个槽位
          </Button>
        ) : null}
        {active ? (
          <Button type='button' size='sm' variant='ghost' onClick={onDismiss}>
            知道了
          </Button>
        ) : null}
      </div>
    </div>
  )
}

export function OrderItem({
  order,
  device,
  isAdmin,
  disabled,
  loading,
  stale,
  feedback,
  claimed,
  copied,
  renewalApplied,
  canApplyRenewal,
  actions,
  onResume,
  onCancel,
  onClaim,
  onCopyClaim,
  onApplyRenewal,
}: {
  order: ShopOrder
  device: boolean
  isAdmin: boolean
  /** 有别的订单操作正在进行。 */
  disabled: boolean
  loading: boolean
  stale: boolean
  feedback?: ApplicationFeedback
  /** 已领取的兑换码。 */
  claimed?: string
  copied?: { ok: boolean }
  renewalApplied: boolean
  canApplyRenewal: boolean
  actions: OrderActions
  onResume: (order: ShopOrder) => void
  onCancel: (order: ShopOrder) => void
  onClaim: (order: ShopOrder) => void
  onCopyClaim: (order: ShopOrder) => void
  onApplyRenewal: (order: ShopOrder) => void
}) {
  const state = order.activation?.state
  const manual = order.status === 'fulfilled' && !automaticOrder(order)
  const renewal = order.sku === 'renewal'
  const showFeedback =
    device && feedback && (state !== 'active' || feedback.state === 'success')
  let hint: ReactNode = null
  if (order.status === 'paid')
    hint = device
      ? '请勿重复支付。交付后可将额度应用到本机。'
      : '额度由后台自动充入本机，不用停留在此页。请勿重复支付。'
  else if (device && state === 'ready_to_apply')
    hint = '本机指运行此面板的服务器。应用后额度充入这台服务器。'
  else if (state === 'activating' || state === 'awaiting_fulfillment')
    hint = '由后台自动激活，不用停留在此页。'
  else if (manual && !device && renewal)
    hint = isAdmin
      ? '续费只能用在下单的这台机器上。应用后到期时间顺延，已匹配的槽位不变。'
      : '请由这台机器的管理员应用续费。'
  else if (manual && !device && !claimed)
    hint =
      '额度由后台自动充入本机。如果这是以前的兑换码订单，可以在这里领取兑换码。'
  return (
    <li className='space-y-2 px-3.5 py-3 text-sm'>
      <div className='flex flex-wrap items-center justify-between gap-x-4 gap-y-2'>
        <div className='min-w-0'>
          <p className='flex flex-wrap items-center gap-x-2 gap-y-1 font-medium tabular-nums'>
            {termLabel(order.term, order.sku, order.months)} ·{' '}
            {planTerms(order)}
            <StatusMark tone={orderTone(order)} variant='pill' />
          </p>
          <p className='mt-0.5 text-[13px] text-muted-foreground'>
            {paymentLabels[order.payment_method]} · 下单{' '}
            <SubscriptionTime seconds={order.created_at} />
            {order.activation?.vm_id
              ? ` · 指定槽位 ${order.activation.vm_id}`
              : ''}
          </p>
          <p className='text-xs break-all text-muted-foreground'>
            订单号 {order.order_id}
          </p>
        </div>
        <div className='flex flex-wrap items-center gap-2'>
          {order.status === 'pending' || order.status === 'reserved' ? (
            <Button
              type='button'
              variant='outline'
              size='sm'
              disabled={disabled || loading || !order.request_id || stale}
              onClick={() => onResume(order)}
            >
              继续支付
            </Button>
          ) : null}
          {order.cancelable ? (
            <Button
              type='button'
              variant='ghost'
              size='sm'
              disabled={disabled || loading}
              onClick={() => onCancel(order)}
            >
              取消订单
            </Button>
          ) : null}
          {canRetryActivation(order, { device, isAdmin }) ? (
            <RetryButton
              order={order}
              disabled={disabled || loading}
              onRetry={actions.onRetry}
            />
          ) : null}
          {device && state === 'ready_to_apply' ? (
            <Button
              type='button'
              size='sm'
              disabled={disabled || loading}
              onClick={() => actions.onApply(order)}
            >
              {applyLabel(feedback)}
            </Button>
          ) : null}
          {manual && renewal && !device && isAdmin ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              disabled={disabled || renewalApplied || !canApplyRenewal}
              onClick={() => onApplyRenewal(order)}
            >
              {renewalApplied ? '已应用续费' : '应用续费到本机'}
            </Button>
          ) : null}
          {(manual || (device && order.status === 'fulfilled')) && !renewal ? (
            <Button
              type='button'
              variant='ghost'
              size='sm'
              disabled={disabled}
              onClick={() => onClaim(order)}
            >
              {device ? '导出迁移凭据' : '领取兑换码'}
            </Button>
          ) : null}
        </div>
      </div>
      <ActivationProblem order={order} isAdmin={isAdmin} />
      {hint ? (
        <p className='text-[13px] text-muted-foreground'>{hint}</p>
      ) : null}
      {showFeedback ? (
        <div className='space-y-2' aria-label='本订单应用结果'>
          <p
            role={feedback.state === 'error' ? 'alert' : 'status'}
            className={
              feedback.state === 'error'
                ? 'break-words text-destructive'
                : 'break-words text-muted-foreground'
            }
          >
            {feedback.text}
          </p>
          {feedback.state === 'error' || feedback.state === 'unconfirmed' ? (
            <div className='flex flex-wrap gap-2'>
              <Button
                type='button'
                size='sm'
                variant='outline'
                disabled={disabled || loading}
                onClick={() => actions.onApply(order, true)}
              >
                核对原订单
              </Button>
              <Button size='sm' variant='outline' asChild>
                <Link to='/crag-subscription'>管理员核对本机订阅</Link>
              </Button>
            </div>
          ) : null}
        </div>
      ) : null}
      {claimed ? (
        <div className='space-y-2'>
          <p className='text-[13px] text-muted-foreground'>
            {device
              ? '请勿公开分享。在新机器的「整机迁移」里填这串凭据，剩余时长照旧带走。'
              : '请勿公开分享。在「高级工具 → 兑换码」里兑换，每个码只能在一台机器上用一次。'}
          </p>
          <code className='block rounded-md bg-muted px-2 py-1 break-all'>
            {claimed}
          </code>
          <div className='flex flex-wrap items-center gap-2'>
            <Button
              type='button'
              variant='outline'
              size='sm'
              onClick={() => onCopyClaim(order)}
            >
              {copied?.ok ? <Check aria-hidden /> : <Copy aria-hidden />}
              复制{device ? '迁移凭据' : '兑换码'}
            </Button>
            {copied ? (
              <span
                role={copied.ok ? 'status' : 'alert'}
                className={
                  copied.ok ? 'text-xs text-ok-3' : 'text-xs text-destructive'
                }
              >
                {copied.ok
                  ? '已复制'
                  : '无法访问剪贴板，请手动选中上方内容复制。'}
              </span>
            ) : null}
          </div>
        </div>
      ) : null}
    </li>
  )
}
