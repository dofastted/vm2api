import presets from '../../../../src/lib/gemini/prompt-presets.json'
import type { PromptRewriteRule } from './google-prompt'

type Compat = Record<string, unknown>

export function defaultPromptPresets(): PromptRewriteRule[] {
  return (presets as PromptRewriteRule[]).map((rule) => ({ ...rule }))
}

export function promptRulesFromCompat(compat: Compat): PromptRewriteRule[] {
  const rules = compat.craggemini_prompt_rewrite_rules
  return rules == null
    ? defaultPromptPresets()
    : Array.isArray(rules)
      ? rules
      : []
}

export function promptRewriteOrderFromCompat(compat: Compat): string {
  return String(
    compat.craggemini_prompt_rewrite_order ||
      (compat.craggemini_prompt_rewrite_rules == null
        ? 'before_identity'
        : 'after_identity')
  )
}
