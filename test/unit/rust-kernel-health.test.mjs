import test from 'node:test'
import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import {
  dispatchRustAgentSession,
  extractAgentSessionTerminalUsage,
  toPublicKernelHealth,
  rustKernelBusy,
  rustKernelReachable,
  rustKernelNeedsRestart,
} from '../../src/lib/transport/rust-kernel-client.mjs'
import { createHandleAgentSessions } from '../../src/lib/protocol/handle-agent-sessions.mjs'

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

  const stickyMap = new Map()
  const stickyRouter = {
    resolve: (key) => stickyMap.get(key) || null,
    bind: (key, value) => stickyMap.set(key, value),
  }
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
  const vmInflight = new Map()
  let activeVms = [
    { id: 'vm-a', platform: 'anthropic', dataplane: 'crag', status: 'running' },
    { id: 'vm-b', platform: 'anthropic', dataplane: 'crag', status: 'running' },
  ]
  const routing = {
    inference: { engine: 'rust', dataplane: 'crag', crag_kernel_version: 'v2' },
  }

  let nextBody = null
  const { handleAgentSessions } = createHandleAgentSessions({
    json: writeJsonRes,
    readBody: async () => nextBody,
    requireAuth: () => true,
    cfg: { paths: { project: root }, limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 10_000 } },
    requestLog,
    stickyRouter,
    apiKeyStore,
    getRoutingConfig: () => routing,
    getPoolScheduler: () => ({ vmInflight }),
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

  // 3. Ordinary key (no allowlist) + default CRAG v2 slot (no explicit shm_profile): Turn 1 streams, bills terminal result, and binds sticky session_id.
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
    boundSlotId = stickyMap.get('agent_sess:key-allowed:sess-sticky-1')?.vmId
    assert.equal(boundSlotId, 'vm-a')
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

  // 4. Turn 2 with the same session_id stays sticky to vm-a even when vm-a has higher inflight load than vm-b.
  {
    vmInflight.set('vm-a', 99)
    vmInflight.set('vm-b', 0)
    nextBody = { session_id: 'sess-sticky-1', prompt: 'turn 2', stream: false }
    const req = makeAgentReq({ apiKeyRecord: { id: 'key-allowed', group_type: 'all' } })
    const res = makeAgentRes()
    await handleAgentSessions(req, res)
    vmInflight.clear()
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

  // 5. Client abort / cancellation mid-stream destroys upstream socket, fires POST /internal/v1/cancel, and does not bill.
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
    assert.equal(res2.statusCode, 503)
    const payload2 = JSON.parse(Buffer.concat(res2.chunks).toString('utf8'))
    assert.equal(payload2.error.code, 'agent_session_slot_unavailable')
  }
})
