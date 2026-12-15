import { test } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { deriveSlotMachineProfile } from '../../src/lib/identity/slot-machine-profile.mjs'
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
  assert.equal(doc.shm_profile, 'native_multisession')
  assert.equal(doc.memory_high_mib, 850)
})

test('writeKernelConfig defaults CRAG v2 slots to native_multisession with tier memory_high_mib and honors co_located_256m opt-out', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-sup-shm-profile-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const routing = { inference: { engine: 'rust', dataplane: 'crag', crag_kernel_version: 'v2' } }

  const proWritten = writeKernelConfig(
    root,
    { id: 'vm-ms-pro', dataplane: 'crag', claude: { plan: 'pro' } },
    { routing, token: 'tok-pro', publish: false },
  )
  const proDoc = JSON.parse(fs.readFileSync(proWritten.configPath, 'utf8'))
  assert.equal(proDoc.shm_profile, 'native_multisession')
  assert.equal(proDoc.memory_high_mib, 850)

  const max5xWritten = writeKernelConfig(
    root,
    { id: 'vm-ms-5x', dataplane: 'crag', claude: { rate_limit_tier: 'max_5x' } },
    { routing, token: 'tok-5x', publish: false },
  )
  const max5xDoc = JSON.parse(fs.readFileSync(max5xWritten.configPath, 'utf8'))
  assert.equal(max5xDoc.shm_profile, 'native_multisession')
  assert.equal(max5xDoc.memory_high_mib, 1700)

  const max20xWritten = writeKernelConfig(
    root,
    { id: 'vm-ms-20x', dataplane: 'crag', claude: { rate_limit_tier: 'max_20x' } },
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
      native_multisession_memory: '2g',
      claude: { plan: 'pro' },
    },
    { routing, token: 'tok-ovr', publish: false },
  )
  const overrideDoc = JSON.parse(fs.readFileSync(overrideWritten.configPath, 'utf8'))
  assert.equal(overrideDoc.shm_profile, 'native_multisession')
  assert.equal(overrideDoc.memory_high_mib, 1700)

  // Toggling shm_profile to explicit co_located_256m opt-out marks sessionPolicyChanged and drops memory_high_mib.
  const unchanged = writeKernelConfig(
    root,
    { id: 'vm-ms-pro', dataplane: 'crag', claude: { plan: 'pro' } },
    { routing, token: 'tok-pro', publish: false },
  )
  assert.equal(unchanged.sessionPolicyChanged, false)
  const optedOut = writeKernelConfig(
    root,
    { id: 'vm-ms-pro', dataplane: 'crag', shm_profile: 'co_located_256m', claude: { plan: 'pro' } },
    { routing, token: 'tok-pro', publish: false },
  )
  assert.equal(optedOut.sessionPolicyChanged, true)
  const optedOutDoc = JSON.parse(fs.readFileSync(optedOut.configPath, 'utf8'))
  assert.equal(optedOutDoc.shm_profile, 'co_located_256m')
  assert.equal(optedOutDoc.memory_high_mib, undefined)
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

