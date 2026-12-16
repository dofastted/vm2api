import assert from 'node:assert/strict'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { createDirectCragClient } from '../../src/lib/gemini/direct-client.mjs'
import { isGeminiRoutedImageModel } from '../../src/lib/gemini/handle-images.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'
import {
  createGeminiProtocolStreamEncoder,
  renderGeminiProtocolResponse,
} from '../../src/lib/protocol/gemini-convert.mjs'
import { imageModelAnswer } from '../../src/lib/protocol/image-model-bridge.mjs'

function makeImageEnv(id) {
  return {
    id,
    name: `env-${id}`,
    proxy_id: 'px-1',
    auth_method: 'oauth',
    auth_state: 'authorized',
    runtime_ready: true,
    billing_ready: true,
    models_discovered: true,
    models: ['gemini-4-hydrogen', 'gemini-3.1-flash-image', 'gemini-nano-banana-3'],
    call_models: ['gemini-4-hydrogen', 'gemini-3.1-flash-image', 'gemini-nano-banana-3'],
    max_concurrency: 4,
    account: { email: `${id}@example.com` },
  }
}

function makeMultiNodeRuntime(envIds) {
  const acquires = []
  const releases = []
  let leaseSeq = 0
  return {
    acquires,
    releases,
    async acquireNode(req) {
      acquires.push(req)
      const excluded = new Set(req.excludeNodes || [])
      const nextId = envIds.find((id) => !excluded.has(`gemini_env:${id}`))
      if (!nextId) {
        throw new Error('no remaining node')
      }
      leaseSeq += 1
      return {
        lease_id: `lease-${leaseSeq}`,
        resolved_pool_id: 'gemini',
        selected_node: { node_id: nextId, node_key: `gemini_env:${nextId}` },
        explain: null,
      }
    },
    async syncEnvironments() {},
    async commitLease() {},
    async releaseLease(leaseId, payload) {
      releases.push({ leaseId, payload })
    },
  }
}

function makeDirectClient(handler) {
  const calls = []
  return {
    calls,
    async resolveTarget({ id, model }) {
      return {
        accountId: id,
        socketPath: `/tmp/fake-${id}.sock`,
        token: 'tok',
        model,
      }
    },
    async submitDirectImages(req) {
      calls.push({ accountId: req.target.accountId, model: req.bodyObj.model })
      return handler(req)
    },
  }
}

test('scheduler.images fails over on failoverable 404 gemini_model_unavailable to healthy account', async () => {
  const env1 = 'gemini-111111111111111111111111'
  const env2 = 'gemini-222222222222222222222222'
  const rt = makeMultiNodeRuntime([env1, env2])
  const directClient = makeDirectClient(async ({ target }) => {
    if (target.accountId === env1) {
      const err = new Error('Unknown model ID: gemini-nano-banana-3')
      err.status = 404
      err.upstreamStatus = 404
      err.code = 'gemini_model_unavailable'
      err.workerCode = 'model_not_found'
      err.failoverable = true
      err.retryable = false
      return { ok: false, status: 404, error: err }
    }
    return {
      ok: true,
      status: 200,
      body: { created: 1700000000, data: [{ b64_json: 'RkFLRV9KUEVH' }] },
    }
  })

  const scheduler = createGeminiScheduler({
    callHost: async (op) =>
      op === 'list' ? { payload_state: 'installed', environments: [makeImageEnv(env1), makeImageEnv(env2)] } : {},
    directClient,
    resolveProxy: () => 'http://127.0.0.1:8080',
  })

  const res = await scheduler.images({
    kind: 'generations',
    model: 'gemini-nano-banana-3',
    body: { model: 'gemini-nano-banana-3', prompt: 'yellow star', n: 1, response_format: 'b64_json' },
    schedulerRuntime: rt,
  })

  assert.equal(res.ok, true)
  assert.equal(res.status, 200)
  assert.equal(res.account_id, env2)
  assert.equal(res.attempt_count, 2)
  assert.deepEqual(
    directClient.calls.map((c) => c.accountId),
    [env1, env2],
  )
  assert.deepEqual(rt.acquires[1].excludeNodes, [`gemini_env:${env1}`])
})

