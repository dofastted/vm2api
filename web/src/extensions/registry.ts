import type { WebExtension } from './types'

export const extensions: readonly WebExtension[] = []

export const CORE_ROLES: readonly string[] = ['admin', 'super', 'user']

export function isCoreRole(role: unknown): boolean {
  return (
    typeof role === 'string' && CORE_ROLES.includes(role.trim().toLowerCase())
  )
}

export function extensionRoles(
  ext: WebExtension
): NonNullable<WebExtension['roles']> {
  return (ext.roles ?? []).filter(
    (r) => typeof r.value === 'string' && r.value !== '' && !isCoreRole(r.value)
  )
}

export function extensionForRole(
  role: unknown,
  exts: readonly WebExtension[] = extensions
): WebExtension | undefined {
  if (typeof role !== 'string' || !role || isCoreRole(role)) return undefined
  return exts.find((ext) => extensionRoles(ext).some((r) => r.value === role))
}
