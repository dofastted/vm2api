/**
 * Wrap inference CLIs live in the slot home, next to the kernel.
 * share/wrap-cli holds the factory CLIs; an atomic sibling-cache pointer may
 * select a pulled cli-node/kernel pair. cc-node stays with the cc dataplane.
 * The dataplane picks which executable kernel.json.claude_bin runs:
 *   wrap: cli-node + wrap kin-kernel
 *   cc:   cc-node + wrap kin-kernel
 *   crag: native CRAG worker and official Claude. Omitted or legacy versions
 *         are v2; CRAG does not install cc-node or share/crag/kin-kernel.
 * Engine rust only chooses which process serves /v1. Credentials stay out.
 * Switching one VM never deletes cli-node and never rewrites routing.json.
 */
import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { kernelBinPath } from '../transport/rust-kernel-supervisor.mjs'
import { isCodexVm } from './vm-kind.mjs'
import { isKvmRuntime } from './runtime-kind.mjs'
import { cragIssuerPin } from '../admin/artifact-grant.mjs'
import { guestCragArch, localCragArch } from './crag-target.mjs'
import { nativeCliForVm, NATIVE_CLI_FILES } from './native-cli.mjs'
import {
  CRAG_CLAUDE_DIR_RE,
  CRAG_CLAUDE_SEMVER_RE,
  CRAG_CLAUDE_VERSION,
  resolveKernelDataplane,
  resolveManifestClaudePath,
} from './slot-engine.mjs'
export { CRAG_CLAUDE_VERSION, resolveManifestClaudePath } from './slot-engine.mjs'
import { checkCragLicense, decodeLicenseBytes } from './crag-license.mjs'
import { isValidVmId, listVmRecordFiles } from './vm-file.mjs'
import {
  checkSharedStorePath,
  isCragDebian13Kernel,
  isCustomKvmMode,
  isCustomOsRuntimeMode,
  isCustomOsSlot,
  resolveHostSharedStoreDir,
  validateReadOnlyNoFollowPath,
} from './custom-os-runtime.mjs'

export const WRAP_CLI_BIN = 'cli-node'
export const CC_NODE_BIN = 'cc-node'
export const WRAP_CLI_FILES = Object.freeze([WRAP_CLI_BIN, CC_NODE_BIN])
export const WRAP_KERNEL_BIN = 'kin-kernel.bin'
export const WRAP_KERNEL_WRAPPER = 'kin-kernel'
export const WRAP_GLIBC_DIR = 'glibc239'
export const WRAP_GLIBC_LIBS = Object.freeze(['ld-linux-x86-64.so.2', 'libc.so.6', 'libm.so.6', 'libgcc_s.so.1'])

const SECRET_NAMES = new Set(['credentials.json', '.credentials.json', 'oauth.json', '.claude.json', 'internal.token'])

/**
 * The kernel job watchdog reads the unprefixed env JOB_IDLE_SECS (default 180s)
 * only at start; KIN_JOB_IDLE_SECS is ignored by the kernel. Take it from
 * kernel.json idle_timeout_seconds so it follows the panel stream idle setting.
 */
export function wrapKernelWrapperScript() {
  return `#!/bin/sh
DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
if [ -z "$JOB_IDLE_SECS" ]; then
  CONF=
  PREV=
  for ARG in "$@"; do
    [ "$PREV" = "--config" ] && CONF=$ARG
    PREV=$ARG
  done
  if [ -n "$CONF" ] && [ -r "$CONF" ]; then
    IDLE=$(grep -o '"idle_timeout_seconds": *[0-9]*' "$CONF" | head -n 1 | tr -dc '0-9')
    [ -n "$IDLE" ] && [ "$IDLE" -gt 0 ] && export JOB_IDLE_SECS="$IDLE"
  fi
fi
BIN="$DIR/${WRAP_KERNEL_BIN}"
LOADER="$DIR/${WRAP_GLIBC_DIR}/ld-linux-x86-64.so.2"
if [ -x "$LOADER" ] && [ -x "$BIN" ]; then
  exec "$LOADER" --library-path "$DIR/${WRAP_GLIBC_DIR}" "$BIN" "$@"
fi
if [ -x "$BIN" ]; then
  exec "$BIN" "$@"
fi
exec "$DIR/${WRAP_KERNEL_WRAPPER}.real" "$@"
`
}

export const CRAG_V2_DIR = 'crag-v2'
const CRAG_V2_ENTRY = 'crag-v2'
const CRAG_V2_CAPS = Object.freeze(['official_full', 'zero', 'cancel', 'telemetry', 'unix_socket_envelope'])

export function normalizeCragArch(raw) {
  const value = String(raw || '')
    .trim()
    .toLowerCase()
  if (value === 'x64' || value === 'x86_64' || value === 'amd64') return 'amd64'
  if (value === 'arm64' || value === 'aarch64') return 'arm64'
  return value
}

export function dockerPlatformArch(
  platformSpec = process.env.DOCKER_DEFAULT_PLATFORM,
  hostPlatform = process.platform,
) {
  const raw = String(platformSpec || '')
    .trim()
    .toLowerCase()
  if (!raw) return ''
  const parts = raw.split('/').filter(Boolean)
  if (parts.length === 1) return hostPlatform === 'linux' ? normalizeCragArch(parts[0]) : raw
  if (parts[0] !== 'linux') return raw
  return normalizeCragArch(parts[1])
}

export function cragV2Arch({
  arch = process.arch,
  platform = process.platform,
  dockerDefaultPlatform = process.env.DOCKER_DEFAULT_PLATFORM,
} = {}) {
  if (platform === 'linux') return localCragArch({ arch, platform, dockerDefaultPlatform })
  const slotArch = dockerPlatformArch(dockerDefaultPlatform, platform)
  if (slotArch) return slotArch
  return normalizeCragArch(arch)
}

export function elfMachineArch(file) {
  let fd
  try {
    const st = fs.lstatSync(file)
    if (!st.isFile() || st.size < 64) return ''
    fd = fs.openSync(file, 'r')
    const head = Buffer.alloc(64)
    if (fs.readSync(fd, head, 0, 64, 0) !== 64) return ''
    if (head.readUInt32BE(0) !== 0x7f454c46 || head[4] !== 2 || head[5] !== 1) return ''
    const machine = head.readUInt16LE(18)
    if (machine === 62) return 'amd64'
    if (machine === 183) return 'arm64'
    return `elf-${machine}`
  } catch {
    return ''
  } finally {
    if (fd != null) fs.closeSync(fd)
  }
}

function hasCragSelectionForArch(projectRoot, arch) {
  if (!projectRoot || !arch) return false
  const base = path.join(projectRoot, 'share', 'crag', 'kernels', 'v2')
  return isFile(path.join(base, `current-${arch}.json`)) || isFile(path.join(base, arch, 'manifest.json'))
}

function stagedSlotBinaryArch(projectRoot, vmId) {
  if (!projectRoot || !isValidVmId(vmId)) return ''
  const dir = wrapCliHomeDir(projectRoot, vmId)
  for (const name of [CC_NODE_BIN, WRAP_KERNEL_BIN, WRAP_CLI_BIN]) {
    const detected = elfMachineArch(path.join(dir, name))
    if (detected) return detected
  }
  return ''
}

/** Runtime architecture of a target slot, independent of the control-plane host CPU. */
export function cragSlotArch(projectRoot, vm, options = {}) {
  if (!vm) return cragTargetArch(projectRoot, options)
  if (vm.node_platform === 'darwin') return 'darwin'
  const explicit = normalizeCragArch(vm.runtime?.arch || vm.node_arch || vm.arch)
  if (clusterDockerSlot(vm) || isKvmRuntime(vm)) return explicit || 'amd64'
  if ((options.platform ?? process.platform) === 'linux') return guestCragArch(vm, options)
  if (explicit) return explicit
  const platformArch = dockerPlatformArch(options.dockerDefaultPlatform, options.platform)
  if (platformArch) return platformArch
  const hostArch = normalizeCragArch(options.arch ?? process.arch)
  if (hostArch !== 'amd64' && hasCragSelectionForArch(projectRoot, hostArch)) return hostArch
  const staged = stagedSlotBinaryArch(projectRoot, vm.id)
  if (staged) return staged
  return cragTargetArch(projectRoot, options)
}

/** Runtime architecture targeted by this installation's CRAG cache/pull operations. */
export function cragTargetArch(projectRoot = '', options = {}) {
  if ((options.platform ?? process.platform) === 'linux') return localCragArch(options)
  const platformArch = dockerPlatformArch(options.dockerDefaultPlatform, options.platform)
  if (platformArch) return platformArch
  const hostArch = normalizeCragArch(options.arch ?? process.arch)
  if (hostArch === 'amd64' || !projectRoot) return hostArch
  if (hasCragSelectionForArch(projectRoot, hostArch)) return hostArch
  if (hasCragSelectionForArch(projectRoot, 'amd64')) return 'amd64'
  const vmsDir = path.join(projectRoot, 'vms')
  let sawSlotArch = ''
  for (const file of listVmRecordFiles(vmsDir)) {
    let vm
    try {
      vm = JSON.parse(fs.readFileSync(path.join(vmsDir, file), 'utf8'))
    } catch {
      continue
    }
    if (!vm || isCodexVm(vm) || vm.node_platform === 'darwin') continue
    const explicit = normalizeCragArch(vm.runtime?.arch || vm.node_arch || vm.arch)
    if (explicit === 'amd64') return 'amd64'
    if (explicit) {
      sawSlotArch ||= explicit
      continue
    }
    if (clusterDockerSlot(vm) || isKvmRuntime(vm)) return 'amd64'
    const staged = stagedSlotBinaryArch(projectRoot, vm.id)
    if (staged === 'amd64') return 'amd64'
    if (staged) sawSlotArch ||= staged
  }
  return sawSlotArch || hostArch
}

// A cache pointer is data, never a symlink or an arbitrary filesystem path.
function cachedPackageRoot(base, arch) {
  const pointer = path.join(base, `current-${arch}.json`)
  const invalid = () =>
    Object.assign(new Error('内核缓存选择无效或不可读，请重新拉取内核'), { code: 'kernel_cache_invalid' })
  let st
  try {
    st = fs.lstatSync(pointer)
  } catch (error) {
    if (error.code === 'ENOENT') return ''
    throw invalid()
  }
  try {
    if (!st.isFile() || st.size > 4096) throw invalid()
    const value = JSON.parse(fs.readFileSync(pointer, 'utf8'))
    if (!new RegExp(`^packages/${arch}-[a-f0-9-]{36}$`).test(value?.package)) throw invalid()
    const packages = path.join(base, 'packages')
    const target = path.join(base, value.package)
    if (!fs.lstatSync(packages).isDirectory() || !fs.lstatSync(target).isDirectory()) throw invalid()
    return target
  } catch {
    throw invalid()
  }
}
/** Package location only. This does not select v2 for VMs that omitted the version. */
export function cragV2PackageRoot(projectRoot, arch = cragTargetArch(projectRoot)) {
  const env = String(process.env.KIN_CRAG_V2_ROOT || '').trim()
  if (env && isFile(path.join(env, 'manifest.json'))) return env
  if (!projectRoot) return ''
  const base = path.join(projectRoot, 'share', 'crag', 'kernels', 'v2')
  const cached = cachedPackageRoot(base, arch)
  if (cached) {
    if (!isFile(path.join(cached, 'manifest.json')))
      throw Object.assign(new Error('CRAG 缓存缺少发行清单，请重新拉取'), { code: 'kernel_cache_invalid' })
    return cached
  }
  const staged = path.join(base, arch)
  return isFile(path.join(staged, 'manifest.json')) ? staged : ''
}

export function matchesCragIssuer(projectRoot, issuerId, pem, arch = cragTargetArch(projectRoot)) {
  const factory =
    String(process.env.KIN_CRAG_V2_ROOT || '').trim() || path.join(projectRoot, 'share/crag/kernels/v2', arch)
  try {
    const key = crypto.createPublicKey(fs.readFileSync(path.join(factory, 'crag-license-public.pem')))
    const der = key.export({ format: 'der', type: 'spki' })
    return (
      key.asymmetricKeyType === 'ed25519' &&
      crypto.createHash('sha256').update(der.subarray(-32)).digest('hex') === issuerId
    )
  } catch (error) {
    if (error.code !== 'ENOENT') return false
  }
  try {
    const release = JSON.parse(fs.readFileSync(path.join(projectRoot, 'deploy/payload.json'), 'utf8'))
    return cragIssuerPin(release, arch) === crypto.createHash('sha256').update(pem).digest('hex')
  } catch {
    return false
  }
}

export function cragV2KernelWrapperScript() {
  return `#!/bin/sh
DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
exec "$DIR/${CRAG_V2_DIR}/${CRAG_V2_ENTRY}" "$@"
`
}

function cragV2PlacementError(vm) {
  if (isCodexVm(vm)) {
    return { ok: false, code: 'kernel_codex_unsupported', error: '请选择 Claude 虚拟机' }
  }
  if (vm?.node_platform === 'darwin') {
    return {
      ok: false,
      code: 'crag_v2_unsupported_placement',
      error: 'CRAG v2 不支持 macOS 原生节点',
    }
  }
  return null
}

function clusterDockerSlot(vm) {
  return Boolean(String(vm?.node_id || '').trim())
}

function listCragV2Files(dir, prefix = '') {
  const rows = []
  let names = []
  try {
    names = fs.readdirSync(dir)
  } catch {
    return { ok: false, code: 'crag_v2_package_missing', error: 'CRAG v2 package directory is missing' }
  }
  for (const name of names) {
    const rel = prefix ? `${prefix}/${name}` : name
    if (rel.split('/').some((part) => part === '..' || part === '')) {
      return { ok: false, code: 'crag_v2_manifest_invalid', error: `CRAG v2 path is unsafe: ${rel}` }
    }
    const abs = path.join(dir, name)
    let st
    try {
      st = fs.lstatSync(abs)
    } catch {
      return { ok: false, code: 'crag_v2_package_missing', error: `CRAG v2 package missing ${rel}` }
    }
    if (st.isSymbolicLink()) {
      return { ok: false, code: 'crag_v2_symlink', error: `CRAG v2 package symlink is not allowed: ${rel}` }
    }
    if (st.isDirectory()) {
      const nested = listCragV2Files(abs, rel)
      if (nested.ok === false) return nested
      rows.push(...nested)
    } else if (st.isFile()) rows.push(rel)
    else
      return {
        ok: false,
        code: 'crag_v2_manifest_invalid',
        error: `CRAG v2 package member is not a regular file: ${rel}`,
      }
  }
  return rows
}

