/**
 * Inbound OpenAI Responses WebSocket (`GET /v1/responses` Upgrade).
 * Terminal / cluster upgrades stay on their own handlers.
 *
 * Each `response.create` goes through handleProtocol (auth, scope, schedule,
 * billing, logs). Downstream sees JSON frames, never SSE.
 */
import crypto from 'node:crypto'
import { EventEmitter } from 'node:events'
import http from 'node:http'
import { Readable } from 'node:stream'
import { WebSocket, WebSocketServer } from 'ws'
import { computedUpstreamTransport, inferenceWebsocketEnabled } from './codex-route.mjs'
import { DEFAULT_MAX_REQUEST_BYTES, inboundBodyLimit } from '../core/config.mjs'
import { keyScopeFromRequest, resolvePoolAccessForKey } from '../admin/key-scope.mjs'
import { isDbOpen } from '../db/database.mjs'
import { ownerScopeFromRequest } from '../admin/resource-owner.mjs'
import { isOfficialClaudeCodeTraffic } from '../identity/crs-persona.mjs'
import {
  CALLER_SESSION_BODY_KEYS,
  CALLER_SESSION_HEADER_KEYS,
  CLIENT_METADATA_SESSION_KEYS,
  CODEX_WINDOW_HEADER_KEY,
} from '../identity/identity-rewrite.mjs'
import { resolveInferenceBackend } from '../pool/api-protocol.mjs'
import { isPoolZeroInjectMode, requestedPoolIdFromHeaders } from './pool-prompt-policy.mjs'
import { detectInboundPlatform } from './platform-detect.mjs'
import {
  clientBlockErrorOf,
  projectCandidateAccounts,
  resolveRiskReposAsync,
  runUnifiedPreDispatch,
} from './unified-pre-dispatch.mjs'
import { CLIENT_OVERLOAD_429_MESSAGE, ErrorType } from '../core/errors.mjs'
import { SchedulerApiError, SchedulerUnavailableError } from '../scheduler/scheduler-runtime.mjs'

export const RESPONSES_WS_QUEUE_LIMIT = 32
export const RESPONSES_WS_REPLAY_MAX_ITEMS = 32
export const RESPONSES_WS_REPLAY_MAX_BYTES = 8 * 1024 * 1024

export function isResponsesWsPath(pathname) {
  return pathname === '/v1/responses' || pathname === '/responses'
}

export function isProtocolWarmup(body = {}) {
  return body?.generate === false && body?.store !== true
}

export function responsesWsErrorFrame({
  status = 400,
  type = 'invalid_request_error',
  code,
  message,
  param,
  details,
  requestId,
} = {}) {
  const error = { type, code, message }
  if (param) error.param = param
  if (details && typeof details === 'object' && Object.keys(details).length) {
    error.details = details
  }
  const event = { type: 'error', status, error }
  if (requestId) {
    event.request_id = requestId
    event.headers = { 'x-request-id': requestId, 'x-gateway-request-id': requestId }
  }
  return event
}

export function decodeResponseCreate(payload) {
  let value
  try {
    value = JSON.parse(payload)
  } catch {
    return {
      ok: false,
      error: responsesWsErrorFrame({
        code: 'invalid_json',
        message: 'response.create frame must be valid JSON',
      }),
    }
  }
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    return {
      ok: false,
      error: responsesWsErrorFrame({
        code: 'invalid_value',
        message: 'response.create frame must be a JSON object',
        param: 'type',
      }),
    }
  }
  if (value.type !== 'response.create') {
    return {
      ok: false,
      error: responsesWsErrorFrame({
        code: 'invalid_value',
        message: 'unsupported Responses WebSocket message type',
        param: 'type',
      }),
    }
  }
  if (Object.prototype.hasOwnProperty.call(value, 'stream') && value.stream !== true) {
    return {
      ok: false,
      error: responsesWsErrorFrame({
        code: 'invalid_value',
        message: 'Responses WebSocket requests require stream=true',
        param: 'stream',
      }),
    }
  }
  const { type: _type, ...body } = value
  body.stream = true
  return { ok: true, body }
}

export function interruptTargetResponseId(value = {}) {
  const previousId = typeof value.previous_response_id === 'string' ? value.previous_response_id.trim() : ''
  const responseId = typeof value.response_id === 'string' ? value.response_id.trim() : ''
  return previousId || responseId || ''
}

export function decodeResponseInterrupt(payload) {
  let value
  if (typeof payload === 'string') {
    try {
      value = JSON.parse(payload)
    } catch {
      return {
        ok: false,
        error: responsesWsErrorFrame({
          code: 'invalid_json',
          message: 'response.interrupt frame must be valid JSON',
        }),
      }
    }
  } else {
    value = payload
  }
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    return {
      ok: false,
      error: responsesWsErrorFrame({
        code: 'invalid_value',
        message: 'response.interrupt frame must be a JSON object',
        param: 'type',
      }),
    }
  }
  if (value.type !== 'response.interrupt') {
    return {
      ok: false,
      error: responsesWsErrorFrame({
        code: 'invalid_value',
        message: 'unsupported Responses WebSocket message type',
        param: 'type',
      }),
    }
  }
  return { ok: true, value }
}

