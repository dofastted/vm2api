import { test } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  dockerGatewayIp,
  officialCcUidGid,
  wipeOfficialFirstUseHome,
  materializeOfficialClaudeCredentials,
  summarizeOfficialCcHome,
  writeOfficialCcStatus,
  readOfficialCcStatus,
  officialCcShouldForceRefresh,
  buildOfficialCcDockerArgs,
  buildOfficialCcResidentLaunch,
  officialCcNativeCli,
  officialCcTurnSucceeded,
  DEFAULT_HELLO_PROMPT,
  DEFAULT_USAGE_PROMPT,
  OFFICIAL_USAGE_RETRIES,
  runOfficialCcUsage,
  collectOfficialCcAccount,
  DEFAULT_OFFICIAL_CC_CONFIG,
  normalizeOfficialCcConfig,
  loadOfficialCcConfig,
  applyOfficialCcConfig,
  scheduleOfficialCcBootstrap,
  officialCcShouldSkipAutoInit,
  officialCcShouldRestoreResident,
  restoreOfficialCcResident,
  restoreOfficialCcResidents,
  listOfficialCcVmIds,
  officialCcQuotaSucceeded,
  finalizeOfficialCcTelemetry,
  officialCcNativeReady,
  ensureOfficialCcNativeCli,
  officialCcArchMismatch,
  runOfficialCcBootstrap,
  summarizeOfficialCcStderr,
  wrapOfficialCcNoCoreCmd,
} from '../../src/lib/oauth/official-cc-bootstrap.mjs'
import { seedEncryptedPackage } from '../../../../test/fixtures/crag-license.mjs'

test('uid follows vm index', () => {
  assert.deepEqual(officialCcUidGid('vm-30'), { uid: 10030, gid: 987 })
})

test('first-use cleanup preserves native identity, settings, credentials and backlog', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cc-'))
  fs.mkdirSync(path.join(dir, '.claude', 'projects', '-home-kincli'), { recursive: true })
  fs.mkdirSync(path.join(dir, '.claude', 'sessions'), { recursive: true })
  fs.writeFileSync(
    path.join(dir, '.claude.json'),
    JSON.stringify({
      userID: 'old-user',
      machineID: 'old-machine',
      hasCompletedOnboarding: true,
    }),
  )
  fs.writeFileSync(path.join(dir, '.claude', 'settings.json'), '{"theme":"dark"}')
  fs.writeFileSync(path.join(dir, '.claude', '.claude.json'), '{"userID":"nested-user"}')
  fs.writeFileSync(path.join(dir, '.claude', 'kin-seed.json'), '{"seed_policy":{"telemetry_disabled":true}}')
  fs.writeFileSync(path.join(dir, '.claude', 'kin-identity.json'), '{"device_id":"native-device"}')
  fs.mkdirSync(path.join(dir, '.claude', 'telemetry'), { recursive: true })
  fs.writeFileSync(path.join(dir, '.claude', 'telemetry', 'queue.json'), '{"events":[{"id":"kept"}]}')
  fs.writeFileSync(
    path.join(dir, '.claude', 'credentials.json'),
    JSON.stringify({
      claudeAiOauth: { accessToken: 'keep', refreshToken: 'keeprt' },
    }),
  )
  fs.writeFileSync(path.join(dir, '.claude', 'projects', '-home-kincli', 'sess.jsonl'), 'x')
  const wiped = wipeOfficialFirstUseHome(dir)
  assert.equal(wiped.wiped, true)
  assert.equal(wiped.kept_credentials, true)
  assert.equal(JSON.parse(fs.readFileSync(path.join(dir, '.claude.json'), 'utf8')).userID, 'old-user')
  assert.equal(fs.existsSync(path.join(dir, '.claude', 'projects')), false)
  assert.equal(fs.readFileSync(path.join(dir, '.claude', 'settings.json'), 'utf8'), '{"theme":"dark"}')
  assert.equal(fs.readFileSync(path.join(dir, '.claude', '.claude.json'), 'utf8'), '{"userID":"nested-user"}')
  assert.equal(
    fs.readFileSync(path.join(dir, '.claude', 'kin-seed.json'), 'utf8'),
    '{"seed_policy":{"telemetry_disabled":true}}',
  )
  assert.equal(fs.readFileSync(path.join(dir, '.claude', 'kin-identity.json'), 'utf8'), '{"device_id":"native-device"}')
  assert.equal(
    fs.readFileSync(path.join(dir, '.claude', 'telemetry', 'queue.json'), 'utf8'),
    '{"events":[{"id":"kept"}]}',
  )
  const cred = JSON.parse(fs.readFileSync(path.join(dir, '.claude', 'credentials.json'), 'utf8'))
  assert.equal(cred.claudeAiOauth.accessToken, 'keep')
  assert.equal(summarizeOfficialCcHome(dir).has_user_id, true)
  const login = materializeOfficialClaudeCredentials(dir)
  assert.equal(login.wrote, true)
  assert.equal(login.linked, true)
  assert.equal(fs.lstatSync(path.join(dir, '.claude', '.credentials.json')).isSymbolicLink(), true)
  const official = JSON.parse(fs.readFileSync(path.join(dir, '.claude', '.credentials.json'), 'utf8'))
  assert.equal(official.claudeAiOauth.accessToken, 'keep')
  assert.equal(official.claudeAiOauth.refreshToken, 'keeprt')
  assert.equal(official.claudeAiOauth.kinGeneration, undefined)

  fs.rmSync(dir, { recursive: true, force: true })
})

test('status file never stores tokens', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cc-'))
  writeOfficialCcStatus(dir, {
    status: 'ok',
    vm_id: 'vm-30',
    access_token: 'sk-ant-oat01-LEAK',
    email: 'hide@example.com',
    error: 'x'.repeat(400),
    hello_ok: true,
    stats_ok: true,
    has_oauth_account: true,
    telemetry_published: true,
    telemetry_applied: false,
    telemetry_error: 'telemetry_not_ready',
    sidecar_reloaded: true,
    telemetry_touched: true,
  })
  const status = readOfficialCcStatus(dir)
  const raw = fs.readFileSync(path.join(dir, '.claude', 'kin-official-bootstrap.json'), 'utf8')
  assert.equal(status.status, 'ok')
  assert.equal(status.hello_ok, true)
  assert.equal(status.access_token, undefined)
  assert.equal(status.telemetry_published, true)
  assert.equal(status.telemetry_applied, false)
  assert.equal(status.telemetry_error, 'telemetry_not_ready')
  assert.equal(status.sidecar_reloaded, undefined)
  assert.equal(status.telemetry_touched, undefined)
  assert.equal(status.email, undefined)
  assert.ok(!raw.includes('sk-ant-oat01'))
  assert.ok(status.error.length <= 300)
  fs.rmSync(dir, { recursive: true, force: true })
})

