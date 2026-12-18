import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { SocketRelay } from '../../src/lib/cluster/socket-relay.mjs'
import { kernelFaults } from '../../src/lib/transport/rust-kernel-client.mjs'
import {
  createSlotBridgeHealer,
  diagnoseSlotServices,
  powerOnSlot,
  recoverSlot,
  reviveDownSlots,
} from '../../src/lib/vm/slot-recovery.mjs'
import {
  DEFAULT_DEAD_SLOT_REAP_CONFIG,
  applyAutoStopPending,
  buildAutoStopCancelled,
  clearPendingAutoStop,
  createDeadSlotReaper,
  deathLifecycleStatusOf,
  isAccountBannedReason,
  isTerminalAccountDeathReason,
  normalizeDeadSlotReapConfig,
  normalizeDeathReason,
  summarizeAutoStop,
} from '../../src/lib/vm/dead-slot-reaper.mjs'
import { createGeminiSlotPrefs } from '../../src/lib/gemini/slot-prefs.mjs'

const SOCKS = { id: 'px-a', host: '203.0.113.7', port: 1080, url: 'socks5://u:p@203.0.113.7:1080' }
const CRED = { has_access: true, has_refresh: true }
const quiet = { warn() {}, log() {} }

function project(vms) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'slot-recovery-'))
  fs.mkdirSync(path.join(root, 'vms'))
  for (const vm of vms) fs.writeFileSync(path.join(root, 'vms', `${vm.id}.json`), JSON.stringify(vm))
  return root
}

function healthyProbes(over = {}) {
  return {
    container: async () => ({ exists: true, running: true, status: 'running' }),
    rustHealth: async () => ({ ok: true, healthy: true, ready_slots: 3, cli_pid: 42 }),
    codexHealth: async () => ({ ok: true }),
    localEgress: () => ({ ok: true }),
    socksEgress: () => ({ ok: true }),
    remoteEgress: async () => ({ exists: true, running: true }),
    cluster: () => null,
    ...over,
  }
}

test('diagnosis names each broken service with its own code, in dependency order', async () => {
  const vm = { id: 'vm-d1', status: 'running', claude: CRED, proxy: SOCKS }
  const root = project([vm])
  kernelFaults.set(vm.id, 'kernel unhealthy after 3 container restarts: cli restarts spent')
  try {
    const d = await diagnoseSlotServices(vm, {
      projectRoot: root,
      internal: true,
      probes: healthyProbes({
        socksEgress: () => ({ ok: false, reason: 'not_running' }),
        container: async () => ({ exists: true, running: false, status: 'exited', exit_code: 137, oom_killed: true }),
        rustHealth: async () => ({ ok: true, healthy: false, unhealthy_reason: 'cli restarts spent' }),
      }),
    })
    assert.deepEqual(
      d.checks.map((c) => c.id),
      ['record', 'credential', 'egress', 'container', 'kernel', 'watchdog', 'schedule'],
    )
    const by = Object.fromEntries(d.checks.map((c) => [c.id, c]))
    assert.equal(d.ok, false)
    assert.equal(d.first_failure, 'egress')
    assert.equal(d.placement, 'local')
    assert.equal(by.egress.code, 'egress_down')
    assert.equal(by.container.code, 'container_stopped')
    assert.equal(by.container.detail.exit_code, 137)
    assert.match(by.container.message, /内存不足/)
    assert.equal(by.kernel.code, 'kernel_unhealthy')
    assert.match(by.kernel.message, /cli restarts spent/)
    assert.equal(by.watchdog.code, 'kernel_faulted')
  } finally {
    kernelFaults.delete(vm.id)
  }
})

test('diagnosis separates a missing credential from a dead kernel and busy from stalled', async () => {
  const bare = { id: 'vm-d2', status: 'running', proxy: SOCKS }
  const live = { id: 'vm-d3', status: 'running', claude: CRED, proxy: SOCKS }
  const root = project([bare, live])
  const down = healthyProbes({ rustHealth: async () => null })
  const noCred = await diagnoseSlotServices(bare, { projectRoot: root, probes: down })
  const kernelOf = (d) => d.checks.find((c) => c.id === 'kernel')
  assert.equal(noCred.first_failure, 'credential')
  assert.equal(noCred.checks[1].code, 'no_credential')
  assert.equal(kernelOf(noCred).status, 'skip', 'no credential: the kernel is down by design')
  assert.equal(kernelOf(await diagnoseSlotServices(live, { projectRoot: root, probes: down })).code, 'kernel_down')

  const busy = healthyProbes({ rustHealth: async () => ({ ok: true, healthy: true, ready_slots: 0, cli_pid: 9 }) })
  const busyKernel = kernelOf(await diagnoseSlotServices(live, { projectRoot: root, probes: busy }))
  assert.equal(busyKernel.status, 'warn')
  assert.equal(busyKernel.code, 'kernel_busy')
  const stalled = healthyProbes({ rustHealth: async () => ({ ok: true, healthy: true, ready_slots: 0, cli_pid: 0 }) })
  assert.equal(kernelOf(await diagnoseSlotServices(live, { projectRoot: root, probes: stalled })).code, 'kernel_no_cli')

  const healthy = await diagnoseSlotServices(live, { projectRoot: root, probes: healthyProbes() })
  assert.equal(healthy.ok, true)
  assert.equal(healthy.first_failure, null)
})

test('diagnosis reports an expired refresh-failed credential as such', async () => {
  const now = Math.floor(Date.now() / 1000)
  const vm = {
    id: 'vm-d4',
    status: 'running',
    schedulable: true,
    claude: { has_access: true, has_refresh: true, expires_at: now - 6 * 3600, refresh_error: 'worker_output_invalid' },
    proxy: SOCKS,
  }
  const root = project([vm])
  const d = await diagnoseSlotServices(vm, { projectRoot: root, probes: healthyProbes() })
  assert.equal(d.ok, false)
  assert.equal(d.first_failure, 'credential')
  assert.equal(d.checks[1].code, 'credential_refresh_failed')
})

test('Codex kernel: idle only when nothing listens and no child is tracked; other failures stay errors', async () => {
  const vm = { id: 'vm-gpt', status: 'running', platform: 'openai', family: 'codex', proxy: SOCKS }
  const root = project([vm])
  const kernelOf = async (health, tracked = false) =>
    (
      await diagnoseSlotServices(vm, {
        projectRoot: root,
        probes: healthyProbes({ codexHealth: async () => health, codexTracked: () => tracked }),
      })
    ).checks.find((c) => c.id === 'kernel')
  const refused = { ok: false, status: 0, code: 'ECONNREFUSED' }
  const cases = [
    ['no socket file', { ok: false, status: 0, code: 'ENOENT' }, false, 'warn', 'codex_kernel_idle'],
    ['stale socket', refused, false, 'warn', 'codex_kernel_idle'],
    ['child still starting', refused, true, 'error', 'codex_kernel_down'],
    ['hung process', { ok: false, status: 0, code: 'worker_timeout' }, false, 'error', 'codex_kernel_down'],
    ['kernel answers non-200', { ok: false, status: 401 }, false, 'error', 'codex_kernel_down'],
    ['permission denied', { ok: false, status: 0, code: 'EACCES' }, false, 'error', 'codex_kernel_down'],
    ['live', { ok: true, status: 200 }, false, 'ok', null],
  ]
  for (const [name, health, tracked, status, code] of cases) {
    const kernel = await kernelOf(health, tracked)
    assert.equal(kernel.status, status, name)
    assert.equal(kernel.code, code, name)
  }
  assert.match((await kernelOf({ ok: false, status: 0, code: 'worker_timeout' })).message, /超时/)
})

test('Codex kernel probe codes come from the real socket: missing, stale and hung are told apart', async () => {
  const vm = { id: 'vm-gpt2', status: 'running', platform: 'openai', family: 'codex', proxy: SOCKS }
  const root = project([vm])
  const run = path.join(root, 'vms', vm.id, 'run')
  fs.mkdirSync(run, { recursive: true })
  const sock = path.join(run, 'codex-kernel.sock')
  // Real codexHealth (no override): codes come from the kernel's socket, not a stub.
  const { codexHealth: _real, ...probes } = healthyProbes()
  const kernel = async () =>
    (await diagnoseSlotServices(vm, { projectRoot: root, probes })).checks.find((c) => c.id === 'kernel')

  assert.equal((await kernel()).code, 'codex_kernel_idle', 'no socket file')
  // A leftover path nobody listens on refuses the connection, like a socket a killed kernel left.
  fs.writeFileSync(sock, '')
  assert.equal((await kernel()).code, 'codex_kernel_idle', 'stale socket path')
  fs.rmSync(sock)

  const net = await import('node:net')
  const hung = net.createServer(() => {})
  await new Promise((resolve) => hung.listen(sock, resolve))
  try {
    const result = await kernel()
    assert.equal(result.status, 'error', 'a listener that never answers is not idle')
    assert.equal(result.detail.error_code, 'worker_timeout')
  } finally {
    hung.close()
  }
})

test('a crash-looping container is reported with its restart count and last log line', async () => {
  const vm = { id: 'vm-loop', status: 'running', claude: CRED, proxy: SOCKS }
  const root = project([vm])
  const d = await diagnoseSlotServices(vm, {
    projectRoot: root,
    internal: true,
    probes: healthyProbes({
      container: async () => ({
        exists: true,
        running: false,
        restarting: true,
        restart_count: 8,
        status: 'restarting',
        exit_code: 1,
        log_tail: ['booting', 'kin-os: persisted persona missing under /var/lib/kin-persona.'],
      }),
    }),
  })
  const container = d.checks.find((c) => c.id === 'container')
  assert.equal(container.code, 'container_crash_loop')
  assert.match(container.message, /已重启 8 次/)
  assert.match(container.message, /最后日志：kin-os: persisted persona missing/)
  assert.equal(container.detail.log_tail.length, 2)
})

test('diagnosis of a node slot reports the SSH link and dead relays', async () => {
  const vm = { id: 'vm-n1', status: 'running', claude: CRED, proxy: SOCKS, node_id: 'node-a' }
  const root = project([vm])
  const status = {
    link: { state: 'backoff', error: { code: 'ssh_closed', message: 'SSH 连接已断开' } },
    bridge: { alive: true },
    relays: { kernel: { alive: false }, worker: { alive: true } },
  }
  const d = await diagnoseSlotServices(vm, {
    projectRoot: root,
    internal: true,
    probes: healthyProbes({
      cluster: () => ({ slotBridgeStatus: () => status }),
      container: async () => {
        throw Object.assign(new Error('节点未连接（backoff）'), { code: 'node_not_ready' })
      },
    }),
  })
  const by = Object.fromEntries(d.checks.map((c) => [c.id, c]))
  assert.equal(d.placement, 'node')
  assert.equal(d.first_failure, 'node_link')
  assert.equal(by.node_link.code, 'node_link_down')
  assert.match(by.node_link.message, /SSH 连接已断开/)
  assert.equal(by.relay.code, 'relay_down')
  assert.match(by.relay.message, /kernel\.sock/)
  assert.equal(by.container.code, 'node_not_ready', 'a failing probe becomes an error check, not a thrown request')
})

const SECRETS = ['rt-secret-1', 'ak-secret-2', 'oat01secretABC', 'sk-simplesecret3', 'bt-secret-4', 'pw-secret-5']
const LEAKY_LOG = [
  '{"refresh_token":"rt-secret-1","expires":1}',
  'loading api_key=ak-secret-2 from env',
  'oauth sk-ant-oat01secretABC and sk-simplesecret3',
  'Authorization: Bearer bt-secret-4',
  'dial socks5://user:pw-secret-5@203.0.113.7:1080 failed',
]

function leakyProbes() {
  return healthyProbes({
    cluster: () => ({
      slotBridgeStatus: () => ({
        link: { state: 'backoff', error: { code: 'ssh_closed', message: 'connect to 10.0.0.9 as root failed' } },
        bridge: { alive: false, error: 'listen /var/lib/vm2api/cluster/node-a/docker.sock EACCES' },
        relays: null,
      }),
    }),
    container: async () => ({
      exists: true,
      running: false,
      restarting: true,
      restart_count: 4,
      status: 'restarting',
      exit_code: 126,
      error: 'exec: "/home/kincli/.kin/kin-kernel": permission denied',
      log_tail: LEAKY_LOG,
    }),
    rustHealth: async () => ({ ok: true, healthy: false, unhealthy_reason: 'cli at /home/kincli/.kin/cli-node died' }),
    socksEgress: () => {
      throw new Error('probe failed with api_key=ak-secret-2')
    },
    remoteEgress: async () => {
      throw new Error('probe failed with api_key=ak-secret-2')
    },
  })
}

