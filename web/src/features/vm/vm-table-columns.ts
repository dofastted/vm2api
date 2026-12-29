import { useState } from 'react'

/** 顺序始终包含全部列；隐藏列只过滤渲染，不改顺序。 */
export const COL_ORDER_STORAGE_KEY = 'kin.vm.col-order'
export const DEFAULT_COL_ORDER: readonly string[] = [
  'account',
  'sched',
  '5h',
  '7d',
  'credits',
  'resetCredits',
  'health',
  'exit',
  'fable',
  'today',
  'seats',
  'queue',
  'inflight',
  'spend',
  'tokens',
  'perReq',
  'cache',
  'expiry',
  'supplier',
]
/**
 * OpenAI 的警告和原因都写在「模型降级」列，所以有 OpenAI 槽的两个范围把它提到调度列旁边，
 * 不用横向滚动就能看到。
 */
export function defaultColOrder(scope: string): readonly string[] {
  return scope === 'gpt' || scope === 'all'
    ? moveCol([...DEFAULT_COL_ORDER], 'fable', 'sched', 'after')
    : DEFAULT_COL_ORDER.filter(
        (id) => id !== 'credits' && id !== 'resetCredits'
      )
}
/** 默认不显示的列，要在「列设置」里勾上。 */
export const OPTIONAL_COLS: readonly string[] = [
  'account',
  'cache',
  'expiry',
  'supplier',
]

/** 只读视图隐藏运维信息，积分与券的可见范围跟随详情抽屉。 */
const OPERATOR_COLS: readonly string[] = [
  'exit',
  'expiry',
  'supplier',
  'credits',
  'resetCredits',
]

export function colAllowed(id: string, readOnly: boolean): boolean {
  return !readOnly || !OPERATOR_COLS.includes(id)
}

/** 丢弃未知项和重复项；新列按默认相对顺序补尾，兼容旧布局。 */
export function sanitizeColOrder(
  raw: unknown,
  fallback: readonly string[] = DEFAULT_COL_ORDER
): string[] {
  if (!Array.isArray(raw)) return [...fallback]
  const order: string[] = []
  for (const id of raw) {
    if (fallback.includes(id) && !order.includes(id)) order.push(id)
  }
  return [...order, ...fallback.filter((id) => !order.includes(id))]
}

export function isDefaultColOrder(
  order: readonly string[],
  fallback: readonly string[] = DEFAULT_COL_ORDER
): boolean {
  return (
    order.length === fallback.length &&
    order.every((id, i) => id === fallback[i])
  )
}

/** 平台专属列的表头跟着平台走。 */
const PLATFORM_COL_LABEL: Record<string, string> = {
  all: 'Fable / 降级 / 模型',
  claude: 'Fable 剩余',
  gpt: '模型降级',
  gemini: '模型系列剩余',
}
const COL_LABELS: Readonly<Record<string, string>> = {
  account: '实例',
  exit: '出口代理',
  sched: '调度 · 优先级',
  health: '健康 · 24h',
  '5h': '5H 剩余',
  '7d': '7D 剩余',
  credits: 'Codex 积分',
  resetCredits: '可用重置券',
  today: '今日请求',
  seats: '会话占位',
  queue: '排队',
  inflight: '请求中',
  spend: '全周期消耗',
  tokens: 'Token',
  perReq: '$/请求',
  cache: '缓存命中',
  expiry: '订阅到期',
  supplier: '供应商 · 分组',
}
export function colLabel(id: string, scope: string): string {
  return id === 'fable'
    ? (PLATFORM_COL_LABEL[scope] ?? PLATFORM_COL_LABEL.all)
    : (COL_LABELS[id] ?? id)
}

/** 只访问列顺序键，不读写首列或数据列宽度。 */
export function readColOrder(
  storage: Pick<Storage, 'getItem'> | undefined = typeof localStorage !==
  'undefined'
    ? localStorage
    : undefined,
  fallback: readonly string[] = DEFAULT_COL_ORDER
): string[] {
  if (!storage) return [...fallback]
  try {
    const raw = storage.getItem(COL_ORDER_STORAGE_KEY)
    return sanitizeColOrder(raw ? JSON.parse(raw) : undefined, fallback)
  } catch {
    return [...fallback]
  }
}