test('writeKernelConfig gates machine_profile & telemetry.identity on slot_machine_profile_v1 or CRAG >= 5.0.2 (M6)', async (t) => {
  const { deriveSlotMachineProfile } = await import('../../src/lib/identity/slot-machine-profile.mjs')
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-sup-mp-gate-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const routing = { inference: { engine: 'rust', dataplane: 'crag', crag_kernel_version: 'v2' } }
  const profile = deriveSlotMachineProfile({
    accountUuid: 'acct-gate-test-1',
    email: 'gate@example.com',
    osFamily: 'darwin',
    pepper: 'test-pepper-m6',
  })

  // 1. Legacy crag-v2 5.0.0 manifest (no slot_machine_profile_v1 capability) keeps dmi_dir and omits machine_profile
  const oldVmId = 'vm-crag-500'
  const oldManifestDir = path.join(root, 'vms', oldVmId, 'cli-home', '.kin', 'crag-v2')
  fs.mkdirSync(oldManifestDir, { recursive: true })
  fs.writeFileSync(
    path.join(oldManifestDir, 'manifest.json'),
    JSON.stringify({
      software_version: '5.0.0',
      officialClaude: { path: 'claude-code-2.1.321/claude', version: '2.1.321' },
      capabilities: ['generation_controls_v3', 'headless_claude_bridge_v1'],
    }),
  )
  const oldWritten = writeKernelConfig(
    root,
    {
      id: oldVmId,
      dataplane: 'crag',
      crag_kernel_version: 'v2',
      machine_profile: profile,
      seed_policy: { telemetry_disabled: false },
    },
    { routing, token: 'tok-500', publish: false },
  )
  const oldDoc = JSON.parse(fs.readFileSync(oldWritten.configPath, 'utf8'))
  assert.equal(oldDoc.machine_profile, undefined, 'crag-v2 5.0.0 must NOT receive machine_profile')
  assert.equal(oldDoc.telemetry?.dmi_dir, '/etc/kin-dmi', 'crag-v2 5.0.0 must keep legacy dmi_dir')
  assert.equal(oldDoc.telemetry?.identity?.platform_raw, undefined, 'crag-v2 5.0.0 must keep legacy telemetry.identity')

  // 2. Capable crag-v2 (slot_machine_profile_v1 capability) receives machine_profile & 3-OS telemetry.identity
  const capVmId = 'vm-crag-cap'
  const capManifestDir = path.join(root, 'vms', capVmId, 'cli-home', '.kin', 'crag-v2')
  fs.mkdirSync(capManifestDir, { recursive: true })
  fs.writeFileSync(
    path.join(capManifestDir, 'manifest.json'),
    JSON.stringify({
      software_version: '5.0.1',
      officialClaude: { path: 'claude-code-2.1.321/claude', version: '2.1.321' },
      capabilities: ['generation_controls_v3', 'headless_claude_bridge_v1', 'slot_machine_profile_v1'],
    }),
  )
  const capWritten = writeKernelConfig(
    root,
    {
      id: capVmId,
      dataplane: 'crag',
      crag_kernel_version: 'v2',
      machine_profile: profile,
      seed_policy: { telemetry_disabled: false },
    },
    { routing, token: 'tok-cap', publish: false },
  )
  const capDoc = JSON.parse(fs.readFileSync(capWritten.configPath, 'utf8'))
  assert.equal(capDoc.machine_profile?.device_id, profile.device_id)
  assert.equal(capDoc.machine_profile?.tool_id_seed, undefined)
  assert.equal(capDoc.telemetry?.dmi_dir, undefined)
  assert.equal(capDoc.telemetry?.identity?.platform_raw, 'darwin')
  assert.equal(capDoc.telemetry?.identity?.device_id, profile.device_id)

  // 3. Version >= 5.0.2 manifest also enables machine_profile even if capability list omits the string
  const verVmId = 'vm-crag-502'
  const verManifestDir = path.join(root, 'vms', verVmId, 'cli-home', '.kin', 'crag-v2')
  fs.mkdirSync(verManifestDir, { recursive: true })
  fs.writeFileSync(
    path.join(verManifestDir, 'manifest.json'),
    JSON.stringify({
      software_version: '5.0.2',
      officialClaude: { path: 'claude-code-2.1.321/claude', version: '2.1.321' },
      capabilities: ['generation_controls_v3', 'headless_claude_bridge_v1'],
    }),
  )
  const verWritten = writeKernelConfig(
    root,
    {
      id: verVmId,
      dataplane: 'crag',
      crag_kernel_version: 'v2',
      machine_profile: profile,
      seed_policy: { telemetry_disabled: false },
    },
    { routing, token: 'tok-502', publish: false },
  )
  const verDoc = JSON.parse(fs.readFileSync(verWritten.configPath, 'utf8'))
  assert.equal(verDoc.machine_profile?.device_id, profile.device_id)
  assert.equal(verDoc.telemetry?.dmi_dir, undefined)
})

