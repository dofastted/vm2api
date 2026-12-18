import { Children, isValidElement, type ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { readFileSync } from 'node:fs'
import { renderToReadableStream, renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import {
  DEFAULT_PERSONA_TEMPLATES,
  setPresetFlag,
  setTemplateBlock,
} from '@/lib/persona-template'
import { setSession } from '@/lib/session'
import { TooltipProvider } from '@/components/ui/tooltip'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { routingQueryOptions } from '@/features/settings/queries'
import {
  ANTHROPIC_BRAND_MAX_LABEL_LENGTH,
  ANTHROPIC_BRAND_MAX_PATTERN_LENGTH,
  ANTHROPIC_BRAND_MAX_REPLACEMENT_LENGTH,
  ANTHROPIC_BRAND_MAX_RULES,
  DEFAULT_ANTHROPIC_BRAND_CONFIG,
  anthropicBrandCatalogFromRouting,
  anthropicBrandConfigFromRouting,
  anthropicBrandConfigProblem,
  type AnthropicBrandCatalog,
  type AnthropicBrandPreviewResponse,
  type AnthropicBrandSanitizerConfig,
} from './anthropic-brand'
import {
  AnthropicBrandCatalogSection,
  AnthropicBrandConfigControls,
  AnthropicBrandPreviewDrawer,
  AnthropicBrandPreviewResultView,
  AnthropicBrandSanitizerPanel,
} from './anthropic-brand-panel'
import { buildStableRuleKeys } from './compat-patch'
import { CragGeminiPanel } from './craggemini-panel'
import { SystemPromptPage } from './index'
import {
  handleSlidingTabKeyDown,
  nextTabIndexForKey,
  splitLongPreviewBlock,
} from './prompt-presentation'
import { SystemPromptWorkspace } from './prompt-workspace'
import {
  personaPreviewVarsQueryOptions,
  previewAnthropicBrandSanitizer,
} from './queries'
import {
  buildAnthropicRawJsonPayload,
  canShowRawJson,
  resolveRawJsonOpen,
} from './raw-json'
import { RawJsonDisclosure } from './raw-json-panel'
import { ConfirmRuleDeleteButton } from './rule-helpers'
import { SlidingTabs } from './sliding-tabs'
import { SystemPreview } from './system-preview'

async function renderStream(node: ReactNode): Promise<string> {
  const stream = await renderToReadableStream(node)
  await stream.allReady
  return await new Response(stream).text()
}

vi.mock('@tanstack/react-router', () => ({
  Link: ({
    to,
    children,
    className,
  }: {
    to: string
    children: React.ReactNode
    className?: string
  }) => (
    <a data-router-to={to} className={className}>
      {children}
    </a>
  ),
}))

function createSeededClient() {
  const qc = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  qc.setQueryData(dashboardQueryOptions().queryKey, {
    vms: [{ id: 'vm-1', timezone: 'UTC' }],
  })
  qc.setQueryData(personaPreviewVarsQueryOptions('UTC').queryKey, {
    vars: {
      cli_version: '2.1.303',
      harness_303: 'OFFICIAL_HARNESS_CONTENT',
      guidance_303: 'OFFICIAL_GUIDANCE_CONTENT',
      env_303: '# Environment\n - Platform: linux',
      env_official: '# Environment\n - Platform: linux',
      env_instructions_303: 'LONG_ENV_INSTRUCTIONS',
      env_timezone: ' - Timezone: UTC',
      env_locale: ' - Language: en-US',
    },
  })
  qc.setQueryData(routingQueryOptions().queryKey, {
    compatibility: {
      persona_preset: 'official',
      craggemini_persona_preset: 'official_full',
    },
  })
  return qc
}

describe('SystemPromptPage brand labels', () => {
  it('renders only Anthropic and Google brand tabs with zero CRAG/Antigravity/cli-node copy', () => {
    const qc = createSeededClient()
    const html = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <SystemPromptPage />
      </QueryClientProvider>
    )
    expect(html).toContain('aria-label="服务商"')
    expect(html).toContain('>Anthropic<')
    expect(html).toContain('>Google<')
    expect(html).toContain(
      'data-testid="google-system-placement-system_prompt_append"'
    )
    expect(html).toContain('data-testid="google-system-placement-contents"')
    expect(html).not.toMatch(/crag|antigravity|cli-node|cli-hop|\bagy\b/i)
  })

  it('presents Google system placement (contents) and strict_pure override cleanly in Google preview', () => {
    const contentsHtml = renderToStaticMarkup(
      <CragGeminiPanel
        compat={{
          craggemini_persona_preset: 'official_full',
          craggemini_system_prompt: 'Operator global rule.',
          craggemini_inbound_system_mode: 'default',
          craggemini_system_placement: 'contents',
        }}
        onChange={() => {}}
      />
    )
    expect(contentsHtml).toContain(
      'data-testid="google-contents-placement-callout"'
    )
    expect(contentsHtml).toContain('&lt;system_prompt&gt;')
    expect(contentsHtml).toContain('系统提示词区 · 追加')
    expect(contentsHtml).toContain('首条用户消息前部 · 已清洗')
    expect(contentsHtml).not.toMatch(
      /crag|antigravity|cli-node|cli-hop|\bagy\b/i
    )

    const strictHtml = renderToStaticMarkup(
      <CragGeminiPanel
        compat={{
          craggemini_persona_preset: 'official_full',
          craggemini_inbound_system_mode: 'strict_pure',
          craggemini_system_placement: 'contents',
        }}
        onChange={() => {}}
      />
    )
    expect(strictHtml).toContain(
      'data-testid="google-placement-overridden-notice"'
    )
    expect(strictHtml).toContain('已被严格纯净覆盖')
    expect(strictHtml).not.toContain(
      'data-testid="google-contents-placement-callout"'
    )
    expect(strictHtml).not.toContain('&lt;system_prompt&gt;\n‹调用方')
    expect(strictHtml).not.toMatch(/crag|antigravity|cli-node|cli-hop|\bagy\b/i)
  })

  it('renders the hide-system-prompt & billing-deduction switch in SystemPromptWorkspace with inverted semantics', () => {
    const qc = createSeededClient()
    const offHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <SystemPromptWorkspace
          compat={{ persona_preset: 'official' }}
          server={{ persona_preset: 'official' }}
          onChange={() => {}}
          onProblemsChange={() => {}}
        />
      </QueryClientProvider>
    )
    expect(offHtml).toContain('打开隐藏system提示词回传,同时扣除计费')
    expect(offHtml).toContain(
      '关闭无动作；开启后隐藏回包中的系统提示词（替换为 0 注入样板），同时在对外 usage 与计费统计中扣除系统注入 token。'
    )
    expect(offHtml).toMatch(
      /<button(?=[^>]*aria-label="打开隐藏system提示词回传,同时扣除计费")(?=[^>]*aria-checked="false")/
    )
    expect(offHtml).not.toContain('对外完整透传 usage')
    expect(offHtml).not.toContain('不扣除系统注入')

    const onHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <SystemPromptWorkspace
          compat={{
            persona_preset: 'official',
            usage_passthrough_presets: { official: true },
          }}
          server={{ persona_preset: 'official' }}
          onChange={() => {}}
          onProblemsChange={() => {}}
        />
      </QueryClientProvider>
    )
    expect(onHtml).toMatch(
      /<button(?=[^>]*aria-label="打开隐藏system提示词回传,同时扣除计费")(?=[^>]*aria-checked="true")/
    )
  })
})

