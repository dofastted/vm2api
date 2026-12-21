/**
 * Simplified Panel API — UI-friendly shapes for shadcn console.
 *
 * Envelope:
 *   { ok: true, data: T, meta?: object }
 *   { ok: false, error: { type, code, message, ... } }
 */

import { codexWindowOverride } from '../pool/openai-quota-policy.mjs'
import { isBlockableClientId } from '../identity/blocked-clients.mjs'
import { hostMemoryPressureOf, LOCAL_HOST_KEY } from '../cluster/host-memory-pressure.mjs'
import { localDisks, readLocalHostStats } from '../cluster/local-status.mjs'
import { THINKING_DISPLAY_MODES } from '../protocol/thinking.mjs'
import { normalizeRedaction } from '../redaction/policy.mjs'
import { redactionStatus } from '../redaction/runtime.mjs'
import { normalizeGeminiRouting } from '../gemini/routing-config.mjs'
import { getGeminiWafCatalog } from '../gemini/waf-prompt-sanitizer.mjs'
import { getAnthropicBrandCatalog, normalizeAnthropicRouting } from '../protocol/anthropic-brand-sanitizer.mjs'
import { normalizeCredentialHealthPolicy } from '../scheduler/scheduler-runtime.mjs'
import {
  CRAGGEMINI_PERSONA_PRESETS,
  CRAGGEMINI_SYSTEM_PROMPT_MAX,
  normalizeCragGeminiCustomAgentProfile,
  normalizeCragGeminiSystemPlacement,
  normalizeCragGeminiSystemPromptTag,
  validateCragGeminiInboundSystemConfig,
} from '../gemini/system-prompt.mjs'
import { readSlotProcessStatus } from '../vm/slot-process-status.mjs'
import { openaiUsageAccountId } from '../vm/codex-slot.mjs'
import os from 'node:os'
import { getDb, getPgPool, isDbOpen } from '../db/database.mjs'
import { getCacheRuntime } from '../cache/index.mjs'
import { usagePoolEnabled, usageRead } from '../db/sqlite-pool.mjs'
import path from 'node:path'
import {
  listVms,
  getVm,
  summarizeVm,
  getActiveVmId,
  vmHasClaudeCredential,
  persistAccountTier,
  persistVmSubscription,
  persistVmSubscriptionProfile,
  isCodexVm,
  migrateVmSchedule,
  markUnschedulable,
} from '../vm/vm-registry.mjs'
import {
  classifyCredentialRefresh,
  clearRecoverableVmCooldown,
  hasRefreshPresence,
  markVmRefreshError,
  readWorkerCredentialFile,
  refreshErrorCodeOf,
} from '../oauth/oauth-credentials.mjs'
import { ensureWorkerCredential } from '../transport/go-worker-client.mjs'
import {
  resolveInferenceEngine,
  resolveCragKernelVersion,
  resolveKernelDataplane,
  normalizeModeBBuilderProfile,
  normalizeModeBMaxBuilders,
  normalizeSessionSlots,
  normalizeSessionIdleTtlSeconds,
  resolveSessionSlots,
  resolveSlotPersonaPreset,
} from '../vm/slot-engine.mjs'
import { resolveCragPrintPersona } from '../protocol/crag-print-prompt.mjs'
import { probeAccount } from '../oauth/usage-probe.mjs'
import { queryOpenaiQuota, resetOpenaiQuota } from '../oauth/openai-quota.mjs'
import { queryClaudeResetCredits, redeemClaudeResetCredit } from '../oauth/claude-reset-credits.mjs'
import { canOfficialUsage, credentialModeOfVm, isSetupTokenMode } from '../oauth/credential-mode.mjs'
import { attachUsageFetchMeta, getUsageCache, getUsageFetchMeta } from '../oauth/usage-cache.mjs'
import { makeError, ErrorType, ErrorCode } from '../core/errors.mjs'
import { filterVmsForPanel, normalizeOwnerId } from './resource-owner.mjs'
import { attachSupplierFields } from '../afo/supplier-tags.mjs'
import { nodePlatform } from '../cluster/placement.mjs'
import { computeWeeklySplit, publicWeeklySplit, weeklySplitConfig } from '../pool/weekly-split.mjs'
import { proxyBlockedReason } from '../vm/proxy-policy.mjs'
import { pickScheduleFields, projectTwoStateStatus } from '../pool/schedule-state.mjs'
import { warmupSummary } from '../pool/account-warmup.mjs'
import { socksProxyFamily, normalizeSocksHost } from '../vm/socks-address.mjs'
import {
  accountTierKey,
  isNearLimit,
  normalizeTiers,
  resolveTierPolicy,
  syncTierConcurrencyIfInherited,
} from '../pool/quota-tiers.mjs'
import { isOrganizationDisabledUsageResult } from '../pool/upstream-error-policy.mjs'
import { mergeBatchGroupConfig } from '../pool/batch-group.mjs'
import { applyVmQuotaConfig, applyVmQuotaPolicy, vmQuotaOverrideOf, vmQuotaView } from '../pool/vm-quota-override.mjs'
import {
  isAnthropicSessionVm,
  normalizeDailySessionGate,
  resolveDayWindow,
  resolveEffectiveDailySessionPolicy,
  resolveInheritedDailySessionLimit,
} from '../pool/daily-session-gate.mjs'
import { GATE_OPEN, gatePolicyFields, gateZone, quotaGateOf } from '../pool/quota-gate.mjs'
import { guardUsageTier, inferClaudeTier } from '../pool/claude-tier.mjs'
import { fableRequiresMaxEnabled, slotDeniesFableForPlan } from '../pool/slot-model-gate.mjs'
import { listQuotaFromHeaders, isOfficialWindowLimited } from '../pool/quota-window.mjs'
import { lastClosedWindow } from '../pool/window-history.mjs'
import { hardBlockOf } from '../pool/rate-limit-service.mjs'
import { kernelFaults } from '../transport/rust-kernel-client.mjs'
import { formatNodeKey } from '../scheduler/scheduler-runtime.mjs'
import { deriveLiveLifecycleHealth } from '../stats/credential-lifecycle-tracker.mjs'
import { accountIdOf, familyLimitsOf, normalizePoolRouting } from '../pool/pool-scheduler.mjs'
import { codexMaxSessions, codexScheduleLevel } from '../pool/codex-slot-pool.mjs'
import { resolveCredentialScheduleLevel, resolveVmWeeklyResetAt } from '../pool/credential-weight.mjs'
import { activeHoursZoneOf, evaluateActiveHours } from '../pool/active-hours.mjs'
import {
  evaluateAccount,
  credStatusFromAvailability,
  isLeftoverQuotaScheduleOff,
  isQuotaWindowReason,
  resolveScheduleState,
} from '../pool/availability.mjs'
import { isLeftoverGrantRevokeRuntime, viewRuntimeWithoutLeftoverRevoke } from '../pool/schedule-eligibility.mjs'
import {
  isOfficialUsageRateLimited,
  PASSIVE_HEADER_SOURCE,
  probeFableEntitlement,
  probeFromPassiveHeaders,
  shouldHopOfficialUsage,
  shouldProbeFable,
  usageErrorText,
} from '../oauth/crs-usage-probe.mjs'
import { proxyHasVm } from '../vm/proxy-pool.mjs'
import { isLocalEgressId, isLocalEgressProxy } from '../vm/egress.mjs'
import { canRevealClusterNodes, localProxyNodeFields, nodeNameOf } from '../vm/local-proxy-nodes.mjs'
import { collectLivePanelCredentials } from './panel-live-credentials.mjs'
import { officialCcHome, readOfficialCcStatus, normalizeOfficialCcConfig } from '../oauth/official-cc-bootstrap.mjs'
import { normalizeHealthProbeConfig } from './health-probe.mjs'
import { normalizeUsageProbeConfig } from '../oauth/usage-probe-monitor.mjs'
import { normalizeQuotaCooldownRevalidationConfig } from '../scheduler/quota-cooldown-revalidation.mjs'
import { normalizeWarmupConfig } from '../pool/account-warmup.mjs'
import { publicCaptchaSolverConfig } from '../oauth/profile-policy.mjs'
import { publicNotifyConfig, summarizePoolAvailability } from './notify.mjs'
import { cacheHitStats } from './cache-metrics.mjs'
import { estimateWindow, projectWindowRemaining, usedRatioOf } from './window-estimate.mjs'
import { shanghaiDayStartIso } from './pricing.mjs'
import {
  AGENT_STANDING_MAX,
  PRESET_FLAG_FIELDS,
  OVERLAY_PRESETS,
  PERSONA_PRESETS,
  ZERO_BILLING_FORMATS,
  canonicalPersonaCompat,
  normalizeZeroBillingFormat,
  parsePersonaHides,
  sanitizeZeroBillingKey,
  sanitizeZeroBillingValue,
  validatePersonaTemplate,
} from '../identity/persona-template.mjs'
import { PERSONA_STANDING_MAX } from '../identity/crs-persona.mjs'
import { MESSAGES_BREAKPOINT_MODES } from '../protocol/cache-ttl.mjs'
import {
  TOOL_RESULT_PRUNE_CACHE_MIB_OPTIONS,
  normalizeToolResultPruneCacheMib,
} from '../protocol/tool-result-prune-cache.mjs'
import { codexUserAgentOverride, normalizeCodexRouting, normalizeInferenceWebsocket } from '../protocol/codex-route.mjs'
import { effectiveOpenAIPolicy, normalizeOpenAIQuotaPolicy } from '../pool/openai-quota-policy.mjs'
import { getCodexKernelInFlight } from '../transport/codex-kernel-client.mjs'
import { normalizeVmConfig, memoryMiB } from '../vm/machine-spec.mjs'
import { desktopUnsupported } from '../vm/slot-desktop.mjs'
import { runtimeKind } from '../vm/runtime-kind.mjs'
import { readComputerProfile, sanitizeComputerProfileForApi } from '../identity/unified-identity.mjs'
import {
  telemetryAuditRetentionDays,
  telemetryDefaultEnabled,
  telemetryDisableNonessentialTraffic,
  telemetryUploadInterval,
} from '../vm/native-telemetry.mjs'
import { normalizeDeadSlotReapConfig } from '../vm/dead-slot-reaper.mjs'

export function ok(data, meta) {
  const out = { ok: true, data }
  if (meta) out.meta = meta
  return out
}

/** Start/create `allocated_proxy` must never carry SOCKS credentials. */
export function publicAllocatedProxy(proxyPool, bound, { nodeId = null, role = 'admin', nodes = [] } = {}) {
  if (!bound) return null
  const raw = bound.id && proxyPool?.state?.proxies?.find((p) => p.id === bound.id)
  let view =
    raw && typeof proxyPool.publicProxy === 'function'
      ? proxyPool.publicProxy(raw)
      : {
          id: bound.id || null,
          host: bound.host || null,
          port: bound.port ?? null,
          has_auth: !!(bound.username || bound.password || bound.has_auth),
          status: bound.status ?? null,
          enabled: bound.enabled ?? null,
          scheme: bound.scheme || (bound.kind === 'local' ? 'local' : 'socks5'),
          kind: bound.kind || bound.scheme || 'socks5',
        }
  if (!isLocalEgressProxy(view) && !isLocalEgressProxy(bound)) return view
  const reveal = canRevealClusterNodes(role)
  const fields = localProxyNodeFields({ node_id: nodeId }, { role, nodes })
  view = { ...view, ...fields }
  if (!reveal) {
    delete view.node_name
    delete view.bound_nodes
    delete view.bound_vm_ids
    delete view.bound_vm_id
    delete view.node_id
  }
  return view
}

/** Drop host paths, container ids, IPs, and PIDs from slot boot/halt payloads. */
export function publicSlotBoot(boot) {
  if (!boot || typeof boot !== 'object') return boot
  const rust = boot.rust
  const out = {
    ok: boot.ok,
    action: boot.action,
    engine: boot.engine,
    rust_ok: boot.rust_ok,
  }
  if (boot.code) out.code = boot.code
  if (boot.error) out.error = boot.error
  if (boot.skipped != null) out.skipped = boot.skipped
  if (boot.reason) out.reason = boot.reason
  if (rust && typeof rust === 'object') {
    out.rust = {
      ok: rust.ok,
      skipped: rust.skipped,
      reason: rust.reason,
      engine: rust.engine,
      code: rust.code,
      error: rust.error,
    }
  }
  return out
}

export function publicRuntimeView(runtime) {
  if (runtime == null || typeof runtime === 'string') return runtime
  if (typeof runtime !== 'object') return runtime
  return {
    type: runtime.type || null,
    worker: runtime.worker || null,
    egress: runtime.egress || null,
  }
}

/** Start/create responses expose slot state, never account, proxy, fingerprint, or host runtime details. */
export function publicVmBootView(vm) {
  if (!vm || typeof vm !== 'object') return vm
  return {
    id: vm.id,
    name: vm.name,
    status: vm.status || 'unknown',
    platform: vm.platform || null,
    family: vm.family || null,
    inference_engine: vm.inference_engine || null,
    persona_preset: vm.persona_preset || null,
    prompt_mask_override: vm.prompt_mask_override || null,
    schedulable: vm.schedulable !== false,
    schedule_disabled_reason: vm.schedule_disabled_reason || null,
    runtime_type: vm.runtime_type || runtimeKind(vm),
    machine: vm.machine || null,
  }
}

function presentText(value) {
  if (value == null) return null
  const s = String(value).trim()
  return s ? s : null
}

function presentList(value) {
  if (Array.isArray(value)) {
    const parts = value.map((item) => presentText(item)).filter(Boolean)
    return parts.length ? parts.join(', ') : null
  }
  return presentText(value)
}

function presentInt(value) {
  const n = Number(value)
  if (!Number.isFinite(n) || n < 0) return null
  return Math.round(n)
}

function presentBytes(value) {
  const n = Number(value)
  if (!Number.isFinite(n) || n < 0) return null
  return Math.round(n)
}

function publicDmi(hardware, smbios) {
  const nested = hardware?.dmi && typeof hardware.dmi === 'object' ? hardware.dmi : {}
  const machine = smbios && typeof smbios === 'object' ? smbios : {}
  const pick = (key, flat) => presentText(nested[key]) || presentText(hardware?.[flat]) || presentText(machine[key])
  const out = {
    manufacturer: pick('manufacturer', 'dmi_manufacturer'),
    product: pick('product', 'dmi_product'),
    version: pick('version', 'dmi_version'),
    family: pick('family', 'dmi_family'),
    serial: pick('serial', 'dmi_serial'),
    uuid: pick('uuid', 'dmi_uuid'),
  }
  return Object.values(out).some(Boolean) ? out : null
}

function readSanitizedCodexComputerProfile(projectRoot, vm) {
  if (!projectRoot || !vm?.id || !isCodexVm(vm)) return null
  try {
    const profile = readComputerProfile(path.join(projectRoot, 'data', 'computers', vm.id))
    return sanitizeComputerProfileForApi(profile)
  } catch {
    return null
  }
}

/** Sanitized guest facts for panel VM projections. Never copies tokens, IDs, or host paths. */
export function publicPhysicalFeatures(vm) {
  const empty = {
    observed_at: null,
    runtime_type: null,
    hostname: null,
    os_id: null,
    os_pretty: null,
    kernel_release: null,
    arch: null,
    machine_id_present: false,
    timezone: null,
    locale: null,
    cpu_model: null,
    cpu_cores: null,
    memory_bytes: null,
    root_disk: null,
    mac: null,
    dmi: null,
    shell: null,
    package_managers: null,
    runtimes: null,
  }
  if (!vm || typeof vm !== 'object') return empty
  const fp = vm.fingerprint && typeof vm.fingerprint === 'object' ? vm.fingerprint : {}
  const mp = vm.machine_profile && typeof vm.machine_profile === 'object' ? vm.machine_profile : {}
  const mpHw = mp.hardware && typeof mp.hardware === 'object' ? mp.hardware : {}
  const hw = fp.hardware && typeof fp.hardware === 'object' ? fp.hardware : mpHw
  const machine = vm.machine && typeof vm.machine === 'object' ? vm.machine : {}
  const runtime = vm.runtime && typeof vm.runtime === 'object' ? vm.runtime : {}
  const specMiB = machine.memory ? memoryMiB(machine.memory) : 0
  return {
    observed_at:
      presentText(hw.observed_at) ||
      presentText(mpHw.observed_at) ||
      presentText(fp.collected_at) ||
      presentText(runtime.identity_collected_at),
    runtime_type: vm.runtime_type || runtimeKind(vm) || null,
    hostname:
      presentText(fp.display_hostname) ||
      presentText(fp.hostname) ||
      presentText(mp.display_hostname) ||
      presentText(mp.hostname),
    os_id: presentText(fp.os_id) || presentText(mp.os_id),
    os_pretty: presentText(fp.os_pretty) || presentText(mp.os_pretty),
    kernel_release:
      presentText(fp.guest_kernel_release) || presentText(fp.kernel_release) || presentText(mp.kernel_release),
    arch:
      presentText(fp.stainless_arch) || presentText(fp.arch) || presentText(mp.stainless_arch) || presentText(mp.arch),
    machine_id_present: !!(
      presentText(fp.guest_machine_id) ||
      presentText(fp.machine_id) ||
      presentText(hw.machine_id) ||
      presentText(mp.device_id) ||
      presentText(mp.machine_id)
    ),
    timezone: presentText(fp.timezone) || presentText(mp.timezone) || presentText(vm.timezone),
    locale: presentText(fp.locale) || presentText(mp.locale) || presentText(vm.locale),
    cpu_model: presentText(hw.cpu_model) || presentText(mpHw.cpu_model) || presentText(machine.cpu_model),
    cpu_cores: presentInt(hw.cpu_cores) ?? presentInt(mpHw.cpu_cores) ?? presentInt(machine.vcpus),
    memory_bytes:
      presentBytes(hw.memory_bytes) ?? presentBytes(mpHw.memory_bytes) ?? (specMiB > 0 ? specMiB * 1024 * 1024 : null),
    root_disk: presentText(hw.root_disk) || presentText(mpHw.root_disk) || presentText(machine.disk_serial),
    mac: presentText(hw.mac) || presentText(mpHw.mac) || presentText(machine.mac),
    dmi: publicDmi(hw, mpHw.dmi || machine.smbios),
    shell: presentList(hw.shell) || presentList(fp.shell) || presentList(mp.shell),
    package_managers:
      presentList(hw.package_managers) || presentList(fp.package_managers) || presentList(mp.package_managers),
    runtimes: presentList(hw.runtimes) || presentList(fp.runtimes) || presentList(mp.runtimes),
    ...(mp.os_family
      ? {
          os_family: presentText(mp.os_family),
          stainless_os: presentText(mp.stainless_os),
          os_version: presentText(mp.os_version),
          machine_home: presentText(mp.machine_home),
        }
      : {}),
  }
}

/** Clear runtime cooldown, leftover /usage 429 flag, and sticky pins for a slot. */
export function clearVmCooldown({
  cfg,
  accountQuota,
  poolScheduler = null,
  schedulerRuntime = null,
  id,
  clearBan = false,
  skipRuntimeUnrest = false,
} = {}) {
  const vm = getVm(cfg?.paths?.project, id)
  if (!vm) {
    return fail(
      makeError({
        type: ErrorType.NOT_FOUND,
        code: ErrorCode.VM_NOT_FOUND,
        message: `VM '${id}' not found`,
        status: 404,
      }),
    )
  }
  const acc = findAccount(accountQuota, vm)
  const keys = [...new Set([vm.account_uuid, vm.claude?.account_uuid, acc?.account_id, vm.id].filter(Boolean))]
  const repo = accountQuota?.runtimeRepo
  let runtimeCleared = 0
  let usageFlagCleared = 0
  let headersRefreshed = 0
  for (const key of keys) {
    try {
      if (repo?.clearAccountCooldown?.(key, { vmId: vm.id })) runtimeCleared += 1
    } catch {}
    try {
      const row = accountQuota?.repo?.get?.(key)
      if (!row?.unified) continue
      let changed = false
      if (row.unified.usage_rate_limited_until || row.unified.last_probe?.rate_limited) {
        delete row.unified.usage_rate_limited_until
        if (row.unified.last_probe?.rate_limited) {
          row.unified.last_probe = { ...row.unified.last_probe, rate_limited: false }
        }
        changed = true
        usageFlagCleared += 1
      }
      if (releaseStaleHeaderBlock(row.unified)) {
        changed = true
        headersRefreshed += 1
      }
      if (changed) accountQuota.repo.save(row)
    } catch {}
  }
  try {
    const rt = schedulerRuntime || poolScheduler?.schedulerRuntime
    const accountId = acc?.account_id || vm.claude?.account_uuid || vm.account_uuid || vm.id
    if (typeof poolScheduler?.releaseAccountSessions === 'function') {
      poolScheduler.releaseAccountSessions({ accountId, vmId: vm.id })
    } else if (typeof rt?.deleteSticky === 'function') {
      void rt.deleteSticky({ node_key: formatNodeKey('claude_vm', vm.id) }).catch(() => {})
    }
  } catch {}
  const vmPath = path.join(cfg.paths.project, 'vms', `${vm.id}.json`)
  try {
    clearRecoverableVmCooldown(vmPath)
  } catch {}
  const live = getVm(cfg.paths.project, vm.id) || vm
  try {
    poolScheduler?.syncQuotaSchedule?.(live, acc)
  } catch {}
  if (!skipRuntimeUnrest) {
    try {
      const rt = schedulerRuntime || poolScheduler?.schedulerRuntime
      if (typeof rt?.unrestNode === 'function') {
        const nodeKey = formatNodeKey(isCodexVm(vm) ? 'codex_vm' : 'claude_vm', vm.id)
        void rt.unrestNode(nodeKey, clearBan ? { clearBan: true } : {}).catch(() => {})
      } else if (isCodexVm(vm)) {
        poolScheduler?.unrestCodexNode?.(vm.id)
      } else {
        poolScheduler?.unrestVmNode?.(vm.id)
      }
    } catch {}
  }
  try {
    poolScheduler?.notifyCapacity?.(acc?.account_id || vm.claude?.account_uuid || vm.id)
  } catch {}
  const refreshed = getVm(cfg.paths.project, vm.id) || live
  return ok({
    id: vm.id,
    cleared: true,
    refreshed: true,
    cooldown_until: null,
    cooldown_reason: null,
    temp_unschedulable_until: refreshed.temp_unschedulable_until || refreshed.claude?.temp_unschedulable_until || null,
    temp_unschedulable_reason:
      refreshed.temp_unschedulable_reason || refreshed.claude?.temp_unschedulable_reason || null,
    runtime_cleared: runtimeCleared,
    usage_flag_cleared: usageFlagCleared,
    headers_refreshed: headersRefreshed,
  })
}

