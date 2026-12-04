import { test } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import zlib from 'node:zlib'
import { createHash } from 'node:crypto'
import {
  callCodexAccountOp,
  callCodexKernel,
  codexKernelDescribe,
  codexKernelHealth,
  deleteCodexAccount,
  describeCodexKernel,
  findUdsCopySpan,
  getSharedCodexAccountHealth,
  healthCodexKernel,
  importCodexAccountCredential,
  interruptCodexKernel,
  listSharedCodexAccounts,
  reconcileCodexAccounts,
  refreshCodexAccountCredential,
  resetCodexKernelClientCachesForTests,
  streamCodexKernel,
  upsertCodexAccount,
} from '../../src/lib/transport/codex-kernel-client.mjs'
import { isCodexFailoverError } from '../../src/lib/pool/codex-slot-pool.mjs'

function sha256Hex(buf) {
  return createHash('sha256').update(buf).digest('hex')
}

async function readRequestBytes(req) {
  const chunks = []
  for await (const chunk of req) chunks.push(chunk)
  return Buffer.concat(chunks)
}

function listenUnix(server, socketPath) {
  return new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(socketPath, resolve)
  })
}

function closeServer(server) {
  server.closeAllConnections?.()
  return new Promise((resolve) => server.close(resolve))
}

test('findUdsCopySpan locates shared prefix and shifted anchor spans (>= 256B)', () => {
  const prefix = Buffer.from('{"model":"gpt-5.4","instructions":"' + 'x'.repeat(320) + '","input":[')
  const turn1 = Buffer.concat([prefix, Buffer.from('{"role":"user","content":"one"}]}')])
  const turn2 = Buffer.concat([prefix, Buffer.from('{"role":"user","content":"two"}]}')])

  const spanPrefix = findUdsCopySpan(turn1, turn2)
  assert.ok(spanPrefix)
  assert.equal(spanPrefix.offset, 0)
  assert.equal(spanPrefix.insert, 0)
  assert.ok(spanPrefix.count >= prefix.length)
  assert.equal(
    Buffer.compare(
      turn1.subarray(spanPrefix.offset, spanPrefix.offset + spanPrefix.count),
      turn2.subarray(spanPrefix.insert, spanPrefix.insert + spanPrefix.count),
    ),
    0,
  )

  const anchor = Buffer.from(
    Array.from({ length: 18 }, (_, i) => `"seg_${String(i).padStart(2, '0')}_abcdefghijklmnop"`).join(','),
  )
  const baseMid = Buffer.concat([Buffer.from('{"header":"v1",'), anchor, Buffer.from(',"tail":1}')])
  const targetMid = Buffer.concat([Buffer.from('{"header":"version-22",'), anchor, Buffer.from(',"tail":2}')])
  const spanMid = findUdsCopySpan(baseMid, targetMid)
  assert.ok(spanMid)
  assert.equal(
    Buffer.compare(
      baseMid.subarray(spanMid.offset, spanMid.offset + spanMid.count),
      targetMid.subarray(spanMid.insert, spanMid.insert + spanMid.count),
    ),
    0,
  )
  assert.ok(spanMid.count >= anchor.length)

  assert.equal(findUdsCopySpan(Buffer.from('short'), Buffer.from('short')), null)
  assert.equal(findUdsCopySpan(Buffer.from('a'.repeat(300)), Buffer.from('b'.repeat(300))), null)
})

