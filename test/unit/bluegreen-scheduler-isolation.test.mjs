import assert from 'node:assert/strict'
import { spawn, spawnSync } from 'node:child_process'
import { once } from 'node:events'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'

import { ensureSchedulerToken, SchedulerClient, schedulerPaths } from '../../src/lib/transport/scheduler-client.mjs'
import {
  ensureRedaction,
  maskJson,
  publishRedactionForTests,
  redactionPaths,
  redactionStatus,
  restoreJsonValue,
  stopRedaction,
} from '../../src/lib/redaction/runtime.mjs'

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')
const COMPOSE_BG = path.join(ROOT, 'deploy/bluegreen/compose.bluegreen.yml')
const BG_DEPLOY_SH = path.join(ROOT, 'deploy/bluegreen/bg-deploy.sh')

function parseBluegreenEnvironment(yamlText) {
  const lines = yamlText.split(/\r?\n/)
  const env = {}
  let inEnvironment = false
  let envIndent = -1

  for (const rawLine of lines) {
    const trimmed = rawLine.trim()
    if (!trimmed || trimmed.startsWith('#')) continue
    const indent = rawLine.match(/^ */)[0].length

    if (!inEnvironment) {
      if (trimmed === 'environment:') {
        inEnvironment = true
        envIndent = indent
      }
      continue
    }

    if (indent <= envIndent) break
    const sep = trimmed.indexOf(':')
    assert.ok(sep > 0, `unexpected environment line in compose.bluegreen.yml: ${rawLine}`)
    const key = trimmed.slice(0, sep).trim()
    let val = trimmed.slice(sep + 1).trim()
    if ((val.startsWith('"') && val.endsWith('"')) || (val.startsWith("'") && val.endsWith("'"))) {
      val = val.slice(1, -1)
    }
    env[key] = val
  }

  return env
}

function interpolateComposeValue(template, vars) {
  return template.replace(/\$\{([A-Z0-9_]+)(?::([-?])([^}]*))?\}/g, (_match, name, op, arg) => {
    const val = vars[name]
    if (val !== undefined && val !== '') return String(val)
    if (op === '-') return arg ?? ''
    if (op === '?') throw new Error(`missing required compose var ${name}: ${arg}`)
    return ''
  })
}

function renderColorEnv(rawEnv, color, port, nodeInternalPort = port + 10000) {
  const vars = {
    BG_COLOR: color,
    BG_PORT: String(port),
    BG_NODE_INTERNAL_PORT: String(nodeInternalPort),
    BG_NAME: 'vm2api',
    BG_DRAIN_MS: '3600000',
  }
  const rendered = {}
  for (const [key, template] of Object.entries(rawEnv)) {
    rendered[key] = interpolateComposeValue(template, vars)
  }
  return rendered
}

function withEnv(overrides, fn) {
  const trackedKeys = [
    'KIN_BG_COLOR',
    'BG_COLOR',
    'KIN_SCHEDULER_BIN',
    'KIN_SCHEDULER_SOCK',
    'KIN_SCHEDULER_LISTEN',
    'KIN_SCHEDULER_TOKEN',
    'KIN_SCHEDULER_TOKEN_FILE',
    'KIN_SCHEDULER_CAP_FILE',
    'KIN_GATEWAY_BIN',
    'KIN_REDACT_BIN',
    'KIN_REDACT_SOCK',
    'KIN_REDACT_CAP_FILE',
    'KIN_REDACT_KEY_FILE',
    'KIN_STANDBY',
    'KIN_STANDBY_ACTIVE_FILE',
  ]
  const snapshot = new Map()
  for (const k of trackedKeys) {
    snapshot.set(k, process.env[k])
    delete process.env[k]
  }
  for (const [k, v] of Object.entries(overrides)) {
    if (v === undefined) delete process.env[k]
    else process.env[k] = String(v)
  }
  try {
    return fn()
  } finally {
    for (const [k, prev] of snapshot.entries()) {
      if (prev === undefined) delete process.env[k]
      else process.env[k] = prev
    }
  }
}

