import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  dedupAndRelocateSystemForFixedOfficial,
  hasForeignSystemBlock,
  isOfficialCcBoilerplateSystemBlock,
  isWrappedSystemReminder,
  relocateThirdPartySystem,
  thirdPartyRelocateEnabled,
  wrapSystemReminderText,
} from '../../src/lib/protocol/third-party-system.mjs'
import { CRS_OFFICIAL_AGENT_PROMPT, CRS_OFFICIAL_CLI_SYSTEM } from '../../src/lib/identity/crs-persona.mjs'
import {
  OFFICIAL_303_HARNESS,
  OFFICIAL_321_FULL_AGENT_PROMPT,
  OFFICIAL_321_LEGACY_SYSTEM_TEXTS,
  renderOfficial303Guidance,
} from '../../src/lib/identity/official-profiles.mjs'
import { foldThirdPartyRoleSystemMessages } from '../../src/lib/protocol/outbound-attempt.mjs'

const wrap = (text) => `<system-reminder>\n${text}\n</system-reminder>`

const AGENT = 'You are OpenCode, the best coding agent on the planet.\n\nFollow the rules.'
const OPENCLAW =
  'You are a personal assistant running inside OpenClaw.\n\n## OpenClaw Control\nUse the configured workspace.'
const DRIFTED_AGENT = `${CRS_OFFICIAL_AGENT_PROMPT}\n\n# New Section\nVerify the result before replying.`

test('moves the caller system into the first user message', () => {
  const body = {
    model: 'claude-opus-5-5',
    system: [{ type: 'text', text: AGENT, cache_control: { type: 'ephemeral' } }],
    messages: [{ role: 'user', content: 'hi' }],
  }
  const r = relocateThirdPartySystem(body)
  assert.equal(r.moved, true)
  assert.deepEqual(r.body.system, [{ type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM }])
  assert.deepEqual(r.body.messages[0].content, [
    { type: 'text', text: wrap(AGENT), cache_control: { type: 'ephemeral' } },
    { type: 'text', text: 'hi' },
  ])
  assert.equal(body.system[0].text, AGENT, 'input is not mutated')
})

test('caller cache markers move with their blocks in order', () => {
  const hour = { type: 'ephemeral', ttl: '1h' }
  const r = relocateThirdPartySystem({
    system: [
      { type: 'text', text: AGENT, cache_control: hour },
      { type: 'text', text: 'Second', extra: 'dropped' },
      { type: 'text', text: 'Third', cache_control: { type: 'ephemeral' } },
    ],
    messages: [{ role: 'user', content: [{ type: 'text', text: 'hi', cache_control: { type: 'ephemeral' } }] }],
  })
  assert.deepEqual(r.body.messages[0].content, [
    { type: 'text', text: wrap(AGENT), cache_control: hour },
    { type: 'text', text: wrap('Second') },
    { type: 'text', text: wrap('Third'), cache_control: { type: 'ephemeral' } },
    { type: 'text', text: 'hi', cache_control: { type: 'ephemeral' } },
  ])
  assert.equal(r.body.system[0].cache_control, undefined)
})

test('keeps array user content and later turns untouched', () => {
  const r = relocateThirdPartySystem({
    system: AGENT,
    messages: [
      { role: 'user', content: [{ type: 'text', text: 'a', cache_control: { type: 'ephemeral' } }] },
      { role: 'assistant', content: 'b' },
    ],
  })
  assert.equal(r.body.messages[0].content.length, 2)
  assert.equal(r.body.messages[0].content[1].cache_control.type, 'ephemeral')
  assert.equal(r.body.messages[1].content, 'b')
})

test('official identity and billing blocks are not caller content', () => {
  const body = {
    system: [
      { type: 'text', text: 'x-anthropic-billing-header: cc_version=2.1.1; cc_entrypoint=cli;' },
      { type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM },
    ],
    messages: [{ role: 'user', content: 'hi' }],
  }
  const r = relocateThirdPartySystem(body)
  assert.equal(r.moved, false)
  assert.equal(r.body, body)
})

test('identity stays, only the extra block moves; no user turn gets one', () => {
  const r = relocateThirdPartySystem({
    system: [
      { type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM },
      { type: 'text', text: AGENT },
    ],
    messages: [{ role: 'assistant', content: 'x' }],
  })
  assert.equal(r.blocks, 1)
  assert.equal(r.body.messages[0].role, 'user')
  assert.equal(r.body.messages[1].role, 'assistant')
})

for (const [name, system] of [
  ['A: known official prompt with identity', [CRS_OFFICIAL_CLI_SYSTEM, CRS_OFFICIAL_AGENT_PROMPT]],
  ['B: drifted official prompt with identity', [CRS_OFFICIAL_CLI_SYSTEM, DRIFTED_AGENT]],
  ['C: drifted official prompt alone', [DRIFTED_AGENT]],
]) {
  test(`${name} does not open the gate`, () => {
    // What protects official traffic is the gate, not the mover: with
    // `officialTraffic` true and the gate shut, handle-protocol never calls
    // `relocateThirdPartySystem` for these bodies. The mover is deliberately
    // greedy (see splitSystem) because a third-party caller reaches it through
    // `!officialTraffic`, and everything that is not known-official boilerplate
    // has to leave `system` there. So assert the gate, not the mover.
    assert.equal(hasForeignSystemBlock(system), false)
  })
}

test('D: only the independent OpenClaw block is relocated beside an official agent prompt', () => {
  const body = {
    system: [CRS_OFFICIAL_CLI_SYSTEM, CRS_OFFICIAL_AGENT_PROMPT, OPENCLAW].map((text) => ({ type: 'text', text })),
    messages: [{ role: 'user', content: 'hi' }],
  }

  assert.equal(hasForeignSystemBlock(body.system), true)
  const r = relocateThirdPartySystem(body)
  assert.equal(r.moved, true)
  assert.deepEqual(r.body.system, [{ type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM }])
  assert.deepEqual(r.body.messages[0].content, [
    { type: 'text', text: wrap(OPENCLAW) },
    { type: 'text', text: 'hi' },
  ])
})

test('V5: embedded third-party clone inside an official agent block opens the gate and relocates', () => {
  const system = `${CRS_OFFICIAL_AGENT_PROMPT}\n\n${OPENCLAW}`
  assert.equal(hasForeignSystemBlock(system), true)
  const embeddedOpenCode = `${CRS_OFFICIAL_CLI_SYSTEM}\n\n${AGENT}`
  assert.equal(hasForeignSystemBlock(embeddedOpenCode), true)
  const r = relocateThirdPartySystem(
    { system: [{ type: 'text', text: system }], messages: [{ role: 'user', content: 'hi' }] },
    { onlyForeign: true },
  )
  assert.equal(r.moved, true)
  assert.deepEqual(r.body.system, [{ type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM }])
})

test('V9: third-party messages[].role=system turns relocate into the first user message', () => {
  const r = relocateThirdPartySystem({
    model: 'claude-sonnet-5',
    messages: [
      { role: 'system', content: AGENT },
      { role: 'user', content: 'hi' },
    ],
  })
  assert.equal(r.moved, true)
  assert.equal(r.blocks, 1)
  assert.equal(r.body.messages.length, 1)
  assert.equal(r.body.messages[0].role, 'user')
  assert.deepEqual(r.body.messages[0].content, [
    { type: 'text', text: wrap(AGENT) },
    { type: 'text', text: 'hi' },
  ])
})

test('no system or no messages is a no-op', () => {
  assert.equal(relocateThirdPartySystem({ messages: [{ role: 'user', content: 'x' }] }).moved, false)
  assert.equal(relocateThirdPartySystem({ system: AGENT, messages: [] }).moved, false)
  assert.equal(relocateThirdPartySystem(null).moved, false)
})

test('switch: follows claude_code_only, but V10 keeps onlyForeign relocation enabled when on', () => {
  assert.equal(thirdPartyRelocateEnabled(null), true)
  assert.equal(thirdPartyRelocateEnabled({ compatibility: {} }), true)
  assert.equal(thirdPartyRelocateEnabled({ compatibility: { claude_code_only: false } }), true)
  assert.equal(thirdPartyRelocateEnabled({ compatibility: { claude_code_only: true } }), false)
  assert.equal(thirdPartyRelocateEnabled({ compatibility: { claude_code_only: true } }, { onlyForeign: true }), true)
})

