import { expiresAtToMs } from '@/lib/fable-status'
import type { WindowReadout } from '@/features/vm/vm-rack-model'

const WINDOW_SPAN_MS: Record<string, number> = {
  '5h': 5 * 3600_000,
  '7d': 7 * 24 * 3600_000,
  fable: 7 * 24 * 3600_000,
}

export type WindowTiming = {
  elapsedPct: number | null
  pace: number | null
  fullInMs: number | null
  startMs: number | null
  resetMs: number | null
}

export function windowTiming(w: WindowReadout, now: number): WindowTiming {
  const span =
    w.windowMinutes != null && w.windowMinutes > 0
      ? w.windowMinutes * 60_000
      : WINDOW_SPAN_MS[w.key]
  const resetMs = expiresAtToMs(w.reset) || null
  if (!span || !resetMs || resetMs <= now) {
    return {
      elapsedPct: null,
      pace: null,
      fullInMs: null,
      startMs: null,
      resetMs,
    }
  }
  const startMs = resetMs - span
  const elapsed = Math.min(span, Math.max(0, now - startMs))
  const elapsedPct = (elapsed / span) * 100
  const pct = w.pct
  const pace = pct != null && elapsedPct > 0 ? pct / elapsedPct : null
  let fullInMs: number | null = null
  if (pct != null && pct > 0 && pct < 100 && elapsed > 0) {
    const need = ((100 - pct) / pct) * elapsed
    if (need < resetMs - now) fullInMs = need
  }
  return { elapsedPct, pace, fullInMs, startMs, resetMs }
}
