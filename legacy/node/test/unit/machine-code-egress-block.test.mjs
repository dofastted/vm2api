import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  payloadContainsMachineCode,
  redeemCragDeviceVoucher,
  verifyCragRegistration,
} from '../../src/lib/vm/crag-license.mjs'

test('payloadContainsMachineCode catches raw CRAGM1, field names, base64url, base64, and hex copies', () => {
  const challenge = JSON.stringify({
    version: 1,
    product: 'crag-v2',
    vm_id: 'vm-01',
    machine_id_hash: 'a'.repeat(64),
    device_public_key: 'b'.repeat(43),
  })
  const b64url = Buffer.from(challenge).toString('base64url')
  const b64std = Buffer.from(challenge).toString('base64')
  const hexCopy = Buffer.from(`CRAGM1.${b64url}`).toString('hex')

  assert.equal(payloadContainsMachineCode({ machine_code: 'x' }), true)
  assert.equal(payloadContainsMachineCode({ machineCode: 'x' }), true)
  assert.equal(payloadContainsMachineCode({ nested: [{ val: `CRAGM1.${b64url}` }] }), true)
  assert.equal(payloadContainsMachineCode({ opaque: b64url }), true)
  assert.equal(payloadContainsMachineCode({ opaque: b64std }), true)
  assert.equal(payloadContainsMachineCode({ opaque: hexCopy }), true)
  assert.equal(payloadContainsMachineCode({ machine_id_hash: '0'.repeat(64) }), true)
  assert.equal(payloadContainsMachineCode({ device_public_key: 'x' }), true)
  assert.equal(payloadContainsMachineCode({ host_id: 'host-1', redemption_code: 'CRAGR1.test' }), false)
})

test('redeemCragDeviceVoucher fails closed before side effects with zero outbound HTTP calls', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2-mc-block-'))
  let fetchCalls = 0
  const mockFetch = async () => {
    fetchCalls++
    throw new Error('must not be called')
  }
  try {
    await assert.rejects(
      () =>
        redeemCragDeviceVoucher(
          dir,
          { id: 'vm-01', runtime: { type: 'docker' } },
          `CRAGR1.${'A'.repeat(43)}`,
          { fetchImpl: mockFetch },
        ),
      { code: 'machine_code_upload_disabled', status: 403 },
    )
    assert.equal(fetchCalls, 0)
    // Verify no device key or registration directory side effects were created
    assert.equal(fs.existsSync(path.join(dir, 'vms', 'vm-01')), false)
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('local license verification remains strict and does not bypass authorization', () => {
  assert.throws(
    () =>
      verifyCragRegistration('CRAGL1.not-a-valid-token', {
        device: { vm_id: 'vm-01', machine_id_hash: 'a'.repeat(64), public_key: 'b'.repeat(43), private_key: 'c'.repeat(43) },
        publicKey: Buffer.alloc(32),
        keyId: '0'.repeat(64),
      }),
    { code: 'license_invalid', status: 403 },
  )
})
