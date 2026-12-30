import { useId, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { api, isApiError } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { CragDeviceIdentity } from './crag-device-identity'
import { CragQuotaGrants } from './crag-quota-grants'
import { CragRuntimeCounts } from './crag-runtime-counts'
import {
  cragCredentialRecoveryFaults,
  cragHostMigrateErrors,
  cragOrderClaimErrors,
  cragSubscriptionErrors,
  describeClaimOrRedeemAuthForbidden,
  describeRebuildIdentityFailure,
} from './crag-subscription-errors'
import {
  cragHostOrdersQueryOptions,
  cragHostStatusQueryOptions,
  vmCragLicenseQueryOptions,
  type CragHostStatus,
} from './queries'

const root = '/api/panel/crag-subscription'

export function CragHostSubscription({ vmId }: { vmId: string }) {
  const id = useId()
  const qc = useQueryClient()
  const options = cragHostStatusQueryOptions()
  const host = useQuery(options)
  const [working, setWorking] = useState(false)
  const [notice, setNotice] = useState<{ text: string; error?: boolean }>()
  const status = host.data
  const pending = status?.state === 'sync_pending'
  const busy = host.isFetching || working

  async function perform(
    action:
      | 'bind'
      | 'recover'
      | 'unbind'
      | 'claim-by-order'
      | 'rebuild-identity'
      | 'migrate',
    payload?: Record<string, unknown>
  ) {
    if (busy) return
    setWorking(true)
    setNotice(undefined)
    try {
      if (action === 'bind') {
        await api<{ seat: number }>(
          `/api/panel/vms/${encodeURIComponent(vmId)}/crag-license/bind`,
          {
            method: 'POST',
            body: '{}',
          }
        )
        setNotice({
          text: '本槽已绑定，开始运行调度后计入使用中的槽位。如内核尚未加载授权，请重启本槽。',
        })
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
      }
    } catch (error) {
      if (action === 'rebuild-identity') {
        setNotice({
          text: describeRebuildIdentityFailure(error, 'crag-v2'),
          error: true,
        })
      } else if (
        action === 'claim-by-order' &&
        isApiError(error) &&
        error.code === 'auth_forbidden'
      ) {
        setNotice({
          text: describeClaimOrRedeemAuthForbidden(error, 'claim', 'crag-v2'),
          error: true,
        })
      } else {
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
      }
    } finally {
      await Promise.all([
        qc.invalidateQueries({ queryKey: options.queryKey }),
        qc.invalidateQueries({
          queryKey: cragHostOrdersQueryOptions().queryKey,
        }),
        qc.invalidateQueries({
          queryKey: vmCragLicenseQueryOptions(vmId).queryKey,
        }),
      ])
      setWorking(false)
    }
  }

  return (
    <section
      className='min-w-0 space-y-3 border-t pt-4'
      aria-labelledby={`${id}-heading`}
      aria-busy={busy}
    >
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <h4 id={`${id}-heading`} className='text-sm font-medium'>
          宿主订阅（按槽位计）
        </h4>
        <Button
          type='button'
          variant='ghost'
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
              variant='outline'
              size='sm'
              disabled={busy}
              onClick={() => void perform('rebuild-identity')}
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
      {notice ? (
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
          : '切换到 CRAG 内核不占槽位。只有绑定订阅且正在运行调度的 CRAG 槽计入使用中的槽位；在主控购买一次后，本机与集群所有节点的 Docker、KVM 槽自动共用同一份额度，节点上无需重复购买或兑换。用满后在主控继续充值即可；绑定不会自动启动或重启槽位。'}
      </p>
      <CragQuotaGrants status={host.isError ? undefined : status} />
      <CragDeviceIdentity
        status={host.isError ? undefined : status}
        busy={busy}
        onUnbind={() => void perform('unbind')}
        onClaim={(orderId) =>
          void perform('claim-by-order', { order_id: orderId })
        }
        onMigrateHost={(fromHostId, proof) =>
          void perform('migrate', { from_host_id: fromHostId, proof })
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
