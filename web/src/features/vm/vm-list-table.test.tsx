import { type ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { renderToReadableStream, renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  classifyGeminiQuotaFamily,
  formatGeminiCredits,
  remainingQuotaTone,
  summarizeGeminiQuotaFamilies,
} from '@/lib/gemini-quota-groups'
import { TooltipProvider } from '@/components/ui/tooltip'
import { SlotIdentity } from '@/components/platform-chip'
import { restrictionTitle } from './clear-restriction'
import { Field } from './detail-section-primitives'
import { FleetPulse } from './fleet-pulse'
import { geminiSlot } from './gemini-slot'
import { VmThemeSwitch } from './list-page'
import { OpenAiDegradationBadge } from './openai-degradation-badge'
import { DEGRADATION_LABEL } from './openai-degradation-state'
import { degradationTooltip } from './openai-degradation-tooltip'
import { VmDetailCard } from './vm-detail-card'
import { VmHeatmapMatrix } from './vm-heatmap-matrix'
import {
  buildVmTableGridTemplate,
  buildVmTableMinWidth,
  clampDataColWidth,
  clampFirstColWidth,
  DATA_COL_DEFAULTS,
  DATA_COL_KEYS,
  DATA_COL_MAX_WIDTH,
  DATA_COL_MIN_WIDTH,
  DATA_COL_WIDTHS_STORAGE_KEY,
  FIRST_COL_DEFAULT_MIN,
  FIRST_COL_MAX_WIDTH,
  FIRST_COL_MIN_WIDTH,
  FIRST_COL_MOBILE_WIDTH,
  FIRST_COL_STORAGE_KEY,
  formatGeminiGeoChip,
  nextColSort,
  nextDataColWidthForKey,
  nextFirstColWidthForKey,
  readDataColWidths,
  readFirstColWidth,
  VmOpsSummaryStrip,
  VmTable,
  writeDataColWidths,
  writeFirstColWidth,
} from './vm-list-table'
import { VmNameField } from './vm-name-field'
import { canReclaimVm } from './vm-owner'
import {
  readVmPageTheme,
  VM_PAGE_THEME_STORAGE_KEY,
  writeVmPageTheme,
} from './vm-page-theme'
import { VmRack } from './vm-rack'
import { bladeState, vmWindows, zoneCounts } from './vm-rack-model'
import { VmRowDetail } from './vm-row-detail'
import { VmSchedulingBlock, VmSchedulingEditor } from './vm-scheduling'
import { draftOf, fmtQuota, patchOf } from './vm-scheduling-model'
import { filterVms, sortVms } from './vm-table'
import {
  COL_ORDER_STORAGE_KEY,
  DEFAULT_COL_ORDER,
  isDefaultColOrder,
  moveCol,
  readColOrder,
  readHiddenCols,
  sanitizeColOrder,
  scopedColStorage,
  writeColOrder,
  writeHiddenCols,
} from './vm-table-columns'

let mockIsMobile = false
vi.mock('@/hooks/use-mobile', () => ({
  useIsMobile: () => mockIsMobile,
}))
vi.mock('./vm-actions-context', () => ({
  useVmActions: () => ({
    openSupplierTag: vi.fn(),
    openSubscriptionExpiry: vi.fn(),
  }),
}))
vi.mock('./vm-action-menu', async (importOriginal) => ({
  ...(await importOriginal<typeof import('./vm-action-menu')>()),
  VmActionMenu: () => null,
}))
vi.mock('./vm-owner-line', () => ({ VmRentedMark: () => null }))
const perms = vi.hoisted(() => ({ admin: false }))
vi.mock('./vm-perms', () => ({ useVmPerms: () => perms }))
vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: ReactNode }) => <a>{children}</a>,
}))
vi.mock('@/components/ui/dialog', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/components/ui/dialog')>()),
  DialogContent: ({ children }: { children: ReactNode }) => <>{children}</>,
}))

function render(over: Partial<Vm> = {}) {
  return renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <VmTable vms={[{ id: 'vm-01', email: 'account@example.com', ...over }]} />
    </QueryClientProvider>
  )
}

/** 「次要信息常显」开着（列表开关存在 localStorage）时渲染。 */
const PINNED = { 'kin.vm.list-pin-sec': '1' }
function withStorage<T>(entries: Record<string, string>, run: () => T): T {
  const store = new Map(Object.entries(entries))
  const fake = {
    getItem: (k: string) => store.get(k) ?? null,
    setItem: (k: string, v: string) => void store.set(k, v),
    removeItem: (k: string) => void store.delete(k),
  }
  const prev = globalThis.localStorage
  Object.defineProperty(globalThis, 'localStorage', {
    configurable: true,
    value: fake,
  })
  try {
    return run()
  } finally {
    Object.defineProperty(globalThis, 'localStorage', {
      configurable: true,
      value: prev,
    })
  }
}

/** 只取第一行的直接单元格；明细未展开，不受内部 span/div 嵌套影响。 */
function firstRowCells(html: string): string[] {
  return html
    .split('data-vm-row="true"')[1]
    .split(/<div role="cell"[^>]*>/)
    .slice(1)
}

describe('fleet today cost wording', () => {
  it('names the Shanghai-calendar spend as Beijing time', () => {
    const html = renderToStaticMarkup(
      <FleetPulse
        vms={[
          {
            id: 'vm-01',
            account_uuid: 'same',
            today_cost: 1.25,
            window_7d_cost: 4.5,
            lifetime_usage: { cost: 18.75, tokens: 200 },
          },
          {
            id: 'vm-02',
            account_uuid: 'same',
            lifetime_usage: { cost: 18.75, tokens: 200 },
          },
        ]}
        filter='all'
        onFilter={() => undefined}
      />
    )

    expect(html).toContain('今日消耗 · 北京时间')
    expect(html).toContain('$1.25')
    expect(html).not.toContain('>今日消耗<')
    expect(html).toContain('7 天窗口余量')
    expect(html).toContain('全周期总消耗 $18.75')
    expect(html).not.toContain('$4.50')
    expect(html).toContain('7 天窗口成败')
    expect(html).not.toContain('7d 余量分布')
    expect(html).not.toContain('7D 成败')
  })

  it('renders only two top-level zones (可用 / 不可用) with inline restricted count inside 可用', () => {
    const html = renderToStaticMarkup(
      <FleetPulse
        vms={[
          {
            id: 'vm-ok',
            has_token: true,
            availability_state: 'available',
            restricted: false,
          } as Vm,
          {
            id: 'vm-res',
            has_token: true,
            availability_state: 'available',
            restricted: true,
            restrict_reasons: ['rate_limited_429'],
          } as Vm,
          {
            id: 'vm-off',
            has_token: true,
            availability_state: 'unavailable',
            schedule_state: 'off',
            schedulable: false,
          } as Vm,
        ]}
        filter='all'
        onFilter={() => undefined}
      />
    )
    expect(html).toContain('可用（含受限 1）')
    expect(html).toContain('>不可用</span>')
    expect(html).not.toContain('>受限</span>')
    expect(html).not.toContain('>额度耗尽</span>')
  })

  it('uses a compact 2-column grid on mobile while keeping the xl 10-column layout', () => {
    const html = renderToStaticMarkup(
      <FleetPulse
        vms={[{ id: 'vm-01', today_cost: 1.25 } as Vm]}
        filter='all'
        onFilter={() => undefined}
      />
    )
    expect(html).toContain('grid-cols-2')
    expect(html).toContain('xl:grid-cols-10')
    expect(html).toContain('p-2.5')
    expect(html).toContain('sm:p-3.5')
  })
})

describe('VM table column layout', () => {
  it('sanitizes unknown and duplicate ids and appends missing ids in default order', () => {
    expect(
      sanitizeColOrder(['total', 'bogus', 'today', 'total', null])
    ).toEqual(['today', ...DEFAULT_COL_ORDER.filter((id) => id !== 'today')])
    for (const raw of [undefined, null, {}, 'today', 1, []]) {
      expect(sanitizeColOrder(raw)).toEqual(DEFAULT_COL_ORDER)
    }
    expect(isDefaultColOrder([...DEFAULT_COL_ORDER])).toBe(true)
    expect(isDefaultColOrder(['account'])).toBe(false)
  })

  it('moves before or after either neighbor and preserves the reference for invalid moves', () => {
    const order = ['today', 'seats', 'total']
    expect(moveCol(order, 'total', 'today', 'before')).toEqual([
      'total',
      'today',
      'seats',
    ])
    expect(moveCol(order, 'total', 'today', 'after')).toEqual([
      'today',
      'total',
      'seats',
    ])
    expect(moveCol(order, 'today', 'total', 'after')).toEqual([
      'seats',
      'total',
      'today',
    ])
    expect(order).toEqual(['today', 'seats', 'total'])
    expect(moveCol(order, 'today', 'today', 'before')).toBe(order)
    expect(moveCol(order, 'unknown', 'today', 'before')).toBe(order)
    expect(moveCol(order, 'today', 'unknown', 'after')).toBe(order)
  })

  it('round trips only the order key, removes default order and tolerates bad JSON or denied storage', () => {
    const getItem = vi.fn<Storage['getItem']>()
    const setItem = vi.fn<Storage['setItem']>()
    const removeItem = vi.fn<Storage['removeItem']>()
    const storage = { getItem, setItem, removeItem }
    const order = moveCol([...DEFAULT_COL_ORDER], 'spend', 'today', 'before')
    writeColOrder(order, storage)
    expect(setItem.mock.calls).toEqual([
      [COL_ORDER_STORAGE_KEY, JSON.stringify(order)],
    ])
    getItem.mockReturnValue(JSON.stringify(order))
    expect(readColOrder(storage)).toEqual(order)
    expect(isDefaultColOrder(order)).toBe(false)
    getItem.mockReturnValue('{bad')
    expect(readColOrder(storage)).toEqual(DEFAULT_COL_ORDER)
    expect(
      getItem.mock.calls.every(([key]) => key === COL_ORDER_STORAGE_KEY)
    ).toBe(true)
    writeColOrder(DEFAULT_COL_ORDER, storage)
    expect(removeItem.mock.calls).toEqual([[COL_ORDER_STORAGE_KEY]])
    getItem.mockImplementation(() => {
      throw new Error('denied')
    })
    setItem.mockImplementation(() => {
      throw new Error('denied')
    })
    removeItem.mockImplementation(() => {
      throw new Error('denied')
    })
    expect(readColOrder(storage)).toEqual(DEFAULT_COL_ORDER)
    expect(() => writeColOrder(order, storage)).not.toThrow()
    expect(() => writeColOrder(DEFAULT_COL_ORDER, storage)).not.toThrow()
  })

  it('keeps resized tracks attached to ids when reordered, hides unpinned tracks and preserves minimum totals', () => {
    const order = moveCol([...DEFAULT_COL_ORDER], 'spend', 'today', 'before')
    const widths = {
      account: 111,
      exit: 112,
      sched: 201,
      health: 202,
      '5h': 105,
      '7d': 106,
      fable: 107,
      spend: 333,
      today: 222,
    }
    expect(buildVmTableGridTemplate(false, null, widths, true, order)).toBe(
      '34px minmax(240px,max-content) 111px 112px 201px 202px 105px 106px 107px 333px 222px minmax(80px,auto) minmax(40px,auto) minmax(40px,auto) minmax(60px,auto) minmax(62px,auto) 56px'
    )
    const moved = moveCol(order, 'exit', 'spend', 'after')
    expect(
      buildVmTableGridTemplate(false, null, widths, true, moved)
    ).toContain('107px 333px 112px 222px')
    const hidden = buildVmTableGridTemplate(false, null, widths, false, moved)
    expect(hidden).not.toContain('111px')
    expect(hidden).not.toContain('112px')
    expect(hidden).toContain('107px 333px 222px')
    for (const pinned of [false, true]) {
      expect(buildVmTableMinWidth(true, 320, widths, pinned, moved)).toBe(
        buildVmTableMinWidth(true, 320, widths, pinned)
      )
    }
  })

  it('reads and writes account, exit and sched widths with the existing clamp and rejects unknown keys', () => {
    const widths = {
      account: 1,
      exit: 5000,
      sched: 190.6,
      health: 205,
      '5h': 115,
      '7d': 116,
      fable: 117,
      bogus: 99,
    }
    withStorage({}, () => {
      writeDataColWidths(widths)
      expect(
        JSON.parse(localStorage.getItem(DATA_COL_WIDTHS_STORAGE_KEY)!)
      ).toEqual({
        account: 1,
        exit: 5000,
        sched: 190.6,
        health: 205,
        '5h': 115,
        '7d': 116,
        fable: 117,
      })
      expect(readDataColWidths()).toEqual({
        account: 28,
        exit: 960,
        sched: 191,
        health: 205,
        '5h': 115,
        '7d': 116,
        fable: 117,
      })
      expect(localStorage.getItem(COL_ORDER_STORAGE_KEY)).toBeNull()
      expect(localStorage.getItem(FIRST_COL_STORAGE_KEY)).toBeNull()
    })
  })

  it('renders reordered header labels and first-row contents in the same order with every visible resizer', () => {
    const order = moveCol([...DEFAULT_COL_ORDER], 'spend', 'today', 'before')
    const html = withStorage(
      { ...PINNED, [COL_ORDER_STORAGE_KEY]: JSON.stringify(order) },
      () => render({ total_cost: 987, today_requests: 123 })
    )
    const headers = [
      ...html.matchAll(/role="columnheader" data-col-id="([^"]+)"/g),
    ].map((m) => m[1])
    const row = html.split('data-vm-row="true"')[1]
    const cells = [...row.matchAll(/role="cell" data-col-id="([^"]+)"/g)].map(
      (m) => m[1]
    )
    expect(headers).toEqual(order)
    expect(cells).toEqual(order)
    expect(html.indexOf('全周期总消耗</button>')).toBeLessThan(
      html.indexOf('今日请求数</button>')
    )
    const contents = firstRowCells(html)
    expect(contents[2 + order.indexOf('spend')]).toContain('$987.00')
    expect(contents[2 + order.indexOf('today')]).toBe('123</div>')
    for (const id of order) {
      expect(html).toContain(`data-col-resizer="${id}" draggable="false"`)
    }
    expect(
      html.match(/aria-keyshortcuts="Alt\+ArrowLeft Alt\+ArrowRight"/g)
    ).toHaveLength(order.length)
    expect(html).toContain('还原列布局')
    for (const raw of ['{bad', '{}', 'null', '"total"']) {
      const fallback = withStorage(
        { ...PINNED, [COL_ORDER_STORAGE_KEY]: raw },
        () => render()
      )
      expect(
        [
          ...fallback.matchAll(/role="columnheader" data-col-id="([^"]+)"/g),
        ].map((m) => m[1])
      ).toEqual(DEFAULT_COL_ORDER)
      expect(fallback).not.toContain('还原列布局')
    }
  })
})

describe('Claude account warm-up', () => {
  const vm: Vm = {
    id: 'vm-warmup',
    platform: 'anthropic',
    max_rpm: 12,
    rpm_override: true,
    warmup: {
      phase: 'warming',
      started_at: '2026-01-01T00:00:00Z',
      accumulated_minutes: 10,
      target_rpm: 12,
      last_fatal_at: null,
    },
  }

  function block(value: Vm) {
    return renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmSchedulingBlock vm={value} />
      </QueryClientProvider>
    )
  }

  it('offers admins one action and reports elapsed time and RPM', () => {
    perms.admin = true
    try {
      const active = block({ ...vm, max_rpm: 8 })
      expect(active).toContain('预热中')
      expect(active).toContain('已累计 10 分钟 · 目标 12 RPM')
      expect(active).toContain('当前上限 8 RPM')
      expect(active).toContain('关闭预热')
      expect(active).not.toContain('开始预热')
      const inactive = block({ ...vm, warmup: null })
      expect(inactive).toContain('开始预热')
      expect(inactive).not.toContain('关闭预热')
      expect(block({ id: 'vm-codex', platform: 'openai' })).not.toContain(
        '开始预热'
      )
    } finally {
      perms.admin = false
    }
  })

  it.each([
    ['paused', '预热暂停'],
    ['abnormal', '预热异常'],
  ] as const)(
    'shows %s in list and detail without non-admin controls',
    (phase, label) => {
      const value = { ...vm, warmup: { ...vm.warmup!, phase } }
      const detail = block(value)
      expect(detail).toContain(label)
      expect(detail).not.toContain('关闭预热')
      expect(render(value)).toContain(label)
    }
  )
})

describe('VM scheduling priority', () => {
  it.each(['anthropic', 'openai'] as const)(
    'patches family limits on %s and reserves physical slots for Claude',
    (platform) => {
      const vm: Vm = { id: 'example', platform }
      const draft = draftOf(vm)
      draft.seats = { own: true, value: 5 }
      draft.primary = { own: true, value: 2 }
      draft.subagents = { own: true, value: 0 }
      expect(patchOf(vm, draft)).toEqual({
        ...(platform === 'anthropic' ? { session_slots: 5 } : {}),
        max_primary_sessions: 2,
        max_subagents_per_session: 0,
      })
    }
  )

  it.each(['anthropic', 'openai'] as const)(
    'shows and edits the same %s priority throughout the panel',
    (platform) => {
      const vm: Vm = {
        id: 'vm-01',
        platform,
        schedule_level: 8,
        schedule_level_mode: 'manual',
        weight: 42,
      }
      const list = render(vm)
      expect(list).toContain('>调度 · 优先级<div role="separator"')
      expect(list).toMatch(
        /text-blue-800[^"]*shadow-\[inset_0_0_0_1px_currentColor\][^"]*"[^>]*>P8</
      )
      expect(list).not.toMatch(/等级|权重/)

      const detail = renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <VmSchedulingBlock vm={vm} />
        </QueryClientProvider>
      )
      expect(detail).toContain('>调度优先级</span>')
      expect(detail).toContain('>8 · 手动</span>')

      const editor = renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <VmSchedulingEditor vm={vm} />
        </QueryClientProvider>
      )
      expect(editor).toContain('role="radiogroup" aria-label="调度优先级"')
      expect(editor).toMatch(/role="radio" aria-checked="true"[^>]*>8</)
    }
  )

  it('does not substitute legacy weight when priority is missing', () => {
    expect(render({ weight: 4 })).toMatch(/>P—</)
  })
})

describe('VM row interaction and health', () => {
  it.each(['m', 'l'] as const)(
    'shows quota notices in the visible %s card body',
    (size) => {
      const cases = [
        {
          state: 'partial',
          snapshot_state: 'fresh',
          label: '部分模型受限（1/2）',
        },
        { state: 'unknown', snapshot_state: 'fresh', label: '额度状态未知' },
        {
          state: 'unknown',
          snapshot_state: 'stale',
          label: '额度快照已过期，待刷新',
        },
      ] as const
      for (const { state, snapshot_state, label } of cases) {
        const vm = geminiSlot({
          id: 'quota-gemini',
          name: 'Gemini',
          proxy_id: 'proxy-01',
          auth_state: 'authorized',
          auth_method: 'oauth',
          runtime_ready: false,
          billing_ready: false,
          proxy_ready: true,
          kernel_version: '0.3.0',
          created_at: null,
          updated_at: null,
          models_discovered: true,
          models: ['gemini-4-neon-high', 'gemini-4-flash'],
          account: null,
          quota_status: {
            state,
            snapshot_state,
            model_count: 2,
            exhausted_models: state === 'partial' ? ['gemini-4-neon-high'] : [],
            unknown_count: state === 'unknown' ? 1 : 0,
            reset_at: null,
            checked_at: null,
          },
        })
        const markup = renderToStaticMarkup(
          <QueryClientProvider client={new QueryClient()}>
            <VmRack vms={[vm]} size={size} filter='all' />
          </QueryClientProvider>
        )
        // Attribute-only title text is not visible or accessible on touch cards.
        expect(markup.replace(/<[^>]*>/g, '')).toContain(label)
      }
    }
  )

  it('shows family limits and the waiting children on a Claude root seat', () => {
    const vm: Vm = {
      id: 'vm-01',
      session_slots: 6,
      seats_max: 2,
      max_primary_sessions: 2,
      max_primary_sessions_override: true,
      max_subagents_per_session: 0,
      max_subagents_per_session_override: true,
      seat_sessions: [
        {
          index: 0,
          session_id: 'root',
          state: 'idle',
          inflight: 0,
          subagents_running: 0,
          subagents_queued: 2,
          subagents_max: 0,
        },
      ],
    }
    const block = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmSchedulingBlock vm={vm} />
      </QueryClientProvider>
    )
    expect(block).toContain('主会话上限')
    expect(block).toContain('子代理 0/0 · 排队 2')
    expect(block).toContain('当前实例单独指定；全局 不限')
    expect(
      renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <VmSchedulingBlock vm={{ id: 'legacy' }} />
        </QueryClientProvider>
      )
    ).toContain('不限（共享主会话占位）')
    const editor = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmSchedulingEditor vm={vm} />
      </QueryClientProvider>
    )
    expect(editor).toContain('控制每台 VM 的会话占位数')
    expect(editor).toContain('已成功对话在空闲窗口内保持粘性占座')
    expect(editor).toContain('跟随 · 6')
    expect(editor).toMatch(/<select[^>]*aria-label="每个主会话的子代理上限"/)
    expect(editor).toContain('<option value="20">20</option>')
  })
  it('opens detail from a left button and exposes a separate expand control', () => {
    const html = render()
    expect(html).toContain('aria-label="打开 vm-01 详情页"')
    expect(html).toContain('aria-expanded="false"')
    expect(html).toContain('aria-controls="vm-row-detail-vm-01"')
    expect(html).not.toContain('role="button"')
  })

  it('shows request success rate and never infers health without requests', () => {
    const buckets = Array.from({ length: 48 }, (_, i): [number, number] =>
      i === 47 ? [99, 1] : [0, 0]
    )
    const html = render({ health_24h: buckets })
    expect(html).toContain('>99.0%</b>')
    expect(html).toContain('>99/100</span>')
    expect(render({ health_24h: null })).toContain('24h 无请求')
    expect(render({ health_24h: null })).not.toContain('主机内存紧张')
  })
})

