#!/usr/bin/env node
/**
 * Business-surface registry check and migration freeze guard.
 *
 *   node scripts/ci/check-surfaces.mjs
 *   node scripts/ci/check-surfaces.mjs --changed-files a.mjs,b.mjs --labels dual-landing
 *   node scripts/ci/check-surfaces.mjs --diff origin/dev...HEAD
 *
 * 1. Registry completeness (file-level):
 *    - Every file under legacy/node/src/ (except local-only gitignored secrets like
 *      legacy/node/src/lib/oauth/auth.js) must resolve unambiguously to one business surface or
 *      shared_runtime bucket.
 *    - Every file under scripts/ and legacy/scripts/ must resolve unambiguously to one script
 *      lifecycle bucket in shared_runtime. SQLite drivers belong only to named offline migration tools.
 *    - A file no rule resolves is a warning by default (in-flight PRs add files before they have an
 *      entry) and an error under `--strict`. Every other registry inconsistency is always an error.
 *    - Every Rust crate under crates/<domain>/<crate> (containing Cargo.toml) must appear in a surface
 *      or rust_infra_crates with no duplicate crate names, and every crate a surface lists in rust_crates
 *      must exist there. Crates that are only planned go in rust_planned_crates, which must NOT exist yet
 *      (the registry never claims Rust code that is not there).
 *    - Every retained Go module (worker/, legacy/go/api-kernel/, legacy/go/redact/) must exist and not be in node_paths.
 *    - Every route group in contracts/routes.json, every table in contracts/data-ownership.json,
 *      and every feature dir in web/src/features/ must be accounted for.
 *    - Exact file rules override parent directory prefixes; duplicate rules are forbidden.
 * 2. Freeze guard (when --changed-files or --diff is passed):
 *    - Resolves each changed file to its most-specific owner surface.
 *    - state == "node":                 Node changes allowed freely.
 *    - state == "porting":              Changes require label `dual-landing` or `p0-fix`.
 *    - state == "rust-canary" / "rust": Changes require label `p0-fix`.
 *    - state == "retired":              Changes are forbidden.
 */
import { execFileSync } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { readContract } from './check-contracts.mjs'

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..')
export const VALID_STATES = new Set(['node', 'porting', 'rust-canary', 'rust', 'retired'])

const LOCAL_ONLY_SRC_FILES = new Set(['legacy/node/src/lib/oauth/auth.js', 'src/lib/oauth/auth.js'])
const SRC_SHARED_BUCKETS = ['composition_roots', 'node_shared_core', 'shared_schema_and_config']
const SCRIPT_BUCKETS = [
  'retained_python_runtime',
  'retained_shell_and_ops',
  'repo_tooling_and_ci',
  'legacy_node_scripts',
  'sqlite_migration_scripts',
]

function readJson(filePath) {
  return JSON.parse(fs.readFileSync(filePath, 'utf8'))
}

function listDirs(dirPath) {
  if (!fs.existsSync(dirPath)) return []
  return fs
    .readdirSync(dirPath, { withFileTypes: true })
    .filter((d) => d.isDirectory())
    .map((d) => d.name)
    .sort()
}

function discoverRustCrates(root, errors) {
  const cratesRoot = path.join(root, 'crates')
  const crates = new Map()
  if (!fs.existsSync(cratesRoot)) return crates
  for (const domain of listDirs(cratesRoot)) {
    const domainDir = path.join(cratesRoot, domain)
    if (fs.existsSync(path.join(domainDir, 'Cargo.toml'))) {
      errors.push(`Rust crate "crates/${domain}" must live under a domain directory crates/<domain>/<crate>`)
      continue
    }
    for (const crateName of listDirs(domainDir)) {
      const crateDir = path.join(domainDir, crateName)
      if (!fs.existsSync(path.join(crateDir, 'Cargo.toml'))) continue
      const rel = `crates/${domain}/${crateName}`
      if (crates.has(crateName)) {
        errors.push(`duplicate Rust crate "${crateName}" found at "${crates.get(crateName)}" and "${rel}"`)
      } else {
        crates.set(crateName, rel)
      }
    }
  }
  return crates
}

