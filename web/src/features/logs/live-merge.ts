import type { InfiniteData } from '@tanstack/react-query'
import type {
  UsageLogCursor,
  UsageLogRow,
  UsageLogsBatchResult,
} from '@/types/panel-usage-logs'
import { isCommittedFailure, isInFlightLog, logRowKey } from './log-display'
import { USAGE_LOGS_BATCH_SIZE } from './queries'

/** 实时模式下最多保留的行数（优先整页裁剪，单页时以尾行游标锚定裁剪）。 */
export const MAX_LIVE_ROWS = USAGE_LOGS_BATCH_SIZE * 10

/** 桌面端合帧窗口（一秒最多 4 次 React 提交）。 */
export const BATCH_WINDOW_MS = 250

/** 移动端合帧窗口（放宽以降低弱设备 CPU 压力）。 */
export const MOBILE_BATCH_WINDOW_MS = 400

/** 单窗口超过该行数触发高频熔断，暂停逐行插入改走计数提示。 */
export const BURST_THRESHOLD = 40

/** 暂停/握手/后台缓冲区上限；超出后标记 stale，恢复时重拉首页快照。 */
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
  /** 极端情况（如超过 maxRows 的全量在飞行无法锚定游标）提示上层重拉首页。 */
  needsSnapshotReset?: boolean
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

function compareRowToCursorDesc(
  row: UsageLogRow,
  cursor: UsageLogCursor
): number {
  const cursorTime = Date.parse(cursor.createdAt)
  const diff = createdAtMs(row) - (Number.isFinite(cursorTime) ? cursorTime : 0)
  if (diff !== 0) return diff
  if (row.id === cursor.id) return 0
  return row.id > cursor.id ? 1 : -1
}

/** 仅当末页存在可用 `nextCursor` 且该行严格旧于游标（可被 `fetchNextPage` 回取）时返回 true。 */
function canBeFetchedViaNextCursor(
  lastPage: UsageLogsBatchResult,
  row: UsageLogRow
): boolean {
  if (!lastPage.hasMore || !lastPage.nextCursor) return false
  return compareRowToCursorDesc(row, lastPage.nextCursor) < 0
}

