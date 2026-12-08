import { test, before, after, beforeEach } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { once } from 'node:events'
import { fileURLToPath } from 'node:url'
import { WebSocket } from 'ws'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { StickyRouter } from '../../src/lib/pool/sticky-router.mjs'
import { listVms } from '../../src/lib/vm/vm-registry.mjs'
import { createSchedulerRuntime, formatNodeKey } from '../../src/lib/scheduler/scheduler-runtime.mjs'
import {
  createResponsesWsHandler,
  createSseJsonBridge,
  decodeResponseInterrupt,
  expandPreviousResponse,
  interruptTargetResponseId,
  isProtocolWarmup,
  responseInterruptAcceptedFrame,
} from '../../src/lib/protocol/responses-ws.mjs'
import { buildResponsesInProgressKeepalive } from '../../src/lib/protocol/stream-keepalive.mjs'

const __dirname = path.dirname(fileURLToPath(import.meta.url))
const REPO_ROOT = path.resolve(__dirname, '../..')

function resolveSchedulerBin() {
  for (const candidate of [
    process.env.KIN_SCHEDULER_BIN,
    path.join(REPO_ROOT, 'bin', process.platform === 'win32' ? 'kin-scheduler.exe' : 'kin-scheduler'),
    '/tmp/vm2api-sched-m3-target/release/kin-scheduler',
    '/tmp/vm2api-sched-target/release/kin-scheduler',
  ]) {
    if (candidate && fs.existsSync(candidate)) return candidate
  }
  return null
}

let sharedWsSchedRoot = null
let sharedWsSchedulerRuntime = null
let activeWsProjectRoot = null

before(async () => {
  const binPath = resolveSchedulerBin()
  assert.ok(binPath, 'kin-scheduler binary must exist for responses-ws tests (set KIN_SCHEDULER_BIN)')
  sharedWsSchedRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'responses-ws-rust-sched-'))
  sharedWsSchedulerRuntime = createSchedulerRuntime({
    cfg: { paths: { data: sharedWsSchedRoot, project: sharedWsSchedRoot } },
    getVms: () => (activeWsProjectRoot && fs.existsSync(activeWsProjectRoot) ? listVms(activeWsProjectRoot) : []),
    getRoutingConfig: () => ({}),
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath,
      socketPath: path.join(sharedWsSchedRoot, 'run', 'scheduler.sock'),
      tokenPath: path.join(sharedWsSchedRoot, 'run', 'scheduler.token'),
      capFile: path.join(sharedWsSchedRoot, 'run', 'scheduler.cap.json'),
      manageProcess: true,
    },
  })
  await sharedWsSchedulerRuntime.start({ waitMs: 5_000, startLoops: false })
})

after(async () => {
  if (sharedWsSchedulerRuntime) {
    await sharedWsSchedulerRuntime.shutdown({ drain: false, stopProcess: true })
    sharedWsSchedulerRuntime = null
  }
  if (sharedWsSchedRoot) {
    fs.rmSync(sharedWsSchedRoot, { recursive: true, force: true })
    sharedWsSchedRoot = null
  }
})

function json(res, status, body) {
  res.writeHead(status, { 'content-type': 'application/json; charset=utf-8' })
  res.end(JSON.stringify(body))
}

async function readJson(req) {
  const chunks = []
  for await (const chunk of req) chunks.push(chunk)
  return JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}')
}

async function listen({
  routing,
  getRouting = null,
  requireAuth,
  handleProtocol,
  maxBodyBytes,
  preDispatch = null,
  poolsRepo = null,
}) {
  const httpHits = []
  const handler = createResponsesWsHandler({
    handleProtocol,
    requireAuth,
    json,
    getRouting: getRouting || (() => routing),
    maxBodyBytes,
    preDispatch,
    poolsRepo,
  })
  const server = http.createServer((req, res) => {
    if (req.method === 'POST' && (req.url === '/v1/responses' || req.url === '/responses')) {
      httpHits.push(req.url)
      json(res, 200, { ok: true, transport: 'http' })
      return
    }
    res.writeHead(404)
    res.end()
  })
  server.on('upgrade', (req, socket, head) => {
    if (!handler.handleUpgrade(req, socket, head)) socket.destroy()
  })
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  const { port } = server.address()
  return {
    server,
    port,
    httpHits,
    url: `ws://127.0.0.1:${port}/v1/responses`,
    httpUrl: `http://127.0.0.1:${port}/v1/responses`,
    close: () => new Promise((resolve) => server.close(resolve)),
  }
}

function openWs(url, headers = {}) {
  return new Promise((resolve) => {
    const ws = new WebSocket(url, { headers })
    let settled = false
    const done = (result) => {
      if (settled) return
      settled = true
      resolve(result)
    }
    ws.once('open', () => done({ ok: true, ws }))
    ws.once('unexpected-response', (_req, res) => {
      const chunks = []
      res.on('data', (c) => chunks.push(c))
      res.on('end', () => {
        let body = null
        try {
          body = JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}')
        } catch {
          body = {}
        }
        done({ ok: false, status: res.statusCode, headers: res.headers, body, ws: null })
      })
    })
    ws.once('error', (error) => {
      setTimeout(() => {
        if (!settled) done({ ok: false, error, ws: null })
      }, 20)
    })
  })
}

function nextFrame(ws, predicate = () => true, timeoutMs = 2000) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('frame timeout')), timeoutMs)
    const onMessage = (data) => {
      const frame = JSON.parse(String(data))
      if (!predicate(frame)) return
      clearTimeout(timer)
      ws.off('message', onMessage)
      resolve(frame)
    }
    ws.on('message', onMessage)
  })
}

function allowAuth(req) {
  req.apiKeyKind = 'managed'
  req.apiKeyRecord = { id: 'key-1' }
  req.presentedApiKey = 'sk-test'
  return true
}

function allowManagedOpenai(req) {
  req.apiKeyKind = 'managed'
  req.apiKeyRecord = { id: 'key-1', group_id: 1, group_type: 'all' }
  req.presentedApiKey = 'sk-test'
  return true
}

function denyAuth(_req, res) {
  json(res, 401, {
    error: { type: 'authentication_error', code: 'invalid_api_key', message: 'Invalid credentials' },
  })
  return false
}

const ENABLED = {
  websocket: { enabled: true },
  codex: { websocket: { enabled: true }, upstream_transport: 'prefer_websocket' },
}

function writeGptVm(root, id) {
  const dir = path.join(root, 'vms')
  fs.mkdirSync(path.join(dir, id), { recursive: true })
  fs.writeFileSync(
    path.join(dir, `${id}.json`),
    JSON.stringify({
      id,
      name: id,
      platform: 'openai',
      family: 'codex',
      schedulable: true,
      status: 'running',
      has_token: true,
    }),
  )
  fs.writeFileSync(
    path.join(dir, id, 'codex-credentials.json'),
    JSON.stringify({
      accounts: [{ id: `${id}-acc`, access_token: 'at', refresh_token: 'rt', chatgpt_account_id: id }],
    }),
  )
}

function writeSSEHeaders(res) {
  res.writeHead(200, { 'content-type': 'text/event-stream' })
}

async function listenWithHandleProtocol(
  root,
  {
    codexOps,
    requestLog,
    apiKeyStore,
    stickyRouter = {
      extractPoolKey: () => 'ws-real',
      collectPoolKeys: () => ['ws-real'],
      resolve: () => null,
    },
    routing = {
      websocket: { enabled: true },
      pool: { fallback_wait_timeout_ms: 3000 },
      codex: {
        websocket: { enabled: true },
        upstream_transport: 'prefer_websocket',
        clients: { openai_compatible: 'allow', official_codex: 'allow', unknown: 'allow' },
        protocols: { 'openai.responses': { enabled: true, mode: 'native' } },
      },
    },
    requireAuth = allowManagedOpenai,
  },
) {
  const routingFile = path.join(root, 'routing.json')
  const codexRouting = {
    websocket: { enabled: true },
    upstream_transport: 'prefer_websocket',
    clients: { openai_compatible: 'allow', official_codex: 'allow', unknown: 'allow' },
    protocols: { 'openai.responses': { enabled: true, mode: 'native' } },
  }
  fs.writeFileSync(
    routingFile,
    JSON.stringify({
      websocket: { enabled: true },
      pool: { fallback_wait_timeout_ms: 3000 },
      codex: codexRouting,
    }),
  )
  activeWsProjectRoot = root
  await sharedWsSchedulerRuntime.syncConfigNow('responses_ws_test')
  await sharedWsSchedulerRuntime.pushTelemetryNow()
  for (const vm of listVms(root)) {
    await sharedWsSchedulerRuntime.unrestNode(formatNodeKey('codex_vm', vm.id)).catch(() => {})
  }
  const stats = { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 }
  const { handleProtocol } = createHandleProtocol({
    json,
    writeSSEHeaders,
    readBody: readJson,
    requireAuth,
    schedulerRuntime: sharedWsSchedulerRuntime,
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      limits: {
        max_body_bytes: 1024 * 1024,
        upstream_timeout_ms: 30_000,
        stream_idle_timeout_ms: 30_000,
      },
      paths: { data: root, project: root },
    },
    requestLog,
    stickyRouter,
    accountQuota: { sessions: null, ingestHeaders: () => {} },
    apiKeyStore,
    apiScheduler: {},
    apiEndpointStore: {},
    stats,
    routingConfigPath: routingFile,
    routingConfig: routing,
    groupsRepo: { rateMultiplier: () => 1 },
    codexOps: {
      writeCodexKernelConfig: () => {},
      ensureCodexKernel: async () => ({ ok: true }),
      ...codexOps,
    },
  })
  return listen({ routing, requireAuth, handleProtocol })
}

