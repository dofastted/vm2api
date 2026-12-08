import { test, before, after, beforeEach, afterEach } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { Readable } from 'node:stream'
import { handleCodexImages } from '../../src/lib/protocol/handle-codex.mjs'
import { CODEX_IMAGE_EDITS_URL, CODEX_IMAGE_GENERATIONS_URL } from '../../src/lib/protocol/codex-models.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { loadGptModelPolicy, saveGptModelPolicy } from '../../src/lib/protocol/gpt-model-policy.mjs'
import { readBody } from '../../src/lib/http/respond.mjs'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'
import { gatewayModelCatalog } from '../../src/lib/protocol/models.mjs'
import { getVm, listVms } from '../../src/lib/vm/vm-registry.mjs'
import { createSchedulerRuntime, formatNodeKey } from '../../src/lib/scheduler/scheduler-runtime.mjs'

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

let sharedSchedRoot = null
let sharedSchedulerRuntime = null
let imgReqSeq = 0

async function syncProjectVms() {
  await sharedSchedulerRuntime.syncConfigNow('codex_images_test')
  await sharedSchedulerRuntime.pushTelemetryNow()
  if (root) {
    for (const vm of listVms(root)) {
      await sharedSchedulerRuntime.unrestNode(formatNodeKey('codex_vm', vm.id)).catch(() => {})
    }
  }
}

before(async () => {
  const binPath = resolveSchedulerBin()
  assert.ok(binPath, 'kin-scheduler binary must exist for handle-codex-images tests (set KIN_SCHEDULER_BIN)')
  sharedSchedRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'codex-images-rust-sched-'))
  sharedSchedulerRuntime = createSchedulerRuntime({
    cfg: { paths: { data: sharedSchedRoot, project: sharedSchedRoot } },
    getVms: () => (root && fs.existsSync(root) ? listVms(root) : []),
    getRoutingConfig: () => ({}),
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath,
      socketPath: path.join(sharedSchedRoot, 'run', 'scheduler.sock'),
      tokenPath: path.join(sharedSchedRoot, 'run', 'scheduler.token'),
      capFile: path.join(sharedSchedRoot, 'run', 'scheduler.cap.json'),
      manageProcess: true,
    },
  })
  await sharedSchedulerRuntime.start({ waitMs: 5_000, startLoops: false })
})

after(async () => {
  if (sharedSchedulerRuntime) {
    await sharedSchedulerRuntime.shutdown({ drain: false, stopProcess: true })
    sharedSchedulerRuntime = null
  }
  if (sharedSchedRoot) {
    fs.rmSync(sharedSchedRoot, { recursive: true, force: true })
    sharedSchedRoot = null
  }
})

const USAGE = {
  input_tokens: 300,
  input_tokens_details: { text_tokens: 100, image_tokens: 200 },
  output_tokens: 1000,
  total_tokens: 1300,
}
const PNG = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 7, 7])

let root

function writeGptVm(id, { plan = null, account = {} } = {}) {
  const dir = path.join(root, 'vms')
  fs.mkdirSync(path.join(dir, id), { recursive: true })
  const vm = { id, name: id, platform: 'openai', family: 'codex', schedulable: true, status: 'running' }
  if (plan) vm.codex = { plan_type: plan }
  fs.writeFileSync(path.join(dir, `${id}.json`), JSON.stringify(vm))
  fs.writeFileSync(
    path.join(dir, id, 'codex-credentials.json'),
    JSON.stringify({
      accounts: [{ id: `${id}-acc`, access_token: 'at', refresh_token: 'rt', chatgpt_account_id: id, ...account }],
    }),
  )
}

function upstream(status, payload, { raw = null } = {}) {
  return { status, headers: new Map(), text: async () => raw ?? JSON.stringify(payload) }
}

async function images({ kind = 'generations', body, headers = {}, ops = {} } = {}) {
  await syncProjectVms()
  const res = { statusCode: 0, body: null, setHeader() {} }
  const logBag = {}
  const stats = { errors: 0, requests: 0, by_route: {} }
  await handleCodexImages({
    req: { headers: { 'user-agent': 'codex_exec/0.163.0', ...headers } },
    res,
    kind,
    body: body ?? { model: 'gpt-image-2.5-flare', prompt: 'a cat', size: '1024x1024' },
    logBag,
    stats,
    json: (_res, status, payload) => {
      res.statusCode = status
      res.body = payload
      return payload
    },
    routing: {},
    projectRoot: root,
    ops,
    schedulerRuntime: sharedSchedulerRuntime,
  })
  return { res, logBag, stats }
}

