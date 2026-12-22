import type { ReactNode } from 'react'
import type {
  useMutation,
  UseMutationOptions,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import * as apiModule from '@/lib/api'
import * as switchModule from '@/components/ui/switch'
import {
  GEMINI_DEFAULTS,
  GeminiConfigPane,
  normalizeUsageProbeAccountIds,
  normalizeUsageProbeIntervalSecs,
  resolveGeminiPerformanceTier,
  resolveGeminiProtocolPatch,
  toggleUsageProbeAccountId,
} from './gemini-config-pane'
import {
  DEFAULT_GOOGLE_AI_PLAN_CONFIG,
  formatGoogleAiPlanHeadersJson,
  formatTransportLabel,
  GoogleAiPlanAccountCard,
  GoogleAiPlanConfigSection,
  isGoogleAiPlanOAuthConfigured,
  mergeGoogleAiPlanDraft,
  normalizeGoogleAiPlanStatus,
  resolveOAuthPollOutcome,
} from './google-ai-plan-section'
import { SETTINGS_NAV_GROUPS, SETTINGS_TABS, settingsTabId } from './navigation'
import { updatePanelRouting } from './queries'
import { buildRoutingSavePayload } from './routing-draft'
import * as schedulerControls from './scheduler-controls'

const slotFixture = vi.hoisted(() => ({
  unknown: false,
  inventoryQueryFn: null as
    ((ctx: { signal: AbortSignal }) => Promise<unknown>) | null,
  googleAiPlanState: {
    calls: 0,
    isLoading: false,
    isError: false,
    error: null as Error | null,
    data: undefined as Record<string, unknown> | undefined,
    dataUpdatedAt: 1,
  },
  googleAiPlanStatus: null as null | Record<string, unknown>,
  hookHarness: null as null | {
    values: unknown[]
    cursor: number
    refs?: Array<{ current: unknown }>
    refCursor?: number
    effects?: Array<() => void | (() => void)>
  },
  confirmDialogs: [] as Array<{
    open: boolean
    title: ReactNode
    desc: ReactNode
    isLoading?: boolean
    disabled?: boolean
    onOpenChange: (open: boolean) => void
    handleConfirm?: () => void
  }>,
  buttonClicks: [] as Array<{
    label: string
    onClick?: () => void
    disabled?: boolean
  }>,
  mutations: [] as Array<{
    options: UseMutationOptions<unknown, Error, unknown, unknown>
    mutateSpy: ReturnType<typeof vi.fn>
  }>,
  inputs: [] as Array<{
    id?: string
    ariaLabel?: string
    value?: unknown
    onChange?: (e: { target: { value: string } }) => void
    onKeyDown?: (e: {
      key: string
      preventDefault: () => void
      nativeEvent: { isComposing: boolean }
      keyCode: number
    }) => void
  }>,
  textareas: [] as Array<{
    id?: string
    value?: unknown
    onChange?: (e: { target: { value: string } }) => void
  }>,
  pendingPredicate: null as
    | null
    | ((opts: UseMutationOptions<unknown, Error, unknown, unknown>) => boolean),
}))
const configFixture = vi.hoisted(() => ({
  telemetry_enabled: true,
  default_platform: 'windows',
  fallback_geos: ['New York', 'Los Angeles', 'Oregon'],
}))

type ReactQuery = {
  useQueryClient: typeof useQueryClient
  useMutation: typeof useMutation
  useQuery: typeof useQuery
}

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      const harness = slotFixture.hookHarness
      if (!harness) return actual.useState(initial as never)
      const idx = harness.cursor++
      if (idx >= harness.values.length) {
        harness.values[idx] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        harness.values[idx],
        (next: unknown) => {
          harness.values[idx] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(harness.values[idx])
              : next
        },
      ]
    },
    useRef: (initial: unknown) => {
      const harness = slotFixture.hookHarness
      if (!harness?.refs) return actual.useRef(initial)
      const idx = (harness.refCursor ??= 0)
      harness.refCursor = idx + 1
      harness.refs[idx] ??= { current: initial }
      return harness.refs[idx]
    },
    useEffect: (
      effect: () => void | (() => void),
      deps?: readonly unknown[]
    ) => {
      const harness = slotFixture.hookHarness
      if (harness) {
        harness.effects?.push(effect)
        return
      }
      return actual.useEffect(effect, deps)
    },
  }
})

vi.mock('@/components/confirm-dialog', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@/components/confirm-dialog')>()
  return {
    ConfirmDialog: (props: (typeof slotFixture.confirmDialogs)[number]) => {
      slotFixture.confirmDialogs.push(props)
      return actual.ConfirmDialog(props as never)
    },
  }
})

vi.mock('@/components/ui/alert-dialog', () => ({
  AlertDialog: ({
    open,
    children,
  }: {
    open?: boolean
    children?: ReactNode
  }) => (open ? <div data-slot='alert-dialog'>{children}</div> : null),
  AlertDialogContent: ({ children }: { children?: ReactNode }) => (
    <div data-slot='alert-dialog-content'>{children}</div>
  ),
  AlertDialogHeader: ({ children }: { children?: ReactNode }) => (
    <div>{children}</div>
  ),
  AlertDialogFooter: ({ children }: { children?: ReactNode }) => (
    <div>{children}</div>
  ),
  AlertDialogTitle: ({ children }: { children?: ReactNode }) => (
    <h2>{children}</h2>
  ),
  AlertDialogDescription: ({ children }: { children?: ReactNode }) => (
    <div>{children}</div>
  ),
  AlertDialogCancel: ({
    children,
    disabled,
  }: {
    children?: ReactNode
    disabled?: boolean
  }) => (
    <button type='button' disabled={disabled}>
      {children}
    </button>
  ),
}))

vi.mock('@/components/ui/button', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/components/ui/button')>()
  const textOf = (node: unknown): string => {
    if (typeof node === 'string' || typeof node === 'number')
      return String(node)
    if (Array.isArray(node)) return node.map(textOf).join('')
    if (node && typeof node === 'object' && 'props' in node) {
      return textOf(
        (node as { props?: { children?: unknown } }).props?.children
      )
    }
    return ''
  }
  return {
    ...actual,
    Button: (props: React.ComponentProps<typeof actual.Button>) => {
      slotFixture.buttonClicks.push({
        label: textOf(props.children).trim(),
        onClick: props.onClick as (() => void) | undefined,
        disabled: props.disabled,
      })
      return actual.Button(props)
    },
  }
})

vi.mock('@/components/ui/input', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/components/ui/input')>()
  return {
    ...actual,
    Input: (props: React.ComponentProps<typeof actual.Input>) => {
      slotFixture.inputs.push({
        id: props.id,
        ariaLabel: props['aria-label'],
        value: props.value,
        onChange: props.onChange as unknown as (e: {
          target: { value: string }
        }) => void,
        onKeyDown: props.onKeyDown as unknown as (e: {
          key: string
          preventDefault: () => void
          nativeEvent: { isComposing: boolean }
          keyCode: number
        }) => void,
      })
      return actual.Input(props)
    },
  }
})

vi.mock('@/components/ui/textarea', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@/components/ui/textarea')>()
  return {
    ...actual,
    Textarea: (props: React.ComponentProps<typeof actual.Textarea>) => {
      slotFixture.textareas.push({
        id: props.id,
        value: props.value,
        onChange: props.onChange as unknown as (e: {
          target: { value: string }
        }) => void,
      })
      return actual.Textarea(props)
    },
  }
})

vi.mock('@tanstack/react-router', () => ({
  Link: ({
    children,
    className,
    hash,
  }: {
    children: React.ReactNode
    className?: string
    hash?: string
  }) => (
    <a className={className} data-hash={hash}>
      {children}
    </a>
  ),
}))

