import type { ReactElement, ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { api } from '@/lib/api'
import {
  PanelCapabilitiesContext,
  FAIL_CLOSED_CAPABILITIES,
} from '@/features/auth/capabilities'
import { SchedulableSwitch } from './schedulable-switch'
import { VmQuotaActions } from './usage-windows'
import { VmActionsProvider } from './vm-actions-provider'
import { VmBriefList } from './vm-brief-list'
import { groupSlots } from './vm-brief-model'
import { VmDrawerBody, VmDrawerHead } from './vm-drawer'
import { VmTable } from './vm-list-table'
import { useTableColumns } from './vm-table-columns'

vi.mock('@/lib/api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/api')>()),
  api: vi.fn(() => new Promise(() => {})),
}))
vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: ReactNode }) => <a>{children}</a>,
  useNavigate: () => vi.fn(),
}))
vi.mock('@/hooks/use-mobile', () => ({ useIsMobile: () => false }))

afterEach(() => vi.mocked(api).mockClear())

const SLOTS: Vm[] = [
  { id: 'vm-01', has_token: true, schedulable: true },
  { id: 'vm-02', has_token: true, schedulable: false },
  // 这台可写时会出现「解除受限」。
  {
    id: 'vm-03',
    has_token: true,
    schedulable: true,
    availability_state: 'available',
    restricted: true,
    restrict_reasons: ['rate_limited_429'],
    schedule_state: 'restricted',
  },
]

function client(role: unknown) {
  const c = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  c.setQueryData(['panel', 'me'], { user: 'x', role, views: ['vm'] })
  return c
}

function page(role: unknown, body: ReactElement) {
  return renderToStaticMarkup(
    <QueryClientProvider client={client(role)}>
      <VmActionsProvider slots={SLOTS}>{body}</VmActionsProvider>
    </QueryClientProvider>
  )
}

function mutatingCalls() {
  return vi
    .mocked(api)
    .mock.calls.filter(([, init]) => {
      const method = (init as RequestInit | undefined)?.method
      return method != null && method !== 'GET'
    })
    .map(([url]) => String(url))
}

/** 新界面的三处：详细表（可选列全开）、简明列表、抽屉。 */
function Table({ vms, scope = 'all' }: { vms: Vm[]; scope?: string }) {
  const columns = useTableColumns(scope)
  return (
    <VmTable
      vms={vms}
      scope={scope}
      columns={{ ...columns, hidden: [] }}
      sort={[]}
      onSortChange={() => {}}
      onPageChange={() => {}}
      onOpen={() => {}}
    />
  )
}
const Brief = ({ vms }: { vms: Vm[] }) => (
  <VmBriefList
    groups={groupSlots(vms, false)}
    showSlotCode
    openId={null}
    onOpen={() => {}}
  />
)
const Drawer = ({ vm }: { vm: Vm }) => (
  <>
    <VmDrawerHead vm={vm} now={0} onOpen={() => {}} />
    <VmDrawerBody vm={vm} now={0} />
  </>
)

const LAYOUTS = {
  table: () => <Table vms={SLOTS} />,
  brief: () => <Brief vms={SLOTS} />,
  drawer: () => <Drawer vm={SLOTS[2]} />,
} as const

describe('VM page read-only gating follows panel capabilities', () => {
  // 主干不认识的角色（含缺失）一律 fail closed：没有行菜单、调度开关和详情入口。
  for (const role of [undefined, '', 'guest']) {
    for (const [name, layout] of Object.entries(LAYOUTS)) {
      it(`role ${JSON.stringify(role)} · ${name}: no write entry points`, () => {
        const html = page(role, layout())
        expect(html).not.toContain('更多操作')
        expect(html).not.toContain('role="switch"')
        expect(html).not.toContain('打开完整管理')
        expect(html).not.toContain('data-slot-menu')
        expect(html).not.toContain('data-slot-action')
        expect(html).not.toContain('解除受限')
        expect(html).not.toContain('手动解除')
        expect(mutatingCalls()).toEqual([])
      })
    }
  }

  it('the read-only table drops the operator-only columns', () => {
    const columns = (role: string) =>
      [
        ...page(role, LAYOUTS.table()).matchAll(
          /role="columnheader" data-col-id="([^"]+)"/g
        ),
      ].map((m) => m[1])
    const operatorOnly = ['exit', 'expiry', 'supplier']
    expect(columns('admin')).toEqual(expect.arrayContaining(operatorOnly))
    for (const id of operatorOnly) expect(columns('guest')).not.toContain(id)
    expect(columns('guest')).toContain('5h')
  })

  it('admin keeps the row menu, scheduling switch and full page link', () => {
    const html = page('admin', LAYOUTS.table())
    expect(html).toContain('更多操作')
    expect(html).toContain('role="switch"')
    expect(html).toContain('解除受限 vm-03')
    const brief = page('admin', LAYOUTS.brief())
    expect(brief).toContain('更多操作')
    expect(brief).toContain('data-slot-action="recover"')
    const drawer = page('admin', LAYOUTS.drawer())
    expect(drawer).toContain('打开完整管理页')
    expect(drawer).toContain('data-slot-menu')
    expect(drawer).toContain('data-slot-action="recover"')
  })

  it('a tenant keeps the scheduling switch', () => {
    expect(page('user', LAYOUTS.table())).toContain('role="switch"')
    expect(page('user', LAYOUTS.brief())).toContain('role="switch"')
  })

  it('only shows Codex snapshots where the drawer allows them, without mounting quota actions', () => {
    const vm: Vm = {
      id: 'vm-01',
      platform: 'openai',
      codex_credits: { balance: '1234' },
      reset_credits: { available_count: 3 },
    }
    for (const List of [Table, Brief]) {
      for (const role of ['admin', 'user']) {
        const markup = page(role, <List vms={[vm]} />)
        expect(markup).toContain('1,234 积分')
        expect(markup).toContain('3 张')
        expect(markup).not.toMatch(/使用重置券|刷新额度和积分/)
      }
      expect(page('guest', <List vms={[vm]} />)).not.toMatch(/1,234 积分|3 张/)
      expect(page('admin', <List vms={[{ ...vm, siwc: {} }]} />)).not.toMatch(
        /1,234 积分|3 张/
      )
    }
    expect(mutatingCalls()).toEqual([])
  })
})

describe('shared components outside VmActionsProvider read the page capability', () => {
  const render = (node: ReactElement, readOnly: boolean) =>
    renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <PanelCapabilitiesContext.Provider
          value={
            readOnly
              ? FAIL_CLOSED_CAPABILITIES
              : { readOnly: false, revealNode: true, canExport: true }
          }
        >
          {node}
        </PanelCapabilitiesContext.Provider>
      </QueryClientProvider>
    )

  it('hides the switch and quota actions on a read-only page', () => {
    const vm: Vm = { id: 'vm-01', has_token: true, schedulable: true }
    expect(render(<SchedulableSwitch vmId='vm-01' schedulable />, true)).toBe(
      ''
    )
    expect(render(<VmQuotaActions vm={vm} now={0} />, true)).toBe('')
    expect(
      render(<SchedulableSwitch vmId='vm-01' schedulable />, false)
    ).toContain('role="switch"')
  })

  it('lets an explicit prop override the page capability', () => {
    expect(
      render(<SchedulableSwitch vmId='vm-01' schedulable readOnly />, false)
    ).toBe('')
    expect(
      render(
        <SchedulableSwitch vmId='vm-01' schedulable readOnly={false} />,
        true
      )
    ).toContain('role="switch"')
  })
})
