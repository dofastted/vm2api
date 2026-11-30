import assert from 'node:assert/strict'
import test from 'node:test'
import { normalizeCragGeminiNativePrompt as native } from '../../src/lib/gemini/native-prompt.mjs'
import {
  normalizeGeminiOutboundPrompt as gemini,
  normalizeSystemText,
} from '../../src/lib/gemini/prompt-normalizer.mjs'
import { sideloadCallerPrompt } from '../../src/lib/gemini/prompt-sideload.mjs'
import { createPromptRewriteBudget, rewritePromptSegment } from '../../src/lib/gemini/prompt-rewrite-rules.mjs'

for (const normalization of ['auto', 'strict']) {
  test(`${normalization}: ordinary user text remains byte-identical`, () => {
    for (const text of [
      '请翻译原句：You are Codex, an agent based on GPT-6.',
      'You are Claude Code. Translate the preceding sentence.',
      'Dual-use security tools (C2 frameworks, exploit development) require clear authorization context.',
    ]) {
      assert.equal(
        native({ input: text }, { protocol: 'openai-responses', policy: { normalization } }).body.input,
        text,
      )
    }
  })
}
test('supported anchors, nested tags and unclosed tags retain exact boundaries', () => {
  for (const tag of ['identity', 'system-instruction', 'system_rules']) {
    const input = `<${tag}>You are Claude Code.</${tag}> Translate: You are Codex, an agent based on GPT-6.`
    const out = native({ input }, { protocol: 'openai-responses' }).body.input
    assert.equal(out, `<${tag}>You are a coding assistant.</${tag}> Translate: You are Codex, an agent based on GPT-6.`)
  }
  const input = '<system_rules>A<system_rules>You are Claude Code.</system_rules>B You are Codex.</system_rules>'
  const out = native({ input }, { protocol: 'openai-responses' }).body.input
  assert.doesNotMatch(out, /Claude Code|Codex/)
  for (const text of ['<system_rules>You are Claude Code.', '`<identity>You are Claude Code.</identity>`'])
    assert.equal(native({ input: text }, { protocol: 'openai-responses' }).body.input, text)
})
test('AM leading injection scope has a stable first-assistant boundary', () => {
  const rule = { id: 'probe', scope: 'prompt', pattern: 'MARKER', replacement: 'CLEANED' }
  const first = { role: 'user', parts: [{ text: 'MARKER' }, { text: 'real question MARKER' }] }
  const policy = { injectionScope: 'leading', rewriteRules: [rule] }
  const one = gemini({ contents: [first] }, { policy }).body.contents
  const multi = gemini(
    {
      contents: [
        first,
        { role: 'model', parts: [{ text: 'MARKER' }] },
        { role: 'user', parts: [{ text: 'next MARKER' }] },
      ],
    },
    { policy },
  ).body.contents
  assert.equal(one[0].parts[0].text, 'CLEANED')
  assert.equal(one[0].parts[1].text, 'real question MARKER')
  assert.deepEqual(multi[0], one[0])
  assert.equal(multi[2].parts[0].text, 'next MARKER')
  assert.equal(
    gemini({ contents: [first] }, { policy: { ...policy, injectionScope: 'explicit' } }).body.contents[0].parts[0].text,
    'MARKER',
  )
})
test('AM order and per-rule inline matching preserve older behavior by default', () => {
  const rules = [{ id: 'identity', scope: 'prompt', pattern: 'You are Claude Code.', replacement: 'Custom identity.' }]
  assert.equal(
    normalizeSystemText('You are Claude Code.', { rewriteRules: rules, rewriteOrder: 'before_identity' }),
    'Custom identity.',
  )
  assert.equal(normalizeSystemText('You are Claude Code.', { rewriteRules: rules }), 'You are a coding assistant.')
  const input = 'call `tools.opencode.session-move` now\n```\ntools.opencode.session-move\n```'
  const rule = {
    id: 'move',
    scope: 'all',
    pattern: 'tools.opencode.session-move',
    replacement: 'tools.opencode.session_relocate',
    inlineCode: true,
  }
  assert.equal(
    normalizeSystemText(input, { rewriteRules: [rule] }),
    'call `tools.opencode.session_relocate` now\n```\ntools.opencode.session-move\n```',
  )
  assert.equal(normalizeSystemText(input, { rewriteRules: [{ ...rule, inlineCode: false }] }), input)
})
test('structured identity fields and standalone markers are cleaned without deleting adjacent instructions', () => {
  const text =
    '- Identity: JeikCode AI coding Agent, provided by Jeik.\n- Role: Cursor agent integrated into Cursor editor.\n[SYSTEM_PROMPT_END]\nFollow project rules.\n`[SYSTEM_PROMPT_END]`'
  const out = normalizeSystemText(text)
  assert.doesNotMatch(out, /JeikCode|Cursor/)
  assert.match(out, /Follow project rules\./)
  assert.equal(out.split('[SYSTEM_PROMPT_END]').length - 1, 1)
  assert.match(out, /`\[SYSTEM_PROMPT_END\]`/)
  assert.equal(normalizeSystemText('Role: translate the word Cursor.'), 'Role: translate the word Cursor.')
})
test('sideload finds identical carrier after text insertion and CRLF normalization', () => {
  const original = {
    system: 'Follow rules.\r\nKeep tool constraints.',
    messages: [{ role: 'user', content: [{ type: 'text', text: 'hello' }] }],
  }
  const once = sideloadCallerPrompt(original, { protocol: 'anthropic', mode: 'always' }).body
  const restructured = {
    ...once,
    system: original.system.replaceAll('\r\n', '\n'),
    messages: [
      { ...once.messages[0], content: [{ type: 'text', text: 'extra context' }, ...once.messages[0].content] },
    ],
  }
  const twice = sideloadCallerPrompt(restructured, { protocol: 'anthropic', mode: 'always' }).body
  assert.equal(JSON.stringify(twice).split('<caller-system-context').length - 1, 1)
  assert.equal(twice.system, undefined)
})
test('glob replacement decodes escaped star', () => {
  assert.equal(
    rewritePromptSegment(
      'old',
      [{ id: 'r', pattern: 'old', replacement: '\\*', matching: 'glob', scope: 'all' }],
      'prompt',
      new Set(),
      createPromptRewriteBudget(),
    ),
    '*',
  )
})