test('compose.bluegreen.yml isolates KIN_SCHEDULER_* paths and image-bin per color', () => {
  const rawEnv = parseBluegreenEnvironment(fs.readFileSync(COMPOSE_BG, 'utf8'))

  assert.equal(rawEnv.KIN_BG_COLOR, '${BG_COLOR}')
  assert.equal(rawEnv.KIN_NODE_INTERNAL_PORT, '${BG_NODE_INTERNAL_PORT:?run deploy/bluegreen/bg-deploy.sh}')
  assert.equal(rawEnv.KIN_SCHEDULER_BIN, '/opt/vm2api/image-bin/kin-scheduler')
  assert.equal(rawEnv.KIN_SCHEDULER_SOCK, '/opt/vm2api/data/run/scheduler-${BG_COLOR}.sock')
  assert.equal(rawEnv.KIN_SCHEDULER_TOKEN_FILE, '/opt/vm2api/data/run/scheduler-${BG_COLOR}.token')
  assert.equal(rawEnv.KIN_SCHEDULER_CAP_FILE, '/opt/vm2api/data/run/scheduler-${BG_COLOR}.cap.json')
  // KIN_SCHEDULER_TOKEN overrides the literal secret (not a file path); compose must use *_TOKEN_FILE.
  assert.equal(rawEnv.KIN_SCHEDULER_TOKEN, undefined)
  assert.equal(rawEnv.KIN_GATEWAY_BIN, '/opt/vm2api/image-bin/kin-gateway')
  assert.equal(rawEnv.KIN_REDACT_BIN, '/opt/vm2api/image-bin/kin-redact')
  assert.equal(rawEnv.KIN_REDACT_SOCK, '/opt/vm2api/data/redact/kin-redact-${BG_COLOR}.sock')
  assert.equal(rawEnv.KIN_REDACT_CAP_FILE, '/opt/vm2api/data/redact/capability-${BG_COLOR}')

  const blueEnv = renderColorEnv(rawEnv, 'blue', 8788)
  const greenEnv = renderColorEnv(rawEnv, 'green', 8789)
  assert.equal(blueEnv.KIN_NODE_INTERNAL_PORT, '18788')
  assert.equal(greenEnv.KIN_NODE_INTERNAL_PORT, '18789')
  assert.notEqual(blueEnv.KIN_NODE_INTERNAL_PORT, blueEnv.PORT)
  assert.notEqual(greenEnv.KIN_NODE_INTERNAL_PORT, greenEnv.PORT)
  assert.notEqual(blueEnv.KIN_NODE_INTERNAL_PORT, greenEnv.KIN_NODE_INTERNAL_PORT)
  const containerCfg = { paths: { project: '/opt/vm2api', data: '/opt/vm2api/data' } }

  const bluePaths = withEnv(blueEnv, () => schedulerPaths(containerCfg))
  const greenPaths = withEnv(greenEnv, () => schedulerPaths(containerCfg))

  assert.equal(bluePaths.transport, 'uds')
  assert.equal(greenPaths.transport, 'uds')
  assert.equal(bluePaths.binPath, '/opt/vm2api/image-bin/kin-scheduler')
  assert.equal(greenPaths.binPath, '/opt/vm2api/image-bin/kin-scheduler')
  assert.equal(bluePaths.socketPath, '/opt/vm2api/data/run/scheduler-blue.sock')
  assert.equal(greenPaths.socketPath, '/opt/vm2api/data/run/scheduler-green.sock')
  assert.equal(bluePaths.tokenPath, '/opt/vm2api/data/run/scheduler-blue.token')
  assert.equal(greenPaths.tokenPath, '/opt/vm2api/data/run/scheduler-green.token')
  assert.equal(bluePaths.capFile, '/opt/vm2api/data/run/scheduler-blue.cap.json')
  assert.equal(greenPaths.capFile, '/opt/vm2api/data/run/scheduler-green.cap.json')

  assert.notEqual(bluePaths.socketPath, greenPaths.socketPath)
  assert.notEqual(bluePaths.tokenPath, greenPaths.tokenPath)
  assert.notEqual(bluePaths.capFile, greenPaths.capFile)

  // Verify KIN_BG_COLOR alone derives the exact same per-color paths as explicit KIN_SCHEDULER_* vars.
  if (process.platform !== 'win32') {
    const blueDerived = withEnv(
      { KIN_BG_COLOR: blueEnv.KIN_BG_COLOR, KIN_SCHEDULER_BIN: blueEnv.KIN_SCHEDULER_BIN },
      () => schedulerPaths(containerCfg),
    )
    const greenDerived = withEnv(
      { KIN_BG_COLOR: greenEnv.KIN_BG_COLOR, KIN_SCHEDULER_BIN: greenEnv.KIN_SCHEDULER_BIN },
      () => schedulerPaths(containerCfg),
    )
    assert.deepEqual(blueDerived, bluePaths)
    assert.deepEqual(greenDerived, greenPaths)
  }

  const blueRedact = withEnv(blueEnv, () => redactionPaths(containerCfg))
  const greenRedact = withEnv(greenEnv, () => redactionPaths(containerCfg))
  assert.equal(blueRedact.binPath, '/opt/vm2api/image-bin/kin-redact')
  assert.equal(greenRedact.binPath, '/opt/vm2api/image-bin/kin-redact')
  assert.equal(blueRedact.socketPath, '/opt/vm2api/data/redact/kin-redact-blue.sock')
  assert.equal(greenRedact.socketPath, '/opt/vm2api/data/redact/kin-redact-green.sock')
  assert.equal(blueRedact.capabilityFile, '/opt/vm2api/data/redact/capability-blue')
  assert.equal(greenRedact.capabilityFile, '/opt/vm2api/data/redact/capability-green')
  assert.equal(blueRedact.keyFile, '/opt/vm2api/data/redact/redact.key')
  assert.equal(greenRedact.keyFile, '/opt/vm2api/data/redact/redact.key')

  const blueRedactDerived = withEnv(
    { KIN_BG_COLOR: blueEnv.KIN_BG_COLOR, KIN_REDACT_BIN: blueEnv.KIN_REDACT_BIN },
    () => redactionPaths(containerCfg),
  )
  const greenRedactDerived = withEnv(
    { KIN_BG_COLOR: greenEnv.KIN_BG_COLOR, KIN_REDACT_BIN: greenEnv.KIN_REDACT_BIN },
    () => redactionPaths(containerCfg),
  )
  assert.deepEqual(blueRedactDerived, blueRedact)
  assert.deepEqual(greenRedactDerived, greenRedact)
})

