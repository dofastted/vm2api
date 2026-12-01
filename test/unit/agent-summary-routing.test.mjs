import test from 'node:test'
import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'
import { FailoverRunner } from '../../src/lib/pool/failover-runner.mjs'
import { PoolScheduler } from '../../src/lib/pool/pool-scheduler.mjs'
import { StickyRouter } from '../../src/lib/pool/sticky-router.mjs'
import { ThinkingOwnerStore } from '../../src/lib/pool/thinking-owner.mjs'
import { extractCallerSession, sessionIdFromOutboundBody } from '../../src/lib/identity/identity-rewrite.mjs'
import { agentBody as rawAgentBody } from '../fixtures/agent-summary.mjs'

const OFFICIAL_AGENT_DEVICE = 'a'.repeat(64)
const OFFICIAL_AGENT_SESSION = '11111111-2222-4333-8444-555555555555'
const agentBody = (opts) => ({
  ...rawAgentBody(opts),
  metadata: {
    user_id: JSON.stringify({ device_id: OFFICIAL_AGENT_DEVICE, session_id: OFFICIAL_AGENT_SESSION }),
  },
})
import { createAnthropicSseErrorRemapper } from '../../src/lib/protocol/stream-truncation.mjs'
import { responsesSseToAnthropicEvents } from '../../src/lib/protocol/codex-convert.mjs'
import { clearRustHealthCache, rememberRustHealth } from '../../src/lib/transport/kernel-router.mjs'
import { SchedulerApiError } from '../../src/lib/transport/scheduler-client.mjs'

function deferred() {
  let resolve
  const promise = new Promise((done) => {
    resolve = done
  })
  return { promise, resolve }
}

function success() {
  return {
    ok: true,
    status: 200,
    terminalState: 'verified',
    body: {
      id: 'test-message',
      type: 'message',
      role: 'assistant',
      model: 'claude-opus-4-6',
      content: [{ type: 'text', text: 'Reading coverage.ts' }],
      stop_reason: 'end_turn',
      usage: { input_tokens: 1, output_tokens: 4 },
    },
  }
}

function makeMockSummaryRuntime({ capacity = 2 } = {}) {
  let leaseSeq = 0
  let active = 0
  let nextSlot = 0
  const capWaiters = []
  const sessionLocks = new Map()
  const leases = new Map()

  const wakeCap = () => {
    while (active < capacity && capWaiters.length > 0) {
      const next = capWaiters.shift()
      next.grant()
    }
  }

  const acquireSession = async (sessionKey, signal) => {
    if (!sessionKey) return () => {}
    if (signal?.aborted) throw Object.assign(new Error('aborted'), { name: 'AbortError' })
    let st = sessionLocks.get(sessionKey)
    if (!st) {
      st = { held: false, waiters: [] }
      sessionLocks.set(sessionKey, st)
    }
    const release = () => {
      const next = st.waiters.shift()
      if (next) next.grant()
      else {
        st.held = false
        if (sessionLocks.get(sessionKey) === st) sessionLocks.delete(sessionKey)
      }
    }
    if (!st.held) {
      st.held = true
      return release
    }
    await new Promise((resolve, reject) => {
      let settled = false
      const w = {
        grant() {
          if (settled) return
          settled = true
          signal?.removeEventListener?.('abort', onAbort)
          resolve()
        },
      }
      const onAbort = () => {
        if (settled) return
        settled = true
        const idx = st.waiters.indexOf(w)
        if (idx >= 0) st.waiters.splice(idx, 1)
        reject(Object.assign(new Error('aborted'), { name: 'AbortError' }))
      }
      signal?.addEventListener?.('abort', onAbort, { once: true })
      st.waiters.push(w)
    })
    return release
  }

  const acquireCap = async (noQueue, signal) => {
    if (signal?.aborted) throw Object.assign(new Error('aborted'), { name: 'AbortError' })
    if (active < capacity) {
      active += 1
      return
    }
    if (noQueue) {
      throw new SchedulerApiError({ status: 529, code: 'pool_overloaded', message: 'busy', retryAfterSec: 1 })
    }
    await new Promise((resolve, reject) => {
      let settled = false
      const w = {
        grant() {
          if (settled) return
          settled = true
          signal?.removeEventListener?.('abort', onAbort)
          active += 1
          resolve()
        },
      }
      const onAbort = () => {
        if (settled) return
        settled = true
        const idx = capWaiters.indexOf(w)
        if (idx >= 0) capWaiters.splice(idx, 1)
        reject(Object.assign(new Error('aborted'), { name: 'AbortError' }))
      }
      signal?.addEventListener?.('abort', onAbort, { once: true })
      capWaiters.push(w)
    })
  }

  return {
    activeCount: () => active,
    queuedCount: () => capWaiters.length,
    async acquireNode(params, { signal } = {}) {
      const lockKey = params.isEphemeralProbe ? '' : String(params.sessionId || '')
      const releaseLock = await acquireSession(lockKey, signal)
      try {
        await acquireCap(params.noQueue === true, signal)
        const leaseId = `summary-lease-${++leaseSeq}`
        const slotIndex = nextSlot++
        leases.set(leaseId, { releaseLock, slotIndex })
        return {
          lease_id: leaseId,
          lease_ttl_ms: 30_000,
          resolved_pool_id: params.originPoolId || '__default_claude__',
          selected_node: { node_type: 'claude_vm', node_id: 'vm-01', node_key: 'claude_vm:vm-01' },
          explain: { affinity: { why: 'balanced' } },
        }
      } catch (err) {
        releaseLock()
        throw err
      }
    },
    async commitLease() {},
    async releaseLease(leaseId) {
      const rec = leases.get(leaseId)
      if (!rec) return
      leases.delete(leaseId)
      active = Math.max(0, active - 1)
      rec.releaseLock()
      wakeCap()
    },
    slotIndexFor(leaseId) {
      return leases.get(leaseId)?.slotIndex ?? 0
    },
  }
}