describe('VM account column kernel label', () => {
  it('shares the VM table and rack with a host Gemini account without VM controls or fake readiness', () => {
    const gemini = geminiSlot({
      id: 'gemini-fixture',
      name: 'Gemini account',
      proxy_id: 'px-011f7746',
      auth_state: 'authorized',
      runtime_ready: false,
      billing_ready: false,
      auth_method: 'oauth',
      kernel_version: '0.3.0-rc.1',
      created_at: null,
      updated_at: null,
      models: [],
      account: null,
    })
    expect(filterVms([gemini], 'px-011f', 'unavailable', 'gemini')).toEqual([
      gemini,
    ])
    expect(filterVms([gemini], '', 'all', 'gpt')).toEqual([])
    expect(filterVms([gemini], '', 'all', 'claude')).toEqual([])

    const openai = { id: 'vm-02', platform: 'openai', has_token: true }
    const renderSlots = (nodes: ReactNode) =>
      renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          {nodes}
        </QueryClientProvider>
      )
    const table = renderSlots(<VmTable vms={[openai, gemini]} />)
    expect(table).toContain('aria-label="openai"')
    expect(table).toContain('data-vm-table')
    expect(table).toContain('Fable / 模型')
    for (const label of [
      'Gemini account',
      '已完成官方 Google 授权',
      '尚未拉取模型，不能调度',
      'px-011f7746',
      '待拉取',
    ]) {
      expect(table).toContain(label)
    }
    expect(table).not.toContain('CRAGAnti')
    expect(table).not.toContain('宿主机')
    expect(table).not.toContain('运行就绪')

    const rack = renderSlots(<VmRack vms={[gemini]} filter='all' size='l' />)
    for (const label of [
      'Gemini account',
      'CRAGGemini',
      '宿主机',
      '已完成官方 Google 授权',
      '尚未拉取模型，不能调度',
      'px-011f7746',
    ]) {
      expect(rack).toContain(label)
    }
    expect(rack).not.toContain('CRAGAnti')
    expect(rack).not.toContain('运行就绪')
    const hostOnly = renderSlots(<VmTable vms={[gemini]} />)
    expect(hostOnly).toContain('role="switch"')
    expect(hostOnly).not.toContain('24h 无请求')
    expect(hostOnly).toContain('>模型<')
    expect(hostOnly).not.toContain('模型 · 遥测')
    expect(hostOnly).not.toContain('不适用')
  })

  it('renders a Gemini slot proxy with the same chip as a normal slot', () => {
    const pool = [
      {
        id: 'px-011f7746',
        host: '1.2.3.4',
        port: 1080,
        status: 'ok',
        latency_ms: 88,
      },
    ]
    const gemini = geminiSlot(
      {
        id: 'gemini-proxy',
        name: 'Gemini proxy',
        proxy_id: 'px-011f7746',
        auth_state: 'authorized',
        runtime_ready: false,
        billing_ready: false,
        auth_method: 'oauth',
        kernel_version: null,
        created_at: null,
        updated_at: null,
        models: [],
        account: null,
      },
      undefined,
      pool
    )
    const normal: Vm = {
      id: 'vm-01',
      has_token: true,
      proxy: pool[0],
      proxy_id: 'px-011f7746',
    }
    const chip = (vm: Vm) =>
      renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <VmRack vms={[vm]} filter='all' size='l' />
        </QueryClientProvider>
      ).match(/<div[^>]*bg-ok-1[^>]*>.*?<\/div>/)?.[0]
    const geminiChip = chip(gemini)
    expect(geminiChip).toContain('>1.2.3.4:1080</span>')
    expect(geminiChip).toContain('>88</span>')
    expect(geminiChip).toBe(chip(normal))

    const namedChip = chip({
      ...normal,
      proxy: { ...pool[0], label: '  出口 A  ' },
    })
    expect(namedChip).toContain('>出口 A</span>')
    expect(namedChip).toContain('>88</span>')
    expect(namedChip).toContain('title="出口 A · 1.2.3.4:1080 · 88ms"')
  })

  it('keeps Gemini rows and cards compact and hides stale eligibility after a newer verified run', () => {
    const verified = geminiSlot({
      id: 'verified-gemini',
      name: 'Verified Gemini',
      proxy_id: 'px-011f7746',
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      billing_ready: true,
      kernel_version: '0.3.0',
      created_at: null,
      updated_at: null,
      models_discovered: true,
      models: ['gemini-2.5-pro'],
      last_inference: {
        state: 'completed',
        model: 'gemini-2.5-pro',
        started_at: '2026-11-24T02:00:00Z',
        finished_at: '2026-11-24T02:00:05Z',
        error_code: null,
      },
      account: {
        state: 'ok',
        checked_at: '2026-11-24T01:00:00Z',
        email: 'a@example.com',
        project_id: null,
        region: null,
        plan: null,
        expires_at: null,
        eligibility: 'verification_required',
        quotas: [],
        credits: [],
      },
    })
    const html = (node: ReactNode) =>
      renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          {node}
        </QueryClientProvider>
      )
    const table = html(<VmTable vms={[verified]} />)
    expect(table).toContain('data-vm-row')
    expect(table).toMatch(/data-vm-row[^>]*class="[^"]*h-\[38px\]/)
    expect(table).not.toContain('min-h-[38px]')
    for (const view of [
      table,
      html(<VmRack vms={[verified]} size='l' filter='all' />),
      html(<VmRack vms={[verified]} size='s' filter='all' />),
    ]) {
      expect(view).toContain('最近连通测试通过')
      expect(view).not.toContain('VALIDATION_REQUIRED')
      expect(view).not.toContain('text-[color:var(--status-caution)]')
    }
  })

  it('projects completed Gemini accounts into 可用/在池 while keeping pending, cancelled and failed out of 在池', () => {
    const candidate: NonNullable<Vm['gemini']> = {
      id: 'pending-gemini',
      name: 'Pending Gemini',
      proxy_id: 'px-011f7746',
      auth_state: 'authorized',
      auth_method: 'api_key',
      runtime_ready: false,
      billing_ready: false,
      kernel_version: '0.3.0',
      created_at: null,
      updated_at: null,
      models_discovered: true,
      models: ['gemini-2.5-pro'],
      account: null,
    }
    const pending = geminiSlot(candidate)
    const states = ['cancelled', 'failed', 'completed'] as const
    const [cancelled, failed, verified] = states.map((state) =>
      geminiSlot({
        ...candidate,
        id: `${state}-gemini`,
        name: `${state} Gemini`,
        last_inference: {
          state,
          model: candidate.models[0],
          started_at: '2026-11-22T09:00:00Z',
          finished_at: '2026-11-22T09:00:05Z',
          error_code: state === 'failed' ? 'gemini_location_unsupported' : null,
        },
      })
    )
    const vms = [pending, cancelled, failed, verified]
    expect(zoneCounts(vms)).toEqual({
      available: 4,
      unavailable: 0,
    })
    expect(filterVms(vms, '', 'available', 'gemini')).toEqual(vms)
    expect(filterVms(vms, '', 'unavailable', 'gemini')).toEqual([])

    for (const view of [
      <VmTable vms={vms} />,
      <VmRack vms={vms} size='l' filter='all' />,
      <VmRack vms={vms} size='s' filter='all' />,
    ]) {
      const html = renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          {view}
        </QueryClientProvider>
      )
      expect(html).toContain('已配置 API Key')
      expect(html).toContain('已发现 1 个模型')
      expect(html).toContain('候选条件已满足')
      expect(html).toContain('待验证')
      expect(html).toContain('尚无测试或推理记录')
      expect(html).toContain('最近连通测试已取消')
      expect(html).toContain('最近连通测试通过')
      expect(html).toContain('最近连通测试失败')
      expect(html).toContain('Google 403：地区不受支持或账号受限')
      expect(html).toContain('gemini-2.5-pro')
      expect(html).not.toContain('无效凭证')
      expect(html).not.toContain('近期推理完成')
      expect(html).toContain('role="switch"')
    }

    const pulse = renderToStaticMarkup(
      <FleetPulse vms={vms} filter='available' onFilter={() => undefined} />
    )
    expect(pulse).toContain('可用')
    expect(pulse).not.toContain('受限')
  })

  it.each(['wrap', 'cc'] as const)(
    'renders %s as a silver standard kernel',
    (dataplane) => {
      const html = render({ resolved_dataplane: dataplane })
      expect(html).toMatch(/class="[^"]*bg-zinc-200[^"]*"[^>]*>默认<\/span>/)
      expect(html).not.toContain('>crag</span>')
      expect(html).toContain('account@example.com')
    }
  )

  it.each(['legacy', 'v2'] as const)(
    'renders CRAG %s as orange crag',
    (version) => {
      const html = render({
        resolved_dataplane: 'crag',
        resolved_crag_kernel_version: version,
      })
      expect(html).toMatch(/class="[^"]*bg-orange-200[^"]*"[^>]*>crag<\/span>/)
      expect(html).not.toContain('>默认</span>')
    }
  )

  it('uses the resolved route instead of the configured override', () => {
    expect(render({ dataplane: 'wrap', resolved_dataplane: 'crag' })).toContain(
      '>crag</span>'
    )
    expect(render({ dataplane: 'crag', resolved_dataplane: 'wrap' })).toContain(
      '>默认</span>'
    )
  })

  it('supports older responses without a resolved route', () => {
    expect(render({ dataplane: 'crag' })).toContain('>crag</span>')
    expect(render()).toContain('>默认</span>')
  })

  it('shows the platform mark, stable VM number, email and enrollment independently of the auth scheme', () => {
    const vm: Partial<Vm> = {
      has_token: true,
      auth_scheme: 'authorization_bearer',
      subscription_type: 'max',
      runtime_type: 'kvm',
      node_name: '测试集群',
    }
    const html = render(vm)
    expect(html).toContain('aria-label="anthropic"')
    // 默认表行优先显示完整邮箱（不做 5...@5 破坏性截断），槽位编号 badge 可见。
    expect(html).not.toMatch(/>accou\.\.\.@examp</)
    expect(html).toContain('>account@example.com</span>')
    expect(html).toContain('data-slot-code="vm-01"')
    expect(html).toContain('account@example.com · kvm · oauth · 测试集群')
    // 常显：完整邮箱和运行方式在单独的「账号」列里。
    const pinned = withStorage(PINNED, () => render(vm))
    for (const label of [
      'vm-01',
      'account@example.com',
      'Max',
      'kvm',
      'oauth',
      '测试集群',
    ]) {
      expect(pinned).toMatch(new RegExp(`>${label}</(?:span|div)>`))
    }
    expect(pinned).toContain('title="account@example.com"')
    expect(html).not.toContain('订阅 未知')
    expect(html).not.toContain('01·account')
    expect(
      withStorage(PINNED, () =>
        render({
          ...vm,
          credential_mode: 'setup-token',
          oauth_registration: 'oauth',
        })
      )
    ).toContain('>oauth</span>')
    expect(
      withStorage(PINNED, () =>
        render({
          ...vm,
          credential_mode: 'setup-token',
          oauth_registration: 'console',
        })
      )
    ).toContain('>console</span>')
    expect(render({ platform: 'openai', has_token: true })).toContain(
      'aria-label="openai"'
    )
    expect(
      withStorage(PINNED, () => render({ platform: 'openai', has_token: true }))
    ).toContain('>local</span>')
  })
})

describe('VM list summary and toggles', () => {
  it('shows lifetime cost in table and matrix rows, dedupes group and fleet totals', () => {
    const shared: Vm = {
      id: 'slot-a',
      name: 'Slot A',
      has_token: true,
      availability_state: 'available',
      account_uuid: 'shared',
      lifetime_usage: { cost: 21.5, tokens: 420 },
      window_7d_cost: 7.25,
      utilization_7d: 0.42,
    }
    const independent: Vm = {
      ...shared,
      id: 'slot-c',
      name: 'Slot C',
      credential_lifecycle: {
        lifecycle_id: 'lc-c',
        credential_key: 'shared',
        provider: 'anthropic',
        status: 'active',
        loaded_at: null,
        requests: 1,
        success_requests: 1,
        error_requests: 0,
        total_cost: 4.25,
        total_tokens: 20,
      },
    }
    const vms = [shared, { ...shared, id: 'slot-b' }, independent]
    const html = withStorage(
      { 'kin.vm.heat-group': '1', 'kin.vm.list-group': '1' },
      () =>
        renderToStaticMarkup(
          <QueryClientProvider client={new QueryClient()}>
            <VmTable vms={vms} />
            <VmHeatmapMatrix vms={vms} />
            <VmOpsSummaryStrip vms={vms} />
          </QueryClientProvider>
        )
    )
    expect(html).toContain('data-col-id="spend"')
    expect(html).toContain('data-vm-heat-card="slot-a"')
    expect(html).toContain('凭证全生命周期统计')
    expect(html).toContain('单凭证全生命周期总消耗（按官方 API 列表价估算）')
    expect(html).toContain('$21.50')
    expect(html).toContain('$4.25')
    expect(html.match(/\$25\.75/g)?.length).toBeGreaterThanOrEqual(3)
    expect(html).not.toContain('$7.25')
    expect(html).toContain('42%')
    expect(html).toMatch(/最高 .*?\$21\.50/)
  })

  it('renders the fleet summary and both list toggles', () => {
    const buckets = Array.from({ length: 48 }, (_, i): [number, number] =>
      i === 47 ? [9, 1] : [0, 0]
    )
    const html = render({ health_24h: buckets, seats_used: 1, seats_max: 4 })
    expect(html).toContain('aria-label="全局汇总"')
    expect(html).toContain('>可用</div>')
    expect(html).toContain('>今日请求数</button>')
    expect(html).toContain('>近 24h 请求</div>')
    expect(html).not.toContain('>24h 请求')
    expect(html).toContain('北京时间今日 0')
    expect(html).toContain('>全周期总消耗</button>')
    expect(html).toContain('>全周期总消耗</div>')
    expect(html).not.toContain('data-col-id="total"')
    expect(html).not.toContain('7 天窗口花费')
    expect(html).not.toContain('7D 花费')
    expect(html).not.toContain('>今日</div>')
    expect(html).toContain('>90.0%</b>')
    expect(html).toContain('失败 1')
    expect(html).toMatch(/aria-pressed="false"[^>]*>.*按状态分组/)
    expect(html).toMatch(/aria-pressed="false"[^>]*>.*次要信息常显/)
    expect(html).toContain('data-pin="false"')

    // Regression guard for vm-rack-blade.tsx:660: restricted slot lives in available zone
    // and must still render its inline restricted reason badge in VmRack, plus weight draft/patch.
    const restrictedSlot: Vm = {
      id: 'vm-res-1',
      name: 'Restricted 1',
      has_token: true,
      has_refresh: true,
      availability_state: 'available',
      restricted: true,
      restrict_reasons: ['rate_limited_429'],
      schedule_state: 'on',
      utilization_5h: 0.2,
      utilization_7d: 0.3,
    }
    const rackHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmRack vms={[restrictedSlot]} filter='all' size='l' />
      </QueryClientProvider>
    )
    expect(rackHtml).toContain('受限 · 429 限流')

    const baseDraft = draftOf({ id: 'vm-w', weight: 10 })
    expect(baseDraft.weight).toEqual({ own: false, value: 10 })
    expect(
      patchOf(
        { id: 'vm-w', weight: 10 },
        { ...baseDraft, weight: { own: true, value: 30 } }
      )
    ).toEqual({ weight: 30 })
    const customDraft = draftOf({ id: 'vm-w', weight: 30 })
    expect(customDraft.weight).toEqual({ own: true, value: 30 })
    expect(
      patchOf(
        { id: 'vm-w', weight: 30 },
        { ...customDraft, weight: { own: false, value: 30 } }
      )
    ).toEqual({ weight: null })
  })
})

describe('Codex rack concurrency', () => {
  function rack(size: 's' | 'm' | 'l', fields: Partial<Vm>) {
    const vm: Vm = {
      id: 'vm-c1',
      platform: 'openai',
      has_token: true,
      seats_max: null,
      seats_used: null,
      session_active: 3,
      session_max: 8,
      ...fields,
    }
    return renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmRack vms={[vm]} filter='all' size={size} />
      </QueryClientProvider>
    )
  }

  it.each(['s', 'm', 'l'] as const)(
    'shows in-flight requests rather than retained sessions on %s cards',
    (size) => {
      const html = rack(size, { inflight: 1, max_concurrency: 4 })
      expect(html).toContain('在途请求 1/4')
      expect(html).toContain('>1</b>/4')
      expect(html).toContain('width:25%')
    }
  )

  it('distinguishes idle from missing readings and caps the bar, not the count', () => {
    expect(rack('s', { inflight: 0, max_concurrency: 1 })).toContain('>0</b>/1')
    expect(rack('s', { max_concurrency: 4 })).toContain('—/4')
    expect(rack('s', { inflight: 2 })).not.toContain('在途请求 2/')
    const busy = rack('s', { inflight: 3, max_concurrency: 2 })
    expect(busy).toContain('>3</b>/2')
    expect(busy).not.toContain('width:150%')
  })
})

