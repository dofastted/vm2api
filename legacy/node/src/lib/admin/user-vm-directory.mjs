/**
 * Admin directory of users and the VMs they own: one row per user, paged by user.
 * Ownership comes from the VM records (vm.json via listVms) and the Gemini owner map,
 * the same sources resource-owner.mjs reads; this module only groups and pages them.
 */

import { normalizeOwnerId, vmOwnerId } from './resource-owner.mjs'

export const USER_VM_PAGE_DEFAULT = 50
export const USER_VM_PAGE_MAX = 200
/** Row id for VMs without an owner. Not a valid user id, so it cannot collide. */
export const PLATFORM_ROW_ID = '__platform__'

/** Fields the directory needs to name and badge a VM. Credentials never pass through. */
const VM_FIELDS = [
  'id',
  'name',
  'email',
  'platform',
  'status',
  'schedulable',
  'has_token',
  'origin',
  'account_tier',
  'account_tier_source',
  'subscription_type',
  'verified_subscription',
  'rate_limit_tier',
  'plan_type',
  'chatgpt_plan_type',
]

function vmEntry(vm) {
  const entry = { kind: 'vm' }
  for (const key of VM_FIELDS) {
    if (vm[key] !== undefined) entry[key] = vm[key]
  }
  return entry
}

function geminiEntry(envId) {
  return { kind: 'gemini', id: envId, name: envId }
}

function byName(a, b) {
  return String(a.name || a.id).localeCompare(String(b.name || b.id)) || String(a.id).localeCompare(String(b.id))
}

function groupByOwner(vms, geminiOwners) {
  const groups = new Map()
  const add = (owner, entry) => {
    const list = groups.get(owner)
    if (list) list.push(entry)
    else groups.set(owner, [entry])
  }
  for (const vm of vms || []) {
    if (vm?.id) add(vmOwnerId(vm) || PLATFORM_ROW_ID, vmEntry(vm))
  }
  for (const [envId, owner] of geminiOwners || []) {
    const id = normalizeOwnerId(owner)
    if (envId && id) add(id, geminiEntry(String(envId)))
  }
  for (const list of groups.values()) list.sort(byName)
  return groups
}

function buildRows(users, groups) {
  const knownIds = new Set()
  const userRows = [...(users || [])]
    .sort(
      (a, b) =>
        String(a.username || '').localeCompare(String(b.username || '')) || String(a.id).localeCompare(String(b.id)),
    )
    .map((user) => {
      knownIds.add(user.id)
      return {
        user_id: user.id,
        username: user.username,
        role: user.role,
        enabled: user.enabled !== false,
        vms: groups.get(user.id) || [],
      }
    })
  const missingRows = [...groups.keys()]
    .filter((id) => id !== PLATFORM_ROW_ID && !knownIds.has(id))
    .sort()
    .map((id) => ({ user_id: id, username: null, missing_user: true, vms: groups.get(id) }))
  const platform = groups.get(PLATFORM_ROW_ID)
  const platformRows = platform ? [{ user_id: PLATFORM_ROW_ID, username: null, platform: true, vms: platform }] : []
  return [...userRows, ...missingRows, ...platformRows].map((row) => ({ ...row, vm_count: row.vms.length }))
}

function matches(row, needle) {
  if (
    String(row.username || '')
      .toLowerCase()
      .includes(needle)
  )
    return true
  return row.vms.some((vm) =>
    [vm.name, vm.id, vm.email].some((value) =>
      String(value || '')
        .toLowerCase()
        .includes(needle),
    ),
  )
}

/** `limit` defaults to 50 and is clamped to 1..200; `offset` is a non-negative integer. */
export function parseUserVmPage(searchParams) {
  const rawLimit = searchParams?.get?.('limit')
  const rawOffset = searchParams?.get?.('offset')
  const limit =
    rawLimit == null || rawLimit === ''
      ? USER_VM_PAGE_DEFAULT
      : Math.min(USER_VM_PAGE_MAX, Math.max(1, Math.trunc(Number(rawLimit)) || 1))
  const offset = Math.max(0, Math.trunc(Number(rawOffset)) || 0)
  return { limit, offset }
}

export function buildUserVmDirectory({
  users,
  vms,
  geminiOwners = null,
  q = '',
  limit = USER_VM_PAGE_DEFAULT,
  offset = 0,
} = {}) {
  const rows = buildRows(users, groupByOwner(vms, geminiOwners))
  const needle = String(q || '')
    .trim()
    .toLowerCase()
  const visible = needle ? rows.filter((row) => matches(row, needle)) : rows
  return {
    items: visible.slice(offset, offset + limit),
    total: visible.length,
    total_vms: visible.reduce((sum, row) => sum + row.vm_count, 0),
    limit,
    offset,
  }
}
