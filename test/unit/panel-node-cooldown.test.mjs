import assert from 'node:assert/strict'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { buildVmDetail, buildVmList } from '../../src/lib/admin/panel-api.mjs'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { runVmTestChat } from '../../src/lib/admin/vm-test-chat.mjs'
import { closeCacheRuntime, initCacheRuntime } from '../../src/lib/cache/index.mjs'
import { SchedulerPoolsRepo } from '../../src/lib/db/repos/scheduler-pools-repo.mjs'
import { needsStaleCodexCreditsRefresh } from '../../src/lib/oauth/openai-quota.mjs'
import { PoolScheduler } from '../../src/lib/pool/pool-scheduler.mjs'
import { handleCodexSearch } from '../../src/lib/protocol/handle-codex.mjs'
import { SchedulerRuntime } from '../../src/lib/scheduler/scheduler-runtime.mjs'

const PERMANENT_MS = 8e15

function tmpDir(prefix = 'kin-node-cooldown-') {
  return fs.mkdtempSync(path.join(os.tmpdir(), prefix))
}

function fakeQuota() {
  return {
    config: { safety_ratio: 0.95 },
    snapshot: () => ({ accounts: [], safety_ratio: 0.95 }),
  }
}

function writeVm(project, rec) {
  const dir = path.join(project, 'vms')
  fs.mkdirSync(dir, { recursive: true })
  fs.writeFileSync(path.join(dir, `${rec.id}.json`), JSON.stringify(rec, null, 2))
}

function makeRuntime(t) {
  const dir = tmpDir()
  const apiKeyStore = new ApiKeyStore({ dataDir: dir })
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  const repo = new SchedulerPoolsRepo(apiKeyStore.db)
  const runtime = new SchedulerRuntime({
    cfg: { paths: { project: dir, data: dir } },
    apiKeyStore,
    getDb: () => apiKeyStore.db,
    telemetryIntervalMs: 0,
  })
  return { runtime, repo }
}

function penalty(repo, over = {}) {
  repo.upsertNodePenalty({
    node_type: 'claude_vm',
    node_id: 'vm-06',
    model_scope: '*',
    reason: 'content_filter_refusal',
    cooldown_until_ms: Date.now() + 225_000,
    ladder_step: 1,
    ...over,
  })
}

test('activeNodePenalties returns timed node-level cooldowns of Claude slots only', (t) => {
  const { runtime, repo } = makeRuntime(t)
  const now = Date.now()
  penalty(repo)
  penalty(repo, { node_id: 'vm-model', model_scope: 'claude-opus-5' })
  penalty(repo, { node_id: 'vm-forever', cooldown_until_ms: PERMANENT_MS })
  penalty(repo, { node_id: 'vm-expired', cooldown_until_ms: now - 1000 })
  penalty(repo, { node_type: 'gemini_env', node_id: 'gem-1' })

  const found = runtime.activeNodePenalties(now)
  assert.deepEqual([...found.keys()], ['vm-06'])
  assert.equal(found.get('vm-06').reason, 'content_filter_refusal')
  assert.ok(found.get('vm-06').until > now)
})

test('activeNodePenalties is empty without a database', () => {
  const runtime = new SchedulerRuntime({ cfg: {}, getDb: () => null, telemetryIntervalMs: 0 })
  assert.equal(runtime.activeNodePenalties().size, 0)
})

test('PoolScheduler.nodePenalties delegates to the runtime and tolerates its absence', () => {
  const until = Date.now() + 60_000
  const ps = Object.create(PoolScheduler.prototype)
  ps.schedulerRuntime = { activeNodePenalties: () => new Map([['vm-06', { until, reason: 'x' }]]) }
  assert.equal(ps.nodePenalties().get('vm-06').until, until)
  ps.schedulerRuntime = null
  assert.equal(ps.nodePenalties().size, 0)
})

