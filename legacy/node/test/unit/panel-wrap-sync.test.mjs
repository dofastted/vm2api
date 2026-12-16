import test, { after, before } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { materializeWrapCli } from '../../src/lib/vm/wrap-cli-runtime.mjs'
import { getVm, listVms, markKernelRestartPending } from '../../src/lib/vm/vm-registry.mjs'

const prevKernelBin = process.env.KIN_KERNEL_BIN

before(() => {
  delete process.env.KIN_KERNEL_BIN
})

after(() => {
  if (prevKernelBin == null) delete process.env.KIN_KERNEL_BIN
  else process.env.KIN_KERNEL_BIN = prevKernelBin
})

function seedWrapTemplate(project) {
  const template = path.join(project, 'share', 'wrap-cli')
  fs.mkdirSync(template, { recursive: true })
  fs.writeFileSync(path.join(template, 'cli-node'), 'cli-node')
  fs.writeFileSync(path.join(template, 'cc-node'), 'cc-node')
  fs.writeFileSync(path.join(template, 'kin-kernel'), 'kin-kernel')
}

function fakeElf64Amd64(payload = 'uploaded-kernel') {
  const extra = Buffer.from(String(payload))
  const buf = Buffer.alloc(64 + extra.length)
  buf[0] = 0x7f
  buf[1] = 0x45
  buf[2] = 0x4c
  buf[3] = 0x46
  buf[4] = 2
  buf[5] = 1
  buf.writeUInt16LE(3, 16)
  buf.writeUInt16LE(62, 18)
  extra.copy(buf, 64)
  return buf
}

test('wrap sync updates stopped slots without requiring a kernel restart', async () => {
  const project = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-wrap-sync-'))
  const response = {}
  try {
    seedWrapTemplate(project)
    const vmDir = path.join(project, 'vms')
    fs.mkdirSync(vmDir, { recursive: true })
    fs.writeFileSync(
      path.join(vmDir, 'legacy-slot.json'),
      JSON.stringify({ id: 'legacy-slot', name: 'legacy-slot', status: 'stopped' }),
    )
    const handlePanel = createPanelHandler({
      cfg: { paths: { project } },
      routingConfig: {},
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
      readBody: async () => ({ restart: true }),
    })

    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/wrap-cli/sync'))

    assert.equal(response.status, 200)
    assert.equal(response.body.data.ok, true)
    assert.deepEqual(response.body.data.items[0].kernel, { ok: true, skipped: true, reason: 'vm_stopped' })
    assert.equal(
      fs.readFileSync(path.join(project, 'vms', 'legacy-slot', 'cli-home', '.kin', 'kin-kernel.bin'), 'utf8'),
      'kin-kernel',
    )
  } finally {
    fs.rmSync(project, { recursive: true, force: true })
  }
})

test('kernel upload replaces host and sample kernel', async () => {
  const project = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-kernel-upload-'))
  const response = {}
  const elf = fakeElf64Amd64()
  try {
    seedWrapTemplate(project)
    const handlePanel = createPanelHandler({
      cfg: { paths: { project } },
      routingConfig: {},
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
      readBody: async () => ({}),
      readRawBody: async () => elf,
    })

    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/wrap-cli/kernel'))

    assert.equal(response.status, 200, JSON.stringify(response.body))
    assert.equal(response.body.data.ok, true)
    assert.ok(fs.readFileSync(path.join(project, 'share', 'wrap-cli', 'kin-kernel.bin')).equals(elf))
    assert.ok(fs.readFileSync(path.join(project, 'bin', 'kin-kernel')).equals(elf))
  } finally {
    fs.rmSync(project, { recursive: true, force: true })
  }
})

test('kernel upload rejects non-ELF payloads', async () => {
  const project = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-kernel-bad-'))
  const response = {}
  try {
    seedWrapTemplate(project)
    const handlePanel = createPanelHandler({
      cfg: { paths: { project } },
      routingConfig: {},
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
      readRawBody: async () => Buffer.alloc(64, 0x41),
    })

    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/wrap-cli/kernel'))

    assert.equal(response.status, 400)
    assert.equal(response.body.error.code, 'kernel_not_elf')
  } finally {
    fs.rmSync(project, { recursive: true, force: true })
  }
})

