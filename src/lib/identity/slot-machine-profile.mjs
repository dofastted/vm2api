/**
 * Single-slot 3-OS physical machine profile derivation & projection.
 *
 * Deterministically derives a realistic physical machine identity (`darwin`,
 * `win32`, or `linux`) from the bound account (`accountUuid` + `email`),
 * backed by curated real physical hardware catalogs (Apple Silicon / Intel Mac
 * + 19 real OEM SMBIOS/DMI workstations & laptops), with domain-separated
 * cryptographic seeds so accounts share zero cross-account correlation.
 */
import crypto from 'node:crypto'
import { US_TIMEZONES, validTimezone } from '../core/timezone.mjs'
import { getDb, isDbOpen } from '../db/database.mjs'
import { SettingsRepo } from '../db/repos/settings-repo.mjs'

const HOSTNAME_RE = /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/
const DEVICE_ID_RE = /^[0-9a-f]{64}$/i
const STANDARD_LOCALE = 'en_US.UTF-8'

export const DISALLOWED_PERSONA_USERNAMES = Object.freeze(
  new Set([
    'root',
    'daemon',
    'bin',
    'sys',
    'nobody',
    'nogroup',
    'www-data',
    'ubuntu',
    'debian',
    'fedora',
    'arch',
    'alpine',
    'centos',
    'sudo',
    'wheel',
    'staff',
    'users',
    'docker',
    'kvm',
    'qemu',
    'kin',
    'kincli',
    'kinslot',
    'vm2api',
    'crag',
    'claude',
    'anthropic',
    'admin',
    'administrator',
    'user',
    'guest',
    'test',
    'tester',
    'demo',
    'default',
    'operator',
    'service',
    'sandbox',
    'container',
    'worker',
    'bot',
    'agent',
    'dev',
    'devbox',
  ]),
)

function toPosixLocale(locale) {
  const raw = String(locale ?? '').trim()
  if (!raw) return STANDARD_LOCALE
  const base = raw.split('.')[0].split('@')[0].replace(/-/g, '_')
  const parts = base.split('_').filter(Boolean)
  if (parts.length >= 2 && /^[a-z]{2,3}$/i.test(parts[0]) && /^[a-z]{2}$/i.test(parts[1])) {
    return `${parts[0].toLowerCase()}_${parts[1].toUpperCase()}.UTF-8`
  }
  return STANDARD_LOCALE
}

export const SLOT_MACHINE_PROFILE_SCHEMA = 'kin-slot-machine-profile/1'
export const MACHINE_PROFILE_PEPPER_SETTINGS_KEY = 'slot_machine_profile_pepper'
export const OS_FAMILIES = Object.freeze(['darwin', 'win32', 'linux'])

let cachedProcessPepper = null
let cachedDbRepos = new WeakMap()
let cachedDbPeppers = new WeakMap()

function getSettingsRepoForDb(targetDb) {
  let repo = cachedDbRepos.get(targetDb)
  if (!repo) {
    repo = new SettingsRepo(targetDb)
    cachedDbRepos.set(targetDb, repo)
  }
  return repo
}

/**
 * Resolve the per-installation HMAC pepper for machine-profile derivation.
 * Priority: explicit `pepper` -> `KIN_MACHINE_PROFILE_PEPPER` env ->
 * persisted 32-byte random hex in DB `settings` table (`slot_machine_profile_pepper`,
 * matching `panel-2fa.mjs` challenge signing key, concurrency-safe via `setIfAbsent`
 * and cached per DB handle) -> per-process random fallback when no DB is open
 * (isolated unit tests). Never uses a hardcoded source constant.
 */
export function resolveMachineProfilePepper({ pepper = null, db = null, settingsRepo = null } = {}) {
  const explicit = String(pepper ?? '').trim()
  if (explicit) return explicit
  const fromEnv = String(process.env.KIN_MACHINE_PROFILE_PEPPER ?? '').trim()
  if (fromEnv) return fromEnv
  if (settingsRepo) {
    let secret = settingsRepo.get(MACHINE_PROFILE_PEPPER_SETTINGS_KEY, null)
    if (typeof secret !== 'string' || secret.length < 32) {
      const candidate = crypto.randomBytes(32).toString('hex')
      if (typeof settingsRepo.setIfAbsent === 'function') {
        secret = settingsRepo.setIfAbsent(MACHINE_PROFILE_PEPPER_SETTINGS_KEY, candidate)
      } else {
        settingsRepo.set(MACHINE_PROFILE_PEPPER_SETTINGS_KEY, candidate)
        secret = settingsRepo.get(MACHINE_PROFILE_PEPPER_SETTINGS_KEY, candidate)
      }
      if (typeof secret !== 'string' || secret.length < 32) {
        settingsRepo.set(MACHINE_PROFILE_PEPPER_SETTINGS_KEY, candidate)
        secret = candidate
      }
    }
    return secret
  }
  const targetDb = db || (isDbOpen() ? getDb() : null)
  if (targetDb) {
    const cached = cachedDbPeppers.get(targetDb)
    if (typeof cached === 'string' && cached.length >= 32) return cached
    const repo = getSettingsRepoForDb(targetDb)
    let secret = repo.get(MACHINE_PROFILE_PEPPER_SETTINGS_KEY, null)
    if (typeof secret !== 'string' || secret.length < 32) {
      const candidate = crypto.randomBytes(32).toString('hex')
      secret = repo.setIfAbsent(MACHINE_PROFILE_PEPPER_SETTINGS_KEY, candidate)
      if (typeof secret !== 'string' || secret.length < 32) {
        repo.set(MACHINE_PROFILE_PEPPER_SETTINGS_KEY, candidate)
        secret = candidate
      }
    }
    cachedDbPeppers.set(targetDb, secret)
    return secret
  }
  if (!cachedProcessPepper) {
    cachedProcessPepper = crypto.randomBytes(32).toString('hex')
  }
  return cachedProcessPepper
}

export function resetCachedMachineProfilePepperForTest() {
  cachedProcessPepper = null
  cachedDbRepos = new WeakMap()
  cachedDbPeppers = new WeakMap()
}

/**
 * True when `vm` is a pre-existing legacy slot with a persisted fingerprint
 * (`device_id` / `machine_id` / `hostname`) and neither an active 3-OS
 * `machine_profile` nor an explicit 3-OS opt-in flag.
 */
export function isLegacySlotWithoutMachineProfile(vm) {
  if (!vm || typeof vm !== 'object') return false
  if (vm.machine_profile && typeof vm.machine_profile === 'object') return false
  if (vm.machine_profile_opt_in === true || vm.machine_profile_mode === '3os') return false
  const fp = vm.fingerprint && typeof vm.fingerprint === 'object' ? vm.fingerprint : null
  if (!fp) return false
  return Boolean(
    (typeof fp.device_id === 'string' && fp.device_id.trim()) ||
      (typeof fp.machine_id === 'string' && fp.machine_id.trim()) ||
      (typeof fp.hostname === 'string' && fp.hostname.trim()),
  )
}

/**
 * Determine whether a slot may derive/update a 3-OS `machine_profile`.
 * Pre-existing legacy slots preserve their original `device_id` and Linux
 * fingerprint unless explicitly opted in (`machine_profile_opt_in: true`,
 * `machine_profile_mode: '3os'`, or `options.optIn / options.forceReseed`).
 */
export function shouldEnable3OsMachineProfile(vm, options = {}) {
  if (
    vm &&
    typeof vm === 'object' &&
    String(vm?.runtime?.type || '')
      .trim()
      .toLowerCase() === 'kvm'
  ) {
    return false
  }
  const opts = options && typeof options === 'object' ? options : {}
  if (opts.optIn === true || opts.allowLegacyMigration === true || opts.forceReseed === true) {
    return true
  }
  if (!vm || typeof vm !== 'object') return true
  if (vm.machine_profile && typeof vm.machine_profile === 'object') return true
  if (vm.machine_profile_opt_in === true || vm.machine_profile_mode === '3os') return true
  return !isLegacySlotWithoutMachineProfile(vm)
}

/**
 * Determine whether automatic 3-OS (`darwin`/`win32`/`linux`) selection is opted in
 * when `osFamily` is omitted. Default is `'linux'` until opted in or the target
 * kernel advertises `slot_machine_profile_v1`.
 */
export function is3OsDistributionOptInEnabled(input = {}) {
  const envVal = String(process.env.KIN_SLOT_MACHINE_3OS ?? '')
    .trim()
    .toLowerCase()
  if (envVal === '1' || envVal === 'true') return true
  if (!input || typeof input !== 'object') return false
  if (
    input.enable3Os === true ||
    input.enable_3os === true ||
    input.optIn === true ||
    input.osMode === '3os' ||
    input.os_mode === '3os' ||
    input.machine_profile_mode === '3os' ||
    input.slot_machine_profile_v1 === true
  ) {
    return true
  }
  const caps = Array.isArray(input.capabilities)
    ? input.capabilities
    : Array.isArray(input.workerStatus?.capabilities)
      ? input.workerStatus.capabilities
      : null
  return Boolean(caps && caps.includes('slot_machine_profile_v1'))
}

/**
 * Explicit opt-in gate for one-way OS/Git persona text rewriting (`Platform:`,
 * `OS Version:`, `Shell:`, `Author:`, `Co-Authored-By:`, `user.email=`, `# userEmail`).
 * Default is OFF so user-visible tool/Bash/Git context is never mutated unexpectedly.
 */
