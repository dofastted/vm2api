/**
 * system 提示词页的开关读写与出站预览。
 *
 * 取值顺序和缺省值对齐网关（`gateway-platform/src/cc_native.rs` 的
 * `from_routing_compat`、`gateway-upstream/src/unified/dispatch.rs`），抄错不会
 * 报错，只会让页面和实际请求对不上。预览只用于展示，不参与任何请求。
 */
import type { PersonaPreset } from '@/types/panel-routing'

type Compat = Record<string, unknown>

export const CLI_IDENTITY =
  "You are Claude Code, Anthropic's official CLI for Claude."

const DEFAULT_PERSONA_PRESET: PersonaPreset = 'official_full'
/** 只读兼容别名；不再作为可选档位展示。 */
const OFFICIAL_303_PRESET = 'official_303'

const PERSONA_PRESET_LABELS: Record<PersonaPreset, string> = {
  official: '官方提示词',
  official_full: '完整官方提示词',
  zero: '0注入',
  custom: '自定义',
}

function normalizePersonaPreset(value: unknown): PersonaPreset {
  const raw = String(value ?? '')
    .trim()
    .toLowerCase()
  if (
    raw === 'official_full' ||
    raw === 'full' ||
    raw === 'agent_official' ||
    raw === OFFICIAL_303_PRESET ||
    raw === '303' ||
    raw === 'official-303'
  )
    return 'official_full'
  if (
    raw === 'official' ||
    raw === 'official_prompt' ||
    raw === 'prompt' ||
    raw === 'agent_prompt' ||
    raw === 'cc_prompt'
  )
    return 'official'
  if (
    raw === 'zero' ||
    raw === 'zero_inject' ||
    raw === '0' ||
    raw === '0inject' ||
    raw === '0-inject'
  )
    return 'zero'
  if (raw === 'custom' || raw === 'diy' || raw === 'manual') return 'custom'
  return DEFAULT_PERSONA_PRESET
}

export function personaPresetLabel(preset: PersonaPreset): string {
  return PERSONA_PRESET_LABELS[normalizePersonaPreset(preset)]
}

/** legacy persona_inject → preset。rewrite / overwrite / append / none 都落 custom。 */
function personaPresetFromLegacyMode(mode: unknown): PersonaPreset {
  const raw = String(mode ?? '')
    .trim()
    .toLowerCase()
  if (!raw) return DEFAULT_PERSONA_PRESET
  if (
    raw === 'official_prompt' ||
    raw === 'prompt' ||
    raw === 'agent_prompt' ||
    raw === 'cc_prompt'
  )
    return 'official'
  if (
    raw === 'zero' ||
    raw === 'zero_inject' ||
    raw === '0inject' ||
    raw === '0-inject'
  )
    return 'zero'
  return 'custom'
}

/** 页面上会改写的按档开关字段。 */
const PRESET_FLAG_FIELDS = [
  'persona_env_presets',
  'model_env_extra_presets',
  'persona_env_instructions_presets',
  'persona_timezone_presets',
  'persona_locale_presets',
  'persona_guidance_presets',
  'usage_passthrough_presets',
] as const

export type PresetFlagField = (typeof PRESET_FLAG_FIELDS)[number]

/** 退役的 official_303 档位与开关在读取时归并到 official_full。 */
export function canonicalPersonaCompat<T extends Compat>(
  compat: T | undefined
): T {
  if (!compat || typeof compat !== 'object' || Array.isArray(compat))
    return (compat ?? {}) as T
  const next: Compat = { ...compat }
  if (
    typeof compat.persona_preset === 'string' &&
    [OFFICIAL_303_PRESET, '303', 'official-303'].includes(
      compat.persona_preset.trim().toLowerCase()
    )
  ) {
    next.persona_preset = 'official_full'
  }
  for (const field of ['persona_block_presets', ...PRESET_FLAG_FIELDS]) {
    const map = compat[field]
    if (
      !map ||
      typeof map !== 'object' ||
      Array.isArray(map) ||
      !Object.prototype.hasOwnProperty.call(map, OFFICIAL_303_PRESET)
    )
      continue
    const copy = { ...(map as Compat) }
    if (!Object.prototype.hasOwnProperty.call(copy, 'official_full'))
      copy.official_full = copy[OFFICIAL_303_PRESET]
    delete copy[OFFICIAL_303_PRESET]
    next[field] = copy
  }
  return next as T
}

/** 没写 persona_preset 时，依次回落 legacy persona_inject → crag_persona_preset → 默认档。 */
export function personaPresetFromCompat(
  compat: Compat | undefined
): PersonaPreset {
  const canonical = canonicalPersonaCompat(compat)
  const stored = String(canonical?.persona_preset ?? '').trim()
  if (stored) return normalizePersonaPreset(stored)
  const legacyInject = String(canonical?.persona_inject ?? '').trim()
  if (legacyInject) return personaPresetFromLegacyMode(legacyInject)
  const legacyCrag = String(canonical?.crag_persona_preset ?? '').trim()
  if (legacyCrag) return normalizePersonaPreset(legacyCrag)
  return DEFAULT_PERSONA_PRESET
}

