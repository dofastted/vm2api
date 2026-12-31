import { opsSince } from '@/lib/ops-window'
import type { ExportOptions, ExportWindow } from './export-dialog'
import {
  filtersToApi,
  type LogsFilterState,
  usageLogFiltersQuery,
} from './search'

function exportSince(window: ExportWindow): string | null {
  if (!window) return null
  if (window === '7d') {
    const t = Date.now() - 7 * 86400_000
    return new Date(t - (t % 60_000)).toISOString()
  }
  return opsSince(window)
}

export function exportQuery(
  opts: ExportOptions,
  filters: LogsFilterState,
  muted: readonly string[]
): URLSearchParams {
  const since = exportSince(opts.window)
  let qs: URLSearchParams
  if (opts.scope === 'current') {
    const api = filtersToApi(filters, muted)
    if (opts.includeMuted && !api.errorClass) {
      delete api.excludeErrorClass
      api.includeMuted = true
    }
    if (since) api.startTime = since
    qs = usageLogFiltersQuery(api)
  } else {
    qs = new URLSearchParams()
    if (opts.scope === 'all') {
      qs.set('include_muted', '1')
    } else if (opts.errorClass) {
      qs.set('error_class', opts.errorClass)
    } else {
      qs.set('status', 'error')
      if (opts.includeMuted) qs.set('include_muted', '1')
      else if (muted.length) qs.set('exclude_error_class', muted.join(','))
    }
    if (since) qs.set('start_time', since)
  }
  qs.set('format', opts.format)
  qs.set('limit', String(opts.limit))
  return qs
}