function releaseFetch(
  elf,
  {
    assetBytes = elf,
    cliBytes = fakeElf64Amd64('github-cli-node'),
    ccBytes = fakeElf64Amd64('github-cc-node'),
    cragBytes = fakeElf64Amd64('github-crag'),
    status = 200,
  } = {},
) {
  return async (url) => {
    const href = String(url)
    if (href.endsWith('/releases/latest')) {
      return new Response(
        JSON.stringify({
          tag_name: 'v1.2.3',
          assets: [
            {
              name: 'kin-kernel',
              size: assetBytes.length,
              url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/9',
            },
            {
              name: 'cli-node',
              size: cliBytes.length,
              url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/8',
            },
            {
              name: 'cc-node',
              size: ccBytes.length,
              url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/7',
            },
            {
              name: 'kin-kernel-crag',
              size: cragBytes.length,
              url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/6',
            },
          ],
        }),
        { status: 200, headers: { 'content-type': 'application/json' } },
      )
    }
    if (href.endsWith('/releases/assets/9')) {
      return new Response(assetBytes, {
        status,
        headers: { 'content-length': String(assetBytes.length) },
      })
    }
    if (href.endsWith('/releases/assets/8')) {
      return new Response(cliBytes, {
        status: 200,
        headers: { 'content-length': String(cliBytes.length) },
      })
    }
    if (href.endsWith('/releases/assets/7')) {
      return new Response(ccBytes, {
        status: 200,
        headers: { 'content-length': String(ccBytes.length) },
      })
    }
    if (href.endsWith('/releases/assets/6')) {
      return new Response(cragBytes, {
        status: 200,
        headers: { 'content-length': String(cragBytes.length) },
      })
    }
    throw new Error(`unexpected ${href}`)
  }
}

function panelFor(project, { readBody, readRawBody, fetchImpl, refreshClusterSlotPayloads, restartRustKernel } = {}) {
  const response = {}
  const handlePanel = createPanelHandler({
    cfg: { paths: { project } },
    routingConfig: {},
    fetchImpl,
    refreshClusterSlotPayloads,
    restartRustKernel,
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
    readBody: readBody || (async () => ({ restart: true })),
    readRawBody,
  })
  return { response, handlePanel }
}

for (const scenario of ['check', 'success', 'failure', 'throw', 'stopped']) {
  test(`unchanged wrap payload reconciles persisted restart pending (${scenario})`, async (t) => {
    const project = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-pending-sync-'))
    t.after(() => fs.rmSync(project, { recursive: true, force: true }))
    seedWrapTemplate(project)
    const vm = {
      id: 'pending-slot',
      status: scenario === 'stopped' ? 'stopped' : 'running',
      inference_engine: 'rust',
      proxy: { id: 'px-local', kind: 'local' },
    }
    fs.mkdirSync(path.join(project, 'vms'), { recursive: true })
    fs.writeFileSync(path.join(project, 'vms', `${vm.id}.json`), JSON.stringify(vm))
    assert.equal(materializeWrapCli(project, vm).ok, true)
    markKernelRestartPending(project, vm.id, 'legacy_telemetry_stop_failed')
    let restarts = 0
    const { response, handlePanel } = panelFor(project, {
      readBody: async () => ({ ids: [vm.id], restart: scenario !== 'check' }),
      restartRustKernel: async (exec) => {
        restarts++
        assert.equal(exec.vm.kernel_restart_pending, 'legacy_telemetry_stop_failed')
        if (scenario === 'throw') throw new Error('fixture restart failure')
        return scenario === 'failure' ? { ok: false, reason: 'fixture_restart_failed' } : { ok: true }
      },
    })
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/wrap-cli/sync'))
    const failed = scenario === 'failure' || scenario === 'throw'
    assert.equal(response.status, failed ? 400 : 200, JSON.stringify(response.body))
    assert.equal(response.body.data.items[0].kernel_changed, true)
    assert.equal(restarts, scenario === 'check' || scenario === 'stopped' ? 0 : 1)
    const pending = getVm(project, vm.id).kernel_restart_pending
    if (scenario === 'success') {
      assert.equal(pending, undefined)
      await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/wrap-cli/sync'))
      assert.equal(response.body.data.items[0].kernel_changed, false)
      assert.equal(restarts, 1)
    } else {
      assert.ok(pending, 'a check, failed restart or stopped slot must retain the pending state')
    }
  })
}

