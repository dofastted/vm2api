import test from 'node:test'
import assert from 'node:assert/strict'
import { execFileSync, spawn, spawnSync } from 'node:child_process'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { AccountRuntimeRepo } from '../../src/lib/db/repos/account-runtime-repo.mjs'
import { VmsRepo } from '../../src/lib/db/repos/vms-repo.mjs'
import { UnitCircuit } from '../../src/lib/pool/unit-circuit.mjs'
import { reconcileFleet } from '../../src/lib/vm/fleet-reconcile.mjs'
import {
  computeProactiveDiskGb,
  formatMaintainTable,
  maintainFleet,
  parseDfPosix,
  resizeSlotStateExt4,
} from '../../src/lib/vm/vm-maintain.mjs'

function runFleet(env, extraArgs = []) {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, ['legacy/scripts/fleet-services.mjs', ...extraArgs], {
      cwd: process.cwd(),
      env: { ...process.env, KIN_FLEET_POLL_MS: '10', ...env },
      stdio: ['ignore', 'pipe', 'pipe'],
    })
    let stdout = ''
    let stderr = ''
    child.stdout.on('data', (chunk) => (stdout += chunk))
    child.stderr.on('data', (chunk) => (stderr += chunk))
    child.once('error', reject)
    child.once('close', (code) => resolve({ code, stdout, stderr }))
  })
}

/** Control-plane stub. `routes[url]` returns `[status, body]` or a body (200), per call. */
async function withServer(routes, fn) {
  const requests = []
  const server = http.createServer((req, res) => {
    let body = ''
    req.on('data', (chunk) => (body += chunk))
    req.on('end', () => {
      requests.push({ method: req.method, url: req.url, authorization: req.headers.authorization, body })
      res.setHeader('content-type', 'application/json')
      const route = routes[req.url]
      if (!route) {
        res.statusCode = 404
        res.end('{}')
        return
      }
      const out = route(body)
      const [status, payload] = Array.isArray(out) ? out : [200, out]
      res.statusCode = status
      res.end(JSON.stringify(payload))
    })
  })
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  try {
    return await fn(`http://127.0.0.1:${server.address().port}`, requests)
  } finally {
    await new Promise((resolve) => server.close(resolve))
  }
}

const slots = {
  ok: true,
  data: {
    items: [
      { id: 'local-a', node_id: null },
      { id: 'node-b', node_id: 'node-1' },
    ],
  },
}

function kernelSync(items) {
  const failed = items.filter((item) => !item.ok).length
  return {
    ok: true,
    data: { ok: failed === 0, total: items.length, ok_count: items.length - failed, failed_count: failed, items },
  }
}

function telemetry(items) {
  const okCount = items.filter((item) => item.ok).length
  return {
    ok: true,
    data: {
      action: 'telemetry',
      total: items.length,
      ok_count: okCount,
      skipped_count: 0,
      failed_count: items.length - okCount,
      items,
    },
  }
}

test('fleet refresh runs through the server after node links come up', async () => {
  let linkChecks = 0
  await withServer(
    {
      '/health': () => ({ status: 'ok' }),
      '/api/panel/vms': () => slots,
      '/api/panel/cluster/nodes': () => {
        linkChecks += 1
        const state = linkChecks < 2 ? 'connecting' : 'ready'
        return { ok: true, data: { items: [{ id: 'node-1', link: { state } }] } }
      },
      '/api/panel/wrap-cli/sync': () =>
        kernelSync([
          { id: 'local-a', ok: true, kernel_changed: true },
          { id: 'node-b', node_id: 'node-1', ok: true, kernel_changed: true, image: 'vm2api/kin-slot:abc' },
        ]),
      '/api/panel/vms/fleet-update': () =>
        telemetry([
          { id: 'local-a', ok: true },
          { id: 'node-b', ok: true },
        ]),
    },
    async (base, requests) => {
      const result = await runFleet({ KIN_AUTO_SYNC_BASE: base, VM2API_API_KEY: 'test-key' })
      assert.equal(result.code, 0, result.stderr)
      assert.deepEqual(
        requests.map((request) => [request.method, request.url]),
        [
          ['GET', '/health'],
          ['GET', '/api/panel/vms'],
          ['GET', '/api/panel/cluster/nodes'],
          ['GET', '/api/panel/cluster/nodes'],
          ['POST', '/api/panel/wrap-cli/sync'],
          ['POST', '/api/panel/vms/fleet-update'],
        ],
      )
      for (const request of requests.slice(1)) assert.equal(request.authorization, 'Bearer test-key')
      assert.deepEqual(JSON.parse(requests[4].body), { restart: true })
      assert.deepEqual(JSON.parse(requests[5].body), { action: 'telemetry', concurrency: 4 })
      const report = JSON.parse(result.stdout)
      assert.equal(report.ok_count, 2)
      assert.equal(report.kernel_sync.ok, true)
      assert.equal(report.kernel_sync.items[1].kernel_changed, true)
    },
  )
})

test('fleet refresh goes on past an offline node and fails on its slot', async () => {
  await withServer(
    {
      '/health': () => ({ status: 'ok' }),
      '/api/panel/vms': () => slots,
      '/api/panel/cluster/nodes': () => ({ ok: true, data: { items: [{ id: 'node-1', link: { state: 'backoff' } }] } }),
      '/api/panel/wrap-cli/sync': () => {
        const body = kernelSync([
          { id: 'local-a', ok: true },
          { id: 'node-b', node_id: 'node-1', ok: false, code: 'node_not_ready', error: '节点未连接（backoff）' },
        ])
        return [400, body]
      },
      '/api/panel/vms/fleet-update': () =>
        telemetry([
          { id: 'local-a', ok: true },
          { id: 'node-b', ok: false, code: 'node_not_ready', error: '节点未连接（backoff）' },
        ]),
    },
    async (base, requests) => {
      const result = await runFleet({
        KIN_AUTO_SYNC_BASE: base,
        VM2API_API_KEY: 'test-key',
        KIN_FLEET_LINK_WAIT_MS: '50',
      })
      assert.equal(result.code, 1)
      assert.match(result.stderr, /node link not ready: node-1/)
      assert.ok(requests.some((request) => request.url === '/api/panel/vms/fleet-update'))
      const report = JSON.parse(result.stdout)
      assert.equal(report.failed_count, 1)
      assert.deepEqual(report.kernel_sync.items[1], {
        id: 'node-b',
        node_id: 'node-1',
        ok: false,
        kernel_changed: false,
        code: 'node_not_ready',
        error: '节点未连接（backoff）',
      })
    },
  )
})

const nodeUnreachable = [
  502,
  {
    error: {
      type: 'upstream_error',
      code: 'node_control_plane_unreachable',
      message: 'Hosted Node control-plane unreachable',
    },
  },
]

test('fleet refresh waits while the hosted Node control plane is still binding behind a live /health (#4513)', async () => {
  let panelReads = 0
  await withServer(
    {
      '/health': () => ({ status: 'ok' }),
      '/api/panel/vms': () => {
        panelReads += 1
        if (panelReads <= 2) return nodeUnreachable
        if (panelReads === 3) return [503, { error: { code: 'controller_standby' } }]
        return { ok: true, data: [{ id: 'local-a', node_id: null }] }
      },
      '/api/panel/wrap-cli/sync': () => kernelSync([{ id: 'local-a', ok: true }]),
      '/api/panel/vms/fleet-update': () => telemetry([{ id: 'local-a', ok: true }]),
    },
    async (base, requests) => {
      const result = await runFleet({ KIN_AUTO_SYNC_BASE: base, VM2API_API_KEY: 'test-key' })
      assert.equal(result.code, 0, result.stderr)
      assert.deepEqual(
        requests.map((request) => [request.method, request.url]),
        [
          ['GET', '/health'],
          ['GET', '/api/panel/vms'],
          ['GET', '/api/panel/vms'],
          ['GET', '/api/panel/vms'],
          ['GET', '/api/panel/vms'],
          ['POST', '/api/panel/wrap-cli/sync'],
          ['POST', '/api/panel/vms/fleet-update'],
        ],
      )
      assert.equal(JSON.parse(result.stdout).ok_count, 1)
    },
  )
})