export function isSlotPersonaRewriteEnabled({ routing = null, vm = null, profile = null } = {}) {
  const envVal = String(process.env.KIN_SLOT_PERSONA_REWRITE ?? '')
    .trim()
    .toLowerCase()
  if (envVal === '1' || envVal === 'true') return true
  if (routing?.slot_persona_rewrite === true || routing?.compatibility?.slot_persona_rewrite === true) {
    return true
  }
  const targetProfile = profile || vm?.machine_profile
  if (vm?.slot_persona_rewrite === true || targetProfile?.persona_rewrite === true) {
    return true
  }
  return false
}

const APPLE_OUIS = Object.freeze(['00:3e:e1', '3c:22:fb', '8c:85:90', 'a8:51:ab', 'f0:18:98', 'bc:d0:74'])
const APPLE_SERIAL_CHARS = 'CDFGHJKLMNPQRSTVWXYZ0123456789'
const INTEL_MAC_PLANTS = Object.freeze(['C02', 'C07', 'F5K'])

const DARWIN_TERMINALS = Object.freeze(['iTerm.app', 'Apple_Terminal', 'ghostty', 'vscode', 'cursor'])
const WIN32_TERMINALS = Object.freeze(['windows-terminal', 'vscode', 'cursor'])
const LINUX_TERMINALS = Object.freeze(['xterm-256color', 'gnome-terminal', 'vscode'])

/** 15 real physical Apple hardware models (11 Apple Silicon arm64 + 4 Intel x64). */
export const DARWIN_HARDWARE_CATALOG = Object.freeze([
  Object.freeze({
    model_id: 'Mac14,2',
    model_name: 'MacBook Air (M2, 2022)',
    family: 'MacBook Air',
    arch: 'arm64',
    cpu_model: 'Apple M2',
    cpu_cores: 8,
    memory_gb_options: [16, 24],
    root_disk: 'APPLE SSD AP0512Z',
    board_name: 'Mac-AF89B6D9451A490B',
    bios_version: '11881.81.4',
    releases: [
      { kernel: '24.3.0', os_pretty: 'macOS Sequoia 15.3.1' },
      { kernel: '23.6.0', os_pretty: 'macOS Sonoma 14.6.1' },
    ],
    host_slug: 'macbook-air',
  }),
  Object.freeze({
    model_id: 'Mac14,9',
    model_name: 'MacBook Pro (14-inch, 2023)',
    family: 'MacBook Pro',
    arch: 'arm64',
    cpu_model: 'Apple M2 Pro',
    cpu_cores: 10,
    memory_gb_options: [16, 32],
    root_disk: 'APPLE SSD AP0512Z',
    board_name: 'Mac-B4831CEBD52A0C4C',
    bios_version: '11881.81.4',
    releases: [
      { kernel: '24.3.0', os_pretty: 'macOS Sequoia 15.3.1' },
      { kernel: '24.4.0', os_pretty: 'macOS Sequoia 15.4' },
    ],
    host_slug: 'macbook-pro',
  }),
  Object.freeze({
    model_id: 'Mac14,10',
    model_name: 'MacBook Pro (16-inch, 2023)',
    family: 'MacBook Pro',
    arch: 'arm64',
    cpu_model: 'Apple M2 Pro',
    cpu_cores: 12,
    memory_gb_options: [32],
    root_disk: 'APPLE SSD AP1024Z',
    board_name: 'Mac-53FDB3D8DB8CA971',
    bios_version: '11881.81.4',
    releases: [
      { kernel: '24.3.0', os_pretty: 'macOS Sequoia 15.3.1' },
      { kernel: '24.4.0', os_pretty: 'macOS Sequoia 15.4' },
    ],
    host_slug: 'macbook-pro',
  }),
  Object.freeze({
    model_id: 'Mac14,3',
    model_name: 'Mac mini (2023)',
    family: 'Mac mini',
    arch: 'arm64',
    cpu_model: 'Apple M2',
    cpu_cores: 8,
    memory_gb_options: [16, 24],
    root_disk: 'APPLE SSD AP0512Z',
    board_name: 'Mac-2E6FAB96566FE58C',
    bios_version: '11881.81.4',
    releases: [
      { kernel: '24.3.0', os_pretty: 'macOS Sequoia 15.3.1' },
      { kernel: '23.6.0', os_pretty: 'macOS Sonoma 14.6.1' },
    ],
    host_slug: 'mac-mini',
  }),
  Object.freeze({
    model_id: 'Mac14,12',
    model_name: 'Mac mini (M2 Pro, 2023)',
    family: 'Mac mini',
    arch: 'arm64',
    cpu_model: 'Apple M2 Pro',
    cpu_cores: 10,
    memory_gb_options: [32],
    root_disk: 'APPLE SSD AP0512Z',
    board_name: 'Mac-BE088AF8C5EB4FA2',
    bios_version: '11881.81.4',
    releases: [
      { kernel: '24.3.0', os_pretty: 'macOS Sequoia 15.3.1' },
      { kernel: '24.4.0', os_pretty: 'macOS Sequoia 15.4' },
    ],
    host_slug: 'mac-mini',
  }),
  Object.freeze({
    model_id: 'Mac15,6',
    model_name: 'MacBook Pro (14-inch, Nov 2023)',
    family: 'MacBook Pro',
    arch: 'arm64',
    cpu_model: 'Apple M3 Pro',
    cpu_cores: 11,
    memory_gb_options: [18, 36],
    root_disk: 'APPLE SSD AP0512Z',
    board_name: 'Mac-4B682C642B45593E',
    bios_version: '11881.101.1',
    releases: [
      { kernel: '24.3.0', os_pretty: 'macOS Sequoia 15.3.1' },
      { kernel: '24.4.0', os_pretty: 'macOS Sequoia 15.4' },
    ],
    host_slug: 'macbook-pro',
  }),
  Object.freeze({
    model_id: 'Mac15,7',
    model_name: 'MacBook Pro (16-inch, Nov 2023)',
    family: 'MacBook Pro',
    arch: 'arm64',
    cpu_model: 'Apple M3 Pro',
    cpu_cores: 12,
    memory_gb_options: [18, 36],
    root_disk: 'APPLE SSD AP1024Z',
    board_name: 'Mac-7C00C82F94D5E3A1',
    bios_version: '11881.101.1',
    releases: [
      { kernel: '24.3.0', os_pretty: 'macOS Sequoia 15.3.1' },
      { kernel: '24.4.0', os_pretty: 'macOS Sequoia 15.4' },
    ],
    host_slug: 'macbook-pro',
  }),
  Object.freeze({
    model_id: 'Mac15,12',
    model_name: 'MacBook Air (13-inch, M3, 2024)',
    family: 'MacBook Air',
    arch: 'arm64',
    cpu_model: 'Apple M3',
    cpu_cores: 8,
    memory_gb_options: [16, 24],
    root_disk: 'APPLE SSD AP0512Z',
    board_name: 'Mac-827FAC58A8FDFA22',
    bios_version: '11881.101.1',
    releases: [
      { kernel: '24.4.0', os_pretty: 'macOS Sequoia 15.4' },
      { kernel: '24.3.0', os_pretty: 'macOS Sequoia 15.3.1' },
    ],
    host_slug: 'macbook-air',
  }),
  Object.freeze({
    model_id: 'Mac16,1',
    model_name: 'MacBook Pro (14-inch, Nov 2024)',
    family: 'MacBook Pro',
    arch: 'arm64',
    cpu_model: 'Apple M4',
    cpu_cores: 10,
    memory_gb_options: [16, 24],
    root_disk: 'APPLE SSD AP1024Z',
    board_name: 'Mac-F60DEB81FF30ACF6',
    bios_version: '11881.101.1',
    releases: [{ kernel: '24.4.0', os_pretty: 'macOS Sequoia 15.4' }],
    host_slug: 'macbook-pro',
  }),
  Object.freeze({
    model_id: 'Mac16,6',
    model_name: 'MacBook Pro (14-inch, M4 Pro, Nov 2024)',
    family: 'MacBook Pro',
    arch: 'arm64',
    cpu_model: 'Apple M4 Pro',
    cpu_cores: 12,
    memory_gb_options: [24, 48],
    root_disk: 'APPLE SSD AP1024Z',
    board_name: 'Mac-CC7F3D19B81A9C04',
    bios_version: '11881.101.1',
    releases: [{ kernel: '24.4.0', os_pretty: 'macOS Sequoia 15.4' }],
    host_slug: 'macbook-pro',
  }),
  Object.freeze({
    model_id: 'Mac16,10',
    model_name: 'Mac mini (2024)',
    family: 'Mac mini',
    arch: 'arm64',
    cpu_model: 'Apple M4',
    cpu_cores: 10,
    memory_gb_options: [16, 24],
    root_disk: 'APPLE SSD AP0512Z',
    board_name: 'Mac-3B09D3A1F84C2170',
    bios_version: '11881.101.1',
    releases: [{ kernel: '24.4.0', os_pretty: 'macOS Sequoia 15.4' }],
    host_slug: 'mac-mini',
  }),
  Object.freeze({
    model_id: 'Macmini8,1',
    model_name: 'Mac mini (2018)',
    family: 'Mac mini',
    arch: 'x64',
    cpu_model: 'Intel(R) Core(TM) i7-8700B CPU @ 3.20GHz',
    cpu_cores: 6,
    memory_gb_options: [16, 32],
    root_disk: 'APPLE SSD AP0512M',
    board_name: 'Mac-7BA5B2DFE22DDD8C',
    bios_version: '1968.140.7.0.0',
    model_codes: ['JYVX', 'JYW0', 'MMB6'],
    releases: [
      { kernel: '23.5.0', os_pretty: 'macOS Sonoma 14.5' },
      { kernel: '23.6.0', os_pretty: 'macOS Sonoma 14.6.1' },
    ],
    host_slug: 'mac-mini',
  }),
  Object.freeze({
    model_id: 'MacBookPro16,1',
    model_name: 'MacBook Pro (16-inch, 2019)',
    family: 'MacBook Pro',
    arch: 'x64',
    cpu_model: 'Intel(R) Core(TM) i7-9750H CPU @ 2.60GHz',
    cpu_cores: 6,
    memory_gb_options: [16, 32],
    root_disk: 'APPLE SSD AP0512N',
    board_name: 'Mac-E1008331FDC96864',
    bios_version: '2020.80.5.0.0',
    model_codes: ['MD6N', 'MD6R', 'MD6P'],
    releases: [
      { kernel: '23.6.0', os_pretty: 'macOS Sonoma 14.6.1' },
      { kernel: '24.3.0', os_pretty: 'macOS Sequoia 15.3.1' },
    ],
    host_slug: 'macbook-pro',
  }),
  Object.freeze({
    model_id: 'iMac20,1',
    model_name: 'iMac (Retina 5K, 27-inch, 2020)',
    family: 'iMac',
    arch: 'x64',
    cpu_model: 'Intel(R) Core(TM) i7-10700K CPU @ 3.80GHz',
    cpu_cores: 8,
    memory_gb_options: [32],
    root_disk: 'APPLE SSD AP0512N',
    board_name: 'Mac-CFF7D910A743CAAF',
    bios_version: '2020.80.5.0.0',
    model_codes: ['PN5T', 'PN5V', 'PN5W'],
    releases: [
      { kernel: '23.6.0', os_pretty: 'macOS Sonoma 14.6.1' },
      { kernel: '24.3.0', os_pretty: 'macOS Sequoia 15.3.1' },
    ],
    host_slug: 'imac',
  }),
  Object.freeze({
    model_id: 'MacPro7,1',
    model_name: 'Mac Pro (2019)',
    family: 'Mac Pro',
    arch: 'x64',
    cpu_model: 'Intel(R) Xeon(R) W-3235 CPU @ 3.30GHz',
    cpu_cores: 12,
    memory_gb_options: [32, 64],
    root_disk: 'APPLE SSD AP1024N',
    board_name: 'Mac-27AD2F918AE68F61',
    bios_version: '2020.80.5.0.0',
    model_codes: ['P7QM', 'P7QN', 'P7QP'],
    releases: [{ kernel: '24.3.0', os_pretty: 'macOS Sequoia 15.3.1' }],
    host_slug: 'mac-pro',
  }),
])

