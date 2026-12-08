/**
 * One finished slot as a portable JSON document.
 * Secrets stay on the returned object; callers must not log the package.
 * Runtime counters, fingerprints, and cluster placement are not part of the
 * document: import mints a new workstation identity and never starts a container.
 */
import fs from 'node:fs'
import path from 'node:path'
import { validTimezone } from '../core/timezone.mjs'
import { normalizeAuthScheme } from '../oauth/auth-scheme.mjs'
import {
  persistOauthToVm,
  readWorkerCredentialFile,
  syncSlotClaudeProfileJson,
  writeWorkerCredentialFile,
} from '../oauth/oauth-credentials.mjs'
import { ensureVmSlotMachineProfile, toPublicSlotMachineProfile } from '../identity/slot-machine-profile.mjs'
import { slotHome } from './slot-identity.mjs'
import { oauthToSub2apiExport, sub2apiAccountToOauth } from '../oauth/sub2api-account.mjs'
import { parseScheduleLevelInput } from '../pool/credential-weight.mjs'
import { applyScheduleOff, applyUnschedulable, migrateScheduleRecord } from '../pool/schedule-state.mjs'
import { parseAllowedModelsPatch } from '../pool/slot-model-gate.mjs'
import { activeHoursOf, parseActiveHoursInput } from '../pool/active-hours.mjs'
import { parseVmQuotaOverride } from '../pool/vm-quota-override.mjs'
import { defaultSeedPolicy, standardSeedPolicy } from '../protocol/seed-policy.mjs'
import {
  applyGeneratedFingerprint,
  takenFingerprintKeys,
  writeGuestMachineIdFile,
} from '../identity/workstation-fingerprint.mjs'
import { assignComputerFingerprint } from '../identity/slot-computer.mjs'
import {
  createUnifiedComputerIdentity,
  readComputerProfile,
  resolveProxyGeoAndIp,
  syncUnifiedIdentityNetwork,
} from '../identity/unified-identity.mjs'
import { VM_ORIGIN, canBindProxyToVm, normalizeOwnerId } from '../admin/resource-owner.mjs'
import { enrichCodexAccountIdentity, readCodexAccounts, writeCodexAccounts } from './codex-slot.mjs'
import { getCodexKernelMode, upsertSharedCodexAccount } from '../transport/codex-kernel-supervisor.mjs'
import { importCodexAccountCredential } from '../transport/codex-kernel-client.mjs'
import { hasBoundExit, isLocalEgressProxy } from './egress.mjs'
import { isCragDebian13Kernel } from './custom-os-runtime.mjs'
import { normalizeOsKernel } from './os-catalog.mjs'
import { STANDARD_LOCALE, nextNumericIndex, padVm, parseVmIndex } from './vm-runtime.mjs'
import { parseSocks5Fields } from './proxy-pool.mjs'
import { seedFreshCliHome } from './vm-recreate.mjs'
import { atomicWriteJson, isValidVmId } from './vm-file.mjs'
import { bindVmProxy, getVm, listVms } from './vm-registry.mjs'
import { isCodexVm, stampVmKind } from './vm-kind.mjs'
import { isHostCodexSlot, normalizeRuntimeType, RUNTIME_DOCKER, RUNTIME_HOST, runtimeKind } from './runtime-kind.mjs'
import { resolveMigratedVmName } from './slot-code.mjs'
import { normalizeVmConfig, resolveMachineSpec } from './machine-spec.mjs'
import { deriveCredentialKey } from '../stats/credential-lifecycle-tracker.mjs'
import {
  SESSION_SLOT_MAX,
  SESSION_SLOT_MIN,
  normalizeCragKernelVersion,
  normalizeKernelDataplane,
  normalizeSlotPersonaPreset,
  parseCragKernelVersionPatch,
  parseKernelDataplanePatch,
  slotSupportsMachineProfileKernel,
} from './slot-engine.mjs'
export const VM_PACKAGE_TYPE = 'vm2api-vm-package'
export const VM_PACKAGE_VERSION = 1

const DEFAULT_KERNEL = 'ubuntu-24.04'

function fail(code, message) {
  return { ok: false, error: { code, message } }
}

function has(obj, key) {
  return !!obj && Object.prototype.hasOwnProperty.call(obj, key)
}

function cleanText(value, max) {
  return String(value ?? '')
    .trim()
    .slice(0, max)
}

function integer(value, min, max) {
  return typeof value === 'number' && Number.isInteger(value) && value >= min && value <= max
}

function operatorSchedulable(vm) {
  return !(vm?.schedule_manual === true && vm?.schedulable === false)
}

function engineOf(value) {
  if (value == null || value === '') return ''
  const raw = String(value).trim().toLowerCase()
  if (raw === 'inherit' || raw === 'global' || raw === 'default' || raw === 'auto') return ''
  if (raw === 'rust' || raw === 'kernel' || raw === 'kin-kernel') return 'rust'
  if (raw === 'go' || raw === 'worker' || raw === 'go-worker') return 'go'
  return null
}

function personaOf(value) {
  if (value == null || value === '') return ''
  const raw = String(value).trim().toLowerCase()
  if (raw === 'inherit' || raw === 'global' || raw === 'default') return ''
  const parsed = normalizeSlotPersonaPreset(value, { inherit: false })
  return parsed || null
}

function policyFromVm(vm, codex) {
  const policy = vm?.policy && typeof vm.policy === 'object' ? vm.policy : {}
  const out = {
    weight: integer(policy.weight, 1, 100) ? policy.weight : 1,
  }
  if (integer(policy.maxConcurrency, codex ? 1 : 0, 256)) {
    out.maxConcurrency = policy.maxConcurrency
    out.concurrencyOverride = policy.concurrencyOverride === true
  }
  if (integer(policy.maxRpm, 0, 1_000_000)) {
    out.maxRpm = policy.maxRpm
    out.rpmOverride = policy.rpmOverride === true
  }
  if (codex && integer(policy.maxSessions, 0, 256)) {
    out.maxSessions = policy.maxSessions
    out.sessionsOverride = policy.sessionsOverride === true
  }
  if (!codex && integer(policy.sessionSlots, SESSION_SLOT_MIN, SESSION_SLOT_MAX)) {
    out.sessionSlots = policy.sessionSlots
    out.sessionSlotsOverride = policy.sessionSlotsOverride === true
  }
  if (!codex) {
    if (policy.maxPrimarySessionsOverride === true && integer(policy.maxPrimarySessions, 1, SESSION_SLOT_MAX)) {
      out.maxPrimarySessions = policy.maxPrimarySessions
      out.maxPrimarySessionsOverride = true
    } else {
      out.maxPrimarySessions = null
      out.maxPrimarySessionsOverride = false
    }
    if (policy.maxSubagentsPerSessionOverride === true && integer(policy.maxSubagentsPerSession, 0, SESSION_SLOT_MAX)) {
      out.maxSubagentsPerSession = policy.maxSubagentsPerSession
      out.maxSubagentsPerSessionOverride = true
    } else {
      out.maxSubagentsPerSession = null
      out.maxSubagentsPerSessionOverride = false
    }
  }
  if (policy.priority != null) out.priority = policy.priority
  if (policy.quota && typeof policy.quota === 'object') out.quota = policy.quota
  if (Array.isArray(policy.allowed_models)) out.allowed_models = policy.allowed_models
  // Explicit null: writing the package back restores a 24h slot instead of keeping a later window.
  out.active_hours = activeHoursOf({ policy })
  return out
}

