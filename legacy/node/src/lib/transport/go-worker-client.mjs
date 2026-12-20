import http from 'node:http'
import { randomUUID } from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { StringDecoder } from 'node:string_decoder'
import { resolveStreamIdleTimeoutMs } from '../core/config.mjs'
import { prepareOutboundHeaders } from '../protocol/outbound-attempt.mjs'
import {
  alignSamplingWithThinking,
  rectifyAnthropicToolReferences,
  sanitizeAnthropicBodyForBetaTokens,
} from '../protocol/anthropic-policy.mjs'
import { prepareCliNodeRequest, prepareCragRequest } from '../protocol/kernel-request.mjs'
import { rectifyCrag321Request } from '../protocol/crag-321-rectifier.mjs'
import { withRequestProtocolBetas } from '../protocol/claude-code-betas.mjs'
import { CLAUDE_CODE_SPEC_VERSION, enforceSpecAtomicBetaPairing } from '../protocol/claude-code-spec.mjs'
import { pinThreadBetas, rememberThreadTurn } from '../protocol/thread-betas.mjs'
import { applyThinkingDisplay, ensureOfficialPrintThinking, thinkingDisplayMode } from '../protocol/thinking.mjs'
import { modelDirectiveForCrag } from '../protocol/model-policy.mjs'
import { capOutboundBody } from '../protocol/outbound-snapshot.mjs'
import { cacheTtlFromRouting } from '../protocol/cache-ttl.mjs'
import { ccEntrypointFromRouting, stripSubagentBilling } from '../identity/crs-persona.mjs'
import { derivePurifiedParentSessionId } from '../identity/identity-rewrite.mjs'
import { cragEnvFromSpec, isPromptSpecV1Caps, sanitizePromptSpec } from '../identity/system-prompt-spec.mjs'
import { sanitizeCragEnv } from '../protocol/crag-whitelist.mjs'
import { deriveAccountSlotSessionId } from '../identity/tool-id-mapping.mjs'
import { getSlotSessionEpoch } from '../protocol/issued-tool-replay.mjs'
import { sealClaudeCodeCch } from '../identity/cch.mjs'
import {
  canRefreshCredential,
  credentialModeFromOauth,
  isAnySetupTokenMode,
  isApiKeyMode,
} from '../oauth/credential-mode.mjs'
import { isCrsMock, writeCrsTrace, mockCrsPayload, emitMockSse } from './crs-mock.mjs'
import {
  classifyCredentialRefresh,
  expiresAtToMs,
  hasAccessPresence,
  hasCredentialPresence,
  hasRefreshPresence,
  needsRefresh,
  readWorkerCredentialFile,
  refreshErrorCodeOf,
  REFRESH_SKEW_MS,
  stripWorkerCredentialEmail,
  withCredentialRefreshLock,
  writeWorkerCredentialFile,
  ensureOfficialCredentialLink,
  slotUidGidFromHomeDir,
} from '../oauth/oauth-credentials.mjs'
export { withCredentialRefreshLock }
import { probeAttemptGuard, runSlotOauth } from './slot-oauth.mjs'
import { slotHost } from '../vm/slot-host.mjs'
import { ensureRemoteOfficialCredentialLink } from '../cluster/remote-slot-files.mjs'
import { isHeadlessBridgeCaps, isNativeCragV3Plus, normalizeSessionIdleTtlSeconds } from '../vm/slot-engine.mjs'
export { isNativeCragV3Plus }
import {
  cragConsumesModelDirective,
  cragV2KernelActive,
  readSlotKernelConfig,
  validateCallerCwd,
} from '../protocol/crag-print-prompt.mjs'
import { applyClaudeSSELineToMessage, createClaudeMessageAssembler } from '../protocol/convert.mjs'
import {
  clientCancelledResult,
  ErrorCode,
  isClaudeSlotOAuthError,
  isClientCancelledResult,
  isCompleteAssistantMessage,
  isWrapConnectionError,
  mapUpstreamError,
} from '../core/errors.mjs'
import { extraHeadersFromLimitError } from '../pool/quota-window.mjs'
import { createStreamTiming } from '../protocol/stream-timing.mjs'
import { correlationIdForLog } from '../protocol/log-fields.mjs'
import { mergeUsage } from '../protocol/openai-usage.mjs'
import { ensureRedaction, maskJson, restoreJsonValue, createSseRestorer } from '../redaction/runtime.mjs'
import { inferenceCodec } from './inference-codec.mjs'
import { parseWorkerJson as parseJson } from './inference-codec-json.mjs'
import { vmNodeId } from '../cluster/placement.mjs'
import {
  createNativeHandoffState,
  consumeNativeHandoffStream,
  negotiateNativeHandoff,
  negotiateProviderResult,
} from '../protocol/native-handoff.mjs'

const MAX_BODY = 64 * 1024 * 1024
const MAX_GATEWAY_CLOCK_MS = 86_400_000
const CRAG_HEADER_ALLOWANCE_MS = 5_000

export function workerPaths(exec = {}) {
  const slotRoot = exec.homeDir ? path.dirname(exec.homeDir) : null
  const runDir =
    exec.runRoot && exec.vm?.id
      ? path.join(exec.runRoot, exec.vm.id)
      : exec.vm?.runtime?.worker_run_dir || (slotRoot ? path.join(slotRoot, 'run') : null)
  return {
    runDir,
    socketPath: exec.vm?.runtime?.worker_socket || (runDir ? path.join(runDir, 'worker.sock') : null),
    tokenPath: exec.vm?.runtime?.worker_token_file || (runDir ? path.join(runDir, 'internal.token') : null),
  }
}

function readInternalToken(exec) {
  const { tokenPath } = workerPaths(exec)
  if (!tokenPath) return ''
  try {
    return fs.readFileSync(tokenPath, 'utf8').trim()
  } catch {
    return ''
  }
}

class InferencePostDenied extends Error {
  constructor(result) {
    super('inference admission denied')
    this.result = result
  }
}

async function checkInferencePost(beforeInferencePost) {
  const rejection = await beforeInferencePost()
  if (rejection) throw new InferencePostDenied(rejection)
}

async function workerRequest(
  exec,
  {
    method = 'GET',
    requestPath,
    body = null,
    signal,
    timeoutMs = 180000,
    timeoutMode = 'overall',
    headers = {},
    maxRequestBytes = 0,
    logicalSize = 0,
    inference = false,
    onRequestStarted,
    beforeInferencePost,
    requireInternalToken = false,
  } = {},
) {
  if (signal?.aborted) throw Object.assign(new Error('The operation was aborted'), { code: 'ABORT_ERR' })
  const { socketPath } = workerPaths(exec)
  if (!socketPath) {
    throw Object.assign(new Error('slot worker socket is not configured'), { code: 'worker_socket_missing' })
  }
  const payload =
    body == null
      ? null
      : Buffer.isBuffer(body)
        ? body
        : inference
          ? await inferenceCodec.encode(body, { signal })
          : Buffer.from(typeof body === 'string' ? body : JSON.stringify(body))
  // Non-managed inference may serialize on an async codec. Authorize after it, before opening HTTP.
  if (beforeInferencePost && !signal?.aborted) await checkInferencePost(beforeInferencePost)
  if (signal?.aborted) throw Object.assign(new Error('The operation was aborted'), { code: 'ABORT_ERR' })
  return new Promise((resolve, reject) => {
    const checkedBytes = logicalSize > 0 ? logicalSize : payload?.length || 0
    // Include the headers, session metadata and request_id added around the caller's body.
    if (maxRequestBytes > 0 && checkedBytes > maxRequestBytes) {
      reject(
        Object.assign(new Error(`Request envelope exceeds ${maxRequestBytes} bytes`), {
          status: 413,
          code: 'body_too_large',
        }),
      )
      return
    }
    const internalToken = readInternalToken(exec)
    if (requireInternalToken && !internalToken) {
      reject(Object.assign(new Error('slot worker internal token is not configured'), { code: 'worker_token_missing' }))
      return
    }
    const requestHeaders = { ...headers }
    if (payload) {
      const hasContentType = Object.keys(requestHeaders).some((key) => key.toLowerCase() === 'content-type')
      if (!hasContentType) requestHeaders['content-type'] = 'application/json'
      requestHeaders['content-length'] = String(payload.length)
    }
    if (internalToken) {
      // Rust/Codex kernels use the namespaced header; retain the legacy worker header.
      requestHeaders['x-kin-internal-token'] = internalToken
      requestHeaders['x-internal-token'] = internalToken
    }
    let timer = null
    const clearTimer = () => {
      if (timer) {
        clearTimeout(timer)
        timer = null
      }
    }
    const arm = (ms, message) => {
      clearTimer()
      const wait = Math.max(1, Number(ms) || 0)
      timer = setTimeout(() => {
        req.destroy(Object.assign(new Error(message), { code: 'worker_timeout' }))
      }, wait)
      timer.unref?.()
    }
    const req = http.request(
      {
        socketPath,
        path: requestPath,
        method,
        headers: requestHeaders,
        signal,
      },
      (res) => {
        if (timeoutMode === 'first-byte') clearTimer()
        resolve(res)
      },
    )
    if (timeoutMs != null) arm(timeoutMs, `slot worker timeout after ${timeoutMs}ms`)
    req.once('close', clearTimer)
    req.once('error', reject)
    if (payload) req.write(payload)
    req.end()
    // Once handed to HTTP, the kernel may see the request before 'finish'.
    onRequestStarted?.()
  })
}

function clockMs(value, fallback) {
  const ms = Number(value)
  return Number.isFinite(ms) && ms > 0 ? Math.min(MAX_GATEWAY_CLOCK_MS, Math.max(1, Math.round(ms))) : fallback
}

function nativeCragRequest(exec, cragPrint) {
  return (
    cragPrint !== false &&
    cragV2KernelActive({
      vm: exec?.vm,
      health: exec?.workerStatus,
      kernelConfig: readSlotKernelConfig(exec?.homeDir),
    })
  )
}

async function inferenceRequest(
  exec,
  {
    envelope,
    requestId,
    gatewayRequestId = null,
    stream,
    deliveryMode,
    managedCrag,
    nativeHandoff = false,
    tenantId,
    slotWaitDeadlineMs,
    timeoutMs,
    idleTimeoutMs,
    routing,
    requestPath,
    beforeInferencePost,
    ...options
  },
) {
  const headers = stream ? { te: 'trailers' } : {}
  const safeGatewayRequestId = correlationIdForLog(gatewayRequestId)
  if (safeGatewayRequestId) headers['x-gateway-request-id'] = safeGatewayRequestId
  const body = { ...envelope, request_id: requestId }
  const authenticatedPolicy = managedCrag && requestPath === '/internal/v1/messages'
  // Managed CRAG serializes synchronously. Check first so the worker receives only the remaining queue budget.
  if (authenticatedPolicy && beforeInferencePost && !options.signal?.aborted)
    await checkInferencePost(beforeInferencePost)
  if (authenticatedPolicy) {
    body.stream = stream
    body.delivery_mode = deliveryMode === 'verified' ? 'verified' : 'realtime'
    if (tenantId) headers['x-tenant-id'] = tenantId
    const firstByteMs = clockMs(timeoutMs, 600_000)
    const idleMs = clockMs(idleTimeoutMs, clockMs(resolveStreamIdleTimeoutMs(routing), 180_000))
    const queueWaitMs = Number.isFinite(slotWaitDeadlineMs)
      ? Math.min(MAX_GATEWAY_CLOCK_MS, Math.max(0, Math.floor(slotWaitDeadlineMs - Date.now())))
      : 0
    body.gateway_policy = {
      queue_wait_ms: queueWaitMs,
      first_byte_timeout_ms: firstByteMs,
      stream_idle_timeout_ms: idleMs,
      session_idle_ttl_seconds: normalizeSessionIdleTtlSeconds(routing?.inference?.session_idle_ttl_seconds),
    }
    if (nativeHandoff) body.gateway_policy.native_handoff_v1 = true
    if (negotiateProviderResult(exec, { managedCrag, requestPath })) body.gateway_policy.provider_result_v2 = true
    // Only realtime exposes headers before completion. The native worker owns
    // activity deadlines while verified and JSON responses are held back.
    timeoutMs =
      stream && body.delivery_mode === 'realtime' ? queueWaitMs + firstByteMs + CRAG_HEADER_ALLOWANCE_MS : null
  }
  return workerRequest(exec, {
    ...options,
    beforeInferencePost: authenticatedPolicy ? undefined : beforeInferencePost,
    requestPath,
    // Do not let async codec queue time be added back to the worker's budget.
    inference: options.inference && !authenticatedPolicy,
    requireInternalToken: authenticatedPolicy,
    method: 'POST',
    body,
    headers,
    timeoutMs,
    timeoutMode: stream ? 'first-byte' : 'overall',
  })
}

export async function interruptWorker(exec, { requestId, responseId, timeoutMs = 3000 } = {}) {
  if (!requestId || !responseId) return { ok: false, status: 400 }
  try {
    const res = await workerRequest(exec, {
      method: 'POST',
      requestPath: '/internal/v1/interrupt',
      body: { request_id: requestId, response_id: responseId },
      requireInternalToken: true,
      timeoutMs,
    })
    await readAll(res, 64 * 1024).catch(() => Buffer.alloc(0))
    const status = res.statusCode || 0
    return { ok: status === 204, status }
  } catch (error) {
    return { ok: false, status: 0, code: error?.code || 'interrupt_failed' }
  }
}

function codexReceiptFromHeaders(headers = {}, trailers = {}) {
  const pick = (name) => {
    const raw = trailers?.[name] ?? headers?.[name]
    if (raw == null) return null
    const text = String(Array.isArray(raw) ? raw[0] : raw).trim()
    return text || null
  }
  const jsonObj = (raw) => {
    const parsed = raw ? parseJson(raw) : null
    return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : null
  }
  const sentRaw = pick('x-kin-upstream-sent')
  const interruptRaw = pick('x-tap-interrupt')
  const udsRecvRaw = pick('x-kin-uds-received')
  return {
    turnTiming: jsonObj(pick('x-tap-turn-timing')),
    interruptTransport: interruptRaw ? interruptRaw.toLowerCase() : null,
    upstreamSent: sentRaw ? sentRaw.toLowerCase() : null,
    upstreamError: jsonObj(pick('x-kin-upstream-error')),
    modelsEtag: pick('x-models-etag'),
    udsBase: pick('x-kin-uds-base'),
    udsMiss: pick('x-kin-uds-miss') === '1',
    udsReceived: udsRecvRaw != null && Number.isFinite(Number(udsRecvRaw)) ? Number(udsRecvRaw) : null,
  }
}

