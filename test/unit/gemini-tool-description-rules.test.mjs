import assert from 'node:assert/strict'
import test from 'node:test'
import { authorizePanelRoute } from '../../src/lib/admin/panel-acl.mjs'
import {
  DEFAULT_GEMINI_ROUTING,
  mergeGeminiRouting,
  normalizeGeminiRouting,
  validateGeminiRoutingPatch,
} from '../../src/lib/gemini/routing-config.mjs'
import { createGeminiPanelHandler } from '../../src/lib/gemini/routes.mjs'
import { normalizeGeminiOutboundPrompt } from '../../src/lib/gemini/prompt-normalizer.mjs'
import {
  DEFAULT_GEMINI_TOOL_DESCRIPTION_RULES,
  GEMINI_TOOL_DESCRIPTION_EXECUTION_ORDER,
  GEMINI_TOOL_DESCRIPTION_RULE_LIMITS,
  applyGeminiToolDescriptionRules,
  assertSafeToolDescriptionRegex,
  normalizeGeminiToolDescriptionRules,
  previewGeminiToolDescriptionRules,
  validateGeminiToolDescriptionRulesPatch,
} from '../../src/lib/gemini/tool-description-rules.mjs'
import { buildGeminiRequest, parseInboundToGemini } from '../../src/lib/protocol/gemini-convert.mjs'

function makeRes() {
  const res = {
    statusCode: 200,
    headers: {},
    body: null,
    setHeader(k, v) {
      this.headers[String(k).toLowerCase()] = v
    },
  }
  return res
}

// The engine drops a rule once its wall-clock budget (50ms by default) runs out, so on a loaded
// machine a slow first call can leave a description unrewritten. Tests that check what the rules
// produce hold that clock still; budgetMs is the engine's maximum, which here only bounds the
// regex sandbox's own per-exec timeout. The budget tests drive the clock themselves.
const steadyClock = { now: () => 0, budgetMs: 250 }

test('defaults keep Gemini tool_description_rules disabled at both master and rule levels (#1784)', () => {
  const def = normalizeGeminiRouting({})
  assert.deepEqual(def.tool_description_rules, { enabled: false, rules: [] })
  assert.equal(DEFAULT_GEMINI_ROUTING.tool_description_rules.enabled, false)
  assert.deepEqual(DEFAULT_GEMINI_ROUTING.tool_description_rules.rules, [])

  const normalizedRule = normalizeGeminiToolDescriptionRules({
    enabled: true,
    rules: [{ id: 'r1', pattern: 'foo', replacement: 'bar' }],
  })
  assert.equal(normalizedRule.enabled, true)
  assert.equal(normalizedRule.rules[0].enabled, false, 'individual rule must default to disabled')
  assert.equal(normalizedRule.rules[0].mode, 'literal')
  assert.deepEqual(normalizedRule.rules[0].scope, { env_ids: [], tool_names: [] })

  const preview = previewGeminiToolDescriptionRules(
    [{ name: 'Read', description: 'foo tool', input_schema: { type: 'object' } }],
    normalizedRule,
  )
  assert.deepEqual(preview.matched_rule_ids, [])
  assert.equal(preview.summary.modified_tool_count, 0)
  assert.equal(preview.summary.bytes_delta, 0)
})

