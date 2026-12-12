import { test, beforeEach, afterEach } from 'node:test'
import assert from 'node:assert/strict'
import { openTestDatabase } from '../lib/pg-test-db.mjs'

import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  isRetryableCodexTransport,
  isRetryableSameCodexAccount,
  runCodexKernelHop,
  handleCodexProtocol as rawHandleCodexProtocol,
  isCodexGrantDead,
  parkCodexGrantDeadIfHit,
  codexFailoverBudget,
} from '../../src/lib/protocol/handle-codex.mjs'
import { persistCodexUsage, getVm, listVms } from '../../src/lib/vm/vm-registry.mjs'
import { StickyRouter } from '../../src/lib/pool/sticky-router.mjs'
import { getCodexKernelInFlight } from '../../src/lib/transport/codex-kernel-client.mjs'
import { codexSlotAllowsModel } from '../../src/lib/pool/codex-slot-pool.mjs'
import { activeHoursOf, evaluateActiveHours } from '../../src/lib/pool/active-hours.mjs'
import { markCodexGrantDead, persistCodexCredentialState } from '../../src/lib/vm/codex-slot.mjs'
import { SchedulerApiError } from '../../src/lib/transport/scheduler-client.mjs'

let databaseFixture
beforeEach(async () => {
  databaseFixture = await openTestDatabase({ global: true, prefix: 'entry_effort' })
})
afterEach(async () => {
  await databaseFixture?.close()
  databaseFixture = null
})

const mockRuntimes = new Map()

function mockCodexRuntimeFor(projectRoot) {
  let rt = mockRuntimes.get(projectRoot)
  if (rt) return rt
  let leaseSeq = 0
  const activeCount = new Map()
  const activeLeases = new Map()
  const stickyBySession = new Map()
  const heldVms = new Set()
  const waiters = []

  const wakeWaiters = () => {
    const pending = waiters.splice(0, waiters.length)
    for (const fn of pending) fn()
  }

  const tryPick = (params) => {
    const now = Date.now()
    const excluded = new Set(params.excludeNodes || [])
    const vms = listVms(projectRoot).filter((v) => v?.platform === 'openai')
    const modelMatched = vms.filter((v) => codexSlotAllowsModel(v, params.model))
    if (vms.length > 0 && modelMatched.length === 0) {
      throw new SchedulerApiError({
        status: 400,
        code: 'model_not_allowed',
        message: `model '${params.model || ''}' is not allowed on any GPT slot`,
      })
    }
    const nonExcluded = modelMatched.filter(
      (v) => !excluded.has(`codex_vm:${v.id}`) && !excluded.has(v.id) && !heldVms.has(v.id),
    )
    if (!nonExcluded.length) {
      throw new SchedulerApiError({ status: 503, code: 'pool_exhausted', message: 'No GPT slot available' })
    }
    const active = []
    let earliestRestUntil = null
    for (const vm of nonExcluded) {
      const ah = evaluateActiveHours(activeHoursOf(vm), now, vm.timezone)
      if (!ah.active) {
        earliestRestUntil = earliestRestUntil == null ? ah.until : Math.min(earliestRestUntil, ah.until)
        continue
      }
      active.push(vm)
    }
    if (!active.length && earliestRestUntil != null) {
      const retryAfterSec = Math.max(1, Math.ceil((earliestRestUntil - now) / 1000))
      throw new SchedulerApiError({
        status: 503,
        code: 'pool_unavailable',
        message: 'GPT slots are resting',
        retryAfterSec,
        explain: { reason: 'pool_resting' },
      })
    }
    const pinnedId = params.sessionId ? stickyBySession.get(params.sessionId) : null
    const ordered = pinnedId
      ? [...active.filter((v) => v.id === pinnedId), ...active.filter((v) => v.id !== pinnedId)]
      : active
    for (const vm of ordered) {
      const cap = Number(vm.policy?.maxConcurrency ?? vm.max_concurrency) || 16
      const cur = activeCount.get(vm.id) || 0
      if (cur < cap) {
        activeCount.set(vm.id, cur + 1)
        const leaseId = `codex-mock-lease-${++leaseSeq}`
        activeLeases.set(leaseId, { vmId: vm.id, sessionId: params.sessionId || null })
        return {
          lease_id: leaseId,
          lease_ttl_ms: 30_000,
          resolved_pool_id: params.originPoolId || '__default_codex__',
          selected_node: { node_type: 'codex_vm', node_id: vm.id, node_key: `codex_vm:${vm.id}` },
        }
      }
    }
    return null
  }

  rt = {
    heldVms,
    waiterCount: () => waiters.length,
    holdSlot(vmId) {
      activeCount.set(vmId, (activeCount.get(vmId) || 0) + 1)
      return {
        release() {
          const next = Math.max(0, (activeCount.get(vmId) || 1) - 1)
          if (next === 0) activeCount.delete(vmId)
          else activeCount.set(vmId, next)
          wakeWaiters()
        },
      }
    },
    async acquireNode(params, { signal, timeoutMs = 1500 } = {}) {
      const deadline = Date.now() + timeoutMs
      for (;;) {
        if (signal?.aborted) {
          throw Object.assign(new Error('aborted'), { name: 'AbortError' })
        }
        const hit = tryPick(params)
        if (hit) return hit
        const remaining = deadline - Date.now()
        if (params.noQueue || remaining <= 0) {
          throw new SchedulerApiError({
            status: 429,
            code: 'pool_overloaded',
            message: '号池负载过高，稍后再试',
            retryAfterSec: 1,
          })
        }
        await new Promise((resolve) => {
          const timer = setTimeout(
            () => {
              const idx = waiters.indexOf(onWake)
              if (idx >= 0) waiters.splice(idx, 1)
              resolve()
            },
            Math.min(remaining, 100),
          )
          const onWake = () => {
            clearTimeout(timer)
            resolve()
          }
          waiters.push(onWake)
        })
      }
    },
    async switchNode(body, opts) {
      const prev = activeLeases.get(body.release_lease_id)
      if (prev && (body.failure?.http_status === 401 || body.failure?.error_class === 'auth_error')) {
        heldVms.add(prev.vmId)
      }
      await this.releaseLease(body.release_lease_id, { outcome: 'error' })
      return this.acquireNode(body.next_attempt || {}, opts)
    },
    async commitLease(leaseId) {
      const rec = activeLeases.get(leaseId)
      if (rec?.sessionId) stickyBySession.set(rec.sessionId, rec.vmId)
    },
    async releaseLease(leaseId, payload) {
      const rec = activeLeases.get(leaseId)
      if (!rec) return
      activeLeases.delete(leaseId)
      if (rec.sessionId && payload?.outcome === 'ok') {
        stickyBySession.set(rec.sessionId, rec.vmId)
      }
      const next = Math.max(0, (activeCount.get(rec.vmId) || 1) - 1)
      if (next === 0) activeCount.delete(rec.vmId)
      else activeCount.set(rec.vmId, next)
      wakeWaiters()
    },
  }
  mockRuntimes.set(projectRoot, rt)
  return rt
}

function handleCodexProtocol(args = {}) {
  const schedulerRuntime = args.schedulerRuntime || (args.projectRoot ? mockCodexRuntimeFor(args.projectRoot) : null)
  return rawHandleCodexProtocol({ ...args, schedulerRuntime })
}

beforeEach(() => {
  mockRuntimes.clear()
})

test('502 upstream_transport is retryable before commit', () => {
  assert.equal(
    isRetryableCodexTransport({
      ok: false,
      status: 502,
      body: { error: { code: 'upstream_transport' } },
    }),
    true,
  )
  assert.equal(isRetryableCodexTransport({ ok: false, transportError: true, status: 0, committed: false }), true)
  assert.equal(
    isRetryableCodexTransport({
      ok: false,
      status: 502,
      committed: true,
      body: { error: { code: 'upstream_transport' } },
    }),
    false,
  )
  assert.equal(isRetryableCodexTransport({ ok: true, status: 200 }), false)
  assert.equal(isRetryableCodexTransport({ ok: false, status: 401, body: { error: { code: 'oauth_revoked' } } }), false)
})
test('server_is_overloaded retries only before output commitment', () => {
  const result = {
    ok: false,
    committed: false,
    status: 503,
    body: { error: { type: 'service_unavailable_error', code: 'server_is_overloaded' } },
  }
  assert.equal(isRetryableSameCodexAccount(result), true)
  assert.equal(isRetryableSameCodexAccount({ ...result, committed: true }), false)
  assert.equal(isRetryableSameCodexAccount(result, { headersSent: true }), false)
  assert.equal(isRetryableSameCodexAccount(result, { signal: AbortSignal.abort() }), false)
})

function overloadedResult(status, code) {
  return {
    ok: false,
    committed: false,
    status,
    body: { error: { code, message: 'busy' } },
  }
}

test('same-account retries accept server_is_overloaded on transient 5xx before commit', () => {
  for (const status of [500, 502, 503, 504]) {
    assert.equal(
      isRetryableSameCodexAccount(overloadedResult(status, 'server_is_overloaded')),
      true,
      `status ${status}`,
    )
  }
  assert.equal(isRetryableSameCodexAccount(overloadedResult(503, 'overloaded_error')), true)
})

test('same-account retries stop after commit, headers, cancel, conversion, or non-retryable status', () => {
  const base = overloadedResult(502, 'server_is_overloaded')
  assert.equal(isRetryableSameCodexAccount({ ...base, committed: true }), false)
  assert.equal(isRetryableSameCodexAccount(base, { headersSent: true }), false)
  assert.equal(isRetryableSameCodexAccount(base, { conversionError: new Error('bad stream') }), false)
  assert.equal(isRetryableSameCodexAccount(base, { signal: AbortSignal.abort() }), false)
  assert.equal(isRetryableSameCodexAccount(overloadedResult(429, 'server_is_overloaded')), false)
  assert.equal(
    isRetryableSameCodexAccount({
      ok: false,
      committed: false,
      status: 502,
      body: { error: { code: 'usage_limit_reached' } },
    }),
    false,
  )
})

test('runCodexKernelHop retries a silent first-hop 502 then succeeds', async () => {
  let n = 0
  const events = []
  const result = await runCodexKernelHop({
    hop: async ({ onEvent }) => {
      n += 1
      if (n === 1) return { ok: false, status: 502, body: { error: { code: 'upstream_transport' } } }
      await onEvent('data: {"type":"response.completed"}\n')
      return { ok: true, status: 200, terminalState: 'verified' }
    },
    onEvent: async (line) => events.push(line),
  })
  assert.equal(n, 2)
  assert.equal(result.ok, true)
  assert.equal(result.transport_retried, true)
  assert.equal(events.length, 1)
})

test('runCodexKernelHop does not retry after SSE has started', async () => {
  let n = 0
  const result = await runCodexKernelHop({
    hop: async ({ onEvent }) => {
      n += 1
      await onEvent('data: {"type":"response.created"}\n')
      return { ok: false, status: 502, body: { error: { code: 'upstream_transport' } } }
    },
  })
  assert.equal(n, 1)
  assert.equal(result.ok, false)
  assert.equal(result.transport_retried, undefined)
})

function writeGptVm(root, id) {
  const dir = path.join(root, 'vms')
  fs.mkdirSync(path.join(dir, id), { recursive: true })
  fs.writeFileSync(
    path.join(dir, `${id}.json`),
    JSON.stringify({
      id,
      name: id,
      platform: 'openai',
      family: 'codex',
      schedulable: true,
      status: 'running',
      has_token: true,
    }),
  )
  fs.writeFileSync(
    path.join(dir, id, 'codex-credentials.json'),
    JSON.stringify({
      accounts: [{ id: `${id}-acc`, access_token: 'at', refresh_token: 'rt', chatgpt_account_id: id }],
    }),
  )
}

