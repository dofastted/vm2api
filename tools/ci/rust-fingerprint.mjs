#!/usr/bin/env node
/**
 * Content-addressed input fingerprints for vm2api Rust CI jobs, plus verified pass
 * reuse lookup against same-repository GitHub Actions runs.
 *
 * Usage:
 *   node tools/ci/rust-fingerprint.mjs                  # print JSON fingerprints
 *   node tools/ci/rust-fingerprint.mjs --check-reuse    # query GitHub API for verified passes
 *   node tools/ci/rust-fingerprint.mjs --check-reuse --github-output "$GITHUB_OUTPUT"
 *
 * Security / integrity invariants:
 *   - Only reuses runs from the SAME repository (head_repository.id === repository.id).
 *     Fork PR runs are never trusted or accepted.
 *   - Only reuses runs from `.github/workflows/test.yml` (which is itself hashed into the
 *     fingerprint, so any workflow modification invalidates reuse).
 *   - Only reuses jobs whose GitHub server-side status is `completed` and conclusion is
 *     `success`; for matrix job `rust-test`, ALL required shards must be `success` and no
 *     shard may have a non-success conclusion.
 *   - Fails open to running the job on any lookup miss, timeout, rate limit, or API error.
 */
import { execFileSync } from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..')

export const FINGERPRINT_VERSION = 'rust-fp-v1'
export const ARTIFACT_PREFIX = 'rust-pass-v1'
export const WORKFLOW_PATH = '.github/workflows/test.yml'

// Files outside crates/ that are compiled in via include_str!/include_bytes!, read at test
// runtime via CARGO_MANIFEST_DIR, read by build.rs, or define toolchain/CI execution semantics.
export const CORE_EXACT_FILES = new Set([
  'Cargo.toml',
  'Cargo.lock',
  'rust-toolchain.toml',
  'mise.toml',
  'VERSION',
  'deploy/payload.json',
  'docker/kin-kvm/kin-kvm-entry',
  'scripts/docker-entrypoint.sh',
  'tools/dubias/worker.py',
  '.github/workflows/test.yml',
])

export const CORE_DIR_PREFIXES = [
  'crates/',
  'config/',
  'migrations/',
  'contracts/',
  'tools/ci/',
  'test/fixtures/',
  '.cargo/',
]

// Additional files read only by the `rust-gateway` job (check-contracts, check-surfaces, npm ci).
const GATEWAY_EXTRA_EXACT_FILES = new Set([
  'Dockerfile',
  'deploy/Dockerfile.arm64-control',
  'package.json',
  'package-lock.json',
])

const GATEWAY_EXTRA_DIR_PREFIXES = ['scripts/', 'tools/']

export const REQUIRED_JOB_SHARDS = {
  'rust-lint': { exact: ['rust-lint'], prefix: null },
  'rust-test': {
    exact: [
      'rust-test (gateway-bin-unit)',
      'rust-test (gateway-bin-e2e)',
      'rust-test (panel-cp)',
      'rust-test (pg-stores)',
      'rust-test (workspace-core)',
      'rust-test (workspace-rest)',
    ],
    prefix: 'rust-test (',
  },
  'rust-test-quota': { exact: ['rust-test-quota'], prefix: null },
  'rust-gateway': { exact: ['rust-gateway'], prefix: null },
}

export function isCoreRustInput(relPath) {
  const p = relPath.replace(/\\/g, '/')
  if (CORE_EXACT_FILES.has(p)) return true
  if (p.startsWith('crates/') && p.endsWith('.md')) return false
  return CORE_DIR_PREFIXES.some((prefix) => p.startsWith(prefix))
}

export function isLockEnvInput(relPath) {
  const p = relPath.replace(/\\/g, '/')
  if (p === 'Cargo.toml' || p === 'Cargo.lock' || p === 'rust-toolchain.toml' || p === 'mise.toml') return true
  if (p.startsWith('.cargo/')) return true
  return p.startsWith('crates/') && p.endsWith('/Cargo.toml')
}

export function isWsDepsInput(relPath) {
  const p = relPath.replace(/\\/g, '/')
  if (!isCoreRustInput(p)) return false
  if (p.startsWith('crates/gateway/gateway-bin/')) return false
  if (p === WORKFLOW_PATH || p.startsWith('tools/ci/')) return false
  // Runtime-only or gateway-bin-only inputs do not affect upstream crate `.rlib`s.
  if (
    p === 'VERSION' ||
    p === 'scripts/docker-entrypoint.sh' ||
    p === 'docker/kin-kvm/kin-kvm-entry' ||
    p.startsWith('contracts/')
  ) {
    return false
  }
  return true
}

