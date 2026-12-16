import { spawnSync } from 'node:child_process'
import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import {
  assertAuthLoginReady,
  officialLoginCredentialToOauth,
  nativeLoginLaunch,
  readNativeLoginOauth,
  resolveAuthLoginClaude,
} from '../../src/lib/oauth/claude-auth-login.mjs'
import { BROWSER_OAUTH_SCOPE } from '../../src/lib/oauth/oauth-contract.mjs'
import { prepareSlotOAuth } from '../../src/lib/oauth/guest-oauth-helper.mjs'
import { createImportCommit } from '../../src/lib/oauth/import-commit.mjs'
import { seedEncryptedPackage } from '../../../../test/fixtures/crag-license.mjs'

test('officialLoginCredentialToOauth keeps a full refresh grant and rejects setup tokens', () => {
  const oauth = officialLoginCredentialToOauth({
    claudeAiOauth: {
      accessToken: 'sk-ant-oat-full',
      refreshToken: 'rt-full',
      expiresAt: Date.now() + 8 * 3600 * 1000,
      scopes: BROWSER_OAUTH_SCOPE.split(' '),
      email: 'user@example.com',
      accountUuid: 'acct-1',
      orgUuid: 'org-1',
      subscriptionType: 'max',
    },
  })
  assert.equal(oauth.type, 'oauth')
  assert.equal(oauth.mode, 'oauth')
  assert.equal(oauth.flavor, 'claude_code')
  assert.equal(oauth.source, 'claude-auth-login')
  assert.equal(oauth.refresh_token, 'rt-full')
  assert.equal(oauth.email, 'user@example.com')
  assert.equal(oauth.subscription_type, 'max')
  assert.match(oauth.scope, /org:create_api_key/)
  assert.match(oauth.scope, /user:profile/)
  assert.match(oauth.scope, /user:file_upload/)
  assert.throws(
    () =>
      officialLoginCredentialToOauth({
        claudeAiOauth: {
          accessToken: 'sk-ant-oat01-' + 'a'.repeat(90),
          refreshToken: '',
          scopes: ['user:inference'],
        },
      }),
    /完整 OAuth/,
  )
  assert.throws(
    () => officialLoginCredentialToOauth({ claudeAiOauth: { accessToken: 'at', scopes: ['user:inference'] } }),
    /完整 OAuth/,
  )
})

