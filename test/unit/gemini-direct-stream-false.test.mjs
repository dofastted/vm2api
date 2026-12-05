import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { buildDirectEnvelope, createDirectCragClient } from '../../src/lib/gemini/direct-client.mjs'
import { createGeminiPublicHandler } from '../../src/lib/gemini/routes.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'

function makeRecordingRuntime() {
  let seq = 0
  return {
    async acquireNode(params) {
      const allowed = Array.isArray(params.allowedNodeKeys) ? params.allowedNodeKeys : []
      const key = allowed[0] || 'gemini:env-stream-false'
      const id = key.split(':').slice(1).join(':')
      return {
        lease_id: `gem-lease-${++seq}`,
        lease_ttl_ms: 30_000,
        resolved_pool_id: params.originPoolId || '__default_gemini__',
        selected_node: { node_type: 'gemini_env', node_id: id, node_key: key },
        explain: { affinity: { why: 'balanced' } },
      }
    },
    async switchNode(body) {
      return this.acquireNode(body.next_attempt || {})
    },
    async commitLease() {},
    async releaseLease() {},
  }
}

function makeRes() {
  const res = new EventEmitter()
  res.headers = {}
  res.statusCode = 200
  res.chunks = []
  res.writableEnded = false
  res.setHeader = (k, v) => {
    res.headers[k.toLowerCase()] = v
  }
  res.writeHead = (status, headers = {}) => {
    res.statusCode = status
    for (const [k, v] of Object.entries(headers)) res.headers[k.toLowerCase()] = v
  }
  res.write = (chunk) => {
    res.chunks.push(typeof chunk === 'string' ? chunk : Buffer.from(chunk).toString('utf8'))
    return true
  }
  res.end = (chunk) => {
    if (chunk) res.write(chunk)
    res.writableEnded = true
    res.emit('finish')
    res.emit('close')
  }
  res.jsonBody = () => JSON.parse(res.chunks.join(''))
  return res
}

function makeReq(urlPath, body) {
  const req = new EventEmitter()
  req.method = 'POST'
  req.url = urlPath
  req.body = body
  req.headers = { 'content-type': 'application/json' }
  req.apiKeyKind = 'managed'
  req.apiKeyRecord = { id: 'key-sf', group_id: 1, group_type: 'gemini' }
  return req
}

test('buildDirectEnvelope normalizes explicit stream:false to true across direct wire protocols while leaving omitted stream unset', () => {
  for (const [wireProtocol, sampleBody] of [
    ['anthropic', { model: 'gemini-4-carbon', max_tokens: 16, messages: [{ role: 'user', content: 'say ok' }] }],
    ['openai-chat', { model: 'gemini-4-carbon', max_tokens: 16, messages: [{ role: 'user', content: 'say ok' }] }],
    ['openai-responses', { model: 'gemini-4-carbon', max_output_tokens: 16, input: 'say ok' }],
  ]) {
    const explicitFalse = buildDirectEnvelope({
      model: 'gemini-4-carbon-high',
      requestId: `req_${wireProtocol.replace(/-/g, '_')}_false`,
      wireProtocol,
      bodyObj: { ...sampleBody, stream: false },
    })
    assert.equal(explicitFalse.stream, true)
    assert.equal(explicitFalse.body.stream, true, `${wireProtocol} with stream:false must normalize body.stream=true`)

    const explicitTrue = buildDirectEnvelope({
      model: 'gemini-4-carbon-high',
      requestId: `req_${wireProtocol.replace(/-/g, '_')}_true`,
      wireProtocol,
      bodyObj: { ...sampleBody, stream: true },
    })
    assert.equal(explicitTrue.stream, true)
    assert.equal(explicitTrue.body.stream, true)

    const omitted = buildDirectEnvelope({
      model: 'gemini-4-carbon-high',
      requestId: `req_${wireProtocol.replace(/-/g, '_')}_omitted`,
      wireProtocol,
      bodyObj: sampleBody,
    })
    assert.equal(omitted.stream, true)
    assert.equal('stream' in omitted.body, false, `${wireProtocol} without stream must not inject stream key`)
  }
})

