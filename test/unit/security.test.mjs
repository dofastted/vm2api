import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

const PANEL_SESSION_TTL_MS = 7 * 24 * 3600 * 1000

test('panel admin has no hard-coded password fallback', async () => {
  const previous = process.env.KIN_ADMIN_PASSWORD
  delete process.env.KIN_ADMIN_PASSWORD
  try {
    const { getPanelAdmin } = await import(`../../src/lib/core/security.mjs?admin=${Date.now()}`)
    assert.equal(getPanelAdmin().username, process.env.KIN_ADMIN_USER || 'admin')
    assert.equal(getPanelAdmin().password, '')
  } finally {
    if (previous == null) delete process.env.KIN_ADMIN_PASSWORD
    else process.env.KIN_ADMIN_PASSWORD = previous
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