/** Derive Claude circuit state strictly from Rust nodePenalties (UnitCircuit is retired). */
function circuitViewFor(vm, projectRoot, { nodePenalty = null, now = Date.now() } = {}) {
  try {
    const full = (projectRoot && vm?.id && getVm(projectRoot, vm.id)) || vm
    const accountId = accountIdOf(full, projectRoot || null)
    if (!accountId) return null
    const until = Number(nodePenalty?.until) || 0
    if (until > now) {
      return {
        account_id: accountId,
        state: 'open',
        failures: Math.max(1, Number(nodePenalty.ladder_step) || 1),
        threshold: 1,
        open_until: until,
        open_ms: Math.max(0, until - now),
        reason: nodePenalty.reason || 'node_cooldown',
        source: 'rust_scheduler',
      }
    }
    return {
      account_id: accountId,
      state: 'closed',
      failures: 0,
      threshold: 0,
      open_until: null,
      open_ms: 0,
      source: 'rust_scheduler',
    }
  } catch {
    return null
  }
}

/** POST /vms/:id/circuit/reset — operator clears a Claude node penalty in Rust scheduler. */
export function resetVmCircuit({ cfg, poolScheduler = null, schedulerRuntime = null, id } = {}) {
  const vm = getVm(cfg?.paths?.project, id)
  if (!vm) {
    return fail(
      makeError({
        type: ErrorType.NOT_FOUND,
        code: ErrorCode.VM_NOT_FOUND,
        message: `VM '${id}' not found`,
        status: 404,
      }),
    )
  }
  const accountId = accountIdOf(vm, cfg.paths.project)
  const codex = isCodexVm(vm)
  let unrested = false
  if (codex && typeof poolScheduler?.unrestCodexNode === 'function') {
    unrested = Boolean(poolScheduler.unrestCodexNode(vm.id))
  } else if (!codex && typeof poolScheduler?.unrestVmNode === 'function') {
    unrested = Boolean(poolScheduler.unrestVmNode(vm.id))
  } else {
    const rt = schedulerRuntime || poolScheduler?.schedulerRuntime
    if (rt && typeof rt.unrestNode === 'function') {
      void rt.unrestNode(formatNodeKey(codex ? 'codex_vm' : 'claude_vm', vm.id)).catch(() => {})
      unrested = true
    }
  }
  try {
    poolScheduler?.notifyCapacity?.(accountId)
  } catch {}
  return ok({ id: vm.id, unrested, circuit: circuitViewFor(vm, cfg.paths.project, { nodePenalty: null }) })
}

/** A stored 100% / rejected window would re-park the slot on the next schedule. */
function releaseStaleHeaderBlock(unified) {
  const headers = unified?.headers
  if (!headers || typeof headers !== 'object') return false
  let changed = false
  for (const key of ['5h', '7d']) {
    const window = headers[key]
    if (!window || typeof window !== 'object') continue
    const status = String(window.status || '').toLowerCase()
    const util = Number(window.utilization)
    const blocked = status === 'rejected' || status === 'rate_limited' || (Number.isFinite(util) && util >= 1)
    if (!blocked) continue
    headers[key] = {
      utilization: 0,
      status: 'allowed',
      reset: window.reset ?? null,
      stale: true,
      stale_reason: 'operator_clear',
    }
    changed = true
  }
  return changed
}

/**
 * Persona / overlay template validation for PUT /api/panel/routing.
 * Returns a list of human-readable problems; empty means the patch is accepted.
 * Bad templates must 400 rather than silently degrade at request time.
 */
export function validatePersonaRoutingPatch(body = {}) {
  const compat = canonicalPersonaCompat(body?.compatibility)
  if (!compat || typeof compat !== 'object') return []
  const problems = []
  if (compat.persona_preset != null && String(compat.persona_preset).trim() !== '') {
    const raw = String(compat.persona_preset).trim()
    if (!PERSONA_PRESETS.includes(raw)) {
      problems.push(`persona_preset 必须是 ${PERSONA_PRESETS.join(' / ')}，收到 ${raw}`)
    }
  }
  if (compat.crag_persona_preset != null && String(compat.crag_persona_preset).trim() !== '') {
    const raw = String(compat.crag_persona_preset).trim()
    if (!PERSONA_PRESETS.includes(raw)) {
      problems.push(`crag_persona_preset 必须是 ${PERSONA_PRESETS.join(' / ')}，收到 ${raw}`)
    }
  }
  if (compat.craggemini_persona_preset != null && String(compat.craggemini_persona_preset).trim() !== '') {
    const raw = String(compat.craggemini_persona_preset).trim()
    if (!CRAGGEMINI_PERSONA_PRESETS.includes(raw)) {
      problems.push(`craggemini_persona_preset 必须是 ${CRAGGEMINI_PERSONA_PRESETS.join(' / ')}，收到 ${raw}`)
    }
  }
  if (compat.craggemini_system_prompt != null) {
    if (typeof compat.craggemini_system_prompt !== 'string') {
      problems.push('craggemini_system_prompt 必须是字符串')
    } else if (compat.craggemini_system_prompt.length > CRAGGEMINI_SYSTEM_PROMPT_MAX) {
      problems.push(`craggemini_system_prompt 超过 ${CRAGGEMINI_SYSTEM_PROMPT_MAX} 字符`)
    }
  }
  if (compat.craggemini_prompt_normalization != null && String(compat.craggemini_prompt_normalization).trim() !== '') {
    const raw = String(compat.craggemini_prompt_normalization).trim()
    if (raw !== 'auto' && raw !== 'strict' && raw !== 'off') {
      problems.push(`craggemini_prompt_normalization 必须是 auto / strict / off，收到 ${raw}`)
    }
  }
  problems.push(...validateCragGeminiInboundSystemConfig(compat))
  if (compat.overlay_preset != null && String(compat.overlay_preset).trim() !== '') {
    const raw = String(compat.overlay_preset).trim()
    if (!OVERLAY_PRESETS.includes(raw)) {
      problems.push(`overlay_preset 必须是 ${OVERLAY_PRESETS.join(' / ')}，收到 ${raw}`)
    }
  }
  if (compat.persona_hides != null && compat.persona_hides !== '') {
    if (typeof compat.persona_hides !== 'boolean' && parsePersonaHides(compat.persona_hides) == null) {
      problems.push('persona_hides 必须是布尔')
    }
  }
  if (compat.persona_standing != null && String(compat.persona_standing).length > PERSONA_STANDING_MAX) {
    problems.push(`persona_standing 超过 ${PERSONA_STANDING_MAX} 字符`)
  }
  if (compat.agent_standing != null) {
    if (typeof compat.agent_standing !== 'string') {
      problems.push('agent_standing 必须是字符串')
    } else if (compat.agent_standing.length > AGENT_STANDING_MAX) {
      problems.push(`agent_standing 超过 ${AGENT_STANDING_MAX} 字符`)
    }
  }
  for (const field of PRESET_FLAG_FIELDS) {
    const map = compat[field]
    if (map == null) continue
    if (typeof map !== 'object' || Array.isArray(map)) {
      problems.push(`${field} 必须是对象`)
      continue
    }
    for (const [key, on] of Object.entries(map)) {
      if (!PERSONA_PRESETS.includes(key)) {
        problems.push(`${field}.${key} 不是已知方案（${PERSONA_PRESETS.join(' / ')}）`)
      } else if (typeof on !== 'boolean') {
        problems.push(`${field}.${key} 必须是布尔`)
      }
    }
  }
  const blockMap = compat.persona_block_presets
  if (blockMap != null) {
    if (typeof blockMap !== 'object' || Array.isArray(blockMap)) {
      problems.push('persona_block_presets 必须是对象')
    } else {
      for (const [preset, selected] of Object.entries(blockMap)) {
        if (!PERSONA_PRESETS.includes(preset)) {
          problems.push(`persona_block_presets.${preset} 不是已知方案`)
          continue
        }
        if (!selected || typeof selected !== 'object' || Array.isArray(selected)) {
          problems.push(`persona_block_presets.${preset} 必须是对象`)
          continue
        }
        for (const [id, on] of Object.entries(selected)) {
          if (!id.trim() || id.length > 64) problems.push(`persona_block_presets.${preset}.${id} id 非法`)
          else if (typeof on !== 'boolean') problems.push(`persona_block_presets.${preset}.${id} 必须是布尔`)
        }
      }
    }
  }
  const extras = compat.model_env_extra
  if (extras != null) {
    if (typeof extras !== 'object' || Array.isArray(extras)) {
      problems.push('model_env_extra 必须是对象')
    } else if (Object.keys(extras).length > 64) {
      problems.push('model_env_extra 最多 64 个模型')
    } else {
      for (const [id, text] of Object.entries(extras)) {
        if (!/^[a-z0-9][a-z0-9._-]{0,127}$/i.test(id)) problems.push(`model_env_extra.${id} 模型 id 非法`)
        else if (typeof text !== 'string') problems.push(`model_env_extra.${id} 必须是字符串`)
        else if (text.length > 4000) problems.push(`model_env_extra.${id} 超过 4000 字符`)
      }
    }
  }
  if (compat.cache_ttl != null && !['5m', '1h'].includes(String(compat.cache_ttl).trim())) {
    problems.push(`cache_ttl 必须是 5m / 1h，收到 ${compat.cache_ttl}`)
  }
  if (
    compat.cc_entrypoint != null &&
    compat.cc_entrypoint !== '' &&
    !['sdk-cli', 'cli'].includes(String(compat.cc_entrypoint).trim())
  ) {
    problems.push(`cc_entrypoint 必须是 sdk-cli / cli，收到 ${compat.cc_entrypoint}`)
  }
  if (compat.claude_code_only != null && typeof compat.claude_code_only !== 'boolean') {
    problems.push('claude_code_only 必须是布尔')
  }
  if (compat.count_tokens != null && typeof compat.count_tokens !== 'boolean') {
    problems.push('count_tokens 必须是布尔')
  }
  if (compat.count_tokens_mode != null && typeof compat.count_tokens_mode !== 'string') {
    problems.push('count_tokens_mode 必须是字符串')
  }
  if (compat.blocked_clients != null) {
    const map = compat.blocked_clients
    if (typeof map !== 'object' || Array.isArray(map)) problems.push('blocked_clients 必须是对象')
    else {
      for (const [id, on] of Object.entries(map)) {
        // An unknown id is ignored rather than rejected, matching how
        // blockedClientsFromRouting reads the same map. Rejecting it would mean that
        // retiring or renaming an entry in BLOCKABLE_CLIENTS leaves a key in the
        // stored routing.json that makes *every* later protocol-settings save fail,
        // recoverable only by hand-editing that file.
        if (!isBlockableClientId(id)) continue
        if (typeof on !== 'boolean') problems.push(`blocked_clients.${id} 必须是布尔`)
      }
    }
  }
  if (compat.official_cc_passthrough != null && typeof compat.official_cc_passthrough !== 'boolean') {
    problems.push('official_cc_passthrough 必须是布尔')
  }
  if (compat.crag_strict_passthrough != null && typeof compat.crag_strict_passthrough !== 'boolean') {
    problems.push('crag_strict_passthrough 必须是布尔')
  }
  if (compat.preserve_pruned_tool_results != null && typeof compat.preserve_pruned_tool_results !== 'boolean') {
    problems.push('preserve_pruned_tool_results 必须是布尔')
  }
  if (
    Object.hasOwn(compat, 'preserve_thinking_signatures') &&
    typeof compat.preserve_thinking_signatures !== 'boolean'
  ) {
    problems.push('preserve_thinking_signatures 必须是布尔值')
  }
  if (
    Object.prototype.hasOwnProperty.call(compat, 'tool_result_prune_cache_mib') &&
    compat.tool_result_prune_cache_mib != null
  ) {
    const mib = compat.tool_result_prune_cache_mib
    if (typeof mib !== 'number' || !TOOL_RESULT_PRUNE_CACHE_MIB_OPTIONS.includes(mib)) {
      problems.push(
        `tool_result_prune_cache_mib 必须是 ${TOOL_RESULT_PRUNE_CACHE_MIB_OPTIONS.join(' / ')}，收到 ${mib}`,
      )
    }
  }
  if (
    compat.cli_node_preserve_zero_role_system != null &&
    typeof compat.cli_node_preserve_zero_role_system !== 'boolean'
  ) {
    problems.push('cli_node_preserve_zero_role_system 必须是布尔')
  }
  if (Object.prototype.hasOwnProperty.call(compat, 'cch_enabled') && typeof compat.cch_enabled !== 'boolean') {
    problems.push('cch_enabled 必须是布尔')
  }
  if (Object.prototype.hasOwnProperty.call(compat, 'auto_compact_window') && compat.auto_compact_window != null) {
    const windowTokens = Number(compat.auto_compact_window)
    if (!Number.isInteger(windowTokens) || windowTokens < 100_000 || windowTokens > 1_000_000) {
      problems.push('auto_compact_window 必须是 100000–1000000 的整数')
    }
  }
  if (
    compat.thinking_display != null &&
    compat.thinking_display !== '' &&
    !THINKING_DISPLAY_MODES.includes(String(compat.thinking_display).trim().toLowerCase())
  ) {
    problems.push(`thinking_display 必须是 ${THINKING_DISPLAY_MODES.join(' / ')}，收到 ${compat.thinking_display}`)
  }
  if (compat.cache_breakpoints != null) {
    const bp = compat.cache_breakpoints
    if (typeof bp !== 'object' || Array.isArray(bp)) {
      problems.push('cache_breakpoints 必须是对象')
    } else {
      for (const flag of ['enabled', 'preserve_client', 'system_tail', 'tools_tail']) {
        if (bp[flag] != null && typeof bp[flag] !== 'boolean') {
          problems.push(`cache_breakpoints.${flag} 必须是布尔`)
        }
      }
      if (bp.messages != null && !MESSAGES_BREAKPOINT_MODES.includes(String(bp.messages).trim())) {
        problems.push(`cache_breakpoints.messages 必须是 ${MESSAGES_BREAKPOINT_MODES.join(' / ')}，收到 ${bp.messages}`)
      }
    }
  }
  if (
    compat.zero_billing_key != null &&
    String(compat.zero_billing_key).trim() !== '' &&
    !sanitizeZeroBillingKey(String(compat.zero_billing_key))
  ) {
    problems.push('zero_billing_key 必须是 1-64 位字母/数字/下划线/连字符且不能覆盖官方计费保留字段')
  }
  if (
    compat.zero_billing_format != null &&
    String(compat.zero_billing_format).trim() !== '' &&
    !normalizeZeroBillingFormat(String(compat.zero_billing_format))
  ) {
    problems.push(`zero_billing_format 必须是 ${ZERO_BILLING_FORMATS.join(' / ')}，收到 ${compat.zero_billing_format}`)
  }
  if (compat.zero_billing_value != null && String(compat.zero_billing_value).trim() !== '') {
    if (typeof compat.zero_billing_value !== 'string') {
      problems.push('zero_billing_value 必须是字符串')
    } else if (!sanitizeZeroBillingValue(compat.zero_billing_value)) {
      problems.push('zero_billing_value 非法或超过 512 字符')
    }
  }
  for (const [field, overlay] of [
    ['persona_templates', false],
    ['overlay_templates', true],
  ]) {
    const templates = compat[field]
    if (templates == null) continue
    if (typeof templates !== 'object' || Array.isArray(templates)) {
      problems.push(`${field} 必须是对象`)
      continue
    }
    const presets = overlay ? OVERLAY_PRESETS : PERSONA_PRESETS
    for (const [key, blocks] of Object.entries(templates)) {
      if (!presets.includes(key)) {
        problems.push(`${field}.${key} 不是已知方案（${presets.join(' / ')}）`)
        continue
      }
      for (const problem of validatePersonaTemplate(blocks, { overlay })) {
        problems.push(`${field}.${key}：${problem}`)
      }
    }
  }
  return problems
}

export function fail(errorResult) {
  // errorResult from makeError: { status, body: { error } }
  return {
    status: errorResult.status || 400,
    body: { ok: false, error: errorResult.body?.error || errorResult },
  }
}

export function summarizeProxyPool(proxyPool) {
  if (!proxyPool || typeof proxyPool.snapshot !== 'function') {
    return {
      total: 0,
      free: 0,
      bound: 0,
      ok: 0,
      dead: 0,
      probing: false,
      disconnect_on_error: false,
    }
  }
  const snap = proxyPool.snapshot()
  return {
    total: snap.totals?.total || 0,
    free: snap.totals?.free || 0,
    bound: snap.totals?.bound || 0,
    ok: snap.totals?.ok || 0,
    dead: snap.totals?.dead || 0,
    probing: !!snap.totals?.probing,
    disconnect_on_error: !!snap.config?.disconnect_on_error,
  }
}

function snapshotPool(proxyPool) {
  if (!proxyPool || typeof proxyPool.snapshot !== 'function') return null
  try {
    return proxyPool.snapshot()
  } catch {
    return null
  }
}

/** Deleting a VM leaves its `accounts` row behind; list only accounts whose slot still exists. */
function liveAccounts(accounts, vms) {
  const ids = new Set((vms || []).map((v) => String(v.id)))
  return (accounts || []).filter((a) => !a.vm_id || ids.has(String(a.vm_id)))
}

async function readAccountSnapshotAsync(accountQuota, { fresh = false } = {}) {
  if (typeof accountQuota?.snapshotAsync === 'function') {
    return accountQuota.snapshotAsync({ fresh })
  }
  return readAccountSnapshot(accountQuota)
}

async function readDashboardTotalsAsync(requestLog, { bypass = false } = {}) {
  if (!requestLog) return null
  if (typeof requestLog.totalsAsync === 'function') {
    try {
      return (await requestLog.totalsAsync({ bypass })) || null
    } catch {}
  }
  if (usagePoolEnabled()) {
    try {
      const res = await usageRead({ kind: 'repo', method: 'totals' })
      if (res) return res
    } catch (err) {
      console.warn(`[sqlite-pool] dashboard totals: ${err?.message || err}`)
    }
  }
  try {
    return requestLog.totals?.() || null
  } catch {
    return null
  }
}

async function readWindowStatsAsync(requestLog, opts = {}) {
  if (!requestLog) return null
  if (typeof requestLog.windowStatsAsync === 'function') {
    try {
      return (await requestLog.windowStatsAsync(opts)) || null
    } catch {}
  }
  const { bypass: _bypass, ...queryOpts } = opts
  if (usagePoolEnabled()) {
    try {
      const res = await usageRead({ kind: 'repo', method: 'windowStats', args: [queryOpts] })
      if (res) return res
    } catch (err) {
      console.warn(`[sqlite-pool] dashboard windowStats: ${err?.message || err}`)
    }
  }
  try {
    return requestLog.windowStats?.(queryOpts) || null
  } catch {
    return null
  }
}

export async function readStickyStatsAsync({
  schedulerRuntime = null,
  poolScheduler = null,
  routingConfig = null,
  includeSessions = false,
} = {}) {
  const rt = schedulerRuntime || poolScheduler?.schedulerRuntime
  if (typeof rt?.stickyStats === 'function') {
    try {
      return await rt.stickyStats({ includeSessions, routingConfig })
    } catch {}
  }
  return {
    enabled: routingConfig?.sticky?.enabled !== false,
    mode: routingConfig?.sticky?.mode || 'conversation',
    source: rt && rt.isCompletelyUnavailable?.() === false ? 'rust_scheduler' : 'fallback_unavailable',
    active_sessions: 0,
    active_machines: 0,
    total_hits: 0,
    sessions: {},
  }
}

async function prefetchCodexObservabilityAsync(vms = [], { fresh = false } = {}) {
  const codexIds = []
  for (const vm of vms || []) {
    if (vm?.id && isCodexVm(vm)) codexIds.push(vm.id)
  }
  if (!codexIds.length) return { inflightByVmId: null, rpmByVmId: null }
  const concurrency = getCacheRuntime()?.concurrency
  if (!concurrency) return { inflightByVmId: null, rpmByVmId: null }
  try {
    const [inflightByVmId, rpmByVmId] = await Promise.all([
      typeof concurrency.getBatchConcurrency === 'function'
        ? concurrency.getBatchConcurrency('codex', codexIds, { fresh })
        : null,
      typeof concurrency.getBatchRpmCounts === 'function' ? concurrency.getBatchRpmCounts('codex', codexIds) : null,
    ])
    return { inflightByVmId, rpmByVmId }
  } catch {
    return { inflightByVmId: null, rpmByVmId: null }
  }
}

