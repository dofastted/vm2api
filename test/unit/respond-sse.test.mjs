import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import http from 'node:http'
import zlib from 'node:zlib'
import { EventEmitter } from 'node:events'
import { Readable } from 'node:stream'
import {
  JSON_COMPRESS_MIN_BYTES,
  PANEL_STATUS_SYM,
  applySseSocketTuning,
  createRespond,
  createSendCachedJson,
  deriveEtag,
  negotiateEncoding,
  parseRequestUrl,
  readBody,
} from '../../src/lib/http/respond.mjs'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'

test('applySseSocketTuning flushes headers and enables TCP_NODELAY', () => {
  let flushed = false
  let nodelay = null
  const res = {
    flushHeaders() {
      flushed = true
    },
    socket: {
      setNoDelay(v) {
        nodelay = v
      },
    },
  }
  applySseSocketTuning(res, { tcpNodelay: true })
  assert.equal(flushed, true)
  assert.equal(nodelay, true)
})

test('parseRequestUrl keeps the path when Host is an unbracketed IPv6 or non-ASCII name', () => {
  assert.equal(parseRequestUrl({ url: '/cc', headers: { host: '::1' } }).pathname, '/cc')
  assert.equal(parseRequestUrl({ url: '/cc#/login', headers: { host: '用户.local' } }).pathname, '/cc')
  assert.equal(parseRequestUrl({ url: '/health', headers: { host: '127.0.0.1:8787' } }).pathname, '/health')
  assert.equal(parseRequestUrl({ url: 'http://[', headers: { host: '127.0.0.1' } }), null)
  assert.equal(parseRequestUrl({ url: '/cc', headers: {} }).pathname, '/cc')
})

test('writeSSEHeaders uses optional tcpNodelay getter', () => {
  let nodelay = null
  const { writeSSEHeaders } = createRespond({ rewrite: { enabled: false } }, { tcpNodelay: () => false })
  const res = {
    writeHead() {},
    flushHeaders() {},
    socket: {
      setNoDelay(v) {
        nodelay = v
      },
    },
  }
  writeSSEHeaders(res)
  assert.equal(nodelay, null)
})

test('json marks non-retryable policy errors for clients', () => {
  const { json } = createRespond({ rewrite: { enabled: false } })
  let status = null
  let headers = null
  let body = null
  const res = {
    writeHead(nextStatus, nextHeaders) {
      status = nextStatus
      headers = nextHeaders
    },
    end(nextBody) {
      body = JSON.parse(nextBody)
    },
  }
  json(res, 400, { error: { code: 'refusal_guard', details: { retryable: false } } })
  assert.equal(status, 400)
  assert.equal(headers['x-should-retry'], 'false')
  assert.deepEqual(body.error.details, { retryable: false })
})

test('default max body fallback is 128MB', () => {
  const src = fs.readFileSync(new URL('../../src/lib/core/config.mjs', import.meta.url), 'utf8')
  assert.match(src, /KIN_MAX_BODY \|\| 128 \* 1024 \* 1024/)
})

test('oversized protocol body returns 413 before scheduling', async () => {
  let scheduled = false
  const { handleProtocol } = createHandleProtocol({
    cfg: { limits: { max_body_bytes: 8 }, rewrite: { enabled: false } },
    json(res, status, body) {
      res.statusCode = status
      res.body = body
    },
    readBody,
    requireAuth: () => true,
    requestLog: {
      start: () => ({ request_id: 'req-413' }),
      finish() {},
    },
    stats: { errors: 0 },
    groupsRepo: { rateMultiplier: () => 1 },
    getFailoverRunner() {
      scheduled = true
      throw new Error('scheduler called')
    },
  })
  const req = Readable.from([
    Buffer.from('{"model":"claude-sonnet-5","messages":[{"role":"user","content":"hello hello"}]}'),
  ])
  req.headers = {}
  const res = new EventEmitter()
  res.statusCode = 0
  res.body = null
  await handleProtocol(req, res, 'anthropic.messages', '/v1/messages')
  assert.equal(scheduled, false)
  assert.equal(res.statusCode, 413)
  assert.equal(res.body.error.code, 'body_too_large')
})

