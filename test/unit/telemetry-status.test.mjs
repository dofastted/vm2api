import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import {
  RETIRE_LEGACY_TELEMETRY,
  RETIRE_RAN_MARKER,
  readSlotProcessStatus,
  retireLegacyTelemetry,
} from '../../src/lib/vm/slot-process-status.mjs'
import {
  fetchCragTelemetryLog,
  sanitizeCragTelemetryStatus,
  supportsCragTelemetryLog,
  toPublicKernelHealth,
  verifyCragTelemetryPolicy,
} from '../../src/lib/transport/rust-kernel-client.mjs'

const telemetry = {
  enabled: true,
  state: 'waiting_credentials',
  pending_events: 2,
  last_upload_at: null,
  last_error: null,
}

test('native observation exposes only safe VM telemetry state, never arbitrary health identity', async () => {
  const result = await readSlotProcessStatus({
    projectRoot: '/tmp/private-fixture',
    vm: { id: 'vm-01' },
    health: async () => ({
      engine: 'rust',
      vm_telemetry: true,
      telemetry_ready: true,
      telemetry: { ...telemetry, access_token: 'must-not-leak', account_uuid: 'must-not-leak' },
    }),
  })
  assert.deepEqual(result.telemetry, telemetry)
  assert.ok(!JSON.stringify(result).includes('must-not-leak'))
})
test('unreachable native VM remains unknown rather than claiming upload or disabled', async () => {
  const result = await readSlotProcessStatus({
    projectRoot: '/tmp/private-fixture',
    vm: { id: 'vm-02' },
    health: async () => {
      throw new Error('offline')
    },
  })
  assert.equal(result.telemetry, null)
})
test('retire legacy telemetry execs without root user override', async () => {
  let argv
  const result = await retireLegacyTelemetry({
    vm: { id: 'vm-retire', runtime: { container: 'kin-retire' } },
    inspect: async () => ({ State: { Running: true }, Config: { User: '10001:987' } }),
    run: async (args) => {
      argv = args
      return { code: 0, timed_out: false }
    },
  })
  assert.equal(result.ok, true)
  assert.deepEqual(argv, ['exec', 'kin-retire', 'sh', '-c', RETIRE_LEGACY_TELEMETRY])
})
test('stopped VM publication does not spawn a process to retire telemetry', async () => {
  let ran = false
  const result = await retireLegacyTelemetry({
    vm: { id: 'vm-03', status: 'stopped' },
    run: async () => {
      ran = true
      throw new Error('must not run')
    },
  })
  assert.equal(result.ok, true)
  assert.equal(ran, false)
})
test('malformed public counters and free text error data are not leaked as native status', async () => {
  const result = await readSlotProcessStatus({
    projectRoot: '/tmp/private-fixture',
    vm: { id: 'vm-04' },
    health: async () => ({ telemetry: { ...telemetry, last_error: 'https://private-host/token?secret=foo' } }),
  })
  assert.equal(result.telemetry.last_error, null)
  assert.ok(!JSON.stringify(result).includes('private-host'))
})

// Transport jitter (node-link flap, exec timeout) must not be reported as
// "legacy telemetry process did not stop": only a numeric exit code is the
// script's own verdict.
test('retire legacy telemetry fails only on a deterministic script verdict', async () => {
  const base = {
    vm: { id: 'vm-retire-x', runtime: { container: 'kin-retire-x' } },
    inspect: async () => ({ State: { Running: true }, Config: { User: '10001:987' } }),
  }
  const deterministic = await retireLegacyTelemetry({
    ...base,
    run: async () => ({ code: 1, timed_out: false, stdout: `${RETIRE_RAN_MARKER}\n` }),
  })
  assert.equal(deterministic.ok, false)
  assert.equal(deterministic.code, 'legacy_telemetry_stop_failed')

  // docker CLI's own transport error: exit 1 but the script never printed its marker.
  let cliCalls = 0
  const cliTransport = await retireLegacyTelemetry({
    ...base,
    run: async () => {
      cliCalls += 1
      return { code: 1, timed_out: false, stdout: '', stderr: 'error during connect: EOF' }
    },
  })
  assert.equal(cliCalls, 2)
  assert.equal(cliTransport.ok, true)
  assert.equal(cliTransport.unverified, true)

  const recovered = await retireLegacyTelemetry({
    ...base,
    run: async () => ({ code: 0, timed_out: false }),
  })
  assert.equal(recovered.ok, true)
})

