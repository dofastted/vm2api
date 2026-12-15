import test from 'node:test'
import assert from 'node:assert/strict'
import http from 'node:http'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  listTestableModels,
  resolveTestModels,
  runVmTestChat,
  syncCodexCatalog,
  testChatCredentialMode,
} from '../../src/lib/admin/vm-test-chat.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { getGptModelPolicy, loadGptModelPolicy, saveGptModelPolicy } from '../../src/lib/protocol/gpt-model-policy.mjs'
import { toCodexResponses } from '../../src/lib/protocol/codex-convert.mjs'
import {
  CODEX_APP_VERSION,
  CODEX_CATALOG_DEFAULT_VERSION,
  CODEX_USER_AGENT,
  exchangeCodexAuthorizationCode,
  fetchChatgptModelCatalog,
  refreshCodexAccessToken,
  resolveCodexCatalogVersion,
} from '../../src/lib/protocol/codex-models.mjs'
import { codexUserAgentOverride } from '../../src/lib/protocol/codex-route.mjs'
import { handleCodexSearch } from '../../src/lib/protocol/handle-codex.mjs'
import { createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'

async function withDb(t) {
  const db = await openTestDatabase({ global: true, prefix: 'vm_test_codex' })
  loadGptModelPolicy({ force: true })
  t.after(async () => {
    await db.close()
    loadGptModelPolicy({ force: true })
  })
}

function seedCodexVm(root, id = 'vm-codex-01') {
  const vms = path.join(root, 'vms')
  fs.mkdirSync(path.join(vms, id), { recursive: true })
  fs.writeFileSync(
    path.join(vms, `${id}.json`),
    JSON.stringify({
      id,
      name: id,
      status: 'running',
      schedulable: true,
      platform: 'openai',
      family: 'codex',
      proxy_cli_enabled: true,
      proxy: { id: `proxy-${id}`, url: 'socks5h://127.0.0.1:1080', host: '127.0.0.1', port: 1080 },
      codex: { has_access: true },
    }),
  )
  fs.writeFileSync(
    path.join(vms, id, 'codex-credentials.json'),
    JSON.stringify({
      accounts: [{ access_token: 'codex-access', refresh_token: 'codex-refresh' }],
    }),
  )
}

function seedRouting(root, codex = {}) {
  const configDir = path.join(root, 'src', 'config')
  fs.mkdirSync(configDir, { recursive: true })
  fs.writeFileSync(path.join(configDir, 'routing.json'), JSON.stringify({ codex }))
  const dataDir = path.join(root, 'data')
  fs.mkdirSync(dataDir, { recursive: true })
  fs.writeFileSync(
    path.join(dataDir, 'codex-catalog-client.json'),
    JSON.stringify({ version: '0.176.0', fetched_at: new Date().toISOString() }),
  )
}

async function startLoopbackServer(t, respond) {
  const calls = []
  const server = http.createServer(async (req, res) => {
    const chunks = []
    for await (const chunk of req) chunks.push(chunk)
    const body = JSON.parse(Buffer.concat(chunks).toString('utf8'))
    calls.push({
      url: `http://${req.headers.host}${req.url}`,
      headers: req.headers,
      body,
    })
    const reply = respond()
    res.writeHead(reply.status, { 'content-type': 'application/json' })
    res.end(JSON.stringify(reply.body))
  })
  await new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(0, '127.0.0.1', resolve)
  })
  t.after(() => new Promise((resolve) => server.close(resolve)))
  return { baseUrl: `http://127.0.0.1:${server.address().port}`, calls }
}

test('listTestableModels(openai) hides Claude ids', async (t) => {
  await withDb(t)
  saveGptModelPolicy({ models: { 'gpt-test-fixture': { enabled: true } } })
  const gpt = listTestableModels('openai')
  const claude = listTestableModels('anthropic')
  assert.ok(gpt.some((m) => m.id === 'gpt-test-fixture'))
  assert.ok(gpt.every((m) => /^(gpt-|codex-)/i.test(m.id) || m.family === 'codex'))
  assert.ok(claude.every((m) => !/^(gpt-|codex-)/i.test(m.id) && m.family !== 'codex'))
})

test('testChatCredentialMode reports Codex slots as codex', () => {
  assert.equal(testChatCredentialMode({ platform: 'openai', family: 'codex' }), 'codex')
})

