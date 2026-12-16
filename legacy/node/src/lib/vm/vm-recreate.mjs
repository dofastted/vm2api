/**
 * Factory-reset a slot: keep the registry identity (id / name / kernel /
 * timezone / proxy / seed / concurrency), wipe guest home + credentials,
 * then the caller destroys the container and starts a new one.
 */
import crypto from 'node:crypto'
import { applyRunPlacement, recordedRunPlacement } from './new-slot-run-dir.mjs'
import fs from 'node:fs'
import path from 'node:path'
import { validTimezone } from '../core/timezone.mjs'
import { hasBoundExit } from './egress.mjs'
import { atomicWriteJson, invalidateVmSlotReadCache } from './vm-file.mjs'
import { defaultSeedPolicy } from '../protocol/seed-policy.mjs'
import { writeSlotSeedFiles } from './slot-seed.mjs'
import { manualScheduleLevelOf } from '../pool/credential-weight.mjs'
import { applyUnschedulable, deriveScheduleFields, pickScheduleFields } from '../pool/schedule-state.mjs'
import { activeHoursOf } from '../pool/active-hours.mjs'
import { isCodexVm, stampVmKind } from './vm-kind.mjs'
import { RUNTIME_HOST, isHostRuntime, isKvmRuntime } from './runtime-kind.mjs'
import { resolveKernelDataplane } from './slot-engine.mjs'
import {
  WRAP_CLI_BIN,
  cragSlotArch,
  cragV2PackageRoot,
  describeCliPayload,
  describeKernelPayload,
  materializeCragV2,
  materializeResolvedKernel,
  materializeWrapCli,
  verifyCragV2Tree,
} from './wrap-cli-runtime.mjs'
import { listVms } from './vm-registry.mjs'
import { regenerateMachineIdentity } from './machine-spec.mjs'
import { slotHost } from './slot-host.mjs'
import {
  applyGeneratedFingerprint,
  generateWorkstationFingerprint,
  takenFingerprintKeys,
  writeGuestMachineIdFile,
} from '../identity/workstation-fingerprint.mjs'
import { assignComputerFingerprint } from '../identity/slot-computer.mjs'
import { deriveSlotMachineProfile, projectProfileToVmFingerprint } from '../identity/slot-machine-profile.mjs'
import { resetSlotSessionState } from '../protocol/issued-tool-replay.mjs'
import { stripWorkerCredentialEmail } from '../oauth/oauth-credentials.mjs'
import { isRetiring } from './slot-retire.mjs'

const KEEP_HOME = [
  'cli-home/.claude.json',
  'cli-home/.claude/.claude.json',
  'cli-home/.claude/settings.json',
  'cli-home/.claude/settings.local.json',
  'cli-home/.claude/claude.setting',
  'cli-home/.claude/kin-identity.json',
  'cli-home/.claude/telemetry',
  'cli-home/.claude/credentials.json',
  'cli-home/.claude/credentials.json.lock',
  'cli-home/.claude/.credentials.json',
  'cli-home/.codex/auth.json',
  'codex-credentials.json',
  'machine-id',
  'kvm/fingerprint',
]

function copyKept(src, dest) {
  const st = fs.lstatSync(src)
  if (st.isSymbolicLink()) {
    fs.symlinkSync(fs.readlinkSync(src), dest)
    fs.lchownSync(dest, st.uid, st.gid)
    return
  }
  if (st.isDirectory()) {
    fs.mkdirSync(dest, { recursive: true, mode: st.mode & 0o777 })
    for (const name of fs.readdirSync(src)) copyKept(path.join(src, name), path.join(dest, name))
  } else {
    fs.copyFileSync(src, dest)
  }
  fs.chmodSync(dest, st.mode & 0o777)
  fs.chownSync(dest, st.uid, st.gid)
}

/** Keep-mode rebuild preserves VM-owned account, native identity/settings and telemetry backlog. */
export function wipeSlotHome(projectRoot, id, { keepData = false } = {}) {
  if (!projectRoot || !id) return
  const home = path.join(projectRoot, 'vms', id)
  const stash = keepData ? fs.mkdtempSync(path.join(projectRoot, 'vms', `.${id}-keep-`)) : ''
  if (stash) {
    for (const rel of KEEP_HOME) {
      const src = path.join(home, rel)
      if (!fs.existsSync(src)) continue
      const dest = path.join(stash, rel)
      fs.mkdirSync(path.dirname(dest), { recursive: true })
      copyKept(src, dest)
    }
  }
  try {
    fs.rmSync(home, { recursive: true, force: true })
  } catch {}
  if (stash) {
    for (const rel of KEEP_HOME) {
      const src = path.join(stash, rel)
      if (!fs.existsSync(src)) continue
      const dest = path.join(home, rel)
      fs.mkdirSync(path.dirname(dest), { recursive: true })
      copyKept(src, dest)
    }
    fs.rmSync(stash, { recursive: true, force: true })
    stripWorkerCredentialEmail(path.join(home, 'cli-home'))
  }
  const chat = path.join(projectRoot, 'vms', `${id}-chat.json`)
  try {
    if (fs.existsSync(chat)) fs.unlinkSync(chat)
  } catch {}
  invalidateVmSlotReadCache(projectRoot, id)
}

