import type { ReactNode } from 'react'
import {
  QueryClient,
  QueryClientProvider,
  type UseMutationOptions,
  type useMutation as UseMutationFn,
} from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import * as apiModule from '@/lib/api'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { GoogleThirdPartyToggleCard, ModelsPage } from './index'
import { ModelRow } from './model-row'
import {
  geminiDefaultEffort,
  hydratePolicy,
  preferredGeminiDefaultEffort,
} from './policy'
import { modelPolicyQueryOptions } from './queries'

const modelsHarness = vi.hoisted(() => ({
  hooks: null as null | {
    values: unknown[]
    cursor: number
    refs: Array<{ current: unknown }>
    refCursor: number
    effectDeps: Array<readonly unknown[] | undefined>
    effectCursor: number
  },
  runEffects: false,
  pendingEffects: [] as Array<() => void | (() => void)>,
  confirmDialogs: [] as Array<{
    open: boolean
    title: ReactNode
    desc: ReactNode
    confirmText?: ReactNode
    cancelBtnText?: ReactNode
    returnFocusRef?: React.RefObject<HTMLElement | null>
    isLoading?: boolean
    disabled?: boolean
    onOpenChange: (open: boolean) => void
    handleConfirm?: () => void
  }>,
  renderClosingContent: false,
  alertOpenChange: null as null | ((open: boolean) => void),
  alertOpenAutoFocus: null as
    null | ((event: { preventDefault: () => void }) => void),
  alertCloseAutoFocus: null as
    null | ((event: { preventDefault: () => void }) => void),
  alertEscapeKeyDown: null as
    null | ((event: { preventDefault: () => void }) => void),
  buttonClicks: [] as Array<{
    label: string
    onClick?: () => void
    disabled?: boolean
  }>,
  dialogs: [] as Array<{
    open?: boolean
    onOpenChange?: (next: boolean) => void
  }>,
  tabsProps: [] as Array<{
    value?: string
    onValueChange?: (value: string) => void
  }>,
  platformTabsElement: null as unknown,
  mutations: [] as Array<{
    options: UseMutationOptions<unknown, Error, unknown, unknown>
    mutateSpy: ReturnType<typeof vi.fn>
  }>,
  pendingPredicate: null as
    | null
    | ((
        options: UseMutationOptions<unknown, Error, unknown, unknown>
      ) => boolean),
  blockerStatus: 'idle' as 'idle' | 'blocked',
  proceedSpy: vi.fn(),
  resetSpy: vi.fn(),
  toastError: vi.fn(),
  toastSuccess: vi.fn(),
}))

vi.mock('sonner', () => ({
  toast: {
    error: modelsHarness.toastError,
    success: modelsHarness.toastSuccess,
  },
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!modelsHarness.hooks) return actual.useState(initial as never)
      const idx = modelsHarness.hooks.cursor++
      if (idx >= modelsHarness.hooks.values.length) {
        modelsHarness.hooks.values[idx] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        modelsHarness.hooks.values[idx],
        (next: unknown) => {
          modelsHarness.hooks!.values[idx] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(
                  modelsHarness.hooks!.values[idx]
                )
              : next
        },
      ]
    },
    useRef: (initial: unknown) => {
      if (!modelsHarness.hooks) return actual.useRef(initial)
      const idx = modelsHarness.hooks.refCursor++
      if (!(idx in modelsHarness.hooks.refs)) {
        modelsHarness.hooks.refs[idx] = { current: initial }
      }
      return modelsHarness.hooks.refs[idx]
    },
    useEffect: (
      effect: () => void | (() => void),
      deps?: readonly unknown[]
    ) => {
      if (!modelsHarness.hooks) return actual.useEffect(effect, deps)
      if (!modelsHarness.runEffects) return
      const idx = modelsHarness.hooks.effectCursor++
      const prev = modelsHarness.hooks.effectDeps[idx]
      const changed =
        prev === undefined ||
        !deps ||
        deps.length !== prev.length ||
        deps.some((d, i) => !Object.is(d, prev[i]))
      if (changed) {
        modelsHarness.hooks.effectDeps[idx] = deps
        modelsHarness.pendingEffects.push(effect)
      }
    },
  }
})

vi.mock('@tanstack/react-router', () => ({
  Link: ({
    to,
    children,
    ...rest
  }: {
    to?: string
    children?: ReactNode
    className?: string
  }) => (
    <a href={to} {...rest}>
      {children}
    </a>
  ),
  useBlocker: () =>
    modelsHarness.blockerStatus === 'blocked'
      ? {
          status: 'blocked',
          proceed: modelsHarness.proceedSpy,
          reset: modelsHarness.resetSpy,
        }
      : { status: 'idle' },
}))

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useMutation: ((
      options: UseMutationOptions<unknown, Error, unknown, unknown>,
      qc?: QueryClient
    ) => {
      const result = (actual.useMutation as typeof UseMutationFn)(options, qc)
      const mutateSpy = vi.fn((vars: unknown) =>
        options.mutationFn ? options.mutationFn(vars, {} as never) : undefined
      )
      modelsHarness.mutations.push({ options, mutateSpy })
      if (!modelsHarness.hooks) return result
      return {
        ...result,
        isPending: Boolean(modelsHarness.pendingPredicate?.(options)),
        mutate: mutateSpy,
      }
    }) as typeof UseMutationFn,
  }
})

vi.mock('@/components/confirm-dialog', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@/components/confirm-dialog')>()
  return {
    ConfirmDialog: (props: (typeof modelsHarness.confirmDialogs)[number]) => {
      modelsHarness.confirmDialogs.push(props)
      return actual.ConfirmDialog(props as never)
    },
  }
})

