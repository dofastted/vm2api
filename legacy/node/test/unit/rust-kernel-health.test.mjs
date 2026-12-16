import test from 'node:test'
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { EventEmitter } from 'node:events'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  dispatchRustAgentSession,
  extractAgentSessionTerminalUsage,
  toPublicKernelHealth,
  rustKernelBusy,
  rustKernelReachable,
  rustKernelNeedsRestart,
} from '../../src/lib/transport/rust-kernel-client.mjs'
import { createSchedulerClient } from '../../src/lib/transport/scheduler-client.mjs'
import {
  createHandleAgentSessions,
  deriveScopedKernelSessionId,
} from '../../src/lib/protocol/handle-agent-sessions.mjs'
import { createDailySessionGate } from '../../src/lib/pool/daily-session-gate.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { createSchedulerRuntime } from '../../src/lib/scheduler/scheduler-runtime.mjs'
import { createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'

const __dirname = path.dirname(fileURLToPath(import.meta.url))
const REPO_ROOT = path.resolve(__dirname, '../../../..')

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

function resolveGatewayBin() {
  for (const candidate of [
    process.env.KIN_GATEWAY_BIN,
    path.join(REPO_ROOT, 'bin', process.platform === 'win32' ? 'kin-gateway.exe' : 'kin-gateway'),
    path.join(REPO_ROOT, 'scheduler', 'target', 'release', 'kin-gateway'),
  ]) {
    if (candidate && fs.existsSync(candidate)) return candidate
  }
  return null
}

function getFreeTcpPort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer()
    srv.once('error', reject)
    srv.listen(0, '127.0.0.1', () => {
      const { port } = srv.address()
      srv.close(() => resolve(port))
    })
  })
}

test('toPublicKernelHealth keeps wrap cli-hop slot fields', () => {
  const out = toPublicKernelHealth(
    {
      ok: true,
      status: 200,
      engine: 'rust',
      provider: 'local_cli',
      worker_version: 'wrap-1',
      ready_slots: 20,
      cli_pid: 4412,
    },
    'rust',
  )
  assert.equal(out.reachable, true)
  assert.equal(out.process_up, true)
  assert.equal(out.provider, 'local_cli')
  assert.equal(out.ready_slots, 20)
  assert.equal(out.cli_pid, 4412)
  assert.equal(out.worker_version, 'wrap-1')
  assert.equal(out.error_code, null)
})

test('toPublicKernelHealth treats kernel-up/zero-slots as not reachable', () => {
  const out = toPublicKernelHealth(
    {
      ok: true,
      status: 200,
      engine: 'rust',
      provider: 'local_cli',
      ready_slots: 0,
      cli_pid: 12,
    },
    'rust',
  )
  assert.equal(out.process_up, true)
  assert.equal(out.reachable, false)
  assert.equal(out.ready_slots, 0)
  assert.equal(out.error_code, 'rust_worker_unavailable')
})

test('rustKernelBusy is slot-full with a live CLI, not unreachable', () => {
  const busy = {
    ok: true,
    status: 200,
    engine: 'rust',
    ready_slots: 0,
    cli_pid: 12,
  }
  assert.equal(rustKernelBusy(busy), true)
  assert.equal(rustKernelReachable(busy), false)
  const wedged = { ok: true, engine: 'rust', ready_slots: 0, worker_version: 'fixture' }
  assert.equal(rustKernelBusy(wedged), false)
  assert.equal(rustKernelReachable(wedged), false)
  const ready = { ok: true, engine: 'rust', ready_slots: 2, cli_pid: 12 }
  assert.equal(rustKernelBusy(ready), false)
  assert.equal(rustKernelReachable(ready), true)
})

test('kernel recovery states: restarting its CLI is busy, a spent restart budget is dead', () => {
  const recovering = {
    ok: true,
    status: 200,
    engine: 'rust',
    healthy: true,
    recovering: true,
    ready_slots: 0,
    cli_pid: 0,
  }
  assert.equal(rustKernelBusy(recovering), true)
  assert.equal(rustKernelReachable(recovering), false)
  const gaveUp = { ok: true, status: 200, engine: 'rust', healthy: false, ready_slots: 0, cli_pid: 0 }
  assert.equal(rustKernelBusy(gaveUp), false)
  assert.equal(rustKernelReachable(gaveUp), false)
  assert.equal(rustKernelNeedsRestart(gaveUp), true)
  // Closed slots are handled inside the kernel; the remaining ones still serve.
  const partlyClosed = {
    ok: true,
    status: 200,
    engine: 'rust',
    healthy: true,
    ready_slots: 3,
    closed_slots: 2,
    cli_pid: 12,
  }
  assert.equal(rustKernelReachable(partlyClosed), true)
  assert.equal(rustKernelNeedsRestart(partlyClosed), false)
  assert.equal(rustKernelNeedsRestart(null), true)
})

test('toPublicKernelHealth leaves Go hop slot fields null', () => {
  const out = toPublicKernelHealth({ ok: true, status: 200, engine: 'go', worker_version: 'go-1' }, 'go')
  assert.equal(out.reachable, true)
  assert.equal(out.provider, null)
  assert.equal(out.ready_slots, null)
  assert.equal(out.cli_pid, null)
  assert.equal(out.worker_version, 'go-1')
})

function makeAgentRes() {
  const res = new EventEmitter()
  res.statusCode = 200
  res.headers = {}
  res.headersSent = false
  res.writableEnded = false
  res.destroyed = false
  res.closed = false
  res.chunks = []
  res.setHeader = (k, v) => {
    res.headers[String(k).toLowerCase()] = v
  }
  res.writeHead = (status, headers = {}) => {
    res.statusCode = status
    res.headersSent = true
    for (const [k, v] of Object.entries(headers)) res.headers[String(k).toLowerCase()] = v
  }
  res.write = (chunk) => {
    res.chunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk))
    return true
  }
  res.end = (chunk) => {
    if (chunk !== undefined) res.write(chunk)
    res.headersSent = true
    res.writableEnded = true
    res.emit('finish')
  }
  return res
}

function makeAgentReq({ headers = {}, apiKeyKind = 'managed', apiKeyRecord = null, signal = null } = {}) {
  const req = new EventEmitter()
  req.headers = headers
  req.apiKeyKind = apiKeyKind
  req.apiKeyRecord = apiKeyRecord
  if (signal) req.signal = signal
  return req
}

function writeJsonRes(res, status, body) {
  res.writeHead(status, { 'content-type': 'application/json' })
  res.end(JSON.stringify(body))
}

async function startMockCragSlot(t, root, id, { handler }) {
  const slotDir = path.join(root, id)
  const homeDir = path.join(slotDir, 'cli-home')
  const runDir = path.join(slotDir, 'run')
  fs.mkdirSync(homeDir, { recursive: true })
  fs.mkdirSync(runDir, { recursive: true })
  const token = `tok-${id}`
  fs.writeFileSync(path.join(runDir, 'internal.token'), `${token}\n`, { mode: 0o600 })
  const sockPath = path.join(runDir, 'kernel.sock')
  const requests = []
  const cancels = []
  const server = http.createServer((req, res) => {
    const chunks = []
    req.on('data', (c) => chunks.push(c))
    req.on('end', () => {
      const parsed = JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}')
      if (req.url === '/internal/v1/cancel') {
        cancels.push({ token: req.headers['x-kin-internal-token'], body: parsed })
        res.writeHead(200, { 'content-type': 'application/json' })
        res.end(JSON.stringify({ ok: true, cancelled: true }))
        return
      }
      requests.push({
        method: req.method,
        url: req.url,
        token: req.headers['x-kin-internal-token'],
        sessionHeader: req.headers['x-claude-code-session-id'],
        tenantHeader: req.headers['x-tenant-id'],
        body: parsed,
      })
      handler(req, res, parsed)
    })
  })
  await new Promise((resolve) => server.listen(sockPath, resolve))
  t.after(() => new Promise((resolve) => server.close(resolve)))
  return { id, homeDir, runDir, sockPath, token, requests, cancels }
}

