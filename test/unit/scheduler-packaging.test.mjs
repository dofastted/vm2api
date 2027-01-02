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
  REQUIRED_JOB_SHARDS,
  WORKFLOW_PATH,
  computeFingerprints,
  findVerifiedPass,
  hasCoreRustChanges,
  receiptArtifactName,
} from '../../tools/ci/rust-fingerprint.mjs'
import {
  CACHE_VERSION,
  FINGERPRINT_EPOCH,
  FIXED_EPOCH,
  inspectWorkspacePackages,
  resolveVerifiedPackages,
  restoreMtimes,
  stampCache,
} from '../../tools/ci/rust-workspace-cache.mjs'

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
  assert.match(
    ciYml,
    /cargo clippy --workspace --all-targets --locked --features scheduler-proto\/ci-feature-unify -- -D warnings/,
  )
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

  writeRel('Cargo.toml', '[workspace]\nmembers = ["crates/demo", "crates/gateway/gateway-bin"]\n')
  writeRel('Cargo.lock', 'version = 4\n')
  writeRel('rust-toolchain.toml', '[toolchain]\nchannel = "1.98.0"\n')
  writeRel('mise.toml', '[tools]\nrust = "1.98.0"\n')
  writeRel('VERSION', '1.4.240\n')
  writeRel('crates/demo/Cargo.toml', '[package]\nname = "demo"\nversion = "0.1.0"\n')
  writeRel('crates/demo/src/lib.rs', 'pub fn x() -> u32 { 1 }\n')
  writeRel('crates/demo/README.md', '# Demo\n')
  writeRel('crates/gateway/gateway-bin/Cargo.toml', '[package]\nname = "gateway-bin"\nversion = "0.1.0"\n')
  writeRel('crates/gateway/gateway-bin/src/lib.rs', 'pub fn gw() -> u32 { 1 }\n')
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

  // Editing gateway-bin Rust source invalidates core+gateway while keeping wsDeps and lockEnv stable.
  writeRel('crates/gateway/gateway-bin/src/lib.rs', 'pub fn gw() -> u32 { 2 }\n')
  const afterGwSrc = computeFingerprints(dir)
  assert.notEqual(afterGwSrc.core, base.core)
  assert.notEqual(afterGwSrc.gateway, base.gateway)
  assert.equal(afterGwSrc.wsDeps, base.wsDeps)
  assert.equal(afterGwSrc.lockEnv, base.lockEnv)
  writeRel('crates/gateway/gateway-bin/src/lib.rs', 'pub fn gw() -> u32 { 1 }\n')
  assert.deepEqual(computeFingerprints(dir), base)

  // Editing an upstream crate invalidates core, gateway, and wsDeps (not lockEnv).
  writeRel('crates/demo/src/lib.rs', 'pub fn x() -> u32 { 99 }\n')
  const afterUpstreamSrc = computeFingerprints(dir)
  assert.notEqual(afterUpstreamSrc.wsDeps, base.wsDeps)
  assert.equal(afterUpstreamSrc.lockEnv, base.lockEnv)
  writeRel('crates/demo/src/lib.rs', 'pub fn x() -> u32 { 1 }\n')
  assert.deepEqual(computeFingerprints(dir), base)

  // Editing VERSION invalidates core+gateway while keeping wsDeps and lockEnv stable.
  writeRel('VERSION', '1.4.241\n')
  const afterVersion = computeFingerprints(dir)
  assert.notEqual(afterVersion.core, base.core)
  assert.notEqual(afterVersion.gateway, base.gateway)
  assert.equal(afterVersion.wsDeps, base.wsDeps)
  assert.equal(afterVersion.lockEnv, base.lockEnv)
  writeRel('VERSION', '1.4.240\n')
  assert.deepEqual(computeFingerprints(dir), base)

  // Editing Cargo.lock invalidates lockEnv as well as core/gateway/wsDeps.
  writeRel('Cargo.lock', 'version = 4\n# bump\n')
  const afterLock = computeFingerprints(dir)
  assert.notEqual(afterLock.lockEnv, base.lockEnv)
  assert.notEqual(afterLock.wsDeps, base.wsDeps)
  writeRel('Cargo.lock', 'version = 4\n')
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

  const allShards = [
    { name: 'rust-test (gateway-bin-unit)', status: 'completed', conclusion: 'success' },
    { name: 'rust-test (gateway-bin-e2e)', status: 'completed', conclusion: 'success' },
    { name: 'rust-test (panel-cp)', status: 'completed', conclusion: 'success' },
    { name: 'rust-test (pg-stores)', status: 'completed', conclusion: 'success' },
    { name: 'rust-test (workspace-core)', status: 'completed', conclusion: 'success' },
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

  // 1. Happy path: same-repo, all 4 shards completed+success.
  const ok = await findVerifiedPass({
    jobKey: 'rust-test',
    fp,
    repo,
    token: 'tok',
    currentRunId: '999',
    fetchImpl: makeFetch({
      artifacts: [makeArt(101)],
      runs: { 101: sameRepoRun(101) },
      jobsByRun: { 101: allShards },
    }),
  })
  assert.equal(ok?.runId, '101')

  // 2. Rejects failed, cancelled, partial (3/4 shards), extra failing shard, fork, wrong workflow, expired, same runId.
  const badCases = [
    {
      label: 'failed shard',
      artifacts: [makeArt(201)],
      runs: { 201: sameRepoRun(201) },
      jobsByRun: {
        201: [
          allShards[0],
          allShards[1],
          allShards[2],
          { name: 'rust-test (pg-stores)', status: 'completed', conclusion: 'failure' },
          allShards[4],
          allShards[5],
        ],
      },
    },
    {
      label: 'cancelled shard',
      artifacts: [makeArt(202)],
      runs: { 202: sameRepoRun(202) },
      jobsByRun: {
        202: [
          allShards[0],
          allShards[1],
          allShards[2],
          { name: 'rust-test (pg-stores)', status: 'completed', conclusion: 'cancelled' },
          allShards[4],
          allShards[5],
        ],
      },
    },
    {
      label: 'partial (missing shard)',
      artifacts: [makeArt(203)],
      runs: { 203: sameRepoRun(203) },
      jobsByRun: { 203: allShards.slice(0, 5) },
    },
    {
      label: 'fork PR at artifact level',
      artifacts: [makeArt(204, { workflow_run: { id: 204, repository_id: 100, head_repository_id: 777 } })],
      runs: { 204: sameRepoRun(204) },
      jobsByRun: { 204: allShards },
    },
    {
      label: 'fork PR at run level',
      artifacts: [makeArt(205)],
      runs: { 205: { ...sameRepoRun(205), head_repository: { id: 777, full_name: 'attacker/vm2api' } } },
      jobsByRun: { 205: allShards },
    },
    {
      label: 'different workflow path',
      artifacts: [makeArt(206)],
      runs: { 206: sameRepoRun(206, '.github/workflows/evil.yml') },
      jobsByRun: { 206: allShards },
    },
    {
      label: 'expired artifact',
      artifacts: [makeArt(207, { expired: true })],
      runs: { 207: sameRepoRun(207) },
      jobsByRun: { 207: allShards },
    },
    {
      label: 'self run id',
      artifacts: [makeArt(999)],
      runs: { 999: sameRepoRun(999) },
      jobsByRun: { 999: allShards },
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

test('Redis integration tests require live services in their workspace shards', () => {
  const workflow = fs.readFileSync(path.join(REPO_ROOT, '.github/workflows/test.yml'), 'utf8')
  const job = workflow.split('\n  rust-test:\n')[1].split('\n  rust-test-quota:\n')[0]
  for (const name of ['pg-stores', 'gateway-bin-unit', 'gateway-bin-e2e']) {
    const shard = job.split(`- shard: ${name}\n`)[1].split('- shard:')[0]
    assert.match(shard, /redis: redis:8-alpine/, `${name} needs Redis 8`)
    if (name === 'pg-stores') assert.match(shard, /redis_state: redis:8-alpine/)
  }
  assert.match(job, /image: \$\{\{ matrix\.redis \|\| '' \}\}[\s\S]*?- 6379:6379/)
  assert.match(job, /image: \$\{\{ matrix\.redis_state \|\| '' \}\}[\s\S]*?- 6380:6379/)
  assert.ok(job.includes('VM2API_TEST_REDIS_URL=redis://127.0.0.1:6379/0'))
  assert.ok(job.includes('VM2API_TEST_REDIS_STATE_URL=redis://127.0.0.1:6380/0'))
  assert.ok(job.includes('VM2API_REQUIRE_REDIS_TESTS=1'))
})

test('Rust jobs share rolling caches and keep cache warming and the PR quick check outside ci.needs', () => {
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
  assert.ok(!ciNeeds.includes('closed-loop-quick'), 'ci must not wait for the advisory quick check')
  assert.ok(!ciNeeds.includes('rust-cache-warm-test'), 'ci.needs must not include rust-cache-warm-test')
  assert.ok(!ciNeeds.includes('rust-cache-warm-lint'), 'ci.needs must not include rust-cache-warm-lint')

  const rustLint = extractJob('rust-lint')
  const rustTest = extractJob('rust-test')
  const rustQuota = extractJob('rust-test-quota')
  const rustGateway = extractJob('rust-gateway')
  const quick = extractJob('closed-loop-quick')
  assert.match(quick, /github\.event_name == 'pull_request'/)
  assert.match(quick, /needs: \[changes, rust-gateway\]/)
  assert.match(quick, /^    continue-on-error: true$/m)
  assert.match(quick, /^    permissions: \{\}$/m)
  assert.doesNotMatch(quick, /cargo |secrets\.|github\.token|actions\/checkout/)
  assert.match(quick, /artifact-ids: \$\{\{ needs\.rust-gateway\.outputs\.quick_input \}\}/)
  assert.match(quick, /ci_report\.py/)
  assert.match(quick, /path: closed-loop-quick\.json/)
  assert.match(rustGateway, /id: quick_input\n +if: github\.event_name == 'pull_request'\n +continue-on-error: true/)
  assert.match(
    rustGateway,
    /test -x target\/debug\/kin-gateway[\s\S]*?id: quick_input[\s\S]*?target\/debug\/kin-gateway/,
  )
  assert.match(extractJob('changes'), /closed-loop-quick.*skipped/)
  const rustRelease = extractJob('rust-release')
  const warmTest = extractJob('rust-cache-warm-test')
  const warmLint = extractJob('rust-cache-warm-lint')

  const testCacheKey =
    'rust-ws-d0-mold-v4-${{ needs.changes.outputs.rust_lock_fp }}-${{ needs.changes.outputs.rust_ws_deps_fp }}'
  const lintCacheKey =
    'rust-ws-lint-v4-${{ needs.changes.outputs.rust_lock_fp }}-${{ needs.changes.outputs.rust_ws_deps_fp }}'
  assert.doesNotMatch(ciYml, /rust-ws-(?:d0-mold|lint)-v3/, 'old v3 cache keys must not remain in test.yml')
  assert.equal(CACHE_VERSION, 4, 'CACHE_VERSION must be bumped to 4')

  // Rolling key parity, feature unification, and workspace-cache mtime restore across consumers and dev warmers.
  for (const [label, block] of [
    ['rust-test', rustTest],
    ['rust-test-quota', rustQuota],
    ['rust-gateway', rustGateway],
    ['rust-cache-warm-test', warmTest],
  ]) {
    assert.ok(block.includes(testCacheKey), `${label} must use rolling build cache key`)
    assert.match(block, /rust-workspace-cache\.mjs restore/, `${label} must restore unchanged workspace mtimes`)
    assert.match(
      block,
      /CARGO_INCREMENTAL:\s*'0'|env:\s*\*rust-build-env/,
      `${label} must disable incremental compilation`,
    )
    assert.match(
      block,
      /--features scheduler-proto\/ci-feature-unify/,
      `${label} must enable scheduler-proto/ci-feature-unify for zero-divergence caching`,
    )
  }
  for (const [label, block] of [
    ['rust-lint', rustLint],
    ['rust-cache-warm-lint', warmLint],
  ]) {
    assert.ok(block.includes(lintCacheKey), `${label} must use rolling lint cache key`)
    assert.match(block, /rust-workspace-cache\.mjs restore/, `${label} must restore unchanged workspace mtimes`)
    assert.match(block, /CARGO_INCREMENTAL:\s*'0'|env:\s*\*rust-env/, `${label} must disable incremental compilation`)
    assert.match(
      block,
      /--features scheduler-proto\/ci-feature-unify/,
      `${label} must enable scheduler-proto/ci-feature-unify for zero-divergence lint caching`,
    )
  }
  // Release builds must NEVER enable ci-feature-unify or dev codegen-units overrides.
  assert.doesNotMatch(rustRelease, /ci-feature-unify|CODEGEN_UNITS/, 'rust-release must stay untouched')

  // rust-gateway reuses the kin-gateway binary built during gateway-bin bin/integration tests (no duplicate cargo build).
  assert.match(
    rustGateway,
    /args=\(--locked --features scheduler-proto\/ci-feature-unify -p gateway-bin --bins\)/,
    'rust-gateway must run gateway-bin bin and remaining integration tests with unified features',
  )
  assert.match(
    rustGateway,
    /\[ "\$name" = "e2e_gateway_integration" \] && continue/,
    'rust-gateway must delegate e2e_gateway_integration to its dedicated shard',
  )
  assert.match(
    rustTest,
    /shard: gateway-bin-e2e\n\s+cmd: 'cargo nextest run --locked --features scheduler-proto\/ci-feature-unify -p gateway-bin --test e2e_gateway_integration/,
    'rust-test must run e2e_gateway_integration shard',
  )
  assert.doesNotMatch(
    rustGateway,
    /cargo build --locked --bin kin-gateway/,
    'rust-gateway must not duplicate cargo build --bin kin-gateway',
  )
  assert.match(
    rustGateway,
    /cargo test --workspace --locked --features scheduler-proto\/ci-feature-unify --doc/,
    'rust-gateway must run workspace doc-tests with unified features',
  )

  // Stamp invocations must explicitly declare build scope & target kind so unbuilt crates
  // (like proxy-daemon in gateway-bin-unit, or any future crate) are never stamped clean.
  assert.match(
    rustTest,
    /rust-workspace-cache\.mjs stamp --prune-target target\/debug --built-closure gateway-bin --include-root-dev-deps --built-targets lib --drop-crates gateway-bin/,
    'rust-test must stamp only gateway-bin closure lib targets',
  )
  assert.match(
    rustLint,
    /rust-workspace-cache\.mjs stamp --prune-target target\/debug --built-workspace --built-targets all --drop-crates gateway-bin/,
    'rust-lint must stamp workspace all-targets minus gateway-bin',
  )

  // Dev-push scoping (only when rust_scheduler == true AND reuse skipped fresh job), lookup-only fast path,
  // upstream-only warming (never compiling gateway-bin), and zero receipt stamping.
  for (const [label, block, reuseOutput, warmCmd, stampRe] of [
    [
      'rust-cache-warm-test',
      warmTest,
      'rust_test_reuse_run',
      /cargo build --workspace --exclude gateway-bin --lib --locked --features scheduler-proto\/ci-feature-unify/,
      /rust-workspace-cache\.mjs stamp --prune-target target\/debug --built-workspace --built-targets lib --drop-crates gateway-bin/,
    ],
    [
      'rust-cache-warm-lint',
      warmLint,
      'rust_lint_reuse_run',
      /cargo clippy --workspace --exclude gateway-bin --all-targets --locked --features scheduler-proto\/ci-feature-unify/,
      /rust-workspace-cache\.mjs stamp --prune-target target\/debug --built-workspace --built-targets all --drop-crates gateway-bin/,
    ],
  ]) {
    assert.match(
      block,
      new RegExp(
        `github\\.event_name == 'push' && github\\.ref == 'refs/heads/dev' && needs\\.changes\\.outputs\\.rust_scheduler == 'true' && needs\\.changes\\.outputs\\.${reuseOutput} != ''`,
      ),
      `${label} must run only on reused Rust dev pushes`,
    )
    assert.match(block, /lookup-only:\s*true/, `${label} must probe cache with lookup-only`)
    assert.match(block, /steps\.probe\.outputs\.cache-hit != 'true'/, `${label} must skip compile on exact hit`)
    assert.match(block, warmCmd, `${label} must warm upstream workspace crates only`)
    assert.match(block, stampRe, `${label} must stamp & prune with explicit verified scope before saving`)
    assert.doesNotMatch(block, /upload-artifact|rust-pass-v1-/, `${label} must never upload pass receipts`)
  }

  // Shard matrix names in test.yml must match REQUIRED_JOB_SHARDS['rust-test'].exact 1:1,
  // and workspace-rest excludes must match the exact crates tested in the other shards.
  const shardMatches = [...rustTest.matchAll(/^\s+-\s+shard:\s+(\S+)/gm)].map((m) => `rust-test (${m[1]})`)
  assert.deepEqual(shardMatches, REQUIRED_JOB_SHARDS['rust-test'].exact)

  const panelPkgs = [...rustTest.match(/shard: panel-cp\n\s+cmd: '([^']+)'/)[1].matchAll(/-p ([a-z0-9-]+)/g)].map(
    (m) => m[1],
  )
  const pgPkgs = [...rustTest.match(/shard: pg-stores\n\s+cmd: '([^']+)'/)[1].matchAll(/-p ([a-z0-9-]+)/g)].map(
    (m) => m[1],
  )
  const corePkgs = [...rustTest.match(/shard: workspace-core\n\s+cmd: '([^']+)'/)[1].matchAll(/-p ([a-z0-9-]+)/g)].map(
    (m) => m[1],
  )
  const restExcludes = [
    ...rustTest.match(/shard: workspace-rest\n\s+cmd: '([^']+)'/)[1].matchAll(/--exclude ([a-z0-9-]+)/g),
  ].map((m) => m[1])
  const explicitSharded = ['gateway-bin', ...panelPkgs, ...pgPkgs, ...corePkgs].sort()
  assert.equal(new Set(explicitSharded).size, explicitSharded.length, 'explicitly sharded crates must be disjoint')
  assert.deepEqual(
    [...restExcludes].sort(),
    explicitSharded,
    'workspace-rest excludes must equal the exact union of explicit shards',
  )
})