function requireKernelResult(result) {
  if (result?.ok === false) {
    throw Object.assign(new Error(result.error || result.code), { code: result.code })
  }
}

/** Read-only create preflight for CRAG-capable placements. Nodes verify their CRAG payload via cragSlotPayload. */
export function preflightFreshClaudeKernels(projectRoot, vm, runtimeOptions = {}) {
  if (!describeKernelPayload(projectRoot).path || !describeCliPayload(projectRoot, WRAP_CLI_BIN).path) {
    throw Object.assign(new Error('请先拉取 cli-node 内核'), { code: 'kernel_package_missing' })
  }
  if (slotHost(vm).bakedKernel) return
  const arch = cragSlotArch(projectRoot, vm, runtimeOptions)
  const root = cragV2PackageRoot(projectRoot, arch)
  if (!root) {
    throw Object.assign(new Error(`CRAG v2 package missing (share/crag/kernels/v2/${arch} or KIN_CRAG_V2_ROOT)`), {
      code: 'crag_v2_package_missing',
    })
  }
  requireKernelResult(verifyCragV2Tree(root, { arch }))
}

export function seedFreshCliHome(projectRoot, vm, { routing, preinstallBoth = false, ...runtimeOptions } = {}) {
  if (isHostRuntime(vm)) {
    return {
      homeDir: path.join(projectRoot, 'vms', vm.id, 'cli-home'),
      seed_policy: defaultSeedPolicy(vm.seed_policy || {}),
      skipped: true,
    }
  }
  const host = slotHost(vm)
  const crag = resolveKernelDataplane(vm, routing) === 'crag'
  const written = writeSlotSeedFiles(projectRoot, vm, null, {
    cragNativeTelemetry: crag && !host.native,
    routing,
  })
  // Cluster payloads go in slot-bin, not the control plane's .kin home.
  if (!host.bakedKernel) {
    if (preinstallBoth) {
      const wrap = materializeWrapCli(projectRoot, vm, runtimeOptions)
      requireKernelResult(wrap)
      const cli = fs.statSync(path.join(wrap.dest, WRAP_CLI_BIN), { throwIfNoEntry: false })
      if (!wrap.kernel_bin || !wrap.wrapper || !cli?.isFile()) {
        throw Object.assign(new Error('cli-node 安装不完整'), { code: 'kernel_materialize_failed' })
      }
      // Wrap already stages the encrypted CRAG package for local KVM slots.
      if (!isKvmRuntime(vm))
        requireKernelResult(materializeCragV2(projectRoot, vm, { select: false, ...runtimeOptions }))
    } else {
      const required = crag || (isKvmRuntime(vm) && !isCodexVm(vm))
      try {
        const laid = materializeResolvedKernel(projectRoot, vm, { routing, ...runtimeOptions })
        if (required) requireKernelResult(laid)
      } catch (error) {
        if (required) throw error
      }
    }
  }
  return { homeDir: written.homeDir, seed_policy: written.seed_policy || defaultSeedPolicy(vm.seed_policy || {}) }
}

function keptAccount(prev) {
  const claude = prev?.claude && typeof prev.claude === 'object' ? { ...prev.claude } : {}
  for (const key of ['access_token', 'refresh_token', 'accessToken', 'refreshToken', 'api_key']) delete claude[key]
  const codex = prev?.codex && typeof prev.codex === 'object' ? { ...prev.codex } : null
  if (codex) {
    for (const key of ['access_token', 'refresh_token', 'id_token']) delete codex[key]
  }
  return { claude, codex }
}

function recreatedMachine(prev, keep) {
  if (isHostRuntime(prev)) return {}
  const machine = prev?.machine && typeof prev.machine === 'object' ? prev.machine : null
  const kvm = prev?.runtime?.type === 'kvm'
  if (keep && machine && (!kvm || (machine.mac && machine.disk_serial))) return { machine: { ...machine } }
  // traits, or a KVM record that never stored its identity: the container is already gone, so draw one.
  if (machine || kvm) return { machine: regenerateMachineIdentity(machine) }
  return {}
}

