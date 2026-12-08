import test from 'node:test'
import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { runFleetUpdate, fleetStatus, isWorkerProcessUp, applyNativeTelemetry } from '../../src/lib/vm/fleet-update.mjs'
import { readSlotProcessStatus } from '../../src/lib/vm/slot-process-status.mjs'
import { readCragTelemetryAudit } from '../../src/lib/transport/rust-kernel-client.mjs'

function writeSlot(root, id, extra = {}) {
  const dir = path.join(root, 'vms')
  fs.mkdirSync(dir, { recursive: true })
  fs.writeFileSync(
    path.join(dir, `${id}.json`),
    JSON.stringify({
      id,
      name: id.replace('vm-', ''),
      status: 'running',
      runtime: { type: 'docker', worker: 'go' },
      fingerprint: { device_id: id, session_id: 's' },
      ...extra,
    }),
  )
}

test('fleet roll reloads then collects every target', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-fleet-'))
  writeSlot(root, 'vm-01')
  writeSlot(root, 'vm-02')
  writeSlot(root, 'vm-03', { runtime: { type: 'kvm' } })
  const reloads = []
  const collects = []
  const report = await runFleetUpdate(root, {
    action: 'roll',
    concurrency: 2,
    reloadFn: (vm) => {
      reloads.push(vm.id)
      return { ok: true, action: 'reloaded' }
    },
    collectFn: async (_root, vm) => {
      collects.push(vm.id)
      return { ok: true, id: vm.id }
    },
    healthFn: async () => ({ ok: true, status: 'ready' }),
    readyTimeoutMs: 50,
  })
  assert.equal(report.total, 3)
  assert.equal(report.ok_count, 3)
  assert.equal(report.failed_count, 0)
  assert.deepEqual(reloads.sort(), ['vm-01', 'vm-02', 'vm-03'])
  assert.deepEqual(collects.sort(), ['vm-01', 'vm-02', 'vm-03'])
  fs.rmSync(root, { recursive: true, force: true })
})

test('fleet reload awaits engine-aware runtime and passes routing', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-fleet-rust-'))
  writeSlot(root, 'vm-13', { inference_engine: 'rust' })
  const routing = { inference: { engine: 'rust' } }
  const events = []
  const report = await runFleetUpdate(root, {
    action: 'roll',
    routing,
    reloadFn: async (vm, projectRoot, opts) => {
      await new Promise((resolve) => setTimeout(resolve, 5))
      events.push(['reload', vm.id, projectRoot, opts.routing])
      return { ok: true, action: 'reloaded', rust_ok: true }
    },
    collectFn: async () => {
      events.push(['collect'])
      return { ok: true, id: 'vm-13' }
    },
    healthFn: async () => ({ ok: true, status: 'ready' }),
    readyTimeoutMs: 50,
  })
  assert.equal(report.ok_count, 1)
  assert.deepEqual(events[0], ['reload', 'vm-13', root, routing])
  assert.deepEqual(events[1], ['collect'])
  fs.rmSync(root, { recursive: true, force: true })
})

test('degraded worker without OAuth still counts as up', () => {
  assert.equal(isWorkerProcessUp({ ok: false, status: 'degraded', vm_id: 'vm-02' }), true)
  assert.equal(isWorkerProcessUp({ code: 'worker_unavailable' }), false)
})

test('fleet collect skips reload', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-fleet-c-'))
  writeSlot(root, 'vm-01')
  let reloads = 0
  const report = await runFleetUpdate(root, {
    action: 'collect',
    reloadFn: () => {
      reloads += 1
      return { ok: true }
    },
    collectFn: async () => ({ ok: true, id: 'vm-01' }),
    healthFn: async () => ({ ok: true }),
  })
  assert.equal(reloads, 0)
  assert.equal(report.ok_count, 1)
  assert.equal(fleetStatus(root)[0].id, 'vm-01')
  fs.rmSync(root, { recursive: true, force: true })
})

