import { useCallback, useState } from 'react'
import { storedUser } from '@/lib/session'
import type { SupplierFilterValue } from '@/features/afo/types'
import { VM_PLATFORMS } from '@/features/vm/vm-platform'
import { VM_STATES, type VmListState } from '@/features/vm/vm-rack-model'
import { VM_SORTS } from '@/features/vm/vm-sort-options'
import type { VmKindFilter, VmSortKey } from '@/features/vm/vm-table'

/** 手机版虚拟机页的选择。单独存一份，不动电脑版的视图、筛选和列设置。 */
export type MobileVmPrefs = {
  /** `focus` = 需关注：受限，加上不可用里要人处理的。 */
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
  pin: true,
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

/** 逐项校验，读不懂的那一项按默认值算。 */
export function parseMobileVmPrefs(raw: string | null): MobileVmPrefs {
  let stored: Record<string, unknown> = {}
  try {
    const parsed: unknown = JSON.parse(raw || '{}')
    if (parsed && typeof parsed === 'object')
      stored = parsed as Record<string, unknown>
  } catch {
    // 存坏了就从默认值开始
  }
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
    localStorage.setItem(prefsKey(), JSON.stringify(prefs))
  } catch {
    // 隐私模式写不进去，只在本次打开期间有效
  }
}

export function useMobileVmPrefs() {
  const [prefs, setPrefs] = useState(readMobileVmPrefs)
  const patch = useCallback((next: Partial<MobileVmPrefs>) => {
    // 以存下的为准往上改：同一次点击里连着改两项也不会互相盖掉。
    const merged = { ...readMobileVmPrefs(), ...next }
    writeMobileVmPrefs(merged)
    setPrefs((prev) => ({ ...prev, ...next }))
  }, [])
  return [prefs, patch] as const
}