function raceWithTimeout(promise, timeoutMs, fallback = null) {
  if (!timeoutMs || timeoutMs <= 0) return promise
  let timer = null
  return Promise.race([
    Promise.resolve(promise).catch(() => fallback),
    new Promise((resolve) => {
      timer = setTimeout(() => resolve(fallback), timeoutMs)
      timer.unref?.()
    }),
  ]).finally(() => {
    if (timer) clearTimeout(timer)
  })
}

export async function buildDashboard({
  cfg,
  accountQuota,
  routingConfig,
  stats,
  requestLog = null,
  poolScheduler = null,
  schedulerRuntime = null,
  proxyPool = null,
  clusterNodes = [],
  supplierTagStore = null,
  dailySessionGate = null,
  slotRegistry = null,
  lifecycleTracker = null,
  bypass = false,
  light = false,
  includeDbTotals = !light,
  includeBilling = !light,
  includeOps = !light,
  dbQueryTimeoutMs = 0,
}) {
  // Expired runtime windows are cleared asynchronously by `pool-scheduler.maintain()`;
  // panel read paths never perform synchronous DB writes.
  const active = getActiveVmId(cfg.paths.project)
  const rt = schedulerRuntime || poolScheduler?.schedulerRuntime || null
  const poolSnap = snapshotPool(proxyPool)
  const listed = listVms(cfg.paths.project, routingConfig)
  const opsSince = new Date(Date.now() - 3600_000).toISOString()

  // Launch independent async I/O in parallel so panel reads never serialize or block the event loop.
  // Lightweight mode (or integration overview) skips full-table `usage_logs` totals scans.
  const dbTotalsPromise = includeDbTotals
    ? raceWithTimeout(readDashboardTotalsAsync(requestLog, { bypass }), dbQueryTimeoutMs, null)
    : Promise.resolve(null)
  const opsWindowPromise = includeOps
    ? raceWithTimeout(readWindowStatsAsync(requestLog, { since: opsSince, bypass }), dbQueryTimeoutMs, null)
    : Promise.resolve(null)
  const stickyStatsPromise = readStickyStatsAsync({
    schedulerRuntime,
    poolScheduler,
    routingConfig,
    includeSessions: false,
  })
  const [liveById, snap, codexObs, liveSnap] = await Promise.all([
    collectLivePanelCredentials(cfg.paths.project, listed, { mirror: false }),
    typeof accountQuota?.snapshotAsync === 'function'
      ? accountQuota.snapshotAsync({ fresh: bypass })
      : accountQuota.snapshot(),
    prefetchCodexObservabilityAsync(listed, { fresh: bypass }),
    Promise.resolve(rt?.fetchLiveSnapshot?.({ force: Boolean(bypass) })).catch(() => null),
  ])
  const pool = poolScheduler?.snapshot?.(liveSnap) || {}
  const nodePenalties = rt?.activeNodePenalties?.() || poolScheduler?.nodePenalties?.() || null
  // One snapshot + one batched async runtime lookup for the whole response:
  // consumes scheduler L1 snapshot or async pgPool listAllSnapshotsAsync (#1043).
  const runtimeById = await prefetchRuntimeMapAsync(accountQuota, listed, snap, { bypass })
  const supplierById = supplierTagStore?.mapFor?.('vm') || null
  const liveNodesByKey = new Map()
  if (Array.isArray(liveSnap?.nodes)) {
    for (const n of liveSnap.nodes) {
      if (n?.node_key) liveNodesByKey.set(String(n.node_key), n)
    }
  }
  const vms = listed.map((v) =>
    enrichVm(v, accountQuota, active, {
      routingConfig,
      pool,
      liveNodesByKey,
      nodePenalties,
      poolSnap,
      liveById,
      projectRoot: cfg.paths.project,
      clusterNodes,
      role: 'admin',
      accountSnap: snap,
      runtimeById,
      codexInflightByVmId: codexObs.inflightByVmId,
      codexRpmByVmId: codexObs.rpmByVmId,
      supplierTag: supplierById?.get(v.id) || null,
      dailySessionGate,
      slotIdentity: slotRegistry?.resolveSlotIdentity?.(v.id) || null,
      credentialLifecycle: lifecycleTracker ? (lifecycleTracker.getSlotLifecycleSummary?.(v.id) ?? null) : undefined,
    }),
  )
  const accounts = liveAccounts(snap.accounts, listed)
  const peak5 = Math.max(0, ...accounts.map((a) => Number(a.unified?.['5h']?.utilization || 0)), 0)
  const peak7 = Math.max(0, ...accounts.map((a) => Number(a.unified?.['7d']?.utilization || 0)), 0)
  const near = accounts.filter(
    (a) =>
      accountQuota?.nearLimit?.(a) ??
      isNearLimit(
        a,
        resolveTierPolicy(
          {
            tiers: snap.tiers || routingConfig?.tiers,
            quota: routingConfig?.quota,
            concurrency: routingConfig?.concurrency,
          },
          accountTierKey(a),
        ),
      ),
  ).length
  const proxy_pool = summarizeProxyPool(proxyPool)

  const [rawBilling, dbTotals, opsWindow, stickyStats] = await Promise.all([
    includeBilling
      ? raceWithTimeout(
          (async () => {
            try {
              return await panelBillingStatsAsync(requestLog, accountQuota, vms, snap, { bypass })
            } catch {
              return null
            }
          })(),
          dbQueryTimeoutMs,
          null,
        )
      : Promise.resolve(null),
    dbTotalsPromise,
    opsWindowPromise,
    stickyStatsPromise,
  ])
  const billing = stampVmBilling(vms, rawBilling, snap.accounts || [])

  return ok({
    health: {
      status: 'ok',
      service: 'vm2api',
      rewrite: cfg.rewrite?.enabled ? 'on' : 'off',
      base_url: cfg.base_url,
    },
    host: hostStats(),
    summary: {
      vm_count: vms.length,
      account_count: accounts.length,
      active_vm: active,
      safety_ratio: snap.safety_ratio,
      peak_5h: peak5,
      peak_7d: peak7,
      near_limit: near,
      requests: accounts.reduce((s, a) => s + (a.requests || 0), 0),
      tokens_in: accounts.reduce((s, a) => s + (a.tokens_in || 0), 0),
      tokens_out: accounts.reduce((s, a) => s + (a.tokens_out || 0), 0),
      cache_read_tokens: accounts.reduce((s, a) => s + (a.cache_read_tokens || 0), 0),
      cache_creation_tokens: accounts.reduce((s, a) => s + (a.cache_creation_tokens || 0), 0),
      ...cacheHitStats(
        billing?.total || {
          input_tokens: accounts.reduce((s, a) => s + (a.tokens_in || 0), 0),
          cache_read_tokens: accounts.reduce((s, a) => s + (a.cache_read_tokens || 0), 0),
          cache_creation_tokens: accounts.reduce((s, a) => s + (a.cache_creation_tokens || 0), 0),
        },
      ),
      fable_max_per_account: Number(
        routingConfig?.concurrency?.fable_max_per_account ?? pool.fable_max_per_account ?? 4,
      ),
      fable_inflight: vms.reduce((n, v) => n + (Number(v.fable_inflight) || 0), 0),
      today_cost: billing?.today?.total_cost || 0,
      total_cost: billing?.total?.total_cost || 0,
    },
    proxy_pool,
    vms,
    ...(liveSnap?.main_pools || pool.main_pools ? { main_pools: liveSnap?.main_pools || pool.main_pools } : {}),
    routing: {
      sticky_enabled: !!routingConfig?.sticky?.enabled,
      sticky_sessions: stickyStats?.active_sessions ?? 0,
      safety_ratio: routingConfig?.quota?.safety_ratio ?? 0.85,
      weekly_safety_ratio: routingConfig?.quota?.weekly_safety_ratio ?? 0.8,
      tiers: normalizeTiers(routingConfig?.tiers, routingConfig?.quota, routingConfig?.concurrency),
      fable_max_per_account: Number(
        routingConfig?.concurrency?.fable_max_per_account ?? pool.fable_max_per_account ?? 4,
      ),
    },
    gateway_stats: stats,
    // historic totals straight from the request_logs table (survives restarts)
    db_totals: dbTotals,
    billing,
    ops: opsWindow,
    ...(Array.isArray(requestLog?.mutedErrorClasses ?? requestLog?.snapshot?.()?.muted_error_classes)
      ? {
          muted_error_classes: (requestLog?.mutedErrorClasses ?? requestLog?.snapshot?.()?.muted_error_classes).slice(),
        }
      : {}),
  })
}

export async function buildVmList({
  cfg,
  accountQuota,
  routingConfig = {},
  poolScheduler = null,
  schedulerRuntime = null,
  proxyPool = null,
  ownerUserId = null,
  role = 'admin',
  requestLog = null,
  clusterNodes = [],
  supplierTagStore = null,
  dailySessionGate = null,
  slotRegistry = null,
  lifecycleTracker = null,
  bypass = false,
} = {}) {
  const active = getActiveVmId(cfg.paths.project)
  const rt = schedulerRuntime || poolScheduler?.schedulerRuntime || null
  const liveSnap = rt?.fetchLiveSnapshot
    ? await rt.fetchLiveSnapshot({ force: Boolean(bypass) }).catch(() => null)
    : null
  const pool = poolScheduler?.snapshot?.(liveSnap) || {}
  const nodePenalties = poolScheduler?.nodePenalties?.() || null
  const poolSnap = snapshotPool(proxyPool)
  const listed = filterVmsForPanel(listVms(cfg.paths.project, routingConfig), { role, userId: ownerUserId })
  const [liveById, snap, codexObs, slotIdentityById, lifecycleById] = await Promise.all([
    collectLivePanelCredentials(cfg.paths.project, listed, { mirror: false }),
    readAccountSnapshotAsync(accountQuota, { fresh: bypass }),
    prefetchCodexObservabilityAsync(listed, { fresh: bypass }),
    typeof slotRegistry?.prefetchSlotIdentitiesAsync === 'function'
      ? Promise.resolve(slotRegistry.prefetchSlotIdentitiesAsync(listed, { force: Boolean(bypass) })).catch(() => null)
      : null,
    typeof lifecycleTracker?.prefetchSlotLifecycleSummariesAsync === 'function'
      ? Promise.resolve(lifecycleTracker.prefetchSlotLifecycleSummariesAsync(listed)).catch(() => null)
      : null,
  ])
  const runtimeById = await prefetchRuntimeMapAsync(accountQuota, listed, snap, { bypass })
  const supplierById = supplierTagStore?.mapFor?.('vm') || null
  const liveNodesByKey = new Map()
  if (Array.isArray(liveSnap?.nodes)) {
    for (const n of liveSnap.nodes) {
      if (n?.node_key) liveNodesByKey.set(String(n.node_key), n)
    }
  }
  const vms = listed.map((v) =>
    enrichVm(v, accountQuota, active, {
      routingConfig,
      pool,
      liveNodesByKey,
      nodePenalties,
      poolSnap,
      liveById,
      projectRoot: cfg.paths.project,
      clusterNodes,
      role,
      accountSnap: snap,
      runtimeById,
      codexInflightByVmId: codexObs.inflightByVmId,
      codexRpmByVmId: codexObs.rpmByVmId,
      supplierTag: supplierById?.get(v.id) || null,
      dailySessionGate,
      slotIdentity: slotIdentityById
        ? (slotIdentityById.get(v.id) ?? null)
        : slotRegistry?.resolveSlotIdentity?.(v.id) || null,
      credentialLifecycle: lifecycleTracker
        ? lifecycleById
          ? (lifecycleById.get(v.id) ?? null)
          : (lifecycleTracker.getSlotLifecycleSummary?.(v.id) ?? null)
        : undefined,
    }),
  )
  const accounts = snap?.accounts || []
  stampVmBilling(
    vms,
    await (async () => {
      try {
        return await panelBillingStatsAsync(requestLog, accountQuota, vms, snap, { bypass })
      } catch {
        return null
      }
    })(),
    accounts,
  )
  return ok({
    items: vms,
    active_vm: active,
    total: vms.length,
    proxy_pool: summarizeProxyPool(proxyPool),
    pool_queue: {
      global_queue_depth: Number(pool.pool_queue?.global_queue_depth) || 0,
      ...(pool.pool_queue?.claude_queue_depth != null
        ? { claude_queue_depth: Number(pool.pool_queue.claude_queue_depth) || 0 }
        : {}),
      queue_max: pool.pool_queue?.queue_max ?? normalizePoolRouting(routingConfig?.pool).queue_max,
    },
    ...((role === 'admin' || role === 'super') && (liveSnap?.main_pools || pool.main_pools)
      ? { main_pools: liveSnap?.main_pools || pool.main_pools }
      : {}),
  })
}

export async function buildVmDetail({
  cfg,
  accountQuota,
  id,
  routingConfig = {},
  poolScheduler = null,
  schedulerRuntime = null,
  requestLog = null,
  proxyPool = null,
  kernelHealth = null,
  slotProcessStatus = readSlotProcessStatus,
  clusterNodes = [],
  supplierTagStore = null,
  dailySessionGate = null,
  slotRegistry = null,
  lifecycleTracker = null,
  role = 'admin',
  ownerUserId = null,
  bypass = false,
}) {
  const vm = getVm(cfg.paths.project, id)
  if (!vm) {
    return fail(
      makeError({
        type: ErrorType.NOT_FOUND,
        code: ErrorCode.VM_NOT_FOUND,
        message: `VM '${id}' not found`,
        status: 404,
      }),
    )
  }
  const active = getActiveVmId(cfg.paths.project)
  const rt = schedulerRuntime || poolScheduler?.schedulerRuntime || null
  const liveSnap = rt?.fetchLiveSnapshot
    ? await rt.fetchLiveSnapshot({ force: Boolean(bypass) }).catch(() => null)
    : null
  const pool = poolScheduler?.snapshot?.(liveSnap) || {}
  const nodePenalties = poolScheduler?.nodePenalties?.() || null
  const poolSnap = snapshotPool(proxyPool)
  const listed = [summarizeVm(vm, cfg.paths.project, routingConfig)]
  const [liveById, snap, codexObs, lcDetailRaw] = await Promise.all([
    collectLivePanelCredentials(cfg.paths.project, listed, { cacheMs: 0, mirror: false }),
    readAccountSnapshotAsync(accountQuota, { fresh: bypass }),
    prefetchCodexObservabilityAsync(listed, { fresh: bypass }),
    lifecycleTracker ? Promise.resolve(lifecycleTracker.getSlotLifecycleDetailAsync?.(id)).catch(() => null) : null,
  ])
  const lcDetail = scopeLifecycleDetailForRole(lcDetailRaw, {
    role,
    ownerUserId,
    vmOwnerUserId: vm.owner_user_id,
  })
  const runtimeById = await prefetchRuntimeMapAsync(accountQuota, listed, snap, { bypass })
  const liveNodesByKey = new Map()
  if (Array.isArray(liveSnap?.nodes)) {
    for (const n of liveSnap.nodes) {
      if (n?.node_key) liveNodesByKey.set(String(n.node_key), n)
    }
  }
  const summary = enrichVm(listed[0], accountQuota, active, {
    routingConfig,
    pool,
    liveNodesByKey,
    nodePenalties,
    poolSnap,
    liveById,
    projectRoot: cfg.paths.project,
    clusterNodes,
    role,
    accountSnap: snap,
    runtimeById,
    codexInflightByVmId: codexObs.inflightByVmId,
    codexRpmByVmId: codexObs.rpmByVmId,
    supplierTag: supplierTagStore?.get?.('vm', id) || null,
    dailySessionGate,
    slotIdentity: slotRegistry?.resolveSlotIdentity?.(id) || null,
    credentialLifecycle: lcDetail ? lcDetail.credential_lifecycle : lifecycleTracker ? null : undefined,
    credentialAggregate: lcDetail ? lcDetail.credential_aggregate : lifecycleTracker ? null : undefined,
    credentialHistory: lcDetail ? lcDetail.credential_history : lifecycleTracker ? [] : undefined,
  })
  if (lcDetail?.credential_lifecycle?.status === 'active') {
    const liveNodeKey = formatNodeKey(isCodexVm(vm) ? 'codex_vm' : 'claude_vm', id)
    const liveNode = liveNodesByKey.get(liveNodeKey) || rt?.liveNodeState?.(liveNodeKey) || null
    summary.credential_lifecycle = {
      ...lcDetail.credential_lifecycle,
      ...deriveLiveLifecycleHealth({
        item: lcDetail.credential_lifecycle,
        vm: {
          ...vm,
          ...summary,
        },
        liveNode,
      }),
    }
  }
  const acc = findAccount(accountQuota, summary, snap)
  const billingVms = (() => {
    try {
      const fleet = listVms(cfg.paths.project, routingConfig)
      if (!Array.isArray(fleet) || fleet.length === 0) return [summary]
      let replaced = false
      const mapped = fleet.map((item) => {
        if (item.id === summary.id) {
          replaced = true
          return summary
        }
        return item
      })
      if (!replaced) mapped.push(summary)
      return mapped
    } catch {
      return [summary]
    }
  })()
  const billing = await (async () => {
    try {
      return await panelBillingStatsAsync(requestLog, accountQuota, billingVms, snap, { bypass })
    } catch {
      return null
    }
  })()
  const cost = lookupBilling(indexBillingAccounts(billing), acc || summary)
  const gpt = isCodexVm(vm)
  applyCostFields(summary, cost, { coveredSince: billing?.log_coverage_start })
  if (billing?.lifetime_accounts) {
    applyLifetimeUsage(summary, new Map(billing.lifetime_accounts.map((row) => [row.account_id, row])))
  }
  const detail = buildAccountBilling(cost, billing, {
    vmId: summary.id,
    accountId: acc?.account_id || summary.account_uuid,
    requestLog,
    windowHistory: gpt ? vm.codex?.window_history : acc?.window_history,
    estimate5h: summary.estimate_5h,
    coveredSince: billing?.log_coverage_start,
  })
  const inferenceEngine = gpt ? null : summary.resolved_inference_engine || 'rust'
  let goHealth = null
  let rustHealth = null
  let codexHealth = null
  if (typeof kernelHealth === 'function') {
    try {
      const health = await kernelHealth({ id, vm })
      if (gpt) {
        codexHealth = health?.codex || null
      } else if (health?.go || health?.rust) {
        goHealth = health.go || null
        rustHealth = health.rust || null
      } else if (inferenceEngine === 'rust') {
        rustHealth = health || null
      }
    } catch {
      const failed = { reachable: false, status: null, error_code: 'health_check_failed' }
      if (gpt) {
        codexHealth = failed
      } else {
        rustHealth = failed
      }
    }
  }
  const processStatus = gpt
    ? null
    : await slotProcessStatus({ projectRoot: cfg.paths.project, vm, routing: routingConfig })
  const activeEngine = gpt ? null : rustHealth?.reachable ? 'rust' : null
  return ok({
    vm: summary,
    desktop_supported: role === 'admin' && !desktopUnsupported(vm),
    ...(lcDetail
      ? {
          credential_lifecycle: summary.credential_lifecycle ?? lcDetail.credential_lifecycle,
          credential_aggregate: lcDetail.credential_aggregate,
          credential_history: lcDetail.credential_history,
        }
      : {}),
    proxy: summary.proxy || null,
    proxy_pool: summarizeProxyPool(proxyPool),
    billing: detail,
    account: acc
      ? {
          account_id: acc.account_id,
          ...quotaFromAccount(acc, accountQuota?.config),
          inflight: acc.inflight,
          max_concurrency: acc.max_concurrency,
          rpm: acc.rpm || 0,
          max_rpm: acc.max_rpm ?? 0,
          requests: acc.requests,
          tokens_in: acc.tokens_in,
          tokens_out: acc.tokens_out,
          cache_read_tokens: acc.cache_read_tokens || 0,
          cache_creation_tokens: acc.cache_creation_tokens || 0,
          today_cost: cost?.today_cost || 0,
          total_cost: cost?.total_cost || 0,
          window_5h_cost: cost?.window_5h_cost || 0,
          window_7d_cost: cost?.window_7d_cost || 0,
          last_blocked: acc.last_blocked,
          recent: (acc.recent_allocations || []).slice(-10),
          runtime_window: runtimeWindow(accountQuota, acc.account_id, runtimeById),
        }
      : null,
    official_cc: gpt ? null : readOfficialCcStatus(officialCcHome(cfg.paths.project, id)),
    kernel: gpt
      ? {
          credential_owner: 'codex',
          configured_engine: null,
          resolved_engine: null,
          active_engine: null,
          go_health: null,
          rust_health: null,
          codex_health: codexHealth,
        }
      : {
          ...processStatus,
          credential_owner: 'go',
          configured_engine: summary.inference_engine || null,
          resolved_engine: inferenceEngine,
          active_engine: activeEngine,
          go_health: goHealth,
          rust_health: rustHealth,
        },
  })
}

/** Structured session-window / rate-limit state from account_runtime_states. */
function runtimeWindow(accountQuota, accountId, runtimeById = null) {
  try {
    const state =
      runtimeById instanceof Map && runtimeById.has(accountId)
        ? runtimeById.get(accountId)
        : accountQuota?.runtimeRepo?.get?.(accountId)
    if (!state) return null
    return {
      rate_limited_at: state.rate_limited_at,
      rate_limit_reset_at: state.rate_limit_reset_at,
      overload_until: state.overload_until,
      session_window_start: state.session_window_start,
      session_window_end: state.session_window_end,
      session_window_status: state.session_window_status,
    }
  } catch {
    return null
  }
}

