/**
 * VM slot identity for official Messages hop.
 * Client settings/metadata are discarded; the scheduled VM is the only source.
 */
import fs from 'node:fs'
import path from 'node:path'
import crypto from 'node:crypto'
import { atomicWriteJson, writeJsonIfChanged } from '../vm/vm-file.mjs'
import { readSlotCredentialIdentity } from '../oauth/oauth-credentials.mjs'
import { buildSlotSettingsEnv } from '../protocol/seed-policy.mjs'
import { buildKinSeedJson } from './workstation-profile.mjs'
import { isHexDeviceId } from './workstation-fingerprint.mjs'

export function readJsonSafe(p, fallback = null) {
  try {
    return JSON.parse(fs.readFileSync(p, 'utf8'))
  } catch {
    return fallback
  }
}

/** Official Claude Code version shared by Node identity and the slot CLI wire. */
export const OFFICIAL_CLI_VERSION = '2.1.321'
export const OFFICIAL_CLAUDE_CLI_UA = `claude-cli/${OFFICIAL_CLI_VERSION} (external, sdk-cli)`
export const OFFICIAL_STAINLESS = Object.freeze({
  stainless_lang: 'js',
  stainless_os: 'Linux',
  stainless_arch: 'x64',
  stainless_runtime: 'node',
  stainless_runtime_version: 'v26.12.1',
  stainless_package_version: '0.128.0',
})

export function officialClaudeCliUa(version = OFFICIAL_CLI_VERSION, entrypoint = 'cli') {
  const m = String(version || '').match(/(\d+\.\d+\.\d+)/)
  return `claude-cli/${m ? m[1] : OFFICIAL_CLI_VERSION} (external, ${entrypoint === 'cli' ? 'cli' : 'sdk-cli'})`
}

export function formatMetadataUserId({ deviceId, accountUuid, sessionId }) {
  // Official Messages user_id is device/account/session only.
  // A literal email (@) makes Anthropic 400 (has_at). Slot email belongs
  // on the telemetry sidecar, not this JSON.
  return JSON.stringify({
    device_id: deviceId || '',
    account_uuid: accountUuid || '',
    session_id: sessionId || '',
  })
}

function sha256Hex(s) {
  return crypto
    .createHash('sha256')
    .update(String(s || ''))
    .digest('hex')
}

/** 64-hex (generated or official machineID) goes out as-is. Legacy UUID stays hashed. */
export function outboundDeviceId(raw, fallback = 'kin-vm') {
  const s = String(raw || '').trim()
  if (isHexDeviceId(s)) return s
  return sha256Hex(s || fallback)
}

