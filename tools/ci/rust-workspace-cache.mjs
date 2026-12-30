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
 * Protocol:
 *   1. After a cache-writing build, `stamp` records the exact git blob SHA-1 + mode
 *      of every clean tracked file, the watched `build.rs` directory trees, and
 *      `stampSec` into `/tmp/vm2api-ws-cache/manifest.json` (cached atomically with
 *      `target/`), normalizes cached `.fingerprint/` and `build/` mtimes to
 *      `FINGERPRINT_EPOCH` (2020-01-02Z), and prunes linked executables + dropped
 *      leaf crates.
 *   2. Before compiling on any job, `restore` compares the current checkout's
 *      `git ls-files -s` against the restored manifest and normalizes cached
 *      `.fingerprint/` + `build/` mtimes to `FINGERPRINT_EPOCH`:
 *      - Byte-identical clean tracked files -> mtime = FIXED_EPOCH (2020-01-01Z,
 *        strictly older than `FINGERPRINT_EPOCH`).
 *      - Changed, added, or dirty files -> mtime = max(FINGERPRINT_EPOCH + 10,
 *        nowSec - 2) (strictly newer than `FINGERPRINT_EPOCH` regardless of clock
 *        skew, yet strictly older than `now` so a second Cargo invocation in the
 *        same job, such as `cargo test --doc`, never recompiles modified crates).
 *      - Watched `build.rs` directories -> if any entry changed/added/removed, both
 *        the directory tree and its `build.rs` are marked dirty.
 *      - Missing, corrupt, or wrong-workspace manifest -> fail-safe no-op (all
 *        files keep fresh checkout mtimes so Cargo performs a full workspace build).
 */
import { execFileSync } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..')

export const CACHE_VERSION = 3
export const FIXED_EPOCH = 1577836800 // 2020-01-01T00:00:00Z
export const FINGERPRINT_EPOCH = 1577923200 // 2020-01-02T00:00:00Z
export const DEFAULT_MANIFEST_PATH = '/tmp/vm2api-ws-cache/manifest.json'

// Directories tracked via `cargo:rerun-if-changed=<dir>` in workspace build scripts.
export const WATCHED_BUILD_DIRS = [
  { dir: 'migrations', buildScript: 'crates/control-plane/vm2-store/build.rs' },
  {
    dir: 'crates/gateway/gateway-bin/assets/extensions',
    buildScript: 'crates/gateway/gateway-bin/build.rs',
  },
]

const KEEP_DEP_EXTENSIONS = ['.rlib', '.rmeta', '.d', '.so', '.dylib', '.a']

function normalizeRel(p) {
  return String(p || '')
    .replace(/\\/g, '/')
    .replace(/^\.\//, '')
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

export function listWorkspaceCratePrefixes(root) {
  const prefixes = new Set()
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
        if (pkgMatch) {
          const name = pkgMatch[1]
          prefixes.add(name)
          prefixes.add(name.replace(/-/g, '_'))
        }
      }
      walk(full, depth + 1)
    }
  }
  walk(cratesDir, 0)
  return prefixes
}

