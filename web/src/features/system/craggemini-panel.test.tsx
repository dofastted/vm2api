import { Children, isValidElement, type ReactNode } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import {
  CragGeminiPanel,
  GoogleReplacementRulesSection,
} from './craggemini-panel'
import {
  CRAGGEMINI_REPLACEMENT_PATTERN_MAX,
  CRAGGEMINI_REPLACEMENT_RULES_MAX,
  CRAGGEMINI_REPLACEMENT_VALUE_MAX,
  CRAGGEMINI_SYSTEM_PROMPT_MAX,
  applyCragGeminiReplacementRulesPreview,
  buildGoogleRawJsonPayload,
  cragGeminiGlobalPromptFromCompat,
  cragGeminiInboundSystemPlacementFromCompat,
  cragGeminiPersonaFromCompat,
  cragGeminiPromptProblem,
  cragGeminiReplacementRulesEnabledFromCompat,
  cragGeminiReplacementRulesFromCompat,
  createBlankCragGeminiReplacementRule,
  mergeImportedReplacementRules,
  parseReplacementRulesJson,
  validateCragGeminiReplacementRule,
  type CragGeminiReplacementRule,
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
    expect(html).toContain('保留在 system')
    expect(html).toContain('用户下方附件')
    expect(html).toContain('剥离第三方 system')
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
      inbound_system_placement: 'system',
      system_prompt: {
        official_base: '<Google 官方系统提示词与工作区规则（锁定原样）>',
        global_prompt: 'Be terse.',
        caller_system: '‹调用方 system›',
      },
    })
    expect(JSON.stringify(payload)).not.toMatch(/crag|antigravity|\bagy\b/i)

    const attachedPayload = buildGoogleRawJsonPayload(
      'official_full',
      'Be terse.',
      true,
      'user_attachment'
    )
    expect(attachedPayload).toEqual({
      provider: 'google',
      mode: 'official_full',
      inbound_system_placement: 'user_attachment',
      system_prompt: {
        official_base: '<Google 官方系统提示词与工作区规则（锁定原样）>',
        global_prompt: 'Be terse.',
      },
      user_attachment:
        '<attached_system_prompt>\n‹调用方 system›\n</attached_system_prompt>',
    })
    expect(JSON.stringify(attachedPayload)).not.toMatch(
      /crag|antigravity|\bagy\b/i
    )

    const strippedPayload = buildGoogleRawJsonPayload(
      'official_full',
      'Be terse.',
      true,
      'strip'
    )
    expect(strippedPayload).toEqual({
      provider: 'google',
      mode: 'official_full',
      inbound_system_placement: 'strip',
      system_prompt: {
        official_base: '<Google 官方系统提示词与工作区规则（锁定原样）>',
        global_prompt: 'Be terse.',
      },
    })
    expect(JSON.stringify(strippedPayload)).not.toMatch(
      /crag|antigravity|\bagy\b/i
    )
  })

  it('normalizes all 3 craggemini_inbound_system_placement modes and updates selector and preview', () => {
    expect(cragGeminiInboundSystemPlacementFromCompat(undefined)).toBe('system')
    expect(
      cragGeminiInboundSystemPlacementFromCompat({
        craggemini_inbound_system_placement: 'system',
      })
    ).toBe('system')
    expect(
      cragGeminiInboundSystemPlacementFromCompat({
        craggemini_inbound_system_placement: 'user_attachment',
      })
    ).toBe('user_attachment')
    expect(
      cragGeminiInboundSystemPlacementFromCompat({
        craggemini_inbound_system_placement: 'user-attachment',
      })
    ).toBe('user_attachment')
    expect(
      cragGeminiInboundSystemPlacementFromCompat({
        craggemini_inbound_system_placement: 'attachment',
      })
    ).toBe('user_attachment')
    expect(
      cragGeminiInboundSystemPlacementFromCompat({
        craggemini_inbound_system_placement: 'strip',
      })
    ).toBe('strip')
    expect(
      cragGeminiInboundSystemPlacementFromCompat({
        craggemini_inbound_system_placement: 'remove',
      })
    ).toBe('strip')
    expect(
      cragGeminiInboundSystemPlacementFromCompat({
        craggemini_inbound_system_placement: 'drop',
      })
    ).toBe('strip')
    expect(
      cragGeminiInboundSystemPlacementFromCompat({
        craggemini_inbound_system_placement: 'none',
      })
    ).toBe('strip')
    expect(
      cragGeminiInboundSystemPlacementFromCompat({
        craggemini_inbound_system_placement: 'unknown',
      })
    ).toBe('system')

    const onChange = vi.fn()
    const tree = CragGeminiPanel({
      compat: { craggemini_persona_preset: 'official_full' },
      onChange,
    })
    const placementTabs = elements(tree).find(
      (el) =>
        el.type === SlidingTabs && el.props.ariaLabel === '入站 system 落位方式'
    )
    expect(placementTabs).toBeDefined()
    expect(placementTabs!.props.value).toBe('system')

    const changePlacement = placementTabs!.props.onChange as (
      next: 'system' | 'user_attachment' | 'strip'
    ) => void
    changePlacement('user_attachment')
    expect(onChange).toHaveBeenCalledWith({
      craggemini_persona_preset: 'official_full',
      craggemini_inbound_system_placement: 'user_attachment',
    })
    changePlacement('strip')
    expect(onChange).toHaveBeenCalledWith({
      craggemini_persona_preset: 'official_full',
      craggemini_inbound_system_placement: 'strip',
    })
    changePlacement('system')
    expect(onChange).toHaveBeenCalledWith({
      craggemini_persona_preset: 'official_full',
      craggemini_inbound_system_placement: 'system',
    })

    const htmlOfficialAttach = renderToStaticMarkup(
      <CragGeminiPanel
        compat={{
          craggemini_persona_preset: 'official_full',
          craggemini_inbound_system_placement: 'user_attachment',
        }}
        onChange={() => {}}
      />
    )
    expect(htmlOfficialAttach).toContain('user · 附件文本追加（用户消息下方）')
    expect(htmlOfficialAttach).toContain('&lt;attached_system_prompt&gt;')
    expect(htmlOfficialAttach).not.toMatch(/crag|antigravity|\bagy\b/i)

    const htmlZeroAttach = renderToStaticMarkup(
      <CragGeminiPanel
        compat={{
          craggemini_persona_preset: 'zero',
          craggemini_inbound_system_placement: 'user_attachment',
        }}
        onChange={() => {}}
      />
    )
    expect(htmlZeroAttach).toContain('用户下方附件追加')
    expect(htmlZeroAttach).not.toContain('调用方原样直通')
    expect(htmlZeroAttach).toContain('user · 附件文本追加（用户消息下方）')
    expect(htmlZeroAttach).not.toMatch(/crag|antigravity|\bagy\b/i)

    const htmlOfficialStrip = renderToStaticMarkup(
      <CragGeminiPanel
        compat={{
          craggemini_persona_preset: 'official_full',
          craggemini_inbound_system_placement: 'strip',
        }}
        onChange={() => {}}
      />
    )
    expect(htmlOfficialStrip).toContain(
      'data-testid="google-caller-stripped-notice"'
    )
    expect(htmlOfficialStrip).toContain('已剥离（不发送）')
    expect(htmlOfficialStrip).not.toContain('‹调用方 system›')
    expect(htmlOfficialStrip).not.toMatch(/crag|antigravity|\bagy\b/i)

    const htmlZeroStrip = renderToStaticMarkup(
      <CragGeminiPanel
        compat={{
          craggemini_persona_preset: 'zero',
          craggemini_inbound_system_placement: 'strip',
        }}
        onChange={() => {}}
      />
    )
    expect(htmlZeroStrip).toContain('data-testid="google-zero-callout"')
    expect(htmlZeroStrip).toContain('已剥离（不发送）')
    expect(htmlZeroStrip).toContain('已剥离调用方提示词且全局系统提示词为空')
    expect(htmlZeroStrip).not.toContain('‹调用方 system›')
    expect(htmlZeroStrip).not.toMatch(/crag|antigravity|\bagy\b/i)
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

  it('starts blank by default for replacement rules with no hardcoded presets and clean Google copy', () => {
    expect(cragGeminiReplacementRulesEnabledFromCompat(undefined)).toBe(false)
    expect(cragGeminiReplacementRulesFromCompat(undefined)).toEqual([])
    expect(
      cragGeminiReplacementRulesEnabledFromCompat({
        craggemini_replacement_rules_enabled: true,
      })
    ).toBe(true)

    const html = renderToStaticMarkup(
      <CragGeminiPanel compat={{}} onChange={() => {}} />
    )
    expect(html).toContain('提示词与内容替换规则（仅 Google 模型）')
    expect(html).toContain('data-testid="google-replacement-rules-empty"')
    expect(html).toContain('当前没有替换规则')
    expect(html).toContain('+ 追加规则')
    expect(html).toContain('JSON 导入')
    expect(html).not.toContain('data-testid="google-replacement-rule-row"')
    expect(html).not.toContain('data-testid="google-preview-sample-user"')
    expect(html).not.toMatch(
      /crag|antigravity|libagy_bridge|modelapiinterface|ModelRequest|\bagy\b/i
    )
  })

  it('appends a blank system/literal rule and toggles master enabled switch via onChange', () => {
    const onChange = vi.fn()
    const tree = CragGeminiPanel({
      compat: {
        craggemini_replacement_rules_enabled: false,
        craggemini_replacement_rules: [],
      },
      onChange,
    })
    const sectionEl = elements(tree).find(
      (el) => el.type === GoogleReplacementRulesSection
    )
    expect(sectionEl).toBeDefined()

    const onToggleEnabled = sectionEl!.props.onToggleEnabled as (
      next: boolean
    ) => void
    onToggleEnabled(true)
    expect(onChange).toHaveBeenCalledWith({
      craggemini_replacement_rules_enabled: true,
      craggemini_replacement_rules: [],
    })

    const onRulesChange = sectionEl!.props.onRulesChange as (
      next: CragGeminiReplacementRule[]
    ) => void
    const blank = createBlankCragGeminiReplacementRule()
    expect(blank).toEqual({
      id: 'rule-1',
      enabled: true,
      scope: 'system',
      mode: 'literal',
      pattern: '',
      flags: 'g',
      replacement: '',
    })
    onRulesChange([blank])
    expect(onChange).toHaveBeenCalledWith({
      craggemini_replacement_rules_enabled: false,
      craggemini_replacement_rules: [blank],
    })
  })

  it('supports JSON append import vs overwrite import for canonical and shorthand formats', () => {
    const existing: CragGeminiReplacementRule[] = [
      {
        id: 'rule-1',
        enabled: true,
        scope: 'system',
        mode: 'literal',
        pattern: 'old-brand',
        flags: 'g',
        replacement: 'new-brand',
      },
    ]

    const shorthandJson = JSON.stringify({
      rules: [
        { scope: '提示词', find: 'Alpha', replace: 'Beta' },
        {
          scope: '全部',
          find: '(hello)\\s+world',
          replace: '$1 gemini',
          is_regex: true,
          note: 'greeting rewrite',
        },
      ],
    })

    const parsed = parseReplacementRulesJson(shorthandJson)
    expect(parsed.ok).toBe(true)
    if (parsed.ok) {
      expect(parsed.rules).toHaveLength(2)
      expect(parsed.rules[0]).toMatchObject({
        scope: 'system',
        mode: 'literal',
        pattern: 'Alpha',
        flags: 'g',
        replacement: 'Beta',
        enabled: true,
      })
      expect(parsed.rules[1]).toMatchObject({
        scope: 'all',
        mode: 'regex',
        pattern: '(hello)\\s+world',
        flags: 'gi',
        replacement: '$1 gemini',
        note: 'greeting rewrite',
      })
    }

    const appended = mergeImportedReplacementRules(
      existing,
      shorthandJson,
      'append'
    )
    expect(appended.ok).toBe(true)
    if (appended.ok) {
      expect(appended.importedCount).toBe(2)
      expect(appended.rules).toHaveLength(3)
      expect(appended.rules[0].pattern).toBe('old-brand')
      expect(appended.rules[1].id).toBe('rule-2')
      expect(appended.rules[2].id).toBe('rule-3')
    }

    const canonicalArrayJson = JSON.stringify([
      {
        id: 'custom-1',
        enabled: true,
        scope: 'all',
        mode: 'wildcard',
        pattern: 'secret-*',
        flags: 'gi',
        replacement: '[REDACTED]',
      },
    ])
    const overwritten = mergeImportedReplacementRules(
      existing,
      canonicalArrayJson,
      'overwrite'
    )
    expect(overwritten.ok).toBe(true)
    if (overwritten.ok) {
      expect(overwritten.importedCount).toBe(1)
      expect(overwritten.rules).toHaveLength(1)
      expect(overwritten.rules[0]).toMatchObject({
        id: 'custom-1',
        scope: 'all',
        mode: 'wildcard',
        pattern: 'secret-*',
        replacement: '[REDACTED]',
      })
    }

    // Rejects invalid JSON, invalid regex, and >64 cap on append
    expect(parseReplacementRulesJson('{bad json').ok).toBe(false)
    expect(
      parseReplacementRulesJson(
        JSON.stringify([{ scope: 'system', mode: 'regex', pattern: '(a+)+' }])
      ).ok
    ).toBe(false)
    const fullList = Array.from(
      { length: CRAGGEMINI_REPLACEMENT_RULES_MAX },
      (_, idx) => ({
        id: `r-${idx + 1}`,
        enabled: true,
        scope: 'system' as const,
        mode: 'literal' as const,
        pattern: `p${idx}`,
        flags: 'g',
        replacement: 'x',
      })
    )
    const overflow = mergeImportedReplacementRules(
      fullList,
      canonicalArrayJson,
      'append'
    )
    expect(overflow.ok).toBe(false)
  })

  it('applies literal, wildcard, and regex replacements with system vs all scope in preview runner', () => {
    const rules: CragGeminiReplacementRule[] = [
      {
        id: 'r1',
        enabled: true,
        scope: 'system',
        mode: 'literal',
        pattern: 'Claude',
        flags: 'g',
        replacement: 'Gemini',
      },
      {
        id: 'r2',
        enabled: true,
        scope: 'system',
        mode: 'wildcard',
        pattern: 'token:*',
        flags: 'gi',
        replacement: 'token:[hidden]',
      },
      {
        id: 'r3',
        enabled: true,
        scope: 'all',
        mode: 'regex',
        pattern: '(约定)(分析)',
        flags: 'g',
        replacement: '$1并严格$2（$& / $$）',
      },
      {
        id: 'r4',
        enabled: false,
        scope: 'all',
        mode: 'literal',
        pattern: '简明',
        flags: 'g',
        replacement: '冗长',
      },
    ]

    const sysOut = applyCragGeminiReplacementRulesPreview(
      'Claude says token:abc123\nsecond line 约定分析',
      rules,
      'system'
    )
    expect(sysOut).toBe(
      'Gemini says token:[hidden]\nsecond line 约定并严格分析（约定分析 / $）'
    )

    // targetScope 'all' (user messages) only runs scope:'all' rules, not scope:'system'
    const userOut = applyCragGeminiReplacementRulesPreview(
      'Claude token:abc123 请按照系统约定分析并输出简明结论',
      rules,
      'all'
    )
    expect(userOut).toBe(
      'Claude token:abc123 请按照系统约定并严格分析（约定分析 / $）并输出简明结论'
    )

    // Parity with Node/Go: $' and $` remain literal instead of JS special expansions
    const literalDollarOut = applyCragGeminiReplacementRulesPreview(
      'prefix target suffix',
      [
        {
          id: 'r-dollar',
          enabled: true,
          scope: 'system',
          mode: 'regex',
          pattern: '(target)',
          flags: 'g',
          replacement: "$1/$'/$`/$&/$$",
        },
      ],
      'system'
    )
    expect(literalDollarOut).toBe("prefix target/$'/$`/target/$ suffix")
  })

  it('validates invalid regex, ReDoS patterns, and length/count limits in validateCragGeminiReplacementRule and cragGeminiPromptProblem', () => {
    expect(
      validateCragGeminiReplacementRule({
        mode: 'literal',
        pattern: '',
        replacement: '',
      })
    ).toBeTruthy()
    expect(
      validateCragGeminiReplacementRule({
        mode: 'literal',
        pattern: 'a'.repeat(CRAGGEMINI_REPLACEMENT_PATTERN_MAX + 1),
        replacement: '',
      })
    ).toBeTruthy()
    expect(
      validateCragGeminiReplacementRule({
        mode: 'literal',
        pattern: 'ok',
        replacement: 'b'.repeat(CRAGGEMINI_REPLACEMENT_VALUE_MAX + 1),
      })
    ).toBeTruthy()

    // Lookarounds, backreferences, nested quantifiers, empty-matching regex
    const dangerousPatterns = [
      '(?=foo)bar',
      '(?!foo)bar',
      '(?<=foo)bar',
      '(?<!foo)bar',
      '(foo)\\1',
      '(?<name>foo)\\k<name>',
      '(?<name>foo)',
      '(a+)+',
      '(a|aa)+',
      '.*foo.*',
      'a*',
      '[unclosed',
    ]
    for (const pattern of dangerousPatterns) {
      expect(
        validateCragGeminiReplacementRule({
          mode: 'regex',
          pattern,
          flags: 'gi',
          replacement: 'x',
        }),
        `expected pattern to be rejected: ${pattern}`
      ).toBeTruthy()
    }

    // Wildcard matching empty string
    expect(
      validateCragGeminiReplacementRule({
        mode: 'wildcard',
        pattern: '*',
        flags: 'gi',
        replacement: 'x',
      })
    ).toBeTruthy()

    // Invalid scope, mode, id length
    expect(
      validateCragGeminiReplacementRule({
        scope: 'invalid' as 'system',
        mode: 'literal',
        pattern: 'ok',
        replacement: '',
      })
    ).toBeTruthy()
    expect(
      validateCragGeminiReplacementRule({
        scope: 'system',
        mode: 'glob' as 'literal',
        pattern: 'ok',
        replacement: '',
      })
    ).toBeTruthy()
    expect(
      validateCragGeminiReplacementRule({
        id: 'x'.repeat(65),
        scope: 'system',
        mode: 'literal',
        pattern: 'ok',
        replacement: '',
      })
    ).toBeTruthy()

    // cragGeminiPromptProblem blocks SaveBar when any rule is invalid (even if master switch is off)
    const problem = cragGeminiPromptProblem({
      craggemini_replacement_rules_enabled: false,
      craggemini_replacement_rules: [
        {
          id: 'bad-1',
          enabled: true,
          scope: 'system',
          mode: 'regex',
          pattern: '(a+)+',
          flags: 'gi',
          replacement: 'x',
        },
      ],
    })
    expect(problem).toContain('第 1 条 Google 替换规则无效')
    expect(problem).not.toMatch(/crag/i)

    // >64 rules blocked
    const tooMany = cragGeminiPromptProblem({
      craggemini_replacement_rules: Array.from(
        { length: CRAGGEMINI_REPLACEMENT_RULES_MAX + 1 },
        (_, i) => ({
          id: `r-${i}`,
          enabled: true,
          scope: 'system',
          mode: 'literal',
          pattern: 'x',
          flags: 'g',
          replacement: 'y',
        })
      ),
    })
    expect(tooMany).toContain(`${CRAGGEMINI_REPLACEMENT_RULES_MAX}`)
  })

  it('previews replacement rules combined with user_attachment and sample user message for scope all', () => {
    const rules: CragGeminiReplacementRule[] = [
      {
        id: 'sys-1',
        enabled: true,
        scope: 'system',
        mode: 'literal',
        pattern: '调用方 system',
        flags: 'g',
        replacement: '自定义业务系统',
      },
      {
        id: 'all-1',
        enabled: true,
        scope: 'all',
        mode: 'literal',
        pattern: '简明结论',
        flags: 'g',
        replacement: '结构化摘要',
      },
    ]

    const payload = buildGoogleRawJsonPayload(
      'official_full',
      '全局简明结论提示',
      true,
      'user_attachment',
      { enabled: true, rules }
    )
    expect(payload).toMatchObject({
      provider: 'google',
      mode: 'official_full',
      inbound_system_placement: 'user_attachment',
      system_prompt: {
        global_prompt: '全局结构化摘要提示',
      },
      user_attachment:
        '<attached_system_prompt>\n‹自定义业务系统›\n</attached_system_prompt>',
      sample_user_message: '请按照系统约定分析以下内容，并输出结构化摘要。',
      replacement_rules: {
        enabled: true,
        count: 2,
        active_count: 2,
      },
    })

    const html = renderToStaticMarkup(
      <CragGeminiPanel
        compat={{
          craggemini_persona_preset: 'official_full',
          craggemini_system_prompt: '全局简明结论提示',
          craggemini_inbound_system_placement: 'user_attachment',
          craggemini_replacement_rules_enabled: true,
          craggemini_replacement_rules: rules,
        }}
        onChange={() => {}}
      />
    )
    expect(html).toContain('替换规则 2 条')
    expect(html).toContain('全局结构化摘要提示')
    expect(html).toContain(
      '&lt;attached_system_prompt&gt;\n‹自定义业务系统›\n&lt;/attached_system_prompt&gt;'
    )
    expect(html).toContain('data-testid="google-preview-sample-user"')
    expect(html).toContain('请按照系统约定分析以下内容，并输出结构化摘要。')
    expect(html).not.toMatch(/crag|antigravity|\bagy\b/i)
  })

  it('transparently reads legacy #2941 craggemini_inbound_system_mode and craggemini_system_prompt_rules when new SSOT keys are absent', () => {
    expect(
      cragGeminiInboundSystemPlacementFromCompat({
        craggemini_inbound_system_mode: 'strict_pure',
      })
    ).toBe('strip')
    expect(
      cragGeminiReplacementRulesEnabledFromCompat({
        craggemini_inbound_system_mode: 'keyword_replace',
        craggemini_system_prompt_rules: [
          {
            id: 'legacy-1',
            enabled: true,
            match_type: 'literal',
            pattern: 'OldBrand',
            action: 'replace',
            replacement: 'NewBrand',
            case_sensitive: true,
          },
        ],
      })
    ).toBe(true)
    expect(
      cragGeminiReplacementRulesFromCompat({
        craggemini_system_prompt_rules: [
          {
            id: 'legacy-1',
            enabled: true,
            match_type: 'regex',
            pattern: 'v\\d+',
            action: 'remove',
            case_sensitive: false,
          },
        ],
      })
    ).toEqual([
      {
        id: 'legacy-1',
        enabled: true,
        scope: 'system',
        mode: 'regex',
        pattern: 'v\\d+',
        flags: 'gi',
        replacement: '',
      },
    ])
  })
})