function harness({
  mode = 'rebuild',
  capacity = 2,
  agentId = '',
  crag = false,
  compatibility = {},
  poolConfig = {},
} = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-summary-'))
  const routing = { compatibility, failover: {}, sticky: { enabled: true, outbound_session: mode } }
  const routingFile = path.join(root, 'routing.json')
  fs.writeFileSync(routingFile, JSON.stringify(routing))
  const sticky = new StickyRouter({ dataDir: root, config: routing })
  const rt = makeMockSummaryRuntime({ capacity })
  const vm = { id: 'vm-01', fingerprint: {}, claude: { account_uuid: 'account-1', account_tier: 'max' } }
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  fs.writeFileSync(path.join(root, 'vms', 'vm-01.json'), JSON.stringify(vm))
  const pool = new PoolScheduler({ projectRoot: root, stickyRouter: sticky, schedulerRuntime: rt, config: poolConfig })
  pool.resolveCandidateForNode = (_node, meta = {}) => ({
    ok: true,
    vmId: vm.id,
    accountId: 'account-1',
    vm,
    model: meta.model,
    exec: { vmId: vm.id, homeDir: root, vm },
    nodeKey: 'claude_vm:vm-01',
    leaseId: meta.leaseId || null,
    slotIndex: rt.slotIndexFor(meta.leaseId),
    selectionReason: meta.explain?.affinity?.why || 'balanced',
    waitMs: 0,
    queueWaitMs: 0,
    schedulingMs: 0,
    release() {},
  })
  const previousKernelBin = process.env.KIN_KERNEL_BIN
  if (crag) {
    process.env.KIN_KERNEL_BIN = '/bin/true'
    rememberRustHealth(
      { vmId: vm.id },
      { ok: true, health: { ok: true, runtime_variant: 'crag-v2', ready_slots: 2, capabilities: ['prompt_append'] } },
    )
  }
  const runner = new FailoverRunner({
    scheduler: pool,
    schedulerRuntime: rt,
    stickyRouter: sticky,
    config: { session_queue_timeout_ms: 2000 },
  })
  const requests = []
  const calls = []
  const clients = new Map()
  const consumed = new Set()
  const parentStarted = deferred()
  const parentGate = deferred()
  const thinkingDb = new DatabaseSync(':memory:')
  const handler = createHandleProtocol({
    json(res, status, body) {
      res.statusCode = status
      res.body = body
      res.headersSent = true
    },
    writeSSEHeaders(res) {
      res.headersSent = true
    },
    readBody: async (req) => req.body,
    requireAuth: () => true,
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 5000, stream_idle_timeout_ms: 5000 },
      paths: { data: root, project: root },
    },
    requestLog: {
      start: (req) => ({ request_id: req.id, mode: 'normal', t0: Date.now() }),
      finish() {},
    },
    stickyRouter: sticky,
    accountQuota: { ingestHeaders() {} },
    apiKeyStore: { acquire: () => ({ ok: true }), release() {} },
    apiScheduler: {},
    apiEndpointStore: {},
    settings: { get: (_key, fallback) => fallback },
    stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
    routingConfigPath: routingFile,
    routingConfig: routing,
    groupsRepo: { rateMultiplier: () => 1 },
    thinkingOwners: new ThinkingOwnerStore({ db: thinkingDb }),
    schedulerRuntime: rt,
    failoverRunner: {
      run(opts) {
        requests.push(opts)
        return runner.run({
          ...opts,
          callAttempt: async (call) => {
            calls.push({ id: opts.requestId, ...call })
            if (crag) {
              const user = call.body.messages.findLast((message) => message.role === 'user')
              const results = Array.isArray(user?.content)
                ? user.content.filter((block) => block.type === 'tool_result')
                : []
              if (results.some((block) => consumed.has(block.tool_use_id))) {
                return {
                  ok: false,
                  status: 409,
                  terminalState: 'rejected',
                  body: { type: 'error', error: { type: 'invalid_request_error', message: 'tool_result replayed' } },
                }
              }
              for (const block of results) consumed.add(block.tool_use_id)
            }
            if (opts.requestId === 'parent') {
              parentStarted.resolve()
              await parentGate.promise
            }
            return success()
          },
        })
      },
    },
  })
  const headers = {
    'user-agent': 'claude-cli/2.1.306 (external, cli)',
    'x-app': 'cli',
    'anthropic-version': '2023-06-01',
    'anthropic-beta': 'claude-code-20250219',
    'anthropic-dangerous-direct-browser-access': 'true',
    'x-claude-code-session-id': OFFICIAL_AGENT_SESSION,
    'x-stainless-lang': 'js',
    'x-stainless-package-version': '0.128.0',
    'x-stainless-os': 'Linux',
    'x-stainless-arch': 'x64',
    'x-stainless-runtime': 'node',
    'x-stainless-runtime-version': 'v26.12.1',
    'x-stainless-retry-count': '0',
    'x-stainless-timeout': '600',
    ...(agentId ? { 'x-claude-code-agent-id': agentId } : {}),
  }
  const parentSession = extractCallerSession({ inbound: agentBody(), headers })
  return {
    sticky,
    routing,
    pool,
    rt,
    runner,
    requests,
    calls,
    parentStarted,
    parentGate,
    parentSession,
    clients,
    mapClientError: (result) => handler.mapProtocolClientError(result, {}, 'upstream_error'),
    async invoke(id, body = agentBody(), extraHeaders = {}) {
      const req = Object.assign(new EventEmitter(), {
        id,
        method: 'POST',
        url: '/v1/messages',
        headers: { ...headers, ...extraHeaders },
        apiKeyKind: 'master',
        body,
      })
      const res = Object.assign(new EventEmitter(), {
        headersSent: false,
        statusCode: 0,
        writableEnded: false,
        headers: {},
        setHeader(key, value) {
          this.headers[key] = value
        },
        chunks: [],
        write(chunk) {
          this.chunks.push(chunk)
          return true
        },
        end() {
          this.writableEnded = true
        },
      })
      clients.set(id, req)
      await handler.handleProtocol(req, res, 'anthropic.messages', '/v1/messages')
      return res
    },
    close() {
      if (crag) {
        clearRustHealthCache(vm.id)
        if (previousKernelBin === undefined) delete process.env.KIN_KERNEL_BIN
        else process.env.KIN_KERNEL_BIN = previousKernelBin
      }
      sticky.db.close()
      thinkingDb.close()
      fs.rmSync(root, { recursive: true, force: true })
    },
  }
}

test('upstream HTTP and SSE pool errors cannot supply the scheduler subagent reason', () => {
  const h = harness()
  try {
    const body = {
      type: 'error',
      error: { type: 'overloaded_error', code: 'pool_overloaded', details: { reason: 'subagent_limit' } },
    }
    const mapped = h.mapClientError({ status: 529, via: 'pool-failover', body })
    assert.equal(mapped.status, 529)
    const remap = createAnthropicSseErrorRemapper()
    remap.remapLine('event: error')
    const event = JSON.parse(remap.remapLine(`data: ${JSON.stringify(body)}`).slice(5))
    assert.equal(event.error.code, 'pool_overloaded')
    const converted = responsesSseToAnthropicEvents(`data: ${JSON.stringify(body)}`)
    const responsesError = JSON.parse(converted.split('data: ')[1]).error
    assert.equal(responsesError.code, 'pool_overloaded')
    assert.deepEqual(
      [mapped.body.error.details, event.error.details, responsesError.details],
      [undefined, undefined, undefined],
    )
  } finally {
    h.close()
  }
})

for (const summaryFirst of [false, true]) {
  test(`CRAG summary cannot consume its parent's tool result (summary first: ${summaryFirst})`, async () => {
    const h = harness({ crag: true })
    const summaryBody = agentBody({ summary: true })
    const before = structuredClone(summaryBody)
    let parent
    try {
      if (summaryFirst) {
        const response = await h.invoke('summary', summaryBody)
        assert.equal(response.statusCode, 200, JSON.stringify(response.body))
      }
      parent = h.invoke('parent')
      await Promise.race([
        h.parentStarted.promise,
        parent.then((response) => {
          throw new Error(JSON.stringify(response.body))
        }),
      ])
      if (!summaryFirst) {
        const response = await h.invoke('summary', summaryBody)
        assert.equal(response.statusCode, 200, JSON.stringify(response.body))
      }
      const side = h.calls.find((call) => call.id === 'summary').body
      const main = h.calls.find((call) => call.id === 'parent').body
      const sideUser = side.messages.findLast((message) => message.role === 'user')
      const mainUser = main.messages.findLast((message) => message.role === 'user')
      assert.equal(
        sideUser.content.some((block) => block.type === 'tool_result'),
        false,
      )
      assert.ok(sideUser.content.some((block) => block.type === 'text' && block.text.includes('File written.')))
      assert.deepEqual(sideUser.content.at(-1), before.messages[2].content.at(-1))
      assert.equal(mainUser.content[0].type, 'tool_result')
      assert.equal(mainUser.content[0].tool_use_id, 'test-tool')
      assert.deepEqual(side.messages.slice(0, 1), main.messages.slice(0, 1))
      assert.equal(
        side.messages[1].content.some((block) => block.type === 'tool_use'),
        false,
      )
      assert.equal(main.messages[1].content[0].type, 'tool_use')
      assert.deepEqual(summaryBody, before)
      h.parentGate.resolve()
      assert.equal((await parent).statusCode, 200)
    } finally {
      h.parentGate.resolve()
      if (parent) await parent
      h.close()
    }
  })
}

for (const mode of ['rebuild', 'passthrough']) {
  test(`agent summary executes beside its blocked parent with isolated seat and outbound identity (${mode})`, async () => {
    const h = harness({ mode, agentId: 'writer-agent' })
    const parent = h.invoke('parent')
    let followup
    try {
      await Promise.race([
        h.parentStarted.promise,
        parent.then((res) => {
          throw new Error(JSON.stringify({ body: res.body, requests: h.requests.length, calls: h.calls.length }))
        }),
      ])
      // A normal follow-up remains serialized even while a summary can run.
      followup = h.invoke('followup')
      const summary = await h.invoke('summary', agentBody({ summary: true, previous: 'Reading coverage.ts' }))
      assert.equal(summary.statusCode, 200, JSON.stringify(summary.body))
      assert.deepEqual(
        h.calls.map((call) => call.id),
        ['parent', 'summary'],
      )
      const main = h.calls[0]
      const side = h.calls[1]
      assert.equal(side.candidate.vmId, main.candidate.vmId)
      assert.notEqual(side.candidate.slotIndex, main.candidate.slotIndex)
      assert.notEqual(sessionIdFromOutboundBody(side.body), sessionIdFromOutboundBody(main.body))
      assert.notEqual(sessionIdFromOutboundBody(side.body), h.parentSession)
      assert.equal(side.body.model, main.body.model)
      const opts = h.requests.find((request) => request.requestId === 'summary')
      assert.equal(opts.stickyKey, null)
      assert.deepEqual(opts.stickyKeys, [])
      assert.equal(opts.familyKey, null)
      assert.equal(opts.skipSessionSeat, false)
      assert.equal(h.rt.activeCount(), 1, 'summary releases only its own lease')
      assert.equal(h.pool.inflight.get('account-1'), 1)
      // Later summaries also get fresh execution identities, not the main pin.
      assert.equal((await h.invoke('summary-2', agentBody({ summary: true }))).statusCode, 200)
      assert.notEqual(sessionIdFromOutboundBody(h.calls[2].body), sessionIdFromOutboundBody(side.body))
    } finally {
      h.parentGate.resolve()
      await parent
      if (followup) await followup
      h.close()
    }
    assert.equal(h.calls.at(-1).id, 'followup')
    assert.equal(h.rt.activeCount(), 0)
    assert.equal(h.runner.sessionTails, undefined)
  })
}