test('rules rewrite only tool descriptions across all tool shapes and never touch name, schema, call_id, or inputs (#1784)', () => {
  const originalTools = [
    // Anthropic tool shape
    {
      name: 'Read',
      description: 'Read local files. [internal-hint] Always verify path.',
      input_schema: {
        type: 'object',
        properties: { path: { type: 'string', description: '[internal-hint] keep schema intact' } },
        required: ['path'],
      },
      strict: true,
      call_id: 'call_keep_1',
    },
    // OpenAI Chat function shape
    {
      type: 'function',
      function: {
        name: 'Search',
        description: 'Search docs ([internal-hint]) with UTF-8 中文支持.',
        parameters: { type: 'object', properties: { query: { type: 'string' } } },
      },
    },
    // Gemini native functionDeclarations shape
    {
      functionDeclarations: [
        {
          name: 'Write',
          description: 'Write output [internal-hint].',
          parametersJsonSchema: { type: 'object', properties: { content: { type: 'string' } } },
        },
      ],
    },
  ]
  const snapshot = structuredClone(originalTools)

  const config = {
    enabled: true,
    rules: [
      {
        id: 'strip-hint',
        enabled: true,
        mode: 'literal',
        pattern: '[internal-hint]',
        replacement: '',
      },
      {
        id: 'collapse-spaces',
        enabled: true,
        mode: 'regex',
        pattern: ' {2,}',
        flags: 'g',
        replacement: ' ',
      },
    ],
  }

  const { tools: rewritten, preview } = applyGeminiToolDescriptionRules(originalTools, config, {
    platform: 'gemini',
    environmentId: 'env-01',
    ...steadyClock,
  })

  // Original caller input is never mutated.
  assert.deepEqual(originalTools, snapshot)

  // Only descriptions changed; names, schemas, strict, and call_id are untouched.
  assert.equal(rewritten[0].name, 'Read')
  assert.equal(rewritten[0].description, 'Read local files. Always verify path.')
  assert.deepEqual(rewritten[0].input_schema, snapshot[0].input_schema)
  assert.equal(rewritten[0].strict, true)
  assert.equal(rewritten[0].call_id, 'call_keep_1')

  assert.equal(rewritten[1].function.name, 'Search')
  assert.equal(rewritten[1].function.description, 'Search docs () with UTF-8 中文支持.')
  assert.deepEqual(rewritten[1].function.parameters, snapshot[1].function.parameters)

  assert.equal(rewritten[2].functionDeclarations[0].name, 'Write')
  assert.equal(rewritten[2].functionDeclarations[0].description, 'Write output .')
  assert.deepEqual(
    rewritten[2].functionDeclarations[0].parametersJsonSchema,
    snapshot[2].functionDeclarations[0].parametersJsonSchema,
  )

  // Preview reports exact matched rule IDs and UTF-8 byte deltas without echoing descriptions.
  assert.equal(preview.read_only, true)
  assert.equal(preview.applies_to, 'gemini_only')
  assert.equal(preview.live_request_pipeline_wired, false)
  assert.equal(preview.execution_order, GEMINI_TOOL_DESCRIPTION_EXECUTION_ORDER)
  assert.deepEqual(preview.matched_rule_ids, ['strip-hint', 'collapse-spaces'])
  assert.equal(preview.summary.tool_count, 3)
  assert.equal(preview.summary.modified_tool_count, 3)
  assert.equal(preview.summary.bytes_delta, preview.summary.bytes_after - preview.summary.bytes_before)
  assert.equal(preview.summary.bytes_delta < 0, true)
  for (const row of preview.tools) {
    assert.equal(row.schema_untouched, true)
    assert.equal(row.name_untouched, true)
    assert.equal(Object.hasOwn(row, 'description'), false, 'preview must not echo raw description text')
  }

  // Idempotency: running the same rules a second time produces identical output and 0 byte delta.
  const second = applyGeminiToolDescriptionRules(rewritten, config, {
    platform: 'gemini',
    environmentId: 'env-01',
    ...steadyClock,
  })
  assert.deepEqual(second.tools, rewritten)
  assert.equal(second.preview.summary.modified_tool_count, 0)
  assert.equal(second.preview.summary.bytes_delta, 0)
  assert.deepEqual(second.preview.matched_rule_ids, [])

  // Case-insensitive literal rules remain index-accurate even with Unicode chars whose .toLowerCase() changes length (e.g. İ).
  const unicodeRes = applyGeminiToolDescriptionRules(
    [{ name: 'Inspect', description: 'İstanbul [Hint] trailing' }],
    {
      enabled: true,
      rules: [{ id: 'ci-literal', enabled: true, mode: 'literal', flags: 'i', pattern: '[hint]', replacement: 'OK' }],
    },
    { platform: 'gemini', ...steadyClock },
  )
  assert.equal(unicodeRes.tools[0].description, 'İstanbul OK trailing')
  assert.deepEqual(unicodeRes.preview.matched_rule_ids, ['ci-literal'])
})