function proxyDocument(proxy, label) {
  if (!proxy || typeof proxy !== 'object') return null
  if (isLocalEgressProxy(proxy)) return { kind: 'local' }
  const host = cleanText(proxy.host, 253)
  const port = Number(proxy.port)
  if (!host || !Number.isInteger(port)) return null
  const username = proxy.username == null || proxy.username === '' ? null : String(proxy.username)
  const password = username == null || proxy.password == null ? null : String(proxy.password)
  return {
    kind: 'socks5',
    host,
    port,
    username,
    password,
    label: cleanText(label || proxy.label, 80) || null,
  }
}

function codexAccount(row) {
  if (!row || typeof row !== 'object') return null
  const access = String(row.access_token || '').trim()
  const refresh = String(row.refresh_token || '').trim()
  if (!access && !refresh) return null
  return {
    id: cleanText(row.id || row.email || row.chatgpt_account_id || 'codex', 120) || 'codex',
    access_token: access,
    refresh_token: refresh,
    id_token: String(row.id_token || ''),
    expires_at: Number(row.expires_at) || 0,
    chatgpt_account_id: cleanText(row.chatgpt_account_id, 80),
    email: cleanText(row.email, 120) || null,
  }
}

export function buildVmPackage({
  vm,
  proxy = null,
  proxyLabel = null,
  claudeCred = null,
  codexAccounts = [],
  now = new Date(),
} = {}) {
  const codex = isCodexVm(vm)
  const kind = stampVmKind({}, vm)
  const runtimeType = runtimeKind(vm)
  const hostCodex = codex && runtimeType === RUNTIME_HOST
  const doc = {
    type: VM_PACKAGE_TYPE,
    version: VM_PACKAGE_VERSION,
    exported_at: now.toISOString(),
    vm: {
      id: vm.id,
      name: vm.name || vm.id,
      platform: kind.platform,
      family: kind.family,
      runtime_type: runtimeType,
      kernel: hostCodex ? normalizeOsKernel(vm.kernel) || null : normalizeOsKernel(vm.kernel) || DEFAULT_KERNEL,
      timezone: vm.timezone || null,
      timezone_source: vm.timezone_source || 'auto',
      locale: vm.locale || STANDARD_LOCALE,
      region: vm.region || null,
      note: vm.note || '',
      persona_preset: personaOf(vm.persona_preset) || '',
      inference_engine: engineOf(vm.inference_engine) || '',
      dataplane: normalizeKernelDataplane(vm.dataplane, { inherit: true }) || '',
      crag_kernel_version: normalizeCragKernelVersion(vm.crag_kernel_version, { inherit: true }) || '',
      auth_scheme: codex ? '' : normalizeAuthScheme(vm.claude?.auth_scheme || vm.auth_scheme),
      proxy_cli_enabled: hasBoundExit(proxy || vm.proxy),
      schedulable: operatorSchedulable(vm),
      schedule_manual: vm.schedule_manual === true,
      policy: policyFromVm(vm, codex),
      seed_policy: defaultSeedPolicy(vm.seed_policy || {}),
    },
    proxy: proxyDocument(proxy, proxyLabel),
    credential: null,
  }
  if (codex) {
    const accounts = (Array.isArray(codexAccounts) ? codexAccounts : []).map(codexAccount).filter(Boolean)
    if (accounts.length) doc.credential = { platform: 'openai', accounts }
  } else if (claudeCred && (claudeCred.access_token || claudeCred.refresh_token || claudeCred.api_key)) {
    doc.credential = {
      platform: 'anthropic',
      export: oauthToSub2apiExport(vm, claudeCred, { now }),
    }
  }
  return doc
}

