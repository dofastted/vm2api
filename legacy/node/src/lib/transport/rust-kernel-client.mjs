/**
 * Rust kin-kernel hop client. Same envelope / Unix-socket contract as
 * go-worker-client; the socket is run/kernel.sock instead of worker.sock.
 */
import { randomUUID } from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import path from 'node:path'
import { StringDecoder } from 'node:string_decoder'
import {
  callGoWorker,
  callWorkerGet,
  callWorkerPost,
  credentialSummary,
  streamGoWorker,
  workerHealth,
  workerPaths,
} from './go-worker-client.mjs'
import { readWorkerCredentialFile } from '../oauth/oauth-credentials.mjs'
import { cragV2KernelActive } from '../protocol/crag-print-prompt.mjs'
import { checkCragLicense, cragLicenseDeniedResult } from '../vm/crag-license.mjs'
import { resolveKernelDataplane } from '../vm/slot-engine.mjs'
import { isCodexVm } from '../vm/vm-kind.mjs'

function licenseCheck(opts, liveCrag = cragV2KernelActive({ health: opts.exec?.workerStatus })) {
  const root = opts.exec?.projectRoot || (opts.exec?.homeDir ? path.resolve(opts.exec.homeDir, '../../..') : '')
  // A live CRAG process remains licensed per slot even if the saved selection is stale.
  const vm = liveCrag ? { ...opts.exec?.vm, dataplane: 'crag', crag_kernel_version: 'v2' } : opts.exec?.vm
  const licensed = checkCragLicense(root, vm, opts.routing)
  return licensed.ok ? null : cragLicenseDeniedResult(licensed)
}

export async function checkRustInferenceAdmission(opts) {
  const { vm, workerStatus: health } = opts.exec || {}
  const liveCrag = cragV2KernelActive({ health })
  if (liveCrag || resolveKernelDataplane(vm, opts.routing) === 'crag') {
    const rejection = await opts.admitCragInference?.({ vm, routing: opts.routing, health })
    if (rejection) return rejection
    return licenseCheck(opts, liveCrag)
  }
  return null
}

export function rustKernelPaths(exec = {}) {
  const base = workerPaths(exec)
  const runDir = base.runDir
  return {
    runDir,
    socketPath: exec.vm?.runtime?.kernel_socket || (runDir ? path.join(runDir, 'kernel.sock') : null),
    tokenPath: base.tokenPath,
    configPath: runDir ? path.join(runDir, 'kernel.json') : null,
  }
}

export function withRustKernelExec(exec) {
  const paths = rustKernelPaths(exec)
  return {
    ...exec,
    vm: {
      ...(exec?.vm || {}),
      runtime: {
        ...(exec?.vm?.runtime || {}),
        worker_socket: paths.socketPath,
        worker_token_file: paths.tokenPath,
        worker_run_dir: paths.runDir,
      },
    },
  }
}

function remapVia(result) {
  if (!result || typeof result !== 'object') return result
  return {
    ...result,
    via: String(result.via || 'go-worker').replace(/go-worker/g, 'rust-kernel'),
  }
}

async function sendRustInference(send, opts) {
  const { admitCragInference, ...sendOpts } = opts
  if (!admitCragInference) {
    const rejection = licenseCheck(opts)
    if (rejection) return rejection
  }
  return remapVia(
    await send({
      ...sendOpts,
      exec: withRustKernelExec(opts.exec),
      beforeInferencePost: admitCragInference ? () => checkRustInferenceAdmission(opts) : undefined,
    }),
  )
}

export function callRustKernel(opts = {}) {
  return sendRustInference(callGoWorker, opts)
}

export function streamRustKernel(opts = {}) {
  return sendRustInference(streamGoWorker, opts)
}

export async function postRustKernelTelemetryEvent(exec, event, options = {}) {
  return remapVia(await callWorkerPost(withRustKernelExec(exec), '/internal/v1/telemetry/events', event, options))
}

/**
 * Best-effort credential reload signal to a slot's CRAG kernel (`POST /internal/v1/credentials/sync`).
 * Never throws: CRAG retains its own `inotify`/mtime fallback watcher on read-only `credentials.json`.
 */
export async function notifyRustKernelCredentialsSync(
  exec,
  { timeoutMs = 2000, reason = 'panel_sync', checkSocketExists = true, signal, post = null } = {},
) {
  const paths = rustKernelPaths(exec)
  if (!post) {
    if (!paths.socketPath) return { ok: false, skipped: true, reason: 'socket_missing', via: 'rust-kernel' }
    if (checkSocketExists && !fs.existsSync(paths.socketPath)) {
      return { ok: false, skipped: true, reason: 'socket_missing', via: 'rust-kernel' }
    }
  }
  try {
    const send =
      typeof post === 'function'
        ? post
        : (targetExec, requestPath, body, opts) =>
            callWorkerPost(withRustKernelExec(targetExec), requestPath, body, opts)
    const result = await send(
      exec,
      '/internal/v1/credentials/sync',
      { reason },
      { timeoutMs, signal, requireInternalToken: true },
    )
    return {
      ok: result?.ok === true,
      status: Number(result?.status) || 0,
      body: result?.body ?? null,
      via: 'rust-kernel',
    }
  } catch (error) {
    return {
      ok: false,
      status: 0,
      error: String(error?.message || error),
      via: 'rust-kernel',
    }
  }
}

