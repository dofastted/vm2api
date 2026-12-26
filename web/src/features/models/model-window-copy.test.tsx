import {
  type ElementType,
  type FormEvent,
  type InputHTMLAttributes,
  type ReactNode,
} from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { ApiChannelsTab } from './api-channels-tab'
import { AUTO_REVIEW_DEFAULT } from './model-mapping'
import { ModelMappingCard } from './model-mapping-card'
import { PriceSummary } from './model-parts'
import { ModelRow } from './model-row'
import { PriceOverrideDialog } from './price-override-dialog'
import { DiffMark } from './pricing-tab'
import { RepriceDialog } from './reprice-dialog'

const uiMock = vi.hoisted(() => ({
  enabled: false,
  values: [] as unknown[],
  cursor: 0,
  buttons: [] as Array<Record<string, unknown>>,
  inputs: [] as Array<InputHTMLAttributes<HTMLInputElement>>,
  forms: [] as Array<{ onSubmit?: (e: FormEvent<HTMLFormElement>) => void }>,
  dialogContents: [] as Array<Record<string, unknown>>,
  routingData: {
    codex: {
      model_mappings: {
        'codex-auto-review': 'gpt-5-nano',
        'custom-alias': 'gpt-5',
      },
    },
  } as Record<string, unknown>,
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!uiMock.enabled) return actual.useState(initial)
      const index = uiMock.cursor++
      if (index >= uiMock.values.length) {
        uiMock.values[index] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        uiMock.values[index],
        (next: unknown) => {
          uiMock.values[index] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(uiMock.values[index])
              : next
        },
      ]
    },
    useEffect: (effect: () => void | (() => void), deps?: unknown[]) => {
      if (!uiMock.enabled) return actual.useEffect(effect, deps)
    },
  }
})

function captureNodes<Rest extends unknown[], Result>(
  jsx: (type: ElementType, props: unknown, ...rest: Rest) => Result
) {
  return (type: ElementType, props: unknown, ...rest: Rest) => {
    if (uiMock.enabled) {
      if (type === 'button')
        uiMock.buttons.push(props as Record<string, unknown>)
      else if (type === 'input')
        uiMock.inputs.push(props as InputHTMLAttributes<HTMLInputElement>)
      else if (type === 'form')
        uiMock.forms.push(
          props as { onSubmit?: (e: FormEvent<HTMLFormElement>) => void }
        )
    }
    return jsx(type, props, ...rest)
  }
}

vi.mock('react/jsx-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react/jsx-runtime')>()
  return {
    ...actual,
    jsx: captureNodes(actual.jsx),
    jsxs: captureNodes(actual.jsxs),
  }
})

vi.mock('react/jsx-dev-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react/jsx-dev-runtime')>()
  return {
    ...actual,
    jsxDEV: captureNodes(actual.jsxDEV),
  }
})

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: (opts: { queryKey: readonly unknown[] }) => {
      if (uiMock.enabled && opts.queryKey[0] === 'routing') {
        return { data: uiMock.routingData, isLoading: false, error: null }
      }
      return actual.useQuery(opts as never)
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
}))

vi.mock('@/components/ui/dialog', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/components/ui/dialog')>()
  const Pass = ({
    children,
    ...rest
  }: Record<string, unknown> & { children?: ReactNode }) => {
    uiMock.dialogContents.push(rest)
    return <>{children}</>
  }
  return {
    ...actual,
    Dialog: actual.Dialog,
    DialogContent: Pass,
    DialogFooter: Pass,
    DialogClose: Pass,
  }
})

vi.mock('@/components/confirm-dialog', () => ({
  ConfirmDialog: (props: Record<string, unknown>) =>
    props.open ? (
      <div role='alertdialog'>
        <span>{props.title as ReactNode}</span>
        <span>{props.confirmText as ReactNode}</span>
        <span>{String(Boolean(props.destructive))}</span>
      </div>
    ) : null,
}))

vi.mock('@/components/ui/popover', () => ({
  Popover: ({ children }: { children?: ReactNode }) => <div>{children}</div>,
  PopoverAnchor: () => null,
  PopoverContent: ({ children }: { children?: ReactNode }) => (
    <div role='dialog'>{children}</div>
  ),
}))

