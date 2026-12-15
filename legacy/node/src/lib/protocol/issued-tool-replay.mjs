import { createCipheriv, createDecipheriv, createHash, createHmac, randomBytes } from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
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
    // Scopes persisted by an earlier process and not loaded yet are matched by their file tags.
    book.clearPersisted?.({ all, sessionId, accountId, vmId })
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

// Records survive a controller restart (deploy, blue/green handover, crash). Without this, the first
// request of every long session after a restart sent its old tool calls as the client echoed them: the
// upstream cache broke at the first call that had been restored before, and the whole rest of the
// conversation was written to the cache again.
// - One append-only file per scope under <data>/issued-tool-replay/, named by a keyed hash. The scope
//   itself (tenant, client session) is never written.
// - Each line is AES-256-GCM under a key derived from the scope and VM2API_DB_SECRET (when set): a copy
//   of the directory cannot be read without the session's own identifiers.
// - Same lifetime as in memory: mtime is the scope's last use; a file idle longer than the book's idle
//   window is never loaded and is removed, and so is every file a clear (account swap, sticky reset) matches.
// - A scope is read back lazily, the first time it is used after a start. Writes are asynchronous and
//   serialized; a write that fails or is shed only means that record is not restored after the next
//   restart, which is what happened to every record before.
const STORE_TOUCH_MS = 60_000
const STORE_SWEEP_MS = 10 * 60_000
const STORE_RECHECK_MS = 60_000
const STORE_MAX_CHECKED = 16_384
const STORE_MAX_PENDING_BYTES = 64 * MB
const STORE_FILE = /^([0-9a-f]{40})\.([0-9a-f]{16}|0)\.([0-9a-f]{16}|0)\.itr$/

const ignoreMissing = (e) => {
  if (e?.code !== 'ENOENT') throw e
}

