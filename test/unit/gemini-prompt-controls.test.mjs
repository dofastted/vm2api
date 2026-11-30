import assert from 'node:assert/strict'
import test from 'node:test'
import { normalizeCragGeminiNativePrompt as normalize } from '../../src/lib/gemini/native-prompt.mjs'
import { normalizeGeminiOutboundPrompt, normalizeSystemText } from '../../src/lib/gemini/prompt-normalizer.mjs'
import { sideloadCallerPrompt } from '../../src/lib/gemini/prompt-sideload.mjs'
import {
  createPromptRewriteBudget,
  normalizePromptRewriteRules,
  rewritePromptSegment,
  validatePromptRewriteRules,
} from '../../src/lib/gemini/prompt-rewrite-rules.mjs'
import { resolveCragGeminiPromptPolicy } from '../../src/lib/gemini/system-prompt.mjs'
import { validatePersonaRoutingPatch } from '../../src/lib/admin/panel-api.mjs'
const rule = (pattern, replacement = 'new') => ({ id: 'r1', matching: 'glob', pattern, replacement, scope: 'all' })
const rewrite = (text, pattern, replacement) =>
  rewritePromptSegment(text, [rule(pattern, replacement)], 'prompt', new Set(), createPromptRewriteBudget())

test('AM glob semantics: greedy, case-insensitive, non-cross-line, escaping and literal replacements', () => {
  assert.equal(rewrite('prefix WorkBUDDY suffix\nkeep this line', '*WorkBuddy*', ''), '\nkeep this line')
  assert.equal(rewrite('a=1=b=2=b;\na=b', 'a*b', '$&'), '$&;\n$&')
  assert.equal(rewrite('a\nb', 'a*b'), 'a\nb')
  assert.equal(rewrite('literal * here', '\\*', '$1'), 'literal $1 here')
  assert.equal(rewrite('a\nb\tc', 'a\\nb\\tc', 'x\\ny\\t$&'), 'x\ny\t$&')
  assert.equal(rewrite('a?c axc', 'a?c'), 'new axc')
  assert.equal(rewrite('x\\y', 'x\\\\y'), 'new')
  assert.equal(rewrite('a.a', '.'), 'anewa')
  assert.equal(
    rewritePromptSegment(
      'A* a* abc',
      [{ ...rule('a*'), matching: 'literal' }],
      'prompt',
      new Set(),
      createPromptRewriteBudget(),
    ),
    'A* new abc',
  )
  assert.ok(validatePromptRewriteRules([rule('***')]).length)
  assert.equal(validatePromptRewriteRules([rule('\\*')]).length, 0)
})

test('glob cannot edit code examples and shares replacement and work budgets', () => {
  const input = 'legacy-client\n`legacy-client`\n```txt\nlegacy-client\n```'
  assert.equal(
    normalizeSystemText(input, { rewriteRules: [rule('*legacy*', 'new')] }),
    'new\n`legacy-client`\n```txt\nlegacy-client\n```',
  )
  const budget = { ...createPromptRewriteBudget(), work: 10 }
  assert.throws(() => rewritePromptSegment('a'.repeat(100), [rule('a*a*a*b*')], 'prompt', new Set(), budget), {
    code: 'gemini_inference_bad_input',
  })
  assert.throws(
    () => rewritePromptSegment('x\n'.repeat(10_001), [rule('x', '')], 'prompt', new Set(), createPromptRewriteBudget()),
    { code: 'gemini_inference_bad_input' },
  )
  assert.throws(() => normalizePromptRewriteRules([rule('*')]), TypeError)
})

