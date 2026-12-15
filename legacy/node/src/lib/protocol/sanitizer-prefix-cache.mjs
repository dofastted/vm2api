/**
 * Diff-only multi-turn sanitizer prefix cache + Layer-1 stateless block cache (SSOT).
 *
 * Shared by Gemini WAF (`waf-prompt-sanitizer.mjs` / `prompt-normalizer.mjs`) and
 * Anthropic Front-End Brand Sanitizer (`anthropic-brand-sanitizer.mjs`).
 *
 * Design invariants (aligned with `cache-prefix.mjs` & Rust `gateway-proto`):
 * 1. Volatile `cache_control` immunity: `stripVolatileCacheControl` strips `cache_control`
 *    keys copy-on-write before SHA-256 hashing (`sha256_hex16_strip_cache_control`), and
 *    `reattachCacheControl` syncs the caller's current `cache_control` markers onto cached
 *    `override` segments so moving Anthropic cache breakpoints never causes a miss or leaks
 *    stale breakpoints.
 * 2. Diff-only zero-image hoarding: unchanged segments are stored as lightweight
 *    `{ rawDigest, mode: 'passthrough' }` metadata (`0` payload bytes — base64 images and
 *    large tool outputs are never copied into memory). Mutated segments store `mode: 'override'`
 *    bounded by `SANITIZER_MAX_ENTRY_BYTES` (`512 KiB`), falling back to deterministic rescan
 *    when exceeded.
 * 3. KV-cache lock across hot-reloads: once a session prefix (`system`, `tools`, `turns[0..k-1]`)
 *    is confirmed upstream, matching `rawDigest` entries are reused byte-for-byte even if
 *    `policyDigest` changes mid-session, while newly appended or edited tail turns (`k..N-1`)
 *    use the live policy.
 * 4. Two-stage commit (`prepareSanitizerPrefix` -> `confirmSanitizerPrefix`): failed or
 *    aborted upstream attempts never mutate or pollute confirmed session snapshots or shared blocks.
 */

import { createHash } from 'node:crypto'

export const SANITIZER_DIGEST_ALGO = 'sha256_hex16_strip_cache_control'
export const SANITIZER_SESSION_IDLE_MS = 60 * 60_000
export const SANITIZER_MAX_SESSIONS = 10_000
export const SANITIZER_MAX_STORE_BYTES = 32 * 1024 * 1024
export const SANITIZER_MAX_SHARED_BYTES = 16 * 1024 * 1024
export const SANITIZER_MAX_SHARED_ENTRIES = 4_096
export const SANITIZER_MAX_ENTRY_BYTES = 512 * 1024

const PASSTHROUGH_META_BYTES = 96
const OVERRIDE_META_BYTES = 160
const SESSION_BASE_BYTES = 128

const sessions = new Map()
const sharedBlocks = new Map()

let totalSessionBytes = 0
let totalSharedBytes = 0

const stats = {
  system_hits: 0,
  system_shared_hits: 0,
  system_misses: 0,
  tools_hits: 0,
  tools_shared_hits: 0,
  tools_misses: 0,
  turns_reused: 0,
  turns_scanned: 0,
  commits: 0,
  evictions_lru: 0,
  evictions_expired: 0,
  oversized_skips: 0,
}

function isPlainObj(value) {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value)
}

/**
 * Deep-strip `cache_control` keys copy-on-write without mutating `value`.
 * Returns the exact input reference when no `cache_control` key is present anywhere in the subtree.
 */
export function stripVolatileCacheControl(value) {
  if (value == null || typeof value !== 'object') return value
  if (Array.isArray(value)) {
    let changed = false
    const next = new Array(value.length)
    for (let i = 0; i < value.length; i += 1) {
      const item = value[i]
      const stripped = stripVolatileCacheControl(item)
      if (stripped !== item) changed = true
      next[i] = stripped
    }
    return changed ? next : value
  }
  if (!isPlainObj(value)) return value

  let changed = false
  const out = {}
  for (const [key, nested] of Object.entries(value)) {
    if (key === 'cache_control') {
      changed = true
      continue
    }
    const stripped = stripVolatileCacheControl(nested)
    if (stripped !== nested) changed = true
    out[key] = stripped
  }
  return changed ? out : value
}

