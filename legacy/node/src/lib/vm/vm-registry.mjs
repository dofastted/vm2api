/**
 * Multi-VM registry — load all vms/*.json (except active.json)
 * Writes go through atomicWriteJson so the DB credential mirror
 * (lib/vm-db-sync.mjs) sees every change.
 */
import fs from 'node:fs'
import path from 'node:path'
import {
  atomicWriteJson,
  invalidateReadCache,
  listVmRecordFiles,
  readJsonCached,
  readJsonParsedCached,
} from './vm-file.mjs'
import {
  hasAccessPresence,
  hasCredentialPresence,
  hasRefreshPresence,
  clearVmQuotaRestriction,
  clearVmTempPark,
  isQuotaParkReason,
  markVmRestriction,
  readVmTempPark,
  setVmTempPark,
  expiresAtToMs,
  ensureSlotSubscriptionType,
  replaceSlotOwnedFile,
  sealWorkerCredentialFile,
} from '../oauth/oauth-credentials.mjs'
import {
  HOLD_MAINTENANCE,
  HOLD_PROXY,
  applyClearHold,
  applyClearUnschedulable,
  applyHold,
  applyScheduleOff,
  applyUnschedulable,
  deriveScheduleFields,
  isUnschedulableReason,
  migrateScheduleRecord,
} from '../pool/schedule-state.mjs'
import { codexWindowOverride } from '../pool/openai-quota-policy.mjs'
import { isCredentialRefreshFailed, isLeftoverQuotaScheduleOff } from '../pool/availability.mjs'
import { manualScheduleLevelOf, parseScheduleLevelInput } from '../pool/credential-weight.mjs'
import { vmQuotaOverrideOf } from '../pool/vm-quota-override.mjs'
import { activeHoursOf, parseActiveHoursInput } from '../pool/active-hours.mjs'
import { rollWindowHistory } from '../pool/window-history.mjs'
import { normalizeOwnerId, vmOriginOf, vmOwnerId, VM_ORIGIN } from '../admin/resource-owner.mjs'
import { fingerprintDir, syncSlotIdentityTimezoneAndPreset } from '../identity/slot-computer.mjs'
import { toPublicSlotMachineProfile } from '../identity/slot-machine-profile.mjs'
import { isCodexVm, normalizeVmKind } from './vm-kind.mjs'
import { normalizeSlotProvider, resolveMigratedVmName } from './slot-code.mjs'
import { slotSupportsMachineProfileKernel } from './slot-engine.mjs'
import { canClaudeResetCredits } from '../oauth/credential-mode.mjs'
import { validTimezone } from '../core/timezone.mjs'
import { flattenOauthIdentity, normalizeSubscriptionType } from '../oauth/oauth-identity.mjs'
import {
  extraFromCodexHeaders,
  extraToCodexSnapshot,
  buildCodexUsageView,
  codexCreditsFromHeaders,
  codexQuotaPark,
  hasSpendableCodexCredits,
} from '../protocol/codex-usage.mjs'

import { summarizeCodexSlot } from './codex-slot.mjs'
import { evaluateCodexQuotaSchedule } from '../pool/codex-slot-pool.mjs'
import { buildCodexRuntimeFromVm, getActiveCodexRuntimeStore } from '../pool/codex-runtime-store.mjs'
import { effectiveOpenAIPolicy, normalizeOpenAIQuotaPolicy } from '../pool/openai-quota-policy.mjs'
import { runtimeKind } from './runtime-kind.mjs'
import { hasBoundExit } from './egress.mjs'
import { ensureSlotSmbios, VM_DISK_GB_MAX_TIER } from './machine-spec.mjs'
import {
  normalizeSubscriptionAccountKey,
  parseSubscriptionExpiresAt,
  resolveEffectiveSubscriptionExpiry,
} from './subscription-expiry.mjs'
import {
  applyAutoStopPending,
  deathLifecycleStatusOf,
  isTerminalAccountDeathReason,
  normalizeDeadSlotReapConfig,
  normalizeDeathReason,
  sanitizeAutoStop,
  summarizeAutoStop,
} from './dead-slot-reaper.mjs'
import { lifecycleView } from './slot-retire.mjs'

let activeVmLifecycleTracker = null
let activeDeadSlotReapConfigGetter = null

export function setVmRegistryTrackers(opts = {}) {
  if (!opts || typeof opts !== 'object') return
  if (Object.hasOwn(opts, 'lifecycleTracker')) activeVmLifecycleTracker = opts.lifecycleTracker || null
  if (Object.hasOwn(opts, 'getDeadSlotReapConfig')) activeDeadSlotReapConfigGetter = opts.getDeadSlotReapConfig || null
}

function detailTextOf(detail) {
  if (detail == null) return null
  const raw =
    typeof detail === 'string'
      ? detail
      : typeof detail === 'object'
        ? detail.message || detail.detail || detail.error || detail.description || detail.code || ''
        : String(detail)
  const s = String(raw || '').trim()
  return s ? s.slice(0, 300) : null
}

function vmEmailForLifecycle(vm) {
  const email = isCodexVm(vm) ? vm?.codex?.email || vm?.email : vm?.claude?.email || vm?.email
  const s = String(email || '').trim()
  return s || null
}

export { isCodexVm, normalizeVmKind } from './vm-kind.mjs'
export { parseSubscriptionExpiresAt } from './subscription-expiry.mjs'

export function listVms(projectRoot, routing = null) {
  const dir = path.join(projectRoot, 'vms')
  if (!fs.existsSync(dir)) return []
  const files = listVmRecordFiles(dir)
  return files
    .map((f) => {
      try {
        const raw = readJsonParsedCached(path.join(dir, f))
        if (!raw?.id) return null
        return summarizeVm(raw, projectRoot, routing)
      } catch {
        return null
      }
    })
    .filter(Boolean)
}

/**
 * Overlay live runtime state (CodexRuntimeStore) onto a VM record or summary.
 * Safe no-op for non-Codex slots or when no active runtime store is registered.
 */
export function mergeVmRuntime(vm) {
  if (!vm || typeof vm !== 'object' || !isCodexVm(vm)) return vm
  const runtimeStore = getActiveCodexRuntimeStore()
  return runtimeStore ? runtimeStore.mergeVm(vm) : vm
}

export function getVm(projectRoot, id, { mergeRuntime = true } = {}) {
  const vm = readJsonCached(path.join(projectRoot, 'vms', `${id}.json`))
  if (!vm || !mergeRuntime) return vm
  return mergeVmRuntime(vm)
}

export function vmSubscriptionAccountKey(vm, codex = null) {
  if (!vm || typeof vm !== 'object') return null
  if (isCodexVm(vm)) {
    return (
      normalizeSubscriptionAccountKey(codex?.chatgpt_account_id) ||
      normalizeSubscriptionAccountKey(vm?.codex?.chatgpt_account_id) ||
      normalizeSubscriptionAccountKey(codex?.email) ||
      normalizeSubscriptionAccountKey(vm?.codex?.email) ||
      normalizeSubscriptionAccountKey(vm?.email)
    )
  }
  return (
    normalizeSubscriptionAccountKey(vm?.claude?.account_uuid) ||
    normalizeSubscriptionAccountKey(vm?.claude?.email) ||
    normalizeSubscriptionAccountKey(vm?.email)
  )
}