test('a terminal SSE event without a final newline reaches the WebSocket client', async () => {
  const live = await listen({
    routing: ENABLED,
    requireAuth: allowAuth,
    async handleProtocol(_req, res) {
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.end('data: {"type":"response.completed","response":{"id":"resp_last","status":"completed","output":[]}}')
    },
  })
  const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
  try {
    const completed = nextFrame(opened.ws, (frame) => frame.type === 'response.completed')
    opened.ws.send(JSON.stringify({ type: 'response.create', model: 'gpt-5.4', input: 'hi' }))
    assert.equal((await completed).response.id, 'resp_last')
  } finally {
    opened.ws.close()
    await live.close()
  }
})

test('a frame above the request ceiling closes before protocol execution', async () => {
  let hops = 0
  const live = await listen({
    routing: ENABLED,
    requireAuth: allowAuth,
    maxBodyBytes: 256,
    async handleProtocol() {
      hops++
    },
  })
  const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
  try {
    const closed = once(opened.ws, 'close')
    opened.ws.send(JSON.stringify({ type: 'response.create', model: 'gpt-5.4', input: 'x'.repeat(512) }))
    assert.equal((await closed)[0], 1009)
    assert.equal(hops, 0)
  } finally {
    opened.ws.terminate()
    await live.close()
  }
})

test('SSE bridge emits JSON frames and never treats [DONE] as completed', () => {
  const bridge = createSseJsonBridge()
  bridge.push('event: response.created\ndata: {"type":"response.created","response":{"id":"resp_1","output":[]}}\n\n')
  bridge.push('data: [DONE]\n\n')
  bridge.finish()
  assert.equal(bridge.frames.length, 1)
  assert.equal(bridge.terminal, null)
  assert.equal(bridge.snapshot().id, 'resp_1')
})

test('SSE bridge forwards the Codex keepalive event without touching the response', () => {
  const bridge = createSseJsonBridge()
  bridge.push('event: response.created\ndata: {"type":"response.created","response":{"id":"resp_1","output":[]}}\n\n')
  bridge.push(buildResponsesInProgressKeepalive())
  bridge.finish()
  assert.deepEqual(
    bridge.frames.map((frame) => frame.type),
    ['response.created', 'response.in_progress'],
  )
  assert.equal(bridge.terminal, null)
  assert.deepEqual(bridge.snapshot(), { id: 'resp_1', output: [], incompleteReason: null })
})

test('disabled gates reject the handshake with zero upstream hops', async () => {
  const hops = []
  const live = await listen({
    routing: { websocket: { enabled: false }, codex: { websocket: { enabled: true } } },
    requireAuth: allowAuth,
    handleProtocol: async (req) => {
      hops.push(await readJson(req))
    },
  })
  try {
    const ws = await openWs(live.url, { authorization: 'Bearer sk-test' })
    assert.equal(ws.ok, false)
    assert.equal(ws.status, 403)
    assert.equal(ws.body.error.code, 'websocket_disabled')
    assert.equal(hops.length, 0)
    const gptOff = await listen({
      routing: { websocket: { enabled: true }, codex: { websocket: { enabled: false } } },
      requireAuth: allowAuth,
      handleProtocol: async (req) => {
        hops.push(await readJson(req))
      },
    })
    try {
      const second = await openWs(gptOff.url, { authorization: 'Bearer sk-test' })
      assert.equal(second.ok, false)
      assert.equal(second.status, 403)
      assert.equal(hops.length, 0)
      const httpRes = await fetch(gptOff.httpUrl, {
        method: 'POST',
        headers: { 'content-type': 'application/json', authorization: 'Bearer sk-test' },
        body: JSON.stringify({ model: 'gpt-5.4', input: 'hi' }),
      })
      assert.equal(httpRes.status, 200)
      assert.deepEqual(await httpRes.json(), { ok: true, transport: 'http' })
    } finally {
      await gptOff.close()
    }
  } finally {
    await live.close()
  }
})

test('auth failure rejects the handshake with zero upstream hops', async () => {
  const hops = []
  const live = await listen({
    routing: ENABLED,
    requireAuth: denyAuth,
    handleProtocol: async (req) => {
      hops.push(await readJson(req))
    },
  })
  try {
    const ws = await openWs(live.url, { authorization: 'Bearer nope' })
    assert.equal(ws.ok, false)
    assert.equal(ws.status, 401)
    assert.equal(ws.body.error.code, 'invalid_api_key')
    assert.equal(hops.length, 0)
  } finally {
    await live.close()
  }
})

test('two response.create rounds replay full output including reasoning and tools', async () => {
  const hops = []
  const live = await listen({
    routing: ENABLED,
    requireAuth: allowAuth,
    async handleProtocol(req, res) {
      const body = await readJson(req)
      hops.push(body)
      const n = hops.length
      const id = `resp_${n}`
      const output = [
        { type: 'reasoning', id: `rs_${n}`, summary: [{ type: 'summary_text', text: 'think' }] },
        {
          type: 'function_call',
          id: `fc_${n}`,
          name: 'lookup',
          arguments: '{"q":"x"}',
        },
        {
          type: 'message',
          role: 'assistant',
          content: [{ type: 'output_text', text: `pong${n}` }],
        },
      ]
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.write(
        `event: response.created\ndata: ${JSON.stringify({ type: 'response.created', response: { id, output: [] } })}\n\n`,
      )
      res.write(
        `event: response.completed\ndata: ${JSON.stringify({ type: 'response.completed', response: { id, output } })}\n\n`,
      )
      res.end()
    },
  })
  try {
    const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
    assert.equal(opened.ok, true)
    const { ws } = opened
    ws.send(JSON.stringify({ type: 'response.create', model: 'gpt-5.4', input: 'hi' }))
    const first = await nextFrame(ws, (frame) => frame.type === 'response.completed')
    assert.equal(first.response.id, 'resp_1')
    assert.equal(hops.length, 1)
    assert.equal(hops[0].previous_response_id, undefined)
    ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        previous_response_id: 'resp_1',
        input: 'again',
      }),
    )
    const second = await nextFrame(ws, (frame) => frame.type === 'response.completed' && frame.response.id === 'resp_2')
    assert.equal(second.response.id, 'resp_2')
    assert.equal(hops.length, 2)
    assert.equal(hops[1].previous_response_id, undefined)
    const types = hops[1].input.map((item) => item.type)
    assert.deepEqual(types, ['message', 'reasoning', 'function_call', 'message', 'message'])
    assert.equal(hops[1].input[0].content, 'hi')
    assert.equal(hops[1].input[1].id, 'rs_1')
    assert.equal(hops[1].input[2].name, 'lookup')
    assert.equal(hops[1].input[4].content, 'again')
    ws.close()
    await once(ws, 'close')
  } finally {
    await live.close()
  }
})

test('unknown previous_response_id is a recovery error with zero hop', async () => {
  const hops = []
  const live = await listen({
    routing: ENABLED,
    requireAuth: allowAuth,
    async handleProtocol(req) {
      hops.push(await readJson(req))
    },
  })
  try {
    const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
    assert.equal(opened.ok, true)
    opened.ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        previous_response_id: 'resp_missing',
        input: 'hi',
      }),
    )
    const frame = await nextFrame(opened.ws, (event) => event.type === 'error')
    assert.equal(frame.error.code, 'previous_response_not_found')
    assert.equal(hops.length, 0)
    opened.ws.close()
  } finally {
    await live.close()
  }
})

test('real protocol errors keep type/code and do not fabricate response.completed', async () => {
  const live = await listen({
    routing: ENABLED,
    requireAuth: allowAuth,
    async handleProtocol(_req, res) {
      json(res, 400, {
        error: { type: 'invalid_request_error', code: 'model_not_found', message: 'no such model' },
      })
    },
  })
  try {
    const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
    const frames = []
    opened.ws.on('message', (data) => frames.push(JSON.parse(String(data))))
    opened.ws.send(JSON.stringify({ type: 'response.create', model: 'nope', input: 'hi' }))
    const frame = await nextFrame(opened.ws, (event) => event.type === 'error')
    assert.equal(frame.status, 400)
    assert.equal(frame.error.type, 'invalid_request_error')
    assert.equal(frame.error.code, 'model_not_found')
    assert.equal(frame.error.message, 'no such model')
    assert.equal(
      frames.some((event) => event.type === 'response.completed'),
      false,
    )
    opened.ws.close()
  } finally {
    await live.close()
  }
})

test('client disconnect aborts the in-flight handleProtocol request', async () => {
  let hops = 0
  let aborted = false
  let started
  const startedP = new Promise((resolve) => {
    started = resolve
  })
  const live = await listen({
    routing: ENABLED,
    requireAuth: allowAuth,
    async handleProtocol(req, res) {
      hops += 1
      started()
      await new Promise((resolve) => req.once('aborted', resolve))
      aborted = true
      if (!res.writableEnded) {
        json(res, 499, {
          error: { type: 'timeout_error', code: 'client_cancelled', message: 'client disconnected' },
        })
      }
    },
  })
  try {
    const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
    opened.ws.send(JSON.stringify({ type: 'response.create', model: 'gpt-5.4', input: 'hang' }))
    await startedP
    opened.ws.close()
    await once(opened.ws, 'close')
    await new Promise((resolve) => setTimeout(resolve, 50))
    assert.equal(hops, 1)
    assert.equal(aborted, true)
  } finally {
    await live.close()
  }
})

test('generate=false warmup is rejected when upstream is HTTP-only', async () => {
  const hops = []
  const live = await listen({
    routing: {
      websocket: { enabled: true },
      codex: { websocket: { enabled: true }, upstream_transport: 'http' },
    },
    requireAuth: allowAuth,
    async handleProtocol(req) {
      hops.push(await readJson(req))
    },
  })
  try {
    const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
    opened.ws.send(
      JSON.stringify({ type: 'response.create', model: 'gpt-5.4', input: 'warmup', generate: false, store: false }),
    )
    const frame = await nextFrame(opened.ws, (event) => event.type === 'error')
    assert.equal(frame.error.code, 'unsupported_prewarm')
    assert.equal(hops.length, 0)
    assert.equal(isProtocolWarmup({ generate: false, store: false }), true)
    opened.ws.close()
  } finally {
    await live.close()
  }
})