/** 默认顺序不落盘；隐私模式失败只影响下次读取。 */
export function writeColOrder(
  order: readonly string[],
  storage:
    | Pick<Storage, 'setItem' | 'removeItem'>
    | undefined = typeof localStorage !== 'undefined'
    ? localStorage
    : undefined,
  fallback: readonly string[] = DEFAULT_COL_ORDER
): void {
  if (!storage) return
  try {
    const sanitized = sanitizeColOrder(order, fallback)
    if (isDefaultColOrder(sanitized, fallback))
      storage.removeItem(COL_ORDER_STORAGE_KEY)
    else storage.setItem(COL_ORDER_STORAGE_KEY, JSON.stringify(sanitized))
  } catch {
    /* 隐私模式下写不进去，仅在当前会话内生效 */
  }
}

export const COL_HIDDEN_STORAGE_KEY = 'kin.vm.col-hidden'

/**
 * 存的是和默认不同的部分：普通列写 `id` 表示隐藏，可选列写 `+id` 表示显示。
 * 旧偏好里没有带 `+` 的项，读出来就是可选列保持隐藏。
 */
export function readHiddenCols(storage: Pick<Storage, 'getItem'>): string[] {
  let raw: unknown = null
  try {
    raw = JSON.parse(storage.getItem(COL_HIDDEN_STORAGE_KEY) || '[]')
  } catch {
    // 读不懂或不让读，都按默认显示。
  }
  const saved: unknown[] = Array.isArray(raw) ? raw : []
  return DEFAULT_COL_ORDER.filter((id) =>
    OPTIONAL_COLS.includes(id) ? !saved.includes(`+${id}`) : saved.includes(id)
  )
}

export function writeHiddenCols(
  hidden: readonly string[],
  storage: Pick<Storage, 'setItem' | 'removeItem'>
): void {
  const changed = DEFAULT_COL_ORDER.flatMap((id) => {
    if (OPTIONAL_COLS.includes(id)) return hidden.includes(id) ? [] : [`+${id}`]
    return hidden.includes(id) ? [id] : []
  })
  try {
    if (changed.length)
      storage.setItem(COL_HIDDEN_STORAGE_KEY, JSON.stringify(changed))
    else storage.removeItem(COL_HIDDEN_STORAGE_KEY)
  } catch {
    /* 隐私模式下写不进去，仅在当前会话内生效 */
  }
}

export function isDefaultHiddenCols(hidden: readonly string[]): boolean {
  return (
    hidden.length === OPTIONAL_COLS.length &&
    hidden.every((id) => OPTIONAL_COLS.includes(id))
  )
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

// ---------- 列宽 ----------

export const FIRST_COL_STORAGE_KEY = 'kin.vm.first-col-width'
export const FIRST_COL_MIN_WIDTH = 200
export const FIRST_COL_MAX_WIDTH = 960
export const FIRST_COL_STEP = 16
export const FIRST_COL_DEFAULT_MIN = 240

/** 勾选列和行尾操作列的宽度。 */
const SELECTION_COL_WIDTH = 40
const OPS_COL_WIDTH = 76

/** 列宽按列 id 存，和首列的 `kin.vm.first-col-width` 互不读写。 */
export const DATA_COL_WIDTHS_STORAGE_KEY = 'kin.vm.col-widths'
export const DATA_COL_MIN_WIDTH = 28
export const DATA_COL_MAX_WIDTH = 960
export const DATA_COL_STEP = 8
export function clampDataColWidth(width: number): number {
  if (!Number.isFinite(width)) return DATA_COL_MIN_WIDTH
  return Math.min(
    DATA_COL_MAX_WIDTH,
    Math.max(DATA_COL_MIN_WIDTH, Math.round(width))
  )
}

export function readDataColWidths(
  storage: Pick<Storage, 'getItem'> | undefined = typeof localStorage !==
  'undefined'
    ? localStorage
    : undefined
): Record<string, number> {
  if (!storage) return {}
  try {
    const raw = storage.getItem(DATA_COL_WIDTHS_STORAGE_KEY)
    if (!raw) return {}
    const parsed = JSON.parse(raw)
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
      return {}
    }
    const out: Record<string, number> = {}
    for (const [key, value] of Object.entries(parsed)) {
      const num = Number(value)
      if (DEFAULT_COL_ORDER.includes(key) && Number.isFinite(num) && num > 0) {
        out[key] = clampDataColWidth(num)
      }
    }
    return out
  } catch {
    return {}
  }
}

