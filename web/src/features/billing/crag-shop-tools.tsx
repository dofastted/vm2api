import { useRef, useState, type FormEvent, type ReactNode } from 'react'
import { useQueryClient, type UseQueryResult } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { ChevronDown, RefreshCw } from 'lucide-react'
import { api, isApiError } from '@/lib/api'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import { Input } from '@/components/ui/input'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { GEMINI_INVENTORY_KEY } from '@/features/import/gemini-operations'
import {
  cragHostStatusLabels,
  cragHostStatusVariant,
} from '@/features/vm/crag-runtime-counts'
import {
  classifyRecoveryInput,
  cragCredentialRecoveryFaults,
  cragSubscriptionErrors,
  describeRebuildIdentityFailureDetail,
  describeRecoveryError,
  type FriendlyErrorDetail,
} from '@/features/vm/crag-subscription-errors'
import {
  cragHostOrdersQueryOptions,
  cragHostStatusQueryOptions,
  geminiCragOrdersQueryOptions,
  geminiCragSubscriptionQueryOptions,
  type CragCloudOrdersResponse,
  type CragHostStatus,
  type GeminiHostStatus,
} from '@/features/vm/queries'
import { ArtifactDownload } from '@/features/wrap/artifact-download'
import { CragCloudOrdersPanel } from './crag-cloud-orders'
import { join } from './crag-layout'
import { SubscriptionTime } from './crag-order-item'
import type { ShopOrder } from './crag-order-model'
import {
  geminiHostRoot,
  hostRoot,
  quotaLabel,
  type ShopContext,
  type ShopProduct,
  type ShopTool,
} from './crag-shop'

type AdvancedTool = Exclude<ShopTool, 'voucher' | 'claim'>

const advancedToolGroups: ReadonlyArray<
  readonly [string, ReadonlyArray<readonly [AdvancedTool, string, string]>]
> = [
  [
    '续费与迁移',
    [
      ['renew', '原价续费', '沿用原订单价格'],
      ['migrate', '整机迁移', '额度和订单整体搬过来'],
      ['device', '免登录订单', '并入本机，或导出凭据'],
    ],
  ],
  [
    '本机与维护',
    [
      ['status', '授权与内核文件', '状态、下载、诊断信息'],
      ['reclaim', '旧内核升级回收', '让删除的槽让出槽位'],
      ['identity', '重建本机标识', '手动更换本机设备标识'],
      ['unbind', '整机解绑', '释放这台机器的全部槽位'],
    ],
  ],
]

const isAdvancedTool = (tool?: ShopTool): tool is AdvancedTool =>
  Boolean(tool && tool !== 'voucher' && tool !== 'claim')

const advancedToolName = (tool: AdvancedTool) =>
  advancedToolGroups
    .flatMap(([, items]) => items)
    .find(([key]) => key === tool)?.[1] ?? ''

type Notice = {
  text: string
  error?: true
  details?: FriendlyErrorDetail
  action?: { label: string; onClick: () => void }
}

function ErrorTechDetails({ details }: { details?: FriendlyErrorDetail }) {
  if (
    !details ||
    (!details.code && !details.status && !details.requestId && !details.detail)
  ) {
    return null
  }
  return (
    <details className='mt-2 text-xs text-muted-foreground'>
      <summary className='cursor-pointer select-none hover:text-foreground'>
        查看错误详情
      </summary>
      <dl className='mt-1.5 grid gap-0.5 rounded bg-muted/60 px-2.5 py-2 font-mono break-all text-foreground/80'>
        {details.code ? (
          <div>
            错误码：{details.code}
            {details.recovery ? ` (${details.recovery})` : ''}
          </div>
        ) : null}
        {details.status ? <div>状态码：HTTP {details.status}</div> : null}
        {details.requestId ? <div>请求编号：{details.requestId}</div> : null}
        {details.detail ? <div>技术信息：{details.detail}</div> : null}
      </dl>
    </details>
  )
}

function ToolNotice({ notice }: { notice?: Notice }) {
  if (!notice) return null
  return (
    <div
      role={notice.error ? 'alert' : 'status'}
      className={
        notice.error
          ? 'rounded-lg border border-destructive/30 bg-destructive/5 px-3 py-2.5 text-sm text-destructive'
          : 'rounded-lg border border-ok-2 bg-ok-1 px-3 py-2.5 text-sm text-ok-3'
      }
    >
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <p className='min-w-0 flex-1 break-words'>{notice.text}</p>
        {notice.action ? (
          <Button
            type='button'
            size='sm'
            variant='outline'
            className='min-h-9 shrink-0 pointer-coarse:min-h-11'
            onClick={notice.action.onClick}
          >
            {notice.action.label}
          </Button>
        ) : null}
      </div>
      {notice.error ? <ErrorTechDetails details={notice.details} /> : null}
    </div>
  )
}

type ClaimImpact = {
  orderId: string
  movingSlots?: number | 'unlimited'
  sourceRemainingSlots?: number | 'unlimited'
}

/**
 * 尽量根据当前页已加载的订单或缓存云端订单估算本次挪动的槽位影响；
 * 绝不展示原机器的完整 host_id / device_uuid。
 */
function computeClaimImpact(
  orderId: string,
  shopOrders: readonly ShopOrder[] | undefined,
  cloudOrders: CragCloudOrdersResponse | undefined
): ClaimImpact {
  const cloudOrder = cloudOrders?.orders?.find((o) => o.order_id === orderId)
  const shopOrder = shopOrders?.find((o) => o.order_id === orderId)
  const movingSlots =
    cloudOrder?.slot_limit ?? shopOrder?.slot_limit ?? undefined
  let sourceRemainingSlots: number | 'unlimited' | undefined
  if (cloudOrder && cloudOrders?.orders?.length) {
    const siblings = cloudOrders.orders.filter(
      (o) =>
        o.order_id !== orderId &&
        o.current_host_id === cloudOrder.current_host_id &&
        o.active !== false
    )
    if (siblings.length > 0) {
      if (siblings.some((o) => o.slot_limit === 'unlimited')) {
        sourceRemainingSlots = 'unlimited'
      } else {
        sourceRemainingSlots = siblings.reduce(
          (sum, o) =>
            sum + (typeof o.slot_limit === 'number' ? o.slot_limit : 0),
          0
        )
      }
    }
  }
  return { orderId, movingSlots, sourceRemainingSlots }
}

