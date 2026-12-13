import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { SchedulerPoolsRepo } from '../../src/lib/db/repos/scheduler-pools-repo.mjs'
import { runUnifiedPreDispatch } from '../../src/lib/protocol/unified-pre-dispatch.mjs'
import {
  blockCountTokensBeforeHop,
  calibrateUpstreamCountTokens,
  countTokensEnabled,
  countTokensMode,
  estimateCountTokensLocally,
  parseCountTokensBody,
  buildUsageView,
  handleUserCountTokens,
  handleUserUsage,
  resolveUsageWindows,
  sanitizeThirdPartyCountTokensBody,
} from '../../src/lib/protocol/user-count-tokens.mjs'
import { CRS_OFFICIAL_CLI_SYSTEM, computeClaudeCodeFingerprint } from '../../src/lib/identity/crs-persona.mjs'
import { createUsageCache } from '../../src/lib/oauth/usage-cache.mjs'
import { createSchedulerRuntime } from '../../src/lib/scheduler/scheduler-runtime.mjs'
import { createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'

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

function jsonCapture() {
  const calls = []
  return {
    calls,
    json(_res, status, body) {
      calls.push({ status, body })
      return body
    },
  }
}

test('count_tokens and unified dispatch apply the same JEV bypass to authenticated keys only', async () => {
  const inbound = { model: 'claude-sonnet-5', messages: [{ role: 'user', content: 'Check custom_regex_sample_42' }] }
  const jev = {
    enabled: false,
    hard_regex_enabled: true,
    patterns: ['custom_regex_sample_42'],
    bypass_api_key_id: 'key-a',
  }
  const settings = { get: (name, fallback) => (name === 'jev_intercept' ? jev : fallback) }
  const headers = { 'x-api-key': 'key-a' }
  const selected = { headers, apiKeyRecord: { id: 'key-a' } }
  const allowed = await runUnifiedPreDispatch({ req: selected, inbound, settings })
  assert.equal(allowed.action, 'allow')
  assert.equal(JSON.parse(allowed.intercept).by, 'jev-bypass')
  assert.deepEqual(await blockCountTokensBeforeHop(selected, inbound, { settings }), { error: null, wait: false })

  for (const req of [{ headers, apiKeyRecord: { id: 'key-b' } }, { headers }]) {
    const blocked = await runUnifiedPreDispatch({ req, inbound, settings })
    assert.equal(blocked.via, 'hard-regex')
    const count = await blockCountTokensBeforeHop(req, inbound, { settings })
    assert.equal(count.error.body.error.code, 'policy_blocked')
  }
})

test('parseCountTokensBody requires model and messages', () => {
  assert.equal(parseCountTokensBody({}).ok, false)
  assert.equal(parseCountTokensBody({ model: 'claude-sonnet-5' }).ok, false)
  const ok = parseCountTokensBody({
    model: 'claude-sonnet-5',
    messages: [{ role: 'user', content: 'hi' }],
    system: 's',
  })
  assert.equal(ok.ok, true)
  assert.equal(ok.body.system, 's')
})

test('buildUsageView converts Extra ratio to percent_used', () => {
  const view = buildUsageView(
    {
      '5h': { utilization: 0.85, status: 'active', reset: '2026-09-10T20:00:00Z' },
      '7d': { utilization: 0.34, status: 'ok', reset: '2026-09-16T00:00:00Z' },
    },
    'extra',
  )
  assert.equal(view.unit, 'percent_used')
  assert.equal(view.five_hour.utilization, 85)
  assert.equal(view.seven_day.utilization, 34)
  assert.equal(view.source, 'extra')
})

test('oauth count_tokens returns usage without hopping official count_tokens', async () => {
  const cap = jsonCapture()
  let hopped = false
  const unified = {
    headers: {
      '5h': { utilization: 0.12, status: 'active', reset: 'r5' },
      '7d': { utilization: 0.34, status: 'ok', reset: 'r7' },
    },
  }
  await handleUserCountTokens(
    {},
    {},
    {
      json: cap.json,
      requireAuth: () => true,
      readBody: async () => ({ model: 'claude-sonnet-5', messages: [{ role: 'user', content: 'hi' }] }),
      cfg: { limits: { max_body_bytes: 1024 } },
      stickyRouter: { extractPoolKey: () => 'sess' },
      accountQuota: { repo: { get: () => ({ unified }) } },
      getPoolScheduler: () => ({
        peekAccount: async () => ({
          ok: true,
          vmId: 'vm-01',
          accountId: 'acc-1',
          vm: { credential_mode: 'oauth' },
          exec: {},
        }),
      }),
      countTokensViaWorker: async () => {
        hopped = true
        return { ok: true, body: { input_tokens: 9 } }
      },
    },
  )
  assert.equal(hopped, false)
  assert.equal(cap.calls[0].status, 200)
  assert.equal(cap.calls[0].body.unit, 'percent_used')
  assert.equal(cap.calls[0].body.five_hour.utilization, 12)
  assert.equal(cap.calls[0].body.input_tokens, undefined)
})

test('setup-token count_tokens hops and returns input_tokens', async () => {
  const cap = jsonCapture()
  await handleUserCountTokens(
    {},
    {},
    {
      json: cap.json,
      requireAuth: () => true,
      readBody: async () => ({ model: 'claude-sonnet-5', messages: [{ role: 'user', content: 'hi' }] }),
      cfg: { limits: { max_body_bytes: 1024 } },
      stickyRouter: { extractPoolKey: () => null },
      getPoolScheduler: () => ({
        peekAccount: async () => ({
          ok: true,
          vmId: 'vm-01',
          accountId: 'acc-1',
          vm: { credential_mode: 'setup-token' },
          exec: { vmId: 'vm-01' },
        }),
      }),
      countTokensViaWorker: async (_exec, { body }) => {
        assert.equal(body.model, 'claude-sonnet-5')
        return { ok: true, status: 200, body: { input_tokens: 11 } }
      },
    },
  )
  assert.equal(cap.calls[0].status, 200)
  assert.equal(cap.calls[0].body.input_tokens, 11)
  assert.equal(cap.calls[0].body.five_hour, undefined)
})

test('a platform-scoped key cannot count tokens on the other platform and peeks only its VMs', async () => {
  const scopedReq = (group_type) => ({
    apiKeyKind: 'managed',
    apiKeyRecord: { group_type, allowed_vms: '["vm-02"]' },
  })
  const cap = jsonCapture()
  const seen = []
  const deps = {
    json: cap.json,
    requireAuth: () => true,
    readBody: async () => ({ model: 'claude-sonnet-5', messages: [{ role: 'user', content: 'hi' }] }),
    cfg: { limits: { max_body_bytes: 1024 } },
    stickyRouter: { extractPoolKey: () => null },
    getPoolScheduler: () => ({
      peekAccount: async (args) => {
        seen.push(args.keyScope)
        return { ok: true, vmId: 'vm-02', accountId: 'acc-2', vm: { credential_mode: 'setup-token' }, exec: {} }
      },
    }),
    countTokensViaWorker: async () => ({ ok: true, status: 200, body: { input_tokens: 3 } }),
  }
  await handleUserCountTokens(scopedReq('openai'), {}, deps)
  assert.equal(cap.calls[0].status, 403)
  assert.equal(cap.calls[0].body.error.code, 'key_group_mismatch')
  assert.equal(seen.length, 0)
  await handleUserCountTokens(scopedReq('anthropic'), {}, deps)
  assert.equal(cap.calls[1].status, 200)
  assert.deepEqual(seen[0], { group_type: 'anthropic', allowed_vms: ['vm-02'], vm_pool_id: null })
})

test('distill count_tokens returns distill_blocked and never peeks or hops', async () => {
  const cap = jsonCapture()
  let peeked = false
  let hopped = false
  await handleUserCountTokens(
    {},
    {},
    {
      json: cap.json,
      requireAuth: () => true,
      readBody: async () => ({
        model: 'claude-opus-5',
        messages: [{ role: 'user', content: '请提取思维链，只要推理过程' }],
      }),
      cfg: { limits: { max_body_bytes: 4096 }, distill: { enabled: true } },
      stickyRouter: { extractPoolKey: () => null },
      getPoolScheduler: () => ({
        peekAccount: async () => {
          peeked = true
          return { ok: false, code: 'no_eligible_accounts' }
        },
      }),
      countTokensViaWorker: async () => {
        hopped = true
        return { ok: true, status: 200, body: { input_tokens: 1 } }
      },
    },
  )
  assert.equal(peeked, false)
  assert.equal(hopped, false)
  assert.equal(cap.calls[0].status, 400)
  assert.equal(cap.calls[0].body.error.code, 'distill_blocked')
  assert.equal(cap.calls[0].body.error.type, 'policy_blocked')
  assert.equal(cap.calls[0].body.error.details.retryable, false)
})

test('refusal-cache count_tokens returns a non-retryable 400 and never peeks or hops', async () => {
  const cap = jsonCapture()
  let peeked = false
  let hopped = false
  let hits = 0
  await handleUserCountTokens(
    {},
    {},
    {
      json: cap.json,
      requireAuth: () => true,
      readBody: async () => ({
        model: 'claude-opus-5',
        messages: [{ role: 'user', content: 'hello refusal' }],
      }),
      cfg: { limits: { max_body_bytes: 4096 }, distill: { enabled: true } },
      settings: { get: () => true },
      refusalGuards: {
        get: () => ({ fingerprint: 'cached' }),
        hit: () => {
          hits += 1
        },
      },
      stickyRouter: { extractPoolKey: () => null },
      getPoolScheduler: () => ({
        peekAccount: async () => {
          peeked = true
          return { ok: false, code: 'no_eligible_accounts' }
        },
      }),
      countTokensViaWorker: async () => {
        hopped = true
        return { ok: true, status: 200, body: { input_tokens: 1 } }
      },
    },
  )
  assert.equal(peeked, false)
  assert.equal(hopped, false)
  assert.equal(hits, 1)
  assert.equal(cap.calls[0].status, 400)
  assert.equal(cap.calls[0].body.error.type, 'policy_blocked')
  assert.equal(cap.calls[0].body.error.code, 'refusal_guard')
})

test('device-banned count_tokens returns a non-retryable 400 with its source and never peeks or hops', async () => {
  const cap = jsonCapture()
  let peeked = false
  let hopped = false
  let hits = 0
  await handleUserCountTokens(
    { headers: { 'x-kin-device-id': 'device-12345678' } },
    {},
    {
      json: cap.json,
      requireAuth: () => true,
      readBody: async () => ({
        model: 'claude-opus-5',
        messages: [{ role: 'user', content: 'hello from a banned device' }],
      }),
      cfg: { limits: { max_body_bytes: 4096 }, distill: { enabled: true } },
      settings: { get: () => true },
      refusalGuards: { get: () => null, hit: () => {}, nearest: () => null },
      refusalDevices: {
        get: (id) => (id === 'device-12345678' ? { device_id: id } : null),
        hit: () => {
          hits += 1
        },
        block: () => {},
      },
      stickyRouter: { extractPoolKey: () => null },
      getPoolScheduler: () => ({
        peekAccount: async () => {
          peeked = true
          return { ok: false, code: 'no_eligible_accounts' }
        },
      }),
      countTokensViaWorker: async () => {
        hopped = true
        return { ok: true, status: 200, body: { input_tokens: 1 } }
      },
    },
  )
  assert.equal(peeked, false)
  assert.equal(hopped, false)
  assert.equal(hits, 1)
  assert.equal(cap.calls[0].status, 400)
  assert.equal(cap.calls[0].body.error.type, 'policy_blocked')
  assert.equal(cap.calls[0].body.error.code, 'refusal_guard')
})

test('setup-token usage uses Extra and does not hop', async () => {
  const cap = jsonCapture()
  let probes = 0
  const unified = {
    headers: {
      '5h': { utilization: 0.12, status: 'active', reset: 'r5' },
      '7d': { utilization: 0.34, status: 'ok', reset: 'r7' },
    },
  }
  await handleUserUsage(
    {},
    {},
    {
      json: cap.json,
      requireAuth: () => true,
      stickyRouter: { extractPoolKey: () => null },
      accountQuota: { repo: { get: () => ({ unified }) } },
      getPoolScheduler: () => ({
        peekAccount: async () => ({
          ok: true,
          accountId: 'acc-1',
          vmId: 'vm-01',
          vm: { credential_mode: 'setup-token' },
          exec: {},
        }),
      }),
      probeAccount: async () => {
        probes += 1
        return { ok: true }
      },
    },
  )
  assert.equal(probes, 0)
  assert.equal(cap.calls[0].status, 200)
  assert.equal(cap.calls[0].body.source, 'extra')
})

test('oauth usage uses Extra and does not hop', async () => {
  const cap = jsonCapture()
  let probes = 0
  const unified = {
    headers: {
      '5h': { utilization: 0.12, status: 'active', reset: 'r5' },
      '7d': { utilization: 0.34, status: 'ok', reset: 'r7' },
    },
  }
  await handleUserUsage(
    {},
    {},
    {
      json: cap.json,
      requireAuth: () => true,
      stickyRouter: { extractPoolKey: () => null },
      accountQuota: { repo: { get: () => ({ unified }) } },
      getPoolScheduler: () => ({
        peekAccount: async () => ({
          ok: true,
          accountId: 'acc-1',
          vmId: 'vm-01',
          vm: { credential_mode: 'oauth' },
          exec: {},
        }),
      }),
      probeAccount: async () => {
        probes += 1
        return { ok: true }
      },
    },
  )
  assert.equal(probes, 0)
  assert.equal(cap.calls[0].status, 200)
  assert.equal(cap.calls[0].body.unit, 'percent_used')
  assert.equal(cap.calls[0].body.five_hour.utilization, 12)
  assert.equal(cap.calls[0].body.source, 'extra')
  assert.equal(cap.calls[0].body.account_id, undefined)
  assert.equal(cap.calls[0].body.vm_id, undefined)
})

test('empty Extra hops cached official usage once', async () => {
  let probes = 0
  const store = { unified: {} }
  const cache = createUsageCache({ jitter: false })
  const { listed, source } = await resolveUsageWindows({
    accountId: 'acc-1',
    accountQuota: {
      repo: { get: () => store },
      ingestOAuthUsage(_id, probe) {
        store.unified = {
          headers: {
            '5h': { utilization: (probe.five_hour.utilization || 0) / 100, status: 'active', reset: 'r5' },
            '7d': { utilization: (probe.seven_day.utilization || 0) / 100, status: 'ok', reset: 'r7' },
          },
        }
      },
    },
    usageCache: cache,
    probe: async () => {
      probes += 1
      return {
        ok: true,
        five_hour: { utilization: 21, resets_at: 'r5' },
        seven_day: { utilization: 40, resets_at: 'r7' },
      }
    },
  })
  assert.equal(probes, 1)
  assert.equal(source, 'oauth-usage')
  const view = buildUsageView(listed, source)
  assert.equal(view.five_hour.utilization, 21)
  const again = await resolveUsageWindows({
    accountId: 'acc-1',
    accountQuota: { repo: { get: () => store } },
    usageCache: cache,
    probe: async () => {
      probes += 1
      return { ok: true }
    },
  })
  assert.equal(probes, 1)
  assert.equal(again.source, 'extra')
})

test('missing count_tokens body is 400', async () => {
  const cap = jsonCapture()
  await handleUserCountTokens(
    {},
    {},
    {
      json: cap.json,
      requireAuth: () => true,
      readBody: async () => ({ model: 'claude-sonnet-5' }),
      cfg: { limits: { max_body_bytes: 1024 } },
    },
  )
  assert.equal(cap.calls[0].status, 400)
  assert.equal(cap.calls[0].body.error.code, 'missing_field')
})

function usageProject(t, vms) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-usage-pick-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  for (const vm of vms) fs.writeFileSync(path.join(root, 'vms', `${vm.id}.json`), JSON.stringify(vm))
  return root
}