/**
 * Synchronize `cache_control` markers from `rawCallerValue` onto `sanitizedValue` (copy-on-write).
 * - Removes any stale `cache_control` that existed when `sanitizedValue` was cached if `rawCallerValue`
 *   no longer carries it at that node.
 * - Attaches `rawCallerValue`'s current `cache_control` at matching structural positions.
 */
export function reattachCacheControl(sanitizedValue, rawCallerValue) {
  if (sanitizedValue == null || typeof sanitizedValue !== 'object') return sanitizedValue
  if (rawCallerValue == null || typeof rawCallerValue !== 'object') {
    return stripVolatileCacheControl(sanitizedValue)
  }

  if (Array.isArray(sanitizedValue)) {
    if (!Array.isArray(rawCallerValue) || sanitizedValue.length !== rawCallerValue.length) {
      return stripVolatileCacheControl(sanitizedValue)
    }
    let changed = false
    const next = new Array(sanitizedValue.length)
    for (let i = 0; i < sanitizedValue.length; i += 1) {
      const aligned = reattachCacheControl(sanitizedValue[i], rawCallerValue[i])
      if (aligned !== sanitizedValue[i]) changed = true
      next[i] = aligned
    }
    return changed ? next : sanitizedValue
  }

  if (!isPlainObj(sanitizedValue)) return sanitizedValue
  if (!isPlainObj(rawCallerValue)) return stripVolatileCacheControl(sanitizedValue)

  const callerHasCc = Object.hasOwn(rawCallerValue, 'cache_control') && rawCallerValue.cache_control !== undefined
  const sanitizedHasCc = Object.hasOwn(sanitizedValue, 'cache_control') && sanitizedValue.cache_control !== undefined

  let changed =
    callerHasCc !== sanitizedHasCc || (callerHasCc && sanitizedValue.cache_control !== rawCallerValue.cache_control)
  const out = {}
  for (const [key, val] of Object.entries(sanitizedValue)) {
    if (key === 'cache_control') continue
    const rawChild = Object.hasOwn(rawCallerValue, key) ? rawCallerValue[key] : undefined
    const alignedChild = val != null && typeof val === 'object' ? reattachCacheControl(val, rawChild) : val
    if (alignedChild !== val) changed = true
    out[key] = alignedChild
  }
  if (callerHasCc) {
    out.cache_control = rawCallerValue.cache_control
  }
  return changed ? out : sanitizedValue
}

function canonicalizeForDigest(value) {
  if (value == null || typeof value !== 'object') return value
  if (Array.isArray(value)) return value.map(canonicalizeForDigest)
  if (!isPlainObj(value)) return value
  const sortedKeys = Object.keys(value).sort()
  const out = {}
  for (let i = 0; i < sortedKeys.length; i += 1) {
    const k = sortedKeys[i]
    const v = value[k]
    if (v === undefined) continue
    out[k] = canonicalizeForDigest(v)
  }
  return out
}

/**
 * Compute deterministic 16-hex SHA-256 digest of `value` after stripping volatile `cache_control` keys.
 * Matches `cache-prefix.mjs` `digest(withoutCacheControl(value))` and Rust `sha256_hex_lower(..)[..16]`.
 */
export function computeSegmentDigest(value) {
  const clean = stripVolatileCacheControl(value)
  return createHash('sha256')
    .update(JSON.stringify(clean ?? null))
    .digest('hex')
    .slice(0, 16)
}

/**
 * Compute deterministic 16-hex SHA-256 digest of a sanitizer policy/configuration object
 * with canonical key ordering.
 */
export function computePolicyDigest(policyObj) {
  const canonical = canonicalizeForDigest(policyObj)
  return createHash('sha256')
    .update(JSON.stringify(canonical ?? null))
    .digest('hex')
    .slice(0, 16)
}

function normalizeStateObj(state) {
  if (!isPlainObj(state)) return null
  const out = {}
  const keys = Object.keys(state).sort()
  for (let i = 0; i < keys.length; i += 1) {
    const k = keys[i]
    if (state[k] !== undefined) out[k] = state[k]
  }
  return keys.length > 0 ? out : null
}

function statesMatch(expectedIn, actualState) {
  const a = normalizeStateObj(expectedIn)
  const b = normalizeStateObj(actualState)
  if (a === null && b === null) return true
  if (a === null || b === null) return false
  const aKeys = Object.keys(a)
  const bKeys = Object.keys(b)
  if (aKeys.length !== bKeys.length) return false
  for (let i = 0; i < aKeys.length; i += 1) {
    const k = aKeys[i]
    if (a[k] !== b[k]) return false
  }
  return true
}

