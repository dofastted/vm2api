/**
 * Supplier tag store (`afo_supplier_tags` in SettingsRepo).
 *
 * Provides a unified, migration-free SSOT (100% SQLite & PostgreSQL parity) for
 * tagging VMs (`vm:<id>`) and Gemini environments (`gemini:<id>`) with supplier
 * attribution (`supplier_id`, `supplier_name`, `supplier_email`, `supplier_tier`,
 * `external_source`, `updated_at`).
 */

import { getDb, isDbOpen } from '../db/database.mjs'
import { SettingsRepo } from '../db/repos/settings-repo.mjs'

export const AFO_SUPPLIER_TAGS_KEY = 'afo_supplier_tags'

const VALID_KINDS = new Set(['vm', 'gemini', 'endpoint'])
// eslint-disable-next-line no-control-regex
const CTRL_RE = /[\u0000-\u001f\u007f]/g

function cleanStr(value, maxLen) {
  if (value == null) return null
  if (typeof value !== 'string' && typeof value !== 'number') return undefined
  const s = String(value).replace(CTRL_RE, '').trim()
  if (!s) return null
  return s.slice(0, maxLen)
}

export function resourceTagKey(kind, id) {
  const k = String(kind || '')
    .trim()
    .toLowerCase()
  const rid = String(id || '').trim()
  if (!VALID_KINDS.has(k) || !rid) return null
  return `${k}:${rid}`
}

function sanitizeStoredTag(raw) {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null
  const supplierId = cleanStr(raw.supplier_id ?? raw.id, 128)
  if (!supplierId) return null
  const supplierName = cleanStr(raw.supplier_name ?? raw.name, 120)
  const supplierEmail = cleanStr(raw.supplier_email ?? raw.email, 254)
  const supplierTier = cleanStr(raw.supplier_tier ?? raw.tier, 64)
  const externalSource = cleanStr(raw.external_source ?? raw.source, 64) || 'manual'
  const updatedAt = cleanStr(raw.updated_at, 64) || new Date().toISOString()
  return {
    supplier_id: supplierId,
    supplier_name: supplierName || null,
    supplier_email: supplierEmail || null,
    supplier_tier: supplierTier || null,
    external_source: externalSource,
    updated_at: updatedAt,
  }
}

/**
 * Parse supplier tag fields from either a nested `supplier` object (accepting both
 * `{ supplier_id, supplier_name, ... }` and `{ id, name, ... }`) or flat top-level
 * `supplier_id` / `supplier_name` / `supplier_email` / `supplier_tier` / `external_source`.
 */
