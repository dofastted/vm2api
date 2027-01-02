import { type ComponentProps, type ReactNode } from 'react'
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
import { PanelCapabilitiesContext } from '@/features/auth/capabilities'
import { MobileVmRows } from '@/features/mobile/vm-rows'
import { restrictionTitle } from './clear-restriction'
import { Field } from './detail-section-primitives'
import { geminiSlot } from './gemini-slot'
import { OpenAiDegradationBadge } from './openai-degradation-badge'
import { DEGRADATION_LABEL } from './openai-degradation-state'
import { degradationTooltip } from './openai-degradation-tooltip'
import { VmBriefList } from './vm-brief-list'
import { groupSlots } from './vm-brief-model'
import { VmDrawerBody, VmDrawerHead } from './vm-drawer'
import {
  formatGeminiGeoChip,
  nextColSort,
  SlotExtra,
  VmTable,
} from './vm-list-table'
import { VmNameField } from './vm-name-field'
import { canReclaimVm } from './vm-owner'
import { VmKpiBand, VmPlatformTabs, VmPosture } from './vm-posture'
import { vmListState, vmWindows, zoneOf } from './vm-rack-model'
import { VmSchedulingBlock, VmSchedulingEditor } from './vm-scheduling'
import { draftOf, fmtQuota, patchOf } from './vm-scheduling-model'
import { filterVms, sortVms } from './vm-table'
import {
  buildVmTableGridTemplate,
  clampDataColWidth,
  clampFirstColWidth,
  COL_HIDDEN_STORAGE_KEY,
  COL_ORDER_STORAGE_KEY,
  DATA_COL_MAX_WIDTH,
  DATA_COL_MIN_WIDTH,
  DATA_COL_WIDTHS_STORAGE_KEY,
  DEFAULT_COL_ORDER,
  defaultColOrder,
  FIRST_COL_MAX_WIDTH,
  FIRST_COL_MIN_WIDTH,
  FIRST_COL_STORAGE_KEY,
  isDefaultColOrder,
  moveCol,
  nextDataColWidthForKey,
  nextFirstColWidthForKey,
  OPTIONAL_COLS,
  readColOrder,
  readDataColWidths,
  readFirstColWidth,
  readHiddenCols,
  sanitizeColOrder,
  scopedColStorage,
  useTableColumns,
  writeColOrder,
  writeDataColWidths,
  writeFirstColWidth,
  writeHiddenCols,
} from './vm-table-columns'
import { VmTree } from './vm-tree'
import { buildTree, parseTreePrefs } from './vm-tree-model'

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
const perms = vi.hoisted(() => ({ admin: false }))
vi.mock('./vm-perms', () => ({ useVmPerms: () => perms }))
vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: ReactNode }) => <a>{children}</a>,
}))
vi.mock('@/components/ui/dialog', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/components/ui/dialog')>()),
  DialogContent: ({ children }: { children: ReactNode }) => <>{children}</>,
}))

const noop = () => undefined

function html(node: ReactNode): string {
  return renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>{node}</QueryClientProvider>
  )
}

/** 只留看得见的文字，`title` 之类的属性不算。 */
const textOf = (markup: string) => markup.replace(/<[^>]*>/g, ' ')

type TableProps = ComponentProps<typeof VmTable>

/** 详细运维的表格；列偏好和页面一样从 localStorage 读。 */
function Table({ vms, ...rest }: Partial<TableProps> & { vms: Vm[] }) {
  const columns = useTableColumns(rest.scope ?? 'all')
  return (
    <VmTable
      vms={vms}
      columns={columns}
      sort={[]}
      onSortChange={noop}
      onPageChange={noop}
      onOpen={noop}
      {...rest}
    />
  )
}

/** 简明巡检的列表。 */
function Brief({
  vms,
  ...rest
}: Partial<ComponentProps<typeof VmBriefList>> & { vms: Vm[] }) {
  return (
    <VmBriefList
      groups={groupSlots(vms, false)}
      showSlotCode
      openId={null}
      onOpen={noop}
      {...rest}
    />
  )
}

/** 抽屉的头部和正文，不含弹层外壳。 */
function Drawer({ vm, now = Date.now() }: { vm: Vm; now?: number }) {
  return (
    <>
      <VmDrawerHead vm={vm} now={now} onOpen={noop} />
      <VmDrawerBody vm={vm} now={now} />
    </>
  )
}

function render(over: Partial<Vm> = {}, props: Partial<TableProps> = {}) {
  return html(
    <Table
      vms={[{ id: 'vm-01', email: 'account@example.com', ...over }]}
      {...props}
    />
  )
}

/** 默认不显示的列也打开。 */
const ALL_COLS = {
  [COL_HIDDEN_STORAGE_KEY]: JSON.stringify(OPTIONAL_COLS.map((id) => `+${id}`)),
}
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

/** 某一行里某一列的内容；`id` 是首列，`ops` 是操作列。 */
function cellOf(markup: string, col: string, vmId = 'vm-01'): string {
  const row = markup.split(`data-vm-row="${vmId}"`)[1]
  if (!row) throw new Error(`没有 ${vmId} 这一行`)
  const cells = row.split('<div role="cell" ').slice(1)
  const hit = cells.find(
    (cell) =>
      cell.startsWith(`data-col-id="${col}"`) ||
      cell.startsWith(`class="${col}"`)
  )
  if (!hit) throw new Error(`没有 ${col} 这一列`)
  return hit
}

const headersOf = (markup: string) =>
  [...markup.matchAll(/role="columnheader" data-col-id="([^"]+)"/g)].map(
    (m) => m[1]
  )

describe('Codex 积分和重置券快照', () => {
  const weekly: Vm = {
    id: 'vm-01',
    platform: 'openai',
    has_token: true,
    codex_usage: { windows: [{ id: '7d', label: '7d', used_percent: 30 }] },
  }
  const tree = (vm: Vm, detail: boolean) => (
    <VmTree
      tree={buildTree([vm], parseTreePrefs(null), false)}
      groupBy='node'
      detail={detail}
      showSlotCode
      collapsed={[]}
      openId={null}
      onOpen={noop}
      onCollapse={noop}
      onMove={noop}
    />
  )

  it.each([
    ['简洁方格', (vm: Vm) => tree(vm, false)],
    ['详细方格', (vm: Vm) => tree(vm, true)],
    ['简洁列表', (vm: Vm) => <Brief vms={[vm]} />],
    [
      '手机列表',
      (vm: Vm) => (
        <MobileVmRows vms={[vm]} showCode openId={null} onOpen={noop} />
      ),
    ],
    ['详细表格', (vm: Vm) => <Table scope='gpt' vms={[vm]} />],
  ] as const)(
    '%s 在仅周额度时也只读展示上次余额、查询时间和零张券',
    (_, view) => {
      const markup = html(
        view({
          ...weekly,
          codex_credits: {
            balance: '1250.50',
            has_credits: true,
            fetched_at: Date.now() - 12 * 60_000,
          },
          reset_credits: { available_count: 0 },
        })
      )
      const text = textOf(markup)
      expect(text).toContain('70%')
      expect(text).toContain('1,250.50 积分')
      expect(text).toContain('待刷新')
      expect(text).toContain('12 分钟前')
      expect(text).toContain('0 张')
      expect(text).not.toMatch(/使用重置券|刷新额度和积分/)
    }
  )

  it('两项分别区分零和未查询，过期零余额不冒充实时读数', () => {
    const zero = render({
      ...weekly,
      codex_credits: {
        balance: 0,
        has_credits: false,
        fetched_at: Date.now() - 11 * 60_000,
      },
      reset_credits: {},
    })
    expect(textOf(cellOf(zero, 'credits'))).toMatch(/0 积分.*待刷新/)
    expect(textOf(cellOf(zero, 'resetCredits'))).toContain('未查询')
    const vouchers = html(
      <Brief vms={[{ ...weekly, reset_credits: { available_count: 2 } }]} />
    )
    expect(textOf(vouchers)).toMatch(/积分\s+未查询.*重置券\s+2 张/)
    const unknown = html(tree(weekly, false))
    expect(textOf(unknown)).toMatch(/积分\s+未查询.*重置券\s+未查询/)
    const partial = render({ ...weekly, codex_credits: {} })
    expect(textOf(cellOf(partial, 'credits'))).toContain('未查询')
    const fresh = render({
      ...weekly,
      codex_credits: { balance: '0', fetched_at: Date.now() - 60_000 },
    })
    expect(textOf(cellOf(fresh, 'credits'))).toMatch(/0 积分.*1 分钟前/)
    expect(textOf(cellOf(fresh, 'credits'))).not.toContain('待刷新')
  })

  it('混合表按数值排序，缺值在后，非 Codex 显示横线，列设置可以单独隐藏', () => {
    const vms: Vm[] = [
      { id: 'other', platform: 'anthropic', has_token: true },
      {
        ...weekly,
        id: 'a',
        codex_credits: { balance: '9' },
        reset_credits: { available_count: 10 },
      },
      {
        ...weekly,
        id: 'b',
        codex_credits: { balance: '180' },
        reset_credits: { available_count: 0 },
      },
    ]
    const sorted = (key: string) =>
      html(<Table vms={vms} sort={[{ key, dir: -1 }]} />)
    const credits = sorted('credits')
    expect(textOf(credits)).toContain('Codex 积分')
    expect(textOf(credits)).toContain('可用重置券')
    const ids = (markup: string) =>
      [...markup.matchAll(/data-vm-row="([^"]+)"/g)].map((m) => m[1])
    expect(ids(credits)).toEqual(['b', 'a', 'other'])
    expect(ids(sorted('resetCredits'))).toEqual(['a', 'b', 'other'])
    for (const id of ['credits', 'resetCredits']) {
      expect(textOf(`<div ${cellOf(credits, id, 'other')}`).trim()).toBe('—')
      expect(headersOf(render({}, { scope: 'claude' }))).not.toContain(id)
      expect(headersOf(render({}, { scope: 'gemini' }))).not.toContain(id)
    }
    const hidden = withStorage(
      { [COL_HIDDEN_STORAGE_KEY]: '["credits"]' },
      () => render(weekly, { scope: 'gpt' })
    )
    expect(headersOf(hidden)).not.toContain('credits')
    expect(headersOf(hidden)).toContain('resetCredits')
  })
})