test('runVmTestChat Codex slot loopbacks /v1/responses and never /v1/messages', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-testchat-codex-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  seedCodexVm(root)
  seedRouting(root, { catalog_client_version: 'v0.175.0', user_agent: 'custom-outbound/1.0' })

  const { baseUrl, calls } = await startLoopbackServer(t, () => ({
    status: 200,
    body: {
      id: 'resp_test',
      object: 'response',
      model: 'gpt-5.4',
      output_text: 'hello from responses',
      usage: { input_tokens: 8, output_tokens: 3 },
      status: 'completed',
      kin: { vm_id: 'vm-codex-01' },
    },
  }))

  const result = await runVmTestChat({
    projectRoot: root,
    vmId: 'vm-codex-01',
    model: 'gpt-5.4',
    prompt: 'hello',
    max_tokens: 64,
    baseUrl,
    apiKey: 'test-master-key',
  })

  assert.equal(result.ok, true)
  assert.equal(result.text, 'hello from responses')
  assert.equal(result.debug?.path, '/v1/responses')
  assert.equal(result.debug?.inbound_class, 'openai_responses')
  assert.equal(result.credential_mode, 'codex')
  assert.equal(calls.length, 1)
  assert.equal(calls[0].headers['x-kin-vm'], 'vm-codex-01')
  assert.equal(calls[0].headers.authorization, 'Bearer test-master-key')
  assert.equal(calls[0].headers['user-agent'], 'codex_cli_rs/0.175.0 (linux x86_64)')
  assert.ok(calls[0].headers['x-codex-installation-id'])
  assert.equal(calls[0].body.model, 'gpt-5.4')
  assert.equal(Array.isArray(calls[0].body.input), true)
  assert.equal(calls[0].body.input[0].role, 'user')
  assert.equal(calls[0].body.input[0].content[0].type, 'input_text')
  assert.equal(calls[0].body.input[0].content[0].text, 'hello')
  assert.equal(calls[0].body.stream, true)
  assert.equal(calls[0].body.store, false)
  assert.equal(calls[0].body.max_output_tokens, undefined)
  assert.equal(calls[0].body.reasoning?.effort, 'medium')
  assert.equal(calls[0].body.messages, undefined)
  assert.ok(result.log.some((l) => /\/v1\/responses/.test(l.message)))
  assert.ok(!result.log.some((l) => /\/v1\/messages/.test(l.message)))
})

test('runVmTestChat Codex slot refreshes OAuth after wrapped 401', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-testchat-codex-401-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  seedCodexVm(root)
  seedRouting(root)
  let hits = 0
  const { baseUrl, calls } = await startLoopbackServer(t, () => {
    hits += 1
    if (hits === 1) {
      return {
        status: 502,
        body: {
          error: {
            type: 'api_error',
            code: 'upstream_transport',
            message: 'HTTP error: 401 Unauthorized',
          },
        },
      }
    }
    return {
      status: 200,
      body: {
        id: 'resp_retry',
        object: 'response',
        model: 'gpt-5.4',
        output_text: 'after refresh',
        status: 'completed',
      },
    }
  })
  const result = await runVmTestChat({
    projectRoot: root,
    vmId: 'vm-codex-01',
    model: 'gpt-5.4',
    prompt: 'hello',
    max_tokens: 16,
    baseUrl,
    apiKey: 'test-master-key',
    fetchImpl: async (url) => {
      if (String(url).includes('/oauth/token')) {
        return {
          ok: true,
          status: 200,
          json: async () => ({ access_token: 'at-new', refresh_token: 'rt-new', expires_in: 60 }),
        }
      }
      throw new Error(`unexpected fetch ${url}`)
    },
  })
  assert.equal(result.ok, true)
  assert.equal(result.text, 'after refresh')
  assert.equal(calls.length, 2)
  assert.deepEqual(
    calls.map((call) => call.headers['user-agent']),
    ['codex_cli_rs/0.176.0 (linux x86_64)', 'codex_cli_rs/0.176.0 (linux x86_64)'],
  )
  assert.ok(result.log.some((l) => /尝试刷新 OAuth/.test(l.message)))
  const saved = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-codex-01', 'codex-credentials.json'), 'utf8'))
  assert.equal(saved.accounts[0].access_token, 'at-new')
})

