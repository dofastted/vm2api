import assert from 'node:assert/strict'
import { randomBytes } from 'node:crypto'
import { existsSync } from 'node:fs'
import { mkdtemp, rm } from 'node:fs/promises'
import { createServer } from 'node:http'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { checkGeminiAccounts } from '../../src/lib/gemini/routes.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'
import { createGeminiSlotPrefs } from '../../src/lib/gemini/slot-prefs.mjs'
import { createSchedulerRuntime } from '../../src/lib/scheduler/scheduler-runtime.mjs'
import { createSchedulerClient } from '../../src/lib/transport/scheduler-client.mjs'

async function recoveryFixture(t, now = Date.parse('2026-11-26T12:00:00Z')) {
  const dir = await mkdtemp(join(tmpdir(), 'gem-check-'))
  const id = 'env-recheck'
  const env = {
    id,
    proxy_id: 'px-1',
    auth_method: 'oauth',
    auth_state: 'authorized',
    inference_binding: 'binding-1',
    runtime_ready: true,
    models_discovered: true,
    models: ['gemini-test'],
    active_slots: 0,
    crag_license: { valid: true },
    account: { state: 'ok', checked_at: new Date(now).toISOString(), plan_id: 'current', tos_accepted: true },
  }
  const target = {
    direct: true,
    kind: 'session',
    account_id: id,
    message_path: `/internal/v1/accounts/${id}/messages`,
    socket_path: join(dir, 'kernel.sock'),
    token: randomBytes(24).toString('hex'),
  }
  const member = { account_id: id, env_id: id, enabled: true, ready: true, proxy_id: env.proxy_id }
  const health = { ready: true, pool: { enabled: true, ready: true, accounts: [member] } }
  const evidence = { source: 'kernel_health', code: 'account_ineligible', observed_at_ms: now - 10000 }
  const verdict = {
    quarantined: true,
    credential: { kind: 'needs_user_action', action: 'check_eligibility' },
    findings: [{ axis: 'credential', code: evidence.code, evidence: [evidence] }],
  }
  const observations = [],
    calls = [],
    reads = []
  const slotPrefs = createGeminiSlotPrefs({ now: () => now })
  const report = { ok: true, mode: 'enforce', verdict }
  const runtime = {
    observeCredentialHealth: async (o) => {
      observations.push(o)
      return o.eligibility ? { ok: true, accepted: 1 } : report
    },
  }
  const host = {
    list: () => ({ payload_state: 'installed', environments: [env] }),
    refresh: () => env,
    get: () => env,
    'infer-target': () => target,
  }
  const server = createServer((req, res) => {
    reads.push([req.method, req.url, req.headers['x-kin-internal-token'] === target.token])
    res.writeHead(health.httpStatus ?? 200, { 'content-type': 'application/json' })
    res.end(JSON.stringify(health))
  })
  t.after(async () => {
    await new Promise((resolve) => server.close(resolve))
    await rm(dir, { recursive: true, force: true })
  })
  await new Promise((resolve, reject) => server.once('error', reject).listen(target.socket_path, resolve))
  const options = {
    now: () => now,
    force: true,
    slotPrefs,
    proxyPool: {
      snapshot: () => ({ proxies: [{ id: 'px-1', enabled: true, status: 'ok' }] }),
      getProxyByIdWithAuth: (id) => ({ id, url: 'socks5h://192.0.2.1:1080' }),
    },
    getSchedulerRuntime: () => runtime,
    callHost: async (op, body) => {
      calls.push(op)
      return host[op](body)
    },
  }
  const check = async (account = env.account) => {
    const from = observations.length
    const result = await checkGeminiAccounts({
      ...options,
      callHost: async (op, body) => {
        const row = await options.callHost(op, body)
        return op === 'refresh' ? { ...row, account } : row
      },
    })
    assert.equal(result.checked, 1)
    return observations.slice(from).at(-1)
  }
  return {
    dir,
    now,
    env,
    target,
    member,
    health,
    evidence,
    report,
    slotPrefs,
    calls,
    reads,
    observations,
    host,
    options,
    check,
  }
}