describe('SlidingTabs WAI-ARIA roving tabIndex & keyboard navigation', () => {
  it('assigns tabIndex=0 only to the selected tab and -1 to inactive tabs across variants', () => {
    for (const variant of ['segmented', 'cards'] as const) {
      const html = renderToStaticMarkup(
        <SlidingTabs
          variant={variant}
          ariaLabel='测试切换'
          items={[
            { value: 'a', label: 'Alpha', description: 'First' },
            { value: 'b', label: 'Beta', description: 'Second' },
            { value: 'c', label: 'Gamma', description: 'Third' },
          ]}
          value='b'
          onChange={() => {}}
        />
      )
      expect(html).toMatch(
        /<button(?=[^>]*role="tab")(?=[^>]*aria-selected="false")(?=[^>]*tabindex="-1")[^>]*>[\s\S]*?Alpha/
      )
      expect(html).toMatch(
        /<button(?=[^>]*role="tab")(?=[^>]*aria-selected="true")(?=[^>]*tabindex="0")[^>]*>[\s\S]*?Beta/
      )
      expect(html).toMatch(
        /<button(?=[^>]*role="tab")(?=[^>]*aria-selected="false")(?=[^>]*tabindex="-1")[^>]*>[\s\S]*?Gamma/
      )
    }
  })

  it('computes cyclic Arrow, Home, and End indices accurately', () => {
    expect(nextTabIndexForKey('ArrowRight', 0, 4)).toBe(1)
    expect(nextTabIndexForKey('ArrowRight', 3, 4)).toBe(0)
    expect(nextTabIndexForKey('ArrowDown', 1, 4)).toBe(2)
    expect(nextTabIndexForKey('ArrowLeft', 0, 4)).toBe(3)
    expect(nextTabIndexForKey('ArrowUp', 2, 4)).toBe(1)
    expect(nextTabIndexForKey('Home', 3, 4)).toBe(0)
    expect(nextTabIndexForKey('End', 0, 4)).toBe(3)
    expect(nextTabIndexForKey('Enter', 1, 4)).toBeNull()
    expect(nextTabIndexForKey('ArrowRight', 0, 0)).toBeNull()
  })

  it('prevents default, calls onChange, and moves focus for tablist keyboard navigation', () => {
    const items = [
      { value: 'official' as const },
      { value: 'official_full' as const },
      { value: 'zero' as const },
      { value: 'custom' as const },
    ]
    const cases: [string, number, (typeof items)[number]['value']][] = [
      ['ArrowRight', 3, 'official'],
      ['ArrowDown', 0, 'official_full'],
      ['ArrowLeft', 0, 'custom'],
      ['ArrowUp', 2, 'official_full'],
      ['Home', 3, 'official'],
      ['End', 0, 'custom'],
    ]
    for (const [key, index, expected] of cases) {
      const preventDefault = vi.fn()
      const onChange = vi.fn()
      const focusItem = vi.fn()
      expect(
        handleSlidingTabKeyDown(
          { key, preventDefault },
          index,
          items,
          onChange,
          focusItem
        )
      ).toBe(true)
      expect(preventDefault).toHaveBeenCalledTimes(1)
      expect(onChange).toHaveBeenCalledWith(expected)
      expect(focusItem).toHaveBeenCalledWith(expected)
    }

    const preventDefault = vi.fn()
    const onChange = vi.fn()
    const focusItem = vi.fn()
    expect(
      handleSlidingTabKeyDown(
        { key: 'Enter', preventDefault },
        1,
        items,
        onChange,
        focusItem
      )
    ).toBe(false)
    expect(preventDefault).not.toHaveBeenCalled()
    expect(onChange).not.toHaveBeenCalled()
    expect(focusItem).not.toHaveBeenCalled()
  })
})

describe('RawJsonDisclosure lazy opt-in & 0注入 guard', () => {
  it('does not compute or mount raw JSON by default in non-zero modes', () => {
    const buildPayload = vi.fn(() => ({ hello: 'world' }))
    const html = renderToStaticMarkup(
      <RawJsonDisclosure mode='official_full' buildPayload={buildPayload} />
    )
    expect(html).toContain('加载 JSON 原始内容')
    expect(html).not.toContain('data-testid="raw-json-panel"')
    expect(buildPayload).not.toHaveBeenCalled()
  })

  it('lazily computes and displays formatted raw JSON only when opened', () => {
    const buildPayload = vi.fn(() => ({
      provider: 'anthropic',
      mode: 'official',
    }))
    const html = renderToStaticMarkup(
      <RawJsonDisclosure
        mode='official'
        buildPayload={buildPayload}
        controlledOpen
      />
    )
    expect(buildPayload).toHaveBeenCalledTimes(1)
    expect(html).toContain('隐藏 JSON 原始内容')
    expect(html).toContain('data-testid="raw-json-panel"')
    expect(html).toContain('&quot;provider&quot;: &quot;anthropic&quot;')
  })

  it('resets open state across non-zero mode round-trips and renders nothing in zero (0注入) mode', () => {
    expect(canShowRawJson('zero')).toBe(false)
    expect(canShowRawJson('official')).toBe(true)
    expect(canShowRawJson('official_full')).toBe(true)
    expect(canShowRawJson('custom')).toBe(true)

    // official (opened) -> official_full (sync collapsed + effect resets openForMode=null) -> official (stays closed)
    expect(resolveRawJsonOpen('official', 'official')).toBe(true)
    expect(resolveRawJsonOpen('official', 'official_full')).toBe(false)
    expect(resolveRawJsonOpen(null, 'official')).toBe(false)

    // official_full (opened) -> zero (sync collapsed + effect resets openForMode=null) -> official_full (stays closed)
    expect(resolveRawJsonOpen('official_full', 'official_full')).toBe(true)
    expect(resolveRawJsonOpen('official_full', 'zero')).toBe(false)
    expect(resolveRawJsonOpen('zero', 'zero')).toBe(false)
    expect(resolveRawJsonOpen(null, 'official_full')).toBe(false)

    // Verify RawJsonDisclosure resets openForMode and copied unconditionally on any [mode] change
    // so official (open) -> official_full -> official or official_full (open) -> zero -> official_full never leaks open state.
    const panelSrc = readFileSync(
      new URL('./raw-json-panel.tsx', import.meta.url),
      'utf8'
    )
    expect(panelSrc).toMatch(
      /useEffect\(\(\)\s*=>\s*\{\s*setOpenForMode\(null\)\s*setCopied\(false\)\s*\},\s*\[mode\]\)/
    )

    const buildPayload = vi.fn(() => ({ should_never_run: true }))
    const html = renderToStaticMarkup(
      <RawJsonDisclosure
        mode='zero'
        buildPayload={buildPayload}
        controlledOpen
      />
    )
    expect(html).toBe('')
    expect(buildPayload).not.toHaveBeenCalled()
  })
})

