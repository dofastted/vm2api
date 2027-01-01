import test from 'node:test'
import assert from 'node:assert/strict'
import { execFile } from 'node:child_process'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { promisify } from 'node:util'

const exec = promisify(execFile)

const composePath = path.resolve(import.meta.dirname, '../../docker-compose.yml')

const script = path.resolve(import.meta.dirname, '../../scripts/panel-upgrade.sh')

const FAKE_DOCKER = String.raw`#!/usr/bin/env node
const fs = require('node:fs')
const { spawnSync } = require('node:child_process')
const args = process.argv.slice(2)
const recorded = [...args, '--compose-file-env', process.env.COMPOSE_FILE || '']
if (process.env.DOCKER_DEFAULT_PLATFORM) {
  recorded.push('--docker-default-platform', process.env.DOCKER_DEFAULT_PLATFORM)
}
if (args[0] === 'compose' && args.includes('run')) {
  recorded.push('--run-tag', process.env.VM2API_IMAGE_TAG || '')
}
if (args[0] === 'compose' && args.includes('pull')) {
  recorded.push('--pull-tag', process.env.VM2API_IMAGE_TAG || '')
}
fs.appendFileSync(process.env.TEST_LOG, JSON.stringify(recorded) + '\n')
if (args[0] === 'compose') {
  if (args.includes('pull') && process.env.FAIL_PULL === '1') process.exit(1)
  // The old-Node-settings check in the target image: 78 is kin-gateway's refusal.
  if (args.includes('run')) process.exit(Number(process.env.PREFLIGHT_EXIT || 0))
  if (args.includes('build') && process.env.STAGE_DURING_BUILD === '1') {
    fs.writeFileSync('docker-compose.build.yml', 'old compose\n')
    const r = spawnSync('git', ['add', 'docker-compose.build.yml'])
    process.exit(r.status === 0 ? 1 : 2)
  }
  if (args.includes('build') && process.env.FAIL_BUILD === '1') process.exit(1)
  if (args.includes('config')) {
    if (process.env.FAIL_CONFIG === '1') process.exit(1)
    const volumes = process.env.HAS_CRAG_BIND === '1' ? [{ target: '/run/crag-host-machine-id' }] : []
    console.log(JSON.stringify({ services: { vm2api: { volumes } } }))
  }
  if (args.includes('up') && process.env.STALE_BACKEND !== '1') {
    if (args.includes('--no-build')) {
      if (process.env.FAIL_ROLLBACK === '1') process.exit(1)
      fs.writeFileSync(process.env.BOOT_VERSION, 'v1.2.6')
    } else {
      fs.writeFileSync(process.env.BOOT_VERSION, 'v1.2.7')
      if (process.env.FAIL_UP === '1') process.exit(1)
    }
  }
} else if (args[0] === 'image' && args[1] === 'tag') {
  process.exit(args[2] === 'sha256:' + 'a'.repeat(64) && args[3] === 'vm2api-rollback:' + 'a'.repeat(64) ? 0 : 1)
} else if (args[0] === 'inspect') {
  if (args.includes('{{.Image}}')) {
    console.log('sha256:' + 'a'.repeat(64))
    process.exit(0)
  }
  console.log(process.env.SAME_CONTAINER === '1' ? 'old-id' : 'new-id')
} else if (args[0] === 'exec') {
  const interactive = args[1] === '-i'
  const fullCmd = args.slice(interactive ? 3 : 2)
  const cmd = args.slice(interactive ? 4 : 3)
  // FAKE_GATEWAY_CLI says which images carry the kin-gateway subcommands: the one being
  // replaced ('before'), its replacement ('after'), 'both', or neither.
  const upgraded = fs.readFileSync(process.env.BOOT_VERSION, 'utf8') === 'v1.2.7'
  const hasCli = [upgraded ? 'after' : 'before', 'both'].includes(process.env.FAKE_GATEWAY_CLI)
  if (fullCmd[0] === 'sh' && String(fullCmd[2]).includes('grep -qaF')) process.exit(hasCli ? 0 : 1)
  if (fullCmd[0] === '/opt/vm2api/image-bin/kin-gateway') {
    const [, sub, mode] = fullCmd
    if (sub === 'upgrade-probe' && mode === 'drain') {
      if (process.env.DRAIN_TIMEOUT === '1') {
        console.error('drain timeout: vm-01')
        process.exit(1)
      }
      if (process.env.LOST_DRAIN || process.env.LEGACY_TARGET) {
        fs.mkdirSync('data', { recursive: true })
        fs.writeFileSync('data/panel-upgrade.json', JSON.stringify({owner: process.env.OTHER_OWNER || fullCmd[3]}))
      }
      if (process.env.LOST_DRAIN) process.exit(1)
      console.log('v1.2.6')
      process.exit(0)
    }
    if (sub === 'upgrade-probe' && mode === 'resume') {
      if (upgraded && process.env.LEGACY_TARGET) process.exit(hasCli ? 64 : 127)
      if (process.env.FAIL_RESUME) process.exit(1)
      if (process.env.LOST_DRAIN) fs.unlinkSync('data/panel-upgrade.json')
      process.exit(0)
    }
    if (sub === 'upgrade-probe' && mode === '--help') {
      console.log(upgraded && process.env.LEGACY_TARGET ? 'upgrade-probe verify' : 'upgrade-probe resume <operation>')
      process.exit(0)
    }
    if (!hasCli) process.exit(99)
    if (sub === 'upgrade-probe' && mode === 'verify') {
      if (fullCmd[3] !== fs.readFileSync(process.env.BOOT_VERSION, 'utf8')) process.exit(1)
      if (!upgraded && process.env.FAIL_OLD_VERIFY === '1') process.exit(1)
    }
    if (sub === 'upgrade-probe' && mode === 'snapshot') console.log('["vm-01"]')
    if (sub === 'crag-os-sync' && fullCmd.includes('--check')) process.exit(process.env.CRAG_OS_UP_TO_DATE === '1' ? 0 : 1)
    if (sub === 'update-crag' && process.env.FAIL_UPDATE_CRAG === '1') process.exit(1)
    if (sub === 'vm-maintain' && process.env.FAIL_VM_MAINTAIN === '1') process.exit(1)
    process.exit(0)
  }
  if (fullCmd[0] === 'test' && fullCmd[1] === '!' && fullCmd[2] === '-x') process.exit(hasCli ? 1 : 0)
  if (fullCmd[0] === 'test' && fullCmd[1] === '-f' && String(fullCmd[2]).includes('update-crag.mjs')) {
    process.exit(process.env.HAS_UPDATE_CRAG === '1' ? 0 : 1)
  }
  if (fullCmd[0] === 'test' && fullCmd[1] === '-f' && String(fullCmd[2]).includes('fetch-payload.mjs')) {
    process.exit(process.env.HAS_FETCH_PAYLOAD === '1' ? 0 : 1)
  }
  if (fullCmd[0] === 'test' && fullCmd[1] === '-f' && String(fullCmd[2]).includes('vm-maintain.mjs')) {
    process.exit(process.env.HAS_VM_MAINTAIN === '1' ? 0 : 1)
  }
  // Run the real Python snippets; the installer download is pointed at the fixture server.
  if (fullCmd[0] === 'python3') {
    const argv = fullCmd.slice(1)
    if (String(argv.at(-1)).endsWith('/deploy/install.sh')) {
      fs.appendFileSync(process.env.TEST_LOG, JSON.stringify(['installer-url', argv.at(-1)]) + '\n')
      argv[argv.length - 1] = 'http://127.0.0.1:' + process.env.PORT + '/installer?url=' + encodeURIComponent(argv.at(-1))
    }
    const r = spawnSync('python3', argv, { stdio: 'inherit' })
    process.exit(r.status ?? 1)
  }
  if (fullCmd[0] === 'node' && String(fullCmd[1]).includes('update-crag.mjs')) {
    process.exit(process.env.FAIL_UPDATE_CRAG === '1' ? 1 : 0)
  }
  if (fullCmd[0] === 'node' && String(fullCmd[1]).includes('fetch-payload.mjs')) {
    if (fullCmd.includes('--check')) {
      process.exit(process.env.CRAG_OS_UP_TO_DATE === '1' ? 0 : 1)
    }
    process.exit(process.env.FAIL_FETCH_PAYLOAD === '1' ? 1 : 0)
  }
  if (cmd.some((part) => String(part).includes('fleet-services.mjs'))) process.exit(0)
  if (fullCmd[0] === 'node' && String(fullCmd[1]).includes('vm-maintain.mjs')) {
    process.exit(process.env.FAIL_VM_MAINTAIN === '1' ? 1 : 0)
  }
  const result = spawnSync(process.execPath, cmd, { stdio: 'inherit' })
  process.exit(result.status ?? 1)
} else { process.exit(2) }
`

