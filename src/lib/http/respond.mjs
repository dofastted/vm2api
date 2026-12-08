/**
 * Shared HTTP helpers for protocol and panel. SSE headers flush immediately
 * and optionally disable Nagle so Claude Code subagent tokens are not delayed.
 */
import crypto from 'node:crypto'
import zlib from 'node:zlib'
import { computeEtag, matchesEtag } from '../cache/cache-client.mjs'
import { ErrorCode, ErrorType, makeError } from '../core/errors.mjs'
import { CORS_ALLOW_HEADERS, corsHeadersForRequest } from './cors.mjs'

export { CORS_ALLOW_HEADERS } from './cors.mjs'
export const PANEL_STATUS_SYM = Symbol.for('vm2api.panelStatus')
export const JSON_COMPRESS_MIN_BYTES = 1024

const BROTLI_JSON_QUALITY = 4

/**
 * Negotiate best content-encoding from an HTTP `Accept-Encoding` header per RFC 9110 §12.5.3.
 * Picks the highest positive quality factor; ties follow `available` order (default `['br', 'gzip']`).
 */
const RFC_QVALUE_RE = /^(?:0(?:\.\d+)?|1(?:\.0+)?)$/

function canonicalizeCoding(token) {
  const lower = String(token || '')
    .trim()
    .toLowerCase()
  return lower === 'x-gzip' ? 'gzip' : lower
}

export function negotiateEncoding(header, available = ['br', 'gzip']) {
  if (!header || !Array.isArray(available) || available.length === 0) return null
  const normalizedAvailable = []
  const availableSet = new Set()
  for (const item of available) {
    const c = canonicalizeCoding(item)
    if (c && c !== 'identity' && !availableSet.has(c)) {
      availableSet.add(c)
      normalizedAvailable.push(c)
    }
  }
  if (normalizedAvailable.length === 0) return null
  const explicit = new Map()
  let wildcardQ = null
  for (const part of String(header).split(',')) {
    const trimmed = part.trim()
    if (!trimmed) continue
    const [encRaw, ...params] = trimmed.toLowerCase().split(';')
    const enc = canonicalizeCoding(encRaw)
    if (!enc) continue
    let q = 1
    let validQ = true
    for (const param of params) {
      const eqIdx = param.indexOf('=')
      if (eqIdx <= 0) continue
      const k = param.slice(0, eqIdx).trim()
      const v = param.slice(eqIdx + 1).trim()
      if (k === 'q') {
        if (!RFC_QVALUE_RE.test(v)) {
          validQ = false
          break
        }
        q = Number(v)
      }
    }
    if (!validQ) continue
    if (enc === '*') {
      if (wildcardQ === null || q > wildcardQ) wildcardQ = q
    } else if (enc === 'identity' || availableSet.has(enc)) {
      const prev = explicit.get(enc)
      if (prev === undefined || q > prev) explicit.set(enc, q)
    }
  }
  let best = null
  let bestQ = 0
  for (const candidate of normalizedAvailable) {
    const q = explicit.has(candidate) ? explicit.get(candidate) : (wildcardQ ?? 0)
    if (q > bestQ) {
      best = candidate
      bestQ = q
    }
  }
  if (best && explicit.has('identity') && explicit.get('identity') > bestQ) {
    return null
  }
  return best
}

function appendVaryHeader(headers, res, token) {
  const seen = new Set()
  const parts = []
  const add = (raw) => {
    if (!raw) return
    const items = Array.isArray(raw) ? raw : [raw]
    for (const item of items) {
      for (const seg of String(item).split(',')) {
        const clean = seg.trim()
        if (!clean) continue
        const lower = clean.toLowerCase()
        if (!seen.has(lower)) {
          seen.add(lower)
          parts.push(clean)
        }
      }
    }
  }
  if (typeof res?.getHeader === 'function') add(res.getHeader('vary'))
  for (const k of Object.keys(headers)) {
    if (k.toLowerCase() === 'vary') {
      add(headers[k])
      if (k !== 'vary') delete headers[k]
    }
  }
  add(token)
  headers.vary = parts.join(', ')
}

function weakenEtag(etag) {
  if (typeof etag !== 'string') return etag
  const trimmed = etag.trim()
  if (!trimmed || trimmed.startsWith('W/') || trimmed.startsWith('w/')) return trimmed
  return `W/${trimmed}`
}

function hasHeaderCaseInsensitive(headers, res, lowerName) {
  for (const k of Object.keys(headers)) {
    if (k.toLowerCase() === lowerName && headers[k] != null && String(headers[k]).trim() !== '') {
      return headers[k]
    }
  }
  if (typeof res?.getHeader === 'function') {
    const val = res.getHeader(lowerName)
    if (val != null && String(val).trim() !== '') return val
  }
  return null
}

