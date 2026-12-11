import { test, before, after } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { handleCodexSearch } from '../../src/lib/protocol/handle-codex.mjs'
import { CODEX_APP_VERSION, CODEX_SEARCH_URL } from '../../src/lib/protocol/codex-models.mjs'
import { readCodexAccounts } from '../../src/lib/vm/codex-slot.mjs'
import { getVm, listVms } from '../../src/lib/vm/vm-registry.mjs'
import { Readable } from 'node:stream'
import { readBody } from '../../src/lib/http/respond.mjs'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'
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
let activeProjectRoot = null
let searchReqSeq = 0

async function syncProjectVms(root) {
  activeProjectRoot = root
  await sharedSchedulerRuntime.syncConfigNow('codex_search_test')
  await sharedSchedulerRuntime.pushTelemetryNow()
  for (const vm of listVms(root)) {
    await sharedSchedulerRuntime.unrestNode(formatNodeKey('codex_vm', vm.id)).catch(() => {})
  }
}

before(async () => {
  const binPath = resolveSchedulerBin()
  assert.ok(binPath, 'kin-scheduler binary must exist for handle-codex-search tests (set KIN_SCHEDULER_BIN)')
  sharedSchedRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'codex-search-rust-sched-'))
  sharedSchedulerRuntime = createSchedulerRuntime({
    cfg: { paths: { data: sharedSchedRoot, project: sharedSchedRoot } },
    getVms: () => (activeProjectRoot ? listVms(activeProjectRoot) : []),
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

function writeGptVm(root, id, account = {}) {
  const dir = path.join(root, 'vms')
  fs.mkdirSync(path.join(dir, id), { recursive: true })
  fs.writeFileSync(
    path.join(dir, `${id}.json`),
    JSON.stringify({ id, name: id, platform: 'openai', family: 'codex', schedulable: true, status: 'running' }),
  )
  fs.writeFileSync(
    path.join(dir, id, 'codex-credentials.json'),
    JSON.stringify({
      accounts: [{ id: `${id}-acc`, access_token: 'at', refresh_token: 'rt', chatgpt_account_id: id, ...account }],
    }),
  )
}

function upstream(status, payload, headers = {}) {
  return { status, headers: new Map(Object.entries(headers)), text: async () => JSON.stringify(payload) }
}

async function search(root, { body, headers = {}, ops = {}, routing = {} } = {}) {
  await syncProjectVms(root)
  const res = { statusCode: 0, body: null, setHeader() {} }
  const logBag = {}
  const stats = { errors: 0, requests: 0, by_route: {} }
  await handleCodexSearch({
    req: { headers: { 'user-agent': 'codex_exec/0.160.1 (Windows 10.0.26100; x86_64)', ...headers } },
    res,
    body: body ?? { id: 'sess-1', model: 'gpt-6.1-sol', commands: { search_query: [{ q: 'vm2api' }] } },
    logBag,
    stats,
    json: (_res, status, payload) => {
      res.statusCode = status
      res.body = payload
      return payload
    },
    routing,
    projectRoot: root,
    ops,
    schedulerRuntime: sharedSchedulerRuntime,
  })
  return { res, logBag, stats }
}

function tempRoot(name) {
  return fs.mkdtempSync(path.join(os.tmpdir(), `kin-codex-search-${name}-`))
}

test('search direct fallback sends the panel User-Agent with its own originator/version, and keeps built-ins for auto', async () => {
  const sentFor = async (name, codex) => {
    const root = tempRoot(name)
    writeGptVm(root, 'vm-gpt-a')
    const calls = []
    await search(root, {
      routing: { codex },
      ops: {
        fetchImpl: async (url, init) => {
          calls.push(init.headers)
          return upstream(200, { output: 'ok', results: [] })
        },
      },
    })
    assert.equal(calls.length, 1)
    return calls[0]
  }
  const panel = await sentFor('ua-panel', { user_agent: 'panel-ua/9.9.9 (x)' })
  assert.equal(panel['user-agent'], 'panel-ua/9.9.9 (x)')
  assert.equal(panel.originator, 'panel-ua')
  assert.equal(panel.version, '9.9.9')
  // No product token: the header still follows the panel, originator/version keep the defaults.
  const bare = await sentFor('ua-bare', { user_agent: 'bare ua' })
  assert.equal(bare['user-agent'], 'bare ua')
  assert.equal(bare.originator, 'codex_cli_rs')
  assert.equal(bare.version, CODEX_APP_VERSION)
  for (const [name, codex] of [
    ['ua-auto', { user_agent: 'auto' }],
    ['ua-unset', {}],
  ]) {
    const sent = await sentFor(name, codex)
    assert.match(sent['user-agent'], /^codex_cli_rs\//)
    assert.equal(sent.originator, 'codex_cli_rs')
    assert.equal(sent.version, CODEX_APP_VERSION)
  }
})

test('search posts to the Codex backend as the slot and returns the backend JSON', async () => {
  const root = tempRoot('ok')
  writeGptVm(root, 'vm-gpt-a')
  const calls = []
  const fetchImpl = async (url, init) => {
    calls.push({ url, init })
    return upstream(200, { output: 'found it', results: [{ type: 'text_result', ref_id: 'turn0search0' }] })
  }
  const { res, logBag, stats } = await search(root, {
    body: {
      id: 'sess-1',
      model: 'gpt-6.1-sol',
      commands: { search_query: [{ q: 'vm2api' }] },
      prompt_cache_key: 'pck',
      prompt_cache_retention: '24h',
      store: false,
    },
    headers: { 'x-codex-turn-metadata': '{"turn_id":"t-1"}', authorization: 'Bearer sk-client' },
    ops: { fetchImpl },
  })
  assert.equal(calls.length, 1)
  assert.equal(calls[0].url, CODEX_SEARCH_URL)
  assert.equal(calls[0].init.method, 'POST')
  const sent = calls[0].init.headers
  assert.equal(sent.authorization, 'Bearer at')
  assert.equal(sent['chatgpt-account-id'], 'vm-gpt-a')
  assert.equal(sent.originator, 'codex_cli_rs')
  assert.match(sent['user-agent'], /^codex_cli_rs\//)
  assert.equal(sent.version, CODEX_APP_VERSION)
  assert.equal(sent['x-codex-turn-metadata'], '{"turn_id":"t-1"}')
  const payload = JSON.parse(calls[0].init.body)
  assert.deepEqual(payload, { id: 'sess-1', model: 'gpt-6.1-sol', commands: { search_query: [{ q: 'vm2api' }] } })
  assert.equal(res.statusCode, 200)
  assert.equal(res.body.output, 'found it')
  assert.equal(logBag.via, 'codex-search')
  assert.equal(logBag.vm_id, 'vm-gpt-a')
  assert.equal(logBag.final_state, 'verified')
  assert.equal(stats.by_route['openai.search'], 1)
  fs.rmSync(root, { recursive: true, force: true })
})

test('search moves to the next GPT slot on a usage-limit 429 and parks the first', async () => {
  const root = tempRoot('failover')
  writeGptVm(root, 'vm-gpt-a')
  writeGptVm(root, 'vm-gpt-b')
  const seen = []
  const fetchImpl = async (_url, init) => {
    const account = init.headers['chatgpt-account-id']
    seen.push(account)
    if (account === 'vm-gpt-a') {
      return upstream(
        429,
        { error: { code: 'usage_limit_reached', message: 'limit' } },
        { 'x-codex-primary-used-percent': '100', 'x-codex-primary-window-minutes': '300' },
      )
    }
    return upstream(200, { output: 'from b' })
  }
  const { res, logBag } = await search(root, { ops: { fetchImpl } })
  assert.equal(res.statusCode, 200)
  assert.equal(res.body.output, 'from b')
  assert.equal(seen.length, 2)
  assert.equal(seen.at(-1), 'vm-gpt-b')
  assert.equal(logBag.attempt_count, 2)
  assert.equal(logBag.vm_id, 'vm-gpt-b')
  assert.ok(getVm(root, seen[0]).codex.extra.codex_limited_until)
  fs.rmSync(root, { recursive: true, force: true })
})

test('search refreshes an expired token once, stores it and retries', async () => {
  const root = tempRoot('refresh')
  writeGptVm(root, 'vm-gpt-a')
  const auths = []
  let refreshes = 0
  const fetchImpl = async (_url, init) => {
    auths.push(init.headers.authorization)
    return init.headers.authorization === 'Bearer at2' ? upstream(200, { output: 'ok' }) : upstream(401, { error: {} })
  }
  const refresh = async ({ refreshToken }) => {
    refreshes += 1
    assert.equal(refreshToken, 'rt')
    return { ok: true, access_token: 'at2', refresh_token: 'rt2' }
  }
  const { res } = await search(root, { ops: { fetchImpl, refresh } })
  assert.equal(res.statusCode, 200)
  assert.equal(refreshes, 1)
  assert.deepEqual(auths, ['Bearer at', 'Bearer at2'])
  const [stored] = readCodexAccounts(root, 'vm-gpt-a')
  assert.equal(stored.access_token, 'at2')
  assert.equal(stored.refresh_token, 'rt2')
  fs.rmSync(root, { recursive: true, force: true })
})

test('search adopts a token the kernel refreshed meanwhile instead of rotating again', async () => {
  const root = tempRoot('kernel-rotated')
  writeGptVm(root, 'vm-gpt-a')
  const file = path.join(root, 'vms', 'vm-gpt-a', 'codex-credentials.json')
  const fetchImpl = async (_url, init) => {
    if (init.headers.authorization === 'Bearer at') {
      // The kernel rotated the refresh token while this request was in flight.
      fs.writeFileSync(
        file,
        JSON.stringify({ accounts: [{ access_token: 'at-k', refresh_token: 'rt-k', chatgpt_account_id: 'vm-gpt-a' }] }),
      )
      return upstream(401, { error: { code: 'invalid_grant' } })
    }
    return upstream(200, { output: 'ok' })
  }
  const refresh = async () => assert.fail('must not spend the rotated refresh token')
  const { res } = await search(root, { ops: { fetchImpl, refresh } })
  assert.equal(res.statusCode, 200)
  assert.equal(readCodexAccounts(root, 'vm-gpt-a')[0].refresh_token, 'rt-k')
  fs.rmSync(root, { recursive: true, force: true })
})

test('search without a model is rejected before any upstream call', async () => {
  const root = tempRoot('no-model')
  writeGptVm(root, 'vm-gpt-a')
  const fetchImpl = async () => assert.fail('no upstream call expected')
  const { res, logBag } = await search(root, { body: { commands: {} }, ops: { fetchImpl } })
  assert.equal(res.statusCode, 400)
  assert.equal(res.body.error.code, 'model_required')
  assert.equal(logBag.error_code, 'model_required')
  fs.rmSync(root, { recursive: true, force: true })
})

test('search passes a backend 404 through without trying other slots', async () => {
  const root = tempRoot('passthrough')
  writeGptVm(root, 'vm-gpt-a')
  writeGptVm(root, 'vm-gpt-b')
  let calls = 0
  const fetchImpl = async () => {
    calls += 1
    return upstream(404, { error: { code: 'not_found', message: 'unknown command' } })
  }
  const { res, logBag } = await search(root, { ops: { fetchImpl } })
  assert.equal(calls, 1)
  assert.equal(res.statusCode, 404)
  assert.equal(res.body.error.code, 'not_found')
  assert.equal(logBag.final_state, 'upstream_error')
  fs.rmSync(root, { recursive: true, force: true })
})

test('the alpha/search route authenticates, logs and reaches the Codex search hop', async () => {
  const root = tempRoot('route')
  writeGptVm(root, 'vm-gpt-a') // no SOCKS5 bound: the hop must stop at proxy_required
  await syncProjectVms(root)
  const rows = []
  const { handleSearch } = createHandleProtocol({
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
    requestLog: {
      start: () => ({ request_id: `req-search-${++searchReqSeq}` }),
      finish: (_ctx, row) => rows.push(row),
    },
    stats: { errors: 0, requests: 0, by_route: {} },
    groupsRepo: { rateMultiplier: () => 1 },
    routingConfig: {},
    schedulerRuntime: sharedSchedulerRuntime,
  })
  const req = Readable.from([Buffer.from('{"model":"gpt-6.1-sol","commands":{"search_query":[{"q":"x"}]}}')])
  req.headers = { 'user-agent': 'codex_exec/0.160.1' }
  const res = {
    statusCode: 0,
    body: null,
    on(event, fn) {
      if (event === 'finish') this.finish = fn
    },
    once() {},
    off() {},
  }
  await handleSearch(req, res, '/v1/alpha/search')
  res.finish()
  assert.equal(res.statusCode, 502)
  assert.equal(res.body.error.code, 'proxy_required')
  assert.equal(rows.length, 1)
  assert.equal(rows[0].protocol, 'openai.search')
  assert.equal(rows[0].via, 'codex-search')
  assert.equal(rows[0].model, 'gpt-6.1-sol')
  assert.equal(rows[0].vm_id, 'vm-gpt-a')
  assert.equal(rows[0].api_key_kind, 'managed')
  fs.rmSync(root, { recursive: true, force: true })
})

test('search parks explicit 401/403 revocation, handles org disable, and rewrites 503->429 unless panelDiagnostics', async () => {
  const root = tempRoot('errors')
  writeGptVm(root, 'vm-gpt-1')
  writeGptVm(root, 'vm-gpt-2')
  writeGptVm(root, 'vm-gpt-3')
  writeGptVm(root, 'vm-gpt-4')
  const responses = [
    upstream(403, { error: { code: 'token_revoked', message: 'Token has been revoked' } }),
    upstream(401, { error: { code: 'invalid_grant', message: 'Token has been revoked' } }),
    upstream(403, { error: { code: 'account_deactivated' } }),
    upstream(200, { output: 'recovered' }),
  ]
  const seen = []
  const fetchImpl = async (_url, init) => {
    const account = init.headers['chatgpt-account-id']
    const idx = seen.length
    seen.push(account)
    return responses[idx] || upstream(200, { output: 'recovered' })
  }
  const { res } = await search(root, { ops: { fetchImpl } })
  assert.equal(res.statusCode, 200)
  assert.equal(res.body.output, 'recovered')
  assert.equal(seen.length, 4)
  assert.equal(getVm(root, seen[0]).unschedulable?.reason, 'oauth_revoked')
  assert.equal(getVm(root, seen[1]).unschedulable?.reason, 'oauth_revoked')
  assert.equal(getVm(root, seen[2]).unschedulable?.reason, 'organization_disabled')

  // 503 rewrite for non-diagnostic clients vs pass-through 503 for master panelDiagnostics
  const root503 = tempRoot('503')
  writeGptVm(root503, 'vm-gpt-only')
  await syncProjectVms(root503)
  const sentHeaders = {}
  const makeRes = () => ({
    statusCode: 0,
    body: null,
    setHeader(k, v) {
      sentHeaders[k] = v
    },
  })
  const rClient = makeRes()
  await handleCodexSearch({
    req: { headers: { 'user-agent': 'codex_exec/0.160.1' }, apiKeyKind: 'managed' },
    res: rClient,
    body: { id: 's1', model: 'gpt-6.1-sol', commands: { search_query: [{ q: 'x' }] } },
    logBag: {},
    stats: { errors: 0, requests: 0, by_route: {} },
    json: (_r, s, b) => ((rClient.statusCode = s), (rClient.body = b)),
    routing: {},
    projectRoot: root503,
    ops: { fetchImpl: async () => upstream(503, { error: { code: 'overloaded', message: 'busy' } }) },
    schedulerRuntime: sharedSchedulerRuntime,
  })
  assert.equal(rClient.statusCode, 429)
  assert.ok(Number(sentHeaders['retry-after']) >= 1)

  const rDiag = makeRes()
  await handleCodexSearch({
    req: { headers: { 'user-agent': 'codex_exec/0.160.1', 'x-kin-vm': 'vm-gpt-only' }, apiKeyKind: 'master' },
    res: rDiag,
    body: { id: 's2', model: 'gpt-6.1-sol', commands: { search_query: [{ q: 'x' }] } },
    logBag: {},
    stats: { errors: 0, requests: 0, by_route: {} },
    json: (_r, s, b) => ((rDiag.statusCode = s), (rDiag.body = b)),
    routing: {},
    projectRoot: root503,
    ops: { fetchImpl: async () => upstream(503, { error: { code: 'overloaded', message: 'busy' } }) },
    schedulerRuntime: sharedSchedulerRuntime,
  })
  assert.equal(rDiag.statusCode, 503)

  fs.rmSync(root, { recursive: true, force: true })
  fs.rmSync(root503, { recursive: true, force: true })
})

test('search routes via ABI 2 shared ops/search with 409 gen retry, 401 reauth_required failover (no RT write), and unknown sent no-failover', async (t) => {
  const http = await import('node:http')
  const root = tempRoot('abi2-shared')
  const sockDir = fs.mkdtempSync(path.join(os.tmpdir(), 'k-cs-'))
  const socketPath = path.join(sockDir, 'shared.sock')
  const token = 'tok-shared-search'
  t.after(() => {
    fs.rmSync(root, { recursive: true, force: true })
    fs.rmSync(sockDir, { recursive: true, force: true })
  })
  writeGptVm(root, 'vm-sh-1')
  writeGptVm(root, 'vm-sh-2')
  const cred1Path = path.join(root, 'vms', 'vm-sh-1', 'codex-credentials.json')
  const cred1Before = fs.readFileSync(cred1Path, 'utf8')

  const calls = []
  let scenario = 'gen_then_ok'
  const server = http.createServer((req, res) => {
    let raw = ''
    req.on('data', (c) => {
      raw += c
    })
    req.on('end', () => {
      assert.equal(req.headers['x-kin-internal-token'], token)
      const body = raw ? JSON.parse(raw) : {}
      const ref = req.url.split('/')[4]
      calls.push({ url: req.url, ref, body })
      if (scenario === 'gen_then_ok' && body.env_generation === 1) {
        res.writeHead(409, { 'content-type': 'application/json', 'x-kin-upstream-sent': '0' })
        res.end(JSON.stringify({ error: { code: 'account_generation_mismatch', message: 'stale' } }))
        return
      }
      if (scenario === 'reauth_failover' && ref === calls.find((c) => c.scenario === 'reauth_first')?.ref) {
        res.writeHead(401, { 'content-type': 'application/json', 'x-kin-upstream-sent': '1' })
        res.end(JSON.stringify({ error: { code: 'reauth_required', message: 'dead grant' } }))
        return
      }
      if (scenario === 'reauth_failover' && calls.filter((c) => c.url.endsWith('/ops/search')).length === 1) {
        calls[calls.length - 1].scenario = 'reauth_first'
        res.writeHead(401, { 'content-type': 'application/json', 'x-kin-upstream-sent': '1' })
        res.end(JSON.stringify({ error: { code: 'reauth_required', message: 'dead grant' } }))
        return
      }
      if (scenario === 'unknown_sent') {
        res.writeHead(502, { 'content-type': 'application/json', 'x-kin-upstream-sent': 'unknown' })
        res.end(JSON.stringify({ error: { code: 'upstream_transport', message: 'reset mid-flight' } }))
        return
      }
      res.writeHead(200, { 'content-type': 'application/json', 'x-kin-upstream-sent': '1' })
      res.end(JSON.stringify({ output: `shared:${ref}` }))
    })
  })
  await new Promise((resolve) => server.listen(socketPath, resolve))
  t.after(() => {
    server.closeAllConnections?.()
    return new Promise((resolve) => server.close(resolve))
  })

  const gens = new Map([
    ['vm-sh-1', 1],
    ['vm-sh-2', 1],
  ])
  const sharedOps = {
    ensureCodexKernel: async (exec) => ({
      ok: true,
      mode: 'shared',
      socketPath,
      token,
      accountRef: exec.vmId,
      envGeneration: gens.get(exec.vmId) || 1,
    }),
    upsertSharedCodexAccount: async (vm) => {
      const next = (gens.get(vm.id) || 1) + 1
      gens.set(vm.id, next)
      return { ok: true, envGeneration: next }
    },
    refresh: async () => assert.fail('ABI 2 shared mode must never invoke Node refresh'),
  }

  // 1. 409 account_generation_mismatch (sent=0) retries once with bumped generation
  const r1 = await search(root, {
    headers: { 'x-codex-turn-metadata': '{"turn_id":"t-sh"}' },
    ops: sharedOps,
  })
  assert.equal(r1.res.statusCode, 200)
  assert.match(r1.res.body.output, /^shared:vm-sh-/)
  assert.equal(calls.length, 2)
  assert.equal(calls[0].body.env_generation, 1)
  assert.equal(calls[1].body.env_generation, 2)
  assert.equal(calls[1].body.headers['x-codex-turn-metadata'], '{"turn_id":"t-sh"}')

  // 2. 401 reauth_required marks first slot oauth_revoked and fails over to second slot
  calls.length = 0
  gens.set('vm-sh-1', 2)
  gens.set('vm-sh-2', 2)
  scenario = 'reauth_failover'
  const r2 = await search(root, { ops: sharedOps })
  assert.equal(r2.res.statusCode, 200)
  assert.equal(calls.length, 2)
  assert.notEqual(calls[0].ref, calls[1].ref)
  assert.equal(getVm(root, calls[0].ref).unschedulable?.reason, 'oauth_revoked')
  assert.equal(fs.readFileSync(cred1Path, 'utf8'), cred1Before)

  // 3. x-kin-upstream-sent: unknown must NOT fail over to another slot
  const rootUnk = tempRoot('abi2-unk')
  t.after(() => fs.rmSync(rootUnk, { recursive: true, force: true }))
  writeGptVm(rootUnk, 'vm-u-1')
  writeGptVm(rootUnk, 'vm-u-2')
  calls.length = 0
  scenario = 'unknown_sent'
  const r3 = await search(rootUnk, {
    ops: {
      ensureCodexKernel: async (exec) => ({
        ok: true,
        mode: 'shared',
        socketPath,
        token,
        accountRef: exec.vmId,
        envGeneration: 2,
      }),
    },
  })
  assert.equal(r3.res.statusCode, 502)
  assert.equal(calls.length, 1, 'x-kin-upstream-sent=unknown must never fail over')
})