test('fleet refresh gives up after the bounded readiness wait when hosted Node never comes up', async () => {
  await withServer(
    {
      '/health': () => ({ status: 'ok' }),
      '/api/panel/vms': () => nodeUnreachable,
      '/api/panel/wrap-cli/sync': () => kernelSync([]),
      '/api/panel/vms/fleet-update': () => telemetry([]),
    },
    async (base, requests) => {
      const startedAt = Date.now()
      const result = await runFleet({
        KIN_AUTO_SYNC_BASE: base,
        VM2API_API_KEY: 'test-key',
        KIN_FLEET_READY_WAIT_MS: '150',
      })
      assert.equal(result.code, 1)
      assert.ok(Date.now() - startedAt < 10_000, 'readiness wait must stay bounded')
      assert.match(
        result.stderr,
        /\/api\/panel\/vms: control plane not ready after 150 ms \(node_control_plane_unreachable\)/,
      )
      const reads = requests.filter((request) => request.url === '/api/panel/vms').length
      assert.ok(reads > 1, `expected retries, got ${reads} read(s)`)
      assert.ok(
        !requests.some((request) => request.method === 'POST'),
        'no slot refresh may start before the control plane is ready',
      )
    },
  )
})

test('fleet refresh retries a refused connection within the readiness bound', async () => {
  const closed = http.createServer()
  await new Promise((resolve) => closed.listen(0, '127.0.0.1', resolve))
  const { port } = closed.address()
  await new Promise((resolve) => closed.close(resolve))
  const result = await runFleet({
    KIN_AUTO_SYNC_BASE: `http://127.0.0.1:${port}`,
    VM2API_API_KEY: 'test-key',
    KIN_FLEET_READY_WAIT_MS: '100',
  })
  assert.equal(result.code, 1)
  assert.match(result.stderr, /\/api\/panel\/vms: control plane not ready after 100 ms \(.*ECONNREFUSED.*\)/)
})

test('fleet refresh does not retry a panel answer that is not a startup signal', async () => {
  for (const answer of [
    [401, { error: { code: 'unauthorized', message: 'invalid api key' } }],
    [502, { error: { code: 'upstream_error', message: 'slot upstream failed' } }],
  ]) {
    await withServer(
      {
        '/health': () => ({ status: 'ok' }),
        '/api/panel/vms': () => answer,
      },
      async (base, requests) => {
        const result = await runFleet({ KIN_AUTO_SYNC_BASE: base, VM2API_API_KEY: 'test-key' })
        assert.equal(result.code, 1)
        assert.match(result.stderr, new RegExp(`/api/panel/vms: ${answer[1].error.message}`))
        assert.equal(requests.filter((request) => request.url === '/api/panel/vms').length, 1)
      },
    )
  }
})

test('fleet refresh with only local slots skips the node link wait', async () => {
  await withServer(
    {
      '/health': () => ({ status: 'ok' }),
      '/api/panel/vms': () => ({ ok: true, data: [{ id: 'local-a', node_id: null }] }),
      '/api/panel/wrap-cli/sync': () => kernelSync([{ id: 'local-a', ok: true }]),
      '/api/panel/vms/fleet-update': () => telemetry([{ id: 'local-a', ok: true }]),
    },
    async (base, requests) => {
      const result = await runFleet({ KIN_AUTO_SYNC_BASE: base, VM2API_API_KEY: 'test-key' })
      assert.equal(result.code, 0, result.stderr)
      assert.ok(!requests.some((request) => request.url === '/api/panel/cluster/nodes'))
    },
  )
})

test('fleet refresh treats telemetry_unsupported on non-CRAG slots as skipped rather than failure', async () => {
  await withServer(
    {
      '/health': () => ({ status: 'ok' }),
      '/api/panel/vms': () => ({
        ok: true,
        data: [
          { id: 'vm-31', node_id: null },
          { id: 'vm-codex-01', node_id: null },
        ],
      }),
      '/api/panel/wrap-cli/sync': () => kernelSync([{ id: 'vm-31', ok: true }]),
      '/api/panel/vms/fleet-update': () =>
        telemetry([
          { id: 'vm-31', ok: true },
          { id: 'vm-codex-01', ok: false, code: 'telemetry_unsupported', error: '此槽不支持 VM 原生遥测' },
        ]),
    },
    async (base) => {
      const result = await runFleet({ KIN_AUTO_SYNC_BASE: base, VM2API_API_KEY: 'test-key' })
      assert.equal(result.code, 0, result.stderr)
      assert.match(result.stderr, /telemetry unsupported skipped: vm-codex-01/)
    },
  )
})

test('fleet refresh downgrades telemetry confirmation failures to a warning instead of failing the upgrade (#4404)', async () => {
  await withServer(
    {
      '/health': () => ({ status: 'ok' }),
      '/api/panel/vms': () => ({
        ok: true,
        data: [
          { id: 'vm-01', node_id: null },
          { id: 'gpt-01', node_id: null },
          { id: 'vm-02', node_id: null },
        ],
      }),
      '/api/panel/wrap-cli/sync': () =>
        kernelSync([
          { id: 'vm-01', ok: true, kernel_changed: true },
          { id: 'vm-02', ok: true },
        ]),
      '/api/panel/vms/fleet-update': () =>
        telemetry([
          { id: 'vm-01', ok: false, code: 'telemetry_observation_unavailable', error: 'CRAG 未确认原生遥测启动策略 (expected only a boolean enabled field)' },
          { id: 'gpt-01', ok: false, code: 'telemetry_unsupported', error: '此槽不支持 VM 原生遥测' },
          { id: 'vm-02', ok: false, code: 'telemetry_not_ready', error: 'native telemetry did not acknowledge policy' },
        ]),
    },
    async (base) => {
      const result = await runFleet({ KIN_AUTO_SYNC_BASE: base, VM2API_API_KEY: 'test-key' })
      // The image upgrade itself succeeded; the CRAG telemetry policy confirmation
      // failing must not turn the panel upgrade into a reported failure.
      assert.equal(result.code, 0, result.stderr)
      assert.match(result.stderr, /telemetry unsupported skipped: gpt-01/)
      assert.match(
        result.stderr,
        /telemetry policy not confirmed on vm-01, vm-02; inspect the per-slot report/,
      )
    },
  )
})

test('fleet refresh still fails when a telemetry failure is a real slot breakage', async () => {
  await withServer(
    {
      '/health': () => ({ status: 'ok' }),
      '/api/panel/vms': () => ({
        ok: true,
        data: [
          { id: 'vm-31', node_id: null },
          { id: 'vm-32', node_id: null },
        ],
      }),
      '/api/panel/wrap-cli/sync': () =>
        kernelSync([
          { id: 'vm-31', ok: true },
          { id: 'vm-32', ok: true },
        ]),
      '/api/panel/vms/fleet-update': () =>
        telemetry([
          { id: 'vm-31', ok: false, code: 'telemetry_sync_failed', error: 'telemetry sync failed: container not found' },
          { id: 'vm-32', ok: true },
        ]),
    },
    async (base) => {
      const result = await runFleet({ KIN_AUTO_SYNC_BASE: base, VM2API_API_KEY: 'test-key' })
      // telemetry_sync_failed means the slot itself is broken; the run must fail.
      assert.equal(result.code, 1)
      assert.doesNotMatch(result.stderr, /telemetry policy not confirmed/)
    },
  )
})

test('fleet-services --reconcile forwards declarative flags and handles deferred recreates cleanly', async () => {
  await withServer(
    {
      '/health': () => ({ status: 'ok' }),
      '/api/panel/vms': () => ({ ok: true, data: [{ id: 'vm-31', node_id: 'node-1' }] }),
      '/api/panel/cluster/nodes': () => ({ ok: true, data: { items: [{ id: 'node-1', link: { state: 'ready' } }] } }),
      '/api/panel/fleet/reconcile': (raw) => {
        const body = JSON.parse(raw)
        assert.deepEqual(body, {
          dry_run: true,
          pull_crag: true,
          recreate_outdated_images: false,
          concurrency: 2,
          crag_tag: 'payload-2026.11.28-crag-3.1.31',
          components: ['crag', 'telemetry'],
        })
        return {
          ok: true,
          data: {
            ok: true,
            dry_run: true,
            summary: { total: 1, needs_recreate: 1, deferred: 1, failed: 0 },
            items: [{ id: 'vm-31', action: 'needs_recreate', deferred: true, ok: true }],
          },
        }
      },
    },
    async (base, requests) => {
      const result = await runFleet({ KIN_AUTO_SYNC_BASE: base, VM2API_API_KEY: 'test-key' }, [
        '--reconcile',
        '--dry-run',
        '--pull-crag',
        '--crag-tag=payload-2026.11.28-crag-3.1.31',
        '--components=crag,telemetry',
        '--concurrency=2',
      ])
      assert.equal(result.code, 0, result.stderr)
      assert.ok(!requests.some((request) => request.url === '/api/panel/cluster/nodes'))
      assert.match(result.stderr, /deferred recreate.*vm-31/)
    },
  )
})

