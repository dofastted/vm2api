#!/usr/bin/env node
/**
 * Slot payloads (closed-source kernels, wrap CLIs, glibc shim) live in a GitHub
 * release, not in git. deploy/payload.json pins every file by size and sha256.
 * Plaintext `crag_debian13_release` OS base assets (`kin-kvm-debian-13.erofs`,
 * `vmlinuz`, `initrd.img`) and optional `custom_kernel` assets (`vmlinuz-custom`,
 * `initrd.img-custom`) are verified strictly by size + sha256 (no extra
 * encryption or signature layer).
 *
 *   node scripts/fetch-payload.mjs [--dest DIR] [--crag-debian13 [--if-pinned] | --skip-os]
 *   node scripts/fetch-payload.mjs --check [--crag-debian13 [--if-pinned] | --skip-os]
 *   node scripts/fetch-payload.mjs --stage DIR [--crag-debian13 [--if-pinned] | --skip-os]
 *   node scripts/fetch-payload.mjs --pin TAG
 *   node scripts/fetch-payload.mjs --pin-crag-arm64 STAGE1_OUTPUT_DIR
 *   node scripts/fetch-payload.mjs --pin-crag-debian13 TAG
 *   node scripts/fetch-payload.mjs --pin-crag-debian13-custom-kernel TAG
 *
 * VM2API_PAYLOAD_BASE_URL overrides https://github.com/<repo>/releases/download.
 */
