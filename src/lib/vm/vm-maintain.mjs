/**
 * Unified VM maintenance and remediation engine.
 *
 * Inspects live VMs across DB/vms/*.json inventory, Docker/KVM container runtime,
 * host slot-state.ext4 / disk.qcow2 sizes, and guest `df` occupancy; batch-migrates
 * legacy config/logical/circuit drift; and performs safe rolling offline disk
 * expansion (e2fsck -f -p + truncate + resize2fs / qemu-img resize) before ENOSPC.
 */
import fs from 'node:fs'
import path from 'node:path'
import { execFileSync } from 'node:child_process'
import { getDb, isDbOpen } from '../db/database.mjs'
import { VmsRepo } from '../db/repos/vms-repo.mjs'
import { AccountRuntimeRepo } from '../db/repos/account-runtime-repo.mjs'
import { migrateScheduleRecord } from '../pool/schedule-state.mjs'
import { accountIdOf } from '../pool/pool-scheduler.mjs'
import { isCustomKvmMode } from './custom-os-runtime.mjs'
import { hasBoundExit } from './egress.mjs'
import { reconcileFleet } from './fleet-reconcile.mjs'
import { toHostPath } from './host-path.mjs'
import { ensureKvmMachineRecord, kvmEnvMapIncomplete, readDockerContainerEnv } from './kvm-machine.mjs'
import {
  ensureSlotSmbios,
  isMaxTierVm,
  slotDiskGb,
  tierMinDiskGb,
  VM_DISK_GB_MAX,
  VM_DISK_GB_MIN,
} from './machine-spec.mjs'
import { kvmImageForKernel } from './os-catalog.mjs'
import { isKvmRuntime, runtimeKind } from './runtime-kind.mjs'
import { resolveKernelDataplane } from './slot-engine.mjs'
import { slotExecArgv } from './slot-exec.mjs'
import { slotHome } from './slot-identity.mjs'
import { slotHost } from './slot-host.mjs'
import { withSlotMaintenance } from './slot-maintenance.mjs'
import { startSlotReady, stopSlot } from './slot-runtime.mjs'
import { flushVmDbSyncAsync, reconcileVms, syncVmFile } from './vm-db-sync.mjs'
import { isValidVmId, withVmLock } from './vm-file.mjs'
import { isCodexVm } from './vm-kind.mjs'
import { getVm, listVms, patchVmRecord } from './vm-registry.mjs'
import { containerName, inspectContainerOutcome, slotContainerImageMismatch } from './vm-runtime.mjs'
import { inspectWrapCliDir, materializeWrapCli, wrapCliHomeDir } from './wrap-cli-runtime.mjs'

export const MAINTAIN_COMPONENTS = Object.freeze([
  'inventory',
  'config',
  'disk',
  'runtime',
  'crag',
  'telemetry',
  'circuit',
])
export const DEFAULT_DISK_WARN_PCT = 80
export const LEGACY_KVM_QCOW2_FLOOR_GB = 10
const DEFAULT_CONCURRENCY = 2
const GIB = 1024 ** 3
const MIB = 1024 ** 2

function defaultRun(argv, opts = {}) {
  try {
    const stdout = execFileSync(argv[0], argv.slice(1), {
      encoding: 'utf8',
      timeout: opts.timeout ?? 90_000,
      stdio: ['ignore', 'pipe', 'pipe'],
    })
    return { ok: true, code: 0, stdout: String(stdout || '').trim(), stderr: '' }
  } catch (err) {
    return {
      ok: false,
      code: typeof err.status === 'number' ? err.status : -1,
      stdout: String(err.stdout || '').trim(),
      stderr: String(err.stderr || err.message || '').trim(),
    }
  }
}

export function normalizeMaintainComponents(raw) {
  if (raw === undefined || raw === null) return [...MAINTAIN_COMPONENTS]
  if (!Array.isArray(raw) || raw.length === 0) return null
  const out = []
  for (const entry of raw) {
    const item = String(entry || '')
      .trim()
      .toLowerCase()
    if (!MAINTAIN_COMPONENTS.includes(item)) return null
    if (!out.includes(item)) out.push(item)
  }
  return out
}

export function findE2fsTool(tool, { existsSync = fs.existsSync, run = defaultRun } = {}) {
  for (const dir of ['/usr/sbin', '/sbin', '/usr/bin', '/bin']) {
    const candidate = `${dir}/${tool}`
    if (existsSync(candidate)) return candidate
  }
  const which = run(['sh', '-c', `PATH="$PATH:/usr/sbin:/sbin" command -v ${tool}`], { timeout: 5_000 })
  return which.ok && which.stdout ? which.stdout.split(/\r?\n/)[0].trim() : null
}

/** Parse POSIX `df -kP` output into structured KiB stats for the first mounted row. */
export function parseDfPosix(stdout) {
  const lines = String(stdout || '')
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter(Boolean)
  if (lines.length < 2) return null
  for (let i = 1; i < lines.length; i += 1) {
    const parts = lines[i].split(/\s+/)
    if (parts.length < 6) continue
    const totalKb = Number(parts[1])
    const usedKb = Number(parts[2])
    const availKb = Number(parts[3])
    const pctMatch = /^(\d+)%$/.exec(parts[4])
    const mount = parts.slice(5).join(' ')
    if (!Number.isFinite(totalKb) || totalKb <= 0 || !Number.isFinite(usedKb) || !pctMatch) continue
    return {
      filesystem: parts[0],
      total_kb: totalKb,
      used_kb: usedKb,
      avail_kb: Number.isFinite(availKb) ? availKb : Math.max(0, totalKb - usedKb),
      used_pct: Number(pctMatch[1]),
      mount,
    }
  }
  return null
}

export function computeProactiveDiskGb({
  currentTargetGb,
  hostGb = 0,
  hostBytes = 0,
  usedKb = 0,
  usedPct = 0,
  warnPct = DEFAULT_DISK_WARN_PCT,
}) {
  const baseline = Math.max(VM_DISK_GB_MIN, Math.trunc(Number(currentTargetGb) || VM_DISK_GB_MIN))
  const effectivePct = Math.max(0, Math.min(100, Number(usedPct) || 0))
  if (effectivePct < warnPct) return baseline
  const trustedHostBytes = Number.isFinite(hostBytes) && hostBytes > 0 ? hostBytes : 0
  const maxHostKb =
    trustedHostBytes > 0
      ? Math.floor(trustedHostBytes / 1024)
      : (Math.max(0, Math.trunc(Number(hostGb) || 0)) || baseline) * 1024 * 1024
  const rawUsedKb = Number(usedKb)
  const boundedUsedKb = Number.isFinite(rawUsedKb) && rawUsedKb > 0 ? Math.min(rawUsedKb, maxHostKb) : 0
  // Aim to bring post-resize occupancy at or below ~50% when disk usage hits warnPct.
  const hostCapGiB = trustedHostBytes > 0 ? trustedHostBytes / GIB : Math.max(0, Number(hostGb) || 0) || baseline
  const usedGiB = boundedUsedKb > 0 ? boundedUsedKb / (1024 * 1024) : hostCapGiB * (effectivePct / 100)
  const targetForHeadroom = Math.ceil(usedGiB / 0.5)
  const minBump = hostGb > 0 && hostGb >= baseline ? hostGb + 1 : baseline
  return Math.min(VM_DISK_GB_MAX, Math.max(baseline, minBump, targetForHeadroom))
}