vi.mock('@/components/ui/alert-dialog', () => ({
  AlertDialog: ({
    open,
    onOpenChange,
    children,
  }: {
    open?: boolean
    onOpenChange?: (open: boolean) => void
    children?: ReactNode
  }) => {
    modelsHarness.alertOpenChange = onOpenChange ?? null
    if (open) return <div data-slot='alert-dialog'>{children}</div>
    return modelsHarness.renderClosingContent ? (
      <div data-slot='alert-dialog-closing'>{children}</div>
    ) : null
  },
  AlertDialogContent: ({
    children,
    onOpenAutoFocus,
    onCloseAutoFocus,
    onEscapeKeyDown,
  }: {
    children?: ReactNode
    onOpenAutoFocus?: (event: { preventDefault: () => void }) => void
    onCloseAutoFocus?: (event: { preventDefault: () => void }) => void
    onEscapeKeyDown?: (event: { preventDefault: () => void }) => void
  }) => {
    modelsHarness.alertOpenAutoFocus = onOpenAutoFocus ?? null
    modelsHarness.alertCloseAutoFocus = onCloseAutoFocus ?? null
    modelsHarness.alertEscapeKeyDown = onEscapeKeyDown ?? null
    return <div data-slot='alert-dialog-content'>{children}</div>
  },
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
      modelsHarness.buttonClicks.push({
        label: textOf(props.children).trim(),
        onClick: props.onClick as (() => void) | undefined,
        disabled: props.disabled,
      })
      return actual.Button(props)
    },
  }
})

vi.mock('@/components/ui/dialog', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/components/ui/dialog')>()
  const Pass = ({ children }: { children?: React.ReactNode }) => <>{children}</>
  return {
    ...actual,
    Dialog: (props: React.ComponentProps<typeof actual.Dialog>) => {
      modelsHarness.dialogs.push({
        open: props.open,
        onOpenChange: props.onOpenChange,
      })
      return actual.Dialog(props)
    },
    DialogContent: Pass,
    DialogFooter: Pass,
    DialogClose: Pass,
  }
})

vi.mock('@/components/ui/tabs', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/components/ui/tabs')>()
  return {
    ...actual,
    Tabs: (props: React.ComponentProps<typeof actual.Tabs>) => {
      modelsHarness.tabsProps.push({
        value: props.value,
        onValueChange: props.onValueChange,
      })
      return actual.Tabs(props)
    },
    TabsList: (props: React.ComponentProps<typeof actual.TabsList>) => {
      if (
        props['aria-label'] === '模型平台' &&
        modelsHarness.platformTabsElement &&
        'ref' in props &&
        props.ref &&
        typeof props.ref === 'object'
      ) {
        ;(props.ref as { current: unknown }).current =
          modelsHarness.platformTabsElement
      }
      return actual.TabsList(props)
    },
  }
})

