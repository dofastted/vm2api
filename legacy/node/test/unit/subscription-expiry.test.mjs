import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { createGeminiPanelHandler } from '../../src/lib/gemini/routes.mjs'
import { createGeminiSlotPrefs } from '../../src/lib/gemini/slot-prefs.mjs'
import { parseSubscriptionExpiresAt } from '../../src/lib/vm/subscription-expiry.mjs'
import { summarizeVm } from '../../src/lib/vm/vm-registry.mjs'
import { writeCodexAccounts } from '../../src/lib/vm/codex-slot.mjs'

function makeJwt(payload) {
  const head = Buffer.from(JSON.stringify({ alg: 'none', typ: 'JWT' })).toString('base64url')
  const body = Buffer.from(JSON.stringify(payload)).toString('base64url')
  return `${head}.${body}.sig`
}

function seedVm(root, id, extra = {}) {
  const dir = path.join(root, 'vms')
  fs.mkdirSync(path.join(dir, id), { recursive: true })
  const vm = {
    id,
    name: id,
    status: 'stopped',
    schedulable: true,
    policy: { maxConcurrency: 2 },
    ...extra,
  }
  fs.writeFileSync(path.join(dir, `${id}.json`), JSON.stringify(vm))
  return vm
}

function panelHandler(project, body) {
  const response = {}
  const handlePanel = createPanelHandler({
    cfg: { paths: { project }, vm: { id: null } },
    requireAuth(req) {
      req.apiKeyKind = 'master'
      req.panelRole = 'admin'
      return true
    },
    json(_res, status, payload) {
      response.status = status
      response.body = payload
      return true
    },
    readBody: async () => body,
    proxyPool: { unbindVm() {} },
  })
  return { handlePanel, response }
}

test('parseSubscriptionExpiresAt normalizes calendar dates and ISO timestamps while rejecting invalid calendar days', () => {
  assert.deepEqual(parseSubscriptionExpiresAt(null), { ok: true, value: null })
  assert.deepEqual(parseSubscriptionExpiresAt('  '), { ok: true, value: null })
  assert.deepEqual(parseSubscriptionExpiresAt('2026-12-31'), { ok: true, value: '2026-12-31' })
  assert.deepEqual(parseSubscriptionExpiresAt('2028-02-29'), { ok: true, value: '2028-02-29' })
  assert.deepEqual(parseSubscriptionExpiresAt('2026-12-15T08:30:00+00:00'), {
    ok: true,
    value: '2026-12-15T08:30:00.000Z',
  })

  for (const bad of ['2026-02-30', '2026-02-30T10:00:00Z', '2026-13-01', 'not-a-date', true, {}, 123]) {
    assert.equal(parseSubscriptionExpiresAt(bad).ok, false, `expected reject for ${String(bad)}`)
  }
})