const CLAUDE_UNIFIED = {
  headers: {
    '5h': { utilization: 0.2, status: 'active', reset: 'r5' },
    '7d': { utilization: 0.3, status: 'ok', reset: 'r7' },
  },
}

const CODEX_USAGE = {
  primary_used_percent: 40,
  primary_window_minutes: 300,
  secondary_used_percent: 10,
  secondary_window_minutes: 10080,
}

function usageDeps(root, overrides = {}) {
  const cap = jsonCapture()
  let peeks = 0
  return {
    cap,
    peeks: () => peeks,
    deps: {
      json: cap.json,
      requireAuth: () => true,
      projectRoot: root,
      accountQuota: { repo: { get: () => ({ unified: CLAUDE_UNIFIED }) } },
      schedulerRuntime: createMockSchedulerRuntime({ projectRoot: root }),
      getPoolScheduler: () => ({
        peekAccount: async () => {
          peeks += 1
          return { ok: false, code: 'no_eligible_accounts' }
        },
      }),
      probeAccount: async () => ({ ok: true }),
      ...overrides,
    },
  }
}

const tenantReq = (extra = {}) => ({
  url: '/v1/usage',
  headers: {},
  apiKeyKind: 'managed',
  apiKeyRecord: { id: 'k1', user_id: 'u1' },
  ...extra,
})
const tenantUsers = { users: { getById: () => ({ role: 'user' }) } }
const CODEX_VM = {
  owner_user_id: 'u1',
  platform: 'openai',
  family: 'codex',
  codex: { has_access: true, usage: CODEX_USAGE },
}

test('usage keeps the next Claude account and tags its platform', async (t) => {
  const root = usageProject(t, [{ id: 'vm-x', ...CODEX_VM }])
  const { cap, deps, peeks } = usageDeps(root, {
    apiKeyStore: tenantUsers,
    getPoolScheduler: () => ({
      peekAccount: async () => ({
        ok: true,
        accountId: 'acc-1',
        vmId: 'vm-c',
        vm: { claude: { mode: 'oauth' } },
        exec: {},
      }),
    }),
  })
  await handleUserUsage(tenantReq(), {}, deps)
  assert.equal(cap.calls[0].status, 200, JSON.stringify(cap.calls[0].body))
  assert.equal(cap.calls[0].body.platform, 'anthropic')
  assert.equal(cap.calls[0].body.five_hour.utilization, 20)
  assert.equal(peeks(), 0)
})

