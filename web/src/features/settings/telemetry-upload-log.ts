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

function isIsoDatetime(value: unknown): value is string {
  if (typeof value !== 'string') return false
  const m = ISO_DATETIME_RE.exec(value)
  if (!m) return false
  const [year, month, day, hour, minute, second] = m.slice(1).map(Number)
  const d = new Date(0)
  d.setUTCFullYear(year, month - 1, day)
  d.setUTCHours(hour, minute, second, 0)
  return (
    d.getUTCFullYear() === year &&
    d.getUTCMonth() === month - 1 &&
    d.getUTCDate() === day &&
    d.getUTCHours() === hour &&
    d.getUTCMinutes() === minute &&
    d.getUTCSeconds() === second
  )
}

function parseAuditRecord(raw: unknown) {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null
  const r = raw as Record<string, unknown>
  if (!isIsoDatetime(r.at) || typeof r.ok !== 'boolean') return null
  if (
    typeof r.events !== 'number' ||
    !Number.isInteger(r.events) ||
    r.events < 0 ||
    r.events > 1000
  ) {
    return null
  }
  if (
    r.error !== null &&
    (typeof r.error !== 'string' || !ERROR_CODE_RE.test(r.error))
  ) {
    return null
  }
  return { at: r.at, ok: r.ok, events: r.events, error: r.error }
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
