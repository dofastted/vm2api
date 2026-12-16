/**
 * Live routing.json holder: persist patches, apply concurrency/tier/probe
 * bodies, and rebuild the account pool. Server keeps the mutable lets;
 * this factory closes over getters/setters so boot and restore share one object.
 */
import fs from 'node:fs'
import path from 'node:path'
import { atomicWriteJson } from '../vm/vm-file.mjs'
import {
  listVms,
  getVm,
  persistVmQuotaOverride,
  persistVmSessionSlots,
  persistVmMaxSessions,
  markUnschedulable,
} from '../vm/vm-registry.mjs'
import {
  normalizeInferenceConfig,
  normalizeSessionSlots,
  resolveInferenceEngine,
  resolveKernelDataplane,
} from '../vm/slot-engine.mjs'
import { slotExec } from '../vm/slot-runtime.mjs'
import {
  MAX_ACCOUNTS_PER_REQUEST,
  maxAccountsPerRequest,
  maxRequestBytes,
  streamIdleTimeoutMs,
} from '../core/config.mjs'

import { TIER_KEYS, accountTierKey, mergeTierMaps, normalizeTiers } from '../pool/quota-tiers.mjs'
import { resolveSlotTier } from '../pool/slot-model-gate.mjs'
import { mergeBatchGroupConfig } from '../pool/batch-group.mjs'
import { vmQuotaOverrideOf } from '../pool/vm-quota-override.mjs'
import { mergeDailySessionGate, normalizeDailySessionGate } from '../pool/daily-session-gate.mjs'
import { PoolScheduler, normalizePoolRouting, validateQuotaRoutingPatch } from '../pool/pool-scheduler.mjs'
import { FailoverRunner } from '../pool/failover-runner.mjs'
import { RateLimitService } from '../pool/rate-limit-service.mjs'
import { AccountRuntimeRepo } from '../db/repos/account-runtime-repo.mjs'
import { RequestAttemptsRepo } from '../db/repos/request-attempts-repo.mjs'
import { normalizeOfficialCcConfig } from '../oauth/official-cc-bootstrap.mjs'
import { normalizeHealthProbeConfig } from './health-probe.mjs'
import { normalizeUsageProbeConfig } from '../oauth/usage-probe-monitor.mjs'
import { normalizeQuotaCooldownRevalidationConfig } from '../scheduler/quota-cooldown-revalidation.mjs'
import { normalizeWarmupConfig } from '../pool/account-warmup.mjs'
import { mergeCaptchaSolverConfig } from '../oauth/profile-policy.mjs'
import { mergeNotifyConfig, validateNotifyRoutingPatch } from './notify.mjs'
import { normalizeRedaction } from '../redaction/policy.mjs'
import { ensureRedaction } from '../redaction/runtime.mjs'
import { normalizeLoggingConfig, validateLoggingRoutingPatch } from './request-log.mjs'
import { markVmRefreshError } from '../oauth/oauth-credentials.mjs'
import { shouldMarkMissingRefresh } from '../pool/schedule-eligibility.mjs'
import {
  normalizeCodexRouting,
  normalizeInferenceWebsocket,
  validateInferenceWebsocketPatch,
} from '../protocol/codex-route.mjs'
import { normalizeToolResultPruneCacheMib } from '../protocol/tool-result-prune-cache.mjs'
import { mergeGeminiRouting, normalizeGeminiRouting, validateGeminiRoutingPatch } from '../gemini/routing-config.mjs'
import {
  normalizeCragGeminiCustomAgentProfile,
  normalizeCragGeminiPersonaPreset,
  normalizeCragGeminiSystemPlacement,
  normalizeCragGeminiSystemPromptTag,
  validateCragGeminiInboundSystemConfig,
} from '../gemini/system-prompt.mjs'
import {
  mergeAnthropicRouting,
  normalizeAnthropicRouting,
  validateAnthropicRoutingPatch,
} from '../protocol/anthropic-brand-sanitizer.mjs'
import { callGeminiHost } from '../gemini/routes.mjs'
import {
  validateOpenAIQuotaPatch,
  mergeOpenAIQuotaPolicy,
  normalizeOpenAIQuotaPolicy,
} from '../pool/openai-quota-policy.mjs'
import {
  normalizeCredentialHealthPolicy,
  validateCredentialHealthRoutingPatch,
} from '../scheduler/scheduler-runtime.mjs'
import { gatewayPolicyReady, rustKernelHealth } from '../transport/rust-kernel-client.mjs'
import {
  requestKernelReloadWhenIdle,
  syncClaudeKernelConfigs,
  syncCragSessionPolicy,
} from '../transport/rust-kernel-supervisor.mjs'
import { isCodexVm } from '../vm/vm-kind.mjs'
import { syncCodexQuotaSchedule } from '../vm/vm-registry.mjs'
import { normalizeVmConfig } from '../vm/machine-spec.mjs'
import { normalizeCragZombieGuardConfig } from '../vm/crag-zombie-guard.mjs'
import { normalizeDeadSlotReapConfig } from '../vm/dead-slot-reaper.mjs'
import { applyNativeTelemetry } from '../vm/fleet-update.mjs'
import {
  telemetryAuditRetentionDays,
  telemetryDefaultEnabled,
  telemetryDisableNonessentialTraffic,
  telemetryUploadInterval,
} from '../vm/native-telemetry.mjs'

