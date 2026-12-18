import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { diagnoseSlotServices } from '../../src/lib/vm/slot-recovery.mjs'
import { kernelFaults, rustKernelNeedsRestart } from '../../src/lib/transport/rust-kernel-client.mjs'
import { FailoverRunner, vmTimeoutTracker } from '../../src/lib/pool/failover-runner.mjs'
import { createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'

const SOCKS = { id: 'px-a', host: '203.0.113.7', port: 1080, url: 'socks5://u:p@203.0.113.7:1080' }

function project(vms) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'slot-recovery-test-'))
  fs.mkdirSync(path.join(root, 'vms'))
  for (const vm of vms) fs.writeFileSync(path.join(root, 'vms', `${vm.id}.json`), JSON.stringify(vm))
  return root
}

function healthyProbes(over = {}) {
  return {
    container: async () => ({ exists: true, running: true, status: 'running' }),
    rustHealth: async () => ({ ok: true, healthy: true, ready_slots: 20, closed_slots: 0, cli_pid: 42 }),
    codexHealth: async () => ({ ok: true }),
    localEgress: () => ({ ok: true }),
    socksEgress: () => ({ ok: true }),
    remoteEgress: async () => ({ exists: true, running: true }),
    cluster: () => null,
    ...over,
  }
}

test('rustKernelNeedsRestart: restarts when all slots are closed (ready_slots=0 and closed_slots>0)', () => {
  assert.equal(
    rustKernelNeedsRestart({ ok: true, healthy: true, ready_slots: 0, closed_slots: 20, cli_pid: 100 }),
    true,
    'all slots closed must trigger restart',
  )
  assert.equal(
    rustKernelNeedsRestart({ ok: true, healthy: true, ready_slots: 19, closed_slots: 1, cli_pid: 100 }),
    false,
    'partial closed slots with remaining ready slots does not restart container directly',
  )
  assert.equal(
    rustKernelNeedsRestart({ ok: true, healthy: false, ready_slots: 19, closed_slots: 1, cli_pid: 100 }),
    true,
    'healthy=false always restarts',
  )
})