function ClaimImpactDialog({
  impact,
  product,
  hasQuota,
  hasConflict,
  busy,
  onClose,
  onConfirm,
}: {
  impact?: ClaimImpact
  product: ShopProduct
  hasQuota: boolean
  hasConflict: boolean
  busy: boolean
  onClose: () => void
  onConfirm: () => void
}) {
  const productName = product === 'craggemini' ? 'CRAG Gemini' : 'CRAG'
  const movingText =
    impact?.movingSlots === 'unlimited'
      ? '不限槽位'
      : typeof impact?.movingSlots === 'number'
        ? `${impact.movingSlots} 个槽位`
        : undefined
  const remainingText =
    impact?.sourceRemainingSlots === 'unlimited'
      ? '不限槽位'
      : typeof impact?.sourceRemainingSlots === 'number'
        ? `${impact.sourceRemainingSlots} 个槽位`
        : undefined
  return (
    <ConfirmDialog
      open={!!impact}
      onOpenChange={(open) => {
        if (!open && !busy) onClose()
      }}
      title='确认取回这笔订单？'
      desc={
        impact ? (
          <div className='space-y-2.5 text-sm'>
            <p className='break-words'>
              {movingText
                ? remainingText
                  ? `将从原机器挪走 ${movingText} 到本机（原机器预计剩余 ${remainingText}）。`
                  : `将从原机器移走这笔 ${productName} 订单的 ${movingText} 并转入本机（暂无法提前读取原机器剩余槽位数）。`
                : `将把这笔 ${productName} 订单对应的槽位从原机器移走并转入本机，原机器上的这一份会立即解绑（暂无法提前读取挪走的槽位数和原机器剩余槽位数）。`}
            </p>
            <dl className='grid grid-cols-[auto_1fr] gap-x-3 gap-y-1.5 rounded-md border bg-muted/30 p-3 text-sm tabular-nums'>
              <dt className='text-muted-foreground'>订单号</dt>
              <dd className='font-mono break-all'>{impact.orderId}</dd>
              {movingText ? (
                <>
                  <dt className='text-muted-foreground'>本次挪入</dt>
                  <dd className='font-medium'>{movingText}</dd>
                </>
              ) : null}
              {remainingText ? (
                <>
                  <dt className='text-muted-foreground'>原机器预计剩余</dt>
                  <dd className='font-medium'>{remainingText}</dd>
                </>
              ) : null}
              <dt className='text-muted-foreground'>原机器状态</dt>
              <dd>该份额度立即解绑，剩余时长照旧，无需原机器在线</dd>
            </dl>
            {!hasQuota && hasConflict ? (
              <p className='text-[13px] text-muted-foreground'>
                检测到本机尚未激活且存在标识冲突，确认后系统会自动为本机更换新标识，再完成取回。
              </p>
            ) : hasQuota ? (
              <p className='text-[13px] text-muted-foreground'>
                本机已有本地授权，取回的额度会叠加到本机，不会改动本机标识。
              </p>
            ) : null}
          </div>
        ) : (
          ''
        )
      }
      confirmText='确认取回到本机'
      cancelBtnText='取消'
      isLoading={busy}
      handleConfirm={onConfirm}
    />
  )
}

function Facts({
  items,
}: {
  items: ReadonlyArray<readonly [string, ReactNode]>
}) {
  return (
    <dl className='grid grid-cols-1 gap-x-4 gap-y-2.5 text-sm tabular-nums sm:grid-cols-2 md:grid-cols-3'>
      {items.map(([label, value]) => (
        <div key={label} className='min-w-0'>
          <dt className='text-[13px] text-muted-foreground'>{label}</dt>
          <dd className='font-medium wrap-anywhere'>{value}</dd>
        </div>
      ))}
    </dl>
  )
}

function Diagnostics({ status }: { status: unknown }) {
  return (
    <details className='rounded-lg border px-3 text-sm'>
      <summary className='cursor-pointer py-2 text-muted-foreground hover:text-foreground'>
        诊断信息（原始状态数据）
      </summary>
      <p className='text-[13px] text-muted-foreground'>
        只含面板状态，不含签名权益、兑换码或密钥。可能包含槽位编号。
      </p>
      <pre className='my-2 max-h-60 overflow-auto rounded bg-muted p-2.5 text-xs wrap-anywhere whitespace-pre-wrap'>
        {JSON.stringify(status, null, 2)}
      </pre>
    </details>
  )
}

const expiryFact = (seconds?: number | null): ReactNode =>
  seconds == null ? '—' : <SubscriptionTime seconds={seconds} />

const bodyText = 'min-w-0 text-sm break-words'
const mutedText = 'text-[13px] text-muted-foreground break-words'

function RebuildIdentityDialog({
  open,
  title,
  desc,
  busy,
  error,
  onClose,
  onConfirm,
}: {
  open: boolean
  title: string
  desc: string
  busy: boolean
  error?: FriendlyErrorDetail
  onClose: () => void
  onConfirm: () => void
}) {
  return (
    <ConfirmDialog
      open={open}
      onOpenChange={(next) => {
        if (!next) onClose()
      }}
      title={title}
      desc={desc}
      confirmText='重建本机标识'
      cancelBtnText='取消'
      destructive
      isLoading={busy}
      handleConfirm={onConfirm}
    >
      {error ? (
        <div role='alert' className='space-y-1 text-sm text-destructive'>
          <p className='break-words'>{error.message}</p>
          <ErrorTechDetails details={error} />
        </div>
      ) : null}
    </ConfirmDialog>
  )
}

function invalidateGeminiOrders(qc: ReturnType<typeof useQueryClient>) {
  return Promise.all([
    qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY }),
    qc.invalidateQueries({
      queryKey: geminiCragOrdersQueryOptions().queryKey,
    }),
  ])
}

const CRAGR1_VOUCHER_RE = /^CRAGR1\.[A-Za-z0-9_-]{43}$/

type GeminiSubscriptionRedeemResult = {
  active: boolean
  slot_limit: number | 'unlimited'
  available_slots?: number | null
  quota_grants?: Array<{ expires_at: number; slot_limit?: number | null }>
  identity_rebuilt?: boolean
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
    result.slot_limit === 'unlimited' ? '不限' : result.slot_limit
  const availableLabel = result.available_slots ?? '—'
  const stackedSuffix =
    result.quota_grants && result.quota_grants.length > 1
      ? `，当前已叠加 ${result.quota_grants.length} 张有效兑换码`
      : ''
  const rebuiltPrefix = result.identity_rebuilt
    ? '检测到本机标识冲突，已自动更换 CRAG Gemini 设备标识。'
    : ''
  return `${rebuiltPrefix}已自动识别为 CRAG Gemini 兑换码：订阅已激活（共 ${limitLabel} 个槽位，空闲 ${availableLabel} 个${stackedSuffix}），不占用 CRAG 的槽位。后台会自动给已授权的 Google OAuth 环境占座。`
}

const GEMINI_FALLBACK_TRIGGERS = new Set([
  'redeem_unavailable',
  'crag_subscription_host_package_unready',
  'crag_subscription_host_identity_unavailable',
  'crag_subscription_storage_unavailable',
  'crag_subscription_authority_unavailable',
  'crag_subscription_sync_pending',
  'auth_forbidden',
])

async function redeemLegacyGemini(redemptionCode: string) {
  return api<{ kernel_version: string }>('/api/panel/gemini/payload/redeem', {
    method: 'POST',
    body: JSON.stringify({ redemption_code: redemptionCode }),
  })
}