async function sendPreparedInference(
  exec,
  {
    envelope,
    requestId,
    gatewayRequestId = null,
    stream,
    deliveryMode,
    managedCrag,
    nativeHandoff = false,
    tenantId,
    slotWaitDeadlineMs,
    timeoutMs,
    idleTimeoutMs,
    routing,
    requestPath,
    maxRequestBytes = 0,
    beforeInferencePost,
    packedCodec = null,
    signal,
    armAttemptCancel,
    disarmAttemptCancel,
  },
) {
  if (!packedCodec || typeof packedCodec.prepare !== 'function') {
    const response = await inferenceRequest(exec, {
      stream,
      managedCrag,
      nativeHandoff,
      tenantId,
      slotWaitDeadlineMs,
      idleTimeoutMs,
      routing,
      requestPath,
      envelope,
      requestId,
      gatewayRequestId,
      maxRequestBytes,
      inference: true,
      beforeInferencePost,
      onRequestStarted: armAttemptCancel,
      signal,
      timeoutMs,
    })
    return { response, packedMeta: null }
  }
  const rawBuf = await inferenceCodec.encode({ ...envelope, request_id: requestId }, { signal })
  if (maxRequestBytes > 0 && rawBuf.length > maxRequestBytes) {
    throw Object.assign(new Error(`Request envelope exceeds ${maxRequestBytes} bytes`), {
      status: 413,
      code: 'body_too_large',
    })
  }
  const sessionId = envelope?.session?.session_id || envelope?.headers?.['session-id'] || ''
  const baseHeaders = stream ? { te: 'trailers' } : {}
  const safeGatewayRequestId = correlationIdForLog(gatewayRequestId)
  if (safeGatewayRequestId) baseHeaders['x-gateway-request-id'] = safeGatewayRequestId
  const sendPacked = (packed, gate) =>
    workerRequest(exec, {
      method: 'POST',
      requestPath: '/internal/v1/codex/responses/packed',
      body: packed.wireBody,
      headers: { ...baseHeaders, ...packed.headers },
      maxRequestBytes,
      logicalSize: packed.rawBytes,
      timeoutMs,
      timeoutMode: stream ? 'first-byte' : 'overall',
      signal,
      beforeInferencePost: gate,
      onRequestStarted: armAttemptCancel,
    })
  const first = packedCodec.prepare({ exec, rawBuf, sessionId })
  let attempt = first
  let response = await sendPacked(first, beforeInferencePost)
  let cacheMissRetried = false
  if (
    first.baseSent &&
    response.statusCode === 409 &&
    String(response.headers?.['x-kin-uds-miss'] || '') === '1' &&
    String(response.headers?.['x-kin-upstream-sent'] || '') === '0'
  ) {
    await readAll(response, 64 * 1024).catch(() => {})
    disarmAttemptCancel?.()
    packedCodec.evict?.(exec, first.baseSent)
    attempt = packedCodec.prepareFull({ exec, rawBuf })
    cacheMissRetried = true
    response = await sendPacked(attempt, undefined)
  }
  const returnedBase = String(response.headers?.['x-kin-uds-base'] || '').trim()
  if ((response.statusCode || 0) >= 200 && (response.statusCode || 0) < 300 && /^[0-9a-f]{64}$/.test(returnedBase)) {
    packedCodec.remember?.(exec, { sessionId, baseSha: returnedBase, rawBuf })
  }
  const recv = response.headers?.['x-kin-uds-received']
  return {
    response,
    packedMeta: {
      endpoint: '/internal/v1/codex/responses/packed',
      stored: attempt.stored === true,
      delta: Boolean(attempt.baseSent),
      cacheMissRetried,
      baseSha: attempt.baseSent || returnedBase || null,
      rawBytes: attempt.rawBytes,
      wireBytes: attempt.wireBytes,
      receivedBytes: recv != null && Number.isFinite(Number(recv)) ? Number(recv) : null,
    },
  }
}

function classifyManagedQueueRejection(result, managedCrag) {
  const error = result.body?.error
  if (!managedCrag || result.ok || result.body?.type !== 'error') return result
  if (
    !(result.status === 503 && error?.type === 'overloaded_error' && error.message === 'runtime queue is full') &&
    !(result.status === 504 && error?.type === 'timeout_error' && error.message === 'runtime queue timeout')
  ) {
    return result
  }
  return {
    ...result,
    body: { ...result.body, error: { ...error, code: 'slot_busy' } },
    upstreamExecutions: 0,
    terminalState: 'rejected',
  }
}

/**
 * Client went away: name the hop to the kernel so it cancels that job on the
 * CLI right now. The dropped socket alone left the kernel guessing whether
 * the CLI still owned the job. Best effort: the kernel also sees the drop,
 * and an old worker without the route just answers 404.
 */
function createHopAbortScope(signal) {
  if (!signal) return { signal: undefined, disarm: () => {} }
  const controller = new AbortController()
  let disarmed = false
  const onAbort = () => {
    if (disarmed) return
    controller.abort(signal.reason)
  }
  if (signal.aborted) {
    controller.abort(signal.reason)
    return { signal: controller.signal, disarm: () => {} }
  }
  signal.addEventListener('abort', onAbort, { once: true })
  return {
    signal: controller.signal,
    disarm: () => {
      if (disarmed) return
      disarmed = true
      signal.removeEventListener('abort', onAbort)
    },
  }
}

const OFFICIAL_CALLER_UA_RE =
  /^claude-cli\/(\d+\.\d+\.\d+(?:-[A-Za-z0-9.]+)?)(?:\s*\(([A-Za-z0-9., _/+:-]{1,128})\))?$/i
const SAFE_X_APP_RE = /^[A-Za-z0-9._-]{1,64}$/
const SAFE_CLAUDE_CODE_HEADER_RE = /^x-claude-(?:code|1p)-[a-z0-9-]+$/
const MAX_CALLER_CLAUDE_CODE_HEADERS = 32

function sanitizeCallerHeaderValue(raw, maxLen = 512) {
  const first = Array.isArray(raw) ? raw[0] : raw
  if (typeof first !== 'string') return null
  const trimmed = first.trim()
  if (!trimmed || trimmed.length > maxLen || /[\x00-\x1f\x7f]/.test(trimmed)) return null
  return trimmed
}

/**
 * Sanitize an official Claude CLI `User-Agent` entrypoint hint (`cli`, `cli-bg`,
 * `sdk-cli`, etc.) for CRAG bridge detection while rejecting non-official UAs.
 */
export function sanitizeCallerUserAgentHint(rawUa) {
  const clean = sanitizeCallerHeaderValue(rawUa, 256)
  if (!clean) return null
  return OFFICIAL_CALLER_UA_RE.test(clean) ? clean : null
}

/**
 * Extract allowlisted, non-secret caller identity & trace headers to forward
 * inside the internal CRAG `kernel.sock` envelope `headers`.
 * Credentials (`authorization`, `x-api-key`, `cookie`) and hop-by-hop headers
 * are never accepted here.
 */
export function extractCragCallerHeaders(
  reqHeaders,
  { includeUserAgent = true, sessionIdSeed = null, vmId = null, slotEpoch = 0 } = {},
) {
  if (!reqHeaders || typeof reqHeaders !== 'object') return undefined
  const out = {}
  const seed = typeof sessionIdSeed === 'string' && sessionIdSeed.trim() ? sessionIdSeed.trim() : ''
  let ccCount = 0
  for (const [key, raw] of Object.entries(reqHeaders)) {
    const rawKey = String(key || '')
    if (/[\x00-\x1f\x7f]/.test(rawKey)) continue
    const lower = rawKey.trim().toLowerCase()
    if (!lower) continue
    if (lower === 'x-app') {
      const value = sanitizeCallerHeaderValue(raw, 64)
      if (value && SAFE_X_APP_RE.test(value)) out[lower] = value
      continue
    }
    if (lower === 'x-client-request-id') {
      const value = sanitizeCallerHeaderValue(raw, 256)
      if (value) out[lower] = value
      continue
    }
    if (includeUserAgent && lower === 'user-agent') {
      const value = sanitizeCallerUserAgentHint(raw)
      if (value) out[lower] = value
      continue
    }
    if (
      (lower.startsWith('x-claude-code-') || lower.startsWith('x-claude-1p-')) &&
      lower.length <= 96 &&
      SAFE_CLAUDE_CODE_HEADER_RE.test(lower)
    ) {
      const value = sanitizeCallerHeaderValue(raw, 512)
      if (!value) continue
      if (!Object.hasOwn(out, lower)) {
        if (ccCount >= MAX_CALLER_CLAUDE_CODE_HEADERS) continue
        ccCount++
      }
      if (seed && (lower === 'x-claude-code-session-id' || lower === 'x-claude-code-parent-session-id')) {
        out[lower] = deriveAccountSlotSessionId({
          sessionIdSeed: seed,
          clientSessionId: value,
          vmId,
          slotEpoch,
        })
      } else {
        out[lower] = value
      }
    }
  }
  return Object.keys(out).length ? out : undefined
}

function headerValueCaseInsensitive(headers, targetLower) {
  if (!headers || typeof headers !== 'object') return null
  if (Object.hasOwn(headers, targetLower)) return headers[targetLower]
  for (const [key, value] of Object.entries(headers)) {
    if (String(key).toLowerCase() === targetLower) return value
  }
  return null
}

export function purifyCragCallerHeaders(
  headers,
  {
    outboundSessionId = '',
    slotSwitched = false,
    sessionPurified = false,
    sessionDerivedBySlot = false,
    sessionIdSeed = '',
    parentEpoch = 0,
    accountId = '',
    vmId = '',
  } = {},
) {
  if (!headers || typeof headers !== 'object') return headers
  if (!slotSwitched && !sessionPurified) return headers
  const cleanSid = sanitizeCallerHeaderValue(outboundSessionId, 256)
  const out = { ...headers }
  let changed = false
  if (!sessionDerivedBySlot) {
    if (cleanSid && Object.hasOwn(out, 'x-claude-code-session-id') && out['x-claude-code-session-id'] !== cleanSid) {
      out['x-claude-code-session-id'] = cleanSid
      changed = true
    }
    if (Object.hasOwn(out, 'x-claude-code-parent-session-id') && out['x-claude-code-parent-session-id']) {
      const purifiedParent = derivePurifiedParentSessionId(out['x-claude-code-parent-session-id'], {
        accountId,
        vmId,
        parentEpoch,
        sessionIdSeed,
      })
      if (purifiedParent && purifiedParent !== out['x-claude-code-parent-session-id']) {
        out['x-claude-code-parent-session-id'] = purifiedParent
        changed = true
      }
    }
  }
  if (slotSwitched) {
    if (Object.hasOwn(out, 'x-claude-code-prompt-id')) {
      out['x-claude-code-prompt-id'] = randomUUID()
      changed = true
    }
    if (Object.hasOwn(out, 'x-client-request-id')) {
      out['x-client-request-id'] = randomUUID()
      changed = true
    }
  }
  return changed ? out : headers
}

function resolveCancelSessionId(cancelSessionId, reqHeaders, envelopeHeaders) {
  for (const candidate of [
    headerValueCaseInsensitive(envelopeHeaders, 'x-claude-code-session-id'),
    cancelSessionId,
    headerValueCaseInsensitive(reqHeaders, 'x-claude-code-session-id'),
  ]) {
    const clean = sanitizeCallerHeaderValue(candidate, 256)
    if (clean) return clean
  }
  return ''
}

function cancelOnAbort(exec, signal, requestId, sessionId = '') {
  if (!signal) return () => {}
  const onAbort = () => {
    const body = sessionId ? { request_id: requestId, session_id: sessionId } : { request_id: requestId }
    workerRequest(exec, {
      method: 'POST',
      requestPath: '/internal/v1/cancel',
      body,
      timeoutMs: 3000,
    })
      .then((res) => res.resume())
      .catch((error) => {
        console.warn(`[kernel-cancel] ${exec?.vmId || 'slot'} ${requestId}: ${error?.code || error?.message || error}`)
      })
  }
  signal.addEventListener('abort', onAbort, { once: true })
  if (signal.aborted) onAbort()
  return () => signal.removeEventListener('abort', onAbort)
}

async function readAll(stream, limit = MAX_BODY) {
  const chunks = []
  let size = 0
  for await (const chunk of stream) {
    const value = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk)
    size += value.length
    if (size > limit) {
      stream.destroy?.()
      throw Object.assign(new Error(`worker response exceeds ${limit} bytes`), { code: 'worker_response_too_large' })
    }
    chunks.push(value)
  }
  return Buffer.concat(chunks)
}

const INTERNAL_CODEX_HEADERS = new Set([
  'x-tap-turn-timing',
  'x-tap-interrupt',
  'x-kin-upstream-error',
  'x-kin-upstream-sent',
  'x-kin-uds-base',
  'x-kin-uds-miss',
  'x-kin-uds-received',
  'x-kin-uds-store',
  'x-kin-uds-copy',
])

function publicHeaders(headers = {}) {
  const result = {}
  for (const [key, value] of Object.entries(headers || {})) {
    if (value == null) continue
    const lower = String(key).toLowerCase()
    if (lower === 'set-cookie' || lower === 'authorization' || lower === 'x-api-key') continue
    if (lower === 'x-kin-provider-result' || INTERNAL_CODEX_HEADERS.has(lower)) continue
    if (lower === 'trailer') {
      const visible = String(value)
        .split(',')
        .map((name) => name.trim())
        .filter((name) => {
          const item = name.toLowerCase()
          return item !== 'x-kin-provider-result' && !INTERNAL_CODEX_HEADERS.has(item)
        })
      if (visible.length) result[lower] = visible.join(', ')
      continue
    }
    result[lower] = Array.isArray(value) ? value.join(',') : String(value)
  }
  return result
}

/** Flatten wrap `X-Rate-Limit-Headers` JSON into Anthropic Extra keys. */
function mergeRateLimitHeaders(headers = {}) {
  const out = { ...headers }
  const packed = headers['x-rate-limit-headers']
  if (!packed) return out
  try {
    const parsed = typeof packed === 'string' ? JSON.parse(packed) : packed
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return out
    for (const [key, value] of Object.entries(parsed)) {
      if (value == null || value === '') continue
      const lower = String(key).toLowerCase()
      if (
        lower.startsWith('anthropic-ratelimit-') ||
        lower === 'retry-after' ||
        lower === 'request-id' ||
        lower === 'x-should-retry' ||
        lower === 'anthropic-organization-id' ||
        lower === 'anthropic-should-fallback' ||
        lower === 'cf-ray'
      ) {
        out[lower] = String(value)
      }
    }
  } catch {}
  return out
}

/** Merge `providerResult.response_headers` into hop headers without overwriting hop's own headers. */
function mergeProviderHeaders(baseHeaders = {}, providerHeaders = null) {
  if (!providerHeaders || typeof providerHeaders !== 'object' || Array.isArray(providerHeaders)) return baseHeaders
  const ownKeys = new Set(Object.keys(baseHeaders || {}).map((key) => String(key).toLowerCase()))
  const merged = { ...baseHeaders }
  for (const [key, value] of Object.entries(publicHeaders(providerHeaders))) {
    if (!ownKeys.has(key)) merged[key] = value
  }
  return merged
}

/** Parse the X-Usage / X-Model / X-Stop-Reason worker metadata. */
function streamMetaFromHeaders(headers = {}) {
  let usage = null
  if (headers['x-usage']) {
    try {
      usage = JSON.parse(headers['x-usage'])
    } catch {}
  }
  return {
    usage,
    model: headers['x-model'] || null,
    stopReason: headers['x-stop-reason'] || null,
  }
}

/** First user-visible assistant output — never transport/terminal metadata alone. */
export function isDownstreamCommitEvent(event) {
  if (!event || typeof event !== 'object') return false
  const t = String(event.type || '')
  if (t === 'error' || t === 'message_start' || t === 'response_headers') return false
  if (t === 'message_stop' || t === 'response.completed' || t === 'response.done' || t === 'message_delta') return false

  if (t === 'content_block_delta') {
    const d = event.delta || {}
    return !!(
      d.text ||
      d.thinking ||
      d.partial_json ||
      d.refusal ||
      d.signature ||
      (d.type === 'thinking_delta' && Number.isFinite(d.estimated_tokens) && d.estimated_tokens > 0)
    )
  }
  if (t === 'content_block_start') {
    const b = event.content_block || {}
    const kind = String(b.type || '')
    return (
      (kind === 'redacted_thinking' && !!b.data) ||
      kind === 'tool_use' ||
      kind === 'server_tool_use' ||
      kind === 'mcp_tool_use' ||
      kind.endsWith('_tool_use') ||
      !!(b.text || b.thinking || b.refusal)
    )
  }
  return t.startsWith('response.output_')
}

/** Anthropic SSE: message_start.message.usage + message_delta.usage. OpenAI Responses: response.usage. */
export function usageFromSseEvent(event) {
  if (!event || typeof event !== 'object') return null
  if (event.usage && typeof event.usage === 'object') return event.usage
  if (event.response?.usage && typeof event.response.usage === 'object') return event.response.usage
  if (event.message?.usage && typeof event.message.usage === 'object') return event.message.usage
  return null
}

import { semanticStatusForStreamError } from '../protocol/stream-error-status.mjs'

export { semanticStatusForStreamError } from '../protocol/stream-error-status.mjs'

function nativeErrorStatus(handoff, body, { strictPassthrough = false } = {}) {
  const facts = handoff?.providerResult
  for (const status of [facts?.public_status, facts?.http_status]) {
    if (Number.isInteger(status) && status >= 400 && status < 600) return status
  }
  // A real HTTP 200 on an SSE error is an observation, never an error status.
  // V3's structured facts must not be reinterpreted from error prose, except
  // under strict passthrough where official Anthropic SSE error types map
  // directly to their canonical HTTP status.
  if (strictPassthrough) return semanticStatusForStreamError(body)
  return facts?.schema_version === 2 ? 502 : semanticStatusForStreamError(body)
}