test('retire legacy telemetry retries transport failures and reports unverified, not failed', async () => {
  const base = {
    vm: { id: 'vm-retire-t', runtime: { container: 'kin-retire-t' } },
    inspect: async () => ({ State: { Running: true }, Config: { User: '10001:987' } }),
  }
  let calls = 0
  const flappy = await retireLegacyTelemetry({
    ...base,
    run: async () => {
      calls += 1
      return { code: null, timed_out: true, error: 'docker exec timeout after 5000ms' }
    },
  })
  assert.equal(calls, 2, 'transport failure is retried once')
  assert.equal(flappy.ok, true)
  assert.equal(flappy.unverified, true)
  assert.equal(flappy.code, 'legacy_telemetry_unverified')

  let secondCalls = 0
  const recoveredOnRetry = await retireLegacyTelemetry({
    ...base,
    run: async () => {
      secondCalls += 1
      return secondCalls === 1 ? { code: null, timed_out: true } : { code: 0, timed_out: false }
    },
  })
  assert.equal(secondCalls, 2)
  assert.equal(recoveredOnRetry.ok, true)
  assert.ok(!recoveredOnRetry.unverified)
})

test('retireLegacyTelemetry flags cluster Docker containers missing /etc/kin-computer or /etc/kin-dmi mounts', async () => {
  const clusterVm = {
    id: 'vm-cluster-legacy',
    node_id: 'node-a',
    runtime: { type: 'docker', container: 'kin-cluster' },
  }
  // A node slot reaches Docker over SSH; stand in for the node, not for the decision.
  const docker = { node: 'node-a' }
  const host = { native: false, dockerApi: () => docker, dockerEnv: () => ({ DOCKER_HOST: 'node-a' }) }
  const seen = []
  const legacy = await retireLegacyTelemetry({
    vm: clusterVm,
    host,
    inspect: async (api) => {
      seen.push(api)
      return { State: { Running: true }, HostConfig: { Binds: [] }, Mounts: [] }
    },
    run: async (_argv, opts) => {
      seen.push(opts.env)
      return { code: 0, timed_out: false }
    },
  })
  assert.equal(legacy.ok, true)
  assert.equal(legacy.running, true)
  assert.equal(legacy.needsRecreate, true)
  assert.deepEqual(seen, [docker, { DOCKER_HOST: 'node-a' }])

  const current = await retireLegacyTelemetry({
    vm: clusterVm,
    host,
    inspect: async () => ({
      State: { Running: true },
      HostConfig: {
        Binds: [
          '/srv/vms/vm-cluster-legacy/computer/etc/kin-computer:/etc/kin-computer:ro',
          '/srv/vms/vm-cluster-legacy/computer/dmi/id:/etc/kin-dmi:ro',
          '/srv/vms/vm-cluster-legacy/computer/hardware:/etc/kin-hardware:ro',
        ],
      },
    }),
    run: async () => ({ code: 0, timed_out: false }),
  })
  assert.equal(current.ok, true)
  assert.equal(current.needsRecreate, undefined)
})