describe('splitLongPreviewBlock formatting', () => {
  it('keeps short blocks intact without expand control', () => {
    expect(splitLongPreviewBlock('line 1\nline 2')).toEqual({
      kind: 'short',
      head: 'line 1\nline 2',
    })
    expect(splitLongPreviewBlock('L1\nL2\nL3\nL4\n')).toEqual({
      kind: 'short',
      head: 'L1\nL2\nL3\nL4\n',
    })
  })

  it('splits multi-line blocks cleanly without a leading blank line in tail', () => {
    const text = ['L1', 'L2', 'L3', 'L4', 'L5', 'L6'].join('\n')
    expect(splitLongPreviewBlock(text)).toEqual({
      kind: 'lines',
      head: 'L1\nL2\nL3\nL4',
      tail: 'L5\nL6',
    })
  })

  it('breaks long single-line blocks at a word boundary and preserves full text for expansion', () => {
    const longSingleLine = Array.from(
      { length: 45 },
      (_, i) => `word${i}`
    ).join(' ')
    const split = splitLongPreviewBlock(longSingleLine)
    expect(split.kind).toBe('inline')
    if (split.kind === 'inline') {
      expect(split.full).toBe(longSingleLine)
      expect(split.excerpt.endsWith('…')).toBe(true)
      const beforeEllipsis = split.excerpt.slice(0, -1)
      expect(longSingleLine.startsWith(beforeEllipsis)).toBe(true)
      expect(longSingleLine[beforeEllipsis.length]).toBe(' ')
    }
  })
})

