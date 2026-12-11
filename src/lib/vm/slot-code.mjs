/**
 * Single Source of Truth (SSOT) for provider-scoped slot code identities
 * (`vm-a-01`, `vm-c-01`, `g-01`) persisted in `slot_identities` with monotonic
 * per-provider counters stored in `settings['slot_code_seq']`.
 *
 * Physical slot IDs (`vm-01`, `gemini-<24hex>`) are NEVER mutated because CRAG
 * v2 and CRAGGemini cryptographically bind them into machine/slot permits.
 * Instead, `slot_code` acts as the stable human-facing identifier across panel
 * lists, logs, filters, and historical usage hydration.
 */
import { getDb, getPgPool, isDbOpen, withTransaction } from '../db/database.mjs'
import { SettingsRepo } from '../db/repos/settings-repo.mjs'
import { SlotIdentitiesRepo, listSlotIdentitiesByIdsPgAsync } from '../db/repos/slot-identities-repo.mjs'
import { normalizeVmKind } from './vm-kind.mjs'

export const SLOT_CODE_SEQ_SETTING_KEY = 'slot_code_seq'

const PROVIDER_PREFIX = {
  anthropic: 'vm-a-',
  openai: 'vm-c-',
  gemini: 'g-',
}

const VALID_PROVIDERS = new Set(['anthropic', 'openai', 'gemini'])

function cleanStr(val) {
  if (val == null) return null
  const s = String(val).trim()
  return s || null
}

/**
 * Normalize a provider string or VM object to `'anthropic' | 'openai' | 'gemini'`.
 * @param {string|object|null|undefined} input
 * @returns {'anthropic'|'openai'|'gemini'|''}
 */
export function normalizeSlotProvider(input) {
  if (input && typeof input === 'object') {
    const raw = String(input.provider || input.platform || input.family || input.kind || '')
      .trim()
      .toLowerCase()
    if (raw === 'gemini' || raw === 'google' || raw === 'antigravity') return 'gemini'
    if (String(input.id || '').startsWith('gemini-') || String(input.id || '').startsWith('gemini:')) return 'gemini'
    return normalizeVmKind(input).platform
  }
  const s = String(input || '')
    .trim()
    .toLowerCase()
  if (VALID_PROVIDERS.has(s)) return s
  if (s === 'claude') return 'anthropic'
  if (s === 'codex' || s === 'chatgpt' || s === 'gpt') return 'openai'
  if (s === 'google' || s === 'antigravity') return 'gemini'
  return ''
}

/**
 * Format a provider-scoped slot code (`vm-a-01`, `vm-c-01`, `g-01`).
 * @param {string} provider
 * @param {number} seq
 * @returns {string|null}
 */
export function formatSlotCode(provider, seq) {
  const p = normalizeSlotProvider(provider)
  const prefix = PROVIDER_PREFIX[p]
  const n = Number(seq)
  if (!prefix || !Number.isFinite(n) || n < 1) return null
  return `${prefix}${String(Math.floor(n)).padStart(2, '0')}`
}

/**
 * Parse a slot code (`vm-a-01`, `vm-c-01`, `g-01`) back into `{ provider, seq }`.
 * @param {string} code
 * @returns {{ provider: 'anthropic'|'openai'|'gemini', seq: number } | null}
 */
export function parseSlotCode(code) {
  if (typeof code !== 'string') return null
  const s = code.trim().toLowerCase()
  let m = s.match(/^vm-a-(\d+)$/)
  if (m) {
    const seq = Number.parseInt(m[1], 10)
    return seq >= 1 ? { provider: 'anthropic', seq } : null
  }
  m = s.match(/^vm-c-(\d+)$/)
  if (m) {
    const seq = Number.parseInt(m[1], 10)
    return seq >= 1 ? { provider: 'openai', seq } : null
  }
  m = s.match(/^g-(\d+)$/)
  if (m) {
    const seq = Number.parseInt(m[1], 10)
    return seq >= 1 ? { provider: 'gemini', seq } : null
  }
  return null
}