test('standby green SchedulerClient never shares or unlinks active blue leader socket/token/cap files', () => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-bg-sched-'))
  try {
    const rawEnv = parseBluegreenEnvironment(fs.readFileSync(COMPOSE_BG, 'utf8'))
    const remap = (p) => p.replace(/^\/opt\/vm2api\//, `${tmpRoot}/`)
    const remapEnv = (env) => ({
      ...env,
      KIN_STANDBY_ACTIVE_FILE: remap(env.KIN_STANDBY_ACTIVE_FILE),
      KIN_SCHEDULER_SOCK: remap(env.KIN_SCHEDULER_SOCK),
      KIN_SCHEDULER_TOKEN_FILE: remap(env.KIN_SCHEDULER_TOKEN_FILE),
      KIN_SCHEDULER_CAP_FILE: remap(env.KIN_SCHEDULER_CAP_FILE),
    })

    const blueEnv = remapEnv(renderColorEnv(rawEnv, 'blue', 8788))
    const greenEnv = remapEnv(renderColorEnv(rawEnv, 'green', 8789))

    // Blue is active leader with live socket/token/cap artifacts on shared data/run.
    fs.mkdirSync(path.dirname(blueEnv.KIN_STANDBY_ACTIVE_FILE), { recursive: true })
    fs.writeFileSync(blueEnv.KIN_STANDBY_ACTIVE_FILE, '')
    fs.writeFileSync(blueEnv.KIN_SCHEDULER_SOCK, 'blue-live-socket-sentinel')
    fs.writeFileSync(blueEnv.KIN_SCHEDULER_CAP_FILE, '{"pid":1001}')
    const blueToken = ensureSchedulerToken(blueEnv.KIN_SCHEDULER_TOKEN_FILE)

    const blueClient = withEnv(blueEnv, () => new SchedulerClient({ manageProcess: false }))
    const greenClient = withEnv(greenEnv, () => new SchedulerClient({ manageProcess: false }))

    assert.equal(blueClient.role, 'leader')
    assert.equal(greenClient.role, 'standby')
    assert.notEqual(blueClient.paths.socketPath, greenClient.paths.socketPath)
    assert.notEqual(blueClient.paths.tokenPath, greenClient.paths.tokenPath)
    assert.notEqual(blueClient.paths.capFile, greenClient.paths.capFile)

    // Initializing standby green token and replacing green socket/cap must leave blue untouched.
    const greenToken = ensureSchedulerToken(greenClient.paths.tokenPath)
    fs.rmSync(greenClient.paths.socketPath, { force: true })
    fs.rmSync(greenClient.paths.capFile, { force: true })
    fs.writeFileSync(greenClient.paths.socketPath, 'green-standby-socket')
    fs.writeFileSync(greenClient.paths.capFile, '{"pid":2002}')

    assert.notEqual(greenToken, blueToken)
    assert.equal(fs.readFileSync(blueEnv.KIN_SCHEDULER_SOCK, 'utf8'), 'blue-live-socket-sentinel')
    assert.equal(fs.readFileSync(blueEnv.KIN_SCHEDULER_TOKEN_FILE, 'utf8').trim(), blueToken)
    assert.equal(fs.readFileSync(blueEnv.KIN_SCHEDULER_CAP_FILE, 'utf8'), '{"pid":1001}')
  } finally {
    fs.rmSync(tmpRoot, { recursive: true, force: true })
  }
})