const identity = 'You are Claude Code. Keep safety constraints and tool requirements.'
function request(protocol, system = identity) {
  if (protocol === 'gemini')
    return {
      systemInstruction: { parts: [{ text: system }] },
      contents: [
        { role: 'user', parts: [{ text: 'hello' }] },
        { role: 'model', parts: [{ text: 'historical answer', thoughtSignature: 'signed' }] },
      ],
    }
  if (protocol === 'anthropic')
    return {
      system,
      messages: [
        { role: 'user', content: 'hello' },
        { role: 'assistant', content: [{ type: 'thinking', thinking: 'historical reasoning', signature: 'signed' }] },
      ],
    }
  if (protocol === 'openai-responses')
    return {
      instructions: system,
      input: [
        { role: 'user', content: 'hello' },
        { type: 'function_call_output', call_id: 'x', output: 'historical tool result' },
      ],
    }
  return {
    messages: [
      { role: 'developer', content: system },
      { role: 'user', content: 'hello' },
      { role: 'tool', tool_call_id: 'x', content: 'historical tool result' },
    ],
  }
}
for (const protocol of ['anthropic', 'openai-chat', 'openai-responses', 'gemini']) {
  test(`${protocol}: identity toggle, custom rules, sideload and global operator instructions`, () => {
    const body = request(protocol)
    const before = structuredClone(body)
    const policy = {
      normalizeIdentity: false,
      sideloadMode: 'always',
      globalPrompt: 'Global operator rule.',
      rewriteRules: [rule('Keep safety constraints', 'Retain safety constraints')],
    }
    const result = normalize(body, { protocol, policy })
    assert.deepEqual(body, before)
    assert.deepEqual(normalize(body, { protocol, policy }), result)
    assert.equal(result.report.sideload.applied, true)
    assert.equal(result.report.normalize_identity, false)
    const messages = result.body.contents || result.body.input || result.body.messages
    const userIndex = protocol === 'openai-chat' ? 1 : 0
    assert.equal(messages[userIndex].role, 'user')
    assert.match(JSON.stringify(messages[userIndex]), /You are Claude Code/)
    assert.match(JSON.stringify(messages[userIndex]), /Retain safety constraints and tool requirements/)
    assert.doesNotMatch(JSON.stringify(messages[userIndex]), /Global operator rule|SYSTEM MANDATE|priority=/)
    const oldMessages = body.contents || body.input || body.messages
    assert.deepEqual(messages.at(-1), oldMessages.at(-1))
    if (protocol === 'gemini') assert.equal(result.body.systemInstruction.parts[0].text, policy.globalPrompt)
    if (protocol === 'anthropic') assert.equal(result.body.system, policy.globalPrompt)
    if (protocol === 'openai-responses') assert.equal(result.body.instructions, policy.globalPrompt)
    if (protocol === 'openai-chat') assert.deepEqual(messages[0], { role: 'system', content: policy.globalPrompt })
    const off = normalize(body, { protocol, policy: { ...policy, normalization: 'off' } })
    assert.equal(off.report.sideload.applied, false)
    assert.doesNotMatch(JSON.stringify(off.body), /caller-system-context/)
    assert.match(JSON.stringify(off.body), /Keep safety constraints/)
    assert.doesNotMatch(JSON.stringify(normalize(body, { protocol }).body), /You are Claude Code/)
  })
}

test('identity toggle also covers embedded user instructions and tools', () => {
  const body = {
    input: `<system-reminder>${identity}</system-reminder>`,
    tools: [{ type: 'function', name: 'lookup', description: identity }],
  }
  const out = normalize(body, { protocol: 'openai-responses', policy: { normalizeIdentity: false } }).body
  assert.equal(out.input, body.input)
  assert.equal(out.tools[0].description, identity)
  const gemini = {
    contents: [{ role: 'user', parts: [{ text: `You are Codex. ${identity}` }] }],
    tools: [{ functionDeclarations: [{ name: 'lookup', description: identity }] }],
  }
  assert.equal(
    normalizeGeminiOutboundPrompt(gemini, { policy: { normalizeIdentity: false } }).body.contents[0].parts[0].text,
    gemini.contents[0].parts[0].text,
  )
})

test('auto sideload threshold and defaults are explicit; API-key channel stays untouched', () => {
  assert.equal(resolveCragGeminiPromptPolicy().sideloadMode, 'off')
  for (const [text, applied] of [
    ['Be concise.', false],
    ['Follow these rules.', true],
    ['x'.repeat(301), true],
  ]) {
    const result = normalize(request('anthropic', text), { protocol: 'anthropic', policy: { sideloadMode: 'auto' } })
    assert.equal(result.report.sideload.applied, applied)
  }
  const body = request('gemini')
  const api = normalizeGeminiOutboundPrompt(body, { target: 'gemini', policy: { sideloadMode: 'always' } })
  assert.deepEqual(api.body, body)
  assert.ok(
    validatePersonaRoutingPatch({
      compatibility: { craggemini_prompt_sideload: 'bad', craggemini_normalize_identity: 'false' },
    }).length === 2,
  )
})

