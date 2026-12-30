import { useRef, useState, type FormEvent, type ReactNode } from 'react'
import { useQueryClient, type UseQueryResult } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { RefreshCw } from 'lucide-react'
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
  cragCredentialRecoveryFaults,
  cragOrderClaimErrors,
  cragSubscriptionErrors,
  describeClaimOrRedeemAuthForbidden,
  describeRebuildIdentityFailure,
  extractCredentialRecovery,
} from '@/features/vm/crag-subscription-errors'
import {
  cragHostStatusQueryOptions,
  geminiCragOrdersQueryOptions,
  geminiCragSubscriptionQueryOptions,
  type CragHostStatus,
  type GeminiHostStatus,
} from '@/features/vm/queries'
import { ArtifactDownload } from '@/features/wrap/artifact-download'
import { CragCloudOrdersPanel } from './crag-cloud-orders'
import { join } from './crag-layout'
import { SubscriptionTime } from './crag-order-item'
import {
  geminiHostRoot,
  hostRedemptionError,
  hostRoot,
  quotaLabel,
  type ShopContext,
  type ShopProduct,
  type ShopTool,
} from './crag-shop'

const toolGroups: ReadonlyArray<
  readonly [string, ReadonlyArray<readonly [ShopTool, string, string]>]
> = [
  [
    '续费与兑换',
    [
      ['renew', '原价续费', '沿用原订单价格'],
      ['voucher', '兑换码', 'CRAGR1. 或 CGG1-'],
      ['claim', '凭订单号取回', '换了机器或丢了数据'],
    ],
  ],
  [
    '换机器',
    [
      ['migrate', '整机迁移', '额度和订单整体搬过来'],
      ['device', '免登录订单', '并入本机，或导出凭据'],
      ['unbind', '整机解绑', '释放这台机器的全部槽位'],
    ],
  ],
  [
    '本机与内核',
    [
      ['status', '授权与内核文件', '状态、下载、诊断信息'],
      ['reclaim', '旧内核升级回收', '让删除的槽让出槽位'],
      ['identity', '重建本机标识', '克隆系统后标识冲突时使用'],
    ],
  ],
]

const toolName = (tool: ShopTool) =>
  toolGroups.flatMap(([, items]) => items).find(([key]) => key === tool)?.[1] ??
  ''

type Notice = {
  text: string
  error?: true
  action?: { label: string; onClick: () => void }
}

function ToolNotice({ notice }: { notice?: Notice }) {
  if (!notice) return null
  return (
    <div
      role={notice.error ? 'alert' : 'status'}
      className={
        notice.error
          ? 'flex flex-wrap items-center justify-between gap-2 rounded-lg border border-destructive/30 bg-destructive/5 px-3 py-2 text-sm text-destructive'
          : 'flex flex-wrap items-center justify-between gap-2 rounded-lg border border-ok-2 bg-ok-1 px-3 py-2 text-sm text-ok-3'
      }
    >
      <p className='min-w-0 flex-1'>{notice.text}</p>
      {notice.action ? (
        <Button
          type='button'
          size='sm'
          variant='outline'
          onClick={notice.action.onClick}
        >
          {notice.action.label}
        </Button>
      ) : null}
    </div>
  )
}

/** 一个输入框加一个提交按钮，兑换和取回共用。 */
function ToolForm({
  label,
  inputId,
  field,
  hint,
  secret = false,
  placeholder,
  value,
  disabled,
  submitText,
  onChange,
  onSubmit,
}: {
  label: string
  inputId: string
  field: string
  hint: string
  secret?: boolean
  placeholder: string
  value: string
  disabled: boolean
  submitText: string
  onChange: (value: string) => void
  onSubmit: () => void
}) {
  return (
    <form
      autoComplete='off'
      aria-label={label}
      className='grid gap-1.5'
      onSubmit={(event: FormEvent) => {
        event.preventDefault()
        onSubmit()
      }}
    >
      <label htmlFor={inputId} className='text-sm font-medium'>
        {field}
      </label>
      <div className='flex flex-col gap-2 sm:flex-row'>
        <Input
          id={inputId}
          type={secret ? 'password' : undefined}
          autoComplete='off'
          spellCheck={false}
          className='min-w-0 flex-1 font-mono text-sm'
          placeholder={placeholder}
          value={value}
          disabled={disabled}
          aria-describedby={`${inputId}-help`}
          onChange={(event) => onChange(event.target.value)}
        />
        <Button
          type='submit'
          className='shrink-0'
          disabled={!value.trim() || disabled}
        >
          {submitText}
        </Button>
      </div>
      <p id={`${inputId}-help`} className='text-[13px] text-muted-foreground'>
        {hint}
      </p>
    </form>
  )
}