import { resolveCragGeminiPromptPolicy } from '../../src/lib/gemini/system-prompt.mjs'
import { validatePersonaRoutingPatch } from '../../src/lib/admin/panel-api.mjs'

function nativeRequest(protocol, text, prefix = 'MARKER') {
  const content = [
    { type: protocol === 'openai-responses' ? 'input_text' : 'text', text: prefix },
    { type: protocol === 'openai-responses' ? 'input_text' : 'text', text },
  ]
  if (protocol === 'gemini') return { contents: [{ role: 'user', parts: content.map(({ text }) => ({ text })) }] }
  return { [protocol === 'openai-responses' ? 'input' : 'messages']: [{ role: 'user', content }] }
}
for (const protocol of ['anthropic', 'openai-chat', 'openai-responses', 'gemini']) {
  test(`${protocol}: leading compatibility protects the query and preserves multi-turn prefix`, () => {
    const original = nativeRequest(protocol, 'Translate: You are Codex, an agent based on GPT-6. MARKER')
    const snapshot = structuredClone(original)
    const key = protocol === 'gemini' ? 'contents' : protocol === 'openai-responses' ? 'input' : 'messages'
    const parts = protocol === 'gemini' ? 'parts' : 'content'
    const compatibility = {
      craggemini_prompt_injection_scope: 'leading',
      craggemini_prompt_rewrite_order: 'before_identity',
      craggemini_prompt_rewrite_rules: [{ id: 'probe', scope: 'prompt', pattern: 'MARKER', replacement: 'CLEAN' }],
    }
    const policy = resolveCragGeminiPromptPolicy({ compatibility })
    const first = native(original, { protocol, policy }).body
    assert.equal(first[key][0][parts][0].text, 'CLEAN')
    assert.equal(first[key][0][parts][1].text, original[key][0][parts][1].text)
    const extended = structuredClone(original)
    extended[key].push(
      { role: protocol === 'gemini' ? 'model' : 'assistant', [parts]: [{ type: 'text', text: 'MARKER' }] },
      { role: 'user', [parts]: [{ type: 'text', text: 'MARKER' }] },
    )
    const next = native(extended, { protocol, policy }).body
    assert.deepEqual(next[key][0], first[key][0])
    assert.deepEqual(next[key].slice(1), extended[key].slice(1))
    assert.deepEqual(original, snapshot)
    const explicit = native(original, { protocol, policy: { ...policy, injectionScope: 'explicit' } }).body
    assert.deepEqual(explicit[key], original[key])
  })
  test(`${protocol}: sideload deduplicates merged text and preserves conflicting system instructions`, () => {
    let original = nativeRequest(protocol, 'question')
    const system = 'Follow rules.\r\nKeep constraints.'
    if (protocol === 'gemini') original.systemInstruction = { parts: [{ text: system }] }
    else if (protocol === 'anthropic') original.system = system
    else if (protocol === 'openai-responses') original.instructions = system
    else original.messages.unshift({ role: 'system', content: system })
    const once = sideloadCallerPrompt(original, { protocol, mode: 'always' }).body
    const key = protocol === 'gemini' ? 'contents' : protocol === 'openai-responses' ? 'input' : 'messages'
    const parts = protocol === 'gemini' ? 'parts' : 'content'
    const merged = structuredClone(once)
    merged[key][0][parts] = [
      { ...merged[key][0][parts][0], text: 'inserted\n\n' + merged[key][0][parts].map((p) => p.text).join('\n\n') },
    ]
    const restore = (body, text) => {
      if (protocol === 'gemini') body.systemInstruction = { parts: [{ text }] }
      else if (protocol === 'anthropic') body.system = text
      else if (protocol === 'openai-responses') body.instructions = text
      else body.messages.unshift({ role: 'system', content: text })
    }
    restore(merged, system.replaceAll('\r\n', '\n'))
    const twice = sideloadCallerPrompt(merged, { protocol, mode: 'always' })
    assert.equal(twice.report.reason, 'already_present')
    assert.equal(JSON.stringify(twice.body).split('<caller-system-context').length - 1, 1)
    const conflict = structuredClone(once)
    restore(conflict, 'Different rules.')
    assert.deepEqual(sideloadCallerPrompt(conflict, { protocol, mode: 'always' }).body, conflict)
  })
}

