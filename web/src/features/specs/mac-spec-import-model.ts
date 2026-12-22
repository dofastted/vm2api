import type { CustomSpecOs } from '@/types/panel-computer-specs'
import {
  DATABASE_MAX_BYTES,
  fieldsFor,
  type SpecDraft,
} from './custom-spec-model'

/** 文本按 UTF-8 计的字节数（与 `File.size` 同口径）。 */
export function utf8Bytes(text: string): number {
  return new TextEncoder().encode(text).length
}

type Obj = Record<string, unknown>

const TOO_LARGE = '内容超过 2 MiB 上限'
const SPEC_PRESET_KEYS: string[] = ['theme', 'locale', 'timezone']
/** kin-computer `--spec-file` 字段 → 表单字段（后端 `spec_input_from_kin`）。 */
const MAC_ALIASES: Record<string, string> = {
  macos_product_version: 'macos_version',
  macos_build_version: 'macos_build',
}
/** 分节 → 小节字段 → 表单字段。PC 部分对齐后端 `PC_KIN_SECTIONS`，另收特征库模板的 *_num。 */
const MAC_SECTIONS: Record<string, Record<string, string>> = {
  cores: { total: 'cores_total', perf: 'cores_perf', eff: 'cores_eff' },
}
const PC_SECTIONS: Record<string, Record<string, string>> = {
  system: {
    Manufacturer: 'manufacturer',
    'Product Name': 'product_name',
    Version: 'version',
    'SKU Number': 'sku',
    Family: 'family',
  },
  bios: {
    Vendor: 'bios_vendor',
    Version: 'bios_version',
    'Release Date': 'bios_date',
  },
  baseboard: {
    Manufacturer: 'board_manufacturer',
    'Product Name': 'board_product',
  },
  chassis: { Type: 'chassis_type' },
  processor: {
    Version: 'cpu_model',
    cpuid_vendor: 'cpuid_vendor',
    cores: 'cores',
    core_count_num: 'cores',
    threads: 'threads',
    thread_count_num: 'threads',
  },
  disk_hint: { model: 'disk_model' },
}
/** 认得出是哪台机器的字段：一个都没有就不算特征。 */
const IDENTIFYING: Record<'macos' | 'pc', string[]> = {
  macos: ['model_identifier', 'chip_brand'],
  pc: [
    'manufacturer',
    'product_name',
    'cpu_model',
    'bios_vendor',
    'board_product',
    'board_manufacturer',
  ],
}

function objOf(v: unknown): Obj | null {
  return v && typeof v === 'object' && !Array.isArray(v) ? (v as Obj) : null
}

function scalarText(v: unknown): string | null {
  if (typeof v === 'string') return v.trim()
  if (typeof v === 'number' && Number.isFinite(v)) return String(v)
  return null
}

const sectionsFor = (os: CustomSpecOs) =>
  os === 'macos' ? MAC_SECTIONS : PC_SECTIONS

/** 内存条 `Size`（`16 GB` / `16384 MB`）相加；空插槽不计。 */
function memoryGb(devices: unknown[]): number {
  const mb = devices.reduce<number>((sum, d) => {
    const m = /([0-9]+)\s*(GB|MB)/i.exec(String(objOf(d)?.Size ?? ''))
    if (!m) return sum
    return sum + Number(m[1]) * (m[2].toUpperCase() === 'GB' ? 1024 : 1)
  }, 0)
  return mb / 1024
}

type Fields = Omit<SpecDraft, 'os'> & {
  /** 没用到的字段路径。 */
  ignored: string[]
  /** 需要让用户知道的取值说明。 */
  notes: string[]
  /** 显式给了但类型不对的字段。 */
  typeErrors: string[]
}

/**
 * 一个 JSON 对象里属于这种系统的字段。有 `hardware` 对象时按本页保存格式读，否则按平铺 / 分节读
 * （kin-computer `--spec-file` 与特征库模板）。表单字段名优先，别名、分节只补空缺。
 */
