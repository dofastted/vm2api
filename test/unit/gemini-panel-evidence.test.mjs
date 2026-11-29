import assert from 'node:assert/strict'
import test from 'node:test'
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
  assert.deepEqual(partial.exhausted_models, ['gemini-4-neon-high'])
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