test('SchedulerRuntime uses concurrency defaults while preserving per-account overrides', () => {
  const runtime = createSchedulerRuntime({
    getDb: () => null,
    getVms: () => [],
    getRoutingConfig: () => ({ gemini: { pool: { max_concurrency_per_account: 10 } } }),
    geminiScheduler: {
      listEnvironments: () => [
        { id: 'oauth-default', auth_method: 'oauth', max_concurrency: 20 },
        { id: 'oauth-override', auth_method: 'oauth', max_concurrency: 7 },
        { id: 'oauth-fallback', auth_method: 'oauth' },
      ],
    },
  })

  const snapshot = runtime.buildConfigSnapshot()
  assert.equal(snapshot.nodes.find((node) => node.node_id === 'oauth-default').capacity.max_concurrency, 20)
  assert.equal(snapshot.nodes.find((node) => node.node_id === 'oauth-override').capacity.max_concurrency, 7)
  assert.equal(snapshot.nodes.find((node) => node.node_id === 'oauth-fallback').capacity.max_concurrency, 10)
  assert.deepEqual(snapshot.gemini_turn_bindings['gemini_env:oauth-default'].resources, [])
})

test('Gemini eligibility recovery requires a fresh, clean full account check, not a cached or partial 200', async (t) => {
  const { now, env, slotPrefs, check, calls } = await recoveryFixture(t)
  const good = env.account
  const prior = { state: 'partial', eligibility: 'ineligible', error_code: 'gemini_account_ineligible' }
  assert.equal((await check(prior)).error_code, 'gemini_account_ineligible')
  assert.equal(slotPrefs.resolved(env.id).unschedulable.reason, 'ineligible')
  for (const patch of [
    { state: 'partial' },
    { checked_at: '2026-11-26T10:00:00Z' },
    { data_at: '2026-11-26T10:00:00Z' },
    { eligibility: 'location_unsupported' },
    { error_code: 'gemini_proxy_error' },
    { upstream_reason: 'TOS_VIOLATION' },
    { validation_url: 'pending' },
    { http_status: 403 },
    { tos_accepted: false },
    { plan_id: null },
    { plan_id: '  ' },
  ]) {
    assert.notEqual((await check({ ...good, ...patch }))?.eligibility, 'eligible')
  }
  assert.equal(calls.includes('infer-target'), false)
  // Preferences can already be clear, e.g. after hydration.
  assert.equal(slotPrefs.resolved(env.id).unschedulable, null)
  env.runtime_ready = false
  assert.notEqual((await check(good))?.eligibility, 'eligible', 'a cold worker cannot release the scheduler lock')
  env.runtime_ready = true
  assert.deepEqual(await check(good), {
    node_key: `gemini_env:${env.id}`,
    source: 'kernel_health',
    http_status: 200,
    eligibility: 'eligible',
    observed_at_ms: now,
    raw_json: { runtime_ready: true },
  })
  slotPrefs.patch(env.id, { schedulable: false })
  assert.notEqual((await check(good))?.eligibility, 'eligible')
})

test('Gemini recovery waits for the bound target and authenticated health without generating a turn', async (t) => {
  const { env, host, target, calls, reads, check, observations } = await recoveryFixture(t)
  env.runtime_ready = false
  let warming = true
  host['infer-target'] = (body) => {
    if (body.id !== env.id || body.proxy_id !== env.proxy_id || body.model !== 'gemini-test')
      throw Error('wrong target')
    if (warming) {
      warming = false
      return { direct: false, reason: 'warming' }
    }
    return target
  }
  host.get = () => ({ ...env, runtime_ready: true })
  assert.equal((await check())?.eligibility, 'eligible')
  assert.deepEqual(
    calls.filter((op) => op !== 'list'),
    ['refresh', 'infer-target', 'get', 'infer-target', 'get'],
  )
  assert.deepEqual(reads, [['GET', '/internal/health', true]])
  assert.equal(observations.filter((o) => o.eligibility).length, 1)
})