/**
 * Member digests keyed by inode identity, size, mtime and ctime. Rehashing the ~100 MB package on every
 * check blocked the event loop for seconds at a time (slot-image warm runs it per kernel per node, license
 * checks per slot). Any write changes ctime, so a modified member is always rehashed.
 *
 * The map is also persisted under KIN_DATA_DIR: every blue/green controller starts empty and otherwise
 * rehashes every slot's copy of the package (~70 slots x ~430 MB official Claude binary) synchronously in its
 * first minutes, which kept the control plane's event loop saturated after each deploy. The same stat key is
 * required on load, so a replaced or rewritten member (new inode or ctime) is still hashed again.
 */
const memberDigestCache = new Map()
const MEMBER_HEAD_BYTES = 64
const MEMBER_HASH_CHUNK = 4 * 1024 * 1024
const MEMBER_DIGEST_CACHE_VERSION = 1
const MEMBER_DIGEST_PERSIST_DELAY_MS = 2_000
let memberDigestCacheLoaded = false
let memberDigestPersistTimer = null

export function memberDigestCacheFile(env = process.env) {
  const explicit = String(env.KIN_CRAG_DIGEST_CACHE_FILE || '').trim()
  if (explicit) return explicit === 'off' ? '' : explicit
  const dataDir = String(env.KIN_DATA_DIR || '').trim()
  return dataDir ? path.join(dataDir, 'cache', 'crag-member-digests.json') : ''
}

function loadPersistedMemberDigests() {
  if (memberDigestCacheLoaded) return
  memberDigestCacheLoaded = true
  const file = memberDigestCacheFile()
  if (!file) return
  let raw
  try {
    raw = JSON.parse(fs.readFileSync(file, 'utf8'))
  } catch {
    return
  }
  if (raw?.v !== MEMBER_DIGEST_CACHE_VERSION || !raw.entries || typeof raw.entries !== 'object') return
  for (const [member, e] of Object.entries(raw.entries)) {
    if (memberDigestCache.has(member)) continue
    if (
      !e ||
      typeof e.key !== 'string' ||
      !/^[a-f0-9]{64}$/.test(e.digest) ||
      !Number.isSafeInteger(e.size) ||
      typeof e.head !== 'string'
    ) {
      continue
    }
    memberDigestCache.set(member, { key: e.key, size: e.size, head: Buffer.from(e.head, 'base64'), digest: e.digest })
  }
}

function persistMemberDigests() {
  const file = memberDigestCacheFile()
  if (!file) return
  const entries = {}
  for (const [member, e] of memberDigestCache) {
    // Slots come and go; drop members whose file is gone so the cache does not grow forever.
    if (!fs.existsSync(member)) {
      memberDigestCache.delete(member)
      continue
    }
    entries[member] = { key: e.key, size: e.size, head: e.head.toString('base64'), digest: e.digest }
  }
  const tmp = `${file}.${process.pid}.tmp`
  try {
    fs.mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 })
    fs.writeFileSync(tmp, JSON.stringify({ v: MEMBER_DIGEST_CACHE_VERSION, entries }), { mode: 0o600 })
    fs.renameSync(tmp, file)
  } catch {
    try {
      fs.rmSync(tmp, { force: true })
    } catch {}
  }
}

function schedulePersistMemberDigests() {
  if (memberDigestPersistTimer || !memberDigestCacheFile()) return
  memberDigestPersistTimer = setTimeout(() => {
    memberDigestPersistTimer = null
    persistMemberDigests()
  }, MEMBER_DIGEST_PERSIST_DELAY_MS)
  memberDigestPersistTimer.unref?.()
}

/** Test hook: forget the in-memory map and the persisted-load flag. */
export function resetMemberDigestCacheForTest() {
  memberDigestCache.clear()
  memberDigestCacheLoaded = false
  if (memberDigestPersistTimer) clearTimeout(memberDigestPersistTimer)
  memberDigestPersistTimer = null
}

export function flushMemberDigestCacheForTest() {
  if (memberDigestPersistTimer) clearTimeout(memberDigestPersistTimer)
  memberDigestPersistTimer = null
  persistMemberDigests()
}

function hashMemberFile(file) {
  // Fixed-size reads: hashing a 430 MB member no longer allocates a 430 MB buffer per call.
  const fd = fs.openSync(file, 'r')
  try {
    const hash = crypto.createHash('sha256')
    const buf = Buffer.allocUnsafe(MEMBER_HASH_CHUNK)
    let head = null
    let size = 0
    for (;;) {
      const n = fs.readSync(fd, buf, 0, buf.length, null)
      if (n <= 0) break
      if (!head) head = Buffer.from(buf.subarray(0, Math.min(n, MEMBER_HEAD_BYTES)))
      hash.update(n === buf.length ? buf : buf.subarray(0, n))
      size += n
    }
    return { size, head: head || Buffer.alloc(0), digest: hash.digest('hex') }
  } finally {
    fs.closeSync(fd)
  }
}

function memberDigest(file) {
  loadPersistedMemberDigests()
  const st = fs.lstatSync(file)
  const key = `${st.dev}:${st.ino}:${st.size}:${st.mtimeMs}:${st.ctimeMs}`
  const hit = memberDigestCache.get(file)
  if (hit?.key === key) return hit
  const entry = { key, ...hashMemberFile(file) }
  memberDigestCache.set(file, entry)
  schedulePersistMemberDigests()
  return entry
}

export function cragV2MemberMatches(file, digest) {
  return memberDigest(file).digest === digest
}

function safeCragMemberPath(rel) {
  return (
    !rel.includes('\\') &&
    !rel.includes('\0') &&
    !rel.includes(':') &&
    rel.split('/').every((part) => part && part !== '.' && part !== '..')
  )
}

export function verifyCragV2Tree(
  dir,
  {
    arch = cragV2Arch(),
    expectedArch = null,
    expectedIssuerPublicKeyId = null,
    expectedPayloadKeyId = null,
    allowPreviousClaude = false,
    allowUnbundledStore = isCustomOsRuntimeMode(),
    sharedClaudeStoreRoot = '',
    externalClaudeBin = '',
    requireReadOnlyExternal = process.platform !== 'win32',
  } = {},
) {
  const targetArch = expectedArch ?? arch
  try {
    const root = fs.lstatSync(dir)
    if (root.isSymbolicLink())
      return { ok: false, code: 'crag_v2_symlink', error: 'CRAG v2 package root must not be a symlink' }
    if (!root.isDirectory())
      return { ok: false, code: 'crag_v2_package_missing', error: 'CRAG v2 package root must be a directory' }
  } catch {
    return { ok: false, code: 'crag_v2_package_missing', error: 'CRAG v2 package directory is missing' }
  }
  const listed = listCragV2Files(dir)
  if (listed.ok === false) return listed
  let manifest
  try {
    manifest = JSON.parse(fs.readFileSync(path.join(dir, 'manifest.json'), 'utf8'))
  } catch {
    return { ok: false, code: 'crag_v2_manifest_invalid', error: 'CRAG v2 manifest.json is missing or invalid' }
  }
  if (!manifest || typeof manifest !== 'object' || Array.isArray(manifest)) {
    return { ok: false, code: 'crag_v2_manifest_invalid', error: 'CRAG v2 manifest must be an object' }
  }
  if (manifest.family !== 'crag' || manifest.version !== 'v2') {
    return { ok: false, code: 'crag_v2_manifest_invalid', error: 'CRAG v2 manifest family/version mismatch' }
  }
  if (!['amd64', 'arm64'].includes(manifest.arch) || manifest.arch !== targetArch) {
    return {
      ok: false,
      code: 'crag_v2_arch_mismatch',
      error: `CRAG v2 arch ${manifest.arch} does not match ${targetArch}`,
    }
  }
  const v6 = manifest.kernel_generation === 6 || /^6\./.test(manifest.software_version)
  if (
    targetArch === 'arm64' && v6 &&
    (manifest.target !== 'aarch64-unknown-linux-gnu' || manifest.elf?.machine !== 183 || manifest.officialClaude?.elf?.machine !== 183)
  ) {
    return { ok: false, code: 'crag_v2_arch_mismatch', error: 'CRAG 6 requires Linux ARM64 binaries' }
  }
  if (manifest.encrypted !== true || manifest.runtime !== 'native' || manifest.entrypoint !== CRAG_V2_ENTRY) {
    return {
      ok: false,
      code: 'crag_v2_manifest_invalid',
      error: 'CRAG v2 requires runtime=native and entrypoint=crag-v2',
    }
  }
  if (!Array.isArray(manifest.capabilities) || CRAG_V2_CAPS.some((cap) => !manifest.capabilities.includes(cap))) {
    return { ok: false, code: 'crag_v2_capabilities', error: 'CRAG v2 manifest is missing required capabilities' }
  }
  if (!manifest.sha256 || typeof manifest.sha256 !== 'object' || Array.isArray(manifest.sha256)) {
    return { ok: false, code: 'crag_v2_manifest_invalid', error: 'CRAG v2 manifest sha256 map is missing' }
  }
  const claude = resolveManifestClaudePath(manifest)
  if (!claude) {
    return {
      ok: false,
      code: 'crag_v2_manifest_invalid',
      error: 'CRAG v2 manifest officialClaude path is missing or invalid',
    }
  }
  const officialObj =
    manifest.officialClaude && typeof manifest.officialClaude === 'object' && !Array.isArray(manifest.officialClaude)
      ? manifest.officialClaude
      : null
  const unbundledOfficial = Boolean(officialObj && officialObj.bundled === false)
  if ((v6 || targetArch === 'arm64') && !officialObj) {
    return { ok: false, code: 'crag_v2_manifest_invalid', error: 'Missing signed officialClaude' }
  }
  if (unbundledOfficial && !allowUnbundledStore) {
    return { ok: false, code: 'crag_v2_manifest_invalid', error: 'CRAG v2 encrypted package authorization is invalid' }
  }
  const expected = new Set(Object.keys(manifest.sha256))
  const requiredMembers = unbundledOfficial
    ? [CRAG_V2_ENTRY, 'crag-license-public.pem', 'crag-v2.payload.enc']
    : [CRAG_V2_ENTRY, claude.path, 'crag-license-public.pem', 'crag-v2.payload.enc']
  for (const required of requiredMembers) {
    if (!expected.has(required)) {
      return { ok: false, code: 'crag_v2_manifest_invalid', error: `CRAG v2 manifest does not hash ${required}` }
    }
  }
  // Ensure the manifest references at most one `claude-code-<semver>` directory.
  for (const rel of expected) {
    if (rel.startsWith('claude-code-') && !rel.startsWith(`${claude.dir}/`)) {
      return {
        ok: false,
        code: 'crag_v2_manifest_invalid',
        error: `CRAG v2 manifest mixes multiple official Claude versions: ${rel}`,
      }
    }
  }
  const present = new Set(listed.filter((rel) => rel !== 'manifest.json'))
  for (const rel of expected) {
    if (!safeCragMemberPath(rel)) {
      return { ok: false, code: 'crag_v2_manifest_invalid', error: `CRAG v2 manifest path is unsafe: ${rel}` }
    }
    if (!/^[a-f0-9]{64}$/.test(manifest.sha256[rel])) {
      return { ok: false, code: 'crag_v2_manifest_invalid', error: 'CRAG v2 hashes must be lowercase SHA-256' }
    }
    if (
      rel === 'crag-v2-core' ||
      /(?:^|\/)(?:src|node_modules)(?:\/|$)/.test(rel) ||
      /\.(?:[cm]?js|rs|pem\.key)$/.test(rel) ||
      /(?:private|payload-key|crag-license(?:\.exe)?$)/i.test(rel)
    ) {
      return {
        ok: false,
        code: 'crag_v2_manifest_invalid',
        error: 'CRAG v2 package contains prohibited plaintext or supplier material',
      }
    }
    if (!present.has(rel)) return { ok: false, code: 'crag_v2_hash_mismatch', error: `CRAG v2 package missing ${rel}` }
  }
  for (const rel of present) {
    if (!expected.has(rel)) {
      // A running slot may still exec the previous official Claude path.
      if (allowPreviousClaude && retainedClaudePath(rel, claude.path)) continue
      return { ok: false, code: 'crag_v2_hash_mismatch', error: `CRAG v2 package has unlisted file ${rel}` }
    }
    const file = path.join(dir, rel)
    const { digest, head: body, size } = memberDigest(file)
    if (digest !== manifest.sha256[rel]) {
      return { ok: false, code: 'crag_v2_hash_mismatch', error: `CRAG v2 hash mismatch: ${rel}` }
    }
    const requiredElf = rel === CRAG_V2_ENTRY || (!unbundledOfficial && rel === claude.path)
    if (requiredElf || body.subarray(0, 4).equals(Buffer.from([0x7f, 0x45, 0x4c, 0x46]))) {
      if (!requiredElf)
        return {
          ok: false,
          code: 'crag_v2_manifest_invalid',
          error: 'CRAG v2 may only ship the native bootstrap and separate official Claude executables',
        }
      if (
        size < 64 ||
        body.length < 64 ||
        body.readUInt32BE(0) !== 0x7f454c46 ||
        body[4] !== 2 ||
        body[5] !== 1 ||
        body[6] !== 1 ||
        ![2, 3].includes(body.readUInt16LE(16))
      ) {
        return { ok: false, code: 'crag_v2_elf_invalid', error: `CRAG v2 requires a Linux ELF64 executable: ${rel}` }
      }
      const machine = body.readUInt16LE(18)
      if (machine !== (manifest.arch === 'amd64' ? 62 : 183)) {
        return {
          ok: false,
          code: 'crag_v2_arch_mismatch',
          error: `CRAG v2 ELF machine does not match ${manifest.arch}: ${rel}`,
        }
      }
      if (requiredElf && !(fs.statSync(file).mode & 0o111)) {
        return { ok: false, code: 'crag_v2_elf_invalid', error: `CRAG v2 executable permission is missing: ${rel}` }
      }
    }
  }
  let verifiedExternalClaudeBin = null
  try {
    const auth = manifest.authorization
    const payload = manifest.payload
    const pem = fs.readFileSync(path.join(dir, 'crag-license-public.pem'), 'utf8')
    if (!/^-----BEGIN PUBLIC KEY-----\s+[A-Za-z0-9+/=\r\n]+-----END PUBLIC KEY-----\s*$/.test(pem))
      throw new Error('public_key')
    const pub = crypto.createPublicKey(pem)
    const raw = pub.export({ format: 'der', type: 'spki' }).subarray(-32)
    if (
      pub.asymmetricKeyType !== 'ed25519' ||
      auth?.scheme !== 'ed25519-x25519-v1' ||
      auth.product !== 'crag-v2' ||
      !decodeLicenseBytes(auth.public_key, 32).equals(raw) ||
      auth.public_key_id !== crypto.createHash('sha256').update(raw).digest('hex') ||
      payload?.path !== 'crag-v2.payload.enc' ||
      payload.format !== 'CRAGV2E1' ||
      payload.algorithm !== 'aes-256-gcm' ||
      ![payload.key_id, payload.plaintext_sha256, payload.ciphertext_sha256].every(
        (value) => typeof value === 'string' && /^[a-f0-9]{64}$/.test(value),
      ) ||
      payload.ciphertext_sha256 !== manifest.sha256[payload.path]
    )
      throw new Error('metadata')
    if (expectedIssuerPublicKeyId && auth.public_key_id !== expectedIssuerPublicKeyId) {
      return {
        ok: false,
        code: 'crag_v2_identity_mismatch',
        error: 'CRAG v2 issuer public key id does not match expected identity',
      }
    }
    if (expectedPayloadKeyId && payload.key_id !== expectedPayloadKeyId) {
      return {
        ok: false,
        code: 'crag_v2_identity_mismatch',
        error: 'CRAG v2 payload key id does not match expected identity',
      }
    }
    // Header only: the member loop above already hashed it against the manifest.
    const { head, size } = memberDigest(path.join(dir, payload.path))
    if (size <= 36 || head.subarray(0, 8).toString('ascii') !== 'CRAGV2E1') throw new Error('payload')
    const signed = {
      product: 'crag-v2',
      format: payload.format,
      algorithm: payload.algorithm,
      key_id: payload.key_id,
      plaintext_sha256: payload.plaintext_sha256,
      ciphertext_sha256: payload.ciphertext_sha256,
    }
    if (
      !crypto.verify(
        null,
        Buffer.concat([Buffer.from('CRAG-PAYLOAD-V1\0'), Buffer.from(JSON.stringify(signed))]),
        pub,
        decodeLicenseBytes(payload.signature, 64),
      )
    )
      throw new Error('payload_signature')
    const official = manifest.officialClaude
    if (official && typeof official === 'object') {
      if (official.bundled !== undefined && official.bundled !== true && !unbundledOfficial) {
        throw new Error('official_claude_unbundled')
      }
      if (unbundledOfficial) {
        if (typeof official.sha256 !== 'string' || !/^[a-f0-9]{64}$/.test(official.sha256)) {
          throw new Error('official_claude_sha256')
        }
        if (typeof official.signature !== 'string' || !official.signature) {
          throw new Error('official_claude_signature')
        }
        const signedOfficial = {
          product: 'crag-v2',
          arch: manifest.arch,
          version: claude.version,
          path: claude.path,
          sha256: official.sha256,
        }
        if (
          !crypto.verify(
            null,
            Buffer.concat([Buffer.from('CRAG-OFFICIAL-CLAUDE-V1\0'), Buffer.from(JSON.stringify(signedOfficial))]),
            pub,
            decodeLicenseBytes(official.signature, 64),
          )
        ) {
          throw new Error('official_claude_signature')
        }
        const storeRoot = resolveHostSharedStoreDir('', { sharedClaudeStoreRoot })
        if (!storeRoot) {
          return {
            ok: false,
            code: 'crag_v2_shared_store_missing',
            error: 'CRAG v2 unbundled officialClaude requires a configured read-only shared store root',
          }
        }
        const versionsPrefix = path.join(storeRoot, 'claude', 'versions')
        const candidateBin = externalClaudeBin || path.join(versionsPrefix, claude.version, 'claude')
        const pathCheck = validateReadOnlyNoFollowPath(candidateBin, versionsPrefix, {
          requireExecutable: true,
          requireNotWritable: requireReadOnlyExternal,
        })
        if (!pathCheck.ok) {
          return { ok: false, code: pathCheck.code, error: pathCheck.error }
        }
        const { digest: extDigest, head: extHead, size: extSize } = memberDigest(pathCheck.path)
        if (
          extSize < 64 ||
          extHead.length < 64 ||
          extHead.readUInt32BE(0) !== 0x7f454c46 ||
          extHead[4] !== 2 ||
          extHead[5] !== 1 ||
          extHead[6] !== 1 ||
          ![2, 3].includes(extHead.readUInt16LE(16))
        ) {
          return {
            ok: false,
            code: 'crag_v2_elf_invalid',
            error: `CRAG v2 shared store official Claude must be a Linux ELF64 executable: ${pathCheck.path}`,
          }
        }
        if (extHead.readUInt16LE(18) !== (manifest.arch === 'amd64' ? 62 : 183)) {
          return {
            ok: false,
            code: 'crag_v2_arch_mismatch',
            error: `CRAG v2 shared store official Claude arch does not match ${manifest.arch}`,
          }
        }
        if (extDigest !== official.sha256) {
          return {
            ok: false,
            code: 'crag_v2_hash_mismatch',
            error: `CRAG v2 shared store official Claude SHA-256 mismatch: ${pathCheck.path}`,
          }
        }
        verifiedExternalClaudeBin = pathCheck.path
      } else {
        const expectedSha = manifest.sha256[claude.path]
        const signedBundle = v6 || targetArch === 'arm64' || official.bundled === true
        if (signedBundle || official.sha256 !== undefined || official.signature !== undefined) {
          if (signedBundle && official.sha256 === undefined && official.signature === undefined) {
            throw new Error('official_claude_unsigned')
          }
          if (
            typeof official.sha256 !== 'string' ||
            !/^[a-f0-9]{64}$/.test(official.sha256) ||
            official.sha256 !== expectedSha
          ) {
            throw new Error('official_claude_sha256')
          }
          if (official.signature == null || typeof official.signature !== 'string') {
            throw new Error('official_claude_signature')
          }
          const signedOfficial = {
            product: 'crag-v2',
            arch: manifest.arch,
            version: claude.version,
            path: claude.path,
            sha256: expectedSha,
          }
          if (
            !crypto.verify(
              null,
              Buffer.concat([Buffer.from('CRAG-OFFICIAL-CLAUDE-V1\0'), Buffer.from(JSON.stringify(signedOfficial))]),
              pub,
              decodeLicenseBytes(official.signature, 64),
            )
          )
            throw new Error('official_claude_signature')
        }
      }
    }
  } catch (err) {
    const reason = typeof err?.message === 'string' && err.message ? err.message : 'authorization_invalid'
    return {
      ok: false,
      code: 'crag_v2_manifest_invalid',
      reason,
      error: 'CRAG v2 encrypted package authorization is invalid',
    }
  }
  return {
    ok: true,
    manifest,
    claudePath: claude.path,
    claudeVersion: claude.version,
    bundledClaude: !unbundledOfficial,
    ...(verifiedExternalClaudeBin ? { externalClaudeBin: verifiedExternalClaudeBin } : {}),
  }
}

