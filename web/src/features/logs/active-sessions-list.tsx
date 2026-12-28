import { type CSSProperties, memo, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { ActiveSession } from '@/types/panel-usage-logs'
import {
  Activity,
  CheckCircle,
  ChevronDown,
  Clock,
  Cpu,
  Key,
  Loader2,
  User,
  XCircle,
} from 'lucide-react'
import { formatCurrency, formatTokenAmount } from '@/lib/usage-format'
import { cn } from '@/lib/utils'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@/components/ui/collapsible'
import { providerDotClass, slotCodeFromLog } from './log-display'
import { activeSessionsQueryOptions } from './queries'

const LS_OPEN = 'kin_logs_sessions_open'
const EXPANDED_POLL_MS = 5000
const COLLAPSED_POLL_MS = 30_000

function readInitialOpen(defaultOpen?: boolean): boolean {
  if (defaultOpen !== undefined) return defaultOpen
  try {
    return localStorage.getItem(LS_OPEN) === '1'
  } catch {
    return false
  }
}

/** 会话时长：首末次请求完成的间隔（hub 的 `Xm Ys` 口径）。 */
function formatSpan(ms: number): string {
  if (!(ms > 0)) return '-'
  if (ms < 1000) return `${ms}ms`
  if (ms < 60_000) return `${(ms / 1000).toFixed(1)}s`
  return `${Math.floor(ms / 60_000)}m ${Math.floor((ms % 60_000) / 1000)}s`
}

/** 解析会话当前进行中状态与并发数（兼容蛇形与驼峰字段）。 */
export function sessionInflightState(session: ActiveSession): {
  inProgress: boolean
  inflightCount: number
} {
  const rawCount = session.inflight_count ?? session.inflightCount
  const inflightCount =
    typeof rawCount === 'number' && Number.isFinite(rawCount) && rawCount > 0
      ? Math.trunc(rawCount)
      : 0
  const flag = session.in_progress ?? session.inProgress
  const inProgress = flag === true || (flag !== false && inflightCount > 0)
  return { inProgress, inflightCount }
}

/**
 * 一次性会话排到真实会话之后，两组内部保持后端顺序（进行中优先、再按最近时间）。
 * 后端只按时间排，统计页实时面板直接用那个顺序；降级只在这个列表里做。
 */
export function conversationsFirst(sessions: ActiveSession[]): ActiveSession[] {
  return [
    ...sessions.filter((s) => !s.oneOff),
    ...sessions.filter((s) => s.oneOff),
  ]
}

function SessionListItem({
  session,
  onSelect,
}: {
  session: ActiveSession
  onSelect: (sessionId: string) => void
}) {
  const { inProgress, inflightCount } = sessionInflightState(session)
  const failed =
    !inProgress && session.lastStatus != null && session.lastStatus >= 400
  const StatusIcon = inProgress ? Loader2 : failed ? XCircle : CheckCircle
  const slotCode =
    session.vmCode || session.vmName || session.vmId || session.providerName
      ? slotCodeFromLog({
          vmCode: session.vmCode,
          vmId: session.vmId,
          vmName: session.vmName,
          providerName: session.providerName,
        })
      : null
  const dot = providerDotClass(slotCode)
  return (
    <button
      type='button'
      onClick={() => onSelect(session.filterId ?? session.sessionId)}
      title={`Session ${session.sessionId}\n点击按此 Session 筛选日志`}
      className='group block w-full rounded-md px-3 py-2 text-left transition-colors hover:bg-muted/50'
    >
      <div className='flex flex-col gap-1 text-sm md:flex-row md:items-center md:gap-2'>
        <div className='flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 md:contents'>
          <StatusIcon
            className={cn(
              'h-3.5 w-3.5 flex-shrink-0',
              inProgress
                ? 'animate-spin text-sky-500 motion-reduce:animate-none'
                : failed
                  ? 'text-red-500'
                  : 'text-green-500'
            )}
          />
          <div className='flex min-w-0 items-center gap-1.5'>
            <User className='h-3 w-3 flex-shrink-0 text-muted-foreground' />
            <span
              className='max-w-[120px] truncate font-medium md:max-w-[100px]'
              title={session.userName ?? undefined}
            >
              {session.userName || '未知'}
            </span>
          </div>
          <div className='flex min-w-0 items-center gap-1'>
            <Key className='h-3 w-3 flex-shrink-0 text-muted-foreground' />
            <span
              className='max-w-[90px] truncate font-mono text-xs text-muted-foreground md:max-w-[80px]'
              title={session.keyName ?? undefined}
            >
              {session.keyName || '-'}
            </span>
          </div>
          <div className='flex max-w-full min-w-0 items-center gap-1.5'>
            <Cpu className='h-3 w-3 flex-shrink-0 text-muted-foreground' />
            <span
              className='max-w-[180px] truncate font-mono text-xs md:max-w-[140px]'
              title={session.model ?? undefined}
            >
              {session.model || '-'}
            </span>
            {slotCode ? (
              <span
                className='inline-flex shrink-0 items-center gap-1 rounded border border-border/70 bg-muted/60 px-1.5 py-px font-mono text-[10.5px] leading-[1.4] text-muted-foreground tabular-nums'
                title={
                  [
                    slotCode,
                    session.vmEmail || session.providerName,
                    session.vmId,
                  ]
                    .filter(Boolean)
                    .join(' · ') || undefined
                }
              >
                {dot ? (
                  <span
                    aria-hidden='true'
                    className={cn('h-1.5 w-1.5 shrink-0 rounded-full', dot)}
                  />
                ) : null}
                {slotCode}
              </span>
            ) : null}
          </div>
          {inProgress ? (
            <span
              data-slot='session-in-progress'
              className='inline-flex flex-shrink-0 items-center gap-1 rounded-full border border-sky-300 bg-sky-100 px-1.5 py-0.5 text-[10px] leading-none font-medium text-sky-700 dark:border-sky-700 dark:bg-sky-900/30 dark:text-sky-300'
            >
              <span className='relative flex h-1.5 w-1.5'>
                <span className='absolute inline-flex h-full w-full animate-ping rounded-full bg-sky-400 opacity-75 motion-reduce:animate-none' />
                <span className='relative inline-flex h-1.5 w-1.5 rounded-full bg-sky-500' />
              </span>
              <span>
                {inflightCount > 1 ? `进行中 ×${inflightCount}` : '进行中'}
              </span>
            </span>
          ) : null}
        </div>
        <div className='flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-0.5 pl-5.5 md:contents'>
          <div className='flex flex-shrink-0 items-center gap-1 md:ml-auto'>
            <Clock className='h-3 w-3 text-muted-foreground' />
            <span className='font-mono text-xs text-muted-foreground'>
              {formatSpan(
                Date.parse(session.lastAt) - Date.parse(session.firstAt)
              )}
            </span>
          </div>
          <div className='flex flex-shrink-0 items-center gap-2 font-mono text-xs'>
            <span className='text-muted-foreground'>
              {session.requests} 次 ·{' '}
              {formatTokenAmount(session.totalTokens ?? 0)}
            </span>
            {session.oneOff ? (
              <span className='rounded bg-muted px-1 text-[10px] text-muted-foreground'>
                一次性
              </span>
            ) : null}
            {(session.totalActualCost ?? 0) > 0 ? (
              <span className='font-medium'>
                {formatCurrency(session.totalActualCost)}
              </span>
            ) : null}
          </div>
        </div>
      </div>
    </button>
  )
}

/**
 * 近 5 分钟有请求（含进行中请求）的活跃会话列表。
 * 轮询行为严格尊重页面自动刷新开关；点击会话条目按该会话筛选日志。
 */
export const ActiveSessionsList = memo(function ActiveSessionsList({
  maxHeight = '200px',
  autoRefreshEnabled = true,
  defaultOpen,
  onSelectSession,
}: {
  maxHeight?: string
  autoRefreshEnabled?: boolean
  defaultOpen?: boolean
  onSelectSession: (sessionId: string) => void
}) {
  const [open, setOpen] = useState(() => readInitialOpen(defaultOpen))
  const { data, isLoading, isError, error } = useQuery(
    activeSessionsQueryOptions(
      autoRefreshEnabled,
      open ? EXPANDED_POLL_MS : COLLAPSED_POLL_MS
    )
  )
  const sessions = conversationsFirst(data?.sessions ?? [])
  const inProgressCount = sessions.reduce(
    (sum, s) => sum + (sessionInflightState(s).inProgress ? 1 : 0),
    0
  )
  const sessionCount = (data?.total ?? 0) - (data?.oneOffTotal ?? 0)
  const oneOffCount = data?.oneOffTotal ?? 0
  const minutes = data?.minutes ?? 5

  function handleOpenChange(next: boolean) {
    setOpen(next)
    try {
      localStorage.setItem(LS_OPEN, next ? '1' : '0')
    } catch {
      // ignore storage errors
    }
  }

  return (
    <Collapsible
      open={open}
      onOpenChange={handleOpenChange}
      className='rounded-lg border border-border/60 bg-card'
    >
      <CollapsibleTrigger asChild>
        <button
          type='button'
          className={cn(
            'flex w-full cursor-pointer items-center gap-2 px-3 py-2 text-left text-xs text-muted-foreground transition-colors select-none hover:text-foreground',
            open && 'border-b border-border/60'
          )}
        >
          <div className='flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1'>
            <Activity className='size-3.5 shrink-0 text-primary' />
            <span className='font-medium text-foreground'>活跃 Session</span>
            {isError && !data ? (
              <span className='text-xs text-destructive'>
                活跃 Session 加载失败
              </span>
            ) : (
              <span className='text-xs text-muted-foreground tabular-nums'>
                {sessionCount} 个 Session
                {oneOffCount ? ` + ${oneOffCount} 个一次性` : ''}，{minutes}{' '}
                分钟内
              </span>
            )}
            {inProgressCount > 0 ? (
              <span className='inline-flex items-center gap-1 rounded-full border border-sky-300 bg-sky-100 px-1.5 py-0.5 text-[10px] leading-none font-medium text-sky-700 dark:border-sky-700 dark:bg-sky-900/30 dark:text-sky-300'>
                <span className='h-1.5 w-1.5 rounded-full bg-sky-500' />
                {inProgressCount} 进行中
              </span>
            ) : null}
          </div>
          <ChevronDown
            className={cn(
              'ml-auto size-3.5 shrink-0 text-muted-foreground/50 transition-transform duration-200',
              open && 'rotate-180'
            )}
          />
        </button>
      </CollapsibleTrigger>
      <CollapsibleContent>
        <div
          style={{ maxHeight }}
          className='overflow-y-auto overscroll-y-auto'
        >
          {isLoading && !sessions.length ? (
            <div
              className='flex min-h-[88px] items-center justify-center text-sm text-muted-foreground sm:h-[var(--sessions-max-h)]'
              style={{ '--sessions-max-h': maxHeight } as CSSProperties}
            >
              <Loader2 className='mr-2 h-4 w-4 animate-spin motion-reduce:animate-none' />
              加载中...
            </div>
          ) : isError && !sessions.length ? (
            <div
              className='flex min-h-[88px] items-center justify-center px-3 text-sm text-destructive sm:h-[var(--sessions-max-h)]'
              style={{ '--sessions-max-h': maxHeight } as CSSProperties}
            >
              {error instanceof Error && error.message
                ? `活跃 Session 加载失败：${error.message}`
                : '活跃 Session 加载失败'}
            </div>
          ) : !sessions.length ? (
            <div
              className='flex min-h-[88px] items-center justify-center text-sm text-muted-foreground sm:h-[var(--sessions-max-h)]'
              style={{ '--sessions-max-h': maxHeight } as CSSProperties}
            >
              暂无活跃 Session
            </div>
          ) : (
            <div className='divide-y'>
              {sessions.map((session) => (
                <SessionListItem
                  key={session.sessionId}
                  session={session}
                  onSelect={onSelectSession}
                />
              ))}
            </div>
          )}
        </div>
      </CollapsibleContent>
    </Collapsible>
  )
})
