import { Children, isValidElement, type ReactNode } from 'react'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { renderToReadableStream, renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { setSession } from '@/lib/session'
import { TooltipProvider } from '@/components/ui/tooltip'
import { CragGeminiPanel } from './craggemini-panel'
import {
  CRAGGEMINI_CUSTOM_AGENT_PROFILE_DEFAULT,
  CRAGGEMINI_RULE_MAX_COUNT,
  CRAGGEMINI_SYSTEM_PROMPT_MAX,
  DEFAULT_GEMINI_WAF_CONFIG,
  GEMINI_WAF_MAX_LABEL_LENGTH,
  GEMINI_WAF_MAX_PATTERN_LENGTH,
  GEMINI_WAF_MAX_REPLACEMENT_LENGTH,
  GEMINI_WAF_MAX_RULES,
  applyCragGeminiPreviewRules,
  buildGoogleRawJsonPayload,
  cragGeminiCustomAgentProfileFromCompat,
  cragGeminiCustomAgentProfileProblem,
  cragGeminiGlobalPromptFromCompat,
  cragGeminiInboundModeFromCompat,
  cragGeminiPersonaFromCompat,
  cragGeminiPromptProblem,
  cragGeminiSystemPlacementFromCompat,
  cragGeminiSystemPromptTagFromCompat,
  geminiWafCatalogFromRouting,
  geminiWafConfigFromRouting,
  geminiWafConfigProblem,
  isGeminiWafPureWildcardPattern,
  normalizeGeminiWafConfig,
  sanitizeGoogleUiText,
  type GeminiWafCatalog,
  type GeminiWafPreviewResponse,
  type GeminiWafSanitizerConfig,
} from './google-prompt'
import {
  GoogleWafAdvancedSection,
  GoogleWafCatalogSection,
  GoogleWafConfigControls,
  GoogleWafPreviewDrawer,
  GoogleWafPreviewResultView,
  GoogleWafSanitizerPanel,
} from './google-waf-panel'
import { previewGeminiWafSanitizer } from './queries'
import {
  ConfirmClearPromptButton,
  ConfirmRuleDeleteButton,
} from './rule-helpers'
import { SlidingTabs } from './sliding-tabs'

async function renderStream(node: ReactNode): Promise<string> {
  const stream = await renderToReadableStream(node)
  await stream.allReady
  return await new Response(stream).text()
}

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
  it('inherits the legacy preset and restores the exact server draft on round trip', () => {
    for (const server of [
      { persona_preset: 'zero' },
      {},
      { persona_preset: 'zero', craggemini_persona_preset: 'official_full' },
    ]) {
      let draft: Record<string, unknown> = server
      const tabs = () =>
        elements(
          CragGeminiPanel({
            compat: draft,
            server,
            onChange: (next) => {
              draft = next
            },
          })
        ).find((el) => el.type === SlidingTabs)!.props
      const original =
        'craggemini_persona_preset' in server
          ? 'official_full'
          : (server.persona_preset ?? 'official_full')
      expect(tabs().value).toBe(original)
      const other = original === 'zero' ? 'official_full' : 'zero'
      ;(tabs().onChange as (mode: string) => void)(other)
      expect(tabs().value).toBe(other)
      ;(tabs().onChange as (mode: string) => void)(original)
      expect(JSON.stringify(draft)).toBe(JSON.stringify(server))
    }
  })

  it.each(['official_full', 'zero'])(
    'isolates the %s response and usage switch',
    (preset) => {
      const compat = {
        craggemini_persona_preset: preset,
        craggemini_system_prompt: 'shared operator policy',
        usage_passthrough_presets: { zero: true, official_full: true },
      }
      const onChange = vi.fn()
      const toggle = elements(CragGeminiPanel({ compat, onChange })).find(
        (el) => el.props.id === `google-usage-passthrough-${preset}`
      )
      expect(toggle?.props.checked).toBe(false)
      const change = toggle?.props.onCheckedChange as (checked: boolean) => void
      change(true)
      const next = onChange.mock.calls[0][0]
      expect(next).toEqual({
        ...compat,
        craggemini_usage_passthrough_presets: { [preset]: true },
      })
      const html = renderToStaticMarkup(
        <CragGeminiPanel compat={next} onChange={onChange} />
      )
      expect(html).toContain('打开隐藏system提示词回传,同时扣除计费')
      expect(html.match(/回包遮罩 · 扣除计费/g)).toHaveLength(1)
      expect(html).toContain('调用方提示词')
    }
  )

  it('omits the Google thoughtSignature toggle after moving it to Settings -> Thinking Signatures', () => {
    const toggle = elements(
      CragGeminiPanel({
        compat: {
          craggemini_inbound_system_mode: 'strict_pure',
          craggemini_preserve_thought_signatures: true,
        },
        onChange: vi.fn(),
      })
    ).find(
      (element) => element.props.id === 'google-preserve-thought-signatures'
    )
    expect(toggle).toBeUndefined()
  })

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
    expect(html).toContain('零注入')
    expect(html).toContain('全局系统提示词（可选）')
    expect(html).toContain('加载 JSON 原始内容')
    expect(html).toContain('首条消息内嵌')
    expect(html).toContain('共 2 段')
    expect(html).toContain('词元')
    expect(html).not.toContain('contents 内嵌')
    expect(html).not.toContain(' tok')
    expect(html).not.toContain(' 层')
    expect(html).not.toContain(
      'data-testid="google-custom-agent-profile-input"'
    )
    expect(html).not.toContain('data-testid="raw-json-panel"')
    expect(html).not.toMatch(
      /crag|antigravity|libagy_bridge|modelapiinterface|ModelRequest|\bagy\b/i
    )
  })

  it('hides inbound mode, placement, wrapper tag, and raw JSON completely in zero (零注入) mode while previewing identity-cleaned system prompts', () => {
    const html = renderToStaticMarkup(
      <CragGeminiPanel
        compat={{
          craggemini_persona_preset: 'zero',
          craggemini_system_prompt: 'Global concise rule.',
          craggemini_inbound_system_mode: 'strict_pure',
          craggemini_system_placement: 'contents',
          craggemini_system_prompt_tag: 'custom_instructions',
          craggemini_system_prompt_rules: [
            {
              id: 'r1',
              enabled: true,
              match_type: 'literal',
              pattern: '调用方',
              action: 'remove',
              replacement: '',
              case_sensitive: false,
            },
          ],
        }}
        onChange={() => {}}
      />
    )
    expect(html).toContain('零注入')
    expect(html).toContain('第三方身份清洗')
    expect(html).toContain('第三方身份信息')
    expect(html).toContain('Global concise rule.')
    expect(html).toContain('‹调用方系统提示词›')
    expect(html).toContain('官方基座')
    expect(html).toContain('已关闭')
    expect(html).toContain('全局提示词')
    expect(html).toContain('强制开启')
    expect(html).toContain('系统提示词区 · 前置（已清洗）')
    expect(html).toContain('系统提示词区 · 直通（已清洗）')
    expect(html).not.toContain('systemInstruction')
    expect(html).not.toContain('contents[0]')
    expect(html).not.toContain('.systemPrompt.append')
    expect(html).not.toContain('custom agent')
    // Both inbound mode and placement sections + wrapper tag MUST NOT be rendered in zero mode
    expect(html).not.toContain('调用方系统提示词处理')
    expect(html).not.toContain('系统提示词注入位置')
    expect(html).not.toContain('data-testid="google-inbound-mode-default"')
    expect(html).not.toContain('data-testid="google-inbound-mode-strict_pure"')
    expect(html).not.toContain(
      'data-testid="google-inbound-mode-keyword_replace"'
    )
    expect(html).not.toContain('data-testid="google-system-placement-contents"')
    expect(html).not.toContain(
      'data-testid="google-system-placement-system_prompt_append"'
    )
    expect(html).not.toContain('data-testid="google-system-prompt-tag-input"')
    expect(html).not.toContain('data-testid="google-strict-pure-callout"')
    expect(html).not.toContain(
      'data-testid="google-contents-placement-callout"'
    )
    expect(html).not.toContain('data-testid="google-keyword-replace-callout"')
    expect(html).not.toContain('data-testid="google-placement-preview-badge"')
    expect(html).not.toContain('&lt;custom_instructions&gt;')
    expect(html).not.toContain('&lt;system_prompt&gt;')
    expect(html).not.toContain('加载 JSON 原始内容')
    expect(html).not.toContain('隐藏 JSON 原始内容')
    expect(html).not.toContain('data-testid="raw-json-toggle"')
    expect(html).not.toContain('data-testid="raw-json-panel"')
    // WAF sanitizer panel MUST still be present in zero mode, and custom agent name input MUST be visible
    expect(html).toContain('WAF 429 前置净化')
    expect(html).toContain('data-testid="google-custom-agent-profile-input"')
    expect(html).toContain('自定义 Agent 名称')
    expect(html).toContain('提示词包装标签')
    expect(html).toContain('data-testid="google-zero-preview-agent-name"')
    expect(html).toContain('coding-agent')
    expect(html).not.toMatch(
      /crag|antigravity|libagy_bridge|modelapiinterface|ModelRequest|\bagy\b/i
    )

    // Raw JSON for zero mode places all system prompts directly into custom_agent_system_prompt
    expect(
      buildGoogleRawJsonPayload(
        'zero',
        'Global concise rule.',
        true,
        'strict_pure',
        [],
        'contents',
        'custom_instructions'
      )
    ).toEqual({
      provider: 'google',
      mode: 'zero',
      system_prompt: {
        official_base: null,
        target: 'custom_agent_system_prompt',
        global_prompt: 'Global concise rule.',
        caller_system: '‹调用方系统提示词›',
      },
    })

    // Hidden invalid inbound rules/tags do not block saving in zero mode, but oversized global prompt still does
    expect(
      cragGeminiPromptProblem({
        craggemini_persona_preset: 'zero',
        craggemini_inbound_system_mode: 'bogus_mode',
        craggemini_system_prompt_tag: 'identity',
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
    ).toBeNull()
    expect(
      cragGeminiPromptProblem({
        craggemini_persona_preset: 'zero',
        craggemini_system_prompt: 'x'.repeat(CRAGGEMINI_SYSTEM_PROMPT_MAX + 1),
      })
    ).toBe(`Google 全局系统提示词超过 ${CRAGGEMINI_SYSTEM_PROMPT_MAX} 字符`)
  })

  it('validates custom agent profile against shared golden vectors and wires zero-mode input, reset, and inline feedback', () => {
    const goldenPath = fileURLToPath(
      new URL(
        '../../../../test/fixtures/gemini-custom-agent-profile-golden.json',
        import.meta.url
      )
    )
    const golden = JSON.parse(readFileSync(goldenPath, 'utf8')) as {
      default: string
      vectors: {
        id: string
        input: string
        normalized: string
        problem: string | null
      }[]
    }
    expect(golden.default).toBe(CRAGGEMINI_CUSTOM_AGENT_PROFILE_DEFAULT)
    expect(golden.vectors).toHaveLength(15)
    for (const v of golden.vectors) {
      expect(cragGeminiCustomAgentProfileProblem(v.input), v.id).toBe(v.problem)
      expect(
        cragGeminiCustomAgentProfileFromCompat({
          craggemini_custom_agent_profile: v.input,
        }),
        v.id
      ).toBe(v.normalized)
      const saveProblem = cragGeminiPromptProblem({
        craggemini_persona_preset: 'zero',
        craggemini_custom_agent_profile: v.input,
      })
      if (v.problem && v.input.trim()) {
        expect(saveProblem, `save ${v.id}`).toBeTruthy()
        expect(saveProblem, `clean ${v.id}`).not.toMatch(
          /crag|antigravity|\bagy\b/i
        )
      } else {
        expect(saveProblem, `save ${v.id}`).toBeNull()
      }
    }
    // Hidden invalid custom agent name does not block saving in official_full mode.
    expect(
      cragGeminiPromptProblem({
        craggemini_persona_preset: 'official_full',
        craggemini_custom_agent_profile: 'claude-helper',
      })
    ).toBeNull()

    // Valid custom name renders in zero-mode input, effective hint, and preview callout.
    const customHtml = renderToStaticMarkup(
      <CragGeminiPanel
        compat={{
          craggemini_persona_preset: 'zero',
          craggemini_custom_agent_profile: 'team-helper',
        }}
        onChange={() => {}}
      />
    )
    expect(customHtml).toContain(
      'data-testid="google-custom-agent-profile-input"'
    )
    expect(customHtml).toContain(
      'data-testid="google-custom-agent-profile-reset"'
    )
    expect(customHtml).toContain('placeholder="coding-agent"')
    expect(customHtml).toContain('team-helper')
    expect(customHtml).not.toContain(
      'data-testid="google-custom-agent-profile-problem"'
    )

    // Invalid name shows inline error and previews safe fallback coding-agent.
    const invalidHtml = renderToStaticMarkup(
      <CragGeminiPanel
        compat={{
          craggemini_persona_preset: 'zero',
          craggemini_custom_agent_profile: 'claude-helper',
        }}
        onChange={() => {}}
      />
    )
    expect(invalidHtml).toContain(
      'data-testid="google-custom-agent-profile-problem"'
    )
    expect(invalidHtml).toContain('第三方品牌')
    expect(invalidHtml).toMatch(
      /data-testid="google-custom-agent-profile-effective"[^>]*>coding-agent<\/code>/
    )

    // Typing and clicking reset propagate through onChange cleanly.
    const onChange = vi.fn()
    const tree = CragGeminiPanel({
      compat: {
        craggemini_persona_preset: 'zero',
        craggemini_custom_agent_profile: 'team-helper',
      },
      onChange,
    })
    const all = elements(tree)
    const input = all.find(
      (el) => el.props['data-testid'] === 'google-custom-agent-profile-input'
    )
    expect(input).toBeDefined()
    ;(input!.props.onChange as (e: { target: { value: string } }) => void)({
      target: { value: 'review-bot' },
    })
    expect(onChange).toHaveBeenLastCalledWith({
      craggemini_persona_preset: 'zero',
      craggemini_custom_agent_profile: 'review-bot',
    })
    const resetBtn = all.find(
      (el) => el.props['data-testid'] === 'google-custom-agent-profile-reset'
    )
    expect(resetBtn).toBeDefined()
    ;(resetBtn!.props.onClick as () => void)()
    expect(onChange).toHaveBeenLastCalledWith({
      craggemini_persona_preset: 'zero',
      craggemini_custom_agent_profile: '',
    })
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

    const clearBtn = all.find((el) => el.type === ConfirmClearPromptButton)
    expect(clearBtn).toBeDefined()
    const clearHtml = renderToStaticMarkup(
      <ConfirmClearPromptButton
        {...(clearBtn!.props as Parameters<typeof ConfirmClearPromptButton>[0])}
      />
    )
    expect(clearHtml).toContain('清空全局提示词')
    expect(onChange).toHaveBeenCalledTimes(1)
    ;(clearBtn!.props.onConfirm as () => void)()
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
      system_placement: 'contents',
      system_prompt: {
        official_base: '<Google 官方系统提示词与工作区规则（锁定原样）>',
        global_prompt: 'Be terse.',
      },
      contents_attachment: {
        placement: 'first_user_message',
        wrapper: '<system_prompt>',
        text: '<system_prompt>\n‹调用方系统提示词›\n</system_prompt>',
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
    expect(strictHtml).toContain('严格纯净')
    expect(strictHtml).toContain('data-testid="google-strict-pure-callout"')
    expect(strictHtml).not.toContain('‹调用方系统提示词›')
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
    expect(keywordHtml).toContain('关键字过滤')
    expect(keywordHtml).toContain('data-testid="google-rules-editor"')
    expect(keywordHtml).toContain('data-testid="google-rule-row-0"')
    expect(keywordHtml).toContain(
      '仅对调用方系统提示词执行替换或移除，不影响用户、助手与工具消息。'
    )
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
      system_placement: 'contents',
      effective_placement: 'stripped',
      system_prompt: {
        official_base: '<Google 官方系统提示词与工作区规则（锁定原样）>',
      },
    })
  })

  it('normalizes, validates, switches, and previews craggemini_system_placement separately from inbound content mode', () => {
    expect(cragGeminiSystemPlacementFromCompat(undefined)).toBe('contents')
    expect(
      cragGeminiSystemPlacementFromCompat({
        craggemini_system_placement: 'system_prompt_append',
      })
    ).toBe('system_prompt_append')
    for (const alias of [
      'contents',
      'CONTENTS',
      'user_attachment',
      'userattachment',
      'attach',
      'user_contents',
    ]) {
      expect(
        cragGeminiSystemPlacementFromCompat({
          craggemini_system_placement: alias,
        })
      ).toBe('contents')
    }

    expect(
      cragGeminiPromptProblem({
        craggemini_system_placement: 'system_prompt_append',
      })
    ).toBeNull()
    expect(
      cragGeminiPromptProblem({ craggemini_system_placement: 'contents' })
    ).toBeNull()
    const badPlacement = cragGeminiPromptProblem({
      craggemini_system_placement: 'user_attachment',
    })
    expect(badPlacement).toContain('注入位置无效')
    expect(badPlacement).not.toMatch(/crag|antigravity|\bagy\b/i)

    expect(sanitizeGoogleUiText('craggemini_system_placement')).toBe(
      '系统提示词注入位置'
    )
    expect(
      sanitizeGoogleUiText(
        'contents[0] systemInstruction .systemPrompt.append custom agent 系统提示词字段'
      )
    ).toBe('首条用户消息前部 官方系统提示词区 系统提示词区 系统提示词区')

    // Default panel separates 内容策略 and 落位通道 with contents active by default
    const defaultHtml = renderToStaticMarkup(
      <CragGeminiPanel compat={{}} onChange={() => {}} />
    )
    expect(defaultHtml).toContain('调用方系统提示词处理')
    expect(defaultHtml).toContain('系统提示词注入位置')
    expect(defaultHtml).toMatch(
      /<button(?=[^>]*data-testid="google-system-placement-contents")(?=[^>]*aria-checked="true")/
    )
    expect(defaultHtml).toMatch(
      /<button(?=[^>]*data-testid="google-system-placement-system_prompt_append")(?=[^>]*aria-checked="false")/
    )
    expect(defaultHtml).toContain('google-contents-placement-callout')
    expect(defaultHtml).not.toMatch(
      /crag|antigravity|libagy_bridge|modelapiinterface|ModelRequest|\bagy\b/i
    )

    // Switching system_prompt_append <-> contents updates craggemini_system_placement cleanly
    const onChange = vi.fn()
    const appendTree = CragGeminiPanel({
      compat: {
        craggemini_persona_preset: 'official_full',
        craggemini_inbound_system_mode: 'keyword_replace',
        craggemini_system_placement: 'system_prompt_append',
      },
      onChange,
    })
    const contentsBtn = elements(appendTree).find(
      (el) => el.props['data-testid'] === 'google-system-placement-contents'
    )
    expect(contentsBtn).toBeDefined()
    ;(contentsBtn!.props.onClick as () => void)()
    expect(onChange).toHaveBeenLastCalledWith({
      craggemini_persona_preset: 'official_full',
      craggemini_inbound_system_mode: 'keyword_replace',
      craggemini_system_placement: 'contents',
    })

    const contentsTree = CragGeminiPanel({
      compat: {
        craggemini_persona_preset: 'official_full',
        craggemini_inbound_system_mode: 'default',
        craggemini_system_placement: 'contents',
      },
      onChange,
    })
    const appendBtn = elements(contentsTree).find(
      (el) =>
        el.props['data-testid'] ===
        'google-system-placement-system_prompt_append'
    )
    expect(appendBtn).toBeDefined()
    ;(appendBtn!.props.onClick as () => void)()
    expect(onChange).toHaveBeenLastCalledWith({
      craggemini_persona_preset: 'official_full',
      craggemini_inbound_system_mode: 'default',
      craggemini_system_placement: 'system_prompt_append',
    })

    // Contents preview keeps globalPrompt in .systemPrompt.append and wraps caller in <system_prompt>
    const contentsHtml = renderToStaticMarkup(
      <CragGeminiPanel
        compat={{
          craggemini_persona_preset: 'official_full',
          craggemini_system_prompt: 'Always respond concisely.',
          craggemini_inbound_system_mode: 'default',
          craggemini_system_placement: 'contents',
        }}
        onChange={() => {}}
      />
    )
    expect(contentsHtml).toContain(
      'data-testid="google-placement-preview-badge"'
    )
    expect(contentsHtml).toContain(
      'data-testid="google-contents-placement-callout"'
    )
    expect(contentsHtml).toContain('系统提示词区 · 原样保留')
    expect(contentsHtml).toContain('系统提示词区 · 追加')
    expect(contentsHtml).toContain('首条用户消息前部 · 已清洗')
    expect(contentsHtml).toContain('&lt;system_prompt&gt;')
    expect(contentsHtml).not.toMatch(
      /crag|antigravity|libagy_bridge|modelapiinterface|ModelRequest|\bagy\b/i
    )
  })

  it('exposes a configurable system prompt wrapper tag that drives preview + raw JSON and fails safe on invalid or reserved values', () => {
    // 1. Read path: accepted shapes (bare / angle-bracketed / padded) and safe fallback.
    expect(cragGeminiSystemPromptTagFromCompat(undefined)).toBe('system_prompt')
    expect(cragGeminiSystemPromptTagFromCompat({})).toBe('system_prompt')
    expect(
      cragGeminiSystemPromptTagFromCompat({
        craggemini_system_prompt_tag: 'custom_instructions',
      })
    ).toBe('custom_instructions')
    expect(
      cragGeminiSystemPromptTagFromCompat({
        craggemini_system_prompt_tag: '  <custom_instructions>  ',
      })
    ).toBe('custom_instructions')
    for (const bad of [
      '',
      '   ',
      'bad tag',
      'bad!',
      '1leading',
      '_x',
      'a'.repeat(65),
      42,
      null,
    ]) {
      expect(
        cragGeminiSystemPromptTagFromCompat({
          craggemini_system_prompt_tag: bad,
        })
      ).toBe('system_prompt')
    }
    // Host-reserved tags fail safe case-insensitively.
    for (const reserved of ['identity', 'IDENTITY', 'USER_REQUEST', 'skills']) {
      expect(
        cragGeminiSystemPromptTagFromCompat({
          craggemini_system_prompt_tag: reserved,
        })
      ).toBe('system_prompt')
    }

    // 2. Write path is FAIL-CLOSED: the panel blocks saving invalid / reserved tags.
    expect(
      cragGeminiPromptProblem({
        craggemini_system_prompt_tag: 'custom_instructions',
      })
    ).toBeNull()
    expect(
      cragGeminiPromptProblem({ craggemini_system_prompt_tag: '' })
    ).toBeNull()
    expect(
      cragGeminiPromptProblem({ craggemini_system_prompt_tag: 'bad tag' })
    ).toMatch(/包装标签无效/)
    expect(
      cragGeminiPromptProblem({ craggemini_system_prompt_tag: 'a'.repeat(65) })
    ).toMatch(/包装标签无效/)
    expect(
      cragGeminiPromptProblem({ craggemini_system_prompt_tag: 'identity' })
    ).toMatch(/保留标签/)
    expect(
      cragGeminiPromptProblem({ craggemini_system_prompt_tag: 'USER_REQUEST' })
    ).toMatch(/保留标签/)
    expect(
      cragGeminiPromptProblem({
        craggemini_system_placement: 'system_prompt_append',
        craggemini_system_prompt_tag: 'identity',
      })
    ).toBeNull()
    expect(
      cragGeminiPromptProblem({
        craggemini_inbound_system_mode: 'strict_pure',
        craggemini_system_placement: 'contents',
        craggemini_system_prompt_tag: 'identity',
      })
    ).toBeNull()

    // 3. Raw JSON preview reflects the configured tag (and never the retired one).
    const customJson = buildGoogleRawJsonPayload(
      'official_full',
      '',
      true,
      'default',
      [],
      'contents',
      'custom_instructions'
    )
    expect(customJson.contents_attachment).toEqual({
      placement: 'first_user_message',
      wrapper: '<custom_instructions>',
      text: '<custom_instructions>\n‹调用方系统提示词›\n</custom_instructions>',
    })
    expect(JSON.stringify(customJson)).not.toContain('attached_system_prompt')

    // 4. Rendered preview + the input control reflect the configured tag.
    const customHtml = renderToStaticMarkup(
      <CragGeminiPanel
        compat={{
          craggemini_persona_preset: 'official_full',
          craggemini_inbound_system_mode: 'default',
          craggemini_system_placement: 'contents',
          craggemini_system_prompt_tag: 'custom_instructions',
        }}
        onChange={() => {}}
      />
    )
    expect(customHtml).toContain('data-testid="google-system-prompt-tag-input"')
    expect(customHtml).toContain('&lt;custom_instructions&gt;')
    // The caller-system preview layer must carry the configured tag, not the default one. (The
    // field's own help text legitimately mentions `system_prompt` as the default placeholder.)
    expect(customHtml).toContain(
      '&lt;custom_instructions&gt;\n‹调用方系统提示词›\n&lt;/custom_instructions&gt;'
    )
    expect(customHtml).not.toContain(
      '&lt;system_prompt&gt;\n‹调用方系统提示词›'
    )
    expect(customHtml).not.toContain('attached_system_prompt')
    expect(customHtml).not.toMatch(
      /crag|antigravity|libagy_bridge|modelapiinterface|ModelRequest|\bagy\b/i
    )

    // 5. A reserved tag renders inline feedback AND still previews the safe default wrapper.
    const reservedHtml = renderToStaticMarkup(
      <CragGeminiPanel
        compat={{
          craggemini_persona_preset: 'official_full',
          craggemini_inbound_system_mode: 'default',
          craggemini_system_placement: 'contents',
          craggemini_system_prompt_tag: 'identity',
        }}
        onChange={() => {}}
      />
    )
    expect(reservedHtml).toContain(
      'data-testid="google-system-prompt-tag-problem"'
    )
    expect(reservedHtml).toContain(
      '&lt;system_prompt&gt;\n‹调用方系统提示词›\n&lt;/system_prompt&gt;'
    )
    expect(reservedHtml).not.toContain('&lt;identity&gt;')

    // 6. Typing into the field writes the raw draft back through onChange.
    const onChange = vi.fn()
    const tree = CragGeminiPanel({
      compat: {
        craggemini_persona_preset: 'official_full',
        craggemini_inbound_system_mode: 'default',
        craggemini_system_placement: 'contents',
      },
      onChange,
    })
    const input = elements(tree).find(
      (el) => el.props['data-testid'] === 'google-system-prompt-tag-input'
    )
    expect(input).toBeDefined()
    ;(input!.props.onChange as (e: { target: { value: string } }) => void)({
      target: { value: '<custom_instructions>' },
    })
    expect(onChange).toHaveBeenLastCalledWith({
      craggemini_persona_preset: 'official_full',
      craggemini_inbound_system_mode: 'default',
      craggemini_system_placement: 'contents',
      craggemini_system_prompt_tag: '<custom_instructions>',
    })
  })

  it('hides the wrapper tag field when its placement is inactive without blocking save or clearing the value', () => {
    const cases = [
      {
        craggemini_persona_preset: 'official_full',
        craggemini_system_placement: 'system_prompt_append',
        craggemini_system_prompt_tag: 'identity',
      },
      {
        craggemini_persona_preset: 'official_full',
        craggemini_inbound_system_mode: 'strict_pure',
        craggemini_system_placement: 'contents',
        craggemini_system_prompt_tag: 'identity',
      },
    ]

    for (const compat of cases) {
      const html = renderToStaticMarkup(
        <CragGeminiPanel compat={compat} onChange={() => {}} />
      )
      expect(html).not.toContain('data-testid="google-system-prompt-tag-input"')
      expect(cragGeminiPromptProblem(compat)).toBeNull()
      expect(compat.craggemini_system_prompt_tag).toBe('identity')
    }
  })

  it('disables and annotates placement selector when strict_pure is active while preserving stored placement config', () => {
    const strictWithContentsCompat = {
      craggemini_persona_preset: 'official_full',
      craggemini_inbound_system_mode: 'strict_pure',
      craggemini_system_placement: 'contents',
    }
    const strictHtml = renderToStaticMarkup(
      <CragGeminiPanel compat={strictWithContentsCompat} onChange={() => {}} />
    )
    expect(strictHtml).toContain(
      'data-testid="google-placement-overridden-notice"'
    )
    expect(strictHtml).toContain('已被严格纯净覆盖')
    expect(strictHtml).toContain('已保留 · 已覆盖')
    expect(strictHtml).toMatch(
      /<button(?=[^>]*data-testid="google-system-placement-system_prompt_append")(?=[^>]*disabled="")(?=[^>]*aria-disabled="true")/
    )
    expect(strictHtml).toMatch(
      /<button(?=[^>]*data-testid="google-system-placement-contents")(?=[^>]*disabled="")(?=[^>]*aria-disabled="true")(?=[^>]*aria-checked="true")/
    )
    expect(strictHtml).not.toContain(
      'data-testid="google-contents-placement-callout"'
    )
    expect(strictHtml).not.toContain('&lt;system_prompt&gt;\n‹调用方')
    expect(strictHtml).not.toMatch(
      /crag|antigravity|libagy_bridge|modelapiinterface|ModelRequest|\bagy\b/i
    )

    // Guard against fake toggle + verify switching inboundMode preserves craggemini_system_placement
    const onChange = vi.fn()
    const strictTree = CragGeminiPanel({
      compat: strictWithContentsCompat,
      onChange,
    })
    const strictEls = elements(strictTree)
    const disabledAppendBtn = strictEls.find(
      (el) =>
        el.props['data-testid'] ===
        'google-system-placement-system_prompt_append'
    )
    expect(disabledAppendBtn?.props.disabled).toBe(true)
    ;(disabledAppendBtn!.props.onClick as () => void)()
    expect(onChange).not.toHaveBeenCalled()

    const defaultModeBtn = strictEls.find(
      (el) => el.props['data-testid'] === 'google-inbound-mode-default'
    )
    ;(defaultModeBtn!.props.onClick as () => void)()
    expect(onChange).toHaveBeenCalledWith({
      craggemini_persona_preset: 'official_full',
      craggemini_inbound_system_mode: 'default',
      craggemini_system_placement: 'contents',
    })

    // Raw JSON reflects contents placement and omits empty <system_prompt> shell under strict_pure
    const contentsJson = buildGoogleRawJsonPayload(
      'official_full',
      'Global note.',
      true,
      'default',
      [],
      'contents'
    )
    expect(contentsJson).toEqual({
      provider: 'google',
      mode: 'official_full',
      system_placement: 'contents',
      system_prompt: {
        official_base: '<Google 官方系统提示词与工作区规则（锁定原样）>',
        global_prompt: 'Global note.',
      },
      contents_attachment: {
        placement: 'first_user_message',
        wrapper: '<system_prompt>',
        text: '<system_prompt>\n‹调用方系统提示词›\n</system_prompt>',
      },
    })

    const strictContentsJson = buildGoogleRawJsonPayload(
      'official_full',
      'Global note.',
      true,
      'strict_pure',
      [],
      'contents'
    )
    expect(strictContentsJson).toEqual({
      provider: 'google',
      mode: 'official_full',
      inbound_system_mode: 'strict_pure',
      system_placement: 'contents',
      effective_placement: 'stripped',
      system_prompt: {
        official_base: '<Google 官方系统提示词与工作区规则（锁定原样）>',
        global_prompt: 'Global note.',
      },
    })
    expect('contents_attachment' in strictContentsJson).toBe(false)
    expect(JSON.stringify(contentsJson)).not.toMatch(
      /crag|antigravity|\bagy\b/i
    )
  })
})

