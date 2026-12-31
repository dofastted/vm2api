import { extensionRoles, extensions } from '@/extensions/registry'
import type { WebExtension } from '@/extensions/types'
import type { PanelRole } from '@/types/panel-auth'

const CORE_ROLE_LABELS: Record<string, string> = {
  admin: '管理员',
  super: '运维',
  user: '租户',
}

export function roleOptions(
  exts: readonly WebExtension[] = extensions
): { value: PanelRole; label: string }[] {
  const options = Object.entries(CORE_ROLE_LABELS).map(([value, label]) => ({
    value,
    label,
  }))
  for (const ext of exts) {
    for (const role of extensionRoles(ext)) {
      if (!options.some((o) => o.value === role.value)) options.push(role)
    }
  }
  return options
}

export function roleLabel(
  role: string,
  exts: readonly WebExtension[] = extensions
): string {
  return roleOptions(exts).find((o) => o.value === role)?.label ?? role
}

export function selectableRoles(
  current?: PanelRole,
  exts: readonly WebExtension[] = extensions
): { value: PanelRole; label: string }[] {
  const options = roleOptions(exts)
  if (current && !options.some((o) => o.value === current)) {
    options.push({ value: current, label: current })
  }
  return options
}