test('supportsCragTelemetryLog and sanitizeCragTelemetryStatus enforce strict CRAG 6.0.2 contract', () => {
  assert.equal(
    supportsCragTelemetryLog({
      ok: true,
      runtime_variant: 'crag-v2',
      crag_telemetry_apply_v1: true,
      crag_telemetry_log_v1: true,
    }),
    true,
  )
  assert.equal(
    supportsCragTelemetryLog({
      ok: true,
      runtime_variant: 'crag-v2',
      crag_telemetry_apply_v1: true,
    }),
    false,
  )
  assert.equal(
    supportsCragTelemetryLog({
      ok: true,
      runtime_variant: 'crag-v2',
      crag_telemetry_log_v1: true,
    }),
    false,
  )

  const sanitized = sanitizeCragTelemetryStatus({
    enabled: true,
    opted_out: false,
    upload_confirmed: true,
    last_upload_at: '2026-12-05T19:10:00.123Z',
    last_attempt_at: '2026-12-05T19:10:00.123Z',
    last_error: null,
    audit_write_error: 'permission_denied',
    pending_events: 4,
    sent_events_total: 12,
    failed_batches_total: 1,
    upload_log_path: '/run/kin-guest/telemetry-upload.log',
    access_token: 'must-not-leak',
  })
  assert.deepEqual(sanitized, {
    enabled: true,
    opted_out: false,
    upload_confirmed: true,
    last_upload_at: '2026-12-05T19:10:00.123Z',
    last_attempt_at: '2026-12-05T19:10:00.123Z',
    last_error: null,
    audit_write_error: 'permission_denied',
    pending_events: 4,
    sent_events_total: 12,
    failed_batches_total: 1,
  })
  assert.equal(Object.hasOwn(sanitized, 'upload_log_path'), false)
  assert.equal(JSON.stringify(sanitized).includes('must-not-leak'), false)

  // Rejects legacy VmTelemetryState and strips malformed slugs/timestamps.
  assert.equal(sanitizeCragTelemetryStatus({ enabled: true, state: 'idle', pending_events: 0 }), null)
  const badFields = sanitizeCragTelemetryStatus({
    enabled: true,
    opted_out: false,
    upload_confirmed: false,
    last_upload_at: 'not-iso',
    last_attempt_at: 'also-invalid',
    last_error: 'https://secret.example/token',
    audit_write_error: '/run/kin/telemetry-upload.log: EACCES',
    pending_events: -5,
    sent_events_total: '12',
    failed_batches_total: 1.5,
  })
  assert.deepEqual(badFields, {
    enabled: true,
    opted_out: false,
    upload_confirmed: false,
    last_upload_at: null,
    last_attempt_at: null,
    last_error: null,
    audit_write_error: null,
    pending_events: 0,
    sent_events_total: 0,
    failed_batches_total: 0,
  })

  const pub = toPublicKernelHealth(
    {
      ok: true,
      engine: 'rust',
      runtime_variant: 'crag-v2',
      telemetry_ready: true,
      telemetry: {
        enabled: true,
        opted_out: false,
        upload_confirmed: true,
        last_upload_at: '2026-12-05T19:10:00.123Z',
        last_attempt_at: '2026-12-05T19:10:00.123Z',
        last_error: null,
        audit_write_error: null,
        pending_events: 0,
        sent_events_total: 12,
        failed_batches_total: 0,
        upload_log_path: '/run/kin-guest/telemetry-upload.log',
      },
    },
    'rust',
  )
  assert.equal(pub.telemetry, null)
  assert.equal(pub.crag_telemetry.sent_events_total, 12)
  assert.equal(Object.hasOwn(pub.crag_telemetry, 'upload_log_path'), false)
})

