/**
 * @deprecated (legacy; planned removal after v1.5.150)
 * Transitional client for `kin-api-kernel` forwarding sidecar.
 */
import http from 'node:http'
import fs from 'node:fs'
import path from 'node:path'
import { spawn } from 'node:child_process'
import crypto from 'node:crypto'
import { Readable } from 'node:stream'
import { resolveEmbeddedControlPlanePolicy } from '../http/graceful-shutdown.mjs'

const MAX_BODY = 64 * 1024 * 1024

export function apiKernelPaths(cfg = {}) {
  const dataDir = cfg.paths?.data || cfg.dataDir || path.join(process.cwd(), 'data')
  const project = cfg.paths?.project || process.cwd()
  return {
    socketPath: process.env.KIN_API_KERNEL_SOCK || path.join(dataDir, 'run', 'api-kernel.sock'),
    tokenPath: process.env.KIN_API_KERNEL_TOKEN || path.join(dataDir, 'run', 'api-kernel.token'),
    binPath: process.env.KIN_API_KERNEL_BIN || path.join(project, 'bin', 'kin-api-kernel'),
  }
}

function readToken(tokenPath) {
  try {
    return fs.readFileSync(tokenPath, 'utf8').trim()
  } catch {
    return ''
  }
}

export function ensureApiKernelToken(tokenPath) {
  fs.mkdirSync(path.dirname(tokenPath), { recursive: true })
  if (fs.existsSync(tokenPath)) return readToken(tokenPath)
  const token = crypto.randomBytes(24).toString('hex')
  fs.writeFileSync(tokenPath, token, { mode: 0o600 })
  return token
}

export function startApiKernelProcess(cfg) {
  const { socketPath, tokenPath, binPath } = apiKernelPaths(cfg)
  if (!fs.existsSync(binPath)) return { ok: false, reason: 'bin_missing', binPath }
  const token = ensureApiKernelToken(tokenPath)
  fs.mkdirSync(path.dirname(socketPath), { recursive: true })
  try {
    fs.rmSync(socketPath, { force: true })
  } catch {}
  const child = spawn(binPath, ['-socket', socketPath, '-token', token], {
    detached: true,
    stdio: 'ignore',
    windowsHide: true,
  })
  child.unref()
  return { ok: true, pid: child.pid, socketPath }
}

export function apiKernelHealth(cfg, { timeoutMs = 500 } = {}) {
  const { socketPath, tokenPath } = apiKernelPaths(cfg)
  const token = readToken(tokenPath)
  return new Promise((resolve) => {
    let settled = false
    const done = (result) => {
      if (settled) return
      settled = true
      resolve(result)
    }
    const headers = {}
    if (token) {
      headers['x-kin-internal-token'] = token
      headers['x-internal-token'] = token
    }
    const req = http.request(
      {
        socketPath,
        path: '/internal/health',
        method: 'GET',
        headers,
      },
      (res) => {
        res.resume()
        done({ ok: res.statusCode === 200, status: res.statusCode })
      },
    )
    req.setTimeout(Math.max(1, timeoutMs), () => {
      req.destroy()
      done({ ok: false, reason: 'health_timeout' })
    })
    req.on('error', (err) => done({ ok: false, reason: 'health_error', error: err.message, code: err.code }))
    req.end()
  })
}

/** Spawn kin-api-kernel and wait until its unix socket answers /internal/health. */
export async function bootApiKernel(cfg, { waitMs = 8000 } = {}) {
  if (process.env.KIN_CRS_MOCK === '1') {
    ensureApiKernelToken(apiKernelPaths(cfg).tokenPath)
    return { ok: true, skipped: 'mock' }
  }
  ensureApiKernelToken(apiKernelPaths(cfg).tokenPath)
  const started = startApiKernelProcess(cfg)
  if (!started.ok) {
    console.error(`[api-kernel] boot failed: ${started.reason}${started.binPath ? ` (${started.binPath})` : ''}`)
    process.exit(1)
  }
  const deadline = Date.now() + Math.max(200, Number(waitMs) || 8000)
  let last = { ok: false, reason: 'not_ready' }
  while (Date.now() < deadline) {
    last = await apiKernelHealth(cfg)
    if (last.ok) return { ok: true, ...started }
    await new Promise((r) => setTimeout(r, 100))
  }
  console.error('[api-kernel] health timeout', last)
  process.exit(1)
}

