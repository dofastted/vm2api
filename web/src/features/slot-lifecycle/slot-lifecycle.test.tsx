import type { ReactElement, ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiError } from '@/lib/api'
import { ArchivedTab } from './archived-tab'
import { fetchReconcileReport, ReconcileTab } from './reconcile-tab'
import {
  archiveCount,
  normalizeJudge,
  remotePending,
  type SlotsResponse,
} from './shared'
import { SlotDetail } from './slot-detail'
import { SlotsTab } from './slots-tab'

const apiMock = vi.hoisted(() => vi.fn())
vi.mock('@/lib/api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/api')>()),
  api: apiMock,
}))
// Sheet 走 Radix Portal，SSR 不输出内容：测试里原样渲染子节点。
vi.mock('@/components/ui/sheet', () => {
  const Pass = ({ children }: { children?: ReactNode }) => <>{children}</>
  return {
    Sheet: ({ open, children }: { open: boolean; children?: ReactNode }) =>
      open ? <>{children}</> : null,
    SheetContent: Pass,
    SheetHeader: Pass,
    SheetTitle: Pass,
    SheetDescription: Pass,
  }
})

beforeEach(() => apiMock.mockReset())
afterEach(() => vi.useRealTimers())

const SLOTS_KEY = ['panel', 'slot-lifecycle', 'slots']
const ARCHIVED_KEY = ['panel', 'slot-lifecycle', 'archived']
const RECONCILE_KEY = ['panel', 'slot-lifecycle', 'reconcile']

function render(node: ReactElement, seed: (c: QueryClient) => void) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, retryOnMount: false } },
  })
  seed(client)
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>{node}</QueryClientProvider>
  )
}
/** 首次加载失败（重试耗尽）后的查询状态。 */
function failed(client: QueryClient, key: unknown[], error: unknown) {
  client
    .getQueryCache()
    .build(client, { queryKey: key })
    .setState({
      status: 'error',
      error: error as Error,
      fetchStatus: 'idle',
    })
}
/** 有旧数据、后台刷新失败。 */
function staleFailed(client: QueryClient, key: unknown[], data: unknown) {
  client.setQueryData(key, data)
  client
    .getQueryCache()
    .find({ queryKey: key })!
    .setState({ status: 'error', error: new ApiError('upstream down', 503) })
}
const text = (html: string) =>
  html.replace(/<[^>]*>/g, ' ').replace(/\s+/g, ' ')

// #4645 Rust `SlotJudge::stats()`（crates/control-plane/vm2-panel/src/slot_judge.rs）。
const RUST_JUDGE = {
  running: true,
  last_run_at: '2026-12-20T00:00:00.000Z',
  last_tick_ms: 1234,
  total_runs: 7,
  counts: { healthy: 3 },
  last_error: null,
  last_error_count: 0,
  breaker: {
    tripped: false,
    tripped_at: null,
    reason: null,
    incidents_1h: 0,
    reset_at: null,
    reset_by: null,
  },
}
// 旧 Node `JudgeStats`。
const NODE_JUDGE = {
  rechecks: 4,
  false_death: 1,
  breaker: { tripped: true, at: '2026-12-20T00:00:00Z', count: 9, limit: 5 },
  last_tick: { at: '2026-12-20T00:00:00Z', classes: {} },
  heal_stopped: [{ id: 'vm-77', stopped: 'relocked' }],
}
const ROW = {
  id: 'vm-01',
  name: null,
  slot_code: 'S01',
  provider: 'anthropic',
  email: 'a@x.io',
  status: 'running',
  schedule_off: false,
  unschedulable: null,
  hold: null,
  auto_stop: null,
  lifecycle: { state: 'active', since: null },
  class: 'healthy',
  availability: { available: true, reasons: [], unavailable_since: null },
}
const slots = (judge: unknown, items: unknown[] = []): SlotsResponse =>
  ({
    items,
    counts: {
      states: { active: items.length },
      classes: {},
      on_but_unavailable: 0,
    },
    judge,
  }) as SlotsResponse

