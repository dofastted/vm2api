#!/usr/bin/env node
/**
 * Business-surface registry check.
 *
 *   node tools/ci/check-surfaces.mjs [--strict]
 *
 * Registry completeness (file-level):
 *  - Every file under scripts/ and tools/ must resolve unambiguously to one script bucket in
 *    shared_runtime. No script may load a SQLite driver.
 *  - A file no rule resolves is a warning by default (in-flight PRs add files before they have an
 *    entry) and an error under `--strict`. Every other registry inconsistency is always an error.
 *  - Every Rust crate under crates/<domain>/<crate> (containing Cargo.toml) must appear in a surface
 *    or rust_infra_crates with no duplicate crate names, and every crate a surface lists in rust_crates
 *    must exist there. Crates that are only planned go in rust_planned_crates, which must NOT exist yet
 *    (the registry never claims Rust code that is not there).
 *  - Every route group in contracts/routes.json, every table in contracts/data-ownership.json,
 *    and every feature dir in web/src/features/ must be accounted for.
 *  - Exact file rules override parent directory prefixes; duplicate rules are forbidden.
 *
 * Every surface is Rust. Extension surfaces written for the former migration registry may still say
 * `"state": "rust"` and `"node_paths": []`; any other value is an error.
 */
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { readContract } from './check-contracts.mjs'

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..')
const SHARED_PATH_BUCKETS = ['shared_schema_and_config']
const SCRIPT_BUCKETS = ['retained_python_runtime', 'retained_shell_and_ops', 'repo_tooling_and_ci']
const SCRIPT_DIRS = ['scripts', 'tools']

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
 *  - `unclassified`: files under scripts/ or tools/ that no rule resolves. Files added by in-flight PRs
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

  const registerRule = (rule, ownerLabel) => {
    if (!rule || typeof rule !== 'string') {
      errors.push(`${ownerLabel}: invalid path rule`)
      return
    }
    if (seenRules.has(rule)) {
      errors.push(`${ownerLabel}: path rule "${rule}" already owned by ${seenRules.get(rule)}`)
    } else {
      seenRules.set(rule, ownerLabel)
    }
    if (!fs.existsSync(path.join(root, rule))) {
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

    if (surface.state !== undefined && surface.state !== 'rust') {
      errors.push(`${surface.id}: invalid state "${surface.state}" (every surface is rust)`)
    }
    if (surface.node_paths !== undefined && !(Array.isArray(surface.node_paths) && surface.node_paths.length === 0)) {
      errors.push(`${surface.id}: node_paths must be empty (there is no Node code to own)`)
    }

    for (const g of surface.route_groups || []) {
      if (!actualGroups.has(g)) errors.push(`${surface.id}: unknown route group "${g}"`)
      declaredGroups.add(g)
    }

    for (const t of surface.tables || []) {
      if (!actualTables.has(t)) errors.push(`${surface.id}: unknown table "${t}" (not in data-ownership.json)`)
      declaredTables.add(t)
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
  for (const bucket of [...SHARED_PATH_BUCKETS, ...SCRIPT_BUCKETS]) {
    for (const rule of shared[bucket] || []) {
      registerRule(rule, `shared_runtime.${bucket}`)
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

  // 4. Every file under scripts/ and tools/ must resolve unambiguously
  const skipPyCache = (rel, entry) => entry.name === '__pycache__' || rel.endsWith('.pyc')
  const scriptFiles = SCRIPT_DIRS.flatMap((dir) => walkFiles(root, dir, skipPyCache))
  for (const f of scriptFiles) {
    if (!resolveScriptOwner(f, doc)) {
      unclassified.push(`unclassified ${f.split('/')[0]} file: ${f}`)
    }
  }

  // Match literal driver imports, not the SQL dialect adapter or migration error messages.
  const sqliteImport =
    /\b(?:from\s*|import\s*(?:\(\s*)?|require\s*\(\s*)['"](?:node:sqlite|better-sqlite3|sqlite3|sqlite)['"]/
  for (const file of scriptFiles) {
    if (!/\.[cm]?js$/.test(file)) continue
    if (sqliteImport.test(fs.readFileSync(path.join(root, file), 'utf8'))) {
      errors.push(`SQLite driver in a script: ${file}`)
    }
  }

  return { errors, unclassified }
}

export function validateRegistry(root = REPO_ROOT, { strict = true } = {}) {
  const { errors, unclassified } = collectRegistryIssues(root)
  return strict ? [...errors, ...unclassified] : errors
}

function main() {
  const strict = process.argv.includes('--strict')
  const { errors, unclassified } = collectRegistryIssues(REPO_ROOT)
  if (strict) errors.push(...unclassified)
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
  const skipPyCache = (rel, entry) => entry.name === '__pycache__' || rel.endsWith('.pyc')
  const scriptCount = SCRIPT_DIRS.flatMap((dir) => walkFiles(REPO_ROOT, dir, skipPyCache)).length
  const pending = unclassified.length > 0 ? `, ${unclassified.length} unclassified (warning)` : ''
  console.log(
    `[surfaces] OK ${doc.surfaces.length} surfaces, ${scriptCount - unclassified.length} scripts classified${pending}`,
  )
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main()
}
