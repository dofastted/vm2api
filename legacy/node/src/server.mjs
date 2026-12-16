import { createGeminiInferenceEvidence } from './lib/gemini/inference-evidence.mjs'
/**
 * vm2api — Node control plane.
 * Inference data plane: one long-lived Go slot worker per VM
 * (slot SOCKS5 + OAuth owner + SSE terminal validation).
 * The gateway converts protocols, schedules the account pool with bounded
 * failover, and never talks to Anthropic on the inference path. After a live
 * OAuth import it may spawn official Claude Code once (slot SOCKS5) to seed
 * ~/.claude.json and complete a plan turn.
 */
import { spawn, spawnSync } from 'node:child_process'
import {
  CONTROLLER_DRAINING,
  CONTROLLER_STANDBY,
  handoverRole,
  isOverlap,
  setHandoverRole,
  setOverlap,
  markExclusive,
  deferredKeys,
  deferUntilExclusive,
} from './lib/core/handover.mjs'
import {
  createForeignLoad,
  exportLiveLoad,
  foreignLoadPath,
  startLoadReader,
  startLoadWriter,
} from './lib/pool/foreign-load.mjs'
import http from 'node:http'
import fs from 'node:fs'
import path from 'node:path'
import { loadConfig, reloadActiveVm, resolveProjectConfigFile, routingConfigFile } from './lib/core/config.mjs'
import { createGeminiCragSubscription } from './lib/gemini/subscription.mjs'
import { createGeminiScheduler } from './lib/gemini/scheduler.mjs'
import {
  createGeminiSlotPrefs,
  mergeGeminiSlotPrefsIntoEnvs,
  syncGeminiSlotPrefsFromRegistry,
} from './lib/gemini/slot-prefs.mjs'
import {
  createGeminiPanelUsageProbeMonitor,
  createGeminiPublicHandler,
  createGeminiTerminal,
  formatGoogleModelList,
  geminiKeyAllowsPath,
  geminiProxyEgressOptionsFor,
  geminiProxyFor,
  geminiProxyIpFor,
  googleModelEntry,
  callGeminiHost,
  isGeminiPublicPath,
  isGeminiResponsesCompactPath,
  isGeminiSharedPath,
  parseGeminiGeneratePath,
  parseGeminiModelGetPath,
  parseMasterPinnedGeminiEnvId,
  runGeminiLoopbackTestChat,
  checkGeminiAccounts,
  warmGeminiEnvironments,
} from './lib/gemini/routes.mjs'
import {
  extractApiKey,
  timingSafeEqualStr,
  createRateLimiter,
  verifyPanelSession,
  verifyPanelSessionAsync,
  resolveActivePanelSessionSubject,
  configurePanelSessionStore,
  flushPanelSessionsAsync,
  extractPanelToken,
  attachPanelAuth,
  getPanelAdmin,
} from './lib/core/security.mjs'
import { loadModelPolicy } from './lib/protocol/model-policy.mjs'
import { loadGeminiModelPolicy } from './lib/protocol/gemini-model-policy.mjs'
import { gatewayModelCatalog } from './lib/protocol/models.mjs'
import { codexUnifiedForUsageProbe } from './lib/protocol/codex-usage.mjs'
import {
  createCredentialRefreshMonitor,
  normalizeCredentialRefreshConfig,
} from './lib/oauth/credential-refresh-monitor.mjs'
import { createKernelWatchdog, normalizeKernelWatchdogConfig } from './lib/transport/kernel-watchdog.mjs'
import { createSlotCapacityReconciler } from './lib/vm/slot-capacity-reconciler.mjs'
import { configureSlotCapacity } from './lib/vm/slot-capacity.mjs'
import { ensureSlotSubscriptionType } from './lib/oauth/oauth-credentials.mjs'
import { ensureRemoteOfficialCredentialLink } from './lib/cluster/remote-slot-files.mjs'
import { createCliNodeGuard } from './lib/vm/cli-node-guard.mjs'

import { createSlotBridgeHealer, powerOnSlot, recoverSlot, reviveDownSlots } from './lib/vm/slot-recovery.mjs'
import {
  createCragZombieGuard,
  isCragZombieGuardSchedulable,
  isCragZombieGuardTarget,
  normalizeCragZombieGuardConfig,
} from './lib/vm/crag-zombie-guard.mjs'
import { createDeadSlotReaper, normalizeDeadSlotReapConfig } from './lib/vm/dead-slot-reaper.mjs'
import { kernelFaults, rustKernelHealth, triggerRustKernelSlotReset } from './lib/transport/rust-kernel-client.mjs'
import {
  getCodexKernelMode,
  reconcileSharedCodexAccountsVerified,
  recycleStaleCodexKernels,
  stopAllCodexKernels,
  stopSharedCodexKernel,
} from './lib/transport/codex-kernel-supervisor.mjs'
import { slotExec, stopSlot } from './lib/vm/slot-runtime.mjs'
import { fillVmTimezoneFromExit } from './lib/vm/proxy-timezone.mjs'
import { reconcileRebindEgressStaleHolds } from './lib/vm/proxy-egress-guard.mjs'
import { releaseKernelInstallSafetyHold, resumePendingKernelInstalls } from './lib/vm/kernel-install.mjs'
import { createUsageProbeMonitor, normalizeUsageProbeConfig } from './lib/oauth/usage-probe-monitor.mjs'
import { createWarmupMonitor } from './lib/pool/warmup-monitor.mjs'
import { normalizeWarmupConfig } from './lib/pool/account-warmup.mjs'
import { createCatalogMonitor } from './lib/admin/catalog-monitor.mjs'
import { normalizeOfficialCcConfig } from './lib/oauth/official-cc-bootstrap.mjs'
import { invalidateLiveCredentialCache } from './lib/admin/panel-live-credentials.mjs'
import { normalizeHealthProbeConfig, createHealthProbeMonitor, HEALTH_REAL_HEADER } from './lib/admin/health-probe.mjs'
import {
  normalizeNotifyConfig,
  createNotifyMonitor,
  createSchedulerPoolSnapshot,
  dispatchNotify,
} from './lib/admin/notify.mjs'
import { collectOperationalSnapshot, createCragLicenseScan } from './lib/admin/notify/snapshot.mjs'
import { NotifyAuditRepo } from './lib/db/repos/notify-audit-repo.mjs'
import { localDisk, localDisks } from './lib/cluster/local-status.mjs'
import { snapshotVmConnectivity } from './lib/admin/vm-connectivity.mjs'
import { resolveSelfLoopbackBaseUrl, runVmTestChat } from './lib/admin/vm-test-chat.mjs'
import { VmTestScheduleRunner } from './lib/admin/vm-test-schedule.mjs'
import {
  preheatNextWindowEnd,
  preheatRenewEpisodeKey,
  preheatWindowStateLikeServer,
} from './lib/admin/vm-test-preheat-window.mjs'
import { StickyRouter } from './lib/pool/sticky-router.mjs'
import { AccountQuota } from './lib/pool/account-quota.mjs'
import { CodexRuntimeStore, setActiveCodexRuntimeStore } from './lib/pool/codex-runtime-store.mjs'
import { normalizeTiers } from './lib/pool/quota-tiers.mjs'
import { ApiKeyStore, makeApiKeyGateError } from './lib/admin/api-keys.mjs'
import {
  filterModelsForPoolAccess,
  keyScopeFromRequest,
  keyTierPolicyFromRecord,
  resolvePoolAccessForKey,
} from './lib/admin/key-scope.mjs'
import { requestedPoolIdFromHeaders } from './lib/protocol/pool-prompt-policy.mjs'
import { ownerScopeFromRequest } from './lib/admin/resource-owner.mjs'
import { filterModelCatalogForKey } from './lib/admin/key-models.mjs'
import { GroupsRepo } from './lib/db/repos/groups-repo.mjs'
import { SchedulerPoolsRepo } from './lib/db/repos/scheduler-pools-repo.mjs'
import { GeminiOwnersRepo } from './lib/db/repos/gemini-owners-repo.mjs'
import { bootstrapSchedulerPools } from './lib/db/repos/scheduler-pools-repo.mjs'
import { createSchedulerRuntime, formatNodeKey, parseNodeKey } from './lib/scheduler/scheduler-runtime.mjs'
import {
  createCodexQuotaCooldownRevalidation,
  normalizeQuotaCooldownRevalidationConfig,
} from './lib/scheduler/quota-cooldown-revalidation.mjs'
import { queryOpenaiQuota } from './lib/oauth/openai-quota.mjs'
import { codexUserAgentOverride, normalizeCodexRouting } from './lib/protocol/codex-route.mjs'
import { createDailySessionGate } from './lib/pool/daily-session-gate.mjs'
import { SettingsRepo } from './lib/db/repos/settings-repo.mjs'
import { ApiEndpointStore } from './lib/admin/api-endpoints.mjs'
import { ApiScheduler } from './lib/pool/api-scheduler.mjs'
import { apiScheduleScope, resolveInferenceBackend } from './lib/pool/api-protocol.mjs'
import { bootApiKernel, apiKernelPaths, apiKernelSnapshot } from './lib/transport/api-kernel-client.mjs'
import { PanelUserStore } from './lib/admin/panel-users.mjs'
import { RequestLogStore } from './lib/admin/request-log.mjs'
import { EvidenceStore, isAccountEndReason } from './lib/admin/evidence-store.mjs'
import {
  bindVmProxy,
  listVms,
  getVm,
  getActiveVmId,
  markUnschedulable,
  migrateHistoricalVmRecords,
  reconcileProxyScheduleHold,
  isCodexVm,
  setVmRegistryTrackers,
  syncCodexQuotaSchedule,
  waitForSlotDrain,
} from './lib/vm/vm-registry.mjs'
import { getCragLicense } from './lib/vm/crag-license.mjs'
import { createCragSubscription } from './lib/vm/crag-subscription.mjs'
import { createCragRuntimeInventory } from './lib/vm/crag-runtime-inventory.mjs'
import { configureCragRuntimeAdmission } from './lib/vm/slot-runtime-admission.mjs'
import {
  inspectClusterPayloadChanges,
  refreshClusterSlotPayloads,
  refreshNodeSlotPayload,
  syncRemoteSlotRestartPolicy,
} from './lib/cluster/remote-slot.mjs'
import { installedCragV2Root } from './lib/vm/wrap-cli-runtime.mjs'
import { makeClientOverload429Error, makeError, ErrorType, ErrorCode } from './lib/core/errors.mjs'
import * as panel from './lib/admin/panel-api.mjs'
import { ProxyPool } from './lib/vm/proxy-pool.mjs'
import { ensureProxyEgress, proxyEgressReadyAsync } from './lib/vm/egress.mjs'
import { syncIpv6ProxyEgress } from './lib/vm/proxy-policy-runtime.mjs'
import { GATEWAY_CAPABILITIES } from './lib/vm/execution-context.mjs'
import { isTelemetryPath, telemetryInterceptResponse } from './lib/identity/telemetry-rewrite.mjs'
import { openDatabaseAsync, closeDatabaseAsync, getDb, getDbEngine, getPgPool, isDbOpen } from './lib/db/database.mjs'
import { startDashboardAggregator, stopDashboardAggregator } from './lib/db/pg/dashboard-aggregator.mjs'
import { startPgLogWriter, stopPgLogWriter } from './lib/db/pg/pg-log-writer.mjs'
import { closeCacheRuntime, getCacheRuntime, snapshotCacheMetrics } from './lib/cache/index.mjs'
import { armWriteBehind, flushWrites } from './lib/db/write-behind.mjs'
import { DISTILL_RULES_SETTING, loadDistillRulesFromSettings } from './lib/core/distill-detect.mjs'
import { JevUsageRepo } from './lib/db/repos/jev-usage-repo.mjs'
import { RefusalDeviceBlocksRepo } from './lib/db/repos/refusal-device-blocks-repo.mjs'
import { RefusalGuardsRepo } from './lib/db/repos/refusal-guards-repo.mjs'
import { installJevUsageRecorder } from './lib/protocol/jev-usage.mjs'
import { jevHealthSnapshot, readJevConfig } from './lib/protocol/jev-intercept.mjs'
import { initVmDbSync, stopVmWatch } from './lib/vm/vm-db-sync.mjs'
import { BackupService } from './lib/admin/backup-service.mjs'
import { ensureRedaction, stopRedaction } from './lib/redaction/runtime.mjs'
import { ClusterNodesRepo } from './lib/db/repos/cluster-nodes-repo.mjs'
import { ClusterManager } from './lib/cluster/cluster-manager.mjs'
import { createHostMemoryPressure, installHostMemoryPressure } from './lib/cluster/host-memory-pressure.mjs'
import { createClusterRoutes } from './lib/cluster/cluster-routes.mjs'
import { bindPlacement, isNativeNodeVm, nodeImageBuildRunning, warmNodeSlotImages } from './lib/cluster/placement.mjs'
import { ClusterError } from './lib/cluster/ssh-link.mjs'
import { nodeEgressProxyUrl, startNodeEgressSocks } from './lib/cluster/node-egress-socks.mjs'
import { createSlotShell } from './lib/vm/slot-shell.mjs'
import { createSlotDesktop } from './lib/vm/slot-desktop.mjs'
import { atomicWriteJson, vmLockBusy, withVmLock } from './lib/vm/vm-file.mjs'
import { slotImageSpec } from './lib/cluster/slot-image.mjs'
import { OS_CATALOG } from './lib/vm/os-catalog.mjs'
import { isKvmRuntime } from './lib/vm/runtime-kind.mjs'
import { slotHost } from './lib/vm/slot-host.mjs'
import { resolveKernelDataplane } from './lib/vm/slot-engine.mjs'
import { createIssuedToolReplayStore, resetSlotSessionState } from './lib/protocol/issued-tool-replay.mjs'
import {
  assertCragSubscriptionTarget,
  isCragSubscriptionSlotEnabled,
  refreshSlotGuestBinDir,
  syncLocalSlotRestartPolicies,
} from './lib/vm/vm-runtime.mjs'

import {
  PROACTIVE_REFRESH_SKEW_MS,
  classifyCredentialRefresh,
  clearUpgradeRequired,
  markVmRefreshError,
  refreshErrorCodeOf,
  mirrorWorkerCredentialsToVm,
  setOauthDeadSlotReapConfigGetter,
  setOauthLifecycleTracker,
  stripWorkerCredentialEmail,
} from './lib/oauth/oauth-credentials.mjs'
import { createSlotIdentityRegistry } from './lib/vm/slot-code.mjs'
import { setCodexSlotTrackers } from './lib/vm/codex-slot.mjs'
import { createCredentialLifecycleTracker } from './lib/stats/credential-lifecycle-tracker.mjs'
import { normalizeCredentialMode } from './lib/oauth/credential-mode.mjs'
import {
  ensureWorkerCredential,
  probeWorkerAttemptGuard,
  repairLocalCredentialLink,
} from './lib/transport/go-worker-client.mjs'
import { requestKernelReloadWhenIdle, stopAllRustKernels } from './lib/transport/rust-kernel-supervisor.mjs'
import { applyHttpServerTimeouts, createRespond, handleHttpClientError, parseRequestUrl } from './lib/http/respond.mjs'
import { corsHeadersForRequest } from './lib/http/cors.mjs'
import { isConsoleEntry, shouldSkipWebDistPath, tryServeWebDist } from './lib/http/web-dist.mjs'
import {
  createGracefulShutdown,
  resolveDrainTimeoutMs,
  resolveEmbeddedControlPlanePolicy,
  runBoundedShutdownPhase,
} from './lib/http/graceful-shutdown.mjs'
import { createRoutingRuntime } from './lib/admin/routing-runtime.mjs'
import { createImportCommit } from './lib/oauth/import-commit.mjs'
import { createHandleProtocol } from './lib/protocol/handle-protocol.mjs'
import { createHandleAgentSessions } from './lib/protocol/handle-agent-sessions.mjs'
import { createResponsesWsHandler } from './lib/protocol/responses-ws.mjs'
import {
  COUNT_TOKENS_MODES,
  countTokensEnabled,
  handleUserCountTokens,
  handleUserUsage,
} from './lib/protocol/user-count-tokens.mjs'
import { createKeySelfHandler, KEY_SELF_PATHS } from './lib/protocol/key-self.mjs'
import { createPanelHandler, syncInstalledKernels } from './lib/admin/panel-routes.mjs'
import { IntegrationTokenStore } from './lib/admin/integration-tokens.mjs'
import { createIntegrationHandler } from './lib/admin/integration-routes.mjs'
import { AfoBackendModeStore } from './lib/afo/backend-mode.mjs'
import { SupplierTagStore } from './lib/afo/supplier-tags.mjs'
import { AfoKeyMetaStore, resolveAfoBuyerResourceScope } from './lib/afo/key-meta.mjs'
import { GeminiMockStore } from './lib/afo/gemini-mock.mjs'
import {
  createCragShopHandler,
  createGeminiCragShopHandler,
  isCragShopPath,
  isGeminiCragShopPath,
  sessionBuyerOwner,
} from './lib/admin/crag-shop.mjs'

const FEATURES = [
  'passthrough',
  'stream',
  'verified-stream',
  'protocol-convert',
  'go-slot-worker',
  'account-pool-failover',
  'tools',
  'client-workspace',
  'api-direct-kernel',
  'account_usage',
]
/** FEATURES for a request, which is the only place the count_tokens switch can be read.
 *
 * `pub` below is written to config/gateway-v2.public.json once at startup, so it keeps
 * the static list: a file produced at boot cannot describe a switch the operator flips
 * at runtime, and advertising either answer there would be wrong half the time.
 */
const featuresNow = () => (countTokensEnabled(routingConfig) ? [...FEATURES, 'count_tokens'] : FEATURES)
const LIMITATIONS = {
  client_tools: 'kept in native Messages and executed by the caller',
  images: 'all native Messages image blocks are forwarded by the Go slot worker',
  multi_turn_native: 'full Messages history is preserved for every account attempt',
  claude_session: 'sticky commits only after a terminally verified response',
  kernel: 'one Docker container and one long-lived Go worker per slot; not a KVM guest',
  workspace: 'client only; VM/Claude-CLI inference has been removed',
  forward: 'Rust kernel uses slot egress (SOCKS5 or local) with no Go hop',
  oauth: 'the Go slot worker Refresher.Ensure is the sole refresh manager and uses the same slot SOCKS5',
  realtime_stream:
    'account failover stops after the first downstream business event; verified mode buffers to message_stop',
}

const cfg = loadConfig()
if (!getPanelAdmin().password) {
  throw new Error('VM2API_ADMIN_PASSWORD must be set; insecure default panel credentials are disabled')
}
// Egress state lives under the project root even when SQLite uses KIN_DATA_DIR.
const stateDir = path.join(cfg.paths.project, 'data')
const embeddedControlPlanePolicy = resolveEmbeddedControlPlanePolicy(process.env)
const GATEWAY_EMBEDDED = embeddedControlPlanePolicy.embedded
const inheritedLockFd = GATEWAY_EMBEDDED ? undefined : process.env.VM2API_BOOTSTRAP_LOCK_FD
// Blue/green deploys: KIN_STANDBY=1 boots the HTTP server, DB and api-kernel but defers every
// background job that mutates shared state (credential refresh, watchdogs, cluster links,
// restart-policy sync ...) until SIGUSR2. Two live controllers would otherwise race on token
// rotation. The old controller stops its jobs in beforeDrain, so activate the new one after SIGTERM.
// KIN_STANDBY_ACTIVE_FILE: written by the deploy script once this controller was activated, so a
// container restart after cutover boots straight into the active role instead of waiting for SIGUSR2.
const STANDBY =
  process.env.KIN_STANDBY === '1' &&
  !(process.env.KIN_STANDBY_ACTIVE_FILE && fs.existsSync(process.env.KIN_STANDBY_ACTIVE_FILE))