test('runVmTestChat Codex slot rejects Claude models', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-testchat-codex-reject-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  seedCodexVm(root)
  seedRouting(root)
  const result = await runVmTestChat({
    projectRoot: root,
    vmId: 'vm-codex-01',
    model: 'claude-haiku-4-5',
    prompt: 'hello',
    baseUrl: 'http://127.0.0.1:9',
    apiKey: 'test-master-key',
  })
  assert.equal(result.ok, false)
  assert.equal(result.error?.code, 'model_not_allowed')
})

// Issue #4128: Chat `input_audio` used to be dropped by `userContentParts`, so the converted
// Codex Responses body still returned 200 with the audio gone.
test('Chat -> Codex keeps input_audio in order and rejects unforwardable audio with a 4xx code', () => {
  const text = { type: 'text', text: 'Transcribe.' }
  const wav = { type: 'input_audio', input_audio: { format: 'wav', data: 'UklGRg==' } }

  const mixed = toCodexResponses('openai.chat', {
    model: 'gpt-6.3-astra',
    messages: [{ role: 'user', content: [text, wav] }],
  })
  assert.equal(mixed.ok, true)
  assert.deepEqual(mixed.body.input[0].content, [
    { type: 'input_text', text: 'Transcribe.' },
    { type: 'input_audio', input_audio: { data: 'UklGRg==', format: 'wav' } },
  ])

  // Audio-only turns must not collapse into an empty user message either.
  const audioOnly = toCodexResponses('openai.chat', {
    model: 'gpt-6.3-astra',
    messages: [{ role: 'user', content: [wav] }],
  })
  assert.equal(audioOnly.ok, true)
  assert.deepEqual(audioOnly.body.input[0].content, [
    { type: 'input_audio', input_audio: { data: 'UklGRg==', format: 'wav' } },
  ])

  // A `data:audio/<mime>;base64,` URL names the format and must not leak the prefix into `data`.
  const dataUrl = toCodexResponses('openai.chat', {
    model: 'gpt-6.3-astra',
    messages: [
      { role: 'user', content: [{ type: 'input_audio', input_audio: { data: 'data:audio/mpeg;base64,SUQz' } }] },
    ],
  })
  assert.deepEqual(dataUrl.body.input[0].content, [
    { type: 'input_audio', input_audio: { data: 'SUQz', format: 'mp3' } },
  ])

  // Images keep their existing mapping next to audio.
  const withImage = toCodexResponses('openai.chat', {
    model: 'gpt-6.3-astra',
    messages: [{ role: 'user', content: [{ type: 'image_url', image_url: { url: 'https://e.test/a.png' } }, wav] }],
  })
  assert.deepEqual(
    withImage.body.input[0].content.map((p) => p.type),
    ['input_image', 'input_audio'],
  )

  // Unsupported format / missing data fail loudly instead of being silently stripped.
  const flac = toCodexResponses('openai.chat', {
    model: 'gpt-6.3-astra',
    messages: [
      { role: 'user', content: [text, { type: 'input_audio', input_audio: { format: 'flac', data: 'AAAA' } }] },
    ],
  })
  assert.equal(flac.ok, false)
  assert.equal(flac.code, 'unsupported_audio_format')
  assert.match(flac.message, /wav, mp3/)

  const noData = toCodexResponses('openai.chat', {
    model: 'gpt-6.3-astra',
    messages: [{ role: 'user', content: [{ type: 'input_audio', input_audio: { format: 'wav', data: '   ' } }] }],
  })
  assert.equal(noData.ok, false)
  assert.equal(noData.code, 'invalid_audio_input')

  // Text-only requests stay byte-identical to the pre-fix conversion.
  const textOnly = toCodexResponses('openai.chat', {
    model: 'gpt-6.3-astra',
    messages: [{ role: 'user', content: [text] }],
  })
  assert.equal(textOnly.ok, true)
  assert.deepEqual(textOnly.body.input, [
    { type: 'message', role: 'user', content: [{ type: 'input_text', text: 'Transcribe.' }] },
  ])
})

test('resolveTestModels(vm_id) returns only GPT ids and responses protocol', async (t) => {
  await withDb(t)
  saveGptModelPolicy({ models: { 'gpt-vm-fixture': { enabled: true } } })
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-test-models-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  seedCodexVm(root)
  const view = await resolveTestModels({ projectRoot: root, vmId: 'vm-codex-01', platform: 'anthropic' })
  assert.equal(view.platform, 'openai')
  assert.equal(view.protocol, 'openai.responses')
  assert.equal(view.inbound_path, '/v1/responses')
  assert.ok(view.items.some((m) => m.id === 'gpt-vm-fixture'))
  assert.ok(view.items.every((m) => /^(gpt-|codex-)/i.test(m.id)))
  assert.ok(!view.items.some((m) => String(m.id).startsWith('claude-')))
})