vi.mock('@tanstack/react-query', async (importOriginal) => ({
  ...((await importOriginal()) as ReactQuery),
  useQueryClient: () => ({ invalidateQueries: vi.fn() }),
  useMutation: (
    options?: UseMutationOptions<unknown, Error, unknown, unknown>
  ) => {
    const mutateSpy = vi.fn((vars: unknown) => {
      if (options?.mutationFn) {
        return options.mutationFn(vars, {} as never)
      }
      return undefined
    })
    if (options) {
      slotFixture.mutations.push({ options, mutateSpy })
    }
    return {
      isPending: Boolean(options && slotFixture.pendingPredicate?.(options)),
      mutate: mutateSpy,
    }
  },
  useQuery: (options?: {
    queryKey?: readonly unknown[]
    queryFn?: (ctx: { signal: AbortSignal }) => Promise<unknown>
  }) => {
    const key = Array.isArray(options?.queryKey) ? options.queryKey : []
    if (key.includes('google-ai-plan') && slotFixture.googleAiPlanStatus) {
      return {
        data: slotFixture.googleAiPlanStatus,
        dataUpdatedAt: slotFixture.googleAiPlanState.dataUpdatedAt,
        isFetching: false,
        isError: false,
        refetch: vi.fn(),
      }
    }
    if (key.includes('gemini-environments')) {
      slotFixture.inventoryQueryFn = options?.queryFn ?? null
      return {
        data: {
          available: true,
          environments: [
            {
              id: 'gem-oauth-1',
              name: '账号 Alpha',
              auth_method: 'oauth',
              auth_state: 'authorized',
              account: { email: 'alpha@example.com' },
            },
            {
              id: 'gem-oauth-2',
              name: '账号 Beta',
              auth_method: 'oauth',
              auth_state: 'authorized',
              account: { email: 'beta@example.com' },
            },
            {
              id: 'gem-apikey-1',
              name: 'API Key 账号',
              auth_method: 'api_key',
              auth_state: 'authorized',
              account: null,
            },
          ],
        },
        isFetching: false,
        isError: false,
        refetch: vi.fn(),
      }
    }
    if (key.includes('google-ai-plan')) {
      slotFixture.googleAiPlanState.calls += 1
      const hasExplicitData = slotFixture.googleAiPlanState.data !== undefined
      return {
        data: hasExplicitData
          ? slotFixture.googleAiPlanState.data
          : slotFixture.googleAiPlanState.isLoading ||
              slotFixture.googleAiPlanState.isError
            ? undefined
            : { ok: true, runtime: 'rust', config: {} },
        dataUpdatedAt: slotFixture.googleAiPlanState.dataUpdatedAt,
        isLoading: slotFixture.googleAiPlanState.isLoading,
        isFetching: false,
        isError: slotFixture.googleAiPlanState.isError,
        error: slotFixture.googleAiPlanState.error,
        refetch: vi.fn(),
      }
    }
    if (key.includes('config')) {
      return {
        data: {
          ok: true,
          telemetry_enabled: configFixture.telemetry_enabled,
          default_platform: configFixture.default_platform,
          fallback_geos: configFixture.fallback_geos,
        },
        isFetching: false,
        isError: false,
        refetch: vi.fn(),
      }
    }
    return {
      data: {
        available: true,
        mode: 'sharded',
        accounts_per_daemon: 50,
        daemon_fault_isolation: true,
        planned_shards: 2,
        authorized_oauth_accounts: 55,
        total_accounts: 55,
        total_active_slots: slotFixture.unknown ? null : 6,
        total_idle_slots: slotFixture.unknown ? null : 12,
        shm_ring_stats: {
          requests_total: 120,
          responses_total: 480,
          request_bytes_total: 2 * 1024 * 1024,
          response_bytes_total: 8 * 1024 * 1024,
          crc_errors_total: 0,
          backpressure_waits_total: 1,
        },
        shards: [
          {
            shard_id: 'shard-0',
            kind: 'shard',
            alive: true,
            ready: true,
            pid: 12345,
            capacity: 50,
            account_count: 50,
            account_ids: [],
            active_slots: slotFixture.unknown ? null : 5,
            idle_slots: 10,
            total_slots: 15,
            circuit_open_accounts: 0,
            shm_enabled: true,
            shm_ring_stats: null,
            fault_isolated: false,
            restart_count: 0,
          },
        ],
      },
      isFetching: false,
      refetch: vi.fn(),
    }
  },
}))