export function createRoutingRuntime(ctx) {
  const getRouting = () => (typeof ctx.getRoutingConfig === 'function' ? ctx.getRoutingConfig() : ctx.routingConfig)
  const setRouting = (next) => {
    if (typeof ctx.setRoutingConfig === 'function') ctx.setRoutingConfig(next)
    else ctx.routingConfig = next
  }
  const getPool = () => (typeof ctx.getPoolScheduler === 'function' ? ctx.getPoolScheduler() : ctx.poolScheduler)
  const setPool = (next) => {
    if (typeof ctx.setPoolScheduler === 'function') ctx.setPoolScheduler(next)
    else ctx.poolScheduler = next
  }
  const getHealth = () => (typeof ctx.getHealthMonitor === 'function' ? ctx.getHealthMonitor() : ctx.healthMonitor)
  const getUsage = () => ctx.usageProbeMonitor
  const getQuotaCooldownRevalidation = () => ctx.quotaCooldownRevalidationMonitor
  const getGeminiUsageProbe = () =>
    typeof ctx.getGeminiUsageProbeMonitor === 'function'
      ? ctx.getGeminiUsageProbeMonitor()
      : ctx.geminiUsageProbeMonitor
  const getWarmup = () => ctx.warmupMonitor
  const getCragZombieGuard = () => ctx.cragZombieGuard
  const getDeadSlotReaper = () =>
    typeof ctx.getDeadSlotReaper === 'function' ? ctx.getDeadSlotReaper() : ctx.deadSlotReaper
  const getLifecycleTracker = () =>
    typeof ctx.getLifecycleTracker === 'function' ? ctx.getLifecycleTracker() : ctx.lifecycleTracker
  const getNotify = () => ctx.notifyMonitor
  const getDailySessionGate = () =>
    typeof ctx.getDailySessionGate === 'function' ? ctx.getDailySessionGate() : ctx.dailySessionGate
  const setRuntimeRepo = (next) => {
    if (typeof ctx.setRuntimeRepo === 'function') ctx.setRuntimeRepo(next)
    else ctx.runtimeRepo = next
  }
  const setAttemptsRepo = (next) => {
    if (typeof ctx.setAttemptsRepo === 'function') ctx.setAttemptsRepo(next)
    else ctx.attemptsRepo = next
  }
  const setFailover = (next) => {
    if (typeof ctx.setFailoverRunner === 'function') ctx.setFailoverRunner(next)
    else ctx.failoverRunner = next
  }

  function applyVmConcurrency(id, n, { override = true } = {}) {
    const vmPath = path.join(ctx.cfg.paths.project, 'vms', `${id}.json`)
    if (!fs.existsSync(vmPath)) return null
    const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
    const value = Math.max(0, Math.min(256, Number(n) || 0))
    vm.policy = { ...(vm.policy || {}), maxConcurrency: value, concurrencyOverride: override }
    vm.updated_at = new Date().toISOString()
    atomicWriteJson(vmPath, vm, { mode: 0o600 })
    if (!isCodexVm(vm)) ctx.accountQuota.setMaxConcurrency(vm.claude?.account_uuid || vm.id, value, { override })
    return vm
  }

  function applyVmRpm(id, n, { override = true } = {}) {
    const vmPath = path.join(ctx.cfg.paths.project, 'vms', `${id}.json`)
    if (!fs.existsSync(vmPath)) return null
    const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
    const value = Math.max(0, Math.min(1e6, Number(n) || 0))
    vm.policy = { ...(vm.policy || {}), maxRpm: value, rpmOverride: override }
    vm.updated_at = new Date().toISOString()
    atomicWriteJson(vmPath, vm, { mode: 0o600 })
    if (!isCodexVm(vm) && vm.claude) ctx.accountQuota.setMaxRpm(vm.claude.account_uuid || vm.id, value, { override })
    return vm
  }

  function applyVmSessionSlots(id, n, { override = true, publish = true } = {}) {
    const project = ctx.cfg.paths.project
    const vm = persistVmSessionSlots(project, id, normalizeSessionSlots(n), { override })
    if (publish && vm && syncCragSessionPolicy(project, vm, getRouting())) reloadCragSessionPolicy(vm)
    return vm
  }

  function applyVmMaxSessions(id, n, { override = true } = {}) {
    return persistVmMaxSessions(ctx.cfg.paths.project, id, n, { override })
  }

  /** `override` is already parsed (`parseVmQuotaOverride`); null = follow global quota. */
  function applyVmQuotaOverride(id, override) {
    const vm = persistVmQuotaOverride(ctx.cfg.paths.project, id, override)
    if (!vm) return null
    ctx.accountQuota.setVmQuotaOverride(vm.id, vmQuotaOverrideOf(vm))
    return vm
  }

  function applyRoutingSessionSlots(n) {
    const value = normalizeSessionSlots(n)
    const applied = { updated: 0, skipped: 0 }
    for (const vm of listVms(ctx.cfg.paths.project)) {
      if (vm.codex_kernel || vm.platform === 'openai' || vm.family === 'codex') continue
      if (vm.session_slots_override === true) {
        applied.skipped += 1
        continue
      }
      if (Number(vm.session_slots) === value) continue
      applyVmSessionSlots(vm.id, value, { override: false, publish: false })
      applied.updated += 1
    }
    return applied
  }

  function applyRoutingConcurrency(n) {
    const v = Math.max(0, Math.min(256, Number(n) || 0))
    const skip = []
    for (const vm of listVms(ctx.cfg.paths.project)) {
      if (isCodexVm(vm)) {
        skip.push(vm.id)
        if (vm.account_uuid) skip.push(vm.account_uuid)
        continue
      }
      // listVms returns flattened summaries; override flags live in the raw record.
      const storedVm = getVm(ctx.cfg.paths.project, vm.id)
      if (storedVm?.policy?.concurrencyOverride) {
        skip.push(vm.id)
        if (vm.account_uuid) skip.push(vm.account_uuid)
        continue
      }
      applyVmConcurrency(vm.id, v, { override: false })
    }
    ctx.accountQuota.applyDefaultConcurrency(v, { skipIds: skip })
    return v
  }

  // Inherited concurrency/RPM follow the tier the scheduler gates on (`resolveSlotTier`), so they cannot drift
  // from dispatch: an unconfirmed `pro/default` slot keeps Pro limits until a probe confirms Max.
  function vmTierKey(vm) {
    const acc = ctx.accountQuota.repo.get(vm.claude?.account_uuid || vm.account_uuid || vm.id)
    const stored = String(vm.account_tier || vm.claude?.account_tier || '').toLowerCase()
    if (!vm.claude?.has_access && !vm.has_token && stored !== 'pro' && stored !== 'max') return accountTierKey(acc)
    return resolveSlotTier(vm, acc)
  }

  function applyRoutingTierConcurrency(tiers, { preserveExisting = false } = {}) {
    const routingConfig = getRouting()
    const policies = normalizeTiers(tiers, routingConfig.quota, routingConfig.concurrency)
    const skip = []
    const applied = { default: 0, pro: 0, max: 0, skipped: 0 }
    for (const vm of listVms(ctx.cfg.paths.project)) {
      if (isCodexVm(vm)) {
        skip.push(vm.id)
        if (vm.account_uuid) skip.push(vm.account_uuid)
        continue
      }
      // listVms returns flattened summaries; override flags live in the raw record.
      const storedVm = getVm(ctx.cfg.paths.project, vm.id)
      if (storedVm?.policy?.concurrencyOverride) {
        skip.push(vm.id)
        if (vm.account_uuid) skip.push(vm.account_uuid)
        if (vm.claude?.account_uuid) skip.push(vm.claude.account_uuid)
        applied.skipped += 1
        continue
      }
      // Boot keeps persisted slot settings; explicit routing saves update inherited
      // values. Account DB synchronization and live tier admission still run below.
      if (preserveExisting && Object.prototype.hasOwnProperty.call(storedVm?.policy || {}, 'maxConcurrency')) {
        continue
      }
      const key = vmTierKey(vm)
      const next = Number(policies[key]?.max_concurrency ?? 2)
      const cur = Number(storedVm?.policy?.maxConcurrency)
      // An explicit save also releases a legacy unflagged pin when its value
      // already matches the tier; a materialized inherited value needs no write.
      if (cur === next && storedVm?.policy?.concurrencyOverride === false) continue
      applyVmConcurrency(vm.id, next, { override: false })
      applied[key] += 1
    }
    ctx.accountQuota.applyTierConcurrency(policies, { skipIds: skip })
    return applied
  }

  /**
   * Drop a VM's manual concurrency / RPM / seat-cap pin and take the value the
   * next routing save would push to it, so the slot follows its tier again.
   */
  function inheritVmScheduling(
    id,
    { concurrency = false, rpm = false, sessionSlots = false, maxSessions = false } = {},
  ) {
    const listed = listVms(ctx.cfg.paths.project).find((vm) => vm.id === id)
    if (!listed) return null
    const routingConfig = getRouting()
    let vm = listed
    if (concurrency || rpm) {
      if (listed.codex_kernel || listed.platform === 'openai' || listed.family === 'codex') {
        const policy = normalizeOpenAIQuotaPolicy(routingConfig.codex?.quota)
        const current = getVm(ctx.cfg.paths.project, id)
        if (current) {
          if (concurrency) applyVmConcurrency(id, policy.max_concurrency, { override: false })
          if (rpm) applyVmRpm(id, policy.max_rpm, { override: false })
          vm = getVm(ctx.cfg.paths.project, id) || vm
        }
      } else {
        const policy = normalizeTiers(routingConfig.tiers, routingConfig.quota, routingConfig.concurrency)[
          vmTierKey(listed)
        ]
        if (concurrency) vm = applyVmConcurrency(id, Number(policy?.max_concurrency ?? 2), { override: false }) || vm
        if (rpm) vm = applyVmRpm(id, Number(policy?.max_rpm ?? 0), { override: false }) || vm
      }
    }
    if (listed.codex_kernel && maxSessions) {
      vm =
        applyVmMaxSessions(id, normalizeOpenAIQuotaPolicy(routingConfig.codex?.quota).max_sessions, {
          override: false,
        }) || vm
    }
    if (sessionSlots) {
      vm = applyVmSessionSlots(id, routingConfig.inference?.session_slots, { override: false }) || vm
    }
    return vm
  }

  function applyRoutingTierRpm(tiers) {
    const routingConfig = getRouting()
    const policies = normalizeTiers(tiers, routingConfig.quota, routingConfig.concurrency)
    const skip = []
    const applied = { default: 0, pro: 0, max: 0, skipped: 0 }
    for (const vm of listVms(ctx.cfg.paths.project)) {
      if (isCodexVm(vm)) {
        skip.push(vm.id)
        if (vm.account_uuid) skip.push(vm.account_uuid)
        continue
      }
      // listVms returns flattened summaries; override flags live in the raw record.
      const storedVm = getVm(ctx.cfg.paths.project, vm.id)
      if (storedVm?.policy?.rpmOverride) {
        skip.push(vm.id)
        if (vm.account_uuid) skip.push(vm.account_uuid)
        if (vm.claude?.account_uuid) skip.push(vm.claude.account_uuid)
        applied.skipped += 1
        continue
      }
      const key = vmTierKey(vm)
      const next = Number(policies[key]?.max_rpm ?? 0)
      const cur = Number(storedVm?.policy?.maxRpm)
      if (cur === next) continue
      applyVmRpm(vm.id, next, { override: false })
      applied[key] += 1
    }
    ctx.accountQuota.applyTierRpm(policies, { skipIds: skip })
    return applied
  }

  function applyRoutingOpenAIQuota(policy = null) {
    const next = normalizeOpenAIQuotaPolicy(policy || getRouting().codex?.quota)
    const applied = { concurrency: 0, rpm: 0, sessions: 0, skipped: 0 }
    for (const listed of listVms(ctx.cfg.paths.project, getRouting())) {
      if (!listed.codex_kernel && listed.platform !== 'openai' && listed.family !== 'codex') continue
      const stored = getVm(ctx.cfg.paths.project, listed.id, { mergeRuntime: false })
      if (!stored) continue
      const current = stored.policy || {}
      const patch = {}
      if (current.concurrencyOverride !== true && Number(current.maxConcurrency) !== next.max_concurrency) {
        patch.maxConcurrency = next.max_concurrency
        patch.concurrencyOverride = false
        applied.concurrency += 1
      }
      if (current.rpmOverride !== true && Number(current.maxRpm) !== next.max_rpm) {
        patch.maxRpm = next.max_rpm
        patch.rpmOverride = false
        applied.rpm += 1
      }
      if (current.sessionsOverride !== true && Number(current.maxSessions) !== next.max_sessions) {
        patch.maxSessions = next.max_sessions
        patch.sessionsOverride = false
        applied.sessions += 1
      }
      if (Object.keys(patch).length) {
        atomicWriteJson(
          path.join(ctx.cfg.paths.project, 'vms', `${listed.id}.json`),
          {
            ...stored,
            policy: { ...current, ...patch },
          },
          { mode: 0o600 },
        )
      }
      // Re-evaluate only the local soft quota restriction.  This preserves
      // operator disable, credential failures, upstream hard blocks, leases,
      // and the session registry owned by the existing runtime.
      syncCodexQuotaSchedule(ctx.cfg.paths.project, getVm(ctx.cfg.paths.project, listed.id) || stored, {
        policy: next,
      })
    }
    return applied
  }

  function syncTierDefaultsIntoRouting(target = getRouting()) {
    const routingConfig = target
    const def = routingConfig.tiers?.default || {}
    routingConfig.concurrency = {
      ...(routingConfig.concurrency || {}),
      default_max_per_account: Number(def.max_concurrency ?? 2),
      default_key_concurrency: Number(def.max_concurrency ?? routingConfig.concurrency?.default_key_concurrency ?? 2),
      default_max_rpm: Number(def.max_rpm ?? 0),
    }
    routingConfig.quota = {
      ...(routingConfig.quota || {}),
      safety_ratio: Number(def.limit_5h ?? def.safety_ratio ?? 0.85),
      weekly_safety_ratio: Number(def.limit_7d ?? def.weekly_safety_ratio ?? 0.8),
      warn_ratio: Number(def.warn_ratio ?? 0.75),
    }
  }

  function applyOfficialCcRoutingBody(body, previous = null, { target = getRouting() } = {}) {
    if (!body || typeof body !== 'object' || body.official_cc == null) return
    target.official_cc = normalizeOfficialCcConfig({
      ...(previous || {}),
      ...body.official_cc,
    })
  }

  function applyHealthProbeRoutingBody(body, previous = null, { target = getRouting(), applyLive = true } = {}) {
    if (!body || typeof body !== 'object' || body.health_probe == null) return
    const prev = normalizeHealthProbeConfig(previous && typeof previous === 'object' ? previous : {})
    const next = body.health_probe && typeof body.health_probe === 'object' ? body.health_probe : {}
    const routingConfig = target

    const hasNextAnthropic = next.anthropic && typeof next.anthropic === 'object'
    const hasNextOpenai = next.openai && typeof next.openai === 'object'
    const hasNextGoogle = next.google && typeof next.google === 'object'
    const hasNextReal = next.real && typeof next.real === 'object'
    const hasNextGemini = next.gemini && typeof next.gemini === 'object'
    const hasNextCacheDefault = next.cache_default && typeof next.cache_default === 'object'
    const hasRealtimeProbeKey = Object.prototype.hasOwnProperty.call(next, 'realtime_probe')

    const nextAnthropic = { ...prev.anthropic, ...(hasNextAnthropic ? next.anthropic : {}) }
    const nextOpenai = { ...prev.openai, ...(hasNextOpenai ? next.openai : {}) }
    const nextGoogle = { ...prev.google, ...(hasNextGoogle ? next.google : {}) }

    if (!hasNextAnthropic) {
      if (Object.prototype.hasOwnProperty.call(next, 'interval_sec')) nextAnthropic.interval_sec = next.interval_sec
      if (Object.prototype.hasOwnProperty.call(next, 'cache_ttl_sec')) nextAnthropic.cache_ttl_sec = next.cache_ttl_sec
      else if (Object.prototype.hasOwnProperty.call(next, 'max_stale_sec'))
        nextAnthropic.cache_ttl_sec = next.max_stale_sec
      if (Object.prototype.hasOwnProperty.call(next, 'probe_all_slots'))
        nextAnthropic.probe_all_slots = next.probe_all_slots
      if (hasNextReal) {
        if (Object.prototype.hasOwnProperty.call(next.real, 'model')) {
          nextAnthropic.models = next.real.model ? [next.real.model] : []
        }
        for (const k of ['prompt', 'max_tokens', 'timeout_ms', 'outbound_mode', 'vm_ids']) {
          if (Object.prototype.hasOwnProperty.call(next.real, k)) nextAnthropic[k] = next.real[k]
        }
      }
      if (
        !hasNextOpenai &&
        !hasNextGoogle &&
        !hasNextCacheDefault &&
        !hasRealtimeProbeKey &&
        Object.prototype.hasOwnProperty.call(next, 'enabled')
      ) {
        nextAnthropic.enabled = next.enabled
      }
    }

    if (!hasNextOpenai && hasNextReal) {
      if (Object.prototype.hasOwnProperty.call(next.real, 'openai_model')) {
        nextOpenai.models = next.real.openai_model ? [next.real.openai_model] : []
        if (!hasNextAnthropic && !hasNextGoogle && nextAnthropic.enabled) {
          nextOpenai.enabled = nextOpenai.models.length > 0
        }
      }
      for (const k of ['prompt', 'max_tokens', 'timeout_ms', 'vm_ids']) {
        if (Object.prototype.hasOwnProperty.call(next.real, k)) nextOpenai[k] = next.real[k]
      }
    }

    if (!hasNextGoogle && hasNextGemini) {
      for (const k of ['enabled', 'interval_sec', 'cache_ttl_sec', 'all_models', 'prompt', 'timeout_ms']) {
        if (Object.prototype.hasOwnProperty.call(next.gemini, k)) nextGoogle[k] = next.gemini[k]
      }
      if (Object.prototype.hasOwnProperty.call(next.gemini, 'models')) {
        nextGoogle.models = next.gemini.models
      } else if (Object.prototype.hasOwnProperty.call(next.gemini, 'model')) {
        nextGoogle.models = next.gemini.model ? [next.gemini.model] : []
      }
    }

    const nextCacheDefault = hasNextCacheDefault
      ? {
          ...(prev.cache_default || {}),
          ...next.cache_default,
          usage: {
            ...(prev.cache_default?.usage || {}),
            ...(next.cache_default.usage && typeof next.cache_default.usage === 'object'
              ? next.cache_default.usage
              : {}),
          },
          model_fallback: {
            ...(prev.cache_default?.model_fallback || {}),
            ...(next.cache_default.model_fallback && typeof next.cache_default.model_fallback === 'object'
              ? next.cache_default.model_fallback
              : {}),
          },
        }
      : prev.cache_default

    routingConfig.health_probe = normalizeHealthProbeConfig({
      ...prev,
      ...next,
      cache_default: nextCacheDefault,
      anthropic: nextAnthropic,
      openai: nextOpenai,
      google: nextGoogle,
      match: { ...(prev.match || {}), ...(next.match || {}) },
    })
    if (applyLive) getHealth()?.setConfig(routingConfig.health_probe)
  }

  function applyUsageProbeRoutingBody(body, previous = null, { target = getRouting(), applyLive = true } = {}) {
    if (!body || typeof body !== 'object' || body.usage_probe == null) return
    target.usage_probe = normalizeUsageProbeConfig({
      ...(previous && typeof previous === 'object' ? previous : {}),
      ...(body.usage_probe && typeof body.usage_probe === 'object' ? body.usage_probe : {}),
    })
    if (applyLive) getUsage()?.setConfig(target.usage_probe)
  }

  function applyQuotaCooldownRevalidationRoutingBody(
    body,
    previous = null,
    { target = getRouting(), applyLive = true } = {},
  ) {
    if (!body || typeof body !== 'object' || body.quota_cooldown_revalidation == null) return
    target.quota_cooldown_revalidation = normalizeQuotaCooldownRevalidationConfig({
      ...(previous && typeof previous === 'object' ? previous : {}),
      ...(body.quota_cooldown_revalidation && typeof body.quota_cooldown_revalidation === 'object'
        ? body.quota_cooldown_revalidation
        : {}),
    })
    if (applyLive) getQuotaCooldownRevalidation()?.setConfig(target.quota_cooldown_revalidation)
  }

  function applyWarmupRoutingBody(body, previous = null, { target = getRouting(), applyLive = true } = {}) {
    if (!body || typeof body !== 'object' || body.warmup == null) return
    target.warmup = normalizeWarmupConfig({
      ...(previous && typeof previous === 'object' ? previous : {}),
      ...(body.warmup && typeof body.warmup === 'object' ? body.warmup : {}),
    })
    if (applyLive) getWarmup()?.setConfig(target.warmup)
  }

  function applyCragZombieGuardRoutingBody(body, previous = null, { target = getRouting(), applyLive = true } = {}) {
    if (!body || typeof body !== 'object' || body.crag_zombie_guard == null) return
    target.crag_zombie_guard = normalizeCragZombieGuardConfig({
      ...(previous && typeof previous === 'object' ? previous : {}),
      ...(body.crag_zombie_guard && typeof body.crag_zombie_guard === 'object' ? body.crag_zombie_guard : {}),
    })
    if (applyLive) getCragZombieGuard()?.setConfig(target.crag_zombie_guard)
  }

  function applyDeadSlotReapRoutingBody(body, previous = null, { target = getRouting(), applyLive = true } = {}) {
    if (!body || typeof body !== 'object' || body.dead_slot_reap == null) return
    target.dead_slot_reap = normalizeDeadSlotReapConfig({
      ...(previous && typeof previous === 'object' ? previous : {}),
      ...(body.dead_slot_reap && typeof body.dead_slot_reap === 'object' ? body.dead_slot_reap : {}),
    })
    if (applyLive) getDeadSlotReaper()?.setConfig?.(target.dead_slot_reap)
  }

  function applyNotifyRoutingBody(body, previous = null, { target = getRouting(), applyLive = true } = {}) {
    if (!body || typeof body !== 'object' || body.notify == null) return
    target.notify = mergeNotifyConfig(previous, body.notify)
    if (applyLive) getNotify()?.setConfig(target.notify)
  }

  function compatibilityTouchesKernel(compatibility) {
    if (!compatibility || typeof compatibility !== 'object') return false
    return (
      Object.prototype.hasOwnProperty.call(compatibility, 'cache_ttl') ||
      Object.prototype.hasOwnProperty.call(compatibility, 'persona_preset') ||
      Object.prototype.hasOwnProperty.call(compatibility, 'crag_persona_preset') ||
      Object.prototype.hasOwnProperty.call(compatibility, 'cch_enabled') ||
      Object.prototype.hasOwnProperty.call(compatibility, 'cc_entrypoint')
    )
  }

  function inferenceTouchesKernel(inference) {
    if (!inference || typeof inference !== 'object') return false
    return [
      'session_idle_ttl_seconds',
      'session_slots',
      'prewarm_enabled',
      'mode_b_builder_profile',
      'mode_b_max_builders',
    ].some((key) => Object.hasOwn(inference, key))
  }

  function reloadCragSessionPolicy(vm) {
    if (vm.status !== 'running' || resolveInferenceEngine(vm, getRouting()) !== 'rust') return
    requestKernelReloadWhenIdle(slotExec(ctx.cfg.paths.project, vm), { requireLiveKernel: true })
  }

  function syncKernelPanelConfig(routingConfig) {
    return syncClaudeKernelConfigs(ctx.cfg.paths.project, routingConfig, reloadCragSessionPolicy)
  }

  // Legacy watchdogs read idle limits at startup. Native policy-capable
  // workers get the new limit on each request instead.
  async function reloadClaudeKernelsWhenIdle(routingConfig, { idleOnly }) {
    const project = ctx.cfg.paths.project
    const pending = []
    for (const { id } of listVms(project)) {
      const vm = getVm(project, id)
      if (!vm || isCodexVm(vm) || vm.status !== 'running') continue
      if (resolveInferenceEngine(vm, routingConfig) !== 'rust') continue
      const exec = slotExec(project, vm)
      pending.push(
        (async () => {
          if (idleOnly) {
            const health = await rustKernelHealth(exec, { timeoutMs: 800 }).catch(() => null)
            if (gatewayPolicyReady(health)) return false
          }
          return requestKernelReloadWhenIdle(exec).ok
        })(),
      )
    }
    return (await Promise.all(pending)).filter(Boolean).length
  }

  // Native slots hot-read kernel.json; publication must be acknowledged per VM.
  async function syncTelemetryUploadInterval(
    routingConfig,
    {
      defaultEnabled = false,
      prevDefaultEnabled = false,
      disableNonessentialChanged = false,
      auditRetentionChanged = false,
      intervalChanged = false,
    } = {},
  ) {
    const project = ctx.cfg.paths.project
    const applied = { updated: 0, queued: 0, skipped: 0, failed: [] }
    const optIn = defaultEnabled === true && prevDefaultEnabled !== true
    let optedIn = 0
    for (const { id } of listVms(project)) {
      const vm = getVm(project, id)
      if (!vm || isCodexVm(vm)) continue
      const isCrag = resolveKernelDataplane(vm, routingConfig) === 'crag'
      if (!isCrag && auditRetentionChanged && !intervalChanged && !optIn && !disableNonessentialChanged) {
        applied.skipped += 1
        continue
      }
      if (optIn && vm.seed_policy?.telemetry_disabled !== false) {
        const vmPath = path.join(project, 'vms', `${id}.json`)
        const fresh = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
        fresh.seed_policy = { ...(fresh.seed_policy || {}), telemetry_disabled: false }
        fresh.updated_at = new Date().toISOString()
        atomicWriteJson(vmPath, fresh, { mode: 0o600 })
        optedIn += 1
      }
      if (isCrag && !optIn && !disableNonessentialChanged && !auditRetentionChanged) {
        applied.skipped += 1
        continue
      }
      try {
        const current = getVm(project, id) || vm
        const result = await applyNativeTelemetry({
          projectRoot: project,
          vm: current,
          routing: routingConfig,
          lifecycle: { watchdog: ctx.kernelWatchdog, poolScheduler: ctx.poolScheduler },
        })
        if (result.supported === false) {
          applied.skipped += 1
          continue
        }
        if (!result.ok || !result.published) {
          applied.failed.push(vm.id)
          continue
        }
        if (
          auditRetentionChanged &&
          isCrag &&
          !optIn &&
          !disableNonessentialChanged &&
          result.applied &&
          result.audit_retention_days === undefined
        ) {
          applied.skipped += 1
          continue
        }
        applied.updated += 1
      } catch {
        applied.failed.push(vm.id)
      }
    }
    if (optIn) applied.opted_in = optedIn
    return applied
  }

  let persistQueue = Promise.resolve()

  function commitRoutingSnapshot(draft) {
    if (typeof ctx.setRoutingConfig === 'function') {
      setRouting(draft)
      return draft
    }
    if (ctx.routingConfig && typeof ctx.routingConfig === 'object') {
      for (const key of Object.keys(ctx.routingConfig)) {
        if (!Object.prototype.hasOwnProperty.call(draft, key)) delete ctx.routingConfig[key]
      }
      Object.assign(ctx.routingConfig, draft)
      return ctx.routingConfig
    }
    ctx.routingConfig = draft
    return draft
  }

  function persistRoutingPatch(body = {}) {
    const run = persistQueue.then(
      () => _persistRoutingPatchImpl(body),
      () => _persistRoutingPatchImpl(body),
    )
    persistQueue = run.catch(() => {})
    return run
  }

  async function _persistRoutingPatchImpl(body = {}) {
    const currentRouting = getRouting() || {}
    if (body.failover && Object.hasOwn(body.failover, 'max_accounts_per_request')) {
      const cap = body.failover.max_accounts_per_request
      if (!Number.isSafeInteger(cap) || cap < 1 || cap > MAX_ACCOUNTS_PER_REQUEST) {
        throw Object.assign(new RangeError(`单请求账号总数必须为 1–${MAX_ACCOUNTS_PER_REQUEST} 的整数（含首号）`), {
          code: 'invalid_failover_account_cap',
          status: 400,
        })
      }
    }
    if (
      body.failover &&
      Object.hasOwn(body.failover, 'signature_repair') &&
      typeof body.failover.signature_repair !== 'boolean'
    ) {
      throw Object.assign(new TypeError('failover.signature_repair 必须是布尔值'), {
        code: 'invalid_failover_signature_repair',
        status: 400,
      })
    }
    validateNotifyRoutingPatch(body)
    const hasCodexQuota = body?.codex && Object.prototype.hasOwnProperty.call(body.codex, 'quota')
    if (hasCodexQuota) validateOpenAIQuotaPatch(body.codex.quota)
    validateInferenceWebsocketPatch(body)
    validateGeminiRoutingPatch(body)
    validateAnthropicRoutingPatch(body)
    validateQuotaRoutingPatch(body, currentRouting.quota)
    validateLoggingRoutingPatch(body, currentRouting.logging)
    validateCredentialHealthRoutingPatch(body)
    if (body.compatibility) {
      const compatProblems = validateCragGeminiInboundSystemConfig(body.compatibility)
      if (
        Object.hasOwn(body.compatibility, 'preserve_thinking_signatures') &&
        typeof body.compatibility.preserve_thinking_signatures !== 'boolean'
      ) {
        compatProblems.push('preserve_thinking_signatures 必须是布尔值')
      }
      if (compatProblems.length > 0) {
        throw Object.assign(new TypeError(compatProblems.join('; ')), {
          code: 'invalid_persona_template',
          status: 400,
        })
      }
    }
    const nextRedaction = body.redaction !== undefined ? normalizeRedaction(body.redaction, { strict: true }) : null

    // Pre-normalize all fields on an isolated clone so failed validation, redaction
    // startup, or disk persistence never leaves a half-mutated `ctx.routingConfig`.
    const draft = JSON.parse(JSON.stringify(currentRouting))
    const prevOfficialCc = draft.official_cc
    const prevHealthProbe = draft.health_probe
    const prevUsageProbe = draft.usage_probe
    const prevQuotaCooldownRevalidation = draft.quota_cooldown_revalidation
    const prevWarmup = draft.warmup
    const prevCragZombieGuard = draft.crag_zombie_guard
    const prevDeadSlotReap = draft.dead_slot_reap
    const prevNotify = draft.notify
    const prevTiers = draft.tiers
    const prevDailySessionGate = draft.quota?.daily_session_gate
    const prevIdleMs = streamIdleTimeoutMs(currentRouting)
    const prevRequestBytes = maxRequestBytes(currentRouting)
    const prevUploadInterval = telemetryUploadInterval(currentRouting)
    const prevAuditRetention = telemetryAuditRetentionDays(currentRouting)
    const prevDefaultEnabled = telemetryDefaultEnabled(currentRouting)
    const prevDisableNonessential = telemetryDisableNonessentialTraffic(currentRouting)
    const prevPersonaPreset = String(
      currentRouting?.compatibility?.persona_preset || currentRouting?.compatibility?.crag_persona_preset || '',
    )
      .trim()
      .toLowerCase()
    const prevCragGeminiPreset = normalizeCragGeminiPersonaPreset(
      currentRouting?.compatibility?.craggemini_persona_preset,
    )
    const prevCragGeminiAgentProfile = normalizeCragGeminiCustomAgentProfile(
      currentRouting?.compatibility?.craggemini_custom_agent_profile,
    )

    if (body.sticky) {
      const patchSticky = body.sticky && typeof body.sticky === 'object' ? body.sticky : {}
      const nextSticky = { ...(draft.sticky || {}), ...patchSticky }
      if (Object.hasOwn(patchSticky, 'session_ttl_seconds') && !Object.hasOwn(patchSticky, 'ttl_seconds')) {
        nextSticky.ttl_seconds = patchSticky.session_ttl_seconds
      } else if (
        Object.hasOwn(patchSticky, 'ttl_seconds') &&
        !Object.hasOwn(patchSticky, 'session_ttl_seconds') &&
        Object.hasOwn(nextSticky, 'session_ttl_seconds')
      ) {
        nextSticky.session_ttl_seconds = patchSticky.ttl_seconds
      }
      draft.sticky = nextSticky
    }
    if (body.quota) {
      const nextDailyGate = Object.prototype.hasOwnProperty.call(body.quota, 'daily_session_gate')
        ? mergeDailySessionGate(prevDailySessionGate, body.quota.daily_session_gate)
        : normalizeDailySessionGate(prevDailySessionGate)
      draft.quota = {
        ...(draft.quota || {}),
        ...body.quota,
        daily_session_gate: nextDailyGate,
      }
    }
    if (body.concurrency) draft.concurrency = { ...(draft.concurrency || {}), ...body.concurrency }
    if (body.pool) {
      draft.pool = normalizePoolRouting({ ...(draft.pool || {}), ...body.pool })
    }
    if (body.batch_group && typeof body.batch_group === 'object' && !Array.isArray(body.batch_group)) {
      draft.batch_group = mergeBatchGroupConfig({
        ...(draft.batch_group || {}),
        ...body.batch_group,
      })
    }
    if (body.failover) draft.failover = { ...(draft.failover || {}), ...body.failover }
    if (body.inference) {
      draft.inference = normalizeInferenceConfig({
        ...(draft.inference || {}),
        ...body.inference,
      })
    }
    const nextSessionSlots = normalizeSessionSlots(draft.inference?.session_slots)
    if (body.compatibility) {
      const prevCompatibility = draft.compatibility || {}
      draft.compatibility = { ...prevCompatibility, ...body.compatibility }
      // blocked_clients is a map of independent per-client switches: a patch that
      // names one client must not wipe the others. Merge it key by key; the panel
      // still sends the full map, which this leaves unchanged.
      const patchBlocked = body.compatibility.blocked_clients
      if (patchBlocked && typeof patchBlocked === 'object' && !Array.isArray(patchBlocked)) {
        const prevBlocked = prevCompatibility.blocked_clients
        draft.compatibility.blocked_clients = {
          ...(prevBlocked && typeof prevBlocked === 'object' && !Array.isArray(prevBlocked) ? prevBlocked : {}),
          ...patchBlocked,
        }
      }
      delete draft.compatibility.persona_rules
      delete draft.compatibility.persona_leak_append
      // Unified SSOT: saving persona_preset retires stale crag_persona_preset drift.
      if (
        Object.prototype.hasOwnProperty.call(body.compatibility, 'persona_preset') &&
        !Object.prototype.hasOwnProperty.call(body.compatibility, 'crag_persona_preset')
      ) {
        delete draft.compatibility.crag_persona_preset
      } else if (
        !Object.prototype.hasOwnProperty.call(body.compatibility, 'persona_preset') &&
        Object.prototype.hasOwnProperty.call(body.compatibility, 'crag_persona_preset') &&
        String(body.compatibility.crag_persona_preset || '').trim() !== ''
      ) {
        draft.compatibility.persona_preset = body.compatibility.crag_persona_preset
        delete draft.compatibility.crag_persona_preset
      }
      // Global zero linkage: transitioning global `persona_preset` into `zero` also turns
      // `craggemini_persona_preset` to `zero` unless the patch explicitly sets it.
      const nextPersonaPreset = String(draft.compatibility.persona_preset || '')
        .trim()
        .toLowerCase()
      if (
        nextPersonaPreset === 'zero' &&
        prevPersonaPreset !== 'zero' &&
        !Object.prototype.hasOwnProperty.call(body.compatibility, 'craggemini_persona_preset')
      ) {
        draft.compatibility.craggemini_persona_preset = 'zero'
      }
      if (
        Object.prototype.hasOwnProperty.call(body.compatibility, 'cch_enabled') ||
        draft.compatibility.cch_enabled == null
      ) {
        draft.compatibility.cch_enabled = draft.compatibility.cch_enabled !== false
      }
      if (Object.prototype.hasOwnProperty.call(body.compatibility, 'preserve_pruned_tool_results')) {
        draft.compatibility.preserve_pruned_tool_results = draft.compatibility.preserve_pruned_tool_results === true
      }
      if (
        Object.prototype.hasOwnProperty.call(body.compatibility, 'materialize_remote_images') ||
        draft.compatibility.materialize_remote_images == null
      ) {
        draft.compatibility.materialize_remote_images = draft.compatibility.materialize_remote_images !== false
      }
      if (Object.prototype.hasOwnProperty.call(body.compatibility, 'tool_result_prune_cache_mib')) {
        draft.compatibility.tool_result_prune_cache_mib = normalizeToolResultPruneCacheMib(
          draft.compatibility.tool_result_prune_cache_mib,
        )
      }
      if (
        Object.prototype.hasOwnProperty.call(body.compatibility, 'count_tokens_mode') ||
        draft.compatibility.count_tokens_mode != null
      ) {
        draft.compatibility.count_tokens_mode = 'local'
      }
      if (
        Object.prototype.hasOwnProperty.call(body.compatibility, 'craggemini_system_placement') ||
        draft.compatibility.craggemini_system_placement == null ||
        String(draft.compatibility.craggemini_system_placement).trim() === ''
      ) {
        draft.compatibility.craggemini_system_placement = normalizeCragGeminiSystemPlacement(
          draft.compatibility.craggemini_system_placement,
        )
      }
      if (
        Object.prototype.hasOwnProperty.call(body.compatibility, 'craggemini_system_prompt_tag') ||
        draft.compatibility.craggemini_system_prompt_tag == null ||
        String(draft.compatibility.craggemini_system_prompt_tag).trim() === ''
      ) {
        draft.compatibility.craggemini_system_prompt_tag = normalizeCragGeminiSystemPromptTag(
          draft.compatibility.craggemini_system_prompt_tag,
        )
      }
      if (
        Object.prototype.hasOwnProperty.call(body.compatibility, 'craggemini_custom_agent_profile') ||
        draft.compatibility.craggemini_custom_agent_profile == null ||
        String(draft.compatibility.craggemini_custom_agent_profile).trim() === ''
      ) {
        draft.compatibility.craggemini_custom_agent_profile = normalizeCragGeminiCustomAgentProfile(
          draft.compatibility.craggemini_custom_agent_profile,
        )
      }
    }
    if (body.websocket) {
      draft.websocket = normalizeInferenceWebsocket({
        ...(draft.websocket || {}),
        ...body.websocket,
      })
    }
    if (body.codex) {
      const nextCodex = { ...(draft.codex || {}), ...body.codex }
      if (body.codex.pool && typeof body.codex.pool === 'object' && !Array.isArray(body.codex.pool)) {
        nextCodex.pool = { ...(draft.codex?.pool || {}), ...body.codex.pool }
      }
      if (hasCodexQuota) {
        nextCodex.quota = mergeOpenAIQuotaPolicy(draft.codex?.quota, body.codex.quota)
      }
      draft.codex = normalizeCodexRouting(nextCodex)
    }
    if (body.gemini) {
      draft.gemini = mergeGeminiRouting(draft.gemini, body.gemini)
    }
    if (body.anthropic) {
      draft.anthropic = mergeAnthropicRouting(draft.anthropic, body.anthropic)
    }
    if (body.vm) {
      const prev = draft.vm && typeof draft.vm === 'object' ? draft.vm : {}
      const next = { ...prev, ...body.vm }
      if (body.vm.smbios && typeof body.vm.smbios === 'object') {
        next.smbios = { ...(prev.smbios || {}), ...body.vm.smbios }
      }
      draft.vm = normalizeVmConfig(next)
    }
    if (body.oauth && Object.hasOwn(body.oauth, 'captcha_solver')) {
      draft.oauth = {
        ...(draft.oauth || {}),
        captcha_solver: mergeCaptchaSolverConfig(draft.oauth?.captcha_solver, body.oauth.captcha_solver),
      }
    }
    if (body.telemetry && typeof body.telemetry === 'object' && !Array.isArray(body.telemetry)) {
      const nextTelemetry = { ...(draft.telemetry || {}) }
      if (Object.hasOwn(body.telemetry, 'audit_retention_days')) {
        nextTelemetry.audit_retention_days = telemetryAuditRetentionDays({ telemetry: body.telemetry })
      }
      if (Object.hasOwn(body.telemetry, 'upload_interval_seconds')) {
        nextTelemetry.upload_interval_seconds = telemetryUploadInterval({ telemetry: body.telemetry })
      }
      if (Object.hasOwn(body.telemetry, 'default_enabled')) {
        nextTelemetry.default_enabled = body.telemetry.default_enabled === true
      }
      if (Object.hasOwn(body.telemetry, 'disable_nonessential_traffic')) {
        nextTelemetry.disable_nonessential_traffic = body.telemetry.disable_nonessential_traffic === true
      }
      draft.telemetry = nextTelemetry
    }
    applyOfficialCcRoutingBody(body, prevOfficialCc, { target: draft })
    applyHealthProbeRoutingBody(body, prevHealthProbe, { target: draft, applyLive: false })
    applyUsageProbeRoutingBody(body, prevUsageProbe, { target: draft, applyLive: false })
    applyQuotaCooldownRevalidationRoutingBody(body, prevQuotaCooldownRevalidation, {
      target: draft,
      applyLive: false,
    })
    applyWarmupRoutingBody(body, prevWarmup, { target: draft, applyLive: false })
    applyCragZombieGuardRoutingBody(body, prevCragZombieGuard, { target: draft, applyLive: false })
    applyDeadSlotReapRoutingBody(body, prevDeadSlotReap, { target: draft, applyLive: false })
    applyNotifyRoutingBody(body, prevNotify, { target: draft, applyLive: false })
    draft.tiers = normalizeTiers(
      body.tiers ? mergeTierMaps(prevTiers, body.tiers) : prevTiers,
      draft.quota,
      draft.concurrency,
    )
    syncTierDefaultsIntoRouting(draft)
    if (body.logging) {
      draft.logging = normalizeLoggingConfig({ ...(draft.logging || {}), ...body.logging })
    }
    if (body.credential_health !== undefined) {
      draft.credential_health = normalizeCredentialHealthPolicy({
        credential_health: {
          ...(draft.credential_health &&
          typeof draft.credential_health === 'object' &&
          !Array.isArray(draft.credential_health)
            ? draft.credential_health
            : {}),
          ...body.credential_health,
        },
      })
    }
    if (nextRedaction) {
      draft.redaction = nextRedaction
      await ensureRedaction(draft, { projectRoot: ctx.cfg.paths.project })
    }

    // Preserve Rust-owned `gemini.official_forward` written directly by `kin-gateway`
    // whenever a Node routing patch does not explicitly touch that subtree.
    const patchesOfficialForward =
      Boolean(body.gemini) &&
      typeof body.gemini === 'object' &&
      !Array.isArray(body.gemini) &&
      Object.hasOwn(body.gemini, 'official_forward')
    if (!patchesOfficialForward && ctx.routingConfigPath && fs.existsSync(ctx.routingConfigPath)) {
      try {
        const diskDoc = JSON.parse(fs.readFileSync(ctx.routingConfigPath, 'utf8'))
        const diskOfficial = diskDoc?.gemini?.official_forward
        if (diskOfficial && typeof diskOfficial === 'object' && !Array.isArray(diskOfficial)) {
          draft.gemini = {
            ...(draft.gemini && typeof draft.gemini === 'object' && !Array.isArray(draft.gemini) ? draft.gemini : {}),
            official_forward: diskOfficial,
          }
        }
      } catch {
        // Ignore unreadable/corrupt disk file; atomicWriteJson below will rewrite cleanly.
      }
    }

    fs.mkdirSync(path.dirname(ctx.routingConfigPath), { recursive: true })
    atomicWriteJson(ctx.routingConfigPath, draft, { mode: 0o600 })

    // Disk write succeeded: atomically publish new config and apply live monitor configs.
    const routingConfig = commitRoutingSnapshot(draft)
    if (body.health_probe != null) getHealth()?.setConfig(routingConfig.health_probe)
    if (body.usage_probe != null) getUsage()?.setConfig(routingConfig.usage_probe)
    if (body.quota_cooldown_revalidation != null) {
      getQuotaCooldownRevalidation()?.setConfig(routingConfig.quota_cooldown_revalidation)
    }
    if (body.warmup != null) getWarmup()?.setConfig(routingConfig.warmup)
    if (body.crag_zombie_guard != null) getCragZombieGuard()?.setConfig(routingConfig.crag_zombie_guard)
    if (body.dead_slot_reap != null) getDeadSlotReaper()?.setConfig?.(routingConfig.dead_slot_reap)
    if (body.notify != null) getNotify()?.setConfig(routingConfig.notify)
    if (body.logging) {
      ctx.requestLog.setConfig({
        mode: routingConfig.logging.mode,
        retainDays: routingConfig.logging.retain_days,
        debugRetainDays: routingConfig.logging.debug_retain_days,
        maxMb: routingConfig.logging.max_mb,
        mutedErrorClasses: routingConfig.logging.muted_error_classes,
      })
    }
    ctx.stickyRouter.reloadConfig(routingConfig)
    ctx.accountQuota.reloadConfig(routingConfig)
    getDailySessionGate()?.reloadConfig?.(routingConfig)
    getPool()?.reloadConfig?.(poolSchedulerConfig())
    const sessionSlotsApplied =
      body.inference && Object.hasOwn(body.inference, 'session_slots')
        ? applyRoutingSessionSlots(nextSessionSlots)
        : { updated: 0, skipped: 0 }
    const idleChanged = streamIdleTimeoutMs(routingConfig) !== prevIdleMs
    const requestBytesChanged = maxRequestBytes(routingConfig) !== prevRequestBytes
    const auditRetentionChanged = telemetryAuditRetentionDays(routingConfig) !== prevAuditRetention
    const intervalChanged = telemetryUploadInterval(routingConfig) !== prevUploadInterval
    // Body limit is applied once, when axum builds DefaultBodyLimit.
    const kernelPersona =
      compatibilityTouchesKernel(body.compatibility) ||
      inferenceTouchesKernel(body.inference) ||
      idleChanged ||
      requestBytesChanged ||
      auditRetentionChanged
        ? syncKernelPanelConfig(routingConfig)
        : null
    const reloadNeeded =
      idleChanged || requestBytesChanged
        ? reloadClaudeKernelsWhenIdle(routingConfig, { idleOnly: !requestBytesChanged })
        : 0
    const defaultEnabled = telemetryDefaultEnabled(routingConfig)
    const disableNonessential = telemetryDisableNonessentialTraffic(routingConfig)
    const disableNonessentialChanged = disableNonessential !== prevDisableNonessential
    const telemetrySync =
      intervalChanged || defaultEnabled !== prevDefaultEnabled || auditRetentionChanged || disableNonessentialChanged
        ? await syncTelemetryUploadInterval(routingConfig, {
            defaultEnabled,
            prevDefaultEnabled,
            disableNonessentialChanged,
            auditRetentionChanged,
            intervalChanged,
          })
        : null
    // Pool and failover settings hot-reload into the live scheduler and runner.
    // Rebuilding them would drop the seat book and queues while their requests
    // still run (the panel sends `failover` with every routing save).
    if (body.failover) ctx.failoverRunner?.reloadConfig?.(routingConfig.failover || {})
    const kernelReload = await reloadNeeded
    let geminiSync = null
    const nextCragGeminiPreset = normalizeCragGeminiPersonaPreset(
      routingConfig?.compatibility?.craggemini_persona_preset,
    )
    const nextCragGeminiAgentProfile = normalizeCragGeminiCustomAgentProfile(
      routingConfig?.compatibility?.craggemini_custom_agent_profile,
    )
    const cragGeminiPresetChanged =
      nextCragGeminiPreset !== prevCragGeminiPreset || nextCragGeminiAgentProfile !== prevCragGeminiAgentProfile
    const geminiHostPolicy = {
      ...(routingConfig.gemini && typeof routingConfig.gemini === 'object' ? routingConfig.gemini : {}),
      default_system_prompt_mode: nextCragGeminiPreset,
      default_custom_agent_profile: nextCragGeminiAgentProfile,
    }
    const geminiTouchesHost =
      body.gemini && typeof body.gemini === 'object' && Object.keys(body.gemini).some((key) => key !== 'waf_sanitizer')
    if (geminiTouchesHost) {
      try {
        getGeminiUsageProbe()?.reconfigure?.()
      } catch (err) {
        console.warn('[gemini-usage-probe] reconfigure failed', err?.message || err)
      }
      const hostCaller = ctx.callGeminiHost || callGeminiHost
      try {
        const res = await hostCaller('apply-policy', { policy: geminiHostPolicy })
        geminiSync = {
          ok: true,
          shards_updated: Number(res?.shards_updated || 0),
          shards_total: Number(res?.shards_total || 0),
        }
      } catch (error) {
        geminiSync = {
          ok: false,
          code: error?.code || 'gemini_host_unavailable',
        }
      }
    } else if (cragGeminiPresetChanged) {
      // Broadcast default_system_prompt_mode / default_custom_agent_profile asynchronously to all
      // online Gemini slots so craggemini rolling-prewarms the configured zero-inject agent (or
      // reverts to official_full) without blocking save.
      const hostCaller = ctx.callGeminiHost || callGeminiHost
      Promise.resolve()
        .then(() => hostCaller('apply-policy', { policy: geminiHostPolicy }))
        .catch((error) => {
          console.warn(
            '[gemini-policy-broadcast] apply-policy failed for default_system_prompt_mode=%s: %s',
            nextCragGeminiPreset,
            error?.code || error?.message || error,
          )
        })
    }
    // A save that does not carry a tier field must not push that field to the slots:
    // editing only `max_rpm` (or a patch with no `tiers` at all, as the usage-profile and
    // dataplane saves send) would otherwise also overwrite every inherited `maxConcurrency`.
    const includesTierField = (field) => TIER_KEYS.some((tier) => Object.hasOwn(body.tiers?.[tier] ?? {}, field))
    const notApplied = { default: 0, pro: 0, max: 0, skipped: 0 }
    try {
      return {
        concurrency: includesTierField('max_concurrency')
          ? applyRoutingTierConcurrency(routingConfig.tiers)
          : notApplied,
        rpm: includesTierField('max_rpm') ? applyRoutingTierRpm(routingConfig.tiers) : notApplied,
        session_slots: sessionSlotsApplied,
        openai_quota: hasCodexQuota
          ? applyRoutingOpenAIQuota(routingConfig.codex.quota)
          : { concurrency: 0, rpm: 0, sessions: 0, skipped: 0 },
        kernel_persona: kernelPersona,
        kernel_reload: kernelReload,
        telemetry_sync: telemetrySync,
        gemini_sync: geminiSync,
      }
    } catch (err) {
      console.error(
        JSON.stringify({
          event: 'routing_tier_apply_failed',
          error: String(err?.message || err),
        }),
      )
      return {
        concurrency: { skipped: 0 },
        rpm: { skipped: 0 },
        kernel_persona: kernelPersona,
        kernel_reload: kernelReload,
        telemetry_sync: telemetrySync,
        gemini_sync: geminiSync,
      }
    }
  }

  function loadRoutingConfig() {
    let raw
    try {
      raw = fs.readFileSync(ctx.routingConfigPath, 'utf8')
    } catch (error) {
      if (error?.code === 'ENOENT')
        throw new Error(`Routing config '${ctx.routingConfigPath}' not found`, { cause: error })
      throw new Error(`Routing config '${ctx.routingConfigPath}' unreadable: ${error?.message || error}`, {
        cause: error,
      })
    }
    try {
      const doc = JSON.parse(raw)
      doc.failover = { ...doc.failover, max_accounts_per_request: maxAccountsPerRequest(doc.failover) }
      const hasOpenAIQuota = Object.prototype.hasOwnProperty.call(doc.codex || {}, 'quota')
      doc.websocket = normalizeInferenceWebsocket(doc.websocket)
      doc.codex = normalizeCodexRouting(doc.codex)
      doc.gemini = normalizeGeminiRouting(doc.gemini)
      doc.anthropic = normalizeAnthropicRouting(doc.anthropic)
      doc.pool = normalizePoolRouting(doc.pool)
      doc.vm = normalizeVmConfig(doc.vm)
      doc.dead_slot_reap = normalizeDeadSlotReapConfig(doc.dead_slot_reap)
      doc.quota_cooldown_revalidation = normalizeQuotaCooldownRevalidationConfig(doc.quota_cooldown_revalidation)
      doc.credential_health = normalizeCredentialHealthPolicy(doc)
      doc.quota = {
        ...(doc.quota && typeof doc.quota === 'object' && !Array.isArray(doc.quota) ? doc.quota : {}),
        daily_session_gate: normalizeDailySessionGate(doc.quota?.daily_session_gate),
      }
      if (!hasOpenAIQuota) migrateLegacyOpenAIPolicies(doc)
      if (doc.batch_group != null) doc.batch_group = mergeBatchGroupConfig(doc.batch_group)
      if (doc.redaction != null) doc.redaction = normalizeRedaction(doc.redaction)
      if (
        doc.compatibility &&
        typeof doc.compatibility === 'object' &&
        !Array.isArray(doc.compatibility) &&
        (Object.prototype.hasOwnProperty.call(doc.compatibility, 'craggemini_system_placement') ||
          Object.prototype.hasOwnProperty.call(doc.compatibility, 'craggemini_system_prompt_tag') ||
          Object.prototype.hasOwnProperty.call(doc.compatibility, 'craggemini_custom_agent_profile'))
      ) {
        doc.compatibility = {
          ...doc.compatibility,
          ...(Object.prototype.hasOwnProperty.call(doc.compatibility, 'craggemini_system_placement')
            ? {
                craggemini_system_placement: normalizeCragGeminiSystemPlacement(
                  doc.compatibility.craggemini_system_placement,
                ),
              }
            : {}),
          ...(Object.prototype.hasOwnProperty.call(doc.compatibility, 'craggemini_system_prompt_tag')
            ? {
                craggemini_system_prompt_tag: normalizeCragGeminiSystemPromptTag(
                  doc.compatibility.craggemini_system_prompt_tag,
                ),
              }
            : {}),
          ...(Object.prototype.hasOwnProperty.call(doc.compatibility, 'craggemini_custom_agent_profile')
            ? {
                craggemini_custom_agent_profile: normalizeCragGeminiCustomAgentProfile(
                  doc.compatibility.craggemini_custom_agent_profile,
                ),
              }
            : {}),
        }
      }
      return doc
    } catch (error) {
      throw new Error(`Routing config '${ctx.routingConfigPath}' has invalid JSON: ${error?.message || error}`, {
        cause: error,
      })
    }
  }

  function migrateLegacyOpenAIPolicies(doc) {
    const quota = normalizeOpenAIQuotaPolicy(doc.codex?.quota)
    for (const summary of listVms(ctx.cfg.paths.project)) {
      if (!isCodexVm(summary)) continue
      const stored = getVm(ctx.cfg.paths.project, summary.id, { mergeRuntime: false })
      if (!stored) continue
      const policy = stored.policy || {}
      const nextPolicy = { ...policy }
      let vmChanged = false
      const preserve = (field, override, fallback) => {
        if (policy[override] === true) return
        const raw = policy[field]
        const present = Object.prototype.hasOwnProperty.call(policy, field) && raw !== null && raw !== ''
        const value = field === 'maxConcurrency' && raw === 0 ? 2 : raw
        if (!present || typeof value !== 'number' || !Number.isFinite(value) || !Number.isInteger(value) || value < 0) {
          if (nextPolicy[field] !== fallback || nextPolicy[override] !== false) {
            nextPolicy[field] = fallback
            nextPolicy[override] = false
            vmChanged = true
          }
          return
        }
        if (value !== fallback) {
          if (nextPolicy[field] !== value || nextPolicy[override] !== true) vmChanged = true
          nextPolicy[field] = value
          nextPolicy[override] = true
          return
        }
        if (nextPolicy[field] !== fallback || nextPolicy[override] !== false) vmChanged = true
        nextPolicy[field] = fallback
        nextPolicy[override] = false
      }
      preserve('maxConcurrency', 'concurrencyOverride', quota.max_concurrency)
      preserve('maxRpm', 'rpmOverride', quota.max_rpm)
      preserve('maxSessions', 'sessionsOverride', quota.max_sessions)
      if (vmChanged) {
        atomicWriteJson(
          path.join(ctx.cfg.paths.project, 'vms', `${summary.id}.json`),
          {
            ...stored,
            policy: nextPolicy,
          },
          { mode: 0o600 },
        )
      }
    }
    const canonical = normalizeCodexRouting(doc.codex)
    doc.codex = canonical
    atomicWriteJson(ctx.routingConfigPath, doc, { mode: 0o600 })
  }

  function poolSchedulerConfig() {
    const routingConfig = getRouting()
    return {
      ...(routingConfig.pool || {}),
      fable_max_per_account: Number(routingConfig.concurrency?.fable_max_per_account ?? 4),
      default_session_slots: normalizeSessionSlots(routingConfig.inference?.session_slots),
      default_max_per_account: Number(routingConfig.concurrency?.default_max_per_account ?? 2),
    }
  }

  function storedAccountTier({ accountId = null, vmId = null, vm = null } = {}) {
    let tier = vm?.claude?.account_tier || null
    if (!tier && vmId) {
      try {
        tier = getVm(ctx.cfg.paths.project, vmId)?.claude?.account_tier || null
      } catch {}
    }
    if (!tier && accountId) {
      try {
        tier = ctx.accountQuota.repo.get(accountId)?.unified?.account_tier || null
      } catch {}
    }
    return String(tier || '').toLowerCase()
  }

  function initPoolRuntime({ startMaintenance = true } = {}) {
    getPool()?.stopMaintenance()
    const routingConfig = getRouting()
    const runtimeRepo = new AccountRuntimeRepo()
    const attemptsRepo = new RequestAttemptsRepo()
    setRuntimeRepo(runtimeRepo)
    setAttemptsRepo(attemptsRepo)
    ctx.accountQuota.attachRuntimeRepo(runtimeRepo)
    // On PostgreSQL, `request_attempts` retention runs periodically off-main-thread
    // inside `runRetentionCleanupAsync` (`ctid` batches) instead of a blocking boot DELETE.
    if (attemptsRepo.db?.engine !== 'postgres') {
      try {
        attemptsRepo.cleanup(routingConfig?.logging?.retain_days || 7)
      } catch {}
    }
    const poolScheduler = new PoolScheduler({
      projectRoot: ctx.cfg.paths.project,
      stickyRouter: ctx.stickyRouter,
      accountQuota: ctx.accountQuota,
      runtimeRepo,
      workerHealth: rustKernelHealth,
      getRouting,
      config: poolSchedulerConfig(),
    })
    setPool(poolScheduler)
    if (startMaintenance) poolScheduler.startMaintenance()
    ctx.accountQuota.onQuotaCooldownCleared = () => {
      try {
        poolScheduler.notifyCapacity()
      } catch {}
    }
    const rateLimitService = new RateLimitService({
      runtimeRepo,
      accountQuota: ctx.accountQuota,
      config: routingConfig.rate_limit || {},
      onUsageProbe: ({ vmId }) => {
        if (!vmId || typeof ctx.probeUsageOne !== 'function') return
        Promise.resolve(ctx.probeUsageOne(vmId)).catch(() => {})
      },
    })
    poolScheduler.rateLimitService = rateLimitService
    const failoverRunner = new FailoverRunner({
      scheduler: poolScheduler,
      stickyRouter: ctx.stickyRouter,
      attemptsRepo,
      rateLimitService,
      config: routingConfig.failover || {},
      onProxyFailure: (vmId, reason) => {
        ctx.proxyPool.reportRuntimeFailure(vmId, reason)
      },
      onFablePlanDenied: ({ selected, policy }) => {
        const accountId = selected?.accountId
        if (accountId && selected?.model) {
          try {
            if (policy?.reason === 'fable_credits_required') {
              ctx.accountQuota.markFableCreditsRequired(accountId, selected.model)
            } else {
              ctx.accountQuota.markModelUnsupported(accountId, selected.model)
            }
          } catch {}
        }
      },
      onFableSuccess: ({ selected, model }) => {
        const accountId = selected?.accountId
        if (accountId) {
          try {
            // Model access is not subscription evidence (Pro may also have it).
            ctx.accountQuota.clearModelUnsupported(accountId, model)
          } catch {}
        }
      },
      onCredentialFailure: ({ selected, policy }) => {
        if (!selected?.vmId) return
        const vmPath = path.join(ctx.cfg.paths.project, 'vms', `${selected.vmId}.json`)
        const deadSlotReapConfig = getRouting()?.dead_slot_reap
        const tracker = getLifecycleTracker()
        if (policy?.reason === 'oauth_revoked' || policy?.reason === 'oauth_invalid_grant') {
          try {
            markVmRefreshError(
              vmPath,
              {
                error: {
                  code: policy.reason === 'oauth_revoked' ? 'oauth_revoked' : 'invalid_grant',
                  message:
                    policy.reason === 'oauth_revoked'
                      ? 'OAuth access token has been revoked'
                      : 'OAuth credential was rejected',
                },
              },
              { lifecycleTracker: tracker, deadSlotReapConfig, actor: 'system' },
            )
          } catch {}
          return
        }
        if (policy?.reason === 'oauth_no_refresh' && shouldMarkMissingRefresh(selected.vm)) {
          markUnschedulable(
            ctx.cfg.paths.project,
            selected.vmId,
            'oauth_no_refresh',
            { message: policy?.detail?.message || 'OAuth credential has no refresh_token' },
            { lifecycleTracker: tracker, deadSlotReapConfig, actor: 'system' },
          )
        }
      },
      // Org refusal: 不可调度 even over the operator's "on"; only an operator action reopens it.
      onSchedulePause: ({ selected, policy }) => {
        if (!selected?.vmId) return
        const rawReason = policy?.reason || 'organization_disabled'
        const canonicalReason = rawReason === 'account_disabled' ? 'organization_disabled' : rawReason
        markUnschedulable(
          ctx.cfg.paths.project,
          selected.vmId,
          canonicalReason,
          {
            ...policy?.detail,
            ...(rawReason !== canonicalReason ? { original_reason: rawReason } : {}),
            account_id: selected.accountId || null,
            at: new Date().toISOString(),
          },
          {
            lifecycleTracker: getLifecycleTracker(),
            deadSlotReapConfig: getRouting()?.dead_slot_reap,
            actor: 'system',
          },
        )
      },
    })
    setFailover(failoverRunner)
  }

  return {
    persistRoutingPatch,
    applyOfficialCcRoutingBody,
    applyHealthProbeRoutingBody,
    applyUsageProbeRoutingBody,
    applyQuotaCooldownRevalidationRoutingBody,
    applyWarmupRoutingBody,
    applyDeadSlotReapRoutingBody,
    applyNotifyRoutingBody,
    applyRoutingConcurrency,
    applyRoutingTierConcurrency,
    applyRoutingTierRpm,
    applyRoutingOpenAIQuota,
    syncTierDefaultsIntoRouting,
    loadRoutingConfig,
    poolSchedulerConfig,
    initPoolRuntime,
    applyVmConcurrency,
    applyVmRpm,
    applyVmMaxSessions,
    migrateLegacyOpenAIPolicies,
    applyVmSessionSlots,
    inheritVmScheduling,
    applyVmQuotaOverride,
    storedAccountTier,
    vmTierKey,
  }
}