export function parseSupplierTagInput(body, { fallbackOwnerId = null, defaultSource = 'manual' } = {}) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) {
    return { present: false, clear: false, tag: null }
  }
  const hasNested = Object.hasOwn(body, 'supplier')
  const hasFlat =
    Object.hasOwn(body, 'supplier_id') ||
    Object.hasOwn(body, 'supplier_name') ||
    Object.hasOwn(body, 'supplier_email') ||
    Object.hasOwn(body, 'supplier_tier') ||
    Object.hasOwn(body, 'external_source')

  if (!hasNested && !hasFlat) {
    return { present: false, clear: false, tag: null }
  }

  if (hasNested && body.supplier === null && !hasFlat) {
    return { present: true, clear: true, tag: null }
  }

  let nested = null
  if (hasNested && body.supplier !== undefined && body.supplier !== null) {
    if (typeof body.supplier !== 'object' || Array.isArray(body.supplier)) {
      throw Object.assign(new Error('supplier must be an object or null'), {
        status: 400,
        code: 'invalid_supplier_tag',
      })
    }
    nested = body.supplier
  }

  const rawId = nested?.supplier_id ?? nested?.id ?? body.supplier_id
  const rawName = nested?.supplier_name ?? nested?.name ?? body.supplier_name
  const rawEmail = nested?.supplier_email ?? nested?.email ?? body.supplier_email
  const rawTier = nested?.supplier_tier ?? nested?.tier ?? body.supplier_tier
  const rawSource = nested?.external_source ?? nested?.source ?? body.external_source

  const supplierId = cleanStr(rawId, 128)
  const supplierName = cleanStr(rawName, 120)
  const supplierEmail = cleanStr(rawEmail, 254)
  const supplierTier = cleanStr(rawTier, 64)
  const externalSource = cleanStr(rawSource, 64)

  if (
    supplierId === undefined ||
    supplierName === undefined ||
    supplierEmail === undefined ||
    supplierTier === undefined ||
    externalSource === undefined
  ) {
    throw Object.assign(new Error('supplier tag fields must be strings'), {
      status: 400,
      code: 'invalid_supplier_tag',
    })
  }

  // Explicit clear: supplier_id cleared to null/empty with no identifying metadata.
  if (!supplierId && !supplierName && !supplierEmail && !supplierTier) {
    return { present: true, clear: true, tag: null }
  }

  const resolvedId = supplierId || cleanStr(fallbackOwnerId, 128)
  if (!resolvedId) {
    throw Object.assign(new Error('supplier_id is required when setting supplier metadata'), {
      status: 400,
      code: 'invalid_supplier_tag',
    })
  }

  return {
    present: true,
    clear: false,
    tag: {
      supplier_id: resolvedId,
      supplier_name: supplierName || null,
      supplier_email: supplierEmail || null,
      supplier_tier: supplierTier || null,
      external_source: externalSource || cleanStr(defaultSource, 64) || 'manual',
      updated_at: new Date().toISOString(),
    },
  }
}

export function attachSupplierFields(item, tag = null) {
  if (!item || typeof item !== 'object') return item
  const normalized = sanitizeStoredTag(tag)
  return {
    ...item,
    supplier: normalized,
    supplier_id: normalized?.supplier_id ?? null,
    supplier_name: normalized?.supplier_name ?? null,
  }
}

export class SupplierTagStore {
  constructor({ db = null, settings = null, onChange = null } = {}) {
    this._db = db || null
    this._settings = settings || null
    this._onChange = typeof onChange === 'function' ? onChange : null
    this._memory = {}
  }

  _repo() {
    if (this._settings) return this._settings
    if (this._db) return new SettingsRepo(this._db)
    if (isDbOpen()) return new SettingsRepo(getDb())
    return null
  }

  _readAll() {
    const repo = this._repo()
    if (!repo) return { ...this._memory }
    try {
      const raw = repo.get(AFO_SUPPLIER_TAGS_KEY, {})
      return raw && typeof raw === 'object' && !Array.isArray(raw) ? { ...raw } : {}
    } catch {
      return { ...this._memory }
    }
  }

  _writeAll(next) {
    this._memory = { ...next }
    const repo = this._repo()
    if (repo) repo.set(AFO_SUPPLIER_TAGS_KEY, next)
    try {
      this._onChange?.()
    } catch {}
  }

  get(kind, id) {
    const key = resourceTagKey(kind, id)
    if (!key) return null
    const store = this._readAll()
    return sanitizeStoredTag(store[key])
  }

  set(kind, id, tag) {
    const key = resourceTagKey(kind, id)
    if (!key) return null
    const normalized = sanitizeStoredTag({
      ...tag,
      updated_at: new Date().toISOString(),
    })
    if (!normalized) return this.remove(kind, id)
    const store = this._readAll()
    store[key] = normalized
    this._writeAll(store)
    return normalized
  }

  remove(kind, id) {
    const key = resourceTagKey(kind, id)
    if (!key) return null
    const store = this._readAll()
    if (Object.hasOwn(store, key)) {
      delete store[key]
      this._writeAll(store)
    }
    return null
  }

  rename(kind, oldId, newId) {
    const oldKey = resourceTagKey(kind, oldId)
    const newKey = resourceTagKey(kind, newId)
    if (!oldKey || !newKey || oldKey === newKey) return null
    const store = this._readAll()
    const existing = sanitizeStoredTag(store[oldKey])
    if (!existing) return null
    delete store[oldKey]
    store[newKey] = { ...existing, updated_at: new Date().toISOString() }
    this._writeAll(store)
    return store[newKey]
  }