describe('settings Gemini entry & scheduling config pane', () => {
  it('keeps every deep link in one scope and groups both Gemini pages under Google', () => {
    expect(settingsTabId('gemini-config')).toBe('gemini-config')
    expect(settingsTabId('gemini')).toBe('gemini')
    expect(settingsTabId('unknown')).toBe('sticky')
    const scopes = Object.fromEntries(
      SETTINGS_NAV_GROUPS.map(({ label, items }) => [
        label,
        items.map(({ id }) => id),
      ])
    )
    expect(Object.keys(scopes)).toEqual([
      '共享配置',
      'Anthropic',
      'Google',
      'OpenAI',
    ])
    expect(scopes.Google).toEqual(
      expect.arrayContaining(['gemini-config', 'gemini'])
    )
    expect(scopes.Anthropic).toEqual(
      expect.arrayContaining(['protocol', 'quota', 'init'])
    )
    expect(scopes.OpenAI).toContain('openai')
    expect(scopes.共享配置).toEqual(
      expect.arrayContaining(['sticky', 'pool', 'request-size'])
    )
    expect(Object.values(scopes).flat().sort()).toEqual(
      SETTINGS_TABS.map(([id]) => id).sort()
    )
    expect(SETTINGS_TABS.find(([id]) => id === 'gemini-config')?.[1]).toBe(
      'Gemini'
    )
    expect(SETTINGS_TABS.find(([id]) => id === 'gemini')?.[1]).toBe(
      'Gemini 维护'
    )
  })

  it('renders live sharded CRAGGemini daemon status, performance tiers, and scheduling options', () => {
    const html = renderToStaticMarkup(
      <GeminiConfigPane
        value={{
          enabled: true,
          pool: { strategy: 'balanced', accounts_per_daemon: 50 },
          sticky: { enabled: true, ttl_seconds: 3600 },
          shm: { require_shm: true, request_mb: 16, response_mb: 16 },
        }}
        onChange={vi.fn()}
      />
    )

    expect(html).toContain('CRAGGemini 守护进程与运行状态')
    expect(html).toContain('身份指纹与 Clearcut 遥测')
    expect(html).toContain('Clearcut 遥测')
    expect(html).toContain(
      '基于每账号独立原生 Windows 电脑指纹与 installation_id 聚合，可在单个账号单独覆写'
    )
    expect(html).toContain('全局开启')
    expect(html).toContain('Windows')
    expect(html).toContain('New York · Los Angeles · Oregon')
    expect(html).toContain('分片接管 · 50/进程')
    expect(html).toContain('shard-0')
    expect(html).toContain('入口与协议准入')
    expect(html).toContain('官方 Gemini 请求体透传')
    expect(html).toContain('调度策略与粘性会话')
    expect(html).toContain('>跟随全局<')
    expect(html).toContain('>平衡<')
    expect(html).toContain('>填充<')
    expect(html).toContain('>缓存优先<')
    expect(html).not.toContain('>轮询<')
    expect(html).toContain('单 CRAGGemini 多账号接管与并发')
    expect(html).toContain('单账号默认会话上限')
    expect(html).not.toContain('502 自动打入不可调度')
    expect(html).toContain('账号资料刷新间隔')
    expect(html).not.toContain('资格警告定时探测间隔')
    expect(html).toContain('CRAGGemini 性能配置')
    expect(html).toContain('aria-label="CRAGGemini 性能配置"')
    expect(html).toContain('>初<')
    expect(html).toContain('>中<')
    expect(html).toContain('>高<')
    expect(html).not.toContain('AGYSHM02')
    expect(html).not.toContain('memfd')
    expect(html).not.toContain('强制启用共享内存数据面')
    expect(html).toContain('故障切号与熔断保护')
    expect(html).toContain('50 (推荐)')
    expect(html).toContain('id="gemini-turn-timeout"')
    expect(html).toContain('id="gemini-stream-idle-timeout"')
    const turnStart = html.indexOf('for="gemini-turn-timeout"')
    const idleStart = html.indexOf('for="gemini-stream-idle-timeout"')
    const perfStart = html.indexOf('aria-label="CRAGGemini 性能配置"')
    const turnSlice = html.slice(turnStart, idleStart)
    const idleSlice = html.slice(idleStart, perfStart)
    expect(turnSlice).toMatch(
      /role="radio" aria-checked="true"[^>]*>5 分钟<\/button>/
    )
    expect(idleSlice).toMatch(
      /role="radio" aria-checked="true"[^>]*>3 分钟<\/button>/
    )
    expect(idleSlice).toContain('>30 秒</button>')
    expect(idleSlice).toContain('>5 分钟</button>')
    expect(idleSlice).toContain('>10 分钟</button>')
    expect(idleSlice).not.toContain('>15 秒</button>')
  })

  it('defaults the Gemini first-byte timeout and the Google AI Plan header timeout to 180s', () => {
    expect(GEMINI_DEFAULTS.pool.strategy).toBeNull()
    expect(GEMINI_DEFAULTS.pool.first_byte_timeout_ms).toBe(180_000)
    expect(DEFAULT_GOOGLE_AI_PLAN_CONFIG.header_timeout_ms).toBe(180_000)
    expect(
      normalizeGoogleAiPlanStatus({ config: {} })?.config.header_timeout_ms
    ).toBe(180_000)
  })

  it('aligns GEMINI_DEFAULTS, slider ceilings, protocol mode preservation, and custom shm state (#2906, #2913)', () => {
    expect(GEMINI_DEFAULTS.pool.session_idle_ttl_secs).toBe(1800)
    expect(GEMINI_DEFAULTS.sticky.ttl_seconds).toBe(1800)
    expect(GEMINI_DEFAULTS.shm).toEqual({
      require_shm: true,
      request_mb: 16,
      response_mb: 16,
    })

    expect(
      resolveGeminiProtocolPatch(
        { mode: 'native', enabled: true },
        'convert',
        false
      )
    ).toEqual({ mode: 'native', enabled: false })
    expect(
      resolveGeminiProtocolPatch(
        { mode: 'native', enabled: false },
        'convert',
        true
      )
    ).toEqual({ mode: 'native', enabled: true })
    expect(
      resolveGeminiProtocolPatch(
        { mode: 'reject', enabled: false },
        'convert',
        true
      )
    ).toEqual({ mode: 'convert', enabled: true })
    expect(resolveGeminiProtocolPatch({}, 'native', false)).toEqual({
      mode: 'native',
      enabled: false,
    })

    const selectedTitleFor = (shm: {
      require_shm: boolean
      request_mb: number
      response_mb: number
    }) => {
      const html = renderToStaticMarkup(
        <GeminiConfigPane value={{ enabled: true, shm }} onChange={vi.fn()} />
      )
      const groupStart = html.indexOf('aria-label="CRAGGemini 性能配置"')
      const groupHtml = html.slice(groupStart)
      const match = groupHtml.match(
        /role="radio" aria-checked="true"[\s\S]*?<span class="text-sm font-semibold">([^<]+)<\/span>/
      )
      return { selected: match?.[1], html }
    }

    expect(
      selectedTitleFor({ require_shm: true, request_mb: 2, response_mb: 8 })
        .selected
    ).toBe('初')
    expect(
      selectedTitleFor({ require_shm: true, request_mb: 16, response_mb: 16 })
        .selected
    ).toBe('中')
    expect(
      selectedTitleFor({ require_shm: true, request_mb: 16, response_mb: 64 })
        .selected
    ).toBe('高')
    const custom64 = selectedTitleFor({
      require_shm: true,
      request_mb: 64,
      response_mb: 64,
    })
    expect(custom64.selected).toBeUndefined()
    expect(custom64.html).toContain('自定义 · 64 / 64 MiB')
    expect(
      resolveGeminiPerformanceTier({
        require_shm: false,
        request_mb: 16,
        response_mb: 16,
      })
    ).toBeNull()

    const customRoutingHtml = renderToStaticMarkup(
      <GeminiConfigPane
        value={{
          enabled: true,
          protocols: {
            'anthropic.messages': { mode: 'native', enabled: true },
            'openai.chat': { mode: 'reject', enabled: true },
          },
          pool: {
            idle_timeout_ms: 300_000,
            queue_timeout_ms: 180_000,
            first_byte_timeout_ms: 300_000,
            circuit_open_ms: 300_000,
          },
          sticky: { enabled: true, ttl_seconds: 604_800 },
          failover: {
            quota_cooldown_ms: 1_800_000,
          },
        }}
        onChange={vi.fn()}
      />
    )
    expect(customRoutingHtml).toContain('>native<')
    expect(customRoutingHtml).toContain('>reject<')
    expect(customRoutingHtml).toContain('aria-valuemax="600000"')
    expect(customRoutingHtml).toContain('aria-valuemax="604800"')
    expect(customRoutingHtml).not.toContain('id="gemini-account-cooldown"')
    expect(customRoutingHtml).toMatch(
      /data-slot="slider-thumb"[^>]*id="gemini-quota-cooldown"/
    )
    expect(customRoutingHtml).toContain('aria-valuemax="3600000"')
    const customIdleSlice = customRoutingHtml.slice(
      customRoutingHtml.indexOf('for="gemini-stream-idle-timeout"'),
      customRoutingHtml.indexOf('aria-label="CRAGGemini 性能配置"')
    )
    expect(customIdleSlice).toMatch(
      /role="radio" aria-checked="true"[^>]*>5 分钟<\/button>/
    )
  })

  it('aligns disabled 403 copy, sticky ttl=0 wording, and maintenance section hash', () => {
    const html = renderToStaticMarkup(
      <GeminiConfigPane
        value={{
          enabled: false,
          sticky: { enabled: true, ttl_seconds: 0 },
        }}
        onChange={vi.fn()}
      />
    )
    expect(html).toContain('返回 403（gemini_disabled）')
    expect(html).not.toContain('返回 503')
    expect(html).toContain('设为 0 时不保留跨请求粘性绑定')
    expect(html).toContain('>不保留<')
    expect(html).toContain('data-hash="gemini-maintenance"')
  })
})

it('renders missing daemon busy and idle counts as unknown', () => {
  slotFixture.unknown = true
  try {
    const html = renderToStaticMarkup(
      <GeminiConfigPane value={{ enabled: true }} onChange={vi.fn()} />
    )
    expect(html).toContain('— / —')
    expect(html).not.toContain('>0 / 0<')
  } finally {
    slotFixture.unknown = false
  }
})

it('reflects global Clearcut telemetry disabled state in Gemini config pane', () => {
  configFixture.telemetry_enabled = false
  try {
    const html = renderToStaticMarkup(
      <GeminiConfigPane value={{ enabled: true }} onChange={vi.fn()} />
    )
    expect(html).toContain('全局关闭')
    expect(html).toContain('aria-label="全局 Clearcut 遥测"')
    expect(html).toContain('data-state="unchecked"')
  } finally {
    configFixture.telemetry_enabled = true
  }
})