test('reconcileFleet plans skip/hot_reload/needs_recreate conservatively and executes explicit recreates via panel route', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'fleet-reconcile-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })

  const tagOld = 'payload-2026.11.28-crag-3.1.30'
  const tagNew = 'payload-2026.11.28-crag-3.1.31'
  const slots = [
    {
      id: 'vm-01',
      status: 'running',
      kernel: 'crag-debian13',
      dataplane: 'crag',
      runtime: { type: 'kvm' },
      kernel_installation: { kernel: 'crag', payload_tag: tagNew, version: '3.1.31' },
    },
    {
      id: 'vm-02',
      status: 'running',
      kernel: 'crag-debian13',
      dataplane: 'crag',
      runtime: { type: 'kvm' },
      kernel_installation: { kernel: 'crag', payload_tag: tagOld, version: '3.1.30' },
    },
    {
      id: 'vm-03',
      status: 'running',
      kernel: 'crag-debian13',
      dataplane: 'crag',
      runtime: { type: 'kvm' },
      kernel_installation: { kernel: 'crag', payload_tag: tagOld, version: '3.1.30' },
    },
    {
      id: 'vm-04',
      status: 'running',
      platform: 'openai',
      family: 'codex',
      codex_kernel: true,
    },
  ]
  for (const vm of slots) fs.writeFileSync(path.join(root, 'vms', `${vm.id}.json`), JSON.stringify(vm))

  const installedCalls = []
  const telemetryCalls = []
  const sharedOps = {
    describeKernelCatalog: () => [{ id: 'crag', ready: true, version: '3.1.31', payload_tag: tagNew }],
    inspectContainer: (name) => ({ running: true, imageId: name === 'kin-03' ? 'sha256:stale' : 'sha256:current' }),
    slotContainerImageMismatch: (_c, vm) => vm.id === 'vm-03',
    installKernelTargets: async ({ targets }) => {
      installedCalls.push(targets)
      return { ok: true, items: targets.map((target) => ({ id: target.id, ok: true, version: '3.1.31' })) }
    },
    runFleetUpdate: async (_root, opts) => {
      telemetryCalls.push(opts)
      return {
        action: 'telemetry',
        ok_count: 3,
        skipped_count: 0,
        failed_count: 1,
        items: [
          { id: 'vm-01', ok: true },
          { id: 'vm-02', ok: true },
          { id: 'vm-03', ok: true },
          { id: 'vm-04', ok: false, code: 'telemetry_unsupported' },
        ],
      }
    },
  }

  // 1. Dry-run executes nothing and flags vm-03 as deferred needs_recreate.
  const dry = await reconcileFleet(root, { dryRun: true, ops: sharedOps })
  assert.equal(dry.ok, true)
  assert.equal(dry.summary.skip, 2) // vm-01 (up to date) + vm-04 (codex)
  assert.equal(dry.summary.hot_reload, 1)
  assert.equal(dry.summary.needs_recreate, 1)
  assert.equal(dry.summary.deferred, 1)
  assert.equal(dry.summary.updated, 0)
  assert.equal(installedCalls.length, 0)
  assert.equal(telemetryCalls.length, 0)

  // 2. Conservative apply hot-reloads vm-02, defers vm-03, and skips telemetry_unsupported on vm-04.
  const conservative = await reconcileFleet(root, { dryRun: false, ops: sharedOps })
  assert.equal(conservative.ok, true)
  assert.equal(installedCalls.length, 1)
  assert.deepEqual(
    installedCalls[0].map((target) => target.id),
    ['vm-02'],
  )
  assert.equal(conservative.items.find((row) => row.id === 'vm-03').deferred, true)
  assert.equal(conservative.telemetry.failed_count, 0)
  assert.equal(conservative.telemetry.skipped_count, 1)

  // 3. Panel HTTP POST /api/panel/fleet/reconcile with recreate_outdated_images: true includes vm-03.
  const response = {}
  const handle = createPanelHandler({
    cfg: { paths: { project: root }, base_url: 'http://127.0.0.1:8787' },
    routingConfig: {},
    kernelInstallOps: sharedOps,
    requireAuth(req) {
      req.panelUser = 'admin'
      req.panelRole = 'admin'
      req.apiKeyKind = 'master'
      return true
    },
    readBody: async () => ({ recreate_outdated_images: true }),
    json(_res, status, payload) {
      response.status = status
      response.body = payload
      return true
    },
  })
  const handled = await handle(
    { method: 'POST', headers: {} },
    {},
    new URL('http://127.0.0.1:8787/api/panel/fleet/reconcile'),
  )
  assert.equal(handled, true)
  assert.equal(response.status, 200)
  assert.deepEqual(
    installedCalls[1].map((target) => target.id),
    ['vm-02', 'vm-03'],
  )
  assert.equal(response.body.data.summary.updated, 2)
})

test('reconcileFleet verifies requested tags against the cache before skipping or recreating', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'fleet-target-pin-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  const oldPayload = 'payload-2026.11.28-crag-3.1.30'
  const newPayload = 'payload-2026.11.29-crag-3.1.31'
  const oldRelease = 'v1.4.274'
  const newRelease = 'v1.4.286'
  const vm = {
    id: 'vm-01',
    status: 'running',
    kernel: 'crag-debian13',
    dataplane: 'crag',
    runtime: { type: 'kvm' },
    kernel_installation: { kernel: 'crag', payload_tag: oldPayload, version: '3.1.30' },
  }
  fs.writeFileSync(path.join(root, 'vms', `${vm.id}.json`), JSON.stringify(vm))
  let catalog
  let pulls
  let installs
  let imageOutdated
  const reset = () => {
    catalog = { id: 'crag', ready: true, version: '3.1.30', payload_tag: oldPayload, release_tag: oldRelease }
    pulls = 0
    installs = []
    imageOutdated = false
  }
  const ops = {
    describeKernelCatalog: () => [catalog],
    inspectContainer: () => ({ running: true }),
    slotContainerImageMismatch: () => imageOutdated,
    pullKernelRelease: async () => {
      pulls++
      return { ok: true, release: {} }
    },
    installKernelTargets: async ({ targets }) => {
      installs.push(...targets)
      return { items: targets.map(({ id }) => ({ id, ok: true })) }
    },
  }
  for (const [cragTag, code] of [
    [newRelease, 'kernel_release_changed'],
    [newPayload, 'crag_payload_changed'],
  ]) {
    for (const dryRun of [false, true]) {
      for (const outdated of [false, true]) {
        reset()
        imageOutdated = outdated
        const result = await reconcileFleet(root, {
          components: ['crag'],
          cragTag,
          dryRun,
          recreateOutdatedImages: true,
          ops,
        })
        assert.equal(result.ok, false)
        assert.equal(result.items[0].action, 'blocked')
        assert.equal(result.items[0].code, code)
        assert.equal(result.summary.failed, 1)
        assert.equal(result.crag_target.release_tag, oldRelease)
        assert.equal(result.crag_target.payload_tag, oldPayload)
        assert.equal(result.crag_target.requested_tag, cragTag)
        assert.equal(pulls, 0)
        assert.deepEqual(installs, [])
      }
    }
    reset()
    const preview = await reconcileFleet(root, { components: ['crag'], cragTag, dryRun: true, pullCrag: true, ops })
    assert.equal(preview.ok, true)
    assert.equal(preview.crag_target.would_pull, true)
    assert.equal(preview.items[0].action, 'hot_reload')
    assert.equal(preview.summary.updated, 0)
    assert.equal(pulls, 0)
    assert.deepEqual(installs, [])

    reset()
    const stalePull = await reconcileFleet(root, { components: ['crag'], cragTag, pullCrag: true, ops })
    assert.equal(stalePull.ok, false, 'a reported successful pull must still be checked against the refreshed catalog')
    assert.equal(stalePull.items[0].code, code)
    assert.equal(pulls, 1)
    assert.deepEqual(installs, [])

    reset()
    const applied = await reconcileFleet(root, {
      components: ['crag'],
      cragTag,
      pullCrag: true,
      ops: {
        ...ops,
        pullKernelRelease: async () => {
          pulls++
          catalog = { ...catalog, version: '3.1.31', payload_tag: newPayload, release_tag: newRelease }
          return { ok: true, release: {} }
        },
      },
    })
    assert.equal(applied.ok, true)
    assert.equal(applied.summary.updated, 1)
    assert.equal(applied.crag_target.release_tag, newRelease)
    assert.equal(installs.length, 1)
    assert.equal(installs[0][cragTag === newRelease ? 'expected_tag' : 'payload_tag'], cragTag)
  }
  for (const cragTag of ['', oldRelease, oldPayload]) {
    reset()
    const current = await reconcileFleet(root, { components: ['crag'], cragTag, ops })
    assert.equal(current.ok, true)
    assert.equal(current.items[0].reason, 'up_to_date')
    assert.deepEqual(installs, [])
  }

  const seenPullOpts = []
  const pullOps = {
    ...ops,
    pullKernelRelease: async (_root, pullOpts) => {
      seenPullOpts.push(pullOpts)
      return { ok: true, release: {} }
    },
  }
  await reconcileFleet(root, { components: ['crag'], pullCrag: true, ops: pullOps })
  await reconcileFleet(root, { components: ['crag'], pullCrag: true, latest: true, ops: pullOps })
  await reconcileFleet(root, { components: ['crag'], cragTag: oldRelease, pullCrag: true, latest: true, ops: pullOps })
  assert.deepEqual(seenPullOpts, [
    { kernel: 'crag', tag: '', latest: false },
    { kernel: 'crag', tag: '', latest: true },
    { kernel: 'crag', tag: oldRelease, latest: false },
  ])
})