/**
 * Kernel `map_kernel` folds every provider failure into 502 `provider_error`.
 * Restore recognized permission denials and plan-limit / overload statuses.
 */
export function restoreKernelErrorStatus(result = {}, { now = Date.now() } = {}) {
  if (!result || result.ok || Number(result.status) !== 502) return result
  if (result.providerResult?.schema_version === 2) return result
  if (String(result.upstreamSent ?? result.headers?.['x-kin-upstream-sent'] ?? '') === 'unknown') return result
  const body = result.body
  if (!(body?.type === 'error' || body?.error)) return result
  const status = semanticStatusForStreamError(body)
  if (status !== 403 && status !== 429 && status !== 503 && status !== 529) return result
  const headers =
    status === 429
      ? extraHeadersFromLimitError(String(body?.error?.message || ''), result.headers || {}, now)
      : result.headers
  return { ...result, status, headers, terminalState: 'rejected' }
}

/**
 * Uncommitted hop that streamed a real provider error gets that status.
 * A hop that ended with no visible output stays on its 2xx status and is an
 * empty hop. Promoting it to 502 makes a healthy VM look overloaded.
 */
function unfinishedEmptyHop(result) {
  return {
    ...result,
    ok: false,
    terminalState: 'incomplete',
    body: {
      type: 'error',
      error: {
        type: 'api_error',
        code: 'empty_response',
        message: 'Upstream stream ended without visible output',
      },
    },
  }
}

export function restoreUncommittedHop(result = {}, { now = Date.now() } = {}) {
  if (!result || result.committed || result.ok || isClientCancelledResult(result)) return result
  if (Number(result.status) < 200 || Number(result.status) >= 300) return result
  const body = result.body
  if (body?.type === 'error' || body?.error) {
    const status = semanticStatusForStreamError(body)
    const message = String(body?.error?.message || body?.message || '')
    const code = String(body?.error?.code || '')
    if (code && code !== 'empty_response') {
      const retryAfter = body?.error?.retry_after
      const coded = retryAfter ? { ...(result.headers || {}), 'retry-after': String(retryAfter) } : result.headers
      const headers = status === 429 ? extraHeadersFromLimitError(message, coded || {}, now) : coded
      return {
        ...result,
        status,
        headers,
        terminalState: status === 502 ? result.terminalState || 'incomplete' : 'rejected',
        streamError: status !== 502,
      }
    }
    if (status === 502 && !/overload|usage policy/i.test(message)) {
      if (isWrapConnectionError(message)) return { ...result, ok: false, terminalState: 'incomplete' }
      return unfinishedEmptyHop(result)
    }
    const headers =
      status === 429 ? extraHeadersFromLimitError(String(message), result.headers || {}, now) : result.headers
    const terminalState = status === 502 ? result.terminalState : 'rejected'
    return { ...result, status, headers, terminalState, streamError: status !== 502 }
  }
  if (Array.isArray(body?.content) && body.content.length) return result
  return unfinishedEmptyHop(result)
}

function dumpSessionEnvelope(envelope) {
  const dir = process.env.KIN_SESSION_DUMP
  if (!dir) return
  try {
    fs.mkdirSync(dir, { recursive: true })
    const headers = {}
    for (const [key, value] of Object.entries(envelope.headers || {})) {
      headers[key] = /authorization|api-key|cookie|token/i.test(key) ? '***REDACTED***' : value
    }
    const rec = {
      ts: new Date().toISOString(),
      hop: 'go-worker-envelope',
      note: 'Panel-to-kernel body and protocol headers, not the final Anthropic wire request. The selected CLI owns outbound authentication and wire assembly.',
      stream: envelope.stream,
      delivery_mode: envelope.delivery_mode,
      headers,
      body: envelope.body,
    }
    const name = `${Date.now()}-${Math.random().toString(16).slice(2, 8)}-envelope.json`
    fs.writeFileSync(path.join(dir, name), JSON.stringify(rec, null, 2))
  } catch {}
}

function gateCragBody(body, print, health, isolated = false, dropSampling = false, strictPassthrough = false) {
  if (!body || typeof body !== 'object') return body
  if (!strictPassthrough) alignSamplingWithThinking(body, { drop: dropSampling })
  const caps = print && Array.isArray(health?.capabilities) ? health.capabilities : []
  const headlessBridge = print && isHeadlessBridgeCaps(caps)
  const promptSpecV1 = print && isPromptSpecV1Caps(caps, health)
  const prompt = body.crag_prompt
  const model =
    print && !isolated && body.thread == null && cragConsumesModelDirective(health)
      ? modelDirectiveForCrag(body.model)
      : null
  const hasAlias = body.crag_options != null && Object.hasOwn(body.crag_options, 'prompt')
  const stripHeadlessFields =
    !headlessBridge &&
    (Object.hasOwn(body, 'crag_persona_preset') ||
      Object.hasOwn(body, 'crag_prompt_version') ||
      Object.hasOwn(body, 'crag_env'))
  const stripPromptSpec = !promptSpecV1 && Object.hasOwn(body, 'crag_prompt_spec')
  const stripNonLegacyPreset =
    headlessBridge &&
    !promptSpecV1 &&
    (body.crag_persona_preset === 'official' || body.crag_persona_preset === 'custom')
  if (
    !model &&
    !Object.hasOwn(body, 'crag_prompt') &&
    !Object.hasOwn(body, 'crag_model') &&
    !hasAlias &&
    !stripHeadlessFields &&
    !stripPromptSpec &&
    !stripNonLegacyPreset
  ) {
    return body
  }
  const out = { ...body }
  if (!['append', 'replace'].includes(prompt?.mode) || (!headlessBridge && !caps.includes(`prompt_${prompt.mode}`))) {
    delete out.crag_prompt
  }
  if (stripHeadlessFields) {
    delete out.crag_persona_preset
    delete out.crag_prompt_version
    delete out.crag_env
  }
  if (stripPromptSpec) {
    delete out.crag_prompt_spec
  }
  if (stripNonLegacyPreset) {
    delete out.crag_persona_preset
  }
  if (model) out.crag_model = model
  else delete out.crag_model
  if (out.crag_options && typeof out.crag_options === 'object' && !Array.isArray(out.crag_options)) {
    const { prompt: _prompt, ...rest } = out.crag_options
    if (Object.keys(rest).length) out.crag_options = rest
    else delete out.crag_options
  }
  return out
}

function extractNonVerifiedSubagentHeaders(reqHeaders, { sessionIdSeed = null, vmId = null, slotEpoch = 0 } = {}) {
  if (!reqHeaders || typeof reqHeaders !== 'object') return undefined
  const cleanParent = sanitizeCallerHeaderValue(
    headerValueCaseInsensitive(reqHeaders, 'x-claude-code-parent-session-id'),
    256,
  )
  if (!cleanParent) return undefined
  const seed = typeof sessionIdSeed === 'string' && sessionIdSeed.trim() ? sessionIdSeed.trim() : ''
  const out = {
    'x-claude-code-parent-session-id': seed
      ? deriveAccountSlotSessionId({
          sessionIdSeed: seed,
          clientSessionId: cleanParent,
          vmId,
          slotEpoch,
        })
      : cleanParent,
  }
  for (const classKey of ['x-claude-code-request-class', 'x-claude-1p-request-class']) {
    const val = sanitizeCallerHeaderValue(headerValueCaseInsensitive(reqHeaders, classKey), 64)
    if (val && val.toLowerCase() === 'subagent') out[classKey] = 'subagent'
  }
  return out
}

function stripClientNonCcHeaders(reqHeaders) {
  if (!reqHeaders || typeof reqHeaders !== 'object') return reqHeaders
  const out = {}
  for (const [key, value] of Object.entries(reqHeaders)) {
    const lower = String(key || '').toLowerCase()
    if (
      lower === 'anthropic-beta' ||
      lower === 'user-agent' ||
      lower === 'x-app' ||
      lower === 'x-client-request-id' ||
      lower.startsWith('x-claude-code-') ||
      lower.startsWith('x-claude-1p-')
    )
      continue
    out[key] = value
  }
  return out
}

/**
 * `cliHop`: the slot cli-node builds the wire and always sends
 * mid-conversation-system; the kernel drops these envelope headers. Gating the
 * body on the VM's HTTP betas would lift every role=system turn into system[],
 * so system grows each turn and no cached prefix is ever read.
 * `cragPrint`: explicit hop decision. Null derives it from the VM's own kernel,
 * never from routing.inference.
 */
function extractSessionIdFromBodyMetadata(body) {
  const raw = body?.metadata?.user_id
  if (typeof raw !== 'string' || !raw.trim()) return ''
  const trimmed = raw.trim()
  if (trimmed.startsWith('{')) {
    try {
      const parsed = JSON.parse(trimmed)
      if (typeof parsed?.session_id === 'string' && parsed.session_id.trim()) {
        return parsed.session_id.trim()
      }
    } catch {}
  }
  const m = trimmed.match(/_session_([A-Za-z0-9-]+)$/)
  return m ? m[1] : ''
}

export function prepareWorkerPayload({
  body,
  reqHeaders,
  exec,
  identity,
  routing,
  want1m = false,
  cliHop = false,
  cragPrint = null,
  requestContext = null,
  repaired = false,
  dropSampling = false,
  strictPassthrough = false,
  officialPassthrough = null,
  officialTraffic = null,
  safeguardsSanitized = false,
  outboundSessionId = '',
  slotSwitched = false,
  sessionPurified = false,
  slotEpoch = null,
} = {}) {
  const health = exec?.workerStatus
  const print = nativeCragRequest(exec, cragPrint)
  const strictCrag = strictPassthrough === true && print
  const specStrippedFields = []
  const noteSpecStripped = (fields) => {
    for (const f of fields || []) {
      if (f && !specStrippedFields.includes(f)) specStrippedFields.push(f)
    }
  }
  const canonicalBody = print
    ? prepareCragRequest(body, health, {
        requestContext,
        strictPassthrough: strictCrag,
        safeguardsSanitized,
        onSpecStripped: noteSpecStripped,
      })
    : prepareCliNodeRequest(body, { requestContext })
  const displayed =
    strictCrag || requestContext?.purpose === 'auto_mode_classifier' || repaired
      ? canonicalBody
      : ensureOfficialPrintThinking(
          applyThinkingDisplay(canonicalBody, thinkingDisplayMode(routing)),
          ccEntrypointFromRouting(routing),
        )
  const main = strictCrag ? displayed : stripSubagentBilling(displayed)
  // V3's official CC owns beta selection. Its strict request contract does not
  // accept the panel's legacy cli-node beta body extension.
  const officialBetas = print && health?.capabilities?.includes('generation_controls_v3')
  const headlessBridge = print && isHeadlessBridgeCaps(health?.capabilities)
  const verifiedOfficial = officialTraffic === true || officialPassthrough === true || strictCrag
  const slotSessionSeed =
    !strictCrag &&
    typeof exec?.vm?.machine_profile?.session_id_seed === 'string' &&
    exec.vm.machine_profile.session_id_seed.trim()
      ? exec.vm.machine_profile.session_id_seed.trim()
      : null
  const slotVmId = exec?.vm?.id || exec?.vmId || null
  const rawCallerSessionHeader = headerValueCaseInsensitive(reqHeaders, 'x-claude-code-session-id') || ''
  const resolvedSlotEpoch =
    Number.isInteger(slotEpoch) && slotEpoch >= 0
      ? slotEpoch
      : slotSessionSeed
        ? getSlotSessionEpoch({
            vmId: slotVmId || '',
            sessionId: String(rawCallerSessionHeader).trim(),
            persistedVmEpoch: Number(exec?.vm?.slot_epoch) || 0,
          })
        : 0
  const credentialMode = credentialModeFromOauth(exec?.vm?.claude || {})
  const oauthHeaderLane = !isAnySetupTokenMode(credentialMode) && !isApiKeyMode(credentialMode)
  const rawCallerHeaders =
    print && verifiedOfficial
      ? extractCragCallerHeaders(reqHeaders, {
          includeUserAgent: headlessBridge,
          sessionIdSeed: slotSessionSeed,
          vmId: slotVmId,
          slotEpoch: resolvedSlotEpoch,
        })
      : oauthHeaderLane
        ? extractNonVerifiedSubagentHeaders(reqHeaders, {
            sessionIdSeed: slotSessionSeed,
            vmId: slotVmId,
            slotEpoch: resolvedSlotEpoch,
          })
        : undefined
  const callerHeaders =
    rawCallerHeaders && !strictCrag
      ? purifyCragCallerHeaders(rawCallerHeaders, {
          outboundSessionId,
          slotSwitched,
          sessionPurified,
          sessionDerivedBySlot: Boolean(slotSessionSeed),
          sessionIdSeed: slotSessionSeed || '',
          parentEpoch: resolvedSlotEpoch,
          accountId: exec?.vm?.claude?.accountUuid || exec?.vm?.claude?.account_id || identity?.accountUuid || '',
          vmId: slotVmId || identity?.vmId || '',
        })
      : rawCallerHeaders
  const nativeOwnsHeaders =
    cliHop &&
    cragPrint === true &&
    print &&
    isNativeCragV3Plus(health?.capabilities) &&
    (strictCrag || (!requestContext && !repaired && main.thread == null))
  let headers
  let turn = null
  let gated = main
  if (nativeOwnsHeaders) {
    if (callerHeaders) headers = callerHeaders
  } else {
    const nonPassthroughHeadless =
      headlessBridge &&
      !strictCrag &&
      (!verifiedOfficial ||
        officialPassthrough === false ||
        body?.crag_persona_preset != null ||
        body?.crag_prompt != null ||
        body?.crag_env != null ||
        (body?.crag_prompt_spec != null && body.crag_prompt_spec?.passthrough !== true))
    const headerReq = !verifiedOfficial || nonPassthroughHeadless ? stripClientNonCcHeaders(reqHeaders) : reqHeaders
    headers = prepareOutboundHeaders(headerReq, exec?.homeDir, identity, canonicalBody?.model || '', {
      credentialMode,
      routing,
      want1m: want1m === true,
      officialTraffic: verifiedOfficial && !nonPassthroughHeadless,
    })
    if (callerHeaders) {
      for (const [k, v] of Object.entries(callerHeaders)) {
        if (nonPassthroughHeadless && k === 'user-agent') continue
        headers[k] = v
      }
    }
    if (slotSessionSeed) {
      const identitySession = sanitizeCallerHeaderValue(identity?.callerSessionId, 512)
      const bodySession = sanitizeCallerHeaderValue(
        extractSessionIdFromBodyMetadata(canonicalBody) || extractSessionIdFromBodyMetadata(body),
        512,
      )
      const cleanOutboundSid = sanitizeCallerHeaderValue(outboundSessionId, 512)
      for (const hdrName of ['x-claude-code-session-id', 'x-claude-code-parent-session-id']) {
        if (callerHeaders && Object.hasOwn(callerHeaders, hdrName)) continue
        const existingVal = headerValueCaseInsensitive(headers, hdrName)
        const cleanVal = sanitizeCallerHeaderValue(existingVal, 512)
        if (!cleanVal) continue
        // `identity.callerSessionId` (set from `attemptSessionId` in `handle-protocol.mjs`)
        // and `metadata.user_id.session_id` are already derived once — never double-derive.
        if (
          hdrName === 'x-claude-code-session-id' &&
          ((identitySession && cleanVal === identitySession) ||
            (bodySession && cleanVal === bodySession) ||
            (cleanOutboundSid && cleanVal === cleanOutboundSid))
        ) {
          continue
        }
        headers[hdrName] = deriveAccountSlotSessionId({
          sessionIdSeed: slotSessionSeed,
          clientSessionId: cleanVal,
          vmId: slotVmId,
          slotEpoch: resolvedSlotEpoch,
        })
      }
    }
    const thread = pinThreadBetas(
      main,
      withRequestProtocolBetas(String(headers['anthropic-beta'] || '').split(','), main),
    )
    turn = thread.turn
    headers['anthropic-beta'] = thread.betas.join(',')
    if (!cliHop) gated = sanitizeAnthropicBodyForBetaTokens(main, headers['anthropic-beta'])
    else if (!officialBetas) gated = { ...main, betas: thread.betas }
    if (print) {
      const paired = enforceSpecAtomicBetaPairing(gated, thread.betas, { model: canonicalBody?.model })
      gated = paired.body
      noteSpecStripped(paired.strippedFields)
    }
  }
  const directed = gateCragBody(
    gated,
    print,
    health,
    requestContext?.purpose === 'auto_mode_classifier',
    dropSampling,
    strictCrag,
  )
  return {
    headers,
    gated: directed,
    cliHop,
    routing,
    strictPassthrough: strictCrag,
    acceptsCallerCwd:
      print &&
      Array.isArray(health?.capabilities) &&
      (health.capabilities.includes('caller_cwd') || health.capabilities.includes('caller_cwd_env_passthrough_v1')),
    thread: turn,
    specStrippedFields,
    specVersion: CLAUDE_CODE_SPEC_VERSION,
  }
}

