/**
 * Self-contained slot image for cluster nodes: the kin-os guest image plus every
 * slot service baked in (kin-kernel and crag-v2, glibc shim, cli-node, cc-node,
 * kin-worker for oauth/telemetry, kin-egress, kin-codex-kernel). A remote node
 * never bind-mounts these image binaries from the control plane.
 *
 * The tag carries a content hash of the payload: a rebuilt cli-node with the
 * same VERSION is a different image (version strings do not prove bytes).
 * Built on the node itself via POST /build with a gzip tar context streamed
 * over SSH, so neither a registry nor node → ghcr credentials for our payload are needed.
 */

import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import zlib from 'node:zlib'
import { guestCragArch } from '../vm/crag-target.mjs'
import { OS_CATALOG, imageForKernel, kvmImageForKernel } from '../vm/os-catalog.mjs'
import { isCustomOsSlot, resolveHostSharedStoreDir } from '../vm/custom-os-runtime.mjs'
import { resolveEgressBin } from '../vm/egress.mjs'
import {
  cliPayloadPath,
  cragV2KernelWrapperScript,
  cragV2PackageRoot,
  describeKernelPayload,
  inspectLinuxAmd64Elf,
  verifyCragV2Tree,
  wrapCliTemplateDir,
  wrapKernelWrapperScript,
  WRAP_GLIBC_DIR,
} from '../vm/wrap-cli-runtime.mjs'
import { bundledCodexKernelPath } from '../transport/codex-kernel-supervisor.mjs'
import { ClusterError } from './ssh-link.mjs'
import { tarStream } from './tar.mjs'

function binOr(envKey, fallback) {
  const env = String(process.env[envKey] || '').trim()
  return env && fs.existsSync(env) ? env : fallback
}

function requireElf(file, label) {
  let fd
  try {
    fd = fs.openSync(file, 'r')
    const head = Buffer.alloc(64)
    fs.readSync(fd, head, 0, 64, 0)
    const check = inspectLinuxAmd64Elf(head)
    if (!check.ok) throw new ClusterError(500, 'slot_payload_invalid', `${label} 不是 linux amd64 ELF：${file}`)
  } catch (err) {
    if (err instanceof ClusterError) throw err
    throw new ClusterError(500, 'slot_payload_missing', `${label} 缺失：${file}`)
  } finally {
    if (fd != null) fs.closeSync(fd)
  }
}
/** Cluster slot images are linux amd64 even when the control plane is not. */
export function cragSlotPayload(
  projectRoot,
  { required = true, vm = null, kernel = '', allowUnbundledStore, sharedClaudeStoreRoot, runtimeMode, env } = {},
) {
  const arch = guestCragArch(vm, { remote: true })
  const root = cragV2PackageRoot(projectRoot, arch)
  if (!root) {
    if (!required) return null
    throw new ClusterError(500, 'slot_payload_missing', 'CRAG v2 缺失')
  }
  const customOs =
    allowUnbundledStore !== undefined
      ? Boolean(allowUnbundledStore)
      : isCustomOsSlot(vm || (kernel ? { kernel } : null), { runtimeMode, env })
  const storeRoot = customOs
    ? resolveHostSharedStoreDir(projectRoot, { sharedClaudeStoreRoot, env, storeArch: arch })
    : ''
  const verifyOpts = {
    arch,
    ...(customOs ? { allowUnbundledStore: true, sharedClaudeStoreRoot: storeRoot } : {}),
  }
  const verified = verifyCragV2Tree(root, verifyOpts)
  if (!verified.ok) {
    const missing = verified.code === 'crag_v2_package_missing'
    throw new ClusterError(500, missing ? 'slot_payload_missing' : 'slot_payload_invalid', verified.error)
  }
  const wrapper = Buffer.from(cragV2KernelWrapperScript())
  const digest = crypto.createHash('sha256').update(wrapper)
  const files = [
    {
      name: 'opt/kin/crag-kernel',
      body: wrapper,
      mode: 0o755,
      sha256: crypto.createHash('sha256').update(wrapper).digest('hex'),
    },
  ]
  const manifestPath = path.join(root, 'manifest.json')
  const manifestBody = fs.readFileSync(manifestPath)
  files.push({
    name: 'opt/kin/crag-v2/manifest.json',
    body: manifestBody,
    mode: 0o644,
    sha256: crypto.createHash('sha256').update(manifestBody).digest('hex'),
  })
  digest.update('manifest.json').update(crypto.createHash('sha256').update(manifestBody).digest('hex'))
  for (const rel of Object.keys(verified.manifest.sha256).sort()) {
    digest.update(rel).update(verified.manifest.sha256[rel])
    const executable = rel === 'crag-v2' || rel.endsWith('/claude')
    files.push({
      name: `opt/kin/crag-v2/${rel}`,
      src: path.join(root, rel),
      mode: executable ? 0o755 : 0o644,
      sha256: verified.manifest.sha256[rel],
    })
  }
  return { files, digest: digest.digest('hex') }
}