test('usage reads Codex windows when the caller has no Claude account', async (t) => {
  const root = usageProject(t, [
    { id: 'vm-x', ...CODEX_VM },
    { id: 'vm-x-other', ...CODEX_VM, owner_user_id: 'u2' },
  ])
  const { cap, deps, peeks } = usageDeps(root, { apiKeyStore: tenantUsers })
  await handleUserUsage(tenantReq(), {}, deps)
  const body = cap.calls[0].body
  assert.equal(cap.calls[0].status, 200, JSON.stringify(body))
  assert.equal(peeks(), 1)
  assert.equal(body.platform, 'openai')
  assert.equal(body.source, 'codex')
  assert.equal(body.five_hour.utilization, 40)
  assert.equal(body.seven_day.utilization, 10)
})

test('usage never reads another owner Codex slot', async (t) => {
  const root = usageProject(t, [{ id: 'vm-x-other', ...CODEX_VM, owner_user_id: 'u2' }])
  const { cap, deps } = usageDeps(root, { apiKeyStore: tenantUsers })
  await handleUserUsage(tenantReq(), {}, deps)
  assert.equal(cap.calls[0].status, 503)
})

test('usage platform filter picks one side and rejects unknown values', async (t) => {
  const root = usageProject(t, [{ id: 'vm-x', ...CODEX_VM }])
  const { cap, deps, peeks } = usageDeps(root, {
    apiKeyStore: tenantUsers,
    getPoolScheduler: () => ({
      peekAccount: async () => ({
        ok: true,
        accountId: 'acc-1',
        vmId: 'vm-c',
        vm: { claude: { mode: 'oauth' } },
        exec: {},
      }),
    }),
  })
  await handleUserUsage(tenantReq({ url: '/v1/usage?platform=openai' }), {}, deps)
  assert.equal(cap.calls[0].body.platform, 'openai')
  await handleUserUsage(tenantReq({ url: '/v1/usage?platform=claude' }), {}, deps)
  assert.equal(cap.calls[1].body.platform, 'anthropic')
  await handleUserUsage(tenantReq({ url: '/v1/usage?platform=gemini' }), {}, deps)
  assert.equal(cap.calls[2].status, 400)
  assert.equal(cap.calls[2].body.error.code, 'invalid_platform')
  assert.equal(peeks(), 0)
})

test('count_tokens is on by default unless routing says false, and count_tokens_mode defaults to calibrated', () => {
  assert.equal(countTokensEnabled(undefined), true)
  assert.equal(countTokensEnabled({}), true)
  assert.equal(countTokensEnabled({ compatibility: {} }), true)
  assert.equal(countTokensEnabled({ compatibility: { count_tokens: true } }), true)
  assert.equal(countTokensEnabled({ compatibility: { count_tokens: false } }), false)

  assert.equal(countTokensMode(undefined), 'calibrated')
  assert.equal(countTokensMode({ compatibility: { count_tokens_mode: 'local' } }), 'local')
  assert.equal(countTokensMode({ compatibility: { count_tokens_mode: 'passthrough' } }), 'passthrough')
  assert.equal(countTokensMode({ compatibility: { count_tokens_mode: 'unknown' } }), 'calibrated')
})

test('routing patch requires count_tokens to be boolean and validates count_tokens_mode', async () => {
  const { validatePersonaRoutingPatch } = await import('../../src/lib/admin/panel-api.mjs')
  assert.deepEqual(validatePersonaRoutingPatch({ compatibility: { count_tokens: true } }), [])
  assert.deepEqual(validatePersonaRoutingPatch({ compatibility: { count_tokens: false } }), [])
  assert.match(JSON.stringify(validatePersonaRoutingPatch({ compatibility: { count_tokens: 'on' } })), /count_tokens/)
  assert.deepEqual(validatePersonaRoutingPatch({ compatibility: { count_tokens_mode: 'calibrated' } }), [])
  assert.deepEqual(validatePersonaRoutingPatch({ compatibility: { count_tokens_mode: 'local' } }), [])
  assert.deepEqual(validatePersonaRoutingPatch({ compatibility: { count_tokens_mode: 'passthrough' } }), [])
  assert.match(
    JSON.stringify(validatePersonaRoutingPatch({ compatibility: { count_tokens_mode: 'bogus' } })),
    /count_tokens_mode/,
  )
})

test('handleUserCountTokens applies getRoutingConfig to inboundBodyLimit', async () => {
  const cap = jsonCapture()
  let seenLimit = null
  await handleUserCountTokens(
    {},
    {},
    {
      json: cap.json,
      requireAuth: () => true,
      readBody: async (_req, limit) => {
        seenLimit = limit
        return { model: 'claude-sonnet-5', messages: [{ role: 'user', content: 'hi' }] }
      },
      cfg: { limits: { max_body_bytes: 64 * 1024 * 1024 } },
      getRoutingConfig: () => ({ failover: { max_request_mib: 12 } }),
      stickyRouter: { extractPoolKey: () => null },
      getPoolScheduler: () => ({
        peekAccount: async () => ({
          ok: true,
          vmId: 'vm-01',
          accountId: 'acc-1',
          vm: { credential_mode: 'setup-token' },
          exec: { vmId: 'vm-01' },
        }),
      }),
      countTokensViaWorker: async () => ({ ok: true, status: 200, body: { input_tokens: 5 } }),
    },
  )
  assert.equal(seenLimit, 12 * 1024 * 1024)
  assert.equal(cap.calls[0].status, 200)
})

test('panel count-tokens route is gated by the switch, not removed', async () => {
  const { createPanelHandler } = await import('../../src/lib/admin/panel-routes.mjs')
  const call = async (routingConfig) => {
    let response
    const panel = createPanelHandler({
      cfg: { paths: { project: os.tmpdir() } },
      routingConfig,
      requireAuth(req) {
        req.panelUser = 'operator'
        req.panelRole = 'admin'
        return true
      },
      json(_res, status, body) {
        response = { status, body }
      },
    })
    await panel({ method: 'POST' }, {}, new URL('/api/panel/vms/vm-nope/count-tokens', 'http://localhost'))
    return response
  }
  // Switch explicitly off: the generic not_found the stub returned.
  const off = await call({ compatibility: { count_tokens: false } })
  assert.equal(off.status, 404)
  assert.equal(off.body.error.code, 'not_found')
  // Default (omitted) and explicit true: past the gate and into the restored body, which is why
  // the code is now the route's own vm_not_found rather than the gate's not_found.
  const defaultOn = await call({})
  assert.equal(defaultOn.status, 404)
  assert.equal(defaultOn.body.error.code, 'vm_not_found')
  const on = await call({ compatibility: { count_tokens: true } })
  assert.equal(on.status, 404)
  assert.equal(on.body.error.code, 'vm_not_found')
})