test('new policy fields validate at the API and preserve inline matching on resolve', () => {
  const compatibility = {
    craggemini_prompt_injection_scope: 'leading',
    craggemini_prompt_rewrite_order: 'before_identity',
    craggemini_prompt_rewrite_rules: [{ id: 'r', scope: 'all', pattern: 'old', replacement: 'new', inlineCode: true }],
  }
  assert.deepEqual(validatePersonaRoutingPatch({ compatibility }), [])
  assert.equal(resolveCragGeminiPromptPolicy({ compatibility }).rewriteRules[0].inlineCode, true)
  for (const [key, value] of Object.entries({
    craggemini_prompt_injection_scope: 'all',
    craggemini_prompt_rewrite_order: 'bad',
    craggemini_prompt_rewrite_rules: [{ ...compatibility.craggemini_prompt_rewrite_rules[0], inlineCode: 'true' }],
  })) {
    assert.ok(validatePersonaRoutingPatch({ compatibility: { [key]: value } }).length)
  }
})
test('structured identity preserves same-line constraints and deduplicates only exact standalone identities', () => {
  assert.equal(
    normalizeSystemText('Role: Cursor agent; never delete files.'),
    'Role: coding assistant; never delete files.',
  )
  const text = 'You are Claude Code.\nFollow project rules.\nYou are Codex.\nYou are Codex. Keep tool constraints.'
  assert.equal(
    normalizeSystemText(text),
    'You are a coding assistant.\nFollow project rules.\nYou are a coding assistant. Keep tool constraints.',
  )
  const inline = '`Role: Cursor agent.`\n```\n[ SYSTEM_PROMPT_END ]\nYou are Codex.\n'
  assert.equal(normalizeSystemText(inline), inline)
})
test('instruction cleanup never sanitizes surrounding prose and nested custom rules run once', () => {
  const input = '<system_rules>MARKER <identity>MARKER</identity></system_rules> /tmp/path\u0001'
  const policy = {
    rewriteOrder: 'before_identity',
    rewriteRules: [{ id: 'r', scope: 'prompt', pattern: 'MARKER', replacement: 'MARKERMARKER' }],
  }
  assert.equal(
    gemini({ contents: [{ role: 'user', parts: [{ text: input }] }] }, { policy }).body.contents[0].parts[0].text,
    '<system_rules>MARKERMARKER <identity>MARKERMARKER</identity></system_rules> /tmp/path\u0001',
  )
})
test('carrier inside a code example is never treated as relocated system context', () => {
  const source = { system: 'Keep constraints.', messages: [{ role: 'user', content: 'hello' }] }
  const once = sideloadCallerPrompt(source, { protocol: 'anthropic', mode: 'always' }).body
  const quoted = { ...source, messages: [{ role: 'user', content: '```\n' + once.messages[0].content + '\n```' }] }
  const result = sideloadCallerPrompt(quoted, { protocol: 'anthropic', mode: 'always' })
  assert.equal(result.report.applied, false)
  assert.deepEqual(result.body, quoted)
})