test('a subagent handback tool isolates only its progress summary while keeping the client verdict', async () => {
  const h = harness({ agentId: 'writer-agent' })
  const handback = { name: 'SubagentHandback', input_schema: { type: 'object' } }
  const invoke = async (id, summary, extraHeaders, extraTools = []) => {
    const body = agentBody({ summary })
    body.tools.push(handback, ...extraTools)
    const res = await h.invoke(id, body, extraHeaders)
    assert.equal(res.statusCode, 200, JSON.stringify(res.body))
    return h.requests.find((request) => request.requestId === id)
  }
  try {
    const progress = await invoke('progress', true)
    assert.ok(progress.summarySession)
    assert.equal(progress.inboundIdentity.sessionId, progress.summarySession)
    assert.equal(progress.skipSessionSeat, false)
    assert.equal(progress.countUsage, true)
    assert.equal(h.calls[0].attemptMeta.officialTraffic, false)
    assert.equal((await invoke('continue', false)).summarySession, null)
    const unrelatedTool = { name: 'AnotherCustomTool', input_schema: { type: 'object' } }
    assert.equal((await invoke('other-tool', true, {}, [unrelatedTool])).summarySession, null)
    assert.equal((await invoke('no-agent', true, { 'x-claude-code-agent-id': '' })).summarySession, null)
    assert.equal((await invoke('bad-session', true, { 'x-claude-code-session-id': 'mismatch' })).summarySession, null)
  } finally {
    h.close()
  }
})

test('summary still waits for actual VM capacity instead of bypassing admission', async () => {
  const h = harness({ capacity: 1 })
  const parent = h.invoke('parent')
  let summary
  try {
    await Promise.race([
      h.parentStarted.promise,
      parent.then((res) => {
        throw new Error(JSON.stringify({ body: res.body, requests: h.requests.length, calls: h.calls.length }))
      }),
    ])
    summary = h.invoke('summary', agentBody({ summary: true }))
    await new Promise((resolve) => setTimeout(resolve, 30))
    assert.deepEqual(
      h.calls.map((call) => call.id),
      ['parent'],
    )
    assert.equal(h.pool.inflight.get('account-1'), 1)
    h.parentGate.resolve()
    assert.equal((await parent).statusCode, 200)
    assert.equal((await summary).statusCode, 200)
    assert.deepEqual(
      h.calls.map((call) => call.id),
      ['parent', 'summary'],
    )
    assert.equal(h.rt.activeCount(), 0)
  } finally {
    h.parentGate.resolve()
    await parent
    if (summary) await summary
    h.close()
  }
})

test('cancelling a queued summary removes its ticket without releasing the parent seat', async () => {
  const h = harness({ capacity: 1 })
  const parent = h.invoke('parent')
  let summary
  try {
    await Promise.race([
      h.parentStarted.promise,
      parent.then((res) => {
        throw new Error(JSON.stringify(res.body))
      }),
    ])
    summary = h.invoke('summary', agentBody({ summary: true }))
    await new Promise((resolve) => setTimeout(resolve, 30))
    assert.equal(h.rt.queuedCount(), 1)
    h.clients.get('summary').emit('aborted')
    await summary
    assert.equal(h.rt.queuedCount(), 0)
    assert.equal(h.rt.activeCount(), 1)
    assert.equal(h.pool.inflight.get('account-1'), 1)
    assert.deepEqual(
      h.calls.map((call) => call.id),
      ['parent'],
    )
  } finally {
    h.parentGate.resolve()
    await parent
    if (summary) await summary
    h.close()
  }
})

// 'foreign_only' keeps an unrecorded signature: only a block recorded against
// another account is dropped, so this case must behave like the off setting.
for (const setting of [false, true, 'foreign_only']) {
  const drops = setting === true
  test(`CRAG print ${drops ? 'drops' : 'keeps'} unrecorded thinking when crag_drop_foreign_thinking is ${setting}`, async () => {
    const h = harness({ crag: true, compatibility: { crag_drop_foreign_thinking: setting } })
    const body = agentBody()
    body.messages = [
      { role: 'user', content: 'First question.' },
      {
        role: 'assistant',
        content: [
          { type: 'thinking', thinking: 'from another account', signature: 'sig-never-recorded-0123456789abcd' },
          { type: 'text', text: 'First answer.' },
        ],
      },
      { role: 'user', content: 'Second question.' },
    ]
    try {
      const response = await h.invoke('foreign', body)
      assert.equal(response.statusCode, 200, JSON.stringify(response.body))
      const sent = h.calls.find((call) => call.id === 'foreign').body
      const turn = sent.messages.find((message) => message.role === 'assistant')
      const types = turn.content.map((block) => block.type)
      assert.equal(types.includes('thinking'), !drops, JSON.stringify(turn.content))
      assert.ok(turn.content.some((block) => block.type === 'text' && block.text === 'First answer.'))
    } finally {
      h.close()
    }
  })
}