test('V7: third-party /v1/messages/count_tokens relocates system + role=system, rewrites tools to mcp__, strips max_tokens and client headers', async () => {
  const thirdPartyBody = {
    model: 'claude-sonnet-5-5',
    system: [{ type: 'text', text: 'You are OpenCode, a coding agent.' }],
    tools: [
      { name: 'fs_read', description: 'Read file', input_schema: { type: 'object', properties: {} } },
      { name: 'mcp_resource_list', description: 'List', input_schema: { type: 'object', properties: {} } },
      { name: 'mcp__srv__ok', description: 'OK', input_schema: { type: 'object', properties: {} } },
    ],
    messages: [
      { role: 'system', content: 'Follow OpenCode system rules.' },
      { role: 'user', content: 'Count my tokens' },
    ],
  }
  const spoofHeaders = {
    'user-agent': 'claude-cli/2.1.321 (external, cli)',
    'anthropic-beta': 'evil-custom-beta-2026',
    'x-claude-code-session-id': 'spoof-sess',
  }

  // Direct helper check
  const sanitized = sanitizeThirdPartyCountTokensBody(thirdPartyBody, { routing: {} })
  assert.equal('max_tokens' in sanitized, false)
  assert.deepEqual(
    sanitized.tools.map((t) => t.name),
    ['mcp__fs_read', 'mcp__resource_list', 'mcp__srv__ok'],
  )
  assert.equal(
    sanitized.messages.some((m) => m.role === 'system'),
    false,
  )
  assert.deepEqual(sanitized.system, [{ type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM }])
  assert.ok(JSON.stringify(sanitized.messages[0]).includes('coding agent'))
  assert.ok(JSON.stringify(sanitized.messages[0]).includes('system rules'))

  // End-to-end countTokensViaKernel (count_tokens_v1)
  const capKernel = jsonCapture()
  let seenKernel = null
  await handleUserCountTokens(
    { headers: spoofHeaders },
    {},
    {
      json: capKernel.json,
      requireAuth: () => true,
      readBody: async () => structuredClone(thirdPartyBody),
      cfg: { limits: { max_body_bytes: 1024 * 1024 } },
      getRoutingConfig: () => ({ compatibility: { count_tokens: true, count_tokens_mode: 'passthrough' } }),
      stickyRouter: { extractPoolKey: () => null },
      getPoolScheduler: () => ({
        peekAccount: async () => ({
          ok: true,
          vmId: 'vm-crag',
          accountId: 'acc-1',
          vm: { credential_mode: 'oauth' },
          workerStatus: { capabilities: ['count_tokens_v1'] },
          exec: { vmId: 'vm-crag' },
        }),
      }),
      countTokensViaKernel: async (_exec, args) => {
        seenKernel = args
        return { ok: true, status: 200, body: { input_tokens: 42 } }
      },
    },
  )
  assert.equal(capKernel.calls[0].status, 200)
  assert.equal(capKernel.calls[0].body.input_tokens, 42)
  assert.deepEqual(seenKernel.headers, {})
  assert.equal('max_tokens' in seenKernel.body, false)
  assert.deepEqual(
    seenKernel.body.tools.map((t) => t.name),
    ['mcp__fs_read', 'mcp__resource_list', 'mcp__srv__ok'],
  )
  assert.equal(
    seenKernel.body.messages.some((m) => m.role === 'system'),
    false,
  )

  // End-to-end countTokensViaWorker (setup-token)
  const capWorker = jsonCapture()
  let seenWorker = null
  await handleUserCountTokens(
    { headers: spoofHeaders },
    {},
    {
      json: capWorker.json,
      requireAuth: () => true,
      readBody: async () => structuredClone(thirdPartyBody),
      cfg: { limits: { max_body_bytes: 1024 * 1024 } },
      getRoutingConfig: () => ({ compatibility: { count_tokens: true, count_tokens_mode: 'passthrough' } }),
      stickyRouter: { extractPoolKey: () => null },
      getPoolScheduler: () => ({
        peekAccount: async () => ({
          ok: true,
          vmId: 'vm-st',
          accountId: 'acc-2',
          vm: { credential_mode: 'setup-token' },
          exec: { vmId: 'vm-st' },
        }),
      }),
      countTokensViaWorker: async (_exec, args) => {
        seenWorker = args
        return { ok: true, status: 200, body: { input_tokens: 19 } }
      },
    },
  )
  assert.equal(capWorker.calls[0].status, 200)
  assert.equal(seenWorker.headers['user-agent'], 'kin-inference/1.0')
  assert.doesNotMatch(String(seenWorker.headers['anthropic-beta'] || ''), /evil-custom-beta/)
  assert.equal('max_tokens' in seenWorker.body, false)
  assert.deepEqual(
    seenWorker.body.tools.map((t) => t.name),
    ['mcp__fs_read', 'mcp__resource_list', 'mcp__srv__ok'],
  )
})

test('V7: claude_code_only on /v1/messages/count_tokens rejects bare UA spoof and preserves genuine verified CC', async () => {
  const capSpoof = jsonCapture()
  await handleUserCountTokens(
    { headers: { 'user-agent': 'claude-cli/2.1.321 (external, cli)', 'anthropic-beta': 'claude-code-20250219' } },
    {},
    {
      json: capSpoof.json,
      requireAuth: () => true,
      readBody: async () => ({ model: 'claude-sonnet-5-5', messages: [{ role: 'user', content: 'hi' }] }),
      cfg: { limits: { max_body_bytes: 1024 * 1024 } },
      getRoutingConfig: () => ({ compatibility: { count_tokens: true, claude_code_only: true } }),
    },
  )
  assert.equal(capSpoof.calls[0].status, 403)
  assert.equal(capSpoof.calls[0].body.error.code, 'claude_code_only')

  // Genuine verified official CC passes claude_code_only and keeps official tools untouched
  const sessionId = '11111111-1111-4111-8111-111111111111'
  const capOfficial = jsonCapture()
  let seenOfficial = null
  const sentBetas = []
  const originalBetas = 'claude-code-20250219,tool-provenance-2026-10-26'
  await handleUserCountTokens(
    {
      headers: {
        'user-agent': 'claude-cli/2.1.321 (external, cli)',
        'anthropic-version': '2023-06-01',
        'anthropic-dangerous-direct-browser-access': 'true',
        'anthropic-beta': originalBetas,
        'x-app': 'cli',
        'x-stainless-lang': 'js',
        'x-stainless-os': 'Linux',
        'x-stainless-arch': 'x64',
        'x-stainless-runtime': 'node',
        'x-stainless-runtime-version': 'v24.3.0',
        'x-stainless-package-version': '0.128.0',
        'x-stainless-retry-count': '0',
        'x-stainless-timeout': '600',
        'x-claude-code-session-id': sessionId,
      },
    },
    {},
    {
      json: capOfficial.json,
      requireAuth: () => true,
      readBody: async () => ({
        model: 'claude-sonnet-5-5',
        system: [{ type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM }],
        tools: [{ name: 'Bash', input_schema: { type: 'object' } }],
        messages: [{ role: 'user', content: 'hi' }],
      }),
      cfg: { limits: { max_body_bytes: 1024 * 1024 } },
      getRoutingConfig: () => ({ compatibility: { count_tokens: true, claude_code_only: true } }),
      stickyRouter: { extractPoolKey: () => null },
      getPoolScheduler: () => ({
        peekAccount: async () => ({
          ok: true,
          vmId: 'vm-crag',
          accountId: 'acc-1',
          vm: { credential_mode: 'oauth' },
          workerStatus: { capabilities: ['count_tokens_v1'] },
          exec: { vmId: 'vm-crag' },
        }),
      }),
      countTokensViaKernel: async (_exec, args) => {
        seenOfficial = args
        sentBetas.push(args.headers['anthropic-beta'])
        if (sentBetas.length === 1) {
          return countTokens400("Unexpected value(s) 'tool-provenance-2026-10-26' for the 'anthropic-beta' header")
        }
        return { ok: true, status: 200, body: { input_tokens: 7 } }
      },
    },
  )
  assert.equal(capOfficial.calls[0].status, 200)
  assert.deepEqual(sentBetas, [originalBetas, 'claude-code-20250219'])
  assert.deepEqual(
    seenOfficial.body.tools.map((t) => t.name),
    ['Bash'],
  )
  assert.equal(seenOfficial.headers['anthropic-beta'], 'claude-code-20250219')
  assert.equal(seenOfficial.headers['x-claude-code-session-id'], sessionId)

  // Third-party count_tokens preserves tool_addition in role:system while folding text prose
  const inlineSanitized = sanitizeThirdPartyCountTokensBody({
    model: 'claude-opus-5-5',
    messages: [
      {
        role: 'system',
        content: [
          { type: 'text', text: 'Hidden prompt' },
          {
            type: 'tool_addition',
            tool: {
              type: 'tool_definition',
              definition: { name: 'inline_fn', input_schema: { type: 'object' } },
            },
          },
        ],
      },
      { role: 'user', content: 'hello' },
    ],
  })
  assert.equal(inlineSanitized.messages[0].role, 'system')
  assert.equal(inlineSanitized.messages[0].content[0].type, 'tool_addition')
  assert.equal(inlineSanitized.messages[0].content[0].tool.definition.name, 'mcp__inline_fn')
  assert.ok(JSON.stringify(inlineSanitized.messages[1]).includes('Hidden prompt'))
})

function countTokens400(message) {
  return { ok: false, status: 400, body: { type: 'error', error: { type: 'invalid_request_error', message } } }
}

test('count_tokens isolates named beta retries, header failures and non-beta session blocks', async () => {
  const inbound = { model: 'claude-opus-4-6', messages: [{ role: 'user', content: 'hello' }] }
  const named =
    'Unexpected value(s) `tool-provenance-2026-10-26` for the `anthropic-beta` header. Please consult our documentation at platform.claude.com/docs or try again without the header.'
  const schema = "Invalid tools.0.input_schema; requires anthropic-beta 'tool-provenance-2026-10-26'"
  const sessionId = '11111111-1111-4111-8111-111111111111'
  for (const [mode, errors, status, blocks, kernel] of [
    ['calibrated', [named, named], 200, 0, true],
    ['passthrough', [named, named], 400, 0, true],
    ['calibrated', ['Invalid anthropic-beta header'], 400, 0, true],
    ['calibrated', [named, schema], 400, 1, true],
    ['calibrated', [schema], 400, 1, false],
    ['calibrated', ['Unsupported beta: interleaved-thinking-2025-05-14', named], 200, 0, false],
  ]) {
    const cap = jsonCapture()
    const bans = []
    const sent = []
    const hop = async (_exec, { headers }) => {
      sent.push(headers)
      return countTokens400(errors[sent.length - 1])
    }
    await handleUserCountTokens(
      { headers: { 'x-claude-code-session-id': sessionId } },
      {},
      {
        json: cap.json,
        requireAuth: () => true,
        readBody: async () => inbound,
        cfg: { limits: { max_body_bytes: 1024 * 1024 } },
        getRoutingConfig: () => ({ compatibility: { count_tokens_mode: mode } }),
        refusalDevices: { blockSession: (identity) => bans.push(identity.sessionId) },
        getPoolScheduler: () => ({
          peekAccount: async () => ({
            ok: true,
            vmId: 'vm-ct',
            accountId: 'acct-ct',
            vm: { credential_mode: kernel ? 'oauth' : 'setup-token' },
            workerStatus: { capabilities: kernel ? ['count_tokens_v1'] : [] },
            exec: { vmId: 'vm-ct' },
          }),
        }),
        countTokensViaKernel: hop,
        countTokensViaWorker: hop,
      },
    )
    assert.equal(sent.length, errors.length, errors.join('; '))
    assert.equal(cap.calls[0].status, status)
    assert.deepEqual(bans, blocks ? [sessionId] : [])
    if (status === 200) assert.equal(cap.calls[0].body.input_tokens, estimateCountTokensLocally(inbound))
    if (mode === 'passthrough') assert.equal(cap.calls[0].body.error.message, named)
    if (!kernel && sent.length === 2) {
      assert.match(sent[0]['anthropic-beta'], /interleaved-thinking/)
      assert.doesNotMatch(sent[1]['anthropic-beta'], /interleaved-thinking/)
      assert.match(sent[1]['anthropic-beta'], /oauth-2025-04-20/)
    }
  }
})