/** 19 real physical OEM DMI hardware profiles shared by Windows and Linux workstations/laptops. */
export const PC_DMI_CATALOG = Object.freeze([
  Object.freeze({
    manufacturer: 'Dell Inc.',
    product: 'OptiPlex SFF 7010',
    family: 'OptiPlex',
    board_name: '0P03K2',
    bios_version: '1.11.0',
    cpu_vendor: 'intel',
    cpu_model: '13th Gen Intel(R) Core(TM) i5-13500',
    cpu_cores: 14,
    memory_gb: 32,
    root_disk: 'PC801 NVMe SK hynix 512GB',
    gpu_model: 'Intel(R) UHD Graphics 770',
    oui: 'f8:b1:56',
    host_slug: 'optiplex',
  }),
  Object.freeze({
    manufacturer: 'Dell Inc.',
    product: 'Precision 3660',
    family: 'Precision',
    board_name: '0PR88G',
    bios_version: '2.12.1',
    cpu_vendor: 'intel',
    cpu_model: '13th Gen Intel(R) Core(TM) i7-13700K',
    cpu_cores: 16,
    memory_gb: 64,
    root_disk: 'PM9A1 NVMe Samsung 1024GB',
    gpu_model: 'NVIDIA GeForce RTX 4060',
    oui: 'd0:94:66',
    host_slug: 'precision',
  }),
  Object.freeze({
    manufacturer: 'Dell Inc.',
    product: 'Latitude 5430',
    family: 'Latitude',
    board_name: '0RF8G2',
    bios_version: '1.18.0',
    cpu_vendor: 'intel',
    cpu_model: '12th Gen Intel(R) Core(TM) i5-1245U',
    cpu_cores: 10,
    memory_gb: 16,
    root_disk: 'PC SN740 NVMe WD 512GB',
    gpu_model: 'Intel(R) Iris(R) Xe Graphics',
    oui: 'b8:ce:f6',
    host_slug: 'latitude',
  }),
  Object.freeze({
    manufacturer: 'Dell Inc.',
    product: 'Inspiron 16 5625',
    family: 'Inspiron',
    board_name: '0TGNR3',
    bios_version: '1.14.0',
    cpu_vendor: 'amd',
    cpu_model: 'AMD Ryzen 7 5825U with Radeon Graphics',
    cpu_cores: 8,
    memory_gb: 16,
    root_disk: 'BC711 NVMe SK hynix 512GB',
    gpu_model: 'AMD Radeon(TM) Graphics',
    oui: 'f8:b1:56',
    host_slug: 'inspiron',
  }),
  Object.freeze({
    manufacturer: 'Dell Inc.',
    product: 'XPS 15 9530',
    family: 'XPS',
    board_name: '0PHRDD',
    bios_version: '1.10.0',
    cpu_vendor: 'intel',
    cpu_model: '13th Gen Intel(R) Core(TM) i7-13700H',
    cpu_cores: 14,
    memory_gb: 32,
    root_disk: 'PM9A1 NVMe Samsung 1024GB',
    gpu_model: 'NVIDIA GeForce RTX 4060',
    oui: 'd0:94:66',
    host_slug: 'xps',
  }),
  Object.freeze({
    manufacturer: 'LENOVO',
    product: '21CF003WUS',
    version: 'ThinkPad T14 Gen 3',
    family: 'ThinkPad T14 Gen 3',
    board_name: '21CF003WUS',
    bios_version: 'R23ET71W (1.47 )',
    cpu_vendor: 'amd',
    cpu_model: 'AMD Ryzen 7 PRO 6850U with Radeon Graphics',
    cpu_cores: 8,
    memory_gb: 32,
    root_disk: 'SKHynix_HFS001TEJ9X101N',
    gpu_model: 'AMD Radeon(TM) 680M',
    oui: '98:fa:9b',
    host_slug: 'thinkpad',
  }),
  Object.freeze({
    manufacturer: 'LENOVO',
    product: '21CB000DUS',
    version: 'ThinkPad X1 Carbon Gen 10',
    family: 'ThinkPad X1 Carbon Gen 10',
    board_name: '21CB000DUS',
    bios_version: 'N3AET79W (1.44 )',
    cpu_vendor: 'intel',
    cpu_model: '12th Gen Intel(R) Core(TM) i7-1260P',
    cpu_cores: 12,
    memory_gb: 16,
    root_disk: 'SAMSUNG MZVL2512HCJQ-00BL7',
    gpu_model: 'Intel(R) Iris(R) Xe Graphics',
    oui: '6c:0b:84',
    host_slug: 'thinkpad',
  }),
  Object.freeze({
    manufacturer: 'LENOVO',
    product: '11TM001WUS',
    version: 'ThinkCentre M90t Gen 3',
    family: 'ThinkCentre M90t Gen 3',
    board_name: '330B',
    bios_version: 'M4CET48A',
    cpu_vendor: 'intel',
    cpu_model: '12th Gen Intel(R) Core(TM) i7-12700',
    cpu_cores: 12,
    memory_gb: 32,
    root_disk: 'WD PC SN810 1TB',
    gpu_model: 'Intel(R) UHD Graphics 770',
    oui: '00:50:b6',
    host_slug: 'thinkcentre',
  }),
  Object.freeze({
    manufacturer: 'LENOVO',
    product: '30FA001BUS',
    version: 'ThinkStation P360 Tiny',
    family: 'ThinkStation P360 Tiny',
    board_name: '3314',
    bios_version: 'M43KT45A',
    cpu_vendor: 'intel',
    cpu_model: '12th Gen Intel(R) Core(TM) i7-12700T',
    cpu_cores: 12,
    memory_gb: 64,
    root_disk: 'SAMSUNG MZVL21T0HCLR-00BL7',
    gpu_model: 'Intel(R) UHD Graphics 770',
    oui: '98:fa:9b',
    host_slug: 'thinkstation',
  }),
  Object.freeze({
    manufacturer: 'LENOVO',
    product: '21K9001JUS',
    version: 'ThinkPad P16s Gen 2',
    family: 'ThinkPad P16s Gen 2',
    board_name: '21K9001JUS',
    bios_version: 'R2FET55W (1.35 )',
    cpu_vendor: 'amd',
    cpu_model: 'AMD Ryzen 7 PRO 7840U w/ Radeon 780M Graphics',
    cpu_cores: 8,
    memory_gb: 32,
    root_disk: 'SAMSUNG MZVL21T0HCLR-00BL7',
    gpu_model: 'AMD Radeon(TM) 780M',
    oui: '6c:0b:84',
    host_slug: 'thinkpad',
  }),
  Object.freeze({
    manufacturer: 'HP',
    product: 'HP EliteBook 840 14 inch G9 Notebook PC',
    family: 'EliteBook',
    board_name: '896D',
    bios_version: 'U75 Ver. 01.11.00',
    cpu_vendor: 'intel',
    cpu_model: '12th Gen Intel(R) Core(TM) i5-1235U',
    cpu_cores: 10,
    memory_gb: 16,
    root_disk: 'WD PC SN810 512GB',
    gpu_model: 'Intel(R) Iris(R) Xe Graphics',
    oui: '3c:d9:2b',
    host_slug: 'elitebook',
  }),
  Object.freeze({
    manufacturer: 'HP',
    product: 'HP EliteBook 845 14 inch G9 Notebook PC',
    family: 'EliteBook',
    board_name: '8990',
    bios_version: 'U82 Ver. 01.09.00',
    cpu_vendor: 'amd',
    cpu_model: 'AMD Ryzen 7 PRO 6850U with Radeon Graphics',
    cpu_cores: 8,
    memory_gb: 32,
    root_disk: 'KXG80ZNV512G KIOXIA',
    gpu_model: 'AMD Radeon(TM) 680M',
    oui: '80:ce:62',
    host_slug: 'elitebook',
  }),
  Object.freeze({
    manufacturer: 'HP',
    product: 'HP Z2 Mini G9 Workstation Desktop PC',
    family: 'Z2 Mini',
    board_name: '895E',
    bios_version: 'U50 Ver. 02.07.00',
    cpu_vendor: 'intel',
    cpu_model: '13th Gen Intel(R) Core(TM) i7-13700',
    cpu_cores: 16,
    memory_gb: 64,
    root_disk: 'SAMSUNG MZVL21T0HCLR-00BH1',
    gpu_model: 'NVIDIA GeForce RTX 4060',
    oui: 'ec:b1:d7',
    host_slug: 'z2mini',
  }),
  Object.freeze({
    manufacturer: 'ASUSTeK COMPUTER INC.',
    product: 'ProArt B650-CREATOR',
    family: 'ProArt',
    board_name: 'ProArt B650-CREATOR',
    bios_version: '1904',
    cpu_vendor: 'amd',
    cpu_model: 'AMD Ryzen 9 7900X 12-Core Processor',
    cpu_cores: 12,
    memory_gb: 64,
    root_disk: 'Samsung SSD 990 PRO 2TB',
    gpu_model: 'NVIDIA GeForce RTX 4060',
    oui: '04:42:1a',
    host_slug: 'proart',
  }),
  Object.freeze({
    manufacturer: 'ASUSTeK COMPUTER INC.',
    product: 'MINIPC PN53',
    family: 'MINIPC',
    board_name: 'PN53',
    bios_version: '20700',
    cpu_vendor: 'amd',
    cpu_model: 'AMD Ryzen 7 7735HS with Radeon Graphics',
    cpu_cores: 8,
    memory_gb: 32,
    root_disk: 'CT1000P3PSSD8',
    gpu_model: 'AMD Radeon(TM) 680M',
    oui: '04:42:1a',
    host_slug: 'pn53',
  }),
  Object.freeze({
    manufacturer: 'Micro-Star International Co., Ltd.',
    product: 'PRO B660M-A DDR4 (MS-7D43)',
    family: 'PRO',
    board_name: 'PRO B660M-A DDR4 (MS-7D43)',
    bios_version: '1.E0',
    cpu_vendor: 'intel',
    cpu_model: '12th Gen Intel(R) Core(TM) i5-12400F',
    cpu_cores: 6,
    memory_gb: 32,
    root_disk: 'Samsung SSD 980 PRO 1TB',
    gpu_model: 'NVIDIA GeForce RTX 3060',
    oui: 'd8:bb:c1',
    host_slug: 'msipro',
  }),
  Object.freeze({
    manufacturer: 'Gigabyte Technology Co., Ltd.',
    product: 'B650 AORUS ELITE AX',
    family: 'AORUS',
    board_name: 'B650 AORUS ELITE AX',
    bios_version: 'F21',
    cpu_vendor: 'amd',
    cpu_model: 'AMD Ryzen 7 7700X 8-Core Processor',
    cpu_cores: 8,
    memory_gb: 32,
    root_disk: 'Samsung SSD 990 PRO 1TB',
    gpu_model: 'NVIDIA GeForce RTX 4060',
    oui: '74:56:3c',
    host_slug: 'aorus',
  }),
  Object.freeze({
    manufacturer: 'Intel(R) Client Systems',
    product: 'NUC13ANHi7',
    family: 'NUC',
    board_name: 'NUC13ANBi7',
    bios_version: 'ANRPL357.0029',
    cpu_vendor: 'intel',
    cpu_model: '13th Gen Intel(R) Core(TM) i7-1360P',
    cpu_cores: 12,
    memory_gb: 32,
    root_disk: 'SOLIDIGM SSDPFKKW010X7',
    gpu_model: 'Intel(R) Iris(R) Xe Graphics',
    oui: '48:21:0b',
    host_slug: 'nuc13',
  }),
  Object.freeze({
    manufacturer: 'Framework',
    product: 'Laptop 13 (AMD Ryzen 7040Series)',
    family: 'Laptop 13',
    board_name: 'FRANMDCP07',
    bios_version: '03.05',
    cpu_vendor: 'amd',
    cpu_model: 'AMD Ryzen 7 7840U w/ Radeon 780M Graphics',
    cpu_cores: 8,
    memory_gb: 32,
    root_disk: 'WD_BLACK SN770 1TB',
    gpu_model: 'AMD Radeon(TM) 780M',
    oui: 'a8:7e:ea',
    host_slug: 'framework',
  }),
])