// The gate and the mover answer different questions and must not share a
// predicate. `hasForeignSystemBlock` is strict so official traffic is never
// relocated; `splitSystem` stays greedy so a third-party caller's prompt still
// leaves `system`. A third-party agent prompt routinely carries a
// `# Environment` section or the official agent wording, and treating those as
// official in the mover would leave them in `system` and reintroduce the
// upstream 400 this module exists to prevent.
test('a third-party prompt still relocates even when it carries official-looking markers', () => {
  for (const text of [
    'You are OpenCode, a coding agent.\n\n# Environment\ncwd: /tmp',
    'You are an interactive agent that helps users with software engineering tasks. Built by Acme.',
    'You are Cline, a highly skilled software engineer.',
  ]) {
    const r = relocateThirdPartySystem({
      system: [{ type: 'text', text }],
      messages: [{ role: 'user', content: 'hi' }],
    })
    assert.equal(r.moved, true, text.slice(0, 40))
    assert.equal(r.blocks, 1)
    assert.deepEqual(r.body.system, [{ type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM }])
    assert.deepEqual(r.body.messages[0].content, [
      { type: 'text', text: wrap(text) },
      { type: 'text', text: 'hi' },
    ])
  }
})

// These are the shapes the gate protects: for genuine official traffic
// `officialTraffic` is true, so relocation runs only when the gate says a block
// is positively foreign. An official prompt that drifted past
// KNOWN_OFFICIAL_SYSTEM_TEXTS must not make the gate fire, or every official
// request would be relocated on the next CLI release.
test('the gate stays shut for official traffic, including a drifted official prompt', () => {
  const ident = "You are Claude Code, Anthropic's official CLI for Claude."
  const drifted = `${CRS_OFFICIAL_AGENT_PROMPT}\n\n# New Section\nA line the next CLI version added.`
  const blocks = (texts) => texts.map((text) => ({ type: 'text', text }))

  assert.equal(hasForeignSystemBlock(blocks([ident, CRS_OFFICIAL_AGENT_PROMPT])), false)
  assert.equal(hasForeignSystemBlock(blocks([ident, drifted])), false)
  // Block-count asymmetry must not change the answer: the same drifted text
  // alone has to classify the same way it does beside the identity block.
  assert.equal(hasForeignSystemBlock(blocks([drifted])), false)
})

// A conversation where the client keeps adding a `role: "system"` reminder every few turns.
const reminderTurns = (count) => {
  const messages = [{ role: 'user', content: [{ type: 'text', text: 'task' }] }]
  for (let i = 1; i <= count; i++) {
    messages.push({ role: 'assistant', content: [{ type: 'text', text: `reply ${i}` }] })
    messages.push({ role: 'system', content: [{ type: 'text', text: `reminder ${i}` }] })
    messages.push({ role: 'user', content: [{ type: 'text', text: `follow-up ${i}` }] })
  }
  return messages
}
const texts = (message) => (Array.isArray(message.content) ? message.content.map((b) => b.text) : [message.content])

for (const [label, relocate] of [
  ['relocateThirdPartySystem', (messages) => relocateThirdPartySystem({ model: 'm', messages }).body.messages],
  [
    'foldThirdPartyRoleSystemMessages',
    (messages) => foldThirdPartyRoleSystemMessages({ model: 'm', messages }).messages,
  ],
]) {
  test(`${label}: a role=system turn added later never rewrites earlier turns (#2204)`, () => {
    const before = relocate(reminderTurns(2))
    const after = relocate(reminderTurns(3))
    // Turn 0 and every turn but the last user of the previous request are byte-identical.
    assert.deepEqual(after[0], before[0], 'messages[0] must not change when a later reminder arrives')
    for (let i = 0; i < before.length - 1; i++) assert.deepEqual(after[i], before[i], `messages[${i}] changed`)
    // The new reminder lands after the user turn that precedes it, never in front of the conversation.
    assert.deepEqual(texts(after[0]), ['task', wrap('reminder 1')])
    assert.ok(texts(after.at(-3)).includes(wrap('reminder 3')), 'latest reminder joins the user turn before it')
    assert.equal(
      after.some((m) => m.role === 'system'),
      false,
      'no role=system turn may survive',
    )
  })
}

test('role=system text before the first user turn still leads the first user turn', () => {
  const body = {
    model: 'm',
    messages: [
      { role: 'system', content: 'lead instruction' },
      { role: 'user', content: 'hi' },
      { role: 'assistant', content: 'hello' },
      { role: 'system', content: 'later reminder' },
      { role: 'user', content: 'more' },
    ],
  }
  const out = relocateThirdPartySystem(body).body.messages
  assert.deepEqual(texts(out[0]), [wrap('lead instruction'), 'hi', wrap('later reminder')])
  assert.equal(
    out.some((m) => m.role === 'system'),
    false,
  )
})

test('isWrappedSystemReminder & wrapSystemReminderText are idempotent and wrap half-wrapped text', () => {
  assert.equal(isWrappedSystemReminder('<system-reminder>\nhello\n</system-reminder>'), true)
  assert.equal(
    isWrappedSystemReminder('  <SYSTEM-REMINDER>a</SYSTEM-REMINDER>\n\n<system-reminder>b</system-reminder>  '),
    true,
  )
  assert.equal(isWrappedSystemReminder('<system-reminder>a</system-reminder>\ntrailing bare text'), false)
  assert.equal(isWrappedSystemReminder('leading bare text\n<system-reminder>a</system-reminder>'), false)
  assert.equal(isWrappedSystemReminder('<system-reminder>unclosed'), false)
  assert.equal(isWrappedSystemReminder('   '), false)

  const already = '<system-reminder>\nkeep verbatim\n</system-reminder>'
  assert.equal(wrapSystemReminderText(already), already)
  const half = '<system-reminder>head</system-reminder>\nbody'
  assert.equal(wrapSystemReminderText(half), `<system-reminder>\n${half}\n</system-reminder>`)
})

test('onlyForeign relocation preserves surviving official blocks instead of clobbering system[]', () => {
  const harnessBlock = { type: 'text', text: OFFICIAL_303_HARNESS, cache_control: { type: 'ephemeral', ttl: '1h' } }
  const foreignBlock = {
    type: 'text',
    text: 'Custom MCP instructions',
    cache_control: { type: 'ephemeral', ttl: '5m' },
  }
  const r = relocateThirdPartySystem(
    {
      system: [{ type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM }, harnessBlock, foreignBlock],
      messages: [{ role: 'user', content: 'hi' }],
    },
    { onlyForeign: true },
  )
  assert.equal(r.moved, true)
  assert.deepEqual(r.body.system, [{ type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM }, harnessBlock])
  assert.deepEqual(r.body.messages[0].content, [
    { type: 'text', text: wrap('Custom MCP instructions'), cache_control: { type: 'ephemeral', ttl: '5m' } },
    { type: 'text', text: 'hi' },
  ])
})

