import { createHash } from 'node:crypto'
import { isDeepStrictEqual } from 'node:util'

const MB = 1024 * 1024
const blocks = (message) => (Array.isArray(message?.content) ? message.content : [])
const isCall = (b) => b?.type === 'tool_use'
const isResult = (b) => b?.type === 'tool_result'
const unique = (ids) => ids.every((id) => typeof id === 'string' && id.length) && new Set(ids).size === ids.length

// Hash public messages in order without retaining transcript text. Object key
// order is immaterial; plain text and its single-block representation agree.
function appendMessage(hash, message) {
  // Breakpoints move between turns. Ignore only the protocol block's own
  // marker in this hash view; tool input and result data are semantic.
  if (blocks(message).some((b) => b?.type && Object.hasOwn(b, 'cache_control'))) {
    message = {
      ...message,
      content: message.content.map((b) => {
        if (!b?.type || !Object.hasOwn(b, 'cache_control')) return b
        const { cache_control, ...semantic } = b
        return semantic
      }),
    }
  }
  const content = message?.content
  if (
    Array.isArray(content) &&
    content.length === 1 &&
    content[0]?.type === 'text' &&
    Object.keys(content[0]).length === 2 &&
    typeof content[0].text === 'string'
  ) {
    message = { ...message, content: content[0].text }
  }
  const json = JSON.stringify(message, (_, value) =>
    value && typeof value === 'object' && !Array.isArray(value)
      ? Object.fromEntries(
          Object.keys(value)
            .sort()
            .map((key) => [key, value[key]]),
        )
      : value,
  )
  hash.update(json).update('\n')
}

function frequencies(messages) {
  const uses = new Map(),
    results = new Map()
  for (const msg of messages)
    for (const b of blocks(msg)) {
      const table = isCall(b) ? uses : isResult(b) ? results : null
      if (table) {
        const id = isCall(b) ? b.id : b.tool_use_id
        table.set(id, (table.get(id) || 0) + 1)
      }
    }
  return { uses, results }
}

// Multiple replies to the very same history are possible (branches/retries).
// An unchanged vector of issued IDs wins; never guess among matching branches.
function resolveBatch(variants, echo, next, { uses, results }) {
  const ids = echo.map((b) => b.id)
  if (!unique(ids) || ids.some((id) => uses.get(id) !== 1)) return null
  if (next?.role !== 'user') return null
  const refs = blocks(next)
    .filter(isResult)
    .map((b) => b.tool_use_id)
  if (refs.length !== ids.length || !unique(refs) || ids.some((id) => !refs.includes(id) || results.get(id) !== 1))
    return null
  const candidates = variants.map((json) => JSON.parse(json))
  const exact = candidates.filter((batch) => batch.length === ids.length && batch.every((b, i) => b.id === ids[i]))
  if (exact.length) return exact.length === 1 ? exact[0] : null
  const issuedIds = new Set(candidates.flat().map((b) => b.id))
  const matches = candidates.filter(
    (batch) =>
      batch.length === ids.length &&
      batch.every(
        (b, i) =>
          b.name === echo[i].name &&
          isDeepStrictEqual(b.input, echo[i].input) &&
          (b.id === ids[i] || (!issuedIds.has(ids[i]) && !uses.has(b.id) && !results.has(b.id))),
      ),
  )
  return matches.length === 1 ? matches[0] : null
}

// Replay records live per public session (scope) and are never evicted one by one.
// A message that was restored once must keep being restored while the upstream prompt cache can still
// hold it: losing its record flips that message back to the client's echo (e.g. without `caller`),
// which breaks the cached prefix there and rewrites everything after it. A single global
// insertion-order list shared by every session (restores did not refresh it) evicted the oldest turns
// of long, still active sessions one after another on a busy gateway, each break one turn further on.
// Rules: a scope is dropped whole only after it has been idle longer than the longest cache TTL (1 h);
// when a cap is reached, new records/scopes are refused instead of evicting live ones (a call that was
// never restored is sent the same way every time, so refusing never breaks a prefix).
const DEFAULT_IDLE_MS = 70 * 60_000
const DEFAULT_MAX_BYTES = 256 * MB
const DEFAULT_MAX_SCOPES = 4096
const DEFAULT_MAX_SCOPE_BYTES = 32 * MB
const DEFAULT_MAX_SCOPE_RECORDS = 8192
const REFUSAL_LOG_INTERVAL_MS = 10 * 60_000
const MAX_EPOCH_ENTRIES = 16_384

