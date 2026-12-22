/** 顺序始终包含全部列；关闭常显或隐藏列只过滤渲染，不改顺序。 */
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

export const COL_HIDDEN_STORAGE_KEY = 'kin.vm.col-hidden'

export function readHiddenCols(storage: Pick<Storage, 'getItem'>): string[] {
  try {
    const raw = JSON.parse(storage.getItem(COL_HIDDEN_STORAGE_KEY) || '[]')
    return Array.isArray(raw)
      ? DEFAULT_COL_ORDER.filter((id) => raw.includes(id))
      : []
  } catch {
    return []
  }
}

export function writeHiddenCols(
  hidden: readonly string[],
  storage: Pick<Storage, 'setItem' | 'removeItem'>
): void {
  try {
    if (hidden.length)
      storage.setItem(COL_HIDDEN_STORAGE_KEY, JSON.stringify(hidden))
    else storage.removeItem(COL_HIDDEN_STORAGE_KEY)
  } catch {
    /* 隐私模式下写不进去，仅在当前会话内生效 */
  }
}

/**
 * 列偏好按范围（全部 / 三个平台）各存一份：键名后面加 `.范围`。
 * 没存过时读不带后缀的旧键，旧偏好因此成为各范围的初始值，但旧键不再写入。
 * 恢复默认写空串而不是删键，否则下次又会读回旧偏好。
 */
export function scopedColStorage(
  scope: string
): Pick<Storage, 'getItem' | 'setItem' | 'removeItem'> {
  const scoped = (key: string) => `${key}.${scope}`
  return {
    getItem: (key) =>
      localStorage.getItem(scoped(key)) ?? localStorage.getItem(key),
    setItem: (key, value) => localStorage.setItem(scoped(key), value),
    removeItem: (key) => localStorage.setItem(scoped(key), ''),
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