/**
 * Extract trailing numeric index from a VM ID (e.g. `vm-01` -> `1`, `vm-31` -> `31`).
 * @param {string} id
 * @returns {number|null}
 */
export function parseVmIndex(id) {
  if (typeof id !== 'string') return null
  const m = id.trim().match(/^vm-(?:[ac]-)?(\d+)$/i)
  if (!m) return null
  const n = Number.parseInt(m[1], 10)
  return Number.isFinite(n) ? n : null
}

/**
 * Produce the canonical `slot_id` matching `usage_logs.vm_id`.
 * Gemini uses `'gemini:<rawId>'` without double-prefixing if already prefixed.
 * @param {string} rawId
 * @param {string} provider
 * @returns {string}
 */
export function canonicalSlotId(rawId, provider) {
  const s = String(rawId || '').trim()
  if (!s) return ''
  const p = normalizeSlotProvider(provider)
  if (p === 'gemini') {
    return s.startsWith('gemini:') ? s : `gemini:${s}`
  }
  return s
}

/**
 * Strip the `gemini:` prefix from a canonical Gemini `slot_id`.
 * @param {string} slotId
 * @returns {string}
 */
export function rawIdFromSlotId(slotId) {
  const s = String(slotId || '').trim()
  return s.startsWith('gemini:') ? s.slice('gemini:'.length) : s
}

const LEGACY_AUTO_VM_ID_RE =
  /^(?:0*\d+|vm-(?:[ac]-|codex-)?0*\d+|(?:gemini:)?(?:g|gemini)-0*\d+|(?:gemini:)?gemini-[0-9a-f]{12,})$/i

/**
 * Return true when `name` is an empty/legacy auto-generated VM name
 * (`""`, `"01"`, `"31"`, `"vm-01"`, or matching an auto-generated `vmId` case-insensitively).
 * Genuine user custom names — including names explicitly matching a non-auto slot ID
 * such as `"gpt-demo"` (#2987) — return false.
 * @param {string|null|undefined} name
 * @param {string|null|undefined} vmId
 * @returns {boolean}
 */
export function isLegacyDefaultVmName(name, vmId = null) {
  const trimmed = String(name ?? '').trim()
  if (!trimmed) return true
  if (/^vm-\d+$/i.test(trimmed)) return true
  if (/^\d+$/.test(trimmed)) return true
  const id = String(vmId ?? '').trim()
  if (id && LEGACY_AUTO_VM_ID_RE.test(id) && trimmed.toLowerCase() === id.toLowerCase()) return true
  return false
}

/**
 * Reset legacy default VM names to `slotCode` while preserving real custom names.
 * @param {string|null|undefined} currentName
 * @param {string|null|undefined} vmId
 * @param {string|null|undefined} slotCode
 * @returns {string|null|undefined}
 */
export function resolveMigratedVmName(currentName, vmId, slotCode) {
  const code = cleanStr(slotCode)
  if (code && isLegacyDefaultVmName(currentName, vmId)) {
    return code
  }
  return currentName
}

function extractPersistedSlotSeq(item, provider) {
  if (!item || typeof item !== 'object') return null
  const parsed = typeof item.slot_code === 'string' ? parseSlotCode(item.slot_code) : null
  if (parsed && parsed.provider === provider) return parsed.seq
  const seq = Number(item.slot_seq)
  if (Number.isInteger(seq) && seq >= 1) return seq
  return null
}

function extractVmEmail(vm) {
  if (!vm || typeof vm !== 'object') return null
  return (
    cleanStr(vm.email) || cleanStr(vm.claude?.email) || cleanStr(vm.codex?.email) || cleanStr(vm.account?.email) || null
  )
}