test('GPT dispatch forwards the caller owner scope to Rust scheduler runtime', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-owner-'))
  try {
    writeGptVm(root, 'vm-gpt-mine')
    const seenScopes = []
    const makeSpyRt = () => ({
      async acquireNode(params) {
        seenScopes.push(params.ownerScope)
        return {
          lease_id: `l-${seenScopes.length}`,
          lease_ttl_ms: 30_000,
          selected_node: { node_type: 'codex_vm', node_id: 'vm-gpt-mine', node_key: 'codex_vm:vm-gpt-mine' },
        }
      },
      async commitLease() {},
      async releaseLease() {},
    })
    const invoke = (req, ownerScope) =>
      rawHandleCodexProtocol({
        req,
        res: { headersSent: false, write() {}, end() {} },
        protocol: 'openai.responses',
        ctx: { body: { model: 'gpt-5.4', input: 'hi', stream: false } },
        inbound: { stream: false },
        logBag: {},
        stats: { errors: 0, requests: 0, by_route: {} },
        json: (_r, status, body) => ({ status, body }),
        writeSSEHeaders() {},
        routing: {},
        projectRoot: root,
        ownerScope,
        schedulerRuntime: makeSpyRt(),
        ops: {
          writeCodexKernelConfig() {},
          ensureCodexKernel: async () => ({ ok: true }),
          streamCodexKernel: async () => ({ ok: true, status: 200, terminalState: 'verified', body: { id: 'ok' } }),
        },
      })
    await invoke(
      { headers: {}, apiKeyKind: 'managed', apiKeyRecord: { user_id: 'u1' } },
      { type: 'user', userId: 'u1' },
    )
    await invoke({ headers: {}, panelUser: 'alice', panelRole: 'user', panelUserId: 'u1' })
    await invoke({ headers: {}, apiKeyKind: 'master' })
    assert.deepEqual(seenScopes[0], { type: 'user', userId: 'u1' })
    assert.deepEqual(seenScopes[1], { type: 'user', userId: 'u1' })
    assert.equal(seenScopes[2]?.type, 'platform')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('quota 429 hops the next GPT slot and records 5h/7d extra', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-hop-'))
  writeGptVm(root, 'vm-gpt-a')
  writeGptVm(root, 'vm-gpt-b')
  const seen = []
  const res = {
    headersSent: false,
    statusCode: 0,
    body: null,
    ended: false,
    write() {},
    end() {
      this.ended = true
    },
  }
  const logBag = {}
  const out = await handleCodexProtocol({
    req: { headers: {}, apiKeyKind: 'user' },
    res,
    protocol: 'openai.responses',
    ctx: { body: { model: 'gpt-5.4', input: 'hi', stream: false } },
    inbound: { stream: false },
    logBag,
    stats: { errors: 0, requests: 0, by_route: {} },
    json: (_res, status, body) => {
      res.statusCode = status
      res.body = body
      return body
    },
    writeSSEHeaders() {
      res.headersSent = true
    },
    routing: {},
    projectRoot: root,
    ops: {
      writeCodexKernelConfig() {},
      ensureCodexKernel: async () => ({ ok: true }),
      streamCodexKernel: async ({ exec }) => {
        seen.push(exec.vmId)
        if (exec.vmId === 'vm-gpt-a') {
          return {
            ok: false,
            status: 429,
            committed: false,
            headers: {
              'x-codex-primary-used-percent': '100',
              'x-codex-primary-window-minutes': '300',
              'x-codex-primary-reset-after-seconds': '60',
            },
            body: { error: { type: 'api_error', code: 'usage_limit_reached', message: '5h' } },
          }
        }
        return {
          ok: true,
          status: 200,
          terminalState: 'verified',
          headers: {
            'x-codex-primary-used-percent': '8',
            'x-codex-primary-window-minutes': '300',
            'x-codex-secondary-used-percent': '3',
            'x-codex-secondary-window-minutes': '10080',
          },
          body: { id: 'resp_ok' },
        }
      },
    },
  })
  assert.deepEqual(seen, ['vm-gpt-a', 'vm-gpt-b'])
  assert.equal(res.statusCode, 200)
  assert.equal(out.id, 'resp_ok')
  assert.equal(logBag.codex_failed_over, true)
  assert.equal(logBag.vm_id, 'vm-gpt-b')
  const spent = getVm(root, 'vm-gpt-a')
  assert.equal(spent.codex.extra.codex_primary_used_percent, 100)
  assert.ok(spent.codex.extra.codex_limited_until)
  assert.equal(spent.codex.usage.quota.utilization_5h, 1)
  assert.equal(spent.schedulable, true)
  assert.equal(spent.schedule_disabled_reason ?? null, null)
  assert.equal(spent.claude?.temp_unschedulable_reason ?? spent.temp_unschedulable_reason ?? null, null)
  assert.ok(spent.codex.extra.codex_limited_until)
  assert.equal(spent.status, 'running')
  fs.rmSync(root, { recursive: true, force: true })
})

test('persistCodexUsage writes cluster 5h/7d quota', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-persist-'))
  writeGptVm(root, 'vm-gpt-a')
  const now = Date.now()
  persistCodexUsage(root, 'vm-gpt-a', {
    now,
    headers: {
      'x-codex-primary-used-percent': '25',
      'x-codex-primary-window-minutes': '300',
      'x-codex-secondary-used-percent': '10',
      'x-codex-secondary-window-minutes': '10080',
    },
  })
  const vm = getVm(root, 'vm-gpt-a')
  assert.equal(vm.codex.usage.quota.utilization_5h, 0.25)
  assert.equal(vm.codex.usage.quota.utilization_7d, 0.1)
  fs.rmSync(root, { recursive: true, force: true })
})

test('persistCodexUsage keeps switch on and refreshes quota telemetry after the 5h window opens', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-restore-'))
  writeGptVm(root, 'vm-gpt-a')
  const now = Date.now()
  persistCodexUsage(root, 'vm-gpt-a', {
    now,
    headers: {
      'x-codex-primary-used-percent': '100',
      'x-codex-primary-window-minutes': '300',
      'x-codex-primary-reset-after-seconds': '60',
    },
  })
  const spent = getVm(root, 'vm-gpt-a')
  assert.equal(spent.schedulable, true)
  assert.equal(spent.claude?.temp_unschedulable_reason ?? spent.temp_unschedulable_reason ?? null, null)
  assert.equal(spent.codex.usage.quota.utilization_5h, 1)
  assert.ok(spent.codex.extra.codex_limited_until)
  persistCodexUsage(root, 'vm-gpt-a', {
    now: now + 61_000,
    headers: {
      'x-codex-primary-used-percent': '12',
      'x-codex-primary-window-minutes': '300',
      'x-codex-primary-reset-after-seconds': '300',
    },
  })
  const restored = getVm(root, 'vm-gpt-a')
  assert.equal(restored.schedulable, true)
  assert.equal(restored.schedule_disabled_reason ?? null, null)
  assert.equal(restored.claude?.temp_unschedulable_reason, undefined)
  assert.equal(restored.codex.usage.quota.utilization_5h, 0.12)
  assert.equal(restored.codex.extra.codex_limited_until, undefined)
  fs.rmSync(root, { recursive: true, force: true })
})

test('openai.chat GPT request is washed to Responses before the kernel hop', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-wash-'))
  writeGptVm(root, 'vm-gpt-a')
  let hopBody = null
  const writes = []
  const res = {
    headersSent: false,
    write(chunk) {
      this.headersSent = true
      writes.push(String(chunk))
    },
    end() {},
  }
  const logBag = {}
  await handleCodexProtocol({
    req: { headers: { 'user-agent': 'cursor' } },
    res,
    protocol: 'openai.chat',
    ctx: {
      path: '/v1/chat/completions',
      body: {
        model: 'gpt-5.6-sol',
        messages: [
          { role: 'system', content: 'be brief' },
          { role: 'user', content: 'hello' },
        ],
        stream: true,
        max_completion_tokens: 32,
      },
    },
    inbound: { stream: true },
    logBag,
    stats: { errors: 0, requests: 0, by_route: {} },
    json: (_res, status, body) => {
      res.statusCode = status
      res.body = body
      return body
    },
    writeSSEHeaders() {
      res.headersSent = true
    },
    routing: {},
    projectRoot: root,
    ops: {
      writeCodexKernelConfig() {},
      ensureCodexKernel: async () => ({ ok: true }),
      streamCodexKernel: async ({ body, envelope, onEvent }) => {
        hopBody = envelope?.body || body
        await onEvent('data: {"type":"response.output_text.delta","delta":"Hi"}')
        await onEvent('data: {"type":"response.completed"}')
        return { ok: true, status: 200, terminalState: 'verified' }
      },
    },
  })
  assert.ok(hopBody)
  assert.equal(Array.isArray(hopBody.input), true)
  assert.equal(hopBody.messages, undefined)
  assert.equal(hopBody.input[0].role, 'developer')
  assert.equal(logBag.protocol, 'openai.responses')
  assert.equal(logBag.path, '/v1/responses')
  assert.equal(logBag.hop_meta.inbound_path, '/v1/chat/completions')
  assert.equal(logBag.hop_meta.inbound_protocol, 'openai.chat')
  assert.match(writes.join(''), /chat\.completion\.chunk/)
  fs.rmSync(root, { recursive: true, force: true })
})

for (const effort of ['high', 'none']) {
  test(`Codex handler logs requested and outbound effort: ${effort}`, async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-wash-'))
    writeGptVm(root, 'vm-gpt-a')
    let hopBody = null
    const writes = []
    const res = {
      headersSent: false,
      write(chunk) {
        this.headersSent = true
        writes.push(String(chunk))
      },
      end() {},
    }
    const logBag = { reasoning_effort: effort, actual_reasoning_effort: null }
    await handleCodexProtocol({
      req: { headers: { 'user-agent': 'cursor' } },
      res,
      protocol: 'openai.chat',
      ctx: {
        path: '/v1/chat/completions',
        body: {
          model: 'gpt-5.6-sol',
          reasoning_effort: effort,
          messages: [
            { role: 'system', content: 'be brief' },
            { role: 'user', content: 'hello' },
          ],
          stream: true,
          max_completion_tokens: 32,
        },
      },
      inbound: { stream: true },
      logBag,
      stats: { errors: 0, requests: 0, by_route: {} },
      json: (_res, status, body) => {
        res.statusCode = status
        res.body = body
        return body
      },
      writeSSEHeaders() {
        res.headersSent = true
      },
      routing: {},
      projectRoot: root,
      ops: {
        writeCodexKernelConfig() {},
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async ({ body, envelope, onEvent }) => {
          hopBody = envelope?.body || body
          await onEvent('data: {"type":"response.output_text.delta","delta":"Hi"}')
          await onEvent('data: {"type":"response.completed"}')
          return { ok: true, status: 200, terminalState: 'verified' }
        },
      },
    })
    assert.ok(hopBody)
    assert.equal(Array.isArray(hopBody.input), true)
    assert.equal(hopBody.messages, undefined)
    assert.equal(hopBody.input[0].role, 'developer')
    assert.equal(logBag.protocol, 'openai.responses')
    assert.equal(logBag.path, '/v1/responses')
    assert.equal(logBag.hop_meta.inbound_path, '/v1/chat/completions')
    assert.equal(logBag.hop_meta.inbound_protocol, 'openai.chat')
    assert.match(writes.join(''), /chat\.completion\.chunk/)
    assert.equal(logBag.reasoning_effort, effort)
    assert.equal(logBag.actual_reasoning_effort, effort)
    fs.rmSync(root, { recursive: true, force: true })
  })
}

test('GPT on anthropic.messages converts and pins a GPT slot', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-anth-'))
  writeGptVm(root, 'vm-gpt-a')
  const writes = []
  const res = {
    headersSent: false,
    write(chunk) {
      this.headersSent = true
      writes.push(String(chunk))
    },
    end() {
      this.ended = true
    },
  }
  const logBag = {}
  await handleCodexProtocol({
    req: { headers: { 'user-agent': 'curl/8.0' } },
    res,
    protocol: 'anthropic.messages',
    ctx: {
      body: {
        model: 'gpt-6-astra',
        max_tokens: 32,
        messages: [{ role: 'user', content: 'hello' }],
        stream: true,
      },
    },
    inbound: { stream: true },
    logBag,
    stats: { errors: 0, requests: 0, by_route: {} },
    json: (_res, status, body) => {
      res.statusCode = status
      res.body = body
      return body
    },
    writeSSEHeaders() {
      res.headersSent = true
    },
    routing: {
      codex: {
        protocols: { 'anthropic.messages': { mode: 'convert', enabled: true } },
        convert: { anthropic_to_codex: true },
        clients: { unknown: 'allow', openai_compatible: 'allow' },
      },
    },
    projectRoot: root,
    ops: {
      writeCodexKernelConfig() {},
      ensureCodexKernel: async () => ({ ok: true }),
      streamCodexKernel: async ({ onEvent }) => {
        await onEvent('data: {"type":"response.output_text.delta","delta":"Hi"}')
        await onEvent('data: {"type":"response.completed"}')
        return { ok: true, status: 200, terminalState: 'verified' }
      },
    },
  })
  assert.equal(logBag.vm_id, 'vm-gpt-a')
  assert.equal(logBag.error_code, undefined)
  assert.match(writes.join(''), /message_start/)
  assert.match(writes.join(''), /Hi/)
  fs.rmSync(root, { recursive: true, force: true })
})