test('tenant diagnosis carries codes and numbers but no raw logs, paths, hosts or secrets', async () => {
  const vm = { id: 'vm-t1', status: 'running', claude: CRED, proxy: SOCKS, node_id: 'node-a' }
  const root = project([vm])
  kernelFaults.set(vm.id, 'kernel unhealthy after 3 container restarts: cli at /home/kincli/.kin died')
  try {
    const d = await diagnoseSlotServices(vm, { projectRoot: root, probes: leakyProbes() })
    const body = JSON.stringify(d)
    for (const leak of [...SECRETS, '/home/kincli', '/var/lib/vm2api', '10.0.0.9', 'permission denied', 'log_tail']) {
      assert.equal(body.includes(leak), false, `tenant response leaks ${leak}`)
    }
    const by = Object.fromEntries(d.checks.map((c) => [c.id, c]))
    assert.equal(by.container.code, 'container_crash_loop')
    assert.match(by.container.message, /退出码 126，已重启 4 次/)
    assert.equal(by.egress.code, 'check_failed')
    assert.equal(by.kernel.code, 'kernel_unhealthy')
  } finally {
    kernelFaults.delete(vm.id)
  }
})

test('admin diagnosis shows the log tail and raw causes with secrets masked', async () => {
  const vm = { id: 'vm-a1', status: 'running', claude: CRED, proxy: SOCKS }
  const root = project([vm])
  const d = await diagnoseSlotServices(vm, { projectRoot: root, probes: leakyProbes(), internal: true })
  const body = JSON.stringify(d)
  for (const secret of SECRETS) assert.equal(body.includes(secret), false, `admin response leaks ${secret}`)
  const container = d.checks.find((c) => c.id === 'container')
  assert.equal(container.detail.log_tail.length, LEAKY_LOG.length)
  assert.match(container.message, /\/home\/kincli\/\.kin\/kin-kernel/, 'admins keep the path that names the cause')
  assert.match(container.detail.log_tail[0], /"refresh_token":"\*\*\*"/)
  assert.match(container.detail.log_tail[4], /socks5:\/\/\*\*\*@203\.0\.113\.7/)
})

test('tenant recover report hides failed-step stderr; admin gets it masked', async () => {
  const vm = { id: 'vm-t2', status: 'running', claude: CRED, proxy: SOCKS }
  const root = project([vm])
  const ops = {
    stopSlot: async () => ({ ok: true, action: 'stopped' }),
    powerOn: async () => ({
      ok: false,
      code: 'runtime_start_failed',
      error: 'docker: stat /home/kincli/.kin/kin-kernel: permission denied; api_key=ak-secret-2',
    }),
    diagnose: async () => ({ ok: false, checks: [] }),
    settleMs: 0,
  }
  const tenant = await recoverSlot({ projectRoot: root, id: vm.id, proxyPool: {}, ops })
  const tenantStart = tenant.report.steps.find((s) => s.id === 'start')
  assert.equal(tenantStart.code, 'runtime_start_failed')
  assert.equal(JSON.stringify(tenant.report).includes('/home/kincli'), false)
  assert.equal(JSON.stringify(tenant.report).includes('ak-secret-2'), false)
  const admin = await recoverSlot({ projectRoot: root, id: vm.id, proxyPool: {}, ops, internal: true })
  const adminStart = admin.report.steps.find((s) => s.id === 'start')
  assert.match(adminStart.message, /\/home\/kincli/)
  assert.equal(adminStart.message.includes('ak-secret-2'), false)
})

function recorder() {
  const events = []
  const watchdog = {
    hold: (id) => events.push(`hold:${id}`),
    release: (id) => events.push(`release:${id}`),
    reset: (id) => {
      events.push(`reset:${id}`)
      return { faulted: kernelFaults.delete(id) }
    },
  }
  return { events, watchdog }
}

test('recover power-cycles with the watchdog held off, then clears its fault', async () => {
  const vm = { id: 'vm-r1', status: 'running', claude: CRED, proxy: SOCKS }
  const root = project([vm])
  const { events, watchdog } = recorder()
  kernelFaults.set(vm.id, 'spent')
  const result = await recoverSlot({
    projectRoot: root,
    id: vm.id,
    proxyPool: {},
    watchdog,
    ops: {
      stopSlot: async () => {
        events.push('stop')
        return { ok: true, action: 'stopped' }
      },
      powerOn: async () => {
        events.push('start')
        return { ok: true, boot: { ok: true, rust_ok: true, rust: { ok: true } } }
      },
      diagnose: async () => {
        assert.equal(kernelFaults.has(vm.id), true, 'readiness diagnosis must precede clearing the old fault')
        events.push('diagnose')
        return { ok: true, checks: [] }
      },
      settleMs: 0,
    },
  })
  assert.equal(result.ok, true)
  assert.deepEqual(
    result.report.steps.map((s) => [s.id, s.ok]),
    [
      ['stop', true],
      ['start', true],
      ['watchdog_reset', true],
    ],
  )
  assert.match(result.report.steps[2].message, /故障/)
  assert.equal(kernelFaults.has(vm.id), false)
  assert.equal(result.report.ok, true)
})

test('a second recover of the same slot is refused while the first runs', async () => {
  const vm = { id: 'vm-r2', status: 'running', claude: CRED, proxy: SOCKS }
  const root = project([vm])
  let release
  const gate = new Promise((resolve) => {
    release = resolve
  })
  const ops = {
    stopSlot: async () => {
      await gate
      return { ok: true, action: 'stopped' }
    },
    powerOn: async () => ({ ok: true, boot: { ok: true } }),
    diagnose: async () => ({ ok: true, checks: [] }),
    settleMs: 0,
  }
  const first = recoverSlot({ projectRoot: root, id: vm.id, proxyPool: {}, ops })
  const second = await recoverSlot({ projectRoot: root, id: vm.id, proxyPool: {}, ops })
  assert.equal(second.status, 409)
  assert.equal(second.code, 'recover_in_progress')
  release()
  assert.equal((await first).ok, true)
  const third = await recoverSlot({ projectRoot: root, id: vm.id, proxyPool: {}, ops })
  assert.equal(third.ok, true, 'the in-progress mark clears when the cycle ends')
})

test('recover stops at the first failed step and reports a kernel that did not come back', async () => {
  const vm = { id: 'vm-r3', status: 'running', claude: CRED, proxy: SOCKS }
  const root = project([vm])
  let started = 0
  const stopFails = await recoverSlot({
    projectRoot: root,
    id: vm.id,
    proxyPool: {},
    ops: {
      stopSlot: async () => ({ ok: false, error: 'docker stop failed' }),
      powerOn: async () => {
        started += 1
        return { ok: true }
      },
      diagnose: async () => ({ ok: false, checks: [] }),
    },
  })
  assert.equal(started, 0)
  assert.deepEqual(
    stopFails.report.steps.map((s) => [s.id, s.code]),
    [['stop', 'stop_failed']],
  )
  assert.equal(stopFails.report.ok, false)

  const kernelFails = await recoverSlot({
    projectRoot: root,
    id: vm.id,
    proxyPool: {},
    ops: {
      stopSlot: async () => ({ ok: true, action: 'already-stopped' }),
      powerOn: async () => ({
        ok: true,
        boot: { ok: true, rust_ok: false, rust: { ok: false, code: 'kernel_health_timeout', error: 'timeout' } },
      }),
      diagnose: async () => ({ ok: true, checks: [] }),
    },
  })
  const start = kernelFails.report.steps.find((s) => s.id === 'start')
  assert.equal(start.ok, false)
  assert.equal(start.code, 'kernel_health_timeout')
  assert.equal(kernelFails.report.ok, false, 'a container that boots without its kernel is not recovered')
})

test('recover of a node slot that cannot reach its node never stops the container', async () => {
  const vm = { id: 'vm-r4', status: 'running', claude: CRED, proxy: SOCKS, node_id: 'node-a' }
  const root = project([vm])
  let stopped = false
  const result = await recoverSlot({
    projectRoot: root,
    id: vm.id,
    proxyPool: {},
    ops: {
      cluster: () => ({
        ensureLinkReady: async () => {
          throw Object.assign(new Error('节点未连接（error）'), { code: 'node_not_ready' })
        },
      }),
      stopSlot: async () => {
        stopped = true
        return { ok: true }
      },
      diagnose: async () => ({ ok: false, checks: [] }),
    },
  })
  assert.equal(stopped, false)
  assert.deepEqual(
    result.report.steps.map((s) => [s.id, s.code]),
    [['node_link', 'node_not_ready']],
  )
})

test('boot revival starts only running-intent slots whose container is down', async () => {
  const booted = []
  const inspected = []
  const { events, watchdog } = recorder()
  const containers = {
    'vm-exited': { exists: true, running: false, status: 'exited' },
    'vm-gone': { exists: false, running: false },
    'vm-up': { exists: true, running: true },
  }
  const revived = await reviveDownSlots({
    vms: [
      { id: 'vm-exited', status: 'running' },
      { id: 'vm-gone', status: 'running' },
      { id: 'vm-up', status: 'running' },
      { id: 'vm-codex-host', status: 'running', platform: 'openai', runtime: { type: 'host' } },
      { id: 'vm-codex-legacy', status: 'running', platform: 'openai', runtime: { type: 'docker' } },
      { id: 'vm-off', status: 'stopped' },
      { id: 'vm-paused', status: 'paused' },
      { id: 'vm-node', status: 'running', node_id: 'node-a' },
    ],
    inspect: async (vm) => {
      inspected.push(vm.id)
      return containers[vm.id]
    },
    linkReady: () => false,
    powerOn: async (id) => {
      booted.push(id)
      return { ok: id === 'vm-exited', code: id === 'vm-gone' ? 'proxy_required' : null }
    },
    watchdog,
    logger: quiet,
  })
  assert.deepEqual(booted, ['vm-exited', 'vm-gone'])
  assert.equal(inspected.includes('vm-codex-host'), false, 'host Codex slots must not trigger container inspect')
  assert.equal(
    inspected.includes('vm-codex-legacy'),
    false,
    'host-first Codex slots must not trigger container inspect',
  )
  assert.deepEqual(revived, [
    { id: 'vm-exited', ok: true, code: null },
    { id: 'vm-gone', ok: false, code: 'proxy_required' },
  ])
  assert.deepEqual(events, ['hold:vm-exited', 'release:vm-exited', 'hold:vm-gone', 'release:vm-gone'])
})

test('bridge healer restarts a dead kin-egress once per interval and per proxy', async () => {
  let now = 0
  const started = []
  const records = {
    'vm-a': { id: 'vm-a', proxy: SOCKS },
    'vm-b': { id: 'vm-b', proxy: SOCKS },
    'vm-local': { id: 'vm-local', proxy: { id: 'px-local' } },
    'vm-codex': { id: 'vm-codex', platform: 'openai', proxy: { ...SOCKS, id: 'px-c' } },
  }
  const heal = createSlotBridgeHealer({
    projectRoot: '/unused',
    minIntervalMs: 60_000,
    now: () => now,
    logger: quiet,
    ops: {
      getVm: (_root, id) => records[id],
      egressAlive: () => false,
      ensureProxyEgress: (proxy) => {
        started.push(proxy.id)
        return { ok: true }
      },
      cluster: () => null,
    },
  })
  const vms = [
    { id: 'vm-a', status: 'running' },
    { id: 'vm-b', status: 'running' },
    { id: 'vm-local', status: 'running' },
    { id: 'vm-codex', status: 'running', platform: 'openai' },
    { id: 'vm-off', status: 'stopped' },
  ]
  await heal(vms)
  assert.deepEqual(started, ['px-a'], 'one restart for two slots on the same proxy; local and Codex have no kin-egress')
  now = 30_000
  await heal(vms)
  assert.deepEqual(started, ['px-a'], 'a crash-looping helper is not respawned every tick')
  now = 61_000
  await heal(vms)
  assert.deepEqual(started, ['px-a', 'px-a'])
})

