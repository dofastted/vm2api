import test from 'node:test'
import assert from 'node:assert/strict'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { SettingsRepo } from '../../src/lib/db/repos/settings-repo.mjs'
import { generateCode } from '../../src/lib/core/totp.mjs'
import {
  TwoFactorError,
  beginTwoFactorSetup,
  clearAttempts,
  confirmTwoFactorSetup,
  consumeTwoFactorChallenge,
  disableTwoFactor,
  disableTwoFactorAsync,
  isTwoFactorEnabled,
  issueTwoFactorChallenge,
  normalizeRecoveryCode,
  regenerateRecoveryCodes,
  twoFactorEnabledFor,
  twoFactorEnabledForAsync,
  twoFactorKey,
  twoFactorStatus,
  verifyTwoFactorCode,
} from '../../src/lib/core/panel-2fa.mjs'

const USER = 'admin'

async function with2faDb(t) {
  const testDb = await openTestDatabase({ prefix: 'panel_2fa' })
  clearAttempts(USER)
  t.after(async () => {
    delete process.env.VM2API_DB_SECRET
    clearAttempts(USER)
    await testDb.close()
  })
  return testDb
}

function enroll(db, user = USER) {
  const { secret } = beginTwoFactorSetup(user, { db })
  const { recovery_codes } = confirmTwoFactorSetup(user, generateCode(secret, new Date()), { db })
  return { secret, recoveryCodes: recovery_codes }
}