test('Codex merges SSE cache read/write details with totals without adding reasoning twice', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-cache-'))
  writeGptVm(root, 'vm-gpt-a')
  const res = {
    headersSent: false,
    write() {
      this.headersSent = true
    },
    end() {
      this.ended = true
    },
  }
  const logBag = {}
  await handleCodexProtocol({
    req: { headers: {} },
    res,
    protocol: 'openai.responses',
    ctx: { body: { model: 'gpt-5.4', input: [], stream: true } },
    inbound: { stream: true },
    logBag,
    stats: { errors: 0, requests: 0, by_route: {} },
    json: (_res, status, body) => {
      res.statusCode = status
      res.body = body
      return body
    },
    writeSSEHeaders() {
      res.headersSent = true
    },
    routing: {},
    projectRoot: root,
    ops: {
      writeCodexKernelConfig() {},
      ensureCodexKernel: async () => ({ ok: true }),
      streamCodexKernel: async ({ onEvent }) => {
        await onEvent(
          'data: {"type":"response.completed","response":{"usage":{"input_tokens_details":{"cached_tokens":8,"cache_creation_tokens":4},"output_tokens_details":{"reasoning_tokens":6}}}}',
        )
        return {
          ok: true,
          status: 200,
          terminalState: 'verified',
          // The trailer reports only totals; cache details came from the SSE snapshot.
          usage: { input_tokens: 120, output_tokens: 9 },
        }
      },
    },
  })
  assert.equal(logBag.input_tokens, 108)
  assert.equal(logBag.output_tokens, 9)
  assert.equal(logBag.cache_read_tokens, 8)
  assert.equal(logBag.cache_creation_tokens, 4)
  assert.equal(logBag.usage.reasoning_tokens, 6)
  fs.rmSync(root, { recursive: true, force: true })
})

test('Codex keeps already-disjoint cache counters instead of re-extracting inclusive usage', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-disjoint-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  writeGptVm(root, 'vm-gpt-a')
  const logBag = {}
  await handleCodexProtocol(
    codexArgs(
      root,
      {
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async () => ({
          ok: true,
          status: 200,
          terminalState: 'verified',
          body: { id: 'resp_disjoint', output: [] },
          usage: { input_tokens: 108, output_tokens: 9, cache_read_input_tokens: 8, cache_creation_input_tokens: 4 },
        }),
      },
      { logBag },
    ),
  )
  assert.equal(logBag.input_tokens, 108)
  assert.equal(logBag.output_tokens, 9)
  assert.equal(logBag.cache_read_tokens, 8)
  assert.equal(logBag.cache_creation_tokens, 4)
})

test('request log first_token_ms uses firstTokenAt minus injected ingress t0', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-ttft-'))
  writeGptVm(root, 'vm-gpt-a')
  const res = {
    headersSent: false,
    write() {
      this.headersSent = true
    },
    end() {
      this.ended = true
    },
  }
  const t0 = 1_700_000_000_000
  const logBag = {}
  await handleCodexProtocol({
    req: { headers: {} },
    res,
    protocol: 'openai.responses',
    ctx: { body: { model: 'gpt-5.4', input: [], stream: true } },
    inbound: { stream: true },
    logBag,
    stats: { errors: 0, requests: 0, by_route: {} },
    json: (_res, status, body) => {
      res.statusCode = status
      res.body = body
      return body
    },
    writeSSEHeaders() {
      res.headersSent = true
    },
    routing: {},
    projectRoot: root,
    requestStartedAt: t0,
    ops: {
      writeCodexKernelConfig() {},
      ensureCodexKernel: async () => ({ ok: true }),
      streamCodexKernel: async () => ({
        ok: true,
        status: 200,
        terminalState: 'verified',
        ttftMs: 300,
        firstTokenAt: t0 + 1500,
        usage: { input_tokens: 4, output_tokens: 1 },
      }),
    },
  })
  assert.equal(logBag.first_token_ms, 1500)
  fs.rmSync(root, { recursive: true, force: true })
})

test('request log first_token_ms falls back to hop ttftMs without firstTokenAt', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-ttft-fb-'))
  writeGptVm(root, 'vm-gpt-a')
  const res = {
    headersSent: false,
    write() {
      this.headersSent = true
    },
    end() {
      this.ended = true
    },
  }
  const logBag = {}
  await handleCodexProtocol({
    req: { headers: {} },
    res,
    protocol: 'openai.responses',
    ctx: { body: { model: 'gpt-5.4', input: [], stream: true } },
    inbound: { stream: true },
    logBag,
    stats: { errors: 0, requests: 0, by_route: {} },
    json: (_res, status, body) => {
      res.statusCode = status
      res.body = body
      return body
    },
    writeSSEHeaders() {
      res.headersSent = true
    },
    routing: {},
    projectRoot: root,
    requestStartedAt: 1_700_000_000_000,
    ops: {
      writeCodexKernelConfig() {},
      ensureCodexKernel: async () => ({ ok: true }),
      streamCodexKernel: async () => ({
        ok: true,
        status: 200,
        terminalState: 'verified',
        ttftMs: 300,
        usage: { input_tokens: 4, output_tokens: 1 },
      }),
    },
  })
  assert.equal(logBag.first_token_ms, 300)
  fs.rmSync(root, { recursive: true, force: true })
})

test('Codex billing uses the completed event when hop usage has only zero totals', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-bill-'))
  writeGptVm(root, 'vm-gpt-a')
  const res = {
    headersSent: false,
    write() {
      this.headersSent = true
    },
    end() {
      this.ended = true
    },
  }
  const logBag = {}
  const stats = { errors: 0, requests: 0, by_route: {} }
  await handleCodexProtocol({
    req: { headers: {} },
    res,
    protocol: 'openai.responses',
    ctx: { body: { model: 'gpt-5.5', input: [], stream: true } },
    inbound: { stream: true },
    logBag,
    stats,
    json: (_res, status, body) => {
      res.statusCode = status
      res.body = body
      return body
    },
    writeSSEHeaders() {
      res.headersSent = true
    },
    routing: {},
    projectRoot: root,
    ops: {
      writeCodexKernelConfig() {},
      ensureCodexKernel: async () => ({ ok: true }),
      streamCodexKernel: async ({ onEvent }) => {
        await onEvent('data: {"type":"response.output_text.delta","delta":"Hi"}')
        await onEvent(
          'data: {"type":"response.completed","response":{"service_tier":"priority","usage":{"input_tokens":40,"output_tokens":2,"input_tokens_details":{"cached_tokens":5}}}}',
        )
        return {
          ok: true,
          status: 200,
          terminalState: 'verified',
          usage: { input_tokens: 0, output_tokens: 0 },
        }
      },
    },
  })
  assert.equal(logBag.input_tokens, 35)
  assert.equal(logBag.output_tokens, 2)
  assert.equal(logBag.cache_read_tokens, 5)
  // Nothing was sent, so the echoed tier does not pick the billing band; it is kept apart.
  assert.equal(logBag.usage.service_tier, null)
  assert.equal(logBag.upstream_service_tier, 'priority')
  assert.equal(logBag.error_code, undefined)
  assert.equal(logBag.final_state, 'verified')
  assert.equal(stats.errors, 0)
  fs.rmSync(root, { recursive: true, force: true })
})

test('#777 fast bills at the sent priority tier and records the upstream default echo', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-tier-'))
  writeGptVm(root, 'vm-gpt-a')
  const res = {
    headersSent: false,
    write() {
      this.headersSent = true
    },
    end() {
      this.ended = true
    },
  }
  const logBag = {}
  const envelopes = []
  await handleCodexProtocol({
    req: { headers: {} },
    res,
    protocol: 'openai.responses',
    ctx: { body: { model: 'gpt-6.1-sol', input: 'hi', stream: true, service_tier: 'fast' } },
    inbound: { stream: true },
    logBag,
    stats: { errors: 0, requests: 0, by_route: {} },
    json: (_res, status, body) => {
      res.statusCode = status
      res.body = body
      return body
    },
    writeSSEHeaders() {
      res.headersSent = true
    },
    routing: {},
    projectRoot: root,
    ops: {
      writeCodexKernelConfig() {},
      ensureCodexKernel: async () => ({ ok: true }),
      streamCodexKernel: async ({ envelope, onEvent }) => {
        envelopes.push(envelope)
        await onEvent(
          'data: {"type":"response.completed","response":{"service_tier":"DEFAULT","usage":{"input_tokens":10,"output_tokens":2}}}',
        )
        return { ok: true, status: 200, terminalState: 'verified' }
      },
    },
  })
  assert.equal(envelopes[0].body.service_tier, 'priority')
  assert.equal(logBag.usage.service_tier, 'priority')
  assert.equal(logBag.upstream_service_tier, 'default')
  fs.rmSync(root, { recursive: true, force: true })
})

test('panel allowed_models on the VM record rejects other GPT models before the hop', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-allow-'))
  writeGptVm(root, 'vm-gpt-a')
  const file = path.join(root, 'vms', 'vm-gpt-a.json')
  const raw = JSON.parse(fs.readFileSync(file, 'utf8'))
  fs.writeFileSync(file, JSON.stringify({ ...raw, policy: { allowed_models: ['gpt-5.5'] } }))
  let hops = 0
  const run = (model) => {
    const res = { headersSent: false, write() {}, end() {} }
    return handleCodexProtocol({
      req: { headers: { 'user-agent': 'curl/8.0' } },
      res,
      protocol: 'openai.responses',
      ctx: { path: '/v1/responses', body: { model, input: 'hi', stream: false } },
      inbound: { stream: false },
      logBag: {},
      stats: { errors: 0, requests: 0, by_route: {} },
      json: (_res, status, body) => ({ status, body }),
      writeSSEHeaders() {},
      routing: {},
      projectRoot: root,
      ops: {
        writeCodexKernelConfig() {},
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async ({ onEvent }) => {
          hops++
          await onEvent('data: {"type":"response.completed"}')
          return { ok: true, status: 200, terminalState: 'verified' }
        },
      },
    })
  }
  const denied = await run('gpt-5.4')
  assert.equal(denied.status, 400)
  assert.equal(denied.body.error.code, 'model_not_allowed')
  assert.equal(hops, 0)
  await run('gpt-5.5')
  assert.equal(hops, 1)
  fs.rmSync(root, { recursive: true, force: true })
})

test('GPT slot at max concurrency queues until a seat frees instead of 503', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-queue-'))
  writeGptVm(root, 'vm-gpt-a')
  const file = path.join(root, 'vms', 'vm-gpt-a.json')
  const raw = JSON.parse(fs.readFileSync(file, 'utf8'))
  fs.writeFileSync(file, JSON.stringify({ ...raw, policy: { maxConcurrency: 1 } }))
  let release
  const gate = new Promise((resolve) => {
    release = resolve
  })
  let hops = 0
  const run = (wait) =>
    handleCodexProtocol({
      req: { headers: { 'user-agent': 'curl/8.0' } },
      res: { headersSent: false, write() {}, end() {} },
      protocol: 'openai.responses',
      ctx: { path: '/v1/responses', body: { model: 'gpt-5.5', input: 'hi', stream: false } },
      inbound: { stream: false },
      logBag: {},
      stats: { errors: 0, requests: 0, by_route: {} },
      json: (_res, status, body) => ({ status, body }),
      writeSSEHeaders() {},
      routing: { pool: { fallback_wait_timeout_ms: 5000 } },
      projectRoot: root,
      ops: {
        writeCodexKernelConfig() {},
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async ({ onEvent }) => {
          hops++
          if (wait) await gate
          await onEvent('data: {"type":"response.completed"}')
          return { ok: true, status: 200, terminalState: 'verified' }
        },
      },
    })
  const busy = run(true)
  await new Promise((resolve) => setImmediate(resolve))
  const queued = run(false)
  await new Promise((resolve) => setTimeout(resolve, 50))
  assert.equal(hops, 1)
  assert.equal(mockCodexRuntimeFor(root).waiterCount(), 1)
  release()
  const [a, b] = await Promise.all([busy, queued])
  assert.equal(a.status, 200)
  assert.equal(b.status, 200)
  assert.equal(hops, 2)
  fs.rmSync(root, { recursive: true, force: true })
})

