import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { unitCircuit } from '../../src/lib/pool/unit-circuit.mjs'
import { createRoutingRuntime } from '../../src/lib/admin/routing-runtime.mjs'
import { DEFAULT_GEMINI_ROUTING } from '../../src/lib/gemini/routing-config.mjs'

test('default Gemini circuit_failure_threshold is 0 and saving gemini.pool.circuit_* forwards to host without configuring JS unitCircuit', async (t) => {
  assert.equal(DEFAULT_GEMINI_ROUTING.pool.circuit_failure_threshold, 0)
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-circuit-config-'))
  const policies = []
  const runtime = createRoutingRuntime({
    cfg: { paths: { project: root } },
    routingConfigPath: path.join(root, 'routing.json'),
    stickyRouter: { reloadConfig() {} },
    accountQuota: {
      reloadConfig() {},
      applyTierConcurrency: () => ({}),
      applyTierRpm: () => ({}),
      repo: { list: () => [] },
    },
    routingConfig: { pool: { circuit_failure_threshold: 3, circuit_open_ms: 30_000 } },
    callGeminiHost: async (action, body) => {
      policies.push({ action, pool: body.policy.pool })
      return { shards_updated: 1, shards_total: 1 }
    },
  })
  const saved = { ...unitCircuit }
  const env = 'gemini:env-config'
  t.after(() => {
    unitCircuit.failureThreshold = saved.failureThreshold
    unitCircuit.openMs = saved.openMs
    unitCircuit.reset(env)
    fs.rmSync(root, { recursive: true, force: true })
  })
  const t0 = Date.now()

  await runtime.persistRoutingPatch({ pool: { circuit_failure_threshold: 3, circuit_open_ms: 30_000 } })
  await runtime.persistRoutingPatch({ gemini: { pool: { circuit_failure_threshold: 1, circuit_open_ms: 5_000 } } })
  assert.deepEqual(
    policies.map((p) => [p.action, p.pool.circuit_failure_threshold, p.pool.circuit_open_ms]),
    [['apply-policy', 1, 5_000]],
  )
  // Gemini no longer registers a per-prefix JS unitCircuit scope; Rust cooldown owns Gemini health.
  assert.equal(unitCircuit.view(env, t0).threshold, 3)
  unitCircuit.recordFailure(env, t0)
  assert.equal(unitCircuit.inspect(env, t0).ok, true)

  // Retired Claude pool.circuit_* fields are stripped on save and never reconfigure JS unitCircuit.
  const patchRes = await runtime.persistRoutingPatch({ pool: { circuit_failure_threshold: 1 } })
  assert.equal('circuit_failure_threshold' in (patchRes.routing?.pool || {}), false)
  assert.equal(unitCircuit.view(env, t0).threshold, 3)
  unitCircuit.recordFailure(env, t0)
  assert.equal(unitCircuit.inspect(env, t0).ok, true)
})
