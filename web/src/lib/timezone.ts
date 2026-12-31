export function validTimezone(value: unknown): string {
  const zone = String(value ?? '').trim()
  if (!zone || /^[+-]/.test(zone)) return ''
  try {
    // Intl 大小写不敏感，但 Linux 的 TZ 路径区分大小写，所以回写规范化结果。
    return new Intl.DateTimeFormat('en-US', {
      timeZone: zone,
    }).resolvedOptions().timeZone
  } catch {
    return ''
  }
}

export function zoneNowLabel(zone: unknown, now: number = Date.now()): string {
  const tz = validTimezone(zone)
  if (!tz) return ''
  try {
    return new Intl.DateTimeFormat('zh-CN', {
      timeZone: tz,
      hour12: false,
      month: '2-digit',
      day: '2-digit',
      hour: '2-digit',
      minute: '2-digit',
    }).format(new Date(now))
  } catch {
    return ''
  }
}

export const TIMEZONE_SOURCE_LABELS: Record<string, string> = {
  manual: '手动',
  proxy_geo: '跟随代理',
  auto: '自动',
}
