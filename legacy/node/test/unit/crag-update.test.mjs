import test from 'node:test'
import assert from 'node:assert/strict'
import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  updateCrag,
  cragUpdateInventory,
  localPanelApi,
  parseUpdateCragArgs,
  runningCragHashes,
} from '../../../scripts/update-crag.mjs'
import { spawn } from 'node:child_process'
import { once } from 'node:events'
import { fixtureAuthority, seedEncryptedPackage } from '../../../../test/fixtures/crag-license.mjs'
import { syncSharedStoreCrag, verifyCragV2Tree } from '../../src/lib/vm/wrap-cli-runtime.mjs'

function setPackageVersion(dir, version) {
  const file = path.join(dir, 'manifest.json')
  const manifest = JSON.parse(fs.readFileSync(file))
  fs.writeFileSync(file, JSON.stringify({ ...manifest, software_version: version }))
}

function fixture(t, { installedVersion, targetVersion } = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'crag-update-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'config'), { recursive: true })
  fs.writeFileSync(path.join(root, 'config/routing.json'), JSON.stringify({ inference: { dataplane: 'wrap' } }))
  fs.mkdirSync(path.join(root, 'vms'))
  const vms = [
    { id: 'vm-live', dataplane: 'crag', crag_kernel_version: 'v2', status: 'running', schedulable: true },
    { id: 'vm-stop', dataplane: 'crag', crag_kernel_version: 'v2', status: 'stopped', schedulable: false },
    { id: 'vm-cache', dataplane: 'wrap', status: 'running' },
    { id: 'vm-paused', dataplane: 'wrap', status: 'paused', schedulable: false },
    { id: 'vm-node', dataplane: 'wrap', status: 'paused', node_id: 'node-one', schedulable: false },
    { id: 'vm-codex', platform: 'openai', status: 'running' },
  ]
  const pkg = seedEncryptedPackage(root, { revision: 'old' })
  if (installedVersion) setPackageVersion(pkg, installedVersion)
  for (const vm of vms) {
    fs.writeFileSync(path.join(root, 'vms', `${vm.id}.json`), JSON.stringify(vm))
    const dir = path.join(root, 'vms', vm.id, 'cli-home/.kin')
    fs.mkdirSync(dir, { recursive: true })
    fs.writeFileSync(path.join(dir, 'kin-kernel'), `wrapper:${vm.id}`)
    if (['vm-live', 'vm-stop', 'vm-cache'].includes(vm.id))
      fs.cpSync(pkg, path.join(dir, 'crag-v2'), { recursive: true })
  }
  seedEncryptedPackage(root, { revision: 'new' })
  if (targetVersion) setPackageVersion(pkg, targetVersion)
  const calls = []
  // Mirrors a `requireInternalToken` probe: CRAG identity is only trusted from
  // an authenticated internal response.
  const health = async () => ({
    status: 200,
    ok: true,
    internalTokenAuthenticated: true,
    healthy: true,
    license_valid: true,
    runtime_variant: 'crag-v2',
    active_requests: 0,
    continuations: 0,
    queued: 0,
  })
  const payload_tag = 'payload-2026.11.20-crag-3.1.8'
  let items
  const api = async (endpoint, body) => {
    calls.push({ endpoint, body })
    if (endpoint === '/api/panel/kernels/crag-update') {
      assert.equal(body.background, true)
      items = body.targets.map(({ id, kernel, payload_tag: pin }) => {
        assert.equal(kernel, 'crag')
        assert.equal(pin, payload_tag)
        const vm = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${id}.json`), 'utf8'))
        assert.equal(vm.dataplane, 'crag')
        if (!vm.node_id) {
          const dest = path.join(root, 'vms', id, 'cli-home/.kin/crag-v2')
          fs.rmSync(dest, { recursive: true, force: true })
          fs.cpSync(pkg, dest, { recursive: true })
        }
        return { id, ok: true, status: vm.status, payload_tag }
      })
      return { job_id: 'install-job' }
    }
    assert.equal(endpoint, '/api/panel/kernels/install?job_id=install-job')
    assert.equal(body, undefined)
    return { state: 'completed', report: { ok: true, items } }
  }
  const pull = async () => ({ ok: true, release: { tag: payload_tag, payload_tag } })
  const coreHashes = async () => [JSON.parse(fs.readFileSync(path.join(pkg, 'manifest.json'))).payload.plaintext_sha256]
  return { root, vms, pkg, calls, health, api, pull, coreHashes }
}

test('CRAG update refreshes every existing copy and keeps wrappers, selections and stopped/paused intent', async (t) => {
  const f = fixture(t)
  const before = f.vms.map((vm) => fs.readFileSync(path.join(f.root, 'vms', `${vm.id}.json`)))
  const result = await updateCrag(f.root, f)
  assert.equal(result.ok, true)
  assert.deepEqual(
    result.items.map((row) => row.action),
    ['cache', 'skip', 'sync', 'skip', 'skip', 'sync'],
  )
  for (const [i, vm] of f.vms.entries()) {
    assert.deepEqual(fs.readFileSync(path.join(f.root, 'vms', `${vm.id}.json`)), before[i])
    assert.equal(
      fs.readFileSync(path.join(f.root, 'vms', vm.id, 'cli-home/.kin/kin-kernel'), 'utf8'),
      `wrapper:${vm.id}`,
    )
  }
  const cache = path.join(f.root, 'vms/vm-cache/cli-home/.kin/crag-v2')
  assert.equal(verifyCragV2Tree(cache).ok, true)
  assert.deepEqual(
    fs.readFileSync(path.join(cache, 'manifest.json')),
    fs.readFileSync(path.join(f.pkg, 'manifest.json')),
  )
  assert.deepEqual(
    f.calls[0].body.targets.map(({ id }) => id),
    ['vm-live', 'vm-stop'],
  )
  assert.equal(f.calls.length, 2)
  assert.equal(fs.existsSync(path.join(f.root, 'share/crag/kernels/v2/.update-lock')), false)
})

test('CRAG download failure never holds scheduling or changes installed bytes', async (t) => {
  const f = fixture(t)
  await assert.rejects(
    updateCrag(f.root, { ...f, pull: async () => ({ ok: false, code: 'crag_v2_authority_mismatch' }) }),
    /authority_mismatch/,
  )
  assert.deepEqual(f.calls, [])
})

test('CRAG update is idempotent and does not pause or restart already current slots', async (t) => {
  const f = fixture(t)
  await updateCrag(f.root, f)
  f.calls.length = 0
  assert.equal((await updateCrag(f.root, f)).ok, true)
  assert.deepEqual(f.calls, [])
})

for (const latest of [false, true]) {
  test(`automatic CRAG update preserves newer slots and dormant copies (latest=${latest})`, async (t) => {
    const f = fixture(t, { installedVersion: '5.0.1', targetVersion: '5.0.0' })
    const ids = ['vm-live', 'vm-stop', 'vm-cache']
    const manifests = ids.map((id) => path.join(f.root, 'vms', id, 'cli-home/.kin/crag-v2/manifest.json'))
    const before = manifests.map((file) => fs.readFileSync(file))
    const records = ids.map((id) => fs.readFileSync(path.join(f.root, 'vms', `${id}.json`)))
    const result = await updateCrag(f.root, {
      ...f,
      latest,
      coreWait: { timeoutMs: 0 },
      api: () => assert.fail('newer slots must never reach managed install'),
      coreHashes: () => assert.fail('preserved newer slots must not be probed or restarted'),
    })
    assert.equal(result.ok, true)
    assert.deepEqual(f.calls, [], 'newer slots must never reach managed install')
    for (const [i, id] of ids.entries()) {
      assert.deepEqual(fs.readFileSync(manifests[i]), before[i])
      assert.deepEqual(fs.readFileSync(path.join(f.root, 'vms', `${id}.json`)), records[i])
      assert.equal(result.items.find((item) => item.id === id).reason, 'newer_version')
    }
  })
}

for (const [installedVersion, targetVersion, tag] of [
  ['5.0.1', '5.0.0', 'v5.0.0'],
  ['5.0.9', '5.0.10', ''],
]) {
  test(`CRAG update ${installedVersion} -> ${targetVersion} with tag=${tag || 'automatic'}`, async (t) => {
    const f = fixture(t, { installedVersion, targetVersion })
    assert.equal((await updateCrag(f.root, { ...f, tag })).ok, true)
    assert.deepEqual(
      f.calls[0].body.targets.map(({ id }) => id),
      ['vm-live', 'vm-stop'],
    )
    for (const id of ['vm-live', 'vm-stop', 'vm-cache']) {
      const manifest = JSON.parse(fs.readFileSync(path.join(f.root, 'vms', id, 'cli-home/.kin/crag-v2/manifest.json')))
      assert.equal(manifest.software_version, targetVersion)
    }
  })
}

test('automatic CRAG downgrade protection uses cluster installation versions without local probes', async (t) => {
  const f = fixture(t, { targetVersion: '5.0.0' })
  for (const vm of f.vms.slice(0, 2)) {
    fs.writeFileSync(
      path.join(f.root, 'vms', `${vm.id}.json`),
      JSON.stringify({
        ...vm,
        node_id: 'node-one',
        kernel_installation: { kernel: 'crag', version: '5.0.10' },
      }),
    )
    fs.rmSync(path.join(f.root, 'vms', vm.id, 'cli-home/.kin/crag-v2'), { recursive: true })
  }
  const result = await updateCrag(f.root, f)
  assert.deepEqual(f.calls, [])
  assert.equal(result.items.find(({ id }) => id === 'vm-live').reason, 'newer_version')
  assert.equal(result.items.find(({ id }) => id === 'vm-stop').reason, 'newer_version')
})

test('local KVM CRAG update replaces active and stopped packages through the managed install', async (t) => {
  const f = fixture(t)
  for (const id of ['vm-live', 'vm-stop']) {
    const file = path.join(f.root, 'vms', `${id}.json`)
    const record = JSON.parse(fs.readFileSync(file))
    fs.writeFileSync(file, JSON.stringify({ ...record, runtime: { type: 'kvm' } }))
  }
  const result = await updateCrag(f.root, f)
  assert.equal(result.ok, true)
  assert.equal(result.items.find((item) => item.id === 'vm-stop').status, 'stopped')
  assert.deepEqual(
    f.calls[0].body.targets.map(({ id }) => id),
    ['vm-live', 'vm-stop'],
  )
})

for (const type of ['docker', 'kvm']) {
  test(`running CRAG hashes use the ${type} execution boundary with a bounded probe`, async () => {
    const calls = []
    const hashes = await runningCragHashes(
      { id: 'vm-probe', runtime: { type, container: 'custom-runner' } },
      {
        execute: async (binary, argv, options) => {
          calls.push({ binary, argv, options })
          return { stdout: `${'a'.repeat(64)}  /proc/42/exe\n` }
        },
      },
    )
    assert.deepEqual(hashes, ['a'.repeat(64)])
    assert.equal(calls[0].binary, 'docker')
    if (type === 'kvm')
      assert.deepEqual(calls[0].argv.slice(0, 7), [
        'exec',
        'custom-runner',
        '/usr/local/bin/kin-guest-exec',
        '-u',
        '0',
        '--',
        'sh',
      ])
    else assert.deepEqual(calls[0].argv.slice(0, 4), ['exec', 'custom-runner', 'sh', '-c'])
    assert.equal(calls[0].options.timeout, 10_000)
  })
}

test('cluster slots use the panel install result and never probe a local container or package', async (t) => {
  const f = fixture(t)
  for (const vm of [f.vms[0], f.vms[1]]) {
    fs.writeFileSync(path.join(f.root, 'vms', `${vm.id}.json`), JSON.stringify({ ...vm, node_id: 'node-one' }))
    fs.rmSync(path.join(f.root, 'vms', vm.id, 'cli-home/.kin/crag-v2'), { recursive: true })
  }
  const report = await updateCrag(f.root, {
    ...f,
    coreHashes: () => assert.fail('集群槽不能探测本机 Docker'),
    health: () => assert.fail('集群槽不能探测本机套接字'),
  })
  assert.deepEqual(
    f.calls[0].body.targets.map(({ id }) => id),
    ['vm-live', 'vm-stop'],
  )
  for (const item of report.items.filter(({ action }) => action === 'sync')) {
    assert.equal(item.node_id, 'node-one')
    assert.equal(item.verified_by, 'panel_install')
    assert.equal(item.running_core_sha256, undefined)
  }
  assert.equal(report.items.find(({ id }) => id === 'vm-stop').status, 'stopped')
})

for (const [state, code, itemCode] of [
  ['completed', 'crag_install_failed', 'node_not_ready'],
  ['completed', 'crag_install_failed', 'crag_payload_changed'],
  ['unknown', 'crag_install_unconfirmed'],
]) {
  test(`installer result ${itemCode || state} is not treated as a successful update`, async (t) => {
    const f = fixture(t)
    const cache = path.join(f.root, 'vms/vm-cache/cli-home/.kin/crag-v2/manifest.json')
    const before = fs.readFileSync(cache)
    const api = async (endpoint, body) => {
      if (body) return f.api(endpoint, body)
      const result = await f.api(endpoint)
      if (state === 'unknown') return { state }
      if (itemCode === 'node_not_ready') Object.assign(result.report.items[0], { ok: false, code: itemCode })
      else result.report.items[0].payload_tag = 'another-release'
      return result
    }
    await assert.rejects(updateCrag(f.root, { ...f, api }), new RegExp(itemCode || code))
    assert.equal(f.calls.length, 2)
    assert.deepEqual(fs.readFileSync(cache), before)
  })
}

test('another updater cannot remove an in-flight update lock', async (t) => {
  const f = fixture(t)
  const lock = path.join(f.root, 'share/crag/kernels/v2/.update-lock')
  fs.mkdirSync(lock, { recursive: true })
  await assert.rejects(updateCrag(f.root, f), /EEXIST/)
  assert.equal(fs.existsSync(lock), true)
  assert.equal(cragUpdateInventory(f.root, { inference: { dataplane: 'wrap' } }).length, 6)
})

test('matching installed files cannot hide a stale running memfd core', async (t) => {
  const f = fixture(t)
  await updateCrag(f.root, f)
  f.calls.length = 0
  let replaced = false
  const api = async (endpoint, body) => {
    const result = await f.api(endpoint, body)
    if (!body) replaced = true
    return result
  }
  const coreHashes = async () => (replaced ? f.coreHashes() : ['0'.repeat(64)])
  assert.equal((await updateCrag(f.root, { ...f, api, coreHashes })).ok, true)
  assert.deepEqual(
    f.calls[0].body.targets.map(({ id }) => id),
    ['vm-live'],
  )
})

test('a slot that has not spawned a core yet is reported pending, not failed', async (t) => {
  // v2 cores spawn lazily, so a slot that has just restarted can run none.
  // Treating that as a stale core failed a whole update whose unchanged re-run
  // then passed, leaving the operator nothing to act on.
  const f = fixture(t)
  const result = await updateCrag(f.root, {
    ...f,
    coreHashes: async () => [],
    coreWait: { timeoutMs: 0 },
  })
  assert.equal(result.ok, true)
  const live = result.items.find((item) => item.id === 'vm-live')
  assert.equal(live.ok, true)
  assert.equal(live.core_pending, true)
  assert.equal(live.running_core_sha256, undefined)
})

test('a core left over from another tree still fails the update', async (t) => {
  const f = fixture(t)
  await assert.rejects(
    updateCrag(f.root, {
      ...f,
      coreHashes: async () => ['0'.repeat(64)],
      coreWait: { timeoutMs: 0 },
    }),
    /crag_running_core_mismatch:vm-live/,
  )
})

test('native systemd update reads only existing service key/port when .env is absent', {
  skip: process.platform !== 'linux',
}, async (t) => {
  const f = fixture(t)
  const service = spawn(process.execPath, ['-e', "console.log('ready');setTimeout(()=>{},30000)"], {
    env: { ...process.env, VM2API_API_KEY: '', KIN_API_KEY: 'loopback-fixture-key', PORT: '16888' },
    stdio: ['ignore', 'pipe', 'pipe'],
  })
  t.after(() => service.kill())
  await once(service.stdout, 'data')
  const bin = path.join(f.root, 'bin')
  fs.mkdirSync(bin)
  fs.writeFileSync(path.join(bin, 'systemctl'), `#!/bin/sh\nprintf '%s\\n' '${service.pid}'\n`, { mode: 0o755 })
  const keys = ['PATH', 'PORT', 'VM2API_API_KEY', 'KIN_API_KEY']
  const previous = Object.fromEntries(keys.map((key) => [key, process.env[key]]))
  const fetchBefore = globalThis.fetch
  t.after(() => {
    globalThis.fetch = fetchBefore
    for (const key of keys) {
      if (previous[key] === undefined) delete process.env[key]
      else process.env[key] = previous[key]
    }
  })
  process.env.PATH = `${bin}:${process.env.PATH}`
  for (const key of keys.slice(1)) delete process.env[key]
  globalThis.fetch = async (url, options) => {
    assert.equal(String(url), 'http://127.0.0.1:16888/fixture')
    assert.equal(options.method, 'GET')
    assert.equal(options.body, undefined)
    assert.equal(options.headers.Authorization, 'Bearer loopback-fixture-key')
    return new Response(JSON.stringify({ ok: true, data: { verified: true } }))
  }
  assert.deepEqual(await localPanelApi(f.root)('/fixture'), { verified: true })
  assert.equal(fs.existsSync(path.join(f.root, '.env')), false)
})

test('mixed-arch dormant non-CRAG cache is skipped instead of failing with crag_v2_arch_mismatch', async (t) => {
  const f = fixture(t)
  const otherArch = process.arch === 'arm64' ? 'amd64' : 'arm64'
  const activeArch = process.arch === 'arm64' ? 'arm64' : 'amd64'
  for (const id of ['vm-live', 'vm-stop']) {
    const file = path.join(f.root, 'vms', `${id}.json`)
    const record = JSON.parse(fs.readFileSync(file, 'utf8'))
    fs.writeFileSync(file, JSON.stringify({ ...record, runtime: { arch: activeArch } }))
  }
  const dormantPkg = seedEncryptedPackage(f.root, { revision: 'dormant-other-arch', arch: otherArch })
  const dormantVm = { id: 'vm-other-cache', dataplane: 'wrap', status: 'stopped', runtime: { arch: otherArch } }
  fs.writeFileSync(path.join(f.root, 'vms/vm-other-cache.json'), JSON.stringify(dormantVm))
  const dormantDir = path.join(f.root, 'vms/vm-other-cache/cli-home/.kin')
  fs.mkdirSync(dormantDir, { recursive: true })
  fs.cpSync(dormantPkg, path.join(dormantDir, 'crag-v2'), { recursive: true })
  const dormantManifestBefore = fs.readFileSync(path.join(dormantDir, 'crag-v2/manifest.json'))
  // Remove the other-arch host cache so only activeArch exists in share/crag/kernels/v2.
  fs.rmSync(dormantPkg, { recursive: true, force: true })

  const result = await updateCrag(f.root, f)
  assert.equal(result.ok, true)
  const otherItem = result.items.find((row) => row.id === 'vm-other-cache')
  assert.equal(otherItem.action, 'skip')
  assert.deepEqual(fs.readFileSync(path.join(dormantDir, 'crag-v2/manifest.json')), dormantManifestBefore)
})

test('mixed-arch active local CRAG slots pull and verify each slot against its own architecture package', async (t) => {
  const f = fixture(t)
  const amdPkg = seedEncryptedPackage(f.root, { revision: 'amd-new', arch: 'amd64' })
  const armPkg = seedEncryptedPackage(f.root, { revision: 'arm-new', arch: 'arm64' })
  for (const [id, arch] of [
    ['vm-live', 'amd64'],
    ['vm-stop', 'arm64'],
    ['vm-cache', 'arm64'],
  ]) {
    const file = path.join(f.root, 'vms', `${id}.json`)
    const record = JSON.parse(fs.readFileSync(file, 'utf8'))
    fs.writeFileSync(file, JSON.stringify({ ...record, runtime: { arch } }))
  }
  const pulledArchs = []
  const pull = async (_root, _opts, runtimeOpts = {}) => {
    pulledArchs.push(runtimeOpts.arch || 'primary')
    return { ok: true, release: { tag: 'payload-2026.11.20-crag-3.1.8', payload_tag: 'payload-2026.11.20-crag-3.1.8' } }
  }
  let items
  const api = async (endpoint, body) => {
    if (endpoint === '/api/panel/kernels/crag-update') {
      items = body.targets.map(({ id, payload_tag }) => {
        const vm = JSON.parse(fs.readFileSync(path.join(f.root, 'vms', `${id}.json`), 'utf8'))
        const dest = path.join(f.root, 'vms', id, 'cli-home/.kin/crag-v2')
        fs.rmSync(dest, { recursive: true, force: true })
        fs.cpSync(vm.runtime.arch === 'arm64' ? armPkg : amdPkg, dest, { recursive: true })
        return { id, ok: true, status: vm.status, payload_tag }
      })
      return { job_id: 'install-job' }
    }
    return { state: 'completed', report: { ok: true, items } }
  }
  const coreHashes = async (vm) => {
    const pkgDir = vm.runtime?.arch === 'arm64' ? armPkg : amdPkg
    return [JSON.parse(fs.readFileSync(path.join(pkgDir, 'manifest.json'), 'utf8')).payload.plaintext_sha256]
  }
  const result = await updateCrag(f.root, { ...f, pull, api, coreHashes })
  assert.equal(result.ok, true)
  assert.deepEqual(pulledArchs, ['primary', 'arm64'])
  assert.equal(verifyCragV2Tree(path.join(f.root, 'vms/vm-cache/cli-home/.kin/crag-v2'), { arch: 'arm64' }).ok, true)
})

test('updateCrag defaults to pinned deploy/payload.json (latest=false) unless latest=true or --latest CLI flag is given', async (t) => {
  const f = fixture(t)
  const seenPulls = []
  const pull = async (_root, opts) => {
    seenPulls.push(opts)
    return { ok: true, release: { tag: 'payload-2026.11.20-crag-3.1.8', payload_tag: 'payload-2026.11.20-crag-3.1.8' } }
  }
  await updateCrag(f.root, { ...f, pull })
  await updateCrag(f.root, { ...f, pull, latest: true })
  assert.deepEqual(seenPulls, [
    { kernel: 'crag', tag: '', latest: false },
    { kernel: 'crag', tag: '', latest: true },
  ])

  assert.deepEqual(parseUpdateCragArgs(['/opt/vm2api']), {
    root: path.resolve('/opt/vm2api'),
    tag: '',
    latest: false,
  })
  assert.deepEqual(parseUpdateCragArgs(['/opt/vm2api', '--latest']), {
    root: path.resolve('/opt/vm2api'),
    tag: '',
    latest: true,
  })
  assert.deepEqual(parseUpdateCragArgs(['/opt/vm2api', 'v5.0.0', '--latest']), {
    root: path.resolve('/opt/vm2api'),
    tag: 'v5.0.0',
    latest: true,
  })
})

const unixTest = process.platform === 'win32' ? test.skip : test

unixTest(
  'updateCrag detects shared store CRAG/Claude drift on crag-debian13 slots and fails closed if panel leaves store stale',
  async (t) => {
    const f = fixture(t, { installedVersion: '5.0.3', targetVersion: '5.0.3' })
    const vmFile = path.join(f.root, 'vms', 'vm-live.json')
    const vmRec = JSON.parse(fs.readFileSync(vmFile, 'utf8'))
    fs.writeFileSync(vmFile, JSON.stringify({ ...vmRec, kernel: 'crag-debian13', runtime: { type: 'kvm' } }))

    // Align vm-live's slot .kin/crag-v2 with the latest target package so only shared store drift remains.
    const latestPkg = path.join(f.root, 'share/crag/kernels/v2/amd64')
    const liveInstalled = path.join(f.root, 'vms/vm-live/cli-home/.kin/crag-v2')
    fs.rmSync(liveInstalled, { recursive: true, force: true })
    fs.cpSync(latestPkg, liveInstalled, { recursive: true })
    const latestCore = JSON.parse(fs.readFileSync(path.join(latestPkg, 'manifest.json'), 'utf8')).payload
      .plaintext_sha256

    // Case 1: panel reports success without syncing store/ -> fail closed with crag_shared_store_mismatch.
    const submitted = []
    let items
    const staleApi = async (endpoint, body) => {
      if (endpoint === '/api/panel/kernels/crag-update') {
        submitted.push(body.targets.map((entry) => entry.id))
        items = body.targets.map(({ id, payload_tag }) => {
          const vm = JSON.parse(fs.readFileSync(path.join(f.root, 'vms', `${id}.json`), 'utf8'))
          const dest = path.join(f.root, 'vms', id, 'cli-home/.kin/crag-v2')
          fs.rmSync(dest, { recursive: true, force: true })
          fs.cpSync(latestPkg, dest, { recursive: true })
          return { id, ok: true, status: vm.status, payload_tag }
        })
        return { job_id: 'stale-store-job' }
      }
      return { state: 'completed', report: { ok: true, items } }
    }
    await assert.rejects(
      updateCrag(f.root, { ...f, api: staleApi, coreHashes: async () => [latestCore] }),
      /crag_shared_store_mismatch:vm-live/,
    )
    assert.ok(submitted[0].includes('vm-live'))

    // Case 2: panel syncs shared store (both crag/current and claude/current) -> succeeds and subsequent run is a no-op.
    const syncedApi = async (endpoint, body) => {
      if (endpoint === '/api/panel/kernels/crag-update') {
        submitted.push(body.targets.map((entry) => entry.id))
        const synced = syncSharedStoreCrag(f.root, { arch: 'amd64', createIfMissing: true })
        assert.equal(synced.ok, true, synced.error)
        items = body.targets.map(({ id, payload_tag }) => {
          const vm = JSON.parse(fs.readFileSync(path.join(f.root, 'vms', `${id}.json`), 'utf8'))
          const dest = path.join(f.root, 'vms', id, 'cli-home/.kin/crag-v2')
          fs.rmSync(dest, { recursive: true, force: true })
          fs.cpSync(latestPkg, dest, { recursive: true })
          return { id, ok: true, status: vm.status, payload_tag }
        })
        return { job_id: 'synced-store-job' }
      }
      return { state: 'completed', report: { ok: true, items } }
    }
    const okRes = await updateCrag(f.root, { ...f, api: syncedApi, coreHashes: async () => [latestCore] })
    assert.equal(okRes.ok, true)
    assert.equal(fs.readlinkSync(path.join(f.root, 'store/crag/current')), 'versions/5.0.3')
    assert.equal(fs.readlinkSync(path.join(f.root, 'store/claude/current')), 'versions/2.1.321/claude')

    // Re-running once store/crag/current and store/claude/current match submits zero targets.
    let secondCalled = false
    const noopApi = async () => {
      secondCalled = true
      return { job_id: 'unexpected' }
    }
    const noopRes = await updateCrag(f.root, { ...f, api: noopApi, coreHashes: async () => [latestCore] })
    assert.equal(noopRes.ok, true)
    assert.equal(secondCalled, false)
  },
)

unixTest(
  'updateCrag short-circuits network pull on local pinned cache hit, refreshes existing store/ without custom-os CRAG slots, and keeps going when one slot is busy',
  async (t) => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'crag-update-cache-busy-'))
    t.after(() => {
      const makeWritable = (dir) => {
        if (!fs.existsSync(dir)) return
        try {
          fs.chmodSync(dir, 0o755)
        } catch {}
        for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
          if (entry.isSymbolicLink()) continue
          const p = path.join(dir, entry.name)
          if (entry.isDirectory()) makeWritable(p)
        }
      }
      makeWritable(root)
      fs.rmSync(root, { recursive: true, force: true })
    })
    const authority = fixtureAuthority(root)
    fs.mkdirSync(path.join(root, 'config'), { recursive: true })
    fs.writeFileSync(path.join(root, 'config/routing.json'), JSON.stringify({ inference: { dataplane: 'wrap' } }))
    fs.mkdirSync(path.join(root, 'vms'), { recursive: true })

    // Seed old 6.0.5 / 2.1.321 slots + existing host store/ on 2.1.321.
    const oldPkg = seedEncryptedPackage(root, {
      authority,
      arch: 'amd64',
      revision: '6.0.5',
      softwareVersion: '6.0.5',
      claudeVersion: '2.1.321',
    })
    const initialStore = syncSharedStoreCrag(root, { arch: 'amd64', createIfMissing: true })
    assert.equal(initialStore.ok, true, initialStore.error)
    assert.equal(fs.readlinkSync(path.join(root, 'store/claude/current')), 'versions/2.1.321/claude')

    const vms = [
      { id: 'vm-busy', dataplane: 'crag', crag_kernel_version: 'v2', status: 'running', runtime: { arch: 'amd64' } },
      { id: 'vm-idle', dataplane: 'crag', crag_kernel_version: 'v2', status: 'stopped', runtime: { arch: 'amd64' } },
      { id: 'vm-cache', dataplane: 'wrap', status: 'running', runtime: { arch: 'amd64' } },
    ]
    for (const vm of vms) {
      fs.writeFileSync(path.join(root, 'vms', `${vm.id}.json`), JSON.stringify(vm))
      const kinDir = path.join(root, 'vms', vm.id, 'cli-home/.kin')
      fs.mkdirSync(kinDir, { recursive: true })
      fs.cpSync(oldPkg, path.join(kinDir, 'crag-v2'), { recursive: true })
    }

    // Advance local host package to 6.0.6 / 2.1.337 (cleanly replacing 6.0.5 factory) and pin it in deploy/payload.json.
    fs.rmSync(oldPkg, { recursive: true, force: true })
    const newPkg = seedEncryptedPackage(root, {
      authority,
      arch: 'amd64',
      revision: '6.0.6',
      softwareVersion: '6.0.6',
      claudeVersion: '2.1.337',
    })
    const manifest606 = JSON.parse(fs.readFileSync(path.join(newPkg, 'manifest.json'), 'utf8'))
    const manifest606Sha = crypto
      .createHash('sha256')
      .update(fs.readFileSync(path.join(newPkg, 'manifest.json')))
      .digest('hex')
    const pinnedTag = 'payload-2026.12.07-crag-6.0.6'
    fs.mkdirSync(path.join(root, 'deploy'), { recursive: true })
    fs.writeFileSync(
      path.join(root, 'deploy/payload.json'),
      JSON.stringify({
        crag_release: pinnedTag,
        crag_authorization: {
          issuer_public_key_id: manifest606.authorization.public_key_id,
          payload_key_id: manifest606.payload.key_id,
        },
        files: [{ path: 'share/crag/kernels/v2/amd64/manifest.json', sha256: manifest606Sha }],
      }),
    )

    let pullCalls = 0
    let jobItems
    const api = async (endpoint, body) => {
      if (endpoint === '/api/panel/kernels/crag-update') {
        jobItems = body.targets.map(({ id, payload_tag }) => {
          assert.equal(payload_tag, pinnedTag)
          if (id === 'vm-busy') {
            return { id, ok: false, status: 'running', code: 'crag_slot_not_idle' }
          }
          const dest = path.join(root, 'vms', id, 'cli-home/.kin/crag-v2')
          fs.rmSync(dest, { recursive: true, force: true })
          fs.cpSync(newPkg, dest, { recursive: true })
          return { id, ok: true, status: 'stopped', payload_tag }
        })
        return { job_id: 'busy-partial-job' }
      }
      return { state: 'completed', report: { ok: false, items: jobItems } }
    }

    const res = await updateCrag(root, {
      api,
      pull: async () => {
        pullCalls += 1
        assert.fail('network pull must be skipped when local package matches deploy/payload.json')
      },
      coreHashes: async () => [manifest606.payload.plaintext_sha256],
      health: async () => ({
        status: 200,
        ok: true,
        internalTokenAuthenticated: true,
        healthy: true,
        license_valid: true,
        runtime_variant: 'crag-v2',
        active_requests: 0,
        continuations: 0,
        queued: 0,
      }),
    })

    assert.equal(pullCalls, 0)
    assert.equal(res.ok, true)
    assert.equal(res.cached, true)
    assert.equal(res.partial, true)
    assert.deepEqual(res.deferred, ['vm-busy'])
    assert.equal(res.shared_store_synced, true)

    // vm-busy deferred safely; vm-idle and vm-cache upgraded to 2.1.337; store/ flipped to 2.1.337.
    const busyItem = res.items.find((row) => row.id === 'vm-busy')
    assert.equal(busyItem.deferred, true)
    assert.equal(busyItem.code, 'crag_slot_not_idle')
    assert.equal(
      JSON.parse(fs.readFileSync(path.join(root, 'vms/vm-idle/cli-home/.kin/crag-v2/manifest.json'), 'utf8'))
        .officialClaude.version,
      '2.1.337',
    )
    assert.equal(
      JSON.parse(fs.readFileSync(path.join(root, 'vms/vm-cache/cli-home/.kin/crag-v2/manifest.json'), 'utf8'))
        .officialClaude.version,
      '2.1.337',
    )
    assert.equal(fs.readlinkSync(path.join(root, 'store/claude/current')), 'versions/2.1.337/claude')
    assert.equal(fs.readlinkSync(path.join(root, 'store/claude/previous')), 'versions/2.1.321/claude')
    assert.equal(fs.readlinkSync(path.join(root, 'store/crag/current')), 'versions/6.0.6')
    assert.equal(fs.readlinkSync(path.join(root, 'store/crag/previous')), 'versions/6.0.5')
  },
)
