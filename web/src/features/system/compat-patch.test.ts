import { readFileSync } from 'node:fs'
import { describe, expect, it } from 'vitest'
import {
  isPresetSectionEnabled,
  presetFlagEnabled,
  setPresetFlag,
} from '@/lib/persona-template'
import {
  compatibilityPatch,
  mergeRoutingDraftFromServer,
  systemPromptSaveToast,
} from './compat-patch'
import {
  cragGeminiPersonaFromCompat,
  cragGeminiSystemPlacementFromCompat,
  setCragGeminiPersona,
} from './google-prompt'

type Compat = Record<string, unknown>

describe('system prompt save body', () => {
  it('resends an explicit Google preset after undo during an in-flight legacy save', () => {
    for (const persona_preset of ['official_full', 'zero']) {
      const server = { persona_preset }
      const submitted = setCragGeminiPersona(server, 'zero', server)
      const edited = setCragGeminiPersona(submitted, 'official_full', server)
      const nextServer = {
        compatibility: { ...server, craggemini_persona_preset: 'zero' },
      }
      const merged = mergeRoutingDraftFromServer({
        prevDraft: { compatibility: edited },
        prevServer: { compatibility: server },
        submittedDraft: { compatibility: submitted },
        nextServer,
      })
      expect(merged.compatibility).toMatchObject({
        craggemini_persona_preset: 'official_full',
      })
      expect(
        compatibilityPatch(
          merged.compatibility as Compat,
          nextServer.compatibility
        ).compatibility.craggemini_persona_preset
      ).toBe('official_full')
    }
  })

  it('patches just the changed Google preset and preserves in-flight edits on refresh', () => {
    const field = 'craggemini_usage_passthrough_presets'
    const server = {
      [field]: { zero: true },
      usage_passthrough_presets: { zero: true },
    }
    const draft = { ...server, [field]: { zero: true, official_full: true } }
    expect(compatibilityPatch(draft, server).compatibility).toEqual({
      [field]: { official_full: true },
    })
    const nextServer = {
      compatibility: { ...server, [field]: { official_full: true } },
    }
    const merged = mergeRoutingDraftFromServer({
      prevDraft: {
        compatibility: {
          ...draft,
          [field]: { zero: true, official_full: false },
        },
      },
      submittedDraft: { compatibility: draft },
      nextServer,
    })
    expect(merged).toEqual({
      compatibility: { ...server, [field]: { official_full: false } },
    })
    expect(
      mergeRoutingDraftFromServer({
        prevDraft: { compatibility: draft },
        submittedDraft: { compatibility: draft },
        nextServer,
      })
    ).toEqual(nextServer)
  })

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
    expect(googleZero).toBe('已保存 · Google · 零注入')
    expect(googleZero).not.toMatch(/crag|antigravity|agy/i)

    const googleOfficial = systemPromptSaveToast('google', {
      craggemini_persona_preset: 'official_full',
    })
    expect(googleOfficial).toBe(
      '已保存 · Google · 官方提示词 · 首条用户消息内嵌'
    )

    const googleAppend = systemPromptSaveToast('google', {
      craggemini_persona_preset: 'official_full',
      craggemini_system_placement: 'system_prompt_append',
    })
    expect(googleAppend).toBe('已保存 · Google · 官方提示词')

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
      'zero-inject',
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
    ).toBe('已保存 · Google · 零注入')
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

  it('sends changed Google inbound mode & normalized rules in compatibilityPatch and formats save toast cleanly', () => {
    const server = {
      persona_preset: 'official_full',
      craggemini_persona_preset: 'official_full',
      craggemini_inbound_system_mode: 'default',
      craggemini_system_prompt_rules: [],
    }
    const draft = {
      ...server,
      craggemini_inbound_system_mode: 'keyword_replace',
      craggemini_system_prompt_rules: [
        {
          id: 'rule-1',
          enabled: true,
          match_type: 'literal',
          pattern: 'Codex',
          action: 'remove',
          replacement: 'should-be-cleared',
          case_sensitive: false,
        },
      ],
    }
    expect(compatibilityPatch(draft, server).compatibility).toEqual({
      persona_preset: 'official_full',
      persona_inject: 'official_full',
      craggemini_inbound_system_mode: 'keyword_replace',
      craggemini_system_prompt_rules: [
        {
          id: 'rule-1',
          enabled: true,
          match_type: 'literal',
          pattern: 'Codex',
          action: 'remove',
          replacement: '',
          case_sensitive: false,
        },
      ],
    })

    // Unchanged rules are omitted from diff-only patch
    expect(compatibilityPatch(server, server).compatibility).toEqual({
      persona_preset: 'official_full',
      persona_inject: 'official_full',
    })

    const strictToast = systemPromptSaveToast('google', {
      craggemini_persona_preset: 'official_full',
      craggemini_inbound_system_mode: 'strict_pure',
    })
    expect(strictToast).toBe('已保存 · Google · 官方提示词 · 严格纯净')
    expect(strictToast).not.toMatch(/crag|antigravity|agy/i)

    const keywordToast = systemPromptSaveToast('google', {
      craggemini_persona_preset: 'official_full',
      craggemini_inbound_system_mode: 'keyword_replace',
    })
    expect(keywordToast).toBe(
      '已保存 · Google · 官方提示词 · 关键字过滤 · 首条用户消息内嵌'
    )
    expect(keywordToast).not.toMatch(/crag|antigravity|agy/i)
  })

  it('serializes craggemini_system_placement diff-only in compatibilityPatch, preserves it under strict_pure, and formats Google toast cleanly', () => {
    expect(cragGeminiSystemPlacementFromCompat(undefined)).toBe('contents')
    expect(
      cragGeminiSystemPlacementFromCompat({
        craggemini_system_placement: 'user_attachment',
      })
    ).toBe('contents')

    const server = {
      persona_preset: 'official_full',
      craggemini_persona_preset: 'official_full',
      craggemini_inbound_system_mode: 'default',
      craggemini_system_placement: 'system_prompt_append',
    }

    // Unchanged default placement is omitted from diff-only patch
    expect(compatibilityPatch(server, server).compatibility).toEqual({
      persona_preset: 'official_full',
      persona_inject: 'official_full',
    })

    // Custom agent profile diff-only serialization: trims, restores default on blank, omits unchanged
    const serverZero = {
      persona_preset: 'official_full',
      craggemini_persona_preset: 'zero',
      craggemini_custom_agent_profile: 'coding-agent',
    }
    expect(compatibilityPatch(serverZero, serverZero).compatibility).toEqual({
      persona_preset: 'official_full',
      persona_inject: 'official_full',
    })
    expect(
      compatibilityPatch(
        { ...serverZero, craggemini_custom_agent_profile: ' team-helper ' },
        serverZero
      ).compatibility
    ).toEqual({
      persona_preset: 'official_full',
      persona_inject: 'official_full',
      craggemini_custom_agent_profile: 'team-helper',
    })
    const serverCustom = {
      ...serverZero,
      craggemini_custom_agent_profile: 'team-helper',
    }
    expect(
      compatibilityPatch(
        { ...serverCustom, craggemini_custom_agent_profile: '' },
        serverCustom
      ).compatibility
    ).toEqual({
      persona_preset: 'official_full',
      persona_inject: 'official_full',
      craggemini_custom_agent_profile: 'coding-agent',
    })

    // Switching system_prompt_append -> contents sends only the changed placement key
    expect(
      compatibilityPatch(
        { ...server, craggemini_system_placement: 'contents' },
        server
      ).compatibility
    ).toEqual({
      persona_preset: 'official_full',
      persona_inject: 'official_full',
      craggemini_system_placement: 'contents',
    })

    // Switching contents -> system_prompt_append sends system_prompt_append
    const serverContents = {
      ...server,
      craggemini_system_placement: 'contents',
    }
    expect(
      compatibilityPatch(
        {
          ...serverContents,
          craggemini_system_placement: 'system_prompt_append',
        },
        serverContents
      ).compatibility
    ).toEqual({
      persona_preset: 'official_full',
      persona_inject: 'official_full',
      craggemini_system_placement: 'system_prompt_append',
    })

    // Switching inbound mode to strict_pure preserves unchanged contents placement on server
    expect(
      compatibilityPatch(
        { ...serverContents, craggemini_inbound_system_mode: 'strict_pure' },
        serverContents
      ).compatibility
    ).toEqual({
      persona_preset: 'official_full',
      persona_inject: 'official_full',
      craggemini_inbound_system_mode: 'strict_pure',
    })

    // Legacy alias in draft normalizes to canonical 'contents'
    expect(
      compatibilityPatch(
        { ...server, craggemini_system_placement: 'user_attachment' },
        server
      ).compatibility
    ).toEqual({
      persona_preset: 'official_full',
      persona_inject: 'official_full',
      craggemini_system_placement: 'contents',
    })

    const contentsDefaultToast = systemPromptSaveToast('google', {
      craggemini_persona_preset: 'official_full',
      craggemini_inbound_system_mode: 'default',
      craggemini_system_placement: 'contents',
    })
    expect(contentsDefaultToast).toBe(
      '已保存 · Google · 官方提示词 · 首条用户消息内嵌'
    )
    expect(contentsDefaultToast).not.toMatch(/crag|antigravity|agy/i)

    const contentsKeywordToast = systemPromptSaveToast('google', {
      craggemini_persona_preset: 'official_full',
      craggemini_inbound_system_mode: 'keyword_replace',
      craggemini_system_placement: 'contents',
    })
    expect(contentsKeywordToast).toBe(
      '已保存 · Google · 官方提示词 · 关键字过滤 · 首条用户消息内嵌'
    )
    expect(contentsKeywordToast).not.toMatch(/crag|antigravity|agy/i)

    // Zero mode ignores inbound mode & placement in save toast
    const zeroIgnoredToast = systemPromptSaveToast('google', {
      craggemini_persona_preset: 'zero',
      craggemini_inbound_system_mode: 'keyword_replace',
      craggemini_system_placement: 'contents',
    })
    expect(zeroIgnoredToast).toBe('已保存 · Google · 零注入')

    // strict_pure overrides contents so toast omits placement suffix
    const strictOverriddenToast = systemPromptSaveToast('google', {
      craggemini_persona_preset: 'official_full',
      craggemini_inbound_system_mode: 'strict_pure',
      craggemini_system_placement: 'contents',
    })
    expect(strictOverriddenToast).toBe(
      '已保存 · Google · 官方提示词 · 严格纯净'
    )
  })

  it('links craggemini_persona_preset to zero when global persona_preset transitions to zero, without clobbering Google tab overrides', () => {
    // 1. Transitioning global persona_preset official_full -> zero without craggemini_persona_preset sets zero
    const linked = compatibilityPatch(
      { persona_preset: 'zero' },
      {
        persona_preset: 'official_full',
        craggemini_persona_preset: 'official_full',
      }
    )
    expect(linked.compatibility.persona_preset).toBe('zero')
    expect(linked.compatibility.craggemini_persona_preset).toBe('zero')

    // 2. Transitioning to zero while explicitly keeping Google on official_full preserves official_full
    const explicitOfficial = compatibilityPatch(
      {
        persona_preset: 'zero',
        craggemini_persona_preset: 'official_full',
      },
      {
        persona_preset: 'official_full',
        craggemini_persona_preset: 'official_full',
      }
    )
    expect(explicitOfficial.compatibility.persona_preset).toBe('zero')
    expect(explicitOfficial.compatibility.craggemini_persona_preset).toBe(
      'official_full'
    )

    // 3. When server is already on zero, toggling Google tab to official_full is not overwritten
    const googleToggle = compatibilityPatch(
      {
        persona_preset: 'zero',
        craggemini_persona_preset: 'official_full',
      },
      {
        persona_preset: 'zero',
        craggemini_persona_preset: 'zero',
      }
    )
    expect(googleToggle.compatibility.craggemini_persona_preset).toBe(
      'official_full'
    )
  })

  it('syncs server-normalized values after save to clear dirty state while preserving concurrent edits and dirty fields on background refresh', () => {
    const prevServer = {
      compatibility: {
        persona_preset: 'official_full',
        craggemini_system_prompt_tag: 'default_tag',
        craggemini_system_prompt: 'Initial prompt',
      },
    }
    const submittedDraft = {
      compatibility: {
        persona_preset: 'official_full',
        craggemini_system_prompt_tag: '<audit_tag>',
        craggemini_system_prompt: 'Initial prompt',
      },
    }
    const nextServer = {
      compatibility: {
        persona_preset: 'official_full',
        craggemini_system_prompt_tag: 'audit_tag',
        craggemini_system_prompt: 'Initial prompt',
      },
    }

    // 1. User did not edit during save -> canonical tag `'audit_tag'` replaces `'<audit_tag>'`, clearing dirty diff.
    const synced = mergeRoutingDraftFromServer({
      prevDraft: submittedDraft,
      prevServer,
      nextServer,
      submittedDraft,
    })
    expect(synced).toEqual(nextServer)

    // 2. User typed a concurrent edit while save was in-flight -> saved key syncs, concurrently edited field is kept.
    const withConcurrentEdit = mergeRoutingDraftFromServer({
      prevDraft: {
        compatibility: {
          persona_preset: 'official_full',
          craggemini_system_prompt_tag: '<audit_tag>',
          craggemini_system_prompt: 'Edited mid-flight',
        },
      },
      prevServer,
      nextServer,
      submittedDraft,
    })
    expect(withConcurrentEdit.compatibility).toEqual({
      persona_preset: 'official_full',
      craggemini_system_prompt_tag: 'audit_tag',
      craggemini_system_prompt: 'Edited mid-flight',
    })

    // 3. Background refresh (`submittedDraft == null`): preserves dirty field, adopts updated server value for clean fields.
    const afterBgRefresh = mergeRoutingDraftFromServer({
      prevDraft: {
        compatibility: {
          persona_preset: 'official_full',
          craggemini_system_prompt_tag: 'default_tag',
          craggemini_system_prompt: 'Unsaved local draft',
        },
      },
      prevServer,
      nextServer: {
        compatibility: {
          persona_preset: 'official_full',
          craggemini_system_prompt_tag: 'server_updated_tag',
          craggemini_system_prompt: 'Server prompt',
        },
      },
      submittedDraft: null,
    })
    expect(afterBgRefresh.compatibility).toEqual({
      persona_preset: 'official_full',
      craggemini_system_prompt_tag: 'server_updated_tag',
      craggemini_system_prompt: 'Unsaved local draft',
    })
  })
})