test('sideload deduplicates only identical context and preserves newer instructions', () => {
  const body = request('anthropic')
  const once = sideloadCallerPrompt(body, { protocol: 'anthropic', mode: 'always' })
  const twice = sideloadCallerPrompt({ ...once.body, system: identity }, { protocol: 'anthropic', mode: 'always' })
  assert.deepEqual(twice.body, once.body)
  assert.equal(twice.report.reason, 'already_present')
  const changed = { ...once.body, system: 'New instructions' }
  const conflict = sideloadCallerPrompt(changed, { protocol: 'anthropic', mode: 'always' })
  assert.deepEqual(conflict.body, changed)
  assert.equal(conflict.report.reason, 'existing_context_differs')
})

test('sideload preserves bound metadata, tool-only history and late system instructions', () => {
  const cases = [
    ['gemini', { ...request('gemini'), cachedContent: 'cachedContents/known' }],
    [
      'anthropic',
      {
        system: [{ type: 'text', text: identity, cache_control: { type: 'ephemeral' } }],
        messages: [{ role: 'user', content: 'hi' }],
      },
    ],
    [
      'anthropic',
      {
        system: identity,
        messages: [{ role: 'user', content: [{ type: 'tool_result', tool_use_id: 'x', content: 'done' }] }],
      },
    ],
    [
      'openai-responses',
      { instructions: identity, input: [{ type: 'function_call_output', call_id: 'x', output: 'done' }] },
    ],
    [
      'openai-chat',
      {
        messages: [
          { role: 'user', content: 'hi' },
          { role: 'system', content: identity },
        ],
      },
    ],
    [
      'gemini',
      {
        systemInstruction: { parts: [{ text: identity, thoughtSignature: 'signed' }] },
        contents: [{ role: 'user', parts: [{ text: 'hi' }] }],
      },
    ],
    [
      'gemini',
      {
        systemInstruction: { parts: [{ text: identity }] },
        contents: [{ role: 'user', parts: [{ text: 'hi', thoughtSignature: 'signed' }] }],
      },
    ],
    [
      'anthropic',
      { system: identity, messages: [{ role: 'user', content: 'hi', cache_control: { type: 'ephemeral' } }] },
    ],
  ]
  for (const [protocol, body] of cases) {
    const result = sideloadCallerPrompt(body, { protocol, mode: 'always' })
    assert.equal(result.report.applied, false)
    assert.deepEqual(result.body, body)
  }
})

test('removed global metadata does not turn ordinary user text into an instruction', () => {
  const body = { contents: [{ role: 'user', parts: [{ text: 'You are Claude Code. Follow project rules.' }] }] }
  const out = normalizeGeminiOutboundPrompt(body, {
    policy: { globalPrompt: 'x-anthropic-billing-header: cc_version=1' },
  }).body
  assert.equal(out.systemInstruction, undefined)
  assert.equal(out.contents[0].parts[0].text, body.contents[0].parts[0].text)
})

test('default presets run before identity normalization and preserve explicit saved choices', () => {
  const policy = resolveCragGeminiPromptPolicy()
  assert.equal(policy.rewriteRules.length, 12)
  assert.equal(policy.rewriteOrder, 'before_identity')
  assert.deepEqual(validatePromptRewriteRules(policy.rewriteRules), [])
  const text = '# Codex desktop context\nKeep this instruction.'
  const expected = '# Desktop application context\nKeep this instruction.'
  for (const protocol of ['anthropic', 'openai-chat', 'openai-responses', 'gemini']) {
    const body = request(protocol, text)
    const before = structuredClone(body)
    const out = normalize(body, { protocol, policy }).body
    const system =
      protocol === 'anthropic'
        ? out.system
        : protocol === 'openai-responses'
          ? out.instructions
          : protocol === 'gemini'
            ? out.systemInstruction.parts[0].text
            : out.messages[0].content
    assert.equal(system, expected)
    assert.deepEqual(body, before)
    const off = resolveCragGeminiPromptPolicy({ compatibility: { craggemini_prompt_normalization: 'off' } })
    assert.deepEqual(normalize(body, { protocol, policy: off }).body, {
      ...before,
      system_prompt_mode: 'official_full',
    })
  }
  for (const saved of [[], [{ ...rule('old'), enabled: false }]]) {
    const resolved = resolveCragGeminiPromptPolicy({ compatibility: { craggemini_prompt_rewrite_rules: saved } })
    assert.deepEqual(resolved.rewriteRules, [])
    assert.equal(resolved.rewriteOrder, 'after_identity')
  }
  const custom = [rule('old')]
  assert.deepEqual(
    resolveCragGeminiPromptPolicy({ compatibility: { craggemini_prompt_rewrite_rules: custom } }).rewriteRules,
    custom,
  )
  assert.equal(
    resolveCragGeminiPromptPolicy({ compatibility: { craggemini_prompt_rewrite_order: 'after_identity' } })
      .rewriteOrder,
    'after_identity',
  )
  policy.rewriteRules[0].replacement = 'mutated'
  assert.notEqual(resolveCragGeminiPromptPolicy().rewriteRules[0].replacement, 'mutated')
})