test('catalog refresh preserves enabled models, keeps discoveries disabled, and retains the catalog on 401', async (t) => {
  await withDb(t)
  saveGptModelPolicy({ models: { 'gpt-enabled-fixture': { enabled: true } } })
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-test-models-refresh-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  seedCodexVm(root)
  const merged = await resolveTestModels({
    projectRoot: root,
    vmId: 'vm-codex-01',
    refresh: true,
    catalogClientVersion: '0.158.0',
    fetchImpl: async () => ({
      ok: true,
      status: 200,
      json: async () => ({ models: [{ slug: 'gpt-enabled-fixture' }, { slug: 'gpt-new-fixture' }] }),
    }),
  })
  assert.equal(merged.source, 'chatgpt')
  assert.deepEqual(
    merged.items.map((m) => m.id),
    ['gpt-enabled-fixture'],
  )
  assert.equal(getGptModelPolicy().models['gpt-new-fixture'].enabled, false)
  assert.equal(merged.protocol, 'openai.responses')

  const denied = await resolveTestModels({
    projectRoot: root,
    vmId: 'vm-codex-01',
    refresh: true,
    catalogClientVersion: '0.158.0',
    fetchImpl: async () => ({ ok: false, status: 401, json: async () => ({}) }),
  })
  assert.equal(denied.source, 'policy')
  assert.deepEqual(denied.items, merged.items)
})

test('syncCodexCatalog refreshes OAuth on 401 then merges GPT ids', async (t) => {
  await withDb(t)
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-sync-codex-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  seedCodexVm(root)
  let modelGets = 0
  const result = await syncCodexCatalog({
    projectRoot: root,
    vmId: 'vm-codex-01',
    rotate: true,
    catalogClientVersion: '0.158.0',
    fetchImpl: async (url) => {
      const href = String(url)
      if (href.includes('/oauth/token')) {
        return {
          ok: true,
          status: 200,
          json: async () => ({ access_token: 'at-rotated', refresh_token: 'rt-rotated', expires_in: 60 }),
        }
      }
      modelGets += 1
      if (modelGets <= 1) {
        return { ok: false, status: 401, json: async () => ({}) }
      }
      return {
        ok: true,
        status: 200,
        json: async () => ({ models: [{ slug: 'gpt-5.6' }, { slug: 'gpt-5.5' }] }),
      }
    },
  })
  assert.equal(result.ok, true)
  assert.ok(result.ids.includes('gpt-5.6'))
  assert.ok(result.ids.includes('gpt-5.5'))
  const saved = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-codex-01', 'codex-credentials.json'), 'utf8'))
  assert.equal(saved.accounts[0].access_token, 'at-rotated')
  assert.equal(saved.accounts[0].refresh_token, 'rt-rotated')
})

test('ABI 2 shared single-writer: runVmTestChat never refreshes RT or writes codex-credentials.json on 401', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-test-chat-abi2-sw-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  seedCodexVm(root)
  fs.mkdirSync(path.join(root, 'src', 'config'), { recursive: true })
  fs.writeFileSync(path.join(root, 'src', 'config', 'routing.json'), '{}')
  const credPath = path.join(root, 'vms', 'vm-codex-01', 'codex-credentials.json')
  const beforeRaw = fs.readFileSync(credPath, 'utf8')
  let loopbackHits = 0
  let oauthCalls = 0
  const srv = http.createServer((_req, res) => {
    loopbackHits += 1
    res.writeHead(502, { 'content-type': 'application/json' })
    res.end(JSON.stringify({ error: { type: 'api_error', code: 'upstream_transport', message: '401 Unauthorized' } }))
  })
  await new Promise((resolve) => srv.listen(0, '127.0.0.1', resolve))
  t.after(() => new Promise((resolve) => srv.close(resolve)))
  const baseUrl = `http://127.0.0.1:${srv.address().port}`

  const result = await runVmTestChat({
    projectRoot: root,
    vmId: 'vm-codex-01',
    model: 'gpt-5.4',
    prompt: 'hello',
    baseUrl,
    apiKey: 'master-test',
    codexKernelOps: { forceShared: true },
    fetchImpl: async (url) => {
      if (String(url).includes('/oauth/token')) oauthCalls += 1
      throw new Error(`unexpected Node OAuth fetch: ${url}`)
    },
  })
  assert.equal(result.ok, false)
  assert.equal(loopbackHits, 1, 'ABI 2 shared mode must not retry after Node-side RT refresh')
  assert.equal(oauthCalls, 0, 'ABI 2 shared mode must never call Node refreshCodexAccessToken')
  assert.equal(fs.readFileSync(credPath, 'utf8'), beforeRaw, 'codex-credentials.json must not be modified by Node')
})