function codexArgs(root, ops, extras = {}) {
  return {
    req: { headers: { 'user-agent': 'curl/8.0', ...(extras.headers || {}) }, apiKeyKind: 'user' },
    res: { headersSent: false, write() {}, end() {} },
    protocol: 'openai.responses',
    ctx: { path: '/v1/responses', body: extras.body || { model: 'gpt-5.5', input: 'hi', stream: false } },
    inbound: { stream: false },
    logBag: extras.logBag || {},
    stats: { errors: 0, requests: 0, by_route: {} },
    json: (_res, status, body) => ({ status, body }),
    writeSSEHeaders() {},
    routing: extras.routing || { pool: { fallback_wait_timeout_ms: 5000 } },
    projectRoot: root,
    stickyRouter: extras.stickyRouter || null,
    ops: { writeCodexKernelConfig() {}, ...ops },
  }
}

test('#A07: two admissions racing through kernel init never exceed a cap of 1', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-atomic-'))
  writeGptVm(root, 'vm-gpt-a')
  const file = path.join(root, 'vms', 'vm-gpt-a.json')
  fs.writeFileSync(
    file,
    JSON.stringify({ ...JSON.parse(fs.readFileSync(file, 'utf8')), policy: { maxConcurrency: 1 } }),
  )
  let active = 0
  let maxActive = 0
  const ops = {
    ensureCodexKernel: async () => {
      await new Promise((resolve) => setTimeout(resolve, 20))
      return { ok: true }
    },
    streamCodexKernel: async ({ onEvent }) => {
      active += 1
      maxActive = Math.max(maxActive, active, getCodexKernelInFlight('vm-gpt-a'))
      await new Promise((resolve) => setTimeout(resolve, 10))
      await onEvent('data: {"type":"response.completed"}')
      active -= 1
      return { ok: true, status: 200, terminalState: 'verified' }
    },
  }
  const [a, b] = await Promise.all([
    handleCodexProtocol(codexArgs(root, ops)),
    handleCodexProtocol(codexArgs(root, ops)),
  ])
  assert.equal(a.status, 200)
  assert.equal(b.status, 200)
  assert.equal(maxActive, 1)
  assert.equal(getCodexKernelInFlight('vm-gpt-a'), 0)
  fs.rmSync(root, { recursive: true, force: true })
})

test('#A04: Codex failover stops at the Web SSOT max_accounts_per_request ceiling (3 total, not 1+3 or 5)', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-fifth-'))
  const ids = ['vm-gpt-a', 'vm-gpt-b', 'vm-gpt-c', 'vm-gpt-d', 'vm-gpt-e']
  for (const id of ids) writeGptVm(root, id)
  const seen = []
  const logBag = {}
  const out = await handleCodexProtocol(
    codexArgs(
      root,
      {
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async ({ exec, onEvent }) => {
          seen.push(exec.vm.id)
          if (seen.length < 5) {
            return { ok: false, status: 429, body: { error: { code: 'rate_limit_exceeded', message: 'slow down' } } }
          }
          await onEvent('data: {"type":"response.completed"}')
          return { ok: true, status: 200, terminalState: 'verified' }
        },
      },
      { logBag, routing: { failover: { max_account_switches: 10, max_accounts_per_request: 3 } } },
    ),
  )
  assert.equal(out.status, 429)
  assert.equal(seen.length, 3)
  assert.equal(new Set(seen).size, 3)
  assert.equal(logBag.attempt_count, 3)
  assert.equal(logBag.vm_id, seen[2])
  fs.rmSync(root, { recursive: true, force: true })
})

test('uncommitted 503 server_error fails over to the next GPT slot', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-503-'))
  for (const id of ['vm-gpt-a', 'vm-gpt-b']) writeGptVm(root, id)
  const seen = []
  const logBag = {}
  const out = await handleCodexProtocol(
    codexArgs(
      root,
      {
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async ({ exec, onEvent }) => {
          seen.push(exec.vm.id)
          if (seen.length === 1) {
            return {
              ok: false,
              status: 503,
              committed: false,
              body: { error: { type: 'server_error', code: 'server_error', message: 'busy' } },
            }
          }
          await onEvent('data: {"type":"response.completed"}')
          return { ok: true, status: 200, terminalState: 'verified' }
        },
      },
      { logBag, routing: { failover: { max_same_account_retries: 0 } } },
    ),
  )
  assert.equal(out.status, 200)
  assert.equal(seen.length, 2)
  assert.notEqual(seen[0], seen[1])
  assert.equal(logBag.attempt_count, 2)
  fs.rmSync(root, { recursive: true, force: true })
})

test('uncommitted 503 server_is_overloaded switches to the next GPT slot after same-account retries exhaust', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-503-ovl-'))
  try {
    for (const id of ['vm-gpt-a', 'vm-gpt-b']) writeGptVm(root, id)
    const seen = []
    const logBag = {}
    const out = await handleCodexProtocol(
      codexArgs(
        root,
        {
          ensureCodexKernel: async () => ({ ok: true }),
          streamCodexKernel: async ({ exec, onEvent }) => {
            seen.push(exec.vm.id)
            if (exec.vm.id === 'vm-gpt-a') {
              return {
                ok: false,
                status: 503,
                committed: false,
                body: {
                  error: {
                    type: 'service_unavailable_error',
                    code: 'server_is_overloaded',
                    message: 'Our servers are currently overloaded. Please try again later.',
                  },
                },
              }
            }
            await onEvent('data: {"type":"response.completed"}')
            return { ok: true, status: 200, terminalState: 'verified' }
          },
        },
        {
          logBag,
          routing: {
            failover: {
              max_same_account_retries: 1,
              same_account_retry_delay_ms: 0,
              max_account_switches: 2,
              max_total_attempts: 6,
            },
          },
        },
      ),
    )
    assert.equal(out.status, 200)
    assert.deepEqual(seen, ['vm-gpt-a', 'vm-gpt-a', 'vm-gpt-b'])
    assert.equal(logBag.attempt_count, 3)
    assert.equal(logBag.codex_failed_over, true)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('uncommitted 500 server_error fails over to the next GPT slot', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-500-'))
  for (const id of ['vm-gpt-a', 'vm-gpt-b']) writeGptVm(root, id)
  const seen = []
  const out = await handleCodexProtocol(
    codexArgs(
      root,
      {
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async ({ exec, onEvent }) => {
          seen.push(exec.vm.id)
          if (seen.length === 1) {
            return {
              ok: false,
              status: 500,
              committed: false,
              body: { error: { type: 'server_error', code: 'server_error', message: 'upstream' } },
            }
          }
          await onEvent('data: {"type":"response.completed"}')
          return { ok: true, status: 200, terminalState: 'verified' }
        },
      },
      { routing: { failover: { max_same_account_retries: 0 } } },
    ),
  )
  assert.equal(out.status, 200)
  assert.deepEqual(seen, ['vm-gpt-a', 'vm-gpt-b'])
  fs.rmSync(root, { recursive: true, force: true })
})

test('transient GPT failures retry the same account three times before switching', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-same-retry-'))
  for (const id of ['vm-gpt-a', 'vm-gpt-b']) writeGptVm(root, id)
  const seen = []
  const logBag = {}
  const out = await handleCodexProtocol(
    codexArgs(
      root,
      {
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async ({ exec, onEvent }) => {
          seen.push(exec.vm.id)
          if (exec.vm.id === 'vm-gpt-a') {
            return {
              ok: false,
              status: 500,
              committed: false,
              body: { error: { type: 'server_error', code: 'server_error', message: 'upstream' } },
            }
          }
          await onEvent('data: {"type":"response.completed"}')
          return { ok: true, status: 200, terminalState: 'verified' }
        },
      },
      {
        logBag,
        routing: { failover: { max_total_attempts: 12, max_same_account_retries: 3, max_account_switches: 3 } },
      },
    ),
  )
  assert.equal(out.status, 200)
  assert.deepEqual(seen, ['vm-gpt-a', 'vm-gpt-a', 'vm-gpt-a', 'vm-gpt-a', 'vm-gpt-b'])
  assert.equal(logBag.attempt_count, 5)
  assert.equal(logBag.codex_same_account_retried, 3)
  fs.rmSync(root, { recursive: true, force: true })
})

test('buffered Responses JSON returns the hop error without replaying after the first SSE event', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-same-emitted-'))
  for (const id of ['vm-gpt-a', 'vm-gpt-b']) writeGptVm(root, id)
  const seen = []
  const out = await handleCodexProtocol(
    codexArgs(root, {
      ensureCodexKernel: async () => ({ ok: true }),
      streamCodexKernel: async ({ exec, onEvent }) => {
        seen.push(exec.vm.id)
        await onEvent('data: {"type":"response.created"}')
        return { ok: false, status: 500, committed: false, body: { error: { code: 'server_error' } } }
      },
    }),
  )
  assert.deepEqual(out, { status: 500, body: { error: { code: 'server_error' } } })
  assert.deepEqual(seen, ['vm-gpt-a'])
  fs.rmSync(root, { recursive: true, force: true })
})

test('Codex failover stops at the configured attempt budget and clamps switches to max_accounts_per_request - 1', async () => {
  assert.deepEqual(codexFailoverBudget({ failover: { max_total_attempts: 3, max_account_switches: 2 } }), {
    maxAccounts: 3,
    maxAttempts: 3,
    maxSwitches: 2,
    maxSameAccountRetries: 3,
  })
  assert.deepEqual(codexFailoverBudget({ failover: { max_account_switches: 3, max_accounts_per_request: 3 } }), {
    maxAccounts: 3,
    maxAttempts: 12,
    maxSwitches: 2,
    maxSameAccountRetries: 3,
  })
  assert.deepEqual(codexFailoverBudget({ failover: { max_account_switches: 5 } }), {
    maxAccounts: 6,
    maxAttempts: 12,
    maxSwitches: 5,
    maxSameAccountRetries: 3,
  })
  assert.deepEqual(codexFailoverBudget({ failover: { max_account_switches: 3, max_accounts_per_request: 2 } }), {
    maxAccounts: 2,
    maxAttempts: 12,
    maxSwitches: 1,
    maxSameAccountRetries: 3,
  })
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-budget-'))
  for (const id of ['vm-gpt-a', 'vm-gpt-b', 'vm-gpt-c']) writeGptVm(root, id)
  const seen = []
  const out = await handleCodexProtocol(
    codexArgs(
      root,
      {
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async ({ exec }) => {
          seen.push(exec.vm.id)
          return { ok: false, status: 500, committed: false, body: { error: { code: 'server_error' } } }
        },
      },
      { routing: { failover: { max_total_attempts: 2, max_account_switches: 10 } } },
    ),
  )
  assert.equal(out.status, 500)
  assert.equal(seen.length, 2)
  fs.rmSync(root, { recursive: true, force: true })
})

test('a 401 parks the GPT slot so the next request skips it', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-401-'))
  for (const id of ['vm-gpt-a', 'vm-gpt-b']) writeGptVm(root, id)
  const seen = []
  const ops = {
    ensureCodexKernel: async () => ({ ok: true }),
    streamCodexKernel: async ({ exec, onEvent }) => {
      seen.push(exec.vm.id)
      if (exec.vm.id === 'vm-gpt-a') {
        return {
          ok: false,
          status: 401,
          committed: false,
          body: { error: { type: 'authentication_error', code: 'oauth_401', message: 'token expired' } },
        }
      }
      await onEvent('data: {"type":"response.completed"}')
      return { ok: true, status: 200, terminalState: 'verified' }
    },
  }
  const first = await handleCodexProtocol(codexArgs(root, ops))
  assert.equal(first.status, 200)
  assert.deepEqual(seen, ['vm-gpt-a', 'vm-gpt-b'])
  assert.equal(mockCodexRuntimeFor(root).heldVms.has('vm-gpt-a'), true)
  seen.length = 0
  const second = await handleCodexProtocol(codexArgs(root, ops))
  assert.equal(second.status, 200)
  assert.deepEqual(seen, ['vm-gpt-b'])
  fs.rmSync(root, { recursive: true, force: true })
})

