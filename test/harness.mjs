/**
 * Spawn src/server.mjs against a temp PROJECT with the in-process
 * Anthropic mock (KIN_CRS_MOCK=1). No CLI, no network.
 */
import { spawn } from 'node:child_process'
import fs from 'node:fs'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { createRequire } from 'node:module'
import { createPgTestSchema, dropPgTestSchema, getTestPgUrl, getTestRedisUrl } from './lib/pg-test-db.mjs'

const _projectPgSchemas = new Map()
let _schemaCleanupArmed = false

function armProjectSchemaCleanup() {
  if (_schemaCleanupArmed) return
  _schemaCleanupArmed = true
  process.on('beforeExit', () => {
    if (_projectPgSchemas.size === 0) return
    const pending = [..._projectPgSchemas.values()]
    _projectPgSchemas.clear()
    Promise.all(pending.map((s) => dropPgTestSchema(s.schema, { baseUrl: s.baseUrl }).catch(() => {}))).catch(() => {})
  })
}

export async function dropGatewayPgSchemas() {
  const pending = [..._projectPgSchemas.values()]
  _projectPgSchemas.clear()
  await Promise.all(pending.map((s) => dropPgTestSchema(s.schema, { baseUrl: s.baseUrl }).catch(() => {})))
}

const __dirname = path.dirname(fileURLToPath(import.meta.url))
export const GATEWAY_ROOT = path.resolve(__dirname, '../src')
export const REPO_ROOT = path.resolve(__dirname, '..')
export const TEST_API_KEY = 'sk-kin-test-sim-001'

export function pickFreePort() {
  return new Promise((resolve, reject) => {
    const s = net.createServer()
    s.on('error', reject)
    s.listen(0, '127.0.0.1', () => {
      const port = s.address().port
      s.close((err) => (err ? reject(err) : resolve(port)))
    })
  })
}

export function seedVm({ project, id = 'vm-sim-01', oauth = true } = {}) {
  const vms = path.join(project, 'vms')
  fs.mkdirSync(path.join(vms, id, 'cli-home', '.claude'), { recursive: true })
  const rec = {
    id,
    name: 'sim-01',
    status: 'running',
    schedulable: true,
    timezone: 'UTC',
    locale: 'en_US.UTF-8',
    claude_code_version: '2.1.233',
    seed_policy: { telemetry_disabled: true },
    fingerprint: { device_id: 'dev-sim-01', session_id: 'sess-sim-01', machineID: 'mid-sim-01' },
    policy: { maxConcurrency: 16, weight: 1 },
    proxy_cli_enabled: true,
    proxy: { id: `proxy-${id}`, url: 'socks5h://127.0.0.1:19080', host: '127.0.0.1', port: 19080 },
    runtime: {
      worker: 'go',
      worker_socket: path.join(vms, id, 'run', 'worker.sock'),
      worker_run_dir: path.join(vms, id, 'run'),
      worker_token_file: path.join(vms, id, 'run', 'internal.token'),
    },
    claude: oauth
      ? {
          access_token: 'sk-ant-oat01-FAKE-SEED',
          refresh_token: 'sk-ant-ort01-FAKE-SEED',
          expires_at: Math.floor(Date.now() / 1000) + 8 * 3600,
          email: 'seed@kin.test',
          account_uuid: 'acct-seed',
          org_uuid: 'org-seed',
          source: 'test-seed',
        }
      : {},
  }
  fs.writeFileSync(path.join(vms, `${id}.json`), JSON.stringify(rec, null, 2))
  fs.writeFileSync(path.join(vms, 'active.json'), JSON.stringify({ active_vm: id }, null, 2))
  return rec
}