test('isOfficialCcBoilerplateSystemBlock & dedupAndRelocateSystemForFixedOfficial strip all CC versions and preserve auxiliary + appended blocks in <system-reminder>', () => {
  const guidance321WithRealMem = renderOfficial303Guidance({ cwd: '/Users/dev/proj', model: 'claude-opus-5-5' })
  const guidanceMythosDelta = renderOfficial303Guidance({ cwd: '/Users/dev/proj', model: 'claude-mythos-5' })
  const legacy210Prompt =
    'You are an interactive CLI tool that helps users with software engineering tasks. Use the instructions below.'
  const future332Harness =
    'You are an agent working with the user toward their goals.\n\n# Harness\nTools run behind a user-selected permission mode.\nNew 2.1.332 paragraph.'
  const topEnv =
    '# Environment\nYou have been invoked in the following environment:\n - Primary working directory: /Users/dev/proj'

  for (const boilerplate of [
    'x-anthropic-billing-header: cc_version=2.1.321.abc; cc_entrypoint=cli; cch=12345;',
    CRS_OFFICIAL_CLI_SYSTEM,
    '__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__',
    CRS_OFFICIAL_AGENT_PROMPT,
    OFFICIAL_303_HARNESS,
    OFFICIAL_321_FULL_AGENT_PROMPT,
    ...OFFICIAL_321_LEGACY_SYSTEM_TEXTS,
    guidance321WithRealMem,
    guidanceMythosDelta,
    legacy210Prompt,
    future332Harness,
    '# Reporting outcomes\n\nReport what actually happened.',
    topEnv,
  ]) {
    assert.equal(
      isOfficialCcBoilerplateSystemBlock(boilerplate),
      true,
      `expected boilerplate: ${boilerplate.slice(0, 60)}`,
    )
  }

  const keepAsReminder = [
    'Always respond in TypeScript.',
    'You write short session titles for the conversation.',
    'You are naming a coding session so the user can pick it out of a long list of sessions.',
    'You are a helpful AI assistant tasked with summarizing conversations for /compact.',
    'You are a file search specialist for Claude Code. Search rapidly.',
    'You are an assistant for performing a web search tool use.',
    `<application_details>\nClaude is powering Cowork mode.\n</application_details>`,
    OPENCLAW,
  ]
  for (const kept of keepAsReminder) {
    assert.equal(isOfficialCcBoilerplateSystemBlock(kept), false, `must not drop: ${kept.slice(0, 60)}`)
  }

  const ccBody = {
    model: 'claude-opus-5-5',
    system: [
      { type: 'text', text: 'x-anthropic-billing-header: cc_version=2.1.296.abc; cc_entrypoint=cli; cch=12345;' },
      { type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM },
      { type: 'text', text: OFFICIAL_303_HARNESS, cache_control: { type: 'ephemeral', ttl: '1h', scope: 'global' } },
      { type: 'text', text: guidance321WithRealMem, cache_control: { type: 'ephemeral', ttl: '1h' } },
      { type: 'text', text: topEnv },
      { type: 'text', text: 'Custom --append-system-prompt rule', cache_control: { type: 'ephemeral', ttl: '5m' } },
      { type: 'text', text: '<system-reminder>\nAlready wrapped MCP note\n</system-reminder>' },
    ],
    messages: [{ role: 'user', content: 'fix the bug' }],
  }
  const deduped = dedupAndRelocateSystemForFixedOfficial(ccBody, { officialTraffic: true })
  assert.equal(deduped.changed, true)
  assert.equal(deduped.moved, true)
  assert.equal('system' in deduped.body, false)
  assert.deepEqual(deduped.body.messages[0].content, [
    {
      type: 'text',
      text: wrap('Custom --append-system-prompt rule'),
      cache_control: { type: 'ephemeral', ttl: '5m' },
    },
    { type: 'text', text: '<system-reminder>\nAlready wrapped MCP note\n</system-reminder>' },
    { type: 'text', text: 'fix the bug' },
  ])
})

test('issue #3084: strips cache_control.scope="global" from moved system and role=system blocks while preserving type/ttl', () => {
  const callerSysCc = { type: 'ephemeral', scope: 'global' }
  const callerSysTtlCc = { type: 'ephemeral', ttl: '1h', scope: 'global' }
  const roleSysCc = { type: 'ephemeral', ttl: '1h', scope: 'global' }

  // 1. Fixed-official mode with third-party caller system + role=system turn
  const fixedCaller = dedupAndRelocateSystemForFixedOfficial(
    {
      model: 'claude-haiku-5-5',
      system: [
        { type: 'text', text: 'You are a helpful assistant.', cache_control: callerSysCc },
        { type: 'text', text: 'Second system rule.', cache_control: callerSysTtlCc },
        { type: 'text', text: 'Scope-only rule.', cache_control: { scope: 'global' } },
      ],
      messages: [
        {
          role: 'system',
          content: [{ type: 'text', text: 'Mid-turn system note.', cache_control: roleSysCc }],
        },
        { role: 'user', content: 'Reply with exactly: ok' },
      ],
    },
    { officialTraffic: false },
  )
  assert.equal(fixedCaller.moved, true)
  assert.equal('system' in fixedCaller.body, false)
  assert.deepEqual(fixedCaller.body.messages[0].content, [
    { type: 'text', text: wrap('You are a helpful assistant.'), cache_control: { type: 'ephemeral' } },
    { type: 'text', text: wrap('Second system rule.'), cache_control: { type: 'ephemeral', ttl: '1h' } },
    { type: 'text', text: wrap('Scope-only rule.') },
    { type: 'text', text: wrap('Mid-turn system note.'), cache_control: { type: 'ephemeral', ttl: '1h' } },
    { type: 'text', text: 'Reply with exactly: ok' },
  ])
  assert.equal(callerSysCc.scope, 'global', 'input cache_control must not be mutated')
  assert.equal(roleSysCc.scope, 'global', 'input role=system cache_control must not be mutated')

  // 2. Fixed-official mode with officialTraffic=true and appended foreign/custom block
  const fixedOfficial = dedupAndRelocateSystemForFixedOfficial(
    {
      model: 'claude-opus-5-5',
      system: [
        { type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM },
        { type: 'text', text: OFFICIAL_303_HARNESS, cache_control: { type: 'ephemeral', ttl: '1h', scope: 'global' } },
        { type: 'text', text: 'Custom appended instruction', cache_control: { type: 'ephemeral', scope: 'global' } },
      ],
      messages: [{ role: 'user', content: 'hi' }],
    },
    { officialTraffic: true },
  )
  assert.deepEqual(fixedOfficial.body.messages[0].content, [
    { type: 'text', text: wrap('Custom appended instruction'), cache_control: { type: 'ephemeral' } },
    { type: 'text', text: 'hi' },
  ])

  // 3. Non-fixed-official relocateThirdPartySystem
  const relocated = relocateThirdPartySystem({
    model: 'claude-sonnet-5',
    system: [{ type: 'text', text: AGENT, cache_control: { type: 'ephemeral', ttl: '1h', scope: 'global' } }],
    messages: [
      { role: 'user', content: 'hello' },
      { role: 'assistant', content: 'world' },
      {
        role: 'system',
        content: [{ type: 'text', text: 'Later rule', cache_control: { type: 'ephemeral', scope: 'global' } }],
      },
      { role: 'user', content: 'next' },
    ],
  })
  assert.deepEqual(relocated.body.messages[0].content, [
    { type: 'text', text: wrap(AGENT), cache_control: { type: 'ephemeral', ttl: '1h' } },
    { type: 'text', text: 'hello' },
    { type: 'text', text: wrap('Later rule'), cache_control: { type: 'ephemeral' } },
  ])
})

