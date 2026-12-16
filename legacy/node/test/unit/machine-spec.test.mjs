import test from 'node:test'
import assert from 'node:assert/strict'
import {
  SMBIOS_CATALOG,
  VM_CONFIG_DEFAULTS,
  VM_CPU_MODELS,
  VM_DISK_GB_DEFAULT,
  VM_DISK_GB_MAX,
  VM_DISK_GB_MAX_TIER,
  VM_DISK_GB_MIN,
  VM_MEMORY_OPTIONS,
  VM_MEMORY_SIZING_STEPS,
  ensureSlotSmbios,
  memoryMiB,
  normalizeVmConfig,
  resolveMachineSpec,
  slotDiskGb,
  slotMemory,
  randomSmbios,
  validateVmConfigPatch,
} from '../../src/lib/vm/machine-spec.mjs'

test('normalizeVmConfig fills defaults and replaces invalid fields', () => {
  assert.deepEqual(normalizeVmConfig(null).smbios, VM_CONFIG_DEFAULTS.smbios)
  const out = normalizeVmConfig({
    memory: '5g',
    vcpus: 99,
    disk_gb: 0,
    cpu_model: 'nope',
    default_runtime: 'qemu',
    mac_oui: '01:00:00',
    allow_tcg: 'yes',
    smbios: { manufacturer: 'Bad,Inc', product: '' },
  })
  assert.equal(out.memory, '512m')
  assert.equal(out.vcpus, 2)
  assert.equal(out.disk_gb, 1)
  assert.equal(out.cpu_model, 'host')
  assert.equal(out.default_runtime, 'docker')
  assert.equal(out.mac_oui, '52:54:00')
  assert.equal(out.allow_tcg, false)
  assert.equal(out.smbios.manufacturer, 'Dell Inc.')
  assert.equal(out.smbios.product, 'OptiPlex 7090')
})

test('validateVmConfigPatch names the field on every boundary', () => {
  assert.equal(validateVmConfigPatch(null).ok, true)
  assert.equal(validateVmConfigPatch({}).ok, true)
  assert.equal(validateVmConfigPatch({ memory: '1g', vcpus: 1, disk_gb: 1 }).ok, true)
  assert.equal(validateVmConfigPatch({ vcpus: 16, disk_gb: 200, memory: '16g' }).ok, true)

  const memory = validateVmConfigPatch({ memory: '5g' })
  assert.equal(memory.ok, false)
  assert.match(memory.error, /memory/)
  assert.match(memory.error, new RegExp(VM_MEMORY_OPTIONS[0]))

  const vcpusLo = validateVmConfigPatch({ vcpus: 0 })
  assert.equal(vcpusLo.ok, false)
  assert.match(vcpusLo.error, /vcpus/)
  const vcpusHi = validateVmConfigPatch({ vcpus: 17 })
  assert.equal(vcpusHi.ok, false)
  assert.match(vcpusHi.error, /vcpus/)
  const vcpusFrac = validateVmConfigPatch({ vcpus: 1.5 })
  assert.equal(vcpusFrac.ok, false)

  const diskLo = validateVmConfigPatch({ disk_gb: 0 })
  assert.equal(diskLo.ok, false)
  assert.match(diskLo.error, /disk_gb/)
  const diskHi = validateVmConfigPatch({ disk_gb: 201 })
  assert.equal(diskHi.ok, false)

  const cpu = validateVmConfigPatch({ cpu_model: 'Haswell' })
  assert.equal(cpu.ok, false)
  assert.match(cpu.error, /cpu_model/)
  assert.match(cpu.error, new RegExp(VM_CPU_MODELS[0]))

  const oui = validateVmConfigPatch({ mac_oui: '01:00:00' })
  assert.equal(oui.ok, false)
  assert.match(oui.error, /mac_oui/)

  const comma = validateVmConfigPatch({ smbios: { manufacturer: 'Dell, Inc.' } })
  assert.equal(comma.ok, false)
  assert.match(comma.error, /smbios\.manufacturer/)
  const long = validateVmConfigPatch({ smbios: { product: 'x'.repeat(65) } })
  assert.equal(long.ok, false)
  assert.match(long.error, /smbios\.product/)

  const runtime = validateVmConfigPatch({ default_runtime: 'qemu' })
  assert.equal(runtime.ok, false)
  assert.match(runtime.error, /default_runtime/)
  const tcg = validateVmConfigPatch({ allow_tcg: 'true' })
  assert.equal(tcg.ok, false)
  assert.match(tcg.error, /allow_tcg/)
})

test('mac_oui multicast bit is rejected; generated mac keeps it clear', () => {
  assert.equal(validateVmConfigPatch({ mac_oui: '52:54:00' }).ok, true)
  assert.equal(validateVmConfigPatch({ mac_oui: '00:00:00' }).ok, true)
  assert.equal(validateVmConfigPatch({ mac_oui: '53:54:00' }).ok, false)
  for (let i = 0; i < 40; i += 1) {
    const spec = resolveMachineSpec({ config: { mac_oui: '52:54:00' } })
    const first = Number.parseInt(spec.mac.slice(0, 2), 16)
    assert.equal(first & 1, 0, spec.mac)
    assert.match(spec.mac, /^52:54:00:[0-9a-f]{2}:[0-9a-f]{2}:[0-9a-f]{2}$/)
  }
})

