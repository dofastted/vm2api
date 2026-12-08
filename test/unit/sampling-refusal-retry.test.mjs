import test, { after } from 'node:test'
import assert from 'node:assert/strict'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { classifyUpstreamResult, repairAnthropicRequest } from '../../src/lib/pool/upstream-error-policy.mjs'
import { prepareOutboundEnvelope } from '../../src/lib/protocol/outbound-attempt.mjs'
import { officialMessagesBody } from '../../src/lib/protocol/anthropic-messages.mjs'
import * as convert from '../../src/lib/protocol/convert.mjs'
import { prepareCliNodeRequest } from '../../src/lib/protocol/kernel-request.mjs'
import { reasoningEffortOf } from '../../src/lib/protocol/log-fields.mjs'
import { runApiInference } from '../../src/lib/pool/api-protocol.mjs'
import { finalizeWorkerPayload } from '../../src/lib/transport/go-worker-client.mjs'

const databaseFixture = await openTestDatabase({ global: true })
after(() => databaseFixture.close())

const SAMPLING_REFUSALS = [
  'temperature may only be set to 1 when thinking is enabled.',
  '`temperature` is not supported for this model',
  'top_p is deprecated for this model',
  'This model does not support top_k sampling',
]

const samplingPolicy = { action: 'repair-and-retry', reason: 'sampling_repairable' }

const canonicalBody = () => ({
  model: 'claude-opus-5-5',
  max_tokens: 1024,
  thinking: { type: 'adaptive' },
  temperature: 0.7,
  top_p: 0.9,
  top_k: 40,
  messages: [{ role: 'user', content: 'hi' }],
})

test('an upstream refusing the sampling fields asks for a repair retry', () => {
  for (const message of SAMPLING_REFUSALS) {
    const policy = classifyUpstreamResult({ status: 400, body: { error: { message } } }, {})
    assert.equal(policy.action, 'repair-and-retry', message)
    assert.equal(policy.reason, 'sampling_repairable', message)
  }
})

test('a thinking refusal still classifies as thinking, not sampling', () => {
  const policy = classifyUpstreamResult(
    { status: 400, body: { error: { message: 'adaptive thinking is not supported' } } },
    {},
  )
  assert.equal(policy.reason, 'thinking_repairable')
})

test('an already repaired attempt does not loop on the same refusal', () => {
  const policy = classifyUpstreamResult(
    { status: 400, body: { error: { message: SAMPLING_REFUSALS[0] } } },
    { repaired: true },
  )
  assert.equal(policy.action, 'stop')
  assert.equal(policy.reason, 'invalid_request')
})

test('the sampling repair leaves the body alone, thinking included', () => {
  const body = canonicalBody()
  const out = repairAnthropicRequest(body, samplingPolicy)
  // Stripping here would only be refilled by the assembly, and falling through
  // to the default repair would drop thinking with it.
  assert.deepEqual(out.thinking, { type: 'adaptive' })
  assert.equal(out.temperature, 0.7)
})

test('the HTTP outbound path sends no sampling on a drop retry', () => {
  const pinned = prepareOutboundEnvelope({
    canonicalBody: canonicalBody(),
    inbound: canonicalBody(),
    identity: {},
    unofficial: true,
    stream: false,
  }).body
  assert.equal(pinned.temperature, 1)

  const dropped = prepareOutboundEnvelope({
    canonicalBody: canonicalBody(),
    inbound: canonicalBody(),
    identity: {},
    unofficial: true,
    stream: false,
    dropSampling: true,
  }).body
  assert.equal(Object.hasOwn(dropped, 'temperature'), false)
  assert.equal(Object.hasOwn(dropped, 'top_p'), false)
  assert.equal(Object.hasOwn(dropped, 'top_k'), false)
  assert.equal(dropped.thinking?.type, 'adaptive')
})

test('the CRAG print path sends no sampling on a drop retry', () => {
  const exec = {
    homeDir: '',
    vm: { claude: { mode: 'setup-token' } },
    workerStatus: { runtime_variant: 'crag-v2', capabilities: ['generation_controls_v3'] },
  }
  const payload = (dropSampling) =>
    finalizeWorkerPayload({
      body: canonicalBody(),
      reqHeaders: {},
      exec,
      identity: null,
      routing: {},
      cliHop: true,
      cragPrint: true,
      dropSampling,
    }).body

  const pinned = payload(false)
  assert.equal(pinned.temperature, 1)
  assert.equal(Object.hasOwn(pinned, 'top_p'), false)

  const dropped = payload(true)
  assert.equal(Object.hasOwn(dropped, 'temperature'), false)
  assert.equal(Object.hasOwn(dropped, 'top_p'), false)
  assert.equal(Object.hasOwn(dropped, 'top_k'), false)
  // Dropping sampling must not disturb thinking; the display is the routing default.
  assert.equal(dropped.thinking?.type, 'adaptive')
})