describe('model context window wording', () => {
  it('renders the configured window and 1M capability from the production row', () => {
    uiMock.dialogContents = []
    const html = renderToStaticMarkup(
      <ModelRow
        model={{
          id: 'claude',
          capabilities: { context_window: 200000, supports_1m: true },
        }}
        live={false}
        pol={{ defaults: {} }}
        pricing={null}
        open
        platform='anthropic'
        onToggleOpen={() => {}}
        onToggleEnabled={() => {}}
        onModel={() => {}}
        onParam={() => {}}
        onPass1m={() => {}}
      />
    )
    expect(html).toContain('配置的上下文窗口')
    expect(html).toMatch(/配置的上下文窗口[\s\S]*value="200000"/)
    expect(html).toContain('1M 能力')
    expect(html).not.toMatch(/<div[^>]*role="button"/)
    expect(html).toContain('aria-label="配置 claude"')
    expect(html).toContain('aria-haspopup="dialog"')
    expect(
      uiMock.dialogContents.some(
        (c) => typeof c.onCloseAutoFocus === 'function'
      )
    ).toBe(true)
    expect(html).toMatch(
      /<label[^>]*for="[^"]+"[^>]*>配置的上下文窗口<\/label>/
    )
  })

  it('requires confirmation before discarding model mapping rows or price tiers and enlarges touch hit targets', () => {
    uiMock.enabled = true
    uiMock.values = []
    try {
      const qc = new QueryClient()
      const renderCard = () => {
        uiMock.cursor = 0
        uiMock.buttons = []
        uiMock.inputs = []
        uiMock.forms = []
        return renderToStaticMarkup(
          <QueryClientProvider client={qc}>
            <ModelMappingCard targets={['gpt-5', 'gpt-5-nano']} imageIds={[]} />
          </QueryClientProvider>
        )
      }
      // Run first render with seeded rows via effect-less override: start empty then trigger reset?
      // Seed state[0] directly after mount:
      renderCard()
      uiMock.values[0] = [
        { alias: AUTO_REVIEW_DEFAULT, target: 'gpt-5', fixed: true },
        { alias: 'custom-alias', target: 'gpt-5', fixed: false },
      ]
      const cardHtml = renderCard()
      expect(cardHtml).toContain('恢复默认映射')
      expect(cardHtml).toContain('删除映射')
      const resetBtn = uiMock.buttons.find(
        (b) => b['aria-label'] === `恢复 ${AUTO_REVIEW_DEFAULT} 默认映射`
      )
      ;(resetBtn?.onClick as (() => void) | undefined)?.()
      const confirmResetHtml = renderCard()
      expect(confirmResetHtml).toContain('alertdialog')
      expect(confirmResetHtml).toContain(
        `恢复 ${AUTO_REVIEW_DEFAULT} 默认映射？`
      )
      expect(confirmResetHtml).toContain('删除映射 custom-alias')

      uiMock.values = []
      const renderOverride = () => {
        uiMock.cursor = 0
        uiMock.buttons = []
        uiMock.inputs = []
        uiMock.forms = []
        return renderToStaticMarkup(
          <QueryClientProvider client={qc}>
            <PriceOverrideDialog
              open
              onOpenChange={() => {}}
              entry={
                {
                  id: 'claude-test',
                  platform: 'anthropic',
                  source: 'builtin',
                  override_key: 'anthropic/claude-test',
                  effective: {
                    input: 3,
                    output: 15,
                    cache_read: 0.3,
                    tiers: [
                      {
                        above: 200000,
                        unpriced: false,
                        input: 6,
                        output: 22.5,
                        cache_read: 0.6,
                      },
                    ],
                  },
                  mode_sources: {},
                  diff: false,
                } as never
              }
            />
          </QueryClientProvider>
        )
      }
      const overrideHtml = renderOverride()
      expect(overrideHtml).toContain('删除档位')
      expect(overrideHtml).toContain(
        'after:-inset-1 pointer-coarse:after:-inset-3.5'
      )
      expect(overrideHtml).toContain('pointer-coarse:min-h-11')
      const delTierBtn = uiMock.buttons.find(
        (b) => b['aria-label'] === '删除第 1 档'
      )
      ;(delTierBtn?.onClick as (() => void) | undefined)?.()
      const confirmTierHtml = renderOverride()
      expect(confirmTierHtml).toContain('删除第 1 档计价？')
      // Confirming should keep row until user confirms
      expect(confirmTierHtml).toContain('删除第 1 档')
    } finally {
      uiMock.enabled = false
      uiMock.values = []
    }
  })

  it('validates reprice range at field level and provides touch-clickable DiffMark popover', () => {
    uiMock.enabled = true
    uiMock.values = []
    try {
      const qc = new QueryClient()
      const renderReprice = () => {
        uiMock.cursor = 0
        uiMock.buttons = []
        uiMock.inputs = []
        uiMock.forms = []
        return renderToStaticMarkup(
          <QueryClientProvider client={qc}>
            <RepriceDialog open onOpenChange={() => {}} />
          </QueryClientProvider>
        )
      }
      renderReprice()
      const sinceInput = uiMock.inputs.find((i) => i.id === 'reprice-since')
      const untilInput = uiMock.inputs.find((i) => i.id === 'reprice-until')
      sinceInput?.onChange?.({ target: { value: '2026-12-10T10:00' } } as never)
      untilInput?.onChange?.({ target: { value: '2026-12-01T10:00' } } as never)
      renderReprice()
      uiMock.forms[0]?.onSubmit?.({ preventDefault: () => {} } as never)
      const errHtml = renderReprice()
      expect(errHtml).toContain('role="alert"')
      expect(errHtml).toContain('aria-invalid="true"')
      expect(errHtml).toContain('aria-describedby="reprice-form-error"')
      expect(errHtml).toContain('起始时间必须早于结束时间')

      uiMock.values = []
      uiMock.cursor = 0
      const diffBtnHtml = renderToStaticMarkup(
        <DiffMark
          entry={
            {
              id: 'gpt-5',
              platform: 'openai',
              source: 'builtin',
              diff: true,
              builtin: { input: 1, output: 2, cache_read: 0.1 },
              models_dev: { input: 1.5, output: 3, cache_read: 0.2 },
              mode_sources: {},
            } as never
          }
        />
      )
      expect(diffBtnHtml).toContain('overflow-visible')
      expect(diffBtnHtml).toContain('pointer-coarse:after:min-h-11')
      expect(diffBtnHtml).toContain('aria-expanded="false"')
      expect(diffBtnHtml).toContain('内置')
      expect(diffBtnHtml).toContain('models.dev')
    } finally {
      uiMock.enabled = false
      uiMock.values = []
    }
  })

  it('shows unified price labels, OAuth multiplier badge, and single unpriced badge', () => {
    const geminiHtml = renderToStaticMarkup(
      <ModelRow
        model={{
          id: 'gemini-4-carbon',
          display_name: 'Gemini 4 Carbon',
          capabilities: {
            context_window: 1_000_000,
            supported_efforts: ['low', 'medium', 'high'],
          },
        }}
        live
        pol={{ defaults: {} }}
        pricing={{
          id: 'gemini-4-carbon',
          source: 'builtin',
          oauth_multiplier: 3,
          effective: {
            input: 2,
            output: 12,
            cache_read: 0.2,
            cache_5m: 0,
            cache_1h: 0,
          },
        }}
        open={false}
        platform='google'
        onToggleOpen={() => {}}
        onToggleEnabled={() => {}}
        onModel={() => {}}
        onParam={() => {}}
        onPass1m={() => {}}
      />
    )
    expect(geminiHtml).toContain('输入')
    expect(geminiHtml).toContain('输出')
    expect(geminiHtml).toContain('缓存读')
    expect(geminiHtml).toContain('订阅账号 ×3')
    expect(geminiHtml).toContain('内置')

    const openaiHtml = renderToStaticMarkup(
      <ModelRow
        model={{
          id: 'gpt-5.4',
          display_name: 'GPT-5.4',
          catalog: {
            context_window: 272_000,
            default_reasoning_level: 'medium',
            service_tiers: [{ id: 'priority', name: 'fast' }],
          },
        }}
        live
        mappings={['my-alias']}
        pol={{ defaults: {} }}
        pricing={null}
        open={false}
        platform='openai'
        onToggleOpen={() => {}}
        onToggleEnabled={() => {}}
        onModel={() => {}}
        onParam={() => {}}
        onPass1m={() => {}}
      />
    )
    expect(openaiHtml).not.toContain('输出上限')
    expect(openaiHtml).not.toContain('不适用')
    expect(openaiHtml).toContain('缺省 effort')
    expect(openaiHtml).toContain('my-alias')

    const unpricedSummaryHtml = renderToStaticMarkup(
      <PriceSummary price={null} source={null} />
    )
    expect(unpricedSummaryHtml.match(/未定价/g)?.length).toBe(1)

    const apiPriceHtml = renderToStaticMarkup(
      <PriceSummary
        price={{
          input: 1,
          output: 2,
          cache_read: 0.1,
          cache_5m: 0,
          cache_1h: 0,
        }}
        source='models.dev'
        oauthMultiplier={3}
        apiDirect
      />
    )
    expect(apiPriceHtml).not.toContain('订阅账号')
    expect(apiPriceHtml).not.toContain('倍率 ×3')

    const apiTabHtml = renderToStaticMarkup(
      <ApiChannelsTab
        items={[
          {
            id: 'ep-ds',
            name: 'DeepSeek 中转',
            protocol: 'openai',
            prefix: 'ds',
            disabled: false,
            available: true,
            models: [
              {
                name: 'deepseek-chat',
                alias: 'ds-chat',
                pricing: null,
              },
            ],
          },
        ]}
        isLoading={false}
        error={null}
        onRetry={() => {}}
        qtext=''
        onQtextChange={() => {}}
        onlyLive={false}
        onOnlyLiveChange={() => {}}
      />
    )
    expect(apiTabHtml).toContain('ds/ds-chat')
    expect(apiTabHtml).toContain('复制 ds/ds-chat')
    expect(apiTabHtml).toContain('复制 ds-chat')
    expect(apiTabHtml).toContain('上游 deepseek-chat')
    expect(apiTabHtml).not.toContain('不适用')
    expect(apiTabHtml).not.toContain('上下文')
    expect(apiTabHtml).not.toContain('输出上限')
    expect(apiTabHtml).not.toContain('缺省 effort')
    expect(apiTabHtml).not.toContain('能力')
  })
})
