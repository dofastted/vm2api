import test from 'node:test'
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { reconcileFleet } from '../../src/lib/vm/fleet-reconcile.mjs'

function runFleet(env, extraArgs = []) {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, ['scripts/fleet-services.mjs', ...extraArgs], {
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
})
