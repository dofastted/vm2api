import type { UsageLogRow } from '@/types/panel-usage-logs'

export function hasCodexDegradation(row: UsageLogRow): boolean {
  return (
    row.codexDegradation?.degraded === true ||
    row.errorDetails?.codex_degraded === true
  )
}

export type CodexSignalSnapshot = {
  vmId: string
  count: number
  threshold: number
  restricted: boolean
}
