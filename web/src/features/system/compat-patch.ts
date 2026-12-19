import {
  personaInjectFromPreset,
  personaPresetFromCompat,
} from '@/lib/persona-template'
import {
  anthropicBrandConfigFromRouting,
  normalizeAnthropicBrandConfig,
  type AnthropicBrandSanitizerConfig,
} from './anthropic-brand'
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
  geminiWafConfigFromRouting,
  normalizeGeminiWafConfig,
  setCragGeminiPersona,
  setCragGeminiUsageMask,
  type GeminiWafSanitizerConfig,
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

/**
 * 系统提示词页保存体：只发 `compatibility` 里改过的键。PUT /routing 按段合并、
 * compatibility 内再浅合并，整份回写会把别处（设置页、其它标签）改过的值回滚。
 * 仅切换 Google 回包遮罩时跳过内核同步字段，其他保存照旧携带 persona_preset / persona_inject。
 */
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
    // Send the normalized bare tag (angle brackets stripped). Invalid/reserved drafts are blocked
    // earlier by `cragGeminiPromptProblem`, and the server re-validates fail-closed.
    full.craggemini_system_prompt_tag =
      cragGeminiSystemPromptTagFromCompat(draft)
  }
  if (
    Object.prototype.hasOwnProperty.call(
      draft,
      'craggemini_custom_agent_profile'
    )
  ) {
    // Send the trimmed custom agent name (blank restores default `coding-agent`). Invalid drafts
    // are blocked earlier by `cragGeminiPromptProblem`, and the server re-validates fail-closed.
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

/**
 * 组装 PUT /api/panel/routing 保存体：
 * 始终携带 `compatibility` 差分；仅当 `gemini.waf_sanitizer` 或 `anthropic.brand_sanitizer`
 * 相对服务端快照发生变化时，才分别附加对应子段，避免误写其它子段或多余字段。
 */
export function systemPromptSaveBody(
  draft: Record<string, unknown>,
  server: Record<string, unknown> | undefined
): {
  compatibility: Compat
  gemini?: { waf_sanitizer: GeminiWafSanitizerConfig }
  anthropic?: { brand_sanitizer: AnthropicBrandSanitizerConfig }
} {
  const body: {
    compatibility: Compat
    gemini?: { waf_sanitizer: GeminiWafSanitizerConfig }
    anthropic?: { brand_sanitizer: AnthropicBrandSanitizerConfig }
  } = compatibilityPatch(
    (draft.compatibility as Compat | undefined) || {},
    server?.compatibility as Compat | undefined
  )
  const draftGemini =
    draft.gemini &&
    typeof draft.gemini === 'object' &&
    !Array.isArray(draft.gemini)
      ? (draft.gemini as Record<string, unknown>)
      : undefined
  if (
    draftGemini &&
    Object.prototype.hasOwnProperty.call(draftGemini, 'waf_sanitizer')
  ) {
    const nextWaf = normalizeGeminiWafConfig(draftGemini.waf_sanitizer)
    const prevWaf = geminiWafConfigFromRouting(server)
    if (JSON.stringify(nextWaf) !== JSON.stringify(prevWaf)) {
      body.gemini = { waf_sanitizer: nextWaf }
    }
  }
  const draftAnthropic =
    draft.anthropic &&
    typeof draft.anthropic === 'object' &&
    !Array.isArray(draft.anthropic)
      ? (draft.anthropic as Record<string, unknown>)
      : undefined
  if (
    draftAnthropic &&
    Object.prototype.hasOwnProperty.call(draftAnthropic, 'brand_sanitizer')
  ) {
    const nextBrand = normalizeAnthropicBrandConfig(
      draftAnthropic.brand_sanitizer
    )
    const prevBrand = anthropicBrandConfigFromRouting(server)
    if (JSON.stringify(nextBrand) !== JSON.stringify(prevBrand)) {
      body.anthropic = { brand_sanitizer: nextBrand }
    }
  }
  return body
}

function asRecord(value: unknown): Record<string, unknown> | undefined {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : undefined
}

function jsonEq(a: unknown, b: unknown): boolean {
  return JSON.stringify(a) === JSON.stringify(b)
}

/**
 * 将服务端最新 `routing.data` 合并到本地 `draft`：
 * - 保存成功后传 `submittedDraft`：凡自点击保存起未再被用户修改的字段，直接采用服务端规范化结果
 *   （例如 `<audit_tag>` 规范化为 `audit_tag`），消除保存后仍显示未保存的假脏状态；
 * - 后台刷新（`submittedDraft == null`）：仅同步未改动（与旧服务端一致）的字段，保留用户未保存草稿。
 */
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
    // Undo can remove the field on a legacy draft. Once the submitted preset is
    // persisted, omission no longer reverses it in a shallow PUT patch.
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
    // A save or background refresh can change the other preset independently.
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