function parsePolicy(raw, codex) {
  if (raw == null) return { ok: true, value: {} }
  if (typeof raw !== 'object' || Array.isArray(raw)) return fail('invalid_package', 'vm.policy 必须是对象')
  const value = {}
  if (has(raw, 'maxConcurrency')) {
    if (!integer(raw.maxConcurrency, codex ? 1 : 0, 256)) {
      return fail('invalid_package', 'maxConcurrency 超出范围')
    }
    value.maxConcurrency = raw.maxConcurrency
    value.concurrencyOverride = raw.concurrencyOverride !== false
  } else if (has(raw, 'concurrencyOverride')) {
    if (typeof raw.concurrencyOverride !== 'boolean') return fail('invalid_package', 'concurrencyOverride 必须是布尔')
    value.concurrencyOverride = raw.concurrencyOverride
  }
  if (has(raw, 'maxRpm')) {
    if (!integer(raw.maxRpm, 0, 1_000_000)) return fail('invalid_package', 'maxRpm 超出范围')
    value.maxRpm = raw.maxRpm
    value.rpmOverride = raw.rpmOverride !== false
  } else if (has(raw, 'rpmOverride')) {
    if (typeof raw.rpmOverride !== 'boolean') return fail('invalid_package', 'rpmOverride 必须是布尔')
    value.rpmOverride = raw.rpmOverride
  }
  if (codex && has(raw, 'maxSessions')) {
    if (!integer(raw.maxSessions, 0, 256)) return fail('invalid_package', 'maxSessions 超出范围')
    value.maxSessions = raw.maxSessions
    value.sessionsOverride = raw.sessionsOverride !== false
  }
  if (!codex && has(raw, 'sessionSlots')) {
    if (raw.sessionSlots == null) {
      value.sessionSlots = null
      value.sessionSlotsOverride = false
    } else if (!integer(raw.sessionSlots, SESSION_SLOT_MIN, SESSION_SLOT_MAX)) {
      return fail('invalid_package', 'sessionSlots 超出范围')
    } else {
      value.sessionSlots = raw.sessionSlots
      value.sessionSlotsOverride = raw.sessionSlotsOverride !== false
    }
  }
  if (!codex && has(raw, 'maxPrimarySessions')) {
    if (raw.maxPrimarySessions == null) {
      value.maxPrimarySessions = null
      value.maxPrimarySessionsOverride = false
    } else if (!integer(raw.maxPrimarySessions, 1, SESSION_SLOT_MAX)) {
      return fail('invalid_package', 'maxPrimarySessions 超出范围')
    } else {
      value.maxPrimarySessions = raw.maxPrimarySessions
      value.maxPrimarySessionsOverride = raw.maxPrimarySessionsOverride !== false
    }
  }
  if (!codex && has(raw, 'maxSubagentsPerSession')) {
    if (raw.maxSubagentsPerSession == null) {
      value.maxSubagentsPerSession = null
      value.maxSubagentsPerSessionOverride = false
    } else if (!integer(raw.maxSubagentsPerSession, 0, SESSION_SLOT_MAX)) {
      return fail('invalid_package', 'maxSubagentsPerSession 超出范围')
    } else {
      value.maxSubagentsPerSession = raw.maxSubagentsPerSession
      value.maxSubagentsPerSessionOverride = raw.maxSubagentsPerSessionOverride !== false
    }
  }
  if (has(raw, 'weight')) {
    if (!integer(raw.weight, 1, 100)) return fail('invalid_package', 'weight 必须是 1 到 100 的整数')
    value.weight = raw.weight
  }
  if (has(raw, 'priority')) {
    const parsed = parseScheduleLevelInput(raw.priority)
    if (!parsed.ok) return fail('invalid_package', parsed.error || '调度等级无效')
    value.priority = parsed.value
  }
  if (has(raw, 'quota')) {
    const parsed = parseVmQuotaOverride(raw.quota)
    if (!parsed.ok) return fail('invalid_package', parsed.error || '配额覆盖无效')
    value.quota = parsed.value
  }
  if (has(raw, 'allowed_models')) {
    const parsed = parseAllowedModelsPatch(raw.allowed_models, { platform: codex ? 'openai' : 'anthropic' })
    if (!parsed.ok) return fail('invalid_package', parsed.error || '允许模型无效')
    value.allowed_models = parsed.value
  }
  if (has(raw, 'active_hours')) {
    const parsed = parseActiveHoursInput(raw.active_hours)
    if (!parsed.ok) return fail('invalid_package', parsed.error || '工作时段配置无效')
    value.active_hours = parsed.value
  }
  return { ok: true, value }
}

function parseProxy(raw) {
  if (raw == null) return { ok: true, value: null }
  if (typeof raw !== 'object' || Array.isArray(raw)) return fail('invalid_package', 'proxy 必须是对象或 null')
  const kind = cleanText(raw.kind || raw.scheme, 16).toLowerCase()
  if (kind === 'local' || raw.host === 'local') return { ok: true, value: { kind: 'local' } }
  if (raw.password && !cleanText(raw.username ?? raw.user, 200)) {
    return fail('invalid_proxy', 'SOCKS5 不能只有密码没有用户名')
  }
  const parsed = parseSocks5Fields({
    host: raw.host,
    port: raw.port,
    username: raw.username ?? raw.user,
    password: raw.password ?? raw.pass,
  })
  if (!parsed) return fail('invalid_proxy', 'SOCKS5 地址无效')
  return {
    ok: true,
    value: {
      kind: 'socks5',
      host: parsed.host,
      port: parsed.port,
      username: parsed.username,
      password: parsed.password,
      label: cleanText(raw.label, 80) || null,
    },
  }
}

function parseCredential(raw, codex) {
  if (raw == null) return { ok: true, value: null }
  if (typeof raw !== 'object' || Array.isArray(raw)) return fail('invalid_package', 'credential 必须是对象或 null')
  const platform = cleanText(raw.platform, 16).toLowerCase()
  if (codex || platform === 'openai') {
    if (!codex) return fail('credential_kind_mismatch', 'Claude 槽的包不能带 Codex 凭证')
    const rows = Array.isArray(raw.accounts) ? raw.accounts : []
    const accounts = rows.map(codexAccount).filter(Boolean)
    if (!accounts.length) return fail('credential_required', 'Codex 包需要 access_token 或 refresh_token')
    return { ok: true, value: { platform: 'openai', accounts } }
  }
  if (codex) return fail('credential_kind_mismatch', 'Codex 槽的包不能带 Claude 凭证')
  const exportDoc = raw.export && typeof raw.export === 'object' ? raw.export : raw
  let oauth
  try {
    oauth = sub2apiAccountToOauth(exportDoc)
  } catch {
    oauth = null
  }
  if (!oauth?.access_token && !oauth?.refresh_token && !oauth?.api_key) {
    return fail('credential_required', 'Claude 包需要 access_token、refresh_token 或 api_key')
  }
  return { ok: true, value: { platform: 'anthropic', export: exportDoc, oauth } }
}