export function summarizeVm(rawVm, projectRoot = null, routing = null) {
  const kind = normalizeVmKind(rawVm)
  const vm = kind.kind === 'codex' ? mergeVmRuntime(rawVm) : rawVm
  const tempPark = readVmTempPark(vm)
  const subscriptionProfile = kind.kind === 'codex' ? null : vm.claude?.subscription_profile
  const verifiedSubscription =
    subscriptionProfile?.account_uuid &&
    subscriptionProfile?.org_uuid &&
    subscriptionProfile.account_uuid === vm.claude.account_uuid &&
    subscriptionProfile.org_uuid === vm.claude.org_uuid
      ? {
          subscription_type: subscriptionProfile.subscription_type,
          rate_limit_tier: subscriptionProfile.rate_limit_tier,
          seat_tier: subscriptionProfile.seat_tier,
        }
      : null
  const codex = kind.kind === 'codex' ? summarizeCodexSlot(projectRoot, vm) : null
  const quota = codex?.usage?.quota || {}
  const globalOpenAI = normalizeOpenAIQuotaPolicy(routing?.codex?.quota)
  const openAIPolicy = kind.kind === 'codex' ? effectiveOpenAIPolicy(vm, globalOpenAI) : null
  const quotaGate = kind.kind === 'codex' ? evaluateCodexQuotaSchedule(vm, Date.now(), globalOpenAI) : null
  const oauthSubscriptionUntil = kind.kind === 'codex' ? codex?.chatgpt_subscription_active_until || null : null
  const effectiveSubscription = resolveEffectiveSubscriptionExpiry({
    manualAt: vm.subscription_expires_at,
    manualAccount: vm.subscription_expires_account,
    currentAccount: vmSubscriptionAccountKey(vm, codex),
    oauthAt: oauthSubscriptionUntil,
  })
  return {
    id: vm.id,
    name: vm.name,
    slot_code: typeof vm.slot_code === 'string' && vm.slot_code.trim() ? vm.slot_code.trim() : null,
    slot_seq: Number.isInteger(vm.slot_seq) && vm.slot_seq >= 1 ? vm.slot_seq : null,
    status: vm.status || 'unknown',
    kernel: vm.kernel || null,
    runtime_type: runtimeKind(vm),
    migration_pending: ['running', 'needs_attention'].includes(vm.slot_migration?.status),
    machine: vm.machine && typeof vm.machine === 'object' ? { ...vm.machine } : null,
    inference_engine: vm.inference_engine || null,
    persona_preset: vm.persona_preset || null,
    prompt_mask_override: vm.prompt_mask_override || null,
    dataplane: vm.dataplane || null,
    crag_kernel_version: vm.crag_kernel_version || null,
    ...(vm.shm_profile ? { shm_profile: vm.shm_profile } : {}),
    ...(typeof vm.native_multisession === 'boolean' ? { native_multisession: vm.native_multisession } : {}),
    ...(vm.native_multisession_memory ? { native_multisession_memory: vm.native_multisession_memory } : {}),
    kernel_installation: vm.kernel_installation
      ? {
          kernel: vm.kernel_installation.kernel,
          version: vm.kernel_installation.version ?? null,
          ...(vm.kernel_installation.payload_tag ? { payload_tag: vm.kernel_installation.payload_tag } : {}),
          ...(Array.isArray(vm.kernel_installation.capabilities) && vm.kernel_installation.capabilities.length
            ? { capabilities: [...vm.kernel_installation.capabilities] }
            : {}),
          ...(Number.isInteger(vm.kernel_installation.kernel_generation)
            ? { kernel_generation: vm.kernel_installation.kernel_generation }
            : {}),
          ...(vm.kernel_installation.transport ? { transport: vm.kernel_installation.transport } : {}),
          installed_at: vm.kernel_installation.installed_at,
        }
      : null,
    seed_policy: vm.seed_policy && typeof vm.seed_policy === 'object' ? { ...vm.seed_policy } : null,
    region: vm.region || vm.zone || null,
    node_id: vm.node_id || null,
    note: vm.note || null,
    platform: kind.platform,
    family: kind.family,
    codex_kernel: kind.kind === 'codex',
    email: kind.kind === 'codex' ? codex?.email || vm.email || null : vm.claude?.email || vm.email || null,
    account_uuid: kind.kind === 'codex' ? null : vm.claude?.account_uuid || null,
    org_uuid: kind.kind === 'codex' ? codex?.chatgpt_account_id || null : vm.claude?.org_uuid || null,
    has_token: kind.kind === 'codex' ? !!codex?.has_token : hasAccessPresence(vm.claude),
    expires_at: kind.kind === 'codex' ? codex?.expires_at || null : vm.claude?.expires_at || null,
    refreshed_at:
      kind.kind === 'codex' ? vm.codex?.usage?.snapshot?.updated_at || null : vm.claude?.refreshed_at || null,
    oauth_source: kind.kind === 'codex' ? 'codex-credentials' : vm.claude?.source || null,
    oauth_registration:
      kind.kind !== 'codex' &&
      (vm.claude?.oauth_registration === 'console' ||
        (!vm.claude?.oauth_registration && ['claude-setup-token', 'oauth-setup-token'].includes(vm.claude?.source)))
        ? 'console'
        : 'oauth',
    credential_mode: kind.kind === 'codex' ? 'oauth' : vm.claude?.mode || 'oauth',
    can_claude_reset: canClaudeResetCredits(vm, {
      hasToken: kind.kind === 'codex' ? !!codex?.has_token : hasAccessPresence(vm.claude),
    }),
    auth_scheme: kind.kind === 'codex' ? null : vm.claude?.auth_scheme || null,
    account_tier_source: kind.kind === 'codex' ? null : vm.claude?.account_tier_source || null,
    has_refresh: kind.kind === 'codex' ? !!codex?.has_refresh : hasRefreshPresence(vm.claude),
    // codex 槽同样透出刷票失败（oauth_revoked / refresh_rejected），面板不再一律显示健康。
    refresh_error:
      kind.kind === 'codex'
        ? codex?.refresh_error || vm.codex?.refresh_error || vm.refresh_error || null
        : vm.claude?.refresh_error || null,
    account_tier:
      kind.kind === 'codex' ? 'codex' : vm.claude?.account_tier || (hasAccessPresence(vm.claude) ? 'pro' : null),
    subscription_type: kind.kind === 'codex' ? null : normalizeSubscriptionType(vm.claude?.subscription_type),
    verified_subscription: verifiedSubscription,
    rate_limit_tier: kind.kind === 'codex' ? null : vm.claude?.rate_limit_tier || null,
    has_session_key: false,
    max_concurrency: kind.kind === 'codex' ? openAIPolicy.max_concurrency : (vm.policy?.maxConcurrency ?? 2),
    max_concurrency_override:
      kind.kind === 'codex' ? openAIPolicy.concurrency_override : vm.policy?.concurrencyOverride === true,
    max_rpm: kind.kind === 'codex' ? openAIPolicy.max_rpm : (vm.policy?.maxRpm ?? 0),
    max_rpm_override: kind.kind === 'codex' ? openAIPolicy.rpm_override : vm.policy?.rpmOverride === true,
    max_sessions: kind.kind === 'codex' ? openAIPolicy.max_sessions : null,
    max_sessions_override: kind.kind === 'codex' ? openAIPolicy.sessions_override : false,
    session_slots: kind.kind === 'codex' ? null : (vm.policy?.sessionSlots ?? null),
    session_slots_override: kind.kind === 'codex' ? false : vm.policy?.sessionSlotsOverride === true,
    max_primary_sessions: kind.kind === 'codex' ? null : (vm.policy?.maxPrimarySessions ?? null),
    max_primary_sessions_override: kind.kind === 'codex' ? false : vm.policy?.maxPrimarySessionsOverride === true,
    max_subagents_per_session: kind.kind === 'codex' ? null : (vm.policy?.maxSubagentsPerSession ?? null),
    max_subagents_per_session_override:
      kind.kind === 'codex' ? false : vm.policy?.maxSubagentsPerSessionOverride === true,
    scheduling_inherited:
      kind.kind === 'codex'
        ? {
            max_concurrency: globalOpenAI.max_concurrency,
            max_rpm: globalOpenAI.max_rpm,
            max_sessions: globalOpenAI.max_sessions,
            session_slots: null,
          }
        : null,
    quota_override: kind.kind === 'codex' ? codexWindowOverride(vm) : vmQuotaOverrideOf(vm),
    allowed_models:
      Array.isArray(vm.policy?.allowed_models) && vm.policy.allowed_models.length
        ? vm.policy.allowed_models.map((id) => String(id || '').trim()).filter(Boolean)
        : null,
    weight: vm.policy?.weight ?? 10,
    schedule_level_manual: manualScheduleLevelOf(vm),
    active_hours: activeHoursOf(vm),
    timezone: vm.timezone || null,
    timezone_source: vm.timezone_source || 'auto',
    locale: vm.locale || null,
    proxy: vm.proxy ? { ...vm.proxy, password: vm.proxy.password ? '***' : (vm.proxy.password ?? null) } : null,
    claude_code_version: vm.claude_code_version || null,
    stats: vm.stats && typeof vm.stats === 'object' ? { ...vm.stats } : {},
    fingerprint: vm.fingerprint && typeof vm.fingerprint === 'object' ? { ...vm.fingerprint } : null,
    ...(kind.kind !== 'codex' && vm.machine_profile
      ? { machine_profile: toPublicSlotMachineProfile(vm.machine_profile) }
      : {}),
    schedulable: vm.schedulable !== false,
    schedule_manual: vm.schedule_manual === true,
    schedule_disabled_reason: vm.schedule_disabled_reason || null,
    schedule_off: vm.schedule_off === true,
    unschedulable:
      vm.unschedulable && typeof vm.unschedulable === 'object' ? { ...vm.unschedulable } : vm.unschedulable || null,
    schedule_hold:
      vm.schedule_hold && typeof vm.schedule_hold === 'object' ? { ...vm.schedule_hold } : vm.schedule_hold || null,
    auto_stop: summarizeAutoStop(vm.auto_stop),
    lifecycle: lifecycleView(vm),
    temp_unschedulable_until: tempPark.until,
    temp_unschedulable_reason: tempPark.reason,
    owner_user_id: normalizeOwnerId(vm.owner_user_id),
    origin: vmOriginOf(vm),
    proxy_id: vm.proxy?.id || null,
    proxy_cli_enabled: !!vm.proxy_cli_enabled,
    created_at: vm.created_at || null,
    runtime: vm.runtime && typeof vm.runtime === 'object' ? { ...vm.runtime } : null,
    ip: vm.runtime?.ip || null,
    pid: vm.runtime?.pid || null,
    container: vm.runtime?.container || null,
    utilization_5h: quota.utilization_5h ?? null,
    utilization_7d: quota.utilization_7d ?? null,
    reset_5h: quota.reset_5h ?? null,
    reset_7d: quota.reset_7d ?? null,
    status_5h: quota.status_5h ?? null,
    status_7d: quota.status_7d ?? null,
    codex_usage: codex?.usage || null,
    quota_policy:
      kind.kind === 'codex'
        ? {
            ...globalOpenAI,
            ...openAIPolicy,
            reason: quotaGate?.reason || null,
            restricted_until: quotaGate?.until || null,
          }
        : null,
    reset_credits:
      codex?.reset_credits && typeof codex.reset_credits === 'object'
        ? { ...codex.reset_credits }
        : codex?.reset_credits || null,
    codex_credits: codex?.credits && typeof codex.credits === 'object' ? { ...codex.credits } : codex?.credits || null,
    plan_type: codex?.plan_type || null,
    chatgpt_subscription_active_until: oauthSubscriptionUntil,
    subscription_expires_at: effectiveSubscription.subscription_expires_at,
    subscription_expires_source: effectiveSubscription.subscription_expires_source,
    chatgpt_plan_type: kind.kind === 'codex' ? codex?.chatgpt_plan_type || null : null,
    claude_reset_credits:
      kind.kind === 'codex'
        ? null
        : vm.claude_reset_credits && typeof vm.claude_reset_credits === 'object'
          ? { ...vm.claude_reset_credits }
          : vm.claude_reset_credits || null,
  }
}