async function runUpgrade({
  source = true,
  arch = 'amd64',
  override,
  env = {},
  dotEnvExtra = '',
  conflict,
  cleanRouting = false,
  routingConflict = false,
  originRemote = false,
  linkedEnvChange = false,
  gitFile = false,
} = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-upgrade space-'))
  const bin = path.join(root, 'fake-bin')
  const log = path.join(root, 'calls.jsonl')
  const bootVersion = path.join(root, 'boot-version')
  const server = http.createServer((req, res) => {
    res.setHeader('Content-Type', 'application/json')
    if (req.url === '/health') {
      res.end('{"status":"ok"}')
    } else if (req.url.startsWith('/installer?')) {
      if (env.FAIL_INSTALLER === '1') return res.writeHead(404).end('missing')
      res.end('#!/usr/bin/env bash\n# installer ' + new URL(req.url, 'http://fixture').searchParams.get('url') + '\n')
    } else if (req.url === '/api/panel/version' && req.headers.authorization === 'Bearer test-key') {
      res.end(JSON.stringify({ ok: true, data: { current_tag: fs.readFileSync(bootVersion, 'utf8') } }))
    } else if (req.url === '/api/panel/vms' && req.headers.authorization === 'Bearer test-key') {
      res.end(
        JSON.stringify({
          ok: true,
          data:
            env.LEGACY_SLOT_LIST === '1'
              ? [{ id: 'vm-01', status: 'running' }]
              : { items: env.NO_SLOTS === '1' ? [] : [{ id: 'vm-01', status: 'running' }] },
        }),
      )
    } else if (req.url === '/api/panel/vms/vm-01' && req.headers.authorization === 'Bearer test-key') {
      const upgraded = fs.readFileSync(bootVersion, 'utf8') === 'v1.2.7'
      const broken = env.PREEXISTING_SLOT_FAILURE === '1' || (upgraded && env.BROKEN_SLOT === '1')
      res.end(
        JSON.stringify({
          ok: true,
          data: {
            kernel: {
              rust_health: {
                status: broken ? 401 : 200,
                process_up: !broken,
                healthy: true,
                reachable: !broken && env.BUSY_SLOT !== '1',
                ready_slots: env.BUSY_SLOT === '1' ? 0 : 20,
              },
            },
          },
        }),
      )
    } else {
      res.writeHead(401).end('{}')
    }
  })
  try {
    fs.mkdirSync(bin)
    fs.writeFileSync(path.join(bin, 'docker'), FAKE_DOCKER, { mode: 0o755 })
    const realGit = (await exec('sh', ['-c', 'command -v git'])).stdout.trim()
    const git = (...args) => exec(realGit, ['-C', root, ...args])
    fs.writeFileSync(
      path.join(bin, 'git'),
      `#!/bin/sh
exec ${realGit} "$@"
`,
      { mode: 0o755 },
    )
    fs.writeFileSync(path.join(bin, 'sleep'), '#!/bin/sh\nexit 0\n', { mode: 0o755 })
    fs.writeFileSync(path.join(root, 'VERSION'), '1.2.6\n')
    fs.writeFileSync(bootVersion, 'v1.2.6')
    fs.writeFileSync(path.join(root, '.env'), `VM2API_ADMIN_PASSWORD=keep-me\nVM2API_IMAGE_TAG=v1.2.6\n${dotEnvExtra}`)
    fs.mkdirSync(path.join(root, 'config'), { recursive: true })
    fs.writeFileSync(path.join(root, 'config/routing.json'), 'operator config\n')
    fs.writeFileSync(
      path.join(root, 'config/claude-code-spec.json'),
      JSON.stringify({ claude_version: '2.1.321' }) + '\n',
    )
    fs.writeFileSync(path.join(root, 'docker-compose.build.yml'), 'old compose\n')
    if (source) {
      await git('init', '-q', '-b', 'production')
      await git('config', 'user.name', 'Fixture')
      await git('config', 'user.email', 'fixture@invalid')
      if (originRemote) {
        await git('remote', 'add', 'origin', root)
        await git('config', 'url./nonexistent/.insteadOf', 'https://github.com/dofastted/vm2api.git')
      } else {
        await git('config', 'url.' + root + '.insteadOf', 'https://github.com/dofastted/vm2api.git')
      }
      fs.writeFileSync(path.join(root, '.gitignore'), 'operator.conf\n')
      fs.writeFileSync(path.join(root, '.dockerignore'), '*.md\n')
      fs.writeFileSync(path.join(root, 'Dockerfile'), 'FROM scratch\n')
      fs.writeFileSync(path.join(root, 'config/agy-acp-spec.json'), 'old Gemini protocol\n')
      fs.writeFileSync(path.join(root, 'config/routing.json'), 'old routing\n')
      if (linkedEnvChange) {
        fs.mkdirSync(path.join(root, 'a'))
        fs.mkdirSync(path.join(root, 'b'))
        fs.writeFileSync(path.join(root, 'a/config.env'), fs.readFileSync(path.join(root, '.env')))
        fs.writeFileSync(path.join(root, 'b/config.env'), 'WRONG_TENANT=1\n')
        fs.rmSync(path.join(root, '.env'))
        fs.symlinkSync('a', path.join(root, 'active'))
        fs.symlinkSync('active/config.env', path.join(root, '.env'))
        await git('add', '.env', 'active', 'a', 'b')
      }
      await git('add', 'config', 'VERSION', '.gitignore', '.dockerignore', 'Dockerfile', 'docker-compose.build.yml')
      await git('commit', '-qm', 'old release')
      await git('checkout', '--detach')
      fs.writeFileSync(path.join(root, 'VERSION'), '1.2.7\n')
      fs.writeFileSync(path.join(root, 'config/agy-acp-spec.json'), 'new Gemini protocol\n')
      fs.writeFileSync(path.join(root, 'config/claude-code-spec.json'), '{"claude_version":"2.1.337"}\n')
      fs.writeFileSync(path.join(root, 'docker-compose.build.yml'), 'new compose\n')
      if (cleanRouting || routingConflict) fs.writeFileSync(path.join(root, 'config/routing.json'), 'new routing\n')
      if (linkedEnvChange) {
        fs.unlinkSync(path.join(root, 'active'))
        fs.symlinkSync('b', path.join(root, 'active'))
      }
      if (conflict === 'ignored') {
        fs.writeFileSync(path.join(root, 'operator.conf'), 'release\n')
        await git('add', '-f', 'operator.conf')
      }
      await git('add', '-u')
      await git('commit', '-qm', 'new release')
      await git('tag', 'v1.2.7')
      await git('checkout', 'production')
      if (!cleanRouting || routingConflict) {
        fs.writeFileSync(path.join(root, 'config/routing.json'), 'operator config\n')
      }
      if (conflict === 'ignored') fs.writeFileSync(path.join(root, 'operator.conf'), 'operator secret\n')
      if (conflict === 'staged') {
        fs.writeFileSync(path.join(root, 'docker-compose.build.yml'), 'new compose\n')
        await git('add', 'docker-compose.build.yml')
      }
      if (gitFile) {
        fs.renameSync(path.join(root, '.git'), path.join(root, '.git-real'))
        fs.writeFileSync(path.join(root, '.git'), 'gitdir: .git-real\n')
      }
    }
    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
    const args = [
      script,
      root,
      'custom-stack',
      'custom-control',
      'old-id',
      'v1.2.7',
      arch,
      path.join(root, 'docker-compose.yml'),
      path.join(root, override || 'docker-compose.override.yml'),
    ]
    let result
    try {
      result = {
        ...(await exec('sh', args, {
          env: {
            ...process.env,
            PATH: `${bin}:${process.env.PATH}`,
            TMPDIR: root,
            TEST_LOG: log,
            BOOT_VERSION: bootVersion,
            KIN_DATA_DIR: path.join(root, 'data'),
            PORT: String(server.address().port),
            VM2API_API_KEY: 'test-key',
            KIN_RATE_REFILL: '1000',
            ...env,
          },
          timeout: 20000,
        })),
        code: 0,
      }
    } catch (error) {
      result = { code: error.code, stderr: error.stderr, stdout: error.stdout }
    }
    return {
      ...result,
      root,
      lease: fs.existsSync(path.join(root, 'data/panel-upgrade.json')),
      calls: fs.existsSync(log) ? fs.readFileSync(log, 'utf8').trim().split('\n').map(JSON.parse) : [],
      env: fs.readFileSync(path.join(root, '.env'), 'utf8'),
      installer: fs.existsSync(path.join(root, 'deploy/install.sh'))
        ? fs.readFileSync(path.join(root, 'deploy/install.sh'), 'utf8')
        : null,
      version: fs.readFileSync(path.join(root, 'VERSION'), 'utf8'),
      head: source ? (await git('branch', '--show-current')).stdout.trim() : null,
      composeIndex: source ? (await git('show', ':docker-compose.build.yml')).stdout : null,
      composeWork: fs.readFileSync(path.join(root, 'docker-compose.build.yml'), 'utf8'),
      agy: source ? fs.readFileSync(path.join(root, 'config/agy-acp-spec.json'), 'utf8') : null,
      ignore: source ? fs.readFileSync(path.join(root, '.dockerignore'), 'utf8') : null,
      temporaryIgnore: fs.existsSync(path.join(root, 'Dockerfile.dockerignore')),
      operatorFile: fs.existsSync(path.join(root, 'operator.conf'))
        ? fs.readFileSync(path.join(root, 'operator.conf'), 'utf8')
        : null,
      routing: fs.readFileSync(path.join(root, 'config/routing.json'), 'utf8'),
      claudeCodeSpec: fs.existsSync(path.join(root, 'config/claude-code-spec.json'))
        ? fs.readFileSync(path.join(root, 'config/claude-code-spec.json'), 'utf8')
        : '',
      cragOverlays: fs
        .readdirSync(root)
        .filter((file) => file.startsWith('.vm2api-crag-host-machine-id.'))
        .map((file) => ({ file, content: fs.readFileSync(path.join(root, file), 'utf8') })),
    }
  } finally {
    await new Promise((resolve) => server.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  }
}

test('lost drain acknowledgement releases the old gateway without recreating it', async () => {
  const result = await runUpgrade({ source: false, env: { FAKE_GATEWAY_CLI: 'both', LOST_DRAIN: '1' } })
  assert.equal(result.code, 1)
  assert.equal(result.calls.filter((args) => args.includes('up')).length, 0)
  assert.deepEqual([result.lease, cliCalls(result).at(-1)], [false, ['upgrade-probe', 'resume', 'old-id']])
})

test('verified legacy downgrade cleans only the matching maintenance record', async () => {
  for (const [cli, owner] of [
    ['both', ''],
    ['both', 'someone-else'],
    ['before', ''],
  ]) {
    const result = await runUpgrade({
      source: false,
      env: { FAKE_GATEWAY_CLI: cli, LEGACY_TARGET: '1', OTHER_OWNER: owner },
    })
    assert.deepEqual([result.code, result.lease], [owner ? 75 : 0, !!owner])
    assert.ok(result.calls.some((args) => args.includes('verify')))
  }
})

test('one-click upgrade drains after preparation and releases maintenance immediately after verification', async () => {
  const result = await runUpgrade({ source: false, env: { FAKE_GATEWAY_CLI: 'both' } })
  assert.equal(result.code, 0, result.stderr)
  const steps = ['pull', 'run', 'drain', 'up', 'verify', 'resume', 'fleet-services']
  assert.deepEqual(
    result.calls.flatMap((args) => steps.filter((step) => args.includes(step))),
    steps,
  )
  const lost = await runUpgrade({ source: false, env: { FAKE_GATEWAY_CLI: 'both', FAIL_RESUME: '1' } })
  assert.equal(lost.code, 75)
  assert.equal(lost.calls.filter((args) => args.includes('up')).length, 1)
})

test('drain timeout leaves both types of installation on the old version', async () => {
  for (const source of [true, false]) {
    const result = await runUpgrade({ source, env: { DRAIN_TIMEOUT: '1', FAKE_GATEWAY_CLI: 'both' } })
    assert.equal(result.code, 1)
    assert.match(result.stderr, /vm-01/)
    assert.equal(result.calls.filter((args) => args.includes('up')).length, 0)
    assert.equal(result.version, '1.2.6\n')
    assert.match(result.env, /^VM2API_IMAGE_TAG=v1\.2\.6$/m)
    if (source) assert.equal(result.head, 'production')
  }
})

test('failed replacement verifies the previous image before resuming and keeps failed rollbacks closed', async () => {
  for (const fault of [{}, { FAIL_ROLLBACK: '1' }, { FAIL_OLD_VERIFY: '1' }]) {
    const result = await runUpgrade({ source: false, env: { FAKE_GATEWAY_CLI: 'both', FAIL_UP: '1', ...fault } })
    assert.equal(result.code, 1)
    const replacements = result.calls.filter((args) => args.includes('up'))
    assert.equal(replacements.length, 2)
    assert.ok(replacements[1].includes('--no-build') && replacements[1].includes('--no-deps'))
    assert.match(result.env, /^VM2API_IMAGE_TAG=v1\.2\.6$/m)
    const resumed = result.calls.filter((args) => args.includes('resume'))
    assert.equal(resumed.length, Object.keys(fault).length ? 0 : 1)
    if (resumed.length) assert.deepEqual(cliCalls(result).at(-2), ['upgrade-probe', 'verify', 'v1.2.6', '["vm-01"]'])
  }
})

test('source upgrade builds the backend, preserves overrides, recreates it, and verifies its HTTP version', async () => {
  const result = await runUpgrade()
  assert.equal(result.code, 0, result.stderr)
  const build = result.calls.find((args) => args.includes('build'))
  assert.match(
    build.at(-1),
    new RegExp(`${result.root}/docker-compose.override.yml:${result.root}/docker-compose.build.yml`),
  )
  assert.ok(build.includes('--project-name'))
  assert.ok(build.includes('custom-stack'))
  const up = result.calls.find((args) => args.includes('up'))
  assert.ok(up.includes('--force-recreate'))
  assert.ok(up.includes('--no-deps'))
  const timeoutIdx = up.indexOf('-t')
  assert.ok(
    timeoutIdx !== -1,
    'panel upgrade must pass an explicit stop timeout so pre-existing containers are not SIGKILLed at 10s',
  )
  assert.equal(up[timeoutIdx + 1], '45')
  assert.ok(up.includes('vm2api'))
  assert.ok(result.calls.some((args) => args[0] === 'exec'))
  assert.match(result.stdout, /restarted and verified at v1\.2\.7/)
  assert.match(result.env, /VM2API_ADMIN_PASSWORD=keep-me/)
  assert.equal(result.routing, 'operator config\n', 'release checkout must preserve live routing config')
})

test('old Node settings stop an upgrade before the control plane or .env changes', async () => {
  for (const source of [false, true]) {
    const result = await runUpgrade({ source, env: { PREFLIGHT_EXIT: '78' } })
    assert.equal(result.code, 78, `source=${source}: ${result.stderr}`)
    assert.ok(result.calls.some((args) => args.includes('run')))
    assert.ok(!result.calls.some((args) => args.includes('up')))
    assert.match(result.env, /VM2API_IMAGE_TAG=v1\.2\.6\n/)
    assert.equal(result.version, '1.2.6\n')
    if (source) assert.equal(result.head, 'production')
  }
})

test('the Node check runs in the target image and its own failure does not block', async () => {
  const result = await runUpgrade({ source: false, env: { PREFLIGHT_EXIT: '1' } })
  assert.equal(result.code, 0, result.stderr)
  const run = result.calls.find((args) => args.includes('run'))
  assert.equal(run[run.indexOf('--run-tag') + 1], 'v1.2.7')
  assert.ok(result.calls.some((args) => args.includes('up')))
})

test('failed backend build never replaces the running control plane', async () => {
  const result = await runUpgrade({ env: { FAIL_BUILD: '1' } })
  assert.equal(result.code, 1)
  assert.ok(!result.calls.some((args) => args.includes('up')))
  assert.equal(result.head, 'production')
  assert.equal(result.version, '1.2.6\n')
  assert.equal(result.agy, 'old Gemini protocol\n')
  assert.equal(result.routing, 'operator config\n')
  assert.equal(result.ignore, '*.md\n')
  assert.equal(result.temporaryIgnore, false)
  assert.match(result.env, /VM2API_ADMIN_PASSWORD=keep-me/)
})

test('source release defaults advance without overwriting local configuration', async () => {
  const result = await runUpgrade({ cleanRouting: true })
  assert.equal(result.code, 0, result.stderr)
  assert.equal(result.routing, 'new routing\n')
  assert.equal(result.agy, 'new Gemini protocol\n')
  assert.equal(result.ignore, '*.md\n')
  assert.equal(result.temporaryIgnore, false)
})

test('operator-edited routing.json survives a release that also changes it while other defaults advance', async () => {
  const result = await runUpgrade({ routingConflict: true })
  assert.equal(result.code, 0, result.stderr)
  assert.equal(result.routing, 'operator config\n')
  assert.equal(result.agy, 'new Gemini protocol\n')
  assert.equal(JSON.parse(result.claudeCodeSpec).claude_version, '2.1.337')
  assert.match(result.stderr, /Kept the operator-modified config\/routing\.json/)
})

test('failed build restores both the checkout and an operator edit the release also changed', async () => {
  const result = await runUpgrade({ routingConflict: true, env: { FAIL_BUILD: '1' } })
  assert.equal(result.code, 1)
  assert.equal(result.head, 'production')
  assert.equal(result.routing, 'operator config\n')
  assert.equal(result.agy, 'old Gemini protocol\n')
  assert.ok(!result.calls.some((args) => args.includes('up')))
})

test('a checkout that git refuses puts the set-aside operator routing edit back', async () => {
  const result = await runUpgrade({ routingConflict: true, conflict: 'ignored' })
  assert.equal(result.code, 1)
  assert.equal(result.head, 'production')
  assert.equal(result.routing, 'operator config\n')
  assert.equal(result.operatorFile, 'operator secret\n')
  assert.ok(!result.calls.some((args) => args.includes('build') || args.includes('up')))
})

test('source upgrade fetches the release from the install remote, not a hard-coded URL', async () => {
  const result = await runUpgrade({ originRemote: true })
  assert.equal(result.code, 0, result.stderr)
  assert.equal(result.version, '1.2.7\n')
  assert.equal(result.agy, 'new Gemini protocol\n')
})

test('source checkout preserves staged edits even when they match the new release', async () => {
  const result = await runUpgrade({ conflict: 'staged' })
  assert.equal(result.code, 1)
  assert.equal(result.head, 'production')
  assert.equal(result.composeIndex, 'new compose\n')
  assert.equal(result.composeWork, 'new compose\n')
  assert.ok(!result.calls.some((args) => args.includes('build') || args.includes('up')))
})

test('source checkout refuses ignored file collisions and changes to intermediate .env links', async () => {
  for (const options of [{ conflict: 'ignored' }, { linkedEnvChange: true }]) {
    const result = await runUpgrade(options)
    assert.equal(result.code, 1)
    assert.equal(result.head, 'production')
    assert.match(result.env, /VM2API_ADMIN_PASSWORD=keep-me/)
    assert.ok(!result.calls.some((args) => args.includes('build') || args.includes('up')))
    if (options.conflict) assert.equal(result.operatorFile, 'operator secret\n')
  }
})

test('failed build leaves newly staged work intact when rollback would consume it', async () => {
  const result = await runUpgrade({ env: { STAGE_DURING_BUILD: '1' } })
  assert.equal(result.code, 1)
  assert.equal(result.head, '')
  assert.equal(result.version, '1.2.7\n')
  assert.equal(result.composeIndex, 'old compose\n')
  assert.equal(result.composeWork, 'old compose\n')
  assert.match(result.stderr, /Could not safely restore source/)
  assert.ok(!result.calls.some((args) => args.includes('up')))
})

test('a gitfile installation remains a source upgrade', async () => {
  const result = await runUpgrade({ gitFile: true })
  assert.equal(result.code, 0, result.stderr)
  assert.ok(result.calls.some((args) => args.includes('build')))
  assert.ok(!result.calls.some((args) => args.includes('pull')))
})

test('unchanged container ID cannot be reported as a successful restart', async () => {
  const result = await runUpgrade({ env: { SAME_CONTAINER: '1' } })
  assert.equal(result.code, 1)
  assert.match(result.stderr, /did not replace/)
  assert.equal(result.version, '1.2.6\n')
  assert.equal(result.head, 'production')
  assert.ok(!result.calls.some((args) => args.includes('verify') && args.includes('v1.2.7')))
  assert.match(result.stderr, /Rolled back and verified v1\.2\.6/)
})

test('a healthy but stale backend is an upgrade failure', async () => {
  const result = await runUpgrade({ source: false, env: { STALE_BACKEND: '1' } })
  assert.equal(result.code, 1)
  assert.match(result.stderr, /did not become healthy at v1\.2\.7/)
  assert.equal(result.version, '1.2.6\n', 'do not advance the host VERSION on failure')
})

test('a new backend version with broken kernel auth cannot report upgrade success', async () => {
  const result = await runUpgrade({ source: false, env: { BROKEN_SLOT: '1' } })
  assert.equal(result.code, 1)
  assert.match(result.stdout, /Recording healthy slot kernels before upgrade: \["vm-01"\]/)
  assert.match(result.stderr, /Previously healthy slot vm-01 failed kernel verification/)
  assert.equal(result.version, '1.2.6\n')
  assert.match(result.stderr, /Rolled back and verified v1\.2\.6/)
  assert.match(result.env, /^VM2API_IMAGE_TAG=v1\.2\.6$/m)
})

test('busy but healthy kernels survive upgrade verification', async () => {
  const result = await runUpgrade({ env: { BUSY_SLOT: '1' } })
  assert.equal(result.code, 0, result.stderr)
  assert.match(result.stdout, /Previously healthy slot kernels verified: \["vm-01"\]/)
})

test('legacy array slot lists are still verified during updates', async () => {
  const result = await runUpgrade({ env: { LEGACY_SLOT_LIST: '1', BROKEN_SLOT: '1' } })
  assert.equal(result.code, 1)
  assert.match(result.stderr, /Previously healthy slot vm-01 failed kernel verification/)
})

test('empty installations and already unhealthy slots do not become false upgrade regressions', async () => {
  for (const env of [{ NO_SLOTS: '1' }, { PREEXISTING_SLOT_FAILURE: '1' }]) {
    const result = await runUpgrade({ env })
    assert.equal(result.code, 0, result.stderr)
    assert.match(result.stdout, /Recording healthy slot kernels before upgrade: \[\]/)
  }
})

test('image upgrade pulls the pinned ARM64 release and records VERSION only after verification', async () => {
  const result = await runUpgrade({ source: false, arch: 'arm64' })
  assert.equal(result.code, 0, result.stderr)
  assert.match(result.env, /VM2API_IMAGE_TAG=v1\.2\.7-arm64/)
  assert.match(result.env, /VM2API_ADMIN_PASSWORD=keep-me/)
  assert.ok(result.calls.some((args) => args.includes('pull')))
  assert.ok(!result.calls.some((args) => args.includes('build')))
  assert.equal(result.version, '1.2.7\n')
  assert.equal(result.cragOverlays.length, 1)
  const [overlay] = result.cragOverlays
  assert.match(
    overlay.content,
    /source: "\$\{VM2API_CRAG_HOST_ID_FILE:-\/etc\/machine-id\}"\n\s+target: \/run\/crag-host-machine-id\n\s+read_only: true/,
  )
  assert.match(overlay.content, /create_host_path: false/)
  const up = result.calls.find((args) => args.includes('up'))
  assert.deepEqual(up.at(-1).split(':'), [
    path.join(result.root, 'docker-compose.yml'),
    path.join(result.root, 'docker-compose.override.yml'),
    path.join(result.root, overlay.file),
  ])
})

test('image upgrade refreshes the host deploy/install.sh to the verified tag (#4773)', async () => {
  const result = await runUpgrade({ source: false })
  assert.equal(result.code, 0, result.stderr)
  assert.equal(
    result.installer,
    '#!/usr/bin/env bash\n# installer https://raw.githubusercontent.com/dofastted/vm2api/v1.2.7/deploy/install.sh\n',
  )
  const failed = await runUpgrade({ source: false, env: { FAIL_INSTALLER: '1' } })
  assert.equal(failed.code, 0, failed.stderr)
  assert.equal(failed.installer, null)
  assert.match(failed.stderr, /WARNING: could not refresh deploy\/install\.sh to v1\.2\.7/)
  const sourceRun = await runUpgrade()
  assert.equal(sourceRun.code, 0, sourceRun.stderr)
  assert.ok(!sourceRun.calls.some((args) => args[0] === 'installer-url'))
})

test('failed image pull leaves the installed tag and operator .env intact', async () => {
  for (const arch of ['arm64', 'amd64']) {
    const result = await runUpgrade({ source: false, arch, env: { FAIL_PULL: '1' }, dotEnvExtra: 'OTHER=keep\n' })
    const pull = result.calls.find((args) => args.includes('pull'))
    assert.equal(result.code, 1)
    assert.equal(result.env, 'VM2API_ADMIN_PASSWORD=keep-me\nVM2API_IMAGE_TAG=v1.2.6\nOTHER=keep\n')
    assert.equal(result.version, '1.2.6\n')
    assert.equal(pull.at(-1), arch === 'arm64' ? 'v1.2.7-arm64' : 'v1.2.7')
    assert.ok(!result.calls.some((args) => args.includes('up')))
  }
})

test('image upgrade preserves an existing CRAG machine ID mount and stops on unreadable Compose config', async () => {
  const existing = await runUpgrade({ source: false, env: { HAS_CRAG_BIND: '1' } })
  assert.equal(existing.code, 0, existing.stderr)
  assert.deepEqual(existing.cragOverlays, [])

  const unreadable = await runUpgrade({ source: false, env: { FAIL_CONFIG: '1' } })
  assert.equal(unreadable.code, 1)
  assert.match(unreadable.env, /^VM2API_IMAGE_TAG=v1\.2\.6$/m)
  assert.ok(!unreadable.calls.some((args) => args.includes('up')))
  assert.deepEqual(unreadable.cragOverlays, [])
})

test('compose upgrades ignore host DOCKER_DEFAULT_PLATFORM so ARM64 control images still pull', async () => {
  const result = await runUpgrade({
    source: false,
    arch: 'arm64',
    env: { DOCKER_DEFAULT_PLATFORM: 'linux/amd64' },
  })
  assert.equal(result.code, 0, result.stderr)
  for (const args of result.calls.filter((row) => row[0] === 'compose')) {
    assert.ok(!args.includes('--docker-default-platform'), args.join(' '))
  }
})

test('ARM64 source upgrade keeps the native override and rejects a missing one before building', async () => {
  const result = await runUpgrade({ arch: 'arm64', override: 'docker-compose.arm64.yml' })
  assert.equal(result.code, 0, result.stderr)
  const build = result.calls.find((args) => args.includes('build'))
  assert.match(build.at(-1), new RegExp(`${result.root}/docker-compose.arm64.yml`))
  assert.doesNotMatch(build.at(-1), /docker-compose\.build\.yml/)
  const missing = await runUpgrade({ arch: 'arm64' })
  assert.equal(missing.code, 1)
  assert.match(missing.stderr, /lacks docker-compose.arm64.yml/)
  assert.ok(!missing.calls.some((args) => args[0] === 'compose'))
})

test('panel upgrade preserves unmigrated SQLite installs instead of flipping them to default Postgres', async () => {
  const origRun = runUpgrade
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-upgrade-sqlite-'))
  const bin = path.join(root, 'fake-bin')
  const log = path.join(root, 'calls.jsonl')
  const bootVersion = path.join(root, 'boot-version')
  const server = http.createServer((req, res) => {
    res.setHeader('Content-Type', 'application/json')
    if (req.url === '/health') res.end('{"status":"ok"}')
    else if (req.url === '/api/panel/version')
      res.end(JSON.stringify({ ok: true, data: { current_tag: fs.readFileSync(bootVersion, 'utf8') } }))
    else if (req.url === '/api/panel/vms') res.end(JSON.stringify({ ok: true, data: { items: [] } }))
    else res.writeHead(401).end('{}')
  })
  try {
    assert.equal(typeof origRun, 'function')
    fs.mkdirSync(bin)
    fs.mkdirSync(path.join(root, 'data'), { recursive: true })
    fs.writeFileSync(path.join(root, 'data/kin.db'), 'sqlite-placeholder')
    fs.writeFileSync(path.join(bin, 'docker'), FAKE_DOCKER, { mode: 0o755 })
    fs.writeFileSync(path.join(bin, 'git'), '#!/bin/sh\nexit 0\n', { mode: 0o755 })
    fs.writeFileSync(path.join(bin, 'sleep'), '#!/bin/sh\nexit 0\n', { mode: 0o755 })
    fs.writeFileSync(path.join(root, 'VERSION'), '1.4.180\n')
    fs.writeFileSync(bootVersion, 'v1.4.180')
    fs.writeFileSync(path.join(root, '.env'), 'VM2API_ADMIN_PASSWORD=keep-me\n')
    fs.mkdirSync(path.join(root, '.git'))
    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
    const { stdout } = await exec(
      'sh',
      [
        script,
        root,
        'stack',
        'vm2api',
        'old-id',
        'v1.2.7',
        'amd64',
        path.join(root, 'docker-compose.yml'),
        path.join(root, 'docker-compose.override.yml'),
      ],
      {
        env: {
          ...process.env,
          PATH: `${bin}:${process.env.PATH}`,
          TEST_LOG: log,
          BOOT_VERSION: bootVersion,
          PORT: String(server.address().port),
          VM2API_API_KEY: 'test-key',
          KIN_RATE_REFILL: '1000',
        },
        timeout: 20000,
      },
    )
    assert.match(stdout, /restarted and verified at v1\.2\.7/)
    const envAfter = fs.readFileSync(path.join(root, '.env'), 'utf8')
    assert.match(envAfter, /^VM2API_DB_DRIVER=sqlite$/m)
  } finally {
    await new Promise((resolve) => server.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('panel upgrade runs unified vm-maintain remediation when present and fails if remediation fails', async () => {
  const okRun = await runUpgrade({ source: false, env: { HAS_VM_MAINTAIN: '1' } })
  assert.equal(okRun.code, 0, okRun.stderr)
  const maintainCall = okRun.calls.find(
    (args) => args[0] === 'exec' && args[2] === 'node' && args.includes('/opt/vm2api/legacy/scripts/vm-maintain.mjs'),
  )
  assert.ok(maintainCall, 'expected vm-maintain.mjs call after fleet-services.mjs')
  assert.deepEqual(maintainCall.slice(0, 7), [
    'exec',
    'custom-control',
    'node',
    '/opt/vm2api/legacy/scripts/vm-maintain.mjs',
    '/opt/vm2api',
    '--apply',
    '--components=inventory,config,disk,runtime,circuit',
  ])

  const failRun = await runUpgrade({
    source: false,
    env: { HAS_VM_MAINTAIN: '1', FAIL_VM_MAINTAIN: '1' },
  })
  assert.equal(failRun.code, 1)
  assert.match(failRun.stderr, /VM maintenance\/disk remediation failed/)
})

test('panel upgrade refreshes claude-code-spec.json while preserving routing.json and runs update-crag.mjs before fleet-services.mjs with fault tolerance', async () => {
  const srcRun = await runUpgrade({ source: true, arch: 'amd64', env: { HAS_UPDATE_CRAG: '1' } })
  assert.equal(srcRun.code, 0, srcRun.stderr)
  assert.equal(srcRun.routing, 'operator config\n')
  assert.equal(JSON.parse(srcRun.claudeCodeSpec).claude_version, '2.1.337')

  const updateCragIdx = srcRun.calls.findIndex(
    (args) => args[0] === 'exec' && args[2] === 'node' && args.includes('/opt/vm2api/legacy/scripts/update-crag.mjs'),
  )
  const fleetIdx = srcRun.calls.findIndex(
    (args) =>
      args[0] === 'exec' && args[2] === 'node' && args.includes('/opt/vm2api/legacy/scripts/fleet-services.mjs'),
  )
  assert.ok(updateCragIdx >= 0, 'expected update-crag.mjs call on amd64 upgrade')
  assert.ok(fleetIdx > updateCragIdx, 'expected update-crag.mjs to run before fleet-services.mjs')
  assert.deepEqual(srcRun.calls[updateCragIdx].slice(0, 5), [
    'exec',
    'custom-control',
    'node',
    '/opt/vm2api/legacy/scripts/update-crag.mjs',
    '/opt/vm2api',
  ])

  const warnRun = await runUpgrade({
    source: false,
    arch: 'amd64',
    env: { HAS_UPDATE_CRAG: '1', FAIL_UPDATE_CRAG: '1' },
  })
  assert.equal(warnRun.code, 0, warnRun.stderr)
  assert.match(warnRun.stderr, /WARNING: CRAG\/Claude Code slot sync reported an error/)
  assert.ok(
    warnRun.calls.some(
      (args) =>
        args[0] === 'exec' && args[2] === 'node' && args.includes('/opt/vm2api/legacy/scripts/fleet-services.mjs'),
    ),
  )
})

test('panel upgrade refuses target >= v2.0.0 on unmigrated SQLite (amd64 and arm64) without mutating .env or containers', async () => {
  for (const { label, arch, override, relDb } of [
    { label: 'amd64', arch: 'amd64', override: 'docker-compose.override.yml', relDb: 'data/kin.db' },
    { label: 'arm64', arch: 'arm64', override: 'docker-compose.arm64.yml', relDb: '.local/arm64/data/kin.db' },
  ]) {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), `vm2api-upgrade-v2-guard-${label}-`))
    const bin = path.join(root, 'fake-bin')
    const log = path.join(root, 'calls.jsonl')
    try {
      fs.mkdirSync(bin)
      fs.mkdirSync(path.dirname(path.join(root, relDb)), { recursive: true })
      fs.writeFileSync(path.join(root, relDb), 'sqlite-placeholder')
      fs.writeFileSync(path.join(bin, 'docker'), FAKE_DOCKER, { mode: 0o755 })
      fs.writeFileSync(path.join(bin, 'sleep'), '#!/bin/sh\nexit 0\n', { mode: 0o755 })
      fs.writeFileSync(path.join(root, 'VERSION'), '1.5.160\n')
      fs.writeFileSync(path.join(root, '.env'), 'VM2API_ADMIN_PASSWORD=keep-me\nVM2API_IMAGE_TAG=v1.5.160\n')
      let err = null
      try {
        await exec(
          'sh',
          [
            script,
            root,
            'stack',
            'vm2api',
            'old-id',
            'v2.0.0',
            arch,
            path.join(root, 'docker-compose.yml'),
            path.join(root, override),
          ],
          {
            env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, TEST_LOG: log },
            timeout: 15000,
          },
        )
      } catch (e) {
        err = e
      }
      assert.ok(err, `${label}: expected panel-upgrade.sh to fail`)
      assert.equal(err.code, 78, `${label}: expected exit 78, got ${err.code}: ${err.stderr}`)
      assert.match(err.stderr, /--migrate-pg/)
      assert.match(err.stderr, /--keep-sqlite/)
      assert.equal(fs.existsSync(log), false, `${label}: must not invoke docker when blocked`)
      assert.equal(
        fs.readFileSync(path.join(root, '.env'), 'utf8'),
        'VM2API_ADMIN_PASSWORD=keep-me\nVM2API_IMAGE_TAG=v1.5.160\n',
      )
    } finally {
      fs.rmSync(root, { recursive: true, force: true })
    }
  }
})

test('docker-compose.yml and panel-upgrade.sh align stop grace period with the gateway graceful shutdown budget (#3228)', async () => {
  const composeYaml = fs.readFileSync(composePath, 'utf8')
  const vm2apiBlock = composeYaml.split(/\n  vm2api:\n/)[1] || ''
  assert.ok(vm2apiBlock, 'expected vm2api service block in docker-compose.yml')
  const match = vm2apiBlock.match(/^\s+stop_grace_period:\s*\$\{VM2API_STOP_GRACE_PERIOD:-(\d+)s\}/m)
  assert.ok(match, 'expected vm2api stop_grace_period default in docker-compose.yml')
  const defaultStopGraceSec = Number(match[1])
  const gatewayConfig = fs.readFileSync(
    path.resolve(import.meta.dirname, '../../crates/gateway/gateway-bin/src/config.rs'),
    'utf8',
  )
  const drainMs = gatewayConfig.match(/KIN_SHUTDOWN_DRAIN_TIMEOUT_MS"\)[\s\S]*?unwrap_or\(([\d_]+)\)/)?.[1]
  assert.ok(drainMs, 'expected the gateway drain default in config.rs')
  const shutdown = fs.readFileSync(
    path.resolve(import.meta.dirname, '../../crates/gateway/gateway-bin/src/shutdown.rs'),
    'utf8',
  )
  const finishSec = Number(shutdown.match(/FINISH_BUDGET: Duration = Duration::from_secs\((\d+)\)/)?.[1])
  assert.ok(finishSec, 'expected the finish budget in shutdown.rs')
  const standaloneWorstCaseSec = Math.ceil(Number(drainMs.replaceAll('_', '')) / 1000) + finishSec
  const bgDeploy = fs.readFileSync(path.resolve(import.meta.dirname, '../../deploy/bluegreen/bg-deploy.sh'), 'utf8')
  assert.ok(Number(bgDeploy.match(/^SETTLE_GRACE=(\d+)$/m)?.[1]) >= finishSec + 3, 'the second signal leaves time')
  assert.equal(defaultStopGraceSec, 45)
  assert.ok(
    defaultStopGraceSec >= standaloneWorstCaseSec + 3,
    `stop_grace_period (${defaultStopGraceSec}s) must cover standalone shutdown budget (${standaloneWorstCaseSec}s)`,
  )

  const fromDotEnv = await runUpgrade({
    source: false,
    dotEnvExtra: 'VM2API_STOP_GRACE_PERIOD="60s" # custom grace\n',
  })
  assert.equal(fromDotEnv.code, 0, fromDotEnv.stderr)
  const upDotEnv = fromDotEnv.calls.find((args) => args.includes('up'))
  assert.equal(upDotEnv[upDotEnv.indexOf('-t') + 1], '60')

  const fromEnvVar = await runUpgrade({
    source: false,
    dotEnvExtra: 'VM2API_STOP_GRACE_PERIOD=60s\n',
    env: { VM2API_STOP_GRACE_SECONDS: '75' },
  })
  assert.equal(fromEnvVar.code, 0, fromEnvVar.stderr)
  const upEnvVar = fromEnvVar.calls.find((args) => args.includes('up'))
  assert.equal(upEnvVar[upEnvVar.indexOf('-t') + 1], '75')

  for (const invalid of ['0s', 'invalid']) {
    const fallback = await runUpgrade({
      source: false,
      env: { VM2API_STOP_GRACE_PERIOD: invalid, VM2API_STOP_GRACE_SECONDS: '' },
    })
    assert.equal(fallback.code, 0, fallback.stderr)
    const upFallback = fallback.calls.find((args) => args.includes('up'))
    assert.equal(upFallback[upFallback.indexOf('-t') + 1], '45', `invalid grace ${invalid} must fall back to 45s`)
  }
})

test('panel-upgrade.sh checks and syncs crag-debian13 OS assets on amd64 when missing or outdated (#2784)', async () => {
  const needsSync = await runUpgrade({
    source: false,
    arch: 'amd64',
    env: { HAS_FETCH_PAYLOAD: '1', CRAG_OS_UP_TO_DATE: '0' },
  })
  assert.equal(needsSync.code, 0, needsSync.stderr)
  const fetchCalls = needsSync.calls.filter(
    (args) =>
      args[0] === 'exec' && args.some((part) => String(part).includes('fetch-payload.mjs')) && args.includes('node'),
  )
  assert.equal(fetchCalls.length, 2)
  assert.equal(fetchCalls[0].includes('--check'), true)
  assert.equal(fetchCalls[0].includes('--crag-debian13'), true)
  assert.equal(fetchCalls[0].includes('--if-pinned'), true)
  assert.equal(fetchCalls[1].includes('--check'), false)
  assert.equal(fetchCalls[1].includes('--crag-debian13'), true)

  const alreadyOk = await runUpgrade({
    source: false,
    arch: 'amd64',
    env: { HAS_FETCH_PAYLOAD: '1', CRAG_OS_UP_TO_DATE: '1' },
  })
  assert.equal(alreadyOk.code, 0, alreadyOk.stderr)
  const okCalls = alreadyOk.calls.filter(
    (args) =>
      args[0] === 'exec' && args.some((part) => String(part).includes('fetch-payload.mjs')) && args.includes('node'),
  )
  assert.equal(okCalls.length, 1)
  assert.equal(okCalls[0].includes('--check'), true)

  const arm64Run = await runUpgrade({
    source: false,
    arch: 'arm64',
    env: { HAS_FETCH_PAYLOAD: '1', CRAG_OS_UP_TO_DATE: '0' },
  })
  assert.equal(arm64Run.code, 0, arm64Run.stderr)
  const arm64Calls = arm64Run.calls.filter((args) => args.some((part) => String(part).includes('fetch-payload.mjs')))
  assert.equal(arm64Calls.length, 0)
})

const CLI = '/opt/vm2api/image-bin/kin-gateway'
const cliCalls = (result) =>
  result.calls
    .filter((args) => args[0] === 'exec' && args[2] === CLI)
    .map((args) => args.slice(3, args.indexOf('--compose-file-env')))
const mjsCalls = (result) =>
  result.calls.filter((args) => args[0] === 'exec' && args[2] === 'node' && String(args[3]).endsWith('.mjs'))

const ALL_HELPERS = { HAS_UPDATE_CRAG: '1', HAS_FETCH_PAYLOAD: '1', HAS_VM_MAINTAIN: '1' }

test('upgrading to an image with the subcommands probes the old one with Node and the new one with kin-gateway', async () => {
  const result = await runUpgrade({ source: false, env: { ...ALL_HELPERS, FAKE_GATEWAY_CLI: 'after' } })
  assert.equal(result.code, 0, result.stderr)
  assert.ok(result.calls.some((args) => args[2] === 'node' && args.includes('snapshot')))
  assert.deepEqual(cliCalls(result), [
    ['upgrade-probe', 'drain', 'old-id', 'v1.2.7', '["vm-01"]'],
    ['upgrade-probe', 'verify', 'v1.2.7', '["vm-01"]'],
    ['upgrade-probe', 'resume', 'old-id'],
    ['crag-os-sync', '--dest=/opt/vm2api', '--manifest=/opt/vm2api/deploy/payload.json', '--if-pinned', '--check'],
    ['crag-os-sync', '--dest=/opt/vm2api', '--manifest=/opt/vm2api/deploy/payload.json', '--if-pinned'],
    ['update-crag', '/opt/vm2api'],
    ['fleet-services'],
    ['vm-maintain', '/opt/vm2api', '--apply', '--components=inventory,config,disk,runtime,circuit'],
  ])
  assert.deepEqual(mjsCalls(result), [])
})

test('an up-to-date image is snapshotted through kin-gateway, and its failures keep their meaning', async () => {
  const result = await runUpgrade({
    source: false,
    env: { FAKE_GATEWAY_CLI: 'both', CRAG_OS_UP_TO_DATE: '1', FAIL_UPDATE_CRAG: '1', FAIL_VM_MAINTAIN: '1' },
  })
  assert.deepEqual(cliCalls(result)[0], ['upgrade-probe', 'snapshot', 'v1.2.7'])
  assert.equal(result.code, 1)
  assert.match(result.stderr, /WARNING: CRAG\/Claude Code slot sync reported an error/)
  assert.match(result.stderr, /VM maintenance\/disk remediation failed/)
})

test('downgrading to an image without the subcommands verifies it with Node again', async () => {
  const result = await runUpgrade({ source: false, env: { ...ALL_HELPERS, FAKE_GATEWAY_CLI: 'before' } })
  assert.equal(result.code, 0, result.stderr)
  assert.deepEqual(cliCalls(result), [
    ['upgrade-probe', 'snapshot', 'v1.2.7'],
    ['upgrade-probe', 'drain', 'old-id', 'v1.2.7', '["vm-01"]'],
    ['upgrade-probe', 'resume', 'old-id'],
  ])
  assert.ok(result.calls.some((args) => args[2] === 'node' && args.includes('verify') && args.includes('["vm-01"]')))
  assert.equal(
    mjsCalls(result).filter((args) => args.includes('/opt/vm2api/legacy/scripts/fleet-services.mjs')).length,
    1,
  )
})