function sealPreparedPayload(prepared, gated) {
  const body = rectifyAnthropicToolReferences(gated)
  if (prepared.strictPassthrough && prepared.cliHop) {
    return {
      headers: prepared.headers,
      body,
      thread: prepared.thread,
      specStrippedFields: prepared.specStrippedFields || [],
      specVersion: prepared.specVersion || CLAUDE_CODE_SPEC_VERSION,
    }
  }
  return {
    headers: prepared.headers,
    body: sealClaudeCodeCch(body, {
      enabled: prepared.routing?.compatibility?.cch_enabled !== false,
      seal: !prepared.cliHop,
    }),
    thread: prepared.thread,
    specStrippedFields: prepared.specStrippedFields || [],
    specVersion: prepared.specVersion || CLAUDE_CODE_SPEC_VERSION,
  }
}

export function finalizeWorkerPayload(args = {}) {
  const prepared = prepareWorkerPayload(args)
  return sealPreparedPayload(prepared, prepared.gated)
}

function alignPromptSpecEnvWithMachineProfile(spec, machineProfile) {
  if (!spec || !machineProfile || typeof machineProfile !== 'object') return spec
  const env = spec.sections?.environment
  if (!env || env.enabled !== true) return spec
  const nextTz = env.timezone
    ? env.timezone_value || (typeof machineProfile.timezone === 'string' && machineProfile.timezone.trim()) || null
    : null
  const nextLoc = env.locale
    ? env.locale_value || (typeof machineProfile.locale === 'string' && machineProfile.locale.trim()) || null
    : null
  if (nextTz === env.timezone_value && nextLoc === env.locale_value) return spec
  return {
    ...spec,
    sections: {
      ...spec.sections,
      environment: {
        ...env,
        timezone_value: nextTz,
        locale_value: nextLoc,
      },
    },
  }
}

export async function workerEnvelope({
  requestContext = null,
  body,
  reqHeaders,
  exec,
  identity,
  routing,
  stream,
  deliveryMode,
  want1m = false,
  cacheTtl = null,
  preserveCacheBreakpoints = null,
  cliHop = false,
  cragPrint = null,
  promptSpec = null,
  callerCwd = null,
  repaired = false,
  dropSampling = false,
  strictPassthrough = false,
  officialPassthrough = null,
  officialTraffic = null,
  safeguardsSanitized = false,
  outboundSessionId = '',
  slotSwitched = false,
  sessionPurified = false,
  redactionPrincipal = '',
  redactionSession = '',
  slotEpoch = null,
} = {}) {
  const prepared = prepareWorkerPayload({
    body,
    reqHeaders,
    exec,
    identity,
    routing,
    want1m,
    cliHop,
    cragPrint,
    requestContext,
    repaired,
    dropSampling,
    strictPassthrough,
    officialPassthrough,
    officialTraffic,
    safeguardsSanitized,
    outboundSessionId,
    slotSwitched,
    sessionPurified,
    slotEpoch,
  })
  const redaction = await redactionContext({ routing, exec, redactionPrincipal, redactionSession })
  // Mask the separated path with the same policy as the original system text.
  const cwd = (prepared.acceptsCallerCwd && validateCallerCwd(callerCwd)) || undefined
  const masked = redaction ? await maskJson({ body: prepared.gated, caller_cwd: cwd }, redaction) : null
  const gated = redaction ? masked.body : prepared.gated
  const outgoingCwd = redaction ? validateCallerCwd(masked.caller_cwd) : cwd
  const finalized = sealPreparedPayload(prepared, gated)
  const print = nativeCragRequest(exec, cragPrint)
  const nativeV3 = print && exec?.workerStatus?.capabilities?.includes('generation_controls_v3')
  const isKvmVm =
    String(exec?.vm?.runtime?.type || '')
      .trim()
      .toLowerCase() === 'kvm'
  const slotProfile =
    !prepared.strictPassthrough && !isKvmVm && exec?.vm?.machine_profile && typeof exec.vm.machine_profile === 'object'
      ? exec.vm.machine_profile
      : null
  let finalBody = finalized.body
  if (print && finalBody && typeof finalBody === 'object') {
    const rawCragSpec = finalBody.crag_prompt_spec
    let nextCragSpec = rawCragSpec
      ? slotProfile
        ? alignPromptSpecEnvWithMachineProfile(rawCragSpec, slotProfile)
        : rawCragSpec
      : null
    if (typeof outgoingCwd === 'string' && nextCragSpec?.sections?.environment?.enabled === true) {
      nextCragSpec = {
        ...nextCragSpec,
        sections: {
          ...nextCragSpec.sections,
          environment: {
            ...nextCragSpec.sections.environment,
            cwd: outgoingCwd,
          },
        },
      }
    }
    if (nextCragSpec && nextCragSpec !== rawCragSpec) {
      finalBody = { ...finalBody, crag_prompt_spec: nextCragSpec }
    }
    if (slotProfile && nextCragSpec?.sections?.environment?.enabled) {
      const derivedEnv = sanitizeCragEnv(cragEnvFromSpec(nextCragSpec))
      if (derivedEnv && !finalBody.crag_env && isHeadlessBridgeCaps(exec?.workerStatus?.capabilities)) {
        finalBody = { ...finalBody, crag_env: derivedEnv }
      }
    }
  }
  // Top-level `prompt_spec` rides on the worker envelope for cli-node (never inside `envelope.body`).
  let cleanPromptSpec =
    !print && promptSpec
      ? alignPromptSpecEnvWithMachineProfile(sanitizePromptSpec(promptSpec), strictPassthrough ? null : slotProfile)
      : null
  if (typeof outgoingCwd === 'string' && cleanPromptSpec?.sections?.environment?.enabled === true) {
    cleanPromptSpec = {
      ...cleanPromptSpec,
      sections: {
        ...cleanPromptSpec.sections,
        environment: {
          ...cleanPromptSpec.sections.environment,
          cwd: outgoingCwd,
        },
      },
    }
  }
  // Resolve execution defaults even when cacheTtl is null for mixed-TTL accounting.
  const defaultCacheTtl = prepared.strictPassthrough
    ? (cacheTtl ?? null)
    : (cacheTtl ??
      finalBody?.cache_ttl ??
      finalBody?.crag_options?.cache_ttl ??
      (nativeV3 && routing != null ? cacheTtlFromRouting(routing) : null))
  const envelope = {
    ...(requestContext ? { request_context: requestContext } : {}),
    ...(typeof outgoingCwd === 'string' ? { caller_cwd: outgoingCwd } : {}),
    ...(cleanPromptSpec ? { prompt_spec: cleanPromptSpec } : {}),
    body: finalBody,
    ...(finalized.headers ? { headers: finalized.headers } : {}),
    stream: !!stream,
    delivery_mode: deliveryMode || 'realtime',
    preserve_cache_breakpoints: prepared.strictPassthrough
      ? true
      : preserveCacheBreakpoints == null
        ? cacheTtl == null
        : preserveCacheBreakpoints === true,
    cache_ttl: defaultCacheTtl == null ? null : String(defaultCacheTtl),
  }
  dumpSessionEnvelope(envelope)
  return {
    envelope,
    thread: finalized.thread,
    redaction,
    specStrippedFields: finalized.specStrippedFields || [],
    specVersion: finalized.specVersion || CLAUDE_CODE_SPEC_VERSION,
  }
}

async function redactionContext({ routing, exec, redactionPrincipal, redactionSession }) {
  const projectRoot = exec?.projectRoot || process.env.KIN_PROJECT_ROOT || ''
  const state = await ensureRedaction(routing, { projectRoot })
  if (!state.enabled) return null
  return { principal: redactionPrincipal, session: redactionSession || '', maxBodyBytes: state.maxBodyBytes }
}

async function preparePrebuiltEnvelope(envelope, redaction, messages, exec, cragPrint, dropSampling = false) {
  // A prebuilt (e.g. Codex) envelope has no trusted Messages-side cwd source.
  const { caller_cwd: _callerCwd, ...out } = envelope
  if (messages) {
    delete out.gateway_policy
    const print = nativeCragRequest(exec, cragPrint)
    out.body = gateCragBody(
      print
        ? prepareCragRequest(out.body, exec?.workerStatus, { requestContext: out.request_context || null })
        : prepareCliNodeRequest(out.body, { requestContext: out.request_context || null }),
      print,
      exec?.workerStatus,
      out.request_context?.purpose === 'auto_mode_classifier',
      dropSampling,
    )
    if (out.headers && typeof out.headers === 'object') {
      out.headers = Object.fromEntries(
        Object.entries(out.headers).filter(
          ([name]) => name.toLowerCase() !== 'x-tenant-id' && name.toLowerCase() !== 'x-gateway-request-id',
        ),
      )
    }
  }
  if (out.body && (Object.hasOwn(out.body, 'caller_cwd') || Object.hasOwn(out.body, 'prompt_spec'))) {
    const { caller_cwd: _bodyCwd, prompt_spec: _bodyPromptSpec, ...body } = out.body
    out.body = body
  }
  if (redaction && out.body) out.body = await maskJson(out.body, redaction)
  if (messages) out.body = rectifyAnthropicToolReferences(out.body)
  return out
}

function invalidKernelResult(error) {
  return {
    ok: false,
    status: 400,
    via: 'kernel-preflight',
    body: error.body,
    headers: {},
    terminalState: 'rejected',
    transportError: false,
    committed: false,
    upstreamExecutions: 0,
  }
}

// helper 的 409 回的是纯文本码。签名历史命中脱敏规则、或 continuation 与当前脱敏状态不符，
// 同一份请求原样重发结果不会变；不带终态标记，调用方和中继只看到一个 409，会一直重发。
const REDACTION_SIGNED_HISTORY_MESSAGE =
  'Content redaction matched text inside signed thinking history, which cannot be rewritten. ' +
  'Resending the same request will not help: start a new conversation, ' +
  'or ask the administrator to adjust the redaction rules or allow list.'

function redactionResult(error) {
  if (!String(error?.code || '').startsWith('redaction_')) return null
  const terminal = error.status === 413 || error.status === 409
  return {
    ok: false,
    status: error.status || 503,
    via: 'redaction',
    body: {
      type: 'error',
      error: {
        type: error.status === 413 ? 'invalid_request_error' : 'api_error',
        code: error.code,
        message:
          error.code === 'redaction_signed_history_requires_reset'
            ? REDACTION_SIGNED_HISTORY_MESSAGE
            : String(error.message || error).slice(0, 300),
        ...(terminal ? { details: { retryable: false } } : {}),
      },
    },
    headers: {},
    terminalState: 'rejected',
    transportError: false,
    committed: false,
    upstreamExecutions: 0,
  }
}

/**
 * 把这一跳真正 POST 给槽位 worker 的 envelope 交给调用方（请求日志据此记录出站 body / headers）。
 * 只是旁路观察：回调抛错也不能影响这一跳。
 */
function reportEnvelope(onEnvelope, envelope, meta = null) {
  if (typeof onEnvelope !== 'function') return
  try {
    onEnvelope(envelope, meta)
  } catch {}
}

function mockScenario(exec) {
  try {
    const configured = JSON.parse(process.env.KIN_MOCK_ACCOUNT_SCENARIOS || '{}')
    return configured?.[exec?.vmId] || null
  } catch {
    return null
  }
}

function restoreInferenceFailure(result, requestPath = '/internal/v1/messages', { strictPassthrough = false } = {}) {
  if (requestPath === '/internal/v1/messages' && isClaudeSlotOAuthError(result?.body)) {
    return slotOAuthUnavailable(result)
  }
  if (strictPassthrough) return result
  if (!result || result.ok || result.committed || isClientCancelledResult(result)) return result
  const facts = result.providerResult
  if (
    facts?.schema_version !== 2 ||
    facts.source !== 'crag' ||
    facts.provider_complete !== false ||
    facts.observation?.policy_blocked !== true ||
    facts.observation?.exception?.code !== 'CRAG_CACHE_CONTROL'
  )
    return result
  return {
    ...result,
    status: 502,
    terminalState: 'rejected',
    cragPolicyBlock: true,
    cragCacheControlBlocked: true,
    body: {
      type: 'error',
      error: {
        type: 'api_error',
        code: 'crag_policy_blocked',
        message: 'Gateway kernel rejected the request cache controls before dispatch (CRAG_CACHE_CONTROL)',
        details: { retryable: false },
      },
    },
  }
}

export function slotOAuthUnavailable(result = {}) {
  return {
    ...result,
    ok: false,
    status: 503,
    transportError: false,
    terminalState: result.committed ? 'incomplete' : 'rejected',
    body: {
      type: 'error',
      error: {
        type: 'worker_error',
        code: ErrorCode.SLOT_OAUTH_UNAVAILABLE,
        message: 'The VM slot could not load its Claude OAuth credential',
      },
    },
  }
}

