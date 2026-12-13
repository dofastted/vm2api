import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import {
  nodeEgressProxyUrl,
  startNodeEgressSocks,
  stopNodeEgressSocks,
} from '../../src/lib/cluster/node-egress-socks.mjs'
import { stopSharedCodexKernel, writeCodexKernelConfig } from '../../src/lib/transport/codex-kernel-supervisor.mjs'
import {
  enrichCodexAccountIdentity,
  migrateCodexSlotToHost,
  parseCodexCredentialInput,
  readCodexAccounts,
  summarizeCodexSlot,
  upsertCodexAccount,
  writeCodexAccounts,
} from '../../src/lib/vm/codex-slot.mjs'
import { destroySlot } from '../../src/lib/vm/slot-runtime.mjs'

test('parseCodexCredentialInput accepts Codex CLI auth.json', () => {
  const parsed = parseCodexCredentialInput({
    tokens: {
      access_token: 'eyJhbGciOiaccess',
      refresh_token: 'rt-1',
      id_token: 'id-1',
    },
    account_id: 'acc-uuid',
  })
  assert.equal(parsed.ok, true)
  assert.equal(parsed.account.access_token, 'eyJhbGciOiaccess')
  assert.equal(parsed.account.refresh_token, 'rt-1')
  assert.equal(parsed.account.chatgpt_account_id, 'acc-uuid')
})

test('parseCodexCredentialInput accepts kernel accounts file', () => {
  const parsed = parseCodexCredentialInput(
    JSON.stringify({
      accounts: [
        {
          id: 'user@example.com',
          access_token: 'at',
          refresh_token: 'rt',
          chatgpt_account_id: 'org-1',
        },
      ],
    }),
  )
  assert.equal(parsed.ok, true)
  assert.equal(parsed.account.email, 'user@example.com')
  assert.equal(parsed.account.chatgpt_account_id, 'org-1')
})

test('parseCodexCredentialInput rejects Claude sessionKey JSON', () => {
  const parsed = parseCodexCredentialInput({ session_key: 'sk-ant-sid01-xxx' })
  assert.equal(parsed.ok, false)
  assert.equal(parsed.error, 'missing_token')
})

test('parseCodexCredentialInput accepts AT-only paste', () => {
  const parsed = parseCodexCredentialInput('eyJhbGciOiaccess', { mode: 'access_token' })
  assert.equal(parsed.ok, true)
  assert.equal(parsed.account.access_token, 'eyJhbGciOiaccess')
  assert.equal(parsed.account.refresh_token, '')
})

test('parseCodexCredentialInput accepts RT-only paste', () => {
  const parsed = parseCodexCredentialInput('rt-only-1\nrt-ignored', { mode: 'refresh_token' })
  assert.equal(parsed.ok, true)
  assert.equal(parsed.account.refresh_token, 'rt-only-1')
  assert.equal(parsed.account.access_token, '')
  assert.equal(parsed.extra_count, 1)
})

test('parseCodexCredentialInput accepts camelCase credentials object', () => {
  const parsed = parseCodexCredentialInput({
    credentials: { accessToken: 'at-2', refreshToken: 'rt-2', idToken: 'id-2' },
  })
  assert.equal(parsed.ok, true)
  assert.equal(parsed.account.access_token, 'at-2')
  assert.equal(parsed.account.refresh_token, 'rt-2')
})

test('parseCodexCredentialInput accepts CPR openai document', () => {
  const parsed = parseCodexCredentialInput({
    documents: [
      { provider: 'xai', document: { refreshToken: 'xai-rt' } },
      { provider: 'openai', document: { accounts: [{ accessToken: 'cpr-at', refreshToken: 'cpr-rt' }] } },
    ],
  })
  assert.equal(parsed.ok, true)
  assert.equal(parsed.account.access_token, 'cpr-at')
  assert.equal(parsed.account.refresh_token, 'cpr-rt')
})

test('parseCodexCredentialInput rejects OPENAI_API_KEY-only client config', () => {
  const parsed = parseCodexCredentialInput({ OPENAI_API_KEY: 'sk-proj-not-oauth' })
  assert.equal(parsed.ok, false)
  assert.equal(parsed.error, 'not_oauth_account')
})

function jwt(payload) {
  const body = Buffer.from(JSON.stringify(payload)).toString('base64url')
  return `header.${body}.sig`
}