function readFields(root: Obj, os: CustomSpecOs): Fields {
  const typeErrors: string[] = []
  const ignored: string[] = []
  const notes: string[] = []
  const hardware: Record<string, string> = {}
  if (root.hardware != null && !objOf(root.hardware))
    typeErrors.push('hardware 应为对象')
  const hwSrc = objOf(root.hardware)
  const src = hwSrc ?? root
  const at = hwSrc ? 'hardware.' : ''
  const meta = new Set([
    'name',
    'os',
    'target_guest_os',
    'hardware',
    'mac_oui',
    ...(hwSrc ? ['preset'] : SPEC_PRESET_KEYS),
  ])
  const allowed = new Set(fieldsFor(os).map((f) => f.key))
  const put = (key: string, value: unknown, path: string) => {
    if (value == null) return
    const s = scalarText(value)
    if (s == null) typeErrors.push(`${path} 应为文字或数字`)
    else if (s && !(key in hardware)) hardware[key] = s
  }
  const listOf = (k: string): unknown[] => {
    const v = src[k]
    if (v == null) return []
    if (Array.isArray(v)) return v
    typeErrors.push(`${at}${k} 应为数组`)
    return []
  }
  for (const [k, v] of Object.entries(src))
    if (allowed.has(k)) put(k, v, at + k)
  const sections = sectionsFor(os)
  const lists =
    os === 'macos' ? ['ram_options_gb', 'ssd_models'] : ['mem_devices']
  for (const [k, v] of Object.entries(src)) {
    if (allowed.has(k) || (!hwSrc && meta.has(k)) || lists.includes(k)) continue
    if (os !== 'macos' && k === 'os_release') continue
    if (sections[k]) {
      if (v == null) continue
      const section = objOf(v)
      if (!section) {
        typeErrors.push(`${at}${k} 应为对象`)
        continue
      }
      for (const [sub, val] of Object.entries(section)) {
        const key = sections[k][sub]
        if (key) put(key, val, `${at}${k}.${sub}`)
        else ignored.push(`${at}${k}.${sub}`)
      }
    } else if (os === 'macos' && MAC_ALIASES[k]) {
      put(MAC_ALIASES[k], v, at + k)
    } else {
      ignored.push(at + k)
    }
  }
  if (os === 'macos') {
    const ram = listOf('ram_options_gb')
    if (ram.length && !hardware.ram_gb) {
      put('ram_gb', ram[0], `${at}ram_options_gb[0]`)
      if (ram.length > 1 && hardware.ram_gb)
        notes.push(
          `内存有 ${ram.map(scalarText).join(' / ')} GB 几种，已取 ${hardware.ram_gb} GB`
        )
    }
    const ssd = listOf('ssd_models')
    if (ssd.length && !hardware.ssd_model) {
      put('ssd_model', ssd[0], `${at}ssd_models[0]`)
      if (ssd.length > 1 && hardware.ssd_model)
        notes.push(`磁盘有 ${ssd.length} 种，已取 ${hardware.ssd_model}`)
    }
  } else {
    const gb = memoryGb(listOf('mem_devices'))
    if (gb && !hardware.ram_gb) hardware.ram_gb = String(gb)
  }
  if (hwSrc)
    for (const k of Object.keys(root)) if (!meta.has(k)) ignored.push(k)

  let presetSrc: Obj = root
  if (hwSrc) {
    if (root.preset != null && !objOf(root.preset))
      typeErrors.push('preset 应为对象')
    presetSrc = objOf(root.preset) ?? {}
    for (const k of Object.keys(presetSrc))
      if (!SPEC_PRESET_KEYS.includes(k)) ignored.push(`preset.${k}`)
  }
  const presetAt = hwSrc ? 'preset.' : ''
  const textOf = (obj: Obj, k: string, path: string) => {
    const v = obj[k]
    if (v == null) return ''
    if (typeof v === 'string') return v.trim()
    typeErrors.push(`${path} 应为字符串`)
    return ''
  }
  const theme = textOf(presetSrc, 'theme', `${presetAt}theme`)
  if (theme && theme !== 'light' && theme !== 'dark')
    ignored.push(`${presetAt}theme（只支持 light / dark）`)
  return {
    name: textOf(root, 'name', 'name'),
    hardware,
    theme: theme === 'light' || theme === 'dark' ? theme : '',
    // 语言 / 时区原样带入，不合规由表单校验指出，不静默丢弃。
    locale: textOf(presetSrc, 'locale', `${presetAt}locale`),
    timezone: textOf(presetSrc, 'timezone', `${presetAt}timezone`),
    macOui: textOf(root, 'mac_oui', 'mac_oui'),
    ignored: [...new Set(ignored)].sort(),
    notes,
    typeErrors,
  }
}

