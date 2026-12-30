#!/usr/bin/env node
/**
 * Content-addressed mtime restoration and artifact pruning for rolling Rust
 * workspace CI caches.
 *
 * Cargo checks `source_mtime > target/debug/.fingerprint/<crate>/invoked.timestamp`
 * to decide whether a cached workspace crate must be recompiled. On a fresh CI
 * checkout every file gets the current wall-clock mtime, defeating workspace crate
 * caching even when 36 of 38 crates are byte-identical to the cached `dev` build.
 *
 * Soundness protocol (CACHE_VERSION = 4):
 *   1. `stamp` discovers the full workspace package graph via `cargo metadata`
 *      (never hardcoded crate lists) and computes the exact set of packages
 *      verified fresh by THIS build (`--built-workspace` or `--built-closure <pkgs>`,
 *      minus `--drop-crates`, and restricted to library-bearing packages when
 *      `--built-targets lib`).
 *   2. Every unverified workspace package (dropped crates AND any crate outside
 *      this build's dependency closure, such as `proxy-daemon` when stamping
 *      `gateway-bin-unit`, or any future crate) is:
 *      - Purged completely from `target/debug/{deps,.fingerprint,build}` (all its
 *        lib/bin/test/example/bench/build-script targets), AND
 *      - Excluded from `manifest.files` (and its `.fingerprint/` is never
 *        normalized), so subsequent jobs ALWAYS compile it fresh from source.
 *   3. When `--built-targets lib`, any non-library `.fingerprint/` entries
 *      (`test-*`, `bin-*`, `bench-*`, `example-*`) and their matching `deps/*-<hash>*`
 *      files are also purged so stale test/bin targets can never survive a `--lib`
 *      stamp.
 *   4. `restore` validates `version === 4` and `workspaceRoot` (rejecting older v3
 *      or mismatched manifests fail-closed), normalizes ONLY `verifiedPackages`
 *      `.fingerprint/` + `build/` entries to `FINGERPRINT_EPOCH` (2020-01-02Z),
 *      sets unchanged clean files in `manifest.files` to `FIXED_EPOCH` (2020-01-01Z),
 *      sets changed/added/dirty/unverified files to `dirtySec = max(FINGERPRINT_EPOCH + 10,
 *      nowSec - 2)`, and on any file deletion since `manifest.files` marks ancestor
 *      directories + owning package `Cargo.toml`/`build.rs` dirty and purges that
 *      package's cached `.fingerprint/` + `build/` entries.
 */
import { execFileSync } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..')

export const CACHE_VERSION = 4
export const FIXED_EPOCH = 1577836800 // 2020-01-01T00:00:00Z
export const FINGERPRINT_EPOCH = 1577923200 // 2020-01-02T00:00:00Z
export const DEFAULT_MANIFEST_PATH = '/tmp/vm2api-ws-cache/manifest.json'

// Directories tracked via `cargo:rerun-if-changed=<dir>` in workspace build scripts.
export const WATCHED_BUILD_DIRS = [
  { dir: 'migrations', buildScript: 'crates/control-plane/vm2-store/build.rs', ownerPackage: 'vm2-store' },
  {
    dir: 'crates/gateway/gateway-bin/assets/extensions',
    buildScript: 'crates/gateway/gateway-bin/build.rs',
    ownerPackage: 'gateway-bin',
  },
]

const KEEP_DEP_EXTENSIONS = ['.rlib', '.rmeta', '.d', '.so', '.dylib', '.a']
const LIB_TARGET_KINDS = new Set(['lib', 'rlib', 'proc-macro'])

