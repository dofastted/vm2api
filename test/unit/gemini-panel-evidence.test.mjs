import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import {
  EvidenceStore,
  isRustDataplaneEvidenceOwned,
  normalizeEvidenceConfig,
} from '../../src/lib/admin/evidence-store.mjs'
import {
  createGeminiInferenceEvidence,
  inferenceEvidenceBinding,
  completedInferenceEvidence,
  INFERENCE_EVIDENCE_TTL_MS,
} from '../../src/lib/gemini/inference-evidence.mjs'
import { summarizeGeminiQuota, evaluateGeminiQuota } from '../../src/lib/gemini/quota-admission.mjs'

test('completion evidence survives store recreation but not identity/proxy changes or expiry', () => {
  let clock = Date.parse('2026-11-29T00:00:00Z')
  const db = new Map()
  const settingsRepo = { get: (k, fallback) => db.get(k) ?? fallback, set: (k, v) => db.set(k, v) }
  const env = { id: 'env-1', inference_binding: 'a'.repeat(64) }
  const binding = inferenceEvidenceBinding(env, 'socks5://fixture-secret@localhost:1080')
  const opts = { settingsRepo, now: () => clock }
  createGeminiInferenceEvidence(opts).record(env.id, binding, { model: 'gemini-4-neon-high' })
  const store = createGeminiInferenceEvidence(opts)
  assert.equal(store.view(env.id, binding).valid, true)
  assert.equal(store.view(env.id, inferenceEvidenceBinding(env, 'socks5://changed@localhost:1080')), null)
  assert.equal(
    store.view(
      env.id,
      inferenceEvidenceBinding({ ...env, inference_binding: 'b'.repeat(64) }, 'socks5://fixture-secret@localhost:1080'),
    ),
    null,
  )
  assert.equal(store.view('env-2', binding), null)
  assert.equal(
    store.view(
      env.id,
      inferenceEvidenceBinding({ ...env, owner_user_id: 'new-owner' }, 'socks5://fixture-secret@localhost:1080'),
    ),
    null,
  )
  const originalTime = store.view(env.id, binding).finished_at
  store.record(env.id, binding, { model: 'old-model', finishedAt: clock - 10000 })
  assert.equal(store.view(env.id, binding).finished_at, originalTime)

  assert.equal(inferenceEvidenceBinding({ id: env.id }, 'proxy'), null)
  assert.doesNotMatch(JSON.stringify([...db.values()]), /fixture-secret|localhost/)
  assert.deepEqual(Object.keys(store.view(env.id, binding)).sort(), [
    'expires_at',
    'finished_at',
    'model',
    'source',
    'valid',
  ])
  clock += INFERENCE_EVIDENCE_TTL_MS
  assert.equal(store.view(env.id, binding).valid, false)
  assert.doesNotThrow(() =>
    createGeminiInferenceEvidence({
      settingsRepo: {
        set() {
          throw Error('offline')
        },
      },
    }).record(env.id, binding, { model: 'gemini-4-neon-high' }),
  )
})

test('only protocol-complete visible inference is success evidence', () => {
  const ok = { sawFinish: true, text: 'answer', stopReason: 'stop', finishReason: 'STOP' }
  assert.equal(completedInferenceEvidence(ok), true)
  assert.equal(completedInferenceEvidence({ ...ok, text: '', toolCalls: [{}], stopReason: 'tool' }), true)
  assert.equal(completedInferenceEvidence({ ...ok, text: '', images: [{}] }), true)
  for (const result of [
    { ...ok, sawFinish: false },
    { ...ok, error: {} },
    { ...ok, text: '', usage: { total_tokens: 12 } },
    { ...ok, stopReason: 'length' },
    { ...ok, finishReason: 'MAX_TOKENS', toolCalls: [{}] },
    { ...ok, text: "You've hit your limit. Try later." },
    { ...ok, providerResult: { provider_complete: false } },
    { ...ok, text: '', providerResult: { provider_complete: true, visible_output: true } },
  ])
    assert.equal(completedInferenceEvidence(result), false)
  assert.equal(completedInferenceEvidence(ok, { localToolDrain: true }), false)
  assert.equal(completedInferenceEvidence(ok, { cancelled: true }), false)
})