test('vm list and detail show a Rust node_cooldown as cooling, not available', async () => {
  const project = tmpDir()
  fs.mkdirSync(path.join(project, 'data'), { recursive: true })
  writeVm(project, {
    id: 'vm-06',
    status: 'running',
    schedulable: true,
    claude: { has_access: true, has_refresh: true },
  })
  writeVm(project, {
    id: 'vm-07',
    status: 'running',
    schedulable: true,
    claude: { has_access: true, has_refresh: true },
  })
  const cfg = { paths: { project }, rewrite: { enabled: false }, base_url: 'http://127.0.0.1' }
  const until = Date.now() + 225_000
  const poolScheduler = {
    snapshot: () => ({}),
    nodePenalties: () => new Map([['vm-06', { until, reason: 'content_filter_refusal', ladder_step: 1 }]]),
  }

  const listed = await buildVmList({ cfg, accountQuota: fakeQuota(), routingConfig: {}, poolScheduler })
  const cooling = listed.data.items.find((item) => item.id === 'vm-06')
  const healthy = listed.data.items.find((item) => item.id === 'vm-07')

  assert.equal(cooling.cooldown_until, until)
  assert.match(cooling.cooldown_reason, /^node_cooldown:content_filter_refusal$/)
  assert.equal(cooling.node_cooldown.reason, 'content_filter_refusal')
  assert.ok(cooling.node_cooldown.left_ms > 0 && cooling.node_cooldown.left_ms <= 225_000)
  assert.equal(cooling.availability.key, 'cool')
  assert.equal(cooling.availability.accept, false)

  assert.equal(healthy.node_cooldown, null)
  assert.notEqual(healthy.availability.key, 'cool')

  const detail = await buildVmDetail({ cfg, accountQuota: fakeQuota(), id: 'vm-06', poolScheduler })
  assert.equal(detail.data.vm.node_cooldown.reason, 'content_filter_refusal')
  assert.equal(detail.data.vm.availability.key, 'cool')
})

test('vm list without a scheduler penalty source is unchanged', async () => {
  const project = tmpDir()
  fs.mkdirSync(path.join(project, 'data'), { recursive: true })
  writeVm(project, {
    id: 'vm-08',
    status: 'running',
    schedulable: true,
    claude: { has_access: true, has_refresh: true },
  })
  const cfg = { paths: { project }, rewrite: { enabled: false }, base_url: 'http://127.0.0.1' }
  const listed = await buildVmList({ cfg, accountQuota: fakeQuota(), routingConfig: {} })
  const vm = listed.data.items.find((item) => item.id === 'vm-08')
  assert.equal(vm.node_cooldown, null)
  assert.equal(vm.cooldown_until, null)
})

async function startBusyServer(t) {
  const calls = []
  const server = http.createServer(async (req, res) => {
    for await (const _ of req) {
      // drain
    }
    calls.push({ url: req.url, vm: req.headers['x-kin-vm'] })
    res.writeHead(529, { 'content-type': 'application/json' })
    res.end(
      JSON.stringify({
        type: 'error',
        error: {
          type: 'overloaded_error',
          code: 'upstream_overloaded',
          message: 'pinned node claude_vm:vm-06 is busy',
        },
      }),
    )
  })
  await new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(0, '127.0.0.1', resolve)
  })
  t.after(() => new Promise((resolve) => server.close(resolve)))
  return { baseUrl: `http://127.0.0.1:${server.address().port}`, calls }
}

function seedChatVm(project) {
  writeVm(project, {
    id: 'vm-06',
    name: 'vm-06',
    status: 'running',
    schedulable: true,
    proxy_cli_enabled: true,
    proxy: { id: 'proxy-vm-06', url: 'socks5h://127.0.0.1:1080', host: '127.0.0.1', port: 1080 },
    claude: {
      access_token: 'sk-ant-oat01-test',
      refresh_token: 'sk-ant-ort01-test',
      expires_at: Math.floor(Date.now() / 1000) + 3600,
      account_uuid: 'acct-test',
    },
  })
  fs.mkdirSync(path.join(project, 'src/config'), { recursive: true })
  fs.writeFileSync(path.join(project, 'src/config/routing.json'), JSON.stringify({}))
}

test('test-chat reports node_cooldown instead of a generic pinned-node-busy overload', async (t) => {
  const project = tmpDir()
  t.after(() => fs.rmSync(project, { recursive: true, force: true }))
  seedChatVm(project)
  const { baseUrl, calls } = await startBusyServer(t)

  const run = (nodePenalty) =>
    runVmTestChat({
      projectRoot: project,
      vmId: 'vm-06',
      model: 'claude-haiku-4-5',
      prompt: 'hi',
      max_tokens: 16,
      baseUrl,
      apiKey: 'k',
      nodePenalty,
    })

  const cooled = await run({ until: Date.now() + 125_000, reason: 'content_filter_refusal' })
  assert.equal(calls.length, 1)
  assert.equal(calls[0].vm, 'vm-06')
  assert.equal(cooled.ok, false)
  assert.equal(cooled.error.code, 'node_cooldown')
  assert.match(cooled.error.message, /node_cooldown/)
  assert.match(cooled.error.message, /content_filter_refusal/)
  assert.match(cooled.error.message, /2 分/)
  assert.match(cooled.error.upstream_message, /pinned node claude_vm:vm-06 is busy/)

  // Without a known cooldown the scheduler's own message is left untouched.
  const plain = await run(null)
  assert.equal(plain.ok, false)
  assert.notEqual(plain.error.code, 'node_cooldown')
  assert.match(plain.error.message, /pinned node claude_vm:vm-06 is busy/)
})