test('generate=false warmup id continues on the same connection (#1358)', async () => {
  const hops = []
  const live = await listen({
    routing: ENABLED,
    requireAuth: allowAuth,
    async handleProtocol(req, res) {
      const body = await readJson(req)
      hops.push(body)
      const n = hops.length
      const id = `resp_warm_${n}`
      // A warmup hop settles without assistant output; only the follow-up generates.
      const output =
        body.generate === false
          ? []
          : [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'OK' }] }]
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.write(
        `event: response.created\ndata: ${JSON.stringify({ type: 'response.created', response: { id, output: [] } })}\n\n`,
      )
      res.write(
        `event: response.completed\ndata: ${JSON.stringify({ type: 'response.completed', response: { id, output } })}\n\n`,
      )
      res.end()
    },
  })
  let ws = null
  try {
    const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
    assert.equal(opened.ok, true)
    ws = opened.ws
    ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        input: 'This is a protocol test.',
        generate: false,
        store: false,
      }),
    )
    const warm = await nextFrame(ws, (frame) => frame.type === 'error' || frame.type === 'response.completed')
    assert.equal(warm.type, 'response.completed', `warmup hop failed: ${JSON.stringify(warm.error)}`)
    assert.equal(warm.response.id, 'resp_warm_1')
    assert.equal(hops.length, 1)
    assert.equal(hops[0].generate, false)
    ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        previous_response_id: 'resp_warm_1',
        input: 'Reply with exactly the word OK.',
      }),
    )
    const frame = await nextFrame(ws, (event) => event.type === 'error' || event.type === 'response.completed')
    assert.equal(frame.type, 'response.completed', `expected a generated hop, got ${JSON.stringify(frame.error)}`)
    assert.equal(frame.response.id, 'resp_warm_2')
    assert.equal(hops.length, 2)
    // The hop sent upstream carries the expanded history, never the opaque id.
    assert.equal(hops[1].previous_response_id, undefined)
    assert.deepEqual(
      hops[1].input.map((item) => item.type),
      ['message', 'message'],
    )
    assert.equal(hops[1].input[0].content, 'This is a protocol test.')
    assert.equal(hops[1].input[1].content, 'Reply with exactly the word OK.')
  } finally {
    // Close the socket first: server.close() never settles while one is open.
    if (ws && ws.readyState === ws.OPEN) {
      ws.close()
      await once(ws, 'close')
    }
    await live.close()
  }
})

test('warmup output is replayed in order before the follow-up input (#1358)', async () => {
  const hops = []
  const live = await listen({
    routing: ENABLED,
    requireAuth: allowAuth,
    async handleProtocol(req, res) {
      const body = await readJson(req)
      hops.push(body)
      const n = hops.length
      const id = `resp_pre_${n}`
      const output =
        body.generate === false
          ? [{ type: 'reasoning', id: 'rs_warm', summary: [{ type: 'summary_text', text: 'primed' }] }]
          : [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'OK' }] }]
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.write(
        `event: response.created\ndata: ${JSON.stringify({ type: 'response.created', response: { id, output: [] } })}\n\n`,
      )
      res.write(
        `event: response.completed\ndata: ${JSON.stringify({ type: 'response.completed', response: { id, output } })}\n\n`,
      )
      res.end()
    },
  })
  let ws = null
  try {
    const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
    assert.equal(opened.ok, true)
    ws = opened.ws
    ws.send(
      JSON.stringify({ type: 'response.create', model: 'gpt-5.4', input: 'prime', generate: false, store: false }),
    )
    const warm = await nextFrame(ws, (frame) => frame.type === 'error' || frame.type === 'response.completed')
    assert.equal(warm.type, 'response.completed', `warmup hop failed: ${JSON.stringify(warm.error)}`)
    ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        previous_response_id: 'resp_pre_1',
        input: 'go',
      }),
    )
    const frame = await nextFrame(ws, (event) => event.type === 'error' || event.type === 'response.completed')
    assert.equal(frame.type, 'response.completed', `expected a generated hop, got ${JSON.stringify(frame.error)}`)
    assert.deepEqual(
      hops[1].input.map((item) => item.type),
      ['message', 'reasoning', 'message'],
    )
    assert.equal(hops[1].input[1].id, 'rs_warm')
  } finally {
    if (ws && ws.readyState === ws.OPEN) {
      ws.close()
      await once(ws, 'close')
    }
    await live.close()
  }
})

test('a warmup id from another connection is still unknown (#1358)', async () => {
  const hops = []
  const live = await listen({
    routing: ENABLED,
    requireAuth: allowAuth,
    async handleProtocol(req, res) {
      const body = await readJson(req)
      hops.push(body)
      const id = 'resp_scoped'
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.write(
        `event: response.completed\ndata: ${JSON.stringify({ type: 'response.completed', response: { id, output: [] } })}\n\n`,
      )
      res.end()
    },
  })
  let first = null
  let second = null
  try {
    first = await openWs(live.url, { authorization: 'Bearer sk-test' })
    assert.equal(first.ok, true)
    first.ws.send(
      JSON.stringify({ type: 'response.create', model: 'gpt-5.4', input: 'warm', generate: false, store: false }),
    )
    const warm = await nextFrame(first.ws, (frame) => frame.type === 'error' || frame.type === 'response.completed')
    assert.equal(warm.type, 'response.completed', `warmup hop failed: ${JSON.stringify(warm.error)}`)
    first.ws.close()
    await once(first.ws, 'close')
    second = await openWs(live.url, { authorization: 'Bearer sk-test' })
    assert.equal(second.ok, true)
    second.ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        previous_response_id: 'resp_scoped',
        input: 'again',
      }),
    )
    const frame = await nextFrame(second.ws, (event) => event.type === 'error')
    assert.equal(frame.error.code, 'previous_response_not_found')
    assert.equal(hops.length, 1)
  } finally {
    for (const opened of [first, second]) {
      const ws = opened?.ws
      if (ws && ws.readyState === ws.OPEN) {
        ws.close()
        await once(ws, 'close')
      }
    }
    await live.close()
  }
})

test('unknown control events are protocol errors, not a fake completed', async () => {
  const hops = []
  const live = await listen({
    routing: ENABLED,
    requireAuth: allowAuth,
    async handleProtocol(req) {
      hops.push(await readJson(req))
    },
  })
  try {
    const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
    opened.ws.send(JSON.stringify({ type: 'response.steer', previous_response_id: 'resp_x', input: 'stop' }))
    const frame = await nextFrame(opened.ws, (event) => event.type === 'error')
    assert.equal(frame.error.code, 'invalid_value')
    assert.equal(hops.length, 0)
    opened.ws.close()
  } finally {
    await live.close()
  }
})

test('response.interrupt aborts the in-flight hop and returns accepted', async () => {
  let hops = 0
  let aborted = false
  let started
  const startedP = new Promise((resolve) => {
    started = resolve
  })
  const live = await listen({
    routing: ENABLED,
    requireAuth: allowAuth,
    async handleProtocol(req, res) {
      hops += 1
      started()
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.write(
        'data: {"type":"response.created","response":{"id":"resp_live","status":"in_progress","output":[]}}\n\n',
      )
      await new Promise((resolve) => req.once('aborted', resolve))
      aborted = true
      if (!res.writableEnded) res.end()
    },
  })
  try {
    const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
    opened.ws.send(JSON.stringify({ type: 'response.create', model: 'gpt-5.4', input: 'hang' }))
    await startedP
    const accepted = nextFrame(opened.ws, (frame) => frame.type === 'response.interrupt.accepted')
    opened.ws.send(
      JSON.stringify({
        type: 'response.interrupt',
        previous_response_id: 'resp_live',
        mode: 'discard_partial_items',
      }),
    )
    const frame = await accepted
    assert.equal(frame.type, 'response.interrupt.accepted')
    assert.equal(frame.previous_response_id, 'resp_live')
    assert.equal(frame.mode, 'discard_partial_items')
    await new Promise((resolve) => setTimeout(resolve, 50))
    assert.equal(hops, 1)
    assert.equal(aborted, true)
    opened.ws.close()
  } finally {
    await live.close()
  }
})

test('response.interrupt without an in-flight hop returns accepted and starts zero hops', async () => {
  let hops = 0
  const live = await listen({
    routing: ENABLED,
    requireAuth: allowAuth,
    async handleProtocol() {
      hops += 1
    },
  })
  try {
    const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
    opened.ws.send(JSON.stringify({ type: 'response.interrupt', response_id: 'resp_idle' }))
    const frame = await nextFrame(opened.ws, (event) => event.type === 'response.interrupt.accepted')
    assert.equal(frame.response_id, 'resp_idle')
    assert.equal(hops, 0)
    opened.ws.close()
  } finally {
    await live.close()
  }
})

test('response.interrupt after response.completed still remembers replay for previous_response_id', async () => {
  const hops = []
  const live = await listen({
    routing: ENABLED,
    requireAuth: allowAuth,
    async handleProtocol(req, res) {
      const body = await readJson(req)
      hops.push(body)
      const id = hops.length === 1 ? 'resp_done' : 'resp_done_2'
      const output = [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'done' }] }]
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.write(
        `data: ${JSON.stringify({ type: 'response.completed', response: { id, status: 'completed', output } })}\n\n`,
      )
      await new Promise((resolve) => setTimeout(resolve, 30))
      if (!res.writableEnded) res.end()
    },
  })
  try {
    const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
    opened.ws.send(JSON.stringify({ type: 'response.create', model: 'gpt-5.4', input: 'first' }))
    await nextFrame(opened.ws, (frame) => frame.type === 'response.completed')
    opened.ws.send(JSON.stringify({ type: 'response.interrupt', previous_response_id: 'resp_done' }))
    await nextFrame(opened.ws, (frame) => frame.type === 'response.interrupt.accepted')
    await new Promise((resolve) => setTimeout(resolve, 50))
    const secondDone = nextFrame(
      opened.ws,
      (frame) => frame.type === 'response.completed' && frame.response?.id === 'resp_done_2',
    )
    opened.ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        previous_response_id: 'resp_done',
        input: 'second',
      }),
    )
    await secondDone
    assert.equal(hops.length, 2)
    assert.equal(hops[1].previous_response_id, undefined)
    assert.equal(hops[1].input.at(-1).content, 'second')
    assert.equal(hops[1].input.at(-2).content[0].text, 'done')
    opened.ws.close()
  } finally {
    await live.close()
  }
})