describe('SlotsTab first screen (P1-2)', () => {
  it.each([
    ['Rust #4645 stats, items: []', RUST_JUDGE, []],
    ['Rust #4645 stats, one row', RUST_JUDGE, [ROW]],
    ['legacy Node stats, items: []', NODE_JUDGE, []],
    ['legacy Node stats, one row', NODE_JUDGE, [ROW]],
    ['judge: null', null, []],
  ])('renders without crashing: %s', (_l, judge, items) => {
    const html = render(<SlotsTab />, (c) =>
      c.setQueryData(SLOTS_KEY, slots(judge, items))
    )
    expect(html).toContain('早复核 / 推翻')
    expect(html).not.toContain('加载失败')
  })

  it('marks metrics Rust does not report as unknown instead of 0', () => {
    const html = text(
      render(<SlotsTab />, (c) => c.setQueryData(SLOTS_KEY, slots(RUST_JUDGE)))
    )
    expect(html).toContain('— / —')
    expect(html).not.toContain('0 / 0')
    expect(html).toContain('上次判定')
    expect(html).toContain('没有槽位')
    expect(normalizeJudge(RUST_JUDGE)).toMatchObject({
      rechecks: null,
      falseDeath: null,
      healStopped: null,
      lastRunAt: '2026-12-20T00:00:00.000Z',
    })
  })

  it('shows a Rust breaker trip with incidents and no invented limit', () => {
    const judge = {
      ...RUST_JUDGE,
      breaker: { ...RUST_JUDGE.breaker, tripped: true, incidents_1h: 12 },
    }
    const html = text(
      render(<SlotsTab />, (c) => c.setQueryData(SLOTS_KEY, slots(judge)))
    )
    expect(html).toContain('熔断中：1 小时内新增隔离 12 个')
    expect(html).not.toContain('上限')
  })

  it('keeps the legacy Node numbers, breaker limit and heal-stopped list', () => {
    const html = text(
      render(<SlotsTab />, (c) => c.setQueryData(SLOTS_KEY, slots(NODE_JUDGE)))
    )
    expect(html).toContain('4 / 1')
    expect(html).toContain('熔断中：1 小时内新增隔离 9 个（上限 5）')
    expect(html).toContain('自愈已停止')
    expect(html).toContain('vm-77')
  })

  it('distinguishes a judge that never ran from an unknown run time', () => {
    expect(
      normalizeJudge({ ...RUST_JUDGE, last_run_at: null })?.lastRunAt
    ).toBe(null)
    expect(normalizeJudge({ rechecks: 1 })?.lastRunAt).toBeUndefined()
    const never = text(
      render(<SlotsTab />, (c) =>
        c.setQueryData(SLOTS_KEY, slots({ ...RUST_JUDGE, last_run_at: null }))
      )
    )
    expect(never).toContain('尚未判定')
  })
})

describe('SlotsTab load states (P2-9)', () => {
  it('shows a load error, not 没有槽位, when the first fetch fails', () => {
    const html = text(
      render(<SlotsTab />, (c) =>
        failed(c, SLOTS_KEY, new ApiError('upstream down', 503))
      )
    )
    expect(html).toContain('读取槽位失败')
    expect(html).toContain('upstream down')
    expect(html).toContain('加载失败')
    expect(html).not.toContain('没有槽位')
  })

  it('keeps old rows with a stale warning when a refresh fails', () => {
    const html = text(
      render(<SlotsTab />, (c) =>
        staleFailed(c, SLOTS_KEY, slots(RUST_JUDGE, [ROW]))
      )
    )
    expect(html).toContain('刷新失败，下面是上次读到的数据')
    expect(html).toContain('S01')
  })
})

