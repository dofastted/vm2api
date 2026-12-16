/**
 * Panel-facing vm pool rules. The repo stores rows; this checks names and
 * that every member is a live slot and not already in another pool.
 */
import { VmPoolsRepo } from '../db/repos/vm-pools-repo.mjs'

const NAME_MAX = 40

export function normalizePoolName(value) {
  const name = String(value ?? '').trim()
  if (!name || name.length > NAME_MAX) {
    throw Object.assign(new Error(`账号池名称需要 1–${NAME_MAX} 个字符`), { code: 'invalid_vm_pool_name' })
  }
  return name
}

export function normalizePoolMembers(value, vms) {
  if (value == null) return null
  if (!Array.isArray(value)) {
    throw Object.assign(new Error('vm_ids 必须是数组'), { code: 'invalid_vm_pool_members' })
  }
  const known = new Set((vms || []).map((vm) => vm?.id).filter(Boolean))
  const ids = []
  const seen = new Set()
  for (const item of value) {
    const id = String(item || '').trim()
    if (!id || seen.has(id)) continue
    if (!known.has(id)) {
      throw Object.assign(new Error(`槽位 ${id} 不存在`), { code: 'vm_pool_vm_unknown', vm_id: id })
    }
    seen.add(id)
    ids.push(id)
  }
  return ids
}
function parsePoolPatch(patch = {}, vms = []) {
  const hasName = patch.name != null
  const hasEnabled = patch.enabled != null
  const hasVmIds = Object.hasOwn(patch, 'vm_ids')
  const name = hasName ? normalizePoolName(patch.name) : undefined
  if (hasEnabled && typeof patch.enabled !== 'boolean') {
    throw Object.assign(new Error('enabled 必须是布尔值'), { code: 'invalid_vm_pool_enabled' })
  }
  let vmIds
  if (hasVmIds) {
    if (!Array.isArray(patch.vm_ids)) {
      throw Object.assign(new Error('vm_ids 必须是数组'), { code: 'invalid_vm_pool_members' })
    }
    vmIds = normalizePoolMembers(patch.vm_ids, vms)
  }
  return {
    hasMutation: hasName || hasEnabled || hasVmIds,
    name,
    enabled: hasEnabled ? patch.enabled : undefined,
    vmIds,
  }
}

export function createVmPool(repo, { name, vm_ids, enabled = true } = {}, vms = [], opts = {}) {
  const normalizedName = normalizePoolName(name)
  const ids = vm_ids == null ? null : normalizePoolMembers(vm_ids, vms)
  return repo.insert({
    name: normalizedName,
    enabled: enabled !== false,
    vmIds: ids,
    syncAfterTx: opts?.syncAfterTx || null,
  })
}

export function updateVmPool(repo, id, patch = {}, vms = [], opts = {}) {
  const pool = repo.get(id)
  if (!pool) return null
  const parsed = parsePoolPatch(patch, vms)
  if (!parsed.hasMutation) return pool
  if (typeof repo.update === 'function') {
    return repo.update(id, { ...parsed, syncAfterTx: opts?.syncAfterTx || null })
  }
  let next = pool
  if (parsed.name !== undefined) next = repo.rename(id, parsed.name)
  if (parsed.enabled !== undefined) next = repo.setEnabled(id, parsed.enabled)
  if (parsed.vmIds !== undefined) next = repo.setMembers(id, parsed.vmIds)
  return next
}

export function deleteVmPool(repo, id, opts = {}) {
  if (typeof repo.deleteIfUnused === 'function') {
    return repo.deleteIfUnused(id, { syncAfterTx: opts?.syncAfterTx || null })
  }
  if (!repo.get(id)) return { ok: false, error: 'vm_pool_not_found' }
  const keys = repo.countKeys(id)
  if (keys > 0) {
    return { ok: false, error: 'vm_pool_in_use', keys }
  }
  repo.remove(id)
  return { ok: true }
}

export function vmPoolHttpStatus(code) {
  if (code === 'vm_pool_not_found') return 404
  if (
    code === 'vm_pool_in_use' ||
    code === 'vm_in_other_pool' ||
    code === 'vm_pool_name_taken' ||
    code === 'scheduler_pool_name_taken' ||
    code === 'scheduler_pool_slug_taken' ||
    code === 'scheduler_pool_in_use' ||
    code === 'key_exists'
  ) {
    return 409
  }
  return 400
}

export function assertVmPoolExists(repo, id) {
  if (!id) return
  if (!repo.get(id)) {
    throw Object.assign(new Error('账号池不存在'), { code: 'vm_pool_unknown' })
  }
}

export async function createVmPoolAsync(repo, { name, vm_ids, enabled = true } = {}, vms = [], opts = {}) {
  const normalizedName = normalizePoolName(name)
  const ids = vm_ids == null ? null : normalizePoolMembers(vm_ids, vms)
  return repo.insertAsync({
    name: normalizedName,
    enabled: enabled !== false,
    vmIds: ids,
    afterTx: opts?.afterTx || null,
    syncAfterTx: opts?.syncAfterTx || null,
  })
}

export async function updateVmPoolAsync(repo, id, patch = {}, vms = [], opts = {}) {
  const pool = await repo.getAsync(id)
  if (!pool) return null
  const parsed = parsePoolPatch(patch, vms)
  if (!parsed.hasMutation) return pool
  if (typeof repo.updateAsync === 'function') {
    return repo.updateAsync(id, {
      ...parsed,
      afterTx: opts?.afterTx || null,
      syncAfterTx: opts?.syncAfterTx || null,
    })
  }
  let next = pool
  if (parsed.name !== undefined) next = await repo.renameAsync(id, parsed.name)
  if (parsed.enabled !== undefined) next = await repo.setEnabledAsync(id, parsed.enabled)
  if (parsed.vmIds !== undefined) next = await repo.setMembersAsync(id, parsed.vmIds)
  return next
}

export async function deleteVmPoolAsync(repo, id, opts = {}) {
  if (typeof repo.deleteIfUnusedAsync === 'function') {
    return repo.deleteIfUnusedAsync(id, {
      afterTx: opts?.afterTx || null,
      syncAfterTx: opts?.syncAfterTx || null,
    })
  }
  if (!(await repo.getAsync(id))) return { ok: false, error: 'vm_pool_not_found' }
  const keys = await repo.countKeysAsync(id)
  if (keys > 0) {
    return { ok: false, error: 'vm_pool_in_use', keys }
  }
  await repo.removeAsync(id)
  return { ok: true }
}

export async function assertVmPoolExistsAsync(repo, id) {
  if (!id) return
  if (!(await repo.getAsync(id))) {
    throw Object.assign(new Error('账号池不存在'), { code: 'vm_pool_unknown' })
  }
}

export function vmPoolsFor(db, opts = undefined) {
  return new VmPoolsRepo(db, opts)
}
