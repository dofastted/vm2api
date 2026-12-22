import { ViewerSummary } from '@/features/vm/viewer-summary'
import type { WebExtension } from './types'

/**
 * 已启用的前端扩展。`dev` 上为空；下游分支在这里登记自己的扩展。
 * 主干只在函数体内读取它，避免扩展模块反向引用主干时出现循环初始化。
 */
export const extensions: readonly WebExtension[] = [
  {
    id: 'afo-viewers',
    roles: [
      { value: 'gemini_viewer', label: 'Gemini 只读客户' },
      { value: 'pool_viewer', label: '号池只读（商务站）' },
    ],
    normalizeViews: (_, views) =>
      (views ?? ['vm', 'logs']).filter(
        (view) => view === 'vm' || view === 'logs'
      ),
    slots: { vmSummary: ViewerSummary },
  },
]

/** 主干内置角色：判断与能力都由主干决定，扩展不能认领。 */
export const CORE_ROLES: readonly string[] = ['admin', 'super', 'user']

/** 是否主干内置角色（大小写、首尾空白不同也算，避免扩展用变体顶替）。 */
export function isCoreRole(role: unknown): boolean {
  return (
    typeof role === 'string' && CORE_ROLES.includes(role.trim().toLowerCase())
  )
}

/** 扩展登记的角色里可以生效的那些：去掉空值和主干内置角色。 */
export function extensionRoles(
  ext: WebExtension
): NonNullable<WebExtension['roles']> {
  return (ext.roles ?? []).filter(
    (r) => typeof r.value === 'string' && r.value !== '' && !isCoreRole(r.value)
  )
}

/** 认领了该角色的扩展；主干角色和谁都没认领的角色返回 `undefined`。 */
export function extensionForRole(
  role: unknown,
  exts: readonly WebExtension[] = extensions
): WebExtension | undefined {
  if (typeof role !== 'string' || !role || isCoreRole(role)) return undefined
  return exts.find((ext) => extensionRoles(ext).some((r) => r.value === role))
}
