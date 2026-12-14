import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { preheatWindowStateForVm } from '../../src/lib/admin/vm-test-preheat-window.mjs'
import { evaluateOpenAIQuotaGate } from '../../src/lib/pool/openai-quota-policy.mjs'
import { persistVmQuotaOverride } from '../../src/lib/vm/vm-registry.mjs'

function tmpProject() {
  return fs.mkdtempSync(path.join(os.tmpdir(), 'kin-pool-policy-'))
}

function seed(root, id, policy = {}) {
  const dir = path.join(root, 'vms')
  fs.mkdirSync(dir, { recursive: true })
  fs.writeFileSync(
    path.join(dir, `${id}.json`),
    JSON.stringify({ id, name: id, status: 'stopped', schedulable: false, policy }),
  )
}

function policyOf(root, id) {
  return JSON.parse(fs.readFileSync(path.join(root, 'vms', `${id}.json`), 'utf8')).policy || {}
}

function handler(project, body, extra = {}) {
  const response = {}
  const handlePanel = createPanelHandler({
    cfg: { paths: { project }, vm: { id: null } },
    requireAuth(req) {
      req.apiKeyKind = 'master'
      req.panelRole = 'admin'
      return true
    },
    json(_res, status, payload) {
      response.status = status
      response.body = payload
      return true
    },
    readBody: async () => body,
    proxyPool: { unbindVm() {} },
    ...extra,
  })
  return { handlePanel, response }
}

const patchVm = (handlePanel, id = 'vm-01') =>
  handlePanel({ method: 'PATCH' }, {}, new URL(`http://localhost/api/panel/vms/${id}`))

const poolPolicy = (handlePanel) =>
  handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/pool-policy'))

test('Claude family PATCH validates both fields before writing and independently inherits live pool defaults', async (t) => {
  const root = tmpProject()
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  seed(root, 'vm-01')
  const routingConfig = { pool: { max_primary_sessions: 5, max_subagents_per_session: 3 } }
  async function patch(body) {
    const { handlePanel, response } = handler(root, body, { routingConfig })
    await patchVm(handlePanel)
    return response
  }
  const empty = await patch({})
  assert.equal(empty.status, 400)
  assert.equal(
    empty.body.error.message,
    'max_concurrency, max_rpm, max_sessions, session_slots, quota_override, allowed_models, auth_scheme, inference_engine, persona_preset, prompt_mask_override, dataplane, crag_kernel_version, schedule_level, active_hours, timezone, weight, name, subscription_expires_at, machine.memory or timezone_follow_proxy required',
  )
  for (const [key, bad] of [
    ['max_primary_sessions', 0],
    ['max_primary_sessions', 21],
    ['max_subagents_per_session', -1],
    ['max_subagents_per_session', 2.5],
    ['max_subagents_per_session', '3'],
  ]) {
    const response = await patch({ max_primary_sessions: 1, max_subagents_per_session: 1, [key]: bad })
    assert.equal(response.status, 400)
    assert.equal(response.body.error.code, 'invalid_scheduling_value')
    assert.deepEqual(policyOf(root, 'vm-01'), {})
  }
  const pinned = await patch({ max_primary_sessions: 20, max_subagents_per_session: 0 })
  assert.equal(pinned.status, 200)
  const vm = pinned.body.data.vm
  assert.equal(vm.max_primary_sessions, 20)
  assert.equal(vm.max_subagents_per_session, 0)
  assert.equal(vm.max_subagents_per_session_override, true)
  assert.equal(vm.scheduling_inherited.max_primary_sessions, 5)
  assert.equal(vm.scheduling_inherited.max_subagents_per_session, 3)
  const cleared = (await patch({ max_primary_sessions: null })).body.data.vm
  assert.equal(cleared.max_primary_sessions, 5)
  assert.equal(cleared.max_primary_sessions_override, false)
  assert.equal(cleared.max_subagents_per_session_override, true)
  routingConfig.pool.max_subagents_per_session = null
  assert.equal((await patch({ max_subagents_per_session: null })).body.data.vm.max_subagents_per_session, null)
  assert.equal(policyOf(root, 'vm-01').maxSubagentsPerSessionOverride, false)
})