it('renders agy /usage probe interval (default 60s), custom input, and specified polling accounts', () => {
  const defaultHtml = renderToStaticMarkup(
    <GeminiConfigPane value={{ enabled: true }} onChange={vi.fn()} />
  )
  expect(defaultHtml).toContain('agy /usage 额度探测间隔')
  expect(defaultHtml).toContain('id="gemini-usage-probe-interval"')
  expect(defaultHtml).toContain('value="60"')
  expect(defaultHtml).toMatch(
    /role="radio" aria-checked="true"[^>]*>60 秒 \(默认\)<\/button>/
  )
  expect(defaultHtml).toContain('默认轮询全部已授权 OAuth 账号')
  expect(defaultHtml).toContain('账号 Alpha')
  expect(defaultHtml).toContain('账号 Beta')
  expect(defaultHtml).not.toContain('API Key 账号')

  const customHtml = renderToStaticMarkup(
    <GeminiConfigPane
      value={{
        enabled: true,
        pool: {
          usage_probe_interval_secs: 45,
          usage_probe_account_ids: ['gem-oauth-1'],
        },
      }}
      onChange={vi.fn()}
    />
  )
  expect(customHtml).toContain('value="45"')
  expect(customHtml).toContain('45 秒')
  expect(customHtml).toContain('已指定 1 个账号')
  expect(customHtml).toContain('清空（恢复全部）')
  expect(customHtml).toMatch(/aria-pressed="true"[^>]*>.*账号 Alpha/)
  expect(customHtml).toMatch(/aria-pressed="false"[^>]*>.*账号 Beta/)

  expect(normalizeUsageProbeIntervalSecs(0)).toBe(0)
  expect(normalizeUsageProbeIntervalSecs(5)).toBe(15)
  expect(normalizeUsageProbeIntervalSecs(45)).toBe(45)
  expect(normalizeUsageProbeIntervalSecs(60)).toBe(60)
  expect(normalizeUsageProbeIntervalSecs(9999)).toBe(3600)
  expect(
    normalizeUsageProbeAccountIds([' gem-oauth-1 ', 'gem-oauth-1', '', 'gem-2'])
  ).toEqual(['gem-oauth-1', 'gem-2'])
  expect(toggleUsageProbeAccountId([], 'gem-oauth-1')).toEqual(['gem-oauth-1'])
  expect(toggleUsageProbeAccountId(['gem-oauth-1'], 'gem-oauth-1')).toEqual([])
})

afterEach(() => {
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
})

it('wires GEMINI_INVENTORY_KEY to GET /api/panel/gemini instead of 404 /api/panel/gemini/environments', async () => {
  slotFixture.inventoryQueryFn = null
  renderToStaticMarkup(<GeminiConfigPane value={{}} onChange={vi.fn()} />)
  expect(slotFixture.inventoryQueryFn).toBeTypeOf('function')

  vi.stubGlobal('location', { hostname: 'localhost' })
  vi.stubGlobal('localStorage', {
    getItem: (key: string) =>
      key.includes('token') ? 'test-panel-token' : null,
    setItem: () => {},
    removeItem: () => {},
  })
  const requestedUrls: string[] = []
  vi.spyOn(globalThis, 'fetch').mockImplementation((async (
    input: RequestInfo | URL
  ) => {
    requestedUrls.push(String(input))
    return new Response(JSON.stringify({ available: true, environments: [] }), {
      status: 200,
      headers: { 'content-type': 'application/json' },
    })
  }) as typeof fetch)

  await slotFixture.inventoryQueryFn!({ signal: new AbortController().signal })
  expect(requestedUrls).toEqual(['/api/panel/gemini'])
})

it('renders Rust Google AI Plan standalone section, endpoints, and per-account transport switcher', () => {
  expect(normalizeGoogleAiPlanStatus(null)).toBeNull()
  expect(normalizeGoogleAiPlanStatus({ available: true })).toBeNull()
  const normalized = normalizeGoogleAiPlanStatus({
    ok: true,
    runtime: 'rust',
    config: {
      enabled: true,
      default_transport: 'auto_fallback',
      user_agent: 'custom-pi/1.0',
      oauth_client_secret: '********',
    },
    ready_account_count: 2,
    accounts: {
      'gem-oauth-1': {
        credential: {
          bound: true,
          ready: true,
          email: 'ultra@example.com',
          reauth_required: false,
          has_dpop_key: true,
        },
        transport_mode: 'google_ai_plan',
        effective_transport: 'google_ai_plan',
        standalone: false,
      },
    },
    standalone_environments: [],
  })
  expect(normalized?.runtime).toBe('rust')
  expect(normalized?.config.user_agent).toBe('custom-pi/1.0')
  expect(normalized?.endpoints.interactions).toBe(
    '/v1/google-ai-plan/v1beta/interactions:createPerUserQuota'
  )
  expect(normalized?.ready_account_count).toBe(2)
  expect(formatTransportLabel('inherit')).toBe('继承全局默认')
  expect(formatTransportLabel('google_ai_plan')).toBe('官方 Google AI Plan')
  expect(formatTransportLabel('auto_fallback')).toContain('自动回退')

  const paneHtml = renderToStaticMarkup(
    <GeminiConfigPane value={{ enabled: true }} onChange={vi.fn()} />
  )
  expect(paneHtml).toContain('官方转发链路（Google AI Plan / pi 协议）')
  expect(paneHtml).toContain('Rust Native')
  expect(paneHtml).toContain(
    '/v1/google-ai-plan/v1beta/interactions:createPerUserQuota'
  )
  expect(paneHtml).toContain('/v1/google-ai-plan/v1/messages')
  expect(paneHtml).toContain('/v1/google-ai-plan/v1/chat/completions')
  expect(paneHtml).toContain('新增独立账号')
  expect(paneHtml).toContain('仅参与内置虚拟池调度')
  expect(paneHtml).toContain('暂不支持加入自建分组池')
  expect(paneHtml).toContain('strict_pool')
  expect(paneHtml).toContain('legacy_scope')

  const accountCardHtml = renderToStaticMarkup(
    <GoogleAiPlanAccountCard envId='gem-oauth-1' />
  )
  expect(accountCardHtml).toContain('本账号请求链路')
  expect(accountCardHtml).toContain('原生 CRAGGemini')
  expect(accountCardHtml).toContain('官方 Google AI Plan')
  expect(accountCardHtml).toContain('优先官方自动回退')
  expect(accountCardHtml).toContain('开始 Google AI Plan 授权')

  const standaloneCardHtml = renderToStaticMarkup(
    <GoogleAiPlanAccountCard
      envId='gap-standalone-1'
      standalone
      title='Ultra-01 (gap-standalone-1)'
    />
  )
  expect(standaloneCardHtml).toContain('独立接入账号')
  expect(standaloneCardHtml).not.toContain('本账号请求链路')

  // OAuth polling transitions strictly follow session.state (never pre-existing credential.ready).
  expect(resolveOAuthPollOutcome({ state: 'pending' })).toEqual({
    kind: 'pending',
  })
  expect(resolveOAuthPollOutcome(null)).toEqual({ kind: 'pending' })
  expect(resolveOAuthPollOutcome({ state: 'completed' })).toEqual({
    kind: 'completed',
  })
  expect(
    resolveOAuthPollOutcome({ state: 'failed', error: 'missing scope' })
  ).toEqual({ kind: 'failed', message: 'missing scope' })
  expect(resolveOAuthPollOutcome({ state: 'expired' })).toEqual({
    kind: 'expired',
    message: 'Google AI Plan 授权会话已超时，请重新发起',
  })
})

