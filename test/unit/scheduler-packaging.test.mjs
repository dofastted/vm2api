import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'

const __dirname = path.dirname(fileURLToPath(import.meta.url))

const REPO_ROOT = path.resolve(__dirname, '../..')

test('the Rust build stages and CI workflow wire the pinned toolchain and conditional Rust CI', () => {
  const pinnedDigest = 'rust:1.98-bookworm@sha256:93ce27a88655056a51dbdd8f5f2d7ddc071c7b0070fb288a37b5a285fc83971e'
  const amd64Dockerfile = fs.readFileSync(path.join(REPO_ROOT, 'Dockerfile'), 'utf8')
  assert.match(amd64Dockerfile, new RegExp(pinnedDigest.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')))
  assert.match(amd64Dockerfile, /FROM --platform=linux\/amd64 \$\{RUST_IMAGE\} AS scheduler/)

  const arm64Dockerfile = fs.readFileSync(path.join(REPO_ROOT, 'deploy/Dockerfile.arm64-control'), 'utf8')
  assert.match(arm64Dockerfile, new RegExp(pinnedDigest.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')))
  assert.match(arm64Dockerfile, /FROM --platform=linux\/arm64 \$\{RUST_IMAGE\} AS scheduler/)

  const ciYml = fs.readFileSync(path.join(REPO_ROOT, '.github/workflows/test.yml'), 'utf8')
  assert.match(ciYml, /rust_scheduler:/)
  assert.match(ciYml, /'crates\/\*\*'/)
  assert.match(ciYml, /dtolnay\/rust-toolchain@1\.98\.0/)
  assert.match(ciYml, /RUSTUP_TOOLCHAIN:\s*'1\.98\.0'/)
  assert.match(ciYml, /cargo fmt --check/)
  assert.match(ciYml, /cargo clippy --workspace --all-targets -- -D warnings/)
  assert.match(ciYml, /cargo test --workspace --locked/)
})

test('the entrypoint removes retired binaries from the shared bin and nothing else', (t) => {
  const project = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-retired-'))
  t.after(() => fs.rmSync(project, { recursive: true, force: true }))
  const bin = path.join(project, 'bin')
  fs.mkdirSync(bin)
  const retired = ['kin-api-kernel', 'kin-redact', 'kin-scheduler'].flatMap((name) => [name, `${name}.new`])
  // Still in use, left for a previous release that may still run or be rolled back to (kin-worker,
  // kin-slot-gate), or a name a wildcard would wrongly catch.
  const kept = ['kin-egress', 'kin-worker', 'kin-slot-gate', 'kin-redact.bak', 'kin-scheduler-custom']
  for (const name of [...retired, ...kept]) fs.writeFileSync(path.join(bin, name), name)
  fs.writeFileSync(path.join(bin, 'kin-kernel'), '#!/bin/sh\n', { mode: 0o755 })
  fs.writeFileSync(path.join(bin, 'kin-gateway'), "#!/bin/sh\necho '{}'\n", { mode: 0o755 })

  // `sync` is what the leader runs while it already holds the data-dir lock.
  const env = { ...process.env, KIN_PROJECT_ROOT: project }
  delete env.KIN_GATEWAY_BIN
  delete env.KIN_KERNEL_BIN
  const run = spawnSync('sh', ['scripts/docker-entrypoint.sh', 'sync'], { cwd: REPO_ROOT, env, encoding: 'utf8' })
  assert.equal(run.status, 0, run.stderr)
  assert.deepEqual(
    retired.filter((name) => fs.existsSync(path.join(bin, name))),
    [],
  )
  assert.deepEqual(
    kept.filter((name) => !fs.existsSync(path.join(bin, name))),
    [],
  )
})
