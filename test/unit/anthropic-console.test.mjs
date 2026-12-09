import test from 'node:test'
import assert from 'node:assert/strict'
import { Readable } from 'node:stream'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { ApiEndpointStore, fetchUpstreamModels } from '../../src/lib/admin/api-endpoints.mjs'
import { forwardPanelApi, readApiJson } from '../../src/lib/transport/api-kernel-client.mjs'
import { ApiScheduler } from '../../src/lib/pool/api-scheduler.mjs'
import {
  anthropicConsoleResult,
  anthropicMessagesUrl,
  buildAnthropicConsoleRequest,
  resolveConsoleProxyUrl,
  runAnthropicConsole,
} from '../../src/lib/admin/anthropic-console.mjs'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { authorizePanelRoute, canViewPage } from '../../src/lib/admin/panel-acl.mjs'
import { readBody } from '../../src/lib/http/respond.mjs'

const endpoint = {
  id: 'ep_1',
  name: 'third',
  disabled: false,
  prefix: 'relay',
  priority: 5,
  base_url: 'https://relay.example/v1/',
  kind: 'custom',
  protocol: 'anthropic',
  auth_scheme: 'authorization_bearer',
  headers: { 'anthropic-beta': 'messages-2023-12-15' },
  models: [{ name: 'claude-upstream', alias: 'sonnet' }],
  api_key_entries: [
    { id: 'key_1', api_key: 'sk-upstream-secret', proxy_url: 'socks5://10.0.0.8:1080', disabled: false },
  ],
}

test('OpenAI console uses Responses, bearer auth and returns output text', async () => {
  const result = await runAnthropicConsole({
    input: { protocol: 'openai', api_key: 'sk-openai', model: 'gpt-test', message: 'Hi' },
    forward: async (request) => {
      assert.equal(request.url, 'https://api.openai.com/v1/responses')
      assert.equal(request.headers.authorization, 'Bearer sk-openai')
      assert.equal(request.headers['x-api-key'], undefined)
      assert.equal(request.headers['anthropic-version'], undefined)
      assert.deepEqual(request.body, { model: 'gpt-test', input: 'Hi', stream: false, max_output_tokens: 256 })
      return Object.assign(
        Readable.from([
          Buffer.from(JSON.stringify({ output: [{ content: [{ type: 'output_text', text: 'pong' }] }] })),
        ]),
        { statusCode: 200 },
      )
    },
  })
  assert.equal(result.text, 'pong')
  assert.equal(result.protocol, 'openai')
  assert.equal(result.ok, true)
})

test('stored OpenAI key retains its protocol for testing without exposing its secret', async () => {
  const result = await runAnthropicConsole({
    store: {
      listRaw: () => [
        {
          protocol: 'openai',
          base_url: 'https://relay.example/v1',
          api_key_entries: [{ id: 'ek-openai', api_key: 'sk-stored-openai' }],
        },
      ],
    },
    input: { model: 'gpt-test', message: 'Hi', keys: [{ key_id: 'ek-openai' }] },
    forward: async (request) => {
      assert.equal(request.url, 'https://relay.example/v1/responses')
      assert.equal(request.headers.authorization, 'Bearer sk-stored-openai')
      return Object.assign(Readable.from([Buffer.from('{"output":[]}')]), { statusCode: 200 })
    },
  })
  assert.equal(result.ok, true)
  assert.doesNotMatch(JSON.stringify(result), /sk-stored-openai/)
})

