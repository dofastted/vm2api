import { Children, isValidElement, type ReactNode } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import {
  DEFAULT_PERSONA_TEMPLATES,
  PERSONA_TEMPLATE_VARS,
  isPresetEnvEnabled,
  isPresetGuidanceEnabled,
  isPresetHarnessEnabled,
  selectedPreviewBlocks,
} from '@/lib/persona-template'
import { Switch } from '@/components/ui/switch'
import { PromptFields } from './prompt-fields'
import {
  promptDisplayText,
  promptEditorBlocks,
  promptSourceBlocks,
  promptSourceText,
  sanitizeTemplateVarNote,
} from './prompt-presentation'

function elements(
  node: ReactNode
): React.ReactElement<Record<string, unknown>>[] {
  return Children.toArray(node).flatMap((child) =>
    isValidElement<{ children?: ReactNode }>(child)
      ? [child, ...elements(child.props.children)]
      : []
  )
}

function render(preset: 'official' | 'official_full' | 'zero', compat = {}) {
  return renderToStaticMarkup(
    <PromptFields
      preset={preset}
      blocks={DEFAULT_PERSONA_TEMPLATES[preset]}
      compat={compat}
      server={{}}
      onBlocksChange={() => {}}
      onCompatChange={() => {}}
    />
  )
}

