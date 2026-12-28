import {
  createElement,
  type ButtonHTMLAttributes,
  type ElementType,
  type InputHTMLAttributes,
  type ReactNode,
  type TextareaHTMLAttributes,
} from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { SchedulerPool } from '@/types/panel-pools'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiError } from '@/lib/api'
import type { GeminiInventory } from '@/features/import/gemini-environments'
import { geminiInventoryOptions } from '@/features/import/gemini-operations'
import { vmsListQueryOptions } from '@/features/vm/queries'
import {
  listSchedulerPools,
  POOLS_BACKEND_NOT_READY,
  replacePoolMembers,
  updateSchedulerPool,
} from './api'
import { PoolDetailPage } from './detail-page'
import { PoolsListPage } from './list-page'
import {
  PoolMembersTab,
  isPoolMemberUnavailable,
  shouldResetPoolMembersDraft,
  toPercentUsed,
} from './members-tab'
import { shouldResetPoolDraft } from './pool-rules'
import {
  SCHEDULER_POOLS_KEY,
  SCHEDULER_STICKY_KEY,
  schedulerPoolDetailKey,
  schedulerPoolDetailQueryOptions,
  schedulerPoolsQueryOptions,
  schedulerStickyQueryOptions,
} from './queries'

const detailMock = vi.hoisted(() => ({
  enabled: false,
  qc: undefined as QueryClient | undefined,
  values: [] as unknown[],
  refs: [] as Array<{ current: unknown }>,
  cursor: 0,
  refCursor: 0,
  effects: [] as Array<() => void | (() => void)>,
  blocker: undefined as
    { enableBeforeUnload?: boolean; shouldBlockFn?: () => boolean } | undefined,
  onTabChange: undefined as ((next: string) => void) | undefined,
  textareas: [] as Array<TextareaHTMLAttributes<HTMLTextAreaElement>>,
  inputs: [] as Array<InputHTMLAttributes<HTMLInputElement>>,
  buttons: [] as Array<ButtonHTMLAttributes<HTMLButtonElement>>,
  forms: [] as Array<{
    onSubmit?: (e: { preventDefault: () => void }) => void
  }>,
  dialogOnOpenChange: undefined as ((v: boolean) => void) | undefined,
  confirmProps: [] as Array<Record<string, unknown>>,
}))

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: (options: { queryKey: readonly unknown[] }) => {
      if (detailMock.enabled && detailMock.qc) {
        const data = detailMock.qc.getQueryData(options.queryKey)
        return {
          data,
          isLoading: false,
          isPending: data === undefined,
          isError: false,
          error: null,
          isFetching: false,
          refetch: vi.fn(),
        }
      }
      return actual.useQuery(options as never)
    },
  }
})

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!detailMock.enabled) return actual.useState(initial)
      const index = detailMock.cursor++
      if (index >= detailMock.values.length) {
        detailMock.values[index] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        detailMock.values[index],
        (next: unknown) => {
          detailMock.values[index] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(detailMock.values[index])
              : next
        },
      ]
    },
    useRef: (initial: unknown) => {
      if (!detailMock.enabled) return actual.useRef(initial)
      const index = detailMock.refCursor++
      detailMock.refs[index] ??= { current: initial }
      return detailMock.refs[index]
    },
    useEffect: (effect: () => void | (() => void)) => {
      if (!detailMock.enabled) return actual.useEffect(effect)
      detailMock.effects.push(effect)
    },
  }
})

function capturePoolControls<Rest extends unknown[], Result>(
  jsx: (type: ElementType, props: unknown, ...rest: Rest) => Result
) {
  return (type: ElementType, props: unknown, ...rest: Rest) => {
    if (detailMock.enabled) {
      if (type === 'textarea') {
        detailMock.textareas.push(
          props as TextareaHTMLAttributes<HTMLTextAreaElement>
        )
      } else if (type === 'input') {
        detailMock.inputs.push(props as InputHTMLAttributes<HTMLInputElement>)
      } else if (type === 'button') {
        detailMock.buttons.push(
          props as ButtonHTMLAttributes<HTMLButtonElement>
        )
      } else if (type === 'form') {
        detailMock.forms.push(
          props as { onSubmit?: (e: { preventDefault: () => void }) => void }
        )
      } else if (
        props &&
        typeof props === 'object' &&
        'onValueChange' in props &&
        'className' in props &&
        (props as { className?: string }).className === 'space-y-4'
      ) {
        detailMock.onTabChange = (
          props as { onValueChange?: (next: string) => void }
        ).onValueChange
      }
    }
    return jsx(type, props, ...rest)
  }
}

vi.mock('react/jsx-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react/jsx-runtime')>()
  return {
    ...actual,
    jsx: capturePoolControls(actual.jsx),
    jsxs: capturePoolControls(actual.jsxs),
  }
})

vi.mock('react/jsx-dev-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react/jsx-dev-runtime')>()
  return {
    ...actual,
    jsxDEV: capturePoolControls(actual.jsxDEV),
  }
})

vi.mock('@/components/ui/tabs', () => {
  let currentTab = 'members'
  return {
    Tabs: ({
      value,
      onValueChange,
      children,
      className,
    }: {
      value?: string
      onValueChange?: (next: string) => void
      children?: ReactNode
      className?: string
    }) => {
      currentTab = value || 'members'
      if (detailMock.enabled && onValueChange) {
        detailMock.onTabChange = onValueChange
      }
      return createElement('div', { 'data-slot': 'tabs', className }, children)
    },
    TabsList: ({
      children,
      className,
    }: {
      children?: ReactNode
      className?: string
    }) =>
      createElement(
        'div',
        { role: 'tablist', 'data-slot': 'tabs-list', className },
        children
      ),
    TabsTrigger: ({
      value,
      children,
      className,
    }: {
      value: string
      children?: ReactNode
      className?: string
    }) =>
      createElement(
        'button',
        {
          type: 'button',
          role: 'tab',
          'data-slot': 'tabs-trigger',
          'data-state': currentTab === value ? 'active' : 'inactive',
          className,
        },
        children
      ),
    TabsContent: ({
      value,
      forceMount,
      hidden,
      children,
      className,
    }: {
      value: string
      forceMount?: boolean
      hidden?: boolean
      children?: ReactNode
      className?: string
    }) => {
      const active = currentTab === value
      if (!active && !forceMount) return null
      return createElement(
        'div',
        {
          role: 'tabpanel',
          'data-slot': 'tabs-content',
          'data-state': active ? 'active' : 'inactive',
          'data-force-mount': String(Boolean(forceMount)),
          hidden: Boolean(hidden),
          className,
        },
        children
      )
    },
  }
})

vi.mock('./pool-form-dialog', () => ({
  PoolFormDialog: () => null,
}))

vi.mock('@/components/confirm-dialog', () => ({
  ConfirmDialog: (props: Record<string, unknown>) => {
    if (detailMock.enabled && props.open) {
      detailMock.confirmProps.push(props)
    }
    return null
  },
}))