function normalizeStringList(items) {
  if (!items) return []
  const arr = Array.isArray(items) ? items : [...items]
  return arr.filter((x) => typeof x === 'string' && x.length > 0)
}

function normalizeCustomMatches(items) {
  if (!Array.isArray(items) || items.length === 0) return []
  return items
    .filter((m) => isPlainObj(m) && typeof m.id === 'string' && Number(m.match_count) > 0)
    .map((m) => ({
      id: m.id,
      label: typeof m.label === 'string' ? m.label : '',
      scope: typeof m.scope === 'string' ? m.scope : 'all',
      match_count: Number(m.match_count),
      locations: normalizeStringList(m.locations),
    }))
}

/**
 * Build a diff-only cache record for a single sanitized segment (`system`, `tools`, or `turns[i]`).
 * - When `changed === false` (or stripped sanitized value equals stripped raw value), returns a
 *   zero-payload `passthrough` record (`bytes = PASSTHROUGH_META_BYTES`).
 * - When mutated, stores `stripVolatileCacheControl(sanitizedValue)` as an `override` record unless
 *   its serialized UTF-8 byte length exceeds `maxEntryBytes` (returns `null` and increments `oversized_skips`).
 */
export function buildSegmentRecord({
  rawDigest,
  rawValue,
  sanitizedValue,
  changed,
  stateIn = null,
  stateAfter = null,
  rulesApplied = [],
  scopesTouched = [],
  customMatches = [],
  cleanedCount = 0,
  maxEntryBytes = SANITIZER_MAX_ENTRY_BYTES,
}) {
  if (typeof rawDigest !== 'string' || !rawDigest) return null
  const cleanSanitized = stripVolatileCacheControl(sanitizedValue)
  const cleanRaw = rawValue !== undefined ? stripVolatileCacheControl(rawValue) : undefined
  const isChanged =
    typeof changed === 'boolean'
      ? changed
      : cleanRaw !== undefined
        ? JSON.stringify(cleanSanitized ?? null) !== JSON.stringify(cleanRaw ?? null)
        : true

  const normStateIn = normalizeStateObj(stateIn)
  const normStateAfter = normalizeStateObj(stateAfter)
  const normRules = normalizeStringList(rulesApplied)
  const normScopes = normalizeStringList(scopesTouched)
  const normCustom = normalizeCustomMatches(customMatches)
  const normCleaned = Number.isFinite(Number(cleanedCount)) ? Math.max(0, Math.floor(Number(cleanedCount))) : 0

  if (!isChanged) {
    return {
      rawDigest,
      mode: 'passthrough',
      stateIn: normStateIn,
      stateAfter: normStateAfter,
      rulesApplied: normRules,
      scopesTouched: normScopes,
      customMatches: normCustom,
      cleanedCount: normCleaned,
      bytes: PASSTHROUGH_META_BYTES,
    }
  }

  const serialized = JSON.stringify(cleanSanitized ?? null)
  const payloadBytes = Buffer.byteLength(serialized, 'utf8')
  if (payloadBytes > maxEntryBytes) {
    stats.oversized_skips += 1
    return null
  }

  return {
    rawDigest,
    mode: 'override',
    sanitized: JSON.parse(serialized),
    stateIn: normStateIn,
    stateAfter: normStateAfter,
    rulesApplied: normRules,
    scopesTouched: normScopes,
    customMatches: normCustom,
    cleanedCount: normCleaned,
    bytes: OVERRIDE_META_BYTES + payloadBytes,
  }
}

/**
 * Materialize a cached segment record against the caller's current raw segment:
 * - `passthrough`: returns `rawCallerValue` directly (zero copy; preserves caller references & `cache_control`).
 * - `override`: returns cached `sanitized` with `rawCallerValue`'s current `cache_control` markers synced.
 */
export function materializeCachedSegment(record, rawCallerValue) {
  if (!record || record.mode === 'passthrough') return rawCallerValue
  return reattachCacheControl(record.sanitized, rawCallerValue)
}

/**
 * Replay a cached segment's recorded telemetry (`rulesApplied`, `scopesTouched`, `customMatches`)
 * into the active sanitizer pass accumulators.
 */