export function buildRecreatedVmRecord(prev, generated, { mode = 'traits' } = {}) {
  const keep = mode === 'keep'
  const pack = keep
    ? {
        ...(prev?.fingerprint && typeof prev.fingerprint === 'object' ? prev.fingerprint : {}),
        timezone: validTimezone(prev.timezone) || prev?.fingerprint?.timezone || null,
        locale: prev.locale || prev?.fingerprint?.locale,
      }
    : generated?.device_id
      ? generated
      : generateWorkstationFingerprint(prev)
  const now = keep ? new Date().toISOString() : pack.reset_at || new Date().toISOString()
  const policy = prev?.policy && typeof prev.policy === 'object' ? prev.policy : {}
  const maxConcurrency = Number.isFinite(Number(policy.maxConcurrency))
    ? Math.max(0, Math.min(128, Number(policy.maxConcurrency)))
    : 20
  const maxRpm = Number.isFinite(Number(policy.maxRpm)) ? Math.max(0, Math.min(1e6, Number(policy.maxRpm))) : 0
  const rpmOverride = policy.rpmOverride === true
  const rawWeight = policy.weight == null || policy.weight === '' ? Number.NaN : Number(policy.weight)
  const weight = Number.isFinite(rawWeight) ? Math.max(1, Math.min(100, rawWeight)) : 10
  const priority = manualScheduleLevelOf(prev)
  const activeHours = activeHoursOf({ policy })
  const allowed = Array.isArray(policy.allowed_models)
    ? [...new Set(policy.allowed_models.map((id) => String(id || '').trim()).filter(Boolean))]
    : []
  const timezone = validTimezone(prev.timezone) || validTimezone(pack.timezone) || null
  const locale = prev.locale || pack.locale
  const account = keep ? keptAccount(prev) : { claude: {}, codex: null }
  const prevGeneration = Number.isInteger(Number(prev?.profile_generation))
    ? Math.max(0, Number(prev.profile_generation))
    : 0
  const nextGeneration = keep ? prevGeneration : prevGeneration + 1
  const prevSlotEpoch = Number.isInteger(Number(prev?.slot_epoch)) ? Math.max(0, Number(prev.slot_epoch)) : 0
  const nextSlotEpoch = keep ? prevSlotEpoch : prevSlotEpoch + 1
  const had3OsProfile =
    !isCodexVm(prev) &&
    Boolean(
      (prev?.machine_profile && typeof prev.machine_profile === 'object') ||
        prev?.machine_profile_opt_in === true ||
        prev?.machine_profile_mode === '3os',
    )
  const nextReseedNonce = keep
    ? typeof prev?.profile_reseed_nonce === 'string' && prev.profile_reseed_nonce.trim()
      ? prev.profile_reseed_nonce.trim()
      : null
    : had3OsProfile
      ? `gen-${nextGeneration}-${crypto.randomBytes(8).toString('hex')}`
      : null
  const rotatedMachineProfile =
    !keep && had3OsProfile
      ? deriveSlotMachineProfile({
          accountUuid: '',
          email: '',
          reseedNonce: nextReseedNonce,
          fallbackSeed: `${prev.id}:${nextReseedNonce}`,
          enable3Os: prev?.machine_profile_mode === '3os' || prev?.machine_profile_opt_in === true || undefined,
          timezoneHint: timezone || undefined,
          locale: locale || undefined,
        })
      : null
  const hostRuntime = isHostRuntime(prev)
  const next = {
    id: prev.id,
    name: prev.name,
    status: 'stopped',
    ...(hostRuntime ? (prev.kernel ? { kernel: prev.kernel } : {}) : { kernel: prev.kernel || 'ubuntu-24.04' }),
    timezone,
    timezone_source: prev.timezone_source || 'auto',
    locale,
    region: prev.region || null,
    note: prev.note || null,
    proxy: prev.proxy || null,
    policy: {
      maxConcurrency,
      maxRpm,
      ...(rpmOverride ? { rpmOverride: true } : {}),
      weight,
      ...(priority == null ? {} : { priority }),
      inflight: 0,
      ...(allowed.length ? { allowed_models: allowed } : {}),
      ...(policy.quota && typeof policy.quota === 'object' ? { quota: policy.quota } : {}),
      ...(activeHours ? { active_hours: activeHours } : {}),
    },
    claude: account.claude,
    ...(had3OsProfile ? { machine_profile_opt_in: true } : {}),
    ...(nextGeneration > 0 ? { profile_generation: nextGeneration } : {}),
    ...(nextReseedNonce ? { profile_reseed_nonce: nextReseedNonce } : {}),
    ...(nextSlotEpoch > 0 ? { slot_epoch: nextSlotEpoch } : {}),
    ...(keep && !isCodexVm(prev) && prev?.machine_profile && typeof prev.machine_profile === 'object'
      ? { machine_profile: structuredClone(prev.machine_profile) }
      : rotatedMachineProfile
        ? { machine_profile: rotatedMachineProfile }
        : {}),
    fingerprint: (() => {
      if (!keep) {
        const freshFp = applyGeneratedFingerprint({}, { ...pack, timezone, locale, reset_at: now })
        if (rotatedMachineProfile) {
          return projectProfileToVmFingerprint(rotatedMachineProfile, freshFp)
        }
        return freshFp
      }
      const projected =
        !isCodexVm(prev) && prev?.machine_profile && typeof prev.machine_profile === 'object'
          ? projectProfileToVmFingerprint(prev.machine_profile, { ...pack, timezone, locale })
          : { ...pack, timezone, locale }
      if (prev?.fingerprint?.guest_machine_id) {
        projected.guest_machine_id = prev.fingerprint.guest_machine_id
      }
      return projected
    })(),
    stats: keep && prev.stats && typeof prev.stats === 'object' ? prev.stats : {},
    created_at: prev.created_at || now,
    updated_at: now,
    proxy_cli_enabled: hasBoundExit(prev.proxy),
    seed_policy: defaultSeedPolicy(prev.seed_policy || {}),
    runtime: hostRuntime
      ? { type: RUNTIME_HOST }
      : {
          type: prev.runtime?.type === 'kvm' ? 'kvm' : 'docker',
          ...(prev.runtime?.arch ? { arch: prev.runtime.arch } : {}),
        },
    // Sizing survives a reset; traits draws a new MAC / SMBIOS / disk serial. KVM cannot boot without them.
    ...recreatedMachine(prev, keep),
    proxy_required: prev.proxy_required,
    ...(prev.inference_engine ? { inference_engine: prev.inference_engine } : {}),
    ...(prev.dataplane ? { dataplane: prev.dataplane } : {}),
    ...(prev.crag_kernel_version ? { crag_kernel_version: prev.crag_kernel_version } : {}),
    ...(prev.persona_preset ? { persona_preset: prev.persona_preset } : {}),
    ...(prev.node_id ? { node_id: prev.node_id } : {}),
    ...(prev.owner_user_id ? { owner_user_id: prev.owner_user_id } : {}),
    ...(prev.origin ? { origin: prev.origin } : {}),
    ...(keep && prev.subscription_expires_at ? { subscription_expires_at: prev.subscription_expires_at } : {}),
    ...(keep && prev.subscription_expires_at && prev.subscription_expires_account
      ? { subscription_expires_account: prev.subscription_expires_account }
      : {}),
  }
  // Keep mode carries the operator switch and any 不可调度 over; a fresh slot has no ticket.
  const hasKeptCredential = isCodexVm(prev)
    ? Boolean(prev?.codex?.has_access || prev?.codex?.has_refresh || prev?.has_token)
    : Boolean(prev?.claude?.has_access)
  if (keep && hasKeptCredential) Object.assign(next, pickScheduleFields(prev))
  else applyUnschedulable(next, 'no_credential')
  deriveScheduleFields(next)
  stampVmKind(next, prev)
  if (keep && account.codex) next.codex = account.codex
  else if (keep) next.claude = account.claude
  return next
}

