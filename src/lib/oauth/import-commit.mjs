/**
 * Commit an imported OAuth / API-key / setup-token grant onto a slot.
 * Reuses the ready native slot for credential installation. Starts an unavailable
 * slot, or reloads a genuinely changed proxy binding; bootstrap follows persist.
 */
import fs from 'node:fs'
import path from 'node:path'
import { atomicWriteJson, withVmLock } from '../vm/vm-file.mjs'
import { normalizeWarmupConfig, startWarmup } from '../pool/account-warmup.mjs'
import {
  adoptVmProxyBinding,
  bindVmProxy,
  getVm,
  persistAccountTier,
  persistVmSubscription,
  persistVmSubscriptionProfile,
  isCodexVm,
  patchVmRecord,
} from '../vm/vm-registry.mjs'
import { isSlotProxyDesynced } from '../vm/vm-runtime.mjs'
import { reloadSlotReady, startSlotReady } from '../vm/slot-runtime.mjs'
import { resolveImportProxy } from '../vm/proxy-resolve.mjs'
import { collectSlotIdentity } from '../vm/guest-identity.mjs'
import { importWorkerCredential, syncClaudeClientCredentials } from '../transport/go-worker-client.mjs'
import {
  notifyRustKernelSlotReset,
  rustKernelHealth,
  rustKernelProcessUp,
  rustKernelReachable,
  rustKernelBusy,
} from '../transport/rust-kernel-client.mjs'
import {
  requestKernelReloadWhenIdle,
  restartRustKernel,
  wrapHopInflight,
  writeKernelConfig,
} from '../transport/rust-kernel-supervisor.mjs'
import { activeCragManifestForSlot, supportsSlotMachineProfileKernel } from '../vm/slot-engine.mjs'
import {
  credentialModeFromOauth,
  credentialModeOfVm,
  canOfficialCc,
  canOfficialUsage,
  isOfficialSetupTokenMode,
  isSetupTokenMode,
} from './credential-mode.mjs'
import { resolveAuthScheme } from './auth-scheme.mjs'
import { flattenOauthIdentity, normalizeSubscriptionType } from './oauth-identity.mjs'
import { persistOauthToVm, syncSlotClaudeProfileJson, wipeSlotSessionAndTelemetryState } from './oauth-credentials.mjs'
import { ensureVmSlotMachineProfile, toPublicSlotMachineProfile } from '../identity/slot-machine-profile.mjs'
import {
  fingerprintDir,
  pushLiveSlotTimezoneSync,
  syncSlotIdentityTimezoneAndPreset,
} from '../identity/slot-computer.mjs'
import { resetSlotSessionState } from '../protocol/issued-tool-replay.mjs'
import { scheduleOfficialCcBootstrap } from './official-cc-bootstrap.mjs'
import { syncTierConcurrencyIfInherited } from '../pool/quota-tiers.mjs'
import { slotHost } from '../vm/slot-host.mjs'
import { slotHome } from '../vm/slot-identity.mjs'
import { writeSlotSeedFiles } from '../vm/slot-seed.mjs'
import { formatNodeKey } from '../scheduler/scheduler-runtime.mjs'
import { deriveCredentialKey } from '../stats/credential-lifecycle-tracker.mjs'
import { finishOAuthImport } from './guest-oauth-helper.mjs'