function slotTierLabel(vm) {
  if (isMaxTierVm(vm)) return 'max'
  const c = vm?.claude && typeof vm.claude === 'object' ? vm.claude : {}
  const tier = String(c.account_tier || vm?.account_tier || '')
    .trim()
    .toLowerCase()
  return tier || 'default'
}

function targetDiskFloorGb(vm) {
  const tierFloor = tierMinDiskGb(vm)
  if (isKvmRuntime(vm) && !isCustomKvmMode({ vm })) {
    return Math.max(LEGACY_KVM_QCOW2_FLOOR_GB, tierFloor)
  }
  return tierFloor
}

function defaultInspectQcow2(qcow2Path, { run = defaultRun } = {}) {
  const qemuImg = findE2fsTool('qemu-img', { run })
  if (!qemuImg) return null
  const res = run([qemuImg, 'info', '--output=json', qcow2Path], { timeout: 10_000 })
  if (!res.ok || !res.stdout) return null
  try {
    const info = JSON.parse(res.stdout)
    return {
      virtualBytes: Number(info['virtual-size']) || 0,
      actualBytes: Number(info['actual-size']) || 0,
    }
  } catch {
    return null
  }
}

export function inspectLocalHostDisk(vm, projectRoot, routing, ops = {}) {
  if (!vm?.id || vm.node_id || !isKvmRuntime(vm)) {
    return { kind: 'none', host_path: null, host_bytes: null, host_target_bytes: null, undersized: false }
  }
  const kvmDir = path.join(projectRoot, 'vms', vm.id, 'kvm')
  const custom = isCustomKvmMode({ vm })
  const targetGb = Math.max(slotDiskGb(vm, routing), targetDiskFloorGb(vm))
  const targetBytes = targetGb * GIB

  if (custom) {
    const stateImg = path.join(kvmDir, 'slot-state.ext4')
    if (!fs.existsSync(stateImg)) {
      return {
        kind: 'slot-state.ext4',
        host_path: stateImg,
        host_bytes: null,
        host_target_bytes: targetBytes,
        missing: true,
        undersized: false,
      }
    }
    const stat = fs.statSync(stateImg)
    return {
      kind: 'slot-state.ext4',
      host_path: stateImg,
      host_bytes: stat.size,
      host_target_bytes: targetBytes,
      missing: false,
      undersized: stat.size < targetBytes,
    }
  }

  const qcow2Path = path.join(kvmDir, 'disk.qcow2')
  const overlaySizePath = path.join(kvmDir, 'overlay.size')
  if (!fs.existsSync(qcow2Path)) {
    return {
      kind: 'disk.qcow2',
      host_path: qcow2Path,
      host_bytes: null,
      host_target_bytes: targetBytes,
      missing: true,
      undersized: false,
    }
  }
  let virtualBytes = 0
  if (fs.existsSync(overlaySizePath)) {
    const rawGb = Number(fs.readFileSync(overlaySizePath, 'utf8').trim())
    if (Number.isInteger(rawGb) && rawGb > 0) virtualBytes = rawGb * GIB
  }
  const qcowInfo = (ops.inspectQcow2 || defaultInspectQcow2)(qcow2Path, { run: ops.run || defaultRun })
  if (qcowInfo?.virtualBytes > 0) virtualBytes = qcowInfo.virtualBytes
  if (!virtualBytes) virtualBytes = fs.statSync(qcow2Path).size
  return {
    kind: 'disk.qcow2',
    host_path: qcow2Path,
    overlay_size_path: overlaySizePath,
    host_bytes: virtualBytes,
    host_target_bytes: targetBytes,
    missing: false,
    undersized: virtualBytes < targetBytes,
  }
}

export function inspectGuestDiskUsage(vm, { run = defaultRun, execGuestDf } = {}) {
  if (typeof execGuestDf === 'function') return execGuestDf(vm)
  if (!vm?.id || vm.node_id) return null
  const kvm = isKvmRuntime(vm)
  const custom = kvm && isCustomKvmMode({ vm })
  const probes = custom ? ['/var/lib/kin-slot', '/'] : kvm ? ['/'] : [slotHome(vm), '/tmp', '/']
  for (const mountPath of probes) {
    const argv = ['docker', ...slotExecArgv(vm, ['df', '-kP', mountPath], kvm ? { user: '0' } : {})]
    const res = run(argv, { timeout: 8_000 })
    if (!res.ok || !res.stdout) continue
    const parsed = parseDfPosix(res.stdout)
    if (parsed) return parsed
  }
  return null
}

/**
 * Safely expand an offline `slot-state.ext4` image using `e2fsck -f -p` +
 * `truncate` + `resize2fs`. Never truncate an image after a failed resize: it
 * may already contain relocated filesystem data. A persistent marker forces
 * recovery/verification before the image can be booted or treated as resized.
 * Falls back to a one-shot KVM runner container when host `e2fsprogs` is absent
 * (such as inside the `vm2api` control-plane container).
 */
