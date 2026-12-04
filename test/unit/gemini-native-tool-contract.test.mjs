import { createGeminiInferenceEvidence } from '../../src/lib/gemini/inference-evidence.mjs'
import assert from 'node:assert/strict'
import { createHook } from 'node:async_hooks'
import { EventEmitter } from 'node:events'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { Readable } from 'node:stream'
import { DatabaseSync } from 'node:sqlite'
import { setImmediate as immediate } from 'node:timers/promises'
import test from 'node:test'
import { RequestLogStore } from '../../src/lib/admin/request-log.mjs'
import { sanitizeErrorDetailsForLog } from '../../src/lib/core/errors.mjs'
import { applyMigrations } from '../../src/lib/db/database.mjs'
import { RequestAttemptsRepo } from '../../src/lib/db/repos/request-attempts-repo.mjs'
import { createGeminiPublicHandler } from '../../src/lib/gemini/routes.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'
import { mapCragWorkerError } from '../../src/lib/gemini/direct-client.mjs'
import { createGeminiSlotPrefs } from '../../src/lib/gemini/slot-prefs.mjs'
import { readBody } from '../../src/lib/http/respond.mjs'
import {
  FULL_GEMINI_CAPABILITIES,
  buildGeminiRequest,
  createGeminiCollector,
  createGeminiEventDecoder,
  createGeminiRestoreTransform,
  parseInboundToGemini,
} from '../../src/lib/protocol/gemini-convert.mjs'
import { createSchedulerRuntime } from '../../src/lib/scheduler/scheduler-runtime.mjs'
import { SchedulerApiError, SchedulerUnavailableError } from '../../src/lib/transport/scheduler-client.mjs'
import { createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'
const model = 'gemini-4-neon-xhigh'
const frame = (body) => `data: ${JSON.stringify(body)}\n\n`

// Real timers and an open Readable model a bridge that sends headers, then
// stays connected. The abort is only a test safety net for the unfixed baseline.
function silenceFixture(t, { native, plan, end = true, idle = 200, firstByte = idle, grace = 20 } = {}) {
  const controller = new AbortController()
  const releases = []
  const runtime = createMockSchedulerRuntime({ onRelease: ({ payload }) => releases.push(payload) })
  let openedAt
  let lastByteAt
  let transportDestroys = 0
  let response
  const f = fixture({
    native,
    runtime,
    onCancel: () => response?.destroy(),
    streamSilenceGraceMs: grace,
    getRoutingConfig: () => ({
      gemini: {
        pool: { idle_timeout_ms: idle, first_byte_timeout_ms: firstByte },
        failover: { max_account_switches: 0 },
      },
      failover: { max_same_account_retries: 0 },
    }),
    responseFactory: () => {
      const timers = []
      openedAt = Date.now()
      response = new Readable({
        read() {},
        destroy(err, cb) {
          transportDestroys++
          for (const timer of timers) clearTimeout(timer)
          cb(err)
        },
      })
      for (const [delay, bytes] of plan) {
        timers.push(
          setTimeout(() => {
            lastByteAt = Date.now()
            response.push(bytes)
          }, delay),
        )
      }
      if (end) timers.push(setTimeout(() => response.push(null), (plan.at(-1)?.[0] || 0) + 5))
      return response
    },
  })
  const safety = setTimeout(() => controller.abort(new Error('test safety deadline: stream remained open')), 1800)
  const schedulerTimers = new Map()
  const recordedTimers = []
  const hook = createHook({
    init: function initSchedulerTimer(id, type, _trigger, resource) {
      if (type !== 'Timeout') return
      const trace = {}
      Error.captureStackTrace(trace, initSchedulerTimer)
      const caller = trace.stack.split('\n').find((line) => line.includes('file://'))
      if (caller?.includes('/gemini/scheduler.mjs:')) {
        schedulerTimers.set(id, resource)
        recordedTimers.push(resource)
      }
    },
    destroy(id) {
      schedulerTimers.delete(id)
    },
  }).enable()
  t.after(async () => {
    clearTimeout(safety)
    controller.abort()
    for (const response of f.responses) response.destroy()
    await immediate()
    hook.disable()
    assert.equal(schedulerTimers.size, 0, 'all scheduler timers must be cleared on reader exit')
    assert.ok(
      recordedTimers.every((timer) => timer.hasRef()),
      'scheduler timers must stay ref-ed',
    )
  })
  return {
    ...f,
    releases,
    controller,
    elapsed: () => Date.now() - openedAt,
    silence: () => Date.now() - (lastByteAt || openedAt),
    transportDestroys: () => transportDestroys,
    run: (opts = {}) =>
      f.scheduler.stream({
        model,
        inboundProtocol: 'gemini',
        rawInboundBody: { model, contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
        geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
        wantStream: false,
        signal: controller.signal,
        ...opts,
      }),
    cancellations: () => f.cancellations,
  }
}

const silenceText = frame({ candidates: [{ content: { parts: [{ text: 'x' }] } }] })
const silenceDone = frame({
  candidates: [{ content: { parts: [{ text: 'done' }] }, finishReason: 'STOP' }],
  usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 },
})

for (const native of [false, true]) {
  test(`silence watchdog destroys stalled response and releases once (native=${native})`, async (t) => {
    const f = silenceFixture(t, { native, plan: [[0, silenceText]], end: false })
    await assert.rejects(f.run(), (err) => {
      assert.equal(err.status, 504)
      assert.equal(err.code, 'gemini_inference_timeout')
      assert.equal(err.upstreamReason, 'idle_timeout')
      assert.equal(err.upstreamStatus, 504)
      assert.equal(err.workerCode, 'idle_timeout')
      return true
    })
    assert.ok(f.silence() >= 220, `fired before idle + grace: ${f.silence()}ms`)
    assert.ok(f.silence() < 700, `stalled for ${f.silence()}ms`)
    assert.equal(f.responses[0].destroyed, true, 'stalled response must be destroyed')
    assert.equal(f.transportDestroys(), 1)
    assert.equal(f.cancellations(), 1)
    assert.equal(f.releases.length, 1)
    assert.equal(f.releases[0].outcome, 'timeout')
    assert.equal(f.releases[0].http_status, 504)
    assert.equal(f.releases[0].error_class, 'timeout')
    assert.equal(f.scheduler.inflightOf('env-validation'), 0)
  })

  test(`silence watchdog allows active stream beyond three idle windows (native=${native})`, async (t) => {
    const plan = Array.from({ length: 9 }, (_, i) => [i * 80, silenceText])
    plan.push([720, silenceDone])
    const f = silenceFixture(t, { native, plan })
    const result = await f.run()
    assert.equal(result.text, 'xxxxxxxxxdone')
    assert.equal(result.usage.output_tokens, 5)
    assert.ok(f.elapsed() > 600)
    assert.equal(f.cancellations(), 0)
    assert.equal(f.releases.length, 1)
    assert.equal(f.releases[0].outcome, 'ok')
  })

  test(`silence watchdog counts comment keepalives as activity (native=${native})`, async (t) => {
    const plan = Array.from({ length: 8 }, (_, i) => [i * 80, ': keepalive\n\n'])
    plan.push([640, silenceDone])
    const f = silenceFixture(t, { native, plan })
    const result = await f.run()
    assert.equal(result.text, 'done')
    assert.ok(f.elapsed() > 400)
    assert.equal(f.cancellations(), 0)
    assert.equal(f.releases.length, 1)
  })

  test(`silence watchdog includes first-byte policy before first chunk (native=${native})`, async (t) => {
    const f = silenceFixture(t, { native, plan: [[280, silenceDone]], idle: 100, firstByte: 400 })
    assert.equal((await f.run()).text, 'done')
    assert.ok(f.elapsed() >= 280)
  })

  test(`silence watchdog bounds headers-only silence (native=${native})`, async (t) => {
    const f = silenceFixture(t, { native, plan: [], end: false, idle: 100, firstByte: 300 })
    await assert.rejects(f.run(), { status: 504, code: 'gemini_inference_timeout', upstreamReason: 'idle_timeout' })
    assert.ok(f.elapsed() >= 320)
    assert.ok(f.elapsed() < 800)
    assert.equal(f.responses[0].destroyed, true)
    assert.equal(f.releases.length, 1)
  })

  test(`silence watchdog yields to payload idle error during grace (native=${native})`, async (t) => {
    const payloadError = frame({
      error: {
        code: 504,
        status: 'idle_timeout',
        message: 'payload idle deadline',
        details: [{ '@type': 'type.googleapis.com/google.rpc.ErrorInfo', reason: 'idle_timeout' }],
      },
    })
    const f = silenceFixture(t, {
      native,
      plan: [
        [0, silenceText],
        [220, payloadError],
      ],
      grace: 80,
    })
    await assert.rejects(f.run(), {
      status: 504,
      code: 'gemini_inference_timeout',
      message: 'payload idle deadline',
      upstreamStatus: 504,
      upstreamReason: 'idle_timeout',
      workerCode: 'idle_timeout',
    })
    assert.equal(f.releases.length, 1)
    assert.equal(f.releases[0].error_class, 'timeout')
  })

  test(`silence watchdog clears on client abort (native=${native})`, async (t) => {
    const f = silenceFixture(t, { native, plan: [[0, silenceText]], end: false })
    const abort = setTimeout(() => f.controller.abort(new Error('client cancelled')), 50)
    try {
      await assert.rejects(f.run(), { code: 'ERR_STREAM_PREMATURE_CLOSE' })
    } finally {
      clearTimeout(abort)
    }
    assert.equal(f.responses[0].destroyed, true)
    assert.equal(f.releases.length, 1)
    assert.equal(f.releases[0].outcome, 'aborted')
  })

  test(`silence watchdog clears on intentional early stop (native=${native})`, async (t) => {
    const f = silenceFixture(t, {
      native,
      plan: [[0, frame({ candidates: [{ content: { parts: [{ text: 'abcdefgh' }] } }] })]],
      end: false,
    })
    const result = await f.run({ restoreContext: { maxOutputTokens: 1 } })
    assert.equal(result.stopReason, 'length')
    assert.equal(f.responses[0].destroyed, true)
    assert.equal(f.cancellations(), 1)
    assert.equal(f.releases.length, 1)
  })
}

function fixture({
  frames = [],
  runtime = createMockSchedulerRuntime(),
  bodyReader = readBody,
  requestLog,
  slotPrefs,
  envIds = ['env-validation'],
  poolScheduler,
  attemptsRepo,
  apiKeyStore,
  getRoutingConfig,
  native = false,
  providerResultCapability = true,
  inferenceEvidence,
  onDispatch,
  responseHeaders = {},
  responseStatus = 200,
  directOutcome,
  responseFactory = () => Readable.from(frames),
  streamSilenceGraceMs,
  thinkingCommitGraceMs,
  onCancel,
} = {}) {
  let calls = 0
  let cancellations = 0
  const logs = []
  const directCalls = []
  const responses = []
  const openStream = () => {
    calls++
    onDispatch?.(scheduler.inflightOf(envIds[0]))
    const response = Object.assign(responseFactory(calls), {
      statusCode: responseStatus,
      headers: { 'content-type': 'text/event-stream', ...responseHeaders },
    })
    responses.push(response)
    return response
  }
  const scheduler = createGeminiScheduler({
    schedulerRuntime: runtime,
    apiKeyStore,
    directClient: native
      ? {
          resolveTarget: async () => ({
            protocolCapabilities: {
              internal_wire_protocols: ['raw', 'anthropic', 'gemini', 'openai-responses', 'openai-chat'],
              provider_result_v2: providerResultCapability,
            },
          }),
          openDirectStream: async (_target, opts) => {
            directCalls.push(opts)
            if (directOutcome) return directOutcome()
            return { ok: true, res: openStream() }
          },
          cancelDirectTurn: async () => {
            cancellations++
            onCancel?.()
          },
          invalidate() {},
        }
      : undefined,
    slotPrefs,
    inferenceEvidence,
    poolScheduler,
    attemptsRepo,
    getRoutingConfig,
    streamSilenceGraceMs,
    ...(thinkingCommitGraceMs !== undefined ? { thinkingCommitGraceMs } : {}),
    callHost: async (op, args) => {
      const env = {
        id: args?.id || envIds[0],
        inference_binding: 'a'.repeat(64),
        proxy_id: 'px',
        auth_method: 'oauth',
        auth_state: 'authorized',
        models_discovered: true,
        models: [model],
        capabilities: [...FULL_GEMINI_CAPABILITIES],
      }
      if (op === 'list') return { payload_state: 'installed', environments: envIds.map((id) => ({ ...env, id })) }
      if (op === 'get') return env
      if (op === 'infer-cancel') {
        cancellations++
        onCancel?.()
        return { cancelled: true }
      }
      throw new Error(`unexpected host operation: ${op}`)
    },
    callHostStream: async () => openStream(),
    resolveProxy: () => 'socks5h://192.0.2.1:1080',
  })
  const handler = createGeminiPublicHandler({
    scheduler,
    readBody: bodyReader,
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
    directCalls,
    scheduler,
    handler,
    responses,
    get cancellations() {
      return cancellations
    },
    get calls() {
      return calls
    },
    async call(body, { path = '/v1/responses', raw, onWrite } = {}) {
      const req = Object.assign(raw === undefined ? new EventEmitter() : Readable.from([raw]), {
        method: 'POST',
        url: path,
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
        onWrite?.(String(data), res.chunks.join(''), req, res)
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

function nativeRequest(protocol, stream, choice = 'auto') {
  const names = ['Read-file.v2', 'Other']
  if (protocol === 'anthropic')
    return {
      path: '/v1/messages',
      body: {
        model,
        stream,
        max_tokens: 100,
        tools: names.map((name) => ({ name, input_schema: { type: 'object' } })),
        tool_choice:
          choice === 'named' ? { type: 'tool', name: names[0] } : { type: choice === 'required' ? 'any' : choice },
        messages: [
          { role: 'user', content: 'check' },
          { role: 'assistant', content: [{ type: 'tool_use', id: 'old', name: 'HistoryOnly', input: {} }] },
          { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'old', content: 'old result' }] },
        ],
      },
    }
  return {
    path: `/v1beta/models/${model}:${stream ? 'streamGenerateContent?alt=sse' : 'generateContent'}`,
    body: {
      tools: [{ functionDeclarations: names.map((name) => ({ name, parameters: { type: 'object' } })) }],
      toolConfig: {
        functionCallingConfig: {
          mode: choice === 'none' ? 'NONE' : choice === 'auto' ? 'AUTO' : 'ANY',
          ...(choice === 'named' ? { allowedFunctionNames: [names[0]] } : {}),
        },
      },
      contents: [
        { role: 'user', parts: [{ text: 'check' }] },
        {
          role: 'model',
          parts: [{ functionCall: { name: 'HistoryOnly', args: {} }, thoughtSignature: 'history-signature' }],
        },
        { role: 'user', parts: [{ functionResponse: { name: 'HistoryOnly', response: { output: 'old result' } } }] },
      ],
    },
  }
}

function nativeFrames(protocol, { name = null, text = null, length = false } = {}) {
  if (protocol === 'gemini')
    return [
      frame({
        candidates: [
          {
            content: {
              role: 'model',
              parts: name
                ? [
                    {
                      functionCall: { id: 'call_valid', name, args: { path: '/tmp/test' } },
                      thoughtSignature: 'native-signature',
                    },
                  ]
                : text
                  ? [{ text }]
                  : [],
            },
            finishReason: length ? 'MAX_TOKENS' : 'STOP',
          },
        ],
        usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 },
      }),
    ]
  const event = (type, data = {}) => `event: ${type}\ndata: ${JSON.stringify({ type, ...data })}\n\n`
  return [
    event('message_start', { message: { id: 'msg_native', model, usage: { input_tokens: 10, output_tokens: 5 } } }),
    ...(name
      ? [
          event('content_block_start', { index: 0, content_block: { type: 'thinking', thinking: 'considering' } }),
          event('content_block_delta', { index: 0, delta: { type: 'signature_delta', signature: 'native-signature' } }),
          event('content_block_stop', { index: 0 }),
          event('content_block_start', {
            index: 1,
            content_block: { type: 'tool_use', id: 'call_valid', name, input: { path: '/tmp/test' } },
          }),
          event('content_block_stop', { index: 1 }),
        ]
      : text
        ? [
            event('content_block_start', { index: 0, content_block: { type: 'text', text } }),
            event('content_block_stop', { index: 0 }),
          ]
        : []),
    event('message_delta', {
      delta: { stop_reason: length ? 'max_tokens' : name ? 'tool_use' : 'end_turn' },
      usage: { output_tokens: 5 },
    }),
    event('message_stop'),
  ]
}

for (const protocol of ['anthropic', 'gemini']) {
  for (const stream of [false, true]) {
    test(`native ${protocol} tool contract rejects invalid output (stream=${stream})`, async () => {
      for (const [choice, output, reason] of [
        ['required', { text: 'answer without tool' }, null],
        ['required', {}, null],
        ['named', { text: 'answer without tool' }, null],
        ['auto', { name: 'HistoryOnly' }, 'undeclared_tool_call'],
        ['named', { name: 'Other' }, 'disallowed_tool_call'],
        ['none', { name: 'Read-file.v2' }, 'disallowed_tool_call'],
      ]) {
        const releases = []
        const f = fixture({
          native: true,
          frames: nativeFrames(protocol, output),
          getRoutingConfig: () => ({ gemini: { failover: { max_account_switches: 1 } } }),
          runtime: createMockSchedulerRuntime({ onRelease: ({ payload }) => releases.push(payload) }),
          poolScheduler: {
            unitCircuit: { recordFailure: () => assert.fail('local contract failure must not cool the node') },
          },
        })
        const req = nativeRequest(protocol, stream, choice)
        const res = await f.call(req.body, { path: req.path })
        assert.equal(res.status, stream && output.text && protocol === 'anthropic' ? 200 : 502, res.text)
        assert.match(res.text, reason ? /upstream_empty_stream/ : /gemini_tool_call_required/)
        if (output.name) assert.doesNotMatch(res.text, new RegExp(`"name":"${output.name}"`))
        assert.equal(f.directCalls[0].wireProtocol, protocol)
        assert.equal(f.calls, 1, 'local failure must not use same-account transient retry')
        assert.equal(releases.length, 1)
        assert.equal(releases[0].error_class, 'request_protocol')
        assert.equal(releases[0].http_status, 200)
        assert.equal(f.logs[0].final_state, 'failed')
        assert.equal(f.logs[0].usage.output_tokens, 5)
        assert.doesNotMatch(res.text, /event: message_stop|"finishReason":"STOP"/)
      }
    })

    test(`native ${protocol} preserves valid tools, signatures and token limits (stream=${stream})`, async () => {
      for (const [choice, output] of [
        ['named', { name: 'Read-file.v2' }],
        ['auto', { text: 'normal answer' }],
        ['required', { text: 'partial answer', length: true }],
      ]) {
        const frames = nativeFrames(protocol, output)
        const f = fixture({ native: true, frames })
        const req = nativeRequest(protocol, stream, choice)
        const res = await f.call(req.body, { path: req.path })
        assert.equal(res.status, 200, res.text)
        assert.equal(f.logs[0].final_state, 'verified')
        assert.equal(f.directCalls[0].wireProtocol, protocol)
        if (stream) assert.equal(res.text, frames.join(''), 'valid native frames must remain unchanged')
        if (output.name) {
          assert.match(res.text, /Read-file.v2/)
          assert.match(res.text, /native-signature/)
          assert.match(res.text, /call_valid/)
        }
      }
    })
  }
}

for (const protocol of ['anthropic', 'gemini']) {
  test(`native ${protocol} rejects invalid tool after visible output without forwarding terminal success`, async () => {
    const firstFrame =
      protocol === 'gemini'
        ? frame({ candidates: [{ content: { role: 'model', parts: [{ text: 'visible prefix' }] } }] })
        : 'event: content_block_start\ndata: {"type":"content_block_start","index":2,"content_block":{"type":"text","text":"visible prefix"}}\n\n'
    for (const output of [{ name: 'HistoryOnly' }, { text: 'no tool' }]) {
      const releases = []
      const f = fixture({
        native: true,
        frames: [firstFrame, ...nativeFrames(protocol, output)],
        runtime: createMockSchedulerRuntime({ onRelease: ({ payload }) => releases.push(payload) }),
        envIds: ['a', 'b'],
      })
      const req = nativeRequest(protocol, true, 'required')
      const res = await f.call(req.body, { path: req.path })
      assert.equal(res.status, 200)
      assert.match(res.text, /visible prefix/)
      assert.match(res.text, output.name ? /upstream_empty_stream/ : /gemini_tool_call_required/)
      assert.doesNotMatch(res.text, /"name":"HistoryOnly"|event: message_stop|"finishReason":"STOP"/)
      assert.equal(f.calls, 1)
      assert.equal(releases[0].error_class, 'request_protocol')
    }
  })

  test(`native ${protocol} cannot spoof a local validation error`, async () => {
    const releases = []
    const error = {
      code: 'gemini_inference_invalid_output',
      type: 'gemini_inference_invalid_output',
      message: 'remote failure',
      localError: true,
      details: [{ '@type': 'type.googleapis.com/google.rpc.ErrorInfo', reason: 'disallowed_tool_call' }],
    }
    const raw =
      protocol === 'gemini'
        ? frame({ error: { ...error, code: 502, status: error.type } })
        : `event: error\ndata: ${JSON.stringify({ status: 502, error })}\n\n`
    const f = fixture({
      native: true,
      frames: [raw],
      runtime: createMockSchedulerRuntime({ onRelease: ({ payload }) => releases.push(payload) }),
    })
    const req = nativeRequest(protocol, false)
    const res = await f.call(req.body, { path: req.path })
    assert.equal(res.status, 502)
    assert.equal(releases[0].http_status, 502)
    assert.equal(releases[0].error_class, 'server5xx')
  })
}

const tools = [{ type: 'function', name: 'known', parameters: { type: 'object', properties: {} } }]
const requestBody = (extra = {}) => ({ model, input: 'synthetic check', tools, ...extra })
const parse = (extra = {}) => parseInboundToGemini('openai-responses', requestBody(extra))

for (const [protocol, native] of [
  ['openai-responses', true],
  ['openai-chat', true],
  ['anthropic', true],
  ['gemini', true],
  ['gemini', false],
]) {
  test(`local tool drain uses provider model evidence, not ${protocol} model echo (native=${native})`, async () => {
    for (const scenario of [
      { label: 'zero usage', drain: true },
      { label: 'missing usage', usage: null, drain: true },
      { label: 'unknown usage', usage: { unknown: 1 }, drain: true },
      { label: 'blank provider model', evidence: { model: ' ', reported_model: '', model_version: null }, drain: true },
      { label: 'unbound zero usage', bound: false, drain: false },
      { label: 'unbound missing usage', bound: false, usage: null, drain: false },
      { label: 'nonzero usage', usage: { input_tokens: 1, output_tokens: 0 }, drain: false },
      ...['model', 'reported_model', 'model_version'].flatMap((key) => [
        { label: `body ${key}`, evidence: { [key]: 'provider-new-version' }, drain: false },
        { label: `header ${key}`, header: { [key]: 'provider-new-version' }, drain: false },
      ]),
      ...(protocol === 'gemini' ? [{ label: 'native modelVersion', modelVersion: model, drain: false }] : []),
    ]) {
      const completed = []
      const removed = []
      const convId = 'gc_abcdef0123456789abcdef01'
      const echoedModel = 'formatted-model-echo'
      const zeroUsage = { input_tokens: 0, output_tokens: 0, total_tokens: 0 }
      const f = fixture({
        native,
        attemptsRepo: {
          complete: (id) => completed.push(id),
          removeByRequestId: (id) => removed.push(id),
        },
        responseHeaders: scenario.header ? { 'x-kin-provider-result': JSON.stringify(scenario.header) } : {},
        responseFactory: (turn) => {
          const usage = turn === 1 ? { input_tokens: 10, output_tokens: 5 } : (scenario.usage ?? zeroUsage)
          const includeUsage = turn === 1 || scenario.usage !== null
          const callId = `call_${turn}`
          let frames
          if (protocol === 'openai-responses') {
            const response = { id: `resp_${turn}`, model: echoedModel }
            const tool = { type: 'function_call', id: `fc_${turn}`, call_id: callId, name: 'known', arguments: '{}' }
            frames = [
              frame({ type: 'response.created', response: { ...response, status: 'in_progress' } }),
              frame({ type: 'response.in_progress', response: { ...response, status: 'in_progress' } }),
              frame({
                type: 'response.completed',
                response: { ...response, status: 'completed', output: [tool], ...(includeUsage ? { usage } : {}) },
              }),
            ]
          } else if (protocol === 'openai-chat') {
            frames = [
              frame({
                id: `chat_${turn}`,
                model: echoedModel,
                choices: [
                  {
                    index: 0,
                    delta: {
                      tool_calls: [
                        { index: 0, id: callId, type: 'function', function: { name: 'known', arguments: '{}' } },
                      ],
                    },
                    finish_reason: 'tool_calls',
                  },
                ],
                ...(includeUsage
                  ? { usage: { prompt_tokens: usage.input_tokens, completion_tokens: usage.output_tokens } }
                  : {}),
              }),
              'data: [DONE]\n\n',
            ]
          } else if (protocol === 'anthropic') {
            const event = (type, data = {}) => `event: ${type}\ndata: ${JSON.stringify({ type, ...data })}\n\n`
            frames = [
              event('message_start', {
                message: { id: `msg_${turn}`, model: echoedModel, ...(includeUsage ? { usage } : {}) },
              }),
              event('content_block_start', {
                index: 0,
                content_block: { type: 'tool_use', id: callId, name: 'known', input: {} },
              }),
              event('content_block_stop', { index: 0 }),
              event('message_delta', { delta: { stop_reason: 'tool_use' } }),
              event('message_stop'),
            ]
          } else {
            frames = [
              frame({
                candidates: [
                  {
                    content: { role: 'model', parts: [{ functionCall: { id: callId, name: 'known', args: {} } }] },
                    finishReason: 'STOP',
                  },
                ],
                ...(turn === 1 || scenario.modelVersion ? { modelVersion: model } : {}),
                ...(includeUsage
                  ? {
                      usageMetadata: {
                        promptTokenCount: usage.input_tokens,
                        candidatesTokenCount: usage.output_tokens,
                      },
                    }
                  : {}),
              }),
            ]
          }
          frames.push(
            `event: kin_provider_result\ndata: ${JSON.stringify({
              provider_complete: true,
              conversation_id: convId,
              awaiting_tool_results: true,
              ...(turn === 2 ? scenario.evidence : {}),
              ...(includeUsage ? { usage } : {}),
            })}\n\n`,
          )
          return Readable.from(frames)
        },
      })
      const run = (continuation) => {
        if (protocol === 'openai-responses')
          return f.call(
            requestBody({
              stream: true,
              input: continuation ? [{ type: 'function_call_output', call_id: 'call_1', output: 'ok' }] : 'check',
            }),
          )
        if (protocol === 'openai-chat')
          return f.call(
            {
              model,
              stream: true,
              tools: [{ type: 'function', function: tools[0] }],
              messages: [
                { role: 'user', content: 'check' },
                ...(continuation
                  ? [
                      {
                        role: 'assistant',
                        tool_calls: [{ id: 'call_1', type: 'function', function: { name: 'known', arguments: '{}' } }],
                      },
                      { role: 'tool', tool_call_id: 'call_1', content: 'ok' },
                    ]
                  : []),
              ],
            },
            { path: '/v1/chat/completions' },
          )
        if (protocol === 'anthropic')
          return f.call(
            {
              model,
              stream: true,
              max_tokens: 100,
              tools: [{ name: 'known', input_schema: { type: 'object' } }],
              messages: [
                { role: 'user', content: 'check' },
                ...(continuation
                  ? [
                      { role: 'assistant', content: [{ type: 'tool_use', id: 'call_1', name: 'known', input: {} }] },
                      { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'call_1', content: 'ok' }] },
                    ]
                  : []),
              ],
            },
            { path: '/v1/messages' },
          )
        return f.call(
          {
            tools: [{ functionDeclarations: [{ name: 'known', parameters: { type: 'object' } }] }],
            contents: [
              { role: 'user', parts: [{ text: 'check' }] },
              ...(continuation
                ? [
                    { role: 'model', parts: [{ functionCall: { id: 'call_1', name: 'known', args: {} } }] },
                    {
                      role: 'user',
                      parts: [{ functionResponse: { id: 'call_1', name: 'known', response: { output: 'ok' } } }],
                    },
                  ]
                : []),
            ],
          },
          { path: `/v1beta/models/${model}:streamGenerateContent?alt=sse` },
        )
      }
      const first = await run(false)
      assert.equal(first.status, 200, first.text)
      assert.equal(f.logs[0].final_state, 'verified', first.text)
      const second = await run(scenario.bound !== false)
      assert.equal(second.status, 200, second.text)
      assert.equal(f.logs[1].final_state, 'verified', second.text)
      assert.equal(f.logs[1].merge_into_request_id, scenario.drain ? 'validation-0' : undefined, scenario.label)
      assert.deepEqual(removed, scenario.drain ? ['validation-1'] : [], scenario.label)
      assert.deepEqual(completed, scenario.drain ? ['validation-0'] : ['validation-0', 'validation-1'], scenario.label)
      assert.equal(f.logs[1].upstream_model, protocol === 'gemini' ? model : echoedModel, scenario.label)
      assert.equal(f.calls, 2)
      assert.equal(f.logs[1].usage.input_tokens, scenario.usage?.input_tokens || 0, scenario.label)
      assert.equal(f.logs[1].usage.output_tokens, 0, scenario.label)
      assert.doesNotMatch(second.text, /kin_provider_result|providerModelVersion/)
      if (protocol !== 'gemini') assert.match(second.text, new RegExp(`"model":"${echoedModel}"`))
    }
  })
}

const chunk = (names, extra = {}) => ({
  candidates: [
    {
      content: { role: 'model', parts: names.map((name) => ({ functionCall: { name, args: {} } })) },
      finishReason: 'STOP',
    },
  ],
  ...extra,
})

function restore(ir, body) {
  const decoder = createGeminiEventDecoder()
  const transform = createGeminiRestoreTransform(ir.restoreContext, { target: 'antigravity' })
  const collector = createGeminiCollector()
  decoder.decodeChunk(body, (event) => transform.push(event, (out) => collector.push(out)))
  transform.flush((out) => collector.push(out))
  return collector.result()
}

function requiredToolFixture({
  frames = [],
  runtime = createMockSchedulerRuntime(),
  bodyReader = readBody,
  requestLog,
  slotPrefs,
  envIds = ['env-validation'],
  poolScheduler,
  attemptsRepo,
  getRoutingConfig,
} = {}) {
  let calls = 0
  const logs = []
  const scheduler = createGeminiScheduler({
    schedulerRuntime: runtime,
    slotPrefs,
    poolScheduler,
    attemptsRepo,
    getRoutingConfig,
    callHost: async (op, args) => {
      const env = {
        id: args?.id || envIds[0],
        proxy_id: 'px',
        auth_method: 'oauth',
        auth_state: 'authorized',
        models_discovered: true,
        models: [model],
        capabilities: [...FULL_GEMINI_CAPABILITIES],
      }
      if (op === 'list') return { payload_state: 'installed', environments: envIds.map((id) => ({ ...env, id })) }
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
    readBody: bodyReader,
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
    scheduler,
    get calls() {
      return calls
    },
    async call(body, { path = '/v1/responses', raw } = {}) {
      const req = Object.assign(raw === undefined ? new EventEmitter() : Readable.from([raw]), {
        method: 'POST',
        url: path,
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

test('required tools retain MAX_TOKENS completion semantics', async () => {
  const f = requiredToolFixture({
    frames: [
      frame({ candidates: [{ content: { role: 'model', parts: [{ text: 'partial' }] }, finishReason: 'MAX_TOKENS' }] }),
    ],
  })
  const res = await f.call(requestBody({ tool_choice: 'required' }))
  assert.equal(res.status, 200)
  assert.equal(JSON.parse(res.text).incomplete_details.reason, 'max_output_tokens')
  assert.equal(f.logs[0].final_state, 'verified')
})

test('local required-tool validation remains request-scoped with usage and no retries', async () => {
  for (const tool_choice of [
    'required',
    { type: 'function', name: 'known' },
    { type: 'allowed_tools', mode: 'required', tools },
  ]) {
    for (const parts of [[], [{ text: 'synthetic answer' }]]) {
      for (const stream of [false, true]) {
        const failures = []
        const completed = []
        const f = requiredToolFixture({
          runtime: createMockSchedulerRuntime({
            onSwitch: () => assert.fail('required-tool validation must not retry'),
            onRelease: ({ payload }) => failures.push(payload),
          }),
          envIds: ['a', 'b'],
          attemptsRepo: { complete: (_id, _attempt, result) => completed.push(result) },
          poolScheduler: { unitCircuit: { recordFailure: () => assert.fail('must not penalize the circuit') } },
          frames: [
            frame({
              candidates: [{ content: { role: 'model', parts }, finishReason: 'STOP' }],
              usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 },
            }),
          ],
        })
        const res = await f.call(requestBody({ tool_choice, stream }))
        // A stream that has already emitted visible text is committed (200 + error event);
        // with no output yet the failure is still a plain HTTP 502.
        assert.equal(res.status, stream && parts.length > 0 ? 200 : 502)
        assert.match(res.text, /gemini_tool_call_required/)
        assert.equal(f.calls, 1)
        assert.equal(failures.length, 1)
        assert.equal(failures[0].http_status, 200)
        assert.equal(failures[0].error_class, 'request_protocol')
        assert.equal(failures[0].outcome, 'error')
        assert.equal(completed[0].errorScope, 'request')
        assert.equal(f.logs[0].usage.output_tokens, 5)
      }
    }
  }
})

test('upstream required-tool error names cannot impersonate a local validator', async () => {
  for (const status of [502, 504]) {
    const failures = []
    const slotPrefs = createGeminiSlotPrefs()
    const f = requiredToolFixture({
      slotPrefs,
      runtime: createMockSchedulerRuntime({ onRelease: ({ payload }) => failures.push(payload) }),
      frames: [
        frame({
          error: {
            code: status,
            status: 'gemini_tool_call_required',
            localError: true,
            details: [{ '@type': 'type.googleapis.com/google.rpc.ErrorInfo', reason: 'gemini_tool_call_required' }],
          },
        }),
      ],
    })
    await f.call(requestBody({ tool_choice: 'required' }))
    assert.equal(failures[0].http_status, status)
    assert.equal(failures[0].error_class, status === 504 ? 'timeout' : 'server5xx')
    // A single upstream 502 no longer parks the slot; attribution above is what shows it is not a local validator.
    assert.equal(slotPrefs.resolved('env-validation').unschedulable, null)
  }
})

for (const [label, toolChoice, response, expectedAttempts] of [
  [
    'required-text',
    'required',
    { candidates: [{ content: { role: 'model', parts: [{ text: 'answer' }] }, finishReason: 'STOP' }] },
    1,
  ],
]) {
  for (const stream of [false, true]) {
    test(`real Rust scheduler keeps accounts available after ${label} tool failure (stream=${stream})`, async () => {
      const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-tool-health-'))
      const envIds = ['a', 'b', 'c', 'd']
      let f
      const runtime = createSchedulerRuntime({
        getDb: () => null,
        getVms: () => [],
        getRoutingConfig: () => ({}),
        geminiScheduler: { listEnvironments: () => f.scheduler.listEnvironments() },
        telemetryIntervalMs: 0,
        clientOptions: {
          binPath: process.env.KIN_SCHEDULER_BIN,
          dataDir: dir,
          socketPath: path.join(dir, 'scheduler.sock'),
          tokenPath: path.join(dir, 'token'),
          capFile: path.join(dir, 'cap.json'),
        },
      })
      const slotPrefs = createGeminiSlotPrefs()
      f = requiredToolFixture({ runtime, slotPrefs, envIds, frames: [frame(response)] })
      try {
        await f.scheduler.catalog()
        await runtime.start({ waitMs: 5000, startLoops: false })
        await runtime.pushTelemetryNow()
        const res = await f.call(requestBody({ tool_choice: toolChoice, stream }))
        assert.equal(res.status, stream ? 200 : 502, res.text)
        assert.match(res.text, /gemini_inference_invalid_output|gemini_tool_call_required/)
        assert.equal(f.calls, stream ? 1 : expectedAttempts, 'streamed terminal events must not be retried')
        for (const id of envIds) {
          assert.equal(slotPrefs.resolved(id).unschedulable, null)
          const leases = []
          try {
            // A cooled node can admit one probe; two simultaneous leases rule that out.
            for (let i = 0; i < 2; i++) {
              leases.push(
                await runtime.acquireNode({
                  originPoolId: '__virtual_gemini__',
                  apiKeyKind: 'master',
                  ownerScope: { type: 'platform' },
                  allowedNodeKeys: [`gemini_env:${id}`],
                  nodeTypes: ['gemini_env'],
                  model,
                  modelFamily: 'gemini',
                  protocol: 'google.gemini',
                  sessionId: crypto.randomUUID(),
                  noQueue: true,
                }),
              )
            }
          } finally {
            for (const lease of leases) await runtime.releaseLease(lease.lease_id, 'aborted')
          }
        }
      } finally {
        await runtime.shutdown({ drain: false, stopProcess: true })
        fs.rmSync(dir, { recursive: true, force: true })
      }
    })
  }
}

test('invalid tool constraints fail before dispatch, including an empty Responses allowlist', async () => {
  for (const tool_choice of [
    { type: 'allowed_tools', mode: 'auto', tools: [] },
    { type: 'allowed_tools', mode: 'required', tools: [] },
    { type: 'allowed_tools', mode: 'auto', tools: [{ type: 'function', name: 'missing' }] },
    { type: 'function', name: 'missing' },
  ]) {
    const f = requiredToolFixture()
    const res = await f.call(requestBody({ tool_choice }))
    assert.equal(res.status, 400)
    assert.equal(JSON.parse(res.text).error.code, 'gemini_invalid_request')
    assert.equal(f.calls, 0)
    assert.equal(f.logs[0].attempt_count, 0)
  }
  assert.throws(
    () =>
      parseInboundToGemini('openai-chat', {
        model,
        messages: [{ role: 'user', content: 'check' }],
        tools: [{ type: 'function', function: { name: 'known' } }],
        tool_choice: { type: 'allowed_tools', allowed_tools: { mode: 'auto', tools: [] } },
      }),
    { status: 400, code: 'gemini_invalid_request' },
  )
})

test('only current declarations authorize emitted calls; history names do not grant tool access', () => {
  for (const tool_choice of ['auto', 'required']) {
    const ir = parse({
      tool_choice,
      input: [
        { type: 'function_call', call_id: 'old-call', name: 'old_tool', arguments: '{}' },
        { type: 'function_call_output', call_id: 'old-call', output: 'done' },
        { role: 'user', content: 'continue' },
      ],
    })
    buildGeminiRequest(ir, { target: 'antigravity' })
    for (const name of ['unknown', 'old_tool']) {
      const result = restore(
        ir,
        chunk([name, 'known'], {
          usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 },
        }),
      )
      assert.equal(result.toolCalls.length, 0)
      assert.equal(result.error?.code, 'gemini_inference_invalid_output')
      assert.equal(result.usage.total_tokens, 15, 'usage survives output validation failure')
    }
  }
  assert.equal(restore(parse({ tools: [] }), chunk(['unknown'])).error?.code, 'gemini_inference_invalid_output')
})

test('undeclared diagnostics retain raw names and the tools=0 error contract', async () => {
  const name = 'mcp__craggemini__default_api.UnKnown'
  const body = chunk([name])
  const result = restore(parse({ tools: [] }), body)
  assert.deepEqual(result.error, {
    kind: 'error',
    status: 502,
    code: 'gemini_inference_invalid_output',
    reason: 'undeclared_tool_call',
    localError: true,
    message: `Upstream returned an undeclared function call. rawName="${name}", cleanName="UnKnown"`,
  })
  for (const stream of [false, true]) {
    const failures = []
    const f = requiredToolFixture({
      frames: [frame(body)],
      runtime: createMockSchedulerRuntime({ onRelease: ({ payload }) => failures.push(payload) }),
    })
    const res = await f.call(requestBody({ tools: [], stream }))
    assert.equal(res.status, 502, res.text)
    assert.equal(f.logs[0].error_code, 'gemini_inference_invalid_output')
    assert.ok(f.logs[0].error_message.includes(name), 'request log retains the upstream name')
    assert.equal(failures[0].http_status, 200)
    assert.equal(failures[0].error_class, 'request_protocol', 'upstreamReason still drives local failure attribution')
    assert.ok(failures[0].error_message.includes(name), 'scheduler failure retains the upstream name')
  }
})

test('undeclared diagnostics sanitize controls and bound each name including the ellipsis', () => {
  for (const name of [
    `bad\n\r\t\u0000\u001b\u007f\u0085\u2028\u2029\u202e${'x'.repeat(200)}`,
    'x'.repeat(120),
    'x'.repeat(121),
    'quote"back\\slash',
  ]) {
    const result = restore(parse({ tools: [] }), chunk([name]))
    const message = result.error.message
    assert.doesNotMatch(message, /[\p{Cc}\p{Cf}\u2028\u2029]/u, 'diagnostic message has no control or line characters')
    const values = [...message.matchAll(/(?:rawName|cleanName)=("(?:\\.|[^"\\])*")/g)].map((m) => JSON.parse(m[1]))
    assert.equal(values.length, 2)
    const clean = name.replace(/[\p{Cc}\p{Cf}\u2028\u2029]/gu, '')
    for (const value of values) {
      assert.doesNotMatch(value, /[\p{Cc}\p{Cf}\u2028\u2029]/u, 'diagnostic names have no controls after JSON decoding')
      assert.ok(value.length <= 120, 'each diagnostic name is at most 120 characters')
      assert.equal(value, clean.length > 120 ? `${clean.slice(0, 119)}…` : clean, 'names preserve the bounded prefix')
    }
  }
})

test('undeclared diagnostics include a wire name only when a history mapping exists', () => {
  const name = `old\n${'x'.repeat(150)}`
  const ir = parse({
    input: [
      { type: 'function_call', call_id: 'old', name, arguments: '{}' },
      { type: 'function_call_output', call_id: 'old', output: 'done' },
      { role: 'user', content: 'continue' },
    ],
  })
  buildGeminiRequest(ir, { target: 'antigravity' })
  const entry = [...ir.restoreContext.toolMap.values()].find((item) => item.origName === name)
  assert.ok(entry)
  const rawName = `mcp_crag_${entry.wireName}`
  const result = restore(ir, chunk([rawName]))
  assert.equal(
    result.error.message,
    `Upstream returned an undeclared function call. rawName=${JSON.stringify(rawName)}, cleanName=${JSON.stringify(entry.wireName)}, wireName=${JSON.stringify(entry.wireName)}`,
  )
})

test('undeclared diagnostics report only the first call and ignore later content', () => {
  const ir = parse()
  const decoder = createGeminiEventDecoder()
  const transform = createGeminiRestoreTransform(ir.restoreContext)
  const outputs = []
  const emit = (event) => outputs.push(event)
  decoder.decodeChunk(chunk(['first_missing', 'second_missing']), (event) => transform.push(event, emit))
  const errors = outputs.filter((event) => event.kind === 'error')
  assert.equal(errors.length, 1, 'first invalid call emits an immediate error')
  const firstMessage = errors[0].message
  decoder.decodeChunk(chunk(['known', 'third_missing']), (event) => transform.push(event, emit))
  transform.push({ kind: 'text', text: 'after_failure' }, emit)
  transform.push({ kind: 'thinking', text: 'after_failure' }, emit)
  transform.flush(emit)
  assert.equal(outputs.filter((event) => event.kind === 'error').length, 1)
  assert.equal(
    outputs.filter((event) => ['tool_call', 'text', 'thinking', 'stop'].includes(event.kind)).length,
    0,
    'later declared calls and content remain suppressed',
  )
  assert.equal(errors[0].message, firstMessage, 'emitted errors must not be mutated')
  assert.equal(
    firstMessage,
    'Upstream returned an undeclared function call. rawName="first_missing", cleanName="first_missing"',
  )
})

test('declared calls expose no rawName on decoder or restored events', () => {
  const ir = parse()
  const decoder = createGeminiEventDecoder()
  const transform = createGeminiRestoreTransform(ir.restoreContext)
  const decoded = []
  const restored = []
  decoder.decodeChunk(chunk(['mcp_crag_known']), (event) => {
    decoded.push(event)
    transform.push(event, (out) => restored.push(out))
  })
  transform.flush((event) => restored.push(event))
  for (const events of [decoded, restored]) {
    assert.equal(events.filter((event) => event.kind === 'tool_call').length, 1)
    for (const event of events) assert.equal(Object.hasOwn(event, 'rawName'), false)
  }
  assert.equal(restored.find((event) => event.kind === 'tool_call').name, 'known')
})

test('valid declared, namespaced and collision-disambiguated tools still round-trip', () => {
  const ir = parse({
    tools: [
      ...tools,
      { type: 'function', name: 'a.b' },
      { type: 'function', name: 'a_b' },
      { type: 'namespace', name: 'ns', tools: [{ type: 'function', name: 'run' }] },
    ],
  })
  const result = restore(ir, chunk(ir.tools.map((t) => `mcp_crag_${t.wireName}`)))
  assert.equal(result.error, null)
  assert.deepEqual(
    result.toolCalls.map((t) => t.name),
    ['known', 'a.b', 'a_b', 'run'],
  )
  const forced = parse({ tool_choice: { type: 'function', name: 'known' } })
  assert.equal(restore(forced, chunk(['known'])).toolCalls.length, 1)
  assert.equal(restore(parse({ parallel_tool_calls: false }), chunk(['known', 'known'])).toolCalls.length, 1)
})

test('undeclared calls produce an error at the public route and retain reported usage', async () => {
  for (const stream of [false, true]) {
    const f = requiredToolFixture({
      frames: [
        frame(
          chunk(['unknown'], { usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 } }),
        ),
      ],
    })
    const res = await f.call(requestBody({ stream }))
    // No visible output was committed yet, so both modes are a plain HTTP 502.
    assert.equal(res.status, 502)
    // Public envelopes map invalid output to upstream_empty_stream; internal attribution keeps the original code.
    assert.match(res.text, /upstream_empty_stream/)
    assert.doesNotMatch(res.text, /"name":"unknown"/)
    assert.equal(f.logs[0].final_state, 'failed')
    assert.equal(f.logs[0].usage.output_tokens, 5)
  }
})

test('forced missing names fail in Chat, Messages and Gemini native requests', () => {
  for (const [protocol, body] of [
    [
      'openai-chat',
      {
        model,
        messages: [{ role: 'user', content: 'check' }],
        tools: [{ type: 'function', function: { name: 'known' } }],
        tool_choice: { type: 'function', function: { name: 'missing' } },
      },
    ],
    [
      'anthropic',
      {
        model,
        max_tokens: 100,
        messages: [{ role: 'user', content: 'check' }],
        tools: [{ name: 'known', input_schema: { type: 'object' } }],
        tool_choice: { type: 'tool', name: 'missing' },
      },
    ],
    [
      'gemini',
      {
        model,
        contents: [{ role: 'user', parts: [{ text: 'check' }] }],
        tools: [{ functionDeclarations: [{ name: 'known' }] }],
        toolConfig: { functionCallingConfig: { mode: 'ANY', allowedFunctionNames: ['missing'] } },
      },
    ],
  ]) {
    assert.throws(() => parseInboundToGemini(protocol, body), { status: 400, code: 'gemini_invalid_request' })
  }
})

test('local undeclared-tool failures preserve HTTP 200 and do not persist an account suspension', async () => {
  const slotPrefs = createGeminiSlotPrefs()
  const f = requiredToolFixture({ slotPrefs, frames: [frame(chunk(['not_declared']))] })
  const res = await f.call(requestBody())
  assert.equal(res.status, 502)
  assert.equal(JSON.parse(res.text).error.code, 'upstream_empty_stream')
  assert.equal(f.logs[0].upstream_status, 200)
  assert.equal(slotPrefs.resolved('env-validation').unschedulable, null)
  await f.call(requestBody())
  assert.equal(f.calls, 2, 'the account remains available for subsequent requests')
})

test('actual upstream SSE 502 still follows the configured account suspension policy', async () => {
  const slotPrefs = createGeminiSlotPrefs()
  const f = requiredToolFixture({
    slotPrefs,
    frames: [frame({ error: { code: 502, status: 'BAD_GATEWAY', message: 'upstream failure' } })],
  })
  await f.call(requestBody())
  assert.equal(f.logs[0].upstream_status, 502)
  // A single upstream 502 no longer parks the slot (it follows the circuit policy instead).
  assert.equal(slotPrefs.resolved('env-validation').unschedulable, null)
})

test('local tool validation is request-scoped for release and failover without tripping Node circuit', async () => {
  for (const switches of [0, 1, 3]) {
    const failures = []
    const completed = []
    const circuitFailures = []
    const runtime = createMockSchedulerRuntime({
      onSwitch: ({ body }) => failures.push(body.failure),
      onRelease: ({ payload }) => failures.push(payload),
    })
    const f = requiredToolFixture({
      runtime,
      envIds: ['a', 'b', 'c', 'd'],
      frames: [frame(chunk(['not_declared']))],
      getRoutingConfig: () => ({ gemini: { failover: { max_account_switches: switches } } }),
      poolScheduler: { unitCircuit: { recordFailure: (key) => circuitFailures.push(key) } },
      attemptsRepo: { complete: (_id, _attempt, result) => completed.push(result) },
    })
    const res = await f.call(requestBody())
    assert.equal(res.status, 502)
    assert.equal(f.calls, switches + 1, 'the configured switch budget still bounds attempts')
    assert.equal(failures.length, switches + 1)
    for (const failure of failures) {
      assert.equal(failure.http_status, 200)
      assert.equal(failure.error_class, 'request_protocol')
      assert.equal(failure.error_signature, 'gemini_inference_invalid_output')
    }
    assert.deepEqual(circuitFailures, [])
    assert.equal(completed.length, switches + 1)
    assert.ok(completed.every((result) => result.errorScope === 'request'))
  }
})

function switchAttemptFixture(
  t,
  { switchError, reacquireError, transient = false, abortWait = false, abortSwitch = false } = {},
) {
  const db = new DatabaseSync(':memory:')
  applyMigrations(db)
  t.after(() => db.close())
  const attemptsRepo = new RequestAttemptsRepo(db)
  const snapshots = []
  const complete = attemptsRepo.complete.bind(attemptsRepo)
  t.mock.method(attemptsRepo, 'complete', (...args) => {
    const row = complete(...args)
    snapshots.push(row)
    return row
  })
  const logs = []
  t.mock.method(console, 'error', (line) => {
    if (String(line).includes('gemini-scheduler-switch-failed')) logs.push(String(line))
  })
  const controller = new AbortController()
  const aborted = Object.assign(new Error('cancelled during switch recovery'), { name: 'AbortError' })
  let acquisitions = 0
  let switches = 0
  let firstRow
  const runtime = createMockSchedulerRuntime({
    onAcquire: () => {
      acquisitions++
      if (acquisitions > 1 && reacquireError) throw reacquireError
    },
    onSwitch: ({ body }) => {
      switches++
      firstRow = attemptsRepo.list('validation-0')[0]
      assert.equal(body.next_attempt.attemptNo, 2)
      if (abortSwitch) {
        controller.abort(aborted)
        throw aborted
      }
      if (abortWait) setImmediate(() => controller.abort(aborted))
      if (switchError) throw switchError
    },
  })
  let responses = 0
  const f = fixture({
    runtime,
    attemptsRepo,
    envIds: ['a', 'b'],
    getRoutingConfig: () => ({
      gemini: { failover: { max_account_switches: 1 } },
      failover: { same_account_retry_delay_ms: abortWait ? 10 : 0 },
    }),
    responseFactory: () => {
      const usageMetadata = { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 }
      const body =
        responses++ === 0
          ? transient
            ? { error: { code: 502, status: 'BAD_GATEWAY', message: 'upstream failure' }, usageMetadata }
            : chunk(['not_declared'], { usageMetadata })
          : chunk(['known'], { usageMetadata })
      return Readable.from([frame(body)])
    },
  })
  let thrown
  const stream = f.scheduler.stream.bind(f.scheduler)
  t.mock.method(f.scheduler, 'stream', async (opts) => {
    try {
      return await stream({ ...opts, ...(abortWait || abortSwitch ? { signal: controller.signal } : {}) })
    } catch (err) {
      thrown = err
      throw err
    }
  })
  return {
    ...f,
    run: () => f.call(requestBody()),
    rows: () => attemptsRepo.list('validation-0'),
    snapshots,
    switchLogs: logs,
    firstRow: () => firstRow,
    thrown: () => thrown,
    calls: () => f.calls,
    acquisitions: () => acquisitions,
    switches: () => switches,
    aborted,
  }
}

const switchApiError = (status, code) =>
  new SchedulerApiError({
    status,
    code,
    message: `switch failed sk-ant-secret123 https://proxy-user:proxy-password@192.0.2.1:1080 ${'x'.repeat(300)}`,
  })

for (const [label, makeError, specificCode] of [
  ['nonterminal', () => switchApiError(429, 'pool_exhausted')],
  ['422', () => switchApiError(422, 'invalid_selection'), 'invalid_selection'],
  ['403', () => switchApiError(403, 'access_denied'), 'access_denied'],
  ['poison', () => switchApiError(409, 'poison_abort'), 'poison_abort'],
  ['forbidden', () => switchApiError(409, 'pool_forbidden'), 'pool_forbidden'],
  ['quota', () => switchApiError(429, 'gemini_quota_exhausted'), 'gemini_quota_exhausted'],
  ['unavailable', () => new SchedulerUnavailableError('scheduler offline'), 'scheduler_unavailable'],
  ['other', () => Object.assign(new Error('unexpected switch failure'), { code: 'EIO', status: 500 })],
]) {
  test(`switch failure persists final attempt: ${label}`, async (t) => {
    const switchError = makeError()
    const f = switchAttemptFixture(t, { switchError })
    const response = await f.run()
    if (label === 'nonterminal') {
      assert.equal(response.status, 502)
      assert.equal(JSON.parse(response.text).error.code, 'upstream_empty_stream')
      assert.equal(f.thrown().code, 'gemini_inference_invalid_output')
      assert.equal(
        f.thrown().message,
        'Upstream returned an undeclared function call. rawName="not_declared", cleanName="not_declared"',
      )
    } else if (label !== 'quota') {
      assert.equal(f.thrown(), switchError, 'preserve the exact thrown error and its cause chain')
    } else {
      assert.equal(f.thrown().code, 'gemini_quota_exhausted')
      assert.equal(f.thrown().status, 429)
    }
    const rows = f.rows()
    assert.equal(rows.length, 1)
    assert.equal(f.calls(), 1)
    assert.equal(f.acquisitions(), 1, 'local tool failure must not retry the same account')
    assert.equal(rows[0].action, 'stop')
    assert.equal(rows[0].terminal_state, 'failed')
    assert.equal(rows[0].error_code, specificCode || 'scheduler_switch_failed')
    assert.equal(rows[0].error_details.upstream_code, switchError.code)
    assert.equal(rows[0].error_details.reason, `switch_error_status_${switchError.status}`)
    assert.ok(rows[0].error_details.root_cause.length <= 200)
    assert.doesNotMatch(JSON.stringify(rows[0].error_details), /secret123|proxy-user|proxy-password|192\.0\.2\.1/)
    const preserved = (row) => {
      const { completed_at, action, terminal_state, error_code, error_details, ...rest } = row
      return rest
    }
    assert.equal(f.snapshots.length, 2)
    assert.equal(f.firstRow().upstream_status, 200)
    assert.equal(f.firstRow().downstream_committed, false)
    assert.equal(f.firstRow().usage.output_tokens, 5)
    assert.ok(Number.isFinite(f.firstRow().latency_ms))
    assert.deepEqual(
      preserved(rows[0]),
      preserved(f.firstRow()),
      'second SQLite update preserves all original result fields',
    )
    assert.equal(f.switchLogs.length, 1)
    const log = JSON.parse(f.switchLogs[0])
    assert.equal(log.event, 'gemini-scheduler-switch-failed')
    assert.equal(log.request_id, 'validation-0')
    assert.equal(log.attempt_no, 1)
    assert.equal(log.node_key, 'gemini_env:a')
    assert.equal(log.account_id, 'gemini:a')
    assert.equal(log.switch_error_code, switchError.code)
    assert.equal(log.switch_error_status, switchError.status)
    assert.doesNotMatch(f.switchLogs[0], /secret123|proxy-user|proxy-password|192\.0\.2\.1/)
  })
}

for (const sameAccount of [false, true]) {
  test(`switch recovery retains failover attempt when retry proceeds (sameAccount=${sameAccount})`, async (t) => {
    const f = switchAttemptFixture(t, {
      transient: sameAccount,
      ...(sameAccount ? { switchError: switchApiError(429, 'pool_exhausted') } : {}),
    })
    const response = await f.run()
    assert.equal(response.status, 200, response.text)
    const rows = f.rows()
    assert.equal(rows.length, 2)
    assert.equal(f.calls(), 2)
    assert.equal(f.switches(), 1)
    assert.equal(rows[0].action, 'failover')
    assert.equal(rows[0].terminal_state, 'failed_retryable')
    assert.equal(rows[0].error_code, null)
    assert.deepEqual(rows[0], f.firstRow())
    assert.equal(rows[1].vm_id, sameAccount ? 'gemini:a' : 'gemini:b')
    assert.equal(rows[1].account_id, sameAccount ? 'a' : 'b')
    assert.equal(rows[1].terminal_state, 'verified')
    assert.equal(f.switchLogs.length, 0)
  })
}

for (const [label, makeError] of [
  ['unavailable', () => new SchedulerUnavailableError('reacquire offline')],
  ['quota', () => switchApiError(429, 'gemini_quota_exhausted')],
  ['poison', () => switchApiError(409, 'poison_abort')],
  ['422', () => switchApiError(422, 'invalid_selection')],
  ['nonterminal', () => switchApiError(429, 'pool_exhausted')],
  ['other', () => new Error('reacquire failed')],
]) {
  test(`switch recovery failure persists final attempt: ${label}`, async (t) => {
    const reacquireError = makeError()
    const f = switchAttemptFixture(t, {
      transient: true,
      switchError: switchApiError(429, 'pool_exhausted'),
      reacquireError,
    })
    await f.run()
    assert.equal(f.rows().length, 1)
    assert.equal(f.calls(), 1)
    assert.equal(f.rows()[0].action, 'stop')
    assert.equal(f.rows()[0].terminal_state, 'failed')
    assert.equal(f.switchLogs.length, 1)
    if (label === 'nonterminal') {
      assert.equal(f.thrown().status, 502)
      assert.equal(f.thrown().code, 'gemini_inference_failed')
    } else if (label === 'quota') {
      assert.equal(f.thrown().status, 429)
      assert.equal(f.thrown().code, 'gemini_quota_exhausted')
    } else {
      assert.equal(f.thrown(), reacquireError)
    }
  })
}

test('switch cancellation retains failover attempt when switchNode throws AbortError', async (t) => {
  const f = switchAttemptFixture(t, { abortSwitch: true })
  await f.run()
  assert.equal(f.thrown(), f.aborted)
  assert.equal(f.rows().length, 1)
  assert.equal(f.calls(), 1)
  assert.equal(f.switches(), 1)
  assert.equal(f.acquisitions(), 1)
  assert.equal(f.rows()[0].action, 'failover')
  assert.equal(f.rows()[0].terminal_state, 'failed_retryable')
  assert.equal(f.rows()[0].error_code, null)
  assert.deepEqual(f.rows()[0], f.firstRow())
  assert.equal(f.snapshots.length, 1, 'client cancellation must not complete the attempt again')
  assert.equal(f.switchLogs.length, 0)
})

test('switch cancellation retains failover attempt when same-account retry sleep aborts', async (t) => {
  const f = switchAttemptFixture(t, {
    transient: true,
    switchError: switchApiError(429, 'pool_exhausted'),
    abortWait: true,
  })
  await f.run()
  assert.equal(f.thrown().code, 'ABORT_ERR')
  assert.equal(f.thrown().cause, f.aborted)
  assert.equal(f.rows().length, 1)
  assert.equal(f.calls(), 1)
  assert.equal(f.switches(), 1)
  assert.equal(f.acquisitions(), 1, 'cancelled sleep must not reacquire a node')
  assert.equal(f.rows()[0].action, 'failover')
  assert.equal(f.rows()[0].terminal_state, 'failed_retryable')
  assert.equal(f.rows()[0].error_code, null)
  assert.deepEqual(f.rows()[0], f.firstRow())
  assert.equal(f.snapshots.length, 1, 'client cancellation must not complete the attempt again')
  assert.equal(f.switchLogs.length, 0)
})

test('local tool failure after streamed output releases the lease without retry or health penalty', async () => {
  const failures = []
  const circuitFailures = []
  const runtime = createMockSchedulerRuntime({
    onSwitch: () => assert.fail('must not switch after output'),
    onRelease: ({ payload }) => failures.push(payload),
  })
  const f = requiredToolFixture({
    runtime,
    envIds: ['a', 'b'],
    poolScheduler: { unitCircuit: { recordFailure: (key) => circuitFailures.push(key) } },
    frames: [
      frame({ candidates: [{ content: { role: 'model', parts: [{ text: 'synthetic' }] } }] }),
      frame(chunk(['not_declared'])),
    ],
  })
  const res = await f.call(requestBody({ stream: true }))
  assert.equal(res.status, 200)
  assert.match(res.text, /upstream_empty_stream/)
  assert.equal(f.calls, 1)
  assert.equal(failures.length, 1)
  assert.equal(failures[0].outcome, 'error')
  assert.equal(failures[0].error_class, 'request_protocol')
  assert.deepEqual(circuitFailures, [])
})

test('upstream failures and other invalid output retain health attribution', async () => {
  for (const [frames, expectedClass, status] of [
    [[frame({ error: { code: 504, status: 'DEADLINE_EXCEEDED', message: 'idle_timeout' } })], 'timeout', 504],
    // Matching names (even a supplied marker) in upstream data must not grant a local validation exemption.
    [
      [
        frame({
          error: {
            code: 502,
            status: 'gemini_inference_invalid_output',
            reason: 'undeclared_tool_call',
            localError: true,
          },
        }),
      ],
      'server5xx',
      502,
    ],
    [[], 'unknown', 200],
  ]) {
    const failures = []
    const runtime = createMockSchedulerRuntime({ onRelease: ({ payload }) => failures.push(payload) })
    const f = requiredToolFixture({
      runtime,
      frames,
      getRoutingConfig: () => ({ gemini: { failover: { unschedulable_on_502: false } } }),
    })
    const res = await f.call(requestBody())
    assert.ok(res.status >= 500, res.text)
    assert.equal(failures.length, 1)
    assert.equal(failures[0].http_status, status)
    // Attribution (not request_protocol) is what proves a forged localError marker earns no exemption;
    // circuit recording is now decided by the failure policy, so it is no longer asserted here.
    assert.equal(failures[0].error_class, expectedClass)
  }
})

test('all SSE error envelopes retain ErrorInfo reason without copying arbitrary metadata', async () => {
  const error = {
    code: 504,
    status: 'DEADLINE_EXCEEDED',
    message: 'timeout',
    details: [
      {
        '@type': 'type.googleapis.com/google.rpc.ErrorInfo',
        reason: 'gemini_inference_timeout',
        metadata: { private: 'not-for-public-output' },
      },
    ],
  }
  for (const wire of [frame({ error }), `event: error\n${frame({ error })}`, frame({ response: { error } })]) {
    const events = []
    createGeminiEventDecoder().decodeSseFrame(wire, (e) => events.push(e))
    assert.equal(events[0].reason, 'gemini_inference_timeout')
    assert.equal(events[0].code, 'DEADLINE_EXCEEDED')
    const f = requiredToolFixture({ frames: [wire] })
    const res = await f.call(requestBody())
    assert.equal(res.status, 504)
    // Public envelopes use the mapped upstream_timeout; the internal log keeps the reason-derived code.
    assert.equal(JSON.parse(res.text).error.code, 'upstream_timeout')
    assert.equal(f.logs[0].error_code, 'gemini_inference_timeout')
    assert.doesNotMatch(res.text, /not-for-public-output/)
  }
})

test('unknown upstream reasons stay diagnostic; a committed error stays an SSE error', async () => {
  const error = {
    code: 504,
    status: 'DEADLINE_EXCEEDED',
    message: 'timeout',
    details: [{ '@type': 'type.googleapis.com/google.rpc.ErrorInfo', reason: 'UNRECOGNIZED_REASON' }],
  }
  const f = requiredToolFixture({
    frames: [frame({ candidates: [{ content: { role: 'model', parts: [{ text: 'visible' }] } }] }), frame({ error })],
  })
  const res = await f.call(requestBody({ stream: true }))
  assert.equal(res.status, 200)
  // The unrecognized reason must not leak into the public code; the status still decides it.
  assert.match(res.text, /upstream_timeout/)
  assert.doesNotMatch(res.text, /UNRECOGNIZED_REASON/)
  assert.equal(f.logs[0].upstream_status, 504)
  const events = []
  createGeminiEventDecoder().decodeSseFrame(frame({ error }), (event) => events.push(event))
  assert.equal(events[0].reason, 'UNRECOGNIZED_REASON')
  assert.equal(f.calls, 1, 'no retry after protocol data is committed')
})

const responsesEvent = (type, data) => `event: ${type}\ndata: ${JSON.stringify({ type, ...data })}\n\n`
const builtinResponsesCalls = [
  ['apply_patch', { operation: { type: 'create_file', path: 'test.txt', diff: '+hello' } }],
  ['local_shell', { action: { type: 'exec', command: ['echo', 'hello'], env: {} } }],
  ['shell', { action: { commands: ['echo hello'] } }],
  ['computer', { action: { type: 'click', x: 1, y: 2 }, pending_safety_checks: [] }],
  ['tool_search', { arguments: { query: 'find tool' } }],
]
for (const stream of [false, true]) {
  for (const completion of ['item-done', 'terminal']) {
    for (const [kind, fields] of builtinResponsesCalls) {
      test(`Responses preserves builtin ${kind} output shape (${completion}, stream=${stream})`, async () => {
        const item = { type: `${kind}_call`, id: `item_${kind}`, call_id: `call_${kind}`, ...fields }
        const f = fixture({
          native: true,
          frames: [
            responsesEvent('response.output_item.added', { output_index: 0, item }),
            ...(completion === 'item-done'
              ? [responsesEvent('response.output_item.done', { output_index: 0, item })]
              : []),
            responsesEvent('response.completed', {
              response: { id: 'resp_builtin', status: 'completed', output: [item] },
            }),
          ],
        })
        const response = await f.call({ model, input: 'use the tool', stream, tools: [{ type: kind }] })
        assert.equal(response.status, 200, response.text)
        assert.doesNotMatch(response.text, /event: error/)
        if (stream) {
          const events = response.text
            .split('\n')
            .filter((line) => line.startsWith('data: '))
            .map((line) => JSON.parse(line.slice(6)))
          assert.deepEqual(events.find((event) => event.type === 'response.output_item.added').item, item)
          if (completion === 'item-done') {
            assert.deepEqual(events.find((event) => event.type === 'response.output_item.done').item, item)
          }
          assert.deepEqual(events.find((event) => event.type === 'response.completed').response.output, [item])
        } else {
          assert.deepEqual(JSON.parse(response.text).output, [item])
        }
        assert.equal(f.logs[0].final_state, 'verified')
      })
    }
    for (const kind of ['function', 'custom']) {
      test(`Responses restores omitted ${kind} type name and namespace (${completion}, stream=${stream})`, async () => {
        const item = {
          type: kind === 'function' ? 'function_call' : 'custom_tool_call',
          id: `item_${kind}`,
          call_id: `call_${kind}`,
          name: 'run',
          namespace: 'safe',
          ...(kind === 'function' ? { arguments: '{}' } : { input: 'hello' }),
        }
        const { type, name, namespace, ...partial } = item
        const f = fixture({
          native: true,
          frames: [
            responsesEvent('response.output_item.added', { output_index: 0, item }),
            ...(completion === 'item-done'
              ? [responsesEvent('response.output_item.done', { output_index: 0, item: partial })]
              : []),
            responsesEvent('response.completed', {
              response: { id: 'resp_partial', status: 'completed', output: [partial] },
            }),
          ],
        })
        const response = await f.call({
          model,
          input: 'use the tool',
          stream,
          tools: [
            {
              type: 'namespace',
              name: 'safe',
              tools: [
                {
                  type: kind,
                  name: 'run',
                  ...(kind === 'function' ? { parameters: { type: 'object' } } : {}),
                },
              ],
            },
          ],
        })
        assert.equal(response.status, 200, response.text)
        assert.doesNotMatch(response.text, /event: error/)
        if (stream) {
          const events = response.text
            .split('\n')
            .filter((line) => line.startsWith('data: '))
            .map((line) => JSON.parse(line.slice(6)))
          if (completion === 'item-done') {
            assert.deepEqual(events.find((event) => event.type === 'response.output_item.done').item, item)
          }
          assert.deepEqual(events.find((event) => event.type === 'response.completed').response.output, [item])
        } else {
          assert.deepEqual(JSON.parse(response.text).output, [item])
        }
        assert.equal(f.logs[0].final_state, 'verified')
      })
    }
  }
}

for (const stream of [false, true]) {
  for (const shape of ['tool-before-text', 'hidden-encrypted-reasoning']) {
    for (const terminalIdentity of ['id', 'call_id']) {
      test(`Responses accepts CRAG terminal output reordering (${shape}, ${terminalIdentity}, stream=${stream})`, async () => {
        const tool = {
          type: 'function_call',
          id: 'fc_ordered',
          call_id: 'call_ordered',
          name: 'run',
          namespace: 'safe',
          arguments: '',
        }
        const args = '{"_client_toolSummary":"business"}'
        const terminalTool = { ...tool, arguments: args }
        delete terminalTool.namespace
        if (terminalIdentity === 'call_id') delete terminalTool.id
        const message = {
          type: 'message',
          id: 'msg_after_tool',
          role: 'assistant',
          status: 'completed',
          content: [{ type: 'output_text', text: 'after tool', annotations: [] }],
        }
        const reasoning = {
          type: 'reasoning',
          id: 'rs_hidden',
          summary: [],
          encrypted_content: 'opaque-encrypted-reasoning',
        }
        // CRAGGemini 0.6.9 emits stream indices in arrival order, but its JSON
        // renderer groups reasoning, search, message, then function calls.
        const f = fixture({
          native: true,
          frames: [
            responsesEvent('response.output_item.added', { output_index: 0, item: tool }),
            responsesEvent('response.function_call_arguments.delta', {
              output_index: 0,
              item_id: tool.id,
              delta: args.slice(0, 12),
            }),
            responsesEvent('response.function_call_arguments.delta', {
              output_index: 0,
              item_id: tool.id,
              delta: args.slice(12),
            }),
            ...(terminalIdentity === 'id'
              ? [
                  responsesEvent('response.function_call_arguments.done', {
                    output_index: 0,
                    item_id: tool.id,
                    arguments: args,
                  }),
                  responsesEvent('response.output_item.done', { output_index: 0, item: { ...tool, arguments: args } }),
                ]
              : []),
            ...(shape === 'tool-before-text'
              ? [
                  responsesEvent('response.output_item.added', { output_index: 1, item: { ...message, content: [] } }),
                  responsesEvent('response.output_text.delta', {
                    output_index: 1,
                    item_id: message.id,
                    content_index: 0,
                    delta: 'after tool',
                  }),
                  responsesEvent('response.output_item.done', { output_index: 1, item: message }),
                ]
              : []),
            responsesEvent('response.completed', {
              response: {
                id: 'resp_reordered',
                status: 'completed',
                output: [shape === 'tool-before-text' ? message : reasoning, terminalTool],
              },
            }),
          ],
        })
        const response = await f.call({
          model,
          input: 'continue',
          stream,
          ...(shape === 'hidden-encrypted-reasoning'
            ? { reasoning: { summary: 'none' }, include: ['reasoning.encrypted_content'] }
            : {}),
          tools: [
            {
              type: 'namespace',
              name: 'safe',
              tools: [
                {
                  type: 'function',
                  name: 'run',
                  parameters: { type: 'object', properties: { toolSummary: { type: 'string' } } },
                },
              ],
            },
          ],
        })
        assert.equal(response.status, 200, response.text)
        assert.doesNotMatch(response.text, /event: error|gemini_inference_invalid_output/)
        const events = stream
          ? response.text
              .split('\n')
              .filter((line) => line.startsWith('data: '))
              .map((line) => JSON.parse(line.slice(6)))
          : []
        const output = stream
          ? events.findLast((event) => event.type === 'response.completed').response.output
          : JSON.parse(response.text).output
        assert.equal(output[0].type, shape === 'tool-before-text' ? 'message' : 'reasoning')
        assert.equal(output[1].id, tool.id)
        assert.equal(output[1].call_id, tool.call_id)
        assert.equal(output[1].namespace, 'safe')
        assert.deepEqual(JSON.parse(output[1].arguments), { toolSummary: 'business' })
        if (stream) {
          const delta = events
            .filter((event) => event.type === 'response.function_call_arguments.delta')
            .map((event) => event.delta)
            .join('')
          assert.deepEqual(JSON.parse(delta), { toolSummary: 'business' })
        }
        if (shape === 'hidden-encrypted-reasoning')
          assert.equal(output[0].encrypted_content, reasoning.encrypted_content)
        assert.equal(f.logs[0].final_state, 'verified')
      })
    }
  }
}

for (const stream of [false, true]) {
  test(`Responses reordered terminal tools match stable IDs and reject cross-call identities (stream=${stream})`, async () => {
    const calls = ['safe', 'other'].map((namespace) => ({
      type: 'function_call',
      id: `fc_${namespace}`,
      call_id: `call_${namespace}`,
      name: 'run',
      namespace,
      arguments: '{}',
    }))
    for (const conflict of [false, true]) {
      const terminal = calls.toReversed().map(({ namespace, ...item }) => item)
      if (conflict) terminal[0].call_id = calls[0].call_id
      const f = fixture({
        native: true,
        frames: [
          ...calls.map((item, output_index) => responsesEvent('response.output_item.added', { output_index, item })),
          responsesEvent('response.completed', {
            response: { id: 'resp_two_tools', status: 'completed', output: terminal },
          }),
        ],
      })
      const response = await f.call({
        model,
        input: 'continue',
        stream,
        tools: calls.map((item) => ({
          type: 'namespace',
          name: item.namespace,
          tools: [{ type: 'function', name: 'run', parameters: { type: 'object' } }],
        })),
      })
      if (conflict) {
        assert.equal(response.status, stream ? 200 : 502, response.text)
        assert.match(response.text, /Inconsistent Responses tool identity/)
        assert.equal(f.logs[0].final_state, 'failed')
      } else {
        assert.equal(response.status, 200, response.text)
        assert.doesNotMatch(response.text, /event: error/)
        const events = stream
          ? response.text
              .split('\n')
              .filter((line) => line.startsWith('data: '))
              .map((line) => JSON.parse(line.slice(6)))
          : []
        const output = stream
          ? events.findLast((event) => event.type === 'response.completed').response.output
          : JSON.parse(response.text).output
        assert.deepEqual(
          output.map((item) => item.namespace),
          ['other', 'safe'],
        )
        assert.equal(f.logs[0].final_state, 'verified')
      }
    }
  })
}

test('Responses missing required function reports its readable namespace and name', async () => {
  for (const namespace of ['', 'safe']) {
    const fn = { type: 'function', name: 'known', parameters: { type: 'object', properties: {} } }
    const f = requiredToolFixture({
      frames: [
        frame({
          candidates: [
            { content: { role: 'model', parts: [{ text: 'answer without calling' }] }, finishReason: 'STOP' },
          ],
        }),
      ],
    })
    const response = await f.call(
      requestBody({
        tools: namespace ? [{ type: 'namespace', name: namespace, tools: [fn] }] : [fn],
        tool_choice: { type: 'function', name: 'known', ...(namespace ? { namespace } : {}) },
      }),
    )
    assert.equal(response.status, 502, response.text)
    const error = JSON.parse(response.text).error
    assert.equal(
      error.message,
      `Upstream completed without calling required function "${namespace ? 'safe.' : ''}known".`,
    )
  }
})

for (const failureMode of ['abort', 'throw']) {
  for (const usage of [{ input_tokens: 10, output_tokens: 5 }, null]) {
    test(`Responses EOF argument flush failure preserves current attempt usage and timing (${failureMode}, usage=${Boolean(usage)})`, async () => {
      const completed = []
      const charged = []
      const item = {
        type: 'function_call',
        id: 'fc_buffered',
        call_id: 'call_buffered',
        name: 'run',
        namespace: 'safe',
      }
      const previousUsage = { input_tokens: 100, output_tokens: 50 }
      const f = fixture({
        native: true,
        envIds: ['env-1', 'env-2'],
        getRoutingConfig: () => ({ gemini: { failover: { max_account_switches: 1 } } }),
        attemptsRepo: { complete: (_id, _attempt, value) => completed.push(value) },
        apiKeyStore: { recordUsage: (_record, value) => charged.push(value) },
        responseFactory: (attempt) =>
          Readable.from(
            attempt === 1
              ? [
                  `event: kin_provider_result\ndata: ${JSON.stringify({ provider_complete: false, usage: previousUsage })}\n\n`,
                  responsesEvent('response.failed', {
                    status: 503,
                    error: { code: 'gemini_upstream_unavailable', message: 'transient upstream failure' },
                  }),
                ]
              : [
                  responsesEvent('response.output_item.added', { output_index: 0, item: { ...item, arguments: '' } }),
                  responsesEvent('response.function_call_arguments.delta', {
                    output_index: 0,
                    item_id: item.id,
                    delta: '{"_client_toolS',
                  }),
                  responsesEvent('response.function_call_arguments.delta', {
                    output_index: 0,
                    item_id: item.id,
                    delta: 'ummary":"business"}',
                  }),
                  `event: kin_provider_result\ndata: ${JSON.stringify({ provider_complete: true, visible_output: true, usage })}\n\n`,
                ],
          ),
      })
      const response = await f.call(
        {
          model,
          input: 'continue',
          stream: true,
          tools: [
            {
              type: 'namespace',
              name: 'safe',
              tools: [
                {
                  type: 'function',
                  name: 'run',
                  parameters: { type: 'object', properties: { toolSummary: { type: 'string' } } },
                },
              ],
            },
          ],
        },
        {
          onWrite: (piece, _text, req) => {
            if (!piece.includes('response.function_call_arguments.delta')) return
            if (failureMode === 'throw') throw new Error('downstream write failed')
            req.emit('aborted')
          },
        },
      )
      assert.match(response.text, /business/)
      assert.doesNotMatch(response.text, /response.completed/)
      assert.equal(f.calls, 2)
      assert.equal(completed.length, 2)
      assert.equal(completed[0].terminalState, 'failed_retryable')
      const counts = (value) => value && { input_tokens: value.input_tokens, output_tokens: value.output_tokens }
      assert.deepEqual(counts(completed[0].usage), previousUsage)
      const terminalState = failureMode === 'abort' ? 'cancelled' : 'failed'
      assert.equal(completed[1].terminalState, terminalState)
      const attemptUsage = usage
      assert.deepEqual(
        counts(completed[1].usage),
        attemptUsage,
        'attempt evidence must not reuse the previous hop’s usage',
      )
      assert.ok(Number.isFinite(completed[1].ttftMs))
      assert.equal(f.logs[0].final_state, terminalState)
      assert.deepEqual(
        counts(f.logs[0].usage) ?? null,
        usage || previousUsage,
        'preserve upstream request-log fallback when the current attempt omits usage',
      )
      assert.ok(Number.isFinite(f.logs[0].first_token_ms))
      assert.deepEqual(charged, [], 'preserve the existing API key metering order')
    })
  }
}

for (const stream of [false, true]) {
  for (const completion of ['item-done', 'terminal']) {
    test(`Responses rejects conflicting ${completion} tool identities before namespace fallback (stream=${stream})`, async () => {
      const item = {
        type: 'function_call',
        id: 'fc_a',
        call_id: 'call_a',
        name: 'run',
        namespace: 'safe',
        arguments: '',
      }
      for (const changed of [
        { id: 'fc_b' },
        { call_id: 'call_b' },
        { id: 'fc_b', call_id: 'call_b' },
        { namespace: 'functions' },
        { name: 'other' },
      ]) {
        const { namespace, ...partial } = item
        const finalItem = { ...partial, ...changed, arguments: '{"_client_toolSummary":"business"}' }
        const f = fixture({
          native: true,
          frames: [
            responsesEvent('response.output_item.added', { output_index: 0, item }),
            responsesEvent('response.function_call_arguments.delta', {
              output_index: 0,
              item_id: item.id,
              delta: '{"_client_toolSummary":"business"}',
            }),
            ...(completion === 'item-done'
              ? [responsesEvent('response.output_item.done', { output_index: 0, item: finalItem })]
              : []),
            responsesEvent('response.completed', {
              response: { id: 'resp_conflict', status: 'completed', output: [finalItem] },
            }),
          ],
        })
        const response = await f.call({
          model,
          input: 'continue',
          stream,
          tools: [
            {
              type: 'namespace',
              name: 'safe',
              tools: ['run', 'other'].map((name) => ({
                type: 'function',
                name,
                parameters: { type: 'object', properties: { toolSummary: { type: 'string' } } },
              })),
            },
          ],
        })
        assert.equal(response.status, stream ? 200 : 502, JSON.stringify(changed) + response.text)
        assert.equal(f.logs[0].final_state, 'failed', JSON.stringify(changed))
        assert.doesNotMatch(
          response.text,
          /response.completed|business/,
          'reject before flushing arguments for the conflicting item',
        )
        assert.equal(f.calls, 1, 'the single-account fixture makes only one attempt')
      }
    })
  }

  test(`Responses rejects output index and id pointing to different known tools (stream=${stream})`, async () => {
    const items = ['a', 'b'].map((suffix) => ({
      type: 'function_call',
      id: `fc_${suffix}`,
      call_id: `call_${suffix}`,
      name: 'run',
      namespace: 'safe',
      arguments: '',
    }))
    const f = fixture({
      native: true,
      frames: [
        ...items.map((item, output_index) => responsesEvent('response.output_item.added', { output_index, item })),
        responsesEvent('response.function_call_arguments.delta', {
          output_index: 1,
          item_id: items[1].id,
          delta: '{"_client_toolSummary":"business"}',
        }),
        responsesEvent('response.output_item.done', {
          output_index: 0,
          item: { ...items[1], arguments: '{"_client_toolSummary":"business"}' },
        }),
      ],
    })
    const response = await f.call({
      model,
      input: 'continue',
      stream,
      tools: [
        {
          type: 'namespace',
          name: 'safe',
          tools: [
            {
              type: 'function',
              name: 'run',
              parameters: { type: 'object', properties: { toolSummary: { type: 'string' } } },
            },
          ],
        },
      ],
    })
    assert.equal(response.status, stream ? 200 : 502, response.text)
    assert.equal(f.logs[0].final_state, 'failed')
    assert.doesNotMatch(
      response.text,
      /response.completed|business/,
      'reject before flushing the other call’s arguments',
    )
  })
}

for (const stream of [false, true]) {
  test(`Responses bridge aliases retain namespace identity in history and replies (stream=${stream})`, async () => {
    const definitions = [
      { name: 'run', namespace: 'safe', aliases: 1 },
      { name: 'run', namespace: 'other', aliases: 0 },
      { name: 'run', aliases: 2 },
      { name: 'safe.run', aliases: 3 },
    ].map((tool, index) => {
      const properties = { toolSummary: { type: 'string' } }
      const args = { toolSummary: `summary ${index}` }
      for (let i = 1; i <= tool.aliases; i++) {
        const key = `_client_toolSummary${i === 1 ? '' : `_${i}`}`
        properties[key] = { type: 'string' }
        args[key] = `business ${index}/${i}`
      }
      const alias = `_client_toolSummary${tool.aliases === 0 ? '' : `_${tool.aliases + 1}`}`
      const wireArgs = { ...args, [alias]: args.toolSummary }
      delete wireArgs.toolSummary
      return { ...tool, parameters: { type: 'object', properties }, args, wireArgs }
    })
    const tools = definitions.map(({ name, namespace, parameters }) => {
      const tool = { type: 'function', name, parameters }
      return namespace ? { type: 'namespace', name: namespace, tools: [tool] } : tool
    })
    for (const completion of [
      'terminal-only',
      'fragmented',
      'item-done-without-identity',
      'terminal-with-call-id',
      'provider-complete',
    ]) {
      // "functions" is the global namespace even when the declaration is top-level.
      const calls = definitions.map((tool, index) => ({
        type: 'function_call',
        id: `fc_${index}`,
        call_id: `call_${index}`,
        name: tool.name,
        ...(tool.namespace ? { namespace: tool.namespace } : index === 2 ? { namespace: 'functions' } : {}),
        arguments: JSON.stringify({ ...tool.wireArgs, toolSummary: 'bridge noise' }),
      }))
      const input = calls.flatMap((call, index) => [
        { ...call, arguments: JSON.stringify(definitions[index].args) },
        { type: 'function_call_output', call_id: call.call_id, output: 'done' },
      ])
      const snapshots =
        completion === 'item-done-without-identity'
          ? calls.map(({ id, call_id, namespace, ...item }) => item)
          : completion === 'terminal-with-call-id'
            ? calls.map(({ id, namespace, ...item }) => item)
            : calls
      input.push({ role: 'user', content: 'continue' })
      const frames = []
      if (completion !== 'terminal-only') {
        for (const [index, call] of calls.entries()) {
          frames.push(
            responsesEvent('response.output_item.added', {
              output_index: index,
              item: { ...call, arguments: '' },
            }),
          )
        }
        // Interleave fragments and split keys so no delta alone contains valid JSON.
        for (let offset = 0; offset < Math.max(...calls.map((call) => call.arguments.length)); offset += 5) {
          for (const [index, call] of calls.entries()) {
            const delta = call.arguments.slice(offset, offset + 5)
            if (delta)
              frames.push(
                responsesEvent('response.function_call_arguments.delta', {
                  ...(offset % 10 === 0 ? { output_index: index } : {}),
                  item_id: call.id,
                  delta,
                }),
              )
          }
        }
        if (completion === 'fragmented' || completion === 'item-done-without-identity') {
          for (const [index, call] of calls.entries()) {
            if (completion === 'fragmented')
              frames.push(
                responsesEvent('response.function_call_arguments.done', {
                  output_index: index,
                  item_id: call.id,
                  arguments: call.arguments,
                }),
              )
            frames.push(responsesEvent('response.output_item.done', { output_index: index, item: snapshots[index] }))
          }
        }
      }
      frames.push(
        completion === 'provider-complete'
          ? `event: kin_provider_result\ndata: ${JSON.stringify({ provider_complete: true, visible_output: true, finish_reason: 'STOP' })}\n\n`
          : responsesEvent('response.completed', {
              response: {
                id: 'resp_aliases',
                status: 'completed',
                output: completion === 'item-done-without-identity' ? calls : snapshots,
              },
            }),
      )
      const f = fixture({ native: true, frames })
      const response = await f.call({ model, tools, input, stream })
      assert.equal(response.status, 200, response.text)
      const history = f.directCalls[0].bodyObj.input.filter((item) => item.type === 'function_call')
      assert.deepEqual(
        history.map((item) => JSON.parse(item.arguments)),
        definitions.map((tool) => tool.wireArgs),
        completion,
      )
      const events = stream
        ? response.text
            .split('\n')
            .filter((line) => line.startsWith('data: '))
            .map((line) => JSON.parse(line.slice(6)))
        : []
      const output = stream
        ? events.findLast((event) => event.type === 'response.completed').response.output
        : JSON.parse(response.text).output
      assert.deepEqual(
        output.map((item) => [item.name, item.namespace || '', JSON.parse(item.arguments)]),
        calls.map((call, index) => [call.name, call.namespace || '', definitions[index].args]),
        completion,
      )
      if (stream && completion !== 'terminal-only') {
        for (const [index, call] of calls.entries()) {
          const joined = events
            .filter((event) => event.type === 'response.function_call_arguments.delta' && event.item_id === call.id)
            .map((event) => event.delta)
            .join('')
          assert.deepEqual(JSON.parse(joined), definitions[index].args, `${completion}/${index}`)
          const doneIndex = events.findIndex(
            (event) => event.type === 'response.output_item.done' && event.item.id === call.id,
          )
          const deltaIndex = events.findIndex(
            (event) => event.type === 'response.function_call_arguments.delta' && event.item_id === call.id,
          )
          if (doneIndex !== -1) assert.ok(deltaIndex < doneIndex, 'restored arguments must precede item.done')
        }
      }
    }
  })
}

for (const stream of [false, true]) {
  test(`native Responses preserves namespace in nested forced choices (stream=${stream})`, async () => {
    const fn = { type: 'function', name: 'run', parameters: { type: 'object' } }
    const tools = [fn, ...['safe', 'unsafe'].map((name) => ({ type: 'namespace', name, tools: [fn] }))]
    for (const namespace of ['safe', 'unsafe', 'functions', '', undefined]) {
      const scope = namespace === undefined ? {} : { namespace }
      const expectedNamespace = namespace && namespace !== 'functions' ? namespace : ''
      for (const tool_choice of [
        { type: 'function', name: 'run', ...scope },
        { function: { name: 'run' }, ...scope },
      ]) {
        for (const replyNamespace of ['safe', 'unsafe', 'functions', undefined]) {
          const valid = (replyNamespace && replyNamespace !== 'functions' ? replyNamespace : '') === expectedNamespace
          const item = {
            type: 'function_call',
            id: 'fc_choice',
            call_id: 'call_choice',
            name: 'run',
            arguments: '{}',
            ...(replyNamespace === undefined ? {} : { namespace: replyNamespace }),
          }
          const f = fixture({
            native: true,
            frames: [
              responsesEvent('response.completed', {
                response: { id: 'resp_choice', status: 'completed', output: [item] },
              }),
            ],
          })
          const result = await f.call({ model, input: 'run the selected tool', tools, tool_choice, stream })
          assert.deepEqual(f.directCalls[0].bodyObj.tool_choice, { type: 'function', name: 'run', ...scope })
          assert.equal(result.status, valid ? 200 : 502, JSON.stringify({ tool_choice, replyNamespace, result }))
          assert.equal(f.logs[0].final_state, valid ? 'verified' : 'failed')
          if (valid) {
            if (stream) assert.match(result.text, /response.completed/)
            else assert.deepEqual(JSON.parse(result.text).output, [item])
          } else {
            assert.doesNotMatch(result.text, /response.completed|"call_id":"call_choice"/)
          }
        }
      }
    }
  })
}

for (const stream of [false, true]) {
  test(`native Responses enforces complete namespace identity (stream=${stream})`, async () => {
    for (const kind of ['function', 'custom']) {
      const tool = (name) => ({
        type: kind,
        name,
        ...(kind === 'function' ? { parameters: { type: 'object' } } : { format: { type: 'text' } }),
      })
      const tools = ['safe', 'unsafe'].map((name) => ({ type: 'namespace', name, tools: [tool('run')] }))
      // Flat dotted names must not alias a namespace; legacy "functions" denotes the global namespace.
      tools.push(tool('safe.run'), tool('global'))
      for (const allowedList of [false, true]) {
        const choice = { type: kind, namespace: 'safe', name: 'run' }
        for (const [name, namespace, valid] of [
          ['run', 'safe', true],
          ['run', 'unsafe', false],
          ['run', undefined, false],
          ['safe.run', undefined, false],
        ]) {
          const item = {
            type: kind === 'function' ? 'function_call' : 'custom_tool_call',
            id: 'fc_1',
            call_id: 'call_1',
            name,
            ...(namespace ? { namespace } : {}),
            ...(kind === 'function' ? { arguments: '{}' } : { input: 'echo test' }),
          }
          const releases = []
          const frames = [
            responsesEvent('response.output_item.added', { item, output_index: 0 }),
            responsesEvent('response.completed', {
              response: {
                id: 'resp_1',
                status: 'completed',
                output: [item],
                usage: { input_tokens: 10, output_tokens: 5 },
              },
            }),
          ]
          const f = fixture({
            native: true,
            frames,
            runtime: createMockSchedulerRuntime({ onRelease: ({ payload }) => releases.push(payload) }),
          })
          const res = await f.call({
            model,
            input: 'check',
            stream,
            tools,
            tool_choice: allowedList ? { type: 'allowed_tools', mode: 'required', tools: [choice] } : choice,
          })
          assert.equal(f.directCalls[0].wireProtocol, 'openai-responses')
          assert.equal(res.status, valid ? 200 : 502, res.text)
          if (valid) {
            if (stream) assert.equal(res.text, frames.join(''))
            else assert.deepEqual(JSON.parse(res.text).output, [item])
          } else {
            assert.match(res.text, /upstream_empty_stream/)
            assert.doesNotMatch(res.text, /response.completed|"call_id":"call_1"/)
            assert.equal(releases[0].error_class, 'request_protocol')
            assert.equal(releases[0].http_status, 200)
          }
        }
      }
      for (const namespace of [undefined, 'functions']) {
        const item = {
          type: kind === 'function' ? 'function_call' : 'custom_tool_call',
          name: 'global',
          ...(namespace ? { namespace } : {}),
          id: 'fc_global',
          call_id: 'call_global',
          arguments: '{}',
          input: 'text',
        }
        const f = fixture({
          native: true,
          frames: [
            responsesEvent('response.completed', {
              response: { id: 'resp_global', status: 'completed', output: [item] },
            }),
          ],
        })
        const res = await f.call({
          model,
          input: 'check',
          stream,
          tools,
          tool_choice: { type: kind, namespace: 'functions', name: 'global' },
        })
        assert.equal(res.status, 200, res.text)
      }
    }
  })
}

for (const stream of [false, true]) {
  test(`native Chat preserves legacy function_call and validates names (stream=${stream})`, async () => {
    const body = {
      model,
      stream,
      messages: [{ role: 'user', content: 'check' }],
      functions: [
        { name: 'lookup', parameters: { type: 'object' } },
        { name: 'other', parameters: { type: 'object' } },
      ],
      function_call: { name: 'lookup' },
    }
    const frames = [
      frame({
        id: 'chat_1',
        choices: [{ index: 0, delta: { function_call: { name: 'lookup', arguments: '{"q":' } }, finish_reason: null }],
      }),
      frame({
        id: 'chat_1',
        choices: [{ index: 0, delta: { function_call: { arguments: '"test"}' } }, finish_reason: null }],
      }),
      frame({
        id: 'chat_1',
        choices: [{ index: 0, delta: {}, finish_reason: 'function_call' }],
        usage: { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 },
      }),
      'data: [DONE]\n\n',
    ]
    const f = fixture({ native: true, frames })
    const res = await f.call(body, { path: '/v1/chat/completions' })
    assert.equal(f.directCalls[0].wireProtocol, 'openai-chat')
    assert.equal(res.status, 200, res.text)
    assert.equal(f.logs[0].usage.output_tokens, 5)
    if (stream) assert.equal(res.text, frames.join(''))
    else {
      const result = JSON.parse(res.text)
      assert.deepEqual(result.choices[0].message, {
        role: 'assistant',
        content: null,
        function_call: { name: 'lookup', arguments: '{"q":"test"}' },
      })
      assert.equal(result.choices[0].finish_reason, 'function_call')
    }
    for (const [name, choice] of [
      ['missing', 'auto'],
      ['other', { name: 'lookup' }],
      ['lookup', 'none'],
    ]) {
      const releases = []
      const invalid = fixture({
        native: true,
        frames: [
          frame({ choices: [{ delta: { function_call: { name, arguments: '{}' } }, finish_reason: 'function_call' }] }),
        ],
        runtime: createMockSchedulerRuntime({ onRelease: ({ payload }) => releases.push(payload) }),
      })
      const rejected = await invalid.call({ ...body, function_call: choice }, { path: '/v1/chat/completions' })
      assert.equal(rejected.status, 502, rejected.text)
      assert.equal(releases[0].error_class, 'request_protocol')
      assert.doesNotMatch(rejected.text, /"function_call"/)
    }
  })
}

for (const native of [false, true]) {
  test(`business completion evidence and in-flight count cover native=${native}`, async () => {
    const inferenceEvidence = createGeminiInferenceEvidence()
    const observed = []
    const f = fixture({
      native,
      inferenceEvidence,
      onDispatch: (n) => observed.push(n),
      frames: [
        frame(
          native
            ? { choices: [{ delta: { content: 'Hello' }, finish_reason: 'stop' }] }
            : { candidates: [{ content: { parts: [{ text: 'Hello' }] }, finishReason: 'STOP' }] },
        ),
        ...(native ? ['data: [DONE]\n\n'] : []),
      ],
    })
    const res = await f.call(
      { model, messages: [{ role: 'user', content: 'hello' }], stream: false },
      { path: '/v1/chat/completions' },
    )
    assert.equal(res.status, 200)
    assert.deepEqual(observed, [1])
    assert.equal(f.scheduler.inflightOf('env-validation'), 0)
    const evidence = f.scheduler.completionEvidence(
      { id: 'env-validation', inference_binding: 'a'.repeat(64) },
      'socks5h://192.0.2.1:1080',
    )
    assert.equal(evidence?.valid, true)
    assert.equal(evidence.model, 'gemini-4-neon')
  })
}

test('a late native error cannot become completion evidence or leak in-flight count', async () => {
  const f = fixture({
    native: true,
    frames: [
      frame({ choices: [{ delta: { content: 'partial' }, finish_reason: null }] }),
      frame({ error: { code: 400, message: 'bad request' } }),
    ],
  })
  const response = await f.call(
    { model, messages: [{ role: 'user', content: 'hello' }], stream: false },
    { path: '/v1/chat/completions' },
  )
  assert.ok(response.status >= 400)
  assert.equal(f.calls, 1)
  assert.equal(f.scheduler.inflightOf('env-validation'), 0)
  assert.equal(
    f.scheduler.completionEvidence(
      { id: 'env-validation', inference_binding: 'a'.repeat(64) },
      'socks5h://192.0.2.1:1080',
    ),
    null,
  )
})

test('non-streaming chat uses a streaming upstream body and collects the JSON response', async () => {
  const f = fixture({
    native: true,
    frames: [
      frame({ choices: [{ index: 0, delta: { content: 'ok' }, finish_reason: null }] }),
      frame({ choices: [{ index: 0, delta: {}, finish_reason: 'stop' }] }),
      'data: [DONE]\n\n',
    ],
  })
  const response = await f.call(
    { model, messages: [{ role: 'user', content: 'hello' }], stream: false },
    { path: '/v1/chat/completions' },
  )
  assert.equal(response.status, 200)
  assert.equal(f.calls, 1)
  assert.equal(f.directCalls[0].bodyObj.stream, true)
  assert.equal(JSON.parse(response.text).choices[0].message.content, 'ok')
})

for (const stream of [false, true]) {
  const text = 'partial or complete answer'
  const anthropicText = [
    frame({ type: 'message_start', message: { id: 'msg_evidence', role: 'assistant', content: [] } }),
    frame({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text } }),
  ]
  const anthropicReason = (stop_reason) => frame({ type: 'message_delta', delta: { stop_reason } })
  const anthropicStop = frame({ type: 'message_stop' })
  const responsesText = frame({ type: 'response.output_text.delta', delta: text })
  const responseTerminal = (type, status) =>
    frame({
      type,
      response: {
        id: 'resp_evidence',
        status,
        output: [{ type: 'message', content: [{ type: 'output_text', text }] }],
        ...(status === 'incomplete' ? { incomplete_details: { reason: 'other' } } : {}),
      },
    })
  const chatText = frame({ choices: [{ index: 0, delta: { content: text }, finish_reason: null }] })
  const chatFinish = (finish_reason) => frame({ choices: [{ index: 0, delta: {}, finish_reason }] })
  const done = 'data: [DONE]\n\n'
  for (const scenario of [
    {
      name: 'Anthropic complete',
      path: '/v1/messages',
      frames: [...anthropicText, anthropicReason('end_turn'), anthropicStop],
      valid: true,
    },
    {
      name: 'Anthropic missing message_stop',
      path: '/v1/messages',
      frames: [...anthropicText, anthropicReason('end_turn')],
      valid: false,
    },
    {
      name: 'Anthropic missing stop reason',
      path: '/v1/messages',
      frames: [...anthropicText, anthropicStop],
      valid: false,
    },
    {
      name: 'Anthropic paused turn',
      path: '/v1/messages',
      frames: [...anthropicText, anthropicReason('pause_turn'), anthropicStop],
      valid: false,
    },
    {
      name: 'Responses complete',
      path: '/v1/responses',
      frames: [responsesText, responseTerminal('response.completed', 'completed')],
      valid: true,
    },
    {
      name: 'Responses incomplete',
      path: '/v1/responses',
      frames: [responsesText, responseTerminal('response.incomplete', 'incomplete')],
      valid: false,
    },
    {
      name: 'Responses contradictory status',
      path: '/v1/responses',
      frames: [responsesText, responseTerminal('response.completed', 'incomplete')],
      valid: false,
    },
    { name: 'Responses DONE only', path: '/v1/responses', frames: [responsesText, done], valid: false },
    { name: 'Chat complete', path: '/v1/chat/completions', frames: [chatText, chatFinish('stop'), done], valid: true },
    {
      name: 'Chat unknown finish',
      path: '/v1/chat/completions',
      frames: [chatText, chatFinish('unknown'), done],
      valid: false,
    },
    { name: 'Chat DONE only', path: '/v1/chat/completions', frames: [chatText, done], valid: false },
  ]) {
    test(`native evidence requires actual successful terminal: ${scenario.name} (stream=${stream})`, async () => {
      const f = fixture({ native: true, providerResultCapability: false, frames: scenario.frames })
      const response = await f.call(
        { model, stream, max_tokens: 100, input: 'hello', messages: [{ role: 'user', content: 'hello' }] },
        { path: scenario.path },
      )
      const incomplete = /missing|contradictory|DONE only/.test(scenario.name)
      assert.equal(response.status, incomplete && !stream ? 502 : 200, response.text)
      assert.equal(f.logs[0].final_state, incomplete ? 'failed' : 'verified')
      if (incomplete) assert.match(response.text, /incomplete_response/)
      const evidence = f.scheduler.completionEvidence(
        { id: 'env-validation', inference_binding: 'a'.repeat(64) },
        'socks5h://192.0.2.1:1080',
      )
      assert.equal(evidence?.valid === true, scenario.valid)
      assert.doesNotMatch(response.text, /nativeProtocolCompletion|protocolComplete/)
      if (scenario.path === '/v1/messages') assert.equal(f.directCalls[0].providerResult, false)
    })
  }
}
for (const native of [false, true]) {
  for (const stream of [false, true]) {
    test(`stream terminal validation before tool contract (native=${native}, stream=${stream})`, async () => {
      for (const required of [false, true]) {
        for (const toolOnly of [false, true]) {
          const releases = []
          const completed = []
          const f = fixture({
            native,
            envIds: stream ? ['a', 'b'] : ['a'],
            runtime: createMockSchedulerRuntime({
              onRelease: ({ payload }) => releases.push(payload),
              onSwitch: () => assert.fail('a committed truncated stream must not retry'),
            }),
            attemptsRepo: { complete: (_id, _attempt, result) => completed.push(result) },
            frames: [
              frame({
                candidates: [
                  {
                    content: {
                      role: 'model',
                      parts: toolOnly ? [{ functionCall: { name: 'Read-file.v2', args: {} } }] : [{ text: 'partial' }],
                    },
                  },
                ],
                usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 },
              }),
            ],
          })
          const req = nativeRequest('gemini', stream, required ? 'required' : 'auto')
          const response = await f.call(req.body, { path: req.path })
          assert.match(response.text, /incomplete_response/)
          assert.doesNotMatch(response.text, /gemini_tool_call_required|"finishReason":"STOP"/)
          assert.equal(f.logs[0].final_state, 'failed')
          assert.equal(f.logs[0].usage.output_tokens, 5)
          assert.equal(releases.at(-1).outcome, 'error')
          assert.notEqual(releases.at(-1).error_class, 'request_protocol')
          assert.notEqual(completed.at(-1).errorScope, 'request')
          assert.equal(f.calls, 1)
          assert.equal(f.scheduler.inflightOf('env-validation'), 0)
        }
      }
    })

    test(`provider completion metadata cannot erase an earlier failure (native=${native}, stream=${stream})`, async () => {
      const providerFrame = (result) => `event: kin_provider_result\ndata: ${JSON.stringify(result)}\n\n`
      for (const location of ['header', 'body']) {
        const incomplete = { provider_complete: false, visible_output: true }
        const f = fixture({
          native,
          responseHeaders: location === 'header' ? { 'x-kin-provider-result': JSON.stringify(incomplete) } : {},
          frames: [
            ...(location === 'body' ? [providerFrame(incomplete)] : []),
            ...nativeFrames('gemini', { text: 'answer' }),
            providerFrame({ provider_complete: true, visible_output: true }),
          ],
        })
        const req = nativeRequest('gemini', stream)
        const response = await f.call(req.body, { path: req.path })
        assert.match(response.text, /incomplete_response/)
        assert.equal(f.logs[0].final_state, 'failed')
      }
    })
  }
}

for (const native of [false, true]) {
  test(`terminal validation retains late error, cancellation and usage (native=${native})`, async () => {
    for (const cancel of [false, true]) {
      const releases = [],
        completed = []
      const f = fixture({
        native,
        envIds: ['a', 'b'],
        runtime: createMockSchedulerRuntime({
          onSwitch: () => assert.fail('committed output must not retry'),
          onRelease: ({ payload }) => releases.push(payload),
        }),
        attemptsRepo: { complete: (_id, _attempt, result) => completed.push(result) },
        frames: [
          frame({
            candidates: [{ content: { parts: [{ text: 'partial' }] } }],
            usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 },
          }),
          frame({ error: { code: 503, status: 'UNAVAILABLE', message: 'synthetic provider error' } }),
        ],
      })
      const req = nativeRequest('gemini', true)
      await f.call(req.body, {
        path: req.path,
        onWrite: (_piece, text, req) => {
          if (cancel && text.includes('partial')) req.emit('aborted')
        },
      })
      assert.equal(f.calls, 1)
      assert.equal(releases.length, 1)
      assert.equal(releases[0].outcome, cancel ? 'aborted' : 'error')
      assert.equal(completed[0].terminalState, cancel ? 'cancelled' : 'failed')
      assert.equal(completed[0].usage.output_tokens, 5)
      assert.equal(f.logs[0].final_state, cancel ? 'cancelled' : 'failed')
      assert.notEqual(f.logs[0].error_code, 'gemini_tool_call_required')
    }
  })

  test(`explicit completion and normal limits remain usable (native=${native})`, async () => {
    for (const stream of [false, true]) {
      for (const finish of ['STOP', 'MAX_TOKENS', 'SAFETY', 'provider-header', 'provider-body']) {
        const chunk = {
          candidates: [
            {
              content: { parts: [{ text: 'answer' }] },
              ...(!finish.startsWith('provider') ? { finishReason: finish } : {}),
            },
          ],
        }
        const providerResult = {
          provider_complete: true,
          visible_output: true,
          finish_reason: 'STOP',
          usage: { input_tokens: 10, output_tokens: 5 },
        }
        const f = fixture({
          native,
          responseHeaders:
            finish === 'provider-header' ? { 'x-kin-provider-result': JSON.stringify(providerResult) } : {},
          frames: [
            frame(chunk),
            ...(finish === 'provider-body'
              ? [`event: kin_provider_result\ndata: ${JSON.stringify(providerResult)}\n\n`]
              : []),
          ],
        })
        const req = nativeRequest('gemini', stream)
        const response = await f.call(req.body, { path: req.path })
        assert.equal(response.status, 200, response.text)
        assert.equal(f.logs[0].final_state, 'verified')
        if (finish.startsWith('provider')) assert.equal(f.logs[0].usage.output_tokens, 5)
      }
    }
  })
}

for (const native of [false, true]) {
  test(`provider usage fragments retain counters exactly once (native=${native})`, async () => {
    const f = fixture({
      native,
      responseHeaders: {
        'x-kin-provider-result': JSON.stringify({
          provider_complete: true,
          usage: { input_tokens: 10, output_tokens: 5 },
        }),
      },
      frames: [
        ...nativeFrames('gemini', { text: 'answer' }),
        `event: kin_provider_result\ndata: ${JSON.stringify({ usage: { input_tokens: 11 } })}\n\n`,
      ],
    })
    const req = nativeRequest('gemini', false)
    const response = await f.call(req.body, { path: req.path })
    assert.equal(response.status, 200, response.text)
    assert.equal(f.logs.length, 1)
    assert.equal(f.logs[0].usage.input_tokens, 11)
    assert.equal(f.logs[0].usage.output_tokens, 5)
  })

  test(`intentional local output stops do not require worker EOF markers (native=${native})`, async () => {
    for (const stream of [false, true]) {
      for (const config of [{ maxOutputTokens: 1 }, { stopSequences: ['END'] }]) {
        const f = fixture({
          native,
          frames: [frame({ candidates: [{ content: { parts: [{ text: 'abcdENDtail' }] } }] })],
        })
        const req = nativeRequest('gemini', stream, 'required')
        req.body.generationConfig = config
        const response = await f.call(req.body, { path: req.path })
        assert.equal(response.status, 200, response.text)
        assert.equal(f.logs[0].final_state, 'verified')
        assert.doesNotMatch(response.text, /incomplete_response|ENDtail/)
      }
    }
  })
}

test('local native output cap cannot swallow a later tool-contract failure', async () => {
  const f = fixture({
    native: true,
    frames: [
      frame({
        candidates: [
          { content: { parts: [{ text: 'abcdefgh' }, { functionCall: { name: 'undeclared', args: {} } }] } },
        ],
      }),
    ],
  })
  const req = nativeRequest('gemini', false)
  req.body.generationConfig = { maxOutputTokens: 1 }
  const response = await f.call(req.body, { path: req.path })
  assert.equal(response.status, 502, response.text)
  assert.equal(f.logs[0].final_state, 'failed')
})

for (const protocol of ['anthropic', 'openai-chat', 'openai-responses', 'gemini']) {
  test(`native ${protocol} emits a terminal after a proven local length stop`, async () => {
    const event = (type, data) => `event: ${type}\ndata: ${JSON.stringify({ type, ...data })}\n\n`
    const text = 'abcdefgh'
    const frames =
      protocol === 'anthropic'
        ? [
            event('message_start', { message: { id: 'msg_limit', content: [] } }),
            event('content_block_start', { index: 0, content_block: { type: 'text', text: '' } }),
            event('content_block_delta', { index: 0, delta: { type: 'text_delta', text } }),
          ]
        : protocol === 'openai-chat'
          ? [frame({ choices: [{ index: 0, delta: { content: text }, finish_reason: null }] })]
          : protocol === 'openai-responses'
            ? [event('response.output_text.delta', { delta: text, output_index: 0 })]
            : [frame({ candidates: [{ content: { parts: [{ text }] } }] })]
    for (const stream of [false, true]) {
      const f = fixture({ native: true, frames: protocol === 'openai-chat' ? [...frames, 'data: [DONE]\n\n'] : frames })
      const req =
        protocol === 'anthropic' || protocol === 'gemini'
          ? nativeRequest(protocol, stream)
          : {
              path: protocol === 'openai-chat' ? '/v1/chat/completions' : '/v1/responses',
              body: { model, stream, input: 'hi', messages: [{ role: 'user', content: 'hi' }] },
            }
      if (protocol === 'gemini') req.body.generationConfig = { maxOutputTokens: 1 }
      else if (protocol === 'openai-responses') req.body.max_output_tokens = 1
      else req.body.max_tokens = 1
      const response = await f.call(req.body, { path: req.path })
      assert.equal(response.status, 200, response.text)
      assert.equal(f.logs[0].final_state, 'verified')
      assert.doesNotMatch(response.text, /incomplete_response|abcdefgh/)
      if (protocol === 'anthropic')
        assert.match(response.text, stream ? /event: message_stop/ : /"stop_reason":"max_tokens"/)
      else if (protocol === 'openai-chat') {
        assert.match(response.text, /"finish_reason":"length"/)
        if (stream) assert.match(response.text, /\[DONE\]/)
      } else if (protocol === 'openai-responses') {
        assert.match(response.text, /"status":"incomplete"/)
        assert.match(response.text, /"reason":"max_output_tokens"/)
      } else assert.match(response.text, /"finishReason":"MAX_TOKENS"/)
    }
  })
}

test('provider completion fills missing semantic terminal before native stream sentinel', async () => {
  const provider = `event: kin_provider_result\ndata: ${JSON.stringify({ provider_complete: true, visible_output: true, usage: { input_tokens: 10, output_tokens: 5 } })}\n\n`
  for (const protocol of ['anthropic', 'openai-chat', 'openai-responses', 'gemini']) {
    const frameText =
      protocol === 'anthropic'
        ? [
            frame({ type: 'message_start', message: { id: 'msg_test', content: [] } }),
            frame({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: 'answer' } }),
            frame({ type: 'message_stop' }),
          ]
        : protocol === 'openai-chat'
          ? [frame({ choices: [{ index: 0, delta: { content: 'answer' }, finish_reason: null }] }), 'data: [DONE]\n\n']
          : protocol === 'openai-responses'
            ? [frame({ type: 'response.output_text.delta', delta: 'answer', output_index: 0 }), 'data: [DONE]\n\n']
            : [frame({ candidates: [{ content: { parts: [{ text: 'answer' }] } }] })]
    const f = fixture({ native: true, frames: [...frameText, provider] })
    const req =
      protocol === 'gemini' || protocol === 'anthropic'
        ? nativeRequest(protocol, true)
        : {
            path: protocol === 'openai-chat' ? '/v1/chat/completions' : '/v1/responses',
            body: {
              model,
              stream: true,
              input: 'hi',
              messages: [{ role: 'user', content: 'hi' }],
              stream_options: { include_usage: true },
            },
          }
    const response = await f.call(req.body, { path: req.path })
    assert.equal(f.logs[0].final_state, 'verified')
    assert.doesNotMatch(response.text, /incomplete_response/)
    if (protocol === 'anthropic')
      assert.ok(response.text.indexOf('"stop_reason"') < response.text.indexOf('"type":"message_stop"'), response.text)
    if (protocol === 'openai-chat')
      assert.ok(response.text.indexOf('"finish_reason":"stop"') < response.text.indexOf('[DONE]'), response.text)
    if (protocol === 'openai-responses')
      assert.ok(response.text.indexOf('response.completed') < response.text.indexOf('[DONE]'), response.text)
    if (protocol === 'gemini') {
      assert.match(response.text, /"finishReason":"STOP"/)
      assert.equal((response.text.match(/"candidatesTokenCount":5/g) || []).length, 1)
    }
    if (protocol === 'openai-chat') assert.equal((response.text.match(/"completion_tokens":5/g) || []).length, 1)
    assert.equal(f.logs[0].usage.output_tokens, 5)
  }
})

for (const native of [false, true]) {
  test(`provider length completion preserves required-tool and streaming semantics (native=${native})`, async () => {
    for (const stream of [false, true]) {
      const f = fixture({
        native,
        frames: [
          frame({
            candidates: [{ content: { parts: [{ text: 'partial' }] } }],
            usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 },
          }),
          `event: kin_provider_result\ndata: ${JSON.stringify({ provider_complete: true, finish_reason: 'MAX_TOKENS', usage: { input_tokens: 11 } })}\n\n`,
        ],
      })
      const req = nativeRequest('gemini', stream, 'required')
      const response = await f.call(req.body, { path: req.path })
      assert.equal(response.status, 200, response.text)
      assert.match(response.text, /"finishReason":"MAX_TOKENS"/)
      assert.doesNotMatch(response.text, /gemini_tool_call_required/)
      assert.equal(f.logs[0].usage.output_tokens, 5)
      assert.equal(f.logs[0].usage.input_tokens, 11)
    }
  })
}

for (const protocol of ['anthropic', 'openai-chat', 'openai-responses', 'gemini']) {
  for (const stream of [false, true]) {
    test(`native ${protocol} rejects malformed trailing frames after completion (stream=${stream})`, async () => {
      const event = (type, data) => `event: ${type}\ndata: ${JSON.stringify({ type, ...data })}\n\n`
      const validFrames =
        protocol === 'anthropic' || protocol === 'gemini'
          ? nativeFrames(protocol, { text: 'synthetic answer' })
          : protocol === 'openai-chat'
            ? [
                frame({
                  choices: [{ index: 0, delta: { content: 'synthetic answer' }, finish_reason: 'stop' }],
                  usage: { prompt_tokens: 10, completion_tokens: 5 },
                }),
                'data: [DONE]\n\n',
              ]
            : [
                event('response.completed', {
                  response: {
                    id: 'synth',
                    status: 'completed',
                    output: [{ type: 'message', content: [{ type: 'output_text', text: 'synthetic answer' }] }],
                    usage: { input_tokens: 10, output_tokens: 5 },
                  },
                }),
              ]
      for (const tail of [
        'event: error\ndata: {"error":{"code":503',
        'event: error\ndata:\n\n',
        'event: error\ndata: [DONE]\n\n',
        'data: null\n\n',
        'data: []\n\n',
        'event: kin_provider_result\ndata: {"provider_complete":',
      ]) {
        const releases = [],
          completed = []
        const f = fixture({
          native: true,
          frames: [...validFrames, tail],
          runtime: createMockSchedulerRuntime({ onRelease: ({ payload }) => releases.push(payload) }),
          attemptsRepo: { complete: (_id, _attempt, result) => completed.push(result) },
        })
        const req =
          protocol === 'anthropic' || protocol === 'gemini'
            ? nativeRequest(protocol, stream)
            : {
                path: protocol === 'openai-chat' ? '/v1/chat/completions' : '/v1/responses',
                body: { model, stream, input: 'hi', messages: [{ role: 'user', content: 'hi' }] },
              }
        const response = await f.call(req.body, { path: req.path })
        assert.equal(f.logs[0].final_state, 'failed', `${tail}: ${response.text}`)
        assert.match(response.text, /upstream_empty_stream|gemini_inference_invalid_output|upstream_error/)
        assert.equal(releases.at(-1).outcome, 'error')
        assert.notEqual(releases.at(-1).error_class, 'request_protocol')
        assert.equal(completed.at(-1).terminalState, 'failed')
        assert.equal(f.calls, 1)
        assert.doesNotMatch(
          response.text,
          /\[DONE\]|event: message_stop|event: response.completed|"finishReason":"STOP"/,
        )
      }
    })
  }
}

for (const native of [false, true]) {
  test(`provider frame parsing retains usage and the first upstream error (native=${native})`, async () => {
    for (const explicitError of [false, true]) {
      for (const malformed of ['{', 'null', '[]', '']) {
        const releases = []
        const f = fixture({
          native,
          frames: [
            frame({
              candidates: [{ content: { parts: [{ text: 'synthetic' }] }, finishReason: 'STOP' }],
              usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 },
            }),
            ...(explicitError
              ? [frame({ error: { code: 503, status: 'UNAVAILABLE', message: 'synthetic unavailable' } })]
              : []),
            `event: kin_provider_result\ndata: ${malformed}\n\n`,
          ],
          runtime: createMockSchedulerRuntime({ onRelease: ({ payload }) => releases.push(payload) }),
        })
        const req = nativeRequest('gemini', true)
        const response = await f.call(req.body, { path: req.path })
        assert.equal(f.logs[0].final_state, 'failed', response.text)
        assert.equal(f.logs[0].usage.output_tokens, 5)
        assert.equal(releases.length, 1)
        assert.notEqual(releases[0].error_class, 'request_protocol')
        if (explicitError) {
          assert.equal(f.logs[0].error_code, 'gemini_upstream_unavailable')
          assert.equal(releases[0].error_class, 'overloaded529')
        }
        assert.doesNotMatch(response.text, /"finishReason":"STOP"/)
      }
    }
  })
}

for (const native of [false, true]) {
  test(`usage snapshots follow frame order without replaying old provider counters (native=${native})`, async () => {
    for (const lateUsage of [false, true]) {
      const f = fixture({
        native,
        frames: [
          frame({
            candidates: [{ content: { parts: [{ text: 'answer' }] } }],
            usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5 },
          }),
          `event: kin_provider_result\ndata: ${JSON.stringify({ provider_complete: true, usage: { input_tokens: 11 } })}\n\n`,
          frame({
            candidates: [{ finishReason: 'STOP' }],
            ...(lateUsage ? { usageMetadata: { promptTokenCount: 11, candidatesTokenCount: 6 } } : {}),
          }),
          'event: kin_provider_result\ndata: {"provider_complete":true}\n\n',
        ],
      })
      const req = nativeRequest('gemini', false)
      await f.call(req.body, { path: req.path })
      assert.equal(f.logs[0].final_state, 'verified')
      assert.equal(f.logs[0].usage.input_tokens, 11)
      assert.equal(f.logs[0].usage.output_tokens, lateUsage ? 6 : 5)
    }
  })

  test(`a transport reset does not replace an already parsed error (native=${native})`, async () => {
    const releases = []
    const f = fixture({
      native,
      frames: {
        async *[Symbol.asyncIterator]() {
          yield frame({
            candidates: [{ content: { parts: [{ text: 'partial' }] } }],
            usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5 },
          })
          yield frame({ error: { code: 429, status: 'RESOURCE_EXHAUSTED', message: 'quota exhausted' } })
          throw Object.assign(new Error('synthetic reset'), { code: 'ECONNRESET' })
        },
      },
      runtime: createMockSchedulerRuntime({ onRelease: ({ payload }) => releases.push(payload) }),
    })
    const req = nativeRequest('gemini', true)
    await f.call(req.body, { path: req.path })
    assert.equal(f.logs[0].error_code, 'gemini_quota_exhausted')
    assert.equal(f.logs[0].usage.output_tokens, 5)
    assert.equal(f.calls, 1)
    assert.equal(releases[0].http_status, 429)
  })

  test(`provider success cannot erase an abnormal Gemini terminal (native=${native})`, async () => {
    for (const stream of [false, true]) {
      const f = fixture({
        native,
        frames: [
          frame({
            candidates: [{ content: { parts: [{ text: 'partial' }] }, finishReason: 'MALFORMED_FUNCTION_CALL' }],
          }),
          'event: kin_provider_result\ndata: {"provider_complete":true,"finish_reason":"STOP"}\n\n',
        ],
      })
      const req = nativeRequest('gemini', stream, 'required')
      const response = await f.call(req.body, { path: req.path })
      assert.equal(f.logs[0].final_state, 'failed', response.text)
      assert.doesNotMatch(response.text, /gemini_tool_call_required|"finishReason":"STOP"/)
    }
  })
}