test('standby redactionPaths prefers image-bin/kin-redact when Dockerfile default points at unsynced bin/', () => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'bg-r-'))
  try {
    fs.mkdirSync(path.join(tmpRoot, 'bin'), { recursive: true })
    fs.mkdirSync(path.join(tmpRoot, 'image-bin'), { recursive: true })
    const staleBin = path.join(tmpRoot, 'bin', 'kin-redact')
    const freshImageBin = path.join(tmpRoot, 'image-bin', 'kin-redact')
    fs.writeFileSync(staleBin, 'old-release', { mode: 0o755 })
    fs.writeFileSync(freshImageBin, 'new-image', { mode: 0o755 })

    const standbyResolved = withEnv(
      {
        KIN_STANDBY: '1',
        KIN_BG_COLOR: 'green',
        KIN_REDACT_BIN: staleBin,
      },
      () => redactionPaths({ projectRoot: tmpRoot }),
    )
    assert.equal(standbyResolved.binPath, freshImageBin)
    assert.equal(standbyResolved.socketPath, path.join(tmpRoot, 'data', 'redact', 'kin-redact-green.sock'))
    assert.equal(standbyResolved.capabilityFile, path.join(tmpRoot, 'data', 'redact', 'capability-green'))

    const deepRoot = path.join(tmpRoot, 'deep'.repeat(25))
    const deepResolved = withEnv({ KIN_BG_COLOR: 'green' }, () => redactionPaths({ projectRoot: deepRoot }))
    assert.ok(Buffer.byteLength(deepResolved.socketPath) <= (process.platform === 'darwin' ? 103 : 107))
    assert.ok(deepResolved.socketPath.endsWith('-green.sock'))
  } finally {
    fs.rmSync(tmpRoot, { recursive: true, force: true })
  }
})

