import type { VmKindFilter } from './vm-table'

// Relative widths adapt to both sidebar states. Keep the identity and action edges anchored.
const columns = {
  account: { label: '槽位与账号', width: 2, min: 170 },
  status: { label: '状态', width: 0.85, min: 72 },
  workload: { label: '在途 / 排队', width: 1, min: 68 },
  health: { label: '近 24 小时成功率', width: 1.65, min: 128 },
  requests: { label: '今日请求', width: 0.85, min: 56 },
  tokens: { label: '今日用量 · Token', width: 1.1, min: 76 },
  subscription: { label: '订阅', width: 0.95, min: 66 },
  '5h': { label: '5H 已用', width: 1.25, min: 80 },
  '7d': { label: '7D 已用', width: 1.25, min: 80 },
  fable: { label: 'Fable 已用', width: 1.25, min: 80 },
  cards: { label: '重置卡', width: 0.8, min: 54 },
  plan: { label: '套餐', width: 0.95, min: 68 },
  windows: { label: '额度已用 · 距重置', width: 2.85, min: 200 },
  credits: { label: '积分余额', width: 0.95, min: 62 },
  sessions: { label: '活跃会话', width: 1.1, min: 66 },
  access: { label: '接入与套餐', width: 1.65, min: 108 },
  families: { label: '模型系列剩余', width: 2.6, min: 156 },
  success: { label: '最近业务成功', width: 1.4, min: 96 },
  cost: { label: '今日费用', width: 0.9, min: 62 },
}

export type ColumnId = keyof typeof columns
const middle: Record<VmKindFilter, ColumnId[]> = {
  all: ['workload', 'health', 'requests', 'tokens'],
  claude: ['subscription', '5h', '7d', 'fable', 'cards'],
  gpt: ['plan', 'windows', 'credits', 'sessions'],
  gemini: ['access', 'families', 'success'],
}

export type ListPreferences = {
  order: ColumnId[]
  widths: Partial<Record<ColumnId, number>>
  showCode: boolean
}

export function defaultPreferences(kind: VmKindFilter): ListPreferences {
  return { order: middle[kind], widths: {}, showCode: true }
}

export function listColumns({ order, widths }: ListPreferences) {
  const ids: ColumnId[] = ['account', 'status', ...order, 'cost']
  return ids.map((id) => {
    const { label, width, min } = columns[id]
    const scale = widths[id] ?? 100
    return {
      id,
      label,
      scale,
      track: `minmax(${min}px,${(width * scale) / 100}fr)`,
      right: ['requests', 'tokens', 'credits', 'cost'].includes(id),
    }
  })
}

const storageKey = (kind: VmKindFilter) => `vm.list.columns.v1.${kind}`

export function readPreferences(kind: VmKindFilter): ListPreferences {
  const defaults = defaultPreferences(kind)
  try {
    const raw = localStorage.getItem(storageKey(kind))
    if (!raw) return defaults
    const saved: ListPreferences = JSON.parse(raw)
    if (
      Array.isArray(saved.order) &&
      saved.order.length === defaults.order.length &&
      defaults.order.every((id) => saved.order.includes(id))
    ) {
      defaults.order = saved.order
    }
    for (const { id } of listColumns(defaults)) {
      const scale = saved.widths?.[id]
      if (typeof scale === 'number' && scale >= 60 && scale <= 180)
        defaults.widths[id] = scale
    }
    defaults.showCode = saved.showCode !== false
  } catch {
    // Storage may be blocked or contain malformed JSON. Keep the table usable.
    return defaultPreferences(kind)
  }
  return defaults
}

export function savePreferences(kind: VmKindFilter, next: ListPreferences) {
  localStorage.setItem(storageKey(kind), JSON.stringify(next))
}