/**
 * Files that go into the image, as tar entries `{ name, src?, body?, mode }`.
 * Throws slot_payload_missing / slot_payload_invalid with the offending path.
 */
export function slotPayload(
  projectRoot,
  { runtime, kernel = '', vm = null, allowUnbundledStore, sharedClaudeStoreRoot, runtimeMode, env } = {},
) {
  const wrapDir = wrapCliTemplateDir(projectRoot)
  const kernelPayload = describeKernelPayload(projectRoot)
  if (kernelPayload.source === 'missing') throw new ClusterError(500, 'slot_payload_missing', 'kin-kernel 缺失')
  requireElf(kernelPayload.path, 'kin-kernel')
  const files = [
    { name: 'opt/kin/kin-kernel', body: Buffer.from(wrapKernelWrapperScript()), mode: 0o755 },
    { name: 'opt/kin/kin-kernel.bin', src: kernelPayload.path, mode: 0o755 },
  ]
  const cliSrc = cliPayloadPath(projectRoot, 'cli-node', wrapDir)
  requireElf(cliSrc, 'cli-node')
  files.push({ name: 'opt/kin/cli-node', src: cliSrc, mode: 0o755 })
  const ccSrc = cliPayloadPath(projectRoot, 'cc-node', wrapDir)
  if (fs.existsSync(ccSrc)) {
    requireElf(ccSrc, 'cc-node')
    files.push({ name: 'opt/kin/cc-node', src: ccSrc, mode: 0o755 })
  }
  const glibc = path.join(wrapDir, WRAP_GLIBC_DIR)
  if (fs.existsSync(glibc)) {
    for (const name of fs.readdirSync(glibc).sort()) {
      const src = path.join(glibc, name)
      if (fs.statSync(src).isFile()) files.push({ name: `opt/kin/${WRAP_GLIBC_DIR}/${name}`, src, mode: 0o755 })
    }
  }
  // Remote nodes require amd64 payloads, even when this control plane runs ARM64.
  const worker = binOr('KIN_CLUSTER_WORKER_BIN', binOr('KIN_WORKER_BIN', path.join(projectRoot, 'bin', 'kin-worker')))
  requireElf(worker, 'kin-worker')
  files.push({ name: 'usr/local/bin/kin-worker', src: worker, mode: 0o755 })
  const oauth = binOr('KIN_OAUTH_AUTH_BIN', path.join(projectRoot, 'bin', 'kin-oauth-auth'))
  requireElf(oauth, 'kin-oauth-auth')
  files.push({ name: 'usr/local/bin/kin-oauth-auth', src: oauth, mode: 0o755 })
  const resolvedEgress = resolveEgressBin({ projectRoot, cluster: true, env })
  if (!resolvedEgress.ok) {
    throw Object.assign(new Error(resolvedEgress.error), { code: resolvedEgress.code })
  }
  const egress = resolvedEgress.bin
  requireElf(egress, path.basename(egress) || 'kin-proxy')
  files.push({ name: 'usr/local/bin/kin-egress', src: egress, mode: 0o755 })
  const crag = cragSlotPayload(projectRoot, {
    required: runtime === 'kvm',
    vm,
    kernel,
    allowUnbundledStore,
    sharedClaudeStoreRoot,
    runtimeMode,
    env,
  })
  if (crag) files.push(...crag.files)
  const codex = bundledCodexKernelPath() || path.join(projectRoot, 'bin', 'kin-codex-kernel')
  requireElf(codex, 'kin-codex-kernel')
  files.push({ name: 'usr/local/bin/kin-codex-kernel', src: codex, mode: 0o755 })
  return files
}

