import type {
  ComputerCapabilities,
  ComputerSource,
  CreateOptionDatabase,
  CreateOptionSpec,
  CustomSpecInput,
  CustomSpecOs,
  DatabaseImportMode,
} from '@/types/panel-computer-specs'
import type { ComputerArchOption } from '@/types/panel-routing'
import { VM_LOCALES } from '@/features/vm/create-options'

export type SpecField = {
  key: string
  label: string
  kind: 'text' | 'int'
  required?: boolean
  placeholder?: string
  min?: number
  max?: number
  options?: readonly string[]
}

export const PC_FIELDS: SpecField[] = [
  {
    key: 'manufacturer',
    label: 'SMBIOS 厂商',
    kind: 'text',
    required: true,
    placeholder: 'Dell Inc.',
  },
  {
    key: 'product_name',
    label: 'SMBIOS 型号',
    kind: 'text',
    required: true,
    placeholder: 'OptiPlex 7010',
  },
  { key: 'family', label: '系列', kind: 'text', placeholder: 'OptiPlex' },
  { key: 'version', label: '版本', kind: 'text' },
  { key: 'sku', label: 'SKU', kind: 'text' },
  { key: 'bios_vendor', label: 'BIOS 厂商', kind: 'text' },
  { key: 'bios_version', label: 'BIOS 版本', kind: 'text' },
  {
    key: 'bios_date',
    label: 'BIOS 日期',
    kind: 'text',
    placeholder: '11/02/2023',
  },
  { key: 'board_manufacturer', label: '主板厂商', kind: 'text' },
  { key: 'board_product', label: '主板型号', kind: 'text' },
  {
    key: 'chassis_type',
    label: '机箱类型',
    kind: 'text',
    placeholder: 'Desktop',
  },
  {
    key: 'cpu_model',
    label: 'CPU',
    kind: 'text',
    required: true,
    placeholder: 'Intel(R) Core(TM) i5-13500',
  },
  {
    key: 'cpuid_vendor',
    label: 'CPU 厂商',
    kind: 'text',
    options: ['GenuineIntel', 'AuthenticAMD'],
  },
  { key: 'cores', label: '核心', kind: 'int', min: 1, max: 64 },
  { key: 'threads', label: '线程', kind: 'int', min: 1, max: 128 },
  {
    key: 'ram_gb',
    label: '内存 GB',
    kind: 'int',
    required: true,
    min: 2,
    max: 1024,
  },
  { key: 'disk_model', label: '磁盘型号', kind: 'text' },
]

export const MAC_FIELDS: SpecField[] = [
  {
    key: 'model_identifier',
    label: '型号标识',
    kind: 'text',
    required: true,
    placeholder: 'Mac14,2',
  },
  {
    key: 'model_name',
    label: '机型',
    kind: 'text',
    required: true,
    options: [
      'MacBook Air',
      'MacBook Pro',
      'iMac',
      'Mac mini',
      'Mac Studio',
      'Mac Pro',
    ],
  },
  {
    key: 'marketing_name',
    label: '市场名称',
    kind: 'text',
    placeholder: 'MacBook Air (M2, 2022)',
  },
  {
    key: 'arch',
    label: '架构',
    kind: 'text',
    required: true,
    options: ['arm64', 'x64'],
  },
  {
    key: 'chip_brand',
    label: '芯片 / CPU',
    kind: 'text',
    required: true,
    placeholder: 'Apple M2',
  },
  {
    key: 'cores_total',
    label: '总核数',
    kind: 'int',
    required: true,
    min: 2,
    max: 64,
  },
  {
    key: 'cores_perf',
    label: '性能核',
    kind: 'int',
    required: true,
    min: 1,
    max: 64,
  },
  {
    key: 'cores_eff',
    label: '能效核',
    kind: 'int',
    required: true,
    min: 0,
    max: 64,
  },
  { key: 'threads', label: '线程', kind: 'int', min: 1, max: 256 },
  {
    key: 'ram_gb',
    label: '内存 GB',
    kind: 'int',
    required: true,
    min: 8,
    max: 192,
  },
  {
    key: 'ssd_model',
    label: 'SSD 型号',
    kind: 'text',
    placeholder: 'APPLE SSD AP0512Z',
  },
  {
    key: 'macos_version',
    label: 'macOS 版本',
    kind: 'text',
    placeholder: '15.7.3',
  },
  {
    key: 'macos_build',
    label: 'macOS 构建号',
    kind: 'text',
    placeholder: '24G419',
  },
  {
    key: 'min_macos',
    label: '最低 macOS',
    kind: 'text',
    placeholder: '14.0',
  },
  { key: 'board_id', label: '主板 ID', kind: 'text' },
  { key: 'boot_rom_version', label: 'Boot ROM 版本', kind: 'text' },
]