test('Codex PATCH applies only window ratios, rejects mixed overrides atomically and clears to live defaults', async (t) => {
  const root = tmpProject()
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const id = 'vm-codex'
  fs.mkdirSync(path.join(root, 'vms'))
  fs.writeFileSync(
    path.join(root, 'vms', id + '.json'),
    JSON.stringify({ id, platform: 'openai', family: 'codex', codex: {}, status: 'stopped', policy: {} }),
  )
  const quota = { limit_5h: 0.95, limit_7d: 0.9 }
  async function patch(override) {
    const { handlePanel, response } = handler(
      root,
      { quota_override: override },
      {
        routingConfig: { codex: { quota } },
        applyVmQuotaOverride: (vmId, value) => persistVmQuotaOverride(root, vmId, value),
      },
    )
    await patchVm(handlePanel, id)
    return response
  }
  const pinned = await patch({ limit_5h: 0.8 })
  assert.equal(pinned.status, 200)
  const vm = pinned.body.data.vm
  assert.deepEqual(vm.quota_override, { limit_5h: 0.8 })
  assert.deepEqual(vm.openai_quota_inherited, quota)
  assert.equal(vm.openai_quota_policy.limit_5h, 0.8)
  assert.equal(vm.openai_quota_policy.limit_7d, 0.9)
  for (const forbidden of [{ daily_session_limit: 5 }, { block_on_7d: false }, { weekly_split: true }]) {
    const rejected = await patch({ limit_7d: 0.7, ...forbidden })
    assert.equal(rejected.status, 400)
    assert.equal(rejected.body.error.code, 'gpt_quota_override_forbidden')
    assert.deepEqual(policyOf(root, id).quota, { limit_5h: 0.8 })
  }
  quota.limit_5h = 0.85
  const cleared = await patch(null)
  assert.equal(cleared.status, 200)
  assert.equal(cleared.body.data.vm.quota_override, null)
  assert.equal(cleared.body.data.vm.openai_quota_policy.limit_5h, 0.85)
})

test('Codex quota checks use each slot window independently and ignore invalid stored limits', () => {
  const quota = { limit_5h: 0.95, limit_7d: 0.9 }
  const vm = { utilization_5h: 0.8, utilization_7d: 0.85 }
  assert.equal(evaluateOpenAIQuotaGate(vm, quota).limited, false)
  vm.policy = { quota: { limit_5h: 0.8 } }
  assert.equal(evaluateOpenAIQuotaGate(vm, quota).window, '5h')
  vm.policy.quota = { limit_7d: 0.7, block_on_7d: false }
  assert.equal(evaluateOpenAIQuotaGate(vm, quota).window, '7d')
  vm.policy.quota = null
  assert.equal(evaluateOpenAIQuotaGate(vm, quota).limited, false)
  assert.equal(evaluateOpenAIQuotaGate({ ...vm, quota_override: { limit_5h: 0.2 } }, quota).limited, false)
})

test('Codex preheat honors a weekly slot limit after the five-hour window expires', () => {
  const now = Date.UTC(2026, 0, 1)
  const vm = {
    id: 'vm-codex',
    platform: 'openai',
    policy: { quota: { limit_7d: 0.5 } },
    codex: {
      has_access: true,
      extra: {
        codex_primary_window_minutes: 10080,
        codex_primary_used_percent: 60,
        codex_primary_reset_at: new Date(now + 86400000).toISOString(),
        codex_secondary_window_minutes: 300,
        codex_secondary_used_percent: 100,
        codex_secondary_reset_at: new Date(now - 1000).toISOString(),
      },
    },
  }
  const opts = { now, routingConfig: { codex: { quota: { limit_7d: 0.9 } } } }
  assert.equal(preheatWindowStateForVm(vm, opts).reason, 'quota_7d_local')
  delete vm.policy.quota
  assert.equal(preheatWindowStateForVm(vm, opts).windowLive, false)
})

