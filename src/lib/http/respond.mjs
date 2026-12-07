/**
 * Shared HTTP helpers for protocol and panel. SSE headers flush immediately
 * and optionally disable Nagle so Claude Code subagent tokens are not delayed.
 */
import crypto from 'node:crypto'
import { computeEtag, matchesEtag } from '../cache/cache-client.mjs'
import { ErrorCode, ErrorType, makeError } from '../core/errors.mjs'
import { CORS_ALLOW_HEADERS, corsHeadersForRequest } from './cors.mjs'

export { CORS_ALLOW_HEADERS } from './cors.mjs'
export const PANEL_STATUS_SYM = Symbol.for('vm2api.panelStatus')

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
      res.writeHead(
        304,
        corsHeadersForRequest(req, {
          ETag: tag,
          'Cache-Control': 'private, no-cache',
          ...(cacheStatus ? { 'X-Snapshot-Cache': cacheStatus } : {}),
        }),
      )
      res.end()
      return true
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
    const forwarded = extractOfficialResponseHeaders(upstreamHeaders)
    const headers = corsHeadersForRequest(requestFromResponse(res), {
      ...forwarded,
      'content-type': 'application/json; charset=utf-8',
      'x-kin-rewrite': cfg.rewrite.enabled ? 'on' : 'off',
    })
    if (res._kinRequestId) headers['x-request-id'] = res._kinRequestId
    if (res._kinSpecStripped) headers['x-kin-spec-stripped'] = res._kinSpecStripped
    if (body?.error?.details?.retryable === false && !Object.hasOwn(headers, 'x-should-retry')) {
      headers['x-should-retry'] = 'false'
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
