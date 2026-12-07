import assert from 'node:assert/strict'
import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { createSchedulerRuntime } from '../../src/lib/scheduler/scheduler-runtime.mjs'

function fixture(t) {
  const binPath = [
    process.env.KIN_SCHEDULER_BIN,
    path.resolve('bin/kin-scheduler'),
    path.resolve('scheduler/target/release/kin-scheduler'),
    path.resolve('scheduler/target/debug/kin-scheduler'),
  ].find((file) => file && fs.existsSync(file))
  assert.ok(binPath, 'build kin-scheduler or set KIN_SCHEDULER_BIN')
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'claude-quota-'))
  const vms = ['a', 'b'].map((id) => ({
    id: `vm-${id}`,
    owner_user_id: `tenant-${id}`,
    status: 'running',
    schedulable: true,
    policy: { maxConcurrency: 12 },
    claude: { account_uuid: `account-${id}`, account_tier: 'pro' },
  }))
  const reset = new Date(Date.now() + 3_600_000).toISOString()
  const accounts = vms.map((vm) => ({
    account_id: vm.claude.account_uuid,
    vm_id: vm.id,
    unified: {
      '5h': {
        utilization: 1,
        reset: '2026-11-23T12:00:00Z',
        status: 'rejected',
      },
      headers: { '5h': { utilization: 0.1, reset, status: 'allowed' } },
    },
  }))
  const runtime = createSchedulerRuntime({
    getDb: () => null,
    getVms: () => vms,
    getRoutingConfig: () => ({
      quota: { block_on_5h: false, block_on_7d: false },
    }),
    accountQuota: { snapshot: () => ({ accounts }) },
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath,
      dataDir: tmp,
      socketPath: path.join(tmp, 's.sock'),
      tokenPath: path.join(tmp, 's.token'),
      capFile: path.join(tmp, 's.cap.json'),
    },
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    fs.rmSync(tmp, { recursive: true, force: true })
  })
  const key = {
    id: 'test-key',
    user_id: 'tenant-a',
    group_type: 'anthropic',
    allowed_vms: ['vm-a', 'vm-b'],
  }
  const params = () => ({
    apiKeyKind: 'managed',
    apiKeyRecord: key,
    ownerScope: { type: 'user', userId: 'tenant-a' },
    model: 'claude-haiku-4-5',
    protocol: 'anthropic',
    nodeTypes: ['claude_vm'],
    sessionId: crypto.randomUUID(),
    noQueue: true,
  })
  const acquire = async (args = params()) => {
    const lease = await runtime.acquireNode(args)
    assert.equal(lease.selected_node.node_key, 'claude_vm:vm-a')
    await runtime.releaseLease(lease.lease_id, 'ok')
  }
  return { runtime, vms, accounts, key, params, acquire }
}

test('real scheduler: stale official quota must not strand a tenant while an admin diagnostic succeeds', async (t) => {
  const { runtime, params, acquire } = fixture(t)
  await runtime.start({ waitMs: 5_000, startLoops: false })
  await runtime.pushTelemetryNow()
  await acquire({
    ...params(),
    apiKeyKind: 'master',
    apiKeyRecord: null,
    ownerScope: { type: 'any' },
    isAdminDiagnostic: true,
    pinNodeKey: 'claude_vm:vm-a',
  })
  t.diagnostic('admin diagnostic pin succeeded')
  const explained = await runtime.explainDispatch(params())
  assert.equal(
    explained.ok,
    true,
    JSON.stringify(explained.explain.excluded.filter((entry) => entry.node === 'claude_vm:vm-a')),
  )
  await acquire()
})

test('real scheduler: disabled quota admits above 95%, enabled VM limits, ownership and Key scope still hold', async (t) => {
  const { runtime, vms, accounts, key, params, acquire } = fixture(t)
  for (const account of accounts) {
    account.unified['5h'].utilization = 0.97
    account.unified.headers['5h'].utilization = 0.97
  }
  await runtime.start({ waitMs: 5_000, startLoops: false })
  await runtime.pushTelemetryNow()
  await acquire()
  vms[0].policy.quota = { block_on_5h: true, limit_5h: 0.8 }
  await runtime.pushTelemetryNow()
  await assert.rejects(runtime.acquireNode(params()), {
    code: 'pool_exhausted',
  })
  const explained = await runtime.explainDispatch(params())
  assert.ok(explained.explain.excluded.some((e) => e.node === 'claude_vm:vm-a' && e.reason === 'quota_exhausted'))
  accounts[0].unified.headers['5h'].utilization = 0.2
  await runtime.pushTelemetryNow()
  await acquire()
  vms[0].schedulable = false
  await runtime.pushTelemetryNow()
  await assert.rejects(runtime.acquireNode(params()), {
    code: 'pool_exhausted',
  })
  vms[0].schedulable = true
  await runtime.pushTelemetryNow()
  key.allowed_vms = ['vm-b']
  await assert.rejects(runtime.acquireNode(params()), {
    code: 'pool_exhausted',
  })
})