// 仅明确的吊销文案（含 401/403）落盘摘池。
test('explicit revocation on 401/403 is grant death and unschedulable park on disk', () => {
  const revokedResult = {
    ok: false,
    status: 401,
    committed: false,
    body: {
      error: {
        message: 'Encountered invalidated oauth token for user, failing request',
        type: null,
        code: 'token_revoked',
        param: null,
      },
    },
  }
  // 判定：isCodexGrantDead 命中明确的吊销文案。
  assert.equal(isCodexGrantDead(revokedResult), true)
  assert.equal(isCodexGrantDead({ ok: false, status: 403, body: { error: { code: 'token_revoked' } } }), true)
  // 裸 401 / 403 不是 grant death（§2.9）
  assert.equal(isCodexGrantDead({ ok: false, status: 401, body: { error: { code: 'other' } } }), false)
  assert.equal(isCodexGrantDead({ ok: false, status: 403, body: { error: { code: 'unauthorized' } } }), false)
  assert.equal(isCodexGrantDead(null), false)
  // 落盘：unschedulable 四态 + paused + 双源 refresh_error
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-grantdead-'))
  const vmId = 'vm-grantdead'
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  const vmFile = path.join(root, 'vms', `${vmId}.json`)
  fs.writeFileSync(
    vmFile,
    JSON.stringify({ id: vmId, name: 'grantdead', status: 'running', schedulable: true, codex: {} }),
  )
  persistCodexCredentialState(root, vmId, { error: 'oauth_revoked' })
  markCodexGrantDead(root, vmId, { description: 'Encountered invalidated oauth token for user', status: 401 })
  const vm = JSON.parse(fs.readFileSync(vmFile, 'utf8'))
  assert.equal(vm.unschedulable?.reason, 'oauth_revoked')
  assert.equal(vm.schedulable, false)
  assert.equal(vm.schedule_disabled_reason, 'oauth_revoked')
  assert.equal(vm.status, 'paused')
  assert.equal(vm.codex.refresh_error, 'oauth_revoked')
  // 幂等：重复标记不重写
  const firstAt = vm.unschedulable.at
  markCodexGrantDead(root, vmId, { description: 'again' })
  const vm2 = JSON.parse(fs.readFileSync(vmFile, 'utf8'))
  assert.equal(vm2.unschedulable.at, firstAt)
  // 成功快照清 refresh_error（persistCodexCredentialState error:null）
  persistCodexCredentialState(root, vmId, { error: null })
  const vm3 = JSON.parse(fs.readFileSync(vmFile, 'utf8'))
  assert.equal(vm3.codex.refresh_error, undefined)
  fs.rmSync(root, { recursive: true, force: true })
})

test('invalid_grant 401 is NOT grant death (rotation race false positive)', () => {
  const result = { ok: false, status: 401, body: { error: { code: 'invalid_grant' } } }
  assert.equal(isCodexGrantDead(result), false)
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-grant-race-'))
  try {
    writeGptVm(root, 'vm-race')
    parkCodexGrantDeadIfHit(root, 'vm-race', { status: 401, text: JSON.stringify(result.body) })
    assert.equal(getVm(root, 'vm-race').unschedulable, undefined)
    assert.equal(getVm(root, 'vm-race').schedulable, true)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

// 已有其他 unschedulable 诊断（organization_disabled）不被 grant-death park 覆盖。
test('markCodexGrantDead preserves an existing unschedulable verdict', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-grantdead-org-'))
  const vmId = 'vm-org'
  const vmFile = path.join(root, 'vms', `${vmId}.json`)
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  fs.writeFileSync(
    vmFile,
    JSON.stringify({
      id: vmId,
      status: 'running',
      schedulable: false,
      unschedulable: { reason: 'organization_disabled', detail: null, at: '2026-11-24T08:00:00Z' },
    }),
  )
  markCodexGrantDead(root, vmId, { description: 'token_revoked', status: 401 })
  const vm = JSON.parse(fs.readFileSync(vmFile, 'utf8'))
  assert.equal(vm.unschedulable.reason, 'organization_disabled')
  assert.equal(vm.unschedulable.at, '2026-11-24T08:00:00Z')
  fs.rmSync(root, { recursive: true, force: true })
})

// 磁盘票被操作员换新（_token_version 前进）后，迟到的 grant-death park 不打死新票。
test('late grant-death park is refused after operator rotated the ticket', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-grantdead-late-'))
  const vmId = 'vm-late'
  const vmFile = path.join(root, 'vms', `${vmId}.json`)
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  fs.writeFileSync(
    vmFile,
    JSON.stringify({ id: vmId, status: 'running', schedulable: true, codex: { _token_version: 5 } }),
  )
  const parked = markCodexGrantDead(root, vmId, { description: 'token_revoked', status: 401 }, { tokenVersion: 3 })
  const vm = JSON.parse(fs.readFileSync(vmFile, 'utf8'))
  // 磁盘 version 5 > 请求时 version 3：park 被拒
  assert.equal(vm.unschedulable, undefined)
  assert.equal(vm.schedulable, true)
  fs.rmSync(root, { recursive: true, force: true })
})

// parkCodexGrantDeadIfHit：search/images JSON 端点的 401/403 响应体命中吊销或组织停用才落盘，裸 401/403 不误封。
test('parkCodexGrantDeadIfHit parses upstream 401/403 body and parks on revoke wording', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-parkif-'))
  const vmId = 'vm-parkif'
  const vmFile = path.join(root, 'vms', `${vmId}.json`)
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  fs.writeFileSync(vmFile, JSON.stringify({ id: vmId, status: 'running', schedulable: true, codex: {} }))
  // 非吊销 / 裸 401 / 裸 403：不动盘
  parkCodexGrantDeadIfHit(root, vmId, { status: 429, text: '{}' })
  parkCodexGrantDeadIfHit(root, vmId, {
    status: 401,
    text: JSON.stringify({ error: { code: 'unauthorized' } }),
  })
  parkCodexGrantDeadIfHit(root, vmId, {
    status: 403,
    text: JSON.stringify({ error: { code: 'forbidden' } }),
  })
  let vm = JSON.parse(fs.readFileSync(vmFile, 'utf8'))
  assert.equal(vm.unschedulable, undefined)
  // 403 吊销命中：落盘摘池
  parkCodexGrantDeadIfHit(root, vmId, {
    status: 403,
    text: JSON.stringify({
      error: { code: 'token_revoked', message: 'Encountered invalidated oauth token for user' },
    }),
  })
  vm = JSON.parse(fs.readFileSync(vmFile, 'utf8'))
  assert.equal(vm.unschedulable?.reason, 'oauth_revoked')
  assert.equal(vm.schedulable, false)

  // 401 invalid_grant 没有吊销证据：保留调度。
  const vm2Id = 'vm-parkif-ig'
  const vm2File = path.join(root, 'vms', `${vm2Id}.json`)
  fs.writeFileSync(vm2File, JSON.stringify({ id: vm2Id, status: 'running', schedulable: true, codex: {} }))
  parkCodexGrantDeadIfHit(root, vm2Id, {
    status: 401,
    text: JSON.stringify({ error: { code: 'invalid_grant' } }),
  })
  const vm2 = JSON.parse(fs.readFileSync(vm2File, 'utf8'))
  assert.equal(vm2.unschedulable, undefined)
  assert.equal(vm2.schedulable, true)

  // 403 organization_disabled 命中：落盘 organization_disabled 并上报 telemetry
  const vm3Id = 'vm-parkif-org'
  const vm3File = path.join(root, 'vms', `${vm3Id}.json`)
  fs.writeFileSync(vm3File, JSON.stringify({ id: vm3Id, status: 'running', schedulable: true, codex: {} }))
  const telemetry = []
  parkCodexGrantDeadIfHit(
    root,
    vm3Id,
    { status: 403, text: JSON.stringify({ error: { code: 'account_deactivated' } }) },
    { enqueueTelemetry: (items) => telemetry.push(...items) },
  )
  const vm3 = JSON.parse(fs.readFileSync(vm3File, 'utf8'))
  assert.equal(vm3.unschedulable?.reason, 'organization_disabled')
  assert.equal(vm3.schedulable, false)
  assert.equal(telemetry[0]?.unschedulable_reason, 'organization_disabled')

  fs.rmSync(root, { recursive: true, force: true })
})