describe('Gemini VM page full UI alignment', () => {
  it('renders Gemini OAuth quota windows, health, seats, cost ledger, pulse, row detail, and sorting', async () => {
    const buckets = Array.from({ length: 48 }, (_, i): [number, number] =>
      i === 47 ? [19, 1] : [0, 0]
    )
    const gemini = geminiSlot({
      id: 'gem-pro-1',
      name: 'Gemini Pro 1',
      proxy_id: 'px-gem',
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      billing_ready: true,
      kernel_version: '0.4.9',
      max_concurrency: 10,
      active_slots: 1,
      inflight: 1,
      created_at: null,
      updated_at: null,
      models_discovered: true,
      models: ['gemini-2.5-pro', 'claude-sonnet-4-6-high'],
      last_inference: {
        state: 'completed',
        model: 'gemini-2.5-pro',
        started_at: '2026-11-24T02:00:00Z',
        finished_at: '2026-11-24T02:00:04Z',
        error_code: null,
      },
      usage: {
        today_cost: 3.45,
        today_requests: 20,
        today_tokens: 150000,
        today_input_tokens: 100000,
        today_output_tokens: 30000,
        today_cache_read_tokens: 20000,
        today_cache_creation_tokens: 0,
        cache_hit_rate: 0.1667,
        window_5h_cost: 1.25,
        window_5h_requests: 8,
        window_5h_tokens: 50000,
        window_7d_cost: 12.34,
        window_7d_requests: 40,
        window_7d_success: 38,
        window_7d_errors: 2,
        window_7d_tokens: 450000,
        total_cost: 28.9,
        total_tokens: 900000,
        health_24h: buckets,
      },
      account: {
        state: 'ok',
        checked_at: '2026-11-24T01:00:00Z',
        email: 'gem@example.com',
        project_id: 'proj-1',
        region: 'us',
        plan: 'Google AI Pro',
        expires_at: '2030-01-01T00:00:00Z',
        quotas: [],
        quota_groups: [
          {
            name: 'Gemini',
            windows: [
              {
                id: 'gemini-5h',
                period: '5h',
                remaining_fraction: 0.25,
                reset_at: '2030-01-01T05:00:00Z',
              },
              {
                id: 'gemini-weekly',
                period: 'weekly',
                remaining_fraction: 0.6,
                reset_at: '2030-01-07T00:00:00Z',
              },
            ],
          },
          {
            name: 'Gemini Argon',
            windows: [
              {
                id: 'gemini-argon-wtu-weekly',
                period: 'weekly',
                remaining_fraction: 0,
                reset_at: '2031-01-07T00:00:00Z',
              },
            ],
          },
          {
            name: 'Claude / 3P',
            windows: [
              {
                id: '3p-weekly',
                period: 'weekly',
                remaining_fraction: 0,
                reset_at: '2031-01-07T00:00:00Z',
              },
              {
                id: '3p-5h',
                period: '5h',
                remaining_fraction: 0,
                reset_at: '2030-01-01T05:00:00Z',
              },
            ],
          },
        ],
        credits: [],
      },
    })

    // Quota & state mapping
    expect(bladeState(gemini)).toBe('live')
    expect(vmWindows(gemini).map((w) => [w.key, w.pct])).toEqual([
      ['5h', 75],
      ['7d', 40],
    ])
    expect(gemini.seats_used).toBe(1)
    expect(gemini.seats_max).toBe(10)

    const renderNode = (node: ReactNode) =>
      renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          {node}
        </QueryClientProvider>
      )

    // 1. Table aligns every column + summary bar without "普通槽" split copy or Fable "不适用"
    const table = renderNode(<VmTable vms={[gemini]} />)
    expect(table).toContain('>95.0%</b>')
    expect(table).toContain('>75%</span>')
    expect(table).toContain('>40%</span>')
    expect(table).toContain('>模型<')
    expect(table).not.toContain('模型 · 遥测')
    expect(table).toContain('>可用 1/2 模型</span>')
    expect(table).not.toContain('不适用')
    expect(table).not.toContain('CRAGAnti')
    expect(table).toContain('1/1')
    expect(table).toContain('$28.90')
    expect(table).not.toContain('$12.34')
    expect(table).toContain('>Pro</span>')
    expect(table).toContain('>gem@example.com</span>')
    expect(table).not.toContain('普通槽 24h')

    // 2. Grid L and S cards render aligned quota bars, cost ledger, seats, and Gemini stripe
    const rackStream = await renderToReadableStream(
      <QueryClientProvider client={new QueryClient()}>
        <VmRack vms={[gemini]} filter='all' size='l' />
      </QueryClientProvider>
    )
    await rackStream.allReady
    const rackL = await new Response(rackStream).text()
    expect(rackL).toContain('--tier-gemini-solid')
    expect(rackL).toContain('75%')
    expect(rackL).toContain('40%')
    expect(rackL).toContain('$1.25')
    expect(rackL).toContain('$12.34')
    expect(rackL).toContain('$28.90')
    expect(rackL).toContain('刷新数据')
    expect(rackL).toContain('拉取模型')
    expect(rackL).toContain('在途')

    const rackS = renderNode(<VmRack vms={[gemini]} filter='all' size='s' />)
    expect(rackS).toContain('--tier-gemini-solid')
    expect(rackS).toContain('$29')

    // 3. FleetPulse includes Gemini headroom, today spend, and 7d success rate
    const pulse = renderNode(
      <FleetPulse vms={[gemini]} filter='all' onFilter={() => undefined} />
    )
    expect(pulse).toContain('60%')
    expect(pulse).toContain('$3.45')
    expect(pulse).toContain('95.0%')
    expect(pulse).toContain('38 成 · 2 败')
    expect(pulse).not.toContain('普通槽')

    // 4. Expanded VmRowDetail renders all 3 cards + multi-group quota breakdown
    const detail = renderNode(
      <VmRowDetail
        id='row-gem-pro-1'
        vm={gemini}
        now={Date.parse('2030-01-01T02:00:00Z')}
        onOpenDetail={() => undefined}
      />
    )
    expect(detail).toContain('请求健康')
    expect(detail).toContain('用量窗口')
    expect(detail).toContain('共享额度分组明细')
    expect(detail).toContain('Claude / 3P')
    expect(detail).toContain('Gemini Argon')
    expect(detail).toContain('成本')
    expect(detail).toContain('$3.45')

    // 5. SlotIdentity identifies Gemini instead of Claude; email-first with custom name in tooltip
    const identity = renderNode(<SlotIdentity vm={gemini} compact />)
    expect(identity).toContain('>Gemini</span>')
    expect(identity).toContain('>gem@example.com</span>')
    expect(identity).toContain(
      'title="gem@example.com · Gemini Pro 1 · gem-pro-1"'
    )
    expect(identity).not.toContain('>Claude</span>')

    // 5b. All three platforms show full email first (CSS truncate, no 5...@5 collision) and support showSlotCode toggle
    const sampleEmail = '12345678@gmail21321.com'
    const allSlots: Vm[] = [
      {
        id: 'vm-c1',
        slot_code: 'vm-a-01',
        name: 'Claude 1',
        platform: 'anthropic',
        email: sampleEmail,
        has_token: true,
      },
      {
        id: 'vm-o1',
        slot_code: 'vm-c-01',
        name: 'Codex 1',
        platform: 'openai',
        family: 'codex',
        email: sampleEmail,
        has_token: true,
      },
      { ...gemini, id: 'gem-e1', slot_code: 'g-01', email: sampleEmail },
    ]
    for (const slot of allSlots) {
      const tableShown = withStorage(PINNED, () =>
        renderNode(<VmTable vms={[slot]} showSlotCode />)
      )
      expect(tableShown).toContain(`>${sampleEmail}</span>`)
      expect(tableShown).toContain(`data-slot-code="${slot.slot_code}"`)
      const tableHidden = withStorage(PINNED, () =>
        renderNode(<VmTable vms={[slot]} showSlotCode={false} />)
      )
      expect(tableHidden).toContain(`>${sampleEmail}</span>`)
      expect(tableHidden).not.toContain(`data-slot-code="${slot.slot_code}"`)

      const rackLHtml = renderNode(
        <VmRack vms={[slot]} filter='all' size='l' showSlotCode />
      )
      expect(rackLHtml).toContain(`>${sampleEmail}</div>`)
      expect(rackLHtml).toContain(`data-slot-code="${slot.slot_code}"`)
      expect(
        renderNode(
          <VmRack vms={[slot]} filter='all' size='s' showSlotCode={false} />
        )
      ).not.toContain(`data-slot-code="${slot.slot_code}"`)
      // SlotIdentity 邮箱优先，自定义名和编号放悬停 title
      const slotIdentityHtml = renderNode(
        <SlotIdentity vm={slot} compact showSlotCode />
      )
      expect(slotIdentityHtml).toContain(`>${sampleEmail}</span>`)
      expect(slotIdentityHtml).toContain(`>${slot.slot_code}</span>`)
    }

    // 5c. Expanded VmRowDetail shows CredentialLifecycleStrip when credential_lifecycle is attached
    const detailWithLifecycle = renderNode(
      <VmRowDetail
        id='row-gem-lc'
        vm={{
          ...gemini,
          credential_lifecycle: {
            lifecycle_id: 'lc-gem-1',
            credential_key: 'gemini:gem-pro-1',
            provider: 'gemini',
            status: 'active',
            loaded_at: '2026-11-24T00:00:00Z',
            active_ms: 7_200_000,
            requests: 50,
            success_requests: 49,
            error_requests: 1,
            total_tokens: 900_000,
            total_cost: 28.9,
          },
        }}
        now={Date.parse('2030-01-01T02:00:00Z')}
        onOpenDetail={() => undefined}
      />
    )
    expect(detailWithLifecycle).toContain('data-credential-lifecycle-strip')
    expect(detailWithLifecycle).toContain('凭证累计')
    expect(detailWithLifecycle).toContain('50 请求 (98.0%)')
    expect(detailWithLifecycle).toMatch(/累计消耗.*\$28\.90/)

    // 6. Probed Gemini participates in remain sort alongside normal slots
    const claudeLow: Vm = {
      id: 'vm-low',
      has_token: true,
      utilization_5h: 0.9,
    }
    const sorted = sortVms([claudeLow, gemini], 'remain', 'desc')
    expect(sorted.map((v) => v.id)).toEqual(['gem-pro-1', 'vm-low'])
  })

  it('renders Gemini API Key without fake quota bars while preserving cost ledger', () => {
    const apiKeySlot = geminiSlot({
      id: 'gem-key-1',
      name: 'Gemini Key',
      proxy_id: 'px-gem',
      auth_state: 'authorized',
      auth_method: 'api_key',
      runtime_ready: true,
      billing_ready: true,
      kernel_version: '0.4.9',
      created_at: null,
      updated_at: null,
      models_discovered: true,
      models: ['gemini-2.5-pro'],
      usage: {
        today_cost: 0.5,
        today_requests: 3,
        today_tokens: 12000,
        today_input_tokens: 8000,
        today_output_tokens: 4000,
        today_cache_read_tokens: 0,
        today_cache_creation_tokens: 0,
        cache_hit_rate: null,
        window_5h_cost: 0.5,
        window_5h_requests: 3,
        window_5h_tokens: 12000,
        window_7d_cost: 2.1,
        window_7d_requests: 15,
        window_7d_success: 15,
        window_7d_errors: 0,
        window_7d_tokens: 55000,
        total_cost: 2.1,
        total_tokens: 55000,
        health_24h: null,
      },
      account: null,
    })

    expect(bladeState(apiKeySlot)).toBe('live')
    expect(vmWindows(apiKeySlot)).toEqual([])
    const rack = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmRack vms={[apiKeySlot]} filter='all' size='l' />
      </QueryClientProvider>
    )
    expect(rack).toContain('API Key 按量计费')
    expect(rack).toContain('$2.10')
  })

  it('renders Gemini scheduling switch, priority badge, restriction, paused, and owner states', () => {
    const base: NonNullable<Vm['gemini']> = {
      id: 'gem-ctl-1',
      name: 'Gemini Ctrl',
      proxy_id: 'px-gem',
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      billing_ready: true,
      kernel_version: '0.4.9',
      created_at: null,
      updated_at: null,
      models_discovered: true,
      models: ['gemini-2.5-pro'],
      account: {
        state: 'ok',
        checked_at: '2030-01-01T00:00:00Z',
        email: 'ctrl@example.com',
        project_id: null,
        region: null,
        plan: 'Google AI Pro',
        expires_at: null,
        quotas: [],
        credits: [],
      },
    }

    const manualHigh = geminiSlot({
      ...base,
      schedule_level: 8,
      schedule_level_mode: 'manual',
      owner_user_id: 'u-tenant-1',
    })
    expect(canReclaimVm(manualHigh)).toBe(true)
    const tableManual = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmTable vms={[manualHigh]} />
      </QueryClientProvider>
    )
    expect(tableManual).toContain('role="switch"')
    expect(tableManual).toContain('P8')
    expect(tableManual).toContain('>手</small>')

    const paused = geminiSlot({
      ...base,
      id: 'gem-off',
      schedulable: false,
    })
    expect(zoneCounts([paused]).unavailable).toBe(1)
    const tableOff = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmTable vms={[paused]} />
      </QueryClientProvider>
    )
    expect(tableOff).toContain('手动关闭')

    const cooled = geminiSlot({
      ...base,
      id: 'gem-cool',
      restriction: {
        reason: 'account_cooldown',
        text: '账号冷却中',
        until: Date.now() + 120_000,
      },
    })
    expect(zoneCounts([cooled]).available).toBe(1)
    expect(cooled.restricted).toBe(true)
    expect(restrictionTitle(cooled)).toContain('账号冷却中')

    const tripped = geminiSlot({
      ...base,
      id: 'gem-trip',
      restriction: {
        reason: 'circuit_open',
        text: '熔断中',
        until: Date.now() + 60_000,
      },
      circuit: {
        state: 'open',
        failures: 3,
        threshold: 3,
        open_until: Date.now() + 60_000,
        open_ms: 60_000,
      },
    })
    expect(zoneCounts([tripped]).available).toBe(1)
    expect(tripped.restricted).toBe(true)
    expect(restrictionTitle(tripped)).toContain('熔断中')
  })
})

describe('VM table first-column resize and Gemini presentation', () => {
  const renderTable = (node: ReactNode) =>
    renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        {node}
      </QueryClientProvider>
    )

  it('defaults first column to auto full display without 16-char clipLabel and exposes resize separator', () => {
    const longName = 'production-cluster-west-us-slot-0042'
    const html = renderTable(
      <VmTable vms={[{ id: 'vm-long', name: longName, has_token: true }]} />
    )
    expect(html).toContain('data-first-col-mode="auto"')
    expect(html).toContain(
      'grid-template-columns:34px minmax(240px,max-content)'
    )
    expect(html).toContain(`>${longName}</span>`)
    expect(html).not.toContain('production-clust…')
    expect(html).toContain('role="separator"')
    expect(html).toContain('aria-orientation="vertical"')
    expect(html).toContain(
      'aria-label="拖拽调整首列宽度，双击或按 Home 键恢复完整显示"'
    )
    expect(html).toContain('tabindex="0"')
    expect(html).not.toContain('还原首列宽度')
  })

  it('persists custom first-column width, clamps bounds, supports keyboard steps and Home reset, and aligns selection offsets', () => {
    const store = new Map<string, string>()
    const fakeStorage = {
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => {
        store.set(k, v)
      },
      removeItem: (k: string) => {
        store.delete(k)
      },
    }

    expect(clampFirstColWidth(120)).toBe(FIRST_COL_MIN_WIDTH)
    expect(clampFirstColWidth(1400)).toBe(FIRST_COL_MAX_WIDTH)
    expect(clampFirstColWidth(355.6)).toBe(356)

    expect(readFirstColWidth(fakeStorage)).toBeNull()
    writeFirstColWidth(380, fakeStorage)
    expect(store.get(FIRST_COL_STORAGE_KEY)).toBe('380')
    expect(readFirstColWidth(fakeStorage)).toBe(380)

    expect(nextFirstColWidthForKey('ArrowRight', 380)).toEqual({
      handled: true,
      next: 396,
    })
    expect(nextFirstColWidthForKey('ArrowLeft', 380)).toEqual({
      handled: true,
      next: 364,
    })
    expect(nextFirstColWidthForKey('Home', 380)).toEqual({
      handled: true,
      next: null,
    })
    expect(nextFirstColWidthForKey('Enter', 380)).toEqual({
      handled: false,
      next: 380,
    })

    writeFirstColWidth(null, fakeStorage)
    expect(store.has(FIRST_COL_STORAGE_KEY)).toBe(false)
    expect(readFirstColWidth(fakeStorage)).toBeNull()

    expect(buildVmTableGridTemplate(false, 360)).toMatch(/^34px 360px /)
    expect(buildVmTableGridTemplate(true, 360)).toMatch(/^34px 34px 360px /)
    expect(buildVmTableMinWidth(false, 360)).toBe(1560)
    expect(buildVmTableMinWidth(true, 360)).toBe(1594)
    // 常显时多出「账号」「出口」两列，第 3 参 colWidths 与第 4 参 accountCol 互不冲突。
    expect(buildVmTableGridTemplate(false, 360, {}, true)).toMatch(
      /^34px 360px minmax\(96px,auto\) minmax\(96px,auto\) /
    )
    expect(buildVmTableMinWidth(false, 360, {}, true)).toBe(1752)

    // Verify VmTable reads persisted localStorage width and renders reset button + aligned sticky offsets
    const prevStorage = globalThis.localStorage
    Object.defineProperty(globalThis, 'localStorage', {
      configurable: true,
      value: fakeStorage,
    })
    try {
      writeFirstColWidth(360, fakeStorage)
      const customHtml = renderTable(
        <VmTable
          vms={[{ id: 'vm-01', name: 'Long-Slot-Name-Alpha-01' }]}
          selection={{
            selectedIds: new Set(),
            onToggle: () => undefined,
            onToggleMany: () => undefined,
          }}
        />
      )
      expect(customHtml).toContain('data-first-col-mode="custom"')
      expect(customHtml).toContain('grid-template-columns:34px 34px 360px')
      expect(customHtml).toContain('min-width:max(100%, 1594px)')
      expect(customHtml).toContain('left-[68px]')
      expect(customHtml).toContain('还原首列宽度')
    } finally {
      Object.defineProperty(globalThis, 'localStorage', {
        configurable: true,
        value: prevStorage,
      })
    }
  })

  it('declutters Gemini first column, shows full email/geo/proxy/telemetry honestly, and replaces Fable 不适用', () => {
    const baseEnv: NonNullable<Vm['gemini']> = {
      id: 'gem-rich-1',
      name: 'West-US-Ultra-Main',
      proxy_id: 'px-us-ca',
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      billing_ready: true,
      kernel_version: '0.5.0',
      created_at: null,
      updated_at: null,
      models_discovered: true,
      models: [
        'gemini-2.5-pro',
        'gemini-2.5-flash',
        'claude-sonnet-4-6',
        'gpt-5',
      ],
      telemetry_enabled: null,
      effective_telemetry_enabled: true,
      computer_profile: {
        platform: 'windows',
        fingerprint_rev: 3,
        egress: {
          bound_ip: '198.51.100.10',
          request_ip_address: '198.51.100.22',
          geo: {
            country: 'United States',
            iso3166: 'US',
            region: 'California',
            region_code: 'CA',
            city: 'Los Angeles',
            timezone: 'America/Los_Angeles',
            source: 'measured',
          },
        },
        device: {
          hostname: 'DESKTOP-WIN7788',
          mac_address: '00:1A:2B:3C:4D:5E',
          installation_id: 'inst-1234567890abcdef1234',
          device_fingerprint: 'fp-abcdef1234567890fedcba',
          source_profile: 'dell-xps-win11',
        },
        account: {
          principal_email: 'alice.ultra.ops@gmail.com',
          oauth_client_id:
            '1071006060591-abcdef123456.apps.googleusercontent.com',
          tos_accepted: true,
        },
      },
      account: {
        state: 'ok',
        checked_at: '2026-11-24T01:00:00Z',
        email: 'alice.ultra.ops@gmail.com',
        project_id: 'proj-ultra',
        region: 'us',
        plan: 'Google AI Ultra',
        plan_id: 'g1-ultra-tier',
        expires_at: '2030-01-01T00:00:00Z',
        quotas: [],
        quota_groups: [
          {
            name: 'Gemini',
            windows: [
              {
                id: 'g-5h',
                period: '5h',
                remaining_fraction: 0.8,
                reset_at: '2030-01-01T05:00:00Z',
              },
              {
                id: 'g-7d',
                period: 'weekly',
                remaining_fraction: 0.7,
                reset_at: '2030-01-07T00:00:00Z',
              },
            ],
          },
        ],
        credits: [],
      },
    }

    expect(formatGeminiGeoChip(baseEnv.computer_profile?.egress?.geo)).toBe(
      'US·CA'
    )

    const richSlot = geminiSlot(baseEnv, undefined, [
      {
        id: 'px-us-ca',
        host: '198.51.100.22',
        port: 1080,
        status: 'ok',
        latency_ms: 42,
      },
    ])

    // Pure Gemini list
    const pureHtml = renderTable(<VmTable vms={[richSlot]} />)
    expect(pureHtml).toContain('>West-US-Ultra-Main</span>')
    expect(pureHtml).toContain('>alice.ultra.ops@gmail.com</span>')
    expect(pureHtml).toContain('>Ultra 20x</span>')
    expect(pureHtml).toContain('>US·CA</span>')
    expect(pureHtml).toContain('>模型<')
    expect(pureHtml).not.toContain('模型 · 遥测')
    expect(pureHtml).not.toContain('遥测开')
    expect(pureHtml).not.toContain('遥测关')
    expect(pureHtml).toContain('>4 模型</span>')
    expect(pureHtml).toContain(
      'gemini-2.5-pro、gemini-2.5-flash、claude-sonnet-4-6、gpt-5'
    )
    expect(pureHtml).not.toContain('CRAGAnti')
    expect(pureHtml).not.toContain('宿主机')
    expect(pureHtml).not.toContain('无凭证')
    expect(pureHtml).not.toContain('不适用')

    // Deduplicates when name equals email; hides telemetry badges even when explicitly false
    const sameNameSlot = geminiSlot({
      ...baseEnv,
      id: 'gem-dedup',
      name: 'alice.ultra.ops@gmail.com',
      telemetry_enabled: false,
      effective_telemetry_enabled: false,
    })
    const dedupHtml = renderTable(<VmTable vms={[sameNameSlot]} />)
    expect(dedupHtml.match(/>alice\.ultra\.ops@gmail\.com</g)).toHaveLength(1)
    expect(dedupHtml).not.toContain('遥测关')
    expect(dedupHtml).not.toContain('遥测开')

    // Unknown telemetry must NOT be disguised as 遥测关; API Key shows API Key badge and 按量
    const unknownTelemetryApiKey = geminiSlot({
      ...baseEnv,
      id: 'gem-apikey-unknown',
      name: 'Gemini Key Unknown',
      auth_method: 'api_key',
      telemetry_enabled: null,
      effective_telemetry_enabled: undefined,
      account: null,
      computer_profile: null,
    })
    const unknownHtml = renderTable(<VmTable vms={[unknownTelemetryApiKey]} />)
    expect(unknownHtml).toContain('>API Key</span>')
    expect(unknownHtml).toContain('>按量</span>')
    expect(unknownHtml).not.toContain('遥测关')
    expect(unknownHtml).not.toContain('遥测开')
    expect(unknownHtml).not.toContain('不适用')

    // Mixed list: Claude + Gemini uses "Fable / 模型" header, Claude keeps Fable, Gemini renders models
    const claudeSlot: Vm = {
      id: 'vm-claude-1',
      name: 'Claude Primary',
      has_token: true,
      utilization_5h: 0.2,
      utilization_7d: 0.3,
      utilization_7d_oi: 0.45,
      usage_has_fable: true,
    }
    const mixedHtml = renderTable(<VmTable vms={[claudeSlot, richSlot]} />)
    expect(mixedHtml).toContain('Fable / 模型')
    expect(mixedHtml).toContain('>45%</span>')
    expect(mixedHtml).toContain('>4 模型</span>')

    // Partially exhausted Gemini account surfaces available/total models & tooltip details
    const partialExhaustedSlot = geminiSlot({
      ...baseEnv,
      id: 'gem-partial-exhausted',
      models: ['gemini-2.5-pro-high', 'gemini-2.5-pro-low', 'gemini-2.5-flash'],
      account: {
        ...baseEnv.account!,
        quotas: [
          {
            model: 'gemini-2.5-pro-high',
            remaining_fraction: 0,
            reset_at: '2030-01-02T00:00:00Z',
          },
          {
            model: 'gemini-2.5-flash',
            remaining_fraction: 0.65,
            reset_at: '2030-01-02T00:00:00Z',
          },
        ],
        quota_groups: [],
      },
      quota_status: {
        state: 'partial',
        snapshot_state: 'fresh',
        model_count: 2,
        unknown_count: 0,
        checked_at: '2026-12-01T00:00:00Z',
        exhausted_models: ['gemini-2.5-pro'],
        reset_at: '2030-01-02T00:00:00Z',
      },
    })
    const exhaustedHtml = renderTable(<VmTable vms={[partialExhaustedSlot]} />)
    expect(exhaustedHtml).toContain('>可用 1/2 模型</span>')
    expect(exhaustedHtml).toContain('gemini-2.5-pro：已耗尽')
    expect(exhaustedHtml).toContain('gemini-2.5-flash：余 65%')
  })

  it('renders compact Gemini status in VmRowDetail without sprawling computer profile, telemetry, or reset UI', () => {
    const richSlot = geminiSlot({
      id: 'gem-detail-1',
      name: 'Detail Gemini',
      proxy_id: 'px-us-ny',
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      billing_ready: true,
      kernel_version: '0.5.0',
      created_at: null,
      updated_at: null,
      models_discovered: true,
      models: ['gemini-2.5-pro'],
      telemetry_enabled: true,
      effective_telemetry_enabled: true,
      computer_profile: {
        platform: 'windows',
        fingerprint_rev: 2,
        egress: {
          bound_ip: '203.0.113.5',
          request_ip_address: '203.0.113.9',
          geo: {
            country: 'United States',
            iso3166: 'US',
            region: 'New York',
            region_code: 'NY',
            city: 'New York',
            timezone: 'America/New_York',
            source: 'fallback',
          },
        },
        device: {
          hostname: 'WIN-LAB-09',
          mac_address: 'AA:BB:CC:DD:EE:FF',
          installation_id: 'install-00112233445566778899',
          device_fingerprint: 'devfp-99887766554433221100',
          source_profile: 'thinkpad-x1-win11',
        },
        account: {
          principal_email: 'ops.ny@gmail.com',
          oauth_client_id:
            'client-id-secret-middle-9876543210.apps.googleusercontent.com',
          tos_accepted: true,
        },
      },
      account: {
        state: 'ok',
        checked_at: '2026-11-24T01:00:00Z',
        email: 'ops.ny@gmail.com',
        project_id: null,
        region: null,
        plan: 'Google AI Pro',
        expires_at: null,
        quotas: [],
        credits: [],
      },
    })

    const detailHtml = renderTable(
      <VmRowDetail
        id='row-gem-detail-1'
        vm={richSlot}
        now={Date.parse('2026-11-24T02:00:00Z')}
        onOpenDetail={() => undefined}
      />
    )
    expect(detailHtml).toContain('ops.ny@gmail.com')
    expect(detailHtml).toContain('Google AI Pro')
    expect(detailHtml).toContain('已发现 1 个模型')
    expect(detailHtml).toContain('请求健康')
    expect(detailHtml).toContain('用量窗口')
    expect(detailHtml).toContain('成本')
    for (const removed of [
      '原生电脑画像与遥测',
      'Clearcut 遥测',
      '重置硬件指纹',
      'WIN-LAB-09',
      'AA:BB:CC:DD:EE:FF',
      'devfp-99',
      '遥测开',
      '遥测关',
    ]) {
      expect(detailHtml).not.toContain(removed)
    }

    // Legacy account without computer_profile and unknown telemetry
    const legacySlot = geminiSlot({
      id: 'gem-legacy-1',
      name: 'Legacy Gemini',
      proxy_id: 'px-old',
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      billing_ready: false,
      kernel_version: '0.3.0',
      created_at: null,
      updated_at: null,
      models_discovered: false,
      models: [],
      telemetry_enabled: null,
      effective_telemetry_enabled: undefined,
      computer_profile: null,
      account: null,
    })
    const legacyHtml = renderTable(
      <VmRowDetail
        id='row-gem-legacy-1'
        vm={legacySlot}
        now={Date.parse('2026-11-24T02:00:00Z')}
        onOpenDetail={() => undefined}
      />
    )
    expect(legacyHtml).toContain('尚未拉取模型')
    for (const removed of [
      '原生电脑画像',
      '重置硬件指纹',
      '遥测未上报',
      '遥测开',
      '遥测关',
    ]) {
      expect(legacyHtml).not.toContain(removed)
    }
  })

  it('handles 3-way daily_session_limit override (inherit null vs 0 unlimited vs positive cap)', () => {
    expect(fmtQuota('daily_session_limit', 0)).toBe('不限')
    expect(fmtQuota('daily_session_limit', undefined)).toBe('不限')
    expect(fmtQuota('daily_session_limit', 50)).toBe('50 个/天')

    const baseVm: Vm = {
      id: 'vm-01',
      platform: 'anthropic',
      quota_inherited: {
        limit_5h: 0.85,
        limit_7d: 0.8,
        block_on_5h: true,
        block_on_7d: true,
        weekly_split: false,
        daily_session_limit: 50,
      },
      quota_policy: {
        limit_5h: 0.85,
        limit_7d: 0.8,
        block_on_5h: true,
        block_on_7d: true,
        weekly_split: false,
        daily_session_limit: 50,
      },
      daily_sessions: {
        enabled: true,
        active: true,
        used: 12,
        pending: 0,
        limit: 50,
        remaining: 38,
        blocked: false,
        day_key: '2026-12-01',
        timezone: 'Asia/Shanghai',
        reset_at: '2026-12-01T16:00:00.000Z',
        reset_at_ms: Date.parse('2026-12-01T16:00:00.000Z'),
        tier_key: 'max_5x',
        source: 'tier',
      },
    }

    // Inherit (absent override)
    const inheritedDraft = draftOf(baseVm)
    expect(inheritedDraft.quota.daily_session_limit).toEqual({
      own: false,
      value: 50,
    })
    expect(patchOf(baseVm, inheritedDraft)).toEqual({})

    // Set explicit 0 (unlimited override)
    const zeroOverrideDraft = {
      ...inheritedDraft,
      quota: {
        ...inheritedDraft.quota,
        daily_session_limit: { own: true, value: 0 },
      },
    }
    expect(patchOf(baseVm, zeroOverrideDraft)).toEqual({
      quota_override: { daily_session_limit: 0 },
    })

    // Set explicit positive integer override
    const positiveOverrideDraft = {
      ...inheritedDraft,
      quota: {
        ...inheritedDraft.quota,
        daily_session_limit: { own: true, value: 120 },
      },
    }
    expect(patchOf(baseVm, positiveOverrideDraft)).toEqual({
      quota_override: { daily_session_limit: 120 },
    })

    // VM already has explicit 0 override: unchanged -> no patch; clear -> quota_override: null
    const zeroVm: Vm = {
      ...baseVm,
      quota_override: { daily_session_limit: 0 },
      quota_policy: { ...baseVm.quota_policy!, daily_session_limit: 0 },
    }
    const zeroVmDraft = draftOf(zeroVm)
    expect(zeroVmDraft.quota.daily_session_limit).toEqual({
      own: true,
      value: 0,
    })
    expect(patchOf(zeroVm, zeroVmDraft)).toEqual({})
    expect(
      patchOf(zeroVm, {
        ...zeroVmDraft,
        quota: {
          ...zeroVmDraft.quota,
          daily_session_limit: { own: false, value: 0 },
        },
      })
    ).toEqual({ quota_override: null })

    // Block & editor SSR rendering
    const blockHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmSchedulingBlock vm={baseVm} />
      </QueryClientProvider>
    )
    expect(blockHtml).toContain('每日新会话上限')
    expect(blockHtml).toContain('>12/50</span>')
    expect(blockHtml).not.toContain('每小时新会话')

    const hourlyVm: Vm = {
      ...baseVm,
      daily_sessions: {
        ...baseVm.daily_sessions!,
        hourly_active: true,
        hourly_used: 3,
        hourly_limit: 3,
        hourly_remaining: 0,
        hourly_blocked: true,
        hourly_release_at_ms: Date.now() + 600_000,
      },
    }
    const hourlyHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmSchedulingBlock vm={hourlyVm} />
      </QueryClientProvider>
    )
    expect(hourlyHtml).toContain('每小时新会话')
    expect(hourlyHtml).toContain('>3/3</span>')
    expect(hourlyHtml).toContain('>12/50</span>')

    // Per-VM override stays active even when global daily_session_gate.enabled is false
    const perVmActiveWhileGlobalOff: Vm = {
      ...baseVm,
      quota_override: { daily_session_limit: 20 },
      quota_inherited: { ...baseVm.quota_inherited!, daily_session_limit: 0 },
      quota_policy: { ...baseVm.quota_policy!, daily_session_limit: 20 },
      daily_sessions: {
        ...baseVm.daily_sessions!,
        enabled: false,
        active: true,
        used: 5,
        limit: 20,
        remaining: 15,
        source: 'override',
      },
    }
    const perVmActiveHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmSchedulingBlock vm={perVmActiveWhileGlobalOff} />
      </QueryClientProvider>
    )
    expect(perVmActiveHtml).toContain('>5/20</span>')
    expect(perVmActiveHtml).toContain('Asia/Shanghai')
    expect(perVmActiveHtml).not.toContain('全局闸门未启用')

    // Fully disabled (enabled: false, active: false) shows static policy + 全局闸门未启用 tooltip
    const disabledGateVm: Vm = {
      ...baseVm,
      quota_inherited: { ...baseVm.quota_inherited!, daily_session_limit: 0 },
      quota_policy: { ...baseVm.quota_policy!, daily_session_limit: 0 },
      daily_sessions: {
        ...baseVm.daily_sessions!,
        enabled: false,
        active: false,
        used: 0,
        limit: 0,
        remaining: null,
        source: 'disabled',
      },
    }
    const disabledGateHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmSchedulingBlock vm={disabledGateVm} />
      </QueryClientProvider>
    )
    expect(disabledGateHtml).toContain('全局闸门未启用')

    const editorHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmSchedulingEditor vm={baseVm} />
      </QueryClientProvider>
    )
    expect(editorHtml).toContain('每日新会话上限')
    expect(editorHtml).toContain('跟随 · 50 个/天')
  })
})