export function fieldsFor(os: CustomSpecOs): SpecField[] {
  return os === 'macos' ? MAC_FIELDS : PC_FIELDS
}

export const SPEC_OS_OPTIONS: [CustomSpecOs, string][] = [
  ['linux', 'Linux (PC)'],
  ['macos', 'macOS'],
  ['windows', 'Windows (PC)'],
]

export type SpecDraft = {
  name: string
  os: CustomSpecOs
  hardware: Record<string, string>
  theme: '' | 'light' | 'dark'
  locale: string
  timezone: string
  macOui: string
}

export function emptySpecDraft(os: CustomSpecOs = 'linux'): SpecDraft {
  return {
    name: '',
    os,
    hardware: {},
    theme: '',
    locale: '',
    timezone: '',
    macOui: '',
  }
}

const OUI_RE = /^[0-9a-f]{2}([:-]?)[0-9a-f]{2}\1[0-9a-f]{2}$/i
const PC_DEFAULT_CORES = 6

export function isUnicastOui(raw: string): boolean {
  const v = raw.trim()
  if (!OUI_RE.test(v)) return false
  return (parseInt(v.slice(0, 2), 16) & 1) === 0
}

function int(raw: string | undefined): number | null {
  if (raw == null || raw.trim() === '') return null
  const n = Number(raw)
  return Number.isInteger(n) ? n : NaN
}

export function specDraftErrors(d: SpecDraft): Record<string, string> {
  const e: Record<string, string> = {}
  const name = d.name.trim()
  if (!name) e.name = '名称必填'
  else if (name.length > 64) e.name = '名称最多 64 个字符'
  if (d.os !== 'linux' && d.os !== 'macos' && d.os !== 'windows') {
    e.os = '仅支持 Linux / macOS / Windows 系统规格'
  }
  for (const f of fieldsFor(d.os)) {
    const raw = (d.hardware[f.key] ?? '').trim()
    const path = `hardware.${f.key}`
    if (!raw) {
      if (f.required) e[path] = `${f.label}必填`
      continue
    }
    if (f.kind === 'int') {
      const n = int(raw)
      if (n === null || Number.isNaN(n)) e[path] = `${f.label}应为整数`
      else if ((f.min != null && n < f.min) || (f.max != null && n > f.max))
        e[path] = `${f.label}应在 ${f.min}–${f.max} 之间`
    } else if (f.options && !f.options.includes(raw)) {
      e[path] = `${f.label}应为 ${f.options.join(' / ')}`
    }
  }
  const hw = d.hardware
  if (d.os === 'macos') {
    const total = int(hw.cores_total)
    const perf = int(hw.cores_perf)
    const eff = int(hw.cores_eff)
    if (
      total != null &&
      perf != null &&
      eff != null &&
      !Number.isNaN(total) &&
      !Number.isNaN(perf) &&
      !Number.isNaN(eff) &&
      perf + eff !== total
    ) {
      e['hardware.cores_perf'] = '性能核 + 能效核必须等于总核数'
    }
    if (
      (hw.arch ?? '').trim() === 'arm64' &&
      eff != null &&
      !Number.isNaN(eff) &&
      eff < 1
    ) {
      e['hardware.cores_eff'] = 'Apple Silicon 机型至少需要 1 个能效核'
    }
    const threads = int(hw.threads)
    if (
      total != null &&
      threads != null &&
      !Number.isNaN(total) &&
      !Number.isNaN(threads) &&
      threads < total
    ) {
      e['hardware.threads'] = '线程数不能少于总核数'
    }
  } else {
    const cores = int(hw.cores)
    const threads = int(hw.threads)
    const effCores =
      cores == null ? PC_DEFAULT_CORES : Number.isNaN(cores) ? null : cores
    if (
      effCores != null &&
      threads != null &&
      !Number.isNaN(threads) &&
      threads < effCores
    )
      e['hardware.threads'] =
        cores == null
          ? '线程数不能少于核心数（未填核心数时按 6 核计）'
          : '线程数不能少于核心数'
  }
  if (d.macOui.trim() && !isUnicastOui(d.macOui))
    e.mac_oui = 'MAC 前缀应为三字节十六进制，且组播位为 0'
  if (d.locale && !VM_LOCALES.some(([id]) => id === d.locale))
    e['preset.locale'] = '不支持的语言'
  if (d.timezone && !/^[A-Za-z_]+(\/[A-Za-z0-9_+-]+)+$|^UTC$/.test(d.timezone))
    e['preset.timezone'] = '时区应为 IANA 名称，如 America/Los_Angeles'
  return e
}