export function retainedClaudePath(rel, currentPath = '') {
  const relStr = String(rel || '')
  const slash = relStr.indexOf('/')
  if (slash <= 0) return false
  const top = relStr.slice(0, slash)
  if (!CRAG_CLAUDE_DIR_RE.test(top)) return false
  const current = String(currentPath || '').split('/')[0]
  return !current || top !== current
}

function restoreDirectoryContents(backup, dest) {
  for (const name of fs.readdirSync(dest)) fs.rmSync(path.join(dest, name), { recursive: true, force: true })
  for (const name of fs.readdirSync(backup)) {
    fs.cpSync(path.join(backup, name), path.join(dest, name), { recursive: true, dereference: false })
  }
}

export function linkOrCopyCragFile(src, dest) {
  try {
    fs.linkSync(src, dest)
    return true
  } catch {
    fs.copyFileSync(src, dest)
    return false
  }
}

function backupCragTree(src, dest) {
  const stat = fs.lstatSync(src)
  if (stat.isFile()) {
    linkOrCopyCragFile(src, dest)
    return
  }
  if (!stat.isDirectory()) {
    fs.cpSync(src, dest, { dereference: false })
    return
  }
  fs.mkdirSync(dest)
  for (const name of fs.readdirSync(src)) backupCragTree(path.join(src, name), path.join(dest, name))
}

export function stageCragV2Tree(src, dest, verifyOpts = {}) {
  if (fs.lstatSync(dest, { throwIfNoEntry: false })) {
    const source = verifyCragV2Tree(src, verifyOpts)
    if (!source.ok) return source
    const delta = publishCragV2Delta(src, dest, source.manifest, verifyOpts)
    if (delta) return delta
  }

  const parent = path.dirname(dest)
  const staging = fs.mkdtempSync(path.join(parent, `.${path.basename(dest)}.new-`))
  let backup = ''
  try {
    fs.cpSync(src, staging, {
      recursive: true,
      dereference: false,
      mode: fs.constants.COPYFILE_FICLONE,
      filter: () => true,
    })
    // mkdtemp is 0700. The slot user is not root, so it cannot exec the bootstrap inside it.
    fs.chmodSync(staging, 0o755)
    const verified = verifyCragV2Tree(staging, verifyOpts)
    if (!verified.ok) {
      fs.rmSync(staging, { recursive: true, force: true })
      return verified
    }
    let had = false
    try {
      fs.lstatSync(dest)
      had = true
    } catch (error) {
      if (error?.code !== 'ENOENT') throw error
    }
    if (!had) fs.renameSync(staging, dest)
    else {
      backup = `${staging}.bak`
      try {
        backupCragTree(dest, backup)
      } catch (error) {
        fs.rmSync(backup, { recursive: true, force: true })
        throw error
      }
      try {
        publishCragTree(staging, dest, verified.claudePath)
        const published = verifyCragV2Tree(dest, { ...verifyOpts, allowPreviousClaude: true })
        if (!published.ok) throw Object.assign(new Error(published.error), { code: published.code })
      } catch (error) {
        restoreDirectoryContents(backup, dest)
        fs.rmSync(backup, { recursive: true, force: true })
        backup = ''
        throw error
      }
      fs.rmSync(staging, { recursive: true, force: true })
    }
  } catch (error) {
    fs.rmSync(staging, { recursive: true, force: true })
    return {
      ok: false,
      code: error?.code?.startsWith('crag_v2_') ? error.code : 'crag_v2_stage_failed',
      error: String(error?.message || error),
    }
  }
  return {
    ok: true,
    rollback() {
      if (!backup) return
      restoreDirectoryContents(backup, dest)
      fs.rmSync(backup, { recursive: true, force: true })
      backup = ''
    },
    commit() {
      if (backup) fs.rmSync(backup, { recursive: true, force: true })
      backup = ''
    },
  }
}

function activeClaudeDirOfTree(dir) {
  try {
    const manifest = JSON.parse(fs.readFileSync(path.join(dir, 'manifest.json'), 'utf8'))
    return resolveManifestClaudePath(manifest)?.dir || ''
  } catch {
    return ''
  }
}

function cragTreeRemovals(dest, next, nextClaudePath) {
  if (!fs.lstatSync(dest).isDirectory()) throw new Error('CRAG v2 destination is not a directory')
  const listed = listCragV2Files(dest)
  if (!Array.isArray(listed)) throw new Error(listed.error)
  const prevDir = activeClaudeDirOfTree(dest)
  const nextDir = String(nextClaudePath || '').split('/')[0]
  const upgradedVersion = Boolean(prevDir && nextDir && prevDir !== nextDir)
  const obsoleteDirs = new Set()
  if (upgradedVersion) {
    for (const entry of fs.readdirSync(dest, { withFileTypes: true })) {
      if (
        entry.isDirectory() &&
        CRAG_CLAUDE_DIR_RE.test(entry.name) &&
        entry.name !== nextDir &&
        entry.name !== prevDir
      ) {
        obsoleteDirs.add(entry.name)
      }
    }
  }
  const files = listed.filter((rel) => {
    if (next.has(rel) || obsoleteDirs.has(rel.split('/')[0])) return false
    return !retainedClaudePath(rel, nextClaudePath)
  })
  return { files, obsoleteDirs }
}

function publishCragTree(src, dest, nextClaudePath = '') {
  const next = new Set(listCragV2Files(src))
  const { files, obsoleteDirs } = cragTreeRemovals(dest, next, nextClaudePath)
  for (const rel of next) replaceFile(path.join(src, rel), path.join(dest, rel))
  for (const rel of files) fs.rmSync(path.join(dest, rel), { force: true })
  for (const rel of obsoleteDirs) fs.rmSync(path.join(dest, rel), { recursive: true, force: true })
}

