import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  ApiScheduler,
  buildApiEndpointTelemetryUpdate,
  evaluateEndpointKeyHealth,
  stripPrefix,
  resolveUpstreamPool,
  modelIdsForEndpoint,
} from '../../src/lib/pool/api-scheduler.mjs'
import { fetchUpstreamModels } from '../../src/lib/admin/api-endpoints.mjs'
import { runAnthropicConsole } from '../../src/lib/admin/anthropic-console.mjs'
import { forwardDirectHttp, forwardPanelApi, readApiJson } from '../../src/lib/transport/api-kernel-client.mjs'
import { runApiInference } from '../../src/lib/pool/api-protocol.mjs'
import { createSchedulerRuntime, formatNodeKey } from '../../src/lib/scheduler/scheduler-runtime.mjs'

const __dirname = path.dirname(fileURLToPath(import.meta.url))
const REPO_ROOT = path.resolve(__dirname, '../..')

const ep = (over = {}) => ({
  id: 'ep1',
  name: 'one',
  disabled: false,
  prefix: 'team',
  priority: 0,
  disable_cooling: false,
  models: [
    { name: 'claude-sonnet-4-6', alias: 'sonnet' },
    { name: 'claude-opus-4-6', alias: 'opus' },
    { name: 'upstream-a', alias: 'pool' },
    { name: 'upstream-b', alias: 'pool' },
  ],
  api_key_entries: [
    { id: 'k1', api_key: 'aaaa', disabled: false },
    { id: 'k2', api_key: 'bbbb', disabled: false },
  ],
  ...over,
})

test('prefix strip and catalog ids', () => {
  assert.equal(stripPrefix('team/sonnet', 'team'), 'sonnet')
  const ids = modelIdsForEndpoint(ep())
  assert.ok(ids.includes('sonnet'))
  assert.ok(ids.includes('team/sonnet'))
})

test('same alias builds upstream name pool', () => {
  assert.deepEqual(resolveUpstreamPool(ep(), 'pool'), ['upstream-a', 'upstream-b'])
  assert.deepEqual(resolveUpstreamPool(ep(), 'team/pool'), ['upstream-a', 'upstream-b'])
})

test('acquire delegates endpoint selection to Rust scheduler runtime across matching endpoints', async () => {
  let cursor = 0
  let leaseSeq = 0
  const fakeRuntime = {
    async acquireNode(params) {
      const candidates = params.allowedNodeKeys || [
        formatNodeKey('api_endpoint', 'a'),
        formatNodeKey('api_endpoint', 'b'),
      ]
      const chosen = candidates[cursor++ % candidates.length]
      const nodeId = chosen.split(':').slice(1).join(':')
      return {
        lease_id: `lease-${++leaseSeq}`,
        lease_ttl_ms: 30_000,
        resolved_pool_id: params.originPoolId,
        selected_node: { node_type: 'api_endpoint', node_id: nodeId, node_key: chosen },
      }
    },
    async releaseLease() {},
  }
  const s = new ApiScheduler({ schedulerRuntime: fakeRuntime })
  const a = ep({
    id: 'a',
    prefix: '',
    models: [{ name: 'u1', alias: 'm' }],
    api_key_entries: [{ id: 'a1', api_key: '1', disabled: false }],
  })
  const b = ep({
    id: 'b',
    prefix: '',
    models: [{ name: 'u2', alias: 'm' }],
    api_key_entries: [{ id: 'b1', api_key: '2', disabled: false }],
  })
  s.reload([a, b])
  const first = await s.acquire('m', { requestId: 'req-rr-1' })
  const second = await s.acquire('m', { requestId: 'req-rr-2' })
  assert.equal(first.ok, true)
  assert.equal(second.ok, true)
  assert.notEqual(first.endpoint.id, second.endpoint.id)
})

test('catalog is unique aliases', () => {
  const s = new ApiScheduler()
  s.reload([ep({ prefix: '' }), ep({ id: 'ep2', prefix: '', name: 'two' })])
  const cat = s.catalog()
  const ids = cat.data.map((x) => x.id)
  assert.equal(ids.filter((id) => id === 'sonnet').length, 1)
})