test('scope filters by Gemini environment_id, tool_names, enabled toggles, and rejects non-Gemini platforms (#1784)', () => {
  const tools = [
    { name: 'Read', description: 'alpha beta' },
    { name: 'Bash', description: 'alpha beta' },
  ]
  const config = {
    enabled: true,
    rules: [
      {
        id: 'env-scoped',
        enabled: true,
        mode: 'literal',
        pattern: 'alpha',
        replacement: 'ALPHA',
        scope: { env_ids: ['env-gem-1'], tool_names: ['Read'] },
      },
      {
        id: 'disabled-rule',
        enabled: false,
        mode: 'literal',
        pattern: 'beta',
        replacement: 'BETA',
      },
    ],
  }

  // Matching Gemini env + matching tool
  const hit = applyGeminiToolDescriptionRules(tools, config, {
    platform: 'gemini',
    environmentId: 'env-gem-1',
    ...steadyClock,
  })
  assert.deepEqual(hit.preview.matched_rule_ids, ['env-scoped'])
  assert.equal(hit.tools[0].description, 'ALPHA beta')
  assert.equal(hit.tools[1].description, 'alpha beta')

  // Non-matching Gemini env
  const otherEnv = applyGeminiToolDescriptionRules(tools, config, {
    platform: 'gemini',
    environmentId: 'env-gem-2',
    ...steadyClock,
  })
  assert.deepEqual(otherEnv.preview.matched_rule_ids, [])
  assert.equal(otherEnv.preview.summary.modified_tool_count, 0)

  // Non-Gemini platform (Claude / Codex) never applies Gemini rules
  for (const platform of ['claude', 'openai', 'codex']) {
    const ignored = applyGeminiToolDescriptionRules(tools, config, {
      platform,
      environmentId: 'env-gem-1',
    })
    assert.equal(ignored.preview.enabled, false)
    assert.equal(ignored.preview.rules_evaluated, 0)
    assert.deepEqual(ignored.preview.matched_rule_ids, [])
    assert.deepEqual(ignored.tools, tools)
  }

  // Literal mode does not interpret `$&` / `$1` replacement tokens
  const dollar = applyGeminiToolDescriptionRules(
    [{ name: 'Read', description: 'price tag' }],
    {
      enabled: true,
      rules: [{ id: 'lit-dollar', enabled: true, mode: 'literal', pattern: 'price', replacement: '$&-$1' }],
    },
    { platform: 'gemini', ...steadyClock },
  )
  assert.equal(dollar.tools[0].description, '$&-$1 tag')
})

test('static ReDoS checks and runtime budgets guard against catastrophic backtracking, expansion bombs, and timeouts (#1784)', () => {
  const unsafePatterns = [
    '(a+)+$',
    '(a*)*b',
    '([a-z]+){2,}',
    '(a|aa)+',
    '(?=foo)bar',
    '(?!foo)bar',
    '(?<=foo)bar',
    '(?<!foo)bar',
    '(foo)\\1',
    '(?<name>foo)\\k<name>',
    'a++',
    '.*foo.*',
  ]
  for (const pattern of unsafePatterns) {
    assert.throws(() => assertSafeToolDescriptionRegex(pattern), {
      code: 'invalid_gemini_tool_description_rules',
    })
  }

  // Safe regexes pass
  assert.ok(assertSafeToolDescriptionRegex('\\[legacy-[a-z0-9_]+\\]', 'gi') instanceof RegExp)
  assert.ok(assertSafeToolDescriptionRegex('^Note:\\s+\\S+', 'gm') instanceof RegExp)

  // Too many rules rejected
  const tooMany = Array.from({ length: GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxRules + 1 }, (_, i) => ({
    id: `r-${i}`,
    enabled: false,
    mode: 'literal',
    pattern: 'x',
    replacement: 'y',
  }))
  assert.throws(() => validateGeminiToolDescriptionRulesPatch({ enabled: true, rules: tooMany }), {
    code: 'invalid_gemini_tool_description_rules',
  })

  // Duplicate rule IDs rejected
  assert.throws(
    () =>
      validateGeminiToolDescriptionRulesPatch({
        enabled: true,
        rules: [
          { id: 'dup', pattern: 'a', replacement: 'b' },
          { id: 'dup', pattern: 'c', replacement: 'd' },
        ],
      }),
    { code: 'invalid_gemini_tool_description_rules' },
  )

  // Expansion bomb capped by maxOutputDescriptionBytes
  const bomb = applyGeminiToolDescriptionRules(
    [{ name: 'Big', description: 'a'.repeat(200) }],
    {
      enabled: true,
      rules: [{ id: 'expand', enabled: true, mode: 'literal', pattern: 'a', replacement: 'x'.repeat(500) }],
    },
    { platform: 'gemini', ...steadyClock },
  )
  assert.equal(bomb.preview.summary.budget_exceeded, true)
  assert.ok(
    Buffer.byteLength(bomb.tools[0].description, 'utf8') <=
      GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxOutputDescriptionBytes,
  )

  // Match-count cap stops excessive matches per tool
  const manyMatches = applyGeminiToolDescriptionRules(
    [{ name: 'Many', description: 'a'.repeat(GEMINI_TOOL_DESCRIPTION_RULE_LIMITS.maxMatchesPerRulePerTool + 50) }],
    {
      enabled: true,
      rules: [{ id: 'cap', enabled: true, mode: 'literal', pattern: 'a', replacement: 'b' }],
    },
    { platform: 'gemini', ...steadyClock },
  )
  assert.equal(manyMatches.preview.summary.budget_exceeded, true)

  // Zero-length regex match cannot infinite-loop
  const zeroLen = applyGeminiToolDescriptionRules(
    [{ name: 'Zero', description: 'abc' }],
    {
      enabled: true,
      rules: [{ id: 'zl', enabled: true, mode: 'regex', pattern: '^', flags: 'g', replacement: '' }],
    },
    { platform: 'gemini', ...steadyClock },
  )
  assert.equal(zeroLen.tools[0].description, 'abc')

  // Wall-clock budgetMs terminates deterministically
  let tick = 0
  const timedOut = applyGeminiToolDescriptionRules(
    [{ name: 'Slow', description: 'abc abc abc' }],
    {
      enabled: true,
      rules: [{ id: 'slow', enabled: true, mode: 'literal', pattern: 'abc', replacement: 'xyz' }],
    },
    {
      platform: 'gemini',
      budgetMs: 5,
      now: () => {
        tick += 10
        return tick
      },
    },
  )
  assert.equal(timedOut.preview.summary.budget_exceeded, true)
})