test('client cancellation during final buffered-text flush retains observed usage', async () => {
  const completed = []
  const f = fixture({
    native: false,
    attemptsRepo: { complete: (_id, _attempt, r) => completed.push(r) },
    frames: [
      frame({
        candidates: [{ content: { parts: [{ text: 'abc' }] } }],
        usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5 },
      }),
      'event: kin_provider_result\ndata: {"provider_complete":true,"usage":{"input_tokens":10,"output_tokens":5}}\n\n',
    ],
  })
  const req = nativeRequest('gemini', true)
  req.body.generationConfig = { stopSequences: ['NEVERMATCH'] }
  await f.call(req.body, {
    path: req.path,
    onWrite: (_piece, text, request) => {
      if (text.includes('abc')) request.emit('aborted')
    },
  })
  assert.equal(completed[0].terminalState, 'cancelled')
  assert.equal(completed[0].usage.output_tokens, 5)
  assert.equal(f.logs[0].usage.input_tokens, 10)
  assert.equal(f.logs[0].usage.output_tokens, 5)
})

for (const stream of [false, true]) {
  test(`Responses normal worker terminal retains local cap and rejects contradictions (stream=${stream})`, async () => {
    for (const contradictory of [false, true]) {
      const f = fixture({
        native: true,
        frames: [
          frame({ type: 'response.output_text.delta', delta: 'abcdefgh', output_index: 0 }),
          frame({
            type: 'response.completed',
            response: {
              id: 'synth',
              status: contradictory ? 'incomplete' : 'completed',
              output: [{ type: 'message', content: [{ type: 'output_text', text: 'abcdefgh' }] }],
            },
          }),
          'event: kin_provider_result\ndata: {"provider_complete":true}\n\n',
        ],
      })
      const response = await f.call({ model, stream, input: 'hi', ...(!contradictory ? { max_output_tokens: 1 } : {}) })
      if (contradictory) {
        assert.equal(f.logs[0].final_state, 'failed', response.text)
        assert.doesNotMatch(response.text, /response.completed|response.incomplete/)
      } else {
        assert.equal(f.logs[0].final_state, 'verified', response.text)
        assert.match(response.text, /"status":"incomplete"/)
        assert.match(response.text, /"reason":"max_output_tokens"/)
        assert.doesNotMatch(response.text, /abcdefgh|response.completed/)
      }
    }
  })
}