export function resizeSlotStateExt4({
  stateImg,
  targetBytes,
  kvmDir,
  kvmImage,
  projectRoot,
  run = defaultRun,
  findTool = findE2fsTool,
  toHost = toHostPath,
} = {}) {
  if (!stateImg || !fs.existsSync(stateImg)) {
    return { ok: false, code: 'state_disk_missing', error: `state disk missing: ${stateImg}` }
  }
  const currentBytes = fs.statSync(stateImg).size
  if (!Number.isFinite(targetBytes) || targetBytes <= 0) {
    return { ok: false, code: 'invalid_target_bytes', error: 'targetBytes must be positive' }
  }
  const pendingPath = `${stateImg}.resize-pending`
  const recoveryPending = fs.existsSync(pendingPath)
  if (currentBytes >= targetBytes && !recoveryPending) {
    return { ok: true, changed: false, currentBytes, targetBytes }
  }
  targetBytes = Math.max(currentBytes, Math.trunc(targetBytes))

  const e2fsckBin = findTool('e2fsck', { run })
  const resize2fsBin = findTool('resize2fs', { run })
  if (e2fsckBin && resize2fsBin) {
    const fsck = run([e2fsckBin, '-f', '-p', stateImg], { timeout: 60_000 })
    if (fsck.code !== 0 && fsck.code !== 1) {
      return {
        ok: false,
        code: 'e2fsck_failed',
        restartSafe: false,
        error: `e2fsck -f -p failed (exit=${fsck.code}): ${fsck.stderr || fsck.stdout}`,
      }
    }
    try {
      fs.writeFileSync(pendingPath, 'offline filesystem resize requires verification\n')
      fs.truncateSync(stateImg, targetBytes)
    } catch (err) {
      return {
        ok: false,
        code: 'truncate_failed',
        restartSafe: false,
        error: `prepare resize failed: ${err?.message || err}`,
      }
    }
    const resized = run([resize2fsBin, stateImg], { timeout: 120_000 })
    if (!resized.ok) {
      return {
        ok: false,
        code: 'resize2fs_failed',
        restartSafe: false,
        error: `resize2fs failed: ${resized.stderr || resized.stdout}`,
      }
    }
    const verify = run([e2fsckBin, '-fn', stateImg], { timeout: 60_000 })
    if (!verify.ok) {
      return {
        ok: false,
        code: 'e2fsck_verify_failed',
        restartSafe: false,
        error: `post-resize e2fsck -fn failed: ${verify.stderr || verify.stdout}`,
      }
    }
    fs.rmSync(pendingPath, { force: true })
    return { ok: true, changed: true, currentBytes, targetBytes, method: 'local' }
  }

  if (!kvmImage) {
    return {
      ok: false,
      code: 'e2fsprogs_unavailable',
      restartSafe: !recoveryPending,
      error: 'e2fsck/resize2fs and fallback KVM image unavailable',
    }
  }
  const hostKvmDir = toHost(kvmDir || path.dirname(stateImg), { projectRoot })
  const script = [
    'set -eu',
    'img=/slot/kvm/slot-state.ext4',
    'printf \"%s\\n\" \"offline filesystem resize requires verification\" > \"$img.resize-pending\"',
    'cur=$(stat -Lc %s "$img")',
    `tgt=${Math.trunc(targetBytes)}`,
    'rc=0; e2fsck -f -p "$img" || rc=$?',
    'if [ "$rc" -ge 2 ]; then echo "e2fsck failed rc=$rc" >&2; exit 2; fi',
    'if [ "$cur" -lt "$tgt" ]; then truncate -s "$tgt" "$img"; fi',
    'resize2fs "$img"',
    'e2fsck -fn "$img"',
  ].join('; ')
  const dockerRes = run(
    ['docker', 'run', '--rm', '--entrypoint', 'sh', '-v', `${hostKvmDir}:/slot/kvm`, kvmImage, '-c', script],
    { timeout: 180_000 },
  )
  if (!dockerRes.ok) {
    return {
      ok: false,
      code: 'docker_resize_failed',
      // Docker's 125/126/127 mean the helper could not start. Other failures
      // (including a lost/timed-out docker client) may have modified the disk.
      restartSafe: [125, 126, 127].includes(dockerRes.code) && !fs.existsSync(pendingPath),
      error: dockerRes.stderr || dockerRes.stdout || 'container offline resize failed',
    }
  }
  fs.rmSync(pendingPath, { force: true })
  return { ok: true, changed: true, currentBytes, targetBytes, method: 'docker_helper' }
}

export function resizeLegacyQcow2({
  qcow2Path,
  overlaySizePath,
  targetGb,
  kvmDir,
  kvmImage,
  projectRoot,
  run = defaultRun,
  findTool = findE2fsTool,
  toHost = toHostPath,
} = {}) {
  if (!qcow2Path || !fs.existsSync(qcow2Path)) {
    return { ok: false, code: 'qcow2_missing', error: `qcow2 missing: ${qcow2Path}` }
  }
  const qemuImg = findTool('qemu-img', { run })
  if (qemuImg) {
    const res = run([qemuImg, 'resize', qcow2Path, `${targetGb}G`], { timeout: 60_000 })
    if (!res.ok) return { ok: false, code: 'qemu_img_resize_failed', error: res.stderr || res.stdout }
  } else if (kvmImage) {
    const hostKvmDir = toHost(kvmDir || path.dirname(qcow2Path), { projectRoot })
    const dockerRes = run(
      [
        'docker',
        'run',
        '--rm',
        '--entrypoint',
        'qemu-img',
        '-v',
        `${hostKvmDir}:/slot/kvm`,
        kvmImage,
        'resize',
        '/slot/kvm/disk.qcow2',
        `${targetGb}G`,
      ],
      { timeout: 60_000 },
    )
    if (!dockerRes.ok) {
      return { ok: false, code: 'qemu_img_resize_failed', error: dockerRes.stderr || dockerRes.stdout }
    }
  } else {
    return { ok: false, code: 'qemu_img_unavailable', error: 'qemu-img unavailable' }
  }
  if (overlaySizePath) {
    fs.writeFileSync(overlaySizePath, `${targetGb}\n`, 'utf8')
  }
  return { ok: true, changed: true, targetGb }
}

