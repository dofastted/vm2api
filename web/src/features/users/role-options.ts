import { extensionRoles, extensions } from '@/extensions/registry'
import type { WebExtension } from '@/extensions/types'
import type { PanelRole } from '@/types/panel-auth'

const CORE_ROLE_LABELS: Record<string, string> = {
  admin: '管理员',
  super: '运维',
  user: '租户',
}

/** 主干三个角色加上扩展认领的角色，按登记顺序。 */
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

/** 角色的显示名；不认识的角色原样显示。 */
export function roleLabel(
  role: string,
  exts: readonly WebExtension[] = extensions
): string {
  return roleOptions(exts).find((o) => o.value === role)?.label ?? role
}

/**
 * 角色下拉的选项。编辑一个角色不在列表里的账号（例如扩展已移除）时保留它现有的角色，
 * 避免保存时被静默改掉。
 */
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