test('#A11: an OpenAI pool that stays full answers 429 pool_overloaded', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-full-'))
  const vmId = 'vm-gpt-full'
  writeGptVm(root, vmId)
  const file = path.join(root, 'vms', `${vmId}.json`)
  fs.writeFileSync(
    file,
    JSON.stringify({ ...JSON.parse(fs.readFileSync(file, 'utf8')), policy: { maxConcurrency: 1 } }),
  )
  const held = mockCodexRuntimeFor(root).holdSlot(vmId)
  const args = codexArgs(root, { ensureCodexKernel: async () => ({ ok: true }) })
  args.routing = { pool: { fallback_wait_timeout_ms: 200 } }
  const headers = {}
  args.res.setHeader = (name, value) => {
    headers[name] = value
  }
  const keepAlive = setTimeout(() => {}, 15_000)
  try {
    const out = await handleCodexProtocol(args)
    assert.equal(out.status, 429)
    assert.equal(out.body.error.code, 'pool_overloaded')
    assert.equal(out.body.error.message, '号池负载过高，稍后再试')
    assert.ok(Number(headers['retry-after']) >= 1)
  } finally {
    clearTimeout(keepAlive)
    held.release()
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('an all-rest OpenAI pool answers 503 with Retry-After for the next window', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-rest-'))
  const vmId = 'vm-gpt-rest'
  writeGptVm(root, vmId)
  const file = path.join(root, 'vms', `${vmId}.json`)
  // A UTC window opening 2–3h from now: `now` is always outside.
  const pad = (n) => String(n).padStart(2, '0')
  const hour = new Date().getUTCHours()
  const active_hours = { start: `${pad((hour + 3) % 24)}:00`, end: `${pad((hour + 5) % 24)}:00`, timezone: 'UTC' }
  fs.writeFileSync(file, JSON.stringify({ ...JSON.parse(fs.readFileSync(file, 'utf8')), policy: { active_hours } }))
  const args = codexArgs(root, { ensureCodexKernel: async () => ({ ok: true }) })
  const headers = {}
  args.res.setHeader = (name, value) => {
    headers[name] = value
  }
  try {
    const out = await handleCodexProtocol(args)
    assert.equal(out.status, 429)
    assert.equal(out.body.error.code, 'pool_unavailable')
    assert.equal(out.body.error.message, '负载过高稍后重试')
    assert.equal(args.logBag.error_code, 'pool_unavailable')
    // Public client body MUST NOT leak internal scheduler explain details
    assert.equal(out.body.error.explain, undefined)
    assert.equal(args.logBag.scheduler_explain?.reason, 'pool_resting')
    const secs = Number(headers['retry-after'])
    assert.ok(secs > 2 * 3600 && secs <= 3 * 3600, `retry-after=${secs}`)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

function emptyCodexRes() {
  return { headersSent: false, write() {}, end() {} }
}

async function hopCodex({ root, stickyRouter, routing = {}, headers = {}, body, onHop }) {
  const envelopes = []
  const res = emptyCodexRes()
  const out = await handleCodexProtocol({
    req: { headers, apiKeyKind: 'user' },
    res,
    protocol: 'openai.responses',
    ctx: { body },
    inbound: { stream: false },
    logBag: {},
    stats: { errors: 0, requests: 0, by_route: {} },
    json: (_res, status, payload) => {
      res.statusCode = status
      res.body = payload
      return payload
    },
    writeSSEHeaders() {
      res.headersSent = true
    },
    routing,
    projectRoot: root,
    stickyRouter,
    ops: {
      writeCodexKernelConfig() {},
      ensureCodexKernel: async () => ({ ok: true }),
      streamCodexKernel: async (args) => {
        envelopes.push(args.envelope)
        if (onHop) return onHop(args)
        return { ok: true, status: 200, terminalState: 'verified', body: { id: 'resp_ok' } }
      },
    },
  })
  return { out, envelopes, res }
}

test('codex rebuild outbound session is not the inbound session', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-sess-'))
  const sticky = new StickyRouter({ dataDir: path.join(root, 'data'), config: { sticky: { enabled: true } } })
  writeGptVm(root, 'vm-gpt-a')
  const inbound = '11111111-1111-4111-8111-111111111111'
  const { envelopes } = await hopCodex({
    root,
    stickyRouter: sticky,
    headers: { 'x-session-id': inbound },
    body: {
      model: 'gpt-5.4',
      input: 'hi',
      stream: false,
      prompt_cache_key: inbound,
      conversation_id: inbound,
      session_id: inbound,
      previous_response_id: 'resp_keep',
    },
  })
  const session = envelopes[0].session
  assert.notEqual(session.session_id, inbound)
  assert.match(session.session_id, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/)
  assert.equal(session.previous_response_id, 'resp_keep')
  assert.equal(envelopes[0].body.prompt_cache_key, session.session_id)
  assert.equal(envelopes[0].body.conversation_id, undefined)
  assert.equal(envelopes[0].body.session_id, undefined)
  sticky.db?.close?.()
  fs.rmSync(root, { recursive: true, force: true })
})

test('Codex follow-ups keep their VM and outbound session after another VM gains priority', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-stable-'))
  const sticky = new StickyRouter({ dataDir: path.join(root, 'data'), config: { sticky: { enabled: true } } })
  t.after(() => {
    sticky.db.close()
    fs.rmSync(root, { recursive: true, force: true })
  })
  writeGptVm(root, 'vm-gpt-a')
  const seen = []
  const onHop = ({ exec }) => {
    seen.push(exec.vmId)
    return { ok: true, status: 200, terminalState: 'verified', body: { id: 'resp_ok' } }
  }
  const inbound = 'sess-stable'
  const first = await hopCodex({
    root,
    stickyRouter: sticky,
    headers: { 'x-session-id': inbound },
    body: { model: 'gpt-5.4', input: 'hi', stream: false },
    onHop,
  })
  writeGptVm(root, 'vm-gpt-b')
  const otherVmFile = path.join(root, 'vms', 'vm-gpt-b.json')
  const otherVm = JSON.parse(fs.readFileSync(otherVmFile, 'utf8'))
  otherVm.policy = { priority: 10, weight: 10 }
  fs.writeFileSync(otherVmFile, JSON.stringify(otherVm))
  const second = await hopCodex({
    root,
    stickyRouter: sticky,
    headers: { 'x-session-id': inbound },
    body: { model: 'gpt-5.4', input: 'hi again', stream: false },
    onHop,
  })
  assert.deepEqual(seen, ['vm-gpt-a', 'vm-gpt-a'])
  assert.ok(first.envelopes[0].session.session_id)
  assert.notEqual(first.envelopes[0].session.session_id, inbound)
  assert.equal(second.envelopes[0].session.session_id, first.envelopes[0].session.session_id)
  assert.equal(second.envelopes[0].headers['session-id'], first.envelopes[0].headers['session-id'])
  assert.equal(second.envelopes[0].body.prompt_cache_key, first.envelopes[0].body.prompt_cache_key)
})

test('M3 D4: handleCodexProtocol fails closed 503 scheduler_unavailable when runtime is absent', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-d4-'))
  try {
    writeGptVm(root, 'vm-gpt-a')
    const headers = {}
    const res = {
      headersSent: false,
      setHeader(k, v) {
        headers[k.toLowerCase()] = v
      },
      write() {},
      end() {},
    }
    const logBag = {}
    const out = await rawHandleCodexProtocol({
      req: { headers: {}, apiKeyKind: 'user' },
      res,
      protocol: 'openai.responses',
      ctx: { body: { model: 'gpt-5.4', input: 'hi', stream: false } },
      inbound: { stream: false },
      logBag,
      stats: { errors: 0, requests: 0, by_route: {} },
      json: (_r, status, body) => ({ status, body }),
      writeSSEHeaders() {},
      routing: {},
      projectRoot: root,
    })
    assert.equal(out.status, 429)
    assert.equal(out.body.error.code, 'scheduler_unavailable')
    assert.equal(out.body.error.message, '负载过高稍后重试')
    assert.equal(headers['retry-after'], '1')
    assert.equal(logBag.error_code, 'scheduler_unavailable')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('codex rebuild remints session after failover to another slot', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-fail-'))
  const sticky = new StickyRouter({ dataDir: path.join(root, 'data'), config: { sticky: { enabled: true } } })
  writeGptVm(root, 'vm-gpt-a')
  writeGptVm(root, 'vm-gpt-b')
  const inbound = 'sess-fail'
  const seen = []
  const envelopes = []
  const res = emptyCodexRes()
  await handleCodexProtocol({
    req: { headers: { 'x-session-id': inbound }, apiKeyKind: 'user' },
    res,
    protocol: 'openai.responses',
    ctx: { body: { model: 'gpt-5.4', input: 'hi', stream: false } },
    inbound: { stream: false },
    logBag: {},
    stats: { errors: 0, requests: 0, by_route: {} },
    json: (_res, status, payload) => {
      res.statusCode = status
      return payload
    },
    writeSSEHeaders() {
      res.headersSent = true
    },
    routing: {},
    projectRoot: root,
    stickyRouter: sticky,
    ops: {
      writeCodexKernelConfig() {},
      ensureCodexKernel: async () => ({ ok: true }),
      streamCodexKernel: async ({ exec, envelope }) => {
        seen.push(exec.vmId)
        envelopes.push(envelope)
        if (exec.vmId === 'vm-gpt-a') {
          return {
            ok: false,
            status: 429,
            committed: false,
            headers: {
              'x-codex-primary-used-percent': '100',
              'x-codex-primary-window-minutes': '300',
              'x-codex-primary-reset-after-seconds': '60',
            },
            body: { error: { type: 'api_error', code: 'usage_limit_reached', message: '5h' } },
          }
        }
        return { ok: true, status: 200, terminalState: 'verified', body: { id: 'resp_ok' } }
      },
    },
  })
  assert.deepEqual(seen, ['vm-gpt-a', 'vm-gpt-b'])
  assert.equal(envelopes.length, 2)
  assert.notEqual(envelopes[0].session.session_id, inbound)
  assert.notEqual(envelopes[1].session.session_id, inbound)
  assert.notEqual(envelopes[0].session.session_id, envelopes[1].session.session_id)
  const followup = await hopCodex({
    root,
    stickyRouter: sticky,
    headers: { 'x-session-id': inbound },
    body: { model: 'gpt-5.4', input: 'hi after failover', stream: false },
  })
  assert.equal(followup.envelopes[0].session.session_id, envelopes[1].session.session_id)
  assert.equal(followup.envelopes[0].body.prompt_cache_key, envelopes[1].session.session_id)
  sticky.db?.close?.()
  fs.rmSync(root, { recursive: true, force: true })
})

test('codex rebuild stand-in hop does not overwrite home outbound session', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-standin-'))
  const sticky = new StickyRouter({ dataDir: path.join(root, 'data'), config: { sticky: { enabled: true } } })
  t.after(() => {
    sticky.db?.close?.()
    fs.rmSync(root, { recursive: true, force: true })
  })
  writeGptVm(root, 'vm-gpt-a')
  writeGptVm(root, 'vm-gpt-b')
  const inbound = 'sess-standin'
  let leaseSeq = 0
  let nextPick = { vmId: 'vm-gpt-a', stoodIn: false }
  const runtime = {
    acquireNode: async () => ({
      lease_id: `lease-${++leaseSeq}`,
      selected_node: { node_id: nextPick.vmId, node_key: `codex_vm:${nextPick.vmId}` },
      stood_in: nextPick.stoodIn,
    }),
    commitLease: async () => ({ ok: true }),
    releaseLease: async () => ({ ok: true }),
  }
  const runTurn = async (text) => {
    const envelopes = []
    const res = emptyCodexRes()
    await rawHandleCodexProtocol({
      req: { headers: { 'x-session-id': inbound }, apiKeyKind: 'user' },
      res,
      protocol: 'openai.responses',
      ctx: { body: { model: 'gpt-5.4', input: text, stream: false } },
      inbound: { stream: false },
      logBag: {},
      stats: { errors: 0, requests: 0, by_route: {} },
      json: (_res, status, payload) => {
        res.statusCode = status
        return payload
      },
      writeSSEHeaders() {
        res.headersSent = true
      },
      routing: {},
      projectRoot: root,
      stickyRouter: sticky,
      schedulerRuntime: runtime,
      ops: {
        writeCodexKernelConfig() {},
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async ({ envelope }) => {
          envelopes.push(envelope)
          return { ok: true, status: 200, terminalState: 'verified', body: { id: 'resp_ok' } }
        },
      },
    })
    return envelopes[0]
  }
  const home1 = await runTurn('turn 1 home')
  nextPick = { vmId: 'vm-gpt-b', stoodIn: true }
  const borrow1 = await runTurn('turn 2 borrow')
  const borrow2 = await runTurn('turn 3 borrow again')
  nextPick = { vmId: 'vm-gpt-a', stoodIn: false }
  const home2 = await runTurn('turn 4 back home')
  assert.notEqual(borrow1.session.session_id, home1.session.session_id)
  assert.equal(borrow2.session.session_id, borrow1.session.session_id)
  assert.equal(home2.session.session_id, home1.session.session_id)
  assert.equal(home2.headers['session-id'], home1.headers['session-id'])
  assert.equal(home2.body.prompt_cache_key, home1.body.prompt_cache_key)
})

test('codex passthrough keeps the inbound session and cache key', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-pass-'))
  const sticky = new StickyRouter({ dataDir: path.join(root, 'data'), config: { sticky: { enabled: true } } })
  writeGptVm(root, 'vm-gpt-a')
  const inbound = 'sess-pass'
  const { envelopes } = await hopCodex({
    root,
    stickyRouter: sticky,
    routing: { sticky: { outbound_session: 'passthrough' } },
    headers: { 'x-session-id': inbound },
    body: {
      model: 'gpt-5.4',
      input: 'hi',
      stream: false,
      prompt_cache_key: 'cache-pass',
      conversation_id: inbound,
    },
  })
  assert.equal(envelopes[0].session.session_id, inbound)
  assert.equal(envelopes[0].body.prompt_cache_key, 'cache-pass')
  assert.equal(envelopes[0].body.conversation_id, inbound)
  sticky.db?.close?.()
  fs.rmSync(root, { recursive: true, force: true })
})

test('codex passthrough without an inbound session derives a stable fallback session', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-pass-fallback-'))
  const sticky = new StickyRouter({ dataDir: path.join(root, 'data'), config: { sticky: { enabled: true } } })
  writeGptVm(root, 'vm-gpt-a')
  const opener = (question) => ({
    model: 'gpt-5.4',
    stream: false,
    input: [
      {
        type: 'message',
        role: 'user',
        content: [
          { type: 'input_text', text: '<system-reminder>Today: 2026-10-04; cwd: /work/demo</system-reminder>' },
          { type: 'input_text', text: question },
        ],
      },
    ],
  })
  const routing = { sticky: { outbound_session: 'passthrough' } }
  const first = await hopCodex({ root, stickyRouter: sticky, routing, body: opener('会话 A 的问题') })
  const again = await hopCodex({ root, stickyRouter: sticky, routing, body: opener('会话 A 的问题') })
  const other = await hopCodex({ root, stickyRouter: sticky, routing, body: opener('会话 B 的问题') })
  const sessionId = first.envelopes[0].session.session_id
  assert.match(sessionId, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/)
  assert.equal(again.envelopes[0].session.session_id, sessionId)
  assert.notEqual(other.envelopes[0].session.session_id, sessionId)
  sticky.db?.close?.()
  fs.rmSync(root, { recursive: true, force: true })
})

