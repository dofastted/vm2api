import type {
  ComputerArchOption,
  ComputerOsOption,
} from '@/types/panel-routing'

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

// Radix Select treats value === '' as unselected; map this sentinel back to undefined on submit.
export const VM_REGION_AUTO = 'auto'

export const VM_REGIONS: [string, string][] = [
  [VM_REGION_AUTO, '自动'],
  ['us-west', '美西'],
  ['us-central', '美中'],
  ['us-east', '美东'],
  ['eu-west', '欧洲'],
  ['ap-east', '亚太东'],
  ['ap-southeast', '亚太东南'],
]

// Sentinel for custom timezone; must not be '' (Radix Select) or a real IANA zone.
export const VM_TIMEZONE_CUSTOM = '__custom__'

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

export function isPresetTimezone(value: string): boolean {
  return VM_TIMEZONES.some(([id]) => id === value && id !== VM_TIMEZONE_CUSTOM)
}

export function resolveTimezonePickerState(
  value: string,
  custom: boolean
): { selectValue: string; showCustom: boolean } {
  const preset = isPresetTimezone(value)
  const showCustom = custom || (!preset && !!value)
  const selectValue = showCustom ? VM_TIMEZONE_CUSTOM : preset ? value : ''
  return { selectValue, showCustom }
}

export const VM_COMPUTER_OS_OPTIONS: [ComputerOsOption, string][] = [
  ['linux', 'Linux (PC)'],
  ['macos', 'macOS'],
  ['windows', 'Windows (PC)'],
]

/** macOS 架构选项（默认随机在 Intel x64 与 Apple Silicon 之间抽取）。 */
export const VM_COMPUTER_ARCH_OPTIONS: [ComputerArchOption, string][] = [
  ['any', '随机（Intel x64 / Apple Silicon）'],
  ['arm64', 'Apple Silicon (arm64)'],
  ['x64', 'Intel (x64)'],
]

const COMPUTER_OS_LABELS: Record<string, string> = {
  linux: 'Linux (PC)',
  macos: 'macOS',
  darwin: 'macOS',
  windows: 'Windows (PC)',
  win32: 'Windows (PC)',
  auto: '自动',
}

export function computerOsLabel(value: string | undefined): string {
  const key = String(value || '')
    .trim()
    .toLowerCase()
  return COMPUTER_OS_LABELS[key] ?? VM_COMPUTER_OS_OPTIONS[0][1]
}

export const VM_LOCALES: [string, string][] = [
  ['en_US.UTF-8', 'English'],
  ['zh_CN.UTF-8', '中文'],
  ['ja_JP.UTF-8', '日本語'],
  ['C.UTF-8', 'C'],
]

export const VM_CREATE_AFTER: [string, string][] = [
  ['idle', '仅创建'],
  ['start', '开机'],
  ['proxy', '开机 + 分配出口'],
  ['active', '开机 + 活跃'],
  ['full', '开机 + 分配出口 + 活跃'],
]
