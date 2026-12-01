/**
 * AFO key metadata & buyer routing scope SSOT (`afo_key_meta` in SettingsRepo).
 *
 * Provides zero-migration storage (100% SQLite & PostgreSQL parity) for AFO-owned
 * inference keys:
 *   - `supplier_self`: supplier self-test keys, strictly isolated to that supplier's
 *     own resources and flagged `exclude_from_consumption: true` so self-testing never
 *     counts toward billable payout or consumption.
 *   - `buyer`: real end-user buyer keys stored fail-closed as `permission_tier: 'tenant'`
 *     with `owner_id: 'afo-buyer:<uid>'`. When `backend_mode === 'afo'`, buyer keys
 *     dynamically route ONLY across AFO supplier-tagged resources (`external_source === 'afo'`
 *     and non-null `owner_user_id` for VMs), mathematically excluding platform VMs
 *     and any untagged third-party/other-instance tenant VMs.
 */

import { getDb, isDbOpen } from '../db/database.mjs'
import { SettingsRepo } from '../db/repos/settings-repo.mjs'
import { normalizeOwnerId } from '../admin/resource-owner.mjs'
import { normalizeGroupType, parseAllowedIds, vmGroupType } from '../admin/key-scope.mjs'

export const AFO_KEY_META_KEY = 'afo_key_meta'
export const AFO_KEY_META_ARCHIVE_KEY = 'afo_key_meta_archive'
export const AFO_KEY_ROLES = Object.freeze(['supplier_self', 'buyer'])
export const AFO_KEY_FORMATS = Object.freeze(['anthropic', 'openai', 'gemini', 'api', 'all'])
export const AFO_BUYER_OWNER_PREFIX = 'afo-buyer:'
const MAX_ARCHIVE_ENTRIES = 5000

const VALID_ROLES = new Set(AFO_KEY_ROLES)
const VALID_FORMATS = new Set(AFO_KEY_FORMATS)
// eslint-disable-next-line no-control-regex
const CTRL_RE = /[\u0000-\u001f\u007f]/g

function cleanStr(value, maxLen) {
  if (value == null) return null
  if (typeof value !== 'string' && typeof value !== 'number') return undefined
  const s = String(value).replace(CTRL_RE, '').trim()
  if (!s) return null
  return s.slice(0, maxLen)
}

export function afoBuyerOwnerId(afoUserId) {
  const uid = cleanStr(afoUserId, 128)
  return uid ? `${AFO_BUYER_OWNER_PREFIX}${uid}` : null
}

export function isAfoBuyerOwnerId(ownerId) {
  return typeof ownerId === 'string' && ownerId.startsWith(AFO_BUYER_OWNER_PREFIX)
}

function sanitizeStoredMeta(raw) {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null
  const roleRaw = cleanStr(raw.role ?? raw.afo_key_role, 32)
  const role = roleRaw ? roleRaw.toLowerCase() : null
  if (!role || !VALID_ROLES.has(role)) return null
  const afoUserId = cleanStr(raw.afo_user_id ?? raw.user_id, 128)
  const formatRaw = cleanStr(raw.format, 32)
  const format = formatRaw && VALID_FORMATS.has(formatRaw.toLowerCase()) ? formatRaw.toLowerCase() : null
  const excludeFromConsumption =
    typeof raw.exclude_from_consumption === 'boolean' ? raw.exclude_from_consumption : role === 'supplier_self'
  const dynamicAfoPool = typeof raw.dynamic_afo_pool === 'boolean' ? raw.dynamic_afo_pool : role === 'buyer'
  const updatedAt = cleanStr(raw.updated_at, 64) || new Date().toISOString()
  return {
    role,
    afo_user_id: afoUserId,
    exclude_from_consumption: excludeFromConsumption,
    format,
    dynamic_afo_pool: dynamicAfoPool,
    updated_at: updatedAt,
  }
}