test('legacy Chat provider-only completion retains function_call finish reason', async () => {
  for (const stream of [false, true]) {
    const f = fixture({
      native: true,
      frames: [
        frame({
          id: 'chat_legacy',
          choices: [
            { index: 0, delta: { function_call: { name: 'lookup', arguments: '{"q":"test"}' } }, finish_reason: null },
          ],
        }),
        'event: kin_provider_result\ndata: {"provider_complete":true,"finish_reason":"function_call"}\n\n',
      ],
    })
    const response = await f.call(
      {
        model,
        stream,
        messages: [{ role: 'user', content: 'hi' }],
        functions: [{ name: 'lookup', parameters: { type: 'object' } }],
        function_call: { name: 'lookup' },
      },
      { path: '/v1/chat/completions' },
    )
    assert.equal(f.logs[0].final_state, 'verified')
    assert.match(response.text, /"finish_reason":"function_call"/)
    assert.doesNotMatch(response.text, /"finish_reason":"tool_calls"/)
  }
})

test('Responses synthesized output retains reasoning, message identity and tool arguments without duplicates', async () => {
  const event = (type, data) => frame({ type, ...data })
  for (const stream of [false, true]) {
    for (const done of [false, true]) {
      const message = { id: 'msg_preserved', type: 'message', role: 'assistant', status: 'in_progress', content: [] }
      const tool = {
        id: 'fc_preserved',
        type: 'function_call',
        call_id: 'call_preserved',
        name: 'lookup',
        arguments: '',
      }
      const f = fixture({
        native: true,
        frames: [
          event('response.output_item.done', {
            output_index: 0,
            item: { id: 'rs_preserved', type: 'reasoning', summary: [] },
          }),
          event('response.output_item.added', { output_index: 1, item: message }),
          event('response.output_text.delta', {
            output_index: 1,
            item_id: message.id,
            content_index: 0,
            delta: 'answer',
          }),
          ...(done
            ? [
                event('response.output_text.done', {
                  output_index: 1,
                  item_id: message.id,
                  content_index: 0,
                  text: 'answer',
                }),
                event('response.output_item.done', {
                  output_index: 1,
                  item: { ...message, status: 'completed', content: [{ type: 'output_text', text: 'answer' }] },
                }),
              ]
            : []),
          event('response.output_item.added', { output_index: 2, item: tool }),
          event('response.function_call_arguments.delta', { output_index: 2, item_id: tool.id, delta: '{"q":' }),
          event('response.function_call_arguments.delta', { output_index: 2, item_id: tool.id, delta: '"test"}' }),
          ...(done
            ? [
                event('response.function_call_arguments.done', {
                  output_index: 2,
                  item_id: tool.id,
                  arguments: '{"q":"test"}',
                }),
              ]
            : []),
          'event: kin_provider_result\ndata: {"provider_complete":true}\n\n',
        ],
      })
      const response = await f.call({
        model,
        stream,
        input: 'hi',
        tools: [{ type: 'function', name: 'lookup', parameters: { type: 'object' } }],
      })
      assert.equal(f.logs[0].final_state, 'verified', response.text)
      const result = stream
        ? response.text
            .split('\n')
            .filter((line) => line.startsWith('data: '))
            .map((line) => JSON.parse(line.slice(6)))
            .find((value) => value.type === 'response.completed')?.response
        : JSON.parse(response.text)
      assert.deepEqual(
        result.output.map((item) => item.id),
        ['rs_preserved', 'msg_preserved', 'fc_preserved'],
      )
      assert.equal(result.output[1].content[0].text, 'answer')
      assert.deepEqual(JSON.parse(result.output[2].arguments), { q: 'test' })
    }
  }
})

