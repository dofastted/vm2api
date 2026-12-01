import { test } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  reconcileFingerprint,
  applyOfficialFingerprintToVm,
  discardLeftoverClaudeJson,
  readOfficialCcIdentity,
  OFFICIAL_IDENTITY_SOURCE,
} from '../../src/lib/identity/official-fingerprint.mjs'

test('official machineID replaces slot-generated device_id', () => {
  const machine = 'aa'.repeat(32)
  const user = 'bb'.repeat(32)
  const next = reconcileFingerprint(
    { device_id: 'slot-uuid', machine_id: 'guest-os', session_id: 'sess' },
    { machine_id: machine, user_id: user },
  )
  assert.equal(next.device_id, machine)
  assert.equal(next.official_machine_id, machine)
  assert.equal(next.official_user_id, user)
  assert.equal(next.identity_source, OFFICIAL_IDENTITY_SOURCE)
  assert.equal(next.guest_machine_id, 'guest-os')
  assert.equal(next.machine_id, undefined)
  assert.equal(next.session_id, 'sess')
})

test('applyOfficialFingerprintToVm keeps both Claude identity files', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-fp-'))
  const home = path.join(root, 'cli-home')
  fs.mkdirSync(path.join(home, '.claude'), { recursive: true })
  const machine = 'cc'.repeat(32)
  const user = 'dd'.repeat(32)
  fs.writeFileSync(
    path.join(home, '.claude.json'),
    JSON.stringify({
      machineID: machine,
      userID: user,
      oauthAccount: { accountUuid: 'acc-1' },
    }),
  )
  fs.writeFileSync(
    path.join(home, '.claude', '.claude.json'),
    JSON.stringify({
      machineID: 'leftover-mid',
      userID: 'leftover-uid',
    }),
  )
  const vmPath = path.join(root, 'vm-30.json')
  fs.writeFileSync(
    vmPath,
    JSON.stringify({
      id: 'vm-30',
      fingerprint: { device_id: 'slot-uuid', official_machine_id: 'old-mid' },
    }),
  )
  fs.writeFileSync(
    path.join(home, '.claude', 'kin-identity.json'),
    JSON.stringify({
      device_id: 'slot-uuid',
      account_uuid: 'acc-1',
    }),
  )
  const result = applyOfficialFingerprintToVm(vmPath, home)
  assert.equal(result.wrote, true)
  assert.equal(result.replaced_device, true)
  assert.equal(result.leftover.removed, false)
  assert.equal(result.leftover.conflict, true)
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  assert.equal(vm.fingerprint.device_id, machine)
  assert.equal(vm.fingerprint.official_user_id, user)
  assert.equal(vm.fingerprint.identity_source, OFFICIAL_IDENTITY_SOURCE)
  assert.equal(fs.existsSync(path.join(home, '.claude', '.claude.json')), true)
  const ident = JSON.parse(fs.readFileSync(path.join(home, '.claude', 'kin-identity.json'), 'utf8'))
  assert.equal(ident.device_id, machine)
  fs.rmSync(root, { recursive: true, force: true })
})

test('init reads CLAUDE_CONFIG_DIR identity without deleting its source', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-fp-nested-'))
  const home = path.join(root, 'cli-home')
  const nested = path.join(home, '.claude', '.claude.json')
  const vmPath = path.join(root, 'vm-01.json')
  try {
    fs.mkdirSync(path.dirname(nested), { recursive: true })
    fs.writeFileSync(nested, JSON.stringify({ machineID: 'official-machine', userID: 'official-user' }))
    fs.writeFileSync(vmPath, JSON.stringify({ id: 'vm-01', fingerprint: { device_id: 'slot-machine' } }))
    const applied = applyOfficialFingerprintToVm(vmPath, home)
    assert.equal(applied.official, true)
    assert.equal(readOfficialCcIdentity(home).machine_id, 'official-machine')
    assert.equal(JSON.parse(fs.readFileSync(vmPath, 'utf8')).fingerprint.device_id, 'official-machine')
    assert.equal(JSON.parse(fs.readFileSync(nested, 'utf8')).userID, 'official-user')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('discardLeftoverClaudeJson is a no-op when missing', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-fp-miss-'))
  assert.deepEqual(discardLeftoverClaudeJson(root), { removed: false, conflict: false })
  fs.rmSync(root, { recursive: true, force: true })
})

test('applyOfficialFingerprintToVm preserves 3-OS machine_profile device_id and machine_id (F1)', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-fp-mp-'))
  const home = path.join(root, 'cli-home')
  fs.mkdirSync(path.join(home, '.claude'), { recursive: true })
  const mpDeviceId = '11'.repeat(32)
  const mpMachineId = '22'.repeat(32)
  const physicalGuestMachineId = '33'.repeat(16)
  fs.writeFileSync(
    path.join(home, '.claude.json'),
    JSON.stringify({
      userID: mpDeviceId,
      machineID: mpMachineId,
      oauthAccount: { accountUuid: 'acc-mp-1' },
    }),
  )
  fs.writeFileSync(
    path.join(home, '.claude', 'kin-identity.json'),
    JSON.stringify({
      device_id: mpMachineId,
      account_uuid: 'acc-mp-1',
    }),
  )
  const vmPath = path.join(root, 'vm-mp.json')
  fs.writeFileSync(
    vmPath,
    JSON.stringify({
      id: 'vm-mp',
      machine_profile: {
        schema: 'slot-machine-profile/1',
        os_family: 'darwin',
        device_id: mpDeviceId,
        machine_id: mpMachineId,
      },
      fingerprint: {
        device_id: mpDeviceId,
        machine_id: mpMachineId,
        guest_machine_id: physicalGuestMachineId,
        official_machine_id: mpMachineId,
      },
    }),
  )
  try {
    const res = applyOfficialFingerprintToVm(vmPath, home)
    assert.equal(res.wrote, true)
    const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
    assert.equal(vm.fingerprint.device_id, mpDeviceId)
    assert.equal(vm.fingerprint.machine_id, mpMachineId)
    assert.equal(vm.fingerprint.guest_machine_id, physicalGuestMachineId)
    assert.equal(vm.fingerprint.official_machine_id, undefined)
    const ident = JSON.parse(fs.readFileSync(path.join(home, '.claude', 'kin-identity.json'), 'utf8'))
    assert.equal(ident.device_id, mpDeviceId)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})