async function callGoWorkerRaw({
  requestContext = null,
  exec,
  body,
  reqHeaders = {},
  timeoutMs,
  idleTimeoutMs,
  managedCrag = false,
  tenantId = '',
  slotWaitDeadlineMs,
  maxRequestBytes = 0,
  identity = null,
  routing,
  signal,
  want1m = false,
  cacheTtl = null,
  preserveCacheBreakpoints = null,
  requestPath = '/internal/v1/messages',
  envelope = null,
  packedCodec = null,
  cliHop = false,
  cragPrint = null,
  promptSpec = null,
  callerCwd = null,
  repaired = false,
  dropSampling = false,
  strictPassthrough = false,
  officialPassthrough = null,
  officialTraffic = null,
  safeguardsSanitized = false,
  outboundSessionId = '',
  slotSwitched = false,
  sessionPurified = false,
  onEnvelope = null,
  redactionPrincipal = '',
  redactionSession = '',
  cancelSessionId = '',
  slotEpoch = null,
  gatewayRequestId = null,
  beforeInferencePost,
} = {}) {
  const requestId = randomUUID()
  if (isCrsMock()) {
    const {
      body: outboundBody,
      headers,
      specStrippedFields,
      specVersion,
    } = finalizeWorkerPayload({
      body,
      reqHeaders,
      exec,
      identity,
      routing,
      want1m,
      cliHop,
      cragPrint,
      requestContext,
      repaired,
      dropSampling,
      strictPassthrough,
      officialPassthrough,
      officialTraffic,
      safeguardsSanitized,
      outboundSessionId,
      slotSwitched,
      sessionPurified,
      slotEpoch,
    })
    const cleanPromptSpec = !nativeCragRequest(exec, cragPrint) && promptSpec ? sanitizePromptSpec(promptSpec) : null
    reportEnvelope(
      onEnvelope,
      {
        ...(cleanPromptSpec ? { prompt_spec: cleanPromptSpec } : {}),
        body: outboundBody,
        headers,
      },
      { specStrippedFields, specVersion },
    )
    const rejection = await beforeInferencePost?.()
    if (rejection) return rejection
    writeCrsTrace({ body: outboundBody, headers, stream: false })
    const mock = mockCrsPayload({ scenario: mockScenario(exec) })
    return {
      ...mock,
      via: 'go-worker-mock',
      terminalState: mock.ok ? 'verified' : 'error',
      usage: mock.body?.usage || null,
      model: mock.body?.model || null,
      stopReason: mock.body?.stop_reason || null,
      hopRequestId: requestId,
    }
  }
  const hopSignal = createHopAbortScope(signal)
  let stopAttemptCancel = () => {}
  const disarmAttemptCancel = () => {
    stopAttemptCancel()
    stopAttemptCancel = () => {}
  }
  let stopCancel = disarmAttemptCancel
  const clusterSlot = requestPath === '/internal/v1/messages' && !!vmNodeId(exec?.vm)
  let requestStarted = false
  let nativeHandoff = false
  let handoff = null
  let observedHeaders = {}
  let observedReceipt = codexReceiptFromHeaders()
  let packedMeta = null
  const nativeMetadata = () =>
    handoff ? { ...handoff.metadata, nativeHandoff } : { nativeHandoff: false, providerResult: null }
  try {
    const redaction = await redactionContext({ routing, exec, redactionPrincipal, redactionSession })
    const prepared = envelope
      ? {
          envelope: await preparePrebuiltEnvelope(
            envelope,
            redaction,
            requestPath === '/internal/v1/messages',
            exec,
            cragPrint,
            dropSampling,
          ),
          thread: null,
          redaction,
        }
      : await workerEnvelope({
          body,
          reqHeaders,
          exec,
          identity,
          routing,
          stream: false,
          want1m,
          cacheTtl,
          preserveCacheBreakpoints,
          cliHop,
          cragPrint,
          promptSpec,
          callerCwd,
          requestContext,
          repaired,
          dropSampling,
          strictPassthrough,
          officialPassthrough,
          officialTraffic,
          safeguardsSanitized,
          outboundSessionId,
          slotSwitched,
          sessionPurified,
          redactionPrincipal,
          redactionSession,
          slotEpoch,
        })
    reportEnvelope(onEnvelope, prepared.envelope, {
      specStrippedFields: prepared.specStrippedFields || [],
      specVersion: prepared.specVersion || CLAUDE_CODE_SPEC_VERSION,
    })
    const useNativeHandoff = negotiateNativeHandoff(exec, {
      managedCrag,
      requestPath,
      requestContext,
      envelope: prepared.envelope,
    })
    if (useNativeHandoff || negotiateProviderResult(exec, { managedCrag, requestPath }))
      handoff = createNativeHandoffState({ nativeHandoff: useNativeHandoff, strictPassthrough })
    const resolvedCancelSessionId = resolveCancelSessionId(cancelSessionId, reqHeaders, prepared.envelope?.headers)
    const armAttemptCancel = () => {
      requestStarted = true
      nativeHandoff = useNativeHandoff
      const stopRemoteCancel = cancelOnAbort(exec, hopSignal.signal, requestId, resolvedCancelSessionId)
      stopAttemptCancel = () => {
        hopSignal.disarm()
        stopRemoteCancel()
      }
    }
    const sent = await sendPreparedInference(exec, {
      stream: false,
      managedCrag,
      nativeHandoff: useNativeHandoff,
      tenantId,
      slotWaitDeadlineMs,
      idleTimeoutMs,
      routing,
      requestPath,
      envelope: prepared.envelope,
      requestId,
      gatewayRequestId,
      maxRequestBytes,
      beforeInferencePost,
      packedCodec,
      armAttemptCancel,
      disarmAttemptCancel,
      signal: hopSignal.signal,
      timeoutMs,
    })
    const response = sent.response
    packedMeta = sent.packedMeta
    observedReceipt = codexReceiptFromHeaders(response.headers)
    observedHeaders = mergeRateLimitHeaders(publicHeaders(response.headers))
    handoff?.observeHeaders(response.headers)
    const data = await readAll(response)
    stopCancel()
    const receipt = codexReceiptFromHeaders(response.headers, response.trailers)
    observedReceipt = receipt
    const parsedRaw = await inferenceCodec.decode(data, { status: response.statusCode, signal: hopSignal.signal })
    let parsed = handoff ? handoff.consumeBody(parsedRaw) : parsedRaw
    if (prepared.redaction) parsed = await restoreJsonValue(parsed, prepared.redaction)
    if (handoff) {
      handoff.observeHeaders(response.trailers)
      handoff.observeMessage(parsed?.type === 'error' ? null : parsed)
      parsed = handoff.finish(parsed)
    }
    const headers = mergeProviderHeaders(
      mergeRateLimitHeaders(
        publicHeaders(nativeHandoff ? { ...response.headers, ...response.trailers } : response.headers),
      ),
      handoff?.providerResult?.response_headers,
    )
    const ok =
      response.statusCode >= 200 &&
      response.statusCode < 300 &&
      parsed?.type !== 'error' &&
      (!nativeHandoff || !parsed?.error)
    const result = restoreKernelErrorStatus({
      ok,
      status:
        nativeHandoff && parsed?.type === 'error' && response.statusCode < 400
          ? nativeErrorStatus(handoff, parsed, { strictPassthrough })
          : response.statusCode || 0,
      upstreamStatus: response.statusCode ?? null,
      via: 'go-worker',
      body: parsed,
      headers,
      usage: parsed?.usage || null,
      model: parsed?.model || null,
      stopReason: parsed?.stop_reason || null,
      terminalState: headers['x-terminal-state'] || null,
      clusterDeliveryUnconfirmed: clusterSlot && !handoff && ok && !isCompleteAssistantMessage({ body: parsed }),
      transportError: false,
      threadBetas: prepared.thread,
      hopRequestId: requestId,
      ...(receipt.turnTiming ? { turnTiming: receipt.turnTiming } : {}),
      ...(receipt.interruptTransport ? { interruptTransport: receipt.interruptTransport } : {}),
      ...(receipt.upstreamSent ? { upstreamSent: receipt.upstreamSent } : {}),
      ...(receipt.upstreamError ? { upstreamError: receipt.upstreamError } : {}),
      ...(receipt.modelsEtag ? { modelsEtag: receipt.modelsEtag } : {}),
      ...(packedMeta ? { udsPacked: packedMeta } : {}),
      ...nativeMetadata(),
    })
    return classifyManagedQueueRejection(result, managedCrag)
  } catch (error) {
    const blocked = redactionResult(error)
    if (blocked) return { ...blocked, hopRequestId: requestId, ...nativeMetadata() }
    if (error.code === 'invalid_kernel_request' || error.code === 'unsupported_capability')
      return { ...invalidKernelResult(error), hopRequestId: requestId, ...nativeMetadata() }
    if (hopSignal.signal?.aborted)
      return clientCancelledResult({
        via: 'go-worker',
        hopRequestId: requestId,
        ...(observedReceipt.turnTiming ? { turnTiming: observedReceipt.turnTiming } : {}),
        ...(observedReceipt.upstreamSent ? { upstreamSent: observedReceipt.upstreamSent } : {}),
        ...(observedReceipt.upstreamError ? { upstreamError: observedReceipt.upstreamError } : {}),
        ...(packedMeta ? { udsPacked: packedMeta } : {}),
        ...nativeMetadata(),
      })
    if (error instanceof InferencePostDenied) return error.result
    return {
      ok: false,
      status:
        nativeHandoff && handoff?.errorBody
          ? nativeErrorStatus(handoff, handoff.errorBody)
          : nativeHandoff
            ? error.status || 0
            : error.status === 413
              ? 413
              : 0,
      via: 'go-worker',
      body: handoff?.errorBody || {
        type: 'error',
        error: {
          type: error.status === 413 ? 'invalid_request_error' : 'worker_error',
          ...(error.status === 413 ? { details: { retryable: false } } : {}),
          code: error.code || 'worker_transport_error',
          message: String(error.message || error).slice(0, 300),
        },
      },
      headers: observedHeaders,
      clusterDeliveryUnconfirmed: clusterSlot && requestStarted,
      hopRequestId: requestId,
      ...(observedReceipt.turnTiming ? { turnTiming: observedReceipt.turnTiming } : {}),
      ...(observedReceipt.upstreamSent ? { upstreamSent: observedReceipt.upstreamSent } : {}),
      ...(observedReceipt.upstreamError ? { upstreamError: observedReceipt.upstreamError } : {}),
      ...(packedMeta ? { udsPacked: packedMeta } : {}),
      ...nativeMetadata(),
      terminalState:
        nativeHandoff && String(error.code).startsWith('native_handoff_')
          ? 'incomplete'
          : error.status === 413
            ? 'rejected'
            : 'transport_error',
      transportError:
        observedReceipt.upstreamSent !== 'unknown' &&
        error.status !== 413 &&
        !(nativeHandoff && String(error.code).startsWith('native_handoff_')),
    }
  } finally {
    stopCancel()
  }
}