test('docker args always run packaged native Claude Code', () => {
  const args = buildOfficialCcDockerArgs({
    vmId: 'vm-30',
    uid: 10030,
    gid: 987,
    timezone: 'America/Chicago',
    locale: 'en_US.UTF-8',
    prompt: DEFAULT_HELLO_PROMPT,
  })
  assert.ok(args.includes('kin-30'))
  assert.equal(args[args.indexOf('--permission-mode') + 1], 'bypassPermissions')
  assert.ok(args.includes(DEFAULT_HELLO_PROMPT))
  assert.equal(
    args.some((item) => String(item).includes('HTTP_PROXY') || String(item).includes('HTTPS_PROXY')),
    false,
  )
  assert.ok(args.includes('ANTHROPIC_BASE_URL='))
  assert.ok(args.includes('CLAUDE_CODE_HOST_REFRESH=1'))
  assert.equal(
    args.some((arg) => String(arg).startsWith('CLAUDE_CODE_VERSION=')),
    false,
  )
  assert.equal(
    args.some((arg) => String(arg).startsWith('CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=')),
    false,
  )
  assert.ok(args.includes('USER_TYPE=external'))
  assert.equal(args.includes('CI=1'), false)
  const cmdStart = args.indexOf('kin-30') + 1
  assert.deepEqual(args.slice(cmdStart, cmdStart + 4), ['sh', '-c', 'ulimit -c 0 2>/dev/null; exec "$@"', '_'])
  assert.equal(args[cmdStart + 4], '/home/kincli/.kin/crag-v2/claude-code-2.1.354/claude')
  assert.equal(args.includes('--append-system-prompt'), false)
  const usageArgs = buildOfficialCcDockerArgs({
    vmId: 'vm-30',
    uid: 10030,
    gid: 987,
    prompt: DEFAULT_USAGE_PROMPT,
  })
  assert.ok(usageArgs.includes('/usage'))
  assert.equal(usageArgs[usageArgs.indexOf('--output-format') + 1], 'stream-json')
  assert.ok(usageArgs.includes('--verbose'))
  assert.equal(usageArgs.includes('--append-system-prompt'), false)
})

test('native bootstrap uses the same packaged CLI on local and cluster slots', () => {
  for (const vm of [{ id: 'vm-30' }, { id: 'vm-30', node_id: 'node-a' }]) {
    const args = buildOfficialCcDockerArgs({
      vmId: vm.id,
      vm,
      uid: 10030,
      gid: 987,
      routing: { inference: { dataplane: 'wrap' } },
    })
    const cmdStart = args.indexOf('kin-30') + 1
    assert.deepEqual(args.slice(cmdStart, cmdStart + 4), ['sh', '-c', 'ulimit -c 0 2>/dev/null; exec "$@"', '_'])
    assert.equal(
      args[cmdStart + 4],
      vm.node_id
        ? '/opt/kin-live/crag-v2/claude-code-2.1.354/claude'
        : '/home/kincli/.kin/crag-v2/claude-code-2.1.354/claude',
    )
    assert.equal(
      args.some((arg) => arg.startsWith('CLAUDE_CODE_VERSION=')),
      false,
    )
    assert.equal(args.includes('--append-system-prompt'), false)
  }
})

test('native automated usage uses the slot OAuth endpoint, not a print-mode slash prompt', async () => {
  const result = await runOfficialCcUsage({
    turn: () => {
      throw new Error('native /usage must not run in print mode')
    },
    nativeUsage: async () => ({
      ok: true,
      body: {
        five_hour: { utilization: 10 },
        seven_day: { utilization: 20 },
        seven_day_sonnet: null,
        extra_usage: null,
      },
    }),
  })
  assert.equal(result.turn.ok, true)
  assert.equal(result.stats.five_hour.utilization, 0.1)
  assert.equal(result.stats.account_tier, null)
  const failed = await runOfficialCcUsage({
    nativeUsage: async () => ({ ok: false, body: { error: { code: 'usage_denied' } } }),
  })
  assert.equal(failed.turn.ok, false)
  assert.equal(
    officialCcQuotaSucceeded({ ...failed.stats, account_tier: 'pro', account_tier_source: 'profile' }),
    false,
  )
})

test('official hello success requires a parsed result, empty stdout is a failure', () => {
  assert.equal(officialCcTurnSucceeded({ code: 0, raw: '', slash: false }), false)
  assert.equal(officialCcTurnSucceeded({ code: 0, raw: 'not json', slash: false }), false)
  assert.equal(officialCcTurnSucceeded({ code: 0, raw: JSON.stringify({ is_error: true }), slash: false }), false)
  assert.equal(
    officialCcTurnSucceeded({ code: 0, raw: JSON.stringify({ type: 'result', is_error: false }), slash: false }),
    true,
  )
  assert.equal(officialCcTurnSucceeded({ code: 0, raw: '{"type":"result"}\n', slash: true }), true)
  assert.equal(officialCcTurnSucceeded({ code: 0, raw: '', slash: true }), false)
})

test('guest docker gateway is not container localhost', () => {
  const ip = dockerGatewayIp('vm-03')
  assert.match(ip, /^\d{1,3}(?:\.\d{1,3}){3}$/)
  const args = buildOfficialCcDockerArgs({
    vmId: 'vm-03',
    uid: 10003,
    gid: 987,
    prompt: DEFAULT_HELLO_PROMPT,
  })
  assert.equal(
    args.some((item) => String(item).includes('HTTP_PROXY') || String(item).includes('HTTPS_PROXY')),
    false,
  )
})

