/**
 * Standalone Gemini host Unix-socket client (aligned with `scripts/gemini-host.py` do_POST).
 *
 * Host Unix socket contract:
 *   - Default socket: `process.env.KIN_GEMINI_HOST_SOCKET ?? '/run/vm2api-gemini/control.sock'`
 *   - HTTP POST `/<operation>` with JSON body & JSON response (<= GEMINI_HOST_MAX_RESPONSE_BYTES).
 *   - `usageProbe`: POST `/usage-probe`
 *     Request:  { id: string, proxy_url?: string, egress_options?: object, timeout_ms?: number }
 *     Response: { ok?: boolean, id?: string, source?: string, quota_groups?: array, groups?: array, ... }
 */

import http from 'node:http'
import path from 'node:path'
import { setTimeout as sleep } from 'node:timers/promises'

export const DEFAULT_GEMINI_HOST_SOCKET = '/run/vm2api-gemini/control.sock'
export const GEMINI_HOST_USAGE_PROBE_OP = 'usage-probe'
export const TRANSIENT_HOST_CONNECT_CODES = new Set(['ENOENT', 'ECONNREFUSED'])
export const DEFAULT_HOST_CONNECT_RETRY_DELAYS_MS = Object.freeze([150, 350, 700, 1000])

/**
 * Pre-connect retry schedule, overridable with `KIN_GEMINI_HOST_CONNECT_RETRY_MS`
 * (comma-separated delays in ms; `none` for no retry). Unset or malformed keeps the
 * default. Lets a gateway without a Gemini host -- a test, a Claude-only box --
 * fail a host call at once instead of after ~2s of retries.
 */
export function hostConnectRetryDelaysMs(env = process.env) {
  const raw = String(env.KIN_GEMINI_HOST_CONNECT_RETRY_MS ?? '').trim()
  if (!raw) return DEFAULT_HOST_CONNECT_RETRY_DELAYS_MS
  if (raw === 'none') return []
  const parts = raw.split(',').map((part) => part.trim())
  return parts.every((part) => /^\d+$/.test(part)) ? parts.map(Number) : DEFAULT_HOST_CONNECT_RETRY_DELAYS_MS
}

export const GEMINI_HOST_MAX_RESPONSE_BYTES = 8 * 1024 * 1024
const SOCKET_ERRORS = new Map([
  ['ENOENT', 'gemini_host_unavailable'],
  ['ECONNREFUSED', 'gemini_host_unavailable'],
  ['EACCES', 'gemini_host_denied'],
  ['EPERM', 'gemini_host_denied'],
  ['ABORT_ERR', 'gemini_inference_timeout'],
])

/**
 * Retry strictly pre-connect Unix socket errors (ENOENT/ECONNREFUSED, zero bytes sent)
 * across the 2-3s `vm2api-gemini.service` restart window while honoring abort/deadline signals.
 */
export async function withHostConnectRetry(
  attemptFn,
  { signal = null, deadline = null, retryDelaysMs = hostConnectRetryDelaysMs() } = {},
) {
  const delays = Array.isArray(retryDelaysMs) ? retryDelaysMs : hostConnectRetryDelaysMs()
  for (let attempt = 0; ; attempt += 1) {
    try {
      return await attemptFn()
    } catch (error) {
      const rawCode = error?.rawSocketCode ?? error?.code
      const canRetry =
        attempt < delays.length && TRANSIENT_HOST_CONNECT_CODES.has(rawCode) && !signal?.aborted && !deadline?.aborted
      if (!canRetry) throw error
      const delayMs = Math.max(0, Math.round(Number(delays[attempt]) || 0))
      const waitSignal = signal && deadline ? AbortSignal.any([signal, deadline]) : signal || deadline || undefined
      if (delayMs > 0) {
        try {
          await sleep(delayMs, undefined, waitSignal ? { signal: waitSignal } : undefined)
        } catch (sleepErr) {
          if (signal?.aborted) throw sleepErr
          if (deadline?.aborted) throw error
          throw sleepErr
        }
      }
    }
  }
}

