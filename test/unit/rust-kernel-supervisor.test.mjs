import { test } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { clusterProbeMs, writeKernelConfig } from '../../src/lib/transport/rust-kernel-supervisor.mjs'

test('clusterProbeMs keeps the local budget for local slots', () => {
  const local = { vm: { id: 'vm-01' } }
  assert.equal(clusterProbeMs(local, 400), 400)
  assert.equal(clusterProbeMs(local, 1500), 1500)
})

test('clusterProbeMs floors cluster-slot probes at 3s', () => {
  const cluster = { vm: { id: 'vm-19', node_id: 'node-22ff49a5' } }
  assert.equal(clusterProbeMs(cluster, 400), 3000)
  assert.equal(clusterProbeMs(cluster, 1500), 3000)
  // An already generous budget is not shrunk.
  assert.equal(clusterProbeMs(cluster, 5000), 5000)
})

test('clusterProbeMs tolerates a missing vm object', () => {
  assert.equal(clusterProbeMs({}, 400), 400)
  assert.equal(clusterProbeMs(null, 400), 400)
})

test('writeKernelConfig writes configured slot locale alongside timezone', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-sup-locale-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const routing = { inference: { engine: 'rust', dataplane: 'crag', crag_kernel_version: 'v2' } }
  const written = writeKernelConfig(
    root,
    { id: 'vm-loc-1', dataplane: 'crag', timezone: 'Asia/Shanghai', locale: 'zh-CN' },
    { routing, token: 'tok-loc', publish: false },
  )
  const doc = JSON.parse(fs.readFileSync(written.configPath, 'utf8'))
  assert.equal(doc.timezone, 'Asia/Shanghai')
  assert.equal(doc.locale, 'zh-CN')
  assert.equal(doc.shm_profile, undefined)
  assert.equal(doc.memory_high_mib, undefined)
})

test('writeKernelConfig writes shm_profile native_multisession and memory_high_mib per tier', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-sup-shm-profile-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const routing = { inference: { engine: 'rust', dataplane: 'crag', crag_kernel_version: 'v2' } }

  const proWritten = writeKernelConfig(
    root,
    { id: 'vm-ms-pro', dataplane: 'crag', shm_profile: 'native_multisession', claude: { plan: 'pro' } },
    { routing, token: 'tok-pro', publish: false },
  )
  const proDoc = JSON.parse(fs.readFileSync(proWritten.configPath, 'utf8'))
  assert.equal(proDoc.shm_profile, 'native_multisession')
  assert.equal(proDoc.memory_high_mib, 850)

  const max5xWritten = writeKernelConfig(
    root,
    { id: 'vm-ms-5x', dataplane: 'crag', native_multisession: true, claude: { rate_limit_tier: 'max_5x' } },
    { routing, token: 'tok-5x', publish: false },
  )
  const max5xDoc = JSON.parse(fs.readFileSync(max5xWritten.configPath, 'utf8'))
  assert.equal(max5xDoc.shm_profile, 'native_multisession')
  assert.equal(max5xDoc.memory_high_mib, 1700)

  const max20xWritten = writeKernelConfig(
    root,
    { id: 'vm-ms-20x', dataplane: 'crag', shm_profile: 'native_multisession', claude: { rate_limit_tier: 'max_20x' } },
    { routing, token: 'tok-20x', publish: false },
  )
  const max20xDoc = JSON.parse(fs.readFileSync(max20xWritten.configPath, 'utf8'))
  assert.equal(max20xDoc.shm_profile, 'native_multisession')
  assert.equal(max20xDoc.memory_high_mib, 2550)

  const overrideWritten = writeKernelConfig(
    root,
    {
      id: 'vm-ms-ovr',
      dataplane: 'crag',
      shm_profile: 'native_multisession',
      native_multisession_memory: '2g',
      claude: { plan: 'pro' },
    },
    { routing, token: 'tok-ovr', publish: false },
  )
  const overrideDoc = JSON.parse(fs.readFileSync(overrideWritten.configPath, 'utf8'))
  assert.equal(overrideDoc.shm_profile, 'native_multisession')
  assert.equal(overrideDoc.memory_high_mib, 1700)

  // Toggling shm_profile marks sessionPolicyChanged so the supervisor reloads kernel.json.
  const unchanged = writeKernelConfig(
    root,
    { id: 'vm-ms-pro', dataplane: 'crag', shm_profile: 'native_multisession', claude: { plan: 'pro' } },
    { routing, token: 'tok-pro', publish: false },
  )
  assert.equal(unchanged.sessionPolicyChanged, false)
  const reverted = writeKernelConfig(
    root,
    { id: 'vm-ms-pro', dataplane: 'crag', claude: { plan: 'pro' } },
    { routing, token: 'tok-pro', publish: false },
  )
  assert.equal(reverted.sessionPolicyChanged, true)
  assert.equal(JSON.parse(fs.readFileSync(reverted.configPath, 'utf8')).shm_profile, undefined)
})

test('writeKernelConfig uses executable /run/kin/work/.crag-native-assets for custom KVM slots', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-sup-kvm-asset-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const routing = { inference: { engine: 'rust', dataplane: 'crag', crag_kernel_version: 'v2' } }

  const dockerWritten = writeKernelConfig(
    root,
    { id: 'vm-doc-asset', dataplane: 'crag', runtime: { type: 'docker' } },
    { routing, token: 'tok-doc', publish: false },
  )
  assert.equal(JSON.parse(fs.readFileSync(dockerWritten.configPath, 'utf8')).asset_dir, '/run/kin/crag-native-assets')

  const kvmWritten = writeKernelConfig(
    root,
    { id: 'vm-kvm-asset', dataplane: 'crag', kernel: 'debian-13', runtime: { type: 'kvm' } },
    { routing, token: 'tok-kvm', publish: false, runtimeMode: 'custom-os', kvmMode: 'custom-erofs' },
  )
  const kvmDoc = JSON.parse(fs.readFileSync(kvmWritten.configPath, 'utf8'))
  assert.equal(kvmDoc.asset_dir, '/run/kin/work/.crag-native-assets')
  assert.equal(kvmDoc.work_dir, '/run/kin/work')
})
