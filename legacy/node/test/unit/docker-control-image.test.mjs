import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import {
  findCrossDirRustIncludes,
  findUncoveredRustIncludes,
  SCHEDULER_DOCKERFILES,
} from '../../../../scripts/ci/check-contracts.mjs'

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../../..')

test('control-plane Dockerfiles build kin-api-kernel into image-bin', () => {
  for (const rel of ['Dockerfile', 'deploy/Dockerfile.arm64-control']) {
    const body = fs.readFileSync(path.join(root, rel), 'utf8')
    assert.match(body, /kin-api-kernel/, rel)
    assert.match(body, /api-kernel/, rel)
  }
})

test('docker entrypoint refreshes kin-api-kernel before Node starts', () => {
  const entry = fs.readFileSync(path.join(root, 'scripts/docker-entrypoint.sh'), 'utf8')
  assert.match(entry, /ensure_bin kin-api-kernel/)
  assert.match(entry, /KIN_API_KERNEL_BIN/)
})

test('docker entrypoint atomically overwrites claude-code-spec.json on upgrade while preserving operator configs and propagates WRAP_CHANGED on CRAG/CC upgrade', () => {
  const entry = fs.readFileSync(path.join(root, 'scripts/docker-entrypoint.sh'), 'utf8')
  assert.match(entry, /if \[ "\$base" = "claude-code-spec\.json" \]; then/)
  assert.match(entry, /cp "\$f" "\$dest\.new"/)
  assert.match(entry, /mv -f "\$dest\.new" "\$dest"/)
  assert.match(entry, /\[ -f "\$dest" \] \|\| cp "\$f" "\$dest"/)
  assert.match(
    entry,
    /SEED_CRAG_OUT="\$\("\$GW_CLI" seed-crag "\$ROOT" \/opt\/vm2api\/image-crag\)"/,
  )
  assert.match(entry, /\*'"changed":true'\*.*\*'"upgraded":true'\*/)
  assert.match(entry, /WRAP_CHANGED=1/)
})

test('image context excludes SQLite test tools and keeps the offline upgrade script', () => {
  const ignored = new Set(fs.readFileSync(path.join(root, '.dockerignore'), 'utf8').split(/\r?\n/))
  assert.ok(ignored.has('legacy/scripts/seed-mock-sqlite.mjs'))
  assert.ok(ignored.has('legacy/scripts/verify-pg-migration-e2e.mjs'))
  assert.ok(!ignored.has('legacy/scripts/migrate-sqlite-to-pg.mjs'))
})

test('both runtime images ship the Rust slot seccomp profiles independently of Node', () => {
  const dir = 'crates/control-plane/vm2-slot/data/slotdrv'
  for (const name of ['crag-v2-seccomp.json', 'kvm-vsock-seccomp.json']) {
    assert.ok(JSON.parse(fs.readFileSync(path.join(root, dir, name), 'utf8')).defaultAction)
  }
  for (const rel of SCHEDULER_DOCKERFILES) {
    const runtime = fs
      .readFileSync(path.join(root, rel), 'utf8')
      .split(/^FROM /m)
      .at(-1)
    assert.ok(runtime.includes(`COPY ${dir}/*-seccomp.json ./${dir}/`), rel)
  }
})