const BLUEGREEN = process.env.KIN_STANDBY === '1'
const standbyTasks = []
let standbyActive = !STANDBY
if (STANDBY) setHandoverRole('standby')
function runAtActivation(name, fn) {
  if (!STANDBY || standbyActive) return fn()
  standbyTasks.push({ name, fn })
  return undefined
}
let activating = false
let foreignLoadReader = null
let foreignLoadWriter = null
async function activateStandby(reason = 'signal') {
  if (standbyActive || activating) return false
  activating = true
  // The leader released the lock on SIGUSR1; wait briefly in case its release is still in flight.
  const lock = await controlPlaneFlock(['-w', String(Number(process.env.KIN_STANDBY_LOCK_WAIT_SEC) || 30), '-E', '75'])
  activating = false
  if (lock.status !== 0) {
    console.error(
      JSON.stringify({ event: 'standby-activate-failed', reason: lock.status === 75 ? 'lock_busy' : lock.stderr }),
    )
    return false
  }
  standbyActive = true
  setHandoverRole('leader')
  // The old controller is still finishing its streams: hold back anything that would cut them,
  // and count its live requests and seats against capacity until it has gone.
  setOverlap(true)
  try {
    const foreign = createForeignLoad({ scheduler: poolScheduler, accountQuota, apiKeys: apiKeyStore })
    schedulerRuntime?.setExternalLoadProvider?.(() => foreign.snapshot()?.vms || {})
    foreignLoadReader = startLoadReader({
      file: foreignLoadPath(dataDir),
      foreign,
      // Ends the overlap on its own if the deploy script never sends SIGHUP (watcher killed, host reboot).
      onGone: () => {
        console.log(JSON.stringify({ event: 'handover-peer-gone' }))
        void runExclusivePass()
      },
    })
  } catch (e) {
    console.warn('[handover] foreign load reader failed', e?.message || e)
  }
  console.log(JSON.stringify({ event: 'standby-activate', reason, tasks: standbyTasks.map((t) => t.name) }))
  for (const { name, fn } of standbyTasks.splice(0)) {
    try {
      const out = fn()
      if (out && typeof out.catch === 'function')
        out.catch((e) => console.warn(`[standby] ${name} failed`, e?.message || e))
    } catch (e) {
      console.warn(`[standby] ${name} failed`, e?.message || e)
    }
  }
  if (dailySessionGate?.getConfig?.().enabled) {
    try {
      const hydrated =
        getDbEngine() === 'postgres' && getPgPool?.()
          ? await dailySessionGate.hydrateAsync()
          : dailySessionGate.hydrate()
      if (hydrated?.loaded) {
        console.log(
          `[standby] daily session gate re-hydrated: loaded=${hydrated.loaded} day=${hydrated.window?.dayKey} tz=${hydrated.window?.timezone}`,
        )
      }
    } catch (e) {
      console.warn('[standby] daily session gate re-hydration failed', e?.message || e)
    }
  }
  if (schedulerRuntime) {
    try {
      await schedulerRuntime.promoteToLeader({ rebootstrap: true, startDrain: true })
    } catch (e) {
      console.warn('[standby] scheduler-runtime promote failed; scheduling backoff retry', e?.message || e)
      const retryDelaysMs = [1_000, 2_000, 4_000, 8_000, 15_000]
      let retryIdx = 0
      let cancelled = false
      let retryTimer = null
      onLeaderStop(() => {
        cancelled = true
        if (retryTimer) {
          clearTimeout(retryTimer)
          retryTimer = null
        }
      })
      const schedulePromoteRetry = () => {
        if (cancelled || retryIdx >= retryDelaysMs.length) return
        const delayMs = retryDelaysMs[retryIdx]
        retryIdx += 1
        retryTimer = setTimeout(async () => {
          retryTimer = null
          if (cancelled) return
          try {
            await schedulerRuntime.promoteToLeader({ rebootstrap: true, startDrain: true })
            console.log(`[standby] scheduler-runtime promote recovered on retry #${retryIdx}`)
          } catch (retryErr) {
            console.warn(`[standby] scheduler-runtime promote retry #${retryIdx} failed`, retryErr?.message || retryErr)
            schedulePromoteRetry()
          }
        }, delayMs)
        retryTimer.unref?.()
      }
      schedulePromoteRetry()
    }
  }
  console.log(JSON.stringify({ event: 'standby-activated' }))
  return true
}
const syncWrapAtStartup =
  inheritedLockFd !== undefined &&
  process.env.VM2API_BOOTSTRAP_WRAP_CHANGED === '1' &&
  process.env.KIN_AUTO_SYNC_WRAP === '1'
delete process.env.VM2API_BOOTSTRAP_LOCK_FD
delete process.env.VM2API_BOOTSTRAP_WRAP_CHANGED
fs.mkdirSync(stateDir, { recursive: true })
// Bootstrap passes the same open file description through exec, without releasing the lock.
// Node marks inherited fds close-on-exec, so helpers do not extend the owner's lifetime.
// When hosted inside Rust `kin-gateway` (`KIN_GATEWAY_EMBEDDED=1`), PID 1 exclusively owns
// `VM2API_BOOTSTRAP_LOCK_FD=9` and coordinates `SIGUSR1`/`SIGUSR2` flock handoffs.
const controlPlaneFd = GATEWAY_EMBEDDED
  ? null
  : inheritedLockFd === undefined
    ? fs.openSync(stateDir, fs.constants.O_RDONLY | fs.constants.O_DIRECTORY)
    : Number(inheritedLockFd)
if (!GATEWAY_EMBEDDED && inheritedLockFd !== undefined) {
  const actual = fs.fstatSync(controlPlaneFd, { bigint: true })
  const expected = fs.statSync(stateDir, { bigint: true })
  if (actual.dev !== expected.dev || actual.ino !== expected.ino) {
    throw new Error('vm2api_control_plane_lock_failed: bootstrap fd does not identify project data')
  }
}
// A standby boots next to the leader and takes the lock only at activation (after the leader's SIGUSR1).
if (!GATEWAY_EMBEDDED && !STANDBY) {
  const lock = spawnSync('flock', ['-n', '-E', '75', '3'], {
    stdio: ['ignore', 'ignore', 'pipe', controlPlaneFd],
    encoding: 'utf8',
  })
  if (lock.status !== 0) {
    fs.closeSync(controlPlaneFd)
    if (lock.status === 75) throw new Error('vm2api_control_plane_already_running: stop the other controller first')
    throw new Error(`vm2api_control_plane_lock_failed: ${lock.error?.message || lock.stderr?.trim() || lock.signal}`)
  }
}
// flock(1) on fd 3 acts on our open file description, so the lock stays with this process.
function controlPlaneFlock(args) {
  if (GATEWAY_EMBEDDED) return Promise.resolve({ status: 0, stderr: '' })
  return new Promise((resolve) => {
    const child = spawn('flock', [...args, '3'], { stdio: ['ignore', 'ignore', 'pipe', controlPlaneFd] })
    let stderr = ''
    child.stderr.on('data', (d) => {
      stderr += d
    })
    child.on('error', (e) => resolve({ status: -1, stderr: e.message }))
    child.on('exit', (status) => resolve({ status, stderr: stderr.trim() }))
  })
}
fs.mkdirSync(cfg.paths.captures, { recursive: true })

const allowRate = createRateLimiter({
  capacity: cfg.limits.rate_capacity,
  refillPerSec: cfg.limits.rate_refill,
})

// --- Persistent store (PostgreSQL or SQLite) ---
const dataDir = cfg.paths.data || path.join(cfg.paths.root, 'data')
await openDatabaseAsync({ dataDir, pooled: true, enableAggregator: false })
armWriteBehind(getDb())
if (getDbEngine() === 'postgres' && getPgPool()) {
  startPgLogWriter(getPgPool())
  await new SettingsRepo().warmCacheAsync().catch(() => {})
}
const jevUsageRepo = new JevUsageRepo()
const refusalDeviceBlocksRepo = new RefusalDeviceBlocksRepo()
const refusalGuardsRepo = new RefusalGuardsRepo()
installJevUsageRecorder((event) => jevUsageRepo.record(event))
const distillRulesFile = resolveProjectConfigFile('distill-rules.json', cfg.paths.project)
try {
  cfg.distill = await loadDistillRulesFromSettings(getDb(), getCacheRuntime(), { file: distillRulesFile })
} catch (e) {
  console.warn('[distill] boot load from settings failed', e?.message || e)
}
let refreshingDistill = false
let pendingDistillRefresh = false
const refreshDistillFromSettings = async () => {
  if (refreshingDistill) {
    pendingDistillRefresh = true
    return
  }
  refreshingDistill = true
  try {
    do {
      pendingDistillRefresh = false
      if (!isDbOpen()) break
      cfg.distill = await loadDistillRulesFromSettings(getDb(), getCacheRuntime(), { file: distillRulesFile })
    } while (pendingDistillRefresh)
  } catch (e) {
    console.warn('[distill] settings sync refresh failed', e?.message || e)
  } finally {
    refreshingDistill = false
  }
}
const unsubDistillInvalidation = getCacheRuntime().client.onInvalidate((payload) => {
  const keys = Array.isArray(payload?.keys) ? payload.keys : []
  const prefixes = Array.isArray(payload?.prefixes) ? payload.prefixes : []
  const hitsDistillKey = keys.some(
    (k) =>
      k === `entity:setting:${DISTILL_RULES_SETTING}` ||
      (k.startsWith('entity:setting:') && k.endsWith(`:${DISTILL_RULES_SETTING}`)),
  )
  const hitsSettingsPrefix = prefixes.some(
    (p) => p === 'entity:' || p === 'entity:setting:' || 'entity:setting:'.startsWith(p),
  )
  if (hitsDistillKey || hitsSettingsPrefix) {
    void refreshDistillFromSettings()
  }
})
const RISK_GC_INTERVAL_MS = 10 * 60_000
let riskGcTimer = null
let riskGcRunning = false
function stopRiskGcTimer() {
  if (riskGcTimer) {
    clearInterval(riskGcTimer)
    riskGcTimer = null
  }
}
async function runRiskBoundedGc() {
  if (riskGcRunning || !isDbOpen()) return
  riskGcRunning = true
  try {
    try {
      // Keeps expired rows for 30 days by default so violations escalation & aliases survive.
      await refusalDeviceBlocksRepo.pruneExpired()
    } catch (e) {
      console.warn('[risk-gc] refusal_device_blocks prune failed:', e?.message || e)
    }
    try {
      await refusalGuardsRepo.pruneExpired()
    } catch (e) {
      console.warn('[risk-gc] refusal_guards prune failed:', e?.message || e)
    }
    try {
      await jevUsageRepo.pruneOldEvents()
    } catch (e) {
      console.warn('[risk-gc] jev_usage_events prune failed:', e?.message || e)
    }
  } finally {
    riskGcRunning = false
  }
}
try {
  loadModelPolicy()
} catch (e) {
  console.warn('[model-policy] boot load failed', e?.message || e)
}
try {
  loadGeminiModelPolicy()
} catch (e) {
  console.warn('[gemini-model-policy] boot load failed', e?.message || e)
}
// VM/credential mirror: write-through hook + startup reconcile + fs.watch
const vmSync = initVmDbSync(cfg.paths.project)
if (vmSync.upserted || vmSync.rebuilt) {
  console.log(`[db] vm mirror reconciled: upserted=${vmSync.upserted} rebuilt=${vmSync.rebuilt}`)
}
if (vmSync.proxy_cli_repaired) {
  console.log(`[vm] repaired proxy_cli_enabled on ${vmSync.proxy_cli_repaired} slot(s)`)
}
if (vmSync.reclaimed_vm_ids.length) {
  console.log(`[vm] reclaimed ${vmSync.reclaimed_vm_ids.length} slot(s) assigned to deleted users`)
}
const codexRuntimeStore = new CodexRuntimeStore({ db: getDb(), pgPool: getPgPool() })
setActiveCodexRuntimeStore(codexRuntimeStore)
try {
  const hydrated = await codexRuntimeStore.hydrateAndBackfill(cfg.paths.project)
  if (hydrated.hydrated || hydrated.backfilled) {
    console.log(
      `[db] codex runtime store ready: hydrated=${hydrated.hydrated} backfilled=${hydrated.backfilled} total=${hydrated.total}`,
    )
  }
} catch (err) {
  console.warn('[db] codex runtime store hydration failed:', err?.message || err)
}
const slotRegistry = createSlotIdentityRegistry({ db: getDb() })
const lifecycleTracker = createCredentialLifecycleTracker({
  db: getDb(),
  pgPool: getPgPool(),
  slotRegistry,
})
const getDeadSlotReapConfig = () => routingConfig?.dead_slot_reap
setOauthLifecycleTracker(lifecycleTracker)
setOauthDeadSlotReapConfigGetter(getDeadSlotReapConfig)
setCodexSlotTrackers({ slotRegistry, lifecycleTracker, getDeadSlotReapConfig })
setVmRegistryTrackers({ lifecycleTracker, getDeadSlotReapConfig })
try {
  await lifecycleTracker.hydrateAsync()
  const initialVms = listVms(cfg.paths.project)
  const slotRes = slotRegistry.backfillSlots({ vms: initialVms })
  const migRes = migrateHistoricalVmRecords({
    projectRoot: cfg.paths.project,
    vms: initialVms,
    slotRegistry,
  })
  const lcRes = lifecycleTracker.backfillExistingSlots({
    vms: migRes.migrated ? listVms(cfg.paths.project) : initialVms,
  })
  if (slotRes.ensured || migRes.migrated || lcRes.seeded) {
    console.log(
      `[db] slot identities & lifecycles ready: slots=${slotRes.ensured} (a=${slotRes.anthropic.length} c=${slotRes.openai.length} g=${slotRes.gemini.length}) migrated=${migRes.migrated} (names_reset=${migRes.namesReset} codes_appended=${migRes.codesAppended}) lifecycles=${lcRes.seeded}`,
    )
  }
} catch (err) {
  console.warn('[db] slot identity / lifecycle hydration failed:', err?.message || err)
}
// Idempotent Leader-only backfill of legacy vm_pools -> scheduler_pools (skipped under KIN_STANDBY=1 until SIGUSR2).
runAtActivation('scheduler-pools-bootstrap', () => {
  const res = bootstrapSchedulerPools({ db: getDb(), isStandby: !standbyActive })
  if (res.pools || res.members || res.bindings || res.apiKeysUpdated) {
    console.log('[db] scheduler pools bootstrapped:', JSON.stringify(res))
  }
})

// --- P3 sticky + quota ---

const routingConfigPath = routingConfigFile(cfg.paths.project)
let healthMonitor = null
let credentialRefreshMonitor = null
let kernelWatchdog = null
let cliNodeGuard = null
let cragZombieGuard = null
let deadSlotReaper = null
let usageProbeMonitor = null
let quotaCooldownRevalidationMonitor = null
let geminiUsageProbeMonitor = null
let warmupMonitor = null
let catalogMonitor = null
let notifyMonitor = null

let routingConfig = {}

let stickyRouter
let accountQuota
let requestLog
let evidenceStore = null
let proxyPool
let runtimeRepo
let attemptsRepo
let poolScheduler
let failoverRunner
let groupsRepo
let schedulerRuntime = null
let dailySessionGate = null

const routingRt = createRoutingRuntime({
  get routingConfig() {
    return routingConfig
  },
  set routingConfig(v) {
    routingConfig = v
  },
  getRoutingConfig: () => routingConfig,
  setRoutingConfig: (v) => {
    routingConfig = v
  },
  cfg,
  routingConfigPath,
  get requestLog() {
    return requestLog
  },
  get stickyRouter() {
    return stickyRouter
  },
  get accountQuota() {
    return accountQuota
  },
  get dailySessionGate() {
    return dailySessionGate
  },
  getDailySessionGate: () => dailySessionGate,
  get poolScheduler() {
    return poolScheduler
  },
  setPoolScheduler: (v) => {
    poolScheduler = v
    if (schedulerRuntime) v?.setSchedulerRuntime?.(schedulerRuntime)
  },
  get healthMonitor() {
    return healthMonitor
  },
  setHealthMonitor: (v) => {
    healthMonitor = v
  },
  get credentialRefreshMonitor() {
    return credentialRefreshMonitor
  },
  get kernelWatchdog() {
    return kernelWatchdog
  },
  get usageProbeMonitor() {
    return usageProbeMonitor
  },
  get quotaCooldownRevalidationMonitor() {
    return quotaCooldownRevalidationMonitor
  },
  get geminiUsageProbeMonitor() {
    return geminiUsageProbeMonitor
  },
  get warmupMonitor() {
    return warmupMonitor
  },
  get cragZombieGuard() {
    return cragZombieGuard
  },
  get deadSlotReaper() {
    return deadSlotReaper
  },
  getDeadSlotReaper: () => deadSlotReaper,
  get lifecycleTracker() {
    return lifecycleTracker
  },
  getLifecycleTracker: () => lifecycleTracker,

  get notifyMonitor() {
    return notifyMonitor
  },
  get failoverRunner() {
    return failoverRunner
  },
  setFailoverRunner: (v) => {
    failoverRunner = v
    if (schedulerRuntime) v?.setSchedulerRuntime?.(schedulerRuntime)
    v?.setLifecycleTracker?.(lifecycleTracker)
  },
  get runtimeRepo() {
    return runtimeRepo
  },
  setRuntimeRepo: (v) => {
    runtimeRepo = v
  },
  get attemptsRepo() {
    return attemptsRepo
  },
  setAttemptsRepo: (v) => {
    attemptsRepo = v
  },
  get proxyPool() {
    return proxyPool
  },
  // Lazy: the monitor is built after the runtime. An unknown 429 asks for one
  // /usage hop through the same single-flight, bounded queue as the timer.
  probeUsageOne: (vmId) => usageProbeMonitor?.probeNow?.(vmId, 'rate_limited_unknown'),
})

const {
  persistRoutingPatch,
  loadRoutingConfig,
  syncTierDefaultsIntoRouting,
  initPoolRuntime,
  poolSchedulerConfig,
  applyRoutingTierConcurrency,
  applyVmConcurrency,
  applyVmRpm,
  applyVmSessionSlots,
  applyVmMaxSessions,
  inheritVmScheduling,
  applyVmQuotaOverride,
  migrateLegacyOpenAIPolicies,
} = routingRt

routingConfig = loadRoutingConfig()
migrateLegacyOpenAIPolicies(routingConfig)
if (routingConfig.official_cc) {
  routingConfig.official_cc = normalizeOfficialCcConfig(routingConfig.official_cc)
}
routingConfig.health_probe = normalizeHealthProbeConfig(routingConfig.health_probe)
routingConfig.usage_probe = normalizeUsageProbeConfig(routingConfig.usage_probe)
routingConfig.quota_cooldown_revalidation = normalizeQuotaCooldownRevalidationConfig(
  routingConfig.quota_cooldown_revalidation,
)
routingConfig.warmup = normalizeWarmupConfig(routingConfig.warmup)
routingConfig.crag_zombie_guard = normalizeCragZombieGuardConfig(routingConfig.crag_zombie_guard)
routingConfig.dead_slot_reap = normalizeDeadSlotReapConfig(routingConfig.dead_slot_reap)
routingConfig.notify = normalizeNotifyConfig(routingConfig.notify)
routingConfig.tiers = normalizeTiers(routingConfig.tiers, routingConfig.quota, routingConfig.concurrency)
syncTierDefaultsIntoRouting()
dailySessionGate = createDailySessionGate({
  getRoutingConfig: () => routingConfig,
  db: getDb(),
  pgPool: getPgPool?.(),
  onError: (op, err) => console.warn(`[db] daily session gate ${op} failed:`, err?.message || err),
  onHydrated: () => {
    void schedulerRuntime?.pushTelemetryNow?.().catch(() => {})
  },
})
if (dailySessionGate.getConfig().enabled) {
  try {
    const hydrated =
      getDbEngine() === 'postgres' && getPgPool() ? await dailySessionGate.hydrateAsync() : dailySessionGate.hydrate()
    if (hydrated.loaded) {
      console.log(
        `[db] daily session gate ready: loaded=${hydrated.loaded} day=${hydrated.window?.dayKey} tz=${hydrated.window?.timezone}`,
      )
    }
  } catch (err) {
    console.warn('[db] daily session gate hydration failed:', err?.message || err)
  }
}
warmupMonitor = createWarmupMonitor({
  config: routingConfig.warmup,
  projectRoot: cfg.paths.project,
  listVms: () => listVms(cfg.paths.project),
  getVm: (id) => getVm(cfg.paths.project, id),
  loadVm: async (id) => getVm(cfg.paths.project, id),
  saveVm: async (vm) => {
    const file = path.join(cfg.paths.project, 'vms', `${vm.id}.json`)
    atomicWriteJson(file, vm, { mode: 0o600 })
  },
  inheritRpm: (id) => inheritVmScheduling(id, { rpm: true }),
  syncScheduler: (reason) => schedulerRuntime?.syncConfigNow?.(reason),
})
stickyRouter = new StickyRouter({ config: routingConfig, stateless: true })
accountQuota = new AccountQuota({
  dataDir,
  config: routingConfig,
  accounts: listVms(cfg.paths.project).map((v) => ({
    account_id: v.account_uuid || v.id,
    vm_id: v.id,
    email: v.email,
    type: normalizeCredentialMode(v.credential_mode),
    max_concurrency: v.policy?.maxConcurrency ?? routingConfig?.concurrency?.default_max_per_account ?? 2,
    max_rpm: v.policy?.maxRpm ?? routingConfig?.concurrency?.default_max_rpm ?? 0,
  })),
})
accountQuota.loadVmQuotaOverrides(listVms(cfg.paths.project))
runAtActivation('quota-flusher', () => {
  if (getDbEngine() === 'postgres' && getPgPool()) {
    accountQuota.startQuotaFlusher?.()
  }
})

