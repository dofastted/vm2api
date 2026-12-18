/**
 * Codex kernel hop client. Same Unix-socket + internal token contract as
 * go-worker-client. Supports both ABI 1 (per-slot vms/<id>/run/codex-kernel.sock)
 * and ABI 2 (--shared host daemon on vms/run/codex-shared-kernel.sock).
 */
import crypto from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import path from 'node:path'
import zlib from 'node:zlib'
import { maxRequestBytes } from '../core/config.mjs'
import { callGoWorker, interruptWorker, streamGoWorker, workerHealth, workerPaths } from './go-worker-client.mjs'

const UDS_PACKED_BUDGET_BYTES = 32 * 1024 * 1024
const UDS_PACKED_MAX_ENTRIES = 64
const UDS_PACKED_TTL_MS = 280_000
const UDS_MIN_DELTA_COPY_BYTES = 256
const UDS_MIN_GZIP_BYTES = 256
const UDS_ANCHOR_LEN = 64
const UDS_ROLL_BASE = 257
const UDS_ROLL_POW = (() => {
  let p = 1
  for (let i = 1; i < UDS_ANCHOR_LEN; i += 1) p = Math.imul(p, UDS_ROLL_BASE) >>> 0
  return p
})()
const SHA256_HEX_RE = /^[0-9a-f]{64}$/
const ADMIN_MAX_RESPONSE_BYTES = 4 * 1024 * 1024
const OP_MAX_RESPONSE_BYTES = 8 * 1024 * 1024
const IMAGE_OP_MAX_RESPONSE_BYTES = 64 * 1024 * 1024
const SUPPORTED_ACCOUNT_OPS = new Set([
  'usage',
  'accounts_check',
  'profile_statistics',
  'models',
  'reset_credits',
  'consume_credit',
  'search',
  'images_generate',
  'images_edit',
])

const socketCapabilities = new Map()
const slotBasePools = new Map()
const localInFlightByVm = new Map()
let inFlightOwners = new WeakMap()
const kernelHealthCache = new Map()

export function acquireCodexKernelInFlight(vmId) {
  const key = String(vmId || '').trim()
  if (!key) return () => {}
  localInFlightByVm.set(key, (localInFlightByVm.get(key) || 0) + 1)
  let released = false
  const release = () => {
    if (released || !inFlightOwners.has(release)) return
    released = true
    inFlightOwners.delete(release)
    const next = (localInFlightByVm.get(key) || 0) - 1
    if (next > 0) localInFlightByVm.set(key, next)
    else localInFlightByVm.delete(key)
  }
  inFlightOwners.set(release, key)
  return release
}

/** A live admission handle may exclude its own not-yet-dispatched request during ensure. */
export function ownsCodexKernelInFlight(vmId, release) {
  return release != null && inFlightOwners.get(release) === String(vmId || '').trim()
}

export function getCodexKernelInFlight(vmId) {
  const key = String(vmId || '').trim()
  return key ? localInFlightByVm.get(key) || 0 : 0
}

export function getTotalCodexKernelInFlight() {
  let total = 0
  for (const count of localInFlightByVm.values()) total += count
  return total
}

export function getCachedCodexKernelHealth(vmId, socketPath, ttlMs, now = Date.now()) {
  const key = String(vmId || '').trim()
  if (!key || !(ttlMs > 0)) return null
  const entry = kernelHealthCache.get(key)
  if (!entry) return null
  if (socketPath && entry.socketPath !== socketPath) return null
  if (now - entry.at >= ttlMs) {
    kernelHealthCache.delete(key)
    return null
  }
  return entry.health
}

export function recordCodexKernelHealthCache(vmId, socketPath, health, now = Date.now()) {
  const key = String(vmId || '').trim()
  if (!key || !health || health.ok === false) return
  kernelHealthCache.set(key, { socketPath: socketPath || '', health, at: now })
}

export function invalidateCodexKernelHealthCache(vmId = null) {
  if (vmId == null) {
    kernelHealthCache.clear()
    return
  }
  const key = String(vmId || '').trim()
  if (key) kernelHealthCache.delete(key)
}

export function clearCodexKernelSocketCache(socketPath) {
  if (!socketPath) return
  socketCapabilities.delete(socketPath)
  slotBasePools.delete(socketPath)
  const prefix = `${socketPath}\0`
  for (const key of [...slotBasePools.keys()]) {
    if (key.startsWith(prefix)) slotBasePools.delete(key)
  }
  for (const [vmId, entry] of kernelHealthCache.entries()) {
    if (entry.socketPath === socketPath) kernelHealthCache.delete(vmId)
  }
}

export function resetCodexKernelClientCachesForTests() {
  socketCapabilities.clear()
  slotBasePools.clear()
  localInFlightByVm.clear()
  inFlightOwners = new WeakMap()
  kernelHealthCache.clear()
}

function sameSocketPath(a, b) {
  const pa = String(a || '').trim()
  const pb = String(b || '').trim()
  if (!pa || !pb) return false
  if (path.resolve(pa) === path.resolve(pb)) return true
  try {
    if (fs.realpathSync(pa) === fs.realpathSync(pb)) return true
  } catch {}
  try {
    const sa = fs.statSync(pa)
    const sb = fs.statSync(pb)
    if (sa.dev === sb.dev && sa.ino === sb.ino) return true
  } catch {}
  return false
}

export function isSharedCodexSocketPath(candidate, sharedSocketPath = null) {
  const sock = String(candidate || '').trim()
  if (!sock) return false
  if (path.basename(path.resolve(sock)) === 'codex-shared-kernel.sock') return true
  try {
    if (path.basename(fs.realpathSync(sock)) === 'codex-shared-kernel.sock') return true
  } catch {}
  return sharedSocketPath ? sameSocketPath(sock, sharedSocketPath) : false
}