test('catalog filters by protocol group_type', () => {
  const s = new ApiScheduler()
  const anthropicEp = ep({
    id: 'anthropic-ep',
    protocol: 'anthropic',
    prefix: '',
    models: [{ name: 'claude-sonnet-4-5', alias: 'claude-sonnet-4-5' }],
  })
  const openaiEp = ep({
    id: 'openai-ep',
    protocol: 'openai',
    prefix: '',
    models: [{ name: 'gpt-4o', alias: 'gpt-4o' }],
  })
  s.reload([anthropicEp, openaiEp])

  const all = s.catalog({ groupType: 'all' }).data.map((m) => m.id)
  assert.deepEqual(all.sort(), ['claude-sonnet-4-5', 'gpt-4o'])

  const anthropicOnly = s.catalog({ groupType: 'anthropic' }).data.map((m) => m.id)
  assert.deepEqual(anthropicOnly, ['claude-sonnet-4-5'])

  const openaiOnly = s.catalog({ groupType: 'openai' }).data.map((m) => m.id)
  assert.deepEqual(openaiOnly, ['gpt-4o'])
})

test('pick filters endpoints by protocol group_type', () => {
  const s = new ApiScheduler()
  const anthropicEp = ep({
    id: 'anthropic-ep',
    protocol: 'anthropic',
    prefix: '',
    models: [{ name: 'shared-model', alias: 'shared-model' }],
    api_key_entries: [{ id: 'k-ant', api_key: 'sk-ant', disabled: false }],
  })
  const openaiEp = ep({
    id: 'openai-ep',
    protocol: 'openai',
    prefix: '',
    models: [{ name: 'shared-model', alias: 'shared-model' }],
    api_key_entries: [{ id: 'k-oai', api_key: 'sk-oai', disabled: false }],
  })
  s.reload([anthropicEp, openaiEp])

  const pickAnthropic = s.pick('shared-model', Date.now(), { groupType: 'anthropic' })
  assert.equal(pickAnthropic.ok, true)
  assert.equal(pickAnthropic.endpoint.id, 'anthropic-ep')

  const pickOpenai = s.pick('shared-model', Date.now(), { groupType: 'openai' })
  assert.equal(pickOpenai.ok, true)
  assert.equal(pickOpenai.endpoint.id, 'openai-ep')

  const failUnknown = s.pick('nonexistent', Date.now(), { groupType: 'anthropic' })
  assert.equal(failUnknown.ok, false)
})

test('official endpoint catalog includes protocol models even with single or empty models list', () => {
  const s = new ApiScheduler()
  const epClaude = ep({
    id: 'ep-claude',
    kind: 'claude',
    protocol: 'anthropic',
    base_url: 'https://api.anthropic.com',
    prefix: '',
    models: [{ name: 'claude-sonnet-4-5', alias: 'claude-sonnet-4-5' }],
    api_key_entries: [{ id: 'k1', api_key: 'sk-ant-test', disabled: false }],
  })
  s.reload([epClaude])

  const cat = s.catalog({ groupType: 'anthropic' })
  const ids = cat.data.map((m) => m.id)
  assert.ok(ids.length > 5, 'should return full official catalog, got: ' + ids.length)
  assert.ok(ids.includes('claude-sonnet-4-5'), 'should include claude-sonnet-4-5')
  assert.ok(
    ids.some((id) => id.includes('haiku')),
    'should include haiku models',
  )
  assert.ok(
    ids.some((id) => id.includes('opus')),
    'should include opus models',
  )

  const picked = s.pick('claude-sonnet-4-6')
  assert.equal(picked.ok, true)
  assert.equal(picked.endpoint.id, 'ep-claude')
  assert.equal(picked.upstream_model, 'claude-sonnet-4-6')
})