test('only successful native login exposes its fresh private grant', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-auth-login-test-'))
  const bin = path.join(root, 'claude')
  const config = path.join(root, 'login')
  const launch = nativeLoginLaunch(bin, config)
  assert.ok(launch.env.includes('CLAUDE_CODE_FULL_SIGN_IN_LINK=1'))
  assert.equal(
    launch.env.some((pair) => pair.startsWith('CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=')),
    false,
  )
  const grant = JSON.stringify({
    claudeAiOauth: {
      accessToken: 'new-access',
      refreshToken: 'new-refresh',
      scopes: ['user:profile', 'user:inference'],
      expiresAt: Date.now() + 3600_000,
    },
  })
  const run = (args, env = process.env) => {
    const { status, stdout } = spawnSync(args[0], args.slice(1), { encoding: 'utf8', env })
    return { exitCode: status, stdout }
  }
  const env = { ...process.env, ...Object.fromEntries(launch.env.map((pair) => pair.split('='))) }
  const stub = "#!/bin/sh\nprintf '%s' " + `'${grant}' > "$CLAUDE_CONFIG_DIR/.credentials.json"\n`
  try {
    fs.writeFileSync(bin, stub + 'exit 1\n', { mode: 0o755 })
    assert.equal(run(launch.cmd, env).exitCode, 1)
    await assert.rejects(readNativeLoginOauth(run, config), { code: 'auth_login_incomplete' })
    fs.rmSync(config, { recursive: true })
    fs.writeFileSync(bin, stub)
    assert.equal(run(launch.cmd, env).exitCode, 0)
    assert.equal(fs.statSync(config).mode & 0o777, 0o700)
    const oauth = await readNativeLoginOauth(run, config)
    assert.equal(oauth.refresh_token, 'new-refresh')
    assert.equal(oauth.source, 'claude-auth-login')
    assert.match(resolveAuthLoginClaude({ id: 'vm-01', dataplane: 'wrap' }), /crag-v2\/claude-code-[^/]+\/claude$/)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('native login publishes the grant and existing CC link without probing the inference worker', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-auth-login-publish-'))
  const priorMock = process.env.KIN_CRS_MOCK
  delete process.env.KIN_CRS_MOCK
  const id = 'vm-01'
  const slot = path.join(root, 'vms', id)
  const vmPath = `${slot}.json`
  const home = path.join(slot, 'cli-home', '.claude')
  const run = path.join(slot, 'run')
  fs.mkdirSync(run, { recursive: true })
  const socket = path.join(run, 'kernel.sock')
  let probes = 0
  const server = http.createServer((_req, res) => {
    probes++
    res.end(JSON.stringify({ ok: false, engine: 'rust', cli_pid: 1, ready_slots: 1 }))
  })
  await new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(socket, resolve)
  })
  t.after(async () => {
    await new Promise((resolve) => server.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
    if (priorMock === undefined) delete process.env.KIN_CRS_MOCK
    else process.env.KIN_CRS_MOCK = priorMock
  })
  const existing = { id, status: 'running', dataplane: 'crag', runtime: { kernel_socket: socket } }
  fs.writeFileSync(vmPath, JSON.stringify(existing))
  const { commitImportedOauth } = createImportCommit({ cfg: { paths: { project: root } } })
  const oauth = officialLoginCredentialToOauth({
    accessToken: 'native-test-access',
    refreshToken: 'native-test-refresh',
    expiresAt: Date.now() + 3_600_000,
    scopes: ['user:profile', 'user:inference'],
    email: 'native-test@example.test',
  })
  const result = await commitImportedOauth({
    vmId: id,
    vmPath,
    existing,
    oauth,
    fromNativeLogin: true,
    skipOfficialCc: true,
  })
  assert.equal(result.ok, true, result.error?.message)
  assert.equal(probes, 0)
  const panel = JSON.parse(fs.readFileSync(vmPath, 'utf8')).claude
  assert.equal(panel.email, 'native-test@example.test')
  assert.equal(panel.has_refresh, true)
  assert.equal(panel.refresh_token, undefined)
  assert.equal(fs.readlinkSync(path.join(home, '.credentials.json')), 'credentials.json')
  const grant = JSON.parse(fs.readFileSync(path.join(home, '.credentials.json'), 'utf8'))
  assert.equal(grant.claudeAiOauth.refreshToken, 'native-test-refresh')
})