function gptQuotaFail(result) {
  const status = result.status || 400
  return fail(
    makeError({
      type:
        status === 404
          ? ErrorType.NOT_FOUND
          : status >= 500 || status === 429
            ? ErrorType.UPSTREAM
            : ErrorType.INVALID_REQUEST,
      code: result.error || 'openai_quota_failed',
      message: result.message || 'GPT 额度查询失败',
      status,
    }),
  )
}

export async function buildOpenaiQuotaRefresh({ cfg, id, rotate = true, routingConfig = {} } = {}) {
  const result = await queryOpenaiQuota({
    projectRoot: cfg.paths.project,
    vmId: id,
    rotate,
    policy: normalizeCodexRouting(routingConfig.codex).quota,
    userAgent: codexUserAgentOverride(routingConfig) || '',
  })
  if (!result.ok) return gptQuotaFail(result)
  return ok({
    vm_id: id,
    source: 'openai-wham-usage',
    ...result,
  })
}

export async function buildOpenaiQuotaReset({ cfg, id, rotate = true, routingConfig = {} } = {}) {
  const result = await resetOpenaiQuota({
    projectRoot: cfg.paths.project,
    vmId: id,
    rotate,
    policy: normalizeCodexRouting(routingConfig.codex).quota,
    userAgent: codexUserAgentOverride(routingConfig) || '',
  })
  if (!result.ok) return gptQuotaFail(result)
  return ok({
    vm_id: id,
    source: 'openai-wham-reset',
    ...result,
  })
}

function claudeResetFail(result) {
  const status = result.status || 400
  return fail(
    makeError({
      type:
        status === 404
          ? ErrorType.NOT_FOUND
          : status >= 500
            ? ErrorType.UPSTREAM
            : status === 409
              ? ErrorType.API
              : ErrorType.INVALID_REQUEST,
      code: result.error || 'claude_reset_failed',
      message: result.message || 'Claude 限额重置失败',
      status,
    }),
  )
}

export async function buildClaudeResetQuery({ cfg, id, transport, now } = {}) {
  const result = await queryClaudeResetCredits({
    projectRoot: cfg.paths.project,
    vmId: id,
    ...(transport ? { transport } : {}),
    ...(now ? { now } : {}),
  })
  if (!result.ok) return claudeResetFail(result)
  return ok({
    vm_id: id,
    source: 'claude-reset-credits',
    ...result,
  })
}

export async function buildClaudeResetRedeem({
  cfg,
  accountQuota = null,
  usageCache = null,
  id,
  idempotencyKey,
  card,
  transport,
  now,
} = {}) {
  const clock = typeof now === 'function' ? now : () => Date.now()
  const result = await redeemClaudeResetCredit({
    projectRoot: cfg.paths.project,
    vmId: id,
    idempotencyKey,
    card,
    ...(transport ? { transport } : {}),
    ...(now ? { now } : {}),
    onResetConfirmed: accountQuota?.recordQuotaReset
      ? ({ accountId, receiptAccountId, operationId, cleared, at, replayed }) => {
          // A replayed receipt created before a slot was rebound must not affect the new account.
          if (!accountId || !receiptAccountId || receiptAccountId !== accountId) return
          const recorded = accountQuota.recordQuotaReset(accountId, {
            cleared,
            at,
            operationId,
            now: clock(),
            replayed,
          })
          if (recorded?.applied) {
            try {
              ;(usageCache || getUsageCache()).clear(accountId)
            } catch {}
          }
        }
      : null,
  })
  if (!result.ok) return claudeResetFail(result)
  return ok({
    vm_id: id,
    source: 'claude-reset-redeem',
    ...result,
  })
}

function applyFableProbeResult(accountQuota, accountId, found) {
  if (found?.tier !== 'pro' && found?.tier !== 'max') return null
  const saved = accountQuota.repo.get(accountId)
  if (!saved || !found.fable) return found.tier
  const prev = saved.unified?.fable || {}
  saved.unified = saved.unified || {}
  saved.unified.fable = {
    ...prev,
    ok: prev.ok === true,
    plan_denied: prev.plan_denied === true,
    limited: !!found.fable.limited && found.tier !== 'max',
    banned: false,
    status: found.fable.status || 0,
    model: found.fable.model || prev.model || null,
    error: found.fable.error || prev.error || null,
    utilization: found.fable.utilization ?? prev.utilization ?? null,
    reset: found.fable.reset_at || prev.reset || null,
    probed_at: new Date().toISOString(),
  }
  accountQuota.repo.save(saved)
  return found.tier
}
/** A 403 org refusal in the official /usage probe: park like the runtime 401/403 path. */
function organizationDisabledProbe(result = {}) {
  return isOrganizationDisabledUsageResult(result)
}
function usageCredentialFailure(result = {}) {
  if (result?.ok === true || result?.usage_scope_missing) return false
  const status = Number(result?.usage_status || result?.status || 0)
  const text = String(result?.usage_error || result?.error || result?.fable?.error || '').toLowerCase()
  return (
    status === 401 ||
    /oauth_revoked|token has been revoked|token_revoked|invalidated oauth token|invalid_grant|oauth_invalid_grant|refresh token not found/.test(
      text,
    )
  )
}

function snapshotProbeCredential(exec, vm, lifecycleTracker, id) {
  const cred = exec?.homeDir ? readWorkerCredentialFile(exec.homeDir) : null
  let lifecycleRefreshedAt = null
  try {
    lifecycleRefreshedAt = lifecycleTracker?.getSlotLifecycleSummary?.(id)?.last_refreshed_at || null
  } catch {}
  return {
    accessToken: cred?.access_token || '',
    refreshToken: cred?.refresh_token || '',
    credVersion: cred?._token_version ?? null,
    credExpiresAt: cred?.expires_at || null,
    vmRefreshedAt: vm?.claude?.refreshed_at || null,
    vmTokenVersion: vm?.claude?._token_version ?? null,
    vmExpiresAt: vm?.claude?.expires_at || null,
    lifecycleRefreshedAt,
  }
}

function didProbeCredentialRotate(before, { exec, projectRoot, id, lifecycleTracker }) {
  if (!before) return false
  const afterCred = exec?.homeDir ? readWorkerCredentialFile(exec.homeDir) : null
  if (afterCred) {
    if (before.accessToken && afterCred.access_token && afterCred.access_token !== before.accessToken) return true
    if (before.refreshToken && afterCred.refresh_token && afterCred.refresh_token !== before.refreshToken) return true
    if (
      before.credVersion != null &&
      afterCred._token_version != null &&
      afterCred._token_version !== before.credVersion
    ) {
      return true
    }
    if (before.credExpiresAt && afterCred.expires_at && afterCred.expires_at !== before.credExpiresAt) return true
  }
  const afterVm = getVm(projectRoot, id)
  if (afterVm?.claude) {
    if (afterVm.claude.refreshed_at && afterVm.claude.refreshed_at !== before.vmRefreshedAt) return true
    if (
      before.vmTokenVersion != null &&
      afterVm.claude._token_version != null &&
      afterVm.claude._token_version !== before.vmTokenVersion
    ) {
      return true
    }
    if (before.vmExpiresAt && afterVm.claude.expires_at && afterVm.claude.expires_at !== before.vmExpiresAt) return true
  }
  try {
    const afterLifecycleRefreshedAt = lifecycleTracker?.getSlotLifecycleSummary?.(id)?.last_refreshed_at || null
    if (afterLifecycleRefreshedAt && afterLifecycleRefreshedAt !== before.lifecycleRefreshedAt) return true
  } catch {}
  return false
}

export async function buildProbeOne({
  cfg,
  accountQuota,
  id,
  force = false,
  usageCache = null,
  refreshCredential = ensureWorkerCredential,
  hop = true,
  fableProbe = probeFableEntitlement,
  routingConfig = {},
  slotRegistry = null,
  lifecycleTracker = null,
  applyVmConcurrency = null,
  applyVmRpm = null,
} = {}) {
  const vm = getVm(cfg.paths.project, id)
  if (!vm) {
    return fail(
      makeError({
        type: ErrorType.NOT_FOUND,
        code: ErrorCode.VM_NOT_FOUND,
        message: `VM '${id}' not found`,
        status: 404,
      }),
    )
  }
  if (isCodexVm(vm)) {
    const result = await queryOpenaiQuota({
      projectRoot: cfg.paths.project,
      vmId: id,
      rotate: true,
      policy: normalizeCodexRouting(routingConfig.codex).quota,
      userAgent: codexUserAgentOverride(routingConfig) || '',
      slotRegistry,
      lifecycleTracker,
    })
    // Codex 探测结果同样写回账号行 unified.last_probe（claude 池现成的闭环，
    // codex 路径原先只写槽 json 不写账号行——面板 last_probe 恒空=「未探测」假象，
    // 探测失败也无从在面板归因）。成功/失败都记，失败带 error 文案。
    // source 用 vm-oauth-usage：USAGE_PROBE_SOURCES 判定集合认这个标签。
    try {
      accountQuota?.recordLastProbe?.(id, {
        ok: !!result.ok,
        source: 'vm-oauth-usage',
        at: result.fetched_at || new Date().toISOString(),
        ...(result.ok
          ? {}
          : { error: result.message || result.error || 'GPT quota probe failed', status: result.status || null }),
      })
    } catch {}
    if (!result.ok) return gptQuotaFail(result)
    return ok({
      vm_id: id,
      account_uuid: null,
      source: 'openai-wham-usage',
      via: 'socks5',
      five_hour: {
        utilization: result.quota?.utilization_5h ?? null,
        resets_at: result.quota?.reset_5h || null,
        status: result.quota?.status_5h || null,
      },
      seven_day: {
        utilization: result.quota?.utilization_7d ?? null,
        resets_at: result.quota?.reset_7d || null,
        status: result.quota?.status_7d || null,
      },
      quota: result.quota,
      reset_credits: result.reset_credits || null,
      credits: result.credits || null,
      windows: result.windows || [],
      probed_at: result.fetched_at || new Date().toISOString(),
      ok: true,
    })
  }
  if (!vmHasClaudeCredential(vm)) {
    return fail(
      makeError({
        type: ErrorType.INVALID_REQUEST,
        code: 'no_oauth_token',
        message: 'VM has no OAuth access token',
        status: 400,
      }),
    )
  }
  if (!canOfficialUsage(credentialModeOfVm(vm))) {
    hop = false
  }
  const exec = {
    vmId: vm.id,
    homeDir: path.join(cfg.paths.project, 'vms', vm.id, 'cli-home'),
    oauth: vm.claude,
    vm,
  }
  const accountId = vm.claude?.account_uuid || vm.id
  if (vm.claude?.account_uuid) {
    try {
      accountQuota.rebindToVm(vm.claude.account_uuid, vm.id, { email: vm.claude?.email || null })
    } catch {}
  }
  accountQuota.ensure({
    account_id: accountId,
    vm_id: vm.id,
    email: vm.email || vm.codex?.email || vm.claude?.email,
    max_concurrency: vm.policy?.maxConcurrency,
    max_rpm: vm.policy?.maxRpm ?? 0,
  })
  const acc = accountQuota.repo.get(accountId)
  const q = quotaFromAccount(acc)
  const storedTier = vm.claude?.account_tier || acc?.unified?.account_tier || q.account_tier || null
  const includeFable = shouldProbeFable({
    fable: q.fable || acc?.unified?.fable || {},
    quota: { ...acc?.unified, ...q },
    storedTier,
  })
  const cache = usageCache || getUsageCache()
  if (force) cache.clear(accountId)
  const skipHop = !shouldHopOfficialUsage(acc?.unified, { hop, force })
  const headerProbe = skipHop ? probeFromPassiveHeaders(acc?.unified || {}) : null
  const runUsageProbe = (targetExec, targetVm, forceLoad) =>
    cache.load(
      accountId,
      async () => {
        const startedAt = Date.now()
        const resetGenerations = accountQuota.resetGenerations?.(accountId) || null
        const probed = await probeAccount({ exec: targetExec, vm: targetVm, includeFable })
        return attachUsageFetchMeta(probed, { startedAt, resetGenerations })
      },
      { force: !!forceLoad },
    )
  const preProbeCred = !skipHop ? snapshotProbeCredential(exec, vm, lifecycleTracker, id) : null
  let result = skipHop
    ? {
        ok: false,
        error: '暂无请求响应头用量，请先完成一次请求后再检查',
        source: PASSIVE_HEADER_SOURCE,
        via: 'passive-headers',
        probed_at: new Date().toISOString(),
        ...(headerProbe ? { ...headerProbe, error: null } : {}),
      }
    : await runUsageProbe(exec, vm, force)
  const reprobe = () => {
    cache.clear(accountId)
    const freshVm = getVm(cfg.paths.project, id) || vm
    return runUsageProbe({ ...exec, oauth: freshVm.claude, vm: freshVm }, freshVm, true)
  }
  const rotated = (before) =>
    didProbeCredentialRotate(before, { exec, projectRoot: cfg.paths.project, id, lifecycleTracker })
  if (!skipHop && usageCredentialFailure(result) && rotated(preProbeCred)) result = await reprobe()

  // A usage 401 only rejects the access token. Even "revoked" can race a rotation.
  let refreshable = false
  let grantRejected = false
  if (!skipHop && usageCredentialFailure(result) && !organizationDisabledProbe(result)) {
    const current = getVm(cfg.paths.project, id) || vm
    const before = snapshotProbeCredential(exec, current, lifecycleTracker, id)
    refreshable = !!before.refreshToken || hasRefreshPresence(current.claude) || !!current.has_refresh
    if (refreshable) {
      const refresh = await refreshCredential({ ...exec, vm: current, oauth: current.claude }, { force: true })
      if (refresh.ok || rotated(before)) {
        result = await reprobe()
      } else {
        grantRejected =
          classifyCredentialRefresh(refresh) === 'fatal' &&
          ['invalid_grant', 'invalid_refresh_token', 'oauth_revoked'].includes(refreshErrorCodeOf(refresh))
      }
      // The panel also reads last_probe and Fable text as grant evidence.
      if (!grantRejected && usageCredentialFailure(result) && !organizationDisabledProbe(result)) {
        const error = refresh.ok ? 'Usage access token rejected after refresh' : 'Usage credential refresh unavailable'
        result = attachUsageFetchMeta({ ...result, error, usage_error: error, fable: null }, getUsageFetchMeta(result))
      }
    }
  }
  // The probe heard the same org refusal the runtime 400/401/403 classifier
  // parks on: park now, without waiting for real traffic to trip it again.
  // Operator-only re-enable, identical to the runtime path (four-state model).
  // Checked BEFORE the bare-401 fatal branch: an org-disabled 401 must not be
  // recorded as oauth_revoked ("凭证吊销" would be a wrong panel verdict).
  if (organizationDisabledProbe(result)) {
    try {
      markUnschedulable(
        cfg.paths.project,
        id,
        'organization_disabled',
        {
          status: Number(result.usage_status || result.status) || null,
          message: String(result.usage_error?.message || result.usage_error || result.error || '').slice(0, 500),
          account_id: accountId || null,
          at: new Date().toISOString(),
        },
        {
          lifecycleTracker,
          deadSlotReapConfig: routingConfig?.dead_slot_reap,
          actor: 'system',
        },
      )
    } catch {}
  } else if (grantRejected || (!refreshable && usageCredentialFailure(result))) {
    markVmRefreshError(
      path.join(cfg.paths.project, 'vms', `${id}.json`),
      {
        grant_rejected: grantRejected,
        error: {
          code: grantRejected || result.usage_status === 401 ? 'oauth_revoked' : 'invalid_grant',
          message: grantRejected ? 'OAuth refresh grant was rejected' : result.usage_error || result.error,
        },
      },
      { lifecycleTracker, deadSlotReapConfig: routingConfig?.dead_slot_reap, actor: 'system' },
    )
  }
  // A failed/missing profile must not let usage replace an already verified plan.
  const profile = [result, acc?.unified, vm.claude, vm].find(
    (record) => record?.account_tier_source === 'profile' && ['pro', 'max'].includes(record.account_tier),
  )
  if (!skipHop) {
    const fetchMeta = getUsageFetchMeta(result)
    accountQuota.ingestOAuthUsage(accountId, result, {
      ...(fetchMeta?.startedAt != null ? { startedAt: fetchMeta.startedAt } : {}),
      ...(fetchMeta?.resetGenerations ? { resetGenerations: fetchMeta.resetGenerations } : {}),
    })
  }
  const subscription = result.subscription_profile
  const savedSubscription = persistVmSubscriptionProfile(cfg.paths.project, id, subscription)
  const profileHasBinding = subscription?.account_uuid && subscription?.org_uuid
  const canPersistSubscription = !profileHasBinding || savedSubscription
  if ((result.subscription_type && canPersistSubscription) || result.email || result.account_uuid || result.org_uuid) {
    const updatedVm = persistVmSubscription(
      cfg.paths.project,
      id,
      canPersistSubscription
        ? result
        : { email: result.email, account_uuid: result.account_uuid, org_uuid: result.org_uuid },
      {
        accountUuid: vm.claude?.account_uuid,
        orgUuid: vm.claude?.org_uuid,
      },
    )
    if (!savedSubscription && updatedVm?.claude?.account_uuid && updatedVm?.claude?.org_uuid) {
      persistVmSubscriptionProfile(cfg.paths.project, id, subscription)
    }
    const discoveredEmail = updatedVm?.claude?.email || result.email || null
    const resolvedAccUuid = updatedVm?.claude?.account_uuid || vm.claude?.account_uuid || result.account_uuid || null
    if (discoveredEmail) {
      if (resolvedAccUuid) {
        try {
          accountQuota.rebindToVm?.(resolvedAccUuid, id, { email: discoveredEmail })
        } catch {}
      }
      try {
        slotRegistry?.syncSlotMetadata?.({ rawId: id, provider: 'anthropic', email: discoveredEmail })
      } catch {}
      try {
        const activeLc = lifecycleTracker?.getSlotLifecycleSummary?.(id)
        if (activeLc && (!activeLc.email || activeLc.email !== discoveredEmail)) {
          lifecycleTracker?.onCredentialLoaded?.({
            slotId: id,
            provider: 'anthropic',
            credentialKey: activeLc.credential_key,
            authMethod: activeLc.auth_method,
            externalAccountId: resolvedAccUuid || null,
            email: discoveredEmail,
          })
        }
      } catch {}
    }
  }
  if (isSetupTokenMode(credentialModeOfVm(vm)) && (force || includeFable) && !result.usage_scope_missing) {
    try {
      await applyFableProbeResult(accountQuota, accountId, await fableProbe({ exec, timeoutMs: 20000 }))
    } catch {}
  }
  const after = accountQuota.repo.get(accountId)
  const qAfter = quotaFromAccount(after)
  const rateLimited = isOfficialUsageRateLimited(result)
  const passive = rateLimited ? probeFromPassiveHeaders(after?.unified || acc?.unified || {}) : null
  const cachedWindow =
    qAfter.utilization_5h != null ||
    qAfter.status_5h ||
    qAfter.utilization_7d != null ||
    !!(passive?.five_hour || passive?.seven_day)
  const tierRecord = profile || after?.unified || {}
  const rateLimitTier = result.rate_limit_tier || vm.claude?.rate_limit_tier || vm.rate_limit_tier || null
  const inferredTier = inferClaudeTier(
    {
      has_token: true,
      account_tier: tierRecord.account_tier || null,
      account_tier_source: tierRecord.account_tier_source || null,
      rate_limit_tier: rateLimitTier,
      fable: qAfter.fable,
      utilization_7d_oi: qAfter.utilization_7d_oi,
      reset_7d_oi: qAfter.reset_7d_oi,
      status_7d_oi: qAfter.status_7d_oi,
      usage_has_fable: qAfter.usage_has_fable ?? result.usage_has_fable,
    },
    qAfter,
  ).key
  const completeUsage = result.ok === true && result.limits_present === true
  const tier =
    profile?.account_tier ||
    (completeUsage && ['pro', 'max'].includes(result.account_tier)
      ? guardUsageTier(result.account_tier, rateLimitTier)
      : inferredTier)
  let persistedTier = null
  if (profile) {
    persistedTier = profile.account_tier
    accountQuota.setAccountTier(accountId, profile.account_tier, { source: 'profile' })
    persistAccountTier(cfg.paths.project, id, profile.account_tier, { source: 'profile' })
  } else if (completeUsage && (result.account_tier === 'pro' || result.account_tier === 'max')) {
    const usageTier = guardUsageTier(result.account_tier, rateLimitTier)
    persistedTier = usageTier
    accountQuota.setAccountTier(accountId, usageTier, { source: 'usage' })
    persistAccountTier(cfg.paths.project, id, usageTier, { source: 'usage' })
  } else if (
    completeUsage &&
    (result.usage_has_fable != null || result.seven_day_oi) &&
    (tier === 'pro' || tier === 'max')
  ) {
    persistedTier = tier
    accountQuota.setAccountTier(accountId, tier, { source: 'usage' })
    persistAccountTier(cfg.paths.project, id, tier, { source: 'usage' })
  }
  let syncedConcurrency = false
  if (persistedTier) {
    try {
      syncedConcurrency = syncTierConcurrencyIfInherited({
        vm: getVm(cfg.paths.project, id) || vm,
        vmId: id,
        tier: persistedTier,
        routingConfig,
        accountQuota,
        applyVmConcurrency,
        applyVmRpm,
      })
    } catch {}
  }
  // The org-refusal park above (or tier concurrency sync) rewrote vm.json;
  // re-read so the probe response reflects the updated slot state.
  const vmFresh =
    refreshable || organizationDisabledProbe(result) || syncedConcurrency ? getVm(cfg.paths.project, id) : null
  const vmView = vmFresh || vm
  const availability = evaluateAccount({
    vm: vmView,
    account: after || {},
    hasToken: true,
    hasRefresh: !!(vmView.has_refresh || vmView.claude?.has_refresh),
    schedulable: vmView.schedulable !== false,
    lastProbe: qAfter.last_probe,
    probeSource: qAfter.probe_source,
    quota: qAfter,
    policy: {
      ...applyVmQuotaPolicy(
        resolveTierPolicy(
          {
            tiers: accountQuota?.tiers,
            quota: accountQuota?.config,
            concurrency: accountQuota?.concurrency,
          },
          tier,
        ),
        vmQuotaOverrideOf(vm),
      ),
      ...(() => {
        const vmQ = applyVmQuotaConfig(accountQuota?.config || {}, vmQuotaOverrideOf(vm))
        return {
          ...gatePolicyFields(vmQ),
          block_on_5h: vmQ.block_on_5h !== false,
          block_on_7d: vmQ.block_on_7d !== false,
        }
      })(),
    },
  })
  const data = {
    vm_id: id,
    subscription_type: result.subscription_type || vm.claude?.subscription_type || null,
    rate_limit_tier: result.subscription_type ? result.rate_limit_tier : vm.claude?.rate_limit_tier || null,
    subscription_error: result.subscription_error || null,
    account_uuid: vm.claude?.account_uuid || null,
    source: passive?.source || result.source,
    via: passive?.via || result.via || null,
    five_hour:
      result.five_hour ||
      passive?.five_hour ||
      (rateLimited && qAfter.utilization_5h != null
        ? {
            utilization: qAfter.utilization_5h,
            resets_at: qAfter.reset_5h || null,
            status: qAfter.status_5h || null,
          }
        : null),
    seven_day:
      result.seven_day ||
      passive?.seven_day ||
      (rateLimited && qAfter.utilization_7d != null
        ? {
            utilization: qAfter.utilization_7d,
            resets_at: qAfter.reset_7d || null,
            status: qAfter.status_7d || null,
          }
        : null),
    seven_day_sonnet: result.seven_day_sonnet || null,
    seven_day_oi: result.seven_day_oi || null,
    extra_usage: result.extra_usage || null,
    interpretations: result.interpretations || null,
    quota: {
      utilization_5h: qAfter.utilization_5h,
      utilization_7d: qAfter.utilization_7d,
      utilization_7d_oi: qAfter.utilization_7d_oi,
      status_5h: qAfter.status_5h,
      status_7d: qAfter.status_7d,
      status_7d_oi: qAfter.status_7d_oi,
      reset_5h: qAfter.reset_5h,
      reset_7d: qAfter.reset_7d,
      reset_7d_oi: qAfter.reset_7d_oi,
      account_tier: tier,
      usage_has_fable: qAfter.usage_has_fable,
    },
    availability,
    cred_status: credStatusFromAvailability(availability),
    fable: result.usage_scope_missing ? q.fable || null : after?.unified?.fable || result.fable || q.fable || null,
    fable_probed: includeFable && !skipHop && !result.usage_scope_missing,
    account_tier: tier,
    probed_at: result.probed_at,
    ok: !!(result.ok || passive || (rateLimited && cachedWindow)),
    rate_limited: rateLimited,
    error:
      result.ok || passive || (rateLimited && cachedWindow)
        ? null
        : rateLimited
          ? '官方 /usage 限流，请稍后再试'
          : usageErrorText({ error: result.error || result.usage_error }) || null,
    usage_scope_missing: result.usage_scope_missing === true,
    credential_scope_required: result.credential_scope_required || null,
  }
  // Display metadata is separate from the authoritative usage/auth probe.
  // Reading cached headers must not heal credential failures or clear backoff.
  const checked = accountQuota.repo.get(accountId)
  checked.unified = checked.unified || {}
  checked.unified.last_probe_check = {
    at: data.probed_at,
    ok: data.ok,
    source: data.source,
    via: data.via,
    error: data.error,
    data_at: data.via === 'passive-headers' ? checked.unified.headers?.sampled_at || null : data.probed_at,
  }
  accountQuota.repo.save(checked)
  return ok(data)
}