test('github kernel release replaces host kernel and syncs stopped slots', async () => {
  const project = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-kernel-release-'))
  const elf = fakeElf64Amd64('github-kernel')
  try {
    seedWrapTemplate(project)
    const vmDir = path.join(project, 'vms')
    fs.mkdirSync(vmDir, { recursive: true })
    fs.writeFileSync(
      path.join(vmDir, 'legacy-slot.json'),
      JSON.stringify({ id: 'legacy-slot', name: 'legacy-slot', status: 'stopped' }),
    )
    const { response, handlePanel } = panelFor(project, { fetchImpl: releaseFetch(elf) })
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/wrap-cli/kernel/release'))
    assert.equal(response.status, 200, JSON.stringify(response.body))
    assert.equal(response.body.data.release.tag, 'v1.2.3')
    assert.equal(response.body.data.sync.items[0].kernel.reason, 'vm_stopped')
    assert.ok(fs.readFileSync(path.join(project, 'bin', 'kin-kernel')).equals(elf))
    assert.ok(fs.readFileSync(path.join(project, 'share', 'wrap-cli', 'kin-kernel.bin')).equals(elf))
    assert.ok(
      fs.readFileSync(path.join(project, 'share', 'wrap-cli', 'cli-node')).equals(fakeElf64Amd64('github-cli-node')),
    )
    assert.ok(
      fs.readFileSync(path.join(project, 'share', 'wrap-cli', 'cc-node')).equals(fakeElf64Amd64('github-cc-node')),
    )
    assert.ok(fs.readFileSync(path.join(project, 'share', 'crag', 'kin-kernel')).equals(fakeElf64Amd64('github-crag')))
    assert.equal(response.body.data.release.cli_node, 'cli-node')
    assert.equal(response.body.data.release.cc_node, 'cc-node')
    assert.ok(
      fs.readFileSync(path.join(project, 'vms', 'legacy-slot', 'cli-home', '.kin', 'kin-kernel.bin')).equals(elf),
    )
    const meta = JSON.parse(fs.readFileSync(path.join(project, 'share', 'wrap-cli', 'SAMPLE.json'), 'utf8'))
    assert.equal(meta.source, 'github')
    assert.equal(meta.release_tag, 'v1.2.3')

    const uploaded = fakeElf64Amd64('manual-kernel')
    const upload = panelFor(project, { readRawBody: async () => uploaded })
    await upload.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/wrap-cli/kernel'))
    assert.equal(upload.response.status, 200, JSON.stringify(upload.response.body))
    const cleared = JSON.parse(fs.readFileSync(path.join(project, 'share', 'wrap-cli', 'SAMPLE.json'), 'utf8'))
    assert.equal(cleared.source, 'upload')
    assert.equal(cleared.release_tag, undefined)
  } finally {
    fs.rmSync(project, { recursive: true, force: true })
  }
})

test('github kernel release does not write a non-ELF payload', async () => {
  const project = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-kernel-release-bad-'))
  try {
    seedWrapTemplate(project)
    const { response, handlePanel } = panelFor(project, {
      fetchImpl: releaseFetch(Buffer.alloc(0), { assetBytes: Buffer.alloc(64, 0x41) }),
    })
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/wrap-cli/kernel/release'))
    assert.equal(response.status, 400)
    assert.equal(response.body.error.code, 'kernel_not_elf')
    assert.equal(fs.existsSync(path.join(project, 'bin', 'kin-kernel')), false)
  } finally {
    fs.rmSync(project, { recursive: true, force: true })
  }
})