test('credential imports resolve explicit email, id_token, then access_token', () => {
  const idToken = jwt({ 'https://api.openai.com/profile': { email: 'id@example.com' } })
  const accessToken = jwt({
    email: 'access@example.com',
    'https://api.openai.com/auth': { chatgpt_account_id: 'acc-jwt' },
  })
  const auth = { tokens: { id_token: idToken, access_token: accessToken, refresh_token: 'rt' } }
  assert.equal(
    parseCodexCredentialInput({ ...auth, email: 'explicit@example.com' }).account.email,
    'explicit@example.com',
  )
  const parsed = parseCodexCredentialInput(JSON.stringify(auth))
  assert.equal(parsed.account.email, 'id@example.com')
  assert.equal(parsed.account.id, 'id@example.com')
  assert.equal(parsed.account.chatgpt_account_id, 'acc-jwt')
  const accessOnly = parseCodexCredentialInput(accessToken, { mode: 'access_token' })
  assert.equal(accessOnly.account.email, 'access@example.com')
  assert.equal(accessOnly.account.access_token, accessToken)
})

test('CPR camelCase tokens resolve identity without treating opaque ids as emails', () => {
  const parsed = parseCodexCredentialInput({
    documents: [
      {
        provider: 'openai',
        document: {
          accounts: [
            {
              id: 'codex',
              credentials: {
                idToken: jwt({ email: 'cpr@example.com' }),
                accessToken: 'opaque-at',
                refreshToken: 'rt',
              },
            },
          ],
        },
      },
    ],
  })
  assert.equal(parsed.account.email, 'cpr@example.com')
  for (const token of ['opaque-at', 'header.invalid.sig', jwt({ sub: 'user-id' })]) {
    const unknown = parseCodexCredentialInput({ id: 'user-id', access_token: token })
    assert.equal(unknown.ok, true)
    assert.equal(unknown.account.email, null)
  }
  assert.equal(parseCodexCredentialInput('rt-only', { mode: 'refresh_token' }).account.email, null)
})

test('legacy credentials show token identity on read without rewriting the credential file', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-legacy-id-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const vmId = 'vm-01'
  const dir = path.join(root, 'vms', vmId)
  fs.mkdirSync(dir, { recursive: true })
  const file = path.join(dir, 'codex-credentials.json')
  const raw = JSON.stringify({
    accounts: [
      {
        id: 'codex',
        access_token: jwt({ 'https://api.openai.com/auth': { chatgpt_account_id: 'legacy-acc' } }),
        id_token: jwt({ 'https://api.openai.com/profile': { email: 'legacy@example.com' } }),
      },
    ],
  })
  fs.writeFileSync(file, raw)
  const summary = summarizeCodexSlot(root, { id: vmId, platform: 'openai', codex: {} })
  assert.equal(summary.email, 'legacy@example.com')
  assert.equal(summary.has_token, true)
  assert.equal(summary.chatgpt_account_id, 'legacy-acc')
  assert.equal(fs.readFileSync(file, 'utf8'), raw)
  assert.equal(readCodexAccounts(root, vmId)[0].email, undefined)
})

test('slot summaries keep account ids separate from missing emails', () => {
  const summary = summarizeCodexSlot(null, {
    id: 'vm-01',
    codex: { has_refresh: true, chatgpt_account_id: 'account-uuid' },
  })
  assert.equal(summary.has_token, true)
  assert.equal(summary.email, null)
  assert.equal(summary.chatgpt_account_id, 'account-uuid')
})

test('all credential writers persist token identity without changing tokens or account ids', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-write-id-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms', 'vm-01'), { recursive: true })
  const accessToken = jwt({ 'https://api.openai.com/profile': { email: 'written@example.com' } })
  writeCodexAccounts(root, 'vm-01', [{ id: 'stable-id', access_token: accessToken, refresh_token: 'rt' }])
  const saved = readCodexAccounts(root, 'vm-01')[0]
  assert.equal(saved.email, 'written@example.com')
  assert.equal(saved.id, 'stable-id')
  assert.equal(saved.access_token, accessToken)
  assert.equal(saved.refresh_token, 'rt')
})