export function parseResponsesWsClientMessage(raw) {
  let value
  try {
    value = JSON.parse(raw)
  } catch {
    return { kind: 'queue' }
  }
  if (!value || typeof value !== 'object' || Array.isArray(value)) return { kind: 'queue' }
  if (value.type !== 'response.interrupt') return { kind: 'queue' }
  const decoded = decodeResponseInterrupt(value)
  if (!decoded.ok) return { kind: 'interrupt_error', error: decoded.error }
  return { kind: 'interrupt', value: decoded.value }
}

export function responseInterruptAcceptedFrame(value = {}) {
  const frame = { type: 'response.interrupt.accepted' }
  const previousId = typeof value.previous_response_id === 'string' ? value.previous_response_id.trim() : ''
  const responseId = typeof value.response_id === 'string' ? value.response_id.trim() : ''
  if (previousId) frame.previous_response_id = previousId
  else if (responseId) frame.response_id = responseId
  if (typeof value.mode === 'string' && value.mode) frame.mode = value.mode
  return frame
}

function cloneJson(value) {
  if (value == null) return value
  return JSON.parse(JSON.stringify(value))
}

const UPGRADE_SCOPED_SESSION_HEADERS = Object.freeze([
  ...CALLER_SESSION_HEADER_KEYS,
  CODEX_WINDOW_HEADER_KEY,
  'x-codex-turn-state',
  'x-codex-turn-metadata',
  'x-codex-parent-thread-id',
])

const INHERITED_RESPONSE_CONFIG_KEYS = Object.freeze(['instructions', 'tools', 'tool_choice', 'parallel_tool_calls'])

function frameBodySessionFields(body) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) return null
  let out = null
  for (const key of CALLER_SESSION_BODY_KEYS) {
    const raw = body[key]
    if (typeof raw === 'string' && raw.trim()) {
      if (!out) out = {}
      out[key] = raw.trim()
    }
  }
  const meta = body.client_metadata
  if (meta && typeof meta === 'object' && !Array.isArray(meta)) {
    let clientMetaOut = null
    for (const key of CLIENT_METADATA_SESSION_KEYS) {
      const raw = meta[key]
      if (typeof raw === 'string' && raw.trim()) {
        if (!clientMetaOut) clientMetaOut = {}
        clientMetaOut[key] = raw.trim()
      }
    }
    if (clientMetaOut) {
      if (!out) out = {}
      out.client_metadata = clientMetaOut
    }
  }
  return out
}

function frameBodySessionId(body) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) return ''
  for (const key of CALLER_SESSION_BODY_KEYS) {
    const raw = body[key]
    if (typeof raw === 'string' && raw.trim()) return raw.trim()
  }
  const meta = body.client_metadata
  if (meta && typeof meta === 'object' && !Array.isArray(meta)) {
    for (const key of CLIENT_METADATA_SESSION_KEYS) {
      const raw = meta[key]
      if (typeof raw === 'string' && raw.trim()) return raw.trim()
    }
  }
  return ''
}

function extractRequestDefaults(body) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) return null
  let out = null
  for (const key of INHERITED_RESPONSE_CONFIG_KEYS) {
    if (body[key] !== undefined) {
      if (!out) out = {}
      out[key] = cloneJson(body[key])
    }
  }
  return out
}

function upgradeHeaderSessionId(headers = {}) {
  for (const key of CALLER_SESSION_HEADER_KEYS) {
    const raw = headers[key]
    const text = Array.isArray(raw) ? raw[0] : raw
    if (typeof text === 'string' && text.trim()) return text.trim()
  }
  const win = headers[CODEX_WINDOW_HEADER_KEY]
  const winText = Array.isArray(win) ? win[0] : win
  return typeof winText === 'string' ? winText.trim() : ''
}

export function normalizeResponsesInput(input) {
  if (typeof input === 'string') {
    return input ? [{ type: 'message', role: 'user', content: input }] : []
  }
  if (Array.isArray(input)) return cloneJson(input)
  return []
}

export function expandPreviousResponse(body, snapshot) {
  const next = { ...body }
  delete next.previous_response_id
  if (!frameBodySessionId(next) && snapshot?.sessionFields && typeof snapshot.sessionFields === 'object') {
    for (const key of CALLER_SESSION_BODY_KEYS) {
      if (next[key] == null && typeof snapshot.sessionFields[key] === 'string' && snapshot.sessionFields[key]) {
        next[key] = snapshot.sessionFields[key]
      }
    }
    if (
      !frameBodySessionId(next) &&
      snapshot.sessionFields.client_metadata &&
      typeof snapshot.sessionFields.client_metadata === 'object'
    ) {
      const existingMeta =
        next.client_metadata && typeof next.client_metadata === 'object' && !Array.isArray(next.client_metadata)
          ? next.client_metadata
          : {}
      next.client_metadata = { ...cloneJson(snapshot.sessionFields.client_metadata), ...existingMeta }
    }
  }
  if (snapshot?.requestDefaults && typeof snapshot.requestDefaults === 'object') {
    for (const key of INHERITED_RESPONSE_CONFIG_KEYS) {
      if (next[key] === undefined && snapshot.requestDefaults[key] !== undefined) {
        next[key] = cloneJson(snapshot.requestDefaults[key])
      }
    }
  }
  next.input = [
    ...normalizeResponsesInput(snapshot.input),
    ...(Array.isArray(snapshot.output) ? cloneJson(snapshot.output) : []),
    ...normalizeResponsesInput(body.input),
  ]
  return next
}