test('activeNodePenalties exposes codex_vm cooldowns (SQLite & async PG) and panel surfaces them', async (t) => {
  const { runtime, repo } = makeRuntime(t)
  const now = Date.now()
  const until = now + 180_000
  penalty(repo, { node_type: 'claude_vm', node_id: 'vm-c1', cooldown_until_ms: until })
  penalty(repo, { node_type: 'codex_vm', node_id: 'vm-codex-01', reason: 'http_503', cooldown_until_ms: until })
  penalty(repo, { node_type: 'gemini_env', node_id: 'gem-1', cooldown_until_ms: until })

  const found = runtime.activeNodePenalties(now)
  assert.deepEqual([...found.keys()].sort(), ['vm-c1', 'vm-codex-01'])
  assert.equal(found.get('vm-codex-01').node_type, 'codex_vm')
  assert.equal(found.get('vm-codex-01').reason, 'http_503')

  // Async PG mode: zero sync DB access on activeNodePenalties(); refreshActiveNodePenaltiesAsync populates L1.
  let pgQueries = 0
  const pgPool = {
    async query(sql, params) {
      pgQueries += 1
      if (/^DELETE FROM scheduler_node_penalties/i.test(sql.trim())) {
        assert.deepEqual(params, ['codex_vm', 'vm-codex-01'])
        return { rowCount: 1, rows: [] }
      }
      return {
        rows: [
          {
            node_type: 'codex_vm',
            node_id: 'vm-codex-01',
            model_scope: '*',
            reason: 'http_503',
            cooldown_until_ms: until,
            ladder_step: 2,
          },
          {
            node_type: 'gemini_env',
            node_id: 'gemini-banned',
            model_scope: '*',
            reason: 'permanent_ban',
            cooldown_until_ms: 8e15,
            ladder_step: 0,
          },
        ],
      }
    },
  }
  const pgRuntime = new SchedulerRuntime({
    cfg: {},
    pgPool,
    getDb: () => ({
      engine: 'postgres',
      prepare() {
        throw new Error('sync db.prepare must not run in async PG penalty mode')
      },
    }),
    client: {
      isStandby: false,
      stopped: false,
      async unrestNode() {
        return { ok: true }
      },
    },
    telemetryIntervalMs: 0,
  })
  await pgRuntime.refreshActiveNodePenaltiesAsync(now)
  assert.equal(pgQueries, 1)
  const pgFound = pgRuntime.activeNodePenalties(now)
  assert.equal(pgFound.get('vm-codex-01')?.reason, 'http_503')
  assert.equal(pgFound.get('vm-codex-01')?.node_type, 'codex_vm')

  // A banned slot the daemon snapshot does not list still reads as banned, not as cooling down.
  pgRuntime.invalidateAuxiliaryCaches()
  const banned = pgRuntime.liveNodeState('gemini_env:gemini-banned', now)
  assert.equal(banned.permanent_unschedulable, true)
  assert.equal(banned.permanent_reason, 'permanent_ban')
  assert.equal(pgRuntime.liveNodeState('codex_vm:vm-codex-01', now).permanent_unschedulable, false)

  const cleared = await pgRuntime.unrestNode('codex_vm:vm-codex-01')
  assert.equal(cleared.db_cleared, 1)

  // Panel VM list & detail surface codex_vm node_cooldown and stale credits refresh respects it.
  const project = tmpDir()
  t.after(() => fs.rmSync(project, { recursive: true, force: true }))
  fs.mkdirSync(path.join(project, 'data'), { recursive: true })
  writeVm(project, {
    id: 'vm-codex-01',
    platform: 'openai',
    status: 'running',
    schedulable: true,
    codex: { has_access: true, has_refresh: true },
  })
  const cfg = { paths: { project }, rewrite: { enabled: false }, base_url: 'http://127.0.0.1' }
  const poolScheduler = {
    snapshot: () => ({}),
    nodePenalties: () => pgFound,
  }
  const listed = await buildVmList({ cfg, accountQuota: fakeQuota(), routingConfig: {}, poolScheduler })
  const codexItem = listed.data.items.find((item) => item.id === 'vm-codex-01')
  assert.equal(codexItem.node_cooldown?.reason, 'http_503')
  assert.equal(codexItem.availability.key, 'cool')
  assert.equal(
    needsStaleCodexCreditsRefresh(
      {
        id: 'vm-codex-01',
        platform: 'openai',
        status: 'running',
        has_token: true,
        node_cooldown: codexItem.node_cooldown,
        codex_credits: { has_credits: true, unlimited: false, fetched_at: new Date(now - 3600_000).toISOString() },
        codex_limited_until: new Date(now + 60_000).toISOString(),
      },
      null,
      now,
    ),
    false,
  )
})

