import type {
  GeminiComputerGeo,
  GeminiEnvironment,
} from './gemini-environments'
import { type GeminiTelemetryOverride } from './gemini-operations'

export type GeoSourceBadge = {
  kind: 'measured' | 'fallback' | 'explicit'
  label: string
}

export function formatGeminiPlatform(platform?: string | null): string {
  const normalized = String(platform || '')
    .trim()
    .toLowerCase()
  if (!normalized || normalized === 'windows' || normalized === 'win32') {
    return 'Windows'
  }
  if (normalized === 'darwin' || normalized === 'macos') return 'macOS'
  if (normalized === 'linux') return 'Linux'
  return String(platform).trim()
}

export function classifyGeoSource(
  source?: string | null
): GeoSourceBadge | null {
  const normalized = String(source || '')
    .trim()
    .toLowerCase()
  if (!normalized) return null
  if (normalized.includes('fallback') || normalized === 'default') {
    return { kind: 'fallback', label: '兜底' }
  }
  if (normalized === 'explicit' || normalized === 'manual') {
    return { kind: 'explicit', label: '指定' }
  }
  return { kind: 'measured', label: '实测' }
}

export function formatGeminiGeoLocation(
  geo?: GeminiComputerGeo | null
): string {
  if (!geo) return '—'
  const city = String(geo.city || '').trim()
  const region = String(geo.region || '').trim()
  const iso = String(geo.iso3166 || '').trim()
  const country = String(geo.country || '').trim()

  const locality: string[] = []
  if (city) locality.push(city)
  if (region && region.toLowerCase() !== city.toLowerCase()) {
    locality.push(region)
  }

  const tail = iso || country
  const parts: string[] = []
  if (locality.length) parts.push(locality.join(', '))
  if (tail) {
    const tailLower = tail.toLowerCase()
    const alreadyIncluded = locality.some(
      (item) => item.toLowerCase() === tailLower
    )
    if (!alreadyIncluded) parts.push(tail)
  }

  return parts.join(' · ') || '—'
}

export function shortFingerprintValue(
  value?: string | null,
  head = 8,
  tail = 4
): string {
  const raw = String(value || '').trim()
  if (!raw) return '—'
  if (raw.length <= head + tail + 1) return raw
  return `${raw.slice(0, head)}…${raw.slice(-tail)}`
}

export function resolveTelemetryOverride(
  value?: boolean | null
): GeminiTelemetryOverride {
  if (value === true) return true
  if (value === false) return false
  return null
}

export function resolveEffectiveTelemetry(
  environment: Pick<
    GeminiEnvironment,
    'telemetry_enabled' | 'effective_telemetry_enabled'
  >,
  globalEnabled = true
): boolean {
  if (typeof environment.effective_telemetry_enabled === 'boolean') {
    return environment.effective_telemetry_enabled
  }
  if (typeof environment.telemetry_enabled === 'boolean') {
    return environment.telemetry_enabled
  }
  return globalEnabled
}
