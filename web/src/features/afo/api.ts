import { api } from '@/lib/api'
import { geminiResource } from '@/features/import/gemini-operations'
import type { SupplierTag } from './types'

export type SupplierPatchInput = {
  supplier: {
    supplier_id: string
    supplier_name?: string | null
    supplier_email?: string | null
    supplier_tier?: string | null
    external_source?: string | null
  } | null
}

export type SupplierPatchResponse = {
  id: string
  supplier: SupplierTag | null
  supplier_id: string | null
  supplier_name: string | null
  owner_user_id?: string | null
}

export function patchSlotSupplier(
  vm: { id: string; gemini?: unknown },
  payload: SupplierPatchInput
): Promise<SupplierPatchResponse> {
  const endpoint = vm.gemini
    ? `${geminiResource(vm.id)}/supplier`
    : `/api/panel/vms/${encodeURIComponent(vm.id)}/supplier`
  return api<SupplierPatchResponse>(endpoint, {
    method: 'PATCH',
    body: JSON.stringify(payload),
  })
}
