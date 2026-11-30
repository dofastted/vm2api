import assert from 'node:assert/strict'
import test from 'node:test'
import { normalizeCragGeminiNativePrompt as normalize } from '../../src/lib/gemini/native-prompt.mjs'
import { normalizeGeminiOutboundPrompt, normalizeSystemText } from '../../src/lib/gemini/prompt-normalizer.mjs'
import { normalizePromptRewriteRules, validatePromptRewriteRules } from '../../src/lib/gemini/prompt-rewrite-rules.mjs'
import { resolveCragGeminiPromptPolicy } from '../../src/lib/gemini/system-prompt.mjs'
import { validatePersonaRoutingPatch } from '../../src/lib/admin/panel-api.mjs'

const rule = { id: 'client-name', pattern: 'legacy-client', replacement: 'current-client', scope: 'all' }
const policy = { normalization: 'auto', rewriteRules: [rule], globalPrompt: 'Global instructions.' }
const text = 'legacy-client. `legacy-client`\n```text\nlegacy-client\n```'
const rewritten = 'current-client. `legacy-client`\n```text\nlegacy-client\n```'
const tool = { type: 'function', name: 'lookup', description: text, parameters: { type: 'object', description: text } }

for (const protocol of ['anthropic', 'openai-chat', 'openai-responses', 'gemini']) {
  test(`${protocol}: scoped normalization preserves roles, structured history, metadata and retry input`, () => {
    const user = {
      role: 'user',
      content: [
        { type: 'text', text: `<system-reminder>${text}</system-reminder>`, cache_control: { type: 'ephemeral' } },
        { type: 'tool_result', tool_use_id: 'x', content: text },
      ],
    }
    const assistant = {
      role: 'assistant',
      content: [
        { type: 'thinking', thinking: text, signature: 'signed' },
        { type: 'text', text },
        { type: 'tool_use', id: 'x', name: 'lookup', input: { query: text } },
      ],
    }
    let body
    if (protocol === 'anthropic')
      body = {
        system: [{ type: 'text', text, cache_control: { type: 'ephemeral' } }],
        messages: [assistant, user],
        tools: [{ name: 'lookup', description: text, input_schema: tool.parameters }],
      }
    if (protocol === 'openai-chat')
      body = {
        messages: [
          { role: 'developer', content: text },
          assistant,
          user,
          { role: 'tool', content: text, tool_call_id: 'x' },
        ],
        tools: [{ type: 'function', function: tool }],
      }
    if (protocol === 'openai-responses')
      body = {
        instructions: text,
        input: [
          { role: 'developer', content: text },
          assistant,
          user,
          { type: 'function_call_output', call_id: 'x', output: text },
          { type: 'reasoning', encrypted_content: text },
          { type: 'additional_tools', tools: [tool] },
        ],
        tools: [tool, { type: 'namespace', name: 'ns', description: text, tools: [tool] }],
      }
    if (protocol === 'gemini')
      body = {
        systemInstruction: { role: 'system', parts: [{ text, metadata: 'keep' }] },
        contents: [
          {
            role: 'model',
            parts: [
              { text, thought: true, thoughtSignature: 'sig' },
              { text },
              { functionCall: { name: 'lookup', args: { query: text } } },
            ],
          },
          {
            role: 'user',
            parts: [
              { text: `<system-reminder>${text}</system-reminder>` },
              { functionResponse: { name: 'lookup', response: { text } } },
              { inlineData: { mimeType: 'image/png', data: text } },
            ],
          },
        ],
        tools: [{ functionDeclarations: [tool] }],
      }
    const before = structuredClone(body)
    const result = normalize(body, { protocol, policy })
    assert.deepEqual(body, before, 'caller request must remain immutable')
    assert.deepEqual(normalize(body, { protocol, policy }), result, 'a retry starts from the original request')
    assert.ok(result.report.rules_applied.includes('custom:client-name'))
    assert.ok(result.report.scopes_touched.includes('tools'))
    assert.ok(!JSON.stringify(result.report).includes('legacy-client'))
    const out = result.body
    if (protocol === 'anthropic') {
      assert.equal(out.system[0].text, policy.globalPrompt)
      assert.equal(out.system[1].text, rewritten)
      assert.deepEqual(out.system[1].cache_control, body.system[0].cache_control)
      assert.deepEqual(out.messages[0], assistant)
      assert.deepEqual(out.messages[1].content[1], user.content[1])
      assert.deepEqual(out.tools[0].input_schema, tool.parameters)
    } else if (protocol === 'openai-chat') {
      assert.equal(out.messages[0].role, 'system')
      assert.equal(out.messages[1].role, 'developer')
      assert.equal(out.messages[1].content, rewritten)
      assert.deepEqual(out.messages[2], assistant)
      assert.deepEqual(out.messages[4], body.messages[3])
      assert.equal(out.tools[0].function.description, rewritten)
      assert.deepEqual(out.tools[0].function.parameters, tool.parameters)
    } else if (protocol === 'openai-responses') {
      assert.equal(out.instructions, `${policy.globalPrompt}\n\n${rewritten}`)
      assert.deepEqual(out.input[1], assistant)
      assert.deepEqual(out.input.slice(3, 5), body.input.slice(3, 5))
      assert.equal(out.input[5].tools[0].description, rewritten)
      assert.equal(out.tools[1].tools[0].description, rewritten)
    } else {
      assert.equal(out.systemInstruction.role, 'system')
      assert.equal(out.systemInstruction.parts[1].metadata, 'keep')
      assert.equal(out.systemInstruction.parts[1].text, rewritten)
      assert.deepEqual(out.contents[0], body.contents[0])
      assert.deepEqual(out.contents[1].parts.slice(1), body.contents[1].parts.slice(1))
      assert.equal(out.tools[0].functionDeclarations[0].description, rewritten)
    }
  })
}

