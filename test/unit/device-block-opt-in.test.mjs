// Device block is opt-in. Relays put many end users behind one device id, so a
// device ban locks out everyone behind it: a usage profile never turns it on,
// a missing setting reads as off, and a stored device row is ignored while off.
import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

import { applyUsageProfile, riskPatchForProfile } from '../../src/lib/admin/usage-profile.mjs'
import {
  REFUSAL_DEVICE_BLOCK_SETTING,
  matchStoredRefusal,
  refusalGuardPolicy,
} from '../../src/lib/core/refusal-guard.mjs'

function memorySettings(seed = {}) {
  const bag = { ...seed }
  return {
    bag,
    get: (key, fallback) => (Object.hasOwn(bag, key) ? bag[key] : fallback),
    set: (key, value) => {
      bag[key] = value
      return value
    },
  }
}

const DEVICE = 'device-aaaabbbbcccc'

function requestFrom(device) {
  return {
    model: 'claude-sonnet-4-6',
    system: 'You are a coding assistant.',
    messages: [{ role: 'user', content: 'an unrelated question' }],
    metadata: { user_id: { device_id: device, session_id: 'sess-3' } },
  }
}

test('no usage profile carries the device block switch', () => {
  for (const mode of ['relay', 'personal']) {
    assert.equal(Object.hasOwn(riskPatchForProfile(mode).refusal, 'device_block_enabled'), false, mode)
  }
})

test('applying a profile never turns the device block on and leaves an explicit value alone', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-profile-device-'))
  const distillFile = path.join(dir, 'distill-rules.json')
  const persistRouting = () => ({ ok: true })
  try {
    for (const mode of ['relay', 'personal', 'relay']) {
      const missing = memorySettings()
      await applyUsageProfile({ mode, persistRouting, settings: missing, distillFile })
      assert.equal(Object.hasOwn(missing.bag, REFUSAL_DEVICE_BLOCK_SETTING), false, `${mode}: not written`)
      assert.equal(refusalGuardPolicy(missing.get).device_block_enabled, false, `${mode}: missing reads off`)
      // The rest of the relay profile still applies.
      assert.equal(refusalGuardPolicy(missing.get).enabled, mode === 'relay')

      const off = memorySettings({ [REFUSAL_DEVICE_BLOCK_SETTING]: false })
      await applyUsageProfile({ mode, persistRouting, settings: off, distillFile })
      assert.equal(off.bag[REFUSAL_DEVICE_BLOCK_SETTING], false, `${mode}: stays off`)
      assert.equal(refusalGuardPolicy(off.get).device_block_enabled, false)

      const on = memorySettings({ [REFUSAL_DEVICE_BLOCK_SETTING]: true })
      await applyUsageProfile({ mode, persistRouting, settings: on, distillFile })
      assert.equal(on.bag[REFUSAL_DEVICE_BLOCK_SETTING], true, `${mode}: explicit opt-in kept`)
    }
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('only an explicit true turns the device block on', () => {
  assert.equal(refusalGuardPolicy().device_block_enabled, false)
  for (const value of [null, false, 0, '0', 'false', '', 'yes', {}]) {
    const read = (key, fallback) => (key === REFUSAL_DEVICE_BLOCK_SETTING ? value : fallback)
    assert.equal(refusalGuardPolicy(read).device_block_enabled, false, `${JSON.stringify(value)} reads off`)
  }
  for (const value of [true, 1, '1', 'true']) {
    const read = (key, fallback) => (key === REFUSAL_DEVICE_BLOCK_SETTING ? value : fallback)
    assert.equal(refusalGuardPolicy(read).device_block_enabled, true, `${JSON.stringify(value)} reads on`)
  }
})

test('a stored device ban does not match while the device block is off', () => {
  const devices = { get: (id) => (id === DEVICE ? { device_id: DEVICE, reason: 'refusal_guard' } : null) }
  const repo = { get: () => null }
  const body = requestFrom(DEVICE)
  // Default parameter and the default policy both ignore the device row.
  assert.equal(matchStoredRefusal({ inbound: body, body, repo, devices, similarityEnabled: false }), null)
  assert.equal(
    matchStoredRefusal({
      inbound: body,
      body,
      repo,
      devices,
      similarityEnabled: false,
      deviceBlockEnabled: refusalGuardPolicy().device_block_enabled,
    }),
    null,
  )
  const hit = matchStoredRefusal({
    inbound: body,
    body,
    repo,
    devices,
    similarityEnabled: false,
    deviceBlockEnabled: true,
  })
  assert.equal(hit?.kind, 'device')
})
