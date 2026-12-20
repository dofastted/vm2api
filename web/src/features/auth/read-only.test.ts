import { describe, expect, it } from 'vitest'
import { READ_ONLY_ROLE, isReadOnlyRole } from './read-only'

describe('read-only panel roles', () => {
  it('treats gemini_viewer and pool_viewer as read-only', () => {
    expect(READ_ONLY_ROLE).toBe('gemini_viewer')
    expect(isReadOnlyRole('gemini_viewer')).toBe(true)
    expect(isReadOnlyRole('pool_viewer')).toBe(true)
  })

  it('keeps operator roles and unknown values writable', () => {
    for (const role of ['admin', 'super', 'user', '', null, undefined]) {
      expect(isReadOnlyRole(role)).toBe(false)
    }
  })

  it('matches the role string exactly', () => {
    expect(isReadOnlyRole('Gemini_Viewer')).toBe(false)
    expect(isReadOnlyRole(' pool_viewer')).toBe(false)
  })
})