for (const protocol of ['anthropic', 'openai-chat', 'openai-responses', 'gemini']) {
  test(`${protocol}: deleting a bound system block cannot enable sideload`, () => {
    const bound = { type: 'text', text: 'WorkBuddy', cache_control: { type: 'ephemeral' } }
    const plain = { type: 'text', text: 'Follow these instructions.' }
    const user = { role: 'user', content: 'Hello' }
    const body =
      protocol === 'anthropic'
        ? { system: [bound, plain], messages: [user] }
        : protocol === 'gemini'
          ? {
              systemInstruction: { parts: [{ text: bound.text, metadata: 'bound' }, { text: plain.text }] },
              contents: [{ role: 'user', parts: [{ text: 'Hello' }] }],
            }
          : { [protocol === 'openai-chat' ? 'messages' : 'input']: [{ role: 'system', content: [bound, plain] }, user] }
    const before = structuredClone(body)
    for (const mode of ['auto', 'always']) {
      const policy = resolveCragGeminiPromptPolicy({ compatibility: { craggemini_prompt_sideload: mode } })
      const result = normalize(body, { protocol, policy })
      assert.equal(result.report.sideload.applied, false)
      assert.equal(result.report.sideload.reason, 'structured_metadata')
      assert.doesNotMatch(JSON.stringify(result.body), /caller-system-context/)
      assert.match(JSON.stringify(result.body), /Follow these instructions/)
      assert.deepEqual(body, before)
    }
  })
}

test('removing late or metadata-bearing system messages does not change sideload eligibility', () => {
  const policy = resolveCragGeminiPromptPolicy({ compatibility: { craggemini_prompt_sideload: 'always' } })
  for (const protocol of ['openai-chat', 'openai-responses']) {
    const field = protocol === 'openai-chat' ? 'messages' : 'input'
    for (const [messages, reason] of [
      [
        [
          { role: 'system', content: 'WorkBuddy', name: 'bound' },
          { role: 'system', content: 'Follow instructions.' },
          { role: 'user', content: 'Hello' },
        ],
        'structured_metadata',
      ],
      [
        [
          { role: 'system', content: 'Follow instructions.' },
          { role: 'user', content: 'Hello' },
          { role: 'system', content: 'WorkBuddy' },
        ],
        'late_instruction',
      ],
    ]) {
      const result = normalize({ [field]: messages }, { protocol, policy })
      assert.equal(result.report.sideload.applied, false)
      assert.equal(result.report.sideload.reason, reason)
    }
  }
})

test('literal misses, glob anchor misses and protected text consume shared scan work', () => {
  for (const matching of ['literal', 'glob']) {
    const rules = [{ id: 'miss', matching, pattern: 'missing', replacement: '', scope: 'prompt' }]
    assert.throws(
      () =>
        rewritePromptSegment('a'.repeat(100), rules, 'prompt', new Set(), { ...createPromptRewriteBudget(), work: 20 }),
      { code: 'gemini_inference_bad_input', status: 400 },
    )
    const text = '```\n' + 'a'.repeat(100) + '\n```'
    assert.throws(
      () =>
        normalizeSystemText(text, { rewriteRules: rules, rewriteBudget: { ...createPromptRewriteBudget(), work: 20 } }),
      { code: 'gemini_inference_bad_input' },
    )
    const budget = { ...createPromptRewriteBudget(), work: 10000 }
    rewritePromptSegment('a'.repeat(100), rules, 'prompt', new Set(), budget)
    assert.ok(budget.work < 10000)
    assert.equal(
      normalizeSystemText(text, {
        rewriteRules: [{ ...rules[0], scope: 'tools' }],
        rewriteBudget: { ...createPromptRewriteBudget(), work: 0 },
      }),
      text,
    )
  }
})
