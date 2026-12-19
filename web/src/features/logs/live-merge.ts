import type { InfiniteData } from '@tanstack/react-query'
import type {
  UsageLogCursor,
  UsageLogRow,
  UsageLogsBatchResult,
} from '@/types/panel-usage-logs'
import { isCommittedFailure, isInFlightLog, logRowKey } from './log-display'
import { USAGE_LOGS_BATCH_SIZE } from './queries'

/** 实时模式下最多保留的行数（整页裁剪，不逐行截断以保护 nextCursor）。 */
export const MAX_LIVE_ROWS = USAGE_LOGS_BATCH_SIZE * 10

/** 桌面端合帧窗口（一秒最多 4 次 React 提交）。 */
export const BATCH_WINDOW_MS = 250

/** 移动端合帧窗口（放宽以降低弱设备 CPU 压力）。 */
export const MOBILE_BATCH_WINDOW_MS = 400

/** 单窗口超过该行数触发高频熔断，暂停逐行插入改走计数提示。 */
export const BURST_THRESHOLD = 40

/** 暂停缓冲区上限；超出后标记 stale，恢复时重拉首页快照。 */
export const MAX_PAUSED_BUFFER = 300

/** 鼠标离开表格后的暂停解除宽限期（毫秒）。 */
export const HOVER_RELEASE_GRACE_MS = 1200

/** 页签隐藏超过该时长后断开 SSE 连接，切回时带游标续传。 */
export const HIDDEN_DISCONNECT_MS = 30_000

export type LiveMergeOptions = {
  maxRows?: number
  allowTrim?: boolean
}

export type LiveSettleKind = 'settle' | 'warn' | 'fail'

export type LiveMergeMeta = {
  /** 本批新插入的行键（播放淡入 + 入场高亮）。 */
  enteredKeys: string[]
  /** 本批由在飞转为终态的行键（仅播终态高亮，不移位）。 */
  settledKeys: Array<{ key: string; kind: LiveSettleKind }>
}

export type LiveMergeResult<TPageParam = UsageLogCursor | null> = {
  data: InfiniteData<UsageLogsBatchResult, TPageParam> | undefined
  enteredKeys: string[]
  settledKeys: Array<{ key: string; kind: LiveSettleKind }>
}

function deepEqual(a: unknown, b: unknown): boolean {
  if (Object.is(a, b)) return true
  if (
    typeof a !== 'object' ||
    a === null ||
    typeof b !== 'object' ||
    b === null
  ) {
    return false
  }
  if (Array.isArray(a) !== Array.isArray(b)) return false
  if (Array.isArray(a) && Array.isArray(b)) {
    if (a.length !== b.length) return false
    for (let i = 0; i < a.length; i++) {
      if (!deepEqual(a[i], b[i])) return false
    }
    return true
  }
  const objA = a as Record<string, unknown>
  const objB = b as Record<string, unknown>
  const keysA = Object.keys(objA)
  const keysB = Object.keys(objB)
  if (keysA.length !== keysB.length) return false
  for (const key of keysA) {
    if (!Object.prototype.hasOwnProperty.call(objB, key)) return false
    if (!deepEqual(objA[key], objB[key])) return false
  }
  return true
}

function createdAtMs(row: Pick<UsageLogRow, 'createdAt'>): number {
  const parsed = Date.parse(row.createdAt)
  return Number.isFinite(parsed) ? parsed : 0
}

/**
 * 比较两行在列表降序中的先后：返回 > 0 表示 `a` 应排在 `b` 之前（更新）。
 * 规则对齐后端 `(created_at DESC, id DESC)`。
 */
function compareLogOrderDesc(a: UsageLogRow, b: UsageLogRow): number {
  const diff = createdAtMs(a) - createdAtMs(b)
  if (diff !== 0) return diff
  if (a.id === b.id) return 0
  return a.id > b.id ? 1 : -1
}

function settleKindForRow(row: UsageLogRow): LiveSettleKind {
  if (row.statusCode != null && row.statusCode >= 500) return 'fail'
  if (
    (row.statusCode != null && row.statusCode >= 400) ||
    isCommittedFailure(row.statusCode, row.finalState)
  ) {
    return 'warn'
  }
  return 'settle'
}

/** 二分查找 `row` 在已按降序排列的 `logs[start..end)` 中的插入下标。 */
function findDescendingInsertIndex(
  logs: readonly UsageLogRow[],
  start: number,
  end: number,
  row: UsageLogRow
): number {
  let lo = start
  let hi = end
  while (lo < hi) {
    const mid = (lo + hi) >>> 1
    if (compareLogOrderDesc(row, logs[mid]) > 0) {
      hi = mid
    } else {
      lo = mid + 1
    }
  }
  return lo
}

function leadingInFlightCount(logs: readonly UsageLogRow[]): number {
  let idx = 0
  while (idx < logs.length && isInFlightLog(logs[idx])) {
    idx++
  }
  return idx
}