vi.mock('@/components/ui/dialog', () => ({
  Dialog: ({
    open,
    onOpenChange,
    children,
  }: {
    open?: boolean
    onOpenChange?: (v: boolean) => void
    children?: ReactNode
  }) => {
    if (detailMock.enabled && onOpenChange) {
      detailMock.dialogOnOpenChange = onOpenChange
    }
    return open
      ? createElement('div', { 'data-slot': 'dialog' }, children)
      : null
  },
  DialogContent: ({ children }: { children?: ReactNode }) =>
    createElement('div', { role: 'dialog' }, children),
  DialogDescription: ({ children }: { children?: ReactNode }) =>
    createElement('p', null, children),
  DialogFooter: ({ children }: { children?: ReactNode }) =>
    createElement('div', null, children),
  DialogHeader: ({ children }: { children?: ReactNode }) =>
    createElement('div', null, children),
  DialogTitle: ({ children }: { children?: ReactNode }) =>
    createElement('h2', null, children),
}))

vi.mock('@/components/ui/select', () => ({
  Select: ({ children }: { children?: ReactNode }) =>
    createElement('div', null, children),
  SelectTrigger: ({ children }: { children?: ReactNode }) =>
    createElement('div', null, children),
  SelectValue: () => null,
  SelectContent: ({ children }: { children?: ReactNode }) =>
    createElement('div', null, children),
  SelectItem: ({ value, children }: { value?: string; children?: ReactNode }) =>
    createElement('div', { 'data-value': value }, children),
}))

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children, to }: { children?: ReactNode; to?: string }) =>
    createElement('a', { href: String(to || '#') }, children),
  useNavigate: () => vi.fn(),
  useParams: () => ({ poolId: 'pool-draft-1' }),
  useBlocker: (opts: {
    enableBeforeUnload?: boolean
    shouldBlockFn?: () => boolean
  }) => {
    detailMock.blocker = opts
  },
  useRouter: () => ({ history: { go: vi.fn() } }),
}))
const calls: string[] = []
let next: (path?: string, init?: RequestInit) => unknown = () => ({ pools: [] })

vi.mock('@/lib/api', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/lib/api')>()
  return {
    ...actual,
    api: vi.fn(async (path: string, init?: RequestInit) => {
      calls.push(path)
      return next(path, init)
    }),
  }
})