let databaseFixture
beforeEach(async () => {
  databaseFixture = await openTestDatabase({ global: true })
  loadGptModelPolicy({ force: true })
  root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-images-'))
})

afterEach(async () => {
  await databaseFixture.close()
  loadGptModelPolicy({ force: true })
  fs.rmSync(root, { recursive: true, force: true })
})

test('generations posts the JSON body to the Codex Images endpoint as the slot', async () => {
  writeGptVm('vm-a')
  const calls = []
  const fetchImpl = async (url, init) => {
    calls.push({ url, init })
    return upstream(200, { created: 1, data: [{ b64_json: 'aGk=' }], usage: USAGE })
  }
  const { res, logBag, stats } = await images({
    headers: {
      authorization: 'Bearer sk-client',
      'x-codex-turn-metadata': '{"turn_id":"t-1"}',
      'x-codex-image-turn-id': 'img-1',
      'x-codex-turn-state': 'state-from-another-account',
    },
    ops: { fetchImpl },
  })
  assert.equal(calls.length, 1)
  assert.equal(calls[0].url, CODEX_IMAGE_GENERATIONS_URL)
  const sent = calls[0].init.headers
  assert.equal(sent.authorization, 'Bearer at')
  assert.equal(sent['chatgpt-account-id'], 'vm-a')
  assert.equal(sent.originator, 'codex_cli_rs')
  assert.equal(sent['x-codex-turn-metadata'], '{"turn_id":"t-1"}')
  assert.equal(sent['x-codex-image-turn-id'], 'img-1')
  assert.equal(sent['x-codex-turn-state'], undefined)
  assert.deepEqual(JSON.parse(calls[0].init.body), { model: 'gpt-image-2.5-flare', prompt: 'a cat', size: '1024x1024' })
  assert.equal(res.statusCode, 200)
  assert.equal(res.body.data[0].b64_json, 'aGk=')
  assert.equal(logBag.via, 'codex-images')
  assert.equal(logBag.vm_id, 'vm-a')
  assert.equal(logBag.final_state, 'verified')
  assert.equal(logBag.image_model, 'gpt-image-2.5-flare')
  assert.deepEqual(logBag.image_usage, USAGE)
  assert.equal(stats.by_route['openai.images'], 1)
})

test('edits go to the edits endpoint', async () => {
  writeGptVm('vm-a')
  const urls = []
  await images({
    kind: 'edits',
    body: { model: 'gpt-image-2.5-sunburst', prompt: 'x', images: [{ image_url: 'data:image/png;base64,AA==' }] },
    ops: { fetchImpl: async (url) => (urls.push(url), upstream(200, { data: [] })) },
  })
  assert.deepEqual(urls, [CODEX_IMAGE_EDITS_URL])
})

test('Free-plan slots never take an Images call', async () => {
  writeGptVm('vm-free', { plan: 'free' })
  writeGptVm('vm-plus', { account: { chatgpt_plan_type: 'plus' } })
  const seen = []
  const { res } = await images({
    ops: {
      fetchImpl: async (_url, init) => (seen.push(init.headers['chatgpt-account-id']), upstream(200, { data: [] })),
    },
  })
  assert.equal(res.statusCode, 200)
  assert.deepEqual(seen, ['vm-plus'])
})

test('only Free slots → a clear 403 without waiting or calling upstream', async () => {
  writeGptVm('vm-free', { account: { chatgpt_plan_type: 'FREE' } })
  let calls = 0
  const { res, logBag } = await images({ ops: { fetchImpl: async () => (calls++, upstream(200, {})) } })
  assert.equal(res.statusCode, 403)
  assert.equal(res.body.error.code, 'image_generation_unavailable')
  assert.equal(logBag.error_code, 'image_generation_unavailable')
  assert.equal(calls, 0)
})

test('a disabled image model is refused before any slot is used', async () => {
  writeGptVm('vm-a')
  saveGptModelPolicy({ image_tools: { 'gpt-image-2.5-sunburst': { enabled: false } } })
  let calls = 0
  const { res } = await images({
    body: { model: 'gpt-image-2.5-sunburst-2026-09-08', prompt: 'x' },
    ops: { fetchImpl: async () => (calls++, upstream(200, {})) },
  })
  assert.equal(res.statusCode, 400)
  assert.equal(res.body.error.code, 'model_disabled')
  assert.equal(calls, 0)
})