test('real scheduler: draining band soft-sinks new sessions, blocks new seats past limit in overshoot, and keeps seated sessions uncapped (#3138 / #2791)', async (t) => {
  const binPath = [
    process.env.KIN_SCHEDULER_BIN,
    path.resolve('bin/kin-scheduler'),
    path.resolve('scheduler/target/release/kin-scheduler'),
    path.resolve('scheduler/target/debug/kin-scheduler'),
  ].find((file) => file && fs.existsSync(file))
  assert.ok(binPath, 'build kin-scheduler or set KIN_SCHEDULER_BIN')
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'claude-drain-'))
  const vms = ['a', 'b'].map((id) => ({
    id: `vm-${id}`,
    owner_user_id: 'tenant-a',
    status: 'running',
    schedulable: true,
    policy: { maxConcurrency: 4 },
    claude: { account_uuid: `account-${id}`, account_tier: 'pro' },
  }))
  const reset = new Date(Date.now() + 3_600_000).toISOString()
  const accounts = [
    {
      account_id: 'account-a',
      vm_id: 'vm-a',
      unified: {
        headers: { '5h': { utilization: 0.5, reset, status: 'allowed' } },
      },
    },
    {
      account_id: 'account-b',
      vm_id: 'vm-b',
      unified: {
        headers: { '5h': { utilization: 0.2, reset, status: 'allowed' } },
      },
    },
  ]
  const runtime = createSchedulerRuntime({
    getDb: () => null,
    getVms: () => vms,
    getRoutingConfig: () => ({
      quota: {
        block_on_5h: true,
        block_on_7d: true,
        critical_band: 0.05,
        gate_overshoot: 0.05,
        exhaustion_guard: false,
      },
      tiers: {
        pro: { limit_5h: 0.8, limit_7d: 0.8, max_concurrency: 4 },
      },
    }),
    accountQuota: { snapshot: () => ({ accounts }) },
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath,
      dataDir: tmp,
      socketPath: path.join(tmp, 's.sock'),
      tokenPath: path.join(tmp, 's.token'),
      capFile: path.join(tmp, 's.cap.json'),
    },
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    fs.rmSync(tmp, { recursive: true, force: true })
  })

  const key = {
    id: 'drain-key',
    user_id: 'tenant-a',
    group_type: 'anthropic',
    allowed_vms: ['vm-a'],
  }
  const mkParams = (sessionId = crypto.randomUUID()) => ({
    apiKeyKind: 'managed',
    apiKeyRecord: key,
    ownerScope: { type: 'user', userId: 'tenant-a' },
    model: 'claude-haiku-4-5',
    protocol: 'anthropic',
    nodeTypes: ['claude_vm'],
    sessionId,
    noQueue: true,
  })

  await runtime.start({ waitMs: 5_000, startLoops: false })
  await runtime.pushTelemetryNow()

  // Seed a committed seated session on vm-a while vm-a is open (50%).
  const seatedSid = crypto.randomUUID()
  const seeded = await runtime.acquireNode(mkParams(seatedSid))
  assert.equal(seeded.selected_node.node_key, 'claude_vm:vm-a')
  await runtime.commitLease(seeded.lease_id)
  await runtime.releaseLease(seeded.lease_id, 'ok')

  // Enter pre-gate draining band [75%, 80%) on vm-a (78%):
  // - New unbound session prefers open vm-b (20%) over draining vm-a
  // - When only vm-a is allowed, concurrent requests are NOT capped to single-flight (#3138)
  key.allowed_vms = ['vm-a', 'vm-b']
  accounts[0].unified.headers['5h'].utilization = 0.78
  await runtime.pushTelemetryNow()
  const openLease = await runtime.acquireNode(mkParams())
  assert.equal(openLease.selected_node.node_key, 'claude_vm:vm-b')
  await runtime.releaseLease(openLease.lease_id, 'ok')

  key.allowed_vms = ['vm-a']
  const c1 = await runtime.acquireNode(mkParams())
  const c2 = await runtime.acquireNode(mkParams())
  assert.equal(c1.selected_node.node_key, 'claude_vm:vm-a')
  assert.equal(c2.selected_node.node_key, 'claude_vm:vm-a')
  await runtime.releaseLease(c1.lease_id, 'ok')
  await runtime.releaseLease(c2.lease_id, 'ok')

  // Enter overshoot band [80%, 85%) on vm-a (82%):
  // - New sessions are blocked from opening on vm-a (`new_session_blocked`)
  // - Seated session keeps running on vm-a up to 85%
  accounts[0].unified.headers['5h'].utilization = 0.82
  await runtime.pushTelemetryNow()
  await assert.rejects(runtime.acquireNode(mkParams()), {
    code: 'pool_exhausted',
  })
  const explainedOvershoot = await runtime.explainDispatch(mkParams())
  assert.ok(
    explainedOvershoot.explain.excluded.some((e) => e.node === 'claude_vm:vm-a' && e.reason === 'new_session_blocked'),
  )
  const seatedCont = await runtime.acquireNode(mkParams(seatedSid))
  assert.equal(seatedCont.selected_node.node_key, 'claude_vm:vm-a')
  await runtime.releaseLease(seatedCont.lease_id, 'ok')
})