test('ABI 2 shared single-writer: syncCodexCatalog delegates 401 refresh to shared kernel and never writes codex-credentials.json from Node', async (t) => {
  await withDb(t)
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-sync-codex-abi2-sw-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  seedCodexVm(root)
  const credPath = path.join(root, 'vms', 'vm-codex-01', 'codex-credentials.json')
  const beforeRaw = fs.readFileSync(credPath, 'utf8')
  let modelGets = 0
  let oauthCalls = 0
  const kernelRefreshes = []

  const result = await syncCodexCatalog({
    projectRoot: root,
    vmId: 'vm-codex-01',
    rotate: true,
    catalogClientVersion: '0.158.0',
    codexKernelOps: {
      forceShared: true,
      upsertSharedCodexAccount: async (vm) => ({
        ok: true,
        mode: 'shared',
        ref: vm.id,
        envGeneration: 5,
        socketPath: '/tmp/shared.sock',
        tokenPath: '/tmp/shared.token',
        token: 'tok',
      }),
      refreshCodexAccountCredential: async (_target, ref, payload) => {
        kernelRefreshes.push({ ref, env_generation: payload.env_generation })
        return { ok: true, access_token: 'at-from-kernel' }
      },
    },
    fetchImpl: async (url, init) => {
      const href = String(url)
      if (href.includes('/oauth/token')) {
        oauthCalls += 1
        throw new Error('Node must never call /oauth/token in ABI 2 shared mode')
      }
      modelGets += 1
      if (modelGets === 1) {
        return { ok: false, status: 401, json: async () => ({}) }
      }
      assert.equal(init?.headers?.authorization, 'Bearer at-from-kernel')
      return {
        ok: true,
        status: 200,
        json: async () => ({ models: [{ slug: 'gpt-5.7' }] }),
      }
    },
  })
  assert.equal(result.ok, true)
  assert.ok(result.ids.includes('gpt-5.7'))
  assert.equal(oauthCalls, 0)
  assert.deepEqual(kernelRefreshes, [{ ref: 'vm-codex-01', env_generation: 5 }])
  assert.equal(fs.readFileSync(credPath, 'utf8'), beforeRaw, 'Node must never write codex-credentials.json directly')

  // When shared kernel is unavailable in ABI 2 mode, fail cleanly without falling back to Node RT refresh.
  const unavailable = await syncCodexCatalog({
    projectRoot: root,
    vmId: 'vm-codex-01',
    rotate: true,
    catalogClientVersion: '0.158.0',
    codexKernelOps: {
      forceShared: true,
      upsertSharedCodexAccount: async () => ({ ok: false, reason: 'binary_missing' }),
    },
    fetchImpl: async (url) => {
      if (String(url).includes('/oauth/token')) {
        oauthCalls += 1
        throw new Error('Node must never call /oauth/token when shared kernel is unavailable')
      }
      return { ok: false, status: 401, json: async () => ({}) }
    },
  })
  assert.equal(unavailable.ok, false)
  assert.equal(unavailable.error, 'binary_missing')
  assert.equal(oauthCalls, 0)
  assert.equal(fs.readFileSync(credPath, 'utf8'), beforeRaw)
})

