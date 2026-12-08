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
import {
  computeClaudeCodeFingerprintUtf16,
  computeFingerprintFromTextUtf16,
} from '../../src/lib/identity/official-cc-verifier.mjs'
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
    apiKeyStore: {},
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

test('a subagent handback tool isolates its progress summary under the 3-core-tool rule', async () => {
  const h = harness({ agentId: 'writer-agent' })
  const handback = { name: 'SubagentHandback', input_schema: { type: 'object' } }
  const invoke = async (
    id,
    summary,
    extraHeaders,
    extraTools = [],
    systemOverride = null,
    { dropCoreTools = false } = {},
  ) => {
    const body = agentBody({ summary })
    if (dropCoreTools) {
      body.tools = [{ name: 'Write', input_schema: { type: 'object', properties: { content: { type: 'string' } } } }]
    }
    body.tools.push(handback, ...extraTools)
    if (systemOverride) body.system = systemOverride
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
    assert.equal(h.calls[0].attemptMeta.officialTraffic, true)
    // Production shape: UA 2.1.336 with inherited parent billing header cc_version=2.1.333.<fp3>
    const sampleBody = agentBody({ summary: true })
    const fp3 = computeClaudeCodeFingerprintUtf16(sampleBody.messages, '2.1.333')
    const versionMismatchSystem = [
      { type: 'text', text: `x-anthropic-billing-header: cc_version=2.1.333.${fp3}; cc_entrypoint=cli;` },
      { type: 'text', text: "You are Claude Code, Anthropic's official CLI for Claude." },
    ]
    const mismatchProgress = await invoke(
      'progress-ver-mismatch',
      true,
      { 'user-agent': 'claude-cli/2.1.336 (external, cli)' },
      [],
      versionMismatchSystem,
    )
    assert.ok(mismatchProgress.summarySession)
    assert.equal(mismatchProgress.inboundIdentity.sessionId, mismatchProgress.summarySession)
    assert.equal(
      h.calls.find((call) => call.id === 'progress-ver-mismatch').attemptMeta.officialTraffic,
      false,
      'original officialCcVerdict must remain untouched downstream',
    )
    const badEntrypointSystem = [
      { type: 'text', text: `x-anthropic-billing-header: cc_version=2.1.333.${fp3}; cc_entrypoint=sdk-cli;` },
      { type: 'text', text: "You are Claude Code, Anthropic's official CLI for Claude." },
    ]
    assert.equal(
      (
        await invoke(
          'bad-entrypoint',
          true,
          { 'user-agent': 'claude-cli/2.1.336 (external, cli)' },
          [],
          badEntrypointSystem,
        )
      ).summarySession,
      null,
    )

    assert.equal((await invoke('continue', false)).summarySession, null)
    const unrelatedTool = { name: 'AnotherCustomTool', input_schema: { type: 'object' } }
    assert.ok((await invoke('other-tool', true, {}, [unrelatedTool])).summarySession)
    assert.equal((await invoke('missing-core', true, {}, [], null, { dropCoreTools: true })).summarySession, null)
    // An official handback with 3 core tools uses the same summary path even without agent-id header.
    assert.ok((await invoke('no-agent', true, { 'x-claude-code-agent-id': '' })).summarySession)
    assert.equal((await invoke('no-agent-continue', false, { 'x-claude-code-agent-id': '' })).summarySession, null)
    assert.equal((await invoke('bad-session', true, { 'x-claude-code-session-id': 'mismatch' })).summarySession, null)
  } finally {
    h.close()
  }
})