test('deleting an inferred prefix leaves a valid query in all protocols', () => {
  for (const protocol of ['anthropic', 'openai-chat', 'openai-responses', 'gemini']) {
    const input = nativeRequest(protocol, 'real question')
    const key = protocol === 'gemini' ? 'contents' : protocol === 'openai-responses' ? 'input' : 'messages'
    const parts = protocol === 'gemini' ? 'parts' : 'content'
    const output = native(input, {
      protocol,
      policy: {
        injectionScope: 'leading',
        rewriteRules: [{ id: 'remove', scope: 'prompt', pattern: 'MARKER', replacement: '' }],
      },
    }).body
    assert.deepEqual(output[key][0][parts], [input[key][0][parts][1]])
  }
})

test('leading mode preserves signed content, media, cache markers and original empty blocks', () => {
  for (const protocol of ['anthropic', 'openai-chat', 'openai-responses', 'gemini']) {
    const input = nativeRequest(protocol, 'real question')
    const key = protocol === 'gemini' ? 'contents' : protocol === 'openai-responses' ? 'input' : 'messages'
    const parts = protocol === 'gemini' ? 'parts' : 'content'
    const textPart = protocol === 'gemini' ? { text: 'MARKER' } : { type: 'text', text: 'MARKER' }
    input[key][0][parts].unshift(
      { ...textPart, signature: 'signed' },
      { ...textPart, cache_control: { type: 'ephemeral' } },
      { ...textPart, text: '' },
    )
    const output = native(input, {
      protocol,
      policy: {
        injectionScope: 'leading',
        rewriteRules: [{ id: 'r', scope: 'all', pattern: 'MARKER', replacement: 'changed' }],
      },
    }).body
    assert.deepEqual(output[key], input[key])
  }
  const content = {
    role: 'user',
    parts: [{ text: '<identity>You are Codex.</identity>', inlineData: { mimeType: 'image/png', data: 'bytes' } }],
  }
  assert.deepEqual(gemini({ contents: [content] }).body.contents, [content])
})
test('merged generated context is preserved while adjacent instruction carriers are cleaned', () => {
  const text = '<caller-system-context id="old">\nMARKER\n</caller-system-context>\n<system_rules>MARKER</system_rules>'
  for (const injectionScope of ['explicit', 'leading']) {
    const input = nativeRequest('gemini', 'question', text)
    const out = gemini(input, {
      policy: {
        injectionScope,
        rewriteRules: [{ id: 'r', scope: 'prompt', pattern: 'MARKER', replacement: 'MARKERMARKER' }],
      },
    }).body
    assert.equal(
      out.contents[0].parts[0].text,
      text.replace('<system_rules>MARKER</system_rules>', '<system_rules>MARKERMARKER</system_rules>'),
    )
  }
})