test('auth readiness refuses stopped containers and never falls back to cli-node', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-auth-login-ready-'))
  const vm = { id: 'vm-01', dataplane: 'wrap' }
  try {
    const home = path.join(root, 'vms', vm.id, 'cli-home', '.kin')
    fs.mkdirSync(home, { recursive: true })
    fs.writeFileSync(path.join(home, 'cli-node'), '', { mode: 0o755 })
    await assert.rejects(
      assertAuthLoginReady(root, vm, {
        inspect: () => ({ running: false }),
      }),
      { code: 'container_not_ready' },
    )
    await assert.rejects(
      assertAuthLoginReady(root, vm, {
        inspect: () => ({ running: true }),
        cliExists: async (bin) => fs.existsSync(path.join(home, path.posix.relative('/home/kincli/.kin', bin))),
      }),
      { code: 'crag_v2_package_missing' },
    )
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('prepareSlotOAuth requires runtime readiness, not telemetry acknowledgement after startup', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-auth-login-runtime-'))
  const seed = (id) => {
    fs.mkdirSync(path.join(root, 'vms', id, 'run'), { recursive: true })
    fs.writeFileSync(
      path.join(root, 'vms', `${id}.json`),
      JSON.stringify({ id, runtime: { type: 'docker' }, proxy: { id: 'px-local' } }),
    )
    fs.writeFileSync(
      path.join(root, 'vms', id, 'run', 'kernel.json'),
      JSON.stringify({ credential_path: '/home/kincli/.claude/credentials.json' }),
    )
    return { vmId: id, projectRoot: root }
  }
  // Real startSlotReady → { ok, rust_ok, rust: { ok, engine, rust: { ok, reason, health } } }
  const nested = (health) => async () => ({
    ok: true,
    rust_ok: true,
    rust: { ok: true, engine: 'rust', rust: { ok: true, health } },
  })
  const notReady = (err) => err.code === 'oauth_runtime_not_ready'
  const prepare = (options) =>
    prepareSlotOAuth({
      ...options,
      readHealth: async () => ({ ok: true, vm_telemetry: true, telemetry_ready: true }),
    })
  try {
    const ready = await prepare({
      exec: seed('vm-11'),
      startReady: nested({ vm_telemetry: true, telemetry_ready: true }),
    })
    assert.equal(ready.configDir, '/home/kincli/.claude')

    for (const health of [undefined, { vm_telemetry: false }, { vm_telemetry: true, telemetry_ready: false }]) {
      const context = await prepare({ exec: seed('vm-12'), startReady: nested(health) })
      assert.equal(context.configDir, '/home/kincli/.claude')
    }
    await assert.rejects(
      () =>
        prepare({
          exec: seed('vm-13'),
          startReady: async () => ({ ok: true, rust_ok: false, rust: { ok: false } }),
        }),
      notReady,
    )
    await assert.rejects(
      () =>
        prepare({
          exec: seed('vm-14'),
          startReady: async () => ({ ok: true, rust: { ok: true, skipped: true } }),
        }),
      notReady,
    )
    // startReady is injectable: a flat boot.rust.health must still pass.
    const flat = await prepare({
      exec: seed('vm-15'),
      startReady: async () => ({
        ok: true,
        rust_ok: true,
        rust: { ok: true, health: { vm_telemetry: true, telemetry_ready: true } },
      }),
    })
    assert.equal(flat.configDir, '/home/kincli/.claude')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('native login account swap resets and restarts a live CRAG kernel locked to the previous principal', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-auth-login-swap-'))
  const priorMock = process.env.KIN_CRS_MOCK
  delete process.env.KIN_CRS_MOCK
  const id = 'vm-34'
  const slot = path.join(root, 'vms', id)
  const vmPath = `${slot}.json`
  const run = path.join(slot, 'run')
  fs.mkdirSync(run, { recursive: true })
  const socket = path.join(run, 'kernel.sock')
  const prevUuid = '8be755aa-455e-494a-95fc-5e61c5c2c7d9'
  const nextUuid = '0838af1d-a390-4ac7-87df-f3b91e67bbf5'
  const server = http.createServer((_req, res) => {
    res.setHeader('content-type', 'application/json')
    res.end(
      JSON.stringify({
        ok: true,
        engine: 'rust',
        cli_pid: 594,
        ready_slots: 2,
        principal_account_uuid: prevUuid,
        capabilities: ['slot_machine_profile_v1'],
      }),
    )
  })
  await new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(socket, resolve)
  })
  t.after(async () => {
    await new Promise((resolve) => server.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
    if (priorMock === undefined) delete process.env.KIN_CRS_MOCK
    else process.env.KIN_CRS_MOCK = priorMock
  })
  const existing = {
    id,
    status: 'running',
    dataplane: 'crag',
    claude: { account_uuid: prevUuid, email: 'old@example.test' },
    runtime: { kernel_socket: socket },
  }
  fs.writeFileSync(vmPath, JSON.stringify(existing))
  const resets = []
  const restarts = []
  const unrestCalls = []
  const { commitImportedOauth } = createImportCommit({
    cfg: { paths: { project: root } },
    schedulerRuntime: {
      unrestNode: async (nodeKey) => {
        unrestCalls.push(nodeKey)
        return { ok: true, unrested: true }
      },
    },
    notifyRustKernelSlotReset: async (exec, opts) => {
      resets.push({ vmId: exec.vmId, wipeDisk: opts.wipeDisk })
      return { ok: true }
    },
    restartRustKernel: async (exec) => {
      restarts.push(exec.vmId)
      return { ok: true }
    },
  })
  const oauth = officialLoginCredentialToOauth({
    accessToken: 'native-swap-access',
    refreshToken: 'native-swap-refresh',
    expiresAt: Date.now() + 3_600_000,
    scopes: ['user:profile', 'user:inference'],
    email: 'new@example.test',
    accountUuid: nextUuid,
  })
  const result = await commitImportedOauth({
    vmId: id,
    vmPath,
    existing,
    oauth,
    fromNativeLogin: true,
    skipOfficialCc: true,
  })
  assert.equal(result.ok, true, result.error?.message)
  assert.deepEqual(resets, [{ vmId: id, wipeDisk: true }])
  assert.deepEqual(restarts, [id])
  assert.deepEqual(unrestCalls, [`claude_vm:${id}`])
})

test('re-importing a Codex slot credential unrests its codex_vm scheduler node', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-auth-login-codex-'))
  const id = 'vm-codex-reimport'
  const vmPath = path.join(root, 'vms', `${id}.json`)
  fs.mkdirSync(path.dirname(vmPath), { recursive: true })
  const priorMock = process.env.KIN_CRS_MOCK
  process.env.KIN_CRS_MOCK = '1'
  t.after(() => {
    fs.rmSync(root, { recursive: true, force: true })
    if (priorMock === undefined) delete process.env.KIN_CRS_MOCK
    else process.env.KIN_CRS_MOCK = priorMock
  })
  const existing = { id, status: 'running', platform: 'openai', family: 'codex', codex_kernel: true, codex: {} }
  fs.writeFileSync(vmPath, JSON.stringify(existing))
  const unrestCalls = []
  const { commitImportedOauth } = createImportCommit({
    cfg: { paths: { project: root } },
    schedulerRuntime: {
      unrestNode: async (nodeKey) => {
        unrestCalls.push(nodeKey)
        return { ok: true, unrested: true }
      },
    },
  })
  const oauth = officialLoginCredentialToOauth({
    accessToken: 'codex-reimport-access',
    refreshToken: 'codex-reimport-refresh',
    expiresAt: Date.now() + 3_600_000,
    scopes: ['user:profile', 'user:inference'],
    email: 'codex@example.test',
    accountUuid: '55555555-5555-4555-8555-555555555555',
  })
  const result = await commitImportedOauth({ vmId: id, vmPath, existing, oauth, skipOfficialCc: true })
  assert.equal(result.ok, true, result.error?.message)
  assert.deepEqual(unrestCalls, [`codex_vm:${id}`])
})

test('auth readiness stages and resolves dynamic 2.1.337 Claude binary on fresh install, 2.1.321->2.1.337 upgrade, custom-os and cluster slots', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-auth-login-337-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const arch = process.arch === 'arm64' ? 'arm64' : 'amd64'
  seedEncryptedPackage(root, {
    arch,
    revision: '6.0.6',
    softwareVersion: '6.0.6',
    claudeVersion: '2.1.337',
  })

  // 1. Fresh 2.1.337 install (no 2.1.321 dir anywhere)
  const vm = { id: 'vm-337', dataplane: 'wrap', runtime: { arch } }
  const kinDir = path.join(root, 'vms', vm.id, 'cli-home', '.kin')
  fs.mkdirSync(kinDir, { recursive: true })
  const binFresh = await assertAuthLoginReady(root, vm, {
    inspect: () => ({ running: true }),
    cliExists: async (bin) => fs.existsSync(path.join(kinDir, path.posix.relative('/home/kincli/.kin', bin))),
  })
  assert.equal(binFresh, '/home/kincli/.kin/crag-v2/claude-code-2.1.337/claude')

  // 2. Upgraded slot with both 2.1.321 and 2.1.337 dirs on disk -> resolves 2.1.337
  fs.mkdirSync(path.join(kinDir, 'crag-v2', 'claude-code-2.1.321'), { recursive: true })
  fs.writeFileSync(path.join(kinDir, 'crag-v2', 'claude-code-2.1.321', 'claude'), 'old', { mode: 0o755 })
  assert.equal(
    resolveAuthLoginClaude(vm, { projectRoot: root }),
    '/home/kincli/.kin/crag-v2/claude-code-2.1.337/claude',
  )

  // 3. Custom-OS slot -> /opt/kin/store/claude/current
  assert.equal(
    resolveAuthLoginClaude({ id: 'vm-custom', kernel: 'crag-debian13', runtime: { arch } }, { projectRoot: root }),
    '/opt/kin/store/claude/current',
  )

  // 4. Cluster bakedKernel slot -> /opt/kin-live/crag-v2/claude-code-2.1.337/claude
  assert.equal(
    resolveAuthLoginClaude({ id: 'vm-node', node_id: 'node-a', runtime: { arch } }, { projectRoot: root }),
    '/opt/kin-live/crag-v2/claude-code-2.1.337/claude',
  )

  // 5. Cluster custom-erofs KVM slot -> shared-store symlink (custom-erofs guests have no /opt/kin-live)
  assert.equal(
    resolveAuthLoginClaude(
      { id: 'vm-node-kvm', node_id: 'node-a', kernel: 'crag-debian13', runtime: { arch, type: 'kvm' } },
      { projectRoot: root },
    ),
    '/opt/kin/store/claude/current',
  )
})