export function replayCachedSegmentTelemetry(
  record,
  { rulesApplied = null, scopesTouched = null, customMatchTracker = null } = {},
) {
  if (!record) return 0
  if (rulesApplied && Array.isArray(record.rulesApplied)) {
    for (let i = 0; i < record.rulesApplied.length; i += 1) {
      rulesApplied.add(record.rulesApplied[i])
    }
  }
  if (scopesTouched && Array.isArray(record.scopesTouched)) {
    for (let i = 0; i < record.scopesTouched.length; i += 1) {
      scopesTouched.add(record.scopesTouched[i])
    }
  }
  if (customMatchTracker instanceof Map && Array.isArray(record.customMatches)) {
    for (let i = 0; i < record.customMatches.length; i += 1) {
      const m = record.customMatches[i]
      const locs = Array.isArray(m.locations) ? m.locations : []
      const prev = customMatchTracker.get(m.id)
      if (prev) {
        prev.match_count += m.match_count
        if (!(prev.locations instanceof Set)) prev.locations = new Set(normalizeStringList(prev.locations))
        for (let j = 0; j < locs.length; j += 1) prev.locations.add(locs[j])
      } else {
        customMatchTracker.set(m.id, {
          id: m.id,
          label: m.label,
          scope: m.scope,
          match_count: m.match_count,
          locations: new Set(locs),
        })
      }
    }
  }
  return record.cleanedCount || 0
}

function resolveEffectiveLimits(limits) {
  return {
    idleMs:
      Number.isFinite(Number(limits?.idleMs)) && Number(limits.idleMs) > 0
        ? Number(limits.idleMs)
        : SANITIZER_SESSION_IDLE_MS,
    maxSessions:
      Number.isFinite(Number(limits?.maxSessions)) && Number(limits.maxSessions) > 0
        ? Math.floor(Number(limits.maxSessions))
        : SANITIZER_MAX_SESSIONS,
    maxStoreBytes:
      Number.isFinite(Number(limits?.maxStoreBytes)) && Number(limits.maxStoreBytes) > 0
        ? Math.floor(Number(limits.maxStoreBytes))
        : SANITIZER_MAX_STORE_BYTES,
    maxSharedBytes:
      Number.isFinite(Number(limits?.maxSharedBytes)) && Number(limits.maxSharedBytes) >= 0
        ? Math.floor(Number(limits.maxSharedBytes))
        : SANITIZER_MAX_SHARED_BYTES,
    maxSharedEntries:
      Number.isFinite(Number(limits?.maxSharedEntries)) && Number(limits.maxSharedEntries) >= 0
        ? Math.floor(Number(limits.maxSharedEntries))
        : SANITIZER_MAX_SHARED_ENTRIES,
    maxEntryBytes:
      Number.isFinite(Number(limits?.maxEntryBytes)) && Number(limits.maxEntryBytes) > 0
        ? Math.floor(Number(limits.maxEntryBytes))
        : SANITIZER_MAX_ENTRY_BYTES,
  }
}

function sweepExpiredSessions(now, idleMs) {
  for (const [key, entry] of sessions) {
    if (now - entry.at < idleMs) break
    sessions.delete(key)
    totalSessionBytes = Math.max(0, totalSessionBytes - entry.bytes)
    stats.evictions_expired += 1
  }
}

function sweepExpiredSharedBlocks(now, idleMs) {
  for (const [key, entry] of sharedBlocks) {
    if (now - entry.at < idleMs) break
    sharedBlocks.delete(key)
    totalSharedBytes = Math.max(0, totalSharedBytes - entry.bytes)
  }
}

function makeSessionStorageKey(namespace, sessionKey) {
  const ns = String(namespace || '').trim()
  const sk = String(sessionKey || '').trim()
  if (!ns || !sk) return ''
  return `${ns}\0${sk}`
}

function makeSharedBlockKey(namespace, kind, policyDigest, rawDigest, stateIn) {
  const stateSig = stateIn ? JSON.stringify(normalizeStateObj(stateIn)) : ''
  return `${namespace}\0${kind}\0${policyDigest || ''}\0${rawDigest}\0${stateSig}`
}