test('openai.responses stream names each kernel SSE frame after its payload type', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-sse-names-'))
  writeGptVm(root, 'vm-gpt-a')
  const writes = []
  const res = {
    headersSent: false,
    write(chunk) {
      this.headersSent = true
      writes.push(String(chunk))
    },
    end() {},
  }
  await handleCodexProtocol({
    req: { headers: {} },
    res,
    protocol: 'openai.responses',
    ctx: { path: '/v1/responses', body: { model: 'gpt-5.5', input: 'hi', stream: true } },
    inbound: { stream: true },
    logBag: {},
    stats: { errors: 0, requests: 0, by_route: {} },
    json: (_res, status, body) => {
      res.statusCode = status
      res.body = body
      return body
    },
    writeSSEHeaders() {
      res.headersSent = true
    },
    routing: {},
    projectRoot: root,
    ops: {
      writeCodexKernelConfig() {},
      ensureCodexKernel: async () => ({ ok: true }),
      streamCodexKernel: async ({ onEvent }) => {
        // kin-codex-kernel labels every frame "event: response"
        for (const line of [
          'event: response',
          'data: {"type":"response.created","response":{"id":"resp_1"}}',
          '',
          'event: response',
          'data: {"type":"response.output_text.delta","delta":"pong"}',
          '',
          'event: response',
          'data: {"type":"response.completed","response":{"id":"resp_1","status":"completed"}}',
          '',
        ]) {
          await onEvent(line)
        }
        return { ok: true, status: 200, terminalState: 'verified' }
      },
    },
  })
  const out = writes.join('')
  assert.doesNotMatch(out, /^event: response$/m)
  assert.match(out, /^event: response\.created\ndata: \{"type":"response\.created"/m)
  assert.match(out, /^event: response\.output_text\.delta\ndata: /m)
  assert.match(out, /^event: response\.completed\ndata: /m)
  fs.rmSync(root, { recursive: true, force: true })
})

test('tool argument disagreement terminates the client stream instead of recording token usage as success', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-args-'))
  writeGptVm(root, 'vm-gpt-tools')
  let wire = ''
  const res = {
    headersSent: false,
    write: (chunk) => {
      wire += chunk
    },
    end() {},
  }
  const stats = { errors: 0, requests: 0, by_route: {} }
  const logBag = {}
  try {
    await handleCodexProtocol({
      req: { headers: {}, apiKeyKind: 'user' },
      res,
      protocol: 'openai.chat',
      ctx: { body: { model: 'gpt-5.4', messages: [{ role: 'user', content: 'edit' }], stream: true } },
      inbound: { stream: true },
      logBag,
      stats,
      projectRoot: root,
      routing: {},
      json: (_res, status, body) => {
        throw new Error(`Unexpected JSON ${status}: ${JSON.stringify(body)}`)
      },
      writeSSEHeaders: () => {
        res.headersSent = true
      },
      ops: {
        writeCodexKernelConfig() {},
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async ({ onEvent }) => {
          for (const event of [
            {
              type: 'response.output_item.added',
              output_index: 0,
              item: { type: 'function_call', call_id: 'call_a', id: 'fc_a', name: 'edit', arguments: '' },
            },
            { type: 'response.function_call_arguments.delta', output_index: 0, delta: '{"path":' },
            { type: 'response.function_call_arguments.done', output_index: 0, arguments: '{"other":true}' },
            { type: 'response.completed', response: { usage: { input_tokens: 20, output_tokens: 3 } } },
          ])
            await onEvent(`data: ${JSON.stringify(event)}`)
          return { ok: true, status: 200, usage: { input_tokens: 20, output_tokens: 3 }, terminalState: 'verified' }
        },
      },
    })
    assert.match(wire, /"code":"tool_arguments_mismatch"/)
    assert.doesNotMatch(wire, /"finish_reason":"tool_calls"/)
    assert.equal(stats.errors, 1)
    assert.equal(logBag.error_code, 'tool_arguments_mismatch')
    assert.equal(logBag.upstream_status, 502)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('codex rebuild stand-in hop seeds missing sticky ledger and reuses outbound session across turns', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-standin-seed-'))
  const sticky = new StickyRouter({ dataDir: path.join(root, 'data'), config: { sticky: { enabled: true } } })
  t.after(() => {
    sticky.db?.close?.()
    fs.rmSync(root, { recursive: true, force: true })
  })
  writeGptVm(root, 'vm-gpt-b')
  const inbound = 'sess-standin-seed'
  let leaseSeq = 0
  const runtime = {
    acquireNode: async () => ({
      lease_id: `lease-${++leaseSeq}`,
      selected_node: { node_id: 'vm-gpt-b', node_key: 'codex_vm:vm-gpt-b' },
      stood_in: true,
    }),
    commitLease: async () => ({ ok: true }),
    releaseLease: async () => ({ ok: true }),
  }
  const runTurn = async (text) => {
    const envelopes = []
    const res = emptyCodexRes()
    await rawHandleCodexProtocol({
      req: { headers: { 'x-session-id': inbound }, apiKeyKind: 'user' },
      res,
      protocol: 'openai.responses',
      ctx: { body: { model: 'gpt-5.4', input: text, stream: false } },
      inbound: { stream: false },
      logBag: {},
      stats: { errors: 0, requests: 0, by_route: {} },
      json: (_res, status, payload) => {
        res.statusCode = status
        return payload
      },
      writeSSEHeaders() {
        res.headersSent = true
      },
      routing: {},
      projectRoot: root,
      stickyRouter: sticky,
      schedulerRuntime: runtime,
      ops: {
        writeCodexKernelConfig() {},
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async ({ envelope }) => {
          envelopes.push(envelope)
          return { ok: true, status: 200, terminalState: 'verified', body: { id: 'resp_ok' } }
        },
      },
    })
    return envelopes[0]
  }
  const turn1 = await runTurn('turn 1 spilled on initial turn')
  await new Promise((resolve) => setTimeout(resolve, 5))
  const turn2 = await runTurn('turn 2 sticky hit with stood_in=true')
  assert.ok(turn1.session.session_id)
  assert.equal(turn2.session.session_id, turn1.session.session_id)
  assert.equal(turn2.body.prompt_cache_key, turn1.session.session_id)
})

test('codex rebuild stand-in hop replaces expired sticky row instead of resurrecting dead session or reminting', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-standin-expired-'))
  const sticky = new StickyRouter({ dataDir: path.join(root, 'data'), config: { sticky: { enabled: true } } })
  t.after(() => {
    sticky.db?.close?.()
    fs.rmSync(root, { recursive: true, force: true })
  })
  writeGptVm(root, 'vm-gpt-b')
  const inbound = 'sess-standin-expired'
  const stickyKey = `p:openai:${inbound}`
  const expiredSessionId = '00000000-0000-4000-8000-deadbeef0001'
  const past = Date.now() - 10_000
  sticky.repo.upsert(stickyKey, {
    account_id: 'vm-gpt-b',
    vm_id: 'vm-gpt-b',
    session_id: expiredSessionId,
    device_id: null,
    bound_at: past - 86_400_000,
    expires_at: past,
    hits: 5,
    generation: 1,
    slot_index: null,
  })
  sticky.reload()
  assert.equal(sticky.resolve(stickyKey), null)

  let leaseSeq = 0
  const runtime = {
    acquireNode: async () => ({
      lease_id: `lease-${++leaseSeq}`,
      selected_node: { node_id: 'vm-gpt-b', node_key: 'codex_vm:vm-gpt-b' },
      stood_in: true,
    }),
    commitLease: async () => ({ ok: true }),
    releaseLease: async () => ({ ok: true }),
  }
  const runTurn = async (text) => {
    const envelopes = []
    const res = emptyCodexRes()
    await rawHandleCodexProtocol({
      req: { headers: { 'x-session-id': inbound }, apiKeyKind: 'user' },
      res,
      protocol: 'openai.responses',
      ctx: { body: { model: 'gpt-5.4', input: text, stream: false } },
      inbound: { stream: false },
      logBag: {},
      stats: { errors: 0, requests: 0, by_route: {} },
      json: (_res, status, payload) => {
        res.statusCode = status
        return payload
      },
      writeSSEHeaders() {
        res.headersSent = true
      },
      routing: {},
      projectRoot: root,
      stickyRouter: sticky,
      schedulerRuntime: runtime,
      ops: {
        writeCodexKernelConfig() {},
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async ({ envelope }) => {
          envelopes.push(envelope)
          return { ok: true, status: 200, terminalState: 'verified', body: { id: 'resp_ok' } }
        },
      },
    })
    return envelopes[0]
  }
  const recovered1 = await runTurn('turn 1 after 24h sticky expiry')
  await new Promise((resolve) => setTimeout(resolve, 5))
  const recovered2 = await runTurn('turn 2 keeps recovered session')
  assert.notEqual(recovered1.session.session_id, expiredSessionId)
  assert.equal(recovered2.session.session_id, recovered1.session.session_id)
  assert.equal(sticky.resolve(stickyKey), null)
})

test('codex rebuild stand-in hop keeps distinct deterministic stand-in and home sessions without writing legacy sticky', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-standin-renew-'))
  const sticky = new StickyRouter({ dataDir: path.join(root, 'data'), config: { sticky: { enabled: true } } })
  t.after(() => {
    sticky.db?.close?.()
    fs.rmSync(root, { recursive: true, force: true })
  })
  writeGptVm(root, 'vm-gpt-a')
  writeGptVm(root, 'vm-gpt-b')
  const inbound = 'sess-standin-renew'
  const stickyKey = `p:openai:${inbound}`
  let leaseSeq = 0
  let nextPick = { vmId: 'vm-gpt-a', stoodIn: false }
  const runtime = {
    acquireNode: async () => ({
      lease_id: `lease-${++leaseSeq}`,
      selected_node: { node_id: nextPick.vmId, node_key: `codex_vm:${nextPick.vmId}` },
      stood_in: nextPick.stoodIn,
    }),
    commitLease: async () => ({ ok: true }),
    releaseLease: async () => ({ ok: true }),
  }
  const runTurn = async (text) => {
    const envelopes = []
    const res = emptyCodexRes()
    await rawHandleCodexProtocol({
      req: { headers: { 'x-session-id': inbound }, apiKeyKind: 'user' },
      res,
      protocol: 'openai.responses',
      ctx: { body: { model: 'gpt-5.4', input: text, stream: false } },
      inbound: { stream: false },
      logBag: {},
      stats: { errors: 0, requests: 0, by_route: {} },
      json: (_res, status, payload) => {
        res.statusCode = status
        return payload
      },
      writeSSEHeaders() {
        res.headersSent = true
      },
      routing: {},
      projectRoot: root,
      stickyRouter: sticky,
      schedulerRuntime: runtime,
      ops: {
        writeCodexKernelConfig() {},
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async ({ envelope }) => {
          envelopes.push(envelope)
          return { ok: true, status: 200, terminalState: 'verified', body: { id: 'resp_ok' } }
        },
      },
    })
    return envelopes[0]
  }

  const home1 = await runTurn('turn 1 home')
  nextPick = { vmId: 'vm-gpt-b', stoodIn: true }
  const borrow1 = await runTurn('turn 2 immediate stand-in')
  const borrow2 = await runTurn('turn 3 repeated stand-in reuses session')
  assert.notEqual(borrow1.session.session_id, home1.session.session_id)
  assert.equal(borrow2.session.session_id, borrow1.session.session_id)

  nextPick = { vmId: 'vm-gpt-a', stoodIn: false }
  const home2 = await runTurn('turn 4 back home')
  assert.equal(home2.session.session_id, home1.session.session_id)
  assert.equal(sticky.repo.get(stickyKey) ?? null, null)
})