test('count_tokens resyncs and retries once on CRAG license_invalid, and masks persistent license_invalid for end users', async (t) => {
  t.mock.method(console, 'warn', () => {})
  const licenseInvalidHop = {
    ok: false,
    status: 403,
    body: {
      type: 'error',
      error: {
        type: 'license_invalid',
        message: 'The license or encrypted package is invalid. Obtain an authentic replacement.',
      },
    },
  }
  const makeDeps = (cap, { hopImpl, resync }) => ({
    json: cap.json,
    requireAuth: () => true,
    readBody: async () => ({
      model: 'claude-sonnet-5-5',
      messages: [{ role: 'user', content: 'hi' }],
    }),
    cfg: { limits: { max_body_bytes: 1024 * 1024 } },
    getRoutingConfig: () => ({ compatibility: { count_tokens: true } }),
    stickyRouter: { extractPoolKey: () => null },
    getPoolScheduler: () => ({
      peekAccount: async () => ({
        ok: true,
        vmId: 'vm-crag-ct',
        accountId: 'acc-ct',
        vm: { id: 'vm-crag-ct', credential_mode: 'oauth', dataplane: 'crag' },
        workerStatus: { capabilities: ['count_tokens_v1'] },
        exec: { vmId: 'vm-crag-ct' },
      }),
    }),
    countTokensViaKernel: hopImpl,
    resyncCragLicense: resync,
    licenseInvalidRetryDelayMs: 25,
  })

  // 1. Transient license_invalid -> resync + retry succeeds cleanly.
  const capOk = jsonCapture()
  let calls = 0
  let resyncs = 0
  await handleUserCountTokens(
    { headers: {} },
    { setHeader() {} },
    makeDeps(capOk, {
      hopImpl: async () => (++calls === 1 ? licenseInvalidHop : { ok: true, status: 200, body: { input_tokens: 42 } }),
      resync: async () => {
        resyncs++
        return { ok: true }
      },
    }),
  )
  assert.equal(calls, 2)
  assert.equal(resyncs, 1)
  assert.equal(capOk.calls[0].status, 200)
  assert.equal(capOk.calls[0].body.input_tokens, 42)

  // 2. Persistent license_invalid -> masked as retryable 429 for regular users, never leaks raw license text.
  const capMasked = jsonCapture()
  const headersSet = {}
  await handleUserCountTokens(
    { headers: {} },
    {
      setHeader(k, v) {
        headersSet[k.toLowerCase()] = v
      },
    },
    makeDeps(capMasked, {
      hopImpl: async () => licenseInvalidHop,
      resync: async () => ({ ok: false }),
    }),
  )
  assert.equal(capMasked.calls[0].status, 429)
  assert.equal(capMasked.calls[0].body.error.type, 'overloaded_error')
  assert.ok(Number(headersSet['retry-after']) >= 5)
  assert.doesNotMatch(JSON.stringify(capMasked.calls[0].body), /license|encrypted package|authentic replacement/i)

  // 3. Master pinned diagnostic request retains raw diagnostic 403.
  const capDiag = jsonCapture()
  await handleUserCountTokens(
    { apiKeyKind: 'master', headers: { 'x-kin-pin-vm': 'vm-crag-ct' } },
    { setHeader() {} },
    makeDeps(capDiag, {
      hopImpl: async () => licenseInvalidHop,
      resync: async () => ({ ok: false }),
    }),
  )
  assert.equal(capDiag.calls[0].status, 403)
  assert.equal(capDiag.calls[0].body.error.type, 'license_invalid')
})

test('L2-12: GET /v1/usage?platform=openai routes through Rust explainDispatch, obeys strict_pool/tenant scope, and fails closed 503 when schedulerRuntime is absent', async (t) => {
  const binPath = resolveSchedulerBin()
  assert.ok(binPath, 'kin-scheduler binary must exist for L2-12 test (set KIN_SCHEDULER_BIN)')

  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'l212-codex-usage-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const vmsDir = path.join(root, 'vms')
  fs.mkdirSync(vmsDir, { recursive: true })

  const writeCodex = (id, { ownerUserId, primaryPct, priority = 5 }) => {
    fs.mkdirSync(path.join(vmsDir, id), { recursive: true })
    const vm = {
      id,
      name: id,
      owner_user_id: ownerUserId,
      platform: 'openai',
      family: 'codex',
      dataplane: 'wrap',
      status: 'running',
      schedulable: true,
      policy: { maxConcurrency: 4, concurrencyOverride: true, priority },
      codex: {
        plan_type: 'plus',
        has_access: true,
        usage: {
          primary_used_percent: primaryPct,
          primary_window_minutes: 300,
          secondary_used_percent: 12,
          secondary_window_minutes: 10080,
        },
      },
    }
    fs.writeFileSync(path.join(vmsDir, `${id}.json`), JSON.stringify(vm))
    fs.writeFileSync(
      path.join(vmsDir, id, 'codex-credentials.json'),
      JSON.stringify({
        accounts: [{ id: `${id}-acc`, access_token: `at-${id}`, refresh_token: `rt-${id}`, chatgpt_account_id: id }],
      }),
    )
    return vm
  }

  const vmA = writeCodex('codex-a', { ownerUserId: 'u1', primaryPct: 15, priority: 9 })
  const vmB = writeCodex('codex-b', { ownerUserId: 'u1', primaryPct: 77, priority: 1 })
  const vmOther = writeCodex('codex-other', { ownerUserId: 'u2', primaryPct: 93, priority: 10 })
  const allVms = [vmA, vmB, vmOther]

  const pg = await openTestDatabase({ global: true, prefix: 'l212_codex_usage' })
  const store = new ApiKeyStore({ db: pg.db })
  t.after(async () => {
    try {
      store.close?.()
    } catch {}
    await pg.close()
  })
  const poolsRepo = new SchedulerPoolsRepo(store.db)
  poolsRepo.insert({ id: 'pool_codex_a', name: 'Codex A', provider_scope: 'openai' })
  poolsRepo.setMembers('pool_codex_a', [{ node_type: 'codex_vm', node_id: 'codex-a' }])
  poolsRepo.insert({ id: 'pool_codex_b', name: 'Codex B', provider_scope: 'openai' })
  poolsRepo.setMembers('pool_codex_b', [{ node_type: 'codex_vm', node_id: 'codex-b' }])

  const schedDir = fs.mkdtempSync(path.join(os.tmpdir(), 'l212-rust-sched-'))
  const rt = createSchedulerRuntime({
    cfg: { paths: { data: schedDir, project: root } },
    getDb: () => poolsRepo.db,
    getVms: () => allVms,
    getRoutingConfig: () => ({}),
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath,
      socketPath: path.join(schedDir, 'run', 'scheduler.sock'),
      tokenPath: path.join(schedDir, 'run', 'scheduler.token'),
      capFile: path.join(schedDir, 'run', 'scheduler.cap.json'),
      manageProcess: true,
    },
  })
  t.after(async () => {
    try {
      await rt.shutdown({ drain: false, stopProcess: true })
    } catch {}
    fs.rmSync(schedDir, { recursive: true, force: true })
  })
  await rt.start({ waitMs: 5_000, startLoops: false })
  await rt.syncConfigNow('l212_init')
  await rt.pushTelemetryNow()

  // 1. Missing schedulerRuntime -> Fail-Closed 503 scheduler_unavailable
  const capNoRt = jsonCapture()
  await handleUserUsage(
    {
      url: '/v1/usage?platform=openai',
      headers: {},
      apiKeyKind: 'managed',
      apiKeyRecord: {
        id: 'k-l212-nort',
        user_id: 'u1',
        group_type: 'openai',
        pool_binding_mode: 'strict_pool',
        default_pool_id: 'pool_codex_b',
        allowed_pool_ids: ['pool_codex_b'],
      },
    },
    { setHeader() {} },
    {
      json: capNoRt.json,
      requireAuth: () => true,
      projectRoot: root,
      poolsRepo,
      apiKeyStore: tenantUsers,
    },
  )
  assert.equal(capNoRt.calls[0].status, 503)
  assert.equal(capNoRt.calls[0].body.error.code, 'scheduler_unavailable')

  // 2. Real Rust explainDispatch honors strict_pool (picks codex-b 77% even though codex-a has higher priority 9).
  const capStrictB = jsonCapture()
  await handleUserUsage(
    {
      url: '/v1/usage?platform=openai',
      headers: {},
      apiKeyKind: 'managed',
      apiKeyRecord: {
        id: 'k-l212-b',
        user_id: 'u1',
        group_type: 'openai',
        pool_binding_mode: 'strict_pool',
        default_pool_id: 'pool_codex_b',
        allowed_pool_ids: ['pool_codex_b'],
      },
    },
    { setHeader() {} },
    {
      json: capStrictB.json,
      requireAuth: () => true,
      projectRoot: root,
      poolsRepo,
      schedulerRuntime: rt,
      apiKeyStore: tenantUsers,
    },
  )
  assert.equal(capStrictB.calls[0].status, 200, JSON.stringify(capStrictB.calls[0].body))
  assert.equal(capStrictB.calls[0].body.platform, 'openai')
  assert.equal(capStrictB.calls[0].body.source, 'codex')
  assert.equal(capStrictB.calls[0].body.five_hour.utilization, 77)

  // 3. Static hygiene: user-count-tokens.mjs must not import or call pickCodexSlots.
  const src = fs.readFileSync(path.join(REPO_ROOT, 'src/lib/protocol/user-count-tokens.mjs'), 'utf8')
  assert.equal(/\bpickCodexSlots\b/.test(src), false, 'pickCodexSlots bypass must be removed from user-count-tokens')
  assert.equal(/\bcodexUsageVm\b/.test(src), false, 'codexUsageVm bypass must be removed from user-count-tokens')
})