test('fleet collection bounds concurrency and visits every slot', { timeout: 2000 }, async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-fleet-concurrency-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  for (const id of ['vm-01', 'vm-02', 'vm-03', 'vm-04']) writeSlot(root, id)
  let release
  const gate = new Promise((resolve) => {
    release = resolve
  })
  let notifyStarted
  const started = new Promise((resolve) => {
    notifyStarted = resolve
  })
  const collected = []
  let active = 0
  let peak = 0
  const pending = runFleetUpdate(root, {
    action: 'collect',
    concurrency: 2,
    collectFn: async (_root, vm) => {
      collected.push(vm.id)
      active += 1
      peak = Math.max(peak, active)
      if (collected.length === 2) notifyStarted()
      await gate
      active -= 1
      return { ok: true, id: vm.id }
    },
  })
  try {
    await started
    assert.equal(active, 2)
    assert.equal(collected.length, 2, 'queued slots must wait for a free worker')
  } finally {
    release()
  }
  const report = await pending
  assert.equal(peak, 2)
  assert.equal(active, 0)
  assert.deepEqual(collected.sort(), ['vm-01', 'vm-02', 'vm-03', 'vm-04'])
  assert.equal(report.total, 4)
  assert.equal(report.ok_count, 4)
  assert.equal(report.failed_count, 0)
})