export function apiKernelSnapshot(cfg) {
  const { socketPath, binPath } = apiKernelPaths(cfg)
  return {
    bin: fs.existsSync(binPath),
    socket: fs.existsSync(socketPath),
  }
}

export function forwardApi({
  cfg,
  method = 'POST',
  url,
  headers = {},
  body,
  proxyUrl = '',
  signal,
  timeoutMs = 300_000,
} = {}) {
  return new Promise((resolve, reject) => {
    const { socketPath, tokenPath } = apiKernelPaths(cfg)
    const token = readToken(tokenPath)
    const envelope = JSON.stringify({
      method,
      url,
      headers,
      body: typeof body === 'string' ? body : JSON.stringify(body ?? {}),
      proxy_url: proxyUrl || '',
    })
    const payload = Buffer.from(envelope)
    const reqHeaders = {
      'content-type': 'application/json',
      'content-length': String(payload.length),
    }
    if (token) {
      reqHeaders['x-kin-internal-token'] = token
      reqHeaders['x-internal-token'] = token
    }
    const started = Date.now()
    let settled = false
    let retryTimer = null
    const cleanup = () => {
      if (retryTimer) {
        clearTimeout(retryTimer)
        retryTimer = null
      }
      signal?.removeEventListener('abort', onAbort)
    }
    const fail = (err) => {
      if (settled) return
      settled = true
      cleanup()
      reject(err)
    }
    const onAbort = () => {
      fail(
        signal?.reason instanceof Error
          ? signal.reason
          : Object.assign(new Error('The operation was aborted'), { name: 'AbortError', code: 'ABORT_ERR' }),
      )
    }
    if (signal?.aborted) {
      onAbort()
      return
    }
    signal?.addEventListener('abort', onAbort, { once: true })
    const attempt = (left) => {
      if (settled) return
      const remaining = timeoutMs - (Date.now() - started)
      if (remaining <= 0) {
        fail(Object.assign(new Error(`api kernel timeout after ${timeoutMs}ms`), { code: 'api_kernel_timeout' }))
        return
      }
      const req = http.request(
        {
          socketPath,
          path: '/internal/forward',
          method: 'POST',
          headers: reqHeaders,
          signal,
        },
        (res) => {
          if (settled) {
            res.destroy()
            return
          }
          settled = true
          cleanup()
          resolve(res)
        },
      )
      const timer = setTimeout(
        () => {
          req.destroy(
            Object.assign(new Error(`api kernel timeout after ${timeoutMs}ms`), { code: 'api_kernel_timeout' }),
          )
        },
        Math.max(1, remaining),
      )
      timer.unref?.()
      req.once('close', () => clearTimeout(timer))
      req.once('error', (err) => {
        clearTimeout(timer)
        if (settled) return
        const retryable = err?.code === 'ENOENT' || err?.code === 'ECONNREFUSED'
        const leftMs = timeoutMs - (Date.now() - started)
        if (retryable && left > 0 && leftMs > 0 && !signal?.aborted) {
          retryTimer = setTimeout(
            () => {
              retryTimer = null
              attempt(left - 1)
            },
            Math.min(80, leftMs),
          )
          return
        }
        fail(err)
      })
      req.write(payload)
      req.end()
    }
    attempt(15)
  })
}

