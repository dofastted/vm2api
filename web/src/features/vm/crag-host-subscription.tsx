import { useId, useState, useRef, useEffect } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { toast } from 'sonner'
import { api, isApiError } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { CragDeviceIdentity } from './crag-device-identity'
import { CragQuotaGrants } from './crag-quota-grants'
import { CragRuntimeCounts } from './crag-runtime-counts'
import {
  cragCredentialRecoveryFaults,
  cragHostMigrateErrors,
  cragOrderClaimErrors,
  cragSubscriptionErrors,
} from './crag-subscription-errors'
import {
  cragHostOrdersQueryOptions,
  cragHostStatusQueryOptions,
  vmCragLicenseQueryOptions,
  type CragHostStatus,
} from './queries'
import { VmDialogPending } from './vm-dialog-actions'

const root = '/api/panel/crag-subscription'

const operations = {
  bind: '绑定本槽',
  recover: '继续同步',
  unbind: '注销本机订阅',
  'claim-by-order': '按订单迁入',
  'rebuild-identity': '重建设备标识',
  migrate: '整机迁移',
}
type Action = keyof typeof operations
export function CragHostSubscription({
  vmId,
  slotDialog = false,
}: {
  vmId: string
  slotDialog?: boolean
}) {
  const id = useId()
  const qc = useQueryClient()
  const options = cragHostStatusQueryOptions()
  const host = useQuery(options)
  const lock = useRef(false)
  const [rebuild, setRebuild] = useState<string | null>(null)
  const [notice, setNotice] = useState<{ text: string; error?: boolean }>()
  const status = host.data
  const pending = status?.state === 'sync_pending'
  // 订阅状态变化需要重新确认，但迁移表单只在宿主变化时重置。
  const lastHost = useRef<{ key?: string; uuid?: string }>({})
  const uuid = status?.device_uuid
  const hostKey =
    status?.host_id ||
    (uuid && uuid !== lastHost.current.uuid ? uuid : lastHost.current.key)
  useEffect(() => {
    lastHost.current = {
      key: hostKey,
      uuid:
        uuid ||
        (lastHost.current.key === hostKey ? lastHost.current.uuid : undefined),
    }
  }, [hostKey, uuid])
  const identity = JSON.stringify([
    hostKey,
    status?.credential_recovery,
    status?.state,
    status?.expires_at,
  ])
  const [resultHost, setResultHost] = useState<string>()
  const report = (action: Action, success: boolean, hostId?: string) => {
    if (slotDialog)
      toast[success ? 'success' : 'error'](
        `${hostId || vmId} · ${operations[action]}${success ? '成功' : '失败'}（槽位 ${vmId}）`
      )
  }
  const mutation = useMutation({
    meta: { vmWrite: slotDialog ? vmId : undefined },
    gcTime: 0,
    mutationFn: async ({
      action,
      payload,
    }: {
      action: Action
      origin?: string
      payload?: Record<string, unknown>
    }) => {
      if (action === 'bind') {
        const result = await api<{ seat: number; host_id?: string }>(
          `/api/panel/vms/${encodeURIComponent(vmId)}/crag-license/bind`,
          {
            method: 'POST',
            body: '{}',
          }
        )
        setNotice({
          text: '本槽已绑定，开始运行调度后计入使用中的槽位。如内核尚未加载授权，请重启本槽。',
        })
        return result.host_id
      } else if (action === 'migrate') {
        const result = await api<{
          migrated_vouchers: number
          migrated_orders: number
          status?: CragHostStatus
        }>(`${root}/migrate`, {
          method: 'POST',
          body: JSON.stringify(payload ?? {}),
        })
        if (result.status) qc.setQueryData(options.queryKey, result.status)
        setNotice({
          text: `已完成整机迁移：已迁入 ${result.migrated_vouchers} 张兑换券与 ${result.migrated_orders} 笔历史订单，原宿主机已自动解绑。`,
        })
        return result.status?.host_id
      } else {
        const next = await api<
          CragHostStatus & { released?: { released_codes?: string[] } }
        >(`${root}/${action}`, {
          method: 'POST',
          body: JSON.stringify(payload ?? {}),
        })
        qc.setQueryData(options.queryKey, next)
        if (action === 'unbind') {
          // 说清被释放的张数，因为能迁走的恰好是这些。
          const count = next.released?.released_codes?.length ?? 0
          setNotice({
            text: count
              ? `本机订阅已注销，${count} 张兑换券已释放并保留剩余时长。在新机器上用宿主机 ID 迁移、订单号或原券码即可继承。`
              : '本机订阅已注销。没有仍在有效期内的兑换券可供转移。',
          })
        }
        if (action === 'claim-by-order') {
          setNotice({
            text: '已把该订单的兑换券迁到本机，剩余时长照旧。原机器上这张券的额度已同时解绑。',
          })
        }
        if (action === 'rebuild-identity') {
          setNotice({
            text: '已为本机重建设备标识。请重新提交原兑换码或通过「从其他设备迁移」输入原订单号恢复订阅。',
          })
        }
        return next.host_id
      }
    },
    onSuccess: (hostId, { action, origin }) => {
      setRebuild(null)
      setResultHost(hostId ?? origin)
      report(action, true, hostId ?? origin)
    },
    onError: (error, { action, origin }) => {
      setResultHost(origin)
      report(action, false, origin)
      setNotice({
        text:
          (isApiError(error) &&
            // 迁移路径下 not_found / redeem_unavailable 的含义与别处不同，
            // 先查它独有的文案，再回落到按码索引的通用表。
            ((action === 'claim-by-order' &&
              cragOrderClaimErrors[error.code]) ||
              (action === 'migrate' && cragHostMigrateErrors[error.code]) ||
              cragSubscriptionErrors[error.code])) ||
          '无法确认订阅操作，请检查连接后重试。',
        error: true,
      })
    },
    onSettled: async () => {
      await Promise.all([
        qc.invalidateQueries({ queryKey: options.queryKey }),
        qc.invalidateQueries({
          queryKey: cragHostOrdersQueryOptions().queryKey,
        }),
        qc.invalidateQueries({
          queryKey: vmCragLicenseQueryOptions(vmId).queryKey,
        }),
      ])
    },
  })
  const busy = host.isFetching || mutation.isPending
  useEffect(() => {
    if (rebuild && rebuild !== identity && !busy) setRebuild(null)
  }, [rebuild, identity, busy])
  async function perform(action: Action, payload?: Record<string, unknown>) {
    if (busy || lock.current) return false
    lock.current = true
    setNotice(undefined)
    setResultHost(undefined)
    try {
      await mutation.mutateAsync({
        action,
        payload,
        origin: slotDialog ? hostKey : status?.host_id,
      })
      return true
    } catch {
      // 具体错误由 mutation 的 onError 映射并显示。
      return false
    } finally {
      lock.current = false
    }
  }

  return (
    <section
      className='min-w-0 space-y-3 border-t pt-4'
      aria-labelledby={`${id}-heading`}
      aria-busy={busy}
    >
      <VmDialogPending pending={slotDialog && mutation.isPending} />
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <h4 id={`${id}-heading`} className='text-sm font-medium'>
          宿主订阅（按槽位计）
        </h4>
        <Button
          type='button'
          variant='outline'
          disabled={busy}
          onClick={() =>
            pending ? void perform('recover') : void host.refetch()
          }
        >
          {pending ? '继续同步' : '刷新订阅'}
        </Button>
      </div>
      <CragRuntimeCounts status={host.isError ? undefined : status} />
      {status?.credential_recovery ? (
        <div className='space-y-2'>
          <p role='alert' className='text-sm text-destructive'>
            {cragCredentialRecoveryFaults[status.credential_recovery] ??
              cragSubscriptionErrors.auth_forbidden}
          </p>
          {status.credential_recovery === 'host_id_collision' ||
          status.credential_recovery === 'not_activated' ? (
            <Button
              type='button'
              variant='destructive-outline'
              size='sm'
              disabled={busy}
              onClick={() =>
                slotDialog
                  ? setRebuild(identity)
                  : void perform('rebuild-identity')
              }
            >
              重建设备标识
            </Button>
          ) : null}
        </div>
      ) : null}
      {host.isError ? (
        <p role='alert' className='text-sm text-destructive'>
          读取失败。请刷新订阅后重试。
        </p>
      ) : null}
      {notice &&
      (!resultHost ||
        resultHost === (slotDialog ? hostKey : status?.host_id)) ? (
        <p
          role={notice.error ? 'alert' : 'status'}
          className={notice.error ? 'text-sm text-destructive' : 'text-sm'}
        >
          {notice.text}
        </p>
      ) : null}
      <p className='text-sm text-muted-foreground'>
        {pending
          ? '上次订阅变更尚未同步。已在运行的槽不受影响；请点「继续同步」完成后，再进行新的绑定或兑换。'
          : '切换到 CRAG 内核不占槽位。只有绑定订阅且正在运行调度的 CRAG 槽计入使用中的槽位；本机与集群的 Docker、KVM 槽共用同一份充值可用槽位，用满后继续充值即可。绑定不会自动启动或重启槽位。'}
      </p>
      <CragQuotaGrants status={host.isError ? undefined : status} />
      {slotDialog && (
        <ConfirmDialog
          open={rebuild !== null && rebuild === identity}
          onOpenChange={() => setRebuild(null)}
          title='重建设备标识？'
          desc={`将重建宿主 ${status?.host_id || status?.device_uuid || vmId} 的设备标识，之后需要重新提交兑换码或恢复订阅。`}
          destructive
          confirmText='重建标识'
          isLoading={mutation.isPending}
          handleConfirm={() => {
            if (rebuild === identity) void perform('rebuild-identity')
          }}
        >
          {notice?.error && <p role='alert'>{notice.text}</p>}
        </ConfirmDialog>
      )}
      <CragDeviceIdentity
        key={slotDialog ? hostKey : undefined}
        confirmationVersion={slotDialog ? identity : undefined}
        slotDialog={slotDialog}
        error={notice?.error ? notice.text : undefined}
        onStart={() => setNotice(undefined)}
        status={host.isError ? undefined : status}
        busy={busy}
        onUnbind={() => perform('unbind')}
        onClaim={(orderId) => perform('claim-by-order', { order_id: orderId })}
        onMigrateHost={(fromHostId, proof) =>
          perform('migrate', { from_host_id: fromHostId, proof })
        }
      />
      {status?.state === 'active' ? (
        <Button
          type='button'
          variant='outline'
          disabled={busy || host.isError}
          onClick={() => void perform('bind')}
        >
          用现有订阅绑定本槽
        </Button>
      ) : null}
    </section>
  )
}