export function createConnectionReplay({
  maxItems = RESPONSES_WS_REPLAY_MAX_ITEMS,
  maxBytes = RESPONSES_WS_REPLAY_MAX_BYTES,
} = {}) {
  const items = new Map()
  const order = []
  let bytes = 0

  function forget(id) {
    const prev = items.get(id)
    if (!prev) return
    items.delete(id)
    bytes = Math.max(0, bytes - prev.bytes)
  }

  function evict() {
    while (order.length && (order.length > maxItems || bytes > maxBytes)) {
      forget(order.shift())
    }
  }

  return {
    remember(id, snapshot) {
      if (typeof id !== 'string' || !id || !snapshot) return
      forget(id)
      const sessionFields =
        snapshot.sessionFields && typeof snapshot.sessionFields === 'object' ? cloneJson(snapshot.sessionFields) : null
      const requestDefaults =
        snapshot.requestDefaults && typeof snapshot.requestDefaults === 'object'
          ? cloneJson(snapshot.requestDefaults)
          : null
      const wsChainSessionId =
        typeof snapshot.wsChainSessionId === 'string' && snapshot.wsChainSessionId.trim()
          ? snapshot.wsChainSessionId.trim()
          : ''
      const stored = {
        input: cloneJson(snapshot.input),
        output: Array.isArray(snapshot.output) ? cloneJson(snapshot.output) : [],
        sessionFields,
        requestDefaults,
        ...(wsChainSessionId ? { wsChainSessionId } : {}),
        bytes: 0,
      }
      stored.bytes = Buffer.byteLength(
        JSON.stringify({
          id,
          input: stored.input,
          output: stored.output,
          ...(stored.sessionFields ? { sessionFields: stored.sessionFields } : {}),
          ...(stored.requestDefaults ? { requestDefaults: stored.requestDefaults } : {}),
          ...(stored.wsChainSessionId ? { wsChainSessionId: stored.wsChainSessionId } : {}),
        }),
      )
      items.set(id, stored)
      order.push(id)
      bytes += stored.bytes
      evict()
    },
    resolve(previousId) {
      if (!previousId) return { ok: true, known: false }
      const stored = items.get(previousId)
      if (!stored) {
        return {
          ok: false,
          error: responsesWsErrorFrame({
            code: 'previous_response_not_found',
            message:
              'previous_response_id is not from this WebSocket connection; resend the full input history without it',
          }),
        }
      }
      return {
        ok: true,
        known: true,
        snapshot: {
          input: stored.input,
          output: stored.output,
          ...(stored.sessionFields ? { sessionFields: cloneJson(stored.sessionFields) } : {}),
          ...(stored.requestDefaults ? { requestDefaults: cloneJson(stored.requestDefaults) } : {}),
          ...(stored.wsChainSessionId ? { wsChainSessionId: stored.wsChainSessionId } : {}),
        },
      }
    },
  }
}

function headerMap(headers = {}) {
  const out = {}
  for (const [key, value] of Object.entries(headers)) {
    const name = String(key).toLowerCase()
    if (name === 'connection' || name === 'upgrade' || name.startsWith('sec-websocket-')) continue
    out[name] = value
  }
  return out
}

function contentTypeOf(headers = {}) {
  return String(headers['content-type'] || headers['Content-Type'] || '').toLowerCase()
}

export function createSseJsonBridge() {
  let buf = ''
  const dataLines = []
  const frames = []
  let terminal = null
  let responseId = null
  let terminalOutput = null
  let fallbackOutput = null
  const doneItemsByIndex = new Map()
  const doneItemsUnindexed = []
  let incompleteReason = null

  function takeData() {
    if (!dataLines.length) return null
    const data = dataLines.join('\n')
    dataLines.length = 0
    return data
  }

  function ingestParsed(parsed) {
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return
    const type = parsed.type
    const id = parsed.response?.id
    if (typeof id === 'string' && id) responseId = id
    if (
      type === 'response.output_item.done' &&
      parsed.item &&
      typeof parsed.item === 'object' &&
      !Array.isArray(parsed.item)
    ) {
      if (Number.isInteger(parsed.output_index) && parsed.output_index >= 0) {
        doneItemsByIndex.set(parsed.output_index, parsed.item)
      } else {
        doneItemsUnindexed.push(parsed.item)
      }
    }
    if (Array.isArray(parsed.response?.output)) {
      if (type === 'response.completed' || type === 'response.incomplete' || type === 'response.failed') {
        terminalOutput = parsed.response.output
      } else if (type !== 'response.created' && type !== 'response.in_progress' && parsed.response.output.length > 0) {
        fallbackOutput = parsed.response.output
      }
    }
    if (type === 'response.completed') terminal = 'completed'
    else if (type === 'response.failed') terminal = 'failed'
    else if (type === 'response.incomplete') {
      terminal = 'incomplete'
      incompleteReason = parsed.response?.incomplete_details?.reason || null
    } else if (type === 'error') terminal = 'error'
    frames.push(parsed)
  }

  function resolvedOutput() {
    const streamed = [
      ...[...doneItemsByIndex.entries()].sort((a, b) => a[0] - b[0]).map(([, item]) => item),
      ...doneItemsUnindexed,
    ]
    if (Array.isArray(terminalOutput) && terminalOutput.length >= streamed.length && terminalOutput.length > 0) {
      return terminalOutput
    }
    if (streamed.length > 0) return streamed
    if (Array.isArray(fallbackOutput) && fallbackOutput.length > 0) return fallbackOutput
    return []
  }

  function flushEvent() {
    const data = takeData()
    if (data == null || data === '[DONE]') return
    try {
      ingestParsed(JSON.parse(data))
    } catch {
      // Kernel / hop garbage is not turned into a successful completed frame.
    }
  }

  function pushLine(line) {
    const raw = line.endsWith('\r') ? line.slice(0, -1) : line
    if (raw === '') {
      flushEvent()
      return
    }
    if (raw.startsWith('event:')) {
      flushEvent()
      return
    }
    if (raw.startsWith('data:')) dataLines.push(raw.slice(5).replace(/^ /, ''))
  }

  return {
    push(chunk) {
      buf += String(chunk ?? '')
      const parts = buf.split('\n')
      buf = parts.pop() ?? ''
      for (const line of parts) pushLine(line)
    },
    finish() {
      if (buf) {
        pushLine(buf)
        buf = ''
      }
      flushEvent()
    },
    get frames() {
      return frames
    },
    get terminal() {
      return terminal
    },
    snapshot() {
      if (!responseId) return null
      return { id: responseId, output: resolvedOutput(), incompleteReason }
    },
  }
}