test('extractAgentSessionTerminalUsage parses top-level usage and modelUsage fallback', () => {
  const direct = extractAgentSessionTerminalUsage(
    {
      type: 'result',
      subtype: 'success',
      session_id: 'sess-1',
      model: 'claude-sonnet-4-6',
      usage: {
        input_tokens: 120,
        output_tokens: 45,
        cache_read_input_tokens: 800,
        cache_creation_input_tokens: 50,
      },
      total_cost_usd: 0.0125,
    },
    null,
  )
  assert.deepEqual(direct.usage, {
    input_tokens: 120,
    output_tokens: 45,
    cache_read_input_tokens: 800,
    cache_creation_input_tokens: 50,
  })
  assert.equal(direct.model, 'claude-sonnet-4-6')
  assert.equal(direct.officialCost, 0.0125)
  assert.equal(direct.isError, false)

  const fromModelUsage = extractAgentSessionTerminalUsage(
    {
      type: 'result',
      subtype: 'success',
      modelUsage: {
        'claude-opus-4-6': {
          inputTokens: 200,
          outputTokens: 100,
          cacheReadInputTokens: 300,
          cacheCreationInputTokens: 25,
          costUSD: 0.042,
        },
      },
    },
    null,
  )
  assert.deepEqual(fromModelUsage.usage, {
    input_tokens: 200,
    output_tokens: 100,
    cache_read_input_tokens: 300,
    cache_creation_input_tokens: 25,
  })
  assert.equal(fromModelUsage.model, 'claude-opus-4-6')
  assert.equal(fromModelUsage.officialCost, 0.042)
})