// A done frame that arrives without the streamed text makes clients that trust it blank the visible reply
// (pi-ai replaces the accumulated text with `item.content`), so the forwarded done frames must agree with
// the text this gateway actually sent.
function responsesDoneFrames(text) {
  return text
    .split('\n')
    .filter((line) => line.startsWith('data: '))
    .map((line) => JSON.parse(line.slice(6)))
}

test('Responses done frames that arrive empty are completed from the text already forwarded', async () => {
  const event = (type, data) => frame({ type, ...data })
  const message = { id: 'msg_empty_done', type: 'message', role: 'assistant', status: 'in_progress', content: [] }
  const f = fixture({
    native: true,
    frames: [
      event('response.output_item.added', { output_index: 0, item: message }),
      event('response.content_part.added', {
        output_index: 0,
        content_index: 0,
        part: { type: 'output_text', text: '' },
      }),
      event('response.output_text.delta', { output_index: 0, content_index: 0, delta: 'OPERATOR_FINAL_TEXT_VISIBLE' }),
      event('response.content_part.done', { output_index: 0, content_index: 0 }),
      event('response.output_item.done', { output_index: 0, item: { ...message, status: 'completed' } }),
      event('response.completed', {
        response: {
          id: 'resp_empty_done',
          status: 'completed',
          output: [
            {
              ...message,
              status: 'completed',
              content: [{ type: 'output_text', text: 'OPERATOR_FINAL_TEXT_VISIBLE' }],
            },
          ],
        },
      }),
      'event: kin_provider_result\ndata: {"provider_complete":true}\n\n',
    ],
  })
  const response = await f.call({ model, stream: true, input: 'hi' })
  assert.equal(f.logs[0].final_state, 'verified', response.text)
  const events = responsesDoneFrames(response.text)
  const partDone = events.find((e) => e.type === 'response.content_part.done')
  const itemDone = events.find((e) => e.type === 'response.output_item.done')
  assert.equal(partDone.part.type, 'output_text')
  assert.equal(partDone.part.text, 'OPERATOR_FINAL_TEXT_VISIBLE')
  assert.equal(itemDone.item.content.length, 1)
  assert.equal(itemDone.item.content[0].text, 'OPERATOR_FINAL_TEXT_VISIBLE')
  assert.equal(events.filter((e) => e.type === 'response.output_text.delta').length, 1)
  assert.equal(
    events.find((e) => e.type === 'response.completed').response.output[0].content[0].text,
    'OPERATOR_FINAL_TEXT_VISIBLE',
  )
})