describe('VM table tail data-column resize', () => {
  const renderTable = (node: ReactNode) =>
    renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        {node}
      </QueryClientProvider>
    )

  it('keeps the storage-key contract: widths live under kin.vm.col-widths, keyed by sort keys, and never touch the first-col key', () => {
    const store = new Map<string, string>()
    const fakeStorage = {
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => {
        store.set(k, v)
      },
      removeItem: (k: string) => {
        store.delete(k)
      },
    }

    // 键名契约：写入必须落在 DATA_COL_WIDTHS_STORAGE_KEY，且不碰首列键。
    writeDataColWidths({ today: 96, seats: 120 }, fakeStorage)
    expect(store.get(DATA_COL_WIDTHS_STORAGE_KEY)).toBe(
      JSON.stringify({ today: 96, seats: 120 }, ['today', 'seats'])
    )
    expect(store.has(FIRST_COL_STORAGE_KEY)).toBe(false)

    // 读回：过滤未知键与非正数，越界值收进钳制区间。
    store.set(
      DATA_COL_WIDTHS_STORAGE_KEY,
      JSON.stringify({
        today: 96,
        bogus: 300,
        seats: -1,
        total: 5000,
        spend: 5000,
      })
    )
    expect(readDataColWidths(fakeStorage)).toEqual({
      today: 96,
      spend: DATA_COL_MAX_WIDTH,
    })
    expect(clampDataColWidth(3)).toBe(DATA_COL_MIN_WIDTH)
    expect(clampDataColWidth(5000)).toBe(DATA_COL_MAX_WIDTH)
    expect(clampDataColWidth(96.4)).toBe(96)

    // 清空后 removeItem。
    writeDataColWidths({}, fakeStorage)
    expect(store.has(DATA_COL_WIDTHS_STORAGE_KEY)).toBe(false)
    expect(readDataColWidths(fakeStorage)).toEqual({})
  })

  it('applies per-column overrides to the tail tracks and keeps selection alignment independent of the first column', () => {
    const mid =
      'minmax(170px,auto) minmax(190px,auto) minmax(104px,auto) minmax(104px,auto) minmax(104px,auto)'
    // 默认模板：尾部按 DATA_COL_DEFAULTS 展开；中段三根配额列（5H/7D/Fable）
    // 轨道必须保留，否则 16 个表头单元格会溢出到隐式轨道错位。
    expect(buildVmTableGridTemplate(false, null)).toBe(
      `34px minmax(240px,max-content) ${mid} ${DATA_COL_DEFAULTS.join(' ')}`
    )
    // 覆盖 today/seats 两列，其余保持默认按内容定宽。
    expect(
      buildVmTableGridTemplate(false, null, { today: 96, seats: 120 })
    ).toBe(
      `34px minmax(240px,max-content) ${mid} 96px 120px minmax(40px,auto) minmax(40px,auto) minmax(80px,auto) minmax(60px,auto) minmax(62px,auto) 56px`
    )
    // 勾选形态头部多一根 34px，数据列键位不受影响（对齐契约）。
    expect(buildVmTableGridTemplate(true, 360, { today: 96 })).toBe(
      `34px 34px 360px ${mid} 96px minmax(80px,auto) minmax(40px,auto) minmax(40px,auto) minmax(80px,auto) minmax(60px,auto) minmax(62px,auto) 56px`
    )
    // 常显账号/出口列与尾部自定义列宽同时启用时，轨道与最小宽度均准确对齐。
    expect(buildVmTableGridTemplate(true, 360, { today: 96 }, true)).toBe(
      `34px 34px 360px minmax(96px,auto) minmax(96px,auto) ${mid} 96px minmax(80px,auto) minmax(40px,auto) minmax(40px,auto) minmax(80px,auto) minmax(60px,auto) minmax(62px,auto) 56px`
    )
    // 最小宽度随覆盖同步增长。
    expect(buildVmTableMinWidth(false, null, { today: 96, seats: 120 })).toBe(
      buildVmTableMinWidth(false, null) + (96 - 76) + (120 - 80)
    )
    expect(
      buildVmTableMinWidth(false, null, { today: 96, seats: 120 }, true)
    ).toBe(buildVmTableMinWidth(false, null, {}, true) + (96 - 76) + (120 - 80))
    // 键序与默认轨道一一对应（位置唯一映射表的契约）。
    expect(DATA_COL_KEYS).toHaveLength(DATA_COL_DEFAULTS.length)
  })

  it('renders a separator grip per tail data column and honors persisted widths', () => {
    const store = new Map<string, string>([
      [DATA_COL_WIDTHS_STORAGE_KEY, JSON.stringify({ today: 96 })],
    ])
    vi.stubGlobal('localStorage', {
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => {
        store.set(k, v)
      },
      removeItem: (k: string) => {
        store.delete(k)
      },
    })
    try {
      const html = renderTable(
        <VmTable vms={[{ id: 'vm-1', name: '01', has_token: true }]} />
      )
      // 所有可见的可移动列各有一个把手，不含操作列与首列。
      const grips = html.match(/data-col-resizer="(?!first")[^"]+"/g) ?? []
      expect(grips).toHaveLength(DEFAULT_COL_ORDER.length - 2)
      expect(html).toContain('data-col-resizer="today"')
      expect(html).toContain(
        'aria-label="拖拽调整该列宽度，双击或按 Home 键恢复默认"'
      )
      // 持久化宽度渲染为固定轨道。
      expect(html).toContain(
        'grid-template-columns:34px minmax(240px,max-content)'
      )
      expect(html).toMatch(/96px minmax\(80px,auto\) minmax\(40px,auto\)/)
      // 键盘步进与 Home 重置。
      expect(nextDataColWidthForKey('ArrowRight', 96, 76)).toEqual({
        handled: true,
        next: 104,
      })
      expect(nextDataColWidthForKey('ArrowLeft', null, 76)).toEqual({
        handled: true,
        next: 68,
      })
      expect(nextDataColWidthForKey('Home', 96, 76)).toEqual({
        handled: true,
        next: null,
      })
      expect(nextDataColWidthForKey('Enter', 96, 76)).toEqual({
        handled: false,
        next: 96,
      })
    } finally {
      vi.unstubAllGlobals()
    }
  })
})