function normalizeRel(p) {
  return String(p || '')
    .replace(/\\/g, '/')
    .replace(/^\.\//, '')
    .replace(/\/+$/, '')
}

function listDirtyPaths(root) {
  const raw = execFileSync('git', ['-C', root, 'status', '--porcelain', '-z', '--untracked-files=all'], {
    encoding: 'buffer',
    maxBuffer: 64 * 1024 * 1024,
  })
  const dirty = new Set()
  const tokens = raw.toString('utf8').split('\0')
  for (let i = 0; i < tokens.length; i++) {
    const entry = tokens[i]
    if (!entry || entry.length < 4) continue
    const xy = entry.slice(0, 2)
    const filePath = normalizeRel(entry.slice(3))
    if (filePath && filePath !== 'target' && !filePath.startsWith('target/')) dirty.add(filePath)
    // Rename/copy entries emit a second NUL-terminated path for the source.
    if ((xy[0] === 'R' || xy[0] === 'C' || xy[1] === 'R' || xy[1] === 'C') && i + 1 < tokens.length) {
      i++
      const orig = normalizeRel(tokens[i])
      if (orig) dirty.add(orig)
    }
  }
  return dirty
}

export function collectTrackedState(root = REPO_ROOT) {
  const dirty = listDirtyPaths(root)
  const raw = execFileSync('git', ['-C', root, 'ls-files', '-s', '-z'], {
    encoding: 'buffer',
    maxBuffer: 64 * 1024 * 1024,
  })
  const files = Object.create(null)
  for (const line of raw.toString('utf8').split('\0')) {
    if (!line) continue
    const tab = line.indexOf('\t')
    if (tab < 0) continue
    const meta = line.slice(0, tab).trim().split(/\s+/)
    if (meta.length < 3) continue
    const mode = meta[0]
    const sha = meta[1]
    const rel = normalizeRel(line.slice(tab + 1))
    if (!rel) continue
    files[rel] = `${mode}:${sha}`
  }

  const watchedDirs = Object.create(null)
  for (const { dir } of WATCHED_BUILD_DIRS) {
    const prefix = `${dir}/`
    const entries = Object.keys(files)
      .filter((rel) => rel.startsWith(prefix))
      .sort()
      .map((rel) => `${rel}\0${files[rel]}`)
    watchedDirs[dir] = entries
  }

  return { files, dirty, watchedDirs }
}

function safeSetMtime(fullPath, epochSec) {
  let st
  try {
    st = fs.lstatSync(fullPath)
  } catch {
    return false
  }
  if (st.isSymbolicLink()) return false
  try {
    fs.utimesSync(fullPath, epochSec, epochSec)
    return true
  } catch {
    return false
  }
}

function safeSetDirTreeMtime(absDir, epochSec) {
  let st
  try {
    st = fs.lstatSync(absDir)
  } catch {
    return
  }
  if (st.isSymbolicLink() || !st.isDirectory()) return
  for (const entry of fs.readdirSync(absDir, { withFileTypes: true })) {
    if (entry.isDirectory() && !entry.isSymbolicLink()) {
      safeSetDirTreeMtime(path.join(absDir, entry.name), epochSec)
    }
  }
  safeSetMtime(absDir, epochSec)
}

function touchAncestorsUpTo(root, relPath, stopRelDir, epochSec) {
  const normStop = stopRelDir ? normalizeRel(stopRelDir) : ''
  let cur = normalizeRel(path.posix.dirname(normalizeRel(relPath)))
  while (cur && cur !== '.' && cur !== '/') {
    safeSetMtime(path.join(root, cur), epochSec)
    if (normStop && cur === normStop) break
    const parent = normalizeRel(path.posix.dirname(cur))
    if (parent === cur) break
    cur = parent
  }
  if (normStop) {
    safeSetMtime(path.join(root, normStop), epochSec)
  }
}

/**
 * Inspect workspace packages, target names, root dirs, and inter-package deps
 * using `cargo metadata --format-version 1 --no-deps`. Fails closed (returns null)
 * on error so callers never assume unverified crates are cached.
 */
export function inspectWorkspacePackages(root = REPO_ROOT, { cargoBin = process.env.CARGO || 'cargo' } = {}) {
  const absRoot = fs.realpathSync(path.resolve(root))
  const args = ['metadata', '--format-version', '1', '--no-deps']
  if (fs.existsSync(path.join(absRoot, 'Cargo.lock'))) {
    args.push('--locked')
  }
  let parsed
  try {
    const raw = execFileSync(cargoBin, args, {
      cwd: absRoot,
      encoding: 'utf8',
      maxBuffer: 64 * 1024 * 1024,
      stdio: ['ignore', 'pipe', 'pipe'],
    })
    parsed = JSON.parse(raw)
  } catch {
    return null
  }
  if (!parsed || !Array.isArray(parsed.packages)) return null

  const memberIds = new Set(Array.isArray(parsed.workspace_members) ? parsed.workspace_members : [])
  const packages = new Map()

  for (const pkg of parsed.packages) {
    if (memberIds.size > 0 && !memberIds.has(pkg.id)) continue
    const manifestDir = path.dirname(fs.realpathSync(pkg.manifest_path))
    const relRoot = normalizeRel(path.relative(absRoot, manifestDir))
    const targets = Array.isArray(pkg.targets) ? pkg.targets : []
    const hasLib = targets.some((t) => Array.isArray(t.kind) && t.kind.some((k) => LIB_TARGET_KINDS.has(k)))
    const targetNames = new Set([pkg.name])
    for (const t of targets) {
      if (t && typeof t.name === 'string' && t.name) targetNames.add(t.name)
    }
    const deps = Array.isArray(pkg.dependencies) ? pkg.dependencies : []
    packages.set(pkg.name, {
      name: pkg.name,
      relRoot,
      hasLib,
      targetNames: [...targetNames],
      dependencies: deps.map((d) => ({
        name: d.name,
        kind: d.kind ?? null,
        optional: Boolean(d.optional),
      })),
    })
  }
  return packages
}

/**
 * Compute the exact set of workspace packages verified fresh by a Cargo command.
 * Fail-closed: optional workspace dependencies and packages without a lib target
 * (when `builtTargets === 'lib'`) are never assumed compiled.
 */
export function resolveVerifiedPackages(
  packages,
  { builtScope = '', builtRoots = [], includeRootDevDeps = false, builtTargets = 'lib', dropCrates = [] } = {},
) {
  if (!packages || packages.size === 0) return new Set()
  const dropped = new Set(dropCrates.map((s) => s.trim()).filter(Boolean))
  const verified = new Set()

  if (builtScope === 'workspace') {
    for (const name of packages.keys()) verified.add(name)
  } else if (builtScope === 'closure') {
    const roots = builtRoots.map((s) => s.trim()).filter((s) => s && packages.has(s))
    const queue = roots.map((name) => ({ name, isRoot: true }))
    while (queue.length > 0) {
      const { name, isRoot } = queue.shift()
      if (verified.has(name)) continue
      verified.add(name)
      const pkg = packages.get(name)
      if (!pkg) continue
      for (const dep of pkg.dependencies) {
        if (!packages.has(dep.name)) continue
        // Fail closed on optional workspace dependencies.
        if (dep.optional) continue
        const isAllowedKind =
          dep.kind === null || dep.kind === 'build' || (isRoot && includeRootDevDeps && dep.kind === 'dev')
        if (!isAllowedKind) continue
        if (!verified.has(dep.name)) {
          queue.push({ name: dep.name, isRoot: false })
        }
      }
    }
  } else {
    // Unknown or missing build scope: fail closed.
    return new Set()
  }

  for (const name of dropped) verified.delete(name)
  if (builtTargets === 'lib') {
    for (const name of [...verified]) {
      const pkg = packages.get(name)
      if (!pkg || !pkg.hasLib) verified.delete(name)
    }
  }
  return verified
}

function buildPrefixesForPackages(packages, packageNames) {
  const prefixes = new Set()
  for (const name of packageNames) {
    const add = (raw) => {
      const n = String(raw || '').trim()
      if (!n) return
      const under = n.replace(/-/g, '_')
      prefixes.add(n)
      prefixes.add(under)
      prefixes.add(`lib${under}`)
    }
    add(name)
    const pkg = packages?.get(name)
    if (pkg) {
      for (const tName of pkg.targetNames) add(tName)
    }
  }
  return prefixes
}

export function listWorkspaceCratePrefixes(root, onlyPackages = null) {
  const prefixes = new Set()
  const filter = onlyPackages ? new Set(onlyPackages) : null
  const addName = (name) => {
    prefixes.add(name)
    prefixes.add(name.replace(/-/g, '_'))
  }
  if (filter) {
    for (const name of filter) addName(name)
    return prefixes
  }
  const cratesDir = path.join(root, 'crates')
  if (!fs.existsSync(cratesDir)) return prefixes
  const walk = (dir, depth) => {
    if (depth > 3) return
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      if (!entry.isDirectory() || entry.name === 'target') continue
      const full = path.join(dir, entry.name)
      const manifest = path.join(full, 'Cargo.toml')
      if (fs.existsSync(manifest)) {
        const text = fs.readFileSync(manifest, 'utf8')
        const pkgMatch = /^\s*name\s*=\s*"([^"]+)"/m.exec(text)
        if (pkgMatch) addName(pkgMatch[1])
      }
      walk(full, depth + 1)
    }
  }
  walk(cratesDir, 0)
  return prefixes
}