test('assertAuthLoginReady passes a 30s timeoutMs to execCapture instead of the 10s default', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-auth-login-timeout-'))
  const arch = process.arch === 'arm64' ? 'arm64' : 'amd64'
  seedEncryptedPackage(root, { arch, claudeVersion: '2.1.337' })
  const sockets = new Set()
  const engine = http.createServer(async (req, res) => {
    for await (const _chunk of req) {
      // drain
    }
    res.setHeader('content-type', 'application/json')
    if (req.url === '/containers/kin-99/exec') {
      res.writeHead(201).end(JSON.stringify({ Id: 'c'.repeat(64) }))
    } else if (req.url === `/exec/${'c'.repeat(64)}/start`) {
      res.writeHead(200).end()
    } else if (req.url === `/exec/${'c'.repeat(64)}/json`) {
      res.writeHead(200).end(JSON.stringify({ Running: false, ExitCode: 0 }))
    } else {
      res.writeHead(404).end('{}')
    }
  })
  engine.on('connection', (socket) => {
    sockets.add(socket)
    socket.on('close', () => sockets.delete(socket))
  })
  await new Promise((resolve) => engine.listen(0, '127.0.0.1', resolve))
  const origConnect = net.connect
  t.mock.method(net, 'connect', (...args) =>
    args[0] === '/var/run/docker.sock' ? origConnect(engine.address().port, '127.0.0.1') : origConnect(...args),
  )
  const delays = []
  const origSetTimeout = globalThis.setTimeout
  t.mock.method(globalThis, 'setTimeout', (fn, ms, ...rest) => {
    delays.push(ms)
    return origSetTimeout(fn, ms, ...rest)
  })
  t.after(async () => {
    for (const s of sockets) s.destroy()
    await new Promise((resolve) => engine.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  })

  const vm = { id: 'vm-99', dataplane: 'wrap', runtime: { arch } }
  const bin = await assertAuthLoginReady(root, vm, { inspect: () => ({ running: true }) })
  assert.equal(bin, '/home/kincli/.kin/crag-v2/claude-code-2.1.337/claude')
  assert.ok(delays.includes(30_000), `expected 30000ms execCapture timeout, got ${JSON.stringify(delays)}`)
  assert.equal(delays.includes(10_000), false, `must not fall back to 10000ms default: ${JSON.stringify(delays)}`)
})
