/**
 * Slot files for VMs placed on a cluster node.
 *
 * The control plane keeps writing vms/<id>/ locally (every existing writer is
 * unchanged); this module copies the files the container reads to the node's
 * <root>/vms/<id>/ over SFTP. Credentials follow Panel SSOT: the control plane
 * is the sole authority and sole OAuth refresher; the node only receives a
 * one-way read-only (0400) projection on import, refresh, and start/reload,
 * and credentials are never pulled back from a node.
 *
 * Guest isolation: the host only touches files directly inside a bind-mount
 * root (`run/`, `claude/`) or host-only paths. The guest can plant entries
 * inside those directories but can never replace the directories themselves,
 * and remote-fs never follows a final symlink. `claude/` is mounted at
 * /home/kincli/.claude for exactly this reason: inside the writable home the
 * guest could swap `.claude` for a link to anywhere on the node.
 */

import fs from 'node:fs'
import crypto from 'node:crypto'
import path from 'node:path'
import { nodeSession, remoteSlotDir, remoteSlotOwner, vmNodeId } from './placement.mjs'
import {
  hasCredentialPresence,
  isolateLocalEgressCredential,
  mirrorWorkerCredentialsToVm,
  stripSlotCredentialEmailBytes,
  stripWorkerCredentialEmail,
} from '../oauth/oauth-credentials.mjs'
import { resolveEgressBin } from '../vm/egress.mjs'
import { readJsonCached } from '../vm/vm-file.mjs'
import {
  openSftp,
  privateDirectoriesScript,
  remoteFileSha256,
  remoteSymlink,
  runRemote,
  shellQuote,
  writeRemoteFile,
} from './remote-fs.mjs'
import { cragSlotPayload } from './slot-image.mjs'
import { isKvmRuntime } from '../vm/runtime-kind.mjs'
import { isCodexVm } from '../vm/vm-kind.mjs'
import {
  WRAP_GLIBC_DIR,
  describeCliPayload,
  describeKernelPayload,
  wrapCliTemplateDir,
  wrapKernelWrapperScript,
} from '../vm/wrap-cli-runtime.mjs'
const SEED_SETTINGS_FILES = Object.freeze([
  'cli-home/.claude/settings.json',
  'cli-home/.claude/claude.setting',
  'cli-home/.claude/kin-seed.json',
  'cli-home/.claude/.claude.json',
])
export const SLOT_FILE_SETS = Object.freeze({
  run: ['run/kernel.json', 'run/worker.json', 'run/internal.token'],
  seed: [...SEED_SETTINGS_FILES, 'machine-id'],
  // Policy publication must not overwrite node-owned identity or OAuth files.
  seed_settings: SEED_SETTINGS_FILES,
  telemetry: ['run/kernel.json', ...SEED_SETTINGS_FILES, 'cli-home/.claude/telemetry/egress.json'],
})
const CREDENTIALS = 'cli-home/.claude/credentials.json'
const SLOT_BINARIES = Object.freeze(['kin-worker', 'kin-egress'])

function clusterBin(envKey, fallback) {
  const value = process.env[envKey]
  return value && String(value).trim() ? String(value).trim() : fallback
}

/** Local vms/<id>/ path → node path: the home's `.claude` lives in the host-owned `claude/` mount. */
export function remoteSlotPath(rel) {
  return rel.startsWith('cli-home/.claude/') ? `claude/${rel.slice('cli-home/.claude/'.length)}` : rel
}

const prepared = new WeakMap()
const REMOTE_FILE_MODE = 0o600
const REMOTE_CREDENTIAL_MODE = 0o400