test('PATCH /api/panel/vms/:id sets, clears, and account-guards manual subscription expiry for Claude and Codex', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-sub-expiry-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))

  // 1. Claude slot manual registration
  seedVm(root, 'cc-01', {
    platform: 'anthropic',
    family: 'claude',
    claude: {
      account_uuid: 'acc-claude-1',
      email: 'claude1@example.com',
      has_access: true,
    },
  })

  {
    const { handlePanel, response } = panelHandler(root, { subscription_expires_at: '2026-02-30' })
    await handlePanel({ method: 'PATCH' }, {}, new URL('http://localhost/api/panel/vms/cc-01'))
    assert.equal(response.status, 400)
    assert.equal(response.body.error.code, 'invalid_subscription_expires_at')
  }

  {
    const { handlePanel, response } = panelHandler(root, { subscription_expires_at: '2026-12-20' })
    await handlePanel({ method: 'PATCH' }, {}, new URL('http://localhost/api/panel/vms/cc-01'))
    assert.equal(response.status, 200)
    assert.equal(response.body.data.vm.subscription_expires_at, '2026-12-20')
    assert.equal(response.body.data.vm.subscription_expires_source, 'manual')

    const listReq = panelHandler(root)
    await listReq.handlePanel({ method: 'GET' }, {}, new URL('http://localhost/api/panel/vms'))
    assert.equal(listReq.response.status, 200)
    const listedCc = listReq.response.body.data.items.find((item) => item.id === 'cc-01')
    assert.equal(listedCc?.subscription_expires_at, '2026-12-20')
    assert.equal(listedCc?.subscription_expires_source, 'manual')
  }

  // Replacing the bound Claude account invalidates the previous account's manual date.
  const rawClaude = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'cc-01.json'), 'utf8'))
  rawClaude.claude.account_uuid = 'acc-claude-2'
  fs.writeFileSync(path.join(root, 'vms', 'cc-01.json'), JSON.stringify(rawClaude))
  const replacedClaude = summarizeVm(rawClaude, root)
  assert.equal(replacedClaude.subscription_expires_at, null)
  assert.equal(replacedClaude.subscription_expires_source, null)

  // Clearing returns null cleanly.
  {
    const { handlePanel, response } = panelHandler(root, { subscription_expires_at: null })
    await handlePanel({ method: 'PATCH' }, {}, new URL('http://localhost/api/panel/vms/cc-01'))
    assert.equal(response.status, 200)
    assert.equal(response.body.data.vm.subscription_expires_at, null)
    assert.equal(response.body.data.vm.subscription_expires_source, null)
  }

  // 1b. Setting manual expiry on a vacant slot (no account_uuid/email), then clearing credentials
  // removes subscription_expires_at/account so importing another account cannot inherit the old date.
  seedVm(root, 'cc-vacant', {
    platform: 'anthropic',
    family: 'claude',
  })
  {
    const { handlePanel, response } = panelHandler(root, { subscription_expires_at: '2026-12-30' })
    await handlePanel({ method: 'PATCH' }, {}, new URL('http://localhost/api/panel/vms/cc-vacant'))
    assert.equal(response.status, 200)
    assert.equal(response.body.data.vm.subscription_expires_at, '2026-12-30')
  }
  {
    const prevMock = process.env.KIN_CRS_MOCK
    process.env.KIN_CRS_MOCK = '1'
    t.after(() => {
      if (prevMock === undefined) delete process.env.KIN_CRS_MOCK
      else process.env.KIN_CRS_MOCK = prevMock
    })
    const { handlePanel, response } = panelHandler(root, {})
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/cc-vacant/credential/clear'))
    assert.equal(response.status, 200)
  }
  {
    const rawVacant = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'cc-vacant.json'), 'utf8'))
    assert.equal(rawVacant.subscription_expires_at, undefined)
    assert.equal(rawVacant.subscription_expires_account, undefined)
    rawVacant.claude = { account_uuid: 'new-acc', email: 'new@example.com', has_access: true }
    fs.writeFileSync(path.join(root, 'vms', 'cc-vacant.json'), JSON.stringify(rawVacant))
    const reimported = summarizeVm(rawVacant, root)
    assert.equal(reimported.subscription_expires_at, null)
    assert.equal(reimported.subscription_expires_source, null)
  }

  // 2. Codex slot: OAuth fallback -> manual override -> clear back to OAuth -> account replacement drops manual
  const oauthUntil = '2026-12-08T16:09:47.000Z'
  seedVm(root, 'cx-01', {
    platform: 'openai',
    family: 'codex',
    codex_kernel: true,
  })
  writeCodexAccounts(root, 'cx-01', [
    {
      id: 'acc-1',
      email: 'gpt1@example.com',
      chatgpt_account_id: 'chatgpt-acc-1',
      access_token: 'at-1',
      refresh_token: 'rt-1',
      id_token: makeJwt({
        'https://api.openai.com/auth': {
          chatgpt_account_id: 'chatgpt-acc-1',
          chatgpt_subscription_active_until: oauthUntil,
        },
      }),
    },
  ])

  const initialCodex = summarizeVm(JSON.parse(fs.readFileSync(path.join(root, 'vms', 'cx-01.json'), 'utf8')), root)
  assert.equal(initialCodex.chatgpt_subscription_active_until, oauthUntil)
  assert.equal(initialCodex.subscription_expires_at, oauthUntil)
  assert.equal(initialCodex.subscription_expires_source, 'oauth')

  {
    const { handlePanel, response } = panelHandler(root, { subscription_expires_at: '2027-01-08' })
    await handlePanel({ method: 'PATCH' }, {}, new URL('http://localhost/api/panel/vms/cx-01'))
    assert.equal(response.status, 200)
    assert.equal(response.body.data.vm.chatgpt_subscription_active_until, oauthUntil)
    assert.equal(response.body.data.vm.subscription_expires_at, '2027-01-08')
    assert.equal(response.body.data.vm.subscription_expires_source, 'manual')
  }

  // Replacing Codex account drops previous account's manual override and falls back to new account's OAuth/null.
  const swappedOauthUntil = '2027-03-01T00:00:00.000Z'
  writeCodexAccounts(root, 'cx-01', [
    {
      id: 'acc-2',
      email: 'gpt2@example.com',
      chatgpt_account_id: 'chatgpt-acc-2',
      access_token: 'at-2',
      refresh_token: 'rt-2',
      id_token: makeJwt({
        'https://api.openai.com/auth': {
          chatgpt_account_id: 'chatgpt-acc-2',
          chatgpt_subscription_active_until: swappedOauthUntil,
        },
      }),
    },
  ])
  const swappedCodex = summarizeVm(JSON.parse(fs.readFileSync(path.join(root, 'vms', 'cx-01.json'), 'utf8')), root)
  assert.equal(swappedCodex.subscription_expires_at, swappedOauthUntil)
  assert.equal(swappedCodex.subscription_expires_source, 'oauth')

  // Restore original Codex account, then clear manual override back to OAuth.
  writeCodexAccounts(root, 'cx-01', [
    {
      id: 'acc-1',
      email: 'gpt1@example.com',
      chatgpt_account_id: 'chatgpt-acc-1',
      access_token: 'at-1',
      refresh_token: 'rt-1',
      id_token: makeJwt({
        'https://api.openai.com/auth': {
          chatgpt_account_id: 'chatgpt-acc-1',
          chatgpt_subscription_active_until: oauthUntil,
        },
      }),
    },
  ])

  {
    const { handlePanel, response } = panelHandler(root, { subscription_expires_at: null })
    await handlePanel({ method: 'PATCH' }, {}, new URL('http://localhost/api/panel/vms/cx-01'))
    assert.equal(response.status, 200)
    assert.equal(response.body.data.vm.subscription_expires_at, oauthUntil)
    assert.equal(response.body.data.vm.subscription_expires_source, 'oauth')
  }
})

