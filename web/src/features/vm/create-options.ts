import type { ComputerOsOption } from '@/types/panel-routing'

export const KERNELS = [
  {
    id: 'ubuntu-24.04',
    name: 'Ubuntu 24.04',
    base: 'kin-os/ubuntu:24.04',
    size: '标准机',
    feats: ['LTS', 'apt', 'cli-hop wrap/crag', 'host-net'],
  },
  {
    id: 'debian-12',
    name: 'Debian 12',
    base: 'kin-os/debian:12',
    size: '标准机',
    feats: ['glibc', 'apt', 'cli-hop wrap/crag', 'host-net'],
  },
  {
    id: 'archlinux',
    name: 'Arch Linux',
    base: 'kin-os/arch:latest',
    size: '标准机',
    feats: ['rolling', 'pacman', 'cli-hop wrap/crag', 'host-net'],
  },
  {
    id: 'fedora-41',
    name: 'Fedora 41',
    base: 'kin-os/fedora:41',
    size: '标准机',
    feats: ['dnf', 'glibc', 'cli-hop wrap/crag', 'host-net'],
  },
  {
    id: 'crag-debian13',
    name: 'CRAG Debian 13',
    base: 'kin-os/debian:13-baked',
    size: 'CRAG 专用机',
    feats: ['Debian 13', '使用会占用 CRAG 槽位', 'RO 共享仓', 'KVM EROFS'],
  },
]

export const CRAG_DEBIAN13_SLOT_NOTICE =
  '使用会占用 CRAG 槽位：该系统仅支持 CRAG 推理数据面，开机启用后占用 1 个 CRAG 授权槽位；授权额度不足时可先创建为已停止待激活。'

export function isCragDebian13Kernel(id?: string | null): boolean {
  const raw = String(id || '').trim()
  return raw === 'crag-debian13' || raw === 'debian-13'
}

export type KernelProfile = {
  id: string
  name: string
  base: string
  size: string
  feats: string[]
}

export function kernelProfile(id?: string | null): KernelProfile | null {
  const raw = String(id || '').trim()
  const k = raw === 'debian-13' ? 'crag-debian13' : raw
  const known = KERNELS.find((x) => x.id === k)
  if (known) return known
  if (!raw) return null
  return { id: raw, name: raw, base: '', size: '', feats: ['自定义内核'] }
}

/**
 * 「自动选区」的哨兵值。不能直接用空串：Radix `Select` 把 `value === ''` 当作
 * 「未选中」并渲染 placeholder，空串选项永远无法在 trigger 上显示出文案。
 * 提交时由调用方映射回 `undefined`。
 */
export const VM_REGION_AUTO = 'auto'

/** 创建槽位「环境」区的区域标签。只是写进槽位的地区标签，不影响出口。 */
export const VM_REGIONS: [string, string][] = [
  [VM_REGION_AUTO, '自动'],
  ['us-west', '美西'],
  ['us-central', '美中'],
  ['us-east', '美东'],
  ['eu-west', '欧洲'],
  ['ap-east', '亚太东'],
  ['ap-southeast', '亚太东南'],
]

/**
 * 「自定义」的哨兵值，与 `VM_REGION_AUTO` 同理：Radix `Select` 不接受空串选项。
 * 选中它时由调用方渲染输入框，提交的是输入框里的 IANA 名称。
 * 不能写成某个真实时区，否则自定义输入被清空时会静默提交这个时区。
 */
export const VM_TIMEZONE_CUSTOM = '__custom__'

/**
 * 环境时区预设。后端只校验 IANA 可解析（`validTimezone()`），不限美国区，
 * 所以这里是覆盖常见出口地区的快捷入口，真正的兜底是「自定义」。
 */
export const VM_TIMEZONES: [string, string][] = [
  ['America/Los_Angeles', '洛杉矶 PT'],
  ['America/Denver', '丹佛 MT'],
  ['America/Chicago', '芝加哥 CT'],
  ['America/New_York', '纽约 ET'],
  ['America/Sao_Paulo', '圣保罗 BRT'],
  ['Europe/London', '伦敦 GMT/BST'],
  ['Europe/Paris', '巴黎 CET'],
  ['Europe/Berlin', '柏林 CET'],
  ['Europe/Moscow', '莫斯科 MSK'],
  ['Asia/Dubai', '迪拜 GST'],
  ['Asia/Kolkata', '加尔各答 IST'],
  ['Asia/Bangkok', '曼谷 ICT'],
  ['Asia/Shanghai', '上海 CST'],
  ['Asia/Hong_Kong', '香港 HKT'],
  ['Asia/Taipei', '台北 CST'],
  ['Asia/Singapore', '新加坡 SGT'],
  ['Asia/Seoul', '首尔 KST'],
  ['Asia/Tokyo', '东京 JST'],
  ['Australia/Sydney', '悉尼 AEST'],
  ['UTC', 'UTC'],
  [VM_TIMEZONE_CUSTOM, '自定义…'],
]

/** 预设里是否已有这个时区（决定下拉该选预设项还是「自定义」）。 */
export function isPresetTimezone(value: string): boolean {
  return VM_TIMEZONES.some(([id]) => id === value && id !== VM_TIMEZONE_CUSTOM)
}

/**
 * 计算 `TimezonePicker` 下拉值与自定义输入框显隐状态：
 * - 用户显式选「自定义…」或在自定义输入框内编辑后（`custom === true`），
 *   即使当前 `value` 仍是预设（如默认值 `'UTC'`）或暂时清空，也保持自定义模式；
 * - 未显式进入自定义模式但外部 `value` 是非预设 IANA 名称时，自动展开自定义输入；
 * - 切回任意预设项时调用方重置 `custom = false`，自定义输入框随即收起。
 */
export function resolveTimezonePickerState(
  value: string,
  custom: boolean
): { selectValue: string; showCustom: boolean } {
  const preset = isPresetTimezone(value)
  const showCustom = custom || (!preset && !!value)
  const selectValue = showCustom ? VM_TIMEZONE_CUSTOM : preset ? value : ''
  return { selectValue, showCustom }
}

/** 槽位计算机系统选项（3-OS 模拟已下线，仅保留 Linux）。 */
export const VM_COMPUTER_OS_OPTIONS: [ComputerOsOption, string][] = [
  ['linux', 'Linux (PC)'],
]

const LEGACY_COMPUTER_OS_LABELS: Record<string, string> = {
  linux: 'Linux (PC)',
  macos: 'macOS（已停用）',
  darwin: 'macOS（已停用）',
  windows: 'Windows（已停用）',
  win32: 'Windows（已停用）',
}

export function computerOsLabel(value: string | undefined): string {
  const key = String(value || '')
    .trim()
    .toLowerCase()
  return LEGACY_COMPUTER_OS_LABELS[key] ?? VM_COMPUTER_OS_OPTIONS[0][1]
}

export const VM_LOCALES: [string, string][] = [
  ['en_US.UTF-8', 'English'],
  ['zh_CN.UTF-8', '中文'],
  ['ja_JP.UTF-8', '日本語'],
  ['C.UTF-8', 'C'],
]

/** 创建槽位「之后」的 5 档，决定 start / auto_allocate_proxy / activate 三个布尔。 */
export const VM_CREATE_AFTER: [string, string][] = [
  ['idle', '仅创建'],
  ['start', '开机'],
  ['proxy', '开机 + 分配出口'],
  ['active', '开机 + 活跃'],
  ['full', '开机 + 分配出口 + 活跃'],
]