test('saving fetched models merges against current endpoint aliases on the server', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'api-model-merge-'))
  const store = new ApiEndpointStore({ dataDir: dir })
  const endpoint = store.create({ base_url: 'https://relay.example', models: [{ name: 'm1', alias: 'custom-alias' }] })
  const response = {}
  const scheduler = new ApiScheduler()
  const handlePanel = createPanelHandler({
    cfg: { paths: { project: dir } },
    readBody,
    apiEndpointStore: store,
    apiScheduler: scheduler,
    requireAuth(req) {
      req.panelUser = 'admin'
      req.panelRole = 'admin'
      return true
    },
    json(_res, status, body) {
      response.status = status
      response.body = body
    },
  })
  const req = Readable.from([
    Buffer.from(
      JSON.stringify({
        fetched_models: [
          { name: 'm1', alias: 'm1' },
          { name: 'm2', alias: 'm2' },
        ],
      }),
    ),
  ])
  req.method = 'PATCH'
  try {
    await handlePanel(req, {}, new URL(`http://localhost/api/panel/api-endpoints/${endpoint.id}`))
    assert.equal(response.status, 200)
    assert.deepEqual(
      response.body.item.models.map(({ name, alias }) => ({ name, alias })),
      [
        { name: 'm1', alias: 'custom-alias' },
        { name: 'm2', alias: 'm2' },
      ],
    )
    assert.deepEqual(
      scheduler.catalog().data.map((item) => item.id),
      ['custom-alias', 'm2'],
    )
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('direct console defaults to official x-api-key and keeps the key out of metadata', () => {
  const request = buildAnthropicConsoleRequest({
    api_key: 'sk-ant-direct',
    model: 'claude-sonnet-4-5',
    message: 'Hi',
  })
  assert.equal(request.url, 'https://api.anthropic.com/v1/messages?beta=true')
  assert.equal(request.headers['x-api-key'], 'sk-ant-direct')
  assert.equal(request.headers.authorization, undefined)
  assert.equal(request.headers['anthropic-version'], '2023-06-01')
  assert.equal(request.proxyUrl, '')
  assert.equal(request.body.model, 'claude-sonnet-4-5')
  assert.deepEqual(request.meta, {
    mode: 'direct',
    protocol: 'anthropic',
    auth_scheme: 'x_api_key',
    endpoint_id: null,
    endpoint_name: null,
    key_id: null,
    requested_model: 'claude-sonnet-4-5',
    upstream_model: 'claude-sonnet-4-5',
    proxy: false,
  })
  assert.equal(JSON.stringify(request.meta).includes('sk-ant-direct'), false)
})

test('direct console resolves a configured proxy id and ignores a typed proxy URL', () => {
  const pool = {
    getProxyByIdWithAuth(id) {
      if (id !== 'px-1') return null
      return { id, url: 'socks5://user:secret@10.0.0.8:1080' }
    },
  }
  const request = buildAnthropicConsoleRequest(
    {
      base_url: 'https://relay.example/v1/',
      api_key: 'sk-third',
      auth_scheme: 'authorization_bearer',
      proxy_id: 'px-1',
      proxy_url: 'http://attacker.example:8080',
      model: 'alias',
      max_tokens: 32,
      message: 'ping',
    },
    null,
    pool,
  )
  assert.equal(request.proxyUrl, 'socks5://user:secret@10.0.0.8:1080')
  assert.equal(JSON.stringify(request.meta).includes('secret'), false)
  assert.equal(resolveConsoleProxyUrl(pool, ''), '')
  assert.throws(
    () => resolveConsoleProxyUrl(pool, 'missing'),
    (error) => error.code === 'proxy_not_found',
  )
})

test('batch check keeps the original row index when empty keys are skipped', async () => {
  const result = await runAnthropicConsole({
    cfg: {},
    input: {
      model: 'claude-sonnet-4-5',
      message: 'Hi',
      keys: [{ api_key: '' }, { api_key: 'sk-one' }, { api_key: 'sk-two' }],
    },
    forward: async (request) => ({
      statusCode: 200,
      async *[Symbol.asyncIterator]() {
        yield Buffer.from(
          JSON.stringify({
            content: [{ type: 'text', text: request.headers['x-api-key'] }],
          }),
        )
      },
    }),
  })
  assert.equal(result.items.length, 2)
  assert.equal(result.items[0].row, 1)
  assert.equal(result.items[0].text, 'sk-one')
  assert.equal(result.items[1].row, 2)
  assert.equal(result.items[1].text, 'sk-two')
})

test('single row test follows the endpoint row index, not the filtered key offset', async () => {
  let seen = ''
  const result = await runAnthropicConsole({
    cfg: {},
    input: {
      model: 'claude-sonnet-4-5',
      message: 'Hi',
      key_index: 2,
      keys: [{ api_key: '' }, { api_key: 'sk-one' }, { api_key: 'sk-two' }],
    },
    forward: async (request) => {
      seen = request.headers['x-api-key']
      return {
        statusCode: 200,
        async *[Symbol.asyncIterator]() {
          yield Buffer.from(JSON.stringify({ content: [{ type: 'text', text: 'pong' }] }))
        },
      }
    },
  })
  assert.equal(seen, 'sk-two')
  assert.equal(result.items.length, 1)
  assert.equal(result.items[0].row, 2)
})

test('batch check tests each key through its own configured proxy', async () => {
  const seen = []
  const pool = {
    getProxyByIdWithAuth(id) {
      return id === 'px-2' ? { url: 'socks5://10.1.1.2:1080' } : null
    },
  }
  const result = await runAnthropicConsole({
    cfg: {},
    proxyPool: pool,
    input: {
      model: 'claude-sonnet-4-5',
      message: 'Hi',
      keys: [
        { label: 'one', api_key: 'sk-one', proxy_id: '' },
        { label: 'two', api_key: 'sk-two', proxy_id: 'px-2' },
      ],
    },
    forward: async (request) => {
      seen.push({ key: request.headers['x-api-key'], proxy: request.proxyUrl })
      const statusCode = request.headers['x-api-key'] === 'sk-two' ? 401 : 200
      return {
        statusCode,
        async *[Symbol.asyncIterator]() {
          yield Buffer.from(
            JSON.stringify(
              statusCode === 200 ? { content: [{ type: 'text', text: 'pong' }] } : { error: { message: 'bad key' } },
            ),
          )
        },
      }
    },
  })
  assert.deepEqual(seen, [
    { key: 'sk-one', proxy: '' },
    { key: 'sk-two', proxy: 'socks5://10.1.1.2:1080' },
  ])
  assert.equal(result.ok, false)
  assert.equal(result.items[0].ok, true)
  assert.equal(result.items[1].status, 401)
  assert.equal(JSON.stringify(result).includes('sk-one'), false)
  assert.equal(JSON.stringify(result).includes('sk-two'), false)
})
test('batch check records a failed key and continues with the next', async () => {
  const seen = []
  const result = await runAnthropicConsole({
    cfg: {},
    input: {
      model: 'claude-sonnet-4-5',
      message: 'Hi',
      keys: [{ api_key: 'sk-one' }, { api_key: 'sk-two' }],
    },
    forward: async (request) => {
      seen.push(request.headers['x-api-key'])
      if (request.headers['x-api-key'] === 'sk-one') {
        throw Object.assign(new Error('connect refused'), { code: 'ECONNREFUSED' })
      }
      return {
        statusCode: 200,
        async *[Symbol.asyncIterator]() {
          yield Buffer.from(JSON.stringify({ content: [{ type: 'text', text: 'pong' }] }))
        },
      }
    },
  })
  assert.deepEqual(seen, ['sk-one', 'sk-two'])
  assert.equal(result.items[0].ok, false)
  assert.match(result.items[0].error, /connect refused/)
  assert.equal(result.items[1].ok, true)
  assert.equal(result.items[1].text, 'pong')
})
test('each address keeps its own url and auth, while a blank url stays official', async () => {
  const seen = []
  await runAnthropicConsole({
    cfg: {},
    input: {
      base_url: 'https://should-not-win.example',
      auth_scheme: 'authorization_bearer',
      model: 'claude-sonnet-4-5',
      message: 'Hi',
      keys: [
        { api_key: 'sk-one' },
        { api_key: 'sk-two', base_url: 'https://relay.example/v1', auth_scheme: 'authorization_bearer' },
      ],
    },
    forward: async (request) => {
      seen.push({
        url: request.url,
        xApiKey: request.headers['x-api-key'] || '',
        authorization: request.headers.authorization || '',
      })
      return {
        statusCode: 200,
        async *[Symbol.asyncIterator]() {
          yield Buffer.from(JSON.stringify({ content: [{ type: 'text', text: 'pong' }] }))
        },
      }
    },
  })
  assert.deepEqual(seen, [
    { url: 'https://api.anthropic.com/v1/messages?beta=true', xApiKey: 'sk-one', authorization: '' },
    { url: 'https://relay.example/v1/messages?beta=true', xApiKey: '', authorization: 'Bearer sk-two' },
  ])
})

test('scheduled console uses the API picker, upstream model, auth, and key proxy', () => {
  const scheduler = new ApiScheduler()
  scheduler.reload([endpoint])
  const picked = scheduler.pick('relay/sonnet')
  const request = buildAnthropicConsoleRequest({ mode: 'scheduled', model: 'relay/sonnet', message: 'Hi' }, picked)
  assert.equal(request.url, 'https://relay.example/v1/messages?beta=true')
  assert.equal(request.body.model, 'claude-upstream')
  assert.equal(request.headers.authorization, 'Bearer sk-upstream-secret')
  assert.equal(request.headers['anthropic-beta'], 'messages-2023-12-15')
  assert.equal(request.proxyUrl, 'socks5://10.0.0.8:1080')
  assert.equal(request.meta.endpoint_id, 'ep_1')
  assert.equal(request.meta.key_id, 'key_1')
  assert.equal(request.meta.proxy, true)
  assert.equal(JSON.stringify(request.meta).includes('sk-upstream-secret'), false)
})

test('scheduled console fails before dialing when no endpoint serves the model', () => {
  assert.throws(
    () =>
      buildAnthropicConsoleRequest(
        { mode: 'scheduled', model: 'missing', message: 'Hi' },
        {
          ok: false,
          code: 'model_not_found',
          message: 'no api endpoint serves missing',
        },
      ),
    (error) => error.code === 'model_not_found' && error.status === 404,
  )
})

test('unsupported schemes on a configured proxy are rejected', () => {
  const pool = {
    getProxyByIdWithAuth() {
      return { url: 'ftp://127.0.0.1:21' }
    },
  }
  assert.throws(
    () =>
      buildAnthropicConsoleRequest(
        {
          api_key: 'sk-ant',
          model: 'm',
          message: 'Hi',
          proxy_id: 'px-ftp',
        },
        null,
        pool,
      ),
    (error) => error.code === 'invalid_proxy_url',
  )
  assert.equal(anthropicMessagesUrl('http://plain.example'), 'http://plain.example/v1/messages?beta=true')
})

test('upstream text is extracted and error bodies stay on the panel result', async () => {
  const ok = await anthropicConsoleResult(
    {
      statusCode: 200,
      async *[Symbol.asyncIterator]() {
        yield Buffer.from(
          JSON.stringify({
            content: [{ type: 'text', text: 'pong' }],
          }),
        )
      },
    },
    { mode: 'direct', proxy: false },
  )
  assert.equal(ok.ok, true)
  assert.equal(ok.text, 'pong')

  const failed = await anthropicConsoleResult(
    {
      statusCode: 401,
      async *[Symbol.asyncIterator]() {
        yield Buffer.from(
          JSON.stringify({
            error: { message: 'bad key' },
          }),
        )
      },
    },
    { mode: 'direct' },
  )
  assert.equal(failed.ok, false)
  assert.equal(failed.error, 'bad key')
})
function unwrapPanel(payload) {
  if (!payload || payload.ok === false) {
    const error = new Error(payload?.error?.message || '请求失败')
    error.panel = false
    throw error
  }
  return payload.data !== undefined ? payload.data : payload
}

test('panel keeps upstream 401 and 429 inside data so the page can render them', async () => {
  const cases = [
    { statusCode: 401, message: 'bad key' },
    { statusCode: 429, message: 'slow down' },
  ]
  for (const item of cases) {
    let forwarded = null
    const response = {}
    const handlePanel = createPanelHandler({
      cfg: { paths: { project: '/tmp/anthropic-console-test' } },
      readBody,
      forwardApi: async (request) => {
        forwarded = request
        return {
          statusCode: item.statusCode,
          async *[Symbol.asyncIterator]() {
            yield Buffer.from(JSON.stringify({ error: { message: item.message } }))
          },
        }
      },
      requireAuth(req) {
        req.panelUser = 'admin'
        req.panelRole = 'admin'
        return true
      },
      json(_res, status, body) {
        response.status = status
        response.body = body
      },
    })
    const req = Readable.from([
      Buffer.from(
        JSON.stringify({
          api_key: 'sk-ant-live',
          model: 'claude-sonnet-4-5',
          message: 'Hi',
        }),
      ),
    ])
    req.method = 'POST'
    await handlePanel(req, {}, new URL('http://localhost/api/panel/anthropic/messages'))
    assert.equal(response.status, 200)
    assert.equal(response.body.ok, true)
    const shown = unwrapPanel(response.body)
    assert.equal(shown.ok, false)
    assert.equal(shown.status, item.statusCode)
    assert.equal(shown.error, item.message)
    assert.equal(JSON.stringify(response.body).includes('sk-ant-live'), false)
    assert.equal(forwarded.headers['x-api-key'], 'sk-ant-live')
  }
})

test('anthropic console is admin-only', () => {
  assert.equal(canViewPage('admin', 'anthropic'), true)
  assert.equal(canViewPage('user', 'anthropic'), false)
  assert.equal(canViewPage('super', 'anthropic'), false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/anthropic/messages', 'user').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/anthropic/messages', 'admin').ok, true)
})
test('saved Anthropic row reloads its proxy and can test or fetch models without retyping the key', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-console-row-'))
  const store = new ApiEndpointStore({ dataDir: dir })
  const proxyPool = {
    getProxyByIdWithAuth(id) {
      return id === 'px-1' ? { url: 'socks5://10.0.0.8:1080' } : null
    },
  }
  const response = {}
  const seen = []
  const handlePanel = createPanelHandler({
    cfg: { paths: { project: dir } },
    readBody,
    apiEndpointStore: store,
    apiScheduler: {
      reload() {},
      pick() {
        return { ok: false, code: 'model_not_found' }
      },
    },
    proxyPool,
    forwardApi: async (request) => {
      seen.push({ url: request.url, key: request.headers['x-api-key'], proxy: request.proxyUrl })
      return {
        statusCode: 200,
        async *[Symbol.asyncIterator]() {
          yield Buffer.from(
            JSON.stringify({ data: [{ id: 'claude-sonnet-4-5' }], content: [{ type: 'text', text: 'pong' }] }),
          )
        },
      }
    },
    requireAuth(req) {
      req.panelUser = 'admin'
      req.panelRole = 'admin'
      return true
    },
    json(_res, status, body) {
      response.status = status
      response.body = body
    },
  })
  const save = Readable.from([
    Buffer.from(
      JSON.stringify({
        kind: 'claude',
        protocol: 'anthropic',
        name: 'https://api.anthropic.com',
        base_url: 'https://api.anthropic.com',
        auth_scheme: 'x_api_key',
        proxy_id: 'px-1',
        api_key_entries: [{ api_key: 'sk-ant-saved' }],
        models: [{ name: 'claude-sonnet-4-5', alias: 'claude-sonnet-4-5' }],
      }),
    ),
  ])
  save.method = 'POST'
  await handlePanel(save, {}, new URL('http://localhost/api/panel/api-endpoints'))
  assert.equal(response.status, 201)
  const savedKey = response.body.item.api_key_entries[0]
  assert.equal(savedKey.proxy_id, 'px-1')

  const reloaded = new ApiEndpointStore({ dataDir: dir }).list()
  assert.equal(reloaded[0].api_key_entries[0].proxy_id, 'px-1')
  assert.equal(reloaded[0].api_key_entries[0].api_key.includes('sk-ant-saved'), false)

  const test = Readable.from([
    Buffer.from(
      JSON.stringify({
        model: 'claude-sonnet-4-5',
        message: 'Hi',
        keys: [
          { key_id: savedKey.id, base_url: 'https://api.anthropic.com', auth_scheme: 'x_api_key', proxy_id: 'px-1' },
        ],
      }),
    ),
  ])
  test.method = 'POST'
  await handlePanel(test, {}, new URL('http://localhost/api/panel/anthropic/messages'))
  const models = Readable.from([
    Buffer.from(
      JSON.stringify({
        kind: 'custom',
        protocol: 'anthropic',
        base_url: 'https://api.anthropic.com',
        key_id: savedKey.id,
      }),
    ),
  ])
  models.method = 'POST'
  await handlePanel(models, {}, new URL('http://localhost/api/panel/api-endpoints/fetch-models'))
  assert.equal(response.status, 200)
  assert.deepEqual(
    seen.map((item) => item.key),
    ['sk-ant-saved', 'sk-ant-saved'],
  )
  assert.deepEqual(
    seen.map((item) => item.proxy),
    ['socks5://10.0.0.8:1080', 'socks5://10.0.0.8:1080'],
  )
  assert.equal(JSON.stringify(response.body).includes('sk-ant-saved'), false)
})
test('an explicit direct choice overrides a saved proxy for both test and model fetch', async () => {
  const store = {
    listRaw: () => [
      {
        base_url: 'https://api.anthropic.com',
        auth_scheme: 'x_api_key',
        api_key_entries: [
          { id: 'ek_1', api_key: 'sk-ant-saved', proxy_id: 'px-1', proxy_url: 'socks5://10.0.0.8:1080' },
        ],
      },
    ],
  }
  const seen = []
  const forward = async (request) => {
    seen.push(request.proxyUrl)
    return {
      statusCode: 200,
      async *[Symbol.asyncIterator]() {
        yield Buffer.from(
          JSON.stringify({ data: [{ id: 'claude-sonnet-4-5' }], content: [{ type: 'text', text: 'pong' }] }),
        )
      },
    }
  }
  await runAnthropicConsole({
    cfg: {},
    store,
    input: {
      model: 'claude-sonnet-4-5',
      message: 'Hi',
      keys: [{ key_id: 'ek_1', proxy_id: '' }],
    },
    forward,
  })
  const response = {}
  const handlePanel = createPanelHandler({
    cfg: { paths: { project: os.tmpdir() } },
    readBody,
    apiEndpointStore: store,
    proxyPool: { getProxyByIdWithAuth: () => null },
    forwardApi: forward,
    requireAuth(req) {
      req.panelUser = 'admin'
      req.panelRole = 'admin'
      return true
    },
    json(_res, status, body) {
      response.status = status
      response.body = body
    },
  })
  const models = Readable.from([
    Buffer.from(
      JSON.stringify({
        kind: 'custom',
        protocol: 'anthropic',
        base_url: 'https://api.anthropic.com',
        key_id: 'ek_1',
        proxy_id: '',
      }),
    ),
  ])
  models.method = 'POST'
  await handlePanel(models, {}, new URL('http://localhost/api/panel/api-endpoints/fetch-models'))
  assert.equal(response.status, 200, JSON.stringify(response.body))
  assert.deepEqual(seen, ['', ''])
})