test('response.interrupt with a non-matching response id does not abort the in-flight hop', async () => {
  let aborted = false
  let started
  const startedP = new Promise((resolve) => {
    started = resolve
  })
  const live = await listen({
    routing: ENABLED,
    requireAuth: allowAuth,
    async handleProtocol(req, res) {
      started()
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      req.once('aborted', () => {
        aborted = true
      })
      res.write(
        'data: {"type":"response.created","response":{"id":"resp_live","status":"in_progress","output":[]}}\n\n',
      )
      await new Promise((resolve) => setTimeout(resolve, 200))
      res.write(
        'data: {"type":"response.completed","response":{"id":"resp_live","status":"completed","output":[]}}\n\n',
      )
      res.end()
    },
  })
  try {
    const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
    opened.ws.send(JSON.stringify({ type: 'response.create', model: 'gpt-5.4', input: 'hang' }))
    await startedP
    opened.ws.send(JSON.stringify({ type: 'response.interrupt', previous_response_id: 'resp_other' }))
    await nextFrame(opened.ws, (frame) => frame.type === 'response.interrupt.accepted')
    await nextFrame(opened.ws, (frame) => frame.type === 'response.completed')
    assert.equal(aborted, false)
    opened.ws.close()
  } finally {
    await live.close()
  }
})

test('response.interrupt records a single cancelled terminal for billing, not incomplete_response', async () => {
  const billingEvents = []
  let hops = 0
  let started
  const startedP = new Promise((resolve) => {
    started = resolve
  })
  const live = await listen({
    routing: ENABLED,
    requireAuth: allowAuth,
    async handleProtocol(req, res) {
      hops += 1
      started()
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      let finalized = false
      const finalize = (state) => {
        if (finalized) return
        finalized = true
        billingEvents.push(state)
      }
      res.write(
        'data: {"type":"response.created","response":{"id":"resp_bill","status":"in_progress","output":[]}}\n\n',
      )
      await new Promise((resolve) => {
        req.once('aborted', () => {
          finalize('cancelled')
          resolve()
        })
      })
      if (!res.writableEnded) res.end()
    },
  })
  try {
    const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
    const frames = []
    opened.ws.on('message', (data) => frames.push(JSON.parse(String(data))))
    opened.ws.send(JSON.stringify({ type: 'response.create', model: 'gpt-5.4', input: 'bill' }))
    await startedP
    opened.ws.send(
      JSON.stringify({ type: 'response.interrupt', previous_response_id: 'resp_bill', mode: 'discard_partial_items' }),
    )
    await nextFrame(opened.ws, (frame) => frame.type === 'response.interrupt.accepted')
    await new Promise((resolve) => setTimeout(resolve, 50))
    assert.equal(hops, 1)
    assert.deepEqual(billingEvents, ['cancelled'])
    assert.equal(
      frames.some((frame) => frame.type === 'error' && frame.error?.code === 'incomplete_response'),
      false,
    )
    opened.ws.close()
  } finally {
    await live.close()
  }
})

test('decodeResponseInterrupt and accepted frame helpers mirror CPR envelope fields', () => {
  const decoded = decodeResponseInterrupt(
    JSON.stringify({
      type: 'response.interrupt',
      previous_response_id: 'resp_1',
      mode: 'discard_partial_items',
    }),
  )
  assert.equal(decoded.ok, true)
  assert.equal(interruptTargetResponseId(decoded.value), 'resp_1')
  assert.deepEqual(responseInterruptAcceptedFrame(decoded.value), {
    type: 'response.interrupt.accepted',
    previous_response_id: 'resp_1',
    mode: 'discard_partial_items',
  })
})