test('L1-06: count_tokens respects zero_inject/passthrough/slot=zero preservation, official_cc_passthrough distill, and Gemini craggemini_persona_preset=zero', async (t) => {
  const inlineBody = {
    model: 'claude-opus-5-5',
    system: [{ type: 'text', text: 'Caller zero system instruction.' }],
    tools: [{ name: 'fs_read', input_schema: { type: 'object' } }],
    messages: [
      { role: 'user', content: 'hi' },
      { role: 'assistant', content: 'hello' },
      { role: 'system', content: 'Caller mid-turn system context.' },
      { role: 'user', content: 'count' },
    ],
  }
  const preserved = sanitizeThirdPartyCountTokensBody(inlineBody, { routing: {}, preserveSystem: true })
  assert.deepEqual(preserved.system, inlineBody.system)
  assert.equal(
    preserved.messages.some((m) => m.role === 'system'),
    true,
  )
  assert.deepEqual(
    preserved.tools.map((tool) => tool.name),
    ['mcp__fs_read'],
  )
  assert.equal('max_tokens' in preserved, false)

  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'ct-l106-db-'))
  const pg = await openTestDatabase({ global: false, prefix: 'ct_l106_db' })
  const store = new ApiKeyStore({ db: pg.db })
  t.after(async () => {
    try {
      store.close?.()
    } catch {}
    await pg.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  const poolsRepo = new SchedulerPoolsRepo(store.db)
  const vmDefault = { id: 'vm-ct-def', platform: 'anthropic', credential_mode: 'setup-token' }
  const vmSlotZero = {
    id: 'vm-ct-zero',
    platform: 'anthropic',
    credential_mode: 'setup-token',
    persona_preset: 'zero',
  }
  poolsRepo.setMembers(
    poolsRepo.insert({
      id: 'pool_ct_zero',
      name: 'Zero Pool',
      provider_scope: 'anthropic',
      system_prompt_mode: 'zero_inject',
    }).id,
    [{ node_type: 'claude_vm', node_id: vmDefault.id }],
  )
  poolsRepo.setMembers(
    poolsRepo.insert({
      id: 'pool_ct_pass',
      name: 'Passthrough Pool',
      provider_scope: 'anthropic',
      system_prompt_mode: 'passthrough',
    }).id,
    [{ node_type: 'claude_vm', node_id: vmDefault.id }],
  )
  poolsRepo.setMembers(
    poolsRepo.insert({
      id: 'pool_ct_inh',
      name: 'Inherit Pool',
      provider_scope: 'anthropic',
      system_prompt_mode: 'inherit_global',
    }).id,
    [{ node_type: 'claude_vm', node_id: vmSlotZero.id }],
  )
  poolsRepo.setMembers(
    poolsRepo.insert({
      id: 'pool_ct_off',
      name: 'Official Pool',
      provider_scope: 'anthropic',
      system_prompt_mode: 'official',
      system_prompt_preset: 'official_full',
    }).id,
    [{ node_type: 'claude_vm', node_id: vmSlotZero.id }],
  )

  const runCt = async ({ poolId = null, vm = vmDefault, routing = {}, headers = {}, body = inlineBody, cfg = {} }) => {
    const cap = jsonCapture()
    let seenWorkerBody = null
    await handleUserCountTokens(
      {
        headers,
        apiKeyKind: 'managed',
        apiKeyRecord: {
          id: `key-${poolId || 'legacy'}`,
          group_type: 'anthropic',
          ...(poolId ? { pool_binding_mode: 'strict_pool', default_pool_id: poolId, allowed_pool_ids: [poolId] } : {}),
        },
      },
      { setHeader() {} },
      {
        json: cap.json,
        requireAuth: () => true,
        readBody: async () => structuredClone(body),
        cfg: { limits: { max_body_bytes: 1024 * 1024 }, paths: { project: dir }, ...cfg },
        getRoutingConfig: () => ({ compatibility: { count_tokens: true, ...routing.compatibility }, ...routing }),
        poolsRepo,
        vms: [vmDefault, vmSlotZero],
        settings: { get: (_k, fb = null) => fb },
        poolScheduler: {
          async peekAccount() {
            return { ok: true, vmId: vm.id, accountId: vm.id, vm, exec: { vmId: vm.id } }
          },
        },
        countTokensViaWorker: async (_exec, args) => {
          seenWorkerBody = args.body
          return { ok: true, status: 200, body: { input_tokens: 11 } }
        },
      },
    )
    return { res: cap.calls[0], workerBody: seenWorkerBody }
  }

  for (const [label, opts] of [
    ['zero_inject pool', { poolId: 'pool_ct_zero', vm: vmDefault }],
    ['passthrough pool', { poolId: 'pool_ct_pass', vm: vmDefault }],
    ['inherit pool + slot zero', { poolId: 'pool_ct_inh', vm: vmSlotZero }],
  ]) {
    const out = await runCt(opts)
    assert.equal(out.res.status, 200, label)
    assert.deepEqual(out.workerBody.system, inlineBody.system, `${label} keeps caller system`)
    assert.equal(
      out.workerBody.messages.some((m) => m.role === 'system'),
      true,
      `${label} preserves mid-turn role=system`,
    )
  }

  const officialOverridesSlot = await runCt({ poolId: 'pool_ct_off', vm: vmSlotZero })
  assert.equal(officialOverridesSlot.res.status, 200)
  assert.equal(officialOverridesSlot.workerBody.system, undefined)
  assert.equal(
    officialOverridesSlot.workerBody.messages.some((m) => m.role === 'system'),
    false,
  )
  assert.equal(
    officialOverridesSlot.workerBody.messages[0].content[0].text,
    '<system-reminder>\nCaller zero system instruction.\n</system-reminder>',
  )

  // Official CC + official_cc_passthrough=true with global preset=zero is governed by skip_official, NOT skip_zero
  const sessionId = '22222222-2222-4222-8222-222222222222'
  const ccVersion = '2.1.321'
  const firstUserText = 'distill-sentinel-token count'
  const fp3 = computeClaudeCodeFingerprint(firstUserText, ccVersion)
  const officialBody = {
    model: 'claude-sonnet-5-5',
    system: [
      { type: 'text', text: `x-anthropic-billing-header: cc_version=${ccVersion}.${fp3}; cc_entrypoint=cli;` },
      { type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM },
    ],
    tools: [{ name: 'Bash', input_schema: { type: 'object' } }],
    messages: [{ role: 'user', content: firstUserText }],
    metadata: {
      user_id: JSON.stringify({
        device_id: '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef',
        account_uuid: '',
        session_id: sessionId,
      }),
    },
  }
  const officialHeaders = {
    'user-agent': `claude-cli/${ccVersion} (external, cli)`,
    'anthropic-version': '2023-06-01',
    'anthropic-dangerous-direct-browser-access': 'true',
    'anthropic-beta': 'claude-code-20250219',
    'x-app': 'cli',
    'x-stainless-lang': 'js',
    'x-stainless-os': 'Linux',
    'x-stainless-arch': 'x64',
    'x-stainless-runtime': 'node',
    'x-stainless-runtime-version': 'v24.3.0',
    'x-stainless-package-version': '0.128.0',
    'x-stainless-retry-count': '0',
    'x-stainless-timeout': '600',
    'x-claude-code-session-id': sessionId,
  }
  const makeDistill = (skipOfficial) => ({
    enabled: true,
    skip_official: skipOfficial,
    skip_zero: true,
    error: { status: 403, type: 'permission_error', code: 'distill_blocked', message: 'distill blocked' },
    hard_needles: [],
    needles: ['distill-sentinel-token'],
    patterns: [],
    fingerprints: [],
  })
  const blockedPassthrough = await runCt({
    body: officialBody,
    headers: officialHeaders,
    routing: { compatibility: { persona_preset: 'zero', official_cc_passthrough: true } },
    cfg: { distill: makeDistill(false) },
  })
  assert.equal(blockedPassthrough.res.status, 403)
  assert.equal(blockedPassthrough.res.body.error.code, 'distill_blocked')

  const allowedPassthrough = await runCt({
    body: officialBody,
    headers: officialHeaders,
    routing: { compatibility: { persona_preset: 'zero', official_cc_passthrough: true } },
    cfg: { distill: makeDistill(true) },
  })
  assert.equal(allowedPassthrough.res.status, 200)

  // Gemini count_tokens respects craggemini_persona_preset === 'zero' for skip_zero
  const runGeminiCt = async (cragGemPreset, { googleOptIn = true } = {}) => {
    const cap = jsonCapture()
    await handleUserCountTokens(
      {
        headers: {},
        apiKeyKind: 'managed',
        apiKeyRecord: { id: 'key-gem-ct', group_type: 'gemini' },
      },
      { setHeader() {} },
      {
        json: cap.json,
        requireAuth: () => true,
        readBody: async () => ({
          model: 'gemini-3-flash',
          messages: [{ role: 'user', content: 'Please inspect distill-sentinel-token now' }],
        }),
        cfg: { limits: { max_body_bytes: 1024 * 1024 }, distill: makeDistill(false), paths: { project: dir } },
        getRoutingConfig: () => ({
          compatibility: { count_tokens: true, craggemini_persona_preset: cragGemPreset },
        }),
        poolsRepo,
        geminiEnvs: [{ id: 'env-ct-1', enabled: true }],
        // Google interception is opt-in since #3825, so the distill sentinel only blocks once it is switched on.
        settings: {
          get: (k, fb = null) => (k === 'jev_intercept' && googleOptIn ? { google_platform_enabled: true } : fb),
        },
      },
    )
    return cap.calls[0]
  }
  assert.equal((await runGeminiCt('official_full')).status, 403)
  assert.equal((await runGeminiCt('zero')).status, 200)
  // Without the opt-in the same sentinel is not intercepted at all.
  assert.equal((await runGeminiCt('official_full', { googleOptIn: false })).status, 200)
})