test('readBody rejects immediately when client aborts or closes before completion', async () => {
  const abortedReq = new EventEmitter()
  abortedReq.resume = () => {}
  const abortedPromise = readBody(abortedReq, 1024)
  abortedReq.emit('data', Buffer.from('{"partial":'))
  abortedReq.emit('aborted')
  await assert.rejects(abortedPromise, (err) => err?.body?.error?.code === 'request_aborted' && err?.status === 400)

  const closedReq = new EventEmitter()
  closedReq.complete = false
  closedReq.resume = () => {}
  const closedPromise = readBody(closedReq, 1024)
  closedReq.emit('data', Buffer.from('{"partial":'))
  closedReq.emit('close')
  await assert.rejects(closedPromise, (err) => err?.body?.error?.code === 'request_aborted' && err?.status === 400)
})

test('negotiateEncoding follows RFC 9110 quality factors, tie order, and q=0 rejection', () => {
  assert.equal(negotiateEncoding(''), null)
  assert.equal(negotiateEncoding(null), null)
  assert.equal(negotiateEncoding('br, gzip'), 'br')
  assert.equal(negotiateEncoding('gzip, br'), 'br')
  assert.equal(negotiateEncoding('gzip, deflate'), 'gzip')
  assert.equal(negotiateEncoding('br;q=0.5, gzip;q=0.9'), 'gzip')
  assert.equal(negotiateEncoding('br;q=0.8, gzip;q=0.8'), 'br')
  assert.equal(negotiateEncoding('br;q=0, gzip;q=0.5'), 'gzip')
  assert.equal(negotiateEncoding('br;q=0, *'), 'gzip')
  assert.equal(negotiateEncoding('br;q=0, gzip;q=0, *'), null)
  assert.equal(negotiateEncoding('*;q=0'), null)
  assert.equal(negotiateEncoding('identity'), null)
  assert.equal(negotiateEncoding('zstd'), null)
  assert.equal(negotiateEncoding('br;q=invalid, gzip;q=0.4'), 'gzip')
  assert.equal(negotiateEncoding('br;q=1.5, gzip;q=0.2'), 'gzip')
  assert.equal(negotiateEncoding('br, gzip', ['gzip']), 'gzip')
  assert.equal(negotiateEncoding('x-gzip'), 'gzip')
  assert.equal(negotiateEncoding('identity;q=1, gzip;q=0.5, br;q=0.2'), null)
  assert.equal(negotiateEncoding('identity, *;q=0.5'), null)
  assert.equal(negotiateEncoding('identity;q=0.5, gzip;q=0.5'), 'gzip')
  assert.equal(negotiateEncoding('br;q=0x1, gzip;q=0.4'), 'gzip')
  assert.equal(negotiateEncoding('zstd;q=0.9', ['zstd', 'gzip']), 'zstd')
})