export function parseVmPackage(doc) {
  if (!doc || typeof doc !== 'object' || Array.isArray(doc)) return fail('invalid_package', '包必须是 JSON 对象')
  if (doc.type !== VM_PACKAGE_TYPE || doc.version !== VM_PACKAGE_VERSION) {
    return fail('invalid_package', '不是 vm2api 单槽包')
  }
  const vm = doc.vm && typeof doc.vm === 'object' ? doc.vm : null
  if (!vm) return fail('invalid_package', '缺少 vm')
  const id = String(vm.id || '').replace(/[^a-zA-Z0-9_-]/g, '')
  if (!isValidVmId(id)) return fail('invalid_id', 'vm.id 无效')
  const probe = { platform: vm.platform, family: vm.family }
  const codex = isCodexVm(probe)
  const rawRuntime = has(doc, 'runtime_type') && doc.runtime_type !== '' ? doc.runtime_type : vm.runtime_type
  let runtimeType = null
  if (rawRuntime != null && String(rawRuntime).trim() !== '') {
    runtimeType = normalizeRuntimeType(rawRuntime, null)
    if (!runtimeType) {
      return fail(
        'invalid_runtime_type',
        codex ? 'runtime_type 必须是 host、docker 或 kvm' : 'runtime_type 必须是 docker 或 kvm',
      )
    }
    if (!codex && runtimeType === RUNTIME_HOST) {
      return fail('invalid_runtime_type', '仅 OpenAI/Codex 槽位支持宿主机服务模式')
    }
  }
  const hostCodexPackage = codex && runtimeType === RUNTIME_HOST
  const hasKernel = vm.kernel != null && String(vm.kernel).trim() !== ''
  const requestedKernel = hasKernel ? normalizeOsKernel(vm.kernel) : hostCodexPackage ? null : DEFAULT_KERNEL
  if (hasKernel && !requestedKernel) {
    return fail('invalid_kernel', '未知系统')
  }
  const cragDebian13Package = !hostCodexPackage && isCragDebian13Kernel(requestedKernel)
  if (codex && (cragDebian13Package || isCragDebian13Kernel(requestedKernel))) {
    return fail('invalid_create_dataplane', 'crag-debian13 仅支持 Anthropic CRAG 槽位')
  }
  let timezone = null
  if (vm.timezone != null && String(vm.timezone).trim() !== '') {
    timezone = validTimezone(vm.timezone)
    if (!timezone) return fail('invalid_package', '时区无效')
  }
  const source = cleanText(vm.timezone_source, 16)
  if (source && source !== 'auto' && source !== 'manual' && source !== 'proxy_geo') {
    return fail('invalid_package', 'timezone_source 无效')
  }
  const engine = engineOf(vm.inference_engine)
  if (engine == null) return fail('invalid_package', 'inference_engine 无效')
  const persona = personaOf(vm.persona_preset)
  if (persona == null) return fail('invalid_package', 'persona_preset 无效')
  const dataplane = parseKernelDataplanePatch(vm.dataplane)
  if (!dataplane.ok) return fail('invalid_package', dataplane.error || 'dataplane 无效')
  const cragVersion = parseCragKernelVersionPatch(vm.crag_kernel_version)
  if (!cragVersion.ok) return fail('invalid_package', cragVersion.error || 'crag_kernel_version 无效')
  const effectiveDataplane = !codex && cragDebian13Package ? 'crag' : dataplane.value
  const effectiveCragVersion = !codex && cragDebian13Package ? cragVersion.value || 'v2' : cragVersion.value
  const policy = parsePolicy(vm.policy, codex)
  if (!policy.ok) return policy
  const proxy = parseProxy(doc.proxy)
  if (!proxy.ok) return proxy
  const credential = parseCredential(has(doc, 'credential') ? doc.credential : null, codex)
  if (!credential.ok) return credential
  const auth = normalizeAuthScheme(vm.auth_scheme)
  if (vm.auth_scheme && !auth) return fail('invalid_package', 'auth_scheme 无效')
  return {
    ok: true,
    value: {
      id,
      codex,
      vm: {
        name: cleanText(vm.name, 80),
        platform: codex ? 'openai' : 'anthropic',
        family: codex ? 'codex' : 'claude',
        runtime_type: runtimeType,
        kernel: requestedKernel,
        timezone,
        timezone_source: source || (timezone ? 'manual' : 'auto'),
        locale: cleanText(vm.locale, 64) || STANDARD_LOCALE,
        region: cleanText(vm.region, 64) || null,
        note: cleanText(vm.note, 240),
        persona_preset: persona,
        inference_engine: engine,
        dataplane: effectiveDataplane,
        crag_kernel_version: effectiveCragVersion,
        auth_scheme: auth,
        proxy_cli_enabled: vm.proxy_cli_enabled === true,
        schedulable: vm.schedulable !== false,
        schedule_manual: vm.schedule_manual === true,
        policy: policy.value,
        seed_policy: vm.seed_policy && typeof vm.seed_policy === 'object' ? defaultSeedPolicy(vm.seed_policy) : null,
      },
      proxy: proxy.value,
      credential: credential.value,
    },
  }
}

function applyPolicy(vm, policy, codex) {
  vm.policy = { ...(vm.policy || {}), inflight: vm.policy?.inflight || 0 }
  if (has(policy, 'maxConcurrency')) {
    vm.policy.maxConcurrency = policy.maxConcurrency
    vm.policy.concurrencyOverride = policy.concurrencyOverride === true
  } else if (has(policy, 'concurrencyOverride')) {
    vm.policy.concurrencyOverride = policy.concurrencyOverride
  }
  if (has(policy, 'maxRpm')) {
    vm.policy.maxRpm = policy.maxRpm
    vm.policy.rpmOverride = policy.rpmOverride === true
  } else if (has(policy, 'rpmOverride')) {
    vm.policy.rpmOverride = policy.rpmOverride
  }
  if (codex && has(policy, 'maxSessions')) {
    vm.policy.maxSessions = policy.maxSessions
    vm.policy.sessionsOverride = policy.sessionsOverride === true
  }
  if (!codex && has(policy, 'sessionSlots')) {
    vm.policy.sessionSlots = policy.sessionSlots
    vm.policy.sessionSlotsOverride = policy.sessionSlotsOverride === true
  }
  if (!codex && has(policy, 'maxPrimarySessions')) {
    vm.policy.maxPrimarySessions = policy.maxPrimarySessions
    vm.policy.maxPrimarySessionsOverride = policy.maxPrimarySessionsOverride === true
  }
  if (!codex && has(policy, 'maxSubagentsPerSession')) {
    vm.policy.maxSubagentsPerSession = policy.maxSubagentsPerSession
    vm.policy.maxSubagentsPerSessionOverride = policy.maxSubagentsPerSessionOverride === true
  }
  if (has(policy, 'weight')) vm.policy.weight = policy.weight
  if (has(policy, 'priority')) {
    if (policy.priority == null) delete vm.policy.priority
    else vm.policy.priority = policy.priority
  }
  if (has(policy, 'quota')) {
    if (policy.quota) vm.policy.quota = policy.quota
    else delete vm.policy.quota
  }
  if (has(policy, 'allowed_models')) {
    if (Array.isArray(policy.allowed_models) && policy.allowed_models.length) {
      vm.policy.allowed_models = policy.allowed_models
    } else delete vm.policy.allowed_models
  }
  if (has(policy, 'active_hours')) {
    if (policy.active_hours) vm.policy.active_hours = policy.active_hours
    else delete vm.policy.active_hours
  }
}