export function isGatewayExtraInput(relPath) {
  const p = relPath.replace(/\\/g, '/')
  if (GATEWAY_EXTRA_EXACT_FILES.has(p)) return true
  return GATEWAY_EXTRA_DIR_PREFIXES.some((prefix) => p.startsWith(prefix))
}

export function hasCoreRustChanges(changedPaths) {
  if (!Array.isArray(changedPaths) || changedPaths.length === 0) return true
  return changedPaths.some((p) => typeof p === 'string' && isCoreRustInput(p))
}

function listRepoFiles(root) {
  const raw = execFileSync('git', ['-C', root, 'ls-files', '-z', '--cached', '--others', '--exclude-standard'], {
    encoding: 'buffer',
    maxBuffer: 64 * 1024 * 1024,
  })
  const entries = raw
    .toString('utf8')
    .split('\0')
    .filter((s) => s.length > 0)
  return [...new Set(entries)].sort((a, b) => (a < b ? -1 : a > b ? 1 : 0))
}

function hashFileEntry(root, relPath) {
  const full = path.join(root, relPath)
  let st
  try {
    st = fs.lstatSync(full)
  } catch {
    return null
  }
  if (st.isSymbolicLink()) {
    const linkTarget = fs.readlinkSync(full)
    const digest = crypto.createHash('sha256').update(linkTarget).digest('hex')
    return `L ${relPath}\0${digest}\n`
  }
  if (!st.isFile()) return null
  const mode = (st.mode & 0o111) !== 0 ? 'X' : 'F'
  const digest = crypto.createHash('sha256').update(fs.readFileSync(full)).digest('hex')
  return `${mode} ${relPath}\0${digest}\n`
}

function listWebFeatureDirs(root) {
  const dir = path.join(root, 'web', 'src', 'features')
  if (!fs.existsSync(dir)) return []
  return fs
    .readdirSync(dir, { withFileTypes: true })
    .filter((d) => d.isDirectory())
    .map((d) => d.name)
    .sort((a, b) => (a < b ? -1 : a > b ? 1 : 0))
}

export function computeFingerprints(root = REPO_ROOT) {
  const files = listRepoFiles(root)
  const coreHash = crypto.createHash('sha256').update(`${FINGERPRINT_VERSION}:core\n`)
  const gwExtraHash = crypto.createHash('sha256').update(`${FINGERPRINT_VERSION}:gateway-extra\n`)
  const lockEnvHash = crypto.createHash('sha256').update(`${FINGERPRINT_VERSION}:lock-env\n`)
  const wsDepsHash = crypto.createHash('sha256').update(`${FINGERPRINT_VERSION}:ws-deps\n`)

  let coreFiles = 0
  let gatewayExtraFiles = 0

  for (const rel of files) {
    const inCore = isCoreRustInput(rel)
    const inGwExtra = !inCore && isGatewayExtraInput(rel)
    if (!inCore && !inGwExtra) continue
    const line = hashFileEntry(root, rel)
    if (!line) continue
    if (inCore) {
      coreHash.update(line)
      coreFiles++
      if (isLockEnvInput(rel)) lockEnvHash.update(line)
      if (isWsDepsInput(rel)) wsDepsHash.update(line)
    } else {
      gwExtraHash.update(line)
      gatewayExtraFiles++
    }
  }

  // check-surfaces.mjs checks the set of feature directory names under web/src/features/.
  const webFeatures = listWebFeatureDirs(root)
  gwExtraHash.update(`D web/src/features\0${webFeatures.join(',')}\n`)

  const coreFull = coreHash.digest('hex')
  const core = coreFull.slice(0, 32)
  const gatewayFull = crypto
    .createHash('sha256')
    .update(`${FINGERPRINT_VERSION}:gateway\n${coreFull}\n${gwExtraHash.digest('hex')}\n`)
    .digest('hex')
  const gateway = gatewayFull.slice(0, 32)
  const lockEnv = lockEnvHash.digest('hex').slice(0, 16)
  const wsDeps = wsDepsHash.digest('hex').slice(0, 16)

  return {
    version: FINGERPRINT_VERSION,
    core,
    gateway,
    lockEnv,
    wsDeps,
    coreFiles,
    gatewayExtraFiles,
  }
}