export function normalizeTargetFingerprints(targetProfileDir, { root = REPO_ROOT, epochSec = FINGERPRINT_EPOCH } = {}) {
  const wsPrefixes = listWorkspaceCratePrefixes(root)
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
  // Only normalize workspace crates' `.fingerprint/` and `build/` entries. External
  // registry crates live under `~/.cargo/registry/src/` with 2024+ tarball mtimes;
  // lowering their fingerprints to 2020 would falsely mark every external `build.rs`
  // crate (ring, zstd-sys, generic-array, num-traits, ...) dirty on every run.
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
    return { active: false, reason: 'manifest-missing', unchanged: 0, changed: 0, watchedUnchanged: 0 }
  }
  if (
    !manifest ||
    manifest.version !== CACHE_VERSION ||
    manifest.workspaceRoot !== path.resolve(root) ||
    !manifest.files ||
    typeof manifest.files !== 'object' ||
    typeof manifest.stampSec !== 'number'
  ) {
    return { active: false, reason: 'manifest-mismatch', unchanged: 0, changed: 0, watchedUnchanged: 0 }
  }

  const absTarget = targetProfileDir
    ? path.isAbsolute(targetProfileDir)
      ? targetProfileDir
      : path.join(root, targetProfileDir)
    : ''
  const fingerprintsNormalized = absTarget
    ? normalizeTargetFingerprints(absTarget, { root, epochSec: FINGERPRINT_EPOCH })
    : 0

  const { files, dirty, watchedDirs } = collectTrackedState(root)
  // Strictly newer than FINGERPRINT_EPOCH (immune to cross-runner clock skew) yet strictly
  // older than `nowSec` so a second Cargo command in the same job (e.g. `cargo test --doc`)
  // sees `dirtySec < invoked.timestamp` and never recompiles modified crates twice.
  const dirtySec = Math.max(FINGERPRINT_EPOCH + 10, Math.floor(nowSec) - 2)

  let unchanged = 0
  let changed = 0

  for (const [rel, sig] of Object.entries(files)) {
    const full = path.join(root, rel)
    if (!dirty.has(rel) && manifest.files[rel] === sig) {
      if (safeSetMtime(full, FIXED_EPOCH)) unchanged++
    } else {
      if (safeSetMtime(full, dirtySec)) changed++
    }
  }

  for (const rel of dirty) {
    if (!(rel in files)) {
      if (safeSetMtime(path.join(root, rel), dirtySec)) changed++
    }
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
    watchedUnchanged,
    watchedTotal: WATCHED_BUILD_DIRS.length,
    fingerprintsNormalized,
    dirtySec,
  }
}

function listDroppedTargetPrefixes(root, dropCrates) {
  const prefixes = new Set()
  for (const raw of dropCrates) {
    const name = raw.trim()
    if (!name) continue
    const under = name.replace(/-/g, '_')
    prefixes.add(name)
    prefixes.add(under)
    prefixes.add(`lib${under}`)
  }
  // Also include bin and integration-test target names belonging to dropped crates.
  const cratesDir = path.join(root, 'crates')
  if (fs.existsSync(cratesDir) && dropCrates.length > 0) {
    const dropped = new Set(dropCrates.map((c) => c.trim()).filter(Boolean))
    const walk = (dir, depth) => {
      if (depth > 3) return
      for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
        if (!entry.isDirectory() || entry.name === 'target') continue
        const full = path.join(dir, entry.name)
        const manifest = path.join(full, 'Cargo.toml')
        if (fs.existsSync(manifest)) {
          const text = fs.readFileSync(manifest, 'utf8')
          const pkgMatch = /^\s*name\s*=\s*"([^"]+)"/m.exec(text)
          if (pkgMatch && dropped.has(pkgMatch[1])) {
            for (const binMatch of text.matchAll(/\[\[bin\]\][\s\S]*?^\s*name\s*=\s*"([^"]+)"/gm)) {
              const b = binMatch[1]
              prefixes.add(b)
              prefixes.add(b.replace(/-/g, '_'))
            }
            const testsDir = path.join(full, 'tests')
            if (fs.existsSync(testsDir)) {
              for (const te of fs.readdirSync(testsDir, { withFileTypes: true })) {
                if (te.isFile() && te.name.endsWith('.rs')) {
                  const stem = te.name.slice(0, -3).replace(/-/g, '_')
                  prefixes.add(stem)
                }
              }
            }
          }
        }
        walk(full, depth + 1)
      }
    }
    walk(cratesDir, 0)
  }
  return prefixes
}

function matchesArtifactPrefix(entryName, prefixSet) {
  for (const p of prefixSet) {
    if (entryName === p || entryName.startsWith(`${p}-`) || entryName.startsWith(`${p}.`)) return true
  }
  return false
}