function walkFiles(root, relDir, skipFn = null) {
  const start = path.join(root, relDir)
  if (!fs.existsSync(start)) return []
  const out = []
  function visit(absDir, relPrefix) {
    for (const entry of fs.readdirSync(absDir, { withFileTypes: true })) {
      const rel = `${relPrefix}/${entry.name}`
      if (skipFn?.(rel, entry)) continue
      const abs = path.join(absDir, entry.name)
      if (entry.isDirectory()) visit(abs, rel)
      else if (entry.isFile()) out.push(rel)
    }
  }
  visit(start, relDir)
  return out.sort()
}

function normalizePath(p) {
  return String(p || '')
    .replace(/\\/g, '/')
    .replace(/^\.\//, '')
}

function ruleMatches(file, rule) {
  if (rule.endsWith('/')) return file.startsWith(rule)
  return file === rule
}

function specificityScore(rule) {
  // Exact file match always beats any directory prefix; longer prefix beats shorter prefix.
  return rule.endsWith('/') ? rule.length : 1_000_000 + rule.length
}

/**
 * Resolve a repo-relative file path to its most-specific owner rule across surfaces and
 * shared_runtime src buckets. Returns `{ ownerType, ownerId, rule, surface? }` or `null`.
 */
export function resolveSrcOwner(rawFile, doc) {
  const file = normalizePath(rawFile)
  let best = null

  const consider = (ownerType, ownerId, rule, surface = null) => {
    if (!ruleMatches(file, rule)) return
    const score = specificityScore(rule)
    if (!best || score > best.score) {
      best = { ownerType, ownerId, rule, surface, score }
    }
  }

  for (const surface of doc.surfaces || []) {
    for (const rule of surface.node_paths || []) {
      consider('surface', surface.id, rule, surface)
    }
  }
  const shared = doc.shared_runtime || {}
  for (const bucket of SRC_SHARED_BUCKETS) {
    for (const rule of shared[bucket] || []) {
      consider('shared', bucket, rule, null)
    }
  }
  return best
}

function resolveScriptOwner(rawFile, doc) {
  const file = normalizePath(rawFile)
  const shared = doc.shared_runtime || {}
  let best = null
  for (const bucket of SCRIPT_BUCKETS) {
    for (const rule of shared[bucket] || []) {
      if (!ruleMatches(file, rule)) continue
      const score = specificityScore(rule)
      if (!best || score > best.score) best = { bucket, rule, score }
    }
  }
  return best
}

/**
 * Split registry problems into two classes:
 *  - `errors`: the registry contradicts itself or the tree (missing paths, duplicate rules, unknown or
 *    unassigned route groups / tables / crates / web features). Always blocking.
 *  - `unclassified`: files under src/ or scripts/ that no rule resolves. Files added by in-flight PRs
 *    land here before they have a registry entry, so PR CI only warns; `--strict` turns them into errors.
 */
export function collectRegistryIssues(root = REPO_ROOT) {
  const errors = []
  const unclassified = []
  const doc = readContract(root, 'surfaces')
  const routes = readContract(root, 'routes')
  const ownership = readJson(path.join(root, 'contracts', 'data-ownership.json'))

  if (!Array.isArray(doc.surfaces) || doc.surfaces.length === 0) {
    return { errors: ['contracts/surfaces.json must contain a non-empty surfaces array'], unclassified }
  }

  const seenIds = new Set()
  const declaredGroups = new Set()
  const declaredTables = new Set()
  const declaredWebFeatures = new Set()
  const declaredRustCrates = new Set()
  const plannedCrateOwner = new Map()
  const seenRules = new Map()

  const actualGroups = new Set(routes.routes.map((r) => r.group))
  const actualTables = new Set(Object.keys(ownership.tables || {}))
  const webFeatureDirs = ['web/src/features']
  for (const id of listDirs(path.join(root, 'web', 'src', 'extensions'))) {
    if (fs.existsSync(path.join(root, 'contracts', 'extensions', `${id}.surfaces.json`))) {
      webFeatureDirs.push(`web/src/extensions/${id}`)
    }
  }
  const actualWebFeatures = new Map()
  for (const dir of webFeatureDirs) {
    for (const feature of listDirs(path.join(root, dir))) actualWebFeatures.set(feature, `${dir}/${feature}`)
  }
  const actualRustCrates = discoverRustCrates(root, errors)

  const registerRule = (rule, ownerLabel, requireExists = true) => {
    if (!rule || typeof rule !== 'string') {
      errors.push(`${ownerLabel}: invalid path rule`)
      return
    }
    if (seenRules.has(rule)) {
      errors.push(`${ownerLabel}: path rule "${rule}" already owned by ${seenRules.get(rule)}`)
    } else {
      seenRules.set(rule, ownerLabel)
    }
    if (requireExists && !fs.existsSync(path.join(root, rule))) {
      errors.push(`${ownerLabel}: path "${rule}" does not exist`)
    }
  }

  for (const surface of doc.surfaces) {
    if (!surface.id || typeof surface.id !== 'string') {
      errors.push('surface missing string id')
      continue
    }
    if (seenIds.has(surface.id)) errors.push(`duplicate surface id: ${surface.id}`)
    seenIds.add(surface.id)

    if (!VALID_STATES.has(surface.state)) {
      errors.push(`${surface.id}: invalid state "${surface.state}"`)
    }

    for (const g of surface.route_groups || []) {
      if (!actualGroups.has(g)) errors.push(`${surface.id}: unknown route group "${g}"`)
      declaredGroups.add(g)
    }

    for (const t of surface.tables || []) {
      if (!actualTables.has(t)) errors.push(`${surface.id}: unknown table "${t}" (not in data-ownership.json)`)
      declaredTables.add(t)
    }

    for (const np of surface.node_paths || []) {
      registerRule(np, surface.id, surface.state !== 'retired')
    }

    for (const rc of surface.rust_crates || []) {
      declaredRustCrates.add(rc)
      if (!actualRustCrates.has(rc)) {
        errors.push(
          `${surface.id}: rust crate "${rc}" does not exist under crates/ (a crate that is only planned goes in rust_planned_crates)`,
        )
      }
    }
    for (const pc of surface.rust_planned_crates || []) {
      if (actualRustCrates.has(pc)) {
        errors.push(`${surface.id}: planned crate "${pc}" now exists under crates/; move it to rust_crates`)
      }
      if (plannedCrateOwner.has(pc)) {
        errors.push(`${surface.id}: planned crate "${pc}" is already planned by ${plannedCrateOwner.get(pc)}`)
      } else {
        plannedCrateOwner.set(pc, surface.id)
      }
    }

    for (const wf of surface.web_features || []) {
      if (actualWebFeatures.size > 0 && !actualWebFeatures.has(wf)) {
        errors.push(`${surface.id}: unknown web feature "${wf}"`)
      }
      declaredWebFeatures.add(wf)
    }
  }

  const shared = doc.shared_runtime || {}
  for (const bucket of [...SRC_SHARED_BUCKETS, ...SCRIPT_BUCKETS, 'retained_go']) {
    for (const rule of shared[bucket] || []) {
      registerRule(rule, `shared_runtime.${bucket}`, true)
    }
  }
  for (const rc of shared.rust_infra_crates || []) {
    declaredRustCrates.add(rc)
    if (!actualRustCrates.has(rc)) {
      errors.push(`shared_runtime.rust_infra_crates: crate "${rc}" does not exist under crates/`)
    }
  }

  // 1. Route groups & tables completeness
  for (const g of [...actualGroups].sort()) {
    if (!declaredGroups.has(g)) errors.push(`route group "${g}" from routes.json is not assigned to any surface`)
  }
  for (const t of [...actualTables].sort()) {
    if (!declaredTables.has(t)) errors.push(`table "${t}" from data-ownership.json is not assigned to any surface`)
  }

  // 2. Web features completeness
  for (const [wf, dir] of actualWebFeatures) {
    if (!declaredWebFeatures.has(wf)) {
      errors.push(`web feature "${dir}" is not assigned to any surface`)
    }
  }

  // 3. Rust crates completeness
  for (const [crate, rel] of [...actualRustCrates.entries()].sort(([a], [b]) => a.localeCompare(b))) {
    if (!declaredRustCrates.has(crate)) {
      errors.push(`Rust crate "${rel}" is not assigned to any surface or rust_infra_crates`)
    }
  }

  // 4. Every file under legacy/node/src/ must resolve unambiguously
  const srcFiles = walkFiles(root, 'legacy/node/src', (rel) => LOCAL_ONLY_SRC_FILES.has(rel))
  for (const f of srcFiles) {
    if (!resolveSrcOwner(f, doc)) {
      unclassified.push(`unclassified src file: ${f}`)
    }
  }

  // 5. Every file under scripts/ and legacy/scripts/ must resolve unambiguously
  const skipPyCache = (rel, entry) => entry.name === '__pycache__' || rel.endsWith('.pyc')
  const scriptFiles = [...walkFiles(root, 'scripts', skipPyCache), ...walkFiles(root, 'legacy/scripts', skipPyCache)]
  for (const f of scriptFiles) {
    if (!resolveScriptOwner(f, doc)) {
      unclassified.push(`unclassified scripts file: ${f}`)
    }
  }

  // Match literal driver imports, not the SQL dialect adapter or migration error messages.
  const offline = new Set(shared.sqlite_migration_scripts || [])
  for (const file of offline) {
    if (!file.startsWith('legacy/scripts/') || !scriptFiles.includes(file)) {
      errors.push(`SQLite migration tools must name individual files under legacy/scripts/: ${file}`)
    }
  }
  const sqliteImport =
    /\b(?:from\s*|import\s*(?:\(\s*)?|require\s*\(\s*)['"](?:node:sqlite|better-sqlite3|sqlite3|sqlite)['"]/
  for (const file of [...srcFiles, ...scriptFiles]) {
    if (offline.has(file) || !/\.[cm]?js$/.test(file)) continue
    if (sqliteImport.test(fs.readFileSync(path.join(root, file), 'utf8'))) {
      errors.push(`SQLite driver outside offline migration tools: ${file}`)
    }
  }

  return { errors, unclassified }
}

export function validateRegistry(root = REPO_ROOT, { strict = true } = {}) {
  const { errors, unclassified } = collectRegistryIssues(root)
  return strict ? [...errors, ...unclassified] : errors
}

export function checkFreeze({ surfaces, shared_runtime = {}, changedFiles, labels = [] }) {
  const doc = { surfaces, shared_runtime }
  const labelSet = new Set(labels.map((l) => String(l).trim().toLowerCase()).filter(Boolean))
  const violations = []

  for (const rawFile of changedFiles) {
    const file = normalizePath(rawFile)
    if (!file) continue
    const resolved = resolveSrcOwner(file, doc)
    if (!resolved || resolved.ownerType !== 'surface') continue
    const surface = resolved.surface
    if (surface.state === 'node') continue

    if (surface.state === 'retired') {
      violations.push(`${file} hits retired surface ${surface.id} (${resolved.rule}): Node path is retired`)
    } else if (surface.state === 'porting') {
      if (!labelSet.has('dual-landing') && !labelSet.has('p0-fix')) {
        violations.push(
          `${file} hits porting surface ${surface.id} (${resolved.rule}): add PR label "dual-landing" (with matching Rust work) or "p0-fix"`,
        )
      }
    } else if (surface.state === 'rust-canary' || surface.state === 'rust') {
      if (!labelSet.has('p0-fix')) {
        violations.push(
          `${file} hits ${surface.state} surface ${surface.id} (${resolved.rule}): only "p0-fix" changes are allowed on Node paths`,
        )
      }
    }
  }

  return violations
}

function parseArgs(argv) {
  const opts = { changedFiles: null, diffRange: null, labels: [], strict: false }
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i]
    if (arg === '--strict') {
      opts.strict = true
    } else if (arg === '--changed-files' && argv[i + 1] !== undefined) {
      opts.changedFiles = argv[++i]
        .split(',')
        .map((s) => s.trim())
        .filter(Boolean)
    } else if (arg === '--diff' && argv[i + 1] !== undefined) {
      opts.diffRange = argv[++i]
    } else if (arg === '--labels' && argv[i + 1] !== undefined) {
      opts.labels = argv[++i]
        .split(',')
        .map((s) => s.trim())
        .filter(Boolean)
    }
  }
  if (opts.labels.length === 0 && process.env.PR_LABELS) {
    opts.labels = process.env.PR_LABELS.split(',')
      .map((s) => s.trim())
      .filter(Boolean)
  }
  return opts
}

function main() {
  const opts = parseArgs(process.argv.slice(2))
  const { errors, unclassified } = collectRegistryIssues(REPO_ROOT)
  if (opts.strict) errors.push(...unclassified)
  if (errors.length > 0) {
    for (const e of errors) console.error(`[surfaces] ${e}`)
    process.exit(1)
  }
  if (unclassified.length > 0) {
    for (const u of unclassified) {
      console.warn(`[surfaces] warning: ${u} (add it to contracts/surfaces.json; --strict makes this an error)`)
      if (process.env.GITHUB_ACTIONS) console.warn(`::warning title=surfaces::${u}`)
    }
  }

  const doc = readContract(REPO_ROOT, 'surfaces')
  let changedFiles = opts.changedFiles
  if (changedFiles === null && opts.diffRange) {
    const out = execFileSync('git', ['diff', '--name-only', opts.diffRange], {
      cwd: REPO_ROOT,
      encoding: 'utf8',
    })
    changedFiles = out
      .split('\n')
      .map((s) => s.trim())
      .filter(Boolean)
  }

  if (changedFiles !== null) {
    const violations = checkFreeze({
      surfaces: doc.surfaces,
      shared_runtime: doc.shared_runtime,
      changedFiles,
      labels: opts.labels,
    })
    if (violations.length > 0) {
      for (const v of violations) console.error(`[surfaces:freeze] ${v}`)
      process.exit(1)
    }
  }

  const srcCount = walkFiles(REPO_ROOT, 'legacy/node/src', (rel) => LOCAL_ONLY_SRC_FILES.has(rel)).length
  const skipPyCache = (rel, entry) => entry.name === '__pycache__' || rel.endsWith('.pyc')
  const scriptCount =
    walkFiles(REPO_ROOT, 'scripts', skipPyCache).length + walkFiles(REPO_ROOT, 'legacy/scripts', skipPyCache).length
  const counts = {}
  for (const s of doc.surfaces) counts[s.state] = (counts[s.state] || 0) + 1
  const summary = Object.entries(counts)
    .map(([k, v]) => `${k}=${v}`)
    .join(' ')
  const unclassifiedSrc = unclassified.filter((u) => u.startsWith('unclassified src file')).length
  const unclassifiedScripts = unclassified.length - unclassifiedSrc
  const pending = unclassified.length > 0 ? `, ${unclassified.length} unclassified (warning)` : ''
  console.log(
    `[surfaces] OK ${doc.surfaces.length} surfaces (${summary}), ${srcCount - unclassifiedSrc} src files, ${scriptCount - unclassifiedScripts} scripts classified${pending}`,
  )
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main()
}