function inspectVmLogicalDrift(vm, { projectRoot, routing, containerEnv, hostDisk = null } = {}) {
  const findings = []
  const plannedActions = []
  const kvm = isKvmRuntime(vm)
  const customKvm = kvm && isCustomKvmMode({ vm })
  const floorGb = kvm ? targetDiskFloorGb(vm) : 0
  const hasMachine = vm.machine && typeof vm.machine === 'object'
  const rawDiskGb = vm.machine?.disk_gb
  const currentDiskGb = Number.isInteger(rawDiskGb) ? rawDiskGb : 0

  let targetDiskGb = null
  if (kvm) {
    const routingDiskGb = slotDiskGb(vm, routing)
    const hostUnderTen =
      !hostDisk ||
      hostDisk.missing ||
      hostDisk.host_bytes === null ||
      hostDisk.host_bytes < LEGACY_KVM_QCOW2_FLOOR_GB * GIB
    const legacyPhantomTen = customKvm && rawDiskGb === LEGACY_KVM_QCOW2_FLOOR_GB && hostUnderTen
    const customUnsetWithTenDefault =
      customKvm && !Number.isInteger(rawDiskGb) && routingDiskGb === LEGACY_KVM_QCOW2_FLOOR_GB

    if (legacyPhantomTen || customUnsetWithTenDefault) {
      const hostCeilingGb =
        hostDisk && !hostDisk.missing && Number.isFinite(hostDisk.host_bytes) && hostDisk.host_bytes >= GIB
          ? Math.ceil(hostDisk.host_bytes / GIB)
          : 0
      targetDiskGb = Math.max(floorGb, hostCeilingGb)
    } else {
      targetDiskGb = customKvm ? routingDiskGb : Math.max(LEGACY_KVM_QCOW2_FLOOR_GB, routingDiskGb)
    }

    if (legacyPhantomTen) {
      findings.push({
        code: 'legacy_default_disk_gb_drift',
        severity: 'fixable',
        detail: `machine.disk_gb=${rawDiskGb} legacy default != ${targetDiskGb}G`,
      })
      plannedActions.push('fix_disk_gb_config')
    } else if (!Number.isInteger(rawDiskGb) || currentDiskGb < floorGb || rawDiskGb > VM_DISK_GB_MAX) {
      const code =
        !customKvm && currentDiskGb < LEGACY_KVM_QCOW2_FLOOR_GB
          ? 'disk_gb_below_legacy_floor'
          : isMaxTierVm(vm) && currentDiskGb < floorGb
            ? 'disk_gb_below_tier_floor'
            : 'disk_gb_drift'
      findings.push({
        code,
        severity: 'fixable',
        detail:
          rawDiskGb > VM_DISK_GB_MAX
            ? `machine.disk_gb=${rawDiskGb} > max ${VM_DISK_GB_MAX}G`
            : `machine.disk_gb=${rawDiskGb ?? 'unset'} < floor ${floorGb}G`,
      })
      plannedActions.push('fix_disk_gb_config')
    }
  }

  const wantProxyCli = hasBoundExit(vm.proxy)
  if (vm.proxy_cli_enabled !== wantProxyCli) {
    findings.push({
      code: 'proxy_cli_enabled_drift',
      severity: 'fixable',
      detail: `proxy_cli_enabled=${String(vm.proxy_cli_enabled)} != ${wantProxyCli}`,
    })
    plannedActions.push('fix_proxy_cli_enabled')
  }

  if (kvm || hasMachine) {
    const clone = structuredClone(vm)
    if (ensureSlotSmbios(clone)) {
      findings.push({
        code: 'smbios_missing',
        severity: 'fixable',
        detail: 'machine.smbios incomplete or missing',
      })
      plannedActions.push('repair_smbios')
    }
  }

  if (vm.schedulable === false && vm.schedule_off !== true && !vm.unschedulable && !vm.schedule_hold) {
    findings.push({
      code: 'legacy_schedule_state',
      severity: 'fixable',
      detail: `legacy schedulable=false (${vm.schedule_disabled_reason || 'unmigrated'})`,
    })
    plannedActions.push('migrate_schedule_fields')
  }

  if (kvm && (!vm.machine?.mac || !vm.machine?.disk_serial)) {
    const probe = structuredClone(vm)
    if (ensureKvmMachineRecord(probe, { containerEnv })) {
      findings.push({
        code: 'kvm_machine_identity_missing',
        severity: 'fixable',
        detail: 'backfill mac/disk_serial from container env or fingerprint',
      })
      plannedActions.push('backfill_kvm_machine_identity')
    }
  }

  if (vm.kernel_restart_pending && vm.status !== 'starting') {
    findings.push({
      code: 'kernel_restart_pending',
      severity: 'warn',
      detail: `kernel restart still required: ${vm.kernel_restart_pending}`,
    })
  }

  if (projectRoot && vm.id && !vm.kernel_operation) {
    const slotDir = path.join(projectRoot, 'vms', vm.id)
    try {
      const leftover = fs.readdirSync(slotDir).filter((name) => name.startsWith('crag-rollback-'))
      if (leftover.length) {
        findings.push({
          code: 'leftover_rollback_dir',
          severity: 'fixable',
          detail: `${leftover.length} stale crag-rollback-* dir(s)`,
        })
        plannedActions.push('cleanup_rollback_dirs')
      }
    } catch {}
  }

  return { findings, plannedActions, targetDiskGb, floorGb }
}

function applyVmLogicalFixes(projectRoot, vm, { targetDiskGb, containerEnv, allowLegacyLower = false } = {}) {
  const applied = []
  const slotDir = path.join(projectRoot, 'vms', vm.id)
  if (!vm.kernel_operation && fs.existsSync(slotDir)) {
    for (const name of fs.readdirSync(slotDir)) {
      if (!name.startsWith('crag-rollback-')) continue
      fs.rmSync(path.join(slotDir, name), { recursive: true, force: true })
      if (!applied.includes('cleanup_rollback_dirs')) applied.push('cleanup_rollback_dirs')
    }
  }

  patchVmRecord(projectRoot, vm.id, (record) => {
    const kvm = isKvmRuntime(record)
    const hasMachine = record.machine && typeof record.machine === 'object'
    if (kvm && Number.isInteger(targetDiskGb) && targetDiskGb >= VM_DISK_GB_MIN && targetDiskGb <= VM_DISK_GB_MAX) {
      const curDiskGb = record.machine?.disk_gb
      if (
        !Number.isInteger(curDiskGb) ||
        curDiskGb < targetDiskGb ||
        curDiskGb > VM_DISK_GB_MAX ||
        (allowLegacyLower && curDiskGb !== targetDiskGb)
      ) {
        record.machine = { ...(hasMachine ? record.machine : {}), disk_gb: targetDiskGb }
        applied.push('fix_disk_gb_config')
      }
    }
    const wantProxyCli = hasBoundExit(record.proxy)
    if (record.proxy_cli_enabled !== wantProxyCli) {
      record.proxy_cli_enabled = wantProxyCli
      applied.push('fix_proxy_cli_enabled')
    }
    if ((kvm || hasMachine) && ensureSlotSmbios(record)) {
      applied.push('repair_smbios')
    }
    if (migrateScheduleRecord(record)) {
      applied.push('migrate_schedule_fields')
    }
    if (kvm && ensureKvmMachineRecord(record, { containerEnv })) {
      applied.push('backfill_kvm_machine_identity')
    }
    return record
  })
  return applied
}

function inspectInventorySync(projectRoot, db) {
  const summary = {
    vm_files: 0,
    db_rows: 0,
    db_upserted: 0,
    db_rebuilt: 0,
    db_drifted_ids: [],
    pruned_pool_members: 0,
  }
  const dir = path.join(projectRoot, 'vms')
  const fileVms = new Map()
  if (fs.existsSync(dir)) {
    for (const file of fs.readdirSync(dir)) {
      if (!file.endsWith('.json') || file === 'active.json') continue
      const id = file.slice(0, -5)
      if (!isValidVmId(id)) continue
      try {
        const vm = JSON.parse(fs.readFileSync(path.join(dir, file), 'utf8'))
        if (vm?.id) fileVms.set(vm.id, { vm, mtimeMs: Math.floor(fs.statSync(path.join(dir, file)).mtimeMs) })
      } catch {}
    }
  }
  summary.vm_files = fileVms.size
  if (!db) return summary

  const repo = new VmsRepo(db)
  const rows = repo.list()
  summary.db_rows = rows.length
  const byId = new Map(rows.map((r) => [r.id, r]))

  for (const [id, entry] of fileVms) {
    const row = byId.get(id)
    const diskDrift = (row?.vm?.machine?.disk_gb ?? null) !== (entry.vm.machine?.disk_gb ?? null)
    const schedDrift = row ? Boolean(row.schedulable) !== (entry.vm.schedulable !== false) : false
    if (!row || (row.file_mtime_ms || 0) < entry.mtimeMs || row.status !== entry.vm.status || diskDrift || schedDrift) {
      summary.db_drifted_ids.push(id)
    }
  }
  for (const row of rows) {
    if (!fileVms.has(row.id) && row.vm) {
      summary.db_drifted_ids.push(row.id)
    }
  }
  return summary
}

