import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import { Readable } from 'node:stream'
import test from 'node:test'
import { createGeminiPublicHandler } from '../../src/lib/gemini/routes.mjs'
import { mapCragWorkerError } from '../../src/lib/gemini/direct-client.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'
import { readBody } from '../../src/lib/http/respond.mjs'
import { FULL_GEMINI_CAPABILITIES } from '../../src/lib/protocol/gemini-convert.mjs'
import { createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'
const model = 'gemini-4-neon-xhigh'
const tools = [{ type: 'function', name: 'known', parameters: { type: 'object', properties: {} } }]
const requestBody = (extra = {}) => ({ model, input: 'synthetic check', tools, ...extra })
const frame = (body) => `data: ${JSON.stringify(body)}\n\n`
function fixture({ frames = [], runtime = createMockSchedulerRuntime(), requestLog } = {}) {
  let calls = 0
  const logs = []
  const scheduler = createGeminiScheduler({
    schedulerRuntime: runtime,
    callHost: async (op, args) => {
      const env = {
        id: args?.id || 'env-validation',
        proxy_id: 'px',
        auth_method: 'oauth',
        auth_state: 'authorized',
        models_discovered: true,
        models: [model],
        capabilities: [...FULL_GEMINI_CAPABILITIES],
      }
      if (op === 'list') return { payload_state: 'installed', environments: [env] }
      if (op === 'get') return env
      throw new Error(`unexpected host operation: ${op}`)
    },
    callHostStream: async () => {
      calls++
      return Object.assign(Readable.from(frames), { statusCode: 200, headers: { 'content-type': 'text/event-stream' } })
    },
    resolveProxy: () => 'socks5h://192.0.2.1:1080',
  })
  const handler = createGeminiPublicHandler({
    scheduler,
    readBody,
    json: (res, status, body) => {
      res.statusCode = status
      res.end(JSON.stringify(body))
    },
    requestLog: requestLog || {
      start: () => ({ request_id: `validation-${logs.length}` }),
      finish: (_ctx, log) => logs.push(log),
    },
  })
  return {
    logs,
    get calls() {
      return calls
    },
    async call(body) {
      const req = Object.assign(new EventEmitter(), {
        method: 'POST',
        url: '/v1/responses',
        body,
        headers: {},
        apiKeyKind: 'managed',
        apiKeyRecord: { id: 'test', group_type: 'gemini' },
      })
      const res = new EventEmitter()
      Object.assign(res, { statusCode: 200, headers: {}, chunks: [], writableEnded: false, headersSent: false })
      res.setHeader = (key, value) => {
        res.headers[key.toLowerCase()] = value
      }
      res.writeHead = (status, headers = {}) => {
        res.statusCode = status
        res.headersSent = true
        Object.assign(res.headers, headers)
      }
      res.write = (data) => {
        res.headersSent = true
        res.chunks.push(String(data))
        return true
      }
      res.end = (data) => {
        if (data) res.write(data)
        res.writableEnded = true
        res.emit('finish')
      }
      await handler(req, res)
      return { status: res.statusCode, headers: res.headers, text: res.chunks.join('') }
    },
  }
}

for (const upstreamStatus of [null, 400, 502]) {
  test(`parsed parameter schema rejection stays request-scoped (upstream status: ${upstreamStatus})`, async () => {
    const released = []
    const rt = createMockSchedulerRuntime()
    const runtime = {
      ...rt,
      async releaseLease(id, payload) {
        released.push(payload)
        return rt.releaseLease(id, payload)
      },
    }
    const app = fixture({
      runtime,
      frames: [
        frame({
          error: {
            code: 'gemini_inference_failed',
            ...(upstreamStatus ? { upstream_status: upstreamStatus } : {}),
            message:
              'invalid parameter schema: draft2020-12 metaschema validation failed at /required: items at 1 and 3 are equal',
          },
        }),
      ],
    })
    const res = await app.call(requestBody())
    assert.equal(res.status, 400)
    assert.doesNotMatch(res.text, /refusal_guard|上游不支持/)
    assert.equal(app.logs[0].error_code, 'gemini_invalid_request')
    assert.equal(app.calls, 1)
    assert.equal(released.at(-1)?.error_class, 'request_protocol')
  })
}

test('generic worker errors and unrelated upstream statuses keep the original classification', () => {
  const diagnostic =
    'invalid parameter schema: draft2020-12 metaschema validation failed at /required: items at 1 and 3 are equal'
  for (const [status, message] of [
    [502, 'invalid parameter schema'],
    [403, diagnostic],
    [503, diagnostic],
  ]) {
    const err = mapCragWorkerError(status, { error: { code: 'gemini_inference_failed', message } })
    assert.notEqual(err.requestSchemaError, true)
  }
})
