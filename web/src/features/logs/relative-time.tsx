import { memo, useEffect, useMemo, useState } from 'react'
import { format } from 'date-fns'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { formatShortDistance } from '@/features/logs/log-display'

type Listener = () => void

const listeners = new Set<Listener>()
let intervalId: number | null = null

function subscribeToTick(listener: Listener): () => void {
  listeners.add(listener)
  intervalId ??= window.setInterval(() => {
    for (const fn of listeners) fn()
  }, 10_000)
  return () => {
    listeners.delete(listener)
    if (listeners.size === 0 && intervalId != null) {
      window.clearInterval(intervalId)
      intervalId = null
    }
  }
}

export const RelativeTime = memo(function RelativeTime({
  date,
  mode = 'relative',
  className,
  fallback = '—',
}: {
  date: string | null
  mode?: 'relative' | 'absolute'
  className?: string
  fallback?: string
}) {
  const parsedMs = useMemo(() => (date ? Date.parse(date) : NaN), [date])
  const valid = Number.isFinite(parsedMs)
  const { isoString, absoluteTime, absoluteTooltip } = useMemo(() => {
    if (!valid) {
      return { isoString: '', absoluteTime: fallback, absoluteTooltip: '' }
    }
    const parsed = new Date(parsedMs)
    return {
      isoString: parsed.toISOString(),
      absoluteTime: format(parsed, 'HH:mm:ss'),
      absoluteTooltip: format(parsed, "yyyy-MM-dd HH:mm:ss 'GMT'xxx"),
    }
  }, [parsedMs, valid, fallback])

  const [relativeText, setRelativeText] = useState(() =>
    valid ? formatShortDistance(new Date(parsedMs), new Date()) : fallback
  )

  useEffect(() => {
    if (!valid) {
      setRelativeText(fallback)
      return
    }
    const target = new Date(parsedMs)
    const sync = () => {
      const next = formatShortDistance(target, new Date())
      setRelativeText((prev) => (prev === next ? prev : next))
    }
    sync()
    if (mode !== 'relative') return
    return subscribeToTick(sync)
  }, [mode, parsedMs, valid, fallback])

  if (!valid) return <span className={className}>{fallback}</span>
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <time className={className} dateTime={isoString}>
          {mode === 'absolute' ? absoluteTime : relativeText}
        </time>
      </TooltipTrigger>
      <TooltipContent>{absoluteTooltip}</TooltipContent>
    </Tooltip>
  )
})