test('strict client gate accepts handback and resumed instructions, with invalid requests rejected before dispatch', async () => {
  const h = harness({ compatibility: { claude_code_only: true } })
  try {
    const handback = agentBody()
    handback.tools.push({ name: 'SubagentHandback', input_schema: { type: 'object' } })
    assert.equal((await h.invoke('handback', handback)).statusCode, 200)
    assert.equal(h.requests.at(-1).summarySession, null)
    assert.equal(h.calls.at(-1).attemptMeta.officialTraffic, true)

    const fixture = JSON.parse(fs.readFileSync(new URL('../fixtures/official-cc-compatibility.json', import.meta.url)))
    const tc = fixture.localCommands.find((item) => item.name === 'resume_after_three_reminders')
    const resumed = agentBody()
    const fp3 = computeFingerprintFromTextUtf16(tc.fingerprintText, '2.1.330')
    resumed.system = [
      { type: 'text', text: `x-anthropic-billing-header: cc_version=2.1.330.${fp3}; cc_entrypoint=cli;` },
      { type: 'text', text: resumed.system },
    ]
    resumed.messages = structuredClone(tc.messages)
    const cliHeaders = { 'user-agent': 'claude-cli/2.1.330 (external, cli)' }
    assert.equal((await h.invoke('resumed', resumed, cliHeaders)).statusCode, 200)
    assert.equal(h.calls.at(-1).attemptMeta.officialTraffic, true)

    const missingCore = agentBody()
    missingCore.tools = [
      { name: 'Write', input_schema: { type: 'object', properties: { content: { type: 'string' } } } },
      { name: 'SubagentHandback', input_schema: { type: 'object' } },
    ]
    assert.equal((await h.invoke('missing-core', missingCore)).statusCode, 403)
    const badFp3 = structuredClone(resumed)
    badFp3.messages = [{ role: 'user', content: 'A different synthetic instruction.' }]
    assert.equal((await h.invoke('bad-fp3', badFp3, cliHeaders)).statusCode, 403)
    assert.deepEqual(
      h.calls.map((call) => call.id),
      ['handback', 'resumed'],
    )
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

// Claude Code appends <system-reminder> text to the tool_result turn. That turn
// still continues the tool loop, so wiping the loop's foreign thinking must
// also turn thinking off for the hop (attemptMeta.repaired), or the upstream
// answers "Expected thinking" for the last assistant turn.
test('CRAG print turns thinking off when the open loop tool_result turn also carries text', async () => {
  const h = harness({ crag: true, compatibility: { crag_drop_foreign_thinking: true } })
  const body = agentBody()
  body.thinking = { type: 'adaptive' }
  body.messages = [
    { role: 'user', content: 'Run the check.' },
    {
      role: 'assistant',
      content: [
        { type: 'thinking', thinking: 'from another account', signature: 'sig-never-recorded-0123456789abcd' },
        { type: 'tool_use', id: 'toolu_loop_1', name: 'Write', input: { content: 'Draft' } },
      ],
    },
    {
      role: 'user',
      content: [
        { type: 'tool_result', tool_use_id: 'toolu_loop_1', content: 'File written.' },
        { type: 'text', text: '<system-reminder>The task list is empty.</system-reminder>' },
      ],
    },
  ]
  try {
    const response = await h.invoke('loop-reminder', body)
    assert.equal(response.statusCode, 200, JSON.stringify(response.body))
    const call = h.calls.find((entry) => entry.id === 'loop-reminder')
    const turn = call.body.messages.find((message) => message.role === 'assistant')
    assert.deepEqual(
      turn.content.map((block) => block.type),
      ['tool_use'],
    )
    assert.equal(call.body.thinking, undefined)
    assert.equal(call.attemptMeta.repaired, true)
  } finally {
    h.close()
  }
})

test('SSOT E2E slot-switch purification (A -> B -> C, reset_generation watermark, and strictPassthrough zero-mutation)', async (t) => {
  const http = await import('node:http')
  const { resetSlotSessionState } = await import('../../src/lib/protocol/issued-tool-replay.mjs')
  const { activateFixture, seedEncryptedPackage } = await import('../fixtures/crag-license.mjs')

  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-ssot-purify-e2e-'))
  seedEncryptedPackage(root)
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  fs.mkdirSync(path.join(root, '.claude'), { recursive: true })
  const futureExp = Date.now() + 3_600_000
  fs.writeFileSync(
    path.join(root, '.claude', 'credentials.json'),
    JSON.stringify({
      claudeAiOauth: {
        accessToken: 'sk-ant-oat01-test-token',
        refreshToken: 'sk-ant-ort01-test-refresh',
        expiresAt: futureExp,
        scopes: ['user:inference'],
      },
    }),
  )
  const sockPath = path.join(root, 'kernel.sock')
  const tokenFile = path.join(root, 'internal.token')
  fs.writeFileSync(tokenFile, 'ssot-e2e-token\n')

  const capturedEnvelopes = []
  let nextToolToEmit = 'toolu_01SlotAIssued123456789012'
  const kernelServer = http.createServer(async (req, res) => {
    if (req.url === '/internal/health') {
      res.setHeader('content-type', 'application/json')
      res.end(
        JSON.stringify({
          ok: true,
          engine: 'rust',
          runtime_variant: 'crag-v2',
          ready_slots: 2,
          capabilities: ['generation_controls_v3', 'headless_claude_bridge_v1', 'prompt_append'],
        }),
      )
      return
    }
    const chunks = []
    for await (const c of req) chunks.push(c)
    const envelope = JSON.parse(Buffer.concat(chunks).toString('utf8'))
    capturedEnvelopes.push(envelope)
    const emittedId = nextToolToEmit
    res.writeHead(200, { 'content-type': 'text/event-stream' })
    const events = [
      `event: message_start`,
      `data: ${JSON.stringify({ type: 'message_start', message: { id: 'msg_1', type: 'message', role: 'assistant', model: 'claude-opus-4-6', content: [], usage: { input_tokens: 1, output_tokens: 1 } } })}`,
      '',
      `event: content_block_start`,
      `data: ${JSON.stringify({ type: 'content_block_start', index: 0, content_block: { type: 'tool_use', id: emittedId, name: 'Read', input: {} } })}`,
      '',
      `event: content_block_delta`,
      `data: ${JSON.stringify({ type: 'content_block_delta', index: 0, delta: { type: 'input_json_delta', partial_json: '{"file_path":"a.js"}' } })}`,
      '',
      `event: content_block_stop`,
      `data: ${JSON.stringify({ type: 'content_block_stop', index: 0 })}`,
      '',
      `event: message_delta`,
      `data: ${JSON.stringify({ type: 'message_delta', delta: { stop_reason: 'tool_use' }, usage: { output_tokens: 2 } })}`,
      '',
      `event: message_stop`,
      `data: ${JSON.stringify({ type: 'message_stop' })}`,
      '',
    ]
    res.end(`${events.join('\n')}\n`)
  })
  await new Promise((resolve) => kernelServer.listen(sockPath, resolve))
  t.after(() => new Promise((resolve) => kernelServer.close(resolve)))

  const makeRuntime = (id) => {
    const runDir = path.join(root, 'vms', id, 'run')
    fs.mkdirSync(runDir, { recursive: true })
    return {
      type: 'docker',
      kernel_socket: sockPath,
      worker_socket: sockPath,
      worker_token_file: tokenFile,
      worker_run_dir: runDir,
    }
  }
  const vms = {
    'vm-a': {
      id: 'vm-a',
      dataplane: 'crag',
      crag_kernel_version: 'v2',
      runtime: makeRuntime('vm-a'),
      fingerprint: {},
      claude: { account_uuid: 'acct-a', account_tier: 'max', has_access: true, expires_at: futureExp },
    },
    'vm-b': {
      id: 'vm-b',
      dataplane: 'crag',
      crag_kernel_version: 'v2',
      runtime: makeRuntime('vm-b'),
      fingerprint: {},
      claude: { account_uuid: 'acct-b', account_tier: 'max', has_access: true, expires_at: futureExp },
    },
    'vm-c': {
      id: 'vm-c',
      dataplane: 'crag',
      crag_kernel_version: 'v2',
      runtime: makeRuntime('vm-c'),
      fingerprint: {},
      claude: { account_uuid: 'acct-c', account_tier: 'max', has_access: true, expires_at: futureExp },
    },
    // Legacy slots: a persisted fingerprint keeps them off the 3-OS machine profile, so no session_id_seed
    // and the outbound session comes from `attemptEpoch` (the production shape for existing slots).
    'vm-d': {
      id: 'vm-d',
      dataplane: 'crag',
      crag_kernel_version: 'v2',
      runtime: makeRuntime('vm-d'),
      fingerprint: { device_id: 'd'.repeat(64) },
      claude: { account_uuid: 'acct-d', account_tier: 'max', has_access: true, expires_at: futureExp },
    },
    'vm-e': {
      id: 'vm-e',
      dataplane: 'crag',
      crag_kernel_version: 'v2',
      runtime: makeRuntime('vm-e'),
      fingerprint: { device_id: 'e'.repeat(64) },
      claude: { account_uuid: 'acct-e', account_tier: 'max', has_access: true, expires_at: futureExp },
    },
  }
  const healthObj = {
    ok: true,
    engine: 'rust',
    runtime_variant: 'crag-v2',
    ready_slots: 2,
    capabilities: ['generation_controls_v3', 'headless_claude_bridge_v1', 'prompt_append'],
  }
  for (const [id, vm] of Object.entries(vms)) {
    fs.writeFileSync(path.join(root, 'vms', `${id}.json`), JSON.stringify(vm))
    activateFixture(root, vm)
    rememberRustHealth({ vmId: id }, { ok: true, health: healthObj })
  }

  let routing = {
    compatibility: {
      crag_drop_foreign_thinking: 'foreign_only',
      official_cc_passthrough: true,
      crag_strict_passthrough: false,
    },
    failover: {},
    sticky: { enabled: true, outbound_session: 'passthrough' },
  }
  const routingFile = path.join(root, 'routing.json')
  fs.writeFileSync(routingFile, JSON.stringify(routing))

  const previousKernelBin = process.env.KIN_KERNEL_BIN
  process.env.KIN_KERNEL_BIN = '/bin/true'

  let nextAcquirePlan = {
    nodeId: 'vm-a',
    priorNodeKey: null,
    stickyGeneration: 1,
    resetGeneration: 0,
    stickyRebound: false,
  }
  let leaseSeq = 0
  const mockRt = {
    async acquireNode(params = {}) {
      const p = nextAcquirePlan
      return {
        lease_id: `lease-${++leaseSeq}`,
        lease_ttl_ms: 30_000,
        resolved_pool_id: params.originPoolId || '__default_claude__',
        selected_node: { node_type: 'claude_vm', node_id: p.nodeId, node_key: `claude_vm:${p.nodeId}` },
        stood_in: p.stood_in === true,
        prior_node_key: p.priorNodeKey,
        prior_generation: p.priorNodeKey ? 1 : 0,
        sticky_generation: p.stickyGeneration,
        reset_generation: p.resetGeneration,
        sticky_rebound: p.stickyRebound,
        explain: { affinity: { why: p.stickyRebound ? 'rebound' : 'sticky' } },
      }
    },
    async commitLease() {},
    async releaseLease() {},
  }

  const sticky = new StickyRouter({ dataDir: root, config: routing })
  const pool = new PoolScheduler({ projectRoot: root, stickyRouter: sticky, schedulerRuntime: mockRt })
  pool.resolveCandidateForNode = (node, meta = {}) => {
    const vm = vms[node.node_id]
    return {
      ok: true,
      vmId: vm.id,
      accountId: vm.claude.account_uuid,
      vm,
      model: meta.model,
      exec: { vmId: vm.id, homeDir: root, projectRoot: root, vm, workerStatus: healthObj },
      nodeKey: `claude_vm:${vm.id}`,
      leaseId: meta.leaseId || null,
      slotIndex: 0,
      stoodIn: meta.stoodIn === true,
      selectionReason: meta.explain?.affinity?.why || 'sticky',
      priorNodeKey: meta.priorNodeKey || null,
      priorGeneration: meta.priorGeneration || 0,
      stickyGeneration: meta.stickyGeneration || 0,
      resetGeneration: meta.resetGeneration || 0,
      stickyRebound: meta.stickyRebound === true,
      waitMs: 0,
      queueWaitMs: 0,
      schedulingMs: 0,
      release() {},
    }
  }
  const runner = new FailoverRunner({
    scheduler: pool,
    schedulerRuntime: mockRt,
    stickyRouter: sticky,
    config: { session_queue_timeout_ms: 2000 },
  })
  const thinkingDb = new DatabaseSync(':memory:')
  const thinkingStore = new ThinkingOwnerStore({ db: thinkingDb })
  const SIG_A = 'sig-acct-a-verified-0123456789abcdef0123456789'
  thinkingStore.record([{ type: 'thinking', thinking: 'plan A', signature: SIG_A }], 'acct-a')

  const capturedAttempts = []
  const finishedLogs = []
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
      finish: (_ctx, entry) => {
        finishedLogs.push(entry)
      },
    },
    stickyRouter: sticky,
    accountQuota: { ingestHeaders() {} },
    apiKeyStore: {},
    apiScheduler: {},
    apiEndpointStore: {},
    settings: { get: (_k, fb) => fb },
    stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
    routingConfigPath: routingFile,
    routingConfig: routing,
    groupsRepo: { rateMultiplier: () => 1 },
    thinkingOwners: thinkingStore,
    schedulerRuntime: mockRt,
    admitCragInference: () => null,
    failoverRunner: {
      run(opts) {
        return runner.run({
          ...opts,
          callAttempt: async (call) => {
            capturedAttempts.push({
              vmId: call.candidate.vmId,
              meta: call.attemptMeta,
              body: structuredClone(call.body),
            })
            return opts.callAttempt(call)
          },
        })
      },
    },
  })

  const callMsg = async (id, body, extraHeaders = {}) => {
    const req = Object.assign(new EventEmitter(), {
      id,
      url: '/v1/messages',
      method: 'POST',
      apiKeyKind: 'master',
      headers: {
        'user-agent': 'claude-cli/2.1.321 (external, cli)',
        'anthropic-version': '2023-06-01',
        'anthropic-dangerous-direct-browser-access': 'true',
        'anthropic-beta': 'claude-code-20250219',
        'x-app': 'cli',
        'x-claude-code-session-id': OFFICIAL_AGENT_SESSION,
        'x-stainless-lang': 'js',
        'x-stainless-os': 'Linux',
        'x-stainless-arch': 'x64',
        'x-stainless-runtime': 'node',
        'x-stainless-runtime-version': 'v24.3.0',
        'x-stainless-package-version': '0.128.0',
        'x-stainless-retry-count': '0',
        'x-stainless-timeout': '600',
        ...extraHeaders,
      },
      body,
    })
    const res = Object.assign(new EventEmitter(), {
      statusCode: 200,
      headersSent: false,
      writableEnded: false,
      chunks: [],
      setHeader() {},
      write(chunk) {
        this.chunks.push(String(chunk))
      },
      end() {
        this.writableEnded = true
      },
    })
    await handler.handleProtocol(req, res, 'anthropic.messages')
    return res
  }

  try {
    const turn1 = await callMsg('t1', { ...agentBody(), stream: false })
    assert.equal(
      turn1.statusCode,
      200,
      `${JSON.stringify(turn1.body)} attempts=${capturedAttempts.length} envs=${capturedEnvelopes.length}`,
    )
    const hopA = capturedAttempts[0]
    const envA = capturedEnvelopes[0]
    assert.equal(hopA.vmId, 'vm-a')
    assert.equal(hopA.meta.slotSwitched, false)
    const publicToolA = turn1.body.content.find((b) => b.type === 'tool_use')?.id
    assert.ok(publicToolA)
    assert.notEqual(envA.headers['x-claude-code-session-id'], OFFICIAL_AGENT_SESSION)

    // Turn 2 switches to Slot B with Slot A thinking prefill + thread + # userEmail + tool_use from A
    nextAcquirePlan = {
      nodeId: 'vm-b',
      priorNodeKey: 'claude_vm:vm-a',
      stickyGeneration: 2,
      resetGeneration: 0,
      stickyRebound: true,
    }
    nextToolToEmit = 'toolu_01SlotBIssued987654321098'
    const turn2Body = {
      ...agentBody(),
      stream: false,
      thread: { id: 'old-slot-a-thread' },
      messages: [
        { role: 'user', content: '<system-reminder>\n# userEmail\nold-a@example.com\n</system-reminder>\ncontinue' },
        {
          role: 'assistant',
          content: [
            { type: 'thinking', thinking: 'plan A', signature: SIG_A },
            { type: 'tool_use', id: publicToolA, name: 'Read', input: { file_path: 'a.js' }, extension: { slotA: 1 } },
          ],
        },
        { role: 'user', content: [{ type: 'tool_result', tool_use_id: publicToolA, content: 'ok' }] },
        {
          role: 'assistant',
          content: [
            { type: 'thinking', thinking: 'prefill from A', signature: SIG_A },
            { type: 'text', text: 'partial' },
          ],
        },
      ],
    }
    const turn2 = await callMsg('t2', turn2Body)
    assert.equal(turn2.statusCode, 200, JSON.stringify(turn2.body))
    const hopB = capturedAttempts[1]
    const envB = capturedEnvelopes[1]
    assert.equal(hopB.vmId, 'vm-b')
    assert.equal(hopB.meta.slotSwitched, true)
    assert.equal(hopB.meta.sessionPurified, true)
    assert.notEqual(envB.headers['x-claude-code-session-id'], envA.headers['x-claude-code-session-id'])
    assert.equal(envB.body.thread, undefined, 'old thread handle must be stripped on switch')
    const envBStr = JSON.stringify(envB.body)
    assert.equal(envBStr.includes(SIG_A), false, 'foreign thinking (incl. prefill) must be stripped on switch')
    assert.equal(envBStr.includes('old-a@example.com'), false, 'old # userEmail must be scrubbed on switch')
    assert.equal(envBStr.includes(publicToolA), false, 'Slot A toolu_* must be Feistel-remapped for Slot B')
    assert.equal(envB.body.messages[1].content[0].extension, undefined, 'old tool_use.extension must be stripped')
    const publicToolB = turn2.body.content.find((b) => b.type === 'tool_use')?.id
    assert.ok(publicToolB)

    // Turn 3 lands on Slot C with NO priorNodeKey (simulating expired sticky) -> toolIdOwners detects Slot B tool ID!
    nextAcquirePlan = {
      nodeId: 'vm-c',
      priorNodeKey: null,
      stickyGeneration: 1,
      resetGeneration: 0,
      stickyRebound: false,
    }
    const turn3Body = {
      ...agentBody(),
      stream: false,
      messages: [
        { role: 'user', content: 'next step' },
        {
          role: 'assistant',
          content: [{ type: 'tool_use', id: publicToolB, name: 'Read', input: { file_path: 'b.js' } }],
        },
        { role: 'user', content: [{ type: 'tool_result', tool_use_id: publicToolB, content: 'done' }] },
      ],
    }
    const turn3 = await callMsg('t3', turn3Body)
    assert.equal(turn3.statusCode, 200, JSON.stringify(turn3.body))
    const hopC = capturedAttempts[2]
    const envC = capturedEnvelopes[2]
    assert.equal(hopC.vmId, 'vm-c')
    assert.equal(hopC.meta.slotSwitched, true, 'public-space toolIdOwners must detect Slot B tool ID on Slot C')
    assert.equal(JSON.stringify(envC.body).includes(publicToolB), false, 'Slot B tool ID must be remapped for Slot C')

    // Turn 4: manual sticky reset bumps reset_generation -> landing back on vm-c MUST rotate outboundSessionId
    nextAcquirePlan = {
      nodeId: 'vm-c',
      priorNodeKey: null,
      stickyGeneration: 1,
      resetGeneration: 1,
      stickyRebound: false,
    }
    resetSlotSessionState({ sessionId: OFFICIAL_AGENT_SESSION })
    const turn4 = await callMsg('t4', { ...agentBody(), stream: false })
    assert.equal(turn4.statusCode, 200)
    const envCReset = capturedEnvelopes[3]
    assert.notEqual(
      envCReset.headers['x-claude-code-session-id'],
      envC.headers['x-claude-code-session-id'],
      'reset_generation bump must rotate session ID on same VM',
    )

    // Turn 5: crag_strict_passthrough: true disables all body/header/thinking/purify/machine-profile rewrites
    routing.compatibility.crag_strict_passthrough = true
    fs.writeFileSync(routingFile, JSON.stringify(routing))
    nextAcquirePlan = {
      nodeId: 'vm-b',
      priorNodeKey: 'claude_vm:vm-a',
      stickyGeneration: 2,
      resetGeneration: 0,
      stickyRebound: true,
    }
    const turn5 = await callMsg('t5', {
      ...agentBody(),
      stream: false,
      messages: [
        { role: 'user', content: 'strict check' },
        {
          role: 'assistant',
          content: [
            { type: 'thinking', thinking: 'keep verbatim', signature: SIG_A },
            { type: 'tool_use', id: publicToolA, name: 'Read', input: {} },
          ],
        },
        { role: 'user', content: [{ type: 'tool_result', tool_use_id: publicToolA, content: 'ok' }] },
      ],
    })
    assert.equal(turn5.statusCode, 200)
    const hopStrict = capturedAttempts[4]
    const envStrict = capturedEnvelopes[4]
    assert.equal(
      envStrict.headers['x-claude-code-session-id'],
      OFFICIAL_AGENT_SESSION,
      'strictPassthrough must keep caller session verbatim',
    )
    assert.equal(hopStrict.meta.slotSwitched, false)
    assert.equal(hopStrict.meta.sessionPurified, false)
    assert.equal(JSON.stringify(envStrict.body).includes(SIG_A), true, 'strictPassthrough must not strip thinking')
    assert.equal(
      JSON.stringify(envStrict.body).includes(publicToolA),
      true,
      'strictPassthrough must not rewrite toolu_*',
    )

    // Production shape: legacy slots + `rebuild`. The outbound session shown in the request log must come
    // from (caller session, slot) only — never from the attempt's wall clock or number — so repeated
    // switched turns on one slot reuse one ID.
    routing.compatibility.crag_strict_passthrough = false
    routing.sticky.outbound_session = 'rebuild'
    fs.writeFileSync(routingFile, JSON.stringify(routing))
    const legacyTurn = async (id, plan, body) => {
      nextAcquirePlan = { priorNodeKey: null, stickyGeneration: 1, resetGeneration: 0, stickyRebound: false, ...plan }
      const before = capturedAttempts.length
      const loggedBefore = finishedLogs.length
      const res = await callMsg(id, body)
      assert.equal(res.statusCode, 200, JSON.stringify(res.body))
      assert.equal(capturedAttempts.length, before + 1)
      res.emit('finish') // the request log persists on the response's 'finish'
      assert.equal(finishedLogs.length, loggedBefore + 1)
      const sessionId = finishedLogs[loggedBefore].outbound_session_id
      assert.ok(sessionId, `${id}: the request log must carry the outbound session id`)
      return { hop: capturedAttempts[before], sessionId, res }
    }
    const historyWith = (toolId) => ({
      ...agentBody(),
      stream: false,
      messages: [
        { role: 'user', content: 'next step' },
        { role: 'assistant', content: [{ type: 'tool_use', id: toolId, name: 'Read', input: { file_path: 'x.js' } }] },
        { role: 'user', content: [{ type: 'tool_result', tool_use_id: toolId, content: 'done' }] },
      ],
    })
    const home = { nodeId: 'vm-d', priorNodeKey: 'claude_vm:vm-d' }

    const home1 = await legacyTurn('l1', { nodeId: 'vm-d' }, { ...agentBody(), stream: false })
    assert.equal(home1.hop.meta.slotSwitched, false)
    assert.notEqual(home1.sessionId, OFFICIAL_AGENT_SESSION, 'rebuild mode never forwards the caller session verbatim')

    // The session spills to vm-e as a stand-in, twice in a row.
    nextToolToEmit = 'toolu_01SlotEIssued555555555555'
    const standIn = {
      nodeId: 'vm-e',
      priorNodeKey: 'claude_vm:vm-d',
      stickyGeneration: 2,
      stickyRebound: true,
      stood_in: true,
    }
    const spill1 = await legacyTurn('l2', standIn, { ...agentBody(), stream: false })
    const spill2 = await legacyTurn('l3', standIn, { ...agentBody(), stream: false })
    assert.equal(spill1.hop.meta.slotSwitched, true)
    assert.equal(spill2.hop.meta.slotSwitched, true)
    assert.equal(spill2.sessionId, spill1.sessionId, 'consecutive stand-in turns must keep one outbound session')
    assert.notEqual(spill1.sessionId, home1.sessionId, 'another slot must not share the home slot session')
    const publicToolE = spill1.res.body.content.find((b) => b.type === 'tool_use')?.id
    assert.ok(publicToolE)

    // Back on the home slot, with vm-e's tool id in the history (foreign tool ids force slotSwitched on every
    // later turn of this conversation): the home slot keeps the session it already had.
    nextToolToEmit = 'toolu_01SlotDIssued777777777777'
    const back1 = await legacyTurn('l4', home, historyWith(publicToolE))
    const back2 = await legacyTurn('l5', home, historyWith(publicToolE))
    assert.equal(back1.hop.meta.slotSwitched, true)
    assert.equal(back2.hop.meta.slotSwitched, true)
    assert.equal(back1.sessionId, home1.sessionId, 'returning to the home slot must restore its session')
    assert.equal(back2.sessionId, back1.sessionId, 'repeated switched turns on one slot must keep one session')

    // The same slot gets another login: the old account's session id must not follow it, with or without
    // foreign tool ids in the history, and the new account keeps one id either way.
    vms['vm-d'].claude.account_uuid = 'acct-d2'
    const swapPlain = await legacyTurn('l6', home, { ...agentBody(), stream: false })
    const swapTools = await legacyTurn('l7', home, historyWith(publicToolE))
    assert.equal(swapPlain.hop.meta.slotSwitched, false)
    assert.equal(swapTools.hop.meta.slotSwitched, true)
    assert.notEqual(swapPlain.sessionId, home1.sessionId, 'a new login on the same slot must get its own session')
    assert.equal(swapTools.sessionId, swapPlain.sessionId, 'one account keeps one session whatever the history holds')
    vms['vm-d'].claude.account_uuid = 'acct-d'
    const swapBack = await legacyTurn('l8', home, historyWith(publicToolE))
    assert.equal(swapBack.sessionId, home1.sessionId, 'returning to the original login restores its session')

    // A reset_generation bump on the same slot still rotates the session.
    const reset = await legacyTurn('l9', { ...home, resetGeneration: 1 }, historyWith(publicToolE))
    assert.notEqual(reset.sessionId, back1.sessionId, 'reset_generation bump must rotate the session on the same slot')
  } finally {
    if (previousKernelBin === undefined) delete process.env.KIN_KERNEL_BIN
    else process.env.KIN_KERNEL_BIN = previousKernelBin
    clearRustHealthCache()
    thinkingDb.close()
    sticky.db?.close?.()
    fs.rmSync(root, { recursive: true, force: true })
  }
})