export function parseAfoKeyMetaInput(body = {}, { existing = null, defaultUserId = null } = {}) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) {
    return { present: false, meta: existing || null }
  }
  const hasAny =
    Object.hasOwn(body, 'afo_key_role') ||
    Object.hasOwn(body, 'afo_user_id') ||
    Object.hasOwn(body, 'exclude_from_consumption') ||
    Object.hasOwn(body, 'format') ||
    Object.hasOwn(body, 'dynamic_afo_pool')
  if (!hasAny) {
    return { present: false, meta: existing || null }
  }

  let role = existing?.role || null
  if (Object.hasOwn(body, 'afo_key_role')) {
    const rawRole = cleanStr(body.afo_key_role, 32)
    if (!rawRole) {
      return { present: true, clear: true, meta: null }
    }
    const lower = rawRole.toLowerCase()
    if (!VALID_ROLES.has(lower)) {
      throw Object.assign(new Error("afo_key_role must be 'supplier_self' or 'buyer'"), {
        status: 400,
        code: 'invalid_afo_key_role',
      })
    }
    role = lower
  }
  if (!role) {
    throw Object.assign(new Error('afo_key_role is required when setting AFO key metadata'), {
      status: 400,
      code: 'invalid_afo_key_role',
    })
  }

  let afoUserId = existing?.afo_user_id ?? cleanStr(defaultUserId, 128) ?? null
  if (Object.hasOwn(body, 'afo_user_id')) {
    const parsed = cleanStr(body.afo_user_id, 128)
    if (parsed === undefined) {
      throw Object.assign(new Error('afo_user_id must be a string'), {
        status: 400,
        code: 'invalid_afo_key_meta',
      })
    }
    afoUserId = parsed
  }

  let format = existing?.format ?? null
  if (Object.hasOwn(body, 'format')) {
    if (body.format == null || body.format === '') {
      format = null
    } else {
      const parsed = cleanStr(body.format, 32)
      if (!parsed || !VALID_FORMATS.has(parsed.toLowerCase())) {
        throw Object.assign(new Error('format must be one of anthropic, openai, gemini, api, all'), {
          status: 400,
          code: 'invalid_afo_key_meta',
        })
      }
      format = parsed.toLowerCase()
    }
  }

  let excludeFromConsumption = existing ? existing.exclude_from_consumption : role === 'supplier_self'
  if (Object.hasOwn(body, 'exclude_from_consumption')) {
    if (typeof body.exclude_from_consumption !== 'boolean') {
      throw Object.assign(new Error('exclude_from_consumption must be a boolean'), {
        status: 400,
        code: 'invalid_afo_key_meta',
      })
    }
    excludeFromConsumption = body.exclude_from_consumption
  }

  let dynamicAfoPool = existing ? existing.dynamic_afo_pool : role === 'buyer'
  if (Object.hasOwn(body, 'dynamic_afo_pool')) {
    if (typeof body.dynamic_afo_pool !== 'boolean') {
      throw Object.assign(new Error('dynamic_afo_pool must be a boolean'), {
        status: 400,
        code: 'invalid_afo_key_meta',
      })
    }
    dynamicAfoPool = body.dynamic_afo_pool
  }

  return {
    present: true,
    clear: false,
    meta: {
      role,
      afo_user_id: afoUserId,
      exclude_from_consumption: excludeFromConsumption,
      format,
      dynamic_afo_pool: dynamicAfoPool,
      updated_at: new Date().toISOString(),
    },
  }
}

/**
 * Reconcile AFO `format="api"` with `category` so callers can never create or patch
 * a deadlocked key (`format="api"` paired with `category="oauth"`).
 */
export function reconcileAfoFormatCategory({
  format = null,
  existingFormat = null,
  hasFormat = false,
  category = null,
  hasCategory = false,
  currentCategory = null,
} = {}) {
  const effectiveFormat = hasFormat
    ? typeof format === 'string' && format.trim()
      ? format.trim().toLowerCase()
      : null
    : typeof existingFormat === 'string' && existingFormat.trim()
      ? existingFormat.trim().toLowerCase()
      : null
  const normalizedCat =
    hasCategory && category != null && String(category).trim() !== '' ? String(category).trim().toLowerCase() : null
  if (effectiveFormat === 'api') {
    if (normalizedCat === 'oauth') {
      throw Object.assign(new Error('format="api" is incompatible with category="oauth"'), {
        status: 400,
        code: 'invalid_afo_key_meta',
      })
    }
    if (!hasCategory) {
      return { category: 'api', autoSelected: true }
    }
    return { category: normalizedCat || currentCategory || 'api', autoSelected: false }
  }
  return { category: hasCategory ? normalizedCat : currentCategory, autoSelected: false }
}

export function attachAfoKeyMeta(view, meta = null) {
  if (!view || typeof view !== 'object') return view
  const normalized = sanitizeStoredMeta(meta)
  return {
    ...view,
    afo_meta: normalized,
    afo_key_role: normalized?.role ?? null,
    afo_user_id: normalized?.afo_user_id ?? null,
    exclude_from_consumption: normalized ? Boolean(normalized.exclude_from_consumption) : false,
    format: normalized?.format ?? null,
  }
}

export class AfoKeyMetaStore {
  constructor({ db = null, settings = null } = {}) {
    this._db = db || null
    this._settings = settings || null
    this._memory = {}
    this._archiveMemory = {}
  }