function resolveRawCargo() {
  // Run in os.tmpdir() so rustup uses the already-installed default toolchain instead of
  // downloading REPO_ROOT/rust-toolchain.toml inside the Node-only `backend` CI job, and
  // bypasses any local `mbx` cargo shim so `.fingerprint/` matches GitHub Actions layout.
  const which = spawnSync('rustup', ['which', 'cargo'], { cwd: os.tmpdir(), encoding: 'utf8' })
  if (which.status === 0 && which.stdout.trim()) return which.stdout.trim()
  const probe = spawnSync('cargo', ['--version'], { cwd: os.tmpdir(), encoding: 'utf8' })
  return probe.status === 0 ? 'cargo' : null
}

test('rust-workspace-cache restores unchanged mtimes, marks edits/deletions/unverified crates dirty, fails safe, and prunes non-lib fingerprints', (t) => {
  const cargoBin = resolveRawCargo()
  if (!cargoBin) {
    t.skip('cargo not available')
    return
  }
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-ws-cache-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))

  const writeRel = (rel, content, mode) => {
    const full = path.join(dir, rel)
    fs.mkdirSync(path.dirname(full), { recursive: true })
    fs.writeFileSync(full, content, mode ? { mode } : undefined)
  }
  const git = (...args) => {
    const res = spawnSync('git', ['-C', dir, ...args], { encoding: 'utf8' })
    assert.equal(res.status, 0, res.stderr)
  }

  writeRel('.gitignore', 'target/\ncache-meta/\n')
  writeRel(
    'Cargo.toml',
    '[workspace]\nresolver = "2"\nmembers = ["crates/a", "crates/b", "crates/bin-only", "crates/control-plane/vm2-store", "crates/gateway/gateway-bin"]\n',
  )
  writeRel('crates/a/Cargo.toml', '[package]\nname = "a"\nversion = "0.1.0"\nedition = "2021"\n')
  writeRel('crates/a/src/lib.rs', 'pub fn a() -> u32 { 1 }\n')
  writeRel('crates/b/Cargo.toml', '[package]\nname = "b"\nversion = "0.1.0"\nedition = "2021"\n')
  writeRel('crates/b/src/lib.rs', 'pub fn b() -> u32 { 2 }\n')
  writeRel('crates/b/src/extra.rs', 'pub fn extra() -> u32 { 3 }\n')
  writeRel('crates/b/build.rs', 'fn main() {}\n')
  writeRel('crates/bin-only/Cargo.toml', '[package]\nname = "bin-only"\nversion = "0.1.0"\nedition = "2021"\n')
  writeRel('crates/bin-only/src/main.rs', 'fn main() {}\n')
  writeRel(
    'crates/control-plane/vm2-store/Cargo.toml',
    '[package]\nname = "vm2-store"\nversion = "0.1.0"\nedition = "2021"\n',
  )
  writeRel('crates/control-plane/vm2-store/src/lib.rs', 'pub fn store() {}\n')
  writeRel('crates/control-plane/vm2-store/build.rs', 'fn main() {}\n')
  writeRel(
    'crates/gateway/gateway-bin/Cargo.toml',
    '[package]\nname = "gateway-bin"\nversion = "0.1.0"\nedition = "2021"\n[dependencies]\nvm2-store = { path = "../../control-plane/vm2-store" }\na = { path = "../../a" }\n[[bin]]\nname = "kin-gateway"\npath = "src/main.rs"\n',
  )
  writeRel('crates/gateway/gateway-bin/src/lib.rs', 'pub fn gw() {}\n')
  writeRel('crates/gateway/gateway-bin/src/main.rs', 'fn main() {}\n')
  writeRel('crates/gateway/gateway-bin/build.rs', 'fn main() {}\n')
  writeRel('crates/gateway/gateway-bin/tests/e2e_gateway_integration.rs', '')
  writeRel('crates/gateway/gateway-bin/assets/extensions/ext.json', '{}\n')
  writeRel('migrations/001_init.sql', 'SELECT 1;\n')
  writeRel('migrations/compat/proxy_history.sql', 'SELECT 0;\n')

  git('init', '-q')
  git('config', 'user.email', 'test@localhost')
  git('config', 'user.name', 'test')
  git('add', '.')
  git('commit', '-q', '-m', 'init')

  const manifestPath = path.join(dir, 'cache-meta', 'manifest.json')
  // Missing manifest must fail safe (no files lowered to FIXED_EPOCH).
  const beforeStamp = restoreMtimes({ root: dir, manifestPath, nowSec: 1_800_000_000 })
  assert.equal(beforeStamp.active, false)
  assert.equal(beforeStamp.reason, 'manifest-missing')

  // Missing builtScope must fail closed (0 verified packages).
  const failClosed = stampCache({ root: dir, manifestPath, cargoBin, nowSec: 1_800_000_050 })
  assert.equal(failClosed.verifiedPackageCount, 0)
  assert.equal(failClosed.fileCount, 0)

  // Prepare synthetic target/debug artifacts to verify pruning:
  // - vm2-store lib + build-script fingerprints (kept) AND a stale test-lib fingerprint (pruned on --built-targets lib)
  // - b (verified on workspace scope)
  // - bin-only (no lib target -> auto-excluded on --built-targets lib!)
  // - gateway-bin (explicitly dropped)
  // - external ring crate (never lowered to FINGERPRINT_EPOCH)
  writeRel('target/debug/kin-gateway', 'elf-bin', 0o755)
  writeRel('target/debug/incremental/junk', 'inc')
  writeRel('target/debug/deps/libvm2_store-0123456789abcdef.rlib', 'rlib')
  writeRel('target/debug/deps/libvm2_store-0123456789abcdef.rmeta', 'rmeta')
  writeRel('target/debug/deps/vm2_store-fedcba9876543210.d', 'stale-test-dep')
  writeRel('target/debug/deps/libproc_macro-0123456789abcdef.so', 'so', 0o755)
  writeRel('target/debug/deps/vm2_panel-0123456789abcdef', 'test-exe', 0o755)
  writeRel('target/debug/deps/libgateway_bin-0123456789abcdef.rlib', 'gw-rlib')
  writeRel('target/debug/deps/e2e_gateway_integration-0123456789abcdef', 'gw-e2e', 0o755)
  writeRel('target/debug/deps/bin_only-0123456789abcdef.d', 'bin-only-d')
  writeRel('target/debug/.fingerprint/gateway-bin-0123456789abcdef/lib-gateway_bin', '')
  writeRel('target/debug/.fingerprint/gateway-bin-0123456789abcdef/invoked.timestamp', '')
  writeRel('target/debug/.fingerprint/bin-only-0123456789abcdef/bin-bin-only', '')
  writeRel('target/debug/.fingerprint/vm2-store-0123456789abcdef/lib-vm2_store', '')
  writeRel('target/debug/.fingerprint/vm2-store-0123456789abcdef/invoked.timestamp', '')
  writeRel('target/debug/.fingerprint/vm2-store-fedcba9876543210/test-lib-vm2_store', '')
  writeRel('target/debug/.fingerprint/vm2-store-fedcba9876543210/invoked.timestamp', '')
  writeRel('target/debug/.fingerprint/b-1111111111111111/lib-b', '')
  writeRel('target/debug/.fingerprint/b-1111111111111111/invoked.timestamp', '')
  writeRel('target/debug/.fingerprint/ring-0123456789abcdef/lib-ring', '')
  writeRel('target/debug/.fingerprint/ring-0123456789abcdef/invoked.timestamp', '')
  const extFpTime = 1_750_000_000
  fs.utimesSync(
    path.join(dir, 'target/debug/.fingerprint/ring-0123456789abcdef/invoked.timestamp'),
    extFpTime,
    extFpTime,
  )

  const stamped = stampCache({
    root: dir,
    manifestPath,
    pruneTarget: 'target/debug',
    builtScope: 'workspace',
    builtTargets: 'lib',
    dropCrates: ['gateway-bin'],
    cargoBin,
    nowSec: 1_800_000_100,
  })
  assert.equal(stamped.dirtyExcluded, 0)
  assert.equal(stamped.verifiedPackageCount, 3, 'a, b, vm2-store verified; gateway-bin & bin-only excluded')
  assert.equal(stamped.unverifiedPackageCount, 2)
  assert.equal(stamped.pruned.removedNonLibFingerprints, 1, 'stale test-lib fingerprint must be pruned')
  assert.equal(
    Math.floor(
      fs.statSync(path.join(dir, 'target/debug/.fingerprint/vm2-store-0123456789abcdef/invoked.timestamp')).mtimeMs /
        1000,
    ),
    FINGERPRINT_EPOCH,
  )
  assert.equal(
    Math.floor(
      fs.statSync(path.join(dir, 'target/debug/.fingerprint/ring-0123456789abcdef/invoked.timestamp')).mtimeMs / 1000,
    ),
    extFpTime,
    'external registry crate fingerprints must NOT be lowered to FINGERPRINT_EPOCH',
  )
  assert.ok(fs.existsSync(path.join(dir, 'target/debug/deps/libvm2_store-0123456789abcdef.rlib')))
  assert.ok(fs.existsSync(path.join(dir, 'target/debug/deps/libvm2_store-0123456789abcdef.rmeta')))
  assert.ok(fs.existsSync(path.join(dir, 'target/debug/deps/libproc_macro-0123456789abcdef.so')))
  assert.ok(!fs.existsSync(path.join(dir, 'target/debug/.fingerprint/vm2-store-fedcba9876543210')))
  assert.ok(!fs.existsSync(path.join(dir, 'target/debug/deps/vm2_store-fedcba9876543210.d')))
  assert.ok(!fs.existsSync(path.join(dir, 'target/debug/.fingerprint/bin-only-0123456789abcdef')))
  assert.ok(!fs.existsSync(path.join(dir, 'target/debug/deps/bin_only-0123456789abcdef.d')))
  assert.ok(!fs.existsSync(path.join(dir, 'target/debug/kin-gateway')))
  assert.ok(!fs.existsSync(path.join(dir, 'target/debug/incremental')))
  assert.ok(!fs.existsSync(path.join(dir, 'target/debug/deps/vm2_panel-0123456789abcdef')))
  assert.ok(!fs.existsSync(path.join(dir, 'target/debug/deps/libgateway_bin-0123456789abcdef.rlib')))
  assert.ok(!fs.existsSync(path.join(dir, 'target/debug/deps/e2e_gateway_integration-0123456789abcdef')))
  assert.ok(!fs.existsSync(path.join(dir, 'target/debug/.fingerprint/gateway-bin-0123456789abcdef')))

  // Unchanged migrations (vm2-store is verified) get FIXED_EPOCH; unverified gateway-bin files stay dirty.
  const allUnchanged = restoreMtimes({ root: dir, manifestPath, nowSec: 1_800_000_102 })
  assert.equal(allUnchanged.active, true)
  assert.equal(allUnchanged.watchedUnchanged, 1) // migrations unchanged; gateway-bin extensions not stamped
  assert.equal(Math.floor(fs.statSync(path.join(dir, 'migrations')).mtimeMs / 1000), FIXED_EPOCH)
  assert.equal(Math.floor(fs.statSync(path.join(dir, 'migrations/compat')).mtimeMs / 1000), FIXED_EPOCH)
  assert.equal(
    Math.floor(fs.statSync(path.join(dir, 'crates/bin-only/src/main.rs')).mtimeMs / 1000),
    allUnchanged.dirtySec,
    'unverified crate files must never be lowered to FIXED_EPOCH',
  )

  // Delete crates/b/src/extra.rs and add a new migration; leave crates/a untouched.
  fs.unlinkSync(path.join(dir, 'crates/b/src/extra.rs'))
  writeRel('migrations/002_next.sql', 'SELECT 2;\n')
  git('add', '-A')
  git('commit', '-q', '-m', 'delete b/extra.rs and add migration')

  // Simulate another runner whose clock is 60s behind stampSec: dirty files must still be
  // strictly > FINGERPRINT_EPOCH AND strictly < nowSec. Deletion inside `b` must invalidate `b`'s
  // Cargo.toml, build.rs, and purge `b`'s cached `.fingerprint/`.
  const restoreNow = 1_800_000_040
  const restored = restoreMtimes({ root: dir, manifestPath, nowSec: restoreNow })
  assert.equal(restored.active, true)
  assert.equal(restored.deleted, 1)
  assert.deepEqual(restored.invalidatedPackages, ['b'])
  assert.ok(
    !fs.existsSync(path.join(dir, 'target/debug/.fingerprint/b-1111111111111111')),
    'deleting a file inside verified crate b must purge b fingerprint',
  )
  assert.equal(Math.floor(fs.statSync(path.join(dir, 'crates/b/Cargo.toml')).mtimeMs / 1000), restored.dirtySec)
  assert.equal(Math.floor(fs.statSync(path.join(dir, 'crates/b/build.rs')).mtimeMs / 1000), restored.dirtySec)
  assert.ok(restored.dirtySec > FINGERPRINT_EPOCH, 'dirtySec must exceed FINGERPRINT_EPOCH')
  assert.ok(restored.dirtySec < restoreNow, 'dirtySec must stay strictly below nowSec to avoid double-compile')
  assert.equal(Math.floor(fs.statSync(path.join(dir, 'crates/a/src/lib.rs')).mtimeMs / 1000), FIXED_EPOCH)
  assert.equal(Math.floor(fs.statSync(path.join(dir, 'migrations')).mtimeMs / 1000), restored.dirtySec)
  assert.equal(
    Math.floor(fs.statSync(path.join(dir, 'crates/control-plane/vm2-store/build.rs')).mtimeMs / 1000),
    restored.dirtySec,
  )

  // Old v3 manifest and wrong-root manifest must both fail safe (rejected by v4).
  fs.writeFileSync(
    manifestPath,
    JSON.stringify({ version: 3, workspaceRoot: path.resolve(dir), stampSec: 1, files: {} }),
  )
  assert.equal(restoreMtimes({ root: dir, manifestPath, nowSec: 1_800_000_200 }).reason, 'manifest-mismatch')
  fs.writeFileSync(
    manifestPath,
    JSON.stringify({
      version: CACHE_VERSION,
      workspaceRoot: '/other/root',
      stampSec: 1,
      verifiedPackages: [],
      files: {},
    }),
  )
  assert.equal(restoreMtimes({ root: dir, manifestPath, nowSec: 1_800_000_200 }).reason, 'manifest-mismatch')

  // Verify vm2api's real workspace closure excludes proxy-daemon for gateway-bin closure
  // and includes all 37 non-gateway-bin crates for workspace scope.
  const repoPkgs = inspectWorkspacePackages(REPO_ROOT, { cargoBin })
  assert.ok(repoPkgs && repoPkgs.size >= 38)
  const gwClosure = resolveVerifiedPackages(repoPkgs, {
    builtScope: 'closure',
    builtRoots: ['gateway-bin'],
    includeRootDevDeps: true,
    builtTargets: 'lib',
    dropCrates: ['gateway-bin'],
  })
  assert.ok(!gwClosure.has('gateway-bin'), 'gateway-bin must be excluded when dropped')
  assert.ok(!gwClosure.has('proxy-daemon'), 'proxy-daemon is outside gateway-bin closure and must NOT be stamped')
  assert.ok(gwClosure.has('vm2-store') && gwClosure.has('vm2-panel') && gwClosure.has('gateway-store'))
  const wsWarm = resolveVerifiedPackages(repoPkgs, {
    builtScope: 'workspace',
    builtTargets: 'lib',
    dropCrates: ['gateway-bin'],
  })
  assert.ok(wsWarm.has('proxy-daemon'), 'workspace lib warmer must verify proxy-daemon')
  assert.ok(!wsWarm.has('gateway-bin'))
})

