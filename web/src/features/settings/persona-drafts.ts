import type { PersonaBlock, PersonaPreset } from '@/types/panel-routing'
import {
  DEFAULT_PERSONA_TEMPLATES,
  PERSONA_PRESETS,
  canonicalPersonaCompat,
  parsePersonaTemplateLines,
  migrateLegacyOfficialTemplate,
  presetSeed,
  stringifyPersonaTemplate,
  templateOrFollowPreset,
  type RawBlock,
} from '@/lib/persona-template'

export type Compat = Record<string, unknown>
export type PersonaDrafts = Record<PersonaPreset, string>

/**
 * 内置为空的档（custom）用 official 打底，这样编辑器不会一片空白，
 * 同时预览显示的就是后端真正会回落到的模板。
 */
export function seedText<K extends string>(
  stored: unknown,
  defaults: Record<K, PersonaBlock[]>,
  key: K
): string {
  const list = (stored as Record<string, unknown> | undefined)?.[key]
  const blocks =
    Array.isArray(list) && list.length
      ? (list as RawBlock[])
      : presetSeed(defaults, key)
  return stringifyPersonaTemplate(blocks)
}

export function seedPersonaDrafts(compat: Compat): PersonaDrafts {
  const stored = canonicalPersonaCompat(compat).persona_templates
  const drafts: PersonaDrafts = {
    official: seedText(stored, DEFAULT_PERSONA_TEMPLATES, 'official'),
    official_full: seedText(stored, DEFAULT_PERSONA_TEMPLATES, 'official_full'),
    zero: seedText(stored, DEFAULT_PERSONA_TEMPLATES, 'zero'),
    custom: seedText(stored, DEFAULT_PERSONA_TEMPLATES, 'custom'),
  }
  const { blocks } = parsePersonaTemplateLines(drafts.official)
  drafts.official = stringifyPersonaTemplate(
    migrateLegacyOfficialTemplate('official', blocks)
  )
  return drafts
}

export function personaTemplatesPayload(drafts: PersonaDrafts) {
  const out: Record<string, RawBlock[]> = {}
  for (const key of PERSONA_PRESETS) {
    const { blocks } = parsePersonaTemplateLines(drafts[key])
    out[key] = templateOrFollowPreset(blocks, DEFAULT_PERSONA_TEMPLATES, key)
  }
  return out
}

export function personaDraftStoresEmpty(
  text: string,
  key: PersonaPreset
): boolean {
  const { blocks, errors } = parsePersonaTemplateLines(text)
  if (errors.length) return false
  return (
    templateOrFollowPreset(blocks, DEFAULT_PERSONA_TEMPLATES, key).length === 0
  )
}

export function personaSchemeSummary(text: string, key: PersonaPreset): string {
  const { blocks, errors } = parsePersonaTemplateLines(text)
  if (errors.length) return `${errors.length} 处错误`
  const stored = templateOrFollowPreset(blocks, DEFAULT_PERSONA_TEMPLATES, key)
  if (key === 'custom' && stored.length === 0) return '空 · 回落官方'
  if (stored.length === 0) return '内置'
  return `已改 · ${stored.length} 块`
}
