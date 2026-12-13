import test from 'node:test'
import assert from 'node:assert/strict'
import {
  apiKeyTrustsInboundDevice,
  deviceIdTrustOf,
  normalizeDeviceIdTrust,
  requestTrustsInboundDevice,
} from '../../src/lib/core/device-id-trust.mjs'
import {
  matchStoredRefusal,
  refusalAuditIdentity,
  refusalFingerprint,
  refusalGuardPolicy,
  resolveAuditSessionIdentity,
} from '../../src/lib/core/refusal-guard.mjs'
import { commitProtocolBlock, evaluateProtocolIntercept } from '../../src/lib/protocol/intercept-gate.mjs'

const SHARED_DEVICE = 'relay-shared-device-0001'
const SESSION = 'sess-relay-0000001'

const trustedReq = { apiKeyRecord: { id: 'key_direct', device_id_trust: 'trusted' } }
const legacyReq = { apiKeyRecord: { id: 'key_legacy' } }
const relayReq = { apiKeyRecord: { id: 'key_relay', device_id_trust: 'untrusted' } }

function inboundWith(text = 'hello there') {
  return {
    model: 'claude-sonnet-4-6',
    metadata: { user_id: JSON.stringify({ device_id: SHARED_DEVICE, session_id: SESSION, account_uuid: '' }) },
    messages: [{ role: 'user', content: text }],
  }
}

const headers = { 'x-kin-machine-id': 'relay-shared-machine-01' }

test('device_id_trust normalizes and defaults to trusted', () => {
  assert.equal(normalizeDeviceIdTrust('UNTRUSTED'), 'untrusted')
  assert.equal(normalizeDeviceIdTrust(' trusted '), 'trusted')
  assert.equal(normalizeDeviceIdTrust('relay'), null)
  assert.equal(normalizeDeviceIdTrust(''), null)
  assert.equal(deviceIdTrustOf({}), 'trusted')
  assert.equal(deviceIdTrustOf({ device_id_trust: 'bogus' }), 'trusted')
  assert.equal(apiKeyTrustsInboundDevice(null), true)
  assert.equal(requestTrustsInboundDevice(legacyReq), true)
  assert.equal(requestTrustsInboundDevice(trustedReq), true)
  assert.equal(requestTrustsInboundDevice(relayReq), false)
  assert.equal(requestTrustsInboundDevice({}), true)
})

test('relay key identity drops device and machine id but keeps the session', () => {
  const inbound = inboundWith()
  const trusted = refusalAuditIdentity({
    inbound,
    headers,
    principal: 'key:key_direct',
    trustDevice: requestTrustsInboundDevice(trustedReq),
  })
  assert.equal(trusted.deviceId, SHARED_DEVICE)
  assert.equal(trusted.machineId, 'relay-shared-machine-01')
  assert.equal(trusted.sessionId, SESSION)
  assert.equal(trusted.deviceTrusted, undefined)

  const relay = refusalAuditIdentity({
    inbound,
    headers,
    principal: 'key:key_relay',
    trustDevice: requestTrustsInboundDevice(relayReq),
  })
  assert.deepEqual(relay, {
    deviceId: '',
    machineId: '',
    sessionId: SESSION,
    principal: 'key:key_relay',
    deviceTrusted: false,
  })
  // machine id alone (no device id) is not used as a fallback either
  const machineOnly = refusalAuditIdentity({
    inbound: { messages: [{ role: 'user', content: 'x' }] },
    headers,
    trustDevice: false,
  })
  assert.equal(machineOnly.deviceId, '')
  assert.equal(machineOnly.machineId, '')

  // Gemini fallback session derivation keeps the flag and stays device-free
  const resolved = resolveAuditSessionIdentity({ inbound, headers, trustDevice: false })
  assert.equal(resolved.deviceId, '')
  assert.equal(resolved.deviceTrusted, false)
  assert.equal(resolved.sessionId, SESSION)
  assert.equal(resolveAuditSessionIdentity({ inbound, headers, identity: relay }).deviceTrusted, false)
})