describe('Google Gemini model row', () => {
  it('prefers medium, falls back to the lowest available tier, and retains explicit off or high', () => {
    expect(preferredGeminiDefaultEffort(['high', 'low', 'medium'])).toBe(
      'medium'
    )
    expect(preferredGeminiDefaultEffort(['xhigh', 'high'])).toBe('high')
    expect(preferredGeminiDefaultEffort(['high', 'low'])).toBe('low')
    expect(preferredGeminiDefaultEffort([])).toBe('medium')
    for (const effort of ['high', 'off'] as const) {
      expect(
        geminiDefaultEffort({
          id: 'gemini-4-neon',
          capabilities: {
            supported_efforts: ['low', 'medium', 'high'],
            min_effort: 'low',
          },
          params: { default_effort: effort, default_effort_pinned: true },
        })
      ).toBe(effort)
    }
  })

  it('shows default medium thinking effort when unset, supported efforts, output cap, aliases, and dynamic effort editor', () => {
    const html = renderToStaticMarkup(
      <ModelRow
        model={{
          id: 'gemini-4-neon',
          display_name: 'Gemini 4 Neon',
          family: 'gemini',
          enabled: true,
          aliases: ['neon-alias'],
          capabilities: {
            context_window: 1_000_000,
            supports_1m: true,
            supports_thinking: true,
            supports_effort: true,
            supported_efforts: ['low', 'medium', 'high', 'xhigh'],
            min_effort: 'low',
            thinking: {
              supported: true,
              types: {
                adaptive: { supported: true },
                enabled: { supported: true },
              },
            },
            effort: {
              supported: true,
              low: { supported: true },
              medium: { supported: true },
              high: { supported: true },
              xhigh: { supported: true },
              max: { supported: true },
            },
          },
          params: {
            max_tokens_default: 16384,
            max_tokens_cap: 65536,
          },
        }}
        live
        pol={{ defaults: {} }}
        pricing={{
          id: 'gemini-4-neon',
          source: 'builtin',
          effective: {
            input: 2,
            output: 12,
            cache_read: 0.2,
            cache_5m: 0,
            cache_1h: 0,
            tiers: [
              {
                above: 200_000,
                input: 4,
                output: 18,
                cache_read: 0.4,
                cache_5m: 0,
                cache_1h: 0,
              },
            ],
          },
        }}
        open
        platform='google'
        onToggleOpen={() => {}}
        onToggleEnabled={() => {}}
        onModel={() => {}}
        onParam={() => {}}
        onPass1m={() => {}}
      />
    )
    expect(html).toContain('Gemini 4 Neon')
    expect(html).toContain('上下文')
    expect(html).toContain('输出上限')
    expect(html).toContain('65K')
    expect(html).toContain('支持思考等级')
    expect(html).toContain('low / medium / high / xhigh')
    expect(html).toContain('缺省 effort')
    expect(html).toContain('neon-alias')
    expect(html).toContain('模型覆写')
    expect(html).toContain('别名')
    expect(html).toContain('默认 max_tokens')
    expect(html).toContain('max_tokens 上限')
    expect(html).toContain('缺省思考等级')
    expect(html).toContain('medium（默认）')
    expect(html).toContain('medium（有 medium 档取 medium，否则取最低可用档）')
    expect(html).toContain('内置')
    expect(html).toContain('&gt;200k')

    // Gemini Helium renders all 5 thinking tiers, gemini-4-helium alias, default medium, and flat pricing
    const heliumHtml = renderToStaticMarkup(
      <ModelRow
        model={{
          id: 'gemini-helium',
          display_name: 'Gemini Helium',
          family: 'gemini',
          enabled: true,
          aliases: ['gemini-4-helium'],
          capabilities: {
            context_window: 1_000_000,
            supports_1m: true,
            supports_thinking: true,
            supports_effort: true,
            supported_efforts: ['minimal', 'low', 'medium', 'high', 'xhigh'],
            min_effort: 'minimal',
            thinking: {
              supported: true,
              types: {
                adaptive: { supported: true },
                enabled: { supported: true },
              },
            },
            effort: {
              supported: true,
              minimal: { supported: true },
              low: { supported: true },
              medium: { supported: true },
              high: { supported: true },
              xhigh: { supported: true },
              max: { supported: true },
            },
          },
          params: {
            max_tokens_default: 16384,
            max_tokens_cap: 65536,
            default_effort: 'medium',
          },
        }}
        live
        pol={{ defaults: {} }}
        pricing={{
          id: 'gemini-helium',
          source: 'builtin',
          effective: {
            input: 1.5,
            output: 7.5,
            cache_read: 0.075,
            cache_5m: 1.5,
            cache_1h: 1.5,
            tiers: [],
          },
        }}
        open
        platform='google'
        onToggleOpen={() => {}}
        onToggleEnabled={() => {}}
        onModel={() => {}}
        onParam={() => {}}
        onPass1m={() => {}}
      />
    )
    expect(heliumHtml).toContain('Gemini Helium')
    expect(heliumHtml).toContain('gemini-4-helium')
    expect(heliumHtml).toContain('minimal / low / medium / high / xhigh')
    expect(heliumHtml).toContain('medium（默认）')
    expect(heliumHtml).not.toContain('&gt;200k')
  })

  it('displays 关闭 when default_effort is off and disables effort selector when effort is unsupported', () => {
    const offHtml = renderToStaticMarkup(
      <ModelRow
        model={{
          id: 'gemini-4-argon',
          display_name: 'Gemini 4 Argon',
          family: 'gemini',
          enabled: true,
          capabilities: {
            context_window: 1_000_000,
            supports_1m: true,
            supports_thinking: true,
            supports_effort: true,
            supported_efforts: ['low', 'medium', 'high'],
            min_effort: 'low',
          },
          params: { default_effort: 'off', default_effort_pinned: true },
        }}
        live
        pol={{ defaults: {} }}
        pricing={null}
        open={false}
        platform='google'
        onToggleOpen={() => {}}
        onToggleEnabled={() => {}}
        onModel={() => {}}
        onParam={() => {}}
        onPass1m={() => {}}
      />
    )
    expect(offHtml).toContain('关闭')
    expect(offHtml).toContain('未设置别名')

    const imageHtml = renderToStaticMarkup(
      <ModelRow
        model={{
          id: 'gemini-3.1-flash-image',
          display_name: 'Nano Banana 2',
          family: 'gemini',
          enabled: true,
          aliases: ['nano-banana-2'],
          capabilities: {
            context_window: 1_000_000,
            supports_1m: true,
            supports_thinking: false,
            supports_effort: false,
            thinking_mode: 'none',
            supported_efforts: [],
          },
          params: { default_effort: 'off' },
        }}
        live
        pol={{ defaults: {} }}
        pricing={null}
        open
        platform='google'
        onToggleOpen={() => {}}
        onToggleEnabled={() => {}}
        onModel={() => {}}
        onParam={() => {}}
        onPass1m={() => {}}
      />
    )
    expect(imageHtml).toContain('Nano Banana 2')
    expect(imageHtml).toContain('nano-banana-2')
    expect(imageHtml).toContain('不支持')
    expect(imageHtml).toContain('关闭')
    expect(imageHtml).toContain('该模型不支持思考等级（effort），已固定关闭。')
    expect(imageHtml).toMatch(/disabled=""[^>]*>/)
  })

  it('renders Antigravity 3P badge on anti-claude-* rows and Google 3P toggle card state', () => {
    const agClaudeHtml = renderToStaticMarkup(
      <ModelRow
        model={{
          id: 'anti-claude-opus-4-6',
          display_name: 'Claude Opus 4.6',
          family: 'claude',
          enabled: true,
          aliases: [],
          capabilities: {
            context_window: 200_000,
            supports_1m: false,
            supports_thinking: true,
            supports_effort: true,
            supported_efforts: ['low', 'medium', 'high', 'xhigh'],
            min_effort: 'low',
          },
          params: {
            max_tokens_default: 16384,
            max_tokens_cap: 65536,
            default_effort: 'low',
          },
        }}
        live
        pol={{ allow_third_party_models: true, defaults: {} }}
        pricing={null}
        open
        platform='google'
        onToggleOpen={() => {}}
        onToggleEnabled={() => {}}
        onModel={() => {}}
        onParam={() => {}}
        onPass1m={() => {}}
      />
    )
    expect(agClaudeHtml).toContain('Claude Opus 4.6')
    expect(agClaudeHtml).toContain('Antigravity 3P')
    expect(agClaudeHtml).toContain(
      'Antigravity 第三方模型（anti- 前缀与原生 Claude 池隔离）'
    )

    const enabledToggleHtml = renderToStaticMarkup(
      <GoogleThirdPartyToggleCard checked={true} onCheckedChange={() => {}} />
    )
    expect(enabledToggleHtml).toContain('id="gemini-allow-third-party"')
    expect(enabledToggleHtml).toContain('aria-checked="true"')
    expect(enabledToggleHtml).toContain(
      '允许 Antigravity 第三方模型（anti-claude-* / ag-gpt-*）'
    )

    const disabledToggleHtml = renderToStaticMarkup(
      <GoogleThirdPartyToggleCard checked={false} onCheckedChange={() => {}} />
    )
    expect(disabledToggleHtml).toContain('aria-checked="false"')

    expect(
      hydratePolicy({ allow_third_party_models: false, models: {} })
        .allow_third_party_models
    ).toBe(false)
    expect(
      hydratePolicy({ allow_third_party_models: true, models: {} })
        .allow_third_party_models
    ).toBe(true)
  })

  it('confirms expand, platform switch, all 3 catalog syncs, reset, and leave blocker with dialog-scoped isLoading lock', () => {
    vi.stubGlobal('location', { origin: 'http://localhost' })
    vi.stubGlobal('window', {
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    })
    const apiSpy = vi
      .spyOn(apiModule, 'api')
      .mockResolvedValue({ ok: true } as never)
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const mkModel = (displayName: string, family: string) => ({
      display_name: displayName,
      family,
      enabled: true,
      aliases: [],
      capabilities: {
        context_window: 200_000,
        supports_1m: false,
        supports_thinking: false,
        supports_effort: false,
      },
      params: { max_tokens_default: 4096, max_tokens_cap: 8192 },
    })
    client.setQueryData(modelPolicyQueryOptions('anthropic', true).queryKey, {
      policy: {
        models: {
          'claude-m1': mkModel('Claude M1', 'claude'),
          'claude-m2': mkModel('Claude M2', 'claude'),
        },
      },
      effective: [],
      image_tools: [],
    })
    client.setQueryData(['panel', 'model-policy', 'openai'], {
      policy: {
        models: { 'gpt-5': mkModel('GPT 5', 'gpt') },
      },
      effective: [],
      image_tools: [],
    })
    client.setQueryData(['panel', 'model-policy', 'google'], {
      policy: {
        models: { 'gemini-3': mkModel('Gemini 3', 'gemini') },
      },
      effective: [],
      image_tools: [],
    })
    client.setQueryData(['panel', 'pricing'], { policy: {} })

    class FakeTabEl {
      id: string
      isConnected = true
      disabled = false
      onFocusActivate?: () => void
      focus = vi.fn()
      constructor(id: string) {
        this.id = id
      }
      hasAttribute() {
        return false
      }
      getAttribute() {
        return null
      }
      getClientRects() {
        return [{}]
      }
    }
    const anthropicTabEl = new FakeTabEl('tab-anthropic')
    const openaiTabEl = new FakeTabEl('tab-openai')
    const googleTabEl = new FakeTabEl('tab-google')
    let currentPlatform: 'anthropic' | 'openai' | 'google' = 'anthropic'
    let activeEl: FakeTabEl = anthropicTabEl
    for (const tab of [anthropicTabEl, openaiTabEl, googleTabEl]) {
      tab.focus = vi.fn(() => {
        activeEl = tab
        tab.onFocusActivate?.()
      })
    }
    vi.stubGlobal('HTMLElement', FakeTabEl)
    vi.stubGlobal('getComputedStyle', () => ({ visibility: 'visible' }))
    vi.stubGlobal('document', {
      body: new FakeTabEl('body'),
      get activeElement() {
        return activeEl
      },
      querySelectorAll: () => [],
      getElementById: () => null,
      querySelector: () => null,
    })

    modelsHarness.platformTabsElement = {
      querySelector: vi.fn((selector: string) => {
        if (selector === '[data-platform="anthropic"]') return anthropicTabEl
        if (selector === '[data-platform="openai"]') return openaiTabEl
        if (selector === '[data-platform="google"]') return googleTabEl
        if (selector === '[role="tab"][aria-selected="true"]') {
          if (currentPlatform === 'openai') return openaiTabEl
          if (currentPlatform === 'google') return googleTabEl
          return anthropicTabEl
        }
        return null
      }),
    }
    modelsHarness.hooks = {
      values: [],
      cursor: 0,
      refs: [],
      refCursor: 0,
      effectDeps: [],
      effectCursor: 0,
    }
    modelsHarness.runEffects = true
    modelsHarness.pendingEffects.length = 0
    modelsHarness.blockerStatus = 'idle'
    modelsHarness.proceedSpy.mockReset()
    modelsHarness.resetSpy.mockReset()

    const renderPage = (opts?: { closingFrame?: boolean }) => {
      modelsHarness.hooks!.cursor = 0
      modelsHarness.hooks!.refCursor = 0
      modelsHarness.hooks!.effectCursor = 0
      modelsHarness.confirmDialogs.length = 0
      modelsHarness.buttonClicks.length = 0
      modelsHarness.dialogs.length = 0
      modelsHarness.tabsProps.length = 0
      modelsHarness.mutations.length = 0
      modelsHarness.renderClosingContent = Boolean(opts?.closingFrame)
      const html = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <ModelsPage />
        </QueryClientProvider>
      )
      modelsHarness.renderClosingContent = false
      const plat = modelsHarness.tabsProps.find((t) =>
        ['anthropic', 'openai', 'google'].includes(t.value ?? '')
      )?.value
      if (plat === 'anthropic' || plat === 'openai' || plat === 'google') {
        currentPlatform = plat
      }
      while (modelsHarness.pendingEffects.length > 0) {
        const fx = modelsHarness.pendingEffects.shift()
        fx?.()
      }
      return html
    }

    const platformTabs = () =>
      modelsHarness.tabsProps.find((t) =>
        ['anthropic', 'openai', 'google'].includes(t.value ?? '')
      )
    openaiTabEl.onFocusActivate = () => {
      if (currentPlatform !== 'openai')
        platformTabs()?.onValueChange?.('openai')
    }
    googleTabEl.onFocusActivate = () => {
      if (currentPlatform !== 'google')
        platformTabs()?.onValueChange?.('google')
    }

    const assertDialogButtonDisabled = (html: string, label: string) => {
      const dialogHtml = html.split('data-slot="alert-dialog-content"')[1] ?? ''
      expect(dialogHtml).toMatch(
        new RegExp(`<button[^>]*disabled=""[^>]*>(?:(?!<\\/button>).)*${label}`)
      )
    }

    try {
      // Initial render + effect hydrates draft === savedSnap (!dirty)
      renderPage()
      renderPage()

      // Make dirty on anthropic via batch invert
      modelsHarness.buttonClicks.find((b) => b.label === '反选')?.onClick?.()
      renderPage()

      // 1. Expand model switch confirmation (dirty + another model already open)
      modelsHarness.dialogs[0]?.onOpenChange?.(true)
      renderPage()
      expect(modelsHarness.dialogs[0]?.open).toBe(true)
      expect(modelsHarness.dialogs[1]?.open).toBe(false)
      modelsHarness.dialogs[1]?.onOpenChange?.(true)
      renderPage()
      const expandDialog = modelsHarness.confirmDialogs.find(
        (d) => d.title === '切换模型？'
      )
      expect(expandDialog?.open).toBe(true)
      expect(expandDialog?.confirmText).toBe('切换模型')
      expandDialog?.onOpenChange(false)
      renderPage()
      expect(modelsHarness.dialogs[0]?.open).toBe(true)
      expect(modelsHarness.dialogs[1]?.open).toBe(false)

      modelsHarness.dialogs[1]?.onOpenChange?.(true)
      renderPage()
      modelsHarness.confirmDialogs
        .find((d) => d.title === '切换模型？')
        ?.handleConfirm?.()
      renderPage()
      expect(modelsHarness.dialogs[1]?.open).toBe(true)

      // 2. Platform switch confirmation cancels back to active tab ref on closing frame, or confirms to new active tab
      activeEl = openaiTabEl
      platformTabs()?.onValueChange?.('openai')
      const openSwitchHtml = renderPage()
      expect(apiSpy).not.toHaveBeenCalled()
      expect(openSwitchHtml.match(/data-slot="alert-dialog"/g)?.length).toBe(1)
      const platformDialog = modelsHarness.confirmDialogs.find(
        (d) => d.title === '切换号池？'
      )
      expect(platformDialog?.open).toBe(true)
      expect(platformDialog?.confirmText).toBe('切换号池')
      expect(platformDialog?.returnFocusRef?.current).toBe(anthropicTabEl)
      expect(platformTabs()?.value).toBe('anthropic')
      modelsHarness.alertOpenAutoFocus?.({ preventDefault: vi.fn() })

      // Cancel once: simulate real closing frame (returnFocusRef becomes undefined) and execute closing onCloseAutoFocus
      anthropicTabEl.focus.mockClear()
      openaiTabEl.focus.mockClear()
      modelsHarness.alertOpenChange?.(false)
      renderPage({ closingFrame: true })
      const cancelClosingDialog = modelsHarness.confirmDialogs[0]
      expect(cancelClosingDialog?.open).toBe(false)
      expect(cancelClosingDialog?.returnFocusRef).toBeUndefined()
      const cancelCloseEvent = { preventDefault: vi.fn() }
      modelsHarness.alertCloseAutoFocus?.(cancelCloseEvent)
      expect(cancelCloseEvent.preventDefault).toHaveBeenCalled()
      expect(anthropicTabEl.focus).toHaveBeenCalledWith({
        preventScroll: true,
      })
      expect(openaiTabEl.focus).not.toHaveBeenCalled()

      const afterCancelHtml = renderPage()
      expect(afterCancelHtml).not.toContain('data-slot="alert-dialog"')
      expect(afterCancelHtml).toContain('有未保存更改')
      expect(platformTabs()?.value).toBe('anthropic')
      expect(activeEl).toBe(anthropicTabEl)

      // Confirm platform switch: open again -> confirm -> closing frame focuses newly selected OpenAI tab
      activeEl = openaiTabEl
      platformTabs()?.onValueChange?.('openai')
      renderPage()
      modelsHarness.alertOpenAutoFocus?.({ preventDefault: vi.fn() })
      openaiTabEl.focus.mockClear()
      modelsHarness.confirmDialogs
        .find((d) => d.title === '切换号池？')
        ?.handleConfirm?.()
      renderPage({ closingFrame: true })
      modelsHarness.alertCloseAutoFocus?.({ preventDefault: vi.fn() })
      expect(openaiTabEl.focus).toHaveBeenCalledWith({ preventScroll: true })
      expect(activeEl).toBe(openaiTabEl)
      const afterConfirmHtml = renderPage()
      expect(afterConfirmHtml).not.toContain('data-slot="alert-dialog"')
      expect(platformTabs()?.value).toBe('openai')

      // Switch back to anthropic (now clean) and make dirty again for reset / sync checks
      platformTabs()?.onValueChange?.('anthropic')
      renderPage()
      renderPage()
      modelsHarness.buttonClicks.find((b) => b.label === '反选')?.onClick?.()
      renderPage()

      // 3. Reset confirmation & dialog-scoped isLoading lock
      modelsHarness.buttonClicks
        .find((b) => b.label === '恢复默认')
        ?.onClick?.()
      expect(apiSpy).not.toHaveBeenCalled()
      renderPage()
      const resetDialog = modelsHarness.confirmDialogs.find(
        (d) => d.title === '恢复官方默认模型矩阵？'
      )
      expect(resetDialog?.open).toBe(true)
      expect(resetDialog?.confirmText).toBe('恢复默认')
      resetDialog?.handleConfirm?.()
      expect(apiSpy).toHaveBeenCalledWith('/api/panel/model-policy/reset', {
        method: 'POST',
        body: JSON.stringify({ platform: 'anthropic' }),
      })

      modelsHarness.pendingPredicate = (opts) =>
        String(opts.mutationFn).includes('/model-policy/reset')
      apiSpy.mockClear()
      const pendingResetHtml = renderPage()
      const pendingReset = modelsHarness.confirmDialogs.find(
        (d) => d.title === '恢复官方默认模型矩阵？'
      )
      expect(pendingReset?.isLoading).toBe(true)
      assertDialogButtonDisabled(pendingResetHtml, '恢复默认')
      pendingReset?.handleConfirm?.()
      expect(apiSpy).not.toHaveBeenCalled()
      pendingReset?.onOpenChange(false)
      modelsHarness.pendingPredicate = null
      renderPage()
      modelsHarness.confirmDialogs
        .find((d) => d.title === '恢复官方默认模型矩阵？')
        ?.onOpenChange(false)
      renderPage()

      // 4. All 3 catalog sync confirm/cancel/isLoading checks
      const syncCases = [
        {
          platform: 'anthropic',
          triggerLabel: '同步 Worker',
          endpoint: '/api/panel/model-policy/sync-worker',
        },
        {
          platform: 'openai',
          triggerLabel: '同步 GPT',
          endpoint: '/api/panel/model-policy/sync-codex',
        },
        {
          platform: 'google',
          triggerLabel: '同步 Google',
          endpoint: '/api/panel/model-policy/sync-gemini',
        },
      ] as const

      for (const sc of syncCases) {
        if (platformTabs()?.value !== sc.platform) {
          platformTabs()?.onValueChange?.(sc.platform)
          renderPage()
          const switchDlg = modelsHarness.confirmDialogs.find(
            (d) => d.title === '切换号池？'
          )
          if (switchDlg?.open) {
            switchDlg.handleConfirm?.()
            renderPage()
          }
          renderPage()
          modelsHarness.buttonClicks
            .find((b) => b.label === '反选')
            ?.onClick?.()
          renderPage()
        }

        apiSpy.mockClear()
        modelsHarness.buttonClicks
          .find((b) => b.label === sc.triggerLabel)
          ?.onClick?.()
        expect(apiSpy).not.toHaveBeenCalled()
        renderPage()
        const syncDlg = modelsHarness.confirmDialogs.find(
          (d) => d.title === '同步模型目录？'
        )
        expect(syncDlg?.open).toBe(true)
        expect(syncDlg?.confirmText).toBe('同步目录')
        syncDlg?.onOpenChange(false)
        expect(apiSpy).not.toHaveBeenCalled()
        renderPage()

        modelsHarness.buttonClicks
          .find((b) => b.label === sc.triggerLabel)
          ?.onClick?.()
        renderPage()
        modelsHarness.confirmDialogs
          .find((d) => d.title === '同步模型目录？')
          ?.handleConfirm?.()
        expect(apiSpy).toHaveBeenCalledWith(sc.endpoint, {
          method: 'POST',
          body: '{}',
        })

        modelsHarness.pendingPredicate = (opts) =>
          String(opts.mutationFn).includes(sc.endpoint)
        apiSpy.mockClear()
        const pendingSyncHtml = renderPage()
        const pendingSync = modelsHarness.confirmDialogs.find(
          (d) => d.title === '同步模型目录？'
        )
        expect(pendingSync?.isLoading).toBe(true)
        assertDialogButtonDisabled(pendingSyncHtml, '同步目录')
        pendingSync?.handleConfirm?.()
        expect(apiSpy).not.toHaveBeenCalled()

        modelsHarness.pendingPredicate = null
        renderPage()
        modelsHarness.confirmDialogs
          .find((d) => d.title === '同步模型目录？')
          ?.onOpenChange(false)
        renderPage()
      }

      // 5. Route leave blocker opens ConfirmDialog and invokes proceed / reset
      modelsHarness.blockerStatus = 'blocked'
      const pageHtml = renderPage()
      expect(pageHtml).toContain('aria-label="按模型系列筛选"')
      expect(pageHtml).toContain('aria-pressed="true"')
      expect(pageHtml).toContain('border-destructive/45')
      const leaveDialog = modelsHarness.confirmDialogs.find(
        (d) => d.title === '放弃未保存更改？'
      )
      expect(leaveDialog?.open).toBe(true)
      expect(leaveDialog?.confirmText).toBe('离开页面')
      leaveDialog?.onOpenChange(false)
      expect(modelsHarness.resetSpy).toHaveBeenCalledTimes(1)
      leaveDialog?.handleConfirm?.()
      expect(modelsHarness.proceedSpy).toHaveBeenCalledTimes(1)

      // 6. Slow platform response (q.isLoading=true) keeps platform TabsList mounted so returnFocusRef never falls back to CopyChip
      modelsHarness.blockerStatus = 'idle'
      client.removeQueries({ queryKey: ['panel', 'model-policy', 'openai'] })
      const loadingPageHtml = renderPage()
      expect(loadingPageHtml).toContain('aria-label="模型平台"')
      expect(loadingPageHtml).toContain('data-platform="openai"')
    } finally {
      modelsHarness.hooks = null
      modelsHarness.runEffects = false
      modelsHarness.pendingEffects.length = 0
      modelsHarness.pendingPredicate = null
      modelsHarness.platformTabsElement = null
      modelsHarness.blockerStatus = 'idle'
      apiSpy.mockRestore()
      vi.unstubAllGlobals()
      client.clear()
    }
  })

  it('keeps reset dialog open when an earlier direct sync resolves first and reset fails', () => {
    vi.stubGlobal('location', { origin: 'http://localhost' })
    vi.stubGlobal('window', {
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    })
    const apiSpy = vi
      .spyOn(apiModule, 'api')
      .mockResolvedValue({ synced: 2 } as never)
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(modelPolicyQueryOptions('anthropic', true).queryKey, {
      policy: {
        models: {
          'claude-m1': {
            display_name: 'Claude M1',
            family: 'claude',
            enabled: true,
            aliases: [],
            capabilities: {},
            params: { max_tokens_default: 4096, max_tokens_cap: 8192 },
          },
        },
      },
      effective: [],
      image_tools: [],
    })
    client.setQueryData(['panel', 'pricing'], { policy: {} })
    modelsHarness.hooks = {
      values: [],
      cursor: 0,
      refs: [],
      refCursor: 0,
      effectDeps: [],
      effectCursor: 0,
    }
    modelsHarness.runEffects = true
    modelsHarness.pendingEffects.length = 0
    modelsHarness.toastError.mockReset()
    modelsHarness.toastSuccess.mockReset()

    const renderPage = () => {
      modelsHarness.hooks!.cursor = 0
      modelsHarness.hooks!.refCursor = 0
      modelsHarness.hooks!.effectCursor = 0
      modelsHarness.confirmDialogs.length = 0
      modelsHarness.buttonClicks.length = 0
      modelsHarness.mutations.length = 0
      renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <ModelsPage />
        </QueryClientProvider>
      )
      while (modelsHarness.pendingEffects.length > 0) {
        const fx = modelsHarness.pendingEffects.shift()
        fx?.()
      }
    }

    try {
      renderPage()
      renderPage()

      // !dirty: clicking sync triggers direct mutation without opening ConfirmDialog
      const syncMut = modelsHarness.mutations.find((m) =>
        String(m.options.mutationFn).includes('/model-policy/sync-worker')
      )
      modelsHarness.buttonClicks
        .find((b) => b.label === '同步 Worker')
        ?.onClick?.()
      expect(syncMut?.mutateSpy).toHaveBeenCalledWith(undefined)
      renderPage()
      expect(modelsHarness.confirmDialogs.find((d) => d.open)).toBeUndefined()

      // Edit policy then open and confirm reset dialog
      modelsHarness.buttonClicks.find((b) => b.label === '反选')?.onClick?.()
      renderPage()
      modelsHarness.buttonClicks
        .find((b) => b.label === '恢复默认')
        ?.onClick?.()
      renderPage()
      const resetDialog = modelsHarness.confirmDialogs.find(
        (d) => d.title === '恢复官方默认模型矩阵？'
      )
      expect(resetDialog?.open).toBe(true)
      resetDialog?.handleConfirm?.()
      const resetMut = modelsHarness.mutations.find((m) =>
        String(m.options.mutationFn).includes('/model-policy/reset')
      )
      const resetReqId = resetMut?.mutateSpy.mock.calls[0]?.[0]
      expect(typeof resetReqId).toBe('number')

      // Earlier direct sync finishes first -> must NOT close reset dialog
      syncMut?.options.onSuccess?.(
        { synced: 2 },
        undefined,
        undefined,
        {} as never
      )
      renderPage()
      expect(
        modelsHarness.confirmDialogs.find(
          (d) => d.title === '恢复官方默认模型矩阵？'
        )?.open
      ).toBe(true)

      // Subsequent reset fails -> dialog remains open and shows error toast
      resetMut?.options.onError?.(
        new Error('恢复默认失败'),
        resetReqId,
        undefined,
        {} as never
      )
      renderPage()
      expect(
        modelsHarness.confirmDialogs.find(
          (d) => d.title === '恢复官方默认模型矩阵？'
        )?.open
      ).toBe(true)
      expect(modelsHarness.toastError).toHaveBeenCalledWith('恢复默认失败')

      // Matching reset success closes dialog
      resetMut?.options.onSuccess?.({}, resetReqId, undefined, {} as never)
      renderPage()
      expect(modelsHarness.confirmDialogs.find((d) => d.open)).toBeUndefined()
    } finally {
      modelsHarness.hooks = null
      modelsHarness.runEffects = false
      modelsHarness.pendingEffects.length = 0
      apiSpy.mockRestore()
      vi.unstubAllGlobals()
      client.clear()
    }
  })

  it('ConfirmDialog restores focus to trigger, adjacent sibling or main when removed, explicit returnFocusRef on closing frame, and blocks Esc while loading', () => {
    class FakeEl {
      isConnected = true
      visible = true
      disabled = false
      focus = vi.fn()
      hasAttribute() {
        return false
      }
      getAttribute() {
        return null
      }
      getClientRects() {
        return this.visible ? [{}] : []
      }
    }
    const triggerEl = new FakeEl()
    const siblingEl = new FakeEl()
    const explicitTabEl = new FakeEl()
    const mainEl = new FakeEl()
    let activeEl: FakeEl = triggerEl
    let focusableList: FakeEl[] = [triggerEl, siblingEl]

    vi.stubGlobal('HTMLElement', FakeEl)
    vi.stubGlobal('getComputedStyle', () => ({ visibility: 'visible' }))
    vi.stubGlobal('document', {
      body: new FakeEl(),
      get activeElement() {
        return activeEl
      },
      querySelectorAll: () => focusableList,
      getElementById: (id: string) => (id === 'main-content' ? mainEl : null),
      querySelector: () => null,
    })

    modelsHarness.hooks = {
      values: [],
      cursor: 0,
      refs: [],
      refCursor: 0,
      effectDeps: [],
      effectCursor: 0,
    }
    modelsHarness.runEffects = true

    const renderDlg = (
      open: boolean,
      returnFocusRef?: React.RefObject<HTMLElement | null>,
      opts?: {
        closingFrame?: boolean
        isLoading?: boolean
        onOpenChange?: (next: boolean) => void
      }
    ) => {
      modelsHarness.hooks!.cursor = 0
      modelsHarness.hooks!.refCursor = 0
      modelsHarness.hooks!.effectCursor = 0
      modelsHarness.alertOpenChange = null
      modelsHarness.alertOpenAutoFocus = null
      modelsHarness.alertCloseAutoFocus = null
      modelsHarness.alertEscapeKeyDown = null
      modelsHarness.renderClosingContent = Boolean(opts?.closingFrame)
      const html = renderToStaticMarkup(
        <ConfirmDialog
          open={open}
          onOpenChange={opts?.onOpenChange ?? (() => {})}
          title='确认操作'
          desc='描述'
          isLoading={opts?.isLoading}
          returnFocusRef={returnFocusRef}
          handleConfirm={() => {}}
        />
      )
      modelsHarness.renderClosingContent = false
      while (modelsHarness.pendingEffects.length > 0) {
        const fx = modelsHarness.pendingEffects.shift()
        fx?.()
      }
      return html
    }

    try {
      // Case 1: returns focus to active trigger on closing frame
      renderDlg(false)
      activeEl = triggerEl
      focusableList = [triggerEl, siblingEl]
      renderDlg(true)
      modelsHarness.alertOpenAutoFocus?.({ preventDefault: vi.fn() })
      renderDlg(false, undefined, { closingFrame: true })
      const preventDefault = vi.fn()
      modelsHarness.alertCloseAutoFocus?.({ preventDefault })
      expect(preventDefault).toHaveBeenCalled()
      expect(triggerEl.focus).toHaveBeenCalledWith({ preventScroll: true })

      // Case 2: trigger removed from DOM -> falls back to adjacent sibling, then main when siblings gone
      triggerEl.focus.mockClear()
      triggerEl.isConnected = true
      siblingEl.isConnected = true
      renderDlg(true)
      modelsHarness.alertOpenAutoFocus?.({ preventDefault: vi.fn() })
      triggerEl.isConnected = false
      renderDlg(false, undefined, { closingFrame: true })
      modelsHarness.alertCloseAutoFocus?.({ preventDefault: vi.fn() })
      expect(triggerEl.focus).not.toHaveBeenCalled()
      expect(siblingEl.focus).toHaveBeenCalledWith({ preventScroll: true })

      siblingEl.isConnected = false
      triggerEl.isConnected = true
      renderDlg(true)
      modelsHarness.alertOpenAutoFocus?.({ preventDefault: vi.fn() })
      triggerEl.isConnected = false
      renderDlg(false, undefined, { closingFrame: true })
      modelsHarness.alertCloseAutoFocus?.({ preventDefault: vi.fn() })
      expect(mainEl.focus).toHaveBeenCalledWith({ preventScroll: true })

      // Case 3: explicit returnFocusRef captured at open still works when closing frame receives undefined
      const explicitRef = {
        current: explicitTabEl as unknown as HTMLElement,
      }
      activeEl = triggerEl
      renderDlg(true, explicitRef)
      modelsHarness.alertOpenAutoFocus?.({ preventDefault: vi.fn() })
      renderDlg(false, undefined, { closingFrame: true })
      modelsHarness.alertCloseAutoFocus?.({ preventDefault: vi.fn() })
      expect(explicitTabEl.focus).toHaveBeenCalledWith({ preventScroll: true })

      // Case 4: while isLoading, button is disabled and Esc/onOpenChange(false) are blocked
      const onOpenChange = vi.fn()
      const loadingHtml = renderDlg(true, undefined, {
        isLoading: true,
        onOpenChange,
      })
      const confirmBtn = loadingHtml
        .match(/<button\b[^>]*>[\s\S]*?<\/button>/g)
        ?.find((b) => b.includes('确认'))
      expect(confirmBtn).toContain('disabled=""')
      const escEvent = { preventDefault: vi.fn() }
      modelsHarness.alertEscapeKeyDown?.(escEvent)
      expect(escEvent.preventDefault).toHaveBeenCalledTimes(1)
      modelsHarness.alertOpenChange?.(false)
      expect(onOpenChange).not.toHaveBeenCalled()
    } finally {
      modelsHarness.hooks = null
      modelsHarness.runEffects = false
      modelsHarness.pendingEffects.length = 0
      modelsHarness.renderClosingContent = false
      modelsHarness.alertOpenChange = null
      modelsHarness.alertOpenAutoFocus = null
      modelsHarness.alertCloseAutoFocus = null
      modelsHarness.alertEscapeKeyDown = null
      vi.unstubAllGlobals()
    }
  })

  it('clears search and availability filters when returning from API tab to the same platform', () => {
    vi.stubGlobal('location', { origin: 'http://localhost' })
    vi.stubGlobal('window', {
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    })
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(modelPolicyQueryOptions('anthropic', true).queryKey, {
      policy: {
        models: {
          'claude-live': {
            display_name: 'Claude Live',
            family: 'claude',
            enabled: true,
            capabilities: { context_window: 200_000 },
            params: { max_tokens_default: 4096, max_tokens_cap: 8192 },
          },
          'claude-hidden': {
            display_name: 'Claude Hidden',
            family: 'claude',
            enabled: false,
            capabilities: { context_window: 200_000 },
            params: { max_tokens_default: 4096, max_tokens_cap: 8192 },
          },
        },
      },
      effective: [{ id: 'claude-live' }],
      image_tools: [],
    })
    client.setQueryData(['panel', 'pricing'], { policy: {} })
    client.setQueryData(['panel', 'api-endpoints', 'view-models'], {
      items: [
        {
          id: 'ep-ds',
          name: 'DeepSeek',
          protocol: 'openai',
          prefix: 'ds',
          disabled: false,
          available: true,
          models: [{ name: 'deepseek-chat', alias: 'ds-chat', pricing: null }],
        },
      ],
    })
    modelsHarness.hooks = {
      values: [],
      cursor: 0,
      refs: [],
      refCursor: 0,
      effectDeps: [],
      effectCursor: 0,
    }
    modelsHarness.runEffects = true
    modelsHarness.pendingEffects.length = 0
    const renderPage = () => {
      modelsHarness.hooks!.cursor = 0
      modelsHarness.hooks!.refCursor = 0
      modelsHarness.hooks!.effectCursor = 0
      modelsHarness.buttonClicks = []
      modelsHarness.tabsProps = []
      const html = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <ModelsPage />
        </QueryClientProvider>
      )
      while (modelsHarness.pendingEffects.length > 0) {
        modelsHarness.pendingEffects.shift()?.()
      }
      return html
    }
    try {
      renderPage() // flush initial hydration effect from query data into draft
      const initialHtml = renderPage()
      expect(initialHtml).toContain('Claude Live')
      expect(initialHtml).toContain('Claude Hidden')

      // Switch anthropic -> api
      const switchTo = (value: string) => {
        const tabs = modelsHarness.tabsProps.find(
          (t) =>
            t.value === 'anthropic' ||
            t.value === 'openai' ||
            t.value === 'google' ||
            t.value === 'api'
        )
        tabs?.onValueChange?.(value)
      }
      switchTo('api')
      const apiHtml = renderPage()
      expect(apiHtml).toContain('ds/ds-chat')

      // Enable 只看可用 on API tab
      const onlyLiveBtn = modelsHarness.buttonClicks.find(
        (b) => b.label === '只看可用'
      )
      onlyLiveBtn?.onClick?.()
      const apiFilteredHtml = renderPage()
      expect(apiFilteredHtml).toMatch(
        /aria-pressed="true"[^>]*>(?:<[^>]+>)*只看可用/
      )

      // Switch back to the SAME platform (anthropic) -> filter must be cleared
      switchTo('anthropic')
      const backHtml = renderPage()
      expect(backHtml).toContain('Claude Live')
      expect(backHtml).toContain('Claude Hidden')
      expect(backHtml).not.toMatch(
        /aria-pressed="true"[^>]*>(?:<[^>]+>)*只看可用/
      )
    } finally {
      modelsHarness.hooks = null
      modelsHarness.runEffects = false
      modelsHarness.pendingEffects.length = 0
      vi.unstubAllGlobals()
      client.clear()
    }
  })
})