test('bridge healer rebuilds dead node relays only over a ready link', async () => {
  const healed = []
  let state = 'backoff'
  const manager = {
    slotBridgeStatus: () => ({
      link: { state },
      bridge: { alive: true },
      relays: { kernel: { alive: false }, worker: { alive: true } },
    }),
    healSlotBridges: async (nodeId, vmId) => {
      healed.push(`${nodeId}/${vmId}`)
      return ['relay']
    },
  }
  const heal = createSlotBridgeHealer({ projectRoot: '/unused', logger: quiet, ops: { cluster: () => manager } })
  const vms = [{ id: 'vm-n', status: 'running', node_id: 'node-a' }]
  await heal(vms)
  assert.deepEqual(healed, [])
  state = 'ready'
  await heal(vms)
  assert.deepEqual(healed, ['node-a/vm-n'])
})

test('a relay whose socket file vanished is dead until restarted', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'relay-'))
  const relay = new SocketRelay({ socketPath: path.join(dir, 'k.sock'), remotePath: '/x', getClient: () => null })
  try {
    await relay.start()
    assert.equal(relay.alive(), true)
    fs.rmSync(relay.socketPath)
    assert.equal(relay.snapshot().listening, true)
    assert.equal(relay.snapshot().alive, false)
    await relay.restart()
    assert.equal(relay.alive(), true)
    assert.equal(fs.existsSync(relay.socketPath), true)
  } finally {
    await relay.stop()
  }
})

test('bridge healer waits for an async liveness answer before deciding (#1495)', async () => {
  // The default probe runs `docker inspect`, which blocked the event loop once
  // per bound proxy every watchdog tick and got amplified into false direct-link
  // failures. Awaiting it means a promise must be resolved, not just truthy.
  const started = []
  const heal = createSlotBridgeHealer({
    projectRoot: '/unused',
    minIntervalMs: 60_000,
    now: () => 0,
    logger: quiet,
    ops: {
      getVm: () => ({ id: 'vm-a', proxy: SOCKS }),
      egressAlive: async () => false,
      ensureProxyEgress: (proxy) => {
        started.push(proxy.id)
        return { ok: true }
      },
      cluster: () => null,
    },
  })
  await heal([{ id: 'vm-a', status: 'running' }])
  assert.deepEqual(started, ['px-a'], 'a pending promise is truthy; the answer has to be awaited')
})

test('bridge healer checks and restarts eg-shared once for shared-mode local slots without starting per-vm helpers', async () => {
  const checked = []
  const startedPerVm = []
  const startedShared = []
  const records = {
    'vm-sh-1': {
      id: 'vm-sh-1',
      status: 'running',
      runtime: { egress_mode: 'shared', shared_ip: '100.64.0.2' },
      proxy: SOCKS,
    },
    'vm-sh-2': {
      id: 'vm-sh-2',
      status: 'running',
      runtime: { egress_mode: 'shared', shared_ip: '100.64.0.3' },
      proxy: { id: 'px-b', host: '203.0.113.8', port: 1080, url: 'socks5://203.0.113.8:1080' },
    },
    'vm-pv-1': { id: 'vm-pv-1', status: 'running', runtime: { egress_mode: 'per-vm' }, proxy: SOCKS },
  }
  let now = 0
  const heal = createSlotBridgeHealer({
    projectRoot: '/unused',
    minIntervalMs: 60_000,
    now: () => now,
    logger: quiet,
    ops: {
      getVm: (_root, id) => records[id],
      egressAlive: async (id) => {
        checked.push(id)
        return false
      },
      ensureProxyEgress: (proxy) => {
        startedPerVm.push(proxy.id)
        return { ok: true }
      },
      ensureSharedEgress: (vm) => {
        startedShared.push(vm.id)
        return { ok: true }
      },
      cluster: () => null,
    },
  })
  const vms = [
    { id: 'vm-sh-1', status: 'running' },
    { id: 'vm-sh-2', status: 'running' },
    { id: 'vm-pv-1', status: 'running' },
  ]
  await heal(vms)
  assert.deepEqual(checked, ['eg-shared', 'px-a'])
  assert.deepEqual(startedShared, ['vm-sh-1'])
  assert.deepEqual(startedPerVm, ['px-a'])
  now = 30_000
  await heal(vms)
  assert.deepEqual(startedShared, ['vm-sh-1'], 'shared helper respects minIntervalMs backoff')

  // Default path uses reloadSharedEgress (no shared-claims.json created or leaked when egress.json is absent).
  const root = project([records['vm-sh-1']])
  const warns = []
  const healDefault = createSlotBridgeHealer({
    projectRoot: root,
    minIntervalMs: 60_000,
    now: () => 100_000,
    logger: { warn: (msg) => warns.push(String(msg)) },
    ops: {
      getVm: (_root, id) => records[id],
      egressAlive: async () => false,
      cluster: () => null,
    },
  })
  await healDefault([{ id: 'vm-sh-1', status: 'running' }])
  assert.ok(warns.some((w) => w.includes('no persisted routes to reload')))
  assert.equal(
    fs.existsSync(path.join(root, 'data', 'run', 'egress', 'eg-shared', 'shared-claims.json')),
    false,
    'bridge healer must not allocate or leak shared-claims.json',
  )
})

test('host Codex diagnosis skips container and kin-eg-px-local bridge checks and verifies computer identity', async () => {
  const vm = {
    id: 'vm-codex-host-diag',
    status: 'running',
    platform: 'openai',
    family: 'codex',
    runtime: { type: 'host' },
    codex: { has_access: true, has_refresh: true },
    proxy: { id: 'px-local', scheme: 'local', host: 'local', port: 0 },
  }
  const root = project([vm])
  let containerCalls = 0
  let localEgressCalls = 0
  const baseProbes = healthyProbes({
    container: async () => {
      containerCalls += 1
      return { exists: false, running: false }
    },
    localEgress: () => {
      localEgressCalls += 1
      return { ok: false, reason: 'local_network_missing' }
    },
  })

  const missingProfile = await diagnoseSlotServices(vm, { projectRoot: root, probes: baseProbes })
  assert.equal(containerCalls, 0, 'host Codex diagnosis must not inspect Docker containers')
  assert.equal(localEgressCalls, 0, 'host Codex diagnosis must not check kin-eg-px-local Docker bridge')
  assert.equal(missingProfile.host_runtime, true)
  assert.deepEqual(
    missingProfile.checks.map((c) => c.id),
    ['record', 'credential', 'egress', 'identity', 'kernel', 'watchdog', 'schedule'],
  )
  const byMissing = Object.fromEntries(missingProfile.checks.map((c) => [c.id, c]))
  assert.equal(byMissing.egress.status, 'ok')
  assert.equal(byMissing.identity.status, 'warn')
  assert.equal(byMissing.identity.code, 'computer_profile_missing')
  assert.equal(missingProfile.ok, true)

  const compDir = path.join(root, 'data', 'computers', vm.id)
  fs.mkdirSync(compDir, { recursive: true })
  fs.writeFileSync(
    path.join(compDir, 'computer-profile.json'),
    JSON.stringify({
      platform: 'linux',
      fingerprint_rev: 1,
      device: { installation_id: '11111111-2222-4333-8444-555555555555' },
    }),
  )
  const withProfile = await diagnoseSlotServices(vm, { projectRoot: root, probes: baseProbes })
  const identity = withProfile.checks.find((c) => c.id === 'identity')
  assert.equal(identity.status, 'ok')
  assert.equal(identity.code, null)
  assert.equal(identity.detail.installation_id_present, true)
})

test('powerOnSlot skips Docker CPU validation and boots host Codex kernel directly', async () => {
  const vm = {
    id: 'vm-codex-host-on',
    status: 'stopped',
    platform: 'openai',
    family: 'codex',
    runtime: { type: 'host' },
    // Corrupt docker cpu quota must not block host Codex boot.
    machine: { vcpus: -99 },
    codex: { has_access: true, has_refresh: true },
    proxy: SOCKS,
  }
  const root = project([vm])
  const proxyPool = { ensureBoundToVm: () => SOCKS }
  let startedHost = 0
  const res = await powerOnSlot({
    projectRoot: root,
    id: vm.id,
    proxyPool,
    fillTimezone: async () => {},
    ops: {
      startSlotReady: async (target) => {
        startedHost += 1
        assert.equal(target.runtime.type, 'host')
        return {
          ok: true,
          host: true,
          engine: 'codex',
          runtime: { type: 'host', stopped: false },
          kernel: { ok: true },
        }
      },
    },
  })
  assert.equal(res.ok, true)
  assert.equal(startedHost, 1)
  assert.equal(res.vm.status, 'running')
  assert.equal(res.vm.runtime.type, 'host')
})