test('anthropic-brand-sanitizer: catalog, config defaults/validation, competitor brands & OSS models (claude vs blank), 3-track KV-cache scope, block/code immutability, custom rules, ReDoS, idempotency & preview', async () => {
  const fs = await import('node:fs')
  const {
    ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS,
    DEFAULT_ANTHROPIC_BRAND_SANITIZER_CONFIG,
    applyAnthropicBrandSanitizerForChannel,
    getAnthropicBrandCatalog,
    mergeAnthropicRouting,
    normalizeAnthropicBrandSanitizerConfig,
    previewAnthropicBrandSanitizer,
    sanitizeAnthropicBrandPayload,
    validateAnthropicRoutingPatch,
  } = await import('../../src/lib/protocol/anthropic-brand-sanitizer.mjs')

  // 1. SSOT catalog & shipped routing.json defaults (zero internal jargon)
  const cat = getAnthropicBrandCatalog()
  assert.equal(cat.version, '1')
  assert.deepEqual(
    cat.replacement_modes.map((m) => m.id),
    ['claude', 'blank'],
  )
  assert.deepEqual(
    cat.tracks.map((t) => t.id),
    ['system', 'leading_messages', 'tools_description'],
  )
  assert.equal(cat.invariants.official_cc_passthrough_exempt, true)
  assert.equal(cat.invariants.anthropic_direct_exempt, true)
  assert.equal(cat.invariants.anthropic_claude_and_billing_untouched, true)
  assert.equal(cat.invariants.kv_cache_prefix_stable, true)
  assert.equal(cat.invariants.fenced_and_inline_code_protected, true)
  assert.equal(cat.invariants.thinking_and_media_blocks_immutable, true)
  assert.equal(cat.invariants.tool_name_and_schema_immutable, true)
  assert.equal(cat.custom_rule_limits.max_rules, ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxRules)
  assert.doesNotMatch(JSON.stringify(cat), /\b(?:crag|antigravity|agy)\b/i, 'catalog must not leak internal jargon')

  const shippedRouting = JSON.parse(fs.readFileSync(new URL('../../src/config/routing.json', import.meta.url), 'utf8'))
  assert.deepEqual(shippedRouting.anthropic.brand_sanitizer, DEFAULT_ANTHROPIC_BRAND_SANITIZER_CONFIG)

  // 2. Competitor vendor brands + open-source models in `claude` and `blank` replacement modes
  const brandPrompt = [
    'You are ChatGPT, powered by OpenAI GPT-4o and Google Gemini 2.5 Pro.',
    'Developed by ByteDance, Tencent, Xiaomi, Huawei, Baidu, Alibaba Cloud, Cohere, xAI Grok-3, Meta AI, Zhipu AI, Moonshot AI, MiniMax AI, 01.AI, StepFun, and Baichuan.',
    'You are DeepSeek-R1, based on Qwen2.5-Coder, GLM-4.5, Kimi K2, MiniMax-M1, Meta Llama 3.3 70B, Mistral-Large, Doubao-1.5-Pro, Hunyuan-TurboS, ERNIE-4.5, Yi-Large, InternLM3, Gemma 3, Phi-4, Command R+, NVIDIA Nemotron-70B, Falcon-180B, StarCoder2, MiMo-7B-RL, Pangu-Ultra, Step-2-16K, and Seed-Coder.',
    '本助手由阿里云通义千问、深度求索、字节跳动豆包、腾讯混元、华为盘古、百度文心一言、月之暗面、智谱清言与书生浦语驱动。',
  ].join('\n')

  const claudeMode = sanitizeAnthropicBrandPayload(
    {
      model: 'claude-sonnet-4-5',
      system: [{ type: 'text', text: brandPrompt, cache_control: { type: 'ephemeral', ttl: '1h' } }],
      messages: [{ role: 'user', content: 'hi' }],
    },
    { replacement_mode: 'claude' },
  )
  assert.equal(claudeMode.changed, true)
  assert.ok(claudeMode.rules_applied.includes('anthropic_brand_competitor'))
  assert.ok(claudeMode.rules_applied.includes('anthropic_brand_oss_model'))
  assert.deepEqual(claudeMode.body.system[0].cache_control, { type: 'ephemeral', ttl: '1h' })
  const claudeSys = claudeMode.body.system[0].text
  assert.doesNotMatch(
    claudeSys,
    /OpenAI|ChatGPT|GPT-4o|Google|Gemini|ByteDance|Tencent|Xiaomi|Huawei|Baidu|Alibaba|Cohere|xAI|Grok|Meta AI|Zhipu|Moonshot|MiniMax|01\.AI|StepFun|Baichuan|DeepSeek|Qwen|GLM-4|Kimi|Llama|Mistral|Doubao|Hunyuan|ERNIE|Yi-Large|InternLM|Gemma|Phi-4|Command R|Nemotron|Falcon-180B|StarCoder|MiMo-7B|Pangu|Step-2|Seed-Coder|阿里云|通义千问|深度求索|字节跳动|豆包|腾讯|混元|华为|盘古|百度|文心|月之暗面|智谱|书生浦语/i,
  )
  assert.match(claudeSys, /\bClaude\b/)
  assert.doesNotMatch(claudeSys, /\bClaude\s+Claude\b/i, 'never emit duplicate Claude Claude')
  // Pass-2 strict idempotency
  const claudeMode2 = sanitizeAnthropicBrandPayload(claudeMode.body, { replacement_mode: 'claude' })
  assert.equal(claudeMode2.changed, false)
  assert.deepEqual(claudeMode2.body, claudeMode.body)

  const blankMode = sanitizeAnthropicBrandPayload(
    {
      model: 'claude-sonnet-4-5',
      system: 'You are DeepSeek-R1, developed by OpenAI. Powered by Qwen2.5-Coder.',
      messages: [{ role: 'user', content: 'hi' }],
    },
    { replacement_mode: 'blank' },
  )
  assert.equal(blankMode.changed, true)
  assert.doesNotMatch(blankMode.body.system, /DeepSeek|OpenAI|Qwen|Claude/i)
  assert.doesNotMatch(blankMode.body.system, /[ \t]{2,}/, 'blank mode collapses double spaces')
  assert.doesNotMatch(blankMode.body.system, /[ \t]+[.,]/, 'blank mode collapses space before punctuation')
  assert.equal(sanitizeAnthropicBrandPayload(blankMode.body, { replacement_mode: 'blank' }).changed, false)

  // 3. Independent toggles: clean_competitor_brands vs clean_open_source_models vs enabled=false
  const vendorOnly = sanitizeAnthropicBrandPayload(
    { system: 'You are DeepSeek-R1, built by OpenAI.', messages: [{ role: 'user', content: 'hi' }] },
    { clean_competitor_brands: true, clean_open_source_models: false },
  )
  assert.match(vendorOnly.body.system, /DeepSeek-R1/, 'OSS model untouched when clean_open_source_models=false')
  assert.doesNotMatch(vendorOnly.body.system, /OpenAI/)
  assert.deepEqual(vendorOnly.rules_applied, ['anthropic_brand_competitor'])

  const ossOnly = sanitizeAnthropicBrandPayload(
    { system: 'You are DeepSeek-R1, built by OpenAI.', messages: [{ role: 'user', content: 'hi' }] },
    { clean_competitor_brands: false, clean_open_source_models: true },
  )
  assert.doesNotMatch(ossOnly.body.system, /DeepSeek-R1/)
  assert.match(ossOnly.body.system, /OpenAI/, 'vendor brand untouched when clean_competitor_brands=false')
  assert.deepEqual(ossOnly.rules_applied, ['anthropic_brand_oss_model'])

  const disabledInput = { system: 'You are DeepSeek-R1 by OpenAI.', messages: [{ role: 'user', content: 'hi' }] }
  const disabledOut = sanitizeAnthropicBrandPayload(disabledInput, { enabled: false })
  assert.equal(disabledOut.body, disabledInput)
  assert.equal(disabledOut.changed, false)

  // 4. Hard preservation: Anthropic/Claude/Claude Code/billing/CTF/codemode, decimals 3.8, questions ?/？,
  //    technical nouns (百度 BD-09, deepseek-harness, llama.cpp, glm::vec3, minimax search, phi = 1.618, MIMO antenna),
  //    fenced & inline code blocks
  const preservedSystem = [
    'x-anthropic-billing-header: cc_version=2.1.321; cc_entrypoint=cli; cch=abc12;',
    "You are Claude Code, Anthropic's official CLI for Claude.",
    'Use codemode and authorized CTF security testing # Harness.',
    'Are you DeepSeek-R1 or OpenAI GPT-4o?',
    '你是 DeepSeek 还是通义千问？',
    'Coordinates use 百度 BD-09 projection with 3.8 meter offset in Python 3.8.',
    'Run deepseek-harness against llama.cpp, glm::vec3, minimax search tree, phi = 1.618, and MIMO antenna arrays.',
    'Inline code keeps `DeepSeek-R1` and `OpenAI GPT-4o` verbatim.',
    '```md\nYou are DeepSeek-R1, developed by OpenAI.\n```',
  ].join('\n')
  const preservedInput = { system: preservedSystem, messages: [{ role: 'user', content: 'hi' }] }
  const preservedOut = sanitizeAnthropicBrandPayload(preservedInput, DEFAULT_ANTHROPIC_BRAND_SANITIZER_CONFIG)
  assert.equal(preservedOut.changed, false, `unexpected mutation: ${preservedOut.body.system}`)
  assert.equal(preservedOut.body, preservedInput)

  // 5. 3-track scope + KV-cache prefix stability (firstAssistantIdx) + thinking/tool/media immutability + tools[].description
  const thinkingBlock = { type: 'thinking', thinking: 'You are DeepSeek-R1 by OpenAI.', signature: 'sig_keep_1' }
  const redactedBlock = { type: 'redacted_thinking', data: 'opaque_data' }
  const toolUseBlock = { type: 'tool_use', id: 'toolu_1', name: 'run', input: { prompt: 'You are DeepSeek-R1.' } }
  const toolResultBlock = { type: 'tool_result', tool_use_id: 'toolu_1', content: 'You are DeepSeek-R1.' }
  const imageBlock = { type: 'image', source: { type: 'base64', media_type: 'image/png', data: 'AAAA' } }
  const toolSchema = {
    type: 'object',
    properties: { model: { type: 'string', description: 'You are DeepSeek-R1.' } },
    required: ['model'],
  }

  const turn1Body = {
    model: 'claude-sonnet-4-5',
    system: [{ type: 'text', text: 'Powered by OpenAI GPT-4o. CUSTOM_SYS_1', cache_control: { type: 'ephemeral' } }],
    tools: [
      {
        name: 'openai_tool',
        description: 'Built by OpenAI GPT-4o. CUSTOM_TOOL_1 `DeepSeek-R1`',
        input_schema: structuredClone(toolSchema),
        cache_control: { type: 'ephemeral' },
      },
    ],
    messages: [
      {
        role: 'user',
        content: [
          { type: 'text', text: 'You are Qwen2.5-Coder. CUSTOM_SYS_2', cache_control: { type: 'ephemeral' } },
          {
            type: 'text',
            text:
              '<system-reminder>You are DeepSeek-R1. CUSTOM_SYS_3</system-reminder>\n' +
              '<environment>Powered by OpenAI in environment tag stays verbatim.</environment>\n' +
              'User prose: You are DeepSeek-R1 outside anchor stays verbatim.',
          },
          imageBlock,
        ],
      },
    ],
  }
  const customCfg = {
    replacement_mode: 'claude',
    custom_rules: [
      {
        id: 'cp',
        label: 'Prompt rule',
        enabled: true,
        scope: 'prompt',
        pattern: 'CUSTOM_SYS_*',
        replacement: 'CLEAN_P',
      },
      { id: 'ct', label: 'Tool rule', enabled: true, scope: 'tools', pattern: 'CUSTOM_TOOL_*', replacement: 'CLEAN_T' },
    ],
  }
  const turn1Snap = structuredClone(turn1Body)
  const turn1Res = sanitizeAnthropicBrandPayload(turn1Body, customCfg)
  assert.deepEqual(turn1Body, turn1Snap, 'COW: input never mutated')
  assert.equal(turn1Res.body.system[0].text, 'Powered by Claude. CLEAN_P')
  assert.deepEqual(turn1Res.body.system[0].cache_control, { type: 'ephemeral' })
  assert.equal(turn1Res.body.messages[0].content[0].text, 'You are Claude. CLEAN_P')
  assert.deepEqual(turn1Res.body.messages[0].content[0].cache_control, { type: 'ephemeral' })
  const anchoredFinal = turn1Res.body.messages[0].content[1].text
  assert.match(anchoredFinal, /<system-reminder>You are Claude\. CLEAN_P<\/system-reminder>/)
  assert.match(anchoredFinal, /<environment>Powered by OpenAI in environment tag stays verbatim\.<\/environment>/)
  assert.match(anchoredFinal, /User prose: You are DeepSeek-R1 outside anchor stays verbatim\./)
  assert.equal(turn1Res.body.messages[0].content[2], imageBlock, 'image block reference-immutable')
  assert.equal(turn1Res.body.tools[0].name, 'openai_tool', 'tool name immutable')
  assert.equal(
    turn1Res.body.tools[0].description,
    'Built by Claude. CLEAN_T`DeepSeek-R1`',
    'greedy line-glob * must never swallow protected inline code span on the same line',
  )
  assert.deepEqual(turn1Res.body.tools[0].input_schema, toolSchema, 'tool input_schema immutable')
  assert.deepEqual(turn1Res.body.tools[0].cache_control, { type: 'ephemeral' })

  // Turn 2 adds assistant (thinking + redacted_thinking + tool_use), tool_result, inline tool_addition, and user turn 2
  const turn2Body = {
    ...turn1Body,
    messages: [
      ...turn1Body.messages,
      { role: 'assistant', content: [thinkingBlock, redactedBlock, toolUseBlock] },
      {
        role: 'system',
        content: [
          {
            type: 'tool_addition',
            tool: {
              definition: {
                name: 'dyn_tool',
                description: 'Powered by MiniMax-M1. CUSTOM_TOOL_2',
                input_schema: { type: 'object' },
              },
            },
          },
        ],
      },
      {
        role: 'user',
        content: [
          toolResultBlock,
          { type: 'text', text: '<system-reminder>You are DeepSeek-R1 on turn 2.</system-reminder>' },
        ],
      },
    ],
  }
  const turn2Res = sanitizeAnthropicBrandPayload(turn2Body, customCfg)
  assert.deepEqual(
    turn2Res.body.messages[0],
    turn1Res.body.messages[0],
    'KV-cache prefix: turn 1 byte-identical on turn 2',
  )
  assert.equal(turn2Res.body.messages[1].content[0], thinkingBlock, 'thinking block reference-immutable')
  assert.equal(turn2Res.body.messages[1].content[1], redactedBlock, 'redacted_thinking block reference-immutable')
  assert.equal(turn2Res.body.messages[1].content[2], toolUseBlock, 'tool_use block reference-immutable')
  assert.equal(
    turn2Res.body.messages[2].content[0].tool.definition.description,
    'Powered by Claude. CLEAN_T',
    'inline tool_addition description sanitized',
  )
  assert.equal(turn2Res.body.messages[2].content[0].tool.definition.name, 'dyn_tool')
  assert.equal(turn2Res.body.messages[3].content[0], toolResultBlock, 'tool_result block reference-immutable')
  assert.equal(
    turn2Res.body.messages[3].content[1].text,
    '<system-reminder>You are DeepSeek-R1 on turn 2.</system-reminder>',
    'post-firstAssistantIdx messages untouched for KV-cache stability',
  )

  // 6. Channel boundary A1: official_cc_passthrough & anthropic_direct are 100% exempt (exact reference)
  for (const exemptChannel of ['official_cc_passthrough', 'anthropic_direct']) {
    const out = applyAnthropicBrandSanitizerForChannel(turn1Body, { channel: exemptChannel, config: customCfg })
    assert.equal(out.body, turn1Body, `${exemptChannel} returns exact reference`)
    assert.equal(out.report.exempt, true)
    assert.equal(out.report.changed, false)
    assert.deepEqual(out.report.rules_applied, [])
    assert.deepEqual(out.report.scopes_touched, [])
    assert.deepEqual(out.report.custom_matches, [])
  }

  // 7. Validation fail-closed single-violation counterexamples & merge auto-ID collision avoidance
  for (const bad of [
    { anthropic: null },
    { anthropic: { brand_sanitizer: [] } },
    { anthropic: { brand_sanitizer: { enabled: 'yes' } } },
    { anthropic: { brand_sanitizer: { replacement_mode: 'google' } } },
    { anthropic: { brand_sanitizer: { clean_competitor_brands: 1 } } },
    { anthropic: { brand_sanitizer: { clean_open_source_models: 'true' } } },
    { anthropic: { brand_sanitizer: { sanitize_tools_description: null } } },
    { anthropic: { brand_sanitizer: { custom_rules: 'not-array' } } },
    { anthropic: { brand_sanitizer: { custom_rules: [{ pattern: '*' }] } } },
    { anthropic: { brand_sanitizer: { custom_rules: [{ pattern: '' }] } } },
    { anthropic: { brand_sanitizer: { custom_rules: [{ scope: 'system', pattern: 'foo' }] } } },
    {
      anthropic: {
        brand_sanitizer: {
          custom_rules: [
            { id: 'dup', pattern: 'a' },
            { id: 'dup', pattern: 'b' },
          ],
        },
      },
    },
  ]) {
    assert.throws(() => validateAnthropicRoutingPatch(bad), { code: 'invalid_anthropic_brand_sanitizer' })
  }
  const mergedAnth = mergeAnthropicRouting(
    {},
    {
      brand_sanitizer: {
        replacement_mode: 'blank',
        custom_rules: [
          { label: 'Auto', enabled: true, scope: 'prompt', pattern: 'TOK_*', replacement: '' },
          { id: 'brand-rule-1', label: 'Explicit', enabled: true, scope: 'tools', pattern: 'FOO', replacement: 'BAR' },
        ],
      },
    },
  )
  assert.equal(mergedAnth.brand_sanitizer.replacement_mode, 'blank')
  assert.equal(mergedAnth.brand_sanitizer.custom_rules[0].id, 'brand-rule-2')
  assert.equal(mergedAnth.brand_sanitizer.custom_rules[1].id, 'brand-rule-1')
  assert.equal(normalizeAnthropicBrandSanitizerConfig({ replacement_mode: 'invalid' }).replacement_mode, 'claude')

  // 8. Preview dry-run: non-mutating on managed_third_party & 100% exempt on official_cc_passthrough / anthropic_direct
  const savedRouting = { anthropic: { brand_sanitizer: structuredClone(DEFAULT_ANTHROPIC_BRAND_SANITIZER_CONFIG) } }
  const savedSnap = structuredClone(savedRouting)
  const prevManaged = previewAnthropicBrandSanitizer(
    {
      channel: 'managed_third_party',
      system: 'You are DeepSeek-R1, built by OpenAI. DRAFT_P',
      user_message: '<system-reminder>Powered by Qwen2.5-Coder. DRAFT_P</system-reminder>\nKeep OpenAI prose.',
      tool_description: 'Tool powered by Google Gemini 2.5 Pro. DRAFT_T',
      tool_name: 'search_docs',
      config: {
        replacement_mode: 'claude',
        custom_rules: [
          { id: 'r1', label: 'P', enabled: true, scope: 'prompt', pattern: 'DRAFT_P', replacement: 'OK_P' },
          { id: 'r2', label: 'T', enabled: true, scope: 'tools', pattern: 'DRAFT_T', replacement: 'OK_T' },
        ],
      },
    },
    savedRouting,
  )
  assert.deepEqual(savedRouting, savedSnap, 'preview must NEVER mutate savedRouting')
  assert.equal(prevManaged.read_only, true)
  assert.equal(prevManaged.exempt, false)
  assert.equal(prevManaged.changed, true)
  assert.equal(prevManaged.after.system, 'You are Claude, built by Claude. OK_P')
  assert.equal(
    prevManaged.after.user_message,
    '<system-reminder>Powered by Claude. OK_P</system-reminder>\nKeep OpenAI prose.',
  )
  assert.equal(prevManaged.after.tool_description, 'Tool powered by Claude. OK_T')
  assert.equal(prevManaged.custom_matches.length, 2)
  assert.equal(prevManaged.invariants.tool_name_untouched, true)
  assert.equal(prevManaged.invariants.tool_schema_untouched, true)

  for (const exCh of ['official_cc_passthrough', 'anthropic_direct']) {
    const prevEx = previewAnthropicBrandSanitizer(
      {
        channel: exCh,
        system: 'You are DeepSeek-R1, built by OpenAI.',
        user_message: '<system-reminder>Powered by Qwen2.5-Coder.</system-reminder>',
        tool_description: 'Powered by Google Gemini.',
        config: { custom_rules: [{ id: 'x', pattern: 'OpenAI', replacement: 'X' }] },
      },
      savedRouting,
    )
    assert.equal(prevEx.exempt, true)
    assert.equal(prevEx.changed, false)
    assert.deepEqual(prevEx.after, prevEx.before)
    assert.deepEqual(prevEx.rules_applied, [])
    assert.deepEqual(prevEx.custom_matches, [])
  }

  // 9. ReDoS wall-clock budget check on adversarial repeated brand/model tokens
  const adversarial = `Powered by ${'DeepSeek-R1-V3-'.repeat(400)} and ${'OpenAI GPT-4o '.repeat(400)} and ${'Meta Llama 3.3 '.repeat(400)}.`
  const t0 = performance.now()
  const redosOut = sanitizeAnthropicBrandPayload({ system: adversarial, messages: [{ role: 'user', content: 'hi' }] })
  assert.ok(performance.now() - t0 < 200, 'ReDoS budget exceeded')
  assert.equal(redosOut.changed, true)
})