function createProtocolReq(upgradeReq, body) {
  const payload = Buffer.from(JSON.stringify(body))
  const req = Readable.from([payload])
  req.method = 'POST'
  req.url = '/v1/responses'
  req.httpVersion = '1.1'
  req.socket = upgradeReq.socket
  req.connection = upgradeReq.socket
  req.complete = false
  req.aborted = false
  const headers = {
    ...headerMap(upgradeReq.headers),
    'content-type': 'application/json',
    'content-length': String(payload.length),
  }
  // Never inherit an upgrade-level client request id across individual WS turns.
  delete headers['x-request-id']
  delete headers['x-client-request-id']
  // If a pooled/multiplexed WS frame carries a session key that differs from
  // the upgrade handshake's session header, drop upgrade-scoped session and
  // turn-state headers so per-frame routing and stickiness stay isolated.
  const bodySid = frameBodySessionId(body)
  const upgradeSid = upgradeHeaderSessionId(headers)
  if (bodySid && upgradeSid && bodySid !== upgradeSid) {
    for (const name of UPGRADE_SCOPED_SESSION_HEADERS) delete headers[name]
  }
  req.headers = headers
  req.apiKeyKind = upgradeReq.apiKeyKind
  req.apiKeyRecord = upgradeReq.apiKeyRecord
  req.presentedApiKey = upgradeReq.presentedApiKey
  req.panelUser = upgradeReq.panelUser
  req.panelRole = upgradeReq.panelRole
  req.panelUserId = upgradeReq.panelUserId
  req.panelVmCreateQuota = upgradeReq.panelVmCreateQuota
  req.abort = () => {
    if (req.aborted) return
    req.aborted = true
    req.emit('aborted')
  }
  return req
}

function createProtocolRes() {
  const res = new EventEmitter()
  res.statusCode = 200
  res.headersSent = false
  res.writableEnded = false
  res.destroyed = false
  res.closed = false
  res._headers = {}
  res.writeHead = function writeHead(status, headers) {
    this.statusCode = status
    for (const [name, value] of Object.entries(headers || {})) {
      this._headers[String(name).toLowerCase()] = value
    }
    this.headersSent = true
  }
  res.setHeader = function setHeader(name, value) {
    this._headers[String(name).toLowerCase()] = value
  }
  res.write = function write(chunk, encoding, cb) {
    const text = chunk == null ? '' : Buffer.isBuffer(chunk) ? chunk.toString('utf8') : String(chunk)
    this.emit('chunk', text)
    const done = typeof encoding === 'function' ? encoding : cb
    if (typeof done === 'function') done()
    return true
  }
  res.end = function end(chunk, encoding, cb) {
    if (chunk && typeof chunk !== 'function') this.write(chunk)
    this.writableEnded = true
    this.closed = true
    this.emit('finish')
    this.emit('close')
    const done = typeof chunk === 'function' ? chunk : typeof encoding === 'function' ? encoding : cb
    if (typeof done === 'function') done()
  }
  res.destroy = function destroy() {
    if (this.destroyed) return
    this.destroyed = true
    this.closed = true
    this.emit('close')
  }
  return res
}

function sendFrame(ws, event) {
  if (!ws || ws.readyState !== WebSocket.OPEN) return false
  ws.send(JSON.stringify(event))
  return true
}

function httpErrorToFrame(status, raw) {
  let parsed = raw
  if (typeof raw === 'string') {
    try {
      parsed = JSON.parse(raw)
    } catch {
      parsed = null
    }
  }
  const err = parsed?.error || parsed
  if (err && typeof err === 'object' && (err.code || err.message || err.type)) {
    return responsesWsErrorFrame({
      status: status || 400,
      type: err.type || 'invalid_request_error',
      code: err.code || 'invalid_request_error',
      message: err.message || 'request failed',
      param: err.param,
      details: err.details,
    })
  }
  return responsesWsErrorFrame({
    status: status || 502,
    type: 'api_error',
    code: 'upstream_error',
    message: 'Upstream request failed',
  })
}

