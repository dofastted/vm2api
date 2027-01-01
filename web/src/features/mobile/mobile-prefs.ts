import { useCallback, useState } from 'react'
import { storedUser } from '@/lib/session'
import type { SupplierFilterValue } from '@/features/afo/types'
import { VM_PLATFORMS } from '@/features/vm/vm-platform'
import { VM_STATES, type VmListState } from '@/features/vm/vm-rack-model'
import { VM_SORTS } from '@/features/vm/vm-sort-options'
import type { VmKindFilter, VmSortKey } from '@/features/vm/vm-table'

export type MobileVmPrefs = {
  filter: VmListState | 'all' | 'focus'
  platform: VmKindFilter
  sort: VmSortKey
  dir: 'asc' | 'desc'
  supplier: SupplierFilterValue
  pin: boolean
  showCode: boolean
}

export const MOBILE_VM_DEFAULTS: MobileVmPrefs = {
  filter: 'all',
  platform: 'all',
  sort: 'slot',
  dir: 'asc',
  supplier: 'all',
  pin: false,
  showCode: true,
}

const ALLOWED: { [K in keyof MobileVmPrefs]: (value: unknown) => boolean } = {
  filter: (v) =>
    v === 'all' || v === 'focus' || Object.keys(VM_STATES).some((k) => k === v),
  platform: (v) => v === 'all' || VM_PLATFORMS.some((k) => k === v),
  sort: (v) => VM_SORTS.some(([key]) => key === v),
  dir: (v) => v === 'asc' || v === 'desc',
  supplier: (v) => typeof v === 'string' && v !== '',
  pin: (v) => typeof v === 'boolean',
  showCode: (v) => typeof v === 'boolean',
}

function prefsKey(): string {
  const name = (storedUser() || '').trim()
  return name ? `kin.vm.mobile:${name}` : 'kin.vm.mobile'
}

export function parseMobileVmPrefs(raw: string | null): MobileVmPrefs {
  let stored: Record<string, unknown> = {}
  try {
    const parsed: unknown = JSON.parse(raw || '{}')
    if (parsed && typeof parsed === 'object')
      stored = parsed as Record<string, unknown>
  } catch {
    // ignore
  }
  if (stored.pinChosen !== true) delete stored.pin
  const valid = Object.entries(stored).filter(
    ([key, value]) =>
      key in MOBILE_VM_DEFAULTS && ALLOWED[key as keyof MobileVmPrefs](value)
  )
  return { ...MOBILE_VM_DEFAULTS, ...Object.fromEntries(valid) }
}

export function readMobileVmPrefs(): MobileVmPrefs {
  try {
    return parseMobileVmPrefs(localStorage.getItem(prefsKey()))
  } catch {
    return MOBILE_VM_DEFAULTS
  }
}

export function writeMobileVmPrefs(prefs: MobileVmPrefs) {
  try {
    localStorage.setItem(
      prefsKey(),
      JSON.stringify({ ...prefs, pinChosen: prefs.pin || undefined })
    )
  } catch {
    // ignore
  }
}

export function useMobileVmPrefs() {
  const [prefs, setPrefs] = useState(readMobileVmPrefs)
  const patch = useCallback((next: Partial<MobileVmPrefs>) => {
    const merged = { ...readMobileVmPrefs(), ...next }
    writeMobileVmPrefs(merged)
    setPrefs((prev) => ({ ...prev, ...next }))
  }, [])
  return [prefs, patch] as const
}