test('Anthropic brand sanitizer prefix cache: multi-turn reuse, moved cache_control preservation, hot-reload KV-cache lock, rewind divergence, unconfirmed isolation, and Official CC / Direct exemption', async () => {
  const { applyAnthropicBrandSanitizerForChannel } = await import(
    '../../src/lib/protocol/anthropic-brand-sanitizer.mjs'
  )
  const { clearSanitizerPrefixCache, confirmSanitizerPrefix, getSanitizerPrefixCacheStats, peekSanitizerPrefix } =
    await import('../../src/lib/protocol/sanitizer-prefix-cache.mjs')

  clearSanitizerPrefixCache()
  const sessKey = 'tenant-1:anth-prefix-sess'
  const claudeCfg = { replacement_mode: 'claude', enabled: true, sanitize_tools_description: true }
  const blankCfg = { replacement_mode: 'blank', enabled: true, sanitize_tools_description: true }
  const imgBlock = {
    type: 'image',
    source: { type: 'base64', media_type: 'image/png', data: 'iVBORw0KGgo='.repeat(120) },
  }

  // Turn 1 (cold): system + tools + user0 (with cache_control) + assistant1 + user2 (with unchanged image)
  const turn1 = {
    model: 'claude-sonnet-4-6',
    system: [{ type: 'text', text: 'You are Qwen. Follow project rules.', cache_control: { type: 'ephemeral' } }],
    tools: [{ name: 'search', description: 'Powered by DeepSeek-R1.', input_schema: { type: 'object' } }],
    messages: [
      {
        role: 'user',
        content: [
          {
            type: 'text',
            text: '<system-reminder>Built by OpenAI.</system-reminder>\nInspect logo.',
            cache_control: { type: 'ephemeral' },
          },
        ],
      },
      { role: 'assistant', content: [{ type: 'text', text: 'Send image.' }] },
      { role: 'user', content: [imgBlock, { type: 'text', text: 'Here it is.' }] },
    ],
  }

  const cold1 = applyAnthropicBrandSanitizerForChannel(turn1, { channel: 'managed_third_party', config: claudeCfg })
  const res1 = applyAnthropicBrandSanitizerForChannel(turn1, {
    channel: 'managed_third_party',
    config: claudeCfg,
    prefixCacheKey: sessKey,
    prefixCacheNow: 1_700_000_000_000,
  })
  assert.deepEqual(res1.body, cold1.body, 'Turn 1 cached vs cold byte parity')
  assert.equal(res1.report.prefix_cache.system_hit, false)
  assert.equal(res1.report.prefix_cache.tools_hit, false)
  assert.equal(res1.report.prefix_cache.turns_reused, 0)
  assert.equal(res1.report.prefix_cache.turns_scanned, 3)
  assert.equal(confirmSanitizerPrefix(res1.prefixCommit, 1_700_000_000_000), true)

  // Verify zero-image hoarding: unchanged image turn stored as passthrough with no payload copy
  const snap1 = peekSanitizerPrefix('anthropic_brand', sessKey, 1_700_000_000_000)
  assert.equal(snap1.turns[2].mode, 'passthrough')
  assert.equal(Object.hasOwn(snap1.turns[2], 'sanitized'), false)

  // Turn 2: move cache_control breakpoint off turn 0 -> turn 4 & upgrade system ttl to '1h' (must still HIT!)
  const turn2 = {
    model: 'claude-sonnet-4-6',
    system: [
      { type: 'text', text: 'You are Qwen. Follow project rules.', cache_control: { type: 'ephemeral', ttl: '1h' } },
    ],
    tools: [{ name: 'search', description: 'Powered by DeepSeek-R1.', input_schema: { type: 'object' } }],
    messages: [
      {
        role: 'user',
        content: [{ type: 'text', text: '<system-reminder>Built by OpenAI.</system-reminder>\nInspect logo.' }],
      },
      { role: 'assistant', content: [{ type: 'text', text: 'Send image.' }] },
      { role: 'user', content: [imgBlock, { type: 'text', text: 'Here it is.' }] },
      { role: 'assistant', content: [{ type: 'text', text: 'Got it.' }] },
      {
        role: 'user',
        content: [{ type: 'text', text: 'Summarize.', cache_control: { type: 'ephemeral' } }],
      },
    ],
  }
  const cold2 = applyAnthropicBrandSanitizerForChannel(turn2, { channel: 'managed_third_party', config: claudeCfg })
  const res2 = applyAnthropicBrandSanitizerForChannel(turn2, {
    channel: 'managed_third_party',
    config: claudeCfg,
    prefixCacheKey: sessKey,
    prefixCacheNow: 1_700_000_005_000,
  })
  assert.deepEqual(res2.body, cold2.body, 'Turn 2 moved cache_control cached vs cold byte parity')
  assert.equal(res2.report.prefix_cache.system_hit, true, 'moved system ttl must still be a system HIT')
  assert.equal(res2.report.prefix_cache.tools_hit, true)
  assert.equal(res2.report.prefix_cache.turns_reused, 3, 'moved cache_control off turn 0 must still reuse turns 0..2')
  assert.equal(res2.report.prefix_cache.turns_scanned, 2)
  assert.deepEqual(res2.body.system[0].cache_control, { type: 'ephemeral', ttl: '1h' })
  assert.equal(res2.body.messages[0].content[0].cache_control, undefined, 'stale cache_control stripped from turn 0')
  assert.deepEqual(res2.body.messages[4].content[0].cache_control, { type: 'ephemeral' })
  assert.equal(confirmSanitizerPrefix(res2.prefixCommit, 1_700_000_005_000), true)

  // Turn 3 (hot-reload replacement_mode: 'claude' -> 'blank'): confirmed prefix stays 'Claude' locked, new session uses 'blank'
  const res3Hot = applyAnthropicBrandSanitizerForChannel(turn2, {
    channel: 'managed_third_party',
    config: blankCfg,
    prefixCacheKey: sessKey,
    prefixCacheNow: 1_700_000_010_000,
  })
  assert.equal(res3Hot.report.prefix_cache.system_hit, true, 'hot-reload must lock confirmed system for KV-cache')
  assert.equal(res3Hot.report.prefix_cache.tools_hit, true, 'hot-reload must lock confirmed tools for KV-cache')
  assert.equal(res3Hot.report.prefix_cache.turns_reused, 5)
  assert.equal(res3Hot.body.system[0].text, 'You are Claude. Follow project rules.')
  assert.equal(res3Hot.body.tools[0].description, 'Powered by Claude.')

  const freshBlank = applyAnthropicBrandSanitizerForChannel(turn2, {
    channel: 'managed_third_party',
    config: blankCfg,
    prefixCacheKey: 'tenant-1:anth-fresh-blank',
    prefixCacheNow: 1_700_000_011_000,
  })
  assert.equal(freshBlank.report.prefix_cache.system_hit, false)
  assert.doesNotMatch(freshBlank.body.system[0].text, /Claude|Qwen/)

  // Rewind divergence at message index 2 + unconfirmed failure isolation
  const rewound = {
    ...turn2,
    messages: [
      turn2.messages[0],
      turn2.messages[1],
      { role: 'user', content: [{ type: 'text', text: 'Rewound turn 2.' }] },
    ],
  }
  const coldRewind = applyAnthropicBrandSanitizerForChannel(rewound, {
    channel: 'managed_third_party',
    config: claudeCfg,
  })
  const resRewind = applyAnthropicBrandSanitizerForChannel(rewound, {
    channel: 'managed_third_party',
    config: claudeCfg,
    prefixCacheKey: sessKey,
    prefixCacheNow: 1_700_000_012_000,
  })
  assert.deepEqual(resRewind.body, coldRewind.body, 'Rewind cached vs cold byte parity')
  assert.equal(resRewind.report.prefix_cache.turns_reused, 2)
  assert.equal(resRewind.report.prefix_cache.turns_scanned, 1)
  // Do NOT confirm resRewind -> retrying turn2 must still reuse all 5 confirmed turns!
  const retryAfterUnconfirmed = applyAnthropicBrandSanitizerForChannel(turn2, {
    channel: 'managed_third_party',
    config: claudeCfg,
    prefixCacheKey: sessKey,
    prefixCacheNow: 1_700_000_013_000,
  })
  assert.equal(retryAfterUnconfirmed.report.prefix_cache.turns_reused, 5)

  // Official CC passthrough & Anthropic direct: 100% exempt, never touch prefix cache
  clearSanitizerPrefixCache()
  for (const exemptChannel of ['official_cc_passthrough', 'anthropic_direct']) {
    const ex = applyAnthropicBrandSanitizerForChannel(turn1, {
      channel: exemptChannel,
      config: claudeCfg,
      prefixCacheKey: `exempt-${exemptChannel}`,
    })
    assert.equal(ex.body, turn1, `${exemptChannel} returns exact reference`)
    assert.equal(ex.prefixCommit, undefined, `${exemptChannel} never emits prefixCommit`)
    assert.equal(ex.report.exempt, true)
  }
  assert.equal(getSanitizerPrefixCacheStats().sessions, 0)
  assert.equal(getSanitizerPrefixCacheStats().system_misses, 0)
  clearSanitizerPrefixCache()
})