/**
 * Derive a fixed-length, collision-free ETag from a cached baseline ETag and arbitrary
 * filter/selector parts (prevents delimiter collisions and unbounded header reflection).
 */
export function deriveEtag(baseEtag, tag, parts) {
  if (typeof baseEtag !== 'string' || !baseEtag.endsWith('"')) return null
  const suffix = crypto.createHash('sha256').update(JSON.stringify(parts)).digest('hex').slice(0, 12)
  return `${baseEtag.slice(0, -1)}-${tag}:${suffix}"`
}

/**
 * Shared ETag / HTTP 304 conditional JSON response helper (SSOT across panel routes,
 * scheduler pools routes, and Gemini panel routes). Always stamps `res[PANEL_STATUS_SYM] = 304`
 * so outer telemetry/invalidation wrappers observe the exact status code.
 */
export function createSendCachedJson({ json, statusSymbol = PANEL_STATUS_SYM }) {
  return function sendCachedJson(req, res, status, payload, { etag = null, cacheStatus = null } = {}) {
    const tag = etag || computeEtag(payload)
    if (typeof res?.setHeader === 'function') {
      res.setHeader('ETag', tag)
      res.setHeader('Cache-Control', 'private, no-cache')
      if (cacheStatus) res.setHeader('X-Snapshot-Cache', cacheStatus)
    }
    const inm = req?.headers?.['if-none-match']
    if (inm && matchesEtag(inm, tag) && typeof res?.writeHead === 'function' && typeof res?.end === 'function') {
      if (res && typeof res === 'object') res[statusSymbol] = 304
      const notModHeaders = corsHeadersForRequest(req, {
        ETag: tag,
        'Cache-Control': 'private, no-cache',
        ...(cacheStatus ? { 'X-Snapshot-Cache': cacheStatus } : {}),
      })
      appendVaryHeader(notModHeaders, res, 'Accept-Encoding')
      res.writeHead(304, notModHeaders)
      res.end()
      return true
    }
    if (req && res && typeof res === 'object' && !res.req && !res._kinReq) {
      res._kinReq = req
    }
    return json(res, status, payload)
  }
}

export function corsHeaders(extra = {}, req = null) {
  return corsHeadersForRequest(req, extra)
}

function requestFromResponse(res) {
  return res?.req || res?._kinReq || null
}

function collectBody(req, maxBytes) {
  return new Promise((resolve, reject) => {
    const chunks = []
    let size = 0
    let settled = false
    const onData = (c) => {
      if (settled) return
      size += c.length
      if (size > maxBytes) {
        fail(
          makeError({
            type: ErrorType.INVALID_REQUEST,
            code: ErrorCode.BODY_TOO_LARGE,
            message: `Request body exceeds limit of ${maxBytes} bytes`,
            status: 413,
            details: { max_bytes: maxBytes, received: size },
          }),
        )
        return
      }
      chunks.push(c)
    }
    const onEnd = () => {
      if (settled) return
      settled = true
      cleanup()
      resolve(Buffer.concat(chunks))
    }
    const onError = (e) =>
      fail(
        makeError({
          type: ErrorType.API,
          code: 'request_stream_error',
          message: String(e?.message || e),
          status: 400,
        }),
      )
    const onAborted = () =>
      fail(
        makeError({
          type: ErrorType.API,
          code: 'request_aborted',
          message: 'Request stream aborted before completion',
          status: 400,
        }),
      )
    const onClose = () => {
      if (!settled && req.complete === false) onAborted()
    }
    const cleanup = () => {
      req.off?.('data', onData)
      req.off?.('end', onEnd)
      req.off?.('error', onError)
      req.off?.('aborted', onAborted)
      req.off?.('close', onClose)
    }
    const fail = (error) => {
      if (settled) return
      settled = true
      cleanup()
      req.removeAllListeners?.('data')
      req.on('data', () => {})
      req.resume?.()
      reject(error)
    }
    req.on('data', onData)
    req.on('end', onEnd)
    req.on('error', onError)
    req.on('aborted', onAborted)
    req.on('close', onClose)
  })
}

export function readBody(req, maxBytes) {
  return collectBody(req, maxBytes).then((buf) => {
    const raw = buf.toString('utf8')
    if (!raw) return {}
    try {
      return JSON.parse(raw)
    } catch (e) {
      throw makeError({
        type: ErrorType.INVALID_REQUEST,
        code: ErrorCode.INVALID_JSON,
        message: 'Request body is not valid JSON: ' + (e.message || 'parse error'),
        status: 400,
        details: { parse_error: String(e.message || e) },
      })
    }
  })
}