function inspectAndMaintainCircuits({
  projectRoot,
  vms,
  db,
  unitCircuit,
  resetCircuitApi,
  apply,
  remediatedIds,
  now = Date.now(),
}) {
  const perVm = new Map()
  const add = (vmId, finding, action, appliedAction = null) => {
    if (!perVm.has(vmId)) perVm.set(vmId, { findings: [], planned: [], applied: [] })
    const bucket = perVm.get(vmId)
    bucket.findings.push(finding)
    if (action) bucket.planned.push(action)
    if (appliedAction) bucket.applied.push(appliedAction)
  }

  if (!db && !unitCircuit) return perVm

  const vmById = new Map(vms.map((v) => [v.id, v]))
  const repo = db ? new AccountRuntimeRepo(db) : null
  const states = repo ? repo.list() : []

  for (const state of states) {
    const vmId = state.vm_id
    if (!vmId || !vmById.has(vmId)) continue
    const vm = vmById.get(vmId)
    const circuit = state.model_states?.__circuit
    const openExpired = circuit?.state === 'open' && Number(circuit.openUntil) > 0 && Number(circuit.openUntil) <= now
    const openOnHealthyOrRemediated =
      (circuit?.state === 'open' || circuit?.state === 'half_open') &&
      (remediatedIds.has(vmId) || (vm.status === 'running' && openExpired))

    if (openExpired || openOnHealthyOrRemediated) {
      add(
        vmId,
        {
          code: openExpired ? 'stale_circuit_expired' : 'stale_circuit_open',
          severity: 'fixable',
          detail: `circuit=${circuit.state} failures=${circuit.failures || 0}`,
        },
        'reset_stale_circuit',
        apply ? 'reset_stale_circuit' : null,
      )
      if (apply) {
        unitCircuit?.reset?.(state.account_id)
        const nextModels = { ...(state.model_states || {}) }
        nextModels.__circuit = { state: 'closed', failures: 0, openUntil: 0 }
        repo.upsert({
          ...state,
          model_states: nextModels,
          status: state.status === 'cooldown' ? 'ready' : state.status || 'ready',
        })
        if (typeof resetCircuitApi === 'function') resetCircuitApi(vmId)
      }
    }

    const hasLiveCred = Boolean(vm.claude?.has_access || vm.claude?.has_refresh)
    if (hasLiveCred && repo.isGrantRevokeCooldown?.(state)) {
      add(
        vmId,
        {
          code: 'stale_grant_revoke_cooldown',
          severity: 'fixable',
          detail: `leftover ${state.cooldown_reason} despite live credential`,
        },
        'clear_grant_revoke_cooldown',
        apply ? 'clear_grant_revoke_cooldown' : null,
      )
      if (apply) repo.clearGrantRevokeCooldown(state.account_id, { vmId })
    }

    const hasExpiredCooldown =
      (state.cooldown_until && state.cooldown_until <= now) ||
      (state.rate_limit_reset_at && state.rate_limit_reset_at <= now) ||
      (state.overload_until && state.overload_until <= now)
    if (hasExpiredCooldown) {
      add(
        vmId,
        {
          code: 'expired_runtime_cooldown',
          severity: 'fixable',
          detail: 'expired account runtime cooldown window',
        },
        'clear_expired_cooldown',
        apply ? 'clear_expired_cooldown' : null,
      )
    }
  }

  if (apply && repo) repo.clearExpired(now)

  // Also inspect in-memory unitCircuit if DB states did not list a VM
  if (unitCircuit) {
    for (const vm of vms) {
      if (isCodexVm(vm)) continue
      const accId = accountIdOf(vm, projectRoot)
      const view = unitCircuit.view?.(accId, now)
      if (!view) continue
      const existing = perVm.get(vm.id)
      const alreadyFound = existing?.findings.some((f) => f.code.startsWith('stale_circuit'))
      if (!alreadyFound && (view.state === 'half_open' || (view.state === 'open' && remediatedIds.has(vm.id)))) {
        add(
          vm.id,
          { code: 'stale_circuit_open', severity: 'fixable', detail: `in-memory circuit=${view.state}` },
          'reset_stale_circuit',
          apply ? 'reset_stale_circuit' : null,
        )
        if (apply) {
          unitCircuit.reset?.(accId)
          if (typeof resetCircuitApi === 'function') resetCircuitApi(vm.id)
        }
      }
    }
  }
  return perVm
}

async function mapPool(items, concurrency, fn) {
  const out = new Array(items.length)
  let cursor = 0
  const n = Math.max(1, Math.min(Number(concurrency) || 1, items.length || 1))
  async function worker() {
    while (cursor < items.length) {
      const idx = cursor++
      out[idx] = await fn(items[idx], idx)
    }
  }
  await Promise.all(Array.from({ length: Math.min(n, items.length) }, () => worker()))
  return out
}

/**
 * Inspect and optionally remediate the VM fleet.
 * Defaults to `dryRun: true` so operators can preview safely before applying.
 */
