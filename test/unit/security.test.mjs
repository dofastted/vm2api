import test from 'node:test'
import assert from 'node:assert/strict'
import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { getTestPgUrl, withPgTestSchema } from '../lib/pg-test-db.mjs'

const PANEL_SESSION_TTL_MS = 7 * 24 * 3600 * 1000
const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')
const TEST_PG_URL = getTestPgUrl()
const TEST_REDIS_URL = process.env.VM2API_TEST_REDIS_URL || ''
const TEST_REDIS_STATE_URL = process.env.VM2API_TEST_REDIS_STATE_URL || ''

function sha256Hex(value) {
  return crypto.createHash('sha256').update(String(value)).digest('hex')
}

function createFakeRedisClient({ prefix = 'vm2api:', connected = true } = {}) {
  const strings = new Map() // fullKey -> { val, ttlMs }
  const sets = new Map() // fullKey -> { members: Set<string>, ttlMs }
  let getCalls = 0
  let setCalls = 0
  const state = {
    hasRedis: connected,
    strings,
    sets,
    get getCalls() {
      return getCalls
    },
    get setCalls() {
      return setCalls
    },
    allKeys() {
      return [...new Set([...strings.keys(), ...sets.keys()])]
    },
    clear() {
      strings.clear()
      sets.clear()
    },
    async getRaw(key) {
      if (!state.hasRedis) return null
      getCalls += 1
      return strings.get(prefix + key)?.val ?? null
    },
    async setRaw(key, val, ttlMs = 0) {
      if (!state.hasRedis) return false
      setCalls += 1
      strings.set(prefix + key, { val: String(val), ttlMs: Number(ttlMs) || 0 })
      return true
    },
    async delRaw(keys) {
      if (!state.hasRedis) return 0
      const list = Array.isArray(keys) ? keys : [keys]
      let n = 0
      for (const k of list) {
        if (strings.delete(prefix + k)) n += 1
        if (sets.delete(prefix + k)) n += 1
      }
      return n
    },
    async evalLua(script, keys = [], args = []) {
      if (!state.hasRedis) return null
      const fullKeys = keys.map((k) => prefix + k)
      if (script.includes("'SADD'")) {
        setCalls += 1
        const [payload, ttlStr, member] = args
        const want = Number(ttlStr)
        strings.set(fullKeys[0], { val: String(payload), ttlMs: want })
        let entry = sets.get(fullKeys[1])
        if (!entry) {
          entry = { members: new Set(), ttlMs: -1 }
          sets.set(fullKeys[1], entry)
        }
        entry.members.add(String(member))
        if (entry.ttlMs < want) entry.ttlMs = want
        return 1
      }
      if (script.includes("'GET'") && script.includes("'DEL'")) {
        getCalls += 1
        const cur = strings.get(fullKeys[0])?.val ?? null
        strings.delete(fullKeys[0])
        return cur
      }
      throw new Error(`unexpected Lua script: ${script}`)
    },
    async execPipeline(buildFn) {
      if (!state.hasRedis) return null
      const ops = []
      const pipe = {
        get: (fk) => {
          ops.push(() => {
            getCalls += 1
            return [null, strings.get(fk)?.val ?? null]
          })
        },
        set: (fk, val, _px, ttlMs) => {
          ops.push(() => {
            setCalls += 1
            strings.set(fk, { val: String(val), ttlMs: Number(ttlMs) || 0 })
            return [null, 'OK']
          })
        },
        del: (...fks) => {
          ops.push(() => {
            let n = 0
            for (const fk of fks) {
              if (strings.delete(fk)) n += 1
              if (sets.delete(fk)) n += 1
            }
            return [null, n]
          })
        },
        sadd: (fk, member) => {
          ops.push(() => {
            let entry = sets.get(fk)
            if (!entry) {
              entry = { members: new Set(), ttlMs: -1 }
              sets.set(fk, entry)
            }
            const had = entry.members.has(String(member))
            entry.members.add(String(member))
            return [null, had ? 0 : 1]
          })
        },
        srem: (fk, ...members) => {
          ops.push(() => {
            const entry = sets.get(fk)
            if (!entry) return [null, 0]
            let n = 0
            for (const m of members) {
              if (entry.members.delete(String(m))) n += 1
            }
            if (entry.members.size === 0) sets.delete(fk)
            return [null, n]
          })
        },
        smembers: (fk) => {
          ops.push(() => [null, [...(sets.get(fk)?.members || [])]])
        },
        pexpire: (fk, ttlMs) => {
          ops.push(() => {
            const entry = sets.get(fk)
            if (!entry) return [null, 0]
            entry.ttlMs = Number(ttlMs)
            return [null, 1]
          })
        },
      }
      buildFn(pipe, (k) => prefix + k)
      return ops.map((fn) => fn())
    },
  }
  return state
}

function createFakePgPool() {
  const rows = new Map() // token_hash -> row
  let selectCalls = 0
  let upsertCalls = 0
  let failNext = false
  return {
    rows,
    get selectCalls() {
      return selectCalls
    },
    get upsertCalls() {
      return upsertCalls
    },
    setFail(flag) {
      failNext = Boolean(flag)
    },
    async query(sql, params = []) {
      if (failNext) throw new Error('pg unavailable')
      const normalized = sql.replace(/\s+/g, ' ').trim()
      if (normalized.startsWith('INSERT INTO panel_sessions')) {
        upsertCalls += 1
        const [token_hash, username, role, user_id, buyer_json, exp_ms] = params
        rows.set(token_hash, { token_hash, username, role, user_id, buyer_json, exp_ms: Number(exp_ms) })
        return { rows: [], rowCount: 1 }
      }
      if (normalized.startsWith('SELECT username, role, user_id, buyer_json')) {
        selectCalls += 1
        const r = rows.get(params[0])
        return { rows: r ? [{ ...r, exp_ms: String(r.exp_ms) }] : [], rowCount: r ? 1 : 0 }
      }
      if (normalized.startsWith('DELETE FROM panel_sessions WHERE token_hash = $1')) {
        const r = rows.get(params[0])
        if (!r) return { rows: [], rowCount: 0 }
        rows.delete(params[0])
        return { rows: [{ username: r.username }], rowCount: 1 }
      }
      if (normalized.startsWith('DELETE FROM panel_sessions WHERE username = $1 AND token_hash <> $2')) {
        const [username, exceptHash] = params
        const deleted = []
        for (const [k, r] of [...rows.entries()]) {
          if (r.username === username && k !== exceptHash) {
            rows.delete(k)
            deleted.push({ token_hash: k })
          }
        }
        return { rows: deleted, rowCount: deleted.length }
      }
      if (normalized.startsWith('DELETE FROM panel_sessions WHERE username = $1')) {
        const [username] = params
        const deleted = []
        for (const [k, r] of [...rows.entries()]) {
          if (r.username === username) {
            rows.delete(k)
            deleted.push({ token_hash: k })
          }
        }
        return { rows: deleted, rowCount: deleted.length }
      }
      if (normalized.startsWith('DELETE FROM panel_sessions WHERE token_hash IN')) {
        const [nowMs, limit] = params
        let count = 0
        for (const [k, r] of [...rows.entries()]) {
          if (count >= limit) break
          if (r.exp_ms <= Number(nowMs)) {
            rows.delete(k)
            count += 1
          }
        }
        return { rows: [], rowCount: count }
      }
      throw new Error(`unexpected SQL in fake pool: ${normalized}`)
    },
  }
}