async function streamGoWorkerRaw({
  requestContext = null,
  exec,
  body,
  reqHeaders = {},
  timeoutMs,
  idleTimeoutMs = 0,
  managedCrag = false,
  tenantId = '',
  slotWaitDeadlineMs,
  maxRequestBytes = 0,
  identity = null,
  routing,
  signal,
  deliveryMode = 'realtime',
  onEvent,
  onCommit,
  want1m = false,
  cacheTtl = null,
  preserveCacheBreakpoints = null,
  requestPath = '/internal/v1/messages',
  envelope = null,
  packedCodec = null,
  onInterruptReady = null,
  cliHop = false,
  cragPrint = null,
  promptSpec = null,
  callerCwd = null,
  repaired = false,
  dropSampling = false,
  strictPassthrough = false,
  officialPassthrough = null,
  officialTraffic = null,
  safeguardsSanitized = false,
  outboundSessionId = '',
  slotSwitched = false,
  sessionPurified = false,
  onEnvelope = null,
  onOutboundHeaders = null,
  redactionPrincipal = '',
  redactionSession = '',
  cancelSessionId = '',
  slotEpoch = null,
  gatewayRequestId = null,
  beforeInferencePost,
} = {}) {
  const requestId = randomUUID()
  if (isCrsMock()) {
    const {
      body: outboundBody,
      headers,
      specStrippedFields,
      specVersion,
    } = finalizeWorkerPayload({
      body,
      reqHeaders,
      exec,
      identity,
      routing,
      want1m,
      cliHop,
      cragPrint,
      requestContext,
      repaired,
      dropSampling,
      strictPassthrough,
      officialPassthrough,
      officialTraffic,
      safeguardsSanitized,
      outboundSessionId,
      slotSwitched,
      sessionPurified,
      slotEpoch,
    })
    const cleanPromptSpec = !nativeCragRequest(exec, cragPrint) && promptSpec ? sanitizePromptSpec(promptSpec) : null
    reportEnvelope(
      onEnvelope,
      {
        ...(cleanPromptSpec ? { prompt_spec: cleanPromptSpec } : {}),
        body: outboundBody,
        headers,
      },
      { specStrippedFields, specVersion },
    )
    const rejection = await beforeInferencePost?.()
    if (rejection) return rejection
    writeCrsTrace({ body: outboundBody, headers, stream: true })
    const scenario = mockScenario(exec)
    const mockStartedAt = Date.now()
    if (scenario === 'incomplete_stream') {
      if (deliveryMode === 'verified') {
        return {
          ok: false,
          status: 502,
          via: 'go-worker-mock-stream',
          body: { type: 'error', error: { type: 'api_error', message: 'stream closed before message_stop' } },
          headers: {},
          terminalState: 'incomplete',
          committed: false,
          hopRequestId: requestId,
        }
      }
      if (typeof onCommit === 'function') onCommit()
      if (onEvent) {
        await onEvent('event: message_start')
        await onEvent('data: {"type":"message_start","message":{"content":[]}}')
        await onEvent('')
        await onEvent('event: content_block_delta')
        await onEvent('data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}')
        await onEvent('')
        await onEvent('event: error')
        await onEvent('data: {"type":"error","error":{"type":"api_error","message":"stream incomplete"}}')
        await onEvent('')
      }
      return {
        ok: false,
        status: 200,
        via: 'go-worker-mock-stream',
        body: { type: 'error', error: { type: 'api_error', message: 'stream incomplete' } },
        headers: {},
        terminalState: 'incomplete',
        committed: true,
        hopRequestId: requestId,
      }
    }
    const payload = mockCrsPayload({ scenario })
    if (!payload.ok) {
      return {
        ...payload,
        via: 'go-worker-mock-stream',
        terminalState: 'rejected',
        committed: false,
        hopRequestId: requestId,
      }
    }
    const mockTiming = createStreamTiming(mockStartedAt)
    await emitMockSse(async (line) => {
      if (line.startsWith('data:')) {
        try {
          mockTiming.observe(JSON.parse(line.slice(5)))
        } catch {}
        if (typeof onCommit === 'function') onCommit()
      }
      if (onEvent) await onEvent(line)
    }, payload)
    return {
      ...payload,
      via: 'go-worker-mock-stream',
      terminalState: payload.ok ? 'verified' : 'error',
      committed: !!payload.ok,
      usage: payload.body?.usage || null,
      model: payload.body?.model || null,
      stopReason: payload.body?.stop_reason || null,
      hopRequestId: requestId,
      ...mockTiming.snapshot(),
    }
  }
  let committed = false
  const timing = createStreamTiming()
  const hopSignal = createHopAbortScope(signal)
  let stopAttemptCancel = () => {}
  const disarmAttemptCancel = () => {
    stopAttemptCancel()
    stopAttemptCancel = () => {}
  }
  let stopCancel = disarmAttemptCancel
  const clusterSlot = requestPath === '/internal/v1/messages' && !!vmNodeId(exec?.vm)
  let requestStarted = false
  let nativeHandoff = false
  let handoff = null
  let observedHeaders = {}
  let observedReceipt = codexReceiptFromHeaders()
  let packedMeta = null
  let firstGeneratedEventType = null
  let firstReleaseType = null
  let clientFirstWriteSourceType = null
  const nodeTimingMeta = () => ({
    firstGeneratedEventType,
    firstReleaseType,
    clientFirstWriteSourceType,
  })
  const nativeMetadata = () =>
    handoff ? { ...handoff.metadata, nativeHandoff } : { nativeHandoff: false, providerResult: null }
  try {
    const redaction = await redactionContext({ routing, exec, redactionPrincipal, redactionSession })
    const prepared = envelope
      ? {
          envelope: await preparePrebuiltEnvelope(
            envelope,
            redaction,
            requestPath === '/internal/v1/messages',
            exec,
            cragPrint,
            dropSampling,
          ),
          thread: null,
          redaction,
        }
      : await workerEnvelope({
          body,
          reqHeaders,
          exec,
          identity,
          routing,
          stream: true,
          deliveryMode,
          want1m,
          cacheTtl,
          preserveCacheBreakpoints,
          cliHop,
          cragPrint,
          promptSpec,
          callerCwd,
          requestContext,
          repaired,
          dropSampling,
          strictPassthrough,
          officialPassthrough,
          officialTraffic,
          safeguardsSanitized,
          outboundSessionId,
          slotSwitched,
          sessionPurified,
          redactionPrincipal,
          redactionSession,
          slotEpoch,
        })
    reportEnvelope(onEnvelope, prepared.envelope, {
      specStrippedFields: prepared.specStrippedFields || [],
      specVersion: prepared.specVersion || CLAUDE_CODE_SPEC_VERSION,
    })
    const useNativeHandoff = negotiateNativeHandoff(exec, {
      managedCrag,
      requestPath,
      requestContext,
      envelope: prepared.envelope,
    })
    if (useNativeHandoff || negotiateProviderResult(exec, { managedCrag, requestPath }))
      handoff = createNativeHandoffState({ nativeHandoff: useNativeHandoff, strictPassthrough })
    const resolvedCancelSessionId = resolveCancelSessionId(cancelSessionId, reqHeaders, prepared.envelope?.headers)
    const armAttemptCancel = () => {
      requestStarted = true
      nativeHandoff = useNativeHandoff
      const stopRemoteCancel = cancelOnAbort(exec, hopSignal.signal, requestId, resolvedCancelSessionId)
      stopAttemptCancel = () => {
        hopSignal.disarm()
        stopRemoteCancel()
      }
    }
    const sent = await sendPreparedInference(exec, {
      stream: true,
      deliveryMode,
      managedCrag,
      nativeHandoff: useNativeHandoff,
      tenantId,
      slotWaitDeadlineMs,
      idleTimeoutMs,
      routing,
      requestPath,
      envelope: prepared.envelope,
      requestId,
      gatewayRequestId,
      maxRequestBytes,
      beforeInferencePost,
      packedCodec,
      armAttemptCancel,
      disarmAttemptCancel,
      signal: hopSignal.signal,
      timeoutMs,
    })
    const response = sent.response
    packedMeta = sent.packedMeta
    observedReceipt = codexReceiptFromHeaders(response.headers)
    const headers = mergeRateLimitHeaders(publicHeaders(response.headers))
    observedHeaders = headers
    handoff?.observeHeaders(response.headers)
    const codexResponses =
      requestPath === '/internal/v1/codex/responses' || requestPath === '/internal/v1/codex/responses/packed'
    if (
      codexResponses &&
      response.statusCode === 200 &&
      observedReceipt.interruptTransport === 'websocket' &&
      typeof onInterruptReady === 'function'
    ) {
      try {
        onInterruptReady({
          requestId,
          interruptMode: 'websocket',
          interrupt: (responseId) => interruptWorker(exec, { requestId, responseId }),
        })
      } catch {}
    }
    const claudeMessages = requestPath === '/internal/v1/messages'
    const jsonReply = claudeMessages && /^application\/json\b/i.test(response.headers['content-type'] || '')
    if (jsonReply || (response.statusCode || 0) < 200 || (response.statusCode || 0) >= 300) {
      const data = await readAll(response, handoff ? MAX_BODY : 1024 * 1024)
      stopCancel()
      const receipt = codexReceiptFromHeaders(response.headers, response.trailers)
      observedReceipt = receipt
      let decoded = await inferenceCodec.decode(data, { status: response.statusCode, signal: hopSignal.signal })
      if (handoff) decoded = handoff.consumeBody(decoded)
      if (prepared.redaction) decoded = await restoreJsonValue(decoded, prepared.redaction)
      handoff?.observeHeaders(response.trailers)
      if (handoff) decoded = handoff.finish(decoded)
      const mergedHeaders = mergeProviderHeaders(headers, handoff?.providerResult?.response_headers)
      // A real HTTP error remains the failure, even if handoff metadata is absent.
      const result = restoreKernelErrorStatus({
        ok: false,
        status: response.statusCode || 0,
        upstreamStatus: response.statusCode ?? null,
        via: 'go-worker-stream',
        body: decoded,
        headers: mergedHeaders,
        committed: false,
        terminalState: headers['x-terminal-state'] || 'error',
        transportError: false,
        threadBetas: prepared.thread,
        hopRequestId: requestId,
        ...(receipt.turnTiming ? { turnTiming: receipt.turnTiming } : {}),
        ...(receipt.interruptTransport ? { interruptTransport: receipt.interruptTransport } : {}),
        ...(receipt.upstreamSent ? { upstreamSent: receipt.upstreamSent } : {}),
        ...(receipt.upstreamError ? { upstreamError: receipt.upstreamError } : {}),
        ...(receipt.modelsEtag ? { modelsEtag: receipt.modelsEtag } : {}),
        ...(packedMeta ? { udsPacked: packedMeta } : {}),
        nodeTiming: nodeTimingMeta(),
        ...nativeMetadata(),
      })
      return classifyManagedQueueRejection(result, managedCrag)
    }
    if (nativeHandoff) {
      const received = await consumeNativeHandoffStream(response, {
        state: handoff,
        deliveryMode,
        onEvent,
        isCommitEvent: isDownstreamCommitEvent,
        onCommit: (commitHeaders) => {
          committed = true
          onCommit?.(mergeRateLimitHeaders(publicHeaders({ ...headers, ...(commitHeaders || {}) })))
        },
        onObserve: (event) => {
          timing.observe(event)
          if (event.type === 'message_start') rememberThreadTurn(event.message?.id, prepared.thread)
          if (event.type === 'message_stop') stopCancel()
        },
        onProviderResult: (result) => {
          // Freeze the already-observed generation window at the native stop;
          // internal metadata alone must not start a TTFT/generation clock.
          if (result.stop_reason && timing.snapshot().firstByteAt != null) {
            timing.observe({ type: 'message_delta', delta: { stop_reason: result.stop_reason } })
          }
        },
        restoreEvent: prepared.redaction ? (event) => restoreJsonValue(event, prepared.redaction) : null,
        onOutboundHeaders: (event) => {
          if (
            !event.headers ||
            typeof event.headers !== 'object' ||
            Array.isArray(event.headers) ||
            typeof onOutboundHeaders !== 'function'
          )
            return
          try {
            const body = event.body == null ? undefined : capOutboundBody(event.body)
            onOutboundHeaders(event.headers, {
              body,
              body_truncated: event.body_truncated === true || (typeof event.body === 'string' && body !== event.body),
            })
          } catch {
            console.warn('[worker] outbound header observer failed')
          }
        },
      })
      stopCancel()
      const body = received.body
      const failed = body?.type === 'error' || !!body?.error
      const trailers = publicHeaders(response.trailers)
      const status = failed ? nativeErrorStatus(handoff, body, { strictPassthrough }) : response.statusCode
      return {
        ok: !failed,
        status,
        upstreamStatus: response.statusCode ?? null,
        via: 'go-worker-stream',
        body,
        headers: mergeProviderHeaders(
          mergeRateLimitHeaders(publicHeaders({ ...received.headers, ...headers, ...trailers })),
          handoff?.providerResult?.response_headers,
        ),
        hopRequestId: requestId,
        ...nativeMetadata(),
        ...timing.snapshot(),
        sawMessageStop: received.sawMessageStop,
        committed,
        terminalState: failed
          ? strictPassthrough && !committed && status >= 400
            ? 'rejected'
            : 'incomplete'
          : 'verified',
        transportError: false,
        threadBetas: prepared.thread,
      }
    }
    let buffer = ''
    let receivedAt = null
    let lastError = null
    let dataBuf = ''
    let sseUsage = null
    let sseModel = null
    let sseStop = null
    let sseRateHeaders = {}
    let firstSeenEventType = null
    let responsesId = null
    let responsesTerminal = null
    const assembler = createClaudeMessageAssembler()
    const pendingLines = []
    const takeSseEvent = () => {
      try {
        const event = JSON.parse(dataBuf)
        dataBuf = ''
        return event && typeof event === 'object' ? event : null
      } catch {
        return null
      }
    }
    const flushCommit = async (triggerEvent = null) => {
      if (committed) return
      committed = true
      if (firstReleaseType == null) {
        firstReleaseType = typeof triggerEvent?.type === 'string' && triggerEvent.type ? triggerEvent.type : null
      }
      if (clientFirstWriteSourceType == null) {
        clientFirstWriteSourceType =
          firstSeenEventType || (typeof triggerEvent?.type === 'string' && triggerEvent.type ? triggerEvent.type : null)
      }
      if (typeof onCommit === 'function')
        onCommit(mergeRateLimitHeaders(publicHeaders({ ...sseRateHeaders, ...headers })))
      if (onEvent) {
        for (const queued of pendingLines) await onEvent(queued)
      }
      pendingLines.length = 0
    }
    const emitLine = async (line) => {
      if (!committed) {
        pendingLines.push(line)
        return
      }
      if (onEvent) await onEvent(line)
    }
    const observeSseEvent = (event) => {
      if (!event) return event
      if (firstSeenEventType == null && typeof event.type === 'string' && event.type) {
        firstSeenEventType = event.type
      }
      const hadToken = timing.snapshot().firstTokenAt != null
      timing.observe(event, receivedAt)
      if (!hadToken && timing.snapshot().firstTokenAt != null && typeof event.type === 'string' && event.type) {
        firstGeneratedEventType = event.type
      }
      if (claudeMessages && isClaudeSlotOAuthError(event)) {
        lastError = slotOAuthUnavailable().body
        return lastError
      }
      if (event.type === 'response_headers' && event.headers && typeof event.headers === 'object') {
        sseRateHeaders = { ...sseRateHeaders, ...event.headers }
      }
      if (event.type === 'error' || (codexResponses && event.type === 'response.failed')) {
        const error = event.error ?? event.response?.error
        lastError = codexResponses
          ? {
              ...event,
              error: {
                type: 'upstream_error',
                message: 'Upstream returned a Responses error',
                ...error,
                code: error?.code || 'upstream_error',
              },
            }
          : event
        handoff?.observeError(lastError)
      }
      if (codexResponses && event.response && typeof event.response === 'object' && !Array.isArray(event.response)) {
        if (typeof event.response.id === 'string') responsesId = event.response.id
        if (['response.completed', 'response.done', 'response.incomplete'].includes(event.type)) {
          responsesTerminal = event
          stopCancel()
        }
      }
      if (event.type === 'message_stop') {
        sawMessageStop = true
        stopCancel()
      }
      if (event.type === 'message_start') rememberThreadTurn(event.message?.id, prepared.thread)
      const evUsage = usageFromSseEvent(event)
      if (evUsage) sseUsage = mergeUsage(sseUsage, evUsage)
      if (event.message?.model) sseModel = event.message.model
      const stop = event.message?.stop_reason || event.delta?.stop_reason
      if (stop) sseStop = stop
      return event
    }
    const shouldCommit = (event) =>
      lastError?.error?.code !== ErrorCode.SLOT_OAUTH_UNAVAILABLE &&
      (isDownstreamCommitEvent(event) || (!!event && event === responsesTerminal))
    const publicSseLine = (line, event) => {
      if (event?.error?.code !== ErrorCode.SLOT_OAUTH_UNAVAILABLE) return line
      const { body } = mapUpstreamError(503, event)
      return `data: ${JSON.stringify({ type: 'error', ...body })}`
    }
    const firstByteMs = Math.max(0, Number(timeoutMs) || 0)
    const idleMs = Math.max(0, Number(idleTimeoutMs) || 0)
    let lastChunkAt = Date.now()
    let sawChunk = false
    let sawMessageStop = false
    let outboundHeadersFrame = false
    let idleTimer = null
    if (!managedCrag && (firstByteMs > 0 || idleMs > 0)) {
      idleTimer = setInterval(() => {
        const limit = sawChunk ? idleMs : firstByteMs
        if (limit <= 0) return
        if (Date.now() - lastChunkAt < limit) return
        const which = sawChunk ? 'idle' : 'first-byte'
        response.destroy(
          Object.assign(new Error(`slot worker ${which} timeout after ${limit}ms`), { code: 'worker_timeout' }),
        )
      }, 1000)
      idleTimer.unref?.()
    }
    try {
      // message_stop is the protocol terminal event, but the kernel still sends
      // job_done and its trailers afterward. Keep reading until the worker
      // closes the response so a normal completion is not mistaken for cancel.
      const decoder = new StringDecoder('utf8')
      const sseRestorer = prepared.redaction ? createSseRestorer(prepared.redaction) : null
      for await (const chunk of response) {
        receivedAt = Date.now()
        buffer += decoder.write(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk))
        let newline
        while ((newline = buffer.indexOf('\n')) >= 0) {
          let line = buffer.slice(0, newline).replace(/\r$/, '')
          if (sseRestorer) line = await sseRestorer.line(line)
          buffer = buffer.slice(newline + 1)
          // CLI diagnostics share the internal stream, never the caller's SSE.
          if (line.startsWith('event:'))
            outboundHeadersFrame = ['kin_outbound_headers', 'kin_provider_result'].includes(line.slice(6).trim())
          if (outboundHeadersFrame) {
            if (line.startsWith('data:')) {
              const event = parseJson(line.slice(5).trim())
              if (event?.type === 'kin_provider_result') handoff?.observeResult(event)
              if (
                event?.type === 'kin_outbound_headers' &&
                event.headers &&
                typeof event.headers === 'object' &&
                !Array.isArray(event.headers) &&
                typeof onOutboundHeaders === 'function'
              ) {
                try {
                  const body = event.body == null ? undefined : capOutboundBody(event.body)
                  onOutboundHeaders(event.headers, {
                    body,
                    body_truncated:
                      event.body_truncated === true || (typeof event.body === 'string' && body !== event.body),
                  })
                } catch {
                  console.warn('[worker] outbound header observer failed')
                }
              }
            }
            if (line === '') outboundHeadersFrame = false
            continue
          }
          if (line) {
            sawChunk = true
            lastChunkAt = Date.now()
          }
          applyClaudeSSELineToMessage(line, assembler)
          if (line.startsWith('data:')) {
            const piece = line.slice(5).trim()
            if (piece && piece !== '[DONE]') {
              dataBuf = dataBuf ? `${dataBuf}\n${piece}` : piece
              const event = observeSseEvent(takeSseEvent())
              line = publicSseLine(line, event)
              if (shouldCommit(event)) await flushCommit(event)
            }
          } else if (line === '') {
            if (dataBuf) {
              const event = takeSseEvent()
              dataBuf = ''
              observeSseEvent(event)
              if (shouldCommit(event)) await flushCommit(event)
            }
          } else if (dataBuf && !line.startsWith('event:') && !line.startsWith(':')) {
            dataBuf = `${dataBuf}\n${line}`
            const event = observeSseEvent(takeSseEvent())
            if (shouldCommit(event)) await flushCommit(event)
          }
          await emitLine(line)
        }
        if (sawChunk && !outboundHeadersFrame && buffer) lastChunkAt = Date.now()
      }
      stopCancel()
      buffer += decoder.end()
      if (buffer && !outboundHeadersFrame) {
        applyClaudeSSELineToMessage(buffer, assembler)
        if (buffer.startsWith('data:')) {
          const piece = buffer.slice(5).trim()
          if (piece && piece !== '[DONE]') {
            dataBuf = dataBuf ? `${dataBuf}\n${piece}` : piece
            const event = observeSseEvent(takeSseEvent())
            buffer = publicSseLine(buffer, event)
            if (shouldCommit(event)) await flushCommit(event)
          }
        }
        await emitLine(buffer)
      }
      if (dataBuf) {
        const event = observeSseEvent(takeSseEvent())
        if (shouldCommit(event)) await flushCommit(event)
      }
      const receipt = codexReceiptFromHeaders(response.headers, response.trailers)
      observedReceipt = receipt
      const trailers = mergeRateLimitHeaders(publicHeaders(response.trailers))
      handoff?.observeHeaders(response.trailers)
      const meta = streamMetaFromHeaders({ ...headers, ...trailers })
      const assembled = assembler.message
      const incomplete = responsesTerminal?.type === 'response.incomplete'
      const stopReason =
        responsesTerminal?.response.incomplete_details?.reason ||
        meta.stopReason ||
        sseStop ||
        assembled?.stop_reason ||
        null
      if (codexResponses && !responsesTerminal && !lastError) {
        lastError = {
          type: 'error',
          error: {
            type: 'upstream_error',
            code: 'upstream_stream_incomplete',
            message: 'Upstream closed the stream without a terminal Responses event',
          },
        }
        if (committed && onEvent) {
          const failed = { ...(responsesId ? { id: responsesId } : {}), status: 'failed', error: lastError.error }
          await onEvent(`data: ${JSON.stringify({ type: 'response.failed', response: failed })}`)
          await onEvent('')
        }
      }
      const complete =
        !lastError &&
        (codexResponses
          ? !!responsesTerminal
          : isCompleteAssistantMessage({ body: assembled, stopReason, sawMessageStop }))
      if (!committed && complete) await flushCommit(responsesTerminal || null)
      const terminalState = complete && !incomplete ? 'verified' : 'incomplete'
      const rateHeaders = mergeProviderHeaders(
        mergeRateLimitHeaders({ ...sseRateHeaders, ...headers, ...trailers }),
        handoff?.providerResult?.response_headers,
      )
      const responseBody = lastError ||
        responsesTerminal?.response ||
        assembled || { type: 'message', role: 'assistant', content: [] }
      // A native activity timeout can follow HTTP/SSE metadata but precede
      // visible output. It is neither an empty hop nor a transport failure.
      const nativeTimeout = managedCrag && lastError?.error?.type === 'timeout_error'
      return restoreUncommittedHop({
        ok: response.statusCode === 200 && !lastError && complete,
        status:
          lastError && handoff?.providerResult
            ? nativeErrorStatus(handoff, lastError, { strictPassthrough })
            : nativeTimeout && !committed
              ? 504
              : response.statusCode || 0,
        upstreamStatus: response.statusCode ?? null,
        via: 'go-worker-stream',

        body: handoff ? handoff.finish(responseBody) : responseBody,
        headers: rateHeaders,
        // Trailer stays authoritative, but it may carry totals only (Codex/Responses hops).
        // Merge so SSE `input_tokens_details` / cache breakdown survives instead of being short-circuited.
        usage: mergeUsage(mergeUsage(assembled?.usage || null, sseUsage), meta.usage),
        model: meta.model || responsesTerminal?.response.model || sseModel || assembled?.model || null,
        stopReason,
        // Keep provider diagnostics even when a later error replaces the assembled body.
        stopDetails: assembled?.stop_details ?? null,
        sawMessageStop,
        ...timing.snapshot(),
        committed,
        terminalState: nativeTimeout && !committed ? 'rejected' : terminalState,
        clusterDeliveryUnconfirmed: clusterSlot && !complete && !sawMessageStop && !lastError,
        transportError: false,
        threadBetas: prepared.thread,
        hopRequestId: requestId,
        ...(receipt.turnTiming ? { turnTiming: receipt.turnTiming } : {}),
        ...(receipt.interruptTransport ? { interruptTransport: receipt.interruptTransport } : {}),
        ...(receipt.upstreamSent ? { upstreamSent: receipt.upstreamSent } : {}),
        ...(receipt.upstreamError ? { upstreamError: receipt.upstreamError } : {}),
        ...(receipt.modelsEtag ? { modelsEtag: receipt.modelsEtag } : {}),
        ...(packedMeta ? { udsPacked: packedMeta } : {}),
        nodeTiming: nodeTimingMeta(),
        ...nativeMetadata(),
      })
    } finally {
      if (idleTimer) clearInterval(idleTimer)
    }
  } catch (error) {
    const blocked = redactionResult(error)
    if (blocked) return { ...blocked, ...timing.snapshot(), committed, hopRequestId: requestId, ...nativeMetadata() }
    if (error.code === 'invalid_kernel_request' || error.code === 'unsupported_capability')
      return {
        ...invalidKernelResult(error),
        ...timing.snapshot(),
        committed,
        hopRequestId: requestId,
        ...nativeMetadata(),
      }
    if (hopSignal.signal?.aborted) {
      return clientCancelledResult({
        via: 'go-worker-stream',
        ...timing.snapshot(),
        committed,
        hopRequestId: requestId,
        ...(observedReceipt.turnTiming ? { turnTiming: observedReceipt.turnTiming } : {}),
        ...(observedReceipt.upstreamSent ? { upstreamSent: observedReceipt.upstreamSent } : {}),
        ...(observedReceipt.upstreamError ? { upstreamError: observedReceipt.upstreamError } : {}),
        ...(packedMeta ? { udsPacked: packedMeta } : {}),
        nodeTiming: nodeTimingMeta(),
        ...nativeMetadata(),
      })
    }
    if (error instanceof InferencePostDenied) return error.result
    return {
      ok: false,
      status:
        nativeHandoff && handoff?.errorBody
          ? nativeErrorStatus(handoff, handoff.errorBody)
          : nativeHandoff
            ? error.status || 0
            : error.status === 413
              ? 413
              : 0,
      via: 'go-worker-stream',
      body: handoff?.errorBody || {
        type: 'error',
        error: {
          type: error.status === 413 ? 'invalid_request_error' : 'worker_error',
          ...(error.status === 413 ? { details: { retryable: false } } : {}),
          code: error.code || 'worker_transport_error',
          message: String(error.message || error).slice(0, 300),
        },
      },
      headers: observedHeaders,
      clusterDeliveryUnconfirmed: clusterSlot && requestStarted,
      hopRequestId: requestId,
      ...(observedReceipt.turnTiming ? { turnTiming: observedReceipt.turnTiming } : {}),
      ...(observedReceipt.upstreamSent ? { upstreamSent: observedReceipt.upstreamSent } : {}),
      ...(observedReceipt.upstreamError ? { upstreamError: observedReceipt.upstreamError } : {}),
      ...(packedMeta ? { udsPacked: packedMeta } : {}),
      nodeTiming: nodeTimingMeta(),
      ...nativeMetadata(),
      ...timing.snapshot(),
      committed,
      terminalState:
        committed || (nativeHandoff && String(error.code).startsWith('native_handoff_'))
          ? 'incomplete'
          : error.status === 413
            ? 'rejected'
            : 'transport_error',
      transportError:
        observedReceipt.upstreamSent !== 'unknown' &&
        error.status !== 413 &&
        !(nativeHandoff && String(error.code).startsWith('native_handoff_')),
    }
  } finally {
    stopCancel()
  }
}