export function loadVmIdentity(exec = {}) {
  const home = exec.homeDir || ''
  const claudeDir = path.join(home, '.claude')
  const settings = readJsonSafe(path.join(claudeDir, 'settings.json'), {}) || {}
  const homeClaude = readJsonSafe(path.join(home, '.claude.json'), {}) || {}
  const dirClaude = readJsonSafe(path.join(claudeDir, '.claude.json'), {}) || {}
  const claudeJson = { ...dirClaude, ...homeClaude }
  const fp = exec.vm?.fingerprint || {}
  const mp = exec.vm?.machine_profile && typeof exec.vm.machine_profile === 'object' ? exec.vm.machine_profile : {}
  const oauth = exec.oauth || {}
  const seed = exec.seedPolicy || {}

  const timezone = fp.timezone || mp.timezone || exec.timezone || 'UTC'
  const locale = fp.locale || mp.locale || exec.locale || 'en_US.UTF-8'
  // Slot fingerprint / machine_profile is the only device source. Leftover ~/.claude.json
  // machineID is never outbound — guest collect also never rotates device_id.
  const deviceId = outboundDeviceId(mp.device_id || fp.device_id, exec.vmId || 'kin-vm')
  const sessionId = fp.session_id || crypto.randomUUID()
  const slotCred = readSlotCredentialIdentity(home)
  // Slot worker credentials.json is the only credential location.
  // Do not take account identity from leftover .claude.json / client inbound.
  const accountUuid = slotCred?.account_uuid || oauth.account_uuid || ''
  const orgUuid = slotCred?.org_uuid || oauth.org_uuid || ''
  // Credential email only — never leftover ~/.claude.json or inbound caller.
  const email = slotCred?.email || oauth.email || null
  // Slot leftover (2.1.233 / 2.1.234) must not leak into outbound UA or billing.
  const cliVersion = OFFICIAL_CLI_VERSION
  const userAgent = OFFICIAL_CLAUDE_CLI_UA

  // Do not merge leftover settings.env — old scripts (kill-switch /
  // ANTHROPIC_BASE_URL) would win over the current seed contract.
  const env = buildSlotSettingsEnv(seed, {
    timezone,
    locale,
    extra: seed.settings_json_override?.env,
  })

  const settingsOut = {
    ...(seed.settings_json_override && typeof seed.settings_json_override === 'object'
      ? seed.settings_json_override
      : {}),
    env,
    theme: seed.theme || settings.theme || 'dark',
    autoUpdates: false,
    grove_enabled: false,
  }

  return {
    vmId: exec.vmId || null,
    cliVersion,
    timezone,
    locale,
    kernel: mp.kernel_release || fp.kernel_release || exec.kernel || null,
    email,
    accountUuid,
    orgUuid,
    deviceId,
    sessionId,
    machineId: mp.machine_id || fp.machine_id || deviceId,
    userId: mp.device_id || claudeJson.userID || null,
    displayName: claudeJson.oauthAccount?.displayName || null,
    settings: settingsOut,
    metadataUserId: formatMetadataUserId({ deviceId, accountUuid, sessionId }),
    userAgent,
    ...(mp && Object.keys(mp).length ? { machine_profile: mp } : {}),
    fingerprint: {
      device_id: mp.device_id || fp.device_id || deviceId,
      ...(mp.machine_id || fp.machine_id ? { machine_id: mp.machine_id || fp.machine_id } : {}),
      session_id: sessionId,
      user_agent: userAgent,
      ...OFFICIAL_STAINLESS,
      stainless_os: mp.stainless_os || fp.stainless_os || OFFICIAL_STAINLESS.stainless_os,
      stainless_arch: mp.stainless_arch || fp.stainless_arch || OFFICIAL_STAINLESS.stainless_arch,
      x_app: 'cli',
      locale,
      timezone,
      os_pretty: mp.os_pretty || fp.os_pretty || exec.osPretty || null,
      ...(mp.os_version || fp.os_version ? { os_version: mp.os_version || fp.os_version } : {}),
      ...(mp.shell || fp.shell ? { shell: mp.shell || fp.shell } : {}),
      kernel_release: mp.kernel_release || fp.kernel_release || exec.kernel || null,
    },
  }
}

export function persistVmSettings(exec, identity) {
  if (!exec?.homeDir || !identity) return { wrote: false }
  const claudeDir = path.join(exec.homeDir, '.claude')
  fs.mkdirSync(claudeDir, { recursive: true })
  // Only settings.json affects CLI behavior — skip rewrite when unchanged (T7).
  const wrote = writeJsonIfChanged(path.join(claudeDir, 'settings.json'), identity.settings)
  // Descriptive sidecars carry timestamps; write atomically only when settings changed
  // to avoid per-request churn.
  if (wrote) {
    atomicWriteJson(path.join(claudeDir, 'kin-identity.json'), {
      vm_id: identity.vmId,
      cli_version: identity.cliVersion,
      timezone: identity.timezone,
      locale: identity.locale,
      kernel: identity.kernel,
      account_uuid: identity.accountUuid,
      org_uuid: identity.orgUuid,
      device_id: identity.deviceId,
      session_id: identity.sessionId,
      written_at: new Date().toISOString(),
    })
    atomicWriteJson(
      path.join(claudeDir, 'kin-seed.json'),
      buildKinSeedJson(
        {
          id: identity.vmId,
          kernel: exec.vm?.kernel || null,
          timezone: identity.timezone,
          locale: identity.locale,
          fingerprint: exec.vm?.fingerprint || identity.fingerprint,
          machine_profile: exec.vm?.machine_profile || null,
        },
        exec.seedPolicy || {},
        {
          cli_version: identity.cliVersion,
          timezone: identity.timezone,
          locale: identity.locale,
        },
      ),
    )
  }
  return { wrote }
}