function Facts({
  items,
}: {
  items: ReadonlyArray<readonly [string, ReactNode]>
}) {
  return (
    <dl className='grid grid-cols-2 gap-x-4 gap-y-2.5 text-sm tabular-nums sm:grid-cols-3'>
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

const bodyText = 'min-w-0 text-sm'
const mutedText = 'text-[13px] text-muted-foreground'

type HostTool = Exclude<ShopTool, 'renew' | 'migrate' | 'device'>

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
  error: string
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
        <p role='alert' className='text-sm text-destructive'>
          {error}
        </p>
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
  return `已自动识别为 CRAG Gemini 兑换码：订阅已激活（共 ${limitLabel} 个槽位，空闲 ${availableLabel} 个${stackedSuffix}），不占用 CRAG 的槽位。后台会自动给已授权的 Google OAuth 环境占座。`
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

function CragHostTool({
  tool,
  host,
  onUpdated,
  onTool,
}: {
  tool: HostTool
  host: UseQueryResult<CragHostStatus>
  onUpdated: () => void
  onTool: (tool: ShopTool) => void
}) {
  const qc = useQueryClient()
  const [confirmUpgrade, setConfirmUpgrade] = useState(false)
  const [upgradeFailed, setUpgradeFailed] = useState(false)
  const [code, setCode] = useState('')
  const [notice, setNotice] = useState<Notice>()
  const [action, setAction] = useState<
    'redeem' | 'recover' | 'upgrade' | 'rebuild-identity' | 'claim' | 'unbind'
  >()
  const [packageChanged, setPackageChanged] = useState(false)
  const [confirmRecovery, setConfirmRecovery] = useState(false)
  const [confirmRebuild, setConfirmRebuild] = useState(false)
  const [rebuildError, setRebuildError] = useState('')
  const [claimOrderId, setClaimOrderId] = useState('')
  const [confirmUnbind, setConfirmUnbind] = useState(false)
  const [ordersNoted, setOrdersNoted] = useState(false)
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
        const result = await redeemLegacyGemini(redemptionCode)
        setCode('')
        setNotice({
          text: `CRAG Gemini ${result.kernel_version} 已激活。Google 账号仍需单独授权。`,
        })
        await qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
      } catch (error) {
        setNotice({
          text:
            isApiError(error) && error.code?.startsWith('gemini_')
              ? error.message
              : '无法确认 CRAG Gemini 兑换结果，请重试。',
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
              ? '额度已充入本机。后台会自动匹配缺许可的 CRAG 槽，cli-node 槽不会动。'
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
        const recovery = extractCredentialRecovery(error)
        if (
          operation === 'redeem' &&
          isApiError(error) &&
          error.code === 'auth_forbidden' &&
          (recovery === 'host_id_collision' || recovery === 'not_activated')
        ) {
          setNotice({
            text: describeClaimOrRedeemAuthForbidden(
              error,
              'redeem',
              'crag-v2'
            ),
            error: true,
            action: {
              label: '去重建本机标识',
              onClick: () => onTool('identity'),
            },
          })
        } else {
          setNotice({ text: hostRedemptionError(error), error: true })
        }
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
        text: '已为本机重建设备标识。请前往「凭订单号取回」输入原订单号恢复订阅，或前往「兑换码」重新提交原兑换码。',
        action: { label: '去凭订单号取回', onClick: () => onTool('claim') },
      })
      onUpdated()
    } catch (error) {
      setRebuildError(describeRebuildIdentityFailure(error, 'crag-v2'))
    } finally {
      await qc.invalidateQueries({ queryKey })
      operating.current = false
      setAction(undefined)
    }
  }

  /** 取回一份兑换券，或把整机订阅释放掉。 */
  async function moveSubscription(operation: 'claim' | 'unbind') {
    const orderId = claimOrderId.trim()
    if (operating.current || (operation === 'claim' && !orderId)) return
    operating.current = true
    setAction(operation)
    setNotice(undefined)
    const { queryKey } = cragHostStatusQueryOptions()
    try {
      const next = await api<
        CragHostStatus & { released?: { released_codes?: string[] } }
      >(`${hostRoot}/${operation === 'claim' ? 'claim-by-order' : 'unbind'}`, {
        method: 'POST',
        body: JSON.stringify(
          operation === 'claim' ? { order_id: orderId } : {}
        ),
      })
      qc.setQueryData(queryKey, next)
      if (operation === 'claim') {
        setClaimOrderId('')
        setNotice({
          text: '已把这笔订单的额度取回到本机，剩余时间照旧。原机器上的这一份已同时解绑。',
        })
      } else {
        const count = next.released?.released_codes?.length ?? 0
        setNotice({
          text: count
            ? `本机已解绑，${count} 份额度带着剩余时间释放。在新机器上用订单号或原兑换码就能取回。`
            : '本机已解绑。没有仍在有效期内的额度可以转移。',
        })
      }
      onUpdated()
    } catch (error) {
      if (
        operation === 'claim' &&
        isApiError(error) &&
        error.code === 'auth_forbidden'
      ) {
        setNotice({
          text: describeClaimOrRedeemAuthForbidden(error, 'claim', 'crag-v2'),
          error: true,
          action: {
            label: '去重建本机标识',
            onClick: () => onTool('identity'),
          },
        })
      } else {
        setNotice({
          text:
            (isApiError(error) &&
              ((operation === 'claim' && cragOrderClaimErrors[error.code]) ||
                cragSubscriptionErrors[error.code])) ||
            '没有确认操作结果，请前往「授权与内核文件」刷新本机订阅后核对，不要重复操作。',
          error: true,
        })
      }
    } finally {
      setConfirmUnbind(false)
      setOrdersNoted(false)
      await qc.invalidateQueries({ queryKey })
      operating.current = false
      setAction(undefined)
    }
  }

  const fault = status?.credential_recovery
  const canRebuild = fault === 'host_id_collision' || fault === 'not_activated'
  const hasQuota = status?.state === 'active' || status?.state === 'expired'
  const recoverButtons = (
    <>
      {canRecover ? (
        <Button
          type='button'
          size='sm'
          variant='outline'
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
        disabled={!!action}
        loading={host.isFetching}
        onClick={() => void host.refetch()}
      >
        <RefreshCw aria-hidden='true' />
        刷新本机订阅
      </Button>
    </>
  )
  let body: ReactNode
  if (tool === 'voucher')
    body = (
      <>
        <p className={bodyText}>
          新订单会直接充入本机，不需要兑换码。这里只用来兑换以前拿到的码。
        </p>
        {syncPending ? (
          <p className={mutedText}>
            上一笔兑换还没同步完。继续同步会核对原码；新码请等它完成后再提交。
          </p>
        ) : (
          <ToolForm
            label='兑换订阅使用券'
            inputId='crag-host-redeem-code'
            field='兑换码'
            secret
            placeholder='CRAGR1.… 或 CGG1-…'
            hint='自动识别 CRAG 和 CRAG Gemini 两种码。每张码从兑换时起独立计时，没到期的额度相加。'
            value={code}
            disabled={!!action}
            submitText={action === 'redeem' ? '正在兑换…' : '兑换到本机'}
            onChange={(value) => {
              setCode(value)
              setNotice(undefined)
            }}
            onSubmit={() => void updateHost('redeem')}
          />
        )}
        <div className='flex flex-wrap gap-2'>{recoverButtons}</div>
      </>
    )
  else if (tool === 'claim')
    body = (
      <ToolForm
        label='用订单号取回 CRAG 额度'
        inputId='crag-host-claim-order-id'
        field='订单号'
        placeholder='付款时的订单号'
        hint='剩余时间会转到这台机器，不重新起算；原机器上的这一份同时解绑，不需要原机器在线。'
        value={claimOrderId}
        disabled={!!action}
        submitText={action === 'claim' ? '正在取回…' : '取回到本机'}
        onChange={(value) => {
          setClaimOrderId(value)
          setNotice(undefined)
        }}
        onSubmit={() => void moveSubscription('claim')}
      />
    )
  else if (tool === 'unbind')
    body = (
      <>
        <p className={bodyText}>
          解绑后，本机全部 CRAG
          槽会停止使用这份订阅。剩余时间会保留，之后可以用订单号在任意机器取回。只是换机器的话，直接在新机器上做「整机迁移」就行，不必先解绑。
        </p>
        <div className='flex flex-wrap items-center gap-2'>
          <Button
            type='button'
            size='sm'
            variant='destructive-outline'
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
  else if (tool === 'reclaim')
    body = (
      <>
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
  else if (tool === 'identity')
    body = (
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
          setRebuildError('')
          setConfirmRebuild(true)
        }}
      />
    )
  else
    body = (
      <>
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

  return (
    <>
      {body}
      <ToolNotice notice={notice} />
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
        handleConfirm={() => void moveSubscription('unbind')}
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
        desc='将重新生成本机标识并刷新授权凭证。重建后需要重新提交原兑换码或使用原订单号恢复订阅。'
        busy={action === 'rebuild-identity'}
        error={rebuildError}
        onClose={() => {
          if (!action) {
            setConfirmRebuild(false)
            setRebuildError('')
          }
        }}
        onConfirm={() => void rebuildIdentity()}
      />
    </>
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
        多台机器从同一个镜像克隆出来时会共用一个标识，授权服务分不清是哪一台。重建后，本机得到新的标识，再前往「凭订单号取回」输入原订单号恢复订阅，或前往「兑换码」重新提交原兑换码。请先记下订单号。
      </p>
      {fault ? (
        <p role='alert' className='text-sm text-destructive'>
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
          disabled={disabled || !canRebuild}
          onClick={onRebuild}
        >
          重建本机标识…
        </Button>
      </div>
    </>
  )
}

function GeminiHostTool({
  tool,
  host,
  onUpdated,
  onTool,
}: {
  tool: HostTool
  host: UseQueryResult<GeminiHostStatus>
  onUpdated: () => void
  onTool: (tool: ShopTool) => void
}) {
  const qc = useQueryClient()
  const [code, setCode] = useState('')
  const [claimOrderId, setClaimOrderId] = useState('')
  const [notice, setNotice] = useState<Notice & { collision?: true }>()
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
      await invalidateGeminiOrders(qc)
      onUpdated()
      setNotice({ text: 'CRAG Gemini 本机订阅状态已同步。' })
    } catch (error) {
      setNotice({
        text: isApiError(error)
          ? error.message
          : '无法同步 CRAG Gemini 本机订阅，请稍后重试。',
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
      await invalidateGeminiOrders(qc)
      setConfirmRebuild(false)
      setRebuildError('')
      onUpdated()
      setNotice({
        text: '已为本机重建 CRAG Gemini 设备标识。请前往「凭订单号取回」输入原订单号取回订阅，或前往「兑换码」重新提交原兑换码。',
        action: { label: '去凭订单号取回', onClick: () => onTool('claim') },
      })
    } catch (error) {
      setRebuildError(describeRebuildIdentityFailure(error, 'craggemini'))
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
        const result = await redeemLegacyGemini(trimmed)
        setCode('')
        setNotice({
          text: `CRAG Gemini ${result.kernel_version} 已激活。Google 账号仍需单独授权。`,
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
          text: `CRAG Gemini 兑换成功（共 ${limitLabel} 个槽位，空闲 ${availLabel} 个）。`,
        })
      }
      await invalidateGeminiOrders(qc)
      onUpdated()
    } catch (error) {
      const details = isApiError(error)
        ? (error.details as
            { recovery?: unknown; authority_request_id?: unknown } | undefined)
        : undefined
      const authForbidden = isApiError(error) && error.code === 'auth_forbidden'
      const collision =
        authForbidden &&
        (details?.recovery === 'host_id_collision' ||
          details?.recovery === 'not_activated')
      const requestId =
        typeof details?.authority_request_id === 'string'
          ? `（请求 ID：${details.authority_request_id}）`
          : ''
      setNotice({
        text: authForbidden
          ? describeClaimOrRedeemAuthForbidden(error, 'redeem', 'craggemini')
          : isApiError(error)
            ? `${error.message}${requestId}`
            : 'CRAG Gemini 兑换失败，请检查兑换码后重试。',
        error: true,
        ...(authForbidden
          ? {
              action: {
                label: '去重建本机标识',
                onClick: () => onTool('identity'),
              },
            }
          : {}),
        ...(collision ? { collision: true as const } : {}),
      })
    } finally {
      await qc.invalidateQueries({
        queryKey: geminiCragSubscriptionQueryOptions().queryKey,
      })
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
      await invalidateGeminiOrders(qc)
      setClaimOrderId('')
      onUpdated()
      setNotice({ text: '已通过订单号将 CRAG Gemini 订阅取回到当前宿主机。' })
    } catch (error) {
      if (isApiError(error) && error.code === 'auth_forbidden') {
        setNotice({
          text: describeClaimOrRedeemAuthForbidden(
            error,
            'claim',
            'craggemini'
          ),
          error: true,
          collision: true,
          action: {
            label: '去重建本机标识',
            onClick: () => onTool('identity'),
          },
        })
      } else {
        setNotice({
          text: isApiError(error)
            ? error.message
            : '无法通过该订单号取回 CRAG Gemini 订阅，请核对订单号后重试。',
          error: true,
        })
      }
    } finally {
      await qc.invalidateQueries({
        queryKey: geminiCragSubscriptionQueryOptions().queryKey,
      })
      operating.current = false
      setAction(undefined)
    }
  }

  const fault = status?.credential_recovery
  const canRebuild =
    fault === 'host_id_collision' ||
    fault === 'not_activated' ||
    !!notice?.collision
  let body: ReactNode
  if (tool === 'voucher')
    body = (
      <>
        <p className={bodyText}>
          新订单会直接充入本机，不需要兑换码。这里只用来兑换以前拿到的码。
        </p>
        <ToolForm
          label='兑换 CRAG Gemini 订阅码'
          inputId='gemini-host-redeem-code'
          field='兑换码'
          secret
          placeholder='CRAGR1.… 或 CGG1-…'
          hint='支持一次性使用权券、按月槽位券（CRAGR1.…，可多码叠加）和旧版内核码（CGG1-…）。'
          value={code}
          disabled={!!action}
          submitText={action === 'redeem' ? '正在兑换…' : '兑换到本机'}
          onChange={(value) => {
            setCode(value)
            setNotice(undefined)
          }}
          onSubmit={() => void redeemVoucher()}
        />
      </>
    )
  else if (tool === 'claim')
    body = (
      <ToolForm
        label='用订单号取回 CRAG Gemini 订阅'
        inputId='gemini-host-claim-order-id'
        field='订单号'
        placeholder='付款时的订单号'
        hint='旧机器重装或损毁时，凭原订单号就能取回剩余时间和槽位。'
        value={claimOrderId}
        disabled={!!action}
        submitText={action === 'claim' ? '正在取回…' : '取回到本机'}
        onChange={(value) => {
          setClaimOrderId(value)
          setNotice(undefined)
        }}
        onSubmit={() => void claimOrder()}
      />
    )
  else if (tool === 'unbind')
    body = (
      <>
        <p className={bodyText}>
          CRAG Gemini
          目前没有整机解绑。要换机器，请用「整机迁移」；要腾出单个槽位，在环境列表里释放即可。
        </p>
        <div className='flex flex-wrap gap-2'>
          <Button
            type='button'
            size='sm'
            variant='outline'
            onClick={() => onTool('migrate')}
          >
            去整机迁移
          </Button>
          <Button size='sm' variant='ghost' asChild>
            <Link to='/import' search={{ tab: 'gemini' }}>
              管理环境
            </Link>
          </Button>
        </div>
      </>
    )
  else if (tool === 'reclaim')
    body = (
      <p className={bodyText}>
        {!status
          ? '暂时读不到本机订阅，请刷新后再看。'
          : status.reclaim_supported
            ? '已启用。释放或删除的环境会立即让出槽位，不需要手动处理。'
            : '当前内核文件还不支持自动让出槽位，请在「授权与内核文件」里更新。'}
      </p>
    )
  else if (tool === 'identity')
    body = (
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
          setRebuildError('')
          setConfirmRebuild(true)
        }}
      />
    )
  else
    body = (
      <>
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

  return (
    <>
      {body}
      <ToolNotice notice={notice} />
      <RebuildIdentityDialog
        open={confirmRebuild}
        title='重建 CRAG Gemini 设备标识？'
        desc='将重新生成本机 CRAG Gemini 设备标识并刷新凭证。重建后请重新提交原兑换码或凭原订单号取回订阅。'
        busy={action === 'rebuild-identity'}
        error={rebuildError}
        onClose={() => {
          if (!action) {
            setConfirmRebuild(false)
            setRebuildError('')
          }
        }}
        onConfirm={() => void rebuildIdentity()}
      />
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
        <Button size='sm' variant='outline' asChild>
          <Link to='/crag-purchase'>打开免登录订单</Link>
        </Button>
      </div>
    </>
  )
}

/** 「高级工具」：先选一项再显示内容，没选时不发任何请求。 */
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
  const { tool, onTool } = ctx
  const isGemini = product === 'craggemini'
  return (
    <section className='min-w-0 space-y-3'>
      <h3 className='text-sm font-semibold'>高级工具</h3>
      <nav aria-label='高级工具' className='grid gap-3 md:grid-cols-3'>
        {toolGroups.map(([group, items]) => (
          <div key={group} className='min-w-0'>
            <h4 className='mb-1 text-[13px] text-muted-foreground'>{group}</h4>
            <ul className='grid gap-1'>
              {items.map(([key, name, note]) => (
                <li key={key}>
                  <button
                    type='button'
                    data-tool={key}
                    aria-current={key === tool ? 'true' : undefined}
                    className={join(
                      'flex min-h-11 w-full cursor-pointer flex-wrap items-baseline gap-x-2 rounded-lg border px-3 py-2 text-start text-sm transition-colors outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50',
                      key === tool
                        ? 'border-select-border bg-select-surface text-select-fg'
                        : 'hover:bg-foreground/4'
                    )}
                    onClick={() => onTool(key)}
                  >
                    <span className='font-medium'>{name}</span>
                    <span
                      className={
                        key === tool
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
      {tool ? (
        <div
          id='crag-tool'
          tabIndex={-1}
          role='group'
          aria-label={toolName(tool)}
          className='grid min-w-0 scroll-mt-20 gap-3 rounded-lg border p-4 outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50'
        >
          {tool === 'renew' || tool === 'migrate' ? (
            <CragCloudOrdersPanel
              key={`${product}:${tool}`}
              view={tool}
              product={product}
              host={isGemini ? undefined : host.data}
              hostIdOverride={isGemini ? geminiHost.data?.host_id : undefined}
              channels={ctx.channels}
              busy={ctx.busy}
              onRenewOrder={ctx.onRenewOrder}
              onHostChanged={onHostChanged}
            />
          ) : (
            <>
              <h4 className='text-sm font-semibold'>{toolName(tool)}</h4>
              {tool === 'device' ? (
                <DeviceOrdersTool />
              ) : isGemini ? (
                <GeminiHostTool
                  key={tool}
                  tool={tool}
                  host={geminiHost}
                  onUpdated={onHostChanged}
                  onTool={onTool}
                />
              ) : (
                <CragHostTool
                  key={tool}
                  tool={tool}
                  host={host}
                  onUpdated={onHostChanged}
                  onTool={onTool}
                />
              )}
            </>
          )}
        </div>
      ) : null}
    </section>
  )
}
