import { describe, expect, it } from 'vitest'
import { geminiPlanLabel } from './gemini-plan'

describe('geminiPlanLabel', () => {
  it('tells the two Ultra plans apart by tier id', () => {
    expect(
      geminiPlanLabel({ plan: 'Google AI Ultra', plan_id: 'g1-ultra-tier' })
    ).toBe('Google AI Ultra 20x')
    expect(
      geminiPlanLabel({
        plan: 'Google AI Ultra',
        plan_id: 'g1-ultra-lite-tier',
      })
    ).toBe('Google AI Ultra 5x')
  })

  it('keeps the display name for other or missing tier ids', () => {
    expect(
      geminiPlanLabel({ plan: 'Google AI Pro', plan_id: 'g1-pro-tier' })
    ).toBe('Google AI Pro')
    expect(geminiPlanLabel({ plan: 'Google AI Ultra' })).toBe('Google AI Ultra')
    expect(geminiPlanLabel({ plan: null, plan_id: null })).toBeNull()
    expect(geminiPlanLabel(null)).toBeNull()
  })

  it('falls back to the Ultra name when only the id is known', () => {
    expect(geminiPlanLabel({ plan: null, plan_id: 'g1-ultra-lite-tier' })).toBe(
      'Google AI Ultra 5x'
    )
  })
})
