import { afterAll, beforeAll, describe, expect, it, vi } from 'vitest'

let selectableRoles: typeof import('./index').selectableRoles

beforeAll(async () => {
  vi.stubGlobal('localStorage', { getItem: () => '', setItem: () => {} })
  ;({ selectableRoles } = await import('./index'))
}, 20_000)
afterAll(() => vi.unstubAllGlobals())

// P1-3：老后端 `assert_role` 只认 admin / super / user；只有 `/me` 下发了新版 AFO
// 视图（gemini-audit / slots）才说明后端认识两个只读客户角色。
const BASELINE_ADMIN_VIEWS = ['overview', 'vm', 'users', 'settings', 'logs']

describe('users page role options', () => {
  it('offers only admin / super / user on the baseline backend', () => {
    expect(selectableRoles(BASELINE_ADMIN_VIEWS)).toEqual([
      'admin',
      'super',
      'user',
    ])
    expect(selectableRoles(undefined)).toEqual(['admin', 'super', 'user'])
    // 前端给老后端补的 lifecycles 不算新版标志。
    expect(selectableRoles([...BASELINE_ADMIN_VIEWS, 'lifecycles'])).toEqual([
      'admin',
      'super',
      'user',
    ])
  })

  it('offers the viewer roles once the backend advertises gemini-audit or slots', () => {
    for (const extra of ['gemini-audit', 'slots']) {
      const roles = selectableRoles([...BASELINE_ADMIN_VIEWS, extra])
      expect(roles).toContain('gemini_viewer')
      expect(roles).toContain('pool_viewer')
    }
  })

  it('keeps the edited user’s existing viewer role selectable', () => {
    expect(selectableRoles(BASELINE_ADMIN_VIEWS, 'pool_viewer')).toEqual([
      'admin',
      'super',
      'user',
      'pool_viewer',
    ])
    expect(selectableRoles(BASELINE_ADMIN_VIEWS, 'user')).toEqual([
      'admin',
      'super',
      'user',
    ])
  })
})
