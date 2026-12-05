import { Children, isValidElement, type ReactNode } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { CragGeminiPanel } from './craggemini-panel'
import {
  CRAGGEMINI_RULE_MAX_COUNT,
  CRAGGEMINI_SYSTEM_PROMPT_MAX,
  applyCragGeminiPreviewRules,
  buildGoogleRawJsonPayload,
  cragGeminiGlobalPromptFromCompat,
  cragGeminiInboundModeFromCompat,
  cragGeminiPersonaFromCompat,
  cragGeminiPromptProblem,
} from './google-prompt'
import { SlidingTabs } from './sliding-tabs'

function elements(
  node: ReactNode
): React.ReactElement<Record<string, unknown>>[] {
  return Children.toArray(node).flatMap((child) =>
    isValidElement<{ children?: ReactNode }>(child)
      ? [child, ...elements(child.props.children)]
      : []
  )
}

describe('Google system prompt panel', () => {
  it('defaults to official_full, renders clean Google copy with zero CRAG/Antigravity/agy jargon, and hides raw JSON by default', () => {
    expect(cragGeminiPersonaFromCompat(undefined)).toBe('official_full')
    expect(
      cragGeminiPersonaFromCompat({ craggemini_persona_preset: 'zero' })
    ).toBe('zero')
    expect(
      cragGeminiGlobalPromptFromCompat({ craggemini_system_prompt: 'abc' })
    ).toBe('abc')

    const html = renderToStaticMarkup(
      <CragGeminiPanel compat={{}} onChange={() => {}} />
    )
    expect(html).toContain('官方提示词')
    expect(html).toContain('0注入')
    expect(html).toContain('全局系统提示词（可选）')
    expect(html).toContain('加载 JSON 原始内容')
    expect(html).not.toContain('data-testid="raw-json-panel"')
    expect(html).not.toMatch(
      /crag|antigravity|libagy_bridge|modelapiinterface|ModelRequest|\bagy\b/i
    )
  })

  it('omits the raw JSON loader and panel completely in zero (0注入) mode', () => {
    const html = renderToStaticMarkup(
      <CragGeminiPanel
        compat={{ craggemini_persona_preset: 'zero' }}
        onChange={() => {}}
      />
    )
    expect(html).toContain('0注入直通模式')
    expect(html).not.toContain('加载 JSON 原始内容')
    expect(html).not.toContain('隐藏 JSON 原始内容')
    expect(html).not.toContain('data-testid="raw-json-toggle"')
    expect(html).not.toContain('data-testid="raw-json-panel"')
    expect(html).not.toMatch(/crag|antigravity|\bagy\b/i)
  })

  it('invokes onChange when switching mode or clearing global system prompt', () => {
    const onChange = vi.fn()
    const tree = CragGeminiPanel({
      compat: {
        craggemini_persona_preset: 'official_full',
        craggemini_system_prompt: 'Old',
      },
      onChange,
    })
    const all = elements(tree)
    const tabs = all.find((el) => el.type === SlidingTabs)
    expect(tabs).toBeDefined()
    ;(tabs!.props.onChange as (mode: 'official_full' | 'zero') => void)('zero')
    expect(onChange).toHaveBeenCalledWith({
      craggemini_persona_preset: 'zero',
      craggemini_system_prompt: 'Old',
    })

    const clearBtn = all.find(
      (el) =>
        typeof el.props.onClick === 'function' && el.props.variant === 'ghost'
    )
    expect(clearBtn).toBeDefined()
    ;(clearBtn!.props.onClick as () => void)()
    expect(onChange).toHaveBeenCalledWith({
      craggemini_persona_preset: 'official_full',
      craggemini_system_prompt: '',
    })
  })

  it('builds clean Google raw JSON payload on demand', () => {
    const payload = buildGoogleRawJsonPayload(
      'official_full',
      'Be terse.',
      true
    )
    expect(payload).toEqual({
      provider: 'google',
      mode: 'official_full',
      system_prompt: {
        official_base: '<Google 官方系统提示词与工作区规则（锁定原样）>',
        global_prompt: 'Be terse.',
        caller_system: '‹调用方 system›',
      },
    })
    expect(JSON.stringify(payload)).not.toMatch(/crag|antigravity|\bagy\b/i)
  })

  it('flags oversized global system prompt with clean Google label so SaveBar blocks before PUT /routing', () => {
    expect(
      cragGeminiPromptProblem({
        craggemini_system_prompt: 'x'.repeat(CRAGGEMINI_SYSTEM_PROMPT_MAX),
      })
    ).toBeNull()
    const problem = cragGeminiPromptProblem({
      craggemini_system_prompt: 'x'.repeat(CRAGGEMINI_SYSTEM_PROMPT_MAX + 1),
    })
    expect(problem).toBe(
      `Google 全局系统提示词超过 ${CRAGGEMINI_SYSTEM_PROMPT_MAX} 字符`
    )
    expect(problem).not.toMatch(/crag/i)
  })

  it('renders strict_pure and keyword_replace inbound modes with clean Google copy and zero forbidden jargon', () => {
    expect(cragGeminiInboundModeFromCompat(undefined)).toBe('default')
    expect(
      cragGeminiInboundModeFromCompat({
        craggemini_inbound_system_mode: 'strict_pure',
      })
    ).toBe('strict_pure')
    expect(
      cragGeminiInboundModeFromCompat({
        craggemini_inbound_system_mode: 'keyword_replace',
      })
    ).toBe('keyword_replace')

    const strictHtml = renderToStaticMarkup(
      <CragGeminiPanel
        compat={{ craggemini_inbound_system_mode: 'strict_pure' }}
        onChange={() => {}}
      />
    )
    expect(strictHtml).toContain('严格纯净模式')
    expect(strictHtml).toContain('data-testid="google-strict-pure-callout"')
    expect(strictHtml).not.toContain('‹调用方 system›')
    expect(strictHtml).not.toMatch(
      /crag|antigravity|libagy_bridge|modelapiinterface|ModelRequest|\bagy\b/i
    )

    const keywordHtml = renderToStaticMarkup(
      <CragGeminiPanel
        compat={{
          craggemini_inbound_system_mode: 'keyword_replace',
          craggemini_system_prompt_rules: [
            {
              id: 'rule-1',
              enabled: true,
              match_type: 'literal',
              pattern: 'Claude Code',
              action: 'replace',
              replacement: 'Assistant',
              case_sensitive: false,
            },
          ],
        }}
        onChange={() => {}}
      />
    )
    expect(keywordHtml).toContain('关键字匹配替换/移除')
    expect(keywordHtml).toContain('data-testid="google-rules-editor"')
    expect(keywordHtml).toContain('data-testid="google-rule-row-0"')
    expect(keywordHtml).toContain('仅生效于请求的 system 提示词')
    expect(keywordHtml).not.toMatch(
      /crag|antigravity|libagy_bridge|modelapiinterface|ModelRequest|\bagy\b/i
    )
  })

  it('invokes onChange when switching inbound mode and adding a rule', () => {
    const onChange = vi.fn()
    const tree = CragGeminiPanel({
      compat: {
        craggemini_persona_preset: 'official_full',
        craggemini_inbound_system_mode: 'keyword_replace',
        craggemini_system_prompt_rules: [],
      },
      onChange,
    })
    const all = elements(tree)
    const strictBtn = all.find(
      (el) => el.props['data-testid'] === 'google-inbound-mode-strict_pure'
    )
    expect(strictBtn).toBeDefined()
    ;(strictBtn!.props.onClick as () => void)()
    expect(onChange).toHaveBeenCalledWith({
      craggemini_persona_preset: 'official_full',
      craggemini_inbound_system_mode: 'strict_pure',
      craggemini_system_prompt_rules: [],
    })

    const addBtn = all.find(
      (el) => el.props['data-testid'] === 'google-add-rule-btn'
    )
    expect(addBtn).toBeDefined()
    ;(addBtn!.props.onClick as () => void)()
    expect(onChange).toHaveBeenCalledWith({
      craggemini_persona_preset: 'official_full',
      craggemini_inbound_system_mode: 'keyword_replace',
      craggemini_system_prompt_rules: [
        {
          id: 'rule-1',
          enabled: true,
          match_type: 'literal',
          pattern: '',
          action: 'remove',
          replacement: '',
          case_sensitive: false,
        },
      ],
    })
  })

  it('validates inbound mode and keyword/regex rules including ReDoS protection and max count', () => {
    expect(
      cragGeminiPromptProblem({
        craggemini_inbound_system_mode: 'bogus_mode',
      })
    ).toContain('无效')

    expect(
      cragGeminiPromptProblem({
        craggemini_system_prompt_rules: [
          {
            id: 'r1',
            enabled: true,
            match_type: 'literal',
            pattern: '',
            action: 'remove',
            replacement: '',
            case_sensitive: false,
          },
        ],
      })
    ).toContain('匹配内容不能为空')

    expect(
      cragGeminiPromptProblem({
        craggemini_system_prompt_rules: [
          {
            id: 'r1',
            enabled: true,
            match_type: 'regex',
            pattern: '(a+)+$',
            action: 'remove',
            replacement: '',
            case_sensitive: false,
          },
        ],
      })
    ).toContain('高风险回溯')

    expect(
      cragGeminiPromptProblem({
        craggemini_system_prompt_rules: [
          {
            id: 'r1',
            enabled: true,
            match_type: 'regex',
            pattern: '[unclosed',
            action: 'remove',
            replacement: '',
            case_sensitive: false,
          },
        ],
      })
    ).toContain('语法无效')

    const tooMany = Array.from(
      { length: CRAGGEMINI_RULE_MAX_COUNT + 1 },
      (_, i) => ({
        id: `rule-${i + 1}`,
        enabled: true,
        match_type: 'literal' as const,
        pattern: 'foo',
        action: 'remove' as const,
        replacement: '',
        case_sensitive: false,
      })
    )
    expect(
      cragGeminiPromptProblem({ craggemini_system_prompt_rules: tooMany })
    ).toContain(`最多 ${CRAGGEMINI_RULE_MAX_COUNT} 条`)
  })

  it('applies preview rules safely and reflects inbound mode in raw JSON payload', () => {
    const out = applyCragGeminiPreviewRules('Hello Claude Code world', [
      {
        id: 'r1',
        enabled: true,
        match_type: 'literal',
        pattern: 'claude code',
        action: 'replace',
        replacement: '$& Helper',
        case_sensitive: false,
      },
      {
        id: 'r2',
        enabled: true,
        match_type: 'literal',
        pattern: 'world',
        action: 'remove',
        replacement: 'ignored',
        case_sensitive: true,
      },
    ])
    expect(out).toBe('Hello $& Helper ')

    const strictPayload = buildGoogleRawJsonPayload(
      'official_full',
      '',
      true,
      'strict_pure',
      []
    )
    expect(strictPayload).toEqual({
      provider: 'google',
      mode: 'official_full',
      inbound_system_mode: 'strict_pure',
      system_prompt: {
        official_base: '<Google 官方系统提示词与工作区规则（锁定原样）>',
      },
    })
  })
})