export function publishCragV2Delta(src, dest, manifest, verifyOpts = {}) {
  const liveOpts = { ...verifyOpts, allowPreviousClaude: true }
  const current = verifyCragV2Tree(dest, liveOpts)
  if (!current.ok) return null
  let staging = ''
  let backup = ''
  const applied = []
  const createdDirs = []
  const commit = () => {
    if (backup) fs.rmSync(backup, { recursive: true, force: true })
    backup = ''
  }
  const rollback = () => {
    if (!backup) return
    while (applied.length) {
      const { rel, existed } = applied.at(-1)
      const file = path.join(dest, rel)
      if (existed) fs.renameSync(path.join(backup, rel), file)
      else fs.rmSync(file, { force: true })
      applied.pop()
    }
    while (createdDirs.length) {
      fs.rmdirSync(createdDirs.at(-1))
      createdDirs.pop()
    }
    commit()
  }
  const ensureLiveDir = (dir) => {
    const stat = fs.lstatSync(dir, { throwIfNoEntry: false })
    if (stat?.isDirectory()) return
    if (stat) throw new Error('CRAG v2 destination parent is not a directory')
    ensureLiveDir(path.dirname(dir))
    fs.mkdirSync(dir)
    createdDirs.push(dir)
  }
  try {
    if (!fs.lstatSync(src).isDirectory()) throw new Error('CRAG v2 source is not a directory')
    const listed = listCragV2Files(src)
    if (!Array.isArray(listed)) return listed
    const available = new Set(listed)
    if (!available.has('manifest.json')) throw new Error('CRAG v2 source manifest is missing')
    const manifestBytes = fs.readFileSync(path.join(src, 'manifest.json'))
    if (JSON.stringify(JSON.parse(manifestBytes)) !== JSON.stringify(manifest)) {
      throw new Error('CRAG v2 source manifest changed before publication')
    }
    const manifestSha = crypto.createHash('sha256').update(manifestBytes).digest('hex')
    const nextClaudePath = resolveManifestClaudePath(manifest)?.path
    const next = new Set([...listed, ...Object.keys(manifest.sha256)])
    const write = [...next].filter((rel) => rel !== 'manifest.json')
    write.push('manifest.json')
    const changed = new Map()
    for (const rel of write) {
      if (!safeCragMemberPath(rel)) throw new Error('CRAG v2 manifest path is unsafe')
      const live = path.join(dest, rel)
      const memberSha = Object.hasOwn(manifest.sha256, rel) ? manifest.sha256[rel] : null
      if (
        memberSha &&
        current.manifest.sha256[rel] === memberSha &&
        fs.lstatSync(live, { throwIfNoEntry: false })?.isFile()
      )
        continue
      if (!available.has(rel)) {
        return { ok: false, code: 'crag_v2_hash_mismatch', error: `CRAG v2 package missing ${rel}` }
      }
      const source = path.join(src, rel)
      if (
        !memberSha &&
        rel !== 'manifest.json' &&
        !(verifyOpts.allowPreviousClaude && retainedClaudePath(rel, nextClaudePath))
      ) {
        return { ok: false, code: 'crag_v2_hash_mismatch', error: `CRAG v2 package has unlisted file ${rel}` }
      }
      if (!memberSha && filesEqual(source, live)) continue
      changed.set(rel, rel === 'manifest.json' ? manifestSha : (memberSha ?? memberDigest(source).digest))
    }

    const copyPaths = new Set([''])
    for (const rel of changed.keys()) {
      let current = rel
      while (!copyPaths.has(current)) {
        copyPaths.add(current)
        current = path.posix.dirname(current)
        if (current === '.') break
      }
    }
    staging = fs.mkdtempSync(path.join(path.dirname(dest), `.${path.basename(dest)}.new-`))
    fs.cpSync(src, staging, {
      recursive: true,
      dereference: false,
      mode: fs.constants.COPYFILE_FICLONE,
      filter: (source) => copyPaths.has(path.relative(src, source).split(path.sep).join('/')),
    })
    for (const [rel, expected] of changed) {
      const staged = path.join(staging, rel)
      const stat = fs.lstatSync(staged)
      if (!stat.isFile() || !cragV2MemberMatches(staged, expected)) {
        return { ok: false, code: 'crag_v2_hash_mismatch', error: `CRAG v2 hash mismatch: ${rel}` }
      }
      if ((stat.mode & 0o7777) !== 0o755) fs.chmodSync(staged, 0o755)
    }

    const { files, obsoleteDirs } = cragTreeRemovals(dest, next, nextClaudePath)
    backup = `${staging}.bak`
    fs.mkdirSync(backup)
    const saved = new Set()
    for (const rel of [...changed.keys(), ...files]) {
      const live = path.join(dest, rel)
      const stat = fs.lstatSync(live, { throwIfNoEntry: false })
      if (!stat) continue
      if (!stat.isFile()) throw new Error(`CRAG v2 destination member is not a file: ${rel}`)
      const out = path.join(backup, rel)
      fs.mkdirSync(path.dirname(out), { recursive: true })
      if (!linkOrCopyCragFile(live, out) && !cragV2MemberMatches(out, memberDigest(live).digest)) {
        throw new Error(`CRAG v2 undo copy failed verification: ${rel}`)
      }
      saved.add(rel)
    }
    for (const rel of obsoleteDirs) {
      fs.renameSync(path.join(dest, rel), path.join(backup, rel))
      applied.push({ rel, existed: true })
    }
    for (const rel of files) {
      fs.rmSync(path.join(dest, rel), { force: true })
      applied.push({ rel, existed: saved.has(rel) })
    }
    for (const rel of changed.keys()) {
      const live = path.join(dest, rel)
      ensureLiveDir(path.dirname(live))
      fs.renameSync(path.join(staging, rel), live)
      applied.push({ rel, existed: saved.has(rel) })
    }
    if (!cragV2MemberMatches(path.join(dest, 'manifest.json'), manifestSha)) {
      throw Object.assign(new Error('CRAG v2 published manifest changed'), { code: 'crag_v2_hash_mismatch' })
    }
    const published = verifyCragV2Tree(dest, liveOpts)
    if (!published.ok) throw Object.assign(new Error(published.error), { code: published.code })
    return { ok: true, rollback, commit }
  } catch (error) {
    try {
      rollback()
    } catch {
      return { ok: false, code: 'crag_v2_stage_failed', error: 'CRAG v2 publication failed; undo backup retained' }
    }
    return {
      ok: false,
      code: error?.code?.startsWith('crag_v2_') ? error.code : 'crag_v2_stage_failed',
      error: String(error?.message || error),
    }
  } finally {
    if (staging) fs.rmSync(staging, { recursive: true, force: true })
  }
}

const SAFE_STORE_CRAG_VERSION_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/
const SHARED_STORE_CRAG_SYMLINK_RE = /^versions\/([A-Za-z0-9][A-Za-z0-9._-]{0,127})$/
const SHARED_STORE_CLAUDE_SYMLINK_RE = /^versions\/(\d+\.\d+\.\d+(?:-[A-Za-z0-9.]+)?)\/claude$/
const DEFAULT_STORE_CRAG_RETAIN = 3

function readSharedStoreCragSymlink(linkPath) {
  try {
    const st = fs.lstatSync(linkPath)
    if (!st.isSymbolicLink()) return ''
    const raw = fs.readlinkSync(linkPath).replaceAll('\\', '/')
    const match = SHARED_STORE_CRAG_SYMLINK_RE.exec(raw)
    return match ? `versions/${match[1]}` : ''
  } catch {
    return ''
  }
}

function readSharedStoreClaudeSymlink(linkPath) {
  try {
    const st = fs.lstatSync(linkPath)
    if (!st.isSymbolicLink()) return ''
    const raw = fs.readlinkSync(linkPath).replaceAll('\\', '/')
    const match = SHARED_STORE_CLAUDE_SYMLINK_RE.exec(raw)
    return match ? `versions/${match[1]}/claude` : ''
  } catch {
    return ''
  }
}

function sha256FileHex(filePath) {
  try {
    return crypto.createHash('sha256').update(fs.readFileSync(filePath)).digest('hex')
  } catch {
    return ''
  }
}

/**
 * Safely resolve `<storeRoot>/claude/current` to a verified real executable path
 * under `<storeRoot>/claude/versions/<ver>/claude`.
 */
export function resolveSharedStoreClaudeCurrentBin(storeRoot) {
  if (!storeRoot || typeof storeRoot !== 'string') return ''
  const claudeDir = path.join(storeRoot, 'claude')
  const currentLink = path.join(claudeDir, 'current')
  const rel = readSharedStoreClaudeSymlink(currentLink)
  if (!rel) return ''
  const versionsDir = path.join(claudeDir, 'versions')
  const target = path.join(claudeDir, rel)
  const check = validateReadOnlyNoFollowPath(target, versionsDir, {
    requireExecutable: true,
    requireNotWritable: process.platform !== 'win32',
  })
  return check.ok ? check.path : ''
}

function expectedOfficialClaudeSha256(verified, srcDir = '') {
  const fromOfficial = String(verified?.manifest?.officialClaude?.sha256 || '').trim()
  if (/^[a-f0-9]{64}$/.test(fromOfficial)) return fromOfficial
  const fromManifest = String(verified?.manifest?.sha256?.[verified?.claudePath] || '').trim()
  if (/^[a-f0-9]{64}$/.test(fromManifest)) return fromManifest
  if (verified?.bundledClaude && srcDir && verified?.claudePath) {
    return sha256FileHex(path.join(srcDir, verified.claudePath))
  }
  return ''
}

function sharedStoreClaudeMatches(storeRoot, verified, srcDir = '') {
  const claudeVersion = String(verified?.claudeVersion || '').trim()
  if (!storeRoot || !CRAG_CLAUDE_SEMVER_RE.test(claudeVersion)) return false
  const claudeDir = path.join(storeRoot, 'claude')
  const versionsDir = path.join(claudeDir, 'versions')
  const currentLink = path.join(claudeDir, 'current')
  const targetRel = `versions/${claudeVersion}/claude`
  if (readSharedStoreClaudeSymlink(currentLink) !== targetRel) return false
  const targetBin = path.join(versionsDir, claudeVersion, 'claude')
  const check = validateReadOnlyNoFollowPath(targetBin, versionsDir, {
    requireExecutable: true,
    requireNotWritable: process.platform !== 'win32',
  })
  if (!check.ok) return false
  const expectedSha = expectedOfficialClaudeSha256(verified, srcDir)
  if (expectedSha) return sha256FileHex(check.path) === expectedSha
  if (verified?.bundledClaude && srcDir && verified?.claudePath) {
    return filesEqual(path.join(srcDir, verified.claudePath), check.path)
  }
  return true
}

function listActiveSharedStoreClaudeLocks(locksDir) {
  const active = new Set()
  if (!fs.existsSync(locksDir)) return active
  for (const name of fs.readdirSync(locksDir)) {
    if (!name.endsWith('.lock')) continue
    const full = path.join(locksDir, name)
    try {
      const parsed = JSON.parse(fs.readFileSync(full, 'utf8'))
      const pid = Number(parsed?.pid)
      const version = String(parsed?.version || '')
      if (!CRAG_CLAUDE_SEMVER_RE.test(version) || !Number.isInteger(pid) || pid <= 0) continue
      try {
        process.kill(pid, 0)
        active.add(version)
      } catch (err) {
        if (err?.code === 'EPERM') active.add(version)
      }
    } catch {}
  }
  return active
}

function pruneSharedStoreClaudeVersions(claudeDir, protectedVersions, retainCount = DEFAULT_STORE_CRAG_RETAIN) {
  const versionsDir = path.join(claudeDir, 'versions')
  const keepTotal = Math.max(2, Number(retainCount) || DEFAULT_STORE_CRAG_RETAIN)
  let entries
  try {
    entries = fs.readdirSync(versionsDir, { withFileTypes: true })
  } catch {
    return
  }
  const locked = listActiveSharedStoreClaudeLocks(path.join(claudeDir, 'locks'))
  const protectedSet = new Set([...protectedVersions, ...locked])
  const rows = []
  for (const entry of entries) {
    if (!entry.isDirectory() || !CRAG_CLAUDE_SEMVER_RE.test(entry.name)) continue
    const full = path.join(versionsDir, entry.name)
    try {
      const st = fs.lstatSync(full)
      if (st.isSymbolicLink() || !st.isDirectory()) continue
      rows.push({ name: entry.name, dir: full, mtimeMs: st.mtimeMs })
    } catch {}
  }
  rows.sort((a, b) => b.mtimeMs - a.mtimeMs)
  let kept = 0
  for (const row of rows) {
    if (protectedSet.has(row.name)) kept += 1
  }
  let extraKept = 0
  const extraLimit = Math.max(0, keepTotal - kept)
  for (const row of rows) {
    if (protectedSet.has(row.name)) continue
    if (extraKept < extraLimit) {
      extraKept += 1
      continue
    }
    try {
      const binPath = path.join(row.dir, 'claude')
      if (process.platform !== 'win32' && fs.lstatSync(binPath, { throwIfNoEntry: false })?.isFile()) {
        fs.chmodSync(binPath, 0o600)
      }
      fs.rmSync(row.dir, { recursive: true, force: true })
    } catch {}
  }
}

/**
 * Atomically sync the verified CRAG package's official Claude Code binary into
 * `<storeHost>/claude/versions/<claudeVersion>/claude` (0555) and flip relative
 * symlinks `<storeHost>/claude/{current,previous}` without mutating in-use inodes.
 */
function syncSharedStoreClaude(storeHost, srcDir, verified, { retainCount = DEFAULT_STORE_CRAG_RETAIN } = {}) {
  const claudeVersion = String(verified?.claudeVersion || '').trim()
  if (!CRAG_CLAUDE_SEMVER_RE.test(claudeVersion)) {
    return {
      ok: false,
      code: 'crag_v2_store_claude_sync_failed',
      error: `invalid official Claude version in CRAG manifest: ${claudeVersion || '(empty)'}`,
    }
  }
  const claudeDir = path.join(storeHost, 'claude')
  const versionsDir = path.join(claudeDir, 'versions')
  const currentLink = path.join(claudeDir, 'current')
  const previousLink = path.join(claudeDir, 'previous')
  const targetRel = `versions/${claudeVersion}/claude`
  const targetDir = path.join(versionsDir, claudeVersion)
  const targetBin = path.join(targetDir, 'claude')
  const expectedSha = expectedOfficialClaudeSha256(verified, srcDir)

  if (sharedStoreClaudeMatches(storeHost, verified, srcDir)) {
    return {
      ok: true,
      changed: false,
      version: claudeVersion,
      target: targetRel,
      previous: readSharedStoreClaudeSymlink(previousLink) || null,
      binaryPath: targetBin,
      sha256: expectedSha,
    }
  }

  let tmpBin = ''
  try {
    fs.mkdirSync(versionsDir, { recursive: true, mode: 0o755 })
    if (process.platform !== 'win32') {
      fs.chmodSync(claudeDir, 0o755)
      fs.chmodSync(versionsDir, 0o755)
    }

    const existingCheck = validateReadOnlyNoFollowPath(targetBin, versionsDir, {
      requireExecutable: true,
      requireNotWritable: process.platform !== 'win32',
    })
    const existingMatches =
      existingCheck.ok &&
      (expectedSha
        ? sha256FileHex(existingCheck.path) === expectedSha
        : verified.bundledClaude && filesEqual(path.join(srcDir, verified.claudePath), existingCheck.path))

    if (!existingMatches) {
      if (!verified.bundledClaude) {
        return {
          ok: false,
          code: 'crag_v2_store_claude_sync_failed',
          error: `unbundled shared store Claude binary missing or mismatched: ${targetBin}`,
        }
      }
      const srcClaude = path.join(srcDir, verified.claudePath)
      fs.mkdirSync(targetDir, { recursive: true, mode: 0o755 })
      if (process.platform !== 'win32') fs.chmodSync(targetDir, 0o755)
      tmpBin = path.join(targetDir, `.claude.tmp-${crypto.randomBytes(6).toString('hex')}`)
      fs.copyFileSync(srcClaude, tmpBin, fs.constants.COPYFILE_EXCL)
      if (process.platform !== 'win32') fs.chmodSync(tmpBin, 0o555)
      fs.renameSync(tmpBin, targetBin)
      tmpBin = ''
      if (process.platform !== 'win32') fs.chmodSync(targetBin, 0o555)

      const postCheck = validateReadOnlyNoFollowPath(targetBin, versionsDir, {
        requireExecutable: true,
        requireNotWritable: process.platform !== 'win32',
      })
      if (!postCheck.ok || (expectedSha && sha256FileHex(postCheck.path) !== expectedSha)) {
        return {
          ok: false,
          code: 'crag_v2_store_claude_sync_failed',
          error: `synced shared store Claude binary failed verification: ${targetBin}`,
        }
      }
    }

    const prevRel = readSharedStoreClaudeSymlink(currentLink)
    const existingCurrent = fs.lstatSync(currentLink, { throwIfNoEntry: false })
    if (existingCurrent && !existingCurrent.isSymbolicLink()) {
      if (existingCurrent.isDirectory()) {
        fs.renameSync(currentLink, path.join(versionsDir, `legacy-${crypto.randomBytes(4).toString('hex')}`))
      } else {
        fs.rmSync(currentLink, { force: true })
      }
    }
    if (prevRel && prevRel !== targetRel) {
      atomicReplaceRelativeSymlink(previousLink, prevRel)
    }
    atomicReplaceRelativeSymlink(currentLink, targetRel)
  } catch (error) {
    if (tmpBin) {
      try {
        if (process.platform !== 'win32') fs.chmodSync(tmpBin, 0o600)
        fs.rmSync(tmpBin, { force: true })
      } catch {}
    }
    return {
      ok: false,
      code: 'crag_v2_store_claude_sync_failed',
      error: String(error?.message || error),
    }
  }

  const nextPrevious = readSharedStoreClaudeSymlink(previousLink)
  const protectedVersions = new Set([claudeVersion])
  if (nextPrevious) {
    const prevMatch = SHARED_STORE_CLAUDE_SYMLINK_RE.exec(nextPrevious)
    if (prevMatch) protectedVersions.add(prevMatch[1])
  }
  pruneSharedStoreClaudeVersions(claudeDir, protectedVersions, retainCount)

  return {
    ok: true,
    changed: true,
    version: claudeVersion,
    target: targetRel,
    previous: nextPrevious || null,
    binaryPath: targetBin,
    sha256: expectedSha,
  }
}