export function receiptArtifactName(jobKey, fp) {
  return `${ARTIFACT_PREFIX}-${jobKey}-${fp}`
}

export function jobsSatisfyJobKey(jobKey, jobs) {
  const spec = REQUIRED_JOB_SHARDS[jobKey]
  if (!spec || !Array.isArray(jobs)) return false
  const byName = new Map()
  for (const j of jobs) {
    if (j && typeof j.name === 'string') byName.set(j.name, j)
  }
  for (const reqName of spec.exact) {
    const job = byName.get(reqName)
    if (!job || job.status !== 'completed' || job.conclusion !== 'success') return false
  }
  if (spec.prefix) {
    for (const j of jobs) {
      if (j && typeof j.name === 'string' && j.name.startsWith(spec.prefix)) {
        if (j.status !== 'completed' || j.conclusion !== 'success') return false
      }
    }
  }
  return true
}

export async function findVerifiedPass({
  jobKey,
  fp,
  repo,
  token,
  currentRunId = '',
  apiBase = 'https://api.github.com',
  fetchImpl = fetch,
}) {
  if (!repo || !token || !fp) return null
  const artifactName = receiptArtifactName(jobKey, fp)
  const headers = {
    Accept: 'application/vnd.github+json',
    Authorization: `Bearer ${token}`,
    'User-Agent': 'vm2api-rust-fingerprint',
    'X-GitHub-Api-Version': '2022-11-28',
  }

  const getJson = async (url) => {
    const res = await fetchImpl(url, { headers, signal: AbortSignal.timeout(15_000) })
    if (!res.ok) {
      throw new Error(`HTTP ${res.status} for ${url}`)
    }
    return res.json()
  }

  const listUrl = `${apiBase}/repos/${repo}/actions/artifacts?name=${encodeURIComponent(artifactName)}&per_page=20`
  const data = await getJson(listUrl)
  const artifacts = Array.isArray(data?.artifacts) ? data.artifacts : []

  let checked = 0
  for (const art of artifacts) {
    if (checked >= 5) break
    if (!art || art.name !== artifactName || art.expired === true) continue
    const wr = art.workflow_run
    if (!wr || !wr.id) continue
    if (currentRunId && String(wr.id) === String(currentRunId)) continue
    // Reject forks immediately at the artifact metadata level.
    if (wr.repository_id == null || wr.head_repository_id !== wr.repository_id) continue

    checked++
    const run = await getJson(`${apiBase}/repos/${repo}/actions/runs/${wr.id}`)
    if (!run || run.path !== WORKFLOW_PATH) continue
    if (!run.repository || run.repository.id == null) continue
    if (!run.head_repository || run.head_repository.id !== run.repository.id) continue
    if (String(run.repository.full_name || '').toLowerCase() !== String(repo).toLowerCase()) continue

    const jobsResp = await getJson(`${apiBase}/repos/${repo}/actions/runs/${wr.id}/jobs?per_page=100`)
    if (!jobsSatisfyJobKey(jobKey, jobsResp?.jobs)) continue

    return {
      runId: String(run.id),
      htmlUrl: run.html_url || `https://github.com/${repo}/actions/runs/${run.id}`,
      headSha: run.head_sha || wr.head_sha || '',
      artifactId: String(art.id),
    }
  }
  return null
}

function resolveLocalToken() {
  if (process.env.GITHUB_TOKEN) return process.env.GITHUB_TOKEN
  try {
    return execFileSync('gh', ['auth', 'token'], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] }).trim()
  } catch {
    return ''
  }
}

function resolveRepo(root) {
  if (process.env.GITHUB_REPOSITORY) return process.env.GITHUB_REPOSITORY
  try {
    const url = execFileSync('git', ['-C', root, 'remote', 'get-url', 'origin'], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore'],
    }).trim()
    const m = /github\.com[:/]([^/]+\/[^/.]+?)(?:\.git)?$/.exec(url)
    return m ? m[1] : ''
  } catch {
    return ''
  }
}

