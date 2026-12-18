/** Safe per-VM native upload counts/status, without payloads or credentials. */
export type UploadEntry = {
  at: number
  events: number
  ok: boolean
  error: string | null
  raw: string
}

export type UploadSummary = {
  entries: UploadEntry[]
  batch: number
  events: number
  failed: number
  first: number | null
  last: number | null
}

const ISO_DATETIME_RE =
  /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})(?:\.\d+)?Z$/
const ERROR_CODE_RE = /^[a-z][a-z0-9_]{0,63}$/

function parseAuditRecord(raw: unknown) {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null
  const { at, ok, events, error } = raw as Record<string, unknown>
  const m = typeof at === 'string' ? ISO_DATETIME_RE.exec(at) : null
  if (!m || typeof ok !== 'boolean') return null
  const [y, mo, da, h, mi, s] = m.slice(1).map(Number)
  const d = new Date(0)
  d.setUTCFullYear(y, mo - 1, da)
  d.setUTCHours(h, mi, s, 0)
  if (d.toISOString().slice(0, 19) !== (at as string).slice(0, 19)) return null
  if (
    typeof events !== 'number' ||
    !Number.isInteger(events) ||
    events < 0 ||
    events > 1000
  )
    return null
  if (
    error !== null &&
    (typeof error !== 'string' || !ERROR_CODE_RE.test(error))
  )
    return null
  return { at: at as string, ok, events, error }
}

export function parseUploadLine(raw: string): UploadEntry | null {
  try {
    const data = parseAuditRecord(JSON.parse(raw))
    if (!data) return null
    return {
      at: Date.parse(data.at),
      events: data.events,
      ok: data.ok,
      error: data.error,
      raw: JSON.stringify(data),
    }
  } catch {
    return null
  }
}

export function summarizeUploads(lines: string[]): UploadSummary {
  const entries = lines
    .map(parseUploadLine)
    .filter((entry): entry is UploadEntry => entry !== null)
    .sort((a, b) => a.at - b.at)
  return {
    entries,
    batch: entries.length,
    events: entries.reduce((total, entry) => total + entry.events, 0),
    failed: entries.filter((e) => !e.ok).length,
    first: entries[0]?.at ?? null,
    last: entries.length ? entries[entries.length - 1].at : null,
  }
}

export function relativeAgo(at: number, now: number): string {
  const s = Math.max(0, Math.round((now - at) / 1000))
  if (s < 60) return `${s} 秒前`
  const m = Math.round(s / 60)
  if (m < 60) return `${m} 分钟前`
  const h = Math.round(m / 60)
  if (h < 48) return `${h} 小时前`
  return `${Math.round(h / 24)} 天前`
}