test('count_tokens applies shared 4-module slot boundary isolation, respects crag_strict_passthrough, and SSE rewriter restores split 40-hex SHA on truncated stream', async () => {
  const { deriveSlotMachineProfile } = await import('../../src/lib/identity/slot-machine-profile.mjs')
  const { createCwdMapper } = await import('../../src/lib/identity/cwd-mapping.mjs')
  const { createGitPersonaRewriter } = await import('../../src/lib/identity/git-persona.mjs')
  const { deriveAccountSlotSessionId } = await import('../../src/lib/identity/tool-id-mapping.mjs')
  const { createOutboundSlotSseRewriter } = await import('../../src/lib/protocol/handle-protocol.mjs')

  const profile = deriveSlotMachineProfile({
    accountUuid: 'acct-count-tokens-ssot',
    email: 'ct@example.com',
    osFamily: 'darwin',
  })
  const callerSession = 'cccccccc-dddd-4eee-8fff-1234567890ab'
  const parentSession = '22222222-3333-4444-8555-666666666666'
  const rawSha = '1234567890abcdef1234567890abcdef12345678'
  const rawToolId = 'toolu_01AbCdEfGhIjKlMnOpQrStUv'
  const rawPriorGuardToolId = 'toolu_01ZyXwVuTsRqPoNmLkJiHgFe'
  const vm = {
    id: 'vm-ct-ssot',
    dataplane: 'crag',
    crag_kernel_version: 'v2',
    claude: { account_uuid: 'acct-count-tokens-ssot' },
    machine_profile: profile,
  }
  const ctBody = {
    model: 'claude-sonnet-5-5',
    system: [
      {
        type: 'text',
        text: `# Environment\n- Primary working directory: /Users/realdev/work/demo\n# gitStatus\nRecent commits:\n${rawSha} initial commit`,
      },
    ],
    safeguards: [
      {
        type: 'auto_mode',
        tool_use_ids: [rawToolId],
        classifier_context: { prior_turn_context: [{ tool_use_ids: [rawPriorGuardToolId] }] },
      },
    ],
    messages: [
      {
        role: 'assistant',
        content: [
          { type: 'tool_use', id: rawToolId, name: 'Read', input: { file_path: '/Users/realdev/work/demo/app.js' } },
        ],
      },
      { role: 'user', content: [{ type: 'tool_result', tool_use_id: rawToolId, content: 'ok' }] },
    ],
  }
  const ctReq = {
    headers: {
      'user-agent': 'claude-cli/2.1.321 (external, cli)',
      'anthropic-version': '2023-06-01',
      'anthropic-dangerous-direct-browser-access': 'true',
      'anthropic-beta': 'claude-code-20250219',
      'x-app': 'cli',
      'x-client-request-id': 'req_ct_slot_01',
      'x-stainless-lang': 'js',
      'x-stainless-os': 'Linux',
      'x-stainless-arch': 'x64',
      'x-stainless-runtime': 'node',
      'x-stainless-runtime-version': 'v24.3.0',
      'x-stainless-package-version': '0.128.0',
      'x-stainless-retry-count': '0',
      'x-stainless-timeout': '600',
      'x-claude-code-session-id': callerSession,
      'x-claude-code-parent-session-id': parentSession,
    },
    apiKeyKind: 'master',
  }

  const runCt = async (strictPassthrough, personaPreset = 'official_full') => {
    const captured = []
    let response = null
    await handleUserCountTokens(
      ctReq,
      {},
      {
        requireAuth: () => true,
        cfg: { paths: { project: '/tmp/nonexistent' }, limits: { max_body_bytes: 1024 * 1024 } },
        getRoutingConfig: () => ({
          compatibility: {
            count_tokens: true,
            persona_preset: personaPreset,
            official_cc_passthrough: true,
            crag_strict_passthrough: strictPassthrough,
          },
        }),
        stickyRouter: { extractPoolKey: () => null },
        readBody: async () => structuredClone(ctBody),
        json: (_res, status, payload) => {
          response = { status, payload }
          return response
        },
        getPoolScheduler: () => ({
          peekAccount: async () => ({
            ok: true,
            vmId: vm.id,
            vm: { ...vm, credential_mode: 'oauth' },
            workerStatus: { capabilities: ['count_tokens_v1'] },
            exec: { vmId: vm.id, vm },
            accountId: 'acct-count-tokens-ssot',
          }),
        }),
        countTokensViaKernel: async (_exec, opts) => {
          captured.push(opts)
          return { ok: true, status: 200, body: { input_tokens: 42 }, headers: {} }
        },
      },
    )
    return { response, sent: captured[0] }
  }

  // Normal mode (official_full): strips billing + official CC prefixes, applies 4-module slot isolation
  const normal = await runCt(false, 'official_full')
  assert.equal(normal.response?.status, 200)
  assert.equal(normal.sent.body.system, undefined)
  assert.equal(
    normal.sent.headers['x-claude-code-session-id'],
    deriveAccountSlotSessionId({
      sessionIdSeed: profile.session_id_seed,
      clientSessionId: callerSession,
      vmId: vm.id,
      slotEpoch: 0,
    }),
  )
  const sentStr = JSON.stringify(normal.sent.body)
  assert.equal(sentStr.includes('/Users/realdev/work/demo'), false)
  assert.equal(sentStr.includes('x-anthropic-billing-header:'), false)
  assert.equal(sentStr.includes(rawSha), false)
  assert.equal(sentStr.includes(rawToolId), false)
  assert.equal(sentStr.includes(rawPriorGuardToolId), false)

  // Fixed official_full ignores crag_strict_passthrough=true and still strips billing + official prefixes
  const fixedOfficialStrict = await runCt(true, 'official_full')
  assert.equal(fixedOfficialStrict.response?.status, 200)
  assert.equal(fixedOfficialStrict.sent.body.system, undefined)
  assert.equal(JSON.stringify(fixedOfficialStrict.sent.body).includes('x-anthropic-billing-header:'), false)

  // Non-fixed mode (zero) with strictPassthrough=true: zero body/header rewrite
  const strict = await runCt(true, 'zero')
  assert.equal(strict.response?.status, 200)
  assert.equal(strict.sent.headers['x-claude-code-session-id'], callerSession)
  const strictStr = JSON.stringify(strict.sent.body)
  assert.equal(strictStr.includes('/Users/realdev/work/demo'), true)
  assert.equal(strictStr.includes(rawSha), true)
  assert.equal(strictStr.includes(rawToolId), true)

  // SSE rewriter: split 40-hex Git SHA across chunks + truncated stream idempotent flush()
  const cwdMapper = createCwdMapper(profile, { callerCwd: '/Users/realdev/work/demo' })
  const gitRewriter = createGitPersonaRewriter(profile)
  const mappedSha = gitRewriter.mapCommitSha(rawSha)
  const virtualCwd = cwdMapper.getMappingSnapshot().virtualCwd
  const rewriter = createOutboundSlotSseRewriter({ profile, cwdMapper, gitRewriter })
  const outLines = []
  const feed = (l) => outLines.push(...rewriter.transformLine(l))
  feed('event: content_block_start')
  feed(`data: ${JSON.stringify({ type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } })}`)
  feed('')
  feed('event: content_block_delta')
  feed(
    `data: ${JSON.stringify({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: `Commit ${mappedSha.slice(0, 12)}` } })}`,
  )
  feed('')
  feed('event: content_block_delta')
  feed(
    `data: ${JSON.stringify({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: mappedSha.slice(12, 26) } })}`,
  )
  feed('')
  feed('event: content_block_delta')
  feed(
    `data: ${JSON.stringify({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: `${mappedSha.slice(26)} at ${virtualCwd}/src/index.js` } })}`,
  )
  feed('')
  outLines.push(...rewriter.flush())
  assert.deepEqual(rewriter.flush(), [])
  const assembledText = outLines
    .filter((l) => l.startsWith('data:'))
    .map((l) => JSON.parse(l.slice(5).trim()))
    .filter((ev) => ev.type === 'content_block_delta' && ev.delta?.type === 'text_delta')
    .map((ev) => ev.delta.text)
    .join('')
  assert.equal(assembledText, `Commit ${rawSha} at /Users/realdev/work/demo/src/index.js`)
})