test('Gemini recovery fails closed on absent UDS, binding drift, bad HTTP status or unhealthy accounts', async (t) => {
  const { env, target, health, member, host, check, slotPrefs } = await recoveryFixture(t)
  const hold = async () => assert.notEqual((await check())?.eligibility, 'eligible')
  const saved = target.socket_path
  target.socket_path = `${saved}.missing`
  await hold()
  target.socket_path = saved
  for (const [obj, patch] of [
    [target, { account_id: 'wrong' }],
    [health, { ready: false }],
    [health, { needs_recovery: true }],
    [health, { httpStatus: 503, status: 200 }],
    [health.pool, { ready: false }],
    [member, { account_id: 'wrong' }],
    [member, { ready: false }],
    [member, { ready: undefined }],
    [member, { ready: 'false' }],
    [member, { proxy_sha256: 'mismatch' }],
    [member, { enabled: false }],
    [member, { proxy_id: 'changed' }],
    [member, { cooldowns: { quarantined: true } }],
  ]) {
    const old = { ...obj }
    Object.assign(obj, patch)
    await hold()
    for (const k of Object.keys(patch)) delete obj[k]
    Object.assign(obj, old)
  }
  host.get = () => ({ ...env, inference_binding: 'replaced' })
  await hold()
  host.get = () => {
    slotPrefs.patch(env.id, { schedulable: false })
    return env
  }
  await hold()
})

test('Gemini recovery ignores normal refreshes, stronger refusals and manual pauses', async (t) => {
  const { env, report, evidence, slotPrefs, calls, check } = await recoveryFixture(t)
  const hold = async () => assert.notEqual((await check())?.eligibility, 'eligible')
  evidence.source = 'inference'
  await hold()
  evidence.source = 'kernel_health'
  report.mode = 'shadow'
  await hold()
  report.mode = 'enforce'
  report.verdict.quarantined = false
  await hold()
  report.verdict.quarantined = true
  env.active_slots = 1
  await hold()
  env.active_slots = 0
  slotPrefs.patch(env.id, { schedulable: false })
  await hold()
  assert.equal(calls.includes('infer-target'), false)
})

test('Gemini recovery considers only evidence since the last credential clearance', async (t) => {
  const { report, evidence, calls, check } = await recoveryFixture(t)
  const history = report.verdict.findings[0].evidence
  history.unshift({ ...evidence, source: 'inference', observed_at_ms: evidence.observed_at_ms - 2000 })
  assert.notEqual((await check())?.eligibility, 'eligible')
  assert.equal(calls.includes('infer-target'), false)
  for (const code of ['inference_succeeded', 'credential_validated', 'credential_replaced']) {
    history.splice(1, 0, { code, source: 'inference', observed_at_ms: evidence.observed_at_ms - 1000 })
    assert.equal((await check())?.eligibility, 'eligible', code)
    history.splice(1, 1)
  }
})

test('Gemini recovery does not launch duplicate workers or grant eligibility after warmup failure', async (t) => {
  const { env, host, calls, check, target, reads } = await recoveryFixture(t)
  env.runtime_ready = false
  const entered = Promise.withResolvers()
  const release = Promise.withResolvers()
  host['infer-target'] = async () => {
    entered.resolve()
    await release.promise
    return { direct: false, reason: 'socket_unavailable' }
  }
  const first = check()
  await entered.promise
  try {
    assert.notEqual((await check())?.eligibility, 'eligible')
  } finally {
    release.resolve()
  }
  assert.notEqual((await first)?.eligibility, 'eligible')
  assert.equal(calls.filter((op) => op === 'infer-target').length, 1)
  assert.equal(reads.length, 0)
  env.runtime_ready = true
  host['infer-target'] = () => target
  assert.equal((await check())?.eligibility, 'eligible')
})

test('Gemini recovery stops bounded warmup when the worker never becomes ready', async (t) => {
  const { env, host, calls, reads, check } = await recoveryFixture(t)
  env.runtime_ready = false
  host['infer-target'] = () => ({ direct: false, reason: 'warming' })
  assert.notEqual((await check())?.eligibility, 'eligible')
  assert.equal(calls.filter((op) => op === 'infer-target').length, 1)
  assert.equal(calls.filter((op) => op === 'get').length, 3)
  assert.equal(reads.length, 0)
})