function recoveryInputHint(raw: string): { text: string; invalid?: true } {
  switch (classifyRecoveryInput(raw)) {
    case 'empty':
      return {
        text: '支持付款订单号、CRAG / CRAG Gemini 兑换码（CRAGR1.…）或旧版内核码（CGG1-…），系统会自动识别。',
      }
    case 'order':
      return {
        text: '已识别为订单号：点击后会先确认对原机器的影响，再把槽位额度取回到本机。',
      }
    case 'voucher':
      return {
        text: '已识别为兑换码（CRAGR1.…）：提交后把额度充入本机；新机器如遇标识冲突会自动处理。',
      }
    case 'legacy_gemini':
      return {
        text: '已识别为旧版 CRAG Gemini 授权码（CGG1-…）：提交后将激活内核。',
      }
    case 'invalid':
      return {
        text: '格式不正确：请粘贴完整的付款订单号（字母、数字、-、_）或以 CRAGR1. / CGG1- 开头的兑换码。',
        invalid: true,
      }
  }
}

/** 唯一取回入口表单：订单号与兑换码共用一个输入框，自动识别。 */
function UnifiedRecoveryForm({
  inputId,
  value,
  disabled,
  busyLabel,
  onChange,
  onSubmit,
}: {
  inputId: string
  value: string
  disabled: boolean
  busyLabel?: string
  onChange: (value: string) => void
  onSubmit: () => void
}) {
  const kind = classifyRecoveryInput(value)
  const hint = recoveryInputHint(value)
  const canSubmit = !disabled && kind !== 'empty' && kind !== 'invalid'
  return (
    <form
      autoComplete='off'
      aria-label='取回或恢复订阅'
      className='grid gap-2'
      onSubmit={(event: FormEvent) => {
        event.preventDefault()
        if (canSubmit) onSubmit()
      }}
    >
      <label htmlFor={inputId} className='text-sm font-medium'>
        订单号或兑换码
      </label>
      <div className='flex flex-col gap-2 sm:flex-row'>
        <Input
          id={inputId}
          type={
            kind === 'voucher' || kind === 'legacy_gemini' ? 'password' : 'text'
          }
          autoComplete='off'
          spellCheck={false}
          className='min-h-11 min-w-0 flex-1 font-mono text-sm'
          placeholder='输入付款订单号、CRAGR1.… 或 CGG1-…'
          value={value}
          disabled={disabled}
          aria-invalid={hint.invalid || undefined}
          aria-describedby={`${inputId}-help`}
          onChange={(event) => onChange(event.target.value)}
        />
        <Button
          type='submit'
          className='min-h-11 w-full shrink-0 sm:w-auto'
          disabled={!canSubmit}
        >
          {busyLabel ?? '取回到本机'}
        </Button>
      </div>
      <p
        id={`${inputId}-help`}
        className={
          hint.invalid
            ? 'text-[13px] break-words text-destructive'
            : 'text-[13px] break-words text-muted-foreground'
        }
      >
        {hint.text}
      </p>
    </form>
  )
}

function IdentityTool({
  fault,
  canRebuild,
  disabled,
  onRebuild,
}: {
  fault?: string
  canRebuild: boolean
  disabled: boolean
  onRebuild: () => void
}) {
  return (
    <>
      <p className={bodyText}>
        多台机器从同一个镜像克隆出来时会共用一个标识，授权服务分不清是哪一台。未激活的新机器直接用上方「取回或恢复订阅」即可自动换标识；如需手动处理，重建后再回到上方输入原订单号或兑换码。请先记下订单号。
      </p>
      {fault ? (
        <p role='alert' className='text-sm break-words text-destructive'>
          {fault}
        </p>
      ) : (
        <p className={mutedText}>现在没有检测到标识冲突，不需要重建。</p>
      )}
      <div>
        <Button
          type='button'
          size='sm'
          variant='destructive-outline'
          className='min-h-10 pointer-coarse:min-h-11'
          disabled={disabled || !canRebuild}
          onClick={onRebuild}
        >
          重建本机标识…
        </Button>
      </div>
    </>
  )
}

function DeviceOrdersTool() {
  return (
    <>
      <p className={bodyText}>
        没登录时买的订单保存在当时的浏览器里。用同一个浏览器打开「免登录购买」，就能把订单应用到这台机器，或导出迁移凭据带去别的机器。
      </p>
      <p className={bodyText}>
        换了浏览器或清过 Cookie，在那个页面点「找回订单」，输入订单号即可。
      </p>
      <div>
        <Button
          size='sm'
          variant='outline'
          className='min-h-10 pointer-coarse:min-h-11'
          asChild
        >
          <Link to='/crag-purchase'>打开免登录订单</Link>
        </Button>
      </div>
    </>
  )
}

function AdvancedToolNav({
  activeTool,
  open,
  onToggle,
  onSelect,
  children,
}: {
  activeTool?: AdvancedTool
  open: boolean
  onToggle: () => void
  onSelect: (tool: AdvancedTool) => void
  children?: ReactNode
}) {
  return (
    <section
      aria-label='高级工具'
      className='min-w-0 rounded-lg border bg-muted/15'
    >
      <button
        type='button'
        aria-expanded={open}
        className='flex min-h-11 w-full cursor-pointer items-center justify-between gap-3 px-3.5 py-2.5 text-start text-sm font-medium transition-colors outline-none hover:bg-foreground/4 focus-visible:ring-[3px] focus-visible:ring-ring/50'
        onClick={onToggle}
      >
        <span className='min-w-0 flex-1'>
          <span>高级</span>
          <span className='ms-2 text-[13px] font-normal text-muted-foreground'>
            原价续费、整机迁移、授权与内核、重建标识、解绑
          </span>
        </span>
        <ChevronDown
          aria-hidden
          className={join(
            'size-4 shrink-0 text-muted-foreground transition-transform motion-reduce:transition-none',
            open ? 'rotate-180' : ''
          )}
        />
      </button>
      {open ? (
        <div className='grid min-w-0 gap-3 border-t p-3.5'>
          <nav aria-label='高级维护功能' className='grid gap-3 sm:grid-cols-2'>
            {advancedToolGroups.map(([group, items]) => (
              <div key={group} className='min-w-0'>
                <h4 className='mb-1.5 text-[13px] text-muted-foreground'>
                  {group}
                </h4>
                <ul className='grid gap-1.5'>
                  {items.map(([key, name, note]) => (
                    <li key={key}>
                      <button
                        type='button'
                        data-tool={key}
                        aria-current={key === activeTool ? 'true' : undefined}
                        className={join(
                          'flex min-h-11 w-full cursor-pointer flex-wrap items-baseline gap-x-2 rounded-lg border px-3 py-2 text-start text-sm transition-colors outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50',
                          key === activeTool
                            ? 'border-select-border bg-select-surface text-select-fg'
                            : 'bg-background hover:bg-foreground/4'
                        )}
                        onClick={() => onSelect(key)}
                      >
                        <span className='font-medium'>{name}</span>
                        <span
                          className={
                            key === activeTool
                              ? 'text-[13px]'
                              : 'text-[13px] text-muted-foreground'
                          }
                        >
                          {note}
                        </span>
                      </button>
                    </li>
                  ))}
                </ul>
              </div>
            ))}
          </nav>
          {activeTool ? (
            <div
              id='crag-tool'
              tabIndex={-1}
              role='group'
              aria-label={advancedToolName(activeTool)}
              className='grid min-w-0 scroll-mt-20 gap-3 rounded-lg border bg-background p-4 outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50'
            >
              {children}
            </div>
          ) : null}
        </div>
      ) : null}
    </section>
  )
}