export async function maintainFleet(
  projectRoot,
  {
    dryRun = true,
    ids = null,
    components: rawComponents,
    concurrency = DEFAULT_CONCURRENCY,
    diskWarnPct = DEFAULT_DISK_WARN_PCT,
    noResize = false,
    recreateOutdated = false,
    pullCrag = false,
    cragTag = '',
    routing = {},
    db = null,
    unitCircuit = null,
    watchdog = null,
    poolScheduler = null,
    ops = {},
    now = () => Date.now(),
  } = {},
) {
  const components = normalizeMaintainComponents(rawComponents)
  if (!components) {
    return {
      ok: false,
      code: 'maintain_invalid_components',
      error: `components must be a non-empty subset of: ${MAINTAIN_COMPONENTS.join(', ')}`,
    }
  }
  const warnPct = Number(diskWarnPct)
  if (!Number.isFinite(warnPct) || warnPct < 50 || warnPct > 99) {
    return {
      ok: false,
      code: 'maintain_invalid_disk_warn_pct',
      error: 'disk_warn_pct must be between 50 and 99',
    }
  }
  const conc = Number.isInteger(Number(concurrency))
    ? Math.max(1, Math.min(8, Number(concurrency)))
    : DEFAULT_CONCURRENCY
  if (ids !== null && ids !== undefined) {
    if (!Array.isArray(ids) || !ids.length || ids.some((id) => !isValidVmId(String(id || '')))) {
      return { ok: false, code: 'maintain_invalid_ids', error: 'ids must be a non-empty list of valid VM IDs' }
    }
  }

  const apply = dryRun === false
  const has = (c) => components.includes(c)
  const run = ops.run || defaultRun
  const inspectContainerFn = ops.inspectContainerOutcome || ((name) => inspectContainerOutcome(name, { run }))
  const readEnvFn = ops.readDockerContainerEnv || ((name) => readDockerContainerEnv(name, { run }))
  const imageMismatchFn =
    ops.slotContainerImageMismatch || ((container, vm) => slotContainerImageMismatch(container, vm, { run }))
  const activeDb = db || (isDbOpen() ? getDb() : null)

  let inventory = inspectInventorySync(projectRoot, activeDb)
  const dbDriftedSet = new Set(inventory.db_drifted_ids || [])
  if (has('inventory') && apply && activeDb) {
    const rec = (ops.reconcileVms || reconcileVms)(projectRoot)
    let extraSynced = 0
    for (const id of dbDriftedSet) {
      const vmFile = path.join(projectRoot, 'vms', `${id}.json`)
      if (fs.existsSync(vmFile) && syncVmFile(vmFile)) extraSynced += 1
    }
    inventory = {
      ...inventory,
      db_upserted: Math.max(rec.upserted || 0, extraSynced),
      db_rebuilt: rec.rebuilt || 0,
      pruned_pool_members: Array.isArray(rec.pruned_pool_members) ? rec.pruned_pool_members.length : 0,
    }
  }

  const wantedSet = Array.isArray(ids) && ids.length ? new Set(ids.map(String)) : null
  const allVms = listVms(projectRoot)
    .filter((vm) => !wantedSet || wantedSet.has(vm.id))
    .map((vm) => getVm(projectRoot, vm.id) || vm)

  const inspectOne = async (vm) => {
    const isLocal = !vm.node_id
    const kvm = isKvmRuntime(vm)
    const customKvm = kvm && isCustomKvmMode({ vm })
    const name = containerName(vm.id)
    const findings = []
    const planned = []
    const applied = []
    let deferred = false
    let failedError = null

    if (has('inventory') && dbDriftedSet.has(vm.id)) {
      findings.push({ code: 'db_sync_drift', severity: 'fixable', detail: 'DB mirror out of sync with vm.json' })
      if (apply) applied.push('sync_db')
      else planned.push('sync_db')
    }

    const containerOutcome = isLocal ? inspectContainerFn(name) : { status: 'remote' }
    const container = containerOutcome.status === 'found' ? containerOutcome.container : null
    const containerEnv = isLocal && container ? readEnvFn(name) : null

    const disk = {
      config_gb: kvm && Number.isInteger(vm.machine?.disk_gb) ? vm.machine.disk_gb : null,
      target_gb: kvm ? slotDiskGb(vm, routing) : null,
      host_path: null,
      host_bytes: null,
      host_target_bytes: null,
      guest_mount: null,
      guest_total_kb: null,
      guest_used_kb: null,
      guest_avail_kb: null,
      guest_used_pct: null,
    }

    const hostDisk =
      isLocal && kvm && (has('disk') || customKvm)
        ? (ops.inspectLocalHostDisk || inspectLocalHostDisk)(vm, projectRoot, routing, { ...ops, run })
        : { kind: 'none', host_path: null, host_bytes: null, host_target_bytes: null, undersized: false }

    // 1. Config & logical drift
    const logical = has('config')
      ? inspectVmLogicalDrift(vm, { projectRoot, routing, containerEnv, hostDisk })
      : {
          findings: [],
          plannedActions: [],
          targetDiskGb: disk.target_gb,
          floorGb: kvm ? targetDiskFloorGb(vm) : 0,
        }
    findings.push(...logical.findings)
    planned.push(...logical.plannedActions)
    disk.target_gb = logical.targetDiskGb
    const allowLegacyLower = logical.findings.some((f) => f.code === 'legacy_default_disk_gb_drift')

    // 2. Host disk size + guest df inspection
    let resizeKind = null
    if (has('disk') && isLocal) {
      disk.host_path = hostDisk.host_path
      disk.host_bytes = hostDisk.host_bytes
      disk.host_target_bytes = disk.target_gb ? disk.target_gb * GIB : null

      if (container?.running) {
        const df = (ops.inspectGuestDiskUsage || inspectGuestDiskUsage)(vm, { run, execGuestDf: ops.execGuestDf })
        if (df) {
          disk.guest_mount = df.mount
          disk.guest_total_kb = df.total_kb
          disk.guest_used_kb = df.used_kb
          disk.guest_avail_kb = df.avail_kb
          disk.guest_used_pct = df.used_pct
          if (df.used_pct >= warnPct) {
            if (kvm) {
              if (!hostDisk.missing && hostDisk.host_bytes > 0) {
                const currentHostGb = Math.floor(hostDisk.host_bytes / GIB)
                const grownGb = computeProactiveDiskGb({
                  currentTargetGb: disk.target_gb,
                  hostGb: currentHostGb,
                  hostBytes: hostDisk.host_bytes,
                  usedKb: df.used_kb,
                  usedPct: df.used_pct,
                  warnPct,
                })
                if (grownGb > disk.target_gb) {
                  disk.target_gb = grownGb
                  disk.host_target_bytes = grownGb * GIB
                }
              }
              findings.push({
                code: 'guest_disk_usage_high',
                severity: 'fixable',
                detail: `${df.mount} usage ${df.used_pct}% >= ${warnPct}% (target ${disk.target_gb}G)`,
              })
              if (
                !planned.includes('fix_disk_gb_config') &&
                (disk.config_gb == null || disk.config_gb < disk.target_gb)
              ) {
                planned.push('fix_disk_gb_config')
              }
            } else {
              findings.push({
                code: 'guest_disk_usage_high',
                severity: 'warn',
                detail: `${df.mount} usage ${df.used_pct}% >= ${warnPct}%`,
              })
            }
          }
        }
      }

      const resizePending = customKvm && hostDisk.host_path && fs.existsSync(`${hostDisk.host_path}.resize-pending`)
      if (
        kvm &&
        !hostDisk.missing &&
        hostDisk.host_bytes !== null &&
        (hostDisk.host_bytes < disk.target_gb * GIB || resizePending)
      ) {
        resizeKind = customKvm ? 'state_ext4' : 'qcow2'
        findings.push({
          code: resizePending
            ? 'kvm_state_disk_resize_pending'
            : customKvm
              ? 'kvm_state_disk_undersized'
              : 'kvm_qcow2_undersized',
          severity: 'fixable',
          detail: resizePending
            ? 'previous filesystem resize requires recovery and verification'
            : `${hostDisk.kind} ${Math.round(hostDisk.host_bytes / MIB)}MiB < target ${disk.target_gb * 1024}MiB`,
        })
        planned.push(customKvm ? 'resize_state_ext4' : 'resize_qcow2')
      }
    }

    // 3. Runtime & container drift
    let needsRecreate = false
    let statusDriftTarget = null
    if (has('runtime') && isLocal) {
      if (containerOutcome.status === 'error') {
        findings.push({ code: 'docker_inspect_error', severity: 'error', detail: containerOutcome.error })
      } else if (containerOutcome.status === 'missing' && vm.status === 'running') {
        findings.push({
          code: 'container_missing',
          severity: 'fixable',
          detail: 'status=running but container missing',
        })
        planned.push('sync_stopped_status')
        statusDriftTarget = 'stopped'
      } else if (container) {
        if (container.restarting) {
          findings.push({ code: 'container_crash_looping', severity: 'fixable', detail: 'container is crash-looping' })
          needsRecreate = true
        }
        if (vm.status === 'running' && !container.running && !container.restarting) {
          findings.push({ code: 'status_drift', severity: 'fixable', detail: 'status=running but container stopped' })
          planned.push('sync_stopped_status')
          statusDriftTarget = 'stopped'
        } else if (vm.status === 'stopped' && container.running) {
          findings.push({ code: 'status_drift', severity: 'fixable', detail: 'status=stopped but container running' })
          planned.push('sync_running_status')
          statusDriftTarget = 'running'
        }
        if (imageMismatchFn(container, vm) === true) {
          findings.push({
            code: 'container_image_outdated',
            severity: 'fixable',
            detail: `container image ${container.image || container.imageId} outdated`,
          })
          needsRecreate = true
        }
        if (kvm && containerEnv) {
          const envRows = Object.entries(containerEnv).map(([k, v]) => `${k}=${v}`)
          if (kvmEnvMapIncomplete(containerEnv, envRows)) {
            findings.push({
              code: 'kvm_env_incomplete',
              severity: 'fixable',
              detail: 'missing KIN_KVM_MAC or DISK_SERIAL',
            })
            needsRecreate = true
          }
          const envDisk = String(containerEnv.KIN_KVM_DISK_GB || '').trim()
          if (customKvm && envDisk !== String(disk.target_gb)) {
            findings.push({
              code: 'kvm_disk_env_drift',
              severity: 'fixable',
              detail: `container KIN_KVM_DISK_GB=${envDisk || 'unset'} != ${disk.target_gb}`,
            })
            needsRecreate = true
          }
        }
      }

      if (
        !isCodexVm(vm) &&
        resolveKernelDataplane(vm, routing) === 'wrap' &&
        !slotHost(vm).bakedKernel &&
        (vm.has_token || vm.claude?.has_access || fs.existsSync(wrapCliHomeDir(projectRoot, vm.id))) &&
        !inspectWrapCliDir(wrapCliHomeDir(projectRoot, vm.id)).ok
      ) {
        findings.push({
          code: 'wrap_cli_missing',
          severity: 'fixable',
          detail: 'wrap CLI payload missing or incomplete',
        })
        planned.push('materialize_wrap_cli')
      }

      if (needsRecreate) {
        if (recreateOutdated || resizeKind) {
          planned.push('recreate_container')
        } else {
          planned.push('needs_recreate')
          deferred = true
        }
      }
    }

    // 4. Execute remediations when --apply is set
    if (apply && !failedError) {
      const vmPath = path.join(projectRoot, 'vms', `${vm.id}.json`)
      const runWithVmLock = (fn) => withVmLock(vmPath, fn)

      if (has('config') || (has('disk') && kvm && disk.target_gb && disk.target_gb > (disk.config_gb || 0))) {
        const appliedConfig = await runWithVmLock(async () =>
          applyVmLogicalFixes(projectRoot, vm, {
            targetDiskGb: disk.target_gb,
            containerEnv,
            allowLegacyLower,
          }),
        )
        applied.push(...appliedConfig)
      }

      if (has('runtime') && planned.includes('materialize_wrap_cli')) {
        const mat = (ops.materializeWrapCli || materializeWrapCli)(projectRoot, getVm(projectRoot, vm.id) || vm)
        if (mat?.ok) applied.push('materialize_wrap_cli')
        else failedError = mat?.error || mat?.code || 'wrap_cli_materialize_failed'
      }

      if (!failedError && has('disk') && resizeKind && !noResize) {
        const wasRunning = container?.running === true
        const kvmDir = path.join(projectRoot, 'vms', vm.id, 'kvm')
        const kvmImage = container?.imageId || container?.image || kvmImageForKernel(vm.kernel)
        const doResize = async () => {
          const fresh = getVm(projectRoot, vm.id) || vm
          const restartSlot = () =>
            (ops.startSlotReady || startSlotReady)(getVm(projectRoot, vm.id) || fresh, projectRoot, {
              routing,
              allowMissingCredential: true,
            })
          if (wasRunning) {
            const stopped = await (ops.stopSlot || stopSlot)(fresh)
            if (!stopped?.ok) return { ok: false, error: stopped?.error || 'stop_slot_failed' }
          }
          const resizeRes =
            resizeKind === 'state_ext4'
              ? (ops.resizeSlotStateExt4 || resizeSlotStateExt4)({
                  stateImg: hostDisk.host_path,
                  targetBytes: disk.target_gb * GIB,
                  kvmDir,
                  kvmImage,
                  projectRoot,
                  run,
                })
              : (ops.resizeLegacyQcow2 || resizeLegacyQcow2)({
                  qcow2Path: hostDisk.host_path,
                  overlaySizePath: hostDisk.overlay_size_path,
                  targetGb: disk.target_gb,
                  kvmDir,
                  kvmImage,
                  projectRoot,
                  run,
                })
          if (!resizeRes?.ok) {
            // Restart only if the failed operation left a known-safe disk.
            if (wasRunning && resizeRes?.restartSafe !== false) {
              const restarted = await restartSlot()
              if (!restarted?.ok) {
                const cause = resizeRes?.error || resizeRes?.code || 'disk_resize_failed'
                return {
                  ...resizeRes,
                  ok: false,
                  error: `${cause}; restart after failed resize also failed: ${restarted?.error || 'restart_slot_failed'}`,
                }
              }
            }
            return resizeRes
          }
          if (wasRunning) {
            const booted = await restartSlot()
            if (!booted?.ok) return { ok: false, error: booted?.error || 'restart_after_resize_failed' }
          }
          return { ok: true, changed: resizeRes.changed !== false }
        }

        const outcome = await runWithVmLock(async () => {
          if (wasRunning && (watchdog || poolScheduler)) {
            return withSlotMaintenance({
              projectRoot,
              id: vm.id,
              watchdog,
              poolScheduler,
              drainTimeoutMs: 30_000,
              operation: doResize,
            })
          }
          return doResize()
        })

        if (outcome?.ok) {
          applied.push(resizeKind === 'state_ext4' ? 'resize_state_ext4' : 'resize_qcow2')
          if (wasRunning) applied.push('recreate_container')
        } else {
          failedError = outcome?.error || outcome?.code || 'disk_resize_failed'
        }
      } else if (!failedError && has('runtime') && needsRecreate && recreateOutdated) {
        const wasRunning = container?.running === true
        const doRecreate = async () => {
          const fresh = getVm(projectRoot, vm.id) || vm
          if (wasRunning) {
            const stopped = await (ops.stopSlot || stopSlot)(fresh)
            if (!stopped?.ok) return { ok: false, error: stopped?.error || 'stop_slot_failed' }
          }
          const booted = await (ops.startSlotReady || startSlotReady)(fresh, projectRoot, {
            routing,
            recreate: true,
            allowMissingCredential: true,
          })
          return booted
        }
        const outcome = await runWithVmLock(async () => {
          if (wasRunning && (watchdog || poolScheduler)) {
            return withSlotMaintenance({
              projectRoot,
              id: vm.id,
              watchdog,
              poolScheduler,
              drainTimeoutMs: 30_000,
              operation: doRecreate,
            })
          }
          return doRecreate()
        })
        if (outcome?.ok) applied.push('recreate_container')
        else failedError = outcome?.error || outcome?.code || 'recreate_failed'
      }

      if (!failedError && statusDriftTarget && !applied.includes('recreate_container')) {
        patchVmRecord(projectRoot, vm.id, { status: statusDriftTarget })
        applied.push(statusDriftTarget === 'stopped' ? 'sync_stopped_status' : 'sync_running_status')
      }

      if (activeDb) {
        syncVmFile(vmPath)
      }
    }

    return {
      id: vm.id,
      node_id: vm.node_id || null,
      runtime: runtimeKind(vm),
      kvm_mode: kvm ? (customKvm ? 'custom-erofs' : 'legacy') : null,
      status: (apply ? getVm(projectRoot, vm.id)?.status : vm.status) || vm.status || null,
      tier: slotTierLabel(vm),
      disk,
      findings,
      planned_actions: [...new Set(planned)],
      applied_actions: [...new Set(applied)],
      deferred,
      ok: !failedError && !findings.some((f) => f.severity === 'error'),
      error: failedError,
    }
  }

  const items = await mapPool(allVms, conc, inspectOne)
  const itemById = new Map(items.map((row) => [row.id, row]))

  // 5. CRAG + Telemetry reconcile (reuses SSOT fleet-reconcile.mjs)
  let reconcileReport = null
  const reconcileComponents = ['crag', 'telemetry'].filter((c) => has(c))
  if (reconcileComponents.length > 0 && allVms.length > 0) {
    reconcileReport = await (ops.reconcileFleet || reconcileFleet)(projectRoot, {
      dryRun: !apply,
      components: reconcileComponents,
      ids: wantedSet ? [...wantedSet] : null,
      cragTag,
      pullCrag,
      recreateOutdatedImages: recreateOutdated,
      concurrency: conc,
      routing,
      watchdog,
      poolScheduler,
      ops,
    })
    for (const rItem of reconcileReport?.items || []) {
      const row = itemById.get(rItem.id)
      if (!row) continue
      if (rItem.action && rItem.action !== 'skip') {
        row.findings.push({
          code: `crag_${rItem.action}`,
          severity: rItem.ok === false ? 'error' : 'fixable',
          detail: rItem.reason || rItem.code || rItem.action,
        })
        if (rItem.deferred) row.deferred = true
        if (rItem.ok === false) {
          row.ok = false
          row.error = row.error || rItem.error || rItem.code || 'crag_reconcile_failed'
        } else if (apply && ['hot_reload', 'update_stopped', 'recreate'].includes(rItem.action)) {
          row.applied_actions.push(`crag_${rItem.action}`)
        } else {
          row.planned_actions.push(`crag_${rItem.action}`)
        }
      }
    }
    for (const tItem of reconcileReport?.telemetry?.items || []) {
      const row = itemById.get(tItem.id)
      if (!row || tItem.skipped) continue
      if (tItem.ok === false) {
        row.ok = false
        row.error = row.error || tItem.error || tItem.code || 'telemetry_failed'
        row.findings.push({ code: 'telemetry_failed', severity: 'error', detail: row.error })
      } else if (apply && tItem.telemetry?.applied) {
        row.applied_actions.push('telemetry_sync')
      }
    }
  }

  // 6. Stale circuits & runtime cooldowns
  if (has('circuit')) {
    const remediatedIds = new Set(items.filter((row) => row.applied_actions.length > 0).map((row) => row.id))
    const circuitResults = inspectAndMaintainCircuits({
      projectRoot,
      vms: allVms,
      db: activeDb,
      unitCircuit,
      resetCircuitApi: ops.resetCircuitApi,
      apply,
      remediatedIds,
      now: now(),
    })
    for (const [vmId, bucket] of circuitResults) {
      const row = itemById.get(vmId)
      if (!row) continue
      row.findings.push(...bucket.findings)
      row.planned_actions.push(...bucket.planned)
      row.applied_actions.push(...bucket.applied)
    }
  }

  // Finalize per-item outcome & overall summary
  const summary = {
    total: items.length,
    healthy: 0,
    drift_found: 0,
    remediated: 0,
    planned: 0,
    deferred: 0,
    warned: 0,
    failed: 0,
  }
  for (const row of items) {
    row.planned_actions = [...new Set(row.planned_actions)]
    row.applied_actions = [...new Set(row.applied_actions)]
    if (row.findings.length > 0) summary.drift_found += 1
    if (!row.ok) {
      row.outcome = 'failed'
      summary.failed += 1
    } else if (row.applied_actions.length > 0) {
      row.outcome = 'remediated'
      summary.remediated += 1
    } else if (row.deferred) {
      row.outcome = 'deferred'
      summary.deferred += 1
    } else if (row.findings.some((f) => f.severity === 'warn')) {
      row.outcome = 'warn'
      summary.warned += 1
    } else if (row.planned_actions.length > 0) {
      row.outcome = 'planned'
      summary.planned += 1
    } else {
      row.outcome = 'healthy'
      summary.healthy += 1
    }
  }

  if (reconcileReport && reconcileReport.ok === false && summary.failed === 0) {
    summary.failed += Number(reconcileReport.summary?.failed || 1)
  }

  if (apply && activeDb) {
    await flushVmDbSyncAsync()
  }

  return {
    ok: summary.failed === 0,
    mode: apply ? 'apply' : 'dry_run',
    project_root: projectRoot,
    components,
    disk_warn_pct: warnPct,
    inventory,
    summary,
    items,
    reconcile: reconcileReport,
  }
}

