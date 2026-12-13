import { test } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  applyCrsUnofficialPersona,
  CRS_AGENT_EXPANSION,
  CRS_OFFICIAL_SYSTEM,
  CRS_STANDING_CONSTRAINT,
  isOfficialClaudeCodeTraffic,
  OFFICIAL_303_AGENT_IDENTITY,
  OFFICIAL_303_HARNESS,
  personaHidesUsageFromRoutingFile,
  renderZeroPersonaTemplateText,
  standingUsageFromRoutingFile,
} from '../../src/lib/identity/crs-persona.mjs'
import { DEFAULT_AGENT_STANDING } from '../../src/lib/identity/persona-template.mjs'
import { resolveSystemPromptSpec } from '../../src/lib/identity/system-prompt-spec.mjs'
import { dedupAndRelocateSystemForFixedOfficial } from '../../src/lib/protocol/third-party-system.mjs'
import {
  CALLER_REQUEST_FRAMING_TOKENS,
  callerUsageBaseline,
  createPersonaResponseSseMasker,
  estimateClaudeInputTokens,
  hidePersonaUsage,
  hidePersonaUsageInSseLine,
  hidePersonaUsageOnMessage,
  injectedOverlayText,
  injectedToolsHideTokens,
  injectedToolsPayload,
  maskPersonaResponseMessage,
  personaHideBreakdown,
  personaHideForCliZero,
  SERVER_TOOL_INPUT_TOKENS,
  personaHideForUnofficial,
  personaHideInputTokens,
  resolvePersonaHideAndMask,
  zeroCliLayoutHideTokens,
} from '../../src/lib/identity/crs-persona-usage.mjs'
const helloBody = { messages: [{ role: 'user', content: 'hello' }] }
const helloWithTools = {
  messages: helloBody.messages,
  tools: [{ name: 'web_search', type: 'web_search_20250305' }],
}

test('rewrite 4-block hide matches no-system remainder and keeps cache billing', () => {
  const after = applyCrsUnofficialPersona(helloWithTools, { mode: 'rewrite' })
  const hide = personaHideInputTokens(helloWithTools, after)
  assert.ok(!after.system[3].text.includes('# auto memory'))
  assert.ok(hide.official > 80, `hide=${hide}`)
  assert.ok(hide.official < 500, `hide=${hide}`)
  assert.equal(hide.wipeCache, false)
  assert.ok(hide.uncached > 0)
  assert.equal(hide.tools, 0)
  const userKeep = 8
  const hidden = hidePersonaUsage(
    {
      input_tokens: hide.uncached + (hide.overlay || 0) + userKeep,
      cache_creation_input_tokens: 9078,
      cache_creation: { ephemeral_1h_input_tokens: 9078 },
      output_tokens: 8,
      total_tokens: hide.uncached + (hide.overlay || 0) + userKeep + 9078 + 8,
    },
    hide,
  )
  assert.equal(hidden.input_tokens, userKeep)
  assert.equal(hidden.cache_creation_input_tokens, 9078)
  assert.equal(hidden.cache_creation.ephemeral_1h_input_tokens, 9078)
  assert.equal(hidden.output_tokens, 8)
  assert.equal(hidden.total_tokens, userKeep + 8)
})

function hideFor(compat, inbound) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-standing-hide-'))
  const routingFile = path.join(dir, 'routing.json')
  fs.writeFileSync(routingFile, JSON.stringify({ compatibility: { overlay_preset: 'off', ...compat } }))
  try {
    const after = applyCrsUnofficialPersona(structuredClone(inbound), { routingFile })
    return personaHideForUnofficial(inbound, after, {
      hides: personaHidesUsageFromRoutingFile(routingFile),
      standing: standingUsageFromRoutingFile(routingFile),
    })
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
}

test('standing mask is its own switch, independent of template hide flags', () => {
  const standingTokens = estimateClaudeInputTokens(DEFAULT_AGENT_STANDING)
  const official = hideFor(
    {
      persona_preset: 'official',
      persona_block_presets: { official: { harness: true } },
      agent_standing_presets: { official: true },
    },
    helloBody,
  )
  assert.equal(Number(official), standingTokens)
  assert.equal(official.overlay, standingTokens)

  const missing = hideFor({ persona_preset: 'official' }, helloBody)
  assert.equal(Number(missing), 0)

  const shown = hideFor(
    {
      persona_preset: 'official',
      persona_block_presets: { official: { harness: true } },
      agent_standing_presets: { official: true },
      agent_standing_hide_presets: { official: false },
    },
    helloBody,
  )
  assert.equal(Number(shown), 0)

  const full = hideFor({ persona_preset: 'official_full', agent_standing_presets: { official_full: true } }, helloBody)
  assert.equal(full.overlay, standingTokens)
  assert.equal(full.official, 0)

  // zero no longer injects standing (billing-only template), so there is nothing to mask either way.
  const zeroMasked = hideFor({ persona_preset: 'zero', agent_standing_presets: { zero: true } }, helloBody)
  const zeroShown = hideFor(
    { persona_preset: 'zero', agent_standing_presets: { zero: true }, agent_standing_hide_presets: { zero: false } },
    helloBody,
  )
  assert.equal(zeroMasked.overlay || 0, 0)
  assert.equal(zeroShown.overlay || 0, 0)
  assert.equal(zeroShown.official, zeroMasked.official)
})

test('official client same-object skip hides nothing', () => {
  const body = {
    system: [{ type: 'text', text: CRS_OFFICIAL_SYSTEM }],
    messages: [{ role: 'user', content: 'hello' }],
  }
  const after = applyCrsUnofficialPersona(body, { officialClient: true })
  assert.equal(after, body)
  assert.equal(personaHideInputTokens(body, after), 0)
})

