import type { ReactNode } from 'react'
import { Badge } from '@/components/ui/badge'
import type { CragHostStatus, CragRuntimeVm } from './queries'

export const numberLabel = (value: number | 'unlimited' | null | undefined) =>
  value === 'unlimited' ? '不限' : (value ?? '待核对')

export const dateTime = new Intl.DateTimeFormat('zh-CN', {
  dateStyle: 'medium',
  timeStyle: 'short',
})

export const cragHostStatusLabels: Record<CragHostStatus['state'], string> = {
  unavailable: '暂不可用',
  unredeemed: '尚未兑换',
  active: '订阅有效',
  expired: '已到期',
  sync_pending: '等待同步',
}

export const cragHostStatusVariant: Record<
  CragHostStatus['state'],
  'default' | 'secondary' | 'destructive' | 'outline'
> = {
  unavailable: 'outline',
  unredeemed: 'secondary',
  active: 'default',
  expired: 'destructive',
  sync_pending: 'secondary',
}

const DAY = 86_400
const SOON = 7 * DAY

function expiry(status?: CragHostStatus) {
  const at = status?.expires_at
  if (at == null) return null
  const date = new Date(at * 1000)
  if (!Number.isFinite(date.getTime())) return null
  const left = at - Math.floor(Date.now() / 1000)
  return { date, left, lapsed: left <= 0, soon: left > 0 && left < SOON }
}

export function cragSlotsInUse(status?: CragHostStatus) {
  return status?.runtime?.host_running_vms ?? null
}

function Metric({ label, children }: { label: string; children: ReactNode }) {
  return (
    <span className='inline-flex min-w-0 items-baseline gap-1'>
      <span className='text-muted-foreground'>{label}</span>
      <span className='font-medium wrap-anywhere tabular-nums'>{children}</span>
    </span>
  )
}

export function CragRuntimeCounts({ status }: { status?: CragHostStatus }) {
  const over = status?.runtime?.host_over_limit === true
  const due = expiry(status)
  const used = cragSlotsInUse(status)
  return (
    <div
      role='status'
      className='flex min-w-0 flex-wrap items-baseline gap-x-3 gap-y-1 text-sm'
    >
      {over ? (
        <Badge variant='destructive'>宿主订阅超额</Badge>
      ) : (
        <Badge
          variant={status ? cragHostStatusVariant[status.state] : 'outline'}
        >
          {status ? cragHostStatusLabels[status.state] : '状态待核对'}
        </Badge>
      )}
      {over ? (
        <span className='text-muted-foreground'>仅超额槽暂停调度</span>
      ) : null}
      <Metric label='使用中的槽位'>{used ?? '待核对'}</Metric>
      <Metric label='充值可用槽位'>{numberLabel(status?.slot_limit)}</Metric>
      {due ? (
        <Metric label={due.lapsed ? '已于' : '到期'}>
          <time
            dateTime={due.date.toISOString()}
            className={due.soon || due.lapsed ? 'text-destructive' : undefined}
          >
            {dateTime.format(due.date)}
          </time>
          {due.lapsed ? (
            <span className='text-destructive'>{' 到期'}</span>
          ) : due.soon ? (
            <span className='text-destructive'>
              {' · 剩 '}
              {Math.max(1, Math.floor(due.left / DAY))}
              {' 天'}
            </span>
          ) : null}
        </Metric>
      ) : null}
    </div>
  )
}

export function CragRuntimeDetail({ detail }: { detail: CragRuntimeVm }) {
  const state =
    detail.state === 'running'
      ? detail.ready
        ? '服役中 / 可接请求'
        : '服役中 / 暂不可用'
      : detail.state === 'not_running'
        ? '未运行'
        : '运行状态未知'
  const fields = [
    detail.version == null ? null : `版本 ${detail.version}`,
    detail.active_requests == null ? null : `处理中 ${detail.active_requests}`,
    detail.queued == null ? null : `排队 ${detail.queued}`,
    detail.ready_slots == null ? null : `就绪处理槽 ${detail.ready_slots}`,
  ].filter(Boolean)
  return (
    <div className='mt-2 space-y-0.5 text-sm'>
      <p>CRAG：{detail.quota_blocked ? '超出订阅额度 / 暂停调度' : state}</p>
      {fields.length > 0 ? (
        <p className='text-xs wrap-anywhere text-muted-foreground tabular-nums'>
          {fields.join(' · ')}
        </p>
      ) : null}
    </div>
  )
}