test('real handleProtocol: one in-flight interrupt yields a single cancelled finish without usage billing', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-responses-ws-cancel-'))
  writeGptVm(root, 'vm-gpt-a')
  const finishCalls = []
  const usageRecords = []
  const live = await listenWithHandleProtocol(root, {
    requestLog: {
      start: () => ({ request_id: 'ws-cancel', t0: Date.now() }),
      finish(_ctx, bag) {
        finishCalls.push(bag)
      },
    },
    apiKeyStore: {
      acquire: () => ({ ok: true }),
      recordUsage(_key, usage) {
        usageRecords.push(usage)
      },
      release() {},
    },
    codexOps: {
      streamCodexKernel: async ({ onEvent, signal }) => {
        await onEvent('data: {"type":"response.created","response":{"id":"resp_hp1","output":[]}}\n\n')
        await new Promise((resolve) => {
          const timer = setTimeout(resolve, 500)
          signal?.addEventListener('abort', () => {
            clearTimeout(timer)
            resolve()
          })
        })
        if (signal?.aborted) {
          return { ok: false, status: 200, committed: false, body: { error: { code: 'client_cancelled' } } }
        }
        await onEvent(
          'data: {"type":"response.completed","response":{"id":"resp_hp1","status":"completed","output":[]}}\n\n',
        )
        return { ok: true, status: 200, terminalState: 'verified' }
      },
    },
  })
  try {
    const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
    opened.ws.send(JSON.stringify({ type: 'response.create', model: 'gpt-5.4', input: 'bill' }))
    await nextFrame(opened.ws, (frame) => frame.type === 'response.created')
    opened.ws.send(JSON.stringify({ type: 'response.interrupt', previous_response_id: 'resp_hp1' }))
    await nextFrame(opened.ws, (frame) => frame.type === 'response.interrupt.accepted')
    await new Promise((resolve) => setTimeout(resolve, 200))
    assert.equal(finishCalls.length, 1)
    assert.equal(finishCalls[0].error_code, 'client_cancelled')
    assert.equal(usageRecords.length, 0)
    opened.ws.close()
  } finally {
    await live.close()
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('real handleProtocol: interrupt after hop finish bills once without duplicate finish', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-responses-ws-complete-interrupt-'))
  writeGptVm(root, 'vm-gpt-a')
  const finishCalls = []
  const usageRecords = []
  const usage = { input_tokens: 12, output_tokens: 4, total_tokens: 16 }
  const live = await listenWithHandleProtocol(root, {
    requestLog: {
      start: () => ({ request_id: 'ws-complete-interrupt', t0: Date.now() }),
      finish(_ctx, bag) {
        finishCalls.push(bag)
      },
    },
    apiKeyStore: {
      acquire: () => ({ ok: true }),
      recordUsage(_key, usageRow) {
        usageRecords.push(usageRow)
      },
      release() {},
    },
    codexOps: {
      streamCodexKernel: async ({ onEvent }) => {
        await onEvent(
          `data: ${JSON.stringify({
            type: 'response.completed',
            response: { id: 'resp_done_hp', status: 'completed', output: [], usage },
          })}\n\n`,
        )
        return { ok: true, status: 200, terminalState: 'verified', usage }
      },
    },
  })
  try {
    const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
    const frames = []
    opened.ws.on('message', (data) => frames.push(JSON.parse(String(data))))
    opened.ws.send(JSON.stringify({ type: 'response.create', model: 'gpt-5.4', input: 'first' }))
    const finishDeadline = Date.now() + 5000
    while (finishCalls.length < 1) {
      assert.ok(Date.now() < finishDeadline, 'requestLog.finish timeout')
      await new Promise((resolve) => setTimeout(resolve, 25))
    }
    opened.ws.send(JSON.stringify({ type: 'response.interrupt', previous_response_id: 'resp_done_hp' }))
    const acceptDeadline = Date.now() + 3000
    while (!frames.some((frame) => frame.type === 'response.interrupt.accepted')) {
      assert.ok(Date.now() < acceptDeadline, 'response.interrupt.accepted timeout')
      await new Promise((resolve) => setTimeout(resolve, 20))
    }
    await new Promise((resolve) => setTimeout(resolve, 200))
    assert.equal(finishCalls.length, 1)
    assert.equal(finishCalls[0].final_state, 'verified')
    assert.equal(finishCalls[0].error_code, null)
    assert.equal(finishCalls[0].input_tokens, 12)
    assert.equal(finishCalls[0].output_tokens, 4)
    assert.equal(usageRecords.length, 1)
    assert.equal(usageRecords[0].input_tokens, 12)
    assert.equal(usageRecords[0].output_tokens, 4)
    opened.ws.close()
  } finally {
    await live.close()
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('real handleProtocol: a Codex incomplete response reaches WebSocket and its usage counts toward quota', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-responses-ws-key-quota-'))
  writeGptVm(root, 'vm-gpt-a')
  const keys = new ApiKeyStore({ dataDir: fs.mkdtempSync(path.join(root, 'keys-')) })
  const key = keys.create({ name: 'gpt', quota: 0.000001 })
  const finishCalls = []
  let hops = 0
  const usage = { input_tokens: 100_000, output_tokens: 10_000, total_tokens: 110_000 }
  const live = await listenWithHandleProtocol(root, {
    requireAuth(req) {
      req.apiKeyKind = 'managed'
      req.apiKeyRecord = keys.getById(key.id)
      req.presentedApiKey = 'sk-test'
      return true
    },
    requestLog: {
      start: () => ({ request_id: `ws-key-quota-${finishCalls.length}`, t0: Date.now() }),
      finish(_ctx, bag) {
        finishCalls.push(bag)
      },
    },
    apiKeyStore: keys,
    codexOps: {
      streamCodexKernel: async ({ onEvent }) => {
        hops += 1
        const response = {
          id: `resp_quota_${hops}`,
          status: 'incomplete',
          incomplete_details: { reason: 'max_output_tokens' },
          output: [],
          usage,
        }
        await onEvent(`data: ${JSON.stringify({ type: 'response.incomplete', response })}`)
        await onEvent('')
        return { ok: true, status: 200, body: response, terminalState: 'incomplete', usage }
      },
    },
  })
  const waitFinish = async (n) => {
    const deadline = Date.now() + 5000
    while (finishCalls.length < n) {
      assert.ok(Date.now() < deadline, 'requestLog.finish timeout')
      await new Promise((resolve) => setTimeout(resolve, 25))
    }
  }
  let opened = null
  try {
    opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
    const terminal = nextFrame(opened.ws, (frame) => frame.type === 'response.incomplete')
    opened.ws.send(JSON.stringify({ type: 'response.create', model: 'gpt-5.4', input: 'first' }))
    const frame = await terminal
    assert.equal(frame.response.incomplete_details.reason, 'max_output_tokens')
    await waitFinish(1)
    assert.equal(finishCalls[0].final_state, 'incomplete')
    const spent = keys.getById(key.id)
    assert.equal(spent.requests, 1)
    assert.equal(spent.tokens_in, 100_000)
    assert.equal(spent.tokens_out, 10_000)
    assert.ok(spent.quota_used > 0)
    assert.equal(spent.status, 'quota_exhausted')
    const quotaErrFrame = nextFrame(opened.ws, (frame) => frame.type === 'error')
    opened.ws.send(JSON.stringify({ type: 'response.create', model: 'gpt-5.4', input: 'second' }))
    const errFrame = await quotaErrFrame
    assert.equal(errFrame.status, 402)
    assert.equal(errFrame.error.code, 'api_key_quota_exhausted')
    assert.equal(errFrame.error.details?.limit_type, 'usd_quota')
    await waitFinish(2)
    assert.equal(finishCalls[1].error_code, 'api_key_quota_exhausted')
    assert.equal(hops, 1)
  } finally {
    opened?.ws?.close()
    await live.close()
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('PUT /api/panel/routing rejects illegal websocket fields before persist', async () => {
  const response = {}
  let persisted = false
  const handlePanel = createPanelHandler({
    cfg: { paths: { project: '/tmp' }, limits: { max_body_bytes: 4096 } },
    routingConfig: {},
    stickyRouter: { stats: () => ({}) },
    persistRoutingPatch() {
      persisted = true
    },
    requireAuth(req) {
      req.apiKeyKind = 'master'
      req.panelRole = 'admin'
      return true
    },
    json(_res, status, payload) {
      response.status = status
      response.body = payload
      return true
    },
    readBody: async () => ({ websocket: { enabled: 'nope' } }),
  })
  await handlePanel({ method: 'PUT' }, {}, new URL('http://localhost/api/panel/routing'))
  assert.equal(response.status, 400)
  assert.equal(response.body?.error?.code, 'invalid_websocket')
  assert.equal(persisted, false)
})

test('unexpected handler failures do not expose internal exception details', async () => {
  const live = await listen({
    routing: ENABLED,
    requireAuth: allowAuth,
    async handleProtocol() {
      throw new Error('/private/slot/credentials.json contains secret-fixture-token')
    },
  })
  const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
  try {
    const failed = nextFrame(opened.ws, (frame) => frame.type === 'error')
    opened.ws.send(JSON.stringify({ type: 'response.create', model: 'gpt-5.4', input: 'hi' }))
    const frame = await failed
    assert.equal(frame.status, 500)
    assert.equal(frame.error.code, 'api_error')
    assert.doesNotMatch(JSON.stringify(frame), /private|credentials|secret-fixture-token/)
  } finally {
    opened.ws.close()
    await live.close()
  }
})

test('WebSocket upgrade handshake preserves Retry-After headers set before json()', async () => {
  const live = await listen({
    routing: ENABLED,
    requireAuth(_req, res) {
      res.setHeader('Retry-After', '17')
      json(res, 402, {
        error: {
          type: 'rate_limit_error',
          code: 'api_key_rate_limit',
          message: 'API key 5h spend limit exceeded',
          details: { limit_type: 'spend_5h', retry_after: 17 },
        },
      })
      return false
    },
    async handleProtocol() {},
  })
  try {
    const denied = await openWs(live.url, { authorization: 'Bearer sk-test' })
    assert.equal(denied.ok, false)
    assert.equal(denied.status, 402)
    assert.equal(denied.headers?.['retry-after'], '17')
    assert.equal(denied.body?.error?.details?.limit_type, 'spend_5h')
  } finally {
    await live.close()
  }
})

test('responses-ws sets _responsesWsReplay while retaining full input across turns', async () => {
  const seen = []
  const live = await listen({
    routing: ENABLED,
    requireAuth: allowAuth,
    async handleProtocol(req, res) {
      const body = await readJson(req)
      const turn = seen.length + 1
      seen.push({
        input: body.input,
        replay: req._responsesWsReplay,
      })
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      const item = {
        type: 'message',
        role: 'assistant',
        status: 'completed',
        content: [{ type: 'output_text', text: `reply-${turn}` }],
      }
      res.write(
        `data: ${JSON.stringify({ type: 'response.created', response: { id: `resp_r_${turn}`, output: [] } })}\n\n`,
      )
      res.write(
        `data: ${JSON.stringify({
          type: 'response.completed',
          response: { id: `resp_r_${turn}`, status: 'completed', output: [item] },
        })}\n\n`,
      )
      res.end()
    },
  })
  const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
  try {
    const d1 = nextFrame(opened.ws, (f) => f.type === 'response.completed')
    opened.ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        input: [{ type: 'message', role: 'user', content: [{ type: 'input_text', text: 'first' }] }],
      }),
    )
    await d1

    const d2 = nextFrame(opened.ws, (f) => f.type === 'response.completed')
    opened.ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        previous_response_id: 'resp_r_1',
        input: [{ type: 'message', role: 'user', content: [{ type: 'input_text', text: 'second' }] }],
      }),
    )
    await d2

    assert.deepEqual(seen[0].replay, {})
    assert.equal(seen[0].input.length, 1)
    assert.deepEqual(seen[1].replay, { previous_response_id: 'resp_r_1' })
    assert.equal(seen[1].input.length, 3)
  } finally {
    opened.ws.close()
    await live.close()
  }
})

test('live x-tap-interrupt websocket mode forwards interrupt (204/409) without aborting and caches interrupted replay', async () => {
  const interruptCalls = []
  let abortedCount = 0
  let releaseTurn1 = null
  let interruptStatus = 204
  const capturedInputs = []

  const live = await listen({
    routing: ENABLED,
    requireAuth: allowAuth,
    async handleProtocol(req, res) {
      const body = await readJson(req)
      const turn = capturedInputs.length + 1
      capturedInputs.push(body.input)
      req.once('aborted', () => {
        abortedCount++
      })
      req._onCodexInterruptReady?.({
        requestId: `kreq-ws-${turn}`,
        interruptMode: 'websocket',
        interrupt: async (responseId) => {
          interruptCalls.push({ turn, responseId, status: interruptStatus })
          if (interruptStatus === 204 && releaseTurn1) releaseTurn1()
          return { ok: interruptStatus === 204, status: interruptStatus }
        },
      })
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      if (turn === 1) {
        const partial = {
          type: 'message',
          role: 'assistant',
          status: 'incomplete',
          content: [{ type: 'output_text', text: 'half-answer' }],
        }
        res.write(
          `data: ${JSON.stringify({ type: 'response.created', response: { id: 'resp_live_1', output: [] } })}\n\n`,
        )
        await new Promise((resolve) => {
          releaseTurn1 = resolve
        })
        res.write(
          `data: ${JSON.stringify({
            type: 'response.interrupt.accepted',
            previous_response_id: 'resp_live_1',
            mode: 'discard_partial_items',
          })}\n\n`,
        )
        res.write(
          `data: ${JSON.stringify({
            type: 'response.incomplete',
            response: {
              id: 'resp_live_1',
              status: 'incomplete',
              incomplete_details: { reason: 'interrupted' },
              output: [partial],
            },
          })}\n\n`,
        )
        res.end()
        return
      }

      if (turn === 2) {
        const resp2 = {
          type: 'message',
          role: 'assistant',
          status: 'completed',
          content: [{ type: 'output_text', text: 'continued' }],
        }
        res.write(
          `data: ${JSON.stringify({ type: 'response.created', response: { id: 'resp_live_2', output: [] } })}\n\n`,
        )
        await new Promise((r) => setTimeout(r, 120))
        res.write(
          `data: ${JSON.stringify({ type: 'response.completed', response: { id: 'resp_live_2', status: 'completed', output: [resp2] } })}\n\n`,
        )
        res.end()
      }
    },
  })
  const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
  try {
    const t1Created = nextFrame(opened.ws, (f) => f.type === 'response.created')
    const t1Accepted = nextFrame(opened.ws, (f) => f.type === 'response.interrupt.accepted')
    const t1Incomplete = nextFrame(opened.ws, (f) => f.type === 'response.incomplete')
    opened.ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        input: [{ type: 'message', role: 'user', content: [{ type: 'input_text', text: 'interrupt-turn-1' }] }],
      }),
    )
    await t1Created
    opened.ws.send(JSON.stringify({ type: 'response.interrupt', previous_response_id: 'resp_live_1' }))
    await t1Accepted
    const incompleteFrame = await t1Incomplete
    assert.equal(incompleteFrame.response?.incomplete_details?.reason, 'interrupted')
    assert.equal(abortedCount, 0)
    assert.equal(interruptCalls[0]?.status, 204)

    // Turn 2 resumes from interrupted Turn 1 via previous_response_id AND receives 409 on interrupt without aborting!
    interruptStatus = 409
    const t2Created = nextFrame(opened.ws, (f) => f.type === 'response.created' && f.response?.id === 'resp_live_2')
    const t2Failed = nextFrame(opened.ws, (f) => f.type === 'response.interrupt.failed')
    const t2Done = nextFrame(opened.ws, (f) => f.type === 'response.completed' && f.response?.id === 'resp_live_2')
    opened.ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        previous_response_id: 'resp_live_1',
        input: [{ type: 'message', role: 'user', content: [{ type: 'input_text', text: 'resume-turn-2' }] }],
      }),
    )
    await t2Created
    opened.ws.send(JSON.stringify({ type: 'response.interrupt', previous_response_id: 'resp_live_2' }))
    const failedFrame = await t2Failed
    const completedFrame = await t2Done
    assert.equal(failedFrame.previous_response_id, 'resp_live_2')
    assert.equal(completedFrame.response?.status, 'completed')
    assert.equal(abortedCount, 0)
    assert.equal(capturedInputs[1].length, 3)
  } finally {
    opened.ws.close()
    await live.close()
  }
})