/** 三档写回对应 inject。custom 才保留未知旧值，避免把完整官方提示词折成 rewrite。 */
export function personaInjectFromPreset(
  preset: PersonaPreset,
  legacy: unknown
): string {
  const key = normalizePersonaPreset(preset)
  if (key === 'official') return 'official_prompt'
  if (key === 'official_full') return 'official_full'
  if (key === 'zero') return 'zero'
  return String(legacy ?? '').trim() || 'rewrite'
}

/* ── 按档开关 ──────────────────────────────────────────────── */

function asMap(value: unknown): Compat {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? (value as Compat)
    : {}
}

/** `compat[field][preset]`；没写或不是布尔时返回 undefined。 */
function storedFlag(
  compat: Compat | undefined,
  field: string,
  preset: PersonaPreset
): boolean | undefined {
  const value = asMap(canonicalPersonaCompat(compat)?.[field])[preset]
  return typeof value === 'boolean' ? value : undefined
}

export type SectionId = 'harness' | 'guidance' | 'env'

function storedSection(
  compat: Compat | undefined,
  preset: PersonaPreset,
  id: SectionId
): boolean | undefined {
  const blocks = asMap(canonicalPersonaCompat(compat)?.persona_block_presets)
  const value = asMap(blocks[preset])[id]
  return typeof value === 'boolean' ? value : undefined
}

/** 只有官方两档看段落开关；0注入和自定义由网关固定为全部关闭。 */
function isOfficialPreset(preset: PersonaPreset): boolean {
  return preset === 'official' || preset === 'official_full'
}

/** 环境段里的子开关。任何一个显式打开，环境段就会发送。 */
const ENV_SUB_FIELDS = [
  'persona_env_instructions_presets',
  'persona_timezone_presets',
  'persona_locale_presets',
  'model_env_extra_presets',
] as const

function presetFlagDefault(
  field: PresetFlagField,
  preset: PersonaPreset,
  compat?: Compat
): boolean {
  const key = normalizePersonaPreset(preset)
  if (field === 'persona_env_presets' || field === 'persona_guidance_presets') {
    return key === 'official_full'
  }
  // 时区和语言：只要环境段会发送，网关就默认带上。
  if (
    field === 'persona_timezone_presets' ||
    field === 'persona_locale_presets'
  ) {
    return (
      isOfficialPreset(key) &&
      (storedSection(compat, key, 'env') !== false ||
        ENV_SUB_FIELDS.some(
          (other) => other !== field && storedFlag(compat, other, key) === true
        ))
    )
  }
  return false
}

export function presetFlagEnabled(
  compat: Compat | undefined,
  field: PresetFlagField,
  preset: PersonaPreset
): boolean {
  const key = normalizePersonaPreset(preset)
  return storedFlag(compat, field, key) ?? presetFlagDefault(field, key, compat)
}

/** 段落缺省值（`persona_block_presets` 没写这一项时）。 */
function sectionFallback(
  compat: Compat | undefined,
  preset: PersonaPreset,
  id: SectionId
): boolean {
  if (id === 'env') return true
  const field =
    id === 'harness' ? 'persona_harness_presets' : 'persona_guidance_presets'
  return storedFlag(compat, field, preset) ?? preset === 'official_full'
}

export function isPresetSectionEnabled(
  compat: Compat | undefined,
  preset: PersonaPreset,
  id: SectionId
): boolean {
  const key = normalizePersonaPreset(preset)
  if (!isOfficialPreset(key)) return false
  return storedSection(compat, key, id) ?? sectionFallback(compat, key, id)
}

/** 环境总开关。 */
export function isPresetEnvEnabled(
  compat: Compat | undefined,
  preset: PersonaPreset
): boolean {
  const key = normalizePersonaPreset(preset)
  return (
    isOfficialPreset(key) &&
    presetFlagEnabled(compat, 'persona_env_presets', key)
  )
}

/** 环境段是否真的发送：总开关打开，且运行环境或任一子开关打开。 */
export function isPresetEnvSent(
  compat: Compat | undefined,
  preset: PersonaPreset
): boolean {
  const key = normalizePersonaPreset(preset)
  return (
    isPresetEnvEnabled(compat, key) &&
    (isPresetSectionEnabled(compat, key, 'env') ||
      ENV_SUB_FIELDS.some((field) => storedFlag(compat, field, key) === true))
  )
}