test('real scheduler: honors Web limit=100% above 85% and applies per-slot quota_override via syncConfigNow', async (t) => {
  const binPath = [
    process.env.KIN_SCHEDULER_BIN,
    path.resolve('bin/kin-scheduler'),
    path.resolve('scheduler/target/release/kin-scheduler'),
    path.resolve('scheduler/target/debug/kin-scheduler'),
  ].find((file) => file && fs.existsSync(file))
  assert.ok(binPath, 'build kin-scheduler or set KIN_SCHEDULER_BIN')
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'claude-web-cfg-'))
  const vms = [
    {
      id: 'vm-hi',
      owner_user_id: 'tenant-a',
      status: 'running',
      schedulable: true,
      policy: { maxConcurrency: 4, priority: 10 },
      claude: { account_uuid: 'account-hi', account_tier: 'pro' },
    },
    {
      id: 'vm-lo',
      owner_user_id: 'tenant-a',
      status: 'running',
      schedulable: true,
      policy: { maxConcurrency: 4, priority: 3 },
      claude: { account_uuid: 'account-lo', account_tier: 'pro' },
    },
  ]
  const reset = new Date(Date.now() + 3_600_000).toISOString()
  const accounts = [
    {
      account_id: 'account-hi',
      vm_id: 'vm-hi',
      unified: {
        headers: {
          '5h': { utilization: 0.86, reset, status: 'allowed' },
          '7d': { utilization: 0.91, reset, status: 'allowed' },
        },
      },
    },
    {
      account_id: 'account-lo',
      vm_id: 'vm-lo',
      unified: {
        headers: {
          '5h': { utilization: 0.1, reset, status: 'allowed' },
          '7d': { utilization: 0.1, reset, status: 'allowed' },
        },
      },
    },
  ]
  const runtime = createSchedulerRuntime({
    getDb: () => null,
    getVms: () => vms,
    getRoutingConfig: () => ({
      quota: {
        block_on_5h: true,
        block_on_7d: true,
        critical_band: 0.05,
        gate_overshoot: 0,
        exhaustion_guard: true,
        exhaustion_guard_new_session: 0.99,
        exhaustion_guard_stop: 1,
      },
      tiers: {
        default: { limit_5h: 1, limit_7d: 1, max_concurrency: 4 },
        pro: { limit_5h: 1, limit_7d: 1, max_concurrency: 4 },
        max: { limit_5h: 1, limit_7d: 1, max_concurrency: 8 },
      },
    }),
    accountQuota: { snapshot: () => ({ accounts }) },
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath,
      dataDir: tmp,
      socketPath: path.join(tmp, 's.sock'),
      tokenPath: path.join(tmp, 's.token'),
      capFile: path.join(tmp, 's.cap.json'),
    },
  })
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    fs.rmSync(tmp, { recursive: true, force: true })
  })

  const key = {
    id: 'web-cfg-key',
    user_id: 'tenant-a',
    group_type: 'anthropic',
    allowed_vms: ['vm-hi', 'vm-lo'],
  }
  const mkParams = () => ({
    apiKeyKind: 'managed',
    apiKeyRecord: key,
    ownerScope: { type: 'user', userId: 'tenant-a' },
    model: 'claude-sonnet-4-6',
    protocol: 'anthropic',
    nodeTypes: ['claude_vm'],
    sessionId: crypto.randomUUID(),
    noQueue: true,
  })

  await runtime.start({ waitMs: 5_000, startLoops: false })
  await runtime.pushTelemetryNow()

  // 86% 5h / 91% 7d must remain unrestricted when Web limit=100%, critical_band=5% (drain line 95%).
  const lease1 = await runtime.acquireNode(mkParams())
  assert.equal(lease1.selected_node.node_key, 'claude_vm:vm-hi')
  assert.equal(lease1.explain.order[0].sub_bucket, 0)
  await runtime.releaseLease(lease1.lease_id, 'ok')

  // Crossing 95% enters configured draining band and sinks below vm-lo.
  accounts[0].unified.headers['7d'].utilization = 0.96
  await runtime.pushTelemetryNow()
  const lease2 = await runtime.acquireNode(mkParams())
  assert.equal(lease2.selected_node.node_key, 'claude_vm:vm-lo')
  await runtime.releaseLease(lease2.lease_id, 'ok')

  // Per-slot override applied via syncConfigNow alone (without telemetry push) takes effect immediately.
  vms[0].policy.quota = { block_on_7d: false }
  await runtime.syncConfigNow('panel_vm_quota_override')
  const lease3 = await runtime.acquireNode(mkParams())
  assert.equal(lease3.selected_node.node_key, 'claude_vm:vm-hi')
  assert.equal(lease3.explain.order[0].sub_bucket, 0)
  await runtime.releaseLease(lease3.lease_id, 'ok')
})