test('responses-ws pre-dispatch resolves zeroInject via pool SSOT and unified global precedence', async () => {
  const captured = []
  const pools = new Map([
    [
      'pool_zero',
      {
        id: 'pool_zero',
        enabled: true,
        provider_scope: 'anthropic',
        system_prompt_mode: 'zero_inject',
        jev_profile: 'bypass_trusted',
        members: [{ node_type: 'claude_vm', node_id: 'vm-1', enabled: true }],
      },
    ],
    [
      'pool_official',
      {
        id: 'pool_official',
        enabled: true,
        provider_scope: 'anthropic',
        system_prompt_mode: 'official',
        jev_profile: 'enforce',
        members: [{ node_type: 'claude_vm', node_id: 'vm-2', enabled: true }],
      },
    ],
  ])
  const mockPoolsRepo = {
    get(id) {
      return pools.get(id) || null
    },
    listBindingsByKey(keyId) {
      if (keyId === 'key-zero') return [{ pool_id: 'pool_zero', is_default: true }]
      if (keyId === 'key-official') return [{ pool_id: 'pool_official', is_default: true }]
      return []
    },
  }

  let activeRouting = { websocket: { enabled: true }, compatibility: { persona_preset: 'official_full' } }
  let activeKeyId = 'key-zero'

  const live = await listen({
    getRouting: () => activeRouting,
    poolsRepo: mockPoolsRepo,
    requireAuth(req) {
      req.apiKeyKind = 'managed'
      req.apiKeyRecord = { id: activeKeyId }
      req.presentedApiKey = 'sk-test'
      return true
    },
    async preDispatch(input) {
      captured.push({
        model: input.body?.model,
        zeroInject: input.zeroInject,
        poolJevProfile: input.poolJevProfile,
      })
      return { action: 'allow' }
    },
    async handleProtocol(_req, res) {
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.end('data: {"type":"response.completed","response":{"id":"resp_ws_zi","status":"completed","output":[]}}\n\n')
    },
  })

  try {
    const sendCase = async ({ keyId, compat, model }) => {
      activeKeyId = keyId
      activeRouting = { websocket: { enabled: true }, compatibility: compat }
      const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
      assert.equal(opened.ok, true)
      try {
        const done = nextFrame(opened.ws, (f) => f.type === 'response.completed')
        opened.ws.send(JSON.stringify({ type: 'response.create', model, input: 'hi' }))
        await done
      } finally {
        opened.ws.close()
      }
    }

    // 1. Pool zero_inject overrides global official_full
    await sendCase({ keyId: 'key-zero', compat: { persona_preset: 'official_full' }, model: 'claude-sonnet-5-5' })
    // 2. Pool official overrides global zero
    await sendCase({ keyId: 'key-official', compat: { persona_preset: 'zero' }, model: 'claude-sonnet-5-5' })
    // 3. Global persona_preset='official' overrides stale persona_inject='zero'
    await sendCase({
      keyId: 'key-legacy',
      compat: { persona_preset: 'official', persona_inject: 'zero' },
      model: 'claude-sonnet-5-5',
    })
    // 4. Global alias persona_preset='0' resolves to zeroInject=true
    await sendCase({ keyId: 'key-legacy', compat: { persona_preset: '0' }, model: 'claude-sonnet-5-5' })
    // 5. Legacy crag_persona_preset='zero' fallback resolves to zeroInject=true
    await sendCase({ keyId: 'key-legacy', compat: { crag_persona_preset: 'zero' }, model: 'claude-sonnet-5-5' })
    // 6. OpenAI model always resolves to zeroInject=false even with global zero
    await sendCase({ keyId: 'key-legacy', compat: { persona_preset: 'zero' }, model: 'gpt-5.4' })

    assert.deepEqual(captured, [
      { model: 'claude-sonnet-5-5', zeroInject: true, poolJevProfile: 'bypass_trusted' },
      { model: 'claude-sonnet-5-5', zeroInject: false, poolJevProfile: 'enforce' },
      { model: 'claude-sonnet-5-5', zeroInject: false, poolJevProfile: null },
      { model: 'claude-sonnet-5-5', zeroInject: true, poolJevProfile: null },
      { model: 'claude-sonnet-5-5', zeroInject: true, poolJevProfile: null },
      { model: 'gpt-5.4', zeroInject: false, poolJevProfile: null },
    ])
  } finally {
    await live.close()
  }
})

test('createSseJsonBridge retains streamed output_item.done items when terminal output is empty', () => {
  const bridge = createSseJsonBridge()
  const reasoning = { type: 'reasoning', id: 'rs_1', summary: [] }
  const fnCall = {
    type: 'function_call',
    id: 'fc_1',
    call_id: 'call_fc_1',
    name: 'lookup',
    arguments: '{"q":"ok"}',
    status: 'completed',
  }
  const customCall = {
    type: 'custom_tool_call',
    id: 'ctc_1',
    call_id: 'call_ctc_1',
    name: 'exec',
    input: 'pwd',
    status: 'completed',
  }
  const msg = {
    type: 'message',
    id: 'msg_1',
    role: 'assistant',
    status: 'completed',
    content: [{ type: 'output_text', text: 'done' }],
  }

  // Feed out-of-order output_index and an unfinished output_item.added stub;
  // terminal response.completed carries output: [] (upstream WS behavior).
  bridge.push(
    `data: ${JSON.stringify({ type: 'response.created', response: { id: 'resp_empty_term', output: [] } })}\n\n`,
  )
  bridge.push(
    `data: ${JSON.stringify({
      type: 'response.output_item.added',
      output_index: 3,
      item: { type: 'message', id: 'msg_stub', role: 'assistant', status: 'in_progress', content: [] },
    })}\n\n`,
  )
  bridge.push(`data: ${JSON.stringify({ type: 'response.output_item.done', output_index: 2, item: customCall })}\n\n`)
  bridge.push(`data: ${JSON.stringify({ type: 'response.output_item.done', output_index: 0, item: reasoning })}\n\n`)
  bridge.push(`data: ${JSON.stringify({ type: 'response.output_item.done', output_index: 1, item: fnCall })}\n\n`)
  bridge.push(
    `data: ${JSON.stringify({
      type: 'response.completed',
      response: { id: 'resp_empty_term', status: 'completed', output: [] },
    })}\n\n`,
  )
  bridge.finish()

  const snap = bridge.snapshot()
  assert.equal(bridge.terminal, 'completed')
  assert.equal(snap.id, 'resp_empty_term')
  assert.deepEqual(snap.output, [reasoning, fnCall, customCall])

  // Interrupted response.incomplete with empty output also retains streamed done items.
  const interrupted = createSseJsonBridge()
  interrupted.push(
    `data: ${JSON.stringify({ type: 'response.created', response: { id: 'resp_int_empty', output: [] } })}\n\n`,
  )
  interrupted.push(`data: ${JSON.stringify({ type: 'response.output_item.done', output_index: 0, item: msg })}\n\n`)
  interrupted.push(
    `data: ${JSON.stringify({
      type: 'response.incomplete',
      response: {
        id: 'resp_int_empty',
        status: 'incomplete',
        incomplete_details: { reason: 'interrupted' },
        output: [],
      },
    })}\n\n`,
  )
  interrupted.finish()
  assert.equal(interrupted.terminal, 'incomplete')
  assert.deepEqual(interrupted.snapshot().output, [msg])
})

test('previous_response_id replay preserves streamed tool calls when response.completed output is empty', async () => {
  const hops = []
  const live = await listen({
    routing: ENABLED,
    requireAuth: allowAuth,
    async handleProtocol(req, res) {
      const body = await readJson(req)
      hops.push(body)
      const turn = hops.length
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      if (turn === 1) {
        res.write(
          `data: ${JSON.stringify({ type: 'response.created', response: { id: 'resp_tc_1', output: [] } })}\n\n`,
        )
        res.write(
          `data: ${JSON.stringify({
            type: 'response.output_item.done',
            output_index: 0,
            item: {
              type: 'function_call',
              id: 'fc_1',
              call_id: 'call_fn_1',
              name: 'read_file',
              arguments: '{"path":"a.txt"}',
              status: 'completed',
            },
          })}\n\n`,
        )
        res.write(
          `data: ${JSON.stringify({
            type: 'response.output_item.done',
            output_index: 1,
            item: {
              type: 'custom_tool_call',
              id: 'ctc_1',
              call_id: 'call_custom_1',
              name: 'exec',
              input: 'ls',
              status: 'completed',
            },
          })}\n\n`,
        )
        res.write(
          `data: ${JSON.stringify({
            type: 'response.completed',
            response: { id: 'resp_tc_1', status: 'completed', output: [] },
          })}\n\n`,
        )
        res.end()
        return
      }
      res.write(
        `data: ${JSON.stringify({
          type: 'response.completed',
          response: {
            id: 'resp_tc_2',
            status: 'completed',
            output: [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'ok' }] }],
          },
        })}\n\n`,
      )
      res.end()
    },
  })
  try {
    const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
    assert.equal(opened.ok, true)
    const { ws } = opened
    ws.send(JSON.stringify({ type: 'response.create', model: 'gpt-5.4', input: 'run tools' }))
    await nextFrame(ws, (f) => f.type === 'response.completed' && f.response?.id === 'resp_tc_1')

    ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        previous_response_id: 'resp_tc_1',
        input: [
          { type: 'function_call_output', call_id: 'call_fn_1', output: 'hello' },
          { type: 'custom_tool_call_output', call_id: 'call_custom_1', output: 'world' },
        ],
      }),
    )
    await nextFrame(ws, (f) => f.type === 'response.completed' && f.response?.id === 'resp_tc_2')

    assert.equal(hops.length, 2)
    assert.equal(hops[1].previous_response_id, undefined)
    assert.deepEqual(
      hops[1].input.map((item) => ({ type: item.type, call_id: item.call_id || null })),
      [
        { type: 'message', call_id: null },
        { type: 'function_call', call_id: 'call_fn_1' },
        { type: 'custom_tool_call', call_id: 'call_custom_1' },
        { type: 'function_call_output', call_id: 'call_fn_1' },
        { type: 'custom_tool_call_output', call_id: 'call_custom_1' },
      ],
    )
    ws.close()
    await once(ws, 'close')
  } finally {
    await live.close()
  }
})