describe('SystemPreview showcase & Mode 1 live preview updates', () => {
  it('hides raw JSON by default in non-zero modes while exposing the opt-in loader button', () => {
    const qc = createSeededClient()
    for (const preset of ['official', 'official_full', 'custom'] as const) {
      const blocks =
        preset === 'custom'
          ? DEFAULT_PERSONA_TEMPLATES.official
          : DEFAULT_PERSONA_TEMPLATES[preset]
      const html = renderToStaticMarkup(
        <QueryClientProvider client={qc}>
          <SystemPreview preset={preset} blocks={blocks} compat={{}} />
        </QueryClientProvider>
      )
      expect(html).toContain('加载 JSON 原始内容')
      expect(html).not.toContain('data-testid="raw-json-panel"')
      expect(html).not.toMatch(/crag|antigravity|cli-node|\bagy\b/i)
    }
  })

  it('renders 0注入 callout with risk notice, hides prompt=<...> in billing preview, and omits raw JSON controls completely', () => {
    const qc = createSeededClient()
    const html = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <SystemPreview
          preset='zero'
          blocks={DEFAULT_PERSONA_TEMPLATES.zero}
          compat={{}}
        />
      </QueryClientProvider>
    )
    expect(html).toContain('data-testid="zero-inject-callout"')
    expect(html).toContain('0注入直通模式（高封号风险）')
    expect(html).toContain('Setup Token / Cookie 换票')
    expect(html).toContain('0 块')
    expect(html).toContain('调用方原样直通')
    expect(html).toContain('x-anthropic-billing-header:')
    expect(html).not.toContain('prompt_version')
    expect(html).not.toContain('prompt=&lt;')
    expect(html).not.toContain('prompt=<')
    expect(html).not.toContain(
      'You are Claude Code, Anthropic&#x27;s official CLI for Claude.'
    )
    expect(html).not.toContain('加载 JSON 原始内容')
    expect(html).not.toContain('隐藏 JSON 原始内容')
    expect(html).not.toContain('data-testid="raw-json-toggle"')
    expect(html).not.toContain('data-testid="raw-json-panel"')
  })

  it('updates live layer preview accurately when Mode 1 toggles harness, guidance, and env sub-switches', () => {
    const qc = createSeededClient()
    const defaultHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <SystemPreview
          preset='official'
          blocks={DEFAULT_PERSONA_TEMPLATES.official}
          compat={{}}
        />
      </QueryClientProvider>
    )
    expect(defaultHtml).toContain('计费归因')
    expect(defaultHtml).toContain('身份')
    expect(defaultHtml).not.toContain('OFFICIAL_HARNESS_CONTENT')
    expect(defaultHtml).toContain('OFFICIAL_GUIDANCE_CONTENT')
    expect(defaultHtml).not.toContain('# Environment')

    const guidanceOffHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <SystemPreview
          preset='official'
          blocks={DEFAULT_PERSONA_TEMPLATES.official}
          compat={{ persona_guidance_presets: { official: false } }}
        />
      </QueryClientProvider>
    )
    expect(guidanceOffHtml).not.toContain('OFFICIAL_GUIDANCE_CONTENT')

    let compat: Record<string, unknown> = {}
    compat = setTemplateBlock(compat, 'official', 'harness', true, {})
    compat = setTemplateBlock(compat, 'official', 'guidance', true, {})
    compat = setPresetFlag(
      compat,
      'persona_guidance_presets',
      'official',
      true,
      {}
    )
    compat = setPresetFlag(compat, 'persona_env_presets', 'official', true, {})
    compat = setPresetFlag(
      compat,
      'persona_timezone_presets',
      'official',
      true,
      {}
    )
    compat = setPresetFlag(
      compat,
      'persona_env_instructions_presets',
      'official',
      true,
      {}
    )

    const toggledHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <SystemPreview
          preset='official'
          blocks={DEFAULT_PERSONA_TEMPLATES.official}
          compat={compat}
        />
      </QueryClientProvider>
    )
    expect(toggledHtml).toContain('OFFICIAL_HARNESS_CONTENT')
    expect(toggledHtml).toContain('OFFICIAL_GUIDANCE_CONTENT')
    expect(toggledHtml).toContain('# Environment')
    expect(toggledHtml).toContain('LONG_ENV_INSTRUCTIONS')
    expect(toggledHtml).toContain('Timezone: UTC')
  })

  it('builds structured Anthropic raw JSON payload cleanly when requested', () => {
    const payload = buildAnthropicRawJsonPayload('official_full', [
      {
        id: 'identity',
        text: 'You are Claude Code.',
        hide: false,
        ttl: '',
        scope: '',
        placeholder: false,
        region: 'system',
      },
      {
        id: 'harness',
        text: 'Core rules',
        hide: false,
        ttl: '',
        scope: 'global',
        placeholder: false,
        region: 'system',
      },
      {
        id: 'env',
        text: '# Environment',
        hide: false,
        ttl: '',
        scope: '',
        role: 'system',
        placeholder: false,
        region: 'messages · role=system',
      },
    ])
    expect(payload).toEqual({
      provider: 'anthropic',
      mode: 'official_full',
      system: [
        { id: 'identity', type: 'text', text: 'You are Claude Code.' },
        {
          id: 'harness',
          type: 'text',
          text: 'Core rules',
          cache_control: { type: 'ephemeral', scope: 'global' },
        },
      ],
      environment_messages: [
        { id: 'env', role: 'system', type: 'text', text: '# Environment' },
      ],
    })
  })

  it('shows mask badges on injected blocks only when usage_passthrough_presets is ON (false=no-op, true=mask+deduct)', () => {
    const qc = createSeededClient()
    const offHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <SystemPreview
          preset='official_full'
          blocks={DEFAULT_PERSONA_TEMPLATES.official_full}
          compat={{ agent_standing_presets: { official_full: true } }}
        />
      </QueryClientProvider>
    )
    expect(offHtml).not.toContain('注入块回包遮蔽且不计 usage 与计费')
    expect(offHtml).not.toContain('常驻约束回包遮蔽且不计 usage 与计费')

    const onCompat = setPresetFlag(
      { agent_standing_presets: { official_full: true } },
      'usage_passthrough_presets',
      'official_full',
      true,
      {}
    )
    const onHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <SystemPreview
          preset='official_full'
          blocks={DEFAULT_PERSONA_TEMPLATES.official_full}
          compat={onCompat}
        />
      </QueryClientProvider>
    )
    expect(onHtml).toContain('注入块回包遮蔽且不计 usage 与计费')
    const callerIdx = onHtml.indexOf('>调用方提示词<')
    expect(callerIdx).toBeGreaterThan(-1)
    const callerHeader = onHtml.slice(callerIdx, callerIdx + 600)
    expect(callerHeader).not.toContain('注入块回包遮蔽且不计 usage 与计费')

    const zeroOnHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <SystemPreview
          preset='zero'
          blocks={DEFAULT_PERSONA_TEMPLATES.zero}
          compat={setPresetFlag(
            {},
            'usage_passthrough_presets',
            'zero',
            true,
            {}
          )}
        />
      </QueryClientProvider>
    )
    expect(zeroOnHtml).toContain('注入块回包遮蔽且不计 usage 与计费')
  })

  it('always exposes the 2.1.321 model selector in non-zero modes, renders Full 4.x without a placeholder guidance block, and falls back to official model_sentence when model_env_extra switch is enabled', () => {
    const qc = createSeededClient()
    qc.setQueryData(
      personaPreviewVarsQueryOptions('UTC', 'claude-sonnet-5-5').queryKey,
      {
        vars: {
          cli_version: '2.1.321',
          prompt_shape: 'lean',
          harness_303: 'LEAN_HARNESS_55',
          guidance_303: 'LEAN_GUIDANCE_SONNET55',
          env_303: '# Environment\n - Platform: linux',
          env_official: '# Environment\n - Platform: linux',
          env_instructions_303: '',
          env_timezone: ' - Timezone: UTC',
          env_locale: ' - Language: en-US',
          model_sentence:
            'You are powered by the model named Sonnet 5.5. The exact model ID is claude-sonnet-5-5.',
        },
      }
    )
    qc.setQueryData(
      personaPreviewVarsQueryOptions('UTC', 'claude-opus-4-6').queryKey,
      {
        vars: {
          cli_version: '2.1.321',
          prompt_shape: 'full',
          harness_303: 'FULL_4X_OFFICIAL_PROMPT_BODY',
          guidance_303: '',
          env_303: '# Environment\n - Platform: linux',
          env_official: '# Environment\n - Platform: linux',
          env_instructions_303: '',
          env_timezone: ' - Timezone: UTC',
          env_locale: ' - Language: en-US',
          model_sentence:
            'You are powered by the model named Opus 4.6. The exact model ID is claude-opus-4-6.',
        },
      }
    )

    // Model selector visible even when env & model_env_extra_presets are OFF
    const leanDefaultHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <SystemPreview
          preset='official'
          blocks={DEFAULT_PERSONA_TEMPLATES.official}
          compat={{}}
        />
      </QueryClientProvider>
    )
    expect(leanDefaultHtml).toContain('aria-label="预览用模型"')
    expect(leanDefaultHtml).toContain('2.1.321 · Lean')
    expect(leanDefaultHtml).not.toContain('You are powered by the model named')

    // Turning ON model_env_extra_presets displays the official model_sentence fallback immediately
    const withModelSentenceHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <SystemPreview
          preset='official_full'
          blocks={DEFAULT_PERSONA_TEMPLATES.official_full}
          compat={{ model_env_extra_presets: { official_full: true } }}
        />
      </QueryClientProvider>
    )
    expect(withModelSentenceHtml).toContain(
      'You are powered by the model named Sonnet 5.5.'
    )

    // Previewing a 4.x Full model renders 完整官方提示词 (4.x) and drops empty guidance without 零宽占位
    const full4xHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <SystemPreview
          preset='official_full'
          blocks={DEFAULT_PERSONA_TEMPLATES.official_full}
          compat={{}}
          previewModel='claude-opus-4-6'
        />
      </QueryClientProvider>
    )
    expect(full4xHtml).toContain('2.1.321 · Full 4.x')
    expect(full4xHtml).toContain('完整官方提示词 (4.x)')
    expect(full4xHtml).toContain('FULL_4X_OFFICIAL_PROMPT_BODY')
    expect(full4xHtml).not.toContain('零宽占位')
  })
})

function collectElements(
  node: ReactNode
): React.ReactElement<Record<string, unknown>>[] {
  return Children.toArray(node).flatMap((child) =>
    isValidElement<{ children?: ReactNode }>(child)
      ? [child, ...collectElements(child.props.children)]
      : []
  )
}