export function getActiveVmId(projectRoot) {
  try {
    const a = readJsonCached(path.join(projectRoot, 'vms', 'active.json'))
    return a?.active_vm ?? null
  } catch {
    return null
  }
}

export function persistVmSubscription(projectRoot, vmId, profile, { accountUuid = null, orgUuid = null } = {}) {
  const identity = flattenOauthIdentity(profile)
  if (!identity.subscription_type && !identity.email && !identity.account_uuid && !identity.org_uuid) return null
  let matched = true
  const vm = patchVmRecord(projectRoot, vmId, (rec) => {
    rec.claude = rec.claude || {}
    // A profile request may finish after an operator replaces the slot's account.
    if (accountUuid && rec.claude.account_uuid !== accountUuid) {
      matched = false
      return false
    }
    if (orgUuid && rec.claude.org_uuid !== orgUuid) {
      matched = false
      return false
    }
    if (identity.account_uuid && rec.claude.account_uuid && rec.claude.account_uuid !== identity.account_uuid) {
      matched = false
      return false
    }
    let changed = false
    if (identity.subscription_type) {
      rec.claude.subscription_type = identity.subscription_type
      rec.claude.rate_limit_tier = identity.rate_limit_tier
      changed = true
    }
    if (identity.email && rec.claude.email !== identity.email) {
      rec.claude.email = identity.email
      changed = true
    }
    if (identity.account_uuid && !rec.claude.account_uuid) {
      rec.claude.account_uuid = identity.account_uuid
      changed = true
    }
    if (identity.org_uuid && !rec.claude.org_uuid) {
      rec.claude.org_uuid = identity.org_uuid
      changed = true
    }
    if (!changed) return false
  })
  return matched ? vm : null
}

/** Persist a confirmed profile for the slot's current account and organization. */
export function persistVmSubscriptionProfile(projectRoot, vmId, profile) {
  if (!profile?.account_uuid || !profile.org_uuid || !Number.isSafeInteger(profile.observed_at)) return null
  const { account_uuid, org_uuid, rate_limit_tier, seat_tier, observed_at } = profile
  const subscription_type = normalizeSubscriptionType(profile.subscription_type)
  if (!subscription_type) return null
  let saved = null
  patchVmRecord(projectRoot, vmId, (vm) => {
    const claude = vm.claude
    if (claude?.account_uuid !== account_uuid || claude?.org_uuid !== org_uuid) return false
    const previous = claude.subscription_profile
    if (
      previous?.account_uuid === account_uuid &&
      previous?.org_uuid === org_uuid &&
      previous.observed_at >= observed_at
    ) {
      return false
    }
    saved = { account_uuid, org_uuid, subscription_type, rate_limit_tier, seat_tier, observed_at }
    claude.subscription_profile = saved
  })
  return saved
}

export function persistAccountTier(projectRoot, vmId, tier, { source = null } = {}) {
  const key = String(tier || '').toLowerCase()
  if (key !== 'pro' && key !== 'max') return null
  return patchVmRecord(projectRoot, vmId, (vm) => {
    vm.claude = vm.claude || {}
    if (vm.claude.account_tier_source === 'profile' && source !== 'profile' && source !== 'usage') return false
    if (source === 'profile' || source === 'usage') {
      ensureSlotSubscriptionType(path.join(projectRoot, 'vms', vmId, 'cli-home'), key, { source })
    }
    const hasMachine = vm.machine && typeof vm.machine === 'object'
    const currentDisk = Number.isInteger(vm.machine?.disk_gb) ? vm.machine.disk_gb : 0
    const diskNeedsBump =
      key === 'max' && (hasMachine || vm.runtime?.type === 'kvm') && currentDisk < VM_DISK_GB_MAX_TIER
    if (vm.claude.account_tier === key && (vm.claude.account_tier_source || null) === source && !diskNeedsBump) {
      return false
    }
    vm.claude.account_tier = key
    vm.claude.account_tier_source = source
    if (diskNeedsBump) {
      vm.machine = { ...(hasMachine ? vm.machine : {}), disk_gb: VM_DISK_GB_MAX_TIER }
    }
  })
}

/**
 * Merge live `x-codex-*` headers (and optional park-until) into vm.codex.
 * Cluster 5H/7D meters read this via summarizeCodexSlot -> usage.quota.
 */
export function persistCodexUsage(
  projectRoot,
  vmId,
  { headers, extra, limitedUntil, quotaExceeded = false, now = Date.now(), policy = null } = {},
) {
  if (!projectRoot || !vmId) return null
  const file = path.join(projectRoot, 'vms', `${vmId}.json`)
  if (!fs.existsSync(file)) return null
  const store = getActiveCodexRuntimeStore()
  const bypassVmJson = Boolean(store?.shouldBypassVmJsonHotWrite?.())
  let vm
  if (store) {
    const baseVm = readJsonCached(file)
    if (!baseVm || typeof baseVm !== 'object') return null
    vm = structuredClone(store.mergeVm(baseVm))
  } else {
    vm = JSON.parse(fs.readFileSync(file, 'utf8'))
  }
  vm.codex = { ...(vm.codex || {}) }
  const fromHeaders = extraFromCodexHeaders(headers || {}, now)
  const cached = { ...(vm.codex.extra || {}) }
  if (quotaExceeded) {
    // The error proves exhaustion, not which window or its percentage. Drop
    // cached below-cap readings (including aliases) instead of inventing 100%.
    // Keep known caps so a headerless error cannot release an existing limit.
    // Fresh response measurements below are authoritative, even below 100%.
    for (const role of ['primary', 'secondary', '5h', '7d']) {
      const key = `codex_${role}_used_percent`
      if (Object.hasOwn(cached, key) && !(Number(cached[key]) >= 100)) cached[key] = null
    }
  }
  const merged = { ...cached, ...(fromHeaders || {}), ...(extra || {}) }
  if (limitedUntil) {
    merged.codex_limited_until = new Date(limitedUntil).toISOString()
    // The refusal outranks any credits reading until a newer one arrives.
    delete vm.codex.credits
  } else {
    const credits = codexCreditsFromHeaders(headers || {}, now)
    if (credits) vm.codex.credits = credits
    const parked = codexQuotaPark({ ...merged, codex_limited_until: null }, now, {
      waiveWindowCaps: hasSpendableCodexCredits(vm, now),
    })
    if (parked.limited) merged.codex_limited_until = new Date(parked.until).toISOString()
    else delete merged.codex_limited_until
  }
  vm.codex.extra = merged
  vm.codex.usage = buildCodexUsageView(extraToCodexSnapshot(merged))
  const q = vm.codex.usage.quota || {}
  vm.codex.window_history = rollWindowHistory(
    vm.codex.window_history,
    {
      '5h': { utilization: q.utilization_5h, reset: q.reset_5h },
      '7d': { utilization: q.utilization_7d, reset: q.reset_7d },
    },
    now,
  )
  vm.updated_at = new Date(now).toISOString()
  if (bypassVmJson) {
    store.noteVmJsonWriteAvoided(1)
    store.put(vmId, buildCodexRuntimeFromVm(vm, { now }), {
      critical: Boolean(limitedUntil || quotaExceeded),
      now,
    })
  } else {
    atomicWriteJson(file, vm, { mode: 0o600 })
    if (store) {
      store.put(vmId, buildCodexRuntimeFromVm(vm, { now }), {
        critical: Boolean(limitedUntil || quotaExceeded),
        now,
      })
    }
  }
  syncCodexQuotaSchedule(projectRoot, vm, { now, policy })
  return getVm(projectRoot, vmId) || (store ? store.mergeVm(vm) : vm)
}