describe('VM list secondary info columns', () => {
  const vm: Partial<Vm> = {
    has_token: true,
    subscription_type: 'pro',
    runtime_type: 'kvm',
    name: 'slot-alpha',
    proxy: {
      id: 'px-us-01',
      label: 'US-East-01',
      host: '198.51.100.11',
      port: 1080,
      status: 'ok',
      enabled: true,
      latency_ms: 42,
    },
  }

  const secondary: Partial<Vm> = {
    ...vm,
    resolved_dataplane: 'crag',
    supplier_id: 'supplier-layout',
    supplier_name: '供应商布局测试',
    subscription_expires_at: '2099-12-31',
    subscription_expires_source: 'manual',
    warmup: {
      phase: 'warming',
      started_at: '2026-12-01',
      accumulated_minutes: 12,
      target_rpm: 3,
      last_fatal_at: null,
    },
    pools: [
      {
        id: 'pool-layout',
        name: '布局节点池',
        provider_scope: 'anthropic',
        system_prompt_mode: 'official',
        pool_role: 'standard',
        enabled: true,
      },
    ],
  }

  it('keeps Claude plan before email and moves all secondary badges into columns or the zero-width overlay', () => {
    for (const pinned of [false, true]) {
      const html = withStorage(pinned ? PINNED : {}, () => render(secondary))
      const cells = firstRowCells(html)
      const primary = cells[1].split('<span data-unpinned-exit-overlay')[0]
      expect(primary.indexOf('>Pro</span>')).toBeGreaterThan(-1)
      expect(primary.indexOf('>Pro</span>')).toBeLessThan(
        primary.indexOf('>account@example.com</span>')
      )
      expect(primary).toContain('>slot-alpha</span>')
      const secondaryMarkup = pinned
        ? cells[2]
        : cells[1].split('data-unpinned-exit-overlay="true"')[1]
      for (const text of [
        '当前内核',
        '>crag</span>',
        '>预热中</span>',
        '布局节点池',
        '供应商布局测试',
        'data-subscription-expiry',
      ]) {
        expect(primary).not.toContain(text)
        expect(secondaryMarkup).toContain(text)
      }
      expect(secondaryMarkup).toContain(
        'aria-label="供应商 供应商布局测试，点击编辑"'
      )
      expect(secondaryMarkup).toMatch(/<button[^>]*data-subscription-expiry/)
      expect(primary).not.toContain('data-proxy-chip')
      expect(primary.replace(/<[^>]*>/g, '')).not.toContain('US-East-01')
      expect(pinned ? cells[3] : secondaryMarkup).toContain('US-East-01')
      if (pinned) {
        expect(cells[2]).toContain('>kvm</span>')
        expect(cells[2]).toContain('>oauth</span>')
        expect(html).not.toContain('data-unpinned-exit-overlay')
      } else {
        expect(secondaryMarkup).not.toContain('absolute')
        expect(secondaryMarkup).toContain('shrink-0')
        expect(secondaryMarkup).toContain('overflow-x-auto')
        for (const state of [
          'group-hover',
          'group-focus-within',
          'group-aria-expanded',
        ]) {
          expect(secondaryMarkup).toContain(`${state}:opacity-100`)
        }
      }
    }
  })

  it('keeps Gemini plan before email and moves credits, API Key, geo and telemetry to secondary info', () => {
    const gemini = geminiSlot({
      id: 'gem-layout',
      name: 'Gemini 布局',
      proxy_id: 'px-layout',
      auth_state: 'authorized',
      auth_method: 'api_key',
      runtime_ready: true,
      billing_ready: true,
      kernel_version: '0.6.7',
      created_at: null,
      updated_at: null,
      models: [],
      mock: true,
      effective_telemetry_enabled: true,
      computer_profile: {
        egress: {
          geo: { iso3166: 'US', region_code: 'CA', source: 'measured' },
        },
      },
      account: {
        state: 'ok',
        checked_at: null,
        email: 'gem-layout@example.com',
        project_id: null,
        region: null,
        plan: 'Google AI Pro',
        expires_at: null,
        quotas: [],
        credits: [{ type: 'BONUS', amount: '1200' }],
      },
    })
    for (const pinned of [false, true]) {
      const html = withStorage(pinned ? PINNED : {}, () =>
        render({ ...gemini, ...secondary, email: 'gem-layout@example.com' })
      )
      const cells = firstRowCells(html)
      const primary = cells[1].split('<span data-unpinned-exit-overlay')[0]
      expect(primary.indexOf('>Pro</span>')).toBeGreaterThan(-1)
      expect(primary.indexOf('>Pro</span>')).toBeLessThan(
        primary.indexOf('>gem-layout@example.com</span>')
      )
      expect(primary).toContain('title="Google AI Pro"')
      const account = pinned
        ? cells[2]
        : cells[1].split('data-unpinned-exit-overlay="true"')[1]
      const exit = pinned ? cells[3] : account
      for (const text of [
        'data-gemini-credits="1,200"',
        '>API Key</span>',
        '>预热中</span>',
        '布局节点池',
        '实验性 / Mock',
        '供应商布局测试',
        'data-subscription-expiry',
      ]) {
        expect(primary).not.toContain(text)
        expect(account).toContain(text)
      }
      expect(primary).not.toContain('>US·CA</span>')
      expect(exit).toContain('>US·CA</span>')
      if (pinned) expect(account).not.toContain('>US·CA</span>')
      expect(html).not.toContain('遥测开')
      expect(html).not.toContain('遥测关')
      expect(account).not.toContain('当前内核')
      if (pinned) {
        expect(account).not.toContain('gem-layout@example.com')
        expect(html).not.toContain('data-unpinned-exit-overlay')
      }
    }
  })

  it('unpinned: hides inline email placeholders while keeping a zero-width hover exit chip and exit tooltip', () => {
    const off = render(vm)
    expect(off).not.toMatch(/role="columnheader"[^>]*>账号</)
    expect(off).not.toMatch(/role="columnheader"[^>]*>出口</)
    expect(off).not.toContain('title="account@example.com"')
    expect(off).toContain(
      'vm-01 · account@example.com · slot-alpha\naccount@example.com · kvm'
    )
    expect(off).toContain('出口 · US-East-01 · 198.51.100.11:1080 · 42ms')
    // 不常显时徽章在行尾流式预留空间，避免压盖长邮箱，悬停/聚焦/展开时显现。
    const overlayMatch = off.match(
      /<span data-unpinned-exit-overlay="true"[^>]*>[\s\S]*?<\/span><\/div>/
    )
    expect(overlayMatch).not.toBeNull()
    expect(overlayMatch![0]).not.toContain('absolute')
    expect(overlayMatch![0]).toContain('shrink-0')
    expect(overlayMatch![0]).toContain('group-hover:opacity-100')
    expect(overlayMatch![0]).toContain('US-East-01')
    expect(overlayMatch![0]).toContain('42ms')
  })

  it('pinned: renders dedicated account and exit columns with actual ProxyChip content and no duplicate overlay', () => {
    const on = withStorage(PINNED, () => render(vm))
    expect(on).toMatch(/role="columnheader"[^>]*>账号<div role="separator"/)
    expect(on).toMatch(/role="columnheader"[^>]*>出口<div role="separator"/)
    expect(on).toContain('title="account@example.com"')
    expect(on).toContain('minmax(96px,auto) minmax(96px,auto)')
    // 常显时不再在槽位格里重复渲染悬浮出口层。
    expect(on).not.toContain('data-unpinned-exit-overlay')
    // 出口单元格内真实渲染 ProxyChip 内容，而不只是表头。
    const exitCellMatch = on.match(
      /<div role="cell" data-col-id="exit" data-exit-cell="true"[^>]*>([\s\S]*?)<\/div><div role="cell"/
    )
    expect(exitCellMatch).not.toBeNull()
    expect(exitCellMatch![1]).toContain('US-East-01')
    expect(exitCellMatch![1]).toContain('42ms')
    expect(exitCellMatch![1]).toContain(
      'US-East-01 · 198.51.100.11:1080 · 42ms'
    )
  })

  it('a quota window the slot does not have shows a faint dash instead of 不适用', () => {
    // 没凭证的槽没有 Fable 窗口。
    const html = render({ ...vm, has_token: false })
    expect(html).not.toContain('不适用')
    expect(html).toContain('title="这个档位没有这项额度"')
  })

  it('renders subscription expiry badge only when known and never shows 订阅 未知', () => {
    const absent = render({ id: 'vm-no-sub', has_token: true })
    expect(absent).not.toContain('订阅 未知')
    expect(absent).not.toContain('data-subscription-expiry')

    const present = render({
      id: 'vm-with-sub',
      has_token: true,
      subscription_expires_at: '2099-12-31',
      subscription_expires_source: 'manual',
    })
    expect(present).toContain('data-subscription-expiry')
    expect(present).toContain('99-12-31 ·')
  })

  it('handles upgraded slots where vm.name === vm.slot_code or legacy numeric names across table, rack, summary, SlotIdentity, detail card, and name field', () => {
    const renderView = (node: ReactNode) =>
      renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          {node}
        </QueryClientProvider>
      )
    const visibleText = (html: string) => html.replace(/<[^>]*>/g, ' ')

    // 1. Upgraded bound slot: vm.id = "vm-31", vm.name = "vm-c-01", vm.slot_code = "vm-c-01"
    const boundUpgraded: Vm = {
      id: 'vm-31',
      name: 'vm-c-01',
      slot_code: 'vm-c-01',
      slot_seq: 1,
      platform: 'openai',
      family: 'codex',
      email: 'codex.user@example.com',
      has_token: true,
      lifetime_usage: { cost: 18.25, tokens: 200 },
    }
    const tableBoundShow = renderView(
      <VmTable vms={[boundUpgraded]} showSlotCode />
    )
    expect(tableBoundShow).toContain('data-slot-code="vm-c-01"')
    expect(tableBoundShow).toContain('>codex.user@example.com</span>')
    // 列表首列只出现 1 次 badge，无重复 vm-c-01 备注
    expect(tableBoundShow.match(/>vm-c-01</g)).toHaveLength(1)
    expect(tableBoundShow).toContain('最高 vm-c-01 $18.25')

    const tableBoundHide = renderView(
      <VmTable vms={[boundUpgraded]} showSlotCode={false} />
    )
    expect(tableBoundHide).toContain('>codex.user@example.com</span>')
    expect(tableBoundHide).not.toContain('data-slot-code="vm-c-01"')
    expect(visibleText(tableBoundHide)).not.toContain('vm-c-01')
    expect(tableBoundHide).toContain('最高 codex.user@example.com $18.25')
    expect(tableBoundHide).toContain('title="vm-c-01 · codex.user@example.com')

    for (const size of ['l', 's'] as const) {
      const rackShow = renderView(
        <VmRack vms={[boundUpgraded]} filter='all' size={size} showSlotCode />
      )
      expect(rackShow).toContain('data-slot-code="vm-c-01"')
      expect(rackShow).toContain('>codex.user@example.com</div>')
      expect(visibleText(rackShow).match(/vm-c-01/g)).toHaveLength(1)

      const rackHide = renderView(
        <VmRack
          vms={[boundUpgraded]}
          filter='all'
          size={size}
          showSlotCode={false}
        />
      )
      expect(rackHide).toContain('>codex.user@example.com</div>')
      expect(rackHide).not.toContain('data-slot-code="vm-c-01"')
      expect(visibleText(rackHide)).not.toContain('vm-c-01')
      expect(rackHide).toContain('title="vm-c-01 · codex.user@example.com')
    }

    const idBoundShow = renderView(
      <SlotIdentity vm={boundUpgraded} compact showSlotCode />
    )
    expect(idBoundShow).toContain('data-slot-code="vm-c-01"')
    expect(idBoundShow).toContain('>codex.user@example.com</span>')
    expect(visibleText(idBoundShow).match(/vm-c-01/g)).toHaveLength(1)

    const idBoundHide = renderView(
      <SlotIdentity vm={boundUpgraded} compact showSlotCode={false} />
    )
    expect(idBoundHide).toContain('>codex.user@example.com</span>')
    expect(visibleText(idBoundHide)).not.toContain('vm-c-01')
    expect(idBoundHide).toContain(
      'title="vm-c-01 · codex.user@example.com · vm-31"'
    )

    // 2. Unbound/empty slots (both upgraded vm.name === vm.slot_code and legacy numeric name "31")
    const emptyVariants: Vm[] = [
      {
        id: 'vm-31',
        name: 'vm-c-01',
        slot_code: 'vm-c-01',
        slot_seq: 1,
        platform: 'openai',
        family: 'codex',
      },
      {
        id: 'vm-31',
        name: '31',
        slot_code: 'vm-c-01',
        slot_seq: 1,
        platform: 'openai',
        family: 'codex',
      },
    ]
    for (const emptySlot of emptyVariants) {
      const tShow = renderView(<VmTable vms={[emptySlot]} showSlotCode />)
      expect(tShow).toContain('data-slot-code="vm-c-01"')
      expect(visibleText(tShow).match(/vm-c-01/g)).toHaveLength(1)
      expect(visibleText(tShow)).toContain('空槽')

      const tHide = renderView(
        <VmTable vms={[emptySlot]} showSlotCode={false} />
      )
      expect(tHide).not.toContain('data-slot-code="vm-c-01"')
      expect(visibleText(tHide)).not.toContain('vm-c-01')
      expect(visibleText(tHide)).not.toContain('vm-31')
      expect(visibleText(tHide)).toContain('空槽')
      expect(tHide).toContain('title="vm-c-01 · vm-31')

      for (const size of ['l', 's'] as const) {
        const rShow = renderView(
          <VmRack vms={[emptySlot]} filter='all' size={size} showSlotCode />
        )
        expect(rShow).toContain('data-slot-code="vm-c-01"')
        expect(visibleText(rShow).match(/vm-c-01/g)).toHaveLength(1)
        expect(visibleText(rShow)).toContain('空槽')

        const rHide = renderView(
          <VmRack
            vms={[emptySlot]}
            filter='all'
            size={size}
            showSlotCode={false}
          />
        )
        expect(rHide).not.toContain('data-slot-code="vm-c-01"')
        expect(visibleText(rHide)).not.toContain('vm-c-01')
        expect(visibleText(rHide)).toContain('空槽')
        expect(rHide).toContain('title="vm-c-01 · vm-31"')
      }

      const idShow = renderView(
        <SlotIdentity vm={emptySlot} compact showSlotCode />
      )
      expect(idShow).toContain('data-slot-code="vm-c-01"')
      expect(visibleText(idShow).match(/vm-c-01/g)).toHaveLength(1)
      expect(visibleText(idShow)).toContain('空槽')

      const idHide = renderView(
        <SlotIdentity vm={emptySlot} compact showSlotCode={false} />
      )
      expect(idHide).not.toContain('data-slot-code="vm-c-01"')
      expect(visibleText(idHide)).not.toContain('vm-c-01')
      expect(visibleText(idHide)).toContain('空槽')
      expect(idHide).toContain('title="vm-c-01 · vm-31"')
    }

    // 2b. Token bound without email shows 未绑定邮箱 without leaking slot_code when hidden
    const tokenNoEmail: Vm = {
      id: 'vm-02',
      name: 'vm-a-02',
      slot_code: 'vm-a-02',
      slot_seq: 2,
      platform: 'anthropic',
      has_token: true,
    }
    const tokenHide = renderView(
      <VmTable vms={[tokenNoEmail]} showSlotCode={false} />
    )
    expect(visibleText(tokenHide)).not.toContain('vm-a-02')
    expect(visibleText(tokenHide)).toContain('未绑定邮箱')
    expect(tokenHide).toContain('title="vm-a-02 · vm-02')

    // 3. Genuine user custom name ("主号-Pro") is preserved alongside email-first & showSlotCode toggle
    const customBound: Vm = {
      ...boundUpgraded,
      name: '主号-Pro',
    }
    const customBoundShow = renderView(
      <VmTable vms={[customBound]} showSlotCode />
    )
    expect(customBoundShow).toContain('data-slot-code="vm-c-01"')
    expect(customBoundShow).toContain('>codex.user@example.com</span>')
    expect(customBoundShow).toContain('>主号-Pro</span>')

    const customBoundHide = renderView(
      <VmTable vms={[customBound]} showSlotCode={false} />
    )
    expect(customBoundHide).not.toContain('data-slot-code="vm-c-01"')
    expect(visibleText(customBoundHide)).not.toContain('vm-c-01')
    expect(customBoundHide).toContain('>codex.user@example.com</span>')
    expect(customBoundHide).toContain('>主号-Pro</span>')

    const customUnbound: Vm = {
      id: 'vm-31',
      name: '主号-Pro',
      slot_code: 'vm-c-01',
      slot_seq: 1,
      platform: 'openai',
      family: 'codex',
    }
    const customUnboundHide = renderView(
      <VmTable vms={[customUnbound]} showSlotCode={false} />
    )
    expect(visibleText(customUnboundHide)).not.toContain('vm-c-01')
    expect(customUnboundHide).toContain('>主号-Pro</span>')

    // 4. VmDetailCard & VmNameField do not repeat vm-c-01 as custom name while keeping real custom names
    const detailCard = renderView(
      <VmDetailCard vm={boundUpgraded} onOpenChange={() => undefined} />
    )
    expect(detailCard).toContain('data-slot-code="vm-c-01"')
    expect(detailCard).toContain('>—</span>')
    expect(detailCard).toContain('>vm-31</span>')

    const nameFieldAuto = renderView(
      <VmNameField
        vm={boundUpgraded}
        canEdit
        saving={false}
        onSave={() => undefined}
      />
    )
    expect(nameFieldAuto).toContain('placeholder="默认 vm-c-01"')
    expect(nameFieldAuto).not.toContain('value="vm-c-01"')
    expect(nameFieldAuto).not.toContain('保存编号')

    const nameFieldCustom = renderView(
      <VmNameField
        vm={customBound}
        canEdit
        saving={false}
        onSave={() => undefined}
      />
    )
    expect(nameFieldCustom).toContain('value="主号-Pro"')
  })
})

