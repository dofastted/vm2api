/**
 * Single writer for slot seed files.
 * Create / recreate / official init / panel PUT all go through here so
 * leftover script env cannot fight the current standard.
 */
import fs from 'node:fs'
import path from 'node:path'
import {
  defaultSeedPolicy,
  buildSlotSettingsEnv,
  isTelemetryEnabled,
  NONESSENTIAL_TRAFFIC_ENV_KEY,
} from '../protocol/seed-policy.mjs'
import { buildKinSeedJson } from '../identity/workstation-profile.mjs'
import { OFFICIAL_CLI_VERSION } from '../identity/vm-identity.mjs'
import crypto from 'node:crypto'
import { readRoutingConfigFile } from '../core/config.mjs'
import { runtimeFileOwner, syncSlotClaudeProfileJson } from '../oauth/oauth-credentials.mjs'
import { telemetryDisableNonessentialTraffic } from './native-telemetry.mjs'
import { resolveKernelDataplane } from './slot-engine.mjs'
import { slotHome } from './slot-identity.mjs'
import { isCodexVm } from './vm-kind.mjs'
import { withVmLock } from './vm-file.mjs'

function resolveDisableNonessential(projectRoot, routing, override) {
  if (typeof override === 'boolean') return override
  if (routing && typeof routing === 'object') return telemetryDisableNonessentialTraffic(routing)
  if (!projectRoot) return false
  try {
    return telemetryDisableNonessentialTraffic(readRoutingConfigFile(projectRoot))
  } catch {
    return false
  }
}

const SEED_FILES = ['settings.json', 'claude.setting', 'kin-seed.json']

function withSeedDirectory(slotDir, create, fn, vm = null) {
  if (create) fs.mkdirSync(slotDir, { recursive: true, mode: 0o700 })
  const handles = []
  try {
    let fd = fs.openSync(slotDir, fs.constants.O_RDONLY | fs.constants.O_DIRECTORY | fs.constants.O_NOFOLLOW)
    handles.push(fd)
    for (const name of ['cli-home', '.claude']) {
      const dir = `/proc/self/fd/${fd}/${name}`
      let created = false
      if (create) {
        try {
          fs.mkdirSync(dir, { mode: 0o700 })
          created = true
        } catch (error) {
          if (error.code !== 'EEXIST') throw error
        }
      }
      fd = fs.openSync(dir, fs.constants.O_RDONLY | fs.constants.O_DIRECTORY | fs.constants.O_NOFOLLOW)
      handles.push(fd)
      if (created) setSeedOwner(fd, vm)
    }
    const result = fn(`/proc/self/fd/${fd}`)
    if (create) fs.fsyncSync(fd)
    return result
  } finally {
    for (const fd of handles.reverse()) fs.closeSync(fd)
  }
}

function setSeedOwner(fd, vm) {
  const { uid, gid } = runtimeFileOwner(vm)
  try {
    fs.fchownSync(fd, uid, gid)
  } catch (error) {
    if (process.getuid?.() === 0) throw error
  }
}

function readSeedFile(dir, name) {
  let fd
  try {
    fd = fs.openSync(`${dir}/${name}`, fs.constants.O_RDONLY | fs.constants.O_NOFOLLOW | fs.constants.O_NONBLOCK)
    const stat = fs.fstatSync(fd)
    if (!stat.isFile() || stat.size > 1 << 20) throw new Error('seed_file_invalid')
    const data = Buffer.alloc(Math.min(stat.size + 1, (1 << 20) + 1))
    const count = fs.readSync(fd, data, 0, data.length, 0)
    if (count > 1 << 20) throw new Error('seed_file_too_large')
    return data.subarray(0, count).toString('utf8')
  } catch (error) {
    if (error.code === 'ENOENT') return null
    throw error
  } finally {
    if (fd !== undefined) fs.closeSync(fd)
  }
}

/** Owner-mounted bytes only. Missing files remain null; unsafe files fail explicitly. */
export function readLocalSlotSeedFiles(slotDir) {
  try {
    return withSeedDirectory(slotDir, false, (dir) =>
      Object.fromEntries(SEED_FILES.map((name) => [name, readSeedFile(dir, name)])),
    )
  } catch (error) {
    if (error.code === 'ENOENT') return Object.fromEntries(SEED_FILES.map((name) => [name, null]))
    throw error
  }
}

function replaceSeedFile(dir, name, body, vm) {
  const tmp = `${dir}/.seed-${crypto.randomBytes(12).toString('hex')}.tmp`
  let fd
  try {
    fd = fs.openSync(tmp, fs.constants.O_WRONLY | fs.constants.O_CREAT | fs.constants.O_EXCL, 0o600)
    fs.writeFileSync(fd, body)
    fs.fchmodSync(fd, 0o600)
    setSeedOwner(fd, vm)
    fs.fsyncSync(fd)
    fs.closeSync(fd)
    fd = undefined
    fs.renameSync(tmp, `${dir}/${name}`)
  } finally {
    if (fd !== undefined) fs.closeSync(fd)
    try {
      fs.unlinkSync(tmp)
    } catch (error) {
      if (error.code !== 'ENOENT') throw error
    }
  }
}