test('json compresses payloads > 1024B with br/gzip, merges Vary, and skips ineligible responses', (t) => {
  const { json, writeSSEHeaders } = createRespond({ rewrite: { enabled: false } })
  const makeMockRes = (req, initialHeaders = {}) => {
    const store = new Map()
    for (const [k, v] of Object.entries(initialHeaders)) store.set(k.toLowerCase(), v)
    return {
      req,
      headersSent: false,
      status: 0,
      headers: null,
      body: null,
      getHeader(name) {
        return store.get(String(name).toLowerCase())
      },
      setHeader(name, value) {
        store.set(String(name).toLowerCase(), value)
      },
      writeHead(status, headers) {
        this.status = status
        this.headers = headers
      },
      end(body) {
        this.body = body
      },
      flushHeaders() {},
    }
  }

  const largePayload = { items: Array.from({ length: 40 }, (_, i) => ({ id: i, text: 'vm2api-compressible-row' })) }
  const largeRaw = JSON.stringify(largePayload)
  assert.ok(Buffer.byteLength(largeRaw, 'utf8') > JSON_COMPRESS_MIN_BYTES)

  // Prefers brotli when accepted at equal quality and weakens strong ETag.
  const brRes = makeMockRes({ method: 'GET', headers: { 'accept-encoding': 'gzip, br' } }, { ETag: '"strong-1"' })
  json(brRes, 200, largePayload)
  assert.equal(brRes.status, 200)
  assert.equal(brRes.headers['content-encoding'], 'br')
  assert.equal(brRes.headers.vary, 'Accept-Encoding')
  assert.equal(Number(brRes.headers['content-length']), brRes.body.byteLength)
  assert.ok(Buffer.isBuffer(brRes.body))
  assert.ok(brRes.body.byteLength < Buffer.byteLength(largeRaw, 'utf8'))
  assert.equal(zlib.brotliDecompressSync(brRes.body).toString('utf8'), largeRaw)
  assert.equal(brRes.getHeader('etag'), 'W/"strong-1"')

  // Falls back to gzip when client only accepts gzip or prefers it via q.
  const gzRes = makeMockRes({ method: 'GET', headers: { 'accept-encoding': 'br;q=0.2, gzip;q=0.9' } })
  json(gzRes, 200, largePayload)
  assert.equal(gzRes.headers['content-encoding'], 'gzip')
  assert.equal(Number(gzRes.headers['content-length']), gzRes.body.byteLength)
  assert.equal(zlib.gunzipSync(gzRes.body).toString('utf8'), largeRaw)

  // Merges Vary: Accept-Encoding cleanly with existing Vary: Origin (credentialed CORS).
  const prevCors = process.env.PANEL_CORS_ORIGINS
  process.env.PANEL_CORS_ORIGINS = 'https://console.example.test'
  try {
    const corsRes = makeMockRes({
      method: 'GET',
      headers: { origin: 'https://console.example.test', 'accept-encoding': 'gzip' },
    })
    json(corsRes, 200, largePayload)
    assert.equal(corsRes.headers['content-encoding'], 'gzip')
    assert.equal(corsRes.headers.vary, 'Origin, Accept-Encoding')
  } finally {
    if (prevCors === undefined) delete process.env.PANEL_CORS_ORIGINS
    else process.env.PANEL_CORS_ORIGINS = prevCors
  }

  // Exact 1024-byte JSON boundary is NOT compressed (strictly > 1024).
  const exactPrefix = '{"pad":"'
  const exactSuffix = '"}'
  const exactPayload = { pad: 'a'.repeat(JSON_COMPRESS_MIN_BYTES - exactPrefix.length - exactSuffix.length) }
  assert.equal(Buffer.byteLength(JSON.stringify(exactPayload), 'utf8'), JSON_COMPRESS_MIN_BYTES)
  const boundaryRes = makeMockRes({ method: 'GET', headers: { 'accept-encoding': 'br, gzip' } })
  json(boundaryRes, 200, exactPayload)
  assert.equal(boundaryRes.headers['content-encoding'], undefined)
  assert.equal(typeof boundaryRes.body, 'string')

  // Skips HEAD, 1xx/204/304, x-no-compression, pre-encoded, transfer-encoding, SSE, and headersSent.
  for (const [label, req, status, initHeaders, headersSent] of [
    ['HEAD', { method: 'HEAD', headers: { 'accept-encoding': 'br, gzip' } }, 200, {}, false],
    ['204', { method: 'GET', headers: { 'accept-encoding': 'br, gzip' } }, 204, {}, false],
    ['304', { method: 'GET', headers: { 'accept-encoding': 'br, gzip' } }, 304, {}, false],
    ['102', { method: 'GET', headers: { 'accept-encoding': 'br, gzip' } }, 102, {}, false],
    [
      'x-no-compression',
      { method: 'GET', headers: { 'accept-encoding': 'br', 'x-no-compression': '1' } },
      200,
      {},
      false,
    ],
    [
      'existing content-encoding',
      { method: 'GET', headers: { 'accept-encoding': 'br' } },
      200,
      { 'content-encoding': 'gzip' },
      false,
    ],
    [
      'transfer-encoding',
      { method: 'GET', headers: { 'accept-encoding': 'br' } },
      200,
      { 'transfer-encoding': 'chunked' },
      false,
    ],
    [
      'text/event-stream',
      { method: 'GET', headers: { 'accept-encoding': 'br' } },
      200,
      { 'content-type': 'text/event-stream' },
      false,
    ],
    ['headersSent', { method: 'GET', headers: { 'accept-encoding': 'br' } }, 200, {}, true],
    ['no accept-encoding', { method: 'GET', headers: {} }, 200, {}, false],
  ]) {
    const r = makeMockRes(req, initHeaders)
    r.headersSent = headersSent
    json(r, status, largePayload)
    assert.equal(r.headers['content-encoding'], undefined, `${label} must skip compression`)
    if (label === 'HEAD' || label === 'no accept-encoding') {
      assert.equal(r.headers.vary, 'Accept-Encoding', `${label} must still advertise Vary: Accept-Encoding`)
    }
  }

  // Incompressible payload where compressed >= raw stays uncompressed (exact equality boundary).
  const gzExpandMock = t.mock.method(zlib, 'gzipSync', (buf) => Buffer.alloc(buf.byteLength))
  try {
    const rndRes = makeMockRes({ method: 'GET', headers: { 'accept-encoding': 'gzip' } })
    json(rndRes, 200, largePayload)
    assert.equal(gzExpandMock.mock.calls.length, 1)
    assert.equal(rndRes.headers['content-encoding'], undefined)
    assert.equal(typeof rndRes.body, 'string')
  } finally {
    gzExpandMock.mock.restore()
  }

  // writeSSEHeaders never injects content-encoding.
  const sseRes = makeMockRes({ method: 'GET', headers: { 'accept-encoding': 'br, gzip' } })
  writeSSEHeaders(sseRes)
  assert.equal(sseRes.headers['content-encoding'], undefined)
  assert.match(sseRes.headers['content-type'], /text\/event-stream/)
})