test('POST /v1/agent/sessions is default-open for Claude-eligible keys and CRAG v2 slots while enforcing opt-out 403, session_id stickiness, cancel passthrough, and terminal billing', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'k-ag-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))

  let hangRelease = null
  const slotA = await startMockCragSlot(t, root, 'vm-a', {
    handler(_req, res, body) {
      if (body.prompt === 'hang-cancel') {
        res.writeHead(200, {
          'content-type': 'application/x-ndjson; charset=utf-8',
          'x-claude-code-session-id': body.session_id,
        })
        res.write(`${JSON.stringify({ type: 'system', subtype: 'init', session_id: body.session_id })}\n`)
        hangRelease = () => {
          if (!res.writableEnded) res.end()
        }
        return
      }
      if (body.stream === false) {
        res.writeHead(200, {
          'content-type': 'application/json',
          'x-claude-code-session-id': body.session_id,
        })
        res.end(
          JSON.stringify({
            session_id: body.session_id,
            result: {
              type: 'result',
              subtype: 'success',
              modelUsage: {
                'claude-sonnet-4-6': {
                  inputTokens: 50,
                  outputTokens: 20,
                  cacheReadInputTokens: 10,
                  cacheCreationInputTokens: 5,
                  costUSD: 0.0033,
                },
              },
            },
            events: [],
          }),
        )
        return
      }
      res.writeHead(200, {
        'content-type': 'application/x-ndjson; charset=utf-8',
        'x-claude-code-session-id': body.session_id,
      })
      res.write(
        `${JSON.stringify({ type: 'assistant', message: { model: 'claude-sonnet-4-6', content: [{ type: 'text', text: 'hi from vm-a' }] } })}\n`,
      )
      res.write(
        `${JSON.stringify({
          type: 'result',
          subtype: 'success',
          session_id: body.session_id,
          usage: {
            input_tokens: 111,
            output_tokens: 44,
            cache_read_input_tokens: 222,
            cache_creation_input_tokens: 33,
          },
          total_cost_usd: 0.018,
        })}\n`,
      )
      res.end()
    },
  })
  const slotB = await startMockCragSlot(t, root, 'vm-b', {
    handler(_req, res, body) {
      res.writeHead(200, {
        'content-type': 'application/x-ndjson; charset=utf-8',
        'x-claude-code-session-id': body.session_id,
      })
      res.write(
        `${JSON.stringify({
          type: 'result',
          subtype: 'success',
          session_id: body.session_id,
          model: 'claude-sonnet-4-6',
          usage: { input_tokens: 10, output_tokens: 5 },
          total_cost_usd: 0.001,
        })}\n`,
      )
      res.end()
    },
  })
  t.after(() => hangRelease?.())

  const usageCalls = []
  const finishedLogs = []
  let acquireCount = 0
  let releaseCount = 0
  const apiKeyStore = {
    acquire: () => {
      acquireCount += 1
      return { ok: true }
    },
    release: () => {
      releaseCount += 1
    },
    recordUsage: (key, usage, opts) => {
      usageCalls.push({ keyId: key.id, usage, opts })
    },
  }
  const requestLog = {
    start: () => ({ request_id: `req-${finishedLogs.length + 1}` }),
    finish: (_ctx, bag) => finishedLogs.push(bag),
  }

  const execById = new Map([
    ['vm-a', { vmId: 'vm-a', homeDir: slotA.homeDir, vm: { id: 'vm-a', dataplane: 'crag' } }],
    ['vm-b', { vmId: 'vm-b', homeDir: slotB.homeDir, vm: { id: 'vm-b', dataplane: 'crag' } }],
  ])
  let activeVms = [
    { id: 'vm-a', platform: 'anthropic', dataplane: 'crag', status: 'running' },
    { id: 'vm-b', platform: 'anthropic', dataplane: 'crag', status: 'running' },
  ]
  const routing = {
    inference: { engine: 'rust', dataplane: 'crag', crag_kernel_version: 'v2' },
  }
  const schedulerRuntime = createMockSchedulerRuntime({
    listNodes: () =>
      activeVms.map((v) => ({
        ...v,
        node_type: 'claude_vm',
        node_id: v.id,
        node_key: `claude_vm:${v.id}`,
        maxConcurrency: 2,
      })),
  })

  let nextBody = null
  const { handleAgentSessions } = createHandleAgentSessions({
    json: writeJsonRes,
    readBody: async () => nextBody,
    requireAuth: () => true,
    cfg: { paths: { project: root }, limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 10_000 } },
    requestLog,
    apiKeyStore,
    schedulerRuntime,
    getRoutingConfig: () => routing,
    listVms: () => activeVms,
    slotExec: (_root, vm) => execById.get(vm.id),
    dispatchAgentSession: (opts) => dispatchRustAgentSession({ ...opts, checkAdmission: () => null }),
    env: {},
  })

  // 1. Explicitly opted-out API key (or globally disabled) is DENIED 403.
  {
    nextBody = { prompt: 'hello' }
    const req = makeAgentReq({
      apiKeyRecord: { id: 'key-opted-out', group_type: 'all', allow_agent_sessions: false },
    })
    const res = makeAgentRes()
    await handleAgentSessions(req, res)
    assert.equal(res.statusCode, 403)
    const payload = JSON.parse(Buffer.concat(res.chunks).toString('utf8'))
    assert.equal(payload.error.code, 'agent_sessions_forbidden')
    assert.equal(slotA.requests.length, 0)
    assert.equal(slotB.requests.length, 0)
  }

  // 2. Caller with ONLY explicitly opted-out co_located_256m slots is DENIED 403.
  {
    const saved = activeVms
    activeVms = [
      { id: 'vm-a', platform: 'anthropic', dataplane: 'crag', status: 'running', shm_profile: 'co_located_256m' },
      { id: 'vm-b', platform: 'anthropic', dataplane: 'crag', status: 'running', native_multisession: false },
    ]
    nextBody = { prompt: 'hello' }
    const req = makeAgentReq({ apiKeyRecord: { id: 'key-ordinary', group_type: 'all' } })
    const res = makeAgentRes()
    await handleAgentSessions(req, res)
    activeVms = saved
    assert.equal(res.statusCode, 403)
    const payload = JSON.parse(Buffer.concat(res.chunks).toString('utf8'))
    assert.equal(payload.error.code, 'native_multisession_required')
  }

  // 3. Ordinary key (no allowlist) + default CRAG v2 slot (no explicit shm_profile): Turn 1 streams, bills terminal result, and binds Rust sticky session_id.
  let boundSlotId = null
  {
    nextBody = { session_id: 'sess-sticky-1', prompt: 'turn 1', stream: true }
    const req = makeAgentReq({
      apiKeyRecord: { id: 'key-allowed', group_type: 'all', _authProjection: { groupRateMultiplier: 1.5 } },
    })
    const res = makeAgentRes()
    await handleAgentSessions(req, res)
    assert.equal(res.statusCode, 200)
    assert.equal(res.headers['x-claude-code-session-id'], 'sess-sticky-1')
    const expectedKernelSid = deriveScopedKernelSessionId('managed:key-allowed', 'sess-sticky-1')
    const stickyList = await schedulerRuntime.querySticky({ session_id: expectedKernelSid })
    boundSlotId = stickyList.items[0]?.node_key
    assert.equal(boundSlotId, 'claude_vm:vm-a')
    assert.equal(schedulerRuntime.inflightCount(), 0)
    assert.equal(slotA.requests.length, 1)
    assert.equal(slotA.requests[0].token, 'tok-vm-a')
    assert.equal(slotA.requests[0].tenantHeader, 'managed:key-allowed')
    assert.match(slotA.requests[0].body.session_id, /^ks_[a-f0-9]{48}$/)
    assert.notEqual(slotA.requests[0].body.session_id, 'sess-sticky-1')
    assert.equal(slotA.requests[0].sessionHeader, slotA.requests[0].body.session_id)
    assert.equal(usageCalls.length, 1)
    assert.equal(usageCalls[0].keyId, 'key-allowed')
    assert.deepEqual(usageCalls[0].usage, {
      input_tokens: 111,
      output_tokens: 44,
      cache_read_input_tokens: 222,
      cache_creation_input_tokens: 33,
    })
    assert.equal(usageCalls[0].opts.model, 'claude-sonnet-4-6')
    assert.equal(usageCalls[0].opts.rateMultiplier, 1.5)
    assert.equal(usageCalls[0].opts.officialCost, 0.018)
    assert.equal(finishedLogs.at(-1).final_state, 'verified')
    assert.equal(finishedLogs.at(-1).vm_id, 'vm-a')
  }

  // 4. Turn 2 with the same session_id stays sticky to vm-a via Rust stickiness even when vm-a has active load while vm-b is idle.
  {
    const held = schedulerRuntime.holdSlot('claude_vm:vm-a')
    nextBody = { session_id: 'sess-sticky-1', prompt: 'turn 2', stream: false }
    const req = makeAgentReq({ apiKeyRecord: { id: 'key-allowed', group_type: 'all' } })
    const res = makeAgentRes()
    await handleAgentSessions(req, res)
    held.release()
    assert.equal(schedulerRuntime.inflightCount(), 0)
    assert.equal(res.statusCode, 200)
    assert.equal(res.headers['x-claude-code-session-id'], 'sess-sticky-1')
    assert.equal(JSON.parse(Buffer.concat(res.chunks).toString('utf8')).session_id, 'sess-sticky-1')
    assert.equal(slotA.requests.length, 2)
    assert.equal(slotA.requests[1].body.session_id, slotA.requests[0].body.session_id)
    assert.equal(slotB.requests.length, 0)
    assert.equal(usageCalls.length, 2)
    assert.equal(usageCalls[1].opts.officialCost, 0.0033)
    assert.equal(usageCalls[1].usage.input_tokens, 50)
  }

  // 5. Client abort / cancellation mid-stream destroys upstream socket, fires POST /internal/v1/cancel, releases Rust lease, and does not bill.
  {
    const abortCtrl = new AbortController()
    nextBody = { session_id: 'sess-sticky-1', prompt: 'hang-cancel', stream: true }
    const req = makeAgentReq({
      apiKeyRecord: { id: 'key-allowed', group_type: 'all' },
      signal: abortCtrl.signal,
    })
    const res = makeAgentRes()
    const origWrite = res.write.bind(res)
    res.write = (chunk) => {
      const ok = origWrite(chunk)
      if (!abortCtrl.signal.aborted) {
        setTimeout(() => abortCtrl.abort(new Error('client_cancelled')), 15)
      }
      return ok
    }
    await handleAgentSessions(req, res)
    // Wait briefly for the async /internal/v1/cancel POST to arrive at mock slotA.
    const deadline = Date.now() + 2000
    while (slotA.cancels.length === 0 && Date.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, 15))
    }
    assert.equal(slotA.cancels.length, 1)
    assert.equal(slotA.cancels[0].token, 'tok-vm-a')
    assert.equal(slotA.cancels[0].body.session_id, slotA.requests[0].body.session_id)
    assert.notEqual(slotA.cancels[0].body.session_id, 'sess-sticky-1')
    assert.ok(slotA.cancels[0].body.request_id)
    assert.equal(usageCalls.length, 2, 'cancelled turn without terminal result must not bill')
    assert.equal(finishedLogs.at(-1).final_state, 'cancelled')
    assert.equal(acquireCount, releaseCount, 'managed key slot must always be released')
    assert.equal(schedulerRuntime.inflightCount(), 0, 'cancelled turn must always release Rust lease')
  }

  // 6. Cross-tenant isolation: another allowlisted key submitting the exact same session_id on the
  //    same slot gets a distinct tenant-bound kernel session_id and cannot resume or cancel key-allowed.
  //    Nested `body` envelopes cannot smuggle an unscoped `session_id` or `model` into CRAG.
  {
    const saved = activeVms
    activeVms = [saved[0]]
    nextBody = {
      session_id: 'sess-sticky-1',
      prompt: 'other key turn',
      stream: false,
      body: { session_id: slotA.requests[0].body.session_id, model: 'claude-opus-4-6', prompt: 'smuggled' },
    }
    const req = makeAgentReq({ apiKeyRecord: { id: 'key-other', group_type: 'all' } })
    const res = makeAgentRes()
    await handleAgentSessions(req, res)
    assert.equal(res.statusCode, 200)
    assert.equal(res.headers['x-claude-code-session-id'], 'sess-sticky-1')
    assert.equal(JSON.parse(Buffer.concat(res.chunks).toString('utf8')).session_id, 'sess-sticky-1')
    const otherReq = slotA.requests.at(-1)
    assert.equal(otherReq.tenantHeader, 'managed:key-other')
    assert.equal(otherReq.body.body, undefined)
    assert.match(otherReq.body.session_id, /^ks_[a-f0-9]{48}$/)
    assert.notEqual(otherReq.body.session_id, slotA.requests[0].body.session_id)

    const abortCtrl = new AbortController()
    nextBody = { session_id: 'sess-sticky-1', prompt: 'hang-cancel', stream: true }
    const reqCancel = makeAgentReq({
      apiKeyRecord: { id: 'key-other', group_type: 'all' },
      signal: abortCtrl.signal,
    })
    const resCancel = makeAgentRes()
    const origWrite = resCancel.write.bind(resCancel)
    resCancel.write = (chunk) => {
      const ok = origWrite(chunk)
      if (!abortCtrl.signal.aborted) {
        setTimeout(() => abortCtrl.abort(new Error('other_key_cancel')), 15)
      }
      return ok
    }
    await handleAgentSessions(reqCancel, resCancel)
    const deadline = Date.now() + 2000
    while (slotA.cancels.length < 2 && Date.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, 15))
    }
    activeVms = saved
    assert.equal(slotA.cancels.length, 2)
    assert.equal(slotA.cancels[1].body.session_id, otherReq.body.session_id)
    assert.notEqual(slotA.cancels[1].body.session_id, slotA.requests[0].body.session_id)
  }

  // 7. Model-restricted key or slot fails closed when request omits `model`.
  {
    nextBody = { prompt: 'missing model' }
    const req = makeAgentReq({
      apiKeyRecord: { id: 'key-allowed', group_type: 'all', allowed_models: ['claude-haiku-4-5'] },
    })
    const res = makeAgentRes()
    await handleAgentSessions(req, res)
    assert.equal(res.statusCode, 400)
    const payload = JSON.parse(Buffer.concat(res.chunks).toString('utf8'))
    assert.equal(payload.error.code, 'api_key_model_not_allowed')

    const saved = activeVms
    activeVms = [
      {
        id: 'vm-a',
        platform: 'anthropic',
        dataplane: 'crag',
        status: 'running',
        shm_profile: 'native_multisession',
        policy: { allowed_models: ['claude-haiku-4-5'] },
      },
    ]
    const req2 = makeAgentReq({ apiKeyRecord: { id: 'key-allowed', group_type: 'all' } })
    const res2 = makeAgentRes()
    await handleAgentSessions(req2, res2)
    activeVms = saved
    // Non-diagnostic client boundary: an internal 503 is rewritten to 429 (rewriteClient503To429, #2275).
    assert.equal(res2.statusCode, 429)
    const payload2 = JSON.parse(Buffer.concat(res2.chunks).toString('utf8'))
    assert.equal(payload2.error.code, 'agent_session_slot_unavailable')
  }
})