/**
 * Non-blocking fire-and-forget wrapper invoked right after `syncCredentials` writes
 * updated read-only credentials to a slot. Swallows all failures gracefully.
 */
export function triggerRustKernelCredentialsSync(vm, slotDir, options = {}) {
  if (!vm || isCodexVm(vm)) return null
  if (!slotDir && !vm?.runtime?.kernel_socket && !vm?.runtime?.worker_run_dir) return null
  const exec = {
    vmId: vm.id,
    vm,
    homeDir: slotDir ? path.join(slotDir, 'cli-home') : '',
  }
  if (typeof options.notify !== 'function' && typeof options.post !== 'function') {
    const { socketPath } = rustKernelPaths(exec)
    if (!socketPath || !fs.existsSync(socketPath)) return null
  }
  const run = typeof options.notify === 'function' ? options.notify : notifyRustKernelCredentialsSync
  return Promise.resolve()
    .then(() => run(exec, options))
    .catch(() => ({ ok: false, swallowed: true, via: 'rust-kernel' }))
}

/**
 * Capability-gated slot/session reset signal (`POST /internal/v1/slot/reset`).
 * Sent only when the target CRAG v2 kernel advertises `slot_machine_profile_v1`
 * (or when a test provides an explicit `post` transport / `checkCapability: false`).
 */
export async function notifyRustKernelSlotReset(
  exec,
  {
    sessionId = null,
    wipeDisk = true,
    timeoutMs = 3000,
    checkCapability = true,
    health = null,
    checkSocketExists = true,
    signal,
    post = null,
  } = {},
) {
  const paths = rustKernelPaths(exec)
  if (!post) {
    if (!paths.socketPath) return { ok: false, skipped: true, reason: 'socket_missing', via: 'rust-kernel' }
    if (checkSocketExists && !fs.existsSync(paths.socketPath)) {
      return { ok: false, skipped: true, reason: 'socket_missing', via: 'rust-kernel' }
    }
  }
  try {
    if (checkCapability && !post) {
      const liveHealth = health || (await rustKernelHealth(exec, { timeoutMs: Math.min(timeoutMs, 1500), signal }))
      const caps = liveHealth?.capabilities
      const hasSlotResetCap =
        liveHealth?.crag_slot_reset_v1 === true || (Array.isArray(caps) && caps.includes('slot_machine_profile_v1'))
      if (!hasSlotResetCap) {
        return { ok: false, skipped: true, reason: 'capability_missing', via: 'rust-kernel' }
      }
    }
    const send =
      typeof post === 'function'
        ? post
        : (targetExec, requestPath, body, opts) =>
            callWorkerPost(withRustKernelExec(targetExec), requestPath, body, opts)
    const cleanSession = typeof sessionId === 'string' && sessionId.trim() ? sessionId.trim() : null
    const payload = {
      ...(cleanSession ? { session_id: cleanSession } : {}),
      wipe_disk: wipeDisk !== false,
    }
    const result = await send(exec, '/internal/v1/slot/reset', payload, {
      timeoutMs,
      signal,
      requireInternalToken: true,
    })
    return {
      ok: result?.ok === true,
      status: Number(result?.status) || 0,
      body: result?.body ?? null,
      via: 'rust-kernel',
    }
  } catch (error) {
    return {
      ok: false,
      status: 0,
      error: String(error?.message || error),
      via: 'rust-kernel',
    }
  }
}

export function triggerRustKernelSlotReset(vm, slotDir, options = {}) {
  if (!vm || isCodexVm(vm)) return null
  if (!slotDir && !vm?.runtime?.kernel_socket && !vm?.runtime?.worker_run_dir) return null
  const exec = {
    vmId: vm.id,
    vm,
    homeDir: slotDir ? path.join(slotDir, 'cli-home') : '',
  }
  if (typeof options.notify !== 'function' && typeof options.post !== 'function') {
    const { socketPath } = rustKernelPaths(exec)
    if (!socketPath || !fs.existsSync(socketPath)) return null
  }
  const run = typeof options.notify === 'function' ? options.notify : notifyRustKernelSlotReset
  return Promise.resolve()
    .then(() => run(exec, options))
    .catch(() => ({ ok: false, swallowed: true, via: 'rust-kernel' }))
}

export async function cancelRustKernelRequest(
  exec,
  { requestId = '', sessionId = '', timeoutMs = 3000, post = null } = {},
) {
  const reqId = String(requestId || '').trim()
  const sid = String(sessionId || '').trim()
  if (!reqId && !sid) return { ok: false, skipped: true, reason: 'missing_id', via: 'rust-kernel' }
  const payload = {
    ...(reqId ? { request_id: reqId } : {}),
    ...(sid ? { session_id: sid } : {}),
  }
  try {
    const send =
      typeof post === 'function'
        ? post
        : (targetExec, requestPath, body, opts) =>
            callWorkerPost(withRustKernelExec(targetExec), requestPath, body, opts)
    const result = await send(exec, '/internal/v1/cancel', payload, { timeoutMs, requireInternalToken: true })
    return {
      ok: result?.ok === true,
      status: Number(result?.status) || 0,
      body: result?.body ?? null,
      via: 'rust-kernel',
    }
  } catch (error) {
    return {
      ok: false,
      status: 0,
      error: String(error?.message || error),
      via: 'rust-kernel',
    }
  }
}

