import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { buildDirectEnvelope } from '../../src/lib/gemini/direct-client.mjs'
import { buildGeminiRequest, parseInboundToGemini } from '../../src/lib/protocol/gemini-convert.mjs'

const model = 'gemini-4-neon'
const contents = [{ role: 'user', parts: [{ text: 'synthetic' }] }]
const controls = { maxOutputTokens: 123, temperature: 0, topP: 0, topK: 20, stopSequences: ['STOP_SYNTH'] }

// Wire-format support does not establish that the worker executes these controls.
// Keep the existing CRAGGemini stripping behavior until execution support is proven.
test('Gemini generation controls remain accepted and stripped on raw and Gemini wire', () => {
  const configs = [
    controls,
    { max_output_tokens: 123, temperature: 0, top_p: 0, top_k: 20, stop_sequences: ['STOP_SYNTH'] },
    null,
    [],
    'ignored',
    17,
    { maxOutputTokens: 0 },
    { max_output_tokens: 1.5 },
    { topK: 0 },
    { temperature: 3 },
    { topP: 1.1 },
    { maxOutputTokens: '123', temperature: '0.5', topP: '0.8', topK: '20' },
    { stopSequences: [''] },
    { stop_sequences: 'STOP' },
    { stopSequences: [42] },
    { temperature: null, stopSequences: [] },
  ]
  for (const key of ['generationConfig', 'generation_config']) {
    for (const config of configs) {
      const body = { contents, [key]: config }
      const original = structuredClone(body)
      const ir = parseInboundToGemini('gemini', body, { routeModel: model })
      assert.equal(buildGeminiRequest(ir, { target: 'antigravity' }).generationConfig, undefined)
      for (const wireProtocol of [null, 'raw', 'gemini']) {
        const envelope = buildDirectEnvelope({ model, requestId: 'req_generation_compat', bodyObj: body, wireProtocol })
        assert.equal(envelope.body.generationConfig, undefined, `${wireProtocol}/${JSON.stringify(config)}`)
      }
      assert.deepEqual(body, original)
    }
  }
})

test('stripping sampling controls preserves image, thinking, and local response constraints', () => {
  const image = {
    responseModalities: ['TEXT', 'IMAGE'],
    imageConfig: { aspectRatio: '16:9', imageSize: '2K' },
    candidateCount: 2,
  }
  const thinkingConfig = { thinkingBudget: 1024 }
  const schema = { type: 'object', properties: { ok: { type: 'boolean' } } }
  const body = {
    contents,
    generationConfig: {
      ...controls,
      ...image,
      thinkingConfig,
      responseMimeType: 'application/json',
      responseJsonSchema: schema,
    },
  }
  const original = structuredClone(body)
  const ir = parseInboundToGemini('gemini', body, { routeModel: model })
  assert.equal(ir.restoreContext.maxOutputTokens, 123)
  assert.deepEqual(ir.restoreContext.stopSequences, ['STOP_SYNTH'])
  assert.deepEqual(ir.restoreContext.responseFormat, { type: 'json_schema', schema })
  assert.equal(ir.thinking.budgetTokens, 1024)
  assert.deepEqual(buildGeminiRequest(ir, { target: 'antigravity' }).generationConfig, image)
  for (const wireProtocol of [null, 'raw', 'gemini']) {
    const envelope = buildDirectEnvelope({ model, requestId: 'req_generation_image', bodyObj: body, wireProtocol })
    assert.deepEqual(envelope.body.generationConfig, { ...image, thinkingConfig })
  }
  assert.deepEqual(body, original)
})

test('Python host infer strips controls at the actual raw and Gemini dispatch boundary', () => {
  execFileSync('python3', ['-B', fileURLToPath(new URL('./gemini-host-generation-config.py', import.meta.url))], {
    encoding: 'utf8',
    stdio: 'pipe',
    timeout: 10_000,
  })
})