export async function startGateway(opts = {}, portRetries = 2) {
  const project = opts.project || fs.mkdtempSync(path.join(os.tmpdir(), 'kin-sim-'))
  const captures = path.join(project, 'captures')
  const dataDir = path.join(project, 'data')
  fs.mkdirSync(captures, { recursive: true })
  fs.mkdirSync(dataDir, { recursive: true })
  if (!fs.existsSync(path.join(project, 'vms', 'active.json'))) {
    seedVm({ project, oauth: opts.oauth !== false })
  }
  const routingFile = path.join(project, 'config', 'routing.json')
  if (!fs.existsSync(routingFile)) {
    fs.mkdirSync(path.dirname(routingFile), { recursive: true })
    fs.copyFileSync(path.join(GATEWAY_ROOT, 'config', 'routing.json'), routingFile)
  }
  const port = opts.port || (await pickFreePort())
  const traceFile = opts.traceFile || path.join(project, 'mock-trace.json')
  const wantPg =
    Boolean(getTestPgUrl()) &&
    opts.env?.VM2API_DB_DRIVER !== 'sqlite' &&
    !opts.env?.DATABASE_URL &&
    !opts.env?.VM2API_DATABASE_URL
  let pgTest = null
  if (wantPg) {
    pgTest = _projectPgSchemas.get(project) || null
    if (!pgTest) {
      pgTest = await createPgTestSchema({ prefix: 'e2e' })
      _projectPgSchemas.set(project, pgTest)
      armProjectSchemaCleanup()
    }
  }
  const testRedisUrl = getTestRedisUrl()
  const env = {
    ...process.env,
    KIN_API_KEY: opts.apiKey || TEST_API_KEY,
    KIN_ADMIN_USER: 'admin',
    KIN_ADMIN_PASSWORD: 'testpass',
    PORT: String(port),
    HOST: '127.0.0.1',
    PUBLIC_HOST: '127.0.0.1',
    PUBLIC_SCHEME: 'http',
    PUBLIC_BASE_URL: `http://127.0.0.1:${port}`,
    KIN_PROJECT_ROOT: project,
    KIN_CAPTURES_DIR: captures,
    KIN_DATA_DIR: dataDir,
    KIN_ROUTING_FILE: routingFile,
    KIN_FAKE_SESSION_OAUTH: '1',
    KIN_DIFF_CAPTURE: opts.diffCapture ?? '0',
    KIN_UPSTREAM_TIMEOUT: String(opts.timeoutMs ?? 8000),
    KIN_MOCK_SCENARIO: opts.scenario || 'text',
    KIN_MOCK_TRACE_FILE: traceFile,
    KIN_MOCK_TEXT: opts.mockText || 'pong',
    KIN_KERNEL_BIN: process.env.KIN_KERNEL_BIN || path.join(REPO_ROOT, 'bin', 'kin-kernel'),
    KIN_CRS_MOCK: '1',
    // No Gemini host runs beside a test gateway: fail its calls at once instead of retrying ~2s each.
    KIN_GEMINI_HOST_CONNECT_RETRY_MS: 'none',
    ...(pgTest
      ? {
          VM2API_DB_DRIVER: 'postgres',
          DATABASE_URL: pgTest.schemaUrl,
          VM2API_DASHBOARD_AGGREGATOR_DISABLED: '1',
        }
      : {}),
    ...(pgTest && testRedisUrl && !opts.env?.REDIS_URL
      ? {
          REDIS_URL: testRedisUrl,
          VM2API_REDIS_KEY_PREFIX: `${pgTest.schema}:`,
        }
      : {}),
  }
  if (opts.env) Object.assign(env, opts.env)

  const child = spawn(process.execPath, [path.join(GATEWAY_ROOT, 'server.mjs')], {
    env,
    cwd: GATEWAY_ROOT,
    stdio: ['ignore', 'pipe', 'pipe'],
  })
  let stdout = ''
  let stderr = ''
  child.stdout.on('data', (d) => {
    stdout += d.toString()
  })
  child.stderr.on('data', (d) => {
    stderr += d.toString()
  })

  const baseUrl = `http://127.0.0.1:${port}`
  const deadline = Date.now() + (opts.readyMs || (pgTest ? 20000 : 8000))
  const portCollision = () => stderr.includes(`listen EADDRINUSE: address already in use 127.0.0.1:${port}`)
  let ready = false
  while (Date.now() < deadline) {
    await new Promise((r) => setTimeout(r, 50))
    if (portCollision() || child.exitCode != null || child.signalCode != null) break
    // A different server can answer /health if the port was claimed between selection and bind.
    if (!stdout.includes('"event":"vm2api-started"')) continue
    try {
      const r = await fetch(`${baseUrl}/health`)
      if (r.ok) {
        ready = true
        break
      }
    } catch {}
  }
  if (!ready) {
    if (child.exitCode == null && child.signalCode == null) {
      const exited = new Promise((resolve) => child.once('exit', resolve))
      if (child.kill('SIGKILL')) await exited
    }
    if (!opts.port && opts.env?.PORT == null && portRetries > 0 && portCollision()) {
      return startGateway({ ...opts, project }, portRetries - 1)
    }
    // A running gateway may still own this project's schema. The project cleanup hook drops it.
    throw new Error(`gateway failed to start\nstdout:\n${stdout}\nstderr:\n${stderr}`)
  }

  let stopped = false
  return {
    baseUrl,
    port,
    project,
    traceFile,
    apiKey: env.KIN_API_KEY,
    dbEngine: pgTest ? 'postgres' : 'sqlite',
    pgSchema: pgTest?.schema || null,
    pgUrl: pgTest?.schemaUrl || null,
    child,
    stdout: () => stdout,
    stderr: () => stderr,
    async stop({ dropSchema = false } = {}) {
      if (stopped) return
      stopped = true
      if (child.exitCode == null) {
        child.kill('SIGTERM')
        await new Promise((r) => setTimeout(r, 150))
        if (child.exitCode == null) child.kill('SIGKILL')
      }
      if (dropSchema && pgTest) {
        _projectPgSchemas.delete(project)
        await dropPgTestSchema(pgTest.schema, { baseUrl: pgTest.baseUrl }).catch(() => {})
      }
    },
  }
}