function applyTraits(vm, spec) {
  const traits = spec.vm
  stampVmKind(vm, traits)
  if (traits.name) vm.name = traits.name
  vm.kernel = isHostCodexSlot(vm) ? null : traits.kernel || vm.kernel || DEFAULT_KERNEL
  if (traits.timezone) {
    vm.timezone = traits.timezone
    vm.timezone_source = traits.timezone_source || 'manual'
    if (vm.fingerprint && typeof vm.fingerprint === 'object') vm.fingerprint.timezone = traits.timezone
  } else if (traits.timezone_source) {
    vm.timezone_source = traits.timezone_source
  }
  if (traits.locale) vm.locale = traits.locale
  vm.region = traits.region
  vm.note = traits.note
  if (traits.persona_preset) vm.persona_preset = traits.persona_preset
  else delete vm.persona_preset
  if (traits.inference_engine) vm.inference_engine = traits.inference_engine
  else delete vm.inference_engine
  if (traits.dataplane) vm.dataplane = traits.dataplane
  else delete vm.dataplane
  if (traits.crag_kernel_version) vm.crag_kernel_version = traits.crag_kernel_version
  else delete vm.crag_kernel_version
  if (!spec.codex) {
    vm.claude = vm.claude && typeof vm.claude === 'object' ? vm.claude : {}
    if (traits.auth_scheme) vm.claude.auth_scheme = traits.auth_scheme
  }
  // proxy_cli_enabled follows bindVmProxy, not the package trait.
  applyPolicy(vm, traits.policy, spec.codex)
  if (traits.seed_policy) vm.seed_policy = traits.seed_policy
  vm.updated_at = new Date().toISOString()
}

function applySchedule(vm, spec, hasCredential) {
  migrateScheduleRecord(vm)
  const operatorOff = spec.vm.schedule_manual === true && spec.vm.schedulable === false
  if (operatorOff) {
    applyScheduleOff(vm, true)
    return
  }
  if (!hasCredential) {
    applyUnschedulable(vm, 'no_credential')
    return
  }
  // Importing a package is an operator action: its switch decides, and it reopens 不可调度.
  applyScheduleOff(vm, spec.vm.schedulable === false)
}

function credentialPresent(spec, vm) {
  if (spec.credential) return true
  if (spec.codex) return !!(vm.codex?.has_access || vm.codex?.has_refresh)
  return !!(vm.claude?.has_access || vm.claude?.has_refresh || vm.claude?.has_api_key)
}

async function writeCodexPackageCredential(
  projectRoot,
  id,
  vm,
  spec,
  { routingConfig = {}, codexKernelOps = {} } = {},
) {
  const accounts = spec.credential?.accounts || []
  const primary = accounts[0]
  if (!primary) return { ok: true }
  const modeFn = codexKernelOps?.getCodexKernelMode || getCodexKernelMode
  const useShared =
    modeFn() === 'shared' && (Boolean(codexKernelOps?.upsertSharedCodexAccount) || process.env.KIN_CRS_MOCK !== '1')
  if (useShared) {
    const upsertFn = codexKernelOps?.upsertSharedCodexAccount || upsertSharedCodexAccount
    const upserted = await upsertFn(vm, { projectRoot, routing: routingConfig })
    if (upserted?.ok && upserted.mode === 'shared') {
      // ABI 2 single-writer red line: hand credentials to the shared Rust kernel instead of
      // writing codex-credentials.json directly from Node.
      const enriched = enrichCodexAccountIdentity({ ...primary })
      const credential = {
        access_token: enriched.access_token || '',
        refresh_token: enriched.refresh_token || '',
        ...(enriched.id_token ? { id_token: enriched.id_token } : {}),
        ...(enriched.chatgpt_account_id ? { chatgpt_account_id: enriched.chatgpt_account_id } : {}),
        ...(enriched.email ? { email: enriched.email } : {}),
        ...(enriched.expires_at ? { expires_at: enriched.expires_at } : {}),
        ...(enriched.account_id ? { account_id: enriched.account_id } : {}),
        ...(enriched.chatgpt_plan_type ? { chatgpt_plan_type: enriched.chatgpt_plan_type } : {}),
        ...(enriched.chatgpt_subscription_active_until
          ? { chatgpt_subscription_active_until: enriched.chatgpt_subscription_active_until }
          : {}),
      }
      const target = {
        mode: 'shared',
        socketPath: upserted.socketPath,
        tokenPath: upserted.tokenPath,
        token: upserted.token,
      }
      const importFn = codexKernelOps?.importCodexAccountCredential || importCodexAccountCredential
      const imported = await importFn(target, id, {
        env_generation: upserted.envGeneration,
        credential,
      })
      if (!imported?.ok) {
        return {
          ok: false,
          status: imported?.status >= 400 && imported?.status < 600 ? imported.status : 502,
          error: {
            code: imported?.code || 'codex_credential_import_failed',
            message: String(imported?.error || imported?.code || 'codex_credential_import_failed'),
          },
        }
      }
      return { ok: true, account: enriched, viaShared: true }
    }
    const canFallbackPerSlot =
      upserted?.fallbackToPerSlot === true ||
      upserted?.reason === 'bin_missing' ||
      upserted?.reason === 'abi2_unsupported'
    if (!canFallbackPerSlot) {
      return {
        ok: false,
        status: upserted?.status >= 400 && upserted?.status < 600 ? upserted.status : 502,
        error: {
          code: upserted?.code || upserted?.reason || 'codex_shared_upsert_failed',
          message: String(upserted?.error || upserted?.reason || 'codex_shared_upsert_failed'),
        },
      }
    }
  }
  writeCodexAccounts(projectRoot, id, accounts)
  return { ok: true, account: enrichCodexAccountIdentity({ ...primary }), viaShared: false }
}

async function writeCredential(projectRoot, id, vm, spec, opts = {}) {
  if (!spec.credential) return { ok: true }
  if (spec.codex) {
    return writeCodexPackageCredential(projectRoot, id, vm, spec, opts)
  }
  const home = path.join(projectRoot, 'vms', id, 'cli-home')
  const vmPath = path.join(projectRoot, 'vms', `${id}.json`)
  const oauth = spec.credential.oauth
  let vmRecord = null
  try {
    vmRecord = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  } catch {}
  let oauthToWrite = oauth
  let includeMachineProfile = false
  if (vmRecord && !isCodexVm(vmRecord)) {
    const hadOptIn = vmRecord.machine_profile_opt_in === true
    const ensured = ensureVmSlotMachineProfile(vmRecord, {
      accountUuid: oauth.account_uuid || null,
      email: oauth.email || null,
      orgUuid: oauth.org_uuid || null,
      timezoneHint: vmRecord.proxy?.geo?.timezone || vmRecord.timezone || undefined,
    })
    if (ensured.profile) {
      vmRecord.machine_profile_opt_in = true
      includeMachineProfile = slotSupportsMachineProfileKernel(projectRoot, vmRecord, { homeDir: home })
      if (includeMachineProfile) {
        oauthToWrite = {
          ...oauth,
          machineProfile: toPublicSlotMachineProfile(ensured.profile),
        }
      } else if (oauth && typeof oauth === 'object' && ('machineProfile' in oauth || 'machine_profile' in oauth)) {
        const { machineProfile: _mp1, machine_profile: _mp2, ...restOauth } = oauth
        oauthToWrite = restOauth
      }
      if (ensured.changed || !hadOptIn) {
        vmRecord.updated_at = new Date().toISOString()
        atomicWriteJson(vmPath, vmRecord, { mode: 0o600 })
      }
    }
  }
  const file = writeWorkerCredentialFile(
    home,
    oauthToWrite,
    includeMachineProfile ? { vm: vmRecord } : { includeMachineProfile: false },
  )
  if (!file) return fail('credential_required', 'Claude 包需要 access_token、refresh_token 或 api_key')
  persistOauthToVm(vmPath, oauthToWrite, { acceptLiveGrant: true, operatorImport: true })
  try {
    const saved = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
    if (saved && !isCodexVm(saved) && saved.machine_profile?.device_id) {
      syncSlotClaudeProfileJson(home, saved, {
        workDir: '/run/kin/work',
        containerHome: slotHome(saved),
        wipeAccountState: false,
      })
    }
  } catch {}
  return { ok: true }
}