const SAMPLE_WAF_CATALOG: GeminiWafCatalog = {
  version: '1',
  tracks: [
    {
      id: 'header',
      name: 'Header',
      scope: 'systemInstruction + leading user turns',
      code_protection: 'fenced_only',
      description: '剥离计费与遥测伪 Header 及客户端 SDK 介绍句。',
    },
    {
      id: 'system',
      name: 'System',
      scope: 'systemInstruction',
      code_protection: 'fenced_and_inline',
      description: '改写 Agent 工具指引与敏感特征短语。',
    },
    {
      id: 'anchored',
      name: 'Anchored',
      scope: '<system*> / <identity*> anchor blocks',
      code_protection: 'fenced_and_inline',
      description: '仅清洗锚定标签块，绝不触碰 <environment*>。',
    },
  ],
  rule_groups: [
    {
      id: 'billing_headers',
      track: 'header',
      title: '计费与遥测伪 Header',
      summary: '清理 CRAGGemini 账号通道中的计费归因首部行。',
      rule_ids: ['strip_billing_headers', 'strip_sdk_intro'],
      config_key: 'strip_billing_headers',
      channels: ['craggemini'],
    },
    {
      id: 'agent_guidelines',
      track: 'system',
      title: 'Agent 工具指引与语义改写',
      summary: '温和改写高频工具指引短语并保留指令语义。',
      rule_ids: ['rewrite_agent_guidelines'],
      config_key: 'rewrite_agent_guidelines',
      channels: ['craggemini'],
    },
    {
      id: 'google_direct_zero_antigravity_identity',
      track: 'invariant',
      title: 'Google API Key 直连豁免 WAF 与零 Antigravity 身份保证',
      summary:
        '直连通道完全豁免 WAF（原样透传），绝不注入 Antigravity 官方身份文案。',
      rule_ids: [],
      config_key: 'apply_to_google_direct',
      channels: ['google_direct'],
    },
  ],
  invariants: {
    google_direct_exempt: true,
    google_direct_zero_antigravity_identity: true,
    signed_thought_immutable: true,
    kv_cache_prefix_stable: true,
    fenced_code_protected: true,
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
      '行内 * 通配（不跨行），大小写不敏感；支持 \\n \\r \\t \\\\ \\* 转义。',
  },
  env_precedence: {
    text_data_url_mode: 'ABV_TEXT_DATA_URL_MODE',
    text_data_url_env_active: 'omit',
  },
  relationship_note:
    'WAF 429 前置净化（gemini.waf_sanitizer）在入站系统提示词策略（craggemini_inbound_system_mode / craggemini_system_prompt_rules）合并之后运行：仅作用于 CRAGGemini 账号通道；Google API Key 直连完全豁免 WAF（原样透传），绝不注入 Antigravity 身份。',
}

