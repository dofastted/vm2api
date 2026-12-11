import assert from 'node:assert/strict'
import test from 'node:test'
import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { geminiEnvModelAllowlists } from '../../src/lib/gemini/model-catalog.mjs'
import { createSchedulerRuntime } from '../../src/lib/scheduler/scheduler-runtime.mjs'

const HYDROGEN = [
  'gemini-4-hydrogen-low',
  'gemini-4-hydrogen-medium',
  'gemini-4-hydrogen-high',
  'gemini-4-hydrogen-xhigh',
]
const NEON = ['gemini-4-neon-low', 'gemini-4-neon-medium', 'gemini-4-neon-high', 'gemini-4-neon-xhigh']
const CARBON = ['gemini-4-carbon-low', 'gemini-4-carbon-medium', 'gemini-4-carbon-high']
const CLAUDE_3P = ['claude-opus-5-5-low', 'claude-opus-5-5-high']
const IMAGE = 'gemini-3.1-flash-image'

test('only an environment missing a Google model another one serves gets an allowlist', () => {
  const lists = geminiEnvModelAllowlists([
    { id: 'full', models: [...HYDROGEN, ...NEON, ...CARBON, ...CLAUDE_3P, IMAGE] },
    { id: 'starter', models: [...HYDROGEN, IMAGE] },
    { id: 'disabled', models: [...HYDROGEN, 'gemini-4-neon-disabled', 'gemini-4-carbon-disabled'] },
    { id: 'no-3p', models: [...HYDROGEN, ...NEON, ...CARBON, IMAGE] },
    { id: 'unknown', models: [] },
    { id: 'from-account', account: { models: [...HYDROGEN] } },
  ])
  assert.equal(lists.has('full'), false)
  // Third-party (Antigravity Claude) gaps alone never restrict a node.
  assert.equal(lists.has('no-3p'), false)
  // No catalog yet: stays a wildcard.
  assert.equal(lists.has('unknown'), false)
  const starter = new Set(lists.get('starter'))
  for (const id of [...HYDROGEN, 'gemini-4-hydrogen', IMAGE, 'nano-banana-2']) assert.ok(starter.has(id), id)
  for (const id of ['gemini-4-neon', 'gemini-4-neon-high', 'gemini-4-carbon']) assert.equal(starter.has(id), false, id)
  const disabled = new Set(lists.get('disabled'))
  assert.ok(disabled.has('gemini-4-hydrogen'))
  // A blocked slug must not stay in the list: kin-scheduler matches allowlists by prefix, so
  // `gemini-4-neon-disabled` would admit `gemini-4-neon`.
  for (const id of disabled) assert.equal(/-disabled$|^tab_/.test(id), false, id)
  assert.equal(disabled.has('gemini-4-neon'), false)
  assert.ok(lists.get('from-account').includes('gemini-4-hydrogen'))
})

test('no allowlists when every environment serves the same Google models', () => {
  const lists = geminiEnvModelAllowlists([
    { id: 'a', models: [...HYDROGEN, ...NEON] },
    { id: 'b', models: [...NEON, ...HYDROGEN, ...CLAUDE_3P] },
  ])
  assert.equal(lists.size, 0)
})