export async function buildProbeAll({
  cfg,
  accountQuota,
  hop = true,
  force = true,
  routingConfig = {},
  applyVmConcurrency = null,
  applyVmRpm = null,
} = {}) {
  const vms = listVms(cfg.paths.project, routingConfig)
  const items = []
  for (const s of vms) {
    const one = await buildProbeOne({
      cfg,
      accountQuota,
      id: s.id,
      hop,
      force,
      routingConfig,
      applyVmConcurrency,
      applyVmRpm,
    })
    if (one.ok === false || one.status) {
      const err = one.body?.error || one
      items.push({ vm_id: s.id, ok: false, error: err?.message || err?.code || String(err || 'probe_failed') })
    } else {
      items.push(one.data)
    }
  }
  return ok({ items, total: items.length })
}

export function buildUsage({ accountQuota, cfg, requestLog = null, billing = undefined, snap = null, listed = null }) {
  const accountSnap = snap || accountQuota.snapshot()
  const vmList = listed || listVms(cfg?.paths?.project)
  const resolvedBilling =
    billing !== undefined
      ? billing
      : (() => {
          try {
            return panelBillingStats(requestLog, accountQuota, vmList, accountSnap)
          } catch {
            return null
          }
        })()
  const costByKey = indexBillingAccounts(resolvedBilling)
  const listedById = new Map(vmList.map((vm) => [vm.id, vm]))
  const accounts = liveAccounts(accountSnap.accounts, vmList).map((a) => {
    const cost = lookupBilling(costByKey, a)
    const vm = a.vm_id ? getVm(cfg?.paths?.project, a.vm_id) : null
    const quota = quotaFromAccount(a, accountQuota?.config)
    const codexVm = vm && isCodexVm(vm) ? listedById.get(vm.id) || vm : null
    return {
      account_id: a.account_id,
      vm_id: a.vm_id,
      email: a.email || vm?.email || vm?.codex?.email || vm?.claude?.email || null,
      credential_mode: vm && vmHasClaudeCredential(vm) ? credentialModeOfVm(vm) : null,
      ...quota,
      inflight: a.inflight,
      max_concurrency: a.max_concurrency,
      rpm: a.rpm || 0,
      max_rpm: a.max_rpm ?? 0,
      requests: a.requests,
      tokens_in: a.tokens_in,
      tokens_out: a.tokens_out,
      cache_read_tokens: a.cache_read_tokens || 0,
      cache_creation_tokens: a.cache_creation_tokens || 0,
      today_cost: cost?.today_cost || 0,
      total_cost: cost?.total_cost || 0,
      total_tokens: tokenTotal(cost),
      window_5h_cost: cost?.window_5h_cost || 0,
      window_5h_requests: cost?.window_5h_requests || 0,
      window_5h_tokens: cost?.window_5h_tokens || 0,
      window_7d_cost: cost?.window_7d_cost || 0,
      window_7d_requests: cost?.window_7d_requests || 0,
      window_7d_success: cost?.window_7d_success || 0,
      window_7d_errors: cost?.window_7d_errors || 0,
      window_7d_tokens: cost?.window_7d_tokens || 0,
      input_cost: cost?.input_cost || 0,
      output_cost: cost?.output_cost || 0,
      cache_cost: (cost?.cache_read_cost || 0) + (cost?.cache_creation_cost || 0),
      today: cost?.today || null,
      window_5h: cost?.window_5h || null,
      window_7d: cost?.window_7d || null,
      cache_hit_rate: cacheHitStats({
        input_tokens: cost?.today_input_tokens || cost?.today?.input_tokens || 0,
        cache_read_tokens: cost?.today_cache_read_tokens || cost?.today?.cache_read_tokens || 0,
        cache_creation_tokens: cost?.today_cache_creation_tokens || cost?.today?.cache_creation_tokens || 0,
      }).cache_hit_rate,
      ...windowEstimates(
        codexVm ? { ...quota, ...(codexVm.codex_usage?.quota || {}) } : quota,
        cost,
        resolvedBilling?.log_coverage_start,
        !!codexVm,
      ),
      near_limit:
        accountQuota?.nearLimit?.(a) ??
        isNearLimit(
          a,
          resolveTierPolicy(
            {
              tiers: accountSnap.tiers,
              quota: { safety_ratio: accountSnap.safety_ratio, weekly_safety_ratio: accountSnap.weekly_safety_ratio },
            },
            accountTierKey(a),
          ),
        ),
    }
  })
  return ok({
    safety_ratio: accountSnap.safety_ratio,
    billing: attachBillingMeta(resolvedBilling, accountSnap.accounts || []),
    accounts,
    totals: {
      requests: accounts.reduce((s, a) => s + (a.requests || 0), 0),
      tokens_in: accounts.reduce((s, a) => s + (a.tokens_in || 0), 0),
      tokens_out: accounts.reduce((s, a) => s + (a.tokens_out || 0), 0),
      cache_read_tokens: accounts.reduce((s, a) => s + (a.cache_read_tokens || 0), 0),
      cache_creation_tokens: accounts.reduce((s, a) => s + (a.cache_creation_tokens || 0), 0),
      ...cacheHitStats(
        resolvedBilling?.total || {
          input_tokens: accounts.reduce((s, a) => s + (a.tokens_in || 0), 0),
          cache_read_tokens: accounts.reduce((s, a) => s + (a.cache_read_tokens || 0), 0),
          cache_creation_tokens: accounts.reduce((s, a) => s + (a.cache_creation_tokens || 0), 0),
        },
      ),
      today_cost: resolvedBilling?.today?.total_cost || 0,
      total_cost: resolvedBilling?.total?.total_cost || 0,
      peak_5h: Math.max(0, ...accounts.map((a) => a.utilization_5h), 0),
      peak_7d: Math.max(0, ...accounts.map((a) => a.utilization_7d), 0),
      near_limit: accounts.filter((a) => a.near_limit).length,
    },
  })
}

export async function buildUsageAsync({ accountQuota, cfg, requestLog = null, bypass = false } = {}) {
  const snap = accountQuota.snapshot()
  const listed = listVms(cfg?.paths?.project)
  const billing = await (async () => {
    try {
      return await panelBillingStatsAsync(requestLog, accountQuota, listed, snap, { bypass })
    } catch {
      return null
    }
  })()
  return buildUsage({ accountQuota, cfg, requestLog, billing, snap, listed })
}

function presentCompatibility(compat) {
  const out = compat && typeof compat === 'object' && !Array.isArray(compat) ? { ...compat } : {}
  out.cch_enabled = out.cch_enabled !== false
  const display = String(out.thinking_display ?? '')
    .trim()
    .toLowerCase()
  out.thinking_display = display === 'passthrough' ? 'passthrough' : 'summarized'
  const windowTokens = Number(out.auto_compact_window)
  out.auto_compact_window =
    Number.isInteger(windowTokens) && windowTokens >= 100_000 && windowTokens <= 1_000_000 ? windowTokens : null
  out.preserve_pruned_tool_results = out.preserve_pruned_tool_results === true
  out.preserve_thinking_signatures = out.preserve_thinking_signatures === true
  out.tool_result_prune_cache_mib = normalizeToolResultPruneCacheMib(out.tool_result_prune_cache_mib)
  out.craggemini_system_placement = normalizeCragGeminiSystemPlacement(out.craggemini_system_placement)
  out.craggemini_system_prompt_tag = normalizeCragGeminiSystemPromptTag(out.craggemini_system_prompt_tag)
  out.craggemini_custom_agent_profile = normalizeCragGeminiCustomAgentProfile(out.craggemini_custom_agent_profile)
  out.count_tokens_mode = 'local'
  out.craggemini_preserve_thought_signatures = out.craggemini_preserve_thought_signatures === true
  return out
}

function presentInference(inference) {
  const out = inference && typeof inference === 'object' && !Array.isArray(inference) ? { ...inference } : {}
  out.session_idle_ttl_seconds = normalizeSessionIdleTtlSeconds(out.session_idle_ttl_seconds)
  out.mode_b_builder_profile = normalizeModeBBuilderProfile(out.mode_b_builder_profile)
  out.mode_b_max_builders = normalizeModeBMaxBuilders(out.mode_b_max_builders)
  return out
}

export async function buildRouting({ routingConfig, schedulerRuntime = null, poolScheduler = null } = {}) {
  const tiers = normalizeTiers(routingConfig?.tiers, routingConfig?.quota, routingConfig?.concurrency)
  const sessions = await readStickyStatsAsync({
    schedulerRuntime,
    poolScheduler,
    routingConfig,
    includeSessions: true,
  })
  return ok({
    sticky: routingConfig?.sticky || {},
    quota: {
      ...(routingConfig?.quota || {}),
      daily_session_gate: normalizeDailySessionGate(routingConfig?.quota?.daily_session_gate),
    },
    concurrency: routingConfig?.concurrency || {},
    tiers,
    logging: routingConfig?.logging || {},
    pool: normalizePoolRouting(routingConfig?.pool),
    batch_group: mergeBatchGroupConfig(routingConfig?.batch_group),
    failover: {
      ...(routingConfig?.failover || {}),
      signature_repair: routingConfig?.failover?.signature_repair === true,
    },
    compatibility: presentCompatibility(routingConfig?.compatibility),
    inference: presentInference(routingConfig?.inference),
    websocket: normalizeInferenceWebsocket(routingConfig?.websocket),
    codex: normalizeCodexRouting(routingConfig?.codex),
    gemini: normalizeGeminiRouting(routingConfig?.gemini),
    gemini_waf_catalog: getGeminiWafCatalog(),
    anthropic: normalizeAnthropicRouting(routingConfig?.anthropic),
    anthropic_brand_catalog: getAnthropicBrandCatalog(),
    official_cc: normalizeOfficialCcConfig(routingConfig?.official_cc),
    oauth: { captcha_solver: publicCaptchaSolverConfig(routingConfig?.oauth?.captcha_solver) },
    health_probe: normalizeHealthProbeConfig(routingConfig?.health_probe),
    usage_probe: normalizeUsageProbeConfig(routingConfig?.usage_probe),
    quota_cooldown_revalidation: normalizeQuotaCooldownRevalidationConfig(routingConfig?.quota_cooldown_revalidation),
    warmup: normalizeWarmupConfig(routingConfig?.warmup),
    dead_slot_reap: normalizeDeadSlotReapConfig(routingConfig?.dead_slot_reap),
    credential_health: normalizeCredentialHealthPolicy(routingConfig),
    notify: publicNotifyConfig(routingConfig?.notify),
    vm: normalizeVmConfig(routingConfig?.vm),
    telemetry: {
      audit_retention_days: telemetryAuditRetentionDays(routingConfig),
      upload_interval_seconds: telemetryUploadInterval(routingConfig),
      default_enabled: telemetryDefaultEnabled(routingConfig),
      disable_nonessential_traffic: telemetryDisableNonessentialTraffic(routingConfig),
    },
    redaction: normalizeRedaction(routingConfig?.redaction),
    redaction_runtime: redactionStatus(),
    sessions,
  })
}

export async function snapshotAccountPool({
  cfg,
  accountQuota,
  routingConfig,
  poolScheduler = null,
  schedulerRuntime = null,
  proxyPool = null,
  requestLog = null,
  dailySessionGate = null,
  bypass = false,
}) {
  const active = getActiveVmId(cfg.paths.project)
  const rt = schedulerRuntime || poolScheduler?.schedulerRuntime || null
  const poolSnap = snapshotPool(proxyPool)
  const listed = listVms(cfg.paths.project, routingConfig)
  const todayPromise = readWindowStatsAsync(requestLog, { since: shanghaiDayStartIso(), bypass })
  const [liveById, snap, codexObs, liveSnap] = await Promise.all([
    (async () => {
      try {
        return await collectLivePanelCredentials(cfg.paths.project, listed, { mirror: false })
      } catch {
        return null
      }
    })(),
    readAccountSnapshotAsync(accountQuota, { fresh: bypass }),
    prefetchCodexObservabilityAsync(listed, { fresh: bypass }),
    Promise.resolve(rt?.fetchLiveSnapshot?.({ force: Boolean(bypass) })).catch(() => null),
  ])
  const pool = poolScheduler?.snapshot?.(liveSnap) || {}
  const nodePenalties = rt?.activeNodePenalties?.() || poolScheduler?.nodePenalties?.() || null
  const runtimeById = await prefetchRuntimeMapAsync(accountQuota, listed, snap, { bypass })
  const liveNodesByKey = new Map()
  if (Array.isArray(liveSnap?.nodes)) {
    for (const n of liveSnap.nodes) {
      if (n?.node_key) liveNodesByKey.set(String(n.node_key), n)
    }
  }
  const vms = listed.map((v) =>
    enrichVm(v, accountQuota, active, {
      routingConfig,
      pool,
      liveNodesByKey,
      nodePenalties,
      poolSnap,
      liveById,
      projectRoot: cfg.paths.project,
      accountSnap: snap,
      runtimeById,
      codexInflightByVmId: codexObs.inflightByVmId,
      codexRpmByVmId: codexObs.rpmByVmId,
      dailySessionGate,
    }),
  )
  const accounts = snap?.accounts || []
  const [rawBilling, today] = await Promise.all([
    (async () => {
      try {
        return await panelBillingStatsAsync(requestLog, accountQuota, vms, snap, { bypass })
      } catch {
        return null
      }
    })(),
    todayPromise,
  ])
  const billing = stampVmBilling(vms, rawBilling, accounts)
  const summary = summarizePoolAvailability(vms, Date.now(), { billing, today })
  Object.defineProperty(summary, 'raw_vms', { value: vms, enumerable: false, configurable: true })
  return summary
}

export function hostStats() {
  const host = readLocalHostStats()
  const mem = process.memoryUsage()
  const disks = localDisks()
  return {
    ...host,
    ...(disks.length ? { disks } : {}),
    rss: mem.rss,
    heap_used: mem.heapUsed,
    heap_total: mem.heapTotal,
    uptime: os.uptime(),
    proc_uptime: process.uptime(),
    memory_pressure: hostMemoryPressureOf(LOCAL_HOST_KEY),
  }
}

/** The 'usage credits required' Fable marker while its routing block lasts. */
function activeFableCreditsRequired(unified, now = Date.now()) {
  const mark = unified?.fable_credits_required
  if (!mark) return null
  const until = Date.parse(mark.until || '')
  if (!Number.isFinite(until) || until <= now) return null
  const deniedUntil = Number(unified.model_denied_until?.[mark.model]) || 0
  if (deniedUntil <= now) return null
  return { model: mark.model || null, at: mark.at || null, until: mark.until }
}

// Display-only snapshots. Do not promote legacy aliases or aggregate update times
// to fresh per-window observations, and do not feed this projection into admission.
function quotaObservations(u) {
  const window = (w) => {
    if (!w || typeof w !== 'object') return null
    const value = w.utilization == null || w.utilization === '' ? null : Number(w.utilization)
    return {
      utilization: value != null && Number.isFinite(value) ? value : null,
      status: typeof w.status === 'string' ? w.status : null,
      reset: w.reset || w.resets_at || null,
      sampled_at: w.sampled_at || null,
      stale: w.stale === true,
    }
  }
  return {
    official: u.official
      ? { updated_at: u.official.updated_at || null, '5h': window(u.official['5h']), '7d': window(u.official['7d']) }
      : null,
    // This store can also contain copies from official usage; it is not raw headers.
    passive: { '5h': window(u.headers?.['5h']), '7d': window(u.headers?.['7d']) },
  }
}

export function quotaFromAccount(acc, quotaConfig) {
  const u = acc?.unified || {}
  const listed = listQuotaFromHeaders(u)
  const sonnet = u.seven_day_sonnet || {}
  const oi =
    listed.utilization_7d_oi != null || listed.status_7d_oi || listed.reset_7d_oi
      ? { utilization: listed.utilization_7d_oi, status: listed.status_7d_oi, reset: listed.reset_7d_oi }
      : u['7d_oi'] || {}
  const fable = u.fable || null
  const extra = u.extra_usage || null
  const o5 = u.official?.['5h'] || u['5h'] || {}
  const o7 = u.official?.['7d'] || u['7d'] || {}
  const o5Limited = isOfficialWindowLimited(o5)
  const o7Limited = isOfficialWindowLimited(o7)
  const effectiveU5 = o5Limited
    ? 1.0
    : listed.utilization_5h != null
      ? listed.utilization_5h
      : o5.utilization != null
        ? Number(o5.utilization)
        : null
  const effectiveU7 = o7Limited
    ? 1.0
    : listed.utilization_7d != null
      ? listed.utilization_7d
      : o7.utilization != null
        ? Number(o7.utilization)
        : null
  const effectiveStatus5 = o5Limited ? 'rejected' : listed.status_5h || o5.status || null
  const effectiveStatus7 = o7Limited ? 'rejected' : listed.status_7d || o7.status || null
  const q = {
    quota_observations: quotaObservations(u),
    utilization_5h: effectiveU5,
    utilization_7d: effectiveU7,
    utilization_7d_sonnet: sonnet.utilization != null ? Number(sonnet.utilization) : null,
    utilization_7d_oi:
      oi.utilization != null ? Number(oi.utilization) : fable?.utilization != null ? Number(fable.utilization) : null,
    reset_5h: listed.reset_5h || o5.reset || null,
    reset_7d: listed.reset_7d || o7.reset || null,
    reset_7d_sonnet: sonnet.reset || null,
    reset_7d_oi: oi.reset || listed.reset_7d_oi || null,
    status_5h: effectiveStatus5,
    status_7d: effectiveStatus7,
    status_7d_sonnet: sonnet.status || null,
    status_7d_oi: oi.status || listed.status_7d_oi || null,
    extra_usage: extra,
    fable: fable,
    last_probe: acc?.last_probe || u.last_probe || null,
    last_probe_check: u.last_probe_check || null,
    probe_source: u.source || acc?.last_probe?.source || null,
    account_tier: u.account_tier || null,
    account_tier_source: u.account_tier_source || null,
    usage_has_fable: u.usage_has_fable ?? null,
    fable_credits_required: activeFableCreditsRequired(u),
  }
  const cfg = weeklySplitConfig(quotaConfig || {})
  const split = publicWeeklySplit(
    computeWeeklySplit({
      enabled: cfg.enabled,
      fable_share: cfg.fable_share,
      utilization_7d: q.utilization_7d,
      utilization_7d_oi: q.utilization_7d_oi,
      status_7d_oi: q.status_7d_oi,
    }),
  )
  if (split) q.weekly_split = split
  return q
}