describe('GeminiConfigPane native side-request controls', () => {
  it('renders the simplified native side-request card without legacy interception controls and preserves backend fields on save', async () => {
    expect(GEMINI_DEFAULTS.attach_native_side_requests).toBe(true)
    const switches = vi.spyOn(switchModule, 'Switch')
    const onChange = vi.fn()
    const put = vi
      .spyOn(globalThis, 'fetch')
      .mockImplementation(async () =>
        Response.json({ gemini_sync: { ok: true } })
      )
    vi.stubGlobal('location', { hostname: 'localhost' })
    vi.stubGlobal('localStorage', {
      getItem: (key: string) =>
        key.includes('token') ? 'test-panel-token' : null,
    })
    const legacyFields = {
      intercept_side_requests: true,
      side_request_block_list: ['/v1internal:customSide'],
    }
    let value: Record<string, unknown> = legacyFields

    for (const checked of [true, false]) {
      switches.mockClear()
      const html = renderToStaticMarkup(
        <GeminiConfigPane value={value} onChange={onChange} />
      )
      const card = html
        .split('data-slot="card"')
        .find((part) => part.includes('原生旁路请求'))
      expect(card).toBeDefined()
      expect(card).toContain('附加完整原生旁路请求')
      expect(card).toContain(
        'data-testid="gemini-attach-native-side-requests-switch"'
      )
      expect(card).toContain(checked ? '已开启' : '已关闭')
      expect(card).toContain('查看原生会话激活顺序（9 步）')
      expect(card).toContain('fetchConfig')
      expect(html).not.toContain('旁路请求拦截')
      expect(html).not.toContain('aria-label="拦截旁路请求"')
      expect(html).not.toContain('拦截路径列表')
      expect(html).not.toContain('添加路径')
      const toggle = switches.mock.calls.find(
        ([props]) => props['aria-label'] === '附加完整原生旁路请求'
      )?.[0]
      expect(toggle?.checked).toBe(checked)
      toggle?.onCheckedChange?.(!checked)
      const next = onChange.mock.lastCall?.[0]
      const { body } = buildRoutingSavePayload(
        { gemini: next },
        { gemini: value }
      )
      await updatePanelRouting(body)
      expect(put).toHaveBeenLastCalledWith(
        '/api/panel/routing',
        expect.objectContaining({
          method: 'PUT',
          body: JSON.stringify({
            gemini: { ...legacyFields, attach_native_side_requests: !checked },
          }),
        })
      )
      value = next
    }
  })

  it('requires typing ID before deleting a standalone Google AI Plan account, clears input on cancel/target change/success, and locks confirm while isLoading', () => {
    const apiSpy = vi
      .spyOn(apiModule, 'api')
      .mockResolvedValue({ ok: true } as never)
    const makeEnv = (id: string, name: string) => ({
      id,
      name,
      proxy_configured: false,
      schedulable: true,
      schedule_level: 0,
      weight: 10,
      standalone: true as const,
      transport_mode: 'google_ai_plan' as const,
      effective_transport: 'google_ai_plan' as const,
      credential: {
        bound: true,
        ready: true,
        email: `${id}@example.com`,
        reauth_required: false,
        has_dpop_key: true,
      },
    })
    slotFixture.googleAiPlanStatus = {
      ok: true,
      runtime: 'rust',
      config: DEFAULT_GOOGLE_AI_PLAN_CONFIG,
      endpoints: {
        base: '/v1/google-ai-plan',
        anthropic_messages: '/v1/google-ai-plan/v1/messages',
        openai_chat: '/v1/google-ai-plan/v1/chat/completions',
        openai_responses: '/v1/google-ai-plan/v1/responses',
        gemini_v1beta:
          '/v1/google-ai-plan/v1beta/models/{model}:streamGenerateContent',
        interactions:
          '/v1/google-ai-plan/v1beta/interactions:createPerUserQuota',
        interactions_root: '/v1beta/interactions:createPerUserQuota',
        models: '/v1/google-ai-plan/v1/models',
      },
      ready_account_count: 2,
      accounts: {},
      standalone_environments: [
        makeEnv('gap-standalone-1', 'Ultra-01'),
        makeEnv('gap-standalone-2', 'Ultra-02'),
      ],
    }
    slotFixture.hookHarness = { values: [], cursor: 0 }

    const renderSection = () => {
      slotFixture.hookHarness!.cursor = 0
      slotFixture.confirmDialogs.length = 0
      slotFixture.buttonClicks.length = 0
      slotFixture.inputs.length = 0
      slotFixture.mutations.length = 0
      return renderToStaticMarkup(<GoogleAiPlanConfigSection />)
    }

    const enterEvent = () => ({
      key: 'Enter',
      preventDefault: vi.fn(),
      nativeEvent: { isComposing: false },
      keyCode: 13,
    })

    try {
      renderSection()
      const deleteTriggers = slotFixture.buttonClicks.filter(
        (b) => b.label === '删除账号'
      )
      expect(deleteTriggers).toHaveLength(2)
      deleteTriggers[0]?.onClick?.()
      expect(apiSpy).not.toHaveBeenCalled()

      // Empty value -> disabled & Enter/handleConfirm blocked
      const openHtml = renderSection()
      const emptyDialog =
        slotFixture.confirmDialogs[slotFixture.confirmDialogs.length - 1]
      expect(emptyDialog?.open).toBe(true)
      expect(emptyDialog?.title).toBe('删除独立账号 gap-standalone-1')
      expect(emptyDialog?.disabled).toBe(true)
      expect(openHtml).toContain('输入独立账号 ID')
      emptyDialog?.handleConfirm?.()
      slotFixture.inputs
        .find((i) => i.ariaLabel === '确认 ID')
        ?.onKeyDown?.(enterEvent())
      expect(apiSpy).not.toHaveBeenCalled()

      // Wrong ID -> stays disabled & blocked
      slotFixture.inputs
        .find((i) => i.ariaLabel === '确认 ID')
        ?.onChange?.({ target: { value: 'wrong-id' } })
      renderSection()
      const wrongDialog =
        slotFixture.confirmDialogs[slotFixture.confirmDialogs.length - 1]
      expect(wrongDialog?.disabled).toBe(true)
      wrongDialog?.handleConfirm?.()
      expect(apiSpy).not.toHaveBeenCalled()

      // Cancel clears input
      wrongDialog?.onOpenChange(false)
      renderSection()
      expect(
        slotFixture.confirmDialogs[slotFixture.confirmDialogs.length - 1]?.open
      ).toBe(false)

      // Switching target opens with clean empty input
      slotFixture.buttonClicks
        .filter((b) => b.label === '删除账号')[1]
        ?.onClick?.()
      renderSection()
      expect(
        slotFixture.confirmDialogs[slotFixture.confirmDialogs.length - 1]?.title
      ).toBe('删除独立账号 gap-standalone-2')
      expect(
        slotFixture.inputs.find((i) => i.ariaLabel === '确认 ID')?.value
      ).toBe('')

      // Matching ID (with whitespace) enables confirm & triggers DELETE via Enter and handleConfirm
      slotFixture.inputs
        .find((i) => i.ariaLabel === '确认 ID')
        ?.onChange?.({ target: { value: ' gap-standalone-2 ' } })
      renderSection()
      const matchedDialog =
        slotFixture.confirmDialogs[slotFixture.confirmDialogs.length - 1]
      expect(matchedDialog?.disabled).toBe(false)
      slotFixture.inputs
        .find((i) => i.ariaLabel === '确认 ID')
        ?.onKeyDown?.(enterEvent())
      expect(apiSpy).toHaveBeenCalledWith(
        '/api/panel/gemini/google-ai-plan/environments/gap-standalone-2',
        { method: 'DELETE' }
      )

      // During isLoading, confirm button inside dialog is disabled and Enter/confirm ignored
      slotFixture.pendingPredicate = (opts) =>
        String(opts.mutationFn).includes('DELETE')
      apiSpy.mockClear()
      const pendingHtml = renderSection()
      const pendingDialog =
        slotFixture.confirmDialogs[slotFixture.confirmDialogs.length - 1]
      expect(pendingDialog?.isLoading).toBe(true)
      const dialogBtns =
        (pendingHtml.split('data-slot="alert-dialog-content"')[1] || '').match(
          /<button\b[^>]*>[\s\S]*?<\/button>/g
        ) || []
      expect(dialogBtns.find((b) => b.includes('>删除账号<'))).toContain(
        'disabled=""'
      )
      pendingDialog?.handleConfirm?.()
      slotFixture.inputs
        .find((i) => i.ariaLabel === '确认 ID')
        ?.onKeyDown?.(enterEvent())
      expect(apiSpy).not.toHaveBeenCalled()

      // Success callback closes dialog and clears input
      slotFixture.pendingPredicate = null
      const delMut = slotFixture.mutations.find((m) =>
        String(m.options.mutationFn).includes('DELETE')
      )
      delMut?.options.onSuccess?.(
        { ok: true },
        'gap-standalone-2',
        undefined,
        {} as never
      )
      renderSection()
      expect(
        slotFixture.confirmDialogs[slotFixture.confirmDialogs.length - 1]?.open
      ).toBe(false)
    } finally {
      slotFixture.googleAiPlanStatus = null
      slotFixture.hookHarness = null
      slotFixture.pendingPredicate = null
      apiSpy.mockRestore()
    }
  })
})