test('blue/green redaction helpers share redact.key without unlinking each other during overlap or drain exit', async () => {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'bg-rh-'))
  const bin = path.join(tmpRoot, 'image-bin', 'kin-redact')
  fs.mkdirSync(path.dirname(bin), { recursive: true })
  fs.writeFileSync(
    bin,
    `#!${process.execPath}
import crypto from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import path from 'node:path'
const arg = (flag) => process.argv[process.argv.indexOf(flag) + 1]
const sock = arg('-sock')
const keyPath = arg('-key')
const capPath = arg('-capability')
fs.mkdirSync(path.dirname(keyPath), { recursive: true, mode: 0o700 })
if (!fs.existsSync(keyPath)) fs.writeFileSync(keyPath, crypto.randomBytes(32), { mode: 0o600 })
const cap = crypto.randomBytes(16).toString('hex')
const map = new Map()
let seq = 0
const srv = http.createServer((req, res) => {
  if (req.headers['x-kin-redact-capability'] !== cap) {
    res.writeHead(401).end('unauthorized')
    return
  }
  const chunks = []
  req.on('data', (c) => chunks.push(c))
  req.on('end', () => {
    const raw = Buffer.concat(chunks).toString('utf8')
    if (req.url === '/health') {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ protocol: 1, request_body_limit: true }))
      return
    }
    if (req.url === '/v1/validate') {
      res.writeHead(204).end()
      return
    }
    if (req.url === '/v1/mask') {
      const tag = '{{R_WORD_' + (++seq) + '}}'
      const out = raw.replace(/SECRET_[A-Z]+/g, (m) => {
        map.set(tag, m)
        return tag
      })
      res.writeHead(200).end(out)
      return
    }
    if (req.url === '/v1/restore') {
      let out = raw
      for (const [k, v] of map.entries()) out = out.split(k).join(v)
      res.writeHead(200).end(out)
      return
    }
    res.writeHead(404).end()
  })
})
const cleanup = () => {
  srv.close(() => {
    try { fs.rmSync(capPath, { force: true }) } catch {}
    try { fs.rmSync(sock, { force: true }) } catch {}
    process.exit(0)
  })
}
process.on('SIGTERM', cleanup)
process.on('SIGINT', cleanup)
fs.mkdirSync(path.dirname(sock), { recursive: true, mode: 0o700 })
try { fs.rmSync(sock, { force: true }) } catch {}
srv.listen(sock, () => fs.writeFileSync(capPath, cap, { mode: 0o600 }))
`,
    { mode: 0o755 },
  )

  const policy = { enabled: true, secrets: true, personal: false, words: [], rules: [] }
  let blueChild = null
  try {
    publishRedactionForTests(null)
    const bluePaths = redactionPaths({ projectRoot: tmpRoot, color: 'blue' })
    const greenPaths = redactionPaths({ projectRoot: tmpRoot, color: 'green' })
    assert.notEqual(bluePaths.socketPath, greenPaths.socketPath)
    assert.notEqual(bluePaths.capabilityFile, greenPaths.capabilityFile)
    assert.equal(bluePaths.keyFile, greenPaths.keyFile)

    const blueState = await ensureRedaction({ redaction: policy }, { projectRoot: tmpRoot, color: 'blue' })
    blueChild = blueState.child
    const blueClient = blueState.client
    const blueMasked = await blueClient.mask({
      principal: 'key-bg',
      session: 'draining-stream',
      policy,
      body: JSON.stringify({ text: 'hello SECRET_BLUE' }),
    })
    assert.ok(!blueMasked.body.includes('SECRET_BLUE'))

    // Green boots in a separate controller container sharing data/redact while blue drains.
    publishRedactionForTests(null)
    await ensureRedaction({ redaction: policy }, { projectRoot: tmpRoot, color: 'green' })

    assert.equal(fs.existsSync(bluePaths.socketPath), true, 'green boot must not unlink blue socket')
    assert.equal(fs.existsSync(bluePaths.capabilityFile), true, 'green boot must not unlink blue capability')
    assert.equal(fs.readFileSync(bluePaths.keyFile).length, 32)

    const blueRestored = await blueClient.restore({
      principal: 'key-bg',
      session: 'draining-stream',
      policy,
      body: blueMasked.body,
    })
    assert.equal(JSON.parse(blueRestored.body).text, 'hello SECRET_BLUE')

    // Blue finishes draining and its kin-redact exits on SIGTERM (unlinking its own sock/cap).
    const blueClosed = once(blueChild, 'close')
    blueChild.kill('SIGTERM')
    await blueClosed

    assert.equal(fs.existsSync(bluePaths.socketPath), false)
    assert.equal(fs.existsSync(bluePaths.capabilityFile), false)
    assert.equal(fs.existsSync(greenPaths.socketPath), true, 'blue exit must not unlink green socket')

    const liveCtx = { principal: 'key-bg', session: 'live-stream' }
    const greenMasked = await maskJson({ text: 'hello SECRET_GREEN' }, liveCtx)
    assert.ok(!JSON.stringify(greenMasked).includes('SECRET_GREEN'))
    const greenRestored = await restoreJsonValue(greenMasked, liveCtx)
    assert.equal(greenRestored.text, 'hello SECRET_GREEN')

    await stopRedaction()
    assert.equal(fs.existsSync(greenPaths.socketPath), false)
    assert.deepEqual(redactionStatus(), { enabled: false, ready: true, error: null })
  } finally {
    await stopRedaction().catch(() => {})
    if (blueChild && blueChild.exitCode === null && blueChild.signalCode === null) {
      const closed = once(blueChild, 'close')
      blueChild.kill('SIGKILL')
      await closed
    }
    publishRedactionForTests(null)
    fs.rmSync(tmpRoot, { recursive: true, force: true })
  }
})

