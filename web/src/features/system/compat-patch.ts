import {
  personaInjectFromPreset,
  personaPresetFromCompat,
} from '@/lib/persona-template'
import {
  CRAGGEMINI_PERSONA_PRESETS,
  GOOGLE_USAGE_MASK_FIELD,
  cragGeminiCustomAgentProfileFromCompat,
  cragGeminiInboundModeFromCompat,
  cragGeminiPersonaFromCompat,
  cragGeminiSystemPlacementFromCompat,
  cragGeminiSystemPromptRulesFromCompat,
  cragGeminiSystemPromptTagFromCompat,
  cragGeminiUsageMaskEnabled,
  setCragGeminiPersona,
  setCragGeminiUsageMask,
} from './google-prompt'
import { anthropicPresetLabel } from './prompt-presentation'

type Compat = Record<string, unknown>
export type SystemPromptBrand = 'anthropic' | 'google'

export function systemPromptSaveToast(
  brand: SystemPromptBrand,
  compat: Compat | undefined,
  sync?: { updated?: number } | null
): string {
  if (brand === 'google') {
    if (cragGeminiPersonaFromCompat(compat) === 'zero') {
      return '已保存 · Google · 零注入'
    }
    const inboundMode = cragGeminiInboundModeFromCompat(compat)
    const placement = cragGeminiSystemPlacementFromCompat(compat)
    const inboundSuffix =
      inboundMode === 'strict_pure'
        ? ' · 严格纯净'
        : inboundMode === 'keyword_replace'
          ? ' · 关键字过滤'
          : ''
    const placementSuffix =
      inboundMode !== 'strict_pure' && placement === 'contents'
        ? ' · 首条用户消息内嵌'
        : ''
    return `已保存 · Google · 官方提示词${inboundSuffix}${placementSuffix}`
  }
  const label = anthropicPresetLabel(personaPresetFromCompat(compat))
  if (sync && typeof sync.updated === 'number') {
    const detail =
      sync.updated > 0 ? `已热更新 ${sync.updated} 个槽` : '配置已同步'
    return `已保存 · Anthropic · ${label} · ${detail}`
  }
  return `已保存 · Anthropic · ${label}`
}

export function compatibilityPatch(
  draft: Compat,
  server: Compat | undefined
): { compatibility: Compat } {
  const preset = personaPresetFromCompat(draft)
  const serverPreset = personaPresetFromCompat(server)
  const transitioningToZero = preset === 'zero' && serverPreset !== 'zero'
  const full: Compat = {
    ...draft,
    persona_preset: preset,
    persona_inject: personaInjectFromPreset(preset, draft.persona_inject),
  }
  if (
    transitioningToZero &&
    (!Object.prototype.hasOwnProperty.call(
      draft,
      'craggemini_persona_preset'
    ) ||
      draft.craggemini_persona_preset === undefined)
  ) {
    full.craggemini_persona_preset = 'zero'
  }
  if (
    Object.prototype.hasOwnProperty.call(
      draft,
      'craggemini_inbound_system_mode'
    )
  ) {
    full.craggemini_inbound_system_mode = cragGeminiInboundModeFromCompat(draft)
  }
  if (
    Object.prototype.hasOwnProperty.call(draft, 'craggemini_system_placement')
  ) {
    full.craggemini_system_placement =
      cragGeminiSystemPlacementFromCompat(draft)
  }
  if (
    Object.prototype.hasOwnProperty.call(draft, 'craggemini_system_prompt_tag')
  ) {
    full.craggemini_system_prompt_tag =
      cragGeminiSystemPromptTagFromCompat(draft)
  }
  if (
    Object.prototype.hasOwnProperty.call(
      draft,
      'craggemini_custom_agent_profile'
    )
  ) {
    full.craggemini_custom_agent_profile =
      cragGeminiCustomAgentProfileFromCompat(draft)
  }
  if (
    Object.prototype.hasOwnProperty.call(
      draft,
      'craggemini_system_prompt_rules'
    )
  ) {
    full.craggemini_system_prompt_rules =
      cragGeminiSystemPromptRulesFromCompat(draft)
  }
  delete full.crag_persona_preset
  const out: Compat = {}
  if (GOOGLE_USAGE_MASK_FIELD in draft) {
    const changes: Record<string, boolean> = {}
    for (const key of CRAGGEMINI_PERSONA_PRESETS) {
      const enabled = cragGeminiUsageMaskEnabled(draft, key)
      if (enabled !== cragGeminiUsageMaskEnabled(server, key))
        changes[key] = enabled
    }
    if (Object.keys(changes).length) {
      out[GOOGLE_USAGE_MASK_FIELD] = changes
      if (
        Object.keys(draft).every(
          (key) =>
            key === GOOGLE_USAGE_MASK_FIELD || jsonEq(draft[key], server?.[key])
        )
      ) {
        return { compatibility: out }
      }
    }
    delete full[GOOGLE_USAGE_MASK_FIELD]
  }
  for (const [key, value] of Object.entries(full)) {
    if (JSON.stringify(value) !== JSON.stringify(server?.[key]))
      out[key] = value
  }
  out.persona_preset = full.persona_preset
  out.persona_inject = full.persona_inject
  if (transitioningToZero) {
    out.craggemini_persona_preset = cragGeminiPersonaFromCompat(full)
  }
  return { compatibility: out }
}

