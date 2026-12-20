import {
  useEffect,
  useId,
  useRef,
  useState,
  type FormEvent,
  type RefObject,
} from 'react'
import { api, isApiError } from '@/lib/api'
import { isGeminiHostIssue } from '@/lib/gemini-recovery'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { useGeminiWrite } from '@/features/import/gemini-operations'
import { GeminiMaintenanceLink } from '@/features/settings/gemini-maintenance-link'

type SubscriptionRedeemResult = {
  host_id?: string | null
  active: boolean
  slot_limit: number | 'unlimited'
  used_slots?: number | null
  available_slots?: number | null
  expires_at?: number | null
  quota_grants?: Array<{ expires_at: number; slot_limit?: number | null }>
}

const KNOWN_REDEEM_ERROR_CODES = new Set([
  'slot_limit_reached',
  'host_subscription_inactive',
  'host_binding_conflict',
  'redeem_unavailable',
  'host_redeem_conflict',
  'issuer_mismatch',
  'payload_key_unknown',
  'payload_key_conflict',
  'renewal_unavailable',
  'host_transfer_cooldown',
  'request_conflict',
  'invalid_request',
  'not_found',
  'auth_forbidden',
])

function isDisplayableRedeemError(code?: string) {
  return Boolean(
    code &&
    (code.startsWith('gemini_') ||
      code.startsWith('license_') ||
      KNOWN_REDEEM_ERROR_CODES.has(code))
  )
}

function startHostTracking(id?: string | null) {
  return { id, lastId: id, changes: 0 }
}

