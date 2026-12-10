#!/usr/bin/env node
/**
 * Business-surface registry check and migration freeze guard.
 *
 *   node scripts/ci/check-surfaces.mjs
 *   node scripts/ci/check-surfaces.mjs --changed-files a.mjs,b.mjs --labels dual-landing
 *   node scripts/ci/check-surfaces.mjs --diff origin/dev...HEAD
 *
 * 1. Registry completeness: every route group in contracts/routes.json, every table in
 *    contracts/data-ownership.json, and every top-level directory under src/lib/ (for non-retired
 *    surfaces) must be accounted for in contracts/surfaces.json, with valid states and unique IDs.
 * 2. Freeze guard (when --changed-files or --diff is passed):
 *    - state == "node":        Node changes allowed freely.
 *    - state == "porting":     Changes under node_paths require label `dual-landing` or `p0-fix`.
 *    - state == "rust-canary" / "rust": Changes under node_paths require label `p0-fix`.
 *    - state == "retired":     Changes under node_paths are forbidden.
 */
import { execFileSync } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..')
export const VALID_STATES = new Set(['node', 'porting', 'rust-canary', 'rust', 'retired'])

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

export function validateRegistry(root = REPO_ROOT) {
  const errors = []
  const doc = readJson(path.join(root, 'contracts', 'surfaces.json'))
  const routes = readJson(path.join(root, 'contracts', 'routes.json'))
  const ownership = readJson(path.join(root, 'contracts', 'data-ownership.json'))

  if (!Array.isArray(doc.surfaces) || doc.surfaces.length === 0) {
    return ['contracts/surfaces.json must contain a non-empty surfaces array']
  }

  const seenIds = new Set()
  const declaredGroups = new Set()
  const declaredTables = new Set()
  const seenNodePaths = new Map()

  const actualGroups = new Set(routes.routes.map((r) => r.group))
  const actualTables = new Set(Object.keys(ownership.tables || {}))
  const actualWebFeatures = new Set(listDirs(path.join(root, 'web', 'src', 'features')))
  const actualNodeLibDirs = new Set(listDirs(path.join(root, 'src', 'lib')).map((d) => `src/lib/${d}/`))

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
      if (!np.endsWith('/')) {
        errors.push(`${surface.id}: node_paths entry "${np}" must end with "/"`)
      }
      if (seenNodePaths.has(np)) {
        errors.push(`${surface.id}: node_paths "${np}" already owned by ${seenNodePaths.get(np)}`)
      } else {
        seenNodePaths.set(np, surface.id)
      }
      if (surface.state !== 'retired' && !fs.existsSync(path.join(root, np))) {
        errors.push(`${surface.id}: node_paths "${np}" does not exist`)
      }
    }

    for (const wf of surface.web_features || []) {
      if (actualWebFeatures.size > 0 && !actualWebFeatures.has(wf)) {
        errors.push(`${surface.id}: unknown web feature "${wf}"`)
      }
    }
  }

  for (const g of [...actualGroups].sort()) {
    if (!declaredGroups.has(g)) errors.push(`route group "${g}" from routes.json is not assigned to any surface`)
  }
  for (const t of [...actualTables].sort()) {
    if (!declaredTables.has(t)) errors.push(`table "${t}" from data-ownership.json is not assigned to any surface`)
  }
  for (const dir of [...actualNodeLibDirs].sort()) {
    if (!seenNodePaths.has(dir)) errors.push(`Node directory "${dir}" is not assigned to any surface`)
  }

  return errors
}

export function checkFreeze({ surfaces, changedFiles, labels = [] }) {
  const labelSet = new Set(labels.map((l) => String(l).trim().toLowerCase()).filter(Boolean))
  const violations = []

  for (const rawFile of changedFiles) {
    const file = String(rawFile).replace(/\\/g, '/').replace(/^\.\//, '')
    if (!file) continue
    for (const surface of surfaces) {
      if (surface.state === 'node') continue
      const matched = (surface.node_paths || []).find((prefix) => file.startsWith(prefix))
      if (!matched) continue

      if (surface.state === 'retired') {
        violations.push(`${file} hits retired surface ${surface.id} (${matched}): Node path is retired`)
      } else if (surface.state === 'porting') {
        if (!labelSet.has('dual-landing') && !labelSet.has('p0-fix')) {
          violations.push(
            `${file} hits porting surface ${surface.id} (${matched}): add PR label "dual-landing" (with matching Rust work) or "p0-fix"`,
          )
        }
      } else if (surface.state === 'rust-canary' || surface.state === 'rust') {
        if (!labelSet.has('p0-fix')) {
          violations.push(
            `${file} hits ${surface.state} surface ${surface.id} (${matched}): only "p0-fix" changes are allowed on Node paths`,
          )
        }
      }
    }
  }

  return violations
}

function parseArgs(argv) {
  const opts = { changedFiles: null, diffRange: null, labels: [] }
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i]
    if (arg === '--changed-files' && argv[i + 1] !== undefined) {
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
  const errors = validateRegistry(REPO_ROOT)
  if (errors.length > 0) {
    for (const e of errors) console.error(`[surfaces] ${e}`)
    process.exit(1)
  }

  const doc = readJson(path.join(REPO_ROOT, 'contracts', 'surfaces.json'))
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
    const violations = checkFreeze({ surfaces: doc.surfaces, changedFiles, labels: opts.labels })
    if (violations.length > 0) {
      for (const v of violations) console.error(`[surfaces:freeze] ${v}`)
      process.exit(1)
    }
  }

  const counts = {}
  for (const s of doc.surfaces) counts[s.state] = (counts[s.state] || 0) + 1
  const summary = Object.entries(counts)
    .map(([k, v]) => `${k}=${v}`)
    .join(' ')
  console.log(`[surfaces] OK ${doc.surfaces.length} surfaces (${summary})`)
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main()
}