/** Exact Native CC `win32` `os.version() + " " + os.release()` releases (never `Windows_NT`). */
export const WINDOWS_RELEASES = Object.freeze([
  Object.freeze({
    os_version: 'Windows 11 Pro 10.0.26100',
    os_pretty: 'Windows 11 Pro 24H2',
    display_version: '24H2',
    kernel_release: '10.0.26100',
  }),
  Object.freeze({
    os_version: 'Windows 11 Pro 10.0.22631',
    os_pretty: 'Windows 11 Pro 23H2',
    display_version: '23H2',
    kernel_release: '10.0.22631',
  }),
  Object.freeze({
    os_version: 'Windows 10 Pro 10.0.19045',
    os_pretty: 'Windows 10 Pro 22H2',
    display_version: '22H2',
    kernel_release: '10.0.19045',
  }),
])

/** 6 curated Linux desktop/workstation distributions and real kernels. */
export const LINUX_DISTROS = Object.freeze([
  Object.freeze({
    id: 'ubuntu',
    version_id: '24.04',
    os_pretty: 'Ubuntu 24.04.2 LTS',
    kernels: ['6.8.0-57-generic', '6.8.0-52-generic', '6.11.0-19-generic'],
    package_managers: 'apt,npm',
  }),
  Object.freeze({
    id: 'ubuntu',
    version_id: '22.04',
    os_pretty: 'Ubuntu 22.04.5 LTS',
    kernels: ['6.8.0-52-generic'],
    package_managers: 'apt,npm',
  }),
  Object.freeze({
    id: 'debian',
    version_id: '13',
    os_pretty: 'Debian GNU/Linux 13 (trixie)',
    kernels: ['6.12.21-amd64'],
    package_managers: 'apt,npm',
  }),
  Object.freeze({
    id: 'debian',
    version_id: '12',
    os_pretty: 'Debian GNU/Linux 12 (bookworm)',
    kernels: ['6.1.0-32-amd64', '6.1.0-31-amd64'],
    package_managers: 'apt,npm',
  }),
  Object.freeze({
    id: 'fedora',
    version_id: '41',
    os_pretty: 'Fedora Linux 41 (Workstation Edition)',
    kernels: ['6.11.10-300.fc41.x86_64', '6.11.8-300.fc41.x86_64'],
    package_managers: 'dnf,npm',
  }),
  Object.freeze({
    id: 'arch',
    version_id: '',
    os_pretty: 'Arch Linux',
    kernels: ['6.12.10-arch1-1', '6.13.1-arch1-1'],
    package_managers: 'pacman,npm',
  }),
])

/** 64 × 64 realistic human first/last names (4,096 combinations, zero reserved/batch prefixes). */
const FIRST_NAMES = Object.freeze([
  'Alex',
  'Evan',
  'Liam',
  'Noah',
  'Maya',
  'Claire',
  'Ethan',
  'Lucas',
  'Owen',
  'Caleb',
  'Nathan',
  'Ryan',
  'Jack',
  'henry',
  'Leo',
  'julian',
  'Isaac',
  'Miles',
  'Nolan',
  'Colin',
  'gavin',
  'grant',
  'Ian',
  'Sean',
  'Adam',
  'Aaron',
  'Eric',
  'Kevin',
  'Brian',
  'Jason',
  'Justin',
  'Brandon',
  'Elena',
  'Chloe',
  'Zoe',
  'Nora',
  'Hannah',
  'Grace',
  'Lily',
  'Leah',
  'Hazel',
  'iris',
  'Audrey',
  'Alice',
  'Ruby',
  'Eva',
  'Naomi',
  'eliza',
  'Tessa',
  'Nina',
  'vera',
  'Clara',
  'julia',
  'rachel',
  'sarah',
  'lauren',
  'megan',
  'emma',
  'olivia',
  'sophia',
  'ava',
  'mia',
  'logan',
  'mason',
])