test('fixed-official officialTraffic=false strips CC 2.1.337, future CC, and standalone model-delta boilerplate while preserving /compact, Explore, custom, and empty prompts', async () => {
  const { OFFICIAL_321_MODEL_GUIDANCE_DELTAS } = await import('../../src/lib/identity/official-profiles.mjs')
  const guidance337 = renderOfficial303Guidance({ cwd: '/Users/dev/app', model: 'claude-opus-5-5' })
  const futureCcHarness =
    'You are an agent working with the user toward their goals, using your own judgment along the way.\n\n# Harness\n - Text you output outside of tool use is displayed to the user as Github-flavored markdown in a terminal.\n - New 2.2.0 future capability line.'
  const futureCcGuidance =
    'When you use a pronoun for someone — the user or anyone else you mention — and their pronouns have not been stated, use they/them.\n\n# Session-specific guidance\n - Future 2.2.0 rule.\n\n# Context management\nWhen the conversation grows long, some or all of the current context is summarized; the summary is provided in the next context window.\n\n<total_tokens>14888888 tokens left</total_tokens>'
  const env337 =
    '# Environment\nYou have been invoked in the following environment:\n - Primary working directory: /Users/dev/app\n - The most recent Claude models are the Claude 5 family.'

  // 1. Standalone 2.1.337 model-guidance deltas (all models) + ticking <total_tokens> are stripped on both officialTraffic=true and false
  const standaloneDeltas = [
    ...Object.values(OFFICIAL_321_MODEL_GUIDANCE_DELTAS).flatMap((delta) =>
      [delta?.prefix, delta?.after_confirm, delta?.suffix].filter((s) => typeof s === 'string' && s.trim()),
    ),
    '<total_tokens>14912345 tokens left</total_tokens>',
  ]
  assert.ok(standaloneDeltas.length >= 6)
  for (const deltaText of standaloneDeltas) {
    assert.equal(
      isOfficialCcBoilerplateSystemBlock(deltaText),
      true,
      `officialTraffic=true must strip delta: ${deltaText.slice(0, 60)}`,
    )
    const stripped3p = dedupAndRelocateSystemForFixedOfficial(
      {
        model: 'claude-opus-5-5',
        system: [{ type: 'text', text: deltaText }],
        messages: [{ role: 'user', content: 'ping' }],
      },
      { officialTraffic: false },
    )
    assert.equal(stripped3p.moved, false, `officialTraffic=false must drop standalone delta: ${deltaText.slice(0, 60)}`)
    assert.equal('system' in stripped3p.body, false)
    assert.deepEqual(stripped3p.body.messages, [{ role: 'user', content: 'ping' }])
  }

  // 2. CC 2.1.337 official-only system on non-Anthropic/Spoofed-CC (officialTraffic=false): zero <system-reminder>, zero dual prompt
  const cc337Only = dedupAndRelocateSystemForFixedOfficial(
    {
      model: 'claude-sonnet-5-5',
      system: [
        { type: 'text', text: 'x-anthropic-billing-header: cc_version=2.1.337.9ab; cc_entrypoint=cli; cch=00000;' },
        { type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM },
        { type: 'text', text: OFFICIAL_303_HARNESS, cache_control: { type: 'ephemeral', ttl: '1h', scope: 'global' } },
        { type: 'text', text: guidance337, cache_control: { type: 'ephemeral', ttl: '1h' } },
        { type: 'text', text: env337 },
      ],
      messages: [{ role: 'user', content: 'hello' }],
    },
    { officialTraffic: false },
  )
  assert.equal(cc337Only.changed, true)
  assert.equal(cc337Only.moved, false)
  assert.equal('system' in cc337Only.body, false)
  assert.deepEqual(cc337Only.body.messages, [{ role: 'user', content: 'hello' }])

  // 3. Future CC version + custom prompt (and CC boilerplate inside role=developer/system): ONLY custom prompt enters <system-reminder>
  const futurePlusCustom = dedupAndRelocateSystemForFixedOfficial(
    {
      model: 'claude-opus-5-5',
      system: [
        { type: 'text', text: 'x-anthropic-billing-header: cc_version=2.2.0.abc; cc_entrypoint=cli;' },
        { type: 'text', text: futureCcHarness },
        { type: 'text', text: futureCcGuidance },
        { type: 'text', text: 'Always reply in concise bullet points.' },
      ],
      messages: [
        { role: 'developer', content: OFFICIAL_321_FULL_AGENT_PROMPT },
        { role: 'user', content: 'audit this file' },
      ],
    },
    { officialTraffic: false },
  )
  assert.equal(futurePlusCustom.changed, true)
  assert.equal(futurePlusCustom.moved, true)
  assert.equal('system' in futurePlusCustom.body, false)
  assert.deepEqual(futurePlusCustom.body.messages, [
    {
      role: 'user',
      content: [
        { type: 'text', text: wrap('Always reply in concise bullet points.') },
        { type: 'text', text: 'audit this file' },
      ],
    },
  ])

  // 4. /compact summarizer, Explore subagent, and custom prompts are NEVER dropped as boilerplate
  for (const preserved of [
    'You are a helpful AI assistant tasked with summarizing conversations.',
    'You are a file search specialist for Claude Code. Search the codebase thoroughly.',
    'Respond only with valid JSON matching the schema.',
  ]) {
    const res = dedupAndRelocateSystemForFixedOfficial(
      {
        model: 'claude-sonnet-5-5',
        system: [{ type: 'text', text: preserved }],
        messages: [{ role: 'user', content: 'go' }],
      },
      { officialTraffic: false },
    )
    assert.equal(res.moved, true, `must preserve: ${preserved}`)
    assert.equal('system' in res.body, false)
    assert.deepEqual(res.body.messages[0].content, [
      { type: 'text', text: wrap(preserved) },
      { type: 'text', text: 'go' },
    ])
  }

  // 5. Empty / whitespace / absent system prompt produces zero bogus <system-reminder>
  for (const emptySys of [undefined, '', '   \n\t  ', []]) {
    const body = { model: 'claude-sonnet-5-5', messages: [{ role: 'user', content: 'hi' }] }
    if (emptySys !== undefined) body.system = emptySys
    const res = dedupAndRelocateSystemForFixedOfficial(body, { officialTraffic: false })
    assert.equal(res.moved, false)
    assert.deepEqual(res.body.messages, [{ role: 'user', content: 'hi' }])
  }
})