function lookupSharedBlock(namespace, kind, policyDigest, rawDigest, stateIn, now, idleMs) {
  if (!policyDigest || !rawDigest) return null
  const key = makeSharedBlockKey(namespace, kind, policyDigest, rawDigest, stateIn)
  const hit = sharedBlocks.get(key)
  if (!hit) return null
  if (now - hit.at >= idleMs) {
    sharedBlocks.delete(key)
    totalSharedBytes = Math.max(0, totalSharedBytes - hit.bytes)
    return null
  }
  // Touch LRU without mutating session semantics
  sharedBlocks.delete(key)
  sharedBlocks.set(key, hit)
  return hit.record
}

function computeMatchedTurns(snapshotTurns, turnDigests, stateAfterSystem) {
  if (
    !Array.isArray(snapshotTurns) ||
    snapshotTurns.length === 0 ||
    !Array.isArray(turnDigests) ||
    turnDigests.length === 0
  ) {
    return { matchedTurnCount: 0, matchedTurns: [], stateBeforeTail: normalizeStateObj(stateAfterSystem) }
  }
  const limit = Math.min(snapshotTurns.length, turnDigests.length)
  const matchedTurns = []
  let runningState = normalizeStateObj(stateAfterSystem)
  for (let i = 0; i < limit; i += 1) {
    const cached = snapshotTurns[i]
    if (!cached || cached.rawDigest !== turnDigests[i]) break
    if (!statesMatch(cached.stateIn, runningState)) break
    matchedTurns.push(cached)
    runningState = cached.stateAfter
  }
  return {
    matchedTurnCount: matchedTurns.length,
    matchedTurns,
    stateBeforeTail: runningState,
  }
}

/**
 * Inspect confirmed session prefix + Layer-1 shared block cache without mutating confirmed state.
 * Returns hits, matched prefix turns, carried state before the tail, and a `commitBuilder` whose
 * `build()` produces an unconfirmed `commitHandle` for `confirmSanitizerPrefix(...)`.
 */
