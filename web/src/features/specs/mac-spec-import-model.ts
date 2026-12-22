import { MAC_FIELDS, type SpecDraft } from './custom-spec-model'

/** 导入 macOS 特征值的上限（UTF-8 字节；粘贴与选文件同口径，远小于数据库的 2 MiB）。 */
export const MAC_SPEC_IMPORT_MAX_BYTES = 64 * 1024

/** 文本按 UTF-8 计的字节数（与 `File.size` 同口径）。 */
export function utf8Bytes(text: string): number {
  return new TextEncoder().encode(text).length
}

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
 *
 * 省略（键不存在；系统字段以外的 null 也算省略）与显式填了非法值分开处理：显式值类型不对时整份拒收并列出全部字段，
 * 不改写、不落回默认值；值的格式 / 长度（如名称超过 64 个字符）原样带入，由表单字段校验在保存前指出。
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
  if (utf8Bytes(text) > MAC_SPEC_IMPORT_MAX_BYTES)
    return { ok: false, error: '内容超过 64 KiB 上限' }
  let doc: unknown
  try {
    doc = JSON.parse(raw.replace(/^\uFEFF/, ''))
  } catch {
    return { ok: false, error: '不是合法的 JSON' }
  }
  const root = objOf(doc)
  if (!root) return { ok: false, error: '应为一个 JSON 对象（单台机器）' }
  // 系统：可省略；一旦写了就必须是字符串 macos / darwin（与后端 normalize_computer_os 同口径）。
  for (const k of ['os', 'target_guest_os']) {
    if (!(k in root)) continue
    const v = root[k]
    if (typeof v !== 'string')
      return { ok: false, error: `${k} 应为字符串 macos` }
    const os = v.trim().toLowerCase()
    if (os !== 'macos' && os !== 'darwin')
      return {
        ok: false,
        error: '这份特征值不是 macOS（os 应为 macos），请到 PC 规格手动填写',
      }
  }

  // 显式给了但类型不对的字段：先全部读完，最后统一拒收。
  const typeErrors: string[] = []
  const ignored: string[] = []
  const wantScalar = (path: string) => typeErrors.push(`${path} 应为文字或数字`)
  const wantText = (path: string) => typeErrors.push(`${path} 应为字符串`)
  const wantObject = (path: string) => typeErrors.push(`${path} 应为对象`)

  // ① 有 hardware 对象：本页保存格式；② 否则按 kin-computer --spec-file 平铺格式读。
  if (root.hardware != null && !objOf(root.hardware)) wantObject('hardware')
  const hwSrc = objOf(root.hardware)
  const src = hwSrc ?? root
  const hwPath = hwSrc ? 'hardware.' : ''
  const rootMeta = new Set(
    hwSrc
      ? ['name', 'os', 'target_guest_os', 'hardware', 'preset', 'mac_oui']
      : [
          'name',
          'os',
          'target_guest_os',
          'hardware',
          'mac_oui',
          ...SPEC_PRESET_KEYS,
        ]
  )
  const allowed = new Set(MAC_FIELDS.map((f) => f.key))
  const hardware: Record<string, string> = {}
  const put = (key: string, value: unknown, path: string) => {
    if (value == null) return
    const s = scalarText(value)
    if (s == null) wantScalar(path)
    else if (s && !(key in hardware)) hardware[key] = s
  }
  // 表单字段名优先；kin-computer 别名只补空缺（映射与后端 spec_input_from_kin 同口径）。
  for (const [k, v] of Object.entries(src)) {
    if (allowed.has(k)) put(k, v, hwPath + k)
  }
  for (const [k, v] of Object.entries(src)) {
    if (allowed.has(k) || (!hwSrc && rootMeta.has(k))) continue
    if (k === 'cores') {
      if (v == null) continue
      const c = objOf(v)
      if (!c) {
        wantObject(hwPath + k)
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

  const presetPath = hwSrc ? 'preset.' : ''
  let presetSrc: Obj = root
  if (hwSrc) {
    if (root.preset != null && !objOf(root.preset)) wantObject('preset')
    presetSrc = objOf(root.preset) ?? {}
    for (const k of Object.keys(presetSrc))
      if (!SPEC_PRESET_KEYS.includes(k)) ignored.push(`preset.${k}`)
  }
  const textOf = (obj: Obj, k: string, path: string) => {
    const v = obj[k]
    if (v == null) return ''
    if (typeof v !== 'string') {
      wantText(path)
      return ''
    }
    return v.trim()
  }
  const theme = textOf(presetSrc, 'theme', presetPath + 'theme')
  const locale = textOf(presetSrc, 'locale', presetPath + 'locale')
  const timezone = textOf(presetSrc, 'timezone', presetPath + 'timezone')
  const name = textOf(root, 'name', 'name')
  const macOui = textOf(root, 'mac_oui', 'mac_oui')

  if (typeErrors.length)
    return {
      ok: false,
      error: `字段类型不对，改正后再导入：${typeErrors.join('；')}`,
    }
  if (!hardware.model_identifier && !hardware.chip_brand)
    return {
      ok: false,
      error:
        '没有识别到 macOS 硬件字段（至少需要 model_identifier 或 chip_brand）',
    }
  if (theme && theme !== 'light' && theme !== 'dark')
    ignored.push(`${presetPath}theme（只支持 light / dark）`)
  return {
    ok: true,
    ignored: [...new Set(ignored)].sort(),
    draft: {
      // 名称原样带入（超过 64 个字符由表单指出，等用户改好再保存）。
      name: name || fallbackName,
      os: 'macos',
      hardware,
      theme: theme === 'light' || theme === 'dark' ? theme : '',
      // 语言 / 时区原样带入，不合规由表单校验指出，不静默丢弃。
      locale,
      timezone,
      macOui,
    },
  }
}