function matchesArtifactPrefix(entryName, prefixSet) {
  for (const p of prefixSet) {
    if (entryName === p || entryName.startsWith(`${p}-`) || entryName.startsWith(`${p}.`)) return true
  }
  return false
}

function isLibOrBuildScriptFingerprintDir(fpEntryDir) {
  let entries
  try {
    entries = fs.readdirSync(fpEntryDir)
  } catch {
    return false
  }
  return entries.some(
    (name) => name.startsWith('lib-') || name.startsWith('build-script-') || name.startsWith('run-build-script-'),
  )
}

function rmEntryRecursive(fullPath) {
  let removedFiles = 0
  let removedBytes = 0
  const walkRm = (target) => {
    let st
    try {
      st = fs.lstatSync(target)
    } catch {
      return
    }
    if (st.isDirectory() && !st.isSymbolicLink()) {
      for (const child of fs.readdirSync(target)) {
        walkRm(path.join(target, child))
      }
      try {
        fs.rmdirSync(target)
      } catch {
        fs.rmSync(target, { recursive: true, force: true })
      }
      return
    }
    removedFiles++
    removedBytes += st.size || 0
    try {
      fs.unlinkSync(target)
    } catch {}
  }
  walkRm(fullPath)
  return { removedFiles, removedBytes }
}

