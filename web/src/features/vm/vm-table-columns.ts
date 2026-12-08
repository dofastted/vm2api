/** 顺序始终包含账号/出口占位；关闭常显只过滤渲染，不改存储。 */
export const COL_ORDER_STORAGE_KEY = 'kin.vm.col-order'
export const DEFAULT_COL_ORDER: readonly string[] = [
  'account',
  'exit',
  'sched',
  'health',
  '5h',
  '7d',
  'fable',
  'today',
  'seats',
  'queue',
  'inflight',
  'spend',
  'tokens',
  'perReq',
  'total',
]

/** 丢弃未知项和重复项；新列按默认相对顺序补尾，兼容旧布局。 */
export function sanitizeColOrder(raw: unknown): string[] {
  if (!Array.isArray(raw)) return [...DEFAULT_COL_ORDER]
  const order: string[] = []
  for (const id of raw) {
    if (DEFAULT_COL_ORDER.includes(id) && !order.includes(id)) order.push(id)
  }
  return [...order, ...DEFAULT_COL_ORDER.filter((id) => !order.includes(id))]
}

export function isDefaultColOrder(order: readonly string[]): boolean {
  return (
    order.length === DEFAULT_COL_ORDER.length &&
    order.every((id, i) => id === DEFAULT_COL_ORDER[i])
  )
}

/** 只访问列顺序键，不读写首列或数据列宽度。 */
export function readColOrder(
  storage: Pick<Storage, 'getItem'> | undefined = typeof localStorage !==
  'undefined'
    ? localStorage
    : undefined
): string[] {
  if (!storage) return [...DEFAULT_COL_ORDER]
  try {
    const raw = storage.getItem(COL_ORDER_STORAGE_KEY)
    return sanitizeColOrder(raw ? JSON.parse(raw) : undefined)
  } catch {
    return [...DEFAULT_COL_ORDER]
  }
}

/** 默认顺序不落盘；隐私模式失败只影响下次读取。 */
export function writeColOrder(
  order: readonly string[],
  storage:
    | Pick<Storage, 'setItem' | 'removeItem'>
    | undefined = typeof localStorage !== 'undefined' ? localStorage : undefined
): void {
  if (!storage) return
  try {
    const sanitized = sanitizeColOrder(order)
    if (isDefaultColOrder(sanitized)) storage.removeItem(COL_ORDER_STORAGE_KEY)
    else storage.setItem(COL_ORDER_STORAGE_KEY, JSON.stringify(sanitized))
  } catch {
    /* 隐私模式下写不进去，仅在当前会话内生效 */
  }
}

/** 按目标左右插入；无效移动保留原数组引用。 */
export function moveCol(
  order: string[],
  fromId: string,
  toId: string,
  side: 'before' | 'after'
): string[] {
  if (fromId === toId || !order.includes(fromId) || !order.includes(toId)) {
    return order
  }
  const next = order.filter((id) => id !== fromId)
  next.splice(next.indexOf(toId) + (side === 'after' ? 1 : 0), 0, fromId)
  return next
}