export async function workerHealth(exec, { timeoutMs = 3000, signal, requireInternalToken = false } = {}) {
  if (isCrsMock()) {
    const claude = exec?.vm?.claude || {}
    const hasCredential = hasCredentialPresence(claude)
    return {
      ok: hasCredential,
      status: hasCredential ? 'ready' : 'degraded',
      vm_id: exec?.vmId || null,
      proxy_configured: true,
      credential: {
        has_access: hasAccessPresence(claude),
        has_refresh: hasRefreshPresence(claude),
        generation: 1,
        needs_refresh: !hasAccessPresence(claude),
      },
      source: 'go-worker-mock',
    }
  }
  try {
    const response = await workerRequest(exec, {
      requestPath: '/internal/health',
      timeoutMs,
      signal,
      requireInternalToken,
    })
    const body = parseJson(await readAll(response, 1024 * 1024))
    const status = response.statusCode || 0
    const bodyObj = body && typeof body === 'object' && !Array.isArray(body) ? body : null
    const ok = status === 200 && bodyObj?.ok === true
    const health = { ...(bodyObj || {}), ok, status }
    // Transport metadata is client-owned, never supplied by the response body.
    delete health.internalTokenAuthenticated
    if (requireInternalToken) {
      // CRAG v3.0.8 includes effective_config only on token-authenticated internal health.
      const effectiveConfig = bodyObj?.effective_config
      const crag =
        health.runtime_variant === 'crag-v2' ||
        (health.runtime_variant == null && health.dataplane === 'crag' && health.kernel_version === 'v2')
      if (
        (ok || status === 503) &&
        crag &&
        effectiveConfig &&
        typeof effectiveConfig === 'object' &&
        !Array.isArray(effectiveConfig)
      ) {
        health.internalTokenAuthenticated = true
      }
    }
    return health
  } catch (error) {
    return {
      ok: false,
      status: 0,
      error: String(error.message || error).slice(0, 300),
      code: error.code || 'worker_unavailable',
    }
  }
}

/**
 * Relink a local slot's `.credentials.json` onto the panel's authoritative
 * `credentials.json`. Under Panel SSOT a slot-written regular `.credentials.json`
 * is never adopted over the panel store.
 */
export function repairLocalCredentialLink(homeDir) {
  if (!homeDir) return Promise.resolve({ linked: false, error: 'home missing' })
  return withCredentialRefreshLock(String(homeDir), async () => relinkPanelCredential(homeDir))
}

function relinkPanelCredential(homeDir) {
  return ensureOfficialCredentialLink(homeDir, { ...slotUidGidFromHomeDir(homeDir), adoptOfficial: false })
}

/** Whether the control plane's `bin/kin-worker` keeps the refresh attempt journal (no token, no network). */
export function probeWorkerAttemptGuard(exec, opts = {}) {
  return probeAttemptGuard(exec, opts)
}

export async function ensureWorkerCredential(
  exec,
  { force = false, skewMs = REFRESH_SKEW_MS, signal, negativeCacheMs, bypassNegativeCache = false } = {},
) {
  if (signal?.aborted) {
    const err = new Error('OAuth credential refresh aborted')
    err.name = 'AbortError'
    err.code = 'ABORT_ERR'
    throw err
  }
  if (isCrsMock()) {
    return {
      ok: true,
      status: 200,
      refreshed: !!force,
      credential: {
        has_access: hasAccessPresence(exec?.vm?.claude),
        has_refresh: hasRefreshPresence(exec?.vm?.claude),
        generation: exec?.vm?.claude?._token_version || 1,
      },
    }
  }

  // Keep the local `.credentials.json` alias pointed at panel `credentials.json` without ever adopting CLI writes.
  if (exec?.homeDir) relinkPanelCredential(exec.homeDir)
  const credential = readWorkerCredentialFile(exec.homeDir)
  if (!credential) {
    return {
      ok: false,
      status: 400,
      refreshed: false,
      error: { code: 'credential_required', message: 'slot has no credential file' },
    }
  }

  const now = Date.now()
  const apiKey = isApiKeyMode(credential.type || credential.mode)
  const alreadyFresh = apiKey || (!force && !needsRefresh(credential.expires_at, now, skewMs))
  if (alreadyFresh) {
    return {
      ok: true,
      status: 200,
      refreshed: false,
      refresh_class: 'already_fresh',
      credential: credentialSummary(credential, now),
    }
  }

  const snapshotRefresh = String(credential.refresh_token || '')
  const lockKey = String(exec.homeDir || exec.vm?.id || 'credential')
  const readStamp = () => String(readWorkerCredentialFile(exec.homeDir)?.refresh_token || '')
  return withCredentialRefreshLock(
    lockKey,
    async () => {
      if (exec?.homeDir) relinkPanelCredential(exec.homeDir)
      const live = readWorkerCredentialFile(exec.homeDir) || credential
      const liveRefresh = String(live?.refresh_token || '')
      if (snapshotRefresh && liveRefresh && snapshotRefresh !== liveRefresh) {
        return {
          ok: true,
          status: 200,
          refreshed: false,
          refresh_class: 'already_fresh',
          credential: credentialSummary(live, Date.now()),
        }
      }
      const liveNow = Date.now()
      if (!force && !needsRefresh(live.expires_at, liveNow, skewMs) && !isApiKeyMode(live.type || live.mode)) {
        return {
          ok: true,
          status: 200,
          refreshed: false,
          refresh_class: 'already_fresh',
          credential: credentialSummary(live, liveNow),
        }
      }
      // The panel worker only refreshes inside its own 5-minute window; an early
      // scheduled refresh has to force it.
      const result = await runSlotOauth(exec, 'refresh', { force: !!force || skewMs > REFRESH_SKEW_MS })
      const body = result?.body || {}
      const refreshedCredential = readWorkerCredentialFile(exec.homeDir)
      const mapped = {
        ok: !!result?.ok,
        status: result?.status || 0,
        refreshed: !!body.refreshed,
        refresh_class: result?.ok ? (body.refreshed ? 'rotated' : 'already_fresh') : undefined,
        credential: result?.ok ? credentialSummary({ ...(refreshedCredential || {}), ...body }, Date.now()) : undefined,
        error: result?.ok ? undefined : body.error,
        attempt_guard: result?.attempt_guard,
      }
      if (!mapped.ok && body.grant_rejected === true) {
        mapped.error = { code: 'oauth_revoked', message: 'OAuth refresh grant was rejected' }
        mapped.grant_rejected = true
      }
      if (!mapped.ok) mapped.refresh_class = classifyCredentialRefresh(mapped)
      return mapped
    },
    {
      singleflight: true,
      signal,
      ...(negativeCacheMs !== undefined ? { negativeCacheMs } : {}),
      bypassNegativeCache,
      negativeCacheStamp: readStamp,
      isNegativeCacheValid: (stamp) => !stamp || readStamp() === stamp,
    },
  )
}

export function credentialSummary(credential, now = Date.now()) {
  if (!credential) return undefined
  const expiresAt = credential.expires_at ?? null
  const expiresAtMs =
    Number(expiresAt) && Number(expiresAt) < 10_000_000_000 ? Number(expiresAt) * 1000 : Number(expiresAt)
  return {
    type: credential.type || credential.mode || null,
    mode: credential.mode || credential.type || null,
    account_uuid: credential.account_uuid || null,
    org_uuid: credential.org_uuid || null,
    scope: credential.scope || null,
    auth_scheme: credential.auth_scheme || null,
    has_access: credential.has_access ?? !!(credential.access_token || credential.api_key),
    has_refresh: credential.has_refresh ?? !!credential.refresh_token,
    needs_refresh: isApiKeyMode(credential.type || credential.mode)
      ? false
      : needsRefresh(expiresAt, now, REFRESH_SKEW_MS),
    expires_at: expiresAt,
    ttl_seconds:
      Number.isFinite(expiresAtMs) && expiresAtMs > 0 ? Math.max(0, Math.ceil((expiresAtMs - now) / 1000)) : null,
    generation: credential._token_version || null,
  }
}

export async function importWorkerCredential(
  exec,
  credential,
  { timeoutMs = 60000, signal, includeMachineProfile } = {},
) {
  return withCredentialRefreshLock(String(exec.homeDir || exec.vm?.id || 'credential'), async () => {
    try {
      const writeOpts = includeMachineProfile === undefined ? undefined : { includeMachineProfile }
      if (!writeWorkerCredentialFile(exec.homeDir, credential, writeOpts)) throw new Error('credential_required')
      // Panel SSOT: one-way project the imported credential down to the slot.
      const host = slotHost(exec.vm)
      const push = host.syncCredentials || host.onImport
      if (typeof push === 'function') await push(exec.vm, path.dirname(exec.homeDir))
    } catch (error) {
      return {
        ok: false,
        status: 500,
        error: { code: 'credential_import_failed', message: '凭证导入未完成，请检查 VM 连接后重试面板导入' },
      }
    }
    return {
      ok: true,
      status: 200,
      credential: {
        has_access: !!credential?.access_token || !!credential?.api_key,
        has_refresh: !!credential?.refresh_token,
        expires_at: credential?.expires_at || null,
        generation: Date.now(),
      },
    }
  })
}

function clientCredentialRequired() {
  return { ok: false, status: 409, error: { code: 'credential_required', message: '请先在面板导入凭证' } }
}

function staleClientCredential(result) {
  const code = refreshErrorCodeOf(result)
  // Only return known grant errors; worker output may contain credential values.
  const refreshCode = ['invalid_grant', 'invalid_refresh_token', 'refresh_token_missing', 'oauth_revoked'].includes(
    code,
  )
    ? code
    : undefined
  return {
    ok: false,
    status: refreshCode ? 409 : 502,
    refreshed: false,
    refresh_class: refreshCode ? 'fatal' : 'retryable',
    error: {
      code: 'client_credential_stale',
      ...(refreshCode ? { refresh_code: refreshCode } : {}),
      message: refreshCode ? '客户端凭证无法刷新，请在面板更新凭证' : '客户端凭证未能刷新，请检查 VM 连接后重试',
    },
  }
}