function purgePackageFingerprints(targetProfileDir, packageNames) {
  if (!targetProfileDir || packageNames.length === 0) return 0
  const prefixes = buildPrefixesForPackages(null, packageNames)
  let removedDirs = 0
  for (const sub of ['.fingerprint', 'build']) {
    const subDir = path.join(targetProfileDir, sub)
    if (!fs.existsSync(subDir)) continue
    for (const entry of fs.readdirSync(subDir, { withFileTypes: true })) {
      if (matchesArtifactPrefix(entry.name, prefixes)) {
        rmEntryRecursive(path.join(subDir, entry.name))
        removedDirs++
      }
    }
  }
  return removedDirs
}

export function normalizeTargetFingerprints(
  targetProfileDir,
  { root = REPO_ROOT, epochSec = FINGERPRINT_EPOCH, onlyPackages = null } = {},
) {
  const wsPrefixes = listWorkspaceCratePrefixes(root, onlyPackages)
  if (wsPrefixes.size === 0) return 0
  let updated = 0
  const walk = (absDir) => {
    let entries
    try {
      entries = fs.readdirSync(absDir, { withFileTypes: true })
    } catch {
      return
    }
    for (const entry of entries) {
      if (entry.isSymbolicLink()) continue
      const full = path.join(absDir, entry.name)
      if (entry.isDirectory()) {
        walk(full)
      } else if (entry.isFile()) {
        if (safeSetMtime(full, epochSec)) updated++
      }
    }
  }
  // Only normalize verified workspace crates' `.fingerprint/` and `build/` entries.
  // External registry crates live under `~/.cargo/registry/src/` with 2024+ tarball
  // mtimes; lowering their fingerprints to 2020 would falsely mark every external
  // `build.rs` crate (ring, zstd-sys, generic-array, num-traits, ...) dirty on every run.
  for (const sub of ['.fingerprint', 'build']) {
    const subDir = path.join(targetProfileDir, sub)
    if (!fs.existsSync(subDir)) continue
    for (const entry of fs.readdirSync(subDir, { withFileTypes: true })) {
      if (entry.isDirectory() && !entry.isSymbolicLink() && matchesArtifactPrefix(entry.name, wsPrefixes)) {
        walk(path.join(subDir, entry.name))
      }
    }
  }
  return updated
}

function findOwningPackage(relPath, packageRoots) {
  const norm = normalizeRel(relPath)
  let bestPkg = null
  let bestLen = -1
  for (const [pkgName, pkgRoot] of Object.entries(packageRoots || {})) {
    const normRoot = normalizeRel(pkgRoot)
    if (!normRoot) continue
    if (norm === normRoot || norm.startsWith(`${normRoot}/`)) {
      if (normRoot.length > bestLen) {
        bestPkg = pkgName
        bestLen = normRoot.length
      }
    }
  }
  return bestPkg
}