export function createIssuedToolReplayStore({
  dir,
  secret = process.env.VM2API_DB_SECRET || process.env.KIN_DB_SECRET || '',
  maxPendingBytes = STORE_MAX_PENDING_BYTES,
  log = (line) => console.warn(line),
} = {}) {
  const off = String(process.env.KIN_ISSUED_TOOL_REPLAY_PERSIST ?? '')
    .trim()
    .toLowerCase()
  if (!dir || off === '0' || off === 'false') return null
  const root = createHash('sha256').update('vm2api/issued-tool-replay/v1\0').update(String(secret)).digest()
  const mac = (label, value) => createHmac('sha256', root).update(`${label}\0${value}`).digest()
  const tag = (label, value) => (value ? mac(label, value).toString('hex').slice(0, 16) : '0')
  const counters = {
    persist_writes: 0,
    persist_errors: 0,
    persist_shed: 0,
    loaded_scopes: 0,
    loaded_records: 0,
    expired_files: 0,
  }
  const touched = new Map() // scope -> last persisted use (scopes held in memory only)
  const checked = new Map() // file id -> when it was last found missing
  const cleared = new Map() // '*' | 's:<tag>' | 't:<tag>' -> when a clear matched it
  let chain = Promise.resolve()
  let pending = 0
  let lastSweep = Number.NEGATIVE_INFINITY
  let lastErrorLog = 0

  const idOf = (scope) => mac('scope', scope).toString('hex').slice(0, 40)
  function locate(scope, id = idOf(scope)) {
    let session = '',
      target = ''
    try {
      const parsed = JSON.parse(scope)
      if (Array.isArray(parsed)) {
        session = String(parsed[1] ?? '').trim()
        target = String(parsed[3] ?? '').trim()
      }
    } catch {}
    const sessionTag = tag('session', session)
    const targetTag = tag('target', target)
    return { sessionTag, targetTag, file: path.join(dir, `${id}.${sessionTag}.${targetTag}.itr`) }
  }
  // When a clear (account swap, sticky reset) last matched these tags: files written before are dead.
  const clearedAt = (sessionTag, targetTag) =>
    Math.max(
      cleared.get('*') ?? Number.NEGATIVE_INFINITY,
      cleared.get(`s:${sessionTag}`) ?? Number.NEGATIVE_INFINITY,
      cleared.get(`t:${targetTag}`) ?? Number.NEGATIVE_INFINITY,
    )
  function seal(scope, value) {
    const iv = randomBytes(12)
    const cipher = createCipheriv('aes-256-gcm', mac('key', scope), iv)
    const body = Buffer.concat([cipher.update(JSON.stringify(value), 'utf8'), cipher.final()])
    // Leading newline: a line a crash cut short never swallows the next record appended after it.
    return `\n${Buffer.concat([iv, cipher.getAuthTag(), body]).toString('base64')}\n`
  }
  function unseal(key, line) {
    const raw = Buffer.from(line, 'base64')
    const decipher = createDecipheriv('aes-256-gcm', key, raw.subarray(0, 12))
    decipher.setAuthTag(raw.subarray(12, 28))
    return JSON.parse(Buffer.concat([decipher.update(raw.subarray(28)), decipher.final()]).toString('utf8'))
  }
  function fail(error) {
    counters.persist_errors += 1
    const at = Date.now()
    if (at - lastErrorLog < REFUSAL_LOG_INTERVAL_MS) return
    lastErrorLog = at
    try {
      log(JSON.stringify({ event: 'issued_tool_replay_persist_failed', error: String(error?.code || error?.message) }))
    } catch {}
  }
  function enqueue(bytes, task) {
    if (pending + bytes > maxPendingBytes) {
      counters.persist_shed += 1
      return
    }
    pending += bytes
    chain = chain
      .then(task)
      .catch(fail)
      .then(() => {
        pending -= bytes
      })
  }
  async function append(file, line) {
    try {
      await fs.promises.appendFile(file, line, { mode: 0o600 })
    } catch (e) {
      ignoreMissing(e)
      await fs.promises.mkdir(dir, { recursive: true, mode: 0o700 })
      await fs.promises.appendFile(file, line, { mode: 0o600 })
    }
  }
  const unlink = (file) => fs.promises.unlink(file).catch(ignoreMissing)

  /** Records an earlier process left for `scope`, or null. Synchronous: called on the request path. */
  function load(scope, at, idleMs) {
    const id = idOf(scope)
    const missing = checked.get(id)
    if (missing !== undefined && at - missing < STORE_RECHECK_MS) return null
    const { sessionTag, targetTag, file } = locate(scope, id)
    let raw, mtime, fd
    try {
      fd = fs.openSync(file, 'r')
      mtime = fs.fstatSync(fd).mtimeMs
      raw = fs.readFileSync(fd, 'utf8')
    } catch (e) {
      if (e?.code !== 'ENOENT') fail(e)
      checked.delete(id)
      checked.set(id, at)
      while (checked.size > STORE_MAX_CHECKED) checked.delete(checked.keys().next().value)
      return null
    } finally {
      if (fd !== undefined) fs.closeSync(fd)
    }
    checked.delete(id)
    if (at - mtime > idleMs || mtime <= clearedAt(sessionTag, targetTag)) {
      counters.expired_files += 1
      enqueue(0, () => unlink(file))
      return null
    }
    const key = mac('key', scope)
    const records = new Map()
    for (const line of raw.split('\n')) {
      if (!line) continue
      try {
        const [prefixKey, variants] = unseal(key, line)
        if (
          typeof prefixKey === 'string' &&
          (variants === null || (Array.isArray(variants) && variants.every((v) => typeof v === 'string')))
        ) {
          records.delete(prefixKey)
          records.set(prefixKey, variants) // the last line of a prefix wins
        }
      } catch {
        // A torn last line (crash mid-append) or foreign data: skip it, keep the rest.
      }
    }
    if (!records.size) return null
    counters.loaded_scopes += 1
    counters.loaded_records += records.size
    return { records: [...records], last: mtime }
  }
  /** Persist the current variants of one prefix (null = saturated). */
  function save(scope, prefixKey, variants, at) {
    const value = [prefixKey, variants ? variants.slice() : null]
    const bytes = variants ? variants.reduce((n, v) => n + v.length, 0) : 0
    const { file } = locate(scope)
    touched.set(scope, at)
    enqueue(bytes, async () => {
      await append(file, seal(scope, value))
      await fs.promises.utimes(file, at / 1000, at / 1000)
      counters.persist_writes += 1
    })
  }
  /** Carry a scope's last use to its file, at most every minute (or a quarter of the idle window). */
  function touch(scope, at, idleMs) {
    const last = touched.get(scope)
    if (last !== undefined && at - last < Math.min(STORE_TOUCH_MS, idleMs / 4)) return
    touched.set(scope, at)
    const { file } = locate(scope)
    enqueue(0, () => fs.promises.utimes(file, at / 1000, at / 1000).catch(ignoreMissing))
  }
  function drop(scope) {
    touched.delete(scope)
    const { file } = locate(scope)
    enqueue(0, () => unlink(file))
  }
  /**
   * A clear that also covers scopes this process has not loaded: files of the matching session / target
   * written before now are never loaded again, and the next sweep removes them. No directory scan here;
   * sticky resets can be frequent.
   */
  function dropMatching({ all = false, sessionId = null, targets = [] } = {}, at) {
    if (all) cleared.set('*', at)
    else {
      const sid = String(sessionId ?? '').trim()
      if (sid) cleared.set(`s:${tag('session', sid)}`, at)
      for (const t of targets) {
        const target = String(t ?? '').trim()
        if (target) cleared.set(`t:${tag('target', target)}`, at)
      }
    }
  }
  /** Remove every file idle longer than the idle window or dead by a clear, also those nobody came back for. */
  function sweep(at, idleMs) {
    if (at - lastSweep < STORE_SWEEP_MS) return
    lastSweep = at
    for (const [mark, when] of cleared) if (at - when > idleMs) cleared.delete(mark)
    for (const [id, when] of checked) if (at - when >= STORE_RECHECK_MS) checked.delete(id)
    enqueue(0, async () => {
      let names
      try {
        names = await fs.promises.readdir(dir)
      } catch (e) {
        return ignoreMissing(e)
      }
      for (const name of names) {
        const m = STORE_FILE.exec(name)
        if (!m) continue
        const file = path.join(dir, name)
        try {
          const { mtimeMs } = await fs.promises.stat(file)
          if (at - mtimeMs > idleMs || mtimeMs <= clearedAt(m[2], m[3])) {
            await fs.promises.unlink(file)
            counters.expired_files += 1
          }
        } catch (e) {
          ignoreMissing(e)
        }
      }
    })
  }
  return {
    load,
    save,
    touch,
    drop,
    dropMatching,
    sweep,
    /** Resolves once every queued write has been applied (graceful shutdown, tests). */
    flush: () => chain,
    stats: () => ({ ...counters, persist_pending_bytes: pending }),
  }
}