export function inferProjectRootFromCliHome(homeDir) {
  if (!homeDir) return null
  const home = path.resolve(homeDir)
  if (path.basename(home) !== 'cli-home') return null
  const vms = path.dirname(path.dirname(home))
  if (path.basename(vms) !== 'vms') return null
  return path.dirname(vms)
}

export function writeSlotSeedFiles(
  projectRoot,
  vm,
  seedPolicy = null,
  {
    existingSettings,
    replaceEnv = false,
    cragNativeTelemetry = false,
    routing = null,
    disableNonessentialTraffic,
  } = {},
) {
  if (!projectRoot || !vm?.id) return { wrote: false }
  const pol = defaultSeedPolicy(seedPolicy || vm.seed_policy || {})
  const suppressNonessential = resolveDisableNonessential(projectRoot, routing, disableNonessentialTraffic)
  const homeDir = path.join(projectRoot, 'vms', vm.id, 'cli-home')
  const slotDir = path.dirname(homeDir)
  let previousSettings = existingSettings
  if (previousSettings === undefined) {
    const previous = readLocalSlotSeedFiles(slotDir)['settings.json']
    previousSettings = previous === null ? {} : JSON.parse(previous)
  }
  if (!previousSettings || typeof previousSettings !== 'object' || Array.isArray(previousSettings)) {
    throw new Error('seed_settings_invalid')
  }
  const timezone = vm.timezone || vm.fingerprint?.timezone
  const locale = vm.locale || vm.fingerprint?.locale || 'en_US.UTF-8'
  const override =
    pol.settings_json_override && typeof pol.settings_json_override === 'object' ? pol.settings_json_override : {}
  const settings = {
    ...previousSettings,
    ...override,
    env: buildSlotSettingsEnv(pol, {
      timezone,
      locale,
      extra: replaceEnv ? override.env : { ...previousSettings.env, ...override.env },
      disableNonessentialTraffic: suppressNonessential,
    }),
    theme: pol.theme || 'dark',
    autoUpdates: false,
    grove_enabled: false,
  }
  if (cragNativeTelemetry) {
    if (isTelemetryEnabled(pol) && !suppressNonessential) {
      delete settings.env[NONESSENTIAL_TRAFFIC_ENV_KEY]
    } else if (!isTelemetryEnabled(pol)) {
      settings.env.CLAUDE_CODE_DISABLE_TELEMETRY = '1'
    }
  }
  const seedDoc = buildKinSeedJson(vm, pol, {
    timezone,
    locale,
    cli_version: OFFICIAL_CLI_VERSION,
  })
  withSeedDirectory(
    slotDir,
    true,
    (dir) => {
      replaceSeedFile(dir, 'settings.json', JSON.stringify(settings, null, 2), vm)
      replaceSeedFile(dir, 'claude.setting', `${pol.claude_setting}\n`, vm)
      replaceSeedFile(dir, 'kin-seed.json', JSON.stringify(seedDoc, null, 2), vm)
    },
    vm,
  )
  if (!isCodexVm(vm) && vm?.machine_profile?.device_id) {
    try {
      syncSlotClaudeProfileJson(homeDir, vm, {
        workDir: '/run/kin/work',
        containerHome: slotHome(vm),
      })
    } catch {}
  }
  return {
    wrote: true,
    homeDir,
    seed_policy: pol,
    settings,
    claude_setting: pol.claude_setting,
    kin_seed: seedDoc,
  }
}

/** Caller holds the VM lifecycle lock; serialize with seed-policy publication too. */
export async function initializeSlotSeedFiles(
  projectRoot,
  vm,
  host,
  { routing = null, disableNonessentialTraffic, cragNativeTelemetry } = {},
) {
  const slotDir = path.join(projectRoot, 'vms', vm.id)
  return withVmLock(`seed-publication:${slotDir}.json`, async () => {
    let effectiveRouting = routing
    if (!effectiveRouting && projectRoot) {
      try {
        effectiveRouting = readRoutingConfigFile(projectRoot)
      } catch {
        effectiveRouting = null
      }
    }
    const resolvedCragTelemetry =
      typeof cragNativeTelemetry === 'boolean'
        ? cragNativeTelemetry
        : resolveKernelDataplane(vm, effectiveRouting || {}) === 'crag' && !host?.native
    // Remote VM settings, not a stale controller mirror, own custom fields.
    const existing = await host.seedFiles(vm, slotDir)
    const seed = writeSlotSeedFiles(projectRoot, vm, null, {
      existingSettings: existing.files['settings.json'] === null ? {} : JSON.parse(existing.files['settings.json']),
      cragNativeTelemetry: resolvedCragTelemetry,
      routing: effectiveRouting,
      disableNonessentialTraffic,
    })
    const result = await host.syncSeed(vm, slotDir)
    if (result?.published !== true) {
      throw Object.assign(new Error('VM seed configuration was not published'), { code: 'seed_publish_failed' })
    }
    return seed
  })
}