test('native telemetry publication uses the current stored VM kind and reports unsupported without writes', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-fleet-current-kind-'))
  try {
    writeSlot(root, 'vm-01', { family: 'codex', seed_policy: { telemetry_disabled: true } })
    const file = path.join(root, 'vms', 'vm-01.json')
    const before = fs.readFileSync(file, 'utf8')
    const result = await applyNativeTelemetry({
      projectRoot: root,
      vm: { id: 'vm-01', family: 'claude', seed_policy: { telemetry_disabled: false } },
    })
    assert.equal(result.ok, false)
    assert.equal(result.supported, false)
    assert.equal(result.state, 'unsupported')
    assert.equal(result.code, 'telemetry_unsupported')
    assert.equal(result.wrote, false)
    assert.equal(result.published, false)
    assert.equal(result.applied, false)
    assert.equal(fs.readFileSync(file, 'utf8'), before)
    assert.equal(fs.existsSync(path.join(root, 'vms', 'vm-01', 'cli-home')), false)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('CRAG telemetry publishes settings, uses authenticated apply, and restores scheduling after restart', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-crag-telemetry-'))
  const id = 'vm-01'
  const slotDir = path.join(root, 'vms', id)
  const runDir = path.join(slotDir, 'run')
  const settingsPath = path.join(slotDir, 'cli-home', '.claude', 'settings.json')
  const vmPath = path.join(root, 'vms', `${id}.json`)
  const read = (file) => JSON.parse(fs.readFileSync(file, 'utf8'))
  writeSlot(root, id, { dataplane: 'crag', schedulable: true, seed_policy: { telemetry_disabled: false } })
  fs.mkdirSync(runDir, { recursive: true })
  fs.writeFileSync(path.join(runDir, 'internal.token'), 'fixture-internal-token')
  fs.writeFileSync(
    path.join(runDir, 'kernel.json'),
    JSON.stringify({ vm_id: id, dataplane: 'crag', runtime_variant: 'crag-v2' }),
  )
  const events = []
  let capability = true
  let active = 0
  let bootEnabled = false
  let nextError = null
  let nextReason = null
  let nextMessage = null
  const server = http.createServer(async (req, res) => {
    res.setHeader('content-type', 'application/json')
    if (req.headers['x-internal-token'] !== 'fixture-internal-token') {
      res.writeHead(401).end('{}')
      return
    }
    if (req.url === '/internal/health') {
      res.end(
        JSON.stringify({
          ok: true,
          runtime_variant: 'crag-v2',
          crag_telemetry_apply_v1: capability,
          active,
          waiting: 0,
          queued: 0,
        }),
      )
      return
    }
    if (req.url !== '/internal/v1/telemetry/apply' || req.method !== 'POST') {
      res.writeHead(404).end('{}')
      return
    }
    let value = ''
    for await (const chunk of req) value += chunk
    const { enabled } = JSON.parse(value)
    events.push(['apply', enabled])
    if (nextError || enabled !== bootEnabled) {
      res.writeHead(409).end(
        JSON.stringify({
          error: {
            type: nextError || 'telemetry_restart_required',
            ...(nextReason ? { reason: nextReason } : {}),
            ...(nextMessage ? { message: nextMessage } : {}),
          },
        }),
      )
      return
    }
    res.end(
      JSON.stringify({ ok: true, applied: true, enabled, scope: 'native_claude_launch', upload_confirmed: false }),
    )
  })
  await new Promise((resolve, reject) => server.once('error', reject).listen(path.join(runDir, 'kernel.sock'), resolve))
  t.after(async () => {
    await new Promise((resolve) => server.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  })
  const vm = { id }
  const probe = () => readSlotProcessStatus({ projectRoot: root, vm: read(vmPath) })
  let running = true
  const lifecycle = {
    watchdog: {
      hold: () => events.push(['hold']),
      release: () => events.push(['release']),
    },
    poolScheduler: { vmInflight: new Map(), healthCache: new Map() },
  }
  const ops = {
    retire: async () => ({ ok: true, running }),
    writeKernelConfig: (projectRoot, record, options) => {
      assert.equal(projectRoot, root)
      assert.equal(record.id, id)
      assert.equal(read(vmPath).schedule_hold.reason, 'maintenance')
      assert.equal(options.publish, false)
      events.push(['write-config'])
    },
    restart: async () => {
      assert.equal(read(vmPath).schedule_hold.reason, 'maintenance')
      assert.equal(read(vmPath).schedulable, false)
      events.push(['restart'])
      bootEnabled =
        read(path.join(path.dirname(settingsPath), 'kin-seed.json')).seed_policy.telemetry_disabled === false
      return { ok: true }
    },
  }
  const apply = () => applyNativeTelemetry({ projectRoot: root, vm, lifecycle, ops })
  const enabled = await apply()
  assert.equal(enabled.ok, true, enabled.error)
  assert.equal(enabled.applied, true)
  assert.equal(enabled.upload_confirmed, false)
  assert.equal(enabled.scope, 'native_claude_launch')
  assert.deepEqual(events.splice(0), [
    ['apply', true],
    ['hold'],
    ['apply', true],
    ['write-config'],
    ['restart'],
    ['apply', true],
    ['release'],
  ])
  assert.equal(read(vmPath).schedulable, true)
  assert.equal(read(vmPath).schedule_hold, undefined)
  assert.equal(read(settingsPath).env.CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC, undefined)
  assert.equal((await apply()).applied, true)
  assert.deepEqual(events.splice(0), [['apply', true]])
  const settingsBeforeProbe = fs.readFileSync(settingsPath, 'utf8')
  const vmBeforeProbe = fs.readFileSync(vmPath, 'utf8')
  assert.deepEqual((await probe()).telemetry, {
    state: 'launch_policy',
    enabled: true,
    error: null,
    upload_confirmed: false,
  })
  assert.deepEqual(events.splice(0), [['apply', true]])
  assert.equal(fs.readFileSync(settingsPath, 'utf8'), settingsBeforeProbe)
  assert.equal(fs.readFileSync(vmPath, 'utf8'), vmBeforeProbe)

  writeSlot(root, id, {
    dataplane: 'crag',
    status: 'paused',
    schedulable: false,
    schedule_off: true,
    seed_policy: { telemetry_disabled: true },
  })
  active = 1
  const beforeRestart = (await probe()).telemetry
  assert.equal(beforeRestart.enabled, null)
  assert.match(beforeRestart.error, /重启 CRAG/)
  assert.deepEqual(events.splice(0), [['apply', false]])
  assert.equal((await apply()).code, 'telemetry_slot_busy')
  assert.equal(
    events.some(([event]) => event === 'restart'),
    false,
  )
  assert.equal(read(vmPath).schedule_off, true)
  assert.equal(read(vmPath).status, 'paused')
  assert.equal(read(vmPath).schedule_hold, undefined)
  events.length = 0
  active = 0
  const configPath = path.join(runDir, 'kernel.json')
  const originalConfig = fs.readFileSync(configPath)
  fs.writeFileSync(configPath, JSON.stringify({ vm_id: id, dataplane: 'wrap' }))
  assert.equal((await apply()).code, 'crag_telemetry_kernel_mismatch')
  assert.equal(
    events.some(([event]) => event === 'restart'),
    false,
  )
  fs.writeFileSync(configPath, originalConfig)
  assert.equal((await apply()).applied, true)
  assert.equal(bootEnabled, false)
  assert.equal(read(settingsPath).env.DISABLE_TELEMETRY, '1')
  assert.equal(read(settingsPath).env.CLAUDE_CODE_DISABLE_TELEMETRY, '1')
  assert.equal(read(vmPath).schedulable, false)
  assert.equal(read(vmPath).status, 'paused')
  events.length = 0
  assert.deepEqual((await probe()).telemetry, {
    state: 'launch_policy',
    enabled: false,
    error: null,
    upload_confirmed: false,
  })
  assert.deepEqual(events.splice(0), [['apply', false]])

  nextError = 'telemetry_native_settings_blocked'
  nextReason = 'guest_source_invalid'
  nextMessage = 'Native guest settings, telemetry allowlist or guest source prevent enabling telemetry'
  const blocked = await apply()
  assert.equal(blocked.code, nextError)
  assert.equal(blocked.reason, 'guest_source_invalid')
  assert.equal(blocked.upstream_message, nextMessage)
  assert.match(blocked.error, /Claude Code 槽内设置或 OS 特征阻止开启遥测/)
  assert.match(blocked.error, /guest_source_invalid/)
  assert.match(blocked.error, /guest source prevent enabling telemetry/)
  assert.deepEqual(events.splice(0), [['apply', false]])

  // Legacy cluster Docker container missing /etc/kin-computer mount: needsRecreate=true
  // drains under maintenance, recreates the container (updating vm.runtime), and re-applies.
  const recreateLifecycle = {
    watchdog: {
      hold: () => events.push(['hold']),
      release: () => events.push(['release']),
    },
    poolScheduler: { vmInflight: new Map(), healthCache: new Map() },
  }
  const recreateResult = await applyNativeTelemetry({
    projectRoot: root,
    vm,
    lifecycle: recreateLifecycle,
    ops: {
      retire: async () => ({ ok: true, running: true, needsRecreate: true }),
      recreate: async () => {
        events.push(['recreate'])
        const latest = read(vmPath)
        latest.runtime = { ...latest.runtime, container_id: 'new-cid-with-mounts' }
        fs.writeFileSync(vmPath, JSON.stringify(latest))
        nextError = null
        nextReason = null
        nextMessage = null
        bootEnabled =
          read(path.join(path.dirname(settingsPath), 'kin-seed.json')).seed_policy.telemetry_disabled === false
        return { ok: true, action: 'reloaded' }
      },
    },
  })
  assert.equal(recreateResult.ok, true, recreateResult.error)
  assert.equal(recreateResult.applied, true)
  assert.equal(recreateResult.restarted, true)
  assert.equal(read(vmPath).runtime.container_id, 'new-cid-with-mounts')
  assert.deepEqual(events.splice(0), [
    ['apply', false],
    ['hold'],
    ['apply', false],
    ['recreate'],
    ['apply', false],
    ['release'],
  ])
  nextError = null
  nextReason = null
  nextMessage = null
  capability = false
  assert.equal((await apply()).code, 'crag_telemetry_apply_unavailable')
  assert.equal((await probe()).telemetry.enabled, null)
  assert.deepEqual(events, [])
  running = false
  writeSlot(root, id, { dataplane: 'crag', status: 'stopped', seed_policy: { telemetry_disabled: false } })
  const stopped = await apply()
  assert.equal(stopped.state, 'stopped')
  assert.equal(stopped.published, true)
  assert.equal(stopped.applied, false)
  for (const key of [
    'DISABLE_TELEMETRY',
    'CLAUDE_CODE_DISABLE_TELEMETRY',
    'DO_NOT_TRACK',
    'CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC',
  ]) {
    assert.equal(Object.hasOwn(read(settingsPath).env, key), false)
  }
  assert.deepEqual(events, [])
})

test('CRAG custom KVM publishes the saved telemetry policy to the running guest before applying it', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-tel-kvm-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const id = 'vm-31'
  const slotDir = path.join(root, 'vms', id)
  const kvmDir = path.join(slotDir, 'kvm')
  const runDir = path.join(slotDir, 'run')
  const presetPath = path.join(kvmDir, 'fingerprint/system/etc/claude-code/managed-settings.d/10-slot-preset.json')
  const legacyPreset = { theme: 'dark', env: { TZ: 'UTC', DISABLE_TELEMETRY: '1', DO_NOT_TRACK: '1' } }
  fs.mkdirSync(path.dirname(presetPath), { recursive: true })
  fs.writeFileSync(presetPath, JSON.stringify(legacyPreset))
  fs.mkdirSync(runDir, { recursive: true })
  fs.writeFileSync(path.join(runDir, 'internal.token'), 'fixture-internal-token')
  const token = 'a'.repeat(64)
  fs.writeFileSync(path.join(kvmDir, '.agent-token'), token)
  const events = []
  let guestPreset = legacyPreset
  let acknowledgePreset = true
  const agent = net.createServer((socket) => {
    let line = ''
    socket.on('data', (chunk) => {
      line += chunk
      if (!line.includes('\n')) return
      const request = JSON.parse(line)
      assert.equal(request.op, 'sync_preset_tz')
      assert.equal(request.token, token)
      assert.equal(request.params.preset_name, '10-slot-preset.json')
      const bytes = Buffer.from(request.params.preset_b64, 'base64')
      const digest = createHash('sha256').update(bytes).digest('hex')
      assert.equal(request.params.preset_sha256, digest)
      events.push('preset')
      if (acknowledgePreset) guestPreset = JSON.parse(bytes)
      socket.end(
        `${JSON.stringify({
          id: request.id,
          ok: true,
          result: acknowledgePreset
            ? { updated: ['managed_preset'], preset_sha256: digest }
            : { updated: ['timezone'] },
        })}\n`,
      )
    })
  })
  const kernel = http.createServer(async (req, res) => {
    if (req.url === '/internal/health') {
      res.end(JSON.stringify({ ok: true, runtime_variant: 'crag-v2', crag_telemetry_apply_v1: true }))
      return
    }
    assert.equal(req.url, '/internal/v1/telemetry/apply')
    let body = ''
    for await (const chunk of req) body += chunk
    const { enabled } = JSON.parse(body)
    events.push('apply')
    res.end(
      JSON.stringify({
        ok: true,
        applied: true,
        enabled,
        scope: 'headless_bridge',
        upload_confirmed: false,
      }),
    )
  })
  for (const [server, socket] of [
    [agent, path.join(kvmDir, 'agent.sock')],
    [kernel, path.join(runDir, 'kernel.sock')],
  ]) {
    await new Promise((resolve, reject) => server.once('error', reject).listen(socket, resolve))
    t.after(() => new Promise((resolve) => server.close(resolve)))
  }
  const apply = (enabled, running = true) => {
    writeSlot(root, id, {
      dataplane: 'crag',
      kernel: 'crag-debian13',
      runtime: { type: 'kvm' },
      status: running ? 'running' : 'stopped',
      timezone: 'UTC',
      seed_policy: { telemetry_disabled: !enabled },
    })
    return applyNativeTelemetry({ projectRoot: root, vm: { id }, ops: { retire: async () => ({ ok: true, running }) } })
  }

  const enabled = await apply(true)
  assert.equal(enabled.applied, true)
  assert.equal(enabled.upload_confirmed, false)
  assert.deepEqual(events.splice(0), ['preset', 'apply'])
  assert.deepEqual(JSON.parse(fs.readFileSync(presetPath)), guestPreset)
  assert.equal(guestPreset.env.DISABLE_TELEMETRY, undefined)
  assert.equal(guestPreset.env.DO_NOT_TRACK, undefined)

  const disabled = await apply(false)
  assert.equal(disabled.applied, true)
  assert.equal(guestPreset.env.DISABLE_TELEMETRY, '1')
  assert.equal(guestPreset.env.DO_NOT_TRACK, '1')
  assert.deepEqual(events.splice(0), ['preset', 'apply'])

  acknowledgePreset = false
  const unconfirmed = await apply(true)
  assert.equal(unconfirmed.code, 'telemetry_preset_publish_failed')
  assert.equal(unconfirmed.published, false)
  assert.equal(unconfirmed.applied, false)
  assert.deepEqual(events.splice(0), ['preset'])

  const stopped = await apply(true, false)
  assert.equal(stopped.state, 'stopped')
  assert.equal(stopped.published, true)
  assert.equal(stopped.applied, false)
  assert.equal(JSON.parse(fs.readFileSync(presetPath)).env.DO_NOT_TRACK, undefined)
  assert.deepEqual(events, [])
})

test('CRAG telemetry upload verification surfaces confirmed uploads, errors, and sanitized fields', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-crag-telemetry-upload-'))
  const id = 'vm-02'
  const slotDir = path.join(root, 'vms', id)
  const runDir = path.join(slotDir, 'run')
  const vmPath = path.join(root, 'vms', `${id}.json`)
  writeSlot(root, id, { dataplane: 'crag', schedulable: true, seed_policy: { telemetry_disabled: false } })
  fs.mkdirSync(runDir, { recursive: true })
  fs.writeFileSync(path.join(runDir, 'internal.token'), 'fixture-internal-token')
  let uploadState = { upload_confirmed: false, last_upload_at: null, last_error: null }
  let auditCapable = false
  let lastPolicy
  const auditRow = { at: '2026-11-26T00:05:00.000Z', ok: true, events: 1, error: null, source: 'crag' }
  const server = http.createServer(async (req, res) => {
    res.setHeader('content-type', 'application/json')
    if (req.headers['x-internal-token'] !== 'fixture-internal-token') {
      res.writeHead(401).end('{}')
      return
    }
    if (req.url === '/internal/health') {
      res.end(
        JSON.stringify({
          ok: true,
          runtime_variant: 'crag-v2',
          crag_telemetry_apply_v1: true,
          crag_telemetry_upload_v1: true,
          crag_telemetry_audit_v1: auditCapable,
        }),
      )
      return
    }
    if (req.url === '/internal/v1/telemetry/apply' && req.method === 'POST') {
      let raw = ''
      for await (const chunk of req) raw += chunk
      lastPolicy = JSON.parse(raw)
      const { enabled, audit_retention_days } = lastPolicy
      res.end(
        JSON.stringify({
          ok: true,
          applied: true,
          enabled,
          scope: 'native_claude_launch',
          audit_retention_days,
          ...uploadState,
        }),
      )
      return
    }
    if (auditCapable && req.url === '/internal/v1/telemetry/audit' && req.method === 'POST') {
      res.end(JSON.stringify({ ok: true, rows: [auditRow] }))
      return
    }
    res.writeHead(404).end('{}')
  })
  await new Promise((resolve, reject) => server.once('error', reject).listen(path.join(runDir, 'kernel.sock'), resolve))
  t.after(async () => {
    await new Promise((resolve) => server.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  })
  const probe = () => readSlotProcessStatus({ projectRoot: root, vm: JSON.parse(fs.readFileSync(vmPath, 'utf8')) })

  assert.deepEqual((await probe()).telemetry, {
    state: 'launch_policy',
    enabled: true,
    error: null,
    upload_confirmed: false,
    upload_supported: true,
    last_upload_at: null,
    last_error: null,
  })
  assert.deepEqual(lastPolicy, { enabled: true })
  auditCapable = true
  const routing = { telemetry: { audit_retention_days: 30 } }
  assert.equal(
    (await readSlotProcessStatus({ projectRoot: root, vm: JSON.parse(fs.readFileSync(vmPath, 'utf8')), routing }))
      .telemetry.enabled,
    true,
  )
  assert.deepEqual(lastPolicy, { enabled: true, audit_retention_days: 30 })
  assert.deepEqual(
    JSON.parse(await readCragTelemetryAudit({ projectRoot: root, vmId: id, homeDir: path.join(slotDir, 'cli-home') })),
    auditRow,
  )

  uploadState = { upload_confirmed: true, last_upload_at: '2026-11-26T00:05:00.000Z', last_error: null }
  assert.deepEqual((await probe()).telemetry, {
    state: 'launch_policy',
    enabled: true,
    error: null,
    upload_confirmed: true,
    upload_supported: true,
    last_upload_at: '2026-11-26T00:05:00.000Z',
    last_error: null,
  })

  uploadState = {
    upload_confirmed: false,
    last_upload_at: '2026-11-26T00:05:00.000Z',
    last_error: 'http_403',
  }
  assert.deepEqual((await probe()).telemetry, {
    state: 'launch_policy',
    enabled: true,
    error: null,
    upload_confirmed: false,
    upload_supported: true,
    last_upload_at: '2026-11-26T00:05:00.000Z',
    last_error: 'http_403',
  })

  // Malformed free-text errors and invalid timestamps are sanitized out.
  uploadState = {
    upload_confirmed: false,
    last_upload_at: 'not-a-timestamp',
    last_error: 'https://secret.example/token',
  }
  assert.deepEqual((await probe()).telemetry, {
    state: 'launch_policy',
    enabled: true,
    error: null,
    upload_confirmed: false,
    upload_supported: true,
    last_upload_at: null,
    last_error: null,
  })
})