function fablePoolFields(acc, runtime, pool = {}, routingConfig = {}, vm = {}) {
  const keys = [acc?.account_id, vm.account_uuid, vm.id].filter(Boolean)
  let family = {}
  for (const key of keys) {
    if (pool.inflight_family?.[key]) {
      family = pool.inflight_family[key]
      break
    }
  }
  const fableMax = Number(routingConfig?.concurrency?.fable_max_per_account ?? pool.fable_max_per_account ?? 4)
  const states = runtime?.model_states || {}
  const fableState = states.fable || states['claude-fable-5'] || null
  const until = Number(fableState?.cooldown_until) || 0
  return {
    fable_inflight: Number(family.fable || 0) || 0,
    fable_max: Number.isFinite(fableMax) && fableMax > 0 ? fableMax : 4,
    fable_cooldown_until: until > Date.now() ? until : null,
    fable_cooldown_reason: until > Date.now() ? fableState?.reason || null : null,
  }
}

export { inferClaudeTier } from '../pool/claude-tier.mjs'

export function normalizePanelExpiresAt(expiresAt, workerExpiresAt = null) {
  const best = Math.max(expiresAtToMs(expiresAt), expiresAtToMs(workerExpiresAt))
  return best || null
}

function expiresAtToMs(expiresAt) {
  if (expiresAt == null || expiresAt === '') return 0
  if (typeof expiresAt === 'number' && Number.isFinite(expiresAt)) {
    return expiresAt < 10_000_000_000 ? expiresAt * 1000 : expiresAt
  }
  const str = String(expiresAt).trim()
  if (!str) return 0
  if (/^\d+(\.\d+)?$/.test(str)) {
    const n = Number(str)
    if (!Number.isFinite(n) || n <= 0) return 0
    return n < 10_000_000_000 ? n * 1000 : n
  }
  const parsed = Date.parse(str)
  return Number.isFinite(parsed) ? parsed : 0
}

export function credStatusFromQuota(hasToken, q = {}, expiresAt = null, extras = {}) {
  return credStatusFromAvailability(
    evaluateAccount({
      vm: extras.vm || {},
      hasToken,
      hasRefresh: extras.has_refresh,
      schedulable: extras.schedulable,
      scheduleDisabledReason: extras.schedule_disabled_reason,
      lastProbe: extras.last_probe || q.last_probe,
      probeSource: q.probe_source,
      workerLastError: extras.worker_credential?.last_error || extras.runtime?.worker_status?.last_error,
      refreshError: extras.refresh_error || extras.worker_credential?.refresh_error,
      expiresAt,
      refreshedAt: extras.refreshed_at || extras.oauth_refreshed_at || null,
      workerCredential: extras.worker_credential || extras.runtime?.worker_status?.credential || null,
      quota: q,
      policy: extras.policy,
      cooldownUntil: extras.cooldown_until,
      cooldownReason: extras.cooldown_reason,
    }),
  )
}

function poolProxyForVm(v, poolSnap) {
  const list = poolSnap?.proxies || []
  if (!list.length) return null
  const id = v.proxy_id || v.proxy?.id
  // The pool's binding wins over the slot's recorded id (a node slot may still record px-local).
  return list.find((p) => proxyHasVm(p, v.id)) || (id && list.find((p) => p.id === id)) || null
}

function proxyConfigured(v, hit) {
  const base = v.proxy || {}
  return !!(base.host || base.url || base.id || v.proxy_id || hit)
}

function canImportCredential(v, hit) {
  if (hit ? hit.blocked_reason : proxyBlockedReason(v.proxy)) return false
  if (hit) return !!(hit.enabled && hit.status !== 'dead' && hit.status !== 'fail')
  const base = v.proxy || {}
  const scheme = String(base.scheme || base.kind || '').toLowerCase()
  const host = String(base.host || '').toLowerCase()
  if (isLocalEgressId(base.id) || scheme === 'local' || host === 'local') return true
  return !!(base.url || (base.host && base.port) || v.proxy_id)
}

function mergeVmProxy(v, poolSnap, { role = 'admin', nodes = [] } = {}) {
  const hit = poolProxyForVm(v, poolSnap)
  const base = v.proxy || {}
  const configured = proxyConfigured(v, hit)
  if (!configured) {
    return { proxy: null, proxy_configured: false, can_import_credential: false }
  }
  const proxy = {
    id: hit?.id || base.id || v.proxy_id || null,
    host: normalizeSocksHost(hit?.host || base.host) || hit?.host || base.host || null,
    port: hit?.port ?? base.port ?? null,
    label: hit?.label || null,
    scheme: hit?.scheme || base.scheme || (isLocalEgressId(hit?.id) || isLocalEgressId(base.id) ? 'local' : 'socks5'),
    has_auth: hit?.has_auth ?? !!(base.url && /\/\/[^/@]+@/.test(base.url)),
    status: hit?.status ?? null,
    enabled: hit?.enabled ?? null,
    blocked_reason: hit ? hit.blocked_reason || null : proxyBlockedReason(base),
    address_family: hit?.address_family || socksProxyFamily(base) || null,
    latency_ms: hit?.latency_ms ?? null,
    last_error: hit?.last_error || null,
    last_probe_at: hit?.last_probe_at || null,
    geo: hit?.geo || null,
    configured: true,
  }
  if (isLocalEgressProxy(proxy) || isLocalEgressProxy(hit) || isLocalEgressProxy(base)) {
    Object.assign(proxy, localProxyNodeFields(v, { role, nodes }))
  }
  return {
    proxy,
    proxy_configured: true,
    can_import_credential: canImportCredential(v, hit),
  }
}

function enrichVm(v, accountQuota, active, extras = {}) {
  if (extras.projectRoot && isLeftoverQuotaScheduleOff(v)) {
    migrateVmSchedule(extras.projectRoot, v.id)
    const fresh = getVm(extras.projectRoot, v.id)
    if (fresh) {
      v = {
        ...v,
        schedulable: fresh.schedulable,
        schedule_manual: fresh.schedule_manual,
        schedule_disabled_reason: fresh.schedule_disabled_reason,
        ...pickScheduleFields(fresh),
      }
    }
  }
  const acc = findAccount(accountQuota, v, extras.accountSnap || null)
  const runtime = findRuntime(accountQuota, v, extras.accountSnap || null, extras.runtimeById || null)
  const liveCred = extras.liveById instanceof Map ? extras.liveById.get(v.id) : extras.liveById?.[v.id]
  const workerCred = liveCred || runtime?.worker_status?.credential || null
  const quotaOverride = isCodexVm(v) ? codexWindowOverride(v) : v.quota_override || null
  const globalQuotaConfig = extras.routingConfig?.quota || accountQuota?.config || {}
  const vmQuotaConfig = applyVmQuotaConfig(globalQuotaConfig, quotaOverride)
  const q = quotaFromAccount(
    {
      ...acc,
      last_used_at: acc?.last_used_at || runtime?.last_used_at || null,
    },
    vmQuotaConfig,
  )
  const fablePool = fablePoolFields(acc, runtime, extras.pool || {}, extras.routingConfig || {}, v)
  const isCodex = isCodexVm(v)
  // Rust kin-scheduler's own node_cooldown (e.g. content-filter refusals or Codex 503/429)
  // never reaches `runtime`, yet keeps the slot out of dispatch: read it as a cooldown here too.
  const rawNodePenalty = extras.nodePenalties?.get(String(v.id)) || null
  const nodePenalty =
    rawNodePenalty && (!rawNodePenalty.node_type || rawNodePenalty.node_type === (isCodex ? 'codex_vm' : 'claude_vm'))
      ? rawNodePenalty
      : null
  const resetPriority = extras.routingConfig?.pool?.reset_priority !== false
  const scheduleNow = Date.now()
  const liveSchedNode =
    extras.liveNodesByKey instanceof Map
      ? extras.liveNodesByKey.get(formatNodeKey(isCodex ? 'codex_vm' : 'claude_vm', v.id)) || null
      : null
  const liveReset7dMs = liveSchedNode?.quota_reset_7d_at_ms ?? null
  const scheduleLevel = isCodex
    ? codexScheduleLevel(v, scheduleNow, undefined, { resetPriority, fallbackResetAt: liveReset7dMs })
    : resolveCredentialScheduleLevel({
        vm: v,
        manualLevel: v.schedule_level_manual,
        resetAt: resolveVmWeeklyResetAt({
          vm: v,
          unified: acc?.unified || v?.unified || {},
          liveReset7dMs,
          now: scheduleNow,
        }),
        now: scheduleNow,
        resetPriority,
      })
  // OpenAI quota mirrors are observations; admission uses the current raw windows and policy.
  if (isCodex && isQuotaWindowReason(v.temp_unschedulable_reason)) {
    v = { ...v, temp_unschedulable_until: null, temp_unschedulable_reason: null }
  }
  const openAIGlobalPolicy = normalizeOpenAIQuotaPolicy(extras.routingConfig?.codex?.quota)
  const openAIEffective = isCodex ? effectiveOpenAIPolicy(v, openAIGlobalPolicy) : null
  const mergedQuota = isCodex ? v.codex_usage?.quota || {} : q
  const u5 = mergedQuota.utilization_5h
  const u7 = mergedQuota.utilization_7d
  const merged = mergeVmProxy(v, extras.poolSnap || null, {
    role: extras.role || 'admin',
    nodes: extras.clusterNodes || [],
  })
  const expiresAt = normalizePanelExpiresAt(v.expires_at, workerCred?.expires_at)
  const hasToken = isCodex ? !!(v.has_token || v.has_refresh) : !!(v.has_token || workerCred?.has_access)
  const tierKey = isCodex
    ? 'codex'
    : inferClaudeTier(
        {
          has_token: hasToken,
          account_tier: v.account_tier,
          account_tier_source: v.account_tier_source,
          rate_limit_tier: v.rate_limit_tier,
          fable: q.fable,
          utilization_7d_oi: q.utilization_7d_oi,
          reset_7d_oi: q.reset_7d_oi,
          status_7d_oi: q.status_7d_oi,
          usage_has_fable: q.usage_has_fable,
        },
        q,
      ).key
  const inheritedPolicy = isCodex
    ? {
        max_concurrency: openAIGlobalPolicy.max_concurrency,
        max_rpm: openAIGlobalPolicy.max_rpm,
        max_sessions: openAIGlobalPolicy.max_sessions,
      }
    : resolveTierPolicy(
        {
          tiers: extras.routingConfig?.tiers || accountQuota?.tiers,
          quota: globalQuotaConfig,
          concurrency: extras.routingConfig?.concurrency || accountQuota?.concurrency,
        },
        tierKey,
      )
  const policy = isCodex
    ? openAIGlobalPolicy
    : {
        ...applyVmQuotaPolicy(inheritedPolicy, quotaOverride),
        ...gatePolicyFields(vmQuotaConfig),
        block_on_5h: vmQuotaConfig.block_on_5h !== false,
        block_on_7d: vmQuotaConfig.block_on_7d !== false,
      }
  const safety = Number(policy.limit_5h ?? policy.safety_ratio ?? 0.85)
  const weeklySafety = Number(policy.limit_7d ?? policy.weekly_safety_ratio ?? 0.8)
  const quotaGate = quotaGateOf(policy)
  // Codex keeps its own conversation window (`max_sessions`); Rust kin-scheduler owns live admission.
  const codexSessionCap = isCodex ? Number(openAIEffective?.max_sessions ?? codexMaxSessions(v)) : 0
  const codexSeatRow = isCodex ? extras.pool?.codex_seats?.[v.id] || null : null
  const codexSessions = isCodex
    ? {
        active: Number(codexSeatRow?.seats_used) || 0,
        max: Number.isFinite(codexSessionCap) && codexSessionCap > 0 ? codexSessionCap : 0,
        idle_min: 5,
      }
    : null
  const seatRow = isCodex ? null : extras.pool?.seats?.[v.id] || null
  const liveHardBlock = hardBlockOf(runtime)
  const availability = evaluateAccount({
    vm: v,
    account: isCodex ? {} : acc || {},
    hasToken,
    hasRefresh: !!(v.has_refresh || workerCred?.has_refresh),
    schedulable: v.schedulable !== false,
    scheduleDisabledReason: v.schedule_disabled_reason || null,
    lastProbe: q.last_probe || null,
    probeSource: q.probe_source,
    workerLastError: workerCred?.last_error || runtime?.worker_status?.last_error || runtime?.worker_status?.error,
    refreshError: runtime?.refresh_error || v.refresh_error || v.claude?.refresh_error,
    expiresAt,
    refreshedAt: v.refreshed_at || v.claude?.refreshed_at || null,
    workerCredential: workerCred,
    quota: isCodex ? {} : mergedQuota,
    policy,
    hardBlock: liveHardBlock,
    cooldownUntil:
      runtime?.cooldown_until ||
      v.claude?.temp_unschedulable_until ||
      v.temp_unschedulable_until ||
      v.cooldown_until ||
      nodePenalty?.until ||
      null,
    cooldownReason:
      runtime?.cooldown_reason ||
      v.claude?.temp_unschedulable_reason ||
      v.temp_unschedulable_reason ||
      v.cooldown_reason ||
      (nodePenalty ? `node_cooldown:${nodePenalty.reason}` : null) ||
      null,
  })
  const activeHours = v.active_hours || null
  const activeHoursZone = activeHoursZoneOf(activeHours, v)
  const activeHoursState = evaluateActiveHours(activeHours, undefined, v.timezone)
  if (isCodex && v.quota_policy?.reason && (availability.accept || availability.key === 'quota')) {
    const window = v.quota_policy.reason.includes('5h') ? '5h' : '7d'
    Object.assign(availability, {
      key: 'quota',
      text: `${window} 限制`,
      accept: false,
      usable: true,
      reason: v.quota_policy.reason,
      window,
      until: v.quota_policy.restricted_until,
    })
  }
  // Rest only repaints a slot that would otherwise accept — real failures
  // (revoke, quota, cooldown) keep their own reason.
  if (activeHours && !activeHoursState.active && availability.accept === true) {
    Object.assign(availability, {
      key: 'rest',
      text: '休息时段',
      accept: false,
      usable: true,
      reason: 'rest_period',
      until: activeHoursState.until,
    })
  }
  const restrictionUntil =
    liveHardBlock?.until ||
    runtime?.cooldown_until ||
    v.claude?.temp_unschedulable_until ||
    v.temp_unschedulable_until ||
    v.cooldown_until ||
    nodePenalty?.until ||
    availability.until ||
    null
  // 内核故障（watchdog 恢复预算耗尽）只在内存里：调度器跳过该槽，但列表/
  // 卡片如果只看持久化字段，一台内核已死的槽仍显示「开 · 可用」。这里把
  // fault 抬进受限归因，让面板与调度器看到同一台坏槽。Stronger verdicts
  // (revoke, unschedulable, off) already win inside resolveScheduleState.
  const kernelFault = kernelFaults.get(v.id) || null
  const restrictionReason =
    liveHardBlock?.reason ||
    runtime?.cooldown_reason ||
    v.claude?.temp_unschedulable_reason ||
    v.temp_unschedulable_reason ||
    v.cooldown_reason ||
    (nodePenalty ? `node_cooldown:${nodePenalty.reason}` : null) ||
    availability.reason ||
    null
  const circuit = isCodex ? null : circuitViewFor(v, extras.projectRoot, { nodePenalty })
  const limits = isCodex
    ? null
    : familyLimitsOf(v, {
        ...extras.routingConfig?.pool,
        default_session_slots: extras.routingConfig?.inference?.session_slots,
      })
  // Numerator (seats_used) comes from the live seat book, so the denominator
  // has to come from the same place: the kernel's own seat cap. Falling back to
  // the static slot sizing made a slot read "1/20" while the seat book allowed
  // 8 — the two halves of one ratio came from different sources. Family mode is
  // the exception: it caps primary sessions below the physical seat count, so
  // the physical live cap must not override limits.seats there.
  const liveSeatsRaw = Number(seatRow?.seats_max)
  const liveSeatsMax = Number.isInteger(liveSeatsRaw) && liveSeatsRaw > 0 ? liveSeatsRaw : 0
  const seatsMax = isCodex
    ? null
    : limits.subagents != null
      ? limits.seats
      : liveSeatsMax > 0
        ? liveSeatsMax
        : resolveSessionSlots(v, extras.routingConfig || {})
  const now = Date.now()
  const isAnthropicVm = !isCodex && isAnthropicSessionVm(v)
  const dailyVm =
    isAnthropicVm && !v.account_uuid && acc?.account_id && acc.account_id !== v.id
      ? { ...v, account_uuid: acc.account_id }
      : v
  const gateConfig = extras.routingConfig?.quota?.daily_session_gate
  const inheritedDailySessionLimit = isAnthropicVm ? resolveInheritedDailySessionLimit(dailyVm, gateConfig) : 0
  let dailySessions = null
  if (isAnthropicVm) {
    if (typeof extras.dailySessionGate?.statusForVm === 'function') {
      dailySessions = extras.dailySessionGate.statusForVm(dailyVm, now)
    } else {
      const gate = normalizeDailySessionGate(gateConfig)
      const pol = resolveEffectiveDailySessionPolicy(dailyVm, gate)
      const win = resolveDayWindow(now, gate.reset_timezone)
      dailySessions = {
        enabled: pol.enabled,
        active: pol.active,
        used: 0,
        pending: 0,
        limit: pol.limit,
        remaining: pol.active ? pol.limit : null,
        blocked: false,
        day_key: win.dayKey,
        timezone: win.timezone,
        reset_at: win.resetAt,
        reset_at_ms: win.resetAtMs,
        tier_key: pol.tier_key,
        source: pol.source,
      }
    }
  }
  const triad = resolveScheduleState({
    vm: v,
    availability,
    restrictionUntil,
    restrictionReason,
    kernelFaulted: !!kernelFault,
    circuit,
    seats: isCodex ? null : { used: Number(seatRow?.seats_used) || 0, max: seatsMax },
    sessions: isCodex ? { active: codexSessions?.active, max: codexSessions?.max } : null,
    dailySessions,
    now,
  })
  const nodeKey = formatNodeKey(isCodex ? 'codex_vm' : 'claude_vm', v.id)
  const liveNode = extras.liveNodesByKey?.get?.(nodeKey) || (isCodex ? codexSeatRow : seatRow) || null
  const twoState = projectTwoStateStatus({ triad, liveNode })
  const mainPool = isCodex ? 'openai' : 'anthropic'
  const effectiveRestrictionUntil =
    triad.restriction_until ??
    (Number(liveNode?.restriction_until_ms) > now ? Number(liveNode.restriction_until_ms) : null)
  const slotIdent = extras.slotIdentity || null
  const credLifecycle = extras.credentialLifecycle
  return {
    id: v.id,
    slot_code: slotIdent?.slot_code ?? v.slot_code ?? null,
    slot_seq: Number.isInteger(slotIdent?.slot_seq) ? slotIdent.slot_seq : (v.slot_seq ?? null),
    name: v.name,
    status: v.status,
    active: v.id === active,
    kernel: v.kernel || null,
    runtime_type: runtimeKind(v),
    machine: v.machine || null,
    inference_engine: v.inference_engine || null,
    persona_preset: v.persona_preset || null,
    prompt_mask_override: v.prompt_mask_override || null,
    dataplane: v.dataplane || null,
    resolved_inference_engine: resolveInferenceEngine(v, extras.routingConfig || {}),
    resolved_persona_preset: resolveSlotPersonaPreset(v, extras.routingConfig || {}),
    resolved_crag_print_persona: isCodex ? null : resolveCragPrintPersona(v, extras.routingConfig || {}),
    resolved_dataplane: resolveKernelDataplane(v, extras.routingConfig || {}),
    crag_kernel_version: v.crag_kernel_version || null,
    resolved_crag_kernel_version: isCodex ? null : resolveCragKernelVersion(v, extras.routingConfig || {}),
    note: v.note || null,
    region: v.region || null,
    node_id: v.node_id || null,
    node_platform: v.node_id ? nodePlatform(v.node_id) : null,
    owner_user_id: v.owner_user_id || null,
    origin: v.origin || null,
    ...attachSupplierFields({}, extras.supplierTag ?? v.supplier ?? null),
    ...(canRevealClusterNodes(extras.role || 'admin') && v.node_id
      ? { node_name: nodeNameOf(extras.clusterNodes, v.node_id) }
      : {}),
    timezone: v.timezone || null,
    timezone_source: v.timezone_source || 'auto',
    locale: v.locale || null,
    platform: isCodex ? 'openai' : v.platform || 'anthropic',
    main_pool: mainPool,
    family: isCodex ? 'codex' : v.family || 'claude',
    codex_kernel: !!isCodex,
    email: v.email || acc?.email || workerCred?.email || slotIdent?.email || null,
    ...(credLifecycle !== undefined ? { credential_lifecycle: credLifecycle } : {}),
    ...(extras.credentialAggregate !== undefined ? { credential_aggregate: extras.credentialAggregate } : {}),
    ...(extras.credentialHistory !== undefined ? { credential_history: extras.credentialHistory } : {}),
    ...(credLifecycle
      ? {
          lifetime_usage: {
            cost: Number(credLifecycle.total_cost || 0),
            tokens: Number(credLifecycle.total_tokens || 0),
            requests: Number(credLifecycle.requests || 0),
          },
        }
      : {}),
    account_uuid: v.account_uuid || (acc?.account_id && acc.account_id !== v.id ? acc.account_id : null),
    org_uuid: v.org_uuid || null,
    has_token: hasToken,
    expires_at: expiresAt,
    oauth_source: v.oauth_source || null,
    oauth_registration: v.oauth_registration || null,
    credential_mode: v.credential_mode || v.claude?.mode || 'oauth',
    auth_scheme: v.auth_scheme || v.claude?.auth_scheme || null,
    can_claude_reset: isCodex ? false : v.can_claude_reset === true,
    has_refresh: !!(v.has_refresh || workerCred?.has_refresh),
    has_session_key: !!v.has_session_key,
    proxy: merged.proxy,
    proxy_id: merged.proxy?.id || v.proxy_id || v.proxy?.id || null,
    proxy_configured: merged.proxy_configured,
    can_import_credential: merged.can_import_credential,
    proxy_cli_enabled: !!v.proxy_cli_enabled,
    seed_policy: v.seed_policy || null,
    max_concurrency: isCodex ? openAIEffective.max_concurrency : v.max_concurrency,
    max_rpm: isCodex ? openAIEffective.max_rpm : (acc?.max_rpm ?? v.max_rpm ?? 0),
    max_sessions: isCodex ? openAIEffective.max_sessions : null,
    concurrency_override: isCodex
      ? openAIEffective.concurrency_override
      : !!(acc?.concurrency_override || v.max_concurrency_override),
    rpm_override: isCodex ? openAIEffective.rpm_override : !!(acc?.rpm_override || v.max_rpm_override),
    max_sessions_override: isCodex ? openAIEffective.sessions_override : false,
    session_slots: isCodex ? null : resolveSessionSlots(v, extras.routingConfig || {}),
    session_slots_override: isCodex ? false : v.session_slots_override === true,
    max_primary_sessions: limits?.primary ?? null,
    max_primary_sessions_override: !isCodex && v.max_primary_sessions_override === true,
    max_subagents_per_session: limits?.subagents ?? null,
    max_subagents_per_session_override: !isCodex && v.max_subagents_per_session_override === true,
    // What each knob falls back to when the slot drops its pin (PATCH field = null).
    scheduling_inherited: {
      max_concurrency: Number(inheritedPolicy.max_concurrency ?? 2),
      max_rpm: Number(inheritedPolicy.max_rpm ?? 0),
      max_sessions: isCodex ? Number(inheritedPolicy.max_sessions ?? 0) : null,
      session_slots: isCodex ? null : normalizeSessionSlots(extras.routingConfig?.inference?.session_slots),
      max_primary_sessions: limits?.inheritedPrimary ?? null,
      max_subagents_per_session: limits?.inheritedSubagents ?? null,
    },
    warmup: isCodex
      ? null
      : warmupSummary(policy, {
          schedulable: v.schedulable !== false,
          fatalWindowHours: extras.routingConfig?.warmup?.fatal_window_hours ?? 0,
        }),
    quota_override: quotaOverride,
    ...(isCodex
      ? { openai_quota_inherited: { limit_5h: openAIGlobalPolicy.limit_5h, limit_7d: openAIGlobalPolicy.limit_7d } }
      : {}),
    quota_policy: isCodex
      ? null
      : vmQuotaView(policy, vmQuotaConfig, { daily_session_limit: inheritedDailySessionLimit }),
    quota_inherited: isCodex
      ? null
      : vmQuotaView(inheritedPolicy, globalQuotaConfig, { daily_session_limit: inheritedDailySessionLimit }),
    daily_sessions: dailySessions,
    openai_quota_policy: isCodex ? v.quota_policy || null : null,
    rpm: isCodex
      ? Math.max(
          Number(extras.codexRpmByVmId?.get(v.id)) || 0,
          Number(getCacheRuntime()?.concurrency?.peekLocalRpm?.('codex', v.id)) || 0,
        )
      : (acc?.rpm ?? 0),
    allowed_models: Array.isArray(v.allowed_models) ? v.allowed_models : null,
    weight: v.weight ?? 10,
    schedule_level: scheduleLevel.level,
    schedule_level_mode: scheduleLevel.mode,
    active_hours: activeHours,
    active_hours_timezone: activeHours ? activeHoursZone : null,
    // Window state on its own: availability may carry a stronger reason (cool, quota).
    active_hours_active: activeHours ? activeHoursState.active : null,
    claude_code_version: v.claude_code_version,
    quota_observations:
      isCodex || acc?.account_id !== (v.account_uuid || v.claude?.account_uuid || v.id) ? null : q.quota_observations,
    utilization_5h: u5,
    utilization_7d: u7,
    utilization_7d_sonnet: isCodex ? null : q.utilization_7d_sonnet,
    utilization_7d_oi: isCodex ? null : q.utilization_7d_oi,
    reset_5h: mergedQuota.reset_5h ?? q.reset_5h,
    reset_7d: mergedQuota.reset_7d ?? q.reset_7d,
    reset_7d_sonnet: isCodex ? null : q.reset_7d_sonnet,
    reset_7d_oi: isCodex ? null : q.reset_7d_oi,
    status_5h: mergedQuota.status_5h ?? q.status_5h,
    status_7d: mergedQuota.status_7d ?? q.status_7d,
    status_7d_sonnet: isCodex ? null : q.status_7d_sonnet,
    status_7d_oi: isCodex ? null : q.status_7d_oi,
    codex_usage: v.codex_usage || null,
    reset_credits: isCodex ? v.reset_credits || v.codex?.reset_credits || null : null,
    codex_credits: isCodex ? v.codex_credits || v.codex?.credits || null : null,
    claude_reset_credits: isCodex ? null : v.claude_reset_credits || null,
    plan_type: isCodex
      ? v.plan_type ||
        v.chatgpt_plan_type ||
        v.codex?.plan_type ||
        v.codex?.chatgpt_plan_type ||
        v.codex_usage?.plan_type ||
        null
      : null,
    chatgpt_plan_type: isCodex
      ? v.chatgpt_plan_type ||
        v.plan_type ||
        v.codex?.chatgpt_plan_type ||
        v.codex?.plan_type ||
        v.codex_usage?.plan_type ||
        null
      : null,
    chatgpt_subscription_active_until: isCodex ? v.chatgpt_subscription_active_until || null : null,
    subscription_expires_at: v.subscription_expires_at || null,
    subscription_expires_source: v.subscription_expires_source || null,
    ...(q.weekly_split ? { weekly_split: q.weekly_split } : {}),
    fable_inflight: fablePool.fable_inflight,
    fable_max: fablePool.fable_max,
    fable_cooldown_until: fablePool.fable_cooldown_until,
    fable_cooldown_reason: fablePool.fable_cooldown_reason,
    extra_usage: q.extra_usage,
    fable: q.fable,
    last_probe: q.last_probe,
    last_probe_check: q.last_probe_check,
    probe_source: q.probe_source,
    refreshed_at: v.refreshed_at || null,
    refresh_status: liveCred?.credential_state || runtime?.refresh_status || null,
    worker_credential: workerCred
      ? {
          has_access: !!workerCred.has_access,
          has_refresh: !!workerCred.has_refresh,
          needs_refresh: !!workerCred.needs_refresh,
          credential_state: workerCred.credential_state || null,
          expires_at: workerCred.expires_at ?? null,
          ttl_seconds: workerCred.ttl_seconds ?? null,
          generation: workerCred.generation ?? null,
          last_error_class: workerCred.last_error_class || runtime?.worker_status?.last_error_class || null,
          last_error:
            workerCred.last_error || runtime?.worker_status?.last_error || runtime?.worker_status?.error || null,
          source: workerCred.source || (liveCred ? 'live' : 'runtime'),
          observed_at: workerCred.observed_at || null,
        }
      : null,
    account_tier: tierKey,
    account_tier_source: isCodex
      ? null
      : [v, q].some(
            (record) => record.account_tier_source === 'profile' && ['pro', 'max'].includes(record.account_tier),
          )
        ? 'profile'
        : v.account_tier_source === 'usage' || q.account_tier_source === 'usage'
          ? 'usage'
          : null,
    verified_subscription: isCodex ? null : v.verified_subscription || null,
    subscription_type: isCodex ? null : v.verified_subscription?.subscription_type || v.subscription_type || null,
    rate_limit_tier: isCodex ? null : v.verified_subscription?.rate_limit_tier || v.rate_limit_tier || null,
    usage_has_fable: isCodex ? null : q.usage_has_fable,
    fable_credits_required: isCodex ? null : q.fable_credits_required || null,
    // pool.fable_requires_max: this slot never gets Fable because it is not Max.
    // Same predicate dispatch uses (scheduler-runtime -> slotAllowsModel).
    fable_requires_max: slotDeniesFableForPlan({
      vm: v,
      account: acc,
      fableRequiresMax: fableRequiresMaxEnabled(extras.routingConfig),
    }),
    availability,
    cred_status: credStatusFromAvailability(availability),
    cooldown_until: Number(restrictionUntil) > Date.now() ? Number(restrictionUntil) : null,
    cooldown_reason: Number(restrictionUntil) > Date.now() ? restrictionReason : null,
    node_cooldown: nodePenalty
      ? { until: nodePenalty.until, reason: nodePenalty.reason, left_ms: Math.max(0, nodePenalty.until - Date.now()) }
      : null,
    availability_state: twoState.availability_state,
    restricted: twoState.restricted,
    restrict_reasons: twoState.restrict_reasons,
    unavailable_reasons: twoState.unavailable_reasons,
    schedule_state: twoState.schedule_state,
    health_mode: liveNode?.health_mode ?? null,
    health_verdict: liveNode?.health_verdict ?? null,
    model_cooldowns: Array.isArray(liveNode?.model_cooldowns) ? liveNode.model_cooldowns : [],
    restriction_reason: triad.restriction_reason || twoState.restrict_reasons[0] || null,
    restriction_until: effectiveRestrictionUntil,
    restriction_text: triad.restriction_text,
    restriction_label: triad.restriction_text,
    restriction_scope: triad.restriction_scope,
    restriction_soft: triad.restriction_soft,
    unschedulable_reason: triad.unschedulable_reason,
    unschedulable_text: triad.unschedulable_text,
    unschedulable_detail: triad.unschedulable_detail,
    unschedulable_at: v.unschedulable?.at || null,
    // Claude unit circuit (Codex has its own failover set and never trips it).
    circuit,
    refresh_error: v.refresh_error || v.claude?.refresh_error || runtime?.refresh_error || null,
    refresh_error_at:
      v.refresh_error_at || v.claude?.refresh_error_at || runtime?.refresh_error_at || workerCred?.observed_at || null,
    revoked_at: v.revoked_at || v.invalid_at || null,
    ...(isCodex
      ? {
          sessions: codexSessions,
          session_active: codexSessions.active,
          session_max: codexSessions.max,
        }
      : {}),
    // Live seat book from the seat planner (Claude only).
    // seats_used counts sessions holding a slot, including ones kept until sticky TTL.
    seats_used: isCodex ? null : Number(seatRow?.seats_used) || 0,
    seats_max: seatsMax,
    seat_sessions: isCodex ? null : Array.isArray(seatRow?.sessions) ? seatRow.sessions : [],
    queue_depth: isCodex ? Number(codexSeatRow?.queue_depth) || 0 : Number(seatRow?.queue_depth) || 0,
    schedule_rank: isCodex ? (codexSeatRow?.schedule_rank ?? null) : (seatRow?.schedule_rank ?? null),
    schedule_rank_reason: isCodex
      ? (codexSeatRow?.schedule_rank_reason ?? null)
      : (seatRow?.schedule_rank_reason ?? null),
    inflight: isCodex
      ? Math.max(
          getCodexKernelInFlight(v.id),
          Number(codexSeatRow?.inflight) || 0,
          Number(extras.codexInflightByVmId?.get(v.id)) || 0,
          Number(getCacheRuntime()?.concurrency?.peekLocalConcurrency?.(`codex:${v.id}`)) || 0,
        )
      : Number(seatRow?.inflight ?? acc?.inflight ?? 0),
    requests: acc?.requests ?? v.stats?.requests ?? 0,
    tokens_in: acc?.tokens_in ?? 0,
    tokens_out: acc?.tokens_out ?? 0,
    cache_read_tokens: acc?.cache_read_tokens || 0,
    cache_creation_tokens: acc?.cache_creation_tokens || 0,
    near_limit: isCodex
      ? (u5 != null && u5 >= safety) || (u7 != null && u7 >= weeklySafety)
      : (u5 != null && gateZone(u5, safety, quotaGate) !== GATE_OPEN) ||
        (u7 != null && gateZone(u7, weeklySafety, quotaGate) !== GATE_OPEN),
    fingerprint: v.fingerprint || null,
    physical_features: publicPhysicalFeatures(v),
    computer_profile: isCodex ? readSanitizedCodexComputerProfile(extras.projectRoot, v) : null,
    runtime: v.runtime || null,
    ip: v.ip || v.runtime?.ip || null,
    pid: v.pid || v.runtime?.pid || null,
    container: v.container || v.runtime?.container || null,
    schedulable: v.schedulable !== false,
    schedule_manual: v.schedule_manual === true,
    schedule_disabled_reason: v.schedule_disabled_reason || null,
    schedule_off: v.schedule_off === true,
    schedule_hold: v.schedule_hold || null,
    created_at: v.created_at || null,
    auto_stop: autoStopForRole(v.auto_stop, extras.role),
  }
}