/**
 * Safely resolve `<storeRoot>/crag/current` to a verified real directory path
 * (never returning a symlink path, which `verifyCragV2Tree` rejects fail-closed).
 */
export function resolveSharedStoreCragCurrentDir(storeRoot) {
  if (!storeRoot || typeof storeRoot !== 'string') return ''
  const cragDir = path.join(storeRoot, 'crag')
  const currentPath = path.join(cragDir, 'current')
  let st
  try {
    st = fs.lstatSync(currentPath)
  } catch {
    return ''
  }
  if (st.isSymbolicLink()) {
    const rel = readSharedStoreCragSymlink(currentPath)
    if (!rel) return ''
    const versionsDir = path.join(cragDir, 'versions')
    try {
      const vSt = fs.lstatSync(versionsDir)
      if (vSt.isSymbolicLink() || !vSt.isDirectory()) return ''
      const target = path.join(versionsDir, rel.slice('versions/'.length))
      const tSt = fs.lstatSync(target)
      return !tSt.isSymbolicLink() && tSt.isDirectory() ? target : ''
    } catch {
      return ''
    }
  }
  return st.isDirectory() ? currentPath : ''
}

function atomicReplaceRelativeSymlink(linkPath, relativeTarget) {
  const dir = path.dirname(linkPath)
  const base = path.basename(linkPath)
  const tmpLink = path.join(dir, `.${base}.next.${crypto.randomBytes(6).toString('hex')}`)
  try {
    fs.symlinkSync(relativeTarget, tmpLink)
    fs.renameSync(tmpLink, linkPath)
  } catch (error) {
    try {
      fs.rmSync(tmpLink, { force: true })
    } catch {}
    throw error
  }
}

function pruneSharedStoreCragVersions(versionsDir, protectedNames, retainCount = DEFAULT_STORE_CRAG_RETAIN) {
  const keepTotal = Math.max(2, Number(retainCount) || DEFAULT_STORE_CRAG_RETAIN)
  let entries
  try {
    entries = fs.readdirSync(versionsDir, { withFileTypes: true })
  } catch {
    return
  }
  const rows = []
  for (const entry of entries) {
    if (!entry.isDirectory() || !SAFE_STORE_CRAG_VERSION_RE.test(entry.name)) continue
    const full = path.join(versionsDir, entry.name)
    try {
      const st = fs.lstatSync(full)
      if (st.isSymbolicLink() || !st.isDirectory()) continue
      rows.push({ name: entry.name, dir: full, mtimeMs: st.mtimeMs })
    } catch {}
  }
  rows.sort((a, b) => b.mtimeMs - a.mtimeMs)
  let kept = 0
  for (const row of rows) {
    if (protectedNames.has(row.name)) {
      kept += 1
      continue
    }
  }
  let extraKept = 0
  const extraLimit = Math.max(0, keepTotal - kept)
  for (const row of rows) {
    if (protectedNames.has(row.name)) continue
    if (extraKept < extraLimit) {
      extraKept += 1
      continue
    }
    try {
      fs.rmSync(row.dir, { recursive: true, force: true })
    } catch {}
  }
}

export function sharedStoreCragWouldChange(src, storeRoot, arch = cragV2Arch(), verifyOpts = {}) {
  if (!src || !storeRoot) return false
  const currentLink = path.join(storeRoot, 'crag', 'current')
  const rel = readSharedStoreCragSymlink(currentLink)
  if (!rel) return true
  const currentDir = resolveSharedStoreCragCurrentDir(storeRoot)
  if (!currentDir) return true
  if (!filesEqual(path.join(src, 'manifest.json'), path.join(currentDir, 'manifest.json'))) return true
  const verified = verifyCragV2Tree(currentDir, { arch, allowPreviousClaude: true, ...verifyOpts })
  if (verified.ok !== true) return true
  return !sharedStoreClaudeMatches(storeRoot, verified, src)
}

/**
 * Atomically sync the active verified CRAG v2 package into `<storeHost>/crag/versions/<version>`
 * and its paired official Claude Code binary into `<storeHost>/claude/versions/<claudeVersion>/claude`,
 * switching relative symlinks `current` / `previous` while preserving immutable version directories
 * so running custom-erofs KVM and Docker guests stay intact.
 */
export function syncSharedStoreCrag(
  projectRoot,
  {
    sharedStoreHostDir = '',
    arch = cragTargetArch(projectRoot),
    srcDir = '',
    allowUnbundledStore = true,
    allowPreviousClaude = false,
    requireStore = false,
    createIfMissing = false,
    retainCount = DEFAULT_STORE_CRAG_RETAIN,
  } = {},
) {
  const storeHost = resolveHostSharedStoreDir(projectRoot, { sharedStoreHostDir, storeArch: arch })
  if (!storeHost) {
    if (requireStore) {
      return { ok: false, code: 'shared_store_missing', error: 'shared store root directory is missing' }
    }
    return { ok: true, skipped: true, changed: false, dir: '', version: '' }
  }
  const storeStat = fs.lstatSync(storeHost, { throwIfNoEntry: false })
  if (storeStat?.isSymbolicLink()) {
    const code = arch === 'arm64' ? 'shared_store_arch_mismatch' : 'shared_store_symlink_rejected'
    return { ok: false, code, error: 'Invalid shared store root' }
  }
  const storeExists = !!storeStat
  if (!storeExists && !createIfMissing) {
    if (requireStore) {
      return { ok: false, code: 'shared_store_missing', error: 'shared store root directory is missing' }
    }
    return { ok: true, skipped: true, changed: false, dir: '', version: '' }
  }
  let src = String(srcDir || '').trim()
  if (!src) {
    try {
      src = cragV2PackageRoot(projectRoot, arch)
    } catch (error) {
      return { ok: false, code: error.code || 'kernel_cache_invalid', error: error.message }
    }
  }
  if (!src) return missingCragPackageResult(projectRoot, arch)

  const verifyOpts = {
    arch,
    allowUnbundledStore,
    sharedClaudeStoreRoot: storeHost,
  }
  const verified = verifyCragV2Tree(src, { ...verifyOpts, allowPreviousClaude })
  if (!verified.ok) return verified

  const srcManifestPath = path.join(src, 'manifest.json')
  const manifestSha = crypto.createHash('sha256').update(fs.readFileSync(srcManifestPath)).digest('hex')
  const rawVer = String(verified.manifest?.software_version || verified.manifest?.version || 'v2').trim()
  const baseVersion = SAFE_STORE_CRAG_VERSION_RE.test(rawVer) ? rawVer : 'v2'
  const sha8 = manifestSha.slice(0, 8)
  const candidates = [baseVersion, `${baseVersion}-${sha8}`]
  try {
    if (arch === 'arm64') checkSharedStorePath(path.dirname(storeHost), ['arm64'])
    checkSharedStorePath(storeHost, ['claude', 'versions', verified.claudeVersion], 'claude')
  } catch (error) {
    return { ok: false, code: error.code || 'crag_v2_store_claude_sync_failed', error: String(error.message) }
  }
  try {
    for (const candidate of candidates) checkSharedStorePath(storeHost, ['crag', 'versions', candidate])
    if (!storeExists && createIfMissing) {
      fs.mkdirSync(storeHost, { recursive: true, mode: 0o755 })
      if (process.platform !== 'win32') fs.chmodSync(storeHost, 0o755)
    }
  } catch (error) {
    return { ok: false, code: error.code || 'crag_v2_store_sync_failed', error: String(error?.message || error) }
  }

  const claudeSync = syncSharedStoreClaude(storeHost, src, verified, { retainCount })
  if (!claudeSync.ok) return claudeSync

  const cragDir = path.join(storeHost, 'crag')
  const versionsDir = path.join(cragDir, 'versions')
  const currentLink = path.join(cragDir, 'current')
  const previousLink = path.join(cragDir, 'previous')

  const prevRel = readSharedStoreCragSymlink(currentLink)
  const curDir = resolveSharedStoreCragCurrentDir(storeHost)
  if (
    prevRel &&
    curDir &&
    filesEqual(srcManifestPath, path.join(curDir, 'manifest.json')) &&
    verifyCragV2Tree(curDir, { ...verifyOpts, allowPreviousClaude: true }).ok === true
  ) {
    return {
      ok: true,
      changed: claudeSync.changed === true,
      crag_changed: false,
      claude_changed: claudeSync.changed === true,
      claude_version: claudeSync.version,
      claude_target: claudeSync.target,
      claude_previous: claudeSync.previous,
      dir: curDir,
      currentLink,
      target: prevRel,
      previous: readSharedStoreCragSymlink(previousLink) || null,
      version: prevRel.slice('versions/'.length),
      manifest_sha256: manifestSha,
    }
  }

  const matchesVerifiedDir = (dir) => {
    try {
      const st = fs.lstatSync(dir)
      if (st.isSymbolicLink() || !st.isDirectory()) return false
    } catch {
      return false
    }
    return filesEqual(srcManifestPath, path.join(dir, 'manifest.json')) && verifyCragV2Tree(dir, verifyOpts).ok === true
  }

  let targetName = ''
  let reuseExisting = false
  try {
    for (const candidate of candidates) {
      if (matchesVerifiedDir(path.join(versionsDir, candidate))) {
        targetName = candidate
        reuseExisting = true
        break
      }
    }
    if (!targetName) {
      for (const candidate of candidates) {
        if (!fs.lstatSync(path.join(versionsDir, candidate), { throwIfNoEntry: false })) {
          targetName = candidate
          break
        }
      }
    }
    if (!targetName) {
      targetName = `${baseVersion}-${sha8}-${crypto.randomBytes(3).toString('hex')}`
    }
  } catch (error) {
    return { ok: false, code: 'crag_v2_store_sync_failed', error: String(error?.message || error) }
  }

  const targetDir = path.join(versionsDir, targetName)
  if (!reuseExisting) {
    let staging = ''
    try {
      fs.mkdirSync(versionsDir, { recursive: true, mode: 0o755 })
      if (process.platform !== 'win32') {
        fs.chmodSync(cragDir, 0o755)
        fs.chmodSync(versionsDir, 0o755)
      }
      const listed = ['manifest.json', ...Object.keys(verified.manifest.sha256)]
      staging = fs.mkdtempSync(path.join(versionsDir, `.${targetName}.tmp-`))
      if (process.platform !== 'win32') fs.chmodSync(staging, 0o755)
      const createdDirs = new Set([staging])
      for (const rel of listed) {
        const srcFile = path.join(src, rel)
        const dstFile = path.join(staging, rel)
        const parent = path.dirname(dstFile)
        if (!createdDirs.has(parent)) {
          fs.mkdirSync(parent, { recursive: true, mode: 0o755 })
          if (process.platform !== 'win32') {
            let cur = parent
            while (cur.startsWith(staging) && !createdDirs.has(cur)) {
              fs.chmodSync(cur, 0o755)
              createdDirs.add(cur)
              cur = path.dirname(cur)
            }
          } else {
            createdDirs.add(parent)
          }
        }
        fs.copyFileSync(srcFile, dstFile)
        if (process.platform !== 'win32') {
          const isExec = rel === CRAG_V2_ENTRY || (verified.bundledClaude && rel === verified.claudePath)
          fs.chmodSync(dstFile, isExec ? 0o555 : 0o444)
        }
      }
      const stagedCheck = verifyCragV2Tree(staging, verifyOpts)
      if (!stagedCheck.ok) {
        fs.rmSync(staging, { recursive: true, force: true })
        return stagedCheck
      }
      try {
        fs.renameSync(staging, targetDir)
        staging = ''
      } catch (error) {
        if ((error?.code === 'EEXIST' || error?.code === 'ENOTEMPTY') && matchesVerifiedDir(targetDir)) {
          fs.rmSync(staging, { recursive: true, force: true })
          staging = ''
          reuseExisting = true
        } else {
          throw error
        }
      }
    } catch (error) {
      if (staging) {
        try {
          fs.rmSync(staging, { recursive: true, force: true })
        } catch {}
      }
      return { ok: false, code: 'crag_v2_store_sync_failed', error: String(error?.message || error) }
    }
  }

  const targetRel = `versions/${targetName}`
  try {
    const existingCurrent = fs.lstatSync(currentLink, { throwIfNoEntry: false })
    if (existingCurrent && !existingCurrent.isSymbolicLink() && existingCurrent.isDirectory()) {
      const legacyDest = path.join(versionsDir, `legacy-${crypto.randomBytes(4).toString('hex')}`)
      fs.renameSync(currentLink, legacyDest)
    }
    if (prevRel && prevRel !== targetRel) {
      atomicReplaceRelativeSymlink(previousLink, prevRel)
    }
    atomicReplaceRelativeSymlink(currentLink, targetRel)
  } catch (error) {
    return { ok: false, code: 'crag_v2_store_sync_failed', error: String(error?.message || error) }
  }

  const nextPrevious = readSharedStoreCragSymlink(previousLink)
  const protectedNames = new Set([targetName])
  if (nextPrevious) protectedNames.add(nextPrevious.slice('versions/'.length))
  pruneSharedStoreCragVersions(versionsDir, protectedNames, retainCount)

  return {
    ok: true,
    changed: true,
    crag_changed: true,
    claude_changed: claudeSync.changed === true,
    claude_version: claudeSync.version,
    claude_target: claudeSync.target,
    claude_previous: claudeSync.previous,
    reused: reuseExisting,
    dir: targetDir,
    currentLink,
    target: targetRel,
    previous: nextPrevious || null,
    version: targetName,
    manifest_sha256: manifestSha,
  }
}

function shouldSyncSharedStoreCrag(vm, storeRoot, runtimeOptions = {}) {
  if (!storeRoot || clusterDockerSlot(vm)) return false
  if (!isCustomOsSlot(vm, runtimeOptions)) return false
  if (isCragDebian13Kernel(vm?.kernel)) return true
  return Boolean(runtimeOptions.sharedStoreHostDir || fs.existsSync(storeRoot))
}