test('fresh ticket does not force-refresh before official login', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cc-'))
  fs.mkdirSync(path.join(dir, '.claude'), { recursive: true })
  const futureMs = Date.now() + 6 * 60 * 60 * 1000
  fs.writeFileSync(
    path.join(dir, '.claude', 'credentials.json'),
    JSON.stringify({
      claudeAiOauth: {
        accessToken: 'fresh',
        refreshToken: 'freshrt',
        expiresAt: futureMs,
      },
    }),
  )
  assert.equal(officialCcShouldForceRefresh(dir, {}), false)
  const pastMs = Date.now() - 60 * 1000
  fs.writeFileSync(
    path.join(dir, '.claude', 'credentials.json'),
    JSON.stringify({
      claudeAiOauth: {
        accessToken: 'old',
        refreshToken: 'oldrt',
        expiresAt: pastMs,
      },
    }),
  )
  assert.equal(officialCcShouldForceRefresh(dir, {}), true)
  fs.rmSync(dir, { recursive: true, force: true })
})

test('native init waits for an unexpired grant and the credential symlink', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cc-ready-'))
  fs.mkdirSync(path.join(dir, '.claude'), { recursive: true })
  const write = (expiresAt) => {
    fs.writeFileSync(
      path.join(dir, '.claude', 'credentials.json'),
      JSON.stringify({
        claudeAiOauth: { accessToken: 'at', refreshToken: 'rt', expiresAt, scopes: ['user:profile', 'user:inference'] },
      }),
    )
  }
  write(Date.now() - 1000)
  assert.equal(officialCcNativeReady(dir).ok, false)
  write(Date.now() + 60 * 60 * 1000)
  const ready = officialCcNativeReady(dir)
  assert.equal(ready.ok, true)
  assert.equal(fs.readlinkSync(path.join(dir, '.claude', '.credentials.json')), 'credentials.json')
  fs.rmSync(path.join(dir, '.claude', '.credentials.json'))
  fs.writeFileSync(path.join(dir, '.claude', '.credentials.json'), '{}')
  assert.equal(officialCcNativeReady(dir).ok, true)
  assert.equal(fs.lstatSync(path.join(dir, '.claude', '.credentials.json')).isSymbolicLink(), true)
  fs.rmSync(dir, { recursive: true, force: true })
})

test('native init ignores vm metadata when the disk grant is empty and keeps the imported grant', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cc-ready-empty-'))
  fs.mkdirSync(path.join(dir, '.claude'), { recursive: true })
  fs.writeFileSync(path.join(dir, '.claude', 'credentials.json'), '{}\n')
  assert.equal(officialCcNativeReady(dir).ok, false)
  const future = Date.now() + 3_600_000
  fs.writeFileSync(
    path.join(dir, '.claude', 'credentials.json'),
    JSON.stringify({ claudeAiOauth: { accessToken: 'imported-at', refreshToken: 'imported-rt', expiresAt: future } }),
  )
  fs.writeFileSync(
    path.join(dir, '.claude', '.credentials.json'),
    JSON.stringify({ claudeAiOauth: { accessToken: 'loose-at', refreshToken: 'loose-rt', expiresAt: future + 1000 } }),
  )
  const ready = officialCcNativeReady(dir)
  assert.equal(ready.ok, true)
  const kept = JSON.parse(fs.readFileSync(path.join(dir, '.claude', 'credentials.json'), 'utf8'))
  assert.equal(kept.claudeAiOauth.refreshToken, 'imported-rt')
  assert.equal(fs.readlinkSync(path.join(dir, '.claude', '.credentials.json')), 'credentials.json')
  fs.rmSync(dir, { recursive: true, force: true })
})

test('status includes step and never tokens', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cc-'))
  const status = writeOfficialCcStatus(dir, { status: 'running', step: 'hello', access_token: 'nope' })
  assert.equal(status.step, 'hello')
  assert.equal(status.access_token, undefined)
  fs.rmSync(dir, { recursive: true, force: true })
})

test('normalizeOfficialCcConfig fills defaults and clamps', () => {
  assert.deepEqual(normalizeOfficialCcConfig(), { ...DEFAULT_OFFICIAL_CC_CONFIG })
  const n = normalizeOfficialCcConfig({
    enabled: false,
    wipe: false,
    apply_seed: false,
    reconcile_fingerprint: false,
    timeout_ms: 10,
    memory: '99g',
    hello_prompt: '  hi  ',
    quota_via: 'cli',
    stats_prompt: '/stats',
  })
  assert.equal(n.enabled, false)
  assert.equal(n.wipe, false)
  assert.equal(n.apply_seed, false)
  assert.equal(n.reconcile_fingerprint, false)
  assert.equal(n.timeout_ms, DEFAULT_OFFICIAL_CC_CONFIG.timeout_ms)
  assert.equal(n.memory, '500m')
  assert.equal(n.hello_prompt, 'hi')
  // Retired keys are dropped: /usage in the slot is the only quota source.
  assert.equal('quota_via' in n, false)
  assert.equal('stats_prompt' in n, false)
  const okTimeout = normalizeOfficialCcConfig({ timeout_ms: 60000, memory: '4g' })
  assert.equal(okTimeout.timeout_ms, 60000)
  assert.equal(okTimeout.memory, '4g')
  assert.equal(normalizeOfficialCcConfig({}).sync_telemetry, false)
  assert.equal(normalizeOfficialCcConfig({ sync_telemetry: false }).sync_telemetry, false)
  assert.equal(normalizeOfficialCcConfig({}).resident, false)
  assert.equal(normalizeOfficialCcConfig({}).inference, 'cli-hop')
  assert.equal(normalizeOfficialCcConfig({ inference: 'http' }).inference, 'http')
  assert.equal(normalizeOfficialCcConfig({ resident: true }).resident, true)
})

test('official quota success accepts parsed /usage windows', () => {
  assert.equal(officialCcQuotaSucceeded({ ok: true, source: 'official-cc-usage-cli' }), true)
  assert.equal(officialCcQuotaSucceeded({ ok: false }), false)
})