  _repo() {
    if (this._settings) return this._settings
    if (this._db) return new SettingsRepo(this._db)
    if (isDbOpen()) return new SettingsRepo(getDb())
    return null
  }

  _readKey(storageKey, fallbackMem) {
    const repo = this._repo()
    if (!repo) return { ...fallbackMem }
    try {
      const raw = repo.get(storageKey, {})
      return raw && typeof raw === 'object' && !Array.isArray(raw) ? { ...raw } : {}
    } catch {
      return { ...fallbackMem }
    }
  }

  _readAll() {
    return this._readKey(AFO_KEY_META_KEY, this._memory)
  }

  _writeAll(next) {
    this._memory = { ...next }
    const repo = this._repo()
    if (repo) repo.set(AFO_KEY_META_KEY, next)
  }

  _readArchive() {
    return this._readKey(AFO_KEY_META_ARCHIVE_KEY, this._archiveMemory)
  }

  _writeArchive(next) {
    const entries = Object.entries(next)
    let trimmed = next
    if (entries.length > MAX_ARCHIVE_ENTRIES) {
      entries.sort((a, b) =>
        String(b[1]?.deleted_at || b[1]?.updated_at || '').localeCompare(
          String(a[1]?.deleted_at || a[1]?.updated_at || ''),
        ),
      )
      trimmed = Object.fromEntries(entries.slice(0, MAX_ARCHIVE_ENTRIES))
    }
    this._archiveMemory = { ...trimmed }
    const repo = this._repo()
    if (repo) repo.set(AFO_KEY_META_ARCHIVE_KEY, trimmed)
  }

  get(keyId) {
    const id = String(keyId || '').trim()
    if (!id) return null
    const all = this._readAll()
    return sanitizeStoredMeta(all[id])
  }

  set(keyId, meta) {
    const id = String(keyId || '').trim()
    if (!id) return null
    const normalized = sanitizeStoredMeta({
      ...meta,
      updated_at: new Date().toISOString(),
    })
    if (!normalized) return this.remove(id)
    const all = this._readAll()
    all[id] = normalized
    this._writeAll(all)
    const arch = this._readArchive()
    if (Object.hasOwn(arch, id)) {
      delete arch[id]
      this._writeArchive(arch)
    }
    return normalized
  }

  /**
   * Archive active key metadata on key deletion: removes from active map (`get(id) === null`)
   * while preserving historical attribution (`role`, `afo_user_id`, `exclude_from_consumption`)
   * so usage reports never retroactively turn deleted supplier self-test traffic into billable
   * usage or drop deleted buyer keys' historical logs.
   */
  archive(keyId) {
    const id = String(keyId || '').trim()
    if (!id) return null
    const all = this._readAll()
    if (Object.hasOwn(all, id)) {
      const normalized = sanitizeStoredMeta(all[id])
      delete all[id]
      this._writeAll(all)
      if (normalized) {
        const arch = this._readArchive()
        arch[id] = {
          ...normalized,
          deleted_at: new Date().toISOString(),
        }
        this._writeArchive(arch)
      }
    }
    return null
  }

  remove(keyId) {
    const id = String(keyId || '').trim()
    if (!id) return null
    const all = this._readAll()
    if (Object.hasOwn(all, id)) {
      delete all[id]
      this._writeAll(all)
    }
    return null
  }

  getAllMap({ includeArchived = false } = {}) {
    const out = new Map()
    if (includeArchived) {
      const arch = this._readArchive()
      for (const [keyId, raw] of Object.entries(arch)) {
        const normalized = sanitizeStoredMeta(raw)
        if (normalized) out.set(keyId, { ...normalized, archived: true, deleted_at: cleanStr(raw?.deleted_at, 64) })
      }
    }
    const all = this._readAll()
    for (const [keyId, raw] of Object.entries(all)) {
      const normalized = sanitizeStoredMeta(raw)
      if (normalized) out.set(keyId, normalized)
    }
    return out
  }
}

function isAfoTaggedVm(vm, vmTags) {
  if (!vm?.id) return false
  if (!normalizeOwnerId(vm.owner_user_id)) return false
  const tag = vmTags.get(vm.id)
  return Boolean(tag && tag.external_source === 'afo')
}

function isAfoTaggedGemini(env, geminiTags) {
  const id = String(env?.id ?? env?.env_id ?? '').trim()
  if (!id) return false
  const tag = geminiTags.get(id)
  return Boolean(tag && tag.external_source === 'afo')
}