function readInternalToken(tokenPath) {
  if (!tokenPath) return ''
  try {
    return fs.readFileSync(tokenPath, 'utf8').trim()
  } catch {
    return ''
  }
}

function parseJsonSafe(raw) {
  try {
    return JSON.parse(raw)
  } catch {
    return null
  }
}

/**
 * Extract terminal billing/usage metadata from a CRAG native agent stream's
 * final `result` event (supports both top-level `usage` and per-model `modelUsage`).
 */
export function extractAgentSessionTerminalUsage(event, fallbackModel = null) {
  if (!event || typeof event !== 'object') return null
  const rawUsage = event.usage && typeof event.usage === 'object' ? event.usage : null
  const modelUsage = event.modelUsage && typeof event.modelUsage === 'object' ? event.modelUsage : null
  let inputTokens = Number(rawUsage?.input_tokens ?? rawUsage?.inputTokens ?? 0) || 0
  let outputTokens = Number(rawUsage?.output_tokens ?? rawUsage?.outputTokens ?? 0) || 0
  let cacheRead = Number(rawUsage?.cache_read_input_tokens ?? rawUsage?.cacheReadInputTokens ?? 0) || 0
  let cacheCreate = Number(rawUsage?.cache_creation_input_tokens ?? rawUsage?.cacheCreationInputTokens ?? 0) || 0
  let summedModelCost = 0
  let hasModelCost = false
  let modelFromUsage = null

  if (modelUsage) {
    const entries = Object.entries(modelUsage)
    if (entries.length) {
      modelFromUsage = entries[0][0]
      const missingTopTokens = inputTokens === 0 && outputTokens === 0 && cacheRead === 0 && cacheCreate === 0
      for (const [, row] of entries) {
        if (!row || typeof row !== 'object') continue
        if (missingTopTokens) {
          inputTokens += Number(row.inputTokens ?? row.input_tokens ?? 0) || 0
          outputTokens += Number(row.outputTokens ?? row.output_tokens ?? 0) || 0
          cacheRead += Number(row.cacheReadInputTokens ?? row.cache_read_input_tokens ?? 0) || 0
          cacheCreate += Number(row.cacheCreationInputTokens ?? row.cache_creation_input_tokens ?? 0) || 0
        }
        const c = Number(row.costUSD ?? row.cost_usd)
        if (Number.isFinite(c) && c >= 0) {
          summedModelCost += c
          hasModelCost = true
        }
      }
    }
  }

  const usage =
    rawUsage || modelUsage
      ? {
          input_tokens: inputTokens,
          output_tokens: outputTokens,
          cache_read_input_tokens: cacheRead,
          cache_creation_input_tokens: cacheCreate,
        }
      : null

  const explicitCost = Number(event.total_cost_usd ?? event.cost_usd)
  const officialCost =
    Number.isFinite(explicitCost) && explicitCost >= 0 ? explicitCost : hasModelCost ? summedModelCost : null
  const model =
    (typeof event.model === 'string' && event.model.trim()) ||
    (typeof modelFromUsage === 'string' && modelFromUsage.trim()) ||
    (typeof fallbackModel === 'string' && fallbackModel.trim()) ||
    null
  const isError = event.is_error === true || String(event.subtype || '').startsWith('error')
  return {
    usage,
    model,
    officialCost,
    isError,
    sessionId: typeof event.session_id === 'string' && event.session_id.trim() ? event.session_id.trim() : null,
    subtype: typeof event.subtype === 'string' ? event.subtype : null,
  }
}

// Only protocol session fields are mapped; tool arguments and assistant text are caller data.
function publicAgentSessionResponse(value, publicSessionId) {
  if (!publicSessionId || !value || typeof value !== 'object' || Array.isArray(value)) return value
  const mapEvent = (event) =>
    event && typeof event === 'object' && typeof event.session_id === 'string'
      ? { ...event, session_id: publicSessionId }
      : event
  const out = { ...mapEvent(value) }
  if (value.result?.type === 'result') out.result = mapEvent(value.result)
  if (Array.isArray(value.events)) out.events = value.events.map(mapEvent)
  return out
}

function isAgentSessionResult(event) {
  return (
    event?.type === 'result' &&
    (event.subtype === 'success' || event.is_error === true || String(event.subtype || '').startsWith('error'))
  )
}

const AGENT_SESSION_MAX_RESPONSE_BYTES = 64 * 1024 * 1024

/**
 * Proxy `POST /internal/v1/agent/sessions` to a slot's CRAG kernel over its authenticated
 * Unix socket with framed streaming, `AbortSignal` -> `/internal/v1/cancel`
 * propagation, and terminal `result` event usage extraction.
 */