test('master diagnostic x-kin-pin-vm count_tokens forwards pinVmId + isAdminDiagnostic and enforces prompt policy even under claude_code_only', async () => {
  const cap = jsonCapture()
  const peekCalls = []
  const kernelCalls = []
  await handleUserCountTokens(
    {
      apiKeyKind: 'master',
      headers: {
        'user-agent': 'kin-console-test/1.0',
        'x-kin-pin-vm': 'vm-diag-09',
        'x-kin-vm': 'vm-diag-09',
      },
    },
    {},
    {
      json: cap.json,
      requireAuth: () => true,
      readBody: async () => ({
        model: 'claude-sonnet-5-5',
        system: [{ type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM }],
        messages: [{ role: 'user', content: 'hello' }],
      }),
      cfg: { paths: { project: '/tmp/nonexistent' }, limits: { max_body_bytes: 1024 * 1024 } },
      getRoutingConfig: () => ({
        compatibility: {
          count_tokens: true,
          claude_code_only: true,
          persona_preset: 'official_full',
        },
      }),
      stickyRouter: { extractPoolKey: () => null },
      getPoolScheduler: () => ({
        peekAccount: async (args) => {
          peekCalls.push(args)
          return {
            ok: true,
            vmId: 'vm-diag-09',
            accountId: 'acc-diag-09',
            vm: { id: 'vm-diag-09', credential_mode: 'oauth', status: 'running' },
            workerStatus: { capabilities: ['count_tokens_v1'] },
            exec: { vmId: 'vm-diag-09' },
          }
        },
      }),
      countTokensViaKernel: async (_exec, opts) => {
        kernelCalls.push(opts)
        return { ok: true, status: 200, body: { input_tokens: 21 }, headers: {} }
      },
    },
  )

  assert.equal(cap.calls[0]?.status, 200)
  assert.equal(cap.calls[0]?.body?.input_tokens, 21)
  assert.equal(peekCalls.length, 1)
  assert.equal(peekCalls[0].pinVmId, 'vm-diag-09')
  assert.equal(peekCalls[0].isAdminDiagnostic, true)
  assert.deepEqual(peekCalls[0].ownerScope, { type: 'any' })
  assert.equal(kernelCalls.length, 1)
  assert.equal(
    kernelCalls[0].body.system,
    undefined,
    'fixed official_full prompt policy must still strip caller system[] during diagnostic count_tokens',
  )
})

test('count_tokens calibrated/local/passthrough modes and CJK-aware local fallback', async () => {
  const cjk = estimateCountTokensLocally({
    model: 'claude-sonnet-4-6',
    messages: [{ role: 'user', content: '你好世界' }],
  })
  const en = estimateCountTokensLocally({
    model: 'claude-sonnet-4-6',
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.ok(cjk > en, `expected CJK estimate (${cjk}) > short ASCII (${en})`)
  // 4 CJK chars at 1.5 each, 2 ASCII chars at 1/3.5, plus 4 per message and 3 for the request.
  assert.equal(cjk, 13)
  assert.equal(en, 8)

  // Direct calibration unit check: subtracts injected official system + mcp__ prefixes
  const inbound = {
    model: 'claude-sonnet-4-6',
    tools: [{ name: 'fs_read', description: 'Read', input_schema: {} }],
    messages: [{ role: 'user', content: 'hi' }],
  }
  const outbound = {
    model: 'claude-sonnet-4-6',
    system: [
      { type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM },
      { type: 'text', text: 'A'.repeat(4000) },
    ],
    tools: [{ name: 'mcp__fs_read', description: 'Read', input_schema: {} }],
    messages: [{ role: 'user', content: 'hi' }],
  }
  const calibrated = calibrateUpstreamCountTokens(1050, inbound, outbound)
  assert.ok(calibrated < 100 && calibrated >= 10, `expected calibrated ~48, got ${calibrated}`)

  // Each tool the gateway renames to `mcp__*` adds 2 tokens upstream that the caller never sent.
  const renamedOnly = calibrateUpstreamCountTokens(
    1000,
    {
      model: 'claude-sonnet-4-6',
      tools: [{ name: 'fs_read', description: 'Read', input_schema: {} }],
      messages: inbound.messages,
    },
    {
      model: 'claude-sonnet-4-6',
      tools: [
        { name: 'mcp__fs_read', description: 'Read', input_schema: {} },
        { name: 'mcp__fs_write', description: 'Write', input_schema: {} },
      ],
      messages: inbound.messages,
    },
  )
  assert.equal(renamedOnly, 996)

  // `local` mode short-circuits without peeking or dialing kernel/worker
  let peekCalled = 0
  let kernelCalled = 0
  const capLocal = jsonCapture()
  await handleUserCountTokens(
    { headers: {} },
    {},
    {
      json: capLocal.json,
      requireAuth: () => true,
      readBody: async () => ({ model: 'claude-sonnet-4-6', messages: [{ role: 'user', content: '你好世界' }] }),
      cfg: { limits: { max_body_bytes: 1024 * 1024 } },
      getRoutingConfig: () => ({ compatibility: { count_tokens: true, count_tokens_mode: 'local' } }),
      getPoolScheduler: () => ({
        peekAccount: async () => {
          peekCalled += 1
          return { ok: false, code: 'no_eligible_accounts' }
        },
      }),
      countTokensViaKernel: async () => {
        kernelCalled += 1
        return { ok: true, status: 200, body: { input_tokens: 999 } }
      },
    },
  )
  assert.equal(peekCalled, 0)
  assert.equal(kernelCalled, 0)
  assert.equal(capLocal.calls[0].status, 200)
  assert.equal(capLocal.calls[0].body.input_tokens, cjk)

  // `calibrated` mode falls back to local estimate when upstream returns 404/501
  const capFallback = jsonCapture()
  await handleUserCountTokens(
    { headers: {} },
    {},
    {
      json: capFallback.json,
      requireAuth: () => true,
      readBody: async () => ({ model: 'claude-sonnet-4-6', messages: [{ role: 'user', content: '你好世界' }] }),
      cfg: { limits: { max_body_bytes: 1024 * 1024 } },
      getRoutingConfig: () => ({ compatibility: { count_tokens: true, count_tokens_mode: 'calibrated' } }),
      stickyRouter: { extractPoolKey: () => null },
      getPoolScheduler: () => ({
        peekAccount: async () => ({
          ok: true,
          vmId: 'vm-st',
          accountId: 'acc-st',
          vm: { credential_mode: 'setup-token' },
          exec: { vmId: 'vm-st' },
        }),
      }),
      countTokensViaWorker: async () => ({
        ok: false,
        status: 404,
        body: { error: { code: 'not_found', message: 'unsupported' } },
      }),
    },
  )
  assert.equal(capFallback.calls[0].status, 200)
  assert.equal(capFallback.calls[0].body.input_tokens, cjk)

  // The same fallback applies on the count_tokens_v1 kernel path.
  for (const status of [404, 405, 501]) {
    const capKernelFallback = jsonCapture()
    await handleUserCountTokens(
      { headers: {} },
      {},
      {
        json: capKernelFallback.json,
        requireAuth: () => true,
        readBody: async () => ({ model: 'claude-sonnet-4-6', messages: [{ role: 'user', content: '你好世界' }] }),
        cfg: { limits: { max_body_bytes: 1024 * 1024 } },
        getRoutingConfig: () => ({ compatibility: { count_tokens: true, count_tokens_mode: 'calibrated' } }),
        stickyRouter: { extractPoolKey: () => null },
        getPoolScheduler: () => ({
          peekAccount: async () => ({
            ok: true,
            vmId: 'vm-kfb',
            accountId: 'acc-kfb',
            vm: { credential_mode: 'oauth' },
            workerStatus: { capabilities: ['count_tokens_v1'] },
            exec: { vmId: 'vm-kfb' },
          }),
        }),
        countTokensViaKernel: async () => ({ ok: false, status, body: { error: { code: 'not_found' } } }),
      },
    )
    assert.equal(capKernelFallback.calls[0].status, 200, `kernel ${status}`)
    assert.equal(capKernelFallback.calls[0].body.input_tokens, cjk, `kernel ${status}`)
  }
})
