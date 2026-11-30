// Google reports every Ultra plan as "Google AI Ultra"; only the tier id separates them.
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