export function prepareSanitizerPrefix(
  namespace,
  sessionKey,
  {
    systemDigest = null,
    toolsDigest = null,
    turnDigests = [],
    policyDigest = '',
    initialState = null,
    now = Date.now(),
    limits = null,
  } = {},
) {
  const effLimits = resolveEffectiveLimits(limits)
  const storageKey = makeSessionStorageKey(namespace, sessionKey)
  if (!storageKey) return null

  let snapshot = sessions.get(storageKey) || null
  if (snapshot && now - snapshot.at >= effLimits.idleMs) {
    sessions.delete(storageKey)
    totalSessionBytes = Math.max(0, totalSessionBytes - snapshot.bytes)
    stats.evictions_expired += 1
    snapshot = null
  } else if (snapshot) {
    // Refresh LRU order on read
    sessions.delete(storageKey)
    sessions.set(storageKey, snapshot)
  }

  const normInitial = normalizeStateObj(initialState)
  let systemHit = null
  let systemHitSource = null
  if (typeof systemDigest === 'string' && systemDigest) {
    if (
      snapshot?.system &&
      snapshot.system.rawDigest === systemDigest &&
      statesMatch(snapshot.system.stateIn, normInitial)
    ) {
      systemHit = snapshot.system
      systemHitSource = 'session'
      stats.system_hits += 1
    } else {
      const sharedSys = lookupSharedBlock(
        namespace,
        'system',
        policyDigest,
        systemDigest,
        normInitial,
        now,
        effLimits.idleMs,
      )
      if (sharedSys) {
        systemHit = sharedSys
        systemHitSource = 'shared'
        stats.system_hits += 1
        stats.system_shared_hits += 1
      } else {
        stats.system_misses += 1
      }
    }
  }

  let toolsHit = null
  let toolsHitSource = null
  if (typeof toolsDigest === 'string' && toolsDigest) {
    if (snapshot?.tools && snapshot.tools.rawDigest === toolsDigest) {
      toolsHit = snapshot.tools
      toolsHitSource = 'session'
      stats.tools_hits += 1
    } else {
      const sharedTools = lookupSharedBlock(namespace, 'tools', policyDigest, toolsDigest, null, now, effLimits.idleMs)
      if (sharedTools) {
        toolsHit = sharedTools
        toolsHitSource = 'shared'
        stats.tools_hits += 1
        stats.tools_shared_hits += 1
      } else {
        stats.tools_misses += 1
      }
    }
  }

  const stateAfterKnownSystem = systemDigest == null ? normInitial : systemHit ? systemHit.stateAfter : undefined

  const initialTurnMatch =
    stateAfterKnownSystem !== undefined && snapshot?.turns
      ? computeMatchedTurns(snapshot.turns, turnDigests, stateAfterKnownSystem)
      : { matchedTurnCount: 0, matchedTurns: [], stateBeforeTail: normInitial }

  let accountedTurnStats = false
  const recordTurnMetrics = (reusedCount, scannedCount) => {
    if (accountedTurnStats) return
    accountedTurnStats = true
    stats.turns_reused += Math.max(0, reusedCount | 0)
    stats.turns_scanned += Math.max(0, scannedCount | 0)
  }

  let stagedSystem = systemHit
  let stagedSystemShareable = false
  let stagedTools = toolsHit
  let stagedToolsShareable = false
  const stagedTurns = []
  let turnsChainBroken = false

  const commitBuilder = {
    maxEntryBytes: effLimits.maxEntryBytes,
    setSystem(record, { shareable = true } = {}) {
      stagedSystem = record || null
      stagedSystemShareable = Boolean(record && shareable && systemHitSource === null && policyDigest)
    },
    setTools(record, { shareable = true } = {}) {
      stagedTools = record || null
      stagedToolsShareable = Boolean(record && shareable && toolsHitSource === null && policyDigest)
    },
    addTurn(record) {
      if (turnsChainBroken) return false
      if (!record) {
        turnsChainBroken = true
        return false
      }
      stagedTurns.push(record)
      return true
    },
    stopTurns() {
      turnsChainBroken = true
    },
    recordTurnMetrics,
    build() {
      let bytes = SESSION_BASE_BYTES
      if (stagedSystem) bytes += stagedSystem.bytes || PASSTHROUGH_META_BYTES
      if (stagedTools) bytes += stagedTools.bytes || PASSTHROUGH_META_BYTES
      for (let i = 0; i < stagedTurns.length; i += 1) {
        bytes += stagedTurns[i].bytes || PASSTHROUGH_META_BYTES
      }
      return {
        _brand: 'SanitizerPrefixCommit',
        namespace: String(namespace),
        sessionKey: String(sessionKey),
        storageKey,
        policyDigest: String(policyDigest || ''),
        system: stagedSystem,
        systemShareable: stagedSystemShareable,
        tools: stagedTools,
        toolsShareable: stagedToolsShareable,
        turns: stagedTurns.slice(),
        bytes,
        limits: effLimits,
      }
    },
  }

  return {
    hasSessionSnapshot: Boolean(snapshot),
    systemHit,
    systemHitSource,
    toolsHit,
    toolsHitSource,
    matchedTurnCount: initialTurnMatch.matchedTurnCount,
    matchedTurns: initialTurnMatch.matchedTurns,
    stateBeforeTail: initialTurnMatch.stateBeforeTail,
    resolveTurnPrefix(stateAfterSystem, customTurnDigests = turnDigests) {
      if (!snapshot?.turns) {
        return { matchedTurnCount: 0, matchedTurns: [], stateBeforeTail: normalizeStateObj(stateAfterSystem) }
      }
      return computeMatchedTurns(snapshot.turns, customTurnDigests, stateAfterSystem)
    },
    commitBuilder,
  }
}

function insertSharedBlock(namespace, kind, policyDigest, record, now, effLimits) {
  if (
    !record ||
    !policyDigest ||
    !record.rawDigest ||
    effLimits.maxSharedBytes <= 0 ||
    effLimits.maxSharedEntries <= 0
  ) {
    return
  }
  const entryBytes = record.bytes || PASSTHROUGH_META_BYTES
  if (entryBytes > effLimits.maxSharedBytes || entryBytes > effLimits.maxEntryBytes) return
  const key = makeSharedBlockKey(
    namespace,
    kind,
    policyDigest,
    record.rawDigest,
    kind === 'system' ? record.stateIn : null,
  )
  const existing = sharedBlocks.get(key)
  if (existing) {
    sharedBlocks.delete(key)
    totalSharedBytes = Math.max(0, totalSharedBytes - existing.bytes)
  }
  while (
    sharedBlocks.size > 0 &&
    (sharedBlocks.size >= effLimits.maxSharedEntries || totalSharedBytes + entryBytes > effLimits.maxSharedBytes)
  ) {
    const oldestKey = sharedBlocks.keys().next().value
    const oldest = sharedBlocks.get(oldestKey)
    sharedBlocks.delete(oldestKey)
    if (oldest) totalSharedBytes = Math.max(0, totalSharedBytes - oldest.bytes)
  }
  sharedBlocks.set(key, { record, at: now, bytes: entryBytes })
  totalSharedBytes += entryBytes
}