describe('VM page Style-3 (heatmap matrix) theme and Google Antigravity UI', () => {
  it('persists VM page theme preference under kin.vm.page-theme and defaults invalid values to default', () => {
    const store = new Map<string, string>()
    const mem = {
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => {
        store.set(k, v)
      },
    }
    expect(readVmPageTheme(mem)).toBe('default')
    writeVmPageTheme('ops', mem)
    expect(store.get(VM_PAGE_THEME_STORAGE_KEY)).toBe('ops')
    expect(readVmPageTheme(mem)).toBe('ops')
    store.set(VM_PAGE_THEME_STORAGE_KEY, 'unknown-style')
    expect(readVmPageTheme(mem)).toBe('default')
  })

  it('renders VmThemeSwitch, Style-3 heatmap matrix cards/sortbar/legend, and compact ops heatmap table cleanly', () => {
    const switchHtml = renderToStaticMarkup(
      <VmThemeSwitch theme='ops' onChange={() => undefined} />
    )
    expect(switchHtml).toContain('data-vm-theme-switch')
    expect(switchHtml).toContain('data-vm-theme-option="default"')
    expect(switchHtml).toContain('data-vm-theme-option="ops"')
    expect(switchHtml).toMatch(
      /aria-pressed="true"[^>]*data-vm-theme-option="ops"/
    )
    expect(switchHtml).toContain('>标准</button>')
    expect(switchHtml).toContain('>热力矩阵</button>')

    const healthyVm: Vm = {
      id: 'vm-ops-1',
      email: 'ops@example.com',
      has_token: true,
      utilization_5h: 0.42,
      utilization_7d: 0.92,
      seats_used: 2,
      seats_max: 8,
      schedulable: true,
    }
    const restrictedVm: Vm = {
      id: 'vm-ops-2',
      email: 'limit@example.com',
      has_token: true,
      utilization_5h: 1,
      utilization_7d: 0.78,
      schedulable: true,
      schedule_state: 'restricted',
      restriction_text: '5H 额度满',
    }
    const disabledVm: Vm = {
      id: 'vm-ops-3',
      email: 'off@example.com',
      has_token: true,
      schedulable: false,
      schedule_state: 'off',
    }
    const unschedulableVm: Vm = {
      id: 'vm-ops-4',
      email: 'dead@example.com',
      has_token: false,
      schedule_state: 'unschedulable',
      unschedulable_text: '凭证吊销',
    }

    const stripHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmOpsSummaryStrip vms={[healthyVm]} />
      </QueryClientProvider>
    )
    expect(stripHtml).toContain('data-ops-summary="true"')
    expect(stripHtml).toContain('aria-label="全局汇总"')
    expect(stripHtml.replace(/<[^>]*>/g, '')).toContain('2/8')

    // Style-3 Heatmap Card Matrix view
    const matrixHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmHeatmapMatrix
          vms={[healthyVm, restrictedVm, disabledVm, unschedulableVm]}
        />
      </QueryClientProvider>
    )
    expect(matrixHtml).toContain('data-vm-heatmap-matrix')
    expect(matrixHtml).toContain('data-vm-heat-sortbar')
    expect(matrixHtml).toContain('vm-heat-legend-bar')
    expect(matrixHtml).toContain('额度用量 低 → 满')
    expect(matrixHtml).toContain('data-vm-heat-card="vm-ops-1"')
    expect(matrixHtml).toContain('data-vm-heat-card="vm-ops-2"')
    expect(matrixHtml).toContain('data-vm-heat-card="vm-ops-3"')
    expect(matrixHtml).toContain('data-vm-heat-card="vm-ops-4"')
    expect(matrixHtml).toContain('vm-heat-card-restricted')
    expect(matrixHtml).toContain('vm-heat-card-off')
    expect(matrixHtml).toContain('vm-heat-card-bad')
    expect(matrixHtml).toContain('data-heat-quota="5h"')
    expect(matrixHtml).toContain('vm-heat-q-bad')
    expect(matrixHtml).toContain('vm-heat-q-warn')
    expect(matrixHtml).toContain('vm-heat-q-un')
    expect(matrixHtml).toContain('全部展开')
    expect(matrixHtml).toContain('全部收起')

    // Style-3 compact table view uses heatmap quota tiles and 32px rows
    const opsTableHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmTable vms={[healthyVm]} theme='ops' hideSummary />
      </QueryClientProvider>
    )
    expect(opsTableHtml).toContain('data-vm-theme="ops"')
    expect(opsTableHtml).toContain('h-[32px]')
    expect(opsTableHtml).toContain('data-heat-quota="5h"')
    expect(opsTableHtml).toContain('vm-heat-q')
    expect(opsTableHtml).not.toContain('aria-label="全局汇总"')
    expect(opsTableHtml).toContain('全部展开')
    expect(opsTableHtml).toContain('全部收起')
    expect(opsTableHtml).toContain('操作提示：')
  })

  it('classifies Google models into Claude / Gemini / Banana / other and summarizes remaining quotas and credits honestly', () => {
    expect(classifyGeminiQuotaFamily('claude-sonnet-4-6-high')).toBe('claude')
    expect(classifyGeminiQuotaFamily('gemini-3.1-flash-image')).toBe('banana')
    expect(classifyGeminiQuotaFamily('gemini-2.5-pro')).toBe('gemini')
    expect(classifyGeminiQuotaFamily('gpt-5')).toBe('other')

    expect(remainingQuotaTone(80)).toBe('ok')
    expect(remainingQuotaTone(35)).toBe('warn')
    expect(remainingQuotaTone(10)).toBe('bad')
    expect(remainingQuotaTone(null)).toBe('unknown')

    expect(formatGeminiCredits([])).toBeNull()
    expect(
      formatGeminiCredits([
        { type: 'GOOGLE_ONE_AI', amount: '1200' },
        { type: 'BONUS', amount: '50' },
      ])
    ).toMatchObject({ display: '1,250', total: 1250, empty: false })
    expect(
      formatGeminiCredits([{ type: 'GOOGLE_ONE_AI', amount: '0' }])
    ).toMatchObject({
      display: '0',
      total: 0,
      empty: true,
    })

    const now = Date.parse('2030-01-01T01:00:00Z')
    const env: NonNullable<Vm['gemini']> = {
      id: 'gem-ag-1',
      name: 'AG Pro Main',
      proxy_id: 'px-ag',
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      billing_ready: true,
      kernel_version: '0.6.7',
      created_at: null,
      updated_at: null,
      models_discovered: true,
      models: [
        'claude-sonnet-4-6',
        'gemini-2.5-pro',
        'gemini-2.5-flash',
        'gemini-3.1-flash-image',
      ],
      account: {
        state: 'ok',
        checked_at: '2030-01-01T00:55:00Z',
        email: 'ag.ops@gmail.com',
        project_id: 'ag-proj-001',
        region: 'us',
        plan: 'Google AI Pro',
        expires_at: '2030-02-01T00:00:00Z',
        quotas: [
          {
            model: 'claude-sonnet-4-6',
            remaining_fraction: 0.85,
            reset_at: '2030-01-01T05:00:00Z',
          },
          {
            model: 'gemini-2.5-pro',
            remaining_fraction: 0.35,
            reset_at: '2030-01-01T04:00:00Z',
          },
          {
            model: 'gemini-2.5-flash',
            remaining_fraction: 0.9,
            reset_at: '2030-01-01T06:00:00Z',
          },
          {
            model: 'gemini-3.1-flash-image',
            remaining_fraction: 0.15,
            reset_at: '2030-01-01T03:00:00Z',
          },
        ],
        quota_groups: [],
        credits: [{ type: 'GOOGLE_ONE_AI', amount: '1000' }],
      },
    }

    const families = summarizeGeminiQuotaFamilies(env, now)
    expect(families.map((f) => [f.key, f.remainingPct])).toEqual([
      ['claude', 85],
      ['gemini', 35],
      ['banana', 15],
    ])
    expect(families[1].resetAt).toBe('2030-01-01T04:00:00Z')

    // Reset time must track the tightest bottleneck model, not a fuller model with an earlier reset.
    const misalignedResetEnv: NonNullable<Vm['gemini']> = {
      ...env,
      account: {
        ...env.account!,
        quotas: [
          {
            model: 'gemini-2.5-pro',
            remaining_fraction: 0.59,
            reset_at: '2030-01-06T06:00:00Z',
          },
          {
            model: 'gemini-2.5-flash',
            remaining_fraction: 1,
            reset_at: '2030-01-01T02:00:00Z',
          },
        ],
      },
    }
    const alignedFamilies = summarizeGeminiQuotaFamilies(
      misalignedResetEnv,
      now
    )
    const geminiFamily = alignedFamilies.find((f) => f.key === 'gemini')
    expect(geminiFamily?.remainingPct).toBeCloseTo(59)
    expect(geminiFamily?.resetAt).toBe('2030-01-06T06:00:00Z')

    // Snapshot marked unknown never fabricates remaining %
    const unknownEnv: NonNullable<Vm['gemini']> = {
      ...env,
      quota_status: {
        state: 'unknown',
        snapshot_state: 'unknown',
        model_count: 4,
        exhausted_models: [],
        unknown_count: 4,
        reset_at: null,
        checked_at: null,
      },
    }
    const unknownFamilies = summarizeGeminiQuotaFamilies(unknownEnv, now)
    expect(unknownFamilies.every((f) => f.remainingPct === null)).toBe(true)

    const agVm = geminiSlot(env)
    const renderNode = (node: ReactNode) =>
      renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          {node}
        </QueryClientProvider>
      )

    const rackL = renderNode(<VmRack vms={[agVm]} filter='all' size='l' />)
    expect(rackL).toContain('data-gemini-inline-quota')
    expect(rackL).toContain('data-ui-style="default"')
    expect(rackL).toContain('track-recessed')
    expect(rackL).toContain('data-gemini-family-row="claude"')
    expect(rackL).toContain('data-gemini-family-row="gemini"')
    expect(rackL).toContain('data-gemini-family-row="banana"')
    expect(rackL).toContain('data-gemini-project-id="ag-proj-001"')
    expect(rackL).toContain('data-gemini-credits="1,000"')
    expect(rackL).toContain('>85%</span>')
    expect(rackL).toContain('>35%</span>')
    expect(rackL).toContain('>15%</span>')

    // Adapts cleanly to Style-2 (ops) UI tokens as well
    const rackLOps = renderNode(
      <VmRack vms={[agVm]} filter='all' size='l' theme='ops' />
    )
    expect(rackLOps).toContain('data-ui-style="ops"')
    expect(rackLOps).toContain('--ops-drawer-bg')

    // Style-3 Heatmap Matrix renders Google model-family heatmap tiles + credits + project ID
    const agHeatMatrix = renderNode(<VmHeatmapMatrix vms={[agVm]} />)
    expect(agHeatMatrix).toContain('data-gemini-heat-quota')
    expect(agHeatMatrix).toContain('data-gemini-heat-family="claude"')
    expect(agHeatMatrix).toContain('data-gemini-heat-family="gemini"')
    expect(agHeatMatrix).toContain('data-gemini-heat-family="banana"')
    expect(agHeatMatrix).toContain('data-gemini-credits="1,000"')
    expect(agHeatMatrix).toContain('ag-proj-001')
    expect(agHeatMatrix).toContain('>85%</span>')
    expect(agHeatMatrix).toContain('>35%</span>')
    expect(agHeatMatrix).toContain('>15%</span>')
    expect(agHeatMatrix).toContain('vm-heat-q-bad')
    expect(agHeatMatrix).toContain('vm-heat-q-warn')

    // Unknown quota snapshot renders honest hatched unprobed tile in Style-3 matrix
    const unknownHeatMatrix = renderNode(
      <VmHeatmapMatrix vms={[geminiSlot(unknownEnv)]} />
    )
    expect(unknownHeatMatrix).toContain('vm-heat-q-un')
    expect(unknownHeatMatrix).toContain('配额未探测')

    const table = renderNode(<VmTable vms={[agVm]} />)
    expect(table).toContain('data-gemini-credits="1,000"')
    expect(table).toContain('data-gemini-family-strip')

    const tableOps = renderNode(<VmTable vms={[agVm]} theme='ops' />)
    expect(tableOps).toContain('data-ui-style="ops"')
    expect(tableOps).toContain('vm-heat-q')

    const detail = renderNode(
      <VmRowDetail
        id='row-gem-ag-1'
        vm={agVm}
        now={now}
        onOpenDetail={() => undefined}
      />
    )
    expect(detail).toContain('data-gemini-row-quota')
    expect(detail).toContain('data-ui-style="default"')
    expect(detail).toContain('模型系列余量（剩余比例）')
    expect(detail).toContain('data-gemini-project-id="ag-proj-001"')
    expect(detail).toContain('data-gemini-credits="1,000"')
    expect(detail).toContain('gemini-3.1-flash-image')

    const detailOps = renderNode(
      <VmRowDetail
        id='row-gem-ag-1-ops'
        vm={agVm}
        now={now}
        theme='ops'
        onOpenDetail={() => undefined}
      />
    )
    expect(detailOps).toContain('data-ui-style="ops"')

    // API key Gemini slot must never render fake Antigravity model-family quota panel
    const apiKeyVm = geminiSlot({
      ...env,
      id: 'gem-apikey-no-panel',
      auth_method: 'api_key',
      account: null,
    })
    const apiKeyRack = renderNode(
      <VmRack vms={[apiKeyVm]} filter='all' size='l' />
    )
    expect(apiKeyRack).not.toContain('data-gemini-inline-quota')
    const apiKeyHeat = renderNode(<VmHeatmapMatrix vms={[apiKeyVm]} />)
    expect(apiKeyHeat).toContain('API Key · 按量计费')
    expect(apiKeyHeat).not.toContain('data-gemini-heat-family')
  })

  it('places detailed account status in secondary hover info and row detail for all slot types', () => {
    const now = Date.parse('2030-01-01T00:00:00Z')
    const renderNode = (node: ReactNode) =>
      renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          {node}
        </QueryClientProvider>
      )

    const restrictedClaude: Vm = {
      id: 'vm-claude-sec',
      slot_code: 'c-01',
      email: 'claude@example.com',
      schedulable: true,
      schedule_state: 'restricted',
      restriction_reason: 'rate_limit',
      restriction_text: '上游限流冷却中',
    }
    const proxyFailedGemini = geminiSlot({
      id: 'gem-sec-01',
      slot_code: 'g-09',
      name: 'G-09',
      email: 'g09@example.com',
      proxy_id: 'px-1',
      proxy_ready: true,
      auth_state: 'authorized',
      auth_method: 'oauth',
      schedulable: true,
      runtime_ready: true,
      billing_ready: false,
      kernel_version: '0.1.0',
      created_at: '2029-12-30T00:00:00Z',
      updated_at: '2029-12-31T23:59:00Z',
      models_discovered: true,
      models: ['gemini-2.5-pro'],
      last_inference: {
        state: 'failed',
        model: 'gemini-2.5-pro',
        started_at: '2029-12-31T23:55:00Z',
        finished_at: '2029-12-31T23:56:00Z',
        error_code: 'gemini_proxy_error',
      },
      quota_status: {
        state: 'available',
        snapshot_state: 'fresh',
        model_count: 1,
        exhausted_models: [],
        unknown_count: 0,
        reset_at: null,
        checked_at: '2029-12-31T23:59:00Z',
      },
      account: {
        state: 'ok',
        email: 'g09@example.com',
        project_id: null,
        region: null,
        plan: 'Ultra',
        expires_at: null,
        checked_at: '2029-12-31T23:59:00Z',
        quotas: [],
        credits: [],
      },
    })

    const tableHtml = renderNode(
      <VmTable vms={[restrictedClaude, proxyFailedGemini]} />
    )
    // Primary status stays visible; detailed status text uses secondary SEC classes (opacity-0 until hover/pin).
    expect(tableHtml).toMatch(
      /data-secondary-status=""[^>]*class="[^"]*group-data-\[pin=true\]\/tbl:opacity-100[^"]*opacity-0[^"]*"[^>]*>(?:受限 · )?上游限流冷却中<\/span>/
    )
    expect(tableHtml).toMatch(
      /data-secondary-status=""[^>]*class="[^"]*group-data-\[pin=true\]\/tbl:opacity-100[^"]*opacity-0[^"]*"[^>]*>代理连接错误<\/span>/
    )

    // Row detail shows unified account status strip for both regular and Gemini slots.
    const claudeDetail = renderNode(
      <VmRowDetail
        id='row-claude-sec'
        vm={restrictedClaude}
        now={now}
        onOpenDetail={() => undefined}
      />
    )
    expect(claudeDetail).toContain('data-row-detail-account-status=""')
    expect(claudeDetail).toContain('claude@example.com')
    expect(claudeDetail).toContain('上游限流冷却中')

    const geminiDetail = renderNode(
      <VmRowDetail
        id='row-gem-sec'
        vm={proxyFailedGemini}
        now={now}
        onOpenDetail={() => undefined}
      />
    )
    expect(geminiDetail).toContain('data-row-detail-account-status=""')
    expect(geminiDetail).toContain('可用')
    expect(geminiDetail).toContain('最近推理：代理连接错误')
  })

  it('renders pending auto-stop countdown and completed badge in VM table and row detail', () => {
    const dueAt = new Date(Date.now() + 58 * 60_000).toISOString()
    const pendingHtml = render({
      schedule_state: 'unschedulable',
      unschedulable_reason: 'organization_disabled',
      unschedulable_text: '组织已停用',
      auto_stop: {
        state: 'pending',
        reason: 'organization_disabled',
        detected_at: new Date(Date.now() - 2 * 60_000).toISOString(),
        due_at: dueAt,
        remaining_sec: 58 * 60,
        stopped_at: null,
        cancelled_at: null,
        attempts: 0,
        last_error: null,
      },
    })
    expect(pendingHtml).toContain('data-auto-stop-state="pending"')
    expect(pendingHtml).toContain('58 分钟后自动关机')

    const completedHtml = render({
      auto_stop: {
        state: 'completed',
        reason: 'oauth_revoked',
        detected_at: '2026-12-01T10:00:00Z',
        due_at: '2026-12-01T11:00:00Z',
        remaining_sec: null,
        stopped_at: '2026-12-01T11:00:05Z',
        cancelled_at: null,
        attempts: 1,
        last_error: null,
      },
    })
    expect(completedHtml).toContain('data-auto-stop-state="completed"')
    expect(completedHtml).toContain('已自动关机')

    const cancelledHtml = render({
      auto_stop: {
        state: 'cancelled',
        reason: 'oauth_revoked',
        detected_at: '2026-12-01T10:00:00Z',
        due_at: '2026-12-01T11:00:00Z',
        remaining_sec: null,
        stopped_at: null,
        cancelled_at: '2026-12-01T10:20:00Z',
        attempts: 0,
        last_error: null,
      },
    })
    expect(cancelledHtml).not.toContain('data-auto-stop-state')
  })

  it('keeps mobile-safe grid, sticky, touch visibility, and detail field rules', () => {
    const vm: Vm = {
      id: 'vm-mob-1',
      email: 'mobile@example.com',
      has_token: true,
      schedule_state: 'on',
    }
    const matrixHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmHeatmapMatrix vms={[vm]} />
      </QueryClientProvider>
    )
    expect(matrixHtml).toContain('minmax(min(100%,340px),1fr)')
    expect(matrixHtml).not.toContain('minmax(340px,1fr)')
    expect(matrixHtml).toContain(
      'md:sticky md:top-[var(--app-header-height,4rem)] md:z-[6]'
    )
    expect(matrixHtml).not.toContain('sticky top-0 z-[6]')

    const tableHtml = render({ has_token: true, schedule_state: 'on' })
    expect(tableHtml).toContain('overscroll-y-auto')
    expect(tableHtml).toContain('sticky z-[2]')
    expect(tableHtml).toContain('left-0')
    expect(tableHtml).toContain('pointer-coarse:opacity-100')
    expect(tableHtml).toContain('grid-cols-2')

    const detailHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmRowDetail
          id='row-mob-1'
          vm={vm}
          now={Date.now()}
          onOpenDetail={() => undefined}
        />
      </QueryClientProvider>
    )
    expect(detailHtml).toContain('pl-3 sm:pl-12')

    const rackHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmRack vms={[vm]} filter='all' size='l' />
      </QueryClientProvider>
    )
    expect(rackHtml).toMatch(/<dl class="[^"]*flex-wrap[^"]*">/)

    const fieldHtml = renderToStaticMarkup(
      <Field label='邮箱'>mobile@example.com</Field>
    )
    expect(fieldHtml).toContain('grid-cols-1')
    expect(fieldHtml).toContain('sm:grid-cols-[6.5rem_1fr]')
    expect(fieldHtml).toContain('break-words')
  })

  it('keeps Button icon touch hitboxes centered without after:-inset-* offset collisions', async () => {
    const tableHtml = render({ has_token: true, schedule_state: 'on' })
    expect(tableHtml).not.toContain('pointer-coarse:after:-inset-')
    expect(tableHtml).toMatch(
      /class="[^"]*pointer-coarse:after:top-1\/2[^"]*pointer-coarse:after:left-1\/2[^"]*pointer-coarse:after:-translate-x-1\/2[^"]*pointer-coarse:after:-translate-y-1\/2[^"]*pointer-coarse:after:min-h-11[^"]*pointer-coarse:after:min-w-11[^"]*"[^>]*aria-label="打开 vm-01 详情页"/
    )
    expect(tableHtml).toMatch(
      /class="[^"]*pointer-coarse:after:right-0[^"]*pointer-coarse:after:left-auto[^"]*pointer-coarse:after:min-h-11[^"]*pointer-coarse:after:min-w-11[^"]*pointer-coarse:after:translate-x-0[^"]*"[^>]*aria-label="展开 vm-01 明细"/
    )
    expect(tableHtml).toMatch(
      /data-vm-row-trigger="true"[^>]*class="[^"]*min-h-6[^"]*pointer-coarse:min-h-11[^"]*"/
    )

    const { VmActionMenu: RealVmActionMenu } =
      await vi.importActual<typeof import('./vm-action-menu')>(
        './vm-action-menu'
      )
    for (const target of [
      { id: 'vm-std' } as Vm,
      {
        id: 'gem-1',
        gemini: { auth_state: 'authorized', auth_method: 'oauth', models: [] },
      } as unknown as Vm,
    ]) {
      const menuHtml = renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <RealVmActionMenu vm={target} />
        </QueryClientProvider>
      )
      expect(menuHtml).not.toContain('pointer-coarse:after:-inset-')
      expect(menuHtml).toContain('pointer-coarse:after:top-1/2')
      expect(menuHtml).toContain('pointer-coarse:after:left-1/2')
      expect(menuHtml).toContain('pointer-coarse:after:-translate-x-1/2')
      expect(menuHtml).toContain('pointer-coarse:after:-translate-y-1/2')
      expect(menuHtml).toContain('pointer-coarse:after:min-h-11')
      expect(menuHtml).toContain('pointer-coarse:after:min-w-11')
      expect(menuHtml).toContain('pointer-coarse:size-9')
    }
  })

  it('always renders visible 需验证 and 已封禁 badges with clickable links for blocked Gemini accounts', () => {
    const verifyVm = geminiSlot({
      id: 'gem-verify-ui',
      name: 'gem-verify-ui',
      proxy_id: 'px-1',
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      billing_ready: true,
      proxy_ready: true,
      kernel_version: '0.3.0',
      created_at: '2026-12-07T00:00:00Z',
      updated_at: '2026-12-07T00:00:00Z',
      models: [],
      schedulable: false,
      google_account_status: 'verification_required',
      validation_url: 'https://accounts.google.com/v3/signin/challenge?id=ui1',
      unschedulable: {
        reason: 'verification_required',
        upstream_reason: 'VALIDATION_REQUIRED',
        validation_url:
          'https://accounts.google.com/v3/signin/challenge?id=ui1',
      },
      account: {
        state: 'ok',
        checked_at: null,
        email: 'verify-ui@gmail.com',
        project_id: null,
        region: null,
        plan: null,
        expires_at: null,
        quotas: [],
        quota_groups: [],
        credits: [],
        eligibility: 'verification_required',
        validation_url:
          'https://accounts.google.com/v3/signin/challenge?id=ui1',
      },
    })
    const banVm = geminiSlot({
      id: 'gem-ban-ui',
      name: 'gem-ban-ui',
      proxy_id: 'px-1',
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      billing_ready: true,
      proxy_ready: true,
      kernel_version: '0.3.0',
      created_at: '2026-12-07T00:00:00Z',
      updated_at: '2026-12-07T00:00:00Z',
      models: [],
      schedulable: false,
      google_account_status: 'banned',
      appeal_url: 'https://forms.gle/hGzM9MEUv2azZsrb9',
      unschedulable: {
        reason: 'account_tos_disabled',
        upstream_reason: 'TOS_VIOLATION',
        detail:
          'Google 因违反服务条款已停用该账号的 Antigravity 服务（403 TOS_VIOLATION），请通过申诉链接提交复核或更换其他健康账号 (gemini_account_ineligible)',
        appeal_url: 'https://forms.gle/hGzM9MEUv2azZsrb9',
      },
      account: {
        state: 'ok',
        checked_at: null,
        email: 'ban-ui@gmail.com',
        project_id: null,
        region: null,
        plan: null,
        expires_at: null,
        quotas: [],
        quota_groups: [],
        credits: [],
        eligibility: 'ineligible',
        upstream_reason: 'TOS_VIOLATION',
        appeal_url: 'https://forms.gle/hGzM9MEUv2azZsrb9',
      },
    })

    const html = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmTable vms={[verifyVm, banVm]} />
      </QueryClientProvider>
    )
    expect(html).toContain('data-google-account-badge="verification_required"')
    expect(html).toContain('需验证')
    expect(html).toContain(
      'href="https://accounts.google.com/v3/signin/challenge?id=ui1"'
    )
    expect(html).toContain('去验证')

    expect(html).toContain('data-google-account-badge="banned"')
    expect(html).toContain('已封禁')
    expect(html).toContain('href="https://forms.gle/hGzM9MEUv2azZsrb9"')
    expect(html).toContain('申诉')

    const verifyDetail = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmRowDetail
          id='row-gem-verify'
          vm={verifyVm}
          now={Date.now()}
          onOpenDetail={() => undefined}
        />
      </QueryClientProvider>
    )
    expect(verifyDetail).toContain('需验证')
    expect(verifyDetail).toContain(
      'href="https://accounts.google.com/v3/signin/challenge?id=ui1"'
    )
  })

  it('caps the first column to a compact truncating track on mobile without changing desktop layout', () => {
    expect(
      buildVmTableGridTemplate(false, null, {}, false, DEFAULT_COL_ORDER, true)
    ).toMatch(new RegExp(`^34px ${FIRST_COL_MOBILE_WIDTH}px `))
    expect(
      buildVmTableGridTemplate(true, 420, {}, false, DEFAULT_COL_ORDER, true)
    ).toMatch(new RegExp(`^34px 34px ${FIRST_COL_MOBILE_WIDTH}px `))
    expect(
      buildVmTableMinWidth(false, null, {}, false, DEFAULT_COL_ORDER, true)
    ).toBe(
      buildVmTableMinWidth(false, null) -
        (FIRST_COL_DEFAULT_MIN - FIRST_COL_MOBILE_WIDTH)
    )
    expect(
      buildVmTableGridTemplate(false, null, {}, false, DEFAULT_COL_ORDER, false)
    ).toMatch(/^34px minmax\(240px,max-content\) /)

    const sampleVm: Partial<Vm> = {
      id: 'vm-01',
      name: 'us-east-claude-max-01',
      email: 'alpha.very-long-account-name@example.com',
      has_token: true,
      subscription_type: 'max',
      proxy: {
        id: 'px-1',
        host: '198.51.100.10',
        port: 1080,
        label: 'us-east-resi-01',
        status: 'ok',
        latency_ms: 42,
      },
    }

    const desktopHtml = render(sampleVm)
    expect(desktopHtml).toContain('data-first-col-mode="auto"')
    expect(desktopHtml).toContain(
      'grid-template-columns:34px minmax(240px,max-content)'
    )
    expect(desktopHtml).toContain('data-unpinned-exit-overlay="true"')
    expect(desktopHtml).toContain('data-col-resizer="first"')

    mockIsMobile = true
    try {
      const mobileHtml = withStorage({ [FIRST_COL_STORAGE_KEY]: '420' }, () =>
        render(sampleVm)
      )
      expect(mobileHtml).toContain('data-first-col-mode="mobile"')
      expect(mobileHtml).toContain(
        `grid-template-columns:34px ${FIRST_COL_MOBILE_WIDTH}px `
      )
      expect(mobileHtml).not.toContain('minmax(240px,max-content)')
      expect(mobileHtml).toContain('data-slot-code="vm-01"')
      expect(mobileHtml).toMatch(
        /class="font-semibold min-w-0 truncate flex-1"[^>]*>alpha\.very-long-account-name@example\.com<\/span>/
      )
      expect(mobileHtml).not.toContain('data-unpinned-exit-overlay')
      expect(mobileHtml).not.toContain('data-col-resizer="first"')
      expect(mobileHtml).not.toContain('还原首列宽度')

      const mobileOpsSelectionHtml = renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <VmTable
            vms={[{ id: 'vm-01', name: 'only-custom-name' }]}
            theme='ops'
            selection={{
              selectedIds: new Set(),
              onToggle: () => undefined,
              onToggleMany: () => undefined,
            }}
          />
        </QueryClientProvider>
      )
      expect(mobileOpsSelectionHtml).toContain(
        `grid-template-columns:34px 34px ${FIRST_COL_MOBILE_WIDTH}px `
      )
      expect(mobileOpsSelectionHtml).toMatch(
        /class="font-semibold min-w-0 truncate flex-1"[^>]*>only-custom-name<\/span>/
      )
    } finally {
      mockIsMobile = false
    }
  })

  it('always displays concrete unavailable reasons visibly (without opacity-0 SEC) in the priority/weight column', () => {
    const unavailableClaude: Partial<Vm> = {
      id: 'vm-dead-01',
      name: 'claude-dead',
      has_token: true,
      schedulable: false,
      availability_state: 'unavailable',
      unavailable_reasons: ['auth_dead'],
      unschedulable_reason: 'oauth_revoked',
      unschedulable_text: 'OAuth 已吊销',
      unschedulable_detail: {
        message: 'token has been revoked by Google/Anthropic',
      },
      schedule_level: 5,
      schedule_level_mode: 'auto',
    }
    const unavailableGemini: Partial<Vm> = {
      id: 'gemini:gem-dead-01',
      main_pool: 'google',
      name: 'gem-dead',
      availability_state: 'unavailable',
      unavailable_reasons: ['permanent_ban'],
      schedule_level: 5,
      schedule_level_mode: 'auto',
      unschedulable_detail: {
        message: '403 TOS_VIOLATION on v1internal:generateContent',
      },
      gemini: {
        id: 'gem-dead-01',
        name: 'gem-dead',
        proxy_id: 'px-1',
        proxy_ready: true,
        auth_state: 'authorized',
        auth_method: 'oauth',
        status: 'banned',
        google_account_status: 'banned',
        schedulable: false,
        availability_state: 'unavailable',
        unschedulable_reason: 'account_tos_disabled',
        unschedulable_detail: '403 TOS_VIOLATION on v1internal:generateContent',
        disabled_reason: 'Google 因违反服务条款已停用',
        models: ['gemini-3.1-pro'],
        models_discovered: true,
        runtime_ready: true,
        kernel_version: null,
        account: {
          state: 'ok',
          eligibility: 'ineligible',
          upstream_reason: 'TOS_VIOLATION',
          email: 'dead-gem@example.com',
          project_id: null,
          region: null,
          plan: 'Pro',
          expires_at: null,
          checked_at: '2026-12-10T00:00:00Z',
          quotas: [],
          credits: [],
        },
        quota_status: {
          state: 'available',
          snapshot_state: 'fresh',
          model_count: 1,
          exhausted_models: [],
          unknown_count: 0,
          reset_at: null,
          checked_at: '2026-12-10T00:00:00Z',
        },
        created_at: '2026-12-10T00:00:00Z',
        updated_at: '2026-12-10T00:00:00Z',
        billing_ready: true,
      },
    }

    const claudeHtml = render(unavailableClaude)
    const claudeMatch = claudeHtml.match(
      /<span data-secondary-status="" class="([^"]*)"[^>]*>([^<]*)<\/span>/
    )
    expect(claudeMatch).not.toBeNull()
    expect(claudeMatch?.[1]).not.toContain('opacity-0')
    expect(claudeMatch?.[2]).toContain('token has been revoked')

    const gemHtml = render(unavailableGemini)
    const gemMatch = gemHtml.match(
      /<span data-secondary-status="" class="([^"]*)"[^>]*>([^<]*)<\/span>/
    )
    expect(gemMatch).not.toBeNull()
    expect(gemMatch?.[1]).not.toContain('opacity-0')
    expect(gemMatch?.[2]).toContain('TOS_VIOLATION')
  })

  it('renders one prioritized Chinese degradation badge on Codex slots only (review items 1/2/5/6/7/11)', () => {
    const renderBadge = (vm: Vm, compact = true) =>
      renderToStaticMarkup(
        <TooltipProvider>
          <OpenAiDegradationBadge vm={vm} compact={compact} />
        </TooltipProvider>
      )
    const mainLabel = (html: string) =>
      html.match(/data-openai-degradation="[^"]*"[^>]*>([^<]*)/)?.[1]
    const text = (html: string) => html.replace(/<[^>]+>/g, '')

    const degradedCodex: Vm = {
      id: 'vm-cx-deg',
      platform: 'openai',
      openai_degradation: {
        status: 'degraded',
        consecutive_degraded: 2,
        degraded_threshold: 3,
        last_probe_detail: '400/AUDIO_REJECT (120ms)',
      },
    }
    const normalCodex: Vm = {
      id: 'vm-cx-ok',
      platform: 'openai',
      openai_degradation: {
        status: 'normal',
        consecutive_degraded: 0,
        degraded_threshold: 3,
        last_probe_detail: '200/OK (240ms)',
      },
    }
    const unprobedCodex: Vm = {
      id: 'vm-cx-new',
      platform: 'openai',
      openai_degradation: null,
    }
    const unknownCodex: Vm = {
      id: 'vm-cx-err',
      platform: 'openai',
      openai_degradation: {
        status: 'unknown',
        consecutive_degraded: 0,
        last_error: 'BUSY(503)',
      },
    }
    const claudeVm: Vm = {
      id: 'vm-cl-1',
      platform: 'anthropic',
      openai_degradation: {
        status: 'degraded',
        consecutive_degraded: 3,
      },
    }
    const geminiVm: Vm = {
      id: 'vm-gm-1',
      platform: 'gemini',
      openai_degradation: {
        status: 'degraded',
        consecutive_degraded: 3,
      },
    }

    // Item 6: the trigger is a focusable button with an opaque focus ring.
    const degHtml = renderBadge(degradedCodex)
    expect(degHtml).toMatch(
      /<button type="button" data-openai-degradation="degraded"/
    )
    expect(degHtml).toContain('focus-visible:ring-ring')
    expect(degHtml).not.toMatch(/focus-visible:ring-[a-z-]+\/\d+/)
    // Item 2: Chinese main label and 「降智信号 x/3」, no English / ×N.
    expect(mainLabel(degHtml)).toBe('降级')
    expect(text(degHtml)).toContain('· 降智信号 2/3')
    expect(degHtml).not.toContain('×')
    expect(degHtml).not.toContain('>degraded')

    // Item 1: restricted wins over degraded and over normal; never green.
    const restrictedDegraded: Vm = {
      id: 'vm-cx-res',
      platform: 'openai',
      openai_degradation: {
        status: 'degraded',
        consecutive_degraded: 3,
        degraded_threshold: 3,
        detection_source: 'passive',
        restricted: true,
        image_key_available: true,
      },
    }
    const resHtml = renderBadge(restrictedDegraded)
    expect(resHtml).toContain('data-openai-degradation="restricted"')
    expect(mainLabel(resHtml)).toBe('受限')
    expect(resHtml).toContain('text-amber-800')
    // Item 5: 「生图可用」 tag next to the restricted badge.
    expect(resHtml).toContain('data-openai-image-key="true"')
    expect(resHtml).toContain('生图可用')

    const restrictedNormalCleared: Vm = {
      id: 'vm-cx-res-norm',
      platform: 'openai',
      openai_degradation: {
        status: 'normal',
        consecutive_degraded: 0,
        degraded_threshold: 3,
        restricted: true,
      },
    }
    const resNormHtml = renderBadge(restrictedNormalCleared)
    expect(resNormHtml).toContain('data-openai-degradation="restricted"')
    expect(mainLabel(resNormHtml)).toBe('受限')
    expect(resNormHtml).not.toContain('status-ok')
    expect(resNormHtml).not.toContain('正常')
    expect(text(resNormHtml)).toContain('· 降智信号 0/3')
    // Round 3 item 3: 「降智信号 」 is a separate span so the phone list can hide it.
    expect(resNormHtml).toContain(
      '<span data-count-prefix="">降智信号 </span>0/3'
    )
    // Item 11: image key tag only when the field is explicitly true.
    expect(resNormHtml).not.toContain('生图可用')
    // Non-compact (detail page) spells out the cleared count; compact keeps it in the tooltip.
    expect(resNormHtml).not.toContain('计数已清零')
    expect(renderBadge(restrictedNormalCleared, false)).toContain(
      '计数已清零，等待定时探针确认恢复'
    )
    const restrictedNoField = renderBadge({
      ...restrictedNormalCleared,
      openai_degradation: {
        ...restrictedNormalCleared.openai_degradation!,
        image_key_available: false,
      },
    })
    expect(restrictedNoField).not.toContain('生图可用')

    const okHtml = renderBadge(normalCodex)
    expect(okHtml).toContain('data-openai-degradation="normal"')
    expect(mainLabel(okHtml)).toBe('正常')
    expect(okHtml).not.toContain('降智信号')

    // Item 7: unprobed Codex slots show a gray 「模型未探测」 (distinct from quota 「额度未探测」).
    for (const vm of [unprobedCodex, unknownCodex]) {
      const html = renderBadge(vm)
      expect(html).toContain('data-openai-degradation="unknown"')
      expect(mainLabel(html)).toBe('模型未探测')
    }
    // Round 3 item 2: the shared label is 「模型未探测」 and the tooltip doesn't double the prefix.
    expect(DEGRADATION_LABEL.unknown).toBe('模型未探测')
    const unknownTip = degradationTooltip(unknownCodex.openai_degradation)
    expect(unknownTip.split('\n')[0]).toBe(
      '模型未探测（unknown）：尚未完成有效降级探测'
    )
    expect(degradationTooltip(null)).toBe(
      '模型未探测：尚未执行 OpenAI 降级探测'
    )
    expect(unknownTip + degradationTooltip(null)).not.toContain('模型模型')
    // Claude and Gemini never show a degradation badge.
    expect(renderBadge(claudeVm)).toBe('')
    expect(renderBadge(geminiVm)).toBe('')

    // Heatmap cards: every Codex slot (incl. unprobed) gets a badge, Claude none.
    const heatHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <TooltipProvider>
          <VmHeatmapMatrix
            vms={[degradedCodex, normalCodex, unprobedCodex, claudeVm]}
          />
        </TooltipProvider>
      </QueryClientProvider>
    )
    expect(heatHtml).toContain('data-vm-heat-card="vm-cx-deg"')
    expect(heatHtml).toContain('data-openai-degradation="degraded"')
    expect(heatHtml).toContain('data-openai-degradation="normal"')
    expect(heatHtml).toContain('data-openai-degradation="unknown"')
    expect(heatHtml.match(/data-openai-degradation=/g)?.length).toBe(3)

    // Tooltip: restricted first line, signal x/threshold, image key only when true, next scheduled check.
    const now = Date.parse('2026-12-21T00:00:00.000Z')
    const restrictedTip = degradationTooltip(
      {
        status: 'degraded',
        consecutive_degraded: 3,
        restricted: true,
        degraded_threshold: 3,
        image_key_available: true,
        scheduled_eligible: true,
        next_scheduled_probe_at: '2026-12-21T00:12:00.000Z',
      },
      now
    )
    expect(restrictedTip.split('\n')[0]).toContain('受限（restricted）')
    expect(restrictedTip).toContain('降智信号 3/3')
    expect(restrictedTip).toContain('生图专属密钥仍可用')
    expect(restrictedTip).toContain('下次定时检测：12 分钟后')
    expect(restrictedTip).not.toContain('需手动恢复')
    expect(restrictedTip).not.toContain('计数已清零')

    const clearedTip = degradationTooltip(
      {
        status: 'normal',
        consecutive_degraded: 0,
        restricted: true,
        degraded_threshold: 3,
        scheduled_eligible: true,
        next_scheduled_probe_at: '2026-12-21T00:05:00.000Z',
      },
      now
    )
    expect(clearedTip.split('\n')[0]).toBe(
      '受限（restricted）；最近探测：正常（normal）'
    )
    expect(clearedTip).not.toMatch(/^正常/)
    expect(clearedTip).toContain('计数已清零，等待定时探针确认恢复')
    // Item 11: missing image_key_available must not claim the key works.
    expect(clearedTip).not.toContain('生图专属密钥仍可用')
    expect(clearedTip).toContain('生图可用性未知')

    const normalTip = degradationTooltip(
      {
        status: 'normal',
        consecutive_degraded: 0,
        degraded_threshold: 3,
        scheduled_eligible: false,
      },
      now
    )
    expect(normalTip.split('\n')[0]).toMatch(/^正常（normal）/)
    expect(normalTip).toContain('降智信号 0/3')
    expect(normalTip).toContain('下次定时检测：仅手动')
    expect(normalTip).not.toContain('生图')
  })

  it('shows the degradation badge first in the scheduling column so it is visible without horizontal scroll (review item 8)', () => {
    const vm: Vm = {
      id: 'vm-cx-sched',
      platform: 'openai',
      has_token: true,
      schedulable: true,
      schedule_level: 5,
      openai_degradation: {
        status: 'degraded',
        consecutive_degraded: 1,
        degraded_threshold: 3,
      },
    }
    const html = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <TooltipProvider>
          <VmTable vms={[vm]} />
        </TooltipProvider>
      </QueryClientProvider>
    )
    const cell = html.match(
      /role="cell" data-col-id="sched"[^>]*>([\s\S]*?)<div role="cell"/
    )?.[1]
    expect(cell).toBeDefined()
    const badgeAt = cell!.indexOf('data-openai-degradation="degraded"')
    const switchAt = cell!.indexOf('role="switch"')
    expect(badgeAt).toBeGreaterThanOrEqual(0)
    expect(switchAt).toBeGreaterThan(badgeAt)
    // Phone and desktop: shown in the sched column; tablet (md–lg, sidebar open): shown in the first column instead.
    expect(cell).toMatch(
      /data-degradation-in="sched" class="contents md:max-lg:hidden max-sm:\[&amp;_\[data-count-prefix\]\]:hidden"><button[^>]*data-openai-degradation="degraded"/
    )
    expect(html).toMatch(
      /data-degradation-in="first" class="hidden shrink-0 items-center gap-1 md:max-lg:inline-flex"><button[^>]*data-openai-degradation="degraded"/
    )
    // Non-Codex rows get no first-column slot.
    const claudeHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <TooltipProvider>
          <VmTable vms={[{ id: 'vm-cl', platform: 'anthropic' }]} />
        </TooltipProvider>
      </QueryClientProvider>
    )
    expect(claudeHtml).not.toContain('data-degradation-in="first"')
  })

  it('keeps the tablet first-column degradation badge undimmed on manually-off rows (round 3 item 1)', () => {
    const offRestricted: Vm = {
      id: 'vm-cx-off',
      platform: 'openai',
      has_token: true,
      schedulable: false,
      schedule_state: 'off',
      availability_state: 'unavailable',
      openai_degradation: {
        status: 'degraded',
        consecutive_degraded: 3,
        degraded_threshold: 3,
        restricted: true,
        image_key_available: true,
      },
    }
    const html = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <TooltipProvider>
          <VmTable vms={[offRestricted]} />
        </TooltipProvider>
      </QueryClientProvider>
    )
    const firstCell = html.match(
      /<div role="cell" class="([^"]*)"><span[^>]*aria-label="openai"/
    )
    expect(firstCell).not.toBeNull()
    // Dims every other child, not the whole cell (which would also dim the badge and its focus ring).
    expect(firstCell![1]).toContain(
      '[&amp;&gt;*:not([data-degradation-in])]:opacity-50'
    )
    expect(firstCell![1]).not.toMatch(/(^| )opacity-50( |$)/)
    expect(html).toMatch(
      /data-degradation-in="first"[^>]*><button[^>]*data-openai-degradation="restricted"/
    )
  })

  it('displays OpenAI session occupancy separately from live inflight request count across table, heatmap, and scheduling panel', () => {
    const cappedCodex: Vm = {
      id: 'vm-cx-occ-1',
      name: 'codex-1',
      platform: 'openai',
      has_token: true,
      schedulable: true,
      schedule_level: 5,
      schedule_level_mode: 'auto',
      seats_used: null,
      seats_max: null,
      seat_sessions: null,
      inflight: 1,
      max_concurrency: 4,
      queue_depth: 1,
      session_active: 2,
      session_max: 6,
      online_sessions: 1,
      held_sessions: 1,
      max_primary_sessions: 3,
      max_subagents_per_session: 4,
      sessions: {
        active: 2,
        max: 6,
        idle_min: 5,
        items: [
          {
            index: 1,
            session_id: 'sess-codex-live-0001',
            state: 'active',
            inflight: 1,
          },
          {
            index: 2,
            session_id: 'sess-codex-held-0002',
            state: 'held',
            inflight: 0,
          },
        ],
      },
    }
    const uncappedCodex: Vm = {
      id: 'vm-cx-occ-2',
      name: 'codex-2',
      platform: 'openai',
      has_token: true,
      schedulable: true,
      seats_used: null,
      seats_max: null,
      seat_sessions: null,
      inflight: 3,
      max_concurrency: 4,
      session_active: 2,
      session_max: 0,
      sessions: { active: 2, max: 0 },
    }

    const tableHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <TooltipProvider>
          <VmTable vms={[cappedCodex, uncappedCodex]} />
        </TooltipProvider>
      </QueryClientProvider>
    )
    expect(tableHtml).toContain('2/6')
    expect(tableHtml).toContain('2/不限')
    expect(tableHtml).toContain('会话占用 2/6 · 请求中 1/4')
    expect(tableHtml).toContain('当前执行中请求 3/4')

    const heatHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <TooltipProvider>
          <VmHeatmapMatrix vms={[cappedCodex, uncappedCodex]} />
        </TooltipProvider>
      </QueryClientProvider>
    )
    expect(heatHtml).toContain('<span>席</span>')
    expect(heatHtml).toContain('>2/6</b>')
    expect(heatHtml).toContain('>2/∞</b>')

    const schedHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmSchedulingBlock vm={cappedCodex} />
      </QueryClientProvider>
    )
    expect(schedHtml).toContain('会话占用')
    expect(schedHtml).toContain('2/6')
    expect(schedHtml).toContain('sess-cod…0001')
    expect(schedHtml).toContain('sess-cod…0002')
    expect(schedHtml).toContain('在线 1 · 保留中 1')
    expect(schedHtml).toContain('主会话上限')
    expect(schedHtml).toContain('每个主会话的子代理上限')

    const rackHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <TooltipProvider>
          <VmRack vms={[cappedCodex, uncappedCodex]} filter='all' size='m' />
        </TooltipProvider>
      </QueryClientProvider>
    )
    expect(rackHtml).toContain('在途')
    expect(rackHtml).toContain('会话 2/6')
    expect(rackHtml).toContain('会话 2/不限')
    expect(rackHtml).toContain('排队 1')

    const cardHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <TooltipProvider>
          <VmDetailCard vm={cappedCodex} onOpenChange={() => {}} />
        </TooltipProvider>
      </QueryClientProvider>
    )
    expect(cardHtml).toContain('请求中 1')
    expect(cardHtml).toContain('会话占用 2/6')
    expect(cardHtml).toContain('排队 1')

    // Compact rack unit (`size="s"`) renders crisp `会话 X/∞` inside overflow-guarded VmSeats.
    const compactRackHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <TooltipProvider>
          <VmRack vms={[cappedCodex, uncappedCodex]} filter='all' size='s' />
        </TooltipProvider>
      </QueryClientProvider>
    )
    expect(compactRackHtml).toContain('会话 2/6')
    expect(compactRackHtml).toContain('会话 2/∞')
    expect(compactRackHtml).toContain('overflow-hidden')
  })

  it('aggregates unlimited OpenAI max_sessions without rendering used/0 in table and group summaries', () => {
    const unlimitedA: Vm = {
      id: 'vm-cx-unl-1',
      name: 'codex-unl-1',
      platform: 'openai',
      has_token: true,
      schedulable: true,
      seats_used: null,
      seats_max: null,
      seat_sessions: null,
      inflight: 1,
      max_concurrency: 4,
      session_active: 3,
      session_max: 0,
      sessions: { active: 3, max: 0 },
    }
    const cappedB: Vm = {
      id: 'vm-cl-cap-1',
      name: 'claude-cap-1',
      platform: 'anthropic',
      has_token: true,
      schedulable: true,
      seats_used: 2,
      seats_max: 6,
      seat_sessions: [],
      inflight: 1,
      max_concurrency: 6,
    }

    // Pure unlimited OpenAI rows must show `3/不限` (never `3/0`) in SummaryBar and group header.
    const pureUnlimitedHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <TooltipProvider>
          <VmTable vms={[unlimitedA]} />
        </TooltipProvider>
      </QueryClientProvider>
    )
    expect(pureUnlimitedHtml).toContain(
      '>3<span class="text-muted-foreground">/不限</span>'
    )
    expect(pureUnlimitedHtml).toContain('1 台不限')
    expect(pureUnlimitedHtml).not.toContain('/0<')
    expect(pureUnlimitedHtml).not.toContain('3/0')

    // Mixed capped + unlimited rows show `5/不限` with capped subtext `限额 2/6 · 1 台不限`
    // and never divide total used by partial cap.
    const mixedHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <TooltipProvider>
          <VmTable vms={[unlimitedA, cappedB]} />
        </TooltipProvider>
      </QueryClientProvider>
    )
    expect(mixedHtml).toContain(
      '>5<span class="text-muted-foreground">/不限</span>'
    )
    expect(mixedHtml).toContain('限额 2/6 · 1 台不限')
    expect(mixedHtml).not.toContain('83%')

    // Group headers (grouped by status/zone when mixed or explicitly grouped) also avoid `used/0`.
    const groupedHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <TooltipProvider>
          <VmTable
            vms={[
              unlimitedA,
              {
                ...unlimitedA,
                id: 'vm-cx-unl-2',
                schedulable: false,
                session_active: 1,
                sessions: { active: 1, max: 0 },
              },
            ]}
          />
        </TooltipProvider>
      </QueryClientProvider>
    )
    expect(groupedHtml).toContain('3/不限')
    expect(groupedHtml).toContain('1/不限')
    expect(groupedHtml).not.toContain('3/0')
    expect(groupedHtml).not.toContain('1/0')

    // Non-seat Claude rows (`seats_max: null`) must NOT trigger `unknownSeats` / `台未上报`.
    const noSeatClaude: Vm = {
      id: 'vm-cl-stopped',
      name: 'claude-stopped',
      platform: 'anthropic',
      has_token: true,
      schedulable: false,
      seats_used: null,
      seats_max: null,
      seat_sessions: null,
      inflight: 0,
    }
    const mixedWithNoSeatHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <TooltipProvider>
          <VmTable vms={[cappedB, noSeatClaude]} />
        </TooltipProvider>
      </QueryClientProvider>
    )
    expect(mixedWithNoSeatHtml).toContain(
      '>2<span class="text-muted-foreground">/6</span>'
    )
    expect(mixedWithNoSeatHtml).toContain('33%')
    expect(mixedWithNoSeatHtml).not.toContain('台未上报')
  })

  it('directly toggles expand/selection from named row primary buttons, supports Arrow/Esc/Shift+Enter, and leaves siblings uncovered', async () => {
    const tableHtml = render({
      id: 'vm-01',
      email: 'alpha@example.com',
      name: 'slot-alpha',
    })
    expect(tableHtml).not.toContain(
      'aria-hidden="true" class="absolute inset-0'
    )
    expect(tableHtml).toContain('data-vm-row-trigger="true"')

    mockIsMobile = true
    try {
      const mobileHtml = render({
        id: 'vm-01',
        email: 'alpha@example.com',
        name: 'slot-alpha',
      })
      expect(mobileHtml).toContain('slot-alpha')
      expect(mobileHtml).toContain('sticky z-[2]')
    } finally {
      mockIsMobile = false
    }

    vi.resetModules()
    const states: unknown[] = []
    const refs: Array<{ current: unknown }> = []
    const memos: Array<{ value: unknown; deps?: readonly unknown[] }> = []
    let cursor = { s: 0, r: 0, m: 0 }
    const sameDeps = (prev?: readonly unknown[], next?: readonly unknown[]) =>
      !!prev &&
      !!next &&
      prev.length === next.length &&
      prev.every((v, i) => Object.is(v, next[i]))
    const actualReact = await vi.importActual<typeof import('react')>('react')
    vi.doMock('react', () => ({
      ...actualReact,
      useState: (initial: unknown) => {
        const idx = cursor.s++
        if (idx >= states.length) {
          states[idx] =
            typeof initial === 'function'
              ? (initial as () => unknown)()
              : initial
        }
        const setter = (next: unknown) => {
          const prev = states[idx]
          states[idx] =
            typeof next === 'function'
              ? (next as (p: unknown) => unknown)(prev)
              : next
        }
        return [states[idx], setter] as const
      },
      useRef: <T,>(initial: T) => {
        const idx = cursor.r++
        if (idx >= refs.length) refs[idx] = { current: initial }
        return refs[idx] as { current: T }
      },
      useMemo: (fn: () => unknown, deps?: readonly unknown[]) => {
        const idx = cursor.m++
        const prev = memos[idx]
        if (prev && sameDeps(prev.deps, deps)) return prev.value
        const value = fn()
        memos[idx] = { value, deps }
        return value
      },
      useCallback: (fn: unknown, deps?: readonly unknown[]) => {
        const idx = cursor.m++
        const prev = memos[idx]
        if (prev && sameDeps(prev.deps, deps)) return prev.value
        memos[idx] = { value: fn, deps }
        return fn
      },
      useReducer: (_reducer: unknown, initial: unknown) => [initial, () => {}],
      useSyncExternalStore: (_subscribe: unknown, getSnapshot: () => unknown) =>
        getSnapshot(),
      useContext: () => null,
      useLayoutEffect: () => {},
      useEffect: () => {},
    }))

    const actualRQ = await vi.importActual<
      typeof import('@tanstack/react-query')
    >('@tanstack/react-query')
    vi.doMock('@tanstack/react-query', () => ({
      ...actualRQ,
      useQueryClient: () => ({}),
      useQuery: () => ({ data: undefined }),
      useMutation: () => ({ mutate: vi.fn(), isPending: false }),
    }))
    const openDetail = vi.fn()
    vi.doMock('./vm-actions-context', () => ({
      useVmActions: () => ({
        openDetail,
        openSupplierTag: vi.fn(),
        openSubscriptionExpiry: vi.fn(),
      }),
    }))

    try {
      const { VmTable: InteractiveVmTable } = await import('./vm-list-table')
      const { Button } = await import('@/components/ui/button')

      type El = {
        type: unknown
        props: Record<string, unknown> & { children?: ReactNode }
      }
      const expandFn = (node: ReactNode): unknown => {
        if (!node || typeof node !== 'object') return node
        if (Array.isArray(node)) return node.map(expandFn)
        const el = node as El
        const fnType =
          typeof el.type === 'function'
            ? (el.type as ((p: Record<string, unknown>) => ReactNode) & {
                name?: string
              })
            : el.type &&
                typeof el.type === 'object' &&
                'type' in (el.type as Record<string, unknown>) &&
                typeof (el.type as { type?: unknown }).type === 'function'
              ? ((el.type as { type: unknown }).type as ((
                  p: Record<string, unknown>
                ) => ReactNode) & { name?: string })
              : null
        if (
          fnType &&
          (fnType.name === 'ProdCell' || fnType.name === 'VmTableRow')
        ) {
          const out = fnType(el.props)
          return expandFn(out)
        }
        if (el.props?.children) {
          return {
            ...el,
            props: { ...el.props, children: expandFn(el.props.children) },
          }
        }
        return el
      }
      const findEls = (node: unknown, pred: (el: El) => boolean): El[] => {
        const out: El[] = []
        const walk = (n: unknown) => {
          if (!n || typeof n !== 'object') return
          if (Array.isArray(n)) {
            n.forEach(walk)
            return
          }
          const el = n as El
          if (pred(el)) out.push(el)
          if (el.props?.children) walk(el.props.children)
        }
        walk(node)
        return out
      }

      const vms = [
        { id: 'vm-01', email: 'a@example.com' } as Vm,
        { id: 'vm-02', email: 'b@example.com' } as Vm,
      ]
      const renderTree = (sel?: {
        selectedIds: Set<string>
        onToggle: (id: string, shift?: boolean) => void
      }) => {
        cursor = { s: 0, r: 0, m: 0 }
        return expandFn(
          InteractiveVmTable({
            vms,
            selection: sel,
          })
        )
      }

      // 1) Normal mode: clicking named primary button expands directly (no closest() block)
      let tree = renderTree()
      let rows = findEls(tree, (el) => 'data-vm-row' in el.props)
      let triggers = findEls(tree, (el) => 'data-vm-row-trigger' in el.props)
      expect(rows[0].props['aria-expanded']).toBe(false)
      expect(triggers[0].props['aria-expanded']).toBe(false)
      const closestSpy = vi.fn(() => triggers[0])
      ;(triggers[0].props.onClick as (e: unknown) => void)({
        target: { closest: closestSpy },
        currentTarget: { closest: closestSpy },
        shiftKey: false,
      })
      tree = renderTree()
      rows = findEls(tree, (el) => 'data-vm-row' in el.props)
      triggers = findEls(tree, (el) => 'data-vm-row-trigger' in el.props)
      expect(rows[0].props['aria-expanded']).toBe(true)
      expect(triggers[0].props['aria-expanded']).toBe(true)

      // 2) ArrowDown/ArrowUp moves focus between row triggers; Esc collapses & focuses trigger; Shift+Enter opens detail
      const f1 = vi.fn()
      const f2 = vi.fn()
      const triggerStub1 = {
        focus: f1,
        hasAttribute: (k: string) => k === 'data-vm-row-trigger',
        closest: () => null,
      }
      const triggerStub2 = {
        focus: f2,
        hasAttribute: (k: string) => k === 'data-vm-row-trigger',
        closest: () => null,
      }
      const tableStub = {
        querySelectorAll: () => [triggerStub1, triggerStub2],
      }
      const rowCurrent = {
        closest: () => tableStub,
        querySelector: () => triggerStub1,
      }
      ;(rows[0].props.onKeyDown as (e: unknown) => void)({
        key: 'ArrowDown',
        target: triggerStub1,
        currentTarget: rowCurrent,
        preventDefault: vi.fn(),
      })
      expect(f2).toHaveBeenCalledTimes(1)
      ;(rows[1].props.onKeyDown as (e: unknown) => void)({
        key: 'ArrowUp',
        target: triggerStub2,
        currentTarget: rowCurrent,
        preventDefault: vi.fn(),
      })
      expect(f1).toHaveBeenCalledTimes(1)

      ;(rows[0].props.onKeyDown as (e: unknown) => void)({
        key: 'Escape',
        target: triggerStub1,
        currentTarget: rowCurrent,
        preventDefault: vi.fn(),
      })
      tree = renderTree()
      rows = findEls(tree, (el) => 'data-vm-row' in el.props)
      expect(rows[0].props['aria-expanded']).toBe(false)
      expect(f1).toHaveBeenCalledTimes(2)
      ;(triggers[0].props.onKeyDown as (e: unknown) => void)({
        key: 'Enter',
        shiftKey: true,
        preventDefault: vi.fn(),
      })
      expect(openDetail).toHaveBeenCalledWith(vms[0])

      // 3) Independent sibling controls ('展开明细', '打开详情页') still work without overlay interference
      const detailBtn = findEls(
        tree,
        (el) =>
          el.type === Button && el.props['aria-label'] === '打开 vm-01 详情页'
      )[0]
      ;(detailBtn.props.onClick as () => void)()
      expect(openDetail).toHaveBeenCalledTimes(2)

      // 4) Selection mode: primary button directly calls onToggle (with shiftKey range)
      const onToggle = vi.fn()
      const selTree = renderTree({ selectedIds: new Set(), onToggle })
      const selTrigger = findEls(
        selTree,
        (el) => 'data-vm-row-trigger' in el.props
      )[0]
      ;(selTrigger.props.onClick as (e: unknown) => void)({ shiftKey: true })
      expect(onToggle).toHaveBeenCalledWith('vm-01', true)
    } finally {
      vi.resetModules()
      vi.doUnmock('react')
      vi.doUnmock('@tanstack/react-query')
      vi.doUnmock('./vm-actions-context')
    }
  })

  it('virtualizes VmTable, VmRack, and VmHeatmapMatrix above 40 slots while keeping small lists unvirtualized', () => {
    const makeSlots = (count: number): Vm[] =>
      Array.from({ length: count }, (_, idx) => ({
        id: `vm-${String(idx + 1).padStart(3, '0')}`,
        name: `slot-${idx + 1}`,
        email: `acct${idx + 1}@example.com`,
        has_token: true,
        schedulable: true,
        availability_state: 'available',
        schedule_level: 5,
        schedule_level_mode: 'auto',
      }))

    const small = makeSlots(10)
    const large = makeSlots(80)
    const qc = new QueryClient()
    const selection = {
      selectedIds: new Set<string>(['vm-001']),
      onToggle: vi.fn(),
      onToggleMany: vi.fn(),
    }

    // Small list (10 <= 40): no virtualization, all 10 rows rendered
    const smallTableHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <TooltipProvider>
          <VmTable vms={small} selection={selection} />
        </TooltipProvider>
      </QueryClientProvider>
    )
    expect(smallTableHtml).not.toContain('data-virtualized="true"')
    expect(smallTableHtml.match(/data-vm-row="true"/g)?.length).toBe(10)

    // Large list (80 > 40): VmTable virtualizes and bounds rendered DOM rows
    const largeTableHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <TooltipProvider>
          <VmTable vms={large} selection={selection} />
        </TooltipProvider>
      </QueryClientProvider>
    )
    const tableRowCount =
      largeTableHtml.match(/data-vm-row="true"/g)?.length ?? 0
    expect(largeTableHtml).toContain('data-virtualized="true"')
    expect(largeTableHtml).toContain('data-virtual-spacer="bottom"')
    expect(tableRowCount).toBeGreaterThan(0)
    expect(tableRowCount).toBeLessThan(45)
    expect(largeTableHtml).toContain('aria-label="选择 slot-1"')

    // Large list (80 > 40): VmRack (l & s) virtualizes into measured per-row grids with locked column counts
    const largeRackLargeHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <TooltipProvider>
          <VmRack vms={large} filter='all' size='l' selection={selection} />
        </TooltipProvider>
      </QueryClientProvider>
    )
    const rackLargeCards = largeRackLargeHtml.match(/<article\b/g)?.length ?? 0
    expect(largeRackLargeHtml).toContain('data-virtualized="true"')
    expect(largeRackLargeHtml).toContain('data-virtual-row="0"')
    expect(largeRackLargeHtml).toContain('data-index="0"')
    expect(largeRackLargeHtml).toContain(
      'grid-template-columns:repeat(3, minmax(0, 1fr))'
    )
    expect(rackLargeCards).toBeGreaterThan(0)
    expect(rackLargeCards).toBeLessThan(40)

    const largeRackSmallHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <TooltipProvider>
          <VmRack vms={large} filter='all' size='s' selection={selection} />
        </TooltipProvider>
      </QueryClientProvider>
    )
    const rackSmallCards = largeRackSmallHtml.match(/<article\b/g)?.length ?? 0
    expect(largeRackSmallHtml).toContain('data-virtualized="true"')
    expect(largeRackSmallHtml).toContain('data-virtual-row="0"')
    expect(rackSmallCards).toBeGreaterThan(0)
    expect(rackSmallCards).toBeLessThan(65)

    // Large list (80 > 40): VmHeatmapMatrix virtualizes into measured rows without grid-flow-row-dense
    const largeHeatHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <TooltipProvider>
          <VmHeatmapMatrix vms={large} selection={selection} />
        </TooltipProvider>
      </QueryClientProvider>
    )
    const heatCardCount =
      largeHeatHtml.match(/data-vm-heat-card="vm-/g)?.length ?? 0
    expect(largeHeatHtml).toContain('data-virtualized="true"')
    expect(largeHeatHtml).toContain('data-virtual-row="0"')
    expect(largeHeatHtml).toContain('data-index="0"')
    expect(largeHeatHtml).toContain(
      'grid-template-columns:repeat(3, minmax(0, 1fr))'
    )
    expect(largeHeatHtml).not.toContain('grid-flow-row-dense')
    expect(heatCardCount).toBeGreaterThan(0)
    expect(heatCardCount).toBeLessThan(45)

    // Zoomed VmTable (zoom=150): spacer height divides out zoomScale so CSS zoom does not double-scale
    const zoomedTableHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <TooltipProvider>
          <VmTable vms={large} zoom={150} selection={selection} />
        </TooltipProvider>
      </QueryClientProvider>
    )
    const zoomedRows = zoomedTableHtml.match(/data-vm-row="true"/g)?.length ?? 0
    const bottomSpacerMatch = zoomedTableHtml.match(
      /data-virtual-spacer="bottom"[^>]*style="height:([0-9.]+)px"/
    )
    expect(bottomSpacerMatch).not.toBeNull()
    const bottomSpacerHeight = Number(bottomSpacerMatch![1])
    // Exact unscaled height of remaining rows is (80 - zoomedRows) * 38; double-scaling would be 1.5x larger
    const expectedUnscaledRemaining = (80 - zoomedRows) * 38
    expect(bottomSpacerHeight).toBeCloseTo(expectedUnscaledRemaining, 1)
  })

  it('toggles virtualizer enabled state and triggers re-measurement across >40 -> <=40 -> >40 filter transitions, and subtracts horizontal padding in column calculation', async () => {
    vi.resetModules()
    const states: unknown[] = []
    const refs: Array<{ current: unknown }> = []
    const memos: Array<{ value: unknown; deps?: readonly unknown[] }> = []
    const effectDeps: Array<readonly unknown[] | undefined> = []
    const effects: Array<() => void> = []
    let cursor = { s: 0, r: 0, m: 0, e: 0 }
    const sameDeps = (prev?: readonly unknown[], next?: readonly unknown[]) =>
      !!prev &&
      !!next &&
      prev.length === next.length &&
      prev.every((v, i) => Object.is(v, next[i]))
    const actualReact = await vi.importActual<typeof import('react')>('react')
    vi.doMock('react', () => ({
      ...actualReact,
      useState: (initial: unknown) => {
        const idx = cursor.s++
        if (idx >= states.length) {
          states[idx] =
            typeof initial === 'function'
              ? (initial as () => unknown)()
              : initial
        }
        return [
          states[idx],
          (next: unknown) => {
            states[idx] =
              typeof next === 'function'
                ? (next as (p: unknown) => unknown)(states[idx])
                : next
          },
        ] as const
      },
      useRef: <T,>(initial: T) => {
        const idx = cursor.r++
        if (idx >= refs.length) refs[idx] = { current: initial }
        return refs[idx] as { current: T }
      },
      useMemo: (fn: () => unknown, deps?: readonly unknown[]) => {
        const idx = cursor.m++
        const prev = memos[idx]
        if (prev && sameDeps(prev.deps, deps)) return prev.value
        const value = fn()
        memos[idx] = { value, deps }
        return value
      },
      useCallback: (fn: unknown, deps?: readonly unknown[]) => {
        const idx = cursor.m++
        const prev = memos[idx]
        if (prev && sameDeps(prev.deps, deps)) return prev.value
        memos[idx] = { value: fn, deps }
        return fn
      },
      useReducer: (_r: unknown, init: unknown) => [init, () => {}],
      useSyncExternalStore: (_sub: unknown, get: () => unknown) => get(),
      useContext: () => null,
      useLayoutEffect: (fn: () => void, deps?: readonly unknown[]) => {
        const idx = cursor.e++
        if (!sameDeps(effectDeps[idx], deps)) {
          effectDeps[idx] = deps
          effects.push(fn)
        }
      },
      useEffect: (fn: () => void, deps?: readonly unknown[]) => {
        const idx = cursor.e++
        if (!sameDeps(effectDeps[idx], deps)) {
          effectDeps[idx] = deps
          effects.push(fn)
        }
      },
    }))

    const actualVirt = await vi.importActual<
      typeof import('@/hooks/use-virtualizer')
    >('@/hooks/use-virtualizer')
    const virtualizerCalls: Array<{
      enabled?: boolean
      count: number
      measureElement?: (el: Element) => number
    }> = []
    const measureSpy = vi.fn()
    vi.doMock('@/hooks/use-virtualizer', () => ({
      ...actualVirt,
      useWindowVirtualizer: (opts: {
        enabled?: boolean
        count: number
        measureElement?: (el: Element) => number
      }) => {
        virtualizerCalls.push({
          enabled: opts.enabled,
          count: opts.count,
          measureElement: opts.measureElement,
        })
        return {
          getVirtualItems: () =>
            opts.count > 0 ? [{ index: 0, start: 0, end: 38, key: 'k0' }] : [],
          getTotalSize: () => opts.count * 38,
          measureElement: vi.fn(),
          measure: measureSpy,
        }
      },
    }))

    const actualRQ = await vi.importActual<
      typeof import('@tanstack/react-query')
    >('@tanstack/react-query')
    vi.doMock('@tanstack/react-query', () => ({
      ...actualRQ,
      useQueryClient: () => ({}),
      useQuery: () => ({ data: undefined }),
      useMutation: () => ({ mutate: vi.fn(), isPending: false }),
    }))
    vi.doMock('./vm-actions-context', () => ({
      useVmActions: () => ({
        openDetail: vi.fn(),
        openSupplierTag: vi.fn(),
        openSubscriptionExpiry: vi.fn(),
      }),
    }))

    const origWin = globalThis.window
    const origDoc = globalThis.document
    ;(globalThis as unknown as { document?: unknown }).document = {}
    ;(globalThis as unknown as { window?: unknown }).window = {
      scrollY: 0,
      matchMedia: undefined,
      getComputedStyle: () => ({ paddingLeft: '12px', paddingRight: '12px' }),
    }
    try {
      const { VmTable: StatefulVmTable } = await import('./vm-list-table')
      const makeVms = (n: number): Vm[] =>
        Array.from({ length: n }, (_, i) => ({ id: `vm-${i + 1}` }))

      // 1) >40 slots -> enabled: true, custom zoom-aware measureElement uses getBoundingClientRect().height
      cursor = { s: 0, r: 0, m: 0, e: 0 }
      effects.length = 0
      StatefulVmTable({ vms: makeVms(60), zoom: 150 })
      for (const ef of effects) ef()
      expect(virtualizerCalls[0].enabled).toBe(true)
      expect(virtualizerCalls[0].count).toBe(60)
      expect(
        virtualizerCalls[0].measureElement?.({
          getBoundingClientRect: () => ({ height: 57.4 }),
          offsetHeight: 38,
        } as unknown as Element)
      ).toBe(57)
      expect(measureSpy).toHaveBeenCalledTimes(1)

      // 2) Filter down to <=40 slots -> enabled: false
      cursor = { s: 0, r: 0, m: 0, e: 0 }
      effects.length = 0
      StatefulVmTable({ vms: makeVms(10), zoom: 150 })
      for (const ef of effects) ef()
      expect(virtualizerCalls[1].enabled).toBe(false)
      expect(virtualizerCalls[1].count).toBe(0)
      expect(measureSpy).toHaveBeenCalledTimes(1)

      // 3) Clear filter back to >40 slots -> enabled: true + measure() clears stale cache
      cursor = { s: 0, r: 0, m: 0, e: 0 }
      effects.length = 0
      StatefulVmTable({ vms: makeVms(60), zoom: 150 })
      for (const ef of effects) ef()
      expect(virtualizerCalls[2].enabled).toBe(true)
      expect(measureSpy).toHaveBeenCalledTimes(2)

      // 4) Zoom change while virtualized -> measure() clears stale measurements
      cursor = { s: 0, r: 0, m: 0, e: 0 }
      effects.length = 0
      StatefulVmTable({ vms: makeVms(60), zoom: 120 })
      for (const ef of effects) ef()
      expect(measureSpy).toHaveBeenCalledTimes(3)

      // 5) useResponsiveGridColumns subtracts horizontal paddingLeft + paddingRight
      cursor = { s: 0, r: 0, m: 0, e: 0 }
      states.length = 0
      refs.length = 0
      effectDeps.length = 0
      effects.length = 0
      const elRef = {
        current: {
          clientWidth: 1160,
          getBoundingClientRect: () => ({ width: 1160 }),
        } as unknown as HTMLElement,
      }
      // Without deducting 24px padding: floor((1160+8)/388) = 3; with 24px padding deducted: floor((1136+8)/388) = 2
      actualVirt.useResponsiveGridColumns(elRef, 380, 8, true, 1200)
      for (const ef of effects) ef()
      expect(states[0]).toBe(2)
    } finally {
      ;(globalThis as unknown as { window?: unknown }).window = origWin
      ;(globalThis as unknown as { document?: unknown }).document = origDoc
      vi.resetModules()
      vi.doUnmock('react')
      vi.doUnmock('@/hooks/use-virtualizer')
      vi.doUnmock('@tanstack/react-query')
      vi.doUnmock('./vm-actions-context')
    }
  })
})