export function cragV2WouldChange(src, destDir, select = true, arch = cragV2Arch(), verifyOpts = {}) {
  const destRoot = path.join(destDir, CRAG_V2_DIR)
  if (!filesEqual(path.join(src, 'manifest.json'), path.join(destRoot, 'manifest.json'))) return true
  if (verifyCragV2Tree(destRoot, { arch, allowPreviousClaude: true, ...verifyOpts }).ok !== true) return true
  if (!select) return false
  try {
    const wrapper = fs.lstatSync(path.join(destDir, WRAP_KERNEL_WRAPPER))
    if (!wrapper.isFile() || !(wrapper.mode & 0o111)) return true
    if (fs.readFileSync(path.join(destDir, WRAP_KERNEL_WRAPPER), 'utf8') !== cragV2KernelWrapperScript()) return true
  } catch {
    return true
  }
  return false
}

function writeCragV2Wrapper(destDir) {
  const wrapper = path.join(destDir, WRAP_KERNEL_WRAPPER)
  const body = cragV2KernelWrapperScript()
  try {
    const st = fs.lstatSync(wrapper)
    if (st.isFile() && st.mode & 0o111 && fs.readFileSync(wrapper, 'utf8') === body) return
  } catch {}
  const tmp = path.join(destDir, `.${WRAP_KERNEL_WRAPPER}.${crypto.randomUUID()}.new`)
  try {
    fs.writeFileSync(tmp, body, { mode: 0o755, flag: 'wx' })
    fs.renameSync(tmp, wrapper)
  } catch (error) {
    fs.rmSync(tmp, { force: true })
    throw error
  }
}

export function missingCragPackageResult(projectRoot, slotArch) {
  if (slotArch && slotArch !== 'amd64') {
    try {
      if (cragV2PackageRoot(projectRoot, 'amd64')) {
        return {
          ok: false,
          code: 'crag_v2_arch_mismatch',
          error: `CRAG v2 arch amd64 does not match ${slotArch}. Select crag-v2-licensed-${slotArch}.tar.gz in /wrap`,
        }
      }
    } catch {}
  }
  return {
    ok: false,
    code: 'crag_v2_package_missing',
    error: `CRAG v2 package missing. Select crag-v2-licensed-${slotArch}.tar.gz in /wrap`,
  }
}

export function materializeCragV2(projectRoot, vm, { uid = null, gid = null, select = true, ...runtimeOptions } = {}) {
  if (!projectRoot || !vm?.id) {
    return { ok: false, code: 'vm_required', error: 'projectRoot and vm id required' }
  }
  const placement = cragV2PlacementError(vm)
  if (placement) return placement
  const slotArch = cragSlotArch(projectRoot, vm, runtimeOptions)
  let src
  try {
    src = cragV2PackageRoot(projectRoot, slotArch)
  } catch (error) {
    return { ok: false, code: error.code, error: error.message }
  }
  if (!src) {
    return missingCragPackageResult(projectRoot, slotArch)
  }
  const customOs = isCustomOsSlot(vm, runtimeOptions)
  const storeRoot = customOs ? resolveHostSharedStoreDir(projectRoot, { ...runtimeOptions, storeArch: slotArch }) : ''
  const verifyOpts = {
    arch: slotArch,
    ...(customOs ? { allowUnbundledStore: true, sharedClaudeStoreRoot: storeRoot } : {}),
  }
  const verified = verifyCragV2Tree(src, verifyOpts)
  if (!verified.ok) return verified
  // Preinstallation only copies encrypted distribution files; runtime admission
  // and the encrypted native binary itself enforce licensing on start. Keep refusing
  // an explicit payload-key downgrade/mismatch against an already installed license.
  if (select) {
    const licensed = checkCragLicense(
      projectRoot,
      { ...vm, dataplane: 'crag', crag_kernel_version: 'v2' },
      {},
      { preferInstalled: false },
    )
    if (!licensed.ok && licensed.code === 'license_payload_key_mismatch') return licensed
  }
  // The node receives this tree, including native Claude Code, through the CRAG package push.
  if (clusterDockerSlot(vm)) {
    return {
      ok: true,
      remote: true,
      dest: '',
      src,
      dataplane: 'crag',
      kernel_version: 'v2',
      runtime_variant: 'crag-v2',
      claude_bin: verified.claudePath,
      changed: false,
      kernel_changed: false,
      glibc_shim: false,
      wrapper: true,
      kernel_bin: true,
    }
  }
  const dest = wrapCliHomeDir(projectRoot, vm.id)
  fs.mkdirSync(dest, { recursive: true })
  const customKvm = isCustomKvmMode({ vm, ...runtimeOptions })
  const syncStore = shouldSyncSharedStoreCrag(vm, storeRoot, runtimeOptions)
  const slotNeedsUpdate = cragV2WouldChange(src, dest, select, slotArch, verifyOpts)
  if (!slotNeedsUpdate) {
    try {
      fs.chmodSync(path.join(dest, CRAG_V2_DIR), 0o755)
    } catch {}
    chownTree(dest, uid, gid)
  } else {
    const tree = stageCragV2Tree(src, path.join(dest, CRAG_V2_DIR), verifyOpts)
    if (!tree.ok) return tree
    try {
      if (select) writeCragV2Wrapper(dest)
    } catch (error) {
      tree.rollback()
      return { ok: false, code: 'crag_v2_stage_failed', error: String(error?.message || error) }
    }
    tree.commit()
    chownTree(dest, uid, gid)
  }
  let storeChanged = false
  let storeClaudeChanged = false
  let storeClaudeVersion = ''
  if (syncStore) {
    const storeSync = syncSharedStoreCrag(projectRoot, {
      sharedStoreHostDir: runtimeOptions.sharedStoreHostDir,
      arch: slotArch,
      srcDir: src,
      allowUnbundledStore: true,
      createIfMissing: isCragDebian13Kernel(vm?.kernel),
    })
    if (!storeSync.ok) {
      if (customKvm || customOs) return storeSync
    } else {
      storeChanged = storeSync.changed === true
      storeClaudeChanged = storeSync.claude_changed === true
      storeClaudeVersion = storeSync.claude_version || ''
    }
  }
  const changed = slotNeedsUpdate || storeChanged
  const kernelChanged = select && (slotNeedsUpdate || (customOs && storeChanged))
  return {
    ok: true,
    dest,
    src,
    dataplane: 'crag',
    kernel_version: 'v2',
    runtime_variant: 'crag-v2',
    changed,
    kernel_changed: kernelChanged,
    ...(syncStore
      ? {
          shared_store_crag_changed: storeChanged,
          shared_store_claude_changed: storeClaudeChanged,
          ...(storeClaudeVersion ? { shared_store_claude_version: storeClaudeVersion } : {}),
        }
      : {}),
    glibc_shim: false,
    wrapper: slotNeedsUpdate ? isFile(path.join(dest, WRAP_KERNEL_WRAPPER)) : true,
    kernel_bin: slotNeedsUpdate ? isFile(path.join(dest, CRAG_V2_DIR, CRAG_V2_ENTRY)) : true,
  }
}

export function cragTemplateDir(projectRoot) {
  const env = String(process.env.KIN_CRAG_KERNEL_ROOT || '').trim()
  if (env) return env
  if (!projectRoot) return ''
  return path.join(projectRoot, 'share', 'crag')
}

export function cliPayloadPath(projectRoot, name, dir = wrapCliTemplateDir(projectRoot)) {
  const selected = path.join(dir, name)
  if (isFile(selected) || name !== CC_NODE_BIN) return selected
  // Pulling the free pair does not remove the separately shipped legacy CLI.
  const factory = String(process.env.KIN_WRAP_CLI_ROOT || '').trim() || path.join(projectRoot, 'share', 'wrap-cli')
  return path.join(factory, name)
}

export function wrapCliTemplateDir(projectRoot) {
  const env = String(process.env.KIN_WRAP_CLI_ROOT || '').trim()
  if (env) return env
  if (!projectRoot) return ''
  const cached = cachedPackageRoot(path.join(projectRoot, 'share', 'wrap-cli-releases'), 'amd64')
  if (cached) {
    if (!isFile(path.join(cached, WRAP_KERNEL_BIN)) || !isFile(path.join(cached, WRAP_CLI_BIN)))
      throw Object.assign(new Error('cli-node 缓存不完整，请重新拉取'), { code: 'kernel_cache_invalid' })
    return cached
  }
  return path.join(projectRoot, 'share', 'wrap-cli')
}

export function wrapCliHomeDir(projectRoot, vmId) {
  if (!projectRoot || !vmId) return ''
  return path.join(projectRoot, 'vms', vmId, 'cli-home', '.kin')
}

export function installedCragV2Root(projectRoot, vm) {
  if (!projectRoot || !isValidVmId(vm?.id) || vm.node_id) return undefined
  const installed = path.join(wrapCliHomeDir(projectRoot, vm.id), CRAG_V2_DIR)
  return fs.lstatSync(installed, { throwIfNoEntry: false }) ? installed : undefined
}

function hasInstalledCragKernelWrapper(projectRoot, vm) {
  if (!projectRoot || !isValidVmId(vm?.id) || vm?.node_id) return false
  try {
    const wrapper = path.join(wrapCliHomeDir(projectRoot, vm.id), WRAP_KERNEL_WRAPPER)
    const stat = fs.lstatSync(wrapper)
    return (
      stat.isFile() && Boolean(stat.mode & 0o111) && fs.readFileSync(wrapper, 'utf8') === cragV2KernelWrapperScript()
    )
  } catch {
    return false
  }
}

/** True when a local slot uses CRAG as its active inference engine (not merely as a staged auth CLI). */
export function isCragInferenceSlot(projectRoot, vm, { routing = {} } = {}) {
  if (resolveKernelDataplane(vm, routing) === 'crag') return true
  if (vm?.kernel_installation?.kernel === 'crag') return true
  if (vm?.runtime?.runtime_variant === 'crag-v2') return true
  return hasInstalledCragKernelWrapper(projectRoot, vm)
}

/**
 * Inspect a local non-CRAG slot's staged `.kin/crag-v2` official CLI tree without modifying disk.
 * Reports staleness or invalidation separately from `kernel_changed` so wrap kernels do not restart.
 */
export function inspectStagedAuthCragV2(projectRoot, vm, runtimeOptions = {}) {
  if (!projectRoot || !isValidVmId(vm?.id) || clusterDockerSlot(vm)) {
    return { present: false, auth_cli_status: 'absent', auth_cli_changed: false }
  }
  const installed = installedCragV2Root(projectRoot, vm)
  if (!installed) {
    return { present: false, auth_cli_status: 'absent', auth_cli_changed: false }
  }
  const slotArch = cragSlotArch(projectRoot, vm, runtimeOptions)
  const verified = verifyCragV2Tree(installed, { arch: slotArch, allowPreviousClaude: true })
  let src = ''
  try {
    src = cragV2PackageRoot(projectRoot, slotArch)
  } catch {
    src = ''
  }
  if (!verified.ok) {
    return {
      present: true,
      auth_cli_status: 'invalid',
      auth_cli_changed: true,
      auth_cli_code: verified.code,
      ...(verified.reason ? { auth_cli_reason: verified.reason } : {}),
    }
  }
  const destDir = wrapCliHomeDir(projectRoot, vm.id)
  if (src && cragV2WouldChange(src, destDir, false, slotArch)) {
    return { present: true, auth_cli_status: 'outdated', auth_cli_changed: true }
  }
  return { present: true, auth_cli_status: 'ok', auth_cli_changed: false }
}

/**
 * Ensure a local slot's staged `.kin/crag-v2` official Claude CLI tree is valid and current.
 * - For CRAG inference slots, an existing tree is verified fail-closed and never silently overwritten.
 * - For wrap/cc slots, an invalid (e.g. legacy unsigned 3.1.3) or outdated tree self-heals from the
 *   control plane's verified package with `select: false`, leaving `kin-kernel` and `kernel.json` untouched.
 */
export function ensureStagedAuthCragV2(
  projectRoot,
  vm,
  { uid = null, gid = null, routing = {}, ...runtimeOptions } = {},
) {
  const slotArch = cragSlotArch(projectRoot, vm, runtimeOptions)
  const installed = installedCragV2Root(projectRoot, vm)
  const hasManifest = Boolean(installed && fs.existsSync(path.join(installed, 'manifest.json')))
  const cragInference = isCragInferenceSlot(projectRoot, vm, { routing })

  if (hasManifest) {
    const verified = verifyCragV2Tree(installed, { arch: slotArch, allowPreviousClaude: true })
    if (cragInference) {
      return verified.ok ? { ok: true, changed: false, healed: false, verified } : verified
    }
    let src = ''
    try {
      src = cragV2PackageRoot(projectRoot, slotArch)
    } catch (error) {
      if (verified.ok) return { ok: true, changed: false, healed: false, verified }
      return {
        ok: false,
        code: error.code || verified.code,
        ...(verified.reason ? { reason: verified.reason } : {}),
        error: error.message || verified.error,
      }
    }
    const destDir = wrapCliHomeDir(projectRoot, vm.id)
    if (!verified.ok) {
      if (!src) return verified
      const staged = materializeCragV2(projectRoot, vm, { uid, gid, select: false, ...runtimeOptions })
      if (!staged.ok) return staged
      const rechecked = verifyCragV2Tree(installed, { arch: slotArch, allowPreviousClaude: true })
      if (!rechecked.ok) return rechecked
      return { ok: true, changed: true, healed: true, verified: rechecked }
    }
    if (src && cragV2WouldChange(src, destDir, false, slotArch)) {
      const staged = materializeCragV2(projectRoot, vm, { uid, gid, select: false, ...runtimeOptions })
      if (!staged.ok) return staged
      const rechecked = verifyCragV2Tree(installed, { arch: slotArch, allowPreviousClaude: true })
      if (!rechecked.ok) return rechecked
      return { ok: true, changed: staged.changed === true, healed: false, verified: rechecked }
    }
    return { ok: true, changed: false, healed: false, verified }
  }

  const staged = materializeCragV2(projectRoot, vm, { uid, gid, select: false, ...runtimeOptions })
  if (!staged.ok) return staged
  const nextInstalled = installedCragV2Root(projectRoot, vm)
  if (!nextInstalled) return { ok: true, changed: staged.changed === true, healed: false }
  const rechecked = verifyCragV2Tree(nextInstalled, { arch: slotArch, allowPreviousClaude: true })
  if (!rechecked.ok) return rechecked
  return { ok: true, changed: staged.changed === true, healed: false, verified: rechecked }
}

function isFile(p) {
  try {
    return fs.existsSync(p) && fs.statSync(p).isFile()
  } catch {
    return false
  }
}

function isDir(p) {
  try {
    return fs.existsSync(p) && fs.statSync(p).isDirectory()
  } catch {
    return false
  }
}