async function reconcileClaudeClientCredentials(
  exec,
  { host = slotHost(exec.vm), ensureRemoteLink = ensureRemoteOfficialCredentialLink, refreshInSlot } = {},
) {
  return withCredentialRefreshLock(String(exec.homeDir || exec.vm?.id || 'credential'), async () => {
    try {
      if (!exec.homeDir) return clientCredentialRequired()
      const slotDir = path.dirname(exec.homeDir)
      const repairLocalLink = () => {
        // Panel SSOT: a loose native alias is never adopted over panel credentials.json.
        if (
          !ensureOfficialCredentialLink(exec.homeDir, { ...slotUidGidFromHomeDir(exec.homeDir), adoptOfficial: false })
            .linked
        ) {
          throw new Error('credential_link_failed')
        }
      }
      const projectToSlot = async () => {
        const push = host.syncCredentials || host.onImport
        if (typeof push === 'function') await push(exec.vm, slotDir)
        if (host.kind === 'node' && !(await ensureRemoteLink(exec.vm, slotDir))?.linked) {
          throw new Error('remote_link_failed')
        }
      }
      const credential = readWorkerCredentialFile(exec.homeDir)
      const mode = credential?.type || credential?.mode
      const refreshable = canRefreshCredential(mode)
      const hasAccess = hasAccessPresence(credential || {})
      const hasRefresh = hasRefreshPresence(credential || {})
      if (!hasAccess && !(refreshInSlot && refreshable && hasRefresh)) return clientCredentialRequired()
      stripWorkerCredentialEmail(exec.homeDir)
      repairLocalLink()
      if (!refreshInSlot) {
        await projectToSlot()
        return {
          ok: true,
          synced: true,
          credential: credentialSummary(readWorkerCredentialFile(exec.homeDir) || credential),
        }
      }

      let live = readWorkerCredentialFile(exec.homeDir) || credential
      let refreshed = false
      if (refreshable && (!hasAccess || needsRefresh(live.expires_at))) {
        if (!hasRefresh) return staleClientCredential({ error: { code: 'refresh_token_missing' } })
        let result
        try {
          // This already holds the same lock as imports and panel refreshes.
          result = await refreshInSlot(exec, 'refresh', { force: false })
        } catch {
          return staleClientCredential()
        }
        if (!result?.ok) return staleClientCredential({ error: result?.body?.error })
        stripWorkerCredentialEmail(exec.homeDir)
        live = readWorkerCredentialFile(exec.homeDir)
        if (!live || !hasAccessPresence(live) || needsRefresh(live.expires_at)) return staleClientCredential()
        repairLocalLink()
        refreshed = !!result.body?.refreshed
      } else if (!refreshable && !isApiKeyMode(mode)) {
        const expiry = expiresAtToMs(live.expires_at)
        if (expiry && expiry <= Date.now()) return staleClientCredential({ error: { code: 'refresh_token_missing' } })
      }
      // One-way project the panel's authoritative credential down to the slot before admitting the client.
      await projectToSlot()
      return {
        ok: true,
        status: 200,
        synced: true,
        refreshed,
        refresh_class: refreshed ? 'rotated' : 'already_fresh',
        credential: credentialSummary(live),
      }
    } catch {
      return {
        ok: false,
        status: 502,
        error: {
          code: 'client_credential_sync_failed',
          message: '客户端凭证同步失败，请检查 VM 连接后重试同步；无需重新换票',
        },
      }
    }
  })
}

/** Sync after a panel import or an explicit /sync, without exchanging a new token. */
export function syncClaudeClientCredentials(exec, options) {
  return reconcileClaudeClientCredentials(exec, options)
}

/** Prepare the native credential alias and refresh due OAuth grants via the slot. */
export function prepareClaudeClientCredentials(exec, { refreshInSlot = runSlotOauth, ...options } = {}) {
  return reconcileClaudeClientCredentials(exec, { ...options, refreshInSlot })
}

export async function callWorkerPost(
  exec,
  requestPath,
  body,
  { timeoutMs = 20000, signal, requireInternalToken = false } = {},
) {
  try {
    const response = await workerRequest(exec, {
      method: 'POST',
      requestPath,
      body,
      timeoutMs,
      signal,
      requireInternalToken,
      maxRequestBytes: 8192,
    })
    const parsed = parseJson(await readAll(response, 16384), response.statusCode)
    return {
      ok: response.statusCode >= 200 && response.statusCode < 300 && parsed?.ok !== false,
      status: response.statusCode || 0,
      body: parsed,
      headers: publicHeaders(response.headers),
      via: 'go-worker',
    }
  } catch (error) {
    return {
      ok: false,
      status: error.status === 413 ? 413 : 0,
      body: { error: { code: error.code || 'worker_transport_error', message: 'Slot control request failed' } },
      headers: {},
      via: 'go-worker',
      transportError: error.status !== 413,
    }
  }
}

function buildActiveCragUsageExec(exec = {}) {
  if (!exec || typeof exec !== 'object') return null
  const base = workerPaths(exec)
  const socketPath = exec?.vm?.runtime?.kernel_socket || (base.runDir ? path.join(base.runDir, 'kernel.sock') : null)
  if (!socketPath || !fs.existsSync(socketPath)) return null
  const kernelConfig = exec?.homeDir ? readSlotKernelConfig(exec.homeDir) : null
  const active =
    cragV2KernelActive({
      vm: exec?.vm,
      health: exec?.workerStatus,
      kernelConfig,
    }) || Boolean(exec?.vm?.runtime?.kernel_socket)
  if (!active) return null
  return {
    ...exec,
    vm: {
      ...(exec?.vm || {}),
      runtime: {
        ...(exec?.vm?.runtime || {}),
        worker_socket: socketPath,
        worker_token_file: base.tokenPath,
        worker_run_dir: base.runDir,
      },
    },
  }
}

export async function callWorkerGet(
  exec,
  requestPath,
  { timeoutMs = 30000, signal, requireInternalToken = false, maxResponseBytes } = {},
) {
  if (isCrsMock()) {
    if (requestPath === '/internal/v1/models') {
      return {
        ok: true,
        status: 200,
        body: {
          object: 'list',
          data: [
            {
              id: process.env.KIN_MOCK_MODEL || 'claude-haiku-4-5-20251001',
              object: 'model',
              owned_by: 'anthropic',
            },
          ],
        },
        headers: {},
        via: 'go-worker-mock',
      }
    }
    if (requestPath === '/internal/identity') {
      return {
        ok: true,
        status: 200,
        body: {
          ok: true,
          identity: {
            schema_version: '1',
            runtime_kind: exec?.vm?.runtime?.type || 'docker',
            hostname: exec?.vmId || 'mock',
            os_pretty: 'Mock OS',
            arch: 'x64',
            goos: 'linux',
            worker_version: 'mock',
            collected_at: new Date().toISOString(),
          },
        },
        headers: {},
        via: 'go-worker-mock',
      }
    }
    if (requestPath === '/internal/oauth/usage') {
      return {
        ok: true,
        status: 200,
        body: {
          five_hour: { utilization: 0.12, resets_at: '2026-08-19T20:00:00Z' },
          seven_day: { utilization: 0.34, resets_at: '2026-08-25T00:00:00Z' },
          limits: [
            {
              kind: 'weekly_scoped',
              percent: 21,
              resets_at: '2026-08-25T00:00:00Z',
              scope: { model: { display_name: 'Fable' } },
            },
          ],
        },
        headers: {},
        via: 'go-worker-mock',
      }
    }
  }
  if (requestPath === '/internal/v1/models') {
    return runSlotOauth(exec, 'models', { timeoutMs })
  }
  if (requestPath === '/internal/oauth/usage') {
    const cragExec = buildActiveCragUsageExec(exec)
    if (cragExec) {
      const cragResult = await callWorkerGet(cragExec, '/internal/v1/oauth/usage', {
        timeoutMs,
        signal,
        maxResponseBytes,
        requireInternalToken,
      })
      if (!cragResult.transportError && cragResult.status !== 404 && cragResult.status !== 503) {
        return {
          ...cragResult,
          via: String(cragResult.via || 'go-worker').replace(/go-worker/g, 'crag-kernel'),
        }
      }
    }
    return runSlotOauth(exec, 'usage', { timeoutMs })
  }
  try {
    const response = await workerRequest(exec, { requestPath, timeoutMs, signal, requireInternalToken })
    const data = maxResponseBytes != null ? await readAll(response, maxResponseBytes) : await readAll(response)
    return {
      ok: response.statusCode >= 200 && response.statusCode < 300,
      status: response.statusCode || 0,
      body: parseJson(data),
      headers: mergeRateLimitHeaders(publicHeaders(response.headers)),
      via: 'go-worker',
    }
  } catch (error) {
    return {
      ok: false,
      status: 0,
      body: {
        error: { code: error.code || 'worker_unavailable', message: String(error.message || error).slice(0, 300) },
      },
      headers: {},
      via: 'go-worker',
      transportError: true,
    }
  }
}

export async function countTokensViaWorker(exec, { body, headers = {}, timeoutMs = 45000 } = {}) {
  if (isCrsMock()) {
    return { ok: true, status: 200, body: { input_tokens: 8 }, headers: {}, via: 'go-worker-mock' }
  }
  return runSlotOauth(exec, 'count-tokens', { body: rectifyAnthropicToolReferences(body), headers, timeoutMs })
}

/**
 * Route POST /v1/messages/count_tokens directly through the slot's Rust/CRAG
 * `kernel.sock` (`POST /internal/v1/messages/count_tokens`), forwarding official
 * upstream response headers and error envelopes cleanly across OAuth, Setup
 * Token, and API Key slots.
 */
export async function countTokensViaKernel(
  exec,
  { body, headers = {}, callerCwd = null, timeoutMs = 45000, signal } = {},
) {
  if (isCrsMock()) {
    return { ok: true, status: 200, body: { input_tokens: 8 }, headers: {}, via: 'rust-kernel-mock' }
  }
  const base = workerPaths(exec)
  const kernelSocket =
    exec?.vm?.runtime?.kernel_socket || (base.runDir ? path.join(base.runDir, 'kernel.sock') : base.socketPath)
  const kernelExec = {
    ...exec,
    vm: {
      ...(exec?.vm || {}),
      runtime: {
        ...(exec?.vm?.runtime || {}),
        worker_socket: kernelSocket,
        worker_token_file: base.tokenPath,
        worker_run_dir: base.runDir,
      },
    },
  }
  const outboundBody = rectifyAnthropicToolReferences(
    rectifyCrag321Request(body, { strictPassthrough: true, countTokens: true }),
  )
  const validCallerCwd = validateCallerCwd(callerCwd)
  const requestBody = validCallerCwd ? { body: outboundBody, headers, caller_cwd: validCallerCwd } : outboundBody
  try {
    const response = await workerRequest(kernelExec, {
      method: 'POST',
      requestPath: '/internal/v1/messages/count_tokens',
      body: requestBody,
      headers,
      timeoutMs,
      signal,
      maxRequestBytes: MAX_BODY,
    })
    const data = await readAll(response)
    const parsed = parseJson(data, response.statusCode)
    const responseHeaders = mergeRateLimitHeaders(publicHeaders(response.headers))
    const ok = response.statusCode >= 200 && response.statusCode < 300 && parsed?.type !== 'error' && !parsed?.error
    return {
      ok,
      status: response.statusCode || 0,
      body: parsed,
      headers: responseHeaders,
      via: 'rust-kernel',
    }
  } catch (error) {
    if (signal?.aborted) return clientCancelledResult({ via: 'rust-kernel' })
    return {
      ok: false,
      status: error.status === 413 ? 413 : 0,
      body: {
        type: 'error',
        error: {
          type: error.status === 413 ? 'invalid_request_error' : 'worker_error',
          code: error.code || 'worker_transport_error',
          message: String(error.message || error).slice(0, 300),
        },
      },
      headers: {},
      via: 'rust-kernel',
      transportError: error.status !== 413,
    }
  }
}

export const EMPTY_CONTENT_VERDICT = 'native request completed without response content'

export function isRecoverableThinkingOnly(result) {
  const facts = result?.providerResult
  return (
    !!result &&
    !result.ok &&
    facts?.schema_version === 2 &&
    facts.http_status === 200 &&
    facts.provider_complete === true &&
    facts.usage_complete === true &&
    facts.stop_reason === 'max_tokens' &&
    facts.validation_error?.message === EMPTY_CONTENT_VERDICT &&
    /^msg_[A-Za-z0-9_-]+$/.test(facts.message_id || '') &&
    typeof facts.model === 'string' &&
    !!facts.usage
  )
}

/**
 * Provider facts for a recovered thinking-only reply. The kernel projected the
 * reply as an invalid 502 (`response_valid: false`, `delivery_error`); left as
 * is, the native-handoff completion contract still judges the recovered 200
 * incomplete, so an uncommitted hop is retried on the same account and a
 * committed one is turned back into a 502.
 */
function recoveredThinkingOnlyFacts(facts) {
  const { delivery_error: _deliveryError, validation_error: _validationError, ...rest } = facts
  return { ...rest, public_status: 200, response_valid: true }
}

/**
 * Records which SSE events actually reached `onEvent`, so a recovered
 * thinking-only reply can be closed cleanly after the hop already committed
 * (realtime delivery commits on the first thinking delta).
 */
function trackDownstreamEvents(onEvent) {
  const state = { messageStarted: false, terminal: false, open: new Set() }
  if (typeof onEvent !== 'function') return { onEvent, state }
  return {
    state,
    onEvent: (line) => {
      const text = typeof line === 'string' ? line : ''
      if (text.startsWith('data:') && !text.includes('"type":"content_block_delta"')) {
        try {
          const event = JSON.parse(text.slice(5))
          if (event?.type === 'message_start') state.messageStarted = true
          else if (event?.type === 'content_block_start' && Number.isInteger(event.index)) state.open.add(event.index)
          else if (event?.type === 'content_block_stop') state.open.delete(event.index)
          else if (['message_delta', 'message_stop'].includes(event?.type)) state.terminal = true
        } catch {}
      }
      return onEvent(line)
    },
  }
}

/**
 * CRAG 3.0.7 rejects a provider 200 whose only output is a thinking block that
 * consumed all of max_tokens (e.g. Claude Code's 64-token `<severity>` probe or
 * auto-mode classifier on an adaptive-thinking model) and projects it as 502.
 * The official API returns 200 with `stop_reason: max_tokens`; clients treat it
 * as "no answer" and move on, while a 502 makes every hop retry the same
 * billable request. Rebuild the 200 from the authenticated provider facts
 * (content left empty: the thinking block's signature is not forwarded by the
 * kernel).
 *
 * Realtime delivery commits the hop on the first thinking delta, so a
 * committed result is recovered too: with no downstream writer nothing was
 * sent; with one, `downstream` says what was sent and only the missing
 * block stops and terminal frames are appended.
 */
export function recoverThinkingOnlyMaxTokens(
  result,
  { onEvent, onCommit, downstream = null, strictPassthrough = false } = {},
) {
  if (strictPassthrough === true) return result
  const facts = result?.providerResult
  const writer = typeof onEvent === 'function'
  if (!isRecoverableThinkingOnly(result) || (result.committed && writer && (!downstream || downstream.terminal)))
    return result
  const usage = facts.usage
  const body = {
    id: facts.message_id,
    type: 'message',
    role: 'assistant',
    model: facts.model,
    content: [],
    stop_reason: 'max_tokens',
    stop_sequence: facts.stop_sequence ?? null,
    usage,
  }
  return (async () => {
    let committed = !!result.committed
    if (writer) {
      if (!committed) onCommit?.()
      const started = committed && downstream?.messageStarted === true
      committed = true
      const startUsage = { ...usage, output_tokens: 0 }
      const events = [
        ...(started
          ? []
          : [
              {
                type: 'message_start',
                message: { ...body, stop_reason: null, stop_sequence: null, usage: startUsage },
              },
            ]),
        ...(started
          ? [...downstream.open].sort((a, b) => a - b).map((index) => ({ type: 'content_block_stop', index }))
          : []),
        { type: 'message_delta', delta: { stop_reason: 'max_tokens', stop_sequence: body.stop_sequence }, usage },
        { type: 'message_stop' },
      ]
      for (const event of events) {
        await onEvent(`event: ${event.type}`)
        await onEvent(`data: ${JSON.stringify(event)}`)
        await onEvent('')
      }
    }
    return {
      ...result,
      ok: true,
      status: 200,
      body,
      usage,
      model: facts.model,
      providerResult: recoveredThinkingOnlyFacts(facts),
      stopReason: 'max_tokens',
      sawMessageStop: true,
      committed,
      terminalState: 'verified',
      recoveredEmptyContent: true,
    }
  })()
}

export async function callGoWorker(opts = {}) {
  const strictPassthrough = opts.strictPassthrough === true
  const result = restoreInferenceFailure(await callGoWorkerRaw(opts), opts.requestPath, { strictPassthrough })
  return strictPassthrough ? result : recoverThinkingOnlyMaxTokens(result, {})
}

export async function streamGoWorker(opts = {}) {
  const strictPassthrough = opts.strictPassthrough === true
  const tracked = trackDownstreamEvents(opts.onEvent)
  const result = restoreInferenceFailure(
    await streamGoWorkerRaw({ ...opts, onEvent: tracked.onEvent }),
    opts.requestPath,
    { strictPassthrough },
  )
  return strictPassthrough
    ? result
    : recoverThinkingOnlyMaxTokens(result, { ...opts, onEvent: opts.onEvent, downstream: tracked.state })
}