// auto_stop 里的 last_error 是宿主停机报错原文，只给管理侧看；租户只拿状态、原因与时间。
function autoStopForRole(autoStop, role) {
  if (!autoStop || typeof autoStop !== 'object') return autoStop ?? null
  if (role !== 'user') return autoStop
  const { last_error: _omit, ...rest } = autoStop
  return rest
}

export function scopeLifecycleDetailForRole(detail, { role = 'admin', ownerUserId = null, vmOwnerUserId = null } = {}) {
  if (!detail || role !== 'user') return detail
  const owner = normalizeOwnerId(ownerUserId)
  const slotIsMine = owner !== null && normalizeOwnerId(vmOwnerUserId) === owner
  // 当前记录：owner_user_id 缺失的历史行，以槽位自身属主为准（调用者拥有该槽位才算本人）。
  const ownCurrent = (row) => {
    if (!row || owner === null) return false
    const rowOwner = normalizeOwnerId(row.owner_user_id)
    return rowOwner === null ? slotIsMine : rowOwner === owner
  }
  // 历史记录：只留 owner_user_id 明确等于本人的行，owner 为空的历史行不外泄。
  const ownHistory = (row) => Boolean(row) && owner !== null && normalizeOwnerId(row.owner_user_id) === owner
  const strip = (row) => (row ? { ...row, actor: null } : row)
  return {
    ...detail,
    credential_lifecycle: ownCurrent(detail.credential_lifecycle) ? strip(detail.credential_lifecycle) : null,
    credential_aggregate: null,
    credential_history: (detail.credential_history || []).filter(ownHistory).map(strip),
  }
}

export function isLeftoverVmKeyedAccount(account, vm) {
  if (!account || !vm) return false
  const uuid = vm.account_uuid || vm.claude?.account_uuid || null
  if (!uuid) return false
  return account.account_id === vm.id && account.account_id !== uuid && !account.email
}

export function isSeedAccountRow(account) {
  if (!account) return false
  const unified = account.unified || {}
  const probe = account.last_probe || unified.last_probe
  if (probe && (probe.ok === true || probe.ok === false || probe.at)) return false
  const extra5 = unified.headers?.['5h'] || {}
  const extra7 = unified.headers?.['7d'] || {}
  if (
    extra5.utilization != null ||
    extra5.status ||
    extra5.reset ||
    extra7.utilization != null ||
    extra7.status ||
    extra7.reset
  ) {
    return false
  }
  const w5 = unified.official?.['5h'] || unified['5h'] || {}
  const util = Number(w5.utilization || 0)
  const status = String(w5.status || 'active').toLowerCase()
  return util === 0 && (status === 'active' || !w5.status) && !unified.official
}

/**
 * One account snapshot for a single response, or null when the pool cannot answer.
 *
 * Callers pass the result down explicitly rather than letting each slot take its
 * own; nothing is kept between responses, so a panel read still sees current state.
 */
export function readAccountSnapshot(accountQuota) {
  try {
    return accountQuota?.snapshot?.() || null
  } catch {
    return null
  }
}

/**
 * The account row a slot belongs to.
 *
 * `snap` lets one response share a single `accountQuota.snapshot()`. That call
 * reads the whole account table and then runs per-account queries for each row,
 * so a list that resolved every slot on its own re-ran all of it N times (#1043).
 * Matching is unchanged either way, and nothing is cached across responses.
 */
export function findAccount(accountQuota, vm, snap = null) {
  if (!snap && typeof accountQuota?.snapshot !== 'function') return null
  const accounts = (snap || accountQuota.snapshot()).accounts || []
  const uuid = vm.account_uuid || vm.claude?.account_uuid || null
  if (uuid) {
    const byUuid = accounts.find((a) => a.account_id === uuid)
    if (byUuid && !isSeedAccountRow(byUuid)) return byUuid
  }
  return (
    accounts.find(
      (a) => (a.vm_id === vm.id || a.account_id === vm.id) && !isLeftoverVmKeyedAccount(a, vm) && !isSeedAccountRow(a),
    ) || (uuid ? accounts.find((a) => a.account_id === uuid) : null)
  )
}

function collectRuntimeKeys(accountQuota, vms = [], snap = null) {
  const keys = new Set()
  for (const vm of vms || []) {
    if (!vm) continue
    const acc = findAccount(accountQuota, vm, snap)
    for (const key of [vm.account_uuid, vm.claude?.account_uuid, acc?.account_id, vm.id]) {
      if (key) keys.add(String(key))
    }
  }
  return keys
}

function runtimeMapFromSnapshot(byAccountId, keys) {
  const out = new Map()
  if (!(byAccountId instanceof Map)) return out
  for (const key of keys) {
    const entry = byAccountId.get(key)
    const state = entry?.state ?? entry?.runtime ?? null
    if (state) out.set(key, state)
  }
  return out
}

function canUseSharedSchedulerSnapshot(repo) {
  const db = repo?.db
  if (!db) return false
  if (db.engine === 'postgres') return true
  return isDbOpen() && db === getDb()
}

/**
 * Async batch-prefetch of account runtime states for panel rendering:
 * 1. Consumes `cache.scheduler` L1 scheduling snapshot (0 DB, 0 `Atomics.wait`);
 * 2. Falls back to async PostgreSQL `accountRuntimeRepo.listAllSnapshotsAsync(pgPool)`
 *    (or `schedulingSnapshotAsync`) so main thread never blocks on `PgSyncDb`;
 * 3. Falls back to synchronous `prefetchRuntimeMap` on SQLite / unit-test mocks.
 */
async function prefetchRuntimeMapAsync(accountQuota, vms = [], snap = null, { bypass = false } = {}) {
  try {
    const repo = accountQuota?.runtimeRepo
    if (!repo) return null
    const keys = collectRuntimeKeys(accountQuota, vms, snap)
    if (!keys.size) return new Map()

    if (!bypass && canUseSharedSchedulerSnapshot(repo)) {
      try {
        const scheduler = getCacheRuntime()?.scheduler
        let schedSnap = null
        if (typeof scheduler?.peekSchedulingSnapshot === 'function') {
          const peek = scheduler.peekSchedulingSnapshot()
          if (peek?.hit && peek.snapshot?.byAccountId instanceof Map) schedSnap = peek.snapshot
        }
        if (!schedSnap && typeof scheduler?.getSchedulingSnapshotSync === 'function') {
          const got = scheduler.getSchedulingSnapshotSync(null)
          if (got?.byAccountId instanceof Map) schedSnap = got
        }
        if (schedSnap && schedSnap.byAccountId.size > 0) {
          return runtimeMapFromSnapshot(schedSnap.byAccountId, keys)
        }
      } catch {}
    }

    const isPg = repo?.db?.engine === 'postgres'
    if (isPg) {
      const pgPool = typeof accountQuota?._resolvePgPool === 'function' ? accountQuota._resolvePgPool() : getPgPool()
      if (pgPool && typeof pgPool.query === 'function') {
        if (typeof repo.listAllSnapshotsAsync === 'function') {
          const allSnaps = await repo.listAllSnapshotsAsync(pgPool)
          if (allSnaps instanceof Map) return runtimeMapFromSnapshot(allSnaps, keys)
        }
        if (typeof repo.schedulingSnapshotAsync === 'function') {
          const batchSnaps = await repo.schedulingSnapshotAsync([...keys], pgPool)
          if (batchSnaps instanceof Map) return runtimeMapFromSnapshot(batchSnaps, keys)
        }
      }
    }

    return prefetchRuntimeMap(accountQuota, vms, snap)
  } catch {
    return null
  }
}