test('PATCH weight pins the Codex slot weight', async () => {
  const root = tmpProject()
  try {
    seed(root, 'vm-01')
    const { handlePanel, response } = handler(root, { weight: 7 })
    await patchVm(handlePanel)
    assert.equal(response.status, 200, JSON.stringify(response.body).slice(0, 400))
    assert.equal(policyOf(root, 'vm-01').weight, 7)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('PATCH weight null drops back to the default 10', async () => {
  const root = tmpProject()
  try {
    seed(root, 'vm-01', { weight: 9 })
    const { handlePanel, response } = handler(root, { weight: null })
    await patchVm(handlePanel)
    assert.equal(response.status, 200, JSON.stringify(response.body).slice(0, 400))
    assert.equal(policyOf(root, 'vm-01').weight, 10)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('PATCH weight rejects out-of-range and non-integer values without writing', async () => {
  const root = tmpProject()
  try {
    for (const weight of [0, 101, 2.5, '7']) {
      seed(root, 'vm-01')
      const { handlePanel, response } = handler(root, { weight })
      await patchVm(handlePanel)
      assert.equal(response.status, 400, `weight=${weight}`)
      assert.equal(response.body.error.code, 'invalid_scheduling_value', `weight=${weight}`)
      assert.equal(policyOf(root, 'vm-01').weight, undefined, `weight=${weight}`)
    }
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('pool-policy batches weight and schedule_level over explicit ids', async () => {
  const root = tmpProject()
  try {
    seed(root, 'vm-01')
    seed(root, 'vm-02')
    const { handlePanel, response } = handler(root, {
      ids: ['vm-01', 'vm-02', 'vm-99'],
      weight: 4,
      schedule_level: 3,
    })
    await poolPolicy(handlePanel)
    assert.equal(response.status, 200, JSON.stringify(response.body).slice(0, 400))
    const report = response.body.data
    assert.equal(report.updated, 2)
    assert.deepEqual(report.missing, ['vm-99'])
    assert.deepEqual(report.failed, [])
    assert.deepEqual(report.items.map((item) => [item.id, item.weight, item.schedule_level]).sort(), [
      ['vm-01', 4, 3],
      ['vm-02', 4, 3],
    ])
    assert.equal(policyOf(root, 'vm-01').weight, 4)
    assert.equal(policyOf(root, 'vm-02').priority, 3)
    assert.equal(policyOf(root, 'vm-02').weight, 4)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('pool-policy all=true unpins every slot', async () => {
  const root = tmpProject()
  try {
    seed(root, 'vm-01', { weight: 9, priority: 5 })
    seed(root, 'vm-02', { weight: 2, priority: 1 })
    const { handlePanel, response } = handler(root, { all: true, weight: null, schedule_level: 'auto' })
    await poolPolicy(handlePanel)
    assert.equal(response.status, 200, JSON.stringify(response.body).slice(0, 400))
    assert.equal(response.body.data.updated, 2)
    for (const id of ['vm-01', 'vm-02']) {
      assert.equal(policyOf(root, id).weight, 10, id)
      assert.equal(policyOf(root, id).priority, undefined, id)
    }
    assert.deepEqual([...new Set(response.body.data.items.map((item) => item.schedule_level))], ['auto'])
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('pool-policy pushes concurrency pins through the shared scheduling helpers', async () => {
  const root = tmpProject()
  try {
    seed(root, 'vm-01')
    const calls = []
    const { handlePanel, response } = handler(
      root,
      { all: true, max_concurrency: 5 },
      {
        applyVmConcurrency: (...args) => calls.push(['concurrency', ...args]),
        applyVmRpm: (...args) => calls.push(['rpm', ...args]),
        inheritVmScheduling: (...args) => calls.push(['inherit', ...args]),
      },
    )
    await poolPolicy(handlePanel)
    assert.equal(response.status, 200, JSON.stringify(response.body).slice(0, 400))
    assert.deepEqual(calls, [['concurrency', 'vm-01', 5, { override: true }]])
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('pool-policy needs ids or all, and at least one policy field', async () => {
  const root = tmpProject()
  try {
    seed(root, 'vm-01')
    const noTargets = handler(root, { weight: 2 })
    await poolPolicy(noTargets.handlePanel)
    assert.equal(noTargets.response.status, 400)
    assert.match(noTargets.response.body.error.message, /ids or all required/)

    const noFields = handler(root, { all: true })
    await poolPolicy(noFields.handlePanel)
    assert.equal(noFields.response.status, 400)
    assert.match(noFields.response.body.error.message, /weight, schedule_level/)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('pool-policy rejects an invalid weight and never writes', async () => {
  const root = tmpProject()
  try {
    seed(root, 'vm-01', { weight: 3 })
    const { handlePanel, response } = handler(root, { all: true, weight: 500 })
    await poolPolicy(handlePanel)
    assert.equal(response.status, 400)
    assert.equal(response.body.error.code, 'invalid_weight')
    assert.equal(policyOf(root, 'vm-01').weight, 3)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})