/**
 * Node 的 WHATWG URL 会拒绝未加括号的 IPv6、非 ASCII Host、空 Host。
 * 安装探活打的是 127.0.0.1，浏览器若用这类 Host 打开 /cc，旧代码在进路由前就 500。
 * Host 解析失败时仍用路径路由；路径本身非法才返回 null。
 */
export function parseRequestUrl(req) {
  const raw = req?.url || '/'
  const host = String(req?.headers?.host || '').trim()
  const bases = []
  if (host) bases.push(`http://${host}`)
  bases.push('http://127.0.0.1')
  for (const base of bases) {
    try {
      return new URL(raw, base)
    } catch {
      // try the next base
    }
  }
  return null
}

export function readRawBody(req, maxBytes) {
  return collectBody(req, maxBytes)
}

export function applySseSocketTuning(res, { tcpNodelay = true } = {}) {
  if (typeof res.flushHeaders === 'function') {
    try {
      res.flushHeaders()
    } catch {}
  }
  if (tcpNodelay !== false) {
    try {
      res.socket?.setNoDelay?.(true)
    } catch {}
  }
}

const OFFICIAL_RESPONSE_HEADER_EXACT = new Set([
  'request-id',
  'retry-after',
  'x-should-retry',
  'anthropic-organization-id',
  'anthropic-should-fallback',
  'cf-ray',
])

const RESERVED_GATEWAY_HEADERS = new Set([
  'content-type',
  'cache-control',
  'connection',
  'x-accel-buffering',
  'x-kin-rewrite',
  'x-kin-spec-stripped',
  'x-request-id',
  'x-kin-request-id',
  'set-cookie',
  'transfer-encoding',
  'content-length',
])

/**
 * Extract allowlisted official Anthropic/upstream HTTP response headers for
 * end-to-end client forwarding without ever overwriting gateway headers
 * (`x-request-id`, `x-kin-request-id`, `x-kin-rewrite`, `content-type`, CORS).
 */
export function extractOfficialResponseHeaders(upstreamHeaders = null) {
  if (!upstreamHeaders || typeof upstreamHeaders !== 'object' || Array.isArray(upstreamHeaders)) return {}
  const out = {}
  for (const [rawKey, rawValue] of Object.entries(upstreamHeaders)) {
    if (rawValue == null) continue
    const key = String(rawKey).trim().toLowerCase()
    if (!key || RESERVED_GATEWAY_HEADERS.has(key)) continue
    if (!OFFICIAL_RESPONSE_HEADER_EXACT.has(key) && !key.startsWith('anthropic-ratelimit-')) continue
    const value = Array.isArray(rawValue)
      ? rawValue
          .map((item) => String(item ?? '').trim())
          .filter(Boolean)
          .join(', ')
      : String(rawValue).trim()
    if (!value || /[\r\n]/.test(value)) continue
    out[key] = value
  }
  return out
}

/**
 * HTTP/1.1 keep-alive timeout must stay strictly above upstream reverse proxies
 * (HAProxy 120s-130s, Nginx/Caddy 60s-75s) so the proxy closes idle pooled sockets
 * first instead of reusing a socket right as Node sends FIN (-> ECONNRESET).
 */
export const HTTP_KEEP_ALIVE_TIMEOUT_MS = 150_000
export const HTTP_HEADERS_TIMEOUT_MS = 155_000

export function applyHttpServerTimeouts(server) {
  if (!server) return server
  server.keepAliveTimeout = HTTP_KEEP_ALIVE_TIMEOUT_MS
  server.headersTimeout = HTTP_HEADERS_TIMEOUT_MS
  server.timeout = 0
  return server
}

/**
 * Canonical Node.js http.Server `clientError` handler.
 * Idle keep-alive pool sweeps from reverse proxies or HTTP clients emit ECONNRESET
 * with no malformed request; destroy quietly instead of spamming stderr or writing
 * a 400 response onto a reset socket. Real HTTP parse errors still log and get 400.
 */
export function handleHttpClientError(err, socket, logger = console.error) {
  if (err?.code === 'ECONNRESET') {
    try {
      socket?.destroy?.()
    } catch {}
    return
  }
  try {
    logger(
      JSON.stringify({
        event: 'http_client_error',
        code: err?.code || null,
        message: String(err?.message || err).slice(0, 200),
      }),
    )
  } catch {}
  if (!socket || !socket.writable) {
    try {
      socket?.destroy?.()
    } catch {}
    return
  }
  socket.end(
    'HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{"error":{"type":"invalid_request_error","message":"malformed request"}}\n',
  )
}