describe('顶部态势', () => {
  it('names the Shanghai-calendar spend as Beijing time and counts a shared account once', () => {
    const vms: Vm[] = [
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
    ]
    const posture = html(
      <VmPosture
        vms={vms}
        kind='all'
        filter='all'
        showGoogle
        onFilter={noop}
        onPlatform={noop}
      />
    )
    expect(posture).toMatch(
      /title="北京时间">今日费用<\/span><span [^>]*title="全周期总消耗[^"]*">全周期 \$18\.75<\/span><b>\$1\.25<\/b>/
    )
    expect(posture).not.toContain('$37.50')
    expect(posture).not.toContain('$4.50')
    expect(
      html(<VmKpiBand vms={vms} kind='all' filter='all' onFilter={noop} />)
    ).toContain('$1.25')

    const slots = [397.4, 832.15, 422.19, 322.06].map((today_cost, i) => ({
      id: `vm-${28 + i}`,
      platform: 'openai',
      org_uuid: 'shared-business',
      today_cost,
    }))
    expect(
      html(<VmKpiBand vms={slots} kind='all' filter='all' onFilter={noop} />)
    ).toContain('$1,973.80')
  })

  const mixed: Vm[] = [
    {
      id: 'vm-ok',
      has_token: true,
      availability_state: 'available',
      restricted: false,
    },
    {
      id: 'vm-res',
      has_token: true,
      availability_state: 'available',
      restricted: true,
      restrict_reasons: ['rate_limited_429'],
    },
    {
      id: 'vm-off',
      platform: 'openai',
      has_token: true,
      availability_state: 'unavailable',
      schedule_state: 'off',
      schedule_manual: true,
      schedulable: false,
    },
  ]

  it('按正常、受限、不可用计数，手动关闭的不算要处理', () => {
    const posture = html(
      <VmPosture
        vms={mixed}
        kind='all'
        filter='all'
        showGoogle={false}
        onFilter={noop}
        onPlatform={noop}
      />
    )
    expect(textOf(posture).replace(/\s+/g, '')).toContain(
      '3台槽位，1台正常，1台受限，1台不可用。'
    )
    expect(posture).toContain('1 台等待恢复')
    expect(posture).not.toContain('需人工处理')
    expect(posture).not.toContain('Google')
    const calm = html(
      <VmPosture
        vms={[mixed[0], mixed[2]]}
        kind='all'
        filter='all'
        showGoogle
        onFilter={noop}
        onPlatform={noop}
      />
    )
    expect(calm).toContain('没有需要处理的槽位')
    expect(calm).toContain('Google')
  })

  it('平台分段带各自的构成，Google 只给管理员', () => {
    const tabs = (showGoogle: boolean) =>
      html(
        <VmPlatformTabs
          vms={mixed}
          kind='gpt'
          showGoogle={showGoogle}
          onChange={noop}
        />
      )
    const admin = tabs(true)
    expect(
      [...admin.matchAll(/data-vm-platform="(\w+)"/g)].map((m) => m[1])
    ).toEqual(['all', 'claude', 'gpt', 'gemini'])
    expect(admin).toContain(
      'aria-label="Anthropic，2 台，1 台正常，1 台受限，0 台不可用"'
    )
    expect(admin).toMatch(/data-vm-platform="gpt" aria-pressed="true"/)
    expect(admin.match(/aria-pressed="true"/g)).toHaveLength(1)
    expect(tabs(false)).not.toContain('Google')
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

  it('keeps resized tracks attached to ids when reordered and drops the tracks of hidden columns', () => {
    const order = ['exit', 'health', '5h', 'today', 'spend']
    const widths = { exit: 112, today: 222, spend: 333, account: 111 }
    expect(buildVmTableGridTemplate(false, null, widths, order)).toBe(
      'minmax(240px,max-content) 112px minmax(178px,auto) minmax(130px,auto) 222px 333px 76px'
    )
    const moved = moveCol(order, 'spend', 'exit', 'before')
    expect(buildVmTableGridTemplate(true, 320, widths, moved)).toBe(
      '40px 320px 333px 112px minmax(178px,auto) minmax(130px,auto) 222px 76px'
    )
    const hidden = moved.filter((id) => id !== 'exit')
    expect(buildVmTableGridTemplate(false, 320, widths, hidden)).not.toContain(
      '112px'
    )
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
    const markup = withStorage(
      { ...ALL_COLS, [COL_ORDER_STORAGE_KEY]: JSON.stringify(order) },
      () => render({ total_cost: 987, today_requests: 123 })
    )
    const row = markup.split('data-vm-row="vm-01"')[1]
    expect(headersOf(markup)).toEqual(order)
    expect(
      [...row.matchAll(/role="cell" data-col-id="([^"]+)"/g)].map((m) => m[1])
    ).toEqual(order)
    expect(cellOf(markup, 'spend')).toContain('$987.00')
    expect(cellOf(markup, 'today')).toContain('>123<')
    for (const id of ['first', ...order]) {
      expect(markup).toContain(`data-col-resizer="${id}" draggable="false"`)
    }
    expect(
      markup.match(/aria-keyshortcuts="Alt\+ArrowLeft Alt\+ArrowRight"/g)
    ).toHaveLength(order.length)
    for (const raw of ['{bad', '{}', 'null', '"total"']) {
      expect(
        headersOf(
          withStorage({ ...ALL_COLS, [COL_ORDER_STORAGE_KEY]: raw }, () =>
            render()
          )
        )
      ).toEqual(defaultColOrder('all'))
    }
  })

  it('默认收起四列，平台专属列的表头跟着平台走', () => {
    for (const scope of ['all', 'claude', 'gpt', 'gemini']) {
      expect(headersOf(render({}, { scope }))).toEqual(
        defaultColOrder(scope).filter((id) => !OPTIONAL_COLS.includes(id))
      )
    }
    // OpenAI 的警告都在「模型降级」列，紧跟调度列，不用横向滚动。
    expect(headersOf(render({}, { scope: 'gpt' })).slice(0, 4)).toEqual([
      'sched',
      'fable',
      '5h',
      '7d',
    ])
    expect(headersOf(render({}, { scope: 'claude' })).slice(0, 4)).toEqual([
      'sched',
      '5h',
      '7d',
      'health',
    ])
    const label = (scope: string) =>
      render({}, { scope }).match(
        /data-col-id="fable"[^>]*><button[^>]*>([^<]+)</
      )?.[1]
    expect(['all', 'claude', 'gpt', 'gemini'].map(label)).toEqual([
      'Fable / 降级 / 模型',
      'Fable 剩余',
      '模型降级',
      '模型系列剩余',
    ])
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
    'keeps %s priority consistent across list, detail and editor',
    (platform) => {
      const vm: Vm = {
        id: 'vm-01',
        platform,
        schedule_level: 8,
        schedule_level_mode: 'manual',
        schedule_level_manual: 8,
        weight: 42,
      }
      const list = render(vm)
      expect(list).toContain('>调度 · 优先级<div role="separator"')
      expect(cellOf(list, 'sched')).toContain(
        `<b>P${vm.schedule_level}</b> <small>手动</small>`
      )
      expect(list).not.toMatch(/等级|权重/)

      const detail = renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <VmSchedulingBlock vm={vm} />
        </QueryClientProvider>
      )
      expect(detail).toContain('>调度优先级</span>')
      expect(detail).toContain(`>${vm.schedule_level} · 手动</span>`)

      const editor = renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <VmSchedulingEditor vm={vm} />
        </QueryClientProvider>
      )
      const priority = 'role="radiogroup" aria-label="调度优先级"'
      expect(editor).toContain(priority)
      expect(editor).toMatch(/role="radio" aria-checked="true"[^>]*>8</)
      const draft = draftOf(vm)
      draft.level = 10
      draft.weight = { own: true, value: 17 }
      expect(patchOf(vm, draft)).toEqual({ schedule_level: 10, weight: 17 })
      if (platform === 'openai') {
        const degradedManual: Vm = {
          id: 'vm-01',
          platform: 'openai',
          schedule_level: 1,
          schedule_level_mode: 'fixed',
          schedule_level_manual: 10,
          weight: 42,
        }
        const degradedList = render(degradedManual)
        expect(cellOf(degradedList, 'sched')).toContain(
          '已设 P10，降智期间按 1'
        )
        const degradedDetail = renderToStaticMarkup(
          <QueryClientProvider client={new QueryClient()}>
            <VmSchedulingBlock vm={degradedManual} />
          </QueryClientProvider>
        )
        expect(degradedDetail).toContain('已设 P10，降智期间按 1')
        const degradedEditor = renderToStaticMarkup(
          <QueryClientProvider client={new QueryClient()}>
            <VmSchedulingEditor vm={degradedManual} />
          </QueryClientProvider>
        )
        expect(degradedEditor).toContain(priority)
        expect(degradedEditor).toContain('已设 P10，降智期间按 1')
        expect(degradedEditor).toMatch(
          /role="radio" aria-checked="true"[^>]*>10</
        )
        const d = draftOf(degradedManual)
        expect(d.level).toBe(10)
        d.level = 'auto'
        expect(patchOf(degradedManual, d)).toEqual({ schedule_level: null })
      }
      const limits = renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <VmSchedulingEditor
            vm={{
              ...vm,
              max_primary_sessions: 100,
              max_primary_sessions_override: true,
            }}
          />
        </QueryClientProvider>
      )
      if (platform === 'openai') {
        const input = limits.match(/<input[^>]*aria-label="主会话上限"[^>]*>/)
        expect(input?.[0]).toContain('max="256"')
        expect(input?.[0]).toContain('value="100"')
      } else {
        expect(limits).toMatch(/<select[^>]*aria-label="主会话上限"/)
        expect(limits).not.toContain('<option value="21">')
      }
    }
  )

  it('does not substitute legacy weight when priority is missing', () => {
    expect(render({ weight: 4 })).toMatch(/>P—</)
  })
})

describe('VM row interaction and health', () => {
  it('抽屉里写明 Gemini 的额度状态', () => {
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
      // 只写在 title 里的，触屏上看不到，也读不出来。
      expect(textOf(html(<Drawer vm={vm} />))).toContain(label)
    }
  })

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
    expect(editor).toContain('只有正在执行的会话占位，结束后立即释放')
    expect(editor).toContain('跟随 · 6')
    expect(editor).toMatch(/<select[^>]*aria-label="每个主会话的子代理上限"/)
    expect(editor).toContain('<option value="20">20</option>')
  })
  it('names the slot with a real button and keeps the row itself out of the tab order', () => {
    const row = render().split('data-vm-row="vm-01"')[1]
    expect(row).toContain('<button type="button" data-vm-open="vm-01"')
    expect(row).not.toContain('role="button"')
    expect(row).not.toContain('aria-expanded')
  })

  it('shows request success rate and never infers health without requests', () => {
    const buckets = Array.from({ length: 48 }, (_, i): [number, number] =>
      i === 47 ? [99, 1] : [0, 0]
    )
    const health = cellOf(render({ health_24h: buckets }), 'health')
    expect(health).toContain('title="近 24h 成功 99 / 总数 100">99.0%</b>')
    expect(render({ health_24h: null })).toContain('24h 无请求')
    expect(render({ health_24h: null })).not.toContain('主机内存紧张')
  })
})

