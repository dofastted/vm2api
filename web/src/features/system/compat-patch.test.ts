import { readFileSync } from 'node:fs'
import { describe, expect, it } from 'vitest'
import { setPresetFlag } from '@/lib/persona-template'
import { compatibilityPatch, systemPromptSaveToast } from './compat-patch'
import { cragGeminiPersonaFromCompat } from './google-prompt'

describe('system prompt save body', () => {
  it('sends only compatibility, never other routing sections', () => {
    const body = compatibilityPatch({ persona_preset: 'zero' }, {})
    expect(Object.keys(body)).toEqual(['compatibility'])
  })

  it('leaves untouched compatibility keys out so other pages are not rolled back', () => {
    const server = {
      persona_preset: 'zero',
      persona_inject: 'zero',
      cache_ttl: '1h',
      persona_templates: { a: 1 },
    }
    const body = compatibilityPatch(
      { ...server, persona_templates: { a: 2 } },
      server
    )
    expect(body.compatibility).toEqual({
      persona_templates: { a: 2 },
      persona_preset: 'zero',
      persona_inject: 'zero',
    })
  })

  it('never writes conflicting crag_persona_preset when saving Anthropic preset', () => {
    const body = compatibilityPatch(
      { persona_preset: 'official', crag_persona_preset: 'zero' },
      {}
    )
    expect(body.compatibility).toEqual({
      persona_preset: 'official',
      persona_inject: 'official_prompt',
    })
    expect('crag_persona_preset' in body.compatibility).toBe(false)
  })

  it('formats save toast using only Anthropic and Google brand labels without CRAG jargon', () => {
    const googleZero = systemPromptSaveToast('google', {
      persona_preset: 'official_full',
      craggemini_persona_preset: 'zero',
    })
    expect(googleZero).toBe('已保存 · Google · 0注入')
    expect(googleZero).not.toMatch(/crag|antigravity|agy/i)

    const googleOfficial = systemPromptSaveToast('google', {
      craggemini_persona_preset: 'official_full',
    })
    expect(googleOfficial).toBe('已保存 · Google · 官方提示词')

    const anthropicSynced = systemPromptSaveToast(
      'anthropic',
      { persona_preset: 'official_full' },
      { updated: 0 }
    )
    expect(anthropicSynced).toBe(
      '已保存 · Anthropic · 完整官方提示词 · 配置已同步'
    )
    expect(anthropicSynced).not.toMatch(/crag|kernel|跟随全局/i)

    const anthropicHot = systemPromptSaveToast(
      'anthropic',
      { persona_preset: 'official' },
      { updated: 3 }
    )
    expect(anthropicHot).toBe(
      '已保存 · Anthropic · 官方提示词 · 已热更新 3 个槽'
    )
  })

  it('exposes only Anthropic and Google brands on SystemPromptPage with zero CRAG/Antigravity/cli-node copy', () => {
    const systemPage = readFileSync(
      new URL('./index.tsx', import.meta.url),
      'utf8'
    )
    const vmEditor = readFileSync(
      new URL('../vm/persona-editor.tsx', import.meta.url),
      'utf8'
    )
    expect(systemPage).toContain("label: 'Anthropic'")
    expect(systemPage).toContain("label: 'Google'")
    expect(systemPage).not.toContain('CRAG v2 print')
    expect(systemPage).not.toContain('CragPrintPanel')
    expect(systemPage).not.toContain('CRAGGemini')
    expect(systemPage).not.toContain('Antigravity')
    expect(systemPage).not.toContain('cli-node')
    expect(systemPage).not.toContain('wrap/crag')
    expect(vmEditor).not.toContain('CRAG v2 print')
    expect(vmEditor).not.toContain('resolved_crag_print_persona')
  })

  it('normalizes Google zero aliases consistently and formats zero_inject save toast', () => {
    for (const alias of [
      'zero',
      'zero_inject',
      'ZERO_INJECT',
      '0',
      '0-inject',
      '0inject',
      'replace',
    ]) {
      expect(
        cragGeminiPersonaFromCompat({ craggemini_persona_preset: alias })
      ).toBe('zero')
    }
    for (const officialVal of ['official_full', '', undefined]) {
      expect(
        cragGeminiPersonaFromCompat({ craggemini_persona_preset: officialVal })
      ).toBe('official_full')
    }
    expect(
      systemPromptSaveToast('google', {
        craggemini_persona_preset: 'zero_inject',
      })
    ).toBe('已保存 · Google · 0注入')
  })

  it('round-trips usage_passthrough_presets ON -> OFF cleanly with compatibilityPatch', () => {
    const server = {
      persona_preset: 'official',
      usage_passthrough_presets: {
        official: true,
        official_full: false,
        zero: false,
        custom: false,
      },
    }
    const turnedOff = setPresetFlag(
      server,
      'usage_passthrough_presets',
      'official',
      false,
      server
    )
    expect(compatibilityPatch(turnedOff, server).compatibility).toEqual({
      persona_preset: 'official',
      persona_inject: 'official_prompt',
      usage_passthrough_presets: {
        official: false,
        official_full: false,
        zero: false,
        custom: false,
      },
    })

    const unsavedOn = setPresetFlag(
      { persona_preset: 'official' },
      'usage_passthrough_presets',
      'official',
      true,
      {}
    )
    const unsavedOff = setPresetFlag(
      unsavedOn,
      'usage_passthrough_presets',
      'official',
      false,
      {}
    )
    expect(
      compatibilityPatch(unsavedOff, { persona_preset: 'official' })
        .compatibility
    ).toEqual({
      persona_preset: 'official',
      persona_inject: 'official_prompt',
    })
  })

  it('sends changed Google inbound placement & replacement rules in compatibilityPatch, retires legacy shadow keys, and formats save toast cleanly', () => {
    const server = {
      persona_preset: 'official_full',
      craggemini_persona_preset: 'official_full',
      craggemini_inbound_system_placement: 'system',
      craggemini_replacement_rules_enabled: false,
      craggemini_replacement_rules: [],
    }
    const draft = {
      ...server,
      craggemini_inbound_system_mode: 'strict_pure',
      craggemini_system_prompt_rules: [{ id: 'legacy-1', pattern: 'old' }],
      craggemini_inbound_system_placement: 'user_attachment',
      craggemini_replacement_rules_enabled: true,
      craggemini_replacement_rules: [
        {
          id: 'rule-1',
          enabled: true,
          scope: 'system',
          mode: 'literal',
          pattern: 'Codex',
          flags: 'g',
          replacement: '',
        },
      ],
    }
    const patch = compatibilityPatch(draft, server).compatibility
    expect(patch).toEqual({
      persona_preset: 'official_full',
      persona_inject: 'official_full',
      craggemini_inbound_system_placement: 'user_attachment',
      craggemini_replacement_rules_enabled: true,
      craggemini_replacement_rules: [
        {
          id: 'rule-1',
          enabled: true,
          scope: 'system',
          mode: 'literal',
          pattern: 'Codex',
          flags: 'g',
          replacement: '',
        },
      ],
    })
    expect('craggemini_inbound_system_mode' in patch).toBe(false)
    expect('craggemini_system_prompt_rules' in patch).toBe(false)

    // Unchanged rules are omitted from diff-only patch
    expect(compatibilityPatch(server, server).compatibility).toEqual({
      persona_preset: 'official_full',
      persona_inject: 'official_full',
    })

    const stripToast = systemPromptSaveToast('google', {
      craggemini_persona_preset: 'official_full',
      craggemini_inbound_system_placement: 'strip',
    })
    expect(stripToast).toBe('已保存 · Google · 官方提示词 · 剥离第三方 system')
    expect(stripToast).not.toMatch(/crag|antigravity|agy/i)

    const attachToast = systemPromptSaveToast('google', {
      craggemini_persona_preset: 'zero',
      craggemini_inbound_system_placement: 'user_attachment',
    })
    expect(attachToast).toBe('已保存 · Google · 0注入 · 用户下方附件')
    expect(attachToast).not.toMatch(/crag|antigravity|agy/i)

    // Backward-compatible toast for legacy strict_pure config
    const legacyStrictToast = systemPromptSaveToast('google', {
      craggemini_persona_preset: 'official_full',
      craggemini_inbound_system_mode: 'strict_pure',
    })
    expect(legacyStrictToast).toBe(
      '已保存 · Google · 官方提示词 · 剥离第三方 system'
    )
  })
})