test('scheduler.images does NOT fail over on non-failoverable 404 gemini_model_unavailable', async () => {
  const env1 = 'gemini-111111111111111111111111'
  const env2 = 'gemini-222222222222222222222222'
  const rt = makeMultiNodeRuntime([env1, env2])
  const directClient = makeDirectClient(async () => {
    const err = new Error('Unknown model ID: gemini-nano-banana-3')
    err.status = 404
    err.upstreamStatus = 404
    err.code = 'gemini_model_unavailable'
    err.failoverable = false
    return { ok: false, status: 404, error: err }
  })

  const scheduler = createGeminiScheduler({
    callHost: async (op) =>
      op === 'list' ? { payload_state: 'installed', environments: [makeImageEnv(env1), makeImageEnv(env2)] } : {},
    directClient,
    resolveProxy: () => 'http://127.0.0.1:8080',
  })

  await assert.rejects(
    () =>
      scheduler.images({
        kind: 'generations',
        model: 'gemini-nano-banana-3',
        body: { model: 'gemini-nano-banana-3', prompt: 'yellow star', n: 1, response_format: 'b64_json' },
        schedulerRuntime: rt,
      }),
    (err) => err?.status === 404 && err?.code === 'gemini_model_unavailable' && err?.attemptCount === 1,
  )
  assert.deepEqual(
    directClient.calls.map((c) => c.accountId),
    [env1],
  )
})

test('scheduler.images fails over on 403 ToS-banned account and reports permanent_ban', async () => {
  const env1 = 'gemini-111111111111111111111111'
  const env2 = 'gemini-222222222222222222222222'
  const rt = makeMultiNodeRuntime([env1, env2])
  const directClient = makeDirectClient(async ({ target }) => {
    if (target.accountId === env1) {
      const err = new Error('This service has been disabled in this account for violation of Terms of Service.')
      err.status = 403
      err.upstreamStatus = 403
      err.code = 'gemini_account_suspended'
      err.failoverable = true
      return { ok: false, status: 403, error: err }
    }
    return {
      ok: true,
      status: 200,
      body: { created: 1700000000, data: [{ b64_json: 'RkFLRV9KUEVH' }] },
    }
  })

  const scheduler = createGeminiScheduler({
    callHost: async (op) =>
      op === 'list' ? { payload_state: 'installed', environments: [makeImageEnv(env1), makeImageEnv(env2)] } : {},
    directClient,
    resolveProxy: () => 'http://127.0.0.1:8080',
  })

  const res = await scheduler.images({
    kind: 'generations',
    model: 'gemini-nano-banana-3',
    body: { model: 'gemini-nano-banana-3', prompt: 'yellow star', n: 1, response_format: 'b64_json' },
    schedulerRuntime: rt,
  })

  assert.equal(res.ok, true)
  assert.equal(res.account_id, env2)
  assert.equal(res.attempt_count, 2)
  assert.equal(rt.releases[0].payload.error_class, 'permanent_ban')
})

test('scheduler.images blocks same-request failover on standard upstream 429 quota_exhausted per SSOT policy', async () => {
  const env1 = 'gemini-111111111111111111111111'
  const env2 = 'gemini-222222222222222222222222'
  const rt = makeMultiNodeRuntime([env1, env2])
  const directClient = makeDirectClient(async () => {
    const err = new Error('You have exhausted your capacity on this model. Your quota will reset after 1h43m15s.')
    err.status = 429
    err.upstreamStatus = 429
    err.code = 'gemini_quota_exhausted'
    err.failoverable = true
    return { ok: false, status: 429, error: err }
  })

  const scheduler = createGeminiScheduler({
    callHost: async (op) =>
      op === 'list' ? { payload_state: 'installed', environments: [makeImageEnv(env1), makeImageEnv(env2)] } : {},
    directClient,
    resolveProxy: () => 'http://127.0.0.1:8080',
  })

  await assert.rejects(
    () =>
      scheduler.images({
        kind: 'generations',
        model: 'gemini-nano-banana-3',
        body: { model: 'gemini-nano-banana-3', prompt: 'yellow star', n: 1, response_format: 'b64_json' },
        schedulerRuntime: rt,
      }),
    (err) => err?.status === 429 && err?.code === 'gemini_quota_exhausted' && err?.attemptCount === 1,
  )
  assert.deepEqual(
    directClient.calls.map((c) => c.accountId),
    [env1],
  )
})