function makeHarness(root, slot, timeoutMs = 1000, extraDeps = {}) {
  let nextBody = null
  const logs = []
  const billing = []
  const vm = {
    id: 'vm-a',
    platform: 'anthropic',
    dataplane: 'crag',
    status: 'running',
    shm_profile: 'native_multisession',
  }
  const schedulerRuntime =
    extraDeps.schedulerRuntime ??
    createMockSchedulerRuntime({
      listNodes: () => [
        {
          ...vm,
          node_type: 'claude_vm',
          node_id: vm.id,
          node_key: `claude_vm:${vm.id}`,
          maxConcurrency: 4,
        },
      ],
    })
  const { handleAgentSessions } = createHandleAgentSessions({
    json: writeJsonRes,
    readBody: async () => nextBody,
    requireAuth: () => true,
    cfg: { paths: { project: root }, limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: timeoutMs } },
    requestLog: { start: () => ({ request_id: 'probe-' + Math.random() }), finish: (_ctx, bag) => logs.push(bag) },
    schedulerRuntime,
    apiKeyStore: { acquire: () => ({ ok: true }), release: () => {}, recordUsage: (...args) => billing.push(args) },
    getRoutingConfig: () => ({
      inference: { engine: 'rust', dataplane: 'crag', crag_kernel_version: 'v2' },
      agent_sessions: { allowed_key_ids: ['key-allowed'] },
    }),
    listVms: () => [vm],
    slotExec: () => ({ vmId: vm.id, homeDir: slot.homeDir, vm }),
    dispatchAgentSession: (opts) => dispatchRustAgentSession({ ...opts, checkAdmission: () => null }),
    env: {},
    ...extraDeps,
  })
  return {
    logs,
    billing,
    async request(
      body,
      signal = null,
      configureResponse = null,
      apiKeyRecord = { id: 'key-allowed', group_type: 'all' },
    ) {
      nextBody = body
      const res = makeAgentRes()
      configureResponse?.(res)
      await handleAgentSessions(makeAgentReq({ apiKeyRecord, signal }), res)
      return res
    },
  }
}
function temp(t) {
  const r = fs.mkdtempSync(path.join(os.tmpdir(), 'ag-rv-'))
  t.after(() => fs.rmSync(r, { recursive: true, force: true }))
  return r
}

test('stream-returned session_id should resume the same kernel session', async (t) => {
  const root = temp(t)
  const slot = await startMockCragSlot(t, root, 'vm-a', {
    handler(_q, r, b) {
      r.writeHead(200, { 'content-type': 'application/x-ndjson', 'x-claude-code-session-id': b.session_id })
      r.end(
        JSON.stringify({
          type: 'result',
          subtype: 'success',
          session_id: b.session_id,
          usage: { input_tokens: 1, output_tokens: 1 },
          total_cost_usd: 0.001,
        }) + '\n',
      )
    },
  })
  const h = makeHarness(root, slot)
  const first = await h.request({ session_id: 'public-session', prompt: 'hello' })
  const returned = JSON.parse(Buffer.concat(first.chunks).toString()).session_id
  const second = await h.request({ session_id: returned, prompt: 'continue' })
  assert.equal(first.headers['x-claude-code-session-id'], returned)
  assert.equal(
    slot.requests[1].body.session_id,
    slot.requests[0].body.session_id,
    'following the streamed session ID must not rehash into a different session',
  )
})

test('configured upstream timeout should remain active after headers', async (t) => {
  const root = temp(t)
  let terminateResponse
  const slot = await startMockCragSlot(t, root, 'vm-a', {
    handler(_q, r, b) {
      r.writeHead(200, { 'content-type': 'application/x-ndjson' })
      r.write(JSON.stringify({ type: 'system', subtype: 'init', session_id: b.session_id }) + '\n')
      terminateResponse = () => r.end()
    },
  })
  const h = makeHarness(root, slot, 60)
  const ctrl = new AbortController()
  let finished = false
  const pending = h.request({ prompt: 'hang' }, ctrl.signal).then((r) => {
    finished = true
    return r
  })
  await new Promise((r) => setTimeout(r, 250))
  const completedByDeadline = finished
  ctrl.abort()
  await pending
  terminateResponse?.()
  assert.equal(h.logs.at(-1)?.error_code, 'worker_timeout')
  assert.equal(slot.cancels.length, 1)
  assert.equal(completedByDeadline, true, 'response is still open after >4x configured deadline')
})

test('a stream that keeps delivering data is not cut by the configured deadline', async (t) => {
  const root = temp(t)
  const slot = await startMockCragSlot(t, root, 'vm-a', {
    handler(_q, r, b) {
      r.writeHead(200, { 'content-type': 'application/x-ndjson' })
      let sent = 0
      const timer = setInterval(() => {
        sent += 1
        if (sent < 12) {
          r.write(JSON.stringify({ type: 'assistant', session_id: b.session_id, message: { content: [] } }) + '\n')
          return
        }
        clearInterval(timer)
        r.end(
          JSON.stringify({
            type: 'result',
            subtype: 'success',
            session_id: b.session_id,
            usage: { input_tokens: 1, output_tokens: 1 },
            total_cost_usd: 0.001,
          }) + '\n',
        )
      }, 40)
      r.on('close', () => clearInterval(timer))
    },
  })
  // 12 frames at 40ms = ~480ms of streaming against a 300ms deadline: only silence may trip the deadline.
  const h = makeHarness(root, slot, 300)
  const res = await h.request({ prompt: 'long but alive' })
  const lastFrame = JSON.parse(Buffer.concat(res.chunks).toString().trim().split('\n').at(-1))
  assert.equal(lastFrame.type, 'result')
  assert.equal(h.logs.at(-1)?.final_state, 'verified')
  assert.equal(h.billing.length, 1)
})

test('EOF without a terminal result must not be marked verified', async (t) => {
  const root = temp(t)
  const slot = await startMockCragSlot(t, root, 'vm-a', {
    handler(_q, r) {
      r.writeHead(200, { 'content-type': 'application/x-ndjson' })
      r.end(
        JSON.stringify({
          type: 'assistant',
          message: { model: 'claude-sonnet-4-6', content: [{ type: 'text', text: 'partial' }] },
        }) + '\n',
      )
    },
  })
  const h = makeHarness(root, slot)
  const res = await h.request({ prompt: 'partial' })
  assert.equal(h.billing.length, 0)
  assert.equal(
    JSON.parse(Buffer.concat(res.chunks).toString().trim().split('\n').at(-1)).error.code,
    'agent_session_incomplete',
  )
  assert.notEqual(
    h.logs.at(-1)?.final_state,
    'verified',
    'an incomplete stream needs failure/incomplete classification',
  )
})

