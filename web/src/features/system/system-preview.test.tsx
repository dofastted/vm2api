import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { readFileSync } from 'node:fs'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import {
  DEFAULT_PERSONA_TEMPLATES,
  setPresetFlag,
  setTemplateBlock,
} from '@/lib/persona-template'
import { dashboardQueryOptions } from '@/features/overview/queries'
import {
  PersonaTemplateEditor,
  VarsHint,
} from '@/features/settings/persona-editors'
import { routingQueryOptions } from '@/features/settings/queries'
import { CragGeminiPanel } from './craggemini-panel'
import { SystemPromptPage } from './index'
import {
  handleSlidingTabKeyDown,
  nextTabIndexForKey,
  splitLongPreviewBlock,
} from './prompt-presentation'
import { SystemPromptWorkspace } from './prompt-workspace'
import { personaPreviewVarsQueryOptions } from './queries'
import {
  buildAnthropicRawJsonPayload,
  canShowRawJson,
  resolveRawJsonOpen,
} from './raw-json'
import { RawJsonDisclosure } from './raw-json-panel'
import { SlidingTabs } from './sliding-tabs'
import { SystemPreview } from './system-preview'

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

describe('SystemPromptPage tab panels', () => {
  it('wires ARIA tabpanel linkage', () => {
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
  })
})

describe('prompt template editor', () => {
  it('renders VarsHint as a definition list and binds block switches to labels', () => {
    const varsHtml = renderToStaticMarkup(
      <VarsHint vars={[['billing', '账单占位']]} />
    )
    expect(varsHtml).toContain('<dl')
    expect(varsHtml).toContain('{{billing}}')
    expect(varsHtml).toContain('账单占位')
    expect(varsHtml).not.toContain('title="账单占位"')

    const editorHtml = renderToStaticMarkup(
      <PersonaTemplateEditor
        text='[{"id":"b1","type":"text","text":"hi"}]'
        blocks={[{ id: 'b1', type: 'text', text: 'hi' }]}
        hasErrors={false}
        onTextChange={() => {}}
        onBlocksChange={() => {}}
      />
    )
    expect(editorHtml).toContain('border-destructive/45')
    expect(editorHtml).toMatch(/<label[^>]*for="[^"]+-hide"[^>]*>遮罩<\/label>/)
    expect(editorHtml).toMatch(/<label[^>]*for="[^"]+-drop"[^>]*>空丢<\/label>/)
  })
})
