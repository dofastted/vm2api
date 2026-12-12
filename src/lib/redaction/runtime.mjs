import { spawn } from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createRedactionClient } from './client.mjs'
import { normalizeRedaction } from './policy.mjs'
import { maxRequestBytes } from '../core/config.mjs'

const disabled = {
  enabled: false,
  ready: true,
  policy: null,
  error: null,
}

let state = disabled
let boot = null

function unavailable(message, code = 'redaction_unavailable', status = 503) {
  const error = new Error(message)
  error.status = status
  error.code = code
  return error
}

export function redactionStatus() {
  return {
    enabled: state.enabled === true,
    ready: state.ready === true,
    error: state.error || null,
  }
}

export function publishRedactionForTests(next) {
  state = next || disabled
  boot = null
}

function policyView(policy) {
  return {
    secrets: policy.secrets,
    personal: policy.personal,
    words: policy.words,
    wordsAnyCase: policy.wordsAnyCase === true,
    rules: policy.rules,
    kinds: policy.kinds || {},
    allow: policy.allow || [],
  }
}

async function waitForFile(file, timeoutMs = 3000, child = null) {
  const started = Date.now()
  while (Date.now() - started < timeoutMs) {
    try {
      const text = fs.readFileSync(file, 'utf8').trim()
      if (text) return text
    } catch {}
    if (child && (child.exitCode !== null || child.signalCode !== null)) {
      throw unavailable('redaction helper exited before publishing a capability')
    }
    await new Promise((resolve) => setTimeout(resolve, 20))
  }
  throw unavailable('redaction helper did not publish a capability')
}

function sanitizeColor(raw) {
  const s = String(raw || '').trim()
  return /^[a-z0-9_-]+$/i.test(s) ? s : ''
}

const SUN_PATH_LIMIT = process.platform === 'darwin' ? 103 : 107

function resolveUnixSocketPath(defaultSocket, suffix) {
  if (process.platform === 'win32' || Buffer.byteLength(defaultSocket) <= SUN_PATH_LIMIT) {
    return defaultSocket
  }
  const uid = typeof process.getuid === 'function' ? process.getuid() : 'u'
  const hash = crypto.createHash('sha256').update(path.resolve(defaultSocket)).digest('hex').slice(0, 12)
  return path.join('/tmp', `kr-${uid}`, `${hash}${suffix}.sock`)
}

function ensurePrivateDir(dir) {
  fs.mkdirSync(dir, { recursive: true, mode: 0o700 })
  const st = fs.lstatSync(dir)
  if (st.isSymbolicLink() || !st.isDirectory()) {
    throw unavailable('redaction runtime directory is not a real directory')
  }
  if (typeof process.getuid === 'function' && st.uid !== process.getuid()) {
    throw unavailable('redaction runtime directory owner mismatch')
  }
}

export function redactionPaths(options = {}) {
  const project = options.projectRoot || options?.paths?.project || ''
  const fallbackDataDir = process.env.KIN_DATA_DIR || path.join(process.env.KIN_PROJECT_ROOT || os.tmpdir(), 'data')
  const dataDir = options.dataDir || options?.paths?.data || (project ? path.join(project, 'data') : fallbackDataDir)
  const directory = options.directory || path.join(dataDir, 'redact')
  const color = sanitizeColor(options.color ?? process.env.KIN_BG_COLOR ?? process.env.BG_COLOR ?? '')
  const suffix = color ? `-${color}` : ''
  const binName = process.platform === 'win32' ? 'kin-redact.exe' : 'kin-redact'
  const bundled = path.join(project, 'bin', binName)
  const imageBin = project ? path.join(project, 'image-bin', binName) : ''
  let binPath = ''
  if (options.binPath) {
    binPath = options.binPath
  } else {
    const envBin = String(process.env.KIN_REDACT_BIN || '').trim()
    const preferImageBin =
      Boolean(color || process.env.KIN_STANDBY === '1') &&
      (!envBin || (project && envBin === bundled)) &&
      Boolean(imageBin && fs.existsSync(imageBin))
    if (preferImageBin) {
      binPath = imageBin
    } else {
      const candidate = envBin || (fs.existsSync(bundled) ? bundled : '')
      binPath =
        candidate && fs.existsSync(candidate) ? candidate : imageBin && fs.existsSync(imageBin) ? imageBin : candidate
    }
  }
  return {
    directory,
    socketPath:
      options.socketPath ||
      process.env.KIN_REDACT_SOCK ||
      resolveUnixSocketPath(path.join(directory, `kin-redact${suffix}.sock`), suffix),
    capabilityFile:
      options.capabilityFile || process.env.KIN_REDACT_CAP_FILE || path.join(directory, `capability${suffix}`),
    keyFile: options.keyFile || process.env.KIN_REDACT_KEY_FILE || path.join(directory, 'redact.key'),
    binPath,
  }
}