const OS_WORDS: Record<string, CustomSpecOs> = {
  macos: 'macos',
  darwin: 'macos',
  linux: 'linux',
  windows: 'windows',
  win32: 'windows',
}

/** 系统：写了就必须认得（与后端 normalize_computer_os 同口径）；没写按内容判断，PC 默认 Windows。 */
function readOs(
  root: Obj
): { os: CustomSpecOs; guessed: boolean } | { error: string } {
  let said: CustomSpecOs | undefined
  for (const k of ['target_guest_os', 'os']) {
    if (!(k in root)) continue
    const v = root[k]
    said = typeof v === 'string' ? OS_WORDS[v.trim().toLowerCase()] : undefined
    if (!said) return { error: `${k} 应为 macos、linux 或 windows` }
  }
  if (said) return { os: said, guessed: false }
  const src = objOf(root.hardware) ?? root
  if (IDENTIFYING.macos.some((k) => k in src))
    return { os: 'macos', guessed: false }
  const release = scalarText(objOf(src.os_release)?.id)
  if (release)
    return {
      os: OS_WORDS[release.toLowerCase()] === 'windows' ? 'windows' : 'linux',
      guessed: false,
    }
  return { os: 'windows', guessed: true }
}

/** 内容没带名称时用机型名，最长 64 字。 */
export function specAutoName(
  os: CustomSpecOs,
  hw: Record<string, string>
): string {
  const maker = hw.manufacturer ?? ''
  const product = hw.product_name ?? ''
  const pc =
    maker && product && !product.toLowerCase().startsWith(maker.toLowerCase())
      ? `${maker} ${product}`
      : product || hw.cpu_model || maker
  const name =
    os === 'macos'
      ? hw.marketing_name ||
        hw.model_name ||
        hw.model_identifier ||
        hw.chip_brand
      : pc || hw.board_product || hw.board_manufacturer || hw.bios_vendor
  return (name ?? '').slice(0, 64).trim()
}

/**
 * 送 `computer-databases/validate` 的内容：原对象整份保留（密钥、个人标识都要让后端看到），
 * 只在末尾补上特征库模板必填的键。后端只在条目通过校验时返回剥离统计，不补齐就看不到剥离了什么。
 */
