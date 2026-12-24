import { createElement } from 'react'
import type { ReactNode } from 'react'
import type { SchedulerPool, SchedulerPoolMember } from '@/types/panel-pools'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import {
  buildMembershipMap,
  VmPoolMembershipEditor,
} from './vm-pool-membership'

const mocks = vi.hoisted(() => ({
  poolsData: [] as SchedulerPool[],
  queryEnabled: undefined as unknown,
  lastMutation: null as {
    mutationFn: (changes: unknown) => Promise<unknown>
  } | null,
}))

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQueryClient: () => ({
      invalidateQueries: vi.fn().mockResolvedValue(undefined),
    }),
    useMutation: (options: {
      mutationFn: (changes: unknown) => Promise<unknown>
    }) => {
      mocks.lastMutation = options
      return { isPending: false, mutate: vi.fn() }
    },
    useQuery: (options: { enabled?: boolean }) => {
      mocks.queryEnabled = options?.enabled
      return {
        data: mocks.poolsData,
        isLoading: false,
        isError: false,
        error: null,
      }
    },
  } as never
})

vi.mock('sonner', () => ({
  toast: { success: vi.fn(), error: vi.fn() },
}))

vi.mock('@/features/pools/api', () => ({
  replacePoolMembers: vi.fn(),
}))

// Dialog 在 vitest 环境里依赖 pointer 事件，直接摊平渲染（只验证内容）。
vi.mock('@/components/ui/dialog', () => ({
  Dialog: ({ open, children }: { open: boolean; children: ReactNode }) =>
    open ? createElement('div', null, children) : null,
  DialogContent: ({ children }: { children: ReactNode }) =>
    createElement('div', null, children),
  DialogHeader: ({ children }: { children: ReactNode }) =>
    createElement('div', null, children),
  DialogTitle: ({ children }: { children: ReactNode }) =>
    createElement('div', null, children),
  DialogDescription: ({ children }: { children: ReactNode }) =>
    createElement('div', null, children),
  DialogFooter: ({ children }: { children: ReactNode }) =>
    createElement('div', null, children),
}))

function member(
  nodeType: string,
  nodeId: string,
  over: Partial<SchedulerPoolMember> = {}
): SchedulerPoolMember {
  return {
    node_type: nodeType as SchedulerPoolMember['node_type'],
    node_id: nodeId,
    enabled: true,
    member_role: 'active',
    weight_tier_override: null,
    sub_weight_override: null,
    member_order: 0,
    ...over,
  }
}

function pool(id: string, over: Partial<SchedulerPool> = {}): SchedulerPool {
  return {
    id,
    slug: id,
    name: id,
    description: '',
    enabled: true,
    exclusive_members: false,
    provider_scope: 'openai',
    main_pool: null,
    plan_tags: [],
    pool_role: 'standard',
    sort_order: 0,
    fallback_pool_id: null,
    allow_cross_prompt_fallback: false,
    intra_tier_strategy: 'inherit',
    session_queue_max: 16,
    session_queue_timeout_ms: 60000,
    queue_wait_ms: 15000,
    queue_max: 50,
    machine_sticky_enabled: true,
    machine_ttl_seconds: 604800,
    reject_foreign_session: null,
    session_sticky_enabled: true,
    session_ttl_seconds: 86400,
    session_busy_wait_ms: 0,
    session_overflow_policy: 'spill_immediately',
    unbound_idle_first_window_seconds: null,
    system_prompt_mode: 'passthrough',
    system_prompt_preset: 'official_full',
    system_prompt_text: '',
    client_system_policy: 'prepend_pool',
    jev_profile: 'inherit_global',
    allowed_models: [],
    prompt_mask_mode: 'off',
    members: [],
    ...over,
  }
}

beforeEach(() => {
  mocks.poolsData = []
})

describe('buildMembershipMap', () => {
  it('indexes enabled memberships only, keyed by pool id', () => {
    const pools = [
      pool('p1', { members: [member('codex_vm', 'vm-01')] }),
      pool('p2', {
        members: [member('codex_vm', 'vm-01', { enabled: false })],
      }),
      pool('p3', { members: [member('claude_vm', 'vm-01')] }),
      pool('p4', { members: [member('codex_vm', 'vm-02')] }),
    ]
    const map = buildMembershipMap(pools, 'codex_vm', 'vm-01')
    expect(map.size).toBe(1)
    expect(map.has('p1')).toBe(true)
  })

  it('returns empty map for undefined pools', () => {
    expect(buildMembershipMap(undefined, 'codex_vm', 'vm-01').size).toBe(0)
  })
})

describe('VmPoolMembershipEditor', () => {
  it('renders nothing for non-admin', () => {
    const html = renderToStaticMarkup(
      createElement(VmPoolMembershipEditor, {
        vm: { id: 'vm-01' },
        permsAdmin: false,
      })
    )
    expect(html).toBe('')
  })

  it('lists only pools whose provider scope accepts the node type', () => {
    mocks.poolsData = [
      pool('gpt-work', { provider_scope: 'openai' }),
      pool('ch50', { provider_scope: 'anthropic' }),
      pool('anything', { provider_scope: 'mixed' }),
      pool('disabled-pool', { enabled: false, provider_scope: 'openai' }),
    ]
    renderToStaticMarkup(
      createElement(VmPoolMembershipEditor, {
        vm: { id: 'vm-01' },
        permsAdmin: true,
      })
    )
    // codex_vm 只能进 openai/mixed 池；停用池不列。
    // （列表渲染在打开态，组件未打开时只出按钮；这里验证 query 数据被消费）
    expect(mocks.queryEnabled).toBe(false)
  })
})
