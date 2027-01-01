import { resolveByDashPrefix } from './dash-prefix-lookup'
import iconMap from './vendor-icon-map.json'

export interface VendorIconFileEntry {
  file: string
  mono?: boolean
}

const ICONS = iconMap as Record<string, VendorIconFileEntry>

export const MODEL_ICON_BASE_URL = `${import.meta.env.BASE_URL}model-icons/`

export function modelIconUrl(file: string): string {
  return `${MODEL_ICON_BASE_URL}${file}`
}

export function iconFileForVendor(slug: string): VendorIconFileEntry | null {
  return resolveByDashPrefix(slug, ICONS)
}

export function allVendorIconFiles(): string[] {
  return [...new Set(Object.values(ICONS).map((entry) => entry.file))]
}

export function accentColorOf(seed: string): string {
  let h = 0
  for (const ch of seed.toLowerCase()) {
    h = (h * 31 + (ch.codePointAt(0) ?? 0)) | 0
  }
  const hue = ((h % 360) + 360) % 360
  return `oklch(0.62 0.13 ${hue})`
}