test('GPT Image 2 exposure and snapshot invocation follow its saved policy', async () => {
  writeGptVm('vm-a')
  const listed = () => gatewayModelCatalog({ groupType: 'openai' }).data.some((m) => m.id === 'gpt-image-2')
  let calls = 0
  const invoke = () =>
    images({
      body: { model: 'gpt-image-2-2026-04-21', prompt: 'a lighthouse' },
      ops: {
        fetchImpl: async () => {
          calls++
          return upstream(200, { data: [{ b64_json: 'AAEC' }], usage: USAGE })
        },
      },
    })
  saveGptModelPolicy({ image_tools: { 'gpt-image-2': { enabled: false } } })
  assert.equal(listed(), false)
  assert.equal((await invoke()).res.body.error.code, 'model_disabled')
  assert.equal(calls, 0)
  saveGptModelPolicy({ image_tools: { 'gpt-image-2': { enabled: true } } })
  assert.equal(listed(), true)
  const result = await invoke()
  assert.equal(result.res.statusCode, 200)
  assert.equal(result.res.body.data[0].b64_json, 'AAEC')
  assert.equal(result.logBag.image_model, 'gpt-image-2')
  assert.deepEqual(result.logBag.image_usage, USAGE)
})

test('a missing or unknown model reaches the upstream unchanged', async () => {
  writeGptVm('vm-a')
  for (const body of [{ prompt: 'x' }, { model: 'gpt-image-9', prompt: 'x' }]) {
    const sent = []
    const { res } = await images({
      body,
      ops: { fetchImpl: async (_u, init) => (sent.push(JSON.parse(init.body)), upstream(200, {})) },
    })
    assert.equal(res.statusCode, 200)
    assert.deepEqual(sent, [body])
  }
})

test('a 429 moves to the next slot', async () => {
  writeGptVm('vm-a')
  writeGptVm('vm-b')
  const seen = []
  const { res } = await images({
    ops: {
      fetchImpl: async (_url, init) => {
        const id = init.headers['chatgpt-account-id']
        seen.push(id)
        return seen.length === 1
          ? upstream(429, { error: { code: 'usage_limit_reached' } })
          : upstream(200, { data: [] })
      },
    },
  })
  assert.equal(res.statusCode, 200)
  assert.equal(seen.length, 2)
  assert.notEqual(seen[0], seen[1])
})

test('a 401 refreshes the token once and retries on the same slot', async () => {
  writeGptVm('vm-a')
  const auth = []
  const { res } = await images({
    ops: {
      refresh: async () => ({ ok: true, access_token: 'at-new', refresh_token: 'rt-new' }),
      fetchImpl: async (_url, init) => {
        auth.push(init.headers.authorization)
        return auth.length === 1 ? upstream(401, { error: { code: 'token_expired' } }) : upstream(200, { data: [] })
      },
    },
  })
  assert.equal(res.statusCode, 200)
  assert.deepEqual(auth, ['Bearer at', 'Bearer at-new'])
})

test('x-codex-image-turn-id keeps an edit turn on the slot that served it', async () => {
  writeGptVm('vm-a')
  writeGptVm('vm-b')
  const seen = []
  const fetchImpl = async (_url, init) => (seen.push(init.headers['chatgpt-account-id']), upstream(200, { data: [] }))
  const headers = { 'x-codex-image-turn-id': 'img-turn-7' }
  for (let i = 0; i < 4; i++) await images({ headers, ops: { fetchImpl } })
  assert.equal(new Set(seen).size, 1)
})

test('a non-JSON upstream answer is a 502, and upstream errors pass through', async () => {
  writeGptVm('vm-a')
  const bad = await images({ ops: { fetchImpl: async () => upstream(200, null, { raw: '<html>' }) } })
  assert.equal(bad.res.statusCode, 502)
  assert.equal(bad.res.body.error.code, 'upstream_invalid_body')
  const rejected = await images({
    ops: { fetchImpl: async () => upstream(400, { error: { code: 'moderation_blocked', message: 'no' } }) },
  })
  assert.equal(rejected.res.statusCode, 400)
  assert.equal(rejected.res.body.error.code, 'moderation_blocked')
  assert.equal(rejected.logBag.final_state, 'upstream_error')
})