test('fetchCragTelemetryLog authenticates over kernel.sock, sanitizes entries/status, and falls back on 404/network error', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-crag-log-client-'))
  const runDir = path.join(root, 'run')
  fs.mkdirSync(runDir, { recursive: true })
  const tokenPath = path.join(runDir, 'internal.token')
  const socketPath = path.join(runDir, 'kernel.sock')
  fs.writeFileSync(tokenPath, 'crag-log-token')
  let mode = 'ok'
  let seenToken = null
  const server = http.createServer((req, res) => {
    res.setHeader('content-type', 'application/json')
    seenToken = req.headers['x-kin-internal-token']
    if (seenToken !== 'crag-log-token') {
      res.writeHead(401).end(JSON.stringify({ ok: false, error: { code: 'unauthorized' } }))
      return
    }
    if (req.url === '/internal/v1/telemetry/log' && req.method === 'GET') {
      if (mode === '404') {
        res.writeHead(404).end(JSON.stringify({ error: { code: 'not_found' } }))
        return
      }
      if (mode === '500') {
        res.writeHead(500).end(JSON.stringify({ ok: false, error: { code: 'internal_error' } }))
        return
      }
      res.end(
        JSON.stringify({
          ok: true,
          entries: [
            {
              at: '2026-12-05T19:10:00.123Z',
              ok: true,
              events: 5,
              error: null,
              source: 'crag',
              device_id: 'must-not-leak',
            },
            { at: 'bad-ts', ok: true, events: 1, error: null },
            {
              at: '2026-12-05T19:20:00.000Z',
              ok: false,
              events: 2,
              error: 'http_403',
              source: 'crag',
            },
          ],
          status: {
            enabled: true,
            opted_out: false,
            upload_confirmed: true,
            last_upload_at: '2026-12-05T19:10:00.123Z',
            last_attempt_at: '2026-12-05T19:20:00.000Z',
            last_error: 'http_403',
            audit_write_error: 'permission_denied',
            pending_events: 2,
            sent_events_total: 5,
            failed_batches_total: 1,
            upload_log_path: '/run/kin-guest/telemetry-upload.log',
          },
        }),
      )
      return
    }
    if (req.url === '/internal/v1/telemetry/apply' && req.method === 'POST') {
      res.end(
        JSON.stringify({
          ok: true,
          applied: true,
          enabled: true,
          scope: 'native_claude_launch',
          upload_confirmed: true,
          last_upload_at: '2026-12-05T19:10:00.123Z',
          last_error: null,
          audit_write_error: 'permission_denied',
        }),
      )
      return
    }
    res.writeHead(404).end('{}')
  })
  await new Promise((resolve, reject) => server.once('error', reject).listen(socketPath, resolve))
  t.after(async () => {
    await new Promise((resolve) => server.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  })

  const exec = {
    vm: {
      id: 'vm-crag-log',
      runtime: { worker_run_dir: runDir, kernel_socket: socketPath, worker_token_file: tokenPath },
    },
  }

  const live = await fetchCragTelemetryLog(exec, 2000)
  assert.equal(seenToken, 'crag-log-token')
  assert.equal(live.ok, true)
  assert.deepEqual(
    live.entries.map((line) => JSON.parse(line)),
    [
      { at: '2026-12-05T19:10:00.123Z', ok: true, events: 5, error: null, source: 'crag' },
      { at: '2026-12-05T19:20:00.000Z', ok: false, events: 2, error: 'http_403', source: 'crag' },
    ],
  )
  assert.equal(JSON.stringify(live).includes('must-not-leak'), false)
  assert.equal(JSON.stringify(live).includes('/run/kin-guest'), false)
  assert.deepEqual(live.status, {
    enabled: true,
    opted_out: false,
    upload_confirmed: true,
    last_upload_at: '2026-12-05T19:10:00.123Z',
    last_attempt_at: '2026-12-05T19:20:00.000Z',
    last_error: 'http_403',
    audit_write_error: 'permission_denied',
    pending_events: 2,
    sent_events_total: 5,
    failed_batches_total: 1,
  })

  const applied = await verifyCragTelemetryPolicy(exec, true, 2000)
  assert.equal(applied.ok, true)
  assert.equal(applied.audit_write_error, 'permission_denied')

  mode = '404'
  const legacy = await fetchCragTelemetryLog(exec, 2000)
  assert.deepEqual(legacy, { ok: false, unsupported: true, status: 404 })

  mode = '500'
  const failed = await fetchCragTelemetryLog(exec, 2000)
  assert.equal(failed.ok, false)
  assert.equal(failed.unsupported, false)
  assert.equal(failed.error, 'internal_error')

  const missingSocket = await fetchCragTelemetryLog(
    {
      vm: {
        id: 'vm-stopped',
        runtime: {
          worker_run_dir: runDir,
          kernel_socket: path.join(runDir, 'missing.sock'),
          worker_token_file: tokenPath,
        },
      },
    },
    1000,
  )
  assert.equal(missingSocket.ok, false)
  assert.equal(missingSocket.unsupported, true)
})