test('applyOfficialCcConfig prefers explicit opts over routing', () => {
  const o = applyOfficialCcConfig(
    {
      prompt: 'hey',
      applySeed: false,
      wipe: false,
    },
    {
      hello_prompt: 'hello',
      apply_seed: true,
      wipe: true,
      timeout_ms: 120000,
      memory: '1g',
    },
  )
  assert.equal(o.prompt, 'hey')
  assert.equal(o.applySeed, false)
  assert.equal(o.wipe, false)
  assert.equal(o.timeoutMs, 120000)
  assert.equal(o.memory, '1g')
  assert.equal(o.resident, false)

  assert.equal(o.syncTelemetry, false)
  assert.equal(applyOfficialCcConfig({}, { sync_telemetry: false }).syncTelemetry, false)
})

test('loadOfficialCcConfig reads routing.json official_cc', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cc-'))
  const file = path.join(dir, 'routing.json')
  fs.writeFileSync(
    file,
    JSON.stringify({
      official_cc: { enabled: false, hello_prompt: 'ping', memory: '4g' },
    }),
  )
  const cfg = loadOfficialCcConfig(file)
  assert.equal(cfg.enabled, false)
  assert.equal(cfg.hello_prompt, 'ping')
  assert.equal(cfg.memory, '4g')
  assert.equal(cfg.wipe, true)
  assert.equal(cfg.sync_telemetry, false)
  fs.rmSync(dir, { recursive: true, force: true })
})

test('settings persist keeps sync_telemetry explicit on and off', () => {
  const on = normalizeOfficialCcConfig({ enabled: true, wipe: true })
  assert.equal(on.sync_telemetry, false)
  const off = normalizeOfficialCcConfig({ ...on, sync_telemetry: false })
  assert.equal(off.sync_telemetry, false)
  const back = normalizeOfficialCcConfig({ ...off, sync_telemetry: true, wipe: false })
  assert.equal(back.sync_telemetry, true)
  assert.equal(back.wipe, false)
})

test('schedule skips when auto init is disabled', () => {
  const r = scheduleOfficialCcBootstrap({
    vmId: 'vm-99',
    projectRoot: path.join(os.tmpdir(), 'kin-missing'),
    config: { enabled: false },
  })
  assert.equal(r.scheduled, false)
  assert.equal(r.reason, 'disabled')
})

test('scheduleOfficialCcBootstrap calls onSettled with the real result, also when the bootstrap fails, and swallows its errors (#2801)', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cc-settled-'))
  try {
    const vmId = 'vm-settled'
    fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
    // A setup-token slot cannot run the official init, so the real runOfficialCcBootstrap settles at once with ok:false.
    fs.writeFileSync(
      path.join(root, 'vms', `${vmId}.json`),
      JSON.stringify({ id: vmId, claude: { mode: 'setup-token', has_access: true } }),
    )
    let timer
    const settled = await Promise.race([
      new Promise((resolve) => {
        scheduleOfficialCcBootstrap({
          vmId,
          projectRoot: root,
          force: true,
          credentialMode: 'oauth',
          config: { enabled: true },
          onSettled: (res) => resolve({ res }),
        })
      }),
      new Promise((_, reject) => {
        timer = setTimeout(() => reject(new Error('onSettled was never called')), 3000)
      }),
    ]).finally(() => clearTimeout(timer))
    assert.equal(settled.res.ok, false)
    assert.match(settled.res.error, /requires full OAuth/)

    // A throwing onSettled must not break the job or leave the vm marked as running.
    let called = 0
    scheduleOfficialCcBootstrap({
      vmId,
      projectRoot: root,
      force: true,
      credentialMode: 'oauth',
      config: { enabled: true },
      onSettled: () => {
        called += 1
        throw new Error('boom')
      },
    })
    await new Promise((resolve) => setTimeout(resolve, 100))
    assert.equal(called, 1)
    const again = scheduleOfficialCcBootstrap({
      vmId,
      projectRoot: root,
      force: true,
      credentialMode: 'oauth',
      config: { enabled: true },
    })
    assert.equal(again.scheduled, true, 'the vm is released after a throwing onSettled')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

function writeCompletedOfficialHome(root, vmId, { accountUuid = 'acc-1', email = 'same@example.com' } = {}) {
  const home = path.join(root, 'vms', vmId, 'cli-home')
  fs.mkdirSync(path.join(home, '.claude'), { recursive: true })
  fs.writeFileSync(
    path.join(home, '.claude.json'),
    JSON.stringify({
      userID: 'u'.repeat(64),
      machineID: 'm'.repeat(64),
      oauthAccount: { accountUuid, emailAddress: email },
    }),
  )
  writeOfficialCcStatus(home, {
    status: 'ok',
    vm_id: vmId,
    hello_ok: true,
    usage_ok: true,
    official_login: true,
    has_user_id: true,
    has_machine_id: true,
    step: 'done',
  })
  return home
}

test('skip auto init after a completed first-time bootstrap', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cc-skip-'))
  const vmId = 'vm-05'
  writeCompletedOfficialHome(root, vmId)
  const same = officialCcShouldSkipAutoInit(root, vmId, {
    incoming: { account_uuid: 'acc-1', email: 'same@example.com' },
  })
  assert.equal(same.skip, true)
  assert.equal(same.reason, 'already_initialized')
  const skipped = scheduleOfficialCcBootstrap({
    vmId,
    projectRoot: root,
    incomingOauth: { account_uuid: 'acc-1', email: 'same@example.com' },
    config: { enabled: true },
  })
  assert.equal(skipped.scheduled, false)
  assert.equal(skipped.reason, 'already_initialized')
  const scheduled = scheduleOfficialCcBootstrap({
    vmId,
    projectRoot: root,
    force: true,
    incomingOauth: { account_uuid: 'acc-1', email: 'same@example.com' },
    config: { enabled: true },
  })
  assert.equal(scheduled.scheduled, true)
  fs.rmSync(root, { recursive: true, force: true })
})

test('auto init still runs when official IDs are missing or account changes', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cc-reskip-'))
  const vmId = 'vm-05'
  writeCompletedOfficialHome(root, vmId)
  const changed = officialCcShouldSkipAutoInit(root, vmId, {
    incoming: { account_uuid: 'acc-other', email: 'other@example.com' },
  })
  assert.equal(changed.skip, false)
  assert.equal(changed.reason, 'account_changed')
  fs.unlinkSync(path.join(root, 'vms', vmId, 'cli-home', '.claude.json'))
  const missing = officialCcShouldSkipAutoInit(root, vmId, {
    incoming: { account_uuid: 'acc-1' },
  })
  assert.equal(missing.skip, false)
  assert.equal(missing.reason, 'missing_official_ids')
  writeOfficialCcStatus(path.join(root, 'vms', vmId, 'cli-home'), { status: 'error', hello_ok: false })
  fs.writeFileSync(
    path.join(root, 'vms', vmId, 'cli-home', '.claude.json'),
    JSON.stringify({
      userID: 'u'.repeat(64),
      machineID: 'm'.repeat(64),
    }),
  )
  const incomplete = officialCcShouldSkipAutoInit(root, vmId, {})
  assert.equal(incomplete.skip, false)
  assert.equal(incomplete.reason, 'init_incomplete')
  fs.rmSync(root, { recursive: true, force: true })
})

