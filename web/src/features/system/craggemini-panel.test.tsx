import { Children, isValidElement, type ReactNode } from 'react'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { TooltipProvider } from '@/components/ui/tooltip'
import { CragGeminiPanel } from './craggemini-panel'
import {
  CRAGGEMINI_CUSTOM_AGENT_PROFILE_DEFAULT,
  CRAGGEMINI_RULE_MAX_COUNT,
  CRAGGEMINI_SYSTEM_PROMPT_MAX,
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
} from './google-prompt'
import {
  ConfirmClearPromptButton,
  ConfirmRuleDeleteButton,
} from './rule-helpers'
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

describe('Google system prompt panel keyboard & delete buttons', () => {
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