test('explicit stream:false succeeds with aggregated non-streaming JSON across /v1/messages, /v1/chat/completions, and /v1/responses (#2919)', async (t) => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'gem-sf-'))
  t.after(() => fs.rmSync(tmpDir, { recursive: true, force: true }))
  const sockPath = path.join(tmpDir, 'worker.sock')
  const token = 'a'.repeat(64)
  const receivedEnvelopes = []

  const server = http.createServer((req, res) => {
    const chunks = []
    req.on('data', (c) => chunks.push(c))
    req.on('end', () => {
      if (req.headers['x-kin-internal-token'] !== token) {
        res.writeHead(401, { 'Content-Type': 'application/json' })
        res.end(JSON.stringify({ error: { code: 'unauthorized', message: 'bad token' } }))
        return
      }
      const env = JSON.parse(Buffer.concat(chunks).toString('utf8'))
      const wireProto = req.headers['x-craggemini-wire-protocol'] || ''
      receivedEnvelopes.push({ wireProto, env })

      // Exact CRAGGemini native worker contract from #2919:
      // if body.stream is present and !== envelope.stream (true), reject with 400.
      if ('stream' in (env.body || {}) && env.body.stream !== true) {
        res.writeHead(400, { 'Content-Type': 'application/json' })
        res.end(
          JSON.stringify({
            error: {
              code: 'gemini_invalid_request',
              message: 'body.stream must be a boolean matching stream=true',
            },
          }),
        )
        return
      }

      res.writeHead(200, { 'Content-Type': 'text/event-stream; charset=utf-8' })
      if (wireProto === 'anthropic') {
        res.write(
          `event: message_start\ndata: ${JSON.stringify({
            type: 'message_start',
            message: {
              id: 'msg_sf_1',
              type: 'message',
              role: 'assistant',
              model: env.body.model,
              content: [],
              usage: { input_tokens: 10, output_tokens: 0 },
            },
          })}\n\n`,
        )
        res.write(
          `event: content_block_start\ndata: ${JSON.stringify({
            type: 'content_block_start',
            index: 0,
            content_block: { type: 'text', text: '' },
          })}\n\n`,
        )
        res.write(
          `event: content_block_delta\ndata: ${JSON.stringify({
            type: 'content_block_delta',
            index: 0,
            delta: { type: 'text_delta', text: 'ok' },
          })}\n\n`,
        )
        res.write(`event: content_block_stop\ndata: ${JSON.stringify({ type: 'content_block_stop', index: 0 })}\n\n`)
        res.write(
          `event: message_delta\ndata: ${JSON.stringify({
            type: 'message_delta',
            delta: { stop_reason: 'end_turn' },
            usage: { input_tokens: 10, output_tokens: 2 },
          })}\n\n`,
        )
        res.write(`event: message_stop\ndata: ${JSON.stringify({ type: 'message_stop' })}\n\n`)
        res.write(
          `event: kin_provider_result\ndata: ${JSON.stringify({
            conversation_id: 'cs_sf_anth',
            visible_output: true,
            provider_complete: true,
            finish_reason: 'end_turn',
            usage: { input_tokens: 10, output_tokens: 2 },
          })}\n\n`,
        )
        res.end()
        return
      }
      if (wireProto === 'openai-chat') {
        res.write(
          `data: ${JSON.stringify({
            id: 'chatcmpl_sf_1',
            object: 'chat.completion.chunk',
            created: 1700000000,
            model: env.body.model,
            choices: [{ index: 0, delta: { role: 'assistant', content: 'ok' }, finish_reason: null }],
          })}\n\n`,
        )
        res.write(
          `data: ${JSON.stringify({
            id: 'chatcmpl_sf_1',
            object: 'chat.completion.chunk',
            created: 1700000000,
            model: env.body.model,
            choices: [{ index: 0, delta: {}, finish_reason: 'stop' }],
            usage: { prompt_tokens: 10, completion_tokens: 2, total_tokens: 12 },
          })}\n\n`,
        )
        res.write('data: [DONE]\n\n')
        res.write(
          `event: kin_provider_result\ndata: ${JSON.stringify({
            conversation_id: 'cs_sf_chat',
            visible_output: true,
            provider_complete: true,
            finish_reason: 'stop',
            usage: { input_tokens: 10, output_tokens: 2 },
          })}\n\n`,
        )
        res.end()
        return
      }
      if (wireProto === 'openai-responses') {
        const respObj = {
          id: 'resp_sf_1',
          object: 'response',
          status: 'completed',
          model: env.body.model,
          output: [
            {
              id: 'msg_out_1',
              type: 'message',
              role: 'assistant',
              status: 'completed',
              content: [{ type: 'output_text', text: 'ok', annotations: [] }],
            },
          ],
          usage: { input_tokens: 10, output_tokens: 2, total_tokens: 12 },
        }
        res.write(
          `event: response.created\ndata: ${JSON.stringify({ type: 'response.created', response: { ...respObj, status: 'in_progress', output: [] } })}\n\n`,
        )
        res.write(
          `event: response.output_text.delta\ndata: ${JSON.stringify({ type: 'response.output_text.delta', item_id: 'msg_out_1', output_index: 0, content_index: 0, delta: 'ok' })}\n\n`,
        )
        res.write(
          `event: response.completed\ndata: ${JSON.stringify({ type: 'response.completed', response: respObj })}\n\n`,
        )
        res.write(
          `event: kin_provider_result\ndata: ${JSON.stringify({
            response_id: 'resp_sf_1',
            conversation_id: 'cs_sf_resp',
            visible_output: true,
            provider_complete: true,
            finish_reason: 'stop',
            usage: { input_tokens: 10, output_tokens: 2 },
          })}\n\n`,
        )
        res.end()
        return
      }
      res.writeHead(400)
      res.end()
    })
  })

  await new Promise((resolve) => server.listen(sockPath, resolve))
  t.after(() => server.close())

  const realClient = createDirectCragClient({
    callHost: async () => {
      throw new Error('resolveTarget overridden below')
    },
  })
  const directClient = {
    ...realClient,
    async resolveTarget({ id }) {
      return {
        kind: 'session',
        socketPath: sockPath,
        token,
        envId: id,
        accountRoute: false,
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
      }
    },
  }

  const envs = [
    {
      id: 'env-stream-false',
      name: 'Stream False Env',
      proxy_id: 'px-1',
      auth_state: 'authorized',
      auth_method: 'oauth',
      models_discovered: true,
      models: ['gemini-4-carbon', 'gemini-4-carbon-high'],
      crag_license: { valid: true },
    },
  ]

  const scheduler = createGeminiScheduler({
    schedulerRuntime: makeRecordingRuntime(),
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return { id: payload.id, proxy_id: 'px-1', auth_method: 'oauth' }
      throw new Error(`unexpected host op: ${op}`)
    },
    callHostStream: async () => {
      throw new Error('must route via directClient')
    },
    resolveProxy: () => 'socks5h://127.0.0.1:1080',
    directClient,
  })

  const handler = createGeminiPublicHandler({
    json: (res, status, payload) => {
      res.writeHead(status, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify(payload))
    },
    readBody: async (req) => req.body,
    scheduler,
  })

  // 1. /v1/messages + stream: false
  const msgRes = makeRes()
  await handler(
    makeReq('/v1/messages', {
      model: 'gemini-4-carbon',
      max_tokens: 16,
      stream: false,
      messages: [{ role: 'user', content: 'say ok' }],
    }),
    msgRes,
  )
  assert.equal(msgRes.statusCode, 200)
  const msgBody = msgRes.jsonBody()
  assert.equal(msgBody.type, 'message')
  assert.equal(msgBody.content.map((b) => b.text || '').join(''), 'ok')

  // 2. /v1/chat/completions + stream: false
  const chatRes = makeRes()
  await handler(
    makeReq('/v1/chat/completions', {
      model: 'gemini-4-carbon',
      max_tokens: 16,
      stream: false,
      messages: [{ role: 'user', content: 'say ok' }],
    }),
    chatRes,
  )
  assert.equal(chatRes.statusCode, 200)
  const chatBody = chatRes.jsonBody()
  assert.equal(chatBody.object, 'chat.completion')
  assert.equal(chatBody.choices[0].message.content, 'ok')

  // 3. /v1/responses + stream: false
  const respRes = makeRes()
  await handler(
    makeReq('/v1/responses', {
      model: 'gemini-4-carbon',
      max_output_tokens: 16,
      stream: false,
      input: 'say ok',
    }),
    respRes,
  )
  assert.equal(respRes.statusCode, 200)
  const respBody = respRes.jsonBody()
  assert.equal(respBody.object, 'response')
  assert.equal(respBody.output[0].content[0].text, 'ok')

  assert.equal(receivedEnvelopes.length, 3)
  for (const item of receivedEnvelopes) {
    assert.equal(item.env.stream, true)
    assert.equal(item.env.body.stream, true)
  }
})