function runScript(scriptPath, args = [], env = {}) {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, [scriptPath, ...args], {
      cwd: process.cwd(),
      env: { ...process.env, ...env },
      stdio: ['ignore', 'pipe', 'pipe'],
    })
    let stdout = ''
    let stderr = ''
    child.stdout.on('data', (chunk) => (stdout += chunk))
    child.stderr.on('data', (chunk) => (stderr += chunk))
    child.once('error', reject)
    child.once('close', (code) => resolve({ code, stdout, stderr }))
  })
}

test('parseDfPosix and computeProactiveDiskGb accurately detect high occupancy and compute target size', () => {
  const sample = [
    'Filesystem     1024-blocks   Used Available Capacity Mounted on',
    '/dev/vda             27264  24500      2764      90% /var/lib/kin-slot',
  ].join('\n')
  const df = parseDfPosix(sample)
  assert.deepEqual(df, {
    filesystem: '/dev/vda',
    total_kb: 27264,
    used_kb: 24500,
    avail_kb: 2764,
    used_pct: 90,
    mount: '/var/lib/kin-slot',
  })
  assert.equal(parseDfPosix('invalid'), null)

  // 1 GiB disk at 85% -> proactively bumps to 2 GiB
  assert.equal(computeProactiveDiskGb({ currentTargetGb: 1, hostGb: 1, usedKb: 890_000, usedPct: 85, warnPct: 80 }), 2)
  // Below threshold -> keeps target unchanged
  assert.equal(computeProactiveDiskGb({ currentTargetGb: 2, hostGb: 2, usedKb: 500_000, usedPct: 24, warnPct: 80 }), 2)
  // Security boundary: spoofed/inflated guest usedKb > host image bytes cannot jump past 2x host size to 200G
  assert.equal(
    computeProactiveDiskGb({
      currentTargetGb: 1,
      hostGb: 1,
      hostBytes: 1024 ** 3,
      usedKb: 200_000_000,
      usedPct: 99,
      warnPct: 80,
    }),
    2,
  )
})

test('maintainFleet dry-run previews and --apply remediates config drift, proactive disk growth, legacy qcow2, and stale state', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm-maintain-fleet-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms', 'vm-01', 'kvm'), { recursive: true })
  fs.mkdirSync(path.join(root, 'vms', 'vm-01', 'crag-rollback-stale'), { recursive: true })
  fs.mkdirSync(path.join(root, 'vms', 'vm-02', 'kvm'), { recursive: true })
  fs.mkdirSync(path.join(root, 'vms', 'vm-03', 'kvm'), { recursive: true })

  // vm-01: custom-erofs max tier with disk_gb=1, 32M ext4, proxy_cli_enabled drift, missing smbios, legacy schedule
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-01.json'),
    JSON.stringify({
      id: 'vm-01',
      status: 'running',
      kernel: 'crag-debian13',
      dataplane: 'crag',
      runtime: { type: 'kvm' },
      claude: { account_tier: 'max' },
      machine: { memory: '1g', vcpus: 2, disk_gb: 1, mac: '52:54:00:11:22:33', disk_serial: 'KIN111' },
      proxy: null,
      proxy_cli_enabled: true,
      schedulable: false,
      schedule_disabled_reason: 'disabled',
      kernel_restart_pending: 'old_restart',
    }),
  )
  const ext4Path01 = path.join(root, 'vms', 'vm-01', 'kvm', 'slot-state.ext4')
  fs.writeFileSync(ext4Path01, Buffer.alloc(32 * 1024 * 1024))

  // vm-02: legacy qcow2 with disk_gb=2 (< 10G floor)
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-02.json'),
    JSON.stringify({
      id: 'vm-02',
      status: 'stopped',
      kernel: 'debian-12',
      runtime: { type: 'kvm' },
      machine: { memory: '1g', vcpus: 2, disk_gb: 2, mac: '52:54:00:22:33:44', disk_serial: 'KIN222' },
    }),
  )
  const qcowPath02 = path.join(root, 'vms', 'vm-02', 'kvm', 'disk.qcow2')
  fs.writeFileSync(qcowPath02, Buffer.alloc(1024))
  fs.writeFileSync(path.join(root, 'vms', 'vm-02', 'kvm', 'overlay.size'), '2\n')

  // vm-03: custom-erofs at 1G target & 1G image, but guest df reports 88% full -> proactive bump to 2G
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-03.json'),
    JSON.stringify({
      id: 'vm-03',
      status: 'running',
      kernel: 'crag-debian13',
      dataplane: 'crag',
      runtime: { type: 'kvm' },
      machine: {
        memory: '1g',
        vcpus: 2,
        disk_gb: 1,
        mac: '52:54:00:33:44:55',
        disk_serial: 'KIN333',
        smbios: { manufacturer: 'Dell Inc.', product: 'OptiPlex 7090', version: '1.0', family: 'OptiPlex' },
      },
    }),
  )
  fs.writeFileSync(path.join(root, 'vms', 'vm-03', 'kvm', 'slot-state.ext4'), Buffer.alloc(1024 ** 3))

  // vm-04: docker slot with high df usage (warn only)
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-04.json'),
    JSON.stringify({
      id: 'vm-04',
      status: 'running',
      kernel: 'ubuntu-24.04',
      dataplane: 'wrap',
      runtime: { type: 'docker' },
      proxy_cli_enabled: false,
    }),
  )

  const resizedExt4 = []
  const resizedQcow = []
  const stoppedIds = []
  const startedIds = []

  const ops = {
    inspectContainerOutcome: (name) => {
      if (name === 'kin-02') return { status: 'missing' }
      return {
        status: 'found',
        container: { name, running: true, restarting: false, image: 'img:latest', imageId: 'sha256:aaa' },
      }
    },
    readDockerContainerEnv: (name) => ({
      KIN_KVM_MAC: name === 'kin-01' ? '52:54:00:11:22:33' : '52:54:00:33:44:55',
      KIN_KVM_DISK_SERIAL: name === 'kin-01' ? 'KIN111' : 'KIN333',
      KIN_KVM_DISK_GB: '1',
    }),
    slotContainerImageMismatch: () => false,
    inspectQcow2: () => ({ virtualBytes: 2 * 1024 ** 3, actualBytes: 1024 }),
    execGuestDf: (vm) => {
      if (vm.id === 'vm-01')
        return { mount: '/var/lib/kin-slot', total_kb: 27000, used_kb: 25000, avail_kb: 2000, used_pct: 93 }
      if (vm.id === 'vm-03')
        return { mount: '/var/lib/kin-slot', total_kb: 980000, used_kb: 862400, avail_kb: 117600, used_pct: 88 }
      if (vm.id === 'vm-04')
        return { mount: '/home/kincli', total_kb: 1000000, used_kb: 850000, avail_kb: 150000, used_pct: 85 }
      return null
    },
    stopSlot: async (vm) => {
      stoppedIds.push(vm.id)
      return { ok: true }
    },
    startSlotReady: async (vm) => {
      startedIds.push(vm.id)
      return { ok: true }
    },
    resizeSlotStateExt4: ({ stateImg, targetBytes }) => {
      resizedExt4.push({ stateImg, targetBytes })
      fs.truncateSync(stateImg, targetBytes)
      return { ok: true, changed: true }
    },
    resizeLegacyQcow2: ({ qcow2Path, overlaySizePath, targetGb }) => {
      resizedQcow.push({ qcow2Path, targetGb })
      if (overlaySizePath) fs.writeFileSync(overlaySizePath, `${targetGb}\n`)
      return { ok: true, changed: true, targetGb }
    },
  }

  const dry = await maintainFleet(root, {
    dryRun: true,
    components: ['config', 'disk', 'runtime'],
    ops,
  })
  assert.equal(dry.ok, true)
  assert.equal(dry.mode, 'dry_run')
  assert.equal(dry.summary.drift_found, 4)
  assert.equal(dry.summary.planned, 2)
  assert.equal(dry.summary.warned, 2)
  assert.equal(resizedExt4.length, 0)
  assert.equal(resizedQcow.length, 0)
  assert.equal(JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-01.json'), 'utf8')).machine.disk_gb, 1)

  const table = formatMaintainTable(dry)
  assert.match(table, /\[vm-maintain\] mode=dry_run/)
  assert.match(table, /vm-01/)
  assert.match(table, /93%/)

  const applied = await maintainFleet(root, {
    dryRun: false,
    components: ['config', 'disk', 'runtime'],
    ops,
  })
  assert.equal(applied.ok, true)
  assert.equal(applied.summary.remediated, 3)
  assert.equal(applied.summary.warned, 1)
  assert.equal(applied.summary.failed, 0)

  const vm01After = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-01.json'), 'utf8'))
  assert.equal(vm01After.machine.disk_gb, 2)
  assert.equal(vm01After.proxy_cli_enabled, false)
  assert.equal(vm01After.schedule_off, true)
  assert.ok(vm01After.machine.smbios?.manufacturer)
  assert.equal(vm01After.kernel_restart_pending, 'old_restart')
  assert.equal(fs.existsSync(path.join(root, 'vms', 'vm-01', 'crag-rollback-stale')), false)
  assert.equal(fs.statSync(ext4Path01).size, 2 * 1024 ** 3)

  const vm02After = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-02.json'), 'utf8'))
  assert.equal(vm02After.machine.disk_gb, 10)
  assert.equal(fs.readFileSync(path.join(root, 'vms', 'vm-02', 'kvm', 'overlay.size'), 'utf8').trim(), '10')

  const vm03After = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-03.json'), 'utf8'))
  assert.equal(vm03After.machine.disk_gb, 2)
  assert.equal(fs.statSync(path.join(root, 'vms', 'vm-03', 'kvm', 'slot-state.ext4')).size, 2 * 1024 ** 3)

  assert.deepEqual(stoppedIds.sort(), ['vm-01', 'vm-03'])
  assert.deepEqual(startedIds.sort(), ['vm-01', 'vm-03'])
})