export function createImportCommit(ctx) {
  const warn = (stage, err) => {
    const logger = ctx.logger || console
    logger.warn?.(`[import-commit] ${stage} failed: ${err?.message || err}`)
  }

  function routing() {
    return typeof ctx.getRoutingConfig === 'function' ? ctx.getRoutingConfig() : ctx.routingConfig
  }

  function rebindOauthAccount(vm) {
    const uuid = vm?.claude?.account_uuid
    if (!uuid || !vm?.id) return
    ctx.accountQuota?.rebindToVm?.(uuid, vm.id, { email: vm.claude?.email || null })
  }

  function requireSlotProxy(existing, body = {}) {
    const resolved = resolveImportProxy({
      vm: existing,
      proxyPool: ctx.proxyPool,
      overrideUrl: body.proxy_url || null,
    })
    const allowProxyBypass = process.env.KIN_CRS_MOCK === '1' && body.require_proxy === false
    if (!resolved.ok && !allowProxyBypass) {
      const message =
        resolved.reason === 'ipv6_disabled'
          ? 'IPv6 已关闭，请在设置 → SOCKS5 开启 IPv6 代理出口'
          : resolved.reason === 'proxy_unavailable'
            ? '虚拟机 SOCKS5 不可用，请先更换或探测代理再转换凭证'
            : '虚拟机未绑定 SOCKS5，请先分配代理再转换凭证'
      return { ok: false, status: 400, message, resolved }
    }
    return { ok: true, proxyUrl: resolved.proxyUrl, resolved }
  }

  function importedCredentialFromOauth(oauth, existing) {
    const mode = credentialModeFromOauth(oauth)
    const auth_scheme = resolveAuthScheme({
      mode,
      auth_scheme: oauth.auth_scheme || oauth.authScheme,
      extra: oauth.extra,
    })
    const identity = flattenOauthIdentity(oauth)
    if (mode === 'apikey') {
      const apiKey = String(oauth.api_key || oauth.apiKey || oauth.access_token || oauth.accessToken || '').trim()
      return {
        type: 'apikey',
        mode: 'apikey',
        api_key: apiKey,
        access_token: apiKey,
        refresh_token: null,
        expires_at: null,
        base_url: oauth.base_url || oauth.baseUrl || 'https://api.anthropic.com',
        email: identity.email || existing.claude?.email || null,
        account_uuid: identity.account_uuid || existing.claude?.account_uuid || null,
        org_uuid: identity.org_uuid || existing.claude?.org_uuid || null,
        scopes: [],
        auth_scheme,
      }
    }
    return {
      type: mode,
      mode,
      access_token: oauth.access_token || oauth.accessToken,
      refresh_token: oauth.refresh_token || oauth.refreshToken || null,
      expires_at:
        oauth.expires_at ||
        oauth.expiresAt ||
        (oauth.expires_in ? Math.floor(Date.now() / 1000) + Number(oauth.expires_in) : null),
      email: identity.email || existing.claude?.email || null,
      account_uuid: identity.account_uuid || existing.claude?.account_uuid || null,
      org_uuid: identity.org_uuid || existing.claude?.org_uuid || null,
      subscription_type: identity.subscription_type,
      rate_limit_tier: identity.rate_limit_tier,
      account_tier: normalizeSubscriptionType(existing?.claude?.account_tier) || 'pro',
      scopes: Array.isArray(oauth.scopes)
        ? oauth.scopes
        : String(oauth.scope || '')
            .split(/\s+/)
            .filter(Boolean),
      auth_scheme,
    }
  }

  function probeIfTierUnconfirmed(vmId, fallbackMode = null) {
    if (typeof ctx.probeUsageOne !== 'function') return
    const currentVm = getVm(ctx.cfg.paths.project, vmId)
    if (!currentVm) return
    const src = String(
      currentVm.account_tier_source ?? currentVm.claude?.account_tier_source ?? 'default',
    ).toLowerCase()
    if (src === 'profile' || src === 'usage') return
    const effectiveMode = credentialModeOfVm(currentVm) || fallbackMode
    if (!effectiveMode || !canOfficialUsage(effectiveMode)) return
    Promise.resolve(ctx.probeUsageOne(vmId)).catch(() => {})
  }

  function officialCcStatsHandler(vmId, accountUuid = null) {
    const startedAt = Date.now()
    const initialAccountId = accountUuid || getVm(ctx.cfg.paths.project, vmId)?.claude?.account_uuid || vmId
    const resetGenerations = ctx.accountQuota?.resetGenerations?.(initialAccountId) || null
    return (stats) => {
      const savedSubscription = persistVmSubscriptionProfile(ctx.cfg.paths.project, vmId, stats?.subscription_profile)
      if (stats?.subscription_type || stats?.email || stats?.account_uuid || stats?.org_uuid) {
        const updatedVm = persistVmSubscription(ctx.cfg.paths.project, vmId, stats, { accountUuid })
        if (!savedSubscription && updatedVm?.claude?.account_uuid && updatedVm?.claude?.org_uuid) {
          persistVmSubscriptionProfile(ctx.cfg.paths.project, vmId, stats?.subscription_profile)
        }
        const discoveredEmail = updatedVm?.claude?.email || stats?.email || null
        if (discoveredEmail) {
          const targetAccId = updatedVm?.claude?.account_uuid || accountUuid || stats?.account_uuid || null
          if (targetAccId) {
            try {
              ctx.accountQuota?.rebindToVm?.(targetAccId, vmId, { email: discoveredEmail })
            } catch (err) {
              warn(`rebindEmail(${vmId})`, err)
            }
          }
          try {
            ctx.slotRegistry?.syncSlotMetadata?.({ rawId: vmId, provider: 'anthropic', email: discoveredEmail })
          } catch (err) {
            warn(`slotRegistry.sync(${vmId})`, err)
          }
          try {
            const active = ctx.lifecycleTracker?.getSlotLifecycleSummary?.(vmId)
            if (active && (!active.email || active.email !== discoveredEmail)) {
              ctx.lifecycleTracker?.onCredentialLoaded?.({
                slotId: vmId,
                provider: 'anthropic',
                credentialKey: active.credential_key,
                authMethod: active.auth_method,
                externalAccountId: targetAccId || null,
                email: discoveredEmail,
                ownerUserId: updatedVm?.owner_user_id || null,
              })
            }
          } catch (err) {
            warn(`lifecycle.syncEmail(${vmId})`, err)
          }
        }
      }
      const accountId = accountUuid || getVm(ctx.cfg.paths.project, vmId)?.claude?.account_uuid || vmId
      if (stats?.five_hour || stats?.seven_day || stats?.seven_day_oi || stats?.extra_usage) {
        try {
          ctx.accountQuota.ingestOAuthUsage(
            accountId,
            { usage_status: 200, ok: true, ...stats },
            {
              startedAt,
              ...(accountId === initialAccountId && resetGenerations ? { resetGenerations } : {}),
            },
          )
        } catch (err) {
          warn(`ingestOAuthUsage(${vmId})`, err)
        }
      }
      if (
        (stats?.account_tier === 'pro' || stats?.account_tier === 'max') &&
        (stats?.limits_present === true || stats?.account_tier_source === 'profile')
      ) {
        const source = stats.account_tier_source === 'profile' ? 'profile' : 'usage'
        try {
          ctx.accountQuota.setAccountTier(accountId, stats.account_tier, { source })
        } catch (err) {
          warn(`setAccountTier(${vmId})`, err)
        }
        try {
          persistAccountTier(ctx.cfg.paths.project, vmId, stats.account_tier, { source })
        } catch (err) {
          warn(`persistAccountTier(${vmId})`, err)
        }
        try {
          syncTierConcurrencyIfInherited({
            vm: getVm(ctx.cfg.paths.project, vmId),
            vmId,
            tier: stats.account_tier,
            routingConfig: routing(),
            accountQuota: ctx.accountQuota,
            applyVmConcurrency: ctx.applyVmConcurrency,
            applyVmRpm: ctx.applyVmRpm,
          })
        } catch (err) {
          warn(`applyVmConcurrency(${vmId})`, err)
        }
      } else {
        probeIfTierUnconfirmed(vmId)
      }
    }
  }

  async function commitImportedOauthGrant({
    vmId,
    vmPath,
    existing,
    oauth,
    source,
    name,
    skipOfficialCc = false,
    fromNativeLogin = false,
    actor = null,
    loadSource = null,
  }) {
    const prevUuid = existing.claude?.account_uuid || existing.account_uuid || null
    const prevEmail =
      String(existing.claude?.email || existing.email || '')
        .trim()
        .toLowerCase() || null
    const importedCredential = importedCredentialFromOauth(oauth, existing)
    const nextUuid = importedCredential.account_uuid || null
    const nextEmail =
      String(importedCredential.email || '')
        .trim()
        .toLowerCase() || null
    let accountSwapped =
      !isCodexVm(existing) &&
      Boolean(
        (prevUuid && nextUuid && prevUuid !== nextUuid) ||
          (!prevUuid && prevEmail && nextEmail && prevEmail !== nextEmail),
      )
    if (!isCodexVm(existing) && (nextUuid || nextEmail || existing.machine_profile)) {
      const profileEnsured = ensureVmSlotMachineProfile(existing, {
        accountUuid: nextUuid,
        email: importedCredential.email || null,
        orgUuid: importedCredential.org_uuid || null,
        timezoneHint: existing.proxy?.geo?.timezone || existing.timezone || undefined,
      })
      if (profileEnsured.accountChanged && (prevUuid || prevEmail)) {
        accountSwapped = true
      }
      if (profileEnsured.profile) {
        if (profileEnsured.profile.timezone) existing.timezone = profileEnsured.profile.timezone
        if (profileEnsured.profile.locale) existing.locale = profileEnsured.profile.locale
      }
    }
    const slotDir = path.join(ctx.cfg.paths.project, 'vms', vmId)
    const workerExec = {
      vmId,
      vm: existing,
      homeDir: path.join(slotDir, 'cli-home'),
    }
    if (accountSwapped) {
      try {
        await (slotHost(existing).wipeSlotCredentials?.(existing, slotDir) ??
          slotHost(existing).clearSlotState?.(existing, slotDir))
      } catch (err) {
        console.warn(`[import-commit] vm=${vmId} wipeSlotCredentials failed before swap: ${err?.message || err}`)
      }
      wipeSlotSessionAndTelemetryState(slotDir)
    }
    if (!isCodexVm(existing) && existing.machine_profile?.device_id) {
      try {
        syncSlotClaudeProfileJson(workerExec.homeDir, existing, {
          workDir: '/run/kin/work',
          containerHome: slotHome(existing),
          wipeAccountState: accountSwapped,
        })
      } catch {}
    }
    const bound = ctx.proxyPool?.getProxyForVm?.(vmId)
    if (bound) {
      // Re-bind even when the id already matches: a prior stale write may have
      // left proxy_cli_enabled=false on a bound slot (#332).
      bindVmProxy(ctx.cfg.paths.project, vmId, bound)
      adoptVmProxyBinding(existing, getVm(ctx.cfg.paths.project, vmId))
    }
    // The native login terminal has already authenticated in the live guest. Saving its grant
    // must not depend on (or restart) an inference worker that may still be waiting for credentials.
    const probeKernelHealth = typeof ctx.rustKernelHealth === 'function' ? ctx.rustKernelHealth : rustKernelHealth
    let liveKernelHealth = null
    if (!fromNativeLogin && process.env.KIN_CRS_MOCK !== '1') {
      const desynced = isSlotProxyDesynced(existing, ctx.cfg.paths.project)
      const legacy = slotHost(existing).native || isCodexVm(existing)
      liveKernelHealth = legacy ? null : await probeKernelHealth(workerExec)
      const ready = legacy
        ? !!existing.runtime?.worker_socket && fs.existsSync(existing.runtime.worker_socket)
        : rustKernelReachable(liveKernelHealth) || rustKernelBusy(liveKernelHealth)
      if (desynced || !ready) {
        const prepare = desynced || legacy ? reloadSlotReady : startSlotReady
        const boot = await prepare(existing, ctx.cfg.paths.project, {
          routing: routing(),
          allowMissingCredential: true,
        })
        if (!boot.ok) {
          return { ok: false, status: 502, error: { code: 'worker_start_failed', message: boot.error } }
        }
        // Schedule state is reopened by the credential write below (operator import).
        const written = patchVmRecord(ctx.cfg.paths.project, vmId, {
          runtime: boot.runtime,
          status: 'running',
        })
        if (written) Object.assign(existing, written)
        else {
          existing.runtime = boot.runtime
          existing.status = 'running'
        }
        workerExec.vm = existing
        if (!legacy) {
          liveKernelHealth = await probeKernelHealth(workerExec).catch(() => liveKernelHealth)
        }
      }
    }
    const activeCragManifest = !isCodexVm(existing)
      ? activeCragManifestForSlot(ctx.cfg.paths.project, existing, workerExec.homeDir)
      : null
    const observedCaps = liveKernelHealth?.capabilities || existing?.workerStatus?.capabilities || null
    const observedVersion = liveKernelHealth?.software_version || liveKernelHealth?.version || null
    const kernelSupportsMachineProfile =
      fromNativeLogin &&
      !activeCragManifest &&
      !rustKernelProcessUp(liveKernelHealth) &&
      !Array.isArray(observedCaps) &&
      !observedVersion
        ? Boolean(existing.machine_profile)
        : supportsSlotMachineProfileKernel({
            manifest: activeCragManifest,
            capabilities: observedCaps,
            version: observedVersion,
          })
    const includeMachineProfile =
      !isCodexVm(existing) && Boolean(existing.machine_profile) && kernelSupportsMachineProfile
    if (includeMachineProfile) {
      importedCredential.machineProfile = toPublicSlotMachineProfile(existing.machine_profile)
    } else {
      delete importedCredential.machineProfile
    }
    const importCred =
      typeof ctx.importWorkerCredential === 'function' ? ctx.importWorkerCredential : importWorkerCredential
    let workerImport = null
    for (let attempt = 0; attempt < 30; attempt++) {
      workerImport = await importCred(workerExec, importedCredential, { includeMachineProfile })
      if (workerImport.ok) break
      if (process.env.KIN_CRS_MOCK === '1') break
      await new Promise((resolve) => setTimeout(resolve, 100))
    }
    if (!workerImport.ok) {
      return {
        ok: false,
        status: workerImport.status || 502,
        error: {
          type: 'worker_error',
          code: 'worker_credential_import_failed',
          message: workerImport.error?.message || 'Go slot worker rejected credential import',
        },
      }
    }
    let warmupStarted = false
    await withVmLock(vmPath, () => {
      const mode = importedCredential.mode || credentialModeFromOauth(oauth)
      const setupRegistration =
        isOfficialSetupTokenMode(mode) ||
        (isSetupTokenMode(mode) && (oauth.oauth_registration === 'console' || oauth.flavor === 'setup_token'))
      persistOauthToVm(
        vmPath,
        {
          ...importedCredential,
          source: source || oauth.source || 'sessionKey-cookie-auth',
          mode,
          type: importedCredential.type || importedCredential.mode,
          oauth_registration: setupRegistration ? 'console' : 'oauth',
        },
        {
          acceptLiveGrant: true,
          operatorImport: true,
          lifecycleTracker: ctx.lifecycleTracker || null,
          actor: actor || 'operator',
        },
      )
      try {
        const accountId = importedCredential.account_uuid || existing.claude?.account_uuid || vmId
        ctx.accountQuota?.clearGrantRevokeLeftover?.(accountId)
        ctx.poolScheduler?.clearAuthCooldownFor?.(vmId, accountId)
        ctx.poolScheduler?.clearGrantRevokeCooldownFor?.(vmId, accountId)
      } catch (err) {
        warn(`clearCooldown(${vmId})`, err)
      }
      try {
        rebindOauthAccount({ ...existing, ...JSON.parse(fs.readFileSync(vmPath, 'utf8')), id: vmId })
      } catch (err) {
        warn(`rebindOauthAccount(${vmId})`, err)
      }
      // Warm-up onboarding: a fresh or swapped Claude account starts (or restarts)
      // the rpm ramp when routing.warmup.enabled is true. Same-account credential
      // refreshes (nextUuid === prevUuid) leave an in-flight warm-up untouched.
      try {
        const warmupCfg = normalizeWarmupConfig(routing()?.warmup)
        if (warmupCfg.enabled && nextUuid && nextUuid !== prevUuid && !isCodexVm(existing)) {
          const vmRecord = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
          startWarmup(vmRecord, { targetRpm: warmupCfg.target_rpm, config: warmupCfg })
          atomicWriteJson(vmPath, vmRecord, { mode: 0o600 })
          if (typeof ctx.accountQuota?.setMaxRpm === 'function') {
            ctx.accountQuota.setMaxRpm(nextUuid, warmupCfg.target_rpm, { override: true })
          } else {
            ctx.accountQuota?.setMaxRpmForVm?.(vmId, warmupCfg.target_rpm, { override: true })
          }
          warmupStarted = true
        }
      } catch (err) {
        warn(`startWarmup(${vmId})`, err)
      }
      const refreshed = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
      if (name && refreshed.name !== name) {
        const written = patchVmRecord(ctx.cfg.paths.project, vmId, { name })
        Object.assign(existing, written || refreshed, { name })
      } else {
        Object.assign(existing, refreshed)
      }
    })
    try {
      const provider = isCodexVm(existing) ? 'openai' : 'anthropic'
      const email = existing.claude?.email || importedCredential.email || null
      const ensuredSlot = ctx.slotRegistry?.ensureSlot?.({
        rawId: vmId,
        provider,
        email,
        displayName: existing.name || null,
      })
      if (ctx.lifecycleTracker && !isCodexVm(existing)) {
        const mode = importedCredential.mode || existing.claude?.mode || credentialModeFromOauth(oauth)
        const credKey =
          deriveCredentialKey({
            provider: 'anthropic',
            accountUuid: existing.claude?.account_uuid || importedCredential.account_uuid || null,
            email,
            secretMaterial:
              importedCredential.api_key ||
              importedCredential.refresh_token ||
              importedCredential.access_token ||
              oauth?.refresh_token ||
              oauth?.access_token ||
              null,
            authMethod: mode,
          }) || `anthropic:slot:${vmId}`
        ctx.lifecycleTracker.onCredentialLoaded({
          slotId: vmId,
          provider: 'anthropic',
          credentialKey: credKey,
          authMethod: mode,
          externalAccountId: existing.claude?.account_uuid || importedCredential.account_uuid || null,
          email,
          ownerUserId: existing.owner_user_id || null,
          loadSource: loadSource || source || oauth?.source || (fromNativeLogin ? 'native_login' : 'oauth_import'),
          actor: actor || 'operator',
          state: 'ok',
          isHealthy: existing.schedulable !== false,
          slotCode: ensuredSlot?.slot_code || null,
        })
      }
    } catch (err) {
      warn(`lifecycle(${vmId})`, err)
    }
    workerExec.vm = existing
    if (!isCodexVm(existing)) {
      try {
        syncSlotClaudeProfileJson(workerExec.homeDir, existing, {
          workDir: '/run/kin/work',
          containerHome: slotHome(existing),
          wipeAccountState: false,
        })
      } catch {}
      if (existing.machine_profile?.timezone && existing.timezone !== existing.machine_profile.timezone) {
        const patchedTz = patchVmRecord(ctx.cfg.paths.project, vmId, {
          timezone: existing.machine_profile.timezone,
          ...(existing.machine_profile.locale ? { locale: existing.machine_profile.locale } : {}),
        })
        if (patchedTz) Object.assign(existing, patchedTz)
        else {
          existing.timezone = existing.machine_profile.timezone
          if (existing.machine_profile.locale) existing.locale = existing.machine_profile.locale
        }
      }
      if (fs.existsSync(fingerprintDir(ctx.cfg.paths.project, vmId))) {
        try {
          const tzSync = syncSlotIdentityTimezoneAndPreset(ctx.cfg.paths.project, existing, {
            timezone: existing.timezone,
            locale: existing.locale,
          })
          if (tzSync?.ok && existing.status === 'running' && existing.runtime?.type === 'kvm') {
            await pushLiveSlotTimezoneSync(ctx.cfg.paths.project, existing, tzSync).catch((err) => {
              console.warn(`[import-commit] vm=${vmId} pushLiveSlotTimezoneSync failed: ${err?.message || err}`)
            })
          }
        } catch {}
      }
      try {
        writeSlotSeedFiles(ctx.cfg.paths.project, existing, null, { routing: routing() })
      } catch {}
      let kernelCfgRes = null
      if (!slotHost(existing).native) {
        try {
          kernelCfgRes = writeKernelConfig(ctx.cfg.paths.project, existing, {
            routing: routing(),
            publish: !fromNativeLogin,
            capabilities: liveKernelHealth?.capabilities || null,
          })
        } catch {}
      }
      try {
        await slotHost(existing).syncClaudeProfile?.(existing, slotDir)
      } catch (err) {
        console.warn(`[import-commit] vm=${vmId} syncClaudeProfile failed: ${err?.message || err}`)
      }
      if (accountSwapped) {
        const nextSlotEpoch = (Number(existing.slot_epoch) || 0) + 1
        try {
          const patchedEpoch = patchVmRecord(ctx.cfg.paths.project, vmId, { slot_epoch: nextSlotEpoch })
          if (patchedEpoch) Object.assign(existing, patchedEpoch)
          else existing.slot_epoch = nextSlotEpoch
        } catch {
          existing.slot_epoch = nextSlotEpoch
        }
        try {
          const rt = typeof ctx.getSchedulerRuntime === 'function' ? ctx.getSchedulerRuntime() : ctx.schedulerRuntime
          await rt?.deleteSticky?.({ node_type: 'claude_vm', node_id: vmId })
        } catch {}
        resetSlotSessionState({ vmId, accountId: prevUuid, vmEpoch: existing.slot_epoch })
      }
      if (warmupStarted) {
        try {
          const rt = typeof ctx.getSchedulerRuntime === 'function' ? ctx.getSchedulerRuntime() : ctx.schedulerRuntime
          await rt?.syncConfigNow?.('warmup_start')
        } catch {}
      }
      const clientSync = await syncClaudeClientCredentials(workerExec)
      if (!clientSync.ok) return clientSync
      const rtForHealth =
        typeof ctx.getSchedulerRuntime === 'function' ? ctx.getSchedulerRuntime() : ctx.schedulerRuntime
      void rtForHealth
        ?.notifyCredentialReplaced?.(formatNodeKey('claude_vm', vmId), { source: 'refresh' })
        .catch(() => {})
      if (existing.schedulable !== false) {
        try {
          const rt = typeof ctx.getSchedulerRuntime === 'function' ? ctx.getSchedulerRuntime() : ctx.schedulerRuntime
          if (typeof rt?.unrestNode === 'function') {
            await rt.unrestNode(formatNodeKey('claude_vm', vmId))
          } else {
            ctx.poolScheduler?.unrestVmNode?.(vmId)
          }
        } catch (err) {
          warn(`unrestNode(${vmId})`, err)
        }
      }
      let kernelHealthForSwap = liveKernelHealth
      if (accountSwapped && !kernelHealthForSwap && !slotHost(existing).native && process.env.KIN_CRS_MOCK !== '1') {
        // Native login avoids probing/starting idle workers on initial login,
        // but when swapping accounts on a live CRAG kernel its PrincipalController
        // stays locked to the previous account_uuid until reset + restarted.
        kernelHealthForSwap = await probeKernelHealth(workerExec, { timeoutMs: 800 }).catch(() => null)
      }
      const livePrincipalUuid = String(
        kernelHealthForSwap?.principal_account_uuid || kernelHealthForSwap?.principal?.principal_account_uuid || '',
      ).trim()
      const principalDrifted = Boolean(
        livePrincipalUuid && nextUuid && livePrincipalUuid.toLowerCase() !== String(nextUuid).trim().toLowerCase(),
      )
      const liveKernelUp = rustKernelReachable(kernelHealthForSwap) || rustKernelBusy(kernelHealthForSwap)
      if ((accountSwapped || principalDrifted) && !slotHost(existing).native && process.env.KIN_CRS_MOCK !== '1') {
        const notifyReset =
          typeof ctx.notifyRustKernelSlotReset === 'function'
            ? ctx.notifyRustKernelSlotReset
            : notifyRustKernelSlotReset
        const restartKernel = typeof ctx.restartRustKernel === 'function' ? ctx.restartRustKernel : restartRustKernel
        if (liveKernelUp || !fromNativeLogin) {
          try {
            const resetRes = await notifyReset(workerExec, { wipeDisk: true, health: kernelHealthForSwap })
            if (resetRes && resetRes.ok === false && !resetRes.skipped) {
              console.warn(
                `[import-commit] vm=${vmId} notifyRustKernelSlotReset failed after account swap: ${resetRes.error || resetRes.status || 'unknown'}`,
              )
            }
          } catch (err) {
            console.warn(
              `[import-commit] vm=${vmId} notifyRustKernelSlotReset threw after account swap: ${err?.message || err}`,
            )
          }
        }
        if (liveKernelUp) {
          const activeJobs =
            wrapHopInflight(workerExec) +
            Number(kernelHealthForSwap?.active || 0) +
            Number(kernelHealthForSwap?.waiting || 0) +
            Number(kernelHealthForSwap?.active_requests || 0)
          if (rustKernelBusy(kernelHealthForSwap) || activeJobs > 0) {
            requestKernelReloadWhenIdle(workerExec, {
              restart: (exec) => restartKernel(exec, { routing: routing(), timeoutMs: 15_000 }),
              requireLiveKernel: true,
            })
          } else {
            try {
              const restartRes = await restartKernel(workerExec, { routing: routing(), timeoutMs: 15_000 })
              if (restartRes && restartRes.ok === false) {
                console.warn(
                  `[import-commit] vm=${vmId} restartRustKernel failed after account swap: ${restartRes.error || restartRes.reason || 'unknown'}`,
                )
              }
            } catch (err) {
              console.warn(
                `[import-commit] vm=${vmId} restartRustKernel threw after account swap: ${err?.message || err}`,
              )
            }
          }
        }
      }
      const mode = importedCredential.mode || credentialModeFromOauth(oauth)
      const ccUnsupported = !slotHost(existing).supports('official_cc')
      const skipCc = skipOfficialCc || ccUnsupported || !canOfficialCc(mode)
      const routingConfig = routing()
      const scheduleCcBootstrap =
        typeof ctx.scheduleOfficialCcBootstrap === 'function'
          ? ctx.scheduleOfficialCcBootstrap
          : scheduleOfficialCcBootstrap
      const officialCc = skipCc
        ? {
            scheduled: false,
            reason: ccUnsupported
              ? 'remote_unsupported'
              : skipOfficialCc
                ? 'credential_edit'
                : 'credential_mode_unsupported',
          }
        : scheduleCcBootstrap({
            vmId,
            projectRoot: ctx.cfg.paths.project,
            force: true,
            collectIdentity: collectSlotIdentity,
            onStats: officialCcStatsHandler(vmId, existing.claude?.account_uuid),
            onSettled: () => probeIfTierUnconfirmed(vmId, mode),
            routingFile: ctx.routingConfigPath,
            config: routingConfig?.official_cc,
            credentialMode: mode,
            incomingOauth: {
              account_uuid: importedCredential.account_uuid,
              email: importedCredential.email,
            },
          })
      if (!officialCc?.scheduled && canOfficialUsage(mode) && typeof ctx.probeUsageOne === 'function') {
        Promise.resolve(ctx.probeUsageOne(vmId)).catch(() => {})
      }
      return { ok: true, existing, client_sync: clientSync, official_cc_bootstrap: officialCc }
    }
    if (warmupStarted) {
      try {
        const rt = typeof ctx.getSchedulerRuntime === 'function' ? ctx.getSchedulerRuntime() : ctx.schedulerRuntime
        await rt?.syncConfigNow?.('warmup_start')
      } catch (err) {
        warn(`syncConfigNow(${vmId})`, err)
      }
    }
    const clientSync = await syncClaudeClientCredentials(workerExec)
    if (!clientSync.ok) return clientSync
    const rtForHealth = typeof ctx.getSchedulerRuntime === 'function' ? ctx.getSchedulerRuntime() : ctx.schedulerRuntime
    void rtForHealth?.notifyCredentialReplaced?.(formatNodeKey('codex_vm', vmId), { source: 'refresh' }).catch(() => {})
    if (existing.schedulable !== false) {
      try {
        const rt = typeof ctx.getSchedulerRuntime === 'function' ? ctx.getSchedulerRuntime() : ctx.schedulerRuntime
        if (typeof rt?.unrestNode === 'function') {
          await rt.unrestNode(formatNodeKey('codex_vm', vmId))
        } else {
          ctx.poolScheduler?.unrestCodexNode?.(vmId)
        }
      } catch (err) {
        warn(`unrestNode(${vmId})`, err)
      }
    }
    return {
      ok: true,
      existing,
      client_sync: clientSync,
      official_cc_bootstrap: { scheduled: false, reason: 'gpt_slot' },
    }
  }
  async function commitImportedOauth(options) {
    let result
    try {
      result = await commitImportedOauthGrant(options)
      return result
    } finally {
      const observerError = await finishOAuthImport(options.oauth, result?.ok === true)
      if (observerError && result) result.telemetry_error = observerError
    }
  }

  return {
    commitImportedOauth,
    requireSlotProxy,
    importedCredentialFromOauth,
    officialCcStatsHandler,
    rebindOauthAccount,
  }
}