test('panel admin has no hard-coded password fallback', async () => {
  const previousVm = process.env.VM2API_ADMIN_PASSWORD
  const previousKin = process.env.KIN_ADMIN_PASSWORD
  delete process.env.VM2API_ADMIN_PASSWORD
  delete process.env.KIN_ADMIN_PASSWORD
  try {
    const { getPanelAdmin } = await import(`../../src/lib/core/security.mjs?admin=${Date.now()}`)
    assert.equal(getPanelAdmin().username, process.env.KIN_ADMIN_USER || 'admin')
    assert.equal(getPanelAdmin().password, '')
  } finally {
    if (previousVm == null) delete process.env.VM2API_ADMIN_PASSWORD
    else process.env.VM2API_ADMIN_PASSWORD = previousVm
    if (previousKin == null) delete process.env.KIN_ADMIN_PASSWORD
    else process.env.KIN_ADMIN_PASSWORD = previousKin
  }
})

test('published panel password is rejected while a unique configured password authenticates', async () => {
  const previousUser = process.env.VM2API_ADMIN_USER
  const previousPassword = process.env.VM2API_ADMIN_PASSWORD
  try {
    process.env.VM2API_ADMIN_USER = 'admin'
    process.env.VM2API_ADMIN_PASSWORD = '123456'
    const { attachPanelAuth, verifyPanelLogin } = await import(
      `../../src/lib/core/security.mjs?known-default=${Date.now()}`
    )
    let databaseAuthenticatorCalled = false
    attachPanelAuth({
      authenticate: () => {
        databaseAuthenticatorCalled = true
        return { username: 'admin', role: 'admin', id: 'legacy-admin' }
      },
      lookupRole: () => 'admin',
    })
    assert.equal(verifyPanelLogin('admin', '123456'), null)
    assert.equal(databaseAuthenticatorCalled, false)

    attachPanelAuth()
    process.env.VM2API_ADMIN_PASSWORD = 'unique-admin-password'
    assert.deepEqual(verifyPanelLogin('admin', 'unique-admin-password'), {
      username: 'admin',
      role: 'admin',
      id: null,
      source: 'env',
    })
  } finally {
    if (previousUser == null) delete process.env.VM2API_ADMIN_USER
    else process.env.VM2API_ADMIN_USER = previousUser
    if (previousPassword == null) delete process.env.VM2API_ADMIN_PASSWORD
    else process.env.VM2API_ADMIN_PASSWORD = previousPassword
  }
})

test('panelCookieSecure follows PUBLIC_SCHEME then the request', async () => {
  const { panelCookieSecure, panelSessionCookie } = await import(`../../src/lib/core/security.mjs?cookie=${Date.now()}`)
  assert.equal(panelCookieSecure({}, { PUBLIC_SCHEME: 'http' }), false)
  assert.equal(panelCookieSecure({}, { PUBLIC_SCHEME: 'https' }), true)
  assert.equal(panelCookieSecure({ headers: { 'x-forwarded-proto': 'http' } }, {}), false)
  assert.equal(panelCookieSecure({ headers: { 'x-forwarded-proto': 'https' } }, {}), true)
  assert.equal(panelCookieSecure({ headers: {}, socket: {} }, {}), false)
  const httpCookie = panelSessionCookie('kin-panel-test', { secure: false })
  assert.doesNotMatch(httpCookie, /Secure/)
  const httpsCookie = panelSessionCookie('kin-panel-test', { secure: true })
  assert.match(httpsCookie, /Secure/)
})