describe('listSchedulerPools', () => {
  beforeEach(() => {
    calls.length = 0
  })

  it('reads only /api/panel/pools (single source of truth) and normalizes provider-aware prompt defaults', async () => {
    next = () => ({
      pools: [
        { id: 'p1', provider_scope: 'anthropic' },
        { id: 'p2', provider_scope: 'openai' },
        { id: 'p3', provider_scope: 'gemini' },
      ],
    })
    const pools = await listSchedulerPools()
    expect(pools.map((p) => p.provider_scope)).toEqual([
      'anthropic',
      'openai',
      'google',
    ])
    expect(pools.map((p) => p.system_prompt_mode)).toEqual([
      'inherit_global',
      'passthrough',
      'passthrough',
    ])
    expect(calls).toEqual(['/api/panel/pools'])
  })

  it('surfaces 404 as backend-not-ready instead of falling back to /vm-pools', async () => {
    next = () => {
      throw new ApiError('not found', 404)
    }
    await expect(listSchedulerPools()).rejects.toThrow(POOLS_BACKEND_NOT_READY)
    expect(calls).toEqual(['/api/panel/pools'])
  })

  it('disables background polling when interval is enabled and keeps query key helpers consistent', () => {
    const listPoll = schedulerPoolsQueryOptions(10_000)
    expect(listPoll.queryKey).toEqual(SCHEDULER_POOLS_KEY)
    expect(listPoll.refetchInterval).toBe(10_000)
    expect(listPoll.refetchIntervalInBackground).toBe(false)
    expect(listPoll.refetchOnWindowFocus).toBe(false)

    const detailPoll = schedulerPoolDetailQueryOptions('pool-1', 8_000)
    expect(detailPoll.queryKey).toEqual(schedulerPoolDetailKey('pool-1'))
    expect(detailPoll.refetchInterval).toBe(8_000)
    expect(detailPoll.refetchIntervalInBackground).toBe(false)
    expect(detailPoll.refetchOnWindowFocus).toBe(false)

    const sticky = schedulerStickyQueryOptions({ pool_id: 'pool-1' })
    expect(sticky.queryKey.slice(0, 2)).toEqual(SCHEDULER_STICKY_KEY)
  })

  it('normalizes inherit/null/empty intra_tier_strategy to inherit while preserving explicit legacy strategies, and PATCHes inherit cleanly', async () => {
    next = () => ({
      pools: [
        { id: 'p-default', provider_scope: 'anthropic' },
        { id: 'p-null', provider_scope: 'openai', intra_tier_strategy: null },
        {
          id: 'p-inherit',
          provider_scope: 'google',
          intra_tier_strategy: 'inherit',
        },
        {
          id: 'p-legacy',
          provider_scope: 'anthropic',
          intra_tier_strategy: 'least_inflight_swrr',
        },
        {
          id: 'p-fill',
          provider_scope: 'mixed',
          intra_tier_strategy: 'fill',
        },
      ],
    })
    const pools = await listSchedulerPools()
    expect(pools.map((p) => p.intra_tier_strategy)).toEqual([
      'inherit',
      'inherit',
      'inherit',
      'least_inflight_swrr',
      'fill',
    ])

    let capturedBody: string | undefined
    next = (_path?: string, init?: RequestInit) => {
      capturedBody = String(init?.body || '')
      return {
        pool: {
          id: 'p-legacy',
          provider_scope: 'anthropic',
          intra_tier_strategy: 'inherit',
          unbound_idle_first_window_seconds: 180,
        },
      }
    }
    const updated = await updateSchedulerPool('p-legacy', {
      intra_tier_strategy: 'inherit',
      unbound_idle_first_window_seconds: 180,
    })
    expect(JSON.parse(capturedBody || '{}')).toEqual({
      intra_tier_strategy: 'inherit',
      unbound_idle_first_window_seconds: 180,
    })
    expect(updated.intra_tier_strategy).toBe('inherit')
    expect(updated.unbound_idle_first_window_seconds).toBe(180)
  })

  it('asks before moving old accounts into zero inject and resends only once confirmed', async () => {
    const confirm = vi.fn<(message?: string) => boolean>()
    vi.stubGlobal('window', { confirm })
    const sent: Array<Record<string, unknown>> = []
    next = (_path?: string, init?: RequestInit) => {
      const body = JSON.parse(String(init?.body))
      sent.push(body)
      if (body.confirm_legacy_persona_switch !== true)
        throw new ApiError('blocked', 409, 'legacy_persona_switch_blocked')
      return { pool: { id: 'p-zero', provider_scope: 'anthropic' } }
    }
    try {
      confirm.mockReturnValueOnce(false)
      await expect(replacePoolMembers('p-zero', [])).rejects.toThrow('已取消')
      expect(sent).toEqual([{ members: [] }])

      sent.length = 0
      confirm.mockReturnValue(true)
      const patch = { system_prompt_mode: 'zero_inject' }
      await replacePoolMembers('p-zero', [])
      await updateSchedulerPool('p-zero', patch)
      expect(sent).toEqual([
        { members: [] },
        { members: [], confirm_legacy_persona_switch: true },
        patch,
        { ...patch, confirm_legacy_persona_switch: true },
      ])

      confirm.mockClear()
      next = () => {
        throw new ApiError('conflict', 409, 'pool_member_conflict')
      }
      await expect(replacePoolMembers('p-zero', [])).rejects.toThrow('conflict')
      expect(confirm).not.toHaveBeenCalled()
    } finally {
      vi.unstubAllGlobals()
    }
  })

  it('preserves foreign-session overrides and restores inheritance with null', async () => {
    for (const mode of ['off', 'observe', 'enforce', null]) {
      next = (_path?: string, init?: RequestInit) => {
        const patch = JSON.parse(String(init?.body))
        expect(patch).toEqual({ reject_foreign_session: mode })
        return {
          pool: { id: 'p-claude', provider_scope: 'anthropic', ...patch },
        }
      }
      const saved = await updateSchedulerPool('p-claude', {
        reject_foreign_session: mode,
      })
      expect(saved.reject_foreign_session).toBe(mode)
    }
  })

  it('renders 跟随全局 on PoolsListPage for inherit pools while keeping explicit labels', () => {
    const qc = new QueryClient({
      defaultOptions: { queries: { retry: 0 } },
    })
    qc.setQueryData(SCHEDULER_POOLS_KEY, [
      {
        id: 'pool-inherit-1',
        slug: 'pool-inherit-1',
        name: 'Inherit Pool',
        description: '',
        enabled: true,
        exclusive_members: false,
        provider_scope: 'anthropic',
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
        session_sticky_enabled: true,
        session_ttl_seconds: 86400,
        session_busy_wait_ms: 0,
        session_overflow_policy: 'spill_immediately',
        unbound_idle_first_window_seconds: null,
        system_prompt_mode: 'inherit_global',
        system_prompt_preset: 'official_full',
        system_prompt_text: '',
        client_system_policy: 'prepend_pool',
        jev_profile: 'inherit_global',
        prompt_mask_mode: 'inherit',
        allowed_models: [],
        members: [],
      },
      {
        id: 'pool-fill-1',
        slug: 'pool-fill-1',
        name: 'Fill Pool',
        description: '',
        enabled: true,
        exclusive_members: false,
        provider_scope: 'openai',
        plan_tags: [],
        pool_role: 'standard',
        sort_order: 1,
        fallback_pool_id: null,
        allow_cross_prompt_fallback: false,
        intra_tier_strategy: 'fill',
        session_queue_max: 16,
        session_queue_timeout_ms: 60000,
        queue_wait_ms: 15000,
        queue_max: 50,
        machine_sticky_enabled: true,
        machine_ttl_seconds: 604800,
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
        prompt_mask_mode: 'off',
        allowed_models: [],
        members: [],
      },
    ])
    qc.setQueryData(['panel', 'routing'], { pool: { strategy: 'cache_first' } })

    detailMock.enabled = true
    detailMock.qc = qc
    detailMock.values = []
    detailMock.refs = []
    detailMock.cursor = 0
    detailMock.refCursor = 0
    try {
      const html = renderToStaticMarkup(
        createElement(
          QueryClientProvider,
          { client: qc },
          createElement(PoolsListPage)
        )
      )
      expect(html).toContain('Inherit Pool')
      expect(html).toContain('跟随全局 · — 满了就换')
      expect(html).toContain('Fill Pool')
      expect(html).toContain('填充 · — 满了就换')
    } finally {
      detailMock.enabled = false
      detailMock.qc = undefined
      detailMock.values = []
      detailMock.refs = []
    }

    // Also render PoolDetailPage sticky tab (mocked Select renders all SelectItems) to verify '跟随全局' appears first and idle window is shown for 'inherit'
    qc.setQueryData(schedulerPoolDetailKey('pool-draft-1'), {
      id: 'pool-draft-1',
      slug: 'pool-draft-1',
      name: 'Inherit Detail Pool',
      description: '',
      enabled: true,
      exclusive_members: false,
      provider_scope: 'anthropic',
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
      session_sticky_enabled: true,
      session_ttl_seconds: 86400,
      session_busy_wait_ms: 0,
      session_overflow_policy: 'spill_immediately',
      unbound_idle_first_window_seconds: null,
      system_prompt_mode: 'inherit_global',
      system_prompt_preset: 'official_full',
      system_prompt_text: '',
      client_system_policy: 'prepend_pool',
      jev_profile: 'inherit_global',
      prompt_mask_mode: 'inherit',
      allowed_models: [],
      members: [],
    })
    detailMock.enabled = true
    detailMock.qc = qc
    detailMock.values = []
    detailMock.refs = []
    try {
      detailMock.cursor = 0
      detailMock.refCursor = 0
      renderToStaticMarkup(
        createElement(
          QueryClientProvider,
          { client: qc },
          createElement(PoolDetailPage)
        )
      )
      detailMock.onTabChange?.('sticky')
      detailMock.cursor = 0
      detailMock.refCursor = 0
      const stickyHtml = renderToStaticMarkup(
        createElement(
          QueryClientProvider,
          { client: qc },
          createElement(PoolDetailPage)
        )
      )
      expect(stickyHtml).toContain(
        '跟随全局（inherit · 沿用全局或对应平台默认策略）'
      )
      expect(stickyHtml).toContain('id="pool-idle-first-window"')
    } finally {
      detailMock.enabled = false
      detailMock.qc = undefined
      detailMock.values = []
      detailMock.refs = []
    }
  })
})