function sleepRef(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

async function waitUntil(predicate, { timeoutMs = 2000, intervalMs = 15 } = {}) {
  const deadline = Date.now() + timeoutMs
  while (Date.now() < deadline) {
    if (predicate()) return true
    await sleepRef(intervalMs)
  }
  return predicate()
}

test('dead-slot-reaper: A2 terminal death whitelist and strict non-terminal exclusions', () => {
  assert.deepEqual(normalizeDeadSlotReapConfig(), DEFAULT_DEAD_SLOT_REAP_CONFIG)
  assert.deepEqual(normalizeDeadSlotReapConfig({ enabled: false, delay_sec: 120, scan_interval_sec: 15 }), {
    enabled: false,
    delay_sec: 120,
    scan_interval_sec: 15,
  })

  // Included terminal death reasons per provider
  for (const reason of ['oauth_revoked', 'oauth_invalid_grant', 'organization_disabled', 'oauth_no_refresh']) {
    assert.equal(isTerminalAccountDeathReason('anthropic', reason), true, `anthropic:${reason}`)
  }
  assert.equal(normalizeDeathReason('anthropic', 'invalid_grant'), 'oauth_invalid_grant')
  assert.equal(isTerminalAccountDeathReason('anthropic', 'invalid_grant'), true)

  for (const reason of ['oauth_revoked', 'organization_disabled']) {
    assert.equal(isTerminalAccountDeathReason('openai', reason), true, `openai:${reason}`)
  }
  // OpenAI invalid_grant is a rotation race, NOT terminal grant death
  assert.equal(isTerminalAccountDeathReason('openai', 'invalid_grant'), false)
  assert.equal(isTerminalAccountDeathReason('openai', 'oauth_no_refresh'), false)

  for (const reason of ['reauth_required', 'account_suspended', 'account_tos_disabled', 'permanent_ban']) {
    assert.equal(isTerminalAccountDeathReason('gemini', reason), true, `gemini:${reason}`)
  }

  // Distinguish banned vs revoked lifecycle statuses
  assert.equal(isAccountBannedReason('organization_disabled'), true)
  assert.equal(isAccountBannedReason('account_suspended'), true)
  assert.equal(isAccountBannedReason('account_tos_disabled'), true)
  assert.equal(isAccountBannedReason('permanent_ban'), true)
  assert.equal(isAccountBannedReason('oauth_revoked'), false)
  assert.equal(deathLifecycleStatusOf('anthropic', 'organization_disabled'), 'banned')
  assert.equal(deathLifecycleStatusOf('anthropic', 'oauth_revoked'), 'revoked')
  assert.equal(deathLifecycleStatusOf('openai', 'organization_disabled'), 'banned')
  assert.equal(deathLifecycleStatusOf('gemini', 'account_tos_disabled'), 'banned')
  assert.equal(deathLifecycleStatusOf('gemini', 'reauth_required'), 'revoked')
  assert.equal(deathLifecycleStatusOf('gemini', 'quota_exhausted_paused'), null)

  // Strictly excluded non-terminal / transient / recoverable faults across all providers
  const excluded = [
    'account_verification',
    'account_verification_required',
    'verification_required',
    'VALIDATION_REQUIRED',
    'location_unsupported',
    'gemini_location_unsupported',
    '429',
    'rate_limited',
    'quota_exhausted',
    'quota_exhausted_paused',
    'quota_exhausted_cooldown',
    'account_quota_exhausted',
    'upstream_502',
    'proxy_502',
    'bridge_disconnected',
    'credential_refresh_failed',
    'refresh_rejected',
    'oauth_refresh_required',
    'oauth_unconfirmed',
    'gemini_auth_failed',
    'gemini_oauth_required',
    'ineligible',
    'no_credential',
  ]
  for (const provider of ['anthropic', 'openai', 'gemini']) {
    for (const reason of excluded) {
      assert.equal(isTerminalAccountDeathReason(provider, reason), false, `${provider}:${reason} must be excluded`)
    }
  }
})

test('dead-slot-reaper: real-clock Anthropic & Codex auto-stop, non-extending pending, watchdog order', async (t) => {
  const anthropicVm = {
    id: 'vm-a-dead',
    slot_code: 'vm-a-01',
    status: 'paused',
    platform: 'anthropic',
    email: 'dead-claude@example.com',
    owner_user_id: 'u-1',
    schedulable: false,
    unschedulable: { reason: 'oauth_revoked', at: '2026-12-06T00:00:00.000Z' },
    runtime: { type: 'docker', stopped: false, pid: 1234 },
  }
  const codexVm = {
    id: 'vm-c-dead',
    slot_code: 'vm-c-01',
    status: 'paused',
    platform: 'openai',
    family: 'codex',
    codex: { email: 'dead-codex@example.com' },
    schedulable: false,
    unschedulable: { reason: 'organization_disabled', at: '2026-12-06T00:00:00.000Z' },
    runtime: { type: 'host', stopped: false, pid: 5678 },
  }
  const root = project([anthropicVm, codexVm])
  const callLog = []
  const telemetryLog = []
  const events = []

  const reaper = createDeadSlotReaper({
    projectRoot: root,
    config: { enabled: true, delay_sec: 0.08, scan_interval_sec: 0.02 },
    poolScheduler: {},
    kernelWatchdog: {
      hold: async (id) => {
        callLog.push(`hold:${id}`)
      },
      reset: (id) => {
        callLog.push(`reset:${id}`)
      },
      release: (id) => {
        callLog.push(`release:${id}`)
      },
    },
    waitForSlotDrain: async (_sched, ids) => {
      callLog.push(`drain:${ids[0]}`)
      return { ok: true, inflight: 0 }
    },
    stopSlot: async (vm) => {
      callLog.push(`stop:${vm.id}`)
      return { ok: true, action: 'stopped', runtime: { ...(vm.runtime || {}), stopped: true, pid: null } }
    },
    pushSchedulerTelemetry: async (items) => {
      telemetryLog.push(...items)
    },
    onLifecycleEvent: (ev) => {
      events.push(ev)
    },
    logger: quiet,
  })
  t.after(() => reaper.stop())

  // Schedule both dead slots
  const s1 = reaper.scheduleVmAutoStop({ slotId: 'vm-a-dead', provider: 'anthropic', reason: 'oauth_revoked' })
  assert.equal(s1.ok, true)
  assert.equal(s1.scheduled, true)
  assert.equal(s1.auto_stop.state, 'pending')

  // Repeated error must NOT extend due_at or emit a duplicate event
  await sleepRef(20)
  const s1Again = reaper.scheduleVmAutoStop({ slotId: 'vm-a-dead', provider: 'anthropic', reason: 'oauth_revoked' })
  assert.equal(s1Again.ok, true)
  assert.equal(s1Again.scheduled, false)
  assert.equal(s1Again.preserved, true)
  assert.equal(s1Again.auto_stop.due_at, s1.auto_stop.due_at)

  // Non-terminal error must be ignored
  const sIgnored = reaper.scheduleVmAutoStop({
    slotId: 'vm-a-dead',
    provider: 'anthropic',
    reason: 'account_verification',
  })
  assert.equal(sIgnored.skipped, true)
  assert.equal(sIgnored.reason, 'non_terminal_reason')

  const s2 = reaper.scheduleVmAutoStop({ slotId: 'vm-c-dead', provider: 'openai', reason: 'organization_disabled' })
  assert.equal(s2.ok, true)
  assert.equal(s2.scheduled, true)

  const summaryBefore = summarizeAutoStop(s1.auto_stop)
  assert.equal(summaryBefore.state, 'pending')
  assert.equal(summaryBefore.reason, 'oauth_revoked')
  assert.equal(summaryBefore.stopped_at, null)
  assert.equal(summaryBefore.cancelled_at, null)
  assert.ok(summaryBefore.remaining_sec >= 0)

  // Start real-clock timer and wait until both slots are reaped
  reaper.start()
  const finished = await waitUntil(() => {
    const a = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-a-dead.json'), 'utf8'))
    const c = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-c-dead.json'), 'utf8'))
    return a.status === 'stopped' && c.status === 'stopped'
  })
  reaper.stop()
  assert.equal(finished, true)

  const afterA = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-a-dead.json'), 'utf8'))
  const afterC = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-c-dead.json'), 'utf8'))

  // Both stopped, unschedulable preserved, auto_stop completed
  assert.equal(afterA.status, 'stopped')
  assert.equal(afterA.runtime.stopped, true)
  assert.equal(afterA.unschedulable.reason, 'oauth_revoked')
  assert.equal(afterA.schedulable, false)
  assert.equal(afterA.auto_stop.state, 'completed')
  assert.ok(afterA.auto_stop.stopped_at)

  assert.equal(afterC.status, 'stopped')
  assert.equal(afterC.runtime.stopped, true)
  assert.equal(afterC.unschedulable.reason, 'organization_disabled')
  assert.equal(afterC.schedulable, false)
  assert.equal(afterC.auto_stop.state, 'completed')

  // Verify exact watchdog/drain/stop/reset/release order per slot
  const orderA = callLog.filter((entry) => entry.endsWith(':vm-a-dead'))
  assert.deepEqual(orderA, [
    'hold:vm-a-dead',
    'drain:vm-a-dead',
    'stop:vm-a-dead',
    'reset:vm-a-dead',
    'release:vm-a-dead',
  ])
  const orderC = callLog.filter((entry) => entry.endsWith(':vm-c-dead'))
  assert.deepEqual(orderC, [
    'hold:vm-c-dead',
    'drain:vm-c-dead',
    'stop:vm-c-dead',
    'reset:vm-c-dead',
    'release:vm-c-dead',
  ])

  // Verify telemetry pushed for both node types
  assert.ok(telemetryLog.some((t) => t.node_key === 'claude_vm:vm-a-dead' && t.schedulable === false))
  assert.ok(telemetryLog.some((t) => t.node_key === 'codex_vm:vm-c-dead' && t.schedulable === false))

  // Verify lifecycle events emitted (2 scheduled + 2 closed, no duplicates)
  assert.equal(events.filter((e) => e.eventType === 'auto_close_scheduled').length, 2)
  assert.equal(events.filter((e) => e.eventType === 'auto_closed').length, 2)
})

test('dead-slot-reaper: real-clock Gemini auto-disable and slotPrefs cancellation', async (t) => {
  const slotPrefs = createGeminiSlotPrefs()
  const hostStates = new Map([
    ['gem-1', { id: 'gem-1', auth_state: 'authorized', account: { email: 'g1@example.com' } }],
    ['gem-2', { id: 'gem-2', auth_state: 'reauth_required', account: { email: 'g2@example.com' } }],
    ['gem-3', { id: 'gem-3', auth_state: 'authorized', account: { email: 'g3@example.com' } }],
  ])
  const disabledIds = []
  const releasedSeats = []
  const syncedReasons = []
  const events = []
  const telemetryLog = []

  slotPrefs.markUnschedulable('gem-1', 'account_suspended', 'Google suspended')
  slotPrefs.markUnschedulable('gem-2', 'reauth_required', 'invalid_grant')
  slotPrefs.markUnschedulable('gem-3', 'account_tos_disabled', 'TOS violation')

  const reaper = createDeadSlotReaper({
    config: { enabled: true, delay_sec: 0.06, scan_interval_sec: 0.02 },
    slotPrefs,
    callGeminiHost: async (op, payload) => {
      const env = hostStates.get(payload.id)
      if (!env) throw Object.assign(new Error('not found'), { code: 'gemini_environment_not_found', status: 404 })
      if (op === 'get') return { ...env }
      if (op === 'disable') {
        disabledIds.push(payload.id)
        env.auth_state = 'disabled'
        return {}
      }
      throw new Error(`unexpected op: ${op}`)
    },
    releaseGeminiSeat: async (id) => {
      releasedSeats.push(id)
      return { released: true }
    },
    getGeminiOwner: (id) => (id === 'gem-1' ? 'tenant-42' : null),
    syncSchedulerConfig: async (reason) => {
      syncedReasons.push(reason)
    },
    pushSchedulerTelemetry: async (items) => {
      telemetryLog.push(...items)
    },
    onLifecycleEvent: (ev) => {
      events.push(ev)
    },
    logger: quiet,
  })
  t.after(() => reaper.stop())

  // Excluded reasons never schedule
  assert.equal(reaper.scheduleGeminiAutoStop({ envId: 'gem-1', reason: 'quota_exhausted_paused' }).skipped, true)
  assert.equal(reaper.scheduleGeminiAutoStop({ envId: 'gem-1', reason: 'upstream_502' }).skipped, true)
  assert.equal(reaper.scheduleGeminiAutoStop({ envId: 'gem-1', reason: 'VALIDATION_REQUIRED' }).skipped, true)

  assert.equal(reaper.scheduleGeminiAutoStop({ envId: 'gem-1', reason: 'account_suspended' }).scheduled, true)
  assert.equal(reaper.scheduleGeminiAutoStop({ envId: 'gem-2', reason: 'reauth_required' }).scheduled, true)
  assert.equal(reaper.scheduleGeminiAutoStop({ envId: 'gem-3', reason: 'account_tos_disabled' }).scheduled, true)

  // Clear gem-2 via clearUnschedulable (re-auth/re-import path) & gem-3 via schedulable=true
  slotPrefs.clearUnschedulable('gem-2')
  assert.equal(slotPrefs.get('gem-2').auto_stop, null)
  slotPrefs.patch('gem-3', { schedulable: true })
  assert.equal(slotPrefs.get('gem-3').auto_stop, null)

  reaper.start()
  const done = await waitUntil(() => slotPrefs.get('gem-1').auto_stop?.state === 'completed')
  reaper.stop()
  assert.equal(done, true)

  assert.deepEqual(disabledIds, ['gem-1'])
  assert.deepEqual(releasedSeats, ['gem-1'])
  assert.deepEqual(syncedReasons, ['dead_slot_reap_gemini'])
  assert.equal(hostStates.get('gem-1').auth_state, 'disabled')
  assert.equal(hostStates.get('gem-2').auth_state, 'reauth_required')
  assert.equal(hostStates.get('gem-3').auth_state, 'authorized')
  assert.ok(telemetryLog.some((t) => t.node_key === 'gemini_env:gem-1' && t.schedulable === false))
  const closedEvents = events.filter((e) => e.eventType === 'auto_closed' && e.slotId === 'gemini:gem-1')
  assert.equal(closedEvents.length, 1)
  assert.equal(closedEvents[0].ownerUserId, 'tenant-42')
  assert.equal(closedEvents[0].meta?.seat_released, true)
})

test('dead-slot-reaper: cancellation, secondary guards, and failure backoff retry', async () => {
  const vmCancel = {
    id: 'vm-cancel',
    status: 'paused',
    platform: 'anthropic',
    unschedulable: { reason: 'oauth_revoked', at: '2026-12-06T00:00:00.000Z' },
  }
  const vmRecovered = {
    id: 'vm-recovered',
    status: 'running',
    platform: 'anthropic',
    unschedulable: null,
    auto_stop: applyAutoStopPending(null, {
      reason: 'oauth_revoked',
      delaySec: 0.01,
      detectedAt: new Date(Date.now() - 1000).toISOString(),
    }),
  }
  const vmMaint = {
    id: 'vm-maint',
    status: 'paused',
    platform: 'anthropic',
    unschedulable: { reason: 'oauth_revoked', at: '2026-12-06T00:00:00.000Z' },
    schedule_hold: { reason: 'maintenance', detail: { tag: 'slot-runtime:1' } },
    auto_stop: applyAutoStopPending(null, {
      reason: 'oauth_revoked',
      delaySec: 0.01,
      detectedAt: new Date(Date.now() - 1000).toISOString(),
    }),
  }
  const vmAlreadyStopped = {
    id: 'vm-already-stopped',
    status: 'stopped',
    platform: 'anthropic',
    unschedulable: { reason: 'oauth_revoked', at: '2026-12-06T00:00:00.000Z' },
    auto_stop: applyAutoStopPending(null, {
      reason: 'oauth_revoked',
      delaySec: 0.01,
      detectedAt: new Date(Date.now() - 1000).toISOString(),
    }),
  }
  const vmFlaky = {
    id: 'vm-flaky',
    status: 'paused',
    platform: 'anthropic',
    unschedulable: { reason: 'oauth_revoked', at: '2026-12-06T00:00:00.000Z' },
    auto_stop: applyAutoStopPending(null, {
      reason: 'oauth_revoked',
      delaySec: 0.01,
      detectedAt: new Date(Date.now() - 1000).toISOString(),
    }),
  }

  const root = project([vmCancel, vmRecovered, vmMaint, vmAlreadyStopped, vmFlaky])
  const stoppedIds = []
  let flakyCalls = 0
  const events = []
  const watchdogEvents = []

  const reaper = createDeadSlotReaper({
    projectRoot: root,
    config: { enabled: true, delay_sec: 0.02, scan_interval_sec: 0.02 },
    retryBackoffSec: [0.08, 0.2],
    kernelWatchdog: {
      hold: async (id) => watchdogEvents.push(`hold:${id}`),
      release: (id) => watchdogEvents.push(`release:${id}`),
      reset: (id) => watchdogEvents.push(`reset:${id}`),
    },
    stopSlot: async (vm) => {
      stoppedIds.push(vm.id)
      if (vm.id === 'vm-flaky') {
        flakyCalls += 1
        if (flakyCalls === 1) return { ok: false, error: 'ssh_offline' }
      }
      return { ok: true, action: 'stopped', runtime: { stopped: true, pid: null } }
    },
    onLifecycleEvent: (ev) => events.push(ev),
    logger: quiet,
  })

  // 1. Schedule then manually cancel vm-cancel
  assert.equal(reaper.scheduleVmAutoStop({ slotId: 'vm-cancel', reason: 'oauth_revoked' }).scheduled, true)
  const cancelled = await reaper.cancelVmAutoStop({ slotId: 'vm-cancel', actor: 'admin-1', reason: 'operator_cancel' })
  assert.equal(cancelled.cancelled, true)
  assert.equal(cancelled.auto_stop.state, 'cancelled')
  assert.ok(cancelled.auto_stop.cancelled_at)

  // Re-scheduling the same unschedulable incident respects operator_cancel
  const rearmSame = reaper.scheduleVmAutoStop({ slotId: 'vm-cancel', reason: 'oauth_revoked' })
  assert.equal(rearmSame.scheduled, false)
  assert.equal(rearmSame.preserved, true)

  await sleepRef(35)
  const r1 = await reaper.runOnce()

  // vm-cancel not stopped; vm-recovered auto-cancelled; vm-maint deferred; vm-already-stopped finalized without stopSlot
  assert.equal(stoppedIds.includes('vm-cancel'), false)
  assert.equal(stoppedIds.includes('vm-recovered'), false)
  assert.equal(stoppedIds.includes('vm-maint'), false)
  assert.equal(stoppedIds.includes('vm-already-stopped'), false)

  const recAfter = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-recovered.json'), 'utf8'))
  assert.equal(recAfter.auto_stop, undefined)
  assert.equal(
    events.some((e) => e.slotId === 'vm-recovered' && e.eventType === 'auto_close_cancelled'),
    true,
  )

  const maintAfter = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-maint.json'), 'utf8'))
  assert.equal(maintAfter.auto_stop.state, 'pending')
  assert.equal(maintAfter.auto_stop.attempts, 0)

  const alreadyAfter = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-already-stopped.json'), 'utf8'))
  assert.equal(alreadyAfter.auto_stop.state, 'completed')

  // vm-flaky failed once: status MUST NOT become stopped; watchdog released; backoff active
  assert.equal(flakyCalls, 1)
  const flakyFail = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-flaky.json'), 'utf8'))
  assert.equal(flakyFail.status, 'paused')
  assert.equal(flakyFail.auto_stop.state, 'pending')
  assert.equal(flakyFail.auto_stop.attempts, 1)
  assert.equal(flakyFail.auto_stop.last_error, 'ssh_offline')
  assert.deepEqual(
    watchdogEvents.filter((e) => e.endsWith(':vm-flaky')),
    ['hold:vm-flaky', 'release:vm-flaky'],
  )

  // Immediate runOnce respects retry backoff
  const rBackoff = await reaper.runOnce()
  assert.equal(flakyCalls, 1)
  assert.equal(rBackoff.vms.find((x) => x.id === 'vm-flaky')?.status, 'deferred')

  // Wait past real 80ms backoff -> second attempt succeeds
  await sleepRef(95)
  const r2 = await reaper.runOnce()
  assert.equal(flakyCalls, 2)
  assert.equal(r2.vms.find((x) => x.id === 'vm-flaky')?.status, 'completed')
  const flakyOk = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-flaky.json'), 'utf8'))
  assert.equal(flakyOk.status, 'stopped')
  assert.equal(flakyOk.auto_stop.state, 'completed')
  assert.equal(flakyOk.auto_stop.last_error, null)
  assert.ok(r1.vms.length >= 4)

  // Pure helper checks: buildAutoStopCancelled & clearPendingAutoStop
  const pendingObj = applyAutoStopPending(null, { reason: 'oauth_revoked', delaySec: 60 })
  const cancelledObj = buildAutoStopCancelled(pendingObj, { actor: 'op', reason: 'manual' })
  assert.equal(cancelledObj.state, 'cancelled')
  assert.equal(buildAutoStopCancelled(cancelledObj), null)
  const bag = { auto_stop: pendingObj }
  assert.equal(clearPendingAutoStop(bag), true)
  assert.equal(bag.auto_stop, undefined)
  assert.equal(clearPendingAutoStop(bag), false)
})

test('dead-slot-reaper: production defaults work without injecting optional I/O callbacks', async () => {
  const vm = {
    id: 'vm-defaults',
    status: 'paused',
    platform: 'anthropic',
    unschedulable: { reason: 'oauth_revoked', at: '2026-12-06T00:00:00.000Z' },
  }
  const root = project([vm])
  // Only projectRoot provided; readVm/writeVm/listVms/withVmLock all use production defaults.
  const reaper = createDeadSlotReaper({ projectRoot: root, logger: quiet })
  const scheduled = reaper.scheduleVmAutoStop({ slotId: 'vm-defaults', reason: 'oauth_revoked' })
  assert.equal(scheduled.ok, true)
  assert.equal(scheduled.scheduled, true)
  const cancelled = await reaper.cancelVmAutoStop({ slotId: 'vm-defaults', actor: 'admin', reason: 'operator_cancel' })
  assert.equal(cancelled.ok, true)
  assert.equal(cancelled.cancelled, true)
  assert.equal(cancelled.auto_stop.state, 'cancelled')
})

test('dead-slot-reaper wiring: Anthropic & Codex organization_disabled / fatal refresh arm auto_stop, emit lifecycle, and clear on recovery', async () => {
  const { markUnschedulable, clearUnschedulable, summarizeVm } = await import('../../src/lib/vm/vm-registry.mjs')
  const { markVmRefreshError, persistOauthToVm } = await import('../../src/lib/oauth/oauth-credentials.mjs')
  const { markCodexGrantDead, persistCodexCredentialState } = await import('../../src/lib/vm/codex-slot.mjs')

  const root = project([
    {
      id: 'vm-claude-org',
      status: 'running',
      platform: 'anthropic',
      owner_user_id: 'u-1',
      claude: { email: 'c-org@example.com', has_access: true, has_refresh: true },
    },
    {
      id: 'vm-claude-rev',
      status: 'running',
      platform: 'anthropic',
      owner_user_id: 'u-1',
      claude: { email: 'c-rev@example.com', has_access: true, has_refresh: true },
    },
    {
      id: 'vm-codex-org',
      status: 'running',
      platform: 'openai',
      family: 'codex',
      owner_user_id: 'u-2',
      codex: { email: 'x-org@example.com', has_access: true, has_refresh: true },
    },
    {
      id: 'vm-codex-rev',
      status: 'running',
      platform: 'openai',
      family: 'codex',
      owner_user_id: 'u-2',
      codex: { email: 'x-rev@example.com', has_access: true, has_refresh: true },
    },
  ])

  const ended = []
  const events = []
  const tracker = {
    onCredentialEnded(ev) {
      ended.push(ev)
    },
    recordEvent(ev) {
      events.push(ev)
    },
  }
  const reapCfg = { enabled: true, delay_sec: 3600, scan_interval_sec: 30 }

  // 1. Anthropic organization_disabled via markUnschedulable -> banned + auto_stop pending + summarizeVm exposes auto_stop
  const sumOrg = markUnschedulable(
    root,
    'vm-claude-org',
    'organization_disabled',
    { message: 'org disabled by provider' },
    { lifecycleTracker: tracker, deadSlotReapConfig: reapCfg },
  )
  assert.equal(sumOrg.auto_stop?.state, 'pending')
  assert.equal(sumOrg.auto_stop?.reason, 'organization_disabled')
  assert.ok(
    ended.some((e) => e.slotId === 'vm-claude-org' && e.status === 'banned' && e.reason === 'organization_disabled'),
  )
  assert.ok(events.some((e) => e.slotId === 'vm-claude-org' && e.eventType === 'auto_close_scheduled'))

  // Re-calling clearUnschedulable cancels pending auto_stop and records auto_close_cancelled
  const clearedOrg = clearUnschedulable(root, 'vm-claude-org', {
    by: 'credential_import',
    lifecycleTracker: tracker,
    actor: 'admin',
  })
  assert.equal(clearedOrg.auto_stop, null)
  assert.ok(events.some((e) => e.slotId === 'vm-claude-org' && e.eventType === 'auto_close_cancelled'))

  // 2. Anthropic fatal refresh via markVmRefreshError -> revoked + auto_stop pending; persistOauthToVm clears pending
  const claudeRevPath = path.join(root, 'vms', 'vm-claude-rev.json')
  const vmRev = markVmRefreshError(
    claudeRevPath,
    { error: { code: 'oauth_revoked', message: 'token revoked' } },
    { lifecycleTracker: tracker, deadSlotReapConfig: reapCfg },
  )
  assert.equal(summarizeVm(vmRev).auto_stop?.state, 'pending')
  assert.ok(ended.some((e) => e.slotId === 'vm-claude-rev' && e.status === 'revoked'))
  assert.ok(events.some((e) => e.slotId === 'vm-claude-rev' && e.eventType === 'auto_close_scheduled'))

  const recoveredClaude = persistOauthToVm(
    claudeRevPath,
    { access_token: 'sk-new', refresh_token: 'rt-new', expires_at: Math.floor(Date.now() / 1000) + 7200 },
    { acceptLiveGrant: true, operatorImport: true, lifecycleTracker: tracker, actor: 'admin' },
  )
  assert.equal(summarizeVm(recoveredClaude).auto_stop, null)
  assert.ok(events.some((e) => e.slotId === 'vm-claude-rev' && e.eventType === 'auto_close_cancelled'))

  // 3. Codex organization_disabled via markUnschedulable -> banned + auto_stop pending
  const sumCodexOrg = markUnschedulable(
    root,
    'vm-codex-org',
    'organization_disabled',
    { message: 'workspace deactivated' },
    { lifecycleTracker: tracker, deadSlotReapConfig: reapCfg },
  )
  assert.equal(sumCodexOrg.auto_stop?.state, 'pending')
  assert.ok(ended.some((e) => e.slotId === 'vm-codex-org' && e.provider === 'openai' && e.status === 'banned'))

  // 4. Codex grant dead via markCodexGrantDead -> revoked + auto_stop pending; persistCodexCredentialState(error: null) cancels
  const vmCodexRev = markCodexGrantDead(
    root,
    'vm-codex-rev',
    { description: 'token_revoked', status: 401 },
    { lifecycleTracker: tracker, deadSlotReapConfig: reapCfg },
  )
  assert.equal(summarizeVm(vmCodexRev).auto_stop?.state, 'pending')
  assert.ok(ended.some((e) => e.slotId === 'vm-codex-rev' && e.provider === 'openai' && e.status === 'revoked'))
  assert.ok(events.some((e) => e.slotId === 'vm-codex-rev' && e.eventType === 'auto_close_scheduled'))

  const recoveredCodex = persistCodexCredentialState(root, 'vm-codex-rev', {
    error: null,
    lifecycleTracker: tracker,
    actor: 'admin',
  })
  assert.equal(summarizeVm(recoveredCodex).auto_stop, null)
  assert.ok(events.some((e) => e.slotId === 'vm-codex-rev' && e.eventType === 'auto_close_cancelled'))
})

test('shared Codex kernel diagnosis probes shared socket + account health without per-slot socket (#3850)', async () => {
  const http = await import('node:http')
  const vm = {
    id: 'vm-codex-shared',
    status: 'running',
    platform: 'openai',
    family: 'codex',
    runtime: { type: 'host' },
    codex: { has_access: true, has_refresh: true },
    proxy: SOCKS,
  }
  const root = project([vm])
  const sharedRunDir = path.join(root, 'vms', 'run')
  fs.mkdirSync(sharedRunDir, { recursive: true })
  const sharedSock = path.join(sharedRunDir, 'codex-shared-kernel.sock')
  const sharedToken = path.join(sharedRunDir, 'codex-shared-kernel.token')
  fs.writeFileSync(sharedToken, 'shared-test-token\n')

  let daemonHealthStatus = 200
  let accountHealthHandler = () => ({
    status: 200,
    body: {
      ok: true,
      ref: vm.id,
      state: 'ready',
      credential: 'ok',
      proxy_ok: true,
      inflight: 0,
      last_error: null,
    },
  })

  const server = http.createServer((req, res) => {
    if (req.url === '/internal/health') {
      res.writeHead(daemonHealthStatus, { 'content-type': 'application/json' })
      res.end(
        JSON.stringify(
          daemonHealthStatus === 200
            ? { ok: true, abi: 2, registry_state: 'ready', worker_version: '0.5.6', accounts: 1 }
            : { ok: false, error: 'daemon_unhealthy' },
        ),
      )
      return
    }
    if (req.url === `/internal/v1/accounts/${encodeURIComponent(vm.id)}/health`) {
      const reply = accountHealthHandler()
      res.writeHead(reply.status, { 'content-type': 'application/json' })
      res.end(JSON.stringify(reply.body))
      return
    }
    res.writeHead(404)
    res.end('{}')
  })
  await new Promise((resolve) => server.listen(sharedSock, resolve))

  try {
    const baseProbes = {
      ...healthyProbes(),
      // Real shared probes (do not stub codexSharedHealth / codexSharedAccountHealth).
      codexMode: () => 'shared',
      sharedCodexInfo: () => ({ mode: 'shared', running: true, abi: 2, socketPath: null, tokenPath: null }),
      codexTracked: () => true,
      computerProfile: () => ({
        platform: 'linux',
        fingerprint_rev: 1,
        device: { installation_id: '11111111-2222-4333-8444-555555555555' },
      }),
    }
    // Remove stubbed codexHealth so real probes would fail if per-slot socket were probed.
    delete baseProbes.codexHealth

    // 1. Shared healthy + account ready + NO per-slot socket -> ok
    const okDiag = await diagnoseSlotServices(vm, { projectRoot: root, probes: baseProbes })
    const okKernel = okDiag.checks.find((c) => c.id === 'kernel')
    assert.equal(okDiag.ok, true)
    assert.equal(okKernel.status, 'ok')
    assert.equal(okKernel.code, null)
    assert.equal(okKernel.detail.mode, 'shared')
    assert.equal(okKernel.detail.abi, 2)

    // 2. Shared healthy + account unhealthy (proxy_ok: false, secret in last_error) -> codex_kernel_down, secret masked
    accountHealthHandler = () => ({
      status: 200,
      body: {
        ok: false,
        ref: vm.id,
        state: 'failing',
        credential: 'ok',
        proxy_ok: false,
        last_error: 'Authorization: Bearer sk-secret-token-xyz',
      },
    })
    const tenantBad = await diagnoseSlotServices(vm, { projectRoot: root, probes: baseProbes, internal: false })
    const tenantKernel = tenantBad.checks.find((c) => c.id === 'kernel')
    assert.equal(tenantBad.ok, false)
    assert.equal(tenantBad.first_failure, 'kernel')
    assert.equal(tenantKernel.status, 'error')
    assert.equal(tenantKernel.code, 'codex_kernel_down')
    assert.equal(tenantKernel.detail.proxy_ok, false)
    assert.equal(tenantKernel.detail.last_error, undefined)
    assert.doesNotMatch(tenantKernel.message, /sk-secret-token-xyz/)

    const adminBad = await diagnoseSlotServices(vm, { projectRoot: root, probes: baseProbes, internal: true })
    const adminKernel = adminBad.checks.find((c) => c.id === 'kernel')
    assert.equal(adminKernel.code, 'codex_kernel_down')
    assert.match(adminKernel.message, /\*\*\*/)
    assert.doesNotMatch(adminKernel.message, /sk-secret-token-xyz/)

    // 3. Shared healthy + account 404: tracked -> error; untracked idle slot -> warn codex_kernel_idle
    accountHealthHandler = () => ({ status: 404, body: { ok: false, code: 'account_not_found' } })
    const trackedMissing = await diagnoseSlotServices(vm, { projectRoot: root, probes: baseProbes })
    assert.equal(trackedMissing.checks.find((c) => c.id === 'kernel').code, 'codex_kernel_down')

    const idleUntracked = await diagnoseSlotServices(vm, {
      projectRoot: root,
      probes: { ...baseProbes, codexTracked: () => false },
    })
    const idleKernel = idleUntracked.checks.find((c) => c.id === 'kernel')
    assert.equal(idleUntracked.ok, true)
    assert.equal(idleKernel.status, 'warn')
    assert.equal(idleKernel.code, 'codex_kernel_idle')

    // 3b. A credential that is `refreshing` is transient and the kernel keeps `ok: true`; it must not read as down.
    //     Each case violates only one rule: a refreshing credential is fine, a reauth_required one is not.
    accountHealthHandler = () => ({
      status: 200,
      body: { ok: true, ref: vm.id, state: 'ready', credential: 'refreshing', proxy_ok: true, last_error: null },
    })
    const refreshing = await diagnoseSlotServices(vm, { projectRoot: root, probes: baseProbes })
    const refreshingKernel = refreshing.checks.find((c) => c.id === 'kernel')
    assert.equal(refreshing.ok, true)
    assert.equal(refreshingKernel.status, 'ok')
    assert.equal(refreshingKernel.code, null)
    accountHealthHandler = () => ({
      status: 200,
      body: {
        ok: false,
        ref: vm.id,
        state: 'failing',
        credential: 'reauth_required',
        proxy_ok: true,
        last_error: null,
      },
    })
    const reauth = await diagnoseSlotServices(vm, { projectRoot: root, probes: baseProbes })
    const reauthKernel = reauth.checks.find((c) => c.id === 'kernel')
    assert.equal(reauthKernel.status, 'error')
    assert.equal(reauthKernel.code, 'codex_kernel_down')
    assert.match(reauthKernel.message, /凭证=reauth_required/)
    accountHealthHandler = () => ({ status: 404, body: { ok: false, code: 'account_not_found' } })
    // 3c. Each unhealthy signal alone (everything else healthy) must be enough, and a non-200 account probe is an error
    //     even when its body carries no health fields.
    const healthyBody = { ok: true, ref: vm.id, state: 'ready', credential: 'ok', proxy_ok: true, last_error: null }
    for (const [label, reply, message] of [
      ['ok=false', { status: 200, body: { ...healthyBody, ok: false } }],
      ['proxy_ok=false', { status: 200, body: { ...healthyBody, proxy_ok: false } }],
      ['credential=missing', { status: 200, body: { ...healthyBody, credential: 'missing' } }],
      ['state=draining', { status: 200, body: { ...healthyBody, state: 'draining' } }],
      ['http 500 with top-level code', { status: 500, body: { code: 'internal' } }, /账号探测失败（internal）/],
      ['http 500 without error code', { status: 500, body: {} }, /账号探测失败（http_500）/],
    ]) {
      accountHealthHandler = () => reply
      const diag = await diagnoseSlotServices(vm, { projectRoot: root, probes: baseProbes })
      const kernel = diag.checks.find((c) => c.id === 'kernel')
      assert.equal(kernel.status, 'error', label)
      assert.equal(kernel.code, 'codex_kernel_down', label)
      if (message) assert.match(kernel.message, message, label)
    }

    // 4. ABI 1 (per-slot) mode still probes per-slot health even when shared socket exists
    const perSlotDiag = await diagnoseSlotServices(vm, {
      projectRoot: root,
      probes: {
        ...baseProbes,
        codexMode: () => 'per-slot',
        codexHealth: async () => ({ ok: true, status: 200 }),
      },
    })
    assert.equal(perSlotDiag.ok, true)
    assert.equal(perSlotDiag.checks.find((c) => c.id === 'kernel').status, 'ok')
    assert.equal(perSlotDiag.checks.find((c) => c.id === 'kernel').detail, undefined)

    // 5. Shared daemon down (HTTP 503 and stale socket ECONNREFUSED) -> codex_kernel_down
    daemonHealthStatus = 503
    const errDiag = await diagnoseSlotServices(vm, { projectRoot: root, probes: baseProbes })
    assert.equal(errDiag.ok, false)
    assert.equal(errDiag.checks.find((c) => c.id === 'kernel').code, 'codex_kernel_down')
  } finally {
    await new Promise((resolve) => server.close(resolve))
  }

  // Stale shared socket on disk (ECONNREFUSED) -> codex_kernel_down
  fs.writeFileSync(sharedSock, '')
  const staleDiag = await diagnoseSlotServices(vm, {
    projectRoot: root,
    probes: {
      ...healthyProbes(),
      codexMode: () => 'shared',
      sharedCodexInfo: () => ({ mode: 'shared', running: false, abi: 2, socketPath: null, tokenPath: null }),
      codexTracked: () => false,
    },
  })
  assert.equal(staleDiag.ok, false)
  assert.equal(staleDiag.checks.find((c) => c.id === 'kernel').code, 'codex_kernel_down')
  assert.match(staleDiag.checks.find((c) => c.id === 'kernel').message, /^Codex 共享内核(无应答|探测失败)/)
})

test('shared mode: account 404 but the slot is served by a healthy per-slot kernel is not codex_kernel_down (#4550)', async () => {
  const vm = {
    id: 'vm-example',
    status: 'running',
    platform: 'openai',
    family: 'codex',
    runtime: { type: 'host' },
    codex: { has_access: true, has_refresh: true },
    proxy: { id: 'px-example', kind: 'local' },
    schedulable: true,
  }
  const root = project([vm])
  const readyAccount = { ok: true, status: 200, state: 'ready', credential: 'ok', proxy_ok: true }
  const unknownAccount = { ok: false, status: 404, code: 'account_unknown' }
  const run = async ({ mode = 'shared', tracked = true, account = unknownAccount, perSlot } = {}) => {
    const calls = { codexHealth: [], accountHealth: 0 }
    const probes = {
      ...healthyProbes(),
      codexMode: () => mode,
      sharedCodexInfo: () => ({ abi: 2, running: true, socketPath: 'mock.sock' }),
      codexTracked: () => tracked,
      codexSharedHealth: async () => ({ ok: true, status: 200, abi: 2, registry_state: 'ready' }),
      codexSharedAccountHealth: async () => {
        calls.accountHealth++
        return account
      },
      codexHealth: async (exec) => {
        calls.codexHealth.push(exec)
        if (perSlot === null) throw new Error('probe failed')
        return perSlot ?? { ok: true, status: 200, abi: 1, proxy_ok: true }
      },
      computerProfile: () => ({ device: { installation_id: 'fixture' } }),
    }
    const d = await diagnoseSlotServices(vm, { projectRoot: root, probes })
    return { d, kernel: d.checks.find((c) => c.id === 'kernel'), calls }
  }

  // Exact repro from #4550: shared daemon up, account 404, per-slot kernel healthy.
  for (const mode of ['shared', 'per-slot']) {
    const { d, kernel, calls } = await run({ mode })
    assert.notEqual(kernel.code, 'codex_kernel_down', mode)
    assert.notEqual(kernel.status, 'error', mode)
    assert.equal(d.first_failure, null, mode)
    assert.equal(calls.codexHealth.length, 1, `${mode}: per-slot kernel probed exactly once`)
    assert.equal(calls.codexHealth[0].vmId, vm.id, mode)
  }

  // 1. Shared account registered and healthy -> ok, the per-slot socket is never probed (#3858).
  {
    const { d, kernel, calls } = await run({ account: readyAccount })
    assert.equal(kernel.status, 'ok')
    assert.equal(kernel.code, null)
    assert.equal(kernel.detail.mode, 'shared')
    assert.equal(d.ok, true)
    assert.equal(calls.codexHealth.length, 0)
  }

  // 2. Shared account registered but unhealthy -> codex_kernel_down, no per-slot probe.
  {
    const { kernel, calls } = await run({ account: { ...readyAccount, ok: false, state: 'failing', proxy_ok: false } })
    assert.equal(kernel.status, 'error')
    assert.equal(kernel.code, 'codex_kernel_down')
    assert.equal(kernel.detail.mode, 'shared')
    assert.equal(calls.codexHealth.length, 0)
  }

  // 3. Shared account 404 + per-slot kernel serving and healthy -> warn with the actual mode and the
  //    missing shared registration, never codex_kernel_down.
  {
    const { d, kernel, calls } = await run()
    assert.equal(kernel.status, 'warn')
    assert.equal(kernel.code, 'codex_kernel_per_slot_fallback')
    assert.equal(kernel.detail.mode, 'per-slot')
    assert.equal(kernel.detail.configured_mode, 'shared')
    assert.equal(kernel.detail.shared_account, 'account_unknown')
    assert.equal(kernel.detail.status, 200)
    assert.match(kernel.message, /独立内核/)
    assert.match(kernel.message, /共享内核/)
    assert.equal(d.ok, true)
    assert.equal(d.first_failure, null)
    assert.equal(calls.codexHealth.length, 1)
  }

  // 4. Shared account 404 + tracked but no live per-slot kernel -> codex_kernel_down (shared detail kept).
  for (const [label, perSlot] of [
    ['nothing listening', { ok: false, status: 0, code: 'ENOENT' }],
    ['stale socket', { ok: false, status: 0, code: 'ECONNREFUSED' }],
    ['hung per-slot kernel', { ok: false, status: 0, code: 'worker_timeout' }],
    ['per-slot answers non-200', { ok: false, status: 503 }],
    ['per-slot answers 503 with a version', { ok: false, status: 503, worker_version: '0.5.9' }],
    ['per-slot answers 200 but ok=false', { ok: false, status: 200 }],
    ['per-slot probe throws', null],
  ]) {
    const { d, kernel, calls } = await run({ perSlot })
    assert.equal(kernel.status, 'error', label)
    assert.equal(kernel.code, 'codex_kernel_down', label)
    assert.equal(kernel.detail.mode, 'shared', label)
    assert.equal(kernel.detail.status, 404, label)
    assert.equal(kernel.detail.error_code, 'account_unknown', label)
    assert.equal(d.first_failure, 'kernel', label)
    assert.equal(calls.codexHealth.length, 1, label)
  }

  // 5. Untracked + shared account 404 -> codex_kernel_idle, nothing else probed.
  {
    const { d, kernel, calls } = await run({ tracked: false })
    assert.equal(kernel.status, 'warn')
    assert.equal(kernel.code, 'codex_kernel_idle')
    assert.equal(d.ok, true)
    assert.equal(calls.codexHealth.length, 0)
  }
})

test('shared-mode per-slot fallback diagnosis stays read-only against real sockets (#4550)', async () => {
  const http = await import('node:http')
  const vm = {
    id: 'vm-cx4550',
    status: 'running',
    platform: 'openai',
    family: 'codex',
    runtime: { type: 'host' },
    codex: { has_access: true, has_refresh: true },
    proxy: SOCKS,
  }
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'sr4550-'))
  fs.mkdirSync(path.join(root, 'vms'))
  fs.writeFileSync(path.join(root, 'vms', `${vm.id}.json`), JSON.stringify(vm))
  const sharedRunDir = path.join(root, 'vms', 'run')
  const slotRunDir = path.join(root, 'vms', vm.id, 'run')
  fs.mkdirSync(sharedRunDir, { recursive: true })
  fs.mkdirSync(slotRunDir, { recursive: true })
  fs.writeFileSync(path.join(sharedRunDir, 'codex-shared-kernel.token'), 'shared-test-token\n')
  const sharedSock = path.join(sharedRunDir, 'codex-shared-kernel.sock')
  const slotSock = path.join(slotRunDir, 'codex-kernel.sock')
  const seen = { shared: [], perSlot: [] }
  const json = (res, status, body) => {
    res.writeHead(status, { 'content-type': 'application/json' })
    res.end(JSON.stringify(body))
  }
  const shared = http.createServer((req, res) => {
    seen.shared.push(`${req.method} ${req.url}`)
    if (req.url === '/internal/health') return json(res, 200, { ok: true, abi: 2, registry_state: 'ready' })
    return json(res, 404, { ok: false, code: 'account_unknown' })
  })
  const perSlot = http.createServer((req, res) => {
    seen.perSlot.push(`${req.method} ${req.url}`)
    json(res, 200, { ok: true, abi: 1, proxy_ok: true, worker_version: '0.5.9' })
  })
  await new Promise((resolve) => shared.listen(sharedSock, resolve))
  await new Promise((resolve) => perSlot.listen(slotSock, resolve))
  const snapshot = () => fs.readdirSync(root, { recursive: true }).sort()
  try {
    const before = snapshot()
    // Real codexHealth / codexSharedHealth / codexSharedAccountHealth: only the mode and tracking are stubbed.
    const { codexHealth: _real, ...base } = healthyProbes()
    const d = await diagnoseSlotServices(vm, {
      projectRoot: root,
      probes: {
        ...base,
        codexMode: () => 'shared',
        sharedCodexInfo: () => ({ mode: 'shared', running: true, abi: 2, socketPath: null, tokenPath: null }),
        codexTracked: () => true,
        computerProfile: () => ({ device: { installation_id: 'fixture' } }),
      },
    })
    const kernel = d.checks.find((c) => c.id === 'kernel')
    assert.equal(kernel.code, 'codex_kernel_per_slot_fallback')
    assert.equal(kernel.detail.mode, 'per-slot')
    assert.equal(d.first_failure, null)
    // Only GETs, only health endpoints: no registration, no kernel start, no file written or removed.
    assert.ok(
      seen.shared.every((r) => r.startsWith('GET ')),
      seen.shared.join(', '),
    )
    assert.ok(
      seen.perSlot.length >= 1 && seen.perSlot.every((r) => r === 'GET /internal/health'),
      seen.perSlot.join(', '),
    )
    assert.deepEqual(snapshot(), before)
  } finally {
    await new Promise((resolve) => shared.close(resolve))
    await new Promise((resolve) => perSlot.close(resolve))
  }
})