test('directClient.submitDirectImages rejects HTTP 200 empty data as failoverable 502 gemini_inference_invalid_output', async (t) => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-img-empty-'))
  const sockPath = path.join(tmpDir, 'craggemini.sock')
  const server = http.createServer((req, res) => {
    req.resume()
    req.on('end', () => {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ created: 1700000000, data: [] }))
    })
  })
  await new Promise((resolve) => server.listen(sockPath, resolve))
  t.after(async () => {
    await new Promise((resolve) => server.close(resolve))
    fs.rmSync(tmpDir, { recursive: true, force: true })
  })

  const direct = createDirectCragClient({ callHost: async () => ({ ok: false }) })
  const outcome = await direct.submitDirectImages({
    target: { accountId: 'acc-empty', socketPath: sockPath, token: 'tok-empty' },
    kind: 'generations',
    bodyObj: { model: 'gemini-nano-banana-3', prompt: 'red square' },
    requestId: 'req-empty-1',
    timeoutMs: 5000,
  })

  assert.equal(outcome.ok, false)
  assert.equal(outcome.status, 502)
  assert.equal(outcome.error?.code, 'gemini_inference_invalid_output')
  assert.equal(outcome.error?.failoverable, true)
})

test('scheduler.images fails over when first account returns HTTP 200 with empty image data', async () => {
  const env1 = 'gemini-111111111111111111111111'
  const env2 = 'gemini-222222222222222222222222'
  const rt = makeMultiNodeRuntime([env1, env2])
  const directClient = makeDirectClient(async ({ target }) => {
    if (target.accountId === env1) {
      return { ok: true, status: 200, body: { created: 1700000000, data: [] } }
    }
    return {
      ok: true,
      status: 200,
      body: { created: 1700000000, data: [{ b64_json: 'RkFLRV9KUEVH', mime_type: 'image/jpeg' }] },
    }
  })

  const scheduler = createGeminiScheduler({
    callHost: async (op) =>
      op === 'list' ? { payload_state: 'installed', environments: [makeImageEnv(env1), makeImageEnv(env2)] } : {},
    directClient,
    resolveProxy: () => 'http://127.0.0.1:8080',
  })

  const res = await scheduler.images({
    kind: 'generations',
    model: 'gemini-nano-banana-3',
    body: { model: 'gemini-nano-banana-3', prompt: 'yellow star', n: 1, response_format: 'b64_json' },
    schedulerRuntime: rt,
  })

  assert.equal(res.ok, true)
  assert.equal(res.account_id, env2)
  assert.equal(res.attempt_count, 2)
  assert.deepEqual(
    directClient.calls.map((c) => c.accountId),
    [env1, env2],
  )
})

test('imageModelAnswer and gemini-convert preserve per-row JPEG mime_type and output_format', () => {
  assert.equal(isGeminiRoutedImageModel('gemini-nano-banana-3'), true)

  const b64 = '/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAA=='
  const chatRes = imageModelAnswer(
    'openai.chat',
    { created: 1700000000, data: [{ b64_json: b64, mime_type: 'image/jpeg' }] },
    { model: 'gemini-nano-banana-3', stream: false },
  )
  assert.equal(chatRes.ok, true)
  assert.ok(chatRes.body.choices[0].message.content.includes(`data:image/jpeg;base64,${b64}`))

  const respRes = imageModelAnswer(
    'openai.responses',
    { created: 1700000000, data: [{ b64_json: b64, mime_type: 'image/jpeg' }] },
    { model: 'gemini-nano-banana-3', stream: false },
  )
  assert.equal(respRes.ok, true)
  assert.equal(respRes.body.output[0].output_format, 'jpeg')

  const nsResp = renderGeminiProtocolResponse(
    'openai-responses',
    {
      id: 'resp_ns_1',
      text: '',
      thinking: '',
      toolCalls: [],
      images: [{ mediaType: 'image/jpeg', data: b64 }],
      usage: { input_tokens: 10, output_tokens: 100 },
    },
    'gemini-nano-banana-3',
  )
  assert.equal(nsResp.output[0].type, 'image_generation_call')
  assert.equal(nsResp.output[0].output_format, 'jpeg')

  const enc = createGeminiProtocolStreamEncoder('openai-responses', { model: 'gemini-nano-banana-3' })
  const sse =
    enc.push({ kind: 'image', mediaType: 'image/webp', data: b64 }) + enc.push({ kind: 'done', finishReason: 'STOP' })
  assert.ok(sse.includes('"output_format":"webp"'), sse)
})