export function codexKernelPaths(exec = {}) {
  const shared = exec?.codexShared && typeof exec.codexShared === 'object' ? exec.codexShared : null
  const isShared = exec?.mode === 'shared' || shared != null
  if (isShared) {
    const socketPath =
      shared?.socketPath ||
      exec?.socketPath ||
      exec?.vm?.kernel_socket ||
      exec?.vm?.runtime?.codex_kernel_socket ||
      null
    const tokenPath = shared?.tokenPath || exec?.tokenPath || exec?.vm?.runtime?.worker_token_file || null
    const runDir = socketPath ? path.dirname(socketPath) : null
    return {
      runDir,
      socketPath,
      tokenPath,
      configPath:
        shared?.configPath || exec?.configPath || (runDir ? path.join(runDir, 'codex-shared-kernel.json') : null),
      credentialPath: null,
    }
  }
  if (exec?.socketPath && !exec?.homeDir && !exec?.vm) {
    const runDir = path.dirname(exec.socketPath)
    return {
      runDir,
      socketPath: exec.socketPath,
      tokenPath: exec.tokenPath || null,
      configPath: exec.configPath || null,
      credentialPath: null,
    }
  }
  const base = workerPaths(exec)
  const runDir = base.runDir
  const defaultPerSlotSocket = runDir ? path.join(runDir, 'codex-kernel.sock') : null
  const configuredSocket = exec.vm?.kernel_socket || exec.vm?.runtime?.codex_kernel_socket || null
  const inferredSharedSocket =
    exec?.sharedSocketPath ||
    (runDir ? path.join(path.dirname(path.dirname(runDir)), 'run', 'codex-shared-kernel.sock') : null)
  const socketPath =
    configuredSocket && !isSharedCodexSocketPath(configuredSocket, inferredSharedSocket)
      ? configuredSocket
      : defaultPerSlotSocket
  return {
    runDir,
    socketPath,
    tokenPath: base.tokenPath,
    configPath: runDir ? path.join(runDir, 'codex-kernel.json') : null,
    credentialPath: runDir ? path.join(path.dirname(runDir), 'codex-credentials.json') : null,
  }
}

