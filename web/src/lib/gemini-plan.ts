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

/** 徽章里用的短名：去掉「Google AI」前缀。 */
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

/** 服务端是否隐藏了这个槽位的订阅类型（槽位本身或它的 Gemini 环境任一标记即算）。 */
export function isPlanHidden(vm: PlanHiddenSlot): boolean {
  return vm?.plan_hidden === true || vm?.gemini?.plan_hidden === true
}

/**
 * Gemini 槽位的档位文案。订阅类型被隐藏时返回 `null`，不再读取账号里残留的
 * `plan` / `plan_id`；VM 页所有显示 Gemini 档位的地方都走这里。
 */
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