const LAST_NAMES = Object.freeze([
  'Chen',
  'Patel',
  'Kim',
  'Nguyen',
  'Park',
  'Lin',
  'Wu',
  'Shah',
  'Miller',
  'Davis',
  'Wilson',
  'Moore',
  'Taylor',
  'Thomas',
  'White',
  'Harris',
  'Martin',
  'Clark',
  'Lewis',
  'Walker',
  'Hall',
  'Young',
  'Allen',
  'Wright',
  'Scott',
  'Adams',
  'Baker',
  'Nelson',
  'Carter',
  'Mitchell',
  'Turner',
  'Phillips',
  'Campbell',
  'Parker',
  'Evans',
  'Edwards',
  'Collins',
  'Stewart',
  'Morris',
  'Reed',
  'Cook',
  'Morgan',
  'Bell',
  'Murphy',
  'Bailey',
  'Rivera',
  'Cooper',
  'Cox',
  'Howard',
  'Ward',
  'Brooks',
  'Bennett',
  'Gray',
  'Hayes',
  'Myers',
  'Ford',
  'Foster',
  'Graham',
  'Wallace',
  'Cole',
  'West',
  'Ellis',
  'Harper',
  'porter',
])

const SECRET_SEED_KEYS = Object.freeze(['tool_id_seed', 'session_id_seed', 'cwd_seed', 'account_key'])

function titleCaseWord(word) {
  const clean = String(word || '')
    .trim()
    .replace(/[^a-zA-Z]/g, '')
  if (!clean) return 'Alex'
  return clean[0].toUpperCase() + clean.slice(1).toLowerCase()
}

function normalizeEmail(raw) {
  const s = String(raw ?? '')
    .trim()
    .toLowerCase()
  return s.includes('@') ? s : ''
}

function normalizeAccountUuid(raw) {
  return String(raw ?? '')
    .trim()
    .toLowerCase()
}

function normalizeOsFamily(raw) {
  const s = String(raw ?? '')
    .trim()
    .toLowerCase()
  if (s === 'darwin' || s === 'macos' || s === 'mac') return 'darwin'
  if (s === 'win32' || s === 'windows' || s === 'win') return 'win32'
  if (s === 'linux') return 'linux'
  return ''
}

function hmacBuf(key, label) {
  return crypto.createHmac('sha256', key).update(label).digest()
}

function hmacHex(key, label) {
  return hmacBuf(key, label).toString('hex')
}

function pickFromBuffer(buf, offset, list) {
  const n = buf.readUInt32BE(offset % (buf.length - 3))
  return list[n % list.length]
}