test('Gemini console fetches models via /v1beta/models and falls back to /v1/models when /v1beta returns HTML or 405', async () => {
  const nativeCalls = []
  const nativeRes = await fetchUpstreamModels({
    kind: 'gemini',
    protocol: 'gemini',
    api_key: 'AIza-test-key-123456',
    forward: async (request) => {
      nativeCalls.push(request)
      return Object.assign(
        Readable.from([
          Buffer.from(
            JSON.stringify({
              models: [
                {
                  name: 'models/gemini-2.5-pro',
                  displayName: 'Gemini 2.5 Pro',
                  supportedGenerationMethods: ['generateContent', 'streamGenerateContent'],
                },
                {
                  name: 'models/text-embedding-004',
                  displayName: 'Embedding',
                  supportedGenerationMethods: ['embedContent'],
                },
              ],
            }),
          ),
        ]),
        { statusCode: 200 },
      )
    },
  })
  assert.equal(nativeCalls.length, 1)
  assert.equal(nativeCalls[0].url, 'https://generativelanguage.googleapis.com/v1beta/models')
  assert.equal(nativeCalls[0].headers['x-goog-api-key'], 'AIza-test-key-123456')
  assert.equal(nativeCalls[0].headers['anthropic-version'], undefined)
  assert.deepEqual(
    nativeRes.models.map((m) => m.name),
    ['gemini-2.5-pro'],
  )

  // Split-nginx gateway (like kin.fkcodex.com) returns HTML on /v1beta/models and JSON on /v1/models.
  const fallbackUrls = []
  const fallbackRes = await fetchUpstreamModels({
    kind: 'custom',
    protocol: 'gemini',
    base_url: 'https://kin.example.com',
    api_key: 'sk-vm-gemini-test-key',
    forward: async (request) => {
      fallbackUrls.push(request.url)
      if (request.url.endsWith('/v1beta/models')) {
        return Object.assign(Readable.from([Buffer.from('<!doctype html><html>vm2api</html>')]), {
          statusCode: 200,
          headers: { 'content-type': 'text/html' },
        })
      }
      return Object.assign(
        Readable.from([
          Buffer.from(
            JSON.stringify({
              object: 'list',
              data: [
                { id: 'gemini-4-neon-low', object: 'model', owned_by: 'google' },
                { id: 'ag-claude-sonnet-4-6', object: 'model', owned_by: 'anthropic' },
              ],
            }),
          ),
        ]),
        { statusCode: 200, headers: { 'content-type': 'application/json' } },
      )
    },
  })
  assert.deepEqual(fallbackUrls, ['https://kin.example.com/v1beta/models', 'https://kin.example.com/v1/models'])
  assert.deepEqual(
    fallbackRes.models.map((m) => m.name),
    ['gemini-4-neon-low', 'ag-claude-sonnet-4-6'],
  )
})

