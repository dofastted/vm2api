import type { WebExtension } from './types'

/**
 * 已启用的前端扩展。`dev` 上为空；下游分支在这里登记自己的扩展。
 * 主干只在函数体内读取它，避免扩展模块反向引用主干时出现循环初始化。
 */
export const extensions: readonly WebExtension[] = []

/** 认领了该角色的扩展；主干角色和谁都没认领的角色返回 `undefined`。 */
export function extensionForRole(
  role: unknown,
  exts: readonly WebExtension[] = extensions
): WebExtension | undefined {
  if (typeof role !== 'string' || !role) return undefined
  return exts.find((ext) => ext.roles?.some((r) => r.value === role))
}