function isAfoTaggedEndpoint(ep, endpointTags) {
  const id = String(ep?.id || '').trim()
  if (!id) return false
  const tag = endpointTags.get(id)
  return Boolean(tag && tag.external_source === 'afo')
}

function endpointMatchesGroupType(ep, groupType) {
  if (!groupType || groupType === 'all') return true
  const proto = String(ep?.protocol || ep?.kind || '').toLowerCase()
  if (groupType === 'anthropic') return proto === 'anthropic' || proto === 'claude' || proto === ''
  if (groupType === 'openai') return proto === 'openai' || proto === 'codex'
  if (groupType === 'gemini') return proto === 'gemini' || proto === 'google'
  return true
}

/**
 * Validate explicit resource pins on an AFO buyer key at write time.
 * Forbids pinning platform VMs (owner_user_id == null), pools, or non-AFO resources.
 */
export function assertAfoBuyerKeyResourcePins({
  vms = [],
  endpoints = [],
  geminiEnvs = [],
  supplierTagStore = null,
  policy = null,
} = {}) {
  if (!policy || !supplierTagStore) return
  if (
    policy.vm_pool_id ||
    policy.default_pool_id ||
    (Array.isArray(policy.allowed_pool_ids) && policy.allowed_pool_ids.length > 0)
  ) {
    throw Object.assign(new Error('AFO 买家密钥不能绑定平台调度池或 VM 池'), {
      code: 'scope_owner_mismatch',
      status: 403,
    })
  }
  const vmTags = supplierTagStore.mapFor('vm')
  const geminiTags = supplierTagStore.mapFor('gemini')
  const endpointTags = supplierTagStore.mapFor('endpoint')

  if (Array.isArray(policy.allowed_vms) && policy.allowed_vms.length > 0) {
    const vmById = new Map((vms || []).map((v) => [v.id, v]))
    for (const id of policy.allowed_vms) {
      const vm = vmById.get(id)
      if (!vm) {
        throw Object.assign(new Error(`所选 VM 不存在: ${id}`), { code: 'key_vm_unknown', status: 400 })
      }
      if (!isAfoTaggedVm(vm, vmTags)) {
        throw Object.assign(new Error(`AFO 买家密钥不能绑定非 AFO 供应商 VM: ${id}`), {
          code: 'scope_owner_mismatch',
          status: 403,
        })
      }
    }
  }

  const pinnedEndpoints = [
    ...(policy.api_endpoint_id ? [policy.api_endpoint_id] : []),
    ...(Array.isArray(policy.allowed_endpoints) ? policy.allowed_endpoints : []),
  ]
  if (pinnedEndpoints.length > 0) {
    const epById = new Map((endpoints || []).map((e) => [e.id, e]))
    for (const id of pinnedEndpoints) {
      const ep = epById.get(id)
      if (!ep) {
        throw Object.assign(new Error(`所选 API 渠道不存在: ${id}`), { code: 'api_endpoint_not_found', status: 400 })
      }
      if (!isAfoTaggedEndpoint(ep, endpointTags)) {
        throw Object.assign(new Error(`AFO 买家密钥不能绑定非 AFO 供应商 API 渠道: ${id}`), {
          code: 'scope_owner_mismatch',
          status: 403,
        })
      }
    }
  }

  if (Array.isArray(policy.allowed_gemini_envs) && policy.allowed_gemini_envs.length > 0) {
    const envIds = new Set((geminiEnvs || []).map((e) => String(e?.id ?? e?.env_id ?? '').trim()).filter(Boolean))
    for (const id of policy.allowed_gemini_envs) {
      if (envIds.size > 0 && !envIds.has(id)) {
        throw Object.assign(new Error(`所选 Gemini 环境不存在: ${id}`), {
          code: 'gemini_environment_not_found',
          status: 400,
        })
      }
      const tag = geminiTags.get(id)
      if (!tag || tag.external_source !== 'afo') {
        throw Object.assign(new Error(`AFO 买家密钥不能绑定非 AFO 供应商 Gemini 环境: ${id}`), {
          code: 'scope_owner_mismatch',
          status: 403,
        })
      }
    }
  }
}

/**
 * Compute live fail-closed routing scope for an AFO buyer inference key.
 *
 * Returns `null` for non-buyer keys or when `backend_mode !== 'afo'`.
 * When active, strictly intersects AFO-tagged supplier resources (never platform VMs,
 * never untagged tenant VMs from other instances) with any explicit key pins,
 * respecting `category` (oauth/api/all) and `group_type` (all/anthropic/openai/gemini).
 */