function mirrorCodex(vm, account) {
  if (!account) return
  vm.codex = {
    ...(vm.codex && typeof vm.codex === 'object' ? vm.codex : {}),
    has_access: !!account.access_token,
    has_refresh: !!account.refresh_token,
    chatgpt_account_id: account.chatgpt_account_id || null,
    email: account.email || null,
    expires_at: account.expires_at || null,
  }
}

/**
 * Same ownership rule as the panel bind routes: a tenant binds only its own
 * SOCKS rows, never px-local or a platform/other-tenant row with equal credentials.
 * Runs before any file is written so a refused package leaves nothing behind.
 */
function proxyBindAllowed(spec, vm, role, proxyPool) {
  if (!spec.proxy) return true
  let owner = null
  if (spec.proxy.kind === 'local') {
    if (role === 'user') return false
  } else {
    const found = proxyPool.findSocks?.(spec.proxy)
    owner = found ? found.owner_user_id : vm.owner_user_id || null
  }
  return canBindProxyToVm({ owner_user_id: owner }, vm, { role })
}

async function attachProxy(projectRoot, id, spec, proxyPool, ownerUserId) {
  if (!spec.proxy) {
    proxyPool.unbindVm?.(id)
    bindVmProxy(projectRoot, id, null)
    return { ok: true }
  }
  if (spec.proxy.kind === 'local') {
    const ensured = proxyPool.ensureLocal()
    const proxyId = ensured?.proxy?.id
    if (!proxyId) return fail('proxy_import_failed', '本机直连出口不可用')
    const bound = proxyPool.bind(proxyId, id)
    if (!bound.ok) return fail(bound.error || 'proxy_bind_failed', '绑定直连出口失败')
    // bind() lands a node slot on its own VPS's local row, not the control plane's.
    bindVmProxy(projectRoot, id, proxyPool.getProxyByIdWithAuth(bound.proxy?.id || proxyId))
    return { ok: true }
  }
  const ensured = proxyPool.ensureSocks(spec.proxy, { ownerUserId, label: spec.proxy.label })
  if (!ensured.ok) return fail(ensured.error || 'invalid_proxy', 'SOCKS5 无法写入')
  const bound = proxyPool.bind(ensured.proxy.id, id)
  if (!bound.ok) {
    const message = bound.error === 'proxy_bind_limit' ? 'SOCKS5 绑定数量已满' : '绑定 SOCKS5 失败'
    return fail(bound.error || 'proxy_bind_failed', message)
  }
  bindVmProxy(projectRoot, id, proxyPool.getProxyByIdWithAuth(ensured.proxy.id))
  return { ok: true }
}

function finishControl(projectRoot, id, spec, status, { telemetryDefaultEnabled = false } = {}) {
  const file = path.join(projectRoot, 'vms', `${id}.json`)
  const vm = JSON.parse(fs.readFileSync(file, 'utf8'))
  applyTraits(vm, spec)
  if (telemetryDefaultEnabled === true && !isCodexVm(vm)) {
    vm.seed_policy = standardSeedPolicy(vm.seed_policy || {}, { defaultEnabled: true })
  }
  applySchedule(vm, spec, credentialPresent(spec, vm))
  vm.status = status
  // Do not reset proxy_cli_enabled: attachProxy/bindVmProxy owns it.
  vm.updated_at = new Date().toISOString()
  atomicWriteJson(file, vm, { mode: 0o600 })
  return vm
}

export function exportVmPackage(projectRoot, id, proxyPool, now = new Date()) {
  const vm = getVm(projectRoot, id)
  if (!vm) return fail('vm_not_found', 'VM not found')
  const proxyId = vm.proxy?.id || null
  const proxy = proxyId && proxyPool?.getProxyByIdWithAuth ? proxyPool.getProxyByIdWithAuth(proxyId) : null
  const label = proxyId && proxyPool?.labelOf ? proxyPool.labelOf(proxyId) : null
  const home = path.join(projectRoot, 'vms', id, 'cli-home')
  return {
    ok: true,
    package: buildVmPackage({
      vm,
      proxy: proxy || vm.proxy,
      proxyLabel: label,
      claudeCred: isCodexVm(vm) ? null : readWorkerCredentialFile(home),
      codexAccounts: isCodexVm(vm) ? readCodexAccounts(projectRoot, id) : [],
      now,
    }),
  }
}