export function recreateVmFiles(projectRoot, prev, { mode = 'traits', ...runtimeOptions } = {}) {
  if (!projectRoot || !prev?.id) throw new Error('projectRoot and vm id required')
  if (isRetiring(prev)) throw Object.assign(new Error('slot is retiring'), { code: 'slot_retiring' })
  const keep = mode === 'keep'
  const hostRuntime = isHostRuntime(prev)
  wipeSlotHome(projectRoot, prev.id, { keepData: keep })
  const generated =
    keep || hostRuntime
      ? null
      : assignComputerFingerprint(projectRoot, prev, {
          taken: takenFingerprintKeys(listVms(projectRoot), { exceptId: prev.id }),
        })
  const vm = buildRecreatedVmRecord(prev, generated, { mode: keep ? 'keep' : 'traits' })
  applyRunPlacement(vm, recordedRunPlacement(projectRoot, prev))
  if (!keep) {
    resetSlotSessionState({
      vmId: prev.id,
      accountId: prev?.claude?.account_uuid || prev?.account_uuid || null,
      vmEpoch: vm.slot_epoch,
    })
  }
  const vmPath = path.join(projectRoot, 'vms', `${prev.id}.json`)
  atomicWriteJson(vmPath, vm, { mode: 0o600 })
  if (!hostRuntime) {
    const machineIdPath = path.join(projectRoot, 'vms', prev.id, 'machine-id')
    const physicalMachineId = keep
      ? prev?.fingerprint?.guest_machine_id || vm.fingerprint?.guest_machine_id
      : vm.fingerprint?.guest_machine_id
    if (physicalMachineId && (!keep || !fs.existsSync(machineIdPath))) {
      writeGuestMachineIdFile(projectRoot, vm.id, physicalMachineId)
    }
    seedFreshCliHome(projectRoot, vm, runtimeOptions)
  }
  return { vm, vmPath, mode: keep ? 'keep' : 'traits' }
}