export async function dispatchRustAgentSession(opts = {}) {
  const {
    exec,
    body = {},
    routing,
    signal,
    requestId = randomUUID(),
    sessionId: explicitSessionId = '',
    publicSessionId = '',
    tenantId = '',
    acceptHeader = '',
    timeoutMs = 600_000,
    maxRequestBytes = 0,
    admitCragInference,
    onHeaders,
    onChunk,
    onResultEvent,
    cancelRequest = cancelRustKernelRequest,
    checkAdmission = checkRustInferenceAdmission,
  } = opts

  const sessionId = String(explicitSessionId || body?.session_id || '').trim() || randomUUID()

  if (signal?.aborted) {
    return { ok: false, cancelled: true, status: 499, sessionId, requestId, terminalUsage: null, via: 'rust-kernel' }
  }

  const rejection = await checkAdmission({ exec, routing, admitCragInference })
  if (rejection) return { ...remapVia(rejection), sessionId, requestId }

  const paths = rustKernelPaths(exec)
  if (!paths.socketPath) {
    return {
      ok: false,
      status: 503,
      sessionId,
      requestId,
      via: 'rust-kernel',
      body: {
        type: 'error',
        error: { type: 'api_error', code: 'kernel_socket_missing', message: 'slot kernel socket is not configured' },
      },
    }
  }
  const internalToken = readInternalToken(paths.tokenPath)
  if (!internalToken) {
    return {
      ok: false,
      status: 503,
      sessionId,
      requestId,
      via: 'rust-kernel',
      body: {
        type: 'error',
        error: { type: 'api_error', code: 'kernel_token_missing', message: 'slot kernel internal token is missing' },
      },
    }
  }

  const { body: _nestedBody, ...safeBody } = body && typeof body === 'object' ? body : {}
  const outboundBody = {
    ...safeBody,
    session_id: sessionId,
    request_id: requestId,
  }
  const payload = Buffer.from(JSON.stringify(outboundBody), 'utf8')
  if (maxRequestBytes > 0 && payload.length > maxRequestBytes) {
    return {
      ok: false,
      status: 413,
      sessionId,
      requestId,
      via: 'rust-kernel',
      body: {
        type: 'error',
        error: {
          type: 'invalid_request_error',
          code: 'body_too_large',
          message: `Request body exceeds ${maxRequestBytes} bytes`,
        },
      },
    }
  }

  const stream = outboundBody.stream !== false
  const headers = {
    'content-type': 'application/json',
    'content-length': String(payload.length),
    'x-kin-internal-token': internalToken,
    'x-internal-token': internalToken,
    'x-claude-code-session-id': sessionId,
  }
  if (tenantId) headers['x-tenant-id'] = String(tenantId)
  if (acceptHeader) headers.accept = String(acceptHeader)

  return new Promise((resolve) => {
    let settled = false
    let upstreamReq = null
    let timer = null
    let cancelSent = false
    let observedModel =
      typeof outboundBody.model === 'string' && outboundBody.model.trim() ? outboundBody.model.trim() : null
    let terminalUsage = null

    const clearTimer = () => {
      if (timer) {
        clearTimeout(timer)
        timer = null
      }
    }

    // timeoutMs bounds the wait for the response headers and, once streaming, the silence between
    // chunks. A stream that keeps delivering data is never cut by total duration (same convention
    // as KIN_UPSTREAM_TIMEOUT on the Codex path); a stalled one is cancelled so it cannot hold a slot.
    const armTimer = () => {
      if (settled || !(Number.isFinite(timeoutMs) && timeoutMs > 0)) return
      clearTimer()
      timer = setTimeout(() => {
        triggerUpstreamCancel()
        try {
          upstreamReq.destroy(
            Object.assign(new Error(`agent session timeout after ${timeoutMs}ms`), { code: 'worker_timeout' }),
          )
        } catch {}
        finish({
          ok: false,
          status: 504,
          sessionId,
          requestId,
          terminalUsage,
          via: 'rust-kernel',
          body: {
            type: 'error',
            error: { type: 'api_error', code: 'worker_timeout', message: `agent session timeout after ${timeoutMs}ms` },
          },
        })
      }, timeoutMs)
      timer.unref?.()
    }

    const triggerUpstreamCancel = () => {
      if (cancelSent) return
      cancelSent = true
      void Promise.resolve()
        .then(() => cancelRequest(exec, { requestId, sessionId }))
        .catch(() => {})
    }

    const onAbort = () => {
      triggerUpstreamCancel()
      if (upstreamReq && !upstreamReq.destroyed) {
        try {
          upstreamReq.destroy(Object.assign(new Error('client_aborted'), { code: 'ABORT_ERR' }))
        } catch {}
      }
      finish({
        ok: false,
        cancelled: true,
        status: 499,
        sessionId,
        requestId,
        terminalUsage,
        via: 'rust-kernel',
      })
    }

    const finish = (result) => {
      if (settled) return
      settled = true
      clearTimer()
      if (signal) signal.removeEventListener('abort', onAbort)
      resolve(result)
    }

    if (signal) {
      if (signal.aborted) {
        onAbort()
        return
      }
      signal.addEventListener('abort', onAbort, { once: true })
    }

    const recordResult = (frame) => {
      const frameModel = frame?.model || frame?.message?.model
      if (typeof frameModel === 'string' && frameModel.trim()) observedModel = frameModel.trim()
      if (isAgentSessionResult(frame) && !terminalUsage) {
        // Capture before forwarding so cancellation after the final event cannot erase usage.
        terminalUsage = extractAgentSessionTerminalUsage(frame, observedModel)
        onResultEvent?.(terminalUsage)
      }
    }

    const failure = (code, message, status = 502) => ({
      ok: false,
      status,
      sessionId,
      requestId,
      terminalUsage,
      via: 'rust-kernel',
      body: { type: 'error', error: { type: 'api_error', code, message } },
    })

    const incomplete = () => failure('agent_session_incomplete', 'Agent session ended without a terminal result')

    upstreamReq = http.request(
      {
        socketPath: paths.socketPath,
        path: '/internal/v1/agent/sessions',
        method: 'POST',
        headers,
      },
      (res) => {
        const status = res.statusCode || 0
        const resSessionId = String(res.headers?.['x-claude-code-session-id'] || '').trim() || sessionId
        if (!stream || status < 200 || status >= 300) {
          const chunks = []
          let bytes = 0
          res.on('data', (chunk) => {
            if (settled) return
            armTimer()
            const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk)
            bytes += buf.length
            if (bytes > AGENT_SESSION_MAX_RESPONSE_BYTES) {
              finish(failure('agent_session_response_too_large', 'Agent session response exceeds size limit'))
              triggerUpstreamCancel()
              upstreamReq.destroy()
              return
            }
            chunks.push(buf)
          })
          res.on('end', () => {
            if (settled) return
            const text = Buffer.concat(chunks).toString('utf8')
            const parsed = parseJsonSafe(text)
            if (status >= 200 && status < 300) {
              const rawResult = isAgentSessionResult(parsed)
                ? parsed
                : isAgentSessionResult(parsed?.result)
                  ? parsed.result
                  : Array.isArray(parsed?.events)
                    ? [...parsed.events].reverse().find(isAgentSessionResult)
                    : null
              if (!rawResult) return finish(incomplete())
              recordResult(rawResult)
              return finish({
                ok: true,
                status,
                headers: res.headers,
                body: publicAgentSessionResponse(parsed, publicSessionId),
                sessionId,
                requestId,
                terminalUsage,
                via: 'rust-kernel',
              })
            }
            return finish({
              ...failure('invalid_kernel_response', text.slice(0, 300), status || 502),
              headers: res.headers,
              ...(parsed ? { body: publicAgentSessionResponse(parsed, publicSessionId) } : {}),
            })
          })
          res.on('error', (error) => {
            if (signal?.aborted) return onAbort()
            finish({
              ok: false,
              status: 502,
              sessionId: resSessionId,
              requestId,
              terminalUsage: null,
              via: 'rust-kernel',
              body: {
                type: 'error',
                error: {
                  type: 'api_error',
                  code: error?.code || 'agent_session_stream_error',
                  message: String(error?.message || error).slice(0, 300),
                },
              },
            })
          })
          res.once('close', () => {
            if (settled || res.complete) return
            if (signal?.aborted) return onAbort()
            finish(incomplete())
          })
          return
        }

        // The timer stays armed after the headers; every received chunk re-arms it (see armTimer).
        onHeaders?.(status, res.headers, publicSessionId || resSessionId)
        const decoder = new StringDecoder('utf8')
        const isSse = String(res.headers['content-type'] || '')
          .toLowerCase()
          .includes('text/event-stream')
        let lineBuf = ''
        let sseLines = []
        let frameBytes = 0
        const failFrame = (code, message) => {
          finish(failure(code, message))
          triggerUpstreamCancel()
          upstreamReq.destroy()
        }
        const emitJson = (raw, encode) => {
          const frame = parseJsonSafe(raw)
          if (!frame || typeof frame !== 'object' || Array.isArray(frame)) {
            failFrame('agent_session_invalid_frame', 'Agent session returned an invalid JSON frame')
            return
          }
          recordResult(frame)
          if (!settled) onChunk?.(Buffer.from(encode(publicAgentSessionResponse(frame, publicSessionId))))
        }
        const flushSse = () => {
          const lines = sseLines
          sseLines = []
          frameBytes = 0
          const data = lines.filter((line) => line.startsWith('data:')).map((line) => line.slice(5).replace(/^ /, ''))
          const raw = data.join('\n')
          if (raw.trim() === '[DONE]' && !terminalUsage) {
            failFrame('agent_session_incomplete', 'Agent session ended without a terminal result')
            return
          }
          if (!data.length || raw.trim() === '[DONE]') {
            if (lines.length) onChunk?.(Buffer.from(lines.join('\n') + '\n\n'))
            return
          }
          emitJson(raw, (frame) => {
            const metadata = lines.filter((line) => !line.startsWith('data:'))
            return [...metadata, `data: ${JSON.stringify(frame)}`].join('\n') + '\n\n'
          })
        }
        const consume = (text, end = false) => {
          lineBuf += text
          if (Buffer.byteLength(lineBuf) + frameBytes > AGENT_SESSION_MAX_RESPONSE_BYTES) {
            failFrame('agent_session_response_too_large', 'Agent session frame exceeds size limit')
            return
          }
          let nl = lineBuf.indexOf('\n')
          while (nl !== -1 && !settled) {
            const line = lineBuf.slice(0, nl).replace(/\r$/, '')
            lineBuf = lineBuf.slice(nl + 1)
            if (isSse) {
              if (!line) flushSse()
              else {
                sseLines.push(line)
                frameBytes += Buffer.byteLength(line) + 1
              }
            } else if (line.trim()) emitJson(line, (frame) => JSON.stringify(frame) + '\n')
            nl = lineBuf.indexOf('\n')
          }
          if (end && !settled) {
            if (isSse) {
              // SSE dispatches only at a blank line. EOF must not complete a truncated result.
              sseLines = []
              frameBytes = 0
            } else if (lineBuf.trim()) emitJson(lineBuf, (frame) => JSON.stringify(frame) + '\n')
            lineBuf = ''
          }
        }
        res.on('data', (chunk) => {
          if (settled) return
          armTimer()
          consume(decoder.write(chunk))
        })
        res.on('end', () => {
          if (settled) return
          consume(decoder.end(), true)
          if (settled) return
          if (!terminalUsage) return finish(incomplete())
          finish({ ok: true, status, headers: res.headers, sessionId, requestId, terminalUsage, via: 'rust-kernel' })
        })
        res.on('error', (error) => {
          if (signal?.aborted) return onAbort()
          finish({
            ok: false,
            status: 502,
            sessionId: resSessionId,
            requestId,
            terminalUsage,
            via: 'rust-kernel',
            body: {
              type: 'error',
              error: {
                type: 'api_error',
                code: error?.code || 'agent_session_stream_error',
                message: String(error?.message || error).slice(0, 300),
              },
            },
          })
        })
        res.once('close', () => {
          if (settled || res.complete) return
          if (signal?.aborted) return onAbort()
          finish(incomplete())
        })
      },
    )

    armTimer()

    upstreamReq.once('error', (error) => {
      if (signal?.aborted) return onAbort()
      finish({
        ok: false,
        status: 502,
        sessionId,
        requestId,
        terminalUsage,
        via: 'rust-kernel',
        body: {
          type: 'error',
          error: {
            type: 'api_error',
            code: error?.code || 'worker_transport_error',
            message: String(error?.message || error).slice(0, 300),
          },
        },
      })
    })
    upstreamReq.end(payload)
  })
}