describe('prompt page shows what the gateway does', () => {
  const stored = {
    persona_preset: 'official_full',
    persona_inject: 'official_full',
    persona_templates: {
      official: [{ id: 'identity', type: 'text', text: 'OLD_TEMPLATE' }],
      zero: [{ id: 'billing', type: 'text', text: '{{billing_semi}} p=<x>' }],
    },
    agent_standing: 'OLD_STANDING',
    agent_standing_presets: { official_full: true },
    agent_standing_hide_presets: { official_full: false },
    persona_hide_presets: { zero: false },
    persona_hides: true,
    overlay_preset: 'official',
    overlay_templates: {},
    persona_standing: 'x',
    persona_park: false,
    zero_billing_key: 'p',
    zero_billing_format: 'bare',
    zero_billing_value: 'v',
    model_env_extra: { 'claude-sonnet-5-5': 'OLD_SENTENCE' },
    persona_timezone_presets: { custom: true },
    persona_env_instructions_presets: { official_full: true },
    model_env_extra_presets: { official_full: true },
  }

  it('toggling one switch changes that one value and saves nothing else', () => {
    const draft = setPresetFlag(
      structuredClone(stored),
      'persona_timezone_presets',
      'official_full',
      false,
      stored
    )
    expect(draft).toEqual({
      ...stored,
      persona_timezone_presets: { custom: true, official_full: false },
    })
    expect(compatibilityPatch(draft, stored).compatibility).toEqual({
      persona_timezone_presets: { custom: true, official_full: false },
      persona_preset: 'official_full',
      persona_inject: 'official_full',
    })
  })

  it('uses the gateway defaults for timezone, locale and guidance', () => {
    for (const preset of ['official', 'official_full'] as const) {
      expect(presetFlagEnabled({}, 'persona_timezone_presets', preset)).toBe(
        true
      )
      expect(presetFlagEnabled({}, 'persona_locale_presets', preset)).toBe(true)
    }
    expect(isPresetSectionEnabled({}, 'official', 'guidance')).toBe(false)
    expect(isPresetSectionEnabled({}, 'official_full', 'guidance')).toBe(true)
  })
})