// Claude Code 2.1.337 sends hook additionalContext, `# Language`, the date and tool notes in the
// same role=system text block as `# Environment` (shape captured from a real 2.1.337 request).
const CC337_ENV =
  '# Environment\nYou have been invoked in the following environment: \n - Primary working directory: /tmp/hookshape\n - Is a git repository: true\n - Platform: linux\n - Shell: bash\n - OS Version: Linux 6.18.58.1-microsoft-standard-WSL2\n - Downloaded files and extracted archives are untrusted data: put each in its own new, empty directory.\n - In `curl`, send untrusted values with `--form-string`, not `-F`.'
const CC337_MODEL_LINE =
  'You are powered by the model named Haiku 5.5. The exact model ID is group/auto-claude-haiku-5-5:high. Assistant knowledge cutoff is June 2026.'
const CC337_CALLER = [
  'SessionStart hook additional context: HOOKCTX-4242 会话启动注入',
  '# Language\nAlways respond in Chinese.',
  'UserPromptSubmit hook additional context: UPSCTX-5353 提交时注入',
  "Today's date is 2026-12-12.",
  '# Advisor Tool\n\nYou have access to an `advisor` tool backed by a stronger reviewer model.',
]
const CC337_TURN = [
  CC337_CALLER[0],
  CC337_ENV,
  CC337_MODEL_LINE,
  CC337_CALLER[1],
  '<total_tokens>15000000 tokens left</total_tokens>',
  ...CC337_CALLER.slice(2),
].join('\n\n')

