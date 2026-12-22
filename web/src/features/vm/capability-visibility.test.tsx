import type { ReactElement, ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { PanelCapabilities } from '@/extensions/types'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { isGeminiQuotaUnprobeable } from '@/lib/gemini-account-status'
import { isPlanHidden, slotGeminiPlanLabel } from '@/lib/gemini-plan'
import { resolveSubscriptionExpiry } from '@/lib/subscription-expiry'
import { tierVisual } from '@/lib/tier-visual'
import {
  claudeTier,
  localProxyOptsFromProxy,
  proxyHostLabel,
  slotNodeLabel,
} from '@/lib/vm-status'
import { PanelCapabilitiesContext } from '@/features/auth/capabilities'
import type { GeminiEnvironment } from '@/features/import/gemini-environments'
import { geminiSlot } from './gemini-slot'
import { NodeChip } from './node-chip'
import { VmBriefList } from './vm-brief-list'
import { groupSlots } from './vm-brief-model'
import { VmDrawerBody, VmDrawerHead } from './vm-drawer'
import { VmTable } from './vm-list-table'
import { useTableColumns } from './vm-table-columns'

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

  it.each([
    ['table (instance column)', () => <Table vms={[nodeVm]} />],
    ['drawer', () => <Drawer vm={nodeVm} />],
  ] as const)('%s', (_name, layout) => {
    const hidden = render(HIDDEN, layout())
    const admin = render(ADMIN, layout())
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

  it('the brief list never carries node names, whatever the capability', () => {
    for (const caps of [HIDDEN, ADMIN]) {
      const list = render(caps, <Brief vms={[nodeVm]} />)
      expect(list).not.toContain(NODE_NAME)
      expect(list).not.toContain(NODE_ID)
    }
  })

  it.each([
    ['table', (vm: Vm) => <Table scope='gemini' vms={[vm]} />],
    ['brief list', (vm: Vm) => <Brief vms={[vm]} />],
    ['drawer', (vm: Vm) => <Drawer vm={vm} />],
  ] as const)('%s never shows the raw plan when hidden', (_name, layout) => {
    expect(render(HIDDEN, layout(geminiVm(true)))).not.toContain('Ultra')
    expect(render(ADMIN, layout(geminiVm(false)))).toContain('Ultra')
  })
})

describe('#4888 review leftovers', () => {
  it('NodeChip hides the node id without revealNode', () => {
    const hidden = render(HIDDEN, <NodeChip nodeId={NODE_ID} />)
    expect(hidden).not.toContain(NODE_ID)
    expect(render(ADMIN, <NodeChip nodeId={NODE_ID} />)).toContain(NODE_ID)
  })

  it('a local proxy carrying node_name stays generic when the caller hides nodes', () => {
    const proxy = {
      id: 'px-local',
      kind: 'local',
      host: 'local',
      node_name: NODE_NAME,
      node_id: NODE_ID,
    }
    const hidden = proxyHostLabel(
      proxy,
      localProxyOptsFromProxy(proxy, { revealNode: false })
    )
    expect(hidden).toBe('local代理')
    expect(proxyHostLabel(proxy, localProxyOptsFromProxy(proxy))).toContain(
      NODE_NAME
    )
  })

  it('plan_hidden Gemini env does not infer Business from the leftover plan', () => {
    const env = {
      auth_method: 'oauth' as const,
      account: { plan: 'Workspace Business', plan_id: 'ws-gemini-teams-tier' },
    }
    expect(isGeminiQuotaUnprobeable(env)).toBe(true)
    expect(isGeminiQuotaUnprobeable({ ...env, plan_hidden: true })).toBe(false)
  })

  it('plan_hidden Codex slot keeps the paid tier out of the expiry title', () => {
    const now = new Date(2026, 11, 1).getTime()
    const vm: Vm = {
      id: 'gpt-01',
      platform: 'openai',
      has_token: true,
      plan_type: 'promax',
      chatgpt_subscription_active_until: new Date(2026, 10, 26).toISOString(),
    }
    expect(resolveSubscriptionExpiry(vm, now)?.staleOauthCycle).toBe(true)
    const hidden = resolveSubscriptionExpiry({ ...vm, plan_hidden: true }, now)
    expect(hidden?.staleOauthCycle).toBeFalsy()
    expect(hidden?.title).not.toMatch(/Pro|付费套餐/)
  })
})