function hostError(code, status = 503, extra = null) {
  const err = new Error(code)
  err.code = code
  err.status = status
  if (extra && typeof extra === 'object') Object.assign(err, extra)
  return err
}

function defaultTimeoutFor(operation) {
  if (operation === 'models') return 40_000
  if (operation === GEMINI_HOST_USAGE_PROBE_OP) return 25_000
  if (['create', 'redeem', 'terminal-start'].includes(operation)) return 60_000
  return 30_000
}

function resolveSocketPath(override) {
  return override || process.env.KIN_GEMINI_HOST_SOCKET || DEFAULT_GEMINI_HOST_SOCKET
}

function sanitizeCode(value) {
  return typeof value === 'string' && /^gemini_[a-z0-9_]{1,80}$/.test(value) ? value : null
}

/**
 * Invoke a single JSON operation on the Gemini host Unix socket.
 * @param {string} operation
 * @param {Record<string, unknown>} [payload]
 * @param {{ socketPath?: string, timeoutMs?: number, signal?: AbortSignal }} [options]
 */
const KNOWN_HOST_STAGES = new Set([
  'network_prepare',
  'relay_start',
  'proxy_probe',
  'egress_start',
  'sandbox_denied',
  'cli_launch',
  'cli_early_exit',
  'challenge_wait',
])

export function callGeminiHostOp(operation, payload = {}, options = {}) {
  const socketPath = resolveSocketPath(options.socketPath)
  if (!options.socketPath && (process.platform !== 'linux' || process.arch !== 'x64')) {
    return Promise.reject(hostError('gemini_host_unsupported_platform', 503))
  }
  if (!path.isAbsolute(socketPath || '')) {
    return Promise.reject(hostError('gemini_host_invalid_socket', 503))
  }
  const op = String(operation || '').replace(/^\/+/, '')
  if (!op) return Promise.reject(hostError('gemini_host_protocol_error', 502))
  const rawTimeout = Number(options.timeoutMs)
  const timeoutMs =
    Number.isFinite(rawTimeout) && rawTimeout > 0
      ? Math.max(1_000, Math.min(120_000, Math.round(rawTimeout)))
      : defaultTimeoutFor(op)
  const body = JSON.stringify(payload ?? {})
  const deadline = AbortSignal.timeout(timeoutMs)
  const reqSignal = options.signal ? AbortSignal.any([options.signal, deadline]) : deadline

  return withHostConnectRetry(
    () =>
      new Promise((resolve, reject) => {
        const request = http.request(
          {
            socketPath,
            method: 'POST',
            path: `/${op}`,
            headers: {
              'Content-Type': 'application/json',
              'Content-Length': Buffer.byteLength(body),
            },
            signal: reqSignal,
          },
          async (response) => {
            try {
              const chunks = []
              let total = 0
              for await (const chunk of response) {
                total += chunk.length
                if (total > GEMINI_HOST_MAX_RESPONSE_BYTES) throw hostError('gemini_host_protocol_error', 502)
                chunks.push(chunk)
              }
              const data = JSON.parse(Buffer.concat(chunks).toString('utf8'))
              if (response.statusCode !== 200) {
                const stage = typeof data?.stage === 'string' && KNOWN_HOST_STAGES.has(data.stage) ? data.stage : null
                const code = sanitizeCode(data?.code)
                if (code) {
                  throw hostError(code, response.statusCode, {
                    ...(stage ? { stage } : {}),
                    ...(typeof data?.message === 'string' ? { detail: data.message } : {}),
                  })
                }
                if (response.statusCode === 503 && stage) {
                  throw hostError(
                    op === 'authorize' ? 'gemini_authorization_unavailable' : 'gemini_egress_setup_failed',
                    503,
                    { stage },
                  )
                }
                if (response.statusCode === 401) throw hostError('gemini_oauth_required', 401)
                if (response.statusCode === 403) throw hostError('gemini_account_ineligible', 403)
                if (response.statusCode === 404) throw hostError('gemini_environment_not_found', 404)
                if (response.statusCode === 409) throw hostError('gemini_environment_conflict', 409)
                if (response.statusCode === 429) throw hostError('gemini_quota_exhausted', 429)
                if (response.statusCode === 504) throw hostError('gemini_inference_timeout', 504)
                throw hostError('gemini_host_failed', response.statusCode || 503)
              }
              resolve(data)
            } catch (error) {
              response.destroy()
              reject(error instanceof SyntaxError ? hostError('gemini_host_protocol_error', 502) : error)
            }
          },
        )
        request.once('error', (error) => {
          if (options.signal?.aborted) return reject(error)
          if (deadline.aborted || error?.code === 'ABORT_ERR') {
            return reject(hostError('gemini_inference_timeout', 504))
          }
          reject(
            hostError(
              SOCKET_ERRORS.get(error?.code) || 'gemini_host_failed',
              503,
              TRANSIENT_HOST_CONNECT_CODES.has(error?.code) ? { rawSocketCode: error.code } : null,
            ),
          )
        })
        request.end(body)
      }),
    { signal: options.signal ?? null, deadline, retryDelaysMs: options.connectRetryDelaysMs },
  )
}