/** 终态行（inFlight=false）禁止被乱序到达的进行中帧（inFlight=true）回退。 */
export function shouldPreserveExistingLogRow(
  existing: UsageLogRow,
  incoming: UsageLogRow
): boolean {
  return !isInFlightLog(existing) && isInFlightLog(incoming)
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

function findLastSettledRow(logs: readonly UsageLogRow[]): UsageLogRow | null {
  for (let i = logs.length - 1; i >= 0; i--) {
    if (!isInFlightLog(logs[i])) return logs[i]
  }
  return null
}

/**
 * 将实时日志批次合并进 TanStack Query 无限列表缓存，并返回动画元数据。
 *
 * 规则（规格 §1.3 / §1.7 + Round-1 修正）：
 * 1. `prev` 为空时直接返回 `prev`，丢弃增量；
 * 2. 同键已存在：
 *    - 终态行不被乱序在飞帧回退；内容完全一致则保留原引用；
 *    - 在飞行转为终态 → 从在飞区移出，按 `(createdAt DESC, id DESC)` 归位到终态区，
 *      确保剩余在飞行始终分区在最前，维护二分查找前提；
 *    - 同区且排序键不变 → 原地替换不移位；
 * 3. 在飞行新键 → 贴顶插在 page 0 的在飞区；
 * 4. 终态行新键：
 *    - 比当前首条终态行更新 → 插在 page 0 在飞区之后、终态行之前；
 *    - 落在已加载区间内 → 按 `(createdAt DESC, id DESC)` 二分插入对应页；
 *    - 比末行更旧 → 仅当能通过末页 `nextCursor` 回取时才丢弃，否则保留在末页尾部；
 * 5. 整批无实际变化 → 直接返回 `prev` 同一引用；未改动的页与行保留原引用；
 * 6. 超过 `maxRows` 且 `allowTrim` 时，优先尾部**整页丢弃**并同步裁剪 `pageParams`；
 *    若只剩首页仍超 `maxRows`，裁剪尾部终态行并以最后保留的终态行锚定 `nextCursor` 与 `hasMore=true`。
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

  // 同批内相同 key 按到达顺序去重，且终态不被后续乱序在飞帧回退。
  const dedupedIncoming: Array<{ key: string; row: UsageLogRow }> = []
  const incomingIndex = new Map<string, number>()
  for (const row of incoming) {
    const key = logRowKey(row)
    if (!key) continue
    const prevIdx = incomingIndex.get(key)
    if (prevIdx !== undefined) {
      if (shouldPreserveExistingLogRow(dedupedIncoming[prevIdx].row, row)) {
        continue
      }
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

  const insertInFlightRow = (
    key: string,
    row: UsageLogRow,
    recordEnter: boolean
  ) => {
    const page0 = ensureMutablePage(0)
    const inFlightEnd = leadingInFlightCount(page0.logs)
    const insertIdx = findDescendingInsertIndex(page0.logs, 0, inFlightEnd, row)
    page0.logs.splice(insertIdx, 0, row)
    reindexPageFrom(0, insertIdx)
    if (recordEnter) {
      enteredKeys.push(key)
    }
  }

  const insertSettledRow = (
    key: string,
    row: UsageLogRow,
    recordEnter: boolean
  ) => {
    const currentPages = getPages()
    const lastPageIdx = currentPages.length - 1
    const lastPage = currentPages[lastPageIdx]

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

    // 所有已加载行都是在飞行（或空页）：只有可由 nextCursor 回取时才丢弃，否则插到 page 0 在飞区之后。
    if (!firstSettled || !lastSettled) {
      if (canBeFetchedViaNextCursor(lastPage, row)) {
        return
      }
      const page0 = ensureMutablePage(0)
      const insertIdx = leadingInFlightCount(page0.logs)
      page0.logs.splice(insertIdx, 0, row)
      reindexPageFrom(0, insertIdx)
      if (recordEnter) {
        enteredKeys.push(key)
      }
      return
    }

    // 比首条终态行更新（或同序优先）：顶插到 page 0 在飞区之后。
    if (compareLogOrderDesc(row, firstSettled.row) >= 0) {
      const page0 = ensureMutablePage(0)
      const insertIdx = leadingInFlightCount(page0.logs)
      page0.logs.splice(insertIdx, 0, row)
      reindexPageFrom(0, insertIdx)
      if (recordEnter) {
        enteredKeys.push(key)
      }
      return
    }

    // 比最旧的已加载终态行还旧：仅当可由 nextCursor 回取时才丢弃，否则追加到末页尾部。
    if (compareLogOrderDesc(row, lastSettled.row) < 0) {
      if (canBeFetchedViaNextCursor(lastPage, row)) {
        return
      }
      const mutableLast = ensureMutablePage(lastPageIdx)
      const insertIdx = mutableLast.logs.length
      mutableLast.logs.push(row)
      reindexPageFrom(lastPageIdx, insertIdx)
      if (recordEnter) {
        enteredKeys.push(key)
      }
      return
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
    if (recordEnter) {
      enteredKeys.push(key)
    }
  }

  for (const { key, row } of dedupedIncoming) {
    const loc = keyLoc.get(key)
    if (loc) {
      const currentPages = getPages()
      const existing = currentPages[loc.pageIdx].logs[loc.rowIdx]
      if (shouldPreserveExistingLogRow(existing, row)) continue
      if (deepEqual(existing, row)) continue

      const existingInFlight = isInFlightLog(existing)
      const incomingInFlight = isInFlightLog(row)

      if (existingInFlight && !incomingInFlight) {
        // 在飞行转终态：移出在飞区并按完成时间与 id 归位到终态区，保持剩余在飞行贴顶。
        const prevPage = ensureMutablePage(loc.pageIdx)
        prevPage.logs.splice(loc.rowIdx, 1)
        keyLoc.delete(key)
        reindexPageFrom(loc.pageIdx, loc.rowIdx)
        settledKeys.push({ key, kind: settleKindForRow(row) })
        insertSettledRow(key, row, false)
        continue
      }

      if (existingInFlight && incomingInFlight) {
        const page0InFlightEnd = leadingInFlightCount(currentPages[0].logs)
        if (
          loc.pageIdx === 0 &&
          loc.rowIdx < page0InFlightEnd &&
          compareLogOrderDesc(existing, row) === 0
        ) {
          const page = ensureMutablePage(0)
          page.logs[loc.rowIdx] = row
        } else {
          const prevPage = ensureMutablePage(loc.pageIdx)
          prevPage.logs.splice(loc.rowIdx, 1)
          keyLoc.delete(key)
          reindexPageFrom(loc.pageIdx, loc.rowIdx)
          insertInFlightRow(key, row, false)
        }
        continue
      }

      // 终态行更新：排序键不变时原地替换，排序键变化时重新归位保持有序。
      if (compareLogOrderDesc(existing, row) === 0) {
        const page = ensureMutablePage(loc.pageIdx)
        page.logs[loc.rowIdx] = row
      } else {
        const prevPage = ensureMutablePage(loc.pageIdx)
        prevPage.logs.splice(loc.rowIdx, 1)
        keyLoc.delete(key)
        reindexPageFrom(loc.pageIdx, loc.rowIdx)
        insertSettledRow(key, row, false)
      }
      continue
    }

    if (isInFlightLog(row)) {
      insertInFlightRow(key, row, true)
      continue
    }

    insertSettledRow(key, row, true)
  }

  // 尾部裁剪：多页时先整页丢弃；若只剩首页仍超 maxRows，以最后保留终态行锚定游标裁剪。
  let pageParams: TPageParam[] | null = null
  let needsSnapshotReset = false
  if (allowTrim) {
    const activePages = getPages()
    let totalRows = activePages.reduce((sum, p) => sum + p.logs.length, 0)
    if (totalRows > maxRows) {
      if (!pages) {
        pages = prev.pages.slice()
      }
      if (pages.length > 1) {
        pageParams = prev.pageParams.slice()
        let trimmedPages = false
        while (pages.length > 1 && totalRows > maxRows) {
          const dropped = pages.pop()!
          pageParams.pop()
          totalRows -= dropped.logs.length
          trimmedPages = true
        }
        if (trimmedPages) {
          const lastIdx = pages.length - 1
          const lastPage = pages[lastIdx]
          const lastSettled = findLastSettledRow(lastPage.logs)
          const nextCursor =
            lastPage.nextCursor ??
            (lastSettled
              ? { createdAt: lastSettled.createdAt, id: lastSettled.id }
              : null)
          if (!lastPage.hasMore || lastPage.nextCursor !== nextCursor) {
            pages[lastIdx] = {
              ...lastPage,
              nextCursor,
              hasMore: true,
            }
          }
        }
      }
      if (pages.length === 1 && pages[0].logs.length > maxRows) {
        const page0 = ensureMutablePage(0)
        const inFlightEnd = leadingInFlightCount(page0.logs)
        if (inFlightEnd < maxRows) {
          const kept = page0.logs.slice(0, maxRows)
          const tailSettled = kept[kept.length - 1]
          if (tailSettled && tailSettled.createdAt && tailSettled.id) {
            pages[0] = {
              ...page0,
              logs: kept,
              nextCursor: {
                createdAt: tailSettled.createdAt,
                id: tailSettled.id,
              },
              hasMore: true,
            }
          } else {
            needsSnapshotReset = true
          }
        } else {
          needsSnapshotReset = true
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
    ...(needsSnapshotReset ? { needsSnapshotReset: true } : {}),
  }
}

export function applyLiveLogBatch<TPageParam = UsageLogCursor | null>(
  prev: InfiniteData<UsageLogsBatchResult, TPageParam> | undefined,
  incoming: readonly UsageLogRow[],
  options?: LiveMergeOptions
): InfiniteData<UsageLogsBatchResult, TPageParam> | undefined {
  return applyLiveLogBatchWithMeta(prev, incoming, options).data
}