test('Responses done frames that already carry text are forwarded unchanged', async () => {
  const event = (type, data) => frame({ type, ...data })
  const done = {
    id: 'msg_full_done',
    type: 'message',
    role: 'assistant',
    status: 'completed',
    content: [{ type: 'output_text', text: 'answer', annotations: [] }],
  }
  const f = fixture({
    native: true,
    frames: [
      event('response.output_item.added', { output_index: 0, item: { ...done, status: 'in_progress', content: [] } }),
      event('response.output_text.delta', { output_index: 0, content_index: 0, delta: 'answer' }),
      event('response.output_text.done', { output_index: 0, content_index: 0, text: 'answer' }),
      event('response.content_part.done', { output_index: 0, content_index: 0, part: done.content[0] }),
      event('response.output_item.done', { output_index: 0, item: done }),
      'event: kin_provider_result\ndata: {"provider_complete":true}\n\n',
    ],
  })
  const response = await f.call({ model, stream: true, input: 'hi' })
  assert.equal(f.logs[0].final_state, 'verified', response.text)
  const events = responsesDoneFrames(response.text)
  assert.deepEqual(events.find((e) => e.type === 'response.content_part.done').part, done.content[0])
  assert.deepEqual(events.find((e) => e.type === 'response.output_item.done').item, done)
  assert.equal(events.filter((e) => e.type === 'response.output_text.done').length, 1, 'no extra text.done is added')
})