function validateDoc(root: Obj, os: CustomSpecOs, f: Fields): Obj {
  const hw = f.hardware
  const num = (k: string) => (hw[k] ? Number(hw[k]) : undefined)
  const total = num('cores_total')
  const template: Record<string, unknown> =
    os === 'macos'
      ? {
          model_identifier: hw.model_identifier,
          arch: hw.arch,
          model_name: hw.model_name,
          marketing_name: hw.marketing_name || hw.model_name,
          chip_brand: hw.chip_brand,
          cores: { total, perf: num('cores_perf'), eff: num('cores_eff') },
          threads: num('threads') ?? total,
          ram_options_gb: hw.ram_gb ? [num('ram_gb')] : undefined,
          ssd_models: [hw.ssd_model || 'APPLE SSD AP0512Z'],
        }
      : {
          system: {
            Manufacturer: hw.manufacturer,
            'Product Name': hw.product_name,
          },
          bios: { Vendor: hw.bios_vendor || hw.manufacturer },
          processor: { Version: hw.cpu_model },
          mem_devices: hw.ram_gb ? [{ Size: `${hw.ram_gb} GB` }] : undefined,
        }
  const out: Obj = { ...root }
  for (const [k, v] of Object.entries(template)) {
    const own = objOf(out[k])
    const add = objOf(v)
    if (own && add) {
      out[k] = { ...own }
      for (const [sub, val] of Object.entries(add))
        if (own[sub] == null) (out[k] as Obj)[sub] = val
    } else if (out[k] == null) out[k] = v
  }
  // hardware 里的个人标识提到顶层，后端才会计入「已剥离」。
  const allowed = new Set(fieldsFor(os).map((x) => x.key))
  for (const [k, v] of Object.entries(objOf(root.hardware) ?? {}))
    if (!allowed.has(k) && !(k in out)) out[k] = v
  return out
}

type SpecRead = {
  ok: true
  draft: SpecDraft
  ignored: string[]
  notes: string[]
  /** 内容没写系统，按 Windows 推断；界面要给出切换。 */
  osGuessed: boolean
  /** 送后端预检的 JSON 文本。 */
  validateContent: string
}
type ReadError = { ok: false; error: string }

const typeErrorText = (errors: string[]) =>
  `字段类型不对，改正后再导入：${errors.join('；')}`

function readSpec(root: Obj): SpecRead | ReadError {
  const sys = readOs(root)
  if ('error' in sys) return { ok: false, error: sys.error }
  const { os, guessed } = sys
  const fields = readFields(root, os)
  const { ignored, notes, typeErrors, ...rest } = fields
  if (typeErrors.length) return { ok: false, error: typeErrorText(typeErrors) }
  const known = IDENTIFYING[os === 'macos' ? 'macos' : 'pc']
  if (!known.some((k) => rest.hardware[k]))
    return {
      ok: false,
      error:
        os === 'macos'
          ? '没有识别到 macOS 硬件字段（至少需要 model_identifier 或 chip_brand）'
          : '没有识别到硬件字段：macOS 至少需要 model_identifier，PC 至少需要厂商、型号或 CPU',
    }
  return {
    ok: true,
    // 名称原样带入（超过 64 个字符由表单指出，等用户改好再保存）。
    draft: { ...rest, name: rest.name || specAutoName(os, rest.hardware), os },
    ignored,
    notes,
    osGuessed: guessed,
    validateContent: JSON.stringify(validateDoc(root, os, fields)),
  }
}

function parseObject(text: string): { root: Obj } | ReadError {
  const raw = text.trim()
  if (!raw) return { ok: false, error: '请先粘贴或选择特征 JSON' }
  if (utf8Bytes(text) > DATABASE_MAX_BYTES)
    return { ok: false, error: TOO_LARGE }
  try {
    const root = objOf(JSON.parse(raw))
    return root
      ? { root }
      : { ok: false, error: '应为一个 JSON 对象（单台机器）' }
  } catch {
    return { ok: false, error: '不是合法的 JSON' }
  }
}

/**
 * 一台机器的特征 → 编辑草稿，macOS / Linux / Windows 都支持。接受三种格式：本页保存格式
 * `{name?, os?, hardware, preset?, mac_oui?}`、kin-computer `--spec-file`、特征库模板。
 *
 * 只收表单白名单字段，序列号 / UUID / MAC 等个人标识一律不进草稿；结果仍走表单校验与后端校验。
 * 显式给了但类型不对时整份拒收并列出全部字段，不改写、不落回默认值；出错只给原因，不回显原文。
 */
export function parseSpecImport(text: string): SpecRead | ReadError {
  const parsed = parseObject(text)
  return 'root' in parsed ? readSpec(parsed.root) : parsed
}