export async function api(gw, method, urlPath, { body, headers, stream } = {}) {
  const h = {
    authorization: `Bearer ${gw.apiKey}`,
    ...(body != null ? { 'content-type': 'application/json' } : {}),
    ...(headers || {}),
  }
  const res = await fetch(gw.baseUrl + urlPath, {
    method,
    headers: h,
    body: body != null ? JSON.stringify(body) : undefined,
  })
  const text = await res.text()
  let json = null
  try {
    json = JSON.parse(text)
  } catch {}
  return { status: res.status, headers: res.headers, text, json }
}

// The response can finish before the PostgreSQL write-behind queue is flushed.
// Retry only a read with a known pending result; surface other failures immediately.
export async function waitForPanelRead(gw, urlPath, pending, timeoutMs = 5000) {
  const deadline = Date.now() + timeoutMs
  for (;;) {
    const result = await api(gw, 'GET', urlPath)
    if (!pending(result) || Date.now() >= deadline) return result
    await new Promise((resolve) => setTimeout(resolve, 50))
  }
}

export function waitForSummaryLogs(gw, ids, limit = 10) {
  return waitForPanelRead(
    gw,
    `/api/panel/request-logs?mode=normal&limit=${limit}`,
    ({ status, json }) =>
      status === 200 &&
      Array.isArray(json?.items) &&
      ids.some((id) => !json.items.some((row) => row.request_id === id)),
  )
}

export function readTrace(gw) {
  try {
    return JSON.parse(fs.readFileSync(gw.traceFile, 'utf8'))
  } catch {
    return null
  }
}

// The mock records the worker input. The kernel renders the official system
// from prompt_spec; caller instructions already travel in the first user turn.
export function callerReminder(trace) {
  const blocks = trace?.body?.messages?.[0]?.content
  if (!Array.isArray(blocks)) return null
  return blocks.find((b) => b?.type === 'text' && b.text.startsWith('<system-reminder>'))?.text ?? null
}

/** Snapshot then unlink so the next hop writes a fresh trace. */
export function takeTrace(gw) {
  const t = readTrace(gw)
  try {
    fs.unlinkSync(gw.traceFile)
  } catch {}
  return t
}

export function listCaptures(gw) {
  const dir = path.join(gw.project, 'captures')
  if (!fs.existsSync(dir)) return []
  const walk = (d) => {
    const out = []
    for (const name of fs.readdirSync(d)) {
      const p = path.join(d, name)
      const st = fs.statSync(p)
      if (st.isDirectory()) out.push(...walk(p))
      else if (name.endsWith('.json')) {
        try {
          out.push(JSON.parse(fs.readFileSync(p, 'utf8')))
        } catch {}
      }
    }
    return out
  }
  return walk(dir)
}

export function latestHopMeta(gw) {
  const caps = listCaptures(gw).filter((c) => c.hop_meta)
  return caps.length ? caps[caps.length - 1].hop_meta : null
}

export function requireNoFetch() {
  // unused helper kept for tests that want a local assert hook
  return createRequire(import.meta.url)
}
