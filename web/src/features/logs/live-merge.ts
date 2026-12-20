import type { InfiniteData } from '@tanstack/react-query'
import type {
  UsageLogCursor,
  UsageLogRow,
  UsageLogsBatchResult,
} from '@/types/panel-usage-logs'
import { isCommittedFailure, isInFlightLog, logRowKey } from './log-display'

/** 列表分页单批条数（与 queries.ts 共享，避免循环依赖）。 */
export const USAGE_LOGS_BATCH_SIZE = 50

/** 实时单页模式下最多保留的行数（超出时以尾行游标锚定裁剪）。 */
export const MAX_LIVE_ROWS = USAGE_LOGS_BATCH_SIZE * 10

/** 桌面端合帧窗口（一秒最多 4 次 React 提交）。 */
export const BATCH_WINDOW_MS = 250

/** 移动端合帧窗口（放宽以降低弱设备 CPU 压力）。 */
export const MOBILE_BATCH_WINDOW_MS = 400

/** 单窗口超过该行数触发高频熔断，暂停逐行插入改走计数提示。 */
export const BURST_THRESHOLD = 40

/** 暂停/握手/活跃缓冲区默认上限。 */
export const MAX_PAUSED_BUFFER = 300

/** 鼠标离开表格后的暂停解除宽限期（毫秒）。 */
export const HOVER_RELEASE_GRACE_MS = 1200

/** 页签隐藏超过该时长后断开 SSE 连接，切回时带游标续传。 */
export const HIDDEN_DISCONNECT_MS = 30_000

export type LiveMergeOptions = {
  maxRows?: number
  allowTrim?: boolean
  /** 需删除的行键（`req:<requestId>`、`id:<id>` 或裸 `requestId`）。 */
  removeKeys?: readonly string[]
}

export type LiveSettleKind = 'settle' | 'warn' | 'fail'

export type LiveMergeMeta = {
  /** 本批新插入的行键（播放淡入 + 入场高亮）。 */
  enteredKeys: string[]
  /** 本批由在飞转为终态的行键（仅播终态高亮）。 */
  settledKeys: Array<{ key: string; kind: LiveSettleKind }>
}

export type LiveMergeResult<TPageParam = UsageLogCursor | null> = {
  data: InfiniteData<UsageLogsBatchResult, TPageParam> | undefined
  enteredKeys: string[]
  settledKeys: Array<{ key: string; kind: LiveSettleKind }>
  /** 极端情况（超过 maxRows 的全量在飞行无法锚定游标）提示上层重拉首页。 */
  needsSnapshotReset?: boolean
}

function normalizeRemovalKey(raw: string): string {
  const trimmed = raw.trim()
  if (!trimmed) return ''
  if (trimmed.startsWith('req:') || trimmed.startsWith('id:')) return trimmed
  return `req:${trimmed}`
}

