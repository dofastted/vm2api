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
import { GoogleThirdPartyToggleCard, ModelsPage } from './index'
import { ModelRow } from './model-row'
import {
  geminiDefaultEffort,
  hydratePolicy,
  preferredGeminiDefaultEffort,
} from './policy'

const modelsHarness = vi.hoisted(() => ({
  hooks: null as null | { values: unknown[]; cursor: number },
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
  pendingMutationIndex: null as number | null,
  blockerStatus: 'idle' as 'idle' | 'blocked',
  proceedSpy: vi.fn(),
  resetSpy: vi.fn(),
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
    useEffect: (
      effect: () => void | (() => void),
      deps?: readonly unknown[]
    ) => {
      if (modelsHarness.hooks) return
      return actual.useEffect(effect, deps)
    },
  }
})

vi.mock('@tanstack/react-router', () => ({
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
      const idx = modelsHarness.mutations.length
      const result = (actual.useMutation as typeof UseMutationFn)(options, qc)
      const mutateSpy = vi.fn((vars: unknown) =>
        options.mutationFn ? options.mutationFn(vars, {} as never) : undefined
      )
      modelsHarness.mutations.push({ options, mutateSpy })
      if (!modelsHarness.hooks) return result
      return {
        ...result,
        isPending: modelsHarness.pendingMutationIndex === idx,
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
    Dialog: actual.Dialog,
    DialogContent: Pass,
    DialogFooter: Pass,
    DialogClose: Pass,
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

  it('replaces window.confirm on ModelsPage with ConfirmDialog and locks confirm while isLoading', () => {
    vi.stubGlobal('location', { origin: 'http://localhost' })
    const apiSpy = vi
      .spyOn(apiModule, 'api')
      .mockResolvedValue({ ok: true } as never)
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['panel', 'model-policy', 'anthropic'], {
      policy: { models: {} },
      effective: [],
      image_tools: [],
    })
    client.setQueryData(['panel', 'pricing'], { policy: {} })
    modelsHarness.hooks = { values: [], cursor: 0 }
    modelsHarness.blockerStatus = 'idle'
    modelsHarness.proceedSpy.mockReset()
    modelsHarness.resetSpy.mockReset()

    const renderPage = () => {
      modelsHarness.hooks!.cursor = 0
      modelsHarness.confirmDialogs.length = 0
      modelsHarness.buttonClicks.length = 0
      modelsHarness.mutations.length = 0
      return renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <ModelsPage />
        </QueryClientProvider>
      )
    }

    try {
      renderPage()
      const resetTrigger = modelsHarness.buttonClicks.find(
        (b) => b.label === '恢复默认'
      )
      expect(resetTrigger).toBeDefined()
      resetTrigger?.onClick?.()
      expect(apiSpy).not.toHaveBeenCalled()

      renderPage()
      const resetDialog = modelsHarness.confirmDialogs.find(
        (d) => d.title === '恢复官方默认模型矩阵？'
      )
      expect(resetDialog?.open).toBe(true)
      resetDialog?.handleConfirm?.()
      expect(apiSpy).toHaveBeenCalledWith('/api/panel/model-policy/reset', {
        method: 'POST',
        body: JSON.stringify({ platform: 'anthropic' }),
      })

      // ModelsPage mutations: save=0, reset=1
      modelsHarness.pendingMutationIndex = 1
      apiSpy.mockClear()
      renderPage()
      const pendingReset = modelsHarness.confirmDialogs.find(
        (d) => d.title === '恢复官方默认模型矩阵？'
      )
      expect(pendingReset?.isLoading).toBe(true)
      expect(
        modelsHarness.buttonClicks.find(
          (b) => b.label === '恢复默认' && b.disabled
        )?.disabled
      ).toBe(true)
      pendingReset?.handleConfirm?.()
      expect(apiSpy).not.toHaveBeenCalled()

      // Route leave blocker opens ConfirmDialog and invokes proceed / reset
      modelsHarness.pendingMutationIndex = null
      modelsHarness.blockerStatus = 'blocked'
      renderPage()
      const leaveDialog = modelsHarness.confirmDialogs.find(
        (d) => d.title === '放弃未保存更改？'
      )
      expect(leaveDialog?.open).toBe(true)
      leaveDialog?.onOpenChange(false)
      expect(modelsHarness.resetSpy).toHaveBeenCalledTimes(1)
      leaveDialog?.handleConfirm?.()
      expect(modelsHarness.proceedSpy).toHaveBeenCalledTimes(1)
    } finally {
      modelsHarness.hooks = null
      modelsHarness.pendingMutationIndex = null
      modelsHarness.blockerStatus = 'idle'
      apiSpy.mockRestore()
      vi.unstubAllGlobals()
      client.clear()
    }
  })
})