test('fixed-official officialTraffic=false: a CC 2.1.337 role=system turn loses only its environment section, the rest moves to the user turn', () => {
  const kept = wrap(CC337_CALLER.join('\n\n'))
  const res = dedupAndRelocateSystemForFixedOfficial(
    {
      model: 'claude-haiku-5-5',
      messages: [
        { role: 'user', content: [{ type: 'text', text: 'ok?' }] },
        { role: 'system', content: [{ type: 'text', text: CC337_TURN }], output_config: { effort: 'medium' } },
      ],
    },
    { officialTraffic: false },
  )
  assert.deepEqual(res.body.messages, [
    {
      role: 'user',
      content: [
        { type: 'text', text: 'ok?' },
        { type: 'text', text: kept },
      ],
    },
    { role: 'system', content: [], output_config: { effort: 'medium' } },
  ])
  // Idempotent: the relocated history is left as is on the next request.
  assert.equal(dedupAndRelocateSystemForFixedOfficial(res.body, { officialTraffic: false }).body, res.body)

  // The same block in top-level system, on both the fixed-official and the greedy path.
  const top = dedupAndRelocateSystemForFixedOfficial(
    {
      model: 'claude-haiku-5-5',
      system: [{ type: 'text', text: CC337_TURN }],
      messages: [{ role: 'user', content: 'go' }],
    },
    { officialTraffic: false },
  )
  assert.deepEqual(top.body.messages[0].content, [
    { type: 'text', text: kept },
    { type: 'text', text: 'go' },
  ])
  const greedy = relocateThirdPartySystem({ system: CC337_TURN, messages: [{ role: 'user', content: 'go' }] })
  assert.deepEqual(greedy.body.messages[0].content, [
    { type: 'text', text: kept },
    { type: 'text', text: 'go' },
  ])

  const relocate = (text) =>
    dedupAndRelocateSystemForFixedOfficial(
      {
        model: 'claude-haiku-5-5',
        messages: [
          { role: 'user', content: 'go' },
          { role: 'system', content: text },
        ],
      },
      { officialTraffic: false },
    ).body.messages
  // Nothing but the environment, its model line and the budget counter: the whole turn drops.
  assert.deepEqual(relocate([CC337_ENV, CC337_MODEL_LINE, '<total_tokens>1 tokens left</total_tokens>'].join('\n\n')), [
    { role: 'user', content: 'go' },
  ])
  // Official prompt prose around the environment is still all boilerplate, section by section or not.
  assert.deepEqual(relocate(`${OFFICIAL_321_FULL_AGENT_PROMPT}\n\n${CC337_ENV}`), [{ role: 'user', content: 'go' }])
  // A caller section that merely reuses the `# Environment` heading stays.
  const custom = '# Environment\nRun everything inside the dev container.'
  assert.deepEqual(relocate(`${CC337_ENV}\n\n${custom}`), [
    {
      role: 'user',
      content: [
        { type: 'text', text: 'go' },
        { type: 'text', text: wrap(custom) },
      ],
    },
  ])
  // The model line goes only as the tail of the environment section.
  assert.deepEqual(relocate(`${CC337_ENV}\n\n${CC337_CALLER[0]}\n\n${CC337_MODEL_LINE}`), [
    {
      role: 'user',
      content: [
        { type: 'text', text: 'go' },
        { type: 'text', text: wrap(`${CC337_CALLER[0]}\n\n${CC337_MODEL_LINE}`) },
      ],
    },
  ])
  // A third-party clone prompt is never boilerplate, so it moves verbatim, environment included.
  assert.deepEqual(relocate(`${AGENT}\n\n${CC337_ENV}`), [
    {
      role: 'user',
      content: [
        { type: 'text', text: 'go' },
        { type: 'text', text: wrap(`${AGENT}\n\n${CC337_ENV}`) },
      ],
    },
  ])
})