test('routing-config validates/merges tool_description_rules and live outbound Gemini conversion stays untouched (#1784)', () => {
  validateGeminiRoutingPatch({
    gemini: {
      tool_description_rules: {
        enabled: true,
        rules: [
          {
            id: 'trim-note',
            enabled: true,
            mode: 'literal',
            pattern: '[legacy]',
            replacement: '',
            scope: { env_ids: ['env-1'], tool_names: ['Read'] },
          },
        ],
      },
    },
  })

  assert.throws(
    () =>
      validateGeminiRoutingPatch({
        gemini: {
          tool_description_rules: {
            enabled: true,
            rules: [{ id: 'bad-redos', enabled: true, mode: 'regex', pattern: '(a+)+$', replacement: '' }],
          },
        },
      }),
    { code: 'invalid_gemini_tool_description_rules' },
  )

  const merged = mergeGeminiRouting(DEFAULT_GEMINI_ROUTING, {
    tool_description_rules: {
      enabled: true,
      rules: [{ id: 'trim-note', enabled: true, pattern: '[legacy]', replacement: '' }],
    },
  })
  assert.equal(merged.tool_description_rules.enabled, true)
  assert.equal(merged.tool_description_rules.rules.length, 1)

  // Live outbound conversion is NOT wired in this preview-only PR.
  const ir = parseInboundToGemini('anthropic', {
    model: 'gemini-4-neon',
    max_tokens: 64,
    messages: [{ role: 'user', content: 'hi' }],
    tools: [{ name: 'Read', description: 'Read [legacy] file', input_schema: { type: 'object', properties: {} } }],
  })
  const nativeReq = buildGeminiRequest(ir, { target: 'antigravity' })
  const normalized = normalizeGeminiOutboundPrompt(nativeReq, { target: 'antigravity' })
  assert.equal(normalized.body.tools[0].functionDeclarations[0].description, 'Read [legacy] file')
})