test('resizeSlotStateExt4 expands real ext4 image with e2fsck/resize2fs preserving credentials and never shrinks', (t) => {
  const envPath = { ...process.env, PATH: `/usr/sbin:/sbin:${process.env.PATH || '/usr/bin:/bin'}` }
  const hasE2fs =
    spawnSync('which', ['mke2fs'], { env: envPath }).status === 0 &&
    spawnSync('which', ['e2fsck'], { env: envPath }).status === 0 &&
    spawnSync('which', ['resize2fs'], { env: envPath }).status === 0 &&
    spawnSync('which', ['debugfs'], { env: envPath }).status === 0
  if (!hasE2fs) {
    t.skip('e2fsprogs (mke2fs/e2fsck/resize2fs/debugfs) not installed')
    return
  }

  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'vm-maintain-ext4-'))
  t.after(() => fs.rmSync(tmp, { recursive: true, force: true }))
  const stage = path.join(tmp, 'stage')
  fs.mkdirSync(path.join(stage, 'home', '.claude'), { recursive: true })
  const credPayload = '{"claudeAiOauth":{"accessToken":"sk-ant-oat01-maintain-keep"}}\n'
  fs.writeFileSync(path.join(stage, 'home', '.claude', 'credentials.json'), credPayload)

  const stateImg = path.join(tmp, 'slot-state.ext4')
  const mk = spawnSync('mke2fs', ['-t', 'ext4', '-L', 'kinstate', '-d', stage, '-q', stateImg, '32M'], {
    encoding: 'utf8',
    env: envPath,
  })
  assert.equal(mk.status, 0, `mke2fs failed: ${mk.stderr}`)
  assert.equal(fs.statSync(stateImg).size, 32 * 1024 * 1024)

  const res1 = resizeSlotStateExt4({
    stateImg,
    targetBytes: 128 * 1024 * 1024,
  })
  assert.equal(res1.ok, true, res1.error)
  assert.equal(res1.changed, true)
  assert.equal(fs.statSync(stateImg).size, 128 * 1024 * 1024)
  assert.equal(
    execFileSync('debugfs', ['-R', 'cat /home/.claude/credentials.json', stateImg], { encoding: 'utf8', env: envPath }),
    credPayload,
  )

  // Never shrinks when target < current
  const resNoShrink = resizeSlotStateExt4({
    stateImg,
    targetBytes: 64 * 1024 * 1024,
  })
  assert.equal(resNoShrink.ok, true)
  assert.equal(resNoShrink.changed, false)
  assert.equal(fs.statSync(stateImg).size, 128 * 1024 * 1024)
})

async function applyFailedResize(t, { running, resizeResult, startResult = { ok: true } }) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm-maintain-failed-resize-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms', 'vm-01', 'kvm'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-01.json'),
    JSON.stringify({
      id: 'vm-01',
      status: running ? 'running' : 'stopped',
      kernel: 'crag-debian13',
      dataplane: 'crag',
      runtime: { type: 'kvm' },
      claude: { account_tier: 'max' },
      machine: { memory: '1g', vcpus: 2, disk_gb: 2, mac: '52:54:00:11:22:33', disk_serial: 'KIN111' },
    }),
  )
  fs.writeFileSync(path.join(root, 'vms', 'vm-01', 'kvm', 'slot-state.ext4'), Buffer.alloc(32 * 1024 * 1024))
  const calls = []
  const report = await maintainFleet(root, {
    dryRun: false,
    components: ['config', 'disk'],
    ops: {
      inspectContainerOutcome: (name) => ({
        status: 'found',
        container: { name, running, restarting: false, image: 'img:latest', imageId: 'sha256:aaa' },
      }),
      readDockerContainerEnv: () => ({
        KIN_KVM_MAC: '52:54:00:11:22:33',
        KIN_KVM_DISK_SERIAL: 'KIN111',
        KIN_KVM_DISK_GB: '2',
      }),
      slotContainerImageMismatch: () => false,
      execGuestDf: () => null,
      stopSlot: async (vm) => (calls.push(`stop:${vm.id}`), { ok: true }),
      startSlotReady: async (vm) => (calls.push(`start:${vm.id}`), startResult),
      resizeSlotStateExt4: () => (calls.push('resize'), resizeResult),
    },
  })
  return { calls, report, item: report.items.find((x) => x.id === 'vm-01') }
}

test('maintainFleet --apply restarts a running slot it stopped when the offline resize fails', async (t) => {
  const resizeResult = {
    ok: false,
    code: 'e2fsprogs_unavailable',
    error: 'e2fsck/resize2fs and fallback KVM image unavailable',
  }
  const failed = await applyFailedResize(t, { running: true, resizeResult })
  assert.deepEqual(failed.calls, ['stop:vm-01', 'resize', 'start:vm-01'])
  assert.equal(failed.report.ok, false)
  assert.equal(failed.report.summary.failed, 1)
  assert.match(failed.item.error, /fallback KVM image unavailable/)
  assert.doesNotMatch(failed.item.error, /restart after failed resize/)

  // The restart itself can fail too: both causes must reach the report, the resize error first.
  const both = await applyFailedResize(t, {
    running: true,
    resizeResult,
    startResult: { ok: false, error: 'kernel_not_ready' },
  })
  assert.deepEqual(both.calls, ['stop:vm-01', 'resize', 'start:vm-01'])
  assert.match(
    both.item.error,
    /^e2fsck\/resize2fs and fallback KVM image unavailable; restart after failed resize also failed: kernel_not_ready$/,
  )

  // A slot that was already stopped must stay stopped: nothing to stop, nothing to start.
  const idle = await applyFailedResize(t, { running: false, resizeResult })
  assert.deepEqual(idle.calls, ['resize'])
  assert.equal(idle.report.summary.failed, 1)
})