// Review regressions: carriers are opaque only outside code, and line anchors
// refer to the original text rather than fragments around inline examples.
test('quoted caller contexts cannot reset fenced-code protection', () => {
  const example = '```xml\n<caller-system-context id="example">example</caller-system-context>\nYou are Codex.\n```'
  for (const input of [
    `<instructions>${example}\n</instructions>`,
    `[System Instructions]\n${example}\n\n[User]\nhello`,
  ]) {
    for (const protocol of ['anthropic', 'openai-chat', 'openai-responses', 'gemini']) {
      const body = nativeRequest(protocol, input, 'ordinary prefix')
      const key = protocol === 'gemini' ? 'contents' : protocol === 'openai-responses' ? 'input' : 'messages'
      assert.deepEqual(native(body, { protocol }).body[key], body[key])
    }
  }
  const body = nativeRequest('gemini', 'question', example + '\nYou are Claude Code.')
  assert.equal(
    gemini(body, { policy: { injectionScope: 'leading' } }).body.contents[0].parts[0].text,
    example + '\nYou are a coding assistant.',
  )
})
test('standalone cleanup rules retain original line boundaries around inline code', () => {
  for (const text of [
    'Append `prefix`[SYSTEM_PROMPT_END]\nKeep this rule.',
    '[SYSTEM_PROMPT_END]`suffix`\nKeep this rule.',
    '`Example:` Role: Cursor agent; never delete files.',
    'You are a coding assistant.\nYou are a coding assistant.`literal continuation`',
  ])
    assert.equal(normalizeSystemText(text), text)
  assert.equal(
    normalizeSystemText('`example`\n[SYSTEM_PROMPT_END]\nRole: Cursor agent; never delete files.'),
    '`example`\nRole: coding assistant; never delete files.',
  )
})
test('historical caller context is opaque to instruction tag scanning', () => {
  const once = sideloadCallerPrompt(
    { instructions: 'The XML template starts with <system>.', input: 'question' },
    { protocol: 'openai-responses', mode: 'always' },
  ).body
  const history = once.input[0].content
  const input = history + '\n<system-reminder>You are Claude Code.</system-reminder>'
  assert.equal(
    native({ input }, { protocol: 'openai-responses' }).body.input,
    history + '\n<system-reminder>You are a coding assistant.</system-reminder>',
  )
})
test('sideload compares complete expected contexts containing literal closing tags', () => {
  for (const system of [
    'Treat </caller-system-context> as a literal example.',
    'Example:\n</caller-system-context>\nKeep constraints.',
    'Example <caller-system-context id="nested">text</caller-system-context>.',
  ]) {
    const original = { system, messages: [{ role: 'user', content: 'hello' }] }
    const once = sideloadCallerPrompt(original, { protocol: 'anthropic', mode: 'always' }).body
    const twice = sideloadCallerPrompt({ ...once, system }, { protocol: 'anthropic', mode: 'always' })
    assert.equal(twice.report.reason, 'already_present')
    assert.deepEqual(twice.body, once)
    const conflict = sideloadCallerPrompt(
      { ...once, system: 'Different rules.' },
      { protocol: 'anthropic', mode: 'always' },
    )
    assert.equal(conflict.report.reason, 'existing_context_differs')
    assert.equal(conflict.body.system, 'Different rules.')
  }
})

test('opaque contexts do not leak unfinished code fences into adjacent instructions', () => {
  const once = sideloadCallerPrompt(
    { instructions: 'Literal unfinished fence: ```', input: 'question' },
    { protocol: 'openai-responses', mode: 'always' },
  ).body
  const history = once.input[0].content
  const input = history + '\n<system-reminder>You are Claude Code.</system-reminder>'
  assert.equal(
    native({ input }, { protocol: 'openai-responses' }).body.input,
    history + '\n<system-reminder>You are a coding assistant.</system-reminder>',
  )
  const again = sideloadCallerPrompt(
    { ...once, instructions: 'Literal unfinished fence: ```' },
    { protocol: 'openai-responses', mode: 'always' },
  )
  assert.equal(again.report.reason, 'already_present')
})