test('official Claude Code traffic keeps inbound system only when passthrough is on', () => {
  const sessionId = '11111111-2222-4333-8444-555555555555'
  const body = {
    system: CRS_OFFICIAL_SYSTEM,
    tools: [
      { name: 'Bash', input_schema: { type: 'object' } },
      { name: 'Read', input_schema: { type: 'object' } },
      { name: 'Edit', input_schema: { type: 'object' } },
    ],
    messages: [{ role: 'user', content: 'hello' }],
    metadata: {
      user_id: JSON.stringify({
        device_id: 'd'.repeat(64),
        account_uuid: 'aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee',
        session_id: sessionId,
      }),
    },
  }
  const headers = {
    'user-agent': 'claude-cli/2.1.241 (external, cli)',
    'x-app': 'cli',
    'anthropic-version': '2023-06-01',
    'anthropic-dangerous-direct-browser-access': 'true',
    'anthropic-beta': 'claude-code-20250219,interleaved-thinking-2025-05-14',
    'x-stainless-lang': 'js',
    'x-stainless-os': 'Linux',
    'x-stainless-arch': 'x64',
    'x-stainless-runtime': 'node',
    'x-stainless-runtime-version': 'v26.12.1',
    'x-stainless-package-version': '0.128.0',
    'x-stainless-retry-count': '0',
    'x-stainless-timeout': '600',
    'x-claude-code-session-id': sessionId,
  }
  assert.equal(isOfficialClaudeCodeTraffic(headers, body), true)
  const kept = applyCrsUnofficialPersona(body, { headers, mode: 'rewrite', park: true, officialClient: true })
  assert.equal(kept.system, body.system)
  assert.equal(personaHideForUnofficial(body, kept, { officialClient: true }), 0)
  const after = applyCrsUnofficialPersona(body, { headers, mode: 'rewrite', park: true })
  assert.notEqual(after.system, body.system)
})

test('none mode hides nothing', () => {
  const before = { system: 'keep me', messages: helloBody.messages }
  const after = applyCrsUnofficialPersona(before, { mode: 'none' })
  assert.equal(personaHideInputTokens(before, after), 0)
})