export function withCodexKernelExec(exec) {
  const paths = codexKernelPaths(exec)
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

function resolveTarget(target = {}) {
  const shared = target?.codexShared && typeof target.codexShared === 'object' ? target.codexShared : null
  const paths = codexKernelPaths(target)
  const socketPath = shared?.socketPath || target?.socketPath || paths.socketPath || null
  const tokenPath = shared?.tokenPath || target?.tokenPath || paths.tokenPath || null
  let token = String(shared?.token || target?.token || '').trim()
  if (!token && tokenPath) {
    try {
      token = fs.readFileSync(tokenPath, 'utf8').trim()
    } catch {
      token = ''
    }
  }
  return {
    socketPath,
    tokenPath,
    token,
    mode: target?.mode === 'shared' || shared ? 'shared' : 'per-slot',
    accountRef: String(shared?.accountRef || target?.accountRef || target?.vmId || target?.vm?.id || '').trim(),
    envGeneration: Number(shared?.envGeneration ?? target?.envGeneration) || 0,
  }
}

function poolKeyOf(exec) {
  const paths = codexKernelPaths(exec)
  const base = paths.socketPath || exec?.vmId || exec?.vm?.id || 'default'
  const accountRef = String(
    exec?.codexShared?.accountRef || exec?.accountRef || exec?.vmId || exec?.vm?.id || '',
  ).trim()
  if (paths.socketPath && accountRef && (exec?.mode === 'shared' || exec?.codexShared)) {
    return `${paths.socketPath}\0${accountRef}`
  }
  return base
}

function hasCapability(status, capName) {
  if (!status || typeof status !== 'object') return false
  if (Array.isArray(status.capabilities)) return status.capabilities.includes(capName)
  if (status.capabilities && typeof status.capabilities === 'object') return status.capabilities[capName] === true
  return false
}

export function kernelSupportsSharedAbi2(describe) {
  if (!describe || typeof describe !== 'object' || describe.ok === false) return false
  const abi = Number(describe.abi ?? describe.abi_version ?? 0)
  return abi >= 2 && hasCapability(describe, 'multi_account')
}

function capabilityMatchesPacked(status = null) {
  if (!status || typeof status !== 'object') return false
  if (status.uds_packed_v1 === true) return true
  return hasCapability(status, 'uds_packed_v1')
}

function recordSocketCapabilities(targetOrExec, status) {
  const { socketPath } = resolveTarget(targetOrExec)
  if (!socketPath || !status || typeof status !== 'object' || status.ok === false) return
  const caps = Array.isArray(status.capabilities)
    ? [...status.capabilities]
    : status.capabilities && typeof status.capabilities === 'object'
      ? Object.entries(status.capabilities)
          .filter(([, enabled]) => enabled === true)
          .map(([name]) => name)
      : []
  const prev = socketCapabilities.get(socketPath) || {}
  const abi = Number(status.abi ?? status.abi_version ?? prev.abi ?? 0) || null
  if (capabilityMatchesPacked(status)) {
    socketCapabilities.set(socketPath, {
      udsPackedV1: true,
      abi,
      capabilities: caps.length ? caps : prev.capabilities || ['uds_packed_v1'],
      updatedAt: Date.now(),
    })
  } else if (status.abi != null || status.abi_version != null || status.capabilities != null) {
    socketCapabilities.set(socketPath, {
      udsPackedV1: false,
      abi,
      capabilities: caps,
      updatedAt: Date.now(),
    })
  }
}

function canUseUdsPacked(exec, opts = {}) {
  if (opts.requestPath && opts.requestPath !== '/internal/v1/codex/responses/packed') return false
  if (capabilityMatchesPacked(exec?.workerStatus)) return true
  const { socketPath } = resolveTarget(exec)
  return !!(socketPath && socketCapabilities.get(socketPath)?.udsPackedV1)
}

function getBasePool(key) {
  let pool = slotBasePools.get(key)
  if (!pool) {
    pool = { entries: new Map(), sessionLatest: new Map(), mruBase: null, totalBytes: 0 }
    slotBasePools.set(key, pool)
  }
  return pool
}

function pruneBasePool(pool, now = Date.now()) {
  for (const [sha, entry] of pool.entries) {
    if (now - entry.at >= UDS_PACKED_TTL_MS) {
      pool.entries.delete(sha)
      pool.totalBytes = Math.max(0, pool.totalBytes - entry.rawBuf.length)
      if (entry.sessionId && pool.sessionLatest.get(entry.sessionId) === sha) {
        pool.sessionLatest.delete(entry.sessionId)
      }
      if (pool.mruBase === sha) pool.mruBase = null
    }
  }
  if (!pool.mruBase && pool.entries.size) {
    let latestSha = null
    for (const sha of pool.entries.keys()) latestSha = sha
    pool.mruBase = latestSha
  }
}

function pickCandidateBase(exec, sessionId = '') {
  const pool = slotBasePools.get(poolKeyOf(exec))
  if (!pool) return null
  pruneBasePool(pool)
  const trySha = (sha) => {
    if (!sha) return null
    const entry = pool.entries.get(sha)
    if (!entry) return null
    return { baseSha: sha, baseBuf: entry.rawBuf }
  }
  return (sessionId && trySha(pool.sessionLatest.get(sessionId))) || trySha(pool.mruBase)
}

function rememberBase(exec, { sessionId = '', baseSha = '', rawBuf } = {}) {
  if (!SHA256_HEX_RE.test(baseSha) || !Buffer.isBuffer(rawBuf) || rawBuf.length > UDS_PACKED_BUDGET_BYTES) return
  const expectedSha = crypto.createHash('sha256').update(rawBuf).digest('hex')
  if (expectedSha !== baseSha) return
  const pool = getBasePool(poolKeyOf(exec))
  pruneBasePool(pool)
  const existing = pool.entries.get(baseSha)
  if (existing) {
    pool.entries.delete(baseSha)
    pool.totalBytes = Math.max(0, pool.totalBytes - existing.rawBuf.length)
  }
  while (
    pool.entries.size >= UDS_PACKED_MAX_ENTRIES ||
    (pool.totalBytes + rawBuf.length > UDS_PACKED_BUDGET_BYTES && pool.entries.size > 0)
  ) {
    const oldest = pool.entries.entries().next().value
    if (!oldest) break
    const [oldSha, oldEntry] = oldest
    pool.entries.delete(oldSha)
    pool.totalBytes = Math.max(0, pool.totalBytes - oldEntry.rawBuf.length)
    if (oldEntry.sessionId && pool.sessionLatest.get(oldEntry.sessionId) === oldSha) {
      pool.sessionLatest.delete(oldEntry.sessionId)
    }
    if (pool.mruBase === oldSha) pool.mruBase = null
  }
  pool.entries.set(baseSha, { at: Date.now(), sessionId, rawBuf })
  pool.totalBytes += rawBuf.length
  if (sessionId) pool.sessionLatest.set(sessionId, baseSha)
  pool.mruBase = baseSha
}

function evictBase(exec, baseSha = '') {
  if (!baseSha) return
  const pool = slotBasePools.get(poolKeyOf(exec))
  if (!pool) return
  const entry = pool.entries.get(baseSha)
  if (!entry) return
  pool.entries.delete(baseSha)
  pool.totalBytes = Math.max(0, pool.totalBytes - entry.rawBuf.length)
  if (entry.sessionId && pool.sessionLatest.get(entry.sessionId) === baseSha) {
    pool.sessionLatest.delete(entry.sessionId)
  }
  if (pool.mruBase === baseSha) {
    pool.mruBase = null
    for (const sha of pool.entries.keys()) pool.mruBase = sha
  }
}

function hash64Window(buf, start) {
  let h = 0
  for (let i = 0; i < UDS_ANCHOR_LEN; i += 1) {
    h = (Math.imul(h, UDS_ROLL_BASE) + buf[start + i]) >>> 0
  }
  return h
}

function bytesEqual64(a, aStart, b, bStart) {
  for (let i = 0; i < UDS_ANCHOR_LEN; i += 1) {
    if (a[aStart + i] !== b[bStart + i]) return false
  }
  return true
}

export function findUdsCopySpan(baseBuf, targetBuf) {
  if (!Buffer.isBuffer(baseBuf) || !Buffer.isBuffer(targetBuf)) return null
  const minLen = Math.min(baseBuf.length, targetBuf.length)
  if (minLen < UDS_MIN_DELTA_COPY_BYTES) return null

  let prefixLen = 0
  while (prefixLen < minLen && baseBuf[prefixLen] === targetBuf[prefixLen]) prefixLen += 1
  if (prefixLen >= minLen * 0.5 && prefixLen >= UDS_MIN_DELTA_COPY_BYTES) {
    return { offset: 0, insert: 0, count: prefixLen }
  }

  let best = prefixLen >= UDS_MIN_DELTA_COPY_BYTES ? { offset: 0, insert: 0, count: prefixLen } : null
  // Cap anchor stride so every >= UDS_MIN_DELTA_COPY_BYTES match contains at least one base anchor regardless of byte shift.
  const maxGuaranteedStride = UDS_MIN_DELTA_COPY_BYTES - UDS_ANCHOR_LEN
  const stride = Math.max(64, Math.min(maxGuaranteedStride, Math.ceil(baseBuf.length / 2048)))
  const anchors = new Map()
  for (let pos = 0; pos + UDS_ANCHOR_LEN <= baseBuf.length; pos += stride) {
    const key = hash64Window(baseBuf, pos)
    const cur = anchors.get(key)
    if (cur === undefined) anchors.set(key, pos)
    else if (typeof cur === 'number') anchors.set(key, [cur, pos])
    else if (cur.length < 4) cur.push(pos)
  }
  if (!anchors.size) return best

  let tPos = 0
  let h = hash64Window(targetBuf, 0)
  while (tPos + UDS_ANCHOR_LEN <= targetBuf.length) {
    const slot = anchors.get(h)
    let advancedRight = 0
    if (slot !== undefined) {
      const candidates = typeof slot === 'number' ? [slot] : slot
      for (const basePos of candidates) {
        if (!bytesEqual64(baseBuf, basePos, targetBuf, tPos)) continue
        let left = 0
        while (left < basePos && left < tPos && baseBuf[basePos - left - 1] === targetBuf[tPos - left - 1]) {
          left += 1
        }
        let right = UDS_ANCHOR_LEN
        while (
          basePos + right < baseBuf.length &&
          tPos + right < targetBuf.length &&
          baseBuf[basePos + right] === targetBuf[tPos + right]
        ) {
          right += 1
        }
        const count = left + right
        if (count >= UDS_MIN_DELTA_COPY_BYTES && (!best || count > best.count)) {
          best = { offset: basePos - left, insert: tPos - left, count }
        }
        if (right > advancedRight) advancedRight = right
      }
    }
    if (advancedRight > 1) {
      tPos += advancedRight
      if (tPos + UDS_ANCHOR_LEN <= targetBuf.length) h = hash64Window(targetBuf, tPos)
    } else {
      if (tPos + UDS_ANCHOR_LEN < targetBuf.length) {
        const outTerm = Math.imul(targetBuf[tPos], UDS_ROLL_POW) >>> 0
        h = (Math.imul((h - outTerm) >>> 0, UDS_ROLL_BASE) + targetBuf[tPos + UDS_ANCHOR_LEN]) >>> 0
      }
      tPos += 1
    }
  }
  return best
}

function compressUdsWireBody(plainBuf) {
  if (plainBuf.length >= UDS_MIN_GZIP_BYTES) {
    const gz = zlib.gzipSync(plainBuf, { level: 1 })
    if (gz.length < plainBuf.length) {
      return { wireBody: gz, encoding: 'gzip' }
    }
  }
  return { wireBody: plainBuf, encoding: 'identity' }
}

export const udsPackedCodec = {
  prepare({ exec, rawBuf, sessionId = '' }) {
    const stored = rawBuf.length <= UDS_PACKED_BUDGET_BYTES
    const candidate = pickCandidateBase(exec, sessionId)
    const span = candidate ? findUdsCopySpan(candidate.baseBuf, rawBuf) : null
    const plainWire = span
      ? Buffer.concat([rawBuf.subarray(0, span.insert), rawBuf.subarray(span.insert + span.count)])
      : rawBuf
    const { wireBody, encoding } = compressUdsWireBody(plainWire)
    const headers = {
      'content-encoding': encoding,
      ...(stored ? { 'x-kin-uds-store': '1' } : {}),
      ...(span
        ? {
            'x-kin-uds-base': candidate.baseSha,
            'x-kin-uds-copy': `${span.offset},${span.insert},${span.count}`,
          }
        : {}),
    }
    return {
      wireBody,
      headers,
      stored,
      baseSent: span ? candidate.baseSha : null,
      rawBytes: rawBuf.length,
      wireBytes: wireBody.length,
    }
  },
  prepareFull({ rawBuf }) {
    const stored = rawBuf.length <= UDS_PACKED_BUDGET_BYTES
    const { wireBody, encoding } = compressUdsWireBody(rawBuf)
    return {
      wireBody,
      headers: {
        'content-encoding': encoding,
        ...(stored ? { 'x-kin-uds-store': '1' } : {}),
      },
      stored,
      baseSent: null,
      rawBytes: rawBuf.length,
      wireBytes: wireBody.length,
    }
  },
  remember: rememberBase,
  evict: evictBase,
}

function remapVia(result) {
  if (!result || typeof result !== 'object') return result
  return {
    ...result,
    via: String(result.via || 'go-worker').replace(/go-worker/g, 'codex-kernel'),
  }
}

function parseJsonSafe(rawText) {
  if (!rawText) return null
  try {
    return JSON.parse(rawText)
  } catch {
    return null
  }
}

function normalizeUpstreamSent(raw) {
  const text = String(raw || '')
    .trim()
    .toLowerCase()
  if (text === '0' || text === '1' || text === 'unknown') return text
  return null
}

function codexUdsRequest(
  target,
  {
    method = 'GET',
    requestPath,
    body = null,
    headers = {},
    timeoutMs = 5000,
    maxResponseBytes = ADMIN_MAX_RESPONSE_BYTES,
    signal,
    parseMode = 'json',
    allowEmpty = true,
    requireExplicitOk = false,
  } = {},
) {
  const resolved = resolveTarget(target)
  if (!resolved.socketPath) {
    return Promise.resolve({ ok: false, status: 0, code: 'worker_socket_missing', upstreamSent: '0' })
  }
  if (!resolved.token) {
    return Promise.resolve({ ok: false, status: 0, code: 'worker_token_missing', upstreamSent: '0' })
  }
  const payload =
    body == null
      ? null
      : Buffer.isBuffer(body)
        ? body
        : Buffer.from(typeof body === 'string' ? body : JSON.stringify(body))
  const reqHeaders = {
    'x-kin-internal-token': resolved.token,
    'x-internal-token': resolved.token,
    ...headers,
  }
  if (payload) {
    const hasContentType = Object.keys(reqHeaders).some((k) => k.toLowerCase() === 'content-type')
    if (!hasContentType) reqHeaders['content-type'] = 'application/json'
    reqHeaders['content-length'] = String(payload.length)
  }
  return new Promise((resolve) => {
    let settled = false
    let sentOverWire = false
    const done = (result) => {
      if (settled) return
      settled = true
      resolve(result)
    }
    const req = http.request(
      {
        socketPath: resolved.socketPath,
        path: requestPath,
        method,
        headers: reqHeaders,
        timeout: timeoutMs,
        signal,
      },
      (res) => {
        const chunks = []
        let size = 0
        res.on('data', (chunk) => {
          if (settled) return
          size += chunk.length
          if (size > maxResponseBytes) {
            req.destroy()
            done({
              ok: false,
              status: res.statusCode || 0,
              code: 'response_too_large',
              upstreamSent: normalizeUpstreamSent(res.headers?.['x-kin-upstream-sent']) || 'unknown',
              headers: res.headers,
            })
            return
          }
          chunks.push(chunk)
        })
        res.on('end', () => {
          const status = res.statusCode || 0
          const rawBuf = Buffer.concat(chunks)
          const rawText = rawBuf.toString('utf8')
          const contentType = String(res.headers?.['content-type'] || '')
          const upstreamSent = normalizeUpstreamSent(res.headers?.['x-kin-upstream-sent'])
          const parsed =
            parseMode === 'json' || contentType.toLowerCase().includes('json') ? parseJsonSafe(rawText) : null
          const is2xx = status >= 200 && status < 300
          const parsedObj = parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : null
          const errObj = parsedObj?.error && typeof parsedObj.error === 'object' ? parsedObj.error : null
          const extractedCode =
            (typeof errObj?.code === 'string' && errObj.code.trim()) ||
            (typeof parsedObj?.code === 'string' && parsedObj.code.trim()) ||
            (typeof parsedObj?.error === 'string' && parsedObj.error.trim()) ||
            null
          const extractedMessage =
            (typeof errObj?.message === 'string' && errObj.message) ||
            (typeof parsedObj?.message === 'string' && parsedObj.message) ||
            (typeof parsedObj?.error === 'string' && parsedObj.error) ||
            null
          if (parseMode === 'json') {
            if (is2xx && parsedObj) {
              if (requireExplicitOk && (status !== 200 || parsedObj.ok !== true)) {
                done({
                  ...parsedObj,
                  ok: false,
                  status,
                  code: extractedCode || (status !== 200 ? `http_${status}` : 'unhealthy'),
                  ...(extractedMessage ? { error: extractedMessage } : {}),
                  headers: res.headers,
                  ...(upstreamSent ? { upstreamSent } : {}),
                })
                return
              }
              done({
                ok: true,
                headers: res.headers,
                ...(upstreamSent ? { upstreamSent } : {}),
                ...parsedObj,
                status,
              })
              return
            }
            if (is2xx && rawBuf.length === 0 && allowEmpty && !requireExplicitOk) {
              done({
                ok: true,
                status,
                headers: res.headers,
                ...(upstreamSent ? { upstreamSent } : {}),
              })
              return
            }
            done({
              ok: false,
              status,
              code: extractedCode || (is2xx ? 'invalid_json' : `http_${status}`),
              error:
                extractedMessage || (is2xx ? 'invalid JSON response from codex kernel' : rawText.slice(0, 300)),
              upstreamSent: upstreamSent || 'unknown',
              headers: res.headers,
              body: parsed ?? rawText,
            })
            return
          }
          const rawErrCode = !is2xx ? extractedCode : null
          const rawErrMessage = !is2xx ? extractedMessage : null
          done({
            ok: is2xx,
            status,
            contentType,
            headers: res.headers,
            body: parsed ?? rawText,
            rawBody: rawBuf,
            ...(upstreamSent ? { upstreamSent } : {}),
            ...(rawErrCode ? { code: rawErrCode } : {}),
            ...(rawErrMessage ? { error: rawErrMessage } : {}),
          })
        })
        res.on('error', (error) => {
          done({
            ok: false,
            status: 0,
            code: error?.code || 'worker_unavailable',
            error: String(error?.message || error),
            upstreamSent: sentOverWire ? 'unknown' : '0',
          })
        })
        res.once('close', () => {
          if (!settled && !res.complete) {
            done({
              ok: false,
              status: 0,
              code: 'worker_stream_closed',
              upstreamSent: sentOverWire ? 'unknown' : '0',
            })
          }
        })
      },
    )
    req.on('timeout', () => {
      req.destroy(Object.assign(new Error('codex kernel request timeout'), { code: 'worker_timeout' }))
    })
    req.on('error', (error) => {
      const preConnect = error?.code === 'ENOENT' || error?.code === 'ECONNREFUSED'
      done({
        ok: false,
        status: 0,
        code: error?.code || 'worker_unavailable',
        error: String(error?.message || error),
        upstreamSent: preConnect ? '0' : sentOverWire ? 'unknown' : '0',
      })
    })
    if (payload) req.write(payload)
    sentOverWire = true
    req.end()
  })
}

function prepareCodexEnvelope(opts = {}, overrideAccount = null) {
  const baseEnvelope = opts.envelope
  if (!baseEnvelope || typeof baseEnvelope !== 'object') return baseEnvelope
  const shared = opts.shared || opts.exec?.codexShared || null
  const isShared = opts.mode === 'shared' || opts.exec?.mode === 'shared' || shared != null || opts.account != null
  const codexIdentity = opts.codexIdentity || opts.exec?.codexIdentity || shared?.codexIdentity || null
  const nextOptions = { ...(baseEnvelope.options || {}) }
  if (codexIdentity?.clientEnvironment && nextOptions.client_environment == null) {
    nextOptions.client_environment = codexIdentity.clientEnvironment
  }
  if (codexIdentity?.telemetryRuntime && nextOptions.telemetry_runtime == null) {
    nextOptions.telemetry_runtime = codexIdentity.telemetryRuntime
  }
  if (codexIdentity?.deviceId && !nextOptions.installation_id) {
    nextOptions.installation_id = codexIdentity.deviceId
  }
  // Preserve explicit envelope.headers verbatim (including empty-string opt-outs for
  // x-codex-exclude / x-codex-exclude-stream-fields on kin-codex-kernel >= v0.5.0).
  // With nothing to inject the envelope keeps its original shape (no empty `options`).
  const envelope = {
    ...baseEnvelope,
    ...(baseEnvelope.headers ? { headers: { ...baseEnvelope.headers } } : {}),
    ...(baseEnvelope.options != null || Object.keys(nextOptions).length ? { options: nextOptions } : {}),
  }
  if (isShared) {
    const accountRef = String(
      overrideAccount?.ref ||
        opts.account?.ref ||
        baseEnvelope.account?.ref ||
        shared?.accountRef ||
        opts.accountRef ||
        opts.exec?.accountRef ||
        opts.exec?.vmId ||
        opts.exec?.vm?.id ||
        '',
    ).trim()
    const envGeneration = Number(
      overrideAccount?.env_generation ??
        overrideAccount?.envGeneration ??
        opts.account?.env_generation ??
        baseEnvelope.account?.env_generation ??
        shared?.envGeneration ??
        opts.envGeneration ??
        opts.exec?.envGeneration ??
        0,
    )
    if (accountRef && envGeneration > 0) {
      envelope.account = { ref: accountRef, env_generation: envGeneration }
    }
    if (overrideAccount?.installationId) {
      envelope.options = { ...(envelope.options || {}), installation_id: overrideAccount.installationId }
    }
    if (overrideAccount?.telemetryRuntime !== undefined) {
      envelope.options = { ...(envelope.options || {}), telemetry_runtime: overrideAccount.telemetryRuntime }
    }
  }
  return envelope
}

function isSafeGenerationMismatch(result) {
  if (!result || result.ok === true) return false
  if (Number(result.status) !== 409) return false
  const code = String(result.body?.error?.code || result.code || '').trim()
  if (code !== 'account_generation_mismatch') return false
  // Strictly refuse retry unless the kernel explicitly guarantees x-kin-upstream-sent: 0.
  const sent = normalizeUpstreamSent(result.upstreamSent ?? result.headers?.['x-kin-upstream-sent'])
  return sent === '0'
}

async function dispatchCodexHop(runner, opts = {}) {
  const shared = opts.shared || opts.exec?.codexShared || null
  const baseExec =
    shared || opts.mode === 'shared'
      ? {
          ...(opts.exec || {}),
          mode: 'shared',
          codexShared: {
            ...(opts.exec?.codexShared || {}),
            ...(shared || {}),
            ...(opts.socketPath ? { socketPath: opts.socketPath } : {}),
            ...(opts.tokenPath ? { tokenPath: opts.tokenPath } : {}),
            ...(opts.token ? { token: opts.token } : {}),
            ...(opts.accountRef ? { accountRef: opts.accountRef } : {}),
            ...(opts.envGeneration ? { envGeneration: opts.envGeneration } : {}),
          },
        }
      : opts.exec
  const exec = withCodexKernelExec(baseExec)
  const usePacked = canUseUdsPacked(exec, opts)
  const vmId = String(exec?.codexShared?.accountRef || exec?.vmId || exec?.vm?.id || '').trim()
  const release = opts?.exec?._codexInFlightTracked === true ? null : acquireCodexKernelInFlight(vmId)
  const runOnce = async (overrideAccount = null) => {
    const envelope = prepareCodexEnvelope(opts, overrideAccount)
    const out = remapVia(
      await runner({
        ...opts,
        envelope,
        maxRequestBytes: maxRequestBytes(opts.routing),
        exec,
        requestPath: usePacked
          ? '/internal/v1/codex/responses/packed'
          : opts.requestPath || '/internal/v1/codex/responses',
        ...(usePacked ? { packedCodec: udsPackedCodec } : {}),
      }),
    )
    if (vmId && (out?.transportError === true || Number(out?.status) === 0)) {
      invalidateCodexKernelHealthCache(vmId)
    }
    return out
  }
  try {
    let result = await runOnce(null)
    if (
      isSafeGenerationMismatch(result) &&
      typeof opts.onGenerationMismatch === 'function' &&
      !opts.signal?.aborted &&
      !result.committed
    ) {
      const refreshed = await opts.onGenerationMismatch({
        accountRef: vmId,
        result,
      })
      const nextGen = Number(refreshed?.envGeneration ?? refreshed?.env_generation ?? 0)
      if (nextGen > 0 && !opts.signal?.aborted) {
        result = await runOnce({
          ref: refreshed?.ref || vmId,
          env_generation: nextGen,
          ...(refreshed?.installationId ? { installationId: refreshed.installationId } : {}),
          ...(refreshed?.telemetryRuntime !== undefined ? { telemetryRuntime: refreshed.telemetryRuntime } : {}),
        })
      }
    }
    return result
  } finally {
    release?.()
  }
}

export async function callCodexKernel(opts = {}) {
  return dispatchCodexHop(callGoWorker, opts)
}

export async function streamCodexKernel(opts = {}) {
  return dispatchCodexHop(streamGoWorker, opts)
}

export async function interruptCodexKernel(exec, opts = {}) {
  return interruptWorker(withCodexKernelExec(exec), opts)
}

export async function describeCodexKernel(target, { timeoutMs = 2000, signal } = {}) {
  const res = await codexUdsRequest(target, {
    method: 'GET',
    requestPath: '/internal/v1/describe',
    timeoutMs,
    maxResponseBytes: 1024 * 1024,
    signal,
    parseMode: 'json',
  })
  if (res.ok) recordSocketCapabilities(target, res)
  return res
}

export async function codexKernelDescribe(exec, opts = {}) {
  return describeCodexKernel(withCodexKernelExec(exec), opts)
}

export async function healthCodexKernel(target, { timeoutMs = 3000, signal } = {}) {
  const res = await codexUdsRequest(target, {
    method: 'GET',
    requestPath: '/internal/health',
    timeoutMs,
    maxResponseBytes: 1024 * 1024,
    signal,
    parseMode: 'json',
    allowEmpty: false,
    requireExplicitOk: true,
  })
  if (res.ok) recordSocketCapabilities(target, res)
  return { ...res, source: 'codex-kernel' }
}

export async function codexKernelHealth(exec, opts = {}) {
  const mapped = withCodexKernelExec(exec)
  const health = await workerHealth(mapped, opts)
  recordSocketCapabilities(mapped, health)
  if (health?.source) {
    return { ...health, source: String(health.source).replace(/go-worker/g, 'codex-kernel') }
  }
  return health
}

export async function listSharedCodexAccounts(target, { timeoutMs = 5000, signal } = {}) {
  return codexUdsRequest(target, {
    method: 'GET',
    requestPath: '/internal/v1/accounts',
    timeoutMs,
    signal,
    parseMode: 'json',
  })
}

export async function getSharedCodexAccountHealth(target, ref, { timeoutMs = 5000, signal } = {}) {
  const accountRef = String(ref || '').trim()
  if (!accountRef) {
    return { ok: false, status: 400, code: 'invalid_request', error: 'account ref is required', upstreamSent: '0' }
  }
  return codexUdsRequest(target, {
    method: 'GET',
    requestPath: `/internal/v1/accounts/${encodeURIComponent(accountRef)}/health`,
    timeoutMs,
    signal,
    parseMode: 'json',
    allowEmpty: false,
  })
}

export async function reconcileCodexAccounts(target, payload = {}, { timeoutMs = 15_000, signal } = {}) {
  const accounts = Array.isArray(payload) ? payload : Array.isArray(payload?.accounts) ? payload.accounts : null
  if (!accounts) {
    return { ok: false, status: 400, code: 'invalid_request', error: 'accounts array is required', upstreamSent: '0' }
  }
  const body = {
    accounts,
    ...(payload?.expected_registry_revision != null
      ? { expected_registry_revision: String(payload.expected_registry_revision) }
      : {}),
  }
  return codexUdsRequest(target, {
    method: 'POST',
    requestPath: '/internal/v1/accounts/reconcile',
    body,
    timeoutMs,
    signal,
    parseMode: 'json',
  })
}

export async function upsertCodexAccount(target, ref, payload = {}, { timeoutMs = 5000, signal } = {}) {
  const accountRef = String(ref || payload?.ref || '').trim()
  if (!accountRef) {
    return { ok: false, status: 400, code: 'invalid_request', error: 'account ref is required', upstreamSent: '0' }
  }
  const res = await codexUdsRequest(target, {
    method: 'PUT',
    requestPath: `/internal/v1/accounts/${encodeURIComponent(accountRef)}`,
    body: { ...payload, ref: accountRef },
    timeoutMs,
    signal,
    parseMode: 'json',
  })
  return { ...res, created: res.ok && res.status === 201 }
}

export async function deleteCodexAccount(target, ref, opts = {}) {
  const accountRef = String(ref || '').trim()
  if (!accountRef) {
    return { ok: false, status: 400, code: 'invalid_request', error: 'account ref is required', upstreamSent: '0' }
  }
  const envGeneration = Number(opts.env_generation ?? opts.envGeneration ?? 0)
  if (!(envGeneration >= 1)) {
    return {
      ok: false,
      status: 400,
      code: 'invalid_request',
      error: 'env_generation >= 1 is required',
      upstreamSent: '0',
    }
  }
  const forceQuery = opts.force === true ? '?force=1' : ''
  return codexUdsRequest(target, {
    method: 'DELETE',
    requestPath: `/internal/v1/accounts/${encodeURIComponent(accountRef)}${forceQuery}`,
    body: { env_generation: envGeneration },
    timeoutMs: opts.timeoutMs ?? 5000,
    signal: opts.signal,
    parseMode: 'json',
  })
}

// kin-codex-kernel ABI 2 (`crates/credentials/src/stored.rs:8,387-403` & `docs/ABI2.md:71`)
// stores and validates `credential.expires_at` as a Unix epoch MILLISECONDS integer (i64/u64),
// matching vm2api; string values (e.g. ISO-8601) are rejected with HTTP 400 `invalid_request`.
function normalizeCredentialExpiresAtMs(raw) {
  if (raw == null || raw === '') return undefined
  if (raw instanceof Date) {
    const ms = raw.getTime()
    return Number.isFinite(ms) && ms > 0 ? Math.trunc(ms) : undefined
  }
  if (typeof raw === 'number') {
    if (!Number.isFinite(raw) || raw <= 0) return undefined
    return raw > 1e11 ? Math.trunc(raw) : Math.trunc(raw * 1000)
  }
  if (typeof raw === 'string') {
    const trimmed = raw.trim()
    if (!trimmed) return undefined
    if (/^\d+(\.\d+)?$/.test(trimmed)) {
      const n = Number(trimmed)
      if (!Number.isFinite(n) || n <= 0) return undefined
      return n > 1e11 ? Math.trunc(n) : Math.trunc(n * 1000)
    }
    const ms = Date.parse(trimmed)
    return Number.isFinite(ms) && ms > 0 ? Math.trunc(ms) : undefined
  }
  return undefined
}

const CREDENTIAL_IMPORT_MAX_ATTEMPTS = 3

function normalizeExpectedCredentialGeneration(raw) {
  if (raw === undefined || raw === null) return null
  if (typeof raw === 'string' && raw.trim() === '') return null
  const value = Number(raw)
  if (!Number.isInteger(value) || value < 0) return null
  return value
}

export async function importCodexAccountCredential(target, ref, payload = {}, { timeoutMs = 10_000, signal } = {}) {
  const accountRef = String(ref || '').trim()
  if (!accountRef) {
    return { ok: false, status: 400, code: 'invalid_request', error: 'account ref is required', upstreamSent: '0' }
  }
  const envGeneration = Number(payload?.env_generation ?? payload?.envGeneration ?? 0)
  if (!(envGeneration >= 1)) {
    return {
      ok: false,
      status: 400,
      code: 'invalid_request',
      error: 'env_generation >= 1 is required for credential import',
      upstreamSent: '0',
    }
  }
  if (!payload?.credential || typeof payload.credential !== 'object' || Array.isArray(payload.credential)) {
    return {
      ok: false,
      status: 400,
      code: 'invalid_request',
      error: 'credential object is required',
      upstreamSent: '0',
    }
  }
  const explicitRaw = payload.expected_credential_generation ?? payload.expectedCredentialGeneration
  const hasExplicitGen = explicitRaw !== undefined && explicitRaw !== null
  let explicitGen = null
  if (hasExplicitGen) {
    explicitGen = normalizeExpectedCredentialGeneration(explicitRaw)
    if (explicitGen === null) {
      return {
        ok: false,
        status: 400,
        code: 'invalid_request',
        error: 'expected_credential_generation must be a non-negative integer',
        upstreamSent: '0',
      }
    }
  }
  const credential = { ...payload.credential }
  if ('expires_at' in credential) {
    const normalizedExpMs = normalizeCredentialExpiresAtMs(credential.expires_at)
    if (normalizedExpMs !== undefined) credential.expires_at = normalizedExpMs
    else delete credential.expires_at
  }
  const requestPath = `/internal/v1/accounts/${encodeURIComponent(accountRef)}/credential`
  if (hasExplicitGen) {
    return codexUdsRequest(target, {
      method: 'PUT',
      requestPath,
      body: {
        env_generation: envGeneration,
        credential,
        expected_credential_generation: explicitGen,
      },
      timeoutMs,
      signal,
      parseMode: 'json',
    })
  }
  let lastResult = null
  for (let attempt = 0; attempt < CREDENTIAL_IMPORT_MAX_ATTEMPTS; attempt += 1) {
    if (signal?.aborted) {
      return (
        lastResult || {
          ok: false,
          status: 0,
          code: 'ABORT_ERR',
          error: 'The operation was aborted',
          upstreamSent: '0',
        }
      )
    }
    const health = await getSharedCodexAccountHealth(target, accountRef, { timeoutMs, signal })
    // `health.ok` is the kernel's own account-health flag (the JSON body is spread over the transport
    // result): it is false for an account with no credential yet or one that needs re-auth, which is
    // exactly when a credential gets imported. Only the HTTP status says whether the kernel answered.
    if (!(health?.status >= 200 && health.status < 300)) {
      return health
    }
    // No credential file yet: the kernel sends `credential_generation: null` (the key is present) and compares
    // an import against generation 0. A response without the key at all is not that, and stays an error.
    const currentGen =
      health.credential_generation === null ? 0 : normalizeExpectedCredentialGeneration(health.credential_generation)
    if (currentGen === null) {
      return {
        ok: false,
        status: 502,
        code: 'invalid_health_response',
        error: 'codex kernel health response missing valid credential_generation',
        upstreamSent: health.upstreamSent || '0',
      }
    }
    const res = await codexUdsRequest(target, {
      method: 'PUT',
      requestPath,
      body: {
        env_generation: envGeneration,
        credential,
        expected_credential_generation: currentGen,
      },
      timeoutMs,
      signal,
      parseMode: 'json',
    })
    if (res?.ok) return res
    lastResult = res
    if (res?.status === 409 && res?.code === 'generation_conflict' && !signal?.aborted) {
      continue
    }
    return res
  }
  return lastResult
}

export async function refreshCodexAccountCredential(target, ref, payload = {}, { timeoutMs = 60_000, signal } = {}) {
  const accountRef = String(ref || '').trim()
  if (!accountRef) {
    return { ok: false, status: 400, code: 'invalid_request', error: 'account ref is required', upstreamSent: '0' }
  }
  const envGeneration = Number(payload?.env_generation ?? payload?.envGeneration ?? 0)
  if (!(envGeneration >= 1)) {
    return {
      ok: false,
      status: 400,
      code: 'invalid_request',
      error: 'env_generation >= 1 is required for ops/refresh',
      upstreamSent: '0',
    }
  }
  const res = await codexUdsRequest(target, {
    method: 'POST',
    requestPath: `/internal/v1/accounts/${encodeURIComponent(accountRef)}/ops/refresh`,
    body: { env_generation: envGeneration },
    timeoutMs,
    signal,
    parseMode: 'json',
  })
  const reauthRequired = !res.ok && res.status === 401 && res.code === 'reauth_required'
  return {
    ...res,
    reauthRequired,
    ...(reauthRequired ? { grantDead: true } : {}),
  }
}

export async function callCodexAccountOp(target, ref, op, body = null, opts = {}) {
  const accountRef = String(ref || '').trim()
  const opName = String(op || '').trim()
  if (!accountRef) {
    return { ok: false, status: 400, code: 'invalid_request', error: 'account ref is required', upstreamSent: '0' }
  }
  if (!SUPPORTED_ACCOUNT_OPS.has(opName)) {
    return {
      ok: false,
      status: 400,
      code: 'invalid_request',
      error: `unsupported account op: ${opName}`,
      upstreamSent: '0',
    }
  }
  const envGeneration = Number(opts.env_generation ?? opts.envGeneration ?? 0)
  if (!(envGeneration >= 1)) {
    return {
      ok: false,
      status: 400,
      code: 'invalid_request',
      error: 'env_generation >= 1 is required for account op',
      upstreamSent: '0',
    }
  }
  // Account operations bypass the regular response stream's admission lease.
  const release = acquireCodexKernelInFlight(accountRef)
  try {
    return await dispatchAccountOp(target, accountRef, opName, body, opts, envGeneration)
  } finally {
    release()
  }
}

async function dispatchAccountOp(target, accountRef, opName, body, opts, envGeneration) {
  const isImageOp = opName === 'images_generate' || opName === 'images_edit'
  const requestBody = {
    env_generation: envGeneration,
    ...(opts.requestId || opts.request_id ? { request_id: String(opts.requestId || opts.request_id) } : {}),
    ...(body != null ? { body } : {}),
    ...(opts.headers && typeof opts.headers === 'object' ? { headers: opts.headers } : {}),
  }
  const res = await codexUdsRequest(target, {
    method: 'POST',
    requestPath: `/internal/v1/accounts/${encodeURIComponent(accountRef)}/ops/${encodeURIComponent(opName)}`,
    body: requestBody,
    timeoutMs: opts.timeoutMs ?? (isImageOp ? 180_000 : 60_000),
    maxResponseBytes: isImageOp ? IMAGE_OP_MAX_RESPONSE_BYTES : OP_MAX_RESPONSE_BYTES,
    signal: opts.signal,
    parseMode: 'raw',
  })
  const reauthRequired = !res.ok && res.status === 401 && res.code === 'reauth_required'
  return {
    ...res,
    reauthRequired,
    ...(reauthRequired ? { grantDead: true } : {}),
  }
}