test('refresh preserves explicit identity while credential replacement clears the old account', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-replace-id-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms', 'vm-01'), { recursive: true })
  upsertCodexAccount(root, 'vm-01', {
    id: 'old-id',
    email: 'explicit@example.com',
    chatgpt_account_id: 'old-acc',
    id_token: jwt({ email: 'old@example.com' }),
    access_token: 'old-at',
    refresh_token: 'old-rt',
    expires_at: 123,
    max_concurrency: 4,
  })
  const refreshed = upsertCodexAccount(root, 'vm-01', { access_token: 'new-at', refresh_token: 'new-rt' })
  assert.equal(refreshed.email, 'explicit@example.com')
  assert.equal(refreshed.chatgpt_account_id, 'old-acc')
  const replacement = upsertCodexAccount(root, 'vm-01', { refresh_token: 'other-rt' }, { replaceCredentials: true })
  assert.equal(replacement.email, null)
  assert.equal(replacement.chatgpt_account_id, null)
  assert.equal(replacement.id, 'codex')
  assert.equal(replacement.id_token, undefined)
  assert.equal(replacement.access_token, undefined)
  assert.equal(replacement.expires_at, undefined)
  assert.equal(replacement.max_concurrency, 4)
  const identified = upsertCodexAccount(
    root,
    'vm-01',
    {
      access_token: 'other-at',
      id_token: jwt({ email: 'other@example.com' }),
    },
    { replaceCredentials: true },
  )
  assert.equal(identified.email, 'other@example.com')
  assert.equal(identified.id, 'other@example.com')
})

test('panel import replaces credentials and returns the current account email', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-panel-id-'))
  t.after(async () => {
    await stopSharedCodexKernel({ projectRoot: root }).catch(() => {})
    fs.rmSync(root, { recursive: true, force: true })
  })
  const vmId = 'vm-01'
  fs.mkdirSync(path.join(root, 'vms', vmId), { recursive: true })
  const vmFile = path.join(root, 'vms', `${vmId}.json`)
  fs.writeFileSync(
    vmFile,
    JSON.stringify({
      id: vmId,
      platform: 'openai',
      family: 'codex',
      codex: { email: 'old@example.com', has_access: true, has_refresh: true },
    }),
  )
  upsertCodexAccount(root, vmId, {
    email: 'old@example.com',
    access_token: 'old-at',
    refresh_token: 'old-rt',
    id_token: jwt({ email: 'old@example.com' }),
  })
  for (const [token, expectedEmail] of [
    [jwt({ email: 'new@example.com' }), 'new@example.com'],
    ['opaque-at', null],
  ]) {
    let status
    let response
    const handlePanel = createPanelHandler({
      cfg: { paths: { project: root } },
      routingConfig: { codex: { catalog_client_version: '0.160.0' } },
      requireAuth(req) {
        req.apiKeyKind = 'master'
        req.panelRole = 'admin'
        return true
      },
      readBody: async () => ({ vm_id: vmId, mode: 'access_token', raw: token }),
      json(_res, code, body) {
        status = code
        response = body
        return true
      },
    })
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/import'))
    assert.equal(status, 200)
    assert.equal(response.data.vm.email, expectedEmail)
    assert.equal(response.data.vm.has_token, true)
    const saved = readCodexAccounts(root, vmId)[0]
    assert.equal(saved.email, expectedEmail)
    assert.equal(saved.access_token, token)
    assert.equal(saved.refresh_token, '')
    assert.equal(saved.id_token, '')
    assert.equal(JSON.parse(fs.readFileSync(vmFile, 'utf8')).codex.email, expectedEmail)
  }
})

test('enrichCodexAccountIdentity extracts email from OAuth id_token', () => {
  const idToken = jwt({ email: 'gpt-user@example.com', sub: 'sub-1' })
  const accessToken = jwt({
    'https://api.openai.com/auth': { chatgpt_account_id: 'chatgpt-acc-9' },
  })
  const enriched = enrichCodexAccountIdentity({
    access_token: accessToken,
    refresh_token: 'rt',
    id_token: idToken,
  })
  assert.equal(enriched.email, 'gpt-user@example.com')
  assert.equal(enriched.chatgpt_account_id, 'chatgpt-acc-9')
})

test('upsertCodexAccount persists identity for panel summarizeCodexSlot', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-oauth-id-'))
  const vmId = 'vm-codex-oauth'
  fs.mkdirSync(path.join(root, 'vms', vmId), { recursive: true })
  const idToken = jwt({ email: 'panel@example.com' })
  upsertCodexAccount(root, vmId, {
    access_token: jwt({ 'https://api.openai.com/auth': { chatgpt_account_id: 'acc-panel' } }),
    refresh_token: 'rt',
    id_token: idToken,
  })
  const summary = summarizeCodexSlot(root, {
    id: vmId,
    platform: 'openai',
    family: 'codex',
    codex: { has_access: true },
  })
  assert.equal(summary.email, 'panel@example.com')
  assert.equal(summary.chatgpt_account_id, 'acc-panel')
  assert.equal(summary.chatgpt_subscription_active_until, null)
  fs.rmSync(root, { recursive: true, force: true })
})