test('writeKernelConfig gates default mode_b_builder_profile for legacy crag-v2 and emits explicit/capable profiles with sessionPolicyChanged', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-modeb-kernel-'))
  try {
    // 1. Legacy crag-v2 without mode_b_adaptive_builders_v1 + default "auto" -> omitted (zero churn on legacy upgrades)
    const legacyVm = { id: 'vm-modeb-legacy', dataplane: 'crag', crag_kernel_version: 'v2' }
    const w1 = writeKernelConfig(root, legacyVm, {
      routing: { inference: { dataplane: 'crag', crag_kernel_version: 'v2', mode_b_builder_profile: 'auto' } },
      token: 'tok-modeb-1',
      publish: false,
    })
    const doc1 = JSON.parse(fs.readFileSync(w1.configPath, 'utf8'))
    assert.equal(doc1.mode_b_builder_profile, undefined)
    assert.equal(doc1.mode_b_max_builders, undefined)

    // 2. Explicit non-default profile + max_builders -> written and marks sessionPolicyChanged
    const w2 = writeKernelConfig(root, legacyVm, {
      routing: {
        inference: {
          dataplane: 'crag',
          crag_kernel_version: 'v2',
          mode_b_builder_profile: 'performance',
          mode_b_max_builders: 6,
        },
      },
      token: 'tok-modeb-1',
      publish: false,
    })
    const doc2 = JSON.parse(fs.readFileSync(w2.configPath, 'utf8'))
    assert.equal(doc2.mode_b_builder_profile, 'performance')
    assert.equal(doc2.mode_b_max_builders, 6)
    assert.equal(w2.sessionPolicyChanged, true)

    // 3. Capable crag-v2 (mode_b_adaptive_builders_v1) receives explicit default "auto"
    const capVm = { id: 'vm-modeb-cap', dataplane: 'crag', crag_kernel_version: 'v2' }
    const w3 = writeKernelConfig(root, capVm, {
      routing: { inference: { dataplane: 'crag', crag_kernel_version: 'v2', mode_b_builder_profile: 'auto' } },
      capabilities: ['mode_b_adaptive_builders_v1'],
      token: 'tok-modeb-2',
      publish: false,
    })
    const doc3 = JSON.parse(fs.readFileSync(w3.configPath, 'utf8'))
    assert.equal(doc3.mode_b_builder_profile, 'auto')
    assert.equal(doc3.mode_b_max_builders, undefined)

    // 4. Clearing mode_b_max_builders back to null triggers sessionPolicyChanged and removes key
    const w4 = writeKernelConfig(root, legacyVm, {
      routing: {
        inference: {
          dataplane: 'crag',
          crag_kernel_version: 'v2',
          mode_b_builder_profile: 'auto',
          mode_b_max_builders: null,
        },
      },
      token: 'tok-modeb-1',
      publish: false,
    })
    const doc4 = JSON.parse(fs.readFileSync(w4.configPath, 'utf8'))
    assert.equal(doc4.mode_b_builder_profile, undefined)
    assert.equal(doc4.mode_b_max_builders, undefined)
    assert.equal(w4.sessionPolicyChanged, true)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('writeKernelConfig omits machine_profile, dmi_dir, and stale workstation identity for KVM slots while preserving Docker behavior', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-kvm-ssot-kernel-'))
  try {
    const staleProfile = deriveSlotMachineProfile({
      accountUuid: '22222222-3333-4444-8555-666666666666',
      email: 'kvm-ssot@example.com',
      osFamily: 'linux',
    })
    const routing = { inference: { dataplane: 'crag', crag_kernel_version: 'v2' } }

    // 1. KVM slot with stale machine_profile & telemetry enabled -> clean KVM SSOT
    const kvmVm = {
      id: 'vm-kvm-32',
      kernel: 'crag-debian13',
      runtime: { type: 'kvm', mode: 'custom-erofs' },
      dataplane: 'crag',
      crag_kernel_version: 'v2',
      machine_profile: staleProfile,
      seed_policy: { telemetry_disabled: false },
    }
    const wKvm = writeKernelConfig(root, kvmVm, {
      routing,
      capabilities: ['slot_machine_profile_v1'],
      token: 'tok-kvm-ssot',
      publish: false,
    })
    const kvmDoc = JSON.parse(fs.readFileSync(wKvm.configPath, 'utf8'))
    assert.equal(kvmDoc.runtime_kind, 'kvm')
    assert.equal(kvmDoc.machine_profile, undefined)
    assert.equal(kvmDoc.telemetry?.enabled, true)
    assert.equal(kvmDoc.telemetry?.dmi_dir, undefined)
    assert.equal(kvmDoc.telemetry?.identity, undefined)
    assert.equal(JSON.stringify(kvmDoc).includes('6.1.0-31-amd64'), false)
    assert.equal(JSON.stringify(kvmDoc).includes('/etc/kin-dmi'), false)

    // 2. Docker slot without machine_profile keeps legacy dmi_dir + workstation identity
    const dockerLegacyVm = {
      id: 'vm-docker-legacy',
      runtime: { type: 'docker' },
      dataplane: 'crag',
      crag_kernel_version: 'v2',
      seed_policy: { telemetry_disabled: false },
    }
    const wDockerLegacy = writeKernelConfig(root, dockerLegacyVm, {
      routing,
      token: 'tok-docker-legacy',
      publish: false,
    })
    const dockerLegacyDoc = JSON.parse(fs.readFileSync(wDockerLegacy.configPath, 'utf8'))
    assert.equal(dockerLegacyDoc.runtime_kind, 'docker')
    assert.equal(dockerLegacyDoc.telemetry?.enabled, true)
    assert.equal(dockerLegacyDoc.telemetry?.dmi_dir, '/etc/kin-dmi')
    assert.equal(dockerLegacyDoc.telemetry?.identity?.enabled, true)

    // 3. Docker slot with machine_profile keeps machine_profile + profile telemetry identity
    const dockerMpVm = {
      id: 'vm-docker-mp',
      runtime: { type: 'docker' },
      dataplane: 'crag',
      crag_kernel_version: 'v2',
      machine_profile: staleProfile,
      seed_policy: { telemetry_disabled: false },
    }
    const wDockerMp = writeKernelConfig(root, dockerMpVm, {
      routing,
      capabilities: ['slot_machine_profile_v1'],
      token: 'tok-docker-mp',
      publish: false,
    })
    const dockerMpDoc = JSON.parse(fs.readFileSync(wDockerMp.configPath, 'utf8'))
    assert.equal(dockerMpDoc.machine_profile?.device_id, staleProfile.device_id)
    assert.equal(dockerMpDoc.telemetry?.enabled, true)
    assert.equal(dockerMpDoc.telemetry?.identity?.enabled, true)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})