export function specPayload(d: SpecDraft): CustomSpecInput {
  const hardware: Record<string, string | number> = {}
  for (const f of fieldsFor(d.os)) {
    const raw = (d.hardware[f.key] ?? '').trim()
    if (!raw) continue
    hardware[f.key] = f.kind === 'int' ? Number(raw) : raw
  }
  const preset: CustomSpecInput['preset'] = {}
  if (d.theme) preset.theme = d.theme
  if (d.locale) preset.locale = d.locale
  if (d.timezone.trim()) preset.timezone = d.timezone.trim()
  return {
    name: d.name.trim(),
    os: d.os,
    hardware,
    preset,
    ...(d.macOui.trim() ? { mac_oui: d.macOui.trim() } : {}),
  }
}

export function draftFromSpec(spec: {
  name: string
  os: CustomSpecOs
  hardware: Record<string, string | number>
  preset?: { theme?: string; locale?: string; timezone?: string }
  mac_oui?: string
}): SpecDraft {
  const hardware: Record<string, string> = {}
  for (const [k, v] of Object.entries(spec.hardware || {}))
    hardware[k] = String(v)
  const theme = spec.preset?.theme
  return {
    name: spec.name,
    os: spec.os,
    hardware,
    theme: theme === 'light' || theme === 'dark' ? theme : '',
    locale: spec.preset?.locale ?? '',
    timezone: spec.preset?.timezone ?? '',
    macOui: spec.mac_oui ?? '',
  }
}

export type PreviewRow = {
  file: string
  key: string
  value: string
  derived?: boolean
}

const DERIVED = '每槽独立随机派生'

export function specPreviewRows(d: SpecDraft): PreviewRow[] {
  const hw = d.hardware
  const v = (k: string) => (hw[k] ?? '').trim() || '—'
  const rows: PreviewRow[] = []
  const id = (key: string, value: string, derived = false) =>
    rows.push({ file: 'identity.json', key, value, derived })
  const man = (key: string, value: string, derived = false) =>
    rows.push({ file: 'slot-hardware-manifest.json', key, value, derived })
  id('target_guest_os', d.os)
  if (d.os === 'macos') {
    man('model_identifier', v('model_identifier'))
    man('model_name', v('model_name'))
    man('arch', v('arch'))
    man('chip_brand', v('chip_brand'))
    man('memory', hw.ram_gb ? `${hw.ram_gb} GB` : '—')
    man('IOPlatformSerialNumber / UUID', DERIVED, true)
  } else {
    man('dmi.sys_vendor', v('manufacturer'))
    man('dmi.product_name', v('product_name'))
    man('dmi.bios_vendor', v('bios_vendor'))
    man('cpu_model', v('cpu_model'))
    man('memory', hw.ram_gb ? `${hw.ram_gb} GB` : '—')
    man('dmi.product_serial / product_uuid', DERIVED, true)
    man('disk serial', DERIVED, true)
  }
  id('hostname / machine_id / username', DERIVED, true)
  const oui = d.macOui.trim().toLowerCase().replace(/-/g, ':')
  id('mac', `${oui || '厂商前缀'}:xx:xx:xx（后三字节${DERIVED}）`, true)
  rows.push({
    file: '10-slot-preset.json',
    key: 'theme',
    value: d.theme || 'dark（默认）',
  })
  rows.push({
    file: '10-slot-preset.json',
    key: 'env.LANG',
    value: d.locale || '跟随槽位',
  })
  rows.push({
    file: '10-slot-preset.json',
    key: 'env.TZ',
    value: d.timezone || '跟随出口',
  })
  return rows
}