test('resolveMachineSpec override precedence and invalid_machine', () => {
  const spec = resolveMachineSpec({
    config: { memory: '2g', vcpus: 4, disk_gb: 40, cpu_model: 'qemu64' },
    overrides: { memory: '4g', vcpus: 8, disk_gb: 80, cpu_model: 'host' },
    runtime: 'kvm',
  })
  assert.equal(spec.memory, '4g')
  assert.equal(spec.vcpus, 8)
  assert.equal(spec.disk_gb, 80)
  assert.equal(spec.cpu_model, 'qemu64')
  assert.match(spec.smbios.serial, /^[A-Z0-9]{7,10}$/)
  assert.match(spec.smbios.uuid, /^[0-9a-f-]{36}$/)
  assert.ok(spec.disk_serial)

  const base = resolveMachineSpec({ config: { memory: '2g' } })
  assert.equal(base.memory, '2g')
  assert.equal(base.vcpus, 2)

  assert.throws(
    () => resolveMachineSpec({ overrides: { memory: '5g' } }),
    (err) => err.status === 400 && err.code === 'invalid_machine' && /memory/.test(err.message),
  )
  assert.throws(
    () => resolveMachineSpec({ overrides: '4g' }),
    (err) => err.status === 400 && err.code === 'invalid_machine',
  )
})

test('slotMemory prefers the slot then routing then 512m', () => {
  assert.equal(slotMemory({ machine: { memory: '4g' } }, { vm: { memory: '2g' } }), '4g')
  assert.equal(slotMemory({ machine: {} }, { vm: { memory: '2g' } }), '2g')
  assert.equal(slotMemory(null, { vm: { memory: '8g' } }), '8g')
  assert.equal(slotMemory(null, null), '512m')
  assert.equal(slotMemory({ machine: { memory: 'nope' } }, { vm: { memory: '2g' } }), '2g')
})

test('memoryMiB parses the documented size tokens', () => {
  assert.equal(memoryMiB('512m'), 512)
  assert.equal(memoryMiB('1g'), 1024)
  assert.equal(memoryMiB('2G'), 2048)
  assert.equal(memoryMiB(''), 0)
})

test('create picks a random catalog portrait and an existing brand stays', () => {
  assert.ok(SMBIOS_CATALOG.length >= 8)
  const seen = new Set()
  for (const row of SMBIOS_CATALOG) {
    for (const key of ['manufacturer', 'product', 'version', 'family']) {
      assert.equal(validateVmConfigPatch({ smbios: { [key]: row[key] } }).ok, true, `${key} ${row[key]}`)
    }
    seen.add(`${row.manufacturer}|${row.product}`)
  }
  assert.equal(seen.size, SMBIOS_CATALOG.length)

  const products = new Set()
  for (let i = 0; i < 48; i += 1) {
    const row = randomSmbios()
    assert.ok(SMBIOS_CATALOG.some((item) => item.product === row.product && item.manufacturer === row.manufacturer))
    products.add(row.product)
    const created = resolveMachineSpec({})
    assert.ok(SMBIOS_CATALOG.some((item) => item.product === created.smbios.product))
    assert.match(created.smbios.serial, /^[A-Z2-9]{7,10}$/)
    assert.match(created.smbios.uuid, /^[0-9a-f-]{36}$/)
  }
  assert.ok(products.size > 1)

  const kept = {
    id: 'vm-17',
    machine: {
      memory: '512m',
      smbios: { manufacturer: 'Dell Inc.', product: 'OptiPlex 7090', family: 'OptiPlex', serial: 'KEEP', uuid: 'u' },
    },
  }
  assert.equal(ensureSlotSmbios(kept), false)
  assert.equal(kept.machine.smbios.serial, 'KEEP')

  const bare = { id: 'vm-15', machine: { memory: '512m' } }
  assert.equal(ensureSlotSmbios(bare), true)
  assert.equal(bare.machine.memory, '512m')
  assert.ok(SMBIOS_CATALOG.some((item) => item.product === bare.machine.smbios.product))
  assert.equal(ensureSlotSmbios(bare), false)
})

test('1536m is a standard slot memory step between 1g and 2g', () => {
  assert.deepEqual(VM_MEMORY_OPTIONS.slice(2, 5), ['1g', '1536m', '2g'])
  assert.equal(memoryMiB('1536m'), 1536)
  assert.equal(slotMemory({ machine: { memory: '1536m' } }, {}), '1536m')
  assert.equal(validateVmConfigPatch({ machine: { memory: '1536m' } }).ok, true)
})

