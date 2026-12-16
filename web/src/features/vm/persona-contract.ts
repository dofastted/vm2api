export type SlotPersonaPreset =
  'inherit' | 'official' | 'official_full' | 'zero'

const SLOT_LABELS: Record<SlotPersonaPreset, string> = {
  inherit: '跟随全局',
  official: '官方提示词',
  official_full: '完整官方提示词',
  zero: '0注入',
}

export const SLOT_PERSONA_OPTIONS: {
  value: SlotPersonaPreset
  label: string
}[] = (Object.keys(SLOT_LABELS) as SlotPersonaPreset[]).map((value) => ({
  value,
  label: SLOT_LABELS[value],
}))

export function normalizeSlotPersonaPreset(
  value: unknown,
  fallback: SlotPersonaPreset = 'inherit'
): SlotPersonaPreset {
  const raw = String(value ?? '')
    .trim()
    .toLowerCase()
  if (!raw || raw === 'inherit' || raw === 'global' || raw === 'default') {
    return 'inherit'
  }
  if (
    raw === 'official_full' ||
    raw === 'full' ||
    raw === 'agent_official' ||
    raw === 'official_303' ||
    raw === '303' ||
    raw === 'official-303'
  ) {
    return 'official_full'
  }
  if (
    raw === 'official' ||
    raw === 'official_prompt' ||
    raw === 'prompt' ||
    raw === 'agent_prompt' ||
    raw === 'cc_prompt'
  ) {
    return 'official'
  }
  if (
    raw === 'zero' ||
    raw === 'zero_inject' ||
    raw === '0' ||
    raw === '0inject' ||
    raw === '0-inject'
  ) {
    return 'zero'
  }
  return fallback
}

/** Gateway PATCH: empty string means inherit the settings-page preset. */
export function slotPersonaPatchValue(value: SlotPersonaPreset) {
  return value === 'inherit' ? '' : value
}

export function slotPersonaLabel(value: SlotPersonaPreset | null | undefined) {
  return (value && SLOT_LABELS[value]) || SLOT_LABELS.inherit
}

export type SlotPromptMaskOverride = 'inherit' | 'on' | 'off'

const SLOT_PROMPT_MASK_LABELS: Record<SlotPromptMaskOverride, string> = {
  inherit: '跟随全局 (/system)',
  on: '开启遮蔽（不计系统提示词）',
  off: '关闭遮蔽（计入真实消耗）',
}

export const SLOT_PROMPT_MASK_OPTIONS: {
  value: SlotPromptMaskOverride
  label: string
}[] = (Object.keys(SLOT_PROMPT_MASK_LABELS) as SlotPromptMaskOverride[]).map(
  (value) => ({
    value,
    label: SLOT_PROMPT_MASK_LABELS[value],
  })
)

export function normalizeSlotPromptMaskOverride(
  value: unknown,
  fallback: SlotPromptMaskOverride = 'inherit'
): SlotPromptMaskOverride {
  const raw = String(value ?? '')
    .trim()
    .toLowerCase()
  if (!raw || raw === 'inherit' || raw === 'global' || raw === 'default') {
    return 'inherit'
  }
  if (raw === 'on' || raw === 'true' || raw === '1') return 'on'
  if (raw === 'off' || raw === 'false' || raw === '0') return 'off'
  return fallback
}

export function slotPromptMaskLabel(
  value: SlotPromptMaskOverride | string | null | undefined
) {
  const norm = normalizeSlotPromptMaskOverride(value)
  return SLOT_PROMPT_MASK_LABELS[norm]
}

export function slotPromptMaskPatchValue(value: SlotPromptMaskOverride) {
  return value
}