test('P1-1: per-slot fallback rejects shared owner, aliased socket, symlink, and ABI 2 health (#4550)', async () => {
  const http = await import('node:http')
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'sr4550-p11-'))
  const sharedRunDir = path.join(root, 'vms', 'run')
  const slotRunDir = path.join(root, 'vms', 'vm-alias', 'run')
  fs.mkdirSync(sharedRunDir, { recursive: true })
  fs.mkdirSync(slotRunDir, { recursive: true })
  fs.writeFileSync(path.join(sharedRunDir, 'codex-shared-kernel.token'), 'shared-test-token\n')
  const sharedSock = path.join(sharedRunDir, 'codex-shared-kernel.sock')
  const slotSock = path.join(slotRunDir, 'codex-kernel.sock')

  let sharedHealthHits = 0
  const sendJson = (res, status, body) => {
    res.writeHead(status, { 'content-type': 'application/json' })
    res.end(JSON.stringify(body))
  }
  const shared = http.createServer((req, res) => {
    if (req.url === '/internal/health') {
      sharedHealthHits += 1
      return sendJson(res, 200, {
        ok: true,
        abi: 2,
        registry_state: 'ready',
        accounts: { total: 0, ready: 0, failing: 0 },
      })
    }
    return sendJson(res, 404, { error: { code: 'account_unknown', message: 'unknown account vm-alias' } })
  })
  await new Promise((resolve) => shared.listen(sharedSock, resolve))

  const baseVm = {
    id: 'vm-alias',
    status: 'running',
    platform: 'openai',
    family: 'codex',
    runtime: { type: 'host' },
    codex: { has_access: true, has_refresh: true },
    proxy: SOCKS,
  }
  const { codexHealth: _real, ...baseProbes } = healthyProbes()
  const makeProbes = (owner) => ({
    ...baseProbes,
    codexMode: () => 'shared',
    sharedCodexInfo: () => ({ mode: 'shared', running: true, abi: 2, socketPath: sharedSock, tokenPath: null }),
    codexTracked: () => true,
    codexOwner: () => owner,
    computerProfile: () => ({ device: { installation_id: 'fixture' } }),
  })

  try {
    // 1. owner=shared + runtime.codex_kernel_socket aliased to sharedSock must not probe shared as per-slot.
    const aliasedVm = { ...baseVm, runtime: { type: 'host', codex_kernel_socket: sharedSock } }
    sharedHealthHits = 0
    const d1 = await diagnoseSlotServices(aliasedVm, { projectRoot: root, probes: makeProbes('shared') })
    const k1 = d1.checks.find((c) => c.id === 'kernel')
    assert.equal(d1.ok, false)
    assert.equal(d1.first_failure, 'kernel')
    assert.equal(k1.status, 'error')
    assert.equal(k1.code, 'codex_kernel_down')
    assert.equal(k1.detail.mode, 'shared')
    assert.equal(k1.detail.error_code, 'account_unknown')
    assert.equal(sharedHealthHits, 1, 'only the shared daemon health probe may hit sharedSock')

    // 2. Even with owner=per-slot, runtime.codex_kernel_socket aliased to sharedSock must be rejected.
    sharedHealthHits = 0
    const d2 = await diagnoseSlotServices(aliasedVm, { projectRoot: root, probes: makeProbes('per-slot') })
    const k2 = d2.checks.find((c) => c.id === 'kernel')
    assert.equal(d2.ok, false)
    assert.equal(k2.status, 'error')
    assert.equal(k2.code, 'codex_kernel_down')
    assert.equal(sharedHealthHits, 1)

    // 3. Symlink at per-slot socket path pointing to sharedSock must be rejected.
    fs.symlinkSync(sharedSock, slotSock)
    sharedHealthHits = 0
    const d3 = await diagnoseSlotServices(baseVm, { projectRoot: root, probes: makeProbes('per-slot') })
    const k3 = d3.checks.find((c) => c.id === 'kernel')
    assert.equal(d3.ok, false)
    assert.equal(k3.status, 'error')
    assert.equal(k3.code, 'codex_kernel_down')
    assert.equal(sharedHealthHits, 1)
    fs.unlinkSync(slotSock)

    // 4. Separate per-slot listener returning shared-daemon ABI 2 health or mismatched vm_id must be rejected.
    for (const [label, body] of [
      ['shared abi 2 health', { ok: true, abi: 2, registry_state: 'ready', accounts: { total: 1 } }],
      ['mismatched vm_id', { ok: true, abi: 1, vm_id: 'vm-other' }],
    ]) {
      const imposter = http.createServer((_req, res) => sendJson(res, 200, body))
      await new Promise((resolve) => imposter.listen(slotSock, resolve))
      try {
        const d4 = await diagnoseSlotServices(baseVm, { projectRoot: root, probes: makeProbes('per-slot') })
        const k4 = d4.checks.find((c) => c.id === 'kernel')
        assert.equal(d4.ok, false, label)
        assert.equal(k4.status, 'error', label)
        assert.equal(k4.code, 'codex_kernel_down', label)
      } finally {
        await new Promise((resolve) => imposter.close(resolve))
        fs.rmSync(slotSock, { force: true })
      }
    }
  } finally {
    await new Promise((resolve) => shared.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('P1-2: 503 ok:true, 204, and 200 invalid/empty JSON fail health and block recover reset (#4550)', async () => {
  const http = await import('node:http')
  const vm = {
    id: 'vm-bad-health',
    status: 'running',
    platform: 'openai',
    family: 'codex',
    runtime: { type: 'host' },
    codex: { has_access: true, has_refresh: true },
    proxy: SOCKS,
    schedulable: false,
    unschedulable: { reason: 'runtime_start_failed' },
  }
  const root = project([vm])
  const sharedRunDir = path.join(root, 'vms', 'run')
  const slotRunDir = path.join(root, 'vms', vm.id, 'run')
  fs.mkdirSync(sharedRunDir, { recursive: true })
  fs.mkdirSync(slotRunDir, { recursive: true })
  fs.writeFileSync(path.join(sharedRunDir, 'codex-shared-kernel.token'), 'shared-tok\n')
  const sharedSock = path.join(sharedRunDir, 'codex-shared-kernel.sock')
  const slotSock = path.join(slotRunDir, 'codex-kernel.sock')

  let perSlotReply = { status: 503, body: JSON.stringify({ ok: true, abi: 1 }) }
  const shared = http.createServer((req, res) => {
    res.writeHead(req.url === '/internal/health' ? 200 : 404, { 'content-type': 'application/json' })
    res.end(
      JSON.stringify(
        req.url === '/internal/health'
          ? { ok: true, abi: 2, registry_state: 'ready' }
          : { error: { code: 'account_unknown', message: 'unknown account' } },
      ),
    )
  })
  const perSlot = http.createServer((_req, res) => {
    res.writeHead(perSlotReply.status, { 'content-type': 'application/json' })
    res.end(perSlotReply.body)
  })
  await new Promise((resolve) => shared.listen(sharedSock, resolve))
  await new Promise((resolve) => perSlot.listen(slotSock, resolve))

  const { codexHealth: _real, ...baseProbes } = healthyProbes()
  const probesFor = (mode) => ({
    ...baseProbes,
    codexMode: () => mode,
    sharedCodexInfo: () => ({ mode: 'shared', running: true, abi: 2, socketPath: sharedSock, tokenPath: null }),
    codexTracked: () => true,
    codexOwner: () => 'per-slot',
    computerProfile: () => ({ device: { installation_id: 'fixture' } }),
  })

  try {
    for (const [label, reply] of [
      ['503 with ok:true', { status: 503, body: JSON.stringify({ ok: true, abi: 1 }) }],
      ['204 empty body', { status: 204, body: '' }],
      ['200 invalid json', { status: 200, body: '<html>bad gateway</html>' }],
      ['200 empty body', { status: 200, body: '' }],
      ['200 missing ok:true', { status: 200, body: JSON.stringify({ abi: 1, proxy_ok: true }) }],
    ]) {
      perSlotReply = reply
      for (const mode of ['shared', 'per-slot']) {
        const d = await diagnoseSlotServices(vm, { projectRoot: root, probes: probesFor(mode) })
        const k = d.checks.find((c) => c.id === 'kernel')
        assert.equal(d.ok, false, `${mode} ${label}`)
        assert.equal(k.status, 'error', `${mode} ${label}`)
        assert.equal(k.code, 'codex_kernel_down', `${mode} ${label}`)
      }
    }

    // Recovery must NOT reset watchdog or clear unschedulable when per-slot returns 503 + ok:true.
    perSlotReply = { status: 503, body: JSON.stringify({ ok: true, abi: 1 }) }
    const { events, watchdog } = recorder()
    const rec = await recoverSlot({
      projectRoot: root,
      id: vm.id,
      proxyPool: {},
      watchdog,
      ops: {
        stopSlot: async () => ({ ok: true, action: 'stopped' }),
        powerOn: async () => ({ ok: true, boot: { ok: true, host: true, kernel: { ok: true } } }),
        diagnose: (current) => diagnoseSlotServices(current, { projectRoot: root, probes: probesFor('shared') }),
        settleMs: 0,
      },
    })
    assert.equal(rec.ok, true)
    assert.equal(rec.report.ok, false, 'unhealthy 503 ok:true must fail recovery diagnosis')
    assert.equal(
      events.some((e) => e.startsWith('reset:')),
      false,
      'watchdog must not be reset on unhealthy per-slot kernel',
    )
    const after = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${vm.id}.json`), 'utf8'))
    assert.equal(after.unschedulable?.reason, 'runtime_start_failed', 'unschedulable must remain set')
  } finally {
    await new Promise((resolve) => shared.close(resolve))
    await new Promise((resolve) => perSlot.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('P2-2: shared 404 preserves top-level code and 0.5.9 nested error.code (#4550)', async () => {
  const http = await import('node:http')
  const vm = {
    id: 'vm-errcode',
    status: 'running',
    platform: 'openai',
    family: 'codex',
    runtime: { type: 'host' },
    codex: { has_access: true, has_refresh: true },
    proxy: SOCKS,
  }
  const root = project([vm])
  const sharedRunDir = path.join(root, 'vms', 'run')
  const slotRunDir = path.join(root, 'vms', vm.id, 'run')
  fs.mkdirSync(sharedRunDir, { recursive: true })
  fs.mkdirSync(slotRunDir, { recursive: true })
  fs.writeFileSync(path.join(sharedRunDir, 'codex-shared-kernel.token'), 'shared-tok\n')
  const sharedSock = path.join(sharedRunDir, 'codex-shared-kernel.sock')
  const slotSock = path.join(slotRunDir, 'codex-kernel.sock')

  let notFoundBody = { ok: false, code: 'account_unknown' }
  const shared = http.createServer((req, res) => {
    res.writeHead(req.url === '/internal/health' ? 200 : 404, { 'content-type': 'application/json' })
    res.end(
      JSON.stringify(
        req.url === '/internal/health' ? { ok: true, abi: 2, registry_state: 'ready' } : notFoundBody,
      ),
    )
  })
  const perSlot = http.createServer((_req, res) => {
    res.writeHead(200, { 'content-type': 'application/json' })
    res.end(JSON.stringify({ ok: true, abi: 1, vm_id: vm.id, proxy_ok: true }))
  })
  await new Promise((resolve) => shared.listen(sharedSock, resolve))
  await new Promise((resolve) => perSlot.listen(slotSock, resolve))

  const { codexHealth: _real, ...baseProbes } = healthyProbes()
  const probes = {
    ...baseProbes,
    codexMode: () => 'shared',
    sharedCodexInfo: () => ({ mode: 'shared', running: true, abi: 2, socketPath: sharedSock, tokenPath: null }),
    codexTracked: () => true,
    codexOwner: () => 'per-slot',
    computerProfile: () => ({ device: { installation_id: 'fixture' } }),
  }

  try {
    for (const [label, body] of [
      ['top-level code', { ok: false, code: 'account_unknown' }],
      ['0.5.9 nested error.code', { error: { code: 'account_unknown', message: 'unknown account vm-errcode' } }],
    ]) {
      notFoundBody = body
      const d = await diagnoseSlotServices(vm, { projectRoot: root, probes })
      const k = d.checks.find((c) => c.id === 'kernel')
      assert.equal(k.code, 'codex_kernel_per_slot_fallback', label)
      assert.equal(k.detail.shared_account, 'account_unknown', `${label}: must not collapse to http_404`)
    }
  } finally {
    await new Promise((resolve) => shared.close(resolve))
    await new Promise((resolve) => perSlot.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('follow-up P1: missing shared socket enforces per-slot identity and blocks recover reset (#4550)', async () => {
  const http = await import('node:http')
  const vm = {
    id: 'vm-no-shared',
    status: 'running',
    platform: 'openai',
    family: 'codex',
    runtime: { type: 'host' },
    codex: { has_access: true, has_refresh: true },
    proxy: SOCKS,
    schedulable: false,
    unschedulable: { reason: 'runtime_start_failed' },
  }
  const root = project([vm])
  const slotRunDir = path.join(root, 'vms', vm.id, 'run')
  fs.mkdirSync(slotRunDir, { recursive: true })
  const slotSock = path.join(slotRunDir, 'codex-kernel.sock')

  let replyBody = { ok: true, abi: 1, vm_id: 'vm-other' }
  const perSlot = http.createServer((_req, res) => {
    res.writeHead(200, { 'content-type': 'application/json' })
    res.end(JSON.stringify(replyBody))
  })
  await new Promise((resolve) => perSlot.listen(slotSock, resolve))

  const { codexHealth: _real, ...baseProbes } = healthyProbes()
  const probesFor = (mode) => ({
    ...baseProbes,
    codexMode: () => mode,
    sharedCodexInfo: () => ({ mode: 'shared', running: false, abi: 2, socketPath: null, tokenPath: null }),
    codexTracked: () => true,
    codexOwner: () => 'per-slot',
    computerProfile: () => ({ device: { installation_id: 'fixture' } }),
  })

  try {
    for (const [label, body] of [
      ['wrong vm_id', { ok: true, abi: 1, vm_id: 'vm-other' }],
      ['shared ABI 2 daemon', { ok: true, abi: 2, registry_state: 'ready', accounts: { total: 1 } }],
    ]) {
      replyBody = body
      for (const mode of ['shared', 'per-slot']) {
        const d = await diagnoseSlotServices(vm, { projectRoot: root, probes: probesFor(mode) })
        const k = d.checks.find((c) => c.id === 'kernel')
        assert.equal(d.ok, false, `${mode} ${label}`)
        assert.equal(d.first_failure, 'kernel', `${mode} ${label}`)
        assert.equal(k.status, 'error', `${mode} ${label}`)
        assert.equal(k.code, 'codex_kernel_down', `${mode} ${label}`)
      }
    }

    // Recovery must NOT reset watchdog or clear unschedulable when per-slot returns wrong vm_id.
    replyBody = { ok: true, abi: 1, vm_id: 'vm-other' }
    const { events, watchdog } = recorder()
    const rec = await recoverSlot({
      projectRoot: root,
      id: vm.id,
      proxyPool: {},
      watchdog,
      ops: {
        stopSlot: async () => ({ ok: true, action: 'stopped' }),
        powerOn: async () => ({ ok: true, boot: { ok: true, host: true, kernel: { ok: true } } }),
        diagnose: (current) => diagnoseSlotServices(current, { projectRoot: root, probes: probesFor('shared') }),
        settleMs: 0,
      },
    })
    assert.equal(rec.ok, true)
    assert.equal(rec.report.ok, false)
    assert.equal(
      events.some((e) => e.startsWith('reset:')),
      false,
      'watchdog must not be reset on wrong-vm per-slot identity',
    )
    const after = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${vm.id}.json`), 'utf8'))
    assert.equal(after.unschedulable?.reason, 'runtime_start_failed')
  } finally {
    await new Promise((resolve) => perSlot.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('follow-up P1: top-level kernel_socket shared alias rejects stale per-slot listener (#4550)', async () => {
  const http = await import('node:http')
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'sr4550-ks-'))
  const sharedRunDir = path.join(root, 'vms', 'run')
  const slotRunDir = path.join(root, 'vms', 'vm-top-ks', 'run')
  fs.mkdirSync(sharedRunDir, { recursive: true })
  fs.mkdirSync(slotRunDir, { recursive: true })
  fs.writeFileSync(path.join(sharedRunDir, 'codex-shared-kernel.token'), 'shared-tok\n')
  const sharedSock = path.join(sharedRunDir, 'codex-shared-kernel.sock')
  const slotSock = path.join(slotRunDir, 'codex-kernel.sock')

  let perSlotHits = 0
  const shared = http.createServer((req, res) => {
    res.writeHead(req.url === '/internal/health' ? 200 : 404, { 'content-type': 'application/json' })
    res.end(
      JSON.stringify(
        req.url === '/internal/health'
          ? { ok: true, abi: 2, registry_state: 'ready' }
          : { error: { code: 'account_unknown', message: 'unknown account vm-top-ks' } },
      ),
    )
  })
  const stalePerSlot = http.createServer((_req, res) => {
    perSlotHits += 1
    res.writeHead(200, { 'content-type': 'application/json' })
    res.end(JSON.stringify({ ok: true, abi: 1, vm_id: 'vm-top-ks', proxy_ok: true }))
  })
  await new Promise((resolve) => shared.listen(sharedSock, resolve))
  await new Promise((resolve) => stalePerSlot.listen(slotSock, resolve))

  const vm = {
    id: 'vm-top-ks',
    status: 'running',
    platform: 'openai',
    family: 'codex',
    kernel_socket: sharedSock,
    runtime: { type: 'host' },
    codex: { has_access: true, has_refresh: true },
    proxy: SOCKS,
  }
  const { codexHealth: _real, ...baseProbes } = healthyProbes()
  const probes = {
    ...baseProbes,
    codexMode: () => 'shared',
    sharedCodexInfo: () => ({ mode: 'shared', running: true, abi: 2, socketPath: sharedSock, tokenPath: null }),
    codexTracked: () => true,
    codexOwner: () => 'per-slot',
    computerProfile: () => ({ device: { installation_id: 'fixture' } }),
  }

  try {
    const d = await diagnoseSlotServices(vm, { projectRoot: root, probes })
    const k = d.checks.find((c) => c.id === 'kernel')
    assert.equal(d.ok, false)
    assert.equal(d.first_failure, 'kernel')
    assert.equal(k.status, 'error')
    assert.equal(k.code, 'codex_kernel_down')
    assert.equal(perSlotHits, 0, 'stale per-slot listener must not be probed when kernel_socket points to shared')
  } finally {
    await new Promise((resolve) => shared.close(resolve))
    await new Promise((resolve) => stalePerSlot.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  }
})