describe('按平台保存的列偏好与分页', () => {
  afterEach(() => vi.unstubAllGlobals())

  it('旧偏好作为各平台初始值，改动互不影响，恢复默认后不再读回旧值', () => {
    const store = new Map([[COL_ORDER_STORAGE_KEY, '["queue"]']])
    vi.stubGlobal('localStorage', {
      getItem: (key: string) => store.get(key) ?? null,
      setItem: (key: string, value: string) => void store.set(key, value),
      removeItem: (key: string) => void store.delete(key),
    })
    const claude = scopedColStorage('claude')
    const gpt = scopedColStorage('gpt')
    expect(readColOrder(claude)[0]).toBe('queue')
    writeColOrder(DEFAULT_COL_ORDER, claude)
    expect(readColOrder(claude)).toEqual(DEFAULT_COL_ORDER)
    expect(readColOrder(gpt)[0]).toBe('queue')
    writeHiddenCols(['queue'], claude)
    expect(readHiddenCols(claude)).toEqual(['queue'])
    expect(readHiddenCols(gpt)).toEqual([])
    claude.setItem('kin.vm.col-hidden', '{"broken":1}')
    expect(readHiddenCols(claude)).toEqual([])
  })

  it('超过一页才出现翻页条，页码越界时停在最后一页', () => {
    const vms = Array.from({ length: 70 }, (_, i) => ({ id: `vm-${i + 1}` }))
    const render = (page: number, count: number) =>
      renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <VmTable
            vms={vms.slice(0, count)}
            page={page}
            onPageChange={() => {}}
            selection={{
              selectedIds: new Set(),
              onToggle: () => {},
              onToggleMany: () => {},
            }}
          />
        </QueryClientProvider>
      )
    expect(render(1, 50)).not.toContain('槽位分页')
    expect(render(9, 70)).toContain('共 70 个 · 2 / 2 页')
    expect(render(1, 70)).toContain('aria-label="全选本页槽位"')
  })
})