test('the cli-node wrap path aligns sampling with thinking and honours dropSampling retries', () => {
  const exec = {
    homeDir: '',
    vm: { claude: { mode: 'setup-token' } },
    workerStatus: { runtime_variant: 'cli-node' },
  }
  const buildWrap = (body, { dropSampling = false, repaired = false } = {}) =>
    finalizeWorkerPayload({
      body,
      reqHeaders: {},
      exec,
      identity: null,
      routing: {},
      cliHop: true,
      cragPrint: false,
      dropSampling,
      repaired,
    }).body

  // Omitted thinking on Sonnet 4.6 gets filled to adaptive and pins temperature=1
  const filled = buildWrap({
    model: 'claude-sonnet-4-6',
    max_tokens: 1024,
    temperature: 0.7,
    top_p: 0.9,
    top_k: 40,
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.equal(filled.thinking?.type, 'adaptive')
  assert.equal(filled.temperature, 1)
  assert.equal(Object.hasOwn(filled, 'top_p'), false)
  assert.equal(Object.hasOwn(filled, 'top_k'), false)

  // A repaired hop gets no injected thinking: effort is lifted, the caller's sampling stays
  const repairedEffort = buildWrap(
    {
      model: 'claude-sonnet-4-6',
      max_tokens: 1024,
      effort: 'high',
      temperature: 0.7,
      top_p: 0.9,
      messages: [{ role: 'user', content: 'hi' }],
    },
    { repaired: true },
  )
  assert.deepEqual(repairedEffort.output_config, { effort: 'high' })
  assert.equal(Object.hasOwn(repairedEffort, 'effort'), false)
  assert.equal(Object.hasOwn(repairedEffort, 'thinking'), false)
  assert.equal(repairedEffort.temperature, 0.7)
  assert.equal(repairedEffort.top_p, 0.9)

  // dropSampling retry strips all sampling fields on cli-node
  const dropped = buildWrap(canonicalBody(), { dropSampling: true })
  assert.equal(Object.hasOwn(dropped, 'temperature'), false)
  assert.equal(Object.hasOwn(dropped, 'top_p'), false)
  assert.equal(Object.hasOwn(dropped, 'top_k'), false)
  assert.equal(dropped.thinking?.type, 'adaptive')
})

test('top-level effort lifts to output_config.effort and API Anthropic path aligns sampling', async () => {
  const liftedOfficial = officialMessagesBody({
    model: 'claude-sonnet-4-6',
    effort: 'medium',
    temperature: 0.7,
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.deepEqual(liftedOfficial.output_config, { effort: 'medium' })
  assert.equal(Object.hasOwn(liftedOfficial, 'effort'), false)

  const keepExplicit = prepareCliNodeRequest({
    model: 'claude-sonnet-4-6',
    effort: 'low',
    output_config: { effort: 'high' },
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.deepEqual(keepExplicit.output_config, { effort: 'high' })
  assert.equal(Object.hasOwn(keepExplicit, 'effort'), false)
  assert.equal(reasoningEffortOf({ model: 'claude-sonnet-4-6', effort: 'high', messages: [] }), 'high')

  // Verify runApiInference aligns sampling on Anthropic endpoints when !passthrough
  const http = await import('node:http')
  const fs = await import('node:fs')
  const os = await import('node:os')
  const path = await import('node:path')
  let capturedBody = null
  const server = http.createServer((req, res) => {
    let raw = ''
    req.on('data', (c) => {
      raw += c
    })
    req.on('end', () => {
      const parsed = JSON.parse(raw)
      capturedBody = JSON.parse(parsed.body)
      res.writeHead(200, { 'content-type': 'text/event-stream', 'x-api-kernel-upstream-status': '200' })
      res.end(
        'event: message_start\ndata: {"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[],"stop_reason":null,"usage":{"input_tokens":5,"output_tokens":1}}}\n\n' +
          'event: content_block_start\ndata: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n' +
          'event: content_block_delta\ndata: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}\n\n' +
          'event: content_block_stop\ndata: {"type":"content_block_stop","index":0}\n\n' +
          'event: message_delta\ndata: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}\n\n' +
          'event: message_stop\ndata: {"type":"message_stop"}\n\n',
      )
    })
  })
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'sampling-api-'))
  fs.mkdirSync(path.join(root, 'run'))
  await new Promise((r) => server.listen(path.join(root, 'run', 'api-kernel.sock'), r))
  try {
    const rawIn = {
      model: 'claude-sonnet-4-6',
      max_tokens: 256,
      effort: 'high',
      thinking: { type: 'adaptive' },
      temperature: 0.7,
      top_p: 0.9,
      messages: [{ role: 'user', content: 'ping' }],
    }
    const res = await runApiInference({
      req: { url: '/v1/messages', headers: {} },
      res: {},
      cfg: { paths: { project: root, data: root } },
      picked: {
        ok: true,
        upstream_model: 'claude-sonnet-4-6',
        endpoint: { id: 'ep1', kind: 'anthropic', protocol: 'anthropic', base_url: 'https://relay.invalid' },
        key: { id: 'k1', api_key: 'sk-ant-test' },
      },
      protocol: 'anthropic.messages',
      inbound: rawIn,
      convertedBody: rawIn,
      clientStream: false,
      deliveryMode: 'verified',
      converters: convert,
      passthrough: false,
    })
    assert.equal(res.ok, true)
    assert.deepEqual(capturedBody.output_config, { effort: 'high' })
    assert.equal(Object.hasOwn(capturedBody, 'effort'), false)
    assert.equal(capturedBody.temperature, 1)
    assert.equal(Object.hasOwn(capturedBody, 'top_p'), false)
  } finally {
    await new Promise((r) => server.close(r))
    fs.rmSync(root, { recursive: true, force: true })
  }
})