const SAMPLE_ANTHROPIC_BRAND_CATALOG: AnthropicBrandCatalog = {
  version: '1',
  replacement_modes: [
    {
      id: 'claude',
      label: '替换为 Claude',
      description: '将身份或归属声明中的竞品厂牌与开源模型名替换为 Claude。',
    },
    {
      id: 'blank',
      label: '替换为空白',
      description: '直接删除命中的竞品厂牌与开源模型名并折叠多余空格。',
    },
  ],
  tracks: [
    {
      id: 'system',
      name: 'System 轨',
      scope: 'system（文本块，保留 cache_control）',
      code_protection: 'fenced_and_inline',
      description: '仅在身份与归属声明句内清洗竞品厂牌和开源模型名。',
    },
    {
      id: 'leading_messages',
      name: '首轮前导消息轨',
      scope:
        '首个 assistant 轮次前的 <system*> / <identity*> / <system-reminder>',
      code_protection: 'fenced_and_inline',
      description: '严格冻结首轮边界保证 KV 缓存稳定，标签外正文原样保留。',
    },
    {
      id: 'tools_description',
      name: '工具描述轨',
      scope: 'tools[].description',
      code_protection: 'fenced_and_inline',
      description: '仅清洗工具描述文本，绝不触碰 name 或 input_schema。',
    },
  ],
  rule_groups: [
    {
      id: 'competitor_vendor_brands',
      track: 'system',
      title: '竞品厂商厂牌清洗',
      summary: '在身份声明句中清洗 OpenAI、Google、字节、腾讯等第三方厂牌。',
      rule_ids: ['brand_competitor_vendor'],
      config_key: 'clean_competitor_brands',
      channels: ['managed_third_party'],
      examples: ['developed by OpenAI -> developed by Claude'],
    },
    {
      id: 'open_source_models',
      track: 'system',
      title: '开源与第三方模型名清洗',
      summary: '在模型声明句中清洗 DeepSeek、Qwen、GLM、Kimi、Llama 等模型名。',
      rule_ids: ['brand_open_source_model'],
      config_key: 'clean_open_source_models',
      channels: ['managed_third_party'],
      examples: ['powered by DeepSeek -> powered by Claude'],
    },
    {
      id: 'tools_description_hygiene',
      track: 'tools_description',
      title: '工具声明描述清洗',
      summary: '仅清洗 tools[].description，绝不修改工具名和 input_schema。',
      rule_ids: ['brand_tools_description'],
      config_key: 'sanitize_tools_description',
      channels: ['managed_third_party'],
    },
    {
      id: 'official_cc_exempt',
      track: 'invariant',
      title: '官方 Claude Code 透传豁免',
      summary: '已校验的官方 Claude Code 请求字节原样透传，保留 1h 缓存前缀。',
      rule_ids: [],
      config_key: null,
      channels: ['official_cc_passthrough'],
    },
    {
      id: 'anthropic_direct_exempt',
      track: 'invariant',
      title: 'Anthropic 直连 API Key 豁免',
      summary: '直连 API Key 通道字节原样透传，绝不执行前置清洗。',
      rule_ids: [],
      config_key: null,
      channels: ['anthropic_direct'],
    },
    {
      id: 'kv_cache_and_block_immutability',
      track: 'invariant',
      title: 'KV 缓存前缀与非文本块不可变',
      summary:
        'thinking、tool_use、tool_result、image/document 与代码块完全豁免。',
      rule_ids: [],
      config_key: null,
      channels: ['managed_third_party'],
    },
  ],
  invariants: {
    official_cc_passthrough_exempt: true,
    anthropic_direct_exempt: true,
    anthropic_claude_and_billing_untouched: true,
    kv_cache_prefix_stable: true,
    fenced_and_inline_code_protected: true,
    thinking_and_media_blocks_immutable: true,
    tool_name_and_schema_immutable: true,
  },
  custom_rule_limits: {
    max_rules: 64,
    max_id_length: 64,
    max_label_length: 128,
    max_pattern_length: 8192,
    max_replacement_length: 16384,
    scopes: ['all', 'prompt', 'tools'],
    matching_semantics:
      '线性时间无 ReDoS 行内 * 通配匹配（不跨行），大小写不敏感；支持 \\n \\r \\t \\\\ \\* 转义。',
  },
  relationship_note:
    '前置厂牌与开源模型清洗仅作用于非官方第三方请求，与上方 Anthropic 提示词模板正交，绝不改写 Anthropic / Claude 文案。',
}

