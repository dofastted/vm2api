import { describe, expect, it } from 'vitest'
import { isViewerRole, viewerViews } from './roles'

describe('AFO viewer roles', () => {
  it('identifies viewer roles by exact match', () => {
    expect(isViewerRole('gemini_viewer')).toBe(true)
    expect(isViewerRole('pool_viewer')).toBe(true)
    for (const role of [
      'Gemini_Viewer',
      ' pool_viewer',
      '',
      null,
      undefined,
      'admin',
      'user',
    ]) {
      expect(isViewerRole(role)).toBe(false)
    }
  })

  it('caps viewer views at vm / logs', () => {
    expect(viewerViews(undefined)).toEqual(['vm', 'logs'])
    expect(viewerViews(['vm', 'users', 'logs', 'gemini-audit'])).toEqual([
      'vm',
      'logs',
    ])
    expect(viewerViews([])).toEqual([])
  })
})