test('Gemini slotPrefs and PATCH /environments/:id persist and account-guard subscription expiry', async () => {
  const settingsMap = new Map()
  const slotPrefs = createGeminiSlotPrefs({
    settingsRepo: {
      get: (k, f) => (settingsMap.has(k) ? settingsMap.get(k) : f),
      set: (k, v) => settingsMap.set(k, v),
    },
  })

  const envState = {
    id: 'gem-01',
    name: 'Host Gemini 01',
    proxy_id: 'px-01',
    auth_state: 'authorized',
    auth_method: 'oauth',
    runtime_ready: true,
    max_concurrency: 10,
    models_discovered: true,
    models: ['gemini-2.5-pro'],
    account: { state: 'ok', email: 'g1@example.com', quotas: [], credits: [] },
  }

  let nextBody = {}
  const handler = createGeminiPanelHandler({
    json(res, status, payload) {
      res.statusCode = status
      res.body = payload
      return true
    },
    readBody: async () => nextBody,
    proxyPool: () => ({
      snapshot: () => ({ proxies: [{ id: 'px-01', enabled: true, status: 'ok', owner_user_id: null }] }),
      getProxyByIdWithAuth: () => ({ url: 'socks5://192.0.2.10:1080' }),
    }),
    poolScheduler: () => ({ inflight: new Map() }),
    geminiSlotPrefs: slotPrefs,
    callHost: async (op) => {
      if (op === 'list') return { payload_state: 'installed', environments: [envState] }
      if (op === 'get') return envState
      throw new Error(`unexpected op: ${op}`)
    },
  })

  const call = async (method, urlPath, body = {}) => {
    nextBody = body
    const res = {
      statusCode: 200,
      headers: {},
      body: null,
      setHeader(k, v) {
        this.headers[k] = v
      },
    }
    await handler({ method, url: urlPath, headers: {} }, res, urlPath)
    return res
  }

  const bad = await call('PATCH', '/api/panel/gemini/environments/gem-01', { subscription_expires_at: '2026-02-30' })
  assert.equal(bad.statusCode, 400)
  assert.equal(bad.body.error.code, 'invalid_subscription_expires_at')

  const okSet = await call('PATCH', '/api/panel/gemini/environments/gem-01', {
    subscription_expires_at: '2026-12-25',
  })
  assert.equal(okSet.statusCode, 200)
  assert.equal(okSet.body.data.subscription_expires_at, '2026-12-25')
  assert.equal(okSet.body.data.subscription_expires_source, 'manual')

  // /schedulable returns resolved prefs without leaking internal subscription_expires_account guard field.
  const schedRes = await call('POST', '/api/panel/gemini/environments/gem-01/schedulable', {
    schedulable: false,
  })
  assert.equal(schedRes.statusCode, 200)
  assert.equal(Object.hasOwn(schedRes.body.data, 'subscription_expires_account'), false)

  // Account replacement on Gemini environment hides stale manual date from the previous email.
  envState.account.email = 'g2@example.com'
  const afterSwap = await call('GET', '/api/panel/gemini/environments/gem-01')
  assert.equal(afterSwap.statusCode, 200)
  assert.equal(afterSwap.body.data.subscription_expires_at, undefined)

  // Restoring email re-attaches, then clearing removes it.
  envState.account.email = 'g1@example.com'
  const okClear = await call('PATCH', '/api/panel/gemini/environments/gem-01/prefs', {
    subscription_expires_at: null,
  })
  assert.equal(okClear.statusCode, 200)
  assert.equal(okClear.body.data.subscription_expires_at, undefined)
})