test('panel quota summary uses model-specific admission and only enabled candidates', () => {
  const now = Date.parse('2026-11-29T00:00:00Z')
  const reset = new Date(now + 3600000).toISOString()
  const account = {
    checked_at: new Date(now).toISOString(),
    quota_groups: [
      {
        windows: [
          { id: 'gemini-weekly', remaining_fraction: 0, reset_at: reset },
          { id: '3p-weekly', remaining_fraction: 1, reset_at: reset },
        ],
      },
    ],
  }
  assert.equal(summarizeGeminiQuota(account, ['gemini-4-neon-high'], now).state, 'exhausted')
  const partial = summarizeGeminiQuota(account, ['gemini-4-neon-high', 'claude-sonnet-4-6'], now)
  assert.equal(partial.state, 'partial')
  assert.deepEqual(partial.exhausted_models, ['gemini-4-neon'])
  assert.equal(partial.reset_at, reset)
  assert.equal(summarizeGeminiQuota(account, [], now).state, 'unknown')
  assert.equal(summarizeGeminiQuota({}, ['gemini-4-neon-high'], now).state, 'unknown')
  assert.equal(summarizeGeminiQuota(account, ['gemini-4-neon-high'], now + 3600000).state, 'unknown')
  account.quota_groups[0].windows[0].remaining_fraction = 0.5
  assert.equal(summarizeGeminiQuota(account, ['gemini-4-neon-high'], now).state, 'available')
  const stale = { ...account, checked_at: new Date(now - 7200000).toISOString() }
  assert.equal(summarizeGeminiQuota(stale, ['gemini-4-neon-high'], now).state, 'unknown')
  assert.equal(summarizeGeminiQuota(stale, ['gemini-4-neon-high'], now).snapshot_state, 'stale')

  for (const value of [null, '0', -1, 2, NaN]) {
    account.quota_groups[0].windows[0].remaining_fraction = value
    assert.equal(summarizeGeminiQuota(account, ['gemini-4-neon-high'], now).state, 'unknown')
  }
})

test('panel projection uses model policy, live request count and private identity-bound evidence', async (t) => {
  const { createGeminiPanelHandler } = await import('../../src/lib/gemini/routes.mjs')
  const { setGeminiModelPolicyTestHooks, saveGeminiModelPolicy, getGeminiModelPolicy } = await import(
    '../../src/lib/protocol/gemini-model-policy.mjs'
  )
  const settings = new Map()
  setGeminiModelPolicyTestHooks({
    settings: { get: (key, fallback) => settings.get(key) ?? fallback, set: (key, value) => settings.set(key, value) },
  })
  t.after(() => setGeminiModelPolicyTestHooks(null))
  saveGeminiModelPolicy({ ...getGeminiModelPolicy(), allow_third_party_models: false })
  const now = Date.now()
  const env = {
    id: 'env-panel',
    name: 'Panel',
    proxy_id: 'proxy-panel',
    auth_method: 'oauth',
    auth_state: 'authorized',
    inference_binding: 'a'.repeat(64),
    models_discovered: true,
    models: ['gemini-4-neon-high', 'claude-sonnet-4-6'],
    active_slots: 0,
    max_concurrency: 10,
    account: {
      state: 'ok',
      checked_at: new Date(now).toISOString(),
      quotas: [],
      quota_groups: [
        {
          name: 'test',
          windows: [
            {
              id: 'gemini-weekly',
              period: 'weekly',
              remaining_fraction: 0,
              reset_at: new Date(now + 3600000).toISOString(),
            },
            {
              id: '3p-weekly',
              period: 'weekly',
              remaining_fraction: 1,
              reset_at: new Date(now + 3600000).toISOString(),
            },
          ],
        },
      ],
    },
  }
  const proxyUrl = 'socks5h://private-fixture@192.0.2.11:1080'
  const proof = createGeminiInferenceEvidence({ now: () => now })
  proof.record(env.id, inferenceEvidenceBinding(env, proxyUrl), { model: 'gemini-4-neon-high' })
  let payload
  const panel = createGeminiPanelHandler({
    json: (_res, status, body) => {
      assert.equal(status, 200)
      payload = body.data
    },
    readBody: async () => ({}),
    proxyPool: () => ({
      snapshot: () => ({ proxies: [{ id: env.proxy_id, enabled: true, status: 'ok' }] }),
      getProxyByIdWithAuth: () => ({ id: env.proxy_id, url: proxyUrl }),
    }),
    callHost: async () => ({ payload_state: 'installed', environments: [env] }),
    geminiScheduler: {
      inflightOf: () => 3,
      completionEvidence: (value, proxy) => proof.view(value.id, inferenceEvidenceBinding(value, proxy)),
    },
    now: () => now,
  })
  const get = async () => {
    await panel({ method: 'GET', url: '/api/panel/gemini' }, { setHeader() {} }, '/api/panel/gemini')
    return payload.environments[0]
  }
  const first = await get()
  assert.equal(first.inflight, 3)
  assert.equal(first.quota_status.state, 'exhausted')
  assert.equal(first.quota_status.model_count, 1)
  assert.equal(first.last_business_success.valid, true)
  assert.doesNotMatch(JSON.stringify(payload), /private-fixture|inference_binding|aaaaaaaaaaaaaaaa/)
  saveGeminiModelPolicy({ ...getGeminiModelPolicy(), allow_third_party_models: true })
  assert.equal((await get()).quota_status.state, 'partial')
  env.inference_binding = 'b'.repeat(64)
  assert.equal((await get()).last_business_success, null)
})

