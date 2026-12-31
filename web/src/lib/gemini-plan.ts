const PLAN_SUFFIX: Record<string, string> = {
  'g1-ultra-tier': '20x',
  'g1-ultra-lite-tier': '5x',
}

type GeminiPlanAccount =
  { plan?: string | null; plan_id?: string | null } | null | undefined

export function geminiPlanLabel(account: GeminiPlanAccount): string | null {
  const plan = account?.plan?.trim() || null
  const suffix = account?.plan_id ? PLAN_SUFFIX[account.plan_id] : undefined
  if (!suffix) return plan
  const base = plan || 'Google AI Ultra'
  return base.endsWith(` ${suffix}`) ? base : `${base} ${suffix}`
}

export function compactGeminiPlanBadge(plan: string | null): string | null {
  const trimmed = String(plan || '').trim()
  if (!trimmed || trimmed === '—') return null
  return trimmed.replace(/^Google AI\s+/i, '').trim() || trimmed
}

type PlanHiddenSlot =
  | {
      plan_hidden?: boolean | null
      gemini?: { plan_hidden?: boolean | null } | null
    }
  | null
  | undefined

export function isPlanHidden(vm: PlanHiddenSlot): boolean {
  return vm?.plan_hidden === true || vm?.gemini?.plan_hidden === true
}

export function slotGeminiPlanLabel(
  vm:
    | (NonNullable<PlanHiddenSlot> & {
        gemini?: {
          account?: GeminiPlanAccount
          plan_hidden?: boolean | null
        } | null
      })
    | null
    | undefined
): string | null {
  if (!vm?.gemini || isPlanHidden(vm)) return null
  return geminiPlanLabel(vm.gemini.account)
}