/**
 * Extra 5h/7d restriction, same contract as PoolScheduler.syncQuotaSchedule.
 * Never flips the operator switch and never writes shadow `temp_unschedulable_*`
 * for quota restrictions (Rust scheduler owns soft quota gating from raw
 * `quota_util_5h_pct` / `quota_util_7d_pct` telemetry). Any legacy quota-off or
 * quota `temp_unschedulable_*` shadow park is healed in place.
 */
export function syncCodexQuotaSchedule(projectRoot, vm, { now = Date.now(), policy = null } = {}) {
  if (!projectRoot || !vm?.id) return { action: 'keep', reason: null }
  const store = getActiveCodexRuntimeStore()
  const bypassVmJson = Boolean(store?.shouldBypassVmJsonHotWrite?.())
  const effectiveVm = store ? store.mergeVm(vm) : vm
  const ev = evaluateCodexQuotaSchedule(effectiveVm, now, policy)
  const file = path.join(projectRoot, 'vms', `${vm.id}.json`)
  const leftover = isLeftoverQuotaScheduleOff(effectiveVm)
  const clearLegacyQuotaPark = () => {
    const existingReason = readVmTempPark(effectiveVm, { now }).reason || ''
    const hasLegacyQuotaPark =
      isQuotaParkReason(existingReason) ||
      isQuotaParkReason(vm?.temp_unschedulable_reason) ||
      isQuotaParkReason(vm?.claude?.temp_unschedulable_reason)
    if (!hasLegacyQuotaPark) return
    if (bypassVmJson) {
      store.noteVmJsonWriteAvoided(1)
      store.patch(
        vm.id,
        effectiveVm,
        (draft) => {
          draft.temp_unschedulable_until_ms = null
          draft.temp_unschedulable_reason = null
        },
        { critical: true, now },
      )
      clearVmTempPark(vm)
    } else {
      const next = clearVmQuotaRestriction(file)
      if (next) {
        vm.claude = next.claude
        delete vm.temp_unschedulable_until
        delete vm.temp_unschedulable_reason
        if (store) {
          store.patch(
            vm.id,
            next,
            (draft) => {
              draft.temp_unschedulable_until_ms = Number(next.temp_unschedulable_until) || null
              draft.temp_unschedulable_reason = next.temp_unschedulable_reason || null
            },
            { critical: true, now },
          )
        }
      }
    }
  }
  if (ev.action === 'restrict' || ev.action === 'restore') {
    clearLegacyQuotaPark()
    if (leftover) {
      migrateVmSchedule(projectRoot, vm.id)
      vm.schedulable = true
      vm.schedule_disabled_reason = null
    }
    return { ...ev, action: leftover ? 'restore' : 'restrict' }
  }
  if (ev.action === 'clear' || ev.action === 'enable') {
    clearLegacyQuotaPark()
    if (leftover || ev.action === 'enable') {
      migrateVmSchedule(projectRoot, vm.id)
      vm.schedulable = true
      vm.schedule_disabled_reason = null
      return { ...ev, action: 'enable' }
    }
    return { ...ev, action: 'clear' }
  }
  if (leftover) {
    migrateVmSchedule(projectRoot, vm.id)
    vm.schedulable = true
    vm.schedule_disabled_reason = null
    return { action: 'enable', reason: null }
  }
  return ev
}

export function persistAllowedModels(projectRoot, vmId, models) {
  const next = Array.isArray(models) ? [...new Set(models.map((id) => String(id || '').trim()).filter(Boolean))] : []
  return patchVmRecord(projectRoot, vmId, (vm) => {
    vm.policy = { ...(vm.policy || {}) }
    if (!next.length) delete vm.policy.allowed_models
    else vm.policy.allowed_models = next
  })
}

/** Reload can recreate the container (new id, new exit network); the record must follow. Re-reads so other fields are not clobbered. */
export function persistVmRuntime(projectRoot, vmId, runtime) {
  if (!runtime) return null
  return patchVmRecord(projectRoot, vmId, { runtime })
}

export function persistVmSessionSlots(projectRoot, vmId, value, { override = true } = {}) {
  return patchVmRecord(projectRoot, vmId, (vm) => {
    vm.policy = {
      ...(vm.policy || {}),
      sessionSlots: value,
      sessionSlotsOverride: override,
    }
  })
}

export function persistVmMaxSessions(projectRoot, vmId, value, { override = true } = {}) {
  return patchVmRecord(projectRoot, vmId, (vm) => {
    if (typeof value !== 'number' || !Number.isFinite(value) || !Number.isInteger(value) || value < 0 || value > 256) {
      throw new TypeError('max_sessions must be an integer between 0 and 256')
    }
    vm.policy = {
      ...(vm.policy || {}),
      maxSessions: value,
      sessionsOverride: override,
    }
  })
}

/** `override` is a parsed `quota_override` (null clears it, the slot follows global quota again). */
export function persistVmQuotaOverride(projectRoot, vmId, override) {
  return patchVmRecord(projectRoot, vmId, (vm) => {
    vm.policy = { ...(vm.policy || {}) }
    if (override) vm.policy.quota = override
    else delete vm.policy.quota
  })
}

/** `value` is a parsed `active_hours` window (null clears it: the slot runs 24h). */
export function persistVmActiveHours(projectRoot, vmId, value) {
  const parsed = parseActiveHoursInput(value)
  if (!parsed.ok) throw new TypeError(parsed.error)
  return patchVmRecord(projectRoot, vmId, (vm) => {
    vm.policy = { ...(vm.policy || {}) }
    if (parsed.value == null) delete vm.policy.active_hours
    else vm.policy.active_hours = parsed.value
  })
}

export function persistVmScheduleLevel(projectRoot, vmId, value) {
  const parsed = parseScheduleLevelInput(value)
  if (!parsed.ok) throw new TypeError(parsed.error)
  return patchVmRecord(projectRoot, vmId, (vm) => {
    vm.policy = { ...(vm.policy || {}) }
    if (parsed.value == null) delete vm.policy.priority
    else vm.policy.priority = parsed.value
  })
}

function applySlotEnginePatch(vm, patch = {}) {
  if (Object.prototype.hasOwnProperty.call(patch, 'inference_engine')) {
    if (patch.inference_engine) vm.inference_engine = patch.inference_engine
    else delete vm.inference_engine
  }
  if (Object.prototype.hasOwnProperty.call(patch, 'persona_preset')) {
    if (patch.persona_preset) vm.persona_preset = patch.persona_preset
    else delete vm.persona_preset
  }
  if (Object.prototype.hasOwnProperty.call(patch, 'prompt_mask_override')) {
    if (patch.prompt_mask_override) vm.prompt_mask_override = patch.prompt_mask_override
    else delete vm.prompt_mask_override
  }
  if (Object.prototype.hasOwnProperty.call(patch, 'dataplane')) {
    if (patch.dataplane) vm.dataplane = patch.dataplane
    else delete vm.dataplane
  }
  if (Object.prototype.hasOwnProperty.call(patch, 'crag_kernel_version')) {
    if (patch.crag_kernel_version) vm.crag_kernel_version = patch.crag_kernel_version
    else delete vm.crag_kernel_version
  }
  if (Object.prototype.hasOwnProperty.call(patch, 'shm_profile')) {
    if (patch.shm_profile) vm.shm_profile = patch.shm_profile
    else delete vm.shm_profile
  }
}

export function persistSlotEnginePolicy(projectRoot, vmId, patch = {}) {
  return patchVmRecord(projectRoot, vmId, (vm) => {
    applySlotEnginePatch(vm, patch)
  })
}
export function setActiveVm(projectRoot, id) {
  const file = path.join(projectRoot, 'vms', 'active.json')
  atomicWriteJson(file, { active_vm: id, updated_at: new Date().toISOString() })
}

/** Drop the active pointer. Used when the last slot is deleted. */
export function clearActiveVm(projectRoot) {
  const file = path.join(projectRoot, 'vms', 'active.json')
  try {
    fs.unlinkSync(file)
  } catch (error) {
    if (error.code !== 'ENOENT') throw error
  }
  invalidateReadCache(file)
}

/** Statuses that mean the slot is actually down — not a soft UI pause. */
const HARD_UNAVAILABLE = new Set(['stopped', 'dead', 'error', 'disabled'])

export function vmHasClaudeCredential(vm) {
  return hasCredentialPresence(vm?.claude)
}

/**
 * Credential presence for whichever platform the slot actually runs.
 *
 * A GPT/Codex slot keeps its OAuth in `codex-credentials.json`; `vm.claude` only
 * holds a stub (`refresh_error: 'credential_required'`). Probing the Claude bag
 * therefore reports "no credential" for a perfectly healthy GPT seat, so every
 * caller that parks what looks credential-less (slot start, proxy reload, proxy
 * re-enable) silently drops the whole GPT pool as `no_credential`.
 */
