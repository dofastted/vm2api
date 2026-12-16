import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import { Readable } from 'node:stream'
import { MultiTierCacheClient } from '../legacy/node/src/lib/cache/cache-client.mjs'
import { createGeminiPublicHandler } from '../legacy/node/src/lib/gemini/routes.mjs'
import { createGeminiScheduler } from '../legacy/node/src/lib/gemini/scheduler.mjs'
import { NATIVE_TUI_CAPABILITIES } from '../legacy/node/src/lib/protocol/gemini-convert.mjs'

const samples = Number(process.argv[2] ?? 100)
if (!Number.isInteger(samples) || samples < 10 || samples > 100_000) {
  throw new Error('Usage: node scripts/bench-gemini-turns.mjs [samples per size: 10..100000]')
}
const warmup = 30
const model = 'gemini-4-neon'
const environment = {
  id: 'synthetic-env',
  proxy_id: 'synthetic-proxy',
  auth_state: 'authorized',
  auth_method: 'oauth',
  models_discovered: true,
  models: [model],
  capabilities: [...NATIVE_TUI_CAPABILITIES],
}

function percentiles(values) {
  values.sort((left, right) => left - right)
  const quantile = (fraction) => Number(values[Math.ceil(values.length * fraction) - 1].toFixed(3))
  return { p50: quantile(0.5), p95: quantile(0.95), p99: quantile(0.99) }
}

async function benchmark(turnStateClient, bytes) {
  const leases = new Set()
  let acquired = 0
  let released = 0
  let forwarded = 0
  let dispatchedAt
  const scheduler = createGeminiScheduler({
    turnStateClient,
    directClient: null,
    listCacheTtlMs: 2000,
    schedulerRuntime: {
      lastSnapshot: { nodes: [{ node_key: `gemini_env:${environment.id}` }] },
      async acquireNode(params) {
        const leaseId = `mock-${++acquired}`
        leases.add(leaseId)
        return { lease_id: leaseId, selected_node: { node_id: environment.id }, resolved_pool_id: params.originPoolId }
      },
      async commitLease() {},
      async releaseLease(leaseId) {
        assert.ok(leases.delete(leaseId))
        released += 1
      },
    },
    callHost: async (operation) => {
      assert.equal(operation, 'list')
      return { payload_state: 'installed', environments: [environment] }
    },
    callHostStream: async (operation) => {
      assert.equal(operation, 'infer')
      forwarded += 1
      dispatchedAt = performance.now()
      const frame =
        'data: {"candidates":[{"content":{"role":"model","parts":[{"text":"mock-ok"}]},"finishReason":"STOP"}]}\n\n'
      return Object.assign(Readable.from([frame]), {
        statusCode: 200,
        headers: { 'content-type': 'text/event-stream' },
      })
    },
  })
  const handler = createGeminiPublicHandler({
    scheduler,
    readBody: async (request) => request.body,
    json: (_response, status) => assert.fail(`Expected SSE, got JSON status ${status}`),
  })
  const dispatch = []
  const firstContent = []
  const total = []
  const template = 'sample plain text. '.repeat(Math.ceil(bytes / 19))
  for (let index = 0; index < warmup + samples; index++) {
    const text = `${index} ${template}`.slice(0, bytes)
    const request = Object.assign(new EventEmitter(), {
      method: 'POST',
      url: `/v1beta/models/${model}:streamGenerateContent`,
      headers: {},
      body: { contents: [{ role: 'user', parts: [{ text }] }] },
      apiKeyKind: 'managed',
      apiKeyRecord: { id: 'mock-key', group_type: 'gemini' },
    })
    let firstAt
    const response = Object.assign(new EventEmitter(), {
      statusCode: 200,
      writableEnded: false,
      setHeader() {},
      writeHead(status) {
        this.statusCode = status
      },
      write(chunk) {
        if (String(chunk).includes('mock-ok')) firstAt ??= performance.now()
        return true
      },
      end(chunk) {
        if (chunk) this.write(chunk)
        this.writableEnded = true
        this.emit('finish')
        this.emit('close')
      },
    })
    const startedAt = performance.now()
    await handler(request, response)
    const endedAt = performance.now()
    assert.equal(response.statusCode, 200)
    assert.ok(response.writableEnded && firstAt >= dispatchedAt && dispatchedAt >= startedAt)
    assert.equal(leases.size, 0)
    assert.equal(scheduler.inflightOf(environment.id), 0)
    if (index < warmup) continue
    dispatch.push(dispatchedAt - startedAt)
    firstContent.push(firstAt - startedAt)
    total.push(endedAt - startedAt)
  }
  assert.equal(forwarded, warmup + samples)
  assert.equal(acquired, forwarded)
  assert.equal(released, acquired)
  console.log(
    JSON.stringify({
      mode: turnStateClient ? 'redis' : 'local',
      bytes,
      samples,
      warmup,
      acquired,
      released,
      dispatchMs: percentiles(dispatch),
      firstContentMs: percentiles(firstContent),
      totalMs: percentiles(total),
    }),
  )
}

const url = process.env.VM2API_TEST_REDIS_STATE_URL
const state = url
  ? new MultiTierCacheClient({
      redisConfig: { url, keyPrefix: `bench-turn:${crypto.randomUUID()}:` },
      enablePubSub: false,
    })
  : null
try {
  if (state) {
    await state.connect()
    assert.ok(state.hasRedis, 'Isolated Redis is unavailable')
  }
  for (const bytes of [1024, 65536]) await benchmark(state, bytes)
} finally {
  await state?.close()
}