async function prepareRemoteDir(session, vm) {
  let done = prepared.get(session.client)
  if (!done) {
    done = new Set()
    prepared.set(session.client, done)
  }
  if (done.has(vm.id)) return
  const dir = remoteSlotDir(session.host, vm.id)
  const owner = remoteSlotOwner(session.host, vm)
  // Mount roots only: nothing here resolves through a path the guest can rewrite.
  const roots = [`${dir}/run`, `${dir}/claude`, `${dir}/claude/telemetry`, `${dir}/cli-home`].map(shellQuote).join(' ')
  const binDir = shellQuote(`${dir}/slot-bin`)
  const chown =
    session.host.uid === 0 ? ` && chown ${owner.uid}:${owner.gid} ${shellQuote(dir)} ${roots} ${binDir}` : ''
  const privateDirs = ['crag-native-assets', 'work', 'crag-license'].map((name) => `${dir}/run/${name}`)
  const privateScript = privateDirectoriesScript(privateDirs, session.host.uid === 0 ? owner : null)
  await runRemote(
    session.client,
    `umask 077 && mkdir -p ${roots} ${binDir} && chmod 700 ${shellQuote(dir)} ${roots} && chmod 755 ${binDir}${chown} && ${privateScript}`,
    { timeoutMs: 20_000 },
  )
  done.add(vm.id)
}

export function forgetRemoteDir(client, vmId) {
  prepared.get(client)?.delete(vmId)
}

function ownerFor(session, vm) {
  return session.host.uid === 0 ? remoteSlotOwner(session.host, vm) : null
}

/** Push the named sets (`run`, `seed`). Missing local files are skipped. */
export async function pushSlotFiles(vm, slotDir, sets = ['run', 'seed'], session = null) {
  const s = session || (await nodeSession(vmNodeId(vm)))
  await prepareRemoteDir(s, vm)
  const sftp = await openSftp(s.client)
  const remote = remoteSlotDir(s.host, vm.id)
  const owner = ownerFor(s, vm)
  const pushed = []
  for (const rel of sets.flatMap((name) => SLOT_FILE_SETS[name] || [])) {
    const local = path.join(slotDir, rel)
    let data
    try {
      data = fs.readFileSync(local)
    } catch (error) {
      if (error?.code !== 'ENOENT') throw error
      continue
    }
    // Config can select a newer official Claude without an explicit kernel install.
    // Publish its verified package first so the new claude_bin already exists on the node.
    const config = rel === 'run/kernel.json' ? JSON.parse(data.toString('utf8')) : null
    if (config?.dataplane === 'crag') await pushCragSlot(vm, path.dirname(path.dirname(slotDir)), s)
    // Never mirror local modes: a drvfs / 0777 checkout would publish tokens world-readable on the node.
    await writeRemoteFile(sftp, `${remote}/${remoteSlotPath(rel)}`, data, { mode: REMOTE_FILE_MODE, owner })
    if (rel === 'run/kernel.json' && isKvmRuntime(vm) && !isCodexVm(vm)) {
      // The guest service starts .kin/kin-kernel first, including on its first boot.
      // Derive selection from the published config so inherited routing agrees too.
      await pushKvmKernelSelector(vm, s, config.dataplane === 'crag' ? 'crag' : 'cli-node')
    }
    pushed.push(rel)
  }
  return { pushed }
}

/**
 * Publish the egress helper into the node-level mount a shared helper runs from.
 *
 * A per-VM helper takes its binary from that VM's own slot-bin, which is also
 * where the push path puts it. A shared helper belongs to the node rather than
 * to any VM — it outlives every single one of them — so its container binds
 * `<root>/egress/slot-bin`, and nothing was putting a binary there.
 *
 * Only kin-egress goes here. The rest of slot-bin is the guest's runtime
 * (worker, CRAG tree, live wrap), which a helper never executes.
 *
 * Owned by the SSH user, because that is who the helper container runs as
 * (`${host.uid}:${host.gid}` in remoteEgressContainer). With CAP_DAC_OVERRIDE
 * dropped, container root cannot traverse a directory owned by someone else —
 * the failure looks like `permission denied` on the config, not on the binary.
 */
