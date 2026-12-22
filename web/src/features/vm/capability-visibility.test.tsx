import type { ReactElement, ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { PanelCapabilities } from '@/extensions/types'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { isPlanHidden, slotGeminiPlanLabel } from '@/lib/gemini-plan'
import { tierVisual } from '@/lib/tier-visual'
import { claudeTier, slotNodeLabel } from '@/lib/vm-status'
import { PanelCapabilitiesContext } from '@/features/auth/capabilities'
import type { GeminiEnvironment } from '@/features/import/gemini-environments'
import { geminiSlot } from './gemini-slot'
import { VmAccountIdentity } from './vm-account-identity'
import { VmHeatmapMatrix } from './vm-heatmap-matrix'
import { VmTable } from './vm-list-table'
import { VmRack } from './vm-rack'
import { VmRowDetail } from './vm-row-detail'

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: ReactNode }) => <a>{children}</a>,
  useNavigate: () => vi.fn(),
}))
vi.mock('@/hooks/use-mobile', () => ({ useIsMobile: () => false }))
vi.mock('./vm-actions-context', async (importOriginal) => ({
  ...(await importOriginal<typeof import('./vm-actions-context')>()),
  useVmActions: () => ({ openDetail: vi.fn() }),
}))

const NODE_NAME = 'hk-secret-node-7'
const NODE_ID = 'node-9f3a2c'

const HIDDEN: PanelCapabilities = {
  readOnly: true,
  revealNode: false,
  canExport: false,
}
const ADMIN: PanelCapabilities = {
  readOnly: false,
  revealNode: true,
  canExport: true,
}

function render(caps: PanelCapabilities, node: ReactElement) {
  return renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <PanelCapabilitiesContext.Provider value={caps}>
        {node}
      </PanelCapabilitiesContext.Provider>
    </QueryClientProvider>
  )
}

/** 「次要信息常显」开着时账号列（含节点）单独成列。 */
function withPinnedSecondary<T>(run: () => T): T {
  const store = new Map([['kin.vm.list-pin-sec', '1']])
  const prev = globalThis.localStorage
  Object.defineProperty(globalThis, 'localStorage', {
    configurable: true,
    value: {
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => void store.set(k, v),
      removeItem: (k: string) => void store.delete(k),
    },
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

const nodeVm: Vm = {
  id: 'vm-01',
  email: 'acct@example.com',
  has_token: true,
  node_name: NODE_NAME,
  node_id: NODE_ID,
}

describe('P2-2 revealNode=false never renders node names or ids', () => {
  it('maps the node label through the capability', () => {
    expect(slotNodeLabel(nodeVm, false)).toBe('local')
    expect(slotNodeLabel(nodeVm, true)).toBe(NODE_NAME)
    expect(slotNodeLabel({ node_id: NODE_ID }, true)).toBe(NODE_ID)
  })

  const LAYOUTS: [string, () => ReactElement, boolean][] = [
    ['list (hover summary)', () => <VmTable vms={[nodeVm]} />, false],
    ['list (pinned account column)', () => <VmTable vms={[nodeVm]} />, true],
    ['identity', () => <VmAccountIdentity vm={nodeVm} now={0} />, false],
    ['rack', () => <VmRack vms={[nodeVm]} filter='all' size='l' />, false],
  ]
  it.each(LAYOUTS)('%s', (_name, layout, pinned) => {
    const run = () => [render(HIDDEN, layout()), render(ADMIN, layout())]
    const [hidden, admin] = pinned ? withPinnedSecondary(run) : run()
    expect(hidden).not.toContain(NODE_NAME)
    expect(hidden).not.toContain(NODE_ID)
    // 同一份数据在允许看节点时确实会显示，断言不是空过。
    expect(admin).toMatch(new RegExp(`${NODE_NAME}|${NODE_ID}`))
  })
})

const PLAN = 'Google AI Ultra'

function geminiVm(planHidden: boolean): Vm {
  return geminiSlot({
    id: 'g-1',
    name: 'Gem g-1',
    proxy_id: 'px-1',
    proxy_ready: true,
    auth_state: 'authorized',
    auth_method: 'oauth',
    runtime_ready: true,
    billing_ready: true,
    kernel_version: '0.6.1',
    models_discovered: true,
    models: ['gemini-4-flash'],
    created_at: '2026-12-02T00:00:00Z',
    updated_at: '2026-12-02T00:00:00Z',
    // 服务端隐藏了订阅类型，但账号快照里还残留原始档位：前端不能读它。
    account: {
      plan: PLAN,
      plan_id: 'g1-ultra-tier',
    } as GeminiEnvironment['account'],
    ...(planHidden ? { plan_hidden: true } : {}),
  } as GeminiEnvironment)
}

describe('P2-3 plan_hidden cannot be bypassed by raw plan fields', () => {
  it('helpers drop the plan when either the slot or its Gemini env is hidden', () => {
    const hidden = geminiVm(true)
    expect(hidden.plan_hidden).toBe(true)
    expect(isPlanHidden(hidden)).toBe(true)
    expect(slotGeminiPlanLabel(hidden)).toBeNull()
    expect(tierVisual(hidden).label).not.toContain('Ultra')
    // 只在 gemini 环境上标记，没被拷到槽位上也算隐藏。
    const envOnly = { ...hidden, plan_hidden: undefined }
    expect(isPlanHidden(envOnly)).toBe(true)
    expect(slotGeminiPlanLabel(envOnly)).toBeNull()
    expect(slotGeminiPlanLabel(geminiVm(false))).toBe(`${PLAN} 20x`)
  })

  it('hides Claude / GPT tiers as well', () => {
    const claude: Vm = {
      id: 'c',
      has_token: true,
      subscription_type: 'max',
      plan_hidden: true,
    }
    expect(claudeTier(claude).label).toBe('Claude')
    expect(claudeTier({ ...claude, plan_hidden: false }).label).not.toBe(
      'Claude'
    )
  })

  it.each([
    ['list', (vm: Vm) => <VmTable colScope='gemini' vms={[vm]} />],
    ['matrix', (vm: Vm) => <VmHeatmapMatrix vms={[vm]} />],
    ['identity', (vm: Vm) => <VmAccountIdentity vm={vm} now={0} />],
    [
      'row detail',
      (vm: Vm) => (
        <VmRowDetail id='d' vm={vm} now={0} onOpenDetail={() => {}} />
      ),
    ],
  ] as const)('%s never shows the raw plan when hidden', (_name, layout) => {
    expect(render(HIDDEN, layout(geminiVm(true)))).not.toContain('Ultra')
    expect(render(ADMIN, layout(geminiVm(false)))).toContain('Ultra')
  })
})