test('panel session persistence stores only token hashes', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-security-'))
  const previous = process.env.KIN_DATA_DIR
  process.env.KIN_DATA_DIR = dir
  try {
    const security = await import(`../../src/lib/core/security.mjs?session=${Date.now()}`)
    const token = security.createPanelSession('admin', 60_000)
    assert.match(token, /^kin-panel-/)
    assert.equal(security.verifyPanelSession(token).user, 'admin')
    const file = path.join(dir, 'panel-sessions.json')
    const stored = fs.readFileSync(file, 'utf8')
    assert.doesNotMatch(stored, /kin-panel-/)
    assert.doesNotMatch(stored, new RegExp(token))
    assert.equal(fs.statSync(file).mode & 0o777, 0o600)
    assert.deepEqual(
      fs.readdirSync(dir).filter((name) => name.includes('.tmp')),
      [],
    )
    security.revokePanelSession(token)
    assert.equal(security.verifyPanelSession(token), null)
  } finally {
    if (previous == null) delete process.env.KIN_DATA_DIR
    else process.env.KIN_DATA_DIR = previous
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('verifyPanelSession sliding-renews exp when remaining TTL is under half', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-security-'))
  const previous = process.env.KIN_DATA_DIR
  process.env.KIN_DATA_DIR = dir
  try {
    const security = await import(`../../src/lib/core/security.mjs?slide=${Date.now()}`)
    const token = security.createPanelSession('admin', 60_000)
    const file = path.join(dir, 'panel-sessions.json')
    const before = JSON.parse(fs.readFileSync(file, 'utf8'))
    const storedKey = Object.keys(before)[0]
    const expBeforeVerify = before[storedKey].exp

    const security2 = await import(`../../src/lib/core/security.mjs?slide2=${Date.now()}`)
    assert.equal(security2.verifyPanelSession(token)?.user, 'admin')
    const after = JSON.parse(fs.readFileSync(file, 'utf8'))
    const expAfterVerify = after[storedKey].exp
    assert.ok(expBeforeVerify <= Date.now() + 61_000)
    assert.ok(expAfterVerify >= Date.now() + PANEL_SESSION_TTL_MS - 5_000)
    assert.ok(expAfterVerify <= Date.now() + PANEL_SESSION_TTL_MS + 1_000)
  } finally {
    if (previous == null) delete process.env.KIN_DATA_DIR
    else process.env.KIN_DATA_DIR = previous
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('verifyPanelSession does not renew when more than half of TTL remains', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-security-'))
  const previous = process.env.KIN_DATA_DIR
  process.env.KIN_DATA_DIR = dir
  try {
    const security = await import(`../../src/lib/core/security.mjs?norel=${Date.now()}`)
    const token = security.createPanelSession('admin')
    const file = path.join(dir, 'panel-sessions.json')
    const raw = JSON.parse(fs.readFileSync(file, 'utf8'))
    const storedKey = Object.keys(raw)[0]
    const now = Date.now()
    raw[storedKey].exp = now + Math.floor(PANEL_SESSION_TTL_MS * 0.75)
    fs.writeFileSync(file, JSON.stringify(raw))

    const security2 = await import(`../../src/lib/core/security.mjs?norel2=${Date.now()}`)
    assert.equal(security2.verifyPanelSession(token)?.user, 'admin')
    const after = JSON.parse(fs.readFileSync(file, 'utf8'))
    assert.equal(after[storedKey].exp, raw[storedKey].exp)
  } finally {
    if (previous == null) delete process.env.KIN_DATA_DIR
    else process.env.KIN_DATA_DIR = previous
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('verifyPanelSession skips a second disk write when TTL was just renewed', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-security-'))
  const previous = process.env.KIN_DATA_DIR
  process.env.KIN_DATA_DIR = dir
  try {
    const security = await import(`../../src/lib/core/security.mjs?twice=${Date.now()}`)
    const token = security.createPanelSession('admin', 60_000)
    const file = path.join(dir, 'panel-sessions.json')

    const security2 = await import(`../../src/lib/core/security.mjs?twice2=${Date.now()}`)
    assert.ok(security2.verifyPanelSession(token))
    const afterFirst = JSON.parse(fs.readFileSync(file, 'utf8'))
    const storedKey = Object.keys(afterFirst)[0]
    const expAfterFirst = afterFirst[storedKey].exp
    const mtimeAfterFirst = fs.statSync(file).mtimeMs

    assert.ok(security2.verifyPanelSession(token))
    const afterSecond = JSON.parse(fs.readFileSync(file, 'utf8'))
    assert.equal(afterSecond[storedKey].exp, expAfterFirst)
    assert.equal(fs.statSync(file).mtimeMs, mtimeAfterFirst)
  } finally {
    if (previous == null) delete process.env.KIN_DATA_DIR
    else process.env.KIN_DATA_DIR = previous
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('existing loose panel session file is tightened on load', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-security-'))
  const previous = process.env.KIN_DATA_DIR
  process.env.KIN_DATA_DIR = dir
  const file = path.join(dir, 'panel-sessions.json')
  fs.writeFileSync(
    file,
    JSON.stringify({ 'kin-panel-load': { user: 'admin', role: 'admin', exp: Date.now() + 60_000 } }),
  )
  fs.chmodSync(file, 0o644)
  try {
    const security = await import(`../../src/lib/core/security.mjs?tighten=${Date.now()}`)
    assert.equal(fs.statSync(file).mode & 0o777, 0o600)
    assert.equal(security.verifyPanelSession('kin-panel-load').user, 'admin')
  } finally {
    if (previous == null) delete process.env.KIN_DATA_DIR
    else process.env.KIN_DATA_DIR = previous
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('createRateLimiter enforces positive limits and disables throttling when capacity or refill <= 0', async () => {
  const { createRateLimiter } = await import(`../../src/lib/core/security.mjs?ratelimit=${Date.now()}`)
  const limited = createRateLimiter({ capacity: 2, refillPerSec: 0.001 })
  assert.equal(limited('k'), true)
  assert.equal(limited('k'), true)
  assert.equal(limited('k'), false)

  const disabledByCap = createRateLimiter({ capacity: 0, refillPerSec: 1 })
  for (let i = 0; i < 10; i++) assert.equal(disabledByCap('k'), true)

  const disabledByRefill = createRateLimiter({ capacity: 1, refillPerSec: 0 })
  for (let i = 0; i < 10; i++) assert.equal(disabledByRefill('k'), true)
})

test('loadConfig distinguishes explicit KIN_RATE_CAP=0 from default rate limits', async () => {
  const prevKey = process.env.VM2API_API_KEY
  const prevCap = process.env.KIN_RATE_CAP
  const prevRefill = process.env.KIN_RATE_REFILL
  process.env.VM2API_API_KEY = 'sk-test-rate-config'
  try {
    delete process.env.KIN_RATE_CAP
    delete process.env.KIN_RATE_REFILL
    const { loadConfig } = await import(`../../src/lib/core/config.mjs?rate=${Date.now()}`)
    const def = loadConfig()
    assert.equal(def.limits.rate_capacity, 60)
    assert.equal(def.limits.rate_refill, 1)
    assert.equal(def.limits.rate_capacity_explicit, false)

    process.env.KIN_RATE_CAP = '0'
    process.env.KIN_RATE_REFILL = '0'
    const zero = loadConfig()
    assert.equal(zero.limits.rate_capacity, 0)
    assert.equal(zero.limits.rate_refill, 0)
    assert.equal(zero.limits.rate_capacity_explicit, true)
  } finally {
    if (prevKey == null) delete process.env.VM2API_API_KEY
    else process.env.VM2API_API_KEY = prevKey
    if (prevCap == null) delete process.env.KIN_RATE_CAP
    else process.env.KIN_RATE_CAP = prevCap
    if (prevRefill == null) delete process.env.KIN_RATE_REFILL
    else process.env.KIN_RATE_REFILL = prevRefill
  }
})

test('extractPanelToken tolerates malformed percent-encoding in Cookie header', async () => {
  const { extractPanelToken } = await import(`../../src/lib/core/security.mjs?badcookie=${Date.now()}`)
  const token = extractPanelToken({
    headers: { cookie: 'bad=%E0%A4%A; kin_panel_token=kin-panel-abc123; raw=100%' },
  })
  assert.equal(token, 'kin-panel-abc123')
})

test('createRateLimiter bounds bucket map size when rotating keys hit maxKeys', async () => {
  const { createRateLimiter } = await import(`../../src/lib/core/security.mjs?bound=${Date.now()}`)
  const allow = createRateLimiter({ capacity: 1, refillPerSec: 0.001, maxKeys: 3 })
  assert.equal(allow('k1'), true)
  assert.equal(allow('k1'), false)
  assert.equal(allow('k2'), true)
  assert.equal(allow('k3'), true)
  // Adding k4 evicts oldest entry k1; k1 is treated as fresh again while k3 remains throttled.
  assert.equal(allow('k4'), true)
  assert.equal(allow('k3'), false)
  assert.equal(allow('k1'), true)
})

test('applyIntercept blocks prototype pollution and avoids mutating nested input body', async () => {
  const { applyIntercept } = await import('../../src/lib/core/intercept.mjs')
  const original = { nested: { keep: 1 } }
  const rules = [
    {
      id: 'sec',
      enabled: true,
      phase: 'before_upstream',
      action: {
        set_body_field: {
          '__proto__.polluted': 'yes',
          'constructor.prototype.polluted2': 'yes',
          'nested.added': 2,
        },
      },
    },
  ]
  const out = applyIntercept(rules, 'before_upstream', { body: original, headers: {} })
  assert.equal({}.polluted, undefined)
  assert.equal({}.polluted2, undefined)
  assert.equal(out.body.nested.added, 2)
  assert.equal(out.body.nested.keep, 1)
  assert.equal(original.nested.added, undefined)
})

test('verifyPanelSession skips disk reads on consecutive invalid-token misses when file is unchanged', async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-security-'))
  const previous = process.env.KIN_DATA_DIR
  process.env.KIN_DATA_DIR = dir
  try {
    const writer = await import(`../../src/lib/core/security.mjs?miss-writer=${Date.now()}`)
    const validToken = writer.createPanelSession('admin')
    const file = path.join(dir, 'panel-sessions.json')

    const reader = await import(`../../src/lib/core/security.mjs?miss-reader=${Date.now()}`)
    assert.equal(reader.verifyPanelSession(validToken)?.user, 'admin')

    const readSpy = t.mock.method(fs, 'readFileSync')
    for (let i = 0; i < 20; i++) {
      assert.equal(reader.verifyPanelSession(`kin-panel-forged-${i}`), null)
    }
    const sessionReads = readSpy.mock.calls.filter((c) => c.arguments[0] === file)
    assert.equal(sessionReads.length, 0)
  } finally {
    if (previous == null) delete process.env.KIN_DATA_DIR
    else process.env.KIN_DATA_DIR = previous
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('verifyPanelSession reloads on external file update and throttles fruitless miss reloads', async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-security-'))
  const previous = process.env.KIN_DATA_DIR
  process.env.KIN_DATA_DIR = dir
  try {
    const file = path.join(dir, 'panel-sessions.json')
    const reader = await import(`../../src/lib/core/security.mjs?ext-reload=${Date.now()}`)
    assert.equal(reader.verifyPanelSession('kin-panel-before-create'), null)

    const externalToken = 'kin-panel-external-token-1'
    fs.writeFileSync(
      file,
      JSON.stringify({
        [externalToken]: { user: 'ext-admin', role: 'admin', exp: Date.now() + PANEL_SESSION_TTL_MS },
      }),
      { mode: 0o600 },
    )

    const readSpy = t.mock.method(fs, 'readFileSync')
    assert.equal(reader.verifyPanelSession(externalToken)?.user, 'ext-admin')
    assert.equal(readSpy.mock.calls.filter((c) => c.arguments[0] === file).length, 1)

    // External update followed by forged miss reloads once, then enters 1s cooldown even if file changes again.
    fs.writeFileSync(
      file,
      JSON.stringify({
        [externalToken]: { user: 'ext-admin', role: 'admin', exp: Date.now() + PANEL_SESSION_TTL_MS },
        'kin-panel-other': { user: 'other', role: 'user', exp: Date.now() + PANEL_SESSION_TTL_MS },
      }),
      { mode: 0o600 },
    )
    assert.equal(reader.verifyPanelSession('kin-panel-miss-a'), null)
    assert.equal(readSpy.mock.calls.filter((c) => c.arguments[0] === file).length, 2)

    fs.writeFileSync(
      file,
      JSON.stringify({
        [externalToken]: { user: 'ext-admin', role: 'admin', exp: Date.now() + PANEL_SESSION_TTL_MS },
        'kin-panel-other-2': { user: 'other2', role: 'user', exp: Date.now() + PANEL_SESSION_TTL_MS },
      }),
      { mode: 0o600 },
    )
    assert.equal(reader.verifyPanelSession('kin-panel-miss-b'), null)
    assert.equal(readSpy.mock.calls.filter((c) => c.arguments[0] === file).length, 2)
  } finally {
    if (previous == null) delete process.env.KIN_DATA_DIR
    else process.env.KIN_DATA_DIR = previous
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('verifyPanelSession debounces burst renewals to async atomic write and supports flush/revoke', async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-security-'))
  const previous = process.env.KIN_DATA_DIR
  process.env.KIN_DATA_DIR = dir
  try {
    const file = path.join(dir, 'panel-sessions.json')
    const writer = await import(`../../src/lib/core/security.mjs?renew-writer=${Date.now()}`)
    const t1 = writer.createPanelSession('u1', 60_000)
    const t2 = writer.createPanelSession('u2', 60_000)
    const t3 = writer.createPanelSession('u3', 60_000)
    const before = JSON.parse(fs.readFileSync(file, 'utf8'))
    const keysByUser = Object.fromEntries(Object.entries(before).map(([k, v]) => [v.user, k]))

    const reader = await import(`../../src/lib/core/security.mjs?renew-reader=${Date.now()}`)
    // 1st renewal in window does leading-edge sync save.
    assert.equal(reader.verifyPanelSession(t1)?.user, 'u1')

    // 2nd renewal within debounce window avoids sync writeFileSync and flushes via explicit flushPanelSessions().
    const writeSyncSpy = t.mock.method(fs, 'writeFileSync')
    assert.equal(reader.verifyPanelSession(t2)?.user, 'u2')
    assert.equal(writeSyncSpy.mock.calls.length, 0)
    const mid = JSON.parse(fs.readFileSync(file, 'utf8'))
    assert.equal(mid[keysByUser.u2].exp, before[keysByUser.u2].exp)

    assert.equal(reader.flushPanelSessions(), true)
    assert.equal(reader.flushPanelSessions(), false)
    const afterFlush = JSON.parse(fs.readFileSync(file, 'utf8'))
    assert.ok(afterFlush[keysByUser.u2].exp >= Date.now() + PANEL_SESSION_TTL_MS - 5_000)

    // 3rd renewal within debounce window persists asynchronously via atomic tmp + rename.
    assert.equal(reader.verifyPanelSession(t3)?.user, 'u3')
    await new Promise((resolve) => setTimeout(resolve, 1_150))
    const afterAsync = JSON.parse(fs.readFileSync(file, 'utf8'))
    assert.ok(afterAsync[keysByUser.u3].exp >= Date.now() + PANEL_SESSION_TTL_MS - 5_000)
    assert.equal(fs.statSync(file).mode & 0o777, 0o600)
    assert.deepEqual(
      fs.readdirSync(dir).filter((name) => name.includes('.tmp')),
      [],
    )

    // Revocation always persists synchronously and is not reverted.
    reader.revokePanelSession(t3)
    const afterRevoke = JSON.parse(fs.readFileSync(file, 'utf8'))
    assert.equal(afterRevoke[keysByUser.u3], undefined)
  } finally {
    if (previous == null) delete process.env.KIN_DATA_DIR
    else process.env.KIN_DATA_DIR = previous
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('resolvePanelSessionStoreMode defaults to redis and honors VM2API_SESSION_STORE=file', async () => {
  const { resolvePanelSessionStoreMode } = await import(`../../src/lib/core/security.mjs?mode=${Date.now()}`)
  assert.equal(resolvePanelSessionStoreMode({}), 'redis')
  assert.equal(resolvePanelSessionStoreMode({ VM2API_SESSION_STORE: 'redis' }), 'redis')
  assert.equal(resolvePanelSessionStoreMode({ VM2API_SESSION_STORE: 'FILE ' }), 'file')
  assert.equal(resolvePanelSessionStoreMode({ VM2API_SESSION_STORE: 'file' }), 'file')
})

test('panel sessions route strictly to stateClient, preserve buyer/user_id, keep <=3 colons, and support file rollback', async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-sess-p7-'))
  const prevDir = process.env.KIN_DATA_DIR
  const prevMode = process.env.VM2API_SESSION_STORE
  process.env.KIN_DATA_DIR = dir
  delete process.env.VM2API_SESSION_STORE
  t.after(() => {
    if (prevDir == null) delete process.env.KIN_DATA_DIR
    else process.env.KIN_DATA_DIR = prevDir
    if (prevMode == null) delete process.env.VM2API_SESSION_STORE
    else process.env.VM2API_SESSION_STORE = prevMode
    fs.rmSync(dir, { recursive: true, force: true })
  })

  const instA = await import(`../../src/lib/core/security.mjs?p7a=${Date.now()}`)
  const instB = await import(`../../src/lib/core/security.mjs?p7b=${Date.now()}`)
  const cacheClient = createFakeRedisClient({ prefix: 'vm2api:', connected: true })
  const stateClient = createFakeRedisClient({ prefix: 'vm2api:', connected: true })
  const pgPool = createFakePgPool()
  const opts = { cacheRuntime: { client: cacheClient, stateClient }, pgPool }

  const buyer = { id: 'usr-buyer-7', meta: { tier: 'pilot' } }
  const longToken = await instA.createPanelSessionAsync('alice:ops', { role: 'super', buyer }, opts)
  const shortToken = await instA.createPanelSessionAsync('alice:ops', 60_000, { role: 'super', buyer }, opts)
  const adminToken = await instA.createPanelSessionAsync(
    'root',
    PANEL_SESSION_TTL_MS,
    { role: 'admin', buyer: { configuredAdmin: true } },
    opts,
  )

  // Strict dual-Redis isolation: zero session keys written to redis-cache.
  assert.deepEqual(cacheClient.allKeys(), [])
  assert.equal(fs.existsSync(path.join(dir, 'panel-sessions.json')), false)

  // All Redis keys strictly <= 3 colons (even with prefix and username containing ':').
  const stateKeys = stateClient.allKeys()
  assert.ok(stateKeys.some((k) => k === `vm2api:session:panel:${sha256Hex(longToken)}`))
  assert.ok(stateKeys.some((k) => k === 'vm2api:panel:user_sess:alice%3Aops'))
  assert.ok(stateKeys.some((k) => k === 'vm2api:panel:user_sess:root'))
  for (const k of stateKeys) {
    assert.ok((k.match(/:/g) || []).length <= 3, `key exceeds 3 colons: ${k}`)
  }

  // Adding a 60s session must NOT shorten the 7d TTL on panel:user_sess:<user>.
  const aliceSet = stateClient.sets.get('vm2api:panel:user_sess:alice%3Aops')
  assert.ok(aliceSet.ttlMs >= PANEL_SESSION_TTL_MS - 1_000, `expected >=7d TTL, got ${aliceSet.ttlMs}`)
  assert.equal(aliceSet.members.size, 2)

  // Cross-instance verification preserves buyer, role, user_id; >50% TTL skips renewal write.
  const setsBefore = stateClient.setCalls
  const upsertsBefore = pgPool.upsertCalls
  const verified = await instB.verifyPanelSessionAsync(longToken, opts)
  assert.equal(verified?.user, 'alice:ops')
  assert.equal(verified?.role, 'super')
  assert.equal(verified?.user_id, 'usr-buyer-7')
  assert.deepEqual(verified?.buyer, buyer)
  assert.equal(stateClient.setCalls, setsBefore)
  assert.equal(pgPool.upsertCalls, upsertsBefore)

  // Sliding renewal triggers when remaining TTL < 50% and updates both stateClient and PG.
  const shortVerified = await instB.verifyPanelSessionAsync(shortToken, opts)
  assert.ok(shortVerified.exp >= Date.now() + PANEL_SESSION_TTL_MS - 5_000)
  assert.equal(stateClient.setCalls, setsBefore + 1)
  assert.equal(pgPool.upsertCalls, upsertsBefore + 1)
  assert.ok(pgPool.rows.get(sha256Hex(shortToken)).exp_ms >= Date.now() + PANEL_SESSION_TTL_MS - 5_000)

  // Disconnected stateClient must NEVER spill into cacheClient — falls back to PG instead.
  stateClient.hasRedis = false
  const pgFallback = await instB.verifyPanelSessionAsync(adminToken, opts)
  assert.equal(pgFallback?.user, 'root')
  assert.deepEqual(pgFallback?.buyer, { configuredAdmin: true })
  assert.deepEqual(cacheClient.allKeys(), [])

  // Reconnected empty (restarted) stateClient re-hydrates from PG once, then serves from Redis.
  stateClient.clear()
  stateClient.hasRedis = true
  const pgReadsBefore = pgPool.selectCalls
  const rehydrated = await instB.verifyPanelSessionAsync(adminToken, opts)
  assert.deepEqual(rehydrated?.buyer, { configuredAdmin: true })
  assert.equal(pgPool.selectCalls, pgReadsBefore + 1)
  assert.ok(stateClient.strings.has(`vm2api:session:panel:${sha256Hex(adminToken)}`))
  const redisHitAgain = await instB.verifyPanelSessionAsync(adminToken, opts)
  assert.equal(redisHitAgain?.user, 'root')
  assert.equal(pgPool.selectCalls, pgReadsBefore + 1)

  // Cross-instance kick with exceptToken keeps longToken directly in Redis + PG (no PG re-hydration).
  assert.equal((await instB.verifyPanelSessionAsync(longToken, opts))?.user, 'alice:ops')
  assert.equal((await instB.verifyPanelSessionAsync(shortToken, opts))?.user, 'alice:ops')
  assert.equal(stateClient.sets.get('vm2api:panel:user_sess:alice%3Aops')?.members.size, 2)
  const kickedPartial = await instA.revokeUserSessionsAsync('alice:ops', { ...opts, exceptToken: longToken })
  assert.equal(kickedPartial, 1)
  assert.equal(stateClient.strings.has(`vm2api:session:panel:${sha256Hex(longToken)}`), true)
  assert.equal(stateClient.strings.has(`vm2api:session:panel:${sha256Hex(shortToken)}`), false)
  assert.equal(stateClient.sets.get('vm2api:panel:user_sess:alice%3Aops')?.members.size, 1)
  assert.equal(await instB.verifyPanelSessionAsync(shortToken, opts), null)
  assert.equal((await instB.verifyPanelSessionAsync(longToken, opts))?.user, 'alice:ops')

  const kickedAll = await instA.revokeUserSessionsAsync('alice:ops', opts)
  assert.equal(kickedAll, 1)
  assert.equal(await instB.verifyPanelSessionAsync(longToken, opts), null)
  assert.equal(stateClient.sets.has('vm2api:panel:user_sess:alice%3Aops'), false)

  // Single-session revoke removes session key, user set entry, and PG row.
  assert.equal(await instA.revokePanelSessionAsync(adminToken, opts), true)
  assert.equal(await instB.verifyPanelSessionAsync(adminToken, opts), null)
  assert.equal(stateClient.sets.has('vm2api:panel:user_sess:root'), false)
  assert.equal(pgPool.rows.size, 0)

  // Instant rollback via VM2API_SESSION_STORE=file ignores Redis/PG and writes panel-sessions.json.
  process.env.VM2API_SESSION_STORE = 'file'
  const fileToken = await instA.createPanelSessionAsync('file-user', { role: 'user', buyer: { id: 'fb-1' } }, opts)
  assert.equal(stateClient.allKeys().length, 0)
  assert.equal(pgPool.rows.size, 0)
  assert.equal(fs.existsSync(path.join(dir, 'panel-sessions.json')), true)
  const fileSess = await instB.verifyPanelSessionAsync(fileToken, opts)
  assert.equal(fileSess?.user, 'file-user')
  assert.deepEqual(fileSess?.buyer, { id: 'fb-1' })
  await instA.revokePanelSessionAsync(fileToken, opts)
  assert.equal(await instA.verifyPanelSessionAsync(fileToken, opts), null)
})

test('dual-read upgrade from legacy panel-sessions.json promotes sessions, skips forged disk reads, and prevents resurrection', async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-dual-'))
  const prevDir = process.env.KIN_DATA_DIR
  const prevMode = process.env.VM2API_SESSION_STORE
  process.env.KIN_DATA_DIR = dir
  delete process.env.VM2API_SESSION_STORE
  t.after(() => {
    if (prevDir == null) delete process.env.KIN_DATA_DIR
    else process.env.KIN_DATA_DIR = prevDir
    if (prevMode == null) delete process.env.VM2API_SESSION_STORE
    else process.env.VM2API_SESSION_STORE = prevMode
    fs.rmSync(dir, { recursive: true, force: true })
  })

  const file = path.join(dir, 'panel-sessions.json')
  const hashedToken = 'kin-panel-legacy-hashed-111'
  const plainToken = 'kin-panel-legacy-plain-222'
  const otherToken = 'kin-panel-legacy-other-333'
  const exp = Date.now() + PANEL_SESSION_TTL_MS
  fs.writeFileSync(
    file,
    JSON.stringify({
      [sha256Hex(hashedToken)]: { user: 'legacy-alice', role: 'admin', buyer: { id: 'la-1' }, exp },
      [plainToken]: { user: 'legacy-alice', role: 'admin', buyer: { id: 'la-1' }, exp },
      [sha256Hex(otherToken)]: { user: 'legacy-bob', role: 'user', exp },
    }),
    { mode: 0o600 },
  )

  const instA = await import(`../../src/lib/core/security.mjs?duala=${Date.now()}`)
  const instB = await import(`../../src/lib/core/security.mjs?dualb=${Date.now()}`)
  const stateClient = createFakeRedisClient()
  const pgPool = createFakePgPool()
  const opts = { cacheRuntime: { client: stateClient, stateClient }, pgPool }

  // Pre-upgrade hashed & plaintext sessions survive seamlessly and get promoted to Redis + PG.
  const s1 = await instA.verifyPanelSessionAsync(hashedToken, opts)
  assert.equal(s1?.user, 'legacy-alice')
  assert.deepEqual(s1?.buyer, { id: 'la-1' })
  assert.ok(stateClient.strings.has(`vm2api:session:panel:${sha256Hex(hashedToken)}`))
  assert.ok(pgPool.rows.has(sha256Hex(hashedToken)))

  const s2 = await instA.verifyPanelSessionAsync(plainToken, opts)
  assert.equal(s2?.user, 'legacy-alice')
  assert.ok(pgPool.rows.has(sha256Hex(plainToken)))

  // Repeated forged tokens do NOT re-read panel-sessions.json or hammer PG.
  const readSpy = t.mock.method(fs, 'readFileSync')
  const pgBeforeForged = pgPool.selectCalls
  for (let i = 0; i < 10; i += 1) {
    assert.equal(await instA.verifyPanelSessionAsync('kin-panel-forged-repeat', opts), null)
  }
  assert.equal(readSpy.mock.calls.filter((c) => c.arguments[0] === file).length, 0)
  assert.equal(pgPool.selectCalls, pgBeforeForged + 1)
  readSpy.mock.restore()

  // Simulate unshared-disk kick (delete only from Redis + PG while file still contains hashedToken):
  // instA already promoted hashedToken so it must NOT resurrect from legacy file.
  stateClient.clear()
  pgPool.rows.delete(sha256Hex(hashedToken))
  assert.equal(await instA.verifyPanelSessionAsync(hashedToken, opts), null)

  // Shared-disk revoke via instB removes legacy-alice entries from Redis, PG, AND panel-sessions.json
  // while leaving legacy-bob intact.
  await instB.revokeUserSessionsAsync('legacy-alice', opts)
  assert.equal(await instA.verifyPanelSessionAsync(plainToken, opts), null)
  const instC = await import(`../../src/lib/core/security.mjs?dualc=${Date.now()}`)
  assert.equal(await instC.verifyPanelSessionAsync(hashedToken, opts), null)
  assert.equal(await instC.verifyPanelSessionAsync(plainToken, opts), null)
  const remainingDisk = JSON.parse(fs.readFileSync(file, 'utf8'))
  assert.deepEqual(Object.keys(remainingDisk), [sha256Hex(otherToken)])
  assert.equal((await instC.verifyPanelSessionAsync(otherToken, opts))?.user, 'legacy-bob')
})

test('resolveActivePanelSessionSubject fails closed for deleted, disabled, or recreated users (F01)', async () => {
  const { resolveActivePanelSessionSubject } = await import(`../../src/lib/core/security.mjs?f01=${Date.now()}`)
  const envAdmin = { username: 'admin', password: 'secret-env-password' }
  const noPassAdmin = { username: 'admin', password: '' }

  // Deleted non-admin users must fail closed (never produce panelUserId: null with pass=true).
  assert.equal(resolveActivePanelSessionSubject({ user: 'alice', role: 'user' }, null, envAdmin), null)
  assert.equal(resolveActivePanelSessionSubject({ user: 'ops', role: 'super' }, null, envAdmin), null)
  // Deleted DB admin (even matching env admin username) must fail closed when bound to a DB user id.
  assert.equal(resolveActivePanelSessionSubject({ user: 'admin', role: 'admin', user_id: 'u-1' }, null, envAdmin), null)
  assert.equal(
    resolveActivePanelSessionSubject({ user: 'admin', role: 'admin', buyer: { id: 'u-1' } }, null, envAdmin),
    null,
  )
  assert.equal(resolveActivePanelSessionSubject({ user: 'other-admin', role: 'admin' }, null, envAdmin), null)
  // Env admin without configured password must fail closed.
  assert.equal(
    resolveActivePanelSessionSubject(
      { user: 'admin', role: 'admin', buyer: { configuredAdmin: true } },
      null,
      noPassAdmin,
    ),
    null,
  )
  // Live configured env admin without DB record remains valid.
  assert.deepEqual(
    resolveActivePanelSessionSubject(
      { user: 'admin', role: 'admin', buyer: { configuredAdmin: true } },
      null,
      envAdmin,
    ),
    { user: 'admin', role: 'admin', userId: null, vmCreateQuota: 0, isEnvAdmin: true },
  )
  // Disabled DB user and deleted+recreated username (id mismatch) fail closed.
  assert.equal(
    resolveActivePanelSessionSubject(
      { user: 'alice', role: 'user', user_id: 'u-2' },
      { id: 'u-2', role: 'user', enabled: false, vm_create_quota: 1 },
      envAdmin,
    ),
    null,
  )
  assert.equal(
    resolveActivePanelSessionSubject(
      { user: 'alice', role: 'user', user_id: 'u-old' },
      { id: 'u-new', role: 'user', enabled: true, vm_create_quota: 1 },
      envAdmin,
    ),
    null,
  )
  // Enabled DB user returns live DB role (defeating stale elevated session role) and preserves legacy buyer-less session.
  assert.deepEqual(
    resolveActivePanelSessionSubject(
      { user: 'alice', role: 'admin' },
      { id: 'u-2', role: 'user', enabled: true, vm_create_quota: 3 },
      envAdmin,
    ),
    { user: 'alice', role: 'user', userId: 'u-2', vmCreateQuota: 3, isEnvAdmin: false },
  )
})

test('server.mjs and panel-routes.mjs wire async panel session helpers on auth, login, logout, and kick paths', () => {
  const serverSrc = fs.readFileSync(path.join(REPO_ROOT, 'src/server.mjs'), 'utf8')
  const authSyncIdx = serverSrc.indexOf('function requireAuth(')
  assert.ok(authSyncIdx >= 0)
  const authSyncSnippet = serverSrc.slice(authSyncIdx, authSyncIdx + 1600)
  assert.match(authSyncSnippet, /resolveActivePanelSessionSubject\(session, rec, configuredAdmin\)/)
  assert.match(authSyncSnippet, /if \(!subject\) \{[\s\S]*status: 401/)

  const authAsyncIdx = serverSrc.indexOf('async function requireAuthAsync(')
  assert.ok(authAsyncIdx >= 0)
  const authAsyncSnippet = serverSrc.slice(authAsyncIdx, authAsyncIdx + 1700)
  assert.match(authAsyncSnippet, /await verifyPanelSessionAsync\(token\)/)
  assert.match(authAsyncSnippet, /resolveActivePanelSessionSubject\(session, rec, configuredAdmin\)/)
  assert.match(authAsyncSnippet, /if \(!subject\) \{[\s\S]*status: 401/)
  assert.match(serverSrc, /configurePanelSessionStore\(\{/)
  assert.match(serverSrc, /flushPanelSessionsAsync\(\)/)

  const routesSrc = fs.readFileSync(path.join(REPO_ROOT, 'src/lib/admin/panel-routes.mjs'), 'utf8')
  assert.match(routesSrc, /await createPanelSessionAsync\(authed\.username,/)
  assert.match(routesSrc, /await revokePanelSessionAsync\(tok\)/)
  assert.equal((routesSrc.match(/await revokeUserSessionsAsync\(/g) || []).length, 5)
  assert.doesNotMatch(routesSrc, /\b(?:createPanelSession|revokePanelSession|revokePanelSessionsForUser)\(/)
})

test('live PG18 + dual-Redis panel session durability, isolation, re-hydration, kick, and bounded prune', {
  skip: !TEST_PG_URL,
}, async (t) => {
  const { createPgPool } = await import('../../src/lib/db/pg/pg-pool.mjs')
  const { applyPgMigrations } = await import('../../src/lib/db/pg/migrations-runner.mjs')
  const { MultiTierCacheClient } = await import('../../src/lib/cache/index.mjs')

  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-live-'))
  const prevDir = process.env.KIN_DATA_DIR
  const prevMode = process.env.VM2API_SESSION_STORE
  process.env.KIN_DATA_DIR = dir
  delete process.env.VM2API_SESSION_STORE
  t.after(() => {
    if (prevDir == null) delete process.env.KIN_DATA_DIR
    else process.env.KIN_DATA_DIR = prevDir
    if (prevMode == null) delete process.env.VM2API_SESSION_STORE
    else process.env.VM2API_SESSION_STORE = prevMode
    fs.rmSync(dir, { recursive: true, force: true })
  })

  await withPgTestSchema(
    async (schemaUrl) => {
      const pool = createPgPool({ connectionString: schemaUrl, max: 4 })
      let cacheClient = null
      let stateClient = null
      const tag = `${Date.now()}_${Math.floor(Math.random() * 1e5)}`
      const cachePrefix = `p7c_${tag}:`
      const statePrefix = `p7s_${tag}:`
      try {
        await applyPgMigrations(pool)
        if (TEST_REDIS_URL) {
          cacheClient = new MultiTierCacheClient({
            redisConfig: {
              url: TEST_REDIS_URL,
              keyPrefix: cachePrefix,
              connectTimeout: 3000,
              commandTimeout: 2000,
              maxRetriesPerRequest: 1,
            },
          })
          stateClient = new MultiTierCacheClient({
            redisConfig: {
              url: TEST_REDIS_STATE_URL || TEST_REDIS_URL,
              keyPrefix: statePrefix,
              connectTimeout: 3000,
              commandTimeout: 2000,
              maxRetriesPerRequest: 1,
            },
          })
          await cacheClient.connect()
          await stateClient.connect()
          assert.equal(cacheClient.hasRedis, true)
          assert.equal(stateClient.hasRedis, true)
        }

        const instA = await import(`../../src/lib/core/security.mjs?liveA=${tag}`)
        const instB = await import(`../../src/lib/core/security.mjs?liveB=${tag}`)
        const cacheRuntime = stateClient ? { client: cacheClient, stateClient } : null
        const opts = { cacheRuntime, pgPool: pool }

        const buyer = { id: 'live-buyer-99' }
        const t1 = await instA.createPanelSessionAsync('live-alice', { role: 'user', buyer }, opts)
        const t2 = await instA.createPanelSessionAsync('live-alice', 60_000, { role: 'user', buyer }, opts)
        const h1 = sha256Hex(t1)
        const h2 = sha256Hex(t2)

        // PG row exists with buyer_json + user_id.
        const pgRow = (
          await pool.query('SELECT username, role, user_id, buyer_json FROM panel_sessions WHERE token_hash = $1', [h1])
        ).rows[0]
        assert.equal(pgRow.username, 'live-alice')
        assert.equal(pgRow.role, 'user')
        assert.equal(pgRow.user_id, 'live-buyer-99')
        assert.deepEqual(JSON.parse(pgRow.buyer_json), buyer)

        if (stateClient) {
          // Verify keys ONLY exist in redis-state, never in redis-cache.
          const cacheKeys = await cacheClient.redis.keys(`${cachePrefix}*`)
          assert.deepEqual(cacheKeys, [])
          const sVal = await stateClient.redis.get(`${statePrefix}session:panel:${h1}`)
          assert.ok(sVal)
          assert.deepEqual(JSON.parse(sVal).buyer, buyer)
          const sPttl = await stateClient.redis.pttl(`${statePrefix}session:panel:${h1}`)
          assert.ok(sPttl > PANEL_SESSION_TTL_MS - 30_000)
          const uPttl = await stateClient.redis.pttl(`${statePrefix}panel:user_sess:live-alice`)
          assert.ok(uPttl > PANEL_SESSION_TTL_MS - 30_000, 'short session must not shorten 7d user set TTL')
          const members = await stateClient.redis.smembers(`${statePrefix}panel:user_sess:live-alice`)
          assert.deepEqual(members.sort(), [h1, h2].sort())

          // Simulate cold Redis restart (delete session keys only) -> verify falls back to PG and re-hydrates Redis.
          await stateClient.redis.del(`${statePrefix}session:panel:${h1}`, `${statePrefix}panel:user_sess:live-alice`)
          const recovered = await instB.verifyPanelSessionAsync(t1, opts)
          assert.equal(recovered?.user, 'live-alice')
          assert.deepEqual(recovered?.buyer, buyer)
          assert.ok(await stateClient.redis.get(`${statePrefix}session:panel:${h1}`))
          assert.equal(await stateClient.redis.sismember(`${statePrefix}panel:user_sess:live-alice`, h1), 1)

          // Verify t2 sliding renewal extends both Redis PTTL and PG expires_at.
          const renewed = await instB.verifyPanelSessionAsync(t2, opts)
          assert.ok(renewed.exp >= Date.now() + PANEL_SESSION_TTL_MS - 5_000)
          const t2Pttl = await stateClient.redis.pttl(`${statePrefix}session:panel:${h2}`)
          assert.ok(t2Pttl > PANEL_SESSION_TTL_MS - 30_000)
        } else {
          const verified = await instB.verifyPanelSessionAsync(t1, opts)
          assert.deepEqual(verified?.buyer, buyer)
        }

        // Cross-instance kick with exceptToken keeps t1, drops t2 immediately across Redis + PG.
        const n1 = await instA.revokeUserSessionsAsync('live-alice', { ...opts, exceptToken: t1 })
        assert.equal(n1, 1)
        assert.equal(await instB.verifyPanelSessionAsync(t2, opts), null)
        assert.equal((await instB.verifyPanelSessionAsync(t1, opts))?.user, 'live-alice')

        // Full kick clears t1 and user set.
        const n2 = await instA.revokeUserSessionsAsync('live-alice', opts)
        assert.equal(n2, 1)
        assert.equal(await instB.verifyPanelSessionAsync(t1, opts), null)
        if (stateClient) {
          assert.equal(await stateClient.redis.exists(`${statePrefix}panel:user_sess:live-alice`), 0)
        }

        // Bounded expired row pruning removes expired rows up to limit without touching live rows.
        const liveTok = await instA.createPanelSessionAsync('keep-me', PANEL_SESSION_TTL_MS, { role: 'user' }, opts)
        const pastMs = Date.now() - 10_000
        for (let i = 0; i < 3; i += 1) {
          await pool.query(
            `INSERT INTO panel_sessions (token_hash, username, role, expires_at)
             VALUES ($1, 'expired-u', 'user', to_timestamp($2::double precision / 1000.0))`,
            [`exp_${tag}_${i}`, pastMs],
          )
        }
        const pruned1 = await instA.pruneExpiredPanelSessionsAsync({ pgPool: pool, limit: 2, force: true })
        assert.equal(pruned1, 2)
        const pruned2 = await instA.pruneExpiredPanelSessionsAsync({ pgPool: pool, limit: 5, force: true })
        assert.equal(pruned2, 1)
        assert.equal((await instB.verifyPanelSessionAsync(liveTok, opts))?.user, 'keep-me')
        await instA.revokePanelSessionAsync(liveTok, opts)
      } finally {
        if (stateClient?.redis) {
          const leftover = await stateClient.redis.keys(`${statePrefix}*`).catch(() => [])
          if (leftover.length) await stateClient.redis.del(...leftover).catch(() => {})
        }
        if (cacheClient?.redis) {
          const leftover = await cacheClient.redis.keys(`${cachePrefix}*`).catch(() => [])
          if (leftover.length) await cacheClient.redis.del(...leftover).catch(() => {})
        }
        await stateClient?.close?.().catch(() => {})
        await cacheClient?.close?.().catch(() => {})
        await pool.end().catch(() => {})
      }
    },
    { baseUrl: TEST_PG_URL },
  )
})