import crypto from 'node:crypto'
import { execFileSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { pipeline } from 'node:stream/promises'
import { createGunzip } from 'node:zlib'
import { fileURLToPath } from 'node:url'
import { parseArgs } from 'node:util'

const root = path.resolve(import.meta.dirname, '..')
export const CRAG_DEBIAN13_ASSETS = Object.freeze(['kin-kvm-debian-13.erofs', 'vmlinuz', 'initrd.img'])
export const CRAG_DEBIAN13_CUSTOM_KERNEL_ASSETS = Object.freeze(['vmlinuz-custom', 'initrd.img-custom'])
export const DEFAULT_CRAG_DEBIAN13_DEST_DIR = 'share/os/crag-debian13'

const SHA256_RE = /^[a-f0-9]{64}$/
const sha256 = (buf) => crypto.createHash('sha256').update(buf).digest('hex')

function normalizeSafeRelDir(raw, fallback = DEFAULT_CRAG_DEBIAN13_DEST_DIR) {
  const dir = String(raw || fallback)
    .trim()
    .replaceAll('\\', '/')
    .replace(/^\/+/, '')
    .replace(/\/+$/, '')
  if (!dir || dir.split('/').some((seg) => !seg || seg === '.' || seg === '..')) {
    throw new Error(`invalid crag_debian13_release dest_dir: ${raw}`)
  }
  return dir
}

function hasPopulatedAssetEntry(entry) {
  return Boolean(
    entry && typeof entry === 'object' && (Number(entry.size || 0) > 0 || String(entry.sha256 || '').trim()),
  )
}

function parseVerifiedOsAsset(name, entry, { destDir, release, label }) {
  if (!entry || typeof entry !== 'object' || Array.isArray(entry)) {
    throw new Error(`${label} is missing required asset ${name}`)
  }
  const size = Number(entry.size)
  const digest = String(entry.sha256 || '')
    .trim()
    .toLowerCase()
  if (!Number.isInteger(size) || size <= 0 || !SHA256_RE.test(digest)) {
    throw new Error(`${label} asset ${name} must have positive integer size and 64-hex sha256`)
  }
  return {
    path: `${destDir}/${name}`,
    asset: name,
    size,
    sha256: digest,
    release,
    mode: 0o644,
  }
}

export function isCragDebian13Pinned(manifest) {
  const rel = manifest?.crag_debian13_release
  if (!rel || typeof rel !== 'object' || Array.isArray(rel)) return false
  const tag = String(rel.tag || '').trim()
  const assets = rel.assets && typeof rel.assets === 'object' && !Array.isArray(rel.assets) ? rel.assets : {}
  const anyAssetPopulated = Object.values(assets).some(hasPopulatedAssetEntry)
  return Boolean(tag || anyAssetPopulated)
}

export function isCragDebian13CustomKernelPinned(manifest) {
  const rel = manifest?.crag_debian13_release
  if (!rel || typeof rel !== 'object' || Array.isArray(rel)) return false
  const custom = rel.custom_kernel
  if (custom && typeof custom === 'object' && !Array.isArray(custom)) {
    const customTag = String(custom.tag || '').trim()
    const customAssets =
      custom.assets && typeof custom.assets === 'object' && !Array.isArray(custom.assets) ? custom.assets : custom
    const anyCustom = CRAG_DEBIAN13_CUSTOM_KERNEL_ASSETS.some((name) => hasPopulatedAssetEntry(customAssets[name]))
    if (customTag || anyCustom) return true
  }
  const baseAssets = rel.assets && typeof rel.assets === 'object' && !Array.isArray(rel.assets) ? rel.assets : {}
  return CRAG_DEBIAN13_CUSTOM_KERNEL_ASSETS.some((name) => hasPopulatedAssetEntry(baseAssets[name]))
}

export function cragDebian13CustomKernelFiles(manifest) {
  const rel = manifest?.crag_debian13_release
  if (!rel || typeof rel !== 'object' || Array.isArray(rel)) return []
  const custom = rel.custom_kernel
  if (custom !== undefined && custom !== null && (typeof custom !== 'object' || Array.isArray(custom))) {
    throw new Error('crag_debian13_release.custom_kernel must be an object when declared')
  }
  if (!isCragDebian13CustomKernelPinned(manifest)) return []

  const destDir = normalizeSafeRelDir(custom?.dest_dir || rel.dest_dir)
  const baseTag = String(rel.tag || '').trim()
  const customTag = String(custom?.tag || '').trim() || baseTag
  if (!customTag) {
    throw new Error('crag_debian13_release.custom_kernel has populated assets without a release tag')
  }

  let assetsMap = null
  if (custom && typeof custom === 'object') {
    const nested = custom.assets
    if (nested !== undefined && (typeof nested !== 'object' || nested === null || Array.isArray(nested))) {
      throw new Error('crag_debian13_release.custom_kernel.assets must be an object')
    }
    const candidate = nested || custom
    if (CRAG_DEBIAN13_CUSTOM_KERNEL_ASSETS.some((name) => Object.hasOwn(candidate, name))) {
      assetsMap = candidate
    }
  }
  if (!assetsMap) {
    const baseAssets = rel.assets && typeof rel.assets === 'object' && !Array.isArray(rel.assets) ? rel.assets : {}
    if (CRAG_DEBIAN13_CUSTOM_KERNEL_ASSETS.some((name) => Object.hasOwn(baseAssets, name))) {
      assetsMap = baseAssets
    }
  }
  if (!assetsMap) {
    throw new Error('crag_debian13_release.custom_kernel is missing vmlinuz-custom / initrd.img-custom assets')
  }

  return CRAG_DEBIAN13_CUSTOM_KERNEL_ASSETS.map((name) =>
    parseVerifiedOsAsset(name, assetsMap[name], {
      destDir,
      release: customTag,
      label: 'crag_debian13_release.custom_kernel',
    }),
  )
}

export function cragDebian13Files(manifest) {
  const rel = manifest?.crag_debian13_release
  if (!isCragDebian13Pinned(manifest)) return []
  const tag = String(rel?.tag || '').trim()
  if (!tag) {
    throw new Error('crag_debian13_release has populated assets without a release tag')
  }
  const destDir = normalizeSafeRelDir(rel.dest_dir)
  const assets = rel.assets && typeof rel.assets === 'object' && !Array.isArray(rel.assets) ? rel.assets : null
  if (!assets) {
    throw new Error('crag_debian13_release.assets must be an object')
  }
  const out = CRAG_DEBIAN13_ASSETS.map((name) =>
    parseVerifiedOsAsset(name, assets[name], {
      destDir,
      release: tag,
      label: 'crag_debian13_release',
    }),
  )
  return [...out, ...cragDebian13CustomKernelFiles(manifest)]
}

function readLocal(dest, file) {
  try {
    return fs.readFileSync(path.join(dest, file.path))
  } catch (error) {
    if (error.code === 'ENOENT') return null
    throw error
  }
}

function matches(buf, file) {
  return buf !== null && buf.length === file.size && sha256(buf) === file.sha256
}

// OS-only installs copy this script alone. Load the runtime's bounded tar reader
// and signature/ELF verifier only for releases that actually contain CRAG.
async function verifyCragArchives(manifest, files, source) {
  const trees = new Map()
  for (const arch of ['amd64', 'arm64']) {
    const prefix = `share/crag/kernels/v2/${arch}/`
    const archive = `crag-v2-licensed-${arch}.tar.gz`
    const flat = files.filter((f) => f.path.startsWith(prefix))
    const archives = files.filter((f) => f.path === `dist/${archive}`)
    if (!flat.length && !archives.length) continue
    if (archives.length !== 1 || archives[0].asset !== archive || archives[0].size > 512 * 1024 * 1024)
      throw new Error(`Missing or invalid ${archive}`)
    const { extractCragArchive } = await import('../legacy/node/src/lib/admin/kernel-catalog.mjs')
    const { verifyCragV2Tree } = await import('../legacy/node/src/lib/vm/wrap-cli-runtime.mjs')
    const stage = fs.mkdtempSync(path.join(os.tmpdir(), 'verify-crag-'))
    try {
      await pipeline(fs.createReadStream(source(archives[0])), createGunzip(), ...extractCragArchive(stage, archive))
      const auth = manifest.crag_authorization
      if (!SHA256_RE.test(auth?.issuer_public_key_id) || !SHA256_RE.test(auth?.payload_key_id))
        throw new Error('Missing CRAG issuer or payload key pin')
      const options = {
        arch,
        allowUnbundledStore: false,
        expectedIssuerPublicKeyId: auth.issuer_public_key_id,
        expectedPayloadKeyId: auth.payload_key_id,
      }
      const result = verifyCragV2Tree(stage, options)
      if (!result.ok) throw new Error(`${archive}: ${result.code}`)
      const pkg = result.manifest
      const version = manifest.crag_release?.match(/-crag-(\d+\.\d+\.\d+)(?:-legacy)?$/)?.[1]
      if (!version || pkg.software_version !== version || (version.startsWith('6.') && pkg.kernel_generation !== 6))
        throw new Error(`${archive}: CRAG release version mismatch`)
      const members = new Map(Object.entries(pkg.sha256))
      const manifestHash = sha256(fs.readFileSync(path.join(stage, 'manifest.json')))
      members.set('manifest.json', manifestHash)
      for (const file of flat) {
        const member = file.path.slice(prefix.length)
        if (members.get(member) !== file.sha256 || !members.delete(member))
          throw new Error(`${archive}: manifest mismatch for ${member}`)
      }
      if (members.size) throw new Error(`${archive}: missing flat attachment for ${members.keys().next().value}`)
      trees.set(prefix.slice(0, -1), (dir) => {
        const checked = verifyCragV2Tree(dir, options)
        return checked.ok && sha256(fs.readFileSync(path.join(dir, 'manifest.json'))) === manifestHash
      })
    } finally {
      fs.rmSync(stage, { recursive: true, force: true })
    }
  }
  return trees
}

async function pinArmCrag(manifest, dir) {
  const prefix = 'crag-v2-arm64-'
  const version = manifest.crag_release?.match(/-crag-(6\.\d+\.\d+)$/)?.[1]
  if (!version) throw new Error('Set crag_release to the matching CRAG 6.x release first')
  const checksums = new Map(
    fs
      .readFileSync(path.join(dir, 'SHA256SUMS-arm64'), 'utf8')
      .trim()
      .split('\n')
      .map((line) => line.split('  ').reverse()),
  )
  const tree = 'share/crag/kernels/v2/arm64/'
  const archive = 'crag-v2-licensed-arm64.tar.gz'
  function pin(asset, target) {
    const bytes = fs.readFileSync(path.join(dir, asset))
    const digest = sha256(bytes)
    if (!bytes.length || checksums.get(asset) !== digest) throw new Error(`SHA256SUMS-arm64 mismatch: ${asset}`)
    return { path: target, asset, size: bytes.length, sha256: digest }
  }
  const metadata = pin(`${prefix}v${version}-manifest.json`, `${tree}manifest.json`)
  const pkg = JSON.parse(fs.readFileSync(path.join(dir, metadata.asset), 'utf8'))
  if (
    pkg.family !== 'crag' ||
    pkg.version !== 'v2' ||
    pkg.kernel_generation !== 6 ||
    pkg.arch !== 'arm64' ||
    pkg.target !== 'aarch64-unknown-linux-gnu' ||
    pkg.elf?.machine !== 183 ||
    pkg.software_version !== version ||
    pkg.runtime !== 'native' ||
    pkg.encrypted !== true ||
    pkg.officialClaude?.elf?.machine !== 183 ||
    !pkg.officialClaude.bundled ||
    !/^\d+\.\d+\.\d+$/.test(pkg.officialClaude.version) ||
    pkg.officialClaude.path !== `claude-code-${pkg.officialClaude.version}/claude` ||
    pkg.officialClaude.sha256 !== pkg.sha256[pkg.officialClaude.path] ||
    pkg.payload.ciphertext_sha256 !== pkg.sha256['crag-v2.payload.enc'] ||
    pkg.authorization.public_key_id !== manifest.crag_authorization.issuer_public_key_id ||
    pkg.payload.key_id !== manifest.crag_authorization.payload_key_id
  ) {
    throw new Error('CRAG ARM64 manifest does not match the Linux release or issuer')
  }
  const members = [
    'crag-v2',
    'crag-v2.payload.enc',
    'LICENSES.txt',
    'crag-license-public.pem',
    'kernel.json.example',
    'unpack-note.md',
    pkg.officialClaude.path,
    `claude-code-${pkg.officialClaude.version}/LICENSE.md`,
  ]
  if (Object.keys(pkg.sha256).length !== members.length) throw new Error('Unexpected CRAG package members')
  const pins = members.map((member) => {
    const revision = ['crag-v2', 'crag-v2.payload.enc'].includes(member) ? `v${version}-` : ''
    const file = pin(`${prefix}${revision}${member.replace('/', '-')}`, tree + member)
    if (file.sha256 !== pkg.sha256[member]) throw new Error(`CRAG manifest mismatch: ${member}`)
    return file
  })
  const files = [...pins, metadata, pin(archive, `dist/${archive}`)]
  await verifyCragArchives(manifest, files, (f) => path.join(dir, f.asset))
  manifest.files = manifest.files.filter((f) => !f.path.startsWith(tree) && f.asset !== archive)
  manifest.files.push(...files)
}

// POSIX rename cannot replace a populated directory. Exchange siblings in one
// syscall so readers always see a complete generation, even during upgrades.
function publishTree(stage, target) {
  if (!fs.existsSync(target)) return fs.renameSync(stage, target)
  execFileSync('python3', [
    '-c',
    `
import ctypes, os, sys
lib = ctypes.CDLL(None, use_errno=True)
a, b = map(os.fsencode, sys.argv[1:])
rc = lib.renamex_np(a, b, 2) if sys.platform == 'darwin' else lib.renameat2(-100, a, -100, b, 2)
if rc:
    err = ctypes.get_errno()
    raise OSError(err, os.strerror(err))
`,
    stage,
    target,
  ])
}

function siblingStage(target) {
  fs.mkdirSync(path.dirname(target), { recursive: true })
  const stage = fs.mkdtempSync(path.join(path.dirname(target), '.payload-'))
  fs.chmodSync(stage, 0o755)
  return stage
}

// The project checkout and installed /opt tree contain live data and bind mounts.
// In those roots the replaceable units are individual factory trees and assets.
function publishPayload(stage, dest, changed, onlyOs, trees) {
  const exists = fs.existsSync(dest)
  const inPlace =
    dest === root || fs.existsSync(path.join(dest, '.git')) || fs.existsSync(path.join(dest, 'deploy/payload.json'))
  if (exists && !onlyOs && !inPlace) {
    // Preserve other component payloads in a dedicated destination on a partial refresh.
    fs.cpSync(dest, stage, {
      recursive: true,
      force: false,
      verbatimSymlinks: true,
      mode: fs.constants.COPYFILE_FICLONE,
      filter: (file) => {
        const rel = path.relative(dest, file)
        if (trees.has(rel)) return false
        return !rel || !fs.existsSync(path.join(stage, rel)) || fs.lstatSync(file).isDirectory()
      },
    })
  }
  if (!exists || (!onlyOs && !inPlace)) {
    for (const [tree, verify] of trees) {
      if (!verify(path.join(stage, tree))) throw new Error(`Invalid staged CRAG tree: ${tree}`)
    }
    return publishTree(stage, dest)
  }
  const paths = new Set()
  for (const rel of changed) {
    const tree = /^share\/crag\/kernels\/v2\/(amd64|arm64)\//.exec(rel)?.[0]
    paths.add(tree ? tree.slice(0, -1) : onlyOs ? path.dirname(rel) : rel)
  }
  const pending = []
  try {
    for (const rel of paths) {
      const src = path.join(stage, rel)
      const target = path.join(dest, rel)
      const temp = siblingStage(target)
      const next = path.join(temp, 'next')
      const entry = { temp, next, target, exists: fs.existsSync(target), published: false }
      pending.push(entry)
      // The control plane may mount share/, bin/ and the project on different devices.
      if (fs.statSync(temp).dev === fs.statSync(src).dev) fs.renameSync(src, next)
      else fs.cpSync(src, next, { recursive: true })
      if (trees.has(rel) && !trees.get(rel)(next)) throw new Error(`Invalid staged CRAG tree: ${rel}`)
    }
    for (const entry of pending) {
      publishTree(entry.next, entry.target)
      entry.published = true
    }
  } catch (error) {
    for (const entry of pending.reverse()) {
      if (!entry.published) continue
      if (entry.exists) publishTree(entry.next, entry.target)
      else fs.renameSync(entry.target, entry.next)
    }
    throw error
  } finally {
    for (const entry of pending) fs.rmSync(entry.temp, { recursive: true, force: true })
  }
}

function cragFiles(files, arch, optional) {
  if (!['amd64', 'arm64', 'all'].includes(arch)) throw new Error(`Unsupported CRAG architecture: ${arch}`)
  if (arch === 'all') return files
  const selected = files.filter((file) => {
    const target =
      /^share\/crag\/kernels\/v2\/(amd64|arm64)\//.exec(file.path)?.[1] ||
      /^dist\/crag-v2-licensed-(amd64|arm64)\.tar\.gz$/.exec(file.path)?.[1]
    return !target || target === arch
  })
  if (arch === 'arm64' && !selected.some((f) => f.asset === 'crag-v2-licensed-arm64.tar.gz')) {
    const message = 'Missing crag-v2-licensed-arm64.tar.gz. Select a CRAG release with a native Linux ARM64 package.'
    if (!optional || selected.some((f) => f.path.startsWith('share/crag/kernels/v2/arm64/'))) throw new Error(message)
    console.warn(message)
  }
  return selected
}

export async function runFetchPayload(argv = process.argv.slice(2), { fetchImpl = globalThis.fetch } = {}) {
  const { values: opts } = parseArgs({
    args: argv,
    options: {
      dest: { type: 'string', default: root },
      manifest: { type: 'string', default: path.join(root, 'deploy', 'payload.json') },
      check: { type: 'boolean', default: false },
      stage: { type: 'string' },
      pin: { type: 'string' },
      'crag-arch': { type: 'string' },
      'pin-crag-arm64': { type: 'string' },
      'pin-crag-debian13': { type: 'string' },
      'pin-crag-debian13-custom-kernel': { type: 'string' },
      'crag-debian13': { type: 'boolean', default: false },
      'if-pinned': { type: 'boolean', default: false },
      'skip-os': { type: 'boolean', default: false },
    },
  })

  const manifest = JSON.parse(fs.readFileSync(opts.manifest, 'utf8'))
  if (opts['pin-crag-arm64']) {
    await pinArmCrag(manifest, opts['pin-crag-arm64'])
    fs.writeFileSync(opts.manifest, `${JSON.stringify(manifest, null, 2)}\n`)
    return
  }
  const pinCragDebian13 = opts['pin-crag-debian13']
  const pinCragCustomKernel = opts['pin-crag-debian13-custom-kernel']
  const onlyCragDebian13 = opts['crag-debian13'] === true
  const skipOs = opts['skip-os'] === true
  if (onlyCragDebian13 && skipOs) {
    throw new Error('cannot combine --crag-debian13 with --skip-os')
  }

  if (pinCragDebian13) {
    const existing =
      manifest.crag_debian13_release && typeof manifest.crag_debian13_release === 'object'
        ? manifest.crag_debian13_release
        : {}
    const destDir = normalizeSafeRelDir(existing.dest_dir)
    const assets = {}
    for (const name of CRAG_DEBIAN13_ASSETS) {
      const relPath = `${destDir}/${name}`
      const buf = readLocal(opts.dest, { path: relPath })
      if (buf === null) throw new Error(`${relPath} is missing; cannot pin crag_debian13_release`)
      assets[name] = { size: buf.length, sha256: sha256(buf) }
    }
    manifest.crag_debian13_release = {
      tag: pinCragDebian13,
      dest_dir: destDir,
      assets,
      ...(existing.custom_kernel ? { custom_kernel: existing.custom_kernel } : {}),
    }
    fs.writeFileSync(opts.manifest, `${JSON.stringify(manifest, null, 2)}\n`)
    console.log(`pinned ${CRAG_DEBIAN13_ASSETS.length} crag_debian13_release assets to ${pinCragDebian13}`)
    return
  }

  if (pinCragCustomKernel) {
    const existing =
      manifest.crag_debian13_release && typeof manifest.crag_debian13_release === 'object'
        ? manifest.crag_debian13_release
        : null
    if (!existing || !isCragDebian13Pinned(manifest)) {
      throw new Error('crag_debian13_release must be pinned before pinning custom_kernel assets')
    }
    const destDir = normalizeSafeRelDir(existing.dest_dir)
    const customAssets = {}
    for (const name of CRAG_DEBIAN13_CUSTOM_KERNEL_ASSETS) {
      const relPath = `${destDir}/${name}`
      const buf = readLocal(opts.dest, { path: relPath })
      if (buf === null) throw new Error(`${relPath} is missing; cannot pin crag_debian13_release.custom_kernel`)
      customAssets[name] = { size: buf.length, sha256: sha256(buf) }
    }
    manifest.crag_debian13_release = {
      ...existing,
      custom_kernel: {
        tag: pinCragCustomKernel,
        assets: customAssets,
      },
    }
    fs.writeFileSync(opts.manifest, `${JSON.stringify(manifest, null, 2)}\n`)
    console.log(
      `pinned ${CRAG_DEBIAN13_CUSTOM_KERNEL_ASSETS.length} crag_debian13_release.custom_kernel assets to ${pinCragCustomKernel}`,
    )
    return
  }

  const osFiles = skipOs ? [] : cragDebian13Files(manifest)
  if (onlyCragDebian13 && osFiles.length === 0) {
    if (opts['if-pinned'] === true) {
      console.log('crag_debian13_release is not pinned in payload manifest; skipping')
      return
    }
    throw new Error('crag_debian13_release is not pinned in payload manifest')
  }
  const arch = opts['crag-arch'] || (process.platform === 'linux' && process.arch === 'arm64' ? 'arm64' : 'amd64')
  const coreFiles = cragFiles(manifest.files || [], onlyCragDebian13 || opts.pin ? 'all' : arch, opts['if-pinned']).map(
    (file) => ({
      ...file,
      release:
        file.path.startsWith('share/crag/') || /^dist\/crag-v2-licensed-(amd64|arm64)\.tar\.gz$/.test(file.path)
          ? manifest.crag_release || manifest.release
          : manifest.release,
      mode: 0o755,
    }),
  )
  const targetFiles = onlyCragDebian13 ? osFiles : [...coreFiles, ...osFiles]
  const paths = new Set()
  for (const file of targetFiles) {
    if (
      !file.path ||
      normalizeSafeRelDir(file.path) !== file.path ||
      paths.has(file.path) ||
      !/^[a-zA-Z0-9_.+-]+$/.test(file.asset) ||
      ['.', '..'].includes(file.asset)
    )
      throw new Error(`Invalid or duplicate payload entry: ${file.path}`)
    paths.add(file.path)
  }

  if (opts.pin) {
    for (const file of manifest.files) {
      const buf = readLocal(opts.dest, file)
      if (buf === null) throw new Error(`${file.path} is missing; cannot pin`)
      file.size = buf.length
      file.sha256 = sha256(buf)
    }
    manifest.release = opts.pin
    await verifyCragArchives(manifest, manifest.files, (f) => path.join(opts.dest, f.path))
    fs.writeFileSync(opts.manifest, `${JSON.stringify(manifest, null, 2)}\n`)
    console.log(`pinned ${manifest.files.length} files to ${opts.pin}`)
  } else if (opts.stage) {
    await verifyCragArchives(manifest, targetFiles, (f) => path.join(opts.dest, f.path))
    const publish = path.resolve(opts.stage)
    if (publish === root || publish === path.resolve(opts.dest) || fs.existsSync(path.join(publish, '.git')))
      throw new Error('--stage requires a dedicated output directory')
    const stage = siblingStage(publish)
    try {
      const staged = new Map()
      for (const file of targetFiles) {
        const buf = readLocal(opts.dest, file)
        if (!matches(buf, file)) throw new Error(`${file.path} does not match the manifest; run --pin first`)
        // One asset may back several paths (bin/kin-kernel = share/wrap-cli/kin-kernel.bin).
        if (staged.has(file.asset)) {
          if (staged.get(file.asset) !== file.sha256) throw new Error(`asset ${file.asset} maps to different files`)
          continue
        }
        fs.writeFileSync(path.join(stage, file.asset), buf, { mode: file.mode ?? 0o755 })
        staged.set(file.asset, file.sha256)
      }
      publishTree(stage, publish)
      console.log(`staged ${staged.size} assets in ${opts.stage}`)
    } finally {
      fs.rmSync(stage, { recursive: true, force: true })
    }
  } else if (opts.check) {
    const bad = targetFiles.filter((file) => !matches(readLocal(opts.dest, file), file)).map((file) => file.path)
    const label = onlyCragDebian13 ? manifest.crag_debian13_release.tag : manifest.release
    if (bad.length) {
      console.error(`payload mismatch (${label}): ${bad.join(', ')}`)
      process.exit(1)
    }
    await verifyCragArchives(manifest, targetFiles, (f) => path.join(opts.dest, f.path))
    console.log(`payload ok (${label}, ${targetFiles.length} files)`)
  } else {
    const base = (
      process.env.VM2API_PAYLOAD_BASE_URL || `https://github.com/${manifest.repo}/releases/download`
    ).replace(/\/+$/, '')
    const dest = path.resolve(opts.dest)
    const downloads = new Map()
    const changed = new Set()
    const stage = siblingStage(onlyCragDebian13 ? path.join(dest, 'share/os/payload') : dest)
    try {
      for (const file of targetFiles) {
        const target = path.join(stage, file.path)
        fs.mkdirSync(path.dirname(target), { recursive: true })
        const local = readLocal(dest, file)
        if (matches(local, file)) {
          fs.writeFileSync(target, local, { mode: file.mode })
          continue
        }
        changed.add(file.path)
        const url = `${base}/${file.release}/${file.asset}`
        if (!downloads.has(url)) {
          let res
          for (let attempt = 1; attempt <= 4; attempt++) {
            res = await fetchImpl(url).catch((err) => ({ ok: false, status: 0, error: err }))
            if (res.ok) break
            if (attempt < 4) {
              await new Promise((r) => setTimeout(r, attempt * 2000))
            }
          }
          if (!res.ok) throw new Error(`GET ${url} -> HTTP ${res.status}`)
          fs.writeFileSync(target, Buffer.from(await res.arrayBuffer()), { mode: file.mode })
          downloads.set(url, target)
        }
        if (downloads.get(url) !== target) fs.copyFileSync(downloads.get(url), target)
        const buf = fs.readFileSync(target)
        if (!matches(buf, file)) {
          throw new Error(`${url} does not match ${file.path} (size ${buf.length}, sha256 ${sha256(buf)})`)
        }
      }
      const trees = await verifyCragArchives(manifest, targetFiles, (f) => path.join(stage, f.path))
      // A previous partial upgrade may have left unlisted files even when every pin matches.
      for (const [tree, verify] of trees) {
        const marker = `${tree}/manifest.json`
        if (!changed.has(marker) && !verify(path.join(dest, tree))) changed.add(marker)
      }
      if (changed.size) publishPayload(stage, dest, changed, onlyCragDebian13, trees)
    } finally {
      fs.rmSync(stage, { recursive: true, force: true })
    }
    const label = onlyCragDebian13 ? manifest.crag_debian13_release.tag : manifest.release
    console.log(`payload ready (${label}, ${targetFiles.length} files)`)
  }
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  await runFetchPayload()
}