test('enrichCodexAccountIdentity overwrites subscription expiry when refresh id_token carries claim', () => {
  const oldUntil = '2026-01-01T00:00:00Z'
  const newUntil = '2027-02-02T00:00:00Z'
  const enriched = enrichCodexAccountIdentity({
    chatgpt_subscription_active_until: oldUntil,
    id_token: jwt({ chatgpt_subscription_active_until: newUntil }),
  })
  assert.equal(enriched.chatgpt_subscription_active_until, newUntil)
})

test('enrichCodexAccountIdentity retains subscription expiry when refresh id_token omits claim', () => {
  const oldUntil = '2026-06-01T00:00:00Z'
  const enriched = enrichCodexAccountIdentity({
    chatgpt_subscription_active_until: oldUntil,
    id_token: jwt({ email: 'user@example.com' }),
  })
  assert.equal(enriched.chatgpt_subscription_active_until, oldUntil)
})

test('upsertCodexAccount refresh updates subscription expiry from new id_token', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-sub-refresh-'))
  const vmId = 'vm-codex-refresh-sub'
  fs.mkdirSync(path.join(root, 'vms', vmId), { recursive: true })
  upsertCodexAccount(root, vmId, {
    access_token: 'at-1',
    refresh_token: 'rt-1',
    id_token: jwt({ chatgpt_subscription_active_until: '2025-01-01T00:00:00Z' }),
  })
  const refreshed = upsertCodexAccount(root, vmId, {
    access_token: 'at-2',
    refresh_token: 'rt-2',
    id_token: jwt({ chatgpt_subscription_active_until: '2029-05-05T00:00:00Z' }),
  })
  assert.equal(refreshed.chatgpt_subscription_active_until, '2029-05-05T00:00:00Z')
  fs.rmSync(root, { recursive: true, force: true })
})

test('summarizeCodexSlot exposes chatgpt_subscription_active_until from id_token', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-sub-until-'))
  const vmId = 'vm-codex-sub'
  fs.mkdirSync(path.join(root, 'vms', vmId), { recursive: true })
  const until = '2028-03-15T08:00:00Z'
  upsertCodexAccount(root, vmId, {
    access_token: 'at',
    refresh_token: 'rt',
    id_token: jwt({ chatgpt_subscription_active_until: until }),
  })
  const summary = summarizeCodexSlot(root, { id: vmId, platform: 'openai', codex: {} })
  assert.equal(summary.chatgpt_subscription_active_until, until)
  fs.rmSync(root, { recursive: true, force: true })
})

test('enrichCodexAccountIdentity does not crash on invalid jwt', () => {
  const enriched = enrichCodexAccountIdentity({ access_token: 'bad-token', id_token: 'also-bad' })
  assert.equal(enriched.email, null)
  assert.equal(enriched.chatgpt_account_id, null)
})

test('upsertCodexAccount writes credential file', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-slot-'))
  fs.mkdirSync(path.join(root, 'vms', 'vm-codex-01'), { recursive: true })
  upsertCodexAccount(root, 'vm-codex-01', {
    access_token: 'at',
    refresh_token: 'rt',
    chatgpt_account_id: 'org-9',
  })
  const accounts = readCodexAccounts(root, 'vm-codex-01')
  assert.equal(accounts.length, 1)
  assert.equal(accounts[0].access_token, 'at')
  assert.equal(accounts[0].chatgpt_account_id, 'org-9')
  fs.rmSync(root, { recursive: true, force: true })
})

test('imported Codex account defaults to unlimited kernel concurrency', () => {
  const parsed = parseCodexCredentialInput({
    tokens: { access_token: 'at', refresh_token: 'rt' },
    account_id: 'acc-uuid',
  })
  assert.equal(parsed.ok, true)
  assert.equal(parsed.account.max_concurrency, 0)
  assert.equal(parsed.account.rpm, 0)
})