const apiKeyStore = new ApiKeyStore({
  dataDir: cfg.paths.data,
  rustOwnsUsageQueue: embeddedControlPlanePolicy.rustOwnsUsageQueue,
})
runAtActivation('api-key-usage-flusher', () => {
  apiKeyStore.startUsageFlusher()
})
groupsRepo = new GroupsRepo()
let geminiOwnersRepo = new GeminiOwnersRepo()
const geminiOwnersProxy = {
  getOwner: (envId) => geminiOwnersRepo.getOwner(envId),
  setOwner: (envId, ownerUserId) => geminiOwnersRepo.setOwner(envId, ownerUserId),
  remove: (envId) => geminiOwnersRepo.remove(envId),
  ownerMap: () => geminiOwnersRepo.ownerMap(),
  listEnvIdsByOwner: (ownerUserId) => geminiOwnersRepo.listEnvIdsByOwner(ownerUserId),
}
const apiEndpointStore = new ApiEndpointStore({ dataDir: cfg.paths.data })
const apiScheduler = new ApiScheduler()
apiScheduler.reload(apiEndpointStore.listRaw())
const panelUsers = new PanelUserStore({ dataDir: cfg.paths.data, projectRoot: cfg.paths.project })
try {
  await panelUsers.bootstrapFromEnvAsync(getPanelAdmin())
} catch (e) {
  console.warn('[panel-users] bootstrap failed', e?.message || e)
}
attachPanelAuth({
  authenticate: (username, password) => panelUsers.authenticate(username, password),
  lookupRole: (username) => panelUsers.getByUsername(username)?.role || null,
})
configurePanelSessionStore({
  getCacheRuntime,
  getPgPool,
})
requestLog = new RequestLogStore({
  dataDir: cfg.paths.data,
  mode: process.env.KIN_REQUEST_LOG_MODE || routingConfig?.logging?.mode || 'normal',
  lifecycleTracker,
  slotRegistry,
})
requestLog.setLifecycleTracker?.(lifecycleTracker)
requestLog.setSlotRegistry?.(slotRegistry)
evidenceStore = new EvidenceStore({ dataDir: cfg.paths.data, db: getDb(), config: routingConfig?.evidence || {} })
requestLog.setEvidenceStore(evidenceStore)
runAtActivation('evidence-store', () => {
  if (evidenceStore.captureEnabled()) evidenceStore.start()
})
// A revoked / disabled credential pins the slot's recent evidence so the
// requests before the account event survive ordinary log retention.
lifecycleTracker.setEndedListener?.(({ slotId, status, reason }) => {
  if (status !== 'revoked' && !isAccountEndReason(reason)) return
  evidenceStore
    .pinForAccountEvent({
      vmId: String(slotId || '').replace(/^gemini:/, ''),
      reason: `credential_ended:${reason || status}`,
    })
    .catch(() => {})
})
if (routingConfig?.logging) {
  requestLog.setConfig({
    // Env wins at boot so e2e / ops can force off|debug. Panel PUT still hot-updates.
    mode: process.env.KIN_REQUEST_LOG_MODE || routingConfig.logging.mode,
    retainDays: routingConfig.logging.retain_days,
    debugRetainDays: routingConfig.logging.debug_retain_days,
    maxMb: routingConfig.logging.max_mb,
    mutedErrorClasses: routingConfig.logging.muted_error_classes,
  })
}

// Set once the cluster manager exists; node local rows probe through it.
let localEgressCluster = null
proxyPool = new ProxyPool({
  dataDir,
  // null = control plane; undefined = no such slot.
  vmNodeOf: (vmId) => {
    const vm = getVm(cfg.paths.project, vmId)
    return vm ? vm.node_id || null : undefined
  },
  localExitUrl: (nodeId) => nodeEgressProxyUrl(nodeId),
  localExitHealth: (nodeId) => {
    // Boot order: the first probe may run before the cluster is up. Unknown, not down.
    if (!localEgressCluster) return { ok: true, latency_ms: null }
    const node = localEgressCluster.get(nodeId)
    const state = node.link?.state || 'idle'
    if (state === 'ready') return { ok: true, latency_ms: node.health?.latency_ms ?? null }
    // Still dialling (boot, reconnect): no verdict; the link-state hook re-probes once it settles.
    if (state === 'idle' || state === 'connecting') return { pending: true, error: `node_link_${state}` }
    return { ok: false, error: `node_link_${state}` }
  },
  usesHostEgress: (vmId, proxyId) => {
    const vm = getVm(cfg.paths.project, vmId)
    return vm?.proxy?.id === proxyId && !vm.node_id && !isCodexVm(vm) && ['running', 'paused'].includes(vm.status)
  },
  onDisableVm: (vmId, reason, proxyId) => reconcileProxyScheduleHold(cfg.paths.project, vmId, proxyId, reason),
  onEnableVm: (vmId, _reason, proxyId) => reconcileProxyScheduleHold(cfg.paths.project, vmId, proxyId),
  // The probe path checks the helper without spawning child processes on the control plane's thread.
  egressCheck: (proxy) => proxyEgressReadyAsync(proxy, cfg.paths.project),
  repairEgress: (proxy, shouldStart) => ensureProxyEgress(cfg.paths.project, proxy, { shouldStart }),
})
// An upgrade replaces bin/ files; slots mounting data/run/slot-guest-bin must see the new ones.
// A blue/green standby has not refreshed bin/ yet: the exclusive pass does this after the sync.
function refreshGuestBin() {
  try {
    refreshSlotGuestBinDir(cfg.paths.project)
  } catch (err) {
    console.warn('[bootstrap] slot-guest-bin refresh failed:', err?.message || err)
  }
}
if (!STANDBY) refreshGuestBin()
runAtActivation('proxy-pool', () => proxyPool.startScheduler())

// 首次安装的出口池是空的，槽没有可绑出口就起不来。本机出口永远成立，先补上。
try {
  if (!proxyPool.snapshot().proxies?.length) {
    const seeded = proxyPool.ensureLocal()
    if (seeded.created) {
      void ensureProxyEgress(cfg.paths.project, proxyPool.getProxyByIdWithAuth(seeded.proxy.id))
      console.log('[bootstrap] seeded local egress px-local')
    }
  }
} catch (e) {
  console.warn('[bootstrap] local egress seed failed', e?.message || e)
}

initPoolRuntime({ startMaintenance: false })
try {
  applyRoutingTierConcurrency(routingConfig.tiers, { preserveExisting: true })
} catch (e) {
  console.warn('[quota] apply tier concurrency failed', e?.message || e)
}

function accountForUsageProbe(vm) {
  const keys = [vm?.claude?.account_uuid, vm?.account_uuid, vm?.id].filter(Boolean)
  for (const key of keys) {
    try {
      const acc = accountQuota.repo.get(key)
      if (acc) return acc
    } catch {}
  }
  try {
    return accountQuota.repo.list().find((a) => a.vm_id === vm.id) || null
  } catch {
    return null
  }
}

const USAGE_ACTIVE_WINDOW_MS = 5 * 3600_000

/** Serving traffic within one 5h window, or still holding pinned conversations (#163). */
function usageProbeActive(vm, account) {
  // Codex slots get the same staleness coverage as claude slots: their quota
  // windows burn down under real traffic with no boundary firing mid-window,
  // so a pinned codex slot must refresh its /usage sample within stale_sec.
  // The elapsed-window hop (#1951) only fires after a reset has already
  // passed — too late for a slot that exhausts mid-window and keeps 400-ing
  // on a stale snapshot until an external probe intervenes.
  if (isCodexVm(vm)) {
    return Boolean(schedulerRuntime?.hasLiveStickyForNode?.(formatNodeKey('codex_vm', vm?.id)))
  }
  const id = account?.account_id || vm?.claude?.account_uuid || vm?.account_uuid || vm?.id
  const lastUsed = Number(poolScheduler?.lastUsed?.get?.(id) || runtimeRepo?.get?.(id)?.last_used_at || 0)
  if (lastUsed && Date.now() - lastUsed < USAGE_ACTIVE_WINDOW_MS) return true
  return Boolean(schedulerRuntime?.hasLiveStickyForNode?.(formatNodeKey('claude_vm', vm?.id)))
}

function attachSlotRuntime(vm) {
  const acc = accountForUsageProbe(vm)
  const keys = [acc?.account_id, vm?.claude?.account_uuid, vm?.account_uuid, vm?.id].filter(Boolean)
  for (const key of keys) {
    try {
      const rt = accountQuota.runtimeRepo?.get?.(key)
      if (rt) {
        return {
          ...vm,
          _account: acc || null,
          cooldown_until: rt.cooldown_until || 0,
          cooldown_reason: rt.cooldown_reason || null,
        }
      }
    } catch {}
  }
  return acc ? { ...vm, _account: acc } : vm
}

healthMonitor = createHealthProbeMonitor({
  config: routingConfig.health_probe,
  getFableRequiresMax: () => routingConfig?.pool?.fable_requires_max === true,
  listTargets: () => listVms(cfg.paths.project).map(attachSlotRuntime),
  runChat: (vm, real) =>
    runVmTestChat({
      projectRoot: cfg.paths.project,
      vmId: vm.id,
      model: real.model,
      prompt: real.prompt,
      max_tokens: real.max_tokens,
      timeoutMs: real.timeout_ms,
      baseUrl: resolveSelfLoopbackBaseUrl(cfg),
      apiKey: cfg.api_key,
      extraHeaders: { [HEALTH_REAL_HEADER]: '1' },
    }),
  listGeminiTargets: async () => {
    if (!geminiScheduler?.catalog) return { models: [], accounts: [] }
    return geminiScheduler.catalog()
  },
  runGeminiProbe: async ({ model, prompt, timeout_ms }) =>
    runGeminiLoopbackTestChat({
      baseUrl: resolveSelfLoopbackBaseUrl(cfg),
      apiKey: cfg.api_key,
      model,
      prompt: prompt || 'hello',
      timeoutMs: timeout_ms || 60_000,
      extraHeaders: { [HEALTH_REAL_HEADER]: '1' },
    }),
})
const vmTestSchedule = new VmTestScheduleRunner({
  projectRoot: cfg.paths.project,
  settings: () => new SettingsRepo(),
  list: () => listVms(cfg.paths.project),
  runTest: (vmId, params) =>
    runVmTestChat({
      projectRoot: cfg.paths.project,
      vmId,
      ...params,
      baseUrl: resolveSelfLoopbackBaseUrl(cfg),
      apiKey: cfg.api_key,
      accountQuota,
    }),
  // #979 preheat gates: read the same Extra/official windows the scheduler
  // gates on, so a preheat never fires into a live window and never retries
  // a slot the pool already parked.
  windowState: (vmId) => {
    try {
      const vm = getVm(cfg.paths.project, vmId)
      if (!vm) return { hasCredential: false, schedulable: false, windowLive: false }
      return preheatWindowStateLikeServer(vm, () => routingConfig, {
        projectRoot: cfg.paths.project,
        accountQuota,
      })
    } catch {
      return null
    }
  },
  nextWindowEnd: (vmId) => {
    try {
      const vm = getVm(cfg.paths.project, vmId)
      if (!vm) return null
      return preheatNextWindowEnd(vm, { projectRoot: cfg.paths.project, accountQuota })
    } catch {
      return null
    }
  },
  renewEpisodeKey: (vmId) => {
    try {
      const vm = getVm(cfg.paths.project, vmId)
      if (!vm) return null
      return preheatRenewEpisodeKey(vm, { projectRoot: cfg.paths.project, accountQuota })
    } catch {
      return null
    }
  },
  onRenewGateSkip: (event) => {
    console.debug?.('[vm-test-renew-gate-skip]', JSON.stringify(event))
  },
})
credentialRefreshMonitor = createCredentialRefreshMonitor({
  config: normalizeCredentialRefreshConfig(routingConfig.credential_refresh),
  lifecycleTracker,
  ensureLink: (vm) => ensureRemoteOfficialCredentialLink(vm),
  ensureLocalLink: (vm) => repairLocalCredentialLink(path.join(cfg.paths.project, 'vms', vm.id, 'cli-home')),
  listTargets: () =>
    listVms(cfg.paths.project).map((vm) => {
      let lastProbe = vm.last_probe || null
      try {
        const acc = accountQuota?.repo?.get?.(vm.account_uuid || vm.id)
        lastProbe = acc?.unified?.last_probe || acc?.last_probe || lastProbe
      } catch {}
      return { ...vm, last_probe: lastProbe }
    }),
  reviveOne: async (vm) => {
    const vmPath = path.join(cfg.paths.project, 'vms', `${vm.id}.json`)
    const homeDir = path.join(cfg.paths.project, 'vms', vm.id, 'cli-home')
    const exec = { vmId: vm.id, vmPath, homeDir, vm: getVm(cfg.paths.project, vm.id) || vm }
    if (!(await probeWorkerAttemptGuard(exec))) return { revived: false }
    const cleared = clearUpgradeRequired(vmPath)
    if (cleared) invalidateLiveCredentialCache()
    return { revived: cleared }
  },
  refreshOne: (vm) =>
    refreshWorkerCredentialForVm({
      vmId: vm.id,
      vmPath: path.join(cfg.paths.project, 'vms', `${vm.id}.json`),
      homeDir: path.join(cfg.paths.project, 'vms', vm.id, 'cli-home'),
      vm: getVm(cfg.paths.project, vm.id) || vm,
      force: false,
      skewMs: PROACTIVE_REFRESH_SKEW_MS,
    }),
})
function bootSlot(id) {
  return powerOnSlot({ projectRoot: cfg.paths.project, id, proxyPool, routing: routingConfig })
}
kernelWatchdog = createKernelWatchdog({
  config: routingConfig.kernel_watchdog,
  listTargets: () => listVms(cfg.paths.project),
  getRouting: () => routingConfig,
  homeDirFor: (vm) => path.join(cfg.paths.project, 'vms', vm.id, 'cli-home'),
  revive: (vm) => bootSlot(vm.id),
  healBridges: createSlotBridgeHealer({ projectRoot: cfg.paths.project }),
})

configureSlotCapacity(routingConfig.slot_capacity)
const slotCapacityReconciler = createSlotCapacityReconciler({
  projectRoot: cfg.paths.project,
  listTargets: () => listVms(cfg.paths.project),
  getRouting: () => routingConfig,
  // Every cluster node gets a host budget from its 30s health probe (MemTotal / MemAvailable).
  nodeMemory: (id) => {
    try {
      const health = clusterManager.get(id)?.health
      const total = Number(health?.host?.mem_total)
      const used = Number(health?.host?.mem_used)
      if (!(total > 0) || !Number.isFinite(used)) return null
      return { totalBytes: total, availableBytes: Math.max(0, total - used), at: Date.parse(health.checked_at) || 0 }
    } catch {
      return null
    }
  },
})

usageProbeMonitor = createUsageProbeMonitor({
  config: routingConfig.usage_probe,
  listTargets: () => listVms(cfg.paths.project),
  // Codex quota lives on the slot file (vm.codex.extra), not in the accounts
  // repo, and summarization drops the extra while keeping the built view — so
  // synthesize from vm.codex_usage. Elapsed codex windows then get the same
  // one-shot /usage hop claude slots get.
  accountForVm: (vm) =>
    isCodexVm(vm)
      ? { vm_id: vm.id, unified: codexUnifiedForUsageProbe(vm?.codex_usage || {}) }
      : accountForUsageProbe(vm),
  isActive: usageProbeActive,
  reconcile: (vm, account) => {
    const id = account?.account_id || vm?.claude?.account_uuid || vm?.account_uuid || vm?.id
    if (isCodexVm(vm)) {
      try {
        syncCodexQuotaSchedule(cfg.paths.project, getVm(cfg.paths.project, vm.id) || vm, {
          policy: routingConfig.codex?.quota,
        })
      } catch {}
      return
    }
    try {
      accountQuota.persistEffectiveWindows(id)
    } catch {}
    try {
      poolScheduler.syncQuotaSchedule(vm, account)
    } catch {}
  },
  probeOne: (vm) =>
    panel.buildProbeOne({ cfg, accountQuota, id: vm.id, routingConfig, applyVmConcurrency, applyVmRpm }),
})
catalogMonitor = createCatalogMonitor({
  projectRoot: cfg.paths.project,
  codexCatalogVersion: () => routingConfig.codex?.catalog_client_version || 'auto',
  callGeminiHost,
  resolveGeminiProxy: (proxyId, envId) => {
    const ownerUserId = geminiOwnersRepo?.getOwner?.(envId) ?? null
    return geminiProxyFor(proxyPool, proxyId, { ownerUserId })
  },
  resolveGeminiProxyEgressOptions: (proxyId, envId) => {
    const ownerUserId = geminiOwnersRepo?.getOwner?.(envId) ?? null
    return geminiProxyEgressOptionsFor(proxyPool, proxyId, { ownerUserId })
  },
  getApiEndpointStore: () => apiEndpointStore,
  cfg,
  log: (event) => console.log(JSON.stringify(event)),
})
const notifyAuditRepo = new NotifyAuditRepo()
const cragLicenseScan = createCragLicenseScan({
  projectRoot: cfg.paths.project,
  listVms,
  getVm,
  getCragLicense,
  isCodexVm,
})
notifyMonitor = createNotifyMonitor({
  vmSnapshot: () => snapshotVmConnectivity(listVms(cfg.paths.project)),
  poolSnapshot: createSchedulerPoolSnapshot(() => new SchedulerPoolsRepo()),
  jevSnapshot: () => jevHealthSnapshot(readJevConfig((k, d) => new SettingsRepo().get(k, d))),
  config: routingConfig.notify,
  baseUrl: cfg.base_url,
  auditRepo: notifyAuditRepo,
  operationalSnapshot: ({ baseSnapshot, cfg: notifyCfg, includeLongPeriods }) =>
    collectOperationalSnapshot({
      baseSnapshot,
      geminiScheduler: typeof geminiScheduler !== 'undefined' ? geminiScheduler : null,
      geminiSlotPrefs: typeof geminiSlotPrefs !== 'undefined' ? geminiSlotPrefs : null,
      apiKeyStore,
      cragLicensesFn: cragLicenseScan,
      concurrency: getCacheRuntime()?.concurrency || null,
      hostStatsFn: panel.hostStats,
      localDiskFn: () => localDisk(dataDir),
      localDisksFn: () => localDisks(),
      clusterManager: typeof clusterManager !== 'undefined' ? clusterManager : null,
      auditRepo: notifyAuditRepo,
      cfg: notifyCfg,
      includeLongPeriods,
    }),
  snapshot: () =>
    panel.snapshotAccountPool({
      cfg,
      accountQuota,
      routingConfig,
      poolScheduler,
      proxyPool,
      requestLog,
      dailySessionGate,
    }),
})

// --- Local backup service (auto schedule default ON; no S3 by design) ---
const backupService = new BackupService({
  dataDir,
  projectRoot: cfg.paths.project,
  configDir: path.dirname(routingConfigPath),
})
backupService.onRestored(async (db) => {
  // A restore replaces the PostgreSQL database state and routing files. Rebuild every
  // holder before reporting success; otherwise requests keep stale snapshots
  // or silently write through statements owned by the closed connection.
  for (const store of [apiKeyStore, apiEndpointStore, panelUsers, accountQuota, proxyPool, requestLog]) {
    store.rebind(db)
  }
  groupsRepo = new GroupsRepo(db)
  geminiOwnersRepo = new GeminiOwnersRepo(db)
  apiScheduler.reload(apiEndpointStore.listRaw())

  routingConfig = loadRoutingConfig()
  migrateLegacyOpenAIPolicies(routingConfig)
  if (routingConfig.official_cc) {
    routingConfig.official_cc = normalizeOfficialCcConfig(routingConfig.official_cc)
  }
  routingConfig.health_probe = normalizeHealthProbeConfig(routingConfig.health_probe)
  routingConfig.usage_probe = normalizeUsageProbeConfig(routingConfig.usage_probe)
  routingConfig.quota_cooldown_revalidation = normalizeQuotaCooldownRevalidationConfig(
    routingConfig.quota_cooldown_revalidation,
  )
  routingConfig.warmup = normalizeWarmupConfig(routingConfig.warmup)
  routingConfig.crag_zombie_guard = normalizeCragZombieGuardConfig(routingConfig.crag_zombie_guard)
  routingConfig.dead_slot_reap = normalizeDeadSlotReapConfig(routingConfig.dead_slot_reap)
  routingConfig.notify = normalizeNotifyConfig(routingConfig.notify)
  routingConfig.tiers = normalizeTiers(routingConfig.tiers, routingConfig.quota, routingConfig.concurrency)
  syncTierDefaultsIntoRouting()

  stickyRouter.reloadConfig(routingConfig)
  accountQuota.reloadConfig(routingConfig)
  accountQuota.loadVmQuotaOverrides(listVms(cfg.paths.project))
  dailySessionGate?.rebind?.(db, { pgPool: getPgPool?.() })
  dailySessionGate?.reloadConfig?.(routingConfig)
  if (dailySessionGate?.getConfig?.().enabled) {
    try {
      if (getDbEngine() === 'postgres' && getPgPool()) await dailySessionGate?.hydrateAsync?.()
      else dailySessionGate?.hydrate?.()
    } catch (err) {
      console.warn('[backup-restore] daily session gate hydration failed:', err?.message || err)
    }
  }
  requestLog.setConfig({
    mode: process.env.KIN_REQUEST_LOG_MODE || routingConfig.logging?.mode,
    retainDays: routingConfig.logging?.retain_days,
    debugRetainDays: routingConfig.logging?.debug_retain_days,
    maxMb: routingConfig.logging?.max_mb,
    mutedErrorClasses: routingConfig.logging?.muted_error_classes,
  })
  healthMonitor?.setConfig(routingConfig.health_probe)
  credentialRefreshMonitor?.setConfig(normalizeCredentialRefreshConfig(routingConfig.credential_refresh))
  kernelWatchdog?.setConfig(normalizeKernelWatchdogConfig(routingConfig.kernel_watchdog))
  cragZombieGuard?.setConfig(routingConfig.crag_zombie_guard)
  deadSlotReaper?.setConfig?.(routingConfig.dead_slot_reap)
  configureSlotCapacity(routingConfig.slot_capacity)
  usageProbeMonitor?.setConfig(routingConfig.usage_probe)
  quotaCooldownRevalidationMonitor?.setConfig(routingConfig.quota_cooldown_revalidation)
  warmupMonitor?.setConfig(routingConfig.warmup)
  notifyMonitor?.setConfig(routingConfig.notify)

  try {
    slotRegistry?.reload?.()
    await lifecycleTracker?.hydrateAsync?.()
    const restoredVms = listVms(cfg.paths.project)
    slotRegistry?.backfillSlots?.({ vms: restoredVms })
    const restoredMig = migrateHistoricalVmRecords({
      projectRoot: cfg.paths.project,
      vms: restoredVms,
      slotRegistry,
    })
    lifecycleTracker?.backfillExistingSlots?.({
      vms: restoredMig.migrated ? listVms(cfg.paths.project) : restoredVms,
    })
  } catch (err) {
    console.warn('[backup-restore] slot identity / lifecycle reload failed:', err?.message || err)
  }
  initPoolRuntime()
  void schedulerRuntime?.syncConfigNow?.('backup_restore').catch(() => {})
  void schedulerRuntime?.pushTelemetryNow?.().catch(() => {})
  reloadActiveVm(cfg)
  vmTestSchedule.reload()
  if (!embeddedControlPlanePolicy.skipRedactionPrewarm) {
    try {
      await ensureRedaction(routingConfig, { projectRoot: cfg.paths.project })
    } catch (err) {
      console.warn('[backup] redaction resync after restore failed:', String(err?.message || err))
    }
  }
})
// A just-activated leader waits for the draining controller to exit before its catch-up backup:
// that one may still be mid-run, and two full snapshots of a large DB would run side by side.
runAtActivation('backup', () =>
  deferUntilExclusive('backup', () => {
    void backupService.cleanStaging()
    backupService.startScheduler()
  }),
)