test('completion evidence persists in SQLite settings across connection restart', async () => {
  const { DatabaseSync } = await import('node:sqlite')
  const { SettingsRepo } = await import('../../src/lib/db/repos/settings-repo.mjs')
  const fs = await import('node:fs')
  const os = await import('node:os')
  const path = await import('node:path')
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-evidence-'))
  let db = new DatabaseSync(path.join(dir, 'evidence.db'))
  try {
    db.exec('CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT, updated_at TEXT)')
    const binding = 'a'.repeat(64)
    createGeminiInferenceEvidence({ settingsRepo: new SettingsRepo(db) }).record('env-1', binding, {
      model: 'gemini-4-neon-high',
    })
    db.close()
    db = new DatabaseSync(path.join(dir, 'evidence.db'))
    const recovered = createGeminiInferenceEvidence({ settingsRepo: new SettingsRepo(db) }).view('env-1', binding)
    assert.equal(recovered.valid, true)
    assert.equal(recovered.source, 'business')
  } finally {
    db.close()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('a known window does not hide other unknown or expired applicable quota windows', () => {
  const now = Date.parse('2026-11-29T00:00:00Z')
  const future = new Date(now + 3600000).toISOString()
  const past = new Date(now - 1000).toISOString()
  const model = 'gemini-4-neon-high'
  for (const second of [
    { id: 'gemini-weekly', remaining_fraction: null, reset_at: future },
    { id: 'gemini-weekly', remaining_fraction: 0.5, reset_at: past },
    { id: 'gemini-weekly', remaining_fraction: 0, reset_at: past },
  ]) {
    const account = {
      checked_at: new Date(now).toISOString(),
      quota_groups: [{ windows: [{ id: 'gemini-5h', remaining_fraction: 0.5, reset_at: future }, second] }],
    }
    const summary = summarizeGeminiQuota(account, [model], now)
    assert.equal(summary.state, 'unknown')
    assert.equal(summary.unknown_count, 1)
    assert.equal(
      evaluateGeminiQuota(account, { publicId: model, upstreamModel: model, quotaGroup: 'gemini' }, now).exhausted,
      false,
    )
    account.quota_groups[0].windows[0].remaining_fraction = 0
    assert.equal(summarizeGeminiQuota(account, [model], now).state, 'exhausted')
  }
})

test('Gemini panel /usage and /usage-probe endpoints: single-flight, accountView usage fields, and error mapping', async () => {
  const { createGeminiPanelHandler } = await import('../../src/lib/gemini/routes.mjs')
  const now = Date.parse('2026-12-02T07:00:00Z')
  const proxyUrl = 'socks5h://secret-user:secret-pass@192.0.2.21:1080'
  const envState = {
    id: 'gem-usage-1',
    name: 'Gemini Usage 1',
    proxy_id: 'px-1',
    auth_method: 'oauth',
    auth_state: 'authorized',
    models_discovered: true,
    models: ['gemini-4-hydrogen'],
    account: {
      state: 'ok',
      checked_at: new Date(now).toISOString(),
      data_at: new Date(now).toISOString(),
      usage_source: 'agy_usage',
      usage_probed_at: new Date(now).toISOString(),
      quota_groups: [
        {
          name: 'Gemini Models',
          windows: [
            {
              id: 'gemini-weekly',
              period: 'weekly',
              remaining_fraction: 0.976,
              reset_at: '2026-12-08T06:24:40Z',
            },
            {
              id: 'gemini-5h',
              period: '5h',
              remaining_fraction: 0.979,
              reset_at: '2026-12-02T07:24:40Z',
            },
          ],
        },
      ],
    },
  }

  let catalogInvalidations = 0
  let usageProbeCalls = 0
  let releaseGate = null
  let nextProbeMode = 'ok'
  const routing = {
    gemini: {
      pool: {
        usage_probe_interval_secs: 60,
        usage_probe_concurrency: 2,
        usage_probe_timeout_ms: 15_000,
        usage_probe_account_ids: ['gem-usage-1'],
      },
    },
  }

  const panel = createGeminiPanelHandler({
    json: (_res, status, body) => ({ status, body }),
    readBody: async (req) => req.body || {},
    proxyPool: () => ({
      snapshot: () => ({ proxies: [{ id: 'px-1', enabled: true, status: 'ok' }] }),
      getProxyByIdWithAuth: () => ({ id: 'px-1', url: proxyUrl }),
    }),
    getRoutingConfig: () => routing,
    geminiScheduler: {
      invalidateCatalogCache: () => {
        catalogInvalidations += 1
      },
      clearRestriction: () => {},
    },
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: [envState] }
      if (op === 'get') return payload?.id === envState.id ? envState : null
      if (op === 'usage-probe') {
        usageProbeCalls += 1
        if (releaseGate) await releaseGate
        if (nextProbeMode === 'auth_error') {
          const err = new Error('gemini_oauth_required')
          err.code = 'gemini_oauth_required'
          err.status = 401
          throw err
        }
        return {
          ok: true,
          id: envState.id,
          source: 'agy_usage',
          checked_at: envState.account.checked_at,
          usage_probed_at: envState.account.usage_probed_at,
          quota_groups: envState.account.quota_groups,
          environment: envState,
        }
      }
      return {}
    },
    now: () => now,
  })

  assert.equal(typeof panel.usageProbeMonitor?.reconfigure, 'function')

  // 1) Concurrent POST /environments/:id/usage merges into a single host usage-probe call
  let unlock
  releaseGate = new Promise((resolve) => {
    unlock = resolve
  })
  const resObj = { setHeader() {} }
  const p1 = panel({ method: 'POST' }, resObj, `/api/panel/gemini/environments/${envState.id}/usage`)
  const p2 = panel({ method: 'POST' }, resObj, `/api/panel/gemini/environments/${envState.id}/usage`)
  await new Promise((r) => setTimeout(r, 15))
  unlock()
  releaseGate = null
  const [r1, r2] = await Promise.all([p1, p2])
  assert.equal(usageProbeCalls, 1)
  assert.equal(catalogInvalidations >= 1, true)
  for (const res of [r1, r2]) {
    assert.equal(res.status, 200)
    assert.equal(res.body.ok, true)
    assert.equal(res.body.id, envState.id)
    assert.equal(res.body.source, 'agy_usage')
    assert.equal(res.body.environment.account.usage_source, 'agy_usage')
    assert.equal(res.body.environment.account.usage_probed_at, envState.account.usage_probed_at)
    assert.equal(res.body.environment.account.quota_groups.length, 1)
    assert.equal(res.body.data.environment.id, envState.id)
    assert.doesNotMatch(JSON.stringify(res.body), /secret-user|secret-pass/)
  }

  // 2) GET /usage-probe returns monitor status + policy
  const statusRes = await panel({ method: 'GET' }, resObj, '/api/panel/gemini/usage-probe')
  assert.equal(statusRes.status, 200)
  assert.equal(statusRes.body.data.policy.usage_probe_interval_secs, 60)
  assert.deepEqual(statusRes.body.data.policy.usage_probe_account_ids, ['gem-usage-1'])

  // 3) POST /usage-probe batch run with explicit account_ids
  const batchRes = await panel(
    { method: 'POST', body: { account_ids: [envState.id] } },
    resObj,
    '/api/panel/gemini/usage-probe',
  )
  assert.equal(batchRes.status, 200)
  assert.equal(batchRes.body.data.succeeded, 1)
  assert.equal(usageProbeCalls, 2)

  // 4) Auth error maps to 401 gemini_oauth_required without leaking credentials
  nextProbeMode = 'auth_error'
  const errRes = await panel({ method: 'POST' }, resObj, `/api/panel/gemini/environments/${envState.id}/usage`)
  assert.equal(errRes.status, 401)
  assert.equal(errRes.body.ok, false)
  assert.equal(errRes.body.error.code, 'gemini_oauth_required')
  assert.doesNotMatch(JSON.stringify(errRes.body), /secret-user|secret-pass/)
})

test('P1-1: EvidenceStore defaults max_pending_mb to 128 and skips Node capture/timer when embedded Rust owns all dataplanes', (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-ev-p1-1-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))

  // Default max_pending_mb lowered 512 -> 128; explicit config still wins.
  assert.equal(normalizeEvidenceConfig({}, {}).max_pending_mb, 128)
  assert.equal(normalizeEvidenceConfig({ max_pending_mb: 320 }, {}).max_pending_mb, 320)

  // Ownership detection matches Rust DataplaneMode / DataplanePlatforms semantics.
  assert.equal(isRustDataplaneEvidenceOwned({}), false)
  assert.equal(isRustDataplaneEvidenceOwned({ KIN_GATEWAY_EMBEDDED: '1', KIN_RUST_DATAPLANE_MODE: 'off' }), false)
  assert.equal(isRustDataplaneEvidenceOwned({ KIN_GATEWAY_EMBEDDED: '1', KIN_RUST_DATAPLANE_MODE: 'anthropic' }), false)
  assert.equal(isRustDataplaneEvidenceOwned({ KIN_GATEWAY_EMBEDDED: '1', KIN_RUST_DATAPLANE_MODE: 'all' }), true)
  assert.equal(isRustDataplaneEvidenceOwned({ KIN_GATEWAY_EMBEDDED: '1', KIN_RUST_DATAPLANE_MODE: '*' }), true)
  assert.equal(
    isRustDataplaneEvidenceOwned({
      KIN_GATEWAY_EMBEDDED: '1',
      KIN_RUST_DATAPLANE_MODE: 'all',
      KIN_RUST_DATAPLANE_PLATFORMS: 'anthropic',
    }),
    false,
  )
  assert.equal(
    isRustDataplaneEvidenceOwned({
      KIN_GATEWAY_EMBEDDED: '1',
      KIN_RUST_DATAPLANE_PLATFORMS: 'anthropic,codex,gemini,api',
    }),
    true,
  )
  assert.equal(
    isRustDataplaneEvidenceOwned({
      KIN_GATEWAY_EMBEDDED: '1',
      KIN_RUST_DATAPLANE_MODE: 'all',
      KIN_EVIDENCE_NODE_CAPTURE: '1',
    }),
    false,
  )

  const sampleReq = {
    summary: { request_id: 'req-1', status: 200, account_id: 'a1', vm_id: 'vm-1', session_id: 's1', input_tokens: 10 },
    inboundBody: { model: 'claude-sonnet-4-6', messages: [{ role: 'user', content: 'hi' }] },
  }

  // Embedded + Rust full dataplane: capture disabled, no pending staging, start()/setConfig() spawn no timer.
  const delegatedStore = new EvidenceStore({
    dataDir: dir,
    config: { enabled: true },
    env: { KIN_GATEWAY_EMBEDDED: '1', KIN_RUST_DATAPLANE_MODE: 'all' },
  })
  t.after(() => delegatedStore.stop())
  assert.equal(delegatedStore.config.max_pending_mb, 128)
  assert.equal(delegatedStore.captureEnabled(), false)
  delegatedStore.start()
  assert.equal(delegatedStore._timer, null, 'must not start flush timer when Rust owns all dataplanes')
  delegatedStore.setConfig({ enabled: true, max_pending_mb: 256 })
  assert.equal(delegatedStore._timer, null, 'setConfig must not start flush timer when Rust owns all dataplanes')
  assert.equal(delegatedStore.onRequestFinished(sampleReq), null)
  assert.equal(delegatedStore.stats().pending_sessions, 0)

  // Non-embedded or partial Rust dataplane keeps normal Node capture + timer.
  const partialStore = new EvidenceStore({
    dataDir: dir,
    config: { enabled: true },
    env: { KIN_GATEWAY_EMBEDDED: '1', KIN_RUST_DATAPLANE_MODE: 'anthropic' },
  })
  t.after(() => partialStore.stop())
  assert.equal(partialStore.captureEnabled(), true)
  partialStore.start()
  assert.notEqual(partialStore._timer, null, 'partial Rust dataplane still runs Node evidence timer')
  partialStore.onRequestFinished(sampleReq)
  assert.equal(partialStore.stats().pending_sessions, 1)
  partialStore.stop()

  // Explicit KIN_EVIDENCE_NODE_CAPTURE=1 overrides embedded skip.
  const forcedStore = new EvidenceStore({
    dataDir: dir,
    config: { enabled: true },
    env: { KIN_GATEWAY_EMBEDDED: '1', KIN_RUST_DATAPLANE_MODE: 'all', KIN_EVIDENCE_NODE_CAPTURE: '1' },
  })
  t.after(() => forcedStore.stop())
  assert.equal(forcedStore.captureEnabled(), true)
  forcedStore.onRequestFinished(sampleReq)
  assert.equal(forcedStore.stats().pending_sessions, 1)
})