test('codex rebuild stand-in seed updates deterministic outbound session after mid-request failover without writing legacy sticky', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-standin-failover-'))
  const sticky = new StickyRouter({ dataDir: path.join(root, 'data'), config: { sticky: { enabled: true } } })
  t.after(() => {
    sticky.db?.close?.()
    fs.rmSync(root, { recursive: true, force: true })
  })
  writeGptVm(root, 'vm-gpt-b')
  writeGptVm(root, 'vm-gpt-c')
  const inbound = 'sess-standin-failover'
  const stickyKey = `p:openai:${inbound}`
  let leaseSeq = 0
  let currentVm = 'vm-gpt-b'
  const runtime = {
    acquireNode: async () => ({
      lease_id: `lease-${++leaseSeq}`,
      selected_node: { node_id: currentVm, node_key: `codex_vm:${currentVm}` },
      stood_in: true,
    }),
    switchNode: async () => {
      currentVm = 'vm-gpt-c'
      return {
        lease_id: `lease-${++leaseSeq}`,
        selected_node: { node_id: 'vm-gpt-c', node_key: 'codex_vm:vm-gpt-c' },
        stood_in: true,
      }
    },
    commitLease: async () => ({ ok: true }),
    releaseLease: async () => ({ ok: true }),
  }
  const envelopes = []
  const runTurn = async (text) => {
    const res = emptyCodexRes()
    await rawHandleCodexProtocol({
      req: { headers: { 'x-session-id': inbound }, apiKeyKind: 'user' },
      res,
      protocol: 'openai.responses',
      ctx: { body: { model: 'gpt-5.4', input: text, stream: false } },
      inbound: { stream: false },
      logBag: {},
      stats: { errors: 0, requests: 0, by_route: {} },
      json: (_res, status, payload) => {
        res.statusCode = status
        return payload
      },
      writeSSEHeaders() {
        res.headersSent = true
      },
      routing: {},
      projectRoot: root,
      stickyRouter: sticky,
      schedulerRuntime: runtime,
      ops: {
        writeCodexKernelConfig() {},
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async ({ exec, envelope }) => {
          envelopes.push(envelope)
          if (exec.vmId === 'vm-gpt-b') {
            return {
              ok: false,
              status: 429,
              committed: false,
              body: { error: { type: 'api_error', code: 'usage_limit_reached', message: '5h' } },
            }
          }
          return { ok: true, status: 200, terminalState: 'verified', body: { id: 'resp_ok' } }
        },
      },
    })
  }
  await runTurn('turn 1 with failover')
  await runTurn('turn 2 routed to new slot')
  assert.equal(envelopes.length, 3)
  assert.notEqual(envelopes[0].session.session_id, envelopes[1].session.session_id)
  assert.equal(envelopes[2].session.session_id, envelopes[1].session.session_id)
  assert.equal(sticky.resolve(stickyKey), null)
})

test('main codex inference parks explicit revocation and organization_disabled with telemetry, and rewrites 503->429 unless diagnostic', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-main-err-'))
  const telemetry = []
  try {
    for (const [vmId, status, errorBody, expectedReason] of [
      ['vm-403', 403, { code: 'token_revoked', message: 'Token has been revoked' }, 'oauth_revoked'],
      ['vm-ig', 401, { code: 'invalid_grant', message: 'Token has been revoked' }, 'oauth_revoked'],
      ['vm-org', 403, { code: 'account_deactivated', message: 'account_deactivated' }, 'organization_disabled'],
    ]) {
      writeGptVm(root, vmId)
      const baseRt = mockCodexRuntimeFor(root)
      const rt = {
        ...baseRt,
        enqueueTelemetry: (items) => telemetry.push(...items),
      }
      const resHeaders = {}
      const out = await rawHandleCodexProtocol({
        req: { headers: {}, apiKeyKind: 'user' },
        res: {
          headersSent: false,
          writableEnded: false,
          setHeader: (k, v) => (resHeaders[k] = v),
          write() {},
          end() {},
        },
        protocol: 'openai.responses',
        ctx: { body: { model: 'gpt-5.4', input: 'hi' } },
        inbound: { stream: false },
        logBag: {},
        stats: { errors: 0, requests: 0, by_route: {} },
        projectRoot: root,
        routing: {},
        json: (_r, s, b) => ({ status: s, body: b }),
        writeSSEHeaders() {},
        schedulerRuntime: rt,
        ops: {
          writeCodexKernelConfig() {},
          ensureCodexKernel: async () => ({ ok: true }),
          streamCodexKernel: async () => ({ ok: false, status, body: { error: errorBody } }),
        },
      })
      assert.equal(out.status, status)
      const vm = getVm(root, vmId)
      assert.equal(vm.unschedulable?.reason, expectedReason)
      assert.ok(
        telemetry.some(
          (t) =>
            t.node_key === `codex_vm:${vmId}` && t.schedulable === false && t.unschedulable_reason === expectedReason,
        ),
        expectedReason,
      )
    }

    // 503 rewrite for client vs pass-through for panelDiagnostics
    writeGptVm(root, 'vm-503')
    const clientHdrs = {}
    const out503Client = await handleCodexProtocol({
      req: { headers: {}, apiKeyKind: 'user' },
      res: {
        headersSent: false,
        writableEnded: false,
        setHeader: (k, v) => (clientHdrs[k] = v),
        write() {},
        end() {},
      },
      protocol: 'openai.responses',
      ctx: { body: { model: 'gpt-5.4', input: 'hi' } },
      inbound: { stream: false },
      logBag: {},
      stats: { errors: 0, requests: 0, by_route: {} },
      projectRoot: root,
      routing: {},
      json: (_r, s, b) => ({ status: s, body: b }),
      writeSSEHeaders() {},
      ops: {
        writeCodexKernelConfig() {},
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async () => ({
          ok: false,
          status: 503,
          body: { error: { code: 'codex_kernel_unavailable', message: 'busy' } },
        }),
      },
    })
    assert.equal(out503Client.status, 429)
    assert.ok(Number(clientHdrs['retry-after']) >= 1)

    const out503Diag = await handleCodexProtocol({
      req: { headers: { 'x-kin-vm': 'vm-503' }, apiKeyKind: 'master' },
      res: { headersSent: false, writableEnded: false, setHeader() {}, write() {}, end() {} },
      protocol: 'openai.responses',
      ctx: { body: { model: 'gpt-5.4', input: 'hi' } },
      inbound: { stream: false },
      logBag: {},
      stats: { errors: 0, requests: 0, by_route: {} },
      projectRoot: root,
      routing: {},
      json: (_r, s, b) => ({ status: s, body: b }),
      writeSSEHeaders() {},
      ops: {
        writeCodexKernelConfig() {},
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async () => ({
          ok: false,
          status: 503,
          body: { error: { code: 'codex_kernel_unavailable', message: 'busy' } },
        }),
      },
    })
    assert.equal(out503Diag.status, 503)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('handleCodexProtocol logs real email account_id, derives usage_account_id fallback, emits live phases, and records attempt errors on failover', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-live-phase-'))
  try {
    writeGptVm(root, 'vm-c1', { email: 'one@openai.test' })
    writeGptVm(root, 'vm-c2', { email: 'two@openai.test' })
    // Remove chatgpt_account_id on vm-c2 so deriveCredentialKey fallback is exercised.
    const vm2Path = path.join(root, 'vms', 'vm-c2.json')
    const vm2 = JSON.parse(fs.readFileSync(vm2Path, 'utf8'))
    vm2.email = 'two@openai.test'
    vm2.codex = { ...(vm2.codex || {}), email: 'two@openai.test', chatgpt_account_id: '' }
    fs.writeFileSync(vm2Path, JSON.stringify(vm2))
    const cred2Path = path.join(root, 'vms', 'vm-c2', 'codex-credentials.json')
    if (fs.existsSync(cred2Path)) {
      const cred2 = JSON.parse(fs.readFileSync(cred2Path, 'utf8'))
      if (Array.isArray(cred2.accounts) && cred2.accounts[0]) {
        cred2.accounts[0].chatgpt_account_id = ''
        cred2.accounts[0].email = 'two@openai.test'
      }
      fs.writeFileSync(cred2Path, JSON.stringify(cred2))
    }

    const phases = []
    const attemptErrors = []
    const runtime = {
      acquireNode: async () => ({
        lease_id: 'l-1',
        selected_node: { node_id: 'vm-c1', node_key: 'codex_vm:vm-c1' },
      }),
      switchNode: async () => ({
        lease_id: 'l-2',
        selected_node: { node_id: 'vm-c2', node_key: 'codex_vm:vm-c2' },
      }),
      commitLease: async () => ({ ok: true }),
      releaseLease: async () => ({ ok: true }),
    }
    const logBag = {}
    const res = {
      _kinRequestId: 'req-codex-live-1',
      headersSent: false,
      writableEnded: false,
      setHeader() {},
      write() {},
      end() {},
    }
    let hop = 0
    await rawHandleCodexProtocol({
      req: { headers: {}, apiKeyKind: 'user' },
      res,
      protocol: 'openai.responses',
      ctx: { body: { model: 'gpt-5.4', input: 'hello', stream: true } },
      inbound: { stream: true },
      logBag,
      stats: { errors: 0, requests: 0, by_route: {} },
      json: (_r, s, b) => ({ status: s, body: b }),
      writeSSEHeaders() {
        res.headersSent = true
      },
      routing: {},
      projectRoot: root,
      schedulerRuntime: runtime,
      requestLog: {
        updatePhase(reqId, patch) {
          phases.push({ reqId, ...patch })
        },
      },
      slotRegistry: {
        resolveSlotIdentity(id) {
          if (id === 'vm-c1') return { slot_code: 'vm-c-01', email: 'one@openai.test' }
          if (id === 'vm-c2') return { slot_code: 'vm-c-02', email: 'two@openai.test' }
          return null
        },
      },
      lifecycleTracker: {
        recordAttemptError(ev) {
          attemptErrors.push(ev)
        },
      },
      ops: {
        writeCodexKernelConfig() {},
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async ({ onEvent }) => {
          hop += 1
          if (hop === 1) {
            return { ok: false, status: 429, body: { error: { code: 'rate_limit_exceeded', message: 'busy' } } }
          }
          await onEvent('data: {"type":"response.output_text.delta","delta":"hi"}\n\n')
          return { ok: true, status: 200, terminalState: 'verified', body: { id: 'resp_2', status: 'completed' } }
        },
      },
    })

    assert.equal(logBag.vm_id, 'vm-c2')
    assert.equal(logBag.account_id, 'two@openai.test')
    assert.equal(logBag.final_account_id, 'two@openai.test')
    assert.equal(logBag.usage_account_id, 'openai:email:two@openai.test')
    assert.ok(phases.some((p) => p.phase === 'upstream' && p.vm_id === 'vm-c1' && p.active_provider === 'vm-c-01'))
    assert.ok(phases.some((p) => p.phase === 'retrying' && p.vm_id === 'vm-c2' && p.active_provider === 'vm-c-02'))
    assert.ok(phases.some((p) => p.phase === 'streaming' && p.vm_id === 'vm-c2' && Number.isFinite(p.ttft_ms)))
    assert.deepEqual(attemptErrors, [{ slotId: 'vm-c1', provider: 'openai', statusCode: 429 }])
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('handleCodexProtocol keeps FIFO session gating and _responsesWsChainSessionId on _responsesWsReplay turns', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-ws-replay-gate-'))
  try {
    writeGptVm(root, 'vm-gpt-a')
    const acquireCalls = []
    const runtime = {
      acquireNode: async (params) => {
        acquireCalls.push(params)
        return {
          lease_id: 'lease-ws-1',
          selected_node: { node_id: 'vm-gpt-a', node_key: 'codex_vm:vm-gpt-a' },
        }
      },
      commitLease: async () => ({ ok: true }),
      releaseLease: async () => ({ ok: true }),
    }
    const res = emptyCodexRes()
    await rawHandleCodexProtocol({
      req: {
        headers: {},
        apiKeyKind: 'user',
        _responsesWsReplay: { previous_response_id: 'resp_prev_1' },
        _responsesWsChainSessionId: 'ws-chain-99',
      },
      res,
      protocol: 'openai.responses',
      ctx: { body: { model: 'gpt-5.4', input: 'hi', stream: false } },
      inbound: { stream: false },
      logBag: {},
      stats: { errors: 0, requests: 0, by_route: {} },
      json: (_res, status, payload) => {
        res.statusCode = status
        return payload
      },
      writeSSEHeaders() {
        res.headersSent = true
      },
      routing: { codex: { skip_session_gate: true } },
      projectRoot: root,
      schedulerRuntime: runtime,
      ops: {
        writeCodexKernelConfig() {},
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async () => ({ ok: true, status: 200, terminalState: 'verified', body: { id: 'resp_2' } }),
      },
    })
    assert.equal(acquireCalls.length, 1)
    assert.equal(acquireCalls[0].sessionId, 'ws-chain-99')
    assert.equal(acquireCalls[0].sessionIdSource, 'explicit')
    assert.equal(acquireCalls[0].isEphemeralProbe, false)
    assert.equal(acquireCalls[0].skipSessionGate, undefined)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})