export function supportsCragTelemetryApply(health) {
  return health?.ok === true && health.crag_telemetry_apply_v1 === true && cragV2KernelActive({ health })
}

export function supportsCragTelemetryUpload(health) {
  return supportsCragTelemetryApply(health) && health.crag_telemetry_upload_v1 === true
}

export function supportsCragTelemetryLog(health) {
  return supportsCragTelemetryApply(health) && health.crag_telemetry_log_v1 === true
}

export function supportsCragTelemetryAudit(health) {
  return supportsCragTelemetryUpload(health) && health.crag_telemetry_audit_v1 === true
}

export async function readCragTelemetryAudit(exec, timeoutMs = 2500) {
  const result = await callWorkerPost(
    withRustKernelExec(exec),
    '/internal/v1/telemetry/audit',
    {},
    {
      timeoutMs,
      requireInternalToken: true,
    },
  )
  if (!result.ok || !Array.isArray(result.body?.rows)) throw new Error('telemetry_audit_unavailable')
  return result.body.rows.map((row) => JSON.stringify(row)).join('\n')
}

function sanitizeTelemetryIso(value) {
  return typeof value === 'string' && Number.isFinite(Date.parse(value)) ? value : null
}

function sanitizeTelemetryError(value) {
  return typeof value === 'string' && /^[a-z][a-z0-9_]{0,63}$/.test(value) ? value : null
}