test('maintainFleet reconciles DB inventory drift and clears stale circuits and expired runtime cooldowns', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm-maintain-db-circuit-'))
  const dataDir = path.join(root, 'data')
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  fs.mkdirSync(dataDir, { recursive: true })

  const testDb = await openTestDatabase({ global: true, prefix: 'vm_maintain_db_circuit' })
  const { db } = testDb
  t.after(async () => {
    await testDb.close()
    fs.rmSync(root, { recursive: true, force: true })
  })

  const vm10 = {
    id: 'vm-10',
    name: '10',
    status: 'running',
    kernel: 'ubuntu-24.04',
    runtime: { type: 'docker' },
    claude: { account_uuid: 'acc-10', has_access: true, account_tier: 'max' },
    machine: {
      memory: '1g',
      vcpus: 2,
      disk_gb: 2,
      smbios: { manufacturer: 'Dell Inc.', product: 'XPS', family: 'XPS' },
    },
    proxy_cli_enabled: false,
  }
  fs.writeFileSync(path.join(root, 'vms', 'vm-10.json'), JSON.stringify(vm10))

  const nowMs = 1_700_000_000_000
  const circuit = new UnitCircuit({ now: () => nowMs })
  const rtRepo = new AccountRuntimeRepo(db)
  circuit.bindRepo(rtRepo)
  db.prepare(
    `INSERT INTO accounts (id, vm_id, platform, type, status, schedulable, created_at, updated_at) VALUES (?, ?, 'anthropic', 'oauth', 'ready', 1, '2026-01-01', '2026-01-01')`,
  ).run('acc-10', 'vm-10')
  rtRepo.upsert({
    account_id: 'acc-10',
    vm_id: 'vm-10',
    status: 'cooldown',
    cooldown_until: nowMs - 5_000,
    cooldown_reason: 'oauth_revoked',
    model_states: {
      __circuit: { state: 'open', failures: 3, openUntil: nowMs - 1_000 },
    },
  })

  const resetApiCalls = []
  const dry = await maintainFleet(root, {
    dryRun: true,
    components: ['inventory', 'circuit'],
    db,
    unitCircuit: circuit,
    now: () => nowMs,
  })
  assert.equal(dry.ok, true)
  assert.ok(dry.inventory.db_drifted_ids.includes('vm-10'))
  const codes = dry.items[0].findings.map((f) => f.code)
  assert.ok(codes.includes('db_sync_drift'))
  assert.ok(codes.includes('stale_circuit_expired'))
  assert.ok(codes.includes('stale_grant_revoke_cooldown'))
  assert.ok(codes.includes('expired_runtime_cooldown'))

  const applied = await maintainFleet(root, {
    dryRun: false,
    components: ['inventory', 'circuit'],
    db,
    unitCircuit: circuit,
    ops: { resetCircuitApi: (id) => resetApiCalls.push(id) },
    now: () => nowMs,
  })
  assert.equal(applied.ok, true)
  assert.deepEqual(resetApiCalls, ['vm-10'])
  assert.ok(new VmsRepo(db).get('vm-10'))
  const rtAfter = rtRepo.get('acc-10')
  assert.equal(rtAfter.model_states.__circuit, undefined)
  assert.equal(rtAfter.cooldown_until, null)
  assert.equal(rtAfter.cooldown_reason, null)
})

test('vm-maintain CLI and fleet-services --maintain enforce flags, exit codes, and server API contract', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm-maintain-cli-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-01.json'),
    JSON.stringify({
      id: 'vm-01',
      status: 'stopped',
      kernel: 'crag-debian13',
      dataplane: 'crag',
      runtime: { type: 'kvm' },
      machine: { disk_gb: 500 },
      proxy_cli_enabled: true,
    }),
  )

  const helpRes = await runScript('legacy/scripts/vm-maintain.mjs', ['--help'])
  assert.equal(helpRes.code, 0)
  assert.match(helpRes.stdout, /--dry-run/)

  const badFlag = await runScript('legacy/scripts/vm-maintain.mjs', ['--bogus-flag'])
  assert.equal(badFlag.code, 64)

  const badComponents = await runScript('legacy/scripts/vm-maintain.mjs', ['--components=bogus'])
  assert.equal(badComponents.code, 64)

  const badIds = await runScript('legacy/scripts/vm-maintain.mjs', ['--ids=../bad'])
  assert.equal(badIds.code, 64)

  const conflict = await runScript('legacy/scripts/vm-maintain.mjs', ['--dry-run', '--apply'])
  assert.equal(conflict.code, 64)

  const strictDry = await runScript('legacy/scripts/vm-maintain.mjs', [
    root,
    '--dry-run',
    '--strict',
    '--offline',
    '--components=config',
    '--json',
  ])
  assert.equal(strictDry.code, 2)
  const parsed = JSON.parse(strictDry.stdout)
  assert.equal(parsed.mode, 'dry_run')
  assert.equal(parsed.summary.drift_found, 1)

  // Delegating through legacy/scripts/fleet-services.mjs --maintain
  const viaFleet = await runScript('legacy/scripts/fleet-services.mjs', [
    '--maintain',
    root,
    '--dry-run',
    '--offline',
    '--components=config',
    '--json',
  ])
  assert.equal(viaFleet.code, 0, viaFleet.stderr)
  assert.equal(JSON.parse(viaFleet.stdout).items[0].id, 'vm-01')

  // Live control-plane server mode delegates CRAG/telemetry to /api/panel/fleet/reconcile
  await withServer(
    {
      '/health': () => ({ status: 'ok' }),
      '/api/panel/fleet/reconcile': (raw) => {
        const body = JSON.parse(raw)
        assert.equal(body.dry_run, false)
        assert.deepEqual(body.components, ['crag', 'telemetry'])
        return {
          ok: true,
          data: {
            ok: true,
            dry_run: false,
            summary: { total: 1, hot_reload: 0, updated: 0, failed: 0 },
            items: [{ id: 'vm-01', action: 'skip', reason: 'up_to_date', ok: true }],
            telemetry: { ok_count: 1, skipped_count: 0, failed_count: 0, items: [{ id: 'vm-01', ok: true }] },
          },
        }
      },
    },
    async (base, requests) => {
      const res = await runScript(
        'legacy/scripts/vm-maintain.mjs',
        [root, '--apply', '--no-resize', '--components=config,crag,telemetry', '--json'],
        { KIN_AUTO_SYNC_BASE: base, VM2API_API_KEY: 'test-key' },
      )
      assert.equal(res.code, 0, res.stderr)
      assert.ok(requests.some((r) => r.url === '/api/panel/fleet/reconcile'))
      const out = JSON.parse(res.stdout)
      assert.equal(out.mode, 'apply')
      assert.equal(out.summary.remediated, 1)
      const vmAfter = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-01.json'), 'utf8'))
      assert.equal(vmAfter.machine.disk_gb, 1)
    },
  )

  // Subsequent --dry-run --strict after --apply exits 0 (disk_gb > VM_DISK_GB_MAX fully remediated)
  const cleanStrict = await runScript('legacy/scripts/vm-maintain.mjs', [
    root,
    '--dry-run',
    '--strict',
    '--offline',
    '--components=config',
    '--json',
  ])
  assert.equal(cleanStrict.code, 0, cleanStrict.stdout)
})