describe('prompt fields', () => {
  it('Mode 1 (official) exposes switches for core prompt, behavior guidance (ON by default), and environment (OFF by default)', () => {
    const html = render('official')
    expect(html).toContain('aria-label="system"')
    expect(html).toContain('aria-label="环境注入"')
    expect(html).toContain('核心提示词详情')
    expect(html).toContain('行为指引详情')
    expect(html).toContain('调用方提示词详情')
    expect(html).toContain(
      'You are Claude Code, Anthropic&#x27;s official CLI for Claude.'
    )
    expect(html).toMatch(
      /<button(?=[^>]*aria-label="加载核心提示词")(?=[^>]*aria-checked="false")/
    )
    expect(html).toMatch(
      /<button(?=[^>]*aria-label="加载行为指引")(?=[^>]*aria-checked="true")/
    )
    expect(html).toMatch(
      /<button(?=[^>]*aria-label="加载环境")(?=[^>]*aria-checked="false")/
    )
    expect(html).toMatch(
      /<button(?=[^>]*aria-label="加载运行环境")(?=[^>]*disabled="")/
    )
    expect(html).toMatch(
      /<button(?=[^>]*aria-label="加载模型附加句")(?=[^>]*aria-checked="false")(?=[^>]*disabled="")/
    )
    expect(html).toMatch(
      /<button(?=[^>]*aria-label="加载长环境说明")(?=[^>]*aria-checked="false")(?=[^>]*disabled="")/
    )
    expect(html).toMatch(
      /<button(?=[^>]*aria-label="加载槽位时区")(?=[^>]*aria-checked="false")(?=[^>]*disabled="")/
    )
    expect(html).toMatch(
      /<button(?=[^>]*aria-label="加载槽位语言")(?=[^>]*aria-checked="false")(?=[^>]*disabled="")/
    )
    expect(html).not.toContain('Claude Agent SDK')
    expect(html).not.toContain('303')
    expect(html).not.toContain('{{')
    expect(html).not.toContain('<textarea')
    expect(html).not.toContain('role=system')
    for (const text of [
      '常驻约束内容',
      'usage 遮罩',
      'cache ttl',
      'cache scope',
      'JSONL',
      '块选择',
    ]) {
      expect(html).not.toContain(text)
    }
  })

  it('Mode 1 (official) switches toggle harness, guidance (dual-sync), and env cleanly', () => {
    const onCompatChange = vi.fn()
    const tree = PromptFields({
      preset: 'official',
      blocks: DEFAULT_PERSONA_TEMPLATES.official,
      compat: {},
      server: {},
      onBlocksChange: vi.fn(),
      onCompatChange,
    })
    const allSwitches = elements(tree).filter((el) => el.type === Switch)

    const harnessSwitch = allSwitches.find(
      (el) => el.props['aria-label'] === '加载核心提示词'
    )!
    expect(harnessSwitch.props.checked).toBe(false)
    expect(harnessSwitch.props.disabled).toBe(false)
    ;(harnessSwitch.props.onCheckedChange as (enabled: boolean) => void)(true)
    const afterHarness = onCompatChange.mock.calls[0][0]
    expect(afterHarness).toMatchObject({
      persona_block_presets: { official: { harness: true } },
    })
    expect(isPresetHarnessEnabled(afterHarness, 'official')).toBe(true)

    const guidanceSwitch = allSwitches.find(
      (el) => el.props['aria-label'] === '加载行为指引'
    )!
    expect(guidanceSwitch.props.checked).toBe(true)
    expect(guidanceSwitch.props.disabled).toBe(false)
    ;(guidanceSwitch.props.onCheckedChange as (enabled: boolean) => void)(false)
    const afterGuidance = onCompatChange.mock.calls[1][0]
    expect(afterGuidance).toMatchObject({
      persona_block_presets: { official: { guidance: false } },
      persona_guidance_presets: { official: false },
    })
    expect(isPresetGuidanceEnabled(afterGuidance, 'official')).toBe(false)

    const envSwitch = allSwitches.find(
      (el) => el.props['aria-label'] === '加载环境'
    )!
    expect(envSwitch.props.checked).toBe(false)
    ;(envSwitch.props.onCheckedChange as (enabled: boolean) => void)(true)
    const afterEnv = onCompatChange.mock.calls[2][0]
    expect(afterEnv).toMatchObject({
      persona_env_presets: { official: true },
    })
    expect(isPresetEnvEnabled(afterEnv, 'official')).toBe(true)
  })

  it('writes both persona_guidance_presets and persona_block_presets.guidance=false when disabling server-enabled guidance', () => {
    const server = {
      persona_block_presets: { official_full: { guidance: true } },
      persona_guidance_presets: {
        official: false,
        official_full: true,
        zero: false,
        custom: false,
      },
    }
    const onCompatChange = vi.fn()
    const tree = PromptFields({
      preset: 'official_full',
      blocks: DEFAULT_PERSONA_TEMPLATES.official_full,
      compat: structuredClone(server),
      server,
      onBlocksChange: vi.fn(),
      onCompatChange,
    })
    const guidanceSwitch = elements(tree).find(
      (el) => el.type === Switch && el.props['aria-label'] === '加载行为指引'
    )!
    expect(guidanceSwitch.props.checked).toBe(true)
    ;(guidanceSwitch.props.onCheckedChange as (enabled: boolean) => void)(false)
    const saved = onCompatChange.mock.calls[0][0]
    expect(saved).toMatchObject({
      persona_block_presets: { official_full: { guidance: false } },
      persona_guidance_presets: { official_full: false },
    })
    expect(isPresetGuidanceEnabled(saved, 'official_full')).toBe(false)
  })

  it('Mode 2 (official_full) defaults harness, guidance, and env ON, env sub-toggles OFF', () => {
    const html = render('official_full')
    expect(html).toContain('aria-label="环境注入"')
    expect(html).toMatch(
      /<button(?=[^>]*aria-label="加载核心提示词")(?=[^>]*aria-checked="true")/
    )
    expect(html).toMatch(
      /<button(?=[^>]*aria-label="加载行为指引")(?=[^>]*aria-checked="true")/
    )
    expect(html).toMatch(
      /<button(?=[^>]*aria-label="加载环境")(?=[^>]*aria-checked="true")/
    )
    expect(html).toMatch(
      /<button(?=[^>]*aria-label="加载运行环境")(?=[^>]*aria-checked="true")/
    )
    expect(html).toMatch(
      /<button(?=[^>]*aria-label="加载模型附加句")(?=[^>]*aria-checked="false")/
    )
    expect(html).toMatch(
      /<button(?=[^>]*aria-label="加载长环境说明")(?=[^>]*aria-checked="false")/
    )
    expect(html).toMatch(
      /<button(?=[^>]*aria-label="加载槽位时区")(?=[^>]*aria-checked="false")/
    )
    expect(html).toMatch(
      /<button(?=[^>]*aria-label="加载槽位语言")(?=[^>]*aria-checked="false")/
    )
  })

  it('disables environment fields when the master switch is off', () => {
    const html = render('official_full', {
      persona_env_presets: { official_full: false },
      model_env_extra_presets: { official_full: true },
    })
    expect(html).toMatch(
      /<button(?=[^>]*aria-label="加载环境")(?=[^>]*aria-checked="false")/
    )
    expect(html).not.toContain('<textarea')
    expect(html).toMatch(
      /<button(?=[^>]*aria-label="加载模型附加句")(?=[^>]*disabled="")/
    )
    expect(html).toContain('环境注入段已移除；其余 system 保留。')
    expect(html).toContain('不发送「模型附加句」段')
    expect(html).toContain('system 末尾')
  })

  it('keeps master environment and sibling sub-switches enabled when only the primary env block is disabled', () => {
    const html = render('official_full', {
      persona_block_presets: { official_full: { env: false } },
      persona_timezone_presets: { official_full: true },
    })
    expect(html).toMatch(
      /<button(?=[^>]*aria-label="加载环境")(?=[^>]*aria-checked="true")/
    )
    expect(html).toMatch(
      /<button(?=[^>]*aria-label="加载运行环境")(?=[^>]*aria-checked="false")/
    )
    expect(html).not.toMatch(
      /<button(?=[^>]*aria-label="加载运行环境")(?=[^>]*disabled="")/
    )
    expect(html).toMatch(
      /<button(?=[^>]*aria-label="加载槽位时区")(?=[^>]*aria-checked="true")/
    )
    expect(html).not.toMatch(
      /<button(?=[^>]*aria-label="加载槽位时区")(?=[^>]*disabled="")/
    )
  })

  it('names the exact environment removal scope beside its switches', () => {
    const html = render('official_full')
    const at = DEFAULT_PERSONA_TEMPLATES.official_full.findIndex(
      (block) => block.id === 'env'
    )
    expect(html).toContain('关闭将移除环境注入段；其余 system 保留。')
    expect(html).toContain('关闭将移除「运行环境」段')
    expect(html).toContain('不发送「模型附加句」段')
    expect(html).toContain(
      `aria-describedby="prompt-effect-official_full-${at}"`
    )
  })

  it('removes an edited literal field rather than just disabling its template variable', () => {
    const blocks = DEFAULT_PERSONA_TEMPLATES.official_full.map((block) =>
      block.id === 'env_extra' ? { ...block, text: 'LITERAL_EXTRA' } : block
    )
    const snapshot = structuredClone(blocks)
    const compat = {
      cache_ttl: '1h',
      model_env_extra_presets: { official_full: false },
    }
    const onCompatChange = vi.fn()
    const onBlocksChange = vi.fn()
    const tree = PromptFields({
      preset: 'official_full',
      blocks,
      compat,
      server: {},
      onBlocksChange,
      onCompatChange,
    })
    const toggle = elements(tree).find(
      (element) =>
        element.type === Switch &&
        element.props['aria-label'] === '加载模型附加句'
    )!
    expect(toggle.props.checked).toBe(true)
    ;(toggle.props.onCheckedChange as (enabled: boolean) => void)(false)
    const saved = onCompatChange.mock.calls[0][0]
    expect(saved).toMatchObject({
      cache_ttl: '1h',
      persona_block_presets: { official_full: { env_extra: false } },
    })
    expect(
      selectedPreviewBlocks(blocks, saved, 'official_full').some(
        (block) => block.id === 'env_extra'
      )
    ).toBe(false)
    expect(onBlocksChange).not.toHaveBeenCalled()
    expect(blocks).toEqual(snapshot)
  })

  it('keeps optional selections and top-level system unchanged when the master switch is disabled', () => {
    const compat = {
      cache_ttl: '1h',
      model_env_extra_presets: { official_full: true },
      persona_block_presets: { official_full: { env_extra: false } },
    }
    const snapshot = structuredClone(compat)
    const onCompatChange = vi.fn()
    const onBlocksChange = vi.fn()
    const tree = PromptFields({
      preset: 'official_full',
      blocks: DEFAULT_PERSONA_TEMPLATES.official_full,
      compat,
      server: {},
      onBlocksChange,
      onCompatChange,
    })
    const toggle = elements(tree).find(
      (element) =>
        element.type === Switch && element.props['aria-label'] === '加载环境'
    )!
    ;(toggle.props.onCheckedChange as (enabled: boolean) => void)(false)
    expect(onCompatChange.mock.calls[0][0]).toMatchObject({
      ...snapshot,
      persona_env_presets: { official_full: false },
    })
    expect(compat).toEqual(snapshot)
    expect(onBlocksChange).not.toHaveBeenCalled()
  })

  it('hides billing/prompt_version fields in the zero preset and renders risk notice items', () => {
    const html = render('zero')
    expect(html).not.toContain('计费归因')
    expect(html).not.toContain('prompt_version')
    expect(html).not.toContain('prompt=')
    expect(html).not.toContain('aria-label="环境注入"')
    expect(html).toContain('data-testid="zero-inject-notice"')
    expect(html).toContain('说明事项')
    expect(html).toContain('Setup Token / Cookie 换票')
    expect(html).toContain('封号率极高')
  })

  it('changes only text, preserving block order, cache breakpoints and other metadata', () => {
    const blocks = structuredClone(DEFAULT_PERSONA_TEMPLATES.official_full)
    const before = structuredClone(blocks)
    const onBlocksChange = vi.fn()
    const tree = PromptFields({
      preset: 'official_full',
      blocks,
      compat: {},
      server: {},
      onBlocksChange,
      onCompatChange: vi.fn(),
    })
    const field = elements(tree).find(
      (element) => element.props.label === '核心提示词'
    )!
    const save = field.props.onSave as (text: string) => void
    save('EDITED_HARNESS')
    expect(onBlocksChange).toHaveBeenCalledWith(
      before.map((block, index) =>
        index === 2 ? { ...block, text: 'EDITED_HARNESS' } : block
      )
    )
    expect(blocks).toEqual(before)
  })

  it('uses versionless editor aliases and restores canonical variables before saving', () => {
    const text =
      '{{agent_standing}}{{harness_303}}\n{{guidance_303}}\n{{env_303}}\n{{env_instructions_303}}\n{{caller_system}}'
    const displayed = promptDisplayText(text)
    expect(displayed).not.toContain('303')
    expect(displayed).toContain('{{official_harness}}')
    expect(displayed).toContain('{{env_instructions}}')
    expect(promptSourceText(displayed)).toBe(text)
    expect(promptSourceText(`${displayed}\nMY RULE`)).toBe(`${text}\nMY RULE`)
    expect(promptDisplayText('{{ HARNESS_303 }}')).toBe('{{official_harness}}')
    expect(promptSourceText('{{unknown}}')).toBe('{{unknown}}')
    expect(promptDisplayText('{{constructor}}{{__proto__}}')).toBe(
      '{{constructor}}{{__proto__}}'
    )
    expect(promptSourceText('{{constructor}}{{__proto__}}')).toBe(
      '{{constructor}}{{__proto__}}'
    )
    expect(promptDisplayText('{{main_prompt_303}}')).toBe('{{official_prompt}}')
    expect(promptSourceText('{{official_prompt}}')).toBe('{{main_prompt_303}}')
  })

  it('keeps advanced editor notes versionless and free of internal kernel jargon without changing stored preset metadata', () => {
    for (const blocks of Object.values(DEFAULT_PERSONA_TEMPLATES)) {
      const shown = promptEditorBlocks(blocks)
      const serialized = JSON.stringify(shown)
      expect(serialized).not.toContain('303')
      expect(serialized).not.toMatch(
        /crag|antigravity|cli-node|cli-hop|\bagy\b/i
      )
      expect(JSON.stringify(promptSourceBlocks(shown, blocks))).toBe(
        JSON.stringify(blocks)
      )
    }
    for (const [, description] of PERSONA_TEMPLATE_VARS) {
      const sanitized = sanitizeTemplateVarNote(description)
      expect(sanitized).not.toContain('303')
      expect(sanitized).not.toMatch(
        /crag|antigravity|cli-node|cli-hop|\bagy\b/i
      )
    }
  })

  it('uses consistent h4 heading levels for both system and environment subsections', () => {
    const html = render('official_full')
    expect(html).toContain('<h4')
    expect(html).not.toContain('<h3')
    expect(html).toMatch(/<h4[^>]*>环境注入<\/h4>/)
  })

  it('enables saved disabled optional fields without changing unrelated compatibility settings', () => {
    const compat = {
      cc_entrypoint: 'cli',
      cache_ttl: '1h',
      model_env_extra: { model: 'KEEP' },
      persona_block_presets: {
        official_full: { env_extra: false },
        official: { identity: false },
      },
    }
    const snapshot = structuredClone(compat)
    const onCompatChange = vi.fn()
    const tree = PromptFields({
      preset: 'official_full',
      blocks: DEFAULT_PERSONA_TEMPLATES.official_full,
      compat,
      server: {},
      onBlocksChange: vi.fn(),
      onCompatChange,
    })
    const toggle = elements(tree).find(
      (element) =>
        element.type === Switch &&
        element.props['aria-label'] === '加载模型附加句'
    )!
    const change = toggle.props.onCheckedChange as (enabled: boolean) => void
    change(true)
    const saved = onCompatChange.mock.calls[0][0]
    expect(saved).toMatchObject({
      cc_entrypoint: 'cli',
      cache_ttl: '1h',
      model_env_extra: { model: 'KEEP' },
      model_env_extra_presets: { official_full: true },
      persona_block_presets: { official: { identity: false } },
    })
    expect(saved.persona_block_presets.official_full).toBeUndefined()
    expect(compat).toEqual(snapshot)
  })

  it('hides the dead 2.1.303 env_instructions toggle when 2.1.321 previewVars reports it empty, and shows 4.x full-prompt guidance hint', () => {
    const htmlLean = renderToStaticMarkup(
      <PromptFields
        preset='official_full'
        blocks={DEFAULT_PERSONA_TEMPLATES.official_full}
        compat={{}}
        server={{}}
        previewVars={{ prompt_shape: 'lean', env_instructions_303: '' }}
        onBlocksChange={() => {}}
        onCompatChange={() => {}}
      />
    )
    expect(htmlLean).not.toContain('加载长环境说明')
    expect(htmlLean).toContain('加载运行环境')
    expect(htmlLean).toContain('加载模型附加句')
    expect(htmlLean).toContain('加载槽位时区')
    expect(htmlLean).toContain('加载槽位语言')

    // Still keeps env_instructions manageable if a legacy config had it explicitly turned on
    const htmlLegacyOn = renderToStaticMarkup(
      <PromptFields
        preset='official_full'
        blocks={DEFAULT_PERSONA_TEMPLATES.official_full}
        compat={{ persona_env_instructions_presets: { official_full: true } }}
        server={{}}
        previewVars={{ prompt_shape: 'lean', env_instructions_303: '' }}
        onBlocksChange={() => {}}
        onCompatChange={() => {}}
      />
    )
    expect(htmlLegacyOn).toContain('加载长环境说明')

    const html4x = renderToStaticMarkup(
      <PromptFields
        preset='official_full'
        blocks={DEFAULT_PERSONA_TEMPLATES.official_full}
        compat={{}}
        server={{}}
        previewVars={{ prompt_shape: 'full', env_instructions_303: '' }}
        onBlocksChange={() => {}}
        onCompatChange={() => {}}
      />
    )
    expect(html4x).toContain('4.x 模型发送完整官方提示词')
    expect(html4x).toContain('4.x 模型已内置于核心提示词整段')
  })
})