const activeReplayBooks = new Set()
const vmSlotEpochs = new Map()
const clientSessionEpochs = new Map()
let globalSlotEpoch = 0

function bumpBoundedEpochMap(map, rawKey) {
  const key = String(rawKey ?? '').trim()
  if (!key) return 0
  const next = (map.get(key) || 0) + 1
  map.delete(key)
  map.set(key, next)
  while (map.size > MAX_EPOCH_ENTRIES) {
    const oldest = map.keys().next().value
    if (oldest === undefined) break
    map.delete(oldest)
  }
  return next
}

function setBoundedEpochMap(map, rawKey, value) {
  const key = String(rawKey ?? '').trim()
  if (!key) return 0
  const next = Math.max(map.get(key) || 0, value)
  map.delete(key)
  map.set(key, next)
  while (map.size > MAX_EPOCH_ENTRIES) {
    const oldest = map.keys().next().value
    if (oldest === undefined) break
    map.delete(oldest)
  }
  return next
}

export function getSlotSessionEpoch({ vmId = '', sessionId = '', persistedVmEpoch = 0 } = {}) {
  const persisted = Number.isInteger(persistedVmEpoch) && persistedVmEpoch > 0 ? persistedVmEpoch : 0
  const vmPart = vmId ? vmSlotEpochs.get(String(vmId).trim()) || 0 : 0
  const sessPart = sessionId ? clientSessionEpochs.get(String(sessionId).trim()) || 0 : 0
  return globalSlotEpoch + Math.max(persisted, vmPart) + sessPart
}

/**
 * Invalidate cached `issuedTools` replay scopes and advance deterministic
 * `slotEpoch` counters when a slot swaps accounts, recreates, or drops sticky bindings.
 * When `vmEpoch` is provided (persisted on `vm.json`), syncs the in-memory VM epoch
 * idempotently so restarts never roll back account-switch isolation epochs.
 */
export function resetSlotSessionState({
  vmId = null,
  accountId = null,
  sessionId = null,
  vmEpoch = null,
  all = false,
} = {}) {
  if (all) {
    globalSlotEpoch += 1
  } else {
    if (vmId) {
      if (Number.isInteger(vmEpoch) && vmEpoch > 0) {
        setBoundedEpochMap(vmSlotEpochs, vmId, vmEpoch)
      } else {
        bumpBoundedEpochMap(vmSlotEpochs, vmId)
      }
    }
    if (sessionId) bumpBoundedEpochMap(clientSessionEpochs, sessionId)
  }

  let clearedScopes = 0
  for (const ref of activeReplayBooks) {
    const book = ref.deref?.()
    if (!book) {
      activeReplayBooks.delete(ref)
      continue
    }
    clearedScopes += book.clearScopes((scopeKey) => {
      if (all) return true
      let parsed = null
      try {
        parsed = JSON.parse(scopeKey)
      } catch {
        parsed = null
      }
      if (Array.isArray(parsed)) {
        // Scope format: [tenantPrincipal, publicSession, model, slotTarget?, slotEpoch?]
        const scopeSession = String(parsed[1] ?? '')
        const scopeTarget = String(parsed[3] ?? '')
        if (sessionId && scopeSession === String(sessionId).trim()) return true
        if (accountId && scopeTarget === String(accountId).trim()) return true
        if (vmId && scopeTarget === String(vmId).trim()) return true
        return false
      }
      if (sessionId && scopeKey.includes(String(sessionId).trim())) return true
      if (accountId && scopeKey.includes(String(accountId).trim())) return true
      if (vmId && scopeKey.includes(String(vmId).trim())) return true
      return false
    })
  }
  return {
    clearedScopes,
    epoch: getSlotSessionEpoch({
      vmId: vmId || '',
      sessionId: sessionId || '',
      persistedVmEpoch: Number.isInteger(vmEpoch) && vmEpoch > 0 ? vmEpoch : 0,
    }),
  }
}