function sanitizeTelemetryCount(value) {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0 ? value : null
}

function sanitizeTelemetrySource(value) {
  return typeof value === 'string' && /^[a-z][a-z0-9_-]{0,31}$/.test(value) ? value : null
}

export function sanitizeCragTelemetryStatus(raw) {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null
  if (typeof raw.enabled !== 'boolean' || typeof raw.upload_confirmed !== 'boolean') return null
  return {
    enabled: raw.enabled,
    opted_out: raw.opted_out === true,
    upload_confirmed: raw.upload_confirmed,
    last_upload_at: sanitizeTelemetryIso(raw.last_upload_at),
    last_attempt_at: sanitizeTelemetryIso(raw.last_attempt_at),
    last_error: sanitizeTelemetryError(raw.last_error),
    audit_write_error: sanitizeTelemetryError(raw.audit_write_error),
    pending_events: sanitizeTelemetryCount(raw.pending_events) ?? 0,
    sent_events_total: sanitizeTelemetryCount(raw.sent_events_total) ?? 0,
    failed_batches_total: sanitizeTelemetryCount(raw.failed_batches_total) ?? 0,
  }
}

export function sanitizeCragTelemetryLogEntries(rawEntries) {
  if (!Array.isArray(rawEntries)) return []
  return rawEntries.slice(-40).flatMap((record) => {
    if (!record || typeof record !== 'object' || Array.isArray(record)) return []
    const at = sanitizeTelemetryIso(record.at)
    if (!at || typeof record.ok !== 'boolean') return []
    const events = sanitizeTelemetryCount(record.events)
    if (events === null) return []
    const error = sanitizeTelemetryError(record.error)
    const source = sanitizeTelemetrySource(record.source)
    return [
      JSON.stringify({
        at,
        ok: record.ok,
        events,
        error,
        ...(source ? { source } : {}),
      }),
    ]
  })
}

