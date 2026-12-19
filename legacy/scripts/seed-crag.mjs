#!/usr/bin/env node
import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { pathToFileURL } from 'node:url'
import { cragArchive } from '../node/src/lib/admin/artifact-grant.mjs'
import { CRAG_PINNED_RELEASES } from '../node/src/lib/admin/kernel-catalog.mjs'
import { compareSemver, normalizeVersion } from '../node/src/lib/admin/release.mjs'
import { resolveHostSharedStoreDir } from '../node/src/lib/vm/custom-os-runtime.mjs'
import { resolveManifestClaudePath } from '../node/src/lib/vm/slot-engine.mjs'
import {
  cragV2Arch,
  sharedStoreCragWouldChange,
  stageCragV2Tree,
  syncSharedStoreCrag,
  verifyCragV2Tree,
} from '../node/src/lib/vm/wrap-cli-runtime.mjs'

const MAX_CACHED_RELEASES = 6

function packageRelRe(arch) {
  return new RegExp(`^packages/${arch}-[a-f0-9-]{36}$`)
}

function makeReadonly(dir) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const file = path.join(dir, entry.name)
    if (entry.isDirectory()) makeReadonly(file)
    else fs.chmodSync(file, fs.statSync(file).mode & 0o111 ? 0o555 : 0o444)
  }
  fs.chmodSync(dir, 0o555)
}

function removeStaged(dir) {
  if (!dir || !fs.existsSync(dir)) return
  try {
    fs.chmodSync(dir, 0o755)
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      if (entry.isDirectory()) removeStaged(path.join(dir, entry.name))
    }
  } catch {}
  fs.rmSync(dir, { recursive: true, force: true })
}

function readJsonFile(file, maxBytes = 64 * 1024) {
  try {
    const st = fs.lstatSync(file)
    if (st.isSymbolicLink() || !st.isFile() || st.size > maxBytes) return null
    return JSON.parse(fs.readFileSync(file, 'utf8'))
  } catch {
    return null
  }
}

function readPointer(base, arch) {
  const file = path.join(base, `current-${arch}.json`)
  if (!fs.existsSync(file)) return { exists: false, valid: false, value: null }
  const value = readJsonFile(file, 4096)
  const valid = Boolean(
    value && packageRelRe(arch).test(value.package) && fs.existsSync(path.join(base, value.package)),
  )
  return { exists: true, valid, value: valid ? value : null }
}

function inferImageRelease(root, imageRoot, imagePkg, arch, manifest) {
  const version = normalizeVersion(manifest?.software_version) || ''
  let payloadTag = ''
  try {
    const manifestSha = crypto
      .createHash('sha256')
      .update(fs.readFileSync(path.join(imagePkg, 'manifest.json')))
      .digest('hex')
    const pinned = CRAG_PINNED_RELEASES.find((entry) => entry.manifestSha256 === manifestSha)
    if (pinned?.tag) payloadTag = pinned.tag
    if (!payloadTag) {
      for (const candidate of [
        path.join(root, 'deploy/payload.json'),
        path.resolve(imageRoot, '../deploy/payload.json'),
      ]) {
        const doc = readJsonFile(candidate, 512 * 1024)
        const manifestEntry = Array.isArray(doc?.files)
          ? doc.files.find((item) => item?.path === `share/crag/kernels/v2/${arch}/manifest.json`)
          : null
        if (manifestEntry?.sha256 === manifestSha && typeof doc?.crag_release === 'string' && doc.crag_release) {
          payloadTag = doc.crag_release
          break
        }
      }
    }
  } catch {}
  return {
    ...(version ? { tag: `v${version}`, version } : {}),
    asset: cragArchive(arch),
    ...(payloadTag ? { payload_tag: payloadTag } : {}),
    source: 'image',
  }
}

function updateReleaseIndex(base, arch, current, added) {
  const indexFile = path.join(base, `releases-${arch}.json`)
  const existing = readJsonFile(indexFile, 64 * 1024)
  const rows = Array.isArray(existing?.releases) ? existing.releases : []
  const keyOf = (row) => row?.release?.payload_tag || row?.release?.tag || row?.package || ''
  const addedKey = keyOf(added)
  const validRe = packageRelRe(arch)
  const filtered = rows.filter(
    (row) =>
      validRe.test(row?.package) &&
      row.package !== added.package &&
      (!addedKey || keyOf(row) !== addedKey) &&
      fs.existsSync(path.join(base, row.package)),
  )
  const keep = [added, ...filtered]
  while (keep.length > MAX_CACHED_RELEASES) {
    const victim = keep.findLastIndex((row) => row.package !== current)
    if (victim < 0) break
    keep.splice(victim, 1)
  }
  const tmp = `${indexFile}.${crypto.randomUUID()}.tmp`
  try {
    fs.writeFileSync(tmp, JSON.stringify({ releases: keep }), { flag: 'wx', mode: 0o644 })
    fs.renameSync(tmp, indexFile)
  } catch {
    fs.rmSync(tmp, { force: true })
  }
  const kept = new Set([current, ...keep.map((row) => row.package)])
  try {
    for (const entry of fs.readdirSync(path.join(base, 'packages'), { withFileTypes: true })) {
      const relative = `packages/${entry.name}`
      if (!entry.isDirectory() || !validRe.test(relative)) continue
      if (!kept.has(relative)) removeStaged(path.join(base, relative))
    }
  } catch {}
}

