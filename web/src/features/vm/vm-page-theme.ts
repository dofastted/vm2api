export type VmPageTheme = 'default' | 'ops'

export const VM_PAGE_THEME_STORAGE_KEY = 'kin.vm.page-theme'

export const VM_PAGE_THEMES: readonly {
  key: VmPageTheme
  label: string
  title: string
}[] = [
  {
    key: 'default',
    label: '标准',
    title: '默认控制台风格（舰队脉搏 + 机架/列表）',
  },
  {
    key: 'ops',
    label: '运维台',
    title: '现代 SaaS 运维台风格（高密度汇总条、灰阶分层、紧凑控件）',
  },
] as const

export function readVmPageTheme(
  storage: Pick<Storage, 'getItem'> | undefined = typeof localStorage !==
  'undefined'
    ? localStorage
    : undefined
): VmPageTheme {
  if (!storage) return 'default'
  try {
    const raw = storage.getItem(VM_PAGE_THEME_STORAGE_KEY)
    return raw === 'ops' ? 'ops' : 'default'
  } catch {
    return 'default'
  }
}

export function writeVmPageTheme(
  theme: VmPageTheme,
  storage: Pick<Storage, 'setItem'> | undefined = typeof localStorage !==
  'undefined'
    ? localStorage
    : undefined
): void {
  if (!storage) return
  try {
    storage.setItem(VM_PAGE_THEME_STORAGE_KEY, theme)
  } catch {
    /* 隐私模式写不进去，仅在当前会话生效 */
  }
}
