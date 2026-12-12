import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { Readable } from 'node:stream'
import test, { afterEach } from 'node:test'
import { isErrorRow, isIgnoredClientCancel } from '../../src/lib/admin/error-class.mjs'
import { RequestLogStore, summarizeBody } from '../../src/lib/admin/request-log.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { RefusalDeviceBlocksRepo } from '../../src/lib/db/repos/refusal-device-blocks-repo.mjs'
import { RefusalGuardsRepo } from '../../src/lib/db/repos/refusal-guards-repo.mjs'
import { RefusalSessionBlocksRepo } from '../../src/lib/db/repos/refusal-session-blocks-repo.mjs'
import { UsageLogsView } from '../../src/lib/db/repos/usage-logs-view.mjs'
import { createGeminiPublicHandler } from '../../src/lib/gemini/routes.mjs'
import { readBody } from '../../src/lib/http/respond.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'
import { createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'
import {
  FULL_GEMINI_CAPABILITIES,
  createGeminiCollector,
  createGeminiEventDecoder,
  createSseFrameSplitter,
  normalizeGeminiUsage,
  parseInboundToGemini,
  validateAntigravityTargetAdmission,
} from '../../src/lib/protocol/gemini-convert.mjs'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'
import {
  effortFromModelName,
  effortFromThinkingBudget,
  reasoningEffortOf,
  resolveGeminiReasoningEffort,
} from '../../src/lib/protocol/log-fields.mjs'
import { disjointOpenaiUsage } from '../../src/lib/protocol/openai-usage.mjs'
import { normalizeUsage } from '../../src/lib/admin/pricing.mjs'

const dbFixtures = []
const logStores = []
afterEach(async () => {
  for (const store of logStores.splice(0)) await store.close()
  for (const fixture of dbFixtures.splice(0)) await fixture.close()
})

async function freshPgDb() {
  const fixture = await openTestDatabase({ prefix: 'gemini_log' })
  dbFixtures.push(fixture)
  return fixture.db
}

async function tmpLogStore(mode = 'debug') {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-gem-rlog-'))
  const db = await freshPgDb()
  const store = new RequestLogStore({ dataDir: dir, db, mode })
  logStores.push(store)
  return store
}

function makeRes() {
  const res = new EventEmitter()
  res.headers = {}
  res.statusCode = 200
  res.chunks = []
  res.writableEnded = false
  res.headersSent = false
  res.setHeader = (k, v) => {
    res.headers[k.toLowerCase()] = v
  }
  res.getHeaders = () => ({ ...res.headers })
  res.writeHead = (status, headers = {}) => {
    res.statusCode = status
    res.headersSent = true
    for (const [k, v] of Object.entries(headers)) res.headers[k.toLowerCase()] = v
  }
  res.write = (chunk) => {
    res.headersSent = true
    res.chunks.push(typeof chunk === 'string' ? chunk : Buffer.from(chunk).toString('utf8'))
    return true
  }
  res.end = (chunk) => {
    if (chunk) res.write(chunk)
    res.headersSent = true
    res.writableEnded = true
    res.emit('finish')
    res.emit('close')
  }
  res.bodyText = () => res.chunks.join('')
  res.jsonBody = () => JSON.parse(res.bodyText())
  return res
}

function makeReq({ method = 'POST', url, body, headers = {}, groupType = 'gemini', apiKeyKind = 'managed' }) {
  const req = new EventEmitter()
  req.method = method
  req.url = url
  req.body = body
  req.headers = headers
  req.socket = { remoteAddress: '127.0.0.1' }
  req.apiKeyKind = apiKeyKind
  req.apiKeyRecord = { id: 'key-gem-1', user_id: 9, group_id: 1, group_type: groupType }
  return req
}

test('#2436 Responses context overflow uses a failed SSE terminal only before streaming output', async (t) => {
  const model = 'gemini-4-neon'
  const overflowBody = { model, input: 'x'.repeat(190001), stream: true }
  const rejectOpts = { routingOverrides: { prompt_overflow_policy: 'reject' } }
  const admissionError = () => {
    try {
      validateAntigravityTargetAdmission('openai-responses', overflowBody, rejectOpts)
      assert.fail('expected real admission overflow')
    } catch (error) {
      assert.equal(error.code, 'gemini_invalid_request')
      assert.deepEqual(error.details, {
        reason: 'prompt_part_too_long',
        limit: 190000,
        actual: 190001,
        policy: 'reject',
      })
      return error
    }
  }
  const routes = [
    ['Responses', '/v1/responses', { model, input: 'hello' }],
    ['Chat', '/v1/chat/completions', { model, messages: [{ role: 'user', content: 'hello' }] }],
    ['Anthropic', '/v1/messages', { model, max_tokens: 32, messages: [{ role: 'user', content: 'hello' }] }],
    [
      'Gemini',
      `/v1beta/models/${model}:streamGenerateContent`,
      { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
    ],
  ]
  const run = async ({
    route = routes[0],
    stream = true,
    change = () => {},
    emitted = false,
    dispatchAdmission = false,
    store = null,
  } = {}) => {
    const error = admissionError()
    change(error)
    const rows = []
    const handler = createGeminiPublicHandler({
      json: jsonResponder,
      readBody: async () => ({}),
      scheduler: {
        stream: async (options) => {
          if (dispatchAdmission)
            validateAntigravityTargetAdmission(options.inboundProtocol, options.rawInboundBody, rejectOpts)
          if (emitted) options.onEvent({ kind: 'text', text: 'already written' })
          throw error
        },
      },
      requestLog: {
        start: (req) =>
          store?.start(req, { protocol: 'openai.responses' }) || { request_id: 'context-overflow', t0: Date.now() },
        finish: (ctx, row) => {
          rows.push(row)
          store?.finish(ctx, row)
        },
      },
    })
    const res = makeRes()
    await handler(makeReq({ url: route[1], body: dispatchAdmission ? overflowBody : { ...route[2], stream } }), res)
    assert.equal(res.writableEnded, true)
    assert.equal(rows.length, 1)
    assert.equal(rows[0].status, res.statusCode)
    assert.equal(rows[0].final_state, 'failed')
    assert.equal(rows[0].error_code, error.code)
    assert.equal(rows[0].usage, undefined)
    return { res, error }
  }

  await t.test('streaming Responses admission overflow returns exactly one response.failed without usage', async () => {
    const store = await tmpLogStore('normal')
    t.after(() => {
      store.db.close()
      fs.rmSync(store.dataDir, { recursive: true, force: true })
    })
    const { res, error } = await run({ dispatchAdmission: true, store })
    assert.equal(res.statusCode, 200)
    assert.match(res.headers['content-type'], /^text\/event-stream/)
    const frames = res.bodyText().trim().split('\n\n')
    assert.equal(frames.length, 1)
    const [event, data] = frames[0].split('\n')
    assert.equal(event, 'event: response.failed')
    const payload = JSON.parse(data.slice('data: '.length))
    assert.match(payload.response.id, /^resp_[a-f0-9]+$/)
    const { id, ...response } = payload.response
    assert.deepEqual(
      { ...payload, response },
      {
        type: 'response.failed',
        response: {
          object: 'response',
          status: 'failed',
          model,
          output: [],
          error: { code: 'context_length_exceeded', message: error.message, limit: 190000, actual: 190001 },
        },
      },
    )
    assert.doesNotMatch(res.bodyText(), /response\.completed|\[DONE\]|"usage"/)
    const row = store.queryNormal({ limit: 1 }).items[0]
    assert.equal(row.status, 200)
    assert.equal(row.final_state, 'failed')
    assert.equal(row.error_code, 'gemini_invalid_request')
    assert.equal(row.input_tokens || 0, 0)
    assert.equal(row.output_tokens || 0, 0)
    assert.equal(row.total_cost || 0, 0)
    assert.equal(row.actual_cost || 0, 0)
  })

  for (const route of routes) {
    for (const stream of route[0] === 'Gemini' ? [true] : [false, true]) {
      if (route[0] === 'Responses' && stream) continue
      await t.test(`${route[0]} stream=${stream} keeps the original HTTP 400 envelope`, async () => {
        const { res, error } = await run({ route, stream })
        assert.equal(res.statusCode, 400)
        assert.match(res.headers['content-type'], /^application\/json/)
        const expected = {
          type: 'invalid_request_error',
          code: error.code,
          message: error.message,
          details: { ...error.details, retryable: false },
        }
        assert.deepEqual(
          res.jsonBody(),
          route[0] === 'Gemini'
            ? {
                error: {
                  code: 400,
                  message: error.message,
                  status: 'INVALID_ARGUMENT',
                  details: [
                    {
                      '@type': 'type.googleapis.com/google.rpc.ErrorInfo',
                      reason: error.code,
                      metadata: {
                        reason: 'prompt_part_too_long',
                        limit: '190000',
                        actual: '190001',
                        policy: 'reject',
                        retryable: 'false',
                      },
                    },
                  ],
                },
              }
            : route[0] === 'Anthropic'
              ? { type: 'error', error: expected }
              : { error: expected },
        )
      })
    }
  }

  const invalidDetails = [
    ['actual equals limit', { actual: 190000 }],
    ['actual below limit', { actual: 189999 }],
    ['other reason', { reason: 'invalid_tools' }],
    ['missing reason', { reason: undefined }],
    ...['limit', 'actual'].flatMap((field) => [
      [`missing ${field}`, { [field]: undefined }],
      [`null ${field}`, { [field]: null }],
      [`string ${field}`, { [field]: field === 'limit' ? '190000' : '190001' }],
      [`fractional ${field}`, { [field]: field === 'limit' ? 190000.5 : 190001.5 }],
      [`NaN ${field}`, { [field]: NaN }],
      [`infinite ${field}`, { [field]: field === 'limit' ? -Infinity : Infinity }],
      [`unsafe ${field}`, { [field]: field === 'limit' ? -(2 ** 53) : 2 ** 53 }],
    ]),
  ]
  for (const [name, details] of invalidDetails) {
    await t.test(`${name} keeps HTTP 400`, async () => {
      const { res } = await run({ change: (error) => Object.assign(error.details, details) })
      assert.equal(res.statusCode, 400)
      assert.equal(res.jsonBody().error.code, 'gemini_invalid_request')
    })
  }
  for (const [name, change, status] of [
    [
      'no details',
      (error) => {
        delete error.details
      },
      400,
    ],
    [
      'other 400 code',
      (error) => {
        error.code = 'gemini_unsupported_turn'
      },
      400,
    ],
    [
      '401',
      (error) => {
        error.status = 401
      },
      401,
    ],
    [
      '429',
      (error) => {
        error.status = 429
      },
      429,
    ],
  ]) {
    await t.test(`${name} keeps the original HTTP error`, async () => {
      const { res, error } = await run({ change })
      assert.equal(res.statusCode, status)
      assert.equal(res.jsonBody().error.code, error.code)
    })
  }
  await t.test('headers already sent keeps the existing in-stream error', async () => {
    const { res, error } = await run({ emitted: true })
    assert.equal(res.statusCode, 200)
    assert.match(res.bodyText(), /already written/)
    assert.match(res.bodyText(), /event: error\ndata: /)
    assert.match(res.bodyText(), /"code":"gemini_invalid_request"/)
    assert.match(res.bodyText(), new RegExp(error.message.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')))
    assert.doesNotMatch(res.bodyText(), /response\.failed|context_length_exceeded|response\.completed|\[DONE\]/)
  })
})

function jsonResponder(res, status, payload) {
  res.writeHead(status, { 'Content-Type': 'application/json' })
  res.end(JSON.stringify(payload))
}

function delayedSseResponse(entries, { statusCode = 200, contentType = 'text/event-stream; charset=utf-8' } = {}) {
  const stream = new Readable({ read() {} })
  stream.statusCode = statusCode
  stream.headers = { 'content-type': contentType }
  ;(async () => {
    for (const entry of entries) {
      if (stream.destroyed) return
      const delayMs = typeof entry === 'object' ? entry.delayMs || 0 : 0
      const data = typeof entry === 'object' ? entry.data : entry
      if (delayMs > 0) await new Promise((r) => setTimeout(r, delayMs))
      if (stream.destroyed) return
      stream.push(data)
    }
    if (!stream.destroyed) stream.push(null)
  })()
  return stream
}

test('Gemini cache + reasoning usage is never double-subtracted in RequestLogStore and UsageLogsView', async (t) => {
  const store = await tmpLogStore('debug')
  t.after(() => {
    store.db.close()
    fs.rmSync(store.dataDir, { recursive: true, force: true })
  })

  // Unit check: disjoint Gemini usage with cache_read_tokens + reasoning_tokens stays disjoint.
  const rawGeminiUsage = { input_tokens: 300, output_tokens: 200, cache_read_tokens: 700, reasoning_tokens: 80 }
  const normalized = normalizeUsage(disjointOpenaiUsage(rawGeminiUsage))
  assert.equal(normalized.input_tokens, 300)
  assert.equal(normalized.cache_read_tokens, 700)
  assert.equal(normalized.output_tokens, 200)
  assert.equal(normalized.reasoning_tokens, 80)

  const scheduler = createGeminiScheduler({
    schedulerRuntime: createMockSchedulerRuntime(),
    callHost: async (op) => {
      if (op === 'list') {
        return {
          payload_state: 'installed',
          environments: [
            {
              id: 'env-cache-1',
              proxy_id: 'px-1',
              auth_state: 'authorized',
              auth_method: 'oauth',
              models_discovered: true,
              models: ['gemini-4-neon'],
              capabilities: [...FULL_GEMINI_CAPABILITIES],
            },
          ],
        }
      }
      if (op === 'get') return { id: 'env-cache-1', proxy_id: 'px-1', auth_method: 'oauth' }
      throw new Error(`unexpected op ${op}`)
    },
    callHostStream: async () =>
      delayedSseResponse([
        {
          delayMs: 15,
          data: `data: ${JSON.stringify({
            response: {
              responseId: 'resp_cache_1',
              modelVersion: 'gemini-4-neon',
              candidates: [{ content: { role: 'model', parts: [{ text: 'Thinking...', thought: true }] } }],
              usageMetadata: { promptTokenCount: 1000, cachedContentTokenCount: 700 },
            },
          })}\n\n`,
        },
        {
          delayMs: 35,
          data: `data: ${JSON.stringify({
            response: {
              candidates: [
                {
                  content: { role: 'model', parts: [{ text: 'Cached answer.' }] },
                  groundingMetadata: {
                    webSearchQueries: ['gemini cache'],
                    groundingChunks: [{ web: { uri: 'https://example.test/cache', title: 'Cache' } }],
                  },
                  finishReason: 'STOP',
                },
              ],
              usageMetadata: {
                promptTokenCount: 1000,
                cachedContentTokenCount: 700,
                candidatesTokenCount: 120,
                thoughtsTokenCount: 80,
                totalTokenCount: 1200,
              },
            },
          })}\n\n`,
        },
      ]),
    resolveProxy: () => 'socks5h://192.0.2.10:1080',
  })

  const handler = createGeminiPublicHandler({
    json: jsonResponder,
    readBody: async () => ({}),
    scheduler,
    requestLog: store,
    groupsRepo: { rateMultiplier: () => 1 },
  })

  const res = makeRes()
  await handler(
    makeReq({
      url: '/v1beta/models/gemini-4-neon:generateContent?key=secret-demo',
      groupType: 'gemini',
      headers: { 'x-opencode-session-id': 'sess-gem-001' },
      body: {
        systemInstruction: { parts: [{ text: 'Be helpful.' }] },
        contents: [{ role: 'user', parts: [{ text: 'Explain cache.' }] }],
        tools: [{ functionDeclarations: [{ name: 'lookup', parameters: { type: 'object', properties: {} } }] }],
        generationConfig: {
          maxOutputTokens: 512,
          thinkingConfig: { thinkingLevel: 'THINKING_LEVEL_HIGH', includeThoughts: true },
        },
      },
    }),
    res,
  )

  assert.equal(res.statusCode, 200)
  const listed = store.queryNormal({ limit: 5 }).items
  assert.equal(listed.length, 1)
  const row = listed[0]
  assert.equal(row.path, '/v1beta/models/gemini-4-neon:generateContent')
  assert.equal(row.input_tokens, 300)
  assert.equal(row.cache_read_tokens, 700)
  assert.equal(row.output_tokens, 200)
  assert.equal(row.web_search_requests, 1)
  assert.equal(row.reasoning_effort, 'high')
  assert.equal(row.session_id, 'sess-gem-001')
  assert.match(row.outbound_session_id || '', /^cs_[a-f0-9]{24}$/)
  assert.equal(row.attempt_count, 1)
  assert.equal(row.upstream_status, 200)
  assert.equal(row.has_tools, true)
  assert.ok(Number.isFinite(row.first_byte_ms) && row.first_byte_ms >= 0)
  assert.ok(Number.isFinite(row.first_token_ms) && row.first_token_ms >= row.first_byte_ms)
  assert.ok(Number.isFinite(row.generation_ms) && row.generation_ms > 0)
  assert.ok(row.total_cost != null && row.total_cost > 0)

  const viewRow = new UsageLogsView(store.db).listBatch({ limit: 5 }).logs[0]
  assert.equal(viewRow.inputTokens, 300)
  assert.equal(viewRow.cacheReadInputTokens, 700)
  assert.equal(viewRow.outputTokens, 200)
  assert.equal(viewRow.totalTokens, 1200)
  assert.equal(viewRow.reasoningEffort, 'high')
  assert.ok(viewRow.generationMs != null && viewRow.generationMs > 0)

  // Debug capture must retain inbound, outbound, summary, and full client response body/headers/status.
  const debug = store.getDebug(row.request_id)
  assert.ok(debug)
  assert.equal(debug.inbound_summary.messages_count, 1)
  assert.deepEqual(debug.inbound_summary.roles, ['user'])
  assert.equal(debug.inbound_summary.tool_functions_count, 1)
  assert.equal(debug.inbound_summary.max_tokens, 512)
  assert.equal(debug.inbound_summary.has_thinking, true)
  assert.equal(debug.inbound_summary.system_len, 'Be helpful.'.length)
  assert.equal(debug.outbound_body_source, 'craggemini')
  assert.ok(debug.outbound_body?.contents?.length === 1)
  assert.equal(debug.outbound_summary.messages_count, 1)
  assert.equal(debug.response?.status, 200)
  assert.equal(debug.response?.headers?.['content-type'], 'application/json')
  assert.ok(debug.response?.bytes > 0)
  assert.match(debug.response?.body || '', /Cached answer\./)
})

test('reasoningEffortOf and resolveGeminiReasoningEffort cover Gemini, OpenAI, Anthropic, and model suffixes', () => {
  assert.equal(
    reasoningEffortOf({ generationConfig: { thinkingConfig: { thinkingLevel: 'THINKING_LEVEL_MEDIUM' } } }),
    'medium',
  )
  assert.equal(reasoningEffortOf({ generation_config: { thinking_config: { thinking_level: 'minimal' } } }), 'minimal')
  assert.equal(effortFromThinkingBudget(0), 'none')
  assert.equal(effortFromThinkingBudget(-1), 'auto')
  assert.equal(effortFromThinkingBudget(2048), 'low')
  assert.equal(effortFromThinkingBudget(8192), 'medium')
  assert.equal(effortFromThinkingBudget(24576), 'high')

  assert.equal(effortFromModelName('gemini-4-neon-high'), 'high')
  assert.equal(effortFromModelName('ag-gpt-oss-120b-medium'), 'medium')
  assert.equal(effortFromModelName('gemini-3-pro(xhigh)'), 'xhigh')
  assert.equal(effortFromModelName('gemini-2.5-pro'), null)

  // OpenAI xhigh is preserved in Gemini IR instead of being collapsed to high.
  const chatParsed = parseInboundToGemini('openai-chat', {
    model: 'gemini-3-pro',
    reasoning_effort: 'xhigh',
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.equal(chatParsed.thinking?.effort, 'xhigh')
  assert.equal(resolveGeminiReasoningEffort({ inbound: { reasoning_effort: 'xhigh' }, parsed: chatParsed }), 'xhigh')

  // Disabled thinking stays 'none' even when Gemini 3 outbound config emits thinkingLevel:'low', includeThoughts:false.
  const disabledParsed = parseInboundToGemini('anthropic', {
    model: 'gemini-3-pro',
    max_tokens: 64,
    thinking: { type: 'disabled' },
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.equal(
    resolveGeminiReasoningEffort({
      inbound: { thinking: { type: 'disabled' } },
      parsed: disabledParsed,
      outboundBody: { generationConfig: { thinkingConfig: { thinkingLevel: 'low', includeThoughts: false } } },
      model: 'gemini-3-pro-high',
    }),
    'none',
  )

  // Model suffix fallback when request carries no explicit thinking fields.
  assert.equal(
    resolveGeminiReasoningEffort({
      inbound: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
      model: 'anti-claude-sonnet-4-6-high',
      upstreamModel: 'claude-sonnet-4-6-high',
    }),
    'high',
  )
})

test('normalizeGeminiUsage and decoder.flush preserve split usageMetadata and missing finishReason totals', () => {
  assert.deepEqual(
    normalizeGeminiUsage({
      cached_content_token_count: 40,
      candidates_token_count: 30,
      thoughts_token_count: 20,
      total_token_count: 150,
    }),
    {
      input_tokens: 60,
      output_tokens: 50,
      cache_read_tokens: 40,
      cache_creation_input_tokens: 0,
      reasoning_tokens: 20,
      total_tokens: 150,
    },
  )

  const decoder = createGeminiEventDecoder({ fallbackModel: 'gemini-2.5-pro' })
  const collector = createGeminiCollector({ fallbackModel: 'gemini-2.5-pro' })
  const emit = (ev) => collector.push(ev)
  const splitter = createSseFrameSplitter((frame) => decoder.decodeSseFrame(frame, emit))
  splitter.push(
    `data: ${JSON.stringify({
      candidates: [{ content: { role: 'model', parts: [{ text: 'Hello ' }] } }],
      usageMetadata: { promptTokenCount: 100, cachedContentTokenCount: 40 },
    })}\n\n`,
  )
  // Second chunk omits cachedContentTokenCount and finishReason; flush must emit merged usage.
  splitter.push(
    `data: ${JSON.stringify({
      candidates: [{ content: { role: 'model', parts: [{ text: 'world' }] } }],
      usageMetadata: { promptTokenCount: 100, candidatesTokenCount: 25, thoughtsTokenCount: 15, totalTokenCount: 140 },
    })}\n\n`,
  )
  splitter.flush()
  decoder.flush(emit)

  const res = collector.result()
  assert.equal(res.text, 'Hello world')
  assert.deepEqual(res.usage, {
    input_tokens: 60,
    output_tokens: 40,
    cache_read_tokens: 40,
    cache_creation_input_tokens: 0,
    reasoning_tokens: 15,
    total_tokens: 140,
  })
})

test('delegated handle-protocol path captures inbound/outbound debug bodies, timing, effort, and real attempts/errors', async (t) => {
  const store = await tmpLogStore('debug')
  t.after(() => {
    store.db.close()
    fs.rmSync(store.dataDir, { recursive: true, force: true })
  })

  let streamCalls = 0
  const envs = [
    {
      id: 'env-a',
      proxy_id: 'px-1',
      auth_state: 'authorized',
      auth_method: 'api_key',
      models_discovered: true,
      models: ['gemini-4-neon'],
      capabilities: [...FULL_GEMINI_CAPABILITIES],
    },
    {
      id: 'env-b',
      proxy_id: 'px-2',
      auth_state: 'authorized',
      auth_method: 'api_key',
      models_discovered: true,
      models: ['gemini-4-neon'],
      capabilities: [...FULL_GEMINI_CAPABILITIES],
    },
  ]
  const scheduler = createGeminiScheduler({
    schedulerRuntime: createMockSchedulerRuntime(),
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      throw new Error(`unexpected op ${op}`)
    },
    callHostStream: async () => {
      streamCalls += 1
      if (streamCalls === 1) {
        return delayedSseResponse([JSON.stringify({ code: 'gemini_upstream_unavailable', message: '503' })], {
          statusCode: 503,
          contentType: 'application/json',
        })
      }
      return delayedSseResponse([
        {
          delayMs: 10,
          data: `data: ${JSON.stringify({
            candidates: [{ content: { role: 'model', parts: [{ text: 'delegated-ok' }] } }],
            usageMetadata: { promptTokenCount: 200, cachedContentTokenCount: 150 },
          })}\n\n`,
        },
        {
          delayMs: 25,
          data: `data: ${JSON.stringify({
            candidates: [{ content: { role: 'model', parts: [{ text: '!' }] }, finishReason: 'STOP' }],
            usageMetadata: {
              promptTokenCount: 200,
              cachedContentTokenCount: 150,
              candidatesTokenCount: 20,
              thoughtsTokenCount: 10,
              totalTokenCount: 230,
            },
          })}\n\n`,
        },
      ])
    },
    resolveProxy: () => 'socks5h://192.0.2.10:1080',
  })

  const geminiHandler = createGeminiPublicHandler({
    json: jsonResponder,
    readBody: async () => ({}),
    scheduler,
    requestLog: store,
    groupsRepo: { rateMultiplier: () => 1 },
  })

  const protocolHandler = createHandleProtocol({
    json: jsonResponder,
    writeSSEHeaders(res) {
      res.writeHead(200, { 'Content-Type': 'text/event-stream; charset=utf-8' })
    },
    readBody: async (req) => req.body,
    requireAuth: () => true,
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 5000 },
      paths: { data: store.dataDir },
    },
    requestLog: store,
    stickyRouter: {},
    accountQuota: {},
    apiKeyStore: { acquire: () => ({ ok: true }), release() {} },
    apiScheduler: {},
    apiEndpointStore: {},
    stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
    routingConfig: { failover: {} },
    groupsRepo: { rateMultiplier: () => 1 },
    handleGeminiMessages: (req, res, opts) => geminiHandler(req, res, opts),
    handleGeminiPublic: (req, res, opts) => geminiHandler(req, res, opts),
  })

  // Delegated gemini-group /v1/messages call with failover (attempt_count === 2).
  const res = makeRes()
  const req = makeReq({
    url: '/v1/messages',
    groupType: 'gemini',
    headers: { 'x-claude-code-session-id': 'cc-sess-42' },
    body: {
      model: 'gemini-4-neon',
      max_tokens: 256,
      output_config: { effort: 'max' },
      messages: [{ role: 'user', content: 'hello via anthropic' }],
    },
  })
  await protocolHandler.handleProtocol(req, res, 'anthropic.messages', '/v1/messages')
  assert.equal(res.statusCode, 200)

  const row = store.queryNormal({ limit: 5 }).items[0]
  assert.equal(row.attempt_count, 2)
  assert.equal(row.upstream_status, 200)
  assert.equal(row.reasoning_effort, 'max')
  assert.equal(row.session_id, 'cc-sess-42')
  assert.equal(row.outbound_session_id, 'cc-sess-42')
  assert.equal(row.input_tokens, 50)
  assert.equal(row.cache_read_tokens, 150)
  assert.equal(row.output_tokens, 30)
  assert.ok(row.generation_ms != null && row.generation_ms > 0)

  const dbg = store.getDebug(row.request_id)
  assert.ok(dbg.inbound_body?.messages?.length === 1)
  assert.equal(dbg.inbound_summary?.messages_count, 1)
  assert.equal(dbg.outbound_body_source, 'gemini_api')
  assert.ok(dbg.outbound_body?.contents?.length === 1)
  assert.equal(dbg.outbound_headers_source, null)
  assert.equal(dbg.response?.status, 200)
  assert.match(dbg.response?.body || '', /delegated-ok!/)

  // Validation error records attempt_count === 0 and captures 400 debug response body.
  const badRes = makeRes()
  await geminiHandler(
    makeReq({
      url: '/v1beta/models/gemini-4-neon:generateContent',
      groupType: 'gemini',
      body: { contents: [] },
    }),
    badRes,
  )
  assert.equal(badRes.statusCode, 400)
  const badRow = store.queryNormal({ limit: 5 }).items.find((r) => r.status === 400)
  assert.equal(badRow.attempt_count, 0)
  assert.equal(badRow.upstream_status, null)
  const badDbg = store.getDebug(badRow.request_id)
  assert.equal(badDbg.response?.status, 400)
  assert.match(badDbg.response?.body || '', /contents must be a non-empty array/)
})

test('client cancel logs final_state=cancelled and error-class ignores gemini_inference_cancelled', async (t) => {
  const store = await tmpLogStore('normal')
  t.after(() => {
    store.db.close()
    fs.rmSync(store.dataDir, { recursive: true, force: true })
  })

  const scheduler = createGeminiScheduler({
    schedulerRuntime: createMockSchedulerRuntime(),
    callHost: async (op) => {
      if (op === 'list') {
        return {
          payload_state: 'installed',
          environments: [
            {
              id: 'env-cancel',
              proxy_id: 'px-1',
              auth_state: 'authorized',
              auth_method: 'api_key',
              models_discovered: true,
              models: ['gemini-4-neon'],
              capabilities: [...FULL_GEMINI_CAPABILITIES],
            },
          ],
        }
      }
      if (op === 'get') return { id: 'env-cancel', proxy_id: 'px-1', auth_method: 'api_key' }
      if (op === 'infer-cancel') return { cancelled: true }
      throw new Error(`unexpected op ${op}`)
    },
    callHostStream: async () => {
      const stream = new Readable({ read() {} })
      stream.statusCode = 200
      stream.headers = { 'content-type': 'text/event-stream' }
      return stream
    },
    resolveProxy: () => 'socks5h://192.0.2.10:1080',
  })

  const handler = createGeminiPublicHandler({
    json: jsonResponder,
    readBody: async () => ({}),
    scheduler,
    requestLog: store,
    groupsRepo: { rateMultiplier: () => 1 },
  })

  const req = makeReq({
    url: '/v1beta/models/gemini-4-neon:streamGenerateContent',
    groupType: 'gemini',
    body: { contents: [{ role: 'user', parts: [{ text: 'wait' }] }] },
  })
  const res = makeRes()
  const running = handler(req, res)
  await new Promise((r) => setTimeout(r, 25))
  req.emit('aborted')
  await running

  const row = store.queryNormal({ limit: 5 }).items[0]
  assert.equal(row.status, 499)
  assert.equal(row.final_state, 'cancelled')
  assert.equal(row.error_code, 'gemini_inference_cancelled')
  assert.equal(row.attempt_count, 1)
  assert.equal(isIgnoredClientCancel(row), true)
  assert.equal(isErrorRow(row), false)
})

test('summarizeBody extracts Gemini native contents, tools, thinkingConfig, maxOutputTokens, and systemInstruction', () => {
  const summary = summarizeBody({
    systemInstruction: { parts: [{ text: 'System rules' }] },
    contents: [
      { role: 'user', parts: [{ text: 'q1' }] },
      { role: 'model', parts: [{ text: 'a1' }] },
    ],
    tools: [
      {
        functionDeclarations: [{ name: 'fn_a' }, { name: 'fn_b' }],
      },
    ],
    generationConfig: {
      maxOutputTokens: 1024,
      thinkingConfig: { thinkingBudget: 4096 },
    },
  })
  assert.equal(summary.messages_count, 2)
  assert.deepEqual(summary.roles, ['user', 'model'])
  assert.equal(summary.tools_count, 1)
  assert.equal(summary.tool_functions_count, 2)
  assert.equal(summary.max_tokens, 1024)
  assert.equal(summary.has_thinking, true)
  assert.equal(summary.system_len, 'System rules'.length)
})

test('API-backend Gemini path records first_byte_ms, first_token_ms, generation_ms, cache, reasoning_effort, and outbound_body', async (t) => {
  const store = await tmpLogStore('debug')
  const sockPath =
    process.platform === 'win32'
      ? `\\\\.\\pipe\\kin-gem-api-rlog-${process.pid}-${Date.now()}`
      : path.join(store.dataDir, 'run', 'api-kernel.sock')
  if (process.platform !== 'win32') fs.mkdirSync(path.dirname(sockPath), { recursive: true })
  const prevSock = process.env.KIN_API_KERNEL_SOCK
  process.env.KIN_API_KERNEL_SOCK = sockPath

  const kernel = http.createServer((req, res) => {
    const chunks = []
    req.on('data', (c) => chunks.push(c))
    req.on('end', () => {
      res.writeHead(200, { 'content-type': 'text/event-stream; charset=utf-8', connection: 'close' })
      setTimeout(() => {
        res.write(
          `data: ${JSON.stringify({
            candidates: [{ content: { role: 'model', parts: [{ text: 'Thought', thought: true }] } }],
            usageMetadata: { promptTokenCount: 500, cachedContentTokenCount: 300 },
          })}\n\n`,
        )
      }, 15)
      setTimeout(() => {
        res.write(
          `data: ${JSON.stringify({
            candidates: [{ content: { role: 'model', parts: [{ text: 'API ok' }] }, finishReason: 'STOP' }],
            usageMetadata: {
              promptTokenCount: 500,
              cachedContentTokenCount: 300,
              candidatesTokenCount: 60,
              thoughtsTokenCount: 40,
              totalTokenCount: 600,
            },
          })}\n\n`,
        )
        res.end()
      }, 45)
    })
  })
  await new Promise((resolve, reject) => {
    kernel.once('error', reject)
    kernel.listen(sockPath, resolve)
  })

  t.after(async () => {
    if (prevSock === undefined) delete process.env.KIN_API_KERNEL_SOCK
    else process.env.KIN_API_KERNEL_SOCK = prevSock
    kernel.closeAllConnections?.()
    await new Promise((resolve) => kernel.close(resolve))
    store.db.close()
    fs.rmSync(store.dataDir, { recursive: true, force: true })
  })

  const protocolHandler = createHandleProtocol({
    json: jsonResponder,
    writeSSEHeaders(res) {
      res.writeHead(200, { 'Content-Type': 'text/event-stream; charset=utf-8' })
    },
    readBody: async (req) => req.body,
    requireAuth: () => true,
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 5000 },
      paths: { data: store.dataDir },
    },
    requestLog: store,
    stickyRouter: {},
    accountQuota: {},
    apiKeyStore: { acquire: () => ({ ok: true }), release() {} },
    schedulerRuntime: createMockSchedulerRuntime(),
    apiScheduler: {
      matchEndpoints: () => ({
        ok: true,
        endpoint: { id: 'ep-gem', kind: 'gemini', protocol: 'gemini', base_url: 'https://gemini.invalid' },
        requested_model: 'gemini-3-pro-high',
        upstream_model: 'gemini-3-pro',
        key: { id: 'key-upstream-1', api_key: 'secret-gem-key' },
      }),
      acquire: async () => ({
        ok: true,
        leaseId: 'lease-api-gem-1',
        endpoint: { id: 'ep-gem', kind: 'gemini', protocol: 'gemini', base_url: 'https://gemini.invalid' },
        requested_model: 'gemini-3-pro-high',
        upstream_model: 'gemini-3-pro',
        key: { id: 'key-upstream-1', api_key: 'secret-gem-key' },
      }),
      commitLease: async () => {},
      releaseLease: async () => {},
    },
    apiEndpointStore: {},
    stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
    routingConfig: { failover: {} },
    groupsRepo: { rateMultiplier: () => 1 },
  })

  const req = makeReq({
    url: '/v1beta/models/gemini-3-pro-high:generateContent',
    groupType: 'gemini',
    body: {
      contents: [{ role: 'user', parts: [{ text: 'hello api gemini' }] }],
      generationConfig: { thinkingConfig: { thinkingBudget: 8192, includeThoughts: true } },
    },
  })
  req.apiKeyRecord = { id: 'key-api-1', user_id: null, group_id: 1, group_type: 'gemini', category: 'api' }
  const res = makeRes()

  await protocolHandler.handleProtocol(req, res, 'google.gemini', '/v1beta/models/gemini-3-pro-high:generateContent', {
    routeModel: 'gemini-3-pro-high',
    routeStream: false,
  })

  assert.equal(res.statusCode, 200)
  const row = store.queryNormal({ limit: 5 }).items[0]
  assert.equal(row.input_tokens, 200)
  assert.equal(row.cache_read_tokens, 300)
  assert.equal(row.output_tokens, 100)
  assert.equal(row.reasoning_effort, 'medium')
  assert.equal(row.stop_reason, 'stop')
  assert.ok(row.first_byte_ms != null && row.first_byte_ms >= 0)
  assert.ok(row.first_token_ms != null && row.first_token_ms >= row.first_byte_ms)
  assert.ok(row.generation_ms != null && row.generation_ms > 0)

  const dbg = store.getDebug(row.request_id)
  assert.equal(dbg.outbound_body_source, 'gemini_api')
  assert.ok(dbg.outbound_body?.contents?.length === 1)
  assert.equal(dbg.outbound_headers_source, null)
  assert.equal(dbg.response?.status, 200)
  assert.match(dbg.response?.body || '', /API ok/)
})

test('Gemini multi-attempt failover and all-429 errors populate hop_meta.attempts in debug logs', async (t) => {
  const store = await tmpLogStore('debug')
  t.after(() => {
    store.db.close()
    fs.rmSync(store.dataDir, { recursive: true, force: true })
  })

  const envs = [
    {
      id: 'env-hop-a',
      proxy_id: 'px-1',
      auth_state: 'authorized',
      auth_method: 'oauth',
      models_discovered: true,
      models: ['gemini-4-neon-high'],
      capabilities: [...FULL_GEMINI_CAPABILITIES],
    },
    {
      id: 'env-hop-b',
      proxy_id: 'px-2',
      auth_state: 'authorized',
      auth_method: 'oauth',
      models_discovered: true,
      models: ['gemini-4-neon-high'],
      capabilities: [...FULL_GEMINI_CAPABILITIES],
    },
  ]

  const scheduler = createGeminiScheduler({
    schedulerRuntime: createMockSchedulerRuntime(),
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      throw new Error(`unexpected op ${op}`)
    },
    callHostStream: async () =>
      delayedSseResponse([JSON.stringify({ code: 'gemini_quota_exhausted', message: '429' })], {
        statusCode: 429,
        contentType: 'application/json',
      }),
    resolveProxy: () => 'socks5h://192.0.2.10:1080',
  })

  const handler = createGeminiPublicHandler({
    json: jsonResponder,
    readBody: async () => ({}),
    scheduler,
    requestLog: store,
    groupsRepo: { rateMultiplier: () => 1 },
  })

  const res = makeRes()
  await handler(
    makeReq({
      url: '/v1beta/models/gemini-4-neon-high:generateContent',
      groupType: 'gemini',
      body: { contents: [{ role: 'user', parts: [{ text: 'all 429 test' }] }] },
    }),
    res,
  )
  assert.equal(res.statusCode, 429)
  const row = store.queryNormal({ limit: 5 }).items[0]
  assert.equal(row.attempt_count, 1)
  const dbg = store.getDebug(row.request_id)
  assert.equal(dbg.hop_meta?.via, 'craggemini')
  assert.equal(dbg.hop_meta?.attempts?.length, 1)
  assert.deepEqual(
    dbg.hop_meta.attempts.map((a) => a.account_id),
    ['env-hop-a'],
  )
  assert.deepEqual(
    dbg.hop_meta.attempts.map((a) => a.action),
    ['stop'],
  )
})

test('Gemini OAuth preserves upstream-reported modelVersion in logs, model_mismatch, and non-streaming responses (#1728)', async (t) => {
  const store = await tmpLogStore('normal')
  t.after(() => {
    store.db.close()
    fs.rmSync(store.dataDir, { recursive: true, force: true })
  })

  const dispatched = []
  let script = []
  const scheduler = createGeminiScheduler({
    schedulerRuntime: createMockSchedulerRuntime(),
    callHost: async (op) => {
      if (op === 'list') {
        return {
          payload_state: 'installed',
          environments: [
            {
              id: 'env-h2n',
              proxy_id: 'px-1',
              auth_state: 'authorized',
              auth_method: 'oauth',
              models_discovered: true,
              models: ['gemini-4-hydrogen-high', 'gemini-4-neon-high'],
              capabilities: [...FULL_GEMINI_CAPABILITIES],
            },
          ],
        }
      }
      if (op === 'get') return { id: 'env-h2n', proxy_id: 'px-1', auth_method: 'oauth' }
      throw new Error(`unexpected op ${op}`)
    },
    callHostStream: async (_op, payload) => {
      dispatched.push(payload.model)
      return delayedSseResponse(script)
    },
    resolveProxy: () => 'socks5h://192.0.2.10:1080',
  })

  const handler = createGeminiPublicHandler({
    json: jsonResponder,
    readBody: async () => ({}),
    scheduler,
    requestLog: store,
    groupsRepo: { rateMultiplier: () => 1 },
    apiKeyStore: { users: { getById: () => ({ id: 9, role: 'admin' }) } },
  })

  // 1. Streaming request for Hydrogen where upstream self-reports Neon.
  script = [
    `data: ${JSON.stringify({
      candidates: [{ content: { role: 'model', parts: [{ text: 'hello' }] }, finishReason: 'STOP' }],
      modelVersion: 'gemini-4-neon',
      usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 },
    })}\n\n`,
  ]
  const resStream = makeRes()
  await handler(
    makeReq({
      url: '/v1beta/models/gemini-4-hydrogen-high:streamGenerateContent?alt=sse',
      body: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
    }),
    resStream,
  )
  assert.equal(resStream.statusCode, 200)
  const sseFrames = resStream
    .bodyText()
    .split('\n\n')
    .filter((b) => b.startsWith('data:'))
    .map((b) => JSON.parse(b.slice(5).trim()))
  assert.ok(sseFrames.length >= 1)
  assert.ok(sseFrames.every((f) => f.modelVersion === 'gemini-4-neon'))

  // 2. Non-streaming request for Hydrogen where upstream self-reports Neon.
  const resJson = makeRes()
  await handler(
    makeReq({
      url: '/v1beta/models/gemini-4-hydrogen-high:generateContent',
      body: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
    }),
    resJson,
  )
  assert.equal(resJson.statusCode, 200)
  assert.equal(resJson.jsonBody().modelVersion, 'gemini-4-neon')

  // 3. Late modelVersion arriving only on a subsequent SSE chunk.
  script = [
    `data: ${JSON.stringify({
      candidates: [{ content: { role: 'model', parts: [{ text: 'part1' }] } }],
    })}\n\n`,
    `data: ${JSON.stringify({
      candidates: [{ content: { role: 'model', parts: [{ text: 'part2' }] }, finishReason: 'STOP' }],
      modelVersion: 'gemini-4-neon',
    })}\n\n`,
  ]
  const resLate = makeRes()
  await handler(
    makeReq({
      url: '/v1beta/models/gemini-4-hydrogen-high:streamGenerateContent?alt=sse',
      body: { contents: [{ role: 'user', parts: [{ text: 'late' }] }] },
    }),
    resLate,
  )
  assert.equal(resLate.statusCode, 200)
  const lateFrames = resLate
    .bodyText()
    .split('\n\n')
    .filter((b) => b.startsWith('data:'))
    .map((b) => JSON.parse(b.slice(5).trim()))
  assert.equal(lateFrames.at(-1).modelVersion, 'gemini-4-neon')

  // 4. Control: upstream omits modelVersion -> falls back to dispatched model, no mismatch.
  script = [
    `data: ${JSON.stringify({
      candidates: [{ content: { role: 'model', parts: [{ text: 'plain' }] }, finishReason: 'STOP' }],
    })}\n\n`,
  ]
  const resControl = makeRes()
  await handler(
    makeReq({
      url: '/v1beta/models/gemini-4-hydrogen-high:generateContent',
      body: { contents: [{ role: 'user', parts: [{ text: 'control' }] }] },
    }),
    resControl,
  )
  assert.equal(resControl.statusCode, 200)
  assert.equal(resControl.jsonBody().modelVersion, 'gemini-4-hydrogen')

  assert.deepEqual(dispatched, [
    'gemini-4-hydrogen-high',
    'gemini-4-hydrogen-high',
    'gemini-4-hydrogen-high',
    'gemini-4-hydrogen-high',
  ])

  const rows = store.db
    .prepare(
      'SELECT path, model, requested_model, upstream_model, model_mismatch, reasoning_effort FROM usage_logs ORDER BY created_at ASC, ctid ASC',
    )
    .all()
  assert.equal(rows.length, 4)

  // Streaming, non-streaming, and late-chunk mismatch all record Neon + model_mismatch = 1, while preserving effort from dispatched Hydrogen-high.
  for (const row of rows.slice(0, 3)) {
    assert.equal(row.model, 'gemini-4-hydrogen')
    assert.equal(row.requested_model, 'gemini-4-hydrogen-high')
    assert.equal(row.upstream_model, 'gemini-4-neon')
    assert.equal(row.model_mismatch, 1)
    assert.equal(row.reasoning_effort, 'high')
  }
  assert.equal(rows[3].model, 'gemini-4-hydrogen')
  assert.equal(rows[3].requested_model, 'gemini-4-hydrogen-high')
  assert.equal(rows[3].upstream_model, 'gemini-4-hydrogen-high')
  assert.equal(rows[3].model_mismatch, 0)
})

test('Gemini thinking-suffix request with bare upstream modelVersion does not flag model_mismatch', async (t) => {
  const store = await tmpLogStore('normal')
  t.after(() => {
    store.db.close()
    fs.rmSync(store.dataDir, { recursive: true, force: true })
  })

  let script = []
  const scheduler = createGeminiScheduler({
    schedulerRuntime: createMockSchedulerRuntime(),
    callHost: async (op) => {
      if (op === 'list') {
        return {
          payload_state: 'installed',
          environments: [
            {
              id: 'env-neon',
              proxy_id: 'px-1',
              auth_state: 'authorized',
              auth_method: 'oauth',
              models_discovered: true,
              models: ['gemini-4-neon-high', 'gemini-4-neon-medium', 'gemini-4-neon'],
              capabilities: [...FULL_GEMINI_CAPABILITIES],
            },
          ],
        }
      }
      if (op === 'get') return { id: 'env-neon', proxy_id: 'px-1', auth_method: 'oauth' }
      throw new Error(`unexpected op ${op}`)
    },
    callHostStream: async () => delayedSseResponse(script),
    resolveProxy: () => 'socks5h://192.0.2.10:1080',
  })

  const handler = createGeminiPublicHandler({
    json: jsonResponder,
    readBody: async () => ({}),
    scheduler,
    requestLog: store,
    groupsRepo: { rateMultiplier: () => 1 },
    apiKeyStore: { users: { getById: () => ({ id: 9, role: 'admin' }) } },
  })

  // 1. Requested `gemini-4-neon-high`, upstream echoes bare `gemini-4-neon` -> same model, no mismatch.
  script = [
    `data: ${JSON.stringify({
      candidates: [{ content: { role: 'model', parts: [{ text: 'ok' }] }, finishReason: 'STOP' }],
      modelVersion: 'gemini-4-neon',
      usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, thoughtsTokenCount: 20, totalTokenCount: 35 },
    })}\n\n`,
  ]
  const resBare = makeRes()
  await handler(
    makeReq({
      url: '/v1beta/models/gemini-4-neon-high:streamGenerateContent?alt=sse',
      body: {
        contents: [{ role: 'user', parts: [{ text: 'hi' }] }],
        generationConfig: { thinkingConfig: { includeThoughts: true, thinkingLevel: 'high' } },
      },
    }),
    resBare,
  )
  assert.equal(resBare.statusCode, 200)

  // 2. Requested `gemini-4-neon-high`, upstream explicitly reports lower tier `gemini-4-neon-low` -> real mismatch.
  script = [
    `data: ${JSON.stringify({
      candidates: [{ content: { role: 'model', parts: [{ text: 'downgraded' }] }, finishReason: 'STOP' }],
      modelVersion: 'gemini-4-neon-low',
      usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 },
    })}\n\n`,
  ]
  const resDowngrade = makeRes()
  await handler(
    makeReq({
      url: '/v1beta/models/gemini-4-neon-high:streamGenerateContent?alt=sse',
      body: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
    }),
    resDowngrade,
  )
  assert.equal(resDowngrade.statusCode, 200)

  const rows = store.db
    .prepare(
      'SELECT requested_model, upstream_model, model_mismatch, reasoning_effort FROM usage_logs ORDER BY created_at ASC, ctid ASC',
    )
    .all()
  assert.equal(rows.length, 2)
  assert.equal(rows[0].requested_model, 'gemini-4-neon-high')
  assert.equal(rows[0].upstream_model, 'gemini-4-neon')
  assert.equal(rows[0].model_mismatch, 0)
  assert.equal(rows[0].reasoning_effort, 'high')
  assert.equal(rows[1].requested_model, 'gemini-4-neon-high')
  assert.equal(rows[1].upstream_model, 'gemini-4-neon-low')
  assert.equal(rows[1].model_mismatch, 1)
})

test('Gemini OAuth writes callback conversation_id to outbound_session_id, leaves session_id NULL without an inbound session, and groups activeSessions by conversation_id', async (t) => {
  const store = await tmpLogStore('debug')
  t.after(() => {
    store.db.close()
    fs.rmSync(store.dataDir, { recursive: true, force: true })
  })

  let callIdx = 0
  const callbackConvIds = ['gc_111111111111111111111111', 'gc_222222222222222222222222']
  const scheduler = createGeminiScheduler({
    schedulerRuntime: createMockSchedulerRuntime(),
    callHost: async (op) => {
      if (op === 'list') {
        return {
          payload_state: 'installed',
          environments: [
            {
              id: 'env-conv-1',
              proxy_id: 'px-1',
              auth_state: 'authorized',
              auth_method: 'oauth',
              models_discovered: true,
              models: ['gemini-4-neon-xhigh'],
              capabilities: [...FULL_GEMINI_CAPABILITIES],
            },
          ],
        }
      }
      if (op === 'get') return { id: 'env-conv-1', proxy_id: 'px-1', auth_method: 'oauth' }
      throw new Error(`unexpected op ${op}`)
    },
    callHostStream: async () => {
      const convId = callbackConvIds[callIdx++] || callbackConvIds[0]
      return delayedSseResponse([
        `data: ${JSON.stringify({
          candidates: [{ content: { role: 'model', parts: [{ text: 'ok' }] }, finishReason: 'STOP' }],
          modelVersion: 'gemini-4-neon',
          usageMetadata: { promptTokenCount: 100, candidatesTokenCount: 20, totalTokenCount: 120 },
          craggeminiMeta: { conversation_id: convId },
        })}\n\n`,
      ])
    },
    resolveProxy: () => 'socks5h://192.0.2.10:1080',
  })

  const handler = createGeminiPublicHandler({
    json: jsonResponder,
    readBody: async () => ({}),
    scheduler,
    requestLog: store,
    groupsRepo: { rateMultiplier: () => 1 },
  })

  // Two distinct conversations without inbound session/conversation IDs.
  for (const prompt of ['first conversation prompt', 'second conversation prompt']) {
    const res = makeRes()
    await handler(
      makeReq({
        url: '/v1beta/models/gemini-4-neon-xhigh:streamGenerateContent?alt=sse',
        body: { contents: [{ role: 'user', parts: [{ text: prompt }] }] },
      }),
      res,
    )
    assert.equal(res.statusCode, 200)
  }

  const rows = store.db
    .prepare(
      'SELECT request_id, session_id, scheduler_session_id, outbound_session_id FROM usage_logs ORDER BY created_at ASC, ctid ASC',
    )
    .all()
  assert.equal(rows.length, 2)
  assert.notEqual(rows[0].scheduler_session_id, rows[1].scheduler_session_id)
  assert.equal(rows[0].session_id, null)
  assert.equal(rows[0].outbound_session_id, 'gc_111111111111111111111111')
  assert.equal(rows[1].session_id, null)
  assert.equal(rows[1].outbound_session_id, 'gc_222222222222222222222222')

  const view = new UsageLogsView(store.db)
  const listed = view.listBatch({ limit: 10 }).logs
  assert.equal(listed.length, 2)
  assert.equal(listed[0].sessionId, 'gc_222222222222222222222222')
  assert.equal(listed[0].clientSessionId, null)
  assert.equal(listed[1].sessionId, 'gc_111111111111111111111111')
  assert.equal(listed[1].clientSessionId, null)

  // Distinct third-party conversations must NOT collapse into a single "第三方" session bucket.
  const active = view.activeSessions({ minutes: 10 })
  assert.equal(active.total, 2)
  assert.deepEqual(active.sessions.map((s) => s.sessionId).sort(), [
    'gc_111111111111111111111111',
    'gc_222222222222222222222222',
  ])
  assert.equal(view.overview({ tz: 'UTC' }).activeSessions, 2)
})

test('a Gemini conversation keeps its scheduler_session_id across an account switch, and when every account is out', async (t) => {
  const store = await tmpLogStore('debug')
  t.after(() => {
    store.db.close()
    fs.rmSync(store.dataDir, { recursive: true, force: true })
  })
  let live = ['env-a']
  const environments = () =>
    live.map((id) => ({
      id,
      proxy_id: `px-${id}`,
      auth_state: 'authorized',
      auth_method: 'oauth',
      models_discovered: true,
      models: ['gemini-4-neon-xhigh'],
      capabilities: [...FULL_GEMINI_CAPABILITIES],
    }))
  let call = 0
  const scheduler = createGeminiScheduler({
    schedulerRuntime: createMockSchedulerRuntime(),
    callHost: async (op, params) => {
      if (op === 'list') return { payload_state: 'installed', environments: environments() }
      if (op === 'get') return { id: params?.id || live[0], proxy_id: 'px-1', auth_method: 'oauth' }
      throw new Error(`unexpected op ${op}`)
    },
    callHostStream: async () =>
      delayedSseResponse([
        `data: ${JSON.stringify({
          candidates: [{ content: { role: 'model', parts: [{ text: 'ok' }] }, finishReason: 'STOP' }],
          modelVersion: 'gemini-4-neon',
          usageMetadata: { promptTokenCount: 100, candidatesTokenCount: 20, totalTokenCount: 120 },
          craggeminiMeta: { conversation_id: `gc_${String(++call).repeat(24)}` },
        })}\n\n`,
      ]),
    resolveProxy: () => 'socks5h://192.0.2.10:1080',
  })
  const handler = createGeminiPublicHandler({
    json: jsonResponder,
    readBody: async () => ({}),
    scheduler,
    requestLog: store,
    groupsRepo: { rateMultiplier: () => 1 },
  })
  const contents = []
  for (const turn of [['env-a'], ['env-b'], []]) {
    live = turn
    contents.push({
      role: 'user',
      parts: [{ text: `turn ${contents.length} ${'of a long conversation '.repeat(20)}` }],
    })
    await handler(
      makeReq({
        url: '/v1beta/models/gemini-4-neon-xhigh:streamGenerateContent?alt=sse',
        body: { contents: [...contents] },
      }),
      makeRes(),
    )
    contents.push({ role: 'model', parts: [{ text: 'ok' }] })
  }
  const rows = store.db
    .prepare(
      'SELECT vm_id, status, session_id, scheduler_session_id, outbound_session_id FROM usage_logs ORDER BY created_at ASC, ctid ASC',
    )
    .all()
  assert.equal(rows.length, 3)
  assert.deepEqual(
    rows.slice(0, 2).map((r) => [r.vm_id, r.outbound_session_id]),
    [
      ['gemini:env-a', `gc_${'1'.repeat(24)}`],
      ['gemini:env-b', `gc_${'2'.repeat(24)}`],
    ],
  )
  assert.ok(rows[2].status >= 400, `no account left: ${rows[2].status}`)
  assert.ok(rows[0].scheduler_session_id)
  assert.ok(rows.every((r) => r.session_id === null && r.scheduler_session_id === rows[0].scheduler_session_id))
})

test('Gemini zero-token local MCP tool-drain continuations aggregate into parent token turn and do not create 0/0 rows', async (t) => {
  const store = await tmpLogStore('debug')
  const { RequestAttemptsRepo } = await import('../../src/lib/db/repos/request-attempts-repo.mjs')
  const attemptsRepo = new RequestAttemptsRepo(store.db)
  t.after(() => {
    store.db.close()
    fs.rmSync(store.dataDir, { recursive: true, force: true })
  })

  const convId = 'gc_abcdef0123456789abcdef01'
  let turnNo = 0
  const scheduler = createGeminiScheduler({
    attemptsRepo,
    schedulerRuntime: createMockSchedulerRuntime(),
    callHost: async (op) => {
      if (op === 'list') {
        return {
          payload_state: 'installed',
          environments: [
            {
              id: 'env-drain-1',
              proxy_id: 'px-1',
              auth_state: 'authorized',
              auth_method: 'oauth',
              models_discovered: true,
              models: ['gemini-4-neon-xhigh'],
              capabilities: [...FULL_GEMINI_CAPABILITIES],
            },
          ],
        }
      }
      if (op === 'get') return { id: 'env-drain-1', proxy_id: 'px-1', auth_method: 'oauth' }
      throw new Error(`unexpected op ${op}`)
    },
    callHostStream: async () => {
      turnNo += 1
      if (turnNo === 1) {
        // Real upstream inference returning tool call #1 + usage + awaiting_tool_results.
        return delayedSseResponse([
          {
            delayMs: 10,
            data: `data: ${JSON.stringify({
              candidates: [{ content: { role: 'model', parts: [{ text: 'planning', thought: true }] } }],
              modelVersion: 'gemini-4-neon',
              responseId: 'real-resp-1',
            })}\n\n`,
          },
          {
            delayMs: 10,
            data: `data: ${JSON.stringify({
              candidates: [
                {
                  content: {
                    role: 'model',
                    parts: [{ functionCall: { id: 'call_1', name: 'Bash', args: { command: 'pwd' } } }],
                  },
                  finishReason: 'STOP',
                },
              ],
              modelVersion: 'gemini-4-neon',
              responseId: 'real-resp-1',
              usageMetadata: { promptTokenCount: 5000, candidatesTokenCount: 300, totalTokenCount: 5300 },
              craggeminiMeta: { conversation_id: convId, awaiting_tool_results: true },
            })}\n\n`,
          },
        ])
      }
      if (turnNo === 2) {
        // Local MCP tool drain #2: no modelVersion, no usageMetadata, awaiting_tool_results=true.
        return delayedSseResponse([
          {
            delayMs: 25,
            data: `data: ${JSON.stringify({
              candidates: [
                {
                  content: {
                    role: 'model',
                    parts: [{ functionCall: { id: 'call_2', name: 'Read', args: { file_path: 'VERSION' } } }],
                  },
                  finishReason: 'STOP',
                },
              ],
              craggeminiMeta: { conversation_id: convId, awaiting_tool_results: true },
            })}\n\n`,
          },
        ])
      }
      if (turnNo === 3) {
        // Local MCP tool drain #3: chained off call_2, still zero tokens -> must fold into turn #1!
        return delayedSseResponse([
          {
            delayMs: 25,
            data: `data: ${JSON.stringify({
              candidates: [
                {
                  content: {
                    role: 'model',
                    parts: [{ functionCall: { id: 'call_3', name: 'Write', args: { file_path: 'a.txt' } } }],
                  },
                  finishReason: 'STOP',
                },
              ],
              craggeminiMeta: { conversation_id: convId, awaiting_tool_results: true },
            })}\n\n`,
          },
        ])
      }
      // Turn #4: real upstream inference after all 3 tool results are supplied.
      return delayedSseResponse([
        {
          delayMs: 10,
          data: `data: ${JSON.stringify({
            candidates: [{ content: { role: 'model', parts: [{ text: 'All done.' }] }, finishReason: 'STOP' }],
            modelVersion: 'gemini-4-neon',
            responseId: 'real-resp-2',
            usageMetadata: {
              promptTokenCount: 5500,
              cachedContentTokenCount: 5000,
              candidatesTokenCount: 120,
              totalTokenCount: 5620,
            },
            craggeminiMeta: { conversation_id: convId },
          })}\n\n`,
        },
      ])
    },
    resolveProxy: () => 'socks5h://192.0.2.10:1080',
  })

  const handler = createGeminiPublicHandler({
    json: jsonResponder,
    readBody: async () => ({}),
    scheduler,
    requestLog: store,
    groupsRepo: { rateMultiplier: () => 1 },
  })

  const toolDecl = [{ functionDeclarations: [{ name: 'Bash' }, { name: 'Read' }, { name: 'Write' }] }]
  const baseContents = [{ role: 'user', parts: [{ text: 'run checks' }] }]

  // Turn 1: real inference -> tool #1
  const res1 = makeRes()
  await handler(
    makeReq({
      url: '/v1beta/models/gemini-4-neon-xhigh:streamGenerateContent?alt=sse',
      body: { contents: baseContents, tools: toolDecl },
    }),
    res1,
  )
  assert.equal(res1.statusCode, 200)
  const parentRowBefore = store.db.prepare('SELECT request_id, duration_ms FROM usage_logs').get()
  assert.ok(parentRowBefore?.request_id)

  // Turn 2: return call_1 result -> local drain emits call_2 (0 tokens)
  const res2 = makeRes()
  await handler(
    makeReq({
      url: '/v1beta/models/gemini-4-neon-xhigh:streamGenerateContent?alt=sse',
      body: {
        tools: toolDecl,
        contents: [
          ...baseContents,
          { role: 'model', parts: [{ functionCall: { id: 'call_1', name: 'Bash', args: { command: 'pwd' } } }] },
          { role: 'user', parts: [{ functionResponse: { id: 'call_1', name: 'Bash', response: { output: '/tmp' } } }] },
        ],
      },
    }),
    res2,
  )
  assert.equal(res2.statusCode, 200)

  // Turn 3: return call_2 result -> local drain emits call_3 (0 tokens)
  const res3 = makeRes()
  await handler(
    makeReq({
      url: '/v1beta/models/gemini-4-neon-xhigh:streamGenerateContent?alt=sse',
      body: {
        tools: toolDecl,
        contents: [
          ...baseContents,
          { role: 'model', parts: [{ functionCall: { id: 'call_2', name: 'Read', args: { file_path: 'VERSION' } } }] },
          {
            role: 'user',
            parts: [{ functionResponse: { id: 'call_2', name: 'Read', response: { output: '1.4.223' } } }],
          },
        ],
      },
    }),
    res3,
  )
  assert.equal(res3.statusCode, 200)

  // Turn 4: return call_3 result -> real upstream inference finishes
  const res4 = makeRes()
  await handler(
    makeReq({
      url: '/v1beta/models/gemini-4-neon-xhigh:streamGenerateContent?alt=sse',
      body: {
        tools: toolDecl,
        contents: [
          ...baseContents,
          { role: 'model', parts: [{ functionCall: { id: 'call_3', name: 'Write', args: { file_path: 'a.txt' } } }] },
          { role: 'user', parts: [{ functionResponse: { id: 'call_3', name: 'Write', response: { ok: true } } }] },
        ],
      },
    }),
    res4,
  )
  assert.equal(res4.statusCode, 200)

  // Only the 2 real token-bearing turns exist in usage_logs; zero 0/0 rows!
  const rows = store.db
    .prepare(
      'SELECT request_id, input_tokens, output_tokens, cache_read_tokens, duration_ms, session_id, outbound_session_id FROM usage_logs ORDER BY created_at ASC, ctid ASC',
    )
    .all()
  assert.equal(rows.length, 2)
  assert.equal(rows[0].request_id, parentRowBefore.request_id)
  assert.equal(rows[0].input_tokens, 5000)
  assert.equal(rows[0].output_tokens, 300)
  assert.equal(rows[0].session_id, null)
  assert.equal(rows[0].outbound_session_id, convId)
  assert.ok(rows[0].duration_ms > parentRowBefore.duration_ms, 'parent duration_ms includes drained continuations')
  assert.equal(rows[1].input_tokens, 500)
  assert.equal(rows[1].cache_read_tokens, 5000)
  assert.equal(rows[1].output_tokens, 120)
  assert.equal(rows[1].session_id, null)
  assert.equal(rows[1].outbound_session_id, convId)

  // Parent debug record tracks both drained continuations in hop_meta.tool_continuations.
  const parentDbg = store.getDebug(rows[0].request_id)
  assert.equal(parentDbg.hop_meta?.tool_continuations?.length, 2)
  assert.deepEqual(
    parentDbg.hop_meta.tool_continuations.map((c) => c.tools),
    [['Read'], ['Write']],
  )

  // No orphan request_attempts rows remain for the 2 drained continuations.
  const attemptRows = store.db.prepare('SELECT request_id FROM request_attempts').all()
  assert.equal(attemptRows.length, 2)
  assert.deepEqual(attemptRows.map((a) => a.request_id).sort(), rows.map((r) => r.request_id).sort())
})

test('body reader errors are classified as body_too_large (413) or invalid_json (400) before any dispatch', async () => {
  const logs = []
  const handler = createGeminiPublicHandler({
    // Inject a tiny cap so the case does not depend on the route's own body limit.
    readBody: (req) => readBody(req, 8),
    scheduler: {
      catalog: () => assert.fail('must not discover accounts'),
      stream: () => assert.fail('must not dispatch'),
    },
    json: (res, status, body) => Object.assign(res, { statusCode: status, body }),
    requestLog: {
      start: () => ({ request_id: 'body-error-test' }),
      finish: (_context, row) => logs.push(row),
    },
  })
  for (const [raw, status, code] of [
    [Buffer.from('{"too":"big"}'), 413, 'body_too_large'],
    [Buffer.from('{'), 400, 'invalid_json'],
  ]) {
    const req = Object.assign(Readable.from([raw]), {
      method: 'POST',
      url: '/v1/responses',
      headers: {},
      apiKeyKind: 'managed',
      apiKeyRecord: { id: 'test', group_type: 'gemini' },
    })
    const res = { setHeader() {} }
    await handler(req, res)
    assert.equal(res.statusCode, status)
    assert.equal(res.body.error.code, code)
    assert.equal(logs.at(-1).error_code, code)
    assert.equal(logs.at(-1).attempt_count, 0)
  }
})

// #2323: a trailing all-zero usageMetadata (the synthetic terminal frame of a tool turn)
// carries no information and must not erase usage already reported by an earlier frame.
for (const [label, frames, expected] of [
  ['usage in the functionCall frame, all-zero terminal frame', ['call-with-usage', 'zero-terminal'], [5000, 300]],
  ['only an all-zero terminal frame stays zero', ['call-no-usage', 'zero-terminal'], [0, 0]],
]) {
  test(`Gemini trailing all-zero usageMetadata does not erase earlier usage: ${label}`, async (t) => {
    const store = await tmpLogStore('debug')
    t.after(() => {
      store.db.close()
      fs.rmSync(store.dataDir, { recursive: true, force: true })
    })
    const meta = { conversation_id: 'gc_abcdef0123456789abcdef01', awaiting_tool_results: true }
    const call = {
      candidates: [
        {
          content: { role: 'model', parts: [{ functionCall: { id: 'c1', name: 'Bash', args: { command: 'pwd' } } }] },
          index: 0,
        },
      ],
      modelVersion: 'gemini-4-neon',
      responseId: 'r1',
      craggeminiMeta: meta,
    }
    const frameByName = {
      'call-with-usage': {
        ...call,
        usageMetadata: { promptTokenCount: 5000, candidatesTokenCount: 300, totalTokenCount: 5300 },
      },
      'call-no-usage': call,
      'zero-terminal': {
        candidates: [{ content: { role: 'model', parts: [] }, index: 0, finishReason: 'STOP' }],
        modelVersion: 'gemini-4-neon',
        responseId: 'r1',
        usageMetadata: { promptTokenCount: 0, candidatesTokenCount: 0, totalTokenCount: 0 },
        craggeminiMeta: meta,
      },
    }
    const scheduler = createGeminiScheduler({
      schedulerRuntime: createMockSchedulerRuntime(),
      callHost: async (op) => {
        if (op === 'list')
          return {
            payload_state: 'installed',
            environments: [
              {
                id: 'env-zero-1',
                proxy_id: 'px-1',
                auth_state: 'authorized',
                auth_method: 'oauth',
                models_discovered: true,
                models: ['gemini-4-neon-xhigh'],
                capabilities: [...FULL_GEMINI_CAPABILITIES],
              },
            ],
          }
        if (op === 'get') return { id: 'env-zero-1', proxy_id: 'px-1', auth_method: 'oauth' }
        throw new Error(`unexpected op ${op}`)
      },
      callHostStream: async () =>
        delayedSseResponse(
          frames.map((name) => ({ delayMs: 5, data: `data: ${JSON.stringify(frameByName[name])}\n\n` })),
        ),
      resolveProxy: () => 'socks5h://192.0.2.10:1080',
    })
    const handler = createGeminiPublicHandler({
      json: jsonResponder,
      readBody: async () => ({}),
      scheduler,
      requestLog: store,
      groupsRepo: { rateMultiplier: () => 1 },
    })
    const res = makeRes()
    await handler(
      makeReq({
        url: '/v1beta/models/gemini-4-neon-xhigh:streamGenerateContent?alt=sse',
        body: {
          contents: [{ role: 'user', parts: [{ text: 'run checks' }] }],
          tools: [{ functionDeclarations: [{ name: 'Bash' }] }],
        },
      }),
      res,
    )
    assert.equal(res.statusCode, 200)
    const rows = store.db.prepare('SELECT input_tokens, output_tokens FROM usage_logs').all()
    assert.equal(rows.length, 1)
    assert.deepEqual([rows[0].input_tokens, rows[0].output_tokens], expected)
    const sent = res
      .bodyText()
      .split('\n')
      .filter((line) => line.startsWith('data:'))
      .map((line) => JSON.parse(line.slice(5)).usageMetadata)
      .filter(Boolean)
    assert.equal(sent.at(-1).promptTokenCount, expected[0])
    assert.equal(sent.at(-1).candidatesTokenCount, expected[1])
  })
}

// #2323: all 4 native passthrough wire protocols must merge usage monotonically so a trailing
// all-zero frame never erases earlier positive token counts in usage_logs.
for (const spec of [
  {
    protocol: 'gemini',
    url: '/v1beta/models/gemini-4-neon-xhigh:streamGenerateContent?alt=sse',
    body: {
      contents: [{ role: 'user', parts: [{ text: 'run checks' }] }],
      tools: [{ functionDeclarations: [{ name: 'Bash' }] }],
    },
    positiveFrames: [
      `data: ${JSON.stringify({
        candidates: [
          {
            content: { role: 'model', parts: [{ functionCall: { id: 'c1', name: 'Bash', args: { command: 'pwd' } } }] },
            index: 0,
          },
        ],
        modelVersion: 'gemini-4-neon',
        responseId: 'r_gem_1',
        usageMetadata: {
          promptTokenCount: 5000,
          cachedContentTokenCount: 1000,
          candidatesTokenCount: 250,
          thoughtsTokenCount: 50,
          totalTokenCount: 5300,
        },
      })}\n\n`,
      `data: ${JSON.stringify({
        candidates: [{ content: { role: 'model', parts: [] }, index: 0, finishReason: 'STOP' }],
        modelVersion: 'gemini-4-neon',
        responseId: 'r_gem_1',
        usageMetadata: {
          promptTokenCount: 0,
          cachedContentTokenCount: 0,
          candidatesTokenCount: 0,
          thoughtsTokenCount: 0,
          totalTokenCount: 0,
        },
      })}\n\n`,
    ],
    zeroOnlyFrames: [
      `data: ${JSON.stringify({
        candidates: [{ content: { role: 'model', parts: [{ text: 'ok' }] }, index: 0, finishReason: 'STOP' }],
        modelVersion: 'gemini-4-neon',
        responseId: 'r_gem_0',
        usageMetadata: { promptTokenCount: 0, candidatesTokenCount: 0, totalTokenCount: 0 },
      })}\n\n`,
    ],
  },
  {
    protocol: 'openai-responses',
    url: '/v1/responses',
    body: { model: 'gemini-4-neon-xhigh', stream: true, input: 'run checks' },
    positiveFrames: [
      `event: response.created\ndata: ${JSON.stringify({
        type: 'response.created',
        response: { id: 'resp_pt_1', model: 'gemini-4-neon-xhigh', status: 'in_progress' },
      })}\n\n`,
      `event: response.output_text.delta\ndata: ${JSON.stringify({
        type: 'response.output_text.delta',
        output_index: 0,
        delta: 'done',
      })}\n\n`,
      `event: kin_provider_result\ndata: ${JSON.stringify({
        model: 'gemini-4-neon',
        usage: { input_tokens: 4000, cache_read_input_tokens: 1000, output_tokens: 300, thinking_tokens: 50 },
      })}\n\n`,
      `event: response.completed\ndata: ${JSON.stringify({
        type: 'response.completed',
        response: {
          id: 'resp_pt_1',
          model: 'gemini-4-neon-xhigh',
          status: 'completed',
          output: [
            {
              id: 'msg_1',
              type: 'message',
              role: 'assistant',
              status: 'completed',
              content: [{ type: 'output_text', text: 'done' }],
            },
          ],
          usage: {
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            input_tokens_details: { cached_tokens: 0 },
            output_tokens_details: { reasoning_tokens: 0 },
          },
        },
      })}\n\n`,
      'data: [DONE]\n\n',
    ],
  },
  {
    protocol: 'openai-chat',
    url: '/v1/chat/completions',
    body: { model: 'gemini-4-neon-xhigh', stream: true, messages: [{ role: 'user', content: 'run checks' }] },
    positiveFrames: [
      `data: ${JSON.stringify({
        id: 'chatcmpl_pt_1',
        object: 'chat.completion.chunk',
        model: 'gemini-4-neon-xhigh',
        choices: [{ index: 0, delta: { role: 'assistant', content: 'done' }, finish_reason: 'stop' }],
        usage: {
          prompt_tokens: 5000,
          completion_tokens: 300,
          total_tokens: 5300,
          prompt_tokens_details: { cached_tokens: 1000 },
          completion_tokens_details: { reasoning_tokens: 50 },
        },
      })}\n\n`,
      `data: ${JSON.stringify({
        id: 'chatcmpl_pt_1',
        object: 'chat.completion.chunk',
        model: 'gemini-4-neon-xhigh',
        choices: [],
        usage: {
          prompt_tokens: 0,
          completion_tokens: 0,
          total_tokens: 0,
          prompt_tokens_details: { cached_tokens: 0 },
          completion_tokens_details: { reasoning_tokens: 0 },
        },
      })}\n\n`,
      'data: [DONE]\n\n',
    ],
  },
  {
    protocol: 'anthropic',
    url: '/v1/messages',
    body: {
      model: 'gemini-4-neon-xhigh',
      stream: true,
      max_tokens: 256,
      messages: [{ role: 'user', content: 'run checks' }],
    },
    positiveFrames: [
      `event: message_start\ndata: ${JSON.stringify({
        type: 'message_start',
        message: {
          id: 'msg_pt_1',
          model: 'gemini-4-neon-xhigh',
          usage: { input_tokens: 4000, cache_read_input_tokens: 1000, output_tokens: 0 },
        },
      })}\n\n`,
      `event: content_block_start\ndata: ${JSON.stringify({
        type: 'content_block_start',
        index: 0,
        content_block: { type: 'text', text: 'done' },
      })}\n\n`,
      `event: content_block_stop\ndata: ${JSON.stringify({ type: 'content_block_stop', index: 0 })}\n\n`,
      `event: kin_provider_result\ndata: ${JSON.stringify({
        model: 'gemini-4-neon',
        usage: { output_tokens: 300 },
      })}\n\n`,
      `event: message_delta\ndata: ${JSON.stringify({
        type: 'message_delta',
        delta: { stop_reason: 'end_turn' },
        usage: { input_tokens: 0, cache_read_input_tokens: 0, output_tokens: 0 },
      })}\n\n`,
      `event: message_stop\ndata: ${JSON.stringify({ type: 'message_stop' })}\n\n`,
    ],
  },
]) {
  test(`passthrough trailing all-zero usage preserves earlier positive tokens (${spec.protocol}, #2323)`, async (t) => {
    const runCase = async (frames, expected) => {
      const store = await tmpLogStore('debug')
      t.after(() => {
        store.db.close()
        fs.rmSync(store.dataDir, { recursive: true, force: true })
      })
      const scheduler = createGeminiScheduler({
        schedulerRuntime: createMockSchedulerRuntime(),
        directClient: {
          resolveTarget: async () => ({
            protocolCapabilities: {
              internal_wire_protocols: ['raw', 'anthropic', 'gemini', 'openai-responses', 'openai-chat'],
              provider_result_v2: true,
            },
          }),
          openDirectStream: async () => ({
            ok: true,
            res: delayedSseResponse(frames.map((data) => ({ delayMs: 2, data }))),
          }),
          cancelDirectTurn: async () => {},
          invalidate() {},
        },
        callHost: async (op) => {
          if (op === 'list')
            return {
              payload_state: 'installed',
              environments: [
                {
                  id: 'env-pt-zero-1',
                  proxy_id: 'px-1',
                  auth_state: 'authorized',
                  auth_method: 'oauth',
                  models_discovered: true,
                  models: ['gemini-4-neon-xhigh'],
                  capabilities: [...FULL_GEMINI_CAPABILITIES],
                },
              ],
            }
          if (op === 'get') return { id: 'env-pt-zero-1', proxy_id: 'px-1', auth_method: 'oauth' }
          throw new Error(`unexpected op ${op}`)
        },
        callHostStream: async () => {
          throw new Error('expected direct passthrough stream')
        },
        resolveProxy: () => 'socks5h://192.0.2.10:1080',
      })
      const handler = createGeminiPublicHandler({
        json: jsonResponder,
        readBody: async () => ({}),
        scheduler,
        requestLog: store,
        groupsRepo: { rateMultiplier: () => 1 },
      })
      const res = makeRes()
      await handler(makeReq({ url: spec.url, body: spec.body }), res)
      assert.equal(res.statusCode, 200, res.bodyText())
      const rows = store.db.prepare('SELECT input_tokens, cache_read_tokens, output_tokens FROM usage_logs').all()
      assert.equal(rows.length, 1)
      assert.deepEqual([rows[0].input_tokens, rows[0].cache_read_tokens, rows[0].output_tokens], expected)
    }
    await runCase(spec.positiveFrames, [4000, 1000, 300])
    if (spec.zeroOnlyFrames) await runCase(spec.zeroOnlyFrames, [0, 0, 0])
  })
}

test('Gemini public routes persist cache_creation_tokens across Google, Anthropic, Responses, and Chat protocols', async (t) => {
  const cases = [
    {
      name: 'google-gemini non-zero cachedWriteTokens',
      url: '/v1beta/models/gemini-4-neon:generateContent',
      expectedWireProtocol: 'gemini',
      body: { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
      frames: [
        `data: ${JSON.stringify({
          response: {
            responseId: 'resp_gem_cw_1',
            modelVersion: 'gemini-4-neon',
            candidates: [{ content: { role: 'model', parts: [{ text: 'ok' }] }, finishReason: 'STOP' }],
            usageMetadata: {
              promptTokenCount: 1000,
              cachedContentTokenCount: 700,
              cachedWriteTokens: 120,
              candidatesTokenCount: 50,
              thoughtsTokenCount: 10,
              totalTokenCount: 1180,
            },
          },
        })}\n\n`,
      ],
      expected: { input: 300, read: 700, write: 120, output: 60 },
    },
    {
      name: 'google-gemini explicit zero cache write',
      url: '/v1beta/models/gemini-4-neon:generateContent',
      expectedWireProtocol: 'gemini',
      body: { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
      frames: [
        `data: ${JSON.stringify({
          response: {
            responseId: 'resp_gem_cw_0',
            modelVersion: 'gemini-4-neon',
            candidates: [{ content: { role: 'model', parts: [{ text: 'ok' }] }, finishReason: 'STOP' }],
            usageMetadata: {
              promptTokenCount: 500,
              cachedContentTokenCount: 200,
              candidatesTokenCount: 20,
              totalTokenCount: 520,
            },
          },
        })}\n\n`,
      ],
      expected: { input: 300, read: 200, write: 0, output: 20 },
    },
    {
      name: 'anthropic wire message_start + message_delta preserves cache_creation_input_tokens',
      url: '/v1/messages',
      expectedWireProtocol: 'anthropic',
      body: { model: 'gemini-4-neon', max_tokens: 64, messages: [{ role: 'user', content: 'hi' }] },
      frames: [
        `event: message_start\ndata: ${JSON.stringify({
          type: 'message_start',
          message: {
            id: 'msg_gem_cw_1',
            type: 'message',
            role: 'assistant',
            model: 'gemini-4-neon',
            content: [],
            usage: {
              input_tokens: 200,
              output_tokens: 0,
              cache_read_input_tokens: 500,
              cache_creation_input_tokens: 450,
            },
          },
        })}\n\n`,
        `event: content_block_start\ndata: ${JSON.stringify({
          type: 'content_block_start',
          index: 0,
          content_block: { type: 'text', text: '' },
        })}\n\n`,
        `event: content_block_delta\ndata: ${JSON.stringify({
          type: 'content_block_delta',
          index: 0,
          delta: { type: 'text_delta', text: 'ok' },
        })}\n\n`,
        `event: content_block_stop\ndata: ${JSON.stringify({ type: 'content_block_stop', index: 0 })}\n\n`,
        `event: message_delta\ndata: ${JSON.stringify({
          type: 'message_delta',
          delta: { stop_reason: 'end_turn' },
          usage: { output_tokens: 35 },
        })}\n\n`,
        `event: message_stop\ndata: ${JSON.stringify({ type: 'message_stop' })}\n\n`,
      ],
      expected: { input: 200, read: 500, write: 450, output: 35 },
    },
    {
      name: 'openai-responses wire cache_write_tokens stays disjoint',
      url: '/v1/responses',
      expectedWireProtocol: 'openai-responses',
      body: { model: 'gemini-4-neon', input: 'hi', stream: false },
      frames: [
        `event: response.completed\ndata: ${JSON.stringify({
          type: 'response.completed',
          response: {
            id: 'resp_oa_cw_1',
            object: 'response',
            status: 'completed',
            model: 'gemini-4-neon',
            output: [
              {
                id: 'msg_1',
                type: 'message',
                role: 'assistant',
                status: 'completed',
                content: [{ type: 'output_text', text: 'ok' }],
              },
            ],
            usage: {
              input_tokens: 1000,
              output_tokens: 40,
              input_tokens_details: { cached_tokens: 600, cache_write_tokens: 150 },
              total_tokens: 1040,
            },
          },
        })}\n\n`,
      ],
      expected: { input: 250, read: 600, write: 150, output: 40 },
    },
    {
      name: 'openai-chat wire cache_write_tokens stays disjoint',
      url: '/v1/chat/completions',
      expectedWireProtocol: 'openai-chat',
      body: { model: 'gemini-4-neon', messages: [{ role: 'user', content: 'hi' }], stream: false },
      frames: [
        `data: ${JSON.stringify({
          id: 'chatcmpl_cw_1',
          object: 'chat.completion.chunk',
          model: 'gemini-4-neon',
          choices: [{ index: 0, delta: { role: 'assistant', content: 'ok' }, finish_reason: 'stop' }],
          usage: {
            prompt_tokens: 800,
            completion_tokens: 30,
            prompt_tokens_details: { cached_tokens: 500, cache_write_tokens: 90 },
            total_tokens: 830,
          },
        })}\n\n`,
        'data: [DONE]\n\n',
      ],
      expected: { input: 210, read: 500, write: 90, output: 30 },
    },
  ]

  for (const tc of cases) {
    const store = await tmpLogStore('normal')
    t.after(() => {
      store.db.close()
      fs.rmSync(store.dataDir, { recursive: true, force: true })
    })
    let seenWireProtocol = null
    const scheduler = createGeminiScheduler({
      schedulerRuntime: createMockSchedulerRuntime(),
      directClient: {
        resolveTarget: async () => ({
          capabilities: [
            'internal_wire_protocol_v1',
            'internal_anthropic_wire_v1',
            'internal_gemini_wire_v1',
            'internal_openai_responses_wire_v1',
            'internal_openai_chat_wire_v1',
            'provider_result_v2',
          ],
          protocolCapabilities: {
            internal_wire_protocols: ['raw', 'gemini', 'anthropic', 'openai-responses', 'openai-chat'],
            provider_result_v2: true,
          },
        }),
        openDirectStream: async (_target, opts) => {
          seenWireProtocol = opts.wireProtocol
          return {
            ok: true,
            res: delayedSseResponse(tc.frames.map((data) => ({ delayMs: 2, data }))),
          }
        },
        cancelDirectTurn: async () => {},
        invalidate: () => {},
      },
      callHost: async (op) => {
        if (op === 'list') {
          return {
            payload_state: 'installed',
            environments: [
              {
                id: 'env-cw-1',
                proxy_id: 'px-1',
                auth_state: 'authorized',
                auth_method: 'oauth',
                models_discovered: true,
                models: ['gemini-4-neon'],
                capabilities: [...FULL_GEMINI_CAPABILITIES],
              },
            ],
          }
        }
        if (op === 'get') return { id: 'env-cw-1', proxy_id: 'px-1', auth_method: 'oauth' }
        throw new Error(`unexpected op ${op}`)
      },
      callHostStream: async () => delayedSseResponse(tc.frames.map((data) => ({ delayMs: 2, data }))),
      resolveProxy: () => 'socks5h://192.0.2.10:1080',
    })
    const handler = createGeminiPublicHandler({
      json: jsonResponder,
      readBody: async () => ({}),
      scheduler,
      requestLog: store,
      groupsRepo: { rateMultiplier: () => 1 },
    })
    const res = makeRes()
    await handler(makeReq({ url: tc.url, body: tc.body }), res)
    assert.equal(res.statusCode, 200, `${tc.name}: expected 200`)
    assert.equal(seenWireProtocol, tc.expectedWireProtocol, `${tc.name}: wireProtocol`)
    const row = store.queryNormal({ limit: 5 }).items[0]
    assert.ok(row, `${tc.name}: expected persisted usage_logs row`)
    assert.equal(row.input_tokens, tc.expected.input, `${tc.name}: input_tokens`)
    assert.equal(row.cache_read_tokens, tc.expected.read, `${tc.name}: cache_read_tokens`)
    assert.equal(row.cache_creation_tokens, tc.expected.write, `${tc.name}: cache_creation_tokens`)
    assert.equal(row.output_tokens, tc.expected.output, `${tc.name}: output_tokens`)
    const viewRow = new UsageLogsView(store.db).listBatch({ limit: 5 }).logs[0]
    assert.equal(viewRow.cacheCreationInputTokens, tc.expected.write, `${tc.name}: viewRow.cacheCreationInputTokens`)
  }
})

test('Gemini applyErrorLog preserves cache_creation_tokens when an error carries partial usage', async (t) => {
  const store = await tmpLogStore('normal')
  t.after(() => {
    store.db.close()
    fs.rmSync(store.dataDir, { recursive: true, force: true })
  })
  const handler = createGeminiPublicHandler({
    json: jsonResponder,
    readBody: async () => ({}),
    scheduler: {
      async stream() {
        const err = new Error('upstream interrupted')
        err.status = 502
        err.code = 'gemini_inference_failed'
        err.usage = {
          input_tokens: 100,
          output_tokens: 10,
          cache_read_input_tokens: 300,
          cache_creation_input_tokens: 75,
        }
        throw err
      },
    },
    requestLog: store,
    groupsRepo: { rateMultiplier: () => 1 },
  })
  const res = makeRes()
  await handler(
    makeReq({
      url: '/v1beta/models/gemini-4-neon:generateContent',
      body: { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
    }),
    res,
  )
  assert.equal(res.statusCode, 502)
  const row = store.queryNormal({ limit: 5 }).items[0]
  assert.equal(row.cache_creation_tokens, 75)
  assert.equal(row.cache_read_tokens, 300)
})

test('Gemini scheduler populates lastEnvironments metadata, raw request_attempts.account_id, live updatePhase, and lifecycleTracker.recordAttemptError', async (t) => {
  const store = await tmpLogStore('normal')
  t.after(() => {
    store.db.close()
    fs.rmSync(store.dataDir, { recursive: true, force: true })
  })
  const phases = []
  const attemptErrors = []
  const fakeAttempts = []
  const fakeSlotRegistry = {
    resolveSlotIdentity(id) {
      if (id === 'env-phase-a' || id === 'gemini:env-phase-a') {
        return { slot_code: 'g-01', email: 'a@gmail.com', display_name: 'Gem A' }
      }
      if (id === 'env-phase-b' || id === 'gemini:env-phase-b') {
        return { slot_code: 'g-02', email: 'b@gmail.com', display_name: 'Gem B' }
      }
      return null
    },
  }
  const fakeRequestLog = {
    updatePhase(reqId, patch) {
      phases.push({ reqId, ...patch })
    },
  }
  const envs = [
    {
      id: 'env-phase-a',
      name: 'Gem A',
      proxy_id: 'px-1',
      auth_state: 'authorized',
      auth_method: 'oauth',
      models_discovered: true,
      models: ['gemini-4-neon-xhigh'],
      account: { email: 'a@gmail.com', state: 'ok' },
      capabilities: [...FULL_GEMINI_CAPABILITIES],
    },
    {
      id: 'env-phase-b',
      name: 'Gem B',
      proxy_id: 'px-1',
      auth_state: 'authorized',
      auth_method: 'oauth',
      models_discovered: true,
      models: ['gemini-4-neon-xhigh'],
      account: { email: 'b@gmail.com', state: 'ok' },
      capabilities: [...FULL_GEMINI_CAPABILITIES],
    },
  ]
  const scheduler = createGeminiScheduler({
    schedulerRuntime: createMockSchedulerRuntime(),
    attemptsRepo: {
      begin(entry) {
        fakeAttempts.push(entry)
      },
      complete() {},
    },
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      throw new Error(`unexpected op ${op}`)
    },
    callHostStream: async (_op, payload) => {
      if (payload.id === 'env-phase-a') {
        return delayedSseResponse(
          [{ delayMs: 1, data: JSON.stringify({ code: 'gemini_inference_failed', message: 'hop fail' }) }],
          {
            statusCode: 502,
            contentType: 'application/json',
          },
        )
      }
      return delayedSseResponse([
        {
          delayMs: 2,
          data: `data: ${JSON.stringify({
            candidates: [{ content: { role: 'model', parts: [{ text: 'ok-b' }] }, finishReason: 'STOP' }],
          })}\n\n`,
        },
      ])
    },
    resolveProxy: () => 'socks5h://192.0.2.10:1080',
  })
  scheduler.setSlotRegistry(fakeSlotRegistry)
  scheduler.setRequestLog(fakeRequestLog)
  scheduler.setLifecycleTracker({
    recordAttemptError(ev) {
      attemptErrors.push(ev)
    },
  })

  const turn = await scheduler.stream({
    requestId: 'req-gem-live-phase',
    model: 'gemini-4-neon-xhigh',
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
    apiKeyRecord: { id: 'k1', group_type: 'gemini' },
  })
  assert.equal(turn.account_id, 'env-phase-b')
  // lastEnvironments includes name, email, and slot_code.
  const listed = scheduler.listEnvironments()
  assert.equal(listed.find((e) => e.id === 'env-phase-a')?.slot_code, 'g-01')
  assert.equal(listed.find((e) => e.id === 'env-phase-a')?.email, 'a@gmail.com')
  assert.equal(listed.find((e) => e.id === 'env-phase-a')?.name, 'Gem A')
  // request_attempts.account_id stores raw env ID (no double gemini: prefix).
  assert.equal(fakeAttempts[0].vmId, 'gemini:env-phase-a')
  assert.equal(fakeAttempts[0].accountId, 'env-phase-a')
  assert.equal(fakeAttempts[1].vmId, 'gemini:env-phase-b')
  assert.equal(fakeAttempts[1].accountId, 'env-phase-b')
  // Live phases emitted upstream -> retrying -> streaming with canonical active_provider.
  assert.ok(
    phases.some((p) => p.phase === 'upstream' && p.vm_id === 'gemini:env-phase-a' && p.active_provider === 'g-01'),
  )
  assert.ok(
    phases.some((p) => p.phase === 'retrying' && p.vm_id === 'gemini:env-phase-b' && p.active_provider === 'g-02'),
  )
  assert.ok(
    phases.some((p) => p.phase === 'streaming' && p.vm_id === 'gemini:env-phase-b' && Number.isFinite(p.ttft_ms)),
  )
  // Failed hop before failover recorded attempt error on env-phase-a only.
  assert.deepEqual(attemptErrors, [{ slotId: 'gemini:env-phase-a', provider: 'gemini', statusCode: 502 }])
})

test('Gemini public route blocks session 10m and returns HTTP 400 "上游不支持" on real upstream 400/413/422/404/acp_builtin_tool_denied only', async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-gem-unsupported-'))
  const db = await freshPgDb()
  const store = await tmpLogStore('debug')
  t.after(() => {
    db.close()
    store.db.close()
    fs.rmSync(dir, { recursive: true, force: true })
    fs.rmSync(store.dataDir, { recursive: true, force: true })
  })
  const devices = new RefusalDeviceBlocksRepo(db)
  const sessions = new RefusalSessionBlocksRepo(db)
  const guards = new RefusalGuardsRepo(db)
  const settingsMap = new Map([
    ['refusal_guard_enabled', true],
    ['refusal_device_block_enabled', true],
    ['refusal_session_block_enabled', true],
    ['jev_intercept', { enabled: false, hard_regex_enabled: false }],
  ])
  const settings = { get: (k, fb) => (settingsMap.has(k) ? settingsMap.get(k) : fb) }

  let streamCalls = 0
  let nextAction = null
  const scheduler = {
    catalog: async () => ({ models: [{ id: 'gemini-4-neon' }] }),
    stream: async ({ onEvent, onRawSseFrame }) => {
      streamCalls += 1
      return await nextAction({ onEvent, onRawSseFrame })
    },
  }
  const handler = createGeminiPublicHandler({
    json: (res, status, body, headers = {}) => {
      res.writeHead(status, { 'content-type': 'application/json', ...headers })
      res.end(JSON.stringify(body))
    },
    readBody: async () => ({}),
    scheduler,
    requestLog: store,
    groupsRepo: { rateMultiplier: () => 1 },
    settings,
    refusalGuards: guards,
    refusalDevices: devices,
    refusalSessions: sessions,
  })

  const sendAnthropic = async (sessionId, text = 'hello') => {
    const req = makeReq({
      url: '/v1/messages',
      headers: sessionId ? { 'x-claude-code-session-id': sessionId } : {},
      body: { model: 'gemini-4-neon', max_tokens: 64, messages: [{ role: 'user', content: text }] },
    })
    const res = makeRes()
    await handler(req, res)
    return res
  }

  const sendProtocol = async (proto, sessionId, text = 'hello') => {
    const headers = sessionId ? { 'x-session-id': sessionId } : {}
    if (proto === 'openai-chat') {
      const req = makeReq({
        url: '/v1/chat/completions',
        headers,
        body: { model: 'gemini-4-neon', stream: false, messages: [{ role: 'user', content: text }] },
      })
      const res = makeRes()
      await handler(req, res)
      return res
    }
    if (proto === 'openai-responses') {
      const req = makeReq({
        url: '/v1/responses',
        headers,
        body: { model: 'gemini-4-neon', stream: false, input: text },
      })
      const res = makeRes()
      await handler(req, res)
      return res
    }
    if (proto === 'gemini') {
      const req = makeReq({
        url: '/v1beta/models/gemini-4-neon:generateContent',
        headers,
        body: { contents: [{ role: 'user', parts: [{ text }] }] },
      })
      const res = makeRes()
      await handler(req, res)
      return res
    }
    throw new Error(`unknown protocol ${proto}`)
  }

  // Positive cases: real upstream 400, 413, 422, 404 model_unavailable, acp_builtin_tool_denied.
  for (const [label, sid, makeErr] of [
    [
      'real_400',
      '11111111-1111-4111-8111-111111111400',
      () =>
        Object.assign(new Error('Invalid argument: tools[0] schema invalid'), {
          status: 400,
          upstreamStatus: 400,
          code: 'gemini_invalid_request',
        }),
    ],
    [
      'real_413',
      '11111111-1111-4111-8111-111111111413',
      () =>
        Object.assign(new Error('Payload too large'), {
          status: 413,
          upstreamStatus: 413,
          code: 'gemini_invalid_request',
        }),
    ],
    [
      'real_422',
      '11111111-1111-4111-8111-111111111422',
      () =>
        Object.assign(new Error('Unprocessable entity'), {
          status: 400,
          upstreamStatus: 422,
          code: 'gemini_invalid_request',
        }),
    ],
    [
      'real_404_model',
      '11111111-1111-4111-8111-111111111404',
      () =>
        Object.assign(new Error('Requested entity was not found'), {
          status: 404,
          upstreamStatus: 404,
          code: 'gemini_model_unavailable',
        }),
    ],
    [
      'acp_builtin_tool_denied',
      '11111111-1111-4111-8111-111111111502',
      () =>
        Object.assign(new Error('ACP built-in tool denied'), {
          status: 502,
          upstreamStatus: 502,
          code: 'gemini_inference_invalid_output',
          workerCode: 'acp_builtin_tool_denied',
        }),
    ],
  ]) {
    const beforeCalls = streamCalls
    nextAction = async () => {
      throw makeErr()
    }
    const r1 = await sendAnthropic(sid, `trigger ${label}`)
    assert.equal(streamCalls, beforeCalls + 1, label)
    assert.equal(r1.statusCode, 400, label)
    assert.equal(r1.headers['x-should-retry'], 'false', label)
    const b1 = r1.jsonBody()
    assert.equal(b1.error.type, 'policy_blocked', label)
    assert.equal(b1.error.code, 'refusal_guard', label)
    assert.match(b1.error.message, /^上游不支持.*已临时封禁至/, label)
    assert.equal(b1.error.details.retryable, false, label)
    assert.equal(b1.error.details.blocked_by, 'session', label)
    // A session ban was written, so the triggering row keeps the session-block labels.
    const triggerRow = store.queryNormal({ limit: 1 }).items[0]
    assert.equal(triggerRow.final_state, 'refusal_session', label)
    assert.equal(triggerRow.error_code, 'refusal_guard', label)
    assert.equal(triggerRow.error_details?.blocked_by, 'session', label)

    // Subsequent call on the same session is blocked pre-dispatch without hitting scheduler.stream,
    // returning byte-identical copy to the triggering request.
    const r2 = await sendAnthropic(sid, `follow up ${label}`)
    assert.equal(streamCalls, beforeCalls + 1, `${label} follow-up must not reach scheduler`)
    assert.equal(r2.statusCode, 400, label)
    assert.equal(r2.headers['x-should-retry'], 'false', label)
    const b2 = r2.jsonBody()
    assert.equal(b2.error.type, 'policy_blocked', label)
    assert.equal(b2.error.code, 'refusal_guard', label)
    assert.equal(b2.error.message, b1.error.message, label)
  }

  // Multi-protocol coverage: OpenAI Chat (/v1/chat/completions), OpenAI Responses (/v1/responses),
  // and Gemini Native (/v1beta/models/...:generateContent) on both triggering request and follow-up pre-dispatch block.
  for (const [proto, sid] of [
    ['openai-chat', '44444444-4444-4444-8444-444444444001'],
    ['openai-responses', '44444444-4444-4444-8444-444444444002'],
    ['gemini', '44444444-4444-4444-8444-444444444003'],
  ]) {
    const beforeCalls = streamCalls
    nextAction = async () => {
      throw Object.assign(new Error('Unsupported schema feature'), {
        status: 400,
        upstreamStatus: 400,
        code: 'gemini_invalid_request',
      })
    }
    const r1 = await sendProtocol(proto, sid, `trigger ${proto}`)
    const r2 = await sendProtocol(proto, sid, `followup ${proto}`)
    assert.equal(streamCalls, beforeCalls + 1, `${proto} follow-up must be intercepted pre-dispatch`)
    const triggerMsg = r1.jsonBody().error.message
    assert.match(triggerMsg, /^上游不支持.*已临时封禁至/, `${proto}:trigger`)
    for (const [stage, res] of [
      ['trigger', r1],
      ['pre-dispatch', r2],
    ]) {
      const tag = `${proto}:${stage}`
      assert.equal(res.statusCode, 400, tag)
      assert.equal(res.headers['x-should-retry'], 'false', tag)
      const body = res.jsonBody()
      assert.equal(body.error.message, triggerMsg, tag)
      if (proto === 'gemini') {
        assert.equal(body.error.code, 400, tag)
        assert.equal(body.error.status, 'INVALID_ARGUMENT', tag)
        assert.equal(body.error.details?.[0]?.reason, 'refusal_guard', tag)
        assert.equal(body.error.details?.[0]?.metadata?.retryable, 'false', tag)
      } else {
        assert.equal(body.error.type, 'policy_blocked', tag)
        assert.equal(body.error.code, 'refusal_guard', tag)
        assert.equal(body.error.details?.retryable, false, tag)
      }
    }
  }

  // Risk page copy preset alignment: enabling commercial_400_notice_enabled with a preset switches
  // both the triggering response and the follow-up pre-dispatch block to that exact preset copy.
  settingsMap.set('risk_audit_policy', {
    commercial_400_notice_enabled: true,
    commercial_400_preset: 'bilingual',
  })
  const presetSid = '44444444-4444-4444-8444-444444444099'
  const beforePresetCalls = streamCalls
  nextAction = async () => {
    throw Object.assign(new Error('ACP built-in tool denied'), {
      status: 502,
      upstreamStatus: 502,
      code: 'gemini_inference_invalid_output',
      workerCode: 'acp_builtin_tool_denied',
    })
  }
  const rPreset1 = await sendProtocol('openai-chat', presetSid, 'trigger bilingual preset')
  const rPreset2 = await sendProtocol('openai-chat', presetSid, 'followup bilingual preset')
  assert.equal(streamCalls, beforePresetCalls + 1)
  assert.equal(rPreset1.statusCode, 400)
  assert.equal(rPreset2.statusCode, 400)
  assert.equal(rPreset1.headers['x-should-retry'], 'false')
  assert.equal(rPreset2.headers['x-should-retry'], 'false')
  const presetMsg1 = rPreset1.jsonBody().error.message
  const presetMsg2 = rPreset2.jsonBody().error.message
  assert.match(presetMsg1, /上游不支持（上游拒绝内置工具调用）/)
  assert.match(presetMsg1, /Upstream does not support this request; this session is temporarily blocked until /)
  assert.equal(presetMsg2, presetMsg1)
  settingsMap.delete('risk_audit_policy')

  const banCountBefore = devices.count()
  nextAction = async () => {
    throw Object.assign(new Error('Unsupported field'), {
      status: 400,
      upstreamStatus: 400,
      code: 'gemini_invalid_request',
    })
  }
  const rNoSess = await sendAnthropic('', 'no session 400')
  assert.equal(rNoSess.statusCode, 400)
  assert.equal(rNoSess.headers['x-should-retry'], undefined)
  assert.equal(rNoSess.jsonBody().error.code, 'gemini_invalid_request')
  assert.equal(rNoSess.jsonBody().error.details?.blocked_by, undefined)
  assert.match(rNoSess.jsonBody().error.message, /^上游不支持/)
  assert.doesNotMatch(rNoSess.jsonBody().error.message, /已临时封禁至/)
  assert.equal(devices.count(), banCountBefore)
  // Nothing was blocked: the request log keeps the real upstream failure instead of a
  // refusal_guard / refusal_session interception.
  const noSessRow = store.queryNormal({ limit: 1 }).items[0]
  assert.equal(noSessRow.status, 400)
  assert.equal(noSessRow.final_state, 'failed')
  assert.equal(noSessRow.error_code, 'gemini_invalid_request')
  assert.equal(noSessRow.error_message, 'Unsupported field')
  assert.equal(noSessRow.error_details?.blocked_by, undefined)
  assert.equal(noSessRow.error_details?.reason, undefined)
  assert.equal(noSessRow.error_details?.ban_reason, undefined)
  assert.equal(noSessRow.error_details?.upstream_400_action, 'no_session')
  // What the client received is still traceable.
  assert.equal(noSessRow.error_details?.retryable, undefined)
  assert.equal(noSessRow.error_details?.session_block_scenario, undefined)
  assert.equal(
    noSessRow.error_details?.upstream_400_category,
    rNoSess.jsonBody().error.details.gemini_upstream_unsupported_category,
  )

  // Same for a model the account's catalog does not have (panel test-chat sends no session id).
  nextAction = async () => {
    throw Object.assign(new Error('Unknown model ID: gpt-oss-120b-medium'), {
      status: 400,
      upstreamStatus: 400,
      code: 'gemini_invalid_request',
    })
  }
  const rNoSessModel = await sendAnthropic('', 'no session unknown model')
  assert.equal(rNoSessModel.statusCode, 400)
  assert.equal(rNoSessModel.headers['x-should-retry'], undefined)
  assert.equal(rNoSessModel.jsonBody().error.code, 'gemini_invalid_request')
  assert.deepEqual(rNoSessModel.jsonBody().error.details, { gemini_upstream_unsupported_category: 'model_unavailable' })
  assert.match(rNoSessModel.jsonBody().error.message, /^上游不支持/)
  assert.equal(devices.count(), banCountBefore)
  const noSessModelRow = store.queryNormal({ limit: 1 }).items[0]
  assert.equal(noSessModelRow.final_state, 'failed')
  assert.equal(noSessModelRow.error_code, 'gemini_invalid_request')
  assert.equal(noSessModelRow.error_details?.blocked_by, undefined)
  assert.equal(noSessModelRow.error_details?.upstream_400_category, 'model_unavailable')

  // Negative cases: localError 400, account disabled 403, OAuth 401, 502, 504 idle_timeout.
  for (const [label, sid, makeErr] of [
    [
      'local_400',
      '22222222-2222-4222-8222-222222222400',
      () =>
        Object.assign(new Error('Local schema error'), {
          status: 400,
          upstreamStatus: 400,
          code: 'gemini_invalid_request',
          localError: true,
        }),
    ],
    [
      'account_disabled_403',
      '22222222-2222-4222-8222-222222222403',
      () =>
        Object.assign(new Error('Account suspended'), {
          status: 403,
          upstreamStatus: 403,
          code: 'gemini_account_suspended',
        }),
    ],
    [
      'oauth_401',
      '22222222-2222-4222-8222-222222222401',
      () =>
        Object.assign(new Error('OAuth expired'), { status: 401, upstreamStatus: 401, code: 'gemini_oauth_required' }),
    ],
    [
      'upstream_502',
      '22222222-2222-4222-8222-222222222502',
      () =>
        Object.assign(new Error('Upstream 502'), { status: 502, upstreamStatus: 502, code: 'gemini_inference_failed' }),
    ],
    [
      'idle_timeout_504',
      '22222222-2222-4222-8222-222222222504',
      () =>
        Object.assign(new Error('native stream idle timed out'), {
          status: 504,
          upstreamStatus: 504,
          code: 'gemini_inference_timeout',
          workerCode: 'idle_timeout',
        }),
    ],
  ]) {
    nextAction = async () => {
      throw makeErr()
    }
    const r = await sendAnthropic(sid, `negative ${label}`)
    assert.doesNotMatch(r.jsonBody().error?.message || '', /上游不支持/, `${label} must not rewrite message`)
    assert.equal(devices.findBan({ principal: 'user:9', sessionId: sid }), null, `${label} must not ban session`)
  }

  // Google upstream 429 RESOURCE_EXHAUSTED never rewrites to "上游不支持". Since #3825 the 429 stop-loss
  // is off by default (`refusal_gemini_429_block_enabled`): the 429 passes through and nothing is banned.
  const quota429 = async () => {
    throw Object.assign(new Error('RESOURCE_EXHAUSTED'), {
      status: 429,
      upstreamStatus: 429,
      code: 'gemini_quota_exhausted',
    })
  }
  {
    const sidDefault = '22222222-2222-4222-8222-222222222428'
    nextAction = quota429
    const rDefault = await sendAnthropic(sidDefault, 'negative quota_429 default')
    assert.equal(rDefault.statusCode, 429)
    assert.doesNotMatch(rDefault.jsonBody().error?.message || '', /上游不支持/, 'quota_429 must not rewrite')
    assert.equal(devices.findBan({ principal: 'user:9', sessionId: sidDefault }), null, 'default must not ban session')
  }

  // With the switch on, the same 429 records a 10m Gemini-only refusal session ban
  // (`upstream:gemini_429_refusal`) and answers with fixed copy.
  {
    settingsMap.set('refusal_gemini_429_block_enabled', true)
    const sid429 = '22222222-2222-4222-8222-222222222429'
    nextAction = quota429
    const r429 = await sendAnthropic(sid429, 'negative quota_429')
    assert.equal(r429.statusCode, 400)
    assert.equal(r429.jsonBody().error?.message, '此会话不符合google规范,请更换更为标准的请求格式.封禁10分钟')
    assert.doesNotMatch(r429.jsonBody().error?.message || '', /上游不支持/, 'quota_429 must not rewrite to 上游不支持')
    const ban429 = devices.findBan({ principal: 'user:9', sessionId: sid429 })
    assert.ok(ban429, 'quota_429 RESOURCE_EXHAUSTED must record 10m Gemini refusal session ban')
    assert.equal(ban429.reason, 'upstream:gemini_429_refusal')
    assert.ok(ban429.expires_at, 'quota_429 session ban must have 10m TTL')
    const ttlMs = Date.parse(ban429.expires_at) - Date.parse(ban429.first_seen_at)
    assert.ok(Math.abs(ttlMs - 10 * 60_000) < 5_000, `expected ~10m TTL, got ${ttlMs}ms`)
    settingsMap.delete('refusal_gemini_429_block_enabled')
  }

  // Committed non-ACP stream errors (400 & 502) must NOT ban session or rewrite to "上游不支持".
  for (const [label, sid, makeErr] of [
    [
      'committed_400',
      '33333333-3333-4333-8333-333333333400',
      () =>
        Object.assign(new Error('Late upstream 400'), {
          status: 400,
          upstreamStatus: 400,
          code: 'gemini_invalid_request',
        }),
    ],
    [
      'committed_502',
      '33333333-3333-4333-8333-333333333502',
      () =>
        Object.assign(new Error('Late upstream 502'), {
          status: 502,
          upstreamStatus: 502,
          code: 'gemini_inference_failed',
        }),
    ],
  ]) {
    nextAction = async ({ onEvent }) => {
      onEvent?.({ kind: 'text', text: 'partial answer' })
      throw makeErr()
    }
    const committedReq = makeReq({
      url: '/v1/messages',
      headers: { 'x-claude-code-session-id': sid },
      body: { model: 'gemini-4-neon', max_tokens: 64, stream: true, messages: [{ role: 'user', content: 'stream' }] },
    })
    const committedRes = makeRes()
    await handler(committedReq, committedRes)
    assert.equal(committedRes.statusCode, 200, label)
    assert.doesNotMatch(committedRes.bodyText(), /上游不支持/, label)
    assert.equal(devices.findBan({ principal: 'user:9', sessionId: sid }), null, label)
  }

  // Post-commit (thought-only flushed, headersSent=true) 502 acp_builtin_tool_denied MUST:
  // 1) rewrite in-stream SSE error frame to 7th-scenario copy (never leaking raw English message),
  // 2) persist 10m session ban across all 4 streaming protocols (both default gentle and commercial preset),
  // 3) block follow-up request pre-dispatch (0 scheduler calls) with HTTP 400 + x-should-retry: false + identical message.
  const extractLastSseErrorJson = (rawText) => {
    const dataPayloads = [...String(rawText || '').matchAll(/^data:\s*(.+)$/gm)]
      .map((m) => m[1].trim())
      .filter((line) => line && line !== '[DONE]')
    for (let i = dataPayloads.length - 1; i >= 0; i -= 1) {
      try {
        const parsed = JSON.parse(dataPayloads[i])
        if (parsed?.error) return parsed
      } catch {}
    }
    return null
  }

  const streamProtoSpecs = [
    {
      proto: 'gemini',
      url: '/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse',
      body: { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
      thoughtFrame: `data: ${JSON.stringify({
        candidates: [{ content: { role: 'model', parts: [{ thought: true, text: 'thinking...' }] }, index: 0 }],
      })}\n\n`,
    },
    {
      proto: 'anthropic',
      url: '/v1/messages',
      body: { model: 'gemini-4-neon', max_tokens: 64, stream: true, messages: [{ role: 'user', content: 'hello' }] },
      thoughtFrame: `event: content_block_delta\ndata: ${JSON.stringify({
        type: 'content_block_delta',
        index: 0,
        delta: { type: 'thinking_delta', thinking: 'thinking...' },
      })}\n\n`,
    },
    {
      proto: 'openai-chat',
      url: '/v1/chat/completions',
      body: { model: 'gemini-4-neon', stream: true, messages: [{ role: 'user', content: 'hello' }] },
      thoughtFrame: `data: ${JSON.stringify({
        id: 'chatcmpl-1',
        object: 'chat.completion.chunk',
        choices: [{ index: 0, delta: { reasoning_content: 'thinking...' } }],
      })}\n\n`,
    },
    {
      proto: 'openai-responses',
      url: '/v1/responses',
      body: { model: 'gemini-4-neon', stream: true, input: 'hello' },
      thoughtFrame: `event: response.reasoning_summary_text.delta\ndata: ${JSON.stringify({
        type: 'response.reasoning_summary_text.delta',
        delta: 'thinking...',
      })}\n\n`,
    },
  ]

  for (const [modeName, riskPolicy, expectedMsgRe] of [
    ['default', null, /^上游不支持（上游拒绝内置工具调用），当前会话已临时封禁至/],
    [
      'bilingual',
      { commercial_400_notice_enabled: true, commercial_400_preset: 'bilingual' },
      /Upstream does not support this request; this session is temporarily blocked until /,
    ],
  ]) {
    if (riskPolicy) settingsMap.set('risk_audit_policy', riskPolicy)
    else settingsMap.delete('risk_audit_policy')

    for (let idx = 0; idx < streamProtoSpecs.length; idx += 1) {
      const spec = streamProtoSpecs[idx]
      const sid = `55555555-5555-4555-8555-555555${modeName === 'default' ? '00' : '11'}${String(idx).padStart(4, '0')}`
      const tag = `${spec.proto}:${modeName}`
      const beforeCalls = streamCalls
      nextAction = async ({ onRawSseFrame }) => {
        onRawSseFrame?.(spec.thoughtFrame)
        throw Object.assign(new Error('model attempted disabled host built-in tool and produced no API output'), {
          status: 502,
          upstreamStatus: 502,
          code: 'gemini_inference_invalid_output',
          workerCode: 'acp_builtin_tool_denied',
        })
      }

      const r1 = makeRes()
      await handler(
        makeReq({
          url: spec.url,
          headers: { 'x-session-id': sid },
          body: spec.body,
        }),
        r1,
      )
      assert.equal(streamCalls, beforeCalls + 1, tag)
      assert.equal(r1.statusCode, 200, `${tag} already committed via thought chunk`)
      assert.doesNotMatch(
        r1.bodyText(),
        /model attempted disabled host built-in tool and produced no API output/,
        `${tag} must not leak raw English ACP denial text`,
      )
      const sseErr = extractLastSseErrorJson(r1.bodyText())
      assert.ok(sseErr?.error, `${tag} must emit SSE error frame`)
      assert.match(sseErr.error.message, expectedMsgRe, tag)
      if (spec.proto === 'gemini') {
        assert.equal(sseErr.error.code, 400, tag)
        assert.equal(sseErr.error.status, 'INVALID_ARGUMENT', tag)
        assert.equal(sseErr.error.details?.[0]?.reason, 'refusal_guard', tag)
        assert.equal(sseErr.error.details?.[0]?.metadata?.retryable, 'false', tag)
      } else {
        assert.equal(sseErr.error.type, 'policy_blocked', tag)
        assert.equal(sseErr.error.code, 'refusal_guard', tag)
        assert.equal(sseErr.error.details?.retryable, false, tag)
      }

      const ban = devices.findBan({ principal: 'user:9', sessionId: sid })
      assert.ok(ban, `${tag} must persist 10m session ban`)
      assert.equal(ban.reason, 'gemini_upstream_unsupported:acp_builtin_tool_denied', tag)

      // Follow-up request on the same session is blocked pre-dispatch (0 scheduler calls) with identical copy.
      const r2 = makeRes()
      await handler(
        makeReq({
          url: spec.url,
          headers: { 'x-session-id': sid },
          body: spec.body,
        }),
        r2,
      )
      assert.equal(streamCalls, beforeCalls + 1, `${tag} follow-up must not call scheduler`)
      assert.equal(r2.statusCode, 400, tag)
      assert.equal(r2.headers['x-should-retry'], 'false', tag)
      assert.equal(r2.jsonBody().error.message, sseErr.error.message, `${tag} follow-up copy must match SSE frame`)
    }
  }
  settingsMap.delete('risk_audit_policy')
})

test('Gemini relaxed + explicit local_tool_drain folds 0-token tool continuations in normal mode across all 4 wire protocols and hydrates UsageLogsView', async (t) => {
  const protocols = [
    {
      name: 'anthropic',
      url: '/v1/messages',
      turn1Body: {
        model: 'gemini-4-neon-xhigh',
        max_tokens: 1024,
        stream: true,
        tools: [
          { name: 'Read', input_schema: { type: 'object', properties: {} } },
          { name: 'Grep', input_schema: { type: 'object', properties: {} } },
        ],
        messages: [{ role: 'user', content: 'inspect repo' }],
      },
      turn2Body: {
        model: 'gemini-4-neon-xhigh',
        max_tokens: 1024,
        stream: true,
        tools: [
          { name: 'Read', input_schema: { type: 'object', properties: {} } },
          { name: 'Grep', input_schema: { type: 'object', properties: {} } },
        ],
        messages: [
          { role: 'user', content: 'inspect repo' },
          { role: 'assistant', content: [{ type: 'tool_use', id: 'call_ant_1', name: 'Read', input: {} }] },
          { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'call_ant_1', content: 'ok' }] },
        ],
      },
      turn1Frames: (convId) => [
        `event: message_start\ndata: ${JSON.stringify({
          type: 'message_start',
          message: {
            id: 'msg_ant_1',
            type: 'message',
            role: 'assistant',
            model: 'gemini-4-neon-xhigh',
            content: [],
            stop_reason: null,
            usage: { input_tokens: 1200, output_tokens: 0, cache_read_input_tokens: 300 },
          },
        })}\n\n`,
        `event: content_block_start\ndata: ${JSON.stringify({
          type: 'content_block_start',
          index: 0,
          content_block: { type: 'tool_use', id: 'call_ant_1', name: 'Read', input: {} },
        })}\n\n`,
        `event: content_block_stop\ndata: ${JSON.stringify({ type: 'content_block_stop', index: 0 })}\n\n`,
        `event: message_delta\ndata: ${JSON.stringify({
          type: 'message_delta',
          delta: { stop_reason: 'tool_use', stop_sequence: null },
          usage: { output_tokens: 90 },
        })}\n\n`,
        `event: message_stop\ndata: ${JSON.stringify({ type: 'message_stop' })}\n\n`,
        `event: kin_provider_result\ndata: ${JSON.stringify({
          schema: 'kin_provider_result_v2',
          conversation_id: convId,
          native_session_hit: false,
          session_mode: 'created',
          awaiting_tool_results: true,
          local_tool_drain: false,
          visible_output: true,
          provider_complete: true,
          finish_reason: 'tool_use',
          usage: { input_tokens: 1200, output_tokens: 90, cache_read_input_tokens: 300, thinking_tokens: 0 },
        })}\n\n`,
      ],
      // Turn 2 echoes `message.model` AND omits `local_tool_drain` (legacy craggemini shape) — relaxed match must fold it!
      turn2Frames: (convId) => [
        `event: message_start\ndata: ${JSON.stringify({
          type: 'message_start',
          message: {
            id: 'msg_ant_2',
            type: 'message',
            role: 'assistant',
            model: 'gemini-4-neon-xhigh',
            content: [],
            stop_reason: null,
            usage: { input_tokens: 0, output_tokens: 0 },
          },
        })}\n\n`,
        `event: content_block_start\ndata: ${JSON.stringify({
          type: 'content_block_start',
          index: 0,
          content_block: { type: 'tool_use', id: 'call_ant_2', name: 'Grep', input: {} },
        })}\n\n`,
        `event: content_block_stop\ndata: ${JSON.stringify({ type: 'content_block_stop', index: 0 })}\n\n`,
        `event: message_delta\ndata: ${JSON.stringify({
          type: 'message_delta',
          delta: { stop_reason: 'tool_use', stop_sequence: null },
          usage: { output_tokens: 0 },
        })}\n\n`,
        `event: message_stop\ndata: ${JSON.stringify({ type: 'message_stop' })}\n\n`,
        `event: kin_provider_result\ndata: ${JSON.stringify({
          schema: 'kin_provider_result_v2',
          conversation_id: convId,
          native_session_hit: true,
          session_mode: 'reused',
          awaiting_tool_results: true,
          visible_output: true,
          provider_complete: true,
          finish_reason: 'tool_use',
          usage: { input_tokens: 0, output_tokens: 0, cache_read_input_tokens: 0, thinking_tokens: 0 },
        })}\n\n`,
      ],
      expectedMergedTool: 'Grep',
    },
    {
      name: 'openai-chat',
      url: '/v1/chat/completions',
      turn1Body: {
        model: 'gemini-4-neon-xhigh',
        stream: true,
        stream_options: { include_usage: true },
        tools: [
          { type: 'function', function: { name: 'Read', parameters: { type: 'object', properties: {} } } },
          { type: 'function', function: { name: 'Grep', parameters: { type: 'object', properties: {} } } },
        ],
        messages: [{ role: 'user', content: 'inspect repo' }],
      },
      turn2Body: {
        model: 'gemini-4-neon-xhigh',
        stream: true,
        stream_options: { include_usage: true },
        tools: [
          { type: 'function', function: { name: 'Read', parameters: { type: 'object', properties: {} } } },
          { type: 'function', function: { name: 'Grep', parameters: { type: 'object', properties: {} } } },
        ],
        messages: [
          { role: 'user', content: 'inspect repo' },
          {
            role: 'assistant',
            content: null,
            tool_calls: [{ id: 'call_chat_1', type: 'function', function: { name: 'Read', arguments: '{}' } }],
          },
          { role: 'tool', tool_call_id: 'call_chat_1', content: 'ok' },
        ],
      },
      turn1Frames: (convId) => [
        `data: ${JSON.stringify({
          id: 'chatcmpl_1',
          object: 'chat.completion.chunk',
          model: 'gemini-4-neon-xhigh',
          choices: [
            {
              index: 0,
              delta: {
                role: 'assistant',
                tool_calls: [
                  { index: 0, id: 'call_chat_1', type: 'function', function: { name: 'Read', arguments: '{}' } },
                ],
              },
              finish_reason: 'tool_calls',
            },
          ],
        })}\n\n`,
        `data: ${JSON.stringify({
          id: 'chatcmpl_1',
          object: 'chat.completion.chunk',
          model: 'gemini-4-neon-xhigh',
          choices: [],
          usage: { prompt_tokens: 1500, completion_tokens: 80, total_tokens: 1580 },
        })}\n\n`,
        'data: [DONE]\n\n',
        `event: kin_provider_result\ndata: ${JSON.stringify({
          schema: 'kin_provider_result_v2',
          conversation_id: convId,
          native_session_hit: false,
          session_mode: 'created',
          awaiting_tool_results: true,
          local_tool_drain: false,
          visible_output: true,
          provider_complete: true,
          finish_reason: 'tool_calls',
          usage: { input_tokens: 1500, output_tokens: 80, cache_read_input_tokens: 0, thinking_tokens: 0 },
        })}\n\n`,
      ],
      turn2Frames: (convId) => [
        `data: ${JSON.stringify({
          id: 'chatcmpl_2',
          object: 'chat.completion.chunk',
          model: 'gemini-4-neon-xhigh',
          choices: [
            {
              index: 0,
              delta: {
                role: 'assistant',
                tool_calls: [
                  { index: 0, id: 'call_chat_2', type: 'function', function: { name: 'Grep', arguments: '{}' } },
                ],
              },
              finish_reason: 'tool_calls',
            },
          ],
        })}\n\n`,
        'data: [DONE]\n\n',
        `event: kin_provider_result\ndata: ${JSON.stringify({
          schema: 'kin_provider_result_v2',
          conversation_id: convId,
          native_session_hit: true,
          session_mode: 'reused',
          awaiting_tool_results: true,
          local_tool_drain: true,
          visible_output: true,
          provider_complete: true,
          finish_reason: 'tool_calls',
          usage: { input_tokens: 0, output_tokens: 0, cache_read_input_tokens: 0, thinking_tokens: 0 },
        })}\n\n`,
      ],
      expectedMergedTool: 'Grep',
    },
    {
      name: 'openai-responses',
      url: '/v1/responses',
      turn1Body: {
        model: 'gemini-4-neon-xhigh',
        stream: true,
        tools: [
          { type: 'function', name: 'Read', parameters: { type: 'object', properties: {} } },
          { type: 'function', name: 'Grep', parameters: { type: 'object', properties: {} } },
        ],
        input: [{ type: 'message', role: 'user', content: [{ type: 'input_text', text: 'inspect repo' }] }],
      },
      turn2Body: {
        model: 'gemini-4-neon-xhigh',
        stream: true,
        tools: [
          { type: 'function', name: 'Read', parameters: { type: 'object', properties: {} } },
          { type: 'function', name: 'Grep', parameters: { type: 'object', properties: {} } },
        ],
        input: [
          { type: 'message', role: 'user', content: [{ type: 'input_text', text: 'inspect repo' }] },
          { type: 'function_call', call_id: 'call_resp_1', name: 'Read', arguments: '{}' },
          { type: 'function_call_output', call_id: 'call_resp_1', output: 'ok' },
        ],
      },
      turn1Frames: (convId) => [
        `event: response.created\ndata: ${JSON.stringify({
          type: 'response.created',
          response: {
            id: 'resp_1',
            object: 'response',
            status: 'in_progress',
            model: 'gemini-4-neon-xhigh',
            output: [],
          },
        })}\n\n`,
        `event: response.output_item.done\ndata: ${JSON.stringify({
          type: 'response.output_item.done',
          output_index: 0,
          item: {
            id: 'fc_1',
            type: 'function_call',
            status: 'completed',
            call_id: 'call_resp_1',
            name: 'Read',
            arguments: '{}',
          },
        })}\n\n`,
        `event: response.completed\ndata: ${JSON.stringify({
          type: 'response.completed',
          response: {
            id: 'resp_1',
            object: 'response',
            status: 'completed',
            model: 'gemini-4-neon-xhigh',
            output: [
              {
                id: 'fc_1',
                type: 'function_call',
                status: 'completed',
                call_id: 'call_resp_1',
                name: 'Read',
                arguments: '{}',
              },
            ],
            usage: { input_tokens: 1800, output_tokens: 70, total_tokens: 1870 },
          },
        })}\n\n`,
        `event: kin_provider_result\ndata: ${JSON.stringify({
          schema: 'kin_provider_result_v2',
          conversation_id: convId,
          native_session_hit: false,
          session_mode: 'created',
          response_id: 'resp_1',
          awaiting_tool_results: true,
          local_tool_drain: false,
          visible_output: true,
          provider_complete: true,
          finish_reason: 'STOP',
          usage: { input_tokens: 1800, output_tokens: 70, cache_read_input_tokens: 0, thinking_tokens: 0 },
        })}\n\n`,
      ],
      turn2Frames: (convId) => [
        `event: response.created\ndata: ${JSON.stringify({
          type: 'response.created',
          response: {
            id: 'resp_2',
            object: 'response',
            status: 'in_progress',
            model: 'gemini-4-neon-xhigh',
            output: [],
          },
        })}\n\n`,
        `event: response.output_item.done\ndata: ${JSON.stringify({
          type: 'response.output_item.done',
          output_index: 0,
          item: {
            id: 'fc_2',
            type: 'function_call',
            status: 'completed',
            call_id: 'call_resp_2',
            name: 'Grep',
            arguments: '{}',
          },
        })}\n\n`,
        `event: response.completed\ndata: ${JSON.stringify({
          type: 'response.completed',
          response: {
            id: 'resp_2',
            object: 'response',
            status: 'completed',
            model: 'gemini-4-neon-xhigh',
            output: [
              {
                id: 'fc_2',
                type: 'function_call',
                status: 'completed',
                call_id: 'call_resp_2',
                name: 'Grep',
                arguments: '{}',
              },
            ],
            usage: { input_tokens: 0, output_tokens: 0, total_tokens: 0 },
          },
        })}\n\n`,
        `event: kin_provider_result\ndata: ${JSON.stringify({
          schema: 'kin_provider_result_v2',
          conversation_id: convId,
          native_session_hit: true,
          session_mode: 'reused',
          response_id: 'resp_2',
          awaiting_tool_results: true,
          local_tool_drain: true,
          visible_output: true,
          provider_complete: true,
          finish_reason: 'STOP',
          usage: { input_tokens: 0, output_tokens: 0, cache_read_input_tokens: 0, thinking_tokens: 0 },
        })}\n\n`,
      ],
      expectedMergedTool: 'Grep',
    },
    {
      name: 'gemini',
      url: '/v1beta/models/gemini-4-neon-xhigh:streamGenerateContent?alt=sse',
      turn1Body: {
        tools: [{ functionDeclarations: [{ name: 'Read' }, { name: 'Grep' }] }],
        contents: [{ role: 'user', parts: [{ text: 'inspect repo' }] }],
      },
      turn2Body: {
        tools: [{ functionDeclarations: [{ name: 'Read' }, { name: 'Grep' }] }],
        contents: [
          { role: 'user', parts: [{ text: 'inspect repo' }] },
          { role: 'model', parts: [{ functionCall: { id: 'call_gem_1', name: 'Read', args: {} } }] },
          { role: 'user', parts: [{ functionResponse: { id: 'call_gem_1', name: 'Read', response: { ok: true } } }] },
        ],
      },
      turn1Frames: (convId) => [
        `data: ${JSON.stringify({
          candidates: [
            {
              index: 0,
              content: { role: 'model', parts: [{ functionCall: { id: 'call_gem_1', name: 'Read', args: {} } }] },
              finishReason: 'STOP',
            },
          ],
          modelVersion: 'gemini-4-neon',
          usageMetadata: { promptTokenCount: 2000, candidatesTokenCount: 60, totalTokenCount: 2060 },
          craggeminiMeta: { conversation_id: convId, awaiting_tool_results: true },
        })}\n\n`,
      ],
      // Turn 2 echoes `modelVersion` (would previously fail `!collected.providerModelVersion`), plus explicit `local_tool_drain: true`.
      turn2Frames: (convId) => [
        `data: ${JSON.stringify({
          candidates: [
            {
              index: 0,
              content: { role: 'model', parts: [{ functionCall: { id: 'call_gem_2', name: 'Grep', args: {} } }] },
              finishReason: 'STOP',
            },
          ],
          modelVersion: 'gemini-4-neon',
          craggeminiMeta: { conversation_id: convId, awaiting_tool_results: true, local_tool_drain: true },
        })}\n\n`,
      ],
      expectedMergedTool: 'Grep',
    },
  ]

  for (const proto of protocols) {
    await t.test(
      `${proto.name} folds 0-token tool continuation into parent row and hydrates toolContinuations`,
      async () => {
        const store = await tmpLogStore('normal')
        t.after(() => {
          store.db.close()
          fs.rmSync(store.dataDir, { recursive: true, force: true })
        })
        const convId = 'cs_0123456789abcdef01234567'
        let callCount = 0
        const scheduler = createGeminiScheduler({
          schedulerRuntime: createMockSchedulerRuntime(),
          directClient: {
            resolveTarget: async () => ({
              protocolCapabilities: {
                internal_wire_protocols: ['raw', 'anthropic', 'gemini', 'openai-responses', 'openai-chat'],
                provider_result_v2: true,
              },
            }),
            openDirectStream: async () => {
              callCount += 1
              const frames = callCount === 1 ? proto.turn1Frames(convId) : proto.turn2Frames(convId)
              return {
                ok: true,
                res: delayedSseResponse(frames.map((data) => ({ delayMs: 8, data }))),
              }
            },
            cancelDirectTurn: async () => {},
            invalidate() {},
          },
          callHost: async (op) => {
            if (op === 'list')
              return {
                payload_state: 'installed',
                environments: [
                  {
                    id: `env-${proto.name}-1`,
                    proxy_id: 'px-1',
                    auth_state: 'authorized',
                    auth_method: 'oauth',
                    models_discovered: true,
                    models: ['gemini-4-neon-xhigh'],
                    capabilities: [...FULL_GEMINI_CAPABILITIES],
                  },
                ],
              }
            if (op === 'get') return { id: `env-${proto.name}-1`, proxy_id: 'px-1', auth_method: 'oauth' }
            throw new Error(`unexpected op ${op}`)
          },
          callHostStream: async () => {
            throw new Error('expected direct passthrough stream')
          },
          resolveProxy: () => 'socks5h://192.0.2.10:1080',
        })
        const handler = createGeminiPublicHandler({
          json: jsonResponder,
          readBody: async () => ({}),
          scheduler,
          requestLog: store,
          groupsRepo: { rateMultiplier: () => 1 },
        })

        const res1 = makeRes()
        await handler(makeReq({ url: proto.url, body: proto.turn1Body }), res1)
        assert.equal(res1.statusCode, 200)

        const res2 = makeRes()
        await handler(makeReq({ url: proto.url, body: proto.turn2Body }), res2)
        assert.equal(res2.statusCode, 200)

        // Exactly 1 parent row in usage_logs — zero standalone 0-token row!
        const rows = store.db.prepare('SELECT request_id, log_mode, input_tokens, output_tokens FROM usage_logs').all()
        assert.equal(rows.length, 1, `${proto.name}: 0-token tool continuation must fold into parent row`)
        assert.equal(rows[0].log_mode, 'normal')
        assert.ok(rows[0].input_tokens > 0)

        // UsageLogsView surfaces folded toolContinuations on the parent row even in normal mode.
        const view = new UsageLogsView(store.db)
        const batch = view.listBatch({ limit: 10 })
        assert.equal(batch.logs.length, 1)
        assert.equal(batch.logs[0].requestId, rows[0].request_id)
        assert.equal(batch.logs[0].toolContinuations?.length, 1)
        assert.deepEqual(batch.logs[0].toolContinuations[0].tools, [proto.expectedMergedTool])
        assert.equal(batch.logs[0].toolContinuations[0].conversationId, convId)
      },
    )
  }

  await t.test(
    'gemini ID-less functionCall/functionResponse chains fold multiple 0-token drains into parent row and clear on stop',
    async () => {
      const store = await tmpLogStore('normal')
      t.after(() => {
        store.db.close()
        fs.rmSync(store.dataDir, { recursive: true, force: true })
      })
      const convId = 'cs_1e0b4bf6f3bb1df4d6e9b6be'
      const tools = [
        { functionDeclarations: [{ name: 'edit', description: 'edit file', parameters: { type: 'object' } }] },
      ]
      let callCount = 0
      const scheduler = createGeminiScheduler({
        schedulerRuntime: createMockSchedulerRuntime(),
        directClient: {
          resolveTarget: async () => ({
            protocolCapabilities: {
              internal_wire_protocols: ['raw', 'anthropic', 'gemini', 'openai-responses', 'openai-chat'],
              provider_result_v2: true,
            },
          }),
          openDirectStream: async () => {
            callCount += 1
            if (callCount === 1) {
              return {
                ok: true,
                res: delayedSseResponse([
                  {
                    delayMs: 8,
                    data: `data: ${JSON.stringify({
                      candidates: [
                        {
                          index: 0,
                          content: {
                            role: 'model',
                            parts: [
                              {
                                functionCall: {
                                  id: 'call_28eb8f53f846495fb3fbba71db9574d2',
                                  name: 'edit',
                                  args: { p: 'a' },
                                },
                              },
                            ],
                          },
                          finishReason: 'STOP',
                        },
                      ],
                      usageMetadata: { promptTokenCount: 3299, candidatesTokenCount: 2399, totalTokenCount: 5698 },
                      craggeminiMeta: { conversation_id: convId, awaiting_tool_results: true },
                    })}\n\n`,
                  },
                ]),
              }
            }
            if (callCount === 2) {
              // 0.6.6-like 0-token drain (no local_tool_drain flag, no modelVersion)
              return {
                ok: true,
                res: delayedSseResponse([
                  {
                    delayMs: 8,
                    data: `data: ${JSON.stringify({
                      candidates: [
                        {
                          index: 0,
                          content: {
                            role: 'model',
                            parts: [
                              {
                                functionCall: {
                                  id: 'call_f98c614b4efa49c9b77a550c842c4c9a',
                                  name: 'edit',
                                  args: { p: 'b' },
                                },
                              },
                            ],
                          },
                          finishReason: 'STOP',
                        },
                      ],
                      craggeminiMeta: { conversation_id: convId, awaiting_tool_results: true },
                    })}\n\n`,
                  },
                ]),
              }
            }
            if (callCount === 3) {
              // 0.6.7-like chained 2nd 0-token drain (echoes modelVersion + explicit local_tool_drain)
              return {
                ok: true,
                res: delayedSseResponse([
                  {
                    delayMs: 8,
                    data: `data: ${JSON.stringify({
                      candidates: [
                        {
                          index: 0,
                          content: {
                            role: 'model',
                            parts: [
                              {
                                functionCall: {
                                  id: 'call_6bb8cc5d5cd54d55be10159ae32fc89d',
                                  name: 'edit',
                                  args: { p: 'c' },
                                },
                              },
                            ],
                          },
                          finishReason: 'STOP',
                        },
                      ],
                      modelVersion: 'gemini-4-neon-high',
                      craggeminiMeta: { conversation_id: convId, awaiting_tool_results: true, local_tool_drain: true },
                    })}\n\n`,
                  },
                ]),
              }
            }
            if (callCount === 4) {
              // Final non-tool answer clears conversationId continuation binding
              return {
                ok: true,
                res: delayedSseResponse([
                  {
                    delayMs: 8,
                    data: `data: ${JSON.stringify({
                      candidates: [
                        {
                          index: 0,
                          content: { role: 'model', parts: [{ text: 'All edits applied.' }] },
                          finishReason: 'STOP',
                        },
                      ],
                      usageMetadata: { promptTokenCount: 3691, candidatesTokenCount: 262, totalTokenCount: 3953 },
                      craggeminiMeta: { conversation_id: convId, awaiting_tool_results: false },
                    })}\n\n`,
                  },
                ]),
              }
            }
            // Turn 5 after stop must NOT falsely fold into Turn 1 or Turn 4
            return {
              ok: true,
              res: delayedSseResponse([
                {
                  delayMs: 8,
                  data: `data: ${JSON.stringify({
                    candidates: [
                      {
                        index: 0,
                        content: {
                          role: 'model',
                          parts: [{ functionCall: { id: 'call_after_stop', name: 'edit', args: { p: 'd' } } }],
                        },
                        finishReason: 'STOP',
                      },
                    ],
                    craggeminiMeta: { conversation_id: convId, awaiting_tool_results: true, local_tool_drain: true },
                  })}\n\n`,
                },
              ]),
            }
          },
          cancelDirectTurn: async () => {},
          invalidate() {},
        },
        callHost: async (op) => {
          if (op === 'list')
            return {
              payload_state: 'installed',
              environments: [
                {
                  id: 'env-gemini-idless-1',
                  proxy_id: 'px-1',
                  auth_state: 'authorized',
                  auth_method: 'oauth',
                  models_discovered: true,
                  models: ['gemini-4-neon-xhigh'],
                  capabilities: [...FULL_GEMINI_CAPABILITIES],
                },
              ],
            }
          if (op === 'get') return { id: 'env-gemini-idless-1', proxy_id: 'px-1', auth_method: 'oauth' }
          throw new Error(`unexpected op ${op}`)
        },
        callHostStream: async () => {
          throw new Error('expected direct passthrough stream')
        },
        resolveProxy: () => 'socks5h://192.0.2.10:1080',
      })
      const handler = createGeminiPublicHandler({
        json: jsonResponder,
        readBody: async () => ({}),
        scheduler,
        requestLog: store,
        groupsRepo: { rateMultiplier: () => 1 },
      })

      const url = '/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse'
      const headers = { 'x-session-id': 'idless-go-sdk-session' }

      // Turn 1: initial request -> parent row
      const r1 = makeRes()
      await handler(
        makeReq({
          url,
          headers,
          body: { contents: [{ role: 'user', parts: [{ text: 'apply 3 edits' }] }], tools },
        }),
        r1,
      )
      assert.equal(r1.statusCode, 200)

      // Turn 2: Go SDK omits both functionCall.id and functionResponse.id -> must fold into Turn 1
      const r2 = makeRes()
      await handler(
        makeReq({
          url,
          headers,
          body: {
            contents: [
              { role: 'user', parts: [{ text: 'apply 3 edits' }] },
              { role: 'model', parts: [{ functionCall: { name: 'edit', args: { p: 'a' } } }] },
              { role: 'user', parts: [{ functionResponse: { name: 'edit', response: { ok: true } } }] },
            ],
            tools,
          },
        }),
        r2,
      )
      assert.equal(r2.statusCode, 200)

      // Turn 3: 2nd consecutive ID-less drain -> must ALSO fold into Turn 1
      const r3 = makeRes()
      await handler(
        makeReq({
          url,
          headers,
          body: {
            contents: [
              { role: 'user', parts: [{ text: 'apply 3 edits' }] },
              { role: 'model', parts: [{ functionCall: { name: 'edit', args: { p: 'a' } } }] },
              { role: 'user', parts: [{ functionResponse: { name: 'edit', response: { ok: true } } }] },
              { role: 'model', parts: [{ functionCall: { name: 'edit', args: { p: 'b' } } }] },
              { role: 'user', parts: [{ functionResponse: { name: 'edit', response: { ok: true } } }] },
            ],
            tools,
          },
        }),
        r3,
      )
      assert.equal(r3.statusCode, 200)

      // Turn 4: final answer with awaiting_tool_results=false -> standalone 2nd row, clears conv continuation
      const r4 = makeRes()
      await handler(
        makeReq({
          url,
          headers,
          body: {
            contents: [
              { role: 'user', parts: [{ text: 'apply 3 edits' }] },
              { role: 'model', parts: [{ functionCall: { name: 'edit', args: { p: 'c' } } }] },
              { role: 'user', parts: [{ functionResponse: { name: 'edit', response: { ok: true } } }] },
            ],
            tools,
          },
        }),
        r4,
      )
      assert.equal(r4.statusCode, 200)

      const rowsBefore5 = store.db
        .prepare('SELECT request_id, input_tokens, output_tokens FROM usage_logs ORDER BY created_at ASC')
        .all()
      assert.equal(rowsBefore5.length, 2, '2 consecutive ID-less 0-token drains must fold into Turn 1')

      const view = new UsageLogsView(store.db)
      const batch = view.listBatch({ limit: 10 })
      const parentRow = batch.logs.find((l) => l.requestId === rowsBefore5[0].request_id)
      const finalRow = batch.logs.find((l) => l.requestId === rowsBefore5[1].request_id)
      assert.equal(parentRow?.toolContinuations?.length, 2)
      assert.deepEqual(parentRow.toolContinuations[0].tools, ['edit'])
      assert.deepEqual(parentRow.toolContinuations[1].tools, ['edit'])
      assert.equal(finalRow?.toolContinuations, undefined)

      // Turn 5: after stop cleared the continuation binding, a subsequent 0-token turn must NOT fold into Turn 1/4
      const r5 = makeRes()
      await handler(
        makeReq({
          url,
          headers,
          body: {
            contents: [
              { role: 'user', parts: [{ text: 'apply 3 edits' }] },
              { role: 'model', parts: [{ functionCall: { name: 'edit', args: { p: 'd' } } }] },
              { role: 'user', parts: [{ functionResponse: { name: 'edit', response: { ok: true } } }] },
            ],
            tools,
          },
        }),
        r5,
      )
      assert.equal(r5.statusCode, 200)
      const rowsAfter5 = store.db.prepare('SELECT request_id FROM usage_logs').all()
      assert.equal(rowsAfter5.length, 3, 'post-stop turn must not fold into cleared continuation binding')
    },
  )
})

test('Gemini ultra effort logs requested reasoning_effort alongside actual dispatched effort (xhigh / clamped high)', async (t) => {
  const store = await tmpLogStore('normal')
  t.after(() => {
    store.db.close()
    fs.rmSync(store.dataDir, { recursive: true, force: true })
  })

  const dispatched = []
  let echoModel = 'gemini-4-hydrogen'
  const scheduler = createGeminiScheduler({
    schedulerRuntime: createMockSchedulerRuntime(),
    callHost: async (op) => {
      if (op === 'list') {
        return {
          payload_state: 'installed',
          environments: [
            {
              id: 'env-ultra',
              proxy_id: 'px-1',
              auth_state: 'authorized',
              auth_method: 'oauth',
              models_discovered: true,
              models: [
                'gemini-4-hydrogen-low',
                'gemini-4-hydrogen-medium',
                'gemini-4-hydrogen-high',
                'gemini-4-hydrogen-xhigh',
                'gemini-4-carbon-low',
                'gemini-4-carbon-medium',
                'gemini-4-carbon-high',
              ],
              capabilities: [...FULL_GEMINI_CAPABILITIES],
            },
          ],
        }
      }
      if (op === 'get') return { id: 'env-ultra', proxy_id: 'px-1', auth_method: 'oauth' }
      throw new Error(`unexpected op ${op}`)
    },
    callHostStream: async (_op, payload) => {
      dispatched.push(payload.model)
      return delayedSseResponse([
        `data: ${JSON.stringify({
          candidates: [{ content: { role: 'model', parts: [{ text: 'ok' }] }, finishReason: 'STOP' }],
          modelVersion: echoModel,
          usageMetadata: { promptTokenCount: 20, candidatesTokenCount: 5, thoughtsTokenCount: 15, totalTokenCount: 40 },
        })}\n\n`,
      ])
    },
    resolveProxy: () => 'socks5h://192.0.2.10:1080',
  })

  const handler = createGeminiPublicHandler({
    json: jsonResponder,
    readBody: async () => ({}),
    scheduler,
    requestLog: store,
    groupsRepo: { rateMultiplier: () => 1 },
    apiKeyStore: { users: { getById: () => ({ id: 9, role: 'admin' }) } },
  })

  // 1. gemini-4-hydrogen + ultra -> dispatched as gemini-4-hydrogen-xhigh even when upstream echoes bare modelVersion
  echoModel = 'gemini-4-hydrogen'
  const resHydrogen = makeRes()
  await handler(
    makeReq({
      url: '/v1/responses',
      body: {
        model: 'gemini-4-hydrogen',
        reasoning: { effort: 'ultra' },
        input: 'hi',
      },
    }),
    resHydrogen,
  )
  assert.equal(resHydrogen.statusCode, 200)

  // 2. gemini-4-carbon + ultra -> clamped to gemini-4-carbon-high
  echoModel = 'gemini-4-carbon'
  const resCarbon = makeRes()
  await handler(
    makeReq({
      url: '/v1/responses',
      body: {
        model: 'gemini-4-carbon',
        reasoning: { effort: 'ultra' },
        input: 'hi',
      },
    }),
    resCarbon,
  )
  assert.equal(resCarbon.statusCode, 200)

  assert.deepEqual(dispatched, ['gemini-4-hydrogen-xhigh', 'gemini-4-carbon-high'])

  const rows = store.db
    .prepare(
      'SELECT model, upstream_model, reasoning_effort, actual_reasoning_effort FROM usage_logs ORDER BY created_at ASC, ctid ASC',
    )
    .all()
  assert.equal(rows.length, 2)
  assert.equal(rows[0].model, 'gemini-4-hydrogen')
  assert.equal(rows[0].upstream_model, 'gemini-4-hydrogen')
  assert.equal(rows[0].reasoning_effort, 'ultra')
  assert.equal(rows[0].actual_reasoning_effort, 'xhigh')

  assert.equal(rows[1].model, 'gemini-4-carbon')
  assert.equal(rows[1].upstream_model, 'gemini-4-carbon')
  assert.equal(rows[1].reasoning_effort, 'ultra')
  assert.equal(rows[1].actual_reasoning_effort, 'high')

  const viewLogs = new UsageLogsView(store.db).listBatch({ limit: 5 }).logs
  const hydrogenView = viewLogs.find((r) => r.model === 'gemini-4-hydrogen')
  const carbonView = viewLogs.find((r) => r.model === 'gemini-4-carbon')
  assert.equal(hydrogenView?.reasoningEffort, 'ultra')
  assert.equal(hydrogenView?.actualReasoningEffort, 'xhigh')
  assert.equal(carbonView?.reasoningEffort, 'ultra')
  assert.equal(carbonView?.actualReasoningEffort, 'high')
})
