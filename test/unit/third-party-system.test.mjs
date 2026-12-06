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