async function main() {
  const args = process.argv.slice(2)
  const checkReuse = args.includes('--check-reuse')
  const noReuse = args.includes('--no-reuse')
  const outIdx = args.indexOf('--github-output')
  const githubOutputPath = outIdx >= 0 ? args[outIdx + 1] : ''
  const changedEnvIdx = args.indexOf('--changed-files-env')
  const changedEnvName = changedEnvIdx >= 0 ? args[changedEnvIdx + 1] : ''

  if (changedEnvName && process.env[changedEnvName]) {
    let parsed = null
    try {
      parsed = JSON.parse(process.env[changedEnvName])
    } catch {
      parsed = null
    }
    if (Array.isArray(parsed) && parsed.length > 0 && !hasCoreRustChanges(parsed)) {
      if (githubOutputPath) {
        const lines = [
          'rust_required=false',
          'rust_core_fp=',
          'rust_gateway_fp=',
          'rust_lock_fp=',
          'rust_ws_deps_fp=',
          'rust_lint_reuse_run=',
          'rust_test_reuse_run=',
          'rust_test_quota_reuse_run=',
          'rust_gateway_reuse_run=',
        ]
        fs.appendFileSync(githubOutputPath, `${lines.join('\n')}\n`, 'utf8')
      }
      console.log(
        `[rust-fingerprint] all ${parsed.length} matched path(s) are non-Rust docs (e.g. crates/**/*.md); skipping Rust CI`,
      )
      return
    }
  }

  const fps = computeFingerprints(REPO_ROOT)
  const jobFpMap = {
    'rust-lint': fps.core,
    'rust-test': fps.core,
    'rust-test-quota': fps.core,
    'rust-gateway': fps.gateway,
  }

  const reuse = {
    'rust-lint': null,
    'rust-test': null,
    'rust-test-quota': null,
    'rust-gateway': null,
  }

  if (checkReuse && !noReuse) {
    const token = resolveLocalToken()
    const repo = resolveRepo(REPO_ROOT)
    const currentRunId = process.env.GITHUB_RUN_ID || ''
    if (!token || !repo) {
      console.error('[rust-fingerprint] missing GITHUB_TOKEN or GITHUB_REPOSITORY; skipping reuse lookup')
    } else {
      await Promise.all(
        Object.entries(jobFpMap).map(async ([jobKey, fp]) => {
          try {
            reuse[jobKey] = await findVerifiedPass({ jobKey, fp, repo, token, currentRunId })
          } catch (err) {
            console.error(`[rust-fingerprint] lookup error for ${jobKey} (${fp}): ${err.message}; will run normally`)
            reuse[jobKey] = null
          }
        }),
      )
    }
  }

  if (githubOutputPath) {
    const lines = [
      'rust_required=true',
      `rust_core_fp=${fps.core}`,
      `rust_gateway_fp=${fps.gateway}`,
      `rust_lock_fp=${fps.lockEnv}`,
      `rust_ws_deps_fp=${fps.wsDeps}`,
      `rust_lint_reuse_run=${reuse['rust-lint']?.runId || ''}`,
      `rust_test_reuse_run=${reuse['rust-test']?.runId || ''}`,
      `rust_test_quota_reuse_run=${reuse['rust-test-quota']?.runId || ''}`,
      `rust_gateway_reuse_run=${reuse['rust-gateway']?.runId || ''}`,
    ]
    fs.appendFileSync(githubOutputPath, `${lines.join('\n')}\n`, 'utf8')
  }

  if (checkReuse) {
    console.log(
      `[rust-fingerprint] core=${fps.core} (${fps.coreFiles} files) gateway=${fps.gateway} (+${fps.gatewayExtraFiles} files) lock=${fps.lockEnv} wsDeps=${fps.wsDeps}`,
    )
    for (const [jobKey, fp] of Object.entries(jobFpMap)) {
      const hit = reuse[jobKey]
      if (hit) {
        console.log(`  ${jobKey}: REUSE run #${hit.runId} (${hit.htmlUrl}) sha=${hit.headSha.slice(0, 9)} fp=${fp}`)
      } else {
        console.log(`  ${jobKey}: RUN (${noReuse ? 'reuse disabled' : 'no verified pass'}) fp=${fp}`)
      }
    }
  } else {
    console.log(JSON.stringify(fps, null, 2))
  }
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main().catch((err) => {
    console.error(`[rust-fingerprint] fatal: ${err.stack || err.message}`)
    process.exit(1)
  })
}