/**
 * Persist a prepared `commitHandle` into the session prefix map and Layer-1 shared block cache.
 * Must ONLY be called after the upstream attempt succeeds (two-stage commit).
 */
export function confirmSanitizerPrefix(commitHandle, now = Date.now(), limits = null) {
  if (!isPlainObj(commitHandle) || commitHandle._brand !== 'SanitizerPrefixCommit' || !commitHandle.storageKey) {
    return false
  }
  if (commitHandle._confirmed === true) return true
  const effLimits = resolveEffectiveLimits(limits || commitHandle.limits)
  sweepExpiredSessions(now, effLimits.idleMs)
  sweepExpiredSharedBlocks(now, effLimits.idleMs)

  if (commitHandle.systemShareable && commitHandle.system) {
    insertSharedBlock(commitHandle.namespace, 'system', commitHandle.policyDigest, commitHandle.system, now, effLimits)
  }
  if (commitHandle.toolsShareable && commitHandle.tools) {
    insertSharedBlock(commitHandle.namespace, 'tools', commitHandle.policyDigest, commitHandle.tools, now, effLimits)
  }

  const prev = sessions.get(commitHandle.storageKey)
  if (prev) {
    sessions.delete(commitHandle.storageKey)
    totalSessionBytes = Math.max(0, totalSessionBytes - prev.bytes)
  }

  if (commitHandle.bytes > effLimits.maxStoreBytes) {
    stats.oversized_skips += 1
    return false
  }

  while (
    sessions.size > 0 &&
    (sessions.size >= effLimits.maxSessions || totalSessionBytes + commitHandle.bytes > effLimits.maxStoreBytes)
  ) {
    const oldestKey = sessions.keys().next().value
    const oldest = sessions.get(oldestKey)
    sessions.delete(oldestKey)
    if (oldest) totalSessionBytes = Math.max(0, totalSessionBytes - oldest.bytes)
    stats.evictions_lru += 1
  }

  sessions.set(commitHandle.storageKey, {
    namespace: commitHandle.namespace,
    sessionKey: commitHandle.sessionKey,
    policyDigest: commitHandle.policyDigest,
    system: commitHandle.system,
    tools: commitHandle.tools,
    turns: commitHandle.turns,
    bytes: commitHandle.bytes,
    at: now,
  })
  totalSessionBytes += commitHandle.bytes
  commitHandle._confirmed = true
  stats.commits += 1
  return true
}

/**
 * Read-only inspection of a confirmed session snapshot (without refreshing LRU order).
 */
export function peekSanitizerPrefix(
  namespace,
  sessionKey,
  now = Date.now(),
  { idleMs = SANITIZER_SESSION_IDLE_MS } = {},
) {
  const storageKey = makeSessionStorageKey(namespace, sessionKey)
  if (!storageKey) return null
  const entry = sessions.get(storageKey)
  if (!entry) return null
  if (now - entry.at >= idleMs) return null
  return {
    namespace: entry.namespace,
    sessionKey: entry.sessionKey,
    policyDigest: entry.policyDigest,
    system: entry.system,
    tools: entry.tools,
    turns: entry.turns,
    bytes: entry.bytes,
    at: entry.at,
  }
}

export function clearSanitizerPrefixCache() {
  sessions.clear()
  sharedBlocks.clear()
  totalSessionBytes = 0
  totalSharedBytes = 0
  stats.system_hits = 0
  stats.system_shared_hits = 0
  stats.system_misses = 0
  stats.tools_hits = 0
  stats.tools_shared_hits = 0
  stats.tools_misses = 0
  stats.turns_reused = 0
  stats.turns_scanned = 0
  stats.commits = 0
  stats.evictions_lru = 0
  stats.evictions_expired = 0
  stats.oversized_skips = 0
}

export function getSanitizerPrefixCacheStats() {
  return {
    sessions: sessions.size,
    session_bytes: totalSessionBytes,
    shared_blocks: sharedBlocks.size,
    shared_bytes: totalSharedBytes,
    ...stats,
  }
}