const stats = {
  requests: 0,
  passthrough: 0,
  convert: 0,
  rewrite: 0,
  stream: 0,
  errors: 0,
  by_route: {},
}

function credentialRefreshClass(result) {
  return classifyCredentialRefresh(result)
}

function publicCredentialRefreshResult(vmId, result, { force = false } = {}) {
  const refreshClass = credentialRefreshClass(result)
  const credential = result?.credential || {}
  const out = {
    ok: !!result?.ok,
    vm_id: vmId,
    refresh_owner: 'go-slot-worker',
    proxy_required: true,
    force: !!force,
    refreshed: !!result?.refreshed,
    shared: !!result?.shared,
    refresh_class: refreshClass,
    credential: {
      has_access: !!credential.has_access,
      has_refresh: !!credential.has_refresh,
      needs_refresh: !!credential.needs_refresh,
      expires_at: credential.expires_at ?? null,
      ttl_seconds: credential.ttl_seconds ?? null,
      generation: credential.generation ?? null,
    },
  }
  if (!result?.ok) {
    const derived = refreshErrorCodeOf(result)
    const code = derived === 'worker_upgrade_required' ? derived : result?.error?.code || 'credential_refresh_failed'
    out.error = {
      code,
      message:
        code === 'refresh_outcome_unknown'
          ? 'An earlier refresh with this credential has no recorded result; re-authorize the slot'
          : code === 'worker_upgrade_required'
            ? 'The slot worker cannot guard refresh retries; update kin-worker on this node'
            : refreshClass === 'fatal'
              ? 'OAuth credential was rejected'
              : refreshClass === 'retryable'
                ? 'OAuth credential refresh is temporarily unavailable'
                : 'OAuth credential refresh failed',
    }
  }
  return out
}

async function refreshWorkerCredentialForVm({ vmId, vmPath, homeDir, vm, force = false, skewMs }) {
  // Host RefreshIfNeeded is the credential writer. Slot workers only read AT.
  const result = await ensureWorkerCredential({ vmId, vm, homeDir }, { force: !!force, ...(skewMs ? { skewMs } : {}) })

  const published = publicCredentialRefreshResult(vmId, result, { force })
  if (result.ok) {
    try {
      mirrorWorkerCredentialsToVm(vmPath, homeDir, { acceptLiveGrant: true })
    } catch {}
    try {
      invalidateLiveCredentialCache()
    } catch {}
    try {
      const accountId = vm?.claude?.account_uuid || vmId
      accountQuota.clearGrantRevokeLeftover(accountId)
      poolScheduler?.clearAuthCooldownFor?.(vmId, accountId)
      poolScheduler?.clearGrantRevokeCooldownFor?.(vmId, accountId)
    } catch {}
    void schedulerRuntime
      ?.observeCredentialHealth?.({
        node_key: formatNodeKey('claude_vm', vmId),
        source: 'refresh',
        http_status: 200,
      })
      .catch(() => {})
  } else if (published.refresh_class !== 'retryable') {
    try {
      markVmRefreshError(vmPath, result, {
        lifecycleTracker,
        deadSlotReapConfig: routingConfig?.dead_slot_reap,
      })
    } catch {}
    try {
      invalidateLiveCredentialCache()
    } catch {}
    const errCode =
      result?.error?.code || result?.error_code || (published.refresh_class === 'fatal' ? 'oauth_revoked' : null)
    void schedulerRuntime
      ?.observeCredentialHealth?.({
        node_key: formatNodeKey('claude_vm', vmId),
        source: 'refresh',
        http_status: Number(result?.status) || 400,
        ...(errCode ? { error_code: String(errCode) } : {}),
      })
      .catch(() => {})
  }
  return published
}

const { json, writeSSEHeaders, readBody, readRawBody } = createRespond(cfg, {
  tcpNodelay: () => routingConfig?.inference?.tcp_nodelay !== false,
})

function rejectAuth(req, res, error) {
  req.authError = {
    code: error?.body?.error?.code || ErrorCode.INVALID_API_KEY,
    message: error?.body?.error?.message || 'Invalid credentials',
    status: error?.status || 401,
  }
  if (error?.headers) {
    for (const [header, value] of Object.entries(error.headers)) {
      if (value != null) res.setHeader?.(header, value)
    }
  }
  json(res, error.status, error.body)
  return false
}

/** `keyGate: false` (key self-service) skips the managed key's quota / RPM / concurrency gate. */
function requireAuth(req, res, { keyGate = true, buyer = false, optionalBuyer = false } = {}) {
  req.presentedApiKey = extractApiKey(req)
  const token = extractPanelToken(req) || req.presentedApiKey
  if (!token) {
    if (buyer && optionalBuyer) return false
    return rejectAuth(
      req,
      res,
      makeError({
        type: ErrorType.AUTH,
        code: ErrorCode.MISSING_API_KEY,
        message: 'Missing credentials. Login at /api/panel/login or provide Authorization Bearer token.',
        status: 401,
      }),
    )
  }
  // Panel session
  const session = verifyPanelSession(token)
  if (session) {
    if (!allowRate('panel:' + session.user)) {
      return rejectAuth(
        req,
        res,
        makeError({
          type: ErrorType.RATE_LIMIT,
          code: ErrorCode.GATEWAY_RATE_LIMIT,
          message: 'Gateway rate limit exceeded. Retry later.',
          status: 429,
        }),
      )
    }
    const rec = panelUsers.getByUsername(session.user)
    const configuredAdmin = getPanelAdmin()
    const subject = resolveActivePanelSessionSubject(session, rec, configuredAdmin)
    if (!subject) {
      if (buyer && optionalBuyer) return false
      return rejectAuth(
        req,
        res,
        makeError({
          type: ErrorType.AUTH,
          code: ErrorCode.INVALID_API_KEY,
          message: 'Invalid credentials',
          status: 401,
        }),
      )
    }
    req.panelUser = subject.user
    req.panelRole = subject.role
    req.panelUserId = subject.userId
    req.panelVmCreateQuota = subject.vmCreateQuota
    if (buyer) req.panelBuyerOwner = sessionBuyerOwner(session, rec, configuredAdmin)
    if (!buyer) {
      req._authVerified = true
      req._authVerifiedWithGate = Boolean(req._authVerifiedWithGate || keyGate)
    }
    return true
  }
  if (buyer) {
    if (optionalBuyer) return false
    json(res, 403, {
      ok: false,
      error: { code: 'shop_login_required', message: 'Sign in to the panel to access CRAG shop' },
    })
    return false
  }
  // Master env API key — unlimited admin unless KIN_RATE_CAP is explicitly configured
  if (timingSafeEqualStr(token, cfg.api_key)) {
    if (cfg.limits.rate_capacity_explicit && !allowRate(token)) {
      return rejectAuth(
        req,
        res,
        makeError({
          type: ErrorType.RATE_LIMIT,
          code: ErrorCode.GATEWAY_RATE_LIMIT,
          message: 'Gateway rate limit exceeded. Retry later.',
          status: 429,
        }),
      )
    }
    req.apiKeyKind = 'master'
    req.panelRole = 'admin'
    req.panelUser = 'master'
    req._authVerified = true
    req._authVerifiedWithGate = Boolean(req._authVerifiedWithGate || keyGate)
    return true
  }

  // Authenticate with the managed key store when the master key did not match.
  const managed = apiKeyStore.authenticate(token)
  if (!managed.ok) {
    return rejectAuth(
      req,
      res,
      makeError({
        type: ErrorType.AUTH,
        code: ErrorCode.INVALID_API_KEY,
        message: 'Invalid credentials',
        status: 401,
      }),
    )
  }
  if (
    managed.record.group_type === 'gemini' &&
    !geminiKeyAllowsPath(parseRequestUrl(req)?.pathname || '', req.method)
  ) {
    return rejectAuth(
      req,
      res,
      makeError({
        type: ErrorType.PERMISSION,
        code: 'key_group_mismatch',
        message: 'This key can only call Gemini endpoints.',
        status: 403,
      }),
    )
  }
  const gate = keyGate ? apiKeyStore.canAccept(managed.record) : { ok: true }
  if (!gate.ok) {
    return rejectAuth(req, res, makeApiKeyGateError(gate))
  }
  req.apiKeyKind = 'managed'
  req.apiKeyRecord = managed.record
  req._authVerified = true
  req._authVerifiedWithGate = Boolean(req._authVerifiedWithGate || keyGate)
  return true
}

/**
 * Async hot-path authentication for `/v1/*` proxy ingress:
 * uses `apiKeyStore.authenticateAsync` (L1 + Redis L2 + 30s bounded L1 negative cache)
 * and `apiKeyStore.canAcceptAsync` (Redis ConcurrencyCache + RPM), and short-circuits
 * when an earlier route guard (e.g. `isGeminiSharedPath`) already authenticated this request.
 */
async function requireAuthAsync(req, res, { keyGate = true, buyer = false, optionalBuyer = false } = {}) {
  if (!buyer && req._authVerified && (!keyGate || req._authVerifiedWithGate)) {
    return true
  }
  req.presentedApiKey = extractApiKey(req)
  const token = extractPanelToken(req) || req.presentedApiKey
  if (!token) {
    if (buyer && optionalBuyer) return false
    return rejectAuth(
      req,
      res,
      makeError({
        type: ErrorType.AUTH,
        code: ErrorCode.MISSING_API_KEY,
        message: 'Missing credentials. Login at /api/panel/login or provide Authorization Bearer token.',
        status: 401,
      }),
    )
  }
  const session = await verifyPanelSessionAsync(token)
  if (session) {
    if (!allowRate('panel:' + session.user)) {
      return rejectAuth(
        req,
        res,
        makeError({
          type: ErrorType.RATE_LIMIT,
          code: ErrorCode.GATEWAY_RATE_LIMIT,
          message: 'Gateway rate limit exceeded. Retry later.',
          status: 429,
        }),
      )
    }
    const rec =
      typeof panelUsers.getByUsernameAsync === 'function'
        ? await panelUsers.getByUsernameAsync(session.user)
        : panelUsers.getByUsername(session.user)
    const configuredAdmin = getPanelAdmin()
    const subject = resolveActivePanelSessionSubject(session, rec, configuredAdmin)
    if (!subject) {
      if (buyer && optionalBuyer) return false
      return rejectAuth(
        req,
        res,
        makeError({
          type: ErrorType.AUTH,
          code: ErrorCode.INVALID_API_KEY,
          message: 'Invalid credentials',
          status: 401,
        }),
      )
    }
    req.panelUser = subject.user
    req.panelRole = subject.role
    req.panelUserId = subject.userId
    req.panelVmCreateQuota = subject.vmCreateQuota
    if (buyer) req.panelBuyerOwner = sessionBuyerOwner(session, rec, configuredAdmin)
    if (!buyer) {
      req._authVerified = true
      req._authVerifiedWithGate = Boolean(req._authVerifiedWithGate || keyGate)
    }
    return true
  }
  if (buyer) {
    if (optionalBuyer) return false
    json(res, 403, {
      ok: false,
      error: { code: 'shop_login_required', message: 'Sign in to the panel to access CRAG shop' },
    })
    return false
  }
  if (timingSafeEqualStr(token, cfg.api_key)) {
    if (cfg.limits.rate_capacity_explicit && !allowRate(token)) {
      return rejectAuth(
        req,
        res,
        makeError({
          type: ErrorType.RATE_LIMIT,
          code: ErrorCode.GATEWAY_RATE_LIMIT,
          message: 'Gateway rate limit exceeded. Retry later.',
          status: 429,
        }),
      )
    }
    req.apiKeyKind = 'master'
    req.panelRole = 'admin'
    req.panelUser = 'master'
    req._authVerified = true
    req._authVerifiedWithGate = Boolean(req._authVerifiedWithGate || keyGate)
    return true
  }

  const managed = await apiKeyStore.authenticateAsync(token)
  if (!managed.ok) {
    return rejectAuth(
      req,
      res,
      makeError({
        type: ErrorType.AUTH,
        code: ErrorCode.INVALID_API_KEY,
        message: 'Invalid credentials',
        status: 401,
      }),
    )
  }
  if (
    managed.record.group_type === 'gemini' &&
    !geminiKeyAllowsPath(parseRequestUrl(req)?.pathname || '', req.method)
  ) {
    return rejectAuth(
      req,
      res,
      makeError({
        type: ErrorType.PERMISSION,
        code: 'key_group_mismatch',
        message: 'This key can only call Gemini endpoints.',
        status: 403,
      }),
    )
  }
  const gate = keyGate ? await apiKeyStore.canAcceptAsync(managed.record) : { ok: true }
  if (!gate.ok) {
    return rejectAuth(req, res, makeApiKeyGateError(gate))
  }
  req.apiKeyKind = 'managed'
  req.apiKeyRecord = managed.record
  req._authVerified = true
  req._authVerifiedWithGate = Boolean(req._authVerifiedWithGate || keyGate)
  return true
}

function fetchWorkerModels(opts = {}) {
  const mappingKeys = Object.keys(routingConfig?.codex?.model_mappings || {})
  return gatewayModelCatalog({ ...opts, mappingKeys })
}

const importCommit = createImportCommit({
  cfg,
  routingConfigPath,
  getRoutingConfig: () => routingConfig,
  get routingConfig() {
    return routingConfig
  },
  get accountQuota() {
    return accountQuota
  },
  get poolScheduler() {
    return poolScheduler
  },
  get proxyPool() {
    return proxyPool
  },
  getSchedulerRuntime: () => schedulerRuntime,
  get schedulerRuntime() {
    return schedulerRuntime
  },
  slotRegistry,
  lifecycleTracker,
  applyVmConcurrency,
  applyVmRpm,
  probeUsageOne: (vmId) => usageProbeMonitor?.probeNow?.(vmId, 'post_import'),
})

const { commitImportedOauth, requireSlotProxy, officialCcStatsHandler } = importCommit

const handleKeySelf = createKeySelfHandler({
  json,
  requireAuth,
  requireAuthAsync,
  apiKeyStore,
  getUsageLogs: () => requestLog.repo,
})

const afoBackendModeStore = new AfoBackendModeStore()
const supplierTagStore = new SupplierTagStore()
const afoKeyMetaStore = new AfoKeyMetaStore()
const geminiMockStore = new GeminiMockStore()

// Issued tool calls outlive a restart, so returning long sessions keep their upstream cache prefix.
const issuedToolReplayStore = createIssuedToolReplayStore({ dir: path.join(dataDir, 'issued-tool-replay') })
const { handleProtocol, handleSearch, handleImages } = createHandleProtocol({
  getAttemptsRepo: () => attemptsRepo,
  issuedToolReplayStore,
  // The public handler routes `/v1/messages` itself and answers in the Anthropic
  // shape. Rewriting req.url into the session path made the response carry
  // `id: "messages"` and changed the path the request log attributes.
  handleGeminiMessages: (req, res, opts) => handleGeminiPublic(req, res, opts),
  handleGeminiPublic: (req, res, opts) => handleGeminiPublic(req, res, opts),
  afoBackendModeStore,
  supplierTagStore,
  afoKeyMetaStore,
  geminiMockStore,
  get geminiScheduler() {
    return geminiScheduler
  },
  geminiOwnerMap: () => geminiOwnersProxy.ownerMap(),
  admitCragInference: (input) => cragSubscription.admitInference(input),
  resyncCragLicense: (input) => cragSubscription.resyncSlotBinding(input),
  json,
  writeSSEHeaders,
  readBody,
  requireAuth,
  requireAuthAsync,
  cfg,
  requestLog,
  stickyRouter,
  accountQuota,
  apiKeyStore,
  apiScheduler,
  apiEndpointStore,
  stats,
  routingConfigPath,
  getRoutingConfig: () => routingConfig,
  get routingConfig() {
    return routingConfig
  },
  getHealthMonitor: () => healthMonitor,
  get healthMonitor() {
    return healthMonitor
  },
  getFailoverRunner: () => failoverRunner,
  get failoverRunner() {
    return failoverRunner
  },
  getPoolScheduler: () => poolScheduler,
  get poolScheduler() {
    return poolScheduler
  },
  getSchedulerRuntime: () => schedulerRuntime,
  get schedulerRuntime() {
    return schedulerRuntime
  },
  get groupsRepo() {
    return groupsRepo
  },
  slotRegistry,
  lifecycleTracker,
})

const { handleAgentSessions } = createHandleAgentSessions({
  json,
  readBody,
  requireAuth,
  requireAuthAsync,
  cfg,
  requestLog,
  stickyRouter,
  apiKeyStore,
  apiEndpointStore,
  stats,
  admitCragInference: (input) => cragSubscription.admitInference(input),
  resyncCragLicense: (input) => cragSubscription.resyncSlotBinding(input),
  geminiOwnerMap: () => geminiOwnersProxy.ownerMap(),
  getRoutingConfig: () => routingConfig,
  getPoolScheduler: () => poolScheduler,
  getSchedulerRuntime: () => schedulerRuntime,
  get schedulerRuntime() {
    return schedulerRuntime
  },
  get groupsRepo() {
    return groupsRepo
  },
})

const responsesWs = createResponsesWsHandler({
  handleProtocol,
  requireAuth,
  requireAuthAsync,
  json,
  getRouting: () => routingConfig,
  maxBodyBytes: cfg.limits.max_body_bytes,
  cfg,
  accountQuota,
  apiKeyStore,
  getSchedulerRuntime: () => schedulerRuntime,
  get schedulerRuntime() {
    return schedulerRuntime
  },
  getHealthMonitor: () => healthMonitor,
})

/**
 * One local egress row per VPS: rows for current nodes, and slots still on
 * another machine's row (the shared px-local before per-node rows) move onto
 * their own node's row, with the slot's recorded proxy rewritten to match.
 */
function syncNodeLocalEgress() {
  try {
    proxyPool.syncLocalNodes(clusterManager.list().map((node) => node.id))
    for (const move of proxyPool.adoptNodeLocalBindings()) {
      bindVmProxy(cfg.paths.project, move.vm_id, proxyPool.getProxyByIdWithAuth(move.to))
      console.log(`[local-egress] ${move.vm_id}: ${move.from} -> ${move.to}`)
    }
  } catch (e) {
    console.warn('[local-egress] node sync failed', e?.message || e)
  }
}