test('Responses done frames never override non-empty upstream text with the streamed text', async () => {
  const event = (type, data) => frame({ type, ...data })
  const part = { type: 'output_text', text: 'Answer (final)', annotations: [] }
  const f = fixture({
    native: true,
    frames: [
      event('response.output_item.added', {
        output_index: 0,
        item: { id: 'msg_differs', type: 'message', content: [] },
      }),
      event('response.output_text.delta', { output_index: 0, content_index: 0, delta: 'answer' }),
      event('response.content_part.done', { output_index: 0, content_index: 0, part }),
      event('response.output_item.done', {
        output_index: 0,
        item: { id: 'msg_differs', type: 'message', role: 'assistant', status: 'completed', content: [part] },
      }),
      'event: kin_provider_result\ndata: {"provider_complete":true}\n\n',
    ],
  })
  const response = await f.call({ model, stream: true, input: 'hi' })
  assert.equal(f.logs[0].final_state, 'verified', response.text)
  const events = responsesDoneFrames(response.text)
  assert.deepEqual(events.find((e) => e.type === 'response.content_part.done').part, part)
  assert.deepEqual(events.find((e) => e.type === 'response.output_item.done').item.content, [part])
})

test('Responses empty done frames take the text of their own output item and leave tool items alone', async () => {
  const event = (type, data) => frame({ type, ...data })
  const tool = { id: 'fc_done', type: 'function_call', call_id: 'call_done', name: 'lookup', arguments: '' }
  const f = fixture({
    native: true,
    frames: [
      event('response.output_item.added', {
        output_index: 0,
        item: { id: 'msg_a', type: 'message', role: 'assistant', content: [] },
      }),
      event('response.output_text.delta', { output_index: 0, content_index: 0, delta: 'first' }),
      event('response.output_item.done', {
        output_index: 0,
        item: { id: 'msg_a', type: 'message', role: 'assistant', status: 'completed', content: [] },
      }),
      event('response.output_item.added', {
        output_index: 1,
        item: { id: 'msg_b', type: 'message', role: 'assistant', content: [] },
      }),
      event('response.output_text.delta', { output_index: 1, content_index: 0, delta: '第二' }),
      event('response.output_item.done', {
        output_index: 1,
        item: { id: 'msg_b', type: 'message', role: 'assistant', status: 'completed', content: [] },
      }),
      event('response.output_item.added', { output_index: 2, item: tool }),
      event('response.function_call_arguments.delta', { output_index: 2, item_id: tool.id, delta: '{"q":"x"}' }),
      event('response.function_call_arguments.done', { output_index: 2, item_id: tool.id, arguments: '{"q":"x"}' }),
      event('response.output_item.done', {
        output_index: 2,
        item: { ...tool, status: 'completed', arguments: '{"q":"x"}' },
      }),
      'event: kin_provider_result\ndata: {"provider_complete":true}\n\n',
    ],
  })
  const response = await f.call({
    model,
    stream: true,
    input: 'hi',
    tools: [{ type: 'function', name: 'lookup', parameters: { type: 'object' } }],
  })
  assert.equal(f.logs[0].final_state, 'verified', response.text)
  const done = responsesDoneFrames(response.text).filter((e) => e.type === 'response.output_item.done')
  assert.deepEqual(
    done.map((e) => e.item.content?.[0]?.text),
    ['first', '第二', undefined],
  )
  assert.equal('content' in done[2].item, false, 'a tool item gains no content')
  assert.equal(done[2].item.arguments, '{"q":"x"}')
})

test('Responses empty done frames never carry text beyond the local output cap', async () => {
  const event = (type, data) => frame({ type, ...data })
  const message = { id: 'msg_capped', type: 'message', role: 'assistant', status: 'in_progress', content: [] }
  const f = fixture({
    native: true,
    frames: [
      event('response.output_item.added', { output_index: 0, item: message }),
      event('response.output_text.delta', { output_index: 0, content_index: 0, delta: 'abcdefgh' }),
      event('response.content_part.done', { output_index: 0, content_index: 0 }),
      event('response.output_item.done', { output_index: 0, item: { ...message, status: 'completed' } }),
      event('response.completed', {
        response: {
          id: 'resp_capped',
          status: 'completed',
          output: [{ ...message, status: 'completed', content: [{ type: 'output_text', text: 'abcdefgh' }] }],
        },
      }),
      'event: kin_provider_result\ndata: {"provider_complete":true}\n\n',
    ],
  })
  const response = await f.call({ model, stream: true, input: 'hi', max_output_tokens: 1 })
  assert.equal(f.logs[0].final_state, 'verified', response.text)
  assert.doesNotMatch(response.text, /abcdefgh/)
  const events = responsesDoneFrames(response.text)
  const sent = events
    .filter((e) => e.type === 'response.output_text.delta')
    .map((e) => e.delta)
    .join('')
  assert.notEqual(sent, '')
  assert.equal(events.find((e) => e.type === 'response.content_part.done').part.text, sent)
  assert.equal(events.find((e) => e.type === 'response.output_item.done').item.content[0].text, sent)
})

function trackSchedulerTimers(t) {
  const activeTimers = new Map()
  const recordedTimers = []
  const hook = createHook({
    init: function initThinkingTimer(id, type, _trigger, resource) {
      if (type !== 'Timeout') return
      const trace = {}
      Error.captureStackTrace(trace, initThinkingTimer)
      const caller = trace.stack.split('\n').find((line) => line.includes('file://'))
      if (caller?.includes('/gemini/scheduler.mjs:')) {
        activeTimers.set(id, resource)
        recordedTimers.push(resource)
      }
    },
    destroy(id) {
      activeTimers.delete(id)
    },
  }).enable()
  t.after(async () => {
    await immediate()
    hook.disable()
    assert.equal(activeTimers.size, 0, 'all scheduler timers must be cleared on reader exit')
    assert.ok(
      recordedTimers.every((timer) => timer.hasRef()),
      'scheduler timers must stay ref-ed (no .unref() trap in Node 22)',
    )
  })
  return { activeTimers, recordedTimers }
}

function timedStream(plan, { endAt = null, errorAt = null } = {}) {
  const timers = []
  const stream = new Readable({
    read() {},
    destroy(err, cb) {
      for (const timer of timers) clearTimeout(timer)
      cb(err)
    },
  })
  for (const [delay, chunk] of plan) {
    timers.push(
      setTimeout(() => {
        if (!stream.destroyed) stream.push(chunk)
      }, delay),
    )
  }
  if (errorAt != null) {
    timers.push(
      setTimeout(() => {
        if (!stream.destroyed) stream.destroy(new Error('simulated upstream reset'))
      }, errorAt),
    )
  } else if (endAt != null) {
    timers.push(
      setTimeout(() => {
        if (!stream.destroyed) stream.push(null)
      }, endAt),
    )
  }
  return stream
}

for (const spec of [
  {
    protocol: 'anthropic',
    path: '/v1/messages',
    body: { model, stream: true, max_tokens: 256, messages: [{ role: 'user', content: 'think then answer' }] },
    thinkingChunks: [
      `event: message_start\ndata: ${JSON.stringify({ type: 'message_start', message: { id: 'msg_t1', model, usage: { input_tokens: 10, output_tokens: 0 } } })}\n\n`,
      `event: content_block_start\ndata: ${JSON.stringify({ type: 'content_block_start', index: 0, content_block: { type: 'thinking', thinking: 'step one' } })}\n\n`,
    ],
    thinkingMatch: /"thinking":"step one"/,
    finalChunks: [
      `event: content_block_stop\ndata: ${JSON.stringify({ type: 'content_block_stop', index: 0 })}\n\n`,
      `event: content_block_start\ndata: ${JSON.stringify({ type: 'content_block_start', index: 1, content_block: { type: 'text', text: 'final answer' } })}\n\n`,
      `event: content_block_stop\ndata: ${JSON.stringify({ type: 'content_block_stop', index: 1 })}\n\n`,
      `event: message_delta\ndata: ${JSON.stringify({ type: 'message_delta', delta: { stop_reason: 'end_turn' }, usage: { output_tokens: 5 } })}\n\n`,
      `event: message_stop\ndata: ${JSON.stringify({ type: 'message_stop' })}\n\n`,
    ],
  },
  {
    protocol: 'gemini',
    path: `/v1beta/models/${model}:streamGenerateContent?alt=sse`,
    body: { contents: [{ role: 'user', parts: [{ text: 'think then answer' }] }] },
    thinkingChunks: [
      frame({ candidates: [{ content: { role: 'model', parts: [{ thought: true, text: 'step one' }] } }] }),
    ],
    thinkingMatch: /"thought":true/,
    finalChunks: [
      frame({
        candidates: [{ content: { role: 'model', parts: [{ text: 'final answer' }] }, finishReason: 'STOP' }],
        usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 },
      }),
    ],
  },
  {
    protocol: 'openai-chat',
    path: '/v1/chat/completions',
    body: { model, stream: true, messages: [{ role: 'user', content: 'think then answer' }] },
    thinkingChunks: [
      frame({
        id: 'chatcmpl_t1',
        object: 'chat.completion.chunk',
        model,
        choices: [{ index: 0, delta: { role: 'assistant', reasoning_content: 'step one' }, finish_reason: null }],
      }),
    ],
    thinkingMatch: /"reasoning_content":"step one"/,
    finalChunks: [
      frame({
        id: 'chatcmpl_t1',
        object: 'chat.completion.chunk',
        model,
        choices: [{ index: 0, delta: { content: 'final answer' }, finish_reason: 'stop' }],
      }),
      'data: [DONE]\n\n',
    ],
  },
  {
    protocol: 'openai-responses',
    path: '/v1/responses',
    body: { model, stream: true, input: 'think then answer' },
    thinkingChunks: [
      frame({ type: 'response.created', response: { id: 'resp_t1', model, status: 'in_progress' } }),
      frame({ type: 'response.reasoning_summary_text.delta', output_index: 0, delta: 'step one' }),
    ],
    thinkingMatch: /"delta":"step one"/,
    finalChunks: [
      frame({ type: 'response.output_text.delta', output_index: 1, delta: 'final answer' }),
      frame({
        type: 'response.completed',
        response: {
          id: 'resp_t1',
          model,
          status: 'completed',
          output: [
            {
              id: 'msg_1',
              type: 'message',
              role: 'assistant',
              status: 'completed',
              content: [{ type: 'output_text', text: 'final answer' }],
            },
          ],
        },
      }),
      'data: [DONE]\n\n',
    ],
  },
]) {
  test(`thinking flush timer commits a single thinking chunk after default grace without a second frame (${spec.protocol})`, async (t) => {
    trackSchedulerTimers(t)
    const prevEnv = process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS
    delete process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS
    try {
      let openedAt = 0
      const commitTimes = []
      const writes = []
      const runtime = createMockSchedulerRuntime({
        onCommit: () => commitTimes.push(Date.now() - openedAt),
      })
      const f = fixture({
        native: true,
        runtime,
        responseFactory: () => {
          openedAt = Date.now()
          return timedStream(
            [
              [0, spec.thinkingChunks.join('')],
              [550, spec.finalChunks.join('')],
            ],
            { endAt: 560 },
          )
        },
      })
      const res = await f.call(spec.body, {
        path: spec.path,
        onWrite: (chunk) => writes.push({ at: Date.now() - openedAt, chunk }),
      })
      assert.equal(res.status, 200, res.text)
      assert.equal(f.logs[0].final_state, 'verified')
      const firstThinkingWrite = writes.find((w) => spec.thinkingMatch.test(w.chunk))
      assert.ok(firstThinkingWrite, `expected thinking write in ${JSON.stringify(writes)}`)
      assert.ok(
        firstThinkingWrite.at >= 200 && firstThinkingWrite.at < 500,
        `expected default 250ms timer flush before 550ms text arrival, got ${firstThinkingWrite.at}ms`,
      )
      assert.equal(commitTimes.length, 1, 'lease must commit once when thinking flushes')
      assert.ok(commitTimes[0] < 500, `expected lease commit before 550ms text arrival, got ${commitTimes[0]}ms`)
      assert.match(res.text, /final answer/)
      assert.equal(
        res.text.match(new RegExp(spec.thinkingMatch.source, 'g'))?.length,
        1,
        'thinking chunk must not be duplicated',
      )
    } finally {
      if (prevEnv === undefined) delete process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS
      else process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS = prevEnv
    }
  })
}

test('thinking flush timer cancels on pre-commit stream error and fails over without leaking attempt 1 thinking', async (t) => {
  trackSchedulerTimers(t)
  const prevEnv = process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS
  delete process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS
  try {
    const f = fixture({
      native: true,
      envIds: ['env-1', 'env-2'],
      getRoutingConfig: () => ({ gemini: { failover: { max_account_switches: 1 } } }),
      responseFactory: (attempt) => {
        if (attempt === 1) {
          // Single thinking frame at t=0, retryable SSE error at t=30ms, socket held open
          // past the 250ms grace window until t=360ms: timer must already be cleared!
          return timedStream(
            [
              [
                0,
                `event: message_start\ndata: ${JSON.stringify({ type: 'message_start', message: { id: 'msg_fail', model } })}\n\n` +
                  `event: content_block_start\ndata: ${JSON.stringify({ type: 'content_block_start', index: 0, content_block: { type: 'thinking', thinking: 'attempt-1-secret-thought' } })}\n\n`,
              ],
              [
                30,
                `event: error\ndata: ${JSON.stringify({ type: 'error', status: 503, error: { type: 'api_error', code: 'gemini_upstream_unavailable', message: 'transient upstream failure' } })}\n\n`,
              ],
            ],
            { endAt: 360 },
          )
        }
        return Readable.from([
          `event: message_start\ndata: ${JSON.stringify({ type: 'message_start', message: { id: 'msg_ok', model } })}\n\n`,
          `event: content_block_start\ndata: ${JSON.stringify({ type: 'content_block_start', index: 0, content_block: { type: 'text', text: 'recovered on env-2' } })}\n\n`,
          `event: content_block_stop\ndata: ${JSON.stringify({ type: 'content_block_stop', index: 0 })}\n\n`,
          `event: message_delta\ndata: ${JSON.stringify({ type: 'message_delta', delta: { stop_reason: 'end_turn' }, usage: { output_tokens: 4 } })}\n\n`,
          `event: message_stop\ndata: ${JSON.stringify({ type: 'message_stop' })}\n\n`,
        ])
      },
    })
    const res = await f.call(
      { model, stream: true, max_tokens: 256, messages: [{ role: 'user', content: 'hi' }] },
      { path: '/v1/messages' },
    )
    assert.equal(res.status, 200, res.text)
    assert.equal(f.calls, 2, 'pre-commit error must fail over to env-2')
    assert.match(res.text, /recovered on env-2/)
    assert.doesNotMatch(res.text, /attempt-1-secret-thought/, 'cancelled timer must not leak attempt 1 thinking')
  } finally {
    if (prevEnv === undefined) delete process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS
    else process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS = prevEnv
  }
})