test('rules are literal, ordered, scoped and disabled by off mode or tool toggle', () => {
  const rules = normalizePromptRewriteRules([
    { ...rule, pattern: 'a.*', replacement: '$&', scope: 'prompt' },
    { ...rule, id: 'disabled', enabled: false },
  ])
  assert.equal(normalizeSystemText('a.* abc', { rewriteRules: rules }), '$& abc')
  const body = { instructions: text, input: 'ordinary legacy-client task', tools: [tool] }
  const off = normalize(body, {
    protocol: 'openai-responses',
    policy: { ...policy, globalPrompt: '', normalization: 'off' },
  }).body
  assert.equal(off.instructions, text)
  assert.deepEqual(off.tools, body.tools)
  const skipTools = normalize(body, { protocol: 'openai-responses', policy: { ...policy, sanitizeTools: false } }).body
  assert.deepEqual(skipTools.tools, body.tools)
  assert.equal(skipTools.input, body.input)
  assert.equal(normalizeSystemText(text, { rewriteRules: [{ ...rule, scope: 'tools' }] }), text)
  const api = normalizeGeminiOutboundPrompt({ systemInstruction: { parts: [{ text }] } }, { target: 'gemini', policy })
  assert.equal(api.body.systemInstruction.parts[0].text, text)
})

test('rule validation and budgets reject invalid config or excessive expansion', () => {
  assert.deepEqual(validatePromptRewriteRules([rule]), [])
  for (const invalid of [
    null,
    {},
    [rule, rule],
    [{ ...rule, pattern: '' }],
    [{ ...rule, scope: 'invalid' }],
    [{ ...rule, replacement: 'x'.repeat(2049) }],
  ]) {
    assert.ok(validatePromptRewriteRules(invalid).length)
  }
  assert.throws(() => normalizePromptRewriteRules([{ ...rule, pattern: '' }]), TypeError)
  assert.ok(
    validatePersonaRoutingPatch({
      compatibility: { craggemini_prompt_rewrite_rules: [{}], craggemini_sanitize_tool_descriptions: 'false' },
    }).length >= 2,
  )
  const resolved = resolveCragGeminiPromptPolicy({
    compatibility: { craggemini_prompt_rewrite_rules: [rule], craggemini_sanitize_tool_descriptions: false },
  })
  assert.equal(resolved.sanitizeTools, false)
  assert.deepEqual(resolved.rewriteRules, [rule])
  const heavy = {
    ...policy,
    globalPrompt: '',
    rewriteRules: [{ ...rule, pattern: 'x', replacement: 'y'.repeat(2048) }],
  }
  assert.throws(
    () =>
      normalize(
        {
          messages: [
            { role: 'system', content: 'x'.repeat(9) },
            { role: 'developer', content: 'x'.repeat(9) },
          ],
        },
        { protocol: 'openai-chat', policy: heavy },
      ),
    { code: 'gemini_inference_bad_input', status: 400, retryable: false },
  )
})