test('L2-13: ApiScheduler rotates sub-keys, pushes key-health telemetry, closes runApiInference.pick fallback, and leaves zero .pick() inference calls', async () => {
  const telemetryBatches = []
  let leaseSeq = 0
  const fakeRuntime = {
    async acquireNode(params) {
      return {
        lease_id: `lease-${++leaseSeq}`,
        lease_ttl_ms: 30_000,
        resolved_pool_id: params.originPoolId,
        selected_node: { node_type: 'api_endpoint', node_id: 'ep-rot', node_key: 'api_endpoint:ep-rot' },
      }
    },
    async releaseLease() {},
    enqueueTelemetry(updates) {
      telemetryBatches.push(updates)
    },
  }

  const s = new ApiScheduler({ schedulerRuntime: fakeRuntime })
  const now = Date.now()
  const epRot = ep({
    id: 'ep-rot',
    prefix: '',
    models: [{ name: 'claude-sonnet-4-6', alias: 'claude-sonnet-4-6' }],
    api_key_entries: [
      { id: 'k1', api_key: 'sk-1', disabled: false },
      { id: 'k2', api_key: 'sk-2', disabled: false },
      { id: 'k3-cooled', api_key: 'sk-3', disabled: false, cooldown_until: new Date(now + 60_000).toISOString() },
    ],
  })
  s.reload([epRot, ep({ id: 'ep-dead', prefix: '' })])

  // 1. Multi-sub-key rotation skips cooled k3 and cycles k1 -> k2 -> k1 while surviving reload().
  const a1 = await s.acquire('claude-sonnet-4-6', { now })
  const a2 = await s.acquire('claude-sonnet-4-6', { now })
  s.reload([epRot]) // ep-dead cursor pruned if any; ep-rot cursor preserved
  const a3 = await s.acquire('claude-sonnet-4-6', { now })
  assert.equal(a1.key.id, 'k1')
  assert.equal(a2.key.id, 'k2')
  assert.equal(a3.key.id, 'k1')

  // 2. When all enabled sub-keys enter cooldown, notifyEndpointHealth pushes schedulable=false + temp_unschedulable_until_ms.
  const untilIso = new Date(now + 45_000).toISOString()
  const allCooled = ep({
    id: 'ep-rot',
    prefix: '',
    models: [{ name: 'claude-sonnet-4-6', alias: 'claude-sonnet-4-6' }],
    api_key_entries: [
      { id: 'k1', api_key: 'sk-1', disabled: false, cooldown_until: untilIso },
      { id: 'k2', api_key: 'sk-2', disabled: false, cooldown_until: new Date(now + 20_000).toISOString() },
    ],
  })
  s.reload([allCooled])
  const health = evaluateEndpointKeyHealth(allCooled, now)
  assert.equal(health.enabledCount, 2)
  assert.equal(health.readyCount, 0)
  assert.equal(health.earliestCooldownUntilMs, now + 20_000)

  const pushed = s.notifyEndpointHealth('ep-rot', now)
  assert.deepEqual(telemetryBatches.at(-1), [pushed])
  assert.equal(pushed.node_key, 'api_endpoint:ep-rot')
  assert.equal(pushed.schedulable, false)
  assert.equal(pushed.unschedulable_reason, 'no_ready_api_key')
  assert.equal(pushed.temp_unschedulable_until_ms, now + 20_000)
  assert.equal(pushed.temp_unschedulable_reason, 'all_api_keys_cooling')

  const healthyUpd = buildApiEndpointTelemetryUpdate(epRot, now)
  assert.equal(healthyUpd.schedulable, true)
  assert.equal(healthyUpd.temp_unschedulable_until_ms, 0)
  assert.equal(healthyUpd.temp_unschedulable_reason, null)

  // 3. runApiInference without pre-selected Rust `picked` fails closed 503 scheduler_unavailable and never calls scheduler.pick.
  let pickCalled = false
  const failClosed = await runApiInference({
    convertedBody: { model: 'claude-sonnet-4-6', messages: [{ role: 'user', content: 'hi' }] },
    scheduler: {
      pick() {
        pickCalled = true
        return { ok: true }
      },
    },
  })
  assert.equal(pickCalled, false)
  assert.equal(failClosed.ok, false)
  assert.equal(failClosed.status, 503)
  assert.equal(failClosed.body?.error?.code, 'scheduler_unavailable')

  // 4. Static hygiene check: zero .pick( calls on scheduler/apiScheduler in data-plane/server files.
  for (const rel of ['src/lib/pool/api-protocol.mjs', 'src/lib/protocol/handle-protocol.mjs', 'src/server.mjs']) {
    const src = fs.readFileSync(path.join(REPO_ROOT, rel), 'utf8')
    assert.equal(
      /\b(?:apiScheduler|scheduler)\??\.pick\b/.test(src),
      false,
      `${rel} must not contain any apiScheduler.pick / scheduler.pick reference`,
    )
  }
  const consoleSrc = fs.readFileSync(path.join(REPO_ROOT, 'src/lib/admin/anthropic-console.mjs'), 'utf8')
  assert.equal(/\bscheduler\.pick\(/.test(consoleSrc), true, 'anthropic-console retains synchronous debug lookup')
})

test('SchedulerRuntime.buildConfigSnapshot compiles non-empty geminiEnvs and apiEndpoints with protocol and supported_models', () => {
  const runtime = createSchedulerRuntime({
    getDb: () => null,
    getVms: () => [],
    geminiScheduler: {
      listEnvironments: () => [{ id: 'gem-env-1', enabled: true, max_concurrency: 4 }],
    },
    apiEndpointStore: {
      listRaw: () => [
        {
          id: 'ep-gem',
          kind: 'custom',
          protocol: 'gemini',
          prefix: 'g',
          disabled: false,
          models: [{ name: 'gemini-2.5-pro', alias: 'g25p' }],
        },
        {
          id: 'ep-anth-official',
          kind: 'claude',
          protocol: 'anthropic',
          disabled: false,
          models: [],
        },
      ],
    },
    client: {},
  })

  const snapshot = runtime.buildConfigSnapshot({ configVersion: 1, dbPools: [] })
  const byKey = new Map(snapshot.nodes.map((n) => [n.node_key, n]))
  assert.deepEqual(byKey.get('gemini_env:gem-env-1')?.supported_models, [])
  assert.equal(byKey.get('gemini_env:gem-env-1')?.protocol, 'google')
  assert.equal(byKey.get('api_endpoint:ep-gem')?.protocol, 'google')
  assert.deepEqual(byKey.get('api_endpoint:ep-gem')?.supported_models, [
    'g25p',
    'g/g25p',
    'gemini-2.5-pro',
    'g/gemini-2.5-pro',
  ])
  assert.equal(byKey.get('api_endpoint:ep-anth-official')?.protocol, 'anthropic')
  assert.deepEqual(byKey.get('api_endpoint:ep-anth-official')?.supported_models, [])
})

test('embedded skipApiKernelBoot: fetchUpstreamModels and runAnthropicConsole use native HTTP without api-kernel.sock', async (t) => {
  const seen = []
  const srv = http.createServer((req, res) => {
    const chunks = []
    req.on('data', (c) => chunks.push(c))
    req.on('end', () => {
      seen.push({ method: req.method, url: req.url, auth: req.headers['x-api-key'] || req.headers.authorization || '' })
      if (req.method === 'GET' && req.url === '/v1/models') {
        res.writeHead(200, { 'content-type': 'application/json' })
        return res.end(JSON.stringify({ data: [{ id: 'claude-sonnet-4-5' }] }))
      }
      if (req.method === 'POST' && req.url?.startsWith('/v1/messages')) {
        res.writeHead(200, { 'content-type': 'application/json' })
        return res.end(JSON.stringify({ content: [{ type: 'text', text: 'direct-ok' }] }))
      }
      res.writeHead(404, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ error: { message: 'not_found' } }))
    })
  })
  await new Promise((resolve) => srv.listen(0, '127.0.0.1', resolve))
  const { port } = srv.address()
  const baseUrl = `http://127.0.0.1:${port}/v1`
  const saved = {
    KIN_GATEWAY_EMBEDDED: process.env.KIN_GATEWAY_EMBEDDED,
    KIN_RUST_DATAPLANE_MODE: process.env.KIN_RUST_DATAPLANE_MODE,
    KIN_API_KERNEL_SOCK: process.env.KIN_API_KERNEL_SOCK,
  }
  t.after(async () => {
    for (const [k, v] of Object.entries(saved)) {
      if (v === undefined) delete process.env[k]
      else process.env[k] = v
    }
    await new Promise((resolve) => srv.close(resolve))
  })
  process.env.KIN_GATEWAY_EMBEDDED = '1'
  process.env.KIN_RUST_DATAPLANE_MODE = 'all'
  process.env.KIN_API_KERNEL_SOCK = path.join(os.tmpdir(), 'definitely-missing-api-kernel.sock')

  const fetched = await fetchUpstreamModels({
    kind: 'custom',
    protocol: 'anthropic',
    base_url: baseUrl,
    api_key: 'sk-ant-direct-test',
  })
  assert.deepEqual(
    fetched.models.map((m) => m.name),
    ['claude-sonnet-4-5'],
  )

  const consoleRes = await runAnthropicConsole({
    input: {
      kind: 'custom',
      protocol: 'anthropic',
      base_url: baseUrl,
      api_key: 'sk-ant-direct-test',
      model: 'claude-sonnet-4-5',
      message: 'ping',
    },
  })
  assert.equal(consoleRes.ok, true)
  assert.equal(consoleRes.text, 'direct-ok')
  assert.equal(seen.length, 2)
})