function buildEnvPayload(id, { proxyUrl, egressOptions, timeoutMs } = {}) {
  const envId = typeof id === 'string' ? id.trim() : ''
  if (!envId) throw hostError('gemini_invalid_environment_id', 400)
  const payload = { id: envId }
  if (typeof proxyUrl === 'string' && proxyUrl.trim()) {
    payload.proxy_url = proxyUrl.trim()
  }
  if (egressOptions && typeof egressOptions === 'object' && !Array.isArray(egressOptions)) {
    payload.egress_options = egressOptions
  }
  const nTimeout = Number(timeoutMs)
  if (Number.isFinite(nTimeout) && nTimeout > 0) {
    payload.timeout_ms = Math.max(5_000, Math.min(60_000, Math.round(nTimeout)))
  }
  return payload
}

/**
 * Create a Gemini host client.
 * Accepts an injected `callHost(operation, payload, options)` for testing or bridging with `routes.mjs`.
 */
export function createGeminiHostClient({ callHost = null, socketPath = null } = {}) {
  const invoke = (operation, payload = {}, options = {}) => {
    if (typeof callHost === 'function') {
      return Promise.resolve(callHost(operation, payload, options))
    }
    return callGeminiHostOp(operation, payload, {
      ...(socketPath ? { socketPath } : {}),
      ...options,
    })
  }

  return {
    call: invoke,
    list: (options = {}) => invoke('list', {}, options),
    get: (id, options = {}) => invoke('get', { id }, options),
    refreshAccount: (id, { proxyUrl, egressOptions, timeoutMs, signal } = {}) =>
      invoke('refresh', buildEnvPayload(id, { proxyUrl, egressOptions }), { timeoutMs, signal }),
    pullModels: (id, { proxyUrl, egressOptions, timeoutMs, signal } = {}) =>
      invoke('models', buildEnvPayload(id, { proxyUrl, egressOptions }), { timeoutMs, signal }),
    usageProbe: (id, { proxyUrl, egressOptions, timeoutMs, signal } = {}) => {
      const payload = buildEnvPayload(id, { proxyUrl, egressOptions, timeoutMs })
      const transportTimeoutMs = payload.timeout_ms != null ? Math.min(120_000, payload.timeout_ms + 5_000) : undefined
      return invoke(GEMINI_HOST_USAGE_PROBE_OP, payload, {
        ...(transportTimeoutMs != null ? { timeoutMs: transportTimeoutMs } : {}),
        ...(signal ? { signal } : {}),
      })
    },
  }
}

const defaultClient = createGeminiHostClient()

export function usageProbe(id, options = {}) {
  return defaultClient.usageProbe(id, options)
}