test('codex-kernel-client packed negotiation, delta splice, 3-signal 409 miss recovery, strip & interrupt', {
  skip: process.platform === 'win32' ? 'Unix domain sockets test runs on Linux/WSL' : false,
}, async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'codex-packed-unit-'))
  t.after(() => {
    resetCodexKernelClientCachesForTests()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  const runDir = path.join(dir, 'vms', 'gpt-pack-1', 'run')
  fs.mkdirSync(runDir, { recursive: true })
  const socketPath = path.join(runDir, 'codex-kernel.sock')
  const tokenPath = path.join(runDir, 'internal.token')
  fs.writeFileSync(tokenPath, 'tok-packed')

  const baseStore = new Map()
  const recordedRequests = []
  let simulateRestartMissOnce = false

  const server = http.createServer(async (req, res) => {
    assert.equal(req.headers['x-kin-internal-token'] || req.headers['x-internal-token'], 'tok-packed')
    const raw = await readRequestBytes(req)

    if (req.method === 'GET' && req.url === '/internal/health') {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(
        JSON.stringify({
          ok: true,
          abi: 1,
          uds_packed_v1: true,
          accounts: 1,
        }),
      )
      return
    }

    if (req.method === 'GET' && req.url === '/internal/v1/describe') {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(
        JSON.stringify({
          abi_version: 1,
          capabilities: { uds_packed_v1: true, ws_replay: true, interrupt: true },
        }),
      )
      return
    }

    if (req.method === 'POST' && req.url === '/internal/v1/interrupt') {
      const payload = JSON.parse(raw.toString('utf8'))
      if (payload.request_id === 'req_conflict') {
        res.writeHead(409, { 'content-type': 'application/json' })
        res.end(JSON.stringify({ error: { code: 'interrupt_unavailable', message: 'not interruptible' } }))
        return
      }
      res.writeHead(204)
      res.end()
      return
    }

    if (req.method === 'POST' && req.url === '/internal/v1/codex/responses/packed') {
      const baseSha = String(req.headers['x-kin-uds-base'] || '')
      const copyHeader = String(req.headers['x-kin-uds-copy'] || '')
      const contentEncoding = String(req.headers['content-encoding'] || '')
      const decodedPatch = contentEncoding === 'gzip' ? zlib.gunzipSync(raw) : raw

      if (simulateRestartMissOnce) {
        simulateRestartMissOnce = false
        baseStore.clear()
      }

      let fullPayload
      let cacheHit = '0'
      if (copyHeader) {
        const base = baseStore.get(baseSha)
        if (!base) {
          res.writeHead(409, {
            'content-type': 'application/json',
            'x-kin-uds-miss': '1',
            'x-kin-upstream-sent': '0',
          })
          res.end(JSON.stringify({ error: { code: 'local_base_unavailable', message: 'uds base missing' } }))
          return
        }
        cacheHit = '1'
        const [offset, insert, count] = copyHeader.split(',').map((n) => Number.parseInt(n, 10))
        fullPayload = Buffer.concat([
          decodedPatch.subarray(0, insert),
          base.subarray(offset, offset + count),
          decodedPatch.subarray(insert),
        ])
      } else {
        fullPayload = decodedPatch
      }

      const fullSha = sha256Hex(fullPayload)
      if (req.headers['x-kin-uds-store'] === '1') {
        baseStore.set(fullSha, fullPayload)
      }
      const parsed = JSON.parse(fullPayload.toString('utf8'))
      recordedRequests.push({
        url: req.url,
        encoding: contentEncoding,
        rawWireBytes: raw.length,
        fullBytes: fullPayload.length,
        hasCopy: Boolean(copyHeader),
        cacheHit,
        session: parsed.session?.session_id,
        parsed,
      })

      const timingJson = JSON.stringify({
        transport: 'websocket',
        setup_ms: 4,
        first_byte_ms: 11,
        first_text_ms: 14,
      })
      const completedResponse = {
        id: 'resp_p1',
        object: 'response',
        status: 'completed',
        output: [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'ok' }] }],
        usage: { input_tokens: 12, output_tokens: 3, total_tokens: 15 },
      }
      const headers = {
        'content-type':
          parsed.stream === false ? 'application/json; charset=utf-8' : 'text/event-stream; charset=utf-8',
        'x-request-id': String(req.headers['x-request-id'] || 'kreq-1'),
        'x-tap-turn-timing': timingJson,
        'x-tap-interrupt': 'websocket',
        'x-kin-upstream-sent': '1',
        'x-kin-uds-base': fullSha,
        'x-kin-uds-received': String(raw.length),
        'x-models-etag': '"etag-packed-1"',
        'x-visible-header': 'keep-me',
      }
      if (parsed.stream === false) {
        res.writeHead(200, headers)
        res.end(JSON.stringify(completedResponse))
        return
      }
      const sse = [
        `event: response.created\ndata: ${JSON.stringify({ type: 'response.created', response: { id: 'resp_p1', output: [] } })}\n\n`,
        `event: response.completed\ndata: ${JSON.stringify({ type: 'response.completed', response: completedResponse })}\n\n`,
      ].join('')

      res.writeHead(200, headers)
      res.end(sse)
      return
    }

    res.writeHead(404)
    res.end()
  })

  await listenUnix(server, socketPath)
  t.after(() => closeServer(server))

  const exec = {
    vmId: 'gpt-pack-1',
    homeDir: path.join(dir, 'vms', 'gpt-pack-1', 'cli-home'),
    vm: { id: 'gpt-pack-1' },
  }

  const health = await codexKernelHealth(exec)
  assert.equal(health.ok, true)
  assert.equal(health.uds_packed_v1, true)

  const desc = await codexKernelDescribe(exec)
  assert.equal(desc.ok, true)
  assert.equal(desc.status, 200)
  assert.equal(desc.capabilities?.uds_packed_v1, true)

  const sharedHistory = Array.from({ length: 20 }, (_, i) => ({
    type: 'message',
    role: 'user',
    content: [{ type: 'input_text', text: `history-entry-${i}-` + 'h'.repeat(40) }],
  }))

  const makeEnvelope = (input, stream) => ({
    body: { model: 'gpt-5.4', stream, input },
    headers: { 'session-id': 'sess-packed-1' },
    stream,
    session: { session_id: 'sess-packed-1' },
    options: { upstream_transport: 'prefer_websocket' },
  })

  // Turn 1: full gzip to /packed, registers base
  const seenEvents = []
  let readyCallback = null
  const turn1Body = { model: 'gpt-5.4', stream: true, input: sharedHistory }
  const turn1 = await streamCodexKernel({
    exec,
    timeoutMs: 5000,
    idleTimeoutMs: 5000,
    body: turn1Body,
    envelope: makeEnvelope(sharedHistory, true),
    onEvent: async (evt) => {
      seenEvents.push(evt)
    },
    onInterruptReady: (info) => {
      readyCallback = info
    },
  })

  assert.equal(turn1.ok, true)
  assert.equal(turn1.status, 200)
  assert.equal(turn1.interruptTransport, 'websocket')
  assert.equal(turn1.upstreamSent, '1')
  assert.equal(turn1.modelsEtag, '"etag-packed-1"')
  assert.equal(turn1.turnTiming?.first_text_ms, 14)
  assert.equal(turn1.udsPacked?.endpoint, '/internal/v1/codex/responses/packed')
  assert.equal(turn1.udsPacked?.stored, true)
  assert.equal(turn1.udsPacked?.delta, false)
  assert.equal(turn1.udsPacked?.cacheMissRetried, false)
  assert.equal(turn1.headers['x-visible-header'], 'keep-me')
  for (const internalHeader of [
    'x-tap-turn-timing',
    'x-tap-interrupt',
    'x-kin-upstream-sent',
    'x-kin-upstream-error',
    'x-kin-uds-base',
    'x-kin-uds-received',
    'x-kin-uds-miss',
  ]) {
    assert.equal(turn1.headers[internalHeader], undefined, `${internalHeader} must be stripped from public headers`)
  }
  assert.equal(readyCallback?.interruptMode, 'websocket')
  assert.equal(typeof readyCallback?.interrupt, 'function')
  assert.equal(seenEvents.filter((l) => l.startsWith('data:')).length, 2)

  // Turn 2: appended turn reuses base via UDS delta
  const turn2Input = [
    ...sharedHistory,
    { type: 'message', role: 'user', content: [{ type: 'input_text', text: 'follow-up delta turn 2' }] },
  ]
  const turn2 = await callCodexKernel({
    exec,
    timeoutMs: 5000,
    body: { model: 'gpt-5.4', stream: false, input: turn2Input },
    envelope: makeEnvelope(turn2Input, false),
  })
  assert.equal(turn2.ok, true)
  assert.equal(turn2.udsPacked?.endpoint, '/internal/v1/codex/responses/packed')
  assert.equal(turn2.udsPacked?.delta, true)
  assert.equal(recordedRequests[1].hasCopy, true)
  assert.equal(recordedRequests[1].cacheHit, '1')
  assert.ok(recordedRequests[1].rawWireBytes < recordedRequests[1].fullBytes)
  assert.equal(recordedRequests[1].parsed.body.input.length, turn2Input.length)

  // Turn 3: simulate kernel restart forgetting base -> 3-signal 409 triggers single transparent full-body retry
  simulateRestartMissOnce = true
  const turn3Input = [
    ...turn2Input,
    { type: 'message', role: 'user', content: [{ type: 'input_text', text: 'after-restart turn 3' }] },
  ]
  const turn3 = await callCodexKernel({
    exec,
    timeoutMs: 5000,
    body: { model: 'gpt-5.4', stream: false, input: turn3Input },
    envelope: makeEnvelope(turn3Input, false),
  })
  assert.equal(turn3.ok, true)
  assert.equal(turn3.udsPacked?.endpoint, '/internal/v1/codex/responses/packed')
  assert.equal(turn3.udsPacked?.cacheMissRetried, true)
  assert.equal(turn3.udsPacked?.delta, false)
  assert.equal(recordedRequests.length, 3) // attempt[0] returned 409 miss before push; recordedRequests[2] is the full retry
  assert.equal(recordedRequests[2].hasCopy, false)
  assert.equal(recordedRequests[2].parsed.body.input.length, turn3Input.length)

  // interruptCodexKernel: 204 ok=true vs 409 ok=false status=409
  const intOk = await interruptCodexKernel(exec, { requestId: 'req_live', responseId: 'resp_p1' })
  assert.equal(intOk.ok, true)
  assert.equal(intOk.status, 204)

  const intConflict = await interruptCodexKernel(exec, { requestId: 'req_conflict', responseId: 'resp_p1' })
  assert.equal(intConflict.ok, false)
  assert.equal(intConflict.status, 409)
})