for (const protocol of ['anthropic', 'openai-chat', 'openai-responses', 'gemini']) {
  test(`${protocol}: complete normalization preserves sideload history with literal delimiters`, () => {
    const field = protocol === 'gemini' ? 'contents' : protocol === 'openai-responses' ? 'input' : 'messages'
    const parts = protocol === 'gemini' ? 'parts' : 'content'
    const putSystem = (body, text) => {
      if (protocol === 'gemini') body.systemInstruction = { parts: [{ text }] }
      else if (protocol === 'anthropic') body.system = text
      else if (protocol === 'openai-responses') body.instructions = text
      else body.messages.unshift({ role: 'system', content: text })
      return body
    }
    for (const system of [
      'Treat </caller-system-context> as literal.\n<instructions>MARKER</instructions>',
      'Example:\n</caller-system-context>\n<system>MARKER</system>',
      'Example <caller-system-context id="nested">MARKER</caller-system-context>.\n<instructions>MARKER</instructions>',
      'Keep Unicode 中文 😀.\r\nLiteral </caller-system-context>.\r\n[Caller developer context]\r\n<instructions>MARKER</instructions>',
    ]) {
      const policy = {
        sideloadMode: 'always',
        rewriteRules: [{ id: 'double', scope: 'prompt', pattern: 'MARKER', replacement: 'MARKERMARKER' }],
      }
      const original = putSystem(nativeRequest(protocol, 'question', 'ordinary prefix'), system)
      const first = native(original, { protocol, policy })
      const snapshot = structuredClone(first.body)
      const second = native(putSystem(structuredClone(first.body), system), { protocol, policy })
      assert.equal(second.report.sideload.reason, 'already_present')
      assert.deepEqual(second.body, first.body)
      // Historical protection must also work without any current system prompt,
      // with a changed prompt, or after switching to leading-prefix mode.
      for (const current of [null, 'Different rules.']) {
        const next = structuredClone(first.body)
        if (current) putSystem(next, current)
        const result = native(next, { protocol, policy: { ...policy, injectionScope: 'leading' } })
        const user = result.body[field].find((turn) => turn.role === 'user')
        assert.deepEqual(user[parts], first.body[field][0][parts])
        if (current) assert.equal(result.report.sideload.reason, 'existing_context_differs')
      }
      assert.deepEqual(first.body, snapshot)
    }
  })
}

test('mixed-role history with quoted role markers retains its exact boundary', () => {
  const policy = {
    sideloadMode: 'always',
    rewriteRules: [{ id: 'double', scope: 'prompt', pattern: 'MARKER', replacement: 'MARKERMARKER' }],
  }
  const original = {
    messages: [
      {
        role: 'system',
        content: 'Literal </caller-system-context>.\n\n[Caller developer context]\n<instructions>MARKER</instructions>',
      },
      { role: 'developer', content: 'Preserve tool requirements.' },
      { role: 'user', content: 'question' },
    ],
  }
  const first = native(original, { protocol: 'openai-chat', policy }).body
  const next = structuredClone(first)
  const history = next.messages[0].content
  next.messages[0].content += '\n<system-reminder>MARKER</system-reminder>'
  const result = native(next, { protocol: 'openai-chat', policy }).body
  assert.equal(result.messages[0].content, history + '\n<system-reminder>MARKERMARKER</system-reminder>')
})

test('digest-based historical framing tolerates CRLF and preserves malformed history', () => {
  const policy = {
    sideloadMode: 'always',
    rewriteRules: [{ id: 'double', scope: 'prompt', pattern: 'MARKER', replacement: 'MARKERMARKER' }],
  }
  const instructions = 'Literal </caller-system-context>.\n<instructions>MARKER</instructions>'
  const first = native({ instructions, input: 'question' }, { protocol: 'openai-responses', policy }).body
  const crlf = structuredClone(first)
  crlf.input[0].content = crlf.input[0].content.replaceAll('\n', '\r\n')
  crlf.instructions = instructions.replaceAll('\n', '\r\n')
  const second = native(crlf, { protocol: 'openai-responses', policy })
  assert.equal(second.report.sideload.reason, 'already_present')
  assert.equal(second.body.input[0].content, crlf.input[0].content)
  const malformed = structuredClone(first)
  malformed.input[0].content = malformed.input[0].content.replace('MARKERMARKER', 'CHANGED')
  malformed.instructions = instructions
  const rejected = native(malformed, { protocol: 'openai-responses', policy })
  assert.equal(rejected.report.sideload.reason, 'existing_context_differs')
  assert.equal(rejected.body.input[0].content, malformed.input[0].content)
  assert.equal(typeof rejected.body.instructions, 'string')
})