export async function pushSharedEgressBinary(session, projectRoot) {
  const host = session.host
  const dir = `${host.root}/egress/slot-bin`
  const resolved = resolveEgressBin({ projectRoot, cluster: true })
  if (!resolved.ok) {
    return { ok: false, error: resolved.error, code: resolved.code }
  }
  const local = resolved.bin
  let data
  try {
    data = fs.readFileSync(local)
  } catch {
    return {
      ok: false,
      error: `${path.basename(local) || 'kin-proxy'} binary not found: ${local}`,
      code: 'egress_binary_missing',
    }
  }
  const owner = { uid: host.uid, gid: host.gid }
  const chown = host.uid === 0 ? '' : ` && chown ${owner.uid}:${owner.gid} ${shellQuote(dir)}`
  await runRemote(session.client, `umask 022 && mkdir -p ${shellQuote(dir)} && chmod 755 ${shellQuote(dir)}${chown}`, {
    timeoutMs: 20_000,
  })
  const target = `${dir}/kin-egress`
  const sha = crypto.createHash('sha256').update(data).digest('hex')
  // Every shared helper start lands here; resending an unchanged binary over a
  // slow node link is what pushed panel requests past the proxy timeout when
  // the per-slot push did it unconditionally.
  const reused = (await remoteFileSha256(session.client, target)) === sha
  if (!reused) {
    const sftp = await openSftp(session.client)
    await writeRemoteFile(sftp, target, data, { mode: 0o755, owner })
  }
  return { ok: true, dir, path: target, sha256: sha, reused }
}

/** Publish Go service payloads into the persistent per-slot mount. */
export async function pushSlotBinaries(vm, projectRoot, session = null) {
  const s = session || (await nodeSession(vmNodeId(vm)))
  await prepareRemoteDir(s, vm)
  const sftp = await openSftp(s.client)
  const remote = `${remoteSlotDir(s.host, vm.id)}/slot-bin`
  const owner = ownerFor(s, vm)
  const pushed = []
  const digest = crypto.createHash('sha256')
  for (const name of SLOT_BINARIES) {
    const defaultBin = path.join(projectRoot, 'bin', name)
    let local
    if (name === 'kin-worker') {
      local = clusterBin('KIN_CLUSTER_WORKER_BIN', clusterBin('KIN_WORKER_BIN', defaultBin))
    } else {
      const resolved = resolveEgressBin({ projectRoot, cluster: true })
      if (!resolved.ok) {
        throw Object.assign(new Error(resolved.error), { code: resolved.code })
      }
      local = resolved.bin
    }
    let data
    try {
      data = fs.readFileSync(local)
    } catch {
      continue
    }
    // Every slot start (OAuth, recovery, watchdog) lands here; resending unchanged
    // binaries over a slow node link pushed panel requests past the proxy timeout.
    const target = `${remote}/${name}`
    const sha = crypto.createHash('sha256').update(data).digest('hex')
    if ((await remoteFileSha256(s.client, target)) !== sha) {
      await writeRemoteFile(sftp, target, data, { mode: 0o755, owner })
    }
    digest.update(name).update(data)
    pushed.push(name)
  }
  await pushLiveWrap(vm, projectRoot, s, { required: false })
  const crag = await pushCragSlot(vm, projectRoot, s, { required: isKvmRuntime(vm) && !isCodexVm(vm) })
  return { pushed, digest: digest.digest('hex'), crag }
}

/** Files whose remote SHA-256 already matches are left in place. Nothing is deleted. */
export function selectChangedPayloadFiles(files, remoteShaByRel) {
  return files.filter((file) => !file.sha256 || remoteShaByRel.get(file.rel) !== file.sha256)
}

function writeTimeoutMs(size) {
  return size > 32 * 1024 * 1024 ? 15 * 60 * 1000 : 60_000
}

function hashStream(file) {
  return new Promise((resolve, reject) => {
    const hash = crypto.createHash('sha256')
    fs.createReadStream(file)
      .on('data', (chunk) => hash.update(chunk))
      .on('error', reject)
      .on('end', () => resolve(hash.digest('hex')))
  })
}

async function withSha256(file) {
  if (file.sha256) return file
  if (file.body) return { ...file, sha256: crypto.createHash('sha256').update(file.body).digest('hex') }
  return { ...file, sha256: await hashStream(file.src) }
}

/** Node-wide content cache for slot-bin payloads, keyed by SHA-256. */
export function slotBinCacheDir(host) {
  return `${host.root}/store/slot-bin-cache`
}

// Below this size SFTP is cheap enough; caching only pays for the large kernels.
const SLOT_BIN_CACHE_MIN_BYTES = 1024 * 1024

