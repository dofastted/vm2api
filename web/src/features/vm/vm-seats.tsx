import type { Vm } from '@/types/panel-vm'
import { cn } from '@/lib/utils'
import { seatTitle } from '@/lib/vm-status'
import { rackCapacity } from './vm-rack-model'

/** Claude 展示会话占位，GPT 和 Gemini 展示在途请求与并发上限。 */
export function VmSeats({
  vm,
  compact = false,
}: {
  vm: Vm
  compact?: boolean
}) {
  const capacity = rackCapacity(vm)
  if (!capacity) return null
  const { kind, used, max } = capacity
  if (used == null)
    return <span title='控制面在途请求数未知'>在途 —/{max}</span>
  const queued = Number(vm.queue_depth) || 0
  const codexSessionActive =
    Number(vm.sessions?.active ?? vm.session_active ?? 0) || 0
  const codexSessionMax =
    Number(vm.sessions?.max ?? vm.session_max ?? vm.max_sessions ?? 0) || 0
  const share = (n: number) => (max > 0 ? Math.min(100, (n / max) * 100) : 0)
  const active = share(used)
  return (
    <span
      className={cn(
        'inline-flex min-w-0 items-center overflow-hidden whitespace-nowrap',
        compact ? 'gap-1' : 'gap-1.5'
      )}
      title={
        kind === 'codex'
          ? `GPT 在途请求 ${used}/${max}（并发上限） · 会话占用 ${codexSessionActive}/${codexSessionMax > 0 ? codexSessionMax : '不限'}${queued ? ` · 排队 ${queued}` : ''}`
          : queued
            ? `${seatTitle(vm)}；排队 ${queued} = 粘住本机、等本机会话占位释放的请求数`
            : seatTitle(vm)
      }
    >
      {compact ? null : <span>{kind === 'claude' ? '会话占位' : '在途'}</span>}
      <span
        aria-hidden='true'
        className={cn(
          'relative h-1.5 shrink-0 overflow-hidden rounded-full track-recessed',
          compact ? (kind === 'codex' ? 'w-5' : 'w-7') : 'w-12'
        )}
      >
        <i
          className='absolute inset-y-0 left-0 bg-primary motion-safe:transition-[width] motion-safe:duration-300'
          style={{ width: `${active}%` }}
        />
      </span>
      <span className='shrink-0 tabular-nums'>
        <b
          className={cn(
            'font-semibold',
            max > 0 && used >= max
              ? 'text-[color:var(--status-caution)]'
              : 'text-foreground'
          )}
        >
          {used}
        </b>
        /{max}
      </span>
      {kind === 'codex' ? (
        <span
          className={cn(
            'min-w-0 truncate tabular-nums',
            codexSessionMax > 0 &&
              codexSessionActive >= codexSessionMax &&
              'text-[color:var(--status-caution)]'
          )}
        >
          会话 {codexSessionActive}/
          {codexSessionMax > 0 ? codexSessionMax : compact ? '∞' : '不限'}
        </span>
      ) : null}
      {queued ? (
        <span className='shrink-0 font-medium text-[color:var(--status-warn)] tabular-nums'>
          {compact ? `+${queued}` : `排队 ${queued}`}
        </span>
      ) : null}
    </span>
  )
}