test('matchStoredRefusal never matches a device row for a relay key; fingerprints still match', () => {
  const inbound = inboundWith('please refuse me again')
  const devices = new Map([[SHARED_DEVICE, { device_id: SHARED_DEVICE, reason: 'refusal' }]])
  const fp = refusalFingerprint(inbound, inbound)
  const repo = new Map([[fp, { fingerprint: fp, error_message: 'refused' }]])

  const trusted = matchStoredRefusal({ inbound, headers, devices, repo })
  assert.equal(trusted.kind, 'device')
  assert.equal(trusted.deviceId, SHARED_DEVICE)

  const relay = matchStoredRefusal({ inbound, headers, devices, repo, deviceTrusted: false })
  assert.equal(relay.kind, 'exact')
  assert.equal(relay.deviceId, '')
  assert.equal(relay.fingerprint, fp)

  assert.equal(
    matchStoredRefusal({
      inbound: inboundWith('fresh prompt'),
      headers,
      devices,
      repo: new Map(),
      deviceTrusted: false,
    }),
    null,
  )
})

function fakeDeviceStore() {
  const violations = []
  const lookups = []
  return {
    violations,
    lookups,
    findBan(identity) {
      lookups.push(identity)
      return identity.deviceId === SHARED_DEVICE
        ? { device_id: SHARED_DEVICE, subject_kind: 'device', reason: 'refusal', expires_at: null }
        : null
    },
    recordViolation(identity) {
      violations.push(identity)
      return identity.deviceId ? { device_id: identity.deviceId, reason: 'refusal', expires_at: null } : null
    },
    blockSession() {
      return null
    },
  }
}

async function evaluate(req, inbound, devices, repo = new Map()) {
  const policy = refusalGuardPolicy((_key, fallback) => fallback)
  assert.equal(policy.device_block_enabled, true, 'device bans stay on by default')
  const identity = refusalAuditIdentity({
    inbound,
    headers,
    principal: `key:${req.apiKeyRecord.id}`,
    trustDevice: requestTrustsInboundDevice(req),
  })
  const decision = await evaluateProtocolIntercept({
    inbound,
    body: inbound,
    headers,
    identity,
    apiKeyId: req.apiKeyRecord.id,
    policy,
    repo,
    devices,
    requestId: 'req-relay-test',
    mandatoryOnly: true,
  })
  return { decision, policy }
}

test('pre-dispatch: a banned shared device blocks a trusted key but not a relay key', async () => {
  const devices = fakeDeviceStore()
  const inbound = inboundWith('ordinary coding question')

  const trusted = await evaluate(trustedReq, inbound, devices)
  assert.equal(trusted.decision.action, 'block')
  assert.equal(trusted.decision.kind, 'device')

  const relay = await evaluate(relayReq, inbound, devices)
  assert.notEqual(relay.decision.action, 'block')
  assert.equal(devices.lookups.at(-1).deviceId, '')
  assert.equal(devices.lookups.at(-1).sessionId, SESSION)
})

test('stored refusal hit: relay key writes no device ban, trusted key does', async () => {
  const inbound = inboundWith('a prompt that was refused before')
  const fp = refusalFingerprint(inbound, inbound)
  const repo = new Map([[fp, { fingerprint: fp, error_message: 'I cannot help with that.' }]])

  const relayDevices = { ...fakeDeviceStore(), findBan: () => null }
  relayDevices.violations = []
  relayDevices.recordViolation = (identity) => {
    relayDevices.violations.push(identity)
    return null
  }
  const relay = await evaluate(relayReq, inbound, relayDevices, repo)
  assert.equal(relay.decision.action, 'block')
  assert.equal(relay.decision.kind, 'exact', 'refusal fingerprint still blocks')
  commitProtocolBlock(relay.decision, { repo, devices: relayDevices, policy: relay.policy, requestId: 'r1' })
  for (const identity of relayDevices.violations) {
    assert.equal(identity.deviceId, '')
    assert.equal(identity.machineId, '')
    assert.equal(identity.sessionId, SESSION, 'session ban still applies')
  }

  const trustedDevices = { ...fakeDeviceStore(), findBan: () => null }
  trustedDevices.violations = []
  trustedDevices.recordViolation = (identity) => {
    trustedDevices.violations.push(identity)
    return null
  }
  const trusted = await evaluate(trustedReq, inbound, trustedDevices, repo)
  assert.equal(trusted.decision.action, 'block')
  commitProtocolBlock(trusted.decision, { repo, devices: trustedDevices, policy: trusted.policy, requestId: 'r2' })
  assert.equal(trustedDevices.violations.length, 1)
  assert.equal(trustedDevices.violations[0].deviceId, SHARED_DEVICE)
  assert.equal(relayDevices.violations.length, 1, 'relay key still records a session-only violation')
})