test('control-plane images include the guest AppArmor helper used by remote KVM slots', () => {
  const helper = 'docker/kin-kvm/guest/kin-crag-apparmor'
  assert.ok(fs.existsSync(path.join(root, helper)))
  for (const rel of ['Dockerfile', 'deploy/Dockerfile.arm64-control']) {
    const body = fs.readFileSync(path.join(root, rel), 'utf8')
    const copies = body
      .split('\n')
      .map((line) => line.trim().split(/\s+/))
      .filter(([instruction]) => instruction === 'COPY')
    assert.ok(
      copies.some(([, source, destination]) => {
        if (!source || !destination) return false
        const target = destination.replace(/^\.\//, '').replace(/\/$/, '')
        return source === target && (helper === source || helper.startsWith(`${source}/`))
      }),
      `${rel} must ship ${helper} at its runtime path`,
    )
  }
})

test('docker entrypoint honors KIN_RUST_DATAPLANE_MODE=all and KIN_RUST_DATAPLANE_PLATFORMS', async () => {
  const { execFileSync } = await import('node:child_process')
  const entry = fs.readFileSync(path.join(root, 'scripts/docker-entrypoint.sh'), 'utf8')
  const startIdx = entry.indexOf('GATEWAY_ENABLED=0')
  const endIdx = entry.indexOf('cd /opt/vm2api', startIdx)
  assert.ok(startIdx >= 0 && endIdx > startIdx, 'expected GATEWAY_ENABLED block in docker-entrypoint.sh')
  const snippet = `${entry.slice(startIdx, endIdx)}\nprintf '%s' "$GATEWAY_ENABLED"\n`

  const evalFlag = (envVars) =>
    execFileSync('sh', ['-c', snippet], {
      env: { PATH: process.env.PATH || '/usr/bin:/bin', ...envVars },
      encoding: 'utf8',
    })

  assert.equal(evalFlag({}), '1')
  assert.equal(evalFlag({ KIN_RUST_DATAPLANE_MODE: 'off' }), '1')
  assert.equal(evalFlag({ KIN_RUST_DATAPLANE_MODE: 'all' }), '1')
  assert.equal(evalFlag({ KIN_RUST_DATAPLANE_MODE: 'ALL' }), '1')
  assert.equal(evalFlag({ KIN_RUST_DATAPLANE_PLATFORMS: '   ' }), '1')
  for (const offVal of ['off', 'OFF', 'none', 'NONE', '0', 'false', 'FALSE']) {
    assert.equal(evalFlag({ KIN_RUST_DATAPLANE_PLATFORMS: offVal }), '1', `expected ${offVal} to stay 1`)
  }
  assert.equal(evalFlag({ KIN_RUST_DATAPLANE_PLATFORMS: 'all' }), '1')
  assert.equal(evalFlag({ KIN_RUST_DATAPLANE_PLATFORMS: 'anthropic,codex' }), '1')
})

test('control-plane Dockerfiles cover every cross-directory Rust include_str!/include_bytes!', () => {
  const includes = findCrossDirRustIncludes(root)
  const repoRels = new Set(includes.map((entry) => entry.repoRel))
  assert.ok(repoRels.has('config/claude-code-spec.json'), 'expected claude-code-spec.json include')
  assert.ok(repoRels.has('config/codex-kernel-updates.json'), 'expected codex-kernel-updates.json include')
  assert.deepEqual(
    [...repoRels].filter((file) => file.startsWith('legacy/')),
    [],
  )
  assert.ok(
    [...repoRels].some((p) => p.startsWith('migrations/')),
    'expected migrations include',
  )

  const uncovered = findUncoveredRustIncludes(root, SCHEDULER_DOCKERFILES)
  assert.deepEqual(uncovered, [], `missing Dockerfile COPY for cross-dir Rust includes: ${JSON.stringify(uncovered)}`)
})

test('findUncoveredRustIncludes flags missing Dockerfile COPY and ignores #[cfg(test)] includes', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-docker-includes-'))
  try {
    fs.mkdirSync(path.join(tmp, 'crates/gateway/demo/src'), { recursive: true })
    fs.mkdirSync(path.join(tmp, 'src/lib/admin'), { recursive: true })
    fs.mkdirSync(path.join(tmp, 'test/fixtures'), { recursive: true })
    fs.writeFileSync(path.join(tmp, 'src/lib/admin/a.json'), '{}')
    fs.writeFileSync(path.join(tmp, 'src/lib/admin/b.json'), '{}')
    fs.writeFileSync(path.join(tmp, 'test/fixtures/only-test.json'), '{}')
    fs.writeFileSync(
      path.join(tmp, 'crates/gateway/demo/src/lib.rs'),
      [
        'const A: &str = include_str!("../../../../src/lib/admin/a.json");',
        'const B: &[u8] = include_bytes!("../../../../src/lib/admin/b.json");',
        '#[cfg(test)]',
        'mod tests {',
        '  const T: &str = include_str!("../../../../test/fixtures/only-test.json");',
        '}',
      ].join('\n'),
    )
    fs.writeFileSync(
      path.join(tmp, 'Dockerfile'),
      [
        'FROM rust:1.98-bookworm AS scheduler',
        'WORKDIR /src',
        'COPY crates/ ./crates/',
        'COPY src/lib/admin/a.json ./src/lib/admin/a.json',
      ].join('\n'),
    )
    const missing = findUncoveredRustIncludes(tmp, ['Dockerfile'])
    assert.deepEqual(missing, [
      {
        dockerfile: 'Dockerfile',
        rsFile: 'crates/gateway/demo/src/lib.rs',
        repoRel: 'src/lib/admin/b.json',
      },
    ])
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true })
  }
})