function writeNativeClaude(home) {
  const bin = path.join(home, '.kin', 'crag-v2', 'claude-code-2.1.321', 'claude')
  fs.mkdirSync(path.dirname(bin), { recursive: true })
  fs.writeFileSync(bin, '#!/bin/sh\nexit 0\n')
}

test('resident restore skips incomplete, disabled, and already-running slots', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cc-restore-'))
  const vmId = 'vm-13'
  const home = writeCompletedOfficialHome(root, vmId)
  writeNativeClaude(home)
  fs.writeFileSync(
    path.join(root, 'vms', `${vmId}.json`),
    JSON.stringify({
      id: vmId,
      inference_engine: 'go',
      timezone: 'America/Chicago',
      locale: 'en_US.UTF-8',
    }),
  )
  const residentOn = { resident: true, inference: 'http' }
  assert.equal(
    officialCcShouldRestoreResident(root, vmId, {
      live: { running: false },
      config: residentOn,
    }).reason,
    'cli-hop',
  )
  assert.equal(
    officialCcShouldRestoreResident(root, vmId, {
      live: { running: false },
      config: { resident: false, inference: 'http' },
    }).reason,
    'cli-hop',
  )
  assert.equal(
    officialCcShouldRestoreResident(root, vmId, {
      live: { running: true },
      config: residentOn,
    }).reason,
    'cli-hop',
  )
  writeOfficialCcStatus(home, { ...readOfficialCcStatus(home), status: 'running', step: 'hello' })
  assert.equal(
    officialCcShouldRestoreResident(root, vmId, { live: { running: false }, config: residentOn }).reason,
    'cli-hop',
  )
  fs.rmSync(root, { recursive: true, force: true })
})

test('cli-hop slots do not restore official resident PTY', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cc-clihop-'))
  const vmId = 'vm-05'
  const home = writeCompletedOfficialHome(root, vmId)
  writeNativeClaude(home)
  fs.writeFileSync(
    path.join(root, 'vms', `${vmId}.json`),
    JSON.stringify({ id: vmId, official_cc_inference: 'cli-hop', inference_engine: 'rust' }),
  )
  const gate = officialCcShouldRestoreResident(root, vmId, {
    live: { running: false },
    config: { inference: 'http', resident: true },
  })
  assert.equal(gate.restore, false)
  assert.equal(gate.reason, 'cli-hop')
  fs.rmSync(root, { recursive: true, force: true })
})

test('Node boot restores dead residents without another hello', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cc-boot-'))
  const live = writeCompletedOfficialHome(root, 'vm-30')
  writeNativeClaude(live)
  fs.writeFileSync(path.join(root, 'vms', 'vm-30.json'), JSON.stringify({ id: 'vm-30', inference_engine: 'go' }))
  const empty = writeCompletedOfficialHome(root, 'vm-31')
  writeOfficialCcStatus(empty, { status: 'error', hello_ok: false, step: 'hello' })
  fs.writeFileSync(path.join(root, 'vms', 'vm-31.json'), JSON.stringify({ id: 'vm-31', inference_engine: 'go' }))
  const started = []
  const summary = await restoreOfficialCcResidents(root, {
    config: { resident: true, inference: 'http' },
    inspect: (id) => ({ running: false, pid: null }),
    startResident: async (opts) => {
      started.push(opts.vmId)
      return { ok: true, guest_pid: 4242, host_pid: 99, bridge_port: 18030 }
    },
  })
  assert.deepEqual(started, [])

  assert.equal(summary.restored, 0)
  assert.equal(summary.skipped, 2)
  const already = await restoreOfficialCcResident(root, 'vm-30', {
    config: { resident: true, inference: 'http' },
    inspect: () => ({ running: true, pid: 4242 }),
    startResident: async () => {
      throw new Error('must not start again')
    },
  })

  assert.equal(already.reason, 'cli-hop')
  assert.deepEqual(listOfficialCcVmIds(root).sort(), ['vm-30', 'vm-31'])
  fs.rmSync(root, { recursive: true, force: true })
})

function usageLines(limits) {
  return [
    JSON.stringify({ type: 'assistant', usage_report: { rate_limits: { limits } } }),
    JSON.stringify({ type: 'result', result: 'ok' }),
  ].join('\n')
}

test('slot /usage retries at most twice when limits[] is missing', async () => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cc-usage-'))
  fs.mkdirSync(path.join(home, '.claude'), { recursive: true })
  const prompts = []
  const turn = async ({ prompt, outFile }) => {
    prompts.push(prompt)
    fs.writeFileSync(outFile, usageLines(null))
    return { ok: true, code: 0, timed_out: false }
  }
  const run = await runOfficialCcUsage({ turn, homeDir: home, retryDelayMs: 0 })
  assert.equal(run.attempts, OFFICIAL_USAGE_RETRIES + 1)
  assert.deepEqual(prompts, ['/usage', '/usage', '/usage'])
  assert.equal(run.stats.limits_present, false)
  fs.rmSync(home, { recursive: true, force: true })
})