test('panel VM list & detail surface live Codex inflight and rpm from ConcurrencyCache during Codex hops', async (t) => {
  await initCacheRuntime({ redisConfig: null })
  t.after(async () => {
    await closeCacheRuntime()
  })

  const project = tmpDir('kin-codex-obs-')
  t.after(() => fs.rmSync(project, { recursive: true, force: true }))
  fs.mkdirSync(path.join(project, 'data'), { recursive: true })
  writeVm(project, {
    id: 'vm-codex-obs-1',
    name: 'vm-codex-obs-1',
    platform: 'openai',
    status: 'running',
    schedulable: true,
    codex: { has_access: true, has_refresh: true },
  })
  const cfg = { paths: { project }, rewrite: { enabled: false }, base_url: 'http://127.0.0.1' }
  const schedulerRuntime = {
    async acquireNode() {
      return { lease_id: 'lease-obs-1', selected_node: { node_type: 'codex_vm', node_id: 'vm-codex-obs-1' } }
    },
    async commitLease() {},
    async releaseLease() {},
  }

  let midHopList = null
  let midHopDetail = null
  const res = {
    headersSent: false,
    on() {},
    off() {},
    removeListener() {},
  }
  const req = {
    headers: {},
    on() {},
    off() {},
    removeListener() {},
  }
  const replies = []
  await handleCodexSearch({
    req,
    res,
    body: { model: 'gpt-5.4', input: 'hello' },
    logBag: {},
    stats: { requests: 0, errors: 0, by_route: {} },
    json: (_res, status, body) => replies.push({ status, body }),
    routing: { codex: { enabled: true } },
    projectRoot: project,
    schedulerRuntime,
    ops: {
      postCodexSearch: async () => {
        midHopList = await buildVmList({ cfg, accountQuota: fakeQuota(), routingConfig: {} })
        midHopDetail = await buildVmDetail({ cfg, accountQuota: fakeQuota(), id: 'vm-codex-obs-1' })
        return { status: 200, text: JSON.stringify({ ok: true }), headers: {}, accountId: 'acct-obs-1' }
      },
    },
  })

  assert.equal(replies[0]?.status, 200)
  const midListItem = midHopList.data.items.find((item) => item.id === 'vm-codex-obs-1')
  assert.equal(midListItem.inflight, 1)
  assert.equal(midListItem.rpm, 1)
  assert.equal(midHopDetail.data.vm.inflight, 1)
  assert.equal(midHopDetail.data.vm.rpm, 1)

  // After hop completes: inflight drops back to 0 while minute-bucket rpm stays 1
  const postList = await buildVmList({ cfg, accountQuota: fakeQuota(), routingConfig: {} })
  const postItem = postList.data.items.find((item) => item.id === 'vm-codex-obs-1')
  assert.equal(postItem.inflight, 0)
  assert.equal(postItem.rpm, 1)
})

