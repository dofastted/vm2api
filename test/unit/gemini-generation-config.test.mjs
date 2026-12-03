import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { buildDirectEnvelope, prepareDirectNativeTurnBody } from '../../src/lib/gemini/direct-client.mjs'
import { buildGeminiRequest, parseInboundToGemini } from '../../src/lib/protocol/gemini-convert.mjs'

const model = 'gemini-4-neon'
const contents = [{ role: 'user', parts: [{ text: 'synthetic' }] }]
const controls = { maxOutputTokens: 1234, temperature: 0, topP: 0, topK: 20, stopSequences: ['STOP_SYNTH'] }
const snakeControls = { max_output_tokens: 1234, temperature: 0, top_p: 0, top_k: 20, stop_sequences: ['STOP_SYNTH'] }

test('Python native host applies the same generation controls contract', () => {
  execFileSync('python3', ['-B', fileURLToPath(new URL('./gemini-host-generation-config.py', import.meta.url))], {
    encoding: 'utf8',
    stdio: 'pipe',
  })
})

test('integer JSON numeric forms and upper sampling limits are valid', () => {
  const config = JSON.parse('{"maxOutputTokens":1e3,"topK":2.0,"temperature":2,"topP":1}')
  const body = { contents, generationConfig: config }
  const expected = { maxOutputTokens: 1000, topK: 2, temperature: 2, topP: 1 }
  assert.deepEqual(
    prepareDirectNativeTurnBody(model, body, { preserveGenerationConfig: true }).generationConfig,
    expected,
  )
  assert.deepEqual(parseInboundToGemini('gemini', body, { routeModel: model }).generationConfig, expected)
})

test('native Gemini controls survive direct and IR requests only when supported by the transport', () => {
  for (const key of ['generationConfig', 'generation_config']) {
    for (const config of [controls, snakeControls]) {
      const body = { contents, [key]: config }
      const original = structuredClone(body)
      const ir = parseInboundToGemini('gemini', body, { routeModel: model })
      assert.deepEqual(ir.generationConfig, controls)
      assert.deepEqual(ir.requiredCapabilities, ['generation_config'])
      assert.deepEqual(ir.unsupportedFields, ['generationConfig'])
      assert.equal(ir.nativeTuiCompatible, false)
      assert.equal(ir.plainText, null)
      const googleConfig = buildGeminiRequest(ir, { target: 'gemini' }).generationConfig
      for (const [key, value] of Object.entries(controls)) assert.deepEqual(googleConfig[key], value)
      for (const preserveGenerationConfig of [true, false]) {
        const expected = preserveGenerationConfig ? controls : {}
        const direct = prepareDirectNativeTurnBody(model, body, { preserveGenerationConfig })
        assert.deepEqual(direct.generationConfig || {}, expected)
        const rebuilt = buildGeminiRequest(ir, { target: 'antigravity', preserveGenerationConfig })
        assert.deepEqual(rebuilt.generationConfig || {}, expected)
        const envelope = buildDirectEnvelope({
          model,
          requestId: 'req_generation_controls',
          bodyObj: body,
          wireProtocol: preserveGenerationConfig ? 'gemini' : null,
        })
        assert.deepEqual(envelope.body.generationConfig || {}, expected)
      }
      assert.deepEqual(body, original)
    }
  }
})

test('null and empty generation controls request no capability while explicit zero remains significant', () => {
  const cases = [
    [null, {}],
    [{}, {}],
    [{ maxOutputTokens: null, temperature: null, topP: null, topK: null, stopSequences: null }, {}],
    [{ max_output_tokens: null, temperature: null, top_p: null, top_k: null, stop_sequences: null }, {}],
    [{ stopSequences: [] }, {}],
    [{ stop_sequences: [] }, {}],
    [{ temperature: 0, top_p: null, stop_sequences: [] }, { temperature: 0 }],
    [{ topP: 0, top_p: null }, { topP: 0 }],
    [{ topP: null, top_p: 0.8 }, {}],
  ]
  for (const key of ['generationConfig', 'generation_config']) {
    for (const [config, expected] of cases) {
      const body = { contents, [key]: config }
      const original = structuredClone(body)
      const ir = parseInboundToGemini('gemini', body, { routeModel: model })
      assert.deepEqual(ir.generationConfig, expected)
      const configured = Object.keys(expected).length > 0
      assert.deepEqual(ir.requiredCapabilities, configured ? ['generation_config'] : [])
      assert.equal(ir.nativeTuiCompatible, !configured)
      assert.equal(ir.plainText, configured ? null : 'synthetic')
      for (const preserveGenerationConfig of [true, false]) {
        const direct = prepareDirectNativeTurnBody(model, body, { preserveGenerationConfig })
        assert.deepEqual(direct.generationConfig || {}, preserveGenerationConfig ? expected : {})
      }
      assert.deepEqual(body, original)
    }
  }
  const empty = prepareDirectNativeTurnBody(model, { contents }, { preserveGenerationConfig: true })
  assert.equal(empty.generationConfig, undefined, 'do not inject a default output budget')
  assert.equal(
    prepareDirectNativeTurnBody(
      model,
      {
        contents,
        generationConfig: null,
        generation_config: { temperature: 0.8 },
      },
      { preserveGenerationConfig: true },
    ).generationConfig,
    undefined,
  )
})

test('invalid Gemini controls fail locally instead of being coerced or silently dropped', () => {
  const invalid = [
    [],
    'invalid',
    1,
    { temperature: -1 },
    { temperature: 2.1 },
    { temperature: '0.5' },
    { temperature: true },
    { temperature: NaN },
    { temperature: Infinity },
    { topP: -0.1 },
    { top_p: 1.1 },
    { topP: false },
    { maxOutputTokens: 0 },
    { max_output_tokens: 1.5 },
    { maxOutputTokens: true },
    { maxOutputTokens: Number.MAX_SAFE_INTEGER + 1 },
    { topK: 0 },
    { top_k: 1.5 },
    { stopSequences: 'STOP' },
    { stop_sequences: [42] },
    { stopSequences: [null] },
    { stopSequences: [''] },
  ]
  for (const key of ['generationConfig', 'generation_config']) {
    for (const config of invalid) {
      const body = { contents, [key]: config }
      assert.throws(() => parseInboundToGemini('gemini', body, { routeModel: model }), {
        status: 400,
        code: 'gemini_invalid_request',
      })
      assert.throws(() => prepareDirectNativeTurnBody(model, body, { preserveGenerationConfig: true }), {
        status: 400,
        code: 'gemini_invalid_request',
        localError: true,
      })
    }
  }
})