export function vmHasSchedulableCredential(vm, projectRoot = null) {
  if (!vm) return false
  if (!isCodexVm(vm)) {
    if (!vmHasClaudeCredential(vm)) return false
    // An expired access token with a recorded refresh failure is not a live
    // credential: the worker cannot rotate it, every hop will answer 401.
    const expMs = expiresAtToMs(vm.claude?.expires_at)
    if (expMs && expMs > Date.now()) return true
    return !isCredentialRefreshFailed({ vm, now: Date.now() })
  }
  const codex = summarizeCodexSlot(projectRoot, vm)
  return !!(codex?.has_token || codex?.has_refresh)
}

/**
 * Soft `paused` is only a UI mark written by setVmSchedulable(false).
 * If schedulable is back on, the account must remain selectable.
 * Empty inventory slots (no Claude token) stay out of the pool.
 */
export function isVmScheduleReady(vm, { allowMissingCredential = false } = {}) {
  if (!vm) return false
  if (vm.schedulable === false && !isLeftoverQuotaScheduleOff(vm)) return false
  if (!allowMissingCredential && !vmHasClaudeCredential(vm)) return false
  const status = String(vm.status || '').toLowerCase()
  if (HARD_UNAVAILABLE.has(status)) return false
  return true
}

/** Re-read vm.json, apply a schedule mutation, write. Returns the summary, or null when absent. */
function writeSchedule(projectRoot, id, mutate) {
  const file = path.join(projectRoot, 'vms', `${id}.json`)
  if (!fs.existsSync(file)) return null
  const vm = JSON.parse(fs.readFileSync(file, 'utf8'))
  migrateScheduleRecord(vm)
  if (mutate(vm) === false) return summarizeVm(vm)
  atomicWriteJson(file, vm, { mode: 0o600 })
  return summarizeVm(vm)
}

/** 调度关 / 调度开 by the operator. Turning on also clears 不可调度. */
export function setScheduleOff(
  projectRoot,
  id,
  off,
  { reason = null, preserveStatus = true, lifecycleTracker = null, actor = null } = {},
) {
  let cancelledStop = null
  let snapshotVm = null
  const summary = writeSchedule(projectRoot, id, (vm) => {
    const prevAutoStop = sanitizeAutoStop(vm.auto_stop)
    const res = applyScheduleOff(vm, off, { reason, preserveStatus })
    if (res !== false && !off && prevAutoStop?.state === 'pending' && vm.auto_stop?.state !== 'pending') {
      cancelledStop = prevAutoStop
      snapshotVm = vm
    }
    return res
  })
  if (cancelledStop && snapshotVm) {
    const tracker = lifecycleTracker || activeVmLifecycleTracker
    const provider = isCodexVm(snapshotVm) ? 'openai' : 'anthropic'
    try {
      tracker?.recordEvent?.({
        slotId: snapshotVm.id || id,
        provider,
        slotCode: snapshotVm.slot_code || null,
        email: vmEmailForLifecycle(snapshotVm),
        ownerUserId: normalizeOwnerId(snapshotVm.owner_user_id),
        eventType: 'auto_close_cancelled',
        reason: 'schedule_reopened',
        detail: cancelledStop.reason,
        actor: actor || 'operator',
        meta: {
          death_reason: cancelledStop.reason,
          detected_at: cancelledStop.detected_at,
          previous_due_at: cancelledStop.due_at,
        },
        idempotencyKey: `auto_close_cancelled:${snapshotVm.id || id}:${cancelledStop.detected_at}:schedule_reopened`,
      })
    } catch {}
  }
  return summary
}

/** A deterministic failure: the slot stays out until an operator action clears it. */
export function markUnschedulable(
  projectRoot,
  id,
  reason,
  detail = null,
  { lifecycleTracker = null, deadSlotReapConfig = null, actor = 'system', skipLifecycle = false } = {},
) {
  let terminalMeta = null
  const summary = writeSchedule(projectRoot, id, (vm) => {
    const provider = isCodexVm(vm) ? 'openai' : 'anthropic'
    const normalizedReason = normalizeDeathReason(provider, reason)
    const isTerminal = isTerminalAccountDeathReason(provider, normalizedReason)
    const alreadySame = vm.unschedulable?.reason === reason && !detail

    let changed = false
    if (!alreadySame) {
      applyUnschedulable(vm, reason, detail)
      changed = true
    }

    let newlyArmed = false
    let armedStop = null
    if (isTerminal) {
      const reapCfg = normalizeDeadSlotReapConfig(deadSlotReapConfig ?? activeDeadSlotReapConfigGetter?.() ?? {})
      const isHardDown = HARD_UNAVAILABLE.has(String(vm.status || '').toLowerCase())
      if (reapCfg.enabled && !isHardDown) {
        const existingStop = sanitizeAutoStop(vm.auto_stop)
        const nextStop = applyAutoStopPending(existingStop, {
          reason: normalizedReason,
          detail: detailTextOf(detail),
          delaySec: reapCfg.delay_sec,
          unschedulableAt: vm.unschedulable?.at || null,
        })
        const unchanged =
          nextStop.state !== 'pending' ||
          (existingStop?.state === 'pending' &&
            existingStop.detected_at === nextStop.detected_at &&
            existingStop.due_at === nextStop.due_at)
        if (!unchanged) {
          vm.auto_stop = nextStop
          newlyArmed = true
          armedStop = nextStop
          changed = true
        }
      }
      terminalMeta = {
        slotId: vm.id || id,
        provider,
        normalizedReason,
        endDetail: detailTextOf(detail),
        slotCode: vm.slot_code || null,
        email: vmEmailForLifecycle(vm),
        ownerUserId: normalizeOwnerId(vm.owner_user_id),
        newlyArmed,
        armedStop,
      }
    }

    if (!changed) return false
  })

  if (summary && terminalMeta && !skipLifecycle) {
    const tracker = lifecycleTracker || activeVmLifecycleTracker
    if (tracker) {
      const endStatus = deathLifecycleStatusOf(terminalMeta.provider, terminalMeta.normalizedReason)
      if (endStatus) {
        try {
          tracker.onCredentialEnded?.({
            slotId: terminalMeta.slotId,
            provider: terminalMeta.provider,
            status: endStatus,
            reason: terminalMeta.normalizedReason,
            endDetail: terminalMeta.endDetail,
            actor: actor || 'system',
          })
        } catch {}
      }
      if (terminalMeta.newlyArmed && terminalMeta.armedStop) {
        try {
          tracker.recordEvent?.({
            slotId: terminalMeta.slotId,
            provider: terminalMeta.provider,
            slotCode: terminalMeta.slotCode,
            email: terminalMeta.email,
            ownerUserId: terminalMeta.ownerUserId,
            eventType: 'auto_close_scheduled',
            reason: terminalMeta.normalizedReason,
            detail: terminalMeta.endDetail,
            actor: actor || 'system',
            meta: {
              detected_at: terminalMeta.armedStop.detected_at,
              due_at: terminalMeta.armedStop.due_at,
              delay_sec: terminalMeta.armedStop.delay_sec,
            },
            idempotencyKey: `auto_close_scheduled:${terminalMeta.slotId}:${terminalMeta.armedStop.detected_at}:${terminalMeta.normalizedReason}`,
          })
        } catch {}
      }
    }
  }
  return summary
}

/** Rewrite one record onto the four-state fields (drops a leftover quota-off). */
export function migrateVmSchedule(projectRoot, id) {
  return writeSchedule(projectRoot, id, () => {})
}

/** `by` must be an operator action (see CLEAR_BY); background paths may not call this. */
export function clearUnschedulable(projectRoot, id, { by, only = null, lifecycleTracker = null, actor = null } = {}) {
  let cancelledStop = null
  let snapshotVm = null
  const summary = writeSchedule(projectRoot, id, (vm) => {
    const prevAutoStop = sanitizeAutoStop(vm.auto_stop)
    if (!vm.unschedulable) {
      if (by === 'credential_import' && vm.auto_stop) {
        delete vm.auto_stop
        if (prevAutoStop?.state === 'pending') {
          cancelledStop = prevAutoStop
          snapshotVm = vm
        }
        return
      }
      return false
    }
    if (only && !only.includes(vm.unschedulable.reason)) return false
    applyClearUnschedulable(vm, { by })
    if (by === 'credential_import' && vm.auto_stop) {
      delete vm.auto_stop
    }
    if (prevAutoStop?.state === 'pending' && vm.auto_stop?.state !== 'pending') {
      cancelledStop = prevAutoStop
      snapshotVm = vm
    }
  })
  if (cancelledStop && snapshotVm) {
    const tracker = lifecycleTracker || activeVmLifecycleTracker
    const provider = isCodexVm(snapshotVm) ? 'openai' : 'anthropic'
    const cancelReason = by || 'recovered'
    try {
      tracker?.recordEvent?.({
        slotId: snapshotVm.id || id,
        provider,
        slotCode: snapshotVm.slot_code || null,
        email: vmEmailForLifecycle(snapshotVm),
        ownerUserId: normalizeOwnerId(snapshotVm.owner_user_id),
        eventType: 'auto_close_cancelled',
        reason: cancelReason,
        detail: cancelledStop.reason,
        actor: actor || (by === 'operator' || by === 'credential_import' ? 'operator' : 'system'),
        meta: {
          death_reason: cancelledStop.reason,
          detected_at: cancelledStop.detected_at,
          previous_due_at: cancelledStop.due_at,
        },
        idempotencyKey: `auto_close_cancelled:${snapshotVm.id || id}:${cancelledStop.detected_at}:${cancelReason}`,
      })
    } catch {}
  }
  return summary
}

