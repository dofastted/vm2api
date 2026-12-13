import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { Readable } from 'node:stream'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { checkGeminiAccounts, createGeminiPanelHandler } from '../../src/lib/gemini/routes.mjs'
import { projectGeminiQuotaAccount } from '../../src/lib/gemini/quota-admission.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'
import { createGeminiSlotPrefs } from '../../src/lib/gemini/slot-prefs.mjs'
import { createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'
import { classifyErrorClass } from '../../src/lib/scheduler/scheduler-runtime.mjs'

test('Gemini verification links remain available without changing paid-tier eligibility', () => {
  execFileSync('python3', ['-B', fileURLToPath(new URL('./gemini-verification.py', import.meta.url))], {
    stdio: 'pipe',
    timeout: 12_000,
  })
})

function fakeReq(method, url, body = null) {
  const raw = body == null ? '' : JSON.stringify(body)
  const req = Readable.from(raw ? [Buffer.from(raw)] : [])
  req.method = method
  req.url = url
  req.headers = { 'content-type': 'application/json' }
  return req
}

function fakeRes() {
  const chunks = []
  return {
    statusCode: 0,
    headers: {},
    setHeader(k, v) {
      this.headers[String(k).toLowerCase()] = v
    },
    writeHead(code, headers = {}) {
      this.statusCode = code
      Object.assign(this.headers, headers)
    },
    end(chunk) {
      if (chunk) chunks.push(Buffer.from(chunk))
      this.body = Buffer.concat(chunks).toString('utf8')
      try {
        this.json = JSON.parse(this.body)
      } catch {
        this.json = null
      }
    },
  }
}

test('Gemini eligibility recovery requires a fresh, clean full account check, not a cached or partial 200', async () => {
  const now = Date.parse('2026-11-26T12:00:00Z')
  const env = {
    id: 'env-recheck',
    proxy_id: 'px-1',
    auth_method: 'oauth',
    auth_state: 'authorized',
    account: { state: 'ok', checked_at: '2026-11-26T10:00:00Z' },
  }
  const slotPrefs = createGeminiSlotPrefs({ now: () => now })
  const observations = []
  const prior = { state: 'partial', eligibility: 'ineligible', error_code: 'gemini_account_ineligible' }
  const good = { state: 'ok', checked_at: new Date(now).toISOString(), plan_id: 'current', tos_accepted: true }
  const check = async (account) => {
    const report = await checkGeminiAccounts({
      now: () => now,
      force: true,
      slotPrefs,
      proxyPool: {
        snapshot: () => ({ proxies: [{ id: env.proxy_id, enabled: true, status: 'ok' }] }),
        getProxyByIdWithAuth: (id) => ({ id, url: 'socks5h://192.0.2.1:1080' }),
      },
      getSchedulerRuntime: () => ({ observeCredentialHealth: async (o) => observations.push(o) }),
      callHost: async (op) =>
        op === 'list' ? { payload_state: 'installed', environments: [env] } : { ...env, account },
    })
    assert.equal(report.checked, 1)
    return observations.pop()
  }
  assert.equal((await check(prior)).error_code, 'gemini_account_ineligible')
  assert.equal(slotPrefs.resolved(env.id).unschedulable.reason, 'ineligible')
  for (const patch of [
    { state: 'partial' },
    { checked_at: env.account.checked_at },
    { data_at: env.account.checked_at },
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
  // The preference may already have recovered, including after a restart.
  assert.equal(slotPrefs.resolved(env.id).unschedulable, null)
  assert.deepEqual(await check(good), {
    node_key: `gemini_env:${env.id}`,
    source: 'kernel_health',
    http_status: 200,
    eligibility: 'eligible',
    observed_at_ms: now,
  })
  slotPrefs.patch(env.id, { schedulable: false })
  assert.notEqual((await check(good))?.eligibility, 'eligible')
})

test('panel recover and successful test-chat clear gemini-host eligibility and unschedulable state', async () => {
  const envId = 'gemini-aabbccdd1122334455667788'
  const hostCalls = []
  const clearedRestrictions = []
  let syncCalls = 0
  let envState = {
    id: envId,
    name: 'test-env',
    proxy_id: 'px-1',
    auth_state: 'authorized',
    auth_method: 'oauth',
    models: ['gemini-4-neon'],
    call_models: ['gemini-4-neon'],
    account: {
      state: 'ok',
      eligibility: 'verification_required',
      error_code: 'gemini_account_verification_required',
      http_status: 403,
      models: [{ id: 'gemini-4-neon' }],
    },
  }
  const slotPrefs = createGeminiSlotPrefs()
  slotPrefs.markUnschedulable(envId, 'verification_required', 'Verify your account to continue.', {
    upstream_status: 403,
    upstream_reason: 'VALIDATION_REQUIRED',
  })

  const handler = createGeminiPanelHandler({
    json: (res, status, data) => {
      res.writeHead(status, { 'content-type': 'application/json' })
      res.end(JSON.stringify(data))
    },
    readBody: async (req) => {
      let s = ''
      for await (const c of req) s += c
      return s ? JSON.parse(s) : {}
    },
    callHost: async (op, body) => {
      hostCalls.push({ op, body })
      if (op === 'get') return envState
      if (op === 'clear-eligibility') {
        const had = Boolean(envState.account?.eligibility)
        envState = {
          ...envState,
          account: { state: 'ok', models: envState.account.models },
        }
        return { ...envState, cleared: had || Boolean(body?.verified) }
      }
      return envState
    },
    proxyPool: () => ({
      snapshot: () => ({ proxies: [{ id: 'px-1', enabled: true, status: 'ok' }] }),
      getProxyByIdWithAuth: (id) => (id === 'px-1' ? { id: 'px-1', url: 'socks5h://u:p@192.0.2.10:1080' } : null),
    }),
    geminiSlotPrefs: slotPrefs,
    geminiScheduler: {
      clearRestriction: async (id) => {
        clearedRestrictions.push(id)
      },
      invalidateCatalogCache: () => {},
    },
    syncSchedulerConfig: async () => {
      syncCalls += 1
    },
    testChatLoopback: () => ({
      baseUrl: 'http://127.0.0.1:18787',
      apiKey: 'test-key',
      fetchImpl: async () =>
        new Response(
          'data: {"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}\n\n',
          { status: 200, headers: { 'content-type': 'text/event-stream' } },
        ),
    }),
  })

  // 1) Manual recover must notify gemini-host to clear eligibility as well
  const recoverPath = `/api/panel/gemini/environments/${envId}/recover`
  const resRecover = fakeRes()
  await handler(fakeReq('POST', recoverPath), resRecover, recoverPath)
  assert.equal(resRecover.statusCode, 200)
  assert.ok(hostCalls.some((c) => c.op === 'clear-eligibility' && c.body?.id === envId && c.body?.verified === false))
  assert.equal(slotPrefs.resolved(envId)?.unschedulable ?? null, null)

  // 2) Re-mark blocked, then run test-chat; successful loopback inference must auto-recover
  envState = {
    ...envState,
    account: {
      state: 'ok',
      eligibility: 'verification_required',
      error_code: 'gemini_account_verification_required',
      http_status: 403,
      models: [{ id: 'gemini-4-neon' }],
    },
  }
  slotPrefs.markUnschedulable(envId, 'verification_required', 'Verify your account to continue.', {
    upstream_status: 403,
    upstream_reason: 'VALIDATION_REQUIRED',
  })
  hostCalls.length = 0
  clearedRestrictions.length = 0
  const beforeSync = syncCalls

  const chatPath = `/api/panel/gemini/environments/${envId}/test-chat`
  const resChat = fakeRes()
  await handler(
    fakeReq('POST', chatPath, {
      model: 'gemini-4-neon',
      prompt: 'hi',
    }),
    resChat,
    chatPath,
  )
  assert.equal(resChat.statusCode, 200, resChat.body)
  await new Promise((r) => setTimeout(r, 40))

  assert.ok(hostCalls.some((c) => c.op === 'clear-eligibility' && c.body?.id === envId && c.body?.verified === true))
  assert.equal(slotPrefs.resolved(envId)?.unschedulable ?? null, null)
  assert.ok(clearedRestrictions.includes(envId))
  assert.ok(syncCalls > beforeSync)
})

test('classifyErrorClass keeps recoverable Google verification/location errors out of permanent_ban', () => {
  assert.equal(classifyErrorClass({ status: 403, errorCode: 'gemini_account_verification_required' }), 'auth_error')
  assert.equal(
    classifyErrorClass({ status: 403, reason: 'VALIDATION_REQUIRED', errorCode: 'verification_required' }),
    'auth_error',
  )
  assert.equal(classifyErrorClass({ status: 403, errorCode: 'gemini_location_unsupported' }), 'auth_error')
  assert.equal(
    classifyErrorClass({ status: 403, errorCode: 'account_tos_disabled', reason: 'TOS_VIOLATION' }),
    'permanent_ban',
  )
  assert.equal(classifyErrorClass({ status: 403, errorCode: 'account_suspended' }), 'permanent_ban')
})

test('panel GET keeps authorized accounts with blocking OAuth error_code unavailable and unschedulable while leaving transient errors available', async () => {
  const proxyPool = {
    snapshot: () => ({ proxies: [{ id: 'px-1', enabled: true, status: 'ok' }] }),
    getProxyByIdWithAuth: (id) => (id === 'px-1' ? { id: 'px-1', url: 'socks5h://u:p@192.0.2.10:1080' } : null),
  }
  const slotPrefs = createGeminiSlotPrefs()
  const baseEnv = (id, account) => ({
    id,
    name: id,
    proxy_id: 'px-1',
    auth_state: 'authorized',
    auth_method: 'oauth',
    models: ['gemini-4-neon'],
    call_models: ['gemini-4-neon'],
    models_discovered: true,
    account,
  })
  const handler = createGeminiPanelHandler({
    json: (res, status, data) => {
      res.writeHead(status, { 'content-type': 'application/json' })
      res.end(JSON.stringify(data))
    },
    readBody: async () => ({}),
    proxyPool: () => proxyPool,
    geminiSlotPrefs: slotPrefs,
    callHost: async (op) => {
      if (op === 'list') {
        return {
          payload_state: 'installed',
          environments: [
            baseEnv('gemini-111111111111111111111111', {
              state: 'error',
              error_code: 'gemini_oauth_client_mismatch',
              error_message: 'Unauthorized',
              http_status: 503,
              checked_at: '2026-12-10T12:00:00Z',
            }),
            baseEnv('gemini-222222222222222222222222', {
              state: 'error',
              error_code: 'gemini_proxy_error',
              error_message: 'proxy timeout',
              http_status: 502,
              checked_at: '2026-12-10T12:00:00Z',
            }),
          ],
        }
      }
      return {}
    },
  })
  const res = fakeRes()
  await handler(fakeReq('GET', '/api/panel/gemini'), res, '/api/panel/gemini')
  assert.equal(res.statusCode, 200)
  const byId = Object.fromEntries(res.json.data.environments.map((e) => [e.id, e]))
  assert.equal(byId['gemini-111111111111111111111111'].schedulable, false)
  assert.equal(byId['gemini-111111111111111111111111'].unschedulable_reason, 'oauth_client_mismatch')
  assert.equal(byId['gemini-111111111111111111111111'].availability_state, 'unavailable')
  assert.ok(byId['gemini-111111111111111111111111'].unavailable_reasons.includes('auth_dead'))
  assert.equal(byId['gemini-222222222222222222222222'].schedulable, true)
  assert.equal(byId['gemini-222222222222222222222222'].availability_state, 'available')
})

test('verification_required account preserves eligibility, is excluded from catalog(), syncs unschedulable, and pushes immediate telemetry', async () => {
  const projected = projectGeminiQuotaAccount({
    state: 'ok',
    eligibility: 'verification_required',
    ineligible: true,
    checked_at: '2026-12-10T00:00:00Z',
    quotas: [],
    quota_groups: [],
  })
  assert.equal(projected.state, 'ok')
  assert.equal(projected.eligibility, 'verification_required')
  assert.equal(projected.ineligible, true)
  assert.equal(projected.checked_at, '2026-12-10T00:00:00Z')

  const enqueued = []
  const pushed = []
  let snapNodes = []
  const mockRuntime = {
    lastSnapshot: {
      get nodes() {
        return snapNodes
      },
    },
    invalidateGeminiEnvsCache() {},
    enqueueTelemetry(updates) {
      enqueued.push(...updates)
    },
    async pushTelemetryNow(updates = null) {
      if (Array.isArray(updates)) pushed.push(...updates)
      return { ok: true, updated: updates?.length || 0 }
    },
    async syncConfigNow() {},
    async refreshActiveNodePenaltiesAsync() {},
    async acquireNode() {
      throw new Error('should not acquire verification_required node')
    },
  }

  let envVerifyState = {
    id: 'env-verify-1',
    proxy_id: 'px-1',
    auth_state: 'authorized',
    auth_method: 'oauth',
    models_discovered: true,
    models: ['gemini-4-neon'],
    account: {
      state: 'ok',
      eligibility: 'verification_required',
      checked_at: '2026-12-10T00:00:00Z',
      quotas: [],
      quota_groups: [],
    },
  }
  const envHealthyState = {
    id: 'env-healthy-1',
    proxy_id: 'px-2',
    auth_state: 'authorized',
    auth_method: 'oauth',
    models_discovered: true,
    models: ['gemini-4-neon'],
    account: {
      state: 'ok',
      eligibility: 'eligible',
      quotas: [],
      quota_groups: [],
    },
  }

  const scheduler = createGeminiScheduler({
    schedulerRuntime: mockRuntime,
    callHost: async (op) => {
      if (op === 'list') {
        return { payload_state: 'installed', environments: [envVerifyState, envHealthyState] }
      }
      if (op === 'get') return envVerifyState
      throw new Error(`unexpected op ${op}`)
    },
    callHostStream: async () => {
      throw new Error('stream should not be called')
    },
    resolveProxy: () => 'socks5h://192.0.2.10:1080',
  })

  // 1. catalog() (default includeUnschedulable=false) excludes verification_required accounts
  const cat = await scheduler.catalog()
  assert.deepEqual(
    cat.accounts.map((a) => a.id),
    ['env-healthy-1'],
  )
  // 2. listEnvironments reflects unschedulable state synced on discovery & pushed telemetry
  assert.ok(
    pushed.some(
      (u) =>
        u.node_key === 'gemini_env:env-verify-1' &&
        u.schedulable === false &&
        u.unschedulable_reason === 'verification_required',
    ),
  )
  assert.ok(
    enqueued.some(
      (u) =>
        u.node_key === 'gemini_env:env-verify-1' &&
        u.schedulable === false &&
        u.unschedulable_reason === 'verification_required',
    ),
  )

  // 3. Account recovery transitions back to schedulable=true
  pushed.length = 0
  envVerifyState = {
    ...envVerifyState,
    account: { state: 'ok', eligibility: 'eligible', quotas: [], quota_groups: [] },
  }
  const catAfter = await scheduler.catalog()
  assert.deepEqual(
    catAfter.accounts.map((a) => a.id),
    ['env-verify-1', 'env-healthy-1'],
  )
  assert.ok(
    pushed.some(
      (u) => u.node_key === 'gemini_env:env-verify-1' && u.schedulable === true && u.unschedulable_reason === null,
    ),
  )

  // 4. Missing snapshot triggers ensureEnvironmentsSynced -> marks verification_required unschedulable immediately
  snapNodes = []
  envVerifyState = {
    ...envVerifyState,
    account: {
      state: 'ok',
      eligibility: 'verification_required',
      checked_at: '2026-12-10T01:00:00Z',
      quotas: [],
      quota_groups: [],
    },
  }
  const catFull = await scheduler.catalog({ includeUnschedulable: true })
  const verifyRow = catFull.accounts.find((a) => a.id === 'env-verify-1')
  assert.equal(verifyRow?.eligibility, 'verification_required')
})

test('test-chat directly tests policy-enabled Ultra models before cache refresh and restores scheduling + newly unlocked models on completion', async () => {
  const envId = 'gemini-ultra00112233445566'
  const hostCalls = []
  const clearedRestrictions = []
  const healthObservations = []
  const lifecycleStateChanges = []
  const syncReasons = []
  let envState = {
    id: envId,
    name: 'pro-upgraded-slot',
    proxy_id: 'px-1',
    auth_state: 'authorized',
    auth_method: 'oauth',
    models_discovered: true,
    models: ['gemini-3.1-pro-high'],
    call_models: ['gemini-3.1-pro-high'],
    account: {
      state: 'ok',
      plan: 'Google AI Pro',
      plan_id: 'g1-pro-tier',
      eligibility: 'ineligible',
      error_code: 'gemini_account_ineligible',
      error_message: 'violation of Terms of Service',
      upstream_reason: 'TOS_VIOLATION',
      http_status: 403,
      models: ['gemini-3.1-pro-high'],
    },
  }

  const slotPrefs = createGeminiSlotPrefs()
  slotPrefs.markUnschedulable(envId, 'account_tos_disabled', 'violation of Terms of Service', {
    upstream_status: 403,
    upstream_reason: 'TOS_VIOLATION',
  })
  slotPrefs.patch(envId, {
    schedulable: false,
    auto_stop: {
      state: 'completed',
      reason: 'account_tos_disabled',
      detected_at: '2026-12-10T00:00:00Z',
      due_at: '2026-12-10T00:30:00Z',
      stopped_at: '2026-12-10T00:30:00Z',
    },
  })

  const loopbackRequests = []
  const handler = createGeminiPanelHandler({
    json: (res, status, data) => {
      res.writeHead(status, { 'content-type': 'application/json' })
      res.end(JSON.stringify(data))
    },
    readBody: async (req) => {
      let s = ''
      for await (const c of req) s += c
      return s ? JSON.parse(s) : {}
    },
    callHost: async (op, body) => {
      hostCalls.push({ op, body })
      if (op === 'get') return envState
      if (op === 'clear-eligibility') {
        envState = {
          ...envState,
          account: { ...envState.account, state: 'ok', eligibility: null, error_code: null, error_message: null },
        }
        return { ...envState, cleared: true }
      }
      if (op === 'refresh') {
        envState = {
          ...envState,
          models_discovered: true,
          models: ['gemini-3.1-pro-high', 'gemini-4-argon-high'],
          call_models: ['gemini-3.1-pro-high', 'gemini-4-argon-high'],
          account: {
            state: 'ok',
            plan: 'Google AI Ultra',
            plan_id: 'g1-ultra-tier',
            models: ['gemini-3.1-pro-high', 'gemini-4-argon-high'],
            quotas: [],
            quota_groups: [],
          },
        }
        return envState
      }
      throw new Error(`unexpected op ${op}`)
    },
    proxyPool: () => ({
      snapshot: () => ({ proxies: [{ id: 'px-1', enabled: true, status: 'ok' }] }),
      getProxyByIdWithAuth: (id) => (id === 'px-1' ? { id: 'px-1', url: 'socks5h://u:p@192.0.2.10:1080' } : null),
    }),
    geminiSlotPrefs: slotPrefs,
    geminiScheduler: {
      clearRestriction: async (id, opts) => {
        clearedRestrictions.push({ id, opts })
      },
      invalidateCatalogCache: () => {},
    },
    getSchedulerRuntime: () => ({
      observeCredentialHealth: async (payload) => {
        healthObservations.push(payload)
      },
    }),
    lifecycleTracker: {
      getSlotLifecycleSummary: () => ({ lifecycle_id: 'lc-1', status: 'active' }),
      onCredentialStateChange: (ev) => {
        lifecycleStateChanges.push(ev)
      },
    },
    syncSchedulerConfig: async (reason) => {
      syncReasons.push(reason)
    },
    testChatLoopback: () => ({
      baseUrl: 'http://127.0.0.1:18787',
      apiKey: 'test-key',
      fetchImpl: async (url, init) => {
        loopbackRequests.push({ url, headers: init?.headers || {} })
        return new Response(
          'data: {"candidates":[{"content":{"role":"model","parts":[{"text":"ultra-ok"}]},"finishReason":"STOP"}]}\n\n',
          { status: 200, headers: { 'content-type': 'text/event-stream' } },
        )
      },
    }),
  })

  // Test a policy-enabled model not yet in cached env.models
  const chatPath = `/api/panel/gemini/environments/${envId}/test-chat`
  const startRes = fakeRes()
  await handler(
    fakeReq('POST', chatPath, {
      model: 'gemini-4-argon',
      prompt: 'hi',
    }),
    startRes,
    chatPath,
  )
  assert.equal(startRes.statusCode, 200, startRes.body)
  const rid = JSON.parse(startRes.body).data.run_id
  assert.equal(loopbackRequests.length, 1)
  assert.match(loopbackRequests[0].url, /\/v1beta\/models\/gemini-4-argon:streamGenerateContent\?alt=sse$/)
  assert.equal(loopbackRequests[0].headers['x-kin-pin-vm'], envId)

  // Poll completion: GET must await recovery + refresh(force_pull_models=true) before returning completed
  let pollData = null
  for (let i = 0; i < 40; i += 1) {
    const resGet = fakeRes()
    await handler(fakeReq('GET', `${chatPath}/${rid}`), resGet, `${chatPath}/${rid}`)
    pollData = JSON.parse(resGet.body).data
    if (pollData.state !== 'running') break
    await new Promise((r) => setTimeout(r, 10))
  }
  assert.equal(pollData.state, 'completed')
  assert.equal(slotPrefs.resolved(envId)?.unschedulable ?? null, null)
  assert.equal(slotPrefs.resolved(envId)?.schedulable, true)
  assert.ok(
    clearedRestrictions.some((c) => c.id === envId && c.opts?.clearBan === true),
    'test-chat completion must clearRestriction with clearBan=true',
  )
  assert.ok(
    healthObservations.some((o) => o.node_key === `gemini_env:${envId}` && o.http_status === 200),
    'test-chat completion must observe healthy 200 credential health',
  )
  assert.ok(
    hostCalls.some((c) => c.op === 'refresh' && c.body?.id === envId && c.body?.force_pull_models === true),
    'test-chat completion must refresh tier and models with force_pull_models=true',
  )
  assert.ok(envState.models.includes('gemini-4-argon-high'))
  assert.equal(envState.account.plan_id, 'g1-ultra-tier')
  assert.ok(lifecycleStateChanges.some((ev) => ev.isHealthy === true && ev.reason === 'test_chat_recovered'))
  assert.ok(syncReasons.includes('gemini_test_chat_refreshed'))

  // Strict admin diagnostic pin allows probing newly policy-enabled Ultra models not yet in env.models
  const dispatchedModels = []
  const pinScheduler = createGeminiScheduler({
    schedulerRuntime: createMockSchedulerRuntime({
      nodes: [{ nodeKey: `gemini_env:${envId}`, nodeType: 'gemini_env', nodeId: envId, schedulable: true }],
    }),
    resolveProxy: () => 'socks5h://u:p@192.0.2.10:1080',
    callHost: async (op) => {
      if (op === 'list') {
        return {
          payload_state: 'installed',
          environments: [
            {
              id: envId,
              name: 'test-env',
              proxy_id: 'px-1',
              auth_state: 'authorized',
              auth_method: 'oauth',
              runtime_ready: true,
              models_discovered: true,
              models: ['gemini-2.5-pro'],
              account: { state: 'ok', email: 'pin@example.com', quotas: [], credits: [] },
            },
          ],
        }
      }
      throw new Error(`unexpected host op: ${op}`)
    },
    callHostStream: async (_op, payload) => {
      dispatchedModels.push(payload.model)
      return {
        statusCode: 200,
        headers: { 'content-type': 'text/event-stream' },
        async *[Symbol.asyncIterator]() {
          yield Buffer.from(
            `data: ${JSON.stringify({
              candidates: [{ content: { role: 'model', parts: [{ text: 'ok' }] }, finishReason: 'STOP' }],
            })}\n\n`,
          )
        },
        destroy() {},
      }
    },
  })
  await pinScheduler.stream({
    model: 'gemini-4-argon',
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
    pinNodeKey: `gemini_env:${envId}`,
    strictPin: true,
    isAdminDiagnostic: true,
  })
  assert.equal(dispatchedModels.length, 1)
  assert.match(dispatchedModels[0], /^gemini-4-argon(?:-(?:minimal|low|medium|high|xhigh))?$/)
})