export async function fetchCragTelemetryLog(exec, timeoutMs = 4000) {
  const { status, body, transportError } = await callWorkerGet(withRustKernelExec(exec), '/internal/v1/telemetry/log', {
    timeoutMs,
    requireInternalToken: true,
    maxResponseBytes: 65536,
  })
  if (status === 404 || status === 405 || transportError === true || status === 0) {
    return {
      ok: false,
      unsupported: true,
      status,
      ...(transportError ? { transportError: true } : {}),
    }
  }
  if (status !== 200 || !body || typeof body !== 'object' || Array.isArray(body) || body.ok !== true) {
    return {
      ok: false,
      unsupported: false,
      status,
      error: sanitizeTelemetryError(body?.error?.code || body?.error?.type) || 'telemetry_log_unavailable',
    }
  }
  const entries = sanitizeCragTelemetryLogEntries(body.entries)
  const telemetryStatus = sanitizeCragTelemetryStatus(body.status)
  return {
    ok: true,
    entries,
    status: telemetryStatus,
  }
}

const CRAG_TELEMETRY_ERRORS = {
  telemetry_policy_not_published: 'CRAG 未读到已发布的槽内设置',
  telemetry_native_settings_blocked: 'Claude Code 槽内设置或 OS 特征阻止开启遥测',
  telemetry_restart_required: '槽内设置已发布；需排空并重启 CRAG 内核',
  telemetry_audit_unavailable: 'CRAG 无法清理遥测上传回执',
}

function cleanUpstreamTelemetryField(value, maxLen) {
  if (typeof value !== 'string') return ''
  return value.replace(/\s+/g, ' ').trim().slice(0, maxLen)
}

function formatTelemetryErrorMessage(summary, reason, upstreamMessage) {
  let detail = ''
  if (reason && upstreamMessage) {
    detail = upstreamMessage.includes(reason) ? upstreamMessage : `${reason}: ${upstreamMessage}`
  } else {
    detail = reason || upstreamMessage
  }
  return detail ? `${summary} (${detail})` : summary
}

const CRAG_TELEMETRY_SCOPES = new Set(['native_claude_launch', 'headless_bridge'])

export async function verifyCragTelemetryPolicy(exec, enabled, timeoutMs, auditRetentionDays) {
  const { status, body } = await callWorkerPost(
    withRustKernelExec(exec),
    '/internal/v1/telemetry/apply',
    { enabled, ...(auditRetentionDays === undefined ? {} : { audit_retention_days: auditRetentionDays }) },
    { timeoutMs, requireInternalToken: true },
  )
  if (
    status === 200 &&
    body?.ok === true &&
    body.applied === true &&
    body.enabled === enabled &&
    (auditRetentionDays === undefined || body.audit_retention_days === auditRetentionDays) &&
    CRAG_TELEMETRY_SCOPES.has(body.scope) &&
    typeof body.upload_confirmed === 'boolean'
  ) {
    const uploadConfirmed = enabled ? body.upload_confirmed === true : false
    const lastUploadAt = sanitizeTelemetryIso(body.last_upload_at)
    const lastError = enabled ? sanitizeTelemetryError(body.last_error) : null
    const auditWriteError = sanitizeTelemetryError(body.audit_write_error)
    return {
      ok: true,
      applied: true,
      action: 'applied',
      enabled,
      scope: body.scope,
      upload_confirmed: uploadConfirmed,
      ...(auditRetentionDays === undefined ? {} : { audit_retention_days: auditRetentionDays }),
      ...(lastUploadAt ? { last_upload_at: lastUploadAt } : {}),
      ...(lastError ? { last_error: lastError } : {}),
      ...(auditWriteError ? { audit_write_error: auditWriteError } : {}),
    }
  }
  const code = body?.error?.type
  const reason = cleanUpstreamTelemetryField(body?.error?.reason, 120)
  const upstreamMessage = cleanUpstreamTelemetryField(body?.error?.message, 300)
  const upstreamMeta = {
    ...(reason ? { reason } : {}),
    ...(upstreamMessage ? { upstream_message: upstreamMessage } : {}),
  }
  if (status === 409 && Object.hasOwn(CRAG_TELEMETRY_ERRORS, code)) {
    return {
      ok: false,
      code,
      error: formatTelemetryErrorMessage(CRAG_TELEMETRY_ERRORS[code], reason, upstreamMessage),
      ...upstreamMeta,
    }
  }
  if (status === 409 && typeof code === 'string' && /^telemetry_[a-z0-9_]{1,64}$/.test(code)) {
    return {
      ok: false,
      code,
      error: formatTelemetryErrorMessage('CRAG 拒绝应用遥测策略', reason, upstreamMessage),
      ...upstreamMeta,
    }
  }
  return {
    ok: false,
    code: 'telemetry_observation_unavailable',
    error: formatTelemetryErrorMessage('CRAG 未确认原生遥测启动策略', reason, upstreamMessage),
    ...upstreamMeta,
  }
}

export function withCragCredential(exec, health) {
  if (!health || health.credential) return health
  const native = health.runtime_variant === 'crag-v2' || (health.dataplane === 'crag' && health.kernel_version === 'v2')
  if (!native) return health
  const file = readWorkerCredentialFile(exec?.homeDir)
  if (!file) return health
  return { ...health, credential: credentialSummary(file) }
}

export async function rustKernelHealth(exec, opts = {}) {
  const health = await workerHealth(withRustKernelExec(exec), opts)
  const reported = health?.source
    ? { ...health, source: String(health.source).replace(/go-worker/g, 'rust-kernel') }
    : health
  return withCragCredential(exec, reported)
}

export function supportsGatewayPolicy(health) {
  return health?.gateway_policy_v1 === true && cragV2KernelActive({ health })
}