export function pruneTargetDir(targetProfileDir, { root = REPO_ROOT, dropCrates = [] } = {}) {
  let removedFiles = 0
  let removedBytes = 0
  if (!fs.existsSync(targetProfileDir)) return { removedFiles, removedBytes }

  const rmEntry = (fullPath) => {
    let st
    try {
      st = fs.lstatSync(fullPath)
    } catch {
      return
    }
    if (st.isDirectory() && !st.isSymbolicLink()) {
      for (const child of fs.readdirSync(fullPath)) {
        rmEntry(path.join(fullPath, child))
      }
      try {
        fs.rmdirSync(fullPath)
      } catch {
        fs.rmSync(fullPath, { recursive: true, force: true })
      }
      return
    }
    removedFiles++
    removedBytes += st.size || 0
    try {
      fs.unlinkSync(fullPath)
    } catch {}
  }

  // 1. Remove incremental dir and top-level linked binaries/files (e.g. kin-gateway, *.d).
  for (const entry of fs.readdirSync(targetProfileDir, { withFileTypes: true })) {
    const full = path.join(targetProfileDir, entry.name)
    if (entry.name === 'incremental') {
      rmEntry(full)
    } else if (entry.isFile()) {
      rmEntry(full)
    }
  }

  const droppedPrefixes = listDroppedTargetPrefixes(root, dropCrates)

  // 2. Clean `deps/`: remove linked executables and explicitly dropped leaf crates.
  //    Cargo reuses the exact same metadata hash when `.rs` files change under a
  //    constant lockfile/feature set, so keeping all remaining `.rlib`/`.rmeta`/`.d`
  //    files preserves both lib and build-script / test-target entries cleanly.
  const depsDir = path.join(targetProfileDir, 'deps')
  if (fs.existsSync(depsDir)) {
    for (const entry of fs.readdirSync(depsDir, { withFileTypes: true })) {
      const full = path.join(depsDir, entry.name)
      if (!entry.isFile()) continue
      if (droppedPrefixes.size > 0 && matchesArtifactPrefix(entry.name, droppedPrefixes)) {
        rmEntry(full)
        continue
      }
      const st = fs.lstatSync(full)
      const isKeepExt = KEEP_DEP_EXTENSIONS.some((ext) => entry.name.endsWith(ext))
      if (!isKeepExt && (st.mode & 0o111) !== 0) {
        rmEntry(full)
      }
    }
  }

  // 3. Clean `.fingerprint/` and `build/` for dropped crates only.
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

  return { removedFiles, removedBytes }
}

export function stampCache({
  root = REPO_ROOT,
  manifestPath = DEFAULT_MANIFEST_PATH,
  pruneTarget = '',
  dropCrates = [],
  nowSec = Math.ceil(Date.now() / 1000),
} = {}) {
  const { files, dirty, watchedDirs } = collectTrackedState(root)
  // Exclude dirty files from the stamped manifest so they can never be falsely treated as cached.
  const cleanFiles = Object.create(null)
  for (const [rel, sig] of Object.entries(files)) {
    if (!dirty.has(rel)) cleanFiles[rel] = sig
  }

  const manifest = {
    version: CACHE_VERSION,
    workspaceRoot: path.resolve(root),
    stampSec: nowSec,
    files: cleanFiles,
    watchedDirs,
  }
  fs.mkdirSync(path.dirname(manifestPath), { recursive: true })
  fs.writeFileSync(manifestPath, `${JSON.stringify(manifest)}\n`, 'utf8')

  let pruned = { removedFiles: 0, removedBytes: 0 }
  let fingerprintsNormalized = 0
  if (pruneTarget) {
    const absTarget = path.isAbsolute(pruneTarget) ? pruneTarget : path.join(root, pruneTarget)
    pruned = pruneTargetDir(absTarget, { root, dropCrates })
    fingerprintsNormalized = normalizeTargetFingerprints(absTarget, { root, epochSec: FINGERPRINT_EPOCH })
  }

  return {
    fileCount: Object.keys(cleanFiles).length,
    dirtyExcluded: dirty.size,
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
        `[rust-ws-cache] restored mtimes: ${res.unchanged} unchanged (cached), ${res.changed} changed (dirty), watchedDirs=${res.watchedUnchanged}/${res.watchedTotal} unchanged, normalized=${res.fingerprintsNormalized}`,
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
    const res = stampCache({ root: REPO_ROOT, manifestPath, pruneTarget, dropCrates })
    const mb = (res.pruned.removedBytes / (1024 * 1024)).toFixed(1)
    console.log(
      `[rust-ws-cache] stamped ${res.fileCount} clean files (excluded ${res.dirtyExcluded} dirty, stampSec=${res.stampSec}); pruned ${res.pruned.removedFiles} files (${mb} MiB)`,
    )
    return
  }

  console.error(
    'Usage: node tools/ci/rust-workspace-cache.mjs <restore|stamp> [--manifest PATH] [--prune-target DIR] [--drop-crates a,b]',
  )
  process.exit(2)
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main()
}
