import { describe, expect, it } from 'vitest'
import {
  CLI_IDENTITY,
  canonicalPersonaCompat,
  isPresetEnvSent,
  isPresetSectionEnabled,
  personaInjectFromPreset,
  personaPresetFromCompat,
  presetFlagEnabled,
  previewSystemBlocks,
  setPresetFlag,
  setPresetSection,
} from './persona-template'

const vars = {
  cli_version: '2.1.321',
  harness_303: 'HARNESS',
  guidance_303: 'GUIDANCE',
  env_303: '# Environment',
  env_instructions_303: 'INSTRUCTIONS',
  env_locale: ' - Language: en-US',
  model_sentence: 'MODEL SENTENCE',
}

const preview = (
  compat: Record<string, unknown>,
  preset: 'official' | 'official_full' | 'zero' | 'custom'
) =>
  previewSystemBlocks(compat, preset, vars, {
    timezone: 'Asia/Tokyo',
    withCaller: true,
  })

const ids = (...args: Parameters<typeof preview>) =>
  preview(...args).map((block) => block.id)

describe('preset selection', () => {
  it('matches backend precedence and folds retired official_303', () => {
    expect(personaPresetFromCompat({})).toBe('official_full')
    expect(personaPresetFromCompat({ crag_persona_preset: 'zero' })).toBe(
      'zero'
    )
    expect(
      personaPresetFromCompat({
        persona_inject: 'official_prompt',
        crag_persona_preset: 'zero',
      })
    ).toBe('official')
    expect(
      canonicalPersonaCompat({
        persona_preset: 'official_303',
        persona_env_presets: { official_303: false },
      })
    ).toEqual({
      persona_preset: 'official_full',
      persona_env_presets: { official_full: false },
    })
    expect(personaInjectFromPreset('official', 'rewrite')).toBe(
      'official_prompt'
    )
    expect(personaInjectFromPreset('custom', 'append')).toBe('append')
  })
})

describe('outbound preview', () => {
  it('official sends billing and identity; official_full adds prompts and environment', () => {
    expect(ids({}, 'official')).toEqual([
      'billing',
      'identity',
      'caller_system',
    ])
    expect(ids({}, 'official_full')).toEqual([
      'billing',
      'identity',
      'harness',
      'guidance',
      'env',
      'env_timezone',
      'env_locale',
      'caller_system',
    ])
  })

  it('always shows the cli entrypoint the gateway sends', () => {
    expect(preview({ cc_entrypoint: 'sdk-cli' }, 'official')[0].text).toContain(
      'cc_entrypoint=cli;'
    )
  })

  it('zero and custom carry only billing and the caller system, whatever is stored', () => {
    const stored = {
      persona_block_presets: { zero: { harness: true } },
      persona_env_presets: { zero: true, custom: true },
      persona_templates: {
        custom: [{ id: 'x', type: 'text', text: 'OLD_TEMPLATE' }],
      },
      agent_standing_presets: { custom: true },
    }
    for (const preset of ['zero', 'custom'] as const) {
      expect(ids(stored, preset)).toEqual(['billing', 'caller_system'])
    }
  })

  it('never renders stored template text or standing constraints', () => {
    const text = preview(
      {
        persona_templates: {
          official_full: [{ id: 'x', type: 'text', text: 'OLD_TEMPLATE' }],
        },
        agent_standing: 'OLD_STANDING',
        agent_standing_presets: { official_full: true },
        model_env_extra: { 'claude-sonnet-5-5': 'OLD_SENTENCE' },
        model_env_extra_presets: { official_full: true },
        persona_env_instructions_presets: { official_full: true },
      },
      'official_full'
    )
      .map((block) => block.text)
      .join('\n')
    expect(text).not.toContain('OLD_')
    expect(text).not.toContain('MODEL SENTENCE')
    expect(text).not.toContain('INSTRUCTIONS')
    expect(text).toContain(CLI_IDENTITY)
  })

  it('still counts the two hidden keys when deciding whether the environment is sent', () => {
    const compat = {
      persona_block_presets: { official_full: { env: false } },
      model_env_extra_presets: { official_full: true },
    }
    expect(isPresetEnvSent(compat, 'official_full')).toBe(true)
    expect(ids(compat, 'official_full')).toEqual(
      expect.arrayContaining(['env', 'env_timezone', 'env_locale'])
    )
    expect(ids(compat, 'official_full')).not.toContain('env_extra')
  })

  it('sends the whole environment when the runtime switch is off but a sub switch is on', () => {
    const off = {
      persona_block_presets: { official_full: { env: false } },
    }
    expect(isPresetEnvSent(off, 'official_full')).toBe(false)
    expect(
      presetFlagEnabled(off, 'persona_timezone_presets', 'official_full')
    ).toBe(false)

    const withTimezone = {
      ...off,
      persona_timezone_presets: { official_full: true },
    }
    expect(
      presetFlagEnabled(withTimezone, 'persona_locale_presets', 'official_full')
    ).toBe(true)
    expect(ids(withTimezone, 'official_full')).toContain('env')
  })
})

describe('switch writes', () => {
  it('stores only the toggled preset and drops an unsaved change back to default', () => {
    const off = setPresetFlag(
      {},
      'persona_timezone_presets',
      'official',
      false,
      {}
    )
    expect(off).toEqual({ persona_timezone_presets: { official: false } })
    expect(
      setPresetFlag(off, 'persona_timezone_presets', 'official', true, {})
    ).toEqual({})
    expect(
      setPresetFlag(off, 'persona_timezone_presets', 'official', true, off)
    ).toEqual({ persona_timezone_presets: { official: true } })
  })

  it('writes guidance to both keys the gateway reads and keeps other block ids', () => {
    const stored = {
      persona_block_presets: { official: { caller_system: false } },
    }
    const next = setPresetSection(stored, 'official', 'guidance', true, stored)
    expect(next).toEqual({
      ...stored,
      persona_guidance_presets: { official: true },
    })
    expect(isPresetSectionEnabled(next, 'official', 'guidance')).toBe(true)
  })

  it('honors the legacy persona_harness_presets fallback', () => {
    const stored = { persona_harness_presets: { official: true } }
    expect(isPresetSectionEnabled(stored, 'official', 'harness')).toBe(true)
    const off = setPresetSection(stored, 'official', 'harness', false, stored)
    expect(isPresetSectionEnabled(off, 'official', 'harness')).toBe(false)
  })
})