export function gatewayPolicyReady(health) {
  return (
    supportsGatewayPolicy(health) &&
    health.ok === true &&
    (health.status == null || health.status === 200) &&
    health.healthy !== false &&
    health.ready !== false &&
    health.recovering !== true
  )
}

export function rustKernelProcessUp(health) {
  if (!health) return false
  if (health.ok) return true
  if (Number(health.status) === 200) return true
  if (health.engine === 'rust' || health.worker_version) return true
  return false
}

export function rustKernelCliReady(health) {
  if (health?.ready === false || health?.license_valid === false) return false
  if (health?.ready_slots == null) return true
  const n = Number(health.ready_slots)
  return Number.isFinite(n) && n > 0
}

/**
 * Process is up and CLI is alive; idle slots=0 means busy, not dead.
 * A kernel restarting its own CLI (`recovering`) is busy too: the control
 * plane waits instead of restarting the container under it. A kernel that
 * spent its own restarts (`healthy:false`) is never busy.
 */
export function rustKernelBusy(health) {
  if (!rustKernelProcessUp(health)) return false
  if (health?.healthy === false || health?.license_valid === false) return false
  if (health?.recovering === true) return true
  if (rustKernelCliReady(health)) return false
  if (cragV2KernelActive({ health })) {
    return (
      Number(health.active) > 0 || Number(health.waiting) > 0 || Number(health.queued) > 0 || health.pids?.length > 0
    )
  }
  const pid = finiteNumber(health?.cli_pid)
  return pid != null && pid > 0
}

export function rustKernelReachable(health) {
  return (
    rustKernelProcessUp(health) &&
    health?.healthy !== false &&
    health?.recovering !== true &&
    rustKernelCliReady(health)
  )
}

/** Only the container restart (L4) can help: the kernel is gone, gave up on CLI, or all slots are closed. */
export function rustKernelNeedsRestart(health) {
  if (!rustKernelProcessUp(health) || health?.healthy === false) return true
  if (health?.ready_slots === 0 && Number(health?.closed_slots) > 0) return true
  return false
}

/**
 * vmId -> reason, for kernels whose container restarts are spent (L5).
 * The watchdog writes it; scheduling and the hop path skip these VMs.
 */
export const kernelFaults = new Map()

function finiteNumber(value) {
  if (value == null || value === '') return null
  const n = Number(value)
  return Number.isFinite(n) ? n : null
}

const TELEMETRY_STATES = new Set(['disabled', 'idle', 'waiting_credentials', 'waiting_egress', 'uploading', 'error'])

export function toPublicTelemetryState(value) {
  if (!value || typeof value.enabled !== 'boolean' || !TELEMETRY_STATES.has(value.state)) return null
  const pending = finiteNumber(value.pending_events)
  if (!Number.isInteger(pending) || pending < 0) return null
  return {
    enabled: value.enabled,
    state: value.state,
    pending_events: pending,
    last_upload_at: sanitizeTelemetryIso(value.last_upload_at),
    last_error: sanitizeTelemetryError(value.last_error),
  }
}

/**
 * Panel-safe kernel health. Wrap / cli-hop `/internal/health` carries
 * `provider`, `ready_slots`, `cli_pid`; Go hop omits them.
 */
export function toPublicKernelHealth(health, engine) {
  const processUp =
    engine === 'rust'
      ? rustKernelProcessUp(health)
      : health?.ok === true ||
        Number(health?.status) === 200 ||
        health?.worker_version != null ||
        health?.version != null
  const reachable = engine === 'rust' ? rustKernelReachable(health) : processUp
  const cragTelemetry = cragV2KernelActive({ health }) ? sanitizeCragTelemetryStatus(health?.telemetry) : null
  return {
    reachable,
    process_up: processUp,
    status: health?.status ?? null,
    worker_version: health?.worker_version || health?.version || null,
    engine: health?.engine || engine,
    provider: health?.provider ?? null,
    ready_slots: finiteNumber(health?.ready_slots),
    closed_slots: finiteNumber(health?.closed_slots),
    cli_restarts: finiteNumber(health?.cli_restarts),
    recovering: health?.recovering === true,
    healthy: health?.healthy !== false,
    unhealthy_reason: health?.unhealthy_reason || null,
    cli_pid: finiteNumber(health?.cli_pid),
    vm_telemetry: health?.vm_telemetry === true,
    telemetry_ready: health?.telemetry_ready === true,
    telemetry: toPublicTelemetryState(health?.telemetry),
    ...(cragTelemetry ? { crag_telemetry: cragTelemetry } : {}),
    error_code: reachable ? null : health?.code || `${engine}_worker_unavailable`,
  }
}

export function isNeedsRefreshResult(result) {
  const status = Number(result?.status) || 0
  const code = String(result?.body?.error?.code || result?.error?.code || '')
  const message = String(result?.body?.error?.message || result?.error?.message || '')
  const hay = `${code} ${message}`
  if (code.startsWith('license_')) return false
  if (code === 'needs_refresh' || /needs_refresh/i.test(hay)) return true
  if (status === 401) return true
  if (
    /authentication_error|token has been revoked|token_revoked|invalidated oauth token|oauth_revoked|invalid_grant/i.test(
      hay,
    )
  )
    return true
  return false
}