for (const format of ['ndjson', 'sse']) {
  test(`agent ${format} rewrites protocol IDs across UTF-8 chunks without changing caller data`, async (t) => {
    const root = temp(t)
    const nativeId = 'native-session-uuid'
    const slot = await startMockCragSlot(t, root, 'vm-a', {
      handler(_req, res, body) {
        res.writeHead(200, {
          'content-type': format === 'sse' ? 'text/event-stream' : 'application/x-ndjson',
          'x-claude-code-session-id': nativeId,
        })
        const events = [
          { type: 'system', subtype: 'init', session_id: nativeId },
          {
            type: 'assistant',
            session_id: nativeId,
            message: {
              content: [
                { type: 'text', text: `中文 ${body.session_id}` },
                { type: 'tool_use', id: 'call-1', name: 'inspect', input: { session_id: body.session_id } },
              ],
            },
          },
          {
            type: 'result',
            subtype: 'success',
            session_id: nativeId,
            usage: { input_tokens: 3, output_tokens: 2 },
            total_cost_usd: 0.01,
          },
        ]
        const raw =
          format === 'sse'
            ? ': heartbeat\r\n\r\n' +
              events
                .map(
                  (event) =>
                    `event: ${event.type}\r\ndata: ${JSON.stringify(event, null, 2).replaceAll('\n', '\r\ndata: ')}\r\n\r\n`,
                )
                .join('') +
              'data: [DONE]\r\n\r\n'
            : events.map((event) => JSON.stringify(event)).join('\n') // Last NDJSON line need not end in LF.
        const bytes = Buffer.from(raw)
        const split = bytes.indexOf(Buffer.from('中')) + 1
        res.write(bytes.subarray(0, split))
        setTimeout(() => res.end(bytes.subarray(split)), 5)
      },
    })
    const h = makeHarness(root, slot)
    const res = await h.request({ session_id: 'public-unicode', prompt: 'test' })
    const raw = Buffer.concat(res.chunks).toString('utf8')
    const frames = raw
      .split('\n')
      .filter((line) => (format === 'sse' ? line.startsWith('data: {') : line.startsWith('{')))
      .map((line) => JSON.parse(format === 'sse' ? line.slice(6) : line))
    assert.equal(res.headers['x-claude-code-session-id'], 'public-unicode')
    assert.deepEqual(
      frames.map((frame) => frame.session_id),
      ['public-unicode', 'public-unicode', 'public-unicode'],
    )
    const internalId = slot.requests[0].body.session_id
    assert.equal(frames[1].message.content[0].text, `中文 ${internalId}`)
    assert.equal(frames[1].message.content[1].input.session_id, internalId)
    assert.equal(h.logs[0].final_state, 'verified')
    assert.equal(h.billing.length, 1)
    assert.equal(h.billing[0][1].input_tokens, 3)
    if (format === 'sse') assert.match(raw, /: heartbeat\n\ndata:|: heartbeat\n\nevent:/)
  })
}

for (const shape of ['direct', 'nested', 'events']) {
  test(`non-stream ${shape} maps returned IDs and requires a real result`, async (t) => {
    const root = temp(t)
    const slot = await startMockCragSlot(t, root, 'vm-a', {
      handler(_req, res, body) {
        const result = {
          type: 'result',
          subtype: 'success',
          session_id: body.session_id,
          result: `Text ${body.session_id}`,
        }
        const response =
          shape === 'direct'
            ? result
            : shape === 'nested'
              ? { session_id: body.session_id, result }
              : { session_id: body.session_id, events: [{ type: 'system', session_id: body.session_id }, result] }
        res.writeHead(200, { 'content-type': 'application/json' })
        res.end(JSON.stringify(response))
      },
    })
    const h = makeHarness(root, slot)
    const res = await h.request({ session_id: 'public-json', prompt: 'test', stream: false })
    const body = JSON.parse(Buffer.concat(res.chunks).toString())
    assert.equal(res.statusCode, 200)
    assert.equal(body.session_id, 'public-json')
    const result = shape === 'direct' ? body : shape === 'nested' ? body.result : body.events[1]
    assert.equal(result.session_id, 'public-json')
    assert.equal(result.result, `Text ${slot.requests[0].body.session_id}`)
    if (shape === 'events') assert.equal(body.events[0].session_id, 'public-json')
    assert.equal(h.logs[0].final_state, 'verified')
  })
}

for (const payload of ['not json', '{}', '{"result":{}}', '{"type":"result","subtype":"unknown"}']) {
  test(`non-stream incomplete response ${payload} returns 502`, async (t) => {
    const root = temp(t)
    const slot = await startMockCragSlot(t, root, 'vm-a', {
      handler(_req, res) {
        res.writeHead(200, { 'content-type': 'application/json' })
        res.end(payload)
      },
    })
    const h = makeHarness(root, slot)
    const res = await h.request({ prompt: 'test', stream: false })
    assert.equal(res.statusCode, 502)
    assert.equal(JSON.parse(Buffer.concat(res.chunks)).error.code, 'agent_session_incomplete')
    assert.equal(h.logs[0].final_state, 'error')
    assert.equal(h.billing.length, 0)
  })
}

test('SSE DONE without result produces an error frame, not verified', async (t) => {
  const root = temp(t)
  const slot = await startMockCragSlot(t, root, 'vm-a', {
    handler(_req, res) {
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.end('data: [DONE]\n\n')
    },
  })
  const h = makeHarness(root, slot)
  const res = await h.request({ prompt: 'test' })
  assert.match(Buffer.concat(res.chunks).toString(), /event: error\ndata: .*agent_session_incomplete/)
  assert.doesNotMatch(Buffer.concat(res.chunks).toString(), /\[DONE\]/)
  assert.equal(h.logs[0].final_state, 'error')
})

for (const tail of ['data: {"type":"result","subtype":"success"}\n', 'data: {"type":"result"']) {
  test(`SSE EOF does not dispatch an unterminated result: ${tail.trim()}`, async (t) => {
    const root = temp(t)
    const slot = await startMockCragSlot(t, root, 'vm-a', {
      handler(_req, res) {
        res.writeHead(200, { 'content-type': 'text/event-stream' })
        res.end(tail)
      },
    })
    const h = makeHarness(root, slot)
    const res = await h.request({ prompt: 'test' })
    const raw = Buffer.concat(res.chunks).toString()
    assert.match(raw, /event: error\ndata: .*agent_session_incomplete/)
    assert.doesNotMatch(raw, /"type":"result"/)
    assert.equal(h.logs[0].final_state, 'error')
    assert.equal(h.billing.length, 0)
  })
}

test('terminal usage survives cancellation after result delivery and bills once', async (t) => {
  const root = temp(t)
  let closeResponse
  const slot = await startMockCragSlot(t, root, 'vm-a', {
    handler(_req, res, body) {
      res.writeHead(200, { 'content-type': 'application/x-ndjson' })
      res.write(
        JSON.stringify({
          type: 'result',
          subtype: 'success',
          session_id: body.session_id,
          usage: { input_tokens: 9, output_tokens: 4 },
          total_cost_usd: 0.02,
        }) + '\n',
      )
      closeResponse = () => res.end()
    },
  })
  const ctrl = new AbortController()
  const h = makeHarness(root, slot)
  await h.request({ prompt: 'test', session_id: 'public-test' }, ctrl.signal, (res) => {
    const write = res.write.bind(res)
    res.write = (chunk) => {
      const written = write(chunk)
      ctrl.abort()
      return written
    }
  })
  closeResponse?.()
  assert.equal(h.logs[0].final_state, 'cancelled')
  assert.equal(h.billing.length, 1)
  assert.equal(h.billing[0][1].input_tokens, 9)
  assert.equal(h.billing[0][2].officialCost, 0.02)
})

test('error_max_turns result remains a terminal failure with usage', async (t) => {
  const root = temp(t)
  const slot = await startMockCragSlot(t, root, 'vm-a', {
    handler(_req, res) {
      res.writeHead(200, { 'content-type': 'application/x-ndjson' })
      res.end(JSON.stringify({ type: 'result', subtype: 'error_max_turns', usage: { input_tokens: 5 } }) + '\n')
    },
  })
  const h = makeHarness(root, slot)
  await h.request({ prompt: 'test' })
  assert.equal(h.logs[0].final_state, 'error')
  assert.equal(h.billing.length, 1)
})