const testedGemini = {
  account_health: {
    status: 'available',
    last_test: {
      model: 'gemini-2.5-pro',
      observed_at_ms: Date.parse('2026-11-24T02:00:05Z'),
      http_status: 200,
    },
  },
  availability_state: 'available',
  schedulable: true,
  schedule_state: 'on',
} as const

const unavailableGemini = {
  availability_state: 'unavailable',
  schedulable: false,
  schedule_state: 'unschedulable',
} as const

describe('VM account column kernel label', () => {
  it('shares the VM table and list with a host Gemini account without VM controls or fake readiness', () => {
    const gemini = geminiSlot({
      id: 'gemini-fixture',
      ...unavailableGemini,
      account_health: { status: 'initializing', reason: 'model_test_pending' },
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
    const table = html(<Table vms={[openai, gemini]} />)
    expect(table).toContain('aria-label="openai"')
    expect(table).toContain('data-vm-table')
    expect(cellOf(table, 'fable', gemini.id)).toContain('模型待拉取')
    const list = html(<Brief vms={[gemini]} />)
    for (const view of [table, list]) {
      expect(view).toContain('Gemini account')
      expect(view).toContain('尚未拉取模型，不能调度')
      expect(view).not.toContain('CRAGAnti')
      expect(view).not.toContain('运行就绪')
      expect(view).not.toContain('不适用')
    }
    expect(table).toContain('px-011f7746')
    expect(cellOf(table, 'sched', gemini.id)).toContain('role="switch"')
    // 眼下该做的是拉模型，不给一个打不开的调度开关。
    expect(list).toContain('data-slot-action="detail"')
    expect(list).toContain('去拉取模型')

    const drawer = textOf(html(<Drawer vm={gemini} />))
    expect(drawer).toContain('已完成官方 Google 授权')
    expect(drawer).toContain('尚未拉取模型')
    expect(drawer).toContain('px-011f7746')
  })

  it('shows a disabled Gemini slot without a proxy as unbound', () => {
    const vm = geminiSlot({
      ...unavailableGemini,
      id: 'gemini-unbound',
      name: 'Gemini unbound',
      auth_state: 'disabled',
      schedule_state: 'off',
      operator_disabled: true,
      auth_method: 'oauth',
      runtime_ready: false,
      billing_ready: false,
      kernel_version: null,
      created_at: null,
      updated_at: null,
      models: [],
      account: null,
      proxy_id: null,
      proxy_ready: false,
    })
    expect(vm.proxy).toBeUndefined()
    expect(vm.proxy_configured).toBe(false)
    const exit = cellOf(html(<Table vms={[vm]} />), 'exit', vm.id)
    expect(exit).toContain('未绑定')
    expect(exit).not.toContain('直连')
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
    const chip = (vm: Vm) => cellOf(html(<Table vms={[vm]} />), 'exit', vm.id)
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

  it('hides stale eligibility after a newer verified run', () => {
    const verified = geminiSlot({
      id: 'verified-gemini',
      ...testedGemini,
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
      last_inference: null,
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
    const drawer = html(<Drawer vm={verified} />)
    expect(drawer).toContain('最近连通测试通过')
    for (const view of [
      drawer,
      html(<Table vms={[verified]} />),
      html(<Brief vms={[verified]} />),
    ]) {
      expect(view).not.toContain('VALIDATION_REQUIRED')
    }
  })

  it('admits only a successful Gemini model test and displays its persisted result', () => {
    const candidate: NonNullable<Vm['gemini']> = {
      ...unavailableGemini,
      account_health: { status: 'initializing', reason: 'model_test_pending' },
      id: 'pending-gemini',
      name: 'Pending Gemini',
      proxy_id: 'px-011f7746',
      auth_state: 'authorized',
      auth_method: 'oauth',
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
    const cancelled = geminiSlot({
      ...candidate,
      id: 'cancelled-gemini',
      last_inference: {
        state: 'cancelled',
        model: candidate.models[0],
        started_at: '2026-11-22T09:00:00Z',
        finished_at: '2026-11-22T09:00:05Z',
        error_code: null,
      },
    })
    const failed = geminiSlot({
      ...candidate,
      id: 'failed-gemini',
      restricted: true,
      account_health: {
        status: 'restricted',
        reason: 'gemini_location_unsupported',
        last_test: {
          ...testedGemini.account_health.last_test,
          http_status: 403,
          reason: 'gemini_location_unsupported',
        },
      },
    })
    const verified = geminiSlot({
      ...candidate,
      ...testedGemini,
      id: 'verified-gemini',
    })
    const vms = [pending, cancelled, failed, verified]
    expect(vms.map(zoneOf)).toEqual([
      'unavailable',
      'unavailable',
      'unavailable',
      'available',
    ])
    expect(filterVms(vms, '', 'available', 'gemini')).toEqual([verified])
    expect(filterVms(vms, '', 'unavailable', 'gemini')).toEqual([
      pending,
      cancelled,
      failed,
    ])

    const table = html(<Table vms={vms} />)
    expect(table.match(/role="switch"/g)).toHaveLength(vms.length)
    expect(table).not.toContain('无效凭证')

    const drawer = (vm: Vm) => textOf(html(<Drawer vm={vm} />))
    expect(drawer(pending)).toContain('尚无测试或推理记录')
    expect(drawer(cancelled)).toContain('尚无测试或推理记录')
    expect(drawer(verified)).toContain('最近连通测试通过')
    expect(drawer(failed)).toContain('最近连通测试失败')
    expect(drawer(failed)).toContain('Google 403：地区不受支持或账号受限')
    for (const vm of vms) {
      expect(drawer(vm)).toContain('已完成官方 Google 授权')
      expect(drawer(vm)).toContain('已发现 1 个模型')
    }
    expect(drawer(verified)).toContain('gemini-2.5-pro')

    const kpi = textOf(
      html(<VmKpiBand vms={vms} kind='gemini' filter='all' onFilter={noop} />)
    )
    expect(kpi).toMatch(/正常\s+1/)
    expect(kpi).toMatch(/受限\s+0/)
    expect(kpi).toMatch(/不可用\s+3/)
  })

  const kernel = (over: Partial<Vm>) =>
    cellOf(
      withStorage(ALL_COLS, () => render(over)),
      'account'
    )

  it.each(['wrap', 'cc'] as const)(
    'names %s as the default kernel',
    (dataplane) => {
      expect(kernel({ resolved_dataplane: dataplane })).toContain('默认内核')
    }
  )

  it.each(['legacy', 'v2'] as const)('names CRAG %s as crag', (version) => {
    const cell = kernel({
      resolved_dataplane: 'crag',
      resolved_crag_kernel_version: version,
    })
    expect(cell).toContain('crag')
    expect(cell).not.toContain('默认内核')
  })

  it('uses the resolved route instead of the configured override', () => {
    expect(kernel({ dataplane: 'wrap', resolved_dataplane: 'crag' })).toContain(
      'crag'
    )
    expect(kernel({ dataplane: 'crag', resolved_dataplane: 'wrap' })).toContain(
      '默认内核'
    )
  })

  it('supports older responses without a resolved route', () => {
    expect(kernel({ dataplane: 'crag' })).toContain('crag')
    expect(kernel({})).toContain('默认内核')
  })

  it('shows the platform mark, stable VM number, email and enrollment independently of the auth scheme', () => {
    const vm: Partial<Vm> = {
      has_token: true,
      auth_scheme: 'authorization_bearer',
      subscription_type: 'max',
      runtime_type: 'kvm',
      node_name: '测试集群',
    }
    // 节点名只对能看节点的账号显示（revealNode），这里按管理员渲染。
    const markup = withStorage(ALL_COLS, () =>
      html(
        <PanelCapabilitiesContext.Provider
          value={{ readOnly: false, revealNode: true, canExport: true }}
        >
          <Table vms={[{ id: 'vm-01', email: 'account@example.com', ...vm }]} />
        </PanelCapabilitiesContext.Provider>
      )
    )
    const identity = cellOf(markup, 'id')
    expect(identity).toContain('aria-label="anthropic"')
    // 完整邮箱优先，不截成 5...@5；槽位编号另有徽章。
    expect(identity).toContain('>account@example.com</button>')
    expect(identity).toContain('data-slot-code="vm-01"')
    expect(identity).toContain('Max')
    // Claude 的 OAuth 授权实际按 Console 形式调用，界面写 Console。
    expect(identity).toContain('>Console</span>')
    expect(identity).not.toContain('OAuth')
    const instance = cellOf(markup, 'account')
    expect(instance).toContain('kvm')
    expect(instance).toContain('测试集群')
    expect(markup).not.toContain('订阅 未知')
    expect(markup).not.toContain('01·account')

    const enrollment = (oauth_registration: 'oauth' | 'console') =>
      cellOf(
        render({ ...vm, credential_mode: 'setup-token', oauth_registration }),
        'id'
      )
    for (const registration of ['oauth', 'console'] as const) {
      expect(enrollment(registration)).toContain('>Console</span>')
      expect(enrollment(registration)).not.toContain('OAuth')
    }
    expect(textOf(html(<Drawer vm={{ id: 'vm-01', ...vm }} />))).not.toContain(
      'OAuth'
    )
    const openai = withStorage(ALL_COLS, () =>
      render({ platform: 'openai', has_token: true })
    )
    expect(openai).toContain('aria-label="openai"')
    expect(cellOf(openai, 'account')).toContain('>local</span>')
  })
})

describe('VM list summary', () => {
  it('shows lifetime cost per row and counts a shared account once in the total', () => {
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
      billing_restarted: true,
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
    const table = html(<Table vms={vms} sort={[{ key: 'spend', dir: 1 }]} />)
    expect(table.indexOf('data-vm-row="slot-c"')).toBeLessThan(
      table.indexOf('data-vm-row="slot-a"')
    )
    expect(cellOf(table, 'spend', 'slot-a')).toContain('$21.50')
    expect(cellOf(table, 'spend', 'slot-a')).toContain(
      '同账号同租户全生命周期累计'
    )
    expect(cellOf(table, 'spend', 'slot-c')).toContain('$4.25')
    expect(cellOf(table, 'spend', 'slot-c')).toContain('凭证全生命周期统计')
    expect(cellOf(table, '7d', 'slot-a')).toContain('>58%<')
    expect(table).not.toContain('$7.25')
    expect(
      html(
        <VmPosture
          vms={vms}
          kind='claude'
          filter='all'
          showGoogle
          onFilter={noop}
          onPlatform={noop}
        />
      )
    ).toContain('$25.75')
  })

  it('renders the KPI band and keeps the restricted reason next to a slot that still counts as available', () => {
    const buckets = Array.from({ length: 48 }, (_, i): [number, number] =>
      i === 47 ? [9, 1] : [0, 0]
    )
    const kpi = textOf(
      html(
        <VmKpiBand
          vms={[
            {
              id: 'vm-01',
              health_24h: buckets,
              seats_used: 1,
              seats_max: 4,
              inflight: 1,
              queue_depth: 2,
            },
          ]}
          kind='claude'
          filter='all'
          onFilter={noop}
        />
      )
    ).replace(/\s+/g, ' ')
    expect(kpi).toContain('24h 请求 10 90.0%')
    expect(kpi).toContain('占位 1 / 4')
    expect(kpi).toContain('请求中 1')
    expect(kpi).toContain('槽内排队 2')
    expect(kpi).toContain('Fable 平均剩余')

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
    for (const view of [
      html(<Brief vms={[restrictedSlot]} />),
      html(<Table vms={[restrictedSlot]} />),
    ]) {
      expect(view).toMatch(/data-state="restricted"[^>]*>429 限流</)
    }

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

  it('Codex 的请求中取在途请求，不拿保留的会话充数', () => {
    const cell = (fields: Partial<Vm>) =>
      cellOf(
        render({
          platform: 'openai',
          has_token: true,
          session_active: 3,
          session_max: 8,
          ...fields,
        }),
        'inflight'
      )
    expect(cell({ inflight: 1, max_concurrency: 4 })).toMatch(
      /title="当前执行中请求 1\/4">1\/4</
    )
    expect(cell({ inflight: 0, max_concurrency: 1 })).toContain('请求 0/1')
    expect(cell({ inflight: 2 })).toContain('请求 2/不限')
    expect(cell({ inflight: 3, max_concurrency: 2 })).toMatch(
      /请求 3\/2">3\/2</
    )
    expect(
      cell({
        inflight: 2,
        max_concurrency: 2,
        sticky_overflow: 3,
        sticky_overflow_usable: 0,
        sticky_overflow_limit: 'kernel_capacity',
      })
    ).toContain('请求 2/2；老会话可超出 0/3，本机内核放不下')
    expect(
      cell({
        inflight: 5,
        max_concurrency: 8,
        effective_max_concurrency: 5,
        sticky_overflow: 3,
        sticky_overflow_usable: 0,
        sticky_overflow_limit: 'kernel_not_reloaded',
      })
    ).toContain(
      '请求 5/5；设置为 8，运行中的内核现在最多 5；老会话可超出 0/3，内核重载后生效'
    )
    const google = geminiSlot({
      id: 'gem-1',
      name: 'gem-1',
      auth_state: 'authorized',
      auth_method: 'oauth',
      models: [],
      inflight: 2,
      max_concurrency: 4,
      effective_max_concurrency: 2,
      sticky_overflow: 1,
      sticky_overflow_usable: 0,
      sticky_overflow_limit: 'kernel_not_reloaded',
    } as unknown as Parameters<typeof geminiSlot>[0])
    expect(html(<Table vms={[google]} />)).toContain(
      '请求 2/2；设置为 4，运行中的内核现在最多 2；老会话可超出 0/1，宿主未更新或上限未应用'
    )
  })
})

describe('Gemini VM page full UI alignment', () => {
  it('renders Gemini OAuth quota windows, health, seats, cost ledger, posture, drawer, and sorting', () => {
    const buckets = Array.from({ length: 48 }, (_, i): [number, number] =>
      i === 47 ? [19, 1] : [0, 0]
    )
    const gemini = geminiSlot({
      id: 'gem-pro-1',
      ...testedGemini,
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
    expect(vmWindows(gemini).map((w) => [w.key, w.pct])).toEqual([
      ['5h', 75],
      ['7d', 40],
    ])
    expect(gemini.seats_used).toBe(1)
    expect(gemini.seats_max).toBe(10)

    // 1. 表格每一列都有数，不写「不适用」；额度写剩余
    const table = html(<Table vms={[gemini]} />)
    const cell = (col: string) => cellOf(table, col, gemini.id)
    expect(cell('health')).toContain('>95.0%</b>')
    expect(cell('fable')).toContain('可用 1/2 模型')
    expect(cell('seats')).toContain('1/10')
    expect(cell('spend')).toContain('$28.90')
    expect(cell('id')).toContain('Pro')
    expect(cell('id')).toContain('>gem@example.com</button>')
    expect(table).not.toContain('不适用')
    expect(table).not.toContain('CRAGAnti')
    expect(table).not.toContain('普通槽')
    expect(table).not.toContain('$12.34')

    // 2. 简明巡检的一行：额度、成功率、今日费用、在途
    const row = html(<Brief vms={[gemini]} />)
    expect(row).toContain('>95.0%</b>')
    expect(row).toContain('>$3.45</b>')
    expect(row).toContain('在途')
    expect(row).toContain('>1/10</span>')

    // 3. 顶部汇总把 Gemini 的费用和成功率算进去
    const posture = html(
      <VmPosture
        vms={[gemini]}
        kind='gemini'
        filter='all'
        showGoogle
        onFilter={noop}
        onPlatform={noop}
      />
    )
    expect(posture).toContain('$3.45')
    expect(posture).toContain('95.0%')
    expect(posture).toContain('有读数 <b>1</b>')
    expect(posture).not.toContain('普通槽')

    // 4. 抽屉列出多组共享额度、成本和窗口剩余
    const now = Date.parse('2030-01-01T02:00:00Z')
    const drawer = html(<Drawer vm={gemini} now={now} />)
    for (const label of [
      '请求健康',
      '额度窗口',
      '共享额度分组明细',
      'Claude / 3P',
      'Gemini Argon',
      '成本',
      '$1.25',
      '$3.45',
      '$12.34',
      '$28.90',
    ]) {
      expect(drawer).toContain(label)
    }
    expect(textOf(drawer)).toMatch(/5H 剩余\s+25%/)
    expect(textOf(drawer)).toMatch(/7D 剩余\s+60%/)

    // 5. SlotIdentity identifies Gemini instead of Claude; email-first with custom name in tooltip
    const identity = html(<SlotIdentity vm={gemini} compact />)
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
      const badge = `data-slot-code="${slot.slot_code}"`
      const views = (showSlotCode: boolean) => [
        html(<Table vms={[slot]} showSlotCode={showSlotCode} />),
        html(<Brief vms={[slot]} showSlotCode={showSlotCode} />),
      ]
      for (const view of views(true)) {
        expect(view).toContain(`>${sampleEmail}</button>`)
        expect(view).toContain(badge)
      }
      for (const view of views(false)) {
        expect(view).toContain(`>${sampleEmail}</button>`)
        expect(view).not.toContain(badge)
      }
      // SlotIdentity 邮箱优先，自定义名和编号放悬停 title
      const slotIdentity = html(<SlotIdentity vm={slot} compact showSlotCode />)
      expect(slotIdentity).toContain(`>${sampleEmail}</span>`)
      expect(slotIdentity).toContain(`>${slot.slot_code}</span>`)
    }

    // 5c. 有凭证生命周期时，抽屉的成本段接着写凭证累计
    const lifecycle = html(
      <Drawer
        now={now}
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
      />
    )
    expect(lifecycle).toContain('data-credential-lifecycle-strip')
    expect(lifecycle).toContain('凭证累计')
    expect(lifecycle).toContain('50 请求 (98.0%)')
    expect(lifecycle).toMatch(/累计消耗.*\$28\.90/)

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

    expect(vmWindows(apiKeySlot)).toEqual([])
    const table = html(<Table vms={[apiKeySlot]} />)
    expect(cellOf(table, '5h', 'gem-key-1')).toContain('>按量计费<')
    expect(cellOf(table, 'spend', 'gem-key-1')).toContain('$2.10')
    const row = html(<Brief vms={[apiKeySlot]} />)
    expect(row).toContain('<b>按量计费</b>')
    for (const view of [table, row, html(<Drawer vm={apiKeySlot} />)]) {
      expect(view).not.toMatch(/剩余 \d+%/)
      expect(view).not.toContain('class="ve-tr"')
    }
    expect(html(<Drawer vm={apiKeySlot} />)).toContain(
      'API Key（已停用，请改用 API 渠道）'
    )
  })

  it('renders Gemini scheduling switch, priority badge, restriction, paused, and owner states', () => {
    const base: NonNullable<Vm['gemini']> = {
      id: 'gem-ctl-1',
      ...testedGemini,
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
    const sched = cellOf(
      html(<Table vms={[manualHigh]} />),
      'sched',
      manualHigh.id
    )
    expect(sched).toContain('role="switch"')
    expect(sched).toContain('<b>P8</b> <small>手动</small>')

    const paused = geminiSlot({
      ...base,
      id: 'gem-off',
      ...unavailableGemini,
      operator_disabled: true,
      schedule_state: 'off',
    })
    expect(zoneOf(paused)).toBe('unavailable')
    for (const view of [
      html(<Table vms={[paused]} />),
      html(<Brief vms={[paused]} />),
    ]) {
      expect(view).toContain('已手动暂停调度')
      expect(view).toContain('data-manual=""')
    }

    const cooled = geminiSlot({
      ...base,
      id: 'gem-cool',
      restricted: true,
      restriction: {
        reason: 'account_cooldown',
        text: '账号冷却中',
        until: Date.now() + 120_000,
      },
    })
    expect(zoneOf(cooled)).toBe('available')
    expect(vmListState(cooled)).toBe('restricted')
    expect(cooled.restricted).toBe(true)
    expect(restrictionTitle(cooled)).toContain('账号冷却中')

    const tripped = geminiSlot({
      ...base,
      id: 'gem-trip',
      restricted: true,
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
    expect(zoneOf(tripped)).toBe('available')
    expect(tripped.restricted).toBe(true)
    expect(restrictionTitle(tripped)).toContain('熔断中')
  })
})

describe('VM table first-column resize and Gemini presentation', () => {
  it('defaults first column to auto full display and exposes a resize separator', () => {
    const longName = 'production-cluster-west-us-slot-0042'
    const markup = html(
      <Table vms={[{ id: 'vm-long', name: longName, has_token: true }]} />
    )
    expect(markup).toContain('grid-template-columns:minmax(240px,max-content) ')
    expect(markup).toContain(`>${longName}</button>`)
    expect(markup).toContain('role="separator"')
    expect(markup).toContain('aria-orientation="vertical"')
    expect(markup).toContain(
      'aria-label="拖拽调整首列宽度，双击或按 Home 键恢复完整显示"'
    )
    expect(markup).toContain('tabindex="0"')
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

    expect(buildVmTableGridTemplate(false, 360, {}, ['today'])).toBe(
      '360px minmax(80px,auto) 76px'
    )
    expect(buildVmTableGridTemplate(true, 360, {}, ['today'])).toBe(
      '40px 360px minmax(80px,auto) 76px'
    )
    const custom = withStorage({ [FIRST_COL_STORAGE_KEY]: '360' }, () =>
      render(
        {},
        {
          selection: {
            selectedIds: new Set(),
            onToggle: noop,
            onToggleMany: noop,
          },
        }
      )
    )
    expect(custom).toContain('grid-template-columns:40px 360px ')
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

    const table = html(<Table vms={[richSlot]} />)
    const identity = cellOf(table, 'id', richSlot.id)
    expect(identity).toContain('>alice.ultra.ops@gmail.com</button>')
    expect(identity).toContain('>West-US-Ultra-Main</span>')
    expect(identity).toContain('Ultra 20x')
    const exit = cellOf(table, 'exit', richSlot.id)
    expect(exit).toContain('>US·CA</span>')
    expect(exit).toContain('198.51.100.22')
    const models = cellOf(table, 'fable', richSlot.id)
    expect(models).toContain('>4 模型</span>')
    expect(models).toContain(
      'gemini-2.5-pro、gemini-2.5-flash、claude-sonnet-4-6、gpt-5'
    )
    for (const text of ['遥测', 'CRAGAnti', '无凭证', '不适用']) {
      expect(table).not.toContain(text)
    }

    // 名称和邮箱相同时只写一次
    const sameName = html(
      <Table
        vms={[
          geminiSlot({
            ...baseEnv,
            id: 'gem-dedup',
            name: 'alice.ultra.ops@gmail.com',
            telemetry_enabled: false,
            effective_telemetry_enabled: false,
          }),
        ]}
      />
    )
    expect(sameName.match(/>alice\.ultra\.ops@gmail\.com</g)).toHaveLength(1)
    expect(sameName).not.toContain('遥测')

    const apiKey = html(
      <Table
        vms={[
          geminiSlot({
            ...baseEnv,
            id: 'gem-apikey-unknown',
            name: 'Gemini Key Unknown',
            auth_method: 'api_key',
            telemetry_enabled: null,
            effective_telemetry_enabled: undefined,
            account: null,
            computer_profile: null,
          }),
        ]}
      />
    )
    expect(apiKey).toContain('API Key')
    expect(apiKey).toContain('>按量计费<')
    expect(apiKey).toContain('已停用，请改用 API 渠道')
    expect(apiKey).not.toContain('遥测')
    expect(apiKey).not.toContain('不适用')

    // Claude 和 Gemini 混排时共用一列：Claude 写 Fable 剩余，Gemini 写模型
    const claudeSlot: Vm = {
      id: 'vm-claude-1',
      name: 'Claude Primary',
      has_token: true,
      utilization_5h: 0.2,
      utilization_7d: 0.3,
      utilization_7d_oi: 0.45,
      usage_has_fable: true,
    }
    const mixed = html(<Table vms={[claudeSlot, richSlot]} />)
    expect(mixed).toContain('Fable / 降级 / 模型')
    expect(cellOf(mixed, 'fable', 'vm-claude-1')).toContain('>55%<')
    expect(cellOf(mixed, 'fable', richSlot.id)).toContain('>4 模型</span>')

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
    const exhausted = html(<Table vms={[partialExhaustedSlot]} />)
    expect(exhausted).toContain('>可用 1/2 模型</span>')
    expect(exhausted).toContain('gemini-2.5-pro：已耗尽')
    expect(exhausted).toContain('gemini-2.5-flash：余 65%')
  })

  it('renders compact Gemini status in the drawer without sprawling computer profile, telemetry, or reset UI', () => {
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

    const now = Date.parse('2026-11-24T02:00:00Z')
    const detailHtml = html(<Drawer vm={richSlot} now={now} />)
    expect(detailHtml).toContain('Google AI Pro')
    expect(detailHtml).toContain('已发现 1 个模型')
    expect(detailHtml).toContain('请求健康')
    expect(detailHtml).toContain('额度窗口')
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
    const legacyHtml = html(<Drawer vm={legacySlot} now={now} />)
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

  it('applies per-column overrides without shifting the other tracks', () => {
    const order = ['5h', 'today', 'seats', 'queue']
    const track = (widths: Record<string, number>, selection = false) =>
      buildVmTableGridTemplate(selection, null, widths, order)
    expect(track({})).toBe(
      'minmax(240px,max-content) minmax(130px,auto) minmax(80px,auto) minmax(80px,auto) minmax(56px,auto) 76px'
    )
    expect(track({ today: 96, seats: 120 })).toBe(
      'minmax(240px,max-content) minmax(130px,auto) 96px 120px minmax(56px,auto) 76px'
    )
    expect(track({ today: 96 }, true)).toMatch(/^40px minmax\(240px/)
    // 每一列都有默认轨道，否则表头会溢出到隐式轨道而错位。
    expect(
      buildVmTableGridTemplate(false, null, {}, DEFAULT_COL_ORDER)
    ).not.toContain('undefined')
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
      const markup = html(
        <Table vms={[{ id: 'vm-1', name: '01', has_token: true }]} />
      )
      // 所有可见的可移动列各有一个把手，不含操作列与首列。
      const grips = markup.match(/data-col-resizer="(?!first")[^"]+"/g) ?? []
      expect(grips).toHaveLength(
        DEFAULT_COL_ORDER.length - OPTIONAL_COLS.length
      )
      expect(markup).toContain('data-col-resizer="today"')
      expect(markup).toContain(
        'aria-label="拖拽调整该列宽度，双击或按 Home 键恢复默认"'
      )
      // 持久化宽度渲染为固定轨道。
      expect(markup).toMatch(/ 96px minmax\(80px,auto\) minmax\(56px,auto\)/)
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

  it('次要信息各归各列，首列只留账号、套餐和自定义名', () => {
    const markup = withStorage(ALL_COLS, () => render(secondary))
    const cell = (col: string) => cellOf(markup, col)
    expect(cell('id')).toContain('Pro')
    expect(cell('id')).toContain('>account@example.com</button>')
    expect(cell('id')).toContain('>slot-alpha</span>')
    expect(cell('account')).toContain('crag')
    expect(cell('account')).toContain('kvm')
    expect(cell('sched')).toContain('预热中')
    expect(cell('exit')).toContain('US-East-01')
    expect(cell('exit')).toContain('42ms')
    expect(cell('exit')).toContain('US-East-01 · 198.51.100.11:1080 · 42ms')
    expect(cell('expiry')).toMatch(/<button[^>]*data-subscription-expiry/)
    expect(cell('supplier')).toContain(
      'aria-label="供应商 供应商布局测试，点击编辑"'
    )
    expect(cell('supplier')).toContain('布局节点池')
    for (const text of ['US-East-01', '供应商布局测试', '布局节点池']) {
      expect(cell('id')).not.toContain(text)
    }
    // 收起这几列时，供应商和预热在简明巡检里仍看得到。
    const row = html(<Brief vms={[{ id: 'vm-01', ...secondary }]} />)
    expect(row).toContain('供应商布局测试')
    expect(row).toContain('预热中')
  })

  it('Gemini 的积分、测试标记、出口地区和到期日也有各自的位置', () => {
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
    const slot = { ...gemini, ...secondary, email: 'gem-layout@example.com' }
    const markup = withStorage(ALL_COLS, () => html(<Table vms={[slot]} />))
    const cell = (col: string) => cellOf(markup, col, slot.id)
    expect(cell('id')).toContain('>gem-layout@example.com</button>')
    expect(cell('id')).toContain('title="Google AI Pro"')
    expect(cell('id')).toContain('API Key')
    expect(cell('id')).toContain('实验性 / Mock')
    expect(cell('fable')).toContain('data-gemini-credits="1,200"')
    expect(cell('exit')).toContain('>US·CA</span>')
    expect(cell('expiry')).toContain('data-subscription-expiry')
    expect(cell('supplier')).toContain('供应商布局测试')
    expect(cell('account')).not.toContain('当前内核')
    expect(markup).not.toContain('遥测')
  })

  it('a quota window the slot does not have shows a faint dash instead of 不适用', () => {
    const row = render({ ...vm, has_token: false })
    expect(row).not.toContain('不适用')
    expect(cellOf(row, 'fable')).toContain('>无凭证<')
    const custom = render({
      platform: 'openai',
      has_token: true,
      codex_usage: { windows: [{ id: '24h', label: '24h', used_percent: 10 }] },
    })
    // Codex 的自定义周期借用 5H 那一列，并写明是哪个周期。
    expect(cellOf(custom, '5h')).toContain('>90%<')
    expect(cellOf(custom, '5h')).toContain('24H')
    expect(cellOf(custom, '7d')).toContain('title="这个档位没有这项额度"')
  })

  it('renders subscription expiry badge only when known and never shows 订阅 未知', () => {
    const expiry = (over: Partial<Vm>) =>
      withStorage(ALL_COLS, () => render(over))
    const absent = expiry({ has_token: true })
    expect(absent).not.toContain('订阅 未知')
    expect(absent).not.toContain('data-subscription-expiry')

    const present = expiry({
      has_token: true,
      subscription_expires_at: '2099-12-31',
      subscription_expires_source: 'manual',
    })
    expect(present).toContain('data-subscription-expiry')
    expect(present).toContain('99-12-31 ·')
  })

  it('handles upgraded slots where vm.name === vm.slot_code or legacy numeric names across table, list, drawer, SlotIdentity, and name field', () => {
    const views = (slot: Vm, showSlotCode: boolean) => [
      html(<Table vms={[slot]} showSlotCode={showSlotCode} />),
      html(<Brief vms={[slot]} showSlotCode={showSlotCode} />),
    ]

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
    for (const view of views(boundUpgraded, true)) {
      expect(view).toContain('data-slot-code="vm-c-01"')
      expect(view).toContain('>codex.user@example.com</button>')
      // 编号只出现一次，不再当成备注名重复
      expect(textOf(view).match(/vm-c-01/g)).toHaveLength(1)
    }
    for (const view of views(boundUpgraded, false)) {
      expect(view).toContain('>codex.user@example.com</button>')
      expect(view).not.toContain('data-slot-code="vm-c-01"')
      expect(textOf(view)).not.toContain('vm-c-01')
    }
    // 隐藏后，编号在表格的悬停提示里还查得到
    expect(views(boundUpgraded, false)[0]).toContain(
      'title="vm-c-01 · codex.user@example.com · vm-31"'
    )

    const idBoundShow = html(
      <SlotIdentity vm={boundUpgraded} compact showSlotCode />
    )
    expect(idBoundShow).toContain('data-slot-code="vm-c-01"')
    expect(idBoundShow).toContain('>codex.user@example.com</span>')
    expect(textOf(idBoundShow).match(/vm-c-01/g)).toHaveLength(1)

    const idBoundHide = html(
      <SlotIdentity vm={boundUpgraded} compact showSlotCode={false} />
    )
    expect(idBoundHide).toContain('>codex.user@example.com</span>')
    expect(textOf(idBoundHide)).not.toContain('vm-c-01')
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
      for (const view of views(emptySlot, true)) {
        expect(view).toContain('data-slot-code="vm-c-01"')
        expect(textOf(view).match(/vm-c-01/g)).toHaveLength(1)
        expect(textOf(view)).toContain('空槽')
      }
      for (const view of views(emptySlot, false)) {
        expect(view).not.toContain('data-slot-code="vm-c-01"')
        expect(textOf(view)).not.toContain('vm-c-01')
        expect(textOf(view)).not.toContain('vm-31')
        expect(textOf(view)).toContain('空槽')
      }
      expect(views(emptySlot, false)[0]).toContain('title="vm-c-01 · ')

      const idShow = html(<SlotIdentity vm={emptySlot} compact showSlotCode />)
      expect(idShow).toContain('data-slot-code="vm-c-01"')
      expect(textOf(idShow).match(/vm-c-01/g)).toHaveLength(1)
      expect(textOf(idShow)).toContain('空槽')

      const idHide = html(
        <SlotIdentity vm={emptySlot} compact showSlotCode={false} />
      )
      expect(idHide).not.toContain('data-slot-code="vm-c-01"')
      expect(textOf(idHide)).not.toContain('vm-c-01')
      expect(textOf(idHide)).toContain('空槽')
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
    for (const view of views(tokenNoEmail, false)) {
      expect(textOf(view)).not.toContain('vm-a-02')
      expect(textOf(view)).toContain('未绑定邮箱')
    }

    // 3. Genuine user custom name ("主号-Pro") is preserved alongside email-first & showSlotCode toggle
    const customBound: Vm = {
      ...boundUpgraded,
      name: '主号-Pro',
    }
    const [customShow] = views(customBound, true)
    expect(customShow).toContain('data-slot-code="vm-c-01"')
    expect(customShow).toContain('>codex.user@example.com</button>')
    expect(customShow).toContain('>主号-Pro</span>')
    const [customHide] = views(customBound, false)
    expect(textOf(customHide)).not.toContain('vm-c-01')
    expect(customHide).toContain('>主号-Pro</span>')

    const customUnbound: Vm = {
      id: 'vm-31',
      name: '主号-Pro',
      slot_code: 'vm-c-01',
      slot_seq: 1,
      platform: 'openai',
      family: 'codex',
    }
    for (const view of views(customUnbound, false)) {
      expect(textOf(view)).not.toContain('vm-c-01')
      expect(view).toContain('>主号-Pro</button>')
    }

    // 4. 抽屉和名称输入框不把编号当成自定义名
    const drawer = html(<Drawer vm={boundUpgraded} />)
    expect(drawer).toContain('data-slot-code="vm-c-01"')
    expect(drawer).toContain('<dt>名称</dt><dd>—</dd>')
    expect(drawer).toContain('>vm-31</span>')

    const nameFieldAuto = html(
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

    const nameFieldCustom = html(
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

describe('状态、额度与占位', () => {
  afterEach(() => {
    mockIsMobile = false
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
    const table = html(<Table vms={[agVm]} />)
    expect(table).toContain('data-gemini-credits="1,000"')
    expect(table).toContain('data-gemini-family-strip')

    const detail = html(<Drawer vm={agVm} now={now} />)
    expect(detail).toContain('data-gemini-row-quota')
    expect(detail).toContain('模型系列余量（剩余比例）')
    expect(detail).toContain('data-gemini-project-id="ag-proj-001"')
    expect(detail).toContain('gemini-3.1-flash-image')
    for (const left of ['85%', '35%', '15%']) expect(detail).toContain(left)

    // 快照过期时，悬停提示也不留旧余量和旧重置时间。
    expect(table).toContain('gemini-2.5-pro：余 35%（重置 ')
    const staleTable = html(
      <Table
        vms={[
          geminiSlot({
            ...env,
            quota_status: {
              state: 'partial',
              snapshot_state: 'stale',
              model_count: 4,
              exhausted_models: ['gemini-3.1-flash-image'],
              unknown_count: 0,
              reset_at: null,
              checked_at: null,
            },
          }),
        ]}
      />
    )
    expect(staleTable).toContain('gemini-3.1-flash-image：已耗尽')
    expect(staleTable).not.toMatch(/余 \d+%|（重置 /)

    // 快照未知时写原因，不画任何比例。
    const unknownVm = geminiSlot(unknownEnv)
    for (const view of [
      html(<Table vms={[unknownVm]} />),
      html(<Brief vms={[unknownVm]} />),
      html(<Drawer vm={unknownVm} now={now} />),
    ]) {
      expect(view).not.toContain('data-gemini-family-strip')
      expect(textOf(view)).not.toMatch(/(?:85|35|15)%/)
    }

    // API key Gemini slot must never render fake Antigravity model-family quota panel
    const apiKeyVm = geminiSlot({
      ...env,
      id: 'gem-apikey-no-panel',
      auth_method: 'api_key',
      account: null,
    })
    for (const view of [
      html(<Table vms={[apiKeyVm]} />),
      html(<Brief vms={[apiKeyVm]} />),
      html(<Drawer vm={apiKeyVm} now={now} />),
    ]) {
      expect(view).toContain('按量计费')
      expect(view).not.toContain('data-gemini-family-strip')
      expect(view).not.toContain('data-gemini-row-quota')
    }
  })

  it('超额用量按用完显示，不出现负的剩余和负宽度', () => {
    const over: Vm = {
      id: 'vm-over',
      email: 'over@example.com',
      has_token: true,
      subscription_type: 'max',
      utilization_5h: 1.04,
      utilization_7d: 1.04,
      utilization_7d_oi: 1.04,
    }
    for (const view of [
      html(<Table vms={[over]} />),
      html(<Brief vms={[over]} />),
      html(<Drawer vm={over} />),
      html(
        <VmPosture
          vms={[over]}
          kind='claude'
          filter='all'
          showGoogle
          onFilter={noop}
          onPlatform={noop}
        />
      ),
      html(
        <VmKpiBand vms={[over]} kind='claude' filter='all' onFilter={noop} />
      ),
    ]) {
      expect(textOf(view)).toMatch(/(?<![\d.])0%/)
      expect(textOf(view)).not.toMatch(/-\d+(?:\.\d+)?%/)
      expect(view).not.toMatch(/width:\s*-/)
    }
  })

  it('shows the concrete account status in the table, the list and the drawer for all slot types', () => {
    const now = Date.parse('2030-01-01T00:00:00Z')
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
      ...unavailableGemini,
      unschedulable_reason: 'gemini_proxy_error',
      account_health: {
        ...testedGemini.account_health,
        runtime_fault: 'gemini_proxy_error',
        next_probe_at_ms: now + 60_000,
      },
      slot_code: 'g-09',
      name: 'G-09',
      email: 'g09@example.com',
      proxy_id: 'px-1',
      proxy_ready: true,
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      billing_ready: false,
      kernel_version: '0.1.0',
      created_at: '2029-12-30T00:00:00Z',
      updated_at: '2029-12-31T23:59:00Z',
      models_discovered: true,
      models: ['gemini-2.5-pro'],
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

    const both = [restrictedClaude, proxyFailedGemini]
    for (const view of [
      html(<Table vms={both} />),
      html(<Brief vms={both} />),
      html(<Drawer vm={restrictedClaude} now={now} />),
    ]) {
      expect(textOf(view)).toContain('上游限流冷却中')
    }
    expect(
      cellOf(html(<Table vms={both} />), 'sched', proxyFailedGemini.id)
    ).toMatch(/data-secondary-status=""[^>]*>代理连接错误<\/span>/)
    const drawer = textOf(html(<Drawer vm={proxyFailedGemini} now={now} />))
    expect(drawer).toMatch(/运行故障\s*代理连接错误/)
    expect(drawer).toContain('最近连通测试通过')
  })

  it('renders pending auto-stop countdown and completed badge in the table and the drawer', () => {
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

    // 抽屉里同样看得到倒计时。
    const drawer = html(
      <Drawer
        vm={{
          id: 'vm-01',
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
        }}
      />
    )
    expect(drawer).toContain('data-auto-stop-state="pending"')
  })

  it('账号有上游证据时，表格和抽屉都能打开诊断', () => {
    const vm: Vm = {
      id: 'vm-01',
      has_token: true,
      health_verdict: { credential: { kind: 'suspected_ban' }, findings: [] },
    } as unknown as Vm
    expect(html(<Table vms={[vm]} />)).toContain('data-health-evidence-trigger')
    expect(html(<Drawer vm={vm} />)).toContain('data-health-evidence-trigger')
    expect(
      html(<Drawer vm={{ id: 'vm-01', has_token: true }} />)
    ).not.toContain('data-health-evidence-trigger')
  })

  it('只有周额度的 OpenAI 账号标「仅周额度」，不留空的 5H', () => {
    const weekly: Vm = {
      id: 'vm-01',
      platform: 'openai',
      has_token: true,
      codex_usage: { windows: [{ id: '7d', label: '7d', used_percent: 30 }] },
    }
    const table = html(<Table vms={[weekly]} />)
    expect(cellOf(table, '5h')).toContain('>仅周额度</span>')
    expect(cellOf(table, '7d')).toContain('>70%<')
    for (const view of [
      html(<Brief vms={[weekly]} />),
      html(<Drawer vm={weekly} />),
    ]) {
      expect(textOf(view)).toContain('70%')
      expect(textOf(view)).toContain('仅周额度')
      // 5H 只出现在「没有 5H 窗口」这句说明里，不再画一格空读数。
      expect(textOf(view).match(/5H/gi)).toHaveLength(1)
      expect(textOf(view)).toMatch(/没有 5H 窗口/)
    }
  })

  it('「出租中」只给管理员看', () => {
    const vm: Vm = { id: 'vm-01', has_token: true, owner_user_id: 'u-1' }
    const view = (role: string, node: ReactNode) => {
      const client = new QueryClient()
      client.setQueryData(['panel', 'me'], { role })
      return renderToStaticMarkup(
        <QueryClientProvider client={client}>{node}</QueryClientProvider>
      )
    }
    for (const node of [<Table vms={[vm]} />, <Brief vms={[vm]} />]) {
      expect(view('admin', node)).toContain('出租中')
      expect(view('user', node)).not.toContain('出租中')
    }
    expect(view('admin', <Table vms={[{ id: 'vm-01' }]} />)).not.toContain(
      '出租中'
    )
  })

  it('手机卡片补上详细运维的其余字段，字段标签窄屏时独占一行', () => {
    const more = html(
      <SlotExtra
        vm={{ id: 'vm-01', platform: 'openai', has_token: true, inflight: 2 }}
        now={Date.now()}
      />
    )
    for (const label of ['请求中 / 排队', '降级', '供应商']) {
      expect(more).toContain(label)
    }
    const field = renderToStaticMarkup(
      <Field label='邮箱'>mobile@example.com</Field>
    )
    expect(field).toContain('grid-cols-1')
    expect(field).toContain('sm:grid-cols-[6.5rem_1fr]')
    expect(field).toContain('break-words')
  })

  it('keeps Button icon touch hitboxes centered without after:-inset-* offset collisions', async () => {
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
      ...unavailableGemini,
      models_discovered: true,
      models: ['gemini-2.5-pro'],
      account: null,
      restricted: true,
      account_health: {
        status: 'restricted',
        reason: 'VALIDATION_REQUIRED',
        next_probe_at_ms: Date.now() + 60_000,
        action_url: 'https://accounts.google.com/v3/signin/challenge?id=ui1',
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
      ...unavailableGemini,
      models_discovered: true,
      models: ['gemini-2.5-pro'],
      account: null,
      restricted: true,
      account_health: {
        status: 'restricted',
        reason: 'TOS_VIOLATION',
        next_probe_at_ms: Date.now() + 60_000,
        action_url: 'https://forms.gle/hGzM9MEUv2azZsrb9',
      },
    })

    const table = html(<Table vms={[verifyVm, banVm]} />)
    const verify = cellOf(table, 'sched', verifyVm.id)
    expect(verify).toContain(
      'data-google-account-badge="verification_required"'
    )
    expect(verify).toContain('需验证')
    expect(verify).toContain(
      'href="https://accounts.google.com/v3/signin/challenge?id=ui1"'
    )
    expect(verify).toContain('去验证')

    const ban = cellOf(table, 'sched', banVm.id)
    expect(ban).toContain('data-google-account-badge="banned"')
    expect(ban).toContain('已封禁')
    expect(ban).toContain('href="https://forms.gle/hGzM9MEUv2azZsrb9"')
    expect(ban).toContain('申诉')

    const verifyDrawer = html(<Drawer vm={verifyVm} />)
    expect(verifyDrawer).toContain('需验证')
    expect(verifyDrawer).toContain(
      'href="https://accounts.google.com/v3/signin/challenge?id=ui1"'
    )
    const banDrawer = html(<Drawer vm={banVm} />)
    expect(banDrawer).toContain('已封禁')
    expect(banDrawer).toContain('href="https://forms.gle/hGzM9MEUv2azZsrb9"')
    // 简明巡检里也写明原因，不只标一个「不可用」。
    const brief = textOf(html(<Brief vms={[verifyVm, banVm]} />))
    expect(brief).toContain('需验证')
    expect(brief).toContain('已封禁')
  })

  it('always displays concrete unavailable reasons visibly in the scheduling column', () => {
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

    const reasonOf = (vm: Partial<Vm>) =>
      render(vm).match(
        /<span data-secondary-status="" [^>]*class="([^"]*)"[^>]*>([^<]*)<\/span>/
      )
    const claude = reasonOf(unavailableClaude)
    expect(claude?.[1]).not.toContain('opacity-0')
    expect(claude?.[2]).toContain('token has been revoked')

    const google = reasonOf(unavailableGemini)
    expect(google?.[1]).not.toContain('opacity-0')
    expect(google?.[2]).toContain('TOS_VIOLATION')
  })

  it('renders one prioritized Chinese degradation badge on Codex slots only (review items 1/2/5/6/7/11)', () => {
    const renderBadge = (vm: Vm, compact = true) =>
      renderToStaticMarkup(
        <TooltipProvider>
          <OpenAiDegradationBadge vm={vm} compact={compact} />
        </TooltipProvider>
      )
    const mainLabel = (markup: string) =>
      markup.match(/data-openai-degradation="[^"]*"[^>]*>([^<]*)/)?.[1]
    const text = (markup: string) => markup.replace(/<[^>]+>/g, '')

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
      const badge = renderBadge(vm)
      expect(badge).toContain('data-openai-degradation="unknown"')
      expect(mainLabel(badge)).toBe('模型未探测')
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

    // 详细表的平台列：降级的写信号数，正常和没测过的写徽章，Claude 没有。
    const table = html(
      <Table vms={[degradedCodex, normalCodex, unprobedCodex, claudeVm]} />
    )
    const platformCell = (id: string) => cellOf(table, 'fable', id)
    expect(textOf(platformCell('vm-cx-deg'))).toMatch(/降智信号\s*2\/3/)
    expect(platformCell('vm-cx-ok')).toContain(
      'data-openai-degradation="normal"'
    )
    expect(platformCell('vm-cx-new')).toContain(
      'data-openai-degradation="unknown"'
    )
    expect(platformCell('vm-cl-1')).not.toContain('data-openai-degradation')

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

  it('OpenAI 的降级徽章和原因都在「模型降级」列，调度列不再出现，手动关掉的也不变淡', () => {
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
        detection_source: 'audio_probe',
        last_probe_detail: '400/AUDIO_REJECT (120ms)',
      },
    }
    const table = html(<Table vms={[vm]} scope='gpt' />)
    const sched = cellOf(table, 'sched', vm.id)
    expect(sched).toContain('role="switch"')
    expect(sched).toContain('data-slot-kernel="Codex Rust"')
    expect(sched).not.toContain('data-openai-degradation')
    expect(sched).not.toContain('data-secondary-status')
    const cell = cellOf(table, 'fable', vm.id)
    expect(cell).toContain('data-openai-degradation="degraded"')
    expect(textOf(cell)).toContain(
      '仍在接单 · 音频探针 · 400/AUDIO_REJECT (120ms)'
    )
    expect(html(<Brief vms={[vm]} />)).toContain(
      'data-openai-degradation="degraded"'
    )

    const off: Vm = {
      ...vm,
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
    for (const view of [
      cellOf(html(<Table vms={[off]} />), 'fable', off.id),
      html(<Brief vms={[off]} />),
    ]) {
      expect(view).toContain('data-openai-degradation="restricted"')
      expect(view).toContain('生图可用')
      expect(view).not.toMatch(/class="[^"]*(?:^| )opacity-50/)
    }
    // 和降级无关的停用、冷却原因也在这一列。
    expect(
      textOf(cellOf(html(<Table vms={[off]} />), 'fable', off.id))
    ).toContain('已手动暂停调度')
    const cooling: Vm = {
      id: 'vm-cx-429',
      platform: 'openai',
      has_token: true,
      schedulable: true,
      availability_state: 'available',
      restricted: true,
      schedule_state: 'restricted',
      restriction_reason: 'rate_limit',
      restriction_text: '上游限流 429',
      openai_degradation: { status: 'normal', consecutive_degraded: 0 },
    }
    const cooled = html(<Table vms={[cooling]} scope='gpt' />)
    const why = cellOf(cooled, 'fable', cooling.id).match(
      /<span data-secondary-status=""[^>]*>([^<]+)</
    )?.[1]
    expect(why).toBeTruthy()
    expect(textOf(cellOf(cooled, 'sched', cooling.id))).not.toContain(why!)
    // 抽屉里写全信号数和生图密钥。
    const drawer = textOf(html(<Drawer vm={off} />))
    expect(drawer).toContain('3/3')
    expect(drawer).toContain('生图')

    expect(
      cellOf(
        html(<Table vms={[{ id: 'vm-cl', platform: 'anthropic' }]} />),
        'sched',
        'vm-cl'
      )
    ).not.toContain('data-openai-degradation')
  })

  it('只因降智受限时抽屉不再补一行冷却原因', () => {
    const vm: Vm = {
      id: 'vm-cx-enf',
      platform: 'openai',
      has_token: true,
      schedulable: true,
      availability_state: 'available',
      restricted: true,
      schedule_state: 'restricted',
      restrict_reasons: ['openai_degraded'],
      openai_degradation: {
        status: 'degraded',
        consecutive_degraded: 3,
        degraded_threshold: 3,
        restricted: true,
      },
    }
    const banner = textOf(html(<Drawer vm={vm} />))
    expect(banner).toContain('受限：模型降级')
    expect(banner).not.toContain('额度限制')
  })

  it('displays OpenAI session occupancy separately from live inflight request count across the table, the list, the drawer and the scheduling panel', () => {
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

    const both = [cappedCodex, uncappedCodex]
    const table = html(<Table vms={both} />)
    const seats = (id: string) => cellOf(table, 'seats', id)
    expect(seats('vm-cx-occ-1')).toContain('>1/6<')
    expect(seats('vm-cx-occ-1')).toContain('会话占用 1/6 · 请求中 1/4')
    expect(seats('vm-cx-occ-2')).toContain('>2/不限<')
    expect(cellOf(table, 'inflight', 'vm-cx-occ-2')).toContain(
      '当前执行中请求 3/4'
    )

    expect(
      html(
        <VmSchedulingBlock
          vm={{ ...cappedCodex, effective_max_concurrency: 3 }}
        />
      )
    ).toContain('>1/3<')

    const schedHtml = html(<VmSchedulingBlock vm={cappedCodex} />)
    expect(schedHtml).toContain('会话占用')
    expect(schedHtml).toContain('1/6')
    expect(schedHtml).toContain('sess-cod…0001')
    expect(schedHtml).toContain('sess-cod…0002')
    expect(schedHtml).toContain('在线 1 · 保留中 1')
    expect(schedHtml).toContain('主会话上限')
    expect(schedHtml).toContain('每个主会话的子代理上限')

    const list = textOf(html(<Brief vms={both} />))
    expect(list).toMatch(/会话占用\s+1\/6/)
    expect(list).toMatch(/会话占用\s+2\/不限/)
    expect(list).toMatch(/排队\s+1/)

    expect(html(<Drawer vm={cappedCodex} />)).toContain(
      '会话占用 1/6 · 请求中 1 · 排队 1'
    )
  })

  it('aggregates unlimited OpenAI max_sessions without rendering used/0 in the KPI band', () => {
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

    const seatsOf = (vms: Vm[]) =>
      textOf(
        html(<VmKpiBand vms={vms} kind='all' filter='all' onFilter={noop} />)
      )
        .replace(/\s+/g, ' ')
        .match(/占位 (.*?) 请求中/)?.[1]
        .trim()
    // 只要有一台不限，整队就不能写成「已用 / 上限」。
    expect(seatsOf([unlimitedA])).toBe('3 / 不限')
    expect(seatsOf([unlimitedA, cappedB])).toBe('5 / 不限')

    // 没有占位概念的 Claude（`seats_max: null`）不影响合计，也不算「未上报」。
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
    expect(seatsOf([cappedB, noSeatClaude])).toBe('2 / 6')
  })

  it('打开、勾选和方向键各走各的，点行里的按钮不会误开抽屉', () => {
    type El = {
      type: unknown
      props: Record<string, unknown> & { children?: ReactNode }
    }
    const walk = (node: unknown, visit: (el: El) => void): void => {
      if (!node || typeof node !== 'object') return
      if (Array.isArray(node)) {
        node.forEach((child) => walk(child, visit))
        return
      }
      const el = node as El
      if (!el.props) return
      visit(el)
      // 只展开表格自己的行和首列，其余组件不动。
      const inner = (el.type as { type?: unknown } | null)?.type ?? el.type
      const name = typeof inner === 'function' ? inner.name : ''
      if (name === 'VmTableRow' || name === 'IdentityCell') {
        walk((inner as (props: unknown) => ReactNode)(el.props), visit)
      }
      walk(el.props.children, visit)
    }
    const vms: Vm[] = [
      { id: 'vm-01', email: 'a@example.com' },
      { id: 'vm-02', email: 'b@example.com' },
    ]
    /** 在一次真实渲染里取出元素树，再直接触发上面的回调。 */
    const pick = (props: Partial<TableProps>) => {
      const found: El[] = []
      function Probe() {
        const columns = useTableColumns('all')
        const tree = VmTable({
          vms,
          columns,
          sort: [],
          onSortChange: noop,
          onPageChange: noop,
          onOpen: noop,
          ...props,
        })
        walk(tree, (el) => found.push(el))
        return null
      }
      html(<Probe />)
      return (key: string, value?: unknown) =>
        found.filter((el) =>
          value === undefined ? key in el.props : el.props[key] === value
        )
    }
    const call = (el: El, name: string, event: unknown) =>
      (el.props[name] as (e: unknown) => void)(event)
    const inside = { contains: () => true }

    const onOpen = vi.fn()
    const normal = pick({ onOpen })
    call(normal('data-vm-open', 'vm-01')[0], 'onClick', {})
    expect(onOpen).toHaveBeenLastCalledWith(vms[0])
    // 点行里空白处也能打开；点到按钮、链接时由它们自己处理。
    const row = normal('data-vm-row', 'vm-02')[0]
    call(row, 'onClick', {
      target: { closest: () => null },
      currentTarget: inside,
    })
    expect(onOpen).toHaveBeenLastCalledWith(vms[1])
    call(row, 'onClick', {
      target: { closest: () => ({}) },
      currentTarget: inside,
    })
    // 菜单挂在 body 上，冒泡过来的点击不算点这一行。
    call(row, 'onClick', {
      target: { closest: () => null },
      currentTarget: { contains: () => false },
    })
    expect(onOpen).toHaveBeenCalledTimes(2)

    // ↑ / ↓ 在各行之间移动，到头就停。
    const buttons = [0, 1].map(() => ({
      focus: vi.fn(),
      hasAttribute: (name: string) => name === 'data-vm-open',
    }))
    const press = (key: string, target: unknown) => {
      const preventDefault = vi.fn()
      call(normal('role', 'table')[0], 'onKeyDown', {
        key,
        target,
        currentTarget: { querySelectorAll: () => buttons },
        preventDefault,
      })
      return preventDefault
    }
    press('ArrowDown', buttons[0])
    expect(buttons[1].focus).toHaveBeenCalledTimes(1)
    press('ArrowUp', buttons[1])
    expect(buttons[0].focus).toHaveBeenCalledTimes(1)
    expect(press('ArrowDown', buttons[1])).not.toHaveBeenCalled()

    // 勾选时点整行是勾选，按住 Shift 连选；点名称仍是打开。
    onOpen.mockClear()
    const onToggle = vi.fn()
    const picking = pick({
      onOpen,
      selection: { selectedIds: new Set(), onToggle, onToggleMany: noop },
    })
    call(picking('data-vm-row', 'vm-01')[0], 'onClick', {
      target: { closest: () => null },
      currentTarget: inside,
      shiftKey: true,
    })
    expect(onToggle).toHaveBeenCalledWith('vm-01', true)
    expect(onOpen).not.toHaveBeenCalled()
    call(picking('data-vm-open', 'vm-01')[0], 'onClick', {})
    expect(onOpen).toHaveBeenCalledWith(vms[0])
  })
})

describe('大列表虚拟化', () => {
  const makeSlots = (count: number): Vm[] =>
    Array.from({ length: count }, (_, idx) => ({
      id: `vm-${String(idx + 1).padStart(3, '0')}`,
      name: `slot-${idx + 1}`,
      email: `acct${idx + 1}@example.com`,
      has_token: true,
      schedulable: true,
      availability_state: 'available',
    }))
  const selection = {
    selectedIds: new Set<string>(['vm-001']),
    onToggle: noop,
    onToggleMany: noop,
  }
  const rowsIn = (markup: string) =>
    markup.match(/data-vm-row="vm-/g)?.length ?? 0

  it('详细表一页超过 40 行才虚拟化，没画的行用占位高度撑开', () => {
    const at = (count: number) =>
      html(<Table vms={makeSlots(count)} selection={selection} />)
    for (const count of [10, 40]) {
      expect(at(count)).not.toContain('data-virtualized')
      expect(rowsIn(at(count))).toBe(count)
    }
    // 80 台分两页，一页 50 行。
    for (const count of [41, 80]) {
      const markup = at(count)
      const drawn = rowsIn(markup)
      expect(markup).toContain('data-virtualized="true"')
      expect(drawn).toBeGreaterThan(0)
      expect(drawn).toBeLessThan(40)
      expect(markup).toContain('aria-label="选择 acct1@example.com"')
      expect(markup).toContain(
        `data-virtual-spacer="bottom" style="height:${(Math.min(count, 50) - drawn) * 47}px"`
      )
    }
  })

  it('简明巡检超过 40 台时同样只画看得见的行，组头仍写总数', async () => {
    const at = async (count: number) => {
      const stream = await renderToReadableStream(
        <QueryClientProvider client={new QueryClient()}>
          <Brief vms={makeSlots(count)} />
        </QueryClientProvider>
      )
      await stream.allReady
      return new Response(stream).text()
    }
    const small = await at(10)
    expect(rowsIn(small)).toBe(10)
    const large = await at(80)
    expect(rowsIn(large)).toBeGreaterThan(0)
    expect(rowsIn(large)).toBeLessThan(60)
    expect(textOf(large)).toMatch(/全部\s+80/)
    expect(large).toContain('aria-setsize="80"')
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
    expect(readHiddenCols(gpt)).toEqual(OPTIONAL_COLS)
    claude.setItem('kin.vm.col-hidden', '{"broken":1}')
    expect(readHiddenCols(claude)).toEqual(OPTIONAL_COLS)
  })

  it('超过一页才出现页码，页码越界时停在最后一页', () => {
    const vms = Array.from({ length: 70 }, (_, i) => ({ id: `vm-${i + 1}` }))
    const at = (page: number, count: number) =>
      html(
        <Table
          vms={vms.slice(0, count)}
          page={page}
          selection={{
            selectedIds: new Set(),
            onToggle: noop,
            onToggleMany: noop,
          }}
        />
      )
    const count = (markup: string) => textOf(markup).replace(/\s+/g, '')
    expect(at(1, 50)).not.toContain('aria-label="第 1 页"')
    expect(count(at(1, 50))).toContain('1–50，共50台')
    expect(at(1, 50)).toContain('aria-label="全选当前列表槽位"')
    expect(count(at(9, 70))).toContain('51–70，共70台')
    expect(at(9, 70)).toMatch(/aria-label="第 2 页" aria-current="page"/)
    expect(at(1, 70)).toContain('aria-label="全选本页槽位"')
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
    // 5H 列写的是剩余额度，升序就是先看快用完的：d 剩 60%，b 剩 80%。
    const markup = html(
      <Table
        vms={[
          slot('a', 5),
          slot('b', 5, 2),
          { ...slot('c', 9, 1), availability_state: 'unavailable' },
          { ...slot('d', 5, 4), restricted: true },
        ]}
        sort={[
          { key: 'today', dir: -1 },
          { key: '5h', dir: 1 },
          { key: 'gone', dir: 1 },
        ]}
      />
    )
    expect(
      [...markup.matchAll(/data-vm-row="([a-d])"/g)].map((m) => m[1])
    ).toEqual(['c', 'd', 'b', 'a'])
    // 读屏一次只认一列。
    expect(markup.match(/aria-sort=/g)).toHaveLength(1)
  })
})