const clusterManager = new ClusterManager({
  repo: new ClusterNodesRepo(),
  dataDir,
  gateBin: process.env.KIN_CLUSTER_GATE_BIN || path.join(cfg.paths.project, 'bin', 'kin-slot-gate'),
  listen: { host: cfg.host, port: cfg.port },
  vmsOnNode: (nodeId) => listVms(cfg.paths.project).filter((vm) => vm.node_id === nodeId),
  assertNodeEditable: (nodeId) => {
    const runtimeAlive = Boolean(schedulerRuntime && schedulerRuntime.isCompletelyUnavailable?.() === false)
    const freshSnap = runtimeAlive ? schedulerRuntime.peekLiveSnapshot?.({ maxAgeMs: 15_000 }) || null : null
    if (runtimeAlive && !freshSnap) {
      void schedulerRuntime.fetchLiveSnapshot?.({ force: true }).catch(() => {})
    }
    const busy = listVms(cfg.paths.project).some((vm) => {
      if (vm.node_id !== nodeId) return false
      const vmBusy =
        runtimeAlive && !freshSnap
          ? 1
          : Number(poolScheduler?.totalVmInflight?.(vm.id, freshSnap) ?? poolScheduler?.vmInflight?.get(vm.id) ?? 0)
      return vmBusy > 0 || vmLockBusy(path.join(cfg.paths.project, 'vms', `${vm.id}.json`))
    })
    if (busy || nodeImageBuildRunning(nodeId)) {
      throw new ClusterError(409, 'node_in_use', '节点仍有进行中的请求、虚拟机操作或镜像构建，请完成后重试')
    }
  },
  onNodesChanged: () => syncNodeLocalEgress(),
  // A node's local row follows its link: re-probe as soon as the link settles.
  onLinkState: (nodeId, state) => {
    if (state === 'ready' || state === 'error' || state === 'backoff') {
      proxyPool.probeLocalNode(nodeId).catch(() => {})
    }
    // Slot image tags change with every control-plane upgrade: rebuild what is missing now,
    // not when the first slot lands there.
    if (state === 'ready') warmNodeSlotImages(nodeId)
    if (state === 'ready') {
      void (async () => {
        for (const vm of listVms(cfg.paths.project)) {
          if (vm.node_id !== nodeId || resolveKernelDataplane(vm, routingConfig) !== 'crag') continue
          const result = await syncRemoteSlotRestartPolicy(vm, routingConfig)
          if (!result.ok) console.warn('[crag-restart-policy]', vm.id, result.code || 'sync_failed')
        }
      })().catch(() => console.warn('[crag-restart-policy] node reconciliation failed', nodeId))
    }
  },
})
localEgressCluster = clusterManager
bindPlacement({ manager: clusterManager, projectRoot: cfg.paths.project })
await startNodeEgressSocks({ clientFor: (nodeId) => clusterManager.client(nodeId) })
if (STANDBY) {
  clusterManager.prewarmLinks()
  // Hash the slot image payloads now (read-only CPU). Otherwise the new leader does it on the event loop
  // as each node link comes up after activation (warmNodeSlotImages), stalling requests for seconds.
  // `standby-warm` tells the deploy that activating now costs the first requests nothing.
  setImmediate(async () => {
    const startedAt = Date.now()
    for (const kernel of Object.keys(OS_CATALOG)) {
      try {
        slotImageSpec(cfg.paths.project, kernel)
      } catch {}
      await new Promise((resolve) => setImmediate(resolve))
    }
    const links = await clusterManager.prewarmReady({ timeoutMs: 20_000 })
    console.log(JSON.stringify({ event: 'standby-warm', ms: Date.now() - startedAt, links }))
  })
}
runAtActivation('cluster', () => {
  clusterManager.start()
  return clusterManager.restoreSlotRelays()
})
// Live memory pressure per machine: new conversations avoid hosts low on MemAvailable (overcommit guard).
const hostMemoryPressure = installHostMemoryPressure(
  createHostMemoryPressure({
    getConfig: () => routingConfig.host_memory_pressure,
    listNodes: () => clusterManager.list().map((node) => node.id),
    readNode: (id) => clusterManager.nodeHostMemory(id),
  }),
)
runAtActivation('host-memory', () => hostMemoryPressure.start())
async function syncBootEgress() {
  syncNodeLocalEgress()
  if (proxyPool.snapshot().config.ipv6_enabled !== true) {
    const exits = await syncIpv6ProxyEgress(cfg.paths.project, proxyPool)
    for (const exit of exits.filter((item) => !item.ok)) {
      console.warn('[ipv6-policy] exit not blocked', exit.vm_id || exit.proxy_id, exit.error)
    }
  }
}
if (STANDBY) runAtActivation('egress-sync', syncBootEgress)
else await syncBootEgress()
const clusterRoutes = createClusterRoutes({ manager: clusterManager, json, readBody, ok: panel.ok })
const slotShell = createSlotShell({
  projectRoot: cfg.paths.project,
  importOauth: commitImportedOauth,
})
const slotDesktop = createSlotDesktop({ projectRoot: cfg.paths.project })
for (const vm of listVms(cfg.paths.project)) {
  if (isCodexVm(vm)) continue
  try {
    ensureSlotSubscriptionType(path.join(cfg.paths.project, 'vms', vm.id, 'cli-home'), vm.account_tier, {
      source: vm.account_tier_source,
    })
  } catch (error) {
    console.warn('[credential-subscription]', vm.id, error?.message || error)
  }
}
cliNodeGuard = createCliNodeGuard({
  listTargets: () => listVms(cfg.paths.project),
  liveTokens: () => slotShell.liveShellTokens?.() || [],
  getRouting: () => routingConfig,
})
// Opt-in (routing.crag_zombie_guard.enabled): power-cycles idle CRAG slots whose
// gateway worker left unreaped claude children, through the panel 恢复服务 path.
cragZombieGuard = createCragZombieGuard({
  config: routingConfig.crag_zombie_guard,
  listTargets: () => listVms(cfg.paths.project),
  getRouting: () => routingConfig,
  getVm: (id) => getVm(cfg.paths.project, id),
  inflight: (id) => {
    const local = Number(poolScheduler?.vmInflight?.get(id)) || 0
    if (schedulerRuntime && schedulerRuntime.isCompletelyUnavailable?.() === false) {
      const freshSnap = schedulerRuntime.peekLiveSnapshot?.({ maxAgeMs: 15_000 }) || null
      if (!freshSnap) {
        void schedulerRuntime.fetchLiveSnapshot?.({ force: true }).catch(() => {})
        return Math.max(1, local)
      }
      return Number(poolScheduler?.totalVmInflight?.(id, freshSnap)) || local
    }
    return Number(poolScheduler?.totalVmInflight?.(id)) || local
  },
  nativeHealth: (vm) => rustKernelHealth(slotExec(cfg.paths.project, vm), { timeoutMs: 2000 }),
  isFaulted: (id) => kernelFaults.has(id),
  lockBusy: (id) => vmLockBusy(path.join(cfg.paths.project, 'vms', `${id}.json`)),
  recover: (vm, { beforeStop = null, verifyAfter = null } = {}) =>
    withVmLock(path.join(cfg.paths.project, 'vms', `${vm.id}.json`), async () => {
      const fresh = getVm(cfg.paths.project, vm.id)
      if (!fresh || !isCragZombieGuardTarget(fresh, routingConfig) || !isCragZombieGuardSchedulable(fresh)) {
        return { ok: false, code: 'slot_state_changed' }
      }
      const result = await recoverSlot({
        projectRoot: cfg.paths.project,
        id: vm.id,
        proxyPool,
        routing: routingConfig,
        fillTimezone: (id) => fillVmTimezoneFromExit(cfg.paths.project, proxyPool, id),
        watchdog: kernelWatchdog,
        poolScheduler,
        internal: true,
        clearUnschedulable: false,
        beforeStop,
        verifyAfter,
      })
      if (result.ok && result.report?.ok === true && result.post_verify?.ok !== false) {
        panel.resetVmCircuit({ cfg, poolScheduler, schedulerRuntime, id: vm.id })
        releaseKernelInstallSafetyHold(cfg.paths.project, vm.id, kernelWatchdog)
      }
      return result
    }),
  park: (id, detail) => markUnschedulable(cfg.paths.project, id, 'maintenance_failed', detail),
  notify: (message) =>
    routingConfig.notify?.enabled
      ? dispatchNotify(routingConfig.notify, message)
      : Promise.resolve({ ok: false, skipped: 'disabled' }),
})
for (const vm of listVms(cfg.paths.project)) {
  if (isCodexVm(vm)) continue
  try {
    stripWorkerCredentialEmail(path.join(cfg.paths.project, 'vms', vm.id, 'cli-home'))
  } catch (error) {
    console.warn('[credential-email-strip]', vm.id, error?.message || error)
  }
}

const listCragTargets = () =>
  listVms(cfg.paths.project)
    .map(({ id }) => getVm(cfg.paths.project, id))
    .filter(Boolean)

const isCragSlot = (vm) => !isNativeNodeVm(vm) && !isCodexVm(vm) && resolveKernelDataplane(vm, routingConfig) === 'crag'

const cragSubscription = createCragSubscription({
  projectRoot: cfg.paths.project,
  listTargets: listCragTargets,
  runtimeInventory: createCragRuntimeInventory({
    projectRoot: cfg.paths.project,
    listTargets: listCragTargets,
    getRouting: () => routingConfig,
  }),
  getTarget: (id) => getVm(cfg.paths.project, id),
  isLocalCragSlot: (vm) =>
    !isNativeNodeVm(vm) &&
    !isCodexVm(vm) &&
    (vm.node_id || isKvmRuntime(vm) || Boolean(installedCragV2Root(cfg.paths.project, vm))),
  isSubscriptionSlot: isCragSlot,
  assertReady: (vm, opts) => assertCragSubscriptionTarget(cfg.paths.project, vm, routingConfig, opts),
  isSlotEnabled: (vm, opts) => isCragSubscriptionSlotEnabled(cfg.paths.project, vm, routingConfig, opts),
})
configureCragRuntimeAdmission(cfg.paths.project, cragSubscription.withRuntimeAdmission)

function isCragShopAdmin(owner) {
  if (owner?.startsWith('panel:')) {
    const record = panelUsers.getById(owner.slice('panel:'.length))
    return !!record?.enabled && record.role === 'admin'
  }
  const configured = getPanelAdmin()
  return (
    !!configured.password &&
    owner === `configured-admin:${configured.username}` &&
    !panelUsers.getByUsername(configured.username)
  )
}

const cragShopActivationEnabled =
  process.env.KIN_CRS_MOCK !== '1' && process.env.VM2API_CRAG_SHOP_AUTO_ACTIVATION !== '0'
const handleCragShop = createCragShopHandler({
  getDb,
  dataDir: cfg.paths.data,
  publicBaseUrl: cfg.base_url,
  json,
  readRawBody,
  subscription: cragSubscription,
  isCurrentAdmin: (req) => isCragShopAdmin(req.panelBuyerOwner),
  isActivationAdmin: isCragShopAdmin,
  allowDeviceRequest: () => allowRate('crag-shop:device'),
  activationEnabled: cragShopActivationEnabled,
})

// Runtime CRAGGemini trust root: uses KIN_GEMINI_PUBLIC_KEY_FILE when configured for
// authority rotation, otherwise verifies against the SHA-256 pin in deploy/payload.json
// (never self-attesting from share/gemini/current).
const geminiCragSubscription = createGeminiCragSubscription({
  projectRoot: cfg.paths.project,
  dataDir: cfg.paths.data,
  publicKeyFile: process.env.KIN_GEMINI_PUBLIC_KEY_FILE || null,
  callHost: callGeminiHost,
})
const handleGeminiCragShop = createGeminiCragShopHandler({
  getDb,
  dataDir: cfg.paths.data,
  publicBaseUrl: cfg.base_url,
  json,
  readRawBody,
  subscription: geminiCragSubscription,
  isCurrentAdmin: (req) => isCragShopAdmin(req.panelBuyerOwner),
  isActivationAdmin: isCragShopAdmin,
})
const geminiTerminal = createGeminiTerminal({ proxyPool: () => proxyPool, geminiOwnersRepo: geminiOwnersProxy })
const geminiSlotPrefs = createGeminiSlotPrefs({
  settingsRepo: {
    get: (key, fallback) => new SettingsRepo().get(key, fallback),
    set: (key, value) => new SettingsRepo().set(key, value),
  },
})
const geminiTurnState = getCacheRuntime().stateClient
if (!geminiTurnState.redisConfig) console.warn('[gemini] No shared Redis configured; turn isolation is process-local')
const geminiScheduler = createGeminiScheduler({
  turnStateClient: geminiTurnState.redisConfig ? geminiTurnState : null,
  callHost: callGeminiHost,
  resolveProxy: (proxyId, envOwnerId) => geminiProxyFor(proxyPool, proxyId, { ownerUserId: envOwnerId }),
  resolveProxyEgressOptions: (proxyId, envOwnerId) =>
    geminiProxyEgressOptionsFor(proxyPool, proxyId, { ownerUserId: envOwnerId }),
  resolveProxyIp: (proxyId, envOwnerId) => geminiProxyIpFor(proxyPool, proxyId, { ownerUserId: envOwnerId }),
  poolScheduler,
  stickyRouter,
  apiKeyStore,
  groupsRepo: { rateMultiplier: (id) => groupsRepo.rateMultiplier(id) },
  geminiOwnersRepo: geminiOwnersProxy,
  slotPrefs: geminiSlotPrefs,
  inferenceEvidence: createGeminiInferenceEvidence({
    settingsRepo: {
      get: (key, fallback) => new SettingsRepo().get(key, fallback),
      set: (key, value) => new SettingsRepo().set(key, value),
    },
  }),
  cragSubscription: geminiCragSubscription,
  getRoutingConfig: () => routingConfig,
  getAttemptsRepo: () => attemptsRepo,
  getSchedulerRuntime: () => schedulerRuntime,
  get schedulerRuntime() {
    return schedulerRuntime
  },
  requestLog,
  getRequestLog: () => requestLog,
  slotRegistry,
  lifecycleTracker,
  listCacheTtlMs: 2000,
})
geminiScheduler.setLifecycleTracker?.(lifecycleTracker)
geminiScheduler.setSlotRegistry?.(slotRegistry)
geminiScheduler.setRequestLog?.(requestLog)
geminiUsageProbeMonitor = createGeminiPanelUsageProbeMonitor({
  callHost: callGeminiHost,
  proxyPool: () => proxyPool,
  slotPrefs: geminiSlotPrefs,
  geminiScheduler,
  geminiOwnersRepo: geminiOwnersProxy,
  slotRegistry,
  lifecycleTracker,
  deadSlotReaper: {
    scheduleGeminiAutoStop: (...args) => deadSlotReaper?.scheduleGeminiAutoStop?.(...args),
    cancelGeminiAutoStop: (...args) => deadSlotReaper?.cancelGeminiAutoStop?.(...args),
  },
  getRoutingConfig: () => routingConfig,
})
geminiScheduler.usageProbeMonitor = geminiUsageProbeMonitor
// A Codex slot that hit a quota window is parked until the reset the upstream announced,
// which can be days out; this rechecks such a parked slot out of band and releases it as
// soon as a fresh usage sample shows both windows recovered (see the module header).
quotaCooldownRevalidationMonitor = createCodexQuotaCooldownRevalidation({
  config: routingConfig.quota_cooldown_revalidation,
  getSchedulerRuntime: () => schedulerRuntime || poolScheduler?.schedulerRuntime,
  // Same read-only usage call as the panel's `POST /api/panel/vms/:id/probe`.
  probeOne: (vmId) =>
    queryOpenaiQuota({
      projectRoot: cfg.paths.project,
      vmId,
      rotate: true,
      policy: normalizeCodexRouting(routingConfig.codex).quota,
      userAgent: codexUserAgentOverride(routingConfig) || '',
      slotRegistry,
      lifecycleTracker,
    }),
  accountQuota,
  formatNodeKey,
  logger: {
    info: (line) => console.log(line),
    warn: (line) => console.warn(line),
  },
})
const handleGeminiPublic = createGeminiPublicHandler({
  json,
  readBody,
  scheduler: geminiScheduler,
  stickyRouter,
  requestLog,
  groupsRepo: { rateMultiplier: (id) => groupsRepo.rateMultiplier(id) },
  apiKeyStore,
  getRoutingConfig: () => routingConfig,
  getHealthMonitor: () => healthMonitor,
  getSchedulerRuntime: () => schedulerRuntime,
  get schedulerRuntime() {
    return schedulerRuntime
  },
  cfg,
  geminiOwnerMap: () => geminiOwnersProxy.ownerMap(),
  geminiOwnersRepo: geminiOwnersProxy,
  afoBackendModeStore,
  supplierTagStore,
  afoKeyMetaStore,
  geminiMockStore,
  slotRegistry,
  lifecycleTracker,
})
schedulerRuntime = createSchedulerRuntime({
  cfg,
  ...(GATEWAY_EMBEDDED ? { clientOptions: { manageProcess: false, autoRestart: false } } : {}),
  isStandby: STANDBY,
  getDb,
  settings: () => new SettingsRepo(),
  getVms: () => listVms(cfg.paths.project, routingConfig),
  getRoutingConfig: () => routingConfig,
  apiKeyStore,
  apiEndpointStore,
  accountQuota,
  codexRuntimeStore,
  dailySessionGate,
  poolScheduler: () => poolScheduler,
  geminiScheduler: () => geminiScheduler,
  geminiSlotPrefs,
  geminiOwnersRepo: geminiOwnersProxy,
  cragSubscription,
  geminiCragSubscription,
  proxyPool: () => proxyPool,
  hostMemoryPressure,
  onError: (err, info) => {
    console.warn(`[scheduler-runtime] ${info?.phase || 'error'}:`, err?.message || err)
  },
})
schedulerRuntime.setResetSlotKernelHandler(async ({ filter = {}, nodeKey = null, sessionIds = [] } = {}) => {
  const allowAll = Boolean(filter.allowAll || filter.all)
  const targetSession = filter.session_id ? String(filter.session_id).trim() : null
  const vmIds = new Set()
  if (filter.node_id && (!filter.node_type || filter.node_type === 'claude_vm')) {
    vmIds.add(String(filter.node_id).trim())
  }
  if (nodeKey) {
    try {
      const parsed = parseNodeKey(nodeKey)
      if (parsed?.node_id && parsed.node_type === 'claude_vm') vmIds.add(String(parsed.node_id).trim())
    } catch {}
  }
  if (allowAll) {
    resetSlotSessionState({ all: true })
  } else {
    for (const sid of new Set([targetSession, ...(Array.isArray(sessionIds) ? sessionIds : [])].filter(Boolean))) {
      resetSlotSessionState({ sessionId: sid })
    }
    if (!targetSession) {
      for (const vmId of vmIds) {
        const vm = getVm(cfg.paths.project, vmId)
        resetSlotSessionState({
          vmId,
          accountId: vm?.claude?.account_uuid || vm?.account_uuid || null,
        })
      }
    }
  }
  const targetVms = allowAll
    ? listVms(cfg.paths.project, routingConfig)
        .map((v) => v?.id)
        .filter(Boolean)
    : [...vmIds]
  for (const vmId of targetVms) {
    const vm = getVm(cfg.paths.project, vmId)
    if (!vm || isCodexVm(vm)) continue
    const slotDir = path.join(cfg.paths.project, 'vms', vmId)
    if (!targetSession) {
      try {
        await slotHost(vm).resetSessionState?.(vm, slotDir)
      } catch {}
    }
    triggerRustKernelSlotReset(vm, slotDir, {
      sessionId: targetSession,
      wipeDisk: !targetSession,
    })
  }
})
poolScheduler?.setSchedulerRuntime?.(schedulerRuntime)
failoverRunner?.setSchedulerRuntime?.(schedulerRuntime)
failoverRunner?.setLifecycleTracker?.(lifecycleTracker)
apiScheduler?.setSchedulerRuntime?.(schedulerRuntime)
deadSlotReaper = createDeadSlotReaper({
  projectRoot: cfg.paths.project,
  getConfig: () => routingConfig?.dead_slot_reap,
  withVmLock,
  stopSlot,
  kernelWatchdog,
  poolScheduler,
  waitForSlotDrain: (ps, ids, opts) => waitForSlotDrain(poolScheduler || ps, ids, opts),
  pushSchedulerTelemetry: (nodes) => schedulerRuntime?.enqueueTelemetry?.(nodes),
  slotPrefs: geminiSlotPrefs,
  callGeminiHost,
  geminiInflightOf: (envId) => geminiScheduler?.inflightOf?.(envId) || 0,
  releaseGeminiSeat: (envId) => geminiCragSubscription?.releaseEnvironment?.(envId, { ignoreMissing: true }),
  getGeminiOwner: (envId) => geminiOwnersProxy?.getOwner?.(envId) ?? null,
  syncSchedulerConfig: (reason = 'dead_slot_reap_gemini') =>
    geminiScheduler?.syncConfigNow?.(reason) ?? schedulerRuntime?.syncConfigNow?.(reason),
  onLifecycleEvent: (ev) => lifecycleTracker?.recordEvent?.(ev),
})
geminiScheduler.setDeadSlotReaper?.(deadSlotReaper)
const integrationTokenStore = new IntegrationTokenStore()
const handlePanel = createPanelHandler({
  codexRuntimeStore,
  getDb,
  getSchedulerRuntime: () => schedulerRuntime,
  get schedulerRuntime() {
    return schedulerRuntime
  },
  slotRegistry,
  lifecycleTracker,
  integrationTokenStore,
  afoBackendModeStore,
  supplierTagStore,
  afoKeyMetaStore,
  geminiMockStore,
  cragSubscription,
  geminiCragSubscription,
  geminiOwnersRepo: geminiOwnersProxy,
  geminiSlotPrefs,
  geminiScheduler,
  handleCragShop,
  handleGeminiCragShop,
  json,
  writeSSEHeaders,
  readBody,
  readRawBody,
  requireAuth,
  requireAuthAsync,
  cfg,
  routingConfigPath,
  get routingConfig() {
    return routingConfig
  },
  set routingConfig(v) {
    routingConfig = v
  },
  stickyRouter,
  accountQuota,
  dailySessionGate,
  getDailySessionGate: () => dailySessionGate,
  get poolScheduler() {
    return poolScheduler
  },
  get healthMonitor() {
    return healthMonitor
  },
  get usageProbeMonitor() {
    return usageProbeMonitor
  },
  get quotaCooldownRevalidationMonitor() {
    return quotaCooldownRevalidationMonitor
  },
  get geminiUsageProbeMonitor() {
    return geminiUsageProbeMonitor
  },
  get warmupMonitor() {
    return warmupMonitor
  },
  get cragZombieGuard() {
    return cragZombieGuard
  },
  get deadSlotReaper() {
    return deadSlotReaper
  },
  get notifyMonitor() {
    return notifyMonitor
  },
  get kernelWatchdog() {
    return kernelWatchdog
  },
  get runtimeRepo() {
    return runtimeRepo
  },
  get groupsRepo() {
    return groupsRepo
  },
  getAttemptsRepo: () => attemptsRepo,
  get attemptsRepo() {
    return attemptsRepo
  },
  get proxyPool() {
    return proxyPool
  },
  apiKeyStore,
  apiEndpointStore,
  apiScheduler,
  panelUsers,
  requestLog,
  vmTestSchedule,
  backupService,
  stats,
  persistRoutingPatch,
  applyVmConcurrency,
  applyVmRpm,
  applyVmSessionSlots,
  applyVmMaxSessions,
  inheritVmScheduling,
  applyVmQuotaOverride,
  initPoolRuntime,
  poolSchedulerConfig,
  commitImportedOauth,
  requireSlotProxy,
  officialCcStatsHandler,
  refreshWorkerCredentialForVm,
  fetchWorkerModels,
  clusterRoutes,
  clusterManager,
  slotShell,
  slotDesktop,
  geminiTerminal,
})
const handleIntegration = createIntegrationHandler({
  tokenStore: integrationTokenStore,
  backendModeStore: afoBackendModeStore,
  apiKeyStore,
  handlePanel,
  json,
  readBody,
})