test('agent sessions resync and retry once on CRAG license_invalid, and mask persistent license_invalid while logging locally', async (t) => {
  t.mock.method(console, 'warn', () => {})
  const root = temp(t)
  const rawLicenseErr = JSON.stringify({
    type: 'error',
    error: {
      type: 'license_invalid',
      message: 'The license or encrypted package is invalid. Obtain an authentic replacement.',
    },
  })

  // 1. Transient license_invalid recovers after resync + backoff retry.
  let hits = 0
  const transientSlot = await startMockCragSlot(t, root, 'vm-a', {
    handler(_req, res, body) {
      hits++
      if (hits === 1) {
        res.writeHead(403, { 'content-type': 'application/json' })
        return res.end(rawLicenseErr)
      }
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(
        JSON.stringify({
          type: 'result',
          subtype: 'success',
          session_id: body.session_id,
          result: 'ok-after-resync',
          usage: { input_tokens: 4, output_tokens: 2 },
        }),
      )
    },
  })
  let resyncs = 0
  const hOk = makeHarness(root, transientSlot, 1000, {
    licenseInvalidRetryDelayMs: 25,
    resyncCragLicense: async ({ vm }) => {
      resyncs++
      assert.equal(vm.id, 'vm-a')
      return { ok: true }
    },
  })
  const okRes = await hOk.request({ prompt: 'hello', stream: false })
  assert.equal(okRes.statusCode, 200)
  assert.equal(hits, 2)
  assert.equal(resyncs, 1)
  assert.equal(hOk.logs[0].final_state, 'verified')

  // 2. Persistent license_invalid retains raw error in local logBag, masks client response as 429 + Retry-After.
  const root2 = temp(t)
  const brokenSlot = await startMockCragSlot(t, root2, 'vm-a', {
    handler(_req, res) {
      res.writeHead(403, { 'content-type': 'application/json' })
      res.end(rawLicenseErr)
    },
  })
  const hFail = makeHarness(root2, brokenSlot, 1000, {
    licenseInvalidRetryDelayMs: 25,
    resyncCragLicense: async () => ({ ok: false }),
  })
  const failRes = await hFail.request({ prompt: 'hello', stream: false })
  const clientText = Buffer.concat(failRes.chunks).toString('utf8')
  assert.equal(failRes.statusCode, 429)
  assert.ok(Number(failRes.headers['retry-after']) >= 5)
  assert.doesNotMatch(clientText, /license|encrypted package|authentic replacement/i)
  assert.equal(hFail.logs[0].final_state, 'error')
  assert.equal(hFail.logs[0].error_code, 'license_invalid')
  assert.match(hFail.logs[0].error_message, /The license or encrypted package is invalid/)
})

test('L2-11: POST /v1/agent/sessions fails closed without Rust scheduler, enforces concurrency via real kin-scheduler, and deletes pickSlot/vmInflight', async (t) => {
  const root = temp(t)
  const makeSlotHandler = (slotId, state) => async (_req, res, body) => {
    state.inFlight += 1
    state.peak = Math.max(state.peak, state.inFlight)
    const nextSlotInFlight = (state.perSlotInFlight.get(slotId) || 0) + 1
    state.perSlotInFlight.set(slotId, nextSlotInFlight)
    state.perSlotPeak.set(slotId, Math.max(state.perSlotPeak.get(slotId) || 0, nextSlotInFlight))
    state.history.push({ slotId, prompt: body.prompt, sessionId: body.session_id })
    if (body.prompt === 'hold-open') {
      res.writeHead(200, {
        'content-type': 'application/x-ndjson; charset=utf-8',
        'x-claude-code-session-id': body.session_id,
      })
      res.write(`${JSON.stringify({ type: 'system', subtype: 'init', session_id: body.session_id })}\n`)
      state.notifyEntered?.(slotId)
      await new Promise((resolve) => {
        state.releaseHold = resolve
      })
      res.write(
        `${JSON.stringify({
          type: 'result',
          subtype: 'success',
          session_id: body.session_id,
          usage: { input_tokens: 10, output_tokens: 5 },
        })}\n`,
      )
      state.inFlight -= 1
      state.perSlotInFlight.set(slotId, Math.max(0, (state.perSlotInFlight.get(slotId) || 1) - 1))
      res.end()
      return
    }
    res.writeHead(200, { 'content-type': 'application/json', 'x-claude-code-session-id': body.session_id })
    state.inFlight -= 1
    state.perSlotInFlight.set(slotId, Math.max(0, (state.perSlotInFlight.get(slotId) || 1) - 1))
    res.end(
      JSON.stringify({
        session_id: body.session_id,
        result: { type: 'result', subtype: 'success', usage: { input_tokens: 6, output_tokens: 3 } },
        events: [],
      }),
    )
  }

  const slotState = {
    inFlight: 0,
    peak: 0,
    perSlotInFlight: new Map(),
    perSlotPeak: new Map(),
    history: [],
    notifyEntered: null,
    releaseHold: null,
  }
  const slotA = await startMockCragSlot(t, root, 'vm-a', { handler: makeSlotHandler('vm-a', slotState) })
  const slotB = await startMockCragSlot(t, root, 'vm-b', { handler: makeSlotHandler('vm-b', slotState) })
  const execById = new Map([
    ['vm-a', { vmId: 'vm-a', homeDir: slotA.homeDir, vm: { id: 'vm-a', dataplane: 'crag' } }],
    ['vm-b', { vmId: 'vm-b', homeDir: slotB.homeDir, vm: { id: 'vm-b', dataplane: 'crag' } }],
  ])
  const realVms = ['vm-a', 'vm-b'].map((id) => ({
    id,
    name: id,
    platform: 'anthropic',
    dataplane: 'crag',
    status: 'running',
    schedulable: true,
    shm_profile: 'native_multisession',
    policy: { maxConcurrency: 1, concurrencyOverride: true },
    claude: {
      account_uuid: `acc-${id}`,
      access_token: `at-${id}`,
      refresh_token: `rt-${id}`,
      expires_at: Math.floor(Date.now() / 1000) + 3600,
    },
  }))
  const routing = { inference: { engine: 'rust', dataplane: 'crag', crag_kernel_version: 'v2' } }

  // 1. Fail-Closed 429 (non-diagnostic) / 503 (panel pinned) when Rust schedulerRuntime is absent.
  {
    let nextBody = { prompt: 'should fail closed' }
    const { handleAgentSessions } = createHandleAgentSessions({
      json: writeJsonRes,
      readBody: async () => nextBody,
      requireAuth: () => true,
      cfg: { paths: { project: root }, limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 5_000 } },
      apiKeyStore: { acquire: () => ({ ok: true }), release: () => {}, recordUsage: () => {} },
      getRoutingConfig: () => routing,
      listVms: () => realVms,
      slotExec: (_r, vm) => execById.get(vm.id),
      dispatchAgentSession: (opts) => dispatchRustAgentSession({ ...opts, checkAdmission: () => null }),
      env: {},
    })
    const resClient = makeAgentRes()
    await handleAgentSessions(makeAgentReq({ apiKeyRecord: { id: 'key-l211', group_type: 'all' } }), resClient)
    assert.equal(resClient.statusCode, 429)
    assert.equal(JSON.parse(Buffer.concat(resClient.chunks).toString('utf8')).error.code, 'scheduler_unavailable')

    const resDiag = makeAgentRes()
    await handleAgentSessions(makeAgentReq({ apiKeyKind: 'master', headers: { 'x-kin-pin-vm': 'vm-a' } }), resDiag)
    assert.equal(resDiag.statusCode, 503)
    assert.equal(JSON.parse(Buffer.concat(resDiag.chunks).toString('utf8')).error.code, 'scheduler_unavailable')
    assert.equal(slotState.history.length, 0)
  }

  // 2. Real bin/kin-scheduler integration: max_concurrency=1 spills Turn 2 to second slot, and preserves stickiness for Turn 3.
  const binPath = resolveSchedulerBin()
  assert.ok(binPath, 'kin-scheduler binary must exist for L2-11 test (set KIN_SCHEDULER_BIN)')
  const schedDir = fs.mkdtempSync(path.join(os.tmpdir(), 'ag-l211-sched-'))
  const rt = createSchedulerRuntime({
    cfg: { paths: { data: schedDir, project: schedDir } },
    getDb: () => null,
    getVms: () => realVms,
    getRoutingConfig: () => routing,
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
  await rt.syncConfigNow('l211_init')
  await rt.pushTelemetryNow()

  const reqBodies = new Map()
  const { handleAgentSessions } = createHandleAgentSessions({
    json: writeJsonRes,
    readBody: async (req) => reqBodies.get(req),
    requireAuth: () => true,
    cfg: { paths: { project: root }, limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 5_000 } },
    apiKeyStore: { acquire: () => ({ ok: true }), release: () => {}, recordUsage: () => {} },
    schedulerRuntime: rt,
    getRoutingConfig: () => routing,
    listVms: () => realVms,
    slotExec: (_r, vm) => execById.get(vm.id),
    dispatchAgentSession: (opts) => dispatchRustAgentSession({ ...opts, checkAdmission: () => null }),
    env: {},
  })

  let firstSlotId = null
  const enteredFirst = new Promise((resolve) => {
    slotState.notifyEntered = (id) => {
      firstSlotId = id
      resolve()
    }
  })

  const req1 = makeAgentReq({ apiKeyRecord: { id: 'key-l211', group_type: 'all' } })
  reqBodies.set(req1, { session_id: 'l211-s1', prompt: 'hold-open', stream: true })
  const res1 = makeAgentRes()
  const p1 = handleAgentSessions(req1, res1)
  await enteredFirst

  const req2 = makeAgentReq({ apiKeyRecord: { id: 'key-l211', group_type: 'all' } })
  reqBodies.set(req2, { session_id: 'l211-s2', prompt: 'turn-2', stream: false })
  const res2 = makeAgentRes()
  await handleAgentSessions(req2, res2)

  slotState.releaseHold?.()
  await p1

  assert.equal(res1.statusCode, 200)
  assert.equal(res2.statusCode, 200)
  assert.equal(slotState.history.length, 2)
  assert.notEqual(slotState.history[0].slotId, slotState.history[1].slotId)
  assert.equal(slotState.peak, 2)
  assert.equal(slotState.perSlotPeak.get('vm-a'), 1)
  assert.equal(slotState.perSlotPeak.get('vm-b'), 1)

  // Turn 3 with Turn 1's session_id sticks back to firstSlotId via Rust stickiness.
  const req3 = makeAgentReq({ apiKeyRecord: { id: 'key-l211', group_type: 'all' } })
  reqBodies.set(req3, { session_id: 'l211-s1', prompt: 'turn-3-sticky', stream: false })
  const res3 = makeAgentRes()
  await handleAgentSessions(req3, res3)
  assert.equal(res3.statusCode, 200)
  assert.equal(slotState.history[2].slotId, firstSlotId)

  // 3. Static hygiene check: handle-agent-sessions.mjs has no Node pickSlot / vmInflight / stickyRouter.
  const src = fs.readFileSync(path.join(REPO_ROOT, 'legacy/node/src/lib/protocol/handle-agent-sessions.mjs'), 'utf8')
  assert.equal(/\bpickSlot\b/.test(src), false, 'pickSlot bypass must be removed')
  assert.equal(/\bvmInflight\b/.test(src), false, 'vmInflight read must be removed')
  assert.equal(/\bstickyRouter\b/.test(src), false, 'Node stickyRouter bypass must be removed')
})