test('multiplexed WS frame prompt_cache_key isolates mismatched handshake session headers across follow-ups', async () => {
  const seen = []
  const live = await listen({
    routing: ENABLED,
    requireAuth: allowAuth,
    async handleProtocol(req, res) {
      const body = await readJson(req)
      const n = seen.length + 1
      seen.push({ headers: { ...req.headers }, body })
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.write(
        `data: ${JSON.stringify({
          type: 'response.completed',
          response: {
            id: `resp_iso_${n}`,
            status: 'completed',
            output: [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text: `r${n}` }] }],
          },
        })}\n\n`,
      )
      res.end()
    },
  })
  try {
    const opened = await openWs(live.url, {
      authorization: 'Bearer sk-test',
      session_id: 'sess-upgrade-a',
      'x-session-id': 'sess-upgrade-a',
      'x-codex-turn-state': 'turn-state-a',
      'x-codex-turn-metadata': '{"session_id":"sess-upgrade-a"}',
      'x-codex-parent-thread-id': 'parent-a',
      'x-client-request-id': 'creq-upgrade',
      'user-agent': 'Codex Desktop/test',
    })
    assert.equal(opened.ok, true)
    const { ws } = opened

    // 1. Frame with different prompt_cache_key strips mismatched upgrade session/turn headers.
    ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        prompt_cache_key: 'sess-frame-b',
        input: 'hello b',
      }),
    )
    await nextFrame(ws, (f) => f.type === 'response.completed' && f.response?.id === 'resp_iso_1')

    // 2. Follow-up via previous_response_id without repeating prompt_cache_key retains sess-frame-b isolation.
    ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        previous_response_id: 'resp_iso_1',
        input: 'follow-up b',
      }),
    )
    await nextFrame(ws, (f) => f.type === 'response.completed' && f.response?.id === 'resp_iso_2')

    // 3. Frame with matching prompt_cache_key keeps handshake session/turn headers.
    ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        prompt_cache_key: 'sess-upgrade-a',
        input: 'hello a',
      }),
    )
    await nextFrame(ws, (f) => f.type === 'response.completed' && f.response?.id === 'resp_iso_3')

    // 4. Frame with no body session key keeps handshake headers.
    ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        input: 'hello default',
      }),
    )
    await nextFrame(ws, (f) => f.type === 'response.completed' && f.response?.id === 'resp_iso_4')

    for (const item of seen) assert.equal(item.headers['x-client-request-id'], undefined)
    for (const idx of [0, 1]) {
      assert.equal(seen[idx].headers.session_id, undefined)
      assert.equal(seen[idx].headers['x-session-id'], undefined)
      assert.equal(seen[idx].headers['x-codex-turn-state'], undefined)
      assert.equal(seen[idx].headers['x-codex-turn-metadata'], undefined)
      assert.equal(seen[idx].headers['x-codex-parent-thread-id'], undefined)
      assert.equal(seen[idx].headers['user-agent'], 'Codex Desktop/test')
      assert.equal(seen[idx].body.prompt_cache_key, 'sess-frame-b')
    }
    for (const idx of [2, 3]) {
      assert.equal(seen[idx].headers.session_id, 'sess-upgrade-a')
      assert.equal(seen[idx].headers['x-session-id'], 'sess-upgrade-a')
      assert.equal(seen[idx].headers['x-codex-turn-state'], 'turn-state-a')
    }
    ws.close()
    await once(ws, 'close')
  } finally {
    await live.close()
  }
})

test('real handleProtocol + StickyRouter keeps distinct outbound_session_id per prompt_cache_key on one WS', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-responses-ws-pool-iso-'))
  writeGptVm(root, 'vm-gpt-a')
  const stickyRouter = new StickyRouter({
    dataDir: path.join(root, 'data'),
    config: { sticky: { enabled: true, mode: 'conversation', ttl_seconds: 3600 } },
  })
  const outboundCalls = []
  const live = await listenWithHandleProtocol(root, {
    stickyRouter,
    requestLog: {
      start: () => ({ request_id: 'ws-iso', t0: Date.now() }),
      finish() {},
    },
    apiKeyStore: {
      acquire: () => ({ ok: true }),
      recordUsage() {},
      release() {},
    },
    codexOps: {
      streamCodexKernel: async ({ body, envelope, onEvent }) => {
        const idx = outboundCalls.length + 1
        outboundCalls.push({
          promptCacheKey: body?.prompt_cache_key,
          outboundSessionId: envelope?.session?.session_id,
          headerSessionId: envelope?.headers?.['session-id'],
        })
        await onEvent(`data: {"type":"response.created","response":{"id":"resp_pool_${idx}","output":[]}}\n\n`)
        await onEvent(
          `data: {"type":"response.completed","response":{"id":"resp_pool_${idx}","status":"completed","output":[]}}\n\n`,
        )
        return { ok: true, status: 200, terminalState: 'verified' }
      },
    },
  })
  try {
    const opened = await openWs(live.url, {
      authorization: 'Bearer sk-test',
      session_id: 'sess-pool-owner',
    })
    assert.equal(opened.ok, true)
    const { ws } = opened

    ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        prompt_cache_key: 'sess-conv-1',
        input: 'turn 1 conv 1',
      }),
    )
    await nextFrame(ws, (f) => f.type === 'response.completed' && f.response?.id === 'resp_pool_1')

    ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        prompt_cache_key: 'sess-conv-2',
        input: 'turn 1 conv 2',
      }),
    )
    await nextFrame(ws, (f) => f.type === 'response.completed' && f.response?.id === 'resp_pool_2')

    ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        previous_response_id: 'resp_pool_1',
        input: 'turn 2 conv 1',
      }),
    )
    await nextFrame(ws, (f) => f.type === 'response.completed' && f.response?.id === 'resp_pool_3')

    assert.equal(outboundCalls.length, 3)
    assert.ok(outboundCalls[0].outboundSessionId)
    assert.ok(outboundCalls[1].outboundSessionId)
    assert.notEqual(outboundCalls[0].outboundSessionId, outboundCalls[1].outboundSessionId)
    assert.equal(outboundCalls[2].outboundSessionId, outboundCalls[0].outboundSessionId)
    assert.equal(outboundCalls[0].promptCacheKey, outboundCalls[0].outboundSessionId)
    assert.equal(outboundCalls[1].promptCacheKey, outboundCalls[1].outboundSessionId)
    ws.close()
    await once(ws, 'close')
  } finally {
    await live.close()
    stickyRouter.db?.close?.()
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('sessionless Responses WS previous_response_id chain propagates stable _responsesWsChainSessionId without mutating _responsesWsReplay', async () => {
  const seen = []
  const live = await listen({
    routing: ENABLED,
    requireAuth: allowAuth,
    handleProtocol: async (req, res) => {
      const idx = seen.length + 1
      seen.push({
        replay: req._responsesWsReplay,
        chainSid: req._responsesWsChainSessionId || null,
      })
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.write(
        `data: ${JSON.stringify({
          type: 'response.completed',
          response: {
            id: `resp_chain_${idx}`,
            status: 'completed',
            output: [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text: `ok-${idx}` }] }],
          },
        })}\n\n`,
      )
      res.end()
    },
  })
  try {
    const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
    assert.equal(opened.ok, true)
    const { ws } = opened
    ws.send(JSON.stringify({ type: 'response.create', model: 'gpt-5.4', input: 'turn 1' }))
    await nextFrame(ws, (f) => f.type === 'response.completed' && f.response?.id === 'resp_chain_1')
    ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        previous_response_id: 'resp_chain_1',
        input: 'turn 2',
      }),
    )
    await nextFrame(ws, (f) => f.type === 'response.completed' && f.response?.id === 'resp_chain_2')
    assert.equal(seen.length, 2)
    assert.ok(seen[0].chainSid, 'turn 1 must mint a chain session id when no explicit session header/body exists')
    assert.equal(seen[1].chainSid, seen[0].chainSid, 'turn 2 must inherit turn 1 chain session id')
    assert.deepEqual(seen[1].replay, { previous_response_id: 'resp_chain_1' })
    ws.close()
    await once(ws, 'close')
  } finally {
    await live.close()
  }
})

