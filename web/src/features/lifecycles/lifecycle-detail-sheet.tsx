import { useQuery } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import type {
  CredentialLifecycleEvent,
  CredentialLifecycleSummary,
} from '@/types/panel-vm'
import { Clock, ExternalLink } from 'lucide-react'
import { fmtExpiresAt } from '@/lib/format'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import {
  Sheet,
  SheetContent,
  SheetDescription,
  SheetHeader,
  SheetTitle,
} from '@/components/ui/sheet'
import { PlatformChip } from '@/components/platform-chip'
import { CredentialLifecyclePanel } from '@/features/vm/credential-lifecycle-panel'
import {
  lifecycleActorLabel,
  lifecycleEndReasonLabel,
  lifecycleEventTypeMeta,
  lifecycleGeminiEnvId,
  lifecycleProviderKind,
  lifecycleVmRouteId,
} from './labels'
import {
  credentialLifecycleEventsQueryOptions,
  credentialLifecyclesQueryOptions,
  lifecycleRefreshOptions,
} from './queries'

function eventDueAtLabel(
  meta: Record<string, unknown> | null,
  isGemini = false
): string | null {
  if (!meta) return null
  const dueAt = typeof meta.due_at === 'string' ? meta.due_at : null
  if (dueAt)
    return `${isGemini ? '预计停用' : '预计关机'} ${fmtExpiresAt(dueAt)}`
  const delaySec =
    typeof meta.delay_sec === 'number' && Number.isFinite(meta.delay_sec)
      ? meta.delay_sec
      : null
  if (delaySec != null && delaySec > 0) {
    return `延迟 ${Math.round(delaySec / 60)} 分钟`
  }
  return null
}

function EventTimelineItem({ event }: { event: CredentialLifecycleEvent }) {
  const isGemini = lifecycleProviderKind(event.provider) === 'gemini'
  const meta = lifecycleEventTypeMeta(event.event_type, event.provider)
  const dueHint = eventDueAtLabel(event.meta, isGemini)
  return (
    <li className='relative pb-4 pl-5 last:pb-0'>
      <span
        aria-hidden='true'
        className='absolute top-1.5 left-1 size-2 rounded-full bg-border ring-4 ring-background'
      />
      <div className='flex flex-wrap items-center gap-1.5 text-xs'>
        <span
          className={cn(
            'rounded-[4px] px-1.5 py-0.5 text-[10.5px] leading-none font-semibold',
            meta.cls
          )}
        >
          {meta.label}
        </span>
        {event.reason ? (
          <span className='font-medium text-foreground'>
            {lifecycleEndReasonLabel(event.reason)}
          </span>
        ) : null}
        {dueHint ? (
          <span className='inline-flex items-center gap-1 rounded bg-[color:var(--status-warn-bg)] px-1.5 py-0.5 font-mono text-[10.5px] text-[color:var(--status-warn)] tabular-nums'>
            <Clock className='size-3' aria-hidden />
            {dueHint}
          </span>
        ) : null}
        <span className='ms-auto font-mono text-[11px] text-muted-foreground tabular-nums'>
          {fmtExpiresAt(event.created_at)}
        </span>
      </div>
      {event.detail ? (
        <p className='mt-1 rounded border border-border/60 bg-muted/35 px-2 py-1 font-mono text-[11px] break-all text-muted-foreground'>
          {event.detail}
        </p>
      ) : null}
      <div className='mt-1 flex flex-wrap items-center gap-x-2 text-[11px] text-muted-foreground'>
        <span>操作人：{lifecycleActorLabel(event.actor)}</span>
        {event.slot_code || event.slot_id ? (
          <span className='font-mono'>
            槽位：{event.slot_code || event.slot_id}
          </span>
        ) : null}
      </div>
    </li>
  )
}