test('handleAgentSessions + real kin-scheduler + DailySessionGate: pre-header release, cross-day resume, admin pin exemption, acquireManagedKey throw safety, and tenant isolation', async (t) => {
  const binPath = resolveSchedulerBin()
  assert.ok(binPath, 'kin-scheduler binary must exist for Agent Sessions daily gate test')
  const root = temp(t)
  const { db, pgPool, close } = await openTestDatabase({ prefix: 'rust_kernel_health' })
  t.after(async () => await close())

  const gateConfig = {
    enabled: true,
    reset_timezone: 'UTC',
    tier_limits: { default: 1, pro: 1, max_5x: 1, max_20x: 1, team: 1, enterprise: 1 },
  }
  const dailySessionGate = createDailySessionGate({ config: gateConfig, db, pgPool })

  let mode = 'fail'
  const slot = await startMockCragSlot(t, root, 'vm-a', {
    handler(_req, res, body) {
      if (mode === 'fail') {
        res.writeHead(500, { 'content-type': 'application/json' })
        return res.end(JSON.stringify({ type: 'error', error: { type: 'api_error', message: 'boom before stream' } }))
      }
      res.writeHead(200, { 'content-type': 'application/x-ndjson', 'x-claude-code-session-id': body.session_id })
      res.end(
        JSON.stringify({
          type: 'result',
          subtype: 'success',
          session_id: body.session_id,
          usage: { input_tokens: 2, output_tokens: 1 },
          total_cost_usd: 0.001,
        }) + '\n',
      )
    },
  })

  const realVm = {
    id: 'vm-a',
    name: 'vm-a',
    platform: 'anthropic',
    dataplane: 'crag',
    status: 'running',
    schedulable: true,
    shm_profile: 'native_multisession',
    policy: { maxConcurrency: 4, concurrencyOverride: true },
    claude: {
      account_uuid: 'acc-agent-dsg',
      subscription_type: 'pro',
      access_token: 'at-a',
      refresh_token: 'rt-a',
      expires_at: Math.floor(Date.now() / 1000) + 3600,
    },
  }

  // Seed a prior-day committed session for tenantA (`old-agent-sess`) to verify cross-day resume (Major 5)
  const tenantA = { id: 'key-agent-a', group_type: 'all' }
  const tenantB = { id: 'key-agent-b', group_type: 'all' }
  const oldKernelSessionId = deriveScopedKernelSessionId('managed:key-agent-a', 'old-agent-sess')
  const yesterdayKey = new Date(Date.now() - 30 * 3_600_000).toISOString().slice(0, 10)
  db.prepare(
    'INSERT INTO vm_daily_session_creations (platform, account_key, day_key, session_id, vm_id, created_at) VALUES (?, ?, ?, ?, ?, ?)',
  ).run('anthropic', 'acc-agent-dsg', yesterdayKey, oldKernelSessionId, 'vm-a', Date.now() - 30 * 3_600_000)
  await dailySessionGate.hydrateAsync()

  const routing = {
    inference: { engine: 'rust', dataplane: 'crag', crag_kernel_version: 'v2' },
    agent_sessions: { allowed_key_ids: ['key-agent-a', 'key-agent-b'] },
    quota: { daily_session_gate: gateConfig },
  }

  const schedDir = fs.mkdtempSync(path.join(os.tmpdir(), 'ag-dsg-sched-'))
  const rt = createSchedulerRuntime({
    cfg: { paths: { data: schedDir, project: schedDir } },
    getDb: () => db,
    getVms: () => [realVm],
    getRoutingConfig: () => routing,
    dailySessionGate,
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
  await rt.syncConfigNow('agent_dsg_init')
  await rt.pushTelemetryNow()

  let throwOnAcquireKey = false
  const reqBodies = new Map()
  const { handleAgentSessions } = createHandleAgentSessions({
    json: writeJsonRes,
    readBody: async (req) => reqBodies.get(req),
    requireAuth: () => true,
    cfg: { paths: { project: root }, limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 5_000 } },
    apiKeyStore: {
      acquire: async () => {
        if (throwOnAcquireKey) throw new Error('managed_key_store_boom')
        return { ok: true }
      },
      release: () => {},
      recordUsage: () => {},
    },
    schedulerRuntime: rt,
    getRoutingConfig: () => routing,
    listVms: () => [realVm],
    slotExec: () => ({ vmId: 'vm-a', homeDir: slot.homeDir, vm: { id: 'vm-a', dataplane: 'crag' } }),
    dispatchAgentSession: (opts) => dispatchRustAgentSession({ ...opts, checkAdmission: () => null }),
    env: {},
  })

  const send = async (body, { apiKeyRecord = tenantA, apiKeyKind = 'managed', headers = {} } = {}) => {
    const req = makeAgentReq({ apiKeyRecord, apiKeyKind, headers })
    reqBodies.set(req, body)
    const res = makeAgentRes()
    await handleAgentSessions(req, res)
    return res
  }

  // 1. Major 6: acquireManagedKey() rejection leaks ZERO pending reservations and keeps slot unblocked
  throwOnAcquireKey = true
  await assert.rejects(() => send({ session_id: 'key-boom', prompt: 'hi' }), /managed_key_store_boom/)
  throwOnAcquireKey = false
  assert.equal(dailySessionGate.statusForVm(realVm).pending, 0)
  assert.equal(dailySessionGate.statusForVm(realVm).blocked, false)

  // 2. Pre-header 500 error releases reservation without counting
  mode = 'fail'
  const rFail = await send({ session_id: 'agent-fail-1', prompt: 'hello', stream: false })
  assert.equal(rFail.statusCode, 500)
  assert.equal(dailySessionGate.statusForVm(realVm).used, 0)
  assert.equal(dailySessionGate.statusForVm(realVm).pending, 0)

  // 3. Streaming 200 commits once and caps slot (1/1)
  mode = 'ok'
  const rOk = await send({ session_id: 'default', prompt: 'hello from A' })
  assert.equal(rOk.statusCode, 200)
  assert.equal(dailySessionGate.statusForVm(realVm).used, 1)
  assert.equal(dailySessionGate.statusForVm(realVm).blocked, true)
  await rt.pushTelemetryNow()

  // 4. Major 5: Cross-day resume of yesterday's committed session succeeds even when today's cap is full!
  const rOld = await send({ session_id: 'old-agent-sess', prompt: 'resume yesterday' })
  assert.equal(rOld.statusCode, 200)
  assert.equal(dailySessionGate.statusForVm(realVm).used, 1)

  // 5. Major 10: Admin x-kin-pin-vm bypasses daily limit on Agent Sessions without counting
  const rPin = await send(
    { session_id: 'admin-diag-sess', prompt: 'diag' },
    { apiKeyRecord: null, apiKeyKind: 'master', headers: { 'x-kin-pin-vm': 'vm-a' } },
  )
  assert.equal(rPin.statusCode, 200)
  assert.equal(dailySessionGate.statusForVm(realVm).used, 1)

  // 6. Cross-tenant isolation: Tenant B using the same raw session_id ("default") is rejected with 429 daily_session_limit
  const rTenantB = await send({ session_id: 'default', prompt: 'hello from B' }, { apiKeyRecord: tenantB })
  assert.equal(rTenantB.statusCode, 429)
  const bBody = JSON.parse(Buffer.concat(rTenantB.chunks).toString('utf8'))
  assert.equal(bBody.error?.code, 'daily_session_limit')
  assert.ok(Number(rTenantB.headers['retry-after']) >= 1)
})

test('KIN_RUST_DATAPLANE_MODE=anthropic under KIN_GATEWAY_EMBEDDED=1 omits Node-owned Anthropic quota telemetry while mode=off emits it', () => {
  const prevEmbedded = process.env.KIN_GATEWAY_EMBEDDED
  const prevMode = process.env.KIN_RUST_DATAPLANE_MODE
  const vm = {
    id: 'vm-gw-1',
    name: 'vm-gw-1',
    platform: 'anthropic',
    status: 'running',
    schedulable: true,
    claude: { account_uuid: 'acct-gw-1', subscription_type: 'pro' },
  }
  const rt = createSchedulerRuntime({
    cfg: { paths: { project: '' } },
    getDb: () => null,
    getVms: () => [vm],
    getRoutingConfig: () => ({}),
    accountQuota: {
      snapshot: () => ({
        accounts: [
          {
            account_id: 'acct-gw-1',
            vm_id: 'vm-gw-1',
            unified: {
              headers: {
                '5h': { utilization: 0.42, reset: '2099-01-01T00:00:00Z', status: 'allowed' },
                '7d': { utilization: 0.15, reset: '2099-01-07T00:00:00Z', status: 'allowed' },
              },
            },
          },
        ],
      }),
    },
    telemetryIntervalMs: 0,
  })
  try {
    process.env.KIN_GATEWAY_EMBEDDED = '1'
    process.env.KIN_RUST_DATAPLANE_MODE = 'anthropic'
    const rustOwned = rt.buildTelemetryBatch()[0]
    assert.equal(rustOwned.node_key, 'claude_vm:vm-gw-1')
    assert.equal('quota_util_5h_pct' in rustOwned, false)
    assert.equal('quota_util_7d_pct' in rustOwned, false)

    process.env.KIN_RUST_DATAPLANE_MODE = 'off'
    const nodeOwned = rt.buildTelemetryBatch()[0]
    assert.equal(nodeOwned.quota_util_5h_pct, 42)
    assert.equal(nodeOwned.quota_util_7d_pct, 15)
  } finally {
    if (prevEmbedded === undefined) delete process.env.KIN_GATEWAY_EMBEDDED
    else process.env.KIN_GATEWAY_EMBEDDED = prevEmbedded
    if (prevMode === undefined) delete process.env.KIN_RUST_DATAPLANE_MODE
    else process.env.KIN_RUST_DATAPLANE_MODE = prevMode
  }
})

test('kin-gateway live healthz, reverse proxy to Node, and embedded UDS scheduler contract', async (t) => {
  const gwBin = resolveGatewayBin()
  if (!gwBin || process.platform === 'win32') {
    t.skip('real kin-gateway binary integration test requires Linux/WSL binary')
    return
  }
  const root = temp(t)
  const dataDir = path.join(root, 'data')
  const runDir = path.join(dataDir, 'run')
  fs.mkdirSync(runDir, { recursive: true })
  const sockPath = path.join(runDir, 'scheduler.sock')
  const tokenPath = path.join(runDir, 'scheduler.token')
  const capFile = path.join(runDir, 'scheduler.cap.json')

  // Mock hosted Node HTTP backend
  const mockNode = http.createServer((req, res) => {
    res.writeHead(200, { 'content-type': 'application/json' })
    res.end(JSON.stringify({ ok: true, proxied_path: req.url, via: 'mock-node' }))
  })
  await new Promise((resolve) => mockNode.listen(0, '127.0.0.1', resolve))
  const nodePort = mockNode.address().port
  const gwPort = await getFreeTcpPort()
  t.after(async () => {
    await new Promise((resolve) => mockNode.close(resolve))
  })

  const child = spawn(gwBin, [], {
    env: {
      ...process.env,
      HOST: '127.0.0.1',
      PORT: String(gwPort),
      KIN_NODE_INTERNAL_PORT: String(nodePort),
      KIN_GATEWAY_MANAGE_NODE: '0',
      KIN_PROJECT_ROOT: root,
      KIN_DATA_DIR: dataDir,
      KIN_SCHEDULER_SOCK: sockPath,
      KIN_SCHEDULER_TOKEN_FILE: tokenPath,
      KIN_SCHEDULER_CAP_FILE: capFile,
      KIN_RUST_DATAPLANE_MODE: 'off',
      RUST_LOG: 'warn',
    },
    stdio: ['ignore', 'pipe', 'pipe'],
  })
  t.after(async () => {
    if (child.exitCode === null) {
      child.kill('SIGTERM')
      await new Promise((resolve) => {
        const timer = setTimeout(() => {
          try {
            child.kill('SIGKILL')
          } catch {}
          resolve()
        }, 3_000)
        child.once('exit', () => {
          clearTimeout(timer)
          resolve()
        })
      })
    }
  })

  // Poll /healthz until kin-gateway is ready
  let healthzRes = null
  const deadline = Date.now() + 8_000
  while (Date.now() < deadline) {
    if (child.exitCode !== null) {
      throw new Error(`kin-gateway exited early with code ${child.exitCode}`)
    }
    try {
      const r = await fetch(`http://127.0.0.1:${gwPort}/healthz`)
      if (r.status === 200) {
        healthzRes = await r.json()
        break
      }
    } catch {}
    await new Promise((r) => setTimeout(r, 80))
  }
  assert.ok(healthzRes, 'kin-gateway /healthz must respond 200')
  assert.equal(healthzRes.ok, true)

  // Verify reverse proxy forwards non-local routes to hosted Node backend
  const proxyResp = await fetch(`http://127.0.0.1:${gwPort}/v1/models`)
  assert.equal(proxyResp.status, 200)
  const proxyJson = await proxyResp.json()
  assert.equal(proxyJson.via, 'mock-node')
  assert.equal(proxyJson.proxied_path, '/v1/models')

  // Verify embedded scheduler-daemon UDS server responds to SchedulerClient
  const client = createSchedulerClient({
    socketPath: sockPath,
    tokenPath,
    capFile,
    manageProcess: false,
  })
  const schedHealth = await client.health()
  assert.equal(schedHealth.ok, true)
})
