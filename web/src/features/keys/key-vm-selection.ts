import type { Vm } from '@/types/panel-vm'
import { isCodexVm } from '@/lib/vm-kind'
import type { KeyGroupType, KeyLimitsDraft } from './key-payload'

export function vmsInGroup(vms: Vm[], group: KeyGroupType): Vm[] {
  if (group === 'openai') return vms.filter((vm) => isCodexVm(vm))
  if (group === 'anthropic') return vms.filter((vm) => !isCodexVm(vm))
  return []
}

export function vmsInScope(
  vms: Vm[],
  group: KeyGroupType,
  options: {
    permissionTier?: 'platform' | 'tenant' | 'resource'
    ownerId?: string | null
    filterByOwner?: boolean
  } = {}
): Vm[] {
  const base =
    group === 'all' && options.permissionTier === 'resource'
      ? vms
      : vmsInGroup(vms, group)
  if (!options.filterByOwner) return base
  const wantOwner = String(options.ownerId || '').trim()
  return base.filter((vm) => {
    const vmOwner = String(vm.owner_user_id || '').trim()
    return wantOwner ? vmOwner === wantOwner : !vmOwner
  })
}

/** Derive the visible selection without resetting other fields during a refetch. */
export function keyVmSelection(
  draft: KeyLimitsDraft,
  vms: Vm[],
  inventoryReady: boolean,
  options: { isAdmin?: boolean } = {}
) {
  if (draft.pool_binding_mode === 'strict_pool') {
    return { draft, removed: [] as string[], blocked: false }
  }
  const allowTenantEmpty =
    draft.permission_tier === 'tenant' &&
    Boolean(String(draft.owner_id || '').trim())
  const isResourceAll =
    draft.group_type === 'all' && draft.permission_tier === 'resource'
  const requiresVms =
    draft.category === 'oauth' && !allowTenantEmpty && !isResourceAll
  const scoped =
    (draft.category === 'oauth' || draft.category === 'all') &&
    (draft.group_type === 'anthropic' ||
      draft.group_type === 'openai' ||
      isResourceAll)
  if (!scoped || !inventoryReady) {
    return { draft, removed: [] as string[], blocked: scoped && requiresVms }
  }
  const visible = new Set(
    vmsInScope(vms, draft.group_type, {
      permissionTier: draft.permission_tier,
      ownerId: draft.owner_id,
      filterByOwner: Boolean(options.isAdmin),
    }).map((vm) => vm.id)
  )
  const allowed = [...new Set(draft.allowed_vms)].filter((id) =>
    visible.has(id)
  )
  return {
    draft: { ...draft, allowed_vms: allowed },
    removed: draft.allowed_vms.filter((id) => !visible.has(id)),
    blocked: requiresVms && allowed.length === 0,
  }
}