export function setScheduleHold(projectRoot, id, reason, detail = null) {
  return writeSchedule(projectRoot, id, (vm) => applyHold(vm, reason, detail))
}

/**
 * `at` pins the exact hold the caller inspected: a caller that decided on a
 * slow check (docker inspect) must not lift a hold a newer writer replaced
 * with the same tag while it was checking.
 */
export function clearScheduleHold(projectRoot, id, reason, { tag = null, at = null, guard = null } = {}) {
  return writeSchedule(projectRoot, id, (vm) => {
    if (vm.schedule_hold?.reason !== reason) return false
    if (tag != null && vm.schedule_hold.detail?.tag !== tag) return false
    if (at != null && vm.schedule_hold.at !== at) return false
    if (guard && !guard(vm)) return false
    applyClearHold(vm, reason, { tag })
  })
}

/**
 * Automatic proxy holds: probe failures, egress outages, and the legacy
 * `|proxy=` markers. `proxy_manually_disabled` is operator intent and is never
 * lifted by a probe.
 */
const AUTOMATIC_PROXY_HOLD = /^(egress_down|proxy_probe_failed)(:|$)|\|proxy=/

/**
 * Reconcile the slot's automatic proxy hold against its current binding.
 *
 * A hold carries the proxy it was written for. Re-binding the slot leaves that
 * tag pointing at a proxy the slot no longer uses, and every clearing path is
 * tag-guarded, so the slot stayed restricted forever while the panel blamed a
 * proxy that was already healthy (#1395). A tag that is not the current binding
 * therefore no longer protects the hold -- it only limits which holds a probe is
 * allowed to interpret.
 */
export function reconcileProxyScheduleHold(projectRoot, id, proxyId, failure = null) {
  return writeSchedule(projectRoot, id, (vm) => {
    if (vm.proxy?.id !== proxyId) return false
    const hold = vm.schedule_hold
    const tag = hold?.detail?.tag
    if (hold && hold.reason !== HOLD_PROXY) return false
    const manual = hold?.detail?.message === 'proxy_manually_disabled'
    if (failure != null) {
      if (manual || (tag === proxyId && hold?.detail?.message === failure)) return false
      // Retag: the hold has to describe the binding it now applies to.
      return applyHold(vm, HOLD_PROXY, { tag: proxyId, message: failure })
    }
    if (!hold || manual) return false
    // A hold tagged for another proxy (or an untagged pre-migration one) is only
    // liftable when a probe wrote it; an unrecognised message keeps its hold.
    if (tag !== proxyId && !AUTOMATIC_PROXY_HOLD.test(hold.detail?.message || '')) return false
    return applyClearHold(vm, HOLD_PROXY, { tag })
  })
}

/**
 * Lift a `slot-runtime:` maintenance hold older than minAgeMs. Only
 * withSlotMaintenance owns that tag namespace (kernel installs use their
 * operation id, migrations use `migration:`, proxies use their own reason),
 * and a live cutover always has the watchdog held off the slot — so a stale
 * hold here belongs to an operation whose process died (e.g. a control-plane
 * restart mid-cutover) and would otherwise pin a healthy slot out of
 * scheduling forever.
 */
export function clearStaleRuntimeMaintenanceHold(projectRoot, id, { tag, minAgeMs = 0, now = Date.now() } = {}) {
  if (!String(tag || '').startsWith('slot-runtime:')) return false
  let lifted = false
  writeSchedule(projectRoot, id, (vm) => {
    const hold = vm.schedule_hold
    // Pin to the exact tag the caller saw stale: a newer cutover owns a new tag.
    if (hold?.reason !== HOLD_MAINTENANCE || hold.detail?.tag !== tag) return false
    const at = Date.parse(hold.at || '') || 0
    if (at <= 0 || now - at < Math.max(0, minAgeMs)) return false
    applyClearHold(vm, HOLD_MAINTENANCE, { tag, now })
    lifted = true
  })
  return lifted
}

const LEGACY_WORKER_RELOAD = /^[a-z_]*_worker_reload$/

/**
 * Legacy entry point, kept as a router onto the four-state fields.
 * - manual: the operator switch (on also clears 不可调度).
 * - false + a deterministic reason → 不可调度; maintenance / proxy reasons → hold;
 *   'disabled' / 'stopped' → 调度关.
 * - true from automatic callers only fixes the soft paused mark: it never
 *   reopens 调度关 or 不可调度 (decision 6). Holds are cleared by their owners.
 */
export function setVmSchedulable(
  projectRoot,
  id,
  schedulable,
  reason = null,
  { preserveStatus = false, source = 'auto', detail = null } = {},
) {
  if (source === 'manual') {
    return setScheduleOff(projectRoot, id, !schedulable, { reason, preserveStatus })
  }
  return writeSchedule(projectRoot, id, (vm) => {
    if (schedulable) {
      if (preserveStatus || vm.schedulable === false) return false
      deriveScheduleFields(vm, { preserveStatus: false })
      return
    }
    const code = String(reason || 'disabled')
    if (code === 'disabled' || code === 'stopped') applyScheduleOff(vm, true, { reason: code, preserveStatus })
    else if (code === KERNEL_UPDATE_HOLD || LEGACY_WORKER_RELOAD.test(code)) {
      applyHold(vm, HOLD_MAINTENANCE, { tag: code })
    } else if (/\|proxy=/.test(code)) {
      applyHold(vm, HOLD_PROXY, { tag: /\|proxy=([^|\s]+)/.exec(code)?.[1] || null, message: code })
    } else if (code === 'slot SOCKS5 proxy is required') applyUnschedulable(vm, 'proxy_required', detail)
    else if (isUnschedulableReason(code)) applyUnschedulable(vm, code, detail)
    else applyUnschedulable(vm, 'runtime_start_failed', { message: code.slice(0, 240), ...(detail || {}) })
    if (!preserveStatus) deriveScheduleFields(vm, { preserveStatus: false })
  })
}
export const KERNEL_UPDATE_HOLD = 'kernel_update'

export function holdSchedulableSlots(project, reason = KERNEL_UPDATE_HOLD) {
  const held = []
  for (const vm of listVms(project)) {
    if (vm?.schedulable === false) continue
    const summary = setScheduleHold(project, vm.id, HOLD_MAINTENANCE, { tag: reason })
    if (summary) held.push(vm.id)
  }
  return held
}

export function resumeSchedulableSlots(project, ids, reason = KERNEL_UPDATE_HOLD) {
  const restored = []
  for (const id of ids || []) {
    const vm = getVm(project, id)
    if (!vm || !isMaintenanceHold(vm, reason)) continue
    const summary = clearScheduleHold(project, id, HOLD_MAINTENANCE, { tag: reason })
    if (summary?.schedulable !== false) restored.push(id)
  }
  return restored
}

/** True when the slot sits in a system maintenance hold with this tag (or a legacy record of it). */
export function isMaintenanceHold(vm, tag) {
  if (vm?.schedule_hold?.reason === HOLD_MAINTENANCE) return vm.schedule_hold.detail?.tag === tag
  return vm?.schedulable === false && vm?.schedule_disabled_reason === tag
}

/** One-shot boot migration onto the four-state fields. Legacy fields are kept for rollback. */
export function migrateScheduleFields(projectRoot) {
  const migrated = []
  const dir = path.join(projectRoot, 'vms')
  if (!fs.existsSync(dir)) return migrated
  let backupDir = null
  for (const name of listVmRecordFiles(dir)) {
    const file = path.join(dir, name)
    let vm
    try {
      vm = JSON.parse(fs.readFileSync(file, 'utf8'))
    } catch {
      continue
    }
    if (!vm?.id) continue
    const before = vm.schedule_disabled_reason || null
    const raw = fs.readFileSync(file)
    if (!migrateScheduleRecord(vm)) continue
    // Copy the untouched record aside once per run before the first rewrite.
    backupDir ||= path.join(projectRoot, 'backups', `schedule-migration-${Date.now()}`)
    fs.mkdirSync(backupDir, { recursive: true })
    fs.writeFileSync(path.join(backupDir, name), raw, { mode: 0o600 })
    atomicWriteJson(file, vm, { mode: 0o600 })
    migrated.push({
      id: vm.id,
      from: before,
      state: vm.schedule_off ? 'off' : vm.unschedulable ? 'unschedulable' : vm.schedule_hold ? 'hold' : 'on',
      reason: vm.unschedulable?.reason || vm.schedule_hold?.reason || null,
    })
  }
  return migrated
}