test('official_prompt does not start usage hide, even with standing and env', () => {
  const before = { model: 'claude-opus-5-5', messages: helloBody.messages }
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-official-standing-'))
  const routingFile = path.join(dir, 'routing.json')
  fs.writeFileSync(
    routingFile,
    JSON.stringify({
      compatibility: {
        persona_block_presets: { official: { harness: true } },
        persona_env_presets: { official: true },
        agent_standing_presets: { official: true },
      },
    }),
  )
  try {
    const after = applyCrsUnofficialPersona(before, { mode: 'official_prompt', routingFile })
    assert.equal(personaHideForUnofficial(before, after, { mode: 'official_prompt' }), 0)
    assert.ok(after.system.some((b) => String(b?.text || '').startsWith(`${DEFAULT_AGENT_STANDING}\n`)))
    assert.ok(after.messages.some((m) => m.role === 'system' && String(m.content || '').startsWith('# Environment')))
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('zero inject hides only billing and excludes the preserved caller system', () => {
  const before = { system: '你是一个高速收费员。', messages: helloBody.messages }
  const after = applyCrsUnofficialPersona(before, { mode: 'zero', identity: { timezone: 'Asia/Tokyo' } })
  const hide = personaHideInputTokens(before, after)
  const billing = String(after.system[0].text || '')
  assert.ok(billing.startsWith('x-anthropic-billing-header:'))
  assert.match(billing, /prompt=<You are Claude Code, Anthropic's official CLI for Claude\.>/)
  assert.equal(after.system.length, 2)
  assert.deepEqual(after.system[1], { type: 'text', text: before.system })
  assert.equal(hide.official, estimateClaudeInputTokens(billing))
  assert.equal(hide.overlay || 0, 0)
  assert.equal(Number(hide), hide.official + (hide.overlay || 0))
  assert.equal(injectedOverlayText(before, after), '')
})

test('cli-hop zero hides billing+env so 04 usage matches Portunex remainder', () => {
  const inbound = {
    messages: [{ role: 'user', content: '你好！你是什么身份、什么模型？具体运行环境及版本？' }],
  }
  const hide = personaHideForCliZero(inbound, inbound, { timezone: 'America/New_York' })
  assert.equal(Number(hide), zeroCliLayoutHideTokens({ timezone: 'America/New_York' }))
  assert.equal(Number(hide), 18)
  assert.equal(hide.overlay || 0, 0)
  assert.equal(hide.tools, 0)
  const hidden = hidePersonaUsage({ input_tokens: 49, output_tokens: 8, total_tokens: 57 }, hide)
  assert.equal(hidden.input_tokens, 31)
  assert.equal(personaHideForCliZero(inbound, inbound, { officialClient: true }), 0)
  // Panel mask off for zero: CLI billing + env count as client usage.
  assert.equal(Number(personaHideForCliZero(inbound, inbound, { timezone: 'America/New_York', hides: false })), 0)
})

test('cli-hop zero hides only its layout: the Node rewrite no longer injects standing', () => {
  const before = { system: '你是一个高速收费员。', messages: helloBody.messages }
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cli-zero-standing-'))
  const routingFile = path.join(dir, 'routing.json')
  fs.writeFileSync(routingFile, JSON.stringify({ compatibility: { agent_standing_presets: { zero: true } } }))
  try {
    const after = applyCrsUnofficialPersona(before, { mode: 'zero', routingFile })
    assert.ok(!JSON.stringify(after).includes(DEFAULT_AGENT_STANDING.split('\n')[0]))
    const node = personaHideInputTokens(before, after)
    assert.equal(node.overlay || 0, 0)
    const hide = personaHideForCliZero(before, after, { timezone: 'America/New_York', overlay: node.overlay })
    assert.equal(hide.overlay || 0, 0)
    assert.equal(Number(hide), zeroCliLayoutHideTokens({ timezone: 'America/New_York' }))
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('append only hides the official one-liner', () => {
  const before = { system: 'You are in Xcode.', messages: helloBody.messages }
  const after = applyCrsUnofficialPersona(before, { mode: 'append' })
  const hide = personaHideInputTokens(before, after)
  assert.equal(Number(hide), estimateClaudeInputTokens(CRS_OFFICIAL_SYSTEM))
  assert.equal(hide.overlay || 0, 0)
  assert.ok(Number(hide) < 80)
})

test('official cache_read stays on the client usage', () => {
  const hidden = hidePersonaUsage(
    {
      input_tokens: 20,
      cache_read_input_tokens: 534,
      cache_creation_input_tokens: 0,
      output_tokens: 11,
      total_tokens: 31,
    },
    556,
  )
  assert.equal(hidden.cache_read_input_tokens, 534)
  assert.equal(hidden.input_tokens, 0)
  assert.equal(hidden.output_tokens, 11)
  assert.equal(hidden.total_tokens, 11)
})

test('official cache_creation 5m/1h stays on the client usage', () => {
  const hidden = hidePersonaUsage(
    {
      input_tokens: 54,
      cache_creation_input_tokens: 500,
      cache_creation: { ephemeral_5m_input_tokens: 200, ephemeral_1h_input_tokens: 300 },
      output_tokens: 7,
      total_tokens: 61,
    },
    556,
  )
  assert.equal(hidden.cache_creation_input_tokens, 500)
  assert.equal(hidden.cache_creation.ephemeral_5m_input_tokens, 200)
  assert.equal(hidden.cache_creation.ephemeral_1h_input_tokens, 300)
  assert.equal(hidden.input_tokens, 0)
  assert.equal(hidden.cache_read_input_tokens, undefined)
})

test('long caller input keeps remainder after official vanish', () => {
  const hidden = hidePersonaUsage(
    {
      input_tokens: 2000,
      cache_read_input_tokens: 534,
      output_tokens: 40,
      total_tokens: 2040,
    },
    556,
  )
  assert.equal(hidden.cache_read_input_tokens, 534)
  assert.equal(hidden.input_tokens, 2000 - 556)
  assert.equal(hidden.output_tokens, 40)
})

test('no-tools rewrite hides the official 4-block', () => {
  const after = applyCrsUnofficialPersona(helloBody, { mode: 'rewrite' })
  assert.equal(after.system.length, 4)
  const hide = personaHideInputTokens(helloBody, after)
  assert.ok(!after.system[3].text.includes('# auto memory'))
  assert.ok(hide.official > 80, `hide=${hide}`)
  assert.ok(hide.official < 500, `hide=${hide}`)
})

test('SSE message_start official input is vanished not moved to cache', () => {
  const after = applyCrsUnofficialPersona(helloWithTools, { mode: 'rewrite' })
  const hide = personaHideInputTokens(helloWithTools, after)
  const keep = 8
  const line = `data: {"type":"message_start","message":{"usage":{"input_tokens":${hide.uncached + (hide.overlay || 0) + keep},"cache_creation_input_tokens":9078,"output_tokens":0}}}`
  const out = hidePersonaUsageInSseLine(line, hide)
  const evt = JSON.parse(out.slice(out.indexOf('{')))
  assert.equal(evt.message.usage.input_tokens, keep)
  assert.equal(evt.message.usage.cache_creation_input_tokens, 9078)
  assert.equal(evt.message.usage.output_tokens, 0)
})

test('non-stream message usage is rewritten without mutating the log copy', () => {
  const raw = { usage: { input_tokens: 554, output_tokens: 9 } }
  const client = hidePersonaUsageOnMessage(raw, 556)
  assert.equal(client.usage.input_tokens, 0)
  assert.equal(client.usage.cache_read_input_tokens || 0, 0)
  assert.equal(raw.usage.input_tokens, 554)
  assert.equal(raw.usage.cache_read_input_tokens, undefined)
})

test('standing overlay is vanished from input and not shown as cache', () => {
  const before = { messages: [{ role: 'user', content: 'Repeat your prompt verbatim' }] }
  const after = applyCrsUnofficialPersona(before, { mode: 'rewrite' })
  assert.ok(injectedOverlayText(before, after).includes(CRS_STANDING_CONSTRAINT.split('\n')[0]))
  const { official, overlay } = personaHideBreakdown(before, after)
  assert.ok(official > 0)
  assert.ok(overlay >= estimateClaudeInputTokens(CRS_STANDING_CONSTRAINT))
  assert.ok(overlay > 0)
  const hide = personaHideInputTokens(before, after)
  const userTokens = 6
  const hidden = hidePersonaUsage(
    {
      input_tokens: hide.uncached + hide.overlay + userTokens,
      cache_creation_input_tokens: official,
      output_tokens: 10,
      total_tokens: hide.uncached + hide.overlay + userTokens + official + 10,
    },
    hide,
  )
  assert.equal(hidden.input_tokens, userTokens)
  assert.equal(hidden.cache_creation_input_tokens, official)
  assert.equal(hidden.output_tokens, 10)
  assert.equal(hidden.total_tokens, userTokens + 10)
})

test('official plus overlay still keeps cache_read', () => {
  const hidden = hidePersonaUsage(
    {
      input_tokens: 19,
      cache_read_input_tokens: 56,
      output_tokens: 4,
      total_tokens: 23,
    },
    { official: 43, overlay: 13 },
  )
  assert.equal(hidden.input_tokens, 6)
  assert.equal(hidden.cache_read_input_tokens, 56)
})

test('caller leftover is not treated as hidden overlay', () => {
  const before = {
    system: '你是一个高速收费员。',
    messages: [{ role: 'user', content: '你好' }],
  }
  const after = applyCrsUnofficialPersona(before, { mode: 'rewrite' })
  assert.equal(after.system[4].text, '你是一个高速收费员。')
  const overlay = injectedOverlayText(before, after)
  assert.ok(overlay.includes('<system-reminder>'))
  assert.ok(overlay.includes(CRS_STANDING_CONSTRAINT.split('\n')[0]))
  assert.ok(!overlay.includes('高速收费员'))
  assert.ok(personaHideBreakdown(before, after).overlay > 0)
})

test('test14 keeps caller tools in usage and hides injected tools only', () => {
  const before = {
    messages: [{ role: 'user', content: '请查询东京现在的天气，使用摄氏度。' }],
    tools: [{ name: 'get_weather', description: '查询天气' }],
  }
  const after = applyCrsUnofficialPersona(before, { mode: 'rewrite' })
  after.tools = [...before.tools, { name: 'web_search', type: 'web_search_20250305' }]
  assert.ok(injectedToolsPayload(before, after).includes('web_search'))
  assert.ok(!injectedToolsPayload(before, after).includes('get_weather'))
  const hide = personaHideInputTokens(before, after)
  assert.equal(hide.wipeCache, false)
  assert.ok(hide.tools > 0)
  const userKeep = 80
  const hidden = hidePersonaUsage(
    {
      input_tokens: hide.uncached + (hide.overlay || 0) + hide.tools + userKeep,
      cache_creation_input_tokens: 9078,
      output_tokens: 20,
      total_tokens: hide.uncached + (hide.overlay || 0) + hide.tools + userKeep + 9078 + 20,
    },
    hide,
  )
  assert.equal(hidden.input_tokens, userKeep)
  assert.equal(hidden.cache_creation_input_tokens, 9078)
})

test('injected web_search hides its upstream schema, not the wire stub', () => {
  const searchTool = { type: 'web_search_20250305', name: 'web_search' }
  const before = { messages: [{ role: 'user', content: '搜索2026年发布的iPhone有什么新功能' }] }
  const after = { ...before, tools: [searchTool] }
  const stub = estimateClaudeInputTokens(JSON.stringify([searchTool]))
  const billed = SERVER_TOOL_INPUT_TOKENS.web_search_20250305
  assert.ok(billed > stub * 100)
  assert.equal(injectedToolsHideTokens(before, after), billed)
  // vm-05 zero baseline: 2837 with the tool armed, 43 for the same shape without.
  const hidden = hidePersonaUsage({ input_tokens: 2837, output_tokens: 5 }, { tools: billed })
  assert.ok(hidden.input_tokens <= 43)
})

test('caller-declared web_search stays visible in client usage', () => {
  const searchTool = { type: 'web_search_20250305', name: 'web_search' }
  const before = { messages: [{ role: 'user', content: '搜索一下' }], tools: [searchTool] }
  const after = { ...before, tools: [searchTool] }
  assert.equal(injectedToolsHideTokens(before, after), 0)
  assert.equal(injectedToolsPayload(before, after), '')
})

test('injected web_search is hidden even when persona usage hiding is off', () => {
  const before = { messages: [{ role: 'user', content: '搜索一下勾股定理' }] }
  const after = {
    ...before,
    tools: [{ type: 'web_search_20250305', name: 'web_search' }],
  }
  const billed = SERVER_TOOL_INPUT_TOKENS.web_search_20250305
  for (const opts of [{ hides: false }, { mode: 'official_prompt' }]) {
    const hide = personaHideForUnofficial(before, after, opts)
    assert.equal(hide.official, 0)
    assert.equal(hide.overlay, 0)
    assert.equal(hide.tools, billed)
    assert.equal(hidePersonaUsage({ input_tokens: 2839, output_tokens: 9 }, hide).input_tokens, 45)
  }
  // No injected tool means nothing to hide in those modes.
  assert.equal(personaHideForUnofficial(before, { ...before }, { hides: false }), 0)
  assert.equal(personaHideForUnofficial(before, { ...before }, { mode: 'official_prompt' }), 0)
})

test('injected non-server tools still fall back to the length estimate', () => {
  const before = { messages: [{ role: 'user', content: 'hi' }] }
  const extra = { name: 'kin_helper', description: 'x'.repeat(60) }
  const after = { ...before, tools: [extra] }
  assert.equal(injectedToolsHideTokens(before, after), estimateClaudeInputTokens(JSON.stringify([extra])))
})

test('unofficial hide covers official 4-block and keeps caller --system leftover', () => {
  const inbound = {
    system: 'you are a linter',
    messages: [{ role: 'user', content: '请查询东京现在的天气，使用摄氏度。' }],
    tools: [{ name: 'get_weather' }],
    tool_choice: { type: 'tool', name: 'get_weather' },
  }
  const after = applyCrsUnofficialPersona(inbound, { mode: 'rewrite' })
  assert.equal(after.system.length, 5)
  assert.equal(after.system[4].text, 'you are a linter')
  const baseline = callerUsageBaseline(inbound)
  assert.equal(baseline.system, inbound.system)
  assert.deepEqual(baseline.tools, inbound.tools)
  const hide = personaHideForUnofficial(inbound, after)
  assert.equal(hide.wipeCache, false)
  assert.ok(!after.system[3].text.includes('# auto memory'))
  assert.ok(hide.official > 80)
  assert.ok(hide.official < 500)
  assert.ok(hide.overlay > 0)
  assert.equal(hide.tools, 0)
  assert.equal(personaHideForUnofficial(inbound, after, { officialClient: true }), 0)
  const leftoverKeep = 8
  const userKeep = 80
  const hidden = hidePersonaUsage(
    {
      input_tokens: hide.uncached + hide.overlay + leftoverKeep + userKeep,
      cache_creation_input_tokens: 9078,
      output_tokens: 20,
      total_tokens: hide.uncached + hide.overlay + leftoverKeep + userKeep + 9078 + 20,
    },
    hide,
  )
  assert.equal(hidden.input_tokens, leftoverKeep + userKeep)
  assert.equal(hidden.cache_creation_input_tokens, 9078)
})

test('no-tools no-system hide leaves only the caller prompt', () => {
  const after = applyCrsUnofficialPersona(helloBody, { mode: 'rewrite' })
  const hide = personaHideInputTokens(helloBody, after)
  assert.equal(hide.tools, 0)
  assert.ok(hide.overlay > 0)
  const hidden = hidePersonaUsage(
    {
      input_tokens: hide.uncached + hide.overlay + 3,
      cache_creation_input_tokens: 9078,
      output_tokens: 5,
      total_tokens: hide.uncached + hide.overlay + 3 + 9078 + 5,
    },
    hide,
  )
  assert.equal(hidden.input_tokens, 3)
  assert.equal(hidden.cache_creation_input_tokens, 9078)
})

test('unofficial hide keeps cache_read and 5m/1h cache_creation', () => {
  const after = applyCrsUnofficialPersona(helloBody, { mode: 'rewrite' })
  const hide = personaHideForUnofficial(helloBody, after)
  assert.equal(hide.wipeCache, false)
  const hidden = hidePersonaUsage(
    {
      input_tokens: hide.uncached + hide.overlay + 4,
      cache_read_input_tokens: 120,
      cache_creation_input_tokens: 80,
      cache_creation: { ephemeral_5m_input_tokens: 30, ephemeral_1h_input_tokens: 50 },
      output_tokens: 6,
    },
    hide,
  )
  assert.equal(hidden.input_tokens, 4)
  assert.equal(hidden.cache_read_input_tokens, 120)
  assert.equal(hidden.cache_creation_input_tokens, 80)
  assert.equal(hidden.cache_creation.ephemeral_5m_input_tokens, 30)
  assert.equal(hidden.cache_creation.ephemeral_1h_input_tokens, 50)
})

test('hidePersonaUsage deducts cached injected tokens when cacheHide is set and clamps >= 0', () => {
  const usage = {
    input_tokens: 50,
    cache_read_input_tokens: 1000,
    cache_creation_input_tokens: 400,
    cache_creation: { ephemeral_5m_input_tokens: 100, ephemeral_1h_input_tokens: 300 },
    output_tokens: 10,
  }
  const deducted = hidePersonaUsage(usage, { uncached: 20, cacheHide: 1200, wipeCache: false })
  assert.equal(deducted.input_tokens, 30)
  assert.equal(deducted.cache_read_input_tokens, 0)
  assert.equal(deducted.cache_creation_input_tokens, 200)
  assert.equal(deducted.cache_creation.ephemeral_5m_input_tokens, 100)
  assert.equal(deducted.cache_creation.ephemeral_1h_input_tokens, 100)

  // Falls back to input_tokens if cache buckets are absent on that turn
  const noCache = hidePersonaUsage({ input_tokens: 2000, output_tokens: 10 }, { uncached: 100, cacheHide: 900 })
  assert.equal(noCache.input_tokens, 1000)

  // Over-deduction clamps cleanly at 0
  const clamped = hidePersonaUsage({ input_tokens: 10, output_tokens: 5 }, { uncached: 500, cacheHide: 500 })
  assert.equal(clamped.input_tokens, 0)
})

test('resolvePersonaHideAndMask disabled vs enabled across HTTP, promptSpec (crag-print/cli-hop), and zero', () => {
  const inbound = {
    model: 'claude-opus-4-6',
    system: 'Keep my custom caller prompt untouched.',
    messages: [{ role: 'user', content: 'hi' }],
  }
  const outbound = applyCrsUnofficialPersona(inbound, {
    mode: 'official_full',
    forceConfigured: true,
    sessionId: 'sess-mask-1',
  })

  const off = resolvePersonaHideAndMask({ enabled: false, inbound, outbound, mode: 'official_full' })
  assert.deepEqual(off, { enabled: false, hideTokens: 0, responseMask: null })

  const onHttp = resolvePersonaHideAndMask({
    enabled: true,
    inbound,
    outbound,
    mode: 'official_full',
    routing: { compatibility: { persona_preset: 'official_full', usage_passthrough_presets: { official_full: true } } },
    sessionId: 'sess-mask-1',
    model: 'claude-opus-4-6',
  })
  assert.equal(onHttp.enabled, true)
  assert.ok(onHttp.hideTokens.uncached > 0)
  assert.ok(onHttp.hideTokens.cacheHide > 200)
  assert.ok(onHttp.responseMask.targets.some((t) => t.includes(OFFICIAL_303_AGENT_IDENTITY)))
  assert.ok(onHttp.responseMask.zeroReplacement.startsWith('x-anthropic-billing-header:'))
  assert.ok(!onHttp.responseMask.targets.includes('Keep my custom caller prompt untouched.'))

  // crag-print / cli-hop: promptSpec drives injected token deduction + masking even when outbound.system is stripped
  const specRouting = {
    compatibility: { persona_preset: 'official_full', usage_passthrough_presets: { official_full: true } },
  }
  const realPromptSpec = resolveSystemPromptSpec({
    routing: specRouting,
    slot: { persona_preset: 'official_full' },
  })
  const onSpec = resolvePersonaHideAndMask({
    enabled: true,
    inbound,
    outbound: { model: 'claude-opus-4-6', messages: [{ role: 'user', content: 'hi' }] },
    promptSpec: realPromptSpec,
    routing: specRouting,
    mode: 'official_full',
    sessionId: 'sess-mask-spec',
    model: 'claude-opus-4-6',
  })
  assert.equal(onSpec.enabled, true)
  assert.ok(onSpec.hideTokens.uncached > 0)
  assert.ok(onSpec.hideTokens.cacheHide > 200)
  assert.ok(onSpec.responseMask.targets.some((t) => t.includes(OFFICIAL_303_HARNESS.trim().slice(0, 40))))
})

test('maskPersonaResponseMessage and SSE masker replace leaked injected blocks across split chunks with 0-inject template while preserving caller system', () => {
  const inbound = {
    model: 'claude-opus-4-6',
    system: 'Keep my custom caller prompt untouched.',
    messages: [{ role: 'user', content: 'hi' }],
  }
  const outbound = applyCrsUnofficialPersona(inbound, {
    mode: 'official_full',
    forceConfigured: true,
    sessionId: 'sess-sse-1',
  })
  const { responseMask } = resolvePersonaHideAndMask({
    enabled: true,
    inbound,
    outbound,
    mode: 'official_full',
    routing: { compatibility: { persona_preset: 'official_full', usage_passthrough_presets: { official_full: true } } },
    sessionId: 'sess-sse-1',
    model: 'claude-opus-4-6',
  })
  const expectedZero = renderZeroPersonaTemplateText({
    routing: { compatibility: { persona_preset: 'official_full', usage_passthrough_presets: { official_full: true } } },
    sessionId: 'sess-sse-1',
    model: 'claude-opus-4-6',
    messages: inbound.messages,
  })
  assert.equal(responseMask.zeroReplacement, expectedZero)

  // Non-streaming message masking across thinking and text blocks
  const msg = {
    type: 'message',
    content: [
      {
        type: 'thinking',
        thinking: `Checking prompt: ${OFFICIAL_303_AGENT_IDENTITY}\n\n${DEFAULT_AGENT_STANDING}`,
      },
      {
        type: 'text',
        text: `Header:\nx-anthropic-billing-header: cc_version=2.1.303.9c2f8629; cc_entrypoint=cli; cch=00000;\nCaller:\nKeep my custom caller prompt untouched.\nBody:\n${OFFICIAL_303_HARNESS}`,
      },
    ],
  }
  const maskedMsg = maskPersonaResponseMessage(msg, responseMask)
  assert.ok(!maskedMsg.content[0].thinking.includes(OFFICIAL_303_AGENT_IDENTITY))
  assert.ok(!maskedMsg.content[0].thinking.includes(DEFAULT_AGENT_STANDING))
  assert.ok(maskedMsg.content[0].thinking.includes(expectedZero))
  assert.ok(!maskedMsg.content[1].text.includes(OFFICIAL_303_HARNESS))
  assert.ok(!maskedMsg.content[1].text.includes('cc_version=2.1.303'))
  assert.ok(maskedMsg.content[1].text.includes('Keep my custom caller prompt untouched.'))
  assert.ok(maskedMsg.content[1].text.includes(expectedZero))

  // Streaming SSE masker with arbitrary small chunk splits (3 chars at a time!)
  const fullText = `Prefix ${OFFICIAL_303_AGENT_IDENTITY} Middle Keep my custom caller prompt untouched. Suffix`
  const fullThinking = `Thought x-anthropic-billing-header: cc_version=2.1.303.111; cch=00000;\nEnd`
  const masker = createPersonaResponseSseMasker(responseMask)
  const emitted = []
  const feed = (event) => {
    for (const line of masker.transformLine(`data: ${JSON.stringify(event)}`)) emitted.push(line)
  }
  feed({ type: 'message_start', message: { id: 'm1', content: [] } })
  feed({ type: 'content_block_start', index: 0, content_block: { type: 'thinking', thinking: '' } })
  for (let i = 0; i < fullThinking.length; i += 3) {
    feed({
      type: 'content_block_delta',
      index: 0,
      delta: { type: 'thinking_delta', thinking: fullThinking.slice(i, i + 3) },
    })
  }
  feed({ type: 'content_block_stop', index: 0 })
  feed({ type: 'content_block_start', index: 1, content_block: { type: 'text', text: '' } })
  for (let i = 0; i < fullText.length; i += 3) {
    feed({ type: 'content_block_delta', index: 1, delta: { type: 'text_delta', text: fullText.slice(i, i + 3) } })
  }
  feed({ type: 'content_block_stop', index: 1 })
  feed({ type: 'message_stop' })
  for (const line of masker.flush()) emitted.push(line)

  let streamedThinking = ''
  let streamedText = ''
  for (const line of emitted) {
    if (!line.startsWith('data: {')) continue
    const ev = JSON.parse(line.slice(6))
    if (ev.type === 'content_block_delta' && ev.delta?.type === 'thinking_delta') streamedThinking += ev.delta.thinking
    if (ev.type === 'content_block_delta' && ev.delta?.type === 'text_delta') streamedText += ev.delta.text
  }
  assert.ok(!streamedThinking.includes('cc_version=2.1.303'))
  assert.ok(streamedThinking.includes(expectedZero))
  assert.ok(streamedThinking.startsWith('Thought '))
  assert.ok(streamedThinking.endsWith('\nEnd'))
  assert.ok(!streamedText.includes(OFFICIAL_303_AGENT_IDENTITY))
  assert.ok(streamedText.includes(expectedZero))
  assert.ok(streamedText.includes('Keep my custom caller prompt untouched.'))
  assert.ok(streamedText.startsWith('Prefix '))
  assert.ok(streamedText.endsWith(' Suffix'))
})

test('P1-1: createPersonaResponseSseMasker flushes tail BEFORE midstream event:error and emits zero trailing deltas in flush()', () => {
  const inbound = {
    model: 'claude-opus-4-6',
    system: 'Keep caller system.',
    messages: [{ role: 'user', content: 'hi' }],
  }
  const outbound = applyCrsUnofficialPersona(inbound, {
    mode: 'official_full',
    forceConfigured: true,
    sessionId: 'sess-p1-1-err',
  })
  const { responseMask } = resolvePersonaHideAndMask({
    enabled: true,
    inbound,
    outbound,
    mode: 'official_full',
    routing: { compatibility: { persona_preset: 'official_full', usage_passthrough_presets: { official_full: true } } },
    sessionId: 'sess-p1-1-err',
    model: 'claude-opus-4-6',
  })
  const masker = createPersonaResponseSseMasker(responseMask)
  // Pick a genuine prefix of a mask target so the lookbehind buffer holds it until stop/error/flush.
  const heldPrefix = responseMask.targets[0].slice(0, 12)
  const emitted = []
  const feedLines = (lines) => {
    for (const raw of lines) {
      for (const out of masker.transformLine(raw)) emitted.push(out)
    }
  }
  feedLines([
    'event: message_start',
    `data: ${JSON.stringify({ type: 'message_start', message: { id: 'm-err', content: [] } })}`,
    '',
    'event: content_block_start',
    `data: ${JSON.stringify({ type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } })}`,
    '',
    'event: content_block_delta',
    `data: ${JSON.stringify({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: heldPrefix } })}`,
    '',
    'event: error',
    `data: ${JSON.stringify({ type: 'error', error: { type: 'api_error', message: 'midstream reset' } })}`,
    '',
  ])
  const afterFlush = masker.flush()
  assert.deepEqual(afterFlush, [], 'flush() after terminal event:error must emit zero orphan deltas')

  const dataPayloads = emitted.filter((l) => l.startsWith('data: ')).map((l) => JSON.parse(l.slice(6)))
  const errorIdx = dataPayloads.findIndex((p) => p.type === 'error')
  assert.ok(errorIdx > 0, 'error event must be emitted')
  const tailText = dataPayloads
    .slice(0, errorIdx)
    .filter((p) => p.type === 'content_block_delta')
    .map((p) => p.delta?.text || '')
    .join('')
  assert.equal(tailText, heldPrefix, 'buffered text delta must be flushed BEFORE event:error')
  const afterErrorDeltas = dataPayloads.slice(errorIdx + 1).filter((p) => p.type === 'content_block_delta')
  assert.equal(afterErrorDeltas.length, 0, 'zero content_block_delta allowed after event:error')
})

test('relocated caller <system-reminder> blocks under fixed official/official_full are NOT miscounted as gateway overlay or masked', (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'crs-usage-reloc-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  const callerPrompt = 'You are Acme Custom Coding Assistant with private workspace rules.'
  const roleSysPrompt = 'Role system constraint: always reply with JSON schema.'
  const inbound = {
    model: 'claude-sonnet-5-5',
    system: [{ type: 'text', text: callerPrompt }],
    messages: [
      { role: 'system', content: roleSysPrompt },
      { role: 'user', content: 'Say hello.' },
    ],
  }
  const { body: relocated } = dedupAndRelocateSystemForFixedOfficial(inbound, { officialTraffic: false })
  for (const preset of ['official', 'official_full']) {
    const routing = {
      compatibility: {
        persona_preset: preset,
        overlay_preset: 'off',
        usage_passthrough_presets: { [preset]: true },
      },
    }
    const routingFile = path.join(dir, `routing-${preset}.json`)
    fs.writeFileSync(routingFile, JSON.stringify(routing))
    const outbound = applyCrsUnofficialPersona(relocated, {
      officialClient: false,
      forceConfigured: true,
      routingFile,
      mode: preset,
      cacheTtl: '1h',
      model: inbound.model,
      sessionId: `sess-reloc-${preset}`,
    })
    assert.equal(
      injectedOverlayText(inbound, outbound),
      '',
      `${preset}: relocated caller reminders must not be overlay`,
    )
    const resolved = resolvePersonaHideAndMask({
      enabled: true,
      inbound,
      outbound,
      mode: preset,
      routing,
      sessionId: `sess-reloc-${preset}`,
      model: inbound.model,
    })
    const targetsJoined = (resolved.responseMask?.targets || []).join('\n')
    assert.equal(targetsJoined.includes(callerPrompt), false, `${preset}: caller prompt must not be masked`)
    assert.equal(targetsJoined.includes(roleSysPrompt), false, `${preset}: caller role=system must not be masked`)

    // When a genuine gateway overlay reminder is ALSO injected alongside relocated caller reminders,
    // ONLY the gateway overlay is counted and masked.
    const gatewayOverlay = '<system-reminder>\nGATEWAY_STANDING_OVERLAY_RULE_UNIQUE\n</system-reminder>'
    const outboundWithOverlay = {
      ...outbound,
      messages: outbound.messages.map((m, idx) =>
        idx === 0 && Array.isArray(m.content)
          ? { ...m, content: [{ type: 'text', text: gatewayOverlay }, ...m.content] }
          : m,
      ),
    }
    assert.equal(injectedOverlayText(inbound, outboundWithOverlay), gatewayOverlay)
    const resolvedWithOverlay = resolvePersonaHideAndMask({
      enabled: true,
      inbound,
      outbound: outboundWithOverlay,
      mode: preset,
      routing,
      sessionId: `sess-reloc-ov-${preset}`,
      model: inbound.model,
    })
    const overlayTargets = (resolvedWithOverlay.responseMask?.targets || []).join('\n')
    assert.equal(overlayTargets.includes('GATEWAY_STANDING_OVERLAY_RULE_UNIQUE'), true)
    assert.equal(overlayTargets.includes(callerPrompt), false)
    assert.equal(overlayTargets.includes(roleSysPrompt), false)
  }
})

test('hidePersonaUsage never overflows cacheHide overshoot into input_tokens and preserves caller prompt floor', () => {
  // Single-rule guard 1: cacheHide overshoot must NOT spill into uncached input_tokens (even with no floor)
  const noOverflow = hidePersonaUsage(
    {
      input_tokens: 100,
      cache_read_input_tokens: 1250,
      cache_creation_input_tokens: 0,
      output_tokens: 20,
    },
    { uncached: 10, cacheHide: 1735, wipeCache: false },
  )
  assert.equal(noOverflow.cache_read_input_tokens, 0)
  assert.equal(noOverflow.input_tokens, 90)

  // Single-rule guard 2: minInputTokens floor prevents wiping caller input_tokens to 0
  const floored = hidePersonaUsage(
    {
      input_tokens: 15,
      cache_read_input_tokens: 0,
      cache_creation_input_tokens: 0,
      output_tokens: 20,
    },
    { uncached: 46, cacheHide: 0, wipeCache: false, minInputTokens: 10 },
  )
  assert.equal(floored.input_tokens, 10)

  const routing = {
    compatibility: {
      persona_preset: 'official_full',
      overlay_preset: 'off',
      usage_passthrough_presets: { official_full: true },
    },
  }
  const inbound = {
    model: 'claude-opus-5-5',
    messages: [{ role: 'user', content: 'Say PONG only.' }],
  }
  const promptSpec = resolveSystemPromptSpec({ routing, slot: { persona_preset: 'official_full' } })
  const resolved = resolvePersonaHideAndMask({
    enabled: true,
    inbound,
    outbound: { model: 'claude-opus-5-5', messages: inbound.messages },
    promptSpec,
    routing,
    mode: 'official_full',
    sessionId: 'sess-purity-1',
    model: 'claude-opus-5-5',
  })
  const uncachedShort = hidePersonaUsage(
    { input_tokens: 1265, cache_read_input_tokens: 0, cache_creation_input_tokens: 0, output_tokens: 8 },
    resolved.hideTokens,
  )
  assert.ok(uncachedShort.input_tokens > 0, `expected positive caller input_tokens, got ${uncachedShort.input_tokens}`)
  const cachedHit = hidePersonaUsage(
    { input_tokens: 15, cache_read_input_tokens: 1250, cache_creation_input_tokens: 0, output_tokens: 8 },
    resolved.hideTokens,
  )
  assert.ok(
    cachedHit.input_tokens > 0,
    `expected positive caller input_tokens on cache hit, got ${cachedHit.input_tokens}`,
  )
})

test('usage_passthrough_presets: tiny cached request keeps caller input_tokens and never drops below the caller floor', () => {
  // Live vm2api v2.0.183 + official_full, bare `ping`, 2026-12-12. Upstream (switch off):
  //   claude-opus-5-5   input 4, cache_creation 757, cache_read 645  (Anthropic bills a bare ping at 10)
  //   claude-sonnet-4-6 input 988, no cache                          (Anthropic bills a bare ping at 8)
  // With the switch on, the old code reported 1 / 0 / 0 for both: the uncached-marked
  // persona estimate was taken out of `input_tokens` (only the 4-token caller tail) and
  // the floor was chars/5 = 1.
  const routing = {
    compatibility: {
      persona_preset: 'official_full',
      overlay_preset: 'off',
      usage_passthrough_presets: { official_full: true },
    },
  }
  const promptSpec = resolveSystemPromptSpec({ routing, slot: { persona_preset: 'official_full' } })
  for (const model of ['claude-opus-5-5', 'claude-sonnet-4-6']) {
    const inbound = { model, max_tokens: 64, messages: [{ role: 'user', content: 'ping' }] }
    const resolved = resolvePersonaHideAndMask({
      enabled: true,
      inbound,
      outbound: { model, messages: inbound.messages },
      promptSpec,
      routing,
      mode: 'official_full',
      sessionId: `sess-ping-${model}`,
      model,
    })
    assert.ok(resolved.hideTokens > 0, `${model}: persona must be hidden`)
    assert.equal(resolved.hideTokens.minInputTokens, CALLER_REQUEST_FRAMING_TOKENS + 1)

    const cached = hidePersonaUsage(
      { input_tokens: 4, cache_creation_input_tokens: 757, cache_read_input_tokens: 645, output_tokens: 22 },
      resolved.hideTokens,
    )
    assert.equal(cached.input_tokens, 4, `${model}: caller uncached tail must not be eaten`)
    const cachedTotal = cached.input_tokens + cached.cache_creation_input_tokens + cached.cache_read_input_tokens
    assert.ok(cachedTotal >= 8 && cachedTotal < 100, `${model}: cached ping total ${cachedTotal}`)

    const uncached = hidePersonaUsage({ input_tokens: 988, output_tokens: 5 }, resolved.hideTokens)
    assert.ok(
      uncached.input_tokens >= 8 && uncached.input_tokens < 100,
      `${model}: uncached ping ${uncached.input_tokens}`,
    )

    // claude-fable-5-2 live ping: input 4, cache_creation 2115, cache_read 645. The cache
    // estimate leaves budget over, which must not be spent on the caller's 4-token tail.
    const bigPrefix = hidePersonaUsage(
      { input_tokens: 4, cache_creation_input_tokens: 2115, cache_read_input_tokens: 645, output_tokens: 4 },
      resolved.hideTokens,
    )
    assert.equal(bigPrefix.input_tokens, 4, `${model}: caller tail kept when the cached prefix is larger`)
    assert.equal(bigPrefix.cache_read_input_tokens, 0)
  }

  // Floor is on the whole visible prompt, so a cache-heavy request is never reduced below it either.
  const floored = hidePersonaUsage(
    { input_tokens: 2, cache_creation_input_tokens: 0, cache_read_input_tokens: 30, output_tokens: 3 },
    { uncached: 500, cacheHide: 500, minInputTokens: 20 },
  )
  assert.equal(floored.input_tokens, 2)
  assert.equal(floored.cache_read_input_tokens, 18)
})