/**
 * 只改当前档这一个值，其他档和其他键原样保留。改回缺省值且服务端本来没有
 * 这一项时删掉，避免无意义的 dirty。
 */
export function setPresetFlag(
  compat: Compat,
  field: PresetFlagField,
  preset: PersonaPreset,
  on: boolean,
  server: Compat | undefined
): Compat {
  const key = normalizePersonaPreset(preset)
  const map = { ...asMap(compat[field]) }
  if (
    storedFlag(server, field, key) === undefined &&
    on === presetFlagDefault(field, key, compat)
  )
    delete map[key]
  else map[key] = on
  const next = { ...compat }
  if (!Object.keys(map).length && server?.[field] === undefined)
    delete next[field]
  else next[field] = map
  return next
}

/** 核心提示词 / 行为指引 / 运行环境。行为指引同时写旧的 persona_guidance_presets。 */
export function setPresetSection(
  compat: Compat,
  preset: PersonaPreset,
  id: SectionId,
  on: boolean,
  server: Compat | undefined
): Compat {
  const key = normalizePersonaPreset(preset)
  const base =
    id === 'guidance'
      ? setPresetFlag(compat, 'persona_guidance_presets', key, on, server)
      : compat
  const blocks = { ...asMap(base.persona_block_presets) }
  const selected = { ...asMap(blocks[key]) }
  if (
    storedSection(server, key, id) === undefined &&
    on === sectionFallback(base, key, id)
  )
    delete selected[id]
  else selected[id] = on
  if (Object.keys(selected).length) blocks[key] = selected
  else delete blocks[key]
  const next = { ...base }
  if (
    !Object.keys(blocks).length &&
    server?.persona_block_presets === undefined
  )
    delete next.persona_block_presets
  else next.persona_block_presets = blocks
  return next
}

/* ── 仅预览 ────────────────────────────────────────────────── */

/** 请求级内容在预览里用可辨认的占位，不是真实文本。 */
export const PREVIEW_CALLER_SYSTEM = '‹调用方 system›'

export type SystemPreviewBlock = {
  id: string
  text: string
  ttl: string
  scope: string
  region: 'system' | 'messages · role=system' | 'messages · 首条 user'
}

/**
 * 按当前开关列出网关会发给上游的提示词段。`vars` 是
 * `/api/panel/persona/preview-vars` 给的官方文本。0注入计费头里的身份字段
 * 沿用页面原有做法，不显示。
 */
export function previewSystemBlocks(
  compat: Compat,
  preset: PersonaPreset,
  vars: Record<string, string>,
  { timezone, withCaller }: { timezone: string; withCaller: boolean }
): SystemPreviewBlock[] {
  const key = normalizePersonaPreset(preset)
  const out: SystemPreviewBlock[] = []
  const push = (
    id: string,
    text: string | undefined,
    region: SystemPreviewBlock['region'] = 'system',
    scope = ''
  ) => {
    if (text?.trim()) out.push({ id, text, ttl: '', scope, region })
  }

  const version = vars.cli_version?.trim() || '2.1.321'
  const entrypoint = compat.cc_entrypoint === 'sdk-cli' ? 'sdk-cli' : 'cli'
  const billing = `x-anthropic-billing-header: cc_version=${version}; cc_entrypoint=${entrypoint}; cch=00000;`
  push('billing', billing)

  if (!isOfficialPreset(key)) {
    if (withCaller) push('caller_system', PREVIEW_CALLER_SYSTEM)
    return out
  }

  push('identity', CLI_IDENTITY)
  if (isPresetSectionEnabled(compat, key, 'harness'))
    push('harness', vars.harness_303, 'system', 'global')
  if (isPresetSectionEnabled(compat, key, 'guidance'))
    push('guidance', vars.guidance_303)

  if (isPresetEnvSent(compat, key)) {
    const on = (field: PresetFlagField) => presetFlagEnabled(compat, field, key)
    const region = 'messages · role=system'
    push('env', vars.env_303, region)
    if (on('model_env_extra_presets'))
      push('env_extra', vars.model_sentence, region)
    if (on('persona_env_instructions_presets'))
      push('env_instructions', vars.env_instructions_303, region)
    if (on('persona_timezone_presets'))
      push('env_timezone', ` - Timezone: ${timezone}`, region)
    if (on('persona_locale_presets'))
      push('env_locale', vars.env_locale || ' - Language: en-US', region)
  }

  if (withCaller) {
    push(
      'caller_system',
      `<system-reminder>\n${PREVIEW_CALLER_SYSTEM}\n</system-reminder>\n`,
      'messages · 首条 user'
    )
  }
  return out
}

const TOKEN_CHAR_DIVISOR = 3

export function estimateTokens(text: string): number {
  return text ? Math.ceil(text.length / TOKEN_CHAR_DIVISOR) : 0
}