test('forwardPanelApi keeps the api-kernel socket path unless Rust owns the api platform', async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-akc-'))
  const sock = path.join(dir, 'api-kernel.sock')
  const seen = []
  const kernel = http.createServer((req, res) => {
    const chunks = []
    req.on('data', (c) => chunks.push(c))
    req.on('end', () => {
      seen.push(JSON.parse(Buffer.concat(chunks).toString()))
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end('{}')
    })
  })
  await new Promise((resolve) => kernel.listen(sock, resolve))
  const savedSock = process.env.KIN_API_KERNEL_SOCK
  process.env.KIN_API_KERNEL_SOCK = sock
  t.after(async () => {
    if (savedSock === undefined) delete process.env.KIN_API_KERNEL_SOCK
    else process.env.KIN_API_KERNEL_SOCK = savedSock
    await new Promise((resolve) => kernel.close(resolve))
    fs.rmSync(dir, { recursive: true, force: true })
  })

  const legacyEnvs = [
    {},
    { KIN_GATEWAY_EMBEDDED: '1', KIN_RUST_DATAPLANE_PLATFORMS: 'api', KIN_FORCE_API_KERNEL: '1' },
    { KIN_GATEWAY_EMBEDDED: '1', KIN_RUST_DATAPLANE_PLATFORMS: 'anthropic' },
  ]
  for (const env of legacyEnvs) {
    const stream = await forwardPanelApi({ env, cfg: {}, method: 'GET', url: 'http://upstream.invalid/v1/models' })
    await readApiJson(stream)
  }
  assert.equal(seen.length, legacyEnvs.length, 'every legacy-mode call must reach the api-kernel socket')
  assert.ok(seen.every((envelope) => envelope.url === 'http://upstream.invalid/v1/models'))
})