test('Codex default client/catalog version is 0.180.0 and manual user_agent overrides stay effective (#4003)', async (t) => {
  assert.equal(CODEX_APP_VERSION, '0.180.0')
  assert.equal(CODEX_CATALOG_DEFAULT_VERSION, '0.180.0')
  assert.equal(CODEX_USER_AGENT, 'codex_cli_rs/0.180.0 (linux x86_64)')

  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-default-ua-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  const cachePath = path.join(dir, 'catalog.json')
  const offline = async () => {
    throw new Error('offline')
  }

  const resolved = await resolveCodexCatalogVersion({ cachePath, fetchImpl: offline })
  assert.deepEqual(resolved, { ok: true, version: '0.180.0', source: 'default' })

  const seenCatalog = []
  const catalog = await fetchChatgptModelCatalog({
    accessToken: 'tok-pro',
    catalogVersionCachePath: cachePath,
    versionFetchImpl: offline,
    fetchImpl: async (url, init = {}) => {
      seenCatalog.push({ url: String(url), headers: init.headers })
      return {
        ok: true,
        status: 200,
        json: async () => ({ models: [{ slug: 'gpt-6.3-astra', minimal_client_version: '0.180.0' }] }),
      }
    },
  })
  assert.equal(catalog.ok, true)
  assert.deepEqual(catalog.ids, ['gpt-6.3-astra'])
  assert.equal(new URL(seenCatalog[0].url).searchParams.get('client_version'), '0.180.0')
  assert.equal(seenCatalog[0].headers['user-agent'], 'codex_cli_rs/0.180.0 (linux x86_64)')
  assert.equal(seenCatalog[0].headers.version, '0.180.0')

  const oauthAgents = []
  const oauthFetch = async (_url, init = {}) => {
    oauthAgents.push(init.headers?.['user-agent'])
    return {
      ok: true,
      status: 200,
      json: async () => ({ access_token: 'at', refresh_token: 'rt', expires_in: 60 }),
    }
  }
  const autoUa = codexUserAgentOverride({ codex: { user_agent: 'auto' } }) || undefined
  const manualUa = codexUserAgentOverride({ codex: { user_agent: 'codex_cli_rs/0.181.0 (linux x86_64)' } }) || undefined
  await refreshCodexAccessToken({ refreshToken: 'rt', fetchImpl: oauthFetch, userAgent: autoUa })
  await exchangeCodexAuthorizationCode({ code: 'c', codeVerifier: 'v', fetchImpl: oauthFetch, userAgent: autoUa })
  await refreshCodexAccessToken({ refreshToken: 'rt', fetchImpl: oauthFetch, userAgent: manualUa })
  assert.deepEqual(oauthAgents, [
    'codex_cli_rs/0.180.0 (linux x86_64)',
    'codex_cli_rs/0.180.0 (linux x86_64)',
    'codex_cli_rs/0.181.0 (linux x86_64)',
  ])
})

test('handleCodexSearch falls back to codex_cli_rs/0.180.0 (linux x86_64) for user_agent=auto and honors manual override (#4003)', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-search-ua-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  seedCodexVm(root)

  const runSearch = async (userAgentSetting) => {
    const seen = []
    const res = {}
    const logBag = {}
    const stats = { errors: 0, requests: 0, by_route: {} }
    const out = await handleCodexSearch({
      req: { headers: { 'user-agent': 'curl/8.0' }, apiKeyKind: 'user' },
      res,
      body: { model: 'gpt-6.3-astra', query: 'status' },
      logBag,
      stats,
      json: (_r, status, body) => ({ status, body }),
      routing: { codex: { user_agent: userAgentSetting } },
      projectRoot: root,
      schedulerRuntime: createMockSchedulerRuntime({
        nodes: [{ node_type: 'codex_vm', node_id: 'vm-codex-01' }],
      }),
      ops: {
        fetchImpl: async (_url, init = {}) => {
          seen.push(init.headers || {})
          return {
            ok: true,
            status: 200,
            text: async () => JSON.stringify({ results: [] }),
            headers: new Headers(),
          }
        },
      },
    })
    assert.equal(out.status, 200)
    assert.equal(seen.length, 1)
    return seen[0]
  }

  const autoHeaders = await runSearch('auto')
  assert.equal(autoHeaders['user-agent'], 'codex_cli_rs/0.180.0 (linux x86_64)')
  assert.equal(autoHeaders.originator, 'codex_cli_rs')
  assert.equal(autoHeaders.version, '0.180.0')

  const manualHeaders = await runSearch('custom_codex/0.181.0 (darwin arm64)')
  assert.equal(manualHeaders['user-agent'], 'custom_codex/0.181.0 (darwin arm64)')
  assert.equal(manualHeaders.originator, 'custom_codex')
  assert.equal(manualHeaders.version, '0.181.0')
})