describe('GoogleAiPlanConfigSection loading, error, and single-observer guard', () => {
  it('uses one query observer and shows skeleton on loading and alert on error', () => {
    slotFixture.googleAiPlanState.calls = 0
    slotFixture.googleAiPlanState.isLoading = true
    slotFixture.googleAiPlanState.isError = false
    slotFixture.googleAiPlanState.error = null
    try {
      const loadingHtml = renderToStaticMarkup(<GoogleAiPlanConfigSection />)
      expect(slotFixture.googleAiPlanState.calls).toBe(1)
      expect(loadingHtml).toContain('role="status"')
      expect(loadingHtml).toContain('aria-busy="true"')
      expect(loadingHtml).toContain('data-slot="skeleton"')
      expect(loadingHtml).toContain('官方转发链路（Google AI Plan / pi 协议）')
      expect(loadingHtml).not.toContain('启用全局官方转发')
      expect(loadingHtml).not.toContain('<input')
      expect(loadingHtml).not.toContain('role="switch"')
      expect(loadingHtml).not.toContain('<textarea')

      slotFixture.googleAiPlanState.calls = 0
      slotFixture.googleAiPlanState.isLoading = false
      slotFixture.googleAiPlanState.isError = true
      slotFixture.googleAiPlanState.error = new Error('gateway 502')
      const errorHtml = renderToStaticMarkup(<GoogleAiPlanConfigSection />)
      expect(slotFixture.googleAiPlanState.calls).toBe(1)
      expect(errorHtml).toContain('role="alert"')
      expect(errorHtml).toContain('gateway 502')
      expect(errorHtml).not.toContain('启用全局官方转发')

      slotFixture.googleAiPlanState.calls = 0
      slotFixture.googleAiPlanState.isError = false
      slotFixture.googleAiPlanState.error = null
      const okHtml = renderToStaticMarkup(<GoogleAiPlanConfigSection />)
      expect(slotFixture.googleAiPlanState.calls).toBe(1)
      expect(okHtml).toContain('启用全局官方转发')

      // Background refresh failure with cached data keeps form mounted and displays retry prompt.
      slotFixture.googleAiPlanState.calls = 0
      slotFixture.googleAiPlanState.isLoading = false
      slotFixture.googleAiPlanState.isError = true
      slotFixture.googleAiPlanState.error = new Error('gateway 503')
      slotFixture.googleAiPlanState.data = {
        ok: true,
        runtime: 'rust',
        config: { user_agent: 'cached-pi/2.0' },
      }
      const staleErrorHtml = renderToStaticMarkup(<GoogleAiPlanConfigSection />)
      expect(slotFixture.googleAiPlanState.calls).toBe(1)
      expect(staleErrorHtml).toContain('role="alert"')
      expect(staleErrorHtml).toContain('刷新官方转发链路状态失败')
      expect(staleErrorHtml).toContain('gateway 503')
      expect(staleErrorHtml).toContain('重试')
      expect(staleErrorHtml).toContain('启用全局官方转发')
      expect(staleErrorHtml).toContain('cached-pi/2.0')

      // Dirty draft fields are preserved when a background retry/refresh succeeds.
      const prevServer = {
        ...DEFAULT_GOOGLE_AI_PLAN_CONFIG,
        user_agent: 'pi/0.68.0',
        enabled: false,
      }
      const dirtyDraft = {
        ...prevServer,
        user_agent: 'my-edited-ua/3.0',
      }
      const nextServer = {
        ...prevServer,
        user_agent: 'pi/0.68.0',
        enabled: true,
      }
      expect(
        mergeGoogleAiPlanDraft(dirtyDraft, prevServer, nextServer)
      ).toEqual({
        ...nextServer,
        user_agent: 'my-edited-ua/3.0',
      })
      expect(
        mergeGoogleAiPlanDraft(dirtyDraft, prevServer, nextServer, true)
      ).toEqual(nextServer)
      expect(formatGoogleAiPlanHeadersJson({ 'X-Test': '1' })).toBe(
        '{\n  "X-Test": "1"\n}'
      )
      expect(formatGoogleAiPlanHeadersJson({})).toBe('{}')
    } finally {
      slotFixture.googleAiPlanState.isLoading = false
      slotFixture.googleAiPlanState.isError = false
      slotFixture.googleAiPlanState.error = null
      slotFixture.googleAiPlanState.data = undefined
      slotFixture.googleAiPlanState.dataUpdatedAt = 1
    }
  })

  it('preserves edits made while PUT is pending even when PUT returns old config and status GET fails 503', () => {
    const apiSpy = vi
      .spyOn(apiModule, 'api')
      .mockResolvedValue({ ok: true } as never)
    slotFixture.googleAiPlanState.calls = 0
    slotFixture.googleAiPlanState.isLoading = false
    slotFixture.googleAiPlanState.isError = false
    slotFixture.googleAiPlanState.error = null
    slotFixture.googleAiPlanState.dataUpdatedAt = 1
    slotFixture.googleAiPlanState.data = {
      ok: true,
      runtime: 'rust',
      config: DEFAULT_GOOGLE_AI_PLAN_CONFIG,
    }
    slotFixture.hookHarness = {
      values: [],
      cursor: 0,
      refs: [],
      refCursor: 0,
      effects: [],
    }

    const renderSection = (runEffects = false) => {
      slotFixture.hookHarness!.cursor = 0
      slotFixture.hookHarness!.refCursor = 0
      slotFixture.hookHarness!.effects = []
      slotFixture.confirmDialogs.length = 0
      slotFixture.buttonClicks.length = 0
      slotFixture.inputs.length = 0
      slotFixture.textareas.length = 0
      slotFixture.mutations.length = 0
      const html = renderToStaticMarkup(<GoogleAiPlanConfigSection />)
      if (runEffects) {
        for (const eff of slotFixture.hookHarness!.effects) {
          eff()
        }
      }
      return html
    }

    try {
      renderSection(true)

      // Edit User-Agent to "first" and custom headers to {"X-A":"a"}, then click Save
      slotFixture.inputs
        .find((i) => i.id === 'gap-user-agent')
        ?.onChange?.({ target: { value: 'first' } })
      slotFixture.textareas
        .find((t) => t.id === 'gap-custom-headers')
        ?.onChange?.({ target: { value: '{"X-A":"a"}' } })
      renderSection()

      const saveBtn = slotFixture.buttonClicks.find(
        (b) => b.label === '保存官方转发配置'
      )
      expect(saveBtn).toBeDefined()
      saveBtn?.onClick?.()

      const saveMut = slotFixture.mutations.find((m) =>
        String(m.options.mutationFn).includes('/google-ai-plan/config')
      )
      expect(saveMut).toBeDefined()
      expect(saveMut?.mutateSpy).toHaveBeenCalledTimes(1)
      const submittedVars = saveMut?.mutateSpy.mock.calls[0]?.[0] as {
        payload: Record<string, unknown>
      }
      expect(submittedVars.payload).toMatchObject({
        user_agent: 'first',
        custom_headers: { 'X-A': 'a' },
      })
      expect(submittedVars.payload).not.toHaveProperty('header_timeout_ms')

      // While PUT is pending, user edits form to "second" and {"X-B":"b"}
      slotFixture.inputs
        .find((i) => i.id === 'gap-user-agent')
        ?.onChange?.({ target: { value: 'second' } })
      slotFixture.textareas
        .find((t) => t.id === 'gap-custom-headers')
        ?.onChange?.({ target: { value: '{"X-B":"b"}' } })
      renderSection()

      // PUT succeeds returning the first submitted config
      const returnedConfig = {
        ...DEFAULT_GOOGLE_AI_PLAN_CONFIG,
        user_agent: 'first',
        custom_headers: { 'X-A': 'a' },
      }
      saveMut?.options.onSuccess?.(
        { ok: true, config: returnedConfig },
        submittedVars,
        undefined,
        {} as never
      )

      // Subsequent status GET fails with 503
      slotFixture.googleAiPlanState.isError = true
      slotFixture.googleAiPlanState.error = new Error('gateway 503')
      const after503Html = renderSection(true)

      expect(after503Html).toContain('刷新官方转发链路状态失败')
      expect(after503Html).toContain('gateway 503')
      expect(
        slotFixture.inputs.find((i) => i.id === 'gap-user-agent')?.value
      ).toBe('second')
      expect(
        slotFixture.textareas.find((t) => t.id === 'gap-custom-headers')?.value
      ).toBe('{"X-B":"b"}')

      // Even if a later status GET retry succeeds with the saved "first" config, newer inputs stay intact
      slotFixture.googleAiPlanState.isError = false
      slotFixture.googleAiPlanState.error = null
      slotFixture.googleAiPlanState.dataUpdatedAt = 2
      slotFixture.googleAiPlanState.data = {
        ok: true,
        runtime: 'rust',
        config: returnedConfig,
      }
      renderSection(true)
      renderSection()
      expect(
        slotFixture.inputs.find((i) => i.id === 'gap-user-agent')?.value
      ).toBe('second')
      expect(
        slotFixture.textareas.find((t) => t.id === 'gap-custom-headers')?.value
      ).toBe('{"X-B":"b"}')

      // Second save after 503 preserves dirty header_timeout_ms reverted while PUT #1 was pending.
      slotFixture.inputs
        .find((i) => i.id === 'gap-hdr-timeout')
        ?.onChange?.({ target: { value: '90000' } })
      renderSection()

      const saveBtn2 = slotFixture.buttonClicks.find(
        (b) => b.label === '保存官方转发配置'
      )
      saveBtn2?.onClick?.()
      const saveMut2 = slotFixture.mutations.find((m) =>
        String(m.options.mutationFn).includes('/google-ai-plan/config')
      )
      const firstTimeoutVars = saveMut2?.mutateSpy.mock.calls[0]?.[0] as {
        payload: Record<string, unknown>
      }
      expect(firstTimeoutVars.payload.header_timeout_ms).toBe(90_000)

      // Revert back to 180000 while PUT is in flight
      slotFixture.inputs
        .find((i) => i.id === 'gap-hdr-timeout')
        ?.onChange?.({ target: { value: '180000' } })
      renderSection()

      const returned90kConfig = {
        ...returnedConfig,
        header_timeout_ms: 90_000,
      }
      saveMut2?.options.onSuccess?.(
        { ok: true, config: returned90kConfig },
        firstTimeoutVars,
        undefined,
        {} as never
      )

      // Status GET still fails 503 (query data stays at 180000, prevServerCfgRef holds 90000)
      slotFixture.googleAiPlanState.isError = true
      slotFixture.googleAiPlanState.error = new Error('gateway 503')
      renderSection()
      expect(
        slotFixture.inputs.find((i) => i.id === 'gap-hdr-timeout')?.value
      ).toBe('180000')

      // Second save must compare against confirmed server snapshot (90000) and send 180000
      const saveBtn3 = slotFixture.buttonClicks.find(
        (b) => b.label === '保存官方转发配置'
      )
      saveBtn3?.onClick?.()
      const saveMut3 = slotFixture.mutations.find((m) =>
        String(m.options.mutationFn).includes('/google-ai-plan/config')
      )
      const secondTimeoutVars = saveMut3?.mutateSpy.mock.calls[0]?.[0] as {
        payload: Record<string, unknown>
      }
      expect(secondTimeoutVars.payload.header_timeout_ms).toBe(180_000)

      // Once confirmed at 180000, subsequent save without timeout edits omits header_timeout_ms
      saveMut3?.options.onSuccess?.(
        { ok: true, config: returnedConfig },
        secondTimeoutVars,
        undefined,
        {} as never
      )
      slotFixture.googleAiPlanState.isError = false
      slotFixture.googleAiPlanState.error = null
      slotFixture.googleAiPlanState.dataUpdatedAt = 3
      slotFixture.googleAiPlanState.data = {
        ok: true,
        runtime: 'rust',
        config: returnedConfig,
      }
      renderSection(true)
      renderSection()
      const saveBtn4 = slotFixture.buttonClicks.find(
        (b) => b.label === '保存官方转发配置'
      )
      saveBtn4?.onClick?.()
      const saveMut4 = slotFixture.mutations.find((m) =>
        String(m.options.mutationFn).includes('/google-ai-plan/config')
      )
      const unchangedTimeoutVars = saveMut4?.mutateSpy.mock.calls[0]?.[0] as {
        payload: Record<string, unknown>
      }
      expect(unchangedTimeoutVars.payload).not.toHaveProperty(
        'header_timeout_ms'
      )
    } finally {
      slotFixture.hookHarness = null
      slotFixture.googleAiPlanState.isLoading = false
      slotFixture.googleAiPlanState.isError = false
      slotFixture.googleAiPlanState.error = null
      slotFixture.googleAiPlanState.data = undefined
      slotFixture.googleAiPlanState.dataUpdatedAt = 1
      apiSpy.mockRestore()
    }
  })
})