test('slot /usage stops once Fable limits arrive', async () => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cc-usage-'))
  fs.mkdirSync(path.join(home, '.claude'), { recursive: true })
  let n = 0
  const turn = async ({ outFile }) => {
    n += 1
    fs.writeFileSync(
      outFile,
      n === 1
        ? 'boom'
        : usageLines([
            { kind: 'session', percent: 10, resets_at: null },
            { kind: 'weekly_all', percent: 30, resets_at: null },
            { kind: 'weekly_scoped', percent: 21, resets_at: null, scope: { model: { display_name: 'Fable' } } },
          ]),
    )
    return { ok: n > 1, code: n > 1 ? 0 : 1, timed_out: false }
  }
  const run = await runOfficialCcUsage({ turn, homeDir: home, retryDelayMs: 0 })
  assert.equal(run.attempts, 2)
  assert.equal(run.stats.seven_day_oi.utilization, 0.21)
  fs.rmSync(home, { recursive: true, force: true })
})

test('collectOfficialCcAccount reads tier from profile and model ids via slot worker', async () => {
  const ops = []
  const slotOauth = async (_exec, op) => {
    ops.push(op)
    if (op === 'profile') {
      return { ok: true, status: 200, body: { account: { has_claude_max: true }, organization: {} } }
    }
    return { ok: true, status: 200, body: { data: [{ id: 'claude-fable-5' }, { id: 'claude-sonnet-4-5' }] } }
  }
  const got = await collectOfficialCcAccount({ vmId: 'vm-01' }, { slotOauth })
  assert.deepEqual(ops.sort(), ['models', 'profile'])
  assert.equal(got.account_tier, 'max')
  assert.deepEqual(got.available_models, ['claude-fable-5', 'claude-sonnet-4-5'])
})

test('telemetry finalization preserves saved consent and VM-owned files without claiming activation', async (t) => {
  const previousRunRoot = process.env.KIN_SLOT_RUN_ROOT
  delete process.env.KIN_SLOT_RUN_ROOT
  t.after(() => {
    if (previousRunRoot === undefined) delete process.env.KIN_SLOT_RUN_ROOT
    else process.env.KIN_SLOT_RUN_ROOT = previousRunRoot
  })
  for (const telemetryDisabled of [undefined, true, false, 'false', 0]) {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cc-policy-'))
    t.after(() => fs.rmSync(root, { recursive: true, force: true }))
    const vmId = 'vm-policy'
    const home = writeCompletedOfficialHome(root, vmId)
    const vmPath = path.join(root, 'vms', `${vmId}.json`)
    const vm = {
      id: vmId,
      kernel: 'ubuntu-24.04',
      seed_policy: telemetryDisabled === undefined ? {} : { telemetry_disabled: telemetryDisabled },
      fingerprint: { device_id: 'controller-device', session_id: 'controller-session' },
    }
    const vmBytes = JSON.stringify(vm)
    const identityBytes = fs.readFileSync(path.join(home, '.claude.json'), 'utf8')
    const credentialBytes = '{"claudeAiOauth":{"accessToken":"fixture-token"}}'
    const queueBytes = '{"events":[{"id":"preserved-event"}]}'
    fs.writeFileSync(vmPath, vmBytes)
    fs.writeFileSync(path.join(home, '.claude', 'credentials.json'), credentialBytes)
    fs.mkdirSync(path.join(home, '.claude', 'telemetry'), { recursive: true })
    fs.writeFileSync(path.join(home, '.claude', 'telemetry', 'queue.json'), queueBytes)
    const out = await finalizeOfficialCcTelemetry(root, vmId, { publish: false })
    assert.equal(out.ok, true, out.error)
    assert.equal(out.enabled, telemetryDisabled === false)
    assert.equal(out.wrote, true)
    assert.equal(out.seed_aligned, true)
    assert.equal(out.published, false)
    assert.equal(out.applied, false)
    assert.equal(fs.readFileSync(vmPath, 'utf8'), vmBytes)
    assert.equal(fs.readFileSync(path.join(home, '.claude.json'), 'utf8'), identityBytes)
    assert.equal(fs.readFileSync(path.join(home, '.claude', 'credentials.json'), 'utf8'), credentialBytes)
    assert.equal(fs.readFileSync(path.join(home, '.claude', 'telemetry', 'queue.json'), 'utf8'), queueBytes)
    const seed = JSON.parse(fs.readFileSync(path.join(home, '.claude', 'kin-seed.json'), 'utf8'))
    assert.equal(seed.seed_policy.telemetry_disabled, telemetryDisabled !== false)
    const config = JSON.parse(fs.readFileSync(path.join(root, 'vms', vmId, 'run', 'kernel.json'), 'utf8'))
    assert.equal(config.telemetry.upload_interval_seconds, 600)
    assert.equal(config.telemetry.identity, undefined)
    assert.equal(fs.existsSync(path.join(root, 'vms', vmId, 'run', 'worker.json')), false)
    assert.equal(fs.existsSync(path.join(root, 'vms', vmId, 'run', 'telemetry.touch')), false)
  }
})