export const DATABASE_FILE_ACCEPT = '.json,.jsonl,.ndjson,application/json'

export const DATABASE_MAX_BYTES = 2 * 1024 * 1024

export const STRIPPED_LABELS: Record<string, string> = {
  serial_number: '序列号',
  serial_number_12: '序列号',
  mlb: 'MLB',
  mlb_serial_17: 'MLB',
  hardware_uuid: '硬件 UUID',
  uuid: 'UUID',
  provisioning_udid: 'Provisioning UDID',
  machine_id: 'machine-id',
  guest_machine_id: 'machine-id',
  en0_mac: 'MAC',
  mac: 'MAC',
  rom_hex: 'ROM',
  ssd_serial: 'SSD 序列号',
  disk_serial: '磁盘序列号',
  chassis_serial: '机箱序列号',
  baseboard_serial: '主板序列号',
  username: '用户名',
  full_name: '姓名',
  hostname: '主机名',
  local_hostname: '主机名',
  computer_name: '电脑名',
}

export function strippedTotal(
  fields: Record<string, number> | undefined
): number {
  return Object.values(fields || {}).reduce((a, b) => a + b, 0)
}

export const COMPUTER_SOURCE_OPTIONS: [ComputerSource, string][] = [
  ['synthetic', '算法生成的虚拟机环境'],
  ['user_db', '用户自建真机数据库'],
  ['custom_spec', '自定义单机规格'],
  ['merged_prefer_user', '优先用户库，不足回落内置备份'],
  ['builtin', '内置真机库（Backup）'],
]

const BACKUP_DEPENDENT_SOURCES: ReadonlySet<ComputerSource> = new Set([
  'builtin',
  'merged_prefer_user',
])

export function visibleComputerSourceOptions(
  caps: ComputerCapabilities | null | undefined,
  current?: ComputerSource
): [ComputerSource, string][] {
  if (!caps || caps.builtin_backup_enabled) return COMPUTER_SOURCE_OPTIONS
  return COMPUTER_SOURCE_OPTIONS.filter(
    ([value]) => !BACKUP_DEPENDENT_SOURCES.has(value) || value === current
  )
}

function osBucketLabel(os: string): string {
  const norm = String(os || '')
    .trim()
    .toLowerCase()
  if (norm === 'macos' || norm === 'darwin') return 'macOS'
  if (norm === 'windows' || norm === 'win32') return 'Windows'
  return 'Linux'
}

export function databaseCountForOs(
  db: CreateOptionDatabase | null | undefined,
  os: string
): number {
  if (!db) return 0
  const norm = String(os || '')
    .trim()
    .toLowerCase()
  if (norm === 'macos' || norm === 'darwin') return db.distribution.macos ?? 0
  if (norm === 'windows' || norm === 'win32')
    return db.distribution.windows ?? 0
  return db.distribution.linux ?? db.distribution.pc ?? 0
}

export function builtinCountForOs(
  caps: ComputerCapabilities | null | undefined,
  os: string
): number | null {
  if (!caps) return null
  if (!caps.builtin_backup_enabled) return 0
  const norm = String(os || '')
    .trim()
    .toLowerCase()
  if (norm === 'macos' || norm === 'darwin') return caps.builtin_counts.macos
  if (norm === 'windows' || norm === 'win32') return caps.builtin_counts.windows
  return caps.builtin_counts.linux
}

export function computerSourcePayload(input: {
  source: ComputerSource
  specId: string
}): {
  computer_source: ComputerSource
  computer_spec_id?: string
} {
  if (input.source === 'custom_spec')
    return input.specId
      ? { computer_source: 'custom_spec', computer_spec_id: input.specId }
      : { computer_source: 'custom_spec' }
  return { computer_source: input.source }
}

export function claudeComputerFields<D extends string>(input: {
  dataplane: D
  computerOs: string
  computerArch?: ComputerArchOption
  source: ComputerSource
  specId: string
  specs: CreateOptionSpec[]
}) {
  const os = input.computerOs || 'linux'
  return {
    dataplane: input.dataplane,
    computer_os: os,
    ...(os === 'macos' && input.computerArch
      ? { computer_arch: input.computerArch }
      : {}),
    ...computerSourcePayload(input),
  }
}