export function restoreMtimes({
  root = REPO_ROOT,
  manifestPath = DEFAULT_MANIFEST_PATH,
  targetProfileDir = 'target/debug',
  nowSec = Math.floor(Date.now() / 1000),
} = {}) {
  let manifest = null
  try {
    manifest = JSON.parse(fs.readFileSync(manifestPath, 'utf8'))
  } catch {
    return { active: false, reason: 'manifest-missing', unchanged: 0, changed: 0, deleted: 0, watchedUnchanged: 0 }
  }
  if (
    !manifest ||
    manifest.version !== CACHE_VERSION ||
    manifest.workspaceRoot !== path.resolve(root) ||
    !manifest.files ||
    typeof manifest.files !== 'object' ||
    typeof manifest.stampSec !== 'number' ||
    !Array.isArray(manifest.verifiedPackages)
  ) {
    return { active: false, reason: 'manifest-mismatch', unchanged: 0, changed: 0, deleted: 0, watchedUnchanged: 0 }
  }

  const absTarget = targetProfileDir
    ? path.isAbsolute(targetProfileDir)
      ? targetProfileDir
      : path.join(root, targetProfileDir)
    : ''
  const fingerprintsNormalized = absTarget
    ? normalizeTargetFingerprints(absTarget, {
        root,
        epochSec: FINGERPRINT_EPOCH,
        onlyPackages: manifest.verifiedPackages,
      })
    : 0

  const { files, dirty, watchedDirs } = collectTrackedState(root)
  const packageRoots = manifest.packageRoots && typeof manifest.packageRoots === 'object' ? manifest.packageRoots : {}
  // Strictly newer than FINGERPRINT_EPOCH (immune to cross-runner clock skew) yet strictly
  // older than `nowSec` so a second Cargo command in the same job (e.g. `cargo test --doc`)
  // sees `dirtySec < invoked.timestamp` and never recompiles modified crates twice.
  const dirtySec = Math.max(FINGERPRINT_EPOCH + 10, Math.floor(nowSec) - 2)

  let unchanged = 0
  let changed = 0
  let deleted = 0
  const invalidatedPackages = new Set()

  for (const [rel, sig] of Object.entries(files)) {
    const full = path.join(root, rel)
    if (!dirty.has(rel) && manifest.files[rel] === sig) {
      if (safeSetMtime(full, FIXED_EPOCH)) unchanged++
    } else {
      if (safeSetMtime(full, dirtySec)) changed++
      // If a file was newly added inside a verified package, touch ancestor dirs
      // and build.rs so directory-scanning build scripts detect the addition.
      if (!(rel in manifest.files)) {
        const owner = findOwningPackage(rel, packageRoots)
        if (owner) {
          const pkgRoot = packageRoots[owner]
          touchAncestorsUpTo(root, rel, pkgRoot, dirtySec)
          safeSetMtime(path.join(root, pkgRoot, 'build.rs'), dirtySec)
        }
      }
    }
  }

  for (const rel of dirty) {
    if (!(rel in files)) {
      if (safeSetMtime(path.join(root, rel), dirtySec)) changed++
      const owner = findOwningPackage(rel, packageRoots)
      if (owner) {
        const pkgRoot = packageRoots[owner]
        touchAncestorsUpTo(root, rel, pkgRoot, dirtySec)
        safeSetMtime(path.join(root, pkgRoot, 'build.rs'), dirtySec)
      }
    }
  }

  // Detect files that existed in the stamped manifest but were deleted in this checkout.
  // Touch ancestor dirs + owning package Cargo.toml/build.rs and purge the owning
  // package's cached fingerprints so Cargo is guaranteed to recompile it.
  for (const prevRel of Object.keys(manifest.files)) {
    if (!(prevRel in files)) {
      deleted++
      const owner = findOwningPackage(prevRel, packageRoots)
      const pkgRoot = owner ? packageRoots[owner] : ''
      touchAncestorsUpTo(root, prevRel, pkgRoot, dirtySec)
      if (owner && pkgRoot) {
        safeSetMtime(path.join(root, pkgRoot, 'Cargo.toml'), dirtySec)
        safeSetMtime(path.join(root, pkgRoot, 'build.rs'), dirtySec)
        invalidatedPackages.add(owner)
      }
    }
  }

  if (invalidatedPackages.size > 0 && absTarget) {
    purgePackageFingerprints(absTarget, [...invalidatedPackages])
  }

  let watchedUnchanged = 0
  for (const { dir, buildScript } of WATCHED_BUILD_DIRS) {
    const prev = Array.isArray(manifest.watchedDirs?.[dir]) ? manifest.watchedDirs[dir] : null
    const cur = watchedDirs[dir] || []
    const dirDirty = [...dirty].some((d) => d === dir || d.startsWith(`${dir}/`))
    const same = !dirDirty && prev !== null && prev.length === cur.length && prev.every((v, idx) => v === cur[idx])
    if (same) {
      safeSetDirTreeMtime(path.join(root, dir), FIXED_EPOCH)
      watchedUnchanged++
    } else {
      safeSetDirTreeMtime(path.join(root, dir), dirtySec)
      safeSetMtime(path.join(root, buildScript), dirtySec)
    }
  }

  return {
    active: true,
    reason: 'restored',
    unchanged,
    changed,
    deleted,
    invalidatedPackages: [...invalidatedPackages].sort(),
    watchedUnchanged,
    watchedTotal: WATCHED_BUILD_DIRS.length,
    fingerprintsNormalized,
    dirtySec,
  }
}