test('liveNodeState refreshes expired PG penalty cache without activeNodePenalties() calls (#2896)', async () => {
  const now = Date.now()
  let bannedInPg = true
  let selectQueries = 0
  const pgPool = {
    async query() {
      selectQueries += 1
      return {
        rows: bannedInPg
          ? [
              {
                node_type: 'gemini_env',
                node_id: 'gemini-banned-only',
                model_scope: '*',
                reason: 'permanent_ban',
                cooldown_until_ms: 8e15,
                ladder_step: 0,
              },
            ]
          : [],
      }
    },
  }
  const pgRuntime = new SchedulerRuntime({
    cfg: {},
    pgPool,
    getDb: () => ({
      engine: 'postgres',
      prepare() {
        throw new Error('sync db.prepare must not run in async PG penalty mode')
      },
    }),
    client: { isStandby: false, stopped: false },
    telemetryIntervalMs: 0,
  })

  // Never call activeNodePenalties(): liveNodeState() alone observes and refreshes the PG cache.
  assert.equal(pgRuntime.liveNodeState('gemini_env:gemini-banned-only', now), null)
  await new Promise((resolve) => setImmediate(resolve))
  assert.equal(selectQueries, 1)
  const banned = pgRuntime.liveNodeState('gemini_env:gemini-banned-only', now)
  assert.equal(banned?.permanent_unschedulable, true)
  assert.equal(banned?.permanent_reason, 'permanent_ban')

  // Remote unban + cache invalidation: stale cache keeps previous state until async refresh lands, then clears.
  bannedInPg = false
  pgRuntime.invalidateAuxiliaryCaches()
  const duringRefresh = pgRuntime.liveNodeState('gemini_env:gemini-banned-only', now)
  assert.equal(duringRefresh?.permanent_unschedulable, true)
  await new Promise((resolve) => setImmediate(resolve))
  assert.equal(selectQueries, 2)
  assert.equal(pgRuntime.liveNodeState('gemini_env:gemini-banned-only', now), null)
})

test('panel /schedulable (enable) and /recover await schedulerRuntime.unrestNode for Claude and Codex slots', async (t) => {
  const project = tmpDir('kin-panel-unrest-')
  t.after(() => fs.rmSync(project, { recursive: true, force: true }))
  writeVm(project, {
    id: 'vm-31',
    name: 'vm-31',
    status: 'running',
    schedulable: false,
    schedule_off: true,
    platform: 'anthropic',
    family: 'claude',
    runtime: { type: 'kvm' },
    claude: { has_access: true, has_refresh: true, account_uuid: 'acct-31' },
  })
  writeVm(project, {
    id: 'vm-c1',
    name: 'vm-c1',
    status: 'running',
    schedulable: false,
    schedule_off: true,
    platform: 'openai',
    family: 'codex',
    runtime: { type: 'kvm' },
    codex: { has_access: true, has_refresh: true },
  })

  const unrestCalls = []
  let reqBody = {}
  let response = {}
  const handlePanel = createPanelHandler({
    cfg: { paths: { project }, vm: { id: null } },
    routingConfig: {},
    requireAuth(req) {
      req.apiKeyKind = 'master'
      req.panelRole = 'admin'
      return true
    },
    json(_res, status, payload) {
      response = { status, body: payload }
      return true
    },
    readBody: async () => reqBody,
    proxyPool: {
      ensureBoundToVm: () => ({ id: 'px-local', host: 'local', scheme: 'local' }),
      unbindVm() {},
    },
    schedulerRuntime: {
      unrestNode: async (nodeKey) => {
        await new Promise((resolve) => setTimeout(resolve, 10))
        unrestCalls.push(nodeKey)
        return { ok: true, unrested: true }
      },
    },
    kernelRecoveryOps: {
      stopSlot: async () => ({ ok: true, action: 'stopped' }),
      powerOn: async () => ({ ok: true, boot: { rust_ok: true } }),
      diagnose: async (vm) => ({ vm_id: vm.id, ok: true, checks: [] }),
      settleMs: 0,
    },
  })

  // 1. Disabling scheduling must NOT call unrestNode.
  reqBody = { schedulable: false }
  await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/vm-31/schedulable'))
  assert.equal(response.status, 200)
  assert.deepEqual(unrestCalls, [])

  // 2. Enabling scheduling on Claude & Codex awaits unrestNode with the exact node key.
  reqBody = { schedulable: true }
  await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/vm-31/schedulable'))
  assert.equal(response.status, 200)
  assert.deepEqual(unrestCalls, ['claude_vm:vm-31'])

  await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/vm-c1/schedulable'))
  assert.equal(response.status, 200)
  assert.deepEqual(unrestCalls, ['claude_vm:vm-31', 'codex_vm:vm-c1'])

  // 3. POST /recover awaits unrestNode before returning 200 (no fire-and-forget race).
  reqBody = {}
  await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/vm-31/recover'))
  assert.equal(response.status, 200)
  assert.equal(response.body?.data?.ok, true)
  assert.deepEqual(unrestCalls, ['claude_vm:vm-31', 'codex_vm:vm-c1', 'claude_vm:vm-31'])
})