export function computerSourceBlockedReason(input: {
  source: ComputerSource
  specId: string
  specs: CreateOptionSpec[]
  database: CreateOptionDatabase | null | undefined
  capabilities?: ComputerCapabilities | null
  computerOs: string
}): string | null {
  if (input.source === 'synthetic') return null
  const os = input.computerOs || 'linux'
  const osName = osBucketLabel(os)
  const builtinCount = builtinCountForOs(input.capabilities, os)
  if (input.source === 'builtin') {
    if (input.capabilities && !input.capabilities.builtin_backup_enabled) {
      return '内置真机库（Backup）未启用，请改用「算法生成的虚拟机环境」或「用户自建真机数据库」'
    }
    if (builtinCount === 0 || (builtinCount === null && os === 'windows')) {
      return os === 'windows'
        ? '内置真机库暂不含 Windows 模板，请改用「算法生成的虚拟机环境」或导入用户 Windows 真机数据库'
        : `内置真机库不含 ${osName} 模板，请改用「算法生成的虚拟机环境」或「用户自建真机数据库」`
    }
    return null
  }
  if (input.source === 'merged_prefer_user') {
    if (input.capabilities && !input.capabilities.builtin_backup_enabled) {
      return '内置真机库（Backup）未启用，无法使用回落内置备份，请改用「用户自建真机数据库」或「算法生成的虚拟机环境」'
    }
    if (databaseCountForOs(input.database, os) > 0) return null
    if (builtinCount === 0 || (builtinCount === null && os === 'windows')) {
      return `共享真机数据库和内置备份库均不含 ${osName} 模板，请改用「算法生成的虚拟机环境」或先导入 ${osName} 真机模板`
    }
    return null
  }
  if (input.source === 'custom_spec') {
    if (!input.specs.length) return '还没有自定义规格，请先到「规格」页添加'
    if (!input.specId) return '请选择一个自定义规格'
    const found = input.specs.find((s) => s.id === input.specId)
    if (!found) return '所选自定义规格已不存在，请重新选择'
    if (found.os !== os)
      return `所选自定义规格为 ${osBucketLabel(found.os)}，与当前选择的 ${osName} 不一致`
    return null
  }
  if (databaseCountForOs(input.database, os) > 0) return null
  return `共享真机数据库还没有 ${osName} 模板，请先到「规格」页导入`
}

export const DATABASE_IMPORT_MODES: [DatabaseImportMode, string, string][] = [
  ['append', '追加合并', '加到共享库里，完全相同的模板自动跳过'],
  [
    'replace',
    '按系统替换',
    '导入内容里有哪种系统，就用它替换共享库里这种系统的全部模板',
  ],
]

export function databaseImportBody(input: {
  content: string
  mode: DatabaseImportMode
}): { content: string; mode: DatabaseImportMode } {
  return { content: input.content, mode: input.mode }
}

export function canImportDatabase(
  report: { valid: boolean; entries: number } | null
): boolean {
  return !!report && report.valid && report.entries > 0
}

export function createLocaleField(input: {
  source: ComputerSource
  localeOverride: string | null
  locale: string
}): { locale?: string } {
  if (input.source === 'custom_spec' && input.localeOverride == null) return {}
  return { locale: input.locale }
}

export function importPreviewKey(
  content: string,
  mode: DatabaseImportMode
): string {
  let h = 0x811c9dc5
  for (let i = 0; i < content.length; i++) {
    h ^= content.charCodeAt(i)
    h = Math.imul(h, 0x01000193) >>> 0
  }
  return `${mode}:${content.length}:${h.toString(16)}`
}

export function previewStillCurrent(input: {
  requestId: number
  latestId: number
  key: string
  currentKey: string
}): boolean {
  return input.requestId === input.latestId && input.key === input.currentKey
}

export function strippedSummary(
  fields: Record<string, number> | undefined
): string {
  const total = strippedTotal(fields)
  if (!total) return ''
  const names = [
    ...new Set(Object.keys(fields || {}).map((k) => STRIPPED_LABELS[k] || k)),
  ]
  return `已自动剥离 ${total} 个个人设备标识（${names.join('、')}），每槽重新随机派生。`
}