test('diagnosis: reports warn (kernel_degraded) when some slots are closed', async () => {
  const vm = { id: 'vm-deg', status: 'running', claude: { has_access: true, has_refresh: true }, proxy: SOCKS }
  const root = project([vm])
  try {
    const d = await diagnoseSlotServices(vm, {
      projectRoot: root,
      probes: healthyProbes({
        rustHealth: async () => ({
          ok: true,
          healthy: true,
          ready_slots: 19,
          closed_slots: 1,
          cli_pid: 42,
        }),
      }),
    })
    const kernelCheck = d.checks.find((c) => c.id === 'kernel')
    assert.equal(kernelCheck.status, 'warn')
    assert.equal(kernelCheck.code, 'kernel_degraded')
    assert.match(kernelCheck.message, /1 个异常闭合槽位/)
    assert.equal(d.ok, true, 'warn alone does not fail the overall check')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('diagnosis: reports error (kernel_slots_closed) when all slots are closed', async () => {
  const vm = { id: 'vm-closed', status: 'running', claude: { has_access: true, has_refresh: true }, proxy: SOCKS }
  const root = project([vm])
  try {
    const d = await diagnoseSlotServices(vm, {
      projectRoot: root,
      probes: healthyProbes({
        rustHealth: async () => ({
          ok: true,
          healthy: true,
          ready_slots: 0,
          closed_slots: 20,
          cli_pid: 42,
        }),
      }),
    })
    const kernelCheck = d.checks.find((c) => c.id === 'kernel')
    assert.equal(kernelCheck.status, 'error')
    assert.equal(kernelCheck.code, 'kernel_slots_closed')
    assert.match(kernelCheck.message, /所有会话槽均已闭合/)
    assert.equal(d.ok, false)
    assert.equal(d.first_failure, 'kernel')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('diagnosis separates a working TLS kernel from SSH-only checks', async (t) => {
  const vm = {
    id: 'vm-direct',
    node_id: 'node-a',
    status: 'running',
    claude: { has_access: true, has_refresh: true },
    proxy: SOCKS,
  }
  const root = project([vm])
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const d = await diagnoseSlotServices(vm, {
    projectRoot: root,
    probes: healthyProbes({
      cluster: () => ({
        slotBridgeStatus: () => ({
          data_path: 'direct',
          link: { state: 'backoff' },
          bridge: { alive: true },
          relays: { kernel: { alive: true }, worker: { alive: true } },
        }),
      }),
      container: async () => assert.fail('SSH container probe must not run'),
      remoteEgress: async () => assert.fail('SSH egress probe must not run'),
    }),
  })
  const checks = Object.fromEntries(d.checks.map((entry) => [entry.id, entry]))
  assert.equal(d.ok, true)
  assert.equal(checks.node_link.status, 'warn')
  assert.equal(checks.container.code, 'container_unverified')
  assert.equal(checks.egress.code, 'egress_unverified')
  assert.equal(checks.kernel.status, 'ok')
})

test('vmTimeoutTracker and FailoverRunner: 3 consecutive silent timeouts mark kernel fault', () => {
  const vmId = 'vm-stall-test'
  kernelFaults.delete(vmId)
  vmTimeoutTracker.reset(vmId)

  const runner = new FailoverRunner({
    scheduler: { unitCircuit: { recordFailure() {}, recordSuccess() {}, releaseProbe() {} } },
  })

  const selected = { vmId, accountId: 'acc-1' }
  const timeoutResult = {
    ok: false,
    status: 504,
    upstream_status: 504,
    error: { message: 'job idle timeout: no CLI frame for 180s' },
    ttft_ms: null,
  }
  const policy = { reason: 'provider_timeout' }

  // Attempt 1: timeout
  runner.noteUnitHealth(selected, policy, timeoutResult)
  assert.equal(kernelFaults.has(vmId), false)

  // Attempt 2: timeout
  runner.noteUnitHealth(selected, policy, timeoutResult)
  assert.equal(kernelFaults.has(vmId), false)

  // Attempt 3: timeout -> trips circuit, marks kernel fault
  runner.noteUnitHealth(selected, policy, timeoutResult)
  assert.equal(kernelFaults.has(vmId), true)
  assert.match(kernelFaults.get(vmId), /consecutive_timeouts/)

  // Success on VM resets the tracker and allows recovery
  vmTimeoutTracker.reset(vmId)
  kernelFaults.delete(vmId)
})

test('vmTimeoutTracker: success resets consecutive timeout counter', () => {
  const vmId = 'vm-success-reset'
  vmTimeoutTracker.reset(vmId)
  kernelFaults.delete(vmId)

  const runner = new FailoverRunner({
    scheduler: { unitCircuit: { recordFailure() {}, recordSuccess() {}, releaseProbe() {} } },
  })
  const selected = { vmId, accountId: 'acc-1' }
  const timeoutResult = {
    ok: false,
    status: 504,
    upstream_status: 504,
    error: { message: 'job idle timeout' },
    ttft_ms: null,
  }
  const policy = { reason: 'provider_timeout' }

  // 2 timeouts
  runner.noteUnitHealth(selected, policy, timeoutResult)
  runner.noteUnitHealth(selected, policy, timeoutResult)
  assert.equal(vmTimeoutTracker.counts.get(vmId)?.count, 2)

  // 1 success
  const successResult = {
    ok: true,
    terminalState: 'verified',
    sawMessageStop: true,
    type: 'message',
    role: 'assistant',
    content: [{ type: 'text', text: 'hello' }],
  }
  runner.noteUnitHealth(selected, {}, successResult)
  assert.equal(vmTimeoutTracker.counts.has(vmId), false)
  assert.equal(kernelFaults.has(vmId), false)
})

for (const repairable of [true, false]) {
  const label = repairable
    ? 'retries after removing unpaired MCP history'
    : 'returns the original 400 on a no-op repair'
  test(`#4183: FailoverRunner ${label}`, async () => {
    const model = 'claude-opus-5-5'
    const mcpUse = { type: 'mcp_tool_use', id: 'call_valid', name: 'webReader', server_name: 'web_reader', input: {} }
    const mcpPair = [
      mcpUse,
      { type: 'mcp_tool_result', tool_use_id: mcpUse.id, content: [{ type: 'text', text: 'found' }] },
    ]
    const malformed = [
      { ...mcpUse, id: 'call_missing' },
      {
        type: 'web_fetch_tool_result',
        tool_use_id: 'call_missing',
        content: { type: 'web_fetch_tool_result_error', error_code: 'unavailable' },
      },
      { ...mcpUse, id: 'call_isolated' },
    ]
    const requestBody = {
      model,
      mcp_servers: [{ type: 'url', name: 'web_reader', url: 'https://example.com' }],
      messages: [
        { role: 'user', content: 'first' },
        { role: 'assistant', content: repairable ? [...mcpPair, ...malformed] : mcpPair },
        { role: 'user', content: 'next' },
      ],
    }
    const errorBody = {
      type: 'error',
      error: {
        type: 'invalid_request_error',
        message:
          'messages.1: `mcp_tool_use` with id `call_missing` was found without a corresponding `mcp_tool_result` block',
      },
    }
    const runner = new FailoverRunner({
      scheduler: {},
      schedulerRuntime: createMockSchedulerRuntime({ nodes: ['claude_vm:vm-mcp-repair'] }),
    })
    const attempts = []
    const result = await runner.run({
      requestId: 'req-mcp-pair',
      model,
      canonicalBody: requestBody,
      callAttempt: async ({ body, candidate }) => {
        attempts.push({ content: body.messages[1].content, vmId: candidate.vmId })
        if (attempts.length === 1 || !repairable || body.messages[1].content.length !== mcpPair.length) {
          return { ok: false, status: 400, body: errorBody }
        }
        return {
          ok: true,
          status: 200,
          committed: true,
          terminalState: 'verified',
          sawMessageStop: true,
          body: { type: 'message', role: 'assistant', content: [{ type: 'text', text: 'done' }] },
        }
      },
    })
    if (repairable) {
      assert.equal(result.status, 200)
      assert.deepEqual(attempts, [
        { content: [...mcpPair, ...malformed], vmId: 'vm-mcp-repair' },
        { content: mcpPair, vmId: 'vm-mcp-repair' },
      ])
      return
    }
    assert.equal(result.status, 400)
    assert.equal(result.body, errorBody)
    assert.deepEqual(attempts, [{ content: mcpPair, vmId: 'vm-mcp-repair' }])
    assert.equal(result.policy.reason, 'tool_pair_repairable')
  })
}