function envNumber(name, fallback, scale = 1) {
  const n = Number(process.env[name])
  return Number.isFinite(n) && n > 0 ? n * scale : fallback
}

export function createIssuedToolReplay({
  now = Date.now,
  idleMs = envNumber('KIN_ISSUED_TOOL_REPLAY_IDLE_MIN', DEFAULT_IDLE_MS, 60_000),
  maxBytes = envNumber('KIN_ISSUED_TOOL_REPLAY_MAX_MB', DEFAULT_MAX_BYTES, MB),
  maxScopes = DEFAULT_MAX_SCOPES,
  maxScopeBytes = DEFAULT_MAX_SCOPE_BYTES,
  maxScopeRecords = DEFAULT_MAX_SCOPE_RECORDS,
  log = (line) => console.warn(line),
} = {}) {
  // scope -> { records: Map<prefixKey, { variants, bytes }>, bytes, last }; Map order = least recently used first.
  const scopes = new Map()
  let retained = 0
  const counters = { refused_scope_limit: 0, refused_scope_full: 0, refused_total_full: 0, idle_scopes_dropped: 0 }
  let lastRefusalLog = 0

  function touch(scope, entry, at) {
    entry.last = at
    scopes.delete(scope)
    scopes.set(scope, entry)
  }
  function dropIdle(at) {
    for (const [scope, entry] of scopes) {
      if (at - entry.last <= idleMs) break
      retained -= entry.bytes
      scopes.delete(scope)
      counters.idle_scopes_dropped += 1
    }
  }
  function refuse(reason, at) {
    counters[reason] += 1
    if (at - lastRefusalLog < REFUSAL_LOG_INTERVAL_MS) return
    lastRefusalLog = at
    try {
      log(JSON.stringify({ event: 'issued_tool_replay_refused', reason, ...stats() }))
    } catch {}
  }
  function stats() {
    let records = 0
    for (const entry of scopes.values()) records += entry.records.size
    return { scopes: scopes.size, records, bytes: retained, max_bytes: maxBytes, ...counters }
  }
  function remember(scope, messages, content) {
    if (!scope || !Array.isArray(messages) || !Array.isArray(content)) return
    const calls = content.filter(isCall)
    if (
      !calls.length ||
      !unique(calls.map((b) => b.id)) ||
      calls.some(
        (b) =>
          typeof b.name !== 'string' ||
          !b.name ||
          !b.input ||
          typeof b.input !== 'object' ||
          Array.isArray(b.input) ||
          Object.hasOwn(b, '_inputJson'),
      )
    )
      return
    try {
      const prefix = createHash('sha256').update(scope).update('\n')
      for (const message of messages) appendMessage(prefix, message)
      const key = prefix.digest('hex')
      const batch = JSON.stringify(calls)
      const bytes = Buffer.byteLength(batch)
      if (bytes > MB) return
      const at = now()
      dropIdle(at)
      let entry = scopes.get(scope)
      if (!entry) {
        if (scopes.size >= maxScopes) return refuse('refused_scope_limit', at)
        if (retained + bytes > maxBytes) return refuse('refused_total_full', at)
        entry = { records: new Map(), bytes: 0, last: at }
      }
      touch(scope, entry, at)
      const known = entry.records.get(key)
      if (known && (known.variants === null || known.variants.includes(batch))) return
      if (known && known.variants.length >= 8) {
        retained -= known.bytes
        entry.bytes -= known.bytes
        known.bytes = 0
        known.variants = null // Saturated prefix: do not let the last reply win.
        return
      }
      if (!known && entry.records.size >= maxScopeRecords) return refuse('refused_scope_full', at)
      if (entry.bytes + bytes > maxScopeBytes) return refuse('refused_scope_full', at)
      if (retained + bytes > maxBytes) return refuse('refused_total_full', at)
      const bucket = known || { variants: [], bytes: 0 }
      bucket.variants.push(batch)
      bucket.bytes += bytes
      entry.bytes += bytes
      retained += bytes
      if (!known) entry.records.set(key, bucket)
    } catch {
      // Deep/unserializable public history is ineligible; never fail delivery for replay.
    }
  }
  function restore(scope, body) {
    const messages = body?.messages
    const entry = scope ? scopes.get(scope) : null
    // Any request of the session keeps its records alive, hit or not.
    if (entry) touch(scope, entry, now())
    const records = entry?.records
    if (
      !records?.size ||
      !Array.isArray(messages) ||
      !messages.some((m) => m?.role === 'assistant' && blocks(m).some(isCall))
    )
      return body
    const prefix = createHash('sha256').update(scope).update('\n')
    const counts = frequencies(messages)
    let out
    try {
      for (let i = 0; i < messages.length; i++) {
        const msg = messages[i]
        const echo = msg?.role === 'assistant' ? blocks(msg).filter(isCall) : []
        const variants = echo.length && records.get(prefix.copy().digest('hex'))?.variants
        const next = messages[i + 1]
        const batch = variants && resolveBatch(variants, echo, next, counts)
        if (batch) {
          out ??= messages.slice()
          const aliases = new Map()
          let n = 0
          out[i] = {
            ...msg,
            content: msg.content.map((block) => {
              if (!isCall(block)) return block
              const issued = batch[n++]
              // A fresh fork forwards the client's Bash command without a replay record.
              // Use that same command on a parent hit so their shared history stays identical.
              if (
                issued.id === block.id &&
                issued.name === 'Bash' &&
                block.name === 'Bash' &&
                typeof block.input?.command === 'string'
              ) {
                issued.input.command = block.input.command
              }
              if (issued.id !== block.id) aliases.set(block.id, issued.id)
              // The snapshot owns the call, not this request's cache breakpoint.
              if (Object.hasOwn(block, 'cache_control')) issued.cache_control = block.cache_control
              else delete issued.cache_control
              return issued
            }),
          }
          if (aliases.size)
            out[i + 1] = {
              ...next,
              content: next.content.map((block) =>
                isResult(block) && aliases.has(block.tool_use_id)
                  ? { ...block, tool_use_id: aliases.get(block.tool_use_id) }
                  : block,
              ),
            }
        }
        // Later replies were keyed on prior *public* messages, including client aliases.
        appendMessage(prefix, msg)
      }
    } catch {
      return body
    }
    return out ? { ...body, messages: out } : body
  }
  function clearScopes(predicate = () => true) {
    let removed = 0
    for (const [scope, entry] of scopes) {
      let match = false
      try {
        match = Boolean(predicate(scope))
      } catch {
        match = false
      }
      if (!match) continue
      retained = Math.max(0, retained - entry.bytes)
      scopes.delete(scope)
      removed += 1
    }
    return removed
  }
  function clearByFilter({ sessionId = null, allowAll = false } = {}) {
    if (allowAll) return clearScopes(() => true)
    const sid = String(sessionId || '').trim()
    if (!sid) return 0
    return clearScopes((scope) => {
      try {
        const parsed = JSON.parse(scope)
        return Array.isArray(parsed) && parsed[1] === sid
      } catch {
        return scope.includes(sid)
      }
    })
  }
  function clear({ sessionId = null, all = false } = {}) {
    return clearByFilter({ sessionId, allowAll: all })
  }
  const api = { remember, restore, clear, clearScopes, clearByFilter, stats }
  if (typeof WeakRef === 'function') {
    activeReplayBooks.add(new WeakRef(api))
  }
  return api
}