/** 仅在单页实时态下移除首页全部在飞行（用于 409 / snapshot_required 时防残留）。 */
export function removeInFlightLogRows<TPageParam = UsageLogCursor | null>(
  prev: InfiniteData<UsageLogsBatchResult, TPageParam> | undefined
): InfiniteData<UsageLogsBatchResult, TPageParam> | undefined {
  if (!prev || prev.pages.length !== 1) return prev
  const page0 = prev.pages[0]
  const filtered = page0.logs.filter((row) => !isInFlightLog(row))
  if (filtered.length === page0.logs.length) return prev
  return {
    ...prev,
    pages: [{ ...page0, logs: filtered }],
  }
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
  if (keysA.length !== Object.keys(objB).length) return false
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

/** 比较两行在降序列表中的先后：> 0 表示 `a` 排在 `b` 之前（更新）。 */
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

function canBeFetchedViaNextCursor(
  page0: UsageLogsBatchResult,
  row: UsageLogRow
): boolean {
  if (!page0.hasMore || !page0.nextCursor) return false
  return compareRowToCursorDesc(row, page0.nextCursor) < 0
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

function isFirstPagePartitioned(logs: readonly UsageLogRow[]): boolean {
  let seenSettled = false
  for (let i = 0; i < logs.length; i++) {
    const cur = logs[i]
    const curInFlight = isInFlightLog(cur)
    if (curInFlight) {
      if (seenSettled) return false
    } else {
      seenSettled = true
    }
    if (i > 0) {
      const prev = logs[i - 1]
      const prevInFlight = isInFlightLog(prev)
      if (prevInFlight === curInFlight && compareLogOrderDesc(prev, cur) < 0) {
        return false
      }
    }
  }
  return true
}

/** 将首页按「在飞行（DESC）」+「终态行（DESC）」分区排序；已满足则返回原引用。 */
export function partitionFirstPageLogs(
  logs: readonly UsageLogRow[]
): UsageLogRow[] {
  if (isFirstPagePartitioned(logs)) {
    return logs as UsageLogRow[]
  }
  const inFlight: UsageLogRow[] = []
  const settled: UsageLogRow[] = []
  for (const row of logs) {
    if (isInFlightLog(row)) inFlight.push(row)
    else settled.push(row)
  }
  inFlight.sort((a, b) => compareLogOrderDesc(b, a))
  settled.sort((a, b) => compareLogOrderDesc(b, a))
  return [...inFlight, ...settled]
}

/**
 * 仅在单页状态（`prev.pages.length === 1`）下将实时批次合入第 1 页：
 * - 非单页或空缓存直接原样返回 `prev`（不跨页写入或去重）；
 * - 按 `requestId`（回退 `id`）upsert，终态行不被乱序在飞帧回退；
 * - 在飞行分区置顶，终态行按 `(createdAt DESC, id DESC)` 有序插入；
 * - 整批无变化返回原引用；超 `maxRows` 时裁剪尾部终态行并锚定 `nextCursor`。
 */
export function applyLiveLogBatchWithMeta<TPageParam = UsageLogCursor | null>(
  prev: InfiniteData<UsageLogsBatchResult, TPageParam> | undefined,
  incoming: readonly UsageLogRow[],
  options?: LiveMergeOptions
): LiveMergeResult<TPageParam> {
  if (!prev || prev.pages.length !== 1) {
    return { data: prev, enteredKeys: [], settledKeys: [] }
  }

  const maxRows = options?.maxRows ?? MAX_LIVE_ROWS
  const allowTrim = options?.allowTrim ?? true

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

  const origPage = prev.pages[0]
  let logs: UsageLogRow[] | null = null
  const getLogs = () => logs ?? origPage.logs
  const ensureMutableLogs = (): UsageLogRow[] => {
    if (!logs) logs = origPage.logs.slice()
    return logs
  }

  if (!isFirstPagePartitioned(origPage.logs)) {
    logs = partitionFirstPageLogs(origPage.logs)
  }

  const keyIndex = new Map<string, number>()
  const initLogs = getLogs()
  for (let i = 0; i < initLogs.length; i++) {
    const k = logRowKey(initLogs[i])
    if (k && !keyIndex.has(k)) keyIndex.set(k, i)
  }

  const reindexFrom = (start: number) => {
    const cur = getLogs()
    for (let i = start; i < cur.length; i++) {
      const k = logRowKey(cur[i])
      if (k) keyIndex.set(k, i)
    }
  }

  const enteredKeys: string[] = []
  const settledKeys: Array<{ key: string; kind: LiveSettleKind }> = []

  const insertInFlight = (
    key: string,
    row: UsageLogRow,
    recordEnter: boolean
  ) => {
    const cur = ensureMutableLogs()
    const inFlightEnd = leadingInFlightCount(cur)
    const idx = findDescendingInsertIndex(cur, 0, inFlightEnd, row)
    cur.splice(idx, 0, row)
    reindexFrom(idx)
    if (recordEnter) enteredKeys.push(key)
  }

  const insertSettled = (
    key: string,
    row: UsageLogRow,
    recordEnter: boolean
  ) => {
    const cur = getLogs()
    const start = leadingInFlightCount(cur)
    if (start >= cur.length) {
      if (canBeFetchedViaNextCursor(origPage, row)) return
      const mutable = ensureMutableLogs()
      mutable.splice(start, 0, row)
      reindexFrom(start)
      if (recordEnter) enteredKeys.push(key)
      return
    }
    if (
      compareLogOrderDesc(row, cur[cur.length - 1]) < 0 &&
      canBeFetchedViaNextCursor(origPage, row)
    ) {
      return
    }
    const mutable = ensureMutableLogs()
    const idx = findDescendingInsertIndex(mutable, start, mutable.length, row)
    mutable.splice(idx, 0, row)
    reindexFrom(idx)
    if (recordEnter) enteredKeys.push(key)
  }

  // 先处理显式移除键（仅移除本批未被新行覆盖的键）。
  const rawRemoveKeys = options?.removeKeys
  if (rawRemoveKeys && rawRemoveKeys.length > 0) {
    const seen = new Set<string>()
    for (const rawKey of rawRemoveKeys) {
      const key = normalizeRemovalKey(rawKey)
      if (!key || seen.has(key) || incomingIndex.has(key)) continue
      seen.add(key)
      const idx = keyIndex.get(key)
      if (idx === undefined) continue
      ensureMutableLogs().splice(idx, 1)
      keyIndex.delete(key)
      reindexFrom(idx)
    }
  }

  for (const { key, row } of dedupedIncoming) {
    const idx = keyIndex.get(key)
    if (idx !== undefined) {
      const cur = getLogs()
      const existing = cur[idx]
      if (shouldPreserveExistingLogRow(existing, row)) continue
      if (deepEqual(existing, row)) continue

      const existingInFlight = isInFlightLog(existing)
      const incomingInFlight = isInFlightLog(row)

      if (existingInFlight && !incomingInFlight) {
        ensureMutableLogs().splice(idx, 1)
        keyIndex.delete(key)
        reindexFrom(idx)
        settledKeys.push({ key, kind: settleKindForRow(row) })
        insertSettled(key, row, false)
        continue
      }

      if (existingInFlight && incomingInFlight) {
        if (compareLogOrderDesc(existing, row) === 0) {
          ensureMutableLogs()[idx] = row
        } else {
          ensureMutableLogs().splice(idx, 1)
          keyIndex.delete(key)
          reindexFrom(idx)
          insertInFlight(key, row, false)
        }
        continue
      }

      if (compareLogOrderDesc(existing, row) === 0) {
        ensureMutableLogs()[idx] = row
      } else {
        ensureMutableLogs().splice(idx, 1)
        keyIndex.delete(key)
        reindexFrom(idx)
        insertSettled(key, row, false)
      }
      continue
    }

    if (isInFlightLog(row)) {
      insertInFlight(key, row, true)
    } else {
      insertSettled(key, row, true)
    }
  }

  let nextPage: UsageLogsBatchResult | null = logs
    ? { ...origPage, logs }
    : null
  let needsSnapshotReset = false

  if (allowTrim) {
    const activeLogs = nextPage ? nextPage.logs : origPage.logs
    if (activeLogs.length > maxRows) {
      const inFlightEnd = leadingInFlightCount(activeLogs)
      if (inFlightEnd < maxRows) {
        const kept = activeLogs.slice(0, maxRows)
        const tailSettled = kept[kept.length - 1]
        if (tailSettled && tailSettled.createdAt && tailSettled.id) {
          nextPage = {
            ...origPage,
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

  if (!nextPage) {
    return { data: prev, enteredKeys: [], settledKeys: [] }
  }

  return {
    data: {
      pages: [nextPage],
      pageParams: prev.pageParams,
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