function protocolHarness(rows, { apiKeyStore = null } = {}) {
  return createHandleProtocol({
    apiKeyStore,
    cfg: { limits: { max_body_bytes: 1 << 20 }, rewrite: { enabled: false }, paths: { project: root } },
    json(res, status, body) {
      res.statusCode = status
      res.body = body
    },
    readBody,
    requireAuth: (req) => {
      req.apiKeyKind = 'managed'
      return true
    },
    requestLog: { start: () => ({ request_id: `req-img-${++imgReqSeq}` }), finish: (_ctx, row) => rows.push(row) },
    stats: { errors: 0, requests: 0, by_route: {} },
    groupsRepo: { rateMultiplier: () => 1 },
    routingConfig: {},
    schedulerRuntime: sharedSchedulerRuntime,
  })
}

function fakeRes() {
  return {
    statusCode: 0,
    body: null,
    on(event, fn) {
      if (event === 'finish') this.finish = fn
    },
    once() {},
    off() {},
  }
}

test('the images route converts a multipart edit and logs without base64', async () => {
  writeGptVm('vm-a') // no SOCKS5 bound: the hop stops at proxy_required after conversion
  await syncProjectVms()
  const rows = []
  const { handleImages } = protocolHarness(rows)
  const form = new FormData()
  form.append('model', 'gpt-image-2.5-flare')
  form.append('prompt', 'make it night')
  form.append('image[]', new Blob([PNG]), 'a.png')
  const encoded = new Request('http://local/', { method: 'POST', body: form })
  const req = Readable.from([Buffer.from(await encoded.arrayBuffer())])
  req.headers = { 'content-type': encoded.headers.get('content-type'), 'user-agent': 'codex_exec/0.163.0' }
  const res = fakeRes()
  await handleImages(req, res, '/v1/images/edits', 'edits')
  res.finish()
  assert.equal(res.statusCode, 502)
  assert.equal(res.body.error.code, 'proxy_required')
  assert.equal(rows.length, 1)
  assert.equal(rows[0].protocol, 'openai.images')
  assert.equal(rows[0].via, 'codex-images')
  assert.equal(rows[0].model, 'gpt-image-2.5-flare')
  assert.doesNotMatch(JSON.stringify(rows[0].inbound_summary), /base64/)
})

test('the images route rejects a broken multipart edit as a 400', async () => {
  const rows = []
  const { handleImages } = protocolHarness(rows)
  const req = Readable.from([Buffer.from('--x\r\nnope')])
  req.headers = { 'content-type': 'multipart/form-data; boundary=x' }
  const res = fakeRes()
  await handleImages(req, res, '/v1/images/edits', 'edits')
  res.finish()
  assert.equal(res.statusCode, 400)
  assert.equal(res.body.error.code, 'invalid_image_edit')
  assert.equal(rows[0].error_code, 'invalid_image_edit')
})

test('the images route picks slots by the key owner role, like search', async () => {
  writeGptVm('vm-platform')
  writeGptVm('vm-tenant')
  const file = path.join(root, 'vms', 'vm-tenant.json')
  fs.writeFileSync(file, JSON.stringify({ ...JSON.parse(fs.readFileSync(file, 'utf8')), owner_user_id: 'u1' }))
  await syncProjectVms()
  const roles = { a1: 'admin', u1: 'user' }
  const apiKeyStore = {
    users: { getById: (id) => ({ id, role: roles[id] }) },
    acquire: () => ({ ok: true }),
    release() {},
  }
  const run = async (userId) => {
    const rows = []
    const { handleImages } = protocolHarness(rows, { apiKeyStore })
    const req = Readable.from([Buffer.from('{"model":"gpt-image-2.5-flare","prompt":"x"}')])
    req.headers = { 'content-type': 'application/json' }
    req.apiKeyRecord = { id: `key-${userId}`, user_id: userId }
    const res = fakeRes()
    await handleImages(req, res, '/v1/images/generations', 'generations')
    res.finish()
    return rows[0]
  }
  assert.equal((await run('a1')).vm_id, 'vm-platform')
  assert.equal((await run('u1')).vm_id, 'vm-tenant')
})

