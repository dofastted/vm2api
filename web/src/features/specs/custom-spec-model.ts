import type {
  ComputerSource,
  CreateOptionDatabase,
  CreateOptionSpec,
  CustomSpecInput,
  CustomSpecOs,
  DatabaseImportMode,
} from '@/types/panel-computer-specs'
import { VM_LOCALES } from '@/features/vm/create-options'

/** 手动填写的硬件字段。和后端白名单一一对应，其余键后端会丢弃。 */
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

/** kin-computer 接受的 Mac 机型名（custom_corpus.MAC_CHASSIS_NAMES）。 */
export const MAC_CHASSIS_NAMES = [
  'MacBook Air',
  'MacBook Pro',
  'iMac',
  'Mac mini',
  'Mac Studio',
  'Mac Pro',
] as const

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
    options: MAC_CHASSIS_NAMES,
  },
  {
    key: 'marketing_name',
    label: '营销名称',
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
    label: '芯片',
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
  { key: 'threads', label: '线程', kind: 'int', min: 2, max: 128 },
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
    label: 'macOS Build',
    kind: 'text',
    placeholder: '24G419',
  },
  {
    key: 'min_macos',
    label: '最低 macOS',
    kind: 'text',
    placeholder: '12.4',
  },
  { key: 'board_id', label: 'Board ID', kind: 'text', placeholder: 'J413AP' },
  { key: 'boot_rom_version', label: 'Boot ROM', kind: 'text' },
]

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

export function fieldsFor(os: CustomSpecOs): SpecField[] {
  return os === 'macos' ? MAC_FIELDS : PC_FIELDS
}

export const SPEC_OS_OPTIONS: [CustomSpecOs, string][] = [
  ['macos', 'macOS'],
  ['linux', 'Linux'],
  ['windows', 'Windows'],
]

/** 表单草稿：数值字段先按字符串存，提交时再转。 */
export type SpecDraft = {
  name: string
  os: CustomSpecOs
  hardware: Record<string, string>
  theme: '' | 'light' | 'dark'
  locale: string
  timezone: string
  macOui: string
}

