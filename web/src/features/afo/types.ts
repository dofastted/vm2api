import type { Vm } from '@/types/panel-vm'

export type AfoBackendMode = 'afo' | 'standalone'

export type AfoModeConfig = {
  mode: AfoBackendMode
  enabled: boolean
  panel_url?: string | null
  afo_panel_url?: string | null
  default_anthropic_kernel?: string | null
  default_anthropic_runtime?: 'auto' | 'kvm' | 'docker'
  allow_platform_proxy_fallback?: boolean
  auto_bind_crag_subscription?: boolean
  allow_external_owner_ids?: boolean
  gemini_mock?: boolean
  gemini_mock_configured?: boolean
  env_locked?: string[]
  capabilities?: Record<string, boolean>
}

export type SupplierTag = {
  supplier_id: string
  supplier_name?: string | null
  supplier_email?: string | null
  supplier_tier?: string | null
  external_source?: string | null
  updated_at?: string | null
}

export type SupplierFilterValue = 'all' | 'untagged' | string

export type SupplierFilterOption = {
  id: string
  label: string
  count: number
}

export function supplierOfSlot(
  vm: Pick<Vm, 'supplier' | 'supplier_id' | 'supplier_name' | 'gemini'>
): SupplierTag | null {
  const raw = vm.supplier ?? vm.gemini?.supplier ?? null
  if (raw?.supplier_id) return raw
  const id = vm.supplier_id ?? vm.gemini?.supplier_id ?? null
  if (!id) return null
  return {
    supplier_id: id,
    supplier_name: vm.supplier_name ?? vm.gemini?.supplier_name ?? null,
    supplier_email: null,
    supplier_tier: null,
    external_source: null,
    updated_at: null,
  }
}

export function supplierDisplayLabel(tag: SupplierTag | null): string {
  if (!tag) return '未标记'
  return tag.supplier_name?.trim() || tag.supplier_id
}

export function isMockGeminiSlot(vm: Pick<Vm, 'gemini'>): boolean {
  return Boolean(vm.gemini?.mock || vm.gemini?.experimental)
}

export function buildSupplierFilterOptions(slots: Vm[]): {
  options: SupplierFilterOption[]
  untaggedCount: number
  hasAnyTagged: boolean
} {
  const byId = new Map<string, SupplierFilterOption>()
  let untaggedCount = 0
  for (const vm of slots) {
    const tag = supplierOfSlot(vm)
    if (!tag) {
      untaggedCount += 1
      continue
    }
    const existing = byId.get(tag.supplier_id)
    if (existing) {
      existing.count += 1
      if (existing.label === existing.id && tag.supplier_name) {
        existing.label = tag.supplier_name
      }
    } else {
      byId.set(tag.supplier_id, {
        id: tag.supplier_id,
        label: supplierDisplayLabel(tag),
        count: 1,
      })
    }
  }
  const options = [...byId.values()].sort((a, b) => {
    if (b.count !== a.count) return b.count - a.count
    return a.label.localeCompare(b.label)
  })
  return {
    options,
    untaggedCount,
    hasAnyTagged: options.length > 0,
  }
}

export function matchesSupplierFilter(
  vm: Vm,
  filter: SupplierFilterValue
): boolean {
  if (!filter || filter === 'all') return true
  const tag = supplierOfSlot(vm)
  if (filter === 'untagged') return tag === null
  return tag?.supplier_id === filter
}
