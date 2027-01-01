import type { Vm } from '@/types/panel-vm'
import { slotGeminiPlanLabel } from '@/lib/gemini-plan'
import { isCodexVm } from '@/lib/vm-kind'
import { claudeTier, teamSeat } from '@/lib/vm-status'

export type TierKey =
  | 'free'
  | 'pro'
  | 'max'
  | 'team'
  | 'enterprise'
  | 'codex'
  | 'gemini'
  | 'none'
  | 'unknown'

export type TierVisual = {
  key: TierKey
  label: string
  row: string
  badge: string
  accent?: 'pro' | 'max'
}

const NEUTRAL: TierVisual = {
  key: 'none',
  label: '—',
  row: '',
  badge: 'bg-muted text-muted-foreground',
}

const SKIN: Record<'pro' | 'max' | 'codex' | 'gemini', TierVisual> = {
  pro: {
    key: 'pro',
    label: 'Pro',
    row: 'border-l-2 border-l-[color:var(--tier-pro-border)] hover:bg-[color:var(--tier-pro-surface-hover)]',
    badge:
      'bg-[color:var(--tier-pro-solid)] text-[color:var(--tier-pro-solid-fg)]',
  },
  max: {
    key: 'max',
    label: 'Max',
    row: 'border-l-2 border-l-[color:var(--tier-max-border)] hover:bg-[color:var(--tier-max-surface-hover)]',
    badge:
      'bg-[color:var(--tier-max-solid)] text-[color:var(--tier-max-solid-fg)]',
  },
  codex: {
    key: 'codex',
    label: 'GPT',
    row: 'border-l-2 border-l-[color:var(--tier-codex-border)] hover:bg-[color:var(--tier-codex-surface-hover)]',
    badge:
      'bg-[color:var(--tier-codex-solid)] text-[color:var(--tier-codex-solid-fg)]',
  },
  gemini: {
    key: 'gemini',
    label: 'Gemini',
    row: 'border-l-2 border-l-[color:var(--tier-gemini-border)] hover:bg-[color:var(--tier-gemini-surface-hover)]',
    badge:
      'bg-[color:var(--tier-gemini-solid)] text-[color:var(--tier-gemini-solid-fg)]',
  },
}

const TEAM_SEAT_ACCENT: Record<'standard' | 'premium', 'pro' | 'max'> = {
  standard: 'pro',
  premium: 'max',
}

export function tierVisual(vm: Vm | undefined): TierVisual {
  if (vm?.gemini) {
    return {
      ...SKIN.gemini,
      label: slotGeminiPlanLabel(vm) || SKIN.gemini.label,
    }
  }
  if (isCodexVm(vm)) return SKIN.codex
  const { key, label } = claudeTier(vm)
  if (key === 'pro' || key === 'max')
    return { ...SKIN[key], label: label || SKIN[key].label }
  const seat =
    key === 'team' ? teamSeat(vm?.verified_subscription?.seat_tier) : null
  if (seat) {
    const accent = TEAM_SEAT_ACCENT[seat]
    return { ...SKIN[accent], key: 'team', label: label || 'Team', accent }
  }
  if (
    key === 'free' ||
    key === 'team' ||
    key === 'enterprise' ||
    key === 'unknown'
  )
    return { ...NEUTRAL, key, label: label || '未识别' }
  return NEUTRAL
}