export function writeDataColWidths(
  widths: Record<string, number>,
  storage:
    | Pick<Storage, 'setItem' | 'removeItem'>
    | undefined = typeof localStorage !== 'undefined' ? localStorage : undefined
): void {
  if (!storage) return
  try {
    const hasAny = Object.keys(widths).length > 0
    if (hasAny) {
      storage.setItem(
        DATA_COL_WIDTHS_STORAGE_KEY,
        JSON.stringify(widths, [...DEFAULT_COL_ORDER])
      )
    } else {
      storage.removeItem(DATA_COL_WIDTHS_STORAGE_KEY)
    }
  } catch {
    /* 隐私模式下写不进去，仅在当前会话内生效 */
  }
}

function nextColWidthForKey(
  key: string,
  currentWidth: number | null,
  fallbackWidth: number,
  step: number,
  clamp: (w: number) => number
): { handled: boolean; next: number | null } {
  if (key === 'Home') return { handled: true, next: null }
  if (key === 'ArrowLeft' || key === 'ArrowRight') {
    const base = currentWidth ?? fallbackWidth
    const delta = key === 'ArrowRight' ? step : -step
    return { handled: true, next: clamp(base + delta) }
  }
  return { handled: false, next: currentWidth }
}

export function nextDataColWidthForKey(
  key: string,
  currentWidth: number | null,
  fallbackWidth: number
): { handled: boolean; next: number | null } {
  return nextColWidthForKey(
    key,
    currentWidth,
    fallbackWidth,
    DATA_COL_STEP,
    clampDataColWidth
  )
}

export function clampFirstColWidth(width: number): number {
  if (!Number.isFinite(width)) return FIRST_COL_DEFAULT_MIN
  return Math.min(
    FIRST_COL_MAX_WIDTH,
    Math.max(FIRST_COL_MIN_WIDTH, Math.round(width))
  )
}

export function readFirstColWidth(
  storage: Pick<Storage, 'getItem'> | undefined = typeof localStorage !==
  'undefined'
    ? localStorage
    : undefined
): number | null {
  if (!storage) return null
  try {
    const raw = storage.getItem(FIRST_COL_STORAGE_KEY)
    if (raw == null || raw === '') return null
    const parsed = Number(raw)
    if (
      !Number.isInteger(parsed) ||
      parsed < FIRST_COL_MIN_WIDTH ||
      parsed > FIRST_COL_MAX_WIDTH
    ) {
      return null
    }
    return parsed
  } catch {
    return null
  }
}

export function writeFirstColWidth(
  width: number | null,
  storage:
    | Pick<Storage, 'setItem' | 'removeItem'>
    | undefined = typeof localStorage !== 'undefined' ? localStorage : undefined
): void {
  if (!storage) return
  try {
    if (width == null) {
      storage.removeItem(FIRST_COL_STORAGE_KEY)
    } else {
      storage.setItem(FIRST_COL_STORAGE_KEY, String(clampFirstColWidth(width)))
    }
  } catch {
    /* 隐私模式下写不进去，仅在当前会话内生效 */
  }
}

export function nextFirstColWidthForKey(
  key: string,
  currentWidth: number | null,
  measuredWidth = FIRST_COL_DEFAULT_MIN
): { handled: boolean; next: number | null } {
  return nextColWidthForKey(
    key,
    currentWidth,
    measuredWidth,
    FIRST_COL_STEP,
    clampFirstColWidth
  )
}

/**
 * 表头和所有行共用的网格轨道。首列默认完整展示账号，拖过之后改用固定宽度；
 * 其余列按内容定宽，屏幕有富余时平均分给没拖过的列。
 */