let geminiTerminalDrain
// Timers started in the leader-only background block; stopped at handover or on server close.
const leaderStoppers = []
function onLeaderStop(fn) {
  leaderStoppers.push(fn)
}
let leaderJobsStopped = false
function stopLeaderJobs() {
  if (leaderJobsStopped) return
  leaderJobsStopped = true
  for (const fn of leaderStoppers.splice(0)) {
    try {
      fn()
    } catch {}
  }
  try {
    vmTestSchedule.stop()
  } catch {}
  try {
    backupService.stopScheduler()
    void backupService.abortRunning()
  } catch {}
  try {
    proxyPool.stopScheduler()
  } catch {}
  try {
    healthMonitor?.stop?.()
  } catch {}
  try {
    credentialRefreshMonitor?.stop?.()
  } catch {}
  try {
    kernelWatchdog?.stop?.()
    slotCapacityReconciler.stop()
  } catch {}
  try {
    hostMemoryPressure?.stop?.()
  } catch {}
  try {
    cliNodeGuard?.stop?.()
  } catch {}
  try {
    cragZombieGuard?.stop?.()
  } catch {}
  try {
    deadSlotReaper?.stop?.()
  } catch {}
  try {
    usageProbeMonitor?.stop?.()
  } catch {}
  try {
    quotaCooldownRevalidationMonitor?.stop?.()
  } catch {}
  try {
    geminiUsageProbeMonitor?.stop?.()
  } catch {}
  try {
    warmupMonitor?.stop?.()
  } catch {}
  try {
    catalogMonitor?.stop?.()
  } catch {}
  try {
    notifyMonitor?.stop?.()
  } catch {}
  try {
    accountQuota?.stopQuotaFlusher?.()
  } catch {}
  try {
    apiKeyStore?.stopUsageFlusher?.()
  } catch {}
  try {
    evidenceStore?.stop?.()
  } catch {}
}

// Blue/green step 2 (SIGUSR1): stop every leader job and hand the data-dir lock to the standby.
// The listener stays open, so requests arriving before haproxy switches over are still served.
async function handoverLeadership() {
  // Only a blue/green controller has a successor; a plain one would stop its jobs and drop the lock for nobody.
  if (!BLUEGREEN) {
    console.warn('[handover] SIGUSR1 ignored: not started as a blue/green controller (KIN_STANDBY=1)')
    return false
  }
  if (handoverRole() !== 'leader' || !standbyActive) return false
  stopLeaderJobs()
  // Logged before anything that can wait: from here on this controller runs no leader jobs, so if the
  // release below comes late, bg-deploy.sh must restart it as leader, not just remove the standby.
  console.log(JSON.stringify({ event: 'handover-jobs-stopped' }))
  // Flush final dirty sticky/penalty/quota deltas while still holding the leader flock. Not bounded:
  // demoting with a drain still running would drop the rest of its batches. A flush slower than the
  // script's wait costs a restart of this controller instead.
  await Promise.allSettled([
    Promise.resolve().then(() => accountQuota?.flushQuota?.()),
    (async () => {
      await schedulerRuntime?.drainPersistenceNow?.()
    })(),
  ])
  schedulerRuntime?.demoteToStandby?.()
  setHandoverRole('draining')
  // Publish our live load first, so the new leader counts it from its first scheduling decision.
  try {
    foreignLoadWriter = startLoadWriter({
      file: foreignLoadPath(dataDir),
      read: () => exportLiveLoad({ scheduler: poolScheduler, accountQuota, apiKeys: apiKeyStore }),
    })
  } catch (e) {
    console.warn('[handover] foreign load writer failed', e?.message || e)
  }
  const unlocked = await controlPlaneFlock(['-u'])
  endPanelStreams()
  console.log(
    JSON.stringify({
      event: 'handover-released',
      ok: unlocked.status === 0,
      inflight: gracefulShutdown.getActiveCount(),
    }),
  )
  return unlocked.status === 0
}

// Panel live streams (/api/panel/pool/stream) never end on their own. A controller that is handing over or
// shutting down ends them, so an open panel tab does not hold the drain for its whole timeout; the browser
// reconnects (through haproxy, to the leader) and polls meanwhile.
const panelStreams = new Set()
function endPanelStreams() {
  for (const res of panelStreams) {
    try {
      res.end()
    } catch {}
  }
  panelStreams.clear()
}

const gracefulShutdown = createGracefulShutdown({
  drainTimeoutMs: resolveDrainTimeoutMs(process.env),
  // A backup worker stuck in VACUUM INTO keeps process.exit() waiting on its thread; the database is
  // closed by now and the snapshot is a scratch copy, so after a short grace exit hard.
  exit: (code) => {
    const deadline = Date.now() + (GATEWAY_EMBEDDED ? 500 : 5_000)
    const tick = () => {
      if (!backupService.busy) return process.exit(code)
      if (Date.now() > deadline) {
        console.warn('[shutdown] backup worker still busy; forcing exit')
        return process.kill(process.pid, 'SIGKILL')
      }
      setTimeout(tick, 100)
    }
    tick()
  },
  beforeDrain: async () => {
    endPanelStreams()
    geminiTerminalDrain = geminiTerminal.close()
    // A handed-over controller keeps recording usage for the streams it is still finishing.
    if (handoverRole() !== 'draining') installJevUsageRecorder(null)
    stopLeaderJobs()
  },
  afterDrain: async () => {
    stopRiskGcTimer()
    try {
      unsubDistillInvalidation?.()
    } catch {}
    foreignLoadWriter?.stop()
    try {
      stopVmWatch()
    } catch {}
    try {
      stopAllRustKernels()
    } catch {}
    try {
      accountQuota?.stopQuotaFlusher?.()
    } catch {}
    try {
      apiKeyStore?.stopUsageFlusher?.()
    } catch {}
    try {
      installJevUsageRecorder(null)
    } catch {}

    const phase1TimeoutMs = GATEWAY_EMBEDDED ? 2_000 : 3_000
    const phase2TimeoutMs = GATEWAY_EMBEDDED ? 1_000 : 3_000

    // Phase 1: concurrently flush/stop all independent subsystems under bounded per-task timeouts.
    const phase1Tasks = [
      { name: 'gemini-terminal', timeoutMs: 2_000, fn: () => geminiTerminalDrain },
      ...(handoverRole() !== 'draining' && !isOverlap()
        ? [
            {
              name: 'shared-codex-kernel',
              fn: async () => {
                await stopSharedCodexKernel({ projectRoot: cfg.paths.project })
                stopAllCodexKernels()
              },
            },
          ]
        : []),
      {
        name: 'cluster-manager',
        // After a handover the relay socket paths belong to the new leader: close ours, leave the files.
        fn: () => clusterManager.stop({ unlink: handoverRole() !== 'draining' }),
      },
      {
        name: 'scheduler-runtime',
        fn: () =>
          schedulerRuntime?.shutdown?.({
            drain: handoverRole() !== 'draining',
            stopProcess: !GATEWAY_EMBEDDED,
          }),
      },
      { name: 'account-quota', fn: () => accountQuota?.flushQuota?.() },
      { name: 'codex-runtime-store', fn: () => codexRuntimeStore?.close?.() },
      { name: 'api-key-usage', fn: () => apiKeyStore.close() },
      { name: 'proxy-pool', fn: () => proxyPool?.flush?.() },
      { name: 'jev-usage', fn: () => jevUsageRepo.close() },
      { name: 'credential-lifecycle', fn: () => lifecycleTracker?.stop?.() },
      { name: 'pg-log-writer', fn: () => stopPgLogWriter() },
      { name: 'write-behind', fn: () => flushWrites() },
      { name: 'issued-tool-replay', fn: () => issuedToolReplayStore?.flush?.() },
      { name: 'panel-sessions', fn: () => flushPanelSessionsAsync() },
      { name: 'redaction', fn: () => stopRedaction() },
      {
        name: 'request-log',
        fn: async () => {
          await evidenceStore?.close?.().catch(() => {})
          await requestLog?.close?.()
        },
      },
    ]
    await runBoundedShutdownPhase(phase1Tasks, { timeoutMs: phase1TimeoutMs, phase: 'shutdown' })

    // Phase 2: sequentially close cache runtime and database pool after all business flushes settle.
    await runBoundedShutdownPhase([{ name: 'cache-runtime', fn: () => closeCacheRuntime() }], {
      timeoutMs: phase2TimeoutMs,
      phase: 'shutdown',
    })
    await runBoundedShutdownPhase([{ name: 'database', fn: () => closeDatabaseAsync() }], {
      timeoutMs: phase2TimeoutMs,
      phase: 'shutdown',
    })
  },
})

