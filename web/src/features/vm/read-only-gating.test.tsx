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
import { VmHeatmapMatrix } from './vm-heatmap-matrix'
import { VmTable } from './vm-list-table'
import { VmRack } from './vm-rack'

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

const LAYOUTS = {
  list: () => <VmTable vms={SLOTS} />,
  matrix: () => <VmHeatmapMatrix vms={SLOTS} />,
  rack: () => <VmRack vms={SLOTS} filter='all' size='l' />,
} as const

describe('VM page read-only gating follows panel capabilities', () => {
  // 主干不认识的角色（含缺失）一律 fail closed：没有行菜单、调度开关和详情入口。
  for (const role of [undefined, '', 'guest']) {
    for (const [name, layout] of Object.entries(LAYOUTS)) {
      it(`role ${JSON.stringify(role)} · ${name}: no write entry points`, () => {
        const html = page(role, layout())
        expect(html).not.toContain('更多操作')
        expect(html).not.toContain('role="switch"')
        expect(html).not.toMatch(/打开 [^"]+ 详情页/)
        expect(mutatingCalls()).toEqual([])
      })
    }
  }

  it('admin keeps the row menu, scheduling switch and detail link', () => {
    const html = page('admin', LAYOUTS.list())
    expect(html).toContain('更多操作')
    expect(html).toContain('role="switch"')
    expect(html).toContain('打开 vm-01 详情页')
  })

  it('a tenant keeps the scheduling switch', () => {
    expect(page('user', LAYOUTS.list())).toContain('role="switch"')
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