test('createSendCachedJson weakens ETag on compressed 200 and returns 304 across br/gzip/identity over HTTP', async (t) => {
  const { json } = createRespond({ rewrite: { enabled: false } })
  const sendCachedJson = createSendCachedJson({ json })
  const payload = { rows: Array.from({ length: 50 }, (_, i) => ({ idx: i, note: 'cached-panel-snapshot-row' })) }
  const baseTag = deriveEtag('"snap-base"', 'p', [1, 'ok'])
  assert.match(baseTag, /^"snap-base-p:[0-9a-f]{12}"$/)

  const seenSymbols = []
  const server = http.createServer((req, res) => {
    sendCachedJson(req, res, 200, payload, { etag: baseTag, cacheStatus: 'hit' })
    seenSymbols.push(res[PANEL_STATUS_SYM] ?? null)
  })
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  t.after(() => new Promise((resolve) => server.close(resolve)))
  const { port } = server.address()

  const request = (headers) =>
    new Promise((resolve, reject) => {
      const req = http.request({ host: '127.0.0.1', port, path: '/snapshot', headers }, (res) => {
        const chunks = []
        res.on('data', (c) => chunks.push(c))
        res.on('end', () => resolve({ status: res.statusCode, headers: res.headers, body: Buffer.concat(chunks) }))
      })
      req.on('error', reject)
      req.end()
    })

  const first = await request({ 'accept-encoding': 'br, gzip' })
  assert.equal(first.status, 200)
  assert.equal(first.headers['content-encoding'], 'br')
  assert.equal(first.headers.etag, `W/${baseTag}`)
  assert.match(String(first.headers.vary), /Accept-Encoding/i)
  assert.equal(Number(first.headers['content-length']), first.body.byteLength)
  assert.deepEqual(JSON.parse(zlib.brotliDecompressSync(first.body).toString('utf8')), payload)

  for (const ae of ['br', 'gzip', '']) {
    const reqHeaders = { 'if-none-match': first.headers.etag }
    if (ae) reqHeaders['accept-encoding'] = ae
    const hit = await request(reqHeaders)
    assert.equal(hit.status, 304, `304 expected for accept-encoding="${ae}"`)
    assert.equal(hit.body.byteLength, 0)
    assert.match(String(hit.headers.vary), /Accept-Encoding/i)
    assert.ok(hit.headers.etag)
  }
  assert.deepEqual(seenSymbols, [null, 304, 304, 304])
})