/**
 * Copies a verified cached blob into place. Exit 3 = no usable cache entry.
 * A copy (not a link) so per-slot owners and modes stay independent.
 */
export function slotBinCacheCopyScript(cache, sha256, target, mode = 0o755, owner = null) {
  const blob = shellQuote(`${cache}/${sha256}`)
  const dir = shellQuote(target.slice(0, target.lastIndexOf('/')))
  const chown = owner ? ` && chown ${owner.uid}:${owner.gid} "$t"` : ''
  return [
    `t=${dir}/.kin-cache-$$.tmp`,
    `[ -f ${blob} ] && [ "$(sha256sum < ${blob} | cut -c1-64)" = ${shellQuote(sha256)} ] || exit 3`,
    `if cp ${blob} "$t" && chmod ${(mode & 0o7777).toString(8)} "$t"${chown} && mv -f "$t" ${shellQuote(target)}; then exit 0; fi`,
    'rm -f "$t"; exit 4',
  ].join('\n')
}

/** Saves a freshly written slot-bin file into the node cache (best effort). */
export function slotBinCacheStoreScript(cache, sha256, source) {
  const dir = shellQuote(cache)
  const blob = shellQuote(`${cache}/${sha256}`)
  return [
    `umask 022 && mkdir -p ${dir} && chmod 755 ${dir} || exit 1`,
    `[ -f ${blob} ] && exit 0`,
    `t=${dir}/.kin-$$.tmp`,
    `if cp ${shellQuote(source)} "$t" && [ "$(sha256sum < "$t" | cut -c1-64)" = ${shellQuote(sha256)} ] && chmod 644 "$t" && mv -f "$t" ${blob}; then exit 0; fi`,
    'rm -f "$t"; exit 1',
  ].join('\n')
}

async function fromSlotBinCache(client, cache, file, target, owner) {
  if (!cache || !file.sha256 || !file.src) return false
  try {
    await runRemote(client, slotBinCacheCopyScript(cache, file.sha256, target, file.mode ?? 0o755, owner), {
      timeoutMs: 120_000,
    })
    return true
  } catch {
    return false
  }
}

async function publishSlotBinFiles(sftp, client, remote, files, owner, { cache = null } = {}) {
  const hashed = []
  for (const file of files) hashed.push(await withSha256(file))
  const remoteSha = new Map()
  for (const file of hashed) remoteSha.set(file.rel, await remoteFileSha256(client, `${remote}/${file.rel}`))
  const changed = selectChangedPayloadFiles(hashed, remoteSha)
  let cached = 0
  for (const file of changed) {
    const target = `${remote}/${file.rel}`
    const size = file.body ? file.body.length : fs.statSync(file.src).size
    const cacheable = cache && size >= SLOT_BIN_CACHE_MIN_BYTES
    // A distant node takes minutes per slot for ~0.5 GB of kernels over SFTP,
    // long enough for callers to time out and retry into a half-built slot.
    if (cacheable && (await fromSlotBinCache(client, cache, file, target, owner))) {
      cached++
      continue
    }
    const data = file.body || fs.readFileSync(file.src)
    await writeRemoteFile(sftp, target, data, {
      mode: file.mode,
      owner,
      timeoutMs: writeTimeoutMs(data.length),
    })
    if (cacheable) {
      await runRemote(client, slotBinCacheStoreScript(cache, file.sha256, target), { timeoutMs: 120_000 }).catch(
        () => {},
      )
    }
  }
  return { written: changed.map((file) => file.rel), skipped: hashed.length - changed.length, cached }
}

export function kvmKernelSelector(kernel) {
  const entry = kernel === 'crag' ? '/opt/kin-live/crag-kernel' : '/opt/kin-live/kin-kernel'
  return `#!/bin/sh\nexec ${entry} "$@"\n`
}