function formatDeterministicUuidV4(buf) {
  const bytes = Buffer.from(buf.subarray(0, 16))
  bytes[6] = (bytes[6] & 0x0f) | 0x40
  bytes[8] = (bytes[8] & 0x3f) | 0x80
  const hex = bytes.toString('hex')
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20, 32)}`
}

function formatMacFromOui(oui, buf, offset = 0) {
  const b1 = buf[offset % buf.length].toString(16).padStart(2, '0')
  const b2 = buf[(offset + 1) % buf.length].toString(16).padStart(2, '0')
  const b3 = buf[(offset + 2) % buf.length].toString(16).padStart(2, '0')
  return `${String(oui).toLowerCase()}:${b1}:${b2}:${b3}`
}

function deriveAppleSerial(hw, buf) {
  if (hw.arch === 'x64') {
    const plant = pickFromBuffer(buf, 0, INTEL_MAC_PLANTS)
    const yw = `${APPLE_SERIAL_CHARS[buf[4] % APPLE_SERIAL_CHARS.length]}${APPLE_SERIAL_CHARS[buf[5] % APPLE_SERIAL_CHARS.length]}`
    const uniq = `${APPLE_SERIAL_CHARS[buf[6] % APPLE_SERIAL_CHARS.length]}${APPLE_SERIAL_CHARS[buf[7] % APPLE_SERIAL_CHARS.length]}${APPLE_SERIAL_CHARS[buf[8] % APPLE_SERIAL_CHARS.length]}`
    const modelCode = pickFromBuffer(buf, 12, hw.model_codes || ['MD6N'])
    return `${plant}${yw}${uniq}${modelCode}`
  }
  let out = ''
  for (let i = 0; i < 10; i++) {
    out += APPLE_SERIAL_CHARS[buf[i] % APPLE_SERIAL_CHARS.length]
  }
  return out
}

function derivePcSerial(buf) {
  const chars = 'ABCDEFGHJKLMNPQRSTUVWXYZ23456789'
  let out = ''
  for (let i = 0; i < 8; i++) {
    out += chars[buf[i] % chars.length]
  }
  return out
}

function derivePersonaFromRootKey(rootKey) {
  const buf = hmacBuf(rootKey, 'persona-identity-v1')
  const first = titleCaseWord(FIRST_NAMES[buf.readUInt16BE(0) % FIRST_NAMES.length])
  const last = titleCaseWord(LAST_NAMES[buf.readUInt16BE(2) % LAST_NAMES.length])
  const firstLower = first.toLowerCase()
  const lastLower = last.toLowerCase()

  let username = `${firstLower}${lastLower}`.slice(0, 14)
  if (username.length < 3 || DISALLOWED_PERSONA_USERNAMES.has(username)) {
    username = `${firstLower}${lastLower.slice(0, 4)}${(buf[4] % 89) + 10}`.slice(0, 15)
  }

  const suffix = ((buf.readUInt16BE(6) % 900) + 100).toString(10)
  const handle = `${firstLower}-${lastLower}-${suffix}`
  return {
    firstLower,
    lastLower,
    username,
    fullName: `${first} ${last}`,
    handle,
    noreplyEmail: `${handle}@users.noreply.github.com`,
  }
}

function deriveHostname(osFamily, persona, hwSlug, buf) {
  if (osFamily === 'darwin') {
    const raw = `${persona.firstLower}s-${hwSlug}`.toLowerCase().replace(/[^a-z0-9-]/g, '-')
    const hostname = HOSTNAME_RE.test(raw) ? raw : `${persona.firstLower}-mac`
    const displayTitle = `${titleCaseWord(persona.firstLower)}s-${hwSlug
      .split('-')
      .map((w) => (w === 'imac' ? 'iMac' : titleCaseWord(w)))
      .join('-')}.local`
    return { hostname, display_hostname: displayTitle }
  }
  if (osFamily === 'win32') {
    const chars = '0123456789abcdefghijklmnopqrstuvwxyz'
    let tag = ''
    for (let i = 0; i < 7; i++) tag += chars[buf[i] % chars.length]
    return {
      hostname: `desktop-${tag}`,
      display_hostname: `DESKTOP-${tag.toUpperCase()}`,
    }
  }
  const tag = buf.subarray(0, 2).toString('hex')
  const candidate = `${persona.firstLower}-${hwSlug}-${tag}`.slice(0, 32).replace(/-+$/g, '')
  const hostname = HOSTNAME_RE.test(candidate) ? candidate : `workstation-${tag}`
  return { hostname, display_hostname: hostname }
}

function javaHash(s) {
  let h = 0
  for (let i = 0; i < s.length; i++) {
    h = ((h << 5) - h + s.charCodeAt(i)) | 0
  }
  return h
}

/**
 * Exact Native Claude Code `2.1.321` `kI(projectPath)` slug encoding:
 * every non-ASCII-alphanumeric character maps 1:1 to `-` without collapsing `--`
 * or prepending `-` to Windows drive letters (`C:\Users\u` -> `C--Users-u`).
 */
export function nativeCcProjectSlug(projectPath) {
  const raw = String(projectPath ?? '')
  const normalized = raw.replace(/[^a-zA-Z0-9]/g, '-')
  return normalized.length <= 200 ? normalized : `${normalized.slice(0, 200)}-${Math.abs(javaHash(raw)).toString(36)}`
}

function computeRootKey({ accountUuid, email, reseedNonce = '', fallbackSeed = '', pepper, db, settingsRepo }) {
  const resolvedPepper = resolveMachineProfilePepper({ pepper, db, settingsRepo })
  const cleanUuid = normalizeAccountUuid(accountUuid)
  const cleanEmail = normalizeEmail(email)
  const cleanNonce = String(reseedNonce ?? '').trim()
  const hasAccount = Boolean(cleanUuid || cleanEmail)
  const material = hasAccount
    ? `${cleanUuid}|${cleanEmail}|${cleanNonce}`
    : `ephemeral|${String(fallbackSeed || 'unassigned-slot').trim()}|${cleanNonce}`
  const rootKey = hmacBuf(resolvedPepper, material)
  const accountKey = hmacHex(rootKey, 'account-key-v1')
  return {
    rootKey,
    accountKey,
    ephemeral: !hasAccount,
    reseedNonce: cleanNonce,
  }
}

/**
 * Derive a complete 3-OS physical slot machine profile deterministically from
 * account identity (`accountUuid` / `email`), with zero cross-account correlation.
 */
export function deriveSlotMachineProfile(input = {}) {
  const accountUuid = input.accountUuid ?? input.account_uuid ?? ''
  const email = input.email ?? ''
  const reseedNonce = input.reseedNonce ?? input.reseed_nonce ?? ''
  const fallbackSeed = input.fallbackSeed ?? input.fallback_seed ?? input.vmId ?? input.vm_id ?? ''
  const { rootKey, accountKey, ephemeral } = computeRootKey({
    accountUuid,
    email,
    reseedNonce,
    fallbackSeed,
    pepper: input.pepper,
    db: input.db,
    settingsRepo: input.settingsRepo,
  })

  const osBuf = hmacBuf(rootKey, 'os-family-select-v1')
  const explicitOs = normalizeOsFamily(input.osFamily ?? input.os_family)
  const os_family =
    explicitOs ||
    (is3OsDistributionOptInEnabled(input) ? OS_FAMILIES[osBuf.readUInt32BE(0) % OS_FAMILIES.length] : 'linux')

  const persona = derivePersonaFromRootKey(rootKey)
  const hwBuf = hmacBuf(rootKey, 'hardware-select-v1')
  const serialBuf = hmacBuf(rootKey, 'hardware-serial-v1')
  const macBuf = hmacBuf(rootKey, 'network-mac-v1')
  const uuidBuf = hmacBuf(rootKey, 'smbios-uuid-v1')
  const envBuf = hmacBuf(rootKey, 'runtime-env-v1')

  const device_id = hmacHex(rootKey, 'device-id-user-id-v1')
  const machine_id = hmacHex(rootKey, 'machine-id-v1')
  const guest_machine_id = hmacHex(rootKey, 'guest-machine-id-v1').slice(0, 32)
  const cwd_seed = hmacHex(rootKey, 'cwd-mapper-seed-v1')
  const tool_id_seed = hmacHex(rootKey, 'tool-id-feistel-seed-v1')
  const session_id_seed = hmacHex(rootKey, 'session-id-seed-v1')
  const feistel_seed = hmacHex(rootKey, 'git-commit-feistel-seed-v1')

  const timezone = validTimezone(input.timezoneHint ?? input.timezone) || pickFromBuffer(envBuf, 0, US_TIMEZONES)
  const locale = toPosixLocale(input.locale) || STANDARD_LOCALE
  const hardware_uuid = formatDeterministicUuidV4(uuidBuf)
  const observed_at = String(input.observedAt || input.now || '2026-11-09T15:53:28.000Z')

  let platform = 'linux'
  let platform_raw = 'linux'
  let deployment_environment = 'unknown-linux'
  let arch = 'x64'
  let stainless_os = 'Linux'
  let stainless_arch = 'x64'
  let os_id = 'ubuntu'
  let os_pretty = 'Ubuntu 24.04.2 LTS'
  let os_version = 'Linux 6.8.0-57-generic'
  let kernel_release = '6.8.0-57-generic'
  let linux_distro_id = ''
  let linux_distro_version = ''
  let linux_kernel = ''
  let shell = 'bash'
  let terminal = 'xterm-256color'
  let package_managers = 'apt,npm'
  let runtimes = 'node,python3'
  let path_sep = '/'
  let machine_home = `/home/${persona.username}`
  let ls_group = persona.username
  let hostnamePair = { hostname: `${persona.firstLower}-ws`, display_hostname: `${persona.firstLower}-ws` }
  let hardware = null

  if (os_family === 'darwin') {
    const hw = pickFromBuffer(hwBuf, 0, DARWIN_HARDWARE_CATALOG)
    const rel = pickFromBuffer(hwBuf, 4, hw.releases)
    const memGb = pickFromBuffer(hwBuf, 8, hw.memory_gb_options)
    const oui = pickFromBuffer(macBuf, 0, APPLE_OUIS)
    const mac = formatMacFromOui(oui, macBuf, 4)
    const serial = deriveAppleSerial(hw, serialBuf)

    platform = 'macos'
    platform_raw = 'darwin'
    deployment_environment = 'unknown-darwin'
    arch = hw.arch
    stainless_os = 'MacOS'
    stainless_arch = hw.arch
    os_id = 'macos'
    os_pretty = rel.os_pretty
    kernel_release = rel.kernel
    os_version = `Darwin ${rel.kernel}`
    shell = 'zsh'
    terminal = pickFromBuffer(envBuf, 4, DARWIN_TERMINALS)
    package_managers = envBuf[8] % 2 === 0 ? 'homebrew,npm' : 'homebrew,npm,pnpm'
    runtimes = 'node,python3'
    path_sep = '/'
    machine_home = `/Users/${persona.username}`
    ls_group = 'staff'
    hostnamePair = deriveHostname('darwin', persona, hw.host_slug, envBuf)

    hardware = {
      observed_at,
      model_id: hw.model_id,
      model_name: hw.model_name,
      manufacturer: 'Apple Inc.',
      cpu_model: hw.cpu_model,
      cpu_cores: hw.cpu_cores,
      memory_gb: memGb,
      memory_bytes: memGb * 1024 ** 3,
      root_disk: hw.root_disk,
      gpu_model: hw.arch === 'arm64' ? `${hw.cpu_model} GPU` : 'AMD Radeon Pro 5300M',
      mac,
      board_name: hw.board_name,
      bios_version: hw.bios_version,
      serial,
      hardware_uuid,
      machine_id: guest_machine_id,
      shell,
      package_managers,
      runtimes,
      dmi: {
        manufacturer: 'Apple Inc.',
        product: hw.model_id,
        version: hw.model_name,
        family: hw.family,
        serial,
        uuid: hardware_uuid,
      },
    }
  } else if (os_family === 'win32') {
    const hw = pickFromBuffer(hwBuf, 0, PC_DMI_CATALOG)
    const rel = pickFromBuffer(hwBuf, 4, WINDOWS_RELEASES)
    const mac = formatMacFromOui(hw.oui, macBuf, 4)
    const serial = derivePcSerial(serialBuf)

    platform = 'windows'
    platform_raw = 'win32'
    deployment_environment = 'unknown-win32'
    arch = 'x64'
    stainless_os = 'Windows'
    stainless_arch = 'x64'
    os_id = 'windows'
    os_pretty = rel.os_pretty
    kernel_release = rel.kernel_release
    os_version = rel.os_version
    shell = 'bash'
    terminal = pickFromBuffer(envBuf, 4, WIN32_TERMINALS)
    package_managers = envBuf[8] % 2 === 0 ? 'winget,npm' : 'npm,pnpm'
    runtimes = 'node,python'
    path_sep = '\\'
    machine_home = `C:\\Users\\${persona.username}`
    ls_group = persona.username
    hostnamePair = deriveHostname('win32', persona, hw.host_slug, envBuf)

    hardware = {
      observed_at,
      model_id: hw.product,
      model_name: hw.version || hw.product,
      manufacturer: hw.manufacturer,
      cpu_model: hw.cpu_model,
      cpu_cores: hw.cpu_cores,
      memory_gb: hw.memory_gb,
      memory_bytes: hw.memory_gb * 1024 ** 3,
      root_disk: hw.root_disk,
      gpu_model: hw.gpu_model,
      mac,
      board_name: hw.board_name,
      bios_version: hw.bios_version,
      serial,
      hardware_uuid,
      machine_id: guest_machine_id,
      shell,
      package_managers,
      runtimes,
      dmi: {
        manufacturer: hw.manufacturer,
        product: hw.product,
        version: hw.version || hw.bios_version,
        family: hw.family,
        serial,
        uuid: hardware_uuid,
      },
    }
  } else {
    const hw = pickFromBuffer(hwBuf, 0, PC_DMI_CATALOG)
    const distro = pickFromBuffer(hwBuf, 4, LINUX_DISTROS)
    const kernel = pickFromBuffer(hwBuf, 8, distro.kernels)
    const mac = formatMacFromOui(hw.oui, macBuf, 4)
    const serial = derivePcSerial(serialBuf)

    platform = 'linux'
    platform_raw = 'linux'
    deployment_environment = 'unknown-linux'
    arch = 'x64'
    stainless_os = 'Linux'
    stainless_arch = 'x64'
    os_id = distro.id
    os_pretty = distro.os_pretty
    kernel_release = kernel
    os_version = `Linux ${kernel}`
    linux_distro_id = distro.id
    linux_distro_version = distro.version_id
    linux_kernel = kernel
    shell = 'bash'
    terminal = pickFromBuffer(envBuf, 4, LINUX_TERMINALS)
    package_managers = distro.package_managers
    runtimes = 'node,python3'
    path_sep = '/'
    machine_home = `/home/${persona.username}`
    ls_group = persona.username
    hostnamePair = deriveHostname('linux', persona, hw.host_slug, envBuf)

    hardware = {
      observed_at,
      model_id: hw.product,
      model_name: hw.version || hw.product,
      manufacturer: hw.manufacturer,
      cpu_model: hw.cpu_model,
      cpu_cores: hw.cpu_cores,
      memory_gb: hw.memory_gb,
      memory_bytes: hw.memory_gb * 1024 ** 3,
      root_disk: hw.root_disk,
      gpu_model: hw.gpu_model,
      mac,
      board_name: hw.board_name,
      bios_version: hw.bios_version,
      serial,
      hardware_uuid,
      machine_id: guest_machine_id,
      shell,
      package_managers,
      runtimes,
      dmi: {
        manufacturer: hw.manufacturer,
        product: hw.product,
        version: hw.version || hw.bios_version,
        family: hw.family,
        serial,
        uuid: hardware_uuid,
      },
    }
  }

  const claude_config_dir = `${machine_home}${path_sep}.claude`
  const work_root = `${machine_home}${path_sep}work`

  return {
    schema: SLOT_MACHINE_PROFILE_SCHEMA,
    ephemeral,
    account_key: accountKey,
    reseed_nonce: String(reseedNonce ?? '').trim(),
    os_family,
    platform,
    platform_raw,
    deployment_environment,
    arch,
    stainless_os,
    stainless_arch,
    os_id,
    os_pretty,
    os_version,
    kernel_release,
    ...(os_family === 'linux'
      ? {
          linux_distro_id,
          linux_distro_version,
          linux_kernel,
        }
      : {}),
    node_version: 'v26.12.1',
    shell,
    terminal,
    package_managers,
    runtimes,
    username: persona.username,
    ls_owner: persona.username,
    ls_group,
    path_sep,
    machine_home,
    claude_config_dir,
    work_root,
    hostname: hostnamePair.hostname,
    display_hostname: hostnamePair.display_hostname,
    device_id,
    machine_id,
    guest_machine_id,
    timezone,
    locale,
    cwd_seed,
    tool_id_seed,
    session_id_seed,
    git_persona: {
      name: persona.fullName,
      email: persona.noreplyEmail,
      handle: persona.handle,
      feistel_seed,
    },
    hardware,
  }
}

/**
 * Strip internal HMAC/Feistel seeds and account binding tags before writing
 * `machineProfile` to `credentials.json`, `run/kernel.json`, or public APIs.
 */
export function toPublicSlotMachineProfile(profile) {
  if (!profile || typeof profile !== 'object') return null
  const out = {}
  for (const [key, value] of Object.entries(profile)) {
    if (SECRET_SEED_KEYS.includes(key)) continue
    if (profile.os_family !== 'linux' && key.startsWith('linux_')) continue
    if (key === 'git_persona' && value && typeof value === 'object') {
      const { feistel_seed: _feistel, ...publicPersona } = value
      out.git_persona = { ...publicPersona }
      continue
    }
    if (key === 'hardware' && value && typeof value === 'object') {
      out.hardware = {
        ...value,
        ...(value.dmi && typeof value.dmi === 'object' ? { dmi: { ...value.dmi } } : {}),
      }
      continue
    }
    out[key] = value
  }
  return out
}

/**
 * Project a 3-OS `profile` onto `vm.fingerprint` WITHOUT ever overwriting
 * `existingFingerprint.username` (which controls Docker/KVM Linux `/home/kincli`
 * mount resolution in `slotHome(vm)`).
 */
export function projectProfileToVmFingerprint(profile, existingFingerprint = {}) {
  const prev = existingFingerprint && typeof existingFingerprint === 'object' ? existingFingerprint : {}
  if (!profile || typeof profile !== 'object') return { ...prev }

  const prevGuestMachineId = String(prev.guest_machine_id || '').trim() || null
  const prevHardware = prev.hardware && typeof prev.hardware === 'object' ? prev.hardware : {}
  const profileHardware = profile.hardware && typeof profile.hardware === 'object' ? profile.hardware : {}
  const mergedHardware = {
    ...prevHardware,
    ...profileHardware,
    ...(typeof prevHardware.mac === 'string' && prevHardware.mac.trim() ? { mac: prevHardware.mac.trim() } : {}),
  }

  const next = {
    ...prev,
    persona_username: profile.username,
    machine_home: profile.machine_home,
    os_family: profile.os_family,
    platform: profile.platform,
    platform_raw: profile.platform_raw,
    os_id: profile.os_id,
    os_pretty: profile.os_pretty,
    os_version: profile.os_version,
    kernel_release: profile.kernel_release,
    guest_kernel_release: profile.kernel_release,
    arch: profile.arch,
    stainless_os: profile.stainless_os,
    stainless_arch: profile.stainless_arch,
    hostname: profile.hostname,
    display_hostname: profile.display_hostname,
    device_id: profile.device_id,
    machine_id: profile.machine_id,
    guest_machine_id: prevGuestMachineId || profile.guest_machine_id || null,
    timezone: profile.timezone,
    locale: profile.locale,
    shell: profile.shell,
    terminal: profile.terminal,
    package_managers: profile.package_managers,
    runtimes: profile.runtimes,
    hardware: mergedHardware,
  }

  if (profile.os_family === 'linux') {
    next.linux_kernel = profile.linux_kernel || profile.kernel_release
  } else {
    delete next.linux_kernel
  }

  if (Object.hasOwn(prev, 'username')) {
    next.username = prev.username
  } else {
    delete next.username
  }

  return next
}

/**
 * Build 1P telemetry `identity` block strictly following Native CC `2.1.321`
 * 3-OS wire rules (omitting `linux_*` keys whenever `os_family !== 'linux'`).
 */
export function buildTelemetryIdentityFromProfile(profile) {
  if (!profile || typeof profile !== 'object') return {}
  const osFamily = normalizeOsFamily(profile.os_family || profile.platform_raw) || 'linux'
  const platform = osFamily === 'darwin' ? 'macos' : osFamily === 'win32' ? 'windows' : 'linux'
  const platform_raw = osFamily
  const deployment_environment =
    osFamily === 'darwin' ? 'unknown-darwin' : osFamily === 'win32' ? 'unknown-win32' : 'unknown-linux'

  const identity = {
    device_id: profile.device_id || '',
    user_id: profile.device_id || '',
    platform,
    platform_raw,
    deployment_environment,
    arch: profile.arch || profile.stainless_arch || 'x64',
    node_version: profile.node_version || 'v26.12.1',
    is_running_with_bun: true,
    shell: profile.shell || (osFamily === 'darwin' ? 'zsh' : 'bash'),
    terminal: profile.terminal || 'unknown',
    package_managers: profile.package_managers || '',
    runtimes: profile.runtimes || 'node',
  }

  if (osFamily === 'linux') {
    if (profile.linux_distro_id) identity.linux_distro_id = profile.linux_distro_id
    if (profile.linux_distro_version) identity.linux_distro_version = profile.linux_distro_version
    if (profile.linux_kernel || profile.kernel_release) {
      identity.linux_kernel = profile.linux_kernel || profile.kernel_release
    }
  }

  return identity
}

function isCompleteProfile(profile) {
  return Boolean(
    profile &&
      typeof profile === 'object' &&
      profile.schema === SLOT_MACHINE_PROFILE_SCHEMA &&
      OS_FAMILIES.includes(profile.os_family) &&
      DEVICE_ID_RE.test(String(profile.device_id || '')) &&
      typeof profile.machine_home === 'string' &&
      profile.machine_home.length > 0 &&
      typeof profile.tool_id_seed === 'string' &&
      profile.tool_id_seed.length === 64 &&
      typeof profile.session_id_seed === 'string' &&
      profile.session_id_seed.length === 64 &&
      typeof profile.cwd_seed === 'string' &&
      profile.cwd_seed.length === 64 &&
      typeof profile.git_persona?.feistel_seed === 'string' &&
      profile.git_persona.feistel_seed.length === 64,
  )
}

/**
 * Ensure `vm.machine_profile` and `vm.fingerprint` are deterministically bound
 * to the slot's current account (`accountHints` or `vm.oauth`), re-deriving
 * immediately on account change, ephemeral promotion, or `options.forceReseed`.
 */
export function ensureVmSlotMachineProfile(vm, accountHints = {}, options = {}) {
  const targetVm = vm && typeof vm === 'object' ? vm : {}
  const hints = accountHints && typeof accountHints === 'object' ? accountHints : {}
  const opts = options && typeof options === 'object' ? options : {}

  // Never lazily migrate/overwrite a pre-existing legacy slot's device_id or Linux
  // fingerprint unless explicitly opted in (new slot, explicit opt-in, or forceReseed).
  if (!shouldEnable3OsMachineProfile(targetVm, opts)) {
    return { profile: null, changed: false, accountChanged: false, legacyPreserved: true }
  }

  const existing = targetVm.machine_profile
  const hintUuid = normalizeAccountUuid(
    hints.accountUuid ?? hints.account_uuid ?? targetVm.account_uuid ?? targetVm.oauth?.account_uuid,
  )
  const hintEmail = normalizeEmail(hints.email ?? targetVm.email ?? targetVm.oauth?.email)
  const hasRealAccount = Boolean(hintUuid || hintEmail)

  const explicitNonce = opts.reseedNonce ?? opts.reseed_nonce ?? hints.reseedNonce ?? hints.reseed_nonce
  const vmNonce =
    typeof targetVm.profile_reseed_nonce === 'string' && targetVm.profile_reseed_nonce.trim()
      ? targetVm.profile_reseed_nonce.trim()
      : ''
  let nextNonce =
    explicitNonce !== undefined ? String(explicitNonce).trim() : String(existing?.reseed_nonce ?? vmNonce ?? '')
  if (opts.forceReseed && explicitNonce === undefined) {
    const prevNum = Number.parseInt(nextNonce || '0', 10)
    nextNonce = Number.isFinite(prevNum) ? String(prevNum + 1) : `${nextNonce}-r1`
  }

  const fallbackSeed = String(opts.fallbackSeed ?? hints.fallbackSeed ?? targetVm.id ?? targetVm.vmId ?? 'slot-default')
  const expected = computeRootKey({
    accountUuid: hintUuid,
    email: hintEmail,
    reseedNonce: nextNonce,
    fallbackSeed,
    pepper: opts.pepper,
    db: opts.db,
    settingsRepo: opts.settingsRepo,
  })

  const complete = isCompleteProfile(existing)
  const explicitOs = normalizeOsFamily(opts.osFamily ?? opts.os_family ?? hints.osFamily ?? hints.os_family)

  // Fast O(1) reuse on hot request path when profile is already complete and bound
  if (
    complete &&
    !opts.forceReseed &&
    !explicitOs &&
    (!hasRealAccount || (!existing.ephemeral && existing.account_key === expected.accountKey))
  ) {
    const tzOverride = validTimezone(hints.timezoneHint ?? hints.timezone)
    let changed = false
    let profile = existing
    if (tzOverride && tzOverride !== existing.timezone) {
      profile = { ...existing, timezone: tzOverride }
      targetVm.machine_profile = profile
      changed = true
    }
    if (changed || targetVm.fingerprint?.persona_username !== profile.username) {
      targetVm.fingerprint = projectProfileToVmFingerprint(profile, targetVm.fingerprint)
    }
    return { profile, changed, accountChanged: false }
  }

  const accountChanged = Boolean(
    existing &&
      typeof existing === 'object' &&
      existing.account_key &&
      !existing.ephemeral &&
      hasRealAccount &&
      existing.account_key !== expected.accountKey,
  )

  const preservedOs =
    explicitOs ||
    (!opts.forceReseed && !accountChanged && existing && !existing.ephemeral
      ? normalizeOsFamily(existing.os_family)
      : '')

  const profile = deriveSlotMachineProfile({
    accountUuid: hintUuid,
    email: hintEmail,
    reseedNonce: nextNonce,
    fallbackSeed,
    osFamily: preservedOs || undefined,
    enable3Os:
      opts.enable3Os ??
      opts.enable_3os ??
      opts.optIn ??
      (targetVm.machine_profile_mode === '3os' || hints.enable3Os === true || undefined),
    capabilities: opts.capabilities ?? hints.capabilities ?? targetVm.capabilities,
    workerStatus: opts.workerStatus ?? hints.workerStatus,
    timezoneHint: hints.timezoneHint ?? hints.timezone ?? targetVm.timezone ?? existing?.timezone,
    locale: hints.locale ?? targetVm.locale ?? existing?.locale,
    pepper: opts.pepper,
    db: opts.db,
    settingsRepo: opts.settingsRepo,
    now: opts.now,
  })

  targetVm.machine_profile = profile
  targetVm.fingerprint = projectProfileToVmFingerprint(profile, targetVm.fingerprint)

  return {
    profile,
    changed: true,
    accountChanged,
  }
}

function cloneSafeProfileValue(value, depth = 0) {
  if (depth > 8) return undefined
  if (value === null || typeof value === 'string' || typeof value === 'number' || typeof value === 'boolean') {
    return value
  }
  if (Array.isArray(value)) {
    return value.map((item) => cloneSafeProfileValue(item, depth + 1)).filter((item) => item !== undefined)
  }
  if (typeof value === 'object') {
    const out = {}
    for (const [key, val] of Object.entries(value)) {
      if (key === '__proto__' || key === 'constructor' || key === 'prototype') continue
      const cloned = cloneSafeProfileValue(val, depth + 1)
      if (cloned !== undefined) out[key] = cloned
    }
    return out
  }
  return undefined
}

/**
 * Clone `vm.machine_profile` for portable stateless export, stripping the
 * host-pepper-bound `account_key` so another host re-binds it cleanly on import.
 */
export function exportPortableSlotMachineProfile(profile) {
  if (!profile || typeof profile !== 'object' || Array.isArray(profile)) return null
  const cloned = cloneSafeProfileValue(profile)
  if (!cloned || typeof cloned !== 'object') return null
  delete cloned.account_key
  if (cloned.os_family !== 'linux') {
    for (const key of Object.keys(cloned)) {
      if (key.startsWith('linux_')) delete cloned[key]
    }
  }
  return cloned
}

function optionalHex64(value) {
  if (value == null || value === '') return { present: false, valid: true, value: '' }
  if (typeof value !== 'string') return { present: true, valid: false, value: '' }
  const clean = value.trim().toLowerCase()
  if (!DEVICE_ID_RE.test(clean)) return { present: true, valid: false, value: '' }
  return { present: true, valid: true, value: clean }
}

/**
 * Restore an imported portable (or public-only) 3-OS slot machine profile,
 * preserving all hardware/OS/device/persona/seed values verbatim while
 * re-binding `account_key` to the target host's `slot_machine_profile_pepper`.
 * Returns `null` when required structural invariants fail.
 */
export function restoreSlotMachineProfile(imported, accountHints = {}, options = {}) {
  if (!imported || typeof imported !== 'object' || Array.isArray(imported)) return null
  const osFamily = typeof imported.os_family === 'string' ? imported.os_family.trim().toLowerCase() : ''
  if (!OS_FAMILIES.includes(osFamily)) return null
  const deviceId = typeof imported.device_id === 'string' ? imported.device_id.trim().toLowerCase() : ''
  if (!DEVICE_ID_RE.test(deviceId)) return null
  const machineHome = typeof imported.machine_home === 'string' ? imported.machine_home.trim() : ''
  if (!machineHome || machineHome.length > 260 || /[\x00-\x1f\x7f]/.test(machineHome)) return null

  const machineIdCheck = optionalHex64(imported.machine_id)
  const cwdSeedCheck = optionalHex64(imported.cwd_seed)
  const toolSeedCheck = optionalHex64(imported.tool_id_seed)
  const sessionSeedCheck = optionalHex64(imported.session_id_seed)
  const gitFeistelCheck = optionalHex64(imported.git_persona?.feistel_seed)
  if (
    !machineIdCheck.valid ||
    !cwdSeedCheck.valid ||
    !toolSeedCheck.valid ||
    !sessionSeedCheck.valid ||
    !gitFeistelCheck.valid
  ) {
    return null
  }

  const hints = accountHints && typeof accountHints === 'object' ? accountHints : {}
  const opts = options && typeof options === 'object' ? options : {}
  const explicitNonce = opts.reseedNonce ?? opts.reseed_nonce ?? hints.reseedNonce ?? hints.reseed_nonce
  const nextNonce =
    explicitNonce !== undefined ? String(explicitNonce).trim() : String(imported.reseed_nonce ?? '').trim()
  const fallbackSeed = String(opts.fallbackSeed ?? hints.fallbackSeed ?? deviceId)
  const expected = computeRootKey({
    accountUuid: hints.accountUuid ?? hints.account_uuid ?? '',
    email: hints.email ?? '',
    reseedNonce: nextNonce,
    fallbackSeed,
    pepper: opts.pepper,
    db: opts.db,
    settingsRepo: opts.settingsRepo,
  })

  const cloned = cloneSafeProfileValue(imported)
  if (!cloned || typeof cloned !== 'object') return null
  if (osFamily !== 'linux') {
    for (const key of Object.keys(cloned)) {
      if (key.startsWith('linux_')) delete cloned[key]
    }
  }

  const prevGit =
    cloned.git_persona && typeof cloned.git_persona === 'object' && !Array.isArray(cloned.git_persona)
      ? cloned.git_persona
      : {}
  const tz = validTimezone(cloned.timezone) || validTimezone(hints.timezoneHint ?? hints.timezone) || 'America/New_York'
  const platform = cloned.platform || (osFamily === 'darwin' ? 'macos' : osFamily === 'win32' ? 'windows' : 'linux')
  const deploymentEnv =
    cloned.deployment_environment ||
    (osFamily === 'darwin' ? 'unknown-darwin' : osFamily === 'win32' ? 'unknown-win32' : 'unknown-linux')
  const pathSep = cloned.path_sep || (osFamily === 'win32' ? '\\' : '/')

  return {
    ...cloned,
    schema: SLOT_MACHINE_PROFILE_SCHEMA,
    ephemeral: expected.ephemeral,
    account_key: expected.accountKey,
    reseed_nonce: expected.reseedNonce,
    os_family: osFamily,
    platform,
    platform_raw: osFamily,
    deployment_environment: deploymentEnv,
    path_sep: pathSep,
    machine_home: machineHome,
    claude_config_dir: cloned.claude_config_dir || `${machineHome}${pathSep}.claude`,
    work_root: cloned.work_root || `${machineHome}${pathSep}work`,
    device_id: deviceId,
    machine_id: machineIdCheck.present ? machineIdCheck.value : hmacHex(expected.rootKey, 'machine-id-v1'),
    timezone: tz,
    locale: toPosixLocale(cloned.locale) || STANDARD_LOCALE,
    cwd_seed: cwdSeedCheck.present ? cwdSeedCheck.value : hmacHex(expected.rootKey, 'cwd-mapper-seed-v1'),
    tool_id_seed: toolSeedCheck.present ? toolSeedCheck.value : hmacHex(expected.rootKey, 'tool-id-feistel-seed-v1'),
    session_id_seed: sessionSeedCheck.present
      ? sessionSeedCheck.value
      : hmacHex(expected.rootKey, 'session-id-seed-v1'),
    git_persona: {
      ...prevGit,
      feistel_seed: gitFeistelCheck.present
        ? gitFeistelCheck.value
        : hmacHex(expected.rootKey, 'git-commit-feistel-seed-v1'),
    },
  }
}