test('billing-only system blocks are removed without damaging other blocks', () => {
  const body = {
    system: [
      { type: 'text', text: 'x-anthropic-billing-header: cc_version=1;' },
      { type: 'text', text: 'Keep safety constraints.', cache_control: { type: 'ephemeral' } },
    ],
    messages: [{ role: 'user', content: 'hello' }],
  }
  assert.deepEqual(normalize(body, { protocol: 'anthropic' }).body.system, [body.system[1]])
})

test('nested instruction regions apply expanding custom rules only once', () => {
  for (const value of [
    '[System Instructions]\n<system-reminder>old</system-reminder>',
    'You are Claude Code.\n<system-reminder>old</system-reminder>',
  ]) {
    const result = normalize(
      { input: value },
      {
        protocol: 'openai-responses',
        policy: { rewriteRules: [{ id: 'expand', pattern: 'old', replacement: 'old-new', scope: 'prompt' }] },
      },
    )
    assert.match(result.body.input, /old-new/)
    assert.doesNotMatch(result.body.input, /old-new-new/)
  }
})

test('user instruction envelopes span fenced examples while code-only envelopes remain untouched', () => {
  const outside = `<system-reminder>${text}</system-reminder>`
  const code =
    '`<system-reminder>legacy-client</system-reminder>`\n```xml\n<system-reminder>legacy-client</system-reminder>\n```'
  const result = normalize({ input: `${outside}\n${code}` }, { protocol: 'openai-responses', policy })
  assert.equal(result.body.input, `<system-reminder>${rewritten}</system-reminder>\n${code}`)
})

test('global rules that remove all text never inject empty native system blocks', () => {
  for (const protocol of ['anthropic', 'openai-chat']) {
    const body = { messages: [{ role: 'user', content: 'hello' }] }
    const out = normalize(body, {
      protocol,
      policy: { globalPrompt: 'legacy-client', rewriteRules: [{ ...rule, replacement: '' }] },
    }).body
    assert.equal(out.system, undefined)
    assert.deepEqual(out.messages, body.messages)
  }
})

test('Gemini snake-case tool declarations retain their shape and clean only descriptions', () => {
  const body = { contents: [{ role: 'user', parts: [{ text: 'hello' }] }], tools: [{ function_declarations: [tool] }] }
  const out = normalize(body, { protocol: 'gemini', policy }).body
  assert.equal(out.tools[0].function_declarations[0].description, rewritten)
  assert.deepEqual(out.tools[0].function_declarations[0].parameters, tool.parameters)
  assert.equal(out.tools[0].functionDeclarations, undefined)
})

test('more than 32 rules can be saved, resolved and applied without truncation', () => {
  const rules = Array.from({ length: 40 }, (_, index) => ({
    id: `rule-${index}`,
    pattern: `token-${index};`,
    replacement: `replaced-${index};`,
    scope: 'prompt',
  }))
  const compatibility = { craggemini_prompt_rewrite_rules: rules }
  assert.deepEqual(validatePromptRewriteRules(rules), [])
  assert.deepEqual(validatePersonaRoutingPatch({ compatibility }), [])
  const resolved = resolveCragGeminiPromptPolicy({ compatibility })
  assert.equal(resolved.rewriteRules.length, 40)
  const body = { instructions: 'token-0; token-39;', input: 'token-39;' }
  const out = normalize(body, { protocol: 'openai-responses', policy: resolved }).body
  assert.equal(out.instructions, 'replaced-0; replaced-39;')
  assert.equal(out.input, body.input)
  assert.ok(validatePromptRewriteRules([...rules, rules[0]]).length)
  assert.ok(validatePromptRewriteRules([...rules, { ...rules[0], id: 'long', pattern: 'x'.repeat(513) }]).length)
})
