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
      '5h': { utilization: 1, reset: '2026-11-23T12:00:00Z', status: 'rejected' },
      headers: { '5h': { utilization: 0.1, reset, status: 'allowed' } },
    },
  }))
  const runtime = createSchedulerRuntime({
    getDb: () => null,
    getVms: () => vms,
    getRoutingConfig: () => ({ quota: { block_on_5h: false, block_on_7d: false } }),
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
  const key = { id: 'test-key', user_id: 'tenant-a', group_type: 'anthropic', allowed_vms: ['vm-a', 'vm-b'] }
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
  await assert.rejects(runtime.acquireNode(params()), { code: 'pool_exhausted' })
  const explained = await runtime.explainDispatch(params())
  assert.ok(explained.explain.excluded.some((e) => e.node === 'claude_vm:vm-a' && e.detail === 'quota_5h_safety'))
  accounts[0].unified.headers['5h'].utilization = 0.2
  await runtime.pushTelemetryNow()
  await acquire()
  vms[0].schedulable = false
  await runtime.pushTelemetryNow()
  await assert.rejects(runtime.acquireNode(params()), { code: 'pool_exhausted' })
  vms[0].schedulable = true
  await runtime.pushTelemetryNow()
  key.allowed_vms = ['vm-b']
  await assert.rejects(runtime.acquireNode(params()), { code: 'pool_exhausted' })
})