test('completed native userID does not require a legacy machineID or another initialization', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cc-user-only-'))
  try {
    const vmId = 'vm-native'
    const home = writeCompletedOfficialHome(root, vmId)
    const file = path.join(home, '.claude.json')
    const bytes = JSON.stringify({ userID: 'native-user', oauthAccount: { accountUuid: 'acc-1' } })
    fs.writeFileSync(file, bytes)
    const decision = officialCcShouldSkipAutoInit(root, vmId, { incoming: { account_uuid: 'acc-1' } })
    assert.equal(decision.skip, true)
    assert.equal(decision.reason, 'already_initialized')
    assert.equal(summarizeOfficialCcHome(home).has_machine_id, false)
    assert.equal(fs.readFileSync(file, 'utf8'), bytes)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('bootstrap stages native ARM64 Claude Code from pulled CRAG on Linux ARM64 hosts without switching wrapper', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cc-stage-crag-'))
  try {
    const vm = { id: 'vm-01', dataplane: 'wrap' }
    const home = path.join(root, 'vms', vm.id, 'cli-home')
    fs.mkdirSync(path.join(home, '.kin'), { recursive: true })
    fs.writeFileSync(path.join(home, '.kin', 'kin-kernel'), '#!/bin/sh\nexec wrap\n', { mode: 0o755 })
    const runtimeEnv = { arch: 'arm64', platform: 'linux', dockerDefaultPlatform: 'linux/amd64' }

    const missing = ensureOfficialCcNativeCli(root, vm, home, runtimeEnv)
    assert.equal(fs.existsSync(missing), false)

    seedEncryptedPackage(root, { arch: 'amd64' })
    assert.equal(fs.existsSync(ensureOfficialCcNativeCli(root, vm, home, runtimeEnv)), false)
    seedEncryptedPackage(root, { arch: 'arm64' })
    const staged = ensureOfficialCcNativeCli(root, vm, home, runtimeEnv)
    assert.equal(fs.existsSync(staged), true)
    assert.equal(fs.readFileSync(staged).readUInt16LE(18), 183)
    assert.equal(fs.readFileSync(path.join(home, '.kin', 'kin-kernel'), 'utf8'), '#!/bin/sh\nexec wrap\n')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('official CC bootstrap disables core dumps, skips cross-arch qemu-user emulation, and surfaces crash stderr (#1987)', async () => {
  assert.deepEqual(wrapOfficialCcNoCoreCmd(['/path/to/claude', '--version']), [
    'sh',
    '-c',
    'ulimit -c 0 2>/dev/null; exec "$@"',
    '_',
    '/path/to/claude',
    '--version',
  ])

  const bunStderr = [
    'ASSERTION FAILED: MemoryExhaustion: Crash intentionally because memory is exhausted.',
    'failureMode != AllocationFailureMode::Assert',
    '============================================================',
    'Bun v1.4.4 (424a542a9) Linux x64',
    'panic(main thread): abort() called',
    'oh no: Bun has crashed. This indicates a bug in Bun, not your code.',
    'qemu: uncaught target signal 6 (Aborted)',
  ].join('\n')
  const summary = summarizeOfficialCcStderr(bunStderr, 137)
  assert.match(summary, /official claude exit 137:/)
  assert.match(summary, /ASSERTION FAILED: MemoryExhaustion/)
  assert.match(summary, /panic\(main thread\): abort\(\) called/)
  assert.equal(summarizeOfficialCcStderr('   \n===\n  ', 137), null)

  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cc-arm64-'))
  try {
    const vmId = 'vm-arm64'
    const vm = { id: vmId, dataplane: 'wrap', runtime: { arch: 'amd64' } }
    fs.mkdirSync(path.join(root, 'vms', vmId, 'cli-home', '.claude'), { recursive: true })
    fs.writeFileSync(path.join(root, 'vms', vmId + '.json'), JSON.stringify(vm))
    const markerFile = path.join(root, 'vms', vmId, 'cli-home', '.claude', 'projects-sentinel')
    fs.writeFileSync(markerFile, 'keep')

    // Linux ARM64 runs these slots natively; emulation remains on macOS hosts.
    const mismatch = officialCcArchMismatch(root, vm, { arch: 'arm64', platform: 'darwin' })
    assert.equal(mismatch?.reason, 'arch_mismatch_emulated')
    assert.equal(mismatch?.hostArch, 'arm64')
    assert.equal(mismatch?.slotArch, 'amd64')

    assert.equal(officialCcArchMismatch(root, vm, { arch: 'arm64', platform: 'linux' }), null)
    assert.equal(officialCcArchMismatch(root, vm, { arch: 'amd64' }), null)
    assert.equal(officialCcArchMismatch(root, { ...vm, runtime_type: 'kvm' }, { arch: 'arm64' }), null)

    const scheduled = scheduleOfficialCcBootstrap({
      vmId,
      vm,
      projectRoot: root,
      config: { enabled: true },
      arch: 'arm64',
      platform: 'darwin',
    })
    assert.equal(scheduled.scheduled, false)
    assert.equal(scheduled.reason, 'arch_mismatch_emulated')
    assert.match(scheduled.error, /host arm64, slot amd64/)

    const res = await runOfficialCcBootstrap({
      vmId,
      projectRoot: root,
      config: { enabled: true },
      arch: 'arm64',
      platform: 'darwin',
    })
    assert.equal(res.ok, false)
    assert.equal(res.skipped, true)
    assert.equal(res.reason, 'arch_mismatch_emulated')
    assert.equal(res.status?.status, 'skipped')
    assert.equal(res.status?.step, 'arch_check')
    assert.match(res.status?.error || '', /cross-arch emulation/)
    assert.equal(fs.existsSync(markerFile), true, 'must not wipe home when failing fast on arch mismatch')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('official CC bootstrap resolves dynamic 2.1.337 binary on fresh install, 2.1.321->2.1.337 upgrade, custom-os store, and cluster slots', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cc-337-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const arch = process.arch === 'arm64' ? 'arm64' : 'amd64'
  seedEncryptedPackage(root, {
    arch,
    revision: '6.0.6',
    softwareVersion: '6.0.6',
    claudeVersion: '2.1.337',
  })

  // 1. Fresh 2.1.337 local slot (no 2.1.321 dir on disk)
  const localVm = { id: 'vm-337', dataplane: 'crag', runtime: { arch } }
  const home = path.join(root, 'vms', localVm.id, 'cli-home')
  fs.mkdirSync(path.join(home, '.kin'), { recursive: true })
  const staged = ensureOfficialCcNativeCli(root, localVm, home)
  assert.equal(staged, path.join(home, '.kin', 'crag-v2', 'claude-code-2.1.337', 'claude'))
  assert.equal(fs.existsSync(staged), true)
  assert.equal(officialCcNativeCli(home), staged)

  const dockerArgs = buildOfficialCcDockerArgs({
    vmId: localVm.id,
    vm: localVm,
    uid: 10001,
    gid: 987,
    projectRoot: root,
  })
  assert.ok(dockerArgs.includes('/home/kincli/.kin/crag-v2/claude-code-2.1.337/claude'))
  const resident = buildOfficialCcResidentLaunch({
    vmId: localVm.id,
    vm: localVm,
    uid: 10001,
    gid: 987,
    projectRoot: root,
  })
  assert.equal(resident.bin, '/home/kincli/.kin/crag-v2/claude-code-2.1.337/claude')

  // 2. Upgraded slot where both 2.1.321 and 2.1.337 dirs exist on disk
  fs.mkdirSync(path.join(home, '.kin', 'crag-v2', 'claude-code-2.1.321'), { recursive: true })
  fs.writeFileSync(path.join(home, '.kin', 'crag-v2', 'claude-code-2.1.321', 'claude'), 'old', { mode: 0o755 })
  assert.equal(officialCcNativeCli(home), staged)

  // 3. Custom-OS slot uses /opt/kin/store/claude/current in guest and store/claude/versions/2.1.337/claude on host
  const customVm = { id: 'vm-custom', kernel: 'crag-debian13', dataplane: 'crag', runtime: { arch } }
  const customHome = path.join(root, 'vms', customVm.id, 'cli-home')
  const customArgs = buildOfficialCcDockerArgs({
    vmId: customVm.id,
    vm: customVm,
    uid: 10002,
    gid: 987,
    projectRoot: root,
  })
  assert.ok(customArgs.includes('/opt/kin/store/claude/current'))
  const customHostBin = path.join(root, 'store', 'claude', 'versions', '2.1.337', 'claude')
  assert.equal(officialCcNativeCli(customHome, { projectRoot: root, vm: customVm }), customHostBin)
  assert.equal(summarizeOfficialCcHome(customHome, { projectRoot: root, vm: customVm }).has_cli_node, false)
  fs.mkdirSync(path.dirname(customHostBin), { recursive: true })
  fs.writeFileSync(customHostBin, 'elf-337', { mode: 0o555 })
  assert.equal(summarizeOfficialCcHome(customHome, { projectRoot: root, vm: customVm }).has_cli_node, true)

  // 4. Cluster bakedKernel slot resolves /opt/kin-live/crag-v2/claude-code-2.1.337/claude
  const clusterVm = { id: 'vm-node', node_id: 'node-a', dataplane: 'crag', runtime: { arch } }
  const clusterArgs = buildOfficialCcDockerArgs({
    vmId: clusterVm.id,
    vm: clusterVm,
    uid: 10003,
    gid: 987,
    projectRoot: root,
  })
  assert.ok(clusterArgs.includes('/opt/kin-live/crag-v2/claude-code-2.1.337/claude'))
  assert.equal(
    buildOfficialCcResidentLaunch({ vmId: clusterVm.id, vm: clusterVm, uid: 10003, gid: 987, projectRoot: root }).bin,
    '/opt/kin-live/crag-v2/claude-code-2.1.337/claude',
  )
})

test('runOfficialCcBootstrap invokes 2.1.337 binary for version probe and hello turn and forwards projectRoot/homeDir to runTurn', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cc-bootstrap-337-'))
  const prevPath = process.env.PATH
  t.after(() => {
    process.env.PATH = prevPath
    fs.rmSync(root, { recursive: true, force: true })
  })
  const arch = process.arch === 'arm64' ? 'arm64' : 'amd64'
  seedEncryptedPackage(root, {
    arch,
    revision: '6.0.6',
    softwareVersion: '6.0.6',
    claudeVersion: '2.1.337',
  })
  const vmId = 'vm-337'
  const vm = { id: vmId, dataplane: 'crag', runtime: { arch } }
  const homeDir = path.join(root, 'vms', vmId, 'cli-home')
  fs.mkdirSync(path.join(homeDir, '.claude'), { recursive: true })
  fs.writeFileSync(path.join(root, 'vms', `${vmId}.json`), JSON.stringify(vm))
  fs.writeFileSync(
    path.join(homeDir, '.claude', 'credentials.json'),
    JSON.stringify({
      claudeAiOauth: {
        accessToken: 'at-337',
        refreshToken: 'rt-337',
        expiresAt: Date.now() + 3_600_000,
        scopes: ['user:profile', 'user:inference'],
      },
    }),
  )

  const fakeBin = path.join(root, 'fake-bin')
  const dockerLog = path.join(root, 'docker-calls.jsonl')
  fs.mkdirSync(fakeBin, { recursive: true })
  fs.writeFileSync(
    path.join(fakeBin, 'docker'),
    `#!/usr/bin/env node
const fs = require('node:fs')
const args = process.argv.slice(2)
fs.appendFileSync(${JSON.stringify(dockerLog)}, JSON.stringify(args) + '\\n')
if (args.includes('--version')) {
  console.log('2.1.337 (Claude Code)')
} else {
  console.log(JSON.stringify({ type: 'result', is_error: false }))
}
`,
    { mode: 0o755 },
  )
  process.env.PATH = `${fakeBin}:${prevPath}`

  const res = await runOfficialCcBootstrap({
    vmId,
    projectRoot: root,
    config: {
      enabled: true,
      wipe: false,
      apply_seed: false,
      reconcile_fingerprint: false,
      sync_telemetry: false,
      resident: false,
    },
    arch,
    slotOauth: async () => ({
      ok: true,
      body: {
        five_hour: { utilization: 5 },
        seven_day: { utilization: 10 },
        seven_day_sonnet: null,
        extra_usage: null,
      },
    }),
  })
  assert.equal(res.ok, true, res.error || '')
  const calls = fs.readFileSync(dockerLog, 'utf8').trim().split('\n').map(JSON.parse)
  assert.ok(
    calls.some(
      (argv) => argv.includes('/home/kincli/.kin/crag-v2/claude-code-2.1.337/claude') && argv.includes('--version'),
    ),
  )
  assert.ok(
    calls.some((argv) => argv.includes('/home/kincli/.kin/crag-v2/claude-code-2.1.337/claude') && argv.includes('-p')),
  )
  assert.equal(
    calls.some((argv) => argv.some((a) => String(a).includes('2.1.321'))),
    false,
  )
  // Verify the usage fallback closure in runOfficialCcBootstrap forwards projectRoot & homeDir to runTurn.
  const src = fs.readFileSync(
    path.resolve(import.meta.dirname, '../../src/lib/oauth/official-cc-bootstrap.mjs'),
    'utf8',
  )
  assert.match(src, /runTurn\(\{[\s\S]*?projectRoot,[\s\S]*?homeDir,[\s\S]*?\}\)/)
})