describe('PoolMembersTab member quota ratios, restricted state, and draft preservation', () => {
  it('converts 0..1 quota_util ratios to integer percents and keeps restricted slots out of unavailable', () => {
    expect(toPercentUsed(0.42)).toBe(42)
    expect(toPercentUsed(0.07)).toBe(7)
    expect(toPercentUsed(85)).toBe(85)
    expect(toPercentUsed(null)).toBeNull()

    expect(
      isPoolMemberUnavailable(
        { enabled: true, availability_state: 'available' },
        false
      )
    ).toBe(false)
    expect(
      isPoolMemberUnavailable(
        { enabled: true, availability_state: 'unavailable' },
        false
      )
    ).toBe(true)

    const qc = new QueryClient({
      defaultOptions: {
        queries: { retry: false, staleTime: Number.POSITIVE_INFINITY },
      },
    })
    const pool = {
      id: 'pool-claude',
      slug: 'claude-main',
      name: 'Claude Main',
      main_pool: 'anthropic',
      enabled: true,
      members: [
        {
          node_type: 'claude_vm',
          node_id: 'vm-rest-1',
          node_key: 'claude_vm:vm-rest-1',
          member_role: 'active',
          member_order: 0,
          weight_tier_override: null,
          sub_weight_override: null,
          enabled: true,
          healthy: false,
          availability_state: 'available',
          restricted: true,
          restrict_reasons: ['rate_limit'],
          quota_util_5h_pct: 0.42,
          quota_util_7d_pct: 0.07,
          inflight: 1,
          max_concurrency: 5,
          effective_weight_tier: 5,
          effective_sub_weight: 10,
        },
      ],
    } as unknown as SchedulerPool

    const html = renderToStaticMarkup(
      createElement(
        QueryClientProvider,
        { client: qc },
        createElement(PoolMembersTab, { pool, allPools: [pool] })
      )
    )

    expect(html).toContain('5H 42%')
    expect(html).toContain('7D 7%')
    expect(html).not.toContain('5H 0.42%')
    expect(html).not.toContain('不可用（已隔离，不接流量）')
  })

  it.each([
    { weekly: 1, utilization: 0.35 },
    { weekly: null, utilization: 0.01 },
  ])(
    'renders 1% weekly usage when the pool reports $weekly and VM utilization is $utilization',
    ({ weekly, utilization }) => {
      const qc = new QueryClient()
      qc.setQueryData(vmsListQueryOptions().queryKey, {
        pool_queue: undefined,
        main_pools: undefined,
        viewer_usage: null,
        items: [
          {
            id: 'vm-1',
            platform: 'openai',
            utilization_5h: 1,
            utilization_7d: utilization,
          },
        ],
      })
      const pool = {
        id: 'pool-codex',
        members: [
          {
            node_type: 'codex_vm',
            node_id: 'vm-1',
            enabled: true,
            quota_util_7d_pct: weekly,
          },
        ],
      } as unknown as SchedulerPool
      const html = renderToStaticMarkup(
        createElement(
          QueryClientProvider,
          { client: qc },
          createElement(PoolMembersTab, { pool, allPools: [pool] })
        )
      )
      expect(html).toContain('5H 100%')
      expect(html).toContain('7D 1%')
    }
  )

  it('shows Google members with the machine-page account status while other members keep scheduler reasons', () => {
    const qc = new QueryClient({
      defaultOptions: {
        queries: { retry: false, staleTime: Number.POSITIVE_INFINITY },
      },
    })
    // 与后端 envview 一致：unschedulable_reason 取 account_health 的原因或运行故障。
    const env = (
      id: string,
      reason: string,
      health: Record<string, unknown>
    ) => ({
      id,
      name: id,
      auth_state: 'authorized',
      auth_method: 'oauth',
      models: ['gemini-2.5-pro'],
      models_discovered: true,
      availability_state: 'unavailable',
      schedule_state: 'unschedulable',
      unschedulable_reason: reason,
      account_health: health,
    })
    qc.setQueryData(geminiInventoryOptions().queryKey, {
      environments: [
        env('g-quota', 'QUOTA_EXHAUSTED', {
          status: 'restricted',
          reason: 'QUOTA_EXHAUSTED',
        }),
        env('g-proxy', 'gemini_proxy_unavailable', {
          status: 'initializing',
          runtime_fault: 'gemini_proxy_unavailable',
        }),
      ],
    } as unknown as GeminiInventory)
    const member = (node_type: string, node_id: string) => ({
      node_type,
      node_id,
      node_key: `${node_type}:${node_id}`,
      member_role: 'active',
      enabled: true,
      healthy: false,
      availability_state: 'unavailable',
      unavailable_reasons: ['offline'],
      unschedulable_reason: 'offline',
    })
    const pool = {
      id: 'pool-mixed',
      slug: 'mixed',
      name: 'Mixed',
      enabled: true,
      members: [
        member('gemini_env', 'g-quota'),
        member('gemini_env', 'g-proxy'),
        member('claude_vm', 'vm-off'),
      ],
    } as unknown as SchedulerPool

    const html = renderToStaticMarkup(
      createElement(
        QueryClientProvider,
        { client: qc },
        createElement(PoolMembersTab, { pool, allPools: [pool] })
      )
    )

    expect(html).toContain('受限 · 模型额度已用完')
    expect(html).toContain('运行故障 · 绑定代理不可用')
    // 只有 Claude 成员还显示调度器的粗粒度原因。
    expect(html.match(/不可用 · offline/g)).toHaveLength(1)
    expect(html.match(/已离线/g)).toHaveLength(1)
  })

  it('preserves unsaved member edits across same-pool live refetches while resetting on pool switch', () => {
    expect(
      shouldResetPoolMembersDraft({
        dirty: true,
        syncedPoolId: 'pool-a',
        nextPoolId: 'pool-a',
      })
    ).toBe(false)
    expect(
      shouldResetPoolMembersDraft({
        dirty: true,
        syncedPoolId: 'pool-a',
        nextPoolId: 'pool-b',
      })
    ).toBe(true)
    expect(
      shouldResetPoolMembersDraft({
        dirty: false,
        syncedPoolId: 'pool-a',
        nextPoolId: 'pool-a',
      })
    ).toBe(true)
    expect(
      shouldResetPoolDraft({
        dirty: true,
        syncedPoolId: 'pool-a',
        nextPoolId: 'pool-a',
      })
    ).toBe(false)
  })

  it('lazily mounts sticky/prompt tabs until first visit, syncs list->detail without false dirty, and preserves real user drafts across tab switches and polling', () => {
    const basePool = {
      id: 'pool-draft-1',
      slug: 'pool-draft-1',
      name: 'Draft Pool',
      description: '',
      enabled: true,
      exclusive_members: false,
      provider_scope: 'anthropic',
      plan_tags: [],
      pool_role: 'standard',
      sort_order: 0,
      fallback_pool_id: null,
      allow_cross_prompt_fallback: false,
      intra_tier_strategy: 'least_inflight_swrr',
      session_queue_max: 16,
      session_queue_timeout_ms: 60000,
      queue_wait_ms: 15000,
      queue_max: 50,
      machine_sticky_enabled: true,
      machine_ttl_seconds: 86400,
      session_sticky_enabled: true,
      session_ttl_seconds: 86400,
      session_busy_wait_ms: 0,
      session_overflow_policy: 'spill_immediately',
      system_prompt_mode: 'override',
      system_prompt_preset: 'official_full',
      system_prompt_text: 'list',
      client_system_policy: 'prepend_pool',
      jev_profile: 'inherit_global',
      prompt_mask_mode: 'inherit',
      allowed_models: [],
      members: [],
    } as unknown as SchedulerPool

    const qc = new QueryClient()
    // 1. 仅列表缓存先到：默认在成员页时，不提前挂载粘性与提示词页签，不触发额外粘性请求
    qc.setQueryData(SCHEDULER_POOLS_KEY, [basePool])

    detailMock.enabled = true
    detailMock.qc = qc
    detailMock.values = []
    detailMock.refs = []
    const confirmMock = vi.fn(() => false)
    vi.stubGlobal('window', { confirm: confirmMock })

    const renderDetail = () => {
      detailMock.cursor = 0
      detailMock.refCursor = 0
      detailMock.effects = []
      detailMock.textareas = []
      detailMock.inputs = []
      detailMock.buttons = []
      detailMock.forms = []
      detailMock.confirmProps = []
      const html = renderToStaticMarkup(
        createElement(
          QueryClientProvider,
          { client: qc },
          createElement(PoolDetailPage)
        )
      )
      for (const eff of detailMock.effects) eff()
      return html
    }

    try {
      const initialHtml = renderDetail()
      expect(initialHtml).toContain('成员与权重等级编排')
      expect(initialHtml).not.toContain('L2 设备粘性')
      expect(initialHtml).not.toContain(
        '选择 Anthropic 池级 System Prompt 策略'
      )
      expect(initialHtml).not.toContain('（有未保存修改）')
      expect(detailMock.blocker?.enableBeforeUnload).toBe(false)

      // 2. 先切到粘性页签与提示词页签（列表缓存），再让详情到达（无编辑）：应同步到详情值且不亮圆点
      detailMock.onTabChange?.('sticky')
      const stickyListHtml = renderDetail()
      expect(stickyListHtml).toContain('L2 设备粘性')
      expect(stickyListHtml).not.toContain('（有未保存修改）')

      detailMock.onTabChange?.('prompt')
      const promptListHtml = renderDetail()
      expect(promptListHtml).toContain('>list<')
      expect(promptListHtml).not.toContain('（有未保存修改）')

      const detailPool = {
        ...basePool,
        machine_ttl_seconds: 604800,
        system_prompt_text: 'server',
      } as unknown as SchedulerPool
      qc.setQueryData(schedulerPoolDetailKey('pool-draft-1'), detailPool)
      renderDetail()
      const syncedPromptHtml = renderDetail()
      expect(syncedPromptHtml).toContain('>server<')
      expect(syncedPromptHtml).not.toContain('bg-warn-4')
      expect(syncedPromptHtml).not.toContain('（有未保存修改）')
      expect(detailMock.blocker?.enableBeforeUnload).toBe(false)

      // 3. 真实编辑提示词 -> 亮起未保存圆点，离开拦截激活
      const promptTextarea = detailMock.textareas.find(
        (ta) => ta.id === 'prompt-body-textarea'
      )
      expect(promptTextarea).toBeDefined()
      promptTextarea?.onChange?.({ target: { value: 'user-draft' } } as never)
      renderDetail()
      const dirtyHtml = renderDetail()
      expect(dirtyHtml).toContain('bg-warn-4')
      expect(dirtyHtml).toContain('（有未保存修改）')
      expect(detailMock.blocker?.enableBeforeUnload).toBe(true)
      expect(detailMock.blocker?.shouldBlockFn?.()).toBe(true)
      expect(confirmMock).toHaveBeenCalledOnce()

      // 4. 切回成员页签 + 后台轮询更新到达 -> 提示词页签保持保活隐藏，返回后仍是用户草稿
      detailMock.onTabChange?.('members')
      const membersHtml = renderDetail()
      expect(membersHtml).toContain('user-draft')
      expect(membersHtml).toContain('data-state="inactive"')
      expect(membersHtml).toContain('hidden=""')

      qc.setQueryData(schedulerPoolDetailKey('pool-draft-1'), {
        ...detailPool,
        system_prompt_text: 'server-poll-2',
      })
      renderDetail()
      detailMock.onTabChange?.('prompt')
      const backToPromptHtml = renderDetail()
      expect(backToPromptHtml).toContain('>user-draft<')
      expect(backToPromptHtml).not.toContain('>server-poll-2<')
      expect(backToPromptHtml).toContain('bg-warn-4')
    } finally {
      vi.unstubAllGlobals()
      detailMock.enabled = false
      detailMock.qc = undefined
      detailMock.values = []
      detailMock.refs = []
    }
  })

  it('preserves edits made while save PATCH is in flight and keeps dirty badge/blocker active (prompt first->second, sticky cache_first 300->600)', async () => {
    const basePool = {
      id: 'pool-draft-1',
      slug: 'pool-draft-1',
      name: 'Draft Pool',
      description: '',
      enabled: true,
      exclusive_members: false,
      provider_scope: 'anthropic',
      plan_tags: [],
      pool_role: 'standard',
      sort_order: 0,
      fallback_pool_id: null,
      allow_cross_prompt_fallback: false,
      intra_tier_strategy: 'cache_first',
      unbound_idle_first_window_seconds: 120,
      session_queue_max: 16,
      session_queue_timeout_ms: 60000,
      queue_wait_ms: 15000,
      queue_max: 50,
      machine_sticky_enabled: true,
      machine_ttl_seconds: 86400,
      session_sticky_enabled: true,
      session_ttl_seconds: 86400,
      session_busy_wait_ms: 0,
      session_overflow_policy: 'spill_immediately',
      system_prompt_mode: 'override',
      system_prompt_preset: 'official_full',
      system_prompt_text: 'init',
      client_system_policy: 'prepend_pool',
      jev_profile: 'inherit_global',
      prompt_mask_mode: 'inherit',
      allowed_models: [],
      members: [],
    } as unknown as SchedulerPool

    const qc = new QueryClient({
      defaultOptions: { queries: { retry: 0 } },
    })
    qc.setQueryData(schedulerPoolDetailKey('pool-draft-1'), basePool)

    detailMock.enabled = true
    detailMock.qc = qc
    detailMock.values = []
    detailMock.refs = []
    vi.stubGlobal('window', { confirm: vi.fn(() => false) })

    const renderDetail = () => {
      detailMock.cursor = 0
      detailMock.refCursor = 0
      detailMock.effects = []
      detailMock.textareas = []
      detailMock.inputs = []
      detailMock.buttons = []
      detailMock.forms = []
      detailMock.confirmProps = []
      const html = renderToStaticMarkup(
        createElement(
          QueryClientProvider,
          { client: qc },
          createElement(PoolDetailPage)
        )
      )
      for (const eff of detailMock.effects) eff()
      return html
    }

    const flushMicrotasks = async () => {
      for (let i = 0; i < 6; i++) await Promise.resolve()
    }

    const originalNext = next
    try {
      // A. 提示词页签：提交 first，PATCH 未返回前继续输入 second，放行 first 响应及后续 GET 后仍保留 second
      renderDetail()
      detailMock.onTabChange?.('prompt')
      renderDetail()

      const promptTa = detailMock.textareas.find(
        (ta) => ta.id === 'prompt-body-textarea'
      )
      expect(promptTa).toBeDefined()
      promptTa?.onChange?.({ target: { value: 'first' } } as never)
      renderDetail()

      let resolvePromptPatch!: (v: unknown) => void
      const promptPatchPromise = new Promise((r) => {
        resolvePromptPatch = r
      })
      next = (_path?: string, init?: RequestInit) =>
        init?.method === 'PATCH'
          ? promptPatchPromise
          : { pool: { ...basePool, system_prompt_text: 'first' } }

      const savePromptBtn = detailMock.buttons.find((b) =>
        renderToStaticMarkup(createElement('span', null, b.children)).includes(
          '保存模型与 Prompt 策略'
        )
      )
      expect(savePromptBtn).toBeDefined()
      expect(savePromptBtn?.disabled).toBe(false)
      savePromptBtn?.onClick?.({} as never)

      const promptTaInFlight = detailMock.textareas.find(
        (ta) => ta.id === 'prompt-body-textarea'
      )
      promptTaInFlight?.onChange?.({ target: { value: 'second' } } as never)
      renderDetail()

      resolvePromptPatch({
        pool: { ...basePool, system_prompt_text: 'first' },
      })
      await flushMicrotasks()

      const promptAfterHtml = renderDetail()
      expect(promptAfterHtml).toContain('>second<')
      expect(promptAfterHtml).not.toContain('>first<')
      expect(promptAfterHtml).toContain('bg-warn-4')
      expect(promptAfterHtml).toContain('（有未保存修改）')
      expect(detailMock.blocker?.enableBeforeUnload).toBe(true)

      // B. 粘性页签（独立实例）：cache_first 空闲窗口提交 300，PATCH 未返回前改为 600，放行 300 响应及后续 GET 后仍保留 600
      const stickyQc = new QueryClient({
        defaultOptions: { queries: { retry: 0 } },
      })
      stickyQc.setQueryData(schedulerPoolDetailKey('pool-draft-1'), basePool)
      detailMock.qc = stickyQc
      detailMock.values = []
      detailMock.refs = []
      next = originalNext
      const renderStickyDetail = () => {
        detailMock.cursor = 0
        detailMock.refCursor = 0
        detailMock.effects = []
        detailMock.textareas = []
        detailMock.inputs = []
        detailMock.buttons = []
        const html = renderToStaticMarkup(
          createElement(
            QueryClientProvider,
            { client: stickyQc },
            createElement(PoolDetailPage)
          )
        )
        for (const eff of detailMock.effects) eff()
        return html
      }

      renderStickyDetail()
      detailMock.onTabChange?.('sticky')
      renderStickyDetail()

      const idleInput = detailMock.inputs.find(
        (el) => el.id === 'pool-idle-first-window'
      )
      expect(idleInput).toBeDefined()
      idleInput?.onChange?.({ target: { value: '300' } } as never)
      renderStickyDetail()

      let resolveStickyPatch!: (v: unknown) => void
      const stickyPatchPromise = new Promise((r) => {
        resolveStickyPatch = r
      })
      next = (_path?: string, init?: RequestInit) =>
        init?.method === 'PATCH'
          ? stickyPatchPromise
          : {
              pool: {
                ...basePool,
                unbound_idle_first_window_seconds: 300,
              },
            }

      const saveStickyBtn = detailMock.buttons.find((b) =>
        renderToStaticMarkup(createElement('span', null, b.children)).includes(
          '保存策略更改'
        )
      )
      expect(saveStickyBtn).toBeDefined()
      expect(saveStickyBtn?.disabled).toBe(false)
      saveStickyBtn?.onClick?.({} as never)

      const idleInputInFlight = detailMock.inputs.find(
        (el) => el.id === 'pool-idle-first-window'
      )
      idleInputInFlight?.onChange?.({ target: { value: '600' } } as never)
      renderStickyDetail()

      resolveStickyPatch({
        pool: {
          ...basePool,
          unbound_idle_first_window_seconds: 300,
        },
      })
      await flushMicrotasks()

      const stickyAfterHtml = renderStickyDetail()
      expect(stickyAfterHtml).toContain('value="600"')
      expect(stickyAfterHtml).not.toContain('value="300"')
      expect(stickyAfterHtml).toContain('bg-warn-4')
      expect(stickyAfterHtml).toContain('（有未保存修改）')
      expect(detailMock.blocker?.enableBeforeUnload).toBe(true)
    } finally {
      next = originalNext
      vi.unstubAllGlobals()
      detailMock.enabled = false
      detailMock.qc = undefined
      detailMock.values = []
      detailMock.refs = []
      detailMock.confirmProps = []
    }
  })

  it('preserves in-flight member sub_weight edits across concurrent PUT resolution, requires confirm before removing member, and keeps distinct DOM ids for punctuation keys', async () => {
    const memberA = {
      node_type: 'claude_vm',
      node_id: 'vm-1:a',
      name: 'Node Colon A',
      member_role: 'active',
      enabled: true,
      weight_tier_override: null,
      sub_weight_override: 2,
      prompt_mask_override: null,
      member_order: 0,
      effective_weight_tier: 5,
    }
    const memberB = {
      ...memberA,
      node_id: 'vm-1_a',
      name: 'Node Underscore A',
      member_order: 1,
    }
    const basePool = {
      id: 'pool-draft-1',
      name: 'Member Draft Pool',
      slug: 'member-draft-pool',
      description: '',
      enabled: true,
      exclusive_members: false,
      provider_scope: 'anthropic',
      plan_tags: [],
      pool_role: 'standard',
      sort_order: 0,
      fallback_pool_id: null,
      allow_cross_prompt_fallback: false,
      intra_tier_strategy: 'least_inflight_swrr',
      session_queue_max: 16,
      session_queue_timeout_ms: 60000,
      queue_wait_ms: 15000,
      queue_max: 50,
      machine_sticky_enabled: true,
      machine_ttl_seconds: 604800,
      session_sticky_enabled: true,
      session_ttl_seconds: 86400,
      session_overflow_policy: 'spill_immediately',
      session_busy_wait_ms: 0,
      unbound_idle_first_window_seconds: null,
      system_prompt_mode: 'inherit_global',
      system_prompt_preset: 'official_full',
      system_prompt_text: '',
      client_system_policy: 'prepend_pool',
      jev_profile: 'inherit_global',
      prompt_mask_mode: 'inherit',
      allowed_models: [],
      members: [memberA, memberB],
    } as unknown as SchedulerPool

    const qc = new QueryClient({
      defaultOptions: { queries: { retry: 0 } },
    })
    qc.setQueryData(schedulerPoolDetailKey('pool-draft-1'), basePool)

    detailMock.enabled = true
    detailMock.qc = qc
    detailMock.values = []
    detailMock.refs = []
    vi.stubGlobal('window', {
      confirm: vi.fn(() => false),
      setTimeout,
      clearTimeout,
    })

    const renderMembersDetail = () => {
      detailMock.cursor = 0
      detailMock.refCursor = 0
      detailMock.effects = []
      detailMock.textareas = []
      detailMock.inputs = []
      detailMock.buttons = []
      detailMock.forms = []
      detailMock.confirmProps = []
      const html = renderToStaticMarkup(
        createElement(
          QueryClientProvider,
          { client: qc },
          createElement(PoolDetailPage)
        )
      )
      for (const eff of detailMock.effects) eff()
      return html
    }

    const flushMicrotasks = async () => {
      for (let i = 0; i < 6; i++) await Promise.resolve()
    }

    const originalNext = next
    try {
      const initialHtml = renderMembersDetail()
      const ids = Array.from(
        initialHtml.matchAll(/id="(pool-member-subweight-[^"]+)"/g),
        (m) => m[1]
      )
      expect(ids).toHaveLength(2)
      expect(new Set(ids).size).toBe(2)

      // 删除按钮打开二次确认，未确认前草稿仍保留两项成员
      const rmBtn = detailMock.buttons.find(
        (b) => b['aria-label'] === '移除成员 Node Colon A'
      )
      expect(rmBtn).toBeDefined()
      rmBtn?.onClick?.({} as never)
      const afterClickRm = renderMembersDetail()
      expect(afterClickRm).toContain('Node Colon A')
      expect(detailMock.confirmProps).toHaveLength(1)
      expect(detailMock.confirmProps[0]?.title).toBe('移除成员 · Node Colon A')
      expect(detailMock.confirmProps[0]?.destructive).toBe(true)
      ;(
        detailMock.confirmProps[0]?.onOpenChange as
          ((v: boolean) => void) | undefined
      )?.(false)
      renderMembersDetail()

      // 修改第 1 个成员同级权重 2 -> 3，提交 PUT 挂起期间继续改为 4
      const weightInput = detailMock.inputs.find((el) => el.id === ids[0])
      expect(weightInput).toBeDefined()
      weightInput?.onChange?.({ target: { value: '3' } } as never)
      renderMembersDetail()

      let resolvePut!: (v: unknown) => void
      const putPromise = new Promise((r) => {
        resolvePut = r
      })
      next = (_path?: string, init?: RequestInit) =>
        init?.method === 'PUT'
          ? putPromise
          : {
              pool: {
                ...basePool,
                members: [{ ...memberA, sub_weight_override: 3 }, memberB],
              },
            }

      const saveBtn = detailMock.buttons.find((b) =>
        renderToStaticMarkup(createElement('span', null, b.children)).includes(
          '保存编排'
        )
      )
      expect(saveBtn).toBeDefined()
      saveBtn?.onClick?.({} as never)

      const weightInFlight = detailMock.inputs.find((el) => el.id === ids[0])
      weightInFlight?.onChange?.({ target: { value: '4' } } as never)
      renderMembersDetail()

      resolvePut({
        pool: {
          ...basePool,
          members: [{ ...memberA, sub_weight_override: 3 }, memberB],
        },
      })
      await flushMicrotasks()

      const afterHtml = renderMembersDetail()
      expect(afterHtml).toContain(`id="${ids[0]}"`)
      expect(afterHtml).toContain('value="4"')
      expect(afterHtml).toContain('bg-warn-4')
      expect(afterHtml).toContain('（有未保存修改）')
      expect(detailMock.blocker?.enableBeforeUnload).toBe(true)
    } finally {
      next = originalNext
      vi.unstubAllGlobals()
      detailMock.enabled = false
      detailMock.qc = undefined
      detailMock.values = []
      detailMock.refs = []
      detailMock.confirmProps = []
    }
  })

  it('prevents search Enter form submission with IME guard, keeps numeric drafts empty while typing, and confirms dirty close', async () => {
    const actualForm =
      await vi.importActual<typeof import('./pool-form-dialog')>(
        './pool-form-dialog'
      )
    const { PoolModelSelector } = await import('./pool-model-selector')
    const qc = new QueryClient({
      defaultOptions: { queries: { retry: 0 } },
    })

    detailMock.enabled = true
    detailMock.qc = qc
    detailMock.values = []
    detailMock.refs = []
    const onSubmit = vi.fn()
    const onOpenChange = vi.fn()
    const originalNext = next
    const fetchCalls: Array<{ path?: string; method?: string }> = []
    next = (path?: string, init?: RequestInit) => {
      fetchCalls.push({ path, method: init?.method || 'GET' })
      return { items: [], environments: [] }
    }

    const renderDialogAndSelector = () => {
      detailMock.cursor = 0
      detailMock.refCursor = 0
      detailMock.effects = []
      detailMock.inputs = []
      detailMock.buttons = []
      detailMock.forms = []
      detailMock.confirmProps = []
      return renderToStaticMarkup(
        createElement(
          QueryClientProvider,
          { client: qc },
          createElement(
            'div',
            null,
            createElement(actualForm.PoolFormDialog, {
              mode: 'create',
              open: true,
              onOpenChange,
              pending: false,
              onSubmit,
            }),
            createElement(PoolModelSelector, {
              value: [],
              onChange: () => undefined,
              providerScope: 'anthropic',
            })
          )
        )
      )
    }

    try {
      const initialHtml = renderDialogAndSelector()
      expect(initialHtml).toContain('aria-label="搜索入池账号或槽位"')

      const expandModelsBtn = detailMock.buttons.find((b) =>
        renderToStaticMarkup(createElement('span', null, b.children)).includes(
          '指定具体模型（可选）'
        )
      )
      expect(expandModelsBtn).toBeDefined()
      expandModelsBtn?.onClick?.({} as never)
      const expandedHtml = renderDialogAndSelector()
      expect(expandedHtml).toContain('aria-label="筛选目录模型"')

      const memberSearch = detailMock.inputs.find(
        (el) => el['aria-label'] === '搜索入池账号或槽位'
      )
      const catalogSearch = detailMock.inputs.find(
        (el) => el['aria-label'] === '筛选目录模型'
      )
      expect(memberSearch).toBeDefined()
      expect(catalogSearch).toBeDefined()

      for (const searchInput of [memberSearch, catalogSearch]) {
        const plainPrevent = vi.fn()
        searchInput?.onKeyDown?.({
          key: 'Enter',
          keyCode: 13,
          nativeEvent: { isComposing: false },
          preventDefault: plainPrevent,
        } as never)
        expect(plainPrevent).toHaveBeenCalledTimes(1)

        const imePrevent = vi.fn()
        searchInput?.onKeyDown?.({
          key: 'Enter',
          keyCode: 229,
          nativeEvent: { isComposing: true },
          preventDefault: imePrevent,
        } as never)
        expect(imePrevent).not.toHaveBeenCalled()
      }

      // 填写名称、清空数字输入并保留空串，关闭时弹出放弃确认且零写请求
      const nameInput = detailMock.inputs.find(
        (el) => el.id === 'pool-form-name'
      )
      nameInput?.onChange?.({ target: { value: 'New Pool' } } as never)
      const sortInput = detailMock.inputs.find(
        (el) => el.id === 'pool-form-sort'
      )
      sortInput?.onChange?.({ target: { value: '' } } as never)
      const typedHtml = renderDialogAndSelector()
      expect(typedHtml).toMatch(/id="pool-form-sort"[^>]*value=""/)

      const cancelBtn = detailMock.buttons.find((b) =>
        renderToStaticMarkup(createElement('span', null, b.children)).includes(
          '取消'
        )
      )
      cancelBtn?.onClick?.({} as never)
      renderDialogAndSelector()
      expect(detailMock.confirmProps).toHaveLength(1)
      expect(detailMock.confirmProps[0]?.title).toBe('放弃未保存的改动？')
      expect(onOpenChange).not.toHaveBeenCalled()
      expect(onSubmit).not.toHaveBeenCalled()
      expect(
        fetchCalls.filter((c) => c.method && c.method !== 'GET')
      ).toHaveLength(0)
    } finally {
      next = originalNext
      detailMock.enabled = false
      detailMock.qc = undefined
      detailMock.values = []
      detailMock.refs = []
      detailMock.forms = []
      detailMock.dialogOnOpenChange = undefined
      detailMock.confirmProps = []
    }
  })

  it('migrates inherit strategy & idle window into PoolFormTail, enforces [-10000, 10000] sort_order bounds, and preserves edit drafts across same-pool polling', async () => {
    const actualForm =
      await vi.importActual<typeof import('./pool-form-dialog')>(
        './pool-form-dialog'
      )
    await import('./pool-form-tail')
    const baseEditPool = {
      id: 'pool-edit-1',
      name: 'Original Pool',
      slug: 'original-pool',
      description: 'v1',
      enabled: true,
      exclusive_members: false,
      provider_scope: 'anthropic',
      plan_tags: [],
      pool_role: 'standard',
      sort_order: 5,
      fallback_pool_id: null,
      allow_cross_prompt_fallback: false,
      intra_tier_strategy: 'inherit',
      session_queue_max: 16,
      session_queue_timeout_ms: 60000,
      queue_wait_ms: 15000,
      queue_max: 50,
      machine_sticky_enabled: true,
      machine_ttl_seconds: 604800,
      session_sticky_enabled: true,
      session_ttl_seconds: 86400,
      session_overflow_policy: 'spill_immediately',
      session_busy_wait_ms: 0,
      unbound_idle_first_window_seconds: null,
      system_prompt_mode: 'inherit_global',
      system_prompt_preset: 'official_full',
      system_prompt_text: '',
      client_system_policy: 'prepend_pool',
      jev_profile: 'inherit_global',
      prompt_mask_mode: 'inherit',
      allowed_models: [],
      members: [],
    } as unknown as SchedulerPool

    const qc = new QueryClient({
      defaultOptions: { queries: { retry: 0 } },
    })

    detailMock.enabled = true
    detailMock.qc = qc
    detailMock.values = []
    detailMock.refs = []
    const onSubmit = vi.fn()
    const onOpenChange = vi.fn()
    const originalNext = next
    next = () => ({ items: [], environments: [] })

    const renderEditDialog = (initialPool: SchedulerPool, open = true) => {
      detailMock.cursor = 0
      detailMock.refCursor = 0
      detailMock.effects = []
      detailMock.inputs = []
      detailMock.buttons = []
      detailMock.forms = []
      detailMock.confirmProps = []
      const html = renderToStaticMarkup(
        createElement(
          QueryClientProvider,
          { client: qc },
          createElement(actualForm.PoolFormDialog, {
            mode: 'edit',
            open,
            onOpenChange,
            initial: initialPool,
            pending: false,
            onSubmit,
          })
        )
      )
      for (const eff of detailMock.effects) eff()
      return html
    }

    const settleLazyTail = async () => {
      for (let i = 0; i < 6; i++) {
        await Promise.resolve()
        await new Promise((r) => setTimeout(r, 5))
      }
    }

    try {
      renderEditDialog(baseEditPool, true)
      await settleLazyTail()
      const firstOpenHtml = renderEditDialog(baseEditPool, true)
      // 1. inherit 为首选项，inherit 下显示空闲窗口且包含 Google 默认值说明
      const strategyOrder = Array.from(
        firstOpenHtml.matchAll(/data-value="([^"]+)"/g),
        (m) => m[1]
      )
      expect(strategyOrder).toContain('inherit')
      const inheritIdx = strategyOrder.indexOf('inherit')
      const balancedIdx = strategyOrder.indexOf('balanced')
      expect(inheritIdx).toBeGreaterThan(-1)
      expect(inheritIdx).toBeLessThan(balancedIdx)
      expect(firstOpenHtml).toContain('id="pool-form-idle-first-window"')
      expect(firstOpenHtml).toContain('留空跟随全局（默认 300 秒）')

      // 2. 改名称和队列深度 -> 同池 ID 轮询返回新对象仅改 description -> 不得冲掉编辑及 dirty 状态
      const nameInput = detailMock.inputs.find(
        (el) => el.id === 'pool-form-name'
      )
      const queueInput = detailMock.inputs.find(
        (el) => el.id === 'pool-form-gate-max'
      )
      expect(nameInput).toBeDefined()
      expect(queueInput).toBeDefined()
      nameInput?.onChange?.({ target: { value: 'newName' } } as never)
      queueInput?.onChange?.({ target: { value: '37' } } as never)
      renderEditDialog(baseEditPool, true)

      // 模拟 8 秒轮询回包：同一 pool-edit-1 新对象引用，description 改变
      const polledHtml = renderEditDialog(
        { ...baseEditPool, description: 'polled v2' } as SchedulerPool,
        true
      )
      expect(polledHtml).toContain('value="newName"')
      expect(polledHtml).toContain('id="pool-form-gate-max"')
      expect(polledHtml).toContain('value="37"')

      // Esc / 关闭应触发放弃确认而不是直接关闭
      detailMock.dialogOnOpenChange?.(false)
      renderEditDialog(
        { ...baseEditPool, description: 'polled v2' } as SchedulerPool,
        true
      )
      expect(detailMock.confirmProps).toHaveLength(1)
      expect(detailMock.confirmProps[0]?.title).toBe('放弃未保存的改动？')
      expect(onOpenChange).not.toHaveBeenCalled()

      // 关闭确认并切换到另一个池 ID 时应重新初始化
      ;(
        detailMock.confirmProps[0]?.onOpenChange as
          ((v: boolean) => void) | undefined
      )?.(false)
      const switchedHtml = renderEditDialog(
        {
          ...baseEditPool,
          id: 'pool-edit-2',
          name: 'Second Pool',
          session_queue_max: 24,
        } as SchedulerPool,
        true
      )
      // effect 更新 refs 后再渲染一次观察新池初始值
      const switchedAfterEffect = renderEditDialog(
        {
          ...baseEditPool,
          id: 'pool-edit-2',
          name: 'Second Pool',
          session_queue_max: 24,
        } as SchedulerPool,
        true
      )
      expect(switchedHtml + switchedAfterEffect).toContain(
        'value="Second Pool"'
      )
      expect(switchedAfterEffect).toContain('value="24"')

      // 3. sort_order 边界与越界测试：[-10000, 10000] + 临时空串
      const cases: Array<[string, number]> = [
        ['-10000', -10000],
        ['10000', 10000],
        ['-10001', -10000],
        ['10001', 10000],
        ['', 0],
      ]
      for (const [raw, expectedSort] of cases) {
        onSubmit.mockClear()
        const sortEl = detailMock.inputs.find(
          (el) => el.id === 'pool-form-sort'
        )
        sortEl?.onChange?.({ target: { value: raw } } as never)
        const htmlAfterType = renderEditDialog(
          {
            ...baseEditPool,
            id: 'pool-edit-2',
            name: 'Second Pool',
            session_queue_max: 24,
          } as SchedulerPool,
          true
        )
        expect(htmlAfterType).toMatch(
          new RegExp(`id="pool-form-sort"[^>]*value="${raw}"`)
        )
        detailMock.forms[0]?.onSubmit?.({ preventDefault: vi.fn() })
        expect(onSubmit).toHaveBeenCalledTimes(1)
        expect(onSubmit.mock.calls[0]?.[0]?.sort_order).toBe(expectedSort)
      }
    } finally {
      next = originalNext
      detailMock.enabled = false
      detailMock.qc = undefined
      detailMock.values = []
      detailMock.refs = []
      detailMock.forms = []
      detailMock.dialogOnOpenChange = undefined
      detailMock.confirmProps = []
    }
  })
})