function hasKernelPayload(dir) {
  return isFile(path.join(dir, WRAP_KERNEL_BIN)) || isFile(path.join(dir, WRAP_KERNEL_WRAPPER))
}

export function hasCustomKernelOverride(projectRoot) {
  const configured = String(process.env.KIN_KERNEL_BIN || '').trim()
  return Boolean(
    configured && (!projectRoot || path.resolve(configured) !== path.resolve(projectRoot, 'bin', 'kin-kernel')),
  )
}

function configuredKernelPath(projectRoot = '') {
  const env = kernelBinPath()
  // Explicit kernel overrides win, but a pulled pair must not use an older bundled kernel.
  if (!hasCustomKernelOverride(projectRoot) && !String(process.env.KIN_WRAP_CLI_ROOT || '').trim() && projectRoot) {
    const cached = cachedPackageRoot(path.join(projectRoot, 'share', 'wrap-cli-releases'), 'amd64')
    if (cached) {
      if (!isFile(path.join(cached, WRAP_KERNEL_BIN)))
        throw Object.assign(new Error('cli-node 缓存缺少 kin-kernel，请重新拉取'), { code: 'kernel_cache_invalid' })
      return path.join(cached, WRAP_KERNEL_BIN)
    }
  }
  if (isFile(env)) return env
  if (projectRoot) {
    const bundled = path.join(projectRoot, 'bin', 'kin-kernel')
    if (isFile(bundled)) return bundled
  }
  return ''
}

function kernelPayloadPath(dir, projectRoot = '') {
  const configured = configuredKernelPath(projectRoot)
  if (configured) return configured
  const bin = path.join(dir, WRAP_KERNEL_BIN)
  if (isFile(bin)) return bin
  return path.join(dir, WRAP_KERNEL_WRAPPER)
}

function fileInfo(p) {
  if (!isFile(p)) return null
  const st = fs.statSync(p)
  return { path: p, size: st.size, mtime: st.mtime.toISOString() }
}

export function describeKernelPayload(projectRoot) {
  const dir = wrapCliTemplateDir(projectRoot)
  const configured = configuredKernelPath(projectRoot)
  const sampleBin = path.join(dir, WRAP_KERNEL_BIN)
  const sampleWrap = path.join(dir, WRAP_KERNEL_WRAPPER)
  const chosen = configured || (isFile(sampleBin) ? sampleBin : isFile(sampleWrap) ? sampleWrap : '')
  const info = fileInfo(chosen)
  return {
    source: configured ? 'configured' : chosen ? 'sample' : 'missing',
    path: info?.path || '',
    size: info?.size || 0,
    mtime: info?.mtime || '',
  }
}
export function describeCliPayload(projectRoot, name) {
  const dir = wrapCliTemplateDir(projectRoot)
  const chosen = cliPayloadPath(projectRoot, name, dir)
  const info = fileInfo(chosen)
  return {
    source: info ? 'sample' : 'missing',
    path: info?.path || '',
    size: info?.size || 0,
    mtime: info?.mtime || '',
  }
}

export function describeCliNodePayload(projectRoot) {
  return describeCliPayload(projectRoot, WRAP_CLI_BIN)
}

export function describeCcNodePayload(projectRoot) {
  return describeCliPayload(projectRoot, CC_NODE_BIN)
}

export function inspectLinuxAmd64Elf(buf) {
  const bytes = Buffer.isBuffer(buf) ? buf : Buffer.from(buf || [])
  if (bytes.length < 64) {
    return { ok: false, code: 'kernel_too_small', error: 'kernel binary is too small to be an ELF' }
  }
  if (bytes[0] !== 0x7f || bytes[1] !== 0x45 || bytes[2] !== 0x4c || bytes[3] !== 0x46) {
    return { ok: false, code: 'kernel_not_elf', error: 'kernel binary is not ELF' }
  }
  if (bytes[4] !== 2) {
    return { ok: false, code: 'kernel_not_elf64', error: 'kernel binary is not ELF64' }
  }
  if (bytes[5] !== 1) {
    return { ok: false, code: 'kernel_not_le', error: 'kernel binary is not little-endian ELF' }
  }
  if (bytes.readUInt16LE(18) !== 62) {
    return { ok: false, code: 'kernel_not_amd64', error: 'kernel binary is not linux amd64' }
  }
  return { ok: true, size: bytes.length }
}

export function inspectWrapCliDir(dir) {
  if (!dir || !fs.existsSync(dir)) {
    return { ok: false, code: 'wrap_cli_template_missing', error: `wrap CLI template missing: ${dir || '(unset)'}` }
  }
  for (const name of [WRAP_CLI_BIN]) {
    const p = path.join(dir, name)
    if (!isFile(p)) {
      return { ok: false, code: 'wrap_cli_incomplete', error: `wrap CLI missing ${name}` }
    }
  }
  if (!hasKernelPayload(dir)) {
    return { ok: false, code: 'wrap_cli_incomplete', error: 'wrap CLI missing kin-kernel' }
  }
  return {
    ok: true,
    dir,
    kernel_bin: isFile(path.join(dir, WRAP_KERNEL_BIN)),
    glibc_shim: isDir(path.join(dir, WRAP_GLIBC_DIR)),
    wrapper: isFile(path.join(dir, WRAP_KERNEL_WRAPPER)),
  }
}

function sameFile(src, dest) {
  try {
    const a = fs.statSync(src)
    const b = fs.statSync(dest)
    return a.dev === b.dev && a.ino === b.ino
  } catch {
    return false
  }
}

function filesEqual(src, dest) {
  let a
  let b
  try {
    a = fs.openSync(src, 'r')
    b = fs.openSync(dest, 'r')
    const aStat = fs.fstatSync(a)
    const bStat = fs.fstatSync(b)
    if (aStat.size !== bStat.size) return false
    const aBuf = Buffer.allocUnsafe(64 * 1024)
    const bBuf = Buffer.allocUnsafe(64 * 1024)
    let offset = 0
    while (offset < aStat.size) {
      const length = Math.min(aBuf.length, aStat.size - offset)
      const aRead = fs.readSync(a, aBuf, 0, length, offset)
      const bRead = fs.readSync(b, bBuf, 0, length, offset)
      if (aRead !== bRead || !aBuf.subarray(0, aRead).equals(bBuf.subarray(0, bRead))) return false
      offset += aRead
    }
    return true
  } catch {
    return false
  } finally {
    if (a != null) fs.closeSync(a)
    if (b != null) fs.closeSync(b)
  }
}

function replaceFile(src, dest) {
  if (!src || src === dest || sameFile(src, dest)) return false
  if (filesEqual(src, dest)) return false
  fs.mkdirSync(path.dirname(dest), { recursive: true })
  const tmp = path.join(path.dirname(dest), `.${path.basename(dest)}.${crypto.randomUUID()}.new`)
  fs.copyFileSync(src, tmp, fs.constants.COPYFILE_EXCL)
  try {
    fs.chmodSync(tmp, 0o755)
  } catch {}
  // Rename over the live path. Unlinking first drops a file bind mount and the slot cannot exec.
  try {
    fs.renameSync(tmp, dest)
  } catch (error) {
    try {
      fs.unlinkSync(tmp)
    } catch {}
    throw error
  }
  return true
}

function copyFile(src, dest) {
  replaceFile(src, dest)
}

function copyDir(src, dest, { exclude = [] } = {}) {
  if (!isDir(src)) return
  fs.mkdirSync(dest, { recursive: true })
  for (const name of fs.readdirSync(src)) {
    if (SECRET_NAMES.has(name) || exclude.includes(name)) continue
    const from = path.join(src, name)
    const to = path.join(dest, name)
    let st
    try {
      st = fs.lstatSync(from)
    } catch {
      continue
    }
    if (st.isDirectory()) copyDir(from, to, { exclude })
    else if (st.isFile()) replaceFile(from, to)
  }
}

function chownTree(root, uid, gid) {
  if (uid == null && gid == null) return
  const u = Number(uid)
  const g = Number(gid)
  if (!Number.isInteger(u) || !Number.isInteger(g) || u < 0 || g < 0) return
  const walk = (p) => {
    let st
    try {
      st = fs.lstatSync(p)
    } catch {
      return
    }
    try {
      const owner = st.isSymbolicLink() ? fs.statSync(p) : st
      if (owner.uid !== u || owner.gid !== g) fs.chownSync(p, u, g)
    } catch {}
    if (!st.isDirectory()) return
    let names = []
    try {
      names = fs.readdirSync(p)
    } catch {
      return
    }
    for (const name of names) walk(path.join(p, name))
  }
  walk(root)
}

export function replaceCragKernelBinary(projectRoot, buf) {
  const bytes = Buffer.isBuffer(buf) ? buf : Buffer.from(buf || [])
  const check = inspectLinuxAmd64Elf(bytes)
  if (!check.ok) {
    return { ok: false, code: check.code || 'kernel_not_elf', error: check.error }
  }
  const destDir = cragTemplateDir(projectRoot)
  if (!destDir) return { ok: false, code: 'crag_template_missing', error: 'crag kernel dir unset' }
  fs.mkdirSync(destDir, { recursive: true })
  const dest = path.join(destDir, 'kin-kernel')
  writeKernelBytes(dest, bytes)
  return { ok: true, written: [dest], size: bytes.length, dataplane: 'crag' }
}

export function materializeSlotDataplane(projectRoot, vm, dataplane, opts = {}) {
  const resolved = dataplane || resolveKernelDataplane(vm, opts.routing) || 'wrap'
  if (resolved === 'crag') return materializeCragV2(projectRoot, vm, opts)
  return materializeWrapCli(projectRoot, vm, opts)
}

export function materializeResolvedKernel(projectRoot, vm, opts = {}) {
  const dataplane = resolveKernelDataplane(vm, opts.routing) || 'wrap'
  return materializeSlotDataplane(projectRoot, vm, dataplane, opts)
}

function writeWrapper(destDir) {
  const wrapper = path.join(destDir, WRAP_KERNEL_WRAPPER)
  const body = wrapKernelWrapperScript()
  try {
    if (fs.readFileSync(wrapper, 'utf8') === body) return
  } catch {}
  const tmp = path.join(destDir, `.${WRAP_KERNEL_WRAPPER}.${process.pid}.new`)
  fs.writeFileSync(tmp, body, { mode: 0o755 })
  try {
    fs.unlinkSync(wrapper)
  } catch (error) {
    if (error?.code !== 'ENOENT') {
      try {
        fs.unlinkSync(tmp)
      } catch {}
      throw error
    }
  }
  fs.renameSync(tmp, wrapper)
}

function installKernelPayload(src, dest, projectRoot = '') {
  const binSrc = kernelPayloadPath(src, projectRoot)
  const kernelChanged = binSrc && isFile(binSrc) ? replaceFile(binSrc, path.join(dest, WRAP_KERNEL_BIN)) : false
  const selectedGlibc = path.join(src, WRAP_GLIBC_DIR)
  const glibcSrc = isDir(selectedGlibc) ? selectedGlibc : path.join(projectRoot, 'share', 'wrap-cli', WRAP_GLIBC_DIR)
  if (isDir(glibcSrc)) copyDir(glibcSrc, path.join(dest, WRAP_GLIBC_DIR), { exclude: ['arm64'] })
  writeWrapper(dest)
  return kernelChanged
}

export function materializeWrapCli(
  projectRoot,
  vm,
  { uid = null, gid = null, nativeCliOptions, ...runtimeOptions } = {},
) {
  if (!projectRoot || !vm?.id) {
    return { ok: false, code: 'vm_required', error: 'projectRoot and vm id required' }
  }
  let src
  try {
    src = wrapCliTemplateDir(projectRoot)
  } catch (error) {
    return { ok: false, code: error.code, error: error.message }
  }
  const status = inspectWrapCliDir(src)
  if (!status.ok) return status
  const native = nativeCliForVm(vm, src, nativeCliOptions)
  if (native && !native.ok) return native
  if (isKvmRuntime(vm) && !isCodexVm(vm) && !clusterDockerSlot(vm)) {
    const crag = materializeCragV2(projectRoot, vm, { uid, gid, select: false, ...runtimeOptions })
    if (!crag.ok) return crag
  }
  let authCliChanged = false
  if (!isKvmRuntime(vm) && !isCodexVm(vm) && !clusterDockerSlot(vm) && installedCragV2Root(projectRoot, vm)) {
    const slotArch = cragSlotArch(projectRoot, vm, runtimeOptions)
    let cragSrc = ''
    try {
      cragSrc = cragV2PackageRoot(projectRoot, slotArch)
    } catch (error) {
      return { ok: false, code: error.code, error: error.message }
    }
    if (cragSrc) {
      const crag = materializeCragV2(projectRoot, vm, { uid, gid, select: false, ...runtimeOptions })
      if (!crag.ok) return crag
      authCliChanged = crag.changed === true
    }
  }
  const dest = wrapCliHomeDir(projectRoot, vm.id)
  fs.mkdirSync(dest, { recursive: true })
  const kernelChanged = installKernelPayload(src, dest, projectRoot)
  let payloadChanged = false
  // Install runtime dependencies before making the native entry point visible.
  if (native?.ok) {
    for (const name of NATIVE_CLI_FILES.filter((file) => file !== WRAP_CLI_BIN)) {
      payloadChanged = replaceFile(path.join(native.dir, name), path.join(dest, name)) || payloadChanged
    }
  }
  for (const name of WRAP_CLI_FILES) {
    const from =
      native?.ok && name === WRAP_CLI_BIN ? path.join(native.dir, name) : cliPayloadPath(projectRoot, name, src)
    if (name === CC_NODE_BIN && !isFile(from)) continue
    payloadChanged = replaceFile(from, path.join(dest, name)) || payloadChanged
  }
  const changed = payloadChanged || kernelChanged
  chownTree(dest, uid, gid)
  return {
    ok: true,
    dest,
    src,
    changed,
    kernel_changed: changed,
    auth_cli_changed: authCliChanged,
    glibc_shim: isDir(path.join(dest, WRAP_GLIBC_DIR)),
    wrapper: isFile(path.join(dest, WRAP_KERNEL_WRAPPER)),
    kernel_bin: isFile(path.join(dest, WRAP_KERNEL_BIN)),
  }
}

function copyWrapTree(src, dest) {
  fs.mkdirSync(dest, { recursive: true })
  for (const name of WRAP_CLI_FILES) {
    const from = path.join(src, name)
    if (!isFile(from)) continue
    if (SECRET_NAMES.has(name)) continue
    copyFile(from, path.join(dest, name))
  }
  const glibc = path.join(src, WRAP_GLIBC_DIR)
  if (isDir(glibc)) copyDir(glibc, path.join(dest, WRAP_GLIBC_DIR))
  const bin = isFile(path.join(src, WRAP_KERNEL_BIN))
    ? path.join(src, WRAP_KERNEL_BIN)
    : path.join(src, WRAP_KERNEL_WRAPPER)
  if (isFile(bin)) copyFile(bin, path.join(dest, WRAP_KERNEL_BIN))
  writeWrapper(dest)
}