export async function forwardDirectHttp({
  method = 'POST',
  url,
  headers = {},
  body,
  proxyUrl = '',
  signal,
  timeoutMs = 300_000,
  fetchImpl = null,
} = {}) {
  const px = String(proxyUrl || '')
    .trim()
    .replace(/^socks5:\/\//i, 'socks5h://')
  const normalizedMethod = String(method || 'POST').toUpperCase()
  const hasBody = normalizedMethod !== 'GET' && normalizedMethod !== 'HEAD' && body !== undefined && body !== ''
  const payload = hasBody ? (typeof body === 'string' ? body : JSON.stringify(body ?? {})) : undefined

  let fetchFn = fetchImpl
  let agent
  if (!fetchFn) {
    if (px) {
      const [{ default: nodeFetch }, { createProxyAgent }] = await Promise.all([
        import('node-fetch'),
        import('../vm/proxy-agent.mjs'),
      ])
      fetchFn = nodeFetch
      agent = createProxyAgent(px)
    } else {
      fetchFn = globalThis.fetch
    }
  }

  const ac = new AbortController()
  let timedOut = false
  const effectiveTimeout = Math.max(1, Number(timeoutMs) || 300_000)
  const timer = setTimeout(() => {
    timedOut = true
    ac.abort(Object.assign(new Error(`upstream request timeout after ${effectiveTimeout}ms`), { code: 'api_timeout' }))
  }, effectiveTimeout)
  timer.unref?.()

  const onCallerAbort = () => {
    ac.abort(
      signal?.reason instanceof Error
        ? signal.reason
        : Object.assign(new Error('The operation was aborted'), { name: 'AbortError', code: 'ABORT_ERR' }),
    )
  }
  if (signal?.aborted) {
    clearTimeout(timer)
    onCallerAbort()
    throw ac.signal.reason
  }
  signal?.addEventListener('abort', onCallerAbort, { once: true })

  try {
    const init = {
      method: normalizedMethod,
      headers: { ...(headers || {}) },
      signal: ac.signal,
    }
    if (payload !== undefined) init.body = payload
    if (agent) init.agent = agent
    const res = await fetchFn(url, init)
    const rejectOversize = () => {
      const err = Object.assign(new Error('upstream response body too large'), { code: 'api_body_too_large' })
      ac.abort(err)
      throw err
    }
    const declaredLength = Number(res.headers?.get?.('content-length'))
    if (Number.isFinite(declaredLength) && declaredLength > MAX_BODY) rejectOversize()

    const chunks = []
    let size = 0
    if (res.body) {
      for await (const chunk of res.body) {
        const part = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk)
        size += part.length
        if (size > MAX_BODY) rejectOversize()
        chunks.push(part)
      }
    }
    const buf = Buffer.concat(chunks, size)
    return Object.assign(Readable.from([buf]), {
      statusCode: Number(res.status) || 502,
    })
  } catch (err) {
    if (timedOut) {
      throw Object.assign(new Error(`upstream request timeout after ${effectiveTimeout}ms`), { code: 'api_timeout' })
    }
    throw err
  } finally {
    clearTimeout(timer)
    signal?.removeEventListener('abort', onCallerAbort)
  }
}

/**
 * Panel control-plane forwarder (model fetch / console test):
 * Uses native Node HTTP (`forwardDirectHttp`) when `kin-api-kernel` boot is
 * skipped under Rust `kin-gateway`, preserving legacy `forwardApi` when
 * `kin-api-kernel` is active (standalone Node or `KIN_FORCE_API_KERNEL=1`).
 */
export function forwardPanelApi(opts = {}) {
  const { env = process.env, ...rest } = opts || {}
  if (resolveEmbeddedControlPlanePolicy(env).skipApiKernelBoot) {
    return forwardDirectHttp(rest)
  }
  return forwardApi(rest)
}

export async function readApiJson(stream, limit = MAX_BODY) {
  const chunks = []
  let size = 0
  for await (const c of stream) {
    size += c.length
    if (size > limit) throw new Error('api kernel body too large')
    chunks.push(c)
  }
  const raw = Buffer.concat(chunks).toString('utf8')
  try {
    return JSON.parse(raw)
  } catch {
    return raw
  }
}