test('isCodexFailoverError refuses failover when upstream_sent is unknown', () => {
  assert.equal(
    isCodexFailoverError({
      ok: false,
      status: 502,
      upstreamSent: 'unknown',
      body: { error: { code: 'upstream_transport', message: 'read dropped mid-turn' } },
    }),
    false,
  )
  assert.equal(
    isCodexFailoverError({
      ok: false,
      status: 503,
      upstreamSent: 'unknown',
      body: { error: { code: 'server_error', message: 'ambiguous write' } },
    }),
    false,
  )
  assert.equal(
    isCodexFailoverError({
      ok: false,
      status: 503,
      upstreamSent: '0',
      body: { error: { code: 'server_error', message: 'never sent' } },
    }),
    true,
  )
})

test('ABI 2 shared client: per-account packed isolation, 409 generation mismatch retry (sent=0 only), opt-out headers, and admin/credential/ops APIs', {
  skip: process.platform === 'win32' ? 'Unix domain sockets test runs on Linux/WSL' : false,
}, async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'codex-abi2-client-'))
  t.after(() => {
    resetCodexKernelClientCachesForTests()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  const runDir = path.join(dir, 'vms', 'run')
  fs.mkdirSync(runDir, { recursive: true })
  const socketPath = path.join(runDir, 'codex-shared-kernel.sock')
  const tokenPath = path.join(runDir, 'codex-shared-kernel.token')
  fs.writeFileSync(tokenPath, 'tok-shared-abi2')

  const baseStore = new Map() // key: `${owner}\0${sha}`
  const seenPacked = []
  let mismatchMode = null // 'sent0' | 'unknown' | null

  const server = http.createServer(async (req, res) => {
    assert.equal(req.headers['x-kin-internal-token'], 'tok-shared-abi2')
    const raw = await readRequestBytes(req)
    const url = req.url.split('?')[0]

    if (req.method === 'GET' && url === '/internal/health') {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(
        JSON.stringify({
          uds_packed_v1: true,
          ok: true,
          engine: 'codex',
          provider: 'kin-codex-kernel',
          version: '0.5.0',
          worker_version: '0.5.0',
          build_sha: 'test',
          abi: 2,
          registry_state: 'ready',
          accounts: { total: 2, ready: 2, failing: 0 },
        }),
      )
      return
    }
    if (req.method === 'GET' && url === '/internal/v1/describe') {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(
        JSON.stringify({
          abi: 2,
          kernel: 'kin-codex-kernel',
          kernel_version: '0.5.0',
          build_sha: 'test',
          capabilities: [
            'responses',
            'responses_websocket',
            'uds_packed_v1',
            'multi_account',
            'account_ops',
            'account_management_generation',
          ],
        }),
      )
      return
    }
    if (req.method === 'GET' && url === '/internal/v1/accounts') {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(
        JSON.stringify({
          registry_revision: 'rev-1',
          registry_state: 'ready',
          accounts: [{ ref: 'acc-a', env_generation: 2, credential_generation: 1, state: 'ready' }],
        }),
      )
      return
    }
    if (req.method === 'POST' && url === '/internal/v1/accounts/reconcile') {
      const payload = JSON.parse(raw.toString('utf8'))
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ ok: true, registry_state: 'ready', accounts: payload.accounts.length }))
      return
    }
    if (req.method === 'PUT' && url === '/internal/v1/accounts/acc-a') {
      const payload = JSON.parse(raw.toString('utf8'))
      res.writeHead(201, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ ok: true, ref: 'acc-a', env_generation: payload.env_generation }))
      return
    }
    if (req.method === 'GET' && url === '/internal/v1/accounts/acc-a/health') {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(
        JSON.stringify({
          ok: true,
          ref: 'acc-a',
          state: 'ready',
          env_generation: 2,
          credential_generation: 1,
          credential: 'ok',
          proxy_ok: true,
          breaker: { http: 'closed', websocket: 'closed' },
          inflight: 0,
        }),
      )
      return
    }
    if (req.method === 'PUT' && url === '/internal/v1/accounts/acc-a/credential') {
      const payload = JSON.parse(raw.toString('utf8'))
      assert.equal(payload.env_generation, 2)
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ ok: true, ref: 'acc-a', credential_generation: 2 }))
      return
    }
    if (req.method === 'POST' && url === '/internal/v1/accounts/acc-a/ops/refresh') {
      const payload = JSON.parse(raw.toString('utf8'))
      if (payload.env_generation === 99) {
        res.writeHead(401, { 'content-type': 'application/json', 'x-kin-upstream-sent': '0' })
        res.end(
          JSON.stringify({
            error: { code: 'reauth_required', message: 'refresh token revoked', type: 'authentication_error' },
          }),
        )
        return
      }
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ ok: true, ref: 'acc-a', expires_at: 1800000000000, credential_generation: 3 }))
      return
    }
    if (req.method === 'POST' && url === '/internal/v1/accounts/acc-a/ops/usage') {
      res.writeHead(200, {
        'content-type': 'application/json',
        'x-kin-upstream-sent': '1',
        'x-codex-primary-used-percent': '18',
      })
      res.end(JSON.stringify({ plan_type: 'plus', rate_limit: { allowed: true } }))
      return
    }
    if (req.method === 'DELETE' && url === '/internal/v1/accounts/acc-a') {
      assert.match(req.url, /\?force=1$/)
      const payload = JSON.parse(raw.toString('utf8'))
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ ok: true, ref: 'acc-a', tombstone_generation: payload.env_generation, inflight: 0 }))
      return
    }
    if (req.method === 'POST' && url === '/internal/v1/codex/responses/packed') {
      const baseSha = String(req.headers['x-kin-uds-base'] || '')
      const copyHeader = String(req.headers['x-kin-uds-copy'] || '')
      const contentEncoding = String(req.headers['content-encoding'] || '')
      const decodedPatch = contentEncoding === 'gzip' ? zlib.gunzipSync(raw) : raw
      let fullPayload = decodedPatch
      if (copyHeader) {
        // Strict per-account isolation check (same as kin-codex-kernel v0.5.0 packed.rs).
        const matched = [...baseStore.entries()].find(([k]) => k.endsWith(`\0${baseSha}`))
        if (!matched) {
          res.writeHead(409, { 'content-type': 'application/json', 'x-kin-uds-miss': '1', 'x-kin-upstream-sent': '0' })
          res.end(JSON.stringify({ error: { code: 'local_base_unavailable', message: 'missing' } }))
          return
        }
        const [ownerKey, baseBuf] = matched
        const owner = ownerKey.split('\0')[0]
        const [offset, insert, count] = copyHeader.split(',').map((n) => Number.parseInt(n, 10))
        fullPayload = Buffer.concat([
          decodedPatch.subarray(0, insert),
          baseBuf.subarray(offset, offset + count),
          decodedPatch.subarray(insert),
        ])
        const parsedCheck = JSON.parse(fullPayload.toString('utf8'))
        if (parsedCheck.account?.ref !== owner) {
          res.writeHead(409, { 'content-type': 'application/json', 'x-kin-uds-miss': '1', 'x-kin-upstream-sent': '0' })
          res.end(JSON.stringify({ error: { code: 'local_base_unavailable', message: 'cross-account denied' } }))
          return
        }
      }
      const parsed = JSON.parse(fullPayload.toString('utf8'))
      seenPacked.push({
        account: parsed.account,
        options: parsed.options,
        headers: parsed.headers,
        hasCopy: Boolean(copyHeader),
      })
      if (mismatchMode === 'sent0' && parsed.account?.env_generation === 1) {
        mismatchMode = null
        res.writeHead(409, { 'content-type': 'application/json', 'x-kin-upstream-sent': '0' })
        res.end(JSON.stringify({ error: { code: 'account_generation_mismatch', message: 'expects 2' } }))
        return
      }
      if (mismatchMode === 'unknown') {
        res.writeHead(409, { 'content-type': 'application/json', 'x-kin-upstream-sent': 'unknown' })
        res.end(JSON.stringify({ error: { code: 'account_generation_mismatch', message: 'ambiguous' } }))
        return
      }
      const fullSha = sha256Hex(fullPayload)
      if (req.headers['x-kin-uds-store'] === '1' && parsed.account?.ref) {
        baseStore.set(`${parsed.account.ref}\0${fullSha}`, fullPayload)
      }
      res.writeHead(200, {
        'content-type': 'application/json; charset=utf-8',
        'x-kin-uds-base': fullSha,
        'x-kin-uds-received': String(raw.length),
        'x-kin-upstream-sent': '1',
      })
      res.end(JSON.stringify({ id: `resp_${seenPacked.length}`, object: 'response', status: 'completed', output: [] }))
      return
    }
    res.writeHead(404)
    res.end()
  })

  await listenUnix(server, socketPath)
  t.after(() => closeServer(server))

  const target = { mode: 'shared', socketPath, tokenPath }

  // 1. Admin/health/describe/reconcile/upsert/credential/refresh/op APIs
  const h = await healthCodexKernel(target)
  assert.equal(h.ok, true)
  assert.equal(h.abi, 2)
  const d = await describeCodexKernel(target)
  assert.equal(d.ok, true)
  assert.equal(d.abi, 2)
  assert.equal((await listSharedCodexAccounts(target)).accounts.length, 1)
  assert.equal((await reconcileCodexAccounts(target, { accounts: [{ ref: 'acc-a', env_generation: 2 }] })).ok, true)
  const up = await upsertCodexAccount(target, 'acc-a', { env_generation: 2 })
  assert.equal(up.ok, true)
  assert.equal(up.created, true)
  assert.equal((await getSharedCodexAccountHealth(target, 'acc-a')).credential, 'ok')

  // Credential import validates env_generation before sending
  const missingGen = await importCodexAccountCredential(target, 'acc-a', { credential: { access_token: 'at' } })
  assert.equal(missingGen.ok, false)
  assert.equal(missingGen.status, 400)
  const imported = await importCodexAccountCredential(target, 'acc-a', {
    env_generation: 2,
    expected_credential_generation: 1,
    credential: { access_token: 'at-new', refresh_token: 'rt-new' },
  })
  assert.equal(imported.ok, true)
  assert.equal(imported.credential_generation, 2)

  // Refresh ok vs 401 reauth_required
  const refOk = await refreshCodexAccountCredential(target, 'acc-a', { env_generation: 2 })
  assert.equal(refOk.ok, true)
  assert.equal(refOk.reauthRequired, false)
  const refDead = await refreshCodexAccountCredential(target, 'acc-a', { env_generation: 99 })
  assert.equal(refDead.ok, false)
  assert.equal(refDead.status, 401)
  assert.equal(refDead.reauthRequired, true)
  assert.equal(refDead.grantDead, true)

  // Account op: usage + unsupported op rejection
  const usageOp = await callCodexAccountOp(target, 'acc-a', 'usage', null, { env_generation: 2 })
  assert.equal(usageOp.ok, true)
  assert.equal(usageOp.body?.plan_type, 'plus')
  assert.equal(usageOp.headers?.['x-codex-primary-used-percent'], '18')
  const badOp = await callCodexAccountOp(target, 'acc-a', 'arbitrary_url', null, { env_generation: 2 })
  assert.equal(badOp.ok, false)
  assert.equal(badOp.status, 400)

  // 2. Shared inference: per-account packed isolation + opt-out headers + identity fields
  const sharedHistory = Array.from({ length: 16 }, (_, i) => ({
    type: 'message',
    role: 'user',
    content: [{ type: 'input_text', text: `shared-turn-item-${i}-` + 'z'.repeat(32) }],
  }))
  const codexIdentity = {
    deviceId: 'aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee',
    clientEnvironment: { os_release: { id: 'ubuntu', version_id: '24.04' }, machine: 'x86_64', term: 'xterm-256color' },
    telemetryRuntime: { runtime_os: 'linux', runtime_os_version: '24.04', runtime_arch: 'x86_64' },
  }
  const resA1 = await callCodexKernel({
    mode: 'shared',
    socketPath,
    tokenPath,
    accountRef: 'acc-a',
    envGeneration: 2,
    codexIdentity,
    exec: { vmId: 'acc-a', vm: { id: 'acc-a' } },
    body: { model: 'gpt-5.4', stream: false, input: sharedHistory },
    envelope: {
      body: { model: 'gpt-5.4', stream: false, input: sharedHistory },
      headers: { 'session-id': 'sess-a', 'x-codex-exclude': '', 'x-codex-exclude-stream-fields': '' },
      stream: false,
      session: { session_id: 'sess-a' },
      options: { upstream_transport: 'http' },
    },
  })
  assert.equal(resA1.ok, true)
  assert.deepEqual(seenPacked[0].account, { ref: 'acc-a', env_generation: 2 })
  assert.equal(seenPacked[0].options.installation_id, codexIdentity.deviceId)
  assert.deepEqual(seenPacked[0].options.client_environment, codexIdentity.clientEnvironment)
  assert.equal(seenPacked[0].headers['x-codex-exclude'], '')
  assert.equal(seenPacked[0].headers['x-codex-exclude-stream-fields'], '')

  // Account B on the SAME shared socket must NOT try to delta-copy from Account A's base!
  const resB1 = await callCodexKernel({
    mode: 'shared',
    socketPath,
    tokenPath,
    accountRef: 'acc-b',
    envGeneration: 1,
    exec: { vmId: 'acc-b', vm: { id: 'acc-b' } },
    body: { model: 'gpt-5.4', stream: false, input: sharedHistory },
    envelope: {
      body: { model: 'gpt-5.4', stream: false, input: sharedHistory },
      headers: { 'session-id': 'sess-a' },
      stream: false,
      session: { session_id: 'sess-a' },
      options: { upstream_transport: 'http' },
    },
  })
  assert.equal(resB1.ok, true)
  assert.equal(resB1.udsPacked?.delta, false, 'account B must have its own isolated UDS base pool')
  assert.equal(resB1.udsPacked?.cacheMissRetried, false)

  // 3. 409 account_generation_mismatch with sent=0 retries once via onGenerationMismatch
  mismatchMode = 'sent0'
  let mismatchCalls = 0
  const retried = await callCodexKernel({
    mode: 'shared',
    socketPath,
    tokenPath,
    accountRef: 'acc-a',
    envGeneration: 1,
    exec: { vmId: 'acc-a', vm: { id: 'acc-a' } },
    onGenerationMismatch: async () => {
      mismatchCalls += 1
      return { envGeneration: 2, installationId: 'inst-after-resync' }
    },
    body: { model: 'gpt-5.4', stream: false, input: [] },
    envelope: {
      body: { model: 'gpt-5.4', stream: false, input: [] },
      headers: {},
      stream: false,
      session: { session_id: 'sess-retry' },
      options: { upstream_transport: 'http' },
    },
  })
  assert.equal(retried.ok, true)
  assert.equal(mismatchCalls, 1)
  // The resynced account's installation id rides on the retry without dropping existing options.
  assert.equal(seenPacked.at(-1).account.env_generation, 2)
  assert.equal(seenPacked.at(-1).options.installation_id, 'inst-after-resync')
  assert.equal(seenPacked.at(-1).options.upstream_transport, 'http')

  // 4. 409 account_generation_mismatch with sent=unknown MUST NOT retry
  mismatchMode = 'unknown'
  let unknownCalls = 0
  const refused = await callCodexKernel({
    mode: 'shared',
    socketPath,
    tokenPath,
    accountRef: 'acc-a',
    envGeneration: 1,
    exec: { vmId: 'acc-a', vm: { id: 'acc-a' } },
    onGenerationMismatch: async () => {
      unknownCalls += 1
      return { envGeneration: 2 }
    },
    body: { model: 'gpt-5.4', stream: false, input: [] },
    envelope: {
      body: { model: 'gpt-5.4', stream: false, input: [] },
      headers: {},
      stream: false,
      session: { session_id: 'sess-unknown' },
      options: { upstream_transport: 'http' },
    },
  })
  assert.equal(refused.ok, false)
  assert.equal(refused.status, 409)
  assert.equal(unknownCalls, 0, 'must never retry account_generation_mismatch when upstream_sent is unknown')

  // 5. Delete account with force=1
  const deleted = await deleteCodexAccount(target, 'acc-a', { env_generation: 2, force: true })
  assert.equal(deleted.ok, true)
  assert.equal(deleted.tombstone_generation, 2)
})