test('bg-deploy.sh node_internal_port avoids u16 overflow and collisions on 4-digit, 5-digit, and high ports', () => {
  const bgText = fs.readFileSync(BG_DEPLOY_SH, 'utf8')
  const portFnStart = bgText.indexOf('port() {')
  const portFnEnd = bgText.indexOf('cname() {', portFnStart)
  const otherFnMatch = bgText.match(/^other\(\) \{.*\}$/m)
  assert.ok(portFnStart >= 0 && portFnEnd > portFnStart && otherFnMatch, 'node_internal_port helper must exist')
  const snippet = `${otherFnMatch[0]}\n${bgText.slice(portFnStart, portFnEnd)}\n`

  for (const [bluePort, greenPort, expectedBlue, expectedGreen] of [
    [8788, 8789, 18788, 18789],
    [18788, 18789, 28788, 28789],
    [58788, 58789, 48788, 48789],
  ]) {
    const res = spawnSync(
      'bash',
      ['-euo', 'pipefail', '-c', `${snippet}echo "$(node_internal_port blue) $(node_internal_port green)"`],
      {
        encoding: 'utf8',
        env: { ...process.env, BG_BLUE_PORT: String(bluePort), BG_GREEN_PORT: String(greenPort) },
      },
    )
    assert.equal(res.status, 0, res.stderr)
    const [bInternal, gInternal] = res.stdout.trim().split(/\s+/).map(Number)
    assert.equal(bInternal, expectedBlue)
    assert.equal(gInternal, expectedGreen)
    for (const p of [bInternal, gInternal]) {
      assert.ok(p >= 1024 && p <= 65535, `port ${p} must fit valid u16`)
      assert.notEqual(p, bluePort)
      assert.notEqual(p, greenPort)
    }
    assert.notEqual(bInternal, gInternal)
  }
})

test('bg-deploy.sh ready_for_traffic waits until embedded Node stops returning 502 in gateway mode', async () => {
  const bgText = fs.readFileSync(BG_DEPLOY_SH, 'utf8')
  const portFn = bgText.match(/^port\(\) \{.*\}$/m)?.[0]
  const healthzStart = bgText.indexOf('healthz() {')
  const healthzEnd = bgText.indexOf('role() {', healthzStart)
  assert.ok(portFn && healthzStart >= 0 && healthzEnd > healthzStart, 'ready_for_traffic helper must exist')
  const snippet = `${portFn}\n${bgText.slice(healthzStart, healthzEnd)}\n`

  let panelStatus = 502
  const server = http.createServer((req, res) => {
    if (req.url === '/healthz') {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end('{"ok":true}')
      return
    }
    if (req.url === '/health') {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end('{"ok":true,"dataplane_mode":"all"}')
      return
    }
    if (req.url === '/api/panel/version') {
      res.writeHead(panelStatus, { 'content-type': 'application/json' })
      res.end('{}')
      return
    }
    res.writeHead(404)
    res.end()
  })
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  const port = server.address().port
  try {
    const runProbe = () =>
      new Promise((resolve, reject) => {
        const child = spawn('bash', ['-euo', 'pipefail', '-c', `${snippet}ready_for_traffic blue`], {
          env: { ...process.env, BG_HOST: '127.0.0.1', BG_BLUE_PORT: String(port), BG_GREEN_PORT: String(port + 1) },
          stdio: ['ignore', 'pipe', 'pipe'],
        })
        child.on('error', reject)
        child.on('close', (code) => resolve(code))
      })

    assert.notEqual(await runProbe(), 0, 'gateway mode must reject 502 while embedded Node is starting')
    panelStatus = 401
    assert.equal(await runProbe(), 0, 'gateway mode must pass once embedded Node answers 401')
  } finally {
    await new Promise((resolve) => server.close(resolve))
  }
})