const COL_TRACK_DEFAULTS: Readonly<Record<string, string>> = {
  account: 'minmax(140px,auto)',
  exit: 'minmax(142px,auto)',
  sched: 'minmax(190px,auto)',
  health: 'minmax(178px,auto)',
  '5h': 'minmax(130px,auto)',
  '7d': 'minmax(130px,auto)',
  credits: 'minmax(128px,auto)',
  resetCredits: 'minmax(96px,auto)',
  fable: 'minmax(130px,auto)',
  today: 'minmax(80px,auto)',
  seats: 'minmax(80px,auto)',
  queue: 'minmax(56px,auto)',
  inflight: 'minmax(64px,auto)',
  spend: 'minmax(92px,auto)',
  tokens: 'minmax(68px,auto)',
  perReq: 'minmax(70px,auto)',
  cache: 'minmax(70px,auto)',
  expiry: 'minmax(96px,auto)',
  supplier: 'minmax(110px,auto)',
}

function colTrack(id: string, colWidths: Readonly<Record<string, number>>) {
  const width = colWidths[id]
  return width != null
    ? `${clampDataColWidth(width)}px`
    : COL_TRACK_DEFAULTS[id]
}

/** `order` 只含要显示的列。 */
export function buildVmTableGridTemplate(
  selection: boolean,
  firstColWidth: number | null,
  colWidths: Readonly<Record<string, number>>,
  order: readonly string[]
): string {
  return [
    ...(selection ? [`${SELECTION_COL_WIDTH}px`] : []),
    firstColWidth == null
      ? `minmax(${FIRST_COL_DEFAULT_MIN}px,max-content)`
      : `${clampFirstColWidth(firstColWidth)}px`,
    ...order.map((id) => colTrack(id, colWidths)),
    `${OPS_COL_WIDTH}px`,
  ].join(' ')
}

// ---------- 列偏好 ----------

function readLayout(scope: string) {
  const storage = scopedColStorage(scope)
  return {
    scope,
    storage,
    order: readColOrder(storage, defaultColOrder(scope)),
    hidden: readHiddenCols(storage),
    firstWidth: readFirstColWidth(storage),
    widths: readDataColWidths(storage),
  }
}

/** 一个范围的列顺序、显隐和宽度。工具栏的「列设置」和表格共用这一份。 */
export function useTableColumns(scope: string) {
  const [saved, setSaved] = useState(() => readLayout(scope))
  let layout = saved
  if (saved.scope !== scope) {
    layout = readLayout(scope)
    setSaved(layout)
  }
  const { storage, order, hidden, firstWidth, widths } = layout
  const patch = (next: Partial<typeof layout>) =>
    setSaved((prev) => ({ ...prev, ...next }))
  const setOrder = (next: string[]) => {
    writeColOrder(next, storage, defaultColOrder(scope))
    patch({ order: next })
  }
  const setHidden = (next: string[]) => {
    writeHiddenCols(next, storage)
    patch({ hidden: next })
  }
  const setFirstWidth = (next: number | null) => {
    const width = next == null ? null : clampFirstColWidth(next)
    writeFirstColWidth(width, storage)
    patch({ firstWidth: width })
  }
  const saveWidths = (next: Record<string, number>) => {
    writeDataColWidths(next, storage)
    patch({ widths: next })
  }
  return {
    order,
    hidden,
    firstWidth,
    widths,
    setOrder,
    setHidden,
    setFirstWidth,
    /** 传 null 恢复这一列的默认宽度。 */
    setWidth: (id: string, next: number | null) => {
      const out = { ...widths }
      if (next == null) delete out[id]
      else out[id] = clampDataColWidth(next)
      saveWidths(out)
    },
    changed:
      !isDefaultColOrder(order, defaultColOrder(scope)) ||
      !isDefaultHiddenCols(hidden) ||
      firstWidth != null ||
      Object.keys(widths).length > 0,
    reset: () => {
      setOrder([...defaultColOrder(scope)])
      setHidden([...OPTIONAL_COLS])
      setFirstWidth(null)
      saveWidths({})
    },
  }
}

export type TableColumns = ReturnType<typeof useTableColumns>