describe('多列排序', () => {
  it('点击只按一列排，按住 Shift 叠加，第三次点击取消', () => {
    const one = nextColSort([], 'today', false)
    expect(one).toEqual([{ key: 'today', dir: -1 }])
    const two = nextColSort(one, 'health', true)
    expect(two).toEqual([
      { key: 'today', dir: -1 },
      { key: 'health', dir: 1 },
    ])
    const flipped = nextColSort(two, 'today', true)
    expect(flipped).toEqual([
      { key: 'today', dir: 1 },
      { key: 'health', dir: 1 },
    ])
    expect(nextColSort(flipped, 'today', true)).toEqual([
      { key: 'health', dir: 1 },
    ])
    expect(nextColSort(two, 'health', false)).toEqual([
      { key: 'health', dir: 1 },
    ])
  })

  it('前一列相同再比后一列，没有读数的行排在最后', () => {
    const slot = (id: string, today_requests: number, inflight?: number) =>
      ({
        id,
        name: id,
        platform: 'anthropic',
        has_token: true,
        availability_state: 'available',
        today_requests,
        inflight,
        utilization_5h: inflight == null ? undefined : inflight / 10,
      }) as Vm
    const html = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmTable
          vms={[
            slot('a', 5),
            slot('b', 5, 2),
            slot('c', 9, 1),
            slot('d', 5, 4),
          ]}
          initialSort={[
            { key: 'today', dir: -1 },
            { key: '5h', dir: 1 },
            { key: 'gone', dir: 1 },
          ]}
        />
      </QueryClientProvider>
    )
    expect([...html.matchAll(/展开 ([a-d]) 明细/g)].map((m) => m[1])).toEqual([
      'c',
      'b',
      'd',
      'a',
    ])
    expect(html.match(/aria-sort=/g)).toHaveLength(1)
  })
})