test('readSlotProcessStatus reads CRAG 6.0.2 live health.telemetry including audit_write_error, pending_events, and opt-out contradiction', async () => {
  const baseVm = {
    id: 'vm-35',
    dataplane: 'crag',
    crag_kernel_version: 'v2',
    seed_policy: { telemetry_disabled: false },
  }
  const routing = { telemetry: { upload_interval_seconds: 900 } }

  const live = await readSlotProcessStatus({
    projectRoot: '/tmp/private-fixture',
    vm: baseVm,
    routing,
    health: async () => ({
      ok: true,
      runtime_variant: 'crag-v2',
      crag_telemetry_apply_v1: true,
      crag_telemetry_upload_v1: true,
      crag_telemetry_log_v1: true,
      telemetry: {
        enabled: true,
        opted_out: false,
        upload_confirmed: true,
        last_upload_at: '2026-12-05T19:10:00.123Z',
        last_attempt_at: '2026-12-05T19:15:00.000Z',
        last_error: null,
        audit_write_error: 'permission_denied',
        pending_events: 7,
        sent_events_total: 42,
        failed_batches_total: 2,
        upload_log_path: '/run/kin-guest/telemetry-upload.log',
      },
    }),
  })
  assert.deepEqual(live.telemetry, {
    state: 'launch_policy',
    enabled: true,
    opted_out: false,
    error: null,
    upload_confirmed: true,
    upload_supported: true,
    last_upload_at: '2026-12-05T19:10:00.123Z',
    last_attempt_at: '2026-12-05T19:15:00.000Z',
    last_error: null,
    audit_write_error: 'permission_denied',
    pending_events: 7,
    sent_events_total: 42,
    failed_batches_total: 2,
    upload_interval_seconds: 900,
  })

  // Contradiction: desired enabled & kernel enabled, but guest opted_out === true.
  const optedOut = await readSlotProcessStatus({
    projectRoot: '/tmp/private-fixture',
    vm: baseVm,
    routing,
    health: async () => ({
      ok: true,
      runtime_variant: 'crag-v2',
      crag_telemetry_apply_v1: true,
      crag_telemetry_log_v1: true,
      telemetry: {
        enabled: true,
        opted_out: true,
        upload_confirmed: true,
        last_upload_at: '2026-12-05T19:10:00.123Z',
        last_attempt_at: null,
        last_error: null,
        audit_write_error: null,
        pending_events: 0,
        sent_events_total: 0,
        failed_batches_total: 0,
      },
    }),
  })
  assert.equal(optedOut.telemetry.enabled, true)
  assert.equal(optedOut.telemetry.opted_out, true)
  assert.equal(optedOut.telemetry.upload_confirmed, false)
  assert.match(optedOut.telemetry.error, /阻止开启遥测/)

  // Intentional opt-out (desired disabled + enabled false + opted_out true) is not an error.
  const disabled = await readSlotProcessStatus({
    projectRoot: '/tmp/private-fixture',
    vm: { ...baseVm, seed_policy: { telemetry_disabled: true } },
    routing,
    health: async () => ({
      ok: true,
      runtime_variant: 'crag-v2',
      crag_telemetry_apply_v1: true,
      crag_telemetry_log_v1: true,
      telemetry: {
        enabled: false,
        opted_out: true,
        upload_confirmed: false,
        last_upload_at: null,
        last_attempt_at: null,
        last_error: null,
        audit_write_error: null,
        pending_events: 0,
        sent_events_total: 0,
        failed_batches_total: 0,
      },
    }),
  })
  assert.equal(disabled.telemetry.enabled, false)
  assert.equal(disabled.telemetry.opted_out, true)
  assert.equal(disabled.telemetry.error, null)
})
