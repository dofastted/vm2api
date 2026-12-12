import fs from 'node:fs'
import path from 'node:path'
import { hostMapEntries } from './host-path.mjs'
import { isValidVmId } from './vm-file.mjs'

function isTrustedDirectory(st) {
  return st.isDirectory() && !(st.mode & 0o022) && (st.uid === 0 || st.uid === process.getuid())
}

// A new local Claude Docker slot has no recorded sockets yet. When vms/ is on
// a Windows 9p share, prefer a separately mounted Linux run/ volume if present.
// Record both the worker directory (JS) and kernel socket (Rust CRAG gate).
export function newCragSlotRunPaths(projectRoot, vm, { mounts = hostMapEntries, statfs = fs.statfsSync } = {}) {
  if (
    process.platform !== 'linux' ||
    process.env.KIN_SLOT_RUN_ROOT?.trim() ||
    vm.node_id ||
    vm.dataplane !== 'crag' ||
    vm.runtime?.type !== 'docker' ||
    !isValidVmId(vm.id) ||
    ['worker_run_dir', 'worker_socket', 'worker_token_file', 'kernel_socket'].some((key) => vm.runtime[key])
  ) {
    return {}
  }

  const run = path.join(projectRoot, 'run')
  const slots = path.join(run, 'slots')
  const dir = path.join(slots, vm.id)
  try {
    if (statfs(path.join(projectRoot, 'vms')).type !== 0x01021997) return {}
    // An image-layer directory is invisible to sibling slot containers. Only
    // select an explicit mount which their host-path mapper can translate.
    if (!mounts({ projectRoot }).some((m) => m.destination === run)) return {}
    // Supported persistent Linux filesystems: ext family, XFS and Btrfs.
    if (![0xef53, 0x58465342, 0x9123683e].includes(statfs(run).type)) return {}
    if (fs.realpathSync(run) !== run) return {}
    const parent = fs.lstatSync(slots, { throwIfNoEntry: false })
    if (parent && !isTrustedDirectory(parent)) return {}
    if (fs.lstatSync(dir, { throwIfNoEntry: false })) return {}
    if (!isTrustedDirectory(fs.statSync(run))) return {}
    fs.accessSync(parent ? slots : run, fs.constants.W_OK | fs.constants.X_OK)
  } catch {
    return {}
  }
  return {
    worker_run_dir: dir,
    worker_socket: path.join(dir, 'worker.sock'),
    worker_token_file: path.join(dir, 'internal.token'),
    kernel_socket: path.join(dir, 'kernel.sock'),
  }
}

export function applyRunPlacement(vm, paths) {
  if (!paths.kernel_socket) return
  Object.assign(vm.runtime, paths)
  vm.kernel_socket = paths.kernel_socket
  vm.runtime.run_placement = 'local-linux-volume'
}

export function recordedRunPlacement(root, vm) {
  if (vm.runtime?.run_placement !== 'local-linux-volume' || !isValidVmId(vm.id) || vm.node_id) return {}
  const dir = path.join(root, 'run', 'slots', vm.id)
  const paths = {
    worker_run_dir: dir,
    worker_socket: path.join(dir, 'worker.sock'),
    worker_token_file: path.join(dir, 'internal.token'),
    kernel_socket: path.join(dir, 'kernel.sock'),
  }
  return Object.keys(paths).every((key) => vm.runtime[key] === paths[key]) ? paths : {}
}

export function removeRecordedRunPlacement(root, vm) {
  const dir = recordedRunPlacement(root, vm).worker_run_dir
  if (!dir || !fs.lstatSync(dir, { throwIfNoEntry: false })) return
  if (fs.realpathSync(dir) !== dir || !isTrustedDirectory(fs.lstatSync(path.dirname(dir)))) {
    throw new Error('unexpected slot run directory')
  }
  fs.rmSync(dir, { recursive: true, force: true })
}