export function pruneTargetDir(
  targetProfileDir,
  { root = REPO_ROOT, dropCrates = [], packages = null, verifiedPackages = null, builtTargets = 'lib' } = {},
) {
  let removedFiles = 0
  let removedBytes = 0
  if (!fs.existsSync(targetProfileDir)) return { removedFiles, removedBytes, removedNonLibFingerprints: 0 }

  const rmEntry = (fullPath) => {
    const res = rmEntryRecursive(fullPath)
    removedFiles += res.removedFiles
    removedBytes += res.removedBytes
  }

  // 1. Remove incremental dir and top-level linked binaries/files (e.g. kin-gateway, *.d).
  for (const entry of fs.readdirSync(targetProfileDir, { withFileTypes: true })) {
    const full = path.join(targetProfileDir, entry.name)
    if (entry.name === 'incremental' || entry.isFile()) {
      rmEntry(full)
    }
  }

  // Determine the full set of unverified workspace packages to purge completely.
  const unverifiedNames = new Set(dropCrates.map((s) => s.trim()).filter(Boolean))
  if (packages && verifiedPackages) {
    for (const pkgName of packages.keys()) {
      if (!verifiedPackages.has(pkgName)) unverifiedNames.add(pkgName)
    }
  }
  const droppedPrefixes = buildPrefixesForPackages(packages, unverifiedNames)

  // 2. When stamping a `--lib` build, purge any non-library `.fingerprint/` entries
  //    (test-lib, test-bin, test-integration-test, bin, bench, example) belonging to
  //    workspace crates and record their 16-hex hashes to remove matching `deps/` files.
  let removedNonLibFingerprints = 0
  const staleHashes = new Set()
  const fpRoot = path.join(targetProfileDir, '.fingerprint')
  const allWsPrefixes = packages
    ? buildPrefixesForPackages(packages, packages.keys())
    : listWorkspaceCratePrefixes(root)
  if (builtTargets === 'lib' && fs.existsSync(fpRoot)) {
    for (const entry of fs.readdirSync(fpRoot, { withFileTypes: true })) {
      if (!entry.isDirectory() || entry.isSymbolicLink()) continue
      if (!matchesArtifactPrefix(entry.name, allWsPrefixes)) continue
      if (matchesArtifactPrefix(entry.name, droppedPrefixes)) continue
      const full = path.join(fpRoot, entry.name)
      if (!isLibOrBuildScriptFingerprintDir(full)) {
        const hashMatch = /-([0-9a-f]{16})$/.exec(entry.name)
        if (hashMatch) staleHashes.add(hashMatch[1])
        rmEntry(full)
        removedNonLibFingerprints++
      }
    }
  }

  // 3. Clean `deps/`: remove linked executables, unverified workspace crates, and
  //    artifacts matching purged non-lib fingerprint hashes.
  const depsDir = path.join(targetProfileDir, 'deps')
  if (fs.existsSync(depsDir)) {
    for (const entry of fs.readdirSync(depsDir, { withFileTypes: true })) {
      const full = path.join(depsDir, entry.name)
      if (!entry.isFile()) continue
      if (droppedPrefixes.size > 0 && matchesArtifactPrefix(entry.name, droppedPrefixes)) {
        rmEntry(full)
        continue
      }
      if (staleHashes.size > 0) {
        let hitStaleHash = false
        for (const h of staleHashes) {
          if (entry.name.includes(`-${h}`)) {
            hitStaleHash = true
            break
          }
        }
        if (hitStaleHash) {
          rmEntry(full)
          continue
        }
      }
      const st = fs.lstatSync(full)
      const isKeepExt = KEEP_DEP_EXTENSIONS.some((ext) => entry.name.endsWith(ext))
      if (!isKeepExt && (st.mode & 0o111) !== 0) {
        rmEntry(full)
      }
    }
  }

  // 4. Clean `.fingerprint/` and `build/` for all unverified/dropped crates.
  if (droppedPrefixes.size > 0) {
    for (const sub of ['.fingerprint', 'build']) {
      const subDir = path.join(targetProfileDir, sub)
      if (!fs.existsSync(subDir)) continue
      for (const entry of fs.readdirSync(subDir, { withFileTypes: true })) {
        if (matchesArtifactPrefix(entry.name, droppedPrefixes)) {
          rmEntry(path.join(subDir, entry.name))
        }
      }
    }
  }

  return { removedFiles, removedBytes, removedNonLibFingerprints }
}