test('real scheduler excludes a cold account after telemetry until authenticated worker recovery', async (t) => {
  const binPath = fileURLToPath(new URL('../../../../bin/kin-scheduler', import.meta.url))
  if (process.platform === 'win32' || !existsSync(binPath)) return t.skip('requires kin-scheduler and UDS')
  const { dir, now, env, options, host, target, slotPrefs, reads } = await recoveryFixture(t, Date.now() - 1000)
  const key = `gemini_env:${env.id}`
  const pool = 'pool_alpha'
  const node = { node_key: key, node_id: env.id, node_type: 'gemini_env', enabled: true }
  const client = createSchedulerClient({
    binPath,
    socketPath: join(dir, 'sched.sock'),
    tokenPath: join(dir, 'test.token'),
    capFile: join(dir, 'test.cap.json'),
    dataDir: dir,
    manageProcess: true,
    autoRestart: false,
    transport: 'uds',
    onBootstrap: ({ controllerEpoch, role }) => ({
      controller_epoch: controllerEpoch,
      role,
      config_version: 1,
      config_snapshot: {
        config_version: 1,
        credential_health: { gemini: 'enforce' },
        nodes: [
          {
            ...node,
            provider: 'google',
            weight_tier: 5,
            sub_weight: 10,
            supported_models: [],
            capacity: { max_concurrency: 2, max_sessions: 4 },
          },
        ],
        pools: [
          {
            id: pool,
            name: 'Synthetic',
            slug: 'synthetic',
            enabled: true,
            provider_scope: 'google',
            members: [{ ...node, member_role: 'active', member_order: 0 }],
          },
        ],
      },
      initial_telemetry: [{ node_key: key, schedulable: true, proxy_ready: true, crag_license_ok: true }],
    }),
  })
  const geminiScheduler = createGeminiScheduler({ callHost: options.callHost, slotPrefs })
  const runtime = createSchedulerRuntime({
    client,
    getVms: () => [],
    getDb: () => null,
    geminiScheduler,
    geminiSlotPrefs: slotPrefs,
    auxCacheTtlMs: 0,
  })
  const recheck = async (ready) => {
    env.runtime_ready = ready
    host['infer-target'] = () => (ready ? target : { direct: false, reason: 'socket_unavailable' })
    const report = await checkGeminiAccounts({ ...options, getSchedulerRuntime: () => runtime, geminiScheduler })
    assert.equal(report.checked, 1)
    await geminiScheduler.warmEnvironments()
    const telemetry = runtime.buildTelemetryBatch({ snapshot: {} }).filter((n) => n.node_key === key)
    assert.equal(telemetry.length, 1)
    assert.equal(telemetry[0].schedulable, true, 'control-plane view alone cannot release quarantine')
    await client.pushTelemetry(telemetry)
    const { explain } = await client.explain({
      request_id: `check-${ready}`,
      session_id: 'synthetic',
      origin_pool_id: pool,
      api_key_scope: {
        api_key_id: 'synthetic',
        pool_binding_mode: 'strict_pool',
        allowed_pool_ids: [pool],
        default_pool_id: pool,
      },
      model: 'gemini-test',
      model_family: 'gemini',
      protocol: 'gemini',
      no_queue: true,
      is_admin_diagnostic: false,
    })
    assert.equal((await client.liveSnapshot()).nodes[0].schedulable, ready)
    assert.equal(
      explain.order.some((candidate) => candidate.node === key),
      ready,
    )
  }
  try {
    await client.start({ waitMs: 5000 })
    // An earlier successful turn must not prevent a later metadata-only recovery.
    await client.observeHealth({ node_key: key, source: 'inference', http_status: 200, observed_at_ms: now - 20000 })
    const held = await client.observeHealth({
      node_key: key,
      source: 'kernel_health',
      http_status: 403,
      error_code: 'gemini_account_ineligible',
      observed_at_ms: now - 10000,
    })
    assert.equal(held.accepted, 1)
    await recheck(false)
    await recheck(true)
    assert.deepEqual(reads, [['GET', '/internal/health', true]])
  } finally {
    await client.shutdown({ drain: false, stopProcess: true })
  }
})
