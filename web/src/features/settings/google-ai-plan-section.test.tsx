import type { ReactNode } from 'react'
import type {
  useMutation,
  UseMutationOptions,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import * as apiModule from '@/lib/api'
import {
  DEFAULT_GOOGLE_AI_PLAN_CONFIG,
  formatTransportLabel,
  GoogleAiPlanAccountCard,
  ForwardAccounts,
  ForwardEndpoints,
  isGoogleAiPlanOAuthConfigured,
  normalizeGoogleAiPlanStatus,
  resolveOAuthPollOutcome,
} from './google-ai-plan-section'

const slotFixture = vi.hoisted(() => ({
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
    placeholder?: string
    value?: unknown
    onChange?: (e: { target: { value: string } }) => void
    onKeyDown?: (e: {
      key: string
      preventDefault: () => void
      nativeEvent: { isComposing: boolean }
      keyCode: number
    }) => void
  }>,
  pendingPredicate: null as
    | null
    | ((opts: UseMutationOptions<unknown, Error, unknown, unknown>) => boolean),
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
        placeholder: props.placeholder,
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
  useQuery: () => ({
    data: slotFixture.googleAiPlanStatus ?? {
      ok: true,
      runtime: 'rust',
      config: {},
    },
    dataUpdatedAt: 1,
    isFetching: false,
    isError: false,
    refetch: vi.fn(),
  }),
}))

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

  const endpointsHtml = renderToStaticMarkup(<ForwardEndpoints />)
  for (const path of [
    '/v1/google-ai-plan/v1beta/interactions:createPerUserQuota',
    '/v1/google-ai-plan/v1/messages',
    '/v1/google-ai-plan/v1/chat/completions',
  ]) {
    expect(endpointsHtml).toContain(path)
  }
  const accountsHtml = renderToStaticMarkup(<ForwardAccounts />)
  expect(accountsHtml).toContain('这里的账号不能加入分组池')
  expect(accountsHtml).toContain('aria-label="账号名称"')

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

describe('official forwarding accounts', () => {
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
      return renderToStaticMarkup(<ForwardAccounts />)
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
      expect(emptyDialog?.title).toBe('删除转发账号 gap-standalone-1')
      expect(emptyDialog?.disabled).toBe(true)
      expect(openHtml).toContain('输入 gap-standalone-1 确认删除')
      emptyDialog?.handleConfirm?.()
      slotFixture.inputs
        .find((i) => i.placeholder?.startsWith('gap-'))
        ?.onKeyDown?.(enterEvent())
      expect(apiSpy).not.toHaveBeenCalled()

      // Wrong ID -> stays disabled & blocked
      slotFixture.inputs
        .find((i) => i.placeholder?.startsWith('gap-'))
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
      ).toBe('删除转发账号 gap-standalone-2')
      expect(
        slotFixture.inputs.find((i) => i.placeholder?.startsWith('gap-'))?.value
      ).toBe('')

      // Matching ID (with whitespace) enables confirm & triggers DELETE via Enter and handleConfirm
      slotFixture.inputs
        .find((i) => i.placeholder?.startsWith('gap-'))
        ?.onChange?.({ target: { value: ' gap-standalone-2 ' } })
      renderSection()
      const matchedDialog =
        slotFixture.confirmDialogs[slotFixture.confirmDialogs.length - 1]
      expect(matchedDialog?.disabled).toBe(false)
      slotFixture.inputs
        .find((i) => i.placeholder?.startsWith('gap-'))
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
        .find((i) => i.placeholder?.startsWith('gap-'))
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
      return renderToStaticMarkup(<ForwardAccounts />)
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