export async function commitVmPackage({
  projectRoot,
  parsed,
  mode,
  targetId = null,
  owner = { role: 'admin', userId: null },
  proxyPool,
  occupied = [],
  telemetryDefaultEnabled = false,
  slotRegistry = null,
  lifecycleTracker = null,
  routingConfig = {},
  codexKernelOps = {},
  actor = null,
  loadSource = 'vm_package',
}) {
  if (!parsed?.ok)
    return { ok: false, status: 400, error: parsed?.error || { code: 'invalid_package', message: '包无效' } }
  const spec = parsed.value
  // Tenants cannot read or write seed-settings; a package must not smuggle them in either.
  if (owner.role === 'user') spec.vm.seed_policy = null
  const create = mode === 'create'
  const hasExplicitPackageName = Boolean(spec.vm.name && String(spec.vm.name).trim())
  let id = create ? spec.id : targetId
  let renamedFrom = null
  if (!isValidVmId(id)) return { ok: false, status: 400, error: { code: 'invalid_id', message: 'vm.id 无效' } }
  if (create && fs.existsSync(path.join(projectRoot, 'vms', `${id}.json`))) {
    renamedFrom = id
    id = nextFreePackageVmId(projectRoot, occupied)
    const oldLabel = slotLabel(renamedFrom)
    if (!spec.vm.name || spec.vm.name === oldLabel || spec.vm.name === renamedFrom) spec.vm.name = slotLabel(id)
  }
  const file = path.join(projectRoot, 'vms', `${id}.json`)
  if (!create && !fs.existsSync(file)) {
    return { ok: false, status: 404, error: { code: 'vm_not_found', message: 'VM not found' } }
  }

  let status = 'stopped'
  let vm
  const createRuntimeType = spec.vm.runtime_type || (spec.codex ? RUNTIME_HOST : RUNTIME_DOCKER)
  const hostCodexCreate = create && spec.codex && createRuntimeType === RUNTIME_HOST
  if (create) {
    const existing = listVms(projectRoot)
    const generated = hostCodexCreate
      ? null
      : assignComputerFingerprint(
          projectRoot,
          {
            id,
            kernel: spec.vm.kernel || DEFAULT_KERNEL,
            timezone: spec.vm.timezone,
            locale: spec.vm.locale,
            runtime: { type: createRuntimeType },
          },
          { taken: takenFingerprintKeys(existing) },
        )
    vm = {
      id,
      name: spec.vm.name || id,
      status: 'stopped',
      kernel: hostCodexCreate ? null : spec.vm.kernel || DEFAULT_KERNEL,
      timezone: generated?.timezone ?? spec.vm.timezone ?? null,
      timezone_source: spec.vm.timezone ? 'manual' : 'auto',
      locale: generated?.locale || spec.vm.locale || STANDARD_LOCALE,
      region: null,
      note: '',
      proxy: null,
      policy: { maxConcurrency: 0, concurrencyOverride: false, maxRpm: 0, rpmOverride: false, weight: 1, inflight: 0 },
      ...(generated ? { fingerprint: applyGeneratedFingerprint({}, generated) } : {}),
      stats: {},
      created_at: new Date().toISOString(),
      updated_at: new Date().toISOString(),
      schedulable: false,
      schedule_disabled_reason: 'no_credential',
      unschedulable: { reason: 'no_credential', detail: null, at: new Date().toISOString() },
      proxy_cli_enabled: false,
      proxy_required: false,
      seed_policy: standardSeedPolicy({}, { defaultEnabled: telemetryDefaultEnabled === true }),
      runtime: { type: createRuntimeType },
      ...(!hostCodexCreate
        ? { machine: resolveMachineSpec({ config: normalizeVmConfig(), runtime: createRuntimeType }) }
        : {}),
      ...(!spec.codex ? { machine_profile_opt_in: true } : {}),
      owner_user_id: owner.role === 'user' ? normalizeOwnerId(owner.userId) : null,
      origin: owner.role === 'user' ? VM_ORIGIN.userCreated : VM_ORIGIN.platform,
    }
    fs.mkdirSync(path.dirname(file), { recursive: true })
  } else {
    vm = JSON.parse(fs.readFileSync(file, 'utf8'))
    if (vm.node_id) {
      return {
        ok: false,
        status: 409,
        error: { code: 'remote_unsupported', message: '集群节点上的虚拟机不能用包写回' },
      }
    }
    if (isCodexVm(vm) !== spec.codex) {
      return {
        ok: false,
        status: 409,
        error: { code: 'credential_kind_mismatch', message: '不能把包写到不同平台的槽' },
      }
    }
    status = vm.status || 'stopped'
  }
  if (!proxyBindAllowed(spec, vm, owner.role, proxyPool)) {
    return { ok: false, status: 403, error: { code: 'proxy_forbidden', message: '无权绑定这个出口' } }
  }
  applyTraits(vm, spec)
  if (create && telemetryDefaultEnabled === true && !isCodexVm(vm)) {
    vm.seed_policy = standardSeedPolicy(vm.seed_policy || {}, { defaultEnabled: true })
  }
  if (create) applySchedule(vm, spec, false)
  atomicWriteJson(file, vm, { mode: 0o600 })
  if (create) {
    if (hostCodexCreate) {
      const computerDir = path.join(projectRoot, 'data', 'computers', id)
      try {
        const codexIdentity = createUnifiedComputerIdentity({
          projectRoot,
          envId: id,
          outDir: computerDir,
          provider: 'codex',
          platform: 'linux',
          explicitGeo:
            vm.timezone || vm.locale
              ? {
                  ...(vm.timezone ? { timezone: vm.timezone } : {}),
                  ...(vm.locale ? { locale: vm.locale } : {}),
                }
              : null,
          fingerprintRev: 1,
        })
        const installationId = codexIdentity?.profile?.device?.installation_id || null
        if (installationId) {
          vm.device_id = installationId
          vm.codex = {
            ...(vm.codex && typeof vm.codex === 'object' ? vm.codex : {}),
            installation_id: installationId,
          }
        }
        if (!vm.timezone && codexIdentity?.profile?.device?.timezone) {
          vm.timezone = codexIdentity.profile.device.timezone
        }
        if (codexIdentity?.profile?.device?.locale) {
          vm.locale = codexIdentity.profile.device.locale
        }
        atomicWriteJson(file, vm, { mode: 0o600 })
      } catch (err) {
        try {
          fs.rmSync(computerDir, { recursive: true, force: true })
        } catch {}
        try {
          if (fs.existsSync(file)) fs.unlinkSync(file)
        } catch {}
        return {
          ok: false,
          status: 400,
          error: {
            code: err?.code || 'computer_create_failed',
            message: String(err?.message || err),
          },
        }
      }
    } else {
      try {
        writeGuestMachineIdFile(projectRoot, id, vm.fingerprint?.guest_machine_id)
      } catch {}
      try {
        seedFreshCliHome(projectRoot, vm)
      } catch {}
    }
  }

  const attached = await attachProxy(projectRoot, id, spec, proxyPool, vm.owner_user_id || null)
  if (!attached.ok) return { ok: false, status: 400, error: attached.error }
  let saved = getVm(projectRoot, id) || vm
  let syncedTimezone = null
  let syncedTimezoneSource = null
  if (isHostCodexSlot(saved) && saved.proxy) {
    const computerDir = path.join(projectRoot, 'data', 'computers', id)
    const existingProfile = readComputerProfile(computerDir)
    if (existingProfile) {
      const { proxyGeo, ip: boundIp } = resolveProxyGeoAndIp(proxyPool, saved.proxy?.id, saved.proxy)
      try {
        const synced = syncUnifiedIdentityNetwork({
          computerDir,
          existingProfile,
          requestIp: boundIp,
          proxyGeo,
        })
        if (!spec.vm.timezone && synced?.profile?.egress?.geo?.timezone) {
          syncedTimezone = synced.profile.egress.geo.timezone
          syncedTimezoneSource = proxyGeo ? 'proxy_geo' : saved.timezone_source
          saved.timezone = syncedTimezone
          saved.timezone_source = syncedTimezoneSource
          saved.updated_at = new Date().toISOString()
          atomicWriteJson(file, saved, { mode: 0o600 })
        }
      } catch (err) {
        return {
          ok: false,
          status: 500,
          error: {
            code: err?.code || 'identity_network_sync_failed',
            message: String(err?.message || err),
          },
        }
      }
    }
  }
  const written = await writeCredential(projectRoot, id, saved, spec, { routingConfig, codexKernelOps })
  if (!written.ok) return { ok: false, status: written.status || 400, error: written.error }
  saved = finishControl(projectRoot, id, spec, status, { telemetryDefaultEnabled })
  if (written.account) mirrorCodex(saved, written.account)
  if (syncedTimezone && !spec.vm.timezone) {
    saved.timezone = syncedTimezone
    saved.timezone_source = syncedTimezoneSource
  }
  const prevPendingAutoStop = !create && saved?.auto_stop?.state === 'pending' ? { ...saved.auto_stop } : null
  if (spec.credential && saved.auto_stop) {
    delete saved.auto_stop
  }
  // Flag already follows the bound exit from attachProxy.
  saved.updated_at = new Date().toISOString()
  atomicWriteJson(file, saved, { mode: 0o600 })
  if (prevPendingAutoStop && saved.auto_stop?.state !== 'pending') {
    try {
      const provider = spec.codex ? 'openai' : 'anthropic'
      const email = spec.codex
        ? saved.codex?.email || written.account?.email || null
        : saved.claude?.email || spec.credential?.oauth?.email || null
      lifecycleTracker?.recordEvent?.({
        slotId: id,
        provider,
        slotCode: saved.slot_code || null,
        email,
        ownerUserId: saved.owner_user_id || null,
        eventType: 'auto_close_cancelled',
        reason: 'vm_package_import',
        detail: prevPendingAutoStop.reason || null,
        actor: actor || 'operator',
        meta: {
          death_reason: prevPendingAutoStop.reason || null,
          detected_at: prevPendingAutoStop.detected_at || null,
          previous_due_at: prevPendingAutoStop.due_at || null,
        },
        idempotencyKey: `auto_close_cancelled:${id}:${prevPendingAutoStop.detected_at || saved.updated_at}:vm_package_import`,
      })
    } catch {}
  }
  try {
    const provider = spec.codex ? 'openai' : 'anthropic'
    const email = spec.codex
      ? saved.codex?.email || written.account?.email || null
      : saved.claude?.email || spec.credential?.oauth?.email || null
    const ensuredSlot = slotRegistry?.ensureSlot?.({
      rawId: id,
      provider,
      email,
      displayName: create && !hasExplicitPackageName ? null : saved.name || null,
    })
    if (ensuredSlot?.slot_code) {
      const nextName = resolveMigratedVmName(
        create && !hasExplicitPackageName ? '' : saved.name,
        id,
        ensuredSlot.slot_code,
      )
      if (
        saved.slot_code !== ensuredSlot.slot_code ||
        saved.slot_seq !== ensuredSlot.slot_seq ||
        saved.name !== nextName
      ) {
        saved.slot_code = ensuredSlot.slot_code
        saved.slot_seq = ensuredSlot.slot_seq
        saved.name = nextName
        saved.updated_at = new Date().toISOString()
        atomicWriteJson(file, saved, { mode: 0o600 })
        slotRegistry?.syncSlotMetadata?.({ rawId: id, provider, displayName: nextName })
      }
    }
    if (lifecycleTracker && spec.credential) {
      if (spec.codex && written.account) {
        const credKey =
          deriveCredentialKey({
            provider: 'openai',
            chatgptAccountId: written.account.chatgpt_account_id || saved.codex?.chatgpt_account_id || null,
            email,
            secretMaterial: written.account.refresh_token || written.account.access_token || null,
            authMethod: 'oauth',
          }) || `openai:slot:${id}`
        lifecycleTracker.onCredentialLoaded({
          slotId: id,
          provider: 'openai',
          credentialKey: credKey,
          authMethod: 'oauth',
          externalAccountId: written.account.chatgpt_account_id || saved.codex?.chatgpt_account_id || null,
          email,
          ownerUserId: saved.owner_user_id || null,
          loadSource: loadSource || 'vm_package',
          actor: actor || 'operator',
          state: 'normal',
          isHealthy: saved.schedulable !== false,
          slotCode: ensuredSlot?.slot_code || null,
        })
      } else if (!spec.codex && spec.credential.oauth) {
        const oauth = spec.credential.oauth
        const authMethod = oauth.mode || saved.claude?.mode || 'oauth'
        const credKey =
          deriveCredentialKey({
            provider: 'anthropic',
            accountUuid: saved.claude?.account_uuid || oauth.account_uuid || null,
            email,
            secretMaterial: oauth.api_key || oauth.refresh_token || oauth.access_token || null,
            authMethod,
          }) || `anthropic:slot:${id}`
        lifecycleTracker.onCredentialLoaded({
          slotId: id,
          provider: 'anthropic',
          credentialKey: credKey,
          authMethod,
          externalAccountId: saved.claude?.account_uuid || oauth.account_uuid || null,
          email,
          ownerUserId: saved.owner_user_id || null,
          loadSource: loadSource || 'vm_package',
          actor: actor || 'operator',
          state: 'ok',
          isHealthy: saved.schedulable !== false,
          slotCode: ensuredSlot?.slot_code || null,
        })
      }
    }
  } catch {}
  return { ok: true, status: create ? 201 : 200, vm: saved, renamed_from: renamedFrom }
}

function slotLabel(id) {
  const n = parseVmIndex(id)
  return n ? padVm(n) : String(id || '')
}

function nextFreePackageVmId(projectRoot, extra = []) {
  const existing = listVms(projectRoot)
  let n = nextNumericIndex([...(existing || []), ...(extra || [])])
  for (;;) {
    const id = `vm-${padVm(n)}`
    if (isValidVmId(id) && !fs.existsSync(path.join(projectRoot, 'vms', `${id}.json`))) return id
    n += 1
  }
}