export function GeminiRedeemDialog({
  mode = 'legacy_release',
  triggerVisible = true,
  triggerLabel,
  returnFocusTo,
  confirmDiscard = false,
  syncPending = false,
  hostId,
  onDirtyChange,
  onRedeemed,
}: {
  mode?: 'legacy_release' | 'crag_subscription'
  triggerVisible?: boolean
  triggerLabel?: string
  returnFocusTo?: RefObject<HTMLElement | null>
  confirmDiscard?: boolean
  syncPending?: boolean
  hostId?: string | null
  onDirtyChange?: (dirty: boolean) => void
  onRedeemed: () => void
}) {
  const isSubscriptionMode = mode === 'crag_subscription'
  const [open, setOpen] = useState(false)
  const [code, setCode] = useState('')
  const [success, setSuccess] = useState<{
    message: string
    hostId?: string | null
  }>()
  const [redeemError, setError] = useState<{
    message: string
    code?: string
    recovery?: string
    requestId?: string
  } | null>(null)
  const [pending, setPending] = useState(false)
  const [rebuilding, setRebuilding] = useState(false)
  const [confirmRebuild, setConfirmRebuild] = useState(false)
  const [rebuildError, setRebuildError] = useState<string | null>(null)
  const [rebuildNotice, setRebuildNotice] = useState<string>()
  const [requestHost, setRequestHost] = useState(startHostTracking(hostId))
  const changes = requestHost.changes + Number(requestHost.lastId !== hostId)
  const hostChanged = changes > 0
  const originalHost = requestHost.id || '（ID 未提供）'
  let successMessage = success?.message
  if (success && (hostChanged || hostId)) {
    // 重建后的兑换回执可能比库存更早拿到新 ID。库存追上回执后才能显示名额。
    const resultHost = success.hostId || requestHost.id
    const matches = resultHost === hostId
    const label = !matches && resultHost === requestHost.id ? '原宿主' : '宿主'
    const receipt = `兑换已成功。该结果属于${label} ${resultHost || '（ID 未提供）'}。`
    if (!matches || changes > 1) {
      successMessage = `${receipt}请在「管理宿主订阅」查看当前宿主的状态和剩余名额。`
    } else if (hostChanged) {
      successMessage = `${receipt}${success.message}`
    }
  }
  const error = hostChanged ? null : redeemError
  let notice = rebuildNotice
  if (hostChanged && !rebuilding) {
    if (rebuildNotice) {
      notice = `设备标识重建已成功。该结果属于原宿主 ${originalHost}，请核对当前宿主状态。`
    } else if (rebuildError) {
      notice = `原宿主 ${originalHost} 的设备标识重建未成功。宿主已变化，请核对当前宿主状态。`
    } else if (redeemError?.recovery === 'host_id_collision') {
      notice = `原宿主 ${originalHost} 的冲突提示已失效。宿主已变化，请重新提交兑换码。`
    } else if (redeemError) {
      notice = `宿主已变化。请先核对原宿主 ${originalHost} 的兑换结果，再决定是否重试。`
    }
  }
  const submitLocked = useRef(false)
  const rebuildingRef = useRef(false)
  const done = useRef<HTMLButtonElement>(null)
  const [discardOpen, setDiscardOpen] = useState(false)
  const codeInput = useRef<HTMLInputElement>(null)
  const trigger = useRef<HTMLButtonElement>(null)
  const discardTarget = useRef<HTMLElement | null>(null)
  const codeId = useId()
  const begin = useGeminiWrite()

  const dirty = Boolean(code)
  useEffect(() => onDirtyChange?.(dirty), [dirty, onDirtyChange])
  useEffect(() => () => onDirtyChange?.(false), [onDirtyChange])
  useEffect(() => {
    if (success) done.current?.focus()
  }, [success])
  useEffect(() => {
    // 区分库存首次追上重建后的宿主与多次切换后重新出现的相同 ID。
    if (requestHost.lastId !== hostId) {
      setRequestHost({ ...requestHost, lastId: hostId, changes })
    }
  }, [hostId, requestHost, changes])
  useEffect(() => {
    if (!hostChanged || rebuilding || !redeemError) return
    setConfirmRebuild(false)
    if (document.activeElement === document.body) codeInput.current?.focus()
  }, [hostChanged, rebuilding, redeemError])

  async function rebuildIdentity() {
    if (
      !confirmRebuild ||
      hostChanged ||
      error?.code !== 'auth_forbidden' ||
      error.recovery !== 'host_id_collision' ||
      rebuildingRef.current ||
      submitLocked.current ||
      pending
    )
      return
    rebuildingRef.current = true
    setRequestHost(startHostTracking(hostId))
    const finish = begin?.('重建设备标识')
    setRebuilding(true)
    setRebuildError(null)
    setRebuildNotice(undefined)
    try {
      await api('/api/panel/gemini/crag-subscription/rebuild-identity', {
        method: 'POST',
        body: '{}',
      })
      finish?.('success')
      setConfirmRebuild(false)
      setRebuildError(null)
      setError(null)
      setRebuildNotice(
        '已为本机重建 CRAGGemini 设备标识，请点击下方按钮重新提交兑换码。'
      )
      onRedeemed()
    } catch (failure) {
      finish?.('error')
      setRebuildError(
        isApiError(failure) && isDisplayableRedeemError(failure.code)
          ? failure.message
          : '重建设备标识失败，请稍后重试。'
      )
    } finally {
      rebuildingRef.current = false
      setRebuilding(false)
    }
  }

  async function redeem(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const trimmed = code.trim()
    if (
      submitLocked.current ||
      rebuildingRef.current ||
      syncPending ||
      confirmRebuild ||
      !trimmed ||
      success
    )
      return
    submitLocked.current = true
    // 提交按钮即将禁用，详情内的只读输入仍能接住焦点，失败后可直接重试。
    if (begin) codeInput.current?.focus({ preventScroll: true })
    setPending(true)
    setRequestHost(startHostTracking(hostId))
    setError(null)
    setRebuildError(null)
    setRebuildNotice(undefined)
    const useSubscriptionEndpoint =
      trimmed.startsWith('CRAGR1.') ||
      (isSubscriptionMode && !trimmed.startsWith('CGG1-'))
    const finish = begin?.(
      useSubscriptionEndpoint ? 'CRAGGemini 兑换' : '兑换 CRAGGemini 内核'
    )
    try {
      if (useSubscriptionEndpoint) {
        const result = await api<SubscriptionRedeemResult>(
          '/api/panel/gemini/crag-subscription/redeem',
          { method: 'POST', body: JSON.stringify({ redemption_code: trimmed }) }
        )
        const limitLabel =
          result.slot_limit === 'unlimited' ? '不限' : String(result.slot_limit)
        const availableLabel =
          result.available_slots != null ? String(result.available_slots) : '—'
        const stackedSuffix =
          result.quota_grants && result.quota_grants.length > 1
            ? `，当前已叠加 ${result.quota_grants.length} 张有效兑换码`
            : ''
        setCode('')
        setSuccess({
          hostId: result.host_id?.trim(),
          message: `CRAGGemini 宿主订阅已激活（授权额度 ${limitLabel}，可用授权名额 ${availableLabel}${stackedSuffix}）。请为需要的 Google OAuth 环境绑定授权名额。`,
        })
      } else {
        const result = await api<{ kernel_version: string }>(
          '/api/panel/gemini/payload/redeem',
          { method: 'POST', body: JSON.stringify({ redemption_code: trimmed }) }
        )
        setCode('')
        setSuccess({
          message: `CRAGGemini ${result.kernel_version} 已激活。Google 账号仍需单独授权。`,
        })
      }
      finish?.('success')
      onRedeemed()
    } catch (failure) {
      // 失败可重试；成功后保持锁定，直到关闭结果窗并清空本轮输入。
      submitLocked.current = false
      finish?.('error')
      const details = isApiError(failure)
        ? (failure.details as
            { recovery?: unknown; authority_request_id?: unknown } | undefined)
        : undefined
      const recovery =
        typeof details?.recovery === 'string' ? details.recovery : undefined
      const requestId =
        typeof details?.authority_request_id === 'string'
          ? details.authority_request_id
          : undefined
      setError({
        message:
          isApiError(failure) && isDisplayableRedeemError(failure.code)
            ? recovery === 'host_id_collision'
              ? '检测到本机 CRAGGemini 设备标识与其他主机冲突（常见于克隆镜像未重置 machine-id）。可点击下方「重建设备标识」后重新兑换。'
              : failure.message
            : '无法确认兑换结果，请重试。',
        code: isApiError(failure) ? failure.code : undefined,
        recovery,
        requestId,
      })
    } finally {
      setPending(false)
    }
  }

  function close() {
    submitLocked.current = false
    setDiscardOpen(false)
    setCode('')
    setError(null)
    setConfirmRebuild(false)
    setRebuildError(null)
    setRebuildNotice(undefined)
    setSuccess(undefined)
    setOpen(false)
  }

  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if ((submitLocked.current && !success) || rebuildingRef.current) return
        if (next) return setOpen(true)
        if (confirmDiscard && code) {
          discardTarget.current = codeInput.current
          return setDiscardOpen(true)
        }
        close()
      }}
    >
      {triggerVisible && !syncPending ? (
        <DialogTrigger asChild>
          <Button ref={trigger} type='button' size='sm' variant='outline'>
            {triggerLabel ??
              (isSubscriptionMode ? '兑换 CRAGGemini 订阅' : '兑换 CRAGGemini')}
          </Button>
        </DialogTrigger>
      ) : null}
      <DialogContent
        showCloseButton={!pending && !rebuilding}
        onCloseAutoFocus={(event) => {
          if ((!triggerVisible || syncPending) && returnFocusTo?.current) {
            event.preventDefault()
            returnFocusTo.current.focus()
          }
        }}
      >
        <DialogHeader>
          <DialogTitle>
            {isSubscriptionMode ? '兑换 CRAGGemini 订阅' : '兑换 CRAGGemini'}
          </DialogTitle>
          <DialogDescription>
            {isSubscriptionMode
              ? '输入 CRAGGemini 宿主机兑换码（CRAGR1.…，支持 1个月/10槽可叠加码与 7天/10槽测试码）以开通或叠加授权名额，不占用 Claude CRAG 槽位。'
              : '支持 CRAGGemini 兑换码（CRAGR1.…，含 1个月/10槽可叠加码与 7天/10槽测试码）或旧版内核授权码（CGG1-…），不占用 Claude CRAG 槽位。'}
          </DialogDescription>
        </DialogHeader>
        {success ? (
          <>
            <p role='status' className='text-sm wrap-anywhere'>
              {successMessage}
            </p>
            <DialogFooter>
              <DialogClose asChild>
                <Button ref={done} type='button'>
                  完成
                </Button>
              </DialogClose>
            </DialogFooter>
          </>
        ) : (
          <form
            autoComplete='off'
            onSubmit={(event) => void redeem(event)}
            className='grid gap-4'
          >
            <div className='grid gap-2'>
              <Label htmlFor={codeId}>
                {isSubscriptionMode ? 'CRAGGemini 订阅码' : 'CRAGGemini 兑换码'}
              </Label>
              {syncPending ? (
                <p role='status' className='text-sm text-muted-foreground'>
                  宿主订阅正在同步。同步完成后可继续兑换。
                </p>
              ) : null}
              <Input
                id={codeId}
                ref={codeInput}
                type='password'
                autoComplete='off'
                spellCheck={false}
                maxLength={128}
                value={code}
                disabled={rebuilding}
                readOnly={pending || rebuilding}
                onChange={(event) => {
                  setCode(event.target.value)
                  if (confirmRebuild) {
                    setConfirmRebuild(false)
                    setRebuildError(null)
                  }
                }}
                aria-invalid={Boolean(error)}
                aria-describedby={error ? `${codeId}-error` : undefined}
                required
              />
              {notice ? (
                <p
                  role='status'
                  className='text-sm wrap-anywhere text-muted-foreground'
                >
                  {notice}
                </p>
              ) : null}
              {error ? (
                <div className='space-y-1.5'>
                  <p
                    id={`${codeId}-error`}
                    role='alert'
                    className='text-sm text-destructive'
                  >
                    {error.message}
                    {error.requestId ? `（请求 ID：${error.requestId}）` : ''}
                  </p>
                  {error.code === 'auth_forbidden' &&
                  error.recovery === 'host_id_collision' ? (
                    <Button
                      type='button'
                      size='sm'
                      variant='destructive-outline'
                      disabled={pending || rebuilding}
                      onClick={() => {
                        setRebuildError(null)
                        setConfirmRebuild(true)
                      }}
                    >
                      重建设备标识
                    </Button>
                  ) : null}
                  {isGeminiHostIssue(error.code) ? (
                    <GeminiMaintenanceLink />
                  ) : null}
                </div>
              ) : null}
            </div>
            <DialogFooter>
              <DialogClose asChild>
                <Button
                  type='button'
                  variant='outline'
                  disabled={pending || rebuilding}
                >
                  取消
                </Button>
              </DialogClose>
              <Button
                type='submit'
                loading={pending}
                disabled={pending || rebuilding || syncPending || !code.trim()}
              >
                {pending
                  ? '正在验签并兑换…'
                  : isSubscriptionMode
                    ? '兑换订阅'
                    : '确认兑换'}
              </Button>
            </DialogFooter>
          </form>
        )}
      </DialogContent>
      {confirmDiscard ? (
        <ConfirmDialog
          open={discardOpen}
          onOpenChange={setDiscardOpen}
          title='放弃兑换码？'
          desc='关闭后将清空已输入的兑换码。'
          cancelBtnText='继续编辑'
          confirmText='放弃并关闭'
          returnFocusRef={discardTarget}
          destructive
          handleConfirm={() => {
            // 同时退出两层焦点锁时，两层都应把焦点交给父窗的可见按钮。
            discardTarget.current =
              trigger.current ?? returnFocusTo?.current ?? null
            close()
          }}
        />
      ) : null}
      <ConfirmDialog
        open={confirmRebuild && (!hostChanged || rebuilding)}
        onOpenChange={(next) => {
          if (!rebuildingRef.current) {
            setConfirmRebuild(next)
            if (!next) setRebuildError(null)
          }
        }}
        title='重建 CRAGGemini 设备标识？'
        desc='重建后将重新生成本机标识并刷新授权；如与其他宿主机冲突，请重交兑换码或按订单号取回。'
        confirmText='确认重建设备标识'
        cancelBtnText='取消'
        destructive
        isLoading={rebuilding}
        disabled={hostChanged}
        returnFocusRef={begin ? codeInput : undefined}
        handleConfirm={() => void rebuildIdentity()}
      >
        {rebuildError ? (
          <p role='alert' className='text-sm text-destructive'>
            {rebuildError}
          </p>
        ) : null}
      </ConfirmDialog>
    </Dialog>
  )
}