test('real cargo soundness: partial-build stamp never serves stale rlib for unbuilt crate, and file deletion forces rebuild', (t) => {
  const cargoBin = resolveRawCargo()
  if (!cargoBin) {
    t.skip('cargo not available in PATH')
    return
  }

  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-cargo-soundness-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  const manifestPath = path.join(dir, 'cache-meta', 'manifest.json')
  const cargoEnv = {
    ...process.env,
    CARGO_INCREMENTAL: '0',
    CARGO_PROFILE_DEV_DEBUG: '0',
    CARGO_PROFILE_TEST_DEBUG: '0',
    RUSTC_WRAPPER: '',
  }
  delete cargoEnv.CARGO_TARGET_DIR

  const writeRel = (rel, content) => {
    const full = path.join(dir, rel)
    fs.mkdirSync(path.dirname(full), { recursive: true })
    fs.writeFileSync(full, content, 'utf8')
  }
  const git = (...args) => {
    const res = spawnSync('git', ['-C', dir, ...args], { encoding: 'utf8' })
    assert.equal(res.status, 0, res.stderr)
  }
  const cargo = (...args) => spawnSync(cargoBin, args, { cwd: dir, env: cargoEnv, encoding: 'utf8' })
  const touchAll = (sec) => {
    const tracked = spawnSync('git', ['-C', dir, 'ls-files', '-z'], { encoding: 'utf8' })
      .stdout.split('\0')
      .filter(Boolean)
    for (const rel of tracked) {
      const full = path.join(dir, rel)
      if (fs.existsSync(full)) fs.utimesSync(full, sec, sec)
    }
  }

  writeRel('.gitignore', 'target/\ncache-meta/\n')
  writeRel('Cargo.toml', '[workspace]\nresolver = "2"\nmembers = ["crates/a", "crates/b"]\n')
  writeRel('crates/a/Cargo.toml', '[package]\nname = "a"\nversion = "0.1.0"\nedition = "2021"\n')
  writeRel(
    'crates/a/build.rs',
    'fn main() {\n  println!("cargo:rerun-if-changed=assets");\n  let count = std::fs::read_dir("assets").unwrap().count();\n  println!("cargo:rustc-env=ASSET_COUNT={count}");\n}\n',
  )
  writeRel('crates/a/assets/one.txt', '1\n')
  writeRel('crates/a/assets/two.txt', '2\n')
  writeRel(
    'crates/a/src/lib.rs',
    'pub fn asset_count() -> usize { env!("ASSET_COUNT").parse().unwrap() }\n#[test] fn test_assets() { assert_eq!(asset_count(), 2); }\n',
  )
  writeRel('crates/b/Cargo.toml', '[package]\nname = "b"\nversion = "0.1.0"\nedition = "2021"\n')
  writeRel('crates/b/src/lib.rs', 'pub fn val() -> i32 { 1 }\n')
  writeRel('crates/b/tests/it.rs', '#[test] fn test_b_val() { assert_eq!(b::val(), 1); }\n')

  git('init', '-q')
  git('config', 'user.email', 'test@localhost')
  git('config', 'user.name', 'test')
  git('add', '.')
  git('commit', '-q', '-m', 'init')

  // 1. Full workspace --lib build & stamp (a + b both verified).
  let res = cargo('build', '--workspace', '--lib')
  assert.equal(res.status, 0, res.stderr)
  const s1 = stampCache({
    root: dir,
    manifestPath,
    pruneTarget: 'target/debug',
    builtScope: 'workspace',
    builtTargets: 'lib',
    cargoBin,
  })
  assert.equal(s1.verifiedPackageCount, 2)

  // 2. Break b::val() so tests/it.rs MUST FAIL (returns 999 instead of 1).
  writeRel('crates/b/src/lib.rs', 'pub fn val() -> i32 { 999 }\n')
  git('add', 'crates/b/src/lib.rs')
  git('commit', '-q', '-m', 'break b')
  const t1 = Math.floor(Date.now() / 1000)
  touchAll(t1)

  // 3. Restore, build ONLY `a`, and stamp with --built-closure a (simulating gateway-bin-unit skipping proxy-daemon).
  restoreMtimes({ root: dir, manifestPath, nowSec: t1 })
  res = cargo('test', '-p', 'a', '--lib')
  assert.equal(res.status, 0, res.stderr)
  const s2 = stampCache({
    root: dir,
    manifestPath,
    pruneTarget: 'target/debug',
    builtScope: 'closure',
    builtRoots: ['a'],
    includeRootDevDeps: true,
    builtTargets: 'lib',
    cargoBin,
  })
  assert.equal(s2.verifiedPackageCount, 1, 'only a was built; b must NOT be stamped verified')
  assert.equal(s2.unverifiedPackageCount, 1)

  // 4. Fresh checkout mtimes, restore from s2, run `cargo test -p b --test it`:
  //    MUST recompile b and FAIL (never false-green with stale libb.rlib!).
  const t2 = t1 + 5
  touchAll(t2)
  restoreMtimes({ root: dir, manifestPath, nowSec: t2 })
  const testB = cargo('test', '-p', 'b', '--test', 'it')
  assert.notEqual(testB.status, 0, 'broken crate b MUST fail after partial-build stamp of crate a')
  assert.match(testB.stdout, /left:\s*999[\s\S]*right:\s*1/, 'b must recompile and execute the broken value 999')

  // 5. Delete crates/a/assets/two.txt (outside WATCHED_BUILD_DIRS, inside crate a) ->
  //    restoreMtimes must invalidate crate a so build.rs reruns and test_assets fails (count=1 != 2).
  fs.unlinkSync(path.join(dir, 'crates/a/assets/two.txt'))
  git('add', '-A')
  git('commit', '-q', '-m', 'delete asset in a')
  const t3 = t2 + 5
  touchAll(t3)
  const r3 = restoreMtimes({ root: dir, manifestPath, nowSec: t3 })
  assert.equal(r3.deleted, 1)
  assert.deepEqual(r3.invalidatedPackages, ['a'])
  const testA = cargo('test', '-p', 'a', '--lib')
  assert.notEqual(testA.status, 0, 'deleting a file inside crate a must re-run build.rs and fail test_assets')
  assert.match(testA.stdout, /left:\s*1[\s\S]*right:\s*2/)
})