describe('Anthropic brand & open-source model sanitizer UI', () => {
  it('mounts inside SystemPromptPage Claude tab with read-only exemption badges, SSOT catalog, and zero forbidden jargon', async () => {
    const qc = createSeededClient()
    qc.setQueryData(routingQueryOptions().queryKey, {
      compatibility: {
        persona_preset: 'official',
        craggemini_persona_preset: 'official_full',
      },
      anthropic: {
        brand_sanitizer: {
          enabled: true,
          replacement_mode: 'claude',
        },
      },
      anthropic_brand_catalog: SAMPLE_ANTHROPIC_BRAND_CATALOG,
    })

    const routingData = qc.getQueryData(
      routingQueryOptions().queryKey
    ) as Record<string, unknown>
    const config = anthropicBrandConfigFromRouting(routingData)
    const catalog = anthropicBrandCatalogFromRouting(routingData)
    expect(config).toEqual(DEFAULT_ANTHROPIC_BRAND_CONFIG)
    expect(catalog).toEqual(SAMPLE_ANTHROPIC_BRAND_CATALOG)

    const pageHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <SystemPromptPage />
      </QueryClientProvider>
    )
    expect(pageHtml).toContain(
      'data-testid="anthropic-brand-sanitizer-section"'
    )
    expect(pageHtml).toContain('data-testid="anthropic-brand-exempt-badges"')
    expect(pageHtml).toContain('data-testid="anthropic-brand-exempt-notice"')
    expect(pageHtml).toContain(
      '官方 Claude Code 透传已豁免（原样透传保 1h 缓存）'
    )
    expect(pageHtml).toContain('Anthropic 直连 API Key 已豁免（原样透传）')
    expect(pageHtml).toContain(
      '官方 Claude Code 透传与直连 API Key 已豁免，原样透传保缓存'
    )
    expect(pageHtml).toContain('data-testid="anthropic-brand-mode-claude"')
    expect(pageHtml).toContain('data-testid="anthropic-brand-mode-blank"')
    expect(pageHtml).not.toMatch(/crag|antigravity|cli-node|cli-hop|\bagy\b/i)

    const catalogHtml = await renderStream(
      <AnthropicBrandCatalogSection
        catalog={catalog}
        config={config}
        defaultOpen
      />
    )
    expect(catalogHtml).toContain('role="tablist"')
    expect(catalogHtml).toContain('role="tabpanel"')
    expect(catalogHtml).toContain('id="anthropic-brand-tabpanel-all"')
    expect(catalogHtml).toContain('id="anthropic-brand-tabpanel-system"')
    expect(catalogHtml).toContain('hidden=""')
    expect(catalogHtml).toContain('data-testid="anthropic-brand-catalog-panel"')
    expect(catalogHtml).toContain('data-testid="anthropic-brand-track-system"')
    expect(catalogHtml).toContain(
      'data-testid="anthropic-brand-track-leading_messages"'
    )
    expect(catalogHtml).toContain(
      'data-testid="anthropic-brand-track-tools_description"'
    )
    expect(catalogHtml).toContain(
      'data-testid="anthropic-brand-group-competitor_vendor_brands"'
    )
    expect(catalogHtml).toContain(
      'data-testid="anthropic-brand-group-open_source_models"'
    )
    expect(catalogHtml).toContain(
      'data-testid="anthropic-brand-group-official_cc_exempt"'
    )
    expect(catalogHtml).toContain('已豁免（原样透传）')
    expect(catalogHtml).toContain('Anthropic / Claude 与计费头零改动')
    expect(catalogHtml).not.toMatch(
      /crag|antigravity|cli-node|cli-hop|\bagy\b/i
    )
  })

  it('updates master switch, replacement_mode (claude/blank), and 3 scope toggles via onChange and reflects disabled state', () => {
    const onChange = vi.fn()
    const panelTree = AnthropicBrandSanitizerPanel({
      config: DEFAULT_ANTHROPIC_BRAND_CONFIG,
      catalog: SAMPLE_ANTHROPIC_BRAND_CATALOG,
      onChange,
    })
    const masterSwitch = collectElements(panelTree).find(
      (el) => el.props['data-testid'] === 'anthropic-brand-master-switch'
    )
    expect(masterSwitch).toBeDefined()
    ;(masterSwitch!.props.onCheckedChange as (v: boolean) => void)(false)
    expect(onChange).toHaveBeenLastCalledWith({
      ...DEFAULT_ANTHROPIC_BRAND_CONFIG,
      enabled: false,
    })

    const controlsTree = AnthropicBrandConfigControls({
      config: DEFAULT_ANTHROPIC_BRAND_CONFIG,
      catalog: SAMPLE_ANTHROPIC_BRAND_CATALOG,
      onChange,
    })
    const allControls = collectElements(controlsTree)

    const blankBtn = allControls.find(
      (el) => el.props['data-testid'] === 'anthropic-brand-mode-blank'
    )
    expect(blankBtn).toBeDefined()
    ;(blankBtn!.props.onClick as () => void)()
    expect(onChange).toHaveBeenLastCalledWith({
      ...DEFAULT_ANTHROPIC_BRAND_CONFIG,
      replacement_mode: 'blank',
    })

    const vendorSwitch = allControls.find(
      (el) =>
        el.props['data-testid'] ===
        'anthropic-brand-switch-clean_competitor_brands'
    )
    expect(vendorSwitch).toBeDefined()
    ;(vendorSwitch!.props.onCheckedChange as (v: boolean) => void)(false)
    expect(onChange).toHaveBeenLastCalledWith({
      ...DEFAULT_ANTHROPIC_BRAND_CONFIG,
      clean_competitor_brands: false,
    })

    const ossSwitch = allControls.find(
      (el) =>
        el.props['data-testid'] ===
        'anthropic-brand-switch-clean_open_source_models'
    )
    expect(ossSwitch).toBeDefined()
    ;(ossSwitch!.props.onCheckedChange as (v: boolean) => void)(false)
    expect(onChange).toHaveBeenLastCalledWith({
      ...DEFAULT_ANTHROPIC_BRAND_CONFIG,
      clean_open_source_models: false,
    })

    const toolsSwitch = allControls.find(
      (el) =>
        el.props['data-testid'] ===
        'anthropic-brand-switch-sanitize_tools_description'
    )
    expect(toolsSwitch).toBeDefined()
    ;(toolsSwitch!.props.onCheckedChange as (v: boolean) => void)(false)
    expect(onChange).toHaveBeenLastCalledWith({
      ...DEFAULT_ANTHROPIC_BRAND_CONFIG,
      sanitize_tools_description: false,
    })

    const disabledHtml = renderToStaticMarkup(
      <AnthropicBrandConfigControls
        config={{ ...DEFAULT_ANTHROPIC_BRAND_CONFIG, enabled: false }}
        catalog={SAMPLE_ANTHROPIC_BRAND_CATALOG}
        onChange={() => {}}
      />
    )
    expect(disabledHtml).toContain(
      'data-testid="anthropic-brand-disabled-banner"'
    )
    expect(disabledHtml).toMatch(
      /<button(?=[^>]*data-testid="anthropic-brand-mode-blank")(?=[^>]*disabled="")/
    )
    expect(disabledHtml).toMatch(
      /<button(?=[^>]*data-testid="anthropic-brand-switch-clean_competitor_brands")(?=[^>]*disabled="")/
    )
  })

  it('adds, applies quick presets, edits, deletes, and validates custom brand replacement rules', () => {
    const onChange = vi.fn()
    const emptyTree = AnthropicBrandConfigControls({
      config: DEFAULT_ANTHROPIC_BRAND_CONFIG,
      catalog: SAMPLE_ANTHROPIC_BRAND_CATALOG,
      onChange,
    })
    const emptyEls = collectElements(emptyTree)

    const addBtn = emptyEls.find(
      (el) => el.props['data-testid'] === 'anthropic-brand-add-rule-btn'
    )
    expect(addBtn).toBeDefined()
    ;(addBtn!.props.onClick as () => void)()
    expect(onChange).toHaveBeenLastCalledWith({
      ...DEFAULT_ANTHROPIC_BRAND_CONFIG,
      custom_rules: [
        {
          id: 'brand-rule-1',
          label: '',
          enabled: true,
          scope: 'all',
          pattern: '',
          replacement: '',
        },
      ],
    })

    const presetVendorBtn = emptyEls.find(
      (el) => el.props['data-testid'] === 'anthropic-brand-preset-vendor'
    )
    expect(presetVendorBtn).toBeDefined()
    ;(presetVendorBtn!.props.onClick as () => void)()
    const afterPreset = onChange.mock
      .lastCall![0] as AnthropicBrandSanitizerConfig
    expect(afterPreset.custom_rules).toEqual([
      {
        id: 'brand-rule-1',
        label: '替换竞品厂牌声明',
        enabled: true,
        scope: 'prompt',
        pattern: 'You are powered by *',
        replacement: 'You are Claude.',
      },
    ])

    const popEls = collectElements(
      AnthropicBrandConfigControls({
        config: afterPreset,
        catalog: SAMPLE_ANTHROPIC_BRAND_CATALOG,
        onChange,
      })
    )
    const scopeToolsBtn = popEls.find(
      (el) => el.props['data-testid'] === 'anthropic-brand-rule-scope-0-tools'
    )
    ;(scopeToolsBtn!.props.onClick as () => void)()
    expect(onChange.mock.lastCall![0].custom_rules[0].scope).toBe('tools')

    const patternInput = popEls.find(
      (el) => el.props['data-testid'] === 'anthropic-brand-rule-pattern-0'
    )
    ;(
      patternInput!.props.onChange as (e: { target: { value: string } }) => void
    )({ target: { value: 'Built by * labs' } })
    expect(onChange.mock.lastCall![0].custom_rules[0].pattern).toBe(
      'Built by * labs'
    )

    const deleteBtn = popEls.find(
      (el) =>
        el.type === ConfirmRuleDeleteButton &&
        el.props.testId === 'anthropic-brand-rule-delete-0'
    )
    expect(deleteBtn).toBeDefined()
    const deleteHtml = renderToStaticMarkup(
      <TooltipProvider>
        <ConfirmRuleDeleteButton
          {...(deleteBtn!.props as Parameters<
            typeof ConfirmRuleDeleteButton
          >[0])}
        />
      </TooltipProvider>
    )
    expect(deleteHtml).toContain('aria-label="删除第 1 条厂牌清洗规则"')
    expect(onChange).toHaveBeenCalledTimes(4)
    ;(deleteBtn!.props.onConfirm as () => void)()
    expect(onChange.mock.lastCall![0].custom_rules).toEqual([])

    // Deleting row 0 preserves existing keys on remaining rows (no index-based remount)
    expect(
      buildStableRuleKeys(
        [
          { id: 'brand-rule-a' },
          { id: 'brand-rule-b' },
          { id: 'brand-rule-c' },
        ],
        'brand-rule'
      )
    ).toEqual(['brand-rule-a', 'brand-rule-b', 'brand-rule-c'])
    expect(
      buildStableRuleKeys(
        [{ id: 'brand-rule-b' }, { id: 'brand-rule-c' }],
        'brand-rule'
      )
    ).toEqual(['brand-rule-b', 'brand-rule-c'])

    // Replacement-only error binds aria-invalid & aria-describedby to replacement input only
    const replErrHtml = renderToStaticMarkup(
      <TooltipProvider>
        <AnthropicBrandConfigControls
          config={{
            ...DEFAULT_ANTHROPIC_BRAND_CONFIG,
            custom_rules: [
              {
                id: 'brand-repl-err',
                label: '',
                enabled: true,
                scope: 'all',
                pattern: 'foo*',
                replacement: 'x'.repeat(
                  ANTHROPIC_BRAND_MAX_REPLACEMENT_LENGTH + 1
                ),
              },
            ],
          }}
          catalog={SAMPLE_ANTHROPIC_BRAND_CATALOG}
          onChange={() => {}}
        />
      </TooltipProvider>
    )
    expect(replErrHtml).toMatch(
      /data-testid="anthropic-brand-rule-pattern-0"(?![^>]*aria-invalid="true")/
    )
    expect(replErrHtml).toMatch(
      /data-testid="anthropic-brand-rule-replacement-0"[^>]*aria-invalid="true"[^>]*aria-describedby="anthropic-brand-rule-error-0"/
    )

    // Validation parity with backend limits
    expect(
      anthropicBrandConfigProblem({ replacement_mode: 'invalid_mode' })
    ).toContain('替换方式无效')
    expect(
      anthropicBrandConfigProblem({
        custom_rules: [
          {
            id: 'brand-rule-1',
            label: '',
            enabled: true,
            scope: 'all',
            pattern: '   ',
            replacement: '',
          },
        ],
      })
    ).toContain('匹配模式不能为空')
    expect(
      anthropicBrandConfigProblem({
        custom_rules: [
          {
            id: 'brand-rule-1',
            label: '',
            enabled: true,
            scope: 'all',
            pattern: '***',
            replacement: '',
          },
        ],
      })
    ).toContain('纯通配符')
    expect(
      anthropicBrandConfigProblem({
        custom_rules: [
          {
            id: 'brand-rule-1',
            label: '',
            enabled: true,
            scope: 'all',
            pattern: '\\*',
            replacement: '',
          },
        ],
      })
    ).toBeNull()
    expect(
      anthropicBrandConfigProblem({
        custom_rules: [
          {
            id: 'brand-rule-1',
            label: 'x'.repeat(ANTHROPIC_BRAND_MAX_LABEL_LENGTH + 1),
            enabled: true,
            scope: 'all',
            pattern: 'ok',
            replacement: '',
          },
        ],
      })
    ).toContain(`备注超过 ${ANTHROPIC_BRAND_MAX_LABEL_LENGTH}`)
    expect(
      anthropicBrandConfigProblem({
        custom_rules: [
          {
            id: 'brand-rule-1',
            label: '',
            enabled: true,
            scope: 'all',
            pattern: 'x'.repeat(ANTHROPIC_BRAND_MAX_PATTERN_LENGTH + 1),
            replacement: '',
          },
        ],
      })
    ).toContain(`匹配模式超过 ${ANTHROPIC_BRAND_MAX_PATTERN_LENGTH}`)
    expect(
      anthropicBrandConfigProblem({
        custom_rules: [
          {
            id: 'brand-rule-1',
            label: '',
            enabled: true,
            scope: 'all',
            pattern: 'ok',
            replacement: 'r'.repeat(ANTHROPIC_BRAND_MAX_REPLACEMENT_LENGTH + 1),
          },
        ],
      })
    ).toContain(`替换内容超过 ${ANTHROPIC_BRAND_MAX_REPLACEMENT_LENGTH}`)

    const tooMany = Array.from(
      { length: ANTHROPIC_BRAND_MAX_RULES + 1 },
      (_, i) => ({
        id: `brand-rule-${i + 1}`,
        label: '',
        enabled: true,
        scope: 'all' as const,
        pattern: `pat-${i}`,
        replacement: '',
      })
    )
    expect(anthropicBrandConfigProblem({ custom_rules: tooMany })).toContain(
      `最多 ${ANTHROPIC_BRAND_MAX_RULES} 条`
    )
  })

  it('renders Dry-Run preview for managed third-party hits and official CC / direct API Key exemptions, and posts draft config to preview endpoint', async () => {
    const managedResult: AnthropicBrandPreviewResponse = {
      read_only: true,
      channel: 'managed_third_party',
      exempt: false,
      effective_config: DEFAULT_ANTHROPIC_BRAND_CONFIG,
      before: {
        system: 'You are developed by OpenAI and powered by DeepSeek.',
        user_message: '<system-reminder>Built on Qwen.</system-reminder>',
        tool_description: 'Powered by OpenAI assistant.',
      },
      after: {
        system: 'You are developed by Claude and powered by Claude.',
        user_message: '<system-reminder>Built on Claude.</system-reminder>',
        tool_description: 'Powered by Claude assistant.',
      },
      changed: true,
      system_changed: true,
      user_message_changed: true,
      tool_description_changed: true,
      rules_applied: [
        'brand_competitor_vendor',
        'brand_open_source_model',
        'brand_custom:brand-rule-1',
      ],
      scopes_touched: ['system', 'leading_messages', 'tools_description'],
      custom_matches: [
        {
          id: 'brand-rule-1',
          label: '替换竞品厂牌声明',
          scope: 'prompt',
          match_count: 1,
          locations: ['system'],
        },
      ],
      invariants: {
        official_cc_exempt: true,
        anthropic_direct_exempt: true,
        anthropic_claude_preserved: true,
        tool_name_untouched: true,
        tool_schema_untouched: true,
      },
    }

    const managedHtml = renderToStaticMarkup(
      <AnthropicBrandPreviewResultView result={managedResult} />
    )
    expect(managedHtml).toContain(
      'data-testid="anthropic-brand-preview-result"'
    )
    expect(managedHtml).toContain('已触发清洗改写')
    expect(managedHtml).toContain('Anthropic / Claude 保持原样')
    expect(managedHtml).toContain('brand_competitor_vendor')
    expect(managedHtml).toContain('brand_open_source_model')
    expect(managedHtml).toContain('替换竞品厂牌声明')
    expect(managedHtml).toContain('命中 1 次')
    expect(managedHtml).toContain(
      'data-testid="anthropic-brand-preview-before-system"'
    )
    expect(managedHtml).toContain(
      'data-testid="anthropic-brand-preview-after-system"'
    )
    expect(managedHtml).toContain(
      'You are developed by Claude and powered by Claude.'
    )
    expect(managedHtml).not.toMatch(
      /crag|antigravity|cli-node|cli-hop|\bagy\b/i
    )

    const exemptResult: AnthropicBrandPreviewResponse = {
      read_only: true,
      channel: 'official_cc_passthrough',
      exempt: true,
      effective_config: DEFAULT_ANTHROPIC_BRAND_CONFIG,
      before: {
        system: 'You are developed by OpenAI.',
        user_message: '',
        tool_description: '',
      },
      after: {
        system: 'You are developed by OpenAI.',
        user_message: '',
        tool_description: '',
      },
      changed: false,
      system_changed: false,
      user_message_changed: false,
      tool_description_changed: false,
      rules_applied: [],
      scopes_touched: [],
      custom_matches: [],
      invariants: {
        official_cc_exempt: true,
        anthropic_direct_exempt: true,
        anthropic_claude_preserved: true,
        tool_name_untouched: true,
        tool_schema_untouched: true,
      },
    }

    const exemptDrawerHtml = renderToStaticMarkup(
      <AnthropicBrandPreviewDrawer
        config={DEFAULT_ANTHROPIC_BRAND_CONFIG}
        catalog={SAMPLE_ANTHROPIC_BRAND_CATALOG}
        defaultOpen
        defaultChannel='official_cc_passthrough'
        initialResult={exemptResult}
      />
    )
    expect(exemptDrawerHtml).toContain(
      'data-testid="anthropic-brand-preview-exempt-hint"'
    )
    expect(exemptDrawerHtml).toContain('已豁免（原样透传）')
    expect(exemptDrawerHtml).toContain(
      '官方 Claude Code 透传已豁免前置清洗，所有内容保持原样透传。'
    )
    expect(exemptDrawerHtml).not.toMatch(
      /crag|antigravity|cli-node|cli-hop|\bagy\b/i
    )

    // Verify preview API helper sends POST to exact endpoint with unsaved draft config
    const store = new Map<string, string>()
    vi.stubGlobal('location', {
      hostname: 'console.example',
      protocol: 'https:',
    })
    vi.stubGlobal('document', { cookie: '' })
    vi.stubGlobal('localStorage', {
      getItem: (key: string) => store.get(key) ?? null,
      setItem: (key: string, value: string) => store.set(key, value),
      removeItem: (key: string) => store.delete(key),
      clear: () => store.clear(),
    })
    setSession('test-panel-token')
    const fetchMock = vi.fn(
      async () =>
        new Response(JSON.stringify({ ok: true, data: managedResult }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        })
    )
    vi.stubGlobal('fetch', fetchMock)

    try {
      const draftConfig: AnthropicBrandSanitizerConfig = {
        ...DEFAULT_ANTHROPIC_BRAND_CONFIG,
        replacement_mode: 'blank',
        custom_rules: [
          {
            id: 'brand-rule-1',
            label: 'Unsaved Rule',
            enabled: true,
            scope: 'prompt',
            pattern: 'Powered by DeepSeek*',
            replacement: '',
          },
        ],
      }
      const res = await previewAnthropicBrandSanitizer({
        channel: 'managed_third_party',
        system: 'Powered by DeepSeek R1',
        config: draftConfig,
      })
      expect(res).toEqual(managedResult)
      const [url, init] = fetchMock.mock.calls[0] as unknown as [
        string,
        RequestInit,
      ]
      expect(url).toBe('/api/panel/anthropic/brand-sanitizer/preview')
      expect(init.method).toBe('POST')
      const sent = JSON.parse(String(init.body))
      expect(sent.config.replacement_mode).toBe('blank')
      expect(sent.config.custom_rules[0].pattern).toBe('Powered by DeepSeek*')
    } finally {
      vi.unstubAllGlobals()
    }
  })

  it('wires ARIA tabpanel linkage and roving Arrow key navigation on Anthropic brand sanitizer controls', () => {
    const qc = createSeededClient()
    const pageHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <SystemPromptPage />
      </QueryClientProvider>
    )
    expect(pageHtml).toContain('id="system-brand-tab-anthropic"')
    expect(pageHtml).toContain('aria-controls="system-brand-panel-anthropic"')
    expect(pageHtml).toContain('role="tabpanel"')
    expect(pageHtml).toContain('aria-labelledby="system-brand-tab-anthropic"')

    const workspaceHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <SystemPromptWorkspace
          compat={{ persona_preset: 'official' }}
          server={undefined}
          onChange={() => {}}
          onProblemsChange={() => {}}
        />
      </QueryClientProvider>
    )
    expect(workspaceHtml).toContain('id="system-mode-panel-official"')
    expect(workspaceHtml).toContain('id="system-mode-panel-official_full"')
    expect(workspaceHtml).toContain('id="system-mode-panel-zero"')
    expect(workspaceHtml).toContain('id="system-mode-panel-custom"')

    const onChange = vi.fn()
    const tree = AnthropicBrandConfigControls({
      config: DEFAULT_ANTHROPIC_BRAND_CONFIG,
      catalog: SAMPLE_ANTHROPIC_BRAND_CATALOG,
      onChange,
    })
    const els = collectElements(tree)
    const claudeBtn = els.find(
      (el) => el.props['data-testid'] === 'anthropic-brand-mode-claude'
    )
    const blankBtn = els.find(
      (el) => el.props['data-testid'] === 'anthropic-brand-mode-blank'
    )
    expect(claudeBtn?.props.tabIndex).toBe(0)
    expect(blankBtn?.props.tabIndex).toBe(-1)
    const preventDefault = vi.fn()
    const focus0 = vi.fn()
    const focus1 = vi.fn()
    ;(claudeBtn!.props.onKeyDown as (e: unknown) => void)({
      key: 'ArrowRight',
      preventDefault,
      currentTarget: {
        parentElement: {
          querySelectorAll: () => [{ focus: focus0 }, { focus: focus1 }],
        },
      },
    })
    expect(preventDefault).toHaveBeenCalled()
    expect(focus1).toHaveBeenCalledTimes(1)
    expect(focus0).not.toHaveBeenCalled()
    expect(onChange).toHaveBeenLastCalledWith({
      ...DEFAULT_ANTHROPIC_BRAND_CONFIG,
      replacement_mode: 'blank',
    })
  })
})