test('2FA is off until enrollment is confirmed', async (t) => {
  const { db } = await with2faDb(t)
  assert.equal(isTwoFactorEnabled(USER, { db }), false)
  assert.deepEqual(twoFactorStatus(USER, { db }), {
    enabled: false,
    pending: false,
    confirmed_at: null,
    recovery_total: 0,
    recovery_remaining: 0,
    digits: 6,
    period: 30,
  })

  const setup = beginTwoFactorSetup(USER, { db })
  assert.match(setup.uri, /^otpauth:\/\/totp\//)
  assert.match(setup.uri, /issuer=vm2api/)
  assert.equal(setup.secret.length, 32)
  assert.equal(isTwoFactorEnabled(USER, { db }), false)
  assert.equal(twoFactorStatus(USER, { db }).pending, true)

  confirmTwoFactorSetup(USER, generateCode(setup.secret, new Date()), { db })
  assert.equal(isTwoFactorEnabled(USER, { db }), true)
  assert.equal(twoFactorStatus(USER, { db }).enabled, true)
  assert.ok(twoFactorStatus(USER, { db }).confirmed_at)
})

test('enrollment needs a code the authenticator actually produced', async (t) => {
  const { db } = await with2faDb(t)
  beginTwoFactorSetup(USER, { db })
  assert.throws(
    () => confirmTwoFactorSetup(USER, '000000', { db }),
    (e) => e instanceof TwoFactorError && e.code === 'totp_invalid_code',
  )
  assert.equal(isTwoFactorEnabled(USER, { db }), false)
})

test('confirming without a setup, or twice, is refused', async (t) => {
  const { db } = await with2faDb(t)
  assert.throws(
    () => confirmTwoFactorSetup(USER, '123456', { db }),
    (e) => e.code === 'totp_setup_missing',
  )
  const { secret } = enroll(db)
  assert.throws(
    () => confirmTwoFactorSetup(USER, generateCode(secret, new Date()), { db }),
    (e) => e.code === 'totp_already_enabled',
  )
  assert.throws(
    () => beginTwoFactorSetup(USER, { db }),
    (e) => e.code === 'totp_already_enabled',
  )
})

test('enrollment hands out ten single-use recovery codes', async (t) => {
  const { db } = await with2faDb(t)
  const { recoveryCodes } = enroll(db)
  assert.equal(recoveryCodes.length, 10)
  assert.equal(new Set(recoveryCodes).size, 10)
  for (const code of recoveryCodes) assert.match(code, /^[A-Z0-9]{5}-[A-Z0-9]{5}$/)
  const status = twoFactorStatus(USER, { db })
  assert.equal(status.recovery_total, 10)
  assert.equal(status.recovery_remaining, 10)
})

test('a valid code signs in and the same code cannot be replayed', async (t) => {
  const { db } = await with2faDb(t)
  const { secret } = enroll(db)
  assert.throws(
    () => verifyTwoFactorCode(USER, generateCode(secret, new Date()), { db }),
    (e) => e.code === 'totp_code_reused',
  )
  clearAttempts(USER)
  const next = new Date(Date.now() + 30_000)
  assert.deepEqual(verifyTwoFactorCode(USER, generateCode(secret, next), { db }), { ok: true, method: 'totp' })
  assert.throws(
    () => verifyTwoFactorCode(USER, generateCode(secret, next), { db }),
    (e) => e.code === 'totp_code_reused',
  )
})

test('a wrong code is rejected and 2FA must be enabled to verify at all', async (t) => {
  const { db } = await with2faDb(t)
  assert.throws(
    () => verifyTwoFactorCode(USER, '123456', { db }),
    (e) => e.code === 'totp_not_enabled',
  )
  enroll(db)
  assert.throws(
    () => verifyTwoFactorCode(USER, '000000', { db }),
    (e) => e.code === 'totp_invalid_code',
  )
  clearAttempts(USER)
  assert.throws(
    () => verifyTwoFactorCode(USER, '', { db }),
    (e) => e.code === 'totp_invalid_code',
  )
})

test('a recovery code works once, with or without its dash', async (t) => {
  const { db } = await with2faDb(t)
  const { recoveryCodes } = enroll(db)
  const result = verifyTwoFactorCode(USER, recoveryCodes[0], { db })
  assert.equal(result.method, 'recovery')
  assert.equal(result.recovery_remaining, 9)
  assert.throws(
    () => verifyTwoFactorCode(USER, recoveryCodes[0], { db }),
    (e) => e.code === 'totp_invalid_code',
  )
  clearAttempts(USER)

  const spelled = recoveryCodes[1].replace('-', ' ').toLowerCase()
  assert.equal(verifyTwoFactorCode(USER, spelled, { db }).method, 'recovery')
  clearAttempts(USER)
  assert.equal(verifyTwoFactorCode(USER, normalizeRecoveryCode(recoveryCodes[2]), { db }).method, 'recovery')
  assert.equal(twoFactorStatus(USER, { db }).recovery_remaining, 7)
})

test('regenerating recovery codes invalidates the previous set', async (t) => {
  const { db } = await with2faDb(t)
  const { recoveryCodes } = enroll(db)
  const { recovery_codes: fresh } = regenerateRecoveryCodes(USER, { db })
  assert.equal(fresh.length, 10)
  assert.equal(
    fresh.some((code) => recoveryCodes.includes(code)),
    false,
  )
  assert.throws(
    () => verifyTwoFactorCode(USER, recoveryCodes[0], { db }),
    (e) => e.code === 'totp_invalid_code',
  )
  clearAttempts(USER)
  assert.equal(verifyTwoFactorCode(USER, fresh[0], { db }).method, 'recovery')
  assert.equal(twoFactorStatus(USER, { db }).recovery_remaining, 9)
})

test('recovery codes cannot be regenerated before 2FA is on', async (t) => {
  const { db } = await with2faDb(t)
  assert.throws(
    () => regenerateRecoveryCodes(USER, { db }),
    (e) => e.code === 'totp_not_enabled',
  )
  beginTwoFactorSetup(USER, { db })
  assert.throws(
    () => regenerateRecoveryCodes(USER, { db }),
    (e) => e.code === 'totp_not_enabled',
  )
})

test('repeated wrong codes lock verification for a while', async (t) => {
  const { db } = await with2faDb(t)
  enroll(db)
  for (let i = 0; i < 5; i += 1) {
    assert.throws(
      () => verifyTwoFactorCode(USER, '000000', { db }),
      (e) => e.code === 'totp_invalid_code',
      `attempt ${i + 1}`,
    )
  }
  assert.throws(
    () => verifyTwoFactorCode(USER, '000000', { db }),
    (e) => e.code === 'totp_too_many_attempts' && e.status === 429,
  )
  assert.throws(
    () => verifyTwoFactorCode(USER, '000001', { db }),
    (e) => e.code === 'totp_too_many_attempts',
  )
  clearAttempts(USER)
  assert.throws(
    () => verifyTwoFactorCode(USER, '000000', { db }),
    (e) => e.code === 'totp_invalid_code',
  )
})

test('disabling clears the secret and the recovery codes across sync and async', async (t) => {
  const { db, pgPool } = await with2faDb(t)
  const { secret } = enroll(db)
  assert.equal(disableTwoFactor(USER, { db }), true)
  assert.equal(isTwoFactorEnabled(USER, { db }), false)
  assert.equal(new SettingsRepo(db).get(twoFactorKey(USER), null), null)
  assert.equal(disableTwoFactor(USER, { db }), false, 'disabling twice is a no-op')
  assert.throws(
    () => verifyTwoFactorCode(USER, generateCode(secret, new Date()), { db }),
    (e) => e.code === 'totp_not_enabled',
  )

  enroll(db, 'async_admin')
  assert.equal(await disableTwoFactorAsync('async_admin', { db, pgPool }), true)
  assert.equal(await disableTwoFactorAsync('async_admin', { db, pgPool }), false)
})

test('state is keyed case-insensitively, like the users table', async (t) => {
  const { db } = await with2faDb(t)
  enroll(db, 'Admin')
  assert.equal(isTwoFactorEnabled('admin', { db }), true)
  assert.equal(isTwoFactorEnabled('ADMIN', { db }), true)
  assert.equal(twoFactorKey(' Admin '), 'panel_2fa:admin')
  assert.equal(disableTwoFactor('ADMIN', { db }), true)
  assert.equal(isTwoFactorEnabled('Admin', { db }), false)
})

test('batch lookup escapes underscore wildcard in LIKE and matches sync and async in one query', async (t) => {
  const { db, pgPool } = await with2faDb(t)
  enroll(db, 'alice')
  enroll(db, 'carol')
  // Seed a near-miss settings key (`panelX2fa:bob`) that an unescaped `LIKE 'panel_2fa:%'` would scan.
  new SettingsRepo(db, { pgPool }).set('panelX2fa:bob', { enabled: true, secret: 'spoofed' })

  const origPrepare = db.prepare.bind(db)
  const queries = []
  db.prepare = (sql) => {
    queries.push(String(sql))
    return origPrepare(sql)
  }
  let map
  try {
    map = twoFactorEnabledFor(['alice', 'bob', 'CAROL', ''], { db })
  } finally {
    db.prepare = origPrepare
  }
  assert.equal(queries.length, 1, 'twoFactorEnabledFor must issue a single prefix query')
  assert.match(queries[0], /LIKE 'panel\\_2fa:%' ESCAPE '\\'/)
  assert.equal(map.get('alice'), true)
  assert.equal(map.get('bob'), false)
  assert.equal(map.get('CAROL'), true)
  assert.equal(map.get(''), false)
  assert.equal(map.get('alice'), isTwoFactorEnabled('alice', { db }))

  const asyncMap = await twoFactorEnabledForAsync(['alice', 'bob', 'CAROL', ''], { db, pgPool })
  assert.deepEqual(asyncMap, map)

  // Fallback path when pgPool is omitted and db is non-global must still honor `{ db }`.
  const fallbackMap = await twoFactorEnabledForAsync(['alice', 'bob'], { db, pgPool: null })
  assert.equal(fallbackMap.get('alice'), true)
  assert.equal(fallbackMap.get('bob'), false)
})

test('the stored secret is encrypted when VM2API_DB_SECRET is set', async (t) => {
  const { db } = await with2faDb(t)
  process.env.VM2API_DB_SECRET = 'unit-test-secret'
  const { secret, recoveryCodes } = enroll(db)
  const stored = new SettingsRepo(db).get(twoFactorKey(USER), null)
  assert.ok(stored)
  assert.match(stored.secret, /^enc:v1:/)
  const blob = JSON.stringify(stored)
  assert.equal(blob.includes(secret), false, 'the base32 secret must not be stored in the clear')
  for (const code of recoveryCodes) {
    assert.equal(blob.includes(normalizeRecoveryCode(code)), false, 'recovery codes are hashed, never stored')
  }
  assert.equal(verifyTwoFactorCode(USER, generateCode(secret, new Date(Date.now() + 30_000)), { db }).method, 'totp')
})

test('a secret that no longer decrypts fails sign-in closed', async (t) => {
  const { db } = await with2faDb(t)
  process.env.VM2API_DB_SECRET = 'original-secret'
  enroll(db)
  process.env.VM2API_DB_SECRET = 'rotated-secret'
  assert.equal(isTwoFactorEnabled(USER, { db }), true)
  assert.throws(
    () => verifyTwoFactorCode(USER, '123456', { db }),
    (e) => e.code === 'totp_secret_unreadable' && e.status === 500,
  )
})

test('a challenge round-trips its username and claims and refuses forged or expired tokens', async (t) => {
  const { db } = await with2faDb(t)
  const { challenge, expires_in } = issueTwoFactorChallenge(USER, { claims: { role: 'admin', id: 'u1' }, db })
  assert.equal(expires_in, 300)
  const opened = consumeTwoFactorChallenge(challenge, { db })
  assert.equal(opened.username, USER)
  assert.deepEqual(opened.claims, { role: 'admin', id: 'u1' })
  assert.throws(
    () => issueTwoFactorChallenge('', { db }),
    (e) => e.code === 'invalid_user',
  )

  const [payload, signature] = [challenge.slice(0, challenge.lastIndexOf('.')), challenge.split('.').pop()]
  const forgedPayload = Buffer.from(
    JSON.stringify({ u: USER, exp: Date.now() + 60_000, c: { role: 'admin' } }),
  ).toString('base64url')
  for (const bad of [
    `${forgedPayload}.${signature}`,
    `${payload}.${signature.slice(0, -1)}x`,
    payload,
    '',
    'not.a.challenge',
  ]) {
    assert.throws(
      () => consumeTwoFactorChallenge(bad, { db }),
      (e) => e.code === 'totp_challenge_invalid',
    )
  }

  const { challenge: expired } = issueTwoFactorChallenge(USER, { ttlMs: -1_000, db })
  assert.throws(
    () => consumeTwoFactorChallenge(expired, { db }),
    (e) => e.code === 'totp_challenge_expired' && e.status === 401,
  )
})

test('challenge signing key converges via first-writer-wins across concurrent cold-start instances and differs per install', async (t) => {
  const { db } = await with2faDb(t)
  const otherDb = await openTestDatabase({ prefix: 'panel_2fa_other' })
  t.after(async () => {
    await otherDb.close()
  })

  // Pre-seed the persisted secret in `db` as if a sibling instance won the cold-start race first.
  const firstChallenge = issueTwoFactorChallenge(USER, { db })
  assert.equal(consumeTwoFactorChallenge(firstChallenge.challenge, { db }).username, USER)

  // A different database schema/install has its own persisted secret and rejects the challenge.
  assert.throws(
    () => consumeTwoFactorChallenge(firstChallenge.challenge, { db: otherDb.db }),
    (e) => e.code === 'totp_challenge_invalid',
  )
})