function writeHttpSocket(socket, status, body) {
  const payload = JSON.stringify(body)
  const reason = http.STATUS_CODES[status] || 'Error'
  socket.write(
    `HTTP/1.1 ${status} ${reason}\r\n` +
      'Content-Type: application/json; charset=utf-8\r\n' +
      'Connection: close\r\n' +
      `Content-Length: ${Buffer.byteLength(payload)}\r\n` +
      `\r\n${payload}`,
  )
  socket.destroy()
}

export function createResponsesWsHandler({
  handleProtocol,
  requireAuth,
  requireAuthAsync,
  json,
  getRouting,
  maxBodyBytes = DEFAULT_MAX_REQUEST_BYTES,
  cfg = null,
  settings = null,
  refusalGuards = null,
  refusalDevices = null,
  refusalSessions = null,
  accountQuota = null,
  apiKeyStore = null,
  preDispatch = null,
  schedulerRuntime = null,
  getSchedulerRuntime = null,
  healthMonitor = null,
  getHealthMonitor = null,
  poolsRepo = null,
} = {}) {
  const resolveSchedulerRuntime = () =>
    (typeof getSchedulerRuntime === 'function' ? getSchedulerRuntime() : schedulerRuntime) || null
  const resolveHealthMonitor = () =>
    (typeof getHealthMonitor === 'function' ? getHealthMonitor() : healthMonitor) || null
  const wss = new WebSocketServer({ noServer: true, maxPayload: maxBodyBytes })

  function handshakeRes(socket) {
    return {
      statusCode: 200,
      headersSent: false,
      _headers: {},
      setHeader(name, value) {
        this._headers[String(name).toLowerCase()] = value
      },
      writeHead(status, headers) {
        this.statusCode = status
        for (const [name, value] of Object.entries(headers || {})) {
          this._headers[String(name).toLowerCase()] = value
        }
        this.headersSent = true
      },
      end(data) {
        const payload = data == null ? '' : Buffer.isBuffer(data) ? data.toString('utf8') : String(data)
        const status = this.statusCode || 500
        const reason = http.STATUS_CODES[status] || 'Error'
        const headers = { connection: 'close', ...(this._headers || {}) }
        if (!headers['content-length'] && payload) headers['content-length'] = String(Buffer.byteLength(payload))
        let out = `HTTP/1.1 ${status} ${reason}\r\n`
        for (const [key, value] of Object.entries(headers)) out += `${key}: ${value}\r\n`
        out += `\r\n${payload}`
        try {
          socket.write(out)
        } catch {}
        socket.destroy()
      },
    }
  }

  function rejectNewWs(socket, routing) {
    if (inferenceWebsocketEnabled(routing)) return false
    const body = {
      error: {
        type: 'permission_error',
        code: 'websocket_disabled',
        message: 'Responses WebSocket is disabled',
      },
    }
    if (typeof json === 'function') json(handshakeRes(socket), 403, body)
    else writeHttpSocket(socket, 403, body)
    return true
  }

  function attach(ws, upgradeReq) {
    const replay = createConnectionReplay()
    const queue = []
    let connectionSessionId = ''
    let queuedBytes = 0
    let busy = false
    let closed = false
    let currentReq = null
    let currentRes = null
    let activeResponseId = null
    let activeHopCompleted = false
    let liveInterrupt = null

    const abortCurrent = () => {
      try {
        currentReq?.abort?.()
      } catch {}
      try {
        currentRes?.destroy?.()
      } catch {}
    }

    const pump = async () => {
      if (busy) return
      busy = true
      try {
        while (!closed && queue.length) {
          const payload = queue.shift()
          queuedBytes -= Buffer.byteLength(payload)
          const decoded = decodeResponseCreate(payload)
          if (!decoded.ok) {
            sendFrame(ws, decoded.error)
            continue
          }
          const routing = typeof getRouting === 'function' ? getRouting() || {} : {}
          if (!inferenceWebsocketEnabled(routing)) {
            sendFrame(
              ws,
              responsesWsErrorFrame({
                status: 403,
                type: 'permission_error',
                code: 'websocket_disabled',
                message: 'Responses WebSocket is disabled',
              }),
            )
            continue
          }
          if (isProtocolWarmup(decoded.body) && computedUpstreamTransport(routing) === 'http') {
            sendFrame(
              ws,
              responsesWsErrorFrame({
                status: 400,
                type: 'invalid_request_error',
                code: 'unsupported_prewarm',
                message: 'generate=false warmup requires upstream WebSocket',
              }),
            )
            continue
          }
          let hopBody = { ...decoded.body, stream: true }
          let wsChainSessionId = ''
          const previousId = typeof hopBody.previous_response_id === 'string' ? hopBody.previous_response_id.trim() : ''
          if (previousId) {
            const resolved = replay.resolve(previousId)
            if (!resolved.ok) {
              sendFrame(ws, resolved.error)
              continue
            }
            wsChainSessionId = resolved.snapshot?.wsChainSessionId || ''
            hopBody = expandPreviousResponse(hopBody, resolved.snapshot)
          }
          if (!wsChainSessionId && !frameBodySessionId(hopBody) && !upgradeHeaderSessionId(upgradeReq.headers)) {
            if (!connectionSessionId) connectionSessionId = crypto.randomUUID()
            wsChainSessionId = connectionSessionId
          }
          activeResponseId = null
          activeHopCompleted = false
          liveInterrupt = null
          const req = createProtocolReq(upgradeReq, hopBody)
          req._responsesWsReplay = previousId ? { previous_response_id: previousId } : {}
          if (wsChainSessionId) req._responsesWsChainSessionId = wsChainSessionId
          req._onCodexInterruptReady = (info) => {
            if (currentReq === req && !activeHopCompleted) liveInterrupt = info
          }
          const activeRt = resolveSchedulerRuntime()
          if (activeRt) req._schedulerRuntime = activeRt
          currentReq = req

          const activeHealthMonitor = resolveHealthMonitor()
          const activeHpCfg = activeHealthMonitor?.getConfig?.()
          const panelDiagnostics =
            req?.apiKeyKind === 'master' && Boolean(req?.headers?.['x-kin-pin-vm'] || req?.headers?.['x-kin-vm-id'])
          const official = isOfficialClaudeCodeTraffic(req.headers, hopBody)
          const healthProbeBypass =
            activeHpCfg?.cache_default?.enabled === true &&
            !panelDiagnostics &&
            activeHealthMonitor?.decide?.(req.headers, hopBody, 'openai.responses', { officialTraffic: official })
              ?.action === 'cache'

          if (!healthProbeBypass) {
            // Frame-level pre-dispatch JEV gate: every `response.create` frame
            // must clear JEV BEFORE handleProtocol/slot admission. Blocked frames
            // receive a standardized WS error frame while the socket stays alive.
            const detected = detectInboundPlatform(hopBody?.model)
            const framePlatform = detected?.ok ? detected.platform : ''
            const rawBackend = resolveInferenceBackend(req)
            const frameBackend = rawBackend === 'api' ? 'api' : 'oauth'
            const frameKeyScope = keyScopeFromRequest(req)
            const frameOwnerScope = ownerScopeFromRequest(req, apiKeyStore?.users)
            const frameCandidates =
              frameBackend === 'api' || !cfg?.paths?.project
                ? null
                : projectCandidateAccounts({
                    projectRoot: cfg.paths.project,
                    keyScope: frameKeyScope,
                    ownerScope: frameOwnerScope,
                    platform: framePlatform,
                    accountQuota,
                  })
            const frameChannel =
              framePlatform === 'gemini' ? 'gemini' : framePlatform === 'openai' ? 'openai' : 'anthropic'
            let frameEffectivePool = req._poolAccess?.effectivePool || null
            if (!frameEffectivePool && (poolsRepo || isDbOpen())) {
              try {
                const access = resolvePoolAccessForKey({
                  key: req.apiKeyRecord || null,
                  apiKeyKind: req.apiKeyKind || null,
                  requestedPoolId: requestedPoolIdFromHeaders(req.headers),
                  model: hopBody?.model || null,
                  poolsRepo,
                  ownerScope: frameOwnerScope,
                })
                if (access?.ok) frameEffectivePool = access.effectivePool || null
              } catch {}
            }
            const zeroInject = isPoolZeroInjectMode(frameEffectivePool, routing, {
              nodeProvider: framePlatform || frameChannel,
            })
            const riskState = await resolveRiskReposAsync({ settings, refusalGuards, refusalDevices, refusalSessions })
            const preDispatchInput = {
              req,
              inbound: hopBody,
              body: hopBody,
              headers: req.headers,
              official,
              zeroInject,
              distillRules: cfg?.distill,
              policy: riskState.policy,
              settings,
              repo: riskState.repo,
              devices: riskState.devices,
              sessions: riskState.sessions,
              candidateAccounts: frameCandidates,
              poolJevProfile:
                frameEffectivePool?.jev_profile || req.poolJevProfile || req.apiKeyRecord?.jev_profile || null,
              channel: frameChannel,
              backend: frameBackend,
              openaiPlatform: framePlatform === 'openai',
            }
            let frameDecision = null
            try {
              frameDecision =
                typeof preDispatch === 'function'
                  ? await preDispatch(preDispatchInput)
                  : await runUnifiedPreDispatch(preDispatchInput)
            } catch (error) {
              console.warn('[responses-ws] pre-dispatch gate error', error?.code || error?.name || 'unknown_error')
              currentReq = null
              sendFrame(
                ws,
                responsesWsErrorFrame({
                  status: panelDiagnostics ? 503 : 429,
                  type: ErrorType.OVERLOADED,
                  code: 'policy_gate_error',
                  message: panelDiagnostics ? 'Pre-dispatch policy check failed' : CLIENT_OVERLOAD_429_MESSAGE,
                  ...(!panelDiagnostics ? { details: { retry_after_sec: 1 } } : {}),
                }),
              )
              continue
            }
            if (closed) return
            if (frameDecision?.action === 'block') {
              currentReq = null
              const clientErr = clientBlockErrorOf(frameDecision)
              sendFrame(
                ws,
                responsesWsErrorFrame({
                  status: clientErr.status,
                  type: clientErr.type,
                  code: clientErr.code,
                  message: clientErr.message,
                  details: clientErr.details,
                  requestId: clientErr.requestId,
                }),
              )
              continue
            }
            if (frameDecision) req._preDispatchDecision = frameDecision
          }

          let hopClientAborted = false
          const res = createProtocolRes()
          currentRes = res
          const bridge = createSseJsonBridge()
          let jsonBody = ''
          const flushBridge = () => {
            for (const frame of bridge.frames) sendFrame(ws, frame)
            bridge.frames.length = 0
            const snap = bridge.snapshot()
            if (snap?.id) activeResponseId = snap.id
            if (bridge.terminal === 'completed') activeHopCompleted = true
          }
          req.once('aborted', () => {
            if (bridge.terminal === 'completed' || activeHopCompleted) return
            hopClientAborted = true
          })
          res.on('chunk', (text) => {
            if (contentTypeOf(res._headers).includes('application/json')) {
              jsonBody += text
              return
            }
            bridge.push(text)
            flushBridge()
          })
          try {
            await handleProtocol(req, res, 'openai.responses', '/v1/responses')
          } catch (error) {
            console.warn('[responses-ws] request failed', error?.code || error?.name || 'unknown_error')
            if (!res.writableEnded) res.end()
            const wsPanelDiag =
              req?.apiKeyKind === 'master' && Boolean(req?.headers?.['x-kin-pin-vm'] || req?.headers?.['x-kin-vm-id'])
            if (error instanceof SchedulerUnavailableError || error?.code === 'scheduler_unavailable') {
              sendFrame(
                ws,
                responsesWsErrorFrame({
                  status: wsPanelDiag ? 503 : 429,
                  type: wsPanelDiag ? 'api_error' : ErrorType.OVERLOADED,
                  code: 'scheduler_unavailable',
                  message: wsPanelDiag
                    ? error?.message || 'Rust scheduler sidecar is unavailable'
                    : CLIENT_OVERLOAD_429_MESSAGE,
                  details: { retry_after_sec: 1 },
                }),
              )
            } else if (error instanceof SchedulerApiError) {
              const rawStatus = error.status || 503
              const status = !wsPanelDiag && rawStatus === 503 ? 429 : rawStatus
              sendFrame(
                ws,
                responsesWsErrorFrame({
                  status,
                  type:
                    !wsPanelDiag && rawStatus === 503
                      ? ErrorType.OVERLOADED
                      : status === 429
                        ? 'rate_limit_error'
                        : status === 403
                          ? 'permission_error'
                          : status === 422
                            ? 'invalid_request_error'
                            : 'api_error',
                  code: error.code || 'scheduler_error',
                  message:
                    !wsPanelDiag && rawStatus === 503
                      ? CLIENT_OVERLOAD_429_MESSAGE
                      : error.message || 'scheduler request rejected',
                  ...(error.retryAfterSec
                    ? { details: { retry_after_sec: error.retryAfterSec } }
                    : !wsPanelDiag && rawStatus === 503
                      ? { details: { retry_after_sec: 1 } }
                      : {}),
                }),
              )
            } else {
              sendFrame(
                ws,
                responsesWsErrorFrame({
                  status: 500,
                  type: 'api_error',
                  code: 'api_error',
                  message: 'Responses request failed',
                }),
              )
            }
            continue
          } finally {
            currentReq = null
            currentRes = null
            liveInterrupt = null
          }
          if (closed) return
          bridge.finish()
          flushBridge()
          if (hopClientAborted && bridge.terminal !== 'completed') continue
          if (contentTypeOf(res._headers).includes('application/json')) {
            sendFrame(ws, httpErrorToFrame(res.statusCode, jsonBody))
            continue
          }
          const snap = bridge.snapshot()
          if (
            bridge.terminal === 'completed' ||
            (bridge.terminal === 'incomplete' && snap?.incompleteReason === 'interrupted')
          ) {
            // Completed turns and interrupted turns with final output enter the
            // connection replay cache so follow-ups keep an exact verified prefix.
            if (snap) {
              const sessionFields = frameBodySessionFields(hopBody)
              const requestDefaults = extractRequestDefaults(hopBody)
              replay.remember(snap.id, {
                input: hopBody.input,
                output: snap.output,
                ...(sessionFields ? { sessionFields } : {}),
                ...(requestDefaults ? { requestDefaults } : {}),
                ...(wsChainSessionId ? { wsChainSessionId } : {}),
              })
            }
            continue
          }
          if (bridge.terminal === 'error' || bridge.terminal === 'failed' || bridge.terminal === 'incomplete') continue
          sendFrame(
            ws,
            responsesWsErrorFrame({
              status: res.statusCode && res.statusCode >= 400 ? res.statusCode : 502,
              type: 'upstream_error',
              code: 'incomplete_response',
              message: 'Assistant hop ended without a terminal Responses event',
            }),
          )
        }
      } finally {
        busy = false
        currentReq = null
      }
    }

    ws.on('message', (data, isBinary) => {
      if (closed) return
      if (isBinary) {
        closed = true
        try {
          ws.close(1003, 'Responses WebSocket accepts text frames only')
        } catch {}
        abortCurrent()
        return
      }
      const raw = String(data)
      const clientMessage = parseResponsesWsClientMessage(raw)
      if (clientMessage.kind === 'interrupt_error') {
        sendFrame(ws, clientMessage.error)
        return
      }
      if (clientMessage.kind === 'interrupt') {
        const routing = typeof getRouting === 'function' ? getRouting() || {} : {}
        if (!inferenceWebsocketEnabled(routing)) {
          sendFrame(
            ws,
            responsesWsErrorFrame({
              status: 403,
              type: 'permission_error',
              code: 'websocket_disabled',
              message: 'Responses WebSocket is disabled',
            }),
          )
          return
        }
        const targetId = interruptTargetResponseId(clientMessage.value)
        const shouldAbort =
          currentReq && !activeHopCompleted && (!targetId || (activeResponseId && targetId === activeResponseId))
        if (shouldAbort && liveInterrupt && activeResponseId) {
          const handle = liveInterrupt
          const targetRespId = activeResponseId
          const rawFrame = clientMessage.value
          handle
            .interrupt(targetRespId)
            .then((outcome) => {
              if (closed) return
              if (
                outcome?.accepted === true ||
                (outcome?.ok && outcome?.accepted !== false && outcome?.status !== 409)
              ) {
                return
              }
              if (outcome?.status === 409) {
                if (!activeHopCompleted && currentReq) {
                  sendFrame(ws, {
                    type: 'response.interrupt.failed',
                    ...(rawFrame.previous_response_id
                      ? { previous_response_id: rawFrame.previous_response_id }
                      : { response_id: targetRespId }),
                    error: {
                      type: 'invalid_request_error',
                      code: 'interrupt_unavailable',
                      message: 'Active upstream WebSocket cannot forward interrupt',
                    },
                  })
                }
                return
              }
              if (!activeHopCompleted && currentReq) abortCurrent()
              sendFrame(ws, responseInterruptAcceptedFrame(rawFrame))
            })
            .catch(() => {
              if (closed) return
              if (!activeHopCompleted && currentReq) abortCurrent()
              sendFrame(ws, responseInterruptAcceptedFrame(rawFrame))
            })
          return
        }
        if (shouldAbort) abortCurrent()
        sendFrame(ws, responseInterruptAcceptedFrame(clientMessage.value))
        return
      }
      const routing = typeof getRouting === 'function' ? getRouting() || {} : {}
      const bytes = Buffer.byteLength(raw)
      if (bytes + queuedBytes > inboundBodyLimit(routing, maxBodyBytes)) {
        closed = true
        ws.close(1009, 'Responses WebSocket receive buffer exceeds request body limit')
        abortCurrent()
        return
      }
      if (queue.length >= RESPONSES_WS_QUEUE_LIMIT) {
        sendFrame(
          ws,
          responsesWsErrorFrame({
            code: 'websocket_queue_full',
            message: 'Responses WebSocket receive queue is full',
          }),
        )
        closed = true
        try {
          ws.close(1008, 'Responses WebSocket receive queue is full')
        } catch {}
        abortCurrent()
        return
      }
      queue.push(raw)
      queuedBytes += bytes
      pump().catch((error) => {
        console.warn('[responses-ws] connection failed', error?.code || error?.name || 'unknown_error')
        sendFrame(
          ws,
          responsesWsErrorFrame({
            status: 500,
            type: 'api_error',
            code: 'api_error',
            message: 'Responses connection failed',
          }),
        )
      })
    })
    ws.on('close', () => {
      closed = true
      queue.length = 0
      queuedBytes = 0
      abortCurrent()
    })
    ws.on('error', () => {
      closed = true
      abortCurrent()
    })
  }

  function handleUpgrade(req, socket, head) {
    let pathname = '/v1/responses'
    try {
      pathname = new URL(req.url || '/', 'http://local').pathname
    } catch {
      return false
    }
    if (!isResponsesWsPath(pathname)) return false
    const routing = typeof getRouting === 'function' ? getRouting() || {} : {}
    if (rejectNewWs(socket, routing)) return true
    const res = handshakeRes(socket)
    const authFn = typeof requireAuthAsync === 'function' ? requireAuthAsync : requireAuth
    if (typeof authFn === 'function') {
      const destroySocket = () => {
        try {
          socket.destroy()
        } catch {}
      }
      let authResult
      try {
        authResult = authFn(req, res)
      } catch {
        destroySocket()
        return true
      }
      if (authResult && typeof authResult.then === 'function') {
        socket.on('error', destroySocket)
        socket.pause?.()
        Promise.resolve(authResult).then(
          (ok) => {
            socket.removeListener('error', destroySocket)
            if (!ok || socket.destroyed || !socket.writable) return
            const latestRouting = typeof getRouting === 'function' ? getRouting() || {} : {}
            if (rejectNewWs(socket, latestRouting)) return
            socket.resume?.()
            wss.handleUpgrade(req, socket, head, (ws) => attach(ws, req))
          },
          () => {
            socket.removeListener('error', destroySocket)
            destroySocket()
          },
        )
        return true
      }
      if (!authResult) return true
    }
    wss.handleUpgrade(req, socket, head, (ws) => attach(ws, req))
    return true
  }

  return { handleUpgrade, wss }
}