function CragToolsBody({
  host,
  ctx,
  onHostChanged,
}: {
  host: UseQueryResult<CragHostStatus>
  ctx: ShopContext
  onHostChanged: () => void
}) {
  const qc = useQueryClient()
  const { tool, onTool } = ctx
  const [input, setInput] = useState('')
  const [notice, setNotice] = useState<Notice>()
  const [advancedOpen, setAdvancedOpen] = useState(false)
  const [action, setAction] = useState<
    'redeem' | 'recover' | 'upgrade' | 'rebuild-identity' | 'claim' | 'unbind'
  >()
  const [pendingClaim, setPendingClaim] = useState<ClaimImpact>()
  const [confirmUpgrade, setConfirmUpgrade] = useState(false)
  const [upgradeFailed, setUpgradeFailed] = useState(false)
  const [packageChanged, setPackageChanged] = useState(false)
  const [confirmRecovery, setConfirmRecovery] = useState(false)
  const [confirmRebuild, setConfirmRebuild] = useState(false)
  const [rebuildError, setRebuildError] = useState<FriendlyErrorDetail>()
  const [confirmUnbind, setConfirmUnbind] = useState(false)
  const [ordersNoted, setOrdersNoted] = useState(false)
  const operating = useRef(false)

  const status = host.isError ? undefined : host.data
  const syncPending = host.data?.state === 'sync_pending'
  const reclaimPending = (status?.reclaim_pending_count ?? 0) > 0
  const canRecover =
    syncPending || (status?.reclaim_supported && reclaimPending)
  const hasQuota = status?.state === 'active' || status?.state === 'expired'
  const fault = status?.credential_recovery
  const canRebuild = fault === 'host_id_collision' || fault === 'not_activated'
  const upgrading = action === 'upgrade'
  const activeAdvanced = isAdvancedTool(tool) ? tool : undefined
  const showAdvanced = advancedOpen || Boolean(activeAdvanced)

  function openAdvancedTool(next: AdvancedTool) {
    setAdvancedOpen(true)
    onTool(next)
  }

  function actionForError(
    code?: string
  ): { label: string; onClick: () => void } | undefined {
    if (code === 'auth_forbidden') {
      return {
        label: '去重建本机标识',
        onClick: () => openAdvancedTool('identity'),
      }
    }
    if (code === 'redeem_unavailable' || code === 'host_redeem_conflict') {
      return {
        label: '打开整机迁移',
        onClick: () => openAdvancedTool('migrate'),
      }
    }
    if (
      code === 'crag_subscription_host_package_unready' ||
      code === 'issuer_mismatch' ||
      code === 'payload_key_unknown' ||
      code === 'payload_key_conflict'
    ) {
      return {
        label: '查看授权与内核',
        onClick: () => openAdvancedTool('status'),
      }
    }
    return undefined
  }

  async function redeemOrRecover(
    operation: 'redeem' | 'recover',
    useCurrentPackage = false
  ) {
    const redemptionCode = input.trim()
    if (operating.current) return
    if (operation === 'redeem' && redemptionCode.startsWith('CGG1-')) {
      operating.current = true
      setAction('redeem')
      setNotice(undefined)
      try {
        const result = await redeemLegacyGemini(redemptionCode)
        setInput('')
        setNotice({
          text: `CRAG Gemini ${result.kernel_version} 已激活。Google 账号仍需单独授权。`,
        })
        await qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
      } catch (error) {
        const detail = describeRecoveryError(error, {
          action: 'redeem',
          product: 'craggemini',
          hasQuota,
        })
        setNotice({
          text:
            isApiError(error) && error.code?.startsWith('gemini_')
              ? error.message
              : detail.message,
          details: detail,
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
        onHostChanged()
        setInput('')
        setNotice({
          text:
            operation === 'redeem'
              ? next.identity_rebuilt
                ? '检测到本机标识与其他机器冲突，已自动更换本机标识，并把兑换码额度充入本机。后台会自动匹配缺许可的 CRAG 槽，cli-node 槽不会动。'
                : '额度已充入本机。后台会自动匹配缺许可的 CRAG 槽，cli-node 槽不会动。'
              : (next.reclaim_pending_count ?? 0) > 0
                ? '仍有绑定待回收确认'
                : '订阅状态已同步',
        })
      } else if (next.state !== 'sync_pending') {
        setNotice({
          text: '授权结果尚未安装，请点击「刷新本机订阅」核对状态。',
          error: true,
        })
      }
    } catch (error) {
      const canFallbackToGemini =
        operation === 'redeem' &&
        CRAGR1_VOUCHER_RE.test(redemptionCode) &&
        isApiError(error) &&
        !!error.code &&
        GEMINI_FALLBACK_TRIGGERS.has(error.code)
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
            setInput('')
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
            const detail = describeRecoveryError(geminiError, {
              action: 'redeem',
              product: 'craggemini',
              hasQuota: false,
            })
            setNotice({
              text: detail.message,
              details: detail,
              error: true,
              action: actionForError(geminiError.code),
            })
          }
        }
      }
      if (!handledByGemini) {
        setPackageChanged(
          isApiError(error) &&
            error.code === 'crag_subscription_host_package_changed'
        )
        setConfirmRecovery(false)
        const detail = describeRecoveryError(error, {
          action: 'redeem',
          product: 'crag-v2',
          hasQuota,
        })
        setNotice({
          text: detail.message,
          details: detail,
          error: true,
          action: actionForError(isApiError(error) ? error.code : undefined),
        })
      }
    } finally {
      if (!handledByGemini) {
        await qc.invalidateQueries({ queryKey })
      }
      operating.current = false
      setAction(undefined)
    }
  }

  async function executeClaim(orderId: string) {
    if (operating.current || !orderId) return
    operating.current = true
    setAction('claim')
    setNotice(undefined)
    const { queryKey } = cragHostStatusQueryOptions()
    try {
      const next = await api<CragHostStatus>(`${hostRoot}/claim-by-order`, {
        method: 'POST',
        body: JSON.stringify({ order_id: orderId }),
      })
      qc.setQueryData(queryKey, next)
      setPendingClaim(undefined)
      setInput('')
      setNotice({
        text: next.identity_rebuilt
          ? '检测到本机标识与其他机器冲突，已自动更换本机标识，并把这笔订单的槽位额度取回到本机（剩余时长照旧，原机器上的这一份已同时解绑）。'
          : '已把这笔订单的额度取回到本机，剩余时长照旧。原机器上的这一份已同时解绑。',
      })
      onHostChanged()
    } catch (error) {
      setPendingClaim(undefined)
      const detail = describeRecoveryError(error, {
        action: 'claim',
        product: 'crag-v2',
        hasQuota,
      })
      setNotice({
        text: detail.message,
        details: detail,
        error: true,
        action: actionForError(isApiError(error) ? error.code : undefined),
      })
    } finally {
      await qc.invalidateQueries({ queryKey })
      operating.current = false
      setAction(undefined)
    }
  }

  function submitRecovery() {
    if (operating.current || action) return
    const trimmed = input.trim()
    const kind = classifyRecoveryInput(trimmed)
    if (kind === 'voucher' || kind === 'legacy_gemini') {
      void redeemOrRecover('redeem')
      return
    }
    if (kind === 'order') {
      const cloudOrders = qc.getQueryData<CragCloudOrdersResponse>(
        cragHostOrdersQueryOptions().queryKey
      )
      setPendingClaim(computeClaimImpact(trimmed, ctx.orders, cloudOrders))
    }
  }

  async function unbindHost() {
    if (operating.current) return
    operating.current = true
    setAction('unbind')
    setNotice(undefined)
    const { queryKey } = cragHostStatusQueryOptions()
    try {
      const next = await api<
        CragHostStatus & { released?: { released_codes?: string[] } }
      >(`${hostRoot}/unbind`, { method: 'POST', body: '{}' })
      qc.setQueryData(queryKey, next)
      const count = next.released?.released_codes?.length ?? 0
      setNotice({
        text: count
          ? `本机已解绑，${count} 份额度带着剩余时间释放。在新机器上直接填入订单号或原兑换码就能取回。`
          : '本机已解绑。没有仍在有效期内的额度可以转移。',
      })
      onHostChanged()
    } catch (error) {
      const detail = describeRecoveryError(error, {
        action: 'claim',
        product: 'crag-v2',
        hasQuota,
      })
      setNotice({
        text: detail.message,
        details: detail,
        error: true,
      })
    } finally {
      setConfirmUnbind(false)
      setOrdersNoted(false)
      await qc.invalidateQueries({ queryKey })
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
      await api(`${hostRoot}/upgrade`, { method: 'POST', body: '{}' })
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
    setRebuildError(undefined)
    setNotice(undefined)
    const { queryKey } = cragHostStatusQueryOptions()
    try {
      const next = await api<CragHostStatus>(`${hostRoot}/rebuild-identity`, {
        method: 'POST',
        body: '{}',
      })
      qc.setQueryData(queryKey, next)
      setConfirmRebuild(false)
      setRebuildError(undefined)
      setNotice({
        text: '已为本机重建设备标识。现在可以直接在上方「取回或恢复订阅」输入原订单号或兑换码恢复订阅。',
      })
      onHostChanged()
    } catch (error) {
      setRebuildError(describeRebuildIdentityFailureDetail(error, 'crag-v2'))
    } finally {
      await qc.invalidateQueries({ queryKey })
      operating.current = false
      setAction(undefined)
    }
  }

  const recoverButtons = (
    <>
      {canRecover ? (
        <Button
          type='button'
          size='sm'
          variant='outline'
          className='min-h-9 pointer-coarse:min-h-11'
          disabled={!!action}
          onClick={() => void redeemOrRecover('recover')}
        >
          {action === 'recover' ? '正在同步…' : '继续同步'}
        </Button>
      ) : null}
      {syncPending && packageChanged ? (
        <Button
          type='button'
          size='sm'
          variant='outline'
          className='min-h-9 pointer-coarse:min-h-11'
          disabled={!!action}
          onClick={() => setConfirmRecovery(true)}
        >
          使用当前发行包恢复原兑换
        </Button>
      ) : null}
      <Button
        type='button'
        size='sm'
        variant='ghost'
        className='min-h-9 pointer-coarse:min-h-11'
        disabled={!!action}
        loading={host.isFetching}
        onClick={() => void host.refetch()}
      >
        <RefreshCw aria-hidden='true' />
        刷新本机订阅
      </Button>
    </>
  )

  let advancedBody: ReactNode = null
  if (activeAdvanced === 'renew' || activeAdvanced === 'migrate') {
    advancedBody = (
      <CragCloudOrdersPanel
        key={`crag-v2:${activeAdvanced}`}
        view={activeAdvanced}
        product='crag-v2'
        host={host.data}
        channels={ctx.channels}
        busy={ctx.busy}
        onRenewOrder={ctx.onRenewOrder}
        onHostChanged={onHostChanged}
      />
    )
  } else if (activeAdvanced === 'device') {
    advancedBody = (
      <>
        <h4 className='text-sm font-semibold'>免登录订单</h4>
        <DeviceOrdersTool />
      </>
    )
  } else if (activeAdvanced === 'unbind') {
    advancedBody = (
      <>
        <h4 className='text-sm font-semibold'>整机解绑</h4>
        <p className={bodyText}>
          解绑后，本机全部 CRAG
          槽会停止使用这份订阅。剩余时间会保留，之后可以在新机器的「取回或恢复订阅」直接填入订单号或兑换码取回。只是换机器的话，直接在新机器上取回或做「整机迁移」就行，不必先解绑。
        </p>
        <div className='flex flex-wrap items-center gap-2'>
          <Button
            type='button'
            size='sm'
            variant='destructive-outline'
            className='min-h-10 pointer-coarse:min-h-11'
            disabled={!!action || !hasQuota}
            onClick={() => setConfirmUnbind(true)}
          >
            解绑这台机器…
          </Button>
          {status && !hasQuota ? (
            <span className={mutedText}>本机还没有额度，不需要解绑。</span>
          ) : null}
        </div>
      </>
    )
  } else if (activeAdvanced === 'reclaim') {
    advancedBody = (
      <>
        <h4 className='text-sm font-semibold'>旧内核升级回收</h4>
        <p className={bodyText}>
          {!status
            ? '暂时读不到本机订阅，请刷新后再看。'
            : status.reclaim_supported
              ? '已启用。停机、删除或切离 CRAG 的槽会立即让出槽位，不需要手动处理。'
              : reclaimPending
                ? '旧订阅的已删除绑定待启用槽位回收。启用后，停机、删除或切离的槽会立即让出槽位。'
                : status.upgrade_available
                  ? '这台机器还在用旧的授权格式，删除的槽不会让出槽位。启用后不能退回，旧版内核也不再接受新的授权，请先确认内核已更新。'
                  : '现在不需要升级。'}
        </p>
        <div className='flex flex-wrap gap-2'>
          {status?.upgrade_available && !status.reclaim_supported ? (
            <Button
              type='button'
              size='sm'
              className='min-h-10 pointer-coarse:min-h-11'
              disabled={!!action}
              onClick={() => setConfirmUpgrade(true)}
            >
              启用槽位回收
            </Button>
          ) : null}
          {recoverButtons}
        </div>
      </>
    )
  } else if (activeAdvanced === 'identity') {
    advancedBody = (
      <>
        <h4 className='text-sm font-semibold'>重建本机标识</h4>
        <IdentityTool
          fault={
            fault
              ? (cragCredentialRecoveryFaults[fault] ??
                cragSubscriptionErrors.auth_forbidden)
              : undefined
          }
          canRebuild={canRebuild}
          disabled={host.isFetching || !!action}
          onRebuild={() => {
            setRebuildError(undefined)
            setConfirmRebuild(true)
          }}
        />
      </>
    )
  } else if (activeAdvanced === 'status') {
    advancedBody = (
      <>
        <h4 className='text-sm font-semibold'>授权与内核文件</h4>
        {status ? (
          <>
            <Facts
              items={[
                [
                  '授权',
                  <Badge
                    key='state'
                    variant={cragHostStatusVariant[status.state]}
                  >
                    {cragHostStatusLabels[status.state]}
                  </Badge>,
                ],
                ['下次额度到期', expiryFact(status.expires_at)],
                [
                  '槽位总数 / 已占用',
                  `${quotaLabel(status.slot_limit)} / ${quotaLabel(status.used_slots)}`,
                ],
                [
                  '运行中 / 还可运行',
                  `${quotaLabel(status.runtime?.host_running_vms)} / ${quotaLabel(status.runtime?.host_runtime_available)}`,
                ],
                [
                  '套餐编号 / 时长',
                  `${status.sku ?? '—'} / ${status.months != null ? `${status.months} 个月` : '—'}`,
                ],
                ['权益修订号', status.revision ?? '—'],
                ['设备标识', status.device_uuid ?? '—'],
              ]}
            />
            {status.target_probe_failed && !status.ready ? (
              <p role='status' className={mutedText}>
                槽位探测失败。请点击「刷新本机订阅」重试探测。
              </p>
            ) : null}
            {status.state === 'unavailable' ? (
              <p className={mutedText}>无法确认本机权益，请刷新后重试。</p>
            ) : null}
          </>
        ) : (
          <p className={bodyText}>
            {host.isError
              ? '无法确认本机权益，请刷新后重试。'
              : '正在读取本机订阅…'}
          </p>
        )}
        <div className='flex flex-wrap gap-2'>{recoverButtons}</div>
        <ArtifactDownload
          product='crag'
          variant='card'
          showVersionPicker
          hideSubscribeLink
          refreshSignal={
            status ? `${status.state ?? ''}:${status.revision ?? ''}` : null
          }
        />
        {status ? <Diagnostics status={status} /> : null}
      </>
    )
  }

  return (
    <div className='grid min-w-0 gap-4'>
      <section
        id={
          tool === 'voucher' || tool === 'claim' ? 'crag-tool' : 'crag-recovery'
        }
        tabIndex={-1}
        className='grid min-w-0 scroll-mt-20 gap-3 rounded-lg border p-4 outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50'
      >
        <div className='space-y-1'>
          <h3 className='text-sm font-semibold'>取回或恢复订阅</h3>
          <p className={mutedText}>
            换机器、重装系统、丢了数据，或拿到旧兑换码，都直接填在这里；系统自动识别，未激活的新机器如遇标识冲突也会自动处理。
          </p>
        </div>
        {syncPending ? (
          <p className={mutedText}>
            上一笔兑换还没同步完。请先点「继续同步」核对原码，完成后再提交新内容。
          </p>
        ) : (
          <UnifiedRecoveryForm
            inputId='crag-host-redeem-code'
            value={input}
            disabled={!!action}
            busyLabel={
              action === 'claim'
                ? '正在取回…'
                : action === 'redeem'
                  ? '正在兑换…'
                  : undefined
            }
            onChange={(value) => {
              setInput(value)
              setNotice(undefined)
            }}
            onSubmit={submitRecovery}
          />
        )}
        {canRecover || (syncPending && packageChanged) ? (
          <div className='flex flex-wrap gap-2'>{recoverButtons}</div>
        ) : null}
        <ToolNotice notice={notice} />
      </section>

      <AdvancedToolNav
        activeTool={activeAdvanced}
        open={showAdvanced}
        onToggle={() => setAdvancedOpen((prev) => !prev)}
        onSelect={(next) => openAdvancedTool(next)}
      >
        {advancedBody}
      </AdvancedToolNav>

      <ClaimImpactDialog
        impact={pendingClaim}
        product='crag-v2'
        hasQuota={hasQuota}
        hasConflict={canRebuild}
        busy={action === 'claim'}
        onClose={() => {
          if (!action) setPendingClaim(undefined)
        }}
        onConfirm={() => {
          if (pendingClaim) void executeClaim(pendingClaim.orderId)
        }}
      />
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
        handleConfirm={() => void redeemOrRecover('recover', true)}
      />
      <ConfirmDialog
        open={confirmUnbind}
        onOpenChange={(open) => {
          if (!action) {
            setConfirmUnbind(open)
            setOrdersNoted(false)
          }
        }}
        title='解绑这台机器？'
        desc='本机正在使用的 CRAG 槽会停止使用订阅。剩余时间保留，之后凭订单号或原兑换码取回。'
        confirmText='解绑'
        cancelBtnText='取消'
        destructive
        disabled={!ordersNoted}
        isLoading={action === 'unbind'}
        handleConfirm={() => void unbindHost()}
      >
        <label
          htmlFor='crag-unbind-noted'
          className='flex min-h-11 items-center gap-2.5 text-sm'
        >
          <Checkbox
            id='crag-unbind-noted'
            checked={ordersNoted}
            disabled={!!action}
            onCheckedChange={(checked) => setOrdersNoted(checked === true)}
          />
          我已记下订单号
        </label>
      </ConfirmDialog>
      <RebuildIdentityDialog
        open={confirmRebuild}
        title='重建本机设备标识？'
        desc='将重新生成本机标识并刷新授权凭证。重建后在上方「取回或恢复订阅」输入原订单号或兑换码即可恢复订阅。'
        busy={action === 'rebuild-identity'}
        error={rebuildError}
        onClose={() => {
          if (!action) {
            setConfirmRebuild(false)
            setRebuildError(undefined)
          }
        }}
        onConfirm={() => void rebuildIdentity()}
      />
    </div>
  )
}