/** 分栏导入：贴某一栏的 JSON，只取这一栏的字段。`bare` 是省略外层分节名时按哪一节读。 */
export function parseSpecSection(
  text: string,
  os: CustomSpecOs,
  keys: readonly string[],
  bare?: string
): { ok: true; patch: Partial<SpecDraft>; ignored: string[] } | ReadError {
  const parsed = parseObject(text)
  if (!('root' in parsed)) return parsed
  const read = (root: Obj) => {
    const f = readFields(root, os)
    const hardware = Object.fromEntries(
      Object.entries(f.hardware).filter(([k]) => keys.includes(k))
    )
    const patch: Partial<SpecDraft> = {}
    if (Object.keys(hardware).length) patch.hardware = hardware
    if (keys.includes('mac_oui') && f.macOui) patch.macOui = f.macOui
    if (keys.includes('theme') && f.theme) patch.theme = f.theme
    if (keys.includes('locale') && f.locale) patch.locale = f.locale
    if (keys.includes('timezone') && f.timezone) patch.timezone = f.timezone
    return { f, patch, hit: Object.keys(patch).length > 0 }
  }
  let res = read(parsed.root)
  if (!res.hit && bare) res = read({ [bare]: parsed.root })
  if (res.f.typeErrors.length)
    return { ok: false, error: typeErrorText(res.f.typeErrors) }
  if (!res.hit) return { ok: false, error: '没有识别到这一栏的字段' }
  return { ok: true, patch: res.patch, ignored: res.f.ignored }
}

export type FeatureRead =
  | { kind: 'empty' }
  | { kind: 'error'; error: string }
  /** vm2api 单槽包：该去导入页。 */
  | { kind: 'package' }
  | ({ kind: 'spec' } & SpecRead)
  | { kind: 'batch'; count: number; content: string }

/** 贴进来的是什么：一台存「我的规格」，多台写进特征库。拆条规则与后端 `parse_database_input` 一致。 */
export function readFeatures(text: string): FeatureRead {
  const raw = text.trim()
  if (!raw) return { kind: 'empty' }
  if (utf8Bytes(text) > DATABASE_MAX_BYTES)
    return { kind: 'error', error: TOO_LARGE }
  let doc: unknown
  try {
    doc = JSON.parse(raw)
  } catch {
    const items: unknown[] = []
    for (const [i, line] of raw.split('\n').entries()) {
      if (!line.trim()) continue
      try {
        items.push(JSON.parse(line))
      } catch {
        return {
          kind: 'error',
          error: i ? `第 ${i + 1} 行不是合法的 JSON 对象` : '不是合法的 JSON',
        }
      }
    }
    doc = items
  }
  const root = objOf(doc)
  if ((objOf(root?.package) ?? root)?.type === 'vm2api-vm-package')
    return { kind: 'package' }
  if (root && 'profiles' in root && !Array.isArray(root.profiles))
    return { kind: 'error', error: 'profiles 应为数组' }
  const wrapped = root ? Array.isArray(root.profiles) : false
  const items = Array.isArray(doc)
    ? doc
    : wrapped
      ? (root!.profiles as unknown[])
      : [doc]
  if (!items.length) return { kind: 'error', error: '没有任何特征' }
  if (items.length > 1)
    return { kind: 'batch', count: items.length, content: text }
  const one = objOf(items[0])
  if (!one)
    return {
      kind: 'error',
      error: '应为 JSON 对象、数组、{"profiles": […]} 或 JSONL',
    }
  const spec = readSpec(one)
  if (!spec.ok) return { kind: 'error', error: spec.error }
  // 外层还有别的键时一起送检，藏在外层的密钥同样要被拒收。
  if (wrapped)
    spec.validateContent = JSON.stringify({
      ...root,
      profiles: [JSON.parse(spec.validateContent)],
    })
  return { kind: 'spec', ...spec }
}