test('forwardDirectHttp stops and aborts an upstream response once it exceeds the body limit', async () => {
  const chunk = Buffer.alloc(1024 * 1024)
  let yielded = 0
  let requestSignal
  const response = {
    status: 200,
    headers: { get: () => null },
    body: {
      async *[Symbol.asyncIterator]() {
        for (let i = 0; i < 100; i += 1) {
          yielded += 1
          yield chunk
        }
      },
    },
    arrayBuffer() {
      throw new Error('response should be consumed as a bounded stream')
    },
  }

  await assert.rejects(
    forwardDirectHttp({
      url: 'https://upstream.invalid/large',
      fetchImpl: async (_url, init) => {
        requestSignal = init.signal
        return response
      },
    }),
    { code: 'api_body_too_large' },
  )
  assert.equal(requestSignal.aborted, true)
  assert.equal(yielded, 65, 'stop after the first chunk that exceeds 64 MiB')
})

test('forwardDirectHttp rejects a declared oversize content-length before reading any body bytes', async () => {
  let requestSignal
  let read = 0
  const response = {
    status: 200,
    headers: { get: (name) => (String(name).toLowerCase() === 'content-length' ? String(64 * 1024 * 1024 + 1) : null) },
    body: {
      async *[Symbol.asyncIterator]() {
        read += 1
        yield Buffer.alloc(16)
      },
    },
  }

  await assert.rejects(
    forwardDirectHttp({
      url: 'https://upstream.invalid/declared-large',
      fetchImpl: async (_url, init) => {
        requestSignal = init.signal
        return response
      },
    }),
    { code: 'api_body_too_large' },
  )
  assert.equal(read, 0, 'no body bytes are read when the declared length is already over the limit')
  assert.equal(requestSignal.aborted, true)
})
