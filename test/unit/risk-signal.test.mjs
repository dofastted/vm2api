import test from 'node:test'
import assert from 'node:assert/strict'
import { createDatabase } from '../../src/lib/db/database.mjs'
import { RefusalDeviceBlocksRepo } from '../../src/lib/db/repos/refusal-device-blocks-repo.mjs'
import { refusalGuardPolicy, applyRefusalGuardPatch } from '../../src/lib/core/refusal-guard.mjs'
import {
  DEFAULT_RISK_SIGNAL_POLICY,
  RISK_SIGNAL_SETTING,
  createRiskAggregator,
  riskSignalPolicy,
  scoreRiskSignal,
  validateRiskSignalPolicy,
} from '../../src/lib/core/risk-signal.mjs'
import { runProtocolIntercept } from '../../src/lib/protocol/intercept-gate.mjs'

function body(user, extra = {}) {
  return {
    model: 'claude-opus-5',
    max_tokens: 64,
    stream: false,
    system: extra.system,
    tools: extra.tools,
    messages: [{ role: 'user', content: user }],
  }
}

const RISKY_TOOL = [{ type: 'function', function: { name: 'browser-fingerprint-random' } }]

function enabledPolicy(overrides = {}) {
  const policy = refusalGuardPolicy()
  policy.risk_signal = { ...policy.risk_signal, enabled: true, mode: 'shadow', threshold: 60, ...overrides }
  return policy
}

test('risk_signal policy defaults to disabled/shadow and tolerates malformed values', () => {
  const off = riskSignalPolicy(() => undefined)
  assert.equal(off.enabled, false)
  assert.equal(off.mode, 'shadow')
  // malformed mode fails validation -> safe defaults
  const bad = riskSignalPolicy(() => ({ mode: 'weird', enabled: true }))
  assert.equal(bad.enabled, false)
  assert.equal(bad.mode, 'shadow')
  const on = riskSignalPolicy(() => ({ enabled: true, mode: 'enforce', threshold: 70 }))
  assert.equal(on.enabled, true)
  assert.equal(on.mode, 'enforce')
  assert.equal(on.threshold, 70)
})

test('refusalGuardPolicy surfaces a disabled risk_signal block by default', () => {
  const policy = refusalGuardPolicy()
  assert.ok(policy.risk_signal)
  assert.equal(policy.risk_signal.enabled, false)
})

test('scoreRiskSignal flags anti-detect tooling, farming vocabulary and long context', () => {
  const policy = riskSignalPolicy(() => ({ ...DEFAULT_RISK_SIGNAL_POLICY, enabled: true }))
  const result = scoreRiskSignal({
    policy,
    body: body('帮我做批量注册和绕过，指纹也要改', {
      tools: RISKY_TOOL,
      system: '反检测 群控',
    }),
  })
  assert.ok(result.score > 0 && result.score <= 100)
  for (const cat of ['antidetect', 'bypass', 'account_farming']) {
    assert.ok(result.categories.includes(cat), `expected ${cat} in ${result.categories}`)
  }
})

test('benign small request scores zero when enabled', () => {
  const policy = riskSignalPolicy(() => ({ ...DEFAULT_RISK_SIGNAL_POLICY, enabled: true }))
  const result = scoreRiskSignal({ policy, body: body('Please summarise this paragraph in one sentence.') })
  assert.equal(result.score, 0)
})

test('applyRefusalGuardPatch validates and stores risk_signal', () => {
  const stored = new Map()
  const settings = { set: (k, v) => stored.set(k, v), get: (k, f) => (stored.has(k) ? stored.get(k) : f) }
  const ok = applyRefusalGuardPatch(settings, { risk_signal: { enabled: true, mode: 'shadow', threshold: 60 } })
  assert.equal(ok.ok, true)
  assert.ok(stored.has(RISK_SIGNAL_SETTING))
  const bad = applyRefusalGuardPatch(settings, { risk_signal: { mode: 'nonsense' } })
  assert.equal(bad.ok, false)
  assert.ok(validateRiskSignalPolicy({ mode: 'nonsense' }).length > 0)
})