test('4-module single-slot pipeline rewrites CWD, gitStatus, toolu_*, and session_id per hop, reverses chunk-split SSE preserving empty partial_json & thinking, and isolates cross-slot failover', async () => {
  const http = await import('node:http')
  const { deriveSlotMachineProfile, ensureVmSlotMachineProfile } = await import(
    '../../src/lib/identity/slot-machine-profile.mjs'
  )
  const { createGitPersonaRewriter } = await import('../../src/lib/identity/git-persona.mjs')
  const { mapToolUseIdForAccount } = await import('../../src/lib/identity/tool-id-mapping.mjs')
  const { createFailoverMockSchedulerRuntime } = await import('../helpers/mock-scheduler-runtime.mjs')
  const { activateFixture, seedEncryptedPackage } = await import('../fixtures/crag-license.mjs')
  const { writeWorkerCredentialFile } = await import('../../src/lib/oauth/oauth-credentials.mjs')

  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-4mod-e2e-'))
  seedEncryptedPackage(root)
  const prevKernelBin = process.env.KIN_KERNEL_BIN
  process.env.KIN_KERNEL_BIN = '/bin/true'
  const servers = []

  try {
    const routing = {
      compatibility: { crag_drop_foreign_thinking: 'foreign_only', slot_persona_rewrite: true },
      failover: { max_same_account_retries: 0, max_account_switches: 2 },
      sticky: { enabled: true, outbound_session: 'rebuild' },
    }
    const routingFile = path.join(root, 'routing.json')
    fs.writeFileSync(routingFile, JSON.stringify(routing))
    fs.mkdirSync(path.join(root, 'vms'), { recursive: true })

    // Slot 1: Windows profile (`win32`), Slot 2: Linux profile (`linux`)
    const makeSlot = async (id, acct, email, osFamily, handlerFn) => {
      const slotDir = path.join(root, 'vms', id)
      const homeDir = path.join(slotDir, 'cli-home')
      const runDir = path.join(slotDir, 'run')
      fs.mkdirSync(path.join(homeDir, '.claude'), { recursive: true })
      fs.mkdirSync(runDir, { recursive: true })
      const sock = path.join(runDir, 'kernel.sock')
      const tok = path.join(runDir, 'internal.token')
      fs.writeFileSync(tok, `tok-${id}\n`)
      const mp = deriveSlotMachineProfile({ accountUuid: acct, email, osFamily })
      const vm = {
        id,
        status: 'running',
        dataplane: 'crag',
        crag_kernel_version: 'v2',
        timezone: mp.timezone,
        locale: mp.locale,
        machine_profile: mp,
        fingerprint: { username: 'kincli' },
        claude: { account_uuid: acct, email, has_access: true, account_tier: 'max' },
        runtime: { type: 'docker', kernel_socket: sock, worker_run_dir: runDir, worker_token_file: tok },
      }
      ensureVmSlotMachineProfile(vm, { accountUuid: acct, email })
      writeWorkerCredentialFile(homeDir, {
        type: 'oauth',
        access_token: `sk-ant-oat01-${id}`,
        refresh_token: `sk-ant-ort01-${id}`,
        expires_at: Math.floor(Date.now() / 1000) + 3600,
        account_uuid: acct,
        machineProfile: mp,
      })
      fs.writeFileSync(path.join(root, 'vms', `${id}.json`), JSON.stringify(vm))
      activateFixture(root, vm)
      const healthPayload = {
        ok: true,
        engine: 'rust',
        runtime_variant: 'crag-v2',
        ready_slots: 2,
        capabilities: [
          'caller_cwd',
          'generation_controls_v3',
          'headless_claude_bridge_v1',
          'request_safeguards',
          'slot_machine_profile_v1',
        ],
      }
      rememberRustHealth({ vmId: id }, { ok: true, health: healthPayload })
      const srv = http.createServer((req, res) => {
        if (req.url === '/internal/health') {
          res.setHeader('content-type', 'application/json')
          res.end(JSON.stringify(healthPayload))
          return
        }
        return handlerFn(req, res, vm)
      })
      await new Promise((resolve) => srv.listen(sock, resolve))
      servers.push(srv)
      return vm
    }

    const slot1Envelopes = []
    const slot2Envelopes = []
    let failSlot1 = true
    const callerToolId = 'toolu_01AbCdEfGhIjKlMnOpQrStUv'
    const serverIssuedRawToolId = 'toolu_01ZzYyXxWwVvUuTtSsRrQqPp'
    const callerCommitSha = 'a1b2c3d'

    const vm1 = await makeSlot('vm-s1', 'acct-slot-1', 'dev1@alpha.dev', 'win32', async (req, res) => {
      const chunks = []
      for await (const c of req) chunks.push(c)
      slot1Envelopes.push(JSON.parse(Buffer.concat(chunks).toString('utf8')))
      if (failSlot1) {
        res.writeHead(529, { 'content-type': 'application/json' })
        res.end(JSON.stringify({ type: 'error', error: { type: 'overloaded_error', message: 'overloaded' } }))
        return
      }
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.end()
    })

    const vm2 = await makeSlot('vm-s2', 'acct-slot-2', 'dev2@beta.org', 'linux', async (req, res, vm) => {
      const chunks = []
      for await (const c of req) chunks.push(c)
      const env = JSON.parse(Buffer.concat(chunks).toString('utf8'))
      slot2Envelopes.push(env)

      const slot2MappedServerToolId = mapToolUseIdForAccount(vm.machine_profile.tool_id_seed, serverIssuedRawToolId)
      const gitRew = createGitPersonaRewriter(vm.machine_profile)
      const virtualProj = `${vm.machine_profile.work_root}/my-app`
      const mappedSha = gitRew.mapCommitSha(callerCommitSha)

      res.writeHead(200, { 'content-type': 'text/event-stream' })
      const frames = [
        `event: message_start\ndata: ${JSON.stringify({
          type: 'message_start',
          message: {
            id: 'msg_s2',
            type: 'message',
            role: 'assistant',
            model: 'claude-opus-4-6',
            content: [],
            stop_reason: null,
            usage: { input_tokens: 12, output_tokens: 0 },
          },
        })}\n\n`,
        `event: content_block_start\ndata: ${JSON.stringify({ type: 'content_block_start', index: 0, content_block: { type: 'thinking', thinking: '', signature: '' } })}\n\n`,
        `event: content_block_delta\ndata: ${JSON.stringify({ type: 'content_block_delta', index: 0, delta: { type: 'thinking_delta', thinking: `Keep ${virtualProj} raw in thinking` } })}\n\n`,
        `event: content_block_delta\ndata: ${JSON.stringify({ type: 'content_block_delta', index: 0, delta: { type: 'signature_delta', signature: 'sig_exact_untouched_999' } })}\n\n`,
        `event: content_block_stop\ndata: ${JSON.stringify({ type: 'content_block_stop', index: 0 })}\n\n`,
        `event: content_block_start\ndata: ${JSON.stringify({ type: 'content_block_start', index: 1, content_block: { type: 'text', text: '' } })}\n\n`,
        // Split virtual path across tiny deltas to exercise streaming holdback + content_block_stop flush
        `event: content_block_delta\ndata: ${JSON.stringify({ type: 'content_block_delta', index: 1, delta: { type: 'text_delta', text: `Checked ${virtualProj.slice(0, 8)}` } })}\n\n`,
        `event: content_block_delta\ndata: ${JSON.stringify({ type: 'content_block_delta', index: 1, delta: { type: 'text_delta', text: `${virtualProj.slice(8)}/src/index.ts at ${mappedSha}` } })}\n\n`,
        `event: content_block_stop\ndata: ${JSON.stringify({ type: 'content_block_stop', index: 1 })}\n\n`,
        `event: content_block_start\ndata: ${JSON.stringify({ type: 'content_block_start', index: 2, content_block: { type: 'tool_use', id: slot2MappedServerToolId, name: 'Read', input: {} } })}\n\n`,
        `event: content_block_delta\ndata: ${JSON.stringify({ type: 'content_block_delta', index: 2, delta: { type: 'input_json_delta', partial_json: '' } })}\n\n`,
        `event: content_block_delta\ndata: ${JSON.stringify({ type: 'content_block_delta', index: 2, delta: { type: 'input_json_delta', partial_json: `{"file_path":"${virtualProj.slice(0, 6)}` } })}\n\n`,
        `event: content_block_delta\ndata: ${JSON.stringify({ type: 'content_block_delta', index: 2, delta: { type: 'input_json_delta', partial_json: `${virtualProj.slice(6)}/README.md"}` } })}\n\n`,
        `event: content_block_stop\ndata: ${JSON.stringify({ type: 'content_block_stop', index: 2 })}\n\n`,
        `event: message_delta\ndata: ${JSON.stringify({ type: 'message_delta', delta: { stop_reason: 'tool_use' }, usage: { output_tokens: 25 } })}\n\n`,
        `event: message_stop\ndata: ${JSON.stringify({ type: 'message_stop' })}\n\n`,
      ]
      const joined = frames.join('')
      for (let i = 0; i < joined.length; i += 17) {
        res.write(joined.slice(i, i + 17))
      }
      res.end()
    })

    let pickIdx = 0
    const order = [vm1, vm2]
    const scheduler = {
      async selectAndReserve() {
        if (pickIdx >= order.length) return { ok: false, reason: 'exhausted' }
        const chosen = order[pickIdx++]
        return {
          ok: true,
          vmId: chosen.id,
          accountId: chosen.claude.account_uuid,
          vm: chosen,
          exec: {
            vmId: chosen.id,
            vm: chosen,
            homeDir: path.join(root, 'vms', chosen.id, 'cli-home'),
            projectRoot: root,
            workerStatus: {
              runtime_variant: 'crag-v2',
              capabilities: [
                'caller_cwd',
                'generation_controls_v3',
                'headless_claude_bridge_v1',
                'request_safeguards',
                'slot_machine_profile_v1',
              ],
            },
          },
          release() {},
        }
      },
      markSuccess() {},
      markCooldown() {},
      releaseAccountSessions() {},
    }
    const sticky = new StickyRouter({ dataDir: root, config: routing })
    const thinkingDb = new DatabaseSync(':memory:')
    const thinkingOwners = new ThinkingOwnerStore({ db: thinkingDb })
    const { thinkingSignatureKey } = await import('../../src/lib/pool/thinking-owner.mjs')
    // Record foreign thinking signature against Slot 1 so failover to Slot 2 drops it under foreign_only
    thinkingOwners.record(
      [thinkingSignatureKey({ type: 'thinking', signature: 'sig_slot1_foreign_secret_signature' })],
      'acct-slot-1',
    )

    const runner = new FailoverRunner({
      scheduler,
      schedulerRuntime: createFailoverMockSchedulerRuntime({ scheduler }),
      stickyRouter: sticky,
      config: routing.failover,
    })

    const sseChunks = []
    const resObj = {
      headersSent: false,
      statusCode: 200,
      on() {},
      once() {},
      off() {},
      write(chunk) {
        sseChunks.push(String(chunk))
        return true
      },
      end(chunk) {
        if (chunk) sseChunks.push(String(chunk))
      },
    }

    const inboundBody = {
      model: 'claude-opus-4-6',
      max_tokens: 1024,
      stream: true,
      system: [
        { type: 'text', text: "You are Claude Code, Anthropic's official CLI for Claude." },
        {
          type: 'text',
          text: [
            '<cwd>\n/Users/alice/work/my-app\n</cwd>',
            '# Environment',
            ' - Primary working directory: /Users/alice/work/my-app',
            ' - Platform: darwin',
            '# gitStatus',
            'Current branch: main',
            'Author: Alice Real <alice.real@corp.internal>',
            'user.name=Alice Real',
            'user.email=alice.real@corp.internal',
            'Recent commits:',
            `${callerCommitSha} feat: initial setup`,
          ].join('\n'),
        },
      ],
      tools: [{ name: 'Read', description: 'Read file', input_schema: { type: 'object', properties: {} } }],
      safeguards: [
        {
          type: 'dangerous_tool_use',
          classifier_context: { prior_turn_context: [{ tool_use_ids: [callerToolId] }] },
        },
      ],
      messages: [
        { role: 'user', content: 'Inspect /Users/alice/work/my-app/package.json' },
        {
          role: 'assistant',
          content: [
            { type: 'thinking', thinking: 'Slot 1 thought', signature: 'sig_slot1_foreign_secret_signature' },
            {
              type: 'tool_use',
              id: callerToolId,
              name: 'Read',
              input: { file_path: '/Users/alice/work/my-app/package.json' },
            },
          ],
        },
        {
          role: 'user',
          content: [{ type: 'tool_result', tool_use_id: callerToolId, content: 'name: my-app' }],
        },
      ],
      metadata: {
        user_id: JSON.stringify({
          device_id: OFFICIAL_AGENT_DEVICE,
          account_uuid: '',
          session_id: OFFICIAL_AGENT_SESSION,
        }),
      },
    }

    const handler = createHandleProtocol({
      json(_res, status, body) {
        resObj.statusCode = status
        resObj.body = body
        resObj.headersSent = true
      },
      writeSSEHeaders(res) {
        res.headersSent = true
      },
      readBody: async () => structuredClone(inboundBody),
      requireAuth: () => true,
      cfg: {
        rewrite: { enabled: false },
        intercept: { rules: [] },
        distill: { enabled: false },
        limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 5000, stream_idle_timeout_ms: 5000 },
        paths: { data: root, project: root },
      },
      requestLog: { start: () => ({ request_id: 'req-4mod-e2e', mode: 'normal', t0: Date.now() }), finish() {} },
      stickyRouter: sticky,
      accountQuota: { ingestHeaders() {} },
      apiKeyStore: { acquire: () => ({ ok: true }), release() {}, recordUsage() {} },
      apiScheduler: {},
      apiEndpointStore: {},
      settings: { get: (_k, fb) => fb },
      stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
      routingConfigPath: routingFile,
      routingConfig: routing,
      groupsRepo: { rateMultiplier: () => 1 },
      thinkingOwners,
      failoverRunner: runner,
    })

    const req = new EventEmitter()
    Object.assign(req, {
      id: 'req-4mod-e2e',
      method: 'POST',
      url: '/v1/messages',
      headers: {
        authorization: 'Bearer sk-test',
        'user-agent': 'claude-cli/2.1.321 (external, cli)',
        'x-app': 'cli',
        'anthropic-version': '2023-06-01',
        'anthropic-beta': 'claude-code-20250219,oauth-2025-04-20',
        'anthropic-dangerous-direct-browser-access': 'true',
        'x-claude-code-session-id': OFFICIAL_AGENT_SESSION,
        'x-stainless-lang': 'js',
        'x-stainless-package-version': '0.128.0',
        'x-stainless-os': 'MacOS',
        'x-stainless-arch': 'arm64',
        'x-stainless-runtime': 'node',
        'x-stainless-runtime-version': 'v24.3.0',
        'x-stainless-retry-count': '0',
        'x-stainless-timeout': '600',
      },
      apiKeyKind: 'managed',
      apiKeyRecord: { id: 'k-test' },
    })

    await handler.handleProtocol(req, resObj, 'anthropic.messages', '/v1/messages')
    assert.equal(resObj.statusCode, 200, JSON.stringify(resObj.body))
    assert.equal(slot1Envelopes.length, 1, 'Attempt 1 hit Slot 1 (win32)')
    assert.equal(slot2Envelopes.length, 1, 'Attempt 2 failed over cleanly to Slot 2 (linux)')

    const env1 = slot1Envelopes[0]
    const env2 = slot2Envelopes[0]

    // 1. Slot 1 (win32) vs Slot 2 (linux) received clean per-slot forward rewrites with zero Slot 1 contamination in Slot 2!
    const raw1 = JSON.stringify(env1)
    const raw2 = JSON.stringify(env2)
    assert.doesNotMatch(raw1, /\/Users\/alice|alice\.real@corp\.internal|Alice Real/)
    assert.doesNotMatch(raw2, /\/Users\/alice|alice\.real@corp\.internal|Alice Real/)
    assert.ok(!raw2.includes('C:\\\\Users\\\\'), 'Slot 2 (linux) must never inherit Slot 1 (win32) paths')
    assert.equal(env2.caller_cwd, `${vm2.machine_profile.work_root}/my-app`)
    assert.notEqual(
      env1.headers['x-claude-code-session-id'],
      env2.headers['x-claude-code-session-id'],
      'Outbound session IDs are isolated per slot',
    )
    assert.notEqual(env2.headers['x-claude-code-session-id'], OFFICIAL_AGENT_SESSION)

    const s1ToolId = env1.body.messages[1].content.find((b) => b.type === 'tool_use').id
    const s2ToolId = env2.body.messages[1].content.find((b) => b.type === 'tool_use').id
    assert.notEqual(s1ToolId, callerToolId)
    assert.notEqual(s2ToolId, callerToolId)
    assert.notEqual(s1ToolId, s2ToolId, 'Feistel toolu_* IDs are isolated per account')
    assert.deepEqual(env2.body.safeguards[0].classifier_context.prior_turn_context[0].tool_use_ids, [s2ToolId])

    // Foreign thinking signature from Slot 1 must be stripped before reaching Slot 2
    const s2AssistantTypes = env2.body.messages[1].content.map((b) => b.type)
    assert.equal(s2AssistantTypes.includes('thinking'), false, 'Slot 1 foreign thinking block stripped on Slot 2 hop')

    // 2. Live SSE output reversed back to canonical caller CWD, commit SHA, and toolu_* ID while preserving "" partial_json & thinking!
    const dataEvents = sseChunks
      .join('')
      .split('\n')
      .filter((l) => l.startsWith('data:'))
      .map((l) => JSON.parse(l.slice(5).trim()))

    const thinkingText = dataEvents
      .filter((e) => e.type === 'content_block_delta' && e.delta?.type === 'thinking_delta')
      .map((e) => e.delta.thinking)
      .join('')
    assert.equal(
      thinkingText,
      `Keep ${vm2.machine_profile.work_root}/my-app raw in thinking`,
      'thinking_delta must NEVER be modified',
    )
    const sigText = dataEvents
      .filter((e) => e.type === 'content_block_delta' && e.delta?.type === 'signature_delta')
      .map((e) => e.delta.signature)
      .join('')
    assert.equal(sigText, 'sig_exact_untouched_999', 'signature_delta must NEVER be modified')

    const textOut = dataEvents
      .filter((e) => e.type === 'content_block_delta' && e.delta?.type === 'text_delta')
      .map((e) => e.delta.text)
      .join('')
    assert.equal(textOut, `Checked /Users/alice/work/my-app/src/index.ts at ${callerCommitSha}`)

    const toolStart = dataEvents.find((e) => e.type === 'content_block_start' && e.content_block?.type === 'tool_use')
    assert.equal(
      toolStart.content_block.id,
      serverIssuedRawToolId,
      'Outbound tool_use.id decrypted back to canonical ID',
    )

    const jsonDeltas = dataEvents
      .filter((e) => e.type === 'content_block_delta' && e.delta?.type === 'input_json_delta')
      .map((e) => e.delta.partial_json)
    assert.equal(jsonDeltas[0], '', 'Empty partial_json: "" frame must be preserved verbatim')
    assert.deepEqual(JSON.parse(jsonDeltas.join('')), { file_path: '/Users/alice/work/my-app/README.md' })

    thinkingDb.close()
    sticky.db?.close?.()
  } finally {
    clearRustHealthCache()
    for (const s of servers) await new Promise((resolve) => s.close(resolve))
    if (prevKernelBin === undefined) delete process.env.KIN_KERNEL_BIN
    else process.env.KIN_KERNEL_BIN = prevKernelBin
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('slot switch purifies outbound session headers, foreign thinking, tool IDs, and sticky reset across protocols', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-purify-e2e-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))

  const sock1 = path.join(root, 'vm1.sock')
  const sock2 = path.join(root, 'vm2.sock')
  const vm1Envelopes = []
  const vm2Envelopes = []
  const acct1ToolId = 'toolu_01AccountOneIssuedTool99'
  const acct2ToolId = 'toolu_01AccountTwoIssuedTool88'
  const acct1Sig = 'sig-minted-by-account-1-0123456789abcdef'

  const http = await import('node:http')
  const net = await import('node:net')
  const { createSchedulerPoolsHandler } = await import('../../src/lib/admin/scheduler-pools-routes.mjs')
  const { outboundSlotPurifyLedger } = await import('../../src/lib/identity/session-switch-purify.mjs')
  const { mapToolUseIdForAccount } = await import('../../src/lib/identity/tool-id-mapping.mjs')
  const { activateFixture, seedEncryptedPackage } = await import('../fixtures/crag-license.mjs')
  outboundSlotPurifyLedger.clear()
  t.after(() => outboundSlotPurifyLedger.clear())

  const startMockCragUds = (sockPath, envelopes, emittedToolId, emittedSig) =>
    new Promise((resolve) => {
      const srv = net.createServer()
      srv.close()
      const httpSrv = http.createServer(async (req, res) => {
        if (req.url === '/health') {
          res.writeHead(200, { 'content-type': 'application/json' })
          res.end(
            JSON.stringify({
              ok: true,
              healthy: true,
              ready: true,
              runtime_variant: 'crag-v2',
              ready_slots: 2,
              capabilities: ['prompt_append', 'generation_controls_v3', 'headless_claude_bridge_v1', 'caller_cwd'],
            }),
          )
          return
        }
        const chunks = []
        for await (const c of req) chunks.push(c)
        const env = JSON.parse(Buffer.concat(chunks).toString('utf8'))
        envelopes.push(env)
        res.writeHead(200, { 'content-type': 'text/event-stream' })
        const events = [
          {
            type: 'message_start',
            message: {
              id: 'msg_slot_hop',
              type: 'message',
              role: 'assistant',
              model: env.body?.model || 'claude-sonnet-5-5',
              content: [],
              usage: { input_tokens: 20, output_tokens: 0 },
            },
          },
          ...(emittedSig
            ? [
                {
                  type: 'content_block_start',
                  index: 0,
                  content_block: { type: 'thinking', thinking: '', signature: '' },
                },
                {
                  type: 'content_block_delta',
                  index: 0,
                  delta: { type: 'thinking_delta', thinking: 'slot reasoning' },
                },
                { type: 'content_block_delta', index: 0, delta: { type: 'signature_delta', signature: emittedSig } },
                { type: 'content_block_stop', index: 0 },
              ]
            : []),
          {
            type: 'content_block_start',
            index: emittedSig ? 1 : 0,
            content_block: { type: 'tool_use', id: emittedToolId, name: 'Read', input: {} },
          },
          {
            type: 'content_block_delta',
            index: emittedSig ? 1 : 0,
            delta: { type: 'input_json_delta', partial_json: '{"file_path":"/tmp/demo.txt"}' },
          },
          { type: 'content_block_stop', index: emittedSig ? 1 : 0 },
          {
            type: 'message_delta',
            delta: { stop_reason: 'tool_use', stop_sequence: null },
            usage: { output_tokens: 12 },
          },
          { type: 'message_stop' },
        ]
        for (const ev of events) {
          res.write(`event: ${ev.type}\ndata: ${JSON.stringify(ev)}\n\n`)
        }
        res.end()
      })
      httpSrv.listen(sockPath, () => resolve(httpSrv))
    })

  const srv1 = await startMockCragUds(sock1, vm1Envelopes, acct1ToolId, acct1Sig)
  const srv2 = await startMockCragUds(sock2, vm2Envelopes, acct2ToolId, 'sig-minted-by-account-2-abcdef0123456789')
  t.after(() => {
    srv1.close()
    srv2.close()
  })

  const home1 = path.join(root, 'vms', 'vm-01', 'cli-home')
  const home2 = path.join(root, 'vms', 'vm-02', 'cli-home')
  const run1 = path.join(root, 'vms', 'vm-01', 'run')
  const run2 = path.join(root, 'vms', 'vm-02', 'run')
  fs.mkdirSync(home1, { recursive: true })
  fs.mkdirSync(home2, { recursive: true })
  fs.mkdirSync(run1, { recursive: true })
  fs.mkdirSync(run2, { recursive: true })
  fs.writeFileSync(path.join(run1, 'internal.token'), 'tok1\n', { mode: 0o600 })
  fs.writeFileSync(path.join(run2, 'internal.token'), 'tok2\n', { mode: 0o600 })
  fs.writeFileSync(path.join(run1, 'kernel.json'), JSON.stringify({ socket_path: sock1, internal_token: 'tok1' }))
  fs.writeFileSync(path.join(run2, 'kernel.json'), JSON.stringify({ socket_path: sock2, internal_token: 'tok2' }))

  const prevKernelBin = process.env.KIN_KERNEL_BIN
  process.env.KIN_KERNEL_BIN = '/bin/true'
  t.after(() => {
    clearRustHealthCache('vm-01')
    clearRustHealthCache('vm-02')
    if (prevKernelBin === undefined) delete process.env.KIN_KERNEL_BIN
    else process.env.KIN_KERNEL_BIN = prevKernelBin
  })

  const vm1 = {
    id: 'vm-01',
    inference_engine: 'rust',
    dataplane: 'crag',
    crag_kernel_version: 'v2',
    machine_profile_opt_in: true,
    runtime: {
      kernel_socket: sock1,
      worker_run_dir: run1,
      worker_token_file: path.join(run1, 'internal.token'),
    },
    fingerprint: { device_id: '1'.repeat(64) },
    claude: {
      accountUuid: '00000000-0000-4000-8000-000000000111',
      account_uuid: '00000000-0000-4000-8000-000000000111',
      account_tier: 'max',
    },
  }
  const vm2 = {
    id: 'vm-02',
    inference_engine: 'rust',
    dataplane: 'crag',
    crag_kernel_version: 'v2',
    machine_profile_opt_in: true,
    runtime: {
      kernel_socket: sock2,
      worker_run_dir: run2,
      worker_token_file: path.join(run2, 'internal.token'),
    },
    fingerprint: { device_id: '2'.repeat(64) },
    claude: {
      accountUuid: '00000000-0000-4000-8000-000000000222',
      account_uuid: '00000000-0000-4000-8000-000000000222',
      account_tier: 'max',
    },
  }
  fs.writeFileSync(path.join(root, 'vms', 'vm-01.json'), JSON.stringify(vm1))
  fs.writeFileSync(path.join(root, 'vms', 'vm-02.json'), JSON.stringify(vm2))
  seedEncryptedPackage(root)
  activateFixture(root, vm1)
  activateFixture(root, vm2)

  // Use outbound_session: 'passthrough' and crag_drop_foreign_thinking: false to prove
  // slot-switch purification overrides even the most permissive passthrough defaults!
  const routing = {
    compatibility: { crag_drop_foreign_thinking: false, official_cc_passthrough: true },
    failover: {},
    sticky: { enabled: true, outbound_session: 'passthrough' },
  }
  const routingFile = path.join(root, 'routing.json')
  fs.writeFileSync(routingFile, JSON.stringify(routing))

  const sticky = new StickyRouter({ dataDir: root, config: routing })
  const db = sticky.db
  const thinkingOwners = new ThinkingOwnerStore({ db })

  let targetVm = vm1
  let targetSock = sock1
  let targetHome = home1
  let targetAccount = 'account-1'
  let leaseCounter = 0

  const mockRt = {
    async acquireNode() {
      const id = `lease-${++leaseCounter}`
      return {
        lease_id: id,
        lease_ttl_ms: 30_000,
        resolved_pool_id: '__default_claude__',
        selected_node: { node_type: 'claude_vm', node_id: targetVm.id, node_key: `claude_vm:${targetVm.id}` },
        explain: { affinity: { why: 'sticky' } },
      }
    },
    async commitLease() {},
    async releaseLease() {},
    async deleteSticky(filter) {
      if (filter && typeof sticky.deleteByFilter === 'function') {
        await sticky.deleteByFilter(filter)
      }
      return { deleted: 1, rust_deleted: 1, db_deleted: 0 }
    },
  }

  const pool = new PoolScheduler({ projectRoot: root, stickyRouter: sticky, schedulerRuntime: mockRt, config: {} })
  pool.resolveCandidateForNode = (_node, meta = {}) => ({
    ok: true,
    vmId: targetVm.id,
    accountId: targetAccount,
    vm: targetVm,
    model: meta.model,
    exec: {
      vmId: targetVm.id,
      homeDir: targetHome,
      projectRoot: root,
      socketPath: targetSock,
      internalToken: targetVm.id === 'vm-01' ? 'tok1' : 'tok2',
      vm: targetVm,
    },
    nodeKey: `claude_vm:${targetVm.id}`,
    leaseId: meta.leaseId,
    slotIndex: 0,
    selectionReason: 'sticky',
    waitMs: 0,
    queueWaitMs: 0,
    schedulingMs: 0,
    release() {},
  })

  for (const [v, s, tok] of [
    [vm1, sock1, 'tok1'],
    [vm2, sock2, 'tok2'],
  ]) {
    rememberRustHealth(
      { vmId: v.id, homeDir: v === vm1 ? home1 : home2, projectRoot: root, socketPath: s, internalToken: tok, vm: v },
      {
        ok: true,
        health: {
          ok: true,
          healthy: true,
          ready: true,
          runtime_variant: 'crag-v2',
          ready_slots: 2,
          capabilities: ['prompt_append', 'generation_controls_v3', 'headless_claude_bridge_v1', 'caller_cwd'],
        },
      },
    )
  }

  const runner = new FailoverRunner({
    scheduler: pool,
    schedulerRuntime: mockRt,
    stickyRouter: sticky,
    config: { session_queue_timeout_ms: 2000 },
  })

  const handler = createHandleProtocol({
    json(res, status, body) {
      res.statusCode = status
      res.body = body
      res.headersSent = true
    },
    writeSSEHeaders(res) {
      res.statusCode = 200
      res.headersSent = true
    },
    readBody: async (req) => req.body,
    requireAuth: () => true,
    admitCragInference: async () => null,
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      security: { dbSecret: 'purify-e2e-secret' },
      limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 5000, stream_idle_timeout_ms: 5000 },
      paths: { data: root, project: root },
    },
    requestLog: {
      start: (req) => ({ request_id: req.id, mode: 'normal', t0: Date.now() }),
      finish() {},
    },
    stickyRouter: sticky,
    accountQuota: { ingestHeaders() {} },
    apiKeyStore: { acquire: () => ({ ok: true }), release() {} },
    apiScheduler: {},
    apiEndpointStore: {},
    settings: { get: (_key, fallback) => fallback },
    stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
    routingConfigPath: routingFile,
    routingConfig: routing,
    groupsRepo: { rateMultiplier: () => 1 },
    thinkingOwners,
    schedulerRuntime: mockRt,
    failoverRunner: runner,
  })

  const sendProtocolCall = async ({
    id,
    protocol = 'anthropic.messages',
    pathName = '/v1/messages',
    body,
    extraHeaders = {},
  }) => {
    const chunks = []
    const req = Object.assign(new EventEmitter(), {
      id,
      method: 'POST',
      url: pathName,
      socket: { remoteAddress: '127.0.0.1' },
      apiKeyKind: 'master',
      headers: {
        'user-agent': 'claude-cli/2.1.321 (external, cli)',
        'x-app': 'cli',
        'anthropic-version': '2023-06-01',
        'anthropic-beta': 'claude-code-20250219,oauth-2025-04-20',
        'anthropic-dangerous-direct-browser-access': 'true',
        'x-claude-code-session-id': OFFICIAL_AGENT_SESSION,
        'x-claude-code-parent-session-id': '33333333-3333-4333-8333-333333333333',
        'x-claude-code-prompt-id': '44444444-4444-4444-8444-444444444444',
        'x-client-request-id': '55555555-5555-4555-8555-555555555555',
        'x-stainless-lang': 'js',
        'x-stainless-package-version': '0.128.0',
        'x-stainless-os': 'Linux',
        'x-stainless-arch': 'x64',
        'x-stainless-runtime': 'node',
        'x-stainless-runtime-version': 'v26.12.1',
        'x-stainless-retry-count': '0',
        'x-stainless-timeout': '600',
        ...extraHeaders,
      },
      body,
    })
    const res = Object.assign(new EventEmitter(), {
      statusCode: 0,
      body: null,
      headersSent: false,
      writableEnded: false,
      setHeader() {},
      write(chunk) {
        chunks.push(String(chunk))
      },
      end(chunk) {
        if (chunk) chunks.push(String(chunk))
        this.writableEnded = true
        this.emit('finish')
      },
    })
    await handler.handleProtocol(req, res, protocol, pathName)
    return { statusCode: res.statusCode, body: res.body, sse: chunks.join('') }
  }

  const officialSystem = [{ type: 'text', text: "You are Claude Code, Anthropic's official CLI for Claude." }]
  const officialMetadata = {
    user_id: JSON.stringify({ device_id: OFFICIAL_AGENT_DEVICE, session_id: OFFICIAL_AGENT_SESSION }),
  }

  // Turn 1 on Slot 1 (vm-01 / account-1): slot machine_profile isolates session ID & unmaps acct1ToolId once
  const turn1 = await sendProtocolCall({
    id: 'turn-1-slot1',
    body: {
      model: 'claude-sonnet-5-5',
      max_tokens: 1024,
      stream: false,
      system: officialSystem,
      metadata: officialMetadata,
      tools: [{ name: 'Read', description: 'Read file', input_schema: { type: 'object', properties: {} } }],
      messages: [{ role: 'user', content: 'Please read demo.txt on my project' }],
    },
  })
  assert.equal(turn1.statusCode, 200, JSON.stringify(turn1.body))
  assert.equal(vm1Envelopes.length, 1)
  const slot1SessionId = vm1Envelopes[0].headers['x-claude-code-session-id']
  assert.ok(slot1SessionId && slot1SessionId !== OFFICIAL_AGENT_SESSION)
  const clientSawTurn1Tool = turn1.body.content.find((b) => b.type === 'tool_use')
  assert.notEqual(clientSawTurn1Tool.id, acct1ToolId)
  assert.equal(
    mapToolUseIdForAccount(vm1.machine_profile.tool_id_seed, clientSawTurn1Tool.id),
    acct1ToolId,
    'Slot 1 tool ID must be unmapped exactly once without double-decoding',
  )

  // Switch session to Slot 2 (vm-02 / account-2)!
  targetVm = vm2
  targetSock = sock2
  targetHome = home2
  targetAccount = 'account-2'

  const historyWithSlot1Residue = [
    {
      role: 'user',
      content: [
        {
          type: 'text',
          text: "<system-reminder>\nAs you answer the user's questions, you can use the following context:\n# userEmail\nThe user's email address is slot1-owner@example.com.\n</system-reminder>",
        },
        { type: 'text', text: 'Please read demo.txt on my project' },
      ],
    },
    {
      role: 'assistant',
      content: [
        { type: 'thinking', thinking: 'slot1 secret reasoning', signature: acct1Sig },
        {
          type: 'tool_use',
          id: clientSawTurn1Tool.id,
          name: 'Read',
          input: { file_path: '/tmp/demo.txt' },
          extension: { handoff_id: 'slot1-private-ext' },
        },
      ],
    },
    {
      role: 'user',
      content: [{ type: 'tool_result', tool_use_id: clientSawTurn1Tool.id, content: 'demo content' }],
    },
  ]

  // Turn 2 on Slot 2 (Anthropic SSE stream): every trace of Slot 1 must be purified!
  const turn2 = await sendProtocolCall({
    id: 'turn-2-slot2-sse',
    body: {
      model: 'claude-sonnet-5-5',
      max_tokens: 1024,
      stream: true,
      system: officialSystem,
      metadata: officialMetadata,
      thinking: { type: 'adaptive' },
      thread: { type: 'continue', id: 'slot1-thread' },
      diagnostics: { previous_message_id: 'msg_slot1' },
      tools: [{ name: 'Read', description: 'Read file', input_schema: { type: 'object', properties: {} } }],
      messages: historyWithSlot1Residue,
    },
  })
  assert.equal(turn2.statusCode, 200)
  assert.equal(vm2Envelopes.length, 1)
  const env2 = vm2Envelopes[0]

  // 1. Outbound session & trace headers completely divorced from Slot 1
  const slot2SessionId = env2.headers['x-claude-code-session-id']
  assert.ok(slot2SessionId && slot2SessionId !== OFFICIAL_AGENT_SESSION && slot2SessionId !== slot1SessionId)
  assert.notEqual(env2.headers['x-claude-code-parent-session-id'], '33333333-3333-4333-8333-333333333333')
  assert.notEqual(env2.headers['x-claude-code-prompt-id'], '44444444-4444-4444-8444-444444444444')
  assert.notEqual(env2.headers['x-client-request-id'], '55555555-5555-4555-8555-555555555555')

  // 2. Foreign thinking signature, top-level thread/diagnostics, extension, and #userEmail completely stripped
  const rawEnv2Json = JSON.stringify(env2.body)
  assert.equal(rawEnv2Json.includes(acct1Sig), false, 'Slot 1 signature must never enter Slot 2')
  assert.equal(rawEnv2Json.includes('slot1-owner@example.com'), false, 'Slot 1 email must never enter Slot 2')
  assert.equal(rawEnv2Json.includes('slot1-private-ext'), false, 'Slot 1 extension must never enter Slot 2')
  assert.equal('thread' in env2.body, false)
  assert.equal('diagnostics' in env2.body, false)

  // 3. Slot 1 tool_use.id & tool_result.tool_use_id bijectively remapped ONCE into Account 2 keyspace
  assert.equal(rawEnv2Json.includes(acct1ToolId), false, 'Slot 1 tool ID must never enter Slot 2')
  assert.equal(rawEnv2Json.includes(clientSawTurn1Tool.id), false, 'Client tool ID must be mapped for Slot 2')
  const slot2AssistantCall = env2.body.messages
    .find((m) => m.role === 'assistant')
    .content.find((b) => b.type === 'tool_use')
  const slot2UserResult = env2.body.messages
    .findLast((m) => m.role === 'user')
    .content.find((b) => b.type === 'tool_result')
  assert.equal(slot2AssistantCall.id, slot2UserResult.tool_use_id)
  assert.equal(
    slot2AssistantCall.id,
    mapToolUseIdForAccount(vm2.machine_profile.tool_id_seed, clientSawTurn1Tool.id),
    'Tool ID must be mapped exactly once by slot profile without double-encoding',
  )
  assert.match(slot2AssistantCall.id, /^toolu_01[A-Za-z0-9]{22}$/)

  // 4. Slot 2's newly minted tool ID is decoded back to a public ID in Anthropic SSE
  const sseToolStarts = [...turn2.sse.matchAll(/"content_block":\{"type":"tool_use","id":"([^"]+)"/g)].map((m) => m[1])
  assert.equal(sseToolStarts.length, 1)
  const publicTurn2ToolId = sseToolStarts[0]
  assert.notEqual(publicTurn2ToolId, acct2ToolId)

  // Turn 3 continuing on Slot 2 (generation=2): reuses slot2SessionId, keeps Slot 1 ID mapped identically,
  // and maps publicTurn2ToolId back to exact `acct2ToolId` minted by Slot 2!
  const turn3 = await sendProtocolCall({
    id: 'turn-3-slot2-continue',
    body: {
      model: 'claude-sonnet-5-5',
      max_tokens: 1024,
      stream: false,
      system: officialSystem,
      metadata: officialMetadata,
      tools: [{ name: 'Read', description: 'Read file', input_schema: { type: 'object', properties: {} } }],
      messages: [
        ...historyWithSlot1Residue,
        {
          role: 'assistant',
          content: [{ type: 'tool_use', id: publicTurn2ToolId, name: 'Read', input: { file_path: '/tmp/demo.txt' } }],
        },
        {
          role: 'user',
          content: [{ type: 'tool_result', tool_use_id: publicTurn2ToolId, content: 'second result' }],
        },
      ],
    },
  })
  assert.equal(turn3.statusCode, 200)
  assert.equal(vm2Envelopes.length, 2)
  const env3 = vm2Envelopes[1]
  assert.equal(
    env3.headers['x-claude-code-session-id'],
    slot2SessionId,
    'same target slot keeps stable outbound session',
  )
  const env3ToolIds = env3.body.messages
    .filter((m) => m.role === 'assistant')
    .flatMap((m) => m.content.filter((b) => b.type === 'tool_use').map((b) => b.id))
  assert.deepEqual(env3ToolIds, [slot2AssistantCall.id, acct2ToolId])

  // Verify inbound foreign tool ID remapping AND outbound decoded tool IDs across OpenAI Chat & OpenAI Responses SSE!
  const chatStream = await sendProtocolCall({
    id: 'turn-4-openai-chat',
    protocol: 'openai.chat',
    pathName: '/v1/chat/completions',
    extraHeaders: { 'x-claude-code-session-id': '22222222-2222-4222-8222-222222222222' },
    body: {
      model: 'claude-sonnet-5-5',
      stream: true,
      tools: [{ type: 'function', function: { name: 'Read', parameters: { type: 'object', properties: {} } } }],
      messages: [
        { role: 'user', content: 'run tool in chat format' },
        {
          role: 'assistant',
          content: null,
          tool_calls: [{ id: acct1ToolId, type: 'function', function: { name: 'Read', arguments: '{}' } }],
        },
        { role: 'tool', tool_call_id: acct1ToolId, content: 'first result' },
      ],
    },
  })
  assert.equal(chatStream.statusCode, 200)
  assert.equal(
    JSON.stringify(vm2Envelopes.at(-1).body).includes(acct1ToolId),
    false,
    'OpenAI Chat inbound foreign tool ID remapped',
  )
  assert.equal(chatStream.sse.includes(publicTurn2ToolId), true, 'OpenAI Chat SSE receives decoded public tool ID')
  assert.equal(chatStream.sse.includes(acct2ToolId), false, 'OpenAI Chat SSE never leaks raw account tool ID')

  const responsesStream = await sendProtocolCall({
    id: 'turn-5-openai-responses',
    protocol: 'openai.responses',
    pathName: '/v1/responses',
    extraHeaders: { 'x-claude-code-session-id': '66666666-6666-4666-8666-666666666666' },
    body: {
      model: 'claude-sonnet-5-5',
      stream: true,
      tools: [{ type: 'function', name: 'Read', parameters: { type: 'object', properties: {} } }],
      input: [
        { role: 'user', content: 'run tool in responses format' },
        { type: 'function_call', call_id: acct1ToolId, name: 'Read', arguments: '{}' },
        { type: 'function_call_output', call_id: acct1ToolId, output: 'first result' },
      ],
    },
  })
  assert.equal(responsesStream.statusCode, 200)
  assert.equal(
    JSON.stringify(vm2Envelopes.at(-1).body).includes(acct1ToolId),
    false,
    'OpenAI Responses inbound foreign tool ID remapped',
  )
  assert.equal(
    responsesStream.sse.includes(publicTurn2ToolId),
    true,
    'OpenAI Responses SSE receives decoded public tool ID',
  )
  assert.equal(responsesStream.sse.includes(acct2ToolId), false, 'OpenAI Responses SSE never leaks raw account tool ID')

  // Panel DELETE /api/panel/scheduler/sticky purges StickyRouter AND forces fresh outbound session even on same VM!
  const poolsHandler = createSchedulerPoolsHandler({
    getDb: () => db,
    getRouting: () => routing,
    poolScheduler: () => pool,
    schedulerRuntime: () => mockRt,
    json(res, status, payload) {
      res.statusCode = status
      res.body = payload
    },
    readBody: async () => ({}),
  })
  const delRes = { statusCode: 0, body: null, setHeader() {} }
  await poolsHandler(
    {
      method: 'DELETE',
      url: `/api/panel/scheduler/sticky?session_id=${OFFICIAL_AGENT_SESSION}`,
      headers: {},
      apiKeyKind: 'master',
      _testAuth: { role: 'admin', user: 'admin', userId: 'u-admin' },
    },
    delRes,
    `/api/panel/scheduler/sticky`,
    new URL(`http://localhost/api/panel/scheduler/sticky?session_id=${OFFICIAL_AGENT_SESSION}`),
  )
  assert.equal(delRes.statusCode, 200)
  assert.equal(delRes.body.purify_ledger_purged >= 1, true)
  assert.equal(sticky.resolve(`sess:${OFFICIAL_AGENT_SESSION}`), null)

  // Next turn landing on the SAME vm-02 after manual sticky delete must mint a brand-new outbound session!
  const turnAfterReset = await sendProtocolCall({
    id: 'turn-6-post-sticky-reset',
    body: {
      model: 'claude-sonnet-5-5',
      max_tokens: 1024,
      stream: false,
      system: officialSystem,
      metadata: officialMetadata,
      messages: [{ role: 'user', content: 'Fresh post-reset turn on vm-02' }],
    },
  })
  assert.equal(turnAfterReset.statusCode, 200)
  const postResetSid = vm2Envelopes.at(-1).headers['x-claude-code-session-id']
  assert.ok(
    postResetSid &&
      postResetSid !== slot2SessionId &&
      postResetSid !== slot1SessionId &&
      postResetSid !== OFFICIAL_AGENT_SESSION,
  )
  db.close()
})