test('maintainFleet ignores disk_gb on docker VMs and fixes legacy custom-erofs disk_gb=10 drift without bloating 1G/2G images', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm-maintain-legacy10-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  for (const id of ['vm-01', 'vm-31', 'vm-33', 'vm-34', 'vm-39', 'vm-40']) {
    fs.mkdirSync(path.join(root, 'vms', id, 'kvm'), { recursive: true })
  }

  // Docker slot with smbios only + stale routing.vm.disk_gb=10 -> must NOT trigger disk_gb_drift
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-01.json'),
    JSON.stringify({
      id: 'vm-01',
      status: 'running',
      kernel: 'ubuntu-24.04',
      runtime: { type: 'docker' },
      machine: { smbios: { manufacturer: 'Dell Inc.', product: 'Latitude 5440', family: 'Latitude' } },
      proxy_cli_enabled: false,
    }),
  )

  const writeSparse = (p, bytes) => {
    fs.writeFileSync(p, '')
    fs.truncateSync(p, bytes)
  }

  // Hotfixed custom-erofs pro VM (1 GiB ext4 + legacy disk_gb=10) -> fixes config 10->1, no resize
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-31.json'),
    JSON.stringify({
      id: 'vm-31',
      status: 'running',
      kernel: 'crag-debian13',
      runtime: { type: 'kvm' },
      claude: { account_tier: 'pro' },
      machine: {
        memory: '1g',
        vcpus: 2,
        disk_gb: 10,
        mac: '52:54:00:aa:bb:01',
        disk_serial: 'KIN01',
        smbios: { manufacturer: 'Acer', product: 'Veriton', family: 'Veriton' },
      },
      proxy_cli_enabled: false,
    }),
  )
  writeSparse(path.join(root, 'vms', 'vm-31', 'kvm', 'slot-state.ext4'), 1024 ** 3)

  // Hotfixed custom-erofs max VM (2 GiB ext4 + legacy disk_gb=10) -> fixes config 10->2, no resize
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-33.json'),
    JSON.stringify({
      id: 'vm-33',
      status: 'running',
      kernel: 'crag-debian13',
      runtime: { type: 'kvm' },
      claude: { account_tier: 'max' },
      machine: {
        memory: '1g',
        vcpus: 2,
        disk_gb: 10,
        mac: '52:54:00:aa:bb:03',
        disk_serial: 'KIN03',
        smbios: { manufacturer: 'HP', product: 'EliteDesk', family: 'HP' },
      },
      proxy_cli_enabled: false,
    }),
  )
  writeSparse(path.join(root, 'vms', 'vm-33', 'kvm', 'slot-state.ext4'), 2 * 1024 ** 3)

  // Unfixed custom-erofs pro VM (32 MiB ext4 + legacy disk_gb=10) -> fixes config 10->1 and resizes 32M->1G (NOT 10G)
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-34.json'),
    JSON.stringify({
      id: 'vm-34',
      status: 'stopped',
      kernel: 'crag-debian13',
      runtime: { type: 'kvm' },
      claude: { account_tier: 'pro' },
      machine: {
        memory: '1g',
        vcpus: 2,
        disk_gb: 10,
        mac: '52:54:00:aa:bb:04',
        disk_serial: 'KIN04',
        smbios: { manufacturer: 'Dell Inc.', product: 'XPS', family: 'XPS' },
      },
      proxy_cli_enabled: false,
    }),
  )
  const ext4Path34 = path.join(root, 'vms', 'vm-34', 'kvm', 'slot-state.ext4')
  writeSparse(ext4Path34, 32 * 1024 * 1024)

  // Deliberate 10 GiB custom-erofs VM (10 GiB ext4 + disk_gb=10) -> preserved healthy at 10G
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-39.json'),
    JSON.stringify({
      id: 'vm-39',
      status: 'stopped',
      kernel: 'crag-debian13',
      runtime: { type: 'kvm' },
      machine: {
        memory: '1g',
        vcpus: 2,
        disk_gb: 10,
        mac: '52:54:00:aa:bb:39',
        disk_serial: 'KIN39',
        smbios: { manufacturer: 'Dell Inc.', product: 'OptiPlex', family: 'OptiPlex' },
      },
      proxy_cli_enabled: false,
    }),
  )
  writeSparse(path.join(root, 'vms', 'vm-39', 'kvm', 'slot-state.ext4'), 10 * 1024 ** 3)

  // Legacy qcow2 VM (10 GiB qcow2 + disk_gb=10) -> preserved healthy at 10G
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-40.json'),
    JSON.stringify({
      id: 'vm-40',
      status: 'stopped',
      kernel: 'debian-12',
      runtime: { type: 'kvm' },
      machine: {
        memory: '1g',
        vcpus: 2,
        disk_gb: 10,
        mac: '52:54:00:aa:bb:40',
        disk_serial: 'KIN40',
        smbios: { manufacturer: 'Dell Inc.', product: 'OptiPlex', family: 'OptiPlex' },
      },
      proxy_cli_enabled: false,
    }),
  )
  fs.writeFileSync(path.join(root, 'vms', 'vm-40', 'kvm', 'disk.qcow2'), Buffer.alloc(1024))

  const resized = []
  const ops = {
    inspectContainerOutcome: (name) =>
      name === 'kin-31' || name === 'kin-33' || name === 'kin-01'
        ? { status: 'found', container: { name, running: true, restarting: false, image: 'img:1', imageId: 'sha:1' } }
        : { status: 'missing' },
    readDockerContainerEnv: (name) =>
      name === 'kin-31'
        ? { KIN_KVM_MAC: '52:54:00:aa:bb:01', KIN_KVM_DISK_SERIAL: 'KIN01', KIN_KVM_DISK_GB: '10' }
        : { KIN_KVM_MAC: '52:54:00:aa:bb:03', KIN_KVM_DISK_SERIAL: 'KIN03', KIN_KVM_DISK_GB: '10' },
    slotContainerImageMismatch: () => false,
    inspectQcow2: () => ({ virtualBytes: 10 * 1024 ** 3, actualBytes: 1024 }),
    execGuestDf: () => ({
      mount: '/var/lib/kin-slot',
      total_kb: 1000000,
      used_kb: 20000,
      avail_kb: 980000,
      used_pct: 2,
    }),
    stopSlot: async () => ({ ok: true }),
    startSlotReady: async () => ({ ok: true }),
    resizeSlotStateExt4: ({ stateImg, targetBytes }) => {
      resized.push({ stateImg, targetBytes })
      fs.truncateSync(stateImg, targetBytes)
      return { ok: true, changed: true }
    },
  }

  const report = await maintainFleet(root, {
    dryRun: false,
    routing: { vm: { disk_gb: 10 } },
    components: ['config', 'disk', 'runtime'],
    ops,
  })
  assert.equal(report.ok, true)

  const byId = new Map(report.items.map((item) => [item.id, item]))
  assert.equal(byId.get('vm-01').outcome, 'healthy')
  assert.equal(byId.get('vm-01').disk.target_gb, null)
  assert.equal(byId.get('vm-39').outcome, 'healthy')
  assert.equal(byId.get('vm-40').outcome, 'healthy')

  // Only vm-34 (32M -> 1G) should be resized; vm-31 (1G) and vm-33 (2G) must NOT bloat to 10G
  assert.deepEqual(resized, [{ stateImg: ext4Path34, targetBytes: 1024 ** 3 }])
  assert.equal(JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-31.json'), 'utf8')).machine.disk_gb, 1)
  assert.equal(JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-33.json'), 'utf8')).machine.disk_gb, 2)
  assert.equal(JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-34.json'), 'utf8')).machine.disk_gb, 1)
  assert.equal(JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-39.json'), 'utf8')).machine.disk_gb, 10)
})

test('config maintenance preserves a failed kernel restart for the kernel-sync retry path', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'maintain-pending-restart-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  const file = path.join(root, 'vms', 'vm-01.json')
  for (const status of ['running', 'stopped', 'starting']) {
    fs.writeFileSync(file, JSON.stringify({ id: 'vm-01', status, kernel_restart_pending: 'kernel_restart_failed' }))
    const report = await maintainFleet(root, {
      dryRun: false,
      components: ['config'],
      ops: {
        inspectContainerOutcome: () => ({ status: 'missing' }),
        startSlotReady: () => {
          assert.fail('config-only maintenance must not restart')
        },
      },
    })
    assert.equal(JSON.parse(fs.readFileSync(file)).kernel_restart_pending, 'kernel_restart_failed')
    assert.ok(!report.items[0].applied_actions.includes('clear_kernel_restart_pending'))
  }
})

test('offline ext4 resize preserves the grown image on late failure and verifies recovery at the same size', (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'maintain-resize-recovery-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  const stateImg = path.join(dir, 'slot-state.ext4')
  const env = { ...process.env, PATH: `/usr/sbin:/sbin:${process.env.PATH}` }
  const mk = spawnSync('mke2fs', ['-t', 'ext4', '-q', stateImg, '32M'], { encoding: 'utf8', env })
  if (mk.error?.code === 'ENOENT') {
    t.skip('e2fsprogs unavailable')
    return
  }
  assert.equal(mk.status, 0, mk.stderr)
  let failLate = true
  let calls = 0
  const run = ([cmd, ...args]) => {
    const res = spawnSync(cmd, args, { encoding: 'utf8', env })
    if (cmd.endsWith('resize2fs')) {
      calls += 1
      if (failLate) {
        assert.equal(res.status, 0, res.stderr)
        return { ok: false, code: 1, stderr: 'injected late failure after metadata growth' }
      }
    }
    return { ok: res.status === 0, code: res.status, stdout: res.stdout, stderr: res.stderr }
  }
  const opts = { stateImg, targetBytes: 128 * 1024 ** 2, run, findTool: (tool) => tool }
  const failed = resizeSlotStateExt4(opts)
  assert.equal(failed.ok, false)
  assert.equal(failed.restartSafe, false)
  assert.equal(fs.statSync(stateImg).size, opts.targetBytes)
  assert.ok(fs.existsSync(`${stateImg}.resize-pending`))
  failLate = false
  assert.equal(resizeSlotStateExt4({ ...opts, targetBytes: 64 * 1024 ** 2 }).ok, true)
  assert.equal(calls, 2, 'pending resize must not be skipped just because the image is large enough')
  assert.equal(fs.statSync(stateImg).size, opts.targetBytes, 'recovery never shrinks')
  assert.equal(fs.existsSync(`${stateImg}.resize-pending`), false)
  assert.equal(spawnSync('e2fsck', ['-fn', stateImg], { env }).status, 0)
})

test('unsafe resize failures do not restart a serving slot onto an unverified disk', async (t) => {
  const failed = await applyFailedResize(t, {
    running: true,
    resizeResult: {
      ok: false,
      code: 'resize2fs_failed',
      restartSafe: false,
      error: 'filesystem verification required',
    },
  })
  assert.deepEqual(failed.calls, ['stop:vm-01', 'resize'])
  assert.equal(failed.report.ok, false)
})

test('container resize helper preserves recovery marker on failure and retries an already enlarged image', (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'maintain-helper-recovery-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  const stateImg = path.join(dir, 'slot-state.ext4')
  fs.writeFileSync(stateImg, Buffer.alloc(1024))
  let fail = true
  const opts = {
    stateImg,
    targetBytes: 4096,
    kvmImage: 'fixture',
    kvmDir: dir,
    findTool: () => null,
    toHost: (p) => p,
    run: (argv) => {
      assert.equal(argv[0], 'docker')
      const script = argv.at(-1).replaceAll('/slot/kvm/slot-state.ext4', stateImg)
      // Run the actual helper shell, with fake filesystem tools only.
      const shell = `e2fsck() { return 0; }; resize2fs() { return ${fail ? 1 : 0}; }; ${script}`
      const r = spawnSync('sh', ['-c', shell], { encoding: 'utf8' })
      return { ok: r.status === 0, code: r.status, stdout: r.stdout, stderr: r.stderr }
    },
  }
  const failed = resizeSlotStateExt4(opts)
  assert.equal(failed.restartSafe, false)
  assert.equal(fs.statSync(stateImg).size, 4096)
  assert.ok(fs.existsSync(`${stateImg}.resize-pending`))
  fail = false
  assert.equal(resizeSlotStateExt4(opts).ok, true)
  assert.equal(fs.existsSync(`${stateImg}.resize-pending`), false)
})

test('maintenance plans recovery even when a pending state image already meets its target size', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'maintain-pending-image-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const dir = path.join(root, 'vms', 'vm-01', 'kvm')
  fs.mkdirSync(dir, { recursive: true })
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-01.json'),
    JSON.stringify({
      id: 'vm-01',
      status: 'stopped',
      kernel: 'crag-debian13',
      dataplane: 'crag',
      runtime: { type: 'kvm' },
      machine: { disk_gb: 1 },
    }),
  )
  const img = path.join(dir, 'slot-state.ext4')
  fs.writeFileSync(img, '')
  fs.truncateSync(img, 1024 ** 3)
  fs.writeFileSync(`${img}.resize-pending`, 'pending')
  let repairs = 0
  const report = await maintainFleet(root, {
    dryRun: false,
    components: ['disk'],
    ops: {
      inspectContainerOutcome: () => ({ status: 'missing' }),
      resizeSlotStateExt4: ({ stateImg }) => {
        assert.equal(stateImg, img)
        repairs += 1
        return { ok: true, changed: true }
      },
    },
  })
  assert.equal(repairs, 1)
  assert.ok(report.items[0].findings.some((f) => f.code === 'kvm_state_disk_resize_pending'))
})