export function createIssuedToolReplay({
  now = Date.now,
  idleMs = envNumber('KIN_ISSUED_TOOL_REPLAY_IDLE_MIN', DEFAULT_IDLE_MS, 60_000),
  maxBytes = envNumber('KIN_ISSUED_TOOL_REPLAY_MAX_MB', DEFAULT_MAX_BYTES, MB),
  maxScopes = DEFAULT_MAX_SCOPES,
  maxScopeBytes = DEFAULT_MAX_SCOPE_BYTES,
  maxScopeRecords = DEFAULT_MAX_SCOPE_RECORDS,
  log = (line) => console.warn(line),
  store = null,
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
    store?.touch(scope, at, idleMs)
  }
  function dropIdle(at) {
    for (const [scope, entry] of scopes) {
      if (at - entry.last <= idleMs) break
      retained -= entry.bytes
      scopes.delete(scope)
      counters.idle_scopes_dropped += 1
      store?.drop(scope)
    }
    store?.sweep(at, idleMs)
  }
  // The scope's records: in memory, or (first use after a restart) read back from the store under the same caps.
  function entryOf(scope, at) {
    const held = scopes.get(scope)
    if (held || !store) return held
    let loaded = null
    try {
      loaded = store.load(scope, at, idleMs)
    } catch {}
    if (!loaded) return undefined
    if (scopes.size >= maxScopes) {
      store.drop(scope)
      return refuse('refused_scope_limit', at)
    }
    const entry = { records: new Map(), bytes: 0, last: loaded.last }
    for (const [key, variants] of loaded.records) {
      const bytes = variants ? variants.reduce((n, v) => n + Buffer.byteLength(v), 0) : 0
      if (entry.records.size >= maxScopeRecords || entry.bytes + bytes > maxScopeBytes) {
        refuse('refused_scope_full', at)
        continue
      }
      if (retained + bytes > maxBytes) {
        refuse('refused_total_full', at)
        continue
      }
      entry.records.set(key, { variants, bytes })
      entry.bytes += bytes
      retained += bytes
    }
    scopes.set(scope, entry) // the caller's touch() moves it to its place in use order
    return entry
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
    return { scopes: scopes.size, records, bytes: retained, max_bytes: maxBytes, ...counters, ...store?.stats() }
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
      let entry = entryOf(scope, at)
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
        store?.save(scope, key, null, at)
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
      store?.save(scope, key, bucket.variants, at)
    } catch {
      // Deep/unserializable public history is ineligible; never fail delivery for replay.
    }
  }
  function restore(scope, body) {
    const messages = body?.messages
    const at = now()
    const entry = scope ? entryOf(scope, at) : null
    // Any request of the session keeps its records alive, hit or not.
    if (entry) touch(scope, entry, at)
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
      store?.drop(scope)
      removed += 1
    }
    return removed
  }
  /** Drop persisted scopes this process has not loaded (yet) that a clear matches. */
  function clearPersisted({ all = false, sessionId = null, accountId = null, vmId = null } = {}) {
    store?.dropMatching({ all, sessionId, targets: [accountId, vmId] }, now())
  }
  function clearByFilter({ sessionId = null, allowAll = false } = {}) {
    if (allowAll) {
      clearPersisted({ all: true })
      return clearScopes(() => true)
    }
    const sid = String(sessionId || '').trim()
    if (!sid) return 0
    clearPersisted({ sessionId: sid })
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
  const flush = async () => store?.flush()
  const api = { remember, restore, clear, clearScopes, clearPersisted, clearByFilter, stats, flush }
  if (typeof WeakRef === 'function') {
    activeReplayBooks.add(new WeakRef(api))
  }
  return api
}
