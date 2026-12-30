import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import {
  CORE_DIR_PREFIXES,
  CORE_EXACT_FILES,
  WORKFLOW_PATH,
  computeFingerprints,
  findVerifiedPass,
  hasCoreRustChanges,
  receiptArtifactName,
} from '../../tools/ci/rust-fingerprint.mjs'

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

test('rust_scheduler paths-filter covers every core Rust fingerprint input and skips crates markdown-only edits', () => {
  const ciYml = fs.readFileSync(path.join(REPO_ROOT, '.github/workflows/test.yml'), 'utf8')
  const match = ciYml.match(/^\s+rust_scheduler:\n((?:\s+(?:- .+|#.*)\n)+)/m)
  assert.ok(match, 'rust_scheduler filter block should exist')
  const filterEntries = new Set(
    match[1]
      .split('\n')
      .map((line) => line.trim())
      .filter((line) => line.startsWith('- '))
      .map((line) => line.slice(2).trim().replace(/^'|'$/g, '')),
  )

  for (const exact of CORE_EXACT_FILES) {
    assert.ok(filterEntries.has(exact), `rust_scheduler filter missing exact core input: ${exact}`)
  }
  for (const prefix of CORE_DIR_PREFIXES) {
    assert.ok(filterEntries.has(`${prefix}**`), `rust_scheduler filter missing dir core input: ${prefix}**`)
  }
  assert.equal(hasCoreRustChanges(['crates/vm2-store/README.md', 'crates/gateway/DIFFERENCES.md']), false)
  assert.equal(hasCoreRustChanges(['crates/vm2-store/README.md', 'crates/vm2-store/src/lib.rs']), true)
  assert.equal(hasCoreRustChanges([]), true)
})

test('computeFingerprints is deterministic and invalidates on any Rust-affecting input change', (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-rust-fp-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))

  const writeRel = (rel, content) => {
    const full = path.join(dir, rel)
    fs.mkdirSync(path.dirname(full), { recursive: true })
    fs.writeFileSync(full, content, 'utf8')
  }

  writeRel('Cargo.toml', '[workspace]\nmembers = ["crates/demo"]\n')
  writeRel('Cargo.lock', 'version = 4\n')
  writeRel('rust-toolchain.toml', '[toolchain]\nchannel = "1.98.0"\n')
  writeRel('mise.toml', '[tools]\nrust = "1.98.0"\n')
  writeRel('VERSION', '1.4.240\n')
  writeRel('crates/demo/Cargo.toml', '[package]\nname = "demo"\nversion = "0.1.0"\n')
  writeRel('crates/demo/src/lib.rs', 'pub fn x() -> u32 { 1 }\n')
  writeRel('crates/demo/README.md', '# Demo\n')
  writeRel('migrations/001_init.sql', 'CREATE TABLE t (id INT);\n')
  writeRel('config/route-ownership.json', '{}\n')
  writeRel('contracts/surfaces.json', '{}\n')
  writeRel('deploy/payload.json', '{}\n')
  writeRel('docker/kin-kvm/kin-kvm-entry', '#!/bin/sh\n')
  writeRel('scripts/docker-entrypoint.sh', '#!/bin/sh\n')
  writeRel('tools/dubias/worker.py', 'print("ok")\n')
  writeRel('test/fixtures/sample.json', '{"a":1}\n')
  writeRel('.github/workflows/test.yml', 'name: ci\n')
  writeRel('Dockerfile', 'FROM debian:bookworm\n')
  writeRel('web/src/features/panel/App.tsx', 'export const App = () => null\n')
  writeRel('README.md', '# Root\n')

  const git = (...args) => {
    const res = spawnSync('git', ['-C', dir, ...args], { encoding: 'utf8' })
    assert.equal(res.status, 0, res.stderr)
  }
  git('init', '-q')
  git('add', '.')

  const base = computeFingerprints(dir)
  assert.deepEqual(computeFingerprints(dir), base)

  // Unrelated edits must NOT invalidate either fingerprint.
  writeRel('README.md', '# Root updated\n')
  writeRel('CHANGELOG.md', '## 1.4.240\n')
  writeRel('crates/demo/README.md', '# Demo updated\n')
  writeRel('web/src/features/panel/App.tsx', 'export const App = () => 1\n')
  assert.deepEqual(computeFingerprints(dir), base)

  // Gateway-only edits invalidate `gateway` while leaving `core` untouched.
  writeRel('Dockerfile', 'FROM debian:bookworm-slim\n')
  const afterDockerfile = computeFingerprints(dir)
  assert.equal(afterDockerfile.core, base.core)
  assert.notEqual(afterDockerfile.gateway, base.gateway)
  writeRel('Dockerfile', 'FROM debian:bookworm\n')
  assert.deepEqual(computeFingerprints(dir), base)

  writeRel('web/src/features/new-surface/index.ts', 'export {}\n')
  const afterNewFeature = computeFingerprints(dir)
  assert.equal(afterNewFeature.core, base.core)
  assert.notEqual(afterNewFeature.gateway, base.gateway)
  fs.rmSync(path.join(dir, 'web/src/features/new-surface'), { recursive: true, force: true })
  assert.deepEqual(computeFingerprints(dir), base)

  // Every core Rust input mutation must invalidate BOTH `core` and `gateway`.
  const coreMutations = [
    ['crates/demo/src/lib.rs', 'pub fn x() -> u32 { 2 }\n'],
    ['migrations/001_init.sql', 'CREATE TABLE t (id BIGINT);\n'],
    ['rust-toolchain.toml', '[toolchain]\nchannel = "1.99.0"\n'],
    ['mise.toml', '[tools]\nrust = "1.99.0"\n'],
    ['VERSION', '1.4.241\n'],
    ['.github/workflows/test.yml', 'name: ci-v2\n'],
    ['test/fixtures/sample.json', '{"a":2}\n'],
    ['docker/kin-kvm/kin-kvm-entry', '#!/bin/sh\necho hi\n'],
    ['scripts/docker-entrypoint.sh', '#!/bin/sh\necho hi\n'],
    ['tools/dubias/worker.py', 'print("v2")\n'],
  ]
  for (const [rel, nextContent] of coreMutations) {
    const prev = fs.readFileSync(path.join(dir, rel), 'utf8')
    writeRel(rel, nextContent)
    const mutated = computeFingerprints(dir)
    assert.notEqual(mutated.core, base.core, `editing ${rel} must invalidate core fp`)
    assert.notEqual(mutated.gateway, base.gateway, `editing ${rel} must invalidate gateway fp`)
    writeRel(rel, prev)
  }
})

test('findVerifiedPass reuses only complete same-repo successes and rejects failures, partial runs, forks, and errors', async () => {
  const repo = 'dofastted/vm2api'
  const fp = '0123456789abcdef0123456789abcdef'
  const testArtifact = receiptArtifactName('rust-test', fp)

  const makeFetch = ({ artifacts, runs, jobsByRun, statusOverride = 200 }) => {
    return async (url) => {
      if (statusOverride !== 200) {
        return { ok: false, status: statusOverride, json: async () => ({}) }
      }
      if (url.includes('/actions/artifacts?')) {
        return { ok: true, status: 200, json: async () => ({ artifacts }) }
      }
      const jobsMatch = /\/actions\/runs\/(\d+)\/jobs/.exec(url)
      if (jobsMatch) {
        return { ok: true, status: 200, json: async () => ({ jobs: jobsByRun[jobsMatch[1]] || [] }) }
      }
      const runMatch = /\/actions\/runs\/(\d+)$/.exec(url)
      if (runMatch) {
        return { ok: true, status: 200, json: async () => runs[runMatch[1]] }
      }
      throw new Error(`unexpected URL: ${url}`)
    }
  }

  const allThreeShards = [
    { name: 'rust-test (gateway-bin)', status: 'completed', conclusion: 'success' },
    { name: 'rust-test (pg-stores)', status: 'completed', conclusion: 'success' },
    { name: 'rust-test (workspace-rest)', status: 'completed', conclusion: 'success' },
  ]
  const sameRepoRun = (id, pathOverride = WORKFLOW_PATH) => ({
    id,
    path: pathOverride,
    head_sha: 'abcdef1234567890',
    html_url: `https://github.com/${repo}/actions/runs/${id}`,
    repository: { id: 100, full_name: repo },
    head_repository: { id: 100, full_name: repo },
  })
  const makeArt = (runId, overrides = {}) => ({
    id: runId * 10,
    name: testArtifact,
    expired: false,
    workflow_run: { id: runId, repository_id: 100, head_repository_id: 100, head_sha: 'abcdef1234567890' },
    ...overrides,
  })

  // 1. Happy path: same-repo, all 3 shards completed+success.
  const ok = await findVerifiedPass({
    jobKey: 'rust-test',
    fp,
    repo,
    token: 'tok',
    currentRunId: '999',
    fetchImpl: makeFetch({
      artifacts: [makeArt(101)],
      runs: { 101: sameRepoRun(101) },
      jobsByRun: { 101: allThreeShards },
    }),
  })
  assert.equal(ok?.runId, '101')

  // 2. Rejects failed, cancelled, partial (2/3 shards), extra failing shard, fork, wrong workflow, expired, same runId.
  const badCases = [
    {
      label: 'failed shard',
      artifacts: [makeArt(201)],
      runs: { 201: sameRepoRun(201) },
      jobsByRun: {
        201: [
          allThreeShards[0],
          { name: 'rust-test (pg-stores)', status: 'completed', conclusion: 'failure' },
          allThreeShards[2],
        ],
      },
    },
    {
      label: 'cancelled shard',
      artifacts: [makeArt(202)],
      runs: { 202: sameRepoRun(202) },
      jobsByRun: {
        202: [
          allThreeShards[0],
          { name: 'rust-test (pg-stores)', status: 'completed', conclusion: 'cancelled' },
          allThreeShards[2],
        ],
      },
    },
    {
      label: 'partial (missing shard)',
      artifacts: [makeArt(203)],
      runs: { 203: sameRepoRun(203) },
      jobsByRun: { 203: allThreeShards.slice(0, 2) },
    },
    {
      label: 'fork PR at artifact level',
      artifacts: [makeArt(204, { workflow_run: { id: 204, repository_id: 100, head_repository_id: 777 } })],
      runs: { 204: sameRepoRun(204) },
      jobsByRun: { 204: allThreeShards },
    },
    {
      label: 'fork PR at run level',
      artifacts: [makeArt(205)],
      runs: { 205: { ...sameRepoRun(205), head_repository: { id: 777, full_name: 'attacker/vm2api' } } },
      jobsByRun: { 205: allThreeShards },
    },
    {
      label: 'different workflow path',
      artifacts: [makeArt(206)],
      runs: { 206: sameRepoRun(206, '.github/workflows/evil.yml') },
      jobsByRun: { 206: allThreeShards },
    },
    {
      label: 'expired artifact',
      artifacts: [makeArt(207, { expired: true })],
      runs: { 207: sameRepoRun(207) },
      jobsByRun: { 207: allThreeShards },
    },
    {
      label: 'self run id',
      artifacts: [makeArt(999)],
      runs: { 999: sameRepoRun(999) },
      jobsByRun: { 999: allThreeShards },
    },
  ]

  for (const c of badCases) {
    const res = await findVerifiedPass({
      jobKey: 'rust-test',
      fp,
      repo,
      token: 'tok',
      currentRunId: '999',
      fetchImpl: makeFetch(c),
    })
    assert.equal(res, null, `must reject ${c.label}`)
  }

  // 3. API error throws so caller logs and fails open to normal execution.
  await assert.rejects(
    findVerifiedPass({
      jobKey: 'rust-test',
      fp,
      repo,
      token: 'tok',
      fetchImpl: makeFetch({ artifacts: [], runs: {}, jobsByRun: {}, statusOverride: 500 }),
    }),
    /HTTP 500/,
  )
})

test('dev push cache-warming jobs share exact rust-cache keys without entering ci.needs or stamping receipts', () => {
  const ciYml = fs.readFileSync(path.join(REPO_ROOT, '.github/workflows/test.yml'), 'utf8')
  const extractJob = (jobId) => {
    const re = new RegExp(`^  ${jobId}:\\n([\\s\\S]*?)(?=^  [a-z0-9-]+:\\n|(?![\\s\\S]))`, 'm')
    const m = ciYml.match(re)
    assert.ok(m, `missing job block: ${jobId}`)
    return m[1]
  }

  const ciJob = extractJob('ci')
  const needsLine = ciJob.match(/^\s+needs:\s*\[([^\]]+)\]/m)
  assert.ok(needsLine, 'ci job should declare needs')
  const ciNeeds = needsLine[1].split(',').map((s) => s.trim())
  assert.ok(!ciNeeds.includes('rust-cache-warm-test'), 'ci.needs must not include rust-cache-warm-test')
  assert.ok(!ciNeeds.includes('rust-cache-warm-lint'), 'ci.needs must not include rust-cache-warm-lint')

  const rustLint = extractJob('rust-lint')
  const rustTest = extractJob('rust-test')
  const rustQuota = extractJob('rust-test-quota')
  const rustGateway = extractJob('rust-gateway')
  const warmTest = extractJob('rust-cache-warm-test')
  const warmLint = extractJob('rust-cache-warm-lint')

  // Key and env parity across consumers and dev warmers.
  for (const [label, block] of [
    ['rust-test', rustTest],
    ['rust-test-quota', rustQuota],
    ['rust-gateway', rustGateway],
    ['rust-cache-warm-test', warmTest],
  ]) {
    assert.match(block, /shared-key:\s*rust-d0-mold-v2/, `${label} must use shared-key rust-d0-mold-v2`)
    assert.match(block, /env:\s*[&*]rust-build-env/, `${label} must use rust-build-env`)
  }
  for (const [label, block] of [
    ['rust-lint', rustLint],
    ['rust-cache-warm-lint', warmLint],
  ]) {
    assert.match(block, /shared-key:\s*rust-lint/, `${label} must use shared-key rust-lint`)
    assert.match(block, /env:\s*[&*]rust-env/, `${label} must use rust-env`)
  }

  // Dev-push scoping, lookup-only fast path, compile-only warming, and zero receipt stamping.
  for (const [label, block, reuseOutput, warmCmd] of [
    ['rust-cache-warm-test', warmTest, 'rust_test_reuse_run', /cargo test --workspace --locked --no-run/],
    ['rust-cache-warm-lint', warmLint, 'rust_lint_reuse_run', /cargo clippy --workspace --all-targets --locked/],
  ]) {
    assert.match(
      block,
      /github\.event_name == 'push' && github\.ref == 'refs\/heads\/dev'/,
      `${label} must only run on dev push`,
    )
    assert.ok(block.includes(`needs.changes.outputs.${reuseOutput} == ''`), `${label} must skip when fresh job saves`)
    assert.match(block, /lookup-only:\s*true/, `${label} must probe cache with lookup-only`)
    assert.match(block, /steps\.probe\.outputs\.cache-hit != 'true'/, `${label} must skip compile on exact hit`)
    assert.match(block, warmCmd, `${label} must compile/check only without running tests`)
    assert.doesNotMatch(block, /upload-artifact|rust-pass-v1-/, `${label} must never upload pass receipts`)
  }
})