function asRecord(value: unknown): Record<string, unknown> | undefined {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : undefined
}

function jsonEq(a: unknown, b: unknown): boolean {
  return JSON.stringify(a) === JSON.stringify(b)
}

function mergeObjectKeys(
  prevObj: Record<string, unknown>,
  baseObj: Record<string, unknown> | undefined,
  nextObj: Record<string, unknown> | undefined,
  onSpecial?: (key: string) => unknown
): Record<string, unknown> {
  const out: Record<string, unknown> = {}
  const keys = new Set([...Object.keys(nextObj ?? {}), ...Object.keys(prevObj)])
  for (const k of keys) {
    const special = onSpecial?.(k)
    if (special !== undefined) {
      out[k] = special
      continue
    }
    if (jsonEq(prevObj[k], baseObj?.[k])) {
      if (nextObj && Object.prototype.hasOwnProperty.call(nextObj, k)) {
        out[k] = nextObj[k]
      }
    } else {
      out[k] = prevObj[k]
    }
  }
  return out
}

export function mergeRoutingDraftFromServer({
  prevDraft,
  prevServer,
  nextServer,
  submittedDraft,
}: {
  prevDraft: Record<string, unknown>
  prevServer?: Record<string, unknown>
  nextServer: Record<string, unknown>
  submittedDraft?: Record<string, unknown> | null
}): Record<string, unknown> {
  if (Object.keys(prevDraft).length === 0) return nextServer
  const baseline = submittedDraft ?? prevServer
  if (!baseline || jsonEq(prevDraft, baseline)) return nextServer

  return mergeObjectKeys(prevDraft, baseline, nextServer, (key) => {
    if (key !== 'compatibility') return undefined
    const prevCompat = asRecord(prevDraft.compatibility)
    const nextCompat = asRecord(nextServer.compatibility)
    if (!prevCompat) return nextCompat
    const baseCompat = asRecord(baseline.compatibility)
    let merged = mergeObjectKeys(prevCompat, baseCompat, nextCompat)
    if (
      submittedDraft &&
      prevCompat.craggemini_persona_preset === undefined &&
      baseCompat?.craggemini_persona_preset !== undefined
    ) {
      merged = setCragGeminiPersona(
        merged,
        cragGeminiPersonaFromCompat(prevCompat),
        nextCompat
      )
    }
    let masks = nextCompat ?? {}
    for (const preset of CRAGGEMINI_PERSONA_PRESETS) {
      const enabled = cragGeminiUsageMaskEnabled(prevCompat, preset)
      if (enabled !== cragGeminiUsageMaskEnabled(baseCompat, preset)) {
        masks = setCragGeminiUsageMask(masks, preset, enabled, nextCompat)
      }
    }
    if (GOOGLE_USAGE_MASK_FIELD in masks) {
      merged[GOOGLE_USAGE_MASK_FIELD] = masks[GOOGLE_USAGE_MASK_FIELD]
    } else {
      delete merged[GOOGLE_USAGE_MASK_FIELD]
    }
    return merged
  })
}

export function buildStableRuleKeys(
  rules: ReadonlyArray<{ id?: string | null }>,
  fallbackPrefix: string
): string[] {
  const seen = new Map<string, number>()
  return rules.map((rule) => {
    const base = rule.id?.trim() || fallbackPrefix
    const count = (seen.get(base) ?? 0) + 1
    seen.set(base, count)
    return count === 1 ? base : `${base}::${count}`
  })
}

export function isReplacementRuleProblem(problem: string | null): boolean {
  return Boolean(problem && problem.includes('替换内容超过'))
}