describe('ArchivedTab (P2-7)', () => {
  const RUST_ARCHIVED = {
    items: [
      {
        slot_id: 'vm-9',
        invalid: false,
        archived_at: '2026-12-19T00:00:00Z',
        email: 'z@x.io',
        slot_code: 'S09',
        source: 'retire',
        actor: 'admin',
        missing: [],
        bytes: 10,
        proxy_id: null,
        deferred_remote: {
          node_id: 'n1',
          at: '2026-12-19T00:00:00Z',
          cleared_at: '2026-12-19T01:00:00Z',
        },
      },
      {
        slot_id: 'vm-10',
        invalid: true,
        record_error: 'archive_record_not_object',
        archived_at: '2026-12-18T00:00:00Z',
        bytes: 3,
      },
      {
        slot_id: 'vm-11',
        invalid: false,
        archived_at: '2026-12-17T00:00:00Z',
        missing: ['proxy'],
        deferred_remote: {
          node_id: 'n2',
          at: '2026-12-17T00:00:00Z',
          cleared_at: null,
        },
      },
    ],
    usage: {
      count: 5,
      bytes: 1048576,
      max_bytes: 2147483648,
      max_age_days: 180,
    },
  }

  it('renders the Rust shape: count, invalid rows and cleared_at', () => {
    const html = text(
      render(<ArchivedTab />, (c) =>
        c.setQueryData(ARCHIVED_KEY, RUST_ARCHIVED)
      )
    )
    expect(html).toContain('共 5 份')
    expect(html).toContain('记录损坏（archive_record_not_object）')
    // vm-9 远端已清（cleared_at）；vm-11 未清。
    expect(html.match(/远端未清/g)).toHaveLength(1)
    expect(html).toContain('proxy')
  })

  it('falls back to the legacy usage.archives / destroyed_at and then to items.length', () => {
    expect(archiveCount({ items: [], usage: { archives: 3, bytes: 0 } })).toBe(
      3
    )
    expect(archiveCount({ items: [{ slot_id: 'a', archived_at: null }] })).toBe(
      1
    )
    expect(
      remotePending({
        slot_id: 'a',
        archived_at: null,
        deferred_remote: { node_id: 'n', destroyed_at: '2026-12-01T00:00:00Z' },
      })
    ).toBe(false)
    expect(
      remotePending({
        slot_id: 'a',
        archived_at: null,
        deferred_remote: { node_id: 'n' },
      })
    ).toBe(true)
  })

  it('shows a load error instead of 共 0 份 when the fetch fails', () => {
    const html = text(
      render(<ArchivedTab />, (c) =>
        failed(c, ARCHIVED_KEY, new ApiError('nope', 503))
      )
    )
    expect(html).toContain('读取归档失败')
    expect(html).not.toContain('共 0 份')
  })
})

describe('ReconcileTab states (P2-9)', () => {
  it('maps only 404 inventory_not_run to never scanned', async () => {
    apiMock.mockRejectedValueOnce(
      new ApiError('还没有盘点结果', 404, 'inventory_not_run')
    )
    await expect(fetchReconcileReport()).resolves.toBeNull()
    apiMock.mockRejectedValueOnce(new ApiError('down', 503))
    await expect(fetchReconcileReport()).rejects.toMatchObject({ status: 503 })
  })

  it('never scanned', () => {
    const html = text(
      render(<ReconcileTab />, (c) => c.setQueryData(RECONCILE_KEY, null))
    )
    expect(html).toContain('尚未扫描')
    expect(html).toContain('还没有扫描结果')
    expect(html).not.toContain('没有发现孤儿')
  })

  it('fetch error is not shown as an empty result', () => {
    const html = text(
      render(<ReconcileTab />, (c) =>
        failed(c, RECONCILE_KEY, new ApiError('down', 503))
      )
    )
    expect(html).toContain('读取对账结果失败')
    expect(html).not.toContain('没有发现孤儿')
    expect(html).not.toContain('尚未对账')
  })

  it('genuinely empty result', () => {
    const html = text(
      render(<ReconcileTab />, (c) =>
        c.setQueryData(RECONCILE_KEY, {
          items: [],
          reconcile: {
            at: '2026-12-20T00:00:00Z',
            autofix: {},
            fixed: null,
            fixes_skipped: null,
          },
        })
      )
    )
    expect(html).toContain('上次对账')
    expect(html).toContain('没有发现孤儿')
  })

  it('stale result after a failed refresh', () => {
    const html = text(
      render(<ReconcileTab />, (c) =>
        staleFailed(c, RECONCILE_KEY, {
          items: [{ check: 'A1', id: 'px-1' }],
          at: '2026-12-20T00:00:00Z',
        })
      )
    )
    expect(html).toContain('刷新失败，下面是上次读到的结果')
    expect(html).toContain('px-1')
  })
})

describe('SlotDetail (P2-8 / P2-9)', () => {
  const detailKey = (id: string) => ['panel', 'slot-lifecycle', 'slot', id]

  it('shows a fetch error instead of loading forever', () => {
    const html = text(
      render(<SlotDetail id='vm-01' onClose={() => {}} />, (c) =>
        failed(c, detailKey('vm-01'), new ApiError('gone', 503))
      )
    )
    expect(html).toContain('读取槽位失败')
    expect(html).not.toContain('加载中')
  })
})
