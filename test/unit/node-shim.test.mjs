// The image ships no Node.js; scripts/node-shim.sh answers the `node ...` calls of upgrade scripts
// already on operators' hosts. Each row is a call shape of a released script.
import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'

const root = path.resolve(import.meta.dirname, '../..')
const shim = fs.readFileSync(path.join(root, 'scripts/node-shim.sh'), 'utf8')

function run(args, env = {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-shim-'))
  try {
    const gateway = path.join(dir, 'kin-gateway')
    fs.writeFileSync(gateway, '#!/bin/sh\nprintf "%s\\n" "$@"\n', { mode: 0o755 })
    const script = path.join(dir, 'node')
    fs.writeFileSync(script, shim.replace(/^GW=.*$/m, `GW=${gateway}`), { mode: 0o755 })
    const result = spawnSync('sh', [script, ...args], { env: { PATH: process.env.PATH, ...env }, encoding: 'utf8' })
    return { status: result.status, forwarded: result.stdout.split('\n').slice(0, -1), stderr: result.stderr }
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
}

const url = 'https://raw.githubusercontent.com/dofastted/vm2api/v2.0.254/deploy/install.sh'
const payload = ['--dest', '/opt/vm2api', '--manifest', '/opt/vm2api/deploy/payload.json']
const synced = ['crag-os-sync', '--dest=/opt/vm2api', '--manifest=/opt/vm2api/deploy/payload.json']
const components = '--components=inventory,config,disk,runtime,circuit'

const forwarded = [
  [
    ['--input-type=module', '-e', 'js', 'snapshot', 'v2.0.254'],
    ['upgrade-probe', 'snapshot', 'v2.0.254'],
  ],
  [
    ['--input-type=module', '-e', 'js', 'verify', 'v2.0.254', '["vm-01"]'],
    ['upgrade-probe', 'verify', 'v2.0.254', '["vm-01"]'],
  ],
  [
    ['-e', 'js', url],
    ['fetch-installer', url],
  ],
  [
    ['/opt/vm2api/scripts/fetch-payload.mjs', ...payload, '--check', '--crag-debian13', '--if-pinned'],
    [...synced, '--check', '--if-pinned'],
  ],
  [
    ['/opt/vm2api/scripts/fetch-payload.mjs', ...payload, '--crag-debian13', '--if-pinned'],
    [...synced, '--if-pinned'],
  ],
  [
    ['/opt/vm2api/scripts/update-crag.mjs', '/opt/vm2api'],
    ['update-crag', '/opt/vm2api'],
  ],
  [
    ['/opt/vm2api/legacy/scripts/update-crag.mjs', '/opt/vm2api', ''],
    ['update-crag', '/opt/vm2api', ''],
  ],
  [['/opt/vm2api/scripts/fleet-services.mjs'], ['fleet-services']],
  [
    ['/opt/vm2api/scripts/fleet-services.mjs', '/opt/vm2api', '--reconcile', '--dry-run'],
    ['fleet-services', '/opt/vm2api', '--reconcile', '--dry-run'],
  ],
  [
    ['/opt/vm2api/scripts/vm-maintain.mjs', '/opt/vm2api', '--apply', components],
    ['vm-maintain', '/opt/vm2api', '--apply', components],
  ],
]

test('node shim forwards every released call shape to its kin-gateway subcommand', () => {
  for (const [args, want] of forwarded) {
    const got = run(args)
    assert.equal(got.status, 0, `${args.join(' ')}: ${got.stderr}`)
    assert.deepEqual(got.forwarded, want, args.join(' '))
  }
  const guard = run(['--no-warnings', '--input-type=module', '-', '070_x.sql'], { BG_MIGRATION_GUARD_CLI: '1' })
  assert.deepEqual(guard.forwarded, ['migration-guard', '070_x.sql'])
})

test('node shim never pretends to succeed on a call it does not know', () => {
  const refused = [
    [[], 64],
    [['-v'], 64],
    // replace-db-to-pg.sh probes its migrator image and PostgreSQL/Redis with `-e <js>`.
    [['-e', 'import("pg")'], 64],
    [['--input-type=module', '-e', 'js'], 64],
    [['-e', 'js', '/opt/vm2api/data/kin.db'], 64],
    [['--no-warnings', '--input-type=module', '-', '070_x.sql'], 64],
    [['/opt/vm2api/scripts/migrate-sqlite-to-pg.mjs', '--check'], 64],
    [['/opt/vm2api/scripts/fetch-payload.mjs', '--crag-arch', 'all'], 64],
    [['/opt/vm2api/scripts/fetch-payload.mjs', ...payload], 64],
    [['/tmp/fleet-services.mjs'], 64],
    [['legacy/scripts/install-gemini-payload.mjs', '--dest', '/x'], 64],
    [['legacy/node/src/server.mjs'], 78],
  ]
  for (const [args, status] of refused) {
    const got = run(args)
    assert.equal(got.status, status, args.join(' '))
    assert.deepEqual(got.forwarded, [], args.join(' '))
    assert.match(got.stderr, /不含 Node\.js/)
  }
})

test('both runtime images install the shim, the placeholder helpers and no Node', () => {
  for (const rel of ['Dockerfile', 'deploy/Dockerfile.arm64-control']) {
    const runtime = fs
      .readFileSync(path.join(root, rel), 'utf8')
      .split(/^FROM /m)
      .at(-1)
    assert.match(runtime, /^(--platform=\S+ )?\$\{RUNTIME_IMAGE\}/, rel)
    assert.match(runtime, /COPY scripts\/node-shim\.sh \/usr\/local\/bin\/node/, rel)
    assert.match(
      runtime,
      /for helper in fetch-payload update-crag fleet-services vm-maintain; do : > "scripts\/\$helper\.mjs"/,
      rel,
    )
    assert.match(runtime, /: > \/opt\/vm2api\/image-bin\/node-free/, rel)
    assert.doesNotMatch(runtime, /\bnpm\b|COPY legacy\/|NODE_ENV/, rel)
  }
})