export function stampCache({
  root = REPO_ROOT,
  manifestPath = DEFAULT_MANIFEST_PATH,
  pruneTarget = '',
  dropCrates = [],
  builtScope = '',
  builtRoots = [],
  includeRootDevDeps = false,
  builtTargets = 'lib',
  cargoBin = process.env.CARGO || 'cargo',
  nowSec = Math.ceil(Date.now() / 1000),
} = {}) {
  const packages = inspectWorkspacePackages(root, { cargoBin })
  const verifiedPackages = resolveVerifiedPackages(packages, {
    builtScope,
    builtRoots,
    includeRootDevDeps,
    builtTargets,
    dropCrates,
  })

  const unverifiedRoots = []
  const packageRoots = Object.create(null)
  if (packages) {
    for (const [name, pkg] of packages.entries()) {
      if (verifiedPackages.has(name)) {
        if (pkg.relRoot) packageRoots[name] = pkg.relRoot
      } else if (pkg.relRoot) {
        unverifiedRoots.push(pkg.relRoot)
      }
    }
  }

  const isInUnverifiedRoot = (relPath) => {
    const norm = normalizeRel(relPath)
    for (const uRoot of unverifiedRoots) {
      if (norm === uRoot || norm.startsWith(`${uRoot}/`)) return true
    }
    return false
  }

  const { files, dirty, watchedDirs } = collectTrackedState(root)
  // Exclude dirty files and ALL files belonging to unverified workspace packages
  // (or all workspace files if metadata inspection failed closed).
  const cleanFiles = Object.create(null)
  let unverifiedFilesExcluded = 0
  if (verifiedPackages.size > 0) {
    for (const [rel, sig] of Object.entries(files)) {
      if (dirty.has(rel)) continue
      if (isInUnverifiedRoot(rel)) {
        unverifiedFilesExcluded++
        continue
      }
      cleanFiles[rel] = sig
    }
  }

  // Only keep watchedDirs entries whose owning package is verified fresh.
  const keptWatchedDirs = Object.create(null)
  for (const { dir, ownerPackage } of WATCHED_BUILD_DIRS) {
    if (!ownerPackage || verifiedPackages.has(ownerPackage)) {
      keptWatchedDirs[dir] = watchedDirs[dir]
    }
  }

  const verifiedList = [...verifiedPackages].sort()
  const manifest = {
    version: CACHE_VERSION,
    workspaceRoot: path.resolve(root),
    stampSec: nowSec,
    builtTargets,
    verifiedPackages: verifiedList,
    packageRoots,
    files: cleanFiles,
    watchedDirs: keptWatchedDirs,
  }
  fs.mkdirSync(path.dirname(manifestPath), { recursive: true })
  fs.writeFileSync(manifestPath, `${JSON.stringify(manifest)}\n`, 'utf8')

  let pruned = { removedFiles: 0, removedBytes: 0, removedNonLibFingerprints: 0 }
  let fingerprintsNormalized = 0
  if (pruneTarget) {
    const absTarget = path.isAbsolute(pruneTarget) ? pruneTarget : path.join(root, pruneTarget)
    pruned = pruneTargetDir(absTarget, {
      root,
      dropCrates,
      packages,
      verifiedPackages,
      builtTargets,
    })
    fingerprintsNormalized = normalizeTargetFingerprints(absTarget, {
      root,
      epochSec: FINGERPRINT_EPOCH,
      onlyPackages: verifiedList,
    })
  }

  return {
    fileCount: Object.keys(cleanFiles).length,
    dirtyExcluded: dirty.size,
    unverifiedFilesExcluded,
    verifiedPackageCount: verifiedList.length,
    unverifiedPackageCount: packages ? packages.size - verifiedList.length : 0,
    stampSec: nowSec,
    fingerprintsNormalized,
    pruned,
  }
}