export function formatMaintainTable(report) {
  const lines = []
  lines.push(
    `[vm-maintain] mode=${report.mode} total=${report.summary.total} healthy=${report.summary.healthy} drift=${report.summary.drift_found} remediated=${report.summary.remediated} planned=${report.summary.planned} deferred=${report.summary.deferred} warned=${report.summary.warned} failed=${report.summary.failed}`,
  )
  if (!report.items?.length) {
    lines.push('(no VMs matched)')
    return lines.join('\n')
  }
  const header = ['ID', 'RUNTIME', 'STATUS', 'DISK(cfg/tgt/host)', 'GUEST_DF', 'OUTCOME', 'DETAILS']
  const rows = report.items.map((item) => {
    const rt = item.kvm_mode ? `${item.runtime}:${item.kvm_mode}` : item.runtime || '-'
    const hostMiB = item.disk?.host_bytes != null ? `${Math.round(item.disk.host_bytes / MIB)}M` : '-'
    const cfgCol = item.disk?.config_gb != null ? `${item.disk.config_gb}G` : '-'
    const tgtCol = item.disk?.target_gb != null ? `${item.disk.target_gb}G` : '-'
    const diskCol = `${cfgCol}/${tgtCol}/${hostMiB}`
    const dfCol = item.disk?.guest_used_pct != null ? `${item.disk.guest_used_pct}%` : '-'
    const detail =
      item.error ||
      (item.applied_actions.length
        ? `applied:${item.applied_actions.join(',')}`
        : item.findings.map((f) => f.code).join(',') || 'ok')
    return [item.id, rt, item.status || '-', diskCol, dfCol, item.outcome, detail]
  })
  const widths = header.map((col, idx) => Math.max(col.length, ...rows.map((r) => String(r[idx]).length)))
  const fmt = (r) => r.map((cell, idx) => String(cell).padEnd(widths[idx])).join('  ')
  lines.push(fmt(header))
  lines.push(widths.map((w) => '-'.repeat(w)).join('  '))
  for (const r of rows) lines.push(fmt(r))
  return lines.join('\n')
}