const server = http.createServer(async (req, res) => {
  try {
    res.req = req
    const url = parseRequestUrl(req)
    if (url && (isCragShopPath(url.pathname) || isGeminiCragShopPath(url.pathname))) {
      res.setHeader('Cache-Control', 'no-store')
    }
    if (req.method === 'OPTIONS') {
      res.writeHead(204, corsHeadersForRequest(req))
      return res.end()
    }

    if (!url) {
      return json(res, 400, { error: { message: 'Invalid URL', type: 'invalid_request' } })
    }
    const p = url.pathname
    const role = handoverRole()
    if (role !== 'leader' && (p === '/health' || p === '/healthz')) {
      // haproxy keeps a standby/draining server out of rotation by state, not by health.
      if (!(role === 'draining' && gracefulShutdown.isShuttingDown())) return json(res, 200, { status: 'ok', role })
    }
    const isAdminOrControlPath =
      p === '/health' ||
      p === '/healthz' ||
      p.startsWith('/admin') ||
      p.startsWith('/api/panel') ||
      p.startsWith('/api/integration')
    if (
      role === 'standby' ||
      (role === 'draining' &&
        (p.startsWith('/admin') || p.startsWith('/api/panel') || p.startsWith('/api/integration')))
    ) {
      // Admin writes go only to the leader; a standby serves nothing until it holds the lock.
      res.setHeader('Connection', 'close')
      const standbyCode = role === 'standby' ? CONTROLLER_STANDBY : CONTROLLER_DRAINING
      if (!isAdminOrControlPath) {
        const overloaded = makeClientOverload429Error({ code: standbyCode, retryAfterSec: 1 })
        res.setHeader('retry-after', '1')
        return json(res, overloaded.status, overloaded.body)
      }
      return json(res, 503, {
        error: {
          type: 'overloaded_error',
          code: standbyCode,
          message: 'Gateway is switching versions; retry shortly',
        },
      })
    }
    if (
      p === '/api/panel/pool/stream' ||
      p === '/api/panel/scheduler/events' ||
      (p.startsWith('/api/panel/') && String(req.headers.accept || '').includes('text/event-stream'))
    ) {
      panelStreams.add(res)
      res.once('close', () => panelStreams.delete(res))
    }
    if (gracefulShutdown.isShuttingDown()) {
      res.setHeader('Connection', 'close')
      if (p === '/health' || p === '/healthz') {
        return json(res, 503, { status: 'shutting_down' })
      }
      if (!isAdminOrControlPath) {
        const overloaded = makeClientOverload429Error({ code: 'server_shutting_down', retryAfterSec: 1 })
        res.setHeader('retry-after', '1')
        return json(res, overloaded.status, overloaded.body)
      }
      return json(res, 503, {
        error: {
          type: 'overloaded_error',
          code: 'server_shutting_down',
          message: 'Gateway is shutting down; retry shortly',
        },
      })
    }
    gracefulShutdown.trackRequest(req, res)

    if (isTelemetryPath(p)) {
      return json(res, 200, telemetryInterceptResponse(p))
    }

    if (
      backupService.isRestoring &&
      (p.startsWith('/v1/') ||
        p.startsWith('/v1beta/') ||
        p === '/messages' ||
        p === '/chat/completions' ||
        p === '/responses')
    ) {
      const overloaded = makeClientOverload429Error({ code: 'restore_in_progress', retryAfterSec: 1 })
      res.setHeader('retry-after', '1')
      return json(res, overloaded.status, overloaded.body)
    }

    if (p.startsWith('/api/integration')) {
      const handled = await handleIntegration(req, res, url)
      if (handled !== false) return
    }

    if (p.startsWith('/admin') || p.startsWith('/api/panel')) {
      const handled = await handlePanel(req, res, url)
      if (handled !== false) return
    }

    if (req.method === 'GET' && !shouldSkipWebDistPath(p) && (await tryServeWebDist(res, cfg.paths.project, p, req)))
      return
    if (req.method === 'GET' && isConsoleEntry(p)) {
      return json(res, 404, { error: { message: 'console not found; run pnpm -C web build' } })
    }

    // Liveness check: no authentication or inference.
    if ((req.method === 'GET' || req.method === 'HEAD') && p === '/healthz') {
      if (req.method === 'HEAD') {
        res.writeHead(200)
        return res.end()
      }
      return json(res, 200, { status: 'ok' })
    }

    if (req.method === 'GET' && (p === '/' || p === '/health')) {
      return json(res, 200, {
        status: 'ok',
        service: 'vm2api',
        base_url: cfg.base_url,
        rewrite: cfg.rewrite.enabled ? 'on' : 'off',
        intercept_rules: cfg.intercept.rules.length,
        active_vm: getActiveVmId(cfg.paths.project),
        features: featuresNow(),
        capabilities: GATEWAY_CAPABILITIES,
        limitations: LIMITATIONS,
        stats,
        health_probe: healthMonitor?.getSnapshot?.() || null,
        api_kernel: {
          ...apiKernelSnapshot(cfg),
          endpoints: apiEndpointStore.listRaw().filter((ep) => !ep.disabled).length,
        },
      })
    }

    if (req.method === 'GET' && p === '/v1/meta') {
      const ctOpen = countTokensEnabled(routingConfig)
      return json(res, 200, {
        base_url: cfg.base_url,
        rewrite_default: cfg.rewrite.enabled,
        features: featuresNow(),
        capabilities: GATEWAY_CAPABILITIES,
        limitations: LIMITATIONS,
        endpoints: {
          chat_completions: '/v1/chat/completions',
          responses: '/v1/responses',
          messages: '/v1/messages',
          ...(ctOpen ? { count_tokens: '/v1/messages/count_tokens' } : {}),
          usage: '/v1/usage',
          me_quota: '/v1/me/quota',
          me_usage: '/v1/me/usage',
          models: '/v1/models',
          intercept_rules: '/admin/intercept/rules',
        },
        vm: { id: cfg.vm.id, email: cfg.vm.email },
      })
    }

    const singleModelGet = req.method === 'GET' ? parseGeminiModelGetPath(p) : null
    if (
      req.method === 'GET' &&
      (p === '/v1/models' || p === '/models' || p === '/v1beta/models' || Boolean(singleModelGet))
    ) {
      if (!(await requireAuthAsync(req, res))) return
      const modelOwnerScope = ownerScopeFromRequest(req, apiKeyStore?.users)
      const modelVms = listVms(cfg.paths.project)
      const modelApiEndpoints = apiEndpointStore.listRaw()
      const afoModelCfg = afoBackendModeStore.getConfig()
      const buyerModelScope =
        req.apiKeyKind === 'managed' && req.apiKeyRecord?.id && afoModelCfg.enabled
          ? resolveAfoBuyerResourceScope({
              keyRecord: req.apiKeyRecord,
              keyMeta: afoKeyMetaStore.get(req.apiKeyRecord.id),
              backendModeStore: afoBackendModeStore,
              supplierTagStore,
              vms: modelVms,
              geminiEnvs: afoModelCfg.gemini_mock ? geminiMockStore.list() : null,
              apiEndpoints: modelApiEndpoints,
            })
          : null
      const modelPoolAccess = resolvePoolAccessForKey({
        key: req.apiKeyRecord || null,
        apiKeyKind: req.apiKeyKind || null,
        requestedPoolId: requestedPoolIdFromHeaders(req.headers),
        vms: Array.isArray(modelVms) ? modelVms : null,
        geminiOwnerMap: geminiOwnersProxy.ownerMap(),
        apiEndpoints: Array.isArray(modelApiEndpoints) ? modelApiEndpoints : null,
        ownerScope: buyerModelScope ? buyerModelScope.vmOwnerScope : modelOwnerScope,
      })
      if (!modelPoolAccess.ok) {
        const status = modelPoolAccess.status || 403
        const code = modelPoolAccess.code || 'pool_unavailable'
        const message = modelPoolAccess.message || '分组池不可用'
        if (p === '/v1beta/models' || singleModelGet?.version === 'v1beta') {
          return json(res, status, {
            error: {
              code: status,
              status: 'PERMISSION_DENIED',
              message,
              details: [{ '@type': 'type.googleapis.com/google.rpc.ErrorInfo', reason: code }],
            },
          })
        }
        return json(res, status, makeError({ type: ErrorType.PERMISSION, code, message, status }).body)
      }
      const groupType = keyScopeFromRequest(req).group_type
      const backend = buyerModelScope?.category === 'api' ? 'api' : resolveInferenceBackend(req)
      let apiScopeForModels = apiScheduleScope(req, groupType, apiKeyStore?.users)
      if (buyerModelScope) {
        apiScopeForModels = {
          ...apiScopeForModels,
          ownerScope: buyerModelScope.endpointOwnerScope,
          allowedEndpointIds: buyerModelScope.allowedEndpoints,
        }
      }
      if (!modelPoolAccess.legacy) {
        const poolEps = modelPoolAccess.allowedEndpointIds || []
        const existingEps = apiScopeForModels.allowedEndpointIds
        apiScopeForModels = {
          ...apiScopeForModels,
          allowedEndpointIds:
            Array.isArray(existingEps) && existingEps.length
              ? existingEps.filter((id) => poolEps.includes(id))
              : [...poolEps],
        }
      }
      const poolFilterCtx = { vms: modelVms, apiEndpoints: modelApiEndpoints }
      if (backend === 'api') {
        const filtered = filterModelsForPoolAccess(
          filterModelCatalogForKey(apiScheduler.catalog(apiScopeForModels), req),
          modelPoolAccess,
          poolFilterCtx,
        )
        if (singleModelGet) {
          const want = singleModelGet.model.replace(/^models\//i, '').toLowerCase()
          const hit = (filtered?.data || []).find((m) => String(m?.id || '').toLowerCase() === want)
          if (!hit) {
            return json(res, 404, {
              error: {
                type: 'not_found_error',
                code: 'model_not_found',
                message: `Model not found: ${singleModelGet.model}`,
              },
            })
          }
          return json(res, 200, singleModelGet.version === 'v1beta' ? googleModelEntry(hit) : hit)
        }
        return json(res, 200, p === '/v1beta/models' ? formatGoogleModelList(filtered?.data || []) : filtered)
      }
      const modelPolicy = req.apiKeyKind === 'managed' ? keyTierPolicyFromRecord(req.apiKeyRecord) : null
      let allowedGeminiEnvs = buyerModelScope
        ? buyerModelScope.allowedGeminiEnvs
        : modelPolicy?.permission_tier === 'resource'
          ? modelPolicy.allowed_gemini_envs
          : modelPolicy?.allowed_gemini_envs?.length
            ? modelPolicy.allowed_gemini_envs
            : null
      if (!modelPoolAccess.legacy) {
        const poolEnvs = modelPoolAccess.allowedGeminiEnvIds || []
        allowedGeminiEnvs = Array.isArray(allowedGeminiEnvs)
          ? allowedGeminiEnvs.filter((id) => poolEnvs.includes(id))
          : [...poolEnvs]
      }
      const modelGeminiScope = {
        ownerScope: buyerModelScope ? buyerModelScope.geminiOwnerScope : modelOwnerScope,
        allowedEnvIds: allowedGeminiEnvs,
      }
      const mockEnvMatchesScope = (env) => {
        if (!env?.id || env.auth_state !== 'authorized' || env.schedulable === false) return false
        if (Array.isArray(modelGeminiScope.allowedEnvIds) && !modelGeminiScope.allowedEnvIds.includes(env.id)) {
          return false
        }
        const os = modelGeminiScope.ownerScope
        const owner = geminiOwnersProxy?.getOwner?.(env.id) ?? env.owner_user_id ?? null
        if (!os || os.type === 'any') return true
        if (os.type === 'none') return false
        if (os.type === 'platform') return !owner
        if (os.type === 'user') return Boolean(owner && owner === os.userId)
        return false
      }
      if (p === '/v1beta/models' || singleModelGet?.version === 'v1beta' || groupType === 'gemini') {
        if (afoModelCfg.gemini_mock) {
          return handleGeminiPublic(req, res)
        }
        if (backend === 'all') {
          let gemModels = []
          let gemAccounts = null
          try {
            // Static model listing & pool-membership inventory must not disappear when accounts
            // are temporarily paused or unschedulable.
            const gemCat = await geminiScheduler.catalog({ ...modelGeminiScope, includeUnschedulable: true })
            gemModels = Array.isArray(gemCat?.models) ? gemCat.models : []
            gemAccounts = Array.isArray(gemCat?.accounts) ? gemCat.accounts : null
          } catch {}
          let gemApiScope = apiScheduleScope(req, 'gemini', apiKeyStore?.users)
          if (buyerModelScope) {
            gemApiScope = {
              ...gemApiScope,
              ownerScope: buyerModelScope.endpointOwnerScope,
              allowedEndpointIds: buyerModelScope.allowedEndpoints,
            }
          }
          if (!modelPoolAccess.legacy) {
            const poolEps = modelPoolAccess.allowedEndpointIds || []
            const existingEps = gemApiScope.allowedEndpointIds
            gemApiScope = {
              ...gemApiScope,
              allowedEndpointIds:
                Array.isArray(existingEps) && existingEps.length
                  ? existingEps.filter((id) => poolEps.includes(id))
                  : [...poolEps],
            }
          }
          const apiCat = apiScheduler.catalog(gemApiScope)
          const merged = []
          const seen = new Set()
          for (const m of [...gemModels, ...(apiCat?.data || [])]) {
            const id = String(m?.id || '').toLowerCase()
            if (!id || seen.has(id)) continue
            seen.add(id)
            merged.push(m)
          }
          const filtered = filterModelsForPoolAccess(
            filterModelCatalogForKey({ object: 'list', data: merged }, req),
            modelPoolAccess,
            { ...poolFilterCtx, geminiEnvs: gemAccounts },
          )
          if (singleModelGet) {
            const want = singleModelGet.model.replace(/^models\//i, '').toLowerCase()
            const hit = (filtered?.data || []).find((m) => String(m?.id || '').toLowerCase() === want)
            if (!hit) {
              return json(res, 404, {
                error: {
                  type: 'not_found_error',
                  code: 'model_not_found',
                  message: `Model not found: ${singleModelGet.model}`,
                },
              })
            }
            return json(res, 200, singleModelGet.version === 'v1beta' ? googleModelEntry(hit) : hit)
          }
          return json(res, 200, p === '/v1beta/models' ? formatGoogleModelList(filtered?.data || []) : filtered)
        }
        return handleGeminiPublic(req, res)
      }
      const result = await fetchWorkerModels({ groupType })
      let gemAccountsForAll = null
      if (groupType === 'all') {
        if (afoModelCfg.gemini_mock) {
          const mockEnvs = geminiMockStore.list().filter(mockEnvMatchesScope)
          const existing = Array.isArray(result?.data) ? result.data : []
          const seen = new Set(existing.map((m) => m?.id).filter(Boolean))
          const extra = []
          for (const env of mockEnvs) {
            for (const mid of Array.isArray(env.models) ? env.models : []) {
              if (mid && !seen.has(mid)) {
                seen.add(mid)
                extra.push({ id: mid, object: 'model', created: 0, owned_by: 'google-mock' })
              }
            }
          }
          if (extra.length) result.data = [...existing, ...extra]
        } else {
          try {
            const gemCatalog = await geminiScheduler.catalog({ ...modelGeminiScope, includeUnschedulable: true })
            gemAccountsForAll = Array.isArray(gemCatalog?.accounts) ? gemCatalog.accounts : null
            if (Array.isArray(gemCatalog?.models) && gemCatalog.models.length) {
              const existing = Array.isArray(result?.data) ? result.data : []
              const seen = new Set(existing.map((m) => m?.id).filter(Boolean))
              const extra = gemCatalog.models.filter((m) => m?.id && !seen.has(m.id))
              if (extra.length) result.data = [...existing, ...extra]
            }
          } catch {}
        }
      }
      if (backend === 'all') {
        const apiCat = apiScheduler.catalog(apiScopeForModels)
        if (Array.isArray(apiCat?.data) && apiCat.data.length) {
          const existing = Array.isArray(result?.data) ? result.data : []
          const seen = new Set(existing.map((m) => String(m?.id || '').toLowerCase()).filter(Boolean))
          const extra = apiCat.data.filter((m) => m?.id && !seen.has(String(m.id).toLowerCase()))
          if (extra.length) result.data = [...existing, ...extra]
        }
      }
      const filtered = filterModelsForPoolAccess(filterModelCatalogForKey(result, req), modelPoolAccess, {
        ...poolFilterCtx,
        geminiEnvs: gemAccountsForAll,
      })
      if (singleModelGet) {
        const want = singleModelGet.model.replace(/^models\//i, '').toLowerCase()
        const hit = (filtered?.data || []).find((m) => String(m?.id || '').toLowerCase() === want)
        if (!hit) {
          return json(res, 404, {
            error: {
              type: 'not_found_error',
              code: 'model_not_found',
              message: `Model not found: ${singleModelGet.model}`,
            },
          })
        }
        return json(res, 200, hit)
      }
      return json(res, 200, filtered)
    }
    if (req.method === 'POST' && p === '/admin/models/refresh') {
      if (!(await requireAuthAsync(req, res))) return
      const result = await fetchWorkerModels()
      return json(res, 200, result)
    }
    if (req.method === 'GET' && p === '/v1/usage') {
      return await handleUserUsage(req, res, {
        json,
        requireAuth,
        requireAuthAsync,
        apiKeyStore,
        stickyRouter,
        accountQuota,
        projectRoot: cfg.paths.project,
        getPoolScheduler: () => poolScheduler,
        getSchedulerRuntime: () => schedulerRuntime,
        get schedulerRuntime() {
          return schedulerRuntime
        },
      })
    }
    if (req.method === 'GET' && KEY_SELF_PATHS.has(p)) {
      return await handleKeySelf(req, res, url)
    }
    if (req.method === 'POST' && (p === '/v1/messages/count_tokens' || p === '/messages/count_tokens')) {
      // Off by default: the handler and its Go-worker hop were kept when 94b6f728
      // stubbed this entry, so the switch only decides whether to reach them.
      if (!countTokensEnabled(routingConfig)) return json(res, 404, { error: { message: 'not found: ' + p } })
      return await handleUserCountTokens(req, res, {
        json,
        readBody,
        requireAuth,
        requireAuthAsync,
        apiKeyStore,
        cfg,
        projectRoot: cfg.paths.project,
        stickyRouter,
        accountQuota,
        getPoolScheduler: () => poolScheduler,
        geminiScheduler,
        getRoutingConfig: () => routingConfig,
        resyncCragLicense: (input) => cragSubscription.resyncSlotBinding(input),
      })
    }

    if (isGeminiPublicPath(p)) {
      if (!(await requireAuthAsync(req, res))) return
      if (parseMasterPinnedGeminiEnvId(req)) {
        return handleGeminiPublic(req, res)
      }
      const gemGen = req.method === 'POST' ? parseGeminiGeneratePath(p) : null
      const afoGemCfg = afoBackendModeStore.getConfig()
      const afoGemBuyerScope = resolveAfoBuyerResourceScope({
        keyRecord: req.apiKeyRecord,
        keyMeta: req.apiKeyKind === 'managed' && req.apiKeyRecord?.id ? afoKeyMetaStore.get(req.apiKeyRecord.id) : null,
        backendModeStore: afoBackendModeStore,
        supplierTagStore,
        vms: listVms(cfg.paths.project),
        geminiEnvs: afoGemCfg.gemini_mock ? geminiMockStore.list() : null,
        apiEndpoints: apiEndpointStore?.listRaw?.() || [],
      })
      const backend = afoGemBuyerScope?.category === 'api' ? 'api' : resolveInferenceBackend(req)
      if (gemGen && backend === 'api') {
        return await handleProtocol(req, res, 'google.gemini', p, {
          routeModel: gemGen.model,
          routeStream: gemGen.stream,
        })
      }
      const gemApiScope = afoGemBuyerScope
        ? {
            ...apiScheduleScope(req, 'gemini', apiKeyStore?.users),
            ownerScope: afoGemBuyerScope.endpointOwnerScope,
            allowedEndpointIds: afoGemBuyerScope.allowedEndpoints,
          }
        : apiScheduleScope(req, 'gemini', apiKeyStore?.users)
      if (afoGemCfg.gemini_mock) {
        if (gemGen && backend === 'all') {
          const policy = req.apiKeyKind === 'managed' ? keyTierPolicyFromRecord(req.apiKeyRecord) : null
          const gemScope = afoGemBuyerScope
            ? {
                ownerScope: afoGemBuyerScope.geminiOwnerScope,
                allowedEnvIds: afoGemBuyerScope.allowedGeminiEnvs,
              }
            : {
                ownerScope: ownerScopeFromRequest(req, apiKeyStore?.users),
                allowedEnvIds:
                  policy?.permission_tier === 'resource'
                    ? policy.allowed_gemini_envs
                    : policy?.allowed_gemini_envs?.length
                      ? policy.allowed_gemini_envs
                      : null,
              }
          const allowedSet = Array.isArray(gemScope.allowedEnvIds) ? new Set(gemScope.allowedEnvIds) : null
          const hasOwnedMockGem = geminiMockStore.list().some((env) => {
            if (!env?.id || env.auth_state !== 'authorized' || env.schedulable === false) return false
            if (allowedSet && !allowedSet.has(env.id)) return false
            if (gemScope.ownerScope?.type === 'none') return false
            if (gemScope.ownerScope?.type === 'user') return env.owner_user_id === gemScope.ownerScope.userId
            if (gemScope.ownerScope?.type === 'platform') return !env.owner_user_id
            return true
          })
          if (!hasOwnedMockGem && apiScheduler.matchEndpoints(gemGen.model, Date.now(), gemApiScope)?.ok) {
            return await handleProtocol(req, res, 'google.gemini', p, {
              routeModel: gemGen.model,
              routeStream: gemGen.stream,
            })
          }
        }
        return handleGeminiPublic(req, res)
      }
      let preloadedGemCat = null
      if (gemGen && backend === 'all') {
        const policy = req.apiKeyKind === 'managed' ? keyTierPolicyFromRecord(req.apiKeyRecord) : null
        const gemScope = afoGemBuyerScope
          ? {
              ownerScope: afoGemBuyerScope.geminiOwnerScope,
              allowedEnvIds: afoGemBuyerScope.allowedGeminiEnvs,
            }
          : {
              ownerScope: ownerScopeFromRequest(req, apiKeyStore?.users),
              allowedEnvIds:
                policy?.permission_tier === 'resource'
                  ? policy.allowed_gemini_envs
                  : policy?.allowed_gemini_envs?.length
                    ? policy.allowed_gemini_envs
                    : null,
            }
        let hasOwnedGemEnv = false
        try {
          // Separate static inventory ownership check from runnable dispatch catalog so
          // temporarily paused Gemini accounts never silently reroute to apiScheduler.
          const staticCat = await geminiScheduler.catalog({ ...gemScope, includeUnschedulable: true })
          hasOwnedGemEnv = Array.isArray(staticCat?.accounts) && staticCat.accounts.length > 0
          if (hasOwnedGemEnv) {
            preloadedGemCat = await geminiScheduler.catalog(gemScope).catch(() => null)
          }
        } catch {
          hasOwnedGemEnv = false
        }
        if (!hasOwnedGemEnv && apiScheduler.matchEndpoints(gemGen.model, Date.now(), gemApiScope)?.ok) {
          return await handleProtocol(req, res, 'google.gemini', p, {
            routeModel: gemGen.model,
            routeStream: gemGen.stream,
          })
        }
      }
      return handleGeminiPublic(req, res, preloadedGemCat ? { catalogSnapshot: preloadedGemCat } : {})
    }
    // A shared path only belongs to Gemini when the key does. Dispatching on
    // the path alone would make the OpenAI handlers below unreachable, and
    // every other caller would get gemini_key_required. requireAuth has to run
    // first: it is what populates the key record this reads.
    if (isGeminiSharedPath(p)) {
      if (!(await requireAuthAsync(req, res))) return
      if (keyScopeFromRequest(req).group_type === 'gemini') return handleGeminiPublic(req, res)
    }
    if (req.method === 'POST' && isGeminiResponsesCompactPath(p)) {
      if (!(await requireAuthAsync(req, res))) return
      return handleGeminiPublic(req, res)
    }

    if (req.method === 'POST' && (p === '/v1/chat/completions' || p === '/chat/completions')) {
      return await handleProtocol(req, res, 'openai.chat', p)
    }
    if (req.method === 'POST' && (p === '/v1/completions' || p === '/completions')) {
      return await handleProtocol(req, res, 'openai.completions', p)
    }
    if (req.method === 'POST' && (p === '/v1/responses' || p === '/responses')) {
      return await handleProtocol(req, res, 'openai.responses', p)
    }
    if (req.method === 'GET' && (p === '/v1/responses' || p === '/responses')) {
      return json(res, 426, {
        error: {
          type: 'invalid_request_error',
          code: 'websocket_upgrade_required',
          message: 'WebSocket upgrade required',
        },
      })
    }
    if (req.method === 'POST' && (p === '/v1/messages' || p === '/messages')) {
      return await handleProtocol(req, res, 'anthropic.messages', p)
    }
    if (req.method === 'POST' && (p === '/v1/agent/sessions' || p === '/agent/sessions')) {
      return await handleAgentSessions(req, res, p)
    }
    if (req.method === 'POST' && (p === '/v1/alpha/search' || p === '/alpha/search')) {
      return await handleSearch(req, res, p)
    }
    if (req.method === 'POST' && (p === '/v1/images/generations' || p === '/images/generations')) {
      return await handleImages(req, res, p, 'generations')
    }
    if (req.method === 'POST' && (p === '/v1/images/edits' || p === '/images/edits')) {
      return await handleImages(req, res, p, 'edits')
    }

    json(res, 404, { error: { message: `not found: ${p}` } })
  } catch (e) {
    stats.errors++
    const status = e.status || 500
    if (!res.headersSent) {
      json(res, status, { error: { message: e.message || String(e), type: 'server_error' } })
    } else {
      try {
        res.end()
      } catch {}
    }
  }
})
server.on('upgrade', (req, socket, head) => {
  if (gracefulShutdown.isShuttingDown()) {
    socket.destroy()
    return
  }
  if (geminiTerminal.handleUpgrade(req, socket, head)) return
  if (responsesWs.handleUpgrade(req, socket, head)) return
  if (clusterRoutes.handleUpgrade(req, socket, head)) return
  if (slotDesktop.handleUpgrade(req, socket, head)) return
  if (!slotShell.handleUpgrade(req, socket, head)) socket.destroy()
})
gracefulShutdown.setServer(server)

server.on('clientError', (err, socket) => handleHttpClientError(err, socket))

const publicEndpoint = (suffix) => (cfg.base_url ? `${cfg.base_url}${suffix}` : null)

const pub = {
  base_url: cfg.base_url,
  api_key_set: !!cfg.api_key,
  rewrite_default: false,
  vm_id: cfg.vm.id,
  version: '2.1',
  features: [...FEATURES, 'count_tokens'],
  capabilities: GATEWAY_CAPABILITIES,
  limitations: LIMITATIONS,
  endpoints: {
    health: publicEndpoint('/health'),
    chat: publicEndpoint('/v1/chat/completions'),
    responses: publicEndpoint('/v1/responses'),
    messages: publicEndpoint('/v1/messages'),
    count_tokens: publicEndpoint('/v1/messages/count_tokens'),
    usage: publicEndpoint('/v1/usage'),
    me_quota: publicEndpoint('/v1/me/quota'),
    me_usage: publicEndpoint('/v1/me/usage'),
    intercept_rules: publicEndpoint('/admin/intercept/rules'),
  },
}
// Never persist the raw API key. Public snapshot only.
runAtActivation('gateway-public-config', () => {
  const pubFile = resolveProjectConfigFile('gateway-v2.public.json', cfg.paths.project)
  fs.mkdirSync(path.dirname(pubFile), { recursive: true })
  atomicWriteJson(pubFile, pub)
})

process.on('uncaughtException', (e) => console.error('[uncaught]', e))
process.on('unhandledRejection', (e) => console.error('[unhandled]', e))

// Graceful shutdown on termination signals (Issue #376).
process.on('SIGTERM', () => gracefulShutdown.shutdown('SIGTERM'))
process.on('SIGINT', () => gracefulShutdown.shutdown('SIGINT'))
process.on('SIGUSR2', () => void activateStandby('SIGUSR2'))
process.on('SIGUSR1', () => void handoverLeadership())
// Blue/green step 6 (SIGHUP to the new leader): the old controller has exited. Now refresh the
// shared binaries this image ships (the standby skipped that), then run what the overlap held back.
// Kernels pick up a new wrap only when idle, so this leader's own streams are not cut.
let exclusivePass = null
function runExclusivePass() {
  if (handoverRole() !== 'leader' || exclusivePass) return exclusivePass
  exclusivePass = (async () => {
    const keys = deferredKeys()
    foreignLoadReader?.stop()
    foreignLoadReader = null
    schedulerRuntime?.setExternalLoadProvider?.(null)
    // Async: copying a new image's binaries can take a while and must not hold the event loop.
    const synced = await runCapture('/usr/local/bin/vm2api-entrypoint', ['sync'], { timeoutMs: 120_000 })
    const wrapChanged = /WRAP_CHANGED=1/.test(synced.stdout || '')
    if (synced.status !== 0) console.error(`[handover] shared sync failed: ${(synced.stderr || '').trim().slice(-300)}`)
    const codexRecycled = await recycleStaleCodexKernels({ projectRoot: cfg.paths.project }).catch((e) => ({
      recycled: [],
      deferred: [],
      failed: [],
      error: e?.message || String(e),
    }))
    refreshGuestBin()
    const done = await markExclusive()
    // Gates whose recreate was deferred were just ensured by markExclusive; re-check only the others.
    const gatesDone = new Set(done.filter((k) => k.startsWith('gate:')).map((k) => k.slice(5)))
    if (process.env.KIN_CRS_MOCK !== '1') await clusterManager.refreshGates({ skip: gatesDone }).catch(() => {})
    if (wrapChanged && process.env.KIN_AUTO_SYNC_WRAP === '1') {
      const summary = await syncInstalledKernels({
        project: cfg.paths.project,
        routingConfig,
        body: { restart: true },
        // Settles when the kernel actually reloaded, so the summary does not report a pending reload as done.
        restartKernel: async (exec) => {
          const r = requestKernelReloadWhenIdle(exec)
          return r?.done ? await r.done : r
        },
        refreshCluster: (project, vms, opts) =>
          refreshClusterSlotPayloads(project, vms, { ...opts, refreshFn: refreshClusterSlotWhenIdle }),
      }).catch((e) => ({ ok: false, error: e?.message || String(e) }))
      const failed = (summary?.items || []).filter((item) => !item.ok)
      console.log(
        JSON.stringify({
          event: 'handover-wrap-sync',
          ok: summary?.ok !== false,
          error: summary?.error || null,
          failed: failed
            .slice(0, 20)
            .map((item) => ({ id: item.id, code: item.code || null, error: item.error || null })),
        }),
      )
    }
    console.log(
      JSON.stringify({
        event: 'handover-exclusive',
        synced: synced.status === 0,
        wrapChanged,
        codexRecycled,
        deferred: keys,
        done,
      }),
    )
  })()
  return exclusivePass
}
process.on('SIGHUP', () => void runExclusivePass())
// A cluster slot takes a new payload by recreating its container, which would cut this leader's
// streams on it. Build the image first, then recreate once the slot has no request here; a slot
// that stays busy is left on its current payload for the next kernel sync.
async function refreshClusterSlotWhenIdle(vm, projectRoot, opts = {}, { timeoutMs = 10 * 60_000, pollMs = 1000 } = {}) {
  const check = await inspectClusterPayloadChanges(projectRoot, [vm], { routing: opts.routing }).catch(() => null)
  const item = check?.items?.[0]
  if (item && item.ok && item.kernel_changed === false) return refreshNodeSlotPayload(vm, projectRoot, opts)
  if (!item?.native && vm.status === 'running') {
    const built = await refreshNodeSlotPayload(vm, projectRoot, { ...opts, recreate: false })
    if (!built?.ok) return built
  }
  const deadline = Date.now() + timeoutMs
  for (;;) {
    let busy = 0
    if (schedulerRuntime && typeof schedulerRuntime.fetchAuthoritativeLiveSnapshot === 'function') {
      const auth = await schedulerRuntime.fetchAuthoritativeLiveSnapshot().catch(() => ({ ok: false, snapshot: null }))
      busy = auth?.ok
        ? Number(poolScheduler?.totalVmInflight?.(vm.id, auth.snapshot) ?? poolScheduler?.vmInflight?.get(vm.id) ?? 0)
        : 1
    } else {
      const liveSnap = await Promise.resolve(
        schedulerRuntime?.fetchLiveSnapshot?.({ force: true, allowStale: false }),
      ).catch(() => null)
      busy =
        schedulerRuntime && !liveSnap
          ? 1
          : Number(poolScheduler?.totalVmInflight?.(vm.id, liveSnap) ?? poolScheduler?.vmInflight?.get(vm.id) ?? 0)
    }
    if (busy <= 0) break
    if (Date.now() >= deadline) {
      return {
        id: vm.id,
        node_id: item?.node_id || null,
        ok: false,
        code: 'slot_busy',
        error: 'slot stayed busy; payload left for the next kernel sync',
      }
    }
    await new Promise((resolve) => setTimeout(resolve, pollMs))
  }
  return refreshNodeSlotPayload(vm, projectRoot, opts)
}
function runCapture(cmd, args, { timeoutMs }) {
  return new Promise((resolve) => {
    let child
    try {
      child = spawn(cmd, args, { stdio: ['ignore', 'pipe', 'pipe'] })
    } catch (e) {
      return resolve({ status: null, stdout: '', stderr: e?.message || String(e) })
    }
    let stdout = ''
    let stderr = ''
    child.stdout.on('data', (d) => (stdout += d))
    child.stderr.on('data', (d) => (stderr += d))
    const timer = setTimeout(() => child.kill('SIGKILL'), timeoutMs)
    child.on('error', (e) => {
      clearTimeout(timer)
      resolve({ status: null, stdout, stderr: stderr + (e?.message || '') })
    })
    child.on('close', (code) => {
      clearTimeout(timer)
      resolve({ status: code, stdout, stderr })
    })
  })
}

if (process.env.KIN_CRS_MOCK !== '1') {
  runAtActivation('restart-policies', () =>
    syncLocalSlotRestartPolicies(listVms(cfg.paths.project), { routing: routingConfig }),
  )
}
if (embeddedControlPlanePolicy.skipApiKernelBoot) {
  console.log('[api-kernel] skipped boot: Rust dataplane owns api platform in embedded mode')
} else {
  await bootApiKernel(cfg)
}
if (GATEWAY_EMBEDDED || process.env.KIN_CRS_MOCK !== '1' || fs.existsSync(schedulerRuntime.client.paths.binPath)) {
  try {
    await schedulerRuntime.start({ waitMs: 5_000, startLoops: true })
  } catch (e) {
    console.error('[scheduler-runtime] startup failed (Fail-Closed 503 until recovered):', e?.message || e)
  }
}
applyHttpServerTimeouts(server)

server.listen(cfg.port, cfg.host, () => {
  runAtActivation('background', () => {
    if (getDbEngine() === 'postgres' && process.env.VM2API_DASHBOARD_AGGREGATOR_DISABLED !== '1') {
      startDashboardAggregator(getPgPool())
      onLeaderStop(() => stopDashboardAggregator())
    }
    try {
      Promise.resolve(requestLog.cleanup()).catch(() => {})
    } catch {}
    requestLog.startCleanupScheduler()
    onLeaderStop(() => requestLog.stopCleanupScheduler())
    poolScheduler?.startMaintenance?.()
    onLeaderStop(() => poolScheduler?.stopMaintenance?.())
    {
      stopRiskGcTimer()
      riskGcTimer = setInterval(() => {
        void runRiskBoundedGc()
      }, RISK_GC_INTERVAL_MS)
      riskGcTimer.unref?.()
      onLeaderStop(stopRiskGcTimer)
    }
    if (process.env.KIN_CRS_MOCK !== '1') {
      void cragSubscription.recover().catch(() => {
        console.warn('[crag-subscription] startup recovery failed; use the administrator panel to retry')
      })
      void geminiCragSubscription.recover().catch(() => {
        console.warn('[crag-gemini-subscription] startup recovery failed; will retry in background')
      })
      let maintainingGeminiSub = false
      const maintainGeminiSub = () => {
        if (maintainingGeminiSub) return
        maintainingGeminiSub = true
        void (async () => {
          if (geminiCragSubscription.hasSyncPending?.() || geminiCragSubscription.hasDeferredReleases?.()) {
            await geminiCragSubscription.recover().catch(() => {
              console.warn('[crag-gemini-subscription] background sync-pending recovery deferred')
            })
          }
          await geminiCragSubscription.refreshExpiredEntitlement?.().catch(() => {
            console.warn('[crag-gemini-subscription] expired quota refresh deferred')
          })
        })().finally(() => {
          maintainingGeminiSub = false
        })
      }
      const geminiSubTimer = setInterval(maintainGeminiSub, 60_000).unref()
      onLeaderStop(() => clearInterval(geminiSubTimer))
      maintainGeminiSub()
      const refresh = () =>
        void cragSubscription.refreshExpiredEntitlement().catch(() => {
          console.warn('[crag-subscription] expired quota refresh deferred')
        })
      const timer = setInterval(refresh, 60_000).unref()
      onLeaderStop(() => clearInterval(timer))
      refresh()
    }
    if (cragShopActivationEnabled) {
      const poll = () =>
        void handleCragShop.pollActivation().catch(() => {
          console.warn('[crag-shop] activation polling deferred')
        })
      const timer = setInterval(poll, 2_000).unref()
      onLeaderStop(() => clearInterval(timer))
      poll()
    }
    // An unpaid checkout link outliving its payment window is part of the order
    // lifecycle, so this runs whether or not activation polling is enabled. One order
    // per tick, so a backlog drains without bursting requests at the supplier.
    {
      const expireOrders = () => {
        void handleCragShop.pollOrderExpiry().catch(() => {
          console.warn('[crag-shop] order expiry deferred')
        })
        void handleGeminiCragShop.pollOrderExpiry().catch(() => {
          console.warn('[crag-gemini-shop] order expiry deferred')
        })
      }
      const timer = setInterval(expireOrders, 60_000).unref()
      onLeaderStop(() => clearInterval(timer))
      expireOrders()
    }
    if (process.env.KIN_CRS_MOCK !== '1' && typeof handleCragShop.warmPlans === 'function') {
      const warmCatalog = () => {
        void handleCragShop.warmPlans().catch(() => {
          console.warn('[crag-shop] catalog cache warm deferred')
        })
        void handleGeminiCragShop.warmPlans().catch(() => {
          console.warn('[crag-gemini-shop] catalog cache warm deferred')
        })
      }
      const timer = setInterval(warmCatalog, 5 * 60_000).unref()
      onLeaderStop(() => clearInterval(timer))
      warmCatalog()
    }
    // A rebind that left a slot's container on its old egress network holds the slot out of the pool
    // until the container follows the bound proxy again; nothing else re-checks that hold.
    if (process.env.KIN_CRS_MOCK !== '1') {
      const reconcileEgressStaleHolds = async () => {
        try {
          const lifted = await reconcileRebindEgressStaleHolds(cfg.paths.project, {
            isActive: () => !leaderJobsStopped,
          })
          if (lifted.length) {
            console.warn(
              `[egress-guard] ${lifted.join(', ')} back on the bound egress network; stale-egress hold lifted`,
            )
          }
        } catch {
          console.warn('[egress-guard] stale-egress hold reconcile deferred')
        }
      }
      const timer = setInterval(reconcileEgressStaleHolds, 30_000).unref()
      onLeaderStop(() => clearInterval(timer))
      reconcileEgressStaleHolds()
    }
    // Installation intent is durable; reconnecting nodes must not depend on a lost HTTP callback.
    if (process.env.KIN_CRS_MOCK !== '1') {
      let resuming = false
      const resume = async () => {
        if (resuming) return
        resuming = true
        try {
          const report = await resumePendingKernelInstalls({
            projectRoot: cfg.paths.project,
            routing: routingConfig,
            watchdog: kernelWatchdog,
            poolScheduler,
            releaseStoppedBinding: cragSubscription.releaseStoppedBinding.bind(cragSubscription),
          })
          for (const item of report.items) {
            if (!item.ok) console.warn(`[kernel-install] ${item.id} recovery failed (${item.code})`)
          }
        } catch (error) {
          console.warn(`[kernel-install] recovery pass failed (${error?.code || 'unknown'})`)
        } finally {
          resuming = false
        }
      }
      void resume()
      const timer = setInterval(resume, 15_000)
      timer.unref()
      onLeaderStop(() => clearInterval(timer))
    }
    // Keep authorized CRAGGemini native kernels & resident agy slots warm across restarts.
    if (process.env.KIN_CRS_MOCK !== '1') {
      let warmingGemini = false
      let geminiLeaderStopped = false
      let startupWarmRetryTimer = null
      const syncGeminiEnvsToScheduler = async (view, reason, { forceConfigSync = false } = {}) => {
        if (!Array.isArray(view?.environments)) return 0
        const enriched = mergeGeminiSlotPrefsIntoEnvs(view.environments, geminiSlotPrefs)
        slotRegistry.backfillSlots({ geminiEnvs: enriched })
        syncGeminiSlotPrefsFromRegistry(enriched, slotRegistry, geminiSlotPrefs)
        lifecycleTracker.backfillExistingSlots({ geminiEnvs: enriched })
        schedulerRuntime?.invalidateGeminiEnvsCache?.()
        if (forceConfigSync) {
          await schedulerRuntime?.syncConfigNow?.(reason).catch(() => {})
          await schedulerRuntime?.pushTelemetryNow?.().catch(() => {})
        }
        return enriched.length
      }
      const warmGemini = async () => {
        if (warmingGemini || geminiLeaderStopped) return
        warmingGemini = true
        try {
          await warmGeminiEnvironments({
            callHost: callGeminiHost,
            proxyPool: () => proxyPool,
            geminiOwnersRepo: geminiOwnersProxy,
          })
          // Keep geminiScheduler.lastEnvironments and Rust ConfigSnapshot reconciled
          // across vm2api-gemini restarts and standby activations.
          const prevCount = Array.isArray(geminiScheduler?.listEnvironments?.())
            ? geminiScheduler.listEnvironments().length
            : 0
          const view =
            typeof geminiScheduler?.warmEnvironments === 'function'
              ? await geminiScheduler.warmEnvironments()
              : await callGeminiHost('list', {})
          const count = await syncGeminiEnvsToScheduler(view, 'gemini_periodic_warm_recovered', {
            forceConfigSync: prevCount === 0 && Array.isArray(view?.environments) && view.environments.length > 0,
          })
          if (count > 0 && startupWarmRetryTimer) {
            clearTimeout(startupWarmRetryTimer)
            startupWarmRetryTimer = null
          }
        } catch {
          // Host daemon may be absent on non-Gemini installs; stay silent.
        } finally {
          warmingGemini = false
        }
      }
      void warmGemini()
      const startupRetryDelaysMs = [5_000, 10_000, 20_000]
      let startupRetryIdx = 0
      const runStartupGeminiWarm = async () => {
        if (geminiLeaderStopped) return
        try {
          const view =
            typeof geminiScheduler?.warmEnvironments === 'function'
              ? await geminiScheduler.warmEnvironments()
              : await callGeminiHost('list', {})
          const count = await syncGeminiEnvsToScheduler(view, 'gemini_startup_warm', { forceConfigSync: true })
          if (count > 0) return
        } catch {
          // Host daemon may still be booting; schedule quick bounded retries below.
        }
        if (geminiLeaderStopped || startupRetryIdx >= startupRetryDelaysMs.length) return
        const delayMs = startupRetryDelaysMs[startupRetryIdx]
        startupRetryIdx += 1
        startupWarmRetryTimer = setTimeout(() => {
          startupWarmRetryTimer = null
          void runStartupGeminiWarm()
        }, delayMs)
        startupWarmRetryTimer.unref?.()
      }
      void runStartupGeminiWarm()
      const timer = setInterval(warmGemini, 30_000)
      timer.unref()
      onLeaderStop(() => {
        geminiLeaderStopped = true
        clearInterval(timer)
        if (startupWarmRetryTimer) {
          clearTimeout(startupWarmRetryTimer)
          startupWarmRetryTimer = null
        }
      })

      // Periodic Gemini account status, auth, eligibility, and quota replenishment checker.
      let checkingGeminiAccounts = false
      const checkGemini = async () => {
        if (checkingGeminiAccounts) return
        checkingGeminiAccounts = true
        try {
          await checkGeminiAccounts({
            callHost: callGeminiHost,
            proxyPool: () => proxyPool,
            slotPrefs: geminiSlotPrefs,
            geminiScheduler,
            geminiOwnersRepo: geminiOwnersProxy,
            slotRegistry,
            lifecycleTracker,
            deadSlotReaper,
            getRoutingConfig: () => routingConfig,
            getSchedulerRuntime: () => schedulerRuntime,
          })
        } catch {
          // Host daemon may be absent on non-Gemini installs; stay silent.
        } finally {
          checkingGeminiAccounts = false
        }
      }
      // Run every 30s so proactive 60s token-refresh checks reliably fire before agy's ~10s internal refresh.
      const checkTimer = setInterval(checkGemini, 30_000)
      checkTimer.unref()
      onLeaderStop(() => clearInterval(checkTimer))

      // Periodic Gemini `/usage` (`agy -p /usage --output-format json`) quota monitor.
      try {
        geminiUsageProbeMonitor?.start?.({ immediate: false })
      } catch (e) {
        console.warn('[gemini-usage-probe] start failed', e?.message || e)
      }
      onLeaderStop(() => {
        try {
          geminiUsageProbeMonitor?.stop?.()
        } catch {}
      })
    }
    try {
      vmTestSchedule.start()
    } catch (e) {
      console.warn('[vm-test-schedule] start failed', e?.message || e)
    }
    try {
      healthMonitor?.start?.({ immediate: true })
    } catch (e) {
      console.warn('[health-probe] start failed', e?.message || e)
    }
    try {
      credentialRefreshMonitor?.start?.({ immediate: true })
    } catch (e) {
      console.warn('[credential-refresh] start failed', e?.message || e)
    }
    try {
      // Size slots before the watchdog compares kernel slot counts: otherwise a slot
      // still recorded at its old small limits is reloaded down, then up again.
      slotCapacityReconciler
        .tick()
        .catch(() => {})
        .finally(() => {
          slotCapacityReconciler.start()
          kernelWatchdog?.start?.({ immediate: true })
        })
    } catch (e) {
      console.warn('[kernel-watchdog] start failed', e?.message || e)
    }
    // Proxy slots do not auto-start with Docker: boot restores egress before starting recorded-running slots.
    if (process.env.KIN_CRS_MOCK !== '1' && normalizeKernelWatchdogConfig(routingConfig.kernel_watchdog).enabled) {
      reviveDownSlots({ vms: listVms(cfg.paths.project), powerOn: bootSlot, watchdog: kernelWatchdog }).catch((e) =>
        console.warn('[slot-revive] boot pass failed', e?.message || e),
      )
    }
    // Non-blocking startup reconcile for ABI 2 shared host Codex daemon when Codex slots exist.
    if (process.env.KIN_CRS_MOCK !== '1' && getCodexKernelMode() === 'shared') {
      const HARD_DOWN_CODEX = new Set(['stopped', 'dead', 'error', 'disabled'])
      const codexVms = listVms(cfg.paths.project).filter(
        (v) => isCodexVm(v) && !HARD_DOWN_CODEX.has(String(v.status || '').toLowerCase()),
      )
      if (codexVms.length > 0) {
        reconcileSharedCodexAccountsVerified(codexVms, {
          projectRoot: cfg.paths.project,
          routing: routingConfig,
        })
          .then((res) => {
            if (res?.ok && res.verified) {
              console.log(
                `[codex-shared] startup reconcile ok: accounts=${res.accounts}/${codexVms.length} state=${res.registryState || 'ready'} (verified)`,
              )
              const skippedBusy = (res.skipped || []).map((row) => `${row.ref}(${row.reason})`)
              if (skippedBusy.length > 0) {
                // Busy draining slots stayed unregistered (or kept their previous
                // registration); on-demand upsert re-registers them once drained.
                console.warn(
                  `[codex-shared] startup reconcile left busy slots unregistered: ${skippedBusy.join(',')} — on-demand upsert re-registers them once they drain`,
                )
              }
            } else if (res?.ok) {
              // The registry dropped refs the ack claimed: without this warning
              // the boot log overstates the pool and every dropped slot 404s
              // with account_unknown until an operator re-reconciles.
              console.warn(
                `[codex-shared] startup reconcile incomplete after ${res.attempt} attempt(s): kernel kept ${res.accounts}/${codexVms.length} accounts; missing: ${(res.missing || []).join(',')} — these slots fail with account_unknown until re-reconciled`,
              )
            } else if (res && res.reason !== 'binary_missing' && res.reason !== 'abi2_unsupported') {
              console.warn('[codex-shared] startup reconcile skipped:', res.reason || res.code || 'unknown')
            }
          })
          .catch((e) => console.warn('[codex-shared] startup reconcile failed:', e?.message || e))
      }
    }
    try {
      cliNodeGuard?.start?.({ immediate: true })
    } catch (e) {
      console.warn('[cli-node-guard] start failed', e?.message || e)
    }
    try {
      cragZombieGuard?.start?.()
    } catch (e) {
      console.warn('[crag-zombie-guard] start failed', e?.message || e)
    }
    try {
      deadSlotReaper?.start?.({ immediate: false })
    } catch (e) {
      console.warn('[dead-slot-reaper] start failed', e?.message || e)
    }
    try {
      usageProbeMonitor?.start?.({ immediate: true })
    } catch (e) {
      console.warn('[usage-probe] start failed', e?.message || e)
    }
    try {
      quotaCooldownRevalidationMonitor?.start?.({ immediate: true })
    } catch (e) {
      console.warn('[quota-cooldown-revalidation] start failed', e?.message || e)
    }
    try {
      warmupMonitor?.start?.()
    } catch (e) {
      console.warn('[warmup] start failed', e?.message || e)
    }
    // The KIN_CRS_MOCK harness promises no outbound network; catalogs stay on builtin data there.
    if (process.env.KIN_CRS_MOCK !== '1') {
      try {
        catalogMonitor?.start?.()
      } catch (e) {
        console.warn('[catalog-sync] start failed', e?.message || e)
      }
    }
    try {
      notifyMonitor?.start?.({ immediate: true })
    } catch (e) {
      console.warn('[notify] start failed', e?.message || e)
    }
  })
  const addr = server.address()
  const boundPort = typeof addr === 'object' && addr ? addr.port : cfg.port
  try {
    const catalog = fetchWorkerModels()
    console.log(
      JSON.stringify({
        event: 'go-worker-model-catalog',
        source: catalog.source,
        total: Array.isArray(catalog.data) ? catalog.data.length : 0,
        vm_id: catalog.vm_id || null,
      }),
    )
  } catch (error) {
    console.warn('[worker-models] fetch failed', error.message)
  }
  console.log(
    JSON.stringify({
      event: 'vm2api-started',
      port: boundPort,
      base_url: cfg.base_url,
      db_engine: getDbEngine(),
      cache_mode: snapshotCacheMetrics()?.mode || 'l1',
      active_vm: getActiveVmId(cfg.paths.project),
      features: pub.features,
      capabilities: GATEWAY_CAPABILITIES,
      rewrite: cfg.rewrite.enabled,
      standby: STANDBY,
    }),
  )
  if (syncWrapAtStartup)
    runAtActivation('wrap-sync', () => {
      // Stay in the owning process: an HTTP request could hit a different controller after a failed start.
      void Promise.resolve()
        .then(() => syncInstalledKernels({ project: cfg.paths.project, routingConfig, body: { restart: true } }))
        .then((report) => {
          const summary = `${report.ok_count}/${report.total}, failed=${report.failed_count}`
          if (report.ok) console.log(`vm2api: wrap-cli slot sync complete (${summary})`)
          else console.error(`vm2api: wrap-cli slot sync failed (${summary})`)
        })
        .catch((error) => console.error(`vm2api: wrap-cli slot sync failed: ${error?.message || error}`))
    })
})
