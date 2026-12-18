import assert from 'node:assert/strict'
import test from 'node:test'
import { createGeminiPanelHandler } from '../../src/lib/gemini/routes.mjs'

test('Node panel reports Google AI Plan as unsupported when kin-gateway is off', async () => {
  const calls = []
  const panel = createGeminiPanelHandler({
    json: (_, status, body) => ({ status, body }),
    readBody: async () => null,
    callHost: async (op) => {
      calls.push(op)
      throw new Error(`unexpected host call: ${op}`)
    },
  })
  const result = await panel({ method: 'GET' }, { setHeader() {} }, '/api/panel/gemini/google-ai-plan/status')
  assert.equal(result.status, 200)
  assert.deepEqual(result.body, { ok: true, data: { runtime: 'node', supported: false } })
  assert.deepEqual(calls, [])
})