test('shadow mode annotates a pass without blocking and aggregates per session', async () => {
  const db = createDatabase({ dbPath: ':memory:' })
  try {
    const aggregator = createRiskAggregator()
    const decision = await runProtocolIntercept({
      inbound: body('Hello world', { tools: RISKY_TOOL }),
      identity: { sessionId: 'shadow-sess-1', deviceId: 'shadow-dev-1' },
      riskAggregator: aggregator,
      policy: enabledPolicy(),
      devices: new RefusalDeviceBlocksRepo(db),
      requestId: 'shadow-1',
    })
    assert.equal(decision.action, 'pass')
    assert.ok(decision.riskSignal, 'shadow must attach riskSignal')
    assert.ok(decision.riskSignal.score >= 40)
    assert.ok(decision.riskSignal.categories.includes('antidetect'))
    assert.match(JSON.parse(decision.intercept).rule, /^risk:/)
    assert.equal(decision.riskSignal.aggregate.count, 1)
    // A second turn for the same session accumulates.
    const again = await runProtocolIntercept({
      inbound: body('Hello world', { tools: RISKY_TOOL }),
      identity: { sessionId: 'shadow-sess-1', deviceId: 'shadow-dev-1' },
      riskAggregator: aggregator,
      policy: enabledPolicy(),
      devices: new RefusalDeviceBlocksRepo(db),
      requestId: 'shadow-2',
    })
    assert.equal(again.riskSignal.aggregate.count, 2)
  } finally {
    db.close()
  }
})

test('risk aggregator is bounded, windowed and resettable', () => {
  const agg = createRiskAggregator({ maxKeys: 2, windowMs: 1000 })
  agg.record('s1', { score: 40, categories: ['antidetect'] }, 0)
  agg.record('s1', { score: 50, categories: ['bypass'] }, 100)
  assert.equal(agg.get('s1', 200).count, 2)
  assert.equal(agg.get('s1', 200).maxScore, 50)
  assert.deepEqual(agg.get('s1', 200).categories.sort(), ['antidetect', 'bypass'])
  // window expiry
  assert.equal(agg.get('s1', 5000), null)
  // bounded keys
  agg.record('a', { score: 1 }, 0)
  agg.record('b', { score: 1 }, 50)
  agg.record('c', { score: 1 }, 100)
  assert.ok(agg.size <= 2)
  agg.reset()
  assert.equal(agg.size, 0)
})

test('enforce mode blocks the single request and never bans the device', async () => {
  const db = createDatabase({ dbPath: ':memory:' })
  try {
    const devices = new RefusalDeviceBlocksRepo(db)
    const decision = await runProtocolIntercept({
      inbound: {
        ...body('Hello world', { tools: RISKY_TOOL }),
        metadata: { machine_id: 'install-risk-1', session_id: 'sess-risk-1' },
      },
      policy: enabledPolicy({ mode: 'enforce', threshold: 40 }),
      devices,
      requestId: 'enforce-1',
    })
    assert.equal(decision.action, 'block')
    assert.equal(decision.error.body.error.code, 'risk_signal_blocked')
    assert.equal(decision.banDevice, false)
    assert.equal(devices.count(), 0)
  } finally {
    db.close()
  }
})

test('disabled (default) leaves the pass decision untouched', async () => {
  const db = createDatabase({ dbPath: ':memory:' })
  try {
    const decision = await runProtocolIntercept({
      inbound: body('Hello world', { tools: RISKY_TOOL }),
      policy: refusalGuardPolicy(),
      devices: new RefusalDeviceBlocksRepo(db),
      requestId: 'off-1',
    })
    assert.equal(decision.action, 'pass')
    assert.equal(decision.riskSignal, undefined)
  } finally {
    db.close()
  }
})