/**
 * Batch-prefetch account runtime states for a VM list in a single DB query,
 * replacing per-VM `runtimeRepo.get()` N+1 calls during panel rendering.
 */
function prefetchRuntimeMap(accountQuota, vms = [], snap = null) {
  try {
    const repo = accountQuota?.runtimeRepo
    if (!repo) return null
    const canBatch = typeof repo.getMany === 'function' || typeof repo.schedulingSnapshot === 'function'
    if (!canBatch) return null
    const keys = collectRuntimeKeys(accountQuota, vms, snap)
    if (!keys.size) return new Map()
    if (typeof repo.getMany === 'function') {
      return repo.getMany([...keys])
    }
    const snapMap = repo.schedulingSnapshot([...keys])
    const out = new Map()
    for (const [id, entry] of snapMap) {
      if (entry?.state) out.set(id, entry.state)
    }
    return out
  } catch {
    return null
  }
}

function findRuntime(accountQuota, vm, snap = null, runtimeById = null) {
  try {
    const repo = accountQuota?.runtimeRepo
    if (!runtimeById && !repo?.get) return null
    const acc = findAccount(accountQuota, vm, snap)
    const keys = [vm.account_uuid, acc?.account_id, vm.id].filter(Boolean)
    for (const key of keys) {
      const state = runtimeById instanceof Map ? runtimeById.get(String(key)) || null : repo.get(key)
      if (!state) continue
      const cred = state.worker_status?.credential || {}
      const err = String(state.worker_status?.last_error || state.last_error || '')
      const leftoverKey = key === vm.id && vm.account_uuid && key !== vm.account_uuid
      const leftover =
        leftoverKey &&
        (!cred.has_access ||
          /refresh_token_missing|invalid_grant|token_revoked|invalidated oauth token|worker_unhealthy/.test(
            err + String(state.status || ''),
          ))
      const live = !!(vm.has_refresh || vm.has_token || vm.account_uuid)
      if (leftover && live) continue
      return freshenRuntimeState(state, vm, repo)
    }
  } catch {}
  return null
}

/** Drop stale worker TTL / last_error / leftover revoke when vm.json already has a live ticket. */
function freshenRuntimeState(state, vm, repo = null) {
  if (!state) return state
  if (
    isLeftoverGrantRevokeRuntime(state, vm, {
      has_token: vm.has_token || vm.claude?.has_access,
      has_refresh: vm.has_refresh || vm.claude?.has_refresh,
      refresh_error: vm.refresh_error || vm.claude?.refresh_error,
      schedule_disabled_reason: vm.schedule_disabled_reason,
    })
  ) {
    try {
      repo?.clearGrantRevokeCooldown?.(state.account_id, { vmId: vm.id })
    } catch {}
    state = viewRuntimeWithoutLeftoverRevoke(state, vm, {
      has_token: vm.has_token || vm.claude?.has_access,
      has_refresh: vm.has_refresh || vm.claude?.has_refresh,
      refresh_error: vm.refresh_error || vm.claude?.refresh_error,
      schedule_disabled_reason: vm.schedule_disabled_reason,
    })
  }
  const cred = state.worker_status?.credential
  const lastError = String(state.worker_status?.last_error || state.worker_status?.error || '')
  const leftover =
    /invalid_grant|refresh token not found|oauth_revoked|credential_refresh_failed|token_revoked|invalidated oauth token/i.test(
      lastError,
    )
  const wMs = expiresAtToMs(cred?.expires_at)
  const vMs = expiresAtToMs(vm.expires_at)
  const liveMs = Math.max(wMs || 0, vMs || 0)
  const accessLive = liveMs > Date.now() && !!(cred?.has_access || vm.has_token)
  if (accessLive && leftover) {
    return {
      ...state,
      refresh_status: 'fresh',
      worker_status: {
        ...state.worker_status,
        ok: true,
        last_error: null,
        last_error_class: null,
        credential: cred
          ? {
              ...cred,
              expires_at: vMs && vMs > (wMs || 0) ? vm.expires_at : cred.expires_at,
              needs_refresh: false,
              has_access: !!(cred.has_access || vm.has_token),
              has_refresh: !!(cred.has_refresh || vm.has_refresh),
            }
          : cred,
      },
    }
  }
  if (!cred) return state
  if (!vMs || !wMs || vMs <= wMs) return state
  return {
    ...state,
    refresh_status: 'fresh',
    worker_status: {
      ...state.worker_status,
      ok: true,
      last_error: null,
      credential: {
        ...cred,
        expires_at: vm.expires_at,
        needs_refresh: false,
        has_access: !!(cred.has_access || vm.has_token),
        has_refresh: !!(cred.has_refresh || vm.has_refresh),
      },
    },
  }
}

function billingRowScore(row) {
  return (
    Number(row?.today_requests || 0) +
    Number(row?.today?.requests || 0) +
    Number(row?.today_cache_read_tokens || 0) +
    Number(row?.today?.cache_read_tokens || 0) +
    Number(row?.requests || 0)
  )
}

function isLeftoverBillingRow(row) {
  if (!row) return false
  const id = String(row.account_id || '')
  const vm = String(row.vm_id || '')
  return !!(vm && (id === vm || /^vm-\d+$/i.test(id)) && billingRowScore(row) === 0)
}

export function indexBillingAccounts(billing) {
  const map = new Map()
  const set = (key, row) => {
    const prev = map.get(key)
    if (!prev) {
      map.set(key, row)
      return
    }
    if (isLeftoverBillingRow(row) && !isLeftoverBillingRow(prev)) return
    if (isLeftoverBillingRow(prev) && !isLeftoverBillingRow(row)) {
      map.set(key, row)
      return
    }
    if (billingRowScore(row) >= billingRowScore(prev)) map.set(key, row)
  }
  for (const row of billing?.accounts || []) {
    if (row.account_id) set('id:' + row.account_id, row)
    if (row.vm_id) set('vm:' + row.vm_id, row)
  }
  return map
}

export function lookupBilling(index, accOrVm) {
  if (!index || !accOrVm) return null
  const keys = [
    accOrVm.account_id && 'id:' + accOrVm.account_id,
    accOrVm.account_uuid && 'id:' + accOrVm.account_uuid,
    accOrVm.vm_id && 'vm:' + accOrVm.vm_id,
    accOrVm.id && 'vm:' + accOrVm.id,
    accOrVm.id && 'id:' + accOrVm.id,
    accOrVm.account_id && 'vm:' + accOrVm.account_id,
    accOrVm.account_uuid && 'vm:' + accOrVm.account_uuid,
  ].filter(Boolean)
  let leftover = null
  for (const k of keys) {
    if (!index.has(k)) continue
    const row = index.get(k)
    if (isLeftoverBillingRow(row)) {
      leftover = leftover || row
      continue
    }
    return row
  }
  return leftover
}

function attachBillingMeta(billing, accounts = []) {
  if (!billing) return null
  const labeled = (billing.accounts || []).map((row) => {
    // Slot ids get reused: a vm_id match would stamp the slot's current email on an older account's row.
    const acc = (accounts || []).find((a) => (row.account_id ? a.account_id === row.account_id : a.vm_id === row.vm_id))
    return {
      ...row,
      email: acc?.email || row.email || null,
    }
  })
  return {
    source: billing.source || 'anthropic-official',
    currency: billing.currency || 'USD',
    today_start: billing.today_start,
    window_5h_start: billing.window_5h_start,
    log_coverage_start: billing.log_coverage_start ?? null,
    today: billing.today,
    window_5h: billing.window_5h,
    total: billing.total,
    accounts: labeled,
  }
}

function accountWindowsForBilling(accountQuota, vms = [], snap = null) {
  const listed = Array.isArray(vms) ? vms : []
  const byVm = new Map(listed.map((vm) => [vm.id, vm]))
  const shared = snap || readAccountSnapshot(accountQuota)
  const accounts = shared?.accounts || []
  const windows = []
  const seen = new Set()
  for (const acc of accounts) {
    const vm = byVm.get(acc.vm_id) || (acc.vm_id ? { id: acc.vm_id } : {})
    const q = quotaFromAccount(acc)
    const key = `${acc.account_id || ''}\0${acc.vm_id || ''}`
    seen.add(key)
    windows.push(billingWindowOf(acc.account_id, acc.vm_id, vm, q))
  }
  for (const vm of listed) {
    const key = `${vm.account_uuid || vm.id}\0${vm.id}`
    if (seen.has(key) || seen.has(`${vm.account_uuid || ''}\0${vm.id}`)) continue
    const acc = findAccount(accountQuota, vm, shared)
    windows.push(billingWindowOf(acc?.account_id || vm.account_uuid || vm.id, vm.id, vm, quotaFromAccount(acc)))
  }
  return windows
}

// Codex resets live on the slot's codex_usage view, not the Claude-shaped account quota.
function billingWindowOf(accountId, vmId, vm, q) {
  const codex = isCodexVm(vm)
  const codexQuota = codex ? vm.codex_usage?.quota || {} : {}
  return {
    account_id: accountId,
    vm_id: vmId,
    reset_5h: (codex ? codexQuota.reset_5h : q.reset_5h) || vm.reset_5h || null,
    reset_7d: (codex ? codexQuota.reset_7d : q.reset_7d) || vm.reset_7d || null,
    reset_7d_oi: codex ? null : q.reset_7d_oi || vm.reset_7d_oi || null,
  }
}

function panelBillingStats(requestLog, accountQuota, vms, snap = null) {
  if (!requestLog?.billingStats) return null
  return requestLog.billingStats({ accountWindows: accountWindowsForBilling(accountQuota, vms, snap) })
}

async function panelBillingStatsAsync(requestLog, accountQuota, vms, snap = null, { bypass = false } = {}) {
  if (!requestLog) return null
  const accountWindows = accountWindowsForBilling(accountQuota, vms, snap)
  if (typeof requestLog.billingStatsAsync === 'function') {
    return requestLog.billingStatsAsync({ accountWindows, bypass })
  }
  if (typeof requestLog.repo?.billingStatsAsync === 'function') {
    return requestLog.repo.billingStatsAsync({ accountWindows, bypass })
  }
  if (typeof requestLog.billingStats === 'function') {
    return requestLog.billingStats({ accountWindows })
  }
  return null
}

const SYNTHETIC_LIFECYCLE_SOURCES = new Set(['backfill', 'traffic_auto_open'])

function applyLifetimeUsage(vm, index) {
  const lc = vm.credential_lifecycle
  const key = vm.has_token ? (isCodexVm(vm) ? openaiUsageAccountId(vm.org_uuid) : vm.account_uuid) : null
  const row = key ? index.get(key) : null
  const archiveCost = Number(row?.total_cost || 0)
  const archiveTokens = Number(row?.total_tokens || 0)
  const archiveHasCost = archiveCost > 0
  const archiveHasUsage = archiveHasCost || archiveTokens > 0
  const lcCost = Number(lc?.total_cost || 0)
  const lcTokens = Number(lc?.total_tokens || 0)
  const lcRequests = Number(lc?.requests || 0)
  const lcLoadSource = typeof lc?.load_source === 'string' ? lc.load_source.trim().toLowerCase() : ''
  const lcIsSynthetic = SYNTHETIC_LIFECYCLE_SOURCES.has(lcLoadSource)
  // A zero-cost lifecycle (e.g. only failed/0-cost requests) must never shadow positive archived
  // account spend. Synthetic lifecycles created mid-history (`backfill` / `traffic_auto_open`) also
  // must not shadow larger archived spend on the same bound account.
  const lcCanOverrideArchive =
    lc &&
    (archiveHasCost ? lcCost > 0 : lcCost > 0 || lcTokens > 0) &&
    !(lcIsSynthetic && (archiveCost > lcCost || (archiveCost === lcCost && archiveTokens > lcTokens)))
  if (lc && (!archiveHasUsage || lcCanOverrideArchive)) {
    vm.lifetime_usage = {
      cost: lcCost,
      tokens: lcTokens,
      requests: lcRequests,
    }
    return
  }
  vm.lifetime_usage = { cost: archiveCost, tokens: archiveTokens }
}

function stampVmBilling(vms, billing, accounts) {
  if (!billing) return null
  const index = indexBillingAccounts(billing)
  const lifetime = billing.lifetime_accounts && new Map(billing.lifetime_accounts.map((row) => [row.account_id, row]))
  for (const vm of vms || []) {
    applyCostFields(vm, lookupBilling(index, vm), { coveredSince: billing.log_coverage_start })
    if (lifetime) applyLifetimeUsage(vm, lifetime)
  }
  return attachBillingMeta(billing, accounts)
}

function cacheCostOf(row) {
  return Number(row?.cache_read_cost || 0) + Number(row?.cache_creation_cost || 0)
}

function periodView(row) {
  if (!row || typeof row !== 'object') return null
  return {
    requests: Number(row.requests || 0),
    input_tokens: Number(row.input_tokens || 0),
    output_tokens: Number(row.output_tokens || 0),
    cache_read_tokens: Number(row.cache_read_tokens || 0),
    cache_creation_tokens: Number(row.cache_creation_tokens || 0),
    input_cost: Number(row.input_cost || 0),
    output_cost: Number(row.output_cost || 0),
    cache_read_cost: Number(row.cache_read_cost || 0),
    cache_creation_cost: Number(row.cache_creation_cost || 0),
    cache_cost: cacheCostOf(row),
    total_cost: Number(row.total_cost || 0),
  }
}

function tokenTotal(row) {
  return (
    Number(row?.input_tokens || 0) +
    Number(row?.output_tokens || 0) +
    Number(row?.cache_read_tokens || 0) +
    Number(row?.cache_creation_tokens || 0)
  )
}

function applyCostFields(target, cost, { coveredSince = null } = {}) {
  if (!target) return
  const today = cost?.today && typeof cost.today === 'object' ? cost.today : null
  const todayInput = Number(cost?.today_input_tokens ?? (today?.input_tokens || 0))
  const todayRead = Number(cost?.today_cache_read_tokens ?? (today?.cache_read_tokens || 0))
  const todayWrite = Number(cost?.today_cache_creation_tokens ?? (today?.cache_creation_tokens || 0))
  const todayOut = Number(cost?.today_output_tokens ?? (today?.output_tokens || 0))
  target.today_cost = cost?.today_cost ?? today?.total_cost ?? 0
  target.total_cost = cost?.total_cost || 0
  target.total_tokens = tokenTotal(cost)
  target.today_requests = cost?.today_requests ?? today?.requests ?? 0
  target.today_tokens = todayInput + todayOut + todayRead + todayWrite
  target.today_input_tokens = todayInput
  target.today_cache_read_tokens = todayRead
  target.today_cache_creation_tokens = todayWrite
  target.cache_hit_rate = cacheHitStats({
    input_tokens: todayInput,
    cache_read_tokens: todayRead,
    cache_creation_tokens: todayWrite,
  }).cache_hit_rate
  target.window_5h_cost = cost?.window_5h_cost || 0
  target.window_5h_requests = cost?.window_5h_requests || 0
  target.window_5h_tokens = cost?.window_5h_tokens || 0
  target.window_7d_cost = cost?.window_7d_cost || 0
  target.window_7d_requests = cost?.window_7d_requests || 0
  target.window_7d_success = cost?.window_7d_success || 0
  target.window_7d_errors = cost?.window_7d_errors || 0
  target.window_7d_tokens = cost?.window_7d_tokens || 0
  target.health_24h = Array.isArray(cost?.health_24h) ? cost.health_24h : null
  Object.assign(target, windowEstimates(target, cost, coveredSince, isCodexVm(target)))
}

/** Window capacity from official spend ÷ used% on the same aligned window. */
function windowEstimates(quota, cost, coveredSince, codex) {
  const fable = cost?.window_fable || null
  const hasFableWindow = !codex && (quota?.utilization_7d_oi != null || !!quota?.reset_7d_oi)
  return {
    window_fable_cost: Number(fable?.cost || 0),
    estimate_5h: estimateWindow({
      spentUsd: cost?.window_5h_cost,
      tokens: cost?.window_5h_tokens,
      usedRatio: usedRatioOf(quota?.utilization_5h),
      reset: quota?.reset_5h,
      windowStart: cost?.window_5h_start,
      coveredSince,
      unpricedRequests: cost?.window_5h_unpriced,
    }),
    estimate_7d: estimateWindow({
      spentUsd: cost?.window_7d_cost,
      tokens: cost?.window_7d_tokens,
      usedRatio: usedRatioOf(quota?.utilization_7d),
      reset: quota?.reset_7d,
      windowStart: cost?.window_7d_start,
      coveredSince,
      unpricedRequests: cost?.window_7d_unpriced,
    }),
    estimate_fable: hasFableWindow
      ? estimateWindow({
          spentUsd: fable?.cost,
          tokens: fable?.tokens,
          usedRatio: usedRatioOf(quota?.utilization_7d_oi),
          reset: quota?.reset_7d_oi,
          windowStart: fable?.start,
          coveredSince,
          unpricedRequests: fable?.unpriced,
        })
      : null,
  }
}

/** The last closed 5h / 7d window with its official spend, from the slot's window archive. */
function closedWindowView(history, key, { vmId, accountId, requestLog }) {
  const win = lastClosedWindow(history, key)
  if (!win) return null
  let row = null
  try {
    // `until` is inclusive in the log filter; stop 1 ms short so the boundary request counts once.
    row = requestLog?.costBetween?.({ since: win.start, until: Date.parse(win.end) - 1, vmId, accountId }) || null
  } catch {
    row = null
  }
  return {
    start: win.start,
    end: win.end,
    used_ratio: win.used_ratio,
    ...(periodView(row) || periodView({})),
    tokens: tokenTotal(row),
    unpriced: Number(row?.unpriced || 0),
  }
}

function buildAccountBilling(
  cost,
  billing,
  { vmId, accountId, requestLog, windowHistory = null, estimate5h = null, coveredSince = null } = {},
) {
  if (!cost && !vmId && !accountId) return null
  const today = periodView(cost?.today) || {
    requests: Number(cost?.today_requests || 0),
    input_tokens: Number(cost?.today_input_tokens || 0),
    output_tokens: Number(cost?.today_output_tokens || 0),
    cache_read_tokens: Number(cost?.today_cache_read_tokens || 0),
    cache_creation_tokens: Number(cost?.today_cache_creation_tokens || 0),
    input_cost: Number(cost?.today_input_cost || 0),
    output_cost: Number(cost?.today_output_cost || 0),
    cache_cost: Number(cost?.today_cache_cost || 0),
    cache_read_cost: 0,
    cache_creation_cost: 0,
    total_cost: Number(cost?.today_cost || 0),
  }
  const window5h = periodView(cost?.window_5h) || {
    requests: Number(cost?.window_5h_requests || 0),
    input_tokens: Number(cost?.window_5h_input_tokens || 0),
    output_tokens: Number(cost?.window_5h_output_tokens || 0),
    cache_read_tokens: Number(cost?.window_5h_cache_read_tokens || 0),
    cache_creation_tokens: Number(cost?.window_5h_cache_creation_tokens || 0),
    input_cost: Number(cost?.window_5h_input_cost || 0),
    output_cost: Number(cost?.window_5h_output_cost || 0),
    cache_cost: Number(cost?.window_5h_cache_cost || 0),
    cache_read_cost: 0,
    cache_creation_cost: 0,
    total_cost: Number(cost?.window_5h_cost || 0),
  }
  const window7d = periodView(cost?.window_7d) || {
    requests: Number(cost?.window_7d_requests || 0),
    input_tokens: 0,
    output_tokens: 0,
    cache_read_tokens: 0,
    cache_creation_tokens: 0,
    input_cost: 0,
    output_cost: 0,
    cache_cost: 0,
    cache_read_cost: 0,
    cache_creation_cost: 0,
    total_cost: Number(cost?.window_7d_cost || 0),
  }
  const total = periodView(cost)
  let byModel = []
  try {
    byModel = requestLog?.costByModel?.({ vmId, accountId }) || []
  } catch {
    byModel = []
  }
  if (!cost && !byModel.length) return null
  let usageStats = null
  try {
    usageStats = vmId ? requestLog?.vmUsageStats?.({ vmId, days: 30 }) || null : null
  } catch {
    usageStats = null
  }
  const scope = { vmId, accountId, requestLog }
  const prev5h = closedWindowView(windowHistory, '5h', scope)
  const prev7d = closedWindowView(windowHistory, '7d', scope)
  return {
    source: billing?.source || 'anthropic-official',
    currency: billing?.currency || 'USD',
    today_start: billing?.today_start || null,
    window_5h_start: billing?.window_5h_start || null,
    window_7d_start: billing?.window_7d_start || null,
    today,
    window_5h: window5h,
    window_7d: window7d,
    prev_window_5h: prev5h,
    prev_window_7d: prev7d,
    window_5h_projection: projectWindowRemaining({
      live: estimate5h,
      closed: prev5h,
      spentUsd: window5h?.total_cost,
      coveredSince,
    }),
    total,
    by_model: byModel,
    usage_stats: usageStats,
    today_cost: today?.total_cost || 0,
    total_cost: total?.total_cost || 0,
    window_5h_cost: window5h?.total_cost || 0,
    window_7d_cost: window7d?.total_cost || 0,
    today_requests: today?.requests || 0,
    requests: total?.requests || 0,
    input_cost: total?.input_cost || 0,
    output_cost: total?.output_cost || 0,
    cache_cost: total?.cache_cost || 0,
  }
}