/**
 * 将实时日志批次合并进 TanStack Query 无限列表缓存，并返回动画元数据。
 *
 * 规则（规格 §1.3 / §1.7）：
 * 1. `prev` 为空时直接返回 `prev`，丢弃增量；
 * 2. 同键已存在 → 原地替换（不移位、不播入场动画）；内容完全一致则保留原引用；
 * 3. 在飞行新键 → 贴顶插在 page 0 的在飞区；
 * 4. 终态行新键：
 *    - 比当前首条终态行更新 → 插在 page 0 在飞区之后、终态行之前；
 *    - 落在已加载区间内 → 按 `(createdAt DESC, id DESC)` 二分插入对应页；
 *    - 比末行更旧 → 丢弃（防止与后续分页游标制造空洞）；
 * 5. 整批无实际变化 → 直接返回 `prev` 同一引用；未改动的页与行保留原引用；
 * 6. 超过 `maxRows` 且 `allowTrim` 时，从尾部**整页丢弃**并同步裁剪 `pageParams`，
 *    同时把新末页的 `hasMore` 置 `true`。
 */
export function applyLiveLogBatchWithMeta<TPageParam = UsageLogCursor | null>(
  prev: InfiniteData<UsageLogsBatchResult, TPageParam> | undefined,
  incoming: readonly UsageLogRow[],
  options?: LiveMergeOptions
): LiveMergeResult<TPageParam> {
  if (!prev || prev.pages.length === 0) {
    return { data: prev, enteredKeys: [], settledKeys: [] }
  }

  const maxRows = options?.maxRows ?? MAX_LIVE_ROWS
  const allowTrim = options?.allowTrim ?? true

  // 同批内相同 key 后到覆盖先到（例如同批收到在飞 + 完成）。
  const dedupedIncoming: Array<{ key: string; row: UsageLogRow }> = []
  const incomingIndex = new Map<string, number>()
  for (const row of incoming) {
    const key = logRowKey(row)
    if (!key) continue
    const prevIdx = incomingIndex.get(key)
    if (prevIdx !== undefined) {
      dedupedIncoming[prevIdx] = { key, row }
    } else {
      incomingIndex.set(key, dedupedIncoming.length)
      dedupedIncoming.push({ key, row })
    }
  }

  // 延迟克隆：只有真正写入某一页时才拷贝该页及 pages 数组。
  let pages: UsageLogsBatchResult[] | null = null
  const clonedPageFlags = new Set<number>()

  const getPages = () => pages ?? prev.pages
  const ensureMutablePage = (pageIdx: number): UsageLogsBatchResult => {
    if (!pages) {
      pages = prev.pages.slice()
    }
    if (!clonedPageFlags.has(pageIdx)) {
      pages[pageIdx] = {
        ...pages[pageIdx],
        logs: pages[pageIdx].logs.slice(),
      }
      clonedPageFlags.add(pageIdx)
    }
    return pages[pageIdx]
  }

  // 建立现有键位置索引。
  const keyLoc = new Map<string, { pageIdx: number; rowIdx: number }>()
  for (let p = 0; p < prev.pages.length; p++) {
    const logs = prev.pages[p].logs
    for (let r = 0; r < logs.length; r++) {
      const key = logRowKey(logs[r])
      if (key && !keyLoc.has(key)) {
        keyLoc.set(key, { pageIdx: p, rowIdx: r })
      }
    }
  }

  const reindexPageFrom = (pageIdx: number, startRowIdx: number) => {
    const logs = getPages()[pageIdx].logs
    for (let r = startRowIdx; r < logs.length; r++) {
      const k = logRowKey(logs[r])
      if (k) keyLoc.set(k, { pageIdx, rowIdx: r })
    }
  }

  const enteredKeys: string[] = []
  const settledKeys: Array<{ key: string; kind: LiveSettleKind }> = []

  for (const { key, row } of dedupedIncoming) {
    const loc = keyLoc.get(key)
    if (loc) {
      const currentPages = getPages()
      const existing = currentPages[loc.pageIdx].logs[loc.rowIdx]
      if (deepEqual(existing, row)) continue

      const page = ensureMutablePage(loc.pageIdx)
      page.logs[loc.rowIdx] = row
      if (isInFlightLog(existing) && !isInFlightLog(row)) {
        settledKeys.push({ key, kind: settleKindForRow(row) })
      }
      continue
    }

    const currentPages = getPages()
    const totalExistingRows = currentPages.reduce(
      (sum, page) => sum + page.logs.length,
      0
    )

    // 当前列表为空（例如实时空态下首条日志到达）：直接插到第 1 页。
    if (totalExistingRows === 0) {
      const page0 = ensureMutablePage(0)
      page0.logs.push(row)
      keyLoc.set(key, { pageIdx: 0, rowIdx: 0 })
      enteredKeys.push(key)
      continue
    }

    // 在飞行始终贴顶于 page 0 的在飞区。
    if (isInFlightLog(row)) {
      const page0 = ensureMutablePage(0)
      const inFlightEnd = leadingInFlightCount(page0.logs)
      const insertIdx = findDescendingInsertIndex(
        page0.logs,
        0,
        inFlightEnd,
        row
      )
      page0.logs.splice(insertIdx, 0, row)
      reindexPageFrom(0, insertIdx)
      enteredKeys.push(key)
      continue
    }

    // 查找已加载页中的首条与末条终态行。
    let firstSettled: {
      pageIdx: number
      rowIdx: number
      row: UsageLogRow
    } | null = null
    let lastSettled: {
      pageIdx: number
      rowIdx: number
      row: UsageLogRow
    } | null = null

    for (let p = 0; p < currentPages.length; p++) {
      const logs = currentPages[p].logs
      const start = p === 0 ? leadingInFlightCount(logs) : 0
      if (start < logs.length) {
        if (!firstSettled) {
          firstSettled = { pageIdx: p, rowIdx: start, row: logs[start] }
        }
        lastSettled = {
          pageIdx: p,
          rowIdx: logs.length - 1,
          row: logs[logs.length - 1],
        }
      }
    }

    // 所有已加载行都是在飞行：插到 page 0 在飞区之后。
    if (!firstSettled || !lastSettled) {
      const page0 = ensureMutablePage(0)
      const insertIdx = leadingInFlightCount(page0.logs)
      page0.logs.splice(insertIdx, 0, row)
      reindexPageFrom(0, insertIdx)
      enteredKeys.push(key)
      continue
    }

    // 比首条终态行更新（或同序优先）：顶插到 page 0 在飞区之后。
    if (compareLogOrderDesc(row, firstSettled.row) >= 0) {
      const page0 = ensureMutablePage(0)
      const insertIdx = leadingInFlightCount(page0.logs)
      page0.logs.splice(insertIdx, 0, row)
      reindexPageFrom(0, insertIdx)
      enteredKeys.push(key)
      continue
    }

    // 比最旧的已加载终态行还旧：丢弃，避免与后续分页产生空洞。
    if (compareLogOrderDesc(row, lastSettled.row) < 0) {
      continue
    }

    // 落在已加载区间内：定位目标页并按降序二分插入。
    let targetPageIdx = lastSettled.pageIdx
    for (let p = 0; p < currentPages.length; p++) {
      const logs = currentPages[p].logs
      const start = p === 0 ? leadingInFlightCount(logs) : 0
      if (start >= logs.length) continue
      const tailRow = logs[logs.length - 1]
      if (compareLogOrderDesc(row, tailRow) >= 0) {
        targetPageIdx = p
        break
      }
      // 介于当前页尾与下一页首之间 → 归到当前页尾部
      const nextPage = currentPages[p + 1]
      if (nextPage && nextPage.logs.length > 0) {
        const nextHead = nextPage.logs[0]
        if (compareLogOrderDesc(row, nextHead) >= 0) {
          targetPageIdx = p
          break
        }
      }
    }

    const targetPage = ensureMutablePage(targetPageIdx)
    const startIdx =
      targetPageIdx === 0 ? leadingInFlightCount(targetPage.logs) : 0
    const insertIdx = findDescendingInsertIndex(
      targetPage.logs,
      startIdx,
      targetPage.logs.length,
      row
    )
    targetPage.logs.splice(insertIdx, 0, row)
    reindexPageFrom(targetPageIdx, insertIdx)
    enteredKeys.push(key)
  }

  // 整页尾部裁剪：仅在允许裁剪且存在多页时丢弃尾部整页。
  let pageParams: TPageParam[] | null = null
  if (allowTrim) {
    const activePages = getPages()
    let totalRows = activePages.reduce((sum, p) => sum + p.logs.length, 0)
    if (activePages.length > 1 && totalRows > maxRows) {
      if (!pages) {
        pages = prev.pages.slice()
      }
      pageParams = prev.pageParams.slice()
      let trimmed = false
      while (pages.length > 1 && totalRows > maxRows) {
        const dropped = pages.pop()!
        pageParams.pop()
        totalRows -= dropped.logs.length
        trimmed = true
      }
      if (trimmed) {
        const lastIdx = pages.length - 1
        if (!pages[lastIdx].hasMore) {
          pages[lastIdx] = {
            ...pages[lastIdx],
            hasMore: true,
          }
        }
      }
    }
  }

  if (!pages) {
    return { data: prev, enteredKeys: [], settledKeys: [] }
  }

  return {
    data: {
      pages,
      pageParams: pageParams ?? prev.pageParams,
    },
    enteredKeys,
    settledKeys,
  }
}

export function applyLiveLogBatch<TPageParam = UsageLogCursor | null>(
  prev: InfiniteData<UsageLogsBatchResult, TPageParam> | undefined,
  incoming: readonly UsageLogRow[],
  options?: LiveMergeOptions
): InfiniteData<UsageLogsBatchResult, TPageParam> | undefined {
  return applyLiveLogBatchWithMeta(prev, incoming, options).data
}