test('failed or signalled filesystem checks never proceed to resize', (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'maintain-fsck-failure-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  const stateImg = path.join(dir, 'slot-state.ext4')
  fs.writeFileSync(stateImg, Buffer.alloc(1024))
  for (const code of [-1, null, 4]) {
    const result = resizeSlotStateExt4({
      stateImg,
      targetBytes: 2048,
      findTool: (s) => s,
      run: ([cmd]) => {
        assert.equal(cmd, 'e2fsck')
        return { ok: false, code, stderr: 'interrupted check' }
      },
    })
    assert.equal(result.ok, false)
    assert.equal(result.restartSafe, false)
    assert.equal(fs.statSync(stateImg).size, 1024)
  }
})

test('a helper that cannot start permits restart only if no earlier resize needs recovery', (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'maintain-helper-start-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  const stateImg = path.join(dir, 'slot-state.ext4')
  fs.writeFileSync(stateImg, Buffer.alloc(1024))
  const opts = {
    stateImg,
    targetBytes: 2048,
    kvmDir: dir,
    kvmImage: 'missing-image',
    findTool: () => null,
    toHost: (p) => p,
    run: () => ({ ok: false, code: 125, stderr: 'helper image unavailable' }),
  }
  assert.equal(resizeSlotStateExt4(opts).restartSafe, true)
  fs.writeFileSync(`${stateImg}.resize-pending`, 'earlier incomplete resize')
  assert.equal(resizeSlotStateExt4(opts).restartSafe, false)
  assert.equal(fs.statSync(stateImg).size, 1024)
})

test('maintainFleet skips container drift checks for host runtime VMs while keeping docker container_missing', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'maintain-host-runtime-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })

  fs.writeFileSync(
    path.join(root, 'vms', 'vm-host-01.json'),
    JSON.stringify({
      id: 'vm-host-01',
      status: 'running',
      kernel: 'codex-rust',
      runtime: { type: 'host' },
      proxy_cli_enabled: false,
    }),
  )
  fs.writeFileSync(
    path.join(root, 'vms', 'vm-docker-02.json'),
    JSON.stringify({
      id: 'vm-docker-02',
      status: 'running',
      kernel: 'ubuntu-24.04',
      dataplane: 'wrap',
      runtime: { type: 'docker' },
      proxy_cli_enabled: false,
    }),
  )

  const inspected = []
  const ops = {
    inspectContainerOutcome: (name) => {
      inspected.push(name)
      return { status: 'missing' }
    },
  }

  const dry = await maintainFleet(root, {
    dryRun: true,
    components: ['config', 'disk', 'runtime'],
    ops,
  })
  assert.equal(dry.ok, true)
  assert.deepEqual(inspected, ['kin-docker-02'])

  const dryById = new Map(dry.items.map((item) => [item.id, item]))
  assert.equal(dryById.get('vm-host-01').runtime, 'host')
  assert.equal(dryById.get('vm-host-01').outcome, 'healthy')
  assert.deepEqual(dryById.get('vm-host-01').findings, [])
  assert.deepEqual(dryById.get('vm-host-01').planned_actions, [])
  assert.ok(dryById.get('vm-docker-02').findings.some((f) => f.code === 'container_missing'))
  assert.ok(dryById.get('vm-docker-02').planned_actions.includes('sync_stopped_status'))

  const applied = await maintainFleet(root, {
    dryRun: false,
    components: ['config', 'disk', 'runtime'],
    ops,
  })
  assert.equal(applied.ok, true)

  const hostAfter = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-host-01.json'), 'utf8'))
  const dockerAfter = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-docker-02.json'), 'utf8'))
  assert.equal(hostAfter.status, 'running')
  assert.equal(dockerAfter.status, 'stopped')
})
