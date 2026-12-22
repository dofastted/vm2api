/**
 * /admin and /api/panel routes. Login / logout / me and { ok, data }
 * envelopes are unchanged; slot start/reload go through startSlotReady.
 */
import { setSlotDesktopEnabled, slotDesktopStatus } from '../vm/slot-desktop.mjs'
import { formatNodeKey, validateCredentialHealthRoutingPatch } from '../scheduler/scheduler-runtime.mjs'
import { validateGeminiRoutingPatch } from '../gemini/routing-config.mjs'
import {
  previewAnthropicBrandSanitizer,
  validateAnthropicRoutingPatch,
} from '../protocol/anthropic-brand-sanitizer.mjs'
import fs from 'node:fs'
import path from 'node:path'
import { randomUUID } from 'node:crypto'
import {
  verifyPanelLogin,
  createPanelSessionAsync,
  extractPanelToken,
  panelSessionCookie,
  panelCookieSecure,
  clearPanelSessionCookie,
  revokePanelSessionAsync,
  revokeUserSessionsAsync,
  getPanelAdmin,
} from '../core/security.mjs'
import {
  TwoFactorError,
  beginTwoFactorSetup,
  confirmTwoFactorSetup,
  consumeTwoFactorChallenge,
  disableTwoFactor,
  disableTwoFactorAsync,
  isTwoFactorEnabled,
  issueTwoFactorChallenge,
  regenerateRecoveryCodes,
  twoFactorEnabledFor,
  twoFactorEnabledForAsync,
  twoFactorStatus,
  verifyTwoFactorCode,
} from '../core/panel-2fa.mjs'
import {
  loadDistillRulesFromSettings,
  saveDistillRulesToSettings,
  validateDistillPatch,
} from '../core/distill-detect.mjs'
import {
  applyRefusalGuardPatch,
  SESSION_BLOCK_COPY_PRESETS,
  SESSION_BLOCK_COPY_SCENARIOS,
} from '../core/refusal-guard.mjs'
import { readRuntimeRefusalPolicyAsync } from '../protocol/unified-pre-dispatch.mjs'
import {
  applyJevPatch,
  buildScopeInventory,
  listPolicyModels as listDecisionModels,
  probePolicyBaseline,
  probePolicyQuota,
  publicJevConfig,
  publicJevKeys,
  readJevConfig,
  resumePausedJevKeys,
} from '../protocol/jev-intercept.mjs'
import { invalidateRiskBanCache } from '../protocol/intercept-gate.mjs'
import { JevUsageRepo } from '../db/repos/jev-usage-repo.mjs'
import { RefusalGuardsRepo } from '../db/repos/refusal-guards-repo.mjs'
import { RefusalDeviceBlocksRepo } from '../db/repos/refusal-device-blocks-repo.mjs'
import { RefusalSessionBlocksRepo } from '../db/repos/refusal-session-blocks-repo.mjs'
import { SettingsRepo } from '../db/repos/settings-repo.mjs'
import {
  parseCodexImportPayload,
  upsertCodexAccount,
  readCodexAccounts,
  persistCodexCredentialState,
  markCodexGrantDead,
  enrichCodexAccountIdentity,
  migrateCodexSlotToHost,
} from '../vm/codex-slot.mjs'
import { generateAuthUrl, exchangeAuthCode, normalizeOauthFlavor } from '../oauth/oauth-auth-url.mjs'
import { sessionKeyToOAuth, panelImportErrorPayload } from '../oauth/cookie-auth.mjs'
import { enrichOauthIdentity } from '../oauth/oauth-identity.mjs'
import { generateCodexAuthUrl, exchangeCodexAuthCode } from '../oauth/codex-oauth.mjs'
import {
  completeClaudeSetupToken,
  readSetupTokenSession,
  looksLikeOfficialSetupToken,
  SETUP_TOKEN_FLAVOR,
} from '../oauth/claude-setup-token.mjs'
import { AUTH_LOGIN_FLAVOR } from '../oauth/claude-auth-login.mjs'
import {
  canOfficialCc,
  isApiKeyMode,
  isAnySetupTokenMode,
  isOfficialSetupTokenGrant,
  isOfficialSetupTokenMode,
  isSetupTokenMode,
  looksLikeConsoleApiKey,
  credentialModeOfVm,
  liveOauthToSetupToken,
} from '../oauth/credential-mode.mjs'
import {
  persistSlotAuthScheme,
  readWorkerCredentialFile,
  syncSlotClaudeProfileJson,
  wipeSlotSessionAndTelemetryState,
  writeWorkerCredentialFile,
} from '../oauth/oauth-credentials.mjs'
import { ensureVmSlotMachineProfile, toPublicSlotMachineProfile } from '../identity/slot-machine-profile.mjs'
import { resetSlotSessionState } from '../protocol/issued-tool-replay.mjs'
import { notifyRustKernelSlotReset, triggerRustKernelSlotReset } from '../transport/rust-kernel-client.mjs'
import {
  isSub2apiAccountExport,
  sub2apiAccountToOauth,
  oauthToSub2apiExport,
  parseCredentialEdit,
} from '../oauth/sub2api-account.mjs'
import { officialCcHome, readOfficialCcStatus, scheduleOfficialCcBootstrap } from '../oauth/official-cc-bootstrap.mjs'
import { invalidateLiveCredentialCache } from './panel-live-credentials.mjs'
import {
  ensureCodexKernel,
  getCodexKernelMode,
  getSharedCodexKernelInfo,
  removeSharedCodexAccount,
  resolveSharedCodexKernelTarget,
  stopCodexKernel,
  upsertSharedCodexAccount,
} from '../transport/codex-kernel-supervisor.mjs'
import { listOfficialModels, seedModelCatalog } from '../protocol/models.mjs'
import { jevUsageDroppedEvents, jevUsageStorageErrors } from '../protocol/jev-usage.mjs'
import {
  getModelPolicy,
  saveModelPolicy,
  resetModelPolicy,
  listPolicyModels,
  normalizePolicy,
} from '../protocol/model-policy.mjs'
import {
  getGptModelPolicy,
  listGptPolicyModels,
  listImageToolModels,
  saveGptModelPolicy,
  resetGptModelPolicy,
} from '../protocol/gpt-model-policy.mjs'
import {
  getGeminiModelPolicy,
  listGeminiPolicyModels,
  saveGeminiModelPolicy,
  resetGeminiModelPolicy,
} from '../protocol/gemini-model-policy.mjs'
import { refreshCodexAccessToken } from '../protocol/codex-models.mjs'
import {
  defaultSeedPolicy,
  isTelemetryEnabled,
  seedTelemetryContract,
  standardSeedPolicy,
} from '../protocol/seed-policy.mjs'

import {
  resolveSelfLoopbackBaseUrl,
  resolveTestModels,
  runVmCountTokensLoopback,
  runVmTestChat,
  syncCodexCatalog,
} from './vm-test-chat.mjs'
import { VmTestScheduleError } from './vm-test-schedule.mjs'
import { readCatalogSync, syncClaudeCatalog, syncGptCatalog, syncGeminiCatalog } from './catalog-monitor.mjs'
import { setPriceOverride, listPriceOverrides, syncModelsDev } from './price-catalog.mjs'
import { buildPricing } from './pricing-view.mjs'
import { publicKeyView } from './api-keys.mjs'
import {
  assertKeyResourceOwnership,
  assertVmScope,
  keyTierPolicyFromRecord,
  normalizeGroupType,
  normalizeKeyPoolBindingInput,
  normalizeKeyScope,
  normalizeMultiTierKeyConfig,
} from './key-scope.mjs'
import {
  assertVmPoolExists,
  assertVmPoolExistsAsync,
  createVmPool,
  createVmPoolAsync,
  deleteVmPool,
  deleteVmPoolAsync,
  updateVmPool,
  updateVmPoolAsync,
  vmPoolHttpStatus,
  vmPoolsFor,
} from './vm-pools.mjs'
import { SchedulerPoolsRepo } from '../db/repos/scheduler-pools-repo.mjs'
import {
  createSchedulerPoolsHandler,
  enrichApiKeyViewsWithPools,
  syncVmPoolToSchedulerPool,
  syncVmPoolToSchedulerPoolPgTx,
} from './scheduler-pools-routes.mjs'
import { publicEndpointView, fetchUpstreamModels, API_ENDPOINT_PRESETS } from './api-endpoints.mjs'
import { runAnthropicConsole, resolveConsoleProxyUrl, savedEndpointKey } from './anthropic-console.mjs'
import { publicUserView } from './panel-users.mjs'
import { authorizePanelRoute, mePayload, panelIdentity } from './panel-acl.mjs'
import { INTEGRATION_DELEGATED, INTEGRATION_TOKEN_ID, handleIntegrationAdminRoute } from './integration-routes.mjs'
import { IntegrationTokenStore } from './integration-tokens.mjs'
import {
  AfoBackendModeStore,
  hasCragDebian13ErofsAssets,
  resolveDefaultAnthropicRuntime,
} from '../afo/backend-mode.mjs'
import { attachSupplierFields, parseSupplierTagInput, SupplierTagStore } from '../afo/supplier-tags.mjs'
import {
  AfoKeyMetaStore,
  afoBuyerOwnerId,
  assertAfoBuyerKeyResourcePins,
  attachAfoKeyMeta,
  parseAfoKeyMetaInput,
  reconcileAfoFormatCategory,
} from '../afo/key-meta.mjs'
import { GeminiMockStore } from '../afo/gemini-mock.mjs'
import { applyAfoVmPatchFields, handleAfoPanelRoute, validateAfoVmPatchFields } from '../afo/integration-ext.mjs'
import {
  callGeminiHost,
  createGeminiPanelHandler,
  geminiProxyEgressOptionsFor,
  geminiProxyFor,
  isGeminiPanelPath,
} from '../gemini/routes.mjs'
import {
  denyIfUserCannotDeleteVm,
  denyIfUserMissesKey,
  denyIfUserMissesKeyAsync,
  panelOwnsKey,
  denyIfUserMissesProxy,
  denyIfUserMissesVm,
  userMissesVmId,
} from './panel-tenant.mjs'
import {
  VM_ORIGIN,
  canBindProxyToVm,
  assignOriginForOwner,
  clampVmCreateQuota,
  countUserCreatedVms,
  endpointOwnerId,
  filterVmsForPanel,
  normalizeOwnerId,
  ownerScopeFromApiKey,
  vmOwnerId,
} from './resource-owner.mjs'
import { buildUserVmDirectory, parseUserVmPage } from './user-vm-directory.mjs'
import { createQuotaFeed, servePoolSeatStream } from './pool-seat-stream.mjs'
import { logsToCsv, logsToJsonl, validateLoggingRoutingPatch } from './request-log.mjs'
import {
  listVms,
  getVm,
  summarizeVm,
  getActiveVmId,
  setActiveVm,
  clearActiveVm,
  setScheduleOff,
  setScheduleHold,
  markUnschedulable,
  clearUnschedulable,
  clearScheduleHold,
  isMaintenanceHold,
  holdSchedulableSlots,
  resumeSchedulableSlots,
  waitForSlotDrain,
  KERNEL_UPDATE_HOLD,
  markKernelRestartPending,
  clearKernelRestartPending,
  bindVmProxy,
  adoptVmProxyBinding,
  patchVmRecord,
  parseVmDisplayName,
  vmHasClaudeCredential,
  vmHasSchedulableCredential,
  persistAllowedModels,
  persistSlotEnginePolicy,
  persistVmActiveHours,
  persistVmScheduleLevel,
  persistVmOwner,
  persistVmSubscriptionExpiresAt,
  persistVmTimezone,
  parseSubscriptionExpiresAt,
} from '../vm/vm-registry.mjs'
import {
  HOLD_MAINTENANCE,
  HOLD_PROXY,
  applyScheduleOff,
  applyUnschedulable,
  migrateScheduleRecord,
} from '../pool/schedule-state.mjs'
import { createEmptyLifecycleSummary } from '../db/repos/credential-lifecycles-repo.mjs'
import { buildAutoStopCancelled, sanitizeAutoStop, summarizeAutoStop } from '../vm/dead-slot-reaper.mjs'
import { fillVmTimezoneFromExit, syncVmTimezoneFromProxy } from '../vm/proxy-timezone.mjs'
import { proxyScheme } from '../vm/proxy-pool.mjs'
import { validTimezone } from '../core/timezone.mjs'
import { stampVmKind, isCodexVm } from '../vm/vm-kind.mjs'
import { parseAllowedModelsPatch } from '../pool/slot-model-gate.mjs'
import { parseScheduleLevelInput, manualScheduleLevelOf } from '../pool/credential-weight.mjs'
import { parseActiveHoursInput } from '../pool/active-hours.mjs'
import { parseVmQuotaOverride } from '../pool/vm-quota-override.mjs'
import { validateOpenAIQuotaPatch, normalizeOpenAIQuotaPolicy } from '../pool/openai-quota-policy.mjs'
import { validateQuotaRoutingPatch } from '../pool/pool-scheduler.mjs'
import { codexUserAgentOverride, validateInferenceWebsocketPatch } from '../protocol/codex-route.mjs'
import { validateRedactionPatch } from '../redaction/policy.mjs'
import { ensureRedaction, redactionStatus } from '../redaction/runtime.mjs'
import {
  activeCragManifestForSlot,
  normalizeInferenceConfig,
  normalizeSessionSlots,
  parseKernelDataplanePatch,
  parseSlotEnginePolicyPatch,
  parseSlotPolicyTargets,
  resolveInferenceEngine,
  resolveCragKernelVersion,
  resolveKernelDataplane,
  SESSION_SLOT_MAX,
  SESSION_SLOT_MIN,
  slotSupportsMachineProfileKernel,
  validateInferenceRoutingPatch,
} from '../vm/slot-engine.mjs'
import {
  telemetryDefaultEnabled,
  telemetryDisableNonessentialTraffic,
  telemetryUploadInterval,
  validateTelemetryRoutingPatch,
} from '../vm/native-telemetry.mjs'
import { makeError, ErrorType, ErrorCode } from '../core/errors.mjs'
import { mapPool } from '../core/map-pool.mjs'
import * as panel from './panel-api.mjs'
import { GATEWAY_CAPABILITIES } from '../vm/execution-context.mjs'
import { withVmLock, atomicWriteJson, isValidVmId, invalidateVmSlotReadCache } from '../vm/vm-file.mjs'
import { applyRunPlacement, newCragSlotRunPaths, removeRecordedRunPlacement } from '../vm/new-slot-run-dir.mjs'
import { graduateWarmup, normalizeWarmupConfig, startWarmup, warmupOf, warmupSummary } from '../pool/account-warmup.mjs'
import { successCountSince } from '../pool/warmup-monitor.mjs'
import { snapshotDatabaseMetricsAsync } from '../db/database-metrics.mjs'
import { queryActiveUsage } from '../oauth/active-usage-query.mjs'
import { getUsageCache } from '../oauth/usage-cache.mjs'
import { DB_INSTANCE_ID, getDb, getDbEngine, getPgPool, isDbOpen } from '../db/database.mjs'
import { VmPoolsRepo } from '../db/repos/vm-pools-repo.mjs'
import { usagePoolEnabled, usageRead } from '../db/sqlite-pool.mjs'
import { PANEL_STATUS_SYM, createSendCachedJson, deriveEtag } from '../http/respond.mjs'
import { getCacheRuntime, notifyDbTablesMutated } from '../cache/index.mjs'
import {
  readLocalVersion,
  loadChangelog,
  buildUpdateStatus,
  readHostUpgradeStatus,
  startHostUpgrade,
} from './release.mjs'
import { downloadReleaseKernel, kernelReleaseHttpStatus, listKernelReleaseVersions } from './release-kernel.mjs'
import { createCodexKernelMaintenance } from './codex-kernel-maintenance.mjs'
import { cragReleasePin, describeKernelCatalog, geminiReleasePin, pullKernelRelease } from './kernel-catalog.mjs'
import {
  cragCatalogOptions,
  hasKernelInstallSafetyHold,
  installKernelTargets,
  kernelInstallConcurrency,
  cancelKernelInstall,
  cancelAllKernelInstalls,
  listActiveKernelInstalls,
  releaseKernelInstallSafetyHold,
  retainKernelInstallSafetyHold,
  validateKernelTargets,
} from '../vm/kernel-install.mjs'
import { withSlotMaintenance } from '../vm/slot-maintenance.mjs'
import { clearActiveVmFromDb, removeVmFromDb } from '../vm/vm-db-sync.mjs'
import { renameVmIdAsync } from '../vm/vm-rename.mjs'
import { normalizeCredentialMode } from '../oauth/credential-mode.mjs'
import { DEFAULT_MAX_REQUEST_BYTES, reloadActiveVm, resolveProjectConfigFile } from '../core/config.mjs'
import {
  OS_CATALOG,
  kernelForIndex,
  normalizeOsKernel,
  normalizeTimezone,
  nextNumericIndex,
  padVm,
  discardSlotContainer,
  STANDARD_LOCALE,
} from '../vm/vm-runtime.mjs'
import { isCragDebian13Kernel, isCustomKvmMode } from '../vm/custom-os-runtime.mjs'
import { syncCustomKvmSlotFiles } from '../vm/kvm-slot-agent-client.mjs'
import {
  startSlotReady,
  reloadSlotReady,
  stopSlot,
  destroySlot,
  switchSlotInferenceEngine,
  switchInheritedInferenceEngines,
  slotExec,
} from '../vm/slot-runtime.mjs'
import { preflightFreshClaudeKernels, recreateVmFiles, seedFreshCliHome } from '../vm/vm-recreate.mjs'
import { diagnoseSlotServices, powerOnSlot, recoverSlot, redactSecrets } from '../vm/slot-recovery.mjs'
import {
  commitVmPackage,
  exportVmPackage,
  isGeminiPackageDoc,
  parseVmPackage,
  unwrapPackageEnvelope,
} from '../vm/vm-package.mjs'
import { createSlotInventoryRunner, handleSlotInventoryRoute } from './slot-inventory-runner.mjs'
import { resolveMigratedVmName } from '../vm/slot-code.mjs'
import { deriveCredentialKey, deriveLiveLifecycleHealth } from '../stats/credential-lifecycle-tracker.mjs'
import { slotMigrationBusy, slotMigrationJob, startSlotMigration } from '../cluster/slot-migration.mjs'
import { isNativeNodeVm, preflightNode, vmNodeId } from '../cluster/placement.mjs'
import { stageFreshClaudeKernels } from '../cluster/remote-slot-files.mjs'
import { cragSlotPayload } from '../cluster/slot-image.mjs'
import { normalizeAutoPlacement, pickPlacement, readLocalHost, requestedPlacement } from '../cluster/auto-placement.mjs'
import { probeLocalKvm } from '../vm/kvm-host.mjs'
import { normalizeVmConfig, resolveMachineSpec, validateVmConfigPatch } from '../vm/machine-spec.mjs'
import { raiseDockerSlotMemory } from '../vm/docker-slot-memory.mjs'
import { isHostCodexSlot, isHostRuntime, isKvmRuntime, RUNTIME_HOST, RUNTIME_KVM } from '../vm/runtime-kind.mjs'
import { hostProxyUrlForVm, slotHost } from '../vm/slot-host.mjs'
import { slotHome } from '../vm/slot-identity.mjs'
import { syncIpv6ProxyEgress } from '../vm/proxy-policy-runtime.mjs'
import { proxyBlockedReason } from '../vm/proxy-policy.mjs'
import { initializeSlotSeedFiles, writeSlotSeedFiles } from '../vm/slot-seed.mjs'
import {
  egressEnabled,
  ensureProxyEgress,
  reloadSharedEgress,
  sharedDnsEmptyTypes,
  stopProxyEgress,
  hasBoundExit,
  isLocalEgressId,
  isLocalEgressProxy,
  localEgressIdForNode,
  boundProxyUrl,
  dnsUpstreamChain,
} from '../vm/egress.mjs'
import { sharedEgressId } from '../vm/shared-egress.mjs'
import { REBIND_EGRESS_STALE_TAG, slotEgressFollowsProxy, slotsStillOnEgress } from '../vm/proxy-egress-guard.mjs'
import { socksEndpoint } from '../vm/socks-address.mjs'
import { collectSlotIdentity } from '../vm/guest-identity.mjs'
import { applyOfficialFingerprintToVm, reconcileOfficialFingerprints } from '../identity/official-fingerprint.mjs'
import { personaPreviewVars } from '../identity/crs-persona.mjs'
import { canonicalPersonaCompat } from '../identity/persona-template.mjs'
import { buildOutboundProfile } from './outbound-profile.mjs'
import {
  applyGeneratedFingerprint,
  SLOT_LOCALES,
  takenFingerprintKeys,
  writeGuestMachineIdFile,
} from '../identity/workstation-fingerprint.mjs'
import {
  assignComputerFingerprint,
  fingerprintDir,
  pushLiveSlotTimezoneSync,
  syncSlotIdentityTimezoneAndPreset,
} from '../identity/slot-computer.mjs'
import { runFleetUpdate, fleetStatus } from '../vm/fleet-update.mjs'
import { reconcileFleet } from '../vm/fleet-reconcile.mjs'
import {
  captureWrapSample,
  cragTargetArch,
  describeWrapSample,
  makeWrapSample,
  materializeResolvedKernel,
  materializeSlotDataplane,
  replaceCragKernelBinary,
  replaceKernelBinary,
  replaceCliNodeBinary,
  replaceCcNodeBinary,
  inspectKernelChanges,
  syncWrapSample,
  wrapCliHomeDir,
} from '../vm/wrap-cli-runtime.mjs'
import { inspectClusterPayloadChanges, refreshClusterSlotPayloads } from '../cluster/remote-slot.mjs'
import { readRawBody as defaultReadRawBody } from '../http/respond.mjs'
import { corsHeadersForRequest } from '../http/cors.mjs'
import {
  createCragShopHandler,
  createGeminiCragShopHandler,
  cragShopRoute,
  geminiCragShopRoute,
  isCragDeviceShopPath,
  isCragShopPath,
  isGeminiCragShopPath,
  sameOriginPost,
} from './crag-shop.mjs'
import { createCragSubscriptionHandler, cragSubscriptionRoute } from './crag-subscription-routes.mjs'
import { createArtifactDownloadHandler } from './artifact-routes.mjs'
import { listPurchasedArtifactReleases } from './artifact-download.mjs'
import { restartRustKernel, syncClaudeKernelConfigs, writeKernelConfig } from '../transport/rust-kernel-supervisor.mjs'

import { syncClaudeClientCredentials, withCredentialRefreshLock } from '../transport/go-worker-client.mjs'
import { countTokensEnabled } from '../protocol/user-count-tokens.mjs'
import {
  fetchCragTelemetryLog,
  readCragTelemetryAudit,
  rustKernelHealth,
  sanitizeCragTelemetryStatus,
  supportsCragTelemetryAudit,
  toPublicKernelHealth,
} from '../transport/rust-kernel-client.mjs'
import {
  activateCragLicense,
  checkCragLicense,
  CragLicenseError,
  distributeCragUniversalGrant,
  getCragLicense,
  projectCragUniversalVm,
  redeemCragDeviceVoucher,
  resolveCragVoucherKind,
} from '../vm/crag-license.mjs'
import { applyNativeTelemetry } from '../vm/fleet-update.mjs'
import {
  codexKernelHealth,
  getSharedCodexAccountHealth,
  healthCodexKernel,
  importCodexAccountCredential,
  refreshCodexAccountCredential,
} from '../transport/codex-kernel-client.mjs'
import {
  createUnifiedComputerIdentity,
  readComputerProfile,
  resolveProxyGeoAndIp,
  sanitizeComputerProfileForApi,
  syncUnifiedIdentityNetwork,
} from '../identity/unified-identity.mjs'
import { listPlatformCatalogModels, normalizeHealthProbeConfig } from './health-probe.mjs'
import { normalizeUsageProbeConfig } from '../oauth/usage-probe-monitor.mjs'
import {
  isNotifyChannel,
  mergeNotifyConfig,
  publicNotifyConfig,
  publicRoutingConfig,
  sendNotifyTest,
  validateNotifyRoutingPatch,
} from './notify.mjs'
import { UsageLogsView } from '../db/repos/usage-logs-view.mjs'
import { getRefusalEvidenceAttempts, pruneOrphanedRefusalEvidence } from '../db/repos/refusal-evidence-logs-repo.mjs'
import { rowToAttempt } from '../db/repos/request-attempts-repo.mjs'
import {
  applyOnboardingAction,
  buildOnboardingPayload,
  loadOnboardingState,
  onboardingRoleOf,
  onboardingUserOf,
  recordOf,
  saveOnboardingState,
  setOnboardingProfile,
  vmStepFacts,
} from './onboarding.mjs'
import { applyUsageProfile } from './usage-profile.mjs'
import {
  StatisticsRepo,
  USER_ROLE_DIMENSIONS,
  normalizeDimension,
  normalizeRange,
} from '../db/repos/statistics-repo.mjs'

const MISSING_TENANT_SENTINEL = '__missing_tenant_id__'

function invalidateApiKeyPoolCache(apiKeyStore, rec) {
  if (!rec) return
  apiKeyStore?._keySnapshots?.delete?.(rec.id)
  if (rec.key_hash) apiKeyStore?._invalidateHash?.(rec.key_hash, 'pool_binding_updated')
  notifyDbTablesMutated(['api_keys', 'api_key_pool_bindings', 'scheduler_pools'], { skipDashboard: true })
  const cache = getCacheRuntime()
  cache?.entity?.invalidatePoolAccess?.(rec.id)?.catch?.(() => {})
  cache?.dashboard?.invalidateNamespaces?.(['panel', 'filter-options'])?.catch?.(() => {})
}

function tenantOwnerIdOrSentinel(req) {
  const uid = String(req.panelUserId || '').trim()
  return uid || MISSING_TENANT_SENTINEL
}

/** Tenants always see their own rows; missing tenant ID fails closed instead of widening to admin scope. */
function logsOwner(req, u) {
  if (panelIdentity(req).role === 'user') return tenantOwnerIdOrSentinel(req)
  return u.searchParams.get('user_id') || null
}

const LOCAL_PROXY_MISMATCH_MESSAGE = '本地代理只能绑定到它所在 VPS 上的槽位'
// Room for a full allowed_models list (200 names) next to the other key fields.
const API_KEY_BODY_MAX = 32 * 1024

function clusterNodesOf(ctx) {
  try {
    const list = ctx.clusterManager?.list?.()
    return Array.isArray(list) ? list : []
  } catch {
    return []
  }
}

function collectOnboardingFacts(req, ctx) {
  const ident = panelIdentity(req)
  const ownerUserId = ident.role === 'user' ? tenantOwnerIdOrSentinel(req) : null
  const vms = listVms(ctx.cfg.paths.project, ctx.routingConfig)
  const snap = ctx.proxyPool.panelSnapshot({
    role: ident.role,
    ownerUserId: ident.role === 'user' ? req.panelUserId : undefined,
    vms,
    nodes: clusterNodesOf(ctx),
  })
  const visible = filterVmsForPanel(vms, { role: ident.role, userId: ownerUserId })
  const keys = ctx.apiKeyStore.snapshot().keys || []
  const mine = ident.role === 'user' ? keys.filter((k) => panelOwnsKey(req, k)) : keys
  const admin = getPanelAdmin()
  return {
    envPassword: admin.password,
    envAdmin: ctx.panelUsers.getByUsername(admin.username),
    proxyCount: (snap.proxies || []).length,
    ...vmStepFacts(visible),
    activeKeyCount: mine.filter((k) => k.status === 'active').length,
    hasFirstRequest: ctx.requestLog.hasSuccessfulRequest({ owner_user_id: ownerUserId }),
  }
}

function onboardingPayloadFor(req, ctx) {
  const user = onboardingUserOf(req)
  const role = onboardingRoleOf(req)
  const rec = recordOf(loadOnboardingState(new SettingsRepo()), user)
  return buildOnboardingPayload({
    user,
    role,
    status: rec.status,
    profile: rec.profile,
    guide_used: rec.guide_used,
    // Onboarding matches /health: base_url only when PUBLIC_* is configured; else null → browser origin.
    base_url: process.env.PUBLIC_BASE_URL || null,
    facts: collectOnboardingFacts(req, ctx),
  })
}

/** Scrolling-log query string → `UsageLogsView` filters. Empty strings are dropped. */
function usageLogFilters(req, u) {
  const get = (k) => {
    const v = u.searchParams.get(k)
    return v == null || v === '' ? null : v
  }
  const isUser = panelIdentity(req).role === 'user'
  return {
    limit: get('limit'),
    cursor_created_at: get('cursor_created_at'),
    cursor_id: get('cursor_id'),
    user_id: isUser ? null : get('user_id'),
    key_id: get('key_id'),
    vm_id: get('vm_id'),
    account_id: get('account_id'),
    session_id: get('session_id'),
    model: get('model'),
    endpoint: get('endpoint'),
    protocol: get('protocol'),
    via: get('via'),
    final_state: get('final_state'),
    status_code: get('status_code'),
    upstream_400: get('upstream_400') === '1',
    upstream_risk_errors: get('upstream_risk_errors') === '1',
    request_id: get('request_id'),
    exclude_status_200: get('exclude_status_200') === '1',
    failed_only: get('failed_only') === '1',
    model_mismatch: get('model_mismatch') === '1',
    min_attempt_count: get('min_attempt_count'),
    error_class: get('error_class'),
    exclude_error_class: get('exclude_error_class'),
    include_muted: get('include_muted') === '1',
    debug_only: get('log_mode') === 'debug',
    start_time: get('start_time'),
    end_time: get('end_time'),
    q: get('q'),
    owner_user_id: isUser ? String(req.panelUserId || '').trim() || '__missing_tenant_id__' : null,
  }
}

/**
 * Validated statistics params. A tenant may group by key, model, or their own
 * VMs. Grouping by user would name other tenants.
 */
function statsParams(req, u, dimensionKey) {
  const isUser = panelIdentity(req).role === 'user'
  const rawRange = u.searchParams.get('range')
  const rawDim = u.searchParams.get(dimensionKey)
  const range = rawRange ? normalizeRange(rawRange) : 'today'
  if (!range) return { error: `invalid range: ${rawRange}` }
  const dimension = rawDim ? normalizeDimension(rawDim) : 'model'
  if (!dimension) return { error: `invalid ${dimensionKey}: ${rawDim}` }
  if (isUser && !USER_ROLE_DIMENSIONS.includes(dimension)) return { error: `${dimensionKey} not allowed: ${dimension}` }
  return { range, dimension, tz: u.searchParams.get('tz') || 'UTC', owner_user_id: logsOwner(req, u) }
}

function codexComputerDir(projectRoot, vmId) {
  return path.join(projectRoot, 'data', 'computers', String(vmId || '').trim())
}

async function tryUpsertSharedCodex(projectRoot, vm, { routingConfig = {}, ops = {}, force = false } = {}) {
  const modeFn = ops?.getCodexKernelMode || getCodexKernelMode
  if (modeFn() !== 'shared') {
    return { available: false, reason: 'per_slot_mode' }
  }
  if (!ops?.upsertSharedCodexAccount && process.env.KIN_CRS_MOCK === '1') {
    return { available: false, reason: 'mock_mode' }
  }
  const upsertFn = ops?.upsertSharedCodexAccount || upsertSharedCodexAccount
  const upserted = await upsertFn(vm, { projectRoot, routing: routingConfig, force })
  if (upserted?.ok && upserted.mode === 'shared') {
    return {
      available: true,
      target: {
        mode: 'shared',
        socketPath: upserted.socketPath,
        tokenPath: upserted.tokenPath,
        token: upserted.token,
      },
      envGeneration: upserted.envGeneration,
      upserted,
    }
  }
  return {
    available: false,
    reason: upserted?.reason || upserted?.code || 'shared_unavailable',
    fallbackToPerSlot: Boolean(upserted?.fallbackToPerSlot),
  }
}

async function syncCodexProxyIdentityAndKernel({
  cfg,
  routingConfig = {},
  proxyPool = null,
  vmId,
  proxyId = null,
  ops = {},
}) {
  const vm = getVm(cfg.paths.project, vmId)
  if (!vm || !isCodexVm(vm)) return null
  const computerDir = codexComputerDir(cfg.paths.project, vmId)
  const existingProfile = readComputerProfile(computerDir)
  let syncedIdentity = null
  if (existingProfile) {
    const { proxyGeo, ip } = resolveProxyGeoAndIp(proxyPool, proxyId || vm.proxy?.id, vm.proxy)
    try {
      syncedIdentity = syncUnifiedIdentityNetwork({
        computerDir,
        existingProfile,
        requestIp: ip,
        proxyGeo,
      })
    } catch (err) {
      console.warn(`[codex-proxy-sync] vm=${vmId} syncUnifiedIdentityNetwork failed: ${err?.message || err}`)
    }
  }
  const latestVm = getVm(cfg.paths.project, vmId) || vm
  let kernelSynced = false
  try {
    const shared = await tryUpsertSharedCodex(cfg.paths.project, latestVm, { routingConfig, ops })
    kernelSynced = Boolean(shared.available)
  } catch (err) {
    console.warn(`[codex-proxy-sync] vm=${vmId} upsertSharedCodexAccount failed: ${err?.message || err}`)
  }
  return { identity: syncedIdentity, kernel_synced: kernelSynced }
}

async function commitImportedCodexVm({
  cfg,
  vmPath,
  existing,
  account,
  catalogClientVersion = 'auto',
  routingConfig = {},
  poolScheduler = null,
  schedulerRuntime = null,
  slotRegistry = null,
  lifecycleTracker = null,
  codexKernelOps = {},
  actor = 'operator',
  loadSource = 'codex_import',
}) {
  const wasCodex = isCodexVm(existing)
  const previousPolicy = existing.policy && typeof existing.policy === 'object' ? existing.policy : {}
  const shared = await tryUpsertSharedCodex(cfg.paths.project, existing, {
    routingConfig,
    ops: codexKernelOps,
  })
  let saved
  if (shared.available) {
    // ABI 2 single-writer red line: hand credentials to the shared Rust kernel instead of
    // writing codex-credentials.json directly from Node.
    const enriched = enrichCodexAccountIdentity({ ...account })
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
    const importFn = codexKernelOps?.importCodexAccountCredential || importCodexAccountCredential
    const imported = await importFn(shared.target, existing.id, {
      env_generation: shared.envGeneration,
      credential,
    })
    if (!imported?.ok) {
      const err = new Error(imported?.error || imported?.code || 'codex_credential_import_failed')
      err.code = imported?.code || 'codex_credential_import_failed'
      err.status = imported?.status >= 400 && imported?.status < 600 ? imported.status : 502
      throw err
    }
    saved = enriched
  } else {
    saved = upsertCodexAccount(cfg.paths.project, existing.id, account, { replaceCredentials: true })
  }
  existing.platform = 'openai'
  existing.family = 'codex'
  existing.codex_kernel = true
  existing.codex = {
    ...(existing.codex && typeof existing.codex === 'object' ? existing.codex : {}),
    has_access: !!saved.access_token,
    has_refresh: !!saved.refresh_token,
    chatgpt_account_id: saved.chatgpt_account_id || null,
    email: saved.email || null,
    expires_at: saved.expires_at || null,
  }
  const global = normalizeOpenAIQuotaPolicy(routingConfig.codex?.quota || {})
  const preservePin = (value, override) =>
    previousPolicy[override] === true &&
    typeof previousPolicy[value] === 'number' &&
    Number.isInteger(previousPolicy[value]) &&
    previousPolicy[value] >= 0
  existing.policy = {
    ...previousPolicy,
    maxConcurrency:
      wasCodex && preservePin('maxConcurrency', 'concurrencyOverride')
        ? previousPolicy.maxConcurrency
        : global.max_concurrency,
    concurrencyOverride: wasCodex && preservePin('maxConcurrency', 'concurrencyOverride'),
    maxRpm: wasCodex && preservePin('maxRpm', 'rpmOverride') ? previousPolicy.maxRpm : global.max_rpm,
    rpmOverride: wasCodex && preservePin('maxRpm', 'rpmOverride'),
    maxSessions:
      wasCodex && preservePin('maxSessions', 'sessionsOverride') ? previousPolicy.maxSessions : global.max_sessions,
    sessionsOverride: wasCodex && preservePin('maxSessions', 'sessionsOverride'),
  }
  stampVmKind(existing)
  const writtenCodex = patchVmRecord(cfg.paths.project, existing.id, (vm) => {
    vm.platform = existing.platform
    vm.family = existing.family
    vm.codex_kernel = existing.codex_kernel
    vm.codex = existing.codex
    vm.policy = existing.policy
    stampVmKind(vm)
  })
  if (writtenCodex) Object.assign(existing, writtenCodex)
  // Importing a GPT credential is an operator action: it reopens 不可调度.
  if (saved.access_token || saved.refresh_token) {
    const reopened = clearUnschedulable(cfg.paths.project, existing.id, {
      by: 'credential_import',
      lifecycleTracker,
      actor,
    })
    if (reopened) Object.assign(existing, getVm(cfg.paths.project, existing.id) || {})
    // The Rust scheduler keeps its own penalty for a revoked grant; clear it too (#2086).
    poolScheduler?.unrestCodexNode?.(existing.id)
    const healthRt = schedulerRuntime || poolScheduler?.schedulerRuntime
    void healthRt
      ?.notifyCredentialReplaced?.(formatNodeKey('codex_vm', existing.id), { source: 'refresh' })
      .catch(() => {})
  }
  try {
    const email = saved.email || existing.codex?.email || null
    const ensuredSlot = slotRegistry?.ensureSlot?.({
      rawId: existing.id,
      provider: 'openai',
      email,
      displayName: existing.name || null,
    })
    if (ensuredSlot?.slot_code) {
      const nextName = resolveMigratedVmName(existing.name, existing.id, ensuredSlot.slot_code)
      if (
        existing.slot_code !== ensuredSlot.slot_code ||
        existing.slot_seq !== ensuredSlot.slot_seq ||
        existing.name !== nextName
      ) {
        const syncedVm = patchVmRecord(cfg.paths.project, existing.id, {
          slot_code: ensuredSlot.slot_code,
          slot_seq: ensuredSlot.slot_seq,
          name: nextName,
        })
        if (syncedVm) Object.assign(existing, syncedVm)
        slotRegistry?.syncSlotMetadata?.({ rawId: existing.id, provider: 'openai', displayName: nextName })
      }
    }
    if (lifecycleTracker && (saved.access_token || saved.refresh_token)) {
      const credKey =
        deriveCredentialKey({
          provider: 'openai',
          chatgptAccountId: saved.chatgpt_account_id || existing.codex?.chatgpt_account_id || null,
          email,
          secretMaterial: saved.refresh_token || saved.access_token || null,
          authMethod: 'oauth',
        }) || `openai:slot:${existing.id}`
      lifecycleTracker.onCredentialLoaded({
        slotId: existing.id,
        provider: 'openai',
        credentialKey: credKey,
        authMethod: 'oauth',
        externalAccountId: saved.chatgpt_account_id || existing.codex?.chatgpt_account_id || null,
        email,
        ownerUserId: normalizeOwnerId(existing.owner_user_id),
        loadSource: loadSource || 'codex_import',
        actor: actor || 'operator',
        state: 'normal',
        isHealthy: existing.schedulable !== false,
        slotCode: ensuredSlot?.slot_code || null,
      })
    }
  } catch {}
  let catalog = null
  try {
    catalog = await syncCodexCatalog({
      projectRoot: cfg.paths.project,
      vmId: existing.id,
      rotate: true,
      catalogClientVersion,
      codexKernelOps,
      userAgent: codexUserAgentOverride(routingConfig) || undefined,
    })
  } catch {
    catalog = null
  }
  return {
    vm: summarizeVm(existing, cfg.paths.project, routingConfig),
    platform: 'openai',
    catalog: catalog && catalog.ok ? { synced: catalog.synced, ids: catalog.ids } : catalog,
  }
}

function mergeKernelReports(local, cluster) {
  const items = [...(local?.items || []), ...(cluster?.items || [])]
  const failed = items.filter((item) => !item.ok)
  const changed = items.filter((item) => item.kernel_changed === true)
  return {
    ...(local || {}),
    ok: failed.length === 0,
    changed: changed.length > 0,
    total: items.length,
    ok_count: items.length - failed.length,
    failed_count: failed.length,
    changed_count: changed.length,
    items,
    cluster: cluster
      ? { total: cluster.total, ok_count: cluster.ok_count, failed_count: cluster.failed_count }
      : { total: 0, ok_count: 0, failed_count: 0 },
  }
}

// Startup auto-sync and panel upgrades share the same queue so a slot is not recreated concurrently.
let kernelSyncTail = Promise.resolve()

/** Acquire an exact VM scope in canonical order; callers inside must not re-enter it. */
function withKernelVmLocks(project, ids, operation) {
  const ordered = [...new Set(ids)].sort()
  const enter = (index) =>
    index === ordered.length
      ? operation()
      : withVmLock(path.join(project, 'vms', `${ordered[index]}.json`), () => enter(index + 1))
  return enter(0)
}

function kernelSyncIds(project, body = {}) {
  const wanted = Array.isArray(body.ids) ? new Set(body.ids.map(String)) : null
  return listVms(project)
    .filter((vm) => !wanted || wanted.has(vm.id))
    .map((vm) => vm.id)
}

export function syncInstalledKernels(args, operation = runKernelSync) {
  // Snapshot at admission, not after waiting for another sync or installer.
  const ids = kernelSyncIds(args.project, args.body)
  const exact = { ...args, body: { ...args.body, ids } }
  const run = kernelSyncTail.then(() => withKernelVmLocks(args.project, ids, () => operation(exact)))
  kernelSyncTail = run.catch(() => {})
  return run
}

async function teardownSlot(
  vm,
  subscription,
  destroy = (requireConfirmation) => destroySlot(vm, { requireConfirmation }),
) {
  try {
    return subscription?.teardown ? await subscription.teardown(vm, destroy) : await destroy(false)
  } catch (error) {
    // Keep the reason: a bare "could not finish" hid a deterministic id problem.
    const code = typeof error?.code === 'string' && /^[a-z0-9_]{1,64}$/.test(error.code) ? error.code : null
    console.warn('[vm-teardown]', vm?.id, code || String(error?.message || error).slice(0, 200))
    return {
      ok: false,
      code: 'vm_teardown_unconfirmed',
      error: code ? `Could not safely finish VM teardown (${code})` : 'Could not safely finish VM teardown',
    }
  }
}

/**
 * Force delete of a slot whose node is gone: the manager must confirm the node is
 * unreachable. Only local relays are dropped; the node container is never touched,
 * and a held CRAG permit is released as if the node had confirmed the teardown.
 */
async function forgetNodeSlot(vm, subscription, manager) {
  const nodeId = vmNodeId(vm)
  if (!nodeId) {
    return { ok: false, httpStatus: 400, code: 'force_delete_local_slot', error: '本机槽位不能强制删除' }
  }
  if (!manager?.confirmNodeUnreachable) {
    return { ok: false, httpStatus: 503, code: 'cluster_unavailable', error: '集群未初始化' }
  }
  let node
  try {
    node = await manager.confirmNodeUnreachable(nodeId)
  } catch (err) {
    return { ok: false, httpStatus: err.status || 500, code: err.code || 'node_check_failed', error: err.message }
  }
  const gone = await teardownSlot(vm, subscription, async () => {
    // Local relay sockets only; a leftover one must not block forgetting the slot.
    try {
      await manager.dropSlotRelays?.(vm.id)
    } catch {}
    return { ok: true, action: 'skipped', teardownConfirmed: true }
  })
  return gone.ok ? { ...gone, node } : gone
}

function refreshSyncedCragInstallation(project, vmId, vm) {
  const manifest = activeCragManifestForSlot(project, vm)
  const catalog = describeKernelCatalog(project, cragCatalogOptions(project, vm)).find((entry) => entry.id === 'crag')
  const version = manifest?.software_version || catalog?.version || vm?.kernel_installation?.version || null
  const catalogMatchesManifest =
    !manifest?.software_version || !catalog?.version || manifest.software_version === catalog.version
  const payloadTag =
    (catalogMatchesManifest ? catalog?.payload_tag : '') ||
    (manifest?.software_version &&
    vm?.kernel_installation?.version &&
    manifest.software_version !== vm.kernel_installation.version
      ? ''
      : vm?.kernel_installation?.payload_tag || '')
  const caps =
    Array.isArray(manifest?.capabilities) && manifest.capabilities.length
      ? manifest.capabilities
      : Array.isArray(catalog?.capabilities) && catalog.capabilities.length
        ? catalog.capabilities
        : null
  const gen = Number.isInteger(manifest?.kernel_generation)
    ? manifest.kernel_generation
    : Number.isInteger(catalog?.kernel_generation)
      ? catalog.kernel_generation
      : null
  patchVmRecord(project, vmId, (record) => {
    record.kernel_installation = {
      kernel: 'crag',
      version,
      ...(payloadTag ? { payload_tag: payloadTag } : {}),
      ...(caps ? { capabilities: [...caps] } : {}),
      ...(gen != null ? { kernel_generation: gen } : {}),
      ...(caps?.includes('headless_claude_bridge_v1') ? { transport: 'headless_bridge' } : {}),
      installed_at: new Date().toISOString(),
    }
  })
}

async function runKernelSync({
  project,
  routingConfig,
  body = {},
  refreshCluster = refreshClusterSlotPayloads,
  restartKernel = restartRustKernel,
  subscription,
}) {
  const all = listVms(project)
  const wanted = Array.isArray(body.ids) ? new Set(body.ids.map(String)) : null
  // Panel summaries omit private runtime state, including a previously failed restart.
  const selected = (wanted ? all.filter((vm) => wanted.has(vm.id)) : all)
    .map((vm) => getVm(project, vm.id))
    .filter(Boolean)
  // Local slots bind the new binaries. Cluster slots bake the same kernel, CLIs
  // and OAuth helpers into a content-hashed image, then recreate onto it.
  const localVms = selected.filter((vm) => !slotHost(vm).bakedKernel)
  const clusterVms = selected.filter((vm) => slotHost(vm).bakedKernel)
  const checkOnly = body.restart === false
  const local = checkOnly
    ? inspectKernelChanges(project, localVms, { routing: routingConfig })
    : syncWrapSample(project, localVms, { routing: routingConfig })
  if (!checkOnly) {
    const restartItem = async (item) => {
      if (!item.ok || item.kernel_changed !== true) return
      const vm = getVm(project, item.id)
      if (!vm || vm.status !== 'running') {
        if (vm && item.dataplane === 'crag') refreshSyncedCragInstallation(project, item.id, vm)
        item.kernel = { ok: true, skipped: true, reason: 'vm_stopped' }
        return
      }
      if (resolveInferenceEngine(vm, routingConfig) !== 'rust') return
      writeKernelConfig(project, vm, { routing: routingConfig, timezone: vm.timezone })
      const exec = slotExec(project, vm)
      // A callback may return a plain result instead of a promise; neither may abort the loop.
      item.kernel = await Promise.resolve()
        .then(() => restartKernel(exec))
        .catch((e) => ({
          ok: false,
          error: String(e?.message || e).slice(0, 200),
        }))
      if (!item.kernel?.ok) {
        markKernelRestartPending(project, item.id, item.kernel?.reason || 'kernel_restart_failed')
        item.ok = false
        item.code = 'kernel_restart_failed'
        item.error = item.kernel?.error || item.kernel?.reason || 'kernel restart failed'
      } else {
        clearKernelRestartPending(project, item.id)
        if (item.dataplane === 'crag') refreshSyncedCragInstallation(project, item.id, vm)
      }
    }
    let restartFailure
    await mapPool(local.items || [], kernelInstallConcurrency(), async (item) => {
      if (restartFailure) return
      try {
        await restartItem(item)
      } catch (error) {
        restartFailure ??= { error }
      }
    })
    if (restartFailure) throw restartFailure.error
  }
  const traits = body.mode === 'traits' && !checkOnly
  if (traits) {
    for (const vm of localVms) {
      if (isCodexVm(vm)) continue
      const gone = await teardownSlot(vm, subscription)
      if (!gone.ok) {
        const item = (local.items || []).find((row) => row.id === vm.id)
        if (item) {
          item.ok = false
          item.code = gone.code || 'rebuild_failed'
          item.error = gone.error || '重建新特征失败'
        }
        continue
      }
      const rebuilt = recreateVmFiles(project, vm, { mode: 'traits' })
      const boot = await startSlotReady(rebuilt.vm, project, { recreate: true, routing: routingConfig })
      const item = (local.items || []).find((row) => row.id === vm.id) || {
        id: vm.id,
        ok: true,
        kernel_changed: true,
      }
      item.rebuild = boot.ok ? 'traits' : 'traits_failed'
      if (!boot.ok) {
        item.ok = false
        item.code = boot.code || 'rebuild_failed'
        item.error = boot.error || '重建新特征后启动失败'
      }
      if (!(local.items || []).includes(item)) local.items.push(item)
    }
  }
  const cluster = clusterVms.length
    ? checkOnly
      ? await inspectClusterPayloadChanges(project, clusterVms, { routing: routingConfig })
      : await refreshCluster(project, clusterVms, { routing: routingConfig, recreate: true })
    : null
  const failed = (local.items || []).filter((item) => !item.ok)
  local.ok = failed.length === 0
  local.ok_count = (local.items || []).length - failed.length
  local.failed_count = failed.length
  const report = mergeKernelReports(local, cluster)
  report.mode = traits ? 'traits' : 'keep'
  return report
}

/** Auth-link hint for the slot's proxy: `name · host:port`, or bare host:port when unnamed. */
function slotProxyHint(px = {}, label = null) {
  if (!px.host) return null
  const endpoint = `${px.host}${px.port ? ':' + px.port : ''}`
  return label ? `${label} · ${endpoint}` : endpoint
}

// VM ids taken by creates that have not written their record yet, per vms dir.
// A create awaits (placement preflight, KVM probe) between choosing the id and
// writing the file, so the on-disk check alone lets two creates share an id.
const pendingVmIds = new Map()

function pendingVmIdsIn(vmsDir) {
  return [...(pendingVmIds.get(vmsDir) || [])]
}

/** Claim `id` until the returned release runs; null when another create holds it. */
function reserveVmId(vmsDir, id) {
  let ids = pendingVmIds.get(vmsDir)
  if (ids?.has(id)) return null
  if (!ids) pendingVmIds.set(vmsDir, (ids = new Set()))
  ids.add(id)
  let held = true
  return () => {
    if (!held) return
    held = false
    ids.delete(id)
    if (!ids.size && pendingVmIds.get(vmsDir) === ids) pendingVmIds.delete(vmsDir)
  }
}

export function createPanelHandler(ctx) {
  const codexMaintenance = createCodexKernelMaintenance({ fetchImpl: ctx.fetchImpl })
  let slotInventoryRunner = null
  const json = (res, status, ...args) => {
    if (res && typeof res === 'object') res[PANEL_STATUS_SYM] = status
    return (res?._integrationJson || ctx.json)(res, status, ...args)
  }
  const readBody = (req, ...args) => (req?._integrationReadBody || ctx.readBody)(req, ...args)
  const resolvePanelDb = () => {
    try {
      return ctx.apiKeyStore?.db || ctx.getDb?.() || (isDbOpen() ? getDb() : null)
    } catch {
      return null
    }
  }
  const cacheScopeOf = (db = resolvePanelDb()) => {
    if (db && isDbOpen() && db === getDb()) {
      return db.engine === 'postgres' ? 'pg' : db[DB_INSTANCE_ID] || 'sqlite'
    }
    return db?.[DB_INSTANCE_ID] || ctx.cfg?.paths?.project || 'isolated'
  }
  const sendCachedJson = createSendCachedJson({ json })
  const integrationTokenStore = ctx.integrationTokenStore || new IntegrationTokenStore()
  const isolatedDb = ctx.apiKeyStore?.db || null
  const afoBackendModeStore = ctx.afoBackendModeStore || new AfoBackendModeStore(isolatedDb ? { db: isolatedDb } : {})
  const supplierTagStore = ctx.supplierTagStore || new SupplierTagStore(isolatedDb ? { db: isolatedDb } : {})
  const afoKeyMetaStore = ctx.afoKeyMetaStore || new AfoKeyMetaStore(isolatedDb ? { db: isolatedDb } : {})
  const geminiMockStore = ctx.geminiMockStore || new GeminiMockStore(isolatedDb ? { db: isolatedDb } : {})
  const slotRegistry = ctx.slotRegistry || null
  const lifecycleTracker = ctx.lifecycleTracker || null
  const geminiPanel = createGeminiPanelHandler({
    json,
    sendCachedJson,
    readBody,
    proxyPool: () => ctx.proxyPool,
    poolScheduler: () => ctx.poolScheduler,
    terminal: ctx.geminiTerminal,
    cragSubscription: ctx.geminiCragSubscription,
    geminiOwnersRepo: ctx.geminiOwnersRepo || null,
    geminiSlotPrefs: ctx.geminiSlotPrefs || null,
    geminiScheduler: ctx.geminiScheduler || null,
    getSchedulerRuntime: ctx.getSchedulerRuntime || (() => ctx.schedulerRuntime || null),
    syncSchedulerConfig: async (reason = 'gemini_panel_update') => {
      if (typeof ctx.geminiScheduler?.syncConfigNow === 'function') {
        await ctx.geminiScheduler.syncConfigNow(reason)
        return
      }
      const rt = typeof ctx.getSchedulerRuntime === 'function' ? ctx.getSchedulerRuntime() : ctx.schedulerRuntime
      rt?.invalidateGeminiEnvsCache?.()
      await rt?.syncConfigNow?.(reason)
      await rt?.pushTelemetryNow?.()
    },
    panelUsers: ctx.panelUsers || null,
    requestLog: ctx.requestLog || null,
    getRoutingConfig: () => ctx.routingConfig || {},
    afoBackendModeStore,
    supplierTagStore,
    geminiMockStore,
    slotRegistry,
    lifecycleTracker,
    deadSlotReaper: ctx.deadSlotReaper || null,
    ...(typeof ctx.callGeminiHost === 'function' ? { callHost: ctx.callGeminiHost } : {}),
    billingReady: Boolean(ctx.requestLog),
    projectRoot: ctx.cfg?.paths?.project || undefined,
    publicBaseUrl: ctx.cfg?.base_url || null,
    testChatLoopback: () =>
      ctx.cfg?.api_key
        ? {
            baseUrl: resolveSelfLoopbackBaseUrl(ctx.cfg),
            apiKey: ctx.cfg.api_key,
          }
        : null,
  })
  // A checkout can change under a live Node process; report its boot version.
  const runningVersion = readLocalVersion(ctx.cfg?.paths?.project)
  const kernelInstallJobs = new Map()
  const pruneKernelInstallJobs = () => {
    const now = Date.now()
    for (const [id, job] of kernelInstallJobs) {
      if (job.expiresAt <= now) kernelInstallJobs.delete(id)
    }
  }
  const hostUnsupported = (res, vm, cap) => {
    if (slotHost(vm).supports(cap)) return false
    json(res, 409, {
      ok: false,
      error: { code: 'remote_unsupported', message: '集群节点上的虚拟机暂不支持此操作' },
    })
    return true
  }
  const readRawBody = (...args) => (ctx.readRawBody || defaultReadRawBody)(...args)
  const refreshCluster = ctx.refreshClusterSlotPayloads || refreshClusterSlotPayloads
  const requireAuthAsync = async (...args) =>
    typeof ctx.requireAuthAsync === 'function' ? ctx.requireAuthAsync(...args) : ctx.requireAuth(...args)
  const cfg = ctx.cfg
  const isShopCurrentAdmin = (req) => {
    const record = ctx.panelUsers.getByUsername(req.panelUser)
    if (record) return record.enabled && record.role === 'admin' && req.panelBuyerOwner === `panel:${record.id}`
    return req.panelBuyerOwner === `configured-admin:${req.panelUser}`
  }
  const handleCragShop =
    ctx.handleCragShop ??
    createCragShopHandler({
      getDb: ctx.getDb,
      subscription: ctx.cragSubscription,
      isCurrentAdmin: isShopCurrentAdmin,
      dataDir: cfg?.paths?.data,
      publicBaseUrl: cfg?.base_url,
      json,
      readRawBody,
    })
  const handleGeminiCragShop =
    ctx.handleGeminiCragShop ??
    createGeminiCragShopHandler({
      getDb: ctx.getDb,
      subscription: ctx.geminiCragSubscription,
      isCurrentAdmin: isShopCurrentAdmin,
      dataDir: cfg?.paths?.data,
      publicBaseUrl: cfg?.base_url,
      json,
      readRawBody,
    })
  const handleCragSubscription = createCragSubscriptionHandler({
    subscription: ctx.cragSubscription,
    getVm: (id) => (isValidVmId(id) ? getVm(cfg.paths.project, id) : null),
    publicBaseUrl: cfg?.base_url,
    json,
    readRawBody,
  })
  const handleArtifactDownload = createArtifactDownloadHandler({
    projectRoot: cfg?.paths?.project,
    subscriptions: { crag: ctx.cragSubscription, craggemini: ctx.geminiCragSubscription },
    publicBaseUrl: cfg?.base_url,
    json,
    readBody,
    fetchImpl: ctx.fetchImpl,
  })
  const resolveSchedulerRuntime = () => {
    if (typeof ctx.getSchedulerRuntime === 'function') return ctx.getSchedulerRuntime()
    return typeof ctx.schedulerRuntime === 'function' ? ctx.schedulerRuntime() : ctx.schedulerRuntime || null
  }
  const resolveDailySessionGate = () => {
    if (typeof ctx.getDailySessionGate === 'function') return ctx.getDailySessionGate()
    return typeof ctx.dailySessionGate === 'function' ? ctx.dailySessionGate() : ctx.dailySessionGate || null
  }
  const notifySchedulerConfigChanged = (reason) => {
    const rt = resolveSchedulerRuntime()
    if (!rt || typeof rt.syncConfigNow !== 'function') return
    void rt.syncConfigNow(reason).catch(() => {})
  }
  const notifySchedulerTelemetry = () => {
    const rt = resolveSchedulerRuntime()
    if (!rt || typeof rt.pushTelemetryNow !== 'function') return
    void rt.pushTelemetryNow().catch(() => {})
  }
  const handleSchedulerPools = createSchedulerPoolsHandler({
    getDb: () => apiKeyStore?.db || ctx.getDb?.() || getDb(),
    getRouting: () => ctx.routingConfig || {},
    cfg,
    apiKeyStore: ctx.apiKeyStore,
    apiEndpointStore: ctx.apiEndpointStore,
    accountQuota: ctx.accountQuota,
    poolScheduler: () => ctx.poolScheduler,
    geminiScheduler: () => ctx.geminiScheduler,
    geminiSlotPrefs: ctx.geminiSlotPrefs || null,
    geminiOwnersRepo: ctx.geminiOwnersRepo || null,
    slotRegistry,
    schedulerRuntime: resolveSchedulerRuntime,
    writeSSEHeaders: ctx.writeSSEHeaders || null,
    json,
    sendCachedJson,
    readBody,
  })
  const routingConfigPath = ctx.routingConfigPath
  const stickyRouter = ctx.stickyRouter
  const accountQuota = ctx.accountQuota
  // Quota windows reach the panel over the pool stream; the list only needs a background refresh.
  const quotaFeed = createQuotaFeed(() => getCacheRuntime()?.dashboard?.markNamespaceStale?.('panel-vms'))
  // `onWindowUpdate` is a single-slot callback assignment, not an event subscription: the last
  // `createPanelHandler` to run wins. Production builds exactly one handler (`src/server.mjs`),
  // so this stays a 1:1 binding; tests that build several handlers share one store and therefore
  // only ever feed the newest handler's `quotaFeed`. Turn these into `on(...)` subscriptions before
  // any second production handler is introduced, or the earlier one goes silently deaf.
  if (accountQuota) {
    accountQuota.onWindowUpdate = (acc) => {
      const id = acc?.vm_id
      if (!id) return
      quotaFeed.update(id, () => {
        const vm = getVm(cfg.paths.project, id)
        if (!vm || isCodexVm(vm)) return null
        const current = panel.findAccount(accountQuota, vm)
        const uuid = vm.account_uuid || vm.claude?.account_uuid
        if (!current || (uuid && uuid !== current.account_id)) return null
        return { quota: panel.quotaFromAccount(current, accountQuota.config) }
      })
    }
  }
  if (ctx.codexRuntimeStore) {
    ctx.codexRuntimeStore.onWindowUpdate = (id, read) => quotaFeed.update(id, read)
  }
  const proxyPool = ctx.proxyPool
  const apiKeyStore = ctx.apiKeyStore
  const apiEndpointStore = ctx.apiEndpointStore
  const apiScheduler = ctx.apiScheduler
  const panelUsers = ctx.panelUsers
  const requestLog = ctx.requestLog
  const vmTestSchedule = ctx.vmTestSchedule
  const checkSlotEgress = ctx.slotEgressFollowsProxy || slotEgressFollowsProxy
  const listSlotsOnEgress = ctx.slotsStillOnEgress || slotsStillOnEgress
  const teardownProxyEgress = ctx.stopProxyEgress || stopProxyEgress
  const backupService = ctx.backupService
  const stats = ctx.stats
  const persistRoutingPatch = (...args) => ctx.persistRoutingPatch(...args)
  const applyVmConcurrency = (...args) => ctx.applyVmConcurrency(...args)
  // Keep the last result per VM so slow SSH cutovers outlive an HTTP request.
  const kernelSwitchJobs = new Map()
  const kernelSwitchWatchdog = {
    ownerKeyedHolds: ctx.kernelWatchdog?.ownerKeyedHolds === true,
    isHeld: (id) => ctx.kernelWatchdog?.isHeld?.(id) === true,
    hold: (id, owner) => ctx.kernelWatchdog?.hold?.(id, owner),
    release(id, owner) {
      if (
        ctx.kernelWatchdog?.ownerKeyedHolds === true ||
        !hasKernelInstallSafetyHold(cfg.paths.project, id, ctx.kernelWatchdog)
      ) {
        ctx.kernelWatchdog?.release?.(id, owner)
      }
    },
  }
  const applyVmRpm = (...args) => ctx.applyVmRpm(...args)
  const applyVmSessionSlots = (...args) => ctx.applyVmSessionSlots(...args)
  const inheritVmScheduling = (...args) => ctx.inheritVmScheduling(...args)
  const applyVmQuotaOverride = (...args) => ctx.applyVmQuotaOverride(...args)
  const initPoolRuntime = (...args) => ctx.initPoolRuntime(...args)
  const poolSchedulerConfig = (...args) => ctx.poolSchedulerConfig(...args)
  const commitImportedOauth = (...args) => ctx.commitImportedOauth(...args)
  const requireSlotProxy = (...args) => ctx.requireSlotProxy(...args)
  const officialCcStatsHandler = (...args) => ctx.officialCcStatsHandler(...args)
  const refreshWorkerCredentialForVm = (...args) => ctx.refreshWorkerCredentialForVm(...args)
  const fetchWorkerModels = (...args) => ctx.fetchWorkerModels(...args)
  /**
   * A worker reload finished: lift its maintenance hold. `by` names the operator
   * action that caused the reload; only that may also clear 不可调度.
   */
  function restoreSchedulableIfReady(vmId, { by = null } = {}) {
    clearScheduleHold(cfg.paths.project, vmId, HOLD_MAINTENANCE)
    const vm = getVm(cfg.paths.project, vmId)
    if (!vmHasSchedulableCredential(vm, cfg.paths.project)) {
      markUnschedulable(cfg.paths.project, vmId, 'no_credential')
      return
    }
    if (by) clearUnschedulable(cfg.paths.project, vmId, { by })
  }

  function fillTimezoneFromExit(id) {
    return fillVmTimezoneFromExit(cfg.paths.project, proxyPool, id)
  }

  /**
   * Geo-probe through the slot's real exit: its bound SOCKS5, or the local row
   * of the VPS that runs it (control plane, or the node's own route). A local
   * probe refreshes that row's geo, so the pool page shows the same answer.
   */
  async function probeVmExitGeo(vm) {
    const proxy = vm?.proxy || null
    if (!hasBoundExit(proxy)) return { ok: false, code: 'proxy_required', error: '槽位未绑定出口' }
    const blocked = proxyBlockedReason(proxy)
    if (blocked) return { ok: false, code: blocked, error: blocked }
    if (!isLocalEgressProxy(proxy)) {
      const url = boundProxyUrl(proxy)
      if (!url) return { ok: false, code: 'proxy_url_missing', error: 'bound proxy has no URL' }
      const r = await proxyPool.geoLookup(url, { timeoutMs: proxyPool.state?.config?.geo_timeout_ms })
      if (!r?.ok) return { ok: false, code: 'geo_lookup_failed', error: String(r?.error || 'geo lookup failed') }
      return { ok: true, via: 'socks5', proxy_id: proxy.id || null, geo: r.geo }
    }
    const host = slotHost(vm)
    const via = host.nodeId ? 'node' : 'local'
    if (!host.nodeId) {
      // A control-plane Codex slot leaves through the deployment proxy, not the host route.
      let hostUrl = ''
      try {
        hostUrl = host.localExitProxyUrl(vm) || ''
      } catch {}
      if (hostUrl) {
        const r = await proxyPool.geoLookup(hostUrl, { timeoutMs: proxyPool.state?.config?.geo_timeout_ms })
        if (!r?.ok) return { ok: false, code: 'geo_lookup_failed', error: String(r?.error || 'geo lookup failed') }
        return { ok: true, via: 'deploy_proxy', node_id: null, proxy_id: proxy.id || null, geo: r.geo }
      }
    }
    const rowId = localEgressIdForNode(host.nodeId)
    if (proxyPool.getProxyByIdWithAuth(rowId)) {
      const r = await proxyPool.detectGeo(rowId, { force: true })
      if (!r?.ok) return { ok: false, code: 'geo_lookup_failed', error: String(r?.error || 'geo lookup failed') }
      return { ok: true, via, node_id: host.nodeId || null, proxy_id: rowId, geo: r.geo }
    }
    // Local egress never seeded as a row: look up over the host's route directly.
    let url
    try {
      url = host.localExitProxyUrl(vm)
    } catch (err) {
      return { ok: false, code: err?.code || 'node_egress_unavailable', error: String(err?.message || err) }
    }
    const r = await proxyPool.exitGeo(host.nodeId ? `node:${host.nodeId}` : 'local', url, { detect: true, force: true })
    if (!r?.ok) return { ok: false, code: 'geo_lookup_failed', error: String(r?.error || 'geo lookup failed') }
    return { ok: true, via, node_id: host.nodeId || null, proxy_id: proxy.id || null, geo: r.geo }
  }

  async function bringUpImportedVm(id, { bindSubscription = false } = {}) {
    let vm = getVm(cfg.paths.project, id)
    let startError = null
    if (!vm) return { start_error: 'vm not found', official_cc_bootstrap: null, probe: null }
    if (!hasBoundExit(vm.proxy)) {
      startError = 'no_exit'
    } else {
      const boot = await (ctx.startSlotReady || startSlotReady)(vm, cfg.paths.project, {
        routing: ctx.routingConfig,
        bindSubscription,
      })
      vm = getVm(cfg.paths.project, id) || vm
      if (!boot?.ok) {
        startError = boot?.error || boot?.reason || 'runtime start failed'
        const deferredCrag =
          resolveKernelDataplane(vm, ctx.routingConfig) === 'crag' &&
          (/^license_/.test(boot?.code || '') ||
            ['slot_limit_reached', 'crag_subscription_unavailable', 'crag_subscription_authority_unavailable'].includes(
              boot?.code || '',
            ))
        if (deferredCrag) {
          vm = patchVmRecord(cfg.paths.project, id, { status: 'stopped' }) || vm
        } else {
          vm =
            (patchVmRecord(cfg.paths.project, id, { status: 'error' }),
            markUnschedulable(cfg.paths.project, id, 'runtime_start_failed', {
              message: String(startError).slice(0, 240),
            }),
            getVm(cfg.paths.project, id)) || vm
        }
      } else {
        vm = patchVmRecord(cfg.paths.project, id, { status: 'running' }) || vm
      }
    }
    vm = getVm(cfg.paths.project, id) || vm
    let bootstrap
    if (startError) bootstrap = { scheduled: false, reason: startError === 'no_exit' ? 'no_exit' : 'start_failed' }
    else if (isCodexVm(vm)) bootstrap = { scheduled: false, reason: 'gpt_slot' }
    else if (!vmHasClaudeCredential(vm)) bootstrap = { scheduled: false, reason: 'no_credential' }
    else if (!canOfficialCc(credentialModeOfVm(vm))) {
      bootstrap = { scheduled: false, reason: 'credential_mode_unsupported' }
    } else {
      bootstrap = scheduleOfficialCcBootstrap({
        vmId: id,
        projectRoot: cfg.paths.project,
        vm,
        force: true,
        manual: true,
        collectIdentity: collectSlotIdentity,
        onStats: officialCcStatsHandler(id, vm.claude?.account_uuid),
        routingFile: routingConfigPath,
        config: ctx.routingConfig?.official_cc,
        credentialMode: credentialModeOfVm(vm),
      })
    }
    const probed = await panel.buildProbeOne({
      cfg,
      accountQuota,
      id,
      routingConfig: ctx.routingConfig,
      slotRegistry,
      lifecycleTracker,
      applyVmConcurrency,
      applyVmRpm,
    })
    const probe = probed?.status
      ? { ok: false, error: probed.body?.error?.message || probed.body?.error?.code || 'probe_failed' }
      : { ok: probed?.data?.ok !== false, source: probed?.data?.source || null }
    return { start_error: startError, official_cc_bootstrap: bootstrap, probe }
  }

  async function handleVmTestSchedule(req, res, id) {
    if (!isValidVmId(id)) {
      return json(res, 400, { ok: false, error: { code: 'invalid_vm_id', message: 'invalid vm id' } })
    }
    if (!getVm(cfg.paths.project, id)) {
      return json(res, 404, { ok: false, error: { code: 'vm_not_found', message: 'vm not found' } })
    }
    if (req.method === 'GET') {
      return json(res, 200, panel.ok({ schedule: vmTestSchedule.get(id) }))
    }
    if (req.method === 'DELETE') {
      vmTestSchedule.remove(id)
      return json(res, 200, panel.ok({ schedule: null }))
    }
    let body
    try {
      body = await readBody(req, 64 * 1024)
    } catch (error) {
      return json(res, 400, {
        ok: false,
        error: { code: 'invalid_request', message: String(error?.message || 'invalid JSON body') },
      })
    }
    try {
      return json(res, 200, panel.ok({ schedule: vmTestSchedule.save(id, body) }))
    } catch (error) {
      const typed = error instanceof VmTestScheduleError
      return json(res, typed ? error.status : 500, {
        ok: false,
        error: {
          code: error?.code || 'test_schedule_save_failed',
          message: String(error?.message || error),
        },
      })
    }
  }

  async function handleVmTestScheduleDefault(req, res) {
    if (req.method === 'GET') {
      return json(res, 200, panel.ok({ schedule: vmTestSchedule.getDefaultTemplate() }))
    }
    let body
    try {
      body = await readBody(req, 16 * 1024)
    } catch (error) {
      return json(res, 400, {
        ok: false,
        error: { code: 'invalid_request', message: String(error?.message || 'invalid JSON body') },
      })
    }
    try {
      if (body == null || body.schedule == null) {
        vmTestSchedule.clearDefaultTemplate()
        return json(res, 200, panel.ok({ schedule: null }))
      }
      return json(res, 200, panel.ok({ schedule: vmTestSchedule.saveDefaultTemplate(body.schedule) }))
    } catch (error) {
      const typed = error instanceof VmTestScheduleError
      return json(res, typed ? error.status : 500, {
        ok: false,
        error: {
          code: error?.code || 'test_schedule_default_failed',
          message: String(error?.message || error),
        },
      })
    }
  }

  async function handleVmTestScheduleSync(req, res) {
    let body
    try {
      body = await readBody(req, 256 * 1024)
    } catch (error) {
      return json(res, 400, {
        ok: false,
        error: { code: 'invalid_request', message: String(error?.message || 'invalid JSON body') },
      })
    }
    const ident = panelIdentity(req)
    let vmIds = body?.vm_ids
    if (body?.scope === 'all' && ident.role === 'user') {
      const ownerId = normalizeOwnerId(req.panelUserId)
      vmIds = ownerId
        ? listVms(cfg.paths.project)
            .filter((vm) => vmOwnerId(vm) === ownerId)
            .map((vm) => vm.id)
        : []
      body = { ...body, scope: 'ids', vm_ids: vmIds }
    } else if (body?.scope === 'ids' && ident.role === 'user') {
      const ownerId = normalizeOwnerId(req.panelUserId)
      vmIds = ownerId
        ? (Array.isArray(body.vm_ids) ? body.vm_ids : [])
            .map((id) => String(id || '').trim())
            .filter((id) => {
              const vm = getVm(cfg.paths.project, id)
              return vm && vmOwnerId(vm) === ownerId
            })
        : []
      body = { ...body, vm_ids: vmIds }
    }
    try {
      const result = vmTestSchedule.syncSchedules({
        scope: body?.scope,
        vmIds: body?.vm_ids,
        schedule: body?.schedule,
        test: body?.test ?? null,
      })
      return json(res, 200, panel.ok(result))
    } catch (error) {
      const typed = error instanceof VmTestScheduleError
      return json(res, typed ? error.status : 500, {
        ok: false,
        error: {
          code: error?.code || 'test_schedule_sync_failed',
          message: String(error?.message || error),
        },
      })
    }
  }

  function normalizePanelApiKeyInput(body = {}, req) {
    const normalized = { ...body }
    normalized.user_id = req.apiKeyKind === 'master' ? null : normalizeOwnerId(req.panelUserId)
    if (panelIdentity(req).role !== 'admin') {
      delete normalized.group_id
      delete normalized.vm_pool_id
      delete normalized.api_endpoint_id
      delete normalized.permission_tier
      delete normalized.owner_id
      delete normalized.allowed_endpoints
      delete normalized.allowed_gemini_envs
      // Risk trust boundary: only admins may stop a key's inbound device id from feeding device bans.
      delete normalized.device_id_trust
    }
    const hasRequestQuota = Object.prototype.hasOwnProperty.call(body, 'quota_requests')
    const hasLegacyQuota = Object.prototype.hasOwnProperty.call(body, 'quota')
    const hasUsdQuota = Object.prototype.hasOwnProperty.call(body, 'quota_usd')
    delete normalized.quota
    delete normalized.quota_usd
    if (hasRequestQuota || hasLegacyQuota) {
      normalized.quota_requests = hasRequestQuota ? body.quota_requests : body.quota
    }
    if (hasUsdQuota) normalized.quota = body.quota_usd
    return normalized
  }

  function isApiCategory(value) {
    return (
      String(value || '')
        .trim()
        .toLowerCase() === 'api'
    )
  }

  function isMixedOrApiCategory(value) {
    const v = String(value || '')
      .trim()
      .toLowerCase()
    return v === 'api' || v === 'all'
  }

  function validateKeyEndpoint(value, allowsEndpoint, previous = null) {
    if (value == null) return null
    if (typeof value !== 'string' || !value.trim() || !allowsEndpoint) {
      throw Object.assign(new Error('请选择有效的 API 渠道'), { code: 'invalid_api_endpoint_id' })
    }
    const id = value.trim()
    if (id !== previous) {
      const endpoint = apiEndpointStore.getRaw(id)
      if (!endpoint || endpoint.disabled) {
        throw Object.assign(new Error('所选 API 渠道不存在或已停用'), { code: 'api_endpoint_unavailable' })
      }
    }
    return id
  }

  /** Slots a key may be scoped to; a tenant's foreign slots read as missing. */
  function keyScopeVms(req) {
    const ident = panelIdentity(req)
    return filterVmsForPanel(listVms(cfg.paths.project), { role: ident.role, userId: req.panelUserId })
  }

  function rulesFile() {
    return resolveProjectConfigFile('intercept-rules.json', cfg?.paths?.project || cfg?.paths?.root)
  }

  function reloadRules() {
    try {
      const data = JSON.parse(fs.readFileSync(rulesFile(), 'utf8'))
      cfg.intercept.rules = Array.isArray(data) ? data : data.rules || []
    } catch {
      cfg.intercept.rules = []
    }
    return cfg.intercept.rules
  }

  function distillFile() {
    const base = cfg?.paths?.project || cfg?.paths?.root
    return base ? resolveProjectConfigFile('distill-rules.json', base) : null
  }

  async function reloadDistill() {
    const file = distillFile()
    cfg.distill = await loadDistillRulesFromSettings(resolvePanelDb(), null, file ? { file } : {})
    return cfg.distill
  }

  async function refusalGuardSnapshotAsync({ bypassSettings = false } = {}) {
    const db = resolvePanelDb()
    const repo = new RefusalGuardsRepo(db)
    const devices = new RefusalDeviceBlocksRepo(db)
    const sessions = new RefusalSessionBlocksRepo(db)
    const nowIso = new Date().toISOString()
    const policyOpts = bypassSettings ? { db, cache: { client: { enabled: false } } } : { db }
    const [policy, count, items, deviceCount, deviceList, sessionCount, sessionList] = await Promise.all([
      readRuntimeRefusalPolicyAsync(null, policyOpts),
      repo.countAsync(nowIso),
      repo.listAsync(200, nowIso),
      devices.countAsync(nowIso),
      devices.listAsync(200, nowIso),
      sessions.countAsync(),
      sessions.listAsync(200),
    ])
    return {
      ...policy,
      session_block_copy_presets: SESSION_BLOCK_COPY_PRESETS,
      session_block_copy_scenarios: SESSION_BLOCK_COPY_SCENARIOS,
      count,
      items,
      device_count: deviceCount,
      devices: deviceList,
      session_count: sessionCount,
      sessions: sessionList,
    }
  }

  /**
   * Account scope chips for the risk page: one entry per live platform+plan,
   * plus any selected pair that currently has no slot.
   */
  async function jevScopeInventory(selectedKeys = []) {
    let vms = []
    try {
      vms = listVms(cfg.paths.project)
    } catch {
      vms = []
    }
    let geminiEnvs =
      typeof ctx.geminiScheduler?.listEnvironments === 'function' ? ctx.geminiScheduler.listEnvironments() : []
    if ((!Array.isArray(geminiEnvs) || geminiEnvs.length === 0) && typeof ctx.geminiScheduler?.catalog === 'function') {
      const cat = await ctx.geminiScheduler.catalog({ includeUnschedulable: true }).catch(() => null)
      if (Array.isArray(cat?.accounts)) geminiEnvs = cat.accounts
    }
    // One snapshot for every slot in the inventory: the risk page only reads each
    // slot's quota, and resolving them one at a time re-read the account table
    // once per slot (#1043).
    const accountSnap = panel.readAccountSnapshot(accountQuota)
    const inventory = buildScopeInventory(
      vms.map((vm) => ({ ...vm, quota: panel.findAccount(accountQuota, vm, accountSnap)?.unified || null })),
      selectedKeys,
      Array.isArray(geminiEnvs) ? geminiEnvs : [],
    )
    return inventory
  }

  function withJevEndpointStatus(config) {
    const keys = (config.endpoints || []).flatMap((endpoint) => endpoint.keys || [])
    if (!keys.length) return config
    try {
      const rows = new JevUsageRepo().configuredKeyStatuses(keys)
      const byFp = new Map(rows.map((row) => [row.key_fingerprint, row]))
      return {
        ...config,
        endpoints: config.endpoints.map((endpoint) => ({
          ...endpoint,
          keys: endpoint.keys.map((key) => {
            const row = byFp.get(key.key_fingerprint)
            return {
              ...key,
              status: row?.status || key.status,
              last_http_status: row?.last_http_status ?? key.last_http_status ?? null,
            }
          }),
        })),
      }
    } catch {
      return config
    }
  }

  async function jevInterceptSnapshot() {
    let config
    try {
      const settings = new SettingsRepo()
      config = publicJevConfig(readJevConfig((key, fallback) => settings.get(key, fallback)))
    } catch {
      config = publicJevConfig(null)
    }
    return {
      ...withJevEndpointStatus(config),
      account_scope: await jevScopeInventory(config.account_platform_plans),
    }
  }

  function deactivateVmSlot(id) {
    if (getActiveVmId(cfg.paths.project) === id) {
      clearActiveVmFromDb()
      clearActiveVm(cfg.paths.project)
      reloadActiveVm(cfg)
    }
    return { ok: true, active_vm: getActiveVmId(cfg.paths.project) }
  }

  function activateVmSlot(id) {
    setActiveVm(cfg.paths.project, id)
    reloadActiveVm(cfg)
    const vm = getVm(cfg.paths.project, id)
    accountQuota.ensure({
      account_id: vm?.account_uuid || vm?.claude?.account_uuid || id,
      vm_id: id,
      email: vm?.email || vm?.codex?.email || vm?.claude?.email || null,
      type: normalizeCredentialMode(vm?.claude?.mode),
      max_concurrency: vm?.policy?.maxConcurrency || 2,
      max_rpm: vm?.policy?.maxRpm ?? 0,
    })
    return {
      ok: true,
      active_vm: id,
      runtime: GATEWAY_CAPABILITIES.runtime,
      kernel: GATEWAY_CAPABILITIES.kernel,
    }
  }

  function workerExecForVm(id) {
    const vm = getVm(cfg.paths.project, id)
    if (!vm) return null
    return {
      vmId: id,
      accountId: vm.claude?.account_uuid || id,
      vm,
      homeDir: path.join(cfg.paths.project, 'vms', id, 'cli-home'),
      vmPath: path.join(cfg.paths.project, 'vms', `${id}.json`),
    }
  }

  async function panelKernelHealth({ id }) {
    const exec = workerExecForVm(id)
    const vm = exec?.vm || getVm(cfg.paths.project, id)
    if (!exec || !vm) {
      const missing = { reachable: false, status: null, error_code: 'vm_not_found' }
      return { rust: missing }
    }
    if (isCodexVm(vm)) {
      const { mode, sharedInfo, target } = resolveSharedCodexKernelTarget({
        projectRoot: cfg.paths.project,
        getMode: ctx.codexKernelOps?.getCodexKernelMode,
        getInfo: ctx.codexKernelOps?.getSharedCodexKernelInfo,
      })
      if (mode === 'shared' && target) {
        const [health, accountHealth] = await Promise.all([
          (ctx.codexKernelOps?.healthCodexKernel || healthCodexKernel)(target, { timeoutMs: 600 }).catch(() => null),
          (ctx.codexKernelOps?.getSharedCodexAccountHealth || getSharedCodexAccountHealth)(target, id, {
            timeoutMs: 600,
          }).catch(() => null),
        ])
        if (health?.ok || sharedInfo?.running) {
          return {
            codex: {
              ...toPublicKernelHealth(health || { ok: false, error_code: 'unreachable' }, 'codex'),
              mode: 'shared',
              abi: sharedInfo?.abi ?? health?.abi ?? 2,
              registry_state: health?.registry_state ?? sharedInfo?.registryState ?? null,
              proxy_ok: accountHealth?.proxy_ok ?? health?.proxy_ok ?? null,
              accounts: health?.accounts ?? sharedInfo?.accountsCount ?? null,
              account_health:
                accountHealth && (accountHealth.status === 200 || accountHealth.ref || accountHealth.ok)
                  ? accountHealth
                  : null,
              vm_id: id,
            },
          }
        }
      }
      const health = await codexKernelHealth(exec, { timeoutMs: 600 })
      return {
        codex: {
          ...toPublicKernelHealth(health, 'codex'),
          mode: mode === 'shared' && sharedInfo?.abi === 2 ? 'shared' : 'per-slot',
          abi: health?.abi ?? 1,
          registry_state: health?.registry_state ?? null,
          proxy_ok: health?.proxy_ok ?? null,
          accounts: health?.accounts ?? null,
          account_health: null,
          vm_id: health?.vm_id || id,
        },
      }
    }
    const rust = await rustKernelHealth(exec, { timeoutMs: 600 })
    return {
      rust: toPublicKernelHealth(rust, 'rust'),
    }
  }

  function vmWithSlotPolicyPatch(vm, patch) {
    const desired = structuredClone(vm)
    if (Object.prototype.hasOwnProperty.call(patch, 'inference_engine')) {
      if (patch.inference_engine) desired.inference_engine = patch.inference_engine
      else delete desired.inference_engine
    }
    if (Object.prototype.hasOwnProperty.call(patch, 'persona_preset')) {
      if (patch.persona_preset) desired.persona_preset = patch.persona_preset
      else delete desired.persona_preset
    }
    if (Object.prototype.hasOwnProperty.call(patch, 'prompt_mask_override')) {
      if (patch.prompt_mask_override) desired.prompt_mask_override = patch.prompt_mask_override
      else delete desired.prompt_mask_override
    }
    if (Object.prototype.hasOwnProperty.call(patch, 'dataplane')) {
      if (patch.dataplane) desired.dataplane = patch.dataplane
      else delete desired.dataplane
    }
    if (Object.prototype.hasOwnProperty.call(patch, 'crag_kernel_version')) {
      if (patch.crag_kernel_version) desired.crag_kernel_version = patch.crag_kernel_version
      else delete desired.crag_kernel_version
    }
    return desired
  }

  function applySlotPolicyWithRuntime(id, patch, options = {}) {
    return withVmLock(path.join(cfg.paths.project, 'vms', `${id}.json`), () =>
      applySlotPolicyWithRuntimeLocked(id, patch, options),
    )
  }

  async function projectKvmCragSwitchLicense(current, desired, previousRouting, nextRouting) {
    if (!isKvmRuntime(desired) || resolveKernelDataplane(desired, nextRouting) !== 'crag') return
    if (
      resolveKernelDataplane(current, previousRouting) === 'crag' &&
      resolveCragKernelVersion(current, previousRouting) === resolveCragKernelVersion(desired, nextRouting)
    )
      return
    try {
      const project = ctx.kernelPolicyOps?.projectCragUniversalVm || projectCragUniversalVm
      const projected = await project(cfg.paths.project, desired)
      if (!projected?.ok) throw new Error(projected?.error || 'CRAG license projection failed')
    } catch (cause) {
      const error = new Error(`CRAG 授权同步失败：${String(cause?.message || cause).slice(0, 200)}`)
      error.code = 'crag_license_projection_failed'
      throw error
    }
  }

  // PATCH already owns the full record lock, including its other metadata/config writes.
  async function applySlotPolicyWithRuntimeLocked(
    id,
    patch,
    {
      maintenance = false,
      previousRouting = structuredClone(ctx.routingConfig),
      cragLicenseProjected = false,
      releaseBinding = Object.hasOwn(patch, 'dataplane'),
      bindSubscription = false,
    } = {},
  ) {
    const current = getVm(cfg.paths.project, id)
    if (!current) return { ok: false, id, code: 'vm_not_found', error: 'vm not found' }
    const desired = vmWithSlotPolicyPatch(current, patch)
    const previousEngine = resolveInferenceEngine(current, previousRouting)
    const targetEngine = resolveInferenceEngine(desired, ctx.routingConfig)
    const previousDataplane = resolveKernelDataplane(current, previousRouting)
    const targetDataplane = resolveKernelDataplane(desired, ctx.routingConfig)
    const previousVersion = resolveCragKernelVersion(current, previousRouting)
    const targetVersion = resolveCragKernelVersion(desired, ctx.routingConfig)
    const dataplaneChanged = previousDataplane !== targetDataplane
    const versionChanged =
      previousVersion !== targetVersion && (previousDataplane === 'crag' || targetDataplane === 'crag')
    const retryFailedRuntime =
      current.unschedulable?.reason === 'runtime_start_failed' &&
      (releaseBinding || Object.hasOwn(patch, 'crag_kernel_version'))
    const kernelSwitch = dataplaneChanged || versionChanged || retryFailedRuntime
    const releaseRequested =
      releaseBinding &&
      targetDataplane !== 'crag' &&
      !isCodexVm(desired) &&
      typeof ctx.cragSubscription?.releaseStoppedBinding === 'function'
    if (!isCodexVm(desired) && isCragDebian13Kernel(desired.kernel) && targetDataplane !== 'crag') {
      return {
        ok: false,
        id,
        code: 'crag_debian13_crag_only',
        error: 'crag-debian13 槽位仅支持 CRAG 推理数据面，不能切换为 cli-node/wrap',
      }
    }
    if (kernelSwitch && targetDataplane === 'crag' && targetVersion === 'v2') {
      if (isNativeNodeVm(desired)) {
        return { ok: false, id, code: 'native_crag_unsupported', error: 'crag 数据面暂不支持 macOS 原生节点' }
      }
    }
    if ((kernelSwitch || releaseRequested) && current.status === 'running' && !maintenance) {
      return withSlotMaintenance({
        projectRoot: cfg.paths.project,
        id,
        watchdog: kernelSwitchWatchdog,
        poolScheduler: ctx.poolScheduler,
        operation: () =>
          applySlotPolicyWithRuntimeLocked(id, patch, {
            maintenance: true,
            previousRouting,
            cragLicenseProjected,
            releaseBinding,
            bindSubscription,
          }),
      })
    }
    if (!cragLicenseProjected) {
      try {
        await projectKvmCragSwitchLicense(current, desired, previousRouting, ctx.routingConfig)
      } catch (error) {
        return { ok: false, id, code: error.code, error: error.message }
      }
    }
    if (kernelSwitch && !isCodexVm(desired)) {
      try {
        const initialize = ctx.kernelPolicyOps?.initializeSlotSeedFiles || initializeSlotSeedFiles
        await initialize(cfg.paths.project, desired, slotHost(desired), { routing: ctx.routingConfig })
      } catch {
        return { ok: false, id, code: 'kernel_seed_failed', error: 'Claude Code 初始化配置生成或发布失败' }
      }
    }
    const restartFailed = (result) => {
      markUnschedulable(cfg.paths.project, id, 'runtime_start_failed', { code: result.code })
      return result
    }
    let switched = null
    if (Object.prototype.hasOwnProperty.call(patch, 'inference_engine') && previousEngine !== targetEngine) {
      switched = await switchSlotInferenceEngine(desired, cfg.paths.project, targetEngine)
      if (!switched.ok) {
        return { ok: false, id, code: switched.code || 'engine_switch_failed', error: switched.error, switch: switched }
      }
    }
    let stoppedForRelease = false
    let bindingRelease
    try {
      let saved = persistSlotEnginePolicy(cfg.paths.project, id, patch)
      if (!saved) return { ok: false, id, code: 'vm_not_found', error: 'vm not found' }
      if (releaseRequested) {
        try {
          bindingRelease = await ctx.cragSubscription.releaseStoppedBinding(saved, {
            stop: async () => {
              const halt = await (ctx.kernelPolicyOps?.stopSlot || stopSlot)(saved)
              if (!halt?.ok) return halt
              stoppedForRelease = true
              try {
                saved = patchVmRecord(cfg.paths.project, id, (record) => {
                  record.status = 'stopped'
                  record.runtime = { ...record.runtime, ...halt.runtime, stopped: true, pid: null, ip: null }
                })
              } catch {
                if (current.status === 'running')
                  retainKernelInstallSafetyHold(cfg.paths.project, id, ctx.kernelWatchdog)
                throw Object.assign(new Error('Stopped slot state could not be persisted'), {
                  code: 'kernel_stop_persist_failed',
                })
              }
              if (!saved) throw Object.assign(new Error('vm not found'), { code: 'vm_not_found' })
              return halt
            },
          })
        } catch (error) {
          return restartFailed({
            ok: false,
            id,
            stopped: stoppedForRelease,
            code: error.code || 'crag_subscription_release_failed',
            error:
              error.code === 'kernel_stop_persist_failed'
                ? '虚拟机已停止，但停止状态写入失败；自动恢复保持暂停，请修复记录权限后重试或手动启动。'
                : 'CRAG 订阅绑定未能完成释放，请同步订阅状态后重试。',
          })
        }
      }
      if (!isCodexVm(saved) && (Object.prototype.hasOwnProperty.call(patch, 'persona_preset') || kernelSwitch)) {
        if (kernelSwitch) {
          // KVM also refreshes its preinstalled CRAG package here. Release with the
          // old package's verified public key before that package can be replaced.
          const laid = materializeSlotDataplane(cfg.paths.project, saved, targetDataplane || 'wrap', {
            routing: ctx.routingConfig,
          })
          if (!laid.ok) {
            if (!stoppedForRelease && !bindingRelease?.released) {
              persistSlotEnginePolicy(cfg.paths.project, id, {
                dataplane: current.dataplane || '',
                crag_kernel_version: current.crag_kernel_version || '',
              })
            }
            const failed = {
              ok: false,
              id,
              stopped: stoppedForRelease,
              code: laid.code || 'dataplane_materialize_failed',
              error: laid.error,
            }
            return stoppedForRelease ? restartFailed(failed) : failed
          }
        }
        const write = ctx.kernelPolicyOps?.writeKernelConfig || writeKernelConfig
        write(cfg.paths.project, saved, { routing: ctx.routingConfig })
      }
      if (!isCodexVm(saved) && (kernelSwitch || stoppedForRelease) && current.status === 'running') {
        const remoteDocker =
          Boolean(String(saved.node_id || '').trim()) && !isKvmRuntime(saved) && !isNativeNodeVm(saved)
        const recreateNative =
          !isKvmRuntime(saved) &&
          (remoteDocker || previousDataplane === 'crag' || targetDataplane === 'crag' || stoppedForRelease)
        let deferredStart = null
        // Both directions must replace CRAG's creation-only sandbox and command.
        if (recreateNative || stoppedForRelease) {
          const booted = await (ctx.kernelPolicyOps?.startSlotReady || startSlotReady)(saved, cfg.paths.project, {
            recreate: recreateNative,
            routing: ctx.routingConfig,
            bindSubscription,
          })
          if (!booted?.ok || booted.rust_ok === false || booted.rust?.ok === false || booted.kernel?.ok === false) {
            const bootCode = booted?.code || booted?.rust?.code || booted?.rust?.reason || 'kernel_restart_failed'
            const bootError = booted?.error || booted?.rust?.error || booted?.rust?.reason || 'kernel recreate failed'
            const isDeferredCrag =
              targetDataplane === 'crag' &&
              (/^license_/.test(bootCode) ||
                [
                  'slot_limit_reached',
                  'crag_subscription_unavailable',
                  'crag_subscription_authority_unavailable',
                ].includes(bootCode))
            if (!isDeferredCrag) {
              return restartFailed({
                ok: false,
                id,
                code: bootCode,
                error: bootError,
              })
            }
            const halt = await (ctx.kernelPolicyOps?.stopSlot || stopSlot)(saved).catch(() => null)
            saved =
              patchVmRecord(cfg.paths.project, id, (record) => {
                record.status = 'stopped'
                record.runtime = {
                  ...record.runtime,
                  ...(halt?.runtime || {}),
                  stopped: true,
                  pid: null,
                  ip: null,
                }
              }) || saved
            deferredStart = {
              stopped: true,
              deferred_start: true,
              deferred_reason: bootCode,
              start_error: bootError,
            }
          } else if (stoppedForRelease) {
            saved = patchVmRecord(cfg.paths.project, id, (record) => {
              record.status = 'running'
              record.runtime = { ...record.runtime, ...(booted.runtime || booted.docker?.runtime), stopped: false }
            })
            if (!saved) throw Object.assign(new Error('vm not found'), { code: 'vm_not_found' })
          }
        } else {
          const exec = slotExec(cfg.paths.project, saved)
          const restarted = await (ctx.kernelPolicyOps?.restartRustKernel || restartRustKernel)(
            exec,
            bindSubscription ? { bindSubscription: true } : undefined,
          ).catch((e) => ({
            ok: false,
            error: String(e?.message || e).slice(0, 200),
          }))
          if (!restarted?.ok) {
            const bootCode = restarted?.code || restarted?.reason || 'kernel_restart_failed'
            const bootError = restarted?.error || restarted?.reason || 'kernel restart failed'
            const isDeferredCrag =
              targetDataplane === 'crag' &&
              isKvmRuntime(saved) &&
              (/^license_/.test(bootCode) ||
                [
                  'slot_limit_reached',
                  'crag_subscription_unavailable',
                  'crag_subscription_authority_unavailable',
                ].includes(bootCode))
            if (isDeferredCrag) {
              const halt = await (ctx.kernelPolicyOps?.stopSlot || stopSlot)(saved).catch(() => null)
              saved =
                patchVmRecord(cfg.paths.project, id, (record) => {
                  record.status = 'stopped'
                  record.runtime = {
                    ...record.runtime,
                    ...(halt?.runtime || {}),
                    stopped: true,
                    pid: null,
                    ip: null,
                  }
                }) || saved
              deferredStart = {
                stopped: true,
                deferred_start: true,
                deferred_reason: bootCode,
                start_error: bootError,
              }
            } else {
              return restartFailed({
                ok: false,
                id,
                code: 'kernel_restart_failed',
                error: bootError,
              })
            }
          }
        }
        ctx.kernelWatchdog?.reset?.(id)
        panel.resetVmCircuit({ cfg, poolScheduler: ctx.poolScheduler, schedulerRuntime: ctx.schedulerRuntime, id })
        if (getVm(cfg.paths.project, id)?.unschedulable?.reason === 'runtime_start_failed') {
          clearUnschedulable(cfg.paths.project, id, { by: 'operator' })
        }
        if (deferredStart) {
          if (hasKernelInstallSafetyHold(cfg.paths.project, id, ctx.kernelWatchdog)) {
            releaseKernelInstallSafetyHold(cfg.paths.project, id, ctx.kernelWatchdog)
          }
          return {
            ok: true,
            id,
            vm: saved,
            configured_engine: saved.inference_engine || null,
            resolved_engine: resolveInferenceEngine(saved, ctx.routingConfig),
            dataplane: saved.dataplane || null,
            resolved_dataplane: resolveKernelDataplane(saved, ctx.routingConfig),
            active_engine: switched?.active_engine || targetEngine,
            runtime: switched?.runtime || null,
            ...(bindingRelease?.reclaim_pending && { reclaim_pending: true }),
            ...deferredStart,
          }
        }
      }
      if (
        (kernelSwitch || stoppedForRelease) &&
        hasKernelInstallSafetyHold(cfg.paths.project, id, ctx.kernelWatchdog)
      ) {
        releaseKernelInstallSafetyHold(cfg.paths.project, id, ctx.kernelWatchdog)
      }
      return {
        ok: true,
        id,
        vm: saved,
        configured_engine: saved.inference_engine || null,
        resolved_engine: resolveInferenceEngine(saved, ctx.routingConfig),
        dataplane: saved.dataplane || null,
        resolved_dataplane: resolveKernelDataplane(saved, ctx.routingConfig),
        active_engine: switched?.active_engine || targetEngine,
        runtime: switched?.runtime || null,
        ...(bindingRelease?.reclaim_pending && { reclaim_pending: true }),
      }
    } catch (error) {
      if (kernelSwitch && (current.status === 'running' || stoppedForRelease || bindingRelease?.released)) {
        markUnschedulable(cfg.paths.project, id, 'runtime_start_failed', { code: 'kernel_switch_failed' })
      }
      let rollback = null
      if (switched && !stoppedForRelease && !bindingRelease?.released)
        rollback = await switchSlotInferenceEngine(current, cfg.paths.project, previousEngine)
      return {
        ok: false,
        id,
        code: rollback && !rollback.ok ? 'engine_switch_rollback_failed' : 'engine_persist_failed',
        error: String(error?.message || error),
        rollback,
      }
    }
  }

  function projectSlotKernelConfig(vm) {
    if (!vm?.id || isCodexVm(vm)) return null
    const full = getVm(cfg.paths.project, vm.id) || vm
    return writeKernelConfig(cfg.paths.project, full, {
      routing: ctx.routingConfig,
      timezone: full.timezone,
    })
  }

  async function restoreRoutingRuntime(previous) {
    ctx.routingConfig = previous
    ctx.healthMonitor?.setConfig(ctx.routingConfig.health_probe)
    ctx.usageProbeMonitor?.setConfig(ctx.routingConfig.usage_probe)
    ctx.quotaCooldownRevalidationMonitor?.setConfig(ctx.routingConfig.quota_cooldown_revalidation)
    ctx.warmupMonitor?.setConfig(ctx.routingConfig.warmup)
    ctx.cragZombieGuard?.setConfig(ctx.routingConfig.crag_zombie_guard)
    ctx.deadSlotReaper?.setConfig?.(ctx.routingConfig.dead_slot_reap)
    ctx.notifyMonitor?.setConfig(ctx.routingConfig.notify)
    if (ctx.routingConfig.logging) {
      requestLog.setConfig({
        mode: ctx.routingConfig.logging.mode,
        retainDays: ctx.routingConfig.logging.retain_days,
        debugRetainDays: ctx.routingConfig.logging.debug_retain_days,
        maxMb: ctx.routingConfig.logging.max_mb,
        mutedErrorClasses: ctx.routingConfig.logging.muted_error_classes,
      })
    }
    stickyRouter.reloadConfig(ctx.routingConfig)
    accountQuota.reloadConfig(ctx.routingConfig)
    resolveDailySessionGate()?.reloadConfig?.(ctx.routingConfig)
    ctx.poolScheduler?.reloadConfig?.(poolSchedulerConfig())
    notifySchedulerTelemetry()
    try {
      await ensureRedaction(ctx.routingConfig, { projectRoot: cfg.paths.project })
    } catch {}
  }

  async function prepareInheritedInferenceEngine(body) {
    if (!body?.inference) return { ok: true, changed: false, items: [] }
    const previous = normalizeInferenceConfig(ctx.routingConfig.inference || {}).engine
    const target = normalizeInferenceConfig({ ...(ctx.routingConfig.inference || {}), ...body.inference }).engine
    if (previous === target) return { ok: true, changed: false, items: [] }
    const previousRoutingConfig = structuredClone(ctx.routingConfig)
    return switchInheritedInferenceEngines({
      projectRoot: cfg.paths.project,
      previousEngine: previous,
      targetEngine: target,
      commit: async () => {
        try {
          return await persistRoutingPatch(body)
        } catch (error) {
          await restoreRoutingRuntime(previousRoutingConfig)
          if (body.pool || body.failover) initPoolRuntime()
          throw error
        }
      },
    })
  }

  async function oauthStatusWithWorker(id = null) {
    const vmId = id || getActiveVmId(cfg.paths.project)
    const exec = workerExecForVm(vmId)
    if (!exec) return { ok: false, vm_id: vmId, error: 'vm_not_found' }
    const health = await rustKernelHealth(exec)
    return {
      ok: !!health.ok,
      vm_id: vmId,
      refresh_owner: 'go-slot-worker',
      proxy_required: true,
      worker: health,
      credential: health.credential || null,
    }
  }

  async function readUsage(kind, method, args) {
    if (!usagePoolEnabled()) return null
    try {
      return await usageRead({
        kind,
        method,
        args,
        mutedErrorClasses: requestLog?.mutedErrorClasses || [],
      })
    } catch (err) {
      console.warn(`[sqlite-pool] ${kind}.${method}: ${err?.message || err}`)
      return null
    }
  }

  const isReadOnlyPanelPost = (method, pathname) => {
    if (method !== 'POST') return false
    if (
      pathname === '/api/panel/login' ||
      pathname === '/api/panel/login/totp' ||
      pathname === '/api/panel/logout' ||
      pathname === '/api/panel/scheduler/explain' ||
      pathname === '/api/panel/api-endpoints/fetch-models' ||
      pathname === '/api/panel/api/messages' ||
      pathname === '/api/panel/anthropic/messages' ||
      pathname === '/api/panel/jev-intercept/models' ||
      pathname === '/api/panel/jev-intercept/probe' ||
      pathname === '/api/panel/jev-intercept/quota' ||
      pathname === '/api/panel/notify/test' ||
      pathname === '/api/panel/notify/check'
    ) {
      return true
    }
    return (
      /^\/api\/panel\/api-keys\/[^/]+\/reveal$/.test(pathname) ||
      /^\/api\/panel\/proxies\/[^/]+\/reveal$/.test(pathname) ||
      /^\/api\/panel\/api-endpoints\/[^/]+\/fetch-models$/.test(pathname) ||
      /^\/api\/panel\/vms\/[^/]+\/(desktop-ticket|shell-ticket|test-chat|count-tokens)$/.test(pathname)
    )
  }

  const shouldSyncSchedulerOnMutation = (method, pathname) => {
    if (method === 'GET' || method === 'HEAD' || method === 'OPTIONS') return false
    if (isReadOnlyPanelPost(method, pathname)) return false
    return (
      pathname === '/admin/routing' ||
      pathname === '/api/panel/routing' ||
      pathname === '/api/panel/api-keys' ||
      pathname.startsWith('/api/panel/api-keys/') ||
      pathname === '/api/panel/api-endpoints' ||
      pathname.startsWith('/api/panel/api-endpoints/') ||
      pathname === '/api/panel/vms' ||
      pathname.startsWith('/api/panel/vms/') ||
      pathname === '/api/panel/refusal-guards' ||
      pathname.startsWith('/api/panel/refusal-guards/') ||
      pathname === '/api/panel/jev-intercept' ||
      pathname.startsWith('/api/panel/jev-intercept/') ||
      pathname === '/api/panel/onboarding'
    )
  }

  const invalidateCachesForPanelMutation = (method, pathname) => {
    if (method === 'GET' || method === 'HEAD' || method === 'OPTIONS') return
    if (isReadOnlyPanelPost(method, pathname)) return
    // Pool & scheduler routes already invalidate with exact tables inside handleSchedulerPools.
    if (
      pathname === '/api/panel/pools' ||
      pathname.startsWith('/api/panel/pools/') ||
      pathname.startsWith('/api/panel/scheduler/')
    ) {
      return
    }
    const cache = getCacheRuntime()
    let tables = ['settings']
    let namespaces = ['panel']
    let clearBilling = false
    let clearUsers = false
    let clearGroups = false
    let clearPoolAccess = false
    let clearNamesTable = null
    let vmIdToClear = null
    let riskBanKindToClear = null

    const NON_VM_ID_SEGMENTS = new Set([
      'create',
      'import',
      'fleet-update',
      'slot-policy',
      'pool-policy',
      'package',
      'schedule',
      'reconcile-fingerprints',
    ])

    if (
      pathname === '/api/panel/probe' ||
      pathname === '/api/panel/health-probe' ||
      pathname === '/api/panel/usage-probe'
    ) {
      tables = ['account_runtime']
      namespaces = ['panel']
    } else if (
      pathname === '/api/panel/vms' ||
      pathname.startsWith('/api/panel/vms/') ||
      pathname.startsWith('/admin/vms/') ||
      pathname.startsWith('/admin/vm/') ||
      pathname === '/api/panel/dataplane' ||
      pathname === '/api/panel/fleet/reconcile' ||
      pathname.startsWith('/api/panel/kernels/') ||
      pathname.startsWith('/api/panel/wrap-cli/')
    ) {
      tables = ['vms', 'accounts', 'account_runtime']
      namespaces = ['panel', 'overview', 'stats', 'filter-options']
      clearNamesTable = 'vms'
      const m = pathname.match(/^\/api\/panel\/vms\/([^/]+)/)
      if (m) {
        const seg = decodeURIComponent(m[1])
        if (!NON_VM_ID_SEGMENTS.has(seg)) vmIdToClear = seg
      }
    } else if (pathname === '/api/panel/gemini' || pathname.startsWith('/api/panel/gemini/')) {
      tables = ['vms', 'accounts', 'account_runtime', 'settings']
      namespaces = ['panel', 'overview', 'stats', 'filter-options']
      clearNamesTable = 'vms'
    } else if (pathname === '/api/panel/proxies' || pathname.startsWith('/api/panel/proxies/')) {
      tables = ['proxies', 'settings']
      namespaces = ['panel']
    } else if (pathname === '/api/panel/api-keys' || pathname.startsWith('/api/panel/api-keys/')) {
      tables = ['api_keys', 'api_key_pool_bindings']
      namespaces = ['panel', 'stats', 'filter-options']
      clearPoolAccess = true
      clearNamesTable = 'api_keys'
    } else if (pathname === '/api/panel/vm-pools' || pathname.startsWith('/api/panel/vm-pools/')) {
      tables = ['vm_pools', 'scheduler_pools', 'scheduler_pool_members']
      namespaces = ['panel', 'filter-options']
      clearPoolAccess = true
    } else if (pathname === '/api/panel/api-endpoints' || pathname.startsWith('/api/panel/api-endpoints/')) {
      tables = ['api_endpoints', 'api_endpoint_keys']
      namespaces = ['panel']
    } else if (
      pathname === '/api/panel/users' ||
      pathname.startsWith('/api/panel/users/') ||
      pathname.startsWith('/api/panel/2fa') ||
      pathname.startsWith('/api/panel/redeem') ||
      pathname.startsWith('/api/panel/groups')
    ) {
      tables = ['users', 'groups']
      namespaces = ['panel', 'stats', 'stats-filtered', 'filter-options']
      clearUsers = true
      clearGroups = true
      clearNamesTable = 'users'
    } else if (pathname === '/api/panel/pricing' || pathname.startsWith('/api/panel/pricing/')) {
      tables = ['settings', 'usage_logs']
      namespaces = ['panel', 'stats', 'stats-filtered', 'overview', 'logs-summary']
      clearBilling = true
    } else if (
      pathname === '/api/panel/request-logs' ||
      pathname.startsWith('/api/panel/request-logs/') ||
      pathname.startsWith('/api/panel/usage-logs/')
    ) {
      tables = ['usage_logs', 'settings']
      namespaces = ['panel', 'stats', 'stats-filtered', 'overview', 'logs-summary', 'active-sessions', 'filter-options']
      clearBilling = true
    } else if (/^\/api\/panel\/backups\/[^/]+\/restore$/.test(pathname)) {
      tables = ['usage_logs', 'users', 'api_keys', 'settings', 'accounts', 'account_runtime', 'scheduler_pools']
      namespaces = [
        'panel',
        'stats',
        'stats-filtered',
        'overview',
        'logs-summary',
        'active-sessions',
        'filter-options',
        'metrics',
      ]
      clearBilling = true
      clearUsers = true
      clearGroups = true
      clearPoolAccess = true
      clearNamesTable = '*'
      riskBanKindToClear = 'all'
    } else if (pathname.startsWith('/api/panel/refusal-session-blocks')) {
      tables = ['refusal_session_blocks', 'refusal_device_blocks']
      namespaces = ['panel']
      riskBanKindToClear = 'all'
    } else if (pathname.startsWith('/api/panel/refusal-device-blocks')) {
      tables = ['refusal_device_blocks', 'refusal_session_blocks']
      namespaces = ['panel']
      riskBanKindToClear = 'all'
    } else if (pathname.startsWith('/api/panel/refusal-guards')) {
      tables = ['refusal_guards', 'settings']
      namespaces = ['panel']
      riskBanKindToClear = 'all'
    } else if (
      pathname === '/api/panel/routing' ||
      pathname === '/admin/routing' ||
      pathname.startsWith('/api/panel/settings') ||
      pathname.startsWith('/api/panel/model-policy') ||
      pathname.startsWith('/api/panel/distill') ||
      pathname.startsWith('/api/panel/jev-intercept') ||
      pathname.startsWith('/api/panel/notify') ||
      pathname === '/api/panel/onboarding'
    ) {
      tables = ['settings']
      namespaces = ['panel']
    }

    notifyDbTablesMutated(tables, { skipDashboard: namespaces.length > 0 })
    if (clearBilling) requestLog?.repo?.invalidateBillingCache?.()
    if (namespaces.length) cache.dashboard.invalidateNamespaces(namespaces).catch(() => {})
    if (tables.includes('settings')) cache.entity.invalidateSettings().catch(() => {})
    if (clearUsers) cache.entity.invalidateUsers().catch(() => {})
    if (clearGroups) cache.entity.invalidateGroups().catch(() => {})
    if (clearPoolAccess) cache.entity.invalidatePoolAccess().catch(() => {})
    if (riskBanKindToClear === 'session') {
      invalidateRiskBanCache({ kind: 'session' })
    } else if (riskBanKindToClear === 'all') {
      invalidateRiskBanCache()
    }
    if (vmIdToClear) {
      cache.entity.invalidateVmOwner(vmIdToClear).catch(() => {})
    } else if (tables.includes('vms')) {
      cache.entity.invalidateVmOwners().catch(() => {})
    }
    if (clearNamesTable === '*') {
      cache.entity.invalidateNames().catch(() => {})
    } else if (clearNamesTable) {
      cache.entity.invalidateNames(clearNamesTable).catch(() => {})
    }
  }

  async function applyValidatedRoutingPatch(body) {
    if (body?.compatibility) body.compatibility = canonicalPersonaCompat(body.compatibility)
    const previousRoutingConfig = structuredClone(ctx.routingConfig)
    try {
      validateNotifyRoutingPatch(body)
      if (body?.codex && Object.prototype.hasOwnProperty.call(body.codex, 'quota')) {
        validateOpenAIQuotaPatch(body.codex.quota)
      }
      validateInferenceWebsocketPatch(body)
      validateGeminiRoutingPatch(body)
      validateAnthropicRoutingPatch(body)
      validateQuotaRoutingPatch(body, ctx.routingConfig?.quota)
      validateLoggingRoutingPatch(body, ctx.routingConfig?.logging)
      validateCredentialHealthRoutingPatch(body)
      validateRedactionPatch(body)
    } catch (error) {
      if (error instanceof TypeError || error instanceof RangeError || error?.status === 400) {
        return {
          ok: false,
          status: 400,
          body: {
            ok: false,
            error: {
              type: 'invalid_request_error',
              code: error.code || 'invalid_openai_quota',
              message: error.message,
            },
          },
        }
      }
      throw error
    }
    if (body && Object.prototype.hasOwnProperty.call(body, 'vm')) {
      const checked = validateVmConfigPatch(body.vm)
      if (!checked.ok) {
        return {
          ok: false,
          status: 400,
          body: {
            ok: false,
            error: { type: 'invalid_request_error', code: 'invalid_vm_config', message: checked.error },
          },
        }
      }
    }
    const personaProblems = [
      ...panel.validatePersonaRoutingPatch(body),
      ...validateInferenceRoutingPatch(body),
      ...validateTelemetryRoutingPatch(body),
    ]
    if (personaProblems.length) {
      return {
        ok: false,
        status: 400,
        body: {
          ok: false,
          error: {
            type: 'invalid_request_error',
            code: 'invalid_persona_template',
            message: personaProblems.join('；'),
            problems: personaProblems,
          },
        },
      }
    }
    const engineRuntime = await prepareInheritedInferenceEngine(body)
    if (!engineRuntime.ok) {
      return {
        ok: false,
        status: 503,
        body: {
          ok: false,
          error: {
            code: engineRuntime.code,
            message: engineRuntime.error,
            failed_vm: engineRuntime.failed_vm,
          },
        },
      }
    }
    const { applied: appliedDuringSwitch, ...publicEngineRuntime } = engineRuntime
    let applied
    try {
      applied = appliedDuringSwitch ?? (await persistRoutingPatch(body))
    } catch (error) {
      await restoreRoutingRuntime(previousRoutingConfig)
      const isBadRequest = error instanceof TypeError || error instanceof RangeError || error?.status === 400
      const status = isBadRequest
        ? 400
        : Number.isInteger(error?.status) && error.status >= 400 && error.status < 600
          ? error.status
          : 503
      return {
        ok: false,
        status,
        body: {
          ok: false,
          error: {
            ...(status === 400 ? { type: 'invalid_request_error' } : {}),
            code:
              error?.code ||
              (status === 400
                ? error instanceof TypeError || error instanceof RangeError
                  ? 'invalid_openai_quota'
                  : 'invalid_redaction_config'
                : 'routing_persist_failed'),
            message: String(error?.message || error),
          },
        },
      }
    }
    if (body?.credential_health !== undefined) {
      notifySchedulerConfigChanged('credential_health_changed')
    }
    notifySchedulerTelemetry()
    return { ok: true, applied, publicEngineRuntime }
  }

  async function handlePanelInner(req, res, url, cleanups = []) {
    const p = url.pathname
    if (!p.startsWith('/admin') && !p.startsWith('/api/panel')) return false

    if (p.startsWith('/admin')) {
      if (!(await requireAuthAsync(req, res))) return true
      if (panelIdentity(req).role !== 'admin') {
        json(
          res,
          403,
          makeError({
            type: ErrorType.PERMISSION,
            code: 'forbidden',
            message: 'Admin routes require an administrator',
            status: 403,
          }).body,
        )
        return true
      }
    }
    if (p === '/admin/models/refresh') return false

    if (p === '/admin/routing' && req.method === 'GET') {
      if (!(await requireAuthAsync(req, res))) return
      const [sticky, liveSnap] = await Promise.all([
        panel.readStickyStatsAsync({
          schedulerRuntime: ctx.schedulerRuntime,
          poolScheduler: ctx.poolScheduler,
          routingConfig: ctx.routingConfig,
          includeSessions: true,
        }),
        Promise.resolve(ctx.schedulerRuntime?.fetchLiveSnapshot?.()).catch(() => null),
      ])
      return json(res, 200, {
        routing: publicRoutingConfig(ctx.routingConfig),
        sticky,
        pool: ctx.poolScheduler.snapshot(liveSnap),
        account_runtime: ctx.runtimeRepo.list(),
      })
    }
    if (p === '/admin/routing' && (req.method === 'PUT' || req.method === 'POST')) {
      if (!(await requireAuthAsync(req, res))) return
      const body = await readBody(req, cfg.limits.max_body_bytes)
      const result = await applyValidatedRoutingPatch(body)
      if (!result.ok) return json(res, result.status, result.body)
      return json(res, 200, {
        ok: true,
        routing: publicRoutingConfig(ctx.routingConfig),
        applied_concurrency: result.applied.concurrency,
        applied_rpm: result.applied.rpm,
      })
    }
    if (p === '/admin/quota' && req.method === 'GET') {
      if (!(await requireAuthAsync(req, res))) return
      return json(res, 200, accountQuota.snapshot())
    }

    // ---- Multi-VM + usage management ----
    if (req.method === 'GET' && p === '/admin/vms') {
      if (!(await requireAuthAsync(req, res))) return
      const active = getActiveVmId(cfg.paths.project)
      const vms = listVms(cfg.paths.project, ctx.routingConfig).map((v) => ({ ...v, active: v.id === active }))
      return json(res, 200, { vms, active_vm: active, total: vms.length })
    }
    if (req.method === 'GET' && p.startsWith('/admin/vms/') && !p.includes('/probe') && !p.endsWith('/activate')) {
      if (!(await requireAuthAsync(req, res))) return
      const id = p.split('/')[3]
      const vm = getVm(cfg.paths.project, id)
      if (!vm) return json(res, 404, { error: { message: 'vm not found' } })
      return json(res, 200, {
        vm: summarizeVm(vm, cfg.paths.project, ctx.routingConfig),
        active: getActiveVmId(cfg.paths.project) === id,
      })
    }
    if (req.method === 'POST' && /^\/admin\/vms\/[^/]+\/activate$/.test(p)) {
      if (!(await requireAuthAsync(req, res))) return
      const id = p.split('/')[3]
      if (!getVm(cfg.paths.project, id)) return json(res, 404, { error: { message: 'vm not found' } })
      return json(res, 200, activateVmSlot(id))
    }
    if (req.method === 'POST' && /^\/admin\/vms\/[^/]+\/deactivate$/.test(p)) {
      if (!(await requireAuthAsync(req, res))) return
      const id = p.split('/')[3]
      if (!getVm(cfg.paths.project, id)) return json(res, 404, { error: { message: 'vm not found' } })
      return json(res, 200, deactivateVmSlot(id))
    }
    if (req.method === 'POST' && /^\/admin\/vms\/[^/]+\/probe$/.test(p)) {
      if (!(await requireAuthAsync(req, res))) return
      const id = p.split('/')[3]
      const hop = (await readBody(req, 4096).catch(() => ({})))?.hop !== false
      const result = await panel.buildProbeOne({
        cfg,
        accountQuota,
        id,
        hop,
        routingConfig: ctx.routingConfig,
        slotRegistry,
        lifecycleTracker,
        applyVmConcurrency,
        applyVmRpm,
      })
      if (result.status) return json(res, result.status, result.body)
      return json(res, 200, { vm_id: id, account_uuid: result.data?.account_uuid, probe: result.data })
    }
    if (req.method === 'POST' && p === '/admin/vms/probe-all') {
      if (!(await requireAuthAsync(req, res))) return
      const hop = (await readBody(req, 4096).catch(() => ({})))?.hop === true
      const result = await panel.buildProbeAll({
        cfg,
        accountQuota,
        hop,
        routingConfig: ctx.routingConfig,
        applyVmConcurrency,
        applyVmRpm,
      })
      return json(res, 200, result)
    }
    if (req.method === 'GET' && p === '/admin/usage/summary') {
      if (!(await requireAuthAsync(req, res))) return
      const snap = accountQuota.snapshot()
      const vms = listVms(cfg.paths.project, ctx.routingConfig)
      const accounts = snap.accounts || []
      const max5 = Math.max(0, ...accounts.map((a) => Number(a.unified?.['5h']?.utilization || 0)))
      const max7 = Math.max(0, ...accounts.map((a) => Number(a.unified?.['7d']?.utilization || 0)))
      const sumTokensIn = accounts.reduce((s, a) => s + (a.tokens_in || 0), 0)
      const sumTokensOut = accounts.reduce((s, a) => s + (a.tokens_out || 0), 0)
      const sumReq = accounts.reduce((s, a) => s + (a.requests || 0), 0)
      const nearLimit = accounts.filter(
        (a) =>
          Number(a.unified?.['5h']?.utilization || 0) >= snap.safety_ratio ||
          Number(a.unified?.['7d']?.utilization || 0) >= snap.safety_ratio,
      )
      return json(res, 200, {
        safety_ratio: snap.safety_ratio,
        vm_count: vms.length,
        account_count: accounts.length,
        totals: {
          requests: sumReq,
          tokens_in: sumTokensIn,
          tokens_out: sumTokensOut,
          peak_5h_utilization: max5,
          peak_7d_utilization: max7,
          near_limit_count: nearLimit.length,
        },
        accounts,
        vms,
      })
    }

    // ========== Panel login (public) ==========
    // Hands out the session cookie. Shared by the password-only path and by the
    // second step of two-factor sign-in, which has no password to replay.
    const grantPanelSession = async (authed, { password = '' } = {}) => {
      let buyerId = authed?.id
      if (authed.source === 'env' && password) {
        try {
          buyerId = panelUsers.bootstrapFromEnv({ username: authed.username, password })?.id
        } catch {}
      }
      const buyer = buyerId ? { id: buyerId } : authed.source === 'env' ? { configuredAdmin: true } : undefined
      const token = await createPanelSessionAsync(authed.username, { role: authed.role, buyer, userId: buyerId })
      const secure = panelCookieSecure(req)
      res.setHeader('Set-Cookie', panelSessionCookie(token, { secure }))
      const me = { user: authed.username, role: authed.role }
      return json(res, 200, {
        ok: true,
        token,
        user: me.user,
        role: me.role,
        views: mePayload({ panelUser: me.user, panelRole: me.role }).views,
        capabilities: mePayload({ panelUser: me.user, panelRole: me.role }).capabilities,
        expires_in: 7 * 24 * 3600,
      })
    }
    const twoFactorFailure = (err) =>
      json(res, err instanceof TwoFactorError ? err.status : 400, {
        ok: false,
        error: {
          message: String(err?.message || '验证失败'),
          code: err instanceof TwoFactorError ? err.code : 'totp_failed',
          type: 'auth',
        },
      })

    if (req.method === 'POST' && p === '/api/panel/login') {
      const body = await readBody(req, 4096)
      const username = body.username || body.user || body.u || ''
      const password = body.password || body.pass || body.p || ''
      const authed = verifyPanelLogin(username, password)
      if (!authed) {
        return json(res, 401, { ok: false, error: { message: '用户名或密码错误', type: 'auth' } })
      }
      let needsCode = false
      try {
        needsCode = isTwoFactorEnabled(authed.username)
      } catch (e) {
        return twoFactorFailure(e)
      }
      if (needsCode) {
        // A client may post the code up front; otherwise it gets a challenge
        // and posts it to /api/panel/login/totp. No session until a code lands.
        const code = body.code || body.totp || body.otp || ''
        if (!code) {
          const challenge = issueTwoFactorChallenge(authed.username, {
            claims: { role: authed.role, id: authed.id || null, source: authed.source || 'db' },
          })
          return json(res, 401, {
            ok: false,
            totp_required: true,
            challenge: challenge.challenge,
            expires_in: challenge.expires_in,
            error: { message: '请输入两步验证码', code: 'totp_required', type: 'auth' },
          })
        }
        try {
          verifyTwoFactorCode(authed.username, code)
        } catch (e) {
          return twoFactorFailure(e)
        }
      }
      return grantPanelSession(authed, { password })
    }
    if (req.method === 'POST' && p === '/api/panel/login/totp') {
      const body = await readBody(req, 4096)
      let name = ''
      let claims = {}
      try {
        const opened = consumeTwoFactorChallenge(body.challenge || body.token || '')
        name = opened.username
        claims = opened.claims
      } catch (e) {
        return twoFactorFailure(e)
      }
      // Re-read the account: a role change or a disable since the password step wins.
      const fresh = panelUsers.getByUsername(name)
      if (fresh && fresh.enabled === false) {
        return json(res, 403, { ok: false, error: { message: '账号已停用', code: 'user_disabled', type: 'auth' } })
      }
      try {
        verifyTwoFactorCode(name, body.code || body.totp || body.otp || '')
      } catch (e) {
        return twoFactorFailure(e)
      }
      return grantPanelSession({
        username: fresh?.username || name,
        role: fresh?.role || claims.role || 'admin',
        id: fresh?.id || claims.id || null,
        source: fresh ? 'db' : claims.source === 'env' ? 'env' : 'db',
      })
    }
    if (req.method === 'POST' && p === '/api/panel/logout') {
      const tok = extractPanelToken(req)
      if (tok) await revokePanelSessionAsync(tok)
      const secure = panelCookieSecure(req)
      res.setHeader('Set-Cookie', clearPanelSessionCookie({ secure }))
      return json(res, 200, { ok: true })
    }

    if (isCragShopPath(p)) {
      res.setHeader('Cache-Control', 'no-store')
      const route = cragShopRoute(req.method, p)
      if (isCragDeviceShopPath(p)) return handleCragShop(req, res, url, route)
      if (route === 'plans') {
        // A valid buyer session gets the pilot catalogue; everyone else gets the public view.
        await requireAuthAsync(req, res, { buyer: true, optionalBuyer: true })
        if (res.headersSent) return true
        return handleCragShop(req, res, url, route)
      }
      if (!(await requireAuthAsync(req, res, { buyer: true }))) return true
      if (route && !authorizePanelRoute(req.method, p, panelIdentity(req).role).ok) {
        return json(res, 403, { ok: false, error: { code: 'forbidden', message: 'Forbidden' } })
      }
      return handleCragShop(req, res, url, route)
    }

    if (isGeminiCragShopPath(p)) {
      res.setHeader('Cache-Control', 'no-store')
      const route = geminiCragShopRoute(req.method, p)
      if (route === 'plans') {
        await requireAuthAsync(req, res, { buyer: true, optionalBuyer: true })
        if (res.headersSent) return true
        return handleGeminiCragShop(req, res, url, route)
      }
      if (!(await requireAuthAsync(req, res, { buyer: true }))) return true
      if (route && !authorizePanelRoute(req.method, p, panelIdentity(req).role).ok) {
        return json(res, 403, { ok: false, error: { code: 'forbidden', message: 'Forbidden' } })
      }
      return handleGeminiCragShop(req, res, url, route)
    }

    if (p.startsWith('/api/panel')) {
      const delegated = req[INTEGRATION_DELEGATED] === true
      if (delegated) {
        req.apiKeyKind = 'master'
        req.panelRole = 'admin'
        req.panelUser = 'integration'
      } else {
        if (!(await requireAuthAsync(req, res))) return
        // Managed client keys may only call protocol endpoints — never panel/admin.
        // Only panel session or master KIN_API_KEY may administer.
        const isPanelOperator = !!req.panelUser || req.apiKeyKind === 'master'
        if (!isPanelOperator) {
          return json(
            res,
            403,
            makeError({
              type: ErrorType.PERMISSION,
              code: 'forbidden',
              message: 'Panel requires admin login or master API key',
              status: 403,
            }).body,
          )
        }
      }
      if (req.method === 'GET' && p === '/api/panel/me') {
        const me = mePayload(req)
        const version = runningVersion
        const payload = { ...me, version, ...afoBackendModeStore.getView() }
        return json(res, 200, { ok: true, ...payload, data: payload })
      }
      // ========== Two-factor for the signed-in account ==========
      // Before the RBAC gate on purpose: every role manages its own 2FA. A
      // master API key is not an account, so it has nothing to manage here.
      if (p === '/api/panel/2fa' || p.startsWith('/api/panel/2fa/')) {
        const self = String(req.panelUser || '')
        if (!self) {
          return json(res, 403, {
            ok: false,
            error: { code: 'panel_session_required', message: '请使用面板账号登录后再管理两步验证' },
          })
        }
        // Changing a second factor must prove the first one again, so a
        // hijacked session cannot silently rebind or remove it.
        const reauth = (body) => {
          const password = body?.password || body?.pass || ''
          if (!password) throw new TwoFactorError('请输入当前密码', 'password_required', 400)
          if (!verifyPanelLogin(self, password)) throw new TwoFactorError('当前密码不正确', 'password_invalid', 403)
        }
        try {
          if (req.method === 'GET' && p === '/api/panel/2fa') {
            return json(res, 200, panel.ok(twoFactorStatus(self)))
          }
          if (req.method === 'POST' && p === '/api/panel/2fa/setup') {
            const body = await readBody(req, 4096).catch(() => ({}))
            reauth(body)
            return json(res, 200, panel.ok(beginTwoFactorSetup(self, { issuer: 'vm2api', account: self })))
          }
          if (req.method === 'POST' && p === '/api/panel/2fa/enable') {
            const body = await readBody(req, 4096).catch(() => ({}))
            const result = confirmTwoFactorSetup(self, body?.code || body?.totp || body?.otp || '')
            // Other sessions were opened without a second factor; make them re-authenticate.
            await revokeUserSessionsAsync(self, { exceptToken: extractPanelToken(req) })
            return json(res, 200, panel.ok({ ...twoFactorStatus(self), ...result }))
          }
          if (req.method === 'POST' && p === '/api/panel/2fa/disable') {
            const body = await readBody(req, 4096).catch(() => ({}))
            reauth(body)
            verifyTwoFactorCode(self, body?.code || body?.totp || body?.otp || '')
            disableTwoFactor(self)
            return json(res, 200, panel.ok({ ...twoFactorStatus(self), disabled: true }))
          }
          if (req.method === 'POST' && p === '/api/panel/2fa/recovery') {
            const body = await readBody(req, 4096).catch(() => ({}))
            reauth(body)
            const result = regenerateRecoveryCodes(self)
            return json(res, 200, panel.ok({ ...twoFactorStatus(self), ...result }))
          }
        } catch (e) {
          return twoFactorFailure(e)
        }
        return json(res, 404, { ok: false, error: { code: 'not_found', message: 'Not found' } })
      }
      const gate = authorizePanelRoute(req.method, p, panelIdentity(req).role)
      if (!gate.ok) {
        return json(
          res,
          403,
          makeError({
            type: ErrorType.PERMISSION,
            code: gate.code || 'forbidden',
            message: gate.message || '当前权限无法执行此操作',
            status: 403,
          }).body,
        )
      }
      if (p === '/api/panel/artifacts' || p.startsWith('/api/panel/artifacts/')) {
        return handleArtifactDownload(req, res, p)
      }
      if (isGeminiPanelPath(p)) {
        const out = await geminiPanel(req, res, p)
        const isReadOnlyPreview =
          p === '/api/panel/gemini/tool-description-rules/preview' || p === '/api/panel/gemini/waf-sanitizer/preview'
        if (!isReadOnlyPreview && req.method !== 'GET' && req.method !== 'HEAD' && (res.statusCode || 200) < 400) {
          notifySchedulerConfigChanged(`gemini:${req.method}:${p}`)
        }
        return out
      }
      if (p === '/api/panel/pools' || p.startsWith('/api/panel/pools/') || p.startsWith('/api/panel/scheduler/')) {
        const handled = await handleSchedulerPools(req, res, p, url)
        if (handled !== false) return
      }
      if (!delegated && p.startsWith('/api/panel/integration')) {
        const handled = await handleIntegrationAdminRoute(req, res, p, {
          tokenStore: integrationTokenStore,
          json,
          readBody,
        })
        if (handled !== false) return
      }
      if (
        p === '/api/panel/afo/mode' ||
        p === '/api/panel/afo/usage' ||
        p === '/api/panel/suppliers' ||
        /^\/api\/panel\/vms\/[^/]+\/(supplier|restart)$/.test(p)
      ) {
        const handled = await handleAfoPanelRoute(req, res, p, {
          backendModeStore: afoBackendModeStore,
          supplierTagStore,
          afoKeyMetaStore,
          apiEndpointStore,
          db: apiKeyStore?.db || resolvePanelDb(),
          cfg,
          routingConfig: ctx.routingConfig,
          proxyPool,
          panelUsers,
          fillTimezoneFromExit,
          kernelWatchdog: ctx.kernelWatchdog,
          listGeminiEnvs: async () => {
            if (afoBackendModeStore.getConfig().gemini_mock) return geminiMockStore.list()
            const hostCall = typeof ctx.callGeminiHost === 'function' ? ctx.callGeminiHost : callGeminiHost
            const out = await hostCall('list', {}).catch(() => null)
            return Array.isArray(out?.environments) ? out.environments : []
          },
          panel,
          json,
          readBody,
        })
        if (handled !== false) return
      }
      const subscriptionRoute = cragSubscriptionRoute(req.method, p)
      if (subscriptionRoute) return handleCragSubscription(req, res, subscriptionRoute)

      if (
        denyIfUserMissesVm(req, res, {
          projectRoot: cfg.paths.project,
          json,
          path: p,
        }) ||
        denyIfUserMissesProxy(req, res, { proxyPool, json, path: p })
      ) {
        return true
      }
      // Cold slot moves are administrator-only (not a tenant placement edit).
      const migrationRoute = /^\/api\/panel\/vms\/([^/]+)\/migration$/.exec(p)
      if (migrationRoute && ['GET', 'POST'].includes(req.method)) {
        const id = migrationRoute[1]
        if (!isValidVmId(id))
          return json(res, 400, { ok: false, error: { code: 'invalid_vm_id', message: '非法槽位 ID' } })
        if (!getVm(cfg.paths.project, id))
          return json(res, 404, { ok: false, error: { code: 'vm_not_found', message: '槽位不存在' } })
        if (req.method === 'GET') return json(res, 200, panel.ok(slotMigrationJob(cfg.paths.project, id)))
        try {
          const body = await readBody(req, 8192)
          const migrationIdentity = panelIdentity(req)
          // Same rule as POST /start: only a master key or a same-origin admin session may re-take a CRAG seat.
          const bindSubscription =
            req.apiKeyKind === 'master' ||
            (!req.apiKeyKind &&
              migrationIdentity.role === 'admin' &&
              !!migrationIdentity.user &&
              sameOriginPost(req, cfg.base_url))
          const { job } = startSlotMigration({
            projectRoot: cfg.paths.project,
            id,
            body,
            routing: ctx.routingConfig,
            proxyPool,
            watchdog: ctx.kernelWatchdog,
            poolScheduler: ctx.poolScheduler,
            bindSubscription,
            afoBackendModeStore,
            ops: ctx.slotMigrationOps,
          })
          return json(res, 202, panel.ok(job))
        } catch (err) {
          return json(res, err.status || 500, {
            ok: false,
            error: { code: err.code || 'migration_failed', message: redactSecrets(err.message) },
          })
        }
      }
      const movingVm = /^\/api\/panel\/vms\/([^/]+)(?:\/|$)/.exec(p)?.[1]
      if (req.method !== 'GET' && movingVm && isValidVmId(movingVm) && slotMigrationBusy(cfg.paths.project, movingVm)) {
        return json(res, 409, {
          ok: false,
          error: { code: 'migration_busy', message: '槽位迁移中或待人工恢复，暂不能修改' },
        })
      }
      const kernelSwitchRoute = /^\/api\/panel\/vms\/([^/]+)\/kernel-switch$/.exec(p)
      if (kernelSwitchRoute && ['GET', 'POST'].includes(req.method)) {
        const id = kernelSwitchRoute[1]
        if (!isValidVmId(id))
          return json(res, 400, { ok: false, error: { code: 'invalid_vm_id', message: '非法槽位 ID' } })
        const vm = getVm(cfg.paths.project, id)
        if (!vm) return json(res, 404, { ok: false, error: { code: 'vm_not_found', message: '槽位不存在' } })
        if (req.method === 'GET') return json(res, 200, panel.ok(kernelSwitchJobs.get(id) || null))
        if (kernelSwitchJobs.get(id)?.status === 'running')
          return json(res, 409, {
            ok: false,
            error: { code: 'kernel_switch_in_progress', message: '该槽位正在切换内核，请等待完成' },
          })
        const body = await readBody(req, 4096)
        if (!['crag', 'wrap'].includes(body?.dataplane))
          return json(res, 400, { ok: false, error: { code: 'invalid_dataplane', message: '请选择 cli-node 或 CRAG' } })
        const parsed = parseSlotEnginePolicyPatch({
          dataplane: body.dataplane,
          crag_kernel_version: body.dataplane === 'crag' ? (body.crag_kernel_version ?? 'v2') : '',
        })
        if (!parsed.ok)
          return json(res, 400, { ok: false, error: { code: 'invalid_kernel_policy', message: parsed.error } })
        if (isCodexVm(vm) || isNativeNodeVm(vm))
          return json(res, 400, {
            ok: false,
            error: { code: 'kernel_switch_unsupported', message: '当前槽位不支持切换 Claude 内核' },
          })
        if (isCragDebian13Kernel(vm.kernel) && body.dataplane !== 'crag')
          return json(res, 400, {
            ok: false,
            error: {
              code: 'crag_debian13_crag_only',
              message: 'crag-debian13 槽位仅支持 CRAG 推理数据面，不能切换为 cli-node/wrap',
            },
          })
        // readBody yielded: reserve only after checking the latest admission state.
        if (kernelSwitchJobs.get(id)?.status === 'running')
          return json(res, 409, {
            ok: false,
            error: { code: 'kernel_switch_in_progress', message: '该槽位正在切换内核，请等待完成' },
          })
        const switchIdentity = panelIdentity(req)
        const bindSubscription =
          !req.apiKeyKind &&
          switchIdentity.role === 'admin' &&
          !!switchIdentity.user &&
          sameOriginPost(req, cfg.base_url)
        const job = {
          id: randomUUID(),
          vm_id: id,
          ...parsed.patch,
          status: 'running',
          started_at: new Date().toISOString(),
          finished_at: null,
          error: null,
        }
        kernelSwitchJobs.set(id, job)
        setImmediate(async () => {
          try {
            const result = await applySlotPolicyWithRuntime(id, parsed.patch, { bindSubscription })
            if (!result.ok) throw Object.assign(new Error(result.error || '内核切换失败'), { code: result.code })
            job.status = 'succeeded'
            if (result.reclaim_pending) job.reclaim_pending = true
            if (result.deferred_start) {
              job.deferred_start = true
              job.deferred_reason = result.deferred_reason || null
              job.start_error = result.start_error || null
            }
          } catch (error) {
            job.status = 'failed'
            job.error = { code: error.code || 'kernel_switch_failed', message: redactSecrets(error.message) }
          } finally {
            job.finished_at = new Date().toISOString()
          }
        })
        return json(res, 202, panel.ok({ ...job }))
      }
      if ((req.method === 'GET' || req.method === 'PUT') && p === '/api/panel/onboarding') {
        if (req.method === 'PUT') {
          const body = await readBody(req, 4096).catch(() => ({}))
          if (body?.action === 'profile' && panelIdentity(req).role !== 'admin') {
            return json(res, 403, {
              ok: false,
              error: { code: 'forbidden', message: '当前权限无法执行此操作' },
            })
          }
          try {
            const settings = new SettingsRepo()
            const user = onboardingUserOf(req)
            const state = loadOnboardingState(settings)
            let next
            if (body?.action === 'profile') {
              await applyUsageProfile({
                mode: body?.mode,
                persistRouting: (patch) => persistRoutingPatch(patch),
                settings,
                db: getDb(),
                distillFile: distillFile(),
                setDistill: (rules) => {
                  cfg.distill = rules
                },
              })
              next = setOnboardingProfile(state, user, body?.mode)
            } else {
              next = applyOnboardingAction(state, user, body?.action)
            }
            saveOnboardingState(settings, next)
          } catch (e) {
            if (e.code === 'invalid_action' || e.code === 'invalid_profile') {
              return json(res, 400, {
                ok: false,
                error: { message: String(e.message || e), code: e.code },
              })
            }
            throw e
          }
        }
        return json(res, 200, panel.ok(onboardingPayloadFor(req, ctx)))
      }
      if (p.startsWith('/api/panel/cluster/')) return ctx.clusterRoutes.handle(req, res, url)
      if (req.method === 'GET' && p === '/api/panel/database/metrics') {
        const bypass = url.searchParams.get('refresh') === '1'
        const entry = await snapshotDatabaseMetricsAsync({
          db: getDb(),
          pgPool: getPgPool(),
          usageCache: getUsageCache(),
          cacheRuntime: getCacheRuntime(),
          bypass,
          withMeta: true,
        })
        return sendCachedJson(req, res, 200, panel.ok(entry.value), {
          etag: entry.etag,
          cacheStatus: entry.cacheStatus,
        })
      }
      if (req.method === 'GET' && p === '/api/panel/version') {
        const refresh = ['1', 'true'].includes(String(url.searchParams.get('refresh') || '').toLowerCase())
        const status = await buildUpdateStatus({
          projectRoot: cfg?.paths?.project,
          currentVersion: runningVersion,
          upgrade: await readHostUpgradeStatus(),
          ...(refresh ? { cacheMs: 0 } : {}),
        })
        return json(res, 200, panel.ok(status))
      }
      if (req.method === 'GET' && p === '/api/panel/changelog') {
        const current = runningVersion
        const entries = loadChangelog(cfg?.paths?.project)
        return json(res, 200, panel.ok({ current, current_tag: `v${current}`, entries }))
      }
      if (req.method === 'POST' && p === '/api/panel/update') {
        const body = await readBody(req, 8192).catch(() => ({}))
        const result = await startHostUpgrade({
          projectRoot: cfg?.paths?.project,
          currentVersion: runningVersion,
          confirm: body?.confirm === true,
          version: body?.version,
        })
        if (result.error) {
          return json(res, result.status, {
            ok: false,
            error: result.error,
            data: result.data || null,
          })
        }
        return json(res, result.status, panel.ok(result.data))
      }
      if (req.method === 'GET' && p === '/api/panel/users') {
        const items = typeof panelUsers.listAsync === 'function' ? await panelUsers.listAsync() : panelUsers.list()
        const twoFactor = await twoFactorEnabledForAsync(items.map((item) => item.username))
        return json(
          res,
          200,
          panel.ok({ items: items.map((item) => ({ ...item, two_factor: !!twoFactor.get(item.username) })) }),
        )
      }
      // GET /api/panel/users/vms — admin-only (panel ACL denies other roles): one row per user, paged by user.
      if (req.method === 'GET' && p === '/api/panel/users/vms') {
        const [users, geminiOwners] = await Promise.all([
          typeof panelUsers.listAsync === 'function' ? panelUsers.listAsync() : panelUsers.list(),
          typeof ctx.geminiOwnersRepo?.ownerMapAsync === 'function'
            ? ctx.geminiOwnersRepo.ownerMapAsync()
            : ctx.geminiOwnersRepo?.ownerMap?.() || null,
        ])
        return json(
          res,
          200,
          panel.ok(
            buildUserVmDirectory({
              users,
              vms: listVms(cfg.paths.project, ctx.routingConfig),
              geminiOwners,
              q: url.searchParams.get('q'),
              ...parseUserVmPage(url.searchParams),
            }),
          ),
        )
      }
      if (req.method === 'POST' && p === '/api/panel/users') {
        const body = await readBody(req, 8192).catch(() => ({}))
        try {
          const createInput = {
            username: body.username || body.user,
            password: body.password || body.pass,
            role: body.role || 'user',
            enabled: body.enabled !== false,
            vm_create_quota: body.vm_create_quota,
            concurrency: body.concurrency,
          }
          const rec =
            typeof panelUsers.createAsync === 'function'
              ? await panelUsers.createAsync(createInput)
              : panelUsers.create(createInput)
          return json(res, 201, panel.ok({ item: publicUserView(rec) }))
        } catch (e) {
          const status = e.code === 'username_exists' ? 409 : 400
          return json(res, status, {
            ok: false,
            error: { message: String(e.message || e), code: e.code || 'create_failed' },
          })
        }
      }
      if (req.method === 'PATCH' && /^\/api\/panel\/users\/[^/]+$/.test(p)) {
        const id = p.split('/').pop()
        const body = await readBody(req, 8192).catch(() => ({}))
        try {
          const before =
            typeof panelUsers.getByIdAsync === 'function' ? await panelUsers.getByIdAsync(id) : panelUsers.getById(id)
          const rec =
            typeof panelUsers.updateAsync === 'function'
              ? await panelUsers.updateAsync(id, body || {}, { actorId: req.panelUserId })
              : panelUsers.update(id, body || {}, { actorId: req.panelUserId })
          if (!rec) return json(res, 404, { ok: false, error: { message: 'user not found' } })
          // Sessions cache the role from login time, so a role or enable change must log them out.
          if (before && (before.role !== rec.role || !!before.enabled !== !!rec.enabled)) {
            await revokeUserSessionsAsync(rec.username)
          } else if (body?.password) {
            await revokeUserSessionsAsync(rec.username, { exceptToken: extractPanelToken(req) })
          }
          return json(res, 200, panel.ok({ item: publicUserView(rec) }))
        } catch (e) {
          const status = e.code === 'last_admin' || e.code === 'self_disable' ? 409 : 400
          return json(res, status, {
            ok: false,
            error: { message: String(e.message || e), code: e.code || 'update_failed' },
          })
        }
      }
      if (req.method === 'DELETE' && /^\/api\/panel\/users\/[^/]+$/.test(p)) {
        const id = p.split('/').pop()
        const existing =
          typeof panelUsers.getByIdAsync === 'function' ? await panelUsers.getByIdAsync(id) : panelUsers.getById(id)
        try {
          const ok =
            typeof panelUsers.removeAsync === 'function'
              ? await panelUsers.removeAsync(id, { actorId: req.panelUserId })
              : panelUsers.remove(id, { actorId: req.panelUserId })
          if (!ok) return json(res, 404, { ok: false, error: { message: 'user not found' } })
          if (existing?.username) await revokeUserSessionsAsync(existing.username)
          return json(res, 200, { ok: true, deleted: id })
        } catch (e) {
          const status = e.code === 'last_admin' || e.code === 'self_delete' ? 409 : 400
          return json(res, status, {
            ok: false,
            error: { message: String(e.message || e), code: e.code || 'delete_failed' },
          })
        }
      }
      if (req.method === 'DELETE' && /^\/api\/panel\/users\/[^/]+\/2fa$/.test(p)) {
        // Admin unlock for a user who lost both the authenticator and the
        // recovery codes. 2FA is cleared, so the next sign-in is password-only.
        const id = p.split('/')[4]
        const target =
          typeof panelUsers.getByIdAsync === 'function' ? await panelUsers.getByIdAsync(id) : panelUsers.getById(id)
        if (!target) return json(res, 404, { ok: false, error: { message: 'user not found', code: 'not_found' } })
        const reset = await disableTwoFactorAsync(target.username)
        // Sessions predating the reset keep a second factor the account no
        // longer has; make the user sign in again.
        await revokeUserSessionsAsync(target.username)
        return json(res, 200, panel.ok({ username: target.username, reset }))
      }
      if (req.method === 'GET' && p === '/api/panel/vm-pools') {
        const poolRepoOpts = apiKeyStore?._pgPool ? { pgPool: apiKeyStore._pgPool } : undefined
        return json(res, 200, panel.ok({ pools: await vmPoolsFor(apiKeyStore.db, poolRepoOpts).listAsync() }))
      }
      if (req.method === 'POST' && p === '/api/panel/vm-pools') {
        const body = await readBody(req, 64 * 1024).catch(() => ({}))
        try {
          const allVms = listVms(cfg.paths.project)
          const poolRepoOpts = apiKeyStore?._pgPool ? { pgPool: apiKeyStore._pgPool } : undefined
          const pool = await createVmPoolAsync(vmPoolsFor(apiKeyStore.db, poolRepoOpts), body || {}, allVms, {
            afterTx: (client, created) => syncVmPoolToSchedulerPoolPgTx(client, 'upsert', created, allVms),
            syncAfterTx: (created) => syncVmPoolToSchedulerPool(apiKeyStore.db, 'upsert', created, allVms),
          })
          notifySchedulerConfigChanged('panel_vm_pool_create')
          return json(res, 201, panel.ok({ pool }))
        } catch (e) {
          return json(res, vmPoolHttpStatus(e.code), {
            ok: false,
            error: { message: String(e.message || e), code: e.code || 'create_failed' },
          })
        }
      }
      if (req.method === 'PATCH' && /^\/api\/panel\/vm-pools\/[^/]+$/.test(p)) {
        const id = decodeURIComponent(p.split('/').pop())
        const body = await readBody(req, 64 * 1024).catch(() => ({}))
        try {
          const allVms = listVms(cfg.paths.project)
          const poolRepoOpts = apiKeyStore?._pgPool ? { pgPool: apiKeyStore._pgPool } : undefined
          const pool = await updateVmPoolAsync(vmPoolsFor(apiKeyStore.db, poolRepoOpts), id, body || {}, allVms, {
            afterTx: (client, updated) => syncVmPoolToSchedulerPoolPgTx(client, 'upsert', updated, allVms),
            syncAfterTx: (updated) => syncVmPoolToSchedulerPool(apiKeyStore.db, 'upsert', updated, allVms),
          })
          if (!pool) return json(res, 404, { ok: false, error: { message: '账号池不存在', code: 'vm_pool_not_found' } })
          notifySchedulerConfigChanged('panel_vm_pool_update')
          return json(res, 200, panel.ok({ pool }))
        } catch (e) {
          return json(res, vmPoolHttpStatus(e.code), {
            ok: false,
            error: { message: String(e.message || e), code: e.code || 'update_failed' },
          })
        }
      }
      if (req.method === 'DELETE' && /^\/api\/panel\/vm-pools\/[^/]+$/.test(p)) {
        const id = decodeURIComponent(p.split('/').pop())
        try {
          const poolRepoOpts = apiKeyStore?._pgPool ? { pgPool: apiKeyStore._pgPool } : undefined
          const result = await deleteVmPoolAsync(vmPoolsFor(apiKeyStore.db, poolRepoOpts), id, {
            afterTx: (client) => syncVmPoolToSchedulerPoolPgTx(client, 'delete', { id }),
            syncAfterTx: () => syncVmPoolToSchedulerPool(apiKeyStore.db, 'delete', { id }),
          })
          if (!result.ok) {
            return json(res, vmPoolHttpStatus(result.error), {
              ok: false,
              error: {
                message: result.error === 'vm_pool_in_use' ? '仍有密钥绑定该账号池' : '账号池不存在',
                code: result.error,
                keys: result.keys,
              },
            })
          }
          notifySchedulerConfigChanged('panel_vm_pool_delete')
          return json(res, 200, { ok: true, deleted: id })
        } catch (e) {
          return json(res, vmPoolHttpStatus(e.code), {
            ok: false,
            error: { message: String(e.message || e), code: e.code || 'delete_failed' },
          })
        }
      }
      if (req.method === 'GET' && p === '/api/panel/api-keys') {
        const ident = panelIdentity(req)
        const filterOwner = ident.role === 'admin' ? normalizeOwnerId(url.searchParams.get('owner_id')) : null
        const filterAfoUser = ident.role === 'admin' ? normalizeOwnerId(url.searchParams.get('afo_user_id')) : null
        const filterAfoRoleRaw = ident.role === 'admin' ? url.searchParams.get('afo_key_role') : null
        const filterAfoRole =
          filterAfoRoleRaw != null && String(filterAfoRoleRaw).trim() !== ''
            ? String(filterAfoRoleRaw).trim().toLowerCase()
            : null
        const bypass = url.searchParams.get('refresh') === '1'
        const entry = await getCacheRuntime().dashboard.getOrSetSWRWithMeta(
          'panel',
          {
            ep: 'api-keys',
            scope: cacheScopeOf(apiKeyStore?.db || resolvePanelDb()),
            delegated: req[INTEGRATION_DELEGATED] === true,
            apiKeyKind: req.apiKeyKind || null,
            role: ident.role,
            panelUserId: normalizeOwnerId(req.panelUserId),
            filterOwner,
            filterAfoUser,
            filterAfoRole,
          },
          async () => {
            const keyMetaMap = afoKeyMetaStore.getAllMap()
            const liveInflightByKey = new Map()
            try {
              const liveLogs = getCacheRuntime()?.liveLogs
              if (liveLogs && typeof liveLogs.listLiveAndRecent === 'function') {
                const liveRows = await liveLogs.listLiveAndRecent({ limit: 500, includeRecent: false })
                for (const item of Array.isArray(liveRows) ? liveRows : []) {
                  if (item?.in_flight && item.api_key_id) {
                    const kid = String(item.api_key_id)
                    liveInflightByKey.set(kid, (liveInflightByKey.get(kid) || 0) + 1)
                  }
                }
              }
            } catch {}
            let mine
            let rawById = null
            if (typeof apiKeyStore?.repo?.listAsync === 'function' || typeof apiKeyStore?.repo?.list === 'function') {
              const rawList =
                typeof apiKeyStore.repo.listAsync === 'function'
                  ? await apiKeyStore.repo.listAsync()
                  : apiKeyStore.repo.list()
              let vmPoolNames = null
              const getVmPoolNames = async () => {
                if (vmPoolNames) return vmPoolNames
                vmPoolNames = new Map()
                try {
                  for (const pool of await new VmPoolsRepo(apiKeyStore.db).listAsync()) {
                    vmPoolNames.set(pool.id, pool.name)
                  }
                } catch {}
                return vmPoolNames
              }
              rawById = new Map()
              mine = []
              for (const raw of rawList) {
                const rec = typeof apiKeyStore._overlayDbRecord === 'function' ? apiKeyStore._overlayDbRecord(raw) : raw
                if (!panelOwnsKey(req, rec)) continue
                const view = attachAfoKeyMeta(publicKeyView(rec, { reveal: false }), keyMetaMap.get(rec.id) || null)
                if (filterOwner && normalizeOwnerId(view.owner_id) !== filterOwner) continue
                if (filterAfoUser && normalizeOwnerId(view.afo_user_id) !== filterAfoUser) continue
                if (filterAfoRole && view.afo_key_role !== filterAfoRole) continue
                view.inflight = Math.max(apiKeyStore.inflight?.get?.(rec.id) || 0, liveInflightByKey.get(rec.id) || 0)
                if (view.vm_pool_id) view.vm_pool_name = (await getVmPoolNames()).get(view.vm_pool_id) || null
                rawById.set(rec.id, rec)
                mine.push(view)
              }
            } else {
              const snap =
                typeof apiKeyStore.snapshotAsync === 'function'
                  ? await apiKeyStore.snapshotAsync()
                  : apiKeyStore.snapshot()
              mine = (snap.keys || [])
                .filter((key) => panelOwnsKey(req, key))
                .map((key) => attachAfoKeyMeta(key, keyMetaMap.get(key.id) || null))
                .filter(
                  (key) =>
                    (!filterOwner || normalizeOwnerId(key.owner_id) === filterOwner) &&
                    (!filterAfoUser || normalizeOwnerId(key.afo_user_id) === filterAfoUser) &&
                    (!filterAfoRole || key.afo_key_role === filterAfoRole),
                )
                .map((key) => ({
                  ...key,
                  inflight: Math.max(Number(key.inflight) || 0, liveInflightByKey.get(key.id) || 0),
                }))
            }
            const enrichedKeys = enrichApiKeyViewsWithPools(apiKeyStore.db, mine, rawById)
            return {
              ok: true,
              total: enrichedKeys.length,
              active: enrichedKeys.filter((k) => k.status === 'active').length,
              keys: enrichedKeys,
            }
          },
          { freshTtlMs: 5_000, ttlMs: 15_000, bypass },
        )
        return sendCachedJson(req, res, 200, entry.value, { etag: entry.etag, cacheStatus: entry.cacheStatus })
      }
      if (req.method === 'GET' && /^\/api\/panel\/api-keys\/[^/]+\/stats$/.test(p)) {
        const id = p.split('/')[4]
        if (await denyIfUserMissesKeyAsync(req, res, { apiKeyStore, json, keyId: id })) return true
        const rec =
          typeof apiKeyStore.getByIdAsync === 'function' ? await apiKeyStore.getByIdAsync(id) : apiKeyStore.getById(id)
        if (!rec) return json(res, 404, { ok: false, error: { message: 'api key not found' } })
        const usage_stats = requestLog?.keyUsageStats?.({ apiKeyId: id, days: 30 }) || null
        const [item] = enrichApiKeyViewsWithPools(
          apiKeyStore.db,
          [publicKeyView(rec, { reveal: false })],
          new Map([[rec.id, rec]]),
        )
        return json(res, 200, { ok: true, item, usage_stats })
      }
      if (req.method === 'POST' && p === '/api/panel/api-keys') {
        const body = await readBody(req, API_KEY_BODY_MAX).catch(() => ({}))
        const ident = panelIdentity(req)
        if (ident.role !== 'admin' && normalizeGroupType(body?.group_type) === 'gemini') {
          return json(res, 403, {
            ok: false,
            error: { code: 'gemini_key_forbidden', message: '只有管理员可以生成 Gemini 密钥' },
          })
        }
        const hasAdminPoolFields =
          (body?.vm_pool_id != null && String(body.vm_pool_id).trim() !== '') ||
          (body?.default_pool_id != null && String(body.default_pool_id).trim() !== '') ||
          (Array.isArray(body?.allowed_pool_ids) && body.allowed_pool_ids.length > 0) ||
          body?.pool_binding_mode === 'strict_pool'
        if (ident.role !== 'admin' && hasAdminPoolFields) {
          return json(res, 403, {
            ok: false,
            error: { code: 'key_pool_forbidden', message: '只有管理员可以设置账号池' },
          })
        }
        if (
          ident.role !== 'admin' &&
          (isMixedOrApiCategory(body?.category) ||
            String(body?.format || '')
              .trim()
              .toLowerCase() === 'api')
        ) {
          return json(res, 403, {
            ok: false,
            error: { code: 'key_category_forbidden', message: '只有管理员可以创建 API 直连密钥' },
          })
        }
        const input = normalizePanelApiKeyInput(body, req)
        if (!input.user_id && req.apiKeyKind !== 'master') {
          return json(res, 403, {
            ok: false,
            error: { code: 'key_owner_required', message: 'API key owner is required' },
          })
        }
        try {
          const schedPoolsRepo = new SchedulerPoolsRepo(apiKeyStore.db)
          const hasUnifiedPoolFields =
            Object.hasOwn(body || {}, 'pool_binding_mode') ||
            Object.hasOwn(body || {}, 'default_pool_id') ||
            Object.hasOwn(body || {}, 'allowed_pool_ids')
          const poolBinding =
            ident.role === 'admin' && hasUnifiedPoolFields
              ? normalizeKeyPoolBindingInput(body || {}, { partial: false, poolsRepo: schedPoolsRepo })
              : null
          const createBody = { ...(body || {}) }
          if (ident.role === 'admin') {
            const hasCat = createBody.category != null && String(createBody.category).trim() !== ''
            const formatCat = reconcileAfoFormatCategory({
              format: createBody.format,
              hasFormat: Object.hasOwn(createBody, 'format'),
              category: createBody.category,
              hasCategory: hasCat,
            })
            if (formatCat.autoSelected) createBody.category = formatCat.category
          }
          const tierCfg =
            ident.role === 'admin'
              ? normalizeMultiTierKeyConfig({ ...createBody, user_id: input.user_id }, { partial: false })
              : {
                  permission_tier: 'platform',
                  owner_id: null,
                  category: 'oauth',
                  allowed_endpoints: [],
                  allowed_gemini_envs: [],
                }
          const isApi = isApiCategory(tierCfg.category)
          const allowsEndpoint = isMixedOrApiCategory(tierCfg.category)
          const reqGroupType = normalizeGroupType(body?.group_type)
          const scopeInput = {
            group_type:
              poolBinding?.pool_binding_mode === 'strict_pool' && reqGroupType !== 'gemini' ? 'all' : body?.group_type,
            allowed_vms: poolBinding?.pool_binding_mode === 'strict_pool' ? [] : body?.allowed_vms,
            category: tierCfg.category,
            permission_tier: tierCfg.permission_tier,
            owner_id: tierCfg.owner_id,
          }
          if (ident.role === 'admin' && poolBinding) {
            scopeInput.vm_pool_id =
              reqGroupType !== 'gemini' &&
              poolBinding.default_pool_id &&
              /^pool_[a-f0-9]{8}$/.test(poolBinding.default_pool_id)
                ? poolBinding.default_pool_id
                : null
          } else if (ident.role === 'admin' && Object.prototype.hasOwnProperty.call(body || {}, 'vm_pool_id')) {
            scopeInput.vm_pool_id = body.vm_pool_id
          }
          const hasPoolBinding = Boolean(
            poolBinding &&
              (poolBinding.pool_binding_mode === 'strict_pool' ||
                poolBinding.default_pool_id ||
                poolBinding.allowed_pool_ids.length > 0),
          )
          const scope = normalizeKeyScope(scopeInput, { isApi, hasPoolBinding })
          const pools = vmPoolsFor(apiKeyStore.db)
          const validEndpointId = validateKeyEndpoint(input.api_endpoint_id, allowsEndpoint)
          if (!isApi) {
            if (scope.vm_pool_id && !schedPoolsRepo.get(scope.vm_pool_id)) {
              await assertVmPoolExistsAsync(pools, scope.vm_pool_id)
            } else if (!scope.vm_pool_id && !hasPoolBinding) {
              assertVmScope(keyScopeVms(req), scope)
            }
          }
          const afoCfg = afoBackendModeStore.getConfig()
          const parsedAfoMeta =
            ident.role === 'admin'
              ? parseAfoKeyMetaInput(body || {}, { defaultUserId: tierCfg.owner_id || input.user_id || null })
              : { present: false, meta: null }
          const isAfoBuyerKey = Boolean(afoCfg.enabled && parsedAfoMeta.present && parsedAfoMeta.meta?.role === 'buyer')
          const enforceMultiTierOwnership =
            req[INTEGRATION_DELEGATED] === true ||
            Object.hasOwn(body || {}, 'permission_tier') ||
            Object.hasOwn(body || {}, 'owner_id') ||
            tierCfg.allowed_endpoints.length > 0 ||
            tierCfg.allowed_gemini_envs.length > 0 ||
            Boolean(validEndpointId)
          if (ident.role === 'admin' && (enforceMultiTierOwnership || isAfoBuyerKey)) {
            const policy = keyTierPolicyFromRecord({
              permission_tier: tierCfg.permission_tier,
              owner_id: tierCfg.owner_id,
              category: tierCfg.category,
              group_type: scope.group_type,
              allowed_vms: scope.allowed_vms,
              vm_pool_id: scope.vm_pool_id,
              api_endpoint_id: validEndpointId,
              allowed_endpoints: tierCfg.allowed_endpoints,
              allowed_gemini_envs: tierCfg.allowed_gemini_envs,
            })
            const [endpointsList, geminiOwnerMap] = await Promise.all([
              typeof apiEndpointStore?.listRawAsync === 'function'
                ? apiEndpointStore.listRawAsync()
                : apiEndpointStore?.listRaw?.() || [],
              typeof ctx.geminiOwnersRepo?.ownerMapAsync === 'function'
                ? ctx.geminiOwnersRepo.ownerMapAsync()
                : ctx.geminiOwnersRepo?.ownerMap?.() || null,
            ])
            if (isAfoBuyerKey) {
              assertAfoBuyerKeyResourcePins({
                vms: listVms(cfg.paths.project),
                endpoints: endpointsList,
                geminiEnvs: afoCfg.gemini_mock ? geminiMockStore.list() : [],
                supplierTagStore,
                policy: {
                  ...policy,
                  default_pool_id: poolBinding?.default_pool_id ?? null,
                  allowed_pool_ids: poolBinding?.allowed_pool_ids ?? [],
                },
              })
            } else {
              const keyOwnerScope = ownerScopeFromApiKey(
                { owner_id: policy.owner_id, user_id: input.user_id, permission_tier: policy.permission_tier },
                { ownerRole: ident.role },
              )
              assertKeyResourceOwnership({
                vms: listVms(cfg.paths.project),
                endpoints: endpointsList,
                geminiOwnerMap,
                policy: {
                  ...policy,
                  default_pool_id: poolBinding?.default_pool_id ?? null,
                  allowed_pool_ids: poolBinding?.allowed_pool_ids ?? [],
                },
                ownerScope: keyOwnerScope,
              })
            }
          }
          const defaultConc = Number(
            ctx.routingConfig?.concurrency?.default_key_concurrency ??
              ctx.routingConfig?.concurrency?.default_max_per_account ??
              20,
          )
          const createInput = {
            name: body?.name,
            key: body?.key || body?.custom_key || undefined,
            category: tierCfg.category,
            permission_tier: tierCfg.permission_tier,
            owner_id: tierCfg.owner_id,
            api_endpoint_id: validEndpointId,
            allowed_endpoints: tierCfg.allowed_endpoints,
            allowed_gemini_envs: tierCfg.allowed_gemini_envs,
            device_id_trust: input.device_id_trust,
            user_id: input.user_id,
            group_id: input.group_id,
            group_type: scope.group_type,
            allowed_vms: scope.allowed_vms,
            vm_pool_id: scope.vm_pool_id,
            has_pool_binding: hasPoolBinding,
            allowed_models: body?.allowed_models,
            max_concurrency: body?.max_concurrency ?? defaultConc,
            default_concurrency: defaultConc,
            quota_requests: input.quota_requests,
            quota: input.quota,
            rate_limit_5h: body?.rate_limit_5h,
            rate_limit_1d: body?.rate_limit_1d,
            rate_limit_7d: body?.rate_limit_7d,
            rpm: body?.rpm ?? body?.rate_limit_rpm,
            expires_at:
              body?.expires_at ||
              (body?.expires_in_days
                ? new Date(Date.now() + Number(body.expires_in_days) * 86400_000).toISOString()
                : null),
          }
          const rec =
            typeof apiKeyStore.createAsync === 'function'
              ? await apiKeyStore.createAsync(createInput)
              : apiKeyStore.create(createInput)
          const savedAfoMeta =
            parsedAfoMeta.present && parsedAfoMeta.meta ? afoKeyMetaStore.set(rec.id, parsedAfoMeta.meta) : null
          if (ident.role === 'admin' && poolBinding) {
            schedPoolsRepo.setKeyBindings(rec.id, poolBinding.allowed_pool_ids, {
              defaultPoolId: poolBinding.default_pool_id,
              bindingMode: poolBinding.pool_binding_mode,
            })
            apiKeyStore.reload()
          } else if (ident.role === 'admin' && scope.vm_pool_id && schedPoolsRepo.get(scope.vm_pool_id)) {
            schedPoolsRepo.setKeyBindings(rec.id, [scope.vm_pool_id], {
              defaultPoolId: scope.vm_pool_id,
              bindingMode: 'legacy_scope',
            })
            apiKeyStore.reload()
          }
          invalidateApiKeyPoolCache(apiKeyStore, rec)
          const latestRec =
            (typeof apiKeyStore.getByIdAsync === 'function'
              ? await apiKeyStore.getByIdAsync(rec.id)
              : apiKeyStore.getById(rec.id)) || rec
          const baseView = attachAfoKeyMeta(
            publicKeyView({ ...latestRec, _plain_key: rec._plain_key }, { reveal: true }),
            savedAfoMeta,
          )
          const [item] = enrichApiKeyViewsWithPools(apiKeyStore.db, [baseView], new Map([[latestRec.id, latestRec]]))
          return json(res, 201, {
            ok: true,
            item,
            note: 'plaintext stays recoverable via POST /api/panel/api-keys/:id/reveal',
          })
        } catch (e) {
          const status = Number.isInteger(e.status) ? e.status : vmPoolHttpStatus(e.code)
          return json(res, status, {
            ok: false,
            error: { message: String(e.message || e), code: e.code || 'create_failed' },
          })
        }
      }
      if (req.method === 'PATCH' && /^\/api\/panel\/api-keys\/[^/]+$/.test(p)) {
        const id = p.split('/').pop()
        if (await denyIfUserMissesKeyAsync(req, res, { apiKeyStore, json, keyId: id })) return true
        const body = await readBody(req, API_KEY_BODY_MAX).catch(() => ({}))
        const ident = panelIdentity(req)
        const currentRec =
          typeof apiKeyStore.getByIdAsync === 'function' ? await apiKeyStore.getByIdAsync(id) : apiKeyStore.getById(id)
        if (
          ident.role !== 'admin' &&
          (normalizeGroupType(body?.group_type) === 'gemini' || currentRec?.group_type === 'gemini')
        ) {
          return json(res, 403, {
            ok: false,
            error: { code: 'gemini_key_forbidden', message: '只有管理员可以修改 Gemini 密钥' },
          })
        }
        const hasAdminPoolPatch =
          (body?.vm_pool_id != null && String(body.vm_pool_id).trim() !== '') ||
          (body?.default_pool_id != null && String(body.default_pool_id).trim() !== '') ||
          (Array.isArray(body?.allowed_pool_ids) && body.allowed_pool_ids.length > 0) ||
          body?.pool_binding_mode === 'strict_pool' ||
          (currentRec?.pool_binding_mode === 'strict_pool' &&
            (Object.hasOwn(body || {}, 'pool_binding_mode') ||
              Object.hasOwn(body || {}, 'default_pool_id') ||
              Object.hasOwn(body || {}, 'allowed_pool_ids')))
        if (ident.role !== 'admin' && hasAdminPoolPatch) {
          return json(res, 403, {
            ok: false,
            error: { code: 'key_pool_forbidden', message: '只有管理员可以设置账号池' },
          })
        }
        if (
          ident.role !== 'admin' &&
          (isMixedOrApiCategory(body?.category) ||
            String(body?.format || '')
              .trim()
              .toLowerCase() === 'api')
        ) {
          return json(res, 403, {
            ok: false,
            error: { code: 'key_category_forbidden', message: '只有管理员可以创建 API 直连密钥' },
          })
        }
        try {
          const schedPoolsRepo = new SchedulerPoolsRepo(apiKeyStore.db)
          const hasUnifiedPoolPatch =
            Object.hasOwn(body || {}, 'pool_binding_mode') ||
            Object.hasOwn(body || {}, 'default_pool_id') ||
            Object.hasOwn(body || {}, 'allowed_pool_ids')
          const poolBinding =
            ident.role === 'admin' && hasUnifiedPoolPatch
              ? normalizeKeyPoolBindingInput(body || {}, {
                  current: currentRec,
                  partial: true,
                  poolsRepo: schedPoolsRepo,
                })
              : null
          const input = normalizePanelApiKeyInput(body || {}, req)
          const existingAfoMeta = afoKeyMetaStore.get(id)
          const patchBody = { ...(body || {}) }
          if (ident.role === 'admin') {
            const hasCat = patchBody.category != null && String(patchBody.category).trim() !== ''
            const formatCat = reconcileAfoFormatCategory({
              format: patchBody.format,
              existingFormat: existingAfoMeta?.format ?? null,
              hasFormat: Object.hasOwn(patchBody, 'format'),
              category: patchBody.category,
              hasCategory: hasCat,
              currentCategory: currentRec?.category ?? null,
            })
            if (formatCat.autoSelected) patchBody.category = formatCat.category
          }
          const tierCfg =
            ident.role === 'admin'
              ? normalizeMultiTierKeyConfig(
                  { ...patchBody, user_id: currentRec?.user_id },
                  { partial: true, current: currentRec },
                )
              : null
          const effectiveCategory = tierCfg ? tierCfg.category : (patchBody?.category ?? currentRec?.category)
          const isApi = isApiCategory(effectiveCategory)
          const allowsEndpoint = isMixedOrApiCategory(effectiveCategory)
          if (Object.hasOwn(input, 'api_endpoint_id')) {
            input.api_endpoint_id = validateKeyEndpoint(
              input.api_endpoint_id,
              allowsEndpoint,
              currentRec?.api_endpoint_id,
            )
          }
          const reqGroupType = normalizeGroupType(body?.group_type ?? currentRec?.group_type)
          const scopeInput = {
            group_type:
              poolBinding?.pool_binding_mode === 'strict_pool' && reqGroupType !== 'gemini' ? 'all' : body?.group_type,
            allowed_vms: poolBinding?.pool_binding_mode === 'strict_pool' ? [] : body?.allowed_vms,
            category: effectiveCategory || 'oauth',
            ...(tierCfg ? { permission_tier: tierCfg.permission_tier, owner_id: tierCfg.owner_id } : {}),
          }
          if (ident.role === 'admin' && poolBinding) {
            scopeInput.vm_pool_id =
              reqGroupType !== 'gemini' &&
              poolBinding.default_pool_id &&
              /^pool_[a-f0-9]{8}$/.test(poolBinding.default_pool_id)
                ? poolBinding.default_pool_id
                : null
          } else if (ident.role === 'admin' && Object.prototype.hasOwnProperty.call(body || {}, 'vm_pool_id')) {
            scopeInput.vm_pool_id = body.vm_pool_id
          }
          const effectiveHasPoolBinding = poolBinding
            ? Boolean(
                poolBinding.pool_binding_mode === 'strict_pool' ||
                  poolBinding.default_pool_id ||
                  poolBinding.allowed_pool_ids.length > 0,
              )
            : Boolean(currentRec?.default_pool_id || currentRec?.pool_binding_mode === 'strict_pool')
          const scope = normalizeKeyScope(scopeInput, {
            partial: true,
            current: currentRec,
            isApi,
            hasPoolBinding: effectiveHasPoolBinding,
          })
          if (scope) {
            if (ident.role !== 'admin' && currentRec?.vm_pool_id) {
              scope.vm_pool_id = currentRec.vm_pool_id
            }
            const pools = vmPoolsFor(apiKeyStore.db)
            if (!isApi) {
              if (scope.vm_pool_id && !schedPoolsRepo.get(scope.vm_pool_id)) {
                await assertVmPoolExistsAsync(pools, scope.vm_pool_id)
              } else if (!scope.vm_pool_id && !effectiveHasPoolBinding) {
                assertVmScope(keyScopeVms(req), scope)
              }
            }
            input.group_type = scope.group_type
            input.allowed_vms = scope.allowed_vms
            input.vm_pool_id = scope.vm_pool_id
            input.has_pool_binding = effectiveHasPoolBinding
          }
          const afoCfg = afoBackendModeStore.getConfig()
          const parsedAfoMeta =
            ident.role === 'admin'
              ? parseAfoKeyMetaInput(body || {}, { existing: existingAfoMeta, defaultUserId: currentRec?.owner_id })
              : { present: false, meta: existingAfoMeta }
          const effectiveAfoMeta = parsedAfoMeta.present ? parsedAfoMeta.meta : existingAfoMeta
          const isAfoBuyerKey = Boolean(afoCfg.enabled && effectiveAfoMeta?.role === 'buyer')
          if (tierCfg) {
            input.permission_tier = tierCfg.permission_tier
            input.owner_id = tierCfg.owner_id
            input.category = tierCfg.category
            input.allowed_endpoints = tierCfg.allowed_endpoints
            input.allowed_gemini_envs = tierCfg.allowed_gemini_envs
            if (isAfoBuyerKey) {
              // Fail-closed invariant: an AFO buyer key can never be escalated via PATCH to platform tier or foreign owner.
              const buyerUid = effectiveAfoMeta?.afo_user_id || null
              const expectedOwner = buyerUid ? afoBuyerOwnerId(buyerUid) : currentRec?.owner_id || null
              input.permission_tier = 'tenant'
              if (expectedOwner) input.owner_id = expectedOwner
            }
            const enforceMultiTierOwnership =
              req[INTEGRATION_DELEGATED] === true ||
              Object.hasOwn(body || {}, 'permission_tier') ||
              Object.hasOwn(body || {}, 'owner_id') ||
              Object.hasOwn(body || {}, 'allowed_endpoints') ||
              Object.hasOwn(body || {}, 'allowed_gemini_envs') ||
              Object.hasOwn(body || {}, 'api_endpoint_id') ||
              Boolean(currentRec?.owner_id) ||
              (currentRec?.permission_tier && currentRec.permission_tier !== 'platform')
            if (enforceMultiTierOwnership || isAfoBuyerKey) {
              const policy = keyTierPolicyFromRecord({
                ...currentRec,
                ...input,
                group_type: input.group_type ?? currentRec?.group_type,
                allowed_vms: input.allowed_vms ?? currentRec?.allowed_vms,
                vm_pool_id: Object.hasOwn(input, 'vm_pool_id') ? input.vm_pool_id : currentRec?.vm_pool_id,
                api_endpoint_id: Object.hasOwn(input, 'api_endpoint_id')
                  ? input.api_endpoint_id
                  : currentRec?.api_endpoint_id,
              })
              const [endpointsList, geminiOwnerMap] = await Promise.all([
                typeof apiEndpointStore?.listRawAsync === 'function'
                  ? apiEndpointStore.listRawAsync()
                  : apiEndpointStore?.listRaw?.() || [],
                typeof ctx.geminiOwnersRepo?.ownerMapAsync === 'function'
                  ? ctx.geminiOwnersRepo.ownerMapAsync()
                  : ctx.geminiOwnersRepo?.ownerMap?.() || null,
              ])
              if (isAfoBuyerKey) {
                assertAfoBuyerKeyResourcePins({
                  vms: listVms(cfg.paths.project),
                  endpoints: endpointsList,
                  geminiEnvs: afoCfg.gemini_mock ? geminiMockStore.list() : [],
                  supplierTagStore,
                  policy: {
                    ...policy,
                    default_pool_id: poolBinding?.default_pool_id ?? currentRec?.default_pool_id ?? null,
                    allowed_pool_ids: poolBinding?.allowed_pool_ids ?? [],
                  },
                })
              } else {
                const keyOwnerScope = ownerScopeFromApiKey(
                  { owner_id: policy.owner_id, user_id: currentRec?.user_id, permission_tier: policy.permission_tier },
                  { ownerRole: ident.role },
                )
                assertKeyResourceOwnership({
                  vms: listVms(cfg.paths.project),
                  endpoints: endpointsList,
                  geminiOwnerMap,
                  policy: {
                    ...policy,
                    default_pool_id: poolBinding?.default_pool_id ?? currentRec?.default_pool_id ?? null,
                    allowed_pool_ids: poolBinding?.allowed_pool_ids ?? [],
                  },
                  ownerScope: keyOwnerScope,
                })
              }
            }
          }
          const rec =
            typeof apiKeyStore.updateAsync === 'function'
              ? await apiKeyStore.updateAsync(id, input)
              : apiKeyStore.update(id, input)
          if (!rec) {
            return json(res, 404, { ok: false, error: { message: 'api key not found' } })
          }
          let savedAfoMeta = existingAfoMeta
          if (parsedAfoMeta.present) {
            savedAfoMeta = parsedAfoMeta.clear
              ? afoKeyMetaStore.remove(id)
              : afoKeyMetaStore.set(id, parsedAfoMeta.meta)
          }
          if (ident.role === 'admin' && poolBinding) {
            schedPoolsRepo.setKeyBindings(rec.id, poolBinding.allowed_pool_ids, {
              defaultPoolId: poolBinding.default_pool_id,
              bindingMode: poolBinding.pool_binding_mode,
            })
            apiKeyStore.reload()
          } else if (ident.role === 'admin' && Object.hasOwn(body || {}, 'vm_pool_id')) {
            const legacyId = scope?.vm_pool_id ?? null
            if (legacyId && schedPoolsRepo.get(legacyId)) {
              schedPoolsRepo.setKeyBindings(rec.id, [legacyId], {
                defaultPoolId: legacyId,
                bindingMode: currentRec?.pool_binding_mode || 'legacy_scope',
              })
              apiKeyStore.reload()
            } else if (!legacyId) {
              schedPoolsRepo.setKeyBindings(rec.id, [], {
                defaultPoolId: null,
                bindingMode: currentRec?.pool_binding_mode === 'strict_pool' ? 'strict_pool' : 'legacy_scope',
              })
              apiKeyStore.reload()
            }
          }
          invalidateApiKeyPoolCache(apiKeyStore, rec)
          const latestRec =
            (typeof apiKeyStore.getByIdAsync === 'function'
              ? await apiKeyStore.getByIdAsync(rec.id)
              : apiKeyStore.getById(rec.id)) || rec
          const [item] = enrichApiKeyViewsWithPools(
            apiKeyStore.db,
            [attachAfoKeyMeta(publicKeyView(latestRec, { reveal: false }), savedAfoMeta)],
            new Map([[latestRec.id, latestRec]]),
          )
          return json(res, 200, { ok: true, item })
        } catch (e) {
          const status = Number.isInteger(e.status) ? e.status : vmPoolHttpStatus(e.code)
          return json(res, status, {
            ok: false,
            error: { message: String(e.message || e), code: e.code },
          })
        }
      }
      if (req.method === 'POST' && /^\/api\/panel\/api-keys\/[^/]+\/reveal$/.test(p)) {
        const id = p.split('/')[4]
        if (await denyIfUserMissesKeyAsync(req, res, { apiKeyStore, json, keyId: id })) return true
        const out =
          typeof apiKeyStore.revealAsync === 'function' ? await apiKeyStore.revealAsync(id) : apiKeyStore.reveal(id)
        if (!out) return json(res, 404, { ok: false, error: { message: 'api key not found' } })
        if (!out.ok) {
          return json(res, 409, {
            ok: false,
            error: { message: '该密钥只留了哈希，无法还原明文；请换新', code: out.code },
          })
        }
        return json(res, 200, { ok: true, id: out.id, name: out.name, key: out.key })
      }
      if (req.method === 'POST' && /^\/api\/panel\/api-keys\/[^/]+\/rotate$/.test(p)) {
        const id = p.split('/')[4]
        if (await denyIfUserMissesKeyAsync(req, res, { apiKeyStore, json, keyId: id })) return true
        try {
          const rec =
            typeof apiKeyStore.rotateAsync === 'function' ? await apiKeyStore.rotateAsync(id) : apiKeyStore.rotate(id)
          if (!rec) return json(res, 404, { ok: false, error: { message: 'api key not found' } })
          return json(res, 200, { ok: true, item: publicKeyView(rec, { reveal: true }) })
        } catch (e) {
          return json(res, 400, {
            ok: false,
            error: { message: String(e.message || e), code: e.code || 'rotate_failed' },
          })
        }
      }
      if (req.method === 'POST' && /^\/api\/panel\/api-keys\/[^/]+\/reset-quota$/.test(p)) {
        const id = p.split('/')[4]
        if (await denyIfUserMissesKeyAsync(req, res, { apiKeyStore, json, keyId: id })) return true
        const rec =
          typeof apiKeyStore.updateAsync === 'function'
            ? await apiKeyStore.updateAsync(id, { reset_quota: true })
            : apiKeyStore.update(id, { reset_quota: true })
        if (!rec) return json(res, 404, { ok: false, error: { message: 'api key not found' } })
        return json(res, 200, { ok: true, item: publicKeyView(rec, { reveal: false }) })
      }
      if (req.method === 'DELETE' && /^\/api\/panel\/api-keys\/[^/]+$/.test(p)) {
        const id = p.split('/').pop()
        if (await denyIfUserMissesKeyAsync(req, res, { apiKeyStore, json, keyId: id })) return true
        const ok =
          typeof apiKeyStore.removeAsync === 'function' ? await apiKeyStore.removeAsync(id) : apiKeyStore.remove(id)
        if (!ok) return json(res, 404, { ok: false, error: { message: 'api key not found' } })
        afoKeyMetaStore.archive(id)
        try {
          new SchedulerPoolsRepo(apiKeyStore.db).deleteBindingsForKey(id)
        } catch {}
        return json(res, 200, { ok: true, deleted: id })
      }

      if (req.method === 'GET' && p === '/api/panel/api-endpoints') {
        const filterOwner = normalizeOwnerId(url.searchParams.get('owner_user_id'))
        const filterSupplier = normalizeOwnerId(url.searchParams.get('supplier_id'))
        const epTags = supplierTagStore.mapFor('endpoint')
        const rawAllItems =
          typeof apiEndpointStore.listAsync === 'function'
            ? await apiEndpointStore.listAsync({ reveal: false })
            : apiEndpointStore.list({ reveal: false })
        const allItems = rawAllItems.map((ep) => attachSupplierFields(ep, epTags.get(ep.id) || null))
        const items = allItems.filter(
          (ep) =>
            (!filterOwner || endpointOwnerId(ep) === filterOwner) &&
            (!filterSupplier || ep.supplier_id === filterSupplier),
        )
        return json(res, 200, {
          ok: true,
          items,
          presets: API_ENDPOINT_PRESETS,
        })
      }
      if (req.method === 'POST' && p === '/api/panel/api-endpoints/fetch-models') {
        const body = await readBody(req, 8192).catch(() => ({}))
        try {
          const saved = savedEndpointKey(apiEndpointStore, body?.key_id)
          const proxyUrl = Object.prototype.hasOwnProperty.call(body || {}, 'proxy_id')
            ? resolveConsoleProxyUrl(proxyPool, body.proxy_id)
            : saved?.proxy_url || body?.proxy_url
          const result = await fetchUpstreamModels({
            cfg,
            kind: body?.kind,
            protocol: body?.protocol || saved?.protocol,
            base_url: body?.base_url || saved?.base_url,
            api_key: body?.api_key || saved?.api_key,
            proxy_url: proxyUrl,
            headers: body?.headers ?? saved?.headers,
            auth_scheme: body?.auth_scheme || body?.authScheme || saved?.auth_scheme,
            forward: ctx.forwardApi,
          })
          return json(res, 200, { ok: true, ...result })
        } catch (e) {
          return json(res, e.status && e.status < 600 ? e.status : 400, {
            ok: false,
            error: { message: String(e.message || e), code: e.code || 'fetch_models_failed' },
          })
        }
      }
      if (req.method === 'POST' && p === '/api/panel/api-endpoints') {
        const body = await readBody(req, 1 << 20).catch(() => ({}))
        try {
          const proxyUrl = body?.proxy_id ? resolveConsoleProxyUrl(proxyPool, body.proxy_id) : ''
          if (Array.isArray(body?.api_key_entries)) {
            for (const entry of body.api_key_entries) {
              if (!entry.proxy_url) entry.proxy_url = proxyUrl
              if (body?.proxy_id != null) entry.proxy_id = String(body.proxy_id || '').trim()
            }
          }
          const rec =
            typeof apiEndpointStore.createAsync === 'function'
              ? await apiEndpointStore.createAsync(body || {})
              : apiEndpointStore.create(body || {})
          const afoCfg = afoBackendModeStore.getConfig()
          const savedTag = supplierTagStore.applyFromBody('endpoint', rec.id, body || {}, {
            fallbackOwnerId: endpointOwnerId(rec),
            afoMode: afoCfg.enabled,
            defaultSource: afoCfg.enabled ? 'afo' : 'manual',
          })
          const rawEndpoints =
            typeof apiEndpointStore.listRawAsync === 'function'
              ? await apiEndpointStore.listRawAsync()
              : apiEndpointStore.listRaw()
          apiScheduler.reload(rawEndpoints)
          return json(res, 201, {
            ok: true,
            item: attachSupplierFields(
              publicEndpointView(rec, { reveal: req[INTEGRATION_DELEGATED] !== true }),
              savedTag,
            ),
          })
        } catch (e) {
          return json(res, 400, {
            ok: false,
            error: { message: String(e.message || e), code: e.code || 'create_failed' },
          })
        }
      }
      if (req.method === 'PATCH' && /^\/api\/panel\/api-endpoints\/[^/]+$/.test(p)) {
        const id = p.split('/').pop()
        const body = await readBody(req, 1 << 20).catch(() => ({}))
        try {
          const proxyUrl = body?.proxy_id ? resolveConsoleProxyUrl(proxyPool, body.proxy_id) : ''
          const rec =
            typeof apiEndpointStore.updateAsync === 'function'
              ? await apiEndpointStore.updateAsync(id, body || {})
              : apiEndpointStore.update(id, body || {})
          if (!rec) return json(res, 404, { ok: false, error: { message: 'endpoint not found' } })
          if (Array.isArray(body?.fetched_models)) {
            if (typeof apiEndpointStore.mergeFetchedModelsAsync === 'function') {
              await apiEndpointStore.mergeFetchedModelsAsync(id, body.fetched_models)
            } else {
              apiEndpointStore.mergeFetchedModels(id, body.fetched_models)
            }
          }
          const keyId = String(body?.key_id || '').trim()
          const apiKey = String(body?.api_key || '').trim()
          if (keyId) {
            const keyPatch = {
              ...(apiKey ? { api_key: apiKey } : {}),
              ...(body?.proxy_id != null ? { proxy_url: proxyUrl, proxy_id: String(body.proxy_id || '').trim() } : {}),
            }
            if (typeof apiEndpointStore.updateKeyAsync === 'function') {
              await apiEndpointStore.updateKeyAsync(keyId, keyPatch)
            } else {
              apiEndpointStore.updateKey(keyId, keyPatch)
            }
          } else if (apiKey) {
            const keyInput = {
              api_key: apiKey,
              proxy_url: proxyUrl,
              proxy_id: String(body?.proxy_id || '').trim(),
            }
            if (typeof apiEndpointStore.addKeyAsync === 'function') {
              await apiEndpointStore.addKeyAsync(id, keyInput)
            } else {
              apiEndpointStore.addKey(id, keyInput)
            }
          }
          const afoCfg = afoBackendModeStore.getConfig()
          const savedTag = supplierTagStore.applyFromBody('endpoint', id, body || {}, {
            fallbackOwnerId: endpointOwnerId(rec),
            afoMode: false,
            defaultSource: afoCfg.enabled ? 'afo' : 'manual',
          })
          const [rawEndpoints, saved] = await Promise.all([
            typeof apiEndpointStore.listRawAsync === 'function'
              ? apiEndpointStore.listRawAsync()
              : apiEndpointStore.listRaw(),
            typeof apiEndpointStore.getRawAsync === 'function'
              ? apiEndpointStore.getRawAsync(id)
              : apiEndpointStore.getRaw(id),
          ])
          apiScheduler.reload(rawEndpoints)
          return json(res, 200, { ok: true, item: attachSupplierFields(publicEndpointView(saved || rec), savedTag) })
        } catch (e) {
          return json(res, 400, { ok: false, error: { message: String(e.message || e), code: e.code } })
        }
      }
      if (req.method === 'DELETE' && /^\/api\/panel\/api-endpoints\/[^/]+$/.test(p)) {
        const id = p.split('/').pop()
        const ok =
          typeof apiEndpointStore.removeAsync === 'function'
            ? await apiEndpointStore.removeAsync(id)
            : apiEndpointStore.remove(id)
        if (!ok) return json(res, 404, { ok: false, error: { message: 'endpoint not found' } })
        supplierTagStore.remove('endpoint', id)
        const rawEndpoints =
          typeof apiEndpointStore.listRawAsync === 'function'
            ? await apiEndpointStore.listRawAsync()
            : apiEndpointStore.listRaw()
        apiScheduler.reload(rawEndpoints)
        return json(res, 200, { ok: true, deleted: id })
      }
      if (req.method === 'POST' && /^\/api\/panel\/api-endpoints\/[^/]+\/fetch-models$/.test(p)) {
        const id = p.split('/')[4]
        const body = await readBody(req, 8192).catch(() => ({}))
        const ep =
          typeof apiEndpointStore.getRawAsync === 'function'
            ? await apiEndpointStore.getRawAsync(id)
            : apiEndpointStore.getRaw(id)
        if (!ep) return json(res, 404, { ok: false, error: { message: 'endpoint not found' } })
        const key = (ep.api_key_entries || []).find((k) => !k.disabled && (body?.key_id ? k.id === body.key_id : true))
        if (!key)
          return json(res, 400, { ok: false, error: { message: '需要上游 key 才能获取模型', code: 'key_required' } })
        try {
          const result = await fetchUpstreamModels({
            cfg,
            kind: ep.kind,
            protocol: ep.protocol,
            base_url: ep.base_url,
            api_key: key.api_key,
            proxy_url: key.proxy_url,
            headers: ep.headers,
            forward: ctx.forwardApi,
          })
          const apply = body?.apply !== false
          if (apply) {
            const current =
              typeof apiEndpointStore.getRawAsync === 'function'
                ? await apiEndpointStore.getRawAsync(id)
                : apiEndpointStore.getRaw(id)
            if (!current) return json(res, 404, { ok: false, error: { message: 'endpoint not found' } })
            const currentKey = current.api_key_entries.find((item) => item.id === key.id && !item.disabled)
            if (
              current.base_url !== ep.base_url ||
              current.kind !== ep.kind ||
              current.protocol !== ep.protocol ||
              JSON.stringify(current.headers) !== JSON.stringify(ep.headers) ||
              currentKey?.api_key !== key.api_key ||
              currentKey.proxy_url !== key.proxy_url
            ) {
              return json(res, 409, {
                ok: false,
                error: { message: '渠道配置已变更，请重新获取模型', code: 'endpoint_changed' },
              })
            }
          }
          const rec = apply
            ? typeof apiEndpointStore.mergeFetchedModelsAsync === 'function'
              ? await apiEndpointStore.mergeFetchedModelsAsync(id, result.models)
              : apiEndpointStore.mergeFetchedModels(id, result.models)
            : ep
          if (apply) {
            const rawEndpoints =
              typeof apiEndpointStore.listRawAsync === 'function'
                ? await apiEndpointStore.listRawAsync()
                : apiEndpointStore.listRaw()
            apiScheduler.reload(rawEndpoints)
          }
          return json(res, 200, {
            ok: true,
            fetched: result.models.length,
            item: publicEndpointView(rec),
            models: result.models,
          })
        } catch (e) {
          return json(res, e.status && e.status < 600 ? e.status : 400, {
            ok: false,
            error: { message: String(e.message || e), code: e.code || 'fetch_models_failed' },
          })
        }
      }
      if (req.method === 'POST' && /^\/api\/panel\/api-endpoints\/[^/]+\/keys$/.test(p)) {
        const id = p.split('/')[4]
        const body = await readBody(req, 8192).catch(() => ({}))
        try {
          const key =
            typeof apiEndpointStore.addKeyAsync === 'function'
              ? await apiEndpointStore.addKeyAsync(id, body || {})
              : apiEndpointStore.addKey(id, body || {})
          const [rawEndpoints, rawEp] = await Promise.all([
            typeof apiEndpointStore.listRawAsync === 'function'
              ? apiEndpointStore.listRawAsync()
              : apiEndpointStore.listRaw(),
            typeof apiEndpointStore.getRawAsync === 'function'
              ? apiEndpointStore.getRawAsync(id)
              : apiEndpointStore.getRaw(id),
          ])
          apiScheduler.reload(rawEndpoints)
          const view = publicEndpointView(rawEp, {
            reveal: req[INTEGRATION_DELEGATED] !== true,
          })
          return json(res, 201, { ok: true, item: view?.api_key_entries?.find((k) => k.id === key.id) || key })
        } catch (e) {
          const status = e.code === 'endpoint_not_found' ? 404 : 400
          return json(res, status, { ok: false, error: { message: String(e.message || e), code: e.code } })
        }
      }
      if (req.method === 'DELETE' && /^\/api\/panel\/api-endpoints\/[^/]+\/keys\/[^/]+$/.test(p)) {
        const kid = p.split('/').pop()
        const ok =
          typeof apiEndpointStore.removeKeyAsync === 'function'
            ? await apiEndpointStore.removeKeyAsync(kid)
            : apiEndpointStore.removeKey(kid)
        if (!ok) return json(res, 404, { ok: false, error: { message: 'key not found' } })
        const rawEndpoints =
          typeof apiEndpointStore.listRawAsync === 'function'
            ? await apiEndpointStore.listRawAsync()
            : apiEndpointStore.listRaw()
        apiScheduler.reload(rawEndpoints)
        return json(res, 200, { ok: true, deleted: kid })
      }
      if (req.method === 'PATCH' && /^\/api\/panel\/api-endpoints\/[^/]+\/keys\/[^/]+$/.test(p)) {
        const kid = p.split('/').pop()
        const body = await readBody(req, 8192).catch(() => ({}))
        const rec =
          typeof apiEndpointStore.updateKeyAsync === 'function'
            ? await apiEndpointStore.updateKeyAsync(kid, body || {})
            : apiEndpointStore.updateKey(kid, body || {})
        if (!rec) return json(res, 404, { ok: false, error: { message: 'key not found' } })
        const [rawEndpoints, ep] = await Promise.all([
          typeof apiEndpointStore.listRawAsync === 'function'
            ? apiEndpointStore.listRawAsync()
            : apiEndpointStore.listRaw(),
          typeof apiEndpointStore.getRawAsync === 'function'
            ? apiEndpointStore.getRawAsync(rec.endpoint_id)
            : apiEndpointStore.getRaw(rec.endpoint_id),
        ])
        apiScheduler.reload(rawEndpoints)
        const item = publicEndpointView(ep)?.api_key_entries?.find((k) => k.id === kid)
        return json(res, 200, { ok: true, item })
      }
      if (req.method === 'POST' && /^\/api\/panel\/(?:api|anthropic)\/messages$/.test(p)) {
        const body = await readBody(req, 64 * 1024).catch(() => ({}))
        try {
          const result = await runAnthropicConsole({
            cfg,
            scheduler: apiScheduler,
            proxyPool,
            store: apiEndpointStore,
            input: body || {},
            forward: ctx.forwardApi,
          })
          return json(res, 200, { ok: true, data: result })
        } catch (e) {
          const status = e.status && e.status < 600 ? e.status : 400
          return json(res, status, {
            ok: false,
            error: { message: String(e.message || e), code: e.code || 'anthropic_console_failed' },
          })
        }
      }

      // ---- Request logs (normal summary + debug full; DB-backed filters/pagination) ----
      if (req.method === 'GET' && p === '/api/panel/request-logs') {
        const u = new URL(req.url, 'http://x')
        const mode = (u.searchParams.get('mode') || 'normal').toLowerCase()
        const limit = Number(u.searchParams.get('limit') || 50)
        if (mode === 'debug') {
          return json(res, 200, {
            ok: true,
            mode: 'debug',
            config: requestLog.snapshot(),
            items: requestLog.listDebug({
              limit,
              error_class: u.searchParams.get('error_class') || null,
              exclude_error_class: u.searchParams.get('exclude_error_class') || null,
              include_muted: u.searchParams.get('include_muted') === '1',
              owner_user_id: logsOwner(req, u),
            }),
          })
        }
        const filters = {
          limit,
          offset: Number(u.searchParams.get('offset') || 0),
          api_key_id: u.searchParams.get('api_key_id') || null,
          vm_id: u.searchParams.get('vm_id') || null,
          account_id: u.searchParams.get('account_id') || null,
          model: u.searchParams.get('model') || null,
          protocol: u.searchParams.get('protocol') || null,
          status: u.searchParams.get('status') || null,
          error_class: u.searchParams.get('error_class') || null,
          exclude_error_class: u.searchParams.get('exclude_error_class') || null,
          include_muted: u.searchParams.get('include_muted') === '1',
          since: u.searchParams.get('since') || null,
          until: u.searchParams.get('until') || null,
          q: u.searchParams.get('q') || null,
          owner_user_id: logsOwner(req, u),
        }
        const { items, total } = requestLog.queryNormal(filters)
        return json(res, 200, {
          ok: true,
          mode: 'normal',
          config: requestLog.snapshot(),
          items,
          total,
          limit: filters.limit,
          offset: filters.offset,
        })
      }
      if (req.method === 'GET' && p === '/api/panel/request-logs/export') {
        const u = new URL(req.url, 'http://x')
        const format = (u.searchParams.get('format') || 'jsonl').toLowerCase() === 'csv' ? 'csv' : 'jsonl'
        // Same filter parsing as the scrolling list, so "export current view" matches the page.
        // Older `/request-logs` keys stay accepted as fallbacks.
        const legacy = (k) => u.searchParams.get(k) || null
        const listed = usageLogFilters(req, u)
        const legacyStatus = legacy('status')
        const filters = {
          ...listed,
          limit: legacy('limit') || 2000,
          key_id: listed.key_id || legacy('api_key_id'),
          start_time: listed.start_time || legacy('since'),
          end_time: listed.end_time || legacy('until'),
          status_code: listed.status_code || (/^\d+$/.test(legacyStatus || '') ? legacyStatus : null),
          errors_only: legacyStatus === 'error',
        }
        const view = new UsageLogsView(getDb(), { mutedErrorClasses: requestLog?.mutedErrorClasses })
        const exportFilters = await view.withSessionMappings(filters)
        const exported = (await readUsage('view', 'exportRows', [exportFilters])) || view.exportRows(exportFilters)
        const { items, total, capped } = exported
        const stamp = new Date().toISOString().slice(0, 19).replace(/[:T]/g, '')
        const body = format === 'csv' ? logsToCsv(items) : logsToJsonl(items)
        const filename = `vm2api-logs-${stamp}.${format}`
        res.writeHead(
          200,
          corsHeadersForRequest(req, {
            'content-type': format === 'csv' ? 'text/csv; charset=utf-8' : 'application/x-ndjson; charset=utf-8',
            'content-disposition': `attachment; filename="${filename}"`,
            'x-kin-export-count': String(items.length),
            'x-kin-export-total': String(total),
            'x-kin-export-truncated': items.length < total || capped ? '1' : '0',
            'access-control-expose-headers':
              'content-disposition, x-kin-export-count, x-kin-export-total, x-kin-export-truncated',
          }),
        )
        res.end(body)
        return
      }
      // ---- Aggregated usage stats from request_logs (charts) ----
      if (req.method === 'GET' && p === '/api/panel/request-logs/stats') {
        const u = new URL(req.url, 'http://x')
        const bucket = (u.searchParams.get('bucket') || 'day').toLowerCase() === 'hour' ? 'hour' : 'day'
        const rawSince = u.searchParams.get('since')
        const since = rawSince || new Date(Date.now() - 7 * 86400_000).toISOString()
        const until = u.searchParams.get('until') || null
        const ident = panelIdentity(req)
        const tenant = ident.role === 'user'
        const owner_user_id = logsOwner(req, u)
        const bypass = u.searchParams.get('refresh') === '1'
        const snapCfg = requestLog.snapshot()
        const entry = await getCacheRuntime().dashboard.getOrSetSWRWithMeta(
          'stats',
          {
            ep: 'request-logs-stats',
            scope: cacheScopeOf(requestLog?.repo?.db || resolvePanelDb()),
            role: ident.role,
            tenant,
            owner_user_id: owner_user_id == null ? null : String(owner_user_id),
            bucket,
            since: rawSince || 'default_7d',
            until,
            muted: snapCfg?.muted_error_classes || [],
          },
          async () => {
            const hasAsyncStats =
              typeof requestLog?.aggregateAsync === 'function' &&
              typeof requestLog?.windowStatsAsync === 'function' &&
              (tenant || typeof requestLog?.totalsAsync === 'function')
            let totals
            let buckets
            let window
            if (hasAsyncStats) {
              const jobs = [
                requestLog.aggregateAsync({ since, until, bucket, owner_user_id }),
                requestLog.windowStatsAsync({ since, until, owner_user_id, useCache: false }),
              ]
              if (!tenant) jobs.unshift(requestLog.totalsAsync({ useCache: false }))
              const out = await Promise.all(jobs)
              if (tenant) [buckets, window] = out
              else [totals, buckets, window] = out
            } else if (usagePoolEnabled()) {
              try {
                const jobs = [
                  usageRead({ kind: 'repo', method: 'aggregate', args: [{ since, until, bucket, owner_user_id }] }),
                  usageRead({ kind: 'repo', method: 'windowStats', args: [{ since, until, owner_user_id }] }),
                ]
                if (!tenant) jobs.unshift(usageRead({ kind: 'repo', method: 'totals' }))
                const out = await Promise.all(jobs)
                if (tenant) [buckets, window] = out
                else [totals, buckets, window] = out
              } catch (err) {
                console.warn(`[sqlite-pool] repo.stats: ${err?.message || err}`)
              }
            }
            if (buckets === undefined) {
              totals = tenant ? null : requestLog.totals()
              buckets = requestLog.aggregate({ since, until, bucket, owner_user_id })
              window = requestLog.windowStats({ since, until, owner_user_id })
            }
            const curCfg = requestLog.snapshot()
            return {
              ok: true,
              bucket,
              since,
              until,
              totals: totals ?? null,
              buckets,
              window,
              muted_error_classes: curCfg.muted_error_classes,
              config: tenant ? null : curCfg,
            }
          },
          { freshTtlMs: 15_000, ttlMs: 30_000, bypass },
        )
        return sendCachedJson(req, res, 200, entry.value, { etag: entry.etag, cacheStatus: entry.cacheStatus })
      }
      if (p === '/api/panel/evidence' || p.startsWith('/api/panel/evidence/')) {
        // Full request bodies of problem requests: operator-only, every read/pin change is audited.
        if (panelIdentity(req).role !== 'admin') {
          return json(res, 403, { ok: false, error: { code: 'forbidden', message: 'admin only' } })
        }
        const store = requestLog?.evidenceStore || null
        if (!store) {
          return json(res, 503, {
            ok: false,
            error: { code: 'evidence_disabled', message: 'evidence store unavailable' },
          })
        }
        const actor = req.panelUser || 'admin'
        if (req.method === 'GET' && p === '/api/panel/evidence') {
          const pinnedRaw = url.searchParams.get('pinned')
          const listOpts = {
            accountId: url.searchParams.get('account_id') || null,
            vmId: url.searchParams.get('vm_id') || null,
            kind: url.searchParams.get('kind') || null,
            pinned: pinnedRaw === '1' ? true : pinnedRaw === '0' ? false : null,
            limit: Number(url.searchParams.get('limit') || 50),
          }
          const items = typeof store.listAsync === 'function' ? await store.listAsync(listOpts) : store.list(listOpts)
          return json(res, 200, panel.ok({ items, stats: store.stats(), config: store.config }))
        }
        const pinMatch = /^\/api\/panel\/evidence\/([^/]+)\/pin$/.exec(p)
        if (req.method === 'POST' && (p === '/api/panel/evidence/unpin' || pinMatch)) {
          let body
          try {
            body = (await readBody(req, 16 * 1024)) || {}
          } catch (error) {
            return json(res, 400, {
              ok: false,
              error: { code: 'invalid_request', message: String(error?.message || 'invalid JSON body') },
            })
          }
          if (pinMatch) {
            const evidenceId = decodeURIComponent(pinMatch[1])
            const pinOpts = { reason: `manual:${actor}`, days: body.days ?? null }
            const changed =
              typeof store.pinAsync === 'function'
                ? await store.pinAsync(evidenceId, pinOpts)
                : store.pin(evidenceId, pinOpts)
            console.warn(`[evidence-audit] pin evidence=${evidenceId} by=${actor} changed=${changed}`)
            return json(res, 200, panel.ok({ changed }))
          }
          const target = {
            evidenceId: body.evidence_id || null,
            accountId: body.account_id || null,
            vmId: body.vm_id || null,
          }
          if (!target.evidenceId && !target.accountId && !target.vmId) {
            return json(res, 400, {
              ok: false,
              error: { code: 'invalid_request', message: 'evidence_id, account_id or vm_id required' },
            })
          }
          const changed =
            typeof store.unpinAsync === 'function'
              ? await store.unpinAsync({ ...target, by: actor })
              : store.unpin({ ...target, by: actor })
          console.warn(
            `[evidence-audit] unpin evidence=${target.evidenceId || '-'} account=${target.accountId || '-'} vm=${target.vmId || '-'} by=${actor} changed=${changed}`,
          )
          return json(res, 200, panel.ok({ changed }))
        }
        const readMatch = /^\/api\/panel\/evidence\/([^/]+)$/.exec(p)
        if (req.method === 'GET' && readMatch) {
          const evidenceId = decodeURIComponent(readMatch[1])
          let result = null
          try {
            result = await store.read(evidenceId)
          } catch (error) {
            return json(res, 500, {
              ok: false,
              error: { code: 'evidence_unreadable', message: String(error?.message || error) },
            })
          }
          if (!result) return json(res, 404, { ok: false, error: { code: 'not_found', message: 'evidence not found' } })
          console.warn(`[evidence-audit] read evidence=${evidenceId} by=${actor}`)
          return json(res, 200, panel.ok(result))
        }
        return json(res, 404, { ok: false, error: { code: 'not_found', message: 'unknown evidence route' } })
      }
      if (req.method === 'GET' && /^\/api\/panel\/request-logs\/[^/]+\/attempts$/.test(p)) {
        const requestId = p.split('/')[4]
        const owner_user_id = panelIdentity(req).role === 'user' ? tenantOwnerIdOrSentinel(req) : null
        if (owner_user_id) {
          const allowed =
            typeof requestLog?.repo?.belongsToOwner === 'function'
              ? requestLog.repo.belongsToOwner(requestId, owner_user_id)
              : Boolean(requestLog.getDebug(requestId, { owner_user_id }))
          if (!allowed) {
            return json(res, 404, { ok: false, error: { message: 'debug log not found' } })
          }
        }
        const attemptsRepo = typeof ctx.getAttemptsRepo === 'function' ? ctx.getAttemptsRepo() : ctx.attemptsRepo
        const liveAttempts =
          (typeof attemptsRepo?.listAsync === 'function'
            ? await attemptsRepo.listAsync(requestId)
            : attemptsRepo?.list?.(requestId)) || []
        const attempts = liveAttempts.length
          ? liveAttempts
          : getRefusalEvidenceAttempts(resolvePanelDb(), requestId).map(rowToAttempt).filter(Boolean)
        return json(
          res,
          200,
          panel.ok({
            request_id: requestId,
            attempts,
          }),
        )
      }
      if (req.method === 'GET' && /^\/api\/panel\/request-logs\/[^/]+$/.test(p)) {
        const id = p.split('/').pop()
        const owner_user_id = panelIdentity(req).role === 'user' ? tenantOwnerIdOrSentinel(req) : null
        const rec = requestLog.getDebug(id, { owner_user_id })
        if (!rec) return json(res, 404, { ok: false, error: { message: 'debug log not found' } })
        return json(res, 200, { ok: true, item: rec })
      }

      // ---- Scrolling usage logs (keyset cursor, camelCase rows) ----
      // Lives beside /request-logs (offset + snake_case, still used by error
      // collection and export); this surface never COUNTs the table.
      const usageLogsView = () => new UsageLogsView(getDb(), { mutedErrorClasses: requestLog?.mutedErrorClasses })
      const readView = async (method, ...args) =>
        (await readUsage('view', method, args)) ?? usageLogsView()[method](...args)
      const tenantId = () => (panelIdentity(req).role === 'user' ? tenantOwnerIdOrSentinel(req) : null)
      const useNativePgView = () => getDbEngine() === 'postgres' && Boolean(getPgPool())
      if (req.method === 'GET' && p === '/api/panel/usage-logs') {
        const u = new URL(req.url, 'http://x')
        const filters = usageLogFilters(req, u)
        const view = usageLogsView()
        try {
          const data =
            typeof view.listBatchAsync === 'function'
              ? await view.listBatchAsync(
                  filters,
                  useNativePgView() ? {} : { baseLoader: (f) => readView('listBatch', f) },
                )
              : await readView('listBatch', filters)
          return json(res, 200, panel.ok(data))
        } catch (err) {
          if (err?.code !== 'cursor_expired') throw err
          return json(res, 400, { ok: false, error: { code: err.code, message: err.message } })
        }
      }
      if (req.method === 'GET' && p === '/api/panel/usage-logs/summary') {
        const u = new URL(req.url, 'http://x')
        const filters = usageLogFilters(req, u)
        const ident = panelIdentity(req)
        const bypass = u.searchParams.get('refresh') === '1'
        const snap = await getCacheRuntime().dashboard.getOrLoadSnapshot(
          'logs-summary',
          {
            scope: cacheScopeOf(isDbOpen() ? getDb() : null),
            role: ident.role,
            filters,
            muted: requestLog?.mutedErrorClasses || [],
          },
          async () => {
            const view = usageLogsView()
            return panel.ok(
              useNativePgView() && typeof view.summaryAsync === 'function'
                ? await view.summaryAsync(filters)
                : await readView('summary', await view.withSessionMappings(filters)),
            )
          },
          { ttlMs: 15_000, bypass },
        )
        return sendCachedJson(req, res, 200, snap.value, { etag: snap.etag, cacheStatus: snap.cacheStatus })
      }
      if (req.method === 'GET' && p === '/api/panel/usage-logs/filter-options') {
        const u = new URL(req.url, 'http://x')
        const bypass = u.searchParams.get('refresh') === '1'
        const view = usageLogsView()
        if (typeof view.filterOptionsAsync === 'function') {
          const entry = await view.filterOptionsAsync(
            { owner_user_id: tenantId(), bypass },
            useNativePgView()
              ? { withMeta: true }
              : { baseLoader: (o) => readView('filterOptions', o), withMeta: true },
          )
          return sendCachedJson(req, res, 200, panel.ok(entry.value), {
            etag: entry.etag,
            cacheStatus: entry.cacheStatus,
          })
        }
        const data = await readView('filterOptions', { owner_user_id: tenantId() })
        return sendCachedJson(req, res, 200, panel.ok(data))
      }
      if (req.method === 'GET' && p === '/api/panel/usage-logs/session-suggestions') {
        const u = new URL(req.url, 'http://x')
        const q = u.searchParams.get('q') || ''
        const limit = u.searchParams.get('limit')
        const opts = { q, limit, owner_user_id: tenantId() }
        const view = usageLogsView()
        const data =
          useNativePgView() && typeof view.sessionSuggestionsAsync === 'function'
            ? await view.sessionSuggestionsAsync(opts)
            : await readView('sessionSuggestions', opts)
        return json(res, 200, panel.ok(data))
      }
      if (req.method === 'GET' && p === '/api/panel/usage-logs/active-sessions') {
        const u = new URL(req.url, 'http://x')
        const minutes = u.searchParams.get('minutes')
        const limit = u.searchParams.get('limit')
        const bypass = u.searchParams.get('refresh') === '1'
        const view = usageLogsView()
        const data =
          typeof view.activeSessionsAsync === 'function'
            ? await view.activeSessionsAsync(
                { minutes, limit, owner_user_id: tenantId(), bypass },
                useNativePgView() ? {} : { baseLoader: (o) => readView('activeSessions', o) },
              )
            : await readView('activeSessions', { minutes, limit, owner_user_id: tenantId() })
        return sendCachedJson(req, res, 200, panel.ok(data))
      }
      if (req.method === 'GET' && p === '/api/panel/usage-logs/overview') {
        const u = new URL(req.url, 'http://x')
        const tz = u.searchParams.get('tz') || 'UTC'
        const owner = tenantId()
        const bypass = u.searchParams.get('refresh') === '1'
        const view = usageLogsView()
        const data =
          typeof view.overviewAsync === 'function'
            ? await view.overviewAsync(
                { tz, owner_user_id: owner, bypass },
                useNativePgView() ? {} : { baseLoader: (o) => readView('overview', o) },
              )
            : await readView('overview', { tz, owner_user_id: owner })
        return sendCachedJson(req, res, 200, panel.ok(data))
      }

      // ---- Statistics page ----
      if (req.method === 'GET' && p === '/api/panel/statistics') {
        const u = new URL(req.url, 'http://x')
        const q = statsParams(req, u, 'dimension')
        if (q.error) return json(res, 400, { ok: false, error: { message: q.error } })
        const { range, dimension, tz, owner_user_id } = q
        const ident = panelIdentity(req)
        const bypass = u.searchParams.get('refresh') === '1'
        const cacheKey = {
          ep: 'statistics',
          scope: cacheScopeOf(isDbOpen() ? getDb() : null),
          role: ident.role,
          range,
          dimension,
          tz,
          owner_user_id: owner_user_id == null ? null : String(owner_user_id),
        }
        const load = async () => {
          if (getDbEngine() === 'postgres' && getPgPool()) {
            return panel.ok(await new StatisticsRepo(getDb()).statisticsAsync({ range, dimension, tz, owner_user_id }))
          }
          return panel.ok(
            (await readUsage('stats', 'statistics', [{ range, dimension, tz, owner_user_id }])) ??
              new StatisticsRepo(getDb()).statistics({ range, dimension, tz, owner_user_id }),
          )
        }
        if (owner_user_id) {
          const snap = await getCacheRuntime().dashboard.getOrLoadSnapshot('stats-filtered', cacheKey, load, {
            ttlMs: 30_000,
            bypass,
          })
          return sendCachedJson(req, res, 200, snap.value, { etag: snap.etag, cacheStatus: snap.cacheStatus })
        }
        const entry = await getCacheRuntime().dashboard.getOrSetSWRWithMeta('stats', cacheKey, load, {
          freshTtlMs: 15_000,
          ttlMs: 30_000,
          bypass,
        })
        return sendCachedJson(req, res, 200, entry.value, { etag: entry.etag, cacheStatus: entry.cacheStatus })
      }
      if (req.method === 'GET' && p === '/api/panel/statistics/leaderboard') {
        const u = new URL(req.url, 'http://x')
        const q = statsParams(req, u, 'scope')
        if (q.error) return json(res, 400, { ok: false, error: { message: q.error } })
        const { range, dimension: scope, tz, owner_user_id } = q
        const rawLimit = u.searchParams.get('limit')
        const requestedLimit = Math.min(100, Math.max(1, Math.trunc(Number(rawLimit)) || 20))
        const cacheLimit = 100
        const ident = panelIdentity(req)
        const bypass = u.searchParams.get('refresh') === '1'
        const cacheKey = {
          ep: 'statistics-leaderboard',
          scope: cacheScopeOf(isDbOpen() ? getDb() : null),
          role: ident.role,
          range,
          lbScope: scope,
          limit: cacheLimit,
          tz,
          owner_user_id: owner_user_id == null ? null : String(owner_user_id),
        }
        const load = async () => {
          if (getDbEngine() === 'postgres' && getPgPool()) {
            return panel.ok(
              await new StatisticsRepo(getDb()).leaderboardAsync({
                range,
                scope,
                limit: cacheLimit,
                tz,
                owner_user_id,
              }),
            )
          }
          return panel.ok(
            (await readUsage('stats', 'leaderboard', [{ range, scope, limit: cacheLimit, tz, owner_user_id }])) ??
              new StatisticsRepo(getDb()).leaderboard({ range, scope, limit: cacheLimit, tz, owner_user_id }),
          )
        }
        const entry = owner_user_id
          ? await getCacheRuntime().dashboard.getOrLoadSnapshot('stats-filtered', cacheKey, load, {
              ttlMs: 30_000,
              bypass,
            })
          : await getCacheRuntime().dashboard.getOrSetSWRWithMeta('stats', cacheKey, load, {
              freshTtlMs: 15_000,
              ttlMs: 30_000,
              bypass,
            })
        const baseVal = entry.value
        const baseEntries = Array.isArray(baseVal?.data?.entries) ? baseVal.data.entries : null
        const needsSlice = baseEntries != null && baseEntries.length > requestedLimit
        const responseVal = needsSlice
          ? { ...baseVal, data: { ...baseVal.data, entries: baseEntries.slice(0, requestedLimit) } }
          : baseVal
        const responseEtag =
          needsSlice && entry.etag && entry.etag.endsWith('"')
            ? `${entry.etag.slice(0, -1)}-l${requestedLimit}"`
            : entry.etag
        return sendCachedJson(req, res, 200, responseVal, {
          etag: responseEtag,
          cacheStatus: entry.cacheStatus,
        })
      }

      if (req.method === 'GET' && p === '/api/panel/billing') {
        const u = new URL(req.url, 'http://x')
        const ident = panelIdentity(req)
        const ownerUserId = logsOwner(req, u)
        const groupBy = u.searchParams.get('group_by') === 'key' ? 'key' : 'vm'
        const since = u.searchParams.get('from') || u.searchParams.get('since') || null
        const until = u.searchParams.get('until') || null
        if (
          (since != null && !Number.isFinite(Date.parse(since))) ||
          (until != null && !Number.isFinite(Date.parse(until)))
        ) {
          return json(res, 400, {
            ok: false,
            error: { code: 'invalid_range', message: 'since/until must be valid ISO timestamps' },
          })
        }
        const bypass = u.searchParams.get('refresh') === '1'
        let data
        let etag = null
        let cacheStatus = null
        if (typeof requestLog?.ownerBillingAsync === 'function') {
          const resBilling = await requestLog.ownerBillingAsync({
            ownerUserId,
            since,
            until,
            groupBy,
            bypass,
            withMeta: true,
          })
          if (resBilling && typeof resBilling === 'object' && 'value' in resBilling && 'etag' in resBilling) {
            data = resBilling.value
            etag = resBilling.etag
            cacheStatus = resBilling.cacheStatus
          } else {
            data = resBilling
          }
        } else if (typeof requestLog?.repo?.ownerBillingAsync === 'function') {
          const resBilling = await requestLog.repo.ownerBillingAsync({
            ownerUserId,
            since,
            until,
            groupBy,
            bypass,
            withMeta: true,
          })
          if (resBilling && typeof resBilling === 'object' && 'value' in resBilling && 'etag' in resBilling) {
            data = resBilling.value
            etag = resBilling.etag
            cacheStatus = resBilling.cacheStatus
          } else {
            data = resBilling
          }
        } else {
          const entry = await getCacheRuntime().dashboard.getOrSetSWRWithMeta(
            'stats',
            {
              ep: 'billing',
              scope: cacheScopeOf(requestLog?.repo?.db || resolvePanelDb()),
              role: ident.role,
              ownerUserId: ownerUserId == null ? null : String(ownerUserId),
              groupBy,
              since,
              until,
            },
            () => requestLog.ownerBilling({ ownerUserId, since, until, groupBy }),
            { freshTtlMs: 15_000, ttlMs: 60_000, bypass },
          )
          data = entry.value
          etag = entry.etag
          cacheStatus = entry.cacheStatus
        }
        return sendCachedJson(req, res, 200, panel.ok(data), { etag, cacheStatus })
      }

      // ---- Backups (local auto/manual, download, restore) ----
      if (p === '/api/panel/lifecycle/reconcile') {
        slotInventoryRunner ??= createSlotInventoryRunner({
          projectRoot: cfg.paths.project,
          dataDir: cfg.paths.data,
        })
        if (await handleSlotInventoryRoute({ req, res, url, json, runner: slotInventoryRunner })) return true
      }
      if (req.method === 'GET' && p === '/api/panel/backups') {
        const [items, config, nextAutoAt] = await Promise.all([
          typeof backupService.listAsync === 'function' ? backupService.listAsync() : backupService.list(),
          typeof backupService.getScheduleAsync === 'function'
            ? backupService.getScheduleAsync()
            : backupService.getSchedule(),
          typeof backupService.nextAutoAtAsync === 'function'
            ? backupService.nextAutoAtAsync()
            : backupService.nextAutoAt(),
        ])
        return json(res, 200, {
          ok: true,
          engine: getDbEngine(),
          items,
          config,
          next_auto_at: nextAutoAt,
          restoring: backupService.isRestoring,
        })
      }
      if (req.method === 'POST' && p === '/api/panel/backups') {
        try {
          const rec = await backupService.createBackup({ kind: 'manual' })
          return json(res, 201, { ok: true, item: rec })
        } catch (e) {
          const status = e.code === 'backup_in_progress' ? 409 : 500
          return json(res, status, {
            ok: false,
            error: { message: String(e.message || e), code: e.code || 'backup_failed' },
          })
        }
      }
      if (req.method === 'GET' && p === '/api/panel/backups/config') {
        const [config, nextAutoAt] = await Promise.all([
          typeof backupService.getScheduleAsync === 'function'
            ? backupService.getScheduleAsync()
            : backupService.getSchedule(),
          typeof backupService.nextAutoAtAsync === 'function'
            ? backupService.nextAutoAtAsync()
            : backupService.nextAutoAt(),
        ])
        return json(res, 200, {
          ok: true,
          config,
          next_auto_at: nextAutoAt,
        })
      }
      if (req.method === 'PUT' && p === '/api/panel/backups/config') {
        const body = await readBody(req, 8192).catch(() => ({}))
        try {
          const config =
            typeof backupService.updateScheduleAsync === 'function'
              ? await backupService.updateScheduleAsync(body || {})
              : backupService.updateSchedule(body || {})
          const nextAutoAt =
            typeof backupService.nextAutoAtAsync === 'function'
              ? await backupService.nextAutoAtAsync()
              : backupService.nextAutoAt()
          return json(res, 200, { ok: true, config, next_auto_at: nextAutoAt })
        } catch (e) {
          return json(res, 400, { ok: false, error: { message: String(e.message || e), code: e.code } })
        }
      }
      if (req.method === 'GET' && /^\/api\/panel\/backups\/[^/]+\/download$/.test(p)) {
        const id = p.split('/')[4]
        const rec =
          typeof backupService.getAsync === 'function' ? await backupService.getAsync(id) : backupService.get(id)
        if (!rec || !rec.file_path || !fs.existsSync(rec.file_path)) {
          return json(res, 404, { ok: false, error: { message: 'backup file not found' } })
        }
        const downloadName = rec.file_name || path.basename(rec.file_path)
        const contentType = downloadName.endsWith('.pgdump') ? 'application/octet-stream' : 'application/gzip'
        res.writeHead(
          200,
          corsHeadersForRequest(req, {
            'content-type': contentType,
            'content-length': fs.statSync(rec.file_path).size,
            'content-disposition': `attachment; filename="${downloadName}"`,
            'x-kin-backup-sha256': rec.sha256 || '',
            'access-control-expose-headers': 'content-disposition, x-kin-backup-sha256',
          }),
        )
        fs.createReadStream(rec.file_path).pipe(res)
        return
      }
      if (req.method === 'POST' && /^\/api\/panel\/backups\/[^/]+\/restore$/.test(p)) {
        const id = p.split('/')[4]
        const body = await readBody(req, 4096).catch(() => ({}))
        if (body?.confirm !== true) {
          return json(res, 400, {
            ok: false,
            error: { message: 'restore requires {"confirm": true}', code: 'confirm_required' },
          })
        }
        try {
          const out = await backupService.restoreBackup(id)
          return json(res, 200, { ok: true, ...out })
        } catch (e) {
          const map = {
            backup_not_found: 404,
            backup_file_missing: 404,
            restore_in_progress: 409,
            backup_corrupt: 422,
            backup_not_ok: 422,
            backup_incompatible: 422,
            pg_restore_missing: 503,
          }
          return json(res, map[e.code] || 500, {
            ok: false,
            error: { message: String(e.message || e), code: e.code || 'restore_failed' },
          })
        }
      }
      if (req.method === 'DELETE' && /^\/api\/panel\/backups\/[^/]+$/.test(p)) {
        const id = p.split('/').pop()
        const removed =
          typeof backupService.removeAsync === 'function'
            ? await backupService.removeAsync(id)
            : backupService.remove(id)
        if (!removed) return json(res, 404, { ok: false, error: { message: 'backup not found' } })
        return json(res, 200, { ok: true, deleted: id })
      }

      // GET /api/panel/dashboard
      if (req.method === 'GET' && p === '/api/panel/dashboard') {
        const bypass = url.searchParams.get('refresh') === '1'
        const isIntegration = req[INTEGRATION_DELEGATED] === true
        const light =
          url.searchParams.get('light') === '1' ||
          url.searchParams.get('light') === 'true' ||
          url.searchParams.get('mode') === 'light'
        const entry = await getCacheRuntime().dashboard.getOrSetSWRWithMeta(
          'panel',
          {
            ep: 'dashboard',
            scope: cacheScopeOf(requestLog?.repo?.db || resolvePanelDb()),
            project: cfg?.paths?.project || null,
            ...(isIntegration ? { integration: true } : {}),
            ...(light ? { light: true } : {}),
          },
          () =>
            panel.buildDashboard({
              cfg,
              accountQuota,
              routingConfig: ctx.routingConfig,
              stats,
              requestLog,
              poolScheduler: ctx.poolScheduler,
              schedulerRuntime: ctx.schedulerRuntime,
              proxyPool,
              clusterNodes: clusterNodesOf(ctx),
              supplierTagStore,
              dailySessionGate: resolveDailySessionGate(),
              slotRegistry,
              lifecycleTracker,
              bypass,
              light,
              includeDbTotals: !light && !isIntegration,
              includeBilling: !light,
              includeOps: !light,
              dbQueryTimeoutMs: isIntegration && !light ? 2_500 : 0,
            }),
          { freshTtlMs: 5_000, ttlMs: 15_000, bypass },
        )
        return sendCachedJson(req, res, 200, entry.value, { etag: entry.etag, cacheStatus: entry.cacheStatus })
      }
      // GET /api/panel/credentials/lifecycles — query active + historical credential lifecycles with SQL tenant isolation
      if (req.method === 'GET' && p === '/api/panel/credentials/lifecycles') {
        const ident = panelIdentity(req)
        const provider =
          String(url.searchParams.get('provider') || '')
            .trim()
            .toLowerCase() || null
        const slotId = String(url.searchParams.get('slot_id') || '').trim() || null
        const credentialKey = String(url.searchParams.get('credential_key') || '').trim() || null
        const rawStatuses = url.searchParams
          .getAll('status')
          .map((s) => String(s || '').trim())
          .filter(Boolean)
        const status = rawStatuses.length > 1 ? rawStatuses.join(',') : rawStatuses[0] || null
        const endReason = String(url.searchParams.get('end_reason') || '').trim() || null
        const q = String(url.searchParams.get('q') || '').trim() || null
        const since = String(url.searchParams.get('since') || '').trim() || null
        const until = String(url.searchParams.get('until') || '').trim() || null
        const timeField = String(url.searchParams.get('time_field') || '').trim() || null
        const sort = String(url.searchParams.get('sort') || '').trim() || null
        const rawIncludeSummary = String(url.searchParams.get('include_summary') ?? '1')
          .trim()
          .toLowerCase()
        const includeSummary = rawIncludeSummary !== '0' && rawIncludeSummary !== 'false'
        const rawLimit = url.searchParams.get('limit')
        const rawOffset = url.searchParams.get('offset')
        const limit = rawLimit != null && rawLimit !== '' ? Math.min(200, Math.max(1, Number(rawLimit) || 50)) : 50
        const offset = rawOffset != null && rawOffset !== '' ? Math.max(0, Number(rawOffset) || 0) : 0
        if (!lifecycleTracker) {
          return json(
            res,
            200,
            panel.ok({
              lifecycles: [],
              total: 0,
              ...(includeSummary ? { summary: createEmptyLifecycleSummary() } : {}),
            }),
          )
        }
        const ownerUserId =
          ident.role === 'user'
            ? normalizeOwnerId(req.panelUserId || req.auth?.userId)
            : normalizeOwnerId(url.searchParams.get('owner_user_id'))
        if (ident.role === 'user' && !ownerUserId) {
          return json(
            res,
            200,
            panel.ok({
              lifecycles: [],
              total: 0,
              ...(includeSummary ? { summary: createEmptyLifecycleSummary() } : {}),
            }),
          )
        }
        const filters = {
          ...(provider ? { provider } : {}),
          ...(slotId ? { slotId } : {}),
          ...(credentialKey ? { credentialKey } : {}),
          ...(ownerUserId ? { ownerUserId } : {}),
          ...(status ? { status } : {}),
          ...(endReason ? { endReason } : {}),
          ...(q ? { q } : {}),
          ...(since ? { since } : {}),
          ...(until ? { until } : {}),
          ...(timeField ? { timeField } : {}),
          ...(sort ? { sort } : {}),
          limit,
          offset,
        }
        const enrichLifecycles = async (rawItems) => {
          if (!Array.isArray(rawItems) || !rawItems.length) return []
          let vmsById = new Map()
          try {
            const list = listVms(cfg.paths.project)
            if (Array.isArray(list)) {
              vmsById = new Map(list.filter((v) => v?.id).map((v) => [v.id, v]))
            }
          } catch {}
          let geminiById = new Map()
          try {
            const envs =
              typeof ctx.geminiScheduler?.listEnvironments === 'function' ? ctx.geminiScheduler.listEnvironments() : []
            if (Array.isArray(envs)) {
              geminiById = new Map(envs.filter((e) => e?.id).map((e) => [e.id, e]))
            }
          } catch {}
          const rt = ctx.schedulerRuntime || ctx.poolScheduler?.schedulerRuntime || null
          let liveNodesByKey = new Map()
          try {
            const liveSnap =
              typeof rt?.fetchLiveSnapshot === 'function'
                ? await rt.fetchLiveSnapshot().catch(() => null)
                : typeof rt?.liveSnapshot === 'function'
                  ? await rt.liveSnapshot().catch(() => null)
                  : null
            if (Array.isArray(liveSnap?.nodes)) {
              liveNodesByKey = new Map(liveSnap.nodes.filter((n) => n?.node_key).map((n) => [n.node_key, n]))
            }
          } catch {}
          return rawItems.map((item) => {
            if (!item || typeof item !== 'object') return item
            if (item.status !== 'active') return item
            const slotId = String(item.slot_id || '').trim()
            const isGemini = item.provider === 'gemini' || slotId.startsWith('gemini:')
            const envId = isGemini && slotId.startsWith('gemini:') ? slotId.slice('gemini:'.length) : slotId
            if (isGemini) {
              const env = geminiById.get(envId) || null
              const pref = ctx.geminiSlotPrefs?.resolved?.(envId) || null
              const liveNode =
                liveNodesByKey.get(formatNodeKey('gemini_env', envId)) ||
                rt?.liveNodeState?.(formatNodeKey('gemini_env', envId)) ||
                null
              return {
                ...item,
                ...deriveLiveLifecycleHealth({ item, env, pref, liveNode }),
              }
            }
            const vm = vmsById.get(slotId) || null
            const nodeType = (vm && isCodexVm(vm)) || (!vm && item.provider === 'openai') ? 'codex_vm' : 'claude_vm'
            const liveNode =
              liveNodesByKey.get(formatNodeKey(nodeType, slotId)) ||
              rt?.liveNodeState?.(formatNodeKey(nodeType, slotId)) ||
              null
            return {
              ...item,
              ...deriveLiveLifecycleHealth({ item, vm, liveNode }),
            }
          })
        }
        if (includeSummary && typeof lifecycleTracker.queryLifecyclesWithSummaryAsync === 'function') {
          const resList = await lifecycleTracker.queryLifecyclesWithSummaryAsync(filters)
          const enrichedItems = await enrichLifecycles(resList?.items || [])
          return json(
            res,
            200,
            panel.ok({
              lifecycles: enrichedItems,
              total: Number(resList?.total || 0),
              summary: resList?.summary || createEmptyLifecycleSummary(),
            }),
          )
        }
        const resList = await lifecycleTracker.listLifecyclesAsync(filters)
        const enrichedItems = await enrichLifecycles(resList?.items || [])
        return json(
          res,
          200,
          panel.ok({
            lifecycles: enrichedItems,
            total: Number(resList?.total || 0),
            ...(includeSummary ? { summary: createEmptyLifecycleSummary() } : {}),
          }),
        )
      }
      // GET /api/panel/credentials/lifecycles/events — query lifecycle event timeline with SQL tenant isolation
      if (req.method === 'GET' && p === '/api/panel/credentials/lifecycles/events') {
        const ident = panelIdentity(req)
        const provider =
          String(url.searchParams.get('provider') || '')
            .trim()
            .toLowerCase() || null
        const slotId = String(url.searchParams.get('slot_id') || '').trim() || null
        const lifecycleId = String(url.searchParams.get('lifecycle_id') || '').trim() || null
        const credentialKey = String(url.searchParams.get('credential_key') || '').trim() || null
        const rawEventTypes = url.searchParams
          .getAll('event_type')
          .map((s) => String(s || '').trim())
          .filter(Boolean)
        const eventType = rawEventTypes.length > 1 ? rawEventTypes.join(',') : rawEventTypes[0] || null
        const q = String(url.searchParams.get('q') || '').trim() || null
        const since = String(url.searchParams.get('since') || '').trim() || null
        const until = String(url.searchParams.get('until') || '').trim() || null
        const rawLimit = url.searchParams.get('limit')
        const rawOffset = url.searchParams.get('offset')
        const limit = rawLimit != null && rawLimit !== '' ? Math.min(200, Math.max(1, Number(rawLimit) || 50)) : 50
        const offset = rawOffset != null && rawOffset !== '' ? Math.max(0, Number(rawOffset) || 0) : 0
        if (!lifecycleTracker || typeof lifecycleTracker.queryEventsAsync !== 'function') {
          return json(res, 200, panel.ok({ events: [], total: 0, by_event_type: {} }))
        }
        const ownerUserId =
          ident.role === 'user'
            ? normalizeOwnerId(req.panelUserId || req.auth?.userId)
            : normalizeOwnerId(url.searchParams.get('owner_user_id'))
        if (ident.role === 'user' && !ownerUserId) {
          return json(res, 200, panel.ok({ events: [], total: 0, by_event_type: {} }))
        }
        const resEvents = await lifecycleTracker.queryEventsAsync({
          ...(provider ? { provider } : {}),
          ...(slotId ? { slotId } : {}),
          ...(lifecycleId ? { lifecycleId } : {}),
          ...(credentialKey ? { credentialKey } : {}),
          ...(ownerUserId ? { ownerUserId } : {}),
          ...(eventType ? { eventType } : {}),
          ...(q ? { q } : {}),
          ...(since ? { since } : {}),
          ...(until ? { until } : {}),
          limit,
          offset,
        })
        return json(
          res,
          200,
          panel.ok({
            events: resEvents?.items || [],
            total: Number(resEvents?.total || 0),
            by_event_type: resEvents?.by_event_type || {},
          }),
        )
      }
      if (req.method === 'GET' && p === '/api/panel/vms') {
        const ident = panelIdentity(req)
        const ownerUserId = ident.role === 'user' ? req.panelUserId : null
        const filterOwner = ident.role === 'admin' ? normalizeOwnerId(url.searchParams.get('owner_user_id')) : null
        const filterSupplier =
          ident.role === 'admin' ? String(url.searchParams.get('supplier_id') || '').trim() || null : null
        const bypass = url.searchParams.get('refresh') === '1'
        const entry = await getCacheRuntime().dashboard.getOrSetSWRWithMeta(
          'panel-vms',
          {
            ep: 'vms',
            scope: cacheScopeOf(requestLog?.repo?.db || resolvePanelDb()),
            project: cfg?.paths?.project || null,
            role: ident.role,
            ownerUserId: normalizeOwnerId(ownerUserId),
          },
          () =>
            panel.buildVmList({
              cfg,
              accountQuota,
              routingConfig: ctx.routingConfig,
              poolScheduler: ctx.poolScheduler,
              schedulerRuntime: resolveSchedulerRuntime(),
              proxyPool,
              requestLog,
              role: ident.role,
              ownerUserId,
              clusterNodes: clusterNodesOf(ctx),
              supplierTagStore,
              dailySessionGate: resolveDailySessionGate(),
              slotRegistry,
              lifecycleTracker,
              bypass,
            }),
          { freshTtlMs: 5_000, ttlMs: 15_000, bypass },
        )
        const built = entry.value
        let payload = built
        let responseEtag = entry.etag
        if ((filterOwner || filterSupplier) && built?.data && Array.isArray(built.data.items)) {
          const matches = (v) => {
            if (filterOwner && vmOwnerId(v) !== filterOwner) return false
            if (filterSupplier && (v.supplier_id || v.supplier?.supplier_id || null) !== filterSupplier) {
              return false
            }
            return true
          }
          const filteredItems = built.data.items.filter(matches)
          payload = {
            ...built,
            data: {
              ...built.data,
              items: filteredItems,
              total: filteredItems.length,
            },
          }
          responseEtag = deriveEtag(entry.etag, 'f', [filterOwner || '', filterSupplier || ''])
        }
        return sendCachedJson(req, res, 200, payload, { etag: responseEtag, cacheStatus: entry.cacheStatus })
      }
      // GET /api/panel/pool/stream — live seat / queue snapshots (SSE over fetch).
      if (req.method === 'GET' && p === '/api/panel/pool/stream') {
        const ident = panelIdentity(req)
        const ownerUserId = ident.role === 'user' ? req.panelUserId : null
        const isTenant = ident.role === 'user'
        return servePoolSeatStream({
          req,
          res,
          quotaFeed,
          hubKey: ctx,
          getScheduler: () => ctx.poolScheduler,
          getSchedulerRuntime: resolveSchedulerRuntime,
          proxyPool,
          writeSSEHeaders: ctx.writeSSEHeaders,
          visibleVmIds: isTenant
            ? () =>
                new Set(
                  filterVmsForPanel(listVms(cfg.paths.project, ctx.routingConfig), {
                    role: ident.role,
                    userId: ownerUserId,
                  }).map((vm) => vm.id),
                )
            : null,
          visibleVmIdsCacheKey: isTenant ? `user:${ownerUserId || ''}` : null,
          visibleVmIdsCacheTtlMs: isTenant ? 5_000 : 0,
        })
      }
      // GET /api/panel/vms/fleet-status — must be before /vms/:id
      if (req.method === 'GET' && p === '/api/panel/vms/fleet-status') {
        return json(res, 200, panel.ok({ items: fleetStatus(cfg.paths.project) }))
      }
      // GET /api/panel/vms/create-options — same ACL as POST /vms/create; tenants cannot read cluster/local
      if (req.method === 'GET' && p === '/api/panel/vms/create-options') {
        const probe = typeof ctx.probeLocalKvm === 'function' ? ctx.probeLocalKvm : probeLocalKvm
        const kvm = await probe({ routing: ctx.routingConfig })
        return json(
          res,
          200,
          panel.ok({
            vm: normalizeVmConfig(ctx.routingConfig?.vm),
            kvm,
            crag_supported:
              process.platform === 'linux' && ['amd64', 'arm64'].includes(cragTargetArch(cfg.paths.project)),
            crag_debian13_kvm_ready: Boolean(kvm?.ok && hasCragDebian13ErofsAssets(cfg.paths.project)),
            ...afoBackendModeStore.getView(),
          }),
        )
      }
      // POST /api/panel/vms/fleet-update
      if (req.method === 'POST' && p === '/api/panel/vms/reconcile-fingerprints') {
        return json(res, 200, panel.ok(reconcileOfficialFingerprints(cfg.paths.project)))
      }
      if (req.method === 'POST' && p === '/api/panel/vms/fleet-update') {
        const body = await readBody(req, 32 * 1024).catch(() => ({}))
        const report = await runFleetUpdate(cfg.paths.project, {
          action: body.action || 'roll',
          ids: Array.isArray(body.ids) ? body.ids : null,
          concurrency: body.concurrency,
          routing: ctx.routingConfig,
          telemetryLifecycle: { watchdog: ctx.kernelWatchdog, poolScheduler: ctx.poolScheduler },
        })
        return json(res, 200, panel.ok(report))
      }
      if (req.method === 'POST' && p === '/api/panel/fleet/reconcile') {
        const body = await readBody(req, 32 * 1024).catch(() => ({}))
        if (
          !body ||
          typeof body !== 'object' ||
          Array.isArray(body) ||
          (body.dry_run !== undefined && typeof body.dry_run !== 'boolean') ||
          (body.pull_crag !== undefined && typeof body.pull_crag !== 'boolean') ||
          (body.recreate_outdated_images !== undefined && typeof body.recreate_outdated_images !== 'boolean') ||
          (body.crag_tag !== undefined && body.crag_tag !== null && typeof body.crag_tag !== 'string')
        ) {
          return json(res, 400, {
            ok: false,
            error: { code: 'reconcile_invalid_request', message: 'reconcile 请求参数格式无效' },
          })
        }
        const identity = panelIdentity(req)
        const mayBindSubscription =
          req.apiKeyKind === 'master' ||
          (!req.apiKeyKind && identity.role === 'admin' && !!identity.user && sameOriginPost(req, cfg.base_url))
        const report = await reconcileFleet(cfg.paths.project, {
          dryRun: body.dry_run === true,
          components: body.components,
          ids: body.ids ?? null,
          cragTag: body.crag_tag || '',
          pullCrag: body.pull_crag === true,
          recreateOutdatedImages: body.recreate_outdated_images === true,
          concurrency: body.concurrency,
          routing: ctx.routingConfig,
          watchdog: ctx.kernelWatchdog,
          poolScheduler: ctx.poolScheduler,
          ops: ctx.kernelInstallOps,
          cragSubscription: mayBindSubscription ? ctx.cragSubscription : undefined,
          releaseStoppedBinding: ctx.cragSubscription?.releaseStoppedBinding?.bind(ctx.cragSubscription),
          fetchImpl: ctx.fetchImpl,
        })
        if (report.status && !report.ok && report.code) {
          return json(res, report.status, {
            ok: false,
            error: { code: report.code, message: report.error || '调和执行失败' },
          })
        }
        return json(res, 200, panel.ok(report))
      }
      if (p === '/api/panel/kernels/codex' && ['GET', 'POST'].includes(req.method)) {
        const root = cfg.paths.project
        const body = req.method === 'POST' ? await readBody(req, 2048) : null
        try {
          if (req.method === 'POST') return json(res, 200, panel.ok(await codexMaintenance.select(root, body ?? {})))
          if (url.searchParams.get('check') === '1') {
            return json(res, 200, panel.ok({ releases: await codexMaintenance.releases(root) }))
          }
          return json(res, 200, panel.ok(codexMaintenance.status(root)))
        } catch (err) {
          if (err.status && String(err.code).startsWith('codex_')) {
            return json(res, err.status, { ok: false, error: { code: err.code, message: err.message } })
          }
          return json(res, 500, { ok: false, error: { code: 'codex_kernel_io', message: '无法保存 Codex 内核选择' } })
        }
      }
      if (req.method === 'GET' && p === '/api/panel/kernels') {
        const vms = keyScopeVms(req).filter((vm) => !isCodexVm(vm))
        const licenses = Object.create(null)
        const installLicenses = Object.create(null)
        const installations = Object.create(null)
        for (const summary of vms) {
          const vm = getVm(cfg.paths.project, summary.id)
          if (!vm) continue
          // Inventory is read-only: only the explicit activation endpoint creates identities.
          const { license } = getCragLicense(cfg.paths.project, vm, { initialize: false })
          licenses[vm.id] = license
          installLicenses[vm.id] = getCragLicense(cfg.paths.project, vm, { preferInstalled: false }).license
          if (summary.kernel_installation) installations[vm.id] = summary.kernel_installation
        }
        return json(
          res,
          200,
          panel.ok({
            kernels: describeKernelCatalog(cfg.paths.project),
            crag_pin: cragReleasePin(cfg.paths.project),
            gemini_pin: geminiReleasePin(cfg.paths.project),
            licenses,
            install_licenses: installLicenses,
            installations,
          }),
        )
      }
      if (req.method === 'GET' && p === '/api/panel/kernels/releases') {
        try {
          let cragR2Tags = []
          let craggeminiTags = []
          try {
            const catalog = await listPurchasedArtifactReleases(cfg.paths.project, 'crag', {
              subscription: ctx.cragSubscription,
              fetchImpl: ctx.fetchImpl,
            })
            cragR2Tags = catalog.releases.map((item) => item.tag)
          } catch {}
          try {
            const catalog = await listPurchasedArtifactReleases(cfg.paths.project, 'craggemini', {
              subscription: ctx.geminiCragSubscription,
              fetchImpl: ctx.fetchImpl,
            })
            craggeminiTags = catalog.releases.map((item) => item.tag)
          } catch (error) {
            if (error?.status !== 403 && !/purchase_required/.test(error?.code || '')) {
              craggeminiTags = []
            }
          }
          const releases = await listKernelReleaseVersions({
            fetchImpl: ctx.fetchImpl,
            cragReleases: cragR2Tags,
            craggeminiReleases: craggeminiTags,
          })
          return json(res, 200, panel.ok(releases))
        } catch {
          return json(res, 502, {
            ok: false,
            error: { code: 'kernel_releases_unavailable', message: '暂时无法读取发行版本' },
          })
        }
      }
      if (req.method === 'POST' && p === '/api/panel/kernels/pull') {
        const body = await readBody(req, 8 * 1024)
        if (
          !body ||
          !['cli-node', 'crag'].includes(body.kernel) ||
          (body.tag != null && typeof body.tag !== 'string') ||
          (body.latest != null && typeof body.latest !== 'boolean') ||
          (body.source != null && !['github', 'cf_r2'].includes(body.source)) ||
          (body.source === 'cf_r2' && body.kernel !== 'crag')
        ) {
          return json(res, 400, {
            ok: false,
            error: { code: 'kernel_target_invalid', message: '请选择 cli-node 或 CRAG 及有效下载渠道' },
          })
        }
        const result = await pullKernelRelease(
          cfg.paths.project,
          // The manual two-step flow still tracks the newest release. Only a
          // caller that explicitly asks for `latest: false` gets the pin.
          {
            kernel: body.kernel,
            tag: body.tag || '',
            latest: body.latest !== false,
            source: body.source || 'github',
          },
          { fetchImpl: ctx.fetchImpl, cragSubscription: ctx.cragSubscription },
        )
        if (!result.ok)
          return json(res, kernelReleaseHttpStatus(result.code), {
            ok: false,
            error: { code: result.code, message: result.error },
          })
        return json(
          res,
          200,
          panel.ok({ kernel: result.kernel, ...(result.release ? { release: result.release } : {}) }),
        )
      }
      if (req.method === 'POST' && ['/api/panel/kernels/install', '/api/panel/kernels/crag-update'].includes(p)) {
        const body = await readBody(req, 32 * 1024)
        const selection = validateKernelTargets(cfg.paths.project, body?.targets)
        if (!selection.ok)
          return json(res, selection.status, { ok: false, error: { code: selection.code, message: selection.error } })
        const identity = panelIdentity(req)
        const mayBindSubscription =
          req.apiKeyKind === 'master' ||
          (!req.apiKeyKind && identity.role === 'admin' && !!identity.user && sameOriginPost(req, cfg.base_url))
        if (!mayBindSubscription && body.targets.some((target) => target.reissue === true)) {
          return json(res, 403, {
            ok: false,
            error: { code: 'forbidden', message: '只有从面板确认安装的管理员才能绑定订阅许可。' },
          })
        }
        // Check the entire explicit scope before the first target can be stopped.
        if (body.targets.some((target) => userMissesVmId(req, cfg.paths.project, target.id))) {
          return json(res, 403, { ok: false, error: { code: 'forbidden', message: '无权管理所选虚拟机' } })
        }
        const updateExisting = p === '/api/panel/kernels/crag-update'
        if (
          updateExisting &&
          body.targets.some((target) => target.kernel !== 'crag' || !(target.payload_tag || target.expected_tag))
        ) {
          return json(res, 400, {
            ok: false,
            error: { code: 'kernel_target_invalid', message: '更新必须指定 CRAG 发行版本' },
          })
        }
        const install = () =>
          installKernelTargets({
            projectRoot: cfg.paths.project,
            targets: body.targets.map((target) => ({ ...target, update_existing: updateExisting })),
            routing: ctx.routingConfig,
            watchdog: ctx.kernelWatchdog,
            poolScheduler: ctx.poolScheduler,
            ops: ctx.kernelInstallOps,
            cragSubscription: mayBindSubscription ? ctx.cragSubscription : undefined,
            releaseStoppedBinding: ctx.cragSubscription?.releaseStoppedBinding?.bind(ctx.cragSubscription),
          })
        if (body.background === true) {
          pruneKernelInstallJobs()
          if (kernelInstallJobs.size >= 256)
            return json(res, 429, {
              ok: false,
              error: { code: 'kernel_install_queue_full', message: '内核安装任务过多，请稍后再试。' },
            })
          const jobId = randomUUID()
          const targets = body.targets.map(({ id, kernel }) => ({ id, kernel }))
          const job = { targets, state: 'running', expiresAt: Infinity }
          kernelInstallJobs.set(jobId, job)
          install()
            .then((report) => {
              job.state = 'completed'
              job.report = report
              for (const item of report.items || [])
                console.log(
                  `[kernel-install] background ${item.id} ${item.kernel} ${item.ok ? 'ok' : `failed ${item.code || ''}`}`,
                )
            })
            .catch(() => {
              job.state = 'unknown'
              console.warn(`[kernel-install] background job ${jobId} did not return a result`)
            })
            .finally(() => {
              job.expiresAt = Date.now() + 15 * 60_000
            })
          return json(res, 202, panel.ok({ background: true, job_id: jobId, targets }))
        }
        return json(res, 200, panel.ok(await install()))
      }
      if (req.method === 'GET' && p === '/api/panel/kernels/install') {
        const jobId = url.searchParams.get('job_id')
        if (jobId !== null) {
          pruneKernelInstallJobs()
          const job = kernelInstallJobs.get(jobId)
          if (!job || job.targets.some(({ id }) => userMissesVmId(req, cfg.paths.project, id)))
            return json(res, 404, {
              ok: false,
              error: { code: 'kernel_install_job_missing', message: '未找到安装结果，请核对槽位后再操作。' },
            })
          return json(res, 200, panel.ok({ state: job.state, ...(job.report && { report: job.report }) }))
        }
        const items = listActiveKernelInstalls().filter((item) => !userMissesVmId(req, cfg.paths.project, item.id))
        return json(res, 200, panel.ok({ items }))
      }
      if (req.method === 'POST' && p === '/api/panel/kernels/install/cancel') {
        const body = await readBody(req, 8 * 1024).catch(() => ({}))
        const batch = body?.batch === true
        if (body?.all === true) {
          const cancelled = cancelAllKernelInstalls({
            allow: (vmId) => !userMissesVmId(req, cfg.paths.project, vmId),
          })
          return json(res, 200, panel.ok({ ok: true, cancelled }))
        }
        const id = typeof body?.id === 'string' ? body.id : ''
        if (!id) return json(res, 400, { ok: false, error: { code: 'vm_id_required', message: '请选择虚拟机' } })
        if (userMissesVmId(req, cfg.paths.project, id))
          return json(res, 403, { ok: false, error: { code: 'forbidden', message: '无权管理所选虚拟机' } })
        const result = cancelKernelInstall(id, { batch })
        if (!result.ok) return json(res, 404, { ok: false, error: { code: result.code, message: result.error } })
        return json(res, 200, panel.ok(result))
      }
      if (req.method === 'GET' && p === '/api/panel/wrap-cli') {
        const sample = describeWrapSample(cfg.paths.project)
        return json(
          res,
          200,
          panel.ok({
            ...sample,
            dataplane: resolveKernelDataplane({}, ctx.routingConfig) || 'wrap',
          }),
        )
      }
      if (req.method === 'POST' && p === '/api/panel/dataplane') {
        const body = await readBody(req, 8 * 1024).catch(() => ({}))
        const parsed = parseKernelDataplanePatch(body.dataplane)
        if (!parsed.ok || !parsed.value) {
          return json(res, 400, {
            ok: false,
            error: { code: 'invalid_dataplane', message: parsed.error || 'dataplane must be wrap, cc, or crag' },
          })
        }
        const targets = parseSlotPolicyTargets({
          ids: body.ids,
          all: body.all === true || !Array.isArray(body.ids),
        })
        if (!targets.ok) {
          return json(res, 400, { ok: false, error: { message: targets.error } })
        }
        return await syncInstalledKernels(
          {
            project: cfg.paths.project,
            restartKernel: ctx.kernelPolicyOps?.restartRustKernel,
            body: { ids: targets.all ? undefined : targets.ids, restart: body.restart !== false },
          },
          async (syncArgs) => {
            const previous = structuredClone(ctx.routingConfig)
            if (body.restart !== false) {
              const nextRouting = targets.all
                ? { ...ctx.routingConfig, inference: { ...ctx.routingConfig.inference, dataplane: parsed.value } }
                : ctx.routingConfig
              const dpIdentity = panelIdentity(req)
              const bindSubscription =
                !req.apiKeyKind && dpIdentity.role === 'admin' && !!dpIdentity.user && sameOriginPost(req, cfg.base_url)
              for (const id of syncArgs.body.ids) {
                const vm = getVm(cfg.paths.project, id)
                const desired = targets.all ? vm : vmWithSlotPolicyPatch(vm, { dataplane: parsed.value })
                if (resolveKernelDataplane(desired, nextRouting) === 'crag' && isNativeNodeVm(desired)) {
                  return json(res, 400, {
                    ok: false,
                    error: { code: 'remote_unsupported', message: 'CRAG 切核暂不支持 macOS 原生槽' },
                  })
                }
              }
              let switchAll = async () => {
                // Publish every KVM grant before changing the inherited default or any slot policy.
                for (const id of syncArgs.body.ids) {
                  const vm = getVm(cfg.paths.project, id)
                  const desired = targets.all ? vm : vmWithSlotPolicyPatch(vm, { dataplane: parsed.value })
                  await projectKvmCragSwitchLicense(vm, desired, previous, nextRouting)
                }
                if (targets.all) await persistRoutingPatch({ inference: nextRouting.inference })
                const items = []
                for (const id of syncArgs.body.ids) {
                  const switched = await applySlotPolicyWithRuntimeLocked(
                    id,
                    targets.all ? {} : { dataplane: parsed.value },
                    {
                      maintenance: true,
                      previousRouting: previous,
                      cragLicenseProjected: true,
                      releaseBinding: true,
                      bindSubscription,
                    },
                  )
                  items.push({
                    id,
                    ok: switched.ok,
                    code: switched.code,
                    error: switched.error,
                    ...(switched.reclaim_pending && { reclaim_pending: true }),
                    ...(switched.deferred_start && {
                      deferred_start: true,
                      deferred_reason: switched.deferred_reason || null,
                      start_error: switched.start_error || null,
                    }),
                  })
                }
                const failed = items.filter((item) => !item.ok).length
                return {
                  ok: failed === 0,
                  total: items.length,
                  ok_count: items.length - failed,
                  failed_count: failed,
                  items,
                }
              }
              for (const id of [...syncArgs.body.ids].reverse()) {
                if (getVm(cfg.paths.project, id)?.status !== 'running') continue
                const operation = switchAll
                switchAll = () =>
                  withSlotMaintenance({
                    projectRoot: cfg.paths.project,
                    id,
                    watchdog: kernelSwitchWatchdog,
                    poolScheduler: ctx.poolScheduler,
                    operation,
                  })
              }
              try {
                const report = await switchAll()
                return json(res, report.ok ? 200 : 503, panel.ok({ dataplane: parsed.value, ...report }))
              } catch (error) {
                ctx.routingConfig = previous
                return json(res, 503, {
                  ok: false,
                  error: {
                    code: error?.code === 'crag_license_projection_failed' ? error.code : 'dataplane_persist_failed',
                    message: String(error?.message || error),
                  },
                })
              }
            }
            try {
              const nextRouting = targets.all
                ? { ...previous, inference: { ...previous.inference, dataplane: parsed.value } }
                : previous
              const initialize = ctx.kernelPolicyOps?.initializeSlotSeedFiles || initializeSlotSeedFiles
              for (const id of syncArgs.body.ids) {
                const vm = getVm(cfg.paths.project, id)
                if (!vm || isCodexVm(vm)) continue
                const desired = targets.all ? vm : vmWithSlotPolicyPatch(vm, { dataplane: parsed.value })
                if (resolveKernelDataplane(vm, previous) === resolveKernelDataplane(desired, nextRouting)) continue
                if (checkCragLicense(cfg.paths.project, desired, nextRouting).ok)
                  await initialize(cfg.paths.project, desired, slotHost(desired), { routing: nextRouting })
              }
            } catch {
              return json(res, 503, {
                ok: false,
                error: { code: 'kernel_seed_failed', message: 'Claude Code 初始化配置生成或发布失败' },
              })
            }
            try {
              if (targets.all) {
                await persistRoutingPatch({
                  inference: {
                    ...(ctx.routingConfig.inference || {}),
                    dataplane: parsed.value,
                  },
                })
              } else {
                for (const id of syncArgs.body.ids) {
                  persistSlotEnginePolicy(cfg.paths.project, id, { dataplane: parsed.value })
                }
              }
            } catch (error) {
              ctx.routingConfig = previous
              return json(res, 503, {
                ok: false,
                error: { code: 'dataplane_persist_failed', message: String(error?.message || error) },
              })
            }
            const report = await runKernelSync({ ...syncArgs, routingConfig: ctx.routingConfig })
            return json(
              res,
              report.ok ? 200 : 503,
              panel.ok({
                dataplane: parsed.value,
                ...report,
              }),
            )
          },
        )
      }
      if (req.method === 'POST' && p === '/api/panel/wrap-cli/crag-kernel') {
        const raw = await readRawBody(req, 32 * 1024 * 1024)
        const written = replaceCragKernelBinary(cfg.paths.project, raw)
        if (!written.ok) {
          return json(res, 400, { ok: false, error: { code: written.code, message: written.error } })
        }
        return json(res, 200, panel.ok(written))
      }
      if (req.method === 'POST' && p === '/api/panel/wrap-cli/make') {
        const body = await readBody(req, 8 * 1024).catch(() => ({}))
        const glibcVm = String(body.glibc_vm || body.glibcVm || '').trim()
        let glibcFromDir = ''
        if (glibcVm) {
          const candidate = path.join(wrapCliHomeDir(cfg.paths.project, glibcVm), 'glibc239')
          if (fs.existsSync(candidate)) glibcFromDir = candidate
        }
        const made = makeWrapSample(cfg.paths.project, { glibcFromDir })
        if (!made.ok) {
          return json(res, 400, { ok: false, error: { code: made.code, message: made.error } })
        }
        return json(res, 200, panel.ok(made))
      }
      if (req.method === 'POST' && p === '/api/panel/wrap-cli/kernel/release') {
        const body = await readBody(req, 8 * 1024).catch(() => ({}))
        const requestedIds = kernelSyncIds(cfg.paths.project, body)
        const downloaded = await downloadReleaseKernel({
          tag: body.tag,
          fetchImpl: ctx.fetchImpl,
        })
        if (!downloaded.ok) {
          return json(res, kernelReleaseHttpStatus(downloaded.code), {
            ok: false,
            error: { code: downloaded.code, message: downloaded.error },
          })
        }
        return await syncInstalledKernels(
          {
            project: cfg.paths.project,
            routingConfig: ctx.routingConfig,
            subscription: ctx.cragSubscription,
            body: { ...body, ids: requestedIds },
            restartKernel: ctx.kernelPolicyOps?.restartRustKernel,
          },
          async (syncArgs) => {
            const replaced = replaceKernelBinary(cfg.paths.project, downloaded.bytes, {
              source: 'github',
              release_tag: downloaded.tag,
            })
            if (!replaced.ok) {
              return json(res, 400, { ok: false, error: { code: replaced.code, message: replaced.error } })
            }
            const cliNode = replaceCliNodeBinary(cfg.paths.project, downloaded.cliNode?.bytes)
            if (!cliNode.ok) {
              return json(res, 400, { ok: false, error: { code: cliNode.code, message: cliNode.error } })
            }
            let ccNode = null
            if (downloaded.ccNode?.bytes) {
              ccNode = replaceCcNodeBinary(cfg.paths.project, downloaded.ccNode.bytes)
              if (!ccNode.ok) {
                return json(res, 400, { ok: false, error: { code: ccNode.code, message: ccNode.error } })
              }
            }
            let cragWritten = null
            if (downloaded.crag?.bytes) {
              cragWritten = replaceCragKernelBinary(cfg.paths.project, downloaded.crag.bytes)
              if (!cragWritten.ok) {
                return json(res, 400, { ok: false, error: { code: cragWritten.code, message: cragWritten.error } })
              }
            }
            const report = await runKernelSync(syncArgs)
            const release = {
              tag: downloaded.tag,
              version: downloaded.version,
              asset: downloaded.asset,
              size: downloaded.size,
              cli_node: downloaded.cliNode?.asset,
              cli_node_size: cliNode.size,
              cc_node: downloaded.ccNode?.asset || null,
              cc_node_size: ccNode?.size || 0,
              crag: downloaded.crag?.asset || null,
              crag_size: cragWritten?.size || 0,
              crag_skipped: !downloaded.crag?.bytes,
            }
            if (!report.ok) {
              return json(res, 400, {
                ok: false,
                error: {
                  code: 'kernel_sync_failed',
                  message: `已写入 ${downloaded.tag}，槽同步 ${report.ok_count}/${report.total} 失败`,
                },
                data: { release, kernel: replaced, sync: report },
              })
            }
            return json(res, 200, panel.ok({ release, kernel: replaced, sync: report }))
          },
        )
      }

      if (req.method === 'POST' && p === '/api/panel/wrap-cli/kernel') {
        let buf
        try {
          buf = await readRawBody(req, cfg.limits?.max_body_bytes || 32 * 1024 * 1024)
        } catch (error) {
          const status = error?.status || 400
          const body = error?.body || { error: { message: String(error?.message || error) } }
          return json(res, status, { ok: false, ...body })
        }
        if (!Buffer.isBuffer(buf)) buf = Buffer.from(buf || [])
        if (!buf.length) {
          return json(res, 400, { ok: false, error: { code: 'kernel_empty', message: 'kernel binary required' } })
        }
        const replaced = replaceKernelBinary(cfg.paths.project, buf)
        if (!replaced.ok) {
          return json(res, 400, { ok: false, error: { code: replaced.code, message: replaced.error } })
        }
        return json(res, 200, panel.ok(replaced))
      }

      if (req.method === 'POST' && p === '/api/panel/wrap-cli/sync') {
        const body = await readBody(req, 32 * 1024).catch(() => ({}))
        const report = await syncInstalledKernels({
          project: cfg.paths.project,
          routingConfig: ctx.routingConfig,
          subscription: ctx.cragSubscription,
          body,
          refreshCluster,
          restartKernel: ctx.kernelPolicyOps?.restartRustKernel || ctx.restartRustKernel,
        })
        return json(res, report.ok ? 200 : 400, panel.ok(report))
      }
      if (req.method === 'POST' && p === '/api/panel/vms/slot-policy') {
        const body = await readBody(req, 32 * 1024).catch(() => ({}))
        const parsed = parseSlotEnginePolicyPatch(body)
        if (!parsed.ok) return json(res, 400, { ok: false, error: { message: parsed.error } })
        const targets = parseSlotPolicyTargets(body)
        if (!targets.ok) return json(res, 400, { ok: false, error: { message: targets.error } })
        const ids = targets.all ? listVms(cfg.paths.project).map((vm) => vm.id) : targets.ids
        const results = []
        for (const id of ids) results.push(await applySlotPolicyWithRuntime(id, parsed.patch))
        const failed = results.filter((item) => !item.ok)
        const report = {
          updated: results.length - failed.length,
          missing: failed.filter((item) => item.code === 'vm_not_found').map((item) => item.id),
          failed: failed.map(({ id, code, error }) => ({ id, code, error })),
          items: results
            .filter((item) => item.ok)
            .map((item) => ({
              ...summarizeVm(item.vm, cfg.paths.project, ctx.routingConfig),
              ...(item.reclaim_pending && { reclaim_pending: true }),
            })),
        }
        return json(res, 200, panel.ok(report))
      }
      // POST /api/panel/vms/pool-policy — batch slot policy
      // ({ ids: [...] } or { all: true }, plus any of weight / schedule_level /
      //  max_concurrency / max_rpm / max_sessions). Same pins and inherit
      //  semantics as the single-slot PATCH, but it only writes the records:
      //  the PATCH rebuilds a full slot detail (~4s each on a busy host), so
      //  fanning that out over 100+ slots starves the control plane.
      if (req.method === 'POST' && p === '/api/panel/vms/pool-policy') {
        const body = await readBody(req, 64 * 1024).catch(() => ({}))
        const targets = parseSlotPolicyTargets(body)
        if (!targets.ok) return json(res, 400, { ok: false, error: { message: targets.error } })
        const has = (key) => Object.prototype.hasOwnProperty.call(body, key)
        const hasWeight = has('weight')
        const hasLevel = has('schedule_level')
        const hasConc = has('max_concurrency')
        const hasRpm = has('max_rpm')
        const hasSessions = has('max_sessions')
        if (!hasWeight && !hasLevel && !hasConc && !hasRpm && !hasSessions) {
          return json(res, 400, {
            ok: false,
            error: { message: 'weight, schedule_level, max_concurrency, max_rpm or max_sessions required' },
          })
        }
        // null (or '') unpins a slot: weight goes back to the default 10,
        // schedule_level to auto, and the runtime caps to their tier / global
        // default — exactly what the single-slot PATCH does.
        const readIntOrNull = (value, min, max, label) => {
          if (value === null || value === '') return { ok: true, value: null }
          if (typeof value !== 'number' || !Number.isInteger(value) || value < min || value > max) {
            return { ok: false, error: `${label} must be an integer from ${min} to ${max}, or null` }
          }
          return { ok: true, value }
        }
        let nextWeight = null
        if (hasWeight) {
          const parsed = readIntOrNull(body.weight, 1, 100, 'weight')
          if (!parsed.ok) {
            return json(res, 400, { ok: false, error: { code: 'invalid_weight', message: parsed.error } })
          }
          nextWeight = parsed.value === null ? 10 : parsed.value
        }
        let nextLevel = null
        if (hasLevel) {
          const parsed = parseScheduleLevelInput(body.schedule_level)
          if (!parsed.ok) return json(res, 400, { ok: false, error: { message: parsed.error } })
          nextLevel = parsed.value
        }
        let nextConc = null
        if (hasConc) {
          const parsed = readIntOrNull(body.max_concurrency, 1, 256, 'max_concurrency')
          if (!parsed.ok) {
            return json(res, 400, { ok: false, error: { code: 'invalid_concurrency', message: parsed.error } })
          }
          nextConc = parsed.value
        }
        let nextRpm = null
        if (hasRpm) {
          const parsed = readIntOrNull(body.max_rpm, 0, 1_000_000, 'max_rpm')
          if (!parsed.ok) {
            return json(res, 400, { ok: false, error: { code: 'invalid_rpm', message: parsed.error } })
          }
          nextRpm = parsed.value
        }
        let nextSessions = null
        if (hasSessions) {
          const parsed = readIntOrNull(body.max_sessions, 0, 256, 'max_sessions')
          if (!parsed.ok) {
            return json(res, 400, { ok: false, error: { code: 'invalid_sessions', message: parsed.error } })
          }
          nextSessions = parsed.value
        }
        const ids = targets.all ? listVms(cfg.paths.project).map((vm) => vm.id) : targets.ids
        const missing = []
        const failed = []
        const items = []
        for (const id of ids) {
          try {
            let record = null
            if (hasWeight || hasLevel) {
              record = patchVmRecord(cfg.paths.project, id, (current) => {
                const policy = { ...(current.policy || {}) }
                if (hasWeight) policy.weight = nextWeight
                if (hasLevel) {
                  if (nextLevel == null) delete policy.priority
                  else policy.priority = nextLevel
                }
                return { policy }
              })
            } else {
              record = getVm(cfg.paths.project, id)
            }
            if (!record) {
              missing.push(id)
              continue
            }
            if (hasConc && nextConc !== null) applyVmConcurrency(id, nextConc, { override: true })
            if (hasRpm && nextRpm !== null) applyVmRpm(id, nextRpm, { override: true })
            if (hasSessions && nextSessions !== null) ctx.applyVmMaxSessions(id, nextSessions, { override: true })
            const inherit = {}
            if (hasConc && nextConc === null) inherit.concurrency = true
            if (hasRpm && nextRpm === null) inherit.rpm = true
            if (hasSessions && nextSessions === null) inherit.maxSessions = true
            if (Object.keys(inherit).length) inheritVmScheduling(id, inherit)
            const fresh = getVm(cfg.paths.project, id) || record
            const policy = fresh.policy || {}
            items.push({
              id,
              weight: Number(policy.weight ?? 10),
              schedule_level: manualScheduleLevelOf(fresh) ?? 'auto',
              max_concurrency: policy.maxConcurrency ?? null,
              concurrency_override: !!policy.concurrencyOverride,
              max_rpm: policy.maxRpm ?? null,
              max_sessions: policy.maxSessions ?? null,
            })
          } catch (error) {
            failed.push({ id, error: (error && error.message) || String(error) })
          }
        }
        return json(res, 200, panel.ok({ updated: items.length, missing, failed, items }))
      }
      // POST /api/panel/vms/:id/reload
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/reload$/.test(p)) {
        const id = p.split('/')[4]
        const vm = getVm(cfg.paths.project, id)
        if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
        const reloaded = await reloadSlotReady(vm, cfg.paths.project, { routing: ctx.routingConfig })
        if (!reloaded.ok) {
          return json(res, 500, {
            ok: false,
            error: { message: reloaded.error || 'reload failed', code: reloaded.code },
          })
        }
        return json(res, 200, panel.ok({ id, reload: reloaded }))
      }
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/credentials\/sync$/.test(p)) {
        const id = p.split('/')[4]
        const vm = getVm(cfg.paths.project, id)
        if (!vm) return json(res, 404, { ok: false, error: { code: 'vm_not_found', message: 'VM not found' } })
        if (isCodexVm(vm))
          return json(res, 409, {
            ok: false,
            error: { code: 'credential_kind_mismatch', message: '此同步仅用于 Claude 客户端' },
          })
        const result = await syncClaudeClientCredentials(slotExec(cfg.paths.project, vm))
        if (!result.ok) return json(res, result.status, result)
        return json(res, 200, panel.ok({ synced: true }))
      }
      // GET /api/panel/vms/:id/desktop — browser desktop companion status
      if (req.method === 'GET' && /^\/api\/panel\/vms\/[^/]+\/desktop$/.test(p)) {
        const vm = getVm(cfg.paths.project, p.split('/')[4])
        if (!vm) return json(res, 404, { ok: false, error: { code: 'vm_not_found', message: 'vm not found' } })
        try {
          return json(res, 200, panel.ok(await slotDesktopStatus(vm)))
        } catch (e) {
          return json(res, 502, {
            ok: false,
            error: { code: 'desktop_status_failed', message: String(e?.message || e) },
          })
        }
      }
      // POST /api/panel/vms/:id/desktop {enabled} — enable / disable the browser desktop companion
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/desktop$/.test(p)) {
        const body = await readBody(req, 1024).catch(() => ({}))
        if (typeof body?.enabled !== 'boolean') {
          return json(res, 400, { ok: false, error: { code: 'bad_request', message: 'enabled (boolean) required' } })
        }
        let result
        try {
          result = await setSlotDesktopEnabled(cfg.paths.project, p.split('/')[4], body.enabled)
        } catch (e) {
          result = { ok: false, status: 502, code: 'desktop_start_failed', message: String(e?.message || e) }
        }
        if (!result.ok) {
          return json(res, result.status || 409, {
            ok: false,
            error: { code: result.code, message: String(result.message || '').slice(0, 240) },
          })
        }
        return json(res, 200, panel.ok({ enabled: result.enabled, state: result.state }))
      }
      // POST /api/panel/vms/:id/desktop-ticket — single-use ticket for the desktop RFB WebSocket
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/desktop-ticket$/.test(p)) {
        const issued = await ctx.slotDesktop.issueTicket(p.split('/')[4])
        if (!issued.ok) return json(res, issued.status, { ok: false, error: issued.error })
        return json(res, 200, panel.ok({ ticket: issued.ticket, expires_in: issued.expires_in }))
      }
      // POST /api/panel/vms/:id/shell-ticket — single-use ticket for the slot terminal WebSocket
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/shell-ticket$/.test(p)) {
        const body = await readBody(req, 1024).catch(() => ({}))
        const issued = await ctx.slotShell.issueTicket(p.split('/')[4], {
          login: body.login === true,
          actor: panelIdentity(req).user || panelIdentity(req).role || 'operator',
        })
        if (!issued.ok) return json(res, issued.status, { ok: false, error: issued.error })
        return json(
          res,
          200,
          panel.ok({
            ticket: issued.ticket,
            expires_in: issued.expires_in,
            ...(issued.cli_bin ? { cli_bin: issued.cli_bin } : {}),
          }),
        )
      }
      // POST /api/panel/vms/:id/collect-identity
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/collect-identity$/.test(p)) {
        const id = p.split('/')[4]
        const vm = getVm(cfg.paths.project, id)
        if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
        const collected = await collectSlotIdentity(cfg.paths.project, vm)
        if (!collected.ok) {
          return json(res, 502, {
            ok: false,
            error: { message: collected.error || 'collect failed', code: collected.code },
          })
        }
        return json(res, 200, panel.ok(collected))
      }
      if (req.method === 'PATCH' && /^\/api\/panel\/vms\/[^/]+\/owner$/.test(p)) {
        if (panelIdentity(req).role !== 'admin') {
          return json(res, 403, { ok: false, error: { code: 'forbidden', message: '当前权限无法执行此操作' } })
        }
        const id = p.split('/')[4]
        const vm = getVm(cfg.paths.project, id)
        if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
        const body = await readBody(req, 8192).catch(() => ({}))
        const rawOwner = Object.hasOwn(body || {}, 'user_id') ? body.user_id : body?.owner_user_id
        const nextOwner =
          rawOwner === null || rawOwner === '' || rawOwner === undefined ? null : normalizeOwnerId(rawOwner)
        if (nextOwner && !afoBackendModeStore.getConfig().allow_external_owner_ids && !panelUsers.getById(nextOwner)) {
          return json(res, 404, { ok: false, error: { message: 'user not found' } })
        }
        const currentOrigin = vm.origin || VM_ORIGIN.platform
        if (!nextOwner && currentOrigin === VM_ORIGIN.userCreated) {
          return json(res, 400, {
            ok: false,
            error: { code: 'cannot_unassign_user_created', message: '自建 VM 不能收回进平台池，请删除' },
          })
        }
        const origin = assignOriginForOwner(nextOwner, { previousOrigin: currentOrigin, actorRole: 'admin' })
        const saved = persistVmOwner(cfg.paths.project, id, { ownerUserId: nextOwner, origin })
        const vmView = attachSupplierFields(
          summarizeVm(saved, cfg.paths.project, ctx.routingConfig),
          supplierTagStore.get('vm', id),
        )
        return json(res, 200, panel.ok({ vm: vmView }))
      }

      if (['GET', 'POST'].includes(req.method) && /^\/api\/panel\/vms\/[^/]+\/crag-license$/.test(p)) {
        res.setHeader?.('Cache-Control', 'no-store')
        if (panelIdentity(req).role !== 'admin')
          return json(res, 403, {
            ok: false,
            error: { code: 'forbidden', message: 'CRAG activation requires an administrator.' },
          })
        const vm = getVm(cfg.paths.project, p.split('/')[4])
        if (!vm) return json(res, 404, { ok: false, error: { code: 'vm_not_found', message: 'vm not found' } })
        if (isCodexVm(vm) || isNativeNodeVm(vm))
          return json(res, 400, {
            ok: false,
            error: {
              code: 'crag_v2_unsupported_placement',
              message: isCodexVm(vm) ? '请选择 Claude 虚拟机' : 'CRAG v2 不支持 macOS 原生节点',
            },
          })
        const deviceUnsupported = Boolean(vm.node_id) || isKvmRuntime(vm)
        try {
          if (req.method === 'GET')
            return json(res, 200, panel.ok(getCragLicense(cfg.paths.project, vm, { initialize: true })))
          const body = await readBody(req, 32768)
          const registrationCode = typeof body?.registration_code === 'string' ? body.registration_code.trim() : ''
          const online = registrationCode.startsWith('CRAGR1.')
          if (deviceUnsupported && !online && !registrationCode.startsWith('CRAGU1.')) {
            return json(res, 400, {
              ok: false,
              error: {
                code: 'crag_v2_unsupported_placement',
                message: '设备注册码需要本机 Linux Docker 槽；也可使用 CRAGU1 离线码。',
              },
            })
          }
          if (
            online &&
            req.apiKeyKind !== 'master' &&
            (req.apiKeyKind || !panelIdentity(req).user || !sameOriginPost(req, cfg.base_url))
          ) {
            return json(res, 403, {
              ok: false,
              error: { code: 'license_redeem_origin', message: 'Same origin required.' },
            })
          }
          let activated
          if (online) {
            const kind = await resolveCragVoucherKind(cfg.paths.project, vm, registrationCode, ctx.fetchCragDeviceGrant)
            if (kind === 'host') {
              activated = await ctx.cragSubscription.activateVoucher(vm.id, registrationCode)
            } else {
              if (deviceUnsupported) {
                return json(res, 400, {
                  ok: false,
                  error: { code: 'crag_v2_unsupported_placement', message: '设备兑换码需要本机 Linux Docker 槽。' },
                })
              }
              activated = await redeemCragDeviceVoucher(cfg.paths.project, vm, registrationCode, {
                getTarget: () => getVm(cfg.paths.project, vm.id),
                routing: ctx.routingConfig,
                fetchImpl: ctx.fetchCragDeviceGrant,
              })
            }
          } else {
            activated = activateCragLicense(cfg.paths.project, vm, registrationCode)
          }
          if (activated.license?.scope === 'kernel') await distributeCragUniversalGrant(cfg.paths.project)
          return json(res, 200, panel.ok(activated))
        } catch (error) {
          const typed =
            error instanceof CragLicenseError ||
            (Number.isInteger(error?.status) &&
              error.status >= 400 &&
              error.status <= 599 &&
              /^[a-z][a-z0-9_]{1,63}$/.test(error?.code || ''))
          return json(res, typed ? error.status : 400, {
            ok: false,
            error: {
              code: typed ? error.code : 'license_invalid',
              message: error instanceof CragLicenseError ? error.message : 'CRAG activation did not complete.',
            },
          })
        }
      }

      // GET /api/panel/vms/:id
      if (req.method === 'GET' && /^\/api\/panel\/vms\/[^/]+$/.test(p)) {
        const id = p.split('/').pop()
        const ident = panelIdentity(req)
        const bypass = url.searchParams.get('refresh') === '1'
        const result = await panel.buildVmDetail({
          cfg,
          accountQuota,
          id,
          routingConfig: ctx.routingConfig,
          poolScheduler: ctx.poolScheduler,
          schedulerRuntime: resolveSchedulerRuntime(),
          requestLog,
          proxyPool,
          kernelHealth: panelKernelHealth,
          clusterNodes: clusterNodesOf(ctx),
          supplierTagStore,
          dailySessionGate: resolveDailySessionGate(),
          slotRegistry,
          lifecycleTracker,
          role: ident.role,
          ownerUserId: ident.role === 'user' ? req.panelUserId : null,
          bypass,
        })
        if (result.status) return json(res, result.status, result.body)
        return json(res, 200, result)
      }
      // PATCH /api/panel/vms/:id — hot concurrency / allowed models (no VM restart)
      if (req.method === 'PATCH' && /^\/api\/panel\/vms\/[^/]+$/.test(p)) {
        const id = p.split('/').pop()
        const body = await readBody(req, 8192).catch(() => ({}))
        return await withVmLock(path.join(cfg.paths.project, 'vms', `${id}.json`), async () => {
          const currentVm = getVm(cfg.paths.project, id)
          if (!currentVm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
          const requestedId =
            body && Object.prototype.hasOwnProperty.call(body, 'id') ? String(body.id ?? '').trim() : ''
          if (requestedId && requestedId !== id) {
            const renamed = await renameVmIdAsync(cfg.paths.project, id, requestedId, {
              discardContainer: discardSlotContainer,
            })
            if (!renamed.ok) {
              return json(res, renamed.status || 400, {
                ok: false,
                error: { code: renamed.code || 'vm_rename_failed', message: renamed.message || '改编号失败' },
              })
            }
            supplierTagStore.rename('vm', id, renamed.id)
            try {
              const provider = isCodexVm(currentVm) ? 'openai' : 'anthropic'
              const renamedVm = getVm(cfg.paths.project, renamed.id) || currentVm
              const email = renamedVm?.email || renamedVm?.claude?.email || renamedVm?.codex?.email || null
              const ensuredNew = slotRegistry?.ensureSlot?.({
                rawId: renamed.id,
                provider,
                email,
                displayName: renamedVm?.name || null,
                carryFromSlotId: id,
              })
              slotRegistry?.markSlotInactive?.(id, provider)
              if (
                ensuredNew?.slot_code &&
                (renamedVm?.slot_code !== ensuredNew.slot_code || renamedVm?.slot_seq !== ensuredNew.slot_seq)
              ) {
                patchVmRecord(cfg.paths.project, renamed.id, {
                  slot_code: ensuredNew.slot_code,
                  slot_seq: ensuredNew.slot_seq,
                })
              }
              const prevLc = lifecycleTracker?.getSlotLifecycleSummary?.(id) || null
              const renameActor = panelIdentity(req).user || panelIdentity(req).role || 'operator'
              if (prevLc) {
                lifecycleTracker?.onCredentialEnded?.({
                  slotId: id,
                  provider,
                  status: 'migrated',
                  reason: 'vm_renamed',
                  actor: renameActor,
                })
                lifecycleTracker?.onCredentialLoaded?.({
                  slotId: renamed.id,
                  provider,
                  credentialKey: prevLc.credential_key,
                  authMethod: prevLc.auth_method,
                  externalAccountId:
                    (provider === 'openai'
                      ? renamedVm?.codex?.chatgpt_account_id || currentVm?.codex?.chatgpt_account_id
                      : renamedVm?.claude?.account_uuid || currentVm?.claude?.account_uuid) || null,
                  email: prevLc.email || email,
                  ownerUserId: normalizeOwnerId(renamedVm?.owner_user_id || currentVm?.owner_user_id),
                  loadSource: 'vm_renamed',
                  actor: renameActor,
                  state: provider === 'openai' ? 'normal' : 'ok',
                  isHealthy: renamedVm?.schedulable !== false,
                  slotCode: ensuredNew?.slot_code || prevLc.slot_code || null,
                })
              }
            } catch {}
            const detail = await panel.buildVmDetail({
              cfg,
              accountQuota,
              id: renamed.id,
              routingConfig: ctx.routingConfig,
              poolScheduler: ctx.poolScheduler,
              schedulerRuntime: resolveSchedulerRuntime(),
              requestLog,
              proxyPool,
              kernelHealth: panelKernelHealth,
              clusterNodes: clusterNodesOf(ctx),
              supplierTagStore,
              dailySessionGate: resolveDailySessionGate(),
              slotRegistry,
              lifecycleTracker,
              role: panelIdentity(req).role,
              ownerUserId: panelIdentity(req).role === 'user' ? req.panelUserId : null,
            })
            return json(res, 200, detail)
          }
          const strictInteger = (value, min, max, label, { nullable = false } = {}) => {
            if (nullable && value === null) return null
            if (typeof value !== 'number' || !Number.isFinite(value) || !Number.isInteger(value)) {
              throw new TypeError(`${label} must be an integer`)
            }
            if (value < min || value > max) throw new RangeError(`${label} must be between ${min} and ${max}`)
            return value
          }
          const hasConcurrency =
            Object.prototype.hasOwnProperty.call(body || {}, 'max_concurrency') ||
            Object.prototype.hasOwnProperty.call(body || {}, 'maxConcurrency')
          const hasRpm =
            Object.prototype.hasOwnProperty.call(body || {}, 'max_rpm') ||
            Object.prototype.hasOwnProperty.call(body || {}, 'maxRpm') ||
            Object.prototype.hasOwnProperty.call(body || {}, 'rpm_limit')
          const next = Object.prototype.hasOwnProperty.call(body || {}, 'max_concurrency')
            ? body.max_concurrency
            : body.maxConcurrency
          const nextRpm = Object.prototype.hasOwnProperty.call(body || {}, 'max_rpm')
            ? body.max_rpm
            : Object.prototype.hasOwnProperty.call(body || {}, 'maxRpm')
              ? body.maxRpm
              : body.rpm_limit
          const hasMaxSessions = body && Object.prototype.hasOwnProperty.call(body, 'max_sessions')
          const hasMaxPrimarySessions = body && Object.prototype.hasOwnProperty.call(body, 'max_primary_sessions')
          const hasMaxSubagents = body && Object.prototype.hasOwnProperty.call(body, 'max_subagents_per_session')
          // Explicit null = drop the slot's pin and follow its tier / global default again.
          const inheritConc = body?.max_concurrency === null
          const inheritRpm = body?.max_rpm === null || body?.rpm_limit === null
          const hasSessionSlots = body && Object.prototype.hasOwnProperty.call(body, 'session_slots')
          const hasQuotaOverride = body && Object.prototype.hasOwnProperty.call(body, 'quota_override')
          const hasModels = body && Object.prototype.hasOwnProperty.call(body, 'allowed_models')
          const hasAuthScheme = body && (body.auth_scheme != null || body.authScheme != null)
          const hasScheduleLevel = body && Object.prototype.hasOwnProperty.call(body, 'schedule_level')
          const hasActiveHours = body && Object.prototype.hasOwnProperty.call(body, 'active_hours')
          const hasTimezone = body && Object.prototype.hasOwnProperty.call(body, 'timezone')
          const hasWeight = body && Object.prototype.hasOwnProperty.call(body, 'weight')
          const hasName = body && Object.prototype.hasOwnProperty.call(body, 'name')
          const hasSubscriptionExpiresAt = body && Object.prototype.hasOwnProperty.call(body, 'subscription_expires_at')
          const hasMemory =
            body &&
            (Object.prototype.hasOwnProperty.call(body, 'memory') ||
              (body.machine &&
                typeof body.machine === 'object' &&
                !Array.isArray(body.machine) &&
                Object.prototype.hasOwnProperty.call(body.machine, 'memory')))
          // `timezone_follow_proxy: true` re-attaches the slot to its exit node's
          // zone, undoing an earlier hand-pinned value.
          const followProxyTz = body?.timezone_follow_proxy === true || body?.timezoneFollowProxy === true
          const hasSlotPolicy =
            body &&
            (Object.prototype.hasOwnProperty.call(body, 'inference_engine') ||
              Object.prototype.hasOwnProperty.call(body, 'persona_preset') ||
              Object.prototype.hasOwnProperty.call(body, 'dataplane') ||
              Object.prototype.hasOwnProperty.call(body, 'crag_kernel_version') ||
              Object.prototype.hasOwnProperty.call(body, 'prompt_mask_override'))
          const afoCfg = afoBackendModeStore.getConfig()
          const afoPatch = validateAfoVmPatchFields({
            body,
            currentVm,
            role: panelIdentity(req).role,
            afoCfg,
            panelUsers,
            proxyPool,
          })
          if (!afoPatch.ok) {
            return json(res, afoPatch.status || 400, {
              ok: false,
              error: { code: afoPatch.code || 'invalid_request', message: afoPatch.message },
            })
          }
          if (
            !hasConcurrency &&
            !hasRpm &&
            !inheritConc &&
            !inheritRpm &&
            !hasSessionSlots &&
            !hasMaxSessions &&
            !hasMaxPrimarySessions &&
            !hasMaxSubagents &&
            !hasQuotaOverride &&
            !hasModels &&
            !hasAuthScheme &&
            !hasSlotPolicy &&
            !hasScheduleLevel &&
            !hasActiveHours &&
            !hasTimezone &&
            !hasWeight &&
            !hasName &&
            !hasSubscriptionExpiresAt &&
            !hasMemory &&
            !followProxyTz &&
            !afoPatch.any
          ) {
            return json(res, 400, {
              ok: false,
              error: {
                message:
                  'max_concurrency, max_rpm, max_sessions, session_slots, quota_override, allowed_models, auth_scheme, inference_engine, persona_preset, prompt_mask_override, dataplane, crag_kernel_version, schedule_level, active_hours, timezone, weight, name, subscription_expires_at, machine.memory or timezone_follow_proxy required',
              },
            })
          }
          let nextName = null
          if (hasName) {
            const parsedName = parseVmDisplayName(body.name)
            if (!parsedName.ok) {
              return json(res, 400, {
                ok: false,
                error: {
                  type: 'invalid_request_error',
                  code: 'invalid_name',
                  message: parsedName.error,
                  param: 'name',
                },
              })
            }
            nextName = parsedName.value
          }
          const parsedSubscriptionExpiresAt = hasSubscriptionExpiresAt
            ? parseSubscriptionExpiresAt(body.subscription_expires_at)
            : null
          if (parsedSubscriptionExpiresAt && !parsedSubscriptionExpiresAt.ok) {
            return json(res, 400, {
              ok: false,
              error: {
                type: 'invalid_request_error',
                code: 'invalid_subscription_expires_at',
                message: parsedSubscriptionExpiresAt.error,
                param: 'subscription_expires_at',
              },
            })
          }
          try {
            if (hasConcurrency && next !== null) strictInteger(next, 1, 256, 'max_concurrency')
            if (hasRpm && nextRpm !== null) strictInteger(nextRpm, 0, 1_000_000, 'max_rpm')
            if (hasSessionSlots && body.session_slots !== null)
              strictInteger(body.session_slots, SESSION_SLOT_MIN, SESSION_SLOT_MAX, 'session_slots')
            if (hasMaxSessions && body.max_sessions !== null) strictInteger(body.max_sessions, 0, 256, 'max_sessions')
            if (hasMaxPrimarySessions && body.max_primary_sessions !== null)
              strictInteger(body.max_primary_sessions, 1, 20, 'max_primary_sessions')
            if (hasMaxSubagents && body.max_subagents_per_session !== null)
              strictInteger(body.max_subagents_per_session, 0, 20, 'max_subagents_per_session')
            // null puts the slot back on the default weight of 10
            if (hasWeight && body.weight !== null) strictInteger(body.weight, 1, 100, 'weight')
          } catch (error) {
            return json(res, 400, {
              ok: false,
              error: { code: 'invalid_scheduling_value', message: error.message },
            })
          }
          const parsedScheduleLevel = hasScheduleLevel ? parseScheduleLevelInput(body.schedule_level) : null
          if (parsedScheduleLevel && !parsedScheduleLevel.ok) {
            return json(res, 400, { ok: false, error: { message: parsedScheduleLevel.error } })
          }
          const parsedActiveHours = hasActiveHours ? parseActiveHoursInput(body.active_hours) : null
          if (parsedActiveHours && !parsedActiveHours.ok) {
            return json(res, 400, { ok: false, error: { message: parsedActiveHours.error } })
          }
          const parsedQuotaOverride = hasQuotaOverride ? parseVmQuotaOverride(body.quota_override) : null
          if (parsedQuotaOverride && !parsedQuotaOverride.ok) {
            return json(res, 400, { ok: false, error: { message: parsedQuotaOverride.error } })
          }
          if (parsedQuotaOverride) {
            if (
              isCodexVm(currentVm) &&
              Object.keys(parsedQuotaOverride.value || {}).some((key) => key !== 'limit_5h' && key !== 'limit_7d')
            ) {
              return json(res, 400, {
                ok: false,
                error: { code: 'gpt_quota_override_forbidden', message: 'GPT slots do not use Claude quota tiers' },
              })
            }
          }
          if (hasSessionSlots && isCodexVm(currentVm)) {
            return json(res, 400, {
              ok: false,
              error: { code: 'gpt_session_slots_forbidden', message: 'GPT slots do not use native session slots' },
            })
          }
          if (hasMaxSessions && !isCodexVm(currentVm)) {
            return json(res, 400, {
              ok: false,
              error: { code: 'claude_max_sessions_forbidden', message: 'Claude 槽不使用 OpenAI 会话容量上限' },
            })
          }
          if ((hasMaxPrimarySessions || hasMaxSubagents) && isCodexVm(currentVm)) {
            return json(res, 400, {
              ok: false,
              error: { code: 'gpt_family_limits_forbidden', message: 'GPT slots do not use Claude family limits' },
            })
          }
          if (hasAuthScheme && hostUnsupported(res, currentVm, 'auth_scheme')) return
          if (
            hasSlotPolicy &&
            Object.prototype.hasOwnProperty.call(body, 'inference_engine') &&
            (isCodexVm(currentVm) || hostUnsupported(res, currentVm, 'engine_switch'))
          ) {
            if (isCodexVm(currentVm)) {
              return json(res, 400, {
                ok: false,
                error: { code: 'gpt_engine_forbidden', message: 'GPT slots do not use go or rust inference engines' },
              })
            }
            return
          }
          if (hasModels) {
            const parsed = parseAllowedModelsPatch(body.allowed_models, { vm: currentVm })
            if (!parsed.ok) return json(res, 400, { ok: false, error: { message: parsed.error } })
          }
          if (hasSlotPolicy) {
            const parsed = parseSlotEnginePolicyPatch(body)
            if (!parsed.ok) return json(res, 400, { ok: false, error: { message: parsed.error } })
          }
          let timezoneSync = null
          if (hasTimezone) {
            // Any IANA zone is allowed — the US presets are UI defaults, not a
            // whitelist. Reject only what Intl (and therefore the container TZ)
            // cannot resolve, so a typo never reaches `docker run -e TZ=`.
            const zone = validTimezone(body.timezone)
            if (!zone) {
              return json(res, 400, {
                ok: false,
                error: {
                  type: 'invalid_request_error',
                  code: 'invalid_timezone',
                  message: '时区必须是有效的 IANA 名称，如 Asia/Tokyo',
                  param: 'timezone',
                },
              })
            }
            timezoneSync = { timezone: zone, source: 'manual' }
          } else if (followProxyTz) {
            const synced = await syncVmTimezoneFromProxy(cfg.paths.project, proxyPool, id, {
              force: true,
              persist: false,
            })
            if (!synced.ok) {
              return json(res, 400, {
                ok: false,
                error: {
                  type: 'invalid_request_error',
                  code: synced.reason || 'proxy_timezone_unknown',
                  message: '未能从代理节点取到时区，请先检测代理地理位置',
                },
              })
            }
            timezoneSync = { applied: false, timezone: synced.timezone, source: 'proxy_geo' }
          }
          if (hasConcurrency && next !== null) {
            const vm = applyVmConcurrency(id, next, { override: true })
            if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
          }
          if (hasRpm && nextRpm !== null) {
            const vm = applyVmRpm(id, nextRpm, { override: true })
            if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
          }
          if ((hasConcurrency && next === null) || (hasRpm && nextRpm === null)) {
            const vm = inheritVmScheduling(id, {
              concurrency: hasConcurrency && next === null,
              rpm: hasRpm && nextRpm === null,
            })
            if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
          }
          if (hasSessionSlots) {
            if (body.session_slots === null) {
              inheritVmScheduling(id, { sessionSlots: true })
            } else {
              const vm = applyVmSessionSlots(id, normalizeSessionSlots(body.session_slots), { override: true })
              if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
            }
          }
          if (hasMaxSessions) {
            if (body.max_sessions === null) {
              const vm = inheritVmScheduling(id, { maxSessions: true })
              if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
            } else {
              const vm = ctx.applyVmMaxSessions(id, body.max_sessions, { override: true })
              if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
            }
          }
          if (hasMaxPrimarySessions || hasMaxSubagents) {
            const vm = patchVmRecord(cfg.paths.project, id, (record) => ({
              policy: {
                ...record.policy,
                ...(hasMaxPrimarySessions && {
                  maxPrimarySessions: body.max_primary_sessions,
                  maxPrimarySessionsOverride: body.max_primary_sessions !== null,
                }),
                ...(hasMaxSubagents && {
                  maxSubagentsPerSession: body.max_subagents_per_session,
                  maxSubagentsPerSessionOverride: body.max_subagents_per_session !== null,
                }),
              },
            }))
            if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
            ctx.poolScheduler?.notifyCapacity?.()
            ctx.poolScheduler?.signalChange?.()
          }
          if (parsedQuotaOverride) {
            const vm = applyVmQuotaOverride(id, parsedQuotaOverride.value)
            if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
            notifySchedulerTelemetry()
          }
          if (hasModels) {
            const parsed = parseAllowedModelsPatch(body.allowed_models, { vm: currentVm })
            const vm = persistAllowedModels(cfg.paths.project, id, parsed.value)
            if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
          }
          if (hasAuthScheme) {
            const vm = persistSlotAuthScheme(cfg.paths.project, id, body.auth_scheme || body.authScheme)
            if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
            try {
              const host = slotHost(vm)
              await (host.syncCredentials || host.onImport)?.(vm, path.join(cfg.paths.project, 'vms', id))
            } catch (error) {
              return json(res, 502, {
                ok: false,
                error: {
                  code: 'credential_sync_failed',
                  message: String(error?.message || 'failed to sync auth_scheme to slot'),
                },
              })
            }
          }
          let slotPolicyResult = null
          if (hasSlotPolicy) {
            const parsed = parseSlotEnginePolicyPatch(body)
            const patchIdentity = panelIdentity(req)
            const bindSubscription =
              !req.apiKeyKind &&
              patchIdentity.role === 'admin' &&
              !!patchIdentity.user &&
              sameOriginPost(req, cfg.base_url)
            slotPolicyResult = await applySlotPolicyWithRuntimeLocked(id, parsed.patch, { bindSubscription })
            if (!slotPolicyResult.ok) {
              const status =
                slotPolicyResult.code === 'vm_not_found'
                  ? 404
                  : slotPolicyResult.code?.startsWith('license_')
                    ? 403
                    : slotPolicyResult.code === 'gpt_engine_forbidden' ||
                        slotPolicyResult.code === 'crag_debian13_crag_only'
                      ? 400
                      : 503
              return json(res, status, {
                ok: false,
                error: {
                  code: slotPolicyResult.code,
                  message: slotPolicyResult.error || 'inference engine switch failed',
                },
              })
            }
            if (Object.prototype.hasOwnProperty.call(parsed.patch, 'prompt_mask_override')) {
              notifySchedulerConfigChanged('vm_prompt_mask_override')
            }
          }
          if (parsedScheduleLevel) {
            const vm = persistVmScheduleLevel(cfg.paths.project, id, parsedScheduleLevel.value)
            if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
          }
          if (parsedActiveHours) {
            const vm = persistVmActiveHours(cfg.paths.project, id, parsedActiveHours.value)
            if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
          }
          if (hasTimezone) {
            const prevZone = currentVm.timezone || ''
            const vm = persistVmTimezone(cfg.paths.project, id, timezoneSync.timezone, { source: 'manual' })
            if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
            const kernel = projectSlotKernelConfig(vm)
            timezoneSync.applied = true
            timezoneSync.kernel_hot = kernel?.changed === true
            const freshVm = getVm(cfg.paths.project, id)
            if (freshVm?.status === 'running') {
              if (freshVm.runtime?.type === 'kvm') {
                await pushLiveSlotTimezoneSync(cfg.paths.project, freshVm).catch(() => null)
              } else if (prevZone !== timezoneSync.timezone) {
                timezoneSync.restart_recommended_for_tz = true
              }
            }
          } else if (followProxyTz) {
            const synced = await syncVmTimezoneFromProxy(cfg.paths.project, proxyPool, id, { force: true })
            timezoneSync = { applied: synced.applied, timezone: synced.timezone, source: 'proxy_geo' }
            if (synced.applied) {
              const kernel = projectSlotKernelConfig({ id })
              timezoneSync.kernel_hot = kernel?.changed === true
              const freshVm = getVm(cfg.paths.project, id)
              if (freshVm?.status === 'running' && freshVm.runtime?.type !== 'kvm') {
                timezoneSync.restart_recommended_for_tz = true
              }
            }
          }
          if (nextName != null && nextName !== String(currentVm.name || '')) {
            const slotIdent = slotRegistry?.getBySlotId?.(id) || slotRegistry?.getByRawId?.(id) || null
            const namePatch = {
              name: nextName,
              ...(slotIdent?.slot_code && !currentVm.slot_code ? { slot_code: slotIdent.slot_code } : {}),
              ...(Number.isInteger(slotIdent?.slot_seq) && currentVm.slot_seq == null
                ? { slot_seq: slotIdent.slot_seq }
                : {}),
            }
            const renamed = patchVmRecord(cfg.paths.project, id, namePatch)
            if (!renamed) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
            try {
              slotRegistry?.syncSlotMetadata?.({
                rawId: id,
                provider: isCodexVm(currentVm) ? 'openai' : 'anthropic',
                displayName: nextName,
              })
            } catch {}
          }
          if (hasWeight) {
            const nextWeight = body.weight === null ? 10 : body.weight
            const vm = patchVmRecord(cfg.paths.project, id, (record) => ({
              policy: { ...(record.policy || {}), weight: nextWeight },
            }))
            if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
          }
          if (parsedSubscriptionExpiresAt) {
            const vm = persistVmSubscriptionExpiresAt(cfg.paths.project, id, parsedSubscriptionExpiresAt.value)
            if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
          }
          let memoryRaiseResult = null
          if (hasMemory) {
            const requestedMemory =
              body.machine && typeof body.machine === 'object' && !Array.isArray(body.machine)
                ? body.machine.memory
                : body.memory
            const liveVm = getVm(cfg.paths.project, id) || currentVm
            const raiseMemory = ctx.raiseDockerSlotMemory || raiseDockerSlotMemory
            const raised = await raiseMemory(cfg.paths.project, liveVm, requestedMemory, {
              routing: ctx.routingConfig,
            })
            if (!raised.ok) {
              const status =
                raised.code === 'vm_not_found'
                  ? 404
                  : raised.code === 'invalid_memory' ||
                      raised.code === 'memory_not_increased' ||
                      raised.code === 'kvm_memory_raise_forbidden'
                    ? 400
                    : 502
              return json(res, status, {
                ok: false,
                error: {
                  code: raised.code,
                  message: raised.message,
                  requested: raised.requested ?? requestedMemory ?? null,
                  container_memory: raised.container_memory ?? null,
                  current: raised.current ?? null,
                  application_state: raised.application_state ?? null,
                  config_unchanged: raised.config_unchanged ?? null,
                  rollback_attempted: raised.rollback_attempted ?? false,
                  rollback_succeeded: raised.rollback_succeeded ?? false,
                  before_memory: raised.before_memory ?? null,
                  before_swap_bytes: raised.before_swap_bytes ?? null,
                  observed_memory_swap: raised.observed_memory_swap ?? null,
                },
              })
            }
            memoryRaiseResult = {
              previous: raised.previous,
              memory: raised.memory,
              container_memory: raised.container_memory,
            }
          }
          if (afoPatch.any) {
            const afoApplied = await applyAfoVmPatchFields({
              id,
              projectRoot: cfg.paths.project,
              currentVm: getVm(cfg.paths.project, id) || currentVm,
              validated: afoPatch,
              body,
              afoCfg,
              proxyPool,
              supplierTagStore,
              setScheduleOff,
              bindVmProxy,
              syncVmTimezoneFromProxy,
            })
            if (!afoApplied.ok) {
              return json(res, afoApplied.status || 400, {
                ok: false,
                error: { code: afoApplied.code || 'invalid_request', message: afoApplied.message },
              })
            }
          }
          const detail = await panel.buildVmDetail({
            cfg,
            accountQuota,
            id,
            routingConfig: ctx.routingConfig,
            poolScheduler: ctx.poolScheduler,
            schedulerRuntime: resolveSchedulerRuntime(),
            requestLog,
            proxyPool,
            kernelHealth: panelKernelHealth,
            clusterNodes: clusterNodesOf(ctx),
            supplierTagStore,
            dailySessionGate: resolveDailySessionGate(),
            slotRegistry,
            lifecycleTracker,
            role: panelIdentity(req).role,
            ownerUserId: panelIdentity(req).role === 'user' ? req.panelUserId : null,
          })
          if (slotPolicyResult && detail?.data) {
            if (slotPolicyResult.reclaim_pending) detail.data.reclaim_pending = true
            if (slotPolicyResult.deferred_start) {
              detail.data.deferred_start = true
              detail.data.deferred_reason = slotPolicyResult.deferred_reason || null
              detail.data.start_error = slotPolicyResult.start_error || null
            }
            detail.data.engine_switch = {
              configured_engine: slotPolicyResult.configured_engine,
              resolved_engine: slotPolicyResult.resolved_engine,
              active_engine: slotPolicyResult.active_engine,
              runtime: slotPolicyResult.runtime,
            }
          }
          if (timezoneSync && detail?.data) detail.data.timezone_sync = timezoneSync
          if (memoryRaiseResult && detail?.data) detail.data.memory_raise = memoryRaiseResult
          return json(res, 200, detail)
        })
      }
      // Explicit quota refresh: no inference request or cached-success response.
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/usage\/query$/.test(p)) {
        const id = p.split('/')[4]
        let body = {}
        try {
          body = (await readBody(req, 4096)) || {}
        } catch (error) {
          return json(res, error?.status || 400, {
            ok: false,
            error: { code: error?.code || 'invalid_request', message: String(error?.message || 'invalid JSON body') },
          })
        }
        if (typeof body !== 'object' || Array.isArray(body)) {
          return json(res, 400, {
            ok: false,
            error: { code: 'invalid_request', message: 'Request body must be a JSON object' },
          })
        }
        const forceReconcile = body.force_reconcile === true || body.reconcile_headers === true
        const result = await queryActiveUsage({
          projectRoot: cfg.paths.project,
          vm: getVm(cfg.paths.project, id),
          accountQuota,
          forceReconcile,
        })
        return json(res, result.status, result.body)
      }
      // POST /api/panel/vms/:id/warmup — start (or restart) the ramp manually.
      // body { target_rpm? } optional; codex slots are out of scope.
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/warmup$/.test(p)) {
        if (!(await requireAuthAsync(req, res))) return
        const id = p.split('/')[4]
        const body = await readBody(req).catch(() => ({}))
        if (isCodexVm(getVm(cfg.paths.project, id) || { id }))
          return json(res, 400, { ok: false, error: { message: 'warmup 仅支持 Claude 槽位' } })
        const cfg2 = normalizeWarmupConfig(ctx.routingConfig?.warmup)
        const targetRpm = body?.target_rpm != null ? Number(body.target_rpm) : undefined
        const vmPath = path.join(cfg.paths.project, 'vms', `${id}.json`)
        const result = await withVmLock(vmPath, async () => {
          const vm = getVm(cfg.paths.project, id)
          if (!vm) return { status: 404, body: { ok: false, error: { message: 'vm not found' } } }
          let base = 0
          try {
            base = successCountSince(getDb(), id, vm.policy?.warmup?.started_at || null) || 0
          } catch {}
          const segment = startWarmup(vm, {
            targetRpm: Number.isFinite(targetRpm) ? targetRpm : cfg2.target_rpm,
            baseSuccessRequests: vm.policy?.warmup ? 0 : base,
            config: cfg2,
          })
          atomicWriteJson(vmPath, vm, { mode: 0o600 })
          accountQuota.setMaxRpmForVm(id, segment.target_rpm, { override: true })
          return {
            status: 200,
            body: {
              ok: true,
              warmup: warmupSummary(vm.policy, {
                schedulable: vm.schedulable !== false,
                fatalWindowHours: cfg2.fatal_window_hours,
              }),
            },
          }
        })
        return json(res, result.status, result.body)
      }

      // POST /api/panel/vms/:id/warmup/graduate — drop the ramp now (operator override).
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/warmup\/graduate$/.test(p)) {
        if (!(await requireAuthAsync(req, res))) return
        const id = p.split('/')[4]
        const vmPath = path.join(cfg.paths.project, 'vms', `${id}.json`)
        const result = await withVmLock(vmPath, async () => {
          const vm = getVm(cfg.paths.project, id)
          if (!vm) return { status: 404, body: { ok: false, error: { message: 'vm not found' } } }
          if (!warmupOf(vm)) return { status: 409, body: { ok: false, error: { message: '该槽位不在预热中' } } }
          const record = graduateWarmup(vm)
          atomicWriteJson(vmPath, vm, { mode: 0o600 })
          // Same path as the automatic graduation: restore tier/default RPM
          // (never write 0/unlimited) and sync the scheduler runtime.
          inheritVmScheduling(id, { rpm: true })
          notifySchedulerConfigChanged('warmup_graduate')
          return { status: 200, body: { ok: true, graduated: record } }
        })
        return json(res, result.status, result.body)
      }

      // POST /api/panel/vms/:id/probe
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/probe$/.test(p)) {
        const id = p.split('/')[4]
        const result = await panel.buildProbeOne({
          cfg,
          accountQuota,
          id,
          hop: true,
          force: true,
          routingConfig: ctx.routingConfig,
          slotRegistry,
          lifecycleTracker,
          applyVmConcurrency,
          applyVmRpm,
        })
        if (result.status) return json(res, result.status, result.body)
        return json(res, 200, result)
      }
      // POST /api/panel/vms/:id/exit-probe — geo probe through the slot's real exit.
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/exit-probe$/.test(p)) {
        const id = p.split('/')[4]
        const vm = getVm(cfg.paths.project, id)
        if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
        const result = await probeVmExitGeo(vm)
        if (!result.ok)
          return json(res, 502, {
            ok: false,
            error: { code: result.code || 'exit_probe_failed', message: result.error },
          })
        return json(res, 200, panel.ok({ vm_id: id, ...result }))
      }
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/openai-quota\/refresh$/.test(p)) {
        const id = p.split('/')[4]
        const result = await panel.buildOpenaiQuotaRefresh({ cfg, id, routingConfig: ctx.routingConfig })
        if (result.status) return json(res, result.status, result.body)
        return json(res, 200, result)
      }
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/openai-quota\/reset$/.test(p)) {
        const id = p.split('/')[4]
        const result = await panel.buildOpenaiQuotaReset({ cfg, id, routingConfig: ctx.routingConfig })
        if (result.status) return json(res, result.status, result.body)
        return json(res, 200, result)
      }
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/claude-reset\/query$/.test(p)) {
        const id = p.split('/')[4]
        const result = await panel.buildClaudeResetQuery({ cfg, id })
        if (result.status) return json(res, result.status, result.body)
        return json(res, 200, result)
      }
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/claude-reset\/redeem$/.test(p)) {
        const id = p.split('/')[4]
        // A body that cannot be read must not fall back to the server's next grant.
        let body
        try {
          body = (await readBody(req, 4096)) || {}
        } catch (error) {
          return json(res, 400, {
            ok: false,
            error: { code: 'invalid_request', message: String(error?.message || 'invalid JSON body') },
          })
        }
        const result = await panel.buildClaudeResetRedeem({
          cfg,
          accountQuota,
          id,
          idempotencyKey: req.headers['idempotency-key'],
          card: body.card,
        })
        if (result.status) return json(res, result.status, result.body)
        return json(res, 200, result)
      }

      if (req.method === 'GET' && /^\/api\/panel\/vms\/[^/]+\/test-schedule$/.test(p)) {
        return await handleVmTestSchedule(req, res, p.split('/')[4])
      }
      if (req.method === 'PUT' && /^\/api\/panel\/vms\/[^/]+\/test-schedule$/.test(p)) {
        return await handleVmTestSchedule(req, res, p.split('/')[4])
      }
      if (req.method === 'DELETE' && /^\/api\/panel\/vms\/[^/]+\/test-schedule$/.test(p)) {
        return await handleVmTestSchedule(req, res, p.split('/')[4])
      }

      if (req.method === 'GET' && p === '/api/panel/test-schedule/default') {
        return await handleVmTestScheduleDefault(req, res)
      }
      if (req.method === 'PUT' && p === '/api/panel/test-schedule/default') {
        return await handleVmTestScheduleDefault(req, res)
      }
      if (req.method === 'POST' && p === '/api/panel/test-schedule/sync') {
        return await handleVmTestScheduleSync(req, res)
      }

      // POST /api/panel/vms/:id/test-chat — test model connectivity through this VM
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/test-chat$/.test(p)) {
        const id = p.split('/')[4]
        const body = await readBody(req, 64 * 1024).catch(() => ({}))
        const result = await runVmTestChat({
          projectRoot: cfg.paths.project,
          vmId: id,
          model: body.model || body.model_id || '',
          prompt: body.prompt || body.message || '',
          max_tokens: body.max_tokens,
          reasoning_effort: body.reasoning_effort || body.effort,
          timeoutMs: body.timeout_ms || body.timeoutMs,
          baseUrl: resolveSelfLoopbackBaseUrl(cfg),
          apiKey: cfg.api_key,
          catalogClientVersion: ctx.routingConfig.codex?.catalog_client_version,
          accountQuota,
          nodePenalty: ctx.poolScheduler?.nodePenalties?.()?.get(id) || null,
        })
        if (result?.ok) {
          const rt = ctx.schedulerRuntime || ctx.poolScheduler?.schedulerRuntime
          const hasUnrest = typeof rt?.unrestNode === 'function'
          const vm = getVm(cfg.paths.project, id)
          if (vm) {
            try {
              panel.clearVmCooldown({
                cfg,
                accountQuota,
                poolScheduler: ctx.poolScheduler,
                schedulerRuntime: ctx.schedulerRuntime,
                id,
                clearBan: true,
                skipRuntimeUnrest: hasUnrest,
              })
            } catch {}
            const nodeKey = formatNodeKey(isCodexVm(vm) ? 'codex_vm' : 'claude_vm', vm.id)
            if (hasUnrest) {
              await rt.unrestNode(nodeKey, { clearBan: true }).catch(() => {})
            }
            await rt
              ?.observeCredentialHealth?.({
                node_key: nodeKey,
                source: 'test_chat',
                http_status: 200,
              })
              .catch(() => {})
            try {
              lifecycleTracker?.onCredentialStateChange?.({
                slotId: id,
                provider: isCodexVm(vm) ? 'openai' : 'anthropic',
                isHealthy: true,
                state: 'active',
                reason: 'test_chat_recovered',
                actor: 'system',
              })
            } catch {}
          }
        }
        return json(res, 200, panel.ok(result))
      }
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/count-tokens$/.test(p)) {
        // Same switch as the public entry. `ctx.routingConfig` is a getter on the live
        // object, so flipping it in the panel takes effect without a restart.
        if (!countTokensEnabled(ctx.routingConfig))
          return json(res, 404, { ok: false, error: { code: 'not_found', message: 'not found' } })
        const id = p.split('/')[4]
        const vm = getVm(cfg.paths.project, id)
        if (!vm) return json(res, 404, { ok: false, error: { code: 'vm_not_found', message: 'vm not found' } })
        const mode = credentialModeOfVm(vm)
        if (!isAnySetupTokenMode(mode) && !isApiKeyMode(mode)) {
          return json(res, 400, {
            ok: false,
            error: {
              code: 'count_tokens_unsupported',
              message: 'count_tokens 只支持 Setup Token / Console API Key，完整 OAuth 走 Claude Code Messages usage',
            },
          })
        }
        const reqBody = await readBody(req, 256 * 1024).catch(() => ({}))
        const model = String(reqBody.model || reqBody.model_id || '').trim()
        const messages = Array.isArray(reqBody.messages) ? reqBody.messages : null
        if (!model || !messages?.length) {
          return json(res, 400, {
            ok: false,
            error: { code: 'invalid_request', message: 'model 与 messages 必填' },
          })
        }
        const anthropicBody = { model, messages }
        if (reqBody.system != null) anthropicBody.system = reqBody.system
        if (Array.isArray(reqBody.tools)) anthropicBody.tools = reqBody.tools
        // Route through public `/v1/messages/count_tokens` loopback so panel probes never bypass
        // gateway prompt policy or dial the worker directly.
        const hop = await runVmCountTokensLoopback({
          baseUrl: resolveSelfLoopbackBaseUrl(cfg),
          apiKey: cfg.api_key,
          vmId: id,
          body: anthropicBody,
          timeoutMs: Math.min(Math.max(Number(reqBody.timeout_ms || reqBody.timeoutMs) || 45000, 5000), 120000),
        })
        if (!hop.ok) {
          const err = hop.body?.error || {}
          return json(res, hop.status || 502, {
            ok: false,
            error: {
              code: err.code || 'count_tokens_failed',
              message: err.message || 'count_tokens 失败',
              type: err.type || undefined,
            },
          })
        }
        return json(
          res,
          200,
          panel.ok({
            vm_id: id,
            model,
            credential_mode: mode,
            input_tokens: Number(hop.body?.input_tokens) || 0,
            usage: hop.body || null,
            via: hop.via,
          }),
        )
      }
      // GET /api/panel/test-models — models available for test dropdown
      if (req.method === 'GET' && p === '/api/panel/test-models') {
        const platform = url.searchParams.get('platform') || url.searchParams.get('kind') || ''
        const vmId = url.searchParams.get('vm_id') || url.searchParams.get('vm') || ''
        if (vmId && userMissesVmId(req, cfg.paths.project, vmId)) {
          return json(res, 404, { ok: false, error: { message: 'vm not found' } })
        }
        // A live refresh rewrites the shared Codex catalog; only admins may trigger it.
        const refresh =
          panelIdentity(req).role === 'admin' &&
          (url.searchParams.get('refresh') === '1' || url.searchParams.get('refresh') === 'true')
        const payload = await resolveTestModels({
          projectRoot: cfg.paths.project,
          vmId,
          platform,
          refresh,
        })
        return json(res, 200, panel.ok(payload))
      }

      if (req.method === 'POST' && p === '/api/panel/vms/schedule/hold') {
        const body = await readBody(req, 8192).catch(() => ({}))
        const reason = String(body?.reason || KERNEL_UPDATE_HOLD).slice(0, 64)
        const ids = holdSchedulableSlots(cfg.paths.project, reason)
        const drain = await waitForSlotDrain(ctx.poolScheduler, ids)
        if (!drain.ok) {
          const restored = resumeSchedulableSlots(cfg.paths.project, ids, reason)
          return json(res, 409, {
            ok: false,
            error: { code: 'slots_busy', message: '在途请求未结束，已恢复调度' },
            data: { paused: ids.length, restored: restored.length, inflight: drain.inflight, drained: false },
          })
        }
        return json(res, 200, panel.ok({ paused: ids.length, inflight: 0, drained: true }))
      }
      if (req.method === 'POST' && p === '/api/panel/vms/schedule/resume') {
        const body = await readBody(req, 8192).catch(() => ({}))
        const reason = String(body?.reason || KERNEL_UPDATE_HOLD).slice(0, 64)
        const ids = (listVms(cfg.paths.project) || []).filter((vm) => isMaintenanceHold(vm, reason)).map((vm) => vm.id)
        const restored = resumeSchedulableSlots(cfg.paths.project, ids, reason)
        return json(res, 200, panel.ok({ restored: restored.length }))
      }

      // POST /api/panel/vms/:id/schedulable — enable or disable scheduling for this VM
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/schedulable$/.test(p)) {
        const id = p.split('/')[4]
        if (!getVm(cfg.paths.project, id)) {
          const e = makeError({
            type: ErrorType.NOT_FOUND,
            code: ErrorCode.VM_NOT_FOUND,
            message: 'vm not found',
            status: 404,
          })
          return json(res, e.status, { ok: false, error: e.body.error })
        }
        const body = await readBody(req, 8192).catch(() => ({}))
        if (typeof body?.schedulable !== 'boolean') {
          return json(res, 400, { ok: false, error: { message: 'schedulable required' } })
        }
        const currentVm = getVm(cfg.paths.project, id)
        const credentialFailure =
          /oauth_revoked|oauth_invalid_grant|invalid_grant|refresh_token_missing|token has been revoked|token_revoked|invalidated oauth token/i.test(
            `${currentVm?.claude?.refresh_error || ''} ${currentVm?.schedule_disabled_reason || ''}`,
          )
        if (body.schedulable && credentialFailure) {
          return json(res, 409, {
            ok: false,
            error: { code: 'credential_unavailable', message: '凭证已失效或吊销，请重新导入凭证后再开启调度' },
          })
        }
        const reason = body.schedulable ? null : body.reason || 'disabled'
        const actor = panelIdentity(req).user || panelIdentity(req).role || 'operator'
        const summary = setScheduleOff(cfg.paths.project, id, !body.schedulable, {
          reason,
          preserveStatus: true,
          lifecycleTracker,
          actor,
        })
        if (body.schedulable && summary?.schedulable !== false) {
          const codex = isCodexVm(currentVm)
          const rt = ctx.schedulerRuntime || ctx.poolScheduler?.schedulerRuntime
          if (typeof rt?.unrestNode === 'function') {
            await rt
              .unrestNode(formatNodeKey(codex ? 'codex_vm' : 'claude_vm', id), {
                ...(body.clear_ban ? { clearBan: true } : {}),
              })
              .catch(() => {})
          } else if (codex) {
            ctx.poolScheduler?.unrestCodexNode?.(id)
          } else {
            ctx.poolScheduler?.unrestVmNode?.(id)
          }
        }
        try {
          const provider = isCodexVm(currentVm) ? 'openai' : 'anthropic'
          const healthy = summary?.schedulable !== false
          lifecycleTracker?.onCredentialStateChange?.({
            slotId: id,
            provider,
            isHealthy: healthy,
            state: healthy ? (provider === 'openai' ? 'normal' : 'ok') : 'disabled',
            actor,
          })
        } catch {}
        return json(
          res,
          200,
          panel.ok({
            id,
            schedulable: summary?.schedulable !== false,
            schedule_manual: summary?.schedule_manual === true,
            schedule_disabled_reason: summary?.schedule_disabled_reason || null,
            status: summary?.status || null,
          }),
        )
      }
      // POST /api/panel/vms/:id/cooldown/clear — drop 401/quota leftover so the slot re-enters
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/cooldown\/clear$/.test(p)) {
        const id = p.split('/')[4]
        const body = await readBody(req, 8192).catch(() => ({}))
        const clearBan = Boolean(body?.clear_ban)
        const rt = ctx.schedulerRuntime || ctx.poolScheduler?.schedulerRuntime
        const hasUnrest = typeof rt?.unrestNode === 'function'
        const result = panel.clearVmCooldown({
          cfg,
          accountQuota,
          poolScheduler: ctx.poolScheduler,
          schedulerRuntime: ctx.schedulerRuntime,
          id,
          clearBan,
          skipRuntimeUnrest: hasUnrest,
        })
        if (result.status) return json(res, result.status, result.body)
        if (hasUnrest) {
          const vm = getVm(cfg.paths.project, id)
          if (vm) {
            await rt
              .unrestNode(formatNodeKey(isCodexVm(vm) ? 'codex_vm' : 'claude_vm', vm.id), {
                ...(clearBan ? { clearBan: true } : {}),
              })
              .catch(() => {})
          }
        }
        return json(res, 200, result)
      }
      // POST /api/panel/vms/:id/circuit/reset — clear Rust node penalty for a Claude slot
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/circuit\/reset$/.test(p)) {
        const id = decodeURIComponent(p.split('/')[4])
        const result = panel.resetVmCircuit({
          cfg,
          poolScheduler: ctx.poolScheduler,
          schedulerRuntime: ctx.schedulerRuntime,
          id,
        })
        if (result.status) return json(res, result.status, result.body)
        return json(res, 200, result)
      }
      // POST /api/panel/vms/:id/activate
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/activate$/.test(p)) {
        const id = p.split('/')[4]
        if (!getVm(cfg.paths.project, id)) {
          const e = makeError({
            type: ErrorType.NOT_FOUND,
            code: ErrorCode.VM_NOT_FOUND,
            message: 'vm not found',
            status: 404,
          })
          return json(res, e.status, { ok: false, error: e.body.error })
        }
        return json(res, 200, panel.ok(activateVmSlot(id)))
      }

      // POST /api/panel/vms/:id/deactivate
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/deactivate$/.test(p)) {
        const id = p.split('/')[4]
        if (!getVm(cfg.paths.project, id)) {
          const e = makeError({
            type: ErrorType.NOT_FOUND,
            code: ErrorCode.VM_NOT_FOUND,
            message: 'vm not found',
            status: 404,
          })
          return json(res, e.status, { ok: false, error: e.body.error })
        }
        return json(res, 200, panel.ok(deactivateVmSlot(id)))
      }

      // POST /api/panel/vms/:id/update-claude-code — Claude CLI runtime was removed
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/update-claude-code$/.test(p)) {
        return json(res, 410, {
          ok: false,
          error: {
            code: 'claude_cli_removed',
            message: 'Claude CLI runtime was replaced by the Go slot worker; build and roll out the worker instead',
          },
        })
      }

      // DELETE /api/panel/vms/:id — remove VM record, cli-home, unbind proxy.
      // ?force=1: the slot's node is gone; skip the node teardown, still clean up here.
      if (req.method === 'DELETE' && /^\/api\/panel\/vms\/[^/]+$/.test(p)) {
        const id = p.split('/')[4]
        if (!isValidVmId(id)) {
          return json(res, 400, { ok: false, error: { message: 'invalid vm id' } })
        }
        const force = url.searchParams.get('force') === '1'
        const vmPath = path.join(cfg.paths.project, 'vms', `${id}.json`)
        return await withVmLock(vmPath, async () => {
          const vm = getVm(cfg.paths.project, id)
          if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
          const active = getActiveVmId(cfg.paths.project)
          if (active === id && listVms(cfg.paths.project).some((slot) => slot.id !== id)) {
            return json(res, 409, { ok: false, error: { message: 'cannot delete active VM, switch active first' } })
          }
          if (denyIfUserCannotDeleteVm(req, res, vm, json)) return true
          if (isCodexVm(vm)) {
            await (ctx.codexKernelOps?.removeSharedCodexAccount || removeSharedCodexAccount)(id, {
              projectRoot: cfg.paths.project,
            }).catch(() => null)
          }
          const gone = force
            ? await forgetNodeSlot(vm, ctx.cragSubscription, ctx.clusterManager)
            : await teardownSlot(vm, ctx.cragSubscription)
          if (!gone.ok) {
            return json(res, gone.httpStatus || 409, {
              ok: false,
              error: { code: gone.code || 'vm_destroy_failed', message: gone.error || 'VM teardown failed' },
            })
          }
          removeRecordedRunPlacement(cfg.paths.project, vm)
          // Detach this VM only — do not unbind other slots sharing the SOCKS5.
          try {
            proxyPool.unbindVm(id)
          } catch {}
          try {
            fs.rmSync(path.join(cfg.paths.project, 'vms', id), { recursive: true, force: true })
          } catch {}
          if (isCodexVm(vm)) {
            try {
              fs.rmSync(codexComputerDir(cfg.paths.project, id), { recursive: true, force: true })
            } catch {}
          }
          fs.unlinkSync(vmPath)
          invalidateVmSlotReadCache(cfg.paths.project, id)
          try {
            const provider = isCodexVm(vm) ? 'openai' : 'anthropic'
            const deleteActor = panelIdentity(req).user || panelIdentity(req).role || 'operator'
            const prevPending = sanitizeAutoStop(vm.auto_stop)
            if (prevPending?.state === 'pending') {
              lifecycleTracker?.recordEvent?.({
                slotId: id,
                provider,
                slotCode: vm.slot_code || null,
                email: (isCodexVm(vm) ? vm.codex?.email : vm.claude?.email) || vm.email || null,
                ownerUserId: normalizeOwnerId(vm.owner_user_id),
                eventType: 'auto_close_cancelled',
                reason: 'vm_deleted',
                detail: prevPending.reason,
                actor: deleteActor,
                meta: {
                  death_reason: prevPending.reason,
                  detected_at: prevPending.detected_at,
                  previous_due_at: prevPending.due_at,
                },
                idempotencyKey: `auto_close_cancelled:${id}:${prevPending.detected_at}:vm_deleted`,
              })
            }
            lifecycleTracker?.onCredentialEnded?.({
              slotId: id,
              provider,
              status: 'deleted',
              reason: 'vm_deleted',
              actor: deleteActor,
            })
            slotRegistry?.markSlotInactive?.(id, provider)
          } catch {}
          try {
            supplierTagStore.remove('vm', id)
          } catch {}
          try {
            vmTestSchedule.remove(id)
          } catch {}
          if (active === id) {
            clearActiveVm(cfg.paths.project)
            try {
              clearActiveVmFromDb()
            } catch {}
            try {
              reloadActiveVm(cfg)
            } catch {}
          }
          try {
            removeVmFromDb(id)
          } catch {}
          try {
            const chat = path.join(cfg.paths.project, 'vms', `${id}-chat.json`)
            if (fs.existsSync(chat)) fs.unlinkSync(chat)
          } catch {}
          return json(
            res,
            200,
            panel.ok({
              deleted: id,
              ...(gone.reclaim_pending && { reclaim_pending: true }),
              ...(gone.node && { remote_teardown: 'skipped', node_state: gone.node.state }),
            }),
          )
        })
      }
      // POST /api/panel/vms/:id/reset — destroy container + home, recreate same slot
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/reset$/.test(p)) {
        const id = p.split('/')[4]
        const vmPath = path.join(cfg.paths.project, 'vms', `${id}.json`)
        if (!fs.existsSync(vmPath)) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
        const body = await readBody(req, 32 * 1024).catch(() => ({}))
        const mode = body.mode === 'keep' ? 'keep' : 'traits'
        return await withVmLock(vmPath, async () => {
          if (!fs.existsSync(vmPath)) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
          const prev = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
          const prevAccountId = prev?.claude?.account_uuid || prev?.account_uuid || null
          const gone = await teardownSlot(prev, mode === 'traits' ? ctx.cragSubscription : null)
          if (!gone.ok) {
            return json(res, 500, { ok: false, error: { message: gone.error || 'destroy failed', code: gone.code } })
          }
          let { vm } = recreateVmFiles(cfg.paths.project, prev, { mode })
          if (mode !== 'keep') {
            try {
              const resetActor = panelIdentity(req).user || panelIdentity(req).role || 'operator'
              const provider = isCodexVm(prev) ? 'openai' : 'anthropic'
              const prevPending = sanitizeAutoStop(prev.auto_stop)
              if (prevPending?.state === 'pending') {
                lifecycleTracker?.recordEvent?.({
                  slotId: id,
                  provider,
                  slotCode: prev.slot_code || null,
                  email: (isCodexVm(prev) ? prev.codex?.email : prev.claude?.email) || prev.email || null,
                  ownerUserId: normalizeOwnerId(prev.owner_user_id),
                  eventType: 'auto_close_cancelled',
                  reason: 'vm_reset',
                  detail: prevPending.reason,
                  actor: resetActor,
                  meta: {
                    death_reason: prevPending.reason,
                    detected_at: prevPending.detected_at,
                    previous_due_at: prevPending.due_at,
                  },
                  idempotencyKey: `auto_close_cancelled:${id}:${prevPending.detected_at}:vm_reset`,
                })
              }
              lifecycleTracker?.onCredentialEnded?.({
                slotId: id,
                provider,
                status: 'unloaded',
                reason: 'vm_reset',
                actor: resetActor,
              })
            } catch {}
            try {
              await resolveSchedulerRuntime()?.deleteSticky?.({
                node_type: isCodexVm(prev) ? 'codex_vm' : 'claude_vm',
                node_id: id,
              })
            } catch {}
            resetSlotSessionState({ vmId: id, accountId: prevAccountId, vmEpoch: vm?.slot_epoch })
          }
          try {
            invalidateLiveCredentialCache()
          } catch {}
          if (!hasBoundExit(vm.proxy)) {
            try {
              const allocated = proxyPool.allocateForVm(id, {
                ownerUserId: vm.owner_user_id || null,
                allowPlatformFallback: afoBackendModeStore.getConfig().allow_platform_proxy_fallback,
              })
              if (allocated) {
                bindVmProxy(cfg.paths.project, id, proxyPool.getProxyForVm(id))
                adoptVmProxyBinding(vm, getVm(cfg.paths.project, id))
              }
            } catch {}
          }
          if (!hasBoundExit(vm.proxy)) {
            vm =
              (patchVmRecord(cfg.paths.project, id, { status: 'stopped' }),
              markUnschedulable(cfg.paths.project, id, 'proxy_required'),
              getVm(cfg.paths.project, id)) || vm
            return json(res, 409, {
              ok: false,
              error: { code: 'proxy_required', message: 'No healthy SOCKS5 is available for this VM' },
              vm: summarizeVm(vm, cfg.paths.project, ctx.routingConfig),
              destroyed: gone.action,
            })
          }
          const boot = await startSlotReady(vm, cfg.paths.project, { recreate: true, routing: ctx.routingConfig })
          if (!boot.ok) {
            vm =
              (patchVmRecord(cfg.paths.project, id, { status: 'stopped' }),
              markUnschedulable(cfg.paths.project, id, 'runtime_start_failed', {
                message: String(boot.error || 'runtime start failed').slice(0, 240),
              }),
              getVm(cfg.paths.project, id)) || vm
            if (gone.action !== 'absent') {
              return json(res, 500, {
                ok: false,
                error: { message: boot.error || 'runtime start failed', code: boot.code },
                vm: summarizeVm(vm, cfg.paths.project, ctx.routingConfig),
                destroyed: gone.action,
              })
            }
            return json(
              res,
              200,
              panel.ok({
                vm: summarizeVm(vm, cfg.paths.project, ctx.routingConfig),
                destroyed: gone.action,
                recreated: true,
                mode,
                runtime: panel.publicSlotBoot(boot),
              }),
            )
          }
          vm =
            (patchVmRecord(cfg.paths.project, id, { status: 'running' }),
            mode === 'keep' ? null : markUnschedulable(cfg.paths.project, id, 'no_credential'),
            getVm(cfg.paths.project, id)) || vm
          return json(
            res,
            200,
            panel.ok({
              vm: summarizeVm(getVm(cfg.paths.project, id) || vm),
              destroyed: gone.action,
              recreated: true,
              mode,
              boot: panel.publicSlotBoot(boot),
            }),
          )
        })
      }

      // POST /api/panel/vms/:id/credential/clear - drop the account, keep the slot.
      // local patch (patches/clear-credential): clear the credential only; the slot
      // and its container stay exactly as they are, so a new account can be
      // imported into the same slot afterwards.
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/credential\/clear$/.test(p)) {
        const id = p.split('/')[4]
        const vmPath = path.join(cfg.paths.project, 'vms', `${id}.json`)
        if (!fs.existsSync(vmPath)) {
          return json(res, 404, { ok: false, error: { code: 'vm_not_found', message: 'VM not found' } })
        }
        await readBody(req, 32 * 1024).catch(() => ({}))
        return await withVmLock(vmPath, async () => {
          if (!fs.existsSync(vmPath)) {
            return json(res, 404, { ok: false, error: { code: 'vm_not_found', message: 'VM not found' } })
          }
          const prev = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
          prev.id = prev.id || id
          if (req[INTEGRATION_DELEGATED] === true) {
            const tokenId = req[INTEGRATION_TOKEN_ID] || null
            if (!tokenId || prev.integration_token_id !== tokenId) {
              return json(res, 403, {
                ok: false,
                error: {
                  code: 'vm_not_owned',
                  message: 'Integration tokens may only clear credentials on slots they created',
                },
              })
            }
          }
          const prevAccountId = prev?.claude?.account_uuid || prev?.account_uuid || null
          const slotDir = path.join(cfg.paths.project, 'vms', id)
          if (isCodexVm(prev)) {
            await (ctx.codexKernelOps?.removeSharedCodexAccount || removeSharedCodexAccount)(id, {
              projectRoot: cfg.paths.project,
            }).catch(() => null)
          }
          try {
            await (slotHost(prev).wipeSlotCredentials?.(prev, slotDir) ??
              slotHost(prev).clearSlotState?.(prev, slotDir))
          } catch (err) {
            console.warn(`[credential/clear] vm=${id} wipeSlotCredentials failed: ${err?.message || err}`)
          }
          const removed = []
          for (const file of [
            path.join(slotDir, 'codex-credentials.json'),
            path.join(slotDir, 'cli-home', '.codex', 'auth.json'),
            path.join(slotDir, 'cli-home', '.claude', 'credentials.json'),
            path.join(slotDir, 'cli-home', '.claude', '.credentials.json'),
          ]) {
            try {
              if (fs.existsSync(file)) {
                fs.rmSync(file, { force: true })
                removed.push(path.relative(cfg.paths.project, file))
              }
            } catch {}
          }
          const wipedState = wipeSlotSessionAndTelemetryState(slotDir)
          for (const rel of wipedState.removed) {
            removed.push(path.relative(cfg.paths.project, path.join(slotDir, rel)))
          }
          for (const claudeJsonPath of [
            path.join(slotDir, 'cli-home', '.claude.json'),
            path.join(slotDir, 'cli-home', '.claude', '.claude.json'),
          ]) {
            try {
              if (!fs.existsSync(claudeJsonPath)) continue
              const parsed = JSON.parse(fs.readFileSync(claudeJsonPath, 'utf8'))
              if (parsed && typeof parsed === 'object') {
                delete parsed.oauthAccount
                delete parsed.userID
                delete parsed.machineID
                atomicWriteJson(claudeJsonPath, parsed, { mode: 0o600 })
              }
            } catch {}
          }
          const vm =
            patchVmRecord(cfg.paths.project, id, (record) => {
              record.email = null
              record.account_uuid = null
              record.org_uuid = null
              record.expires_at = null
              record.codex = record.codex?.installation_id ? { installation_id: record.codex.installation_id } : {}
              record.claude = {}
              const kvmSlot = isKvmRuntime(record)
              const hadMachineProfile =
                !kvmSlot &&
                Boolean(
                  (record.machine_profile && typeof record.machine_profile === 'object') ||
                    record.machine_profile_opt_in === true ||
                    record.machine_profile_mode === '3os',
                )
              delete record.machine_profile
              if (kvmSlot) delete record.machine_profile_opt_in
              delete record.subscription_expires_at
              delete record.subscription_expires_account
              if (hadMachineProfile) {
                record.machine_profile_opt_in = true
                if (record.fingerprint && typeof record.fingerprint === 'object') {
                  delete record.fingerprint.device_id
                  delete record.fingerprint.os_family
                }
              }
              record.slot_epoch = (Number(record.slot_epoch) || 0) + 1
              record.worker_credential = null
              record.refresh_status = null
              record.refresh_error = null
              record.restriction_reason = null
              record.restriction_until = null
              delete record.auto_stop
              migrateScheduleRecord(record)
              applyUnschedulable(record, 'no_credential')
              return record
            }) || prev
          try {
            await resolveSchedulerRuntime()?.deleteSticky?.({
              node_type: isCodexVm(prev) ? 'codex_vm' : 'claude_vm',
              node_id: id,
            })
          } catch {}
          resetSlotSessionState({ vmId: id, accountId: prevAccountId, vmEpoch: vm?.slot_epoch })
          if (!isCodexVm(vm) && !slotHost(vm).native && fs.existsSync(path.join(slotDir, 'run', 'kernel.json'))) {
            try {
              writeKernelConfig(cfg.paths.project, vm, { routing: ctx.routingConfig, publish: true })
              if (!vm.node_id && isKvmRuntime(vm) && isCustomKvmMode({ vm })) {
                await syncCustomKvmSlotFiles(cfg.paths.project, vm, {
                  homeDir: path.join(slotDir, 'cli-home'),
                  runDir: path.join(slotDir, 'run'),
                  targets: ['kernel_config'],
                  timeoutMs: 3000,
                }).catch(() => null)
              }
            } catch {}
          }
          try {
            invalidateLiveCredentialCache()
          } catch {}
          // The kernel still holds the old token in memory: stop it, then bring a
          // credential-less kernel back so the slot matches an empty slot.
          const kernel = { stopped: false, restarted: false, error: null }
          try {
            const codexMode = (ctx.codexKernelOps?.getCodexKernelMode || getCodexKernelMode)()
            if (isCodexVm(vm)) {
              if (codexMode === 'shared') {
                // Already removed from shared daemon above; do not re-register an empty credential-less slot.
                kernel.stopped = true
                kernel.restarted = false
              } else {
                kernel.stopped = !!stopCodexKernel(id)
                const started = await ensureCodexKernel(
                  slotExec(cfg.paths.project, getVm(cfg.paths.project, id) || vm),
                  {
                    timeoutMs: 8000,
                  },
                )
                kernel.restarted = !!started?.ok
                if (!started?.ok) kernel.error = started?.reason || 'codex_kernel_start_failed'
              }
            } else if (!slotHost(vm).native && process.env.KIN_CRS_MOCK !== '1') {
              const exec = slotExec(cfg.paths.project, getVm(cfg.paths.project, id) || vm)
              await notifyRustKernelSlotReset(exec, { wipeDisk: true }).catch(() => null)
              const restarted = await restartRustKernel(exec, { routing: ctx.routingConfig, timeoutMs: 15_000 })
              kernel.restarted = !!restarted?.ok
              if (!restarted?.ok) {
                kernel.error = restarted?.error || restarted?.reason || 'rust_kernel_restart_failed'
                console.warn(`[credential/clear] vm=${id} restartRustKernel failed: ${kernel.error}`)
              }
            } else {
              triggerRustKernelSlotReset(prev, slotDir, { wipeDisk: true })
            }
          } catch (e) {
            kernel.error = String(e?.message || e).slice(0, 160)
          }
          try {
            const repo = ctx.accountQuota?.repo
            const row = repo && typeof repo.get === 'function' ? repo.get(id) : null
            if (row && typeof repo.save === 'function') repo.save({ ...row, email: null, name: id })
          } catch {}
          try {
            const provider = isCodexVm(prev) ? 'openai' : 'anthropic'
            const clearActor = panelIdentity(req).user || panelIdentity(req).role || 'operator'
            const prevPending = sanitizeAutoStop(prev.auto_stop)
            if (prevPending?.state === 'pending') {
              lifecycleTracker?.recordEvent?.({
                slotId: id,
                provider,
                slotCode: prev.slot_code || null,
                email: (isCodexVm(prev) ? prev.codex?.email : prev.claude?.email) || prev.email || null,
                ownerUserId: normalizeOwnerId(prev.owner_user_id),
                eventType: 'auto_close_cancelled',
                reason: 'credential_cleared',
                detail: prevPending.reason,
                actor: clearActor,
                meta: {
                  death_reason: prevPending.reason,
                  detected_at: prevPending.detected_at,
                  previous_due_at: prevPending.due_at,
                },
                idempotencyKey: `auto_close_cancelled:${id}:${prevPending.detected_at}:credential_cleared`,
              })
            }
            lifecycleTracker?.onCredentialEnded?.({
              slotId: id,
              provider,
              status: 'unloaded',
              reason: 'credential_cleared',
              actor: clearActor,
            })
            slotRegistry?.syncSlotMetadata?.({ rawId: id, provider, email: null, clearEmail: true })
          } catch {}
          const saved = getVm(cfg.paths.project, id) || vm
          return json(
            res,
            200,
            panel.ok({
              cleared: { vm_id: id, files: removed, kernel },
              vm: summarizeVm(saved, cfg.paths.project, ctx.routingConfig),
            }),
          )
        })
      }
      // POST /api/panel/vms/:id/reset-fingerprint
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/reset-fingerprint$/.test(p)) {
        const id = p.split('/')[4]
        const vmPath = path.join(cfg.paths.project, 'vms', `${id}.json`)
        return await withVmLock(vmPath, async () => {
          if (!fs.existsSync(vmPath)) {
            return json(res, 404, { ok: false, error: { message: 'vm not found' } })
          }
          let vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
          const prevPhysicalMachineId = String(vm.fingerprint?.guest_machine_id || '').trim()
          const generated = assignComputerFingerprint(cfg.paths.project, vm, {
            taken: takenFingerprintKeys(listVms(cfg.paths.project), { exceptId: id }),
          })
          const physicalMachineId = String(generated.guest_machine_id || prevPhysicalMachineId || '').trim()
          vm.timezone = generated.timezone
          vm.locale = generated.locale
          vm.fingerprint = applyGeneratedFingerprint({}, generated)
          if (physicalMachineId) vm.fingerprint.guest_machine_id = physicalMachineId
          vm.updated_at = generated.reset_at
          const slotDir = path.join(cfg.paths.project, 'vms', id)
          const homeDir = path.join(slotDir, 'cli-home')
          if (!isCodexVm(vm) && (vm.claude?.account_uuid || vm.claude?.email || vm.machine_profile)) {
            vm.slot_epoch = (Number(vm.slot_epoch) || 0) + 1
            vm.profile_generation = (Number(vm.profile_generation) || 0) + 1
            const kvmSlot = isKvmRuntime(vm)
            let ensured = { profile: null }
            if (kvmSlot) {
              delete vm.machine_profile
              delete vm.machine_profile_opt_in
            } else {
              ensured = ensureVmSlotMachineProfile(
                vm,
                {
                  accountUuid: vm.claude?.account_uuid || vm.account_uuid || null,
                  email: vm.claude?.email || vm.email || null,
                  orgUuid: vm.claude?.org_uuid || vm.org_uuid || null,
                  timezoneHint: vm.timezone,
                },
                { forceReseed: true },
              )
              if (ensured.profile) {
                vm.machine_profile_opt_in = true
              }
              if (ensured.profile?.reseed_nonce) {
                vm.profile_reseed_nonce = ensured.profile.reseed_nonce
              }
            }
            if (physicalMachineId && vm.fingerprint && typeof vm.fingerprint === 'object') {
              vm.fingerprint.guest_machine_id = physicalMachineId
            }
            try {
              syncSlotClaudeProfileJson(homeDir, vm, {
                workDir: '/run/kin/work',
                containerHome: slotHome(vm),
                wipeAccountState: false,
              })
            } catch {}
            try {
              const liveCred = readWorkerCredentialFile(homeDir)
              if (liveCred) {
                if (kvmSlot) {
                  if (Object.hasOwn(liveCred, 'machineProfile') || Object.hasOwn(liveCred, 'machine_profile')) {
                    const { machineProfile: _mp1, machine_profile: _mp2, ...restCred } = liveCred
                    writeWorkerCredentialFile(homeDir, restCred, { includeMachineProfile: false })
                  }
                } else if (ensured.profile) {
                  const kernelSupportsMp = slotSupportsMachineProfileKernel(cfg.paths.project, vm, { homeDir })
                  if (kernelSupportsMp) {
                    writeWorkerCredentialFile(homeDir, {
                      ...liveCred,
                      machineProfile: toPublicSlotMachineProfile(ensured.profile),
                    })
                  } else {
                    const { machineProfile: _mp1, machine_profile: _mp2, ...restCred } = liveCred
                    writeWorkerCredentialFile(homeDir, restCred, { includeMachineProfile: false })
                  }
                }
              }
            } catch {}
            resetSlotSessionState({
              vmId: id,
              accountId: vm.claude?.account_uuid || vm.account_uuid || null,
              vmEpoch: vm.slot_epoch,
            })
          }
          atomicWriteJson(vmPath, vm, { mode: 0o600 })
          if (physicalMachineId) writeGuestMachineIdFile(cfg.paths.project, id, physicalMachineId)
          applyOfficialFingerprintToVm(vmPath, homeDir)
          try {
            vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
            if (fs.existsSync(fingerprintDir(cfg.paths.project, id))) {
              const tzSync = syncSlotIdentityTimezoneAndPreset(cfg.paths.project, vm, {
                timezone: vm.timezone,
                locale: vm.locale,
              })
              if (tzSync?.ok && vm.status === 'running' && vm.runtime?.type === 'kvm') {
                await pushLiveSlotTimezoneSync(cfg.paths.project, vm, tzSync).catch(() => null)
              }
            }
            if (!isCodexVm(vm) && !slotHost(vm).native) {
              if (fs.existsSync(path.join(slotDir, 'run', 'kernel.json'))) {
                writeKernelConfig(cfg.paths.project, vm, { routing: ctx.routingConfig, publish: true })
              }
              const host = slotHost(vm)
              await host.syncCredentials?.(vm, slotDir)?.catch?.((err) => {
                console.warn(`[reset-fingerprint] vm=${id} syncCredentials failed: ${err?.message || err}`)
              })
              await host.syncClaudeProfile?.(vm, slotDir)?.catch?.((err) => {
                console.warn(`[reset-fingerprint] vm=${id} syncClaudeProfile failed: ${err?.message || err}`)
              })
              if (!vm.node_id && isKvmRuntime(vm) && isCustomKvmMode({ vm })) {
                await syncCustomKvmSlotFiles(cfg.paths.project, vm, {
                  homeDir,
                  runDir: path.join(slotDir, 'run'),
                  targets: ['credentials', 'kernel_config', 'managed_preset'],
                  timeoutMs: 3000,
                }).catch(() => null)
              }
              if (process.env.KIN_CRS_MOCK !== '1') {
                const exec = slotExec(cfg.paths.project, vm)
                await notifyRustKernelSlotReset(exec, { wipeDisk: true }).catch(() => null)
                await restartRustKernel(exec, { routing: ctx.routingConfig, timeoutMs: 15_000 }).catch((err) => {
                  console.warn(`[reset-fingerprint] vm=${id} restartRustKernel failed: ${err?.message || err}`)
                })
              }
            }
          } catch {}
          return json(res, 200, panel.ok({ id, fingerprint: vm.fingerprint }))
        })
      }
      // POST /api/panel/vms/:id/fingerprint/reset — Codex unified Linux physical identity reset
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/fingerprint\/reset$/.test(p)) {
        const id = p.split('/')[4]
        if (!isValidVmId(id)) {
          return json(res, 400, { ok: false, error: { code: 'invalid_vm_id', message: '非法槽位 ID' } })
        }
        const vmPath = path.join(cfg.paths.project, 'vms', `${id}.json`)
        const body = await readBody(req, 4096).catch(() => ({}))
        return await withVmLock(vmPath, async () => {
          const vm = getVm(cfg.paths.project, id)
          if (!vm) {
            return json(res, 404, { ok: false, error: { code: 'vm_not_found', message: 'vm not found' } })
          }
          if (!isCodexVm(vm)) {
            return json(res, 400, {
              ok: false,
              error: { code: 'codex_slot_only', message: '仅 OpenAI/Codex 槽位支持重置统一物理机特征' },
            })
          }
          const computerDir = codexComputerDir(cfg.paths.project, id)
          const prevProfile = readComputerProfile(computerDir)
          const prevRev = Number(prevProfile?.fingerprint_rev)
          const nextRev = Number.isInteger(prevRev) && prevRev >= 1 ? prevRev + 1 : 2
          const { proxyGeo, ip } = resolveProxyGeoAndIp(proxyPool, vm.proxy?.id, vm.proxy)
          const boundIp = ip || prevProfile?.egress?.bound_ip || null
          let identity
          try {
            identity = createUnifiedComputerIdentity({
              projectRoot: cfg.paths.project,
              envId: id,
              outDir: computerDir,
              provider: 'codex',
              platform: 'linux',
              boundIp,
              requestIp: ip || boundIp,
              proxyGeo,
              explicitGeo: body?.geo && typeof body.geo === 'object' ? body.geo : null,
              fingerprintRev: nextRev,
              account: prevProfile?.account || {
                email: vm.codex?.email || vm.email || null,
                chatgpt_account_id: vm.codex?.chatgpt_account_id || null,
              },
              force: true,
            })
          } catch (err) {
            return json(res, 500, {
              ok: false,
              error: {
                code: err?.code || 'fingerprint_reset_failed',
                message: String(err?.message || err).slice(0, 240),
              },
            })
          }
          const nextInstallationId = identity.profile?.device?.installation_id || null
          const updated =
            patchVmRecord(cfg.paths.project, id, (rec) => {
              if (nextInstallationId) {
                rec.device_id = nextInstallationId
                rec.codex = {
                  ...(rec.codex && typeof rec.codex === 'object' ? rec.codex : {}),
                  installation_id: nextInstallationId,
                }
              }
              if (identity.profile?.device?.timezone && rec.timezone_source !== 'manual') {
                rec.timezone = identity.profile.device.timezone
              }
              if (identity.profile?.device?.locale) {
                rec.locale = identity.profile.device.locale
              }
              rec.updated_at = new Date().toISOString()
            }) || vm
          try {
            const shared = await tryUpsertSharedCodex(cfg.paths.project, updated, {
              routingConfig: ctx.routingConfig,
              ops: ctx.codexKernelOps,
              force: true,
            })
            if (!shared.available && updated.status === 'running' && process.env.KIN_CRS_MOCK !== '1') {
              await reloadSlotReady(updated, cfg.paths.project, { routing: ctx.routingConfig }).catch(() => null)
            }
          } catch (err) {
            console.warn(`[codex-fingerprint-reset] vm=${id} kernel sync failed: ${err?.message || err}`)
          }
          const sanitizedProfile = sanitizeComputerProfileForApi(identity.profile)
          return json(
            res,
            200,
            panel.ok({
              ok: true,
              computer_profile: sanitizedProfile,
              vm: {
                ...summarizeVm(updated, cfg.paths.project, ctx.routingConfig),
                computer_profile: sanitizedProfile,
              },
            }),
          )
        })
      }
      // POST /api/panel/vms/:id/migrate-host — migrate legacy Docker/KVM Codex slot to host runtime
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/migrate-host$/.test(p)) {
        const id = p.split('/')[4]
        if (!isValidVmId(id)) {
          return json(res, 400, { ok: false, error: { code: 'invalid_vm_id', message: '非法槽位 ID' } })
        }
        const vmPath = path.join(cfg.paths.project, 'vms', `${id}.json`)
        await readBody(req, 4096).catch(() => ({}))
        return await withVmLock(vmPath, async () => {
          const vm = getVm(cfg.paths.project, id)
          if (!vm) {
            return json(res, 404, { ok: false, error: { code: 'vm_not_found', message: 'vm not found' } })
          }
          if (!isCodexVm(vm)) {
            return json(res, 400, {
              ok: false,
              error: { code: 'codex_slot_only', message: '仅 OpenAI/Codex 槽位支持迁移到宿主机模式' },
            })
          }
          const { proxyGeo, ip } = resolveProxyGeoAndIp(proxyPool, vm.proxy?.id, vm.proxy)
          const migrateFn = ctx.migrateCodexSlotToHost || migrateCodexSlotToHost
          const migrated = await migrateFn(vm, {
            projectRoot: cfg.paths.project,
            boundIp: ip,
            requestIp: ip,
            proxyGeo,
          })
          if (!migrated?.ok) {
            return json(res, 500, {
              ok: false,
              error: {
                code: migrated?.error || 'migrate_host_failed',
                message: String(migrated?.message || migrated?.error || '宿主机迁移失败').slice(0, 240),
              },
            })
          }
          const updated = getVm(cfg.paths.project, id) || migrated.vm || vm
          try {
            await tryUpsertSharedCodex(cfg.paths.project, updated, {
              routingConfig: ctx.routingConfig,
              ops: ctx.codexKernelOps,
            })
          } catch (err) {
            console.warn(`[codex-migrate-host] vm=${id} kernel sync failed: ${err?.message || err}`)
          }
          const profile = migrated.computer_profile || readComputerProfile(codexComputerDir(cfg.paths.project, id))
          const sanitizedProfile = sanitizeComputerProfileForApi(profile)
          return json(
            res,
            200,
            panel.ok({
              ok: true,
              already_host: Boolean(migrated.already_host),
              migrated_from: migrated.migrated_from || null,
              container_removed: Boolean(migrated.container_removed),
              computer_profile: sanitizedProfile,
              vm: {
                ...summarizeVm(updated, cfg.paths.project, ctx.routingConfig),
                computer_profile: sanitizedProfile,
              },
            }),
          )
        })
      }
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/reconcile-fingerprint$/.test(p)) {
        const id = p.split('/')[4]
        const vmPath = path.join(cfg.paths.project, 'vms', `${id}.json`)
        return await withVmLock(vmPath, async () => {
          if (!fs.existsSync(vmPath)) {
            return json(res, 404, { ok: false, error: { message: 'vm not found' } })
          }
          const result = applyOfficialFingerprintToVm(vmPath, officialCcHome(cfg.paths.project, id))
          const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
          return json(
            res,
            200,
            panel.ok({
              vm_id: id,
              ...result,
              identity_source: vm.fingerprint?.identity_source || null,
              has_official_user: !!vm.fingerprint?.official_user_id,
              has_official_machine: !!vm.fingerprint?.official_machine_id,
            }),
          )
        })
      }

      // GET /api/panel/vms/:id/health?range=24h|7d — request success / error buckets for the row detail.
      if (req.method === 'GET' && /^\/api\/panel\/vms\/[^/]+\/health$/.test(p)) {
        const id = p.split('/')[4]
        const vm = getVm(cfg.paths.project, id)
        if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
        if (!requestLog?.healthBuckets)
          return json(res, 503, { ok: false, error: { message: 'request log unavailable' } })
        const range = new URL(req.url || '/', 'http://localhost').searchParams.get('range') === '7d' ? '7d' : '24h'
        const shape = range === '7d' ? { slots: 84, slotMin: 120 } : { slots: 48, slotMin: 30 }
        const now = Date.now()
        const start = new Date(now - shape.slots * shape.slotMin * 60_000).toISOString()
        const buckets = requestLog.healthBuckets({ now, vmId: id, ...shape }).get(id) || null
        return json(res, 200, {
          range,
          slot_min: shape.slotMin,
          start,
          buckets,
          top_errors: requestLog.topErrors({ vmId: id, since: start }),
        })
      }

      // GET /api/panel/vms/:id/seed-settings
      if (req.method === 'GET' && /^\/api\/panel\/vms\/[^/]+\/seed-settings$/.test(p)) {
        const id = p.split('/')[4]
        const vm = getVm(cfg.paths.project, id)
        if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
        const observed = await readSeedSettings(cfg.paths.project, vm)
        const seed_policy = defaultSeedPolicy(vm.seed_policy || {})
        const debug = new URL(req.url || '/', 'http://localhost').searchParams.get('debug') === '1'
        const payload = {
          vm_id: id,
          seed_policy,
          ...seedTelemetryContract(seed_policy, {
            disableNonessentialTraffic: telemetryDisableNonessentialTraffic(ctx.routingConfig),
          }),
          upload_interval_seconds: telemetryUploadInterval(ctx.routingConfig),
          ...observed,
        }
        if (debug) {
          try {
            const logResult = await readTelemetryUploadLogWithStatus(cfg.paths.project, vm, ctx.routingConfig)
            payload.telemetry_log = logResult.entries
            if (logResult.status) payload.telemetry_runtime = logResult.status
          } catch {
            payload.telemetry_log = []
            payload.telemetry_log_error = 'telemetry_log_unavailable'
          }
        } else {
          const runtime = await readCragTelemetryRuntime(cfg.paths.project, vm, ctx.routingConfig)
          if (runtime) payload.telemetry_runtime = runtime
        }
        return json(res, 200, panel.ok(payload))
      }
      // PUT /api/panel/vms/:id/seed-settings
      if (req.method === 'PUT' && /^\/api\/panel\/vms\/[^/]+\/seed-settings$/.test(p)) {
        const id = p.split('/')[4]
        const vmPath = path.join(cfg.paths.project, 'vms', `${id}.json`)
        if (!fs.existsSync(vmPath)) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
        const body = await readBody(req, 256 * 1024)
        return await withVmLock(`seed-settings:${vmPath}`, async () => {
          let vm = getVm(cfg.paths.project, id)
          if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
          const patch = { ...(body.seed_policy || {}) }
          for (const key of [
            'telemetry_disabled',
            'reject_client_settings',
            'reject_client_metadata_identity',
            'theme',
            'extra_env',
            'settings_json_override',
            'claude_setting',
          ]) {
            if (Object.hasOwn(body, key)) patch[key] = body[key]
          }
          if (Object.hasOwn(body, 'claude.setting')) patch.claude_setting = body['claude.setting']
          if (
            isCodexVm(vm) ||
            (slotHost(vm).native && isTelemetryEnabled(defaultSeedPolicy({ ...(vm.seed_policy || {}), ...patch })))
          ) {
            return json(res, 409, {
              ok: false,
              error: { code: 'telemetry_unsupported', message: '此槽不支持 VM 原生遥测' },
            })
          }
          const followProxyTz = body.timezone_follow_proxy === true || body.timezoneFollowProxy === true
          const hasTimezone = Object.hasOwn(body, 'timezone')
          const hasLocale = Object.hasOwn(body, 'locale')
          let timezone = null
          let locale = null
          if (hasLocale) {
            locale = body.locale == null || body.locale === '' ? STANDARD_LOCALE : String(body.locale)
            if (!SLOT_LOCALES.includes(locale)) {
              return json(res, 400, {
                ok: false,
                error: { code: 'invalid_locale', message: `语言必须是 ${SLOT_LOCALES.join('、')}` },
              })
            }
          }
          if (hasTimezone) {
            timezone = validTimezone(body.timezone)
            if (!timezone) {
              return json(res, 400, {
                ok: false,
                error: {
                  type: 'invalid_request_error',
                  code: 'invalid_timezone',
                  message: '时区必须是有效的 IANA 名称，如 Asia/Tokyo',
                  param: 'timezone',
                },
              })
            }
          } else if (followProxyTz) {
            const route = JSON.stringify({ node_id: vm.node_id, proxy: vm.proxy })
            const synced = await syncVmTimezoneFromProxy(cfg.paths.project, proxyPool, id, {
              force: true,
              persist: false,
            })
            if (!synced.ok) {
              return json(res, 400, {
                ok: false,
                error: {
                  type: 'invalid_request_error',
                  code: synced.reason || 'proxy_timezone_unknown',
                  message: '未能从代理节点取到时区，请先检测代理地理位置',
                },
              })
            }
            vm = getVm(cfg.paths.project, id)
            if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
            if (route !== JSON.stringify({ node_id: vm.node_id, proxy: vm.proxy })) {
              return json(res, 409, {
                ok: false,
                error: { code: 'proxy_binding_changed', message: '代理绑定已变化，请重新保存时区设置' },
              })
            }
            timezone = synced.timezone
          }
          // Only patch owned fields on the latest record under the shared VM lock,
          // never an object held across geo/publication awaits or racing with PATCH/stop.
          const persisted = await withVmLock(vmPath, () => {
            if (!fs.existsSync(vmPath)) return { missing: true }
            const latest = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
            const nextPolicy = defaultSeedPolicy({ ...(latest.seed_policy || {}), ...patch })
            const isUnsupported = slotHost(latest).native || isCodexVm(latest)
            if (isCodexVm(latest) || (isUnsupported && isTelemetryEnabled(nextPolicy))) {
              return { unsupportedTelemetry: true }
            }
            if (timezone) {
              latest.timezone = timezone
              latest.timezone_source = hasTimezone ? 'manual' : 'proxy_geo'
              if (latest.fingerprint && typeof latest.fingerprint === 'object') latest.fingerprint.timezone = timezone
              if (latest.machine_profile && typeof latest.machine_profile === 'object') {
                latest.machine_profile = { ...latest.machine_profile, timezone }
              }
            }
            if (locale) {
              latest.locale = locale
              if (latest.fingerprint && typeof latest.fingerprint === 'object') latest.fingerprint.locale = locale
              if (latest.machine_profile && typeof latest.machine_profile === 'object') {
                latest.machine_profile = { ...latest.machine_profile, locale }
              }
            }
            latest.seed_policy = nextPolicy
            latest.updated_at = new Date().toISOString()
            atomicWriteJson(vmPath, latest, { mode: 0o600 })
            return { vm: latest, next: nextPolicy, unsupported: isUnsupported }
          })
          if (persisted.missing) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
          if (persisted.unsupportedTelemetry) {
            return json(res, 409, {
              ok: false,
              error: { code: 'telemetry_unsupported', message: '此槽不支持 VM 原生遥测' },
            })
          }
          vm = persisted.vm
          const { next, unsupported } = persisted
          if (
            (timezone || locale) &&
            !isCodexVm(vm) &&
            (isKvmRuntime(vm) || (vm.machine_profile && typeof vm.machine_profile === 'object'))
          ) {
            const slotDir = path.join(cfg.paths.project, 'vms', id)
            const homeDir = path.join(slotDir, 'cli-home')
            try {
              const liveCred = readWorkerCredentialFile(homeDir)
              if (liveCred) {
                if (isKvmRuntime(vm)) {
                  if (Object.hasOwn(liveCred, 'machineProfile') || Object.hasOwn(liveCred, 'machine_profile')) {
                    const { machineProfile: _mp1, machine_profile: _mp2, ...restCred } = liveCred
                    writeWorkerCredentialFile(homeDir, restCred, { includeMachineProfile: false })
                    await slotHost(vm)
                      .syncCredentials?.(vm, slotDir)
                      ?.catch?.(() => null)
                  }
                } else if (slotSupportsMachineProfileKernel(cfg.paths.project, vm, { homeDir })) {
                  writeWorkerCredentialFile(homeDir, {
                    ...liveCred,
                    machineProfile: toPublicSlotMachineProfile(vm.machine_profile),
                  })
                  await slotHost(vm)
                    .syncCredentials?.(vm, slotDir)
                    ?.catch?.(() => null)
                }
              }
            } catch {}
            if (!slotHost(vm).native && fs.existsSync(path.join(slotDir, 'run', 'kernel.json'))) {
              try {
                writeKernelConfig(cfg.paths.project, vm, { routing: ctx.routingConfig, publish: true })
              } catch {}
            }
          }
          const usesLocalKvmPreset = !vm.node_id && isKvmRuntime(vm) && isCustomKvmMode({ vm })
          if (!usesLocalKvmPreset && fs.existsSync(fingerprintDir(cfg.paths.project, id))) {
            try {
              const tzSync = syncSlotIdentityTimezoneAndPreset(cfg.paths.project, vm, {
                timezone: vm.timezone,
                locale: vm.locale,
                telemetryEnabled: isTelemetryEnabled(next),
              })
              if (tzSync?.ok && vm.status === 'running' && vm.runtime?.type === 'kvm') {
                await pushLiveSlotTimezoneSync(cfg.paths.project, vm, tzSync).catch(() => null)
              }
            } catch {}
          }
          let service
          if (unsupported) {
            service = await withVmLock(`seed-publication:${vmPath}`, async () => {
              const outcome = {
                ok: false,
                wrote: false,
                supported: false,
                state: 'unsupported',
                published: false,
                applied: false,
              }
              const revision = (record) =>
                JSON.stringify([record.node_id, record.runtime, record.seed_policy, record.timezone, record.locale])
              try {
                const host = slotHost(vm)
                const existing = await host.seedFiles(vm, path.join(cfg.paths.project, 'vms', id))
                const fresh = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
                if (revision(fresh) !== revision(vm)) throw new Error('seed_publication_superseded')
                outcome.seed = writeSlotSeedFiles(cfg.paths.project, fresh, null, {
                  existingSettings:
                    existing.files['settings.json'] === null ? {} : JSON.parse(existing.files['settings.json']),
                  replaceEnv: Object.hasOwn(body, 'extra_env') || Object.hasOwn(body, 'settings_json_override'),
                  routing: ctx.routingConfig,
                })
                outcome.wrote = outcome.seed.wrote === true
                const result = await host.syncSeed(fresh, path.join(cfg.paths.project, 'vms', id))
                outcome.published = result.published === true
                if (revision(JSON.parse(fs.readFileSync(vmPath, 'utf8'))) !== revision(fresh))
                  throw new Error('seed_publication_superseded')
                outcome.ok = outcome.published
              } catch {
                outcome.code = 'seed_publish_failed'
                outcome.error = '槽位种子配置尚未确认发布'
              }
              return outcome
            })
          } else {
            service = await applyNativeTelemetry({
              projectRoot: cfg.paths.project,
              vm,
              routing: ctx.routingConfig,
              lifecycle: { watchdog: ctx.kernelWatchdog, poolScheduler: ctx.poolScheduler },
              replaceEnv: Object.hasOwn(body, 'extra_env') || Object.hasOwn(body, 'settings_json_override'),
              ...(ctx.telemetryOps ? { ops: ctx.telemetryOps } : {}),
            })
          }
          const { seed: written, ...publicService } = service
          const data = {
            vm_id: id,
            seed_policy: next,
            ...seedTelemetryContract(next, {
              disableNonessentialTraffic: telemetryDisableNonessentialTraffic(ctx.routingConfig),
            }),
            saved: true,
            published: service.published === true,
            applied: service.applied === true,
            settings_json: written?.settings || null,
            claude_setting: written?.claude_setting ?? null,
            kin_seed: written?.kin_seed || null,
            service: publicService,
          }
          if (!service.ok) {
            return json(res, 502, {
              ok: false,
              error: {
                code: service.code || 'telemetry_not_applied',
                message: service.error || 'VM 原生配置尚未生效',
                ...(service.reason ? { reason: service.reason } : {}),
                ...(service.upstream_message ? { upstream_message: service.upstream_message } : {}),
              },
              data,
            })
          }
          return json(res, 200, panel.ok(data))
        })
      }

      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/wrap-cli\/promote$/.test(p)) {
        const id = p.split('/')[4]
        const vm = getVm(cfg.paths.project, id)
        if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
        if (hostUnsupported(res, vm, 'wrap_cli')) return
        const captured = captureWrapSample(cfg.paths.project, vm)
        if (!captured.ok) return json(res, 400, { ok: false, error: { code: captured.code, message: captured.error } })
        return json(res, 200, panel.ok(captured))
      }
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/wrap-cli\/repair$/.test(p)) {
        const id = p.split('/')[4]
        const body = await readBody(req, 8 * 1024).catch(() => ({}))
        const mode = body.mode === 'traits' ? 'traits' : 'keep'
        return await withVmLock(path.join(cfg.paths.project, 'vms', `${id}.json`), async () => {
          const vm = getVm(cfg.paths.project, id)
          if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
          if (isCodexVm(vm)) {
            return json(res, 409, {
              ok: false,
              error: { code: 'codex_kernel_only', message: 'Codex 槽只使用控制面 Codex kernel' },
            })
          }
          if (slotHost(vm).bakedKernel) {
            const refreshed = await refreshCluster(cfg.paths.project, [vm], { routing: ctx.routingConfig })
            const item = refreshed.items[0] || {
              ok: false,
              code: 'slot_payload_refresh_failed',
              error: '集群槽换镜像失败',
            }
            if (!item.ok) return json(res, 400, { ok: false, error: { code: item.code, message: item.error } })
            return json(
              res,
              200,
              panel.ok({ mode, wrap: { ok: true, baked: true, image: item.image }, kernel: item.kernel }),
            )
          }
          if (mode === 'traits') {
            const gone = await teardownSlot(vm, ctx.cragSubscription)
            if (!gone.ok)
              return json(res, 500, { ok: false, error: { code: gone.code, message: gone.error || '重建新特征失败' } })
            const rebuilt = recreateVmFiles(cfg.paths.project, vm, { mode: 'traits' })
            const boot = await startSlotReady(rebuilt.vm, cfg.paths.project, {
              recreate: true,
              routing: ctx.routingConfig,
            })
            if (!boot.ok)
              return json(res, 500, {
                ok: false,
                error: { code: boot.code, message: boot.error || '重建新特征后启动失败' },
              })
            return json(res, 200, panel.ok({ mode, rebuild: 'traits', boot: panel.publicSlotBoot(boot) }))
          }
          const wrap = materializeResolvedKernel(cfg.paths.project, vm, { routing: ctx.routingConfig })
          if (!wrap.ok) return json(res, 400, { ok: false, error: { code: wrap.code, message: wrap.error } })
          writeKernelConfig(cfg.paths.project, vm, { routing: ctx.routingConfig })

          let kernel = { ok: false, skipped: true, reason: 'engine_not_rust' }
          if (resolveInferenceEngine(vm, ctx.routingConfig) === 'rust') {
            kernel = await restartRustKernel(slotExec(cfg.paths.project, vm))
          }

          return json(res, 200, panel.ok({ mode, wrap, kernel }))
        })
      }

      if (req.method === 'GET' && /^\/api\/panel\/vms\/[^/]+\/official-cc-bootstrap$/.test(p)) {
        const id = p.split('/')[4]
        const vm = getVm(cfg.paths.project, id)
        if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
        return json(
          res,
          200,
          panel.ok({
            vm_id: id,
            status: readOfficialCcStatus(officialCcHome(cfg.paths.project, id)),
          }),
        )
      }
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/official-cc-bootstrap$/.test(p)) {
        const id = p.split('/')[4]
        const vm = getVm(cfg.paths.project, id)
        if (!vm) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
        if (hostUnsupported(res, vm, 'official_cc')) return
        if (!canOfficialCc(vm.claude?.mode)) {
          return json(res, 400, {
            ok: false,
            error: { code: 'credential_mode_unsupported', message: '官方初装只支持完整 OAuth' },
          })
        }
        const body = await readBody(req, 8 * 1024)
        const scheduled = scheduleOfficialCcBootstrap({
          vmId: id,
          projectRoot: cfg.paths.project,
          force: body.force !== false,
          collectIdentity: collectSlotIdentity,
          onStats: officialCcStatsHandler(id, vm.claude?.account_uuid),
          routingFile: routingConfigPath,
          config: ctx.routingConfig.official_cc,
          credentialMode: vm.claude?.mode,
          vm,
          manual: true,
        })
        return json(
          res,
          200,
          panel.ok({
            vm_id: id,
            ...scheduled,
            status: readOfficialCcStatus(officialCcHome(cfg.paths.project, id)),
          }),
        )
      }

      if (req.method === 'GET' && /^\/api\/panel\/vms\/[^/]+\/package$/.test(p)) {
        const id = p.split('/')[4]
        res.setHeader?.('Cache-Control', 'no-store')
        res.setHeader?.('Pragma', 'no-cache')
        res.setHeader?.('X-Content-Type-Options', 'nosniff')
        const result = exportVmPackage(cfg.paths.project, id, proxyPool)
        if (!result.ok) return json(res, result.status || 404, { ok: false, error: result.error })
        return json(res, 200, panel.ok(result.package))
      }
      if (req.method === 'PUT' && /^\/api\/panel\/vms\/[^/]+\/package$/.test(p)) {
        const id = p.split('/')[4]
        let rawBody = null
        try {
          rawBody = await readBody(req, 2 * 1024 * 1024)
        } catch (err) {
          if (err?.status === 413) {
            return json(res, 413, {
              ok: false,
              error: { code: err?.code || 'payload_too_large', message: 'JSON 包超过 2 MiB 上限' },
            })
          }
          rawBody = null
        }
        const ident = panelIdentity(req)
        const { doc, options } = unwrapPackageEnvelope(rawBody)
        const proxyIdOverride =
          typeof options.proxy_id === 'string' && options.proxy_id.trim() ? options.proxy_id.trim() : null
        const autoAllocateProxy = !proxyIdOverride && options.auto_allocate_proxy === true
        const allowPlatformProxyFallback =
          ident.role === 'admin' && afoBackendModeStore.getConfig().allow_platform_proxy_fallback === true
        const result = await commitVmPackage({
          projectRoot: cfg.paths.project,
          parsed: parseVmPackage(doc, { ignoreProxy: Boolean(proxyIdOverride || autoAllocateProxy) }),
          mode: 'update',
          targetId: id,
          owner: { role: ident.role, userId: req.panelUserId },
          proxyPool,
          proxyIdOverride,
          autoAllocateProxy,
          allowPlatformProxyFallback,
          slotRegistry,
          lifecycleTracker,
          routingConfig: ctx.routingConfig,
          codexKernelOps: ctx.codexKernelOps,
          actor: ident.user || ident.role || 'operator',
          loadSource: 'vm_package_update',
        })
        if (!result.ok) return json(res, result.status, { ok: false, error: result.error })
        await fillTimezoneFromExit(id)
        let worker = null
        // The package may swap credentials or exit; a running worker keeps the old ones until reloaded.
        if (ctx.packageImportBringUp !== false && result.vm.status === 'running' && process.env.KIN_CRS_MOCK !== '1') {
          setScheduleHold(cfg.paths.project, id, HOLD_MAINTENANCE, { tag: 'package_update_worker_reload' })
          worker = await reloadSlotReady(getVm(cfg.paths.project, id), cfg.paths.project, {
            routing: ctx.routingConfig,
          })
          if (worker.ok) restoreSchedulableIfReady(id, { by: 'credential_import' })
        }
        const saved = getVm(cfg.paths.project, id) || result.vm
        return json(
          res,
          200,
          panel.ok({
            vm: summarizeVm(saved, cfg.paths.project, ctx.routingConfig),
            fingerprint_preserved: result.fingerprint_preserved === true,
            worker_reload: worker ? { ok: !!worker.ok, error: worker.ok ? null : worker.error || null } : null,
          }),
        )
      }
      if (req.method === 'POST' && p === '/api/panel/vms/package') {
        let rawBody = null
        try {
          rawBody = await readBody(req, 2 * 1024 * 1024)
        } catch (err) {
          if (err?.status === 413) {
            return json(res, 413, {
              ok: false,
              error: { code: err?.code || 'payload_too_large', message: 'JSON 包超过 2 MiB 上限' },
            })
          }
          rawBody = null
        }
        const ident = panelIdentity(req)
        if (isGeminiPackageDoc(rawBody)) {
          if (ident.role !== 'admin') {
            return json(res, 403, {
              ok: false,
              error: { code: 'forbidden', message: '只有管理员可以导入 Gemini 完整环境包' },
            })
          }
          const prevRead = req._integrationReadBody
          req._integrationReadBody = async () => rawBody
          try {
            const out = await geminiPanel(req, res, '/api/panel/gemini/package')
            if ((res[PANEL_STATUS_SYM] ?? res.statusCode ?? 200) < 400) {
              notifySchedulerConfigChanged('gemini:POST:/api/panel/gemini/package')
            }
            return out
          } finally {
            if (prevRead === undefined) delete req._integrationReadBody
            else req._integrationReadBody = prevRead
          }
        }
        const { doc, options } = unwrapPackageEnvelope(rawBody)
        const forceStateless = Boolean(req[INTEGRATION_DELEGATED] || options.stateless === true)
        const proxyIdOverride =
          typeof options.proxy_id === 'string' && options.proxy_id.trim() ? options.proxy_id.trim() : null
        const autoAllocateProxy = !proxyIdOverride && options.auto_allocate_proxy === true
        const parsed = parseVmPackage(doc, {
          forceStateless,
          ignoreProxy: Boolean(proxyIdOverride || autoAllocateProxy),
        })
        let ownerOverride = null
        let hasSupplierInput = false
        if (parsed.ok && ident.role === 'admin') {
          const hasOwnerField = Object.hasOwn(options, 'user_id') || Object.hasOwn(options, 'owner_user_id')
          if (hasOwnerField) {
            const rawOwner = Object.hasOwn(options, 'user_id') ? options.user_id : options.owner_user_id
            ownerOverride =
              rawOwner === null || rawOwner === '' || rawOwner === undefined ? null : normalizeOwnerId(rawOwner)
            if (rawOwner != null && rawOwner !== '' && !ownerOverride) {
              return json(res, 400, { ok: false, error: { code: 'invalid_request', message: '无效的租户用户 ID' } })
            }
            const afoCfg = afoBackendModeStore.getConfig()
            if (
              ownerOverride &&
              !afoCfg.allow_external_owner_ids &&
              panelUsers?.getById &&
              !panelUsers.getById(ownerOverride)
            ) {
              return json(res, 404, { ok: false, error: { code: 'user_not_found', message: 'user not found' } })
            }
          }
          try {
            const afoCfg = afoBackendModeStore.getConfig()
            const parsedSupplier = parseSupplierTagInput(options, {
              fallbackOwnerId: ownerOverride,
              defaultSource: afoCfg.enabled ? 'afo' : 'manual',
            })
            hasSupplierInput = Boolean(parsedSupplier?.present)
          } catch (err) {
            return json(res, err?.status || 400, {
              ok: false,
              error: { code: err?.code || 'invalid_supplier_tag', message: String(err?.message || err) },
            })
          }
        }
        if (parsed.ok && ident.role === 'user') {
          const ownerId = normalizeOwnerId(req.panelUserId)
          const quota = clampVmCreateQuota(panelUsers.getById(ownerId)?.vm_create_quota, 0)
          const used = countUserCreatedVms(listVms(cfg.paths.project), ownerId)
          if (!ownerId || quota <= 0 || used >= quota) {
            return json(res, 403, {
              ok: false,
              error: { code: 'vm_create_quota_exceeded', message: '自建虚拟机数量已达上限' },
            })
          }
        }
        const vmsDir = path.join(cfg.paths.project, 'vms')
        const historic = (accountQuota?.snapshot?.().accounts || []).flatMap((a) => [
          { id: a.vm_id },
          { id: a.account_id },
        ])
        const pending = pendingVmIdsIn(vmsDir).map((id) => ({ id }))
        const allowPlatformProxyFallback =
          ident.role === 'admin' && afoBackendModeStore.getConfig().allow_platform_proxy_fallback === true
        const result = await commitVmPackage({
          projectRoot: cfg.paths.project,
          parsed,
          mode: 'create',
          owner: { role: ident.role, userId: req.panelUserId },
          ownerOverride,
          proxyPool,
          proxyIdOverride,
          autoAllocateProxy,
          allowPlatformProxyFallback,
          occupied: [...historic, ...pending],
          forceStateless,
          reserveId: reserveVmId,
          integrationTokenId: req[INTEGRATION_TOKEN_ID] || null,
          telemetryDefaultEnabled: telemetryDefaultEnabled(ctx.routingConfig),
          slotRegistry,
          lifecycleTracker,
          routingConfig: ctx.routingConfig,
          codexKernelOps: ctx.codexKernelOps,
          actor: ident.user || ident.role || 'operator',
          loadSource: 'vm_package_create',
        })
        if (!result.ok) return json(res, result.status, { ok: false, error: result.error })
        if (hasSupplierInput && supplierTagStore?.applyFromBody) {
          try {
            const afoCfg = afoBackendModeStore.getConfig()
            supplierTagStore.applyFromBody('vm', result.vm.id, options, {
              fallbackOwnerId: ownerOverride,
              afoMode: afoCfg.enabled,
              defaultSource: afoCfg.enabled ? 'afo' : 'manual',
            })
          } catch {}
        }
        await fillTimezoneFromExit(result.vm.id)
        const canBindSubscription =
          !req.apiKeyKind && ident.role === 'admin' && !!ident.user && sameOriginPost(req, cfg.base_url)
        const skipStart = ctx.packageImportBringUp === false || options.start === false
        const brought = skipStart
          ? { start_error: null, official_cc_bootstrap: null, probe: null }
          : await bringUpImportedVm(result.vm.id, { bindSubscription: canBindSubscription })
        const saved = getVm(cfg.paths.project, result.vm.id) || result.vm
        return json(
          res,
          result.status,
          panel.ok({
            vm: summarizeVm(saved, cfg.paths.project, ctx.routingConfig),
            renamed_from: result.renamed_from,
            fingerprint_preserved: result.fingerprint_preserved === true,
            proxy_created: result.proxy_created === true,
            start_error: brought.start_error,
            official_cc_bootstrap: brought.official_cc_bootstrap,
            probe: brought.probe,
          }),
        )
      }

      // POST /api/panel/vms/create — configurable seed VM + pure Claude Code home
      if (req.method === 'POST' && p === '/api/panel/vms/create') {
        const body = await readBody(req, 32 * 1024)
        const existing = listVms(cfg.paths.project)
        // Usage, billing and account rows stay keyed by a deleted VM's id; handing that
        // id to a new slot makes it show the old account and spend. Auto-numbering skips them.
        const historic = (accountQuota?.snapshot?.().accounts || []).flatMap((a) => [
          { id: a.vm_id },
          { id: a.account_id },
        ])
        const vmsDir = path.join(cfg.paths.project, 'vms')
        const pending = pendingVmIdsIn(vmsDir).map((pendingId) => ({ id: pendingId }))
        const idx = nextNumericIndex([...existing, ...historic, ...pending])
        const rawId = body.id || 'vm-' + padVm(idx)
        const id = String(rawId).replace(/[^a-zA-Z0-9_-]/g, '')
        if (!isValidVmId(id)) return json(res, 400, { ok: false, error: { message: 'invalid id' } })
        fs.mkdirSync(vmsDir, { recursive: true })
        const vmPath = path.join(vmsDir, id + '.json')
        const releaseVmId = fs.existsSync(vmPath) ? null : reserveVmId(vmsDir, id)
        if (!releaseVmId) {
          return json(res, 409, { ok: false, error: { message: 'vm id exists' } })
        }
        // Every return or throw before the record is written frees the id (see handlePanel).
        cleanups.push(releaseVmId)
        const ident = panelIdentity(req)
        if (ident.role === 'user') {
          const ownerId = normalizeOwnerId(req.panelUserId)
          const quota = clampVmCreateQuota(panelUsers.getById(ownerId)?.vm_create_quota, 0)
          const used = countUserCreatedVms(existing, ownerId)
          if (!ownerId || quota <= 0 || used >= quota) {
            return json(res, 403, {
              ok: false,
              error: { code: 'vm_create_quota_exceeded', message: '自建虚拟机数量已达上限' },
            })
          }
        }
        const afoCfg = afoBackendModeStore.getConfig()
        if (ident.role === 'admin') {
          try {
            parseSupplierTagInput(body, {
              fallbackOwnerId: normalizeOwnerId(body.owner_user_id),
              defaultSource: afoCfg.enabled ? 'afo' : 'manual',
            })
          } catch (err) {
            return json(res, err?.status || 400, {
              ok: false,
              error: { code: err?.code || 'invalid_supplier_tag', message: String(err?.message || err) },
            })
          }
        }
        const startNow = body.start !== false && body.auto_start !== false && body.status !== 'stopped'
        const kindProbe = {}
        stampVmKind(kindProbe, body)
        const codexCreate = isCodexVm(kindProbe)
        const vmDefaults = normalizeVmConfig(ctx.routingConfig?.vm)
        const requestedRuntime = body.runtime_type
        let runtime
        if (requestedRuntime == null || requestedRuntime === '') {
          if (codexCreate) {
            runtime = RUNTIME_HOST
          } else if (afoCfg.enabled) {
            const probe = typeof ctx.probeLocalKvm === 'function' ? ctx.probeLocalKvm : probeLocalKvm
            runtime = await resolveDefaultAnthropicRuntime({
              projectRoot: cfg.paths.project,
              routing: ctx.routingConfig,
              nodeId: body.node_id ? String(body.node_id) : null,
              configuredRuntime: afoCfg.default_anthropic_runtime,
              probeKvm: probe,
            })
          } else {
            runtime = vmDefaults.default_runtime
          }
        } else {
          const kind = String(requestedRuntime).trim().toLowerCase()
          const allowedRuntimes = codexCreate ? ['host', 'docker', 'kvm'] : ['docker', 'kvm']
          if (!allowedRuntimes.includes(kind)) {
            return json(res, 400, {
              ok: false,
              error: {
                type: 'invalid_request_error',
                code: 'invalid_runtime_type',
                message: codexCreate ? 'runtime_type 必须是 host、docker 或 kvm' : 'runtime_type 必须是 docker 或 kvm',
              },
            })
          }
          runtime = kind
        }
        const hostCodexCreate = codexCreate && runtime === RUNTIME_HOST
        const explicitKernel = normalizeOsKernel(body.kernel)
        let wantKernel = hostCodexCreate
          ? null
          : explicitKernel ||
            (!codexCreate && afoCfg.enabled && afoCfg.default_anthropic_kernel
              ? afoCfg.default_anthropic_kernel
              : kernelForIndex(idx))
        const cragDebian13Create = !hostCodexCreate && isCragDebian13Kernel(wantKernel)
        let nodeId = hostCodexCreate ? null : body.node_id ? String(body.node_id) : null
        if (codexCreate && (cragDebian13Create || isCragDebian13Kernel(explicitKernel))) {
          return json(res, 400, {
            ok: false,
            error: { code: 'invalid_create_dataplane', message: 'crag-debian13 仅支持 Anthropic CRAG 槽位' },
          })
        }
        if (Object.hasOwn(body, 'dataplane') && (codexCreate || !['wrap', 'crag'].includes(body.dataplane))) {
          return json(res, 400, {
            ok: false,
            error: { code: 'invalid_create_dataplane', message: '仅 Anthropic 支持选择 cli-node 或 CRAG 推理内核' },
          })
        }
        const effectiveDataplane = !codexCreate ? (cragDebian13Create ? 'crag' : (body.dataplane ?? 'wrap')) : undefined
        const selectedCrag = !codexCreate && effectiveDataplane === 'crag'
        const unsupportedCrag = () =>
          json(res, 409, {
            ok: false,
            error: { code: 'crag_v2_unsupported_placement', message: '此机器不支持 CRAG，只安装标准内核' },
          })
        let machine = null
        if (!hostCodexCreate) {
          try {
            machine = resolveMachineSpec({ config: vmDefaults, overrides: body.machine, runtime })
          } catch (error) {
            if (error?.status === 400 || error?.code === 'invalid_machine') {
              return json(res, 400, {
                ok: false,
                error: { type: 'invalid_request_error', code: 'invalid_machine', message: error.message },
              })
            }
            throw error
          }
        }
        // No node named: auto placement may still pick one by memory/load headroom.
        // Only for admin Docker creates whose exit is not pinned to this host.
        let placement = null
        let releasePlacement = () => {}
        // Early returns after a pick must not leave the hold booked until it lapses.
        cleanups.push(() => releasePlacement())
        const placementPolicy = normalizeAutoPlacement(ctx.routingConfig?.cluster?.auto_placement)
        const wanted = requestedPlacement(body, placementPolicy)
        const exitPinsHost = typeof body.proxy_id === 'string' && isLocalEgressId(body.proxy_id.trim())
        const localCragSupported =
          process.platform === 'linux' && ['amd64', 'arm64'].includes(cragTargetArch(cfg.paths.project))
        const cragCapableNodes = new Set()
        if (
          !hostCodexCreate &&
          wanted.mode === 'auto' &&
          ident.role === 'admin' &&
          runtime !== RUNTIME_KVM &&
          !exitPinsHost
        ) {
          const picked = await (ctx.pickPlacement || pickPlacement)({
            vm: { ...kindProbe, machine },
            // Re-read per ranking: a create that finished since `existing` was read has
            // written its record and dropped its in-flight hold.
            vms: () => listVms(cfg.paths.project),
            routing: ctx.routingConfig,
            policy:
              selectedCrag && !localCragSupported ? { ...placementPolicy, include_local: false } : placementPolicy,
            nodes: clusterNodesOf(ctx),
            localHost: (ctx.readLocalHost || readLocalHost)(),
            preflight: async (id) => {
              const checked = await preflightNode(id, { kernel: wantKernel, runtime })
              const supported =
                !isNativeNodeVm({ node_id: id }) && checked.checks.some((check) => check.id === 'arch' && check.ok)
              if (checked.ok && supported) cragCapableNodes.add(id)
              if (selectedCrag && checked.ok && !supported) {
                return {
                  ...checked,
                  ok: false,
                  checks: [...checked.checks, { id: 'crag', ok: false, level: 'error', message: '此机器不支持 CRAG' }],
                }
              }
              return checked
            },
          })
          if (picked.error) {
            return json(res, picked.error.status, {
              ok: false,
              error: { code: picked.error.code, message: picked.error.message, placement: picked.error.report },
            })
          }
          placement = picked.report
          const release = picked.release
          let held = typeof release === 'function'
          releasePlacement = () => {
            if (!held) return
            held = false
            release()
          }
          nodeId = picked.node_id || null
        }
        if (nodeId && !placement) {
          if (ident.role !== 'admin') {
            return json(res, 403, {
              ok: false,
              error: { code: 'placement_forbidden', message: '只有管理员可以把虚拟机放到集群节点' },
            })
          }
          const native = isNativeNodeVm({ node_id: nodeId })
          if (selectedCrag && native) return unsupportedCrag()
          if (codexCreate && !slotHost({ ...kindProbe, node_id: nodeId }).supports('codex')) {
            return json(res, 400, {
              ok: false,
              error: { code: 'remote_unsupported', message: '集群节点上的虚拟机暂不支持此操作' },
            })
          }
          let preflight
          try {
            preflight = await preflightNode(nodeId, { kernel: wantKernel, runtime })
          } catch (e) {
            return json(res, e?.status || 500, {
              ok: false,
              error: { code: e?.code || 'placement_failed', message: String(e?.message || e) },
            })
          }
          const arch = preflight.checks.find((check) => check.id === 'arch')
          if (selectedCrag && arch && !arch.ok) return unsupportedCrag()
          if (!native && arch?.ok) cragCapableNodes.add(nodeId)
          if (!preflight.ok) {
            return json(res, 409, {
              ok: false,
              error: {
                code: 'placement_preflight_failed',
                message: '目标节点预检未通过',
                checks: preflight.checks,
              },
            })
          }
        }
        const cragSupported = nodeId ? cragCapableNodes.has(nodeId) : localCragSupported
        if (selectedCrag && !cragSupported) return unsupportedCrag()
        const localArm = !nodeId && runtime === 'docker' && cragTargetArch(cfg.paths.project) === 'arm64'
        if (localArm && selectedCrag && wantKernel === 'archlinux') {
          if (explicitKernel) {
            return json(res, 409, {
              ok: false,
              error: {
                code: 'crag_v2_unsupported_placement',
                message: 'Arch Linux 缺少 ARM64 镜像，请选择 Debian 或 Ubuntu',
              },
            })
          }
          wantKernel = 'debian-12'
        }
        const preinstallBoth = !codexCreate && cragSupported && (!localArm || selectedCrag)
        // An explicit exit (e.g. local egress for a node: that VPS's own route) replaces auto-allocation.
        let pickedProxyId = typeof body.proxy_id === 'string' ? body.proxy_id.trim() : ''
        if (pickedProxyId && isLocalEgressId(pickedProxyId)) {
          // Local egress is per VPS: a generic pick resolves to the target machine's own row.
          const resolved = proxyPool.resolveLocalTarget(pickedProxyId, nodeId || null)
          if (!resolved.ok) {
            return json(res, 409, {
              ok: false,
              error: { code: resolved.error, message: LOCAL_PROXY_MISMATCH_MESSAGE },
            })
          }
          pickedProxyId = resolved.id
        }
        if (pickedProxyId) {
          const row = proxyPool.snapshot().proxies.find((proxy) => proxy.id === pickedProxyId)
          const owner = ident.role === 'user' ? normalizeOwnerId(req.panelUserId) : normalizeOwnerId(body.owner_user_id)
          if (!row || !canBindProxyToVm(row, { owner_user_id: owner }, { role: ident.role })) {
            return json(res, 404, {
              ok: false,
              error: { code: 'proxy_not_found', message: '所选出口不存在或不能绑到此槽位' },
            })
          }
          const used = Array.isArray(row.bound_vm_ids) ? row.bound_vm_ids.length : 0
          if (!row.enabled || row.status === 'dead' || row.blocked_reason || used >= (row.bind_limit || 5)) {
            return json(res, 409, {
              ok: false,
              error: { code: 'proxy_unavailable', message: '所选出口已失效或已绑满' },
            })
          }
        }
        if (runtime === RUNTIME_KVM && !nodeId) {
          const probe = typeof ctx.probeLocalKvm === 'function' ? ctx.probeLocalKvm : probeLocalKvm
          const kvm = await probe({ routing: ctx.routingConfig })
          if (!kvm?.ok) {
            return json(res, 409, {
              ok: false,
              error: { code: 'kvm_unavailable', message: kvm?.error || '本机 KVM 不可用' },
            })
          }
        }
        const requestedTimezone = validTimezone(body.timezone)
        const requestedLocale = body.locale == null || body.locale === '' ? STANDARD_LOCALE : String(body.locale)
        if (!SLOT_LOCALES.includes(requestedLocale)) {
          return json(res, 400, {
            ok: false,
            error: { code: 'invalid_locale', message: `语言必须是 ${SLOT_LOCALES.join('、')}` },
          })
        }
        const hasExplicitName = body.name != null && String(body.name).trim() !== ''
        let displayLabel = padVm(idx)
        if (hasExplicitName) {
          const parsedName = parseVmDisplayName(body.name)
          if (!parsedName.ok) {
            return json(res, 400, {
              ok: false,
              error: {
                type: 'invalid_request_error',
                code: 'invalid_name',
                message: parsedName.error,
                param: 'name',
              },
            })
          }
          displayLabel = parsedName.value
        }
        let generated = null
        let codexIdentity = null
        const codexComputerPath = hostCodexCreate ? codexComputerDir(cfg.paths.project, id) : null
        if (!hostCodexCreate) {
          try {
            generated = assignComputerFingerprint(
              cfg.paths.project,
              {
                id,
                kernel: wantKernel,
                timezone: requestedTimezone,
                locale: requestedLocale,
                runtime: { type: runtime },
              },
              { taken: takenFingerprintKeys(existing) },
            )
          } catch (e) {
            return json(res, 400, {
              ok: false,
              error: {
                code: e.code || 'computer_create_failed',
                message: String(e.message || e),
              },
            })
          }
        }
        const vm = {
          id,
          name: displayLabel,
          status: startNow ? 'running' : body.status || 'stopped',
          kernel: wantKernel,
          timezone: requestedTimezone || null,
          // Only an explicit zone is a pin. An empty zone stays unset so the
          // next SOCKS5 bind can write the exit node's detected timezone.
          timezone_source: requestedTimezone ? 'manual' : 'auto',
          locale: generated?.locale || requestedLocale || STANDARD_LOCALE,
          region: body.region || body.zone || null,
          note:
            body.note ||
            (hostCodexCreate
              ? 'OpenAI Codex · Host Rust Kernel'
              : `${(OS_CATALOG[wantKernel] || {}).pretty || wantKernel} · Go slot worker`),
          proxy: null,
          policy: {
            maxConcurrency: 0,
            concurrencyOverride: false,
            maxRpm: 0,
            rpmOverride: false,
            maxSessions: 0,
            sessionsOverride: false,
            weight: Math.max(1, Math.min(100, Number(body.weight ?? 10))),
            inflight: 0,
          },
          claude: {},
          ...(!codexCreate && runtime !== RUNTIME_KVM ? { machine_profile_opt_in: true } : {}),
          ...(generated ? { fingerprint: applyGeneratedFingerprint({}, generated) } : {}),
          stats: {},
          created_at: new Date().toISOString(),
          updated_at: new Date().toISOString(),
          schedulable: false,
          schedule_disabled_reason: 'no_credential',
          unschedulable: { reason: 'no_credential', detail: null, at: new Date().toISOString() },
          proxy_cli_enabled: body.proxy_cli_enabled === true,
          // Desktop companion: admin-only (the toggle routes are admin-only too) and docker-only.
          ...(!codexCreate && runtime !== RUNTIME_KVM && ident.role === 'admin' && body.desktop === true
            ? { desktop: { enabled: true } }
            : {}),
          proxy_required: false,
          seed_policy: standardSeedPolicy({}, { defaultEnabled: telemetryDefaultEnabled(ctx.routingConfig) }),
          runtime: { type: runtime },
          ...(machine ? { machine } : {}),
        }
        if (ident.role === 'user') {
          vm.owner_user_id = normalizeOwnerId(req.panelUserId)
          vm.origin = VM_ORIGIN.userCreated
        } else {
          const explicitOwner = normalizeOwnerId(body.owner_user_id)
          vm.owner_user_id = explicitOwner
          vm.origin = explicitOwner ? VM_ORIGIN.userCreated : VM_ORIGIN.platform
        }
        if (nodeId) vm.node_id = nodeId
        // Remember which integration token created the slot, so that token (and only it) may
        // later clear the slot's credential through the integration API.
        if (req[INTEGRATION_DELEGATED] === true && req[INTEGRATION_TOKEN_ID]) {
          vm.integration_token_id = req[INTEGRATION_TOKEN_ID]
        }
        stampVmKind(vm, body)
        if (!codexCreate) vm.dataplane = effectiveDataplane
        if (selectedCrag) {
          applyRunPlacement(vm, newCragSlotRunPaths(cfg.paths.project, vm))
          vm.crag_kernel_version = 'v2'
          // Do not publish a running record before the selected CRAG has passed licensing.
          vm.status = 'stopped'
        }
        const openaiPolicy = normalizeOpenAIQuotaPolicy(ctx.routingConfig?.codex?.quota)
        const explicitConcurrency =
          Object.prototype.hasOwnProperty.call(body, 'max_concurrency') ||
          Object.prototype.hasOwnProperty.call(body, 'maxConcurrency')
        const explicitRpm =
          Object.prototype.hasOwnProperty.call(body, 'max_rpm') ||
          Object.prototype.hasOwnProperty.call(body, 'maxRpm') ||
          Object.prototype.hasOwnProperty.call(body, 'rpm_limit')
        const explicitSessions = Object.prototype.hasOwnProperty.call(body, 'max_sessions')
        const readField = (snake, camel) =>
          Object.prototype.hasOwnProperty.call(body, snake) ? body[snake] : body[camel]
        const hasField = (snake, camel) =>
          Object.prototype.hasOwnProperty.call(body, snake) || Object.prototype.hasOwnProperty.call(body, camel)
        const rawConcurrency = readField('max_concurrency', 'maxConcurrency')
        const rawRpm = Object.prototype.hasOwnProperty.call(body, 'max_rpm')
          ? body.max_rpm
          : Object.prototype.hasOwnProperty.call(body, 'maxRpm')
            ? body.maxRpm
            : body.rpm_limit
        const rawSessions = body.max_sessions
        const validInteger = (value, min, max) =>
          typeof value === 'number' && Number.isFinite(value) && Number.isInteger(value) && value >= min && value <= max
        const invalidCreate = (value, min, max) => value !== null && !validInteger(value, min, max)
        if (isCodexVm(vm)) {
          if (
            (explicitConcurrency && invalidCreate(rawConcurrency, 1, 256)) ||
            (explicitRpm && invalidCreate(rawRpm, 0, 1e6)) ||
            (explicitSessions && invalidCreate(rawSessions, 0, 256))
          ) {
            return json(res, 400, {
              ok: false,
              error: {
                code: 'invalid_create_schedule',
                message: 'OpenAI scheduling values must be finite integers in range',
              },
            })
          }
          vm.policy.maxConcurrency =
            explicitConcurrency && rawConcurrency !== null ? rawConcurrency : openaiPolicy.max_concurrency
          vm.policy.concurrencyOverride = explicitConcurrency && rawConcurrency !== null
          vm.policy.maxRpm = explicitRpm && rawRpm !== null ? rawRpm : openaiPolicy.max_rpm
          vm.policy.rpmOverride = explicitRpm && rawRpm !== null
          vm.policy.maxSessions = explicitSessions && rawSessions !== null ? rawSessions : openaiPolicy.max_sessions
          vm.policy.sessionsOverride = explicitSessions && rawSessions !== null
        } else {
          if (
            (explicitConcurrency && invalidCreate(rawConcurrency, 0, 256)) ||
            (explicitRpm && invalidCreate(rawRpm, 0, 1e6)) ||
            explicitSessions
          ) {
            return json(res, 400, {
              ok: false,
              error: {
                code: 'invalid_create_schedule',
                message: 'Claude scheduling values are invalid or unsupported',
              },
            })
          }
          vm.policy.maxConcurrency = explicitConcurrency
            ? rawConcurrency
            : Number(ctx.routingConfig?.concurrency?.default_max_per_account ?? 2)
          vm.policy.concurrencyOverride = explicitConcurrency
          vm.policy.maxRpm = explicitRpm ? rawRpm : Number(ctx.routingConfig?.concurrency?.default_max_rpm ?? 0)
          vm.policy.rpmOverride = explicitRpm
        }
        if (preinstallBoth) {
          const project = cfg.paths.project
          const missing = '请在「内核」页拉取可信内核包后重试。'
          try {
            preflightFreshClaudeKernels(project, vm)
            if (nodeId) cragSlotPayload(project, { required: true })
          } catch (error) {
            return json(res, 409, {
              ok: false,
              error: { code: error.code || 'kernel_package_missing', message: missing },
            })
          }
        }
        let ensuredSlot = null
        try {
          const createProvider = isCodexVm(vm) ? 'openai' : 'anthropic'
          ensuredSlot = slotRegistry?.ensureSlot?.({
            rawId: id,
            provider: createProvider,
            email: vm.email || vm.claude?.email || vm.codex?.email || null,
            displayName: hasExplicitName ? displayLabel : null,
            createdAt: vm.created_at || undefined,
          })
          if (ensuredSlot?.slot_code) {
            vm.slot_code = ensuredSlot.slot_code
            vm.slot_seq = ensuredSlot.slot_seq
            if (!hasExplicitName) {
              vm.name = ensuredSlot.slot_code
              slotRegistry?.syncSlotMetadata?.({
                rawId: id,
                provider: createProvider,
                displayName: vm.name,
              })
            }
          }
        } catch {}
        let allocated = null
        let proxyError = null
        const wantProxy = body.auto_allocate_proxy === true || startNow || !!pickedProxyId
        // px-local 没有 SOCKS URL，但它是合法出口；不要把它当成"未绑定"。
        const hasExit = (v) => !!(v?.proxy?.url || isLocalEgressProxy(v?.proxy))
        if (hostCodexCreate) {
          let preboundProxy = null
          if (wantProxy) {
            if (pickedProxyId) {
              const bound = proxyPool.bind(pickedProxyId, id)
              if (bound.ok) {
                allocated = bound.proxy
                preboundProxy = proxyPool.getProxyForVm(id)
              } else {
                proxyError = bound.error || 'proxy_bind_failed'
              }
            } else {
              try {
                allocated = proxyPool.allocateForVm(id, {
                  ownerUserId: vm.owner_user_id || null,
                  role: ident.role,
                  allowPlatformFallback: afoCfg.allow_platform_proxy_fallback,
                })
                if (allocated) preboundProxy = proxyPool.getProxyForVm(id)
              } catch {}
            }
          }
          const { proxyGeo, ip: initialIp } = resolveProxyGeoAndIp(
            proxyPool,
            allocated?.id || pickedProxyId || null,
            preboundProxy,
          )
          const explicitGeo =
            body.geo && typeof body.geo === 'object'
              ? body.geo
              : requestedTimezone
                ? { timezone: requestedTimezone, locale: requestedLocale }
                : null
          try {
            codexIdentity = createUnifiedComputerIdentity({
              projectRoot: cfg.paths.project,
              envId: id,
              outDir: codexComputerPath,
              provider: 'codex',
              platform: 'linux',
              boundIp: initialIp,
              requestIp: initialIp,
              proxyGeo,
              explicitGeo,
              fingerprintRev: 1,
            })
            const installationId = codexIdentity.profile?.device?.installation_id || null
            if (installationId) {
              vm.device_id = installationId
              vm.codex = {
                ...(vm.codex && typeof vm.codex === 'object' ? vm.codex : {}),
                installation_id: installationId,
              }
            }
            if (!vm.timezone && codexIdentity.profile?.device?.timezone) {
              vm.timezone = codexIdentity.profile.device.timezone
            }
            if (codexIdentity.profile?.device?.locale) {
              vm.locale = codexIdentity.profile.device.locale
            }
            atomicWriteJson(vmPath, vm, { mode: 0o600 })
            if (allocated) {
              bindVmProxy(cfg.paths.project, id, proxyPool.getProxyForVm(id))
              adoptVmProxyBinding(vm, getVm(cfg.paths.project, id))
            }
          } catch (e) {
            try {
              if (codexComputerPath) fs.rmSync(codexComputerPath, { recursive: true, force: true })
            } catch {}
            try {
              if (allocated) proxyPool.unbindVm(id)
            } catch {}
            try {
              if (fs.existsSync(vmPath)) fs.unlinkSync(vmPath)
            } catch {}
            releaseVmId()
            releasePlacement()
            return json(res, 400, {
              ok: false,
              error: {
                code: e?.code || 'computer_create_failed',
                message: String(e?.message || e),
              },
            })
          }
          releaseVmId()
          releasePlacement()
        } else {
          atomicWriteJson(vmPath, vm, { mode: 0o600 })
          // The record now holds the id and books this slot's memory itself.
          releaseVmId()
          releasePlacement()
          writeGuestMachineIdFile(cfg.paths.project, id, generated.guest_machine_id)
          if (wantProxy && !hasExit(vm)) {
            if (pickedProxyId) {
              const bound = proxyPool.bind(pickedProxyId, id)
              if (bound.ok) allocated = bound.proxy
              else proxyError = bound.error || 'proxy_bind_failed'
            } else {
              try {
                allocated = proxyPool.allocateForVm(id, {
                  ownerUserId: vm.owner_user_id || null,
                  role: ident.role,
                  allowPlatformFallback: afoCfg.allow_platform_proxy_fallback,
                })
              } catch (e) {}
            }
            if (allocated) {
              bindVmProxy(cfg.paths.project, id, proxyPool.getProxyForVm(id))
              adoptVmProxyBinding(vm, getVm(cfg.paths.project, id))
            }
          }
        }
        // vm is written again below; carry the exit's zone so that write keeps it.
        const zoned = await fillTimezoneFromExit(id)
        if (zoned?.applied) {
          vm.timezone = zoned.timezone
          vm.timezone_source = 'proxy_geo'
          if (vm.fingerprint && typeof vm.fingerprint === 'object') vm.fingerprint.timezone = zoned.timezone
          if (hostCodexCreate && codexIdentity?.profile) {
            try {
              const { proxyGeo, ip } = resolveProxyGeoAndIp(proxyPool, allocated?.id || vm.proxy?.id, vm.proxy)
              const synced = syncUnifiedIdentityNetwork({
                computerDir: codexComputerPath,
                existingProfile: codexIdentity.profile,
                requestIp: ip,
                proxyGeo: proxyGeo || { timezone: zoned.timezone },
              })
              if (synced?.profile) codexIdentity = { ...codexIdentity, profile: synced.profile }
            } catch {}
          }
          if (isKvmRuntime(vm)) {
            delete vm.machine_profile
            delete vm.machine_profile_opt_in
            try {
              const slotDir = path.join(cfg.paths.project, 'vms', id)
              const homeDir = path.join(slotDir, 'cli-home')
              const liveCred = readWorkerCredentialFile(homeDir)
              if (
                liveCred &&
                (Object.hasOwn(liveCred, 'machineProfile') || Object.hasOwn(liveCred, 'machine_profile'))
              ) {
                const { machineProfile: _mp1, machine_profile: _mp2, ...restCred } = liveCred
                writeWorkerCredentialFile(homeDir, restCred, { includeMachineProfile: false })
              }
              if (!slotHost(vm).native && fs.existsSync(path.join(slotDir, 'run', 'kernel.json'))) {
                writeKernelConfig(cfg.paths.project, vm, { routing: ctx.routingConfig, publish: true })
              }
            } catch {}
          } else if (vm.machine_profile && typeof vm.machine_profile === 'object') {
            vm.machine_profile = { ...vm.machine_profile, timezone: zoned.timezone }
            try {
              const slotDir = path.join(cfg.paths.project, 'vms', id)
              const homeDir = path.join(slotDir, 'cli-home')
              const kernelSupportsMp = slotSupportsMachineProfileKernel(cfg.paths.project, vm, { homeDir })
              const liveCred = readWorkerCredentialFile(homeDir)
              if (liveCred && kernelSupportsMp) {
                writeWorkerCredentialFile(homeDir, {
                  ...liveCred,
                  machineProfile: toPublicSlotMachineProfile(vm.machine_profile),
                })
              }
              if (!slotHost(vm).native && fs.existsSync(path.join(slotDir, 'run', 'kernel.json'))) {
                writeKernelConfig(cfg.paths.project, vm, { routing: ctx.routingConfig, publish: true })
              }
            } catch {}
          }
          if (!hostCodexCreate && fs.existsSync(fingerprintDir(cfg.paths.project, id))) {
            try {
              syncSlotIdentityTimezoneAndPreset(cfg.paths.project, vm, {
                timezone: vm.timezone,
                locale: vm.locale,
              })
            } catch {}
          }
        }
        let startError = null
        if (!hostCodexCreate) {
          try {
            seedFreshCliHome(cfg.paths.project, vm, {
              routing: ctx.routingConfig,
              preinstallBoth: preinstallBoth && !nodeId,
            })
            if (preinstallBoth && nodeId) await stageFreshClaudeKernels(vm, cfg.paths.project)
          } catch (error) {
            const code = /^[a-z0-9_]+$/i.test(error.code || '') ? error.code : 'vm_init_failed'
            startError = `虚拟机初始化失败（${code}）`
            patchVmRecord(cfg.paths.project, id, { status: 'error' })
            markUnschedulable(cfg.paths.project, id, 'runtime_start_failed', { message: startError })
          }
        }
        if (!startError && body.activate === true) {
          try {
            activateVmSlot(id)
          } catch (e) {}
        }
        const createBindSubscription =
          (!req.apiKeyKind && ident.role === 'admin' && !!ident.user && sameOriginPost(req, cfg.base_url)) ||
          (afoCfg.auto_bind_crag_subscription && ident.role === 'admin' && (delegated || req.apiKeyKind === 'master'))
        if (!startError && startNow && hasExit(vm)) {
          let boot
          try {
            boot = await (ctx.startSlotReady || startSlotReady)(vm, cfg.paths.project, {
              routing: ctx.routingConfig,
              bindSubscription: createBindSubscription,
            })
          } catch (e) {
            boot = { ok: false, error: String(e?.message || e) }
          }
          if (!boot.ok) {
            const deferredCrag =
              selectedCrag &&
              (/^license_/.test(boot.code || '') ||
                [
                  'slot_limit_reached',
                  'crag_subscription_unavailable',
                  'crag_subscription_authority_unavailable',
                ].includes(boot.code || ''))
            if (deferredCrag) {
              patchVmRecord(cfg.paths.project, id, { status: 'stopped' })
              startError = boot.error || '已创建 CRAG 槽位，当前暂未启动'
            } else {
              // Slot JSON is already on disk. 500 here makes the console treat
              // create as a no-op, so the new row never refetches into the list.
              patchVmRecord(cfg.paths.project, id, { status: 'error' })
              markUnschedulable(cfg.paths.project, id, 'runtime_start_failed', {
                message: String(boot.error || 'runtime start failed').slice(0, 240),
              })
              startError = boot.error || 'runtime start failed'
            }
          } else {
            patchVmRecord(cfg.paths.project, id, { status: 'running' })
          }
        } else if (!startError && startNow) {
          patchVmRecord(cfg.paths.project, id, { status: 'stopped' })
        }
        const saved = getVm(cfg.paths.project, id) || vm
        if (!ensuredSlot) {
          try {
            ensuredSlot = slotRegistry?.ensureSlot?.({
              rawId: id,
              provider: isCodexVm(saved) ? 'openai' : 'anthropic',
              email: saved.email || saved.claude?.email || saved.codex?.email || null,
              displayName: saved.name || null,
              createdAt: saved.created_at || undefined,
            })
          } catch {}
        }
        const savedSupplier =
          ident.role === 'admin'
            ? supplierTagStore.applyFromBody('vm', id, body, {
                fallbackOwnerId: saved.owner_user_id || null,
                afoMode: afoCfg.enabled,
                defaultSource: afoCfg.enabled ? 'afo' : 'manual',
              })
            : null
        const savedSummary = summarizeVm(saved, cfg.paths.project, ctx.routingConfig)
        const savedComputerProfile =
          hostCodexCreate && codexIdentity?.profile ? sanitizeComputerProfileForApi(codexIdentity.profile) : null
        return json(
          res,
          200,
          panel.ok({
            vm: attachSupplierFields(
              {
                ...panel.publicVmBootView(savedSummary),
                slot_code: savedSummary.slot_code ?? ensuredSlot?.slot_code ?? null,
                slot_seq: savedSummary.slot_seq ?? ensuredSlot?.slot_seq ?? null,
                kernel: savedSummary.kernel || null,
                dataplane: savedSummary.dataplane || null,
                owner_user_id: savedSummary.owner_user_id ?? null,
                ...(savedComputerProfile ? { computer_profile: savedComputerProfile } : {}),
              },
              savedSupplier,
            ),
            allocated_proxy: panel.publicAllocatedProxy(proxyPool, allocated, {
              nodeId: saved.node_id || nodeId || null,
              role: ident.role,
              nodes: clusterNodesOf(ctx),
            }),
            ...(placement ? { placement } : {}),
            ...(startError ? { start_error: startError } : {}),
            ...(proxyError ? { proxy_error: proxyError } : {}),
          }),
        )
      }
      // POST /api/panel/vms/:id/start
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/start$/.test(p)) {
        const id = p.split('/')[4]
        const identity = panelIdentity(req)
        const bindSubscription =
          req.apiKeyKind === 'master' ||
          (!req.apiKeyKind && identity.role === 'admin' && !!identity.user && sameOriginPost(req, cfg.base_url))
        const started = await withVmLock(path.join(cfg.paths.project, 'vms', `${id}.json`), async () => {
          const result = await powerOnSlot({
            projectRoot: cfg.paths.project,
            id,
            proxyPool,
            routing: ctx.routingConfig,
            fillTimezone: fillTimezoneFromExit,
            by: 'start',
            runtimeOptions: { bindSubscription },
            afoBackendModeStore,
          })
          if (result.ok) releaseKernelInstallSafetyHold(cfg.paths.project, id, ctx.kernelWatchdog)
          return result
        })
        if (!started.ok) {
          return json(res, started.status, { ok: false, error: { code: started.code, message: started.error } })
        }
        const { vm: startedVm, bound, boot } = started
        const startActor = identity.user || identity.role || 'operator'
        const startVmPath = path.join(cfg.paths.project, 'vms', `${id}.json`)
        if (startedVm?.auto_stop?.state === 'pending') {
          try {
            if (ctx.deadSlotReaper?.cancelVmAutoStop) {
              await ctx.deadSlotReaper.cancelVmAutoStop({
                vmPath: startVmPath,
                slotId: id,
                actor: startActor,
                reason: 'manual_start',
                clear: true,
              })
            } else {
              await withVmLock(startVmPath, () => {
                if (!fs.existsSync(startVmPath)) return
                const cur = JSON.parse(fs.readFileSync(startVmPath, 'utf8'))
                const prevPending = sanitizeAutoStop(cur.auto_stop)
                if (prevPending?.state !== 'pending') return
                delete cur.auto_stop
                cur.updated_at = new Date().toISOString()
                atomicWriteJson(startVmPath, cur, { mode: 0o600 })
                lifecycleTracker?.recordEvent?.({
                  slotId: id,
                  provider: isCodexVm(cur) ? 'openai' : 'anthropic',
                  slotCode: cur.slot_code || null,
                  email: (isCodexVm(cur) ? cur.codex?.email : cur.claude?.email) || cur.email || null,
                  ownerUserId: normalizeOwnerId(cur.owner_user_id),
                  eventType: 'auto_close_cancelled',
                  reason: 'manual_start',
                  detail: prevPending.reason,
                  actor: startActor,
                  meta: {
                    death_reason: prevPending.reason,
                    detected_at: prevPending.detected_at,
                    previous_due_at: prevPending.due_at,
                  },
                  idempotencyKey: `auto_close_cancelled:${id}:${prevPending.detected_at}:manual_start`,
                })
              })
            }
          } catch {}
        }
        const vm = getVm(cfg.paths.project, id) || startedVm
        try {
          lifecycleTracker?.onCredentialStateChange?.({
            slotId: id,
            provider: isCodexVm(vm) ? 'openai' : 'anthropic',
            isHealthy: vm.schedulable !== false && !vm.unschedulable,
            state: 'started',
            reason: 'manual_start',
            actor: startActor,
          })
        } catch {}
        return json(
          res,
          200,
          panel.ok({
            vm: attachSupplierFields(
              panel.publicVmBootView(summarizeVm(vm, cfg.paths.project, ctx.routingConfig)),
              supplierTagStore.get('vm', id),
            ),
            allocated_proxy: panel.publicAllocatedProxy(proxyPool, bound, {
              nodeId: vm.node_id || null,
              role: panelIdentity(req).role,
              nodes: clusterNodesOf(ctx),
            }),
            runtime: panel.publicRuntimeView(vm.runtime) || GATEWAY_CAPABILITIES.runtime,
            kernel: GATEWAY_CAPABILITIES.kernel,
            boot: panel.publicSlotBoot(boot),
          }),
        )
      }
      // GET /api/panel/vms/:id/diagnose — read-only check of every service the slot hop needs
      if (req.method === 'GET' && /^\/api\/panel\/vms\/[^/]+\/diagnose$/.test(p)) {
        const vm = getVm(cfg.paths.project, p.split('/')[4])
        if (!vm) return json(res, 404, { ok: false, error: { code: 'vm_not_found', message: 'vm not found' } })
        const diagnosis = await diagnoseSlotServices(vm, {
          projectRoot: cfg.paths.project,
          routing: ctx.routingConfig,
          watchdog: ctx.kernelWatchdog,
          internal: panelIdentity(req).role === 'admin',
        })
        return json(res, 200, panel.ok(diagnosis))
      }
      // POST /api/panel/vms/:id/recover — power cycle (stop → start) plus a fresh diagnosis
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/recover$/.test(p)) {
        const id = p.split('/')[4]
        const recovered = await withVmLock(path.join(cfg.paths.project, 'vms', `${id}.json`), async () => {
          const result = await recoverSlot({
            projectRoot: cfg.paths.project,
            id,
            proxyPool,
            routing: ctx.routingConfig,
            fillTimezone: fillTimezoneFromExit,
            watchdog: ctx.kernelWatchdog,
            poolScheduler: ctx.poolScheduler,
            internal: panelIdentity(req).role === 'admin',
            afoBackendModeStore,
            ops: ctx.kernelRecoveryOps,
          })
          // Recovery returns outer ok even when a boot/readiness/diagnosis step failed.
          if (result.ok && result.report?.ok === true) {
            const recoveredVm = getVm(cfg.paths.project, id)
            const codex = isCodexVm(recoveredVm)
            const rt = ctx.schedulerRuntime || ctx.poolScheduler?.schedulerRuntime
            if (typeof rt?.unrestNode === 'function') {
              await rt.unrestNode(formatNodeKey(codex ? 'codex_vm' : 'claude_vm', id)).catch(() => {})
              try {
                ctx.poolScheduler?.notifyCapacity?.(recoveredVm?.claude?.account_uuid || id)
              } catch {}
            } else {
              panel.resetVmCircuit({
                cfg,
                poolScheduler: ctx.poolScheduler,
                schedulerRuntime: ctx.schedulerRuntime,
                id,
              })
            }
            releaseKernelInstallSafetyHold(cfg.paths.project, id, ctx.kernelWatchdog)
          }
          return result
        })
        if (!recovered.ok) {
          return json(res, recovered.status, { ok: false, error: { code: recovered.code, message: recovered.error } })
        }
        return json(res, 200, panel.ok(recovered.report))
      }
      // POST /api/panel/vms/:id/stop
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/stop$/.test(p)) {
        const id = p.split('/')[4]
        const vmPath = path.join(cfg.paths.project, 'vms', `${id}.json`)
        return await withVmLock(vmPath, async () => {
          if (!fs.existsSync(vmPath)) return json(res, 404, { ok: false, error: { message: 'vm not found' } })
          const initialVm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
          const halt = await (ctx.kernelPolicyOps?.stopSlot || stopSlot)(initialVm)
          if (!halt.ok) return json(res, 500, { ok: false, error: { message: halt.error || 'runtime stop failed' } })
          // Re-read latest vm.json after await so hot-path cooldown/credential writes during stop are never clobbered.
          const vm = fs.existsSync(vmPath) ? JSON.parse(fs.readFileSync(vmPath, 'utf8')) : initialVm
          vm.status = 'stopped'
          if ((vm.runtime && typeof vm.runtime === 'object') || (halt.runtime && typeof halt.runtime === 'object')) {
            vm.runtime = {
              ...(vm.runtime && typeof vm.runtime === 'object' ? vm.runtime : {}),
              ...(halt.runtime && typeof halt.runtime === 'object' ? halt.runtime : {}),
              stopped: true,
              pid: null,
              ip: null,
            }
          }
          const prevPending = sanitizeAutoStop(vm.auto_stop)
          if (prevPending?.state === 'pending') {
            delete vm.auto_stop
          }
          migrateScheduleRecord(vm)
          applyScheduleOff(vm, true, { reason: 'stopped' })
          atomicWriteJson(vmPath, vm, { mode: 0o600 })
          const stopActor = panelIdentity(req).user || panelIdentity(req).role || 'operator'
          const stopProvider = isCodexVm(vm) ? 'openai' : 'anthropic'
          if (prevPending?.state === 'pending') {
            try {
              lifecycleTracker?.recordEvent?.({
                slotId: id,
                provider: stopProvider,
                slotCode: vm.slot_code || null,
                email: (isCodexVm(vm) ? vm.codex?.email : vm.claude?.email) || vm.email || null,
                ownerUserId: normalizeOwnerId(vm.owner_user_id),
                eventType: 'auto_close_cancelled',
                reason: 'manual_stop',
                detail: prevPending.reason,
                actor: stopActor,
                meta: {
                  death_reason: prevPending.reason,
                  detected_at: prevPending.detected_at,
                  previous_due_at: prevPending.due_at,
                },
                idempotencyKey: `auto_close_cancelled:${id}:${prevPending.detected_at}:manual_stop`,
              })
            } catch {}
          }
          try {
            lifecycleTracker?.onCredentialStateChange?.({
              slotId: id,
              provider: stopProvider,
              isHealthy: false,
              state: 'stopped',
              reason: 'manual_stop',
              actor: stopActor,
            })
          } catch {}
          return json(
            res,
            200,
            panel.ok({
              vm: attachSupplierFields(
                summarizeVm(vm, cfg.paths.project, ctx.routingConfig),
                supplierTagStore.get('vm', id),
              ),
              runtime: panel.publicRuntimeView(vm.runtime) || GATEWAY_CAPABILITIES.runtime,
              kernel: GATEWAY_CAPABILITIES.kernel,
              halt: panel.publicSlotBoot(halt),
            }),
          )
        })
      }

      // POST /api/panel/vms/:id/auto-stop/cancel
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/auto-stop\/cancel$/.test(p)) {
        const id = p.split('/')[4]
        const vmPath = path.join(cfg.paths.project, 'vms', `${id}.json`)
        if (!fs.existsSync(vmPath)) {
          return json(res, 404, { ok: false, error: { code: 'vm_not_found', message: 'vm not found' } })
        }
        const ident = panelIdentity(req)
        const actor = ident.user || ident.role || 'operator'
        let result
        if (ctx.deadSlotReaper?.cancelVmAutoStop) {
          result = await ctx.deadSlotReaper.cancelVmAutoStop({
            vmPath,
            slotId: id,
            actor,
            reason: 'operator_cancel',
          })
        } else {
          result = await withVmLock(vmPath, () => {
            if (!fs.existsSync(vmPath)) return null
            const current = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
            const cancelledRecord = buildAutoStopCancelled(current.auto_stop, {
              actor,
              reason: 'operator_cancel',
            })
            if (!cancelledRecord) {
              return { ok: true, cancelled: false, auto_stop: sanitizeAutoStop(current.auto_stop) }
            }
            current.auto_stop = cancelledRecord
            current.updated_at = cancelledRecord.cancelled_at
            atomicWriteJson(vmPath, current, { mode: 0o600 })
            try {
              lifecycleTracker?.recordEvent?.({
                slotId: id,
                provider: isCodexVm(current) ? 'openai' : 'anthropic',
                slotCode: current.slot_code || null,
                email: (isCodexVm(current) ? current.codex?.email : current.claude?.email) || current.email || null,
                ownerUserId: normalizeOwnerId(current.owner_user_id),
                eventType: 'auto_close_cancelled',
                reason: cancelledRecord.cancel_reason,
                detail: cancelledRecord.reason,
                actor: cancelledRecord.cancelled_by,
                meta: {
                  death_reason: cancelledRecord.reason,
                  detected_at: cancelledRecord.detected_at,
                  previous_due_at: cancelledRecord.due_at,
                },
                idempotencyKey: `auto_close_cancelled:${id}:${cancelledRecord.detected_at}:${cancelledRecord.cancelled_at}`,
                createdAt: cancelledRecord.cancelled_at,
              })
            } catch {}
            return { ok: true, cancelled: true, auto_stop: cancelledRecord }
          })
          if (!result) {
            return json(res, 404, { ok: false, error: { code: 'vm_not_found', message: 'vm not found' } })
          }
        }
        return json(
          res,
          200,
          panel.ok({
            cancelled: Boolean(result?.cancelled),
            auto_stop: summarizeAutoStop(result?.auto_stop),
          }),
        )
      }

      // POST /api/panel/vms/import
      // workflow: create VM → allocate proxy → start guest/CLI → exchange in guest → import
      if (req.method === 'POST' && p === '/api/panel/vms/import') {
        const body = await readBody(req, 1024 * 1024)
        const sessionKey = body.sessionKey || body.session_key || body.sid || ''
        const accessToken = body.access_token || body.token || ''
        const apiKeyRaw = body.api_key || body.apiKey || ''
        const requestedType = body.type || body.credential_mode || body.scope || ''
        const vmId = body.vm_id || body.id || null
        const exportDoc =
          [body.sub2api, body.account, body].find((candidate) => isSub2apiAccountExport(candidate)) || null
        try {
          if (!vmId) {
            return json(res, 400, { ok: false, error: { message: 'vm_id required (先创建虚拟机)' } })
          }
          const vmPath = path.join(cfg.paths.project, 'vms', `${vmId}.json`)
          if (!fs.existsSync(vmPath) || userMissesVmId(req, cfg.paths.project, vmId)) {
            return json(res, 404, { ok: false, error: { message: 'vm not found, 请先创建种子虚拟机' } })
          }
          const existing = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
          existing.id = existing.id || vmId
          if (isCodexVm(existing)) {
            const parsed = parseCodexImportPayload(body)
            if (!parsed.ok) {
              return json(res, 400, {
                ok: false,
                error: { code: parsed.error || 'invalid_codex_credential', message: parsed.message },
              })
            }
            const account = { ...parsed.account }
            if (!account.access_token && account.refresh_token) {
              const slotProxy = requireSlotProxy(existing, body)
              if (!slotProxy.ok) {
                return json(res, slotProxy.status, {
                  ok: false,
                  error: { code: 'proxy_required', message: slotProxy.message },
                })
              }
              const tok = await refreshCodexAccessToken({
                refreshToken: account.refresh_token,
                proxyUrl: slotProxy.proxyUrl,
                userAgent: codexUserAgentOverride(ctx.routingConfig) || undefined,
              })
              if (!tok.ok) {
                return json(res, 502, {
                  ok: false,
                  error: {
                    code: tok.error || 'refresh_failed',
                    message: 'Refresh Token 换票失败，请检查 RT 或改用 OAuth / 账号文件。',
                  },
                })
              }
              account.access_token = tok.access_token
              account.refresh_token = tok.refresh_token || account.refresh_token
              account.id_token = tok.id_token || account.id_token
              account.expires_at = tok.expires_at || account.expires_at
            }
            const committed = await commitImportedCodexVm({
              cfg,
              vmPath,
              existing,
              account,
              catalogClientVersion: ctx.routingConfig.codex?.catalog_client_version,
              routingConfig: ctx.routingConfig,
              poolScheduler: ctx.poolScheduler,
              schedulerRuntime: ctx.schedulerRuntime,
              slotRegistry,
              lifecycleTracker,
              codexKernelOps: ctx.codexKernelOps,
              actor: panelIdentity(req).user || panelIdentity(req).role || 'operator',
              loadSource: body.mode || body.import_mode || 'codex_import',
            })
            return json(res, 200, panel.ok(committed))
          }

          const wantsApiKey =
            looksLikeConsoleApiKey(apiKeyRaw || sessionKey || accessToken) ||
            String(requestedType).toLowerCase() === 'apikey' ||
            String(requestedType).toLowerCase() === 'console'
          const hasSub2apiExport = Boolean(exportDoc)
          if (!wantsApiKey && !sessionKey && !hasSub2apiExport && !accessToken) {
            return json(res, 400, { ok: false, error: { message: 'sessionKey or access_token required' } })
          }
          const slotProxy = requireSlotProxy(existing, body)
          if (!slotProxy.ok) {
            return json(res, slotProxy.status, {
              ok: false,
              error: { code: slotProxy.resolved?.reason || 'proxy_required', message: slotProxy.message },
            })
          }
          const proxyUrl = slotProxy.proxyUrl
          let oauth = null
          let oauthFromVm = false
          if (wantsApiKey && (apiKeyRaw || sessionKey || accessToken || !exportDoc)) {
            const apiKey = String(apiKeyRaw || sessionKey || accessToken).trim()
            if (!looksLikeConsoleApiKey(apiKey)) {
              return json(res, 400, { ok: false, error: { message: '需要 sk-ant-api03-… Console API Key' } })
            }
            oauth = {
              type: 'apikey',
              mode: 'apikey',
              api_key: apiKey,
              access_token: apiKey,
              base_url: body.base_url || body.baseUrl || 'https://api.anthropic.com',
              source: 'console-api-key',
              auth_scheme: body.auth_scheme || body.authScheme,
            }
          } else if (sessionKey) {
            const inference =
              String(requestedType).toLowerCase() === 'inference' ||
              String(requestedType).toLowerCase() === 'setup-token' ||
              String(requestedType).toLowerCase() === 'setup_token' ||
              String(body.scope || '').toLowerCase() === 'inference'
            oauth = await sessionKeyToOAuth(String(sessionKey).trim(), {
              scope: inference ? 'inference' : 'full',
              exec: slotExec(cfg.paths.project, existing),
              projectRoot: cfg.paths.project,
              routing: ctx.routingConfig,
              proxyPool,
            })
            oauthFromVm = true
            if (inference) {
              oauth.type = 'setup-token'
              oauth.mode = 'setup-token'
              oauth.oauth_registration = 'console'
            }
          } else if (hasSub2apiExport) {
            oauth = sub2apiAccountToOauth(exportDoc, existing)
          } else if (accessToken) {
            const inference =
              String(requestedType).toLowerCase() === 'inference' ||
              String(requestedType).toLowerCase() === 'setup-token' ||
              String(requestedType).toLowerCase() === 'setup_token' ||
              String(body.scope || '').toLowerCase() === 'inference'
            oauth = {
              access_token: String(accessToken).trim(),
              refresh_token: body.refresh_token || null,
              expires_at: body.expires_at || null,
              email: body.email || null,
              account_uuid: body.account_uuid || null,
              org_uuid: body.org_uuid || null,
              scope: body.scope || (inference ? 'user:inference' : null),
              source: body.source || (inference ? 'claude-setup-token' : 'access-token'),
            }
            if (looksLikeOfficialSetupToken(accessToken) || (inference && !String(body.refresh_token || '').trim())) {
              oauth.type = 'official-setup-token'
              oauth.mode = 'official-setup-token'
              oauth.refresh_token = ''
              oauth.scope = 'user:inference'
              oauth.source = body.source || 'claude-setup-token'
              if (!oauth.expires_at) oauth.expires_at = Date.now() + 365 * 24 * 60 * 60 * 1000
            } else if (inference) {
              oauth.type = 'setup-token'
              oauth.mode = 'setup-token'
            }
          } else {
            return json(res, 400, { ok: false, error: { message: 'sessionKey or access_token required' } })
          }
          if (body.auth_scheme || body.authScheme) oauth.auth_scheme = body.auth_scheme || body.authScheme
          if (
            oauth.access_token &&
            !wantsApiKey &&
            (!oauthFromVm || (!oauth.email && proxyUrl && process.env.KIN_CRS_MOCK !== '1'))
          ) {
            oauth = await enrichOauthIdentity(oauth, { proxyUrl })
          }
          const committed = await commitImportedOauth({
            vmId,
            vmPath,
            existing,
            oauth,
            source: oauth.source || 'sessionKey-cookie-auth',
            name: body.name,
            actor: panelIdentity(req).user || panelIdentity(req).role || 'operator',
            loadSource: oauth.source || 'sessionKey-cookie-auth',
          })
          if (!committed.ok) {
            return json(res, committed.status || 502, { ok: false, error: committed.error })
          }
          return json(
            res,
            200,
            panel.ok({
              vm: attachSupplierFields(
                summarizeVm(existing, cfg.paths.project, ctx.routingConfig),
                supplierTagStore.get('vm', vmId),
              ),
              proxy_used: !!proxyUrl,
              oauth_email: existing.claude.email,
              has_refresh: existing.claude.has_refresh,
              official_cc_bootstrap: committed.official_cc_bootstrap || null,
              ...(committed.telemetry_error ? { telemetry_error: committed.telemetry_error } : {}),
            }),
          )
        } catch (e) {
          const fail = panelImportErrorPayload(e)
          return json(res, fail.status, { ok: false, error: fail.error })
        }
      }

      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/oauth\/generate-auth-url$/.test(p)) {
        const id = p.split('/')[4]
        const vmPath = path.join(cfg.paths.project, 'vms', `${id}.json`)
        if (!fs.existsSync(vmPath)) {
          return json(res, 404, { ok: false, error: { message: 'vm not found, 请先创建种子虚拟机' } })
        }
        const existing = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
        existing.id = existing.id || id
        const body = await readBody(req, 8 * 1024)
        const slotProxy = requireSlotProxy(existing, body)
        if (!slotProxy.ok) {
          return json(res, slotProxy.status, {
            ok: false,
            error: { code: 'proxy_required', message: slotProxy.message },
          })
        }
        try {
          if (isCodexVm(existing)) {
            const computerProfile = readComputerProfile(codexComputerDir(cfg.paths.project, id))
            const generated = generateCodexAuthUrl({
              vmId: id,
              proxyUrl: slotProxy.proxyUrl,
              installationId:
                computerProfile?.device?.installation_id || existing.codex?.installation_id || existing.device_id,
            })
            const px = existing.proxy || {}
            return json(
              res,
              200,
              panel.ok({
                ...generated,
                proxy_hint: slotProxyHint(px, proxyPool?.labelOf(px.id)),
              }),
            )
          }
          const flavor = body.flavor || body.type || 'cai'
          if (normalizeOauthFlavor(flavor) === AUTH_LOGIN_FLAVOR) {
            return json(res, 409, {
              ok: false,
              error: { code: 'native_login_required', message: '请使用 Claude Code 授权终端生成链接' },
            })
          }
          const generated = generateAuthUrl({ vmId: id, proxyUrl: slotProxy.proxyUrl, flavor })
          const px = existing.proxy || {}
          return json(
            res,
            200,
            panel.ok({
              ...generated,
              proxy_hint: slotProxyHint(px, proxyPool?.labelOf(px.id)),
            }),
          )
        } catch (e) {
          return json(res, 400, {
            ok: false,
            error: { code: e.code || 'generate_auth_url_failed', message: String(e.message || e).slice(0, 240) },
          })
        }
      }

      if (req.method === 'GET' && /^\/api\/panel\/vms\/[^/]+\/oauth\/setup-token-session$/.test(p)) {
        const id = p.split('/')[4]
        const session = readSetupTokenSession(cfg.paths.project, id)
        if (!session?.auth_url || session.expired || !session.alive) {
          return json(res, 200, panel.ok({ active: false, vm_id: id }))
        }
        return json(
          res,
          200,
          panel.ok({
            active: true,
            session_id: session.session_id,
            auth_url: session.auth_url,
            expires_at: session.expires_at,
            vm_id: id,
            flavor: SETUP_TOKEN_FLAVOR,
            source: session.source,
            status: session.status,
            error: session.error || null,
            retryable: true,
          }),
        )
      }

      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/oauth\/exchange-code$/.test(p)) {
        const id = p.split('/')[4]
        const vmPath = path.join(cfg.paths.project, 'vms', `${id}.json`)
        if (!fs.existsSync(vmPath)) {
          return json(res, 404, { ok: false, error: { message: 'vm not found, 请先创建种子虚拟机' } })
        }
        const existing = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
        existing.id = existing.id || id
        const body = await readBody(req, 16 * 1024)
        const slotProxy = requireSlotProxy(existing, body)
        if (!slotProxy.ok) {
          return json(res, slotProxy.status, {
            ok: false,
            error: { code: 'proxy_required', message: slotProxy.message },
          })
        }
        try {
          if (isCodexVm(existing)) {
            const oauth = await exchangeCodexAuthCode({
              sessionId: body.session_id || body.sessionId,
              code: body.code || body.auth_code || body.callback || body.callback_url,
              vm: existing,
              proxyPool,
              vmId: id,
              userAgent: codexUserAgentOverride(ctx.routingConfig) || undefined,
            })
            const committed = await commitImportedCodexVm({
              cfg,
              vmPath,
              existing,
              catalogClientVersion: ctx.routingConfig.codex?.catalog_client_version,
              routingConfig: ctx.routingConfig,
              poolScheduler: ctx.poolScheduler,
              schedulerRuntime: ctx.schedulerRuntime,
              slotRegistry,
              lifecycleTracker,
              codexKernelOps: ctx.codexKernelOps,
              account: {
                access_token: oauth.access_token,
                refresh_token: oauth.refresh_token,
                id_token: oauth.id_token,
                expires_at: oauth.expires_at,
              },
            })
            return json(res, 200, panel.ok({ ...committed, source: oauth.source, flavor: 'codex' }))
          }
          const code = body.code || body.auth_code || body.callback || body.callback_url || ''
          const flavor = body.flavor || body.type || ''
          const sessionKey = String(body.session_id || body.sessionId || '')
          let oauth
          let oauthFromVm = false
          if (normalizeOauthFlavor(flavor) === AUTH_LOGIN_FLAVOR || /^native-[a-f0-9]{32}$/.test(sessionKey)) {
            return json(res, 409, {
              ok: false,
              error: { code: 'native_login_required', message: '请在 Claude Code 授权终端提交回调' },
            })
          }
          if (looksLikeOfficialSetupToken(code)) {
            oauth = await completeClaudeSetupToken({
              projectRoot: cfg.paths.project,
              vmId: id,
              sessionId: sessionKey,
              code,
            })
          } else {
            oauthFromVm = true
            oauth = await exchangeAuthCode({
              sessionId: sessionKey,
              code,
              vmId: id,
              exec: slotExec(cfg.paths.project, existing),
              projectRoot: cfg.paths.project,
              routing: ctx.routingConfig,
              proxyPool,
            })
          }
          // Official CLI `claude setup-token` grants inference-only without refresh;
          // browser setup-token link exchange runs the same full-scope OAuth + post-token
          // sequence as sessionKey setup-token import and registers under Console mode.
          const wantsSetupToken =
            normalizeOauthFlavor(flavor) === 'setup_token' ||
            oauth.flavor === 'setup_token' ||
            oauth.flavor === 'setup-token'
          if (
            looksLikeOfficialSetupToken(code) ||
            oauth.flavor === SETUP_TOKEN_FLAVOR ||
            isOfficialSetupTokenGrant(oauth)
          ) {
            oauth.type = 'official-setup-token'
            oauth.mode = 'official-setup-token'
          } else if (wantsSetupToken) {
            oauth.type = 'setup-token'
            oauth.mode = 'setup-token'
            oauth.oauth_registration = 'console'
          }
          if (body.auth_scheme || body.authScheme) oauth.auth_scheme = body.auth_scheme || body.authScheme
          if (
            oauth.access_token &&
            (!oauthFromVm || (!oauth.email && slotProxy.proxyUrl && process.env.KIN_CRS_MOCK !== '1'))
          ) {
            oauth = await enrichOauthIdentity(oauth, { proxyUrl: slotProxy.proxyUrl })
          }
          const committed = await commitImportedOauth({
            vmId: id,
            vmPath,
            existing,
            oauth,
            source: oauth.source || 'oauth-auth-url',
            name: body.name,
            actor: panelIdentity(req).user || panelIdentity(req).role || 'operator',
            loadSource: oauth.source || 'oauth-auth-url',
          })
          if (!committed.ok) {
            return json(res, committed.status || 502, { ok: false, error: committed.error })
          }
          return json(
            res,
            200,
            panel.ok({
              vm: attachSupplierFields(
                summarizeVm(existing, cfg.paths.project, ctx.routingConfig),
                supplierTagStore.get('vm', id),
              ),
              proxy_used: !!slotProxy.proxyUrl,
              oauth_email: existing.claude?.email,
              has_refresh: existing.claude?.has_refresh,
              official_cc_bootstrap: committed.official_cc_bootstrap || null,
              ...(committed.telemetry_error ? { telemetry_error: committed.telemetry_error } : {}),
              source: oauth.source || 'oauth-auth-url',
              flavor: oauth.flavor || null,
            }),
          )
        } catch (e) {
          if (e.code === 'session_expired' || e.code === 'session_vm_mismatch' || e.code === 'code_required') {
            return json(res, 400, {
              ok: false,
              error: { code: e.code, message: String(e.message || e).slice(0, 240) },
            })
          }
          // An exchange failure carries an upstream class — throttled (429),
          // blocked exit, refused origin — so report it like the cookie import
          // does instead of flattening every one of them into a 502.
          const failure = panelImportErrorPayload(e)
          return json(res, failure.status === 500 ? 502 : failure.status, { ok: false, error: failure.error })
        }
      }

      if (req.method === 'GET' && /^\/api\/panel\/vms\/[^/]+\/oauth\/credential$/.test(p)) {
        const id = p.split('/')[4]
        const vm = getVm(cfg.paths.project, id)
        if (!vm) return json(res, 404, { ok: false, error: { code: 'vm_not_found', message: 'VM not found' } })
        const homeDir = path.join(cfg.paths.project, 'vms', id, 'cli-home')
        const cred = readWorkerCredentialFile(homeDir)
        return json(
          res,
          200,
          panel.ok({
            vm_id: id,
            has_token: !!(cred?.access_token || cred?.refresh_token || cred?.api_key),
            source: cred ? 'slot-credentials.json' : null,
            export: oauthToSub2apiExport(
              {
                ...vm,
                email: vm.email || vm.claude?.email,
                account_uuid: vm.account_uuid || vm.claude?.account_uuid,
                org_uuid: vm.org_uuid || vm.claude?.org_uuid,
                max_concurrency: vm.max_concurrency ?? vm.policy?.maxConcurrency,
              },
              cred || {},
            ),
          }),
        )
      }
      if (req.method === 'PUT' && /^\/api\/panel\/vms\/[^/]+\/oauth\/credential$/.test(p)) {
        const id = p.split('/')[4]
        const vmPath = path.join(cfg.paths.project, 'vms', `${id}.json`)
        if (!fs.existsSync(vmPath)) {
          return json(res, 404, { ok: false, error: { code: 'vm_not_found', message: 'VM not found' } })
        }
        const existing = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
        existing.id = existing.id || id
        const body = await readBody(req, 256 * 1024)
        const oauth = parseCredentialEdit(body)
        if (!oauth?.access_token && !oauth?.refresh_token && !oauth?.api_key) {
          return json(res, 400, {
            ok: false,
            error: { code: 'credential_required', message: '账号 JSON 需要 access_token、refresh_token 或 api_key' },
          })
        }
        const committed = await commitImportedOauth({
          vmId: id,
          vmPath,
          existing,
          oauth,
          source: oauth.source || 'sub2api-account-export',
          skipOfficialCc: true,
          actor: panelIdentity(req).user || panelIdentity(req).role || 'operator',
          loadSource: oauth.source || 'sub2api-account-export',
        })
        if (!committed.ok) {
          return json(res, committed.status || 502, { ok: false, error: committed.error })
        }
        try {
          invalidateLiveCredentialCache()
        } catch {}
        return json(
          res,
          200,
          panel.ok({
            vm: summarizeVm(existing, cfg.paths.project, ctx.routingConfig),
            oauth_email: existing.claude?.email || null,
            has_refresh: existing.claude?.has_refresh,
            official_cc_bootstrap: committed.official_cc_bootstrap || null,
            ...(committed.telemetry_error ? { telemetry_error: committed.telemetry_error } : {}),
          }),
        )
      }
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/oauth\/to-setup-token$/.test(p)) {
        const id = p.split('/')[4]
        const vmPath = path.join(cfg.paths.project, 'vms', `${id}.json`)
        if (!fs.existsSync(vmPath)) {
          return json(res, 404, { ok: false, error: { code: 'vm_not_found', message: 'VM not found' } })
        }
        const existing = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
        existing.id = existing.id || id
        if (isCodexVm(existing)) {
          return json(res, 409, {
            ok: false,
            error: {
              code: 'credential_kind_mismatch',
              message: 'Codex 槽不能转为 Claude Setup Token',
            },
          })
        }
        const homeDir = path.join(cfg.paths.project, 'vms', id, 'cli-home')
        const cred = readWorkerCredentialFile(homeDir)
        if (isApiKeyMode(existing.claude?.mode) || isApiKeyMode(cred?.type || cred?.mode)) {
          return json(res, 400, {
            ok: false,
            error: { code: 'credential_kind_mismatch', message: 'Console API Key 不能转为 Setup Token' },
          })
        }
        if (isOfficialSetupTokenMode(existing.claude?.mode) || isOfficialSetupTokenMode(cred?.type || cred?.mode)) {
          return json(res, 400, {
            ok: false,
            error: {
              code: 'credential_kind_mismatch',
              message: '官方 Setup Token 只有 inference，不能转为完整 Setup Token',
            },
          })
        }
        if (isSetupTokenMode(existing.claude?.mode) || isSetupTokenMode(cred?.type || cred?.mode)) {
          return json(
            res,
            200,
            panel.ok({
              vm: summarizeVm(existing, cfg.paths.project, ctx.routingConfig),
              oauth_email: existing.claude?.email || null,
              has_refresh: existing.claude?.has_refresh,
              official_cc_bootstrap: { scheduled: false, reason: 'already_setup_token' },
            }),
          )
        }
        let oauth
        try {
          oauth = liveOauthToSetupToken(cred || {})
        } catch (e) {
          return json(res, 400, {
            ok: false,
            error: { code: e.code || 'credential_required', message: String(e.message || e).slice(0, 240) },
          })
        }
        const committed = await commitImportedOauth({
          vmId: id,
          vmPath,
          existing,
          oauth,
          source: 'oauth-to-setup-token',
          skipOfficialCc: true,
          actor: panelIdentity(req).user || panelIdentity(req).role || 'operator',
          loadSource: 'oauth-to-setup-token',
        })
        if (!committed.ok) {
          return json(res, committed.status || 502, { ok: false, error: committed.error })
        }
        try {
          invalidateLiveCredentialCache()
        } catch {}
        return json(
          res,
          200,
          panel.ok({
            vm: summarizeVm(existing, cfg.paths.project, ctx.routingConfig),
            oauth_email: existing.claude?.email || null,
            has_refresh: existing.claude?.has_refresh,
            official_cc_bootstrap: committed.official_cc_bootstrap || null,
            ...(committed.telemetry_error ? { telemetry_error: committed.telemetry_error } : {}),
          }),
        )
      }

      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/oauth\/refresh$/.test(p)) {
        const id = p.split('/')[4]
        const vmPath = path.join(cfg.paths.project, 'vms', `${id}.json`)
        if (!fs.existsSync(vmPath)) {
          return json(res, 404, { ok: false, error: { code: 'vm_not_found', message: 'VM not found' } })
        }
        const vm = getVm(cfg.paths.project, id)
        if (isCodexVm(vm)) {
          const first = readCodexAccounts(cfg.paths.project, id)[0] || {}
          const refreshToken = String(first.refresh_token || '').trim()
          const hasStoredRefresh = Boolean(refreshToken || vm.codex?.has_refresh)
          if (!hasStoredRefresh) {
            return json(res, 400, {
              ok: false,
              error: { code: 'credential_mode_unsupported', message: 'GPT 槽没有 refresh_token，请重新导入 OAuth' },
            })
          }
          // 共锁（key=codex:<vmId>）且锁内重读凭证：ABI 2 shared 模式下由宿主机内核单写者执行 ops/refresh；
          // per-slot / ABI 1 回退模式下沿用原 refreshCodexAccessToken + upsertCodexAccount 路径。
          let tok
          try {
            tok = await withCredentialRefreshLock(`codex:${id}`, async () => {
              const shared = await tryUpsertSharedCodex(cfg.paths.project, vm, {
                routingConfig: ctx.routingConfig,
                ops: ctx.codexKernelOps,
              })
              if (shared.available) {
                const refreshFn = ctx.codexKernelOps?.refreshCodexAccountCredential || refreshCodexAccountCredential
                const refreshed = await refreshFn(shared.target, id, {
                  env_generation: shared.envGeneration,
                })
                if (!refreshed?.ok) {
                  return {
                    ok: false,
                    error:
                      refreshed?.reauthRequired || refreshed?.grantDead
                        ? 'oauth_revoked'
                        : refreshed?.code || 'refresh_failed',
                    description: refreshed?.error || refreshed?.code || null,
                    status: refreshed?.status || null,
                    reauthRequired: Boolean(refreshed?.reauthRequired),
                    grantDead: Boolean(refreshed?.grantDead),
                  }
                }
                const latest = readCodexAccounts(cfg.paths.project, id)[0] || {}
                try {
                  const nextExpires = refreshed.expires_at || latest.expires_at || null
                  const nextEmail = refreshed.email || latest.email || null
                  const nextAccountId = refreshed.chatgpt_account_id || latest.chatgpt_account_id || null
                  if (nextExpires || nextEmail || nextAccountId) {
                    patchVmRecord(cfg.paths.project, id, (rec) => {
                      rec.codex = rec.codex && typeof rec.codex === 'object' ? { ...rec.codex } : {}
                      if (nextExpires) rec.codex.expires_at = nextExpires
                      if (nextEmail) rec.codex.email = nextEmail
                      if (nextAccountId) rec.codex.chatgpt_account_id = nextAccountId
                      if (latest.chatgpt_plan_type) rec.codex.chatgpt_plan_type = latest.chatgpt_plan_type
                      if (latest.chatgpt_subscription_active_until) {
                        rec.codex.chatgpt_subscription_active_until = latest.chatgpt_subscription_active_until
                      }
                    })
                  }
                } catch {}
                return {
                  ok: true,
                  via: 'shared_kernel',
                  _savedEmail: refreshed.email || latest.email || null,
                  _savedAccountId: refreshed.chatgpt_account_id || latest.chatgpt_account_id || null,
                }
              }
              const current = readCodexAccounts(cfg.paths.project, id)[0] || {}
              const liveRefreshToken = String(current.refresh_token || '').trim()
              if (!liveRefreshToken) return { ok: false, error: 'credential_mode_unsupported' }
              const result = await refreshCodexAccessToken({
                refreshToken: liveRefreshToken,
                proxyUrl: hostProxyUrlForVm(vm),
                userAgent: codexUserAgentOverride(ctx.routingConfig) || undefined,
              })
              if (!result?.ok) return result
              const latest = readCodexAccounts(cfg.paths.project, id)[0] || {}
              if (latest.refresh_token && latest.refresh_token !== liveRefreshToken) {
                // 并发方已轮换：直接采用其新票，本方轮换结果作废。
                return { ok: true, adopted: true }
              }
              const saved = upsertCodexAccount(cfg.paths.project, id, {
                access_token: result.access_token,
                refresh_token: result.refresh_token,
                id_token: result.id_token || latest.id_token,
                expires_at: result.expires_at || latest.expires_at,
              })
              try {
                const nextExpires = saved?.expires_at || result.expires_at || latest.expires_at
                if (nextExpires || saved?.email || saved?.chatgpt_account_id) {
                  patchVmRecord(cfg.paths.project, id, (rec) => {
                    rec.codex = rec.codex && typeof rec.codex === 'object' ? { ...rec.codex } : {}
                    if (nextExpires) rec.codex.expires_at = nextExpires
                    if (saved?.email) rec.codex.email = saved.email
                    if (saved?.chatgpt_account_id) rec.codex.chatgpt_account_id = saved.chatgpt_account_id
                    if (saved?.chatgpt_plan_type) rec.codex.chatgpt_plan_type = saved.chatgpt_plan_type
                    if (saved?.chatgpt_subscription_active_until) {
                      rec.codex.chatgpt_subscription_active_until = saved.chatgpt_subscription_active_until
                    }
                  })
                }
              } catch {}
              return {
                ...result,
                _savedEmail: saved?.email || null,
                _savedAccountId: saved?.chatgpt_account_id || null,
              }
            })
          } catch (err) {
            if (err?.code === 'oauth_refresh_lock_busy') {
              return json(res, 409, {
                ok: false,
                error: { code: 'refresh_in_progress', message: 'GPT OAuth 凭证正在由其他实例刷新，请稍后重试' },
              })
            }
            throw err
          }
          if (tok?.error === 'credential_mode_unsupported') {
            return json(res, 400, {
              ok: false,
              error: { code: 'credential_mode_unsupported', message: 'GPT 槽没有 refresh_token，请重新导入 OAuth' },
            })
          }
          if (!tok.ok) {
            try {
              lifecycleTracker?.onCredentialRefresh?.({ slotId: id, provider: 'openai', ok: false })
            } catch {}
            // 操作员手动刷新=最强的死活证据源：吊销结论立即落盘摘池（面板显示
            // 「不可调度 · 凭证吊销」），其余失败维持现状只回 502。
            const revoked = tok.error === 'oauth_revoked' || tok.reauthRequired === true || tok.grantDead === true
            if (revoked) {
              try {
                persistCodexCredentialState(cfg.paths.project, id, { error: 'oauth_revoked' })
                markCodexGrantDead(
                  cfg.paths.project,
                  id,
                  {
                    description: tok.description || 'oauth_revoked',
                    status: tok.status || null,
                  },
                  { lifecycleTracker },
                )
              } catch {}
              const healthRt = ctx.schedulerRuntime || ctx.poolScheduler?.schedulerRuntime
              void healthRt
                ?.observeCredentialHealth?.({
                  node_key: formatNodeKey('codex_vm', id),
                  source: 'refresh',
                  http_status: Number(tok.status) || 401,
                  error_code: 'oauth_revoked',
                  grant_dead: true,
                })
                .catch(() => {})
            }
            const message = revoked ? 'GPT OAuth 凭证已被吊销，需重新授权导入' : 'GPT OAuth 刷新失败，请重新导入'
            return json(res, 502, {
              ok: false,
              error: { code: revoked ? 'oauth_revoked' : tok.error || 'refresh_failed', message },
            })
          }
          // upsert 已在锁内完成（并发轮换时采用对方新票）；成功=活票：清掉陈旧吊销标并解除 Rust 节点惩罚。
          ctx.poolScheduler?.unrestCodexNode?.(id)
          const healthRtOk = ctx.schedulerRuntime || ctx.poolScheduler?.schedulerRuntime
          void healthRtOk
            ?.observeCredentialHealth?.({
              node_key: formatNodeKey('codex_vm', id),
              source: 'refresh',
              http_status: 200,
            })
            .catch(() => {})
          try {
            persistCodexCredentialState(cfg.paths.project, id, {
              error: null,
              lifecycleTracker,
              actor: panelIdentity(req).user || panelIdentity(req).role || 'operator',
            })
          } catch {}
          if (!tok.adopted) {
            try {
              lifecycleTracker?.onCredentialRefresh?.({ slotId: id, provider: 'openai', ok: true })
              if (tok._savedEmail) {
                slotRegistry?.syncSlotMetadata?.({ rawId: id, provider: 'openai', email: tok._savedEmail })
                const activeLc = lifecycleTracker?.getSlotLifecycleSummary?.(id)
                if (activeLc && (!activeLc.email || activeLc.email !== tok._savedEmail)) {
                  lifecycleTracker?.onCredentialLoaded?.({
                    slotId: id,
                    provider: 'openai',
                    credentialKey: activeLc.credential_key,
                    authMethod: activeLc.auth_method,
                    externalAccountId: tok._savedAccountId || vm?.codex?.chatgpt_account_id || null,
                    email: tok._savedEmail,
                  })
                }
              }
            } catch {}
          }
          return json(res, 200, panel.ok({ ok: true, refreshed: true, platform: 'openai' }))
        }
        if (isApiKeyMode(vm?.claude?.mode)) {
          return json(res, 400, {
            ok: false,
            error: { code: 'credential_mode_unsupported', message: 'Console API Key 不能刷新' },
          })
        }
        if (
          isOfficialSetupTokenMode(vm?.claude?.mode) ||
          (isSetupTokenMode(vm?.claude?.mode) && !vm?.claude?.has_refresh)
        ) {
          return json(res, 400, {
            ok: false,
            error: { code: 'credential_mode_unsupported', message: '官方 Setup Token（无 refresh）不能刷新' },
          })
        }
        const data = await refreshWorkerCredentialForVm({
          vmId: id,
          vmPath,
          homeDir: path.join(cfg.paths.project, 'vms', id, 'cli-home'),
          vm,
          force: true,
        })
        try {
          if (data?.ok) {
            if (data.refreshed !== false) {
              lifecycleTracker?.onCredentialRefresh?.({ slotId: id, provider: 'anthropic', ok: true })
            }
          } else {
            lifecycleTracker?.onCredentialRefresh?.({ slotId: id, provider: 'anthropic', ok: false })
          }
        } catch {}
        if (!data.ok) return json(res, 502, { ok: false, error: data.error, data })
        return json(res, 200, panel.ok(data))
      }

      // POST /api/panel/probe
      if (req.method === 'POST' && p === '/api/panel/probe') {
        const body = await readBody(req, 4096).catch(() => ({}))
        const hop = body?.hop ?? true
        const force = body?.force ?? true
        const result = await panel.buildProbeAll({
          cfg,
          accountQuota,
          hop,
          force,
          routingConfig: ctx.routingConfig,
          applyVmConcurrency,
          applyVmRpm,
        })
        return json(res, 200, result)
      }
      if (req.method === 'GET' && p === '/api/panel/health-probe') {
        let geminiCatalog = null
        try {
          if (typeof ctx.geminiScheduler?.catalog === 'function') {
            geminiCatalog = await ctx.geminiScheduler.catalog()
          }
        } catch {}
        const catalog = {
          anthropic: listPlatformCatalogModels('anthropic'),
          openai: listPlatformCatalogModels('openai'),
          google: listPlatformCatalogModels('google', { geminiCatalog }),
        }
        return json(
          res,
          200,
          panel.ok({
            config: ctx.healthMonitor?.getConfig?.() || ctx.routingConfig.health_probe,
            snapshot: ctx.healthMonitor?.getSnapshot?.() || null,
            snapshots: ctx.healthMonitor?.getSnapshots?.() || null,
            catalog,
          }),
        )
      }
      if (req.method === 'POST' && p === '/api/panel/health-probe') {
        const body = await readBody(req, 4096).catch(() => ({}))
        const platform =
          typeof body?.platform === 'string' && body.platform.trim() ? body.platform.trim().toLowerCase() : 'all'
        const model = typeof body?.model === 'string' ? body.model.trim() : ''
        const snapshot = await ctx.healthMonitor.runRealProbe({ platform, ...(model ? { model } : {}) })
        let geminiCatalog = null
        try {
          if (typeof ctx.geminiScheduler?.catalog === 'function') {
            geminiCatalog = await ctx.geminiScheduler.catalog()
          }
        } catch {}
        const catalog = {
          anthropic: listPlatformCatalogModels('anthropic'),
          openai: listPlatformCatalogModels('openai'),
          google: listPlatformCatalogModels('google', { geminiCatalog }),
        }
        return json(
          res,
          200,
          panel.ok({
            config: ctx.healthMonitor.getConfig(),
            snapshot,
            snapshots: ctx.healthMonitor.getSnapshots?.() || null,
            catalog,
          }),
        )
      }
      if (req.method === 'GET' && p === '/api/panel/usage-probe') {
        return json(
          res,
          200,
          panel.ok({
            config: ctx.usageProbeMonitor?.getConfig?.() || ctx.routingConfig.usage_probe,
            snapshot: ctx.usageProbeMonitor?.getSnapshot?.() || null,
          }),
        )
      }
      if (req.method === 'POST' && p === '/api/panel/usage-probe') {
        const snapshot = await ctx.usageProbeMonitor.runOnce()
        return json(
          res,
          200,
          panel.ok({
            config: ctx.usageProbeMonitor.getConfig(),
            snapshot,
          }),
        )
      }
      // GET /api/panel/usage
      if (req.method === 'GET' && p === '/api/panel/usage') {
        const bypass = url.searchParams.get('refresh') === '1'
        const entry = await getCacheRuntime().dashboard.getOrSetSWRWithMeta(
          'panel',
          {
            ep: 'usage',
            scope: cacheScopeOf(requestLog?.repo?.db || resolvePanelDb()),
            project: cfg?.paths?.project || null,
          },
          () => panel.buildUsageAsync({ accountQuota, cfg, requestLog, bypass }),
          { freshTtlMs: 5_000, ttlMs: 15_000, bypass },
        )
        return sendCachedJson(req, res, 200, entry.value, { etag: entry.etag, cacheStatus: entry.cacheStatus })
      }
      // GET /api/panel/models
      if (req.method === 'GET' && p === '/api/panel/models') {
        return json(res, 200, panel.ok(await fetchWorkerModels()))
      }

      if (req.method === 'GET' && p === '/api/panel/model-policy') {
        const platform = String(url.searchParams.get('platform') || '').toLowerCase()
        if (platform === 'openai' || platform === 'gpt' || platform === 'codex') {
          const pol = getGptModelPolicy()
          const models = listGptPolicyModels()
          return json(
            res,
            200,
            panel.ok({
              policy: pol,
              models,
              effective: models,
              image_tools: listImageToolModels(),
              platform: 'openai',
            }),
          )
        }
        if (platform === 'google' || platform === 'gemini') {
          const pol = getGeminiModelPolicy()
          const models = listGeminiPolicyModels()
          return json(
            res,
            200,
            panel.ok({
              policy: pol,
              models,
              effective: models,
              platform: 'google',
            }),
          )
        }
        const pol = getModelPolicy()
        return json(
          res,
          200,
          panel.ok({
            ...(url.searchParams.get('presets') === '1' ? { presets: normalizePolicy({}).models } : {}),
            policy: pol,
            models: listPolicyModels(),
            effective: listOfficialModels(),
            platform: 'anthropic',
          }),
        )
      }
      if (req.method === 'PUT' && p === '/api/panel/model-policy') {
        const body = await readBody(req, 2 * 1024 * 1024)
        const platform = String(body.platform || url.searchParams.get('platform') || '').toLowerCase()
        if (platform === 'openai' || platform === 'gpt' || platform === 'codex') {
          const saved = saveGptModelPolicy(body.policy || body)
          const models = listGptPolicyModels()
          return json(
            res,
            200,
            panel.ok({
              policy: saved,
              models,
              effective: models,
              image_tools: listImageToolModels(),
              platform: 'openai',
            }),
          )
        }
        if (platform === 'google' || platform === 'gemini') {
          const saved = saveGeminiModelPolicy(body.policy || body)
          const models = listGeminiPolicyModels()
          return json(
            res,
            200,
            panel.ok({
              policy: saved,
              models,
              effective: models,
              platform: 'google',
            }),
          )
        }
        const saved = saveModelPolicy(body.policy || body)
        seedModelCatalog()
        syncClaudeKernelConfigs(cfg.paths.project, ctx.routingConfig)
        return json(
          res,
          200,
          panel.ok({
            policy: saved,
            models: listPolicyModels(),
            effective: listOfficialModels(),
            platform: 'anthropic',
          }),
        )
      }
      // POST /api/panel/model-policy/reset
      if (req.method === 'POST' && p === '/api/panel/model-policy/reset') {
        const body = await readBody(req, 8192).catch(() => ({}))
        const platform = String(body.platform || url.searchParams.get('platform') || '').toLowerCase()
        if (platform === 'openai' || platform === 'gpt' || platform === 'codex') {
          const saved = resetGptModelPolicy()
          const models = listGptPolicyModels()
          return json(
            res,
            200,
            panel.ok({
              policy: saved,
              models,
              effective: models,
              image_tools: listImageToolModels(),
              platform: 'openai',
            }),
          )
        }
        if (platform === 'google' || platform === 'gemini') {
          const saved = resetGeminiModelPolicy()
          const models = listGeminiPolicyModels()
          return json(
            res,
            200,
            panel.ok({
              policy: saved,
              models,
              effective: models,
              platform: 'google',
            }),
          )
        }
        const saved = resetModelPolicy()
        seedModelCatalog()
        syncClaudeKernelConfigs(cfg.paths.project, ctx.routingConfig)
        return json(
          res,
          200,
          panel.ok({
            policy: saved,
            models: listPolicyModels(),
            effective: listOfficialModels(),
            platform: 'anthropic',
          }),
        )
      }
      // POST /api/panel/model-policy/sync-worker — live Anthropic /v1/models through a Claude OAuth slot
      if (req.method === 'POST' && p === '/api/panel/model-policy/sync-worker') {
        const status = await syncClaudeCatalog({ projectRoot: cfg.paths.project })
        if (status.status !== 'ok') {
          return json(res, status.status === 'skipped' ? 400 : 502, {
            ok: false,
            error: { code: status.error, message: status.error },
            data: { synced: 0, catalog_sync: readCatalogSync() },
          })
        }
        return json(
          res,
          200,
          panel.ok({
            policy: getModelPolicy(),
            models: listPolicyModels(),
            effective: listOfficialModels(),
            synced: status.added.length,
            added: status.added,
            catalog_sync: readCatalogSync(),
          }),
        )
      }
      // GET /api/panel/pricing — effective price catalog for the 计费 tab
      if (req.method === 'GET' && p === '/api/panel/pricing') {
        return json(res, 200, panel.ok(buildPricing({ requestLog })))
      }
      // PUT /api/panel/pricing/overrides { key, price|null }
      if (req.method === 'PUT' && p === '/api/panel/pricing/overrides') {
        const body = await readBody(req, 256 * 1024)
        const saved = setPriceOverride(String(body?.key || ''), body?.price ?? null)
        if (!saved.ok) {
          return json(res, 400, { ok: false, error: { code: 'invalid_price', message: saved.error } })
        }
        return json(res, 200, panel.ok({ ok: true, overrides: listPriceOverrides() }))
      }
      // POST /api/panel/pricing/sync — pull models.dev now
      if (req.method === 'POST' && p === '/api/panel/pricing/sync') {
        return json(res, 200, panel.ok({ models_dev: await syncModelsDev() }))
      }
      // POST /api/panel/pricing/reprice { since, until } — rewrite official cost only
      if (req.method === 'POST' && p === '/api/panel/pricing/reprice') {
        const body = await readBody(req, 8192)
        const since = Date.parse(body?.since || '')
        const until = Date.parse(body?.until || '')
        if (!Number.isFinite(since) || !Number.isFinite(until) || since >= until) {
          return json(res, 400, {
            ok: false,
            error: { code: 'invalid_range', message: 'since/until must be ISO times with since < until' },
          })
        }
        const rangeArgs = {
          since: new Date(since).toISOString(),
          until: new Date(until).toISOString(),
        }
        const result =
          typeof requestLog.repo.repriceRangeAsync === 'function'
            ? await requestLog.repo.repriceRangeAsync(rangeArgs)
            : requestLog.repo.repriceRange(rangeArgs)
        return json(res, 200, panel.ok(result))
      }
      // POST /api/panel/model-policy/sync-codex — ChatGPT GPT catalog via a Codex OAuth slot
      if (req.method === 'POST' && p === '/api/panel/model-policy/sync-codex') {
        const body = await readBody(req, 8192).catch(() => ({}))
        const result = await syncGptCatalog({
          projectRoot: cfg.paths.project,
          vmId: body?.vm_id || body?.vmId || url.searchParams.get('vm_id') || '',
          rotate: true,
          catalogClientVersion:
            body?.catalog_client_version ||
            body?.catalogClientVersion ||
            ctx.routingConfig.codex?.catalog_client_version ||
            'auto',
          userAgent: codexUserAgentOverride(ctx.routingConfig) || undefined,
        })
        if (!result.ok) {
          const status =
            result.error === 'no_codex_slot' ||
            result.error === 'proxy_required' ||
            result.error === 'invalid_request' ||
            result.error === 'invalid_catalog_version'
              ? 400
              : 502
          return json(res, status, {
            ok: false,
            error: { code: result.error, message: result.message || result.error },
            data: {
              vm_id: result.vm_id || null,
              catalog_version: result.catalog_version || null,
              synced: 0,
            },
          })
        }
        return json(
          res,
          200,
          panel.ok({
            policy: getGptModelPolicy(),
            models: listGptPolicyModels(),
            effective: listGptPolicyModels(),
            image_tools: listImageToolModels(),
            platform: 'openai',
            synced: result.synced,
            source: result.source,
            vm_id: result.vm_id,
            catalog_version: result.catalog_version,
            ids: result.ids,
            added: result.added || [],
            catalog_sync: readCatalogSync(),
          }),
        )
      }
      // POST /api/panel/model-policy/sync-gemini — latest Google Gemini models from slots, Gemini API endpoints & models.dev
      if (req.method === 'POST' && p === '/api/panel/model-policy/sync-gemini') {
        const geminiOwnerMap =
          typeof ctx.geminiOwnersRepo?.ownerMapAsync === 'function'
            ? await ctx.geminiOwnersRepo.ownerMapAsync()
            : ctx.geminiOwnersRepo?.ownerMap?.() || null
        const result = await syncGeminiCatalog({
          callGeminiHost,
          resolveGeminiProxy: (proxyId, envId) => {
            const ownerUserId = geminiOwnerMap?.get?.(envId) ?? ctx.geminiOwnersRepo?.getOwner?.(envId) ?? null
            return geminiProxyFor(ctx.proxyPool, proxyId, { ownerUserId })
          },
          resolveGeminiProxyEgressOptions: (proxyId, envId) => {
            const ownerUserId = geminiOwnerMap?.get?.(envId) ?? ctx.geminiOwnersRepo?.getOwner?.(envId) ?? null
            return geminiProxyEgressOptionsFor(ctx.proxyPool, proxyId, { ownerUserId })
          },
          apiEndpointStore: ctx.apiEndpointStore,
          cfg,
          refreshModelsDev: true,
        })
        if (!result.ok) {
          return json(res, result.error === 'no_google_models' ? 400 : 502, {
            ok: false,
            error: { code: result.error, message: result.error },
            data: { synced: 0, catalog_sync: readCatalogSync() },
          })
        }
        const models = listGeminiPolicyModels()
        return json(
          res,
          200,
          panel.ok({
            policy: getGeminiModelPolicy(),
            models,
            effective: models,
            platform: 'google',
            synced: result.synced,
            added: result.added || [],
            sources: result.sources || [],
            catalog_sync: readCatalogSync(),
          }),
        )
      }

      // GET /api/panel/routing
      if (req.method === 'GET' && p === '/api/panel/routing') {
        const routingConfig = {
          ...ctx.routingConfig,
          compatibility: canonicalPersonaCompat(ctx.routingConfig?.compatibility),
        }
        const rawCeiling = Number(cfg?.limits?.max_body_bytes)
        const maxBodyBytes = Number.isFinite(rawCeiling) && rawCeiling > 0 ? rawCeiling : DEFAULT_MAX_REQUEST_BYTES
        const payload = await panel.buildRouting({
          routingConfig,
          schedulerRuntime: ctx.schedulerRuntime,
          poolScheduler: ctx.poolScheduler,
        })
        payload.data.max_body_bytes = maxBodyBytes
        payload.data.max_body_mib = Math.floor(maxBodyBytes / (1024 * 1024))
        return json(res, 200, payload)
      }
      // GET /api/panel/outbound-profile — read-only outbound reference for the global preset
      if (req.method === 'GET' && p === '/api/panel/outbound-profile') {
        return json(res, 200, panel.ok({ profile: buildOutboundProfile(ctx.routingConfig || {}) }))
      }
      // GET /api/panel/persona/preview-vars?timezone=&model= — real 2.1.321 template constants for the system prompt preview
      if (req.method === 'GET' && p === '/api/panel/persona/preview-vars') {
        const timezone = validTimezone(url.searchParams.get('timezone')) || 'UTC'
        const rawModel = String(url.searchParams.get('model') || '').trim()
        const model = /^[a-z0-9][a-z0-9._:/\[\]-]{0,127}$/i.test(rawModel) ? rawModel : 'claude-sonnet-5-5'
        return json(res, 200, panel.ok({ vars: personaPreviewVars({ timezone, model }) }))
      }
      // POST /api/panel/anthropic/brand-sanitizer/preview — admin-only read-only Dry-Run preview (never mutates routingConfig)
      if (req.method === 'POST' && p === '/api/panel/anthropic/brand-sanitizer/preview') {
        const body = await readBody(req, 512 * 1024).catch(() => null)
        if (!body || typeof body !== 'object' || Array.isArray(body)) {
          return json(res, 400, {
            ok: false,
            error: {
              type: 'invalid_request_error',
              code: 'invalid_request',
              message: '预览请求体必须是 JSON 对象',
            },
          })
        }
        try {
          const result = previewAnthropicBrandSanitizer(body, ctx.routingConfig || {})
          return json(res, 200, panel.ok(result))
        } catch (err) {
          return json(res, 400, {
            ok: false,
            error: {
              type: 'invalid_request_error',
              code: err?.code || 'invalid_anthropic_brand_sanitizer',
              message: err?.message || '预览参数无效',
            },
          })
        }
      }
      // PUT /api/panel/routing
      if (req.method === 'PUT' && p === '/api/panel/routing') {
        const body = await readBody(req, cfg.limits.max_body_bytes)
        const result = await applyValidatedRoutingPatch(body)
        if (!result.ok) return json(res, result.status, result.body)
        const { applied, publicEngineRuntime } = result
        return json(
          res,
          200,
          panel.ok({
            ...publicRoutingConfig(ctx.routingConfig),
            redaction_runtime: redactionStatus(),
            applied_concurrency: applied.concurrency,
            applied_rpm: applied.rpm,
            applied_session_slots: applied.session_slots,
            kernel_persona: applied.kernel_persona || null,
            telemetry_sync: applied.telemetry_sync || null,
            gemini_sync: applied.gemini_sync || null,
            inference_runtime: publicEngineRuntime,
          }),
        )
      }
      if (req.method === 'GET' && p === '/api/panel/distill') {
        return json(res, 200, panel.ok(await reloadDistill()))
      }
      if (req.method === 'PUT' && p === '/api/panel/distill') {
        const body = await readBody(req, 256 * 1024)
        const problems = validateDistillPatch(body)
        if (problems.length) {
          return json(res, 400, {
            ok: false,
            error: {
              type: 'invalid_request_error',
              code: 'invalid_distill_rules',
              message: problems.join('；'),
              problems,
            },
          })
        }
        const file = distillFile()
        cfg.distill = await saveDistillRulesToSettings(resolvePanelDb(), body, null, file ? { file } : {})
        return json(res, 200, panel.ok(cfg.distill))
      }
      if (req.method === 'GET' && p === '/api/panel/refusal-guards') {
        const bypass = url.searchParams.get('refresh') === '1'
        const load = async () => panel.ok(await refusalGuardSnapshotAsync({ bypassSettings: bypass }))
        let dashboard = null
        try {
          dashboard = getCacheRuntime()?.dashboard || null
        } catch {}
        if (dashboard && typeof dashboard.getOrSetSWRWithMeta === 'function') {
          const entry = await dashboard.getOrSetSWRWithMeta(
            'panel',
            { ep: 'refusal-guards', scope: cacheScopeOf(resolvePanelDb()) },
            load,
            { freshTtlMs: 10_000, ttlMs: 30_000, bypass },
          )
          return sendCachedJson(req, res, 200, entry.value, { etag: entry.etag, cacheStatus: entry.cacheStatus })
        }
        return sendCachedJson(req, res, 200, await load())
      }
      if (req.method === 'PUT' && p === '/api/panel/refusal-guards') {
        const body = await readBody(req, 8 * 1024).catch(() => ({}))
        const patched = applyRefusalGuardPatch(new SettingsRepo(), body || {})
        if (!patched.ok) {
          return json(res, 400, {
            ok: false,
            error: {
              type: 'invalid_request_error',
              code: 'invalid_refusal_guard',
              message: patched.problems.join('；'),
            },
          })
        }
        return json(res, 200, panel.ok(await refusalGuardSnapshotAsync({ bypassSettings: true })))
      }
      if (req.method === 'DELETE' && /^\/api\/panel\/refusal-guards\/[0-9a-f]{64}$/i.test(p)) {
        const fp = p.split('/').pop()
        const removed = new RefusalGuardsRepo().remove(fp)
        if (!removed) {
          return json(res, 404, {
            ok: false,
            error: { type: 'not_found_error', code: 'refusal_guard_not_found', message: '指纹不存在' },
          })
        }
        pruneOrphanedRefusalEvidence(resolvePanelDb())
        return json(res, 200, panel.ok(await refusalGuardSnapshotAsync({ bypassSettings: true })))
      }
      if (req.method === 'DELETE' && p === '/api/panel/refusal-guards') {
        const body = await readBody(req, 8 * 1024).catch(() => ({}))
        if (body?.confirm !== true) {
          return json(res, 400, {
            ok: false,
            error: {
              type: 'invalid_request_error',
              code: 'confirm_required',
              message: '清空拒答缓存须 confirm: true',
            },
          })
        }
        new RefusalGuardsRepo().clear()
        pruneOrphanedRefusalEvidence(resolvePanelDb())
        return json(res, 200, panel.ok(await refusalGuardSnapshotAsync({ bypassSettings: true })))
      }
      if (req.method === 'DELETE' && p === '/api/panel/refusal-session-blocks') {
        const body = await readBody(req, 8 * 1024).catch(() => ({}))
        const repo = new RefusalSessionBlocksRepo()
        const devicesRepo = new RefusalDeviceBlocksRepo()
        const sessionId = String(body?.session_id || '').trim()
        if (sessionId) {
          const removedSession = repo.remove(sessionId)
          const removedDeviceSession = devicesRepo.removeSessionByValue(sessionId)
          if (!removedSession && !removedDeviceSession) {
            return json(res, 404, {
              ok: false,
              error: { type: 'not_found_error', code: 'refusal_session_not_found', message: '会话不存在' },
            })
          }
          pruneOrphanedRefusalEvidence(resolvePanelDb())
          return json(res, 200, panel.ok(await refusalGuardSnapshotAsync({ bypassSettings: true })))
        }
        if (body?.confirm !== true) {
          return json(res, 400, {
            ok: false,
            error: {
              type: 'invalid_request_error',
              code: 'confirm_required',
              message: '清空会话封锁须 confirm: true，或传 session_id',
            },
          })
        }
        repo.clear()
        devicesRepo.clearSessions()
        pruneOrphanedRefusalEvidence(resolvePanelDb())
        return json(res, 200, panel.ok(await refusalGuardSnapshotAsync({ bypassSettings: true })))
      }
      if (req.method === 'DELETE' && p === '/api/panel/refusal-device-blocks') {
        const body = await readBody(req, 8 * 1024).catch(() => ({}))
        const repo = new RefusalDeviceBlocksRepo()
        const sessionsRepo = new RefusalSessionBlocksRepo()
        const deviceId = String(body?.device_id || '').trim()
        if (deviceId) {
          const existing = repo.get(deviceId)
          if (!repo.remove(deviceId)) {
            return json(res, 404, {
              ok: false,
              error: {
                type: 'not_found_error',
                code: 'refusal_device_not_found',
                message: '设备或会话封禁记录不存在',
              },
            })
          }
          if (existing?.subject_kind === 'session' && existing.session_id) {
            sessionsRepo.remove(existing.session_id)
          }
          pruneOrphanedRefusalEvidence(resolvePanelDb())
          return json(res, 200, panel.ok(await refusalGuardSnapshotAsync({ bypassSettings: true })))
        }
        if (body?.confirm !== true) {
          return json(res, 400, {
            ok: false,
            error: {
              type: 'invalid_request_error',
              code: 'confirm_required',
              message: '清空设备与根会话封禁须 confirm: true，或传 device_id',
            },
          })
        }
        repo.clear()
        sessionsRepo.clear()
        pruneOrphanedRefusalEvidence(resolvePanelDb())
        return json(res, 200, panel.ok(await refusalGuardSnapshotAsync({ bypassSettings: true })))
      }
      if (req.method === 'GET' && p === '/api/panel/protocol-entry') {
        const bypass = url.searchParams.get('refresh') === '1'
        const load = async () => {
          const statsData =
            typeof requestLog?.protocolEntryStatsAsync === 'function'
              ? await requestLog.protocolEntryStatsAsync()
              : requestLog.protocolEntryStats()
          return panel.ok(statsData)
        }
        let dashboard = null
        try {
          dashboard = getCacheRuntime()?.dashboard || null
        } catch {}
        if (dashboard && typeof dashboard.getOrSetSWRWithMeta === 'function') {
          const entry = await dashboard.getOrSetSWRWithMeta(
            'panel',
            {
              ep: 'protocol-entry',
              scope: cacheScopeOf(requestLog?.repo?.db || resolvePanelDb()),
            },
            load,
            { freshTtlMs: 15_000, ttlMs: 60_000, bypass },
          )
          return sendCachedJson(req, res, 200, entry.value, { etag: entry.etag, cacheStatus: entry.cacheStatus })
        }
        return sendCachedJson(req, res, 200, await load())
      }
      if (req.method === 'GET' && p === '/api/panel/jev-usage') {
        if (panelIdentity(req).role !== 'admin')
          return json(res, 403, {
            ok: false,
            error: { type: 'permission_error', code: 'forbidden', message: '仅管理员可查看审核用量' },
          })
        const repo = new JevUsageRepo()
        let page
        try {
          page = repo.list(Object.fromEntries(url.searchParams))
        } catch (error) {
          if (error instanceof TypeError)
            return json(res, 400, {
              ok: false,
              error: {
                type: 'invalid_request_error',
                code: 'invalid_jev_usage_query',
                message: '用量查询参数不正确',
              },
            })
          throw error
        }
        const settings = new SettingsRepo()
        const configured = publicJevKeys(readJevConfig((key, fallback) => settings.get(key, fallback)))
        const bypass = url.searchParams.get('refresh') === '1'
        const keys =
          typeof repo.configuredKeysAsync === 'function'
            ? await repo.configuredKeysAsync(configured, { bypass })
            : repo.configuredKeys(configured)
        return json(
          res,
          200,
          panel.ok({
            ...repo.overview(),
            ...page,
            keys,
            storage_errors_since_start: jevUsageStorageErrors(),
            dropped_events_since_start: jevUsageDroppedEvents(),
          }),
        )
      }
      if (req.method === 'GET' && p === '/api/panel/jev-intercept') {
        return json(res, 200, panel.ok(await jevInterceptSnapshot()))
      }
      if (req.method === 'PUT' && p === '/api/panel/jev-intercept') {
        const body = await readBody(req, 64 * 1024).catch(() => ({}))
        const bypassId = typeof body?.bypass_api_key_id === 'string' ? body.bypass_api_key_id.trim() : ''
        if (bypassId) {
          const key =
            typeof apiKeyStore?.getByIdAsync === 'function'
              ? await apiKeyStore.getByIdAsync(bypassId)
              : apiKeyStore?.getById?.(bypassId)
          if (!key) {
            return json(res, 400, {
              ok: false,
              error: {
                type: 'invalid_request_error',
                code: 'invalid_jev_intercept',
                message: 'bypass_api_key_id 必须对应现有 API Key',
              },
            })
          }
        }
        const patched = applyJevPatch(new SettingsRepo(), body || {})
        if (!patched.ok) {
          return json(res, 400, {
            ok: false,
            error: {
              type: 'invalid_request_error',
              code: 'invalid_jev_intercept',
              message: patched.problems.join('；'),
            },
          })
        }
        return json(
          res,
          200,
          panel.ok({
            ...withJevEndpointStatus(patched.config),
            account_scope: await jevScopeInventory(patched.config.account_platform_plans),
          }),
        )
      }
      if (req.method === 'POST' && p === '/api/panel/jev-intercept/models') {
        const body = await readBody(req, 8192).catch(() => ({}))
        const current = await jevInterceptSnapshot()
        const baseUrl = String(body?.base_url || current.base_url || '').trim()
        const typedKey = String(body?.api_key || '').trim()
        const stored = readJevConfig((key, fallback) => new SettingsRepo().get(key, fallback))
        const apiKey = typedKey || stored.api_keys[0] || ''
        try {
          const listed = await listDecisionModels(baseUrl, apiKey, Number(body?.timeout_ms) || current.timeout_ms)
          return json(res, 200, panel.ok({ models: listed.models, url: listed.url }))
        } catch (error) {
          return json(res, 502, {
            ok: false,
            error: {
              type: 'api_error',
              code: error?.code || 'fetch_models_failed',
              message: error?.message || '获取模型失败',
            },
          })
        }
      }
      if (req.method === 'POST' && (p === '/api/panel/jev-intercept/probe' || p === '/api/panel/jev-intercept/quota')) {
        const body = await readBody(req, 16 * 1024).catch(() => ({}))
        const stored = readJevConfig((key, fallback) => new SettingsRepo().get(key, fallback))
        const run = p.endsWith('/quota') ? probePolicyQuota : probePolicyBaseline
        try {
          const result = await run({
            config: stored,
            baseUrl: body?.base_url,
            apiKey: body?.api_key,
            apiKeys: body?.api_keys,
            model: Object.hasOwn(body || {}, 'model') ? body.model : undefined,
            timeoutMs: Number(body?.timeout_ms) || stored.timeout_ms,
          })
          return json(res, 200, panel.ok(result))
        } catch (error) {
          const code = error?.code || (p.endsWith('/quota') ? 'quota_failed' : 'probe_failed')
          return json(res, code === 'base_url_required' ? 400 : 502, {
            ok: false,
            error: {
              type: 'api_error',
              code,
              message: error?.message || '测试失败',
            },
          })
        }
      }
      if (req.method === 'POST' && p === '/api/panel/jev-intercept/resume') {
        if (panelIdentity(req).role !== 'admin') {
          return json(res, 403, {
            ok: false,
            error: { type: 'permission_error', code: 'forbidden', message: '仅管理员可恢复审核密钥' },
          })
        }
        const body = await readBody(req, 8192).catch(() => ({}))
        const fingerprint = body?.key_fingerprint == null ? '' : String(body.key_fingerprint).trim()
        if (fingerprint && !/^[a-f0-9]{12}$/.test(fingerprint)) {
          return json(res, 400, {
            ok: false,
            error: { type: 'invalid_request_error', code: 'invalid_key_fingerprint', message: '无效的密钥指纹' },
          })
        }
        const stored = readJevConfig((key, fallback) => new SettingsRepo().get(key, fallback))
        const resumed = await resumePausedJevKeys(stored, fingerprint)
        const rawKeys = publicJevKeys(stored)
        let keys = rawKeys
        if (rawKeys.length) {
          try {
            const byFp = new Map(
              new JevUsageRepo().configuredKeyStatuses(rawKeys).map((row) => [row.key_fingerprint, row]),
            )
            keys = rawKeys.map((key) => {
              const row = byFp.get(key.key_fingerprint)
              return row
                ? {
                    ...key,
                    status: row.status,
                    last_http_status: row.last_http_status ?? null,
                  }
                : key
            })
          } catch {
            keys = rawKeys
          }
        }
        return json(res, 200, panel.ok({ resumed, keys }))
      }
      if (req.method === 'GET' && p === '/api/panel/notify') {
        return json(
          res,
          200,
          panel.ok(
            (typeof ctx.notifyMonitor?.getStatusAsync === 'function'
              ? await ctx.notifyMonitor.getStatusAsync()
              : ctx.notifyMonitor?.getStatus?.()) || {
              config: publicNotifyConfig(ctx.routingConfig.notify),
              snapshot: null,
            },
          ),
        )
      }
      if (req.method === 'GET' && p === '/api/panel/notify/efficiency') {
        const range = url.searchParams.get('range') || '24h'
        const data = (typeof ctx.notifyMonitor?.getEfficiencyAsync === 'function'
          ? await ctx.notifyMonitor.getEfficiencyAsync(range)
          : ctx.notifyMonitor?.getEfficiency?.(range)) || {
          range,
          kpi: null,
          series: [],
          by_decision: [],
          by_event_type: [],
          by_platform: [],
          active_incidents: [],
        }
        return json(res, 200, panel.ok(data))
      }
      if (req.method === 'GET' && p === '/api/panel/notify/deliveries') {
        const decision = url.searchParams.get('decision') || ''
        const category = url.searchParams.get('category') || ''
        const channel = url.searchParams.get('channel') || ''
        const limit = Number(url.searchParams.get('limit') || 50)
        const cursor = url.searchParams.get('cursor') || ''
        const queryParams = { decision, category, channel, limit, cursor }
        const data = (typeof ctx.notifyMonitor?.listDeliveriesAsync === 'function'
          ? await ctx.notifyMonitor.listDeliveriesAsync(queryParams)
          : ctx.notifyMonitor?.listDeliveries?.(queryParams)) || {
          items: [],
          next_cursor: null,
          has_more: false,
        }
        return json(res, 200, panel.ok(data))
      }
      if (req.method === 'POST' && p === '/api/panel/notify/preview') {
        const body = await readBody(req, 64 * 1024).catch(() => ({}))
        const type = String(body?.type || 'daily').toLowerCase()
        if (!['daily', 'weekly', 'monthly', 'incident', 'recovery'].includes(type)) {
          return json(res, 400, {
            ok: false,
            error: {
              type: 'invalid_request_error',
              code: 'invalid_preview_type',
              message: '预览类型仅支持 daily / weekly / monthly / incident / recovery',
            },
          })
        }
        try {
          const preview = await ctx.notifyMonitor.preview(type)
          return json(res, 200, panel.ok(preview))
        } catch (e) {
          return json(res, 500, {
            ok: false,
            error: {
              type: 'internal_error',
              code: 'notify_preview_failed',
              message: String(e?.message || e).slice(0, 180),
            },
          })
        }
      }
      if (req.method === 'POST' && p === '/api/panel/notify/send-report') {
        const body = await readBody(req, 64 * 1024).catch(() => ({}))
        const type = String(body?.type || 'daily').toLowerCase()
        if (!['daily', 'weekly', 'monthly'].includes(type)) {
          return json(res, 400, {
            ok: false,
            error: {
              type: 'invalid_request_error',
              code: 'invalid_report_type',
              message: '报表类型仅支持 daily / weekly / monthly',
            },
          })
        }
        try {
          const result = await ctx.notifyMonitor.sendReport(type, { force: true })
          if (!result?.ok) {
            return json(res, 400, {
              ok: false,
              error: {
                type: 'invalid_request_error',
                code: 'notify_report_failed',
                message: String(result?.error || '发送报表失败，请先启用并配置至少一个通知渠道'),
              },
            })
          }
          return json(res, 200, panel.ok(result))
        } catch (e) {
          return json(res, 400, {
            ok: false,
            error: {
              type: 'invalid_request_error',
              code: 'notify_report_failed',
              message: String(e?.message || e).slice(0, 180),
            },
          })
        }
      }
      if (req.method === 'POST' && p === '/api/panel/notify/check') {
        const body = await readBody(req, 64 * 1024).catch(() => ({}))
        const digest = body?.digest === true
        const result = await ctx.notifyMonitor.runOnce({ send: true, force: false, digest })
        return json(
          res,
          200,
          panel.ok({
            ...(ctx.notifyMonitor.getStatus() || {}),
            events: result?.events || [],
            dispatched: result?.dispatched || [],
          }),
        )
      }
      if (req.method === 'POST' && p === '/api/panel/notify/test') {
        const body = await readBody(req, 64 * 1024)
        const channel = String(body.channel || '').toLowerCase()
        if (!isNotifyChannel(channel)) {
          return json(res, 400, {
            ok: false,
            error: {
              type: 'invalid_request_error',
              code: 'missing_field',
              message: '请选择有效的通知渠道',
              param: 'channel',
            },
          })
        }
        const trial = mergeNotifyConfig(ctx.routingConfig.notify, { [channel]: body[channel] })
        try {
          const result = await sendNotifyTest(trial, channel, {
            baseUrl: cfg.base_url,
            snapshot:
              ctx.notifyMonitor?.getSnapshot?.() ||
              (await panel.snapshotAccountPool({
                cfg,
                accountQuota,
                routingConfig: ctx.routingConfig,
                poolScheduler: ctx.poolScheduler,
                schedulerRuntime: ctx.schedulerRuntime,
                proxyPool,
                requestLog,
                dailySessionGate: resolveDailySessionGate(),
              })),
          })
          return json(res, 200, panel.ok(result))
        } catch (e) {
          return json(res, 400, {
            ok: false,
            error: {
              type: 'invalid_request_error',
              code: 'notify_test_failed',
              message: String(e?.message || e).slice(0, 180),
            },
          })
        }
      }
      // ---- Proxy Pool ----
      if (req.method === 'GET' && p === '/api/panel/proxies') {
        const ident = panelIdentity(req)
        const snap = proxyPool.panelSnapshot({
          role: ident.role,
          ownerUserId: ident.role === 'user' ? req.panelUserId : undefined,
          vms: listVms(cfg.paths.project, ctx.routingConfig),
          nodes: clusterNodesOf(ctx),
        })
        if (ident.role !== 'admin') delete snap.config.dns_primary
        const rawLimit = url.searchParams.get('limit')
        const rawOffset = url.searchParams.get('offset')
        const hasLimit = rawLimit != null && rawLimit.trim() !== ''
        const hasOffset = rawOffset != null && rawOffset.trim() !== ''
        if (hasLimit || hasOffset) {
          const total = snap.proxies.length
          const parsedOffset = hasOffset ? Number(rawOffset) : 0
          const offset = Number.isFinite(parsedOffset) && parsedOffset > 0 ? Math.floor(parsedOffset) : 0
          const parsedLimit = hasLimit ? Number(rawLimit) : total
          const limit = hasLimit
            ? Number.isFinite(parsedLimit) && parsedLimit >= 1
              ? Math.min(1000, Math.floor(parsedLimit))
              : 1
            : Math.max(0, total - offset)
          snap.proxies = snap.proxies.slice(offset, offset + limit)
          snap.pagination = {
            total,
            limit,
            offset,
            has_more: offset + snap.proxies.length < total,
          }
        }
        return json(res, 200, panel.ok(snap))
      }
      if (req.method === 'POST' && p === '/api/panel/proxies/local') {
        const result = proxyPool.ensureLocal()
        if (result.created) await ensureProxyEgress(cfg.paths.project, proxyPool.getProxyByIdWithAuth(result.proxy.id))
        // Enabling local egress on a cluster that already has nodes: each VPS gets its row now.
        proxyPool.syncLocalNodes(clusterNodesOf(ctx).map((node) => node.id))
        return json(res, 200, panel.ok(result))
      }
      if (req.method === 'POST' && p === '/api/panel/proxies/import') {
        const body = await readBody(req, 2 * 1024 * 1024)
        const text = body.text || body.lines || (Array.isArray(body) ? body.join('\n') : '')
        const ident = panelIdentity(req)
        if (ident.role === 'user' && !normalizeOwnerId(req.panelUserId)) {
          return json(res, 403, {
            ok: false,
            error: { code: 'proxy_owner_required', message: 'Proxy owner is required' },
          })
        }
        const bindVmId = String(body.bind_vm_id || body.vm_id || '').trim()
        if (bindVmId && userMissesVmId(req, cfg.paths.project, bindVmId)) {
          return json(res, 404, { ok: false, error: { message: 'vm not found' } })
        }
        // Protocol for lines without their own scheme:// prefix. Reject unknown
        // values rather than silently importing them as SOCKS5.
        const defaultScheme =
          body.default_scheme == null || body.default_scheme === '' ? 'socks5' : proxyScheme(body.default_scheme)
        if (!defaultScheme) {
          return json(res, 400, {
            ok: false,
            error: {
              type: 'invalid_request_error',
              code: 'invalid_scheme',
              message: 'default_scheme must be socks5 or http',
            },
          })
        }
        const result = proxyPool.importLines(text, {
          defaultScheme,
          fields: body.proxies || body.entries || null,
          host: body.host,
          port: body.port,
          username: body.username ?? body.user,
          password: body.password ?? body.pass,
          ownerUserId: ident.role === 'user' ? req.panelUserId : normalizeOwnerId(body.owner_user_id),
        })
        let bound = null
        let worker = null
        let timezone = null
        if (bindVmId && result.items?.[0]?.id) {
          const bind = proxyPool.bind(result.items[0].id, bindVmId)
          if (bind.ok) {
            bindVmProxy(cfg.paths.project, bindVmId, proxyPool.getProxyForVm(bindVmId))
            bound = bind.proxy
            // Before the reload: the worker reads vm.timezone when it starts.
            timezone = await syncVmTimezoneFromProxy(cfg.paths.project, proxyPool, bindVmId, {
              proxyId: result.items[0].id,
            })
            await syncCodexProxyIdentityAndKernel({
              cfg,
              routingConfig: ctx.routingConfig,
              proxyPool,
              vmId: bindVmId,
              proxyId: result.items[0].id,
              ops: ctx.codexKernelOps,
            })
            const vm = getVm(cfg.paths.project, bindVmId)
            let egress = null
            if (vm?.status === 'running' && process.env.KIN_CRS_MOCK !== '1') {
              setScheduleHold(cfg.paths.project, bindVmId, HOLD_MAINTENANCE, { tag: 'proxy_rebind_worker_reload' })
              worker = await reloadSlotReady(getVm(cfg.paths.project, bindVmId), cfg.paths.project, {
                routing: ctx.routingConfig,
              })
              egress = checkSlotEgress(bindVmId, result.items[0].id, {
                vm: getVm(cfg.paths.project, bindVmId),
              })
              if (egress.ok === false) {
                setScheduleHold(cfg.paths.project, bindVmId, HOLD_MAINTENANCE, { tag: REBIND_EGRESS_STALE_TAG })
              } else if (worker.ok) {
                restoreSchedulableIfReady(bindVmId, { by: 'proxy_rebind' })
              }
            }
            return json(res, 200, panel.ok({ ...result, bound, worker, timezone, ...(egress ? { egress } : {}) }))
          }
        }
        return json(res, 200, panel.ok({ ...result, bound, worker, timezone }))
      }
      if (req.method === 'POST' && p === '/api/panel/proxies/geo') {
        const body = await readBody(req, 8192).catch(() => ({}))
        const result = await proxyPool.detectGeoAll({
          onlyEnabled: body?.only_enabled !== false,
          force: body?.force === true,
        })
        return json(res, 200, panel.ok(result))
      }
      if (req.method === 'POST' && p === '/api/panel/proxies/probe') {
        const result = await proxyPool.probeAll({ onlyEnabled: true })
        return json(res, 200, panel.ok(result))
      }
      if (req.method === 'GET' && p === '/api/panel/proxies/config') {
        const config = typeof proxyPool.getConfig === 'function' ? proxyPool.getConfig() : proxyPool.snapshot().config
        if (panelIdentity(req).role !== 'admin') delete config.dns_primary
        return json(res, 200, panel.ok(config))
      }
      if (req.method === 'PUT' && p === '/api/panel/proxies/config') {
        const body = await readBody(req, 64 * 1024)
        const previousConfig =
          typeof proxyPool.getConfig === 'function' ? proxyPool.getConfig() : proxyPool.snapshot().config
        const result = proxyPool.updateConfig(body)
        if (!result.ok)
          return json(res, 400, {
            ok: false,
            error: { type: 'invalid_request_error', code: result.error, message: result.error, details: result },
          })
        // DNS changes must reach running egress helpers; slots stay intact.
        const egress = []
        const upstreamChanged = body.dns_primary != null && body.dns_primary !== previousConfig.dns_primary
        // The pool-level SVCB/HTTPS switch is a bulk write over the proxy rows,
        // so only the outlets it actually flipped need a new helper config —
        // reloading the whole pool for a no-op would cut exits for nothing.
        const flipped = new Set(result.dns_disable_svcb_https_changed || [])
        if ((upstreamChanged || flipped.size) && egressEnabled() && process.env.KIN_CRS_MOCK !== '1') {
          const dnsUpstream = dnsUpstreamChain(result.config.dns_primary)
          const poolProxies = proxyPool.snapshot().proxies
          for (const proxy of poolProxies) {
            if (isLocalEgressProxy(proxy) || !proxy.bound_vm_ids?.length) continue
            if (!upstreamChanged && !flipped.has(proxy.id)) continue
            // dnsEmptyTypes is deliberately NOT passed: startProxyEgress reads
            // it off each proxy, so changing the shared upstream cannot flatten
            // every outlet onto one override.
            const r = await ensureProxyEgress(cfg.paths.project, proxyPool.getProxyByIdWithAuth(proxy.id), {
              dnsUpstream,
            })
            egress.push({ proxy_id: proxy.id, ok: r.ok, error: r.ok ? null : r.error })
          }
          const sharedId = sharedEgressId('')
          const blockedEndpoints = new Set()
          for (const proxy of poolProxies) {
            if (proxy?.dns_disable_svcb_https !== true) continue
            const endpoint = socksEndpoint(proxy.host, proxy.port)
            if (endpoint) blockedEndpoints.add(endpoint)
          }
          const sharedReload = ctx.reloadSharedEgress || reloadSharedEgress
          const r = await sharedReload(cfg.paths.project, {
            nodeId: '',
            dnsUpstream,
            resolveDnsEmptyTypes: (members) => sharedDnsEmptyTypes(members, blockedEndpoints),
            ...(ctx.ensureSharedEgress ? { start: ctx.ensureSharedEgress } : {}),
          })
          if (!r?.skipped) {
            egress.push({ proxy_id: sharedId, ok: r.ok, error: r.ok ? null : r.error })
          }
        }
        if (body.ipv6_enabled != null && process.env.KIN_CRS_MOCK !== '1') {
          egress.push(...(await syncIpv6ProxyEgress(cfg.paths.project, proxyPool)))
        }
        return json(res, 200, panel.ok({ ...result.config, egress }))
      }
      // Must stay BELOW /proxies/config: `[^/]+` matches "config" too, and this
      // route shares its method, so ordering alone decides the winner. The
      // negative lookahead makes that dependency explicit rather than positional.
      if (req.method === 'PUT' && /^\/api\/panel\/proxies\/(?!config$)[^/]+$/.test(p)) {
        const id = p.split('/')[4]
        const body = await readBody(req, 64 * 1024)
        // Forward only the keys the caller actually sent — update() reads
        // presence, not value, to tell "leave alone" from "clear".
        const patch = {}
        for (const key of [
          'scheme',
          'host',
          'port',
          'username',
          'password',
          'label',
          'domain_forward',
          'dns_disable_svcb_https',
        ]) {
          if (Object.prototype.hasOwnProperty.call(body, key)) patch[key] = body[key]
        }
        const result = proxyPool.update(id, patch)
        if (!result.ok) {
          const status = result.error === 'proxy_not_found' ? 404 : 400
          const type = status === 404 ? 'not_found_error' : 'invalid_request_error'
          return json(res, status, { ok: false, error: { type, code: result.error, message: result.error } })
        }
        // Hostname mode, SOCKS upstream and the SVCB/HTTPS DNS override all
        // live inside kin-egress.
        // Domain-forward-only: restart the helper; slots keep the same bridge.
        // Same-id connection change: network name is unchanged so reload would
        // only docker restart — the helper must pick up the new proxy_url or
        // transparent traffic keeps the old exit.
        // DNS-override-only: the helper's egress.json changes, but worker.json
        // does not carry the field, so the bound slots below stay untouched.
        let egress = null
        if (
          (result.domain_forward_changed || result.dns_disable_svcb_https_changed || result.connection_changed) &&
          egressEnabled() &&
          process.env.KIN_CRS_MOCK !== '1' &&
          (result.proxy.bound_vm_ids || []).length
        ) {
          const restarted = await ensureProxyEgress(cfg.paths.project, proxyPool.getProxyByIdWithAuth(id))
          egress = { ok: !!restarted.ok, error: restarted.ok ? null : restarted.error || 'egress_restart_failed' }
        }
        // A label is display-only; reloading every bound worker for it would
        // pull live slots out of scheduling for nothing.
        if (!result.connection_changed) return json(res, 200, panel.ok({ proxy: result.proxy, workers: [], egress }))
        // The pool store is only one of three places the credentials live
        // (pool -> vms/<id>.json -> worker.json). Without this the edit looks
        // like it worked while every bound slot keeps dialing the old proxy.
        const workers = []
        for (const vmId of result.proxy.bound_vm_ids || []) {
          bindVmProxy(cfg.paths.project, vmId, proxyPool.getProxyByIdWithAuth(id))
          await syncCodexProxyIdentityAndKernel({
            cfg,
            routingConfig: ctx.routingConfig,
            proxyPool,
            vmId,
            proxyId: id,
            ops: ctx.codexKernelOps,
          })
          const vm = getVm(cfg.paths.project, vmId)
          if (vm?.status === 'running' && process.env.KIN_CRS_MOCK !== '1') {
            setScheduleHold(cfg.paths.project, vmId, HOLD_MAINTENANCE, { tag: 'proxy_edit_worker_reload' })
            const reloaded = await reloadSlotReady(getVm(cfg.paths.project, vmId), cfg.paths.project, {
              routing: ctx.routingConfig,
            })
            if (reloaded.ok) restoreSchedulableIfReady(vmId, { by: 'proxy_rebind' })
            // A slot that fails to reload does not fail the request: the store
            // is already updated, so report per-slot and let ops retry.
            workers.push({ vm_id: vmId, ok: !!reloaded.ok, error: reloaded.ok ? null : reloaded.error || null })
          } else {
            workers.push({ vm_id: vmId, ok: true, error: null })
          }
        }
        return json(res, 200, panel.ok({ proxy: result.proxy, workers, egress }))
      }
      // The one endpoint allowed to return proxy credentials. Mirrors
      // POST /api/panel/api-keys/:id/reveal: POST so it never lands in browser
      // history or a cache, no body, no confirmation step.
      if (req.method === 'POST' && /^\/api\/panel\/proxies\/[^/]+\/reveal$/.test(p)) {
        const id = p.split('/')[4]
        // Deliberately not getProxyForVm(): that one filters out disabled and
        // dead rows, which are the ones an operator most needs to read back.
        const full = proxyPool.getProxyByIdWithAuth(id)
        if (!full)
          return json(res, 404, {
            ok: false,
            error: { type: 'not_found_error', code: 'proxy_not_found', message: 'proxy not found' },
          })
        // URI only — no split username/password fields, so there is nothing for
        // a caller to render into the DOM piecemeal.
        return json(res, 200, { ok: true, id: full.id, uri: full.url })
      }
      if (req.method === 'POST' && /^\/api\/panel\/proxies\/[^/]+\/probe$/.test(p)) {
        const id = p.split('/')[4]
        const result = await proxyPool.probeById(id)
        if (result.probe?.scope === 'policy') {
          return json(res, 409, {
            ok: false,
            error: {
              code: result.probe.error,
              message: 'IPv6 已关闭，请在设置 → SOCKS5 开启 IPv6 代理出口',
            },
          })
        }
        if (!result.ok)
          return json(res, 404, {
            ok: false,
            error: { type: 'not_found_error', code: result.error, message: result.error },
          })
        return json(res, 200, panel.ok(result))
      }
      // api.anthropic.com reachability through one proxy. Informational: a failed
      // check is a normal 200 answer (`anthropic.ok === false`), never a proxy fault.
      if (req.method === 'POST' && /^\/api\/panel\/proxies\/[^/]+\/anthropic-probe$/.test(p)) {
        const id = p.split('/')[4]
        const result = await proxyPool.probeAnthropicById(id)
        if (!result.ok)
          return json(res, 404, {
            ok: false,
            error: { type: 'not_found_error', code: result.error, message: result.error },
          })
        if (result.anthropic?.scope === 'policy') {
          return json(res, 409, {
            ok: false,
            error: {
              code: result.anthropic.error,
              message: 'IPv6 已关闭，请在设置 → SOCKS5 开启 IPv6 代理出口',
            },
          })
        }
        return json(res, 200, panel.ok({ proxy: result.proxy, anthropic: result.anthropic }))
      }
      if (req.method === 'POST' && /^\/api\/panel\/proxies\/[^/]+\/geo$/.test(p)) {
        const id = p.split('/')[4]
        const body = await readBody(req, 8192).catch(() => ({}))
        const result = await proxyPool.detectGeo(id, { force: body?.force !== false })
        if (result.error === 'ipv6_disabled') {
          return json(res, 409, {
            ok: false,
            error: {
              code: result.error,
              message: 'IPv6 已关闭，请在设置 → SOCKS5 开启 IPv6 代理出口',
            },
          })
        }
        if (!result.ok && result.error === 'proxy_not_found') {
          return json(res, 404, {
            ok: false,
            error: { type: 'not_found_error', code: result.error, message: result.error },
          })
        }
        if (!result.ok) {
          return json(res, 502, {
            ok: false,
            error: {
              type: 'upstream_error',
              code: 'geo_lookup_failed',
              message: String(result.error || 'geo lookup failed').slice(0, 200),
              details: { proxy: result.proxy || null },
            },
          })
        }
        // A slot already bound to this proxy adopts the freshly learned zone.
        const timezones = []
        for (const vmId of result.proxy?.bound_vm_ids || []) {
          const synced = await syncVmTimezoneFromProxy(cfg.paths.project, proxyPool, vmId, {
            proxyId: id,
            detect: false,
          })
          await syncCodexProxyIdentityAndKernel({
            cfg,
            routingConfig: ctx.routingConfig,
            proxyPool,
            vmId,
            proxyId: id,
            ops: ctx.codexKernelOps,
          })
          timezones.push({ vm_id: vmId, applied: synced.applied, timezone: synced.timezone, reason: synced.reason })
        }
        return json(res, 200, panel.ok({ ...result, timezones }))
      }
      if (req.method === 'POST' && /^\/api\/panel\/proxies\/[^/]+\/enable$/.test(p)) {
        const id = p.split('/')[4]
        const result = proxyPool.setEnabled(id, true)
        if (!result.ok)
          return json(res, 404, {
            ok: false,
            error: { type: 'not_found_error', code: result.error, message: result.error },
          })
        // re-enable bound VM scheduling if any
        for (const vmId of result.proxy?.bound_vm_ids ||
          (result.proxy?.bound_vm_id ? [result.proxy.bound_vm_id] : [])) {
          // Only the hold this proxy put on the slot; 调度关 / 不可调度 stay.
          clearScheduleHold(cfg.paths.project, vmId, HOLD_PROXY, { tag: id })
        }
        return json(res, 200, panel.ok(result.proxy))
      }
      if (req.method === 'POST' && /^\/api\/panel\/proxies\/[^/]+\/disable$/.test(p)) {
        const id = p.split('/')[4]
        const result = proxyPool.setEnabled(id, false)
        if (!result.ok)
          return json(res, 404, {
            ok: false,
            error: { type: 'not_found_error', code: result.error, message: result.error },
          })
        return json(res, 200, panel.ok(result.proxy))
      }
      if (req.method === 'POST' && /^\/api\/panel\/proxies\/[^/]+\/bind$/.test(p)) {
        const id = p.split('/')[4]
        const body = await readBody(req, 64 * 1024)
        const vmId = body.vm_id
        if (!vmId)
          return json(res, 400, {
            ok: false,
            error: { type: 'invalid_request_error', code: 'missing_field', message: 'vm_id required', param: 'vm_id' },
          })
        const result = proxyPool.bind(id, vmId)
        if (!result.ok) {
          const message =
            result.error === 'proxy_bind_limit'
              ? `SOCKS5 最多绑定 ${result.max || 5} 台虚拟机`
              : result.error === 'local_proxy_node_mismatch'
                ? LOCAL_PROXY_MISMATCH_MESSAGE
                : result.error
          return json(res, 400, {
            ok: false,
            error: { type: 'invalid_request_error', code: result.error, message, details: result },
          })
        }
        bindVmProxy(cfg.paths.project, vmId, proxyPool.getProxyForVm(vmId))
        if (egressEnabled() && !isHostCodexSlot(getVm(cfg.paths.project, vmId))) {
          await ensureProxyEgress(
            cfg.paths.project,
            proxyPool.getProxyForVm(vmId) || proxyPool.getProxyByIdWithAuth(id),
          )
        }
        let worker = null
        // Runs before the reload so the worker starts with the exit node's zone.
        const timezone = await syncVmTimezoneFromProxy(cfg.paths.project, proxyPool, vmId, { proxyId: id })
        await syncCodexProxyIdentityAndKernel({
          cfg,
          routingConfig: ctx.routingConfig,
          proxyPool,
          vmId,
          proxyId: id,
          ops: ctx.codexKernelOps,
        })
        const vm = getVm(cfg.paths.project, vmId)
        let egress = null
        if (vm?.status === 'running' && process.env.KIN_CRS_MOCK !== '1') {
          setScheduleHold(cfg.paths.project, vmId, HOLD_MAINTENANCE, { tag: 'proxy_rebind_worker_reload' })
          worker = await reloadSlotReady(getVm(cfg.paths.project, vmId), cfg.paths.project, {
            routing: ctx.routingConfig,
          })
          egress = checkSlotEgress(vmId, id, { vm: getVm(cfg.paths.project, vmId) })
          if (egress.ok === false) {
            setScheduleHold(cfg.paths.project, vmId, HOLD_MAINTENANCE, { tag: REBIND_EGRESS_STALE_TAG })
          } else if (worker.ok) {
            restoreSchedulableIfReady(vmId, { by: 'proxy_rebind' })
          }
        } else {
          egress = checkSlotEgress(vmId, id, { vm })
        }
        return json(res, 200, panel.ok({ proxy: result.proxy, worker, timezone, egress }))
      }
      if (req.method === 'POST' && /^\/api\/panel\/proxies\/[^/]+\/unbind$/.test(p)) {
        const id = p.split('/')[4]
        const body = await readBody(req, 64 * 1024)
        const vmId = String(body.vm_id || '').trim()
        const snap =
          typeof proxyPool.getById === 'function'
            ? proxyPool.getById(id)
            : proxyPool.snapshot().proxies.find((proxy) => proxy.id === id)
        const targets = vmId
          ? [vmId]
          : snap?.bound_vm_ids?.length
            ? snap.bound_vm_ids
            : snap?.bound_vm_id
              ? [snap.bound_vm_id]
              : []
        const result = proxyPool.unbind(id, vmId || null)
        if (!result.ok)
          return json(res, 404, {
            ok: false,
            error: { type: 'not_found_error', code: result.error, message: result.error },
          })
        for (const unboundId of result.unbound_vm_ids || targets) {
          bindVmProxy(cfg.paths.project, unboundId, null)
          markUnschedulable(cfg.paths.project, unboundId, 'proxy_required')
        }
        if (
          egressEnabled() &&
          !(result.proxy?.bound_vm_ids || []).length &&
          (process.env.KIN_CRS_MOCK === '1' || !(await listSlotsOnEgress(id)).length)
        ) {
          teardownProxyEgress(cfg.paths.project, id)
        }
        return json(res, 200, panel.ok(result.proxy))
      }
      if (req.method === 'DELETE' && /^\/api\/panel\/proxies\/[^/]+$/.test(p)) {
        const id = p.split('/').pop()
        const stillAttached =
          egressEnabled() && process.env.KIN_CRS_MOCK !== '1'
            ? await listSlotsOnEgress(id, { vmIds: listVms(cfg.paths.project).map((v) => v.id) })
            : []
        if (stillAttached.length) {
          return json(res, 409, {
            ok: false,
            error: {
              type: 'invalid_request_error',
              code: 'proxy_still_in_use',
              message: `仍有运行中的槽位容器附着在该出口网络：${stillAttached.join('、')}。请先恢复或重启对应槽位切换到新出口后再删除。`,
              details: { vm_ids: stillAttached },
            },
          })
        }
        const snap =
          typeof proxyPool.getById === 'function'
            ? proxyPool.getById(id)
            : proxyPool.snapshot().proxies.find((proxy) => proxy.id === id)
        const targets = snap?.bound_vm_ids?.length ? snap.bound_vm_ids : snap?.bound_vm_id ? [snap.bound_vm_id] : []
        const result = proxyPool.remove(id)
        if (!result.ok)
          return json(res, 404, {
            ok: false,
            error: { type: 'not_found_error', code: result.error, message: result.error },
          })
        for (const unboundId of targets) {
          bindVmProxy(cfg.paths.project, unboundId, null)
          markUnschedulable(cfg.paths.project, unboundId, 'proxy_required')
        }
        if (egressEnabled()) teardownProxyEgress(cfg.paths.project, id)
        return json(res, 200, panel.ok(result.removed))
      }
      // Auto-allocate proxy for a VM
      if (req.method === 'POST' && /^\/api\/panel\/vms\/[^/]+\/allocate-proxy$/.test(p)) {
        const vmId = p.split('/')[4]
        const allocated = proxyPool.allocateForVm(vmId)
        if (!allocated)
          return json(res, 409, {
            ok: false,
            error: { type: 'api_error', code: 'no_free_proxy', message: 'No free SOCKS5 in pool' },
          })
        bindVmProxy(cfg.paths.project, vmId, proxyPool.getProxyForVm(vmId))
        if (egressEnabled() && !isHostCodexSlot(getVm(cfg.paths.project, vmId))) {
          await ensureProxyEgress(cfg.paths.project, proxyPool.getProxyForVm(vmId))
        }
        let worker = null
        const timezone = await syncVmTimezoneFromProxy(cfg.paths.project, proxyPool, vmId, {
          proxyId: allocated?.id || null,
        })
        await syncCodexProxyIdentityAndKernel({
          cfg,
          routingConfig: ctx.routingConfig,
          proxyPool,
          vmId,
          proxyId: allocated?.id || null,
          ops: ctx.codexKernelOps,
        })
        const vm = getVm(cfg.paths.project, vmId)
        let egress = null
        if (vm?.status === 'running' && process.env.KIN_CRS_MOCK !== '1') {
          setScheduleHold(cfg.paths.project, vmId, HOLD_MAINTENANCE, { tag: 'proxy_rebind_worker_reload' })
          worker = await reloadSlotReady(getVm(cfg.paths.project, vmId), cfg.paths.project, {
            routing: ctx.routingConfig,
          })
          egress = checkSlotEgress(vmId, allocated?.id || '', { vm: getVm(cfg.paths.project, vmId) })
          if (egress.ok === false) {
            setScheduleHold(cfg.paths.project, vmId, HOLD_MAINTENANCE, { tag: REBIND_EGRESS_STALE_TAG })
          } else if (worker.ok) {
            restoreSchedulableIfReady(vmId, { by: 'proxy_rebind' })
          }
        } else {
          egress = checkSlotEgress(vmId, allocated?.id || '', { vm })
        }
        return json(res, 200, panel.ok({ proxy: allocated, worker, timezone, egress }))
      }

      return json(res, 404, {
        ok: false,
        error: { type: 'not_found_error', code: 'not_found', message: 'panel route not found' },
      })
    }

    // ---- intercept rules admin ----
    if (p === '/admin/intercept/rules') {
      if (!(await requireAuthAsync(req, res))) return
      if (req.method === 'GET') {
        return json(res, 200, { rules: reloadRules() })
      }
      if (req.method === 'PUT') {
        const body = await readBody(req, 256 * 1024)
        const rules = Array.isArray(body) ? body : body.rules
        if (!Array.isArray(rules)) {
          return json(res, 400, { error: { message: 'rules must be array' } })
        }
        fs.writeFileSync(rulesFile(), JSON.stringify(rules, null, 2))
        cfg.intercept.rules = rules
        return json(res, 200, { ok: true, count: rules.length, rules })
      }
      if (req.method === 'DELETE') {
        fs.writeFileSync(rulesFile(), '[]')
        cfg.intercept.rules = []
        return json(res, 200, { ok: true, count: 0, rules: [] })
      }
    }

    if (req.method === 'GET' && p === '/admin/vm/oauth') {
      if (!(await requireAuthAsync(req, res))) return
      return json(res, 200, await oauthStatusWithWorker())
    }
    if (req.method === 'POST' && p === '/admin/vm/oauth/refresh') {
      if (!(await requireAuthAsync(req, res))) return
      const body = await readBody(req, 4096).catch(() => ({}))
      const id = String(body.vm_id || getActiveVmId(cfg.paths.project) || '').trim()
      const vmPath = path.join(cfg.paths.project, 'vms', `${id}.json`)
      if (!id || !fs.existsSync(vmPath)) {
        return json(res, 404, { ok: false, error: { code: 'vm_not_found', message: 'VM not found' } })
      }
      const data = await refreshWorkerCredentialForVm({
        vmId: id,
        vmPath,
        homeDir: path.join(cfg.paths.project, 'vms', id, 'cli-home'),
        vm: getVm(cfg.paths.project, id),
        force: true,
      })
      return json(res, data.ok ? 200 : 502, data)
    }

    // Claude CLI inference/update was removed; workers are built and deployed separately.
    if (req.method === 'GET' && p === '/admin/vm/claude-code/version') {
      if (!(await requireAuthAsync(req, res))) return
      return json(res, 410, {
        error: { code: 'claude_cli_removed', message: 'Claude CLI runtime was replaced by the Go slot worker' },
      })
    }
    if (req.method === 'POST' && p === '/admin/vm/claude-code/update') {
      if (!(await requireAuthAsync(req, res))) return
      return json(res, 410, {
        error: { code: 'claude_cli_removed', message: 'Build and roll out the Go slot worker instead' },
      })
    }

    return false
  }

  return async function handlePanel(req, res, url) {
    // Routes push releases for in-process reservations; they run however the route ends.
    const cleanups = []
    let out
    try {
      out = await handlePanelInner(req, res, url, cleanups)
    } finally {
      for (const release of cleanups) release()
    }
    const status = res?.[PANEL_STATUS_SYM] ?? res?.statusCode ?? 200
    if (out !== false && status < 400) {
      invalidateCachesForPanelMutation(req.method, url.pathname)
      if (shouldSyncSchedulerOnMutation(req.method, url.pathname)) {
        notifySchedulerConfigChanged(`${req.method}:${url.pathname}`)
      }
    }
    return out
  }
}

async function readSeedSettings(projectRoot, vm) {
  const host = slotHost(vm)
  const result = {
    settings_json: null,
    claude_setting: null,
    kin_seed: null,
    cli_home: null,
    seed_files: {
      ok: false,
      source: host.kind,
      files: { settings_json: 'error', claude_setting: 'error', kin_seed: 'error' },
    },
  }
  try {
    const observed = await host.seedFiles(vm, path.join(projectRoot, 'vms', vm.id))
    result.cli_home = observed.cli_home
    let failed = false
    for (const [key, name] of [
      ['settings_json', 'settings.json'],
      ['claude_setting', 'claude.setting'],
      ['kin_seed', 'kin-seed.json'],
    ]) {
      const text = observed.files[name]
      if (text === null) {
        result.seed_files.files[key] = 'missing'
        continue
      }
      try {
        const value = key === 'claude_setting' ? text.replace(/\r\n?/g, '\n').replace(/\n+$/g, '') : JSON.parse(text)
        if (key !== 'claude_setting' && (!value || typeof value !== 'object' || Array.isArray(value)))
          throw new Error('seed_file_invalid')
        result[key] = value
        result.seed_files.files[key] = 'present'
      } catch {
        failed = true
      }
    }
    result.seed_files.ok = !failed
    if (failed) result.seed_files.error = 'seed_file_invalid'
  } catch {
    result.seed_files.error = 'seed_files_unavailable'
  }
  return result
}

function mayRunLiveCragSlot(vm, routing = {}) {
  return (
    !isCodexVm(vm) &&
    !slotHost(vm).native &&
    String(vm?.status || '').toLowerCase() !== 'stopped' &&
    resolveKernelDataplane(vm, routing) === 'crag'
  )
}

async function readCragTelemetryRuntime(projectRoot, vm, routing = {}, { health = rustKernelHealth } = {}) {
  if (!/^[A-Za-z0-9][A-Za-z0-9_-]{0,80}$/.test(String(vm?.id || ''))) return null
  if (!mayRunLiveCragSlot(vm, routing)) return null
  try {
    const observed = await health(slotExec(projectRoot, vm), { timeoutMs: 2500 })
    if (observed?.ok !== true) return null
    return sanitizeCragTelemetryStatus(observed.telemetry)
  } catch {
    return null
  }
}

async function readTelemetryUploadLogWithStatus(
  projectRoot,
  vm,
  routing = {},
  { fetchKernelLog = fetchCragTelemetryLog, health = rustKernelHealth, readAudit = readCragTelemetryAudit } = {},
) {
  if (!/^[A-Za-z0-9][A-Za-z0-9_-]{0,80}$/.test(String(vm?.id || ''))) return { entries: [], status: null }
  const exec = slotExec(projectRoot, vm)
  let text = null
  if (mayRunLiveCragSlot(vm, routing)) {
    try {
      const live = await fetchKernelLog(exec, 2500)
      if (live?.ok && Array.isArray(live.entries)) {
        const entries = live.entries.slice(-40).filter((line) => typeof line === 'string' && line.length > 0)
        return {
          entries,
          status: sanitizeCragTelemetryStatus(live.status),
        }
      }
    } catch {}
    try {
      const observed = await health(exec, { timeoutMs: 2500 })
      if (supportsCragTelemetryAudit(observed)) {
        text = await readAudit(exec, 2500)
      }
    } catch {}
  }
  if (text == null) {
    text = await slotHost(vm).telemetryLog(vm, path.join(projectRoot, 'vms', vm.id))
  }
  const entries = String(text)
    .split(/\r?\n/)
    .filter(Boolean)
    .slice(-40)
    .flatMap((line) => {
      try {
        const record = JSON.parse(line)
        if (
          typeof record?.at !== 'string' ||
          typeof record?.ok !== 'boolean' ||
          !Number.isSafeInteger(record?.events) ||
          record.events < 0
        )
          return []
        const source =
          typeof record.source === 'string' && /^[a-z][a-z0-9_-]{0,31}$/.test(record.source) ? record.source : null
        return [
          JSON.stringify({
            at: record.at,
            ok: record.ok,
            events: record.events,
            error:
              typeof record.error === 'string' && /^[a-z][a-z0-9_]{0,63}$/.test(record.error) ? record.error : null,
            ...(source ? { source } : {}),
          }),
        ]
      } catch {
        return []
      }
    })
  return { entries, status: null }
}

export async function readTelemetryUploadLog(projectRoot, vm, routing = {}, opts = {}) {
  const { entries } = await readTelemetryUploadLogWithStatus(projectRoot, vm, routing, opts)
  return entries
}