export function createRespond(cfg, options = {}) {
  const resolveNodelay = () => {
    if (typeof options.tcpNodelay === 'function') return options.tcpNodelay() !== false
    return options.tcpNodelay !== false
  }

  function json(res, status, body, upstreamHeaders = null) {
    const data = JSON.stringify(body)
    const req = requestFromResponse(res)
    const forwarded = extractOfficialResponseHeaders(upstreamHeaders)
    const headers = corsHeadersForRequest(req, {
      ...forwarded,
      'content-type': 'application/json; charset=utf-8',
      'x-kin-rewrite': cfg.rewrite.enabled ? 'on' : 'off',
    })
    if (res._kinRequestId) headers['x-request-id'] = res._kinRequestId
    if (res._kinSpecStripped) headers['x-kin-spec-stripped'] = res._kinSpecStripped
    if (body?.error?.details?.retryable === false && !Object.hasOwn(headers, 'x-should-retry')) {
      headers['x-should-retry'] = 'false'
    }

    const rawBytes = typeof data === 'string' && data.length > 0 ? Buffer.byteLength(data, 'utf8') : 0
    const noBodyStatus = status === 204 || status === 304 || (status >= 100 && status < 200)
    const isHead = String(req?.method || '').toUpperCase() === 'HEAD'
    const noCompressReq =
      req?.headers?.['x-no-compression'] != null && String(req.headers['x-no-compression']).trim() !== ''
    const existingEncoding = hasHeaderCaseInsensitive(headers, res, 'content-encoding')
    const existingTransfer = hasHeaderCaseInsensitive(headers, res, 'transfer-encoding')
    const existingContentType =
      typeof res?.getHeader === 'function' ? String(res.getHeader('content-type') || '').toLowerCase() : ''

    const eligibleForCompression =
      req?.headers &&
      !noBodyStatus &&
      !noCompressReq &&
      !existingEncoding &&
      !existingTransfer &&
      !res?.headersSent &&
      !existingContentType.includes('text/event-stream') &&
      rawBytes > JSON_COMPRESS_MIN_BYTES

    if (eligibleForCompression) {
      appendVaryHeader(headers, res, 'Accept-Encoding')
    }

    if (eligibleForCompression && !isHead) {
      const encoding = negotiateEncoding(req.headers['accept-encoding'])
      if (encoding) {
        const rawBuf = Buffer.from(data, 'utf8')
        const compressed =
          encoding === 'br'
            ? zlib.brotliCompressSync(rawBuf, {
                params: {
                  [zlib.constants.BROTLI_PARAM_QUALITY]: BROTLI_JSON_QUALITY,
                  [zlib.constants.BROTLI_PARAM_MODE]: zlib.constants.BROTLI_MODE_TEXT,
                  [zlib.constants.BROTLI_PARAM_SIZE_HINT]: rawBuf.byteLength,
                },
              })
            : zlib.gzipSync(rawBuf, { level: 6 })
        if (compressed.byteLength < rawBuf.byteLength) {
          headers['content-encoding'] = encoding
          headers['content-length'] = String(compressed.byteLength)
          // RFC 9110 §8.8.1: content-coded representations must not reuse a strong identity ETag;
          // weakening to W/"..." keeps If-None-Match 304 hits working across br/gzip/identity.
          if (typeof res?.getHeader === 'function' && typeof res?.setHeader === 'function') {
            const currentEtag = res.getHeader('etag')
            if (typeof currentEtag === 'string' && currentEtag.startsWith('"')) {
              res.setHeader('ETag', weakenEtag(currentEtag))
            }
          }
          for (const k of Object.keys(headers)) {
            if (k.toLowerCase() === 'etag' && typeof headers[k] === 'string' && headers[k].startsWith('"')) {
              headers[k] = weakenEtag(headers[k])
            }
          }
          res.writeHead(status, headers)
          res.end(compressed)
          return
        }
      }
    }

    res.writeHead(status, headers)
    res.end(data)
  }

  function writeSSEHeaders(res, upstreamHeaders = null) {
    const forwarded = extractOfficialResponseHeaders(upstreamHeaders)
    const headers = corsHeadersForRequest(requestFromResponse(res), {
      ...forwarded,
      'content-type': 'text/event-stream; charset=utf-8',
      'cache-control': 'no-cache, no-transform',
      connection: 'keep-alive',
      'x-accel-buffering': 'no',
      'x-kin-rewrite': cfg.rewrite.enabled ? 'on' : 'off',
    })
    if (res._kinRequestId) headers['x-request-id'] = res._kinRequestId
    if (res._kinSpecStripped) headers['x-kin-spec-stripped'] = res._kinSpecStripped
    res.writeHead(200, headers)
    applySseSocketTuning(res, { tcpNodelay: resolveNodelay() })
  }

  return { json, writeSSEHeaders, readBody, readRawBody, corsHeaders }
}
