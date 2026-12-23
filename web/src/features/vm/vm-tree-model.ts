import { useRef, useState } from 'react'
import type { Vm } from '@/types/panel-vm'
import { storedUser } from '@/lib/session'
import { isCodexVm } from '@/lib/vm-kind'
import { groupSlots, type SlotGroup } from './vm-brief-model'
import { PLATFORM_LABELS, VM_PLATFORMS } from './vm-platform'
import { moveCol } from './vm-table-columns'

/** 列表页的两套主题：默认的列表，和按机器或厂牌展开的方格树。 */
export const VM_THEMES = [
  ['list', '列表'],
  ['tree', '方格树'],
] as const
export type VmTheme = (typeof VM_THEMES)[number][0]

export const TREE_GROUPS = [
  ['node', '按机器'],
  ['platform', '按厂牌'],
] as const
export type TreeGroupBy = (typeof TREE_GROUPS)[number][0]

/** 主题和方格树的个人偏好，刷新、新开标签页都沿用。 */
export type TreePrefs = {
  theme: VmTheme
  groupBy: TreeGroupBy
  /** 用自己拖出来的顺序，不按工具栏的排序。 */
  manual: boolean
  /** 拖出来的方格顺序（槽位 ID）。换成别的排序也留着，随时能切回来。 */
  order: string[]
  /** 拖出来的分支顺序。 */
  branches: string[]
  /** 收起的分支和状态组。 */
  collapsed: string[]
}

const BASE_KEY = 'kin.vm.tree'

function prefsKey(): string {
  const name = (storedUser() || '').trim()
  return name ? `${BASE_KEY}:${name}` : BASE_KEY
}

const strings = (raw: unknown): string[] =>
  Array.isArray(raw)
    ? [...new Set(raw.filter((v): v is string => typeof v === 'string'))]
    : []

/** 逐项校验，读不懂的那一项按默认值算。 */
export function parseTreePrefs(raw: string | null): TreePrefs {
  let o: Record<string, unknown> = {}
  try {
    const parsed: unknown = JSON.parse(raw || '{}')
    if (parsed && typeof parsed === 'object')
      o = parsed as Record<string, unknown>
  } catch {
    // 存坏了就从默认值开始
  }
  const order = strings(o.order)
  return {
    theme: o.theme === 'tree' ? 'tree' : 'list',
    groupBy: o.groupBy === 'platform' ? 'platform' : 'node',
    manual: o.manual === true && order.length > 0,
    order,
    branches: strings(o.branches),
    collapsed: strings(o.collapsed),
  }
}

export function useTreePrefs() {
  const [prefs, setPrefs] = useState(() => {
    try {
      return parseTreePrefs(localStorage.getItem(prefsKey()))
    } catch {
      return parseTreePrefs(null)
    }
  })
  // 重画之前连着改几次，每次都要接着上一次的结果改。
  const latest = useRef(prefs)
  const patch = (
    next: Partial<TreePrefs> | ((prev: TreePrefs) => Partial<TreePrefs>)
  ) => {
    const prev = latest.current
    const merged = {
      ...prev,
      ...(typeof next === 'function' ? next(prev) : next),
    }
    latest.current = merged
    setPrefs(merged)
    try {
      localStorage.setItem(prefsKey(), JSON.stringify(merged))
    } catch {
      // 隐私模式写不进去，只在本次打开期间有效
    }
  }
  return [prefs, patch] as const
}

export type TreeBranch = {
  key: string
  label: string
  /** 名称之外还要写的机器 ID。 */
  hint: string | null
  vms: Vm[]
  groups: SlotGroup[]
}

/** 状态组的键，收起和拖动范围都用它。 */
export const groupKey = (branch: TreeBranch, group: SlotGroup) =>
  `${branch.key}/${group.state}`