function startHelper({ bin, socketPath, keyFile, capabilityFile }) {
  for (const dir of new Set([path.dirname(socketPath), path.dirname(keyFile), path.dirname(capabilityFile)])) {
    ensurePrivateDir(dir)
  }
  for (const file of [socketPath, capabilityFile]) {
    try {
      fs.rmSync(file, { force: true })
    } catch {}
  }
  const child = spawn(bin, ['-sock', socketPath, '-key', keyFile, '-capability', capabilityFile], {
    stdio: 'ignore',
  })
  child._kinSocketPath = socketPath
  child.once('error', () => {})
  return { child, sock: socketPath, capabilityFile }
}

async function stopChild(child) {
  if (!child || child.exitCode !== null || child.signalCode !== null) return
  const closed = new Promise((resolve) => {
    child.once('close', resolve)
    child.once('error', resolve)
  })
  try {
    child.kill()
  } catch {
    return
  }
  let timer
  await Promise.race([
    closed,
    new Promise((resolve) => {
      timer = setTimeout(resolve, 1000)
      timer.unref?.()
    }),
  ])
  clearTimeout(timer)
  if (child.exitCode === null && child.signalCode === null) {
    try {
      child.kill('SIGKILL')
    } catch {}
    await Promise.race([
      closed,
      new Promise((resolve) => {
        timer = setTimeout(resolve, 500)
        timer.unref?.()
      }),
    ])
    clearTimeout(timer)
  }
  const sock = child._kinSocketPath
  if (sock) {
    try {
      fs.rmSync(sock, { force: true })
    } catch {}
    if (sock.startsWith('/tmp/kr-')) {
      try {
        fs.rmdirSync(path.dirname(sock))
      } catch {}
    }
  }
}

export async function stopRedaction() {
  if (boot) {
    try {
      await boot
    } catch {}
  }
  const child = state.child
  state = state.policy ? { ...disabled, policy: state.policy } : disabled
  await stopChild(child)
}

export async function ensureRedaction(routing, options = {}) {
  let policy
  try {
    policy = normalizeRedaction(routing?.redaction)
  } catch (error) {
    state = {
      enabled: true,
      ready: false,
      policy: null,
      child: state.child || null,
      error: error.code || 'invalid_redaction_config',
    }
    throw error
  }
  if (!policy.enabled) {
    await stopChild(state.child)
    state = { ...disabled, policy }
    return state
  }
  const maxBodyBytes = maxRequestBytes(routing)
  if (state.ready && state.enabled && JSON.stringify(state.policy) === JSON.stringify(policy) && state.client) {
    state = { ...state, maxBodyBytes }
    return state
  }
  if (!boot) {
    const previousChild = state.child
    boot = (async () => {
      await stopChild(previousChild)
      return bootHelper(policy, options)
    })().finally(() => {
      boot = null
    })
  }
  const ready = await boot
  state = { ...ready, maxBodyBytes }
  return state
}

async function bootHelper(policy, options = {}) {
  const paths = redactionPaths(options)
  const bin = paths.binPath
  if (!bin || !fs.existsSync(bin)) {
    state = { enabled: true, ready: false, policy, client: null, child: null, error: 'redaction_unavailable' }
    throw unavailable('redaction helper is not installed')
  }
  const helper = startHelper({
    bin,
    socketPath: paths.socketPath,
    keyFile: paths.keyFile,
    capabilityFile: paths.capabilityFile,
  })
  try {
    const capability = await waitForFile(helper.capabilityFile, 3000, helper.child)
    const client = createRedactionClient({ socketPath: helper.sock, capability })
    const health = await client.health()
    if (JSON.parse(health.body)?.request_body_limit !== true) {
      throw unavailable('redaction helper must be rebuilt to support configurable body limits')
    }
    await client.validate({ policy: policyView(policy) })
    helper.child.once('exit', () => {
      if (state.child === helper.child) {
        state = {
          ...state,
          ready: false,
          client: null,
          child: null,
          error: 'redaction_unavailable',
        }
      }
    })
    state = { enabled: true, ready: true, policy, client, child: helper.child, error: null }
    return state
  } catch (error) {
    await stopChild(helper.child)
    state = {
      enabled: true,
      ready: false,
      policy,
      client: null,
      child: null,
      error: error.code || 'redaction_unavailable',
    }
    throw error.status ? error : unavailable(error.message || 'redaction helper failed')
  }
}

