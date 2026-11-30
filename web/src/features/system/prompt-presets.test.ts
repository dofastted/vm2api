import { expect, it } from 'vitest'
import { cragGeminiPromptProblem } from './google-prompt'
import {
  defaultPromptPresets,
  promptRulesFromCompat,
  promptRewriteOrderFromCompat,
} from './prompt-presets'

it('uses valid enabled defaults only for absent rules and returns independent copies', () => {
  const defaults = defaultPromptPresets()
  expect(defaults).toHaveLength(12)
  expect(
    defaults.every(
      (rule) => rule.enabled && rule.inlineCode && rule.matching === 'glob'
    )
  ).toBe(true)
  expect(
    cragGeminiPromptProblem({ craggemini_prompt_rewrite_rules: defaults })
  ).toBeNull()
  expect(promptRulesFromCompat({})).toEqual(defaults)
  expect(
    promptRulesFromCompat({ craggemini_prompt_rewrite_rules: null })
  ).toEqual(defaults)
  defaults[0].replacement = 'changed'
  expect(defaultPromptPresets()[0].replacement).not.toBe('changed')
  expect(
    promptRulesFromCompat({ craggemini_prompt_rewrite_rules: [] })
  ).toEqual([])
  const saved = [{ ...defaults[0], enabled: false }]
  expect(
    promptRulesFromCompat({ craggemini_prompt_rewrite_rules: saved })
  ).toEqual(saved)
  expect(promptRewriteOrderFromCompat({})).toBe('before_identity')
  expect(
    promptRewriteOrderFromCompat({ craggemini_prompt_rewrite_rules: saved })
  ).toBe('after_identity')
  expect(
    promptRewriteOrderFromCompat({
      craggemini_prompt_rewrite_order: 'after_identity',
    })
  ).toBe('after_identity')
})