function branchOf(vm: Vm, by: TreeGroupBy) {
  if (by === 'platform') {
    const platform = vm.gemini ? 'gemini' : isCodexVm(vm) ? 'gpt' : 'claude'
    return {
      key: `platform:${platform}`,
      label: PLATFORM_LABELS[platform],
      hint: null,
    }
  }
  const id = vm.node_id || ''
  const name = id ? vm.node_name || id : '本机'
  return { key: `node:${id}`, label: name, hint: id && id !== name ? id : null }
}

/** 按存下的顺序排；没存过的排在后面，保持原来的先后。 */
function byStored<T>(
  items: T[],
  key: (item: T) => string,
  stored: readonly string[]
): T[] {
  if (!stored.length) return items
  const at = new Map(stored.map((id, i) => [id, i]))
  const rank = (item: T) => at.get(key(item)) ?? stored.length
  return [...items].sort((a, b) => rank(a) - rank(b))
}

/**
 * 分支（机器或厂牌）→ 状态 → 方格。`vms` 已经筛选、排序好；状态组的先后和简明列表
 * 一致。拖动只改同一状态组里的先后：状态由后端决定，不能拖过去。
 */
export function buildTree(
  vms: Vm[],
  {
    groupBy,
    manual,
    order,
    branches,
  }: Pick<TreePrefs, 'groupBy' | 'manual' | 'order' | 'branches'>,
  pinAttention: boolean
): TreeBranch[] {
  const map = new Map<string, Omit<TreeBranch, 'groups'>>()
  for (const vm of vms) {
    const at = branchOf(vm, groupBy)
    const branch = map.get(at.key)
    if (branch) branch.vms.push(vm)
    else map.set(at.key, { ...at, vms: [vm] })
  }
  const platformAt = (key: string) =>
    VM_PLATFORMS.findIndex((platform) => key === `platform:${platform}`)
  const sorted = [...map.values()].sort((a, b) =>
    groupBy === 'platform'
      ? platformAt(a.key) - platformAt(b.key)
      : Number(b.key === 'node:') - Number(a.key === 'node:') ||
        a.label.localeCompare(b.label, undefined, { numeric: true })
  )
  return byStored(sorted, (branch) => branch.key, branches).map((branch) => ({
    ...branch,
    groups: groupSlots(branch.vms, pinAttention).map((group) => ({
      ...group,
      vms: manual ? byStored(group.vms, (vm) => vm.id, order) : group.vms,
    })),
  }))
}

/** 屏幕上从上到下的槽位顺序；传了 `collapsed` 就跳过收起来的。 */
export function treeIds(
  tree: readonly TreeBranch[],
  collapsed: readonly string[] = []
): string[] {
  return tree.flatMap((branch) =>
    collapsed.includes(branch.key)
      ? []
      : branch.groups.flatMap((group) =>
          collapsed.includes(groupKey(branch, group))
            ? []
            : group.vms.map((vm) => vm.id)
        )
  )
}

export type TreeMove = {
  kind: 'tile' | 'branch'
  from: string
  to: string
  side: 'before' | 'after'
}

/**
 * 拖完之后要存的偏好。`all` 是没筛选过的整棵树：筛选着拖，看不见的槽也不会丢位置；
 * 暂时没加载出来的（如 Google 清单读取失败）接在后面，相互的先后还在。
 */
export function applyTreeMove(
  all: readonly TreeBranch[],
  prefs: TreePrefs,
  { kind, from, to, side }: TreeMove
): Partial<TreePrefs> {
  if (kind === 'tile') {
    const ids = treeIds(all)
    const known = new Set(ids)
    const rest = prefs.order.filter((id) => !known.has(id))
    return { manual: true, order: moveCol([...ids, ...rest], from, to, side) }
  }
  const keys = all.map((branch) => branch.key)
  return {
    branches: moveCol(
      [...keys, ...prefs.branches.filter((key) => !keys.includes(key))],
      from,
      to,
      side
    ),
  }
}
