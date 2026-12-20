#!/usr/bin/env node
import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { pathToFileURL } from 'node:url'
import { execFileSync } from 'node:child_process'
import { setTimeout as delay } from 'node:timers/promises'
import { CRAG_PINNED_RELEASES, pullKernelRelease } from '../node/src/lib/admin/kernel-catalog.mjs'
import { compareSemver, normalizeVersion } from '../node/src/lib/admin/release.mjs'
import { listVmRecordFiles } from '../node/src/lib/vm/vm-file.mjs'
import { isCodexVm } from '../node/src/lib/vm/vm-kind.mjs'
import {
  isCragDebian13Kernel,
  isCustomOsSlot,
  resolveHostSharedStoreDir,
} from '../node/src/lib/vm/custom-os-runtime.mjs'
import { resolveKernelDataplane, resolveCragKernelVersion } from '../node/src/lib/vm/slot-engine.mjs'
import {
  cragSlotArch,
  cragTargetArch,
  cragV2PackageRoot,
  resolveSharedStoreCragCurrentDir,
  sharedStoreCragWouldChange,
  stageCragV2Tree,
  syncSharedStoreCrag,
  verifyCragV2Tree,
} from '../node/src/lib/vm/wrap-cli-runtime.mjs'
import { rustKernelHealth } from '../node/src/lib/transport/rust-kernel-client.mjs'
import { slotExec } from '../node/src/lib/vm/slot-runtime.mjs'
import {
  cragSlotHealthy,
  matchingCragTree,
  runningCragCoreHashes,
  waitForCragCore,
} from '../node/src/lib/vm/crag-core-check.mjs'

// Kept as a named export for callers and tests; the implementation now ships
// with the control plane under src/lib so the panel can reuse it.
export const runningCragHashes = runningCragCoreHashes

function records(root) {
  return listVmRecordFiles(path.join(root, 'vms'))
    .sort()
    .map((name) => {
      const vm = JSON.parse(fs.readFileSync(path.join(root, 'vms', name), 'utf8'))
      if (`${vm.id}.json` !== name) throw new Error('vm_record_invalid')
      return vm
    })
}

export function cragUpdateInventory(root, routing) {
  const vms = records(root)
  const targetArch = cragTargetArch(root)
  const activeArchs = new Set([targetArch])
  for (const vm of vms) {
    if (
      !isCodexVm(vm) &&
      resolveKernelDataplane(vm, routing) === 'crag' &&
      resolveCragKernelVersion(vm, routing) === 'v2'
    ) {
      const arch = cragSlotArch(root, vm)
      if (arch && arch !== 'darwin') activeArchs.add(arch)
    }
  }
  return vms.map((vm) => {
    const active =
      !isCodexVm(vm) && resolveKernelDataplane(vm, routing) === 'crag' && resolveCragKernelVersion(vm, routing) === 'v2'
    const installed = path.join(root, 'vms', vm.id, 'cli-home/.kin/crag-v2')
    const slotArch = !isCodexVm(vm) && !vm.node_id ? cragSlotArch(root, vm) : ''
    const cached = Boolean(slotArch && slotArch !== 'darwin' && activeArchs.has(slotArch) && fs.existsSync(installed))
    return { vm, installed, action: active ? 'sync' : cached ? 'cache' : 'skip' }
  })
}

// Existing non-CRAG slots can retain a dormant package. Refresh only that
// directory, never their kernel wrapper, configuration, identity or selection.
function refreshCachedPackage(src, dest, arch, verifyOpts = {}) {
  const parent = fs.lstatSync(path.dirname(dest))
  if (!parent.isDirectory() || fs.lstatSync(dest).isSymbolicLink()) throw new Error('crag_cache_path_invalid')
  const staged = stageCragV2Tree(src, dest, { arch, ...verifyOpts })
  if (!staged.ok) throw new Error(staged.code)
  try {
    const own = (dir) => {
      for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
        const file = path.join(dir, entry.name)
        if (entry.isDirectory()) own(file)
        else fs.chownSync(file, parent.uid, parent.gid)
      }
      fs.chownSync(dir, parent.uid, parent.gid)
    }
    own(dest)
  } catch (error) {
    staged.rollback()
    throw error
  }
  staged.commit()
}

const CRAG_PAYLOAD_TAG_RE = /^payload-\d{4}\.\d{2}\.\d{2}-crag-(\d+\.\d+\.\d+(?:-[A-Za-z0-9.]+)?)$/