export async function waitForSlotDrain(poolScheduler, ids, { timeoutMs = 120000 } = {}) {
  const wanted = new Set((ids || []).map(String))
  const hasTotalFn = typeof poolScheduler?.totalVmInflight === 'function'
  const rt = poolScheduler?.schedulerRuntime || null
  const hasRuntimeSnap = Boolean(
    rt && (typeof rt.fetchAuthoritativeLiveSnapshot === 'function' || typeof rt.fetchLiveSnapshot === 'function'),
  )
  const localCount = () => {
    let inflight = 0
    for (const [vmId, value] of poolScheduler?.vmInflight || []) {
      if (wanted.has(String(vmId))) inflight += Number(value) || 0
    }
    return inflight
  }
  const countWithSnapshot = (liveSnap = null) => {
    if (hasTotalFn) {
      let inflight = 0
      for (const vmId of wanted) {
        inflight += Number(poolScheduler.totalVmInflight(vmId, liveSnap)) || 0
      }
      return inflight
    }
    return localCount()
  }
  const checkOnce = async () => {
    if (!hasRuntimeSnap) {
      const inflight = countWithSnapshot(null)
      return { ready: inflight === 0, inflight, reason: null }
    }
    let authSnap = null
    if (typeof rt.fetchAuthoritativeLiveSnapshot === 'function') {
      const auth = await Promise.resolve(rt.fetchAuthoritativeLiveSnapshot()).catch(() => null)
      authSnap = auth?.ok && auth.snapshot ? auth.snapshot : null
    } else {
      const snap = await Promise.resolve(rt.fetchLiveSnapshot({ force: true, allowStale: false })).catch(() => null)
      authSnap = snap && snap.ok !== false && Array.isArray(snap.nodes) ? snap : null
    }
    if (!authSnap) {
      return { ready: false, inflight: Math.max(1, localCount()), reason: 'live_snapshot_unavailable' }
    }
    const inflight = countWithSnapshot(authSnap)
    return { ready: inflight === 0, inflight, reason: null }
  }
  const deadline = Date.now() + timeoutMs
  let state = await checkOnce()
  while (!state.ready && Date.now() < deadline) {
    await new Promise((resolve) => setTimeout(resolve, 200))
    state = await checkOnce()
  }
  return {
    ok: state.ready,
    inflight: state.inflight,
    ...(state.reason ? { reason: state.reason } : {}),
  }
}

export function markKernelRestartPending(project, id, reason = 'kernel_restart_failed') {
  return patchVmRecord(project, id, { kernel_restart_pending: reason })
}

export function clearKernelRestartPending(project, id) {
  return patchVmRecord(project, id, (vm) => {
    delete vm.kernel_restart_pending
    return vm
  })
}

export function bindVmProxy(projectRoot, id, proxyInfo) {
  const vm = patchVmRecord(projectRoot, id, (rec) => {
    rec.proxy = proxyInfo
      ? {
          id: proxyInfo.id,
          host: proxyInfo.host,
          port: proxyInfo.port,
          scheme: proxyInfo.scheme || proxyInfo.kind || 'socks5',
          url: proxyInfo.url || null,
          username: proxyInfo.username || null,
          password: proxyInfo.password == null ? null : proxyInfo.password,
        }
      : null
    // Eligibility (`slotHasBoundProxy`) and CLI egress both require this flag.
    // It is not an operator toggle — it follows whether an exit is bound.
    rec.proxy_cli_enabled = hasBoundExit(rec.proxy)
  })
  if (!vm) return null
  // Re-binding changes the premise of an automatic proxy hold: the proxy it was
  // written for is no longer this slot's exit. Every clearing path is tag-guarded,
  // so without reconciling here the slot stayed restricted until the new proxy's
  // next scheduled probe -- a full probe interval, and never at all when that
  // proxy was already healthy before the probe that follows (#1395). A manual
  // hold and another subsystem's hold are preserved inside the reconcile, and a
  // new exit that turns out to be broken gets a fresh hold from its own probe.
  const reconciled = vm.proxy?.id ? reconcileProxyScheduleHold(projectRoot, id, vm.proxy.id) : null
  return reconciled || summarizeVm(vm)
}

/**
 * Copy the bound-exit pair onto an in-memory snapshot. Callers that keep a VM
 * object across `bindVmProxy` (or any other writer) must pull both fields —
 * `proxy` without `proxy_cli_enabled` is how a bound slot became ineligible.
 */
export function adoptVmProxyBinding(target, source) {
  if (!target) return target
  target.proxy = source ? (source.proxy ?? null) : null
  target.proxy_cli_enabled = hasBoundExit(target.proxy)
  return target
}

/**
 * Re-read vm.json, apply a patch of owned fields, write. Use this after another
 * writer (bind, timezone, start) so a stale snapshot cannot clobber their fields.
 */
export function patchVmRecord(projectRoot, id, patch) {
  const file = path.join(projectRoot, 'vms', `${id}.json`)
  if (!fs.existsSync(file)) return null
  const vm = JSON.parse(fs.readFileSync(file, 'utf8'))
  if (typeof patch === 'function') {
    const next = patch(vm)
    if (next === false) return vm
    if (next && typeof next === 'object' && next !== vm) Object.assign(vm, next)
  } else if (patch && typeof patch === 'object') {
    Object.assign(vm, patch)
  }
  vm.updated_at = new Date().toISOString()
  atomicWriteJson(file, vm, { mode: 0o600 })
  return vm
}

/** Panel label only. The slot id stays the creation number. */
export const VM_DISPLAY_NAME_MAX = 80

export function parseVmDisplayName(value) {
  if (typeof value !== 'string') return { ok: false, error: '名称必须是文本' }
  const name = value.trim()
  if (!name) return { ok: false, error: '名称不能为空' }
  if (/[\u0000-\u001F\u007F\u2028\u2029]/.test(name)) {
    return { ok: false, error: '名称不能包含控制字符' }
  }
  if ([...name].length > VM_DISPLAY_NAME_MAX) {
    return { ok: false, error: `名称最长 ${VM_DISPLAY_NAME_MAX} 个字符` }
  }
  return { ok: true, value: name }
}

/**
 * Heal slots whose bound exit and `proxy_cli_enabled` drifted (the #332 stale
 * write). False was never an operator switch — panel/API have no such toggle.
 */
export function repairVmProxyCliEnabled(projectRoot) {
  const repaired = []
  const dir = path.join(projectRoot, 'vms')
  if (!fs.existsSync(dir)) return repaired
  for (const name of listVmRecordFiles(dir)) {
    const file = path.join(dir, name)
    let vm
    try {
      vm = JSON.parse(fs.readFileSync(file, 'utf8'))
    } catch {
      continue
    }
    if (!vm?.id) continue
    const enabled = hasBoundExit(vm.proxy)
    if (vm.proxy_cli_enabled === enabled) continue
    vm.proxy_cli_enabled = enabled
    vm.updated_at = new Date().toISOString()
    atomicWriteJson(file, vm, { mode: 0o600 })
    repaired.push(vm.id)
  }
  return repaired
}

/** Attach a rotated SMBIOS identity to slots that were created without one. */
export function repairSlotSmbios(projectRoot) {
  const repaired = []
  const dir = path.join(projectRoot, 'vms')
  if (!fs.existsSync(dir)) return repaired
  for (const name of listVmRecordFiles(dir)) {
    const file = path.join(dir, name)
    let vm
    try {
      vm = JSON.parse(fs.readFileSync(file, 'utf8'))
    } catch {
      continue
    }
    if (!vm?.id || !ensureSlotSmbios(vm)) continue
    vm.updated_at = new Date().toISOString()
    atomicWriteJson(file, vm, { mode: 0o600 })
    repaired.push(vm.id)
  }
  return repaired
}

/**
 * Write the slot's environment timezone (`TZ` inside the container, `# Environment`
 * in the persona). `source` records who decided it: `manual` pins the value so a
 * later proxy bind will not overwrite it, `proxy_geo` marks it as following the
 * bound exit node.
 *
 * The fingerprint carries its own copy of the zone — leaving that stale would
 * make the workstation identity disagree with the container clock.
 */