test('the images route reads JSON generations', async () => {
  writeGptVm('vm-a')
  await syncProjectVms()
  const rows = []
  const { handleImages } = protocolHarness(rows)
  const req = Readable.from([Buffer.from('{"model":"gpt-image-2.5-flare","prompt":"x"}')])
  req.headers = { 'content-type': 'application/json' }
  const res = fakeRes()
  await handleImages(req, res, '/v1/images/generations', 'generations')
  res.finish()
  assert.equal(res.body.error.code, 'proxy_required')
  assert.equal(rows[0].model, 'gpt-image-2.5-flare')
})

test('generations supports gpt-image-2.6-flare and gpt-image-2.6-sunburst', async () => {
  writeGptVm('vm-a')
  const calls = []
  const fetchImpl = async (url, init) => {
    calls.push({ url, init })
    return upstream(200, { created: 1, data: [{ b64_json: 'aGk=' }], usage: USAGE })
  }
  for (const model of ['gpt-image-2.6-flare', 'gpt-image-2.6-sunburst']) {
    const { res, logBag } = await images({
      body: { model, prompt: 'a beautiful mountain' },
      ops: { fetchImpl },
    })
    assert.equal(res.statusCode, 200)
    assert.equal(logBag.image_model, model)
  }
})

test('images parks explicit 401/403 revocation, handles org disable, and rewrites 503->429 unless panelDiagnostics', async () => {
  writeGptVm('vm-1')
  writeGptVm('vm-2')
  writeGptVm('vm-3')
  writeGptVm('vm-4')
  const responses = [
    upstream(403, { error: { code: 'token_revoked', message: 'Token has been revoked' } }),
    upstream(401, { error: { code: 'invalid_grant', message: 'Token has been revoked' } }),
    upstream(403, { error: { code: 'workspace_deactivated' } }),
    upstream(200, { created: 1, data: [] }),
  ]
  const seen = []
  const fetchImpl = async (_url, init) => {
    const id = init.headers['chatgpt-account-id']
    const idx = seen.length
    seen.push(id)
    return responses[idx] || upstream(200, { created: 1, data: [] })
  }
  const { res } = await images({ ops: { fetchImpl } })
  // The endpoint must stop at the three-account cap even though a fourth slot would succeed.
  assert.equal(res.statusCode, 403)
  assert.equal(res.body.error.code, 'workspace_deactivated')
  assert.equal(new Set(seen).size, 3)
  assert.equal(seen.length, 3)
  assert.equal(getVm(root, seen[0]).unschedulable?.reason, 'oauth_revoked')
  assert.equal(getVm(root, seen[1]).unschedulable?.reason, 'oauth_revoked')
  assert.equal(getVm(root, seen[2]).unschedulable?.reason, 'organization_disabled')

  // Reset to a single 503 slot to test client 503->429 rewrite vs master panelDiagnostics=true
  for (const id of ['vm-1', 'vm-2', 'vm-3', 'vm-4']) {
    fs.rmSync(path.join(root, 'vms', `${id}.json`), { force: true })
    fs.rmSync(path.join(root, 'vms', id), { recursive: true, force: true })
  }
  writeGptVm('vm-503')
  await syncProjectVms()
  const hdrs = {}
  const clientRes = {
    statusCode: 0,
    body: null,
    setHeader(k, v) {
      hdrs[k] = v
    },
  }
  await handleCodexImages({
    req: { headers: { 'user-agent': 'codex_exec/0.163.0' }, apiKeyKind: 'managed' },
    res: clientRes,
    kind: 'generations',
    body: { model: 'gpt-image-2.5-flare', prompt: 'a cat', size: '1024x1024' },
    logBag: {},
    stats: { errors: 0, requests: 0, by_route: {} },
    json: (_r, s, b) => ((clientRes.statusCode = s), (clientRes.body = b)),
    routing: {},
    projectRoot: root,
    ops: { fetchImpl: async () => upstream(503, { error: { code: 'overloaded', message: 'busy' } }) },
    schedulerRuntime: sharedSchedulerRuntime,
  })
  assert.equal(clientRes.statusCode, 429)
  assert.ok(Number(hdrs['retry-after']) >= 1)

  const diagRes = { statusCode: 0, body: null, setHeader() {} }
  await handleCodexImages({
    req: { headers: { 'user-agent': 'codex_exec/0.163.0', 'x-kin-vm': 'vm-503' }, apiKeyKind: 'master' },
    res: diagRes,
    kind: 'generations',
    body: { model: 'gpt-image-2.5-flare', prompt: 'a cat', size: '1024x1024' },
    logBag: {},
    stats: { errors: 0, requests: 0, by_route: {} },
    json: (_r, s, b) => ((diagRes.statusCode = s), (diagRes.body = b)),
    routing: {},
    projectRoot: root,
    ops: { fetchImpl: async () => upstream(503, { error: { code: 'overloaded', message: 'busy' } }) },
    schedulerRuntime: sharedSchedulerRuntime,
  })
  assert.equal(diagRes.statusCode, 503)
})