function syncSharedStoreIfPresent(root, arch, srcDir) {
  const storeRoot = resolveHostSharedStoreDir(root, { storeArch: arch })
  if (!storeRoot || !fs.existsSync(resolveHostSharedStoreDir(root))) return { changed: false, skipped: true, claude_version: null }
  const verifyOpts = { allowUnbundledStore: true, sharedClaudeStoreRoot: storeRoot }
  if (!sharedStoreCragWouldChange(srcDir, storeRoot, arch, verifyOpts)) {
    return { changed: false, skipped: false, claude_version: null }
  }
  const synced = syncSharedStoreCrag(root, { arch, srcDir, createIfMissing: arch === 'arm64' })
  if (!synced.ok) throw new Error(synced.code || 'crag_v2_store_sync_failed')
  return {
    changed: synced.changed === true,
    skipped: false,
    claude_version: synced.claude_version || null,
  }
}

function sameIssuer(dirA, manifestA, dirB, manifestB) {
  const keyIdA = manifestA?.authorization?.public_key_id
  const keyIdB = manifestB?.authorization?.public_key_id
  if (!keyIdA || !keyIdB || keyIdA !== keyIdB) return false
  try {
    const pemA = fs.readFileSync(path.join(dirA, 'crag-license-public.pem'))
    const pemB = fs.readFileSync(path.join(dirB, 'crag-license-public.pem'))
    return pemA.equals(pemB)
  } catch {
    return false
  }
}