  mapFor(kind) {
    const prefix = `${String(kind || '')
      .trim()
      .toLowerCase()}:`
    const out = new Map()
    const store = this._readAll()
    for (const [k, raw] of Object.entries(store)) {
      if (!k.startsWith(prefix)) continue
      const tag = sanitizeStoredTag(raw)
      if (tag) out.set(k.slice(prefix.length), tag)
    }
    return out
  }

  applyFromBody(kind, id, body, { fallbackOwnerId = null, afoMode = false, defaultSource = null } = {}) {
    const parsed = parseSupplierTagInput(body, {
      fallbackOwnerId,
      defaultSource: defaultSource || (afoMode ? 'afo' : 'manual'),
    })
    if (parsed.present) {
      if (parsed.clear) return this.remove(kind, id)
      return this.set(kind, id, parsed.tag)
    }
    const existing = this.get(kind, id)
    if (existing) return existing
    const fallback = cleanStr(fallbackOwnerId, 128)
    if (afoMode && fallback) {
      return this.set(kind, id, {
        supplier_id: fallback,
        supplier_name: null,
        supplier_email: null,
        supplier_tier: null,
        external_source: defaultSource || 'afo',
      })
    }
    return null
  }

  aggregateCatalog({ vms = [], geminiEnvs = [], apiEndpoints = [] } = {}) {
    const vmTags = this.mapFor('vm')
    const geminiTags = this.mapFor('gemini')
    const endpointTags = this.mapFor('endpoint')
    const byId = new Map()

    const ensureEntry = (tag) => {
      let row = byId.get(tag.supplier_id)
      if (!row) {
        row = {
          supplier_id: tag.supplier_id,
          id: tag.supplier_id,
          supplier_name: tag.supplier_name || null,
          name: tag.supplier_name || null,
          supplier_email: tag.supplier_email || null,
          supplier_tier: tag.supplier_tier || null,
          external_source: tag.external_source || 'manual',
          vm_count: 0,
          gemini_count: 0,
          gemini_env_count: 0,
          endpoint_count: 0,
          total_count: 0,
          updated_at: tag.updated_at || null,
        }
        byId.set(tag.supplier_id, row)
      } else {
        if (!row.supplier_name && tag.supplier_name) {
          row.supplier_name = tag.supplier_name
          row.name = tag.supplier_name
        }
        if (!row.supplier_email && tag.supplier_email) row.supplier_email = tag.supplier_email
        if (!row.supplier_tier && tag.supplier_tier) row.supplier_tier = tag.supplier_tier
        if (tag.updated_at && (!row.updated_at || tag.updated_at > row.updated_at)) {
          row.updated_at = tag.updated_at
        }
      }
      return row
    }

    for (const vm of vms) {
      if (!vm?.id) continue
      const tag = sanitizeStoredTag(vm.supplier) || vmTags.get(vm.id) || null
      if (!tag) continue
      const row = ensureEntry(tag)
      row.vm_count += 1
      row.total_count += 1
    }

    for (const env of geminiEnvs) {
      if (!env?.id) continue
      const tag = sanitizeStoredTag(env.supplier) || geminiTags.get(env.id) || null
      if (!tag) continue
      const row = ensureEntry(tag)
      row.gemini_count += 1
      row.gemini_env_count += 1
      row.total_count += 1
    }

    for (const ep of apiEndpoints) {
      if (!ep?.id) continue
      const tag = sanitizeStoredTag(ep.supplier) || endpointTags.get(ep.id) || null
      if (!tag) continue
      const row = ensureEntry(tag)
      row.endpoint_count += 1
      row.total_count += 1
    }

    return [...byId.values()].sort((a, b) => {
      if (b.total_count !== a.total_count) return b.total_count - a.total_count
      return String(a.supplier_name || a.supplier_id).localeCompare(String(b.supplier_name || b.supplier_id))
    })
  }
}