function GeminiToolsBody({
  host,
  ctx,
  onHostChanged,
}: {
  host: UseQueryResult<GeminiHostStatus>
  ctx: ShopContext
  onHostChanged: () => void
}) {
  const qc = useQueryClient()
  const { tool, onTool } = ctx
  const [input, setInput] = useState('')
  const [notice, setNotice] = useState<Notice & { collision?: true }>()
  const [advancedOpen, setAdvancedOpen] = useState(false)
  const [action, setAction] = useState<
    'sync' | 'redeem' | 'claim' | 'rebuild-identity'
  >()
  const [pendingClaim, setPendingClaim] = useState<ClaimImpact>()
  const [confirmRebuild, setConfirmRebuild] = useState(false)
  const [rebuildError, setRebuildError] = useState<FriendlyErrorDetail>()
  const operating = useRef(false)

  const status = host.isError ? undefined : host.data
  const hasQuota = Boolean(status?.active || status?.revision != null)
  const fault = status?.credential_recovery
  const canRebuild =
    fault === 'host_id_collision' ||
    fault === 'not_activated' ||
    !!notice?.collision
  const activeAdvanced = isAdvancedTool(tool) ? tool : undefined
  const showAdvanced = advancedOpen || Boolean(activeAdvanced)

  function openAdvancedTool(next: AdvancedTool) {
    setAdvancedOpen(true)
    onTool(next)
  }

  function actionForError(
    code?: string
  ): { label: string; onClick: () => void } | undefined {
    if (code === 'auth_forbidden') {
      return {
        label: '去重建本机标识',
        onClick: () => openAdvancedTool('identity'),
      }
    }
    if (code === 'redeem_unavailable' || code === 'host_redeem_conflict') {
      return {
        label: '打开整机迁移',
        onClick: () => openAdvancedTool('migrate'),
      }
    }
    if (
      code === 'gemini_subscription_package_unready' ||
      code === 'issuer_mismatch' ||
      code === 'payload_key_unknown' ||
      code === 'payload_key_conflict'
    ) {
      return {
        label: '查看授权与内核',
        onClick: () => openAdvancedTool('status'),
      }
    }
    return undefined
  }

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
      await invalidateGeminiOrders(qc)
      onHostChanged()
      setNotice({ text: 'CRAG Gemini 本机订阅状态已同步。' })
    } catch (error) {
      const detail = describeRecoveryError(error, {
        action: 'redeem',
        product: 'craggemini',
        hasQuota,
      })
      setNotice({
        text: detail.message,
        details: detail,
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
    setRebuildError(undefined)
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
      await invalidateGeminiOrders(qc)
      setConfirmRebuild(false)
      setRebuildError(undefined)
      onHostChanged()
      setNotice({
        text: '已为本机重建 CRAG Gemini 设备标识。现在可以直接在上方「取回或恢复订阅」输入原订单号或兑换码恢复订阅。',
      })
    } catch (error) {
      setRebuildError(describeRebuildIdentityFailureDetail(error, 'craggemini'))
    } finally {
      operating.current = false
      setAction(undefined)
    }
  }

  async function redeemVoucher(trimmed: string) {
    if (operating.current || !trimmed) return
    operating.current = true
    setAction('redeem')
    setNotice(undefined)
    try {
      if (trimmed.startsWith('CGG1-')) {
        const result = await redeemLegacyGemini(trimmed)
        setInput('')
        setNotice({
          text: `CRAG Gemini ${result.kernel_version} 已激活。Google 账号仍需单独授权。`,
        })
      } else {
        const result = await api<GeminiHostStatus>(`${geminiHostRoot}/redeem`, {
          method: 'POST',
          body: JSON.stringify({ redemption_code: trimmed }),
        })
        qc.setQueryData(geminiCragSubscriptionQueryOptions().queryKey, result)
        setInput('')
        const limitLabel =
          result.slot_limit === 'unlimited' ? '不限' : String(result.slot_limit)
        const availLabel =
          result.available_slots != null ? String(result.available_slots) : '—'
        setNotice({
          text: result.identity_rebuilt
            ? `检测到本机标识与其他机器冲突，已自动更换 CRAG Gemini 设备标识，并完成兑换（共 ${limitLabel} 个槽位，空闲 ${availLabel} 个）。`
            : `CRAG Gemini 兑换成功（共 ${limitLabel} 个槽位，空闲 ${availLabel} 个）。`,
        })
      }
      await invalidateGeminiOrders(qc)
      onHostChanged()
    } catch (error) {
      const authForbidden = isApiError(error) && error.code === 'auth_forbidden'
      const detail = describeRecoveryError(error, {
        action: 'redeem',
        product: 'craggemini',
        hasQuota,
      })
      setNotice({
        text: detail.message,
        details: detail,
        error: true,
        action: actionForError(isApiError(error) ? error.code : undefined),
        ...(authForbidden ? { collision: true as const } : {}),
      })
    } finally {
      await qc.invalidateQueries({
        queryKey: geminiCragSubscriptionQueryOptions().queryKey,
      })
      operating.current = false
      setAction(undefined)
    }
  }

  async function executeClaim(orderId: string) {
    if (operating.current || !orderId) return
    operating.current = true
    setAction('claim')
    setNotice(undefined)
    try {
      const next = await api<GeminiHostStatus>(
        `${geminiHostRoot}/claim-by-order`,
        {
          method: 'POST',
          body: JSON.stringify({ order_id: orderId }),
        }
      )
      qc.setQueryData(geminiCragSubscriptionQueryOptions().queryKey, next)
      await invalidateGeminiOrders(qc)
      setPendingClaim(undefined)
      setInput('')
      onHostChanged()
      setNotice({
        text: next.identity_rebuilt
          ? '检测到本机标识与其他机器冲突，已自动更换 CRAG Gemini 设备标识，并把这笔订单的订阅取回到本机。'
          : '已把这笔订单的 CRAG Gemini 订阅取回到本机，剩余时长照旧。',
      })
    } catch (error) {
      setPendingClaim(undefined)
      const authForbidden = isApiError(error) && error.code === 'auth_forbidden'
      const detail = describeRecoveryError(error, {
        action: 'claim',
        product: 'craggemini',
        hasQuota,
      })
      setNotice({
        text: detail.message,
        details: detail,
        error: true,
        action: actionForError(isApiError(error) ? error.code : undefined),
        ...(authForbidden ? { collision: true as const } : {}),
      })
    } finally {
      await qc.invalidateQueries({
        queryKey: geminiCragSubscriptionQueryOptions().queryKey,
      })
      operating.current = false
      setAction(undefined)
    }
  }

  function submitRecovery() {
    if (operating.current || action) return
    const trimmed = input.trim()
    const kind = classifyRecoveryInput(trimmed)
    if (kind === 'voucher' || kind === 'legacy_gemini') {
      void redeemVoucher(trimmed)
      return
    }
    if (kind === 'order') {
      const cloudOrders = qc.getQueryData<CragCloudOrdersResponse>(
        geminiCragOrdersQueryOptions().queryKey
      )
      setPendingClaim(computeClaimImpact(trimmed, ctx.orders, cloudOrders))
    }
  }

  let advancedBody: ReactNode = null
  if (activeAdvanced === 'renew' || activeAdvanced === 'migrate') {
    advancedBody = (
      <CragCloudOrdersPanel
        key={`craggemini:${activeAdvanced}`}
        view={activeAdvanced}
        product='craggemini'
        hostIdOverride={host.data?.host_id}
        channels={ctx.channels}
        busy={ctx.busy}
        onRenewOrder={ctx.onRenewOrder}
        onHostChanged={onHostChanged}
      />
    )
  } else if (activeAdvanced === 'device') {
    advancedBody = (
      <>
        <h4 className='text-sm font-semibold'>免登录订单</h4>
        <DeviceOrdersTool />
      </>
    )
  } else if (activeAdvanced === 'unbind') {
    advancedBody = (
      <>
        <h4 className='text-sm font-semibold'>整机解绑</h4>
        <p className={bodyText}>
          CRAG Gemini
          目前没有整机解绑。要换机器，直接在上方输入原订单号取回，或用「整机迁移」；要腾出单个槽位，在环境列表里释放即可。
        </p>
        <div className='flex flex-wrap gap-2'>
          <Button
            type='button'
            size='sm'
            variant='outline'
            className='min-h-10 pointer-coarse:min-h-11'
            onClick={() => openAdvancedTool('migrate')}
          >
            去整机迁移
          </Button>
          <Button
            size='sm'
            variant='ghost'
            className='min-h-10 pointer-coarse:min-h-11'
            asChild
          >
            <Link to='/import' search={{ tab: 'gemini' }}>
              管理环境
            </Link>
          </Button>
        </div>
      </>
    )
  } else if (activeAdvanced === 'reclaim') {
    advancedBody = (
      <>
        <h4 className='text-sm font-semibold'>旧内核升级回收</h4>
        <p className={bodyText}>
          {!status
            ? '暂时读不到本机订阅，请刷新后再看。'
            : status.reclaim_supported
              ? '已启用。释放或删除的环境会立即让出槽位，不需要手动处理。'
              : '当前内核文件还不支持自动让出槽位，请在「授权与内核文件」里更新。'}
        </p>
      </>
    )
  } else if (activeAdvanced === 'identity') {
    advancedBody = (
      <>
        <h4 className='text-sm font-semibold'>重建本机标识</h4>
        <IdentityTool
          fault={
            fault
              ? (cragCredentialRecoveryFaults[fault] ??
                cragSubscriptionErrors.auth_forbidden)
              : notice?.collision
                ? cragCredentialRecoveryFaults.host_id_collision
                : undefined
          }
          canRebuild={canRebuild}
          disabled={host.isFetching || !!action}
          onRebuild={() => {
            setRebuildError(undefined)
            setConfirmRebuild(true)
          }}
        />
      </>
    )
  } else if (activeAdvanced === 'status') {
    advancedBody = (
      <>
        <h4 className='text-sm font-semibold'>授权与内核文件</h4>
        {status ? (
          <Facts
            items={[
              [
                '授权',
                !status.configured
                  ? '发行公钥校验失败'
                  : status.sync_pending
                    ? '同步待确认'
                    : status.active
                      ? '订阅有效'
                      : '没有有效订阅',
              ],
              ['发行公钥', status.configured ? '已校验' : '校验失败'],
              ['下次额度到期', expiryFact(status.expires_at)],
              [
                '槽位总数 / 在用 / 空闲',
                `${quotaLabel(status.slot_limit)} / ${quotaLabel(status.used_slots)} / ${quotaLabel(status.available_slots)}`,
              ],
              ['权益修订号', status.revision ?? '—'],
            ]}
          />
        ) : (
          <p className={bodyText}>
            {host.isError
              ? '无法确认本机权益，请重新同步。'
              : '正在读取本机订阅…'}
          </p>
        )}
        <div>
          <Button
            type='button'
            size='sm'
            variant='outline'
            className='min-h-10 pointer-coarse:min-h-11'
            disabled={!!action && action !== 'sync'}
            loading={host.isFetching || action === 'sync'}
            onClick={() => void syncHost()}
          >
            <RefreshCw aria-hidden='true' />
            刷新并同步订阅
          </Button>
        </div>
        <ArtifactDownload
          product='craggemini'
          variant='card'
          showVersionPicker
          hideSubscribeLink
          refreshSignal={
            status
              ? `${status.active ? '1' : '0'}:${status.revision ?? ''}`
              : null
          }
        />
        {status ? <Diagnostics status={status} /> : null}
      </>
    )
  }

  return (
    <div className='grid min-w-0 gap-4'>
      <section
        id={
          tool === 'voucher' || tool === 'claim' ? 'crag-tool' : 'crag-recovery'
        }
        tabIndex={-1}
        className='grid min-w-0 scroll-mt-20 gap-3 rounded-lg border p-4 outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50'
      >
        <div className='space-y-1'>
          <h3 className='text-sm font-semibold'>取回或恢复订阅</h3>
          <p className={mutedText}>
            换机器、重装系统、丢了数据，或拿到旧兑换码，都直接填在这里；系统自动识别，未激活的新机器如遇标识冲突也会自动处理。
          </p>
        </div>
        <UnifiedRecoveryForm
          inputId='gemini-host-redeem-code'
          value={input}
          disabled={!!action}
          busyLabel={
            action === 'claim'
              ? '正在取回…'
              : action === 'redeem'
                ? '正在兑换…'
                : undefined
          }
          onChange={(value) => {
            setInput(value)
            setNotice(undefined)
          }}
          onSubmit={submitRecovery}
        />
        <ToolNotice notice={notice} />
      </section>

      <AdvancedToolNav
        activeTool={activeAdvanced}
        open={showAdvanced}
        onToggle={() => setAdvancedOpen((prev) => !prev)}
        onSelect={(next) => openAdvancedTool(next)}
      >
        {advancedBody}
      </AdvancedToolNav>

      <ClaimImpactDialog
        impact={pendingClaim}
        product='craggemini'
        hasQuota={hasQuota}
        hasConflict={canRebuild}
        busy={action === 'claim'}
        onClose={() => {
          if (!action) setPendingClaim(undefined)
        }}
        onConfirm={() => {
          if (pendingClaim) void executeClaim(pendingClaim.orderId)
        }}
      />
      <RebuildIdentityDialog
        open={confirmRebuild}
        title='重建 CRAG Gemini 设备标识？'
        desc='将重新生成本机 CRAG Gemini 设备标识并刷新凭证。重建后在上方「取回或恢复订阅」输入原订单号或兑换码即可恢复订阅。'
        busy={action === 'rebuild-identity'}
        error={rebuildError}
        onClose={() => {
          if (!action) {
            setConfirmRebuild(false)
            setRebuildError(undefined)
          }
        }}
        onConfirm={() => void rebuildIdentity()}
      />
    </div>
  )
}

/** 统一取回入口 + 可折叠「高级」维护工具（CRAG 与 CRAG Gemini 共用一致结构）。 */
export default function CragShopTools({
  product,
  host,
  geminiHost,
  ctx,
  onHostChanged,
}: {
  product: ShopProduct
  host: UseQueryResult<CragHostStatus>
  geminiHost: UseQueryResult<GeminiHostStatus>
  ctx: ShopContext
  onHostChanged: () => void
}) {
  if (product === 'craggemini') {
    return (
      <GeminiToolsBody
        key='craggemini'
        host={geminiHost}
        ctx={ctx}
        onHostChanged={onHostChanged}
      />
    )
  }
  return (
    <CragToolsBody
      key='crag-v2'
      host={host}
      ctx={ctx}
      onHostChanged={onHostChanged}
    />
  )
}