function matchLocalPinnedCrag(root, arch, { tag = '', latest = false, verifyOpts = {} } = {}) {
  if (latest) return null
  let doc
  try {
    doc = JSON.parse(fs.readFileSync(path.join(root, 'deploy/payload.json'), 'utf8'))
  } catch {
    return null
  }
  const pinnedTag = typeof doc?.crag_release === 'string' ? doc.crag_release.trim() : ''
  if (!pinnedTag) return null
  const tagMatch = CRAG_PAYLOAD_TAG_RE.exec(pinnedTag)
  const pinnedVersion = tagMatch ? tagMatch[1] : ''
  if (tag && tag !== pinnedTag && (!pinnedVersion || (tag !== pinnedVersion && tag !== `v${pinnedVersion}`))) {
    return null
  }
  const manifestEntry = Array.isArray(doc?.files)
    ? doc.files.find((item) => item?.path === `share/crag/kernels/v2/${arch}/manifest.json`)
    : null
  const known = arch === 'amd64' && CRAG_PINNED_RELEASES.find((entry) => entry.tag === pinnedTag)
  const expectedManifestSha = manifestEntry?.sha256 || known?.manifestSha256 || ''
  if (!expectedManifestSha) return null

  let pkgSrc
  try {
    pkgSrc = cragV2PackageRoot(root, arch)
  } catch {
    return null
  }
  if (!pkgSrc) return null
  const verified = verifyCragV2Tree(pkgSrc, { arch, ...verifyOpts })
  if (!verified.ok) return null

  const actualManifestSha = crypto
    .createHash('sha256')
    .update(fs.readFileSync(path.join(pkgSrc, 'manifest.json')))
    .digest('hex')
  if (actualManifestSha !== expectedManifestSha) return null

  const auth = doc?.crag_authorization
  if (auth && typeof auth === 'object') {
    if (
      (auth.issuer_public_key_id && verified.manifest?.authorization?.public_key_id !== auth.issuer_public_key_id) ||
      (auth.payload_key_id && verified.manifest?.payload?.key_id !== auth.payload_key_id)
    ) {
      return null
    }
  }
  const version = normalizeVersion(verified.manifest?.software_version) || pinnedVersion
  return {
    ok: true,
    cached: true,
    release: {
      tag: version ? `v${version}` : pinnedTag,
      ...(version ? { version } : {}),
      payload_tag: pinnedTag,
      source: 'local_cache',
    },
  }
}