describe('Google WAF 429 sanitizer UI & validation', () => {
  it('renders backend SSOT catalog tracks, rule groups, direct-channel exemption badge (read-only), and env override cleanly without forbidden jargon', async () => {
    expect(DEFAULT_GEMINI_WAF_CONFIG.apply_to_google_direct).toBe(false)
    // Legacy saved apply_to_google_direct: true is always normalized to false
    expect(
      normalizeGeminiWafConfig({ apply_to_google_direct: true })
        .apply_to_google_direct
    ).toBe(false)

    const routing = {
      gemini: {
        waf_sanitizer: {
          enabled: true,
          text_data_url_mode: 'attach',
          apply_to_google_direct: true,
        },
      },
      gemini_waf_catalog: SAMPLE_WAF_CATALOG,
    }
    const config = geminiWafConfigFromRouting(routing)
    const catalog = geminiWafCatalogFromRouting(routing)
    expect(catalog).toEqual(SAMPLE_WAF_CATALOG)
    expect(config).toEqual(DEFAULT_GEMINI_WAF_CONFIG)
    expect(config.apply_to_google_direct).toBe(false)

    const panelHtml = renderToStaticMarkup(
      <CragGeminiPanel
        compat={{}}
        onChange={() => {}}
        wafConfig={config}
        wafCatalog={catalog}
        onWafConfigChange={() => {}}
      />
    )
    expect(panelHtml).toContain('data-testid="google-waf-sanitizer-section"')
    expect(panelHtml).toContain('data-testid="google-waf-direct-badge"')
    expect(panelHtml).toContain('Google API Key 直连已豁免 WAF（原样透传）')
    // Ordinary view shows Chinese core status summary and collapses advanced rules/catalog/test area by default
    expect(panelHtml).toContain('data-testid="google-waf-summary-ctf"')
    expect(panelHtml).toContain('安全测试声明：自动')
    expect(panelHtml).toContain('data-testid="google-waf-summary-data-url"')
    expect(panelHtml).toContain('超长编码文本（环境变量覆盖）：占位省略')
    expect(panelHtml).toContain('data-testid="google-waf-advanced-toggle"')
    expect(panelHtml).toContain('高级设置 / 规则详情')
    expect(panelHtml).not.toContain('data-testid="google-waf-advanced-panel"')
    expect(panelHtml).not.toContain('data-testid="google-waf-catalog-panel"')
    expect(panelHtml).not.toContain('data-testid="google-waf-preview-panel"')
    expect(panelHtml).not.toContain(
      'data-testid="google-waf-switch-apply_to_google_direct"'
    )
    expect(panelHtml).not.toMatch(
      /crag|antigravity|libagy_bridge|modelapiinterface|ModelRequest|\bagy\b/i
    )

    // Expanded advanced panel exposes detailed controls with Chinese enum labels (no raw attach/omit/auto/Data URL/Schema)
    const expandedPanelHtml = renderToStaticMarkup(
      <GoogleWafSanitizerPanel
        config={config}
        catalog={catalog}
        onChange={() => {}}
        defaultAdvancedOpen
      />
    )
    expect(expandedPanelHtml).toContain(
      'data-testid="google-waf-advanced-panel"'
    )
    expect(expandedPanelHtml).toContain(
      'data-testid="google-waf-direct-exempt-notice"'
    )
    expect(expandedPanelHtml).toMatch(
      /data-testid="google-waf-ctf-current-label"[^>]*>自动<\/span>/
    )
    expect(expandedPanelHtml).toContain(
      'data-testid="google-waf-data-url-env-badge"'
    )
    expect(expandedPanelHtml).toContain('环境变量覆盖：占位省略')
    expect(expandedPanelHtml).toContain(
      'data-testid="google-waf-preset-header"'
    )
    expect(expandedPanelHtml).toContain(
      'data-testid="google-waf-preset-fingerprint"'
    )
    expect(expandedPanelHtml).toContain('data-testid="google-waf-preset-tools"')
    expect(expandedPanelHtml).not.toContain('# Harness')
    expect(expandedPanelHtml).not.toContain('Data URL')
    expect(expandedPanelHtml).not.toContain('functionDeclarations')
    expect(expandedPanelHtml).not.toMatch(/\bSchema\b/)
    expect(expandedPanelHtml).not.toMatch(
      /crag|antigravity|libagy_bridge|modelapiinterface|ModelRequest|\bagy\b/i
    )

    // Draft validation problem auto-expands the advanced section so errors are never hidden behind a closed panel
    const autoExpandedInvalidHtml = renderToStaticMarkup(
      <GoogleWafAdvancedSection
        config={{
          ...config,
          custom_rules: [
            {
              id: 'waf-rule-1',
              label: '',
              enabled: true,
              scope: 'all',
              pattern: '',
              replacement: '',
            },
          ],
        }}
        catalog={catalog}
        onChange={() => {}}
      />
    )
    expect(autoExpandedInvalidHtml).toContain(
      'data-testid="google-waf-advanced-panel"'
    )
    expect(autoExpandedInvalidHtml).toContain(
      'data-testid="google-waf-rule-error-0"'
    )

    const catalogHtml = await renderStream(
      <GoogleWafCatalogSection catalog={catalog} config={config} defaultOpen />
    )
    expect(catalogHtml).toContain('role="tablist"')
    expect(catalogHtml).toContain('role="tabpanel"')
    expect(catalogHtml).toContain('id="google-waf-tabpanel-all"')
    expect(catalogHtml).toContain('id="google-waf-tabpanel-system"')
    expect(catalogHtml).toContain('hidden=""')
    expect(catalogHtml).toContain('data-testid="google-waf-catalog-panel"')
    expect(catalogHtml).toContain('data-testid="google-waf-track-header"')
    expect(catalogHtml).toContain('data-testid="google-waf-track-system"')
    expect(catalogHtml).toContain('data-testid="google-waf-track-anchored"')
    expect(catalogHtml).toContain(
      'data-testid="google-waf-group-billing_headers"'
    )
    expect(catalogHtml).toContain(
      'data-testid="google-waf-group-google_direct_zero_official_identity"'
    )
    expect(catalogHtml).toContain('已豁免（原样透传）')
    expect(catalogHtml).toContain('调用方系统提示词处理')
    expect(catalogHtml).not.toContain('账号通道 账号通道')
    expect(catalogHtml).toContain('保护围栏代码块')
    expect(catalogHtml).toContain('保护围栏与行内代码')
    expect(catalogHtml).toContain('Google API Key 直连已豁免 WAF（原样透传）')
    expect(catalogHtml).toContain('签名思考块不可变')
    expect(catalogHtml).toContain('首轮缓存前缀稳定')
    expect(catalogHtml).toContain('工具名与参数结构不可变')
    expect(catalogHtml).not.toMatch(
      /crag|antigravity|libagy_bridge|modelapiinterface|ModelRequest|\bagy\b/i
    )
  })

  it('updates core WAF toggles, CTF policy, and text_data_url_mode via onChange and reflects disabled master state', () => {
    const onChange = vi.fn()
    const panelTree = GoogleWafSanitizerPanel({
      config: DEFAULT_GEMINI_WAF_CONFIG,
      catalog: SAMPLE_WAF_CATALOG,
      onChange,
    })
    const masterSwitch = elements(panelTree).find(
      (el) => el.props['data-testid'] === 'google-waf-master-switch'
    )
    expect(masterSwitch).toBeDefined()
    ;(masterSwitch!.props.onCheckedChange as (v: boolean) => void)(false)
    expect(onChange).toHaveBeenLastCalledWith({
      ...DEFAULT_GEMINI_WAF_CONFIG,
      enabled: false,
    })

    const controlsTree = GoogleWafConfigControls({
      config: DEFAULT_GEMINI_WAF_CONFIG,
      catalog: SAMPLE_WAF_CATALOG,
      onChange,
    })
    const allControls = elements(controlsTree)

    const billingSwitch = allControls.find(
      (el) =>
        el.props['data-testid'] === 'google-waf-switch-strip_billing_headers'
    )
    expect(billingSwitch).toBeDefined()
    ;(billingSwitch!.props.onCheckedChange as (v: boolean) => void)(false)
    expect(onChange).toHaveBeenLastCalledWith({
      ...DEFAULT_GEMINI_WAF_CONFIG,
      strip_billing_headers: false,
    })

    // Direct channel switch is intentionally removed (Google API Key direct is unconditionally exempt)
    const directSwitch = allControls.find(
      (el) =>
        el.props['data-testid'] === 'google-waf-switch-apply_to_google_direct'
    )
    expect(directSwitch).toBeUndefined()

    const codemodeSwitch = allControls.find(
      (el) => el.props['data-testid'] === 'google-waf-switch-rewrite_codemode'
    )
    expect(codemodeSwitch).toBeDefined()
    ;(codemodeSwitch!.props.onCheckedChange as (v: boolean) => void)(false)
    expect(onChange).toHaveBeenLastCalledWith({
      ...DEFAULT_GEMINI_WAF_CONFIG,
      rewrite_codemode: false,
    })

    const ctfHarnessBtn = allControls.find(
      (el) => el.props['data-testid'] === 'google-waf-ctf-harness_only'
    )
    expect(ctfHarnessBtn).toBeDefined()
    ;(ctfHarnessBtn!.props.onClick as () => void)()
    expect(onChange).toHaveBeenLastCalledWith({
      ...DEFAULT_GEMINI_WAF_CONFIG,
      strip_ctf_policy: 'harness_only',
    })

    const dataUrlOmitBtn = allControls.find(
      (el) => el.props['data-testid'] === 'google-waf-data-url-omit'
    )
    expect(dataUrlOmitBtn).toBeDefined()
    ;(dataUrlOmitBtn!.props.onClick as () => void)()
    expect(onChange).toHaveBeenLastCalledWith({
      ...DEFAULT_GEMINI_WAF_CONFIG,
      text_data_url_mode: 'omit',
    })

    const disabledHtml = renderToStaticMarkup(
      <GoogleWafConfigControls
        config={{ ...DEFAULT_GEMINI_WAF_CONFIG, enabled: false }}
        catalog={SAMPLE_WAF_CATALOG}
        onChange={() => {}}
      />
    )
    expect(disabledHtml).toContain('data-testid="google-waf-disabled-banner"')
    expect(disabledHtml).toMatch(
      /<button(?=[^>]*data-testid="google-waf-switch-strip_billing_headers")(?=[^>]*disabled="")/
    )
  })

  it('adds, applies quick presets, edits, and deletes custom WAF replacement rules', () => {
    const onChange = vi.fn()
    const emptyTree = GoogleWafConfigControls({
      config: DEFAULT_GEMINI_WAF_CONFIG,
      catalog: SAMPLE_WAF_CATALOG,
      onChange,
    })
    const emptyEls = elements(emptyTree)

    // 1. Add blank custom rule
    const addBtn = emptyEls.find(
      (el) => el.props['data-testid'] === 'google-waf-add-rule-btn'
    )
    expect(addBtn).toBeDefined()
    ;(addBtn!.props.onClick as () => void)()
    expect(onChange).toHaveBeenLastCalledWith({
      ...DEFAULT_GEMINI_WAF_CONFIG,
      custom_rules: [
        {
          id: 'waf-rule-1',
          label: '',
          enabled: true,
          scope: 'all',
          pattern: '',
          replacement: '',
        },
      ],
    })

    // 2. Add rule via quick template preset ("删除自定义计费头")
    const presetHeaderBtn = emptyEls.find(
      (el) => el.props['data-testid'] === 'google-waf-preset-header'
    )
    expect(presetHeaderBtn).toBeDefined()
    ;(presetHeaderBtn!.props.onClick as () => void)()
    const afterPreset = onChange.mock.lastCall![0] as GeminiWafSanitizerConfig
    expect(afterPreset.custom_rules).toEqual([
      {
        id: 'waf-rule-1',
        label: '删除自定义计费头',
        enabled: true,
        scope: 'prompt',
        pattern: 'x-custom-billing-header: *',
        replacement: '',
      },
    ])

    // 3. Edit rule label, scope, pattern, replacement, enabled, then delete
    const populatedTree = GoogleWafConfigControls({
      config: afterPreset,
      catalog: SAMPLE_WAF_CATALOG,
      onChange,
    })
    const popEls = elements(populatedTree)

    const scopeToolsBtn = popEls.find(
      (el) => el.props['data-testid'] === 'google-waf-rule-scope-0-tools'
    )
    ;(scopeToolsBtn!.props.onClick as () => void)()
    expect(onChange.mock.lastCall![0].custom_rules[0].scope).toBe('tools')

    const patternInput = popEls.find(
      (el) => el.props['data-testid'] === 'google-waf-rule-pattern-0'
    )
    ;(
      patternInput!.props.onChange as (e: { target: { value: string } }) => void
    )({
      target: { value: 'custom-fingerprint *' },
    })
    expect(onChange.mock.lastCall![0].custom_rules[0].pattern).toBe(
      'custom-fingerprint *'
    )

    const replacementInput = popEls.find(
      (el) => el.props['data-testid'] === 'google-waf-rule-replacement-0'
    )
    ;(
      replacementInput!.props.onChange as (e: {
        target: { value: string }
      }) => void
    )({
      target: { value: 'neutral-assistant' },
    })
    expect(onChange.mock.lastCall![0].custom_rules[0].replacement).toBe(
      'neutral-assistant'
    )

    const enabledSwitch = popEls.find(
      (el) => el.props['data-testid'] === 'google-waf-rule-enabled-0'
    )
    ;(enabledSwitch!.props.onCheckedChange as (v: boolean) => void)(false)
    expect(onChange.mock.lastCall![0].custom_rules[0].enabled).toBe(false)

    const deleteBtn = popEls.find(
      (el) =>
        el.type === ConfirmRuleDeleteButton &&
        el.props.testId === 'google-waf-rule-delete-0'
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
    expect(deleteHtml).toContain('aria-label="删除第 1 条 WAF 规则"')
    expect(onChange).toHaveBeenCalledTimes(6)
    ;(deleteBtn!.props.onConfirm as () => void)()
    expect(onChange.mock.lastCall![0].custom_rules).toEqual([])

    const wafReplErrHtml = renderToStaticMarkup(
      <TooltipProvider>
        <GoogleWafConfigControls
          config={{
            ...DEFAULT_GEMINI_WAF_CONFIG,
            custom_rules: [
              {
                id: 'waf-repl-err',
                label: '',
                enabled: true,
                scope: 'all',
                pattern: 'foo*',
                replacement: 'y'.repeat(GEMINI_WAF_MAX_REPLACEMENT_LENGTH + 1),
              },
            ],
          }}
          catalog={SAMPLE_WAF_CATALOG}
          onChange={() => {}}
        />
      </TooltipProvider>
    )
    expect(wafReplErrHtml).toMatch(
      /data-testid="google-waf-rule-pattern-0"(?![^>]*aria-invalid="true")/
    )
    expect(wafReplErrHtml).toMatch(
      /data-testid="google-waf-rule-replacement-0"[^>]*aria-invalid="true"[^>]*aria-describedby="google-waf-rule-error-0"/
    )
  })

  it('validates custom WAF rules (empty, pure wildcard vs escaped star, length limits, max 64, duplicate IDs)', () => {
    expect(isGeminiWafPureWildcardPattern('*')).toBe(true)
    expect(isGeminiWafPureWildcardPattern('***')).toBe(true)
    expect(isGeminiWafPureWildcardPattern('\\*')).toBe(false)
    expect(isGeminiWafPureWildcardPattern('foo*')).toBe(false)

    expect(
      geminiWafConfigProblem({
        custom_rules: [
          {
            id: 'waf-rule-1',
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
      geminiWafConfigProblem({
        custom_rules: [
          {
            id: 'waf-rule-1',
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
      geminiWafConfigProblem({
        custom_rules: [
          {
            id: 'waf-rule-1',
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
      geminiWafConfigProblem({
        custom_rules: [
          {
            id: 'waf-rule-1',
            label: 'a'.repeat(GEMINI_WAF_MAX_LABEL_LENGTH + 1),
            enabled: true,
            scope: 'all',
            pattern: 'ok',
            replacement: '',
          },
        ],
      })
    ).toContain(`备注超过 ${GEMINI_WAF_MAX_LABEL_LENGTH}`)

    expect(
      geminiWafConfigProblem({
        custom_rules: [
          {
            id: 'waf-rule-1',
            label: '',
            enabled: true,
            scope: 'all',
            pattern: 'x'.repeat(GEMINI_WAF_MAX_PATTERN_LENGTH + 1),
            replacement: '',
          },
        ],
      })
    ).toContain(`匹配模式超过 ${GEMINI_WAF_MAX_PATTERN_LENGTH}`)

    expect(
      geminiWafConfigProblem({
        custom_rules: [
          {
            id: 'waf-rule-1',
            label: '',
            enabled: true,
            scope: 'all',
            pattern: 'ok',
            replacement: 'r'.repeat(GEMINI_WAF_MAX_REPLACEMENT_LENGTH + 1),
          },
        ],
      })
    ).toContain(`替换内容超过 ${GEMINI_WAF_MAX_REPLACEMENT_LENGTH}`)

    expect(
      geminiWafConfigProblem({
        custom_rules: [
          {
            id: 'dup-id',
            label: '',
            enabled: true,
            scope: 'all',
            pattern: 'a',
            replacement: '',
          },
          {
            id: 'dup-id',
            label: '',
            enabled: true,
            scope: 'all',
            pattern: 'b',
            replacement: '',
          },
        ],
      })
    ).toContain('ID 重复')

    const tooMany = Array.from(
      { length: GEMINI_WAF_MAX_RULES + 1 },
      (_, i) => ({
        id: `waf-rule-${i + 1}`,
        label: '',
        enabled: true,
        scope: 'all' as const,
        pattern: `pat-${i}`,
        replacement: '',
      })
    )
    expect(geminiWafConfigProblem({ custom_rules: tooMany })).toContain(
      `最多 ${GEMINI_WAF_MAX_RULES} 条`
    )

    // Inline row error renders for invalid draft rule
    const invalidHtml = renderToStaticMarkup(
      <GoogleWafConfigControls
        config={{
          ...DEFAULT_GEMINI_WAF_CONFIG,
          custom_rules: [
            {
              id: 'waf-rule-1',
              label: '',
              enabled: true,
              scope: 'all',
              pattern: '',
              replacement: '',
            },
          ],
        }}
        catalog={SAMPLE_WAF_CATALOG}
        onChange={() => {}}
      />
    )
    expect(invalidHtml).toContain('data-testid="google-waf-rule-error-0"')
    expect(invalidHtml).toContain('匹配模式不能为空')
  })

  it('renders Dry-Run preview hit rule badges, custom match chips, before/after diff, direct-channel exemption passthrough, and blocks preview on invalid draft', () => {
    const previewResult: GeminiWafPreviewResponse = {
      read_only: true,
      channel: 'craggemini',
      normalization_mode: 'auto',
      effective_config: DEFAULT_GEMINI_WAF_CONFIG,
      before: {
        prompt: 'x-custom-billing-header: secret\nHello workspace',
        user_message: '',
        tool_description: 'Always invoke read_file automatically',
      },
      after: {
        prompt: 'Hello workspace',
        user_message: '',
        tool_description: 'Use read_file when needed',
      },
      changed: true,
      prompt_changed: true,
      user_message_changed: false,
      tool_description_changed: true,
      rules_applied: ['strip_billing_headers', 'waf_custom:waf-rule-1'],
      custom_matches: [
        {
          id: 'waf-rule-1',
          label: '删除伪 Header 行',
          scope: 'prompt',
          match_count: 1,
          locations: ['prompt'],
        },
      ],
      invariants: {
        antigravity_identity_injected: false,
        tool_name_untouched: true,
        tool_schema_untouched: true,
      },
    }

    const resultHtml = renderToStaticMarkup(
      <GoogleWafPreviewResultView result={previewResult} />
    )
    expect(resultHtml).toContain('data-testid="google-waf-preview-result"')
    expect(resultHtml).toContain('已触发净化改写')
    expect(resultHtml).toContain('未注入官方身份文案')
    expect(resultHtml).toContain('strip_billing_headers')
    expect(resultHtml).toContain('waf_custom:waf-rule-1')
    expect(resultHtml).toContain('删除伪 Header 行')
    expect(resultHtml).toContain('命中 1 次')
    expect(resultHtml).toContain(
      'data-testid="google-waf-preview-before-prompt"'
    )
    expect(resultHtml).toContain(
      'data-testid="google-waf-preview-after-prompt"'
    )
    expect(resultHtml).toContain('x-custom-billing-header: secret')
    expect(resultHtml).toContain('Hello workspace')
    expect(resultHtml).toContain('data-testid="google-waf-preview-before-tool"')
    expect(resultHtml).toContain('data-testid="google-waf-preview-after-tool"')
    expect(resultHtml).not.toMatch(
      /crag|antigravity|libagy_bridge|modelapiinterface|ModelRequest|\bagy\b/i
    )

    // Google API Key direct channel preview renders explicit WAF exemption & 100% passthrough
    const directPassthroughResult: GeminiWafPreviewResponse = {
      read_only: true,
      channel: 'google_direct',
      normalization_mode: 'auto',
      effective_config: DEFAULT_GEMINI_WAF_CONFIG,
      before: {
        prompt: 'x-anthropic-billing-header: cc_version=2.1\nRaw prompt',
        user_message: '',
        tool_description: 'Raw tool description',
      },
      after: {
        prompt: 'x-anthropic-billing-header: cc_version=2.1\nRaw prompt',
        user_message: '',
        tool_description: 'Raw tool description',
      },
      changed: false,
      prompt_changed: false,
      user_message_changed: false,
      tool_description_changed: false,
      rules_applied: [],
      custom_matches: [],
      invariants: {
        antigravity_identity_injected: false,
        tool_name_untouched: true,
        tool_schema_untouched: true,
      },
    }
    const directResultHtml = renderToStaticMarkup(
      <GoogleWafPreviewDrawer
        config={DEFAULT_GEMINI_WAF_CONFIG}
        catalog={SAMPLE_WAF_CATALOG}
        defaultOpen
        defaultChannel='google_direct'
        initialResult={directPassthroughResult}
      />
    )
    expect(directResultHtml).toContain(
      'data-testid="google-waf-preview-direct-exempt-hint"'
    )
    expect(directResultHtml).toContain('已豁免 WAF（原样透传）')
    expect(directResultHtml).toContain(
      'Google API Key 直连已豁免 WAF，所有内容保持原样透传。'
    )
    expect(directResultHtml).not.toMatch(
      /crag|antigravity|libagy_bridge|modelapiinterface|ModelRequest|\bagy\b/i
    )

    const invalidPreviewDrawerHtml = renderToStaticMarkup(
      <GoogleWafPreviewDrawer
        config={{
          ...DEFAULT_GEMINI_WAF_CONFIG,
          custom_rules: [
            {
              id: 'waf-rule-1',
              label: '',
              enabled: true,
              scope: 'all',
              pattern: '*',
              replacement: '',
            },
          ],
        }}
        catalog={SAMPLE_WAF_CATALOG}
        defaultOpen
      />
    )
    expect(invalidPreviewDrawerHtml).toContain(
      'data-testid="google-waf-preview-panel"'
    )
    expect(invalidPreviewDrawerHtml).toContain('请先修正规则校验错误再预览')
    expect(invalidPreviewDrawerHtml).toMatch(
      /<button(?=[^>]*data-testid="google-waf-run-preview-btn")(?=[^>]*disabled="")/
    )
    expect(invalidPreviewDrawerHtml).not.toMatch(
      /crag|antigravity|libagy_bridge|modelapiinterface|ModelRequest|\bagy\b/i
    )
  })

  it('posts draft WAF config (including unsaved custom_rules) to POST /api/panel/gemini/waf-sanitizer/preview', async () => {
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

    const mockResponse: GeminiWafPreviewResponse = {
      read_only: true,
      channel: 'craggemini',
      normalization_mode: 'auto',
      effective_config: {
        ...DEFAULT_GEMINI_WAF_CONFIG,
        custom_rules: [
          {
            id: 'waf-rule-1',
            label: 'Unsaved Rule',
            enabled: true,
            scope: 'prompt',
            pattern: 'secret-header: *',
            replacement: '',
          },
        ],
      },
      before: {
        prompt: 'secret-header: abc\nkeep',
        user_message: '',
        tool_description: '',
      },
      after: {
        prompt: 'keep',
        user_message: '',
        tool_description: '',
      },
      changed: true,
      prompt_changed: true,
      user_message_changed: false,
      tool_description_changed: false,
      rules_applied: ['waf_custom_rule', 'waf_custom:waf-rule-1'],
      custom_matches: [
        {
          id: 'waf-rule-1',
          label: 'Unsaved Rule',
          scope: 'prompt',
          match_count: 1,
          locations: ['prompt'],
        },
      ],
      invariants: {
        antigravity_identity_injected: false,
        tool_name_untouched: true,
        tool_schema_untouched: true,
      },
    }

    const fetchMock = vi.fn(
      async () =>
        new Response(JSON.stringify({ ok: true, data: mockResponse }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        })
    )
    vi.stubGlobal('fetch', fetchMock)

    try {
      const result = await previewGeminiWafSanitizer({
        channel: 'craggemini',
        normalization_mode: 'auto',
        prompt: 'secret-header: abc\nkeep',
        config: mockResponse.effective_config,
      })
      expect(result).toEqual(mockResponse)
      expect(fetchMock).toHaveBeenCalledTimes(1)
      const [url, init] = fetchMock.mock.calls[0] as unknown as [
        string,
        RequestInit,
      ]
      expect(url).toBe('/api/panel/gemini/waf-sanitizer/preview')
      expect(init.method).toBe('POST')
      const sent = JSON.parse(String(init.body))
      expect(sent.config.custom_rules[0].pattern).toBe('secret-header: *')
    } finally {
      vi.unstubAllGlobals()
    }
  })

  it('wires roving keyboard navigation on CragGeminiPanel radiogroups and destructive-outline rule delete', () => {
    const onChange = vi.fn()
    const tree = CragGeminiPanel({
      compat: {
        craggemini_persona_preset: 'official_full',
        craggemini_inbound_system_mode: 'keyword_replace',
        craggemini_system_placement: 'system_prompt_append',
        craggemini_system_prompt_rules: [
          {
            id: 'r1',
            enabled: true,
            pattern: 'foo',
            match_type: 'literal',
            action: 'remove',
            replacement: '',
            case_sensitive: false,
          },
        ],
      },
      onChange,
    })
    const els = elements(tree)
    const appendRadio = els.find(
      (el) =>
        el.props['data-testid'] ===
        'google-system-placement-system_prompt_append'
    )
    expect(appendRadio?.props.tabIndex).toBe(0)
    const preventDefault = vi.fn()
    const focus0 = vi.fn()
    const focus1 = vi.fn()
    ;(appendRadio!.props.onKeyDown as (e: unknown) => void)({
      key: 'ArrowRight',
      preventDefault,
      currentTarget: {
        parentElement: {
          querySelectorAll: () => [{ focus: focus0 }, { focus: focus1 }],
        },
      },
    })
    expect(preventDefault).toHaveBeenCalled()
    expect(focus0).toHaveBeenCalledTimes(1)
    expect(focus1).not.toHaveBeenCalled()
    expect(onChange).toHaveBeenCalledWith(
      expect.objectContaining({ craggemini_system_placement: 'contents' })
    )

    const delBtn = els.find(
      (el) =>
        el.type === ConfirmRuleDeleteButton &&
        el.props.ariaLabel === '删除第 1 条规则'
    )
    expect(delBtn).toBeDefined()
    const delBtnHtml = renderToStaticMarkup(
      <TooltipProvider>
        <ConfirmRuleDeleteButton
          {...(delBtn!.props as Parameters<typeof ConfirmRuleDeleteButton>[0])}
        />
      </TooltipProvider>
    )
    expect(delBtnHtml).toContain('border-destructive')

    const panelHtml = renderToStaticMarkup(
      <TooltipProvider>
        <CragGeminiPanel
          compat={{
            craggemini_persona_preset: 'official_full',
            craggemini_inbound_system_mode: 'keyword_replace',
            craggemini_system_prompt: 'z'.repeat(
              CRAGGEMINI_SYSTEM_PROMPT_MAX + 1
            ),
            craggemini_system_prompt_rules: [
              {
                id: 'r1',
                enabled: true,
                pattern: 'foo',
                match_type: 'literal',
                action: 'remove',
                replacement: '',
                case_sensitive: false,
              },
            ],
          }}
          onChange={() => {}}
        />
      </TooltipProvider>
    )
    expect(panelHtml).toContain('id="google-mode-panel-official_full"')
    expect(panelHtml).toContain('id="google-mode-panel-zero"')
    expect(panelHtml).toContain('id="google-global-system-prompt-error"')
    expect(panelHtml).toContain(
      'aria-describedby="google-global-system-prompt-error"'
    )
    expect(panelHtml).toContain(
      'aria-label="上移第 1 条规则（已是第一条，无法上移）"'
    )
  })
})