test('7-slot pool + real handleProtocol + kin-scheduler keeps sessionless WS warmup, previous_response_id, and unchained follow-ups on the same slot', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-responses-ws-7slot-'))
  for (let i = 1; i <= 7; i += 1) writeGptVm(root, `vm-gpt-${i}`)
  const stickyRouter = new StickyRouter({
    dataDir: path.join(root, 'data'),
    config: { sticky: { enabled: true, mode: 'conversation', ttl_seconds: 3600 } },
  })
  let hopSeq = 0
  const callsByConnection = []
  let activeCalls = null
  const live = await listenWithHandleProtocol(root, {
    stickyRouter,
    requestLog: {
      start: () => ({ request_id: `ws-7slot-${hopSeq + 1}`, t0: Date.now() }),
      finish() {},
    },
    apiKeyStore: {
      acquire: () => ({ ok: true }),
      recordUsage() {},
      release() {},
    },
    codexOps: {
      streamCodexKernel: async ({ exec, body, envelope, onEvent }) => {
        hopSeq += 1
        const respId = `resp_7slot_${hopSeq}`
        activeCalls.push({
          vmId: exec.vmId,
          outboundSessionId: envelope?.session?.session_id || null,
          headerSessionId: envelope?.headers?.['session-id'] || null,
          promptCacheKey: body?.prompt_cache_key || null,
          instructions: body?.instructions,
          tools: body?.tools,
          generate: body?.generate,
          wsReplay: envelope?.options?.ws_replay || null,
        })
        await onEvent(`data: ${JSON.stringify({ type: 'response.created', response: { id: respId, output: [] } })}\n\n`)
        await onEvent(
          `data: ${JSON.stringify({
            type: 'response.completed',
            response: {
              id: respId,
              status: 'completed',
              output: [
                { type: 'message', role: 'assistant', content: [{ type: 'output_text', text: `ok-${hopSeq}` }] },
              ],
            },
          })}\n\n`,
        )
        return { ok: true, status: 200, terminalState: 'verified' }
      },
    },
  })
  try {
    const firstTurnSlots = new Set()
    const baseTools = [{ type: 'function', name: 'shell', parameters: { type: 'object', properties: {} } }]
    for (let connIdx = 0; connIdx < 12; connIdx += 1) {
      const connCalls = []
      callsByConnection.push(connCalls)
      activeCalls = connCalls
      const opened = await openWs(live.url, { authorization: 'Bearer sk-test' })
      assert.equal(opened.ok, true)
      const { ws } = opened

      // Turn 1: generate: false warmup with empty input and request defaults
      ws.send(
        JSON.stringify({
          type: 'response.create',
          model: 'gpt-5.4',
          generate: false,
          instructions: `You are Codex conn-${connIdx}.`,
          tools: baseTools,
          input: [],
        }),
      )
      const warmDone = await nextFrame(ws, (f) => f.type === 'response.completed')
      const warmId = warmDone.response.id

      // Turn 2: previous_response_id continuation omitting instructions and tools
      ws.send(
        JSON.stringify({
          type: 'response.create',
          model: 'gpt-5.4',
          previous_response_id: warmId,
          input: [{ type: 'message', role: 'user', content: [{ type: 'input_text', text: `run task ${connIdx}` }] }],
        }),
      )
      await nextFrame(ws, (f) => f.type === 'response.completed' && f.response?.id !== warmId)

      // Turn 3: unchained turn on the same WS omitting previous_response_id
      ws.send(
        JSON.stringify({
          type: 'response.create',
          model: 'gpt-5.4',
          input: [
            {
              type: 'message',
              role: 'user',
              content: [{ type: 'input_text', text: `unchained follow-up ${connIdx}` }],
            },
          ],
        }),
      )
      await nextFrame(ws, (f) => f.type === 'response.completed')

      ws.close()
      await once(ws, 'close')

      assert.equal(connCalls.length, 3)
      const [turn1, turn2, turn3] = connCalls
      firstTurnSlots.add(turn1.vmId)
      assert.ok(turn1.outboundSessionId)
      assert.equal(turn2.vmId, turn1.vmId, `conn ${connIdx} turn 2 drifted from ${turn1.vmId} to ${turn2.vmId}`)
      assert.equal(turn3.vmId, turn1.vmId, `conn ${connIdx} turn 3 drifted from ${turn1.vmId} to ${turn3.vmId}`)
      assert.equal(turn2.outboundSessionId, turn1.outboundSessionId)
      assert.equal(turn3.outboundSessionId, turn1.outboundSessionId)
      assert.equal(turn2.headerSessionId, turn1.headerSessionId)
      assert.equal(turn3.headerSessionId, turn1.headerSessionId)
      assert.equal(turn2.promptCacheKey, turn1.promptCacheKey)
      assert.equal(turn3.promptCacheKey, turn1.promptCacheKey)
      assert.equal(turn1.generate, false)
      assert.equal(turn2.generate, undefined)
      assert.equal(turn2.instructions, `You are Codex conn-${connIdx}.`)
      assert.deepEqual(turn2.tools, baseTools)
      assert.deepEqual(turn2.wsReplay, { previous_response_id: warmId })
    }
    assert.ok(firstTurnSlots.size > 1, 'initial turns must distribute across multiple slots in the 7-slot pool')
  } finally {
    await live.close()
    stickyRouter.db?.close?.()
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('real handleProtocol + kin-scheduler isolates client_metadata.session_id and client_metadata.thread_id across 4 GPT slots on one WS', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-responses-ws-client-meta-'))
  for (let i = 1; i <= 4; i += 1) writeGptVm(root, `vm-cm-${i}`)
  const stickyRouter = new StickyRouter({
    dataDir: path.join(root, 'data'),
    config: { sticky: { enabled: true, mode: 'conversation', ttl_seconds: 3600 } },
  })
  const calls = []
  const live = await listenWithHandleProtocol(root, {
    stickyRouter,
    requestLog: {
      start: () => ({ request_id: `ws-cm-${calls.length + 1}`, t0: Date.now() }),
      finish() {},
    },
    apiKeyStore: {
      acquire: () => ({ ok: true }),
      recordUsage() {},
      release() {},
    },
    codexOps: {
      streamCodexKernel: async ({ exec, body, envelope, onEvent }) => {
        const idx = calls.length + 1
        const respId = `resp_cm_${idx}`
        calls.push({
          vmId: exec.vmId,
          outboundSessionId: envelope?.session?.session_id || null,
          bodyClientMetadata: body?.client_metadata,
          turnStateHeader: envelope?.headers?.['x-codex-turn-state'] || null,
        })
        await onEvent(`data: ${JSON.stringify({ type: 'response.created', response: { id: respId, output: [] } })}\n\n`)
        await onEvent(
          `data: ${JSON.stringify({
            type: 'response.completed',
            response: {
              id: respId,
              status: 'completed',
              output: [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text: `cm-${idx}` }] }],
            },
          })}\n\n`,
        )
        return { ok: true, status: 200, terminalState: 'verified' }
      },
    },
  })
  try {
    const opened = await openWs(live.url, {
      authorization: 'Bearer sk-test',
      session_id: 'sess-upgrade-owner',
      'x-codex-turn-state': 'turn-state-owner',
    })
    assert.equal(opened.ok, true)
    const { ws } = opened

    ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        client_metadata: { session_id: 'sess-cm-1' },
        input: 'hello cm 1',
      }),
    )
    await nextFrame(ws, (f) => f.type === 'response.completed' && f.response?.id === 'resp_cm_1')

    ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        client_metadata: { thread_id: 'sess-cm-2' },
        input: 'hello cm 2',
      }),
    )
    await nextFrame(ws, (f) => f.type === 'response.completed' && f.response?.id === 'resp_cm_2')

    // Follow-up via previous_response_id omitting client_metadata retains sess-cm-1's slot & session
    ws.send(
      JSON.stringify({
        type: 'response.create',
        model: 'gpt-5.4',
        previous_response_id: 'resp_cm_1',
        input: 'follow-up cm 1',
      }),
    )
    await nextFrame(ws, (f) => f.type === 'response.completed' && f.response?.id === 'resp_cm_3')

    assert.equal(calls.length, 3)
    assert.equal(calls[0].bodyClientMetadata, undefined)
    assert.equal(calls[1].bodyClientMetadata, undefined)
    assert.equal(calls[2].bodyClientMetadata, undefined)
    assert.equal(calls[0].turnStateHeader, null)
    assert.equal(calls[1].turnStateHeader, null)
    assert.equal(calls[2].turnStateHeader, null)
    assert.notEqual(calls[0].outboundSessionId, calls[1].outboundSessionId)
    assert.equal(calls[2].vmId, calls[0].vmId)
    assert.equal(calls[2].outboundSessionId, calls[0].outboundSessionId)

    ws.close()
    await once(ws, 'close')
  } finally {
    await live.close()
    stickyRouter.db?.close?.()
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('expandPreviousResponse inherits requestDefaults from snapshot unless explicitly overridden', () => {
  const snapshot = {
    input: [{ type: 'message', role: 'user', content: [{ type: 'input_text', text: 'first' }] }],
    output: [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'reply-1' }] }],
    requestDefaults: {
      instructions: 'default sys',
      tools: [{ type: 'function', name: 'read_file' }],
      tool_choice: 'auto',
      parallel_tool_calls: true,
    },
  }
  const inherited = expandPreviousResponse(
    {
      model: 'gpt-5.4',
      previous_response_id: 'resp_1',
      input: 'second',
    },
    snapshot,
  )
  assert.equal(inherited.previous_response_id, undefined)
  assert.equal(inherited.instructions, 'default sys')
  assert.deepEqual(inherited.tools, [{ type: 'function', name: 'read_file' }])
  assert.equal(inherited.tool_choice, 'auto')
  assert.equal(inherited.parallel_tool_calls, true)
  assert.equal(inherited.input.length, 3)

  const overridden = expandPreviousResponse(
    {
      model: 'gpt-5.4',
      previous_response_id: 'resp_1',
      instructions: 'override sys',
      tools: [],
      parallel_tool_calls: false,
      input: 'third',
    },
    snapshot,
  )
  assert.equal(overridden.instructions, 'override sys')
  assert.deepEqual(overridden.tools, [])
  assert.equal(overridden.tool_choice, 'auto')
  assert.equal(overridden.parallel_tool_calls, false)
})