export async function updateCrag(
  root,
  {
    tag = '',
    latest = false,
    api,
    pull = pullKernelRelease,
    health = rustKernelHealth,
    coreHashes = runningCragCoreHashes,
    coreWait = {},
  } = {},
) {
  const base = path.join(root, 'share/crag/kernels/v2')
  fs.mkdirSync(base, { recursive: true })
  const lock = path.join(base, '.update-lock')
  fs.mkdirSync(lock, { mode: 0o700 })
  try {
    const routingPath = fs.existsSync(path.join(root, 'config/routing.json'))
      ? path.join(root, 'config/routing.json')
      : path.join(root, 'src/config/routing.json')
    const routing = JSON.parse(fs.readFileSync(routingPath, 'utf8'))
    const inventory = cragUpdateInventory(root, routing)
    const targetArch = cragTargetArch(root)
    const storeFor = (storeArch) => resolveHostSharedStoreDir(root, { storeArch })
    const storeRoot = storeFor(targetArch)
    const verifyOptsFor = (arch, vm = null) => {
      const storeRoot = storeFor(arch)
      const customOs = vm ? isCustomOsSlot(vm) : Boolean(storeRoot && fs.existsSync(storeRoot))
      return {
        arch,
        ...(customOs && storeRoot ? { allowUnbundledStore: true, sharedClaudeStoreRoot: storeRoot } : {}),
      }
    }
    const localHit = matchLocalPinnedCrag(root, targetArch, {
      tag,
      latest: Boolean(latest),
      verifyOpts: verifyOptsFor(targetArch),
    })
    const pulled = localHit || (await pull(root, { kernel: 'crag', tag, latest: Boolean(latest) }))
    if (!pulled.ok) throw new Error(pulled.code === 'crag_v2_asset_missing' ? pulled.error : pulled.code || 'crag_pull_failed')
    const extraArchs = new Set()
    for (const { vm, action } of inventory) {
      if (action !== 'sync') continue
      const slotArch = cragSlotArch(root, vm)
      if (slotArch && slotArch !== 'darwin' && slotArch !== targetArch) extraArchs.add(slotArch)
    }
    const pinnedTag = pulled.release?.payload_tag || pulled.release?.tag || tag
    for (const arch of extraArchs) {
      const extraHit = matchLocalPinnedCrag(root, arch, {
        tag: pinnedTag,
        latest: !pinnedTag && Boolean(latest),
        verifyOpts: verifyOptsFor(arch),
      })
      const extraPulled =
        extraHit ||
        (await pull(
          root,
          { kernel: 'crag', tag: pinnedTag, latest: !pinnedTag && Boolean(latest) },
          { arch, platform: 'linux', dockerDefaultPlatform: `linux/${arch}` },
        ))
      if (!extraPulled.ok) throw new Error(extraPulled.code || 'crag_pull_failed')
    }
    const usesSharedStoreFor = (vm) =>
      Boolean(
        !vm?.node_id &&
          isCustomOsSlot(vm) &&
          (isCragDebian13Kernel(vm?.kernel) || fs.existsSync(storeFor(cragSlotArch(root, vm)))),
      )
    const packagesByArch = new Map()
    const packageForArch = (arch) => {
      const resolvedArch = arch || targetArch
      if (packagesByArch.has(resolvedArch)) return packagesByArch.get(resolvedArch)
      const pkgSrc = cragV2PackageRoot(root, resolvedArch)
      const pkgVerified = verifyCragV2Tree(pkgSrc, verifyOptsFor(resolvedArch))
      if (!pkgVerified.ok) throw new Error(pkgVerified.code)
      const pkg = {
        src: pkgSrc,
        manifest: fs.readFileSync(path.join(pkgSrc, 'manifest.json')),
        expectedCore: pkgVerified.manifest.payload.plaintext_sha256,
        version: normalizeVersion(pkgVerified.manifest.software_version || pulled.release?.version),
      }
      packagesByArch.set(resolvedArch, pkg)
      return pkg
    }
    const primaryPkg = packageForArch(targetArch)
    const { manifest } = primaryPkg
    // A panel upgrade may have advanced individual slots beyond the app pin.
    // Only an explicit version request authorizes rolling those slots back.
    if (!tag) {
      for (const entry of inventory) {
        const { vm, action, installed } = entry
        if (action === 'skip') continue
        const arch = cragSlotArch(root, vm)
        const verified = vm.node_id
          ? null
          : verifyCragV2Tree(installed, { ...verifyOptsFor(arch, vm), allowPreviousClaude: true })
        const installedVersion = vm.node_id
          ? vm.kernel_installation?.kernel === 'crag' && vm.kernel_installation.version
          : verified.ok && verified.manifest.software_version
        const current = normalizeVersion(installedVersion)
        const target = packageForArch(arch).version
        if (current && target && compareSemver(current, target) > 0) {
          entry.action = 'skip'
          entry.reason = 'newer_version'
        }
      }
    }
    const matchingTree = (dir, vm) => {
      const slotArch = vm ? cragSlotArch(root, vm) : targetArch
      const pkg = packageForArch(slotArch)
      const verifyOpts = verifyOptsFor(slotArch, vm)
      return matchingCragTree(dir, pkg.manifest, {
        verify: (treeDir) => verifyCragV2Tree(treeDir, { ...verifyOpts, allowPreviousClaude: true }),
      })
    }
    const matchingSharedStore = (vm) => {
      if (!usesSharedStoreFor(vm)) return true
      const slotArch = cragSlotArch(root, vm)
      const pkg = packageForArch(slotArch)
      return !sharedStoreCragWouldChange(pkg.src, storeFor(slotArch), slotArch, verifyOptsFor(slotArch, vm))
    }
    const matchingCore = (hashes, vm) => {
      const expectedCore = packageForArch(vm ? cragSlotArch(root, vm) : targetArch).expectedCore
      return hashes.length === 1 && hashes[0] === expectedCore
    }

    const targets = []
    for (const { vm, action, installed } of inventory) {
      if (action !== 'sync') continue
      if (
        !vm.node_id &&
        matchingTree(installed, vm) &&
        matchingSharedStore(vm) &&
        (vm.status === 'stopped' || (vm.status === 'running' && matchingCore(await coreHashes(vm), vm)))
      )
        continue
      targets.push({ id: vm.id, kernel: 'crag' })
    }

    const results = new Map()
    if (targets.length) {
      const { payload_tag, tag: releaseTag } = pulled.release || {}
      if (!payload_tag && !releaseTag) throw new Error('crag_release_pin_missing')
      const pin = payload_tag ? { payload_tag } : { expected_tag: releaseTag }
      const receipt = await api('/api/panel/kernels/crag-update', {
        targets: targets.map((target) => ({ ...target, ...pin })),
        background: true,
      })
      if (!receipt?.job_id) throw new Error('crag_install_unconfirmed')
      const endpoint = `/api/panel/kernels/install?${new URLSearchParams({ job_id: receipt.job_id })}`
      const deadline = Date.now() + 15 * 60_000
      let report
      while (Date.now() < deadline) {
        const job = await api(endpoint)
        if (job.state === 'completed') {
          report = job.report
          break
        }
        if (job.state !== 'running') break
        await delay(1000)
      }
      if (!Array.isArray(report?.items) || report.items.length !== targets.length)
        throw new Error('crag_install_unconfirmed')
      for (const item of report.items) results.set(item.id, item)
      const deferredBusy = []
      const failed = targets.flatMap(({ id }) => {
        const item = results.get(id)
        if (item?.ok === false && item?.code === 'crag_slot_not_idle') {
          deferredBusy.push(id)
          return []
        }
        if (item?.ok !== true) return [`${id}:${item?.code || 'crag_install_unconfirmed'}`]
        if (payload_tag && item.payload_tag !== payload_tag) return [`${id}:crag_payload_changed`]
        return []
      })
      if (failed.length || (report.ok !== true && deferredBusy.length === 0)) {
        throw new Error(`crag_install_failed:${failed.join(',')}`)
      }
    }

    const deferredBusyIds = []
    const items = []
    for (const { vm, action, installed, reason } of inventory) {
      const result = results.get(vm.id)
      const status = result?.status ?? vm.status
      if (result?.ok === false && result?.code === 'crag_slot_not_idle') {
        deferredBusyIds.push(vm.id)
        items.push({
          id: vm.id,
          action,
          status,
          node_id: vm.node_id || null,
          ok: false,
          deferred: true,
          code: 'crag_slot_not_idle',
          reason: 'slot_not_idle',
        })
        continue
      }
      const item = { id: vm.id, action, status, node_id: vm.node_id || null, ok: true }
      if (reason) item.reason = reason
      const slotArch = cragSlotArch(root, vm)
      if (action === 'cache' && !matchingTree(installed, vm))
        refreshCachedPackage(packageForArch(slotArch).src, installed, slotArch, verifyOptsFor(slotArch, vm))
      if (action !== 'skip' && !vm.node_id && !matchingTree(installed, vm))
        throw new Error(`crag_installed_hash_mismatch:${vm.id}`)
      if (action === 'sync' && !matchingSharedStore(vm)) throw new Error(`crag_shared_store_mismatch:${vm.id}`)
      if (action === 'sync' && vm.node_id) {
        item.verified_by = 'panel_install'
      } else if (action === 'sync' && status === 'running') {
        const current = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${vm.id}.json`), 'utf8'))
        if (current.node_id) throw new Error(`crag_inventory_changed:${vm.id}`)
        const expectedCore = packageForArch(slotArch).expectedCore
        const core = await waitForCragCore(current, expectedCore, { coreHashes, sleep: delay, ...coreWait })
        if (!core.ok) throw new Error(`${core.code}:${vm.id}`)
        if (!(await cragSlotHealthy(slotExec(root, current), { health })))
          throw new Error(`crag_slot_not_healthy:${vm.id}`)
        // Cores spawn lazily. With the installed tree already hash-verified,
        // a slot that has none up yet is pending, not inconsistent.
        if (core.state === 'verified') item.running_core_sha256 = core.sha
        else item.core_pending = true
      }
      items.push(item)
    }

    // Keep host shared store (CRAG + native Claude Code) up to date when store/
    // already exists even if there are no active custom-os CRAG slots in inventory.
    let sharedStoreSynced = false
    const hasActiveCustomOsCragSlots = inventory.some(
      (entry) => entry.action === 'sync' && usesSharedStoreFor(entry.vm),
    )
    if (!hasActiveCustomOsCragSlots && storeRoot && fs.existsSync(storeRoot)) {
      const storeVerifyOpts = verifyOptsFor(targetArch)
      if (sharedStoreCragWouldChange(primaryPkg.src, storeRoot, targetArch, storeVerifyOpts)) {
        let storeIsNewer = false
        if (!tag && primaryPkg.version) {
          try {
            const curStoreDir = resolveSharedStoreCragCurrentDir(storeRoot)
            const curStoreManifest = curStoreDir
              ? JSON.parse(fs.readFileSync(path.join(curStoreDir, 'manifest.json'), 'utf8'))
              : null
            const curStoreVer = normalizeVersion(curStoreManifest?.software_version)
            if (curStoreVer && compareSemver(curStoreVer, primaryPkg.version) > 0) storeIsNewer = true
          } catch {}
        }
        if (!storeIsNewer) {
          const synced = syncSharedStoreCrag(root, { arch: targetArch, srcDir: primaryPkg.src, createIfMissing: false })
          if (!synced.ok) throw new Error(synced.code || 'crag_v2_store_sync_failed')
          sharedStoreSynced = synced.changed === true
        }
      }
    }

    return {
      ok: true,
      ...(localHit ? { cached: true } : {}),
      ...(deferredBusyIds.length ? { partial: true, deferred: deferredBusyIds } : {}),
      ...(sharedStoreSynced ? { shared_store_synced: true } : {}),
      release: pulled.release,
      manifest_sha256: crypto.createHash('sha256').update(manifest).digest('hex'),
      items,
    }
  } finally {
    fs.rmdirSync(lock)
  }
}

export function localPanelApi(root) {
  let text = ''
  try {
    text = fs.readFileSync(path.join(root, '.env'), 'utf8')
  } catch (error) {
    if (error.code !== 'ENOENT') throw error
  }
  const env = Object.fromEntries(
    text
      .split(/\r?\n/)
      .filter((line) => /^[A-Z_][A-Z_0-9]*=/.test(line))
      .map((line) => [line.slice(0, line.indexOf('=')), line.slice(line.indexOf('=') + 1).replace(/^['"]|['"]$/g, '')]),
  )
  const service = {}
  if (!(process.env.VM2API_API_KEY || process.env.KIN_API_KEY || env.VM2API_API_KEY || env.KIN_API_KEY)) {
    // Native systemd installs need not have a project .env. Read only the
    // existing service's key/port, never copy or print its full environment.
    try {
      const pid = execFileSync('systemctl', ['show', 'vm2api.service', '-p', 'MainPID', '--value'], {
        encoding: 'utf8',
        timeout: 5000,
        stdio: ['ignore', 'pipe', 'pipe'],
      }).trim()
      if (!/^[1-9]\d*$/.test(pid)) throw new Error('control_service_not_running')
      for (const line of fs.readFileSync(`/proc/${pid}/environ`, 'utf8').split('\0')) {
        const index = line.indexOf('=')
        const name = line.slice(0, index)
        if (['VM2API_API_KEY', 'KIN_API_KEY', 'PORT'].includes(name)) service[name] = line.slice(index + 1)
      }
    } catch (cause) {
      throw new Error('panel_api_key_missing: provide VM2API_API_KEY or KIN_API_KEY', { cause })
    }
  }
  const key =
    process.env.VM2API_API_KEY ||
    process.env.KIN_API_KEY ||
    env.VM2API_API_KEY ||
    env.KIN_API_KEY ||
    service.VM2API_API_KEY ||
    service.KIN_API_KEY
  if (!key) throw new Error('panel_api_key_missing')
  const port = process.env.PORT || env.PORT || service.PORT || '8787'
  if (!/^\d+$/.test(port)) throw new Error('panel_port_invalid')
  return async (endpoint, body) => {
    const response = await fetch(`http://127.0.0.1:${port}${endpoint}`, {
      method: body === undefined ? 'GET' : 'POST',
      redirect: 'error',
      signal: AbortSignal.timeout(120_000),
      headers: { Authorization: `Bearer ${key}`, 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
    })
    const result = await response.json()
    if (!response.ok || result.ok !== true || !result.data)
      throw new Error(`panel_api_failed:${endpoint}:${response.status}:${result.error?.code || 'unknown'}`)
    return result.data
  }
}

export function parseUpdateCragArgs(argv = process.argv.slice(2)) {
  let latest = false
  const positional = []
  for (const arg of argv) {
    if (arg === '--latest') latest = true
    else positional.push(arg)
  }
  return {
    root: path.resolve(positional[0] || process.env.KIN_PROJECT_ROOT || '/opt/vm2api'),
    tag: positional[1] || '',
    latest,
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  const { root, tag, latest } = parseUpdateCragArgs(process.argv.slice(2))
  try {
    console.log(JSON.stringify(await updateCrag(root, { tag, latest, api: localPanelApi(root) })))
  } catch (error) {
    console.error(`CRAG update failed: ${error.message}; check slot state before submitting another update`)
    process.exitCode = error.message === 'crag_purchase_required' ? 3 : 1
  }
}