test('wrap sync refreshes a cluster slot with the same kernel payload', async () => {
  const project = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-cluster-sync-'))
  const seen = []
  try {
    seedWrapTemplate(project)
    fs.mkdirSync(path.join(project, 'vms'), { recursive: true })
    fs.writeFileSync(
      path.join(project, 'vms', 'local-slot.json'),
      JSON.stringify({ id: 'local-slot', name: 'local', status: 'stopped' }),
    )
    fs.writeFileSync(
      path.join(project, 'vms', 'node-slot.json'),
      JSON.stringify({ id: 'node-slot', name: 'node', status: 'stopped', node_id: 'node-a', kernel: 'ubuntu-24.04' }),
    )
    const { response, handlePanel } = panelFor(project, {
      refreshClusterSlotPayloads: async (_root, vms) => {
        seen.push(vms.map((vm) => vm.id))
        return {
          ok: true,
          changed: true,
          total: vms.length,
          ok_count: vms.length,
          failed_count: 0,
          changed_count: vms.length,
          items: vms.map((vm) => ({
            id: vm.id,
            node_id: vm.node_id,
            ok: true,
            kernel_changed: true,
            image: 'vm2api/kin-slot-ubuntu-24.04:abc',
            kernel: { ok: true, skipped: true, reason: 'vm_stopped' },
          })),
        }
      },
    })
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/wrap-cli/sync'))
    assert.equal(response.status, 200, JSON.stringify(response.body))
    assert.deepEqual(seen, [['node-slot']])
    assert.equal(response.body.data.total, 2)
    assert.equal(response.body.data.cluster.total, 1)
    assert.equal(
      response.body.data.items.find((item) => item.id === 'node-slot').image,
      'vm2api/kin-slot-ubuntu-24.04:abc',
    )
    assert.equal(
      fs.readFileSync(path.join(project, 'vms', 'local-slot', 'cli-home', '.kin', 'kin-kernel.bin'), 'utf8'),
      'kin-kernel',
    )
  } finally {
    fs.rmSync(project, { recursive: true, force: true })
  }
})

test('kernel update keeps slot data unless traits mode is explicit', async () => {
  const project = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-update-mode-'))
  const cred = path.join(project, 'vms', 'local-slot', 'cli-home', '.claude', 'credentials.json')
  try {
    seedWrapTemplate(project)
    fs.mkdirSync(path.dirname(cred), { recursive: true })
    fs.writeFileSync(cred, '{"keep":true}')
    fs.writeFileSync(
      path.join(project, 'vms', 'local-slot.json'),
      JSON.stringify({
        id: 'local-slot',
        name: 'local',
        status: 'stopped',
        claude: { email: 'keep@kin.test', has_access: true },
        fingerprint: { hostname: 'kept-host', device_id: 'a'.repeat(64), guest_machine_id: 'b'.repeat(32) },
      }),
    )
    const kept = panelFor(project, { readBody: async () => ({ restart: true, mode: 'keep' }) })
    await kept.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/wrap-cli/sync'))
    assert.equal(kept.response.status, 200, JSON.stringify(kept.response.body))
    assert.equal(kept.response.body.data.mode, 'keep')
    assert.equal(fs.readFileSync(cred, 'utf8'), '{"keep":true}')
    const record = JSON.parse(fs.readFileSync(path.join(project, 'vms', 'local-slot.json'), 'utf8'))
    assert.equal(record.claude.email, 'keep@kin.test')
    assert.equal(record.fingerprint.hostname, 'kept-host')
  } finally {
    fs.rmSync(project, { recursive: true, force: true })
  }
})

test('wrap sync bounds concurrent local restarts and retains order and failed restart intent', async (t) => {
  const project = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-parallel-sync-'))
  const previous = process.env.KIN_KERNEL_INSTALL_CONCURRENCY
  process.env.KIN_KERNEL_INSTALL_CONCURRENCY = '2'
  t.after(() => {
    if (previous === undefined) delete process.env.KIN_KERNEL_INSTALL_CONCURRENCY
    else process.env.KIN_KERNEL_INSTALL_CONCURRENCY = previous
    fs.rmSync(project, { recursive: true, force: true })
  })
  seedWrapTemplate(project)
  fs.mkdirSync(path.join(project, 'vms'), { recursive: true })
  for (const id of ['slot-z', 'slot-b', 'slot-a', 'slot-c']) {
    fs.writeFileSync(
      path.join(project, 'vms', `${id}.json`),
      JSON.stringify({ id, status: 'running', dataplane: 'wrap', inference_engine: 'rust' }),
    )
  }
  const expected = listVms(project).map(({ id }) => id)
  const failure = expected[0]
  let active = 0
  let peak = 0
  const finished = []
  const { response, handlePanel } = panelFor(project, {
    async restartRustKernel({ vmId }) {
      peak = Math.max(peak, ++active)
      await new Promise((resolve) => setTimeout(resolve, vmId === failure ? 60 : 20))
      active--
      finished.push(vmId)
      if (vmId === failure) return { ok: false, reason: 'ready_timeout' }
      return { ok: true }
    },
  })
  await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/wrap-cli/sync'))
  const report = response.body.data
  assert.equal(peak, 2)
  assert.notDeepEqual(finished, expected)
  assert.deepEqual(
    report.items.map(({ id }) => id),
    expected,
  )
  assert.equal(report.items[0].code, 'kernel_restart_failed')
  assert.equal(report.failed_count, 1)
  assert.equal(getVm(project, failure).kernel_restart_pending, 'ready_timeout')
})