test('panel /schedulable (enable) and /recover await schedulerRuntime.unrestNode for Claude and Codex slots', async (t) => {
  const project = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-unrest-'))
  t.after(() => fs.rmSync(project, { recursive: true, force: true }))
  const writeVm = (rec) => {
    fs.mkdirSync(path.join(project, 'vms'), { recursive: true })
    fs.writeFileSync(path.join(project, 'vms', `${rec.id}.json`), JSON.stringify(rec, null, 2))
  }
  writeVm({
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
  writeVm({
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

  // 2. Enabling scheduling on Claude and Codex awaits unrestNode with the exact node key.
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

// --- #4019: per-slot kernel proxy for a node slot on local egress ---------
// Moved here from the pruned `codex-kernel-client.test.mjs` (#4103).

const CODEX_PROXY_ENV_KEYS = [
  'HTTPS_PROXY',
  'https_proxy',
  'HTTP_PROXY',
  'http_proxy',
  'ALL_PROXY',
  'all_proxy',
  'NO_PROXY',
  'no_proxy',
]
const LOCAL_CODEX = {
  id: 'vm-codex',
  platform: 'openai',
  proxy: { id: 'px-local', scheme: 'local', host: 'local', port: 0 },
}

function setCodexProxyEnv(t, values) {
  const keys = [...new Set([...CODEX_PROXY_ENV_KEYS, ...Object.keys(values)])]
  const saved = Object.fromEntries(keys.map((k) => [k, process.env[k]]))
  for (const k of CODEX_PROXY_ENV_KEYS) delete process.env[k]
  Object.assign(process.env, values)
  t.after(() => {
    for (const [k, v] of Object.entries(saved)) {
      if (v === undefined) delete process.env[k]
      else process.env[k] = v
    }
  })
}

test('a node slot on local egress keeps the node forwarder instead of this host proxy', (t) => {
  setCodexProxyEnv(t, { HTTPS_PROXY: 'http://proxy.test:8443' })
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-node-egress-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const written = writeCodexKernelConfig(
    root,
    { ...LOCAL_CODEX, node_id: 'node-a' },
    { token: 'secret', proxyUrl: 'socks5h://127.0.0.1:19001', proxyRequired: true },
  )
  const cfg = JSON.parse(fs.readFileSync(written.configPath, 'utf8'))
  assert.equal(cfg.proxy_url, 'socks5h://127.0.0.1:19001')
  assert.equal(cfg.proxy_required, true)
})

// #4019: the startup reconcile submits whole batches without a per-slot proxy
// override. Without the node forwarder a node slot on local egress is built as
// `proxy_required: true, proxy_url: ''` and the kernel rejects the whole batch
// with `invalid_request: proxy required`, so the host slots in that batch never
// register either and 404 with `account_unknown` when serving.
test('a node slot on local egress without an explicit override takes that node forwarder', async (t) => {
  setCodexProxyEnv(t, { HTTPS_PROXY: 'http://proxy.test:8443' })
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-node-egress-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  await startNodeEgressSocks({
    clientFor: () => {
      throw new Error('node link not used in this test')
    },
  })
  t.after(() => stopNodeEgressSocks())
  const written = writeCodexKernelConfig(root, { ...LOCAL_CODEX, node_id: 'node-a' }, { token: 'secret' })
  const cfg = JSON.parse(fs.readFileSync(written.configPath, 'utf8'))
  assert.equal(cfg.proxy_url, nodeEgressProxyUrl('node-a'))
  assert.match(cfg.proxy_url, /^socks5h:\/\/node-a:/)
  assert.equal(cfg.proxy_required, true)

  // The host slot in the same batch keeps the deployment proxy, not a forwarder.
  const hostWritten = writeCodexKernelConfig(root, { ...LOCAL_CODEX, id: 'vm-codex-host' }, { token: 'secret' })
  const hostCfg = JSON.parse(fs.readFileSync(hostWritten.configPath, 'utf8'))
  assert.equal(hostCfg.proxy_url, 'http://proxy.test:8443')
  assert.equal(hostCfg.proxy_required, true)
})

test('a node slot on local egress fails closed when the node forwarder is not up', (t) => {
  setCodexProxyEnv(t, { HTTPS_PROXY: 'http://proxy.test:8443' })
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-node-egress-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  // No startNodeEgressSocks(): an unavailable forwarder must raise, never fall
  // back to this host's own route.
  assert.throws(() => writeCodexKernelConfig(root, { ...LOCAL_CODEX, node_id: 'node-a' }, { token: 'secret' }), {
    code: 'node_egress_unavailable',
  })
})

// #4052 (@dumplin233): a Docker-backed GPT slot may carry a companion desktop.
// Migrating it to host runtime must end the companion before the netns goes,
// keep the browser-profile volume for a rollback, and drop `vm.desktop` so the
// host-mode slot no longer claims one. The legacy coverage lived in
// `codex-slot-reload.test.mjs`, pruned by #4103.
test('migrating a desktop-backed Codex slot to host stops the companion and parks its profile', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-desktop-mig-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const vmId = 'vm-codex-desk'
  fs.mkdirSync(path.join(root, 'vms', vmId, 'run'), { recursive: true })
  const vm = {
    id: vmId,
    platform: 'openai',
    family: 'codex',
    status: 'running',
    desktop: { enabled: true },
    runtime: { type: 'docker', container: 'kin-vm-codex-desk', pid: 7 },
  }
  fs.writeFileSync(path.join(root, 'vms', `${vmId}.json`), JSON.stringify(vm))

  const calls = []
  const migrated = await migrateCodexSlotToHost(vm, {
    projectRoot: root,
    now: () => '2026-12-13T12:00:00.000Z',
    stopDesktop: async () => {
      calls.push('desktop')
    },
    stopContainer: async () => {
      calls.push('stop')
      return { ok: true, action: 'stopped' }
    },
    destroyContainer: async () => {
      calls.push('destroy')
      return { ok: true, action: 'removed' }
    },
    createIdentity: async () => ({ computerDir: path.join(root, 'data', 'computers', vmId), profile: {} }),
  })

  assert.equal(migrated.ok, true)
  // The companion dies before the slot container that owns its netns.
  assert.deepEqual(calls, ['desktop', 'stop', 'destroy'])
  assert.equal(migrated.vm.desktop, undefined)
  assert.deepEqual(migrated.vm.runtime.desktop_profile, { container: 'kin-vm-codex-desk' })

  // Explicit teardown of the migrated slot is what finally drops the profile.
  const removed = []
  const gone = await destroySlot(JSON.parse(fs.readFileSync(path.join(root, 'vms', `${vmId}.json`), 'utf8')), {
    ops: {
      stopCodexKernel: async () => {},
      removeMigratedDesktopProfile: async (slot) => removed.push(slot.runtime.desktop_profile.container),
    },
  })
  assert.equal(gone.ok, true)
  assert.deepEqual(removed, ['kin-vm-codex-desk'])
})

// Every other desktop cleanup is best effort (`quietDesktop`). An unreachable
// engine — the socket down, the daemon restarting, a cluster node offline —
// must not abort a migration half-way nor fail an explicit slot teardown:
// `removeVolume` throws on anything but 204/404 (a still-mounted profile 409s).
test('desktop cleanup failures never block Codex host migration or slot teardown', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-desktop-fail-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const vmId = 'vm-codex-desk-fail'
  fs.mkdirSync(path.join(root, 'vms', vmId, 'run'), { recursive: true })
  const vm = {
    id: vmId,
    platform: 'openai',
    family: 'codex',
    status: 'running',
    desktop: { enabled: true },
    runtime: { type: 'docker', container: 'kin-vm-codex-desk-fail' },
  }
  fs.writeFileSync(path.join(root, 'vms', `${vmId}.json`), JSON.stringify(vm))

  const unreachable = () => {
    throw Object.assign(new Error('本机 /var/run/docker.sock 不可用'), { code: 'docker_unavailable' })
  }
  const migrated = await migrateCodexSlotToHost(vm, {
    projectRoot: root,
    now: () => '2026-12-13T12:00:00.000Z',
    stopDesktop: async () => unreachable(),
    stopContainer: async () => ({ ok: true, action: 'stopped' }),
    destroyContainer: async () => ({ ok: true, action: 'removed' }),
    createIdentity: async () => ({ computerDir: path.join(root, 'data', 'computers', vmId), profile: {} }),
  })
  assert.equal(migrated.ok, true)
  assert.equal(migrated.migrated, true)
  assert.equal(migrated.container_removed, true)
  assert.deepEqual(migrated.vm.runtime.desktop_profile, { container: 'kin-vm-codex-desk-fail' })

  const gone = await destroySlot(JSON.parse(fs.readFileSync(path.join(root, 'vms', `${vmId}.json`), 'utf8')), {
    ops: {
      stopCodexKernel: async () => {},
      // The real failure: the engine refuses to remove a volume still in use.
      removeMigratedDesktopProfile: async () => {
        throw Object.assign(new Error('volume is in use'), { code: 'docker_volume_remove_failed' })
      },
    },
  })
  assert.equal(gone.ok, true)
  assert.equal(gone.teardownConfirmed, true)
  assert.equal(gone.runtime.removed, true)
})