// The Rust gateway acquires Gemini nodes straight from kin-scheduler, without the control plane's
// per-request catalog prefilter (`geminiEnvServesModelLocal` in buildAcquireRequest), so the gate
// must live in the scheduler's own node config / telemetry. Drive kin-scheduler with raw requests.
test('real kin-scheduler never places neon/carbon on a hydrogen-only account; telemetry tracks catalog changes', async (t) => {
  if (!process.env.KIN_SCHEDULER_BIN) {
    t.skip('KIN_SCHEDULER_BIN not set')
    return
  }
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-env-allowlist-'))
  const env = (id, models) => ({
    id,
    enabled: true,
    healthy: true,
    schedulable: true,
    proxy_ready: true,
    license_ok: true,
    models,
    account: {},
  })
  let envs = [
    env('starter', [...HYDROGEN, 'gemini-4-neon-disabled', 'gemini-4-carbon-disabled', 'tab_flash_lite_preview']),
    env('full', [...HYDROGEN, ...NEON, ...CARBON, ...CLAUDE_3P]),
  ]
  const runtime = createSchedulerRuntime({
    getDb: () => null,
    getVms: () => [],
    getRoutingConfig: () => ({}),
    geminiScheduler: { listEnvironments: () => envs },
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: process.env.KIN_SCHEDULER_BIN,
      dataDir: dir,
      socketPath: path.join(dir, 'scheduler.sock'),
      tokenPath: path.join(dir, 'token'),
      capFile: path.join(dir, 'cap.json'),
    },
  })
  try {
    await runtime.start({ waitMs: 5000, startLoops: false })
    await runtime.pushTelemetryNow()
    // Capture one request shape from the control plane, then replay it raw like the Rust gateway.
    const client = runtime.client
    const original = client.acquire.bind(client)
    let template = null
    client.acquire = (req, opts) => {
      template = JSON.parse(JSON.stringify(req))
      return original(req, opts)
    }
    const warm = await runtime.acquireNode({
      originPoolId: '__virtual_gemini__',
      apiKeyKind: 'master',
      ownerScope: { type: 'platform' },
      nodeTypes: ['gemini_env'],
      model: 'gemini-4-hydrogen',
      modelFamily: 'gemini',
      protocol: 'google.gemini',
      noQueue: true,
      sessionId: crypto.randomUUID(),
    })
    await runtime.releaseLease(warm.lease_id, 'ok')
    client.acquire = original
    assert.ok(template)
    const raw = (model, excludeNodes = []) =>
      original({
        ...template,
        request_id: `t_${crypto.randomUUID()}`,
        session_id: crypto.randomUUID(),
        model,
        no_queue: true,
        exclude_nodes: excludeNodes,
      })
    const expectNode = async (model, expected, excludeNodes = []) => {
      const lease = await raw(model, excludeNodes)
      assert.equal(lease.selected_node.node_id, expected, model)
      await runtime.releaseLease(lease.lease_id, 'ok')
    }
    const noFull = ['gemini_env:full']
    for (const model of ['gemini-4-neon', 'gemini-4-neon-high', 'gemini-4-carbon-high', 'gemini-4-carbon']) {
      for (let i = 0; i < 4; i += 1) await expectNode(model, 'full')
      await assert.rejects(raw(model, noFull), (error) => error.code === 'pool_exhausted', model)
    }
    await expectNode('gemini-4-hydrogen-high', 'starter', noFull)
    await expectNode('gemini-4-hydrogen', 'starter', noFull)
    // The complete account stays a wildcard: names the catalog does not spell still route to it.
    await expectNode('anti-claude-opus-5-5-high', 'full')
    // Catalog grows: once the control plane resyncs (as gemini_env_discovery does) the gate lifts.
    envs = [env('starter', [...HYDROGEN, ...NEON, ...CARBON]), envs[1]]
    await runtime.pushTelemetryNow()
    await runtime.syncConfigNow('test_catalog_grew')
    await expectNode('gemini-4-neon', 'starter', noFull)
    // Catalog shrinks: telemetry alone, without a config resync, closes the gate again.
    envs = [env('starter', [...HYDROGEN, 'gemini-4-neon-disabled']), envs[1]]
    await runtime.pushTelemetryNow()
    await assert.rejects(raw('gemini-4-neon', noFull), (error) => error.code === 'pool_exhausted')
    await expectNode('gemini-4-hydrogen', 'starter', noFull)
  } finally {
    await runtime.shutdown({ drain: false, stopProcess: true })
    fs.rmSync(dir, { recursive: true, force: true })
  }
})