test('thinking flush timer cancels on thinking-only empty terminal before EOF and fails over cleanly', async (t) => {
  trackSchedulerTimers(t)
  const prevEnv = process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS
  delete process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS
  try {
    const f = fixture({
      native: true,
      envIds: ['env-1', 'env-2'],
      getRoutingConfig: () => ({ gemini: { failover: { max_account_switches: 1 } } }),
      responseFactory: (attempt) => {
        if (attempt === 1) {
          // Thinking frame at t=0, empty STOP terminal at t=30ms, socket held open past 250ms grace until t=360ms.
          return timedStream(
            [
              [
                0,
                frame({
                  candidates: [{ content: { role: 'model', parts: [{ thought: true, text: 'empty-stop-thought' }] } }],
                }),
              ],
              [
                30,
                frame({
                  candidates: [{ content: { role: 'model', parts: [] }, finishReason: 'STOP' }],
                  usageMetadata: { promptTokenCount: 10, thoughtsTokenCount: 5, totalTokenCount: 15 },
                }),
              ],
            ],
            { endAt: 360 },
          )
        }
        return Readable.from([
          frame({
            candidates: [
              { content: { role: 'model', parts: [{ text: 'recovered after empty stop' }] }, finishReason: 'STOP' },
            ],
            usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 },
          }),
        ])
      },
    })
    const res = await f.call(
      { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
      { path: `/v1beta/models/${model}:streamGenerateContent?alt=sse` },
    )
    assert.equal(res.status, 200, res.text)
    assert.equal(f.calls, 2, 'thinking-only empty STOP must fail over to env-2')
    assert.match(res.text, /recovered after empty stop/)
    assert.doesNotMatch(res.text, /empty-stop-thought/, 'terminal frame must cancel thinking flush timer')
  } finally {
    if (prevEnv === undefined) delete process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS
    else process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS = prevEnv
  }
})

test('thinking flush timer clears cleanly on substantive frame, client abort, and transport error', async (t) => {
  trackSchedulerTimers(t)
  const thinkingFrame = frame({
    candidates: [{ content: { role: 'model', parts: [{ thought: true, text: 'pondering' }] } }],
  })

  // 1. Substantive frame before grace flushes immediately and clears timer.
  {
    let openedAt = 0
    const writes = []
    const f = fixture({
      native: true,
      thinkingCommitGraceMs: 250,
      responseFactory: () => {
        openedAt = Date.now()
        return timedStream(
          [
            [0, thinkingFrame],
            [30, frame({ candidates: [{ content: { role: 'model', parts: [{ text: 'fast answer' }] } }] })],
            [40, frame({ candidates: [{ content: { role: 'model', parts: [] }, finishReason: 'STOP' }] })],
          ],
          { endAt: 45 },
        )
      },
    })
    const res = await f.call(
      { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
      {
        path: `/v1beta/models/${model}:streamGenerateContent?alt=sse`,
        onWrite: (chunk) => writes.push({ at: Date.now() - openedAt, chunk }),
      },
    )
    assert.equal(res.status, 200, res.text)
    assert.ok(writes[0].at < 200, `substantive frame must flush immediately, got ${writes[0].at}ms`)
    assert.match(res.text, /pondering/)
    assert.match(res.text, /fast answer/)
  }

  // 2. Client abort before grace clears timer so no frame ever emits later.
  {
    const controller = new AbortController()
    const emitted = []
    const f = fixture({
      native: true,
      thinkingCommitGraceMs: 120,
      responseFactory: () => timedStream([[0, thinkingFrame]], { endAt: 500 }),
    })
    const abortTimer = setTimeout(() => controller.abort(new Error('client closed')), 30)
    try {
      await assert.rejects(
        f.scheduler.stream({
          model,
          inboundProtocol: 'gemini',
          rawInboundBody: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
          geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
          wantStream: true,
          signal: controller.signal,
          onRawSseFrame: (chunk) => emitted.push(chunk),
        }),
      )
    } finally {
      clearTimeout(abortTimer)
    }
    await new Promise((resolve) => setTimeout(resolve, 160))
    assert.equal(emitted.length, 0, 'aborted stream must never flush thinking after abort')
  }

  // 3. Transport error before grace clears timer so no frame ever emits later.
  {
    const emitted = []
    const f = fixture({
      native: true,
      thinkingCommitGraceMs: 120,
      getRoutingConfig: () => ({
        gemini: { failover: { max_account_switches: 0 } },
        failover: { max_same_account_retries: 0 },
      }),
      responseFactory: () => timedStream([[0, thinkingFrame]], { errorAt: 30 }),
    })
    await assert.rejects(
      f.scheduler.stream({
        model,
        inboundProtocol: 'gemini',
        rawInboundBody: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
        geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
        wantStream: true,
        onRawSseFrame: (chunk) => emitted.push(chunk),
      }),
    )
    await new Promise((resolve) => setTimeout(resolve, 160))
    assert.equal(emitted.length, 0, 'errored stream must never flush thinking after transport error')
  }
})

test('KIN_GEMINI_THINKING_COMMIT_GRACE_MS env override supports 0ms immediate commit, custom window, fallback, and negative opt-out', async (t) => {
  trackSchedulerTimers(t)
  const prevEnv = process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS
  const thinkingFrame = frame({
    candidates: [{ content: { role: 'model', parts: [{ thought: true, text: 'env-thought' }] } }],
  })
  const doneFrame = frame({
    candidates: [{ content: { role: 'model', parts: [{ text: 'env-answer' }] }, finishReason: 'STOP' }],
    usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 4, totalTokenCount: 14 },
  })
  const runTimed = async ({ pauseMs, explicitGrace } = {}) => {
    let openedAt = 0
    const writes = []
    const f = fixture({
      native: true,
      ...(explicitGrace !== undefined ? { thinkingCommitGraceMs: explicitGrace } : {}),
      responseFactory: () => {
        openedAt = Date.now()
        return timedStream(
          [
            [0, thinkingFrame],
            [pauseMs, doneFrame],
          ],
          { endAt: pauseMs + 10 },
        )
      },
    })
    const res = await f.call(
      { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
      {
        path: `/v1beta/models/${model}:streamGenerateContent?alt=sse`,
        onWrite: (chunk) => writes.push({ at: Date.now() - openedAt, chunk }),
      },
    )
    assert.equal(res.status, 200, res.text)
    return writes.find((w) => w.chunk.includes('env-thought'))?.at ?? -1
  }

  try {
    // 1. Env = 0 -> immediate flush on first thinking chunk (no wait for pauseMs).
    process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS = '0'
    const zeroMs = await runTimed({ pauseMs: 180 })
    assert.ok(zeroMs >= 0 && zeroMs < 80, `expected immediate flush for env=0, got ${zeroMs}ms`)

    // 2. Env = 70 -> timer flushes around 70ms before 280ms text arrival.
    process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS = '70'
    const customMs = await runTimed({ pauseMs: 280 })
    assert.ok(customMs >= 50 && customMs < 230, `expected ~70ms timer flush for env=70, got ${customMs}ms`)

    // 3. Invalid env falls back safely to default 250ms.
    process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS = 'not-a-number'
    const fallbackMs = await runTimed({ pauseMs: 480 })
    assert.ok(fallbackMs >= 200 && fallbackMs < 430, `expected default 250ms fallback, got ${fallbackMs}ms`)

    // 4. Explicit negative grace disables thinking-triggered commit until substantive text arrives.
    delete process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS
    const optOutMs = await runTimed({ pauseMs: 320, explicitGrace: -1 })
    assert.ok(optOutMs >= 290, `expected negative grace to hold until 320ms text, got ${optOutMs}ms`)
  } finally {
    if (prevEnv === undefined) delete process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS
    else process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS = prevEnv
  }
})

test('worker prompt_part_too_long envelope keeps its byte bounds through the scheduler error mapping (#2436)', async () => {
  // Raw CRAGGemini `error_json` shape: string `error`, top-level `code`, `limit` and `actual`.
  const envelope = {
    error: 'cold-reseed ACP prompt length (196215 bytes) exceeds safe single-part limit (190000 bytes)',
    code: 'prompt_part_too_long',
    source: 'worker',
    retryable: false,
    failoverable: false,
    limit: 190000,
    actual: 196215,
  }
  const hostEnvelope = {
    code: 'gemini_invalid_request',
    message: envelope.error,
    worker_code: 'prompt_part_too_long',
    retryable: false,
    failoverable: false,
    limit: 190000,
    actual: 196215,
  }
  for (const [name, body, expectDetails, native] of [
    ['complete bounds', envelope, { reason: 'prompt_part_too_long', limit: 190000, actual: 196215 }, false],
    [
      'python host forwarded bounds',
      hostEnvelope,
      { reason: 'prompt_part_too_long', limit: 190000, actual: 196215 },
      false,
    ],
    ['python host other worker_code', { ...hostEnvelope, worker_code: 'invalid_messages' }, undefined, false],
    ['missing bounds', { ...envelope, limit: undefined, actual: undefined }, undefined, false],
    ['non-integer bounds', { ...envelope, limit: 190000.5, actual: '196215' }, undefined, false],
    // Native direct client: the error object is mapCragWorkerError()'s own return value.
    [
      'native direct complete bounds',
      envelope,
      { reason: 'prompt_part_too_long', limit: 190000, actual: 196215 },
      true,
    ],
    ['native direct missing bounds', { ...envelope, limit: undefined, actual: undefined }, undefined, true],
  ]) {
    const f = fixture({
      native,
      responseStatus: 400,
      responseHeaders: { 'content-type': 'application/json' },
      directOutcome: () => ({ ok: false, fallback: false, error: mapCragWorkerError(400, body) }),
      responseFactory: () => Readable.from([Buffer.from(JSON.stringify(body))]),
    })
    await assert.rejects(
      f.scheduler.stream({
        model,
        inboundProtocol: 'gemini',
        rawInboundBody: { model, contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
        geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
        wantStream: false,
      }),
      (err) => {
        assert.equal(err.status, 400, name)
        assert.equal(err.code, 'gemini_invalid_request', name)
        assert.equal(err.workerCode, body.worker_code || body.code, name)
        assert.deepEqual(err.details, expectDetails, name)
        return true
      },
      name,
    )
    // Same worker envelope through the real public handler: only complete bounds on a streaming
    // Responses request become a `response.failed` terminal; anything else keeps the HTTP 400.
    const g = fixture({
      native,
      responseStatus: 400,
      responseHeaders: { 'content-type': 'application/json' },
      directOutcome: () => ({ ok: false, fallback: false, error: mapCragWorkerError(400, body) }),
      responseFactory: () => Readable.from([Buffer.from(JSON.stringify(body))]),
    })
    const out = await g.call({ model, input: 'hello', stream: true })
    if (expectDetails) {
      assert.equal(out.status, 200, name)
      assert.equal(out.text.trim().split('\n\n').length, 1, name)
      const [event, data] = out.text.trim().split('\n')
      assert.equal(event, 'event: response.failed', name)
      const failed = JSON.parse(data.slice('data: '.length)).response
      assert.equal(failed.status, 'failed', name)
      assert.deepEqual(failed.output, [], name)
      assert.equal(failed.error.code, 'context_length_exceeded', name)
      assert.equal(failed.error.limit, 190000, name)
      assert.equal(failed.error.actual, 196215, name)
      assert.doesNotMatch(out.text, /response\.completed|\[DONE\]/, name)
    } else {
      assert.equal(out.status, 400, name)
      assert.equal(JSON.parse(out.text).error.code, 'gemini_invalid_request', name)
    }
  }
})

test('agy maxMessageTokens context overflow returns a non-failover 400 instead of 502 → poison 422', async () => {
  // Production 12-02: a 715-message Codex history replayed after a host restart. agy fails before
  // calling Google; the Python host flattens it to gemini_inference_failed 502 with failover hints.
  const agyMessage =
    'Agent execution terminated due to error. agent executor error: generating and executing: ' +
    'serializing trajectory: maxMessageTokens must be positive, got 0'
  const envelopes = [
    [
      'python host flattened 502',
      {
        code: 'gemini_inference_failed',
        message: agyMessage,
        worker_code: 'acp_executor_error',
        upstream_status: 502,
        retryable: true,
        failoverable: true,
      },
    ],
    ['raw worker executor error', { error: agyMessage, code: 'acp_executor_error', source: 'worker' }],
    [
      'explicit context_length_exceeded',
      { code: 'context_length_exceeded', error: 'serializing trajectory: no messages fit in token budget' },
    ],
    [
      'serializing trajectory no messages fit',
      {
        code: 'acp_executor_error',
        error: 'agent executor error: serializing trajectory: no messages fit in token budget',
      },
    ],
  ]
  for (const [name, body] of envelopes) {
    for (const native of [false, true]) {
      const label = `${name} native=${native}`
      const runtime = createMockSchedulerRuntime()
      const opts = {
        native,
        runtime,
        envIds: ['env-a', 'env-b'],
        responseStatus: 502,
        responseHeaders: { 'content-type': 'application/json' },
        directOutcome: () => ({ ok: false, fallback: false, error: mapCragWorkerError(502, body) }),
        responseFactory: () => Readable.from([Buffer.from(JSON.stringify(body))]),
      }
      const f = fixture(opts)
      const out = await f.call(
        { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
        { path: `/v1beta/models/${model}:generateContent` },
      )
      assert.equal(out.status, 400, label)
      const err = JSON.parse(out.text).error
      assert.equal(err.code, 400, label)
      assert.equal(err.status, 'INVALID_ARGUMENT', label)
      assert.match(err.message, /input token count exceeds the maximum number of tokens allowed/i, label)
      assert.doesNotMatch(err.message, /maxMessageTokens/, label)
      assert.equal(native ? f.directCalls.length : f.calls, 1, `${label}: no failover to the second slot`)
      assert.equal(f.logs.at(-1)?.error_code, 'gemini_invalid_request', label)
      // Released as a request fault: 4xx, never a 5xx signature the poison guard could match.
      assert.equal(runtime.failures.length, 1, label)
      assert.equal(runtime.failures[0].failure.http_status, 400, label)
      assert.equal(runtime.failures[0].failure.error_class, 'context_too_long', label)

      // Codex on the Responses stream gets the response.failed terminal it compacts on.
      const g = fixture({ ...opts, runtime: createMockSchedulerRuntime() })
      const streamed = await g.call({ model, input: 'hello', stream: true })
      assert.equal(streamed.status, 200, label)
      const [event, data] = streamed.text.trim().split('\n')
      assert.equal(event, 'event: response.failed', label)
      const failed = JSON.parse(data.slice('data: '.length)).response
      assert.equal(failed.error.code, 'context_length_exceeded', label)
      assert.equal(failed.error.limit, undefined, label)
      assert.equal(native ? g.directCalls.length : g.calls, 1, label)

      // Anthropic /v1/messages returns Anthropic-compatible `prompt is too long` + invalid_request_error
      // so Claude Code auto-compact triggers reliably without refusal_guard rewrite.
      const h = fixture({ ...opts, runtime: createMockSchedulerRuntime() })
      const anth = await h.call(
        { model, max_tokens: 64, messages: [{ role: 'user', content: 'hello' }] },
        { path: '/v1/messages' },
      )
      assert.equal(anth.status, 400, `${label} anthropic`)
      const anthBody = JSON.parse(anth.text)
      assert.equal(anthBody.type, 'error', `${label} anthropic`)
      assert.equal(anthBody.error.type, 'invalid_request_error', `${label} anthropic`)
      assert.equal(anthBody.error.code, 'context_length_exceeded', `${label} anthropic`)
      assert.match(anthBody.error.message, /^prompt is too long:/i, `${label} anthropic`)
      assert.equal(anthBody.error.details?.reason, 'context_length_exceeded', `${label} anthropic`)
      assert.doesNotMatch(anthBody.error.message, /上游不支持/, `${label} anthropic`)
      assert.equal(native ? h.directCalls.length : h.calls, 1, `${label} anthropic`)
    }
  }
})

test('context_length_exceeded formats standard compact-trigger errors across OpenAI Chat, Responses, Anthropic and Gemini Native', async () => {
  const agyMessage =
    'Agent execution terminated due to error. agent executor error: generating and executing: ' +
    'serializing trajectory: maxMessageTokens must be positive, got 0'
  const cleanMsg =
    'The input token count exceeds the maximum number of tokens allowed for this model. ' +
    'Compact or truncate the conversation history and retry.'
  const envelopes = [
    ['legacy agy 502 maxMessageTokens', 502, { error: agyMessage, code: 'acp_executor_error', source: 'worker' }],
    [
      'craggemini 0.6.12 direct 400 context_length_exceeded',
      400,
      {
        error: cleanMsg,
        code: 'context_length_exceeded',
        source: 'worker',
        retryable: false,
        failoverable: false,
      },
    ],
    [
      'craggemini 0.6.12 nested OpenAI 400 context_length_exceeded',
      400,
      {
        error: {
          type: 'invalid_request_error',
          code: 'context_length_exceeded',
          message: cleanMsg,
        },
      },
    ],
    [
      'python host forwarded 400 worker_code=context_length_exceeded',
      400,
      {
        code: 'gemini_invalid_request',
        worker_code: 'context_length_exceeded',
        message: cleanMsg,
        upstream_status: 400,
        retryable: false,
        failoverable: false,
      },
    ],
  ]

  for (const [name, status, body] of envelopes) {
    for (const native of [false, true]) {
      const label = `${name} native=${native}`
      const makeOpts = () => {
        const runtime = createMockSchedulerRuntime()
        return {
          runtime,
          opts: {
            native,
            runtime,
            envIds: ['env-a', 'env-b'],
            responseStatus: status,
            responseHeaders: { 'content-type': 'application/json' },
            directOutcome: () => ({ ok: false, fallback: false, error: mapCragWorkerError(status, body) }),
            responseFactory: () => Readable.from([Buffer.from(JSON.stringify(body))]),
          },
        }
      }

      // 1. OpenAI Chat (non-stream & stream): HTTP 400 with top-level error.code = 'context_length_exceeded'
      for (const stream of [false, true]) {
        const { runtime, opts } = makeOpts()
        const f = fixture(opts)
        const out = await f.call(
          { model, stream, messages: [{ role: 'user', content: 'hello' }] },
          { path: '/v1/chat/completions' },
        )
        assert.equal(out.status, 400, `${label} chat stream=${stream}`)
        const parsed = JSON.parse(out.text)
        assert.equal(parsed.error.type, 'invalid_request_error', `${label} chat stream=${stream}`)
        assert.equal(parsed.error.code, 'context_length_exceeded', `${label} chat stream=${stream}`)
        assert.doesNotMatch(parsed.error.message, /maxMessageTokens/, `${label} chat stream=${stream}`)
        assert.equal(native ? f.directCalls.length : f.calls, 1, `${label} chat no failover`)
        assert.equal(runtime.failures.length, 1, `${label} chat failures`)
        assert.equal(runtime.failures[0].failure.http_status, 400, `${label} chat status`)
        assert.equal(runtime.failures[0].failure.error_class, 'context_too_long', `${label} chat error_class`)
      }

      // 2. OpenAI Responses (non-stream): HTTP 400 with top-level error.code = 'context_length_exceeded'
      {
        const { runtime, opts } = makeOpts()
        const f = fixture(opts)
        const out = await f.call({ model, input: 'hello', stream: false }, { path: '/v1/responses' })
        assert.equal(out.status, 400, `${label} responses non-stream`)
        const parsed = JSON.parse(out.text)
        assert.equal(parsed.error.type, 'invalid_request_error', `${label} responses non-stream`)
        assert.equal(parsed.error.code, 'context_length_exceeded', `${label} responses non-stream`)
        assert.equal(native ? f.directCalls.length : f.calls, 1, `${label} responses non-stream no failover`)
        assert.equal(runtime.failures[0].failure.error_class, 'context_too_long', `${label} responses non-stream`)
      }

      // 3. OpenAI Responses (stream): HTTP 200 SSE response.failed with error.code = 'context_length_exceeded'
      {
        const { runtime, opts } = makeOpts()
        const f = fixture(opts)
        const out = await f.call({ model, input: 'hello', stream: true }, { path: '/v1/responses' })
        assert.equal(out.status, 200, `${label} responses stream`)
        const [event, data] = out.text.trim().split('\n')
        assert.equal(event, 'event: response.failed', `${label} responses stream`)
        const failed = JSON.parse(data.slice('data: '.length)).response
        assert.equal(failed.error.code, 'context_length_exceeded', `${label} responses stream`)
        assert.equal(native ? f.directCalls.length : f.calls, 1, `${label} responses stream no failover`)
        assert.equal(runtime.failures[0].failure.error_class, 'context_too_long', `${label} responses stream`)
      }

      // 4. Anthropic Messages (non-stream & stream): HTTP 400 invalid_request_error with prompt-too-long semantics
      for (const stream of [false, true]) {
        const { runtime, opts } = makeOpts()
        const f = fixture(opts)
        const out = await f.call(
          { model, max_tokens: 64, stream, messages: [{ role: 'user', content: 'hello' }] },
          { path: '/v1/messages' },
        )
        assert.equal(out.status, 400, `${label} anthropic stream=${stream}`)
        const parsed = JSON.parse(out.text)
        assert.equal(parsed.type, 'error', `${label} anthropic stream=${stream}`)
        assert.equal(parsed.error.type, 'invalid_request_error', `${label} anthropic stream=${stream}`)
        assert.equal(parsed.error.code, 'context_length_exceeded', `${label} anthropic stream=${stream}`)
        assert.match(parsed.error.message, /^prompt is too long:/i, `${label} anthropic stream=${stream}`)
        assert.doesNotMatch(parsed.error.message, /maxMessageTokens/, `${label} anthropic stream=${stream}`)
        assert.equal(native ? f.directCalls.length : f.calls, 1, `${label} anthropic no failover`)
        assert.equal(runtime.failures[0].failure.error_class, 'context_too_long', `${label} anthropic`)
      }

      // 5. Gemini Native: keeps HTTP 400 INVALID_ARGUMENT
      {
        const { runtime, opts } = makeOpts()
        const f = fixture(opts)
        const out = await f.call(
          { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
          { path: `/v1beta/models/${model}:generateContent` },
        )
        assert.equal(out.status, 400, `${label} gemini`)
        const err = JSON.parse(out.text).error
        assert.equal(err.code, 400, `${label} gemini`)
        assert.equal(err.status, 'INVALID_ARGUMENT', `${label} gemini`)
        assert.equal(native ? f.directCalls.length : f.calls, 1, `${label} gemini no failover`)
        assert.equal(runtime.failures[0].failure.error_class, 'context_too_long', `${label} gemini`)
      }
    }
  }
})

test('passthrough undeclared tool call includes diagnostic rawName and cleanName across all 4 protocols (#2289)', async () => {
  const specs = [
    {
      protocol: 'gemini',
      path: `/v1beta/models/${model}:streamGenerateContent?alt=sse`,
      body: {
        contents: [{ role: 'user', parts: [{ text: 'run' }] }],
        tools: [{ functionDeclarations: [{ name: 'known_tool', parameters: { type: 'object', properties: {} } }] }],
      },
      frames: (toolName) => [
        frame({
          candidates: [
            {
              content: { role: 'model', parts: [{ functionCall: { id: 'c1', name: toolName, args: {} } }] },
              finishReason: 'STOP',
            },
          ],
        }),
      ],
    },
    {
      protocol: 'openai-responses',
      path: '/v1/responses',
      body: {
        model,
        stream: true,
        input: 'run',
        tools: [{ type: 'function', name: 'known_tool', parameters: { type: 'object', properties: {} } }],
      },
      frames: (toolName) => [
        `event: response.output_item.added\ndata: ${JSON.stringify({
          type: 'response.output_item.added',
          output_index: 0,
          item: { type: 'function_call', id: 'fc_1', call_id: 'call_1', name: toolName, arguments: '{}' },
        })}\n\n`,
      ],
    },
    {
      protocol: 'openai-chat',
      path: '/v1/chat/completions',
      body: {
        model,
        stream: true,
        messages: [{ role: 'user', content: 'run' }],
        tools: [{ type: 'function', function: { name: 'known_tool', parameters: { type: 'object', properties: {} } } }],
      },
      frames: (toolName) => [
        frame({
          id: 'chatcmpl_badtool',
          object: 'chat.completion.chunk',
          model,
          choices: [
            {
              index: 0,
              delta: {
                role: 'assistant',
                tool_calls: [
                  { index: 0, id: 'call_1', type: 'function', function: { name: toolName, arguments: '{}' } },
                ],
              },
              finish_reason: null,
            },
          ],
        }),
      ],
    },
    {
      protocol: 'anthropic',
      path: '/v1/messages',
      body: {
        model,
        stream: true,
        max_tokens: 256,
        messages: [{ role: 'user', content: 'run' }],
        tools: [{ name: 'known_tool', input_schema: { type: 'object', properties: {} } }],
      },
      frames: (toolName) => [
        `event: message_start\ndata: ${JSON.stringify({
          type: 'message_start',
          message: { id: 'msg_badtool', model, usage: { input_tokens: 10, output_tokens: 0 } },
        })}\n\n`,
        `event: content_block_start\ndata: ${JSON.stringify({
          type: 'content_block_start',
          index: 0,
          content_block: { type: 'tool_use', id: 'toolu_1', name: toolName, input: {} },
        })}\n\n`,
      ],
    },
  ]

  for (const spec of specs) {
    for (const [toolName, expectedDiag, forbidClean] of [
      ['mcp_crag_ghost_tool', 'rawName="mcp_crag_ghost_tool", cleanName="ghost_tool"', false],
      ['phantom_tool', 'rawName="phantom_tool"', true],
    ]) {
      const f = fixture({
        native: true,
        getRoutingConfig: () => ({ gemini: { failover: { max_account_switches: 0 } } }),
        responseFactory: () => Readable.from(spec.frames(toolName)),
      })
      const res = await f.call(spec.body, { path: spec.path })
      assert.equal(res.status, 502, `${spec.protocol} ${toolName}: ${res.text}`)
      assert.equal(f.logs.length, 1, `${spec.protocol} ${toolName}`)
      assert.equal(f.logs[0].error_code, 'gemini_inference_invalid_output', `${spec.protocol} ${toolName}`)
      assert.ok(
        f.logs[0].error_message.includes(expectedDiag),
        `${spec.protocol} ${toolName}: expected ${expectedDiag} in log error_message=${f.logs[0].error_message}`,
      )
      if (forbidClean) {
        assert.ok(
          !f.logs[0].error_message.includes('cleanName='),
          `${spec.protocol} ${toolName}: unexpected cleanName in ${f.logs[0].error_message}`,
        )
      }
    }
  }
})

test('503 queue_full with omitted retryable defaults to retryable=false and skips same_account_retry (#2286)', async () => {
  const queueFullBody = { code: 'queue_full', message: 'slot queue saturated' }
  const mapped = mapCragWorkerError(503, queueFullBody)
  assert.equal(mapped.code, 'gemini_operation_busy')
  assert.equal(mapped.status, 503)
  assert.equal(mapped.retryable, false)
  assert.equal(mapped.failoverable, true)

  const unavailableMapped = mapCragWorkerError(503, { code: 'account_circuit_open', message: 'circuit open' })
  assert.equal(unavailableMapped.code, 'gemini_native_worker_unavailable')
  assert.equal(unavailableMapped.retryable, false)
  assert.equal(unavailableMapped.failoverable, true)

  for (const native of [true, false]) {
    const db = new DatabaseSync(':memory:')
    applyMigrations(db)
    const attemptsRepo = new RequestAttemptsRepo(db)
    const f = fixture({
      native,
      envIds: ['env-only'],
      attemptsRepo,
      responseStatus: 503,
      responseHeaders: { 'content-type': 'application/json' },
      getRoutingConfig: () => ({
        gemini: { failover: { max_account_switches: 2 } },
        failover: { same_account_retry_delay_ms: 0 },
      }),
      directOutcome: () => ({ ok: false, fallback: false, error: mapCragWorkerError(503, queueFullBody) }),
      responseFactory: () => Readable.from([Buffer.from(JSON.stringify(queueFullBody))]),
    })
    await assert.rejects(
      f.scheduler.stream({
        requestId: `req-2286-${native}`,
        model,
        inboundProtocol: 'gemini',
        rawInboundBody: { model, contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
        geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
        wantStream: false,
      }),
      (err) => err.code === 'gemini_operation_busy' && err.retryable === false,
    )
    const rows = attemptsRepo.list(`req-2286-${native}`)
    assert.equal(rows.length, 1, `native=${native}: must not same_account_retry queue_full`)
    assert.equal(rows[0].action, 'stop', `native=${native}`)
    db.close()

    // With a second account available, queue_full still fails over cleanly (failoverable defaults to true).
    let attempt = 0
    const g = fixture({
      native,
      envIds: ['env-1', 'env-2'],
      getRoutingConfig: () => ({ gemini: { failover: { max_account_switches: 1 } } }),
      directOutcome: () => {
        attempt += 1
        if (attempt === 1) return { ok: false, fallback: false, error: mapCragWorkerError(503, queueFullBody) }
        return {
          ok: true,
          res: Object.assign(
            Readable.from([
              frame({
                candidates: [
                  { content: { role: 'model', parts: [{ text: 'served by env-2' }] }, finishReason: 'STOP' },
                ],
                usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 },
              }),
            ]),
            { statusCode: 200, headers: { 'content-type': 'text/event-stream' } },
          ),
        }
      },
      responseFactory: (callNo) => {
        if (callNo === 1) {
          return Object.assign(Readable.from([Buffer.from(JSON.stringify(queueFullBody))]), {
            statusCode: 503,
            headers: { 'content-type': 'application/json' },
          })
        }
        return Readable.from([
          frame({
            candidates: [{ content: { role: 'model', parts: [{ text: 'served by env-2' }] }, finishReason: 'STOP' }],
            usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 },
          }),
        ])
      },
    })
    const okRes = await g.call(
      { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
      { path: `/v1beta/models/${model}:generateContent` },
    )
    assert.equal(okRes.status, 200, `native=${native}: ${okRes.text}`)
    assert.match(okRes.text, /served by env-2/)
  }
})

test('non-passthrough routes.mjs thinking flush timer honors resolveThinkingCommitGraceMs and cleans up (#2375)', async (t) => {
  const activeRouteTimers = new Map()
  const recordedRouteTimers = []
  const hook = createHook({
    init: function initRouteTimer(id, type, _trigger, resource) {
      if (type !== 'Timeout') return
      const trace = {}
      Error.captureStackTrace(trace, initRouteTimer)
      const caller = trace.stack.split('\n').find((line) => line.includes('file://'))
      if (caller?.includes('/gemini/routes.mjs:') || caller?.includes('/gemini/scheduler.mjs:')) {
        activeRouteTimers.set(id, resource)
        recordedRouteTimers.push(resource)
      }
    },
    destroy(id) {
      activeRouteTimers.delete(id)
    },
  }).enable()
  t.after(async () => {
    await immediate()
    hook.disable()
    assert.equal(activeRouteTimers.size, 0, 'all routes/scheduler thinking timers must be cleared')
    assert.ok(
      recordedRouteTimers.every((timer) => timer.hasRef()),
      'routes/scheduler thinking timers must stay ref-ed',
    )
  })

  const prevEnv = process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS
  const thinkingFrame = frame({
    candidates: [{ content: { role: 'model', parts: [{ thought: true, text: 'non-pt-step-1' }] } }],
  })
  const finalFrame = frame({
    candidates: [{ content: { role: 'model', parts: [{ text: 'non-pt-answer' }] }, finishReason: 'STOP' }],
    usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 },
  })
  try {
    // 1. Default 250ms grace flushes a single thinking chunk via real timer (no 15s stall, no second thinking chunk).
    delete process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS
    {
      let openedAt = 0
      const commitTimes = []
      const writes = []
      const f = fixture({
        native: false,
        runtime: createMockSchedulerRuntime({ onCommit: () => commitTimes.push(Date.now() - openedAt) }),
        responseFactory: () => {
          openedAt = Date.now()
          return timedStream(
            [
              [0, thinkingFrame],
              [550, finalFrame],
            ],
            { endAt: 560 },
          )
        },
      })
      const res = await f.call(
        { contents: [{ role: 'user', parts: [{ text: 'think then answer' }] }] },
        {
          path: `/v1beta/models/${model}:streamGenerateContent?alt=sse`,
          onWrite: (chunk) => writes.push({ at: Date.now() - openedAt, chunk }),
        },
      )
      assert.equal(res.status, 200, res.text)
      const firstThinkingWrite = writes.find((w) => w.chunk.includes('non-pt-step-1'))
      assert.ok(firstThinkingWrite, `expected thinking write in ${JSON.stringify(writes)}`)
      assert.ok(
        firstThinkingWrite.at >= 200 && firstThinkingWrite.at < 500,
        `expected ~250ms timer flush before 550ms text arrival, got ${firstThinkingWrite.at}ms`,
      )
      assert.equal(commitTimes.length, 1, 'lease must commit once when routes.mjs timer flushes')
      assert.ok(commitTimes[0] < 500, `expected lease commit before 550ms, got ${commitTimes[0]}ms`)
      assert.match(res.text, /non-pt-answer/)
    }

    // 2. KIN_GEMINI_THINKING_COMMIT_GRACE_MS=0 flushes immediately on first thinking chunk.
    process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS = '0'
    {
      let openedAt = 0
      const writes = []
      const f = fixture({
        native: false,
        responseFactory: () => {
          openedAt = Date.now()
          return timedStream(
            [
              [0, thinkingFrame],
              [200, finalFrame],
            ],
            { endAt: 210 },
          )
        },
      })
      const res = await f.call(
        { contents: [{ role: 'user', parts: [{ text: 'think immediately' }] }] },
        {
          path: `/v1beta/models/${model}:streamGenerateContent?alt=sse`,
          onWrite: (chunk) => writes.push({ at: Date.now() - openedAt, chunk }),
        },
      )
      assert.equal(res.status, 200, res.text)
      const firstThinkingWrite = writes.find((w) => w.chunk.includes('non-pt-step-1'))
      assert.ok(
        firstThinkingWrite && firstThinkingWrite.at < 80,
        `expected immediate flush for env=0, got ${firstThinkingWrite?.at}ms`,
      )
    }

    // 3. Pre-commit SSE error before grace cancels timer and fails over without leaking attempt-1 thinking.
    delete process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS
    {
      const f = fixture({
        native: false,
        envIds: ['env-1', 'env-2'],
        getRoutingConfig: () => ({ gemini: { failover: { max_account_switches: 1 } } }),
        responseFactory: (attempt) => {
          if (attempt === 1) {
            return timedStream(
              [
                [
                  0,
                  frame({
                    candidates: [{ content: { role: 'model', parts: [{ thought: true, text: 'secret-attempt-1' }] } }],
                  }),
                ],
                [
                  30,
                  frame({
                    error: {
                      code: 503,
                      status: 'UNAVAILABLE',
                      message: 'transient error before grace',
                    },
                  }),
                ],
              ],
              { endAt: 360 },
            )
          }
          return Readable.from([
            frame({
              candidates: [{ content: { role: 'model', parts: [{ text: 'recovered-non-pt' }] }, finishReason: 'STOP' }],
              usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 },
            }),
          ])
        },
      })
      const res = await f.call(
        { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
        { path: `/v1beta/models/${model}:streamGenerateContent?alt=sse` },
      )
      assert.equal(res.status, 200, res.text)
      assert.equal(f.calls, 2, 'pre-commit error must fail over to env-2')
      assert.match(res.text, /recovered-non-pt/)
      assert.doesNotMatch(res.text, /secret-attempt-1/, 'cancelled timer must not leak attempt-1 thinking')
    }

    // 4. Client abort before grace clears routes.mjs thinking timer so no chunk ever emits after abort.
    delete process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS
    {
      const writes = []
      const f = fixture({
        native: false,
        getRoutingConfig: () => ({ gemini: { failover: { max_account_switches: 0 } } }),
        responseFactory: () => timedStream([[0, thinkingFrame]], { endAt: 500 }),
      })
      const req = new EventEmitter()
      req.method = 'POST'
      req.url = `/v1beta/models/${model}:streamGenerateContent?alt=sse`
      req.headers = { 'content-type': 'application/json' }
      req.socket = { remoteAddress: '127.0.0.1' }
      req.apiKeyKind = 'master'
      req.apiKeyRecord = { id: 'master', group_type: 'all' }
      req.body = { contents: [{ role: 'user', parts: [{ text: 'abort before grace' }] }] }
      const res = new EventEmitter()
      res.statusCode = 200
      res.headers = {}
      res.writableEnded = false
      res.destroyed = false
      res.setHeader = (k, v) => {
        res.headers[k.toLowerCase()] = v
      }
      res.writeHead = (s, h = {}) => {
        res.statusCode = s
        for (const [k, v] of Object.entries(h)) res.headers[k.toLowerCase()] = v
      }
      res.write = (chunk) => {
        writes.push(String(chunk))
        return true
      }
      res.end = (chunk) => {
        if (chunk) writes.push(String(chunk))
        res.writableEnded = true
        res.emit('finish')
      }
      const abortTimer = setTimeout(() => res.emit('close'), 30)
      try {
        await f.handler(req, res)
      } finally {
        clearTimeout(abortTimer)
      }
      await new Promise((resolve) => setTimeout(resolve, 320))
      assert.equal(writes.length, 0, 'aborted non-passthrough stream must never flush thinking after abort')
    }
  } finally {
    if (prevEnv === undefined) delete process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS
    else process.env.KIN_GEMINI_THINKING_COMMIT_GRACE_MS = prevEnv
  }
})

for (const scenario of [
  {
    name: 'Gemini native stream tail disconnect keeps 200 verified (non-passthrough sawFinish, #2392)',
    route: `/v1beta/models/${model}:streamGenerateContent?alt=sse`,
    body: { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
    marker: '"text":"done"',
    frames: [
      frame({
        candidates: [{ content: { role: 'model', parts: [{ text: 'done' }] }, finishReason: 'STOP' }],
        usageMetadata: { promptTokenCount: 14, candidatesTokenCount: 6, totalTokenCount: 20 },
      }),
    ],
    native: false,
  },
  {
    name: 'Gemini native stream tail disconnect keeps 200 verified (passthrough, #2392)',
    route: `/v1beta/models/${model}:streamGenerateContent?alt=sse`,
    body: { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
    marker: '"finishReason":"STOP"',
    frames: [
      frame({
        candidates: [{ content: { role: 'model', parts: [{ text: 'done' }] }, finishReason: 'STOP' }],
        usageMetadata: { promptTokenCount: 14, candidatesTokenCount: 6, totalTokenCount: 20 },
      }),
    ],
    native: true,
  },
  {
    name: 'Gemini Responses passthrough stream tail disconnect keeps 200 verified (#2392)',
    route: '/v1/responses',
    body: { model, input: 'hello', stream: true },
    marker: 'response.completed',
    frames: [
      `event: response.completed\ndata: ${JSON.stringify({
        type: 'response.completed',
        response: {
          id: 'resp_gem_tail',
          status: 'completed',
          output: [{ type: 'message', content: [{ type: 'output_text', text: 'done' }] }],
          usage: { input_tokens: 14, output_tokens: 6 },
        },
      })}\n\n`,
    ],
    native: true,
  },
]) {
  test(scenario.name, async (t) => {
    const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'gem-tail-close-'))
    const store = new RequestLogStore({ dataDir, mode: 'normal' })
    t.after(() => {
      store.close()
      fs.rmSync(dataDir, { recursive: true, force: true })
    })

    // Hold scheduler.stream()'s post-stream releaseLease until the real client socket
    // closes after reading the terminal SSE frame (exact #2392 comment 1 race:
    // controller.signal.aborted flips true before scheduler.stream() returns `turn`).
    let markResClosed = null
    let resClosedBeforeReturn = false
    const resClosed = new Promise((resolve) => {
      markResClosed = resolve
    })
    const runtime = createMockSchedulerRuntime()
    const origRelease = runtime.releaseLease.bind(runtime)
    runtime.releaseLease = async (...args) => {
      await Promise.race([resClosed, new Promise((r) => setTimeout(r, 300))])
      return origRelease(...args)
    }
    const f = fixture({
      native: scenario.native,
      runtime,
      requestLog: store,
      frames: scenario.frames,
    })
    const handler = createGeminiPublicHandler({
      scheduler: f.scheduler,
      readBody: async () => scenario.body,
      json: (res, status, payload) => {
        if (!res.headersSent) res.writeHead(status, { 'content-type': 'application/json' })
        res.end(JSON.stringify(payload))
      },
      requestLog: store,
      groupsRepo: { rateMultiplier: () => 1 },
    })

    let resolveHandler = null
    const handlerDone = new Promise((resolve) => {
      resolveHandler = resolve
    })
    const server = http.createServer(async (req, res) => {
      req.apiKeyKind = 'managed'
      req.apiKeyRecord = { id: 'key-gem-tail', group_id: 1, group_type: 'gemini' }
      req.body = scenario.body
      res.once('close', () => {
        if (!res.writableEnded) resClosedBeforeReturn = true
        markResClosed()
      })
      try {
        await handler(req, res)
      } finally {
        resolveHandler()
      }
    })
    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
    t.after(() => {
      server.closeAllConnections?.()
      return new Promise((resolve) => server.close(resolve))
    })

    await new Promise((resolve) => {
      let seen = ''
      const creq = http.request(
        {
          host: '127.0.0.1',
          port: server.address().port,
          agent: false,
          method: 'POST',
          path: scenario.route,
          headers: { 'content-type': 'application/json', connection: 'close' },
        },
        (cres) => {
          cres.on('data', (chunk) => {
            seen += chunk
            if (seen.includes(scenario.marker)) {
              creq.destroy()
              resolve()
            }
          })
          cres.on('end', resolve)
          cres.on('close', resolve)
          cres.on('error', () => resolve())
        },
      )
      creq.on('error', () => resolve())
      creq.end(JSON.stringify(scenario.body))
    })
    await handlerDone
    await new Promise((resolve) => setTimeout(resolve, 50))

    assert.equal(resClosedBeforeReturn, true, 'client socket must close before res.end() to exercise abort race')
    const rows = store.db
      .prepare(
        'SELECT status, final_state, error_code, input_tokens, output_tokens FROM usage_logs ORDER BY created_at',
      )
      .all()
    assert.deepEqual(
      rows.map((r) => ({ ...r })),
      [{ status: 200, final_state: 'verified', error_code: null, input_tokens: 14, output_tokens: 6 }],
    )
  })
}

test('Gemini public handler persists one 200 verified row on post-res.end() close-before-finish without abort wipe (#2370)', async (t) => {
  const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'gem-post-end-close-'))
  const store = new RequestLogStore({ dataDir, mode: 'normal' })
  t.after(() => {
    store.close()
    fs.rmSync(dataDir, { recursive: true, force: true })
  })
  let abortCalls = 0
  const origAbort = store.abort.bind(store)
  store.abort = (ctx) => {
    abortCalls++
    return origAbort(ctx)
  }

  const body = { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] }
  const f = fixture({
    native: false,
    requestLog: store,
    frames: [
      frame({
        candidates: [{ content: { role: 'model', parts: [{ text: 'ok' }] }, finishReason: 'STOP' }],
        usageMetadata: { promptTokenCount: 12, candidatesTokenCount: 4, totalTokenCount: 16 },
      }),
    ],
  })
  const handler = createGeminiPublicHandler({
    scheduler: f.scheduler,
    readBody: async () => body,
    json: (res, status, payload) => {
      if (!res.headersSent) res.writeHead(status, { 'content-type': 'application/json' })
      res.end(JSON.stringify(payload))
    },
    requestLog: store,
    groupsRepo: { rateMultiplier: () => 1 },
  })

  let handlerDone = null
  const finished = new Promise((resolve) => {
    handlerDone = resolve
  })
  const server = http.createServer(async (req, res) => {
    req.apiKeyKind = 'managed'
    req.apiKeyRecord = { id: 'key-gem-post-end', group_id: 1, group_type: 'gemini' }
    req.body = body
    let holdClose = null
    res.end = () => {
      Object.defineProperty(res, 'writableEnded', { value: true, configurable: true })
      Object.defineProperty(res, 'writableFinished', { value: false, configurable: true })
      holdClose = () => {
        res.socket?.destroy()
      }
      return res
    }
    try {
      await handler(req, res)
      assert.equal(res.writableEnded, true)
      assert.equal(res.writableFinished, false)
    } finally {
      if (holdClose) holdClose()
      handlerDone()
    }
  })
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  t.after(() => {
    server.closeAllConnections?.()
    return new Promise((resolve) => server.close(resolve))
  })

  await new Promise((resolve) => {
    const creq = http.request(
      {
        host: '127.0.0.1',
        port: server.address().port,
        agent: false,
        method: 'POST',
        path: `/v1beta/models/${model}:streamGenerateContent?alt=sse`,
        headers: { 'content-type': 'application/json', connection: 'close' },
      },
      (cres) => {
        cres.resume()
        cres.on('end', resolve)
        cres.on('close', resolve)
        cres.on('error', () => resolve())
      },
    )
    creq.on('error', () => resolve())
    creq.end(JSON.stringify(body))
  })
  await finished
  await new Promise((resolve) => setTimeout(resolve, 50))

  assert.equal(abortCalls, 0, 'bindLifecycle abort must not fire before close fallback persists')
  const rows = store.db
    .prepare('SELECT status, final_state, error_code, input_tokens, output_tokens FROM usage_logs ORDER BY created_at')
    .all()
  assert.deepEqual(
    rows.map((r) => ({ ...r })),
    [{ status: 200, final_state: 'verified', error_code: null, input_tokens: 12, output_tokens: 4 }],
  )
})