export function LifecycleDetailSheet({
  record,
  tenant,
  onOpenChange,
}: {
  record: CredentialLifecycleSummary | null
  tenant: boolean
  onOpenChange: (open: boolean) => void
}) {
  const refresh = lifecycleRefreshOptions(tenant)
  const eventsQuery = useQuery({
    ...credentialLifecycleEventsQueryOptions(
      record
        ? record.credential_key
          ? { credential_key: record.credential_key, limit: 50, offset: 0 }
          : { lifecycle_id: record.lifecycle_id, limit: 50, offset: 0 }
        : { limit: 50, offset: 0 },
      Boolean(record)
    ),
    ...refresh,
  })

  const historyQuery = useQuery({
    ...credentialLifecyclesQueryOptions(
      record?.credential_key
        ? {
            credential_key: record.credential_key,
            limit: 20,
            offset: 0,
            include_summary: 0,
          }
        : { limit: 1, offset: 0, include_summary: 0 }
    ),
    ...refresh,
    enabled: Boolean(record?.credential_key),
  })

  const siblingHistory = (historyQuery.data?.lifecycles ?? []).filter(
    (item) => item.lifecycle_id !== record?.lifecycle_id
  )
  const vmRouteId = record
    ? lifecycleVmRouteId(record.slot_id, record.provider)
    : null
  const geminiEnvId = record
    ? lifecycleGeminiEnvId(record.slot_id, record.provider)
    : null

  return (
    <Sheet open={Boolean(record)} onOpenChange={onOpenChange}>
      <SheetContent
        side='right'
        className='flex w-full flex-col gap-0 p-0 sm:max-w-2xl'
      >
        <SheetHeader className='border-b border-border/70 px-5 py-4'>
          <div className='flex flex-wrap items-center gap-2 pr-8'>
            {record ? (
              <PlatformChip kind={lifecycleProviderKind(record.provider)} />
            ) : null}
            {record?.slot_code || record?.slot_id ? (
              <span className='rounded border border-border/70 bg-muted/60 px-1.5 py-0.5 font-mono text-xs text-muted-foreground'>
                {record.slot_code || record.slot_id}
              </span>
            ) : null}
            <SheetTitle className='truncate text-base'>
              {record?.email || record?.credential_key || '账号生命周期详情'}
            </SheetTitle>
          </div>
          <SheetDescription className='flex flex-wrap items-center justify-between gap-2 text-xs'>
            <span className='truncate font-mono'>
              {record?.credential_key || '—'}
            </span>
            {vmRouteId ? (
              <Button
                variant='outline'
                size='sm'
                className='h-7 text-xs'
                asChild
              >
                <Link to='/vm/$id' params={{ id: vmRouteId }}>
                  <ExternalLink aria-hidden='true' className='size-3.5' />
                  前往槽位详情
                </Link>
              </Button>
            ) : geminiEnvId ? (
              <Button
                variant='outline'
                size='sm'
                className='h-7 text-xs'
                asChild
              >
                <Link to='/import' search={{ tab: 'gemini' }}>
                  <ExternalLink aria-hidden='true' className='size-3.5' />
                  前往 Gemini 环境
                </Link>
              </Button>
            ) : null}
          </SheetDescription>
        </SheetHeader>

        <div className='min-h-0 flex-1 space-y-4 overflow-y-auto px-5 py-4'>
          {record ? (
            <CredentialLifecyclePanel
              lifecycle={record}
              history={siblingHistory}
              compact
            />
          ) : null}

          <section
            aria-label='关联生命周期事件时间线'
            className='rounded-xl border border-border/70 bg-card/80 p-3.5'
          >
            <div className='mb-3 flex items-center justify-between gap-2'>
              <h3 className='text-sm font-semibold'>关联事件时间线</h3>
              <span className='font-mono text-xs text-muted-foreground tabular-nums'>
                共 {eventsQuery.data?.total ?? 0} 条
              </span>
            </div>

            {eventsQuery.isLoading ? (
              <div className='space-y-2'>
                <div className='h-10 animate-pulse rounded bg-muted/60 motion-reduce:animate-none' />
                <div className='h-10 animate-pulse rounded bg-muted/60 motion-reduce:animate-none' />
              </div>
            ) : eventsQuery.isError ? (
              <p className='text-xs text-[color:var(--status-bad)]'>
                事件加载失败：{(eventsQuery.error as Error).message}
              </p>
            ) : !eventsQuery.data?.events?.length ? (
              <p className='text-xs text-muted-foreground'>
                暂无关联事件记录。
              </p>
            ) : (
              <ol className='relative ml-1 border-l border-border/70'>
                {eventsQuery.data.events.map((event) => (
                  <EventTimelineItem key={event.event_id} event={event} />
                ))}
              </ol>
            )}
          </section>
        </div>
      </SheetContent>
    </Sheet>
  )
}