test('scheduler.stream openai-responses passthrough tracks pure-image image_generation_call as substantive', async (t) => {
  const b64 = '/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAA=='
  const respObj = {
    id: 'resp_img_1',
    object: 'response',
    status: 'completed',
    model: 'gemini-4-hydrogen',
    output: [
      {
        id: 'ig_1',
        type: 'image_generation_call',
        status: 'completed',
        result: b64,
        output_format: 'jpeg',
      },
    ],
    usage: { input_tokens: 10, output_tokens: 200, total_tokens: 210 },
  }
  const sseBody = [
    `event: response.created\ndata: ${JSON.stringify({ type: 'response.created', response: { id: 'resp_img_1', status: 'in_progress', model: 'gemini-4-hydrogen', output: [] } })}\n\n`,
    `event: response.in_progress\ndata: ${JSON.stringify({ type: 'response.in_progress', response: { id: 'resp_img_1', status: 'in_progress', model: 'gemini-4-hydrogen', output: [] } })}\n\n`,
    `event: response.output_item.added\ndata: ${JSON.stringify({ type: 'response.output_item.added', output_index: 0, item: { id: 'ig_1', type: 'image_generation_call', status: 'in_progress' } })}\n\n`,
    `event: response.image_generation_call.completed\ndata: ${JSON.stringify({ type: 'response.image_generation_call.completed', item_id: 'ig_1', output_index: 0 })}\n\n`,
    `event: response.output_item.done\ndata: ${JSON.stringify({ type: 'response.output_item.done', output_index: 0, item: respObj.output[0] })}\n\n`,
    `event: response.completed\ndata: ${JSON.stringify({ type: 'response.completed', response: respObj })}\n\n`,
  ].join('')

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-sched-sse-'))
  const sockPath = path.join(tmpDir, 'craggemini.sock')
  const server = http.createServer((req, res) => {
    req.resume()
    req.on('end', () => {
      res.writeHead(200, { 'content-type': 'text/event-stream; charset=utf-8' })
      res.end(sseBody)
    })
  })
  await new Promise((resolve) => server.listen(sockPath, resolve))
  t.after(async () => {
    await new Promise((resolve) => server.close(resolve))
    fs.rmSync(tmpDir, { recursive: true, force: true })
  })

  const realDirect = createDirectCragClient({ callHost: async () => ({ ok: false }) })
  const env1 = 'gemini-333333333333333333333333'
  const rt = makeMultiNodeRuntime([env1])
  const directClient = {
    async resolveTarget({ id }) {
      return {
        accountId: id,
        socketPath: sockPath,
        token: 'tok-sse',
        capabilities: ['internal_openai_responses_wire_v1'],
      }
    },
    openDirectStream: (...args) => realDirect.openDirectStream(...args),
    cancelDirectTurn: async () => ({ ok: true }),
    invalidate() {},
  }

  const scheduler = createGeminiScheduler({
    callHost: async (op) => (op === 'list' ? { payload_state: 'installed', environments: [makeImageEnv(env1)] } : {}),
    callHostStream: async () => {
      throw new Error('should use directClient stream')
    },
    resolveProxy: () => 'http://127.0.0.1:8080',
    directClient,
    schedulerRuntime: rt,
  })

  const receivedFrames = []
  const result = await scheduler.stream({
    model: 'gemini-4-hydrogen',
    inboundProtocol: 'openai-responses',
    rawInboundBody: { model: 'gemini-4-hydrogen', input: 'draw a minimal blue circle', stream: true },
    wantStream: true,
    schedulerRuntime: rt,
    onRawSseFrame(frame) {
      receivedFrames.push(frame)
    },
  })

  assert.ok(result, 'scheduler.stream must complete without throwing empty_upstream_stream')
  const joined = receivedFrames.join('')
  assert.ok(joined.includes('event: response.output_item.added'), joined)
  assert.ok(joined.includes('event: response.image_generation_call.completed'), joined)
  assert.ok(joined.includes('event: response.output_item.done'), joined)
  assert.ok(joined.includes('event: response.completed'), joined)
  assert.ok(joined.includes(b64), joined)
  assert.ok(joined.includes('"output_format":"jpeg"'), joined)
})