function extractGeminiEmail(env) {
  if (!env || typeof env !== 'object') return null
  return (
    cleanStr(env.email) ||
    cleanStr(env.account?.email) ||
    cleanStr(env.account?.principal_email) ||
    cleanStr(env.computer_profile?.account?.principal_email) ||
    null
  )
}

function normalizeCounterMap(raw, dbMax = {}) {
  const src = raw && typeof raw === 'object' ? raw : {}
  const out = {}
  for (const p of VALID_PROVIDERS) {
    const a = Number(src[p])
    const b = Number(dbMax[p])
    out[p] = Math.max(Number.isFinite(a) && a > 0 ? Math.floor(a) : 0, Number.isFinite(b) && b > 0 ? Math.floor(b) : 0)
  }
  return out
}

/**
 * Create the SSOT Slot Identity Registry backed by `slot_identities` and
 * `settings['slot_code_seq']`.
 * @param {{ db?: object, pgPool?: import('pg').Pool|null, settingsRepo?: SettingsRepo, slotIdentitiesRepo?: SlotIdentitiesRepo }} [opts]
 */
export function createSlotIdentityRegistry({
  db = getDb(),
  pgPool = undefined,
  settingsRepo = null,
  slotIdentitiesRepo = null,
} = {}) {
  const repo = slotIdentitiesRepo || new SlotIdentitiesRepo(db)
  const settings = settingsRepo || new SettingsRepo(db)

  function resolvePgPool(override = null) {
    if (override && typeof override.query === 'function') return override
    if (pgPool !== undefined) return pgPool && typeof pgPool.query === 'function' ? pgPool : null
    if (db?.pgPool && typeof db.pgPool.query === 'function') return db.pgPool
    if (db?.engine === 'postgres' && isDbOpen() && db === getDb()) {
      const pool = getPgPool()
      if (pool && typeof pool.query === 'function') return pool
    }
    return null
  }

  /** @type {Map<string, object>} */
  const bySlotId = new Map()
  /** @type {Map<string, object>} */
  const byRawId = new Map()
  // Ids the table did not have, remembered briefly: Gemini lookups try several spellings of an id and
  // the first usually misses, and every miss was a blocking database round trip on the main thread.
  // A row written here clears its ids at once; one written by another controller shows within the TTL.
  /** @type {Map<string, number>} */
  const missedUntil = new Map()
  const MISS_TTL_MS = 30_000
  const MISS_MAX = 20_000

  function recentlyMissed(kind, key) {
    const until = missedUntil.get(`${kind}:${key}`)
    if (until === undefined) return false
    if (until > Date.now()) return true
    missedUntil.delete(`${kind}:${key}`)
    return false
  }

  function rememberMiss(kind, key) {
    if (missedUntil.size >= MISS_MAX) missedUntil.clear()
    missedUntil.set(`${kind}:${key}`, Date.now() + MISS_TTL_MS)
  }

  function cacheRow(row) {
    if (!row) return null
    missedUntil.delete(`s:${row.slot_id}`)
    missedUntil.delete(`r:${row.raw_id}`)
    bySlotId.set(row.slot_id, row)
    const prevRaw = byRawId.get(row.raw_id)
    if (!prevRaw || row.active || !prevRaw.active || row.updated_at >= prevRaw.updated_at) {
      byRawId.set(row.raw_id, row)
    }
    return row
  }

  function reload() {
    bySlotId.clear()
    byRawId.clear()
    missedUntil.clear()
    for (const row of repo.list()) {
      cacheRow(row)
    }
    return bySlotId.size
  }

  // Hydrate cache lazily/eagerly when table is ready.
  try {
    reload()
  } catch {}

  function readCounters() {
    const saved = settings.get(SLOT_CODE_SEQ_SETTING_KEY, null)
    const dbMax = repo.maxSeqByProvider()
    return normalizeCounterMap(saved, dbMax)
  }

  function writeCounters(counters) {
    settings.set(SLOT_CODE_SEQ_SETTING_KEY, {
      anthropic: counters.anthropic || 0,
      openai: counters.openai || 0,
      gemini: counters.gemini || 0,
    })
  }

  function getBySlotId(slotId) {
    const key = cleanStr(slotId)
    if (!key) return null
    const cached = bySlotId.get(key)
    if (cached) return cached
    if (recentlyMissed('s', key)) return null
    const row = repo.get(key)
    if (!row) rememberMiss('s', key)
    return row ? cacheRow(row) : null
  }

  function getByRawId(rawId) {
    const key = cleanStr(rawId)
    if (!key) return null
    const cached = byRawId.get(key)
    if (cached) return cached
    if (recentlyMissed('r', key)) return null
    const row = repo.getByRawId(key)
    if (!row) rememberMiss('r', key)
    return row ? cacheRow(row) : null
  }

  function getByCode(slotCode, { activeOnly = false } = {}) {
    const code = cleanStr(slotCode)
    if (!code) return null
    return repo.getByCode(code, { activeOnly })
  }

  function resolveSlotIdentity(idOrSlotId) {
    const key = cleanStr(idOrSlotId)
    if (!key) return null
    return getBySlotId(key) || getByRawId(key) || (key.startsWith('gemini:') ? getByRawId(rawIdFromSlotId(key)) : null)
  }

  function parseLookupItem(item) {
    if (item && typeof item === 'object') {
      const key = cleanStr(item.id ?? item.slot_id ?? item.slotId ?? item.raw_id ?? item.rawId)
      if (!key) return null
      const provider = normalizeSlotProvider(item)
      const canonical = provider ? canonicalSlotId(key, provider) : key
      const raw = rawIdFromSlotId(canonical)
      return { key, canonical, raw }
    }
    const key = cleanStr(item)
    if (!key) return null
    const canonical = key.startsWith('gemini-') || key.startsWith('gemini:') ? canonicalSlotId(key, 'gemini') : key
    const raw = rawIdFromSlotId(canonical)
    return { key, canonical, raw }
  }

  function lookupCachedIdentity({ key, canonical, raw }) {
    return (
      bySlotId.get(key) ||
      (canonical !== key ? bySlotId.get(canonical) : null) ||
      byRawId.get(key) ||
      (raw !== key ? byRawId.get(raw) : null) ||
      null
    )
  }

  /**
   * Batch-prefetch slot identities for a list of VM objects or slot IDs in 1 async
   * PG18 query (`ANY($1::text[])`, `0 Atomics.wait`), warming the in-process maps
   * and returning `Map<id, row|null>` so callers avoid per-VM sync `repo.get()` even
   * for unregistered slots. Falls back to sync `repo` when `pgPool` is unavailable.
   * @param {Array<string|object>} items
   * @param {{ force?: boolean, pgPool?: import('pg').Pool|null }} [opts]
   * @returns {Promise<Map<string, object|null>>}
   */
  async function prefetchSlotIdentitiesAsync(items = [], { force = false, pgPool: overridePool = null } = {}) {
    const result = new Map()
    const missing = []
    const seenKeys = new Set()
    const queryIds = new Set()

    for (const item of items || []) {
      const parsed = parseLookupItem(item)
      if (!parsed || seenKeys.has(parsed.key)) continue
      seenKeys.add(parsed.key)
      if (!force) {
        const cached = lookupCachedIdentity(parsed)
        if (cached) {
          result.set(parsed.key, cached)
          continue
        }
      }
      missing.push(parsed)
      queryIds.add(parsed.key)
      if (parsed.canonical) queryIds.add(parsed.canonical)
      if (parsed.raw) queryIds.add(parsed.raw)
    }

    if (!missing.length) return result

    const pool = resolvePgPool(overridePool)
    if (pool) {
      const fetched = await listSlotIdentitiesByIdsPgAsync(pool, [...queryIds])
      const uniqueRows = [...new Set(fetched.values())]
      // Cache inactive rows before active rows so `byRawId` retains the active identity.
      for (const row of uniqueRows) {
        if (!row.active) cacheRow(row)
      }
      for (const row of uniqueRows) {
        if (row.active) cacheRow(row)
      }
      for (const parsed of missing) {
        const row =
          fetched.get(parsed.key) ||
          (parsed.canonical !== parsed.key ? fetched.get(parsed.canonical) : null) ||
          (parsed.raw !== parsed.key ? fetched.get(parsed.raw) : null) ||
          null
        result.set(parsed.key, row)
      }
      return result
    }

    for (const parsed of missing) {
      let row = null
      if (force) {
        row =
          repo.get(parsed.key) ||
          (parsed.canonical !== parsed.key ? repo.get(parsed.canonical) : null) ||
          repo.getByRawId(parsed.key) ||
          (parsed.raw !== parsed.key ? repo.getByRawId(parsed.raw) : null) ||
          null
        if (row) cacheRow(row)
      } else {
        row =
          resolveSlotIdentity(parsed.key) ||
          (parsed.canonical !== parsed.key ? resolveSlotIdentity(parsed.canonical) : null) ||
          null
      }
      result.set(parsed.key, row)
    }
    return result
  }

  function ensureSlot({
    rawId,
    slotId = null,
    provider,
    email = null,
    displayName = null,
    preferredSeq = null,
    carryFromSlotId = null,
    createdAt = null,
  } = {}) {
    const p = normalizeSlotProvider(provider)
    if (!p) throw new Error(`Invalid slot provider: ${provider}`)
    const effectiveRaw = cleanStr(rawId) || rawIdFromSlotId(slotId)
    const effectiveSlotId = cleanStr(slotId) || canonicalSlotId(effectiveRaw, p)
    if (!effectiveSlotId || !effectiveRaw) throw new Error('rawId or slotId is required')

    const nowIso = new Date().toISOString()
    const cleanEmail = cleanStr(email)
    const cleanDisplay = cleanStr(displayName)

    const existing = repo.get(effectiveSlotId)
    if (existing) {
      const needsUpdate =
        !existing.active ||
        (cleanEmail && cleanEmail !== existing.email) ||
        (cleanDisplay && cleanDisplay !== existing.display_name)
      if (!needsUpdate) {
        return cacheRow(existing)
      }
      const updated = repo.upsert({
        ...existing,
        raw_id: effectiveRaw,
        email: cleanEmail ?? existing.email,
        display_name: cleanDisplay ?? existing.display_name,
        active: true,
        updated_at: nowIso,
      })
      return cacheRow(updated)
    }

    let created = null
    withTransaction(db, () => {
      let seq = null
      let code = null
      const carryKey = cleanStr(carryFromSlotId)
      if (carryKey) {
        const prev = repo.get(carryKey) || repo.getByRawId(carryKey)
        if (prev && prev.provider === p) {
          seq = prev.slot_seq
          code = prev.slot_code
          if (prev.slot_id !== effectiveSlotId) {
            repo.markInactive(prev.slot_id, nowIso)
            cacheRow({ ...prev, active: false, updated_at: nowIso })
          }
        }
      }

      const counters = readCounters()
      let counterChanged = false

      if (!seq) {
        const pref = Number(preferredSeq)
        if (Number.isFinite(pref) && pref >= 1) {
          const prefInt = Math.floor(pref)
          const prefCode = formatSlotCode(p, prefInt)
          const conflict = repo.getByCode(prefCode, { activeOnly: true })
          if (!conflict) {
            seq = prefInt
            code = prefCode
            if (seq > counters[p]) {
              counters[p] = seq
              counterChanged = true
            }
          }
        }
      }

      if (!seq) {
        seq = (counters[p] || 0) + 1
        code = formatSlotCode(p, seq)
        counters[p] = seq
        counterChanged = true
      }

      if (counterChanged) {
        writeCounters(counters)
      }

      created = repo.upsert({
        slot_id: effectiveSlotId,
        raw_id: effectiveRaw,
        provider: p,
        slot_seq: seq,
        slot_code: code,
        email: cleanEmail,
        display_name: cleanDisplay,
        active: true,
        created_at: cleanStr(createdAt) || nowIso,
        updated_at: nowIso,
      })
    })
    return cacheRow(created)
  }

  function syncSlotMetadata({ rawId, slotId = null, provider = null, email, displayName, clearEmail = false } = {}) {
    const p = provider ? normalizeSlotProvider(provider) : ''
    const effectiveSlotId = cleanStr(slotId) || (rawId && p ? canonicalSlotId(rawId, p) : cleanStr(rawId)) || null
    const existing = (effectiveSlotId && repo.get(effectiveSlotId)) || (rawId && repo.getByRawId(rawId)) || null
    if (!existing) return null

    const patch = {}
    if (email !== undefined || clearEmail) {
      const cleaned = cleanStr(email)
      if (cleaned !== null) {
        patch.email = cleaned
      } else if (clearEmail) {
        patch.email = null
      }
    }
    if (displayName !== undefined) {
      patch.display_name = cleanStr(displayName)
    }
    if (!Object.keys(patch).length) return cacheRow(existing)

    const updated = repo.updateMetadata(existing.slot_id, {
      ...patch,
      updated_at: new Date().toISOString(),
    })
    return cacheRow(updated)
  }

  function markSlotInactive(slotIdOrRawId, provider = null) {
    const raw = cleanStr(slotIdOrRawId)
    if (!raw) return false
    const p = provider ? normalizeSlotProvider(provider) : ''
    const canonical = p ? canonicalSlotId(raw, p) : raw
    const existing = repo.get(canonical) || repo.get(raw) || repo.getByRawId(raw)
    if (!existing) return false
    const nowIso = new Date().toISOString()
    const ok = repo.markInactive(existing.slot_id, nowIso)
    if (ok) {
      cacheRow({ ...existing, active: false, updated_at: nowIso })
    }
    return ok
  }

  function migrateGeminiSlot({ oldRawId, newRawId, email = undefined, displayName = undefined } = {}) {
    const oldRaw = rawIdFromSlotId(oldRawId)
    const newRaw = rawIdFromSlotId(newRawId)
    if (!oldRaw || !newRaw) throw new Error('oldRawId and newRawId are required')
    const oldSlotId = canonicalSlotId(oldRaw, 'gemini')
    const newSlotId = canonicalSlotId(newRaw, 'gemini')

    const existingOld = ensureSlot({
      rawId: oldRaw,
      provider: 'gemini',
      displayName: displayName !== undefined ? displayName : null,
    })

    if (oldSlotId === newSlotId) {
      const synced =
        syncSlotMetadata({
          slotId: newSlotId,
          provider: 'gemini',
          email,
          displayName,
        }) || existingOld
      return { oldSlot: synced, newSlot: synced }
    }

    const nextEmail = email !== undefined ? cleanStr(email) : existingOld.email
    const nextDisplay = displayName !== undefined ? cleanStr(displayName) : existingOld.display_name
    const newSlot = ensureSlot({
      rawId: newRaw,
      provider: 'gemini',
      email: nextEmail,
      displayName: nextDisplay,
      carryFromSlotId: oldSlotId,
    })
    const oldSlot = getBySlotId(oldSlotId)
    return { oldSlot, newSlot }
  }

  function backfillSlots({ vms = [], geminiEnvs = [] } = {}) {
    const anthropicVms = []
    const openaiVms = []
    for (const vm of vms || []) {
      if (!vm?.id) continue
      const p = normalizeSlotProvider(vm)
      if (p === 'openai') openaiVms.push(vm)
      else if (p === 'anthropic') anthropicVms.push(vm)
    }

    const sortVmList = (list) =>
      list.sort((a, b) => {
        const ia = parseVmIndex(a.id) ?? Number.POSITIVE_INFINITY
        const ib = parseVmIndex(b.id) ?? Number.POSITIVE_INFINITY
        if (ia !== ib) return ia - ib
        const ca = String(a.created_at || '')
        const cb = String(b.created_at || '')
        if (ca !== cb) return ca < cb ? -1 : 1
        return String(a.id).localeCompare(String(b.id))
      })

    sortVmList(anthropicVms)
    sortVmList(openaiVms)

    const sortedGemini = [...(geminiEnvs || [])]
      .filter((env) => env?.id)
      .sort((a, b) => {
        const sa = a.slot != null && Number.isFinite(Number(a.slot)) ? Number(a.slot) : Number.POSITIVE_INFINITY
        const sb = b.slot != null && Number.isFinite(Number(b.slot)) ? Number(b.slot) : Number.POSITIVE_INFINITY
        if (sa !== sb) return sa - sb
        const ca = String(a.created_at || '')
        const cb = String(b.created_at || '')
        if (ca !== cb) return ca < cb ? -1 : 1
        return String(a.id).localeCompare(String(b.id))
      })

    const results = { ensured: 0, anthropic: [], openai: [], gemini: [] }

    const backfillProviderGroup = (items, provider, toEnsureArgs) => {
      const byRawId = new Map()
      const withPersisted = []
      const withoutPersisted = []
      for (const item of items) {
        const preferredSeq = extractPersistedSlotSeq(item, provider)
        if (preferredSeq != null) {
          withPersisted.push({ item, preferredSeq })
        } else {
          withoutPersisted.push(item)
        }
      }
      // Pass 1: reserve slots that already carry persisted `slot_code` / `slot_seq`
      // so deterministic rebuilds from disk/prefs never lose or collide codes.
      for (const { item, preferredSeq } of withPersisted) {
        const row = ensureSlot({ ...toEnsureArgs(item), preferredSeq })
        byRawId.set(item.id, row)
      }
      // Pass 2: assign remaining slots monotonically above all persisted sequences.
      for (const item of withoutPersisted) {
        const row = ensureSlot(toEnsureArgs(item))
        byRawId.set(item.id, row)
      }
      for (const item of items) {
        const row = byRawId.get(item.id)
        if (row) {
          results[provider].push(row)
          results.ensured += 1
        }
      }
    }

    backfillProviderGroup(anthropicVms, 'anthropic', (vm) => ({
      rawId: vm.id,
      provider: 'anthropic',
      email: extractVmEmail(vm),
      displayName: cleanStr(vm.name),
      createdAt: vm.created_at || null,
    }))

    backfillProviderGroup(openaiVms, 'openai', (vm) => ({
      rawId: vm.id,
      provider: 'openai',
      email: extractVmEmail(vm),
      displayName: cleanStr(vm.name),
      createdAt: vm.created_at || null,
    }))

    backfillProviderGroup(sortedGemini, 'gemini', (env) => ({
      rawId: env.id,
      provider: 'gemini',
      email: extractGeminiEmail(env),
      displayName: cleanStr(env.display_name || env.name),
      createdAt: env.created_at || null,
    }))

    return results
  }

  function listActive(provider = null) {
    return repo.list({ provider, activeOnly: true })
  }

  function listAll(provider = null) {
    return repo.list({ provider, activeOnly: false })
  }

  return {
    repo,
    ensureSlot,
    syncSlotMetadata,
    markSlotInactive,
    migrateGeminiSlot,
    backfillSlots,
    getBySlotId,
    getByRawId,
    getByCode,
    resolveSlotIdentity,
    prefetchSlotIdentitiesAsync,
    listActive,
    listAll,
    getCounters: readCounters,
    reload,
  }
}