export function emptySpecDraft(os: CustomSpecOs = 'macos'): SpecDraft {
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

const MODEL_ID_RE = /^[A-Za-z]+[0-9]+,[0-9]+$/
const OUI_RE = /^[0-9a-f]{2}([:-]?)[0-9a-f]{2}\1[0-9a-f]{2}$/i
const MACOS_VERSION_RE = /^[0-9]{2}\.[0-9]{1,2}(\.[0-9]{1,2})?$/
const MACOS_BUILD_RE = /^[0-9]{2}[A-Z][0-9]{1,4}[a-z]?$/
/** 后端 `MIN_MACOS`：最低 macOS 版本形如 12 / 12.4 / 12.4.1。 */
const MIN_MACOS_RE = /^[0-9]{2}(?:\.[0-9]{1,2}){0,2}$/
const MAC_SSD_RE = /AP(0256|0512|1024|2048|4096)/
/** kin-computer `_X64_PART_RE`：Intel Core iN-xxxx 或 Xeon W-xxxx 型号。 */
const X64_PART_RE = /(?:i\d|W)-\w+/
/** kin-computer 自带的 macOS 版本池（版本 → Build），池外版本须自带同大版本的 Build。 */
export const BUNDLED_MACOS_RELEASES: Record<string, string> = {
  '15.8.2': '24H232',
  '15.7.3': '24G419',
  '14.8.4': '23J319',
}
const BUNDLED_MAJORS = new Set(
  Object.keys(BUNDLED_MACOS_RELEASES).map((v) => Number(v.split('.')[0]))
)
/** kin-computer `_pc_processor`：只填线程时按 6 核计。 */
const PC_DEFAULT_CORES = 6

/** 单播 OUI：三字节、组播位为 0。 */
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

/** 实时字段校验（与后端同口径；后端仍做最终校验）。键：`name` / `hardware.<key>` / `mac_oui` / `preset.*`。 */
export function specDraftErrors(d: SpecDraft): Record<string, string> {
  const e: Record<string, string> = {}
  const name = d.name.trim()
  if (!name) e.name = '名称必填'
  else if (name.length > 64) e.name = '名称最多 64 个字符'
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
    const model = (hw.model_identifier ?? '').trim()
    if (model && !MODEL_ID_RE.test(model))
      e['hardware.model_identifier'] = '型号标识应形如 Mac14,2'
    const total = int(hw.cores_total)
    const perf = int(hw.cores_perf)
    const eff = int(hw.cores_eff)
    const nums = [total, perf, eff].every((n) => n != null && !Number.isNaN(n))
    if (
      nums &&
      !e['hardware.cores_perf'] &&
      !e['hardware.cores_eff'] &&
      perf! + eff! !== total
    )
      e['hardware.cores_perf'] = '性能核 + 能效核应等于总核数'
    const arm = (hw.arch ?? '').trim() === 'arm64'
    const chip = (hw.chip_brand ?? '').trim()
    if (arm && chip && !chip.startsWith('Apple M'))
      e['hardware.chip_brand'] =
        'arm64 机型的芯片应为 Apple M 系列（如 Apple M2）'
    if ((hw.arch ?? '').trim() === 'x64' && chip && !X64_PART_RE.test(chip))
      e['hardware.chip_brand'] =
        'x64 机型的芯片应写明 Intel Core iN-xxxx 或 Xeon W-xxxx 型号（如 Intel(R) Core(TM) i7-8700B CPU @ 3.20GHz）'
    if (arm && eff === 0 && !e['hardware.cores_eff'])
      e['hardware.cores_eff'] = 'Apple 芯片至少有 1 个能效核'
    const threads = int(hw.threads)
    if (
      threads != null &&
      !Number.isNaN(threads) &&
      total != null &&
      !Number.isNaN(total) &&
      (threads < total || threads > total * 2)
    )
      e['hardware.threads'] = '线程数应在总核数与其 2 倍之间'
    const ssd = (hw.ssd_model ?? '').trim()
    if (ssd && !MAC_SSD_RE.test(ssd))
      e['hardware.ssd_model'] = 'SSD 型号应为 Apple AP0256–AP4096 部件'
    const ver = (hw.macos_version ?? '').trim()
    if (ver && !MACOS_VERSION_RE.test(ver))
      e['hardware.macos_version'] = 'macOS 版本应形如 15.7.3'
    const minMacos = (hw.min_macos ?? '').trim()
    if (minMacos && !MIN_MACOS_RE.test(minMacos))
      e['hardware.min_macos'] = '最低 macOS 版本应形如 12.4'
    const build = (hw.macos_build ?? '').trim()
    if (build && !ver)
      e['hardware.macos_build'] = '填写 Build 时也要填 macOS 版本'
    else if (build && !MACOS_BUILD_RE.test(build))
      e['hardware.macos_build'] = 'macOS Build 应形如 24G419'
    // kin-computer `_resolve_version`：池内版本用自己的 Build；池外版本须填同大版本的 Build。
    if (ver && MACOS_VERSION_RE.test(ver) && !e['hardware.macos_build']) {
      const pooled = BUNDLED_MACOS_RELEASES[ver]
      const major = Number(ver.split('.')[0])
      if (pooled) {
        if (build && build !== pooled)
          e['hardware.macos_build'] = `macOS ${ver} 的 Build 是 ${pooled}`
      } else if (!BUNDLED_MAJORS.has(major)) {
        e['hardware.macos_version'] =
          'kin-computer 只带 macOS 14 / 15 的版本数据'
      } else if (!build) {
        e['hardware.macos_build'] =
          '内置版本池以外的 macOS 版本必须填写 Build（如 24G84）'
      } else if (!build.startsWith(String(major + 9))) {
        e['hardware.macos_build'] =
          `Build 与 macOS ${ver} 不匹配（应以 ${major + 9} 开头）`
      }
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

/** 草稿 → 提交载荷（只发白名单字段，空值不发）。 */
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

/** 已保存规格 → 编辑草稿。 */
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

/** 导入 macOS 特征值的文本上限（单份规格，远小于数据库的 2 MiB）。 */
export const MAC_SPEC_IMPORT_MAX_CHARS = 64 * 1024

type Obj = Record<string, unknown>

const SPEC_PRESET_KEYS: string[] = ['theme', 'locale', 'timezone']
/** kin-computer `--spec-file` 字段 → 表单字段（后端 `spec_input_from_kin`）。 */
const KIN_ALIASES: Record<string, string> = {
  macos_product_version: 'macos_version',
  macos_build_version: 'macos_build',
}
const KIN_CORES: Record<string, string> = {
  total: 'cores_total',
  perf: 'cores_perf',
  eff: 'cores_eff',
}

function objOf(v: unknown): Obj | null {
  return v && typeof v === 'object' && !Array.isArray(v) ? (v as Obj) : null
}

function scalarText(v: unknown): string | null {
  if (typeof v === 'string') return v.trim()
  if (typeof v === 'number' && Number.isFinite(v)) return String(v)
  return null
}

/**
 * 用户自带的 macOS 特征值 → 编辑草稿。接受两种已有格式：
 * ① 本页保存格式 `{name?, os?, hardware, preset?, mac_oui?}`；
 * ② kin-computer `--spec-file` 格式（字段对齐后端 `spec_input_from_kin`：
 *    `cores.{total,perf,eff}`、`macos_product_version` / `macos_build_version`）。
 * 只收表单白名单字段，序列号 / UUID / MAC 等个人设备标识一律不进草稿；结果仍走表单校验与后端校验。
 * 出错时只给原因，不回显原文。
 */
export function parseMacSpecImport(
  text: string,
  fallbackName = ''
):
  | { ok: true; draft: SpecDraft; ignored: string[] }
  | { ok: false; error: string } {
  const raw = text.trim()
  if (!raw) return { ok: false, error: '请先粘贴或选择 macOS 特征值 JSON' }
  if (raw.length > MAC_SPEC_IMPORT_MAX_CHARS)
    return { ok: false, error: '内容超过 64 KiB 上限' }
  let doc: unknown
  try {
    doc = JSON.parse(raw.replace(/^\uFEFF/, ''))
  } catch {
    return { ok: false, error: '不是合法的 JSON' }
  }
  const root = objOf(doc)
  if (!root) return { ok: false, error: '应为一个 JSON 对象（单台机器）' }
  const osRaw = root.os ?? root.target_guest_os
  const os = osRaw == null ? null : scalarText(osRaw)?.toLowerCase()
  if (os != null && os !== 'macos' && os !== 'darwin')
    return {
      ok: false,
      error: '这份特征值不是 macOS（os 应为 macos），请到 PC 规格手动填写',
    }

  // ① 有 hardware 对象：本页保存格式；② 否则按 kin-computer --spec-file 平铺格式读。
  const hwSrc = objOf(root.hardware)
  const src = hwSrc ?? root
  const hwPath = hwSrc ? 'hardware.' : ''
  const rootMeta = new Set(
    hwSrc
      ? ['name', 'os', 'target_guest_os', 'hardware', 'preset', 'mac_oui']
      : ['name', 'os', 'target_guest_os', 'mac_oui', ...SPEC_PRESET_KEYS]
  )
  const allowed = new Set(MAC_FIELDS.map((f) => f.key))
  const ignored: string[] = []
  const badType = (path: string) => ignored.push(`${path}（值应为文字或数字）`)
  const hardware: Record<string, string> = {}
  const put = (key: string, value: unknown, path: string) => {
    if (value == null) return
    const s = scalarText(value)
    if (s == null) badType(path)
    else if (s && !(key in hardware)) hardware[key] = s
  }
  // 表单字段名优先；kin-computer 别名只补空缺（映射与后端 spec_input_from_kin 同口径）。
  for (const [k, v] of Object.entries(src)) {
    if (allowed.has(k)) put(k, v, hwPath + k)
  }
  for (const [k, v] of Object.entries(src)) {
    if (allowed.has(k) || (!hwSrc && rootMeta.has(k))) continue
    if (k === 'cores') {
      const c = objOf(v)
      if (!c) {
        badType(hwPath + k)
        continue
      }
      for (const [sub, val] of Object.entries(c)) {
        const key = KIN_CORES[sub]
        if (key) put(key, val, `${hwPath}cores.${sub}`)
        else ignored.push(`${hwPath}cores.${sub}`)
      }
    } else if (KIN_ALIASES[k]) {
      put(KIN_ALIASES[k], v, hwPath + k)
    } else {
      ignored.push(hwPath + k)
    }
  }
  if (hwSrc) {
    for (const k of Object.keys(root)) if (!rootMeta.has(k)) ignored.push(k)
  }
  if (!hardware.model_identifier && !hardware.chip_brand)
    return {
      ok: false,
      error:
        '没有识别到 macOS 硬件字段（至少需要 model_identifier 或 chip_brand）',
    }

  const presetPath = hwSrc ? 'preset.' : ''
  let presetSrc: Obj = root
  if (hwSrc) {
    presetSrc = objOf(root.preset) ?? {}
    if (root.preset != null && !objOf(root.preset)) badType('preset')
    for (const k of Object.keys(presetSrc))
      if (!SPEC_PRESET_KEYS.includes(k)) ignored.push(`preset.${k}`)
  }
  const presetText = (k: string) => {
    if (presetSrc[k] == null) return ''
    const s = scalarText(presetSrc[k])
    if (s == null) badType(presetPath + k)
    return s ?? ''
  }
  const theme = presetText('theme')
  if (theme && theme !== 'light' && theme !== 'dark')
    ignored.push(`${presetPath}theme（只支持 light / dark）`)
  const textField = (k: string) => {
    if (root[k] == null) return ''
    const s = scalarText(root[k])
    if (s == null) badType(k)
    return s ?? ''
  }
  return {
    ok: true,
    ignored: [...new Set(ignored)].sort(),
    draft: {
      name: (textField('name') || fallbackName).slice(0, 64),
      os: 'macos',
      hardware,
      theme: theme === 'light' || theme === 'dark' ? theme : '',
      // 语言 / 时区原样带入，不合规由表单校验指出，不静默丢弃。
      locale: presetText('locale'),
      timezone: presetText('timezone'),
      macOui: textField('mac_oui'),
    },
  }
}

export type PreviewRow = {
  file: string
  key: string
  value: string
  derived?: boolean
}

const DERIVED = '每槽独立随机派生'

/** 将写入 identity.json / slot-hardware-manifest.json / 10-slot-preset.json 的摘要。 */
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
    id('arch', v('arch'))
    man('model_identifier', v('model_identifier'))
    man('cpu_model', v('chip_brand'))
    man('cpu_cores', v('cores_total'))
    man('memory', hw.ram_gb ? `${hw.ram_gb} GB` : '—')
    man('root_disk', v('ssd_model'))
    man('macos', v('macos_version'))
    man('serial / board_serial', DERIVED, true)
    man('hardware_uuid / provisioning_udid', DERIVED, true)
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

// ------------------------------------------------------------------ database import

export const DATABASE_FILE_ACCEPT = '.json,.jsonl,.ndjson,application/json'

/** 读前预检：后端同样限 2 MiB。 */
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

// ------------------------------------------------------------------ create form source

export const COMPUTER_SOURCE_OPTIONS: [ComputerSource, string][] = [
  ['builtin', '内置真机池（默认）'],
  ['user_db', '共享真机数据库'],
  ['merged_prefer_user', '合并（优先共享真机数据库）'],
  ['custom_spec', '指定自定义规格'],
]

/** 共享真机数据库里能造这个系统的模板条数（macOS 用 macOS 模板，Linux / Windows 用 PC 模板）。 */
export function databaseCountForOs(
  db: CreateOptionDatabase | null | undefined,
  os: string
): number {
  if (!db) return 0
  if (os === 'macos') return db.distribution.macos
  if (os === 'linux' || os === 'windows') return db.distribution.pc
  // auto：落到哪种系统建槽时才知道。
  return db.entries
}

/** 建槽载荷里的来源字段；builtin 不发任何新字段，与旧版完全一致。共享库不需要库 ID。 */
export function computerSourcePayload(input: {
  source: ComputerSource
  specId: string
}): {
  computer_source?: ComputerSource
  computer_spec_id?: string
} {
  if (input.source === 'builtin') return {}
  if (input.source === 'custom_spec')
    return input.specId
      ? { computer_source: 'custom_spec', computer_spec_id: input.specId }
      : { computer_source: 'custom_spec' }
  return { computer_source: input.source }
}

/**
 * Claude 槽建槽载荷里与计算机相关的字段。builtin 只发 `{dataplane, computer_os}`，
 * 与旧版逐字节一致；指定自定义规格时系统取规格自己的 os。
 */
export function claudeComputerFields<D extends string>(input: {
  dataplane: D
  computerOs: string
  source: ComputerSource
  specId: string
  specs: CreateOptionSpec[]
}) {
  const spec =
    input.source === 'custom_spec'
      ? input.specs.find((s) => s.id === input.specId)
      : undefined
  return {
    dataplane: input.dataplane,
    computer_os: spec?.os ?? input.computerOs,
    ...computerSourcePayload(input),
  }
}

/** 选了来源但还不能提交的原因；null = 可以提交。合并模式在共享库为空时回落内置池，不拦。 */
export function computerSourceBlockedReason(input: {
  source: ComputerSource
  specId: string
  specs: CreateOptionSpec[]
  database: CreateOptionDatabase | null | undefined
  computerOs: string
}): string | null {
  if (input.source === 'builtin' || input.source === 'merged_prefer_user')
    return null
  if (input.source === 'custom_spec') {
    if (!input.specs.length) return '还没有自定义规格，请先到「规格」页添加'
    if (!input.specId) return '请选择一个自定义规格'
    // 选中后规格被删除：以最新列表为准，不提交过期 ID。
    return input.specs.some((s) => s.id === input.specId)
      ? null
      : '所选自定义规格已不存在，请重新选择'
  }
  if (databaseCountForOs(input.database, input.computerOs) > 0) return null
  if (input.computerOs === 'macos')
    return '共享真机数据库还没有 macOS 机型模板，请先到「规格」页导入'
  if (input.computerOs === 'linux' || input.computerOs === 'windows')
    return '共享真机数据库还没有 PC（Linux / Windows）模板，请先到「规格」页导入'
  return '共享真机数据库还是空的，请先到「规格」页导入'
}

export const DATABASE_IMPORT_MODES: [DatabaseImportMode, string, string][] = [
  ['append', '追加合并', '加到共享库里，完全相同的模板自动跳过'],
  [
    'replace',
    '按系统替换',
    '导入内容里有哪种系统，就用它替换共享库里这种系统的全部模板',
  ],
]

/** 「确认导入」的请求体。 */
export function databaseImportBody(input: {
  content: string
  mode: DatabaseImportMode
}): { content: string; mode: DatabaseImportMode } {
  return { content: input.content, mode: input.mode }
}

/** 干跑通过且至少一条有效模板，才允许确认导入。 */
export function canImportDatabase(
  report: { valid: boolean; entries: number } | null
): boolean {
  return !!report && report.valid && report.entries > 0
}

/**
 * 建槽载荷里的 `locale`。自定义规格且用户没手动选语言时不发，让规格预设生效
 * （优先级：本次手选 > 规格预设 > 全局默认）；其余来源与旧版一致，总是发。
 */
export function createLocaleField(input: {
  source: ComputerSource
  localeOverride: string | null
  locale: string
}): { locale?: string } {
  if (input.source === 'custom_spec' && input.localeOverride == null) return {}
  return { locale: input.locale }
}

/** 干跑预览对应的内容 + 导入方式指纹；任一变化，旧预览作废。 */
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

/** 预览响应仍然有效：是最新一次请求的回包，且内容与方式没变。 */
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