describe('GeminiConfigPane scheduling strategy inherit (null) support', () => {
  it('defaults to 跟随全局 (inherit) when strategy is null/empty/omitted, highlights explicit overrides, and emits null on 跟随全局 click', async () => {
    const selectedTitleFor = (strategy: unknown, pending = false) => {
      const html = renderToStaticMarkup(
        <GeminiConfigPane
          value={{
            enabled: true,
            pool: strategy === undefined ? {} : { strategy },
          }}
          pendingCards={pending ? { strategy: true } : undefined}
          onChange={vi.fn()}
        />
      )
      const groupStart = html.indexOf('aria-label="Gemini 调度策略"')
      const groupEnd = html.indexOf('aria-label="单 CRAGGemini', groupStart)
      const groupSlice = html.slice(
        groupStart,
        groupEnd > groupStart ? groupEnd : undefined
      )
      const selected = [
        ...groupSlice.matchAll(
          /role="radio" aria-checked="true"[\s\S]*?<span class="text-sm font-semibold">([^<]+)<\/span>/g
        ),
      ].map((m) => m[1])
      return { selected, html }
    }

    for (const inheritVal of [undefined, null, '', 'inherit']) {
      expect(selectedTitleFor(inheritVal).selected).toEqual(['跟随全局'])
    }
    expect(selectedTitleFor('balanced').selected).toEqual(['平衡'])
    expect(selectedTitleFor('round_robin').selected).toEqual(['平衡'])
    expect(selectedTitleFor('fill').selected).toEqual(['填充'])
    expect(selectedTitleFor('cache_first').selected).toEqual(['缓存优先'])

    const pendingRes = selectedTitleFor('cache_first', true)
    expect(pendingRes.html).toContain('待保存')

    const { isValidElement } = await import('react')
    const sectionSpy = vi.spyOn(schedulerControls, 'PaneSection')
    const onChange = vi.fn()
    renderToStaticMarkup(
      <GeminiConfigPane
        value={{
          enabled: true,
          pool: { strategy: 'cache_first', accounts_per_daemon: 50 },
        }}
        onChange={onChange}
      />
    )
    const strategySection = sectionSpy.mock.calls.find(
      ([props]) => props.title === '调度策略与粘性会话'
    )?.[0]
    expect(strategySection).toBeDefined()

    const findRadioByTitle = (
      node: React.ReactNode,
      title: string
    ): (() => void) | undefined => {
      if (Array.isArray(node)) {
        for (const item of node) {
          const hit = findRadioByTitle(item, title)
          if (hit) return hit
        }
        return undefined
      }
      if (
        isValidElement<{
          role?: string
          onClick?: () => void
          children?: React.ReactNode
        }>(node)
      ) {
        if (
          node.props.role === 'radio' &&
          renderToStaticMarkup(<>{node.props.children}</>).includes(title)
        ) {
          return node.props.onClick
        }
        return findRadioByTitle(node.props.children, title)
      }
      return undefined
    }

    const clickInherit = findRadioByTitle(strategySection?.children, '跟随全局')
    const clickFill = findRadioByTitle(strategySection?.children, '填充')
    expect(clickInherit).toBeTypeOf('function')
    expect(clickFill).toBeTypeOf('function')

    clickInherit?.()
    expect(onChange).toHaveBeenLastCalledWith({
      enabled: true,
      pool: { strategy: null, accounts_per_daemon: 50 },
    })

    clickFill?.()
    expect(onChange).toHaveBeenLastCalledWith({
      enabled: true,
      pool: { strategy: 'fill', accounts_per_daemon: 50 },
    })
  })

  it('gates unbindOAuth behind shared ConfirmDialog and uses destructive-outline buttons', () => {
    const apiSpy = vi
      .spyOn(apiModule, 'api')
      .mockResolvedValue({ ok: true } as never)
    const standaloneEnv = {
      id: 'gap-standalone-1',
      name: 'Ultra-01',
      proxy_configured: false,
      schedulable: true,
      schedule_level: 0,
      weight: 10,
      standalone: true as const,
      transport_mode: 'google_ai_plan' as const,
      effective_transport: 'google_ai_plan' as const,
      credential: {
        bound: true,
        ready: true,
        email: 'gap-1@example.com',
        reauth_required: false,
        has_dpop_key: true,
      },
    }
    slotFixture.googleAiPlanStatus = {
      ok: true,
      runtime: 'rust',
      config: DEFAULT_GOOGLE_AI_PLAN_CONFIG,
      endpoints: {
        base: '/v1/google-ai-plan',
        anthropic_messages: '/v1/google-ai-plan/v1/messages',
        openai_chat: '/v1/google-ai-plan/v1/chat/completions',
        openai_responses: '/v1/google-ai-plan/v1/responses',
        gemini_v1beta:
          '/v1/google-ai-plan/v1beta/models/{model}:streamGenerateContent',
        interactions:
          '/v1/google-ai-plan/v1beta/interactions:createPerUserQuota',
        interactions_root: '/v1beta/interactions:createPerUserQuota',
        models: '/v1/google-ai-plan/v1/models',
      },
      ready_account_count: 1,
      accounts: {
        'gap-standalone-1': standaloneEnv,
      },
      standalone_environments: [standaloneEnv],
    }
    slotFixture.hookHarness = { values: [], cursor: 0 }

    const renderSection = () => {
      slotFixture.hookHarness!.cursor = 0
      slotFixture.confirmDialogs.length = 0
      slotFixture.buttonClicks.length = 0
      slotFixture.inputs.length = 0
      slotFixture.mutations.length = 0
      return renderToStaticMarkup(<GoogleAiPlanConfigSection />)
    }

    try {
      const html = renderSection()
      expect(html).toContain('解绑 OAuth')
      expect(html).toContain('删除账号')
      expect(slotFixture.confirmDialogs).toHaveLength(1)

      const unbindBtn = slotFixture.buttonClicks.find(
        (b) => b.label === '解绑 OAuth'
      )
      expect(unbindBtn).toBeDefined()
      unbindBtn?.onClick?.()
      expect(apiSpy).not.toHaveBeenCalled()

      renderSection()
      const dialog = slotFixture.confirmDialogs[0]
      expect(dialog?.open).toBe(true)
      expect(String(dialog?.title)).toContain('解绑 Google AI Plan OAuth')
      expect(String(dialog?.desc)).toContain('gap-standalone-1')

      dialog?.handleConfirm?.()
      expect(apiSpy).toHaveBeenCalledWith(
        '/api/panel/gemini/google-ai-plan/environments/gap-standalone-1/oauth',
        { method: 'DELETE' }
      )
    } finally {
      slotFixture.hookHarness = null
      slotFixture.googleAiPlanStatus = null
      apiSpy.mockRestore()
    }
  })

  it('disables Google AI Plan OAuth start and explains regular Antigravity/craggemini auth when OAuth client is unconfigured, while keeping configured flow working', async () => {
    expect(isGoogleAiPlanOAuthConfigured(null)).toBe(false)
    expect(
      isGoogleAiPlanOAuthConfigured({
        ...DEFAULT_GOOGLE_AI_PLAN_CONFIG,
        oauth_client_configured: false,
      })
    ).toBe(false)
    expect(
      isGoogleAiPlanOAuthConfigured({
        ...DEFAULT_GOOGLE_AI_PLAN_CONFIG,
        oauth_client_configured: true,
      })
    ).toBe(true)
    expect(
      normalizeGoogleAiPlanStatus({
        config: {
          oauth_client_id: 'cid.apps.googleusercontent.com',
          oauth_client_secret: '********',
          has_custom_oauth_secret: true,
        },
      })?.config.oauth_client_configured
    ).toBe(true)
    expect(
      normalizeGoogleAiPlanStatus({
        config: {
          oauth_client_id: '',
          oauth_client_secret: '',
        },
      })?.config.oauth_client_configured
    ).toBe(false)

    const apiSpy = vi
      .spyOn(apiModule, 'api')
      .mockResolvedValue({ ok: true, session: { state: 'pending' } } as never)
    const onRegularReauth = vi.fn()

    try {
      // 1) Unconfigured Google AI Plan OAuth client: button disabled, clear notice, no 400 request
      slotFixture.googleAiPlanStatus = {
        ok: true,
        runtime: 'rust',
        config: {
          ...DEFAULT_GOOGLE_AI_PLAN_CONFIG,
          oauth_client_configured: false,
        },
        ready_account_count: 0,
        accounts: {
          'gem-crag-1': {
            credential: {
              bound: false,
              ready: false,
              reauth_required: false,
              has_dpop_key: false,
            },
            transport_mode: 'craggemini',
            effective_transport: 'craggemini',
            standalone: false,
          },
        },
        standalone_environments: [],
      }
      slotFixture.buttonClicks.length = 0
      const unconfiguredHtml = renderToStaticMarkup(
        <GoogleAiPlanAccountCard
          envId='gem-crag-1'
          onRegularReauth={onRegularReauth}
        />
      )
      expect(unconfiguredHtml).toContain('未配置 OAuth 客户端')
      expect(unconfiguredHtml).toContain(
        'data-google-ai-plan-oauth-unconfigured=""'
      )
      expect(unconfiguredHtml).toContain(
        'Google AI Plan OAuth 未配置（仅用于独立 Google AI Plan 模式，不影响常规 Antigravity / craggemini 授权）'
      )
      const disabledStart = slotFixture.buttonClicks.find(
        (b) => b.label === '开始 Google AI Plan 授权'
      )
      expect(disabledStart?.disabled).toBe(true)
      await disabledStart?.onClick?.()
      expect(apiSpy).not.toHaveBeenCalled()

      const regularBtn = slotFixture.buttonClicks.find(
        (b) => b.label === '前往常规重新授权'
      )
      expect(regularBtn).toBeDefined()
      regularBtn?.onClick?.()
      expect(onRegularReauth).toHaveBeenCalledTimes(1)

      // 2) Configured Google AI Plan OAuth client: normal flow works without warning
      slotFixture.googleAiPlanStatus = {
        ok: true,
        runtime: 'rust',
        config: {
          ...DEFAULT_GOOGLE_AI_PLAN_CONFIG,
          oauth_client_id: 'cid.apps.googleusercontent.com',
          oauth_client_secret: '********',
          oauth_client_configured: true,
          has_custom_oauth_secret: true,
        },
        ready_account_count: 0,
        accounts: {},
        standalone_environments: [],
      }
      slotFixture.buttonClicks.length = 0
      const configuredHtml = renderToStaticMarkup(
        <GoogleAiPlanAccountCard envId='gem-crag-1' />
      )
      expect(configuredHtml).not.toContain(
        'data-google-ai-plan-oauth-unconfigured=""'
      )
      expect(configuredHtml).not.toContain('未配置 OAuth 客户端')
      const enabledStart = slotFixture.buttonClicks.find(
        (b) => b.label === '开始 Google AI Plan 授权'
      )
      expect(enabledStart?.disabled).toBe(false)
      await enabledStart?.onClick?.()
      expect(apiSpy).toHaveBeenCalledWith(
        '/api/panel/gemini/google-ai-plan/environments/gem-crag-1/oauth/start',
        { method: 'POST', body: '{}' }
      )
    } finally {
      slotFixture.googleAiPlanStatus = null
      apiSpy.mockRestore()
    }
  })
})