async function pushKvmKernelSelector(vm, session, kernel) {
  const dir = `${remoteSlotDir(session.host, vm.id)}/cli-home/.kin`
  const owner = ownerFor(session, vm)
  await runRemote(session.client, privateDirectoriesScript([dir], owner), { timeoutMs: 20_000 })
  const sftp = await openSftp(session.client)
  await writeRemoteFile(sftp, `${dir}/kin-kernel`, kvmKernelSelector(kernel), {
    mode: 0o755,
    owner,
    timeoutMs: 60_000,
  })
}

async function pushLiveWrap(vm, projectRoot, session, { required }) {
  const kernel = describeKernelPayload(projectRoot)
  if (!kernel.path) {
    if (!required) return { ok: true, pushed: false, skipped: 'missing' }
    return { ok: false, code: 'kernel_package_missing', error: '请先拉取 cli-node 内核' }
  }
  const files = [
    { rel: 'kin-kernel', body: Buffer.from(wrapKernelWrapperScript()), mode: 0o755 },
    { rel: 'kin-kernel.bin', src: kernel.path, mode: 0o755 },
  ]
  for (const name of ['cli-node', 'cc-node']) {
    const described = describeCliPayload(projectRoot, name)
    if (!described.path) {
      if (required && name === 'cli-node') return { ok: false, code: 'kernel_package_missing', error: 'cli-node 缺失' }
      continue
    }
    files.push({ rel: name, src: described.path, mode: 0o755 })
  }
  const glibc = path.join(wrapCliTemplateDir(projectRoot), WRAP_GLIBC_DIR)
  if (fs.existsSync(glibc)) {
    for (const name of fs.readdirSync(glibc).sort()) {
      const src = path.join(glibc, name)
      if (fs.statSync(src).isFile()) files.push({ rel: `${WRAP_GLIBC_DIR}/${name}`, src, mode: 0o755 })
    }
  }
  const remote = `${remoteSlotDir(session.host, vm.id)}/slot-bin`
  const owner = ownerFor(session, vm)
  const nested = [...new Set(files.map((file) => file.rel.slice(0, file.rel.lastIndexOf('/'))).filter(Boolean))]
  if (nested.length) {
    const quoted = nested.map((rel) => shellQuote(`${remote}/${rel}`)).join(' ')
    const chown = owner ? ` && chown ${owner.uid}:${owner.gid} ${quoted}` : ''
    await runRemote(session.client, `umask 022 && mkdir -p ${quoted} && chmod 755 ${quoted}${chown}`, {
      timeoutMs: 20_000,
    })
  }
  const sftp = await openSftp(session.client)
  const published = await publishSlotBinFiles(sftp, session.client, remote, files, owner, {
    cache: slotBinCacheDir(session.host),
  })
  return { ok: true, pushed: published.written.length > 0, ...published }
}

/** Same CRAG tree the slot image bakes, for containers created before that image. */
export async function pushCragSlot(vm, projectRoot, session = null, { required = true } = {}) {
  const payload = cragSlotPayload(projectRoot, { required })
  if (!payload) return { ok: true, pushed: false, skipped: 'missing' }
  const s = session || (await nodeSession(vmNodeId(vm)))
  await prepareRemoteDir(s, vm)
  const slotDir = remoteSlotDir(s.host, vm.id)
  const remote = `${slotDir}/slot-bin`
  const marker = `${remote}/crag.digest`
  const seccomp = fs.readFileSync(new URL('../vm/crag-v2-seccomp.json', import.meta.url))
  const owner = ownerFor(s, vm)
  const sftp = await openSftp(s.client)
  await writeRemoteFile(sftp, `${slotDir}/crag-v2-seccomp.json`, seccomp, { mode: 0o644, owner })
  // A matching marker cannot prove that every slot file still exists and matches.
  // The per-file hashes below also repair incomplete installations without rewriting good files.
  const dirs = new Set()
  for (const file of payload.files) {
    const rel = file.name.slice('opt/kin/'.length)
    const slash = rel.lastIndexOf('/')
    if (slash > 0) dirs.add(`${remote}/${rel.slice(0, slash)}`)
  }
  if (dirs.size) {
    const quoted = [...dirs].sort().map(shellQuote).join(' ')
    const chown = owner ? ` && chown ${owner.uid}:${owner.gid} ${quoted}` : ''
    await runRemote(s.client, `umask 022 && mkdir -p ${quoted} && chmod 755 ${quoted}${chown}`, { timeoutMs: 20_000 })
  }
  await runRemote(s.client, `find ${shellQuote(remote)} -name '.kin-*.tmp' -type f -delete`, {
    timeoutMs: 20_000,
  }).catch(() => {})
  const files = payload.files.map((file) => ({
    rel: file.name.slice('opt/kin/'.length),
    body: file.body,
    src: file.src,
    mode: file.mode,
    sha256: file.sha256,
  }))
  const published = await publishSlotBinFiles(sftp, s.client, remote, files, owner, { cache: slotBinCacheDir(s.host) })
  await writeRemoteFile(sftp, marker, `${payload.digest}\n`, { mode: 0o644, owner, timeoutMs: 60_000 })
  return { ok: true, pushed: published.written.length > 0, digest: payload.digest, ...published }
}