export function seedCragFactory(root, imageRoot, { arch = cragV2Arch() } = {}) {
  if (!['amd64', 'arm64'].includes(arch)) {
    return {
      ok: true,
      seeded: false,
      upgraded: false,
      changed: false,
      store_changed: false,
      reason: 'unsupported_arch',
    }
  }
  if (String(process.env.KIN_CRAG_V2_ROOT || '').trim()) {
    return { ok: true, seeded: false, upgraded: false, changed: false, store_changed: false, reason: 'custom_package' }
  }
  const base = path.join(root, 'share/crag/kernels/v2')
  const destination = path.join(base, arch)
  const imagePkg = path.join(imageRoot, 'kernels/v2', arch)
  const pointer = readPointer(base, arch)
  if (arch === 'arm64' && !fs.existsSync(imagePkg)) {
    return { ok: true, seeded: false, changed: false, reason: 'image_package_missing', asset: cragArchive(arch) }
  }

  if (!fs.existsSync(destination) && !pointer.exists) {
    fs.mkdirSync(path.dirname(destination), { recursive: true })
    const staged = stageCragV2Tree(imagePkg, destination, { arch })
    if (!staged.ok) throw new Error(staged.code)
    staged.commit()
    const verified = verifyCragV2Tree(destination, { arch })
    const storeSync = syncSharedStoreIfPresent(root, arch, destination)
    return {
      ok: true,
      seeded: true,
      upgraded: false,
      changed: true,
      store_changed: storeSync.changed,
      version: normalizeVersion(verified.manifest?.software_version) || null,
      claude_version: resolveManifestClaudePath(verified.manifest)?.version || null,
    }
  }

  // Existing installation: only advance when the image ships a verified newer
  // CRAG or official Claude Code package signed by the exact same issuer.
  if (!fs.existsSync(imagePkg)) {
    return {
      ok: true,
      seeded: false,
      upgraded: false,
      changed: false,
      store_changed: false,
      reason: 'image_package_missing',
    }
  }
  const imgVerified = verifyCragV2Tree(imagePkg, { arch })
  if (!imgVerified.ok) throw new Error(imgVerified.code)

  // If current-<arch>.json exists with a custom/unverified target, leave the operator's selection untouched.
  if (pointer.exists && !pointer.valid) {
    return { ok: true, seeded: false, upgraded: false, changed: false, store_changed: false, reason: 'factory_exists' }
  }
  const activeDir = pointer.valid ? path.join(base, pointer.value.package) : destination
  const curVerified = fs.existsSync(activeDir) ? verifyCragV2Tree(activeDir, { arch }) : { ok: false }
  if (!curVerified.ok || !sameIssuer(imagePkg, imgVerified.manifest, activeDir, curVerified.manifest)) {
    return { ok: true, seeded: false, upgraded: false, changed: false, store_changed: false, reason: 'factory_exists' }
  }

  const imgSw = normalizeVersion(imgVerified.manifest?.software_version)
  const curSw = normalizeVersion(curVerified.manifest?.software_version)
  const imgCc = normalizeVersion(resolveManifestClaudePath(imgVerified.manifest)?.version)
  const curCc = normalizeVersion(resolveManifestClaudePath(curVerified.manifest)?.version)

  let shouldUpgrade = false
  let reason = 'up_to_date'
  if (imgSw && curSw) {
    const swCmp = compareSemver(imgSw, curSw)
    if (swCmp > 0) shouldUpgrade = true
    else if (swCmp < 0) reason = 'current_newer'
    else if (imgCc && curCc && compareSemver(imgCc, curCc) > 0) shouldUpgrade = true
  } else if (imgCc && curCc && compareSemver(imgCc, curCc) > 0) {
    shouldUpgrade = true
  }

  if (!shouldUpgrade) {
    const storeSync = syncSharedStoreIfPresent(root, arch, activeDir)
    return {
      ok: true,
      seeded: false,
      upgraded: false,
      changed: storeSync.changed,
      store_changed: storeSync.changed,
      reason: storeSync.changed && reason === 'up_to_date' ? 'store_synced' : reason,
      version: curSw || null,
      claude_version: storeSync.claude_version || curCc || null,
    }
  }

  const packagesDir = path.join(base, 'packages')
  fs.mkdirSync(packagesDir, { recursive: true })
  if (fs.lstatSync(packagesDir).isSymbolicLink()) throw new Error('kernel_cache_invalid')

  const stage = fs.mkdtempSync(path.join(packagesDir, '.stage-'))
  const relative = `packages/${arch}-${crypto.randomUUID()}`
  const published = path.join(base, relative)
  const pointerFile = path.join(base, `current-${arch}.json`)
  let pointerTemp = null
  let committedPackage = false
  try {
    fs.cpSync(imagePkg, stage, { recursive: true, dereference: false })
    fs.chmodSync(stage, 0o755)
    const stagedCheck = verifyCragV2Tree(stage, { arch })
    if (!stagedCheck.ok) throw new Error(stagedCheck.code)
    if (process.platform !== 'win32') makeReadonly(stage)
    fs.renameSync(stage, published)
    committedPackage = true

    const release = inferImageRelease(root, imageRoot, imagePkg, arch, imgVerified.manifest)
    const updated_at = new Date().toISOString()
    pointerTemp = `${pointerFile}.${crypto.randomUUID()}.tmp`
    fs.writeFileSync(pointerTemp, JSON.stringify({ package: relative, release, updated_at }), {
      flag: 'wx',
      mode: 0o644,
    })
    fs.renameSync(pointerTemp, pointerFile)
    pointerTemp = null
    updateReleaseIndex(base, arch, relative, { package: relative, release, updated_at })

    // Keep the factory tree cleanly aligned (without stale claude-code-<old> dirs).
    const factoryStage = fs.mkdtempSync(path.join(base, `.${arch}.new-`))
    const factoryBackup = fs.existsSync(destination) ? `${factoryStage}.bak` : ''
    try {
      fs.cpSync(imagePkg, factoryStage, { recursive: true, dereference: false })
      fs.chmodSync(factoryStage, 0o755)
      const factoryCheck = verifyCragV2Tree(factoryStage, { arch })
      if (!factoryCheck.ok) throw new Error(factoryCheck.code)
      if (factoryBackup) fs.renameSync(destination, factoryBackup)
      try {
        fs.renameSync(factoryStage, destination)
      } catch (renameErr) {
        if (factoryBackup && fs.existsSync(factoryBackup)) fs.renameSync(factoryBackup, destination)
        throw renameErr
      }
      if (factoryBackup) removeStaged(factoryBackup)
    } catch (factoryErr) {
      removeStaged(factoryStage)
      throw factoryErr
    }

    const storeSync = syncSharedStoreIfPresent(root, arch, published)
    return {
      ok: true,
      seeded: false,
      upgraded: true,
      changed: true,
      store_changed: storeSync.changed,
      version: imgSw || null,
      claude_version: imgCc || null,
      package: relative,
      release,
    }
  } catch (error) {
    if (pointerTemp) fs.rmSync(pointerTemp, { force: true })
    if (!committedPackage) removeStaged(stage)
    throw error
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  const root = path.resolve(process.argv[2] || process.env.KIN_PROJECT_ROOT || '/opt/vm2api')
  const imageRoot = path.resolve(process.argv[3] || '/opt/vm2api/image-crag')
  try {
    const arch = cragV2Arch()
    const other = arch === 'arm64' ? 'amd64' : 'arm64'
    if (fs.existsSync(path.join(imageRoot, 'kernels/v2', other))) seedCragFactory(root, imageRoot, { arch: other })
    console.log(JSON.stringify(seedCragFactory(root, imageRoot, { arch })))
  } catch (error) {
    console.error(`CRAG factory initialization failed: ${error.message}`)
    process.exitCode = 1
  }
}