test('images routes generations and edits via ABI 2 shared ops, preserves Free-plan exclusion and parks 401 reauth_required', async (t) => {
  const http = await import('node:http')
  const sockDir = fs.mkdtempSync(path.join(os.tmpdir(), 'k-ci-'))
  const socketPath = path.join(sockDir, 'shared.sock')
  const token = 'tok-shared-images'
  t.after(() => fs.rmSync(sockDir, { recursive: true, force: true }))

  writeGptVm('vm-free', { plan: 'free' })
  writeGptVm('vm-plus-1', { account: { chatgpt_plan_type: 'plus' } })
  writeGptVm('vm-plus-2', { account: { chatgpt_plan_type: 'plus' } })

  const calls = []
  let failFirstReauth = false
  const server = http.createServer((req, res) => {
    let raw = ''
    req.on('data', (c) => {
      raw += c
    })
    req.on('end', () => {
      assert.equal(req.headers['x-kin-internal-token'], token)
      const body = raw ? JSON.parse(raw) : {}
      const parts = req.url.split('/')
      const ref = parts[4]
      const op = parts[6]
      calls.push({ ref, op, body })
      if (failFirstReauth && calls.length === 1) {
        res.writeHead(401, { 'content-type': 'application/json', 'x-kin-upstream-sent': '1' })
        res.end(JSON.stringify({ error: { code: 'reauth_required', message: 'revoked' } }))
        return
      }
      res.writeHead(200, { 'content-type': 'application/json', 'x-kin-upstream-sent': '1' })
      res.end(JSON.stringify({ created: 1, data: [{ b64_json: 'aGk=' }], usage: USAGE }))
    })
  })
  await new Promise((resolve) => server.listen(socketPath, resolve))
  t.after(() => {
    server.closeAllConnections?.()
    return new Promise((resolve) => server.close(resolve))
  })

  const sharedOps = {
    ensureCodexKernel: async (exec) => ({
      ok: true,
      mode: 'shared',
      socketPath,
      token,
      accountRef: exec.vmId,
      envGeneration: 3,
    }),
    refresh: async () => assert.fail('ABI 2 shared images must never call Node refresh'),
  }

  // 1. Generations -> ops/images_generate, never picks vm-free
  const gen = await images({
    headers: { 'x-codex-image-turn-id': 'img-sh-1', 'x-codex-turn-metadata': '{"turn_id":"t-img"}' },
    ops: sharedOps,
  })
  assert.equal(gen.res.statusCode, 200)
  assert.equal(calls.length, 1)
  assert.notEqual(calls[0].ref, 'vm-free')
  assert.equal(calls[0].op, 'images_generate')
  assert.equal(calls[0].body.env_generation, 3)
  assert.equal(calls[0].body.headers['x-codex-image-turn-id'], 'img-sh-1')
  assert.deepEqual(gen.logBag.image_usage, USAGE)

  // 2. Edits -> ops/images_edit
  calls.length = 0
  const edit = await images({
    kind: 'edits',
    body: { model: 'gpt-image-2.5-sunburst', prompt: 'night', images: [{ image_url: 'data:image/png;base64,AA==' }] },
    ops: sharedOps,
  })
  assert.equal(edit.res.statusCode, 200)
  assert.equal(calls.length, 1)
  assert.equal(calls[0].op, 'images_edit')

  // 3. 401 reauth_required parks first slot and fails over to second paid slot
  calls.length = 0
  failFirstReauth = true
  const recovered = await images({ ops: sharedOps })
  assert.equal(recovered.res.statusCode, 200)
  assert.equal(calls.length, 2)
  assert.notEqual(calls[0].ref, calls[1].ref)
  assert.notEqual(calls[1].ref, 'vm-free')
  assert.equal(getVm(root, calls[0].ref).unschedulable?.reason, 'oauth_revoked')
})