/** Stage both Claude kernels on a fresh node slot without changing its guest selector. */
export async function stageFreshClaudeKernels(vm, projectRoot) {
  const session = await nodeSession(vmNodeId(vm))
  await prepareRemoteDir(session, vm)
  const wrap = await pushLiveWrap(vm, projectRoot, session, { required: true })
  if (!wrap.ok) throw Object.assign(new Error(wrap.error || wrap.code), { code: wrap.code })
  const crag = await pushCragSlot(vm, projectRoot, session, { required: true })
  return { ok: true, wrap, crag }
}

/** Stop-accept install: both kernels land in slot-bin. The live entry is renamed over, never unlinked. */
export async function pushKernelSelection(vm, projectRoot, kernel) {
  if (!vmNodeId(vm)) return { ok: false, code: 'not_cluster_slot', error: '不是集群槽' }
  const session = await nodeSession(vmNodeId(vm))
  await prepareRemoteDir(session, vm)
  const wrap = await pushLiveWrap(vm, projectRoot, session, { required: kernel !== 'crag' })
  if (!wrap.ok) return wrap
  let crag = { ok: true, pushed: false }
  const requireCrag = kernel === 'crag' || isKvmRuntime(vm)
  try {
    crag = await pushCragSlot(vm, projectRoot, session, { required: requireCrag })
  } catch (error) {
    if (requireCrag) {
      return {
        ok: false,
        code: error?.code || 'kernel_materialize_failed',
        error: String(error?.message || error).slice(0, 300),
      }
    }
  }
  if (isKvmRuntime(vm)) {
    await pushKvmKernelSelector(vm, session, kernel)
  }
  return { ok: true, wrap, crag }
}

/** One-way Panel SSOT projection: push the panel's authoritative credential as read-only (0400). */
export async function pushSlotCredentials(vm, slotDir, session = null) {
  const s = session || (await nodeSession(vmNodeId(vm)))
  await prepareRemoteDir(s, vm)
  isolateLocalEgressCredential(path.join(slotDir, 'cli-home'), vm)
  const local = path.join(slotDir, CREDENTIALS)
  if (!fs.existsSync(local)) return { pushed: false, reason: 'local_missing' }
  const sanitized = stripSlotCredentialEmailBytes(fs.readFileSync(local))
  if (sanitized.changed) stripWorkerCredentialEmail(path.join(slotDir, 'cli-home'))
  const sftp = await openSftp(s.client)
  const remote = remoteSlotDir(s.host, vm.id)
  await writeRemoteFile(sftp, `${remote}/${remoteSlotPath(CREDENTIALS)}`, sanitized.data, {
    mode: REMOTE_CREDENTIAL_MODE,
    owner: ownerFor(s, vm),
  })
  // Official CLI reads ~/.claude/.credentials.json; one store, same as local slots.
  if (!isCodexVm(vm)) {
    await remoteSymlink(sftp, 'credentials.json', `${remote}/claude/.credentials.json`)
    const owner = ownerFor(s, vm)
    for (const rel of ['cli-home/.claude/.claude.json', 'cli-home/.claude.json']) {
      const profilePath = path.join(slotDir, rel)
      if (!fs.existsSync(profilePath)) continue
      try {
        const profileBytes = fs.readFileSync(profilePath)
        await writeRemoteFile(sftp, `${remote}/${remoteSlotPath(rel)}`, profileBytes, {
          mode: REMOTE_FILE_MODE,
          owner,
        })
      } catch {}
    }
  }
  const vmPath = path.join(path.dirname(slotDir), `${vm.id}.json`)
  if (fs.existsSync(vmPath)) {
    let record = readJsonCached(vmPath)
    // Only fill missing presence metadata; never clear an existing auth cooldown on unchanged credentials.
    if (!hasCredentialPresence(record?.claude)) {
      record = mirrorWorkerCredentialsToVm(vmPath, path.join(slotDir, 'cli-home'))
    }
    if (record) vm.claude = record.claude
  }
  return { pushed: true }
}