test('Gemini console probes native /v1beta generateContent with x-goog-api-key and falls back to /v1 on 405', async () => {
  const nativeSeen = []
  const nativeOk = await runAnthropicConsole({
    input: {
      protocol: 'gemini',
      api_key: 'AIza-probe-key',
      model: 'gemini-2.5-flash',
      message: 'Hi',
    },
    forward: async (request) => {
      nativeSeen.push(request)
      return Object.assign(
        Readable.from([
          Buffer.from(
            JSON.stringify({
              candidates: [{ content: { role: 'model', parts: [{ text: 'pong-gemini' }] }, finishReason: 'STOP' }],
            }),
          ),
        ]),
        { statusCode: 200 },
      )
    },
  })
  assert.equal(nativeOk.ok, true)
  assert.equal(nativeOk.protocol, 'gemini')
  assert.equal(nativeOk.auth_scheme, 'x_goog_api_key')
  assert.equal(nativeOk.text, 'pong-gemini')
  assert.equal(
    nativeSeen[0].url,
    'https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent',
  )
  assert.equal(nativeSeen[0].headers['x-goog-api-key'], 'AIza-probe-key')
  assert.deepEqual(nativeSeen[0].body, {
    contents: [{ role: 'user', parts: [{ text: 'Hi' }] }],
    generationConfig: { maxOutputTokens: 256 },
  })

  // When /v1beta returns 405 from a split nginx, console retries /v1 native Gemini path.
  const urls = []
  const fallbackOk = await runAnthropicConsole({
    input: {
      protocol: 'gemini',
      base_url: 'https://kin.example.com',
      api_key: 'sk-vm-test-key',
      model: 'gemini-4-neon-low',
      message: 'Hi',
    },
    forward: async (request) => {
      urls.push(request.url)
      if (request.url.includes('/v1beta/')) {
        return Object.assign(Readable.from([Buffer.from('<html>405 Not Allowed</html>')]), { statusCode: 405 })
      }
      return Object.assign(
        Readable.from([
          Buffer.from(
            JSON.stringify({
              candidates: [{ content: { role: 'model', parts: [{ text: 'v1-pong' }] }, finishReason: 'STOP' }],
            }),
          ),
        ]),
        { statusCode: 200 },
      )
    },
  })
  assert.equal(fallbackOk.ok, true)
  assert.equal(fallbackOk.text, 'v1-pong')
  assert.deepEqual(urls, [
    'https://kin.example.com/v1beta/models/gemini-4-neon-low:generateContent',
    'https://kin.example.com/v1/models/gemini-4-neon-low:generateContent',
  ])
})