// #2572: CRAGGemini strips max_tokens / maxOutputTokens, so the control plane enforces the limit itself and cancels
// the upstream turn (cancelDirectTurn). CRAGGemini answers that cancel with an in-stream error frame (409 `cancelled`
// / "native turn cancelled") plus an incomplete provider result. That echo of our own cancel must not turn the
// truncated result into a 502: the client gets 200 with stop_reason max_tokens / finishReason MAX_TOKENS.
for (const [protocol, stream] of [
  ['anthropic', false],
  ['anthropic', true],
  ['gemini', false],
  ['gemini', true],
]) {
  test(`local max_tokens stop survives the CRAGGemini cancel echo (${protocol}, stream=${stream})`, async () => {
    const longText = Array.from({ length: 300 }, (_, i) => i + 1).join(' ')
    let live = null
    const f = fixture({
      native: true,
      responseFactory: () => {
        live = new Readable({ read() {} })
        return live
      },
      onCancel: () => {
        setTimeout(() => {
          if (protocol === 'anthropic') {
            live.push(
              `event: error\ndata: ${JSON.stringify({ type: 'error', error: { type: 'api_error', message: 'native turn cancelled', code: 'cancelled' } })}\n\n`,
            )
          } else {
            live.push(frame({ error: { code: 409, message: 'native turn cancelled', status: 'ABORTED' } }))
          }
          live.push(
            `event: kin_provider_result\ndata: ${JSON.stringify({ provider_complete: false, visible_output: true })}\n\n`,
          )
          live.push(null)
        }, 5)
      },
    })
    const sse = (ev, obj) => `event: ${ev}\ndata: ${JSON.stringify(obj)}\n\n`
    const request =
      protocol === 'anthropic'
        ? {
            path: '/v1/messages',
            body: { model, max_tokens: 16, stream, messages: [{ role: 'user', content: 'count' }] },
          }
        : {
            path: `/v1beta/models/${model}:${stream ? 'streamGenerateContent?alt=sse' : 'generateContent'}`,
            body: {
              contents: [{ role: 'user', parts: [{ text: 'count' }] }],
              generationConfig: { maxOutputTokens: 16 },
            },
          }
    const pending = f.call(request.body, { path: request.path })
    while (!live) await new Promise((resolve) => setImmediate(resolve))
    if (f.directCalls[0].wireProtocol === 'anthropic') {
      live.push(
        sse('message_start', {
          type: 'message_start',
          message: { id: 'msg_x', type: 'message', role: 'assistant', model, content: [], usage: { input_tokens: 3 } },
        }),
      )
      live.push(
        sse('content_block_start', {
          type: 'content_block_start',
          index: 0,
          content_block: { type: 'text', text: '' },
        }),
      )
      for (let i = 0; i < longText.length; i += 40) {
        live.push(
          sse('content_block_delta', {
            type: 'content_block_delta',
            index: 0,
            delta: { type: 'text_delta', text: longText.slice(i, i + 40) },
          }),
        )
      }
    } else {
      for (let i = 0; i < longText.length; i += 40) {
        live.push(frame({ candidates: [{ content: { role: 'model', parts: [{ text: longText.slice(i, i + 40) }] } }] }))
      }
    }
    const res = await pending
    assert.equal(res.status, 200, res.text.slice(0, 400))
    assert.equal(f.cancellations, 1, 'the local stop must cancel the upstream turn')
    assert.doesNotMatch(res.text, /native turn cancelled/)
    if (protocol === 'anthropic') {
      assert.match(res.text, /"stop_reason":"max_tokens"/)
      if (stream) assert.match(res.text, /event: message_stop/)
    } else {
      assert.match(res.text, /"finishReason":"MAX_TOKENS"/)
    }
    assert.ok(res.text.length > 0)
  })
}