/**
 * Start/reload reconcile under Panel SSOT: the control plane's credential is
 * always authoritative and is one-way projected down to the node read-only.
 */
export async function reconcileSlotCredentials(vm, slotDir, session = null) {
  return pushSlotCredentials(vm, slotDir, session)
}

/** Point the node official CLI at worker credentials.json without rewriting its bytes. */
export async function ensureRemoteOfficialCredentialLink(vm, slotDir, session = null) {
  const s = session || (await nodeSession(vmNodeId(vm)))
  const remoteCred = `${remoteSlotDir(s.host, vm.id)}/${remoteSlotPath(CREDENTIALS)}`
  const sftp = await openSftp(s.client)
  const regular = await new Promise((resolve, reject) => {
    sftp.lstat(remoteCred, (error, stat) => {
      if (error?.code === 2) return resolve(null)
      if (error) return reject(error)
      resolve(stat.isFile())
    })
  })
  if (regular === null) return { linked: false, reason: 'remote_missing' }
  if (!regular) return { linked: false, reason: 'remote_not_regular' }
  await remoteSymlink(sftp, 'credentials.json', `${path.posix.dirname(remoteCred)}/.credentials.json`)
  return { linked: true }
}

const queues = new Map()

// Startup can exhaust a node's SSH MaxSessions; retry without racing later writes.
const SLOT_PUSH_RETRY_DELAYS_MS = Object.freeze([1_000, 5_000, 15_000])

function jittered(ms) {
  return Math.round(ms * (0.75 + Math.random() * 0.5))
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms).unref?.())
}

/** Fire-and-forget push, serialized per VM so a slow push never races the next one. */
export function queueSlotPush(
  vm,
  slotDir,
  sets,
  { logger = console, push = pushSlotFiles, retryDelaysMs = SLOT_PUSH_RETRY_DELAYS_MS, wait = sleep } = {},
) {
  const prev = queues.get(vm.id) || Promise.resolve()
  const next = prev
    .catch(() => {})
    .then(async () => {
      for (let attempt = 0; ; attempt += 1) {
        try {
          return await push(vm, slotDir, sets)
        } catch (err) {
          if (err?.code === 'host_key_mismatch' || err?.code === 'auth_failed' || attempt >= retryDelaysMs.length) {
            throw err
          }
          logger.warn(
            JSON.stringify({
              event: 'remote_slot_push_retry',
              vm_id: vm.id,
              sets,
              attempt: attempt + 1,
              error: String(err?.message || err),
            }),
          )
          // Re-read local files on every attempt so a retry publishes the newest copy.
          await wait(jittered(retryDelaysMs[attempt]))
        }
      }
    })
    .catch((err) => {
      logger.warn(
        JSON.stringify({ event: 'remote_slot_push_failed', vm_id: vm.id, sets, error: String(err?.message || err) }),
      )
    })
    .finally(() => {
      if (queues.get(vm.id) === next) queues.delete(vm.id)
    })
  queues.set(vm.id, next)
  return next
}

/** Delete the node-side slot tree (explicit delete / factory reset only). */
export async function removeRemoteSlotDir(vm, session) {
  const dir = remoteSlotDir(session.host, vm.id)
  await runRemote(session.client, `rm -rf ${shellQuote(dir)}`, { timeoutMs: 60_000 })
  forgetRemoteDir(session.client, vm.id)
}