function identityOf(ctx = {}) {
  const principal = String(ctx.principal || ctx.redactionPrincipal || '').trim()
  const session = String(ctx.session || ctx.redactionSession || '').trim()
  if (!principal) throw unavailable('redaction principal is missing')
  return { principal, session }
}

export async function maskJson(value, ctx = {}) {
  if (!state.enabled) return value
  if (!state.ready || !state.client) throw unavailable('redaction helper is not ready')
  const { principal, session } = identityOf(ctx)
  const { body } = await state.client.mask({
    principal,
    session,
    policy: policyView(state.policy),
    body: JSON.stringify(value),
    maxBodyBytes: ctx.maxBodyBytes ?? state.maxBodyBytes,
  })
  return JSON.parse(body)
}

async function restoreJsonText(text, ctx = {}) {
  if (!state.enabled || text == null) return text
  if (!state.ready || !state.client) throw unavailable('redaction helper is not ready')
  const { principal, session } = identityOf(ctx)
  const { body } = await state.client.restore({
    principal,
    session,
    policy: policyView(state.policy),
    body: String(text),
    codec: 'json',
    maxBodyBytes: ctx.maxBodyBytes ?? state.maxBodyBytes,
  })
  return body
}

export async function restoreJsonValue(value, ctx = {}) {
  if (!state.enabled || value == null || typeof value !== 'object') return value
  const text = await restoreJsonText(JSON.stringify(value), ctx)
  return JSON.parse(text)
}

export async function restoreSseLine(line, ctx = {}) {
  if (!state.enabled || typeof line !== 'string' || !line.startsWith('data:')) return line
  const piece = line.slice(5).trim()
  if (!piece || piece === '[DONE]') return line
  const restored = await restoreJsonText(piece, ctx)
  return `data: ${restored}`
}

/** Suffix that can only be the start of a {{R_KIND_<26>}} tag. */
function incompleteTagTail(text) {
  const at = String(text).lastIndexOf('{{')
  if (at < 0) return ''
  const tail = String(text).slice(at)
  if (tail.length > 128 || tail.includes('}}')) return ''
  if (/^\{\{R_[A-Z][A-Z0-9_]{0,23}(?:_[a-z2-7]{0,25})?$/.test(tail)) return tail
  return ''
}

/**
 * Restores one SSE data line. A tag split across two events of the same block
 * and field is held, then prepended to the next event. Other fields keep their own tail.
 */
export function createSseRestorer(ctx) {
  const carry = new Map()
  const restoreTextTails = (value, path) => {
    if (typeof value === 'string') {
      let text = `${carry.get(path) || ''}${value}`
      const tail = incompleteTagTail(text)
      if (tail) {
        carry.set(path, tail)
        text = text.slice(0, -tail.length)
      } else {
        carry.delete(path)
      }
      return text
    }
    if (Array.isArray(value)) return value.map((item, index) => restoreTextTails(item, `${path}[${index}]`))
    if (value && typeof value === 'object') {
      for (const [key, child] of Object.entries(value)) {
        value[key] = restoreTextTails(child, `${path}.${key}`)
      }
    }
    return value
  }
  return {
    async line(line) {
      if (!state.enabled || typeof line !== 'string' || !line.startsWith('data:')) return line
      const piece = line.slice(5).trim()
      if (!piece || piece === '[DONE]') return line
      let event
      try {
        event = JSON.parse(piece)
      } catch {
        return line
      }
      restoreTextTails(event, 'event')
      const restored = await restoreJsonText(JSON.stringify(event), ctx)
      return `data: ${restored}`
    },
  }
}