export function persistVmTimezone(projectRoot, id, timezone, { source = 'manual', locale } = {}) {
  const zone = validTimezone(timezone)
  if (!zone) return null
  const cleanLocale = typeof locale === 'string' && locale.trim() ? locale.trim() : null
  const vm = patchVmRecord(projectRoot, id, (rec) => {
    rec.timezone = zone
    rec.timezone_source = source
    if (cleanLocale) rec.locale = cleanLocale
    if (rec.fingerprint && typeof rec.fingerprint === 'object') {
      rec.fingerprint.timezone = zone
      if (cleanLocale) rec.fingerprint.locale = cleanLocale
    }
    if (rec.machine_profile && typeof rec.machine_profile === 'object') {
      rec.machine_profile.timezone = zone
      if (rec.locale) rec.machine_profile.locale = rec.locale
    }
  })
  if (!vm) return null
  if (fs.existsSync(fingerprintDir(projectRoot, id))) {
    try {
      syncSlotIdentityTimezoneAndPreset(projectRoot, vm, { timezone: zone, locale: vm.locale })
    } catch {}
  }
  const slotDir = path.join(projectRoot, 'vms', id)
  const homeDir = path.join(slotDir, 'cli-home')
  const kernelSupportsMp = !isCodexVm(vm) && slotSupportsMachineProfileKernel(projectRoot, vm, { homeDir })
  const credPath = path.join(homeDir, '.claude', 'credentials.json')
  if (fs.existsSync(credPath)) {
    try {
      let prevCredStat = null
      try {
        prevCredStat = fs.statSync(credPath)
      } catch {}
      const cred = JSON.parse(fs.readFileSync(credPath, 'utf8'))
      if (cred && typeof cred === 'object' && !Array.isArray(cred)) {
        let credChanged = false
        if (kernelSupportsMp && vm.machine_profile && typeof vm.machine_profile === 'object') {
          cred.machineProfile = toPublicSlotMachineProfile(vm.machine_profile)
          credChanged = true
        } else if (kernelSupportsMp && cred.machineProfile && typeof cred.machineProfile === 'object') {
          cred.machineProfile = {
            ...cred.machineProfile,
            timezone: zone,
            ...(vm.locale ? { locale: vm.locale } : {}),
          }
          credChanged = true
        }
        if (credChanged) {
          replaceSlotOwnedFile(credPath, `${JSON.stringify(cred, null, 2)}\n`, vm)
          sealWorkerCredentialFile(homeDir)
          if (prevCredStat && typeof process.getuid === 'function' && process.getuid() === 0) {
            try {
              fs.chownSync(credPath, prevCredStat.uid, prevCredStat.gid)
            } catch {}
          }
        }
      }
    } catch {}
  }
  const runDir = vm.runtime?.worker_run_dir || path.join(slotDir, 'run')
  const kernelPath = path.join(runDir, 'kernel.json')
  if (fs.existsSync(kernelPath)) {
    try {
      let prevKernelStat = null
      try {
        prevKernelStat = fs.statSync(kernelPath)
      } catch {}
      const kcfg = JSON.parse(fs.readFileSync(kernelPath, 'utf8'))
      if (kcfg && typeof kcfg === 'object' && !Array.isArray(kcfg)) {
        kcfg.timezone = zone
        if (vm.locale) kcfg.locale = vm.locale
        if (kernelSupportsMp && vm.machine_profile && typeof vm.machine_profile === 'object') {
          kcfg.machine_profile = toPublicSlotMachineProfile(vm.machine_profile)
        } else if (kernelSupportsMp && kcfg.machine_profile && typeof kcfg.machine_profile === 'object') {
          kcfg.machine_profile = {
            ...kcfg.machine_profile,
            timezone: zone,
            ...(vm.locale ? { locale: vm.locale } : {}),
          }
        }
        replaceSlotOwnedFile(kernelPath, `${JSON.stringify(kcfg, null, 2)}\n`, vm)
        if (prevKernelStat) {
          const prevMode = prevKernelStat.mode & 0o777
          if (prevMode) {
            try {
              fs.chmodSync(kernelPath, prevMode)
            } catch {}
          }
          if (typeof process.getuid === 'function' && process.getuid() === 0) {
            try {
              fs.chownSync(kernelPath, prevKernelStat.uid, prevKernelStat.gid)
            } catch {}
          }
        }
      }
    } catch {}
  }
  return summarizeVm(vm)
}

export function persistVmSubscriptionExpiresAt(projectRoot, id, nextValue) {
  return patchVmRecord(projectRoot, id, (rec) => {
    if (nextValue == null) {
      delete rec.subscription_expires_at
      delete rec.subscription_expires_account
      return
    }
    const merged = isCodexVm(rec) ? mergeVmRuntime(rec) : rec
    const codex = isCodexVm(merged) ? summarizeCodexSlot(projectRoot, merged) : null
    const accountKey = vmSubscriptionAccountKey(merged, codex)
    rec.subscription_expires_at = nextValue
    if (accountKey) rec.subscription_expires_account = accountKey
    else delete rec.subscription_expires_account
  })
}

export function persistVmOwner(projectRoot, id, { ownerUserId = null, origin = null } = {}) {
  return patchVmRecord(projectRoot, id, (vm) => {
    vm.owner_user_id = normalizeOwnerId(ownerUserId)
    vm.origin = origin || vmOriginOf({ ...vm, owner_user_id: vm.owner_user_id })
  })
}

/** Return administrator-assigned slots to the platform when their tenant is removed. */
export function reclaimAssignedVms(projectRoot, ownerIds, { onError = null } = {}) {
  const reclaimed = []
  if (!ownerIds.size) return reclaimed
  const dir = path.join(projectRoot, 'vms')
  for (const name of listVmRecordFiles(dir)) {
    try {
      const vm = readJsonCached(path.join(dir, name))
      if (!vm?.id || !ownerIds.has(vmOwnerId(vm)) || vmOriginOf(vm) !== VM_ORIGIN.adminAssigned) continue
      // Keep credentials, quota cooldowns and the operator's scheduling switch intact.
      persistVmOwner(projectRoot, vm.id, { ownerUserId: null, origin: VM_ORIGIN.platform })
      reclaimed.push(vm.id)
    } catch (error) {
      if (!onError) throw error
      onError(error, name)
    }
  }
  return reclaimed
}

/**
 * Idempotent upgrade migration for historical VM records:
 *   1. Appends canonical `slot_code` + `slot_seq` from `slotRegistry` onto `vms/<id>.json`
 *      (and DB mirror via `vm-db-sync` write-through or explicit `syncVmToDb`).
 *   2. Resets legacy auto-generated default `vm.name` (`""`, `"01"`, `"31"`, `"vm-01"`, etc.)
 *      to `slot_code` (`vm-a-01` / `vm-c-01`) while preserving genuine user custom names.
 *
 * Second run is a strict no-op (`migrated === 0`, 0 disk writes).
 */
export function migrateHistoricalVmRecords({
  projectRoot = null,
  vms = null,
  slotRegistry = null,
  writeVmRecord = null,
  syncVmToDb = null,
} = {}) {
  const summary = { checked: 0, migrated: 0, namesReset: 0, codesAppended: 0 }
  if (!slotRegistry) return summary

  const vmsDir = projectRoot ? path.join(projectRoot, 'vms') : null
  const records = []
  if (Array.isArray(vms)) {
    for (const item of vms) {
      if (!item?.id) continue
      if (vmsDir && typeof writeVmRecord !== 'function') {
        const file = path.join(vmsDir, `${item.id}.json`)
        if (fs.existsSync(file)) {
          try {
            const raw = JSON.parse(fs.readFileSync(file, 'utf8'))
            if (raw?.id) {
              records.push({ vm: raw, file })
              continue
            }
          } catch {
            continue
          }
        }
      }
      records.push({ vm: item, file: vmsDir ? path.join(vmsDir, `${item.id}.json`) : null })
    }
  } else if (vmsDir && fs.existsSync(vmsDir)) {
    for (const fname of listVmRecordFiles(vmsDir)) {
      const file = path.join(vmsDir, fname)
      try {
        const raw = JSON.parse(fs.readFileSync(file, 'utf8'))
        if (raw?.id) records.push({ vm: raw, file })
      } catch {}
    }
  }

  for (const { vm, file } of records) {
    summary.checked += 1
    const ident = slotRegistry.getBySlotId?.(vm.id) || slotRegistry.getByRawId?.(vm.id) || null
    const slotCode = typeof ident?.slot_code === 'string' && ident.slot_code.trim() ? ident.slot_code.trim() : null
    const slotSeq = Number.isInteger(ident?.slot_seq) && ident.slot_seq >= 1 ? ident.slot_seq : null
    if (!slotCode || slotSeq == null) continue

    const nextName = resolveMigratedVmName(vm.name, vm.id, slotCode)
    const codeChanged = vm.slot_code !== slotCode || vm.slot_seq !== slotSeq
    const nameChanged = vm.name !== nextName
    if (!codeChanged && !nameChanged) continue

    const updated = {
      ...vm,
      slot_code: slotCode,
      slot_seq: slotSeq,
      name: nextName,
      updated_at: new Date().toISOString(),
    }

    if (typeof writeVmRecord === 'function') {
      writeVmRecord(vm.id, updated, vm)
    } else if (file) {
      atomicWriteJson(file, updated, { mode: 0o600 })
    }
    if (typeof syncVmToDb === 'function') {
      syncVmToDb(file || vm.id, updated)
    }
    const provider = ident.provider || normalizeSlotProvider(vm)
    try {
      slotRegistry.syncSlotMetadata?.({ rawId: vm.id, provider, displayName: nextName })
    } catch {}

    summary.migrated += 1
    if (nameChanged) summary.namesReset += 1
    if (codeChanged) summary.codesAppended += 1
  }

  return summary
}
