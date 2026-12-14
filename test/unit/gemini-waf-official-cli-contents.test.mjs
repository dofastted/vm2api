import assert from 'node:assert/strict'
import { describe, it } from 'node:test'

import {
  canonicalizeInboundForAntigravity,
  normalizeGeminiOutboundPrompt,
  previewGeminiWafSanitizer,
} from '../../src/lib/gemini/prompt-normalizer.mjs'
import {
  DEFAULT_GEMINI_WAF_SANITIZER_CONFIG,
  getGeminiWafCatalog,
  mergeGeminiWafSanitizerConfig,
  normalizeGeminiWafSanitizerConfig,
  validateGeminiWafSanitizerPatch,
} from '../../src/lib/gemini/waf-prompt-sanitizer.mjs'

const SYNTHETIC_AGY_SYSTEM =
  '<identity>\nYou are Antigravity, designed by Google Deepmind team.\n</identity>\nFollow all workspace rules.'

const SYNTHETIC_WRAPPED_USER =
  '<system-reminder>\nYou are Cline, an interactive CLI coding agent built on Claude Code.\n</system-reminder>\nPlease inspect src/app.ts.'

describe('gemini.waf_sanitizer.sanitize_official_cli_contents', () => {
  it('defaults to false, validates boolean type, merges, and exposes catalog rule group', () => {
    assert.equal(DEFAULT_GEMINI_WAF_SANITIZER_CONFIG.sanitize_official_cli_contents, false)
    assert.equal(normalizeGeminiWafSanitizerConfig({}).sanitize_official_cli_contents, false)
    assert.equal(
      normalizeGeminiWafSanitizerConfig({ sanitize_official_cli_contents: true }).sanitize_official_cli_contents,
      true,
    )
    assert.equal(
      normalizeGeminiWafSanitizerConfig({ sanitize_official_cli_contents: 'true' }).sanitize_official_cli_contents,
      false,
    )

    assert.doesNotThrow(() => validateGeminiWafSanitizerPatch({ sanitize_official_cli_contents: true }))
    assert.doesNotThrow(() => validateGeminiWafSanitizerPatch({ sanitize_official_cli_contents: false }))
    assert.throws(
      () => validateGeminiWafSanitizerPatch({ sanitize_official_cli_contents: 'yes' }),
      /sanitize_official_cli_contents 必须是布尔值/,
    )

    const mergedOn = mergeGeminiWafSanitizerConfig(DEFAULT_GEMINI_WAF_SANITIZER_CONFIG, {
      sanitize_official_cli_contents: true,
    })
    assert.equal(mergedOn.sanitize_official_cli_contents, true)
    const mergedOff = mergeGeminiWafSanitizerConfig(mergedOn, {
      sanitize_official_cli_contents: false,
    })
    assert.equal(mergedOff.sanitize_official_cli_contents, false)

    const catalog = getGeminiWafCatalog()
    const group = catalog.rule_groups.find((g) => g.config_key === 'sanitize_official_cli_contents')
    assert.ok(group, 'expected catalog rule group for sanitize_official_cli_contents')
    assert.equal(group.track, 'system')
  })

  it('IR path: preserves default agy_cli_strip skip when false and sanitizes contents when true', () => {
    const body = {
      model: 'gemini-2.5-pro',
      systemInstruction: { parts: [{ text: SYNTHETIC_AGY_SYSTEM }] },
      contents: [{ role: 'user', parts: [{ text: SYNTHETIC_WRAPPED_USER }] }],
    }

    const resDefault = normalizeGeminiOutboundPrompt(structuredClone(body), {
      target: 'antigravity',
      policy: {
        preset: 'official_full',
        globalPrompt: '',
        normalization: 'auto',
        inboundSystemMode: 'default',
        systemPlacement: 'contents',
        wafSanitizer: { enabled: true, sanitize_official_cli_contents: false },
      },
      headers: {},
    })
    assert.ok(resDefault.report.rules_applied.includes('inbound_system_agy_cli_strip'))
    assert.equal(resDefault.body.systemInstruction, undefined)
    const defaultUserText = resDefault.body.contents[0].parts.map((p) => p.text || '').join('\n')
    assert.match(defaultUserText, /<system-reminder>/i)
    assert.match(defaultUserText, /\bCline\b/i)

    const resEnforced = normalizeGeminiOutboundPrompt(structuredClone(body), {
      target: 'antigravity',
      policy: {
        preset: 'official_full',
        globalPrompt: '',
        normalization: 'auto',
        inboundSystemMode: 'default',
        systemPlacement: 'contents',
        wafSanitizer: { enabled: true, sanitize_official_cli_contents: true },
      },
      headers: {},
    })
    assert.ok(resEnforced.report.rules_applied.includes('inbound_system_agy_cli_strip'))
    assert.equal(resEnforced.body.systemInstruction, undefined)
    const enforcedUserText = resEnforced.body.contents[0].parts.map((p) => p.text || '').join('\n')
    assert.doesNotMatch(enforcedUserText, /<system-reminder>/i)
    assert.doesNotMatch(enforcedUserText, /\bCline\b/i)
    assert.doesNotMatch(enforcedUserText, /\bClaude Code\b/i)
    assert.match(enforcedUserText, /Please inspect src\/app\.ts\./)
  })

  it('Wire paths (gemini / anthropic / openai-chat / openai-responses): sanitizes contents and tool billing when enabled', () => {
    const cases = [
      {
        protocol: 'gemini',
        body: {
          model: 'gemini-2.5-pro',
          systemInstruction: { parts: [{ text: SYNTHETIC_AGY_SYSTEM }] },
          contents: [{ role: 'user', parts: [{ text: SYNTHETIC_WRAPPED_USER }] }],
        },
        readUser: (out) => out.contents[0].parts.map((p) => p.text || '').join('\n'),
      },
      {
        protocol: 'anthropic',
        body: {
          model: 'claude-sonnet-4-6',
          system: SYNTHETIC_AGY_SYSTEM,
          messages: [
            { role: 'user', content: SYNTHETIC_WRAPPED_USER },
            {
              role: 'assistant',
              content: [{ type: 'tool_use', id: 'tu_1', name: 'read_file', input: { path: 'a.ts' } }],
            },
            {
              role: 'user',
              content: [
                {
                  type: 'tool_result',
                  tool_use_id: 'tu_1',
                  content: 'x-anthropic-billing-header: cc_version=2.1.0; cc_entrypoint=cli\nok',
                },
              ],
            },
          ],
        },
        readUser: (out) =>
          out.messages.map((m) => (typeof m.content === 'string' ? m.content : JSON.stringify(m.content))).join('\n'),
      },
      {
        protocol: 'openai-chat',
        body: {
          model: 'gemini-2.5-pro',
          messages: [
            { role: 'system', content: SYNTHETIC_AGY_SYSTEM },
            { role: 'user', content: SYNTHETIC_WRAPPED_USER },
          ],
        },
        readUser: (out) => out.messages.map((m) => String(m.content || '')).join('\n'),
      },
      {
        protocol: 'openai-responses',
        body: {
          model: 'gemini-2.5-pro',
          instructions: SYNTHETIC_AGY_SYSTEM,
          input: [{ role: 'user', content: SYNTHETIC_WRAPPED_USER }],
        },
        readUser: (out) => out.input.map((m) => JSON.stringify(m.content || '')).join('\n'),
      },
    ]

    for (const tc of cases) {
      const offRes = canonicalizeInboundForAntigravity(tc.protocol, structuredClone(tc.body), {
        policy: {
          preset: 'official_full',
          globalPrompt: '',
          normalization: 'auto',
          inboundSystemMode: 'default',
          systemPlacement: 'contents',
          wafSanitizer: { enabled: true, sanitize_official_cli_contents: false },
        },
        headers: {},
      })
      assert.ok(offRes.report.rules_applied.includes('inbound_system_agy_cli_strip'), `${tc.protocol} off strip`)
      const offText = tc.readUser(offRes.body)
      assert.match(offText, /\bCline\b/i, `${tc.protocol} off should preserve contents by default`)

      const onRes = canonicalizeInboundForAntigravity(tc.protocol, structuredClone(tc.body), {
        policy: {
          preset: 'official_full',
          globalPrompt: '',
          normalization: 'auto',
          inboundSystemMode: 'default',
          systemPlacement: 'contents',
          wafSanitizer: { enabled: true, sanitize_official_cli_contents: true },
        },
        headers: {},
      })
      assert.ok(onRes.report.rules_applied.includes('inbound_system_agy_cli_strip'), `${tc.protocol} on strip`)
      const onText = tc.readUser(onRes.body)
      assert.doesNotMatch(onText, /<system-reminder>/i, `${tc.protocol} on should unwrap system-reminder`)
      assert.doesNotMatch(onText, /\bCline\b/i, `${tc.protocol} on should sanitize third-party client brand`)
      assert.doesNotMatch(onText, /\bClaude Code\b/i, `${tc.protocol} on should sanitize Claude Code`)
      if (tc.protocol === 'anthropic') {
        assert.doesNotMatch(
          onText,
          /x-anthropic-billing-header:/i,
          'anthropic on should strip tool_result billing header',
        )
      }
    }
  })

  it('previewGeminiWafSanitizer reflects sanitize_official_cli_contents and keeps google_direct exempt', () => {
    const previewOff = previewGeminiWafSanitizer({
      channel: 'craggemini',
      normalization_mode: 'auto',
      prompt: SYNTHETIC_AGY_SYSTEM,
      user_message: SYNTHETIC_WRAPPED_USER,
      config: { enabled: true, sanitize_official_cli_contents: false },
    })
    assert.equal(previewOff.effective_config.sanitize_official_cli_contents, false)
    assert.match(previewOff.after.user_message, /\bCline\b/i)

    const previewOn = previewGeminiWafSanitizer({
      channel: 'craggemini',
      normalization_mode: 'auto',
      prompt: SYNTHETIC_AGY_SYSTEM,
      user_message: SYNTHETIC_WRAPPED_USER,
      config: { enabled: true, sanitize_official_cli_contents: true },
    })
    assert.equal(previewOn.effective_config.sanitize_official_cli_contents, true)
    assert.doesNotMatch(previewOn.after.user_message, /\bCline\b/i)
    assert.doesNotMatch(previewOn.after.user_message, /<system-reminder>/i)

    const directRes = previewGeminiWafSanitizer({
      channel: 'google_direct',
      normalization_mode: 'auto',
      prompt: SYNTHETIC_AGY_SYSTEM,
      user_message: SYNTHETIC_WRAPPED_USER,
      config: { enabled: true, sanitize_official_cli_contents: true },
    })
    assert.equal(directRes.changed, false)
    assert.equal(directRes.after.user_message, SYNTHETIC_WRAPPED_USER)
  })
})