test('POST /api/panel/gemini/tool-description-rules/preview is read-only, admin-only, and never calls host (#1784)', async (t) => {
  // The route takes no clock, so hold the engine's one still for this test (restored afterwards).
  t.mock.method(performance, 'now', () => 0)
  // ACL: admin only
  assert.equal(authorizePanelRoute('POST', '/api/panel/gemini/tool-description-rules/preview', 'admin').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/gemini/tool-description-rules/preview', 'user').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/gemini/tool-description-rules/preview', 'super').ok, false)

  const savedRouting = {
    gemini: mergeGeminiRouting(DEFAULT_GEMINI_ROUTING, {
      tool_description_rules: {
        enabled: true,
        rules: [
          {
            id: 'saved-rule',
            enabled: true,
            mode: 'literal',
            pattern: 'DEPRECATED:',
            replacement: '',
          },
        ],
      },
    }),
  }

  let hostCalls = 0
  let lastPayload = null
  const handler = createGeminiPanelHandler({
    json: (res, status, payload) => {
      res.statusCode = status
      res.body = payload
      lastPayload = payload
    },
    readBody: async (req) => req._body,
    proxyPool: () => ({ list: () => [] }),
    getRoutingConfig: () => savedRouting,
    callHost: async () => {
      hostCalls += 1
      throw new Error('preview endpoint must never touch host or upstream')
    },
  })

  // 1. Saved routing fallback
  const res1 = makeRes()
  await handler(
    {
      method: 'POST',
      url: '/api/panel/gemini/tool-description-rules/preview',
      _body: {
        environment_id: 'env-1',
        tools: [{ name: 'Read', description: 'DEPRECATED: read file', input_schema: { type: 'object' } }],
      },
    },
    res1,
    '/api/panel/gemini/tool-description-rules/preview',
  )
  assert.equal(res1.statusCode, 200)
  assert.equal(hostCalls, 0)
  assert.equal(lastPayload.ok, true)
  assert.deepEqual(lastPayload.data.matched_rule_ids, ['saved-rule'])
  assert.equal(lastPayload.data.summary.bytes_delta, -11)

  // 2. Inline candidate config override (does not mutate saved routing)
  const res2 = makeRes()
  await handler(
    {
      method: 'POST',
      url: '/api/panel/gemini/tool-description-rules/preview',
      _body: {
        config: {
          enabled: true,
          rules: [
            { id: 'candidate-1', enabled: true, mode: 'regex', pattern: 'v\\d+', flags: 'g', replacement: 'vNext' },
          ],
        },
        tools: [{ name: 'ToolA', description: 'Uses v1 API' }],
      },
    },
    res2,
    '/api/panel/gemini/tool-description-rules/preview',
  )
  assert.equal(res2.statusCode, 200)
  assert.equal(hostCalls, 0)
  assert.deepEqual(lastPayload.data.matched_rule_ids, ['candidate-1'])
  assert.equal(lastPayload.data.summary.bytes_delta, 3)
  assert.equal(savedRouting.gemini.tool_description_rules.rules[0].id, 'saved-rule')

  // 3. Rejects non-Gemini platform and ReDoS regex with HTTP 400
  const res3 = makeRes()
  await handler(
    {
      method: 'POST',
      url: '/api/panel/gemini/tool-description-rules/preview',
      _body: { platform: 'claude', tools: [] },
    },
    res3,
    '/api/panel/gemini/tool-description-rules/preview',
  )
  assert.equal(res3.statusCode, 400)
  assert.equal(lastPayload.ok, false)

  const res4 = makeRes()
  await handler(
    {
      method: 'POST',
      url: '/api/panel/gemini/tool-description-rules/preview',
      _body: {
        config: {
          enabled: true,
          rules: [{ id: 'redos', enabled: true, mode: 'regex', pattern: '(a+)+$', replacement: '' }],
        },
        tools: [{ name: 'T', description: 'aaaa!' }],
      },
    },
    res4,
    '/api/panel/gemini/tool-description-rules/preview',
  )
  assert.equal(res4.statusCode, 400)
  assert.equal(lastPayload.error.code, 'invalid_gemini_tool_description_rules')
  assert.equal(DEFAULT_GEMINI_TOOL_DESCRIPTION_RULES.enabled, false)
})

test('a statically accepted polynomial-backtracking regex is cut off by a real wall-clock limit (#1784)', () => {
  // Four adjacent unbounded classes pass the static validator but backtrack as O(n^4).
  const pattern = '[a-z]*[a-z]*[a-z]*[a-z]*!'
  assert.doesNotThrow(() => assertSafeToolDescriptionRegex(pattern, 'g'))
  const description = 'a'.repeat(2000)
  const started = Date.now()
  const result = applyGeminiToolDescriptionRules(
    [{ name: 'Read', description }],
    { enabled: true, rules: [{ id: 'poly', enabled: true, mode: 'regex', pattern, replacement: 'X' }] },
    { platform: 'gemini', budgetMs: 50 },
  )
  const elapsed = Date.now() - started
  assert.ok(elapsed < 1000, `regex ran ${elapsed}ms; the budget must interrupt a single exec`)
  assert.equal(result.preview.summary.budget_exceeded, true)
  assert.equal(result.tools[0].description, description, 'an interrupted rule must leave the text unchanged')
})