function parseFlag(args, flag, fallback = '') {
  const idx = args.indexOf(flag)
  return idx >= 0 && idx + 1 < args.length ? args[idx + 1] : fallback
}

function main() {
  const args = process.argv.slice(2)
  const cmd = args[0]
  const manifestPath = parseFlag(args, '--manifest', DEFAULT_MANIFEST_PATH)

  if (cmd === 'restore') {
    const targetProfileDir = parseFlag(args, '--target-profile', 'target/debug')
    const res = restoreMtimes({ root: REPO_ROOT, manifestPath, targetProfileDir })
    if (!res.active) {
      console.log(`[rust-ws-cache] restore skipped (${res.reason}); all workspace files keep checkout mtimes`)
    } else {
      console.log(
        `[rust-ws-cache] restored mtimes: ${res.unchanged} unchanged (cached), ${res.changed} changed (dirty), ${res.deleted} deleted, watchedDirs=${res.watchedUnchanged}/${res.watchedTotal} unchanged, normalized=${res.fingerprintsNormalized}`,
      )
    }
    return
  }

  if (cmd === 'stamp') {
    const pruneTarget = parseFlag(args, '--prune-target', '')
    const dropRaw = parseFlag(args, '--drop-crates', '')
    const dropCrates = dropRaw
      ? dropRaw
          .split(',')
          .map((s) => s.trim())
          .filter(Boolean)
      : []
    const builtWorkspace = args.includes('--built-workspace')
    const closureRaw = parseFlag(args, '--built-closure', '')
    const builtRoots = closureRaw
      ? closureRaw
          .split(',')
          .map((s) => s.trim())
          .filter(Boolean)
      : []
    const builtScope = builtWorkspace ? 'workspace' : builtRoots.length > 0 ? 'closure' : ''
    const includeRootDevDeps = args.includes('--include-root-dev-deps')
    const builtTargets = parseFlag(args, '--built-targets', 'lib')

    const res = stampCache({
      root: REPO_ROOT,
      manifestPath,
      pruneTarget,
      dropCrates,
      builtScope,
      builtRoots,
      includeRootDevDeps,
      builtTargets,
    })
    const mb = (res.pruned.removedBytes / (1024 * 1024)).toFixed(1)
    console.log(
      `[rust-ws-cache] stamped ${res.fileCount} clean files across ${res.verifiedPackageCount} verified packages (excluded ${res.dirtyExcluded} dirty, ${res.unverifiedFilesExcluded} files in ${res.unverifiedPackageCount} unverified packages, stampSec=${res.stampSec}); pruned ${res.pruned.removedFiles} files (${mb} MiB, nonLibFp=${res.pruned.removedNonLibFingerprints})`,
    )
    return
  }

  console.error(
    'Usage: node tools/ci/rust-workspace-cache.mjs <restore|stamp> [--manifest PATH] [--prune-target DIR] [--built-workspace | --built-closure a,b] [--include-root-dev-deps] [--built-targets lib|all] [--drop-crates a,b]',
  )
  process.exit(2)
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main()
}