test('concurrent wrap syncs run one after another', async () => {
  const project = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-sync-serial-'))
  const events = []
  try {
    seedWrapTemplate(project)
    fs.mkdirSync(path.join(project, 'vms'), { recursive: true })
    fs.writeFileSync(
      path.join(project, 'vms', 'node-slot.json'),
      JSON.stringify({ id: 'node-slot', name: 'node', status: 'running', node_id: 'node-a', kernel: 'ubuntu-24.04' }),
    )
    let calls = 0
    const refreshClusterSlotPayloads = async (_root, vms) => {
      const n = ++calls
      events.push(`start ${n}`)
      await new Promise((resolve) => setTimeout(resolve, 30))
      events.push(`end ${n}`)
      return {
        ok: true,
        total: vms.length,
        ok_count: vms.length,
        failed_count: 0,
        items: vms.map((vm) => ({ id: vm.id, ok: true, kernel_changed: false })),
      }
    }
    // The entrypoint auto-sync and the upgrade helper are separate requests to one server.
    const first = panelFor(project, { refreshClusterSlotPayloads })
    const second = panelFor(project, { refreshClusterSlotPayloads })
    await Promise.all([
      first.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/wrap-cli/sync')),
      second.handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/wrap-cli/sync')),
    ])
    assert.deepEqual(events, ['start 1', 'end 1', 'start 2', 'end 2'])
    assert.equal(first.response.status, 200)
    assert.equal(second.response.status, 200)
  } finally {
    fs.rmSync(project, { recursive: true, force: true })
  }
})

test('github kernel release without retired cc-node and kin-kernel-crag skips both cleanly', async () => {
  const project = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-kernel-release-v15-'))
  const elf = fakeElf64Amd64('v15-kernel')
  const cli = fakeElf64Amd64('v15-cli')
  try {
    seedWrapTemplate(project)
    fs.mkdirSync(path.join(project, 'vms'), { recursive: true })
    const fetchImpl = async (url) => {
      const href = String(url)
      if (href.endsWith('/releases/tags/v1.5.1')) {
        return new Response(
          JSON.stringify({
            tag_name: 'v1.5.1',
            assets: [
              {
                name: 'kin-kernel',
                size: elf.length,
                url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/9',
              },
              {
                name: 'cli-node',
                size: cli.length,
                url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/8',
              },
            ],
          }),
          { status: 200, headers: { 'content-type': 'application/json' } },
        )
      }
      if (href.endsWith('/releases/assets/9')) return new Response(elf, { status: 200 })
      if (href.endsWith('/releases/assets/8')) return new Response(cli, { status: 200 })
      throw new Error(`unexpected ${href}`)
    }
    const { response, handlePanel } = panelFor(project, {
      readBody: async () => ({ tag: 'v1.5.1' }),
      fetchImpl,
    })
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/wrap-cli/kernel/release'))
    assert.equal(response.status, 200, JSON.stringify(response.body))
    assert.equal(response.body.data.release.cc_node, null)
    assert.equal(response.body.data.release.cc_node_size, 0)
    assert.equal(response.body.data.release.crag, null)
    assert.equal(response.body.data.release.crag_size, 0)
    assert.equal(response.body.data.release.crag_skipped, true)
    assert.equal(fs.readFileSync(path.join(project, 'share', 'wrap-cli', 'cc-node'), 'utf8'), 'cc-node')
    assert.equal(fs.existsSync(path.join(project, 'share', 'crag', 'kin-kernel')), false)
  } finally {
    fs.rmSync(project, { recursive: true, force: true })
  }
})
