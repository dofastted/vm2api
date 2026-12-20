import { describe, expect, it } from 'vitest'
import { READ_ONLY_ROLE, isReadOnlyRole, isViewerRole } from './read-only'

describe('read-only panel roles', () => {
  it('treats gemini_viewer and pool_viewer as read-only', () => {
    expect(READ_ONLY_ROLE).toBe('gemini_viewer')
    expect(isReadOnlyRole('gemini_viewer')).toBe(true)
    expect(isReadOnlyRole('pool_viewer')).toBe(true)
  })

  it('keeps only known operator roles writable', () => {
    for (const role of ['admin', 'super', 'user']) {
      expect(isReadOnlyRole(role)).toBe(false)
    }
  })

  // P2-1：身份缺失或角色未知一律按只读处理（fail closed），不默认展示可写操作。
  it('fails closed for missing or unknown roles', () => {
    for (const role of ['', null, undefined, 'guest', 'Admin', ' admin']) {
      expect(isReadOnlyRole(role)).toBe(true)
    }
  })

  it('identifies viewer roles by exact match for data decisions', () => {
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
})