export function captureWrapSample(projectRoot, vm) {
  if (!projectRoot || !vm?.id) {
    return { ok: false, code: 'vm_required', error: 'projectRoot and vm id required' }
  }
  if (nativeCliForVm(vm, wrapCliTemplateDir(projectRoot)) !== null) {
    return {
      ok: false,
      code: 'native_cli_capture_unsupported',
      error: 'Do not promote a native slot into the portable template',
    }
  }
  const src = wrapCliHomeDir(projectRoot, vm.id)
  const status = inspectWrapCliDir(src)
  if (!status.ok) {
    return {
      ok: false,
      code: status.code || 'wrap_cli_incomplete',
      error: `slot ${vm.id} is not a usable wrap sample: ${status.error}`,
    }
  }
  const dest = wrapCliTemplateDir(projectRoot)
  if (!dest) return { ok: false, code: 'wrap_cli_template_missing', error: 'wrap CLI template dir unset' }
  const staging = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-wrap-sample-'))
  try {
    copyWrapTree(src, staging)
    const check = inspectWrapCliDir(staging)
    if (!check.ok) return check
    fs.mkdirSync(path.dirname(dest), { recursive: true })
    const bak = `${dest}.bak`
    if (fs.existsSync(dest)) {
      fs.rmSync(bak, { recursive: true, force: true })
      fs.renameSync(dest, bak)
    }
    fs.cpSync(staging, dest, { recursive: true, force: true })
    fs.writeFileSync(
      path.join(dest, 'SAMPLE.json'),
      JSON.stringify(
        {
          source_vm: vm.id,
          captured_at: new Date().toISOString(),
          files: WRAP_CLI_FILES.slice(),
          kernel: WRAP_KERNEL_BIN,
          glibc_shim: isDir(path.join(dest, WRAP_GLIBC_DIR)),
        },
        null,
        2,
      ) + '\n',
    )
    return inspectWrapCliDir(dest)
  } finally {
    fs.rmSync(staging, { recursive: true, force: true })
  }
}

export function describeWrapSample(projectRoot) {
  let dir
  try {
    dir = wrapCliTemplateDir(projectRoot)
  } catch (error) {
    return { ok: false, code: error.code, error: error.message, dir: '', meta: null }
  }
  const inspect = inspectWrapCliDir(dir)
  let meta = null
  try {
    meta = JSON.parse(fs.readFileSync(path.join(dir, 'SAMPLE.json'), 'utf8'))
  } catch {}
  return {
    ...inspect,
    dir,
    meta,
    kernel: describeKernelPayload(projectRoot),
    cli_node: describeCliNodePayload(projectRoot),
    cc_node: describeCcNodePayload(projectRoot),
  }
}

export function makeWrapSample(projectRoot, { glibcFromDir = '' } = {}) {
  const dest = wrapCliTemplateDir(projectRoot)
  if (!dest) {
    return { ok: false, code: 'wrap_cli_template_missing', error: 'wrap CLI template dir unset' }
  }
  fs.mkdirSync(dest, { recursive: true })
  const kernelDest = path.join(dest, WRAP_KERNEL_BIN)
  const kernelSrc = kernelPayloadPath(dest, projectRoot)
  if (kernelSrc && isFile(kernelSrc) && path.resolve(kernelSrc) !== path.resolve(kernelDest)) {
    replaceFile(kernelSrc, kernelDest)
  }
  const glibcDest = path.join(dest, WRAP_GLIBC_DIR)
  if (!isDir(glibcDest) && glibcFromDir && isDir(glibcFromDir)) {
    copyDir(glibcFromDir, glibcDest)
  }
  writeWrapper(dest)
  const check = inspectWrapCliDir(dest)
  if (!check.ok) {
    return {
      ...check,
      error: `${check.error}。单独制作需要 share/wrap-cli 已有 cli-node（旧 cc 平面可选 cc-node）；kernel 可从主机 kin-kernel 补。不要从正在跑 wrap 的槽原地覆盖。`,
    }
  }
  fs.writeFileSync(
    path.join(dest, 'SAMPLE.json'),
    JSON.stringify(
      {
        source: 'manual',
        source_vm: '',
        captured_at: new Date().toISOString(),
        files: WRAP_CLI_FILES.slice(),
        kernel: WRAP_KERNEL_BIN,
        glibc_shim: isDir(glibcDest),
      },
      null,
      2,
    ) + '\n',
  )
  return inspectWrapCliDir(dest)
}

function isInsideProject(projectRoot, target) {
  if (!projectRoot || !target) return false
  const root = path.resolve(projectRoot)
  const abs = path.resolve(target)
  return abs === root || abs.startsWith(root + path.sep)
}

function writeKernelBytes(dest, bytes) {
  fs.mkdirSync(path.dirname(dest), { recursive: true })
  const tmp = path.join(path.dirname(dest), `.${path.basename(dest)}.${process.pid}.new`)
  fs.writeFileSync(tmp, bytes, { mode: 0o755 })
  try {
    fs.renameSync(tmp, dest)
  } catch (error) {
    try {
      fs.unlinkSync(tmp)
    } catch {}
    throw error
  }
}

function kernelWriteTargets(projectRoot) {
  const destDir = wrapCliTemplateDir(projectRoot)
  const seen = new Set()
  const targets = []
  const add = (p) => {
    if (!p) return
    const abs = path.resolve(p)
    if (seen.has(abs)) return
    seen.add(abs)
    targets.push(abs)
  }
  add(path.join(destDir, WRAP_KERNEL_BIN))
  if (projectRoot) add(path.join(projectRoot, 'bin', 'kin-kernel'))
  const env = kernelBinPath()
  if (env && isInsideProject(projectRoot, env)) add(env)
  return targets
}

export function replaceKernelBinary(projectRoot, buf, extra = {}) {
  const bytes = Buffer.isBuffer(buf) ? buf : Buffer.from(buf || [])
  const check = inspectLinuxAmd64Elf(bytes)
  if (!check.ok) return check
  const metaExtra = extra && typeof extra === 'object' ? extra : {}
  const source =
    String(metaExtra.source || 'upload')
      .trim()
      .slice(0, 32) || 'upload'
  const releaseTag = /^v\d+\.\d+\.\d+$/.test(String(metaExtra.release_tag || '').trim())
    ? String(metaExtra.release_tag).trim()
    : ''
  const destDir = wrapCliTemplateDir(projectRoot)
  if (!destDir) {
    return { ok: false, code: 'wrap_cli_template_missing', error: 'wrap CLI template dir unset' }
  }
  fs.mkdirSync(destDir, { recursive: true })
  const written = []
  for (const dest of kernelWriteTargets(projectRoot)) {
    writeKernelBytes(dest, bytes)
    written.push(dest)
  }
  writeWrapper(destDir)
  let meta = {}
  try {
    meta = JSON.parse(fs.readFileSync(path.join(destDir, 'SAMPLE.json'), 'utf8'))
  } catch {}
  fs.writeFileSync(
    path.join(destDir, 'SAMPLE.json'),
    JSON.stringify(
      {
        ...meta,
        source,
        captured_at: new Date().toISOString(),
        files: WRAP_CLI_FILES.slice(),
        kernel: WRAP_KERNEL_BIN,
        glibc_shim: isDir(path.join(destDir, WRAP_GLIBC_DIR)),
        ...(releaseTag ? { release_tag: releaseTag } : { release_tag: undefined }),
      },
      null,
      2,
    ) + '\n',
  )
  const described = describeWrapSample(projectRoot)
  return { ...described, ok: true, sample_ok: described.ok, written }
}
function replaceNamedCliBinary(projectRoot, buf, name) {
  const bytes = Buffer.isBuffer(buf) ? buf : Buffer.from(buf || [])
  const check = inspectLinuxAmd64Elf(bytes)
  if (!check.ok) {
    return {
      ok: false,
      code: `${name.replace('-', '_')}_not_elf`,
      error: check.error || `${name} binary is not a linux amd64 ELF`,
    }
  }
  const destDir = wrapCliTemplateDir(projectRoot)
  if (!destDir) return { ok: false, code: 'wrap_cli_template_missing', error: 'wrap CLI template dir unset' }
  fs.mkdirSync(destDir, { recursive: true })
  const dest = path.join(destDir, name)
  writeKernelBytes(dest, bytes)
  return { ok: true, written: [dest], size: bytes.length }
}

export function replaceCliNodeBinary(projectRoot, buf) {
  return replaceNamedCliBinary(projectRoot, buf, WRAP_CLI_BIN)
}

export function replaceCcNodeBinary(projectRoot, buf) {
  return replaceNamedCliBinary(projectRoot, buf, CC_NODE_BIN)
}

function kernelWouldChange(src, dest) {
  if (!src || !isFile(src)) return false
  if (!isFile(dest)) return true
  if (sameFile(src, dest)) return false
  return !filesEqual(src, dest)
}

function payloadWouldChange(srcDir, destDir, projectRoot, native) {
  const pairs = [
    ...WRAP_CLI_FILES.map((name) => [
      path.join(native?.ok && name === WRAP_CLI_BIN ? native.dir : srcDir, name),
      path.join(destDir, name),
    ]),
    ...(native?.ok
      ? NATIVE_CLI_FILES.filter((name) => name !== WRAP_CLI_BIN).map((name) => [
          path.join(native.dir, name),
          path.join(destDir, name),
        ])
      : []),
    [kernelPayloadPath(srcDir, projectRoot), path.join(destDir, WRAP_KERNEL_BIN)],
  ]
  return pairs.some(([src, dest]) => kernelWouldChange(src, dest))
}
export function inspectKernelChanges(projectRoot, vms, { routing, nativeCliOptions, ...runtimeOptions } = {}) {
  const sample = describeWrapSample(projectRoot)
  const items = []
  for (const vm of vms || []) {
    if (isCodexVm(vm)) continue
    const dataplane = resolveKernelDataplane(vm, routing) || 'wrap'
    const destDir = wrapCliHomeDir(projectRoot, vm.id)
    if (dataplane === 'crag') {
      const placement = cragV2PlacementError(vm)
      const slotArch = cragSlotArch(projectRoot, vm, runtimeOptions)
      let src
      try {
        src = cragV2PackageRoot(projectRoot, slotArch)
      } catch (error) {
        items.push({ id: vm.id, dataplane, kernel_version: 'v2', ok: false, code: error.code, kernel_changed: false })
        continue
      }
      if (placement) {
        items.push({
          id: vm.id,
          dataplane,
          kernel_version: 'v2',
          ok: false,
          code: placement.code,
          kernel_changed: false,
        })
        continue
      }
      if (!src) {
        const missing = missingCragPackageResult(projectRoot, slotArch)
        items.push({
          id: vm.id,
          dataplane,
          kernel_version: 'v2',
          ok: false,
          code: missing.code,
          kernel_changed: false,
        })
        continue
      }
      const customOs = isCustomOsSlot(vm, runtimeOptions)
      const storeRoot = customOs ? resolveHostSharedStoreDir(projectRoot, { ...runtimeOptions, storeArch: slotArch }) : ''
      const verifyOpts = {
        arch: slotArch,
        ...(customOs ? { allowUnbundledStore: true, sharedClaudeStoreRoot: storeRoot } : {}),
      }
      const verified = verifyCragV2Tree(src, verifyOpts)
      if (!verified.ok) {
        items.push({
          id: vm.id,
          dataplane,
          kernel_version: 'v2',
          ok: false,
          code: verified.code,
          kernel_changed: false,
        })
        continue
      }
      const storeNeedsUpdate =
        !clusterDockerSlot(vm) &&
        shouldSyncSharedStoreCrag(vm, storeRoot, runtimeOptions) &&
        sharedStoreCragWouldChange(src, storeRoot, slotArch, verifyOpts)
      const kernelChanged = clusterDockerSlot(vm)
        ? false
        : cragV2WouldChange(src, destDir, true, slotArch, verifyOpts) ||
          storeNeedsUpdate ||
          Boolean(vm?.kernel_restart_pending)
      items.push({ id: vm.id, dataplane, kernel_version: 'v2', ok: true, kernel_changed: kernelChanged })
      continue
    }
    if (!sample.ok) {
      items.push({ id: vm.id, dataplane, ok: false, code: sample.code, kernel_changed: false })
      continue
    }
    const native = nativeCliForVm(vm, sample.dir, nativeCliOptions)
    if (native && !native.ok) {
      items.push({ id: vm.id, dataplane, ...native, kernel_changed: false })
      continue
    }
    const kernelChanged =
      payloadWouldChange(sample.dir, destDir, projectRoot, native) || Boolean(vm?.kernel_restart_pending)
    const authCli = inspectStagedAuthCragV2(projectRoot, vm, runtimeOptions)
    items.push({
      id: vm.id,
      dataplane,
      ok: true,
      kernel_changed: kernelChanged,
      auth_cli_status: authCli.auth_cli_status,
      auth_cli_changed: authCli.auth_cli_changed,
      ...(authCli.auth_cli_reason ? { auth_cli_reason: authCli.auth_cli_reason } : {}),
    })
  }
  const failed = items.filter((item) => !item.ok)
  const changed = items.filter((item) => item.kernel_changed === true)
  return {
    ok: failed.length === 0,
    changed: changed.length > 0,
    total: items.length,
    ok_count: items.length - failed.length,
    failed_count: failed.length,
    changed_count: changed.length,
    items,
  }
}

export function syncWrapSample(projectRoot, vms, { uidOf, routing } = {}) {
  const sample = describeWrapSample(projectRoot)
  const items = []
  for (const vm of vms || []) {
    if (isCodexVm(vm)) continue
    const dataplane = resolveKernelDataplane(vm, routing) || 'wrap'
    if ((dataplane === 'wrap' || dataplane === 'cc') && !sample.ok) {
      items.push({ id: vm.id, dataplane, ok: false, code: sample.code, error: sample.error })
      continue
    }
    const uid = typeof uidOf === 'function' ? uidOf(vm) : null
    const gid = uid?.gid
    const out = materializeSlotDataplane(projectRoot, vm, dataplane, {
      uid: uid?.uid ?? uid,
      gid: gid ?? null,
      routing,
    })
    if (vm?.kernel_restart_pending) out.kernel_changed = true
    items.push({ id: vm.id, dataplane, ...out })
  }
  const failed = items.filter((item) => !item.ok)
  const changed = items.filter((item) => item.kernel_changed === true)
  return {
    ok: failed.length === 0,
    changed: changed.length > 0,
    src: sample.dir,
    meta: sample.meta,
    total: items.length,
    ok_count: items.length - failed.length,
    failed_count: failed.length,
    changed_count: changed.length,
    items,
  }
}