export function resolveAfoBuyerResourceScope({
  keyRecord = null,
  keyMeta = null,
  backendModeStore = null,
  supplierTagStore = null,
  vms = [],
  geminiEnvs = null,
  apiEndpoints = [],
} = {}) {
  if (!keyRecord?.id) return null
  if (!backendModeStore?.getConfig?.().enabled) return null
  if (!keyMeta || keyMeta.role !== 'buyer') return null
  if (!supplierTagStore) {
    return {
      active: true,
      role: 'buyer',
      afoUserId: keyMeta.afo_user_id || null,
      allowedVms: [],
      allowedNodeKeys: ['__no_eligible_node__'],
      allowedGeminiEnvs: [],
      allowedEndpoints: [],
      vmOwnerScope: { type: 'none' },
      geminiOwnerScope: { type: 'none' },
      endpointOwnerScope: { type: 'none' },
    }
  }

  const vmTags = supplierTagStore.mapFor('vm')
  const geminiTags = supplierTagStore.mapFor('gemini')
  const endpointTags = supplierTagStore.mapFor('endpoint')

  const category =
    keyRecord.category === 'api' || keyMeta.format === 'api' ? 'api' : keyRecord.category === 'oauth' ? 'oauth' : 'all'
  const groupType = normalizeGroupType(keyRecord.group_type, { fallback: 'all' }) || 'all'
  const pinnedVms = parseAllowedIds(keyRecord.allowed_vms)
  const pinnedGemini = parseAllowedIds(keyRecord.allowed_gemini_envs)
  const pinnedEndpointSingle = normalizeOwnerId(keyRecord.api_endpoint_id)
  let pinnedEndpoints = parseAllowedIds(keyRecord.allowed_endpoints)
  if (pinnedEndpointSingle) {
    pinnedEndpoints = pinnedEndpoints.length
      ? pinnedEndpoints.filter((id) => id === pinnedEndpointSingle)
      : [pinnedEndpointSingle]
  }

  const eligibleVms =
    category === 'api' || groupType === 'gemini'
      ? []
      : (vms || []).filter((vm) => {
          if (!isAfoTaggedVm(vm, vmTags)) return false
          if (groupType !== 'all' && vmGroupType(vm) !== groupType) return false
          if (pinnedVms.length > 0 && !pinnedVms.includes(vm.id)) return false
          return true
        })

  const allowedVms = eligibleVms.map((vm) => vm.id)
  const allowedNodeKeys =
    eligibleVms.length > 0
      ? eligibleVms.map((vm) => `${vmGroupType(vm) === 'openai' ? 'codex_vm' : 'claude_vm'}:${vm.id}`)
      : ['__no_eligible_node__']

  const geminiAllowedByGroup = category !== 'api' && (groupType === 'all' || groupType === 'gemini')
  let allowedGeminiEnvs = []
  if (geminiAllowedByGroup) {
    if (Array.isArray(geminiEnvs)) {
      allowedGeminiEnvs = geminiEnvs
        .filter((env) => {
          if (!isAfoTaggedGemini(env, geminiTags)) return false
          const id = String(env.id ?? env.env_id ?? '').trim()
          if (pinnedGemini.length > 0 && !pinnedGemini.includes(id)) return false
          return true
        })
        .map((env) => String(env.id ?? env.env_id ?? '').trim())
        .filter(Boolean)
    } else {
      allowedGeminiEnvs = [...geminiTags.entries()]
        .filter(([, tag]) => tag?.external_source === 'afo')
        .map(([id]) => id)
        .filter((id) => pinnedGemini.length === 0 || pinnedGemini.includes(id))
    }
  }

  const eligibleEndpoints =
    category === 'oauth'
      ? []
      : (apiEndpoints || []).filter((ep) => {
          if (!isAfoTaggedEndpoint(ep, endpointTags)) return false
          if (!endpointMatchesGroupType(ep, groupType)) return false
          if (pinnedEndpoints.length > 0 && !pinnedEndpoints.includes(ep.id)) return false
          return true
        })
  const allowedEndpoints = eligibleEndpoints.map((ep) => ep.id)

  return {
    active: true,
    role: 'buyer',
    category,
    afoUserId: keyMeta.afo_user_id || null,
    allowedVms,
    allowedNodeKeys,
    allowedGeminiEnvs,
    allowedEndpoints,
    vmOwnerScope: allowedVms.length > 0 ? { type: 'any' } : { type: 'none' },
    geminiOwnerScope: allowedGeminiEnvs.length > 0 ? { type: 'any' } : { type: 'none' },
    endpointOwnerScope: allowedEndpoints.length > 0 ? { type: 'any' } : { type: 'none' },
  }
}