const digestCache = new Map()

/** Content digest, cached by path + size + mtime so preflight does not rehash 100 MB each call. */
function fileDigest(file) {
  const st = fs.statSync(file)
  const key = `${file}\0${st.size}\0${st.mtimeMs}`
  const hit = digestCache.get(file)
  if (hit?.key === key) return hit.digest
  const digest = crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex')
  digestCache.set(file, { key, digest })
  return digest
}

export function slotDockerfile(baseImage, { runtime } = {}) {
  if (runtime === 'kvm') {
    return [
      `FROM ${baseImage}`,
      'COPY opt/kin/ /opt/kin-guest/opt/kin/',
      'COPY usr/local/bin/ /opt/kin-guest/usr/local/bin/',
      'LABEL kin.slot.full=1',
      '',
    ].join('\n')
  }
  return [
    `FROM ${baseImage}`,
    'COPY opt/kin/ /opt/kin/',
    'COPY usr/local/bin/ /usr/local/bin/',
    'LABEL kin.slot.full=1',
    '',
  ].join('\n')
}

/**
 * `{ ref, base, hash, files, runtime }`. The tag is local to each node (never pushed):
 * vm2api/kin-slot-<kernel>:<hash12> or vm2api/kin-slot-kvm-<kernel>:<hash12>.
 * Docker output is identical when runtime is omitted.
 */
export function slotImageSpec(
  projectRoot,
  kernel,
  { runtime, vm = null, allowUnbundledStore, sharedClaudeStoreRoot, runtimeMode, env } = {},
) {
  if (!kernel || !Object.hasOwn(OS_CATALOG, kernel))
    throw new ClusterError(400, 'invalid_kernel', `未知系统：${kernel}`)
  const kvm = runtime === 'kvm'
  const base = kvm ? kvmImageForKernel(kernel) : imageForKernel(kernel)
  const files = slotPayload(projectRoot, {
    runtime,
    kernel,
    vm,
    allowUnbundledStore,
    sharedClaudeStoreRoot,
    runtimeMode,
    env,
  })
  const hash = crypto.createHash('sha256')
  hash.update(slotDockerfile(base, { runtime: kvm ? 'kvm' : 'docker' }))
  for (const f of files) {
    hash.update(`${f.name}\0${f.mode}\0`)
    hash.update(f.body ? crypto.createHash('sha256').update(f.body).digest('hex') : fileDigest(f.src))
  }
  const digest = hash.digest('hex').slice(0, 12)
  return {
    ref: kvm ? `vm2api/kin-slot-kvm-${kernel}:${digest}` : `vm2api/kin-slot-${kernel}:${digest}`,
    base,
    hash: digest,
    files,
    runtime: kvm ? 'kvm' : 'docker',
  }
}

/**
 * Cloud OS stays on the registry. A node pulls `base` only when that image is
 * missing. The mother uploads the payload layer only when the slot tag is missing.
 */
export function slotImageAction({ slotPresent, basePresent } = {}) {
  if (slotPresent) return 'skip'
  if (!basePresent) return 'pull-base'
  return 'build-payload'
}

export function slotBuildContext(spec) {
  const runtime = spec.runtime === 'kvm' ? 'kvm' : 'docker'
  const entries = [
    { name: 'Dockerfile', body: Buffer.from(slotDockerfile(spec.base, { runtime })), mode: 0o644 },
    ...spec.files,
  ]
  return tarStream(entries).pipe(zlib.createGzip({ level: 6 }))
}