test('panel /api/panel/api-endpoints defaults body_policy to caller and persists single-field PATCH toggles across reload', async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-console-body-policy-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  let store = new ApiEndpointStore({ dataDir: dir })
  let schedulerReloads = 0
  const response = {}
  const makeHandler = (currentStore) =>
    createPanelHandler({
      cfg: { paths: { project: dir } },
      readBody,
      apiEndpointStore: currentStore,
      apiScheduler: {
        reload() {
          schedulerReloads += 1
        },
        pick() {
          return { ok: false, code: 'model_not_found' }
        },
      },
      requireAuth(req) {
        req.panelUser = 'admin'
        req.panelRole = 'admin'
        return true
      },
      json(_res, status, body) {
        response.status = status
        response.body = body
      },
    })

  let handlePanel = makeHandler(store)
  const createReq = Readable.from([
    Buffer.from(
      JSON.stringify({
        kind: 'claude',
        protocol: 'anthropic',
        name: 'https://api.anthropic.com',
        base_url: 'https://api.anthropic.com',
        auth_scheme: 'x_api_key',
        api_key_entries: [{ api_key: 'sk-ant-default-caller' }],
        models: [{ name: 'claude-sonnet-4-5', alias: 'claude-sonnet-4-5' }],
      }),
    ),
  ])
  createReq.method = 'POST'
  await handlePanel(createReq, {}, new URL('http://localhost/api/panel/api-endpoints'))
  assert.equal(response.status, 201)
  assert.equal(response.body.item.body_policy, 'caller')
  const createdId = response.body.item.id
  const keyId = response.body.item.api_key_entries[0].id

  // Immediate click-toggle PATCH sends only { body_policy: 'persona' } and persists across DB reopen
  const toggleOffReq = Readable.from([Buffer.from(JSON.stringify({ body_policy: 'persona' }))])
  toggleOffReq.method = 'PATCH'
  await handlePanel(toggleOffReq, {}, new URL(`http://localhost/api/panel/api-endpoints/${createdId}`))
  assert.equal(response.status, 200)
  assert.equal(response.body.item.body_policy, 'persona')
  assert.equal(response.body.item.api_key_entries[0].id, keyId)
  assert.equal(schedulerReloads, 2)

  store.db.close()
  store = new ApiEndpointStore({ dataDir: dir })
  assert.equal(store.getRaw(createdId).body_policy, 'persona')

  handlePanel = makeHandler(store)
  const toggleOnReq = Readable.from([Buffer.from(JSON.stringify({ body_policy: 'caller' }))])
  toggleOnReq.method = 'PATCH'
  await handlePanel(toggleOnReq, {}, new URL(`http://localhost/api/panel/api-endpoints/${createdId}`))
  assert.equal(response.status, 200)
  assert.equal(response.body.item.body_policy, 'caller')

  store.db.close()
  store = new ApiEndpointStore({ dataDir: dir })
  assert.equal(store.getRaw(createdId).body_policy, 'caller')
  store.db.close()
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