test('3g is an accepted slot memory (native-multisession Max 20x tier) but not a sizing step (#2789)', () => {
  assert.deepEqual(VM_MEMORY_OPTIONS.slice(4, 7), ['2g', '3g', '4g'])
  assert.equal(VM_MEMORY_SIZING_STEPS.includes('3g'), false)
  assert.deepEqual(
    VM_MEMORY_SIZING_STEPS,
    VM_MEMORY_OPTIONS.filter((m) => m !== '3g'),
  )
  assert.equal(validateVmConfigPatch({ memory: '3g' }).ok, true)
  assert.equal(slotMemory({ machine: { memory: '3g' } }, {}), '3g')
})

test('slot creation defaults normalize, enforce cross-field invariants, and validate strictly', () => {
  const defaults = normalizeVmConfig({})
  assert.equal(defaults.default_platform, 'anthropic')
  assert.equal(defaults.default_dataplane, 'wrap')
  assert.equal(defaults.default_kernel, 'ubuntu-24.04')
  assert.equal(defaults.default_region, 'auto')
  assert.equal(defaults.default_locale, 'en_US.UTF-8')

  const custom = normalizeVmConfig({
    default_platform: 'anthropic',
    default_dataplane: 'crag',
    default_kernel: 'debian-12',
    default_region: 'us-west',
    default_locale: 'zh_CN.UTF-8',
  })
  assert.equal(custom.default_platform, 'anthropic')
  assert.equal(custom.default_dataplane, 'crag')
  assert.equal(custom.default_kernel, 'debian-12')
  assert.equal(custom.default_region, 'us-west')
  assert.equal(custom.default_locale, 'zh_CN.UTF-8')

  // CRAG Debian 13 forces CRAG dataplane on Claude and normalizes debian-13 alias.
  const cragOs = normalizeVmConfig({
    default_platform: 'anthropic',
    default_dataplane: 'wrap',
    default_kernel: 'debian-13',
  })
  assert.equal(cragOs.default_kernel, 'crag-debian13')
  assert.equal(cragOs.default_dataplane, 'crag')

  // OpenAI drops CRAG dataplane and CRAG Debian 13 OS back to safe defaults.
  const gpt = normalizeVmConfig({
    default_platform: 'openai',
    default_dataplane: 'crag',
    default_kernel: 'crag-debian13',
  })
  assert.equal(gpt.default_platform, 'openai')
  assert.equal(gpt.default_dataplane, 'wrap')
  assert.equal(gpt.default_kernel, 'ubuntu-24.04')

  assert.equal(
    validateVmConfigPatch({
      default_platform: 'anthropic',
      default_dataplane: 'crag',
      default_kernel: 'fedora-41',
      default_region: 'ap-east',
      default_locale: 'ja_JP.UTF-8',
    }).ok,
    true,
  )
  assert.equal(validateVmConfigPatch({ default_platform: 'gemini' }).ok, false)
  assert.equal(validateVmConfigPatch({ default_dataplane: 'cc' }).ok, false)
  assert.equal(validateVmConfigPatch({ default_kernel: 'alpine' }).ok, false)
  assert.equal(validateVmConfigPatch({ default_region: 'mars' }).ok, false)
  assert.equal(validateVmConfigPatch({ default_locale: 'fr_FR.UTF-8' }).ok, false)
  assert.equal(validateVmConfigPatch({ default_platform: 'openai', default_dataplane: 'crag' }).ok, false)
  assert.equal(validateVmConfigPatch({ default_platform: 'openai', default_kernel: 'crag-debian13' }).ok, false)
})

test('slotDiskGb and resolveMachineSpec default to 1 GB, bump max tier to 2 GB, and keep higher overrides', () => {
  assert.equal(VM_DISK_GB_MIN, 1)
  assert.equal(VM_DISK_GB_MAX, 200)
  assert.equal(VM_DISK_GB_DEFAULT, 1)
  assert.equal(VM_DISK_GB_MAX_TIER, 2)

  assert.equal(resolveMachineSpec({}).disk_gb, 1)
  assert.equal(resolveMachineSpec({ accountTier: 'pro' }).disk_gb, 1)
  assert.equal(resolveMachineSpec({ accountTier: 'max' }).disk_gb, 2)
  assert.equal(resolveMachineSpec({ accountTier: 'max', overrides: { disk_gb: 5 } }).disk_gb, 5)

  assert.equal(slotDiskGb(null, null), 1)
  assert.equal(slotDiskGb({ machine: { disk_gb: 1 } }, {}), 1)
  assert.equal(slotDiskGb({ machine: { disk_gb: 4 } }, {}), 4)
  assert.equal(slotDiskGb({ machine: { disk_gb: 1 }, claude: { account_tier: 'max' } }, {}), 2)
  assert.equal(slotDiskGb({ machine: { disk_gb: 1 }, claude: { rate_limit_tier: 'default_claude_max_5x' } }, {}), 2)
  assert.equal(slotDiskGb({ machine: { disk_gb: 6 }, claude: { account_tier: 'max' } }, {}), 6)
  assert.equal(slotDiskGb({ machine: { disk_gb: 0 } }, { vm: { disk_gb: 3 } }), 3)
})
