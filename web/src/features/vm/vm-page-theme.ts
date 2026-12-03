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
    label: '热力矩阵',
    title:
      '方案 3 · 热力卡片矩阵（紫灰阶、用量热块微卡、支持切回 30px 紧凑表格）',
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
