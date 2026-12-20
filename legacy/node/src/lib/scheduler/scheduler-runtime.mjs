/**
 * Unified Node.js control-plane runtime facade for the Rust `kin-scheduler`
 * sidecar (PR-6 / M3 — single scheduling authority, zero Node fallback).
 *
 * Responsibilities:
 * - Owns the singleton `SchedulerClient` lifecycle (start, bootstrap, standby/leader
 *   role transitions on SIGUSR1/SIGUSR2, 30s lease heartbeats, graceful shutdown).
 * - Compiles the authoritative `ConfigSnapshot` from SQLite/PG (`scheduler_pools`,
 *   `scheduler_pool_members`, trusted JEV downgrade pools, global prompt policy),
 *   VM inventory (`claude_vm` / `codex_vm`), Gemini environments (`gemini_env`),
 *   API endpoints (`api_endpoint`), plus synthesized virtual default pools for
 *   seamless `legacy_scope` / master-key migration.
 * - Pushes high-frequency `/internal/v1/nodes/telemetry` batches (2s health, quota,
 *   active_hours, host_memory_pressure, proxy_ready, crag_license_ok, blue/green
 *   handover `external_in_flight`) without bumping `config_version`.
 * - Runs the Leader-only 1s `/internal/v1/persistence/drain` loop and final
 *   synchronous shutdown drain into `SchedulerPoolsRepo` (`KIN_STANDBY=1` strictly
 *   forbids drain until promoted via `promoteToLeader()`).
 * - Exposes ergonomic scheduling and admin methods (`acquireNode`, `switchNode`,
 *   `commitLease`, `releaseLease`, `explainDispatch`, `unrestNode`, `querySticky`,
 *   `deleteSticky`, `subscribeEvents`, `syncConfigNow`, `pushTelemetryNow`).
 */
import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { codexWindowOverride } from '../pool/openai-quota-policy.mjs'
import { keyAllowsModel, parseKeyAllowedModels } from '../admin/key-models.mjs'
import {
  applyVmPool,
  keyAllowsEndpoint,
  keyAllowsGeminiEnv,
  keyAllowsVm,
  keyTierPolicyFromRecord,
  normalizeGroupType,
} from '../admin/key-scope.mjs'
import {
  PLATFORM_SCOPE,
  endpointOwnerId,
  normalizeOwnerId,
  ownerScopeFromApiKey,
  vmOwnerId,
} from '../admin/resource-owner.mjs'
import { HOST_PRESSURE_CRITICAL, hostMemoryLevelForVm } from '../cluster/host-memory-pressure.mjs'
import { getCacheRuntime, registerLocalCacheClearer } from '../cache/index.mjs'
import { SchedulerSnapshotCache } from '../cache/scheduler-cache.mjs'
import { getDb, getPgPool, isDbOpen, withTransaction } from '../db/database.mjs'
import { listAllSnapshotsAsync, listAllVmsAsync } from '../db/repos/account-runtime-repo.mjs'
import { CodexRuntimeRepo, listAllCodexRuntimeAsync } from '../db/repos/codex-runtime-repo.mjs'
import {
  SchedulerPoolsRepo,
  defaultSystemPromptModeForProvider,
  deleteStickyBindingsPgAsync,
  listActiveNodePenaltiesPgAsync,
  listCredentialHealthStatesPgAsync,
  listLiveStickyBindingsPgAsync,
  listSchedulerPoolsPgAsync,
  normalizeProviderScope,
} from '../db/repos/scheduler-pools-repo.mjs'
import { getActiveCodexRuntimeStore, mergeCodexRuntimeIntoVm } from '../pool/codex-runtime-store.mjs'
import { SettingsRepo } from '../db/repos/settings-repo.mjs'
import { geminiSharedWindowQuotas } from '../gemini/quota-admission.mjs'
import {
  geminiEnvModelAllowlists,
  indexAccountModelCatalog,
  quotaGroupForModel,
  resolveGeminiModelAlias,
  resolveUpstreamModel,
  stripAntigravityPrefix,
} from '../gemini/model-catalog.mjs'
import { normalizeGeminiPoolStrategy, normalizeGeminiRouting } from '../gemini/routing-config.mjs'
import {
  DEFAULT_GEMINI_WEIGHT,
  geminiAccountBlockingErrorReason,
  isTransientUnschedulableReason,
} from '../gemini/slot-prefs.mjs'
import {
  getGeminiPolicyAliasMap,
  isGeminiSeriesId,
  resolveGeminiDefaultEffort,
} from '../protocol/gemini-model-policy.mjs'
import { normalizeCodexPoolStrategy } from '../protocol/codex-route.mjs'
import { canonicalPersonaCompat, personaPresetFromLegacyMode } from '../identity/persona-template.mjs'
import { normalizeUnifiedPreset } from '../identity/system-prompt-spec.mjs'
import { zonedParts } from '../core/timezone.mjs'
import { activeHoursOf, activeHoursZoneOf, evaluateActiveHours } from '../pool/active-hours.mjs'
import { isQuotaParkReason, readVmTempPark } from '../oauth/oauth-credentials.mjs'
import { buildApiEndpointTelemetryUpdate, endpointMatchesModel, stripPrefix } from '../pool/api-scheduler.mjs'
import { isLeftoverQuotaScheduleOff, isQuotaWindowReason } from '../pool/availability.mjs'
import {
  normalizeDailySessionGate,
  resolveAccountSessionKey,
  resolveAnthropicSessionTier,
  shouldGateSchedulerLease,
} from '../pool/daily-session-gate.mjs'
import { normalizeOpenAIQuotaPolicy } from '../pool/openai-quota-policy.mjs'
import { criticalBandOf, gateOvershootOf } from '../pool/quota-gate.mjs'
import { guardLargeColdEnabled, largeColdThresholdOf, resolveRequestRisk } from '../pool/quota-request-risk.mjs'
import { normalizeTiers } from '../pool/quota-tiers.mjs'
import { headerHardBlocked, listQuotaFromHeaders, parseResetMs } from '../pool/quota-window.mjs'
import { codexScheduleLevel } from '../pool/codex-slot-pool.mjs'
import { resolveCredentialScheduleLevel, resolveVmWeeklyResetAt } from '../pool/credential-weight.mjs'
import {
  fableRequiresMaxEnabled,
  modelMatchesAllowlist,
  resolveSlotTier,
  slotAllowsModel,
} from '../pool/slot-model-gate.mjs'
import { isConcurrencyPinned } from '../pool/tier-limits.mjs'
import { FABLE_FAMILY_KEY, isFableModel, modelCooldownKeys, normalizeModelKey } from '../pool/upstream-error-policy.mjs'
import { vmQuotaOverrideOf } from '../pool/vm-quota-override.mjs'
import { weeklySplitConfig } from '../pool/weekly-split.mjs'
import { peekRustHealth } from '../transport/kernel-router.mjs'
import {
  DEFAULT_DRAIN_INTERVAL_MS,
  SchedulerApiError,
  SchedulerUnavailableError,
  createSchedulerClient,
} from '../transport/scheduler-client.mjs'
import { isCragDebian13Kernel, isCustomKvmMode, isCustomOsSlot } from '../vm/custom-os-runtime.mjs'
import { isLocalEgressProxy } from '../vm/egress.mjs'
import { proxyBlockedReason } from '../vm/proxy-policy.mjs'
import { isKvmRuntime } from '../vm/runtime-kind.mjs'
import { effectiveSlotCount, isHeadlessBridgeSlot } from '../vm/slot-capacity.mjs'
import { activeCragManifestForSlot, resolveKernelDataplane, resolveSessionSlots } from '../vm/slot-engine.mjs'
import { isCodexVm } from '../vm/vm-kind.mjs'
import { getVm, listVms } from '../vm/vm-registry.mjs'
import { readWorkerEgressMode, readWorkerProxyEndpoint } from '../vm/vm-runtime.mjs'
import { kernelFaults, rustKernelBusy } from '../transport/rust-kernel-client.mjs'
import {
  MODEL_GATE_REASONS,
  MODEL_WAIT_REASONS,
  accountIdOf,
  extractKernelMaxConcurrency,
  normalizePoolStrategy,
  quotaGuardConfigOf,
} from '../pool/pool-scheduler.mjs'
import { claudeNodeGate } from './node-gates.mjs'

export { SchedulerApiError, SchedulerUnavailableError }

export const PLATFORM_OWNER_SENTINEL = '__platform__'

export const VIRTUAL_POOL_IDS = Object.freeze({
  claude: '__virtual_claude__',
  codex: '__virtual_codex__',
  gemini: '__virtual_gemini__',
  api: '__virtual_api__',
  all: '__virtual_all__',
})

const RESET_WATERMARKS_SETTING_KEY = 'scheduler_sticky_reset_watermarks'
const RESET_WATERMARKS_TTL_MS = 7 * 24 * 60 * 60 * 1000
const RESET_WATERMARKS_MAX_ENTRIES = 4096

function normalizeWatermarkList(raw, now = Date.now()) {
  const list = Array.isArray(raw) ? raw : []
  const out = []
  for (const item of list) {
    if (!item || typeof item !== 'object') continue
    const scope_key = String(item.scope_key || '').trim()
    const reset_generation = Number(item.reset_generation) || 0
    const updated_at_ms = Number(item.updated_at_ms) || now
    if (!scope_key || reset_generation <= 0) continue
    if (now - updated_at_ms > RESET_WATERMARKS_TTL_MS) continue
    out.push({ scope_key, reset_generation, updated_at_ms })
  }
  return out
}

function mergeResetWatermarks(existing, incoming, now = Date.now()) {
  const byKey = new Map()
  for (const item of [...normalizeWatermarkList(existing, now), ...normalizeWatermarkList(incoming, now)]) {
    const prev = byKey.get(item.scope_key)
    if (!prev) {
      byKey.set(item.scope_key, item)
    } else {
      byKey.set(item.scope_key, {
        scope_key: item.scope_key,
        reset_generation: Math.max(prev.reset_generation, item.reset_generation),
        updated_at_ms: Math.max(prev.updated_at_ms, item.updated_at_ms),
      })
    }
  }
  const merged = [...byKey.values()]
  merged.sort((a, b) => b.updated_at_ms - a.updated_at_ms)
  return merged.slice(0, RESET_WATERMARKS_MAX_ENTRIES)
}

function loadResetWatermarksSqlite(db, now = Date.now()) {
  if (!db) return []
  try {
    const raw = new SettingsRepo(db).get(RESET_WATERMARKS_SETTING_KEY, [])
    return mergeResetWatermarks([], raw, now)
  } catch {
    return []
  }
}

function saveResetWatermarksSqlite(db, incoming, now = Date.now()) {
  if (!db || !Array.isArray(incoming) || incoming.length === 0) return []
  const repo = new SettingsRepo(db)
  const existing = repo.get(RESET_WATERMARKS_SETTING_KEY, [])
  const merged = mergeResetWatermarks(existing, incoming, now)
  repo.set(RESET_WATERMARKS_SETTING_KEY, merged)
  return merged
}

async function loadResetWatermarksPgAsync(executor, now = Date.now()) {
  if (!executor || typeof executor.query !== 'function') return []
  try {
    const res = await executor.query('SELECT value FROM settings WHERE key = $1', [RESET_WATERMARKS_SETTING_KEY])
    const raw = res?.rows?.[0]?.value
    if (raw == null) return []
    const parsed = typeof raw === 'string' ? JSON.parse(raw) : raw
    return mergeResetWatermarks([], parsed, now)
  } catch {
    return []
  }
}

async function saveResetWatermarksPgAsync(executor, incoming, now = Date.now()) {
  if (!executor || typeof executor.query !== 'function' || !Array.isArray(incoming) || incoming.length === 0) return []
  const existing = await loadResetWatermarksPgAsync(executor, now)
  const merged = mergeResetWatermarks(existing, incoming, now)
  await executor.query(
    `INSERT INTO settings (key, value, updated_at)
     VALUES ($1, $2, $3)
     ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at`,
    [RESET_WATERMARKS_SETTING_KEY, JSON.stringify(merged), new Date(now).toISOString()],
  )
  return merged
}

export const DEFAULT_TELEMETRY_INTERVAL_MS = 2_000
export const DEFAULT_TELEMETRY_FULL_HEARTBEAT_MS = 45_000
export const DEFAULT_AUTO_TIER_CHECK_INTERVAL_MS = 30_000
// syncConfig 失败（超时等）后的自愈重试间隔：10s 起翻倍，封顶 60s，避免调度器持续不可用时每个遥测 tick 都整包重建快照。
const CONFIG_SYNC_RETRY_MIN_MS = 10_000
const CONFIG_SYNC_RETRY_MAX_MS = 60_000
const PERMANENT_PENALTY_THRESHOLD_MS = 8e15
const DEFAULT_AUX_CACHE_TTL_MS = 10_000
const DEFAULT_GEMINI_ENVS_TTL_MS = 5_000
const AUX_CACHE_PREFIX = 'sched:aux:'
const AUX_ENDPOINTS_KEY = `${AUX_CACHE_PREFIX}api_endpoints`
const AUX_GEMINI_OWNERS_KEY = `${AUX_CACHE_PREFIX}gemini_owners`

/**
 * Mirror of Rust `DataplanePlatforms::parse_env` (`gateway-bin/src/config.rs`):
 * resolves which node platforms have dynamic quota/busy state owned by the
 * embedded Rust dataplane so Node's control-plane telemetry omits those fields.
 */
function isEmbeddedRustGateway(env = process.env) {
  return String(env?.KIN_GATEWAY_EMBEDDED || '').trim() === '1'
}

/**
 * `KIN_SCHEDULER_TOPOLOGY_OWNER=rust` (set by `kin-gateway` on the hosted Node child): the gateway
 * compiles and pushes the authoritative `ConfigSnapshot`, the 2s/45s control-plane telemetry and
 * owns every `scheduler_*` table write. Node then never bootstraps, syncs config, pushes its own
 * telemetry batches or drains persistence; read/admin UDS calls (`live`, `explain`, `sticky`,
 * `admin/unrest`, `health/*`, `events`) keep working. Default `node` keeps the legacy owner.
 */
export function isRustSchedulerTopologyOwner(env = process.env) {
  return (
    String(env?.KIN_SCHEDULER_TOPOLOGY_OWNER || '')
      .trim()
      .toLowerCase() === 'rust'
  )
}

/** Scheduler state (`scheduler_*` tables, drain) is owned by the Rust gateway process. */
function rustOwnsSchedulerState(env = process.env) {
  return isEmbeddedRustGateway(env) || isRustSchedulerTopologyOwner(env)
}

const CREDENTIAL_HEALTH_PLATFORMS = Object.freeze(['claude', 'codex', 'gemini'])
const CREDENTIAL_HEALTH_MODES = new Set(['off', 'shadow', 'enforce'])

export function normalizeCredentialHealthPolicy(routing = {}) {
  const raw =
    routing?.credential_health && typeof routing.credential_health === 'object' ? routing.credential_health : {}
  const norm = (val) => {
    const s = String(val || '')
      .trim()
      .toLowerCase()
    return CREDENTIAL_HEALTH_MODES.has(s) ? s : 'enforce'
  }
  return {
    claude: norm(raw.claude),
    codex: norm(raw.codex),
    gemini: norm(raw.gemini),
  }
}

export function validateCredentialHealthRoutingPatch(body = {}) {
  if (!body || typeof body !== 'object' || !Object.hasOwn(body, 'credential_health')) return
  const patch = body.credential_health
  if (!patch || typeof patch !== 'object' || Array.isArray(patch)) {
    throw Object.assign(new TypeError('credential_health must be an object'), {
      code: 'invalid_credential_health',
      status: 400,
    })
  }
  for (const [key, value] of Object.entries(patch)) {
    if (!CREDENTIAL_HEALTH_PLATFORMS.includes(key)) {
      throw Object.assign(new TypeError(`Unsupported credential_health platform: ${key}`), {
        code: 'invalid_credential_health',
        status: 400,
      })
    }
    if (typeof value !== 'string' || !CREDENTIAL_HEALTH_MODES.has(value.trim().toLowerCase())) {
      throw Object.assign(new TypeError(`credential_health.${key} must be one of off, shadow, enforce`), {
        code: 'invalid_credential_health',
        status: 400,
      })
    }
  }
}

export function resolveRustDataplaneOwnedPlatforms(env = process.env) {
  const off = { anthropic: false, codex: false, gemini: false, api: false }
  if (!isEmbeddedRustGateway(env)) return off
  const platformsRaw = String(env?.KIN_RUST_DATAPLANE_PLATFORMS || '')
    .trim()
    .toLowerCase()
  if (platformsRaw) {
    if (platformsRaw === 'off' || platformsRaw === 'none' || platformsRaw === '0' || platformsRaw === 'false') {
      return off
    }
    if (platformsRaw === 'all' || platformsRaw === '*') {
      return { anthropic: true, codex: true, gemini: true, api: true }
    }
    const out = { ...off }
    for (const tok of platformsRaw.split(',')) {
      switch (tok.trim()) {
        case 'all':
        case '*':
          return { anthropic: true, codex: true, gemini: true, api: true }
        case 'anthropic':
        case 'claude':
        case 'cc':
          out.anthropic = true
          break
        case 'codex':
        case 'openai':
          out.codex = true
          break
        case 'gemini':
        case 'google':
          out.gemini = true
          break
        case 'api':
        case 'api_direct':
        case 'direct':
          out.api = true
          break
        default:
          break
      }
    }
    return out
  }
  const mode = String(env?.KIN_RUST_DATAPLANE_MODE || '')
    .trim()
    .toLowerCase()
  if (mode === 'all' || mode === '*') {
    return { anthropic: true, codex: true, gemini: true, api: true }
  }
  if (mode === 'anthropic') {
    return { anthropic: true, codex: false, gemini: false, api: true }
  }
  return off
}

const VIRTUAL_POOL_SET = new Set(Object.values(VIRTUAL_POOL_IDS))

export function scopeSchedulerRequestId(rawRequestId, scope = {}) {
  const raw = String(rawRequestId || '').trim() || crypto.randomUUID()
  const apiScope = scope.api_key_scope || {}
  const sortedUnique = (arr) =>
    Array.isArray(arr) ? [...new Set(arr.map((v) => String(v || '').trim()).filter(Boolean))].sort() : []
  const canonicalScope = JSON.stringify({
    api_key_id: String(apiScope.api_key_id || ''),
    pool_binding_mode: String(apiScope.pool_binding_mode || ''),
    owner_id: apiScope.owner_id ?? null,
    strict_tenant_only: Boolean(apiScope.strict_tenant_only),
    origin_pool_id: String(scope.origin_pool_id || ''),
    jev_downgrade_pool_id: scope.jev_downgrade_pool_id ?? null,
    default_pool_id: apiScope.default_pool_id ?? null,
    allowed_pool_ids: sortedUnique(apiScope.allowed_pool_ids),
    allowed_models: sortedUnique(apiScope.allowed_models),
    allowed_node_keys: sortedUnique(apiScope.allowed_node_keys),
    model: String(scope.model || ''),
    model_family: String(scope.model_family || ''),
    protocol: String(scope.protocol || ''),
    pin_node_key: scope.pin_node_key ?? null,
    is_admin_diagnostic: Boolean(scope.is_admin_diagnostic),
  })
  const scopeHash = crypto.createHash('sha256').update(canonicalScope).digest('hex').slice(0, 24)
  const prefix = `sr_${scopeHash}_`
  // Idempotent when the same scoped request_id is forwarded into switchNode under the exact same scope.
  if (raw.startsWith(prefix) && raw.length === prefix.length + 24) {
    return raw
  }
  const idHash = crypto.createHash('sha256').update(raw).digest('hex').slice(0, 24)
  return `${prefix}${idHash}`
}

export function isVirtualPoolId(poolId) {
  return VIRTUAL_POOL_SET.has(String(poolId || ''))
}

export function formatNodeKey(nodeType, nodeId) {
  const t = String(nodeType || '').trim()
  const id = String(nodeId || '').trim()
  if (!t || !id) return ''
  return `${t}:${id}`
}

export function parseNodeKey(nodeKey) {
  const raw = String(nodeKey || '').trim()
  const idx = raw.indexOf(':')
  if (idx <= 0 || idx === raw.length - 1) return null
  return {
    node_type: raw.slice(0, idx).trim(),
    node_id: raw.slice(idx + 1).trim(),
  }
}

export function inferModelFamily(model, protocol = '') {
  const m = String(model || '')
    .trim()
    .toLowerCase()
    .replace(/^models\//, '')
  if (m) {
    if (m.startsWith('ag-claude-') || m.startsWith('antigravity-claude-')) return 'other'
    if (m.startsWith('anti-claude-') || m.startsWith('ag-')) return 'gemini'
    if (m.startsWith('claude')) return 'claude'
    if (m.startsWith('gemini') || m.startsWith('imagen') || m.startsWith('veo') || m.startsWith('gemma')) {
      return 'gemini'
    }
    if (m.startsWith('gpt-') || m.startsWith('chatgpt-') || m.startsWith('codex') || /^o[134](?:-|$)/.test(m)) {
      return 'openai'
    }
  }
  const p = String(protocol || '')
    .trim()
    .toLowerCase()
  if (p.startsWith('anthropic') || p.startsWith('claude') || p === 'messages') return 'claude'
  if (
    p.startsWith('openai') ||
    p.startsWith('codex') ||
    p === 'responses' ||
    p === 'chat' ||
    p === 'images' ||
    p === 'search'
  ) {
    return 'openai'
  }
  if (p.startsWith('google') || p.startsWith('gemini')) return 'gemini'
  return 'other'
}

export function resolveVirtualPoolId({ modelFamily = null, nodeTypes = null, provider = null } = {}) {
  const types = Array.isArray(nodeTypes) ? nodeTypes.filter(Boolean) : []
  if (types.length === 1) {
    if (types[0] === 'claude_vm') return VIRTUAL_POOL_IDS.claude
    if (types[0] === 'codex_vm') return VIRTUAL_POOL_IDS.codex
    if (types[0] === 'gemini_env') return VIRTUAL_POOL_IDS.gemini
    if (types[0] === 'api_endpoint') return VIRTUAL_POOL_IDS.api
  }
  const prov = String(provider || '')
    .trim()
    .toLowerCase()
  if (prov === 'anthropic' || prov === 'claude') return VIRTUAL_POOL_IDS.claude
  if (prov === 'openai' || prov === 'codex') return VIRTUAL_POOL_IDS.codex
  if (prov === 'google' || prov === 'gemini') return VIRTUAL_POOL_IDS.gemini
  if (prov === 'api' || prov === 'api_custom') return VIRTUAL_POOL_IDS.api

  if (modelFamily === 'claude') return VIRTUAL_POOL_IDS.claude
  if (modelFamily === 'openai') return VIRTUAL_POOL_IDS.codex
  if (modelFamily === 'gemini') return VIRTUAL_POOL_IDS.gemini
  return VIRTUAL_POOL_IDS.all
}

export const VALID_SCHEDULER_ERROR_CLASSES = Object.freeze(
  new Set([
    'rate_limit429',
    'overloaded529',
    'kernel_busy',
    'quota_exhausted',
    'auth_error',
    'server5xx',
    'client4xx',
    'context_too_long',
    'request_protocol',
    'jev_blocked',
    'refusal',
    'permanent_ban',
    'transport',
    'timeout',
    'unknown',
  ]),
)

const SCHEDULER_ERROR_CLASS_ALIASES = Object.freeze({
  rate_limit_429: 'rate_limit429',
  overloaded_529: 'overloaded529',
})

export function normalizeSchedulerErrorClass(rawErrorClass, fallback = null) {
  const trimmed = typeof rawErrorClass === 'string' ? rawErrorClass.trim().toLowerCase() : ''
  if (trimmed) {
    if (VALID_SCHEDULER_ERROR_CLASSES.has(trimmed)) return trimmed
    if (Object.hasOwn(SCHEDULER_ERROR_CLASS_ALIASES, trimmed)) {
      return SCHEDULER_ERROR_CLASS_ALIASES[trimmed]
    }
  }
  if (!fallback) return trimmed ? classifyErrorClass({ errorCode: trimmed }) : undefined
  return classifyErrorClass({
    ...fallback,
    errorCode: fallback.errorCode || trimmed,
  })
}

export function vmProxyReady(vm, proxyPool, blockedProxy = proxyBlockedReason(vm?.proxy)) {
  if (blockedProxy) return false
  if (!proxyPool) return true
  const proxyId = vm?.proxy?.id || vm?.proxy_id
  let hit = null
  if (proxyId && typeof proxyPool.getById === 'function') {
    hit = proxyPool.getById(proxyId)
  }
  if (!hit && vm?.id && typeof proxyPool.findByVmId === 'function') {
    hit = proxyPool.findByVmId(vm.id)
  }
  if (!hit) return true
  if (hit.blocked_reason) return false
  if (isLocalEgressProxy(hit)) return hit.enabled !== false
  // Keep a single transient 'fail' eligible so boot_grace_min and max_failures stay authoritative.
  return hit.enabled !== false && hit.status !== 'dead'
}

/**
 * Resolve a credential-free egress exit identifier for shared-IP `poison_tracker`.
 * Prefers managed `proxy_id`; falls back to O(1) `proxyPool.findByVmId(vm.id)` or
 * normalized `scheme://host:port` with any `userinfo@`, path, query, and fragment stripped.
 */
export function resolveExitId({ vm = null, proxy = null, proxyPool = null, proxyUrl = null } = {}) {
  const p = proxy || vm?.proxy || null
  const directId = p?.id ?? vm?.proxy_id ?? null
  if (typeof directId === 'string' && directId.trim()) return directId.trim()
  if (vm?.id && typeof proxyPool?.findByVmId === 'function') {
    const hit = proxyPool.findByVmId(vm.id)
    if (typeof hit?.id === 'string' && hit.id.trim()) return hit.id.trim()
  }
  const host = typeof p?.host === 'string' ? p.host.trim() : ''
  const port = Number(p?.port)
  if (host && Number.isInteger(port) && port > 0 && port <= 65535) {
    const scheme = String(p?.protocol || p?.scheme || 'socks5')
      .trim()
      .toLowerCase()
    const fmtHost = host.includes(':') && !host.startsWith('[') ? `[${host}]` : host
    return `${scheme}://${fmtHost.toLowerCase()}:${port}`
  }
  const rawUrl =
    (typeof proxyUrl === 'string' && proxyUrl.trim()) ||
    (typeof p?.url === 'string' && p.url.trim()) ||
    (typeof p?.raw === 'string' && p.raw.trim()) ||
    ''
  if (!rawUrl) return null
  const sep = rawUrl.indexOf('://')
  const scheme = sep >= 0 ? rawUrl.slice(0, sep).trim().toLowerCase() : 'socks5'
  const rest = sep >= 0 ? rawUrl.slice(sep + 3) : rawUrl
  const authority = rest.split(/[/?#]/, 1)[0].trim()
  const atIdx = authority.lastIndexOf('@')
  const hostPort = (atIdx >= 0 ? authority.slice(atIdx + 1) : authority).trim()
  return hostPort ? `${scheme}://${hostPort.toLowerCase()}` : null
}

export function classifyErrorClass({
  status = 0,
  errorCode = '',
  reason = '',
  scope = '',
  upstreamType = '',
  isTimeout = false,
  isTransport = false,
} = {}) {
  const st = Number(status) || 0
  const sig = `${errorCode || ''} ${reason || ''} ${upstreamType || ''}`.toLowerCase()
  const normScope = String(scope || '')
    .trim()
    .toLowerCase()
  if (isTimeout || st === 504 || st === 408 || /timeout|timed_out/.test(sig)) return 'timeout'
  if (
    isTransport ||
    normScope === 'proxy' ||
    /econnrefused|econnreset|epipe|enotfound|etimedout|socket|transport|network|fetch failed|proxy_or_edge_forbidden|proxy_edge_403|proxy_transport_failure/.test(
      sig,
    )
  ) {
    return 'transport'
  }
  if (
    /permanent_ban|account_banned|organization_disabled|oauth_revoked|invalid_grant|token_revoked|account_ineligible|account_suspended|account_tos_disabled|tos_violation/.test(
      sig,
    )
  ) {
    return 'permanent_ban'
  }
  if (/jev_block|jev_intercept|intercept_block/.test(sig)) return 'jev_blocked'
  if (/refusal/.test(sig)) return 'refusal'
  if (/context_length|context_too_long|prompt_too_long|too_many_tokens/.test(sig)) return 'context_too_long'
  if (sig.includes('runtime_queue_full')) return 'kernel_busy'
  // CRAG host admission answers before dispatch (an entitlement republish holding the host lock, or the host
  // subscription's running slots being full). They say nothing about the slot's credential, and the failover
  // policy already moves on without a cooldown; reported as 403 auth_error they cooled every local slot for the
  // retry-after window and showed it as auth_dead (不可调度) on the panel.
  if (/license_crag_host_(?:usage_unverified|over_quota)/.test(sig)) return 'kernel_busy'
  if (
    st === 529 ||
    (/overload/.test(sig) &&
      !/continuation_storage_error|tool_grant_storage_error|tool_grant_wal_error|storage_unavailable|runtime_queue_full|runtime_queue_timeout|slot_busy|worker_process_exit/.test(
        sig,
      ))
  ) {
    return 'overloaded529'
  }
  if (/quota_exhausted|account_quota_exhausted|insufficient_quota|usage_limit/.test(sig)) return 'quota_exhausted'
  if (st === 429 || /rate_limit/.test(sig)) return 'rate_limit429'
  if (
    st === 401 ||
    st === 403 ||
    /auth_error|authentication|unauthorized|permission_denied|oauth_required|credential_refresh_failed|oauth_refresh_failed|refresh_failed|invalid_refresh_token|credential_required|verification_required|location_unsupported/.test(
      sig,
    )
  ) {
    return 'auth_error'
  }
  if (/principal_identity_drift|drifted from locked principal/.test(sig)) return 'server5xx'
  if (st >= 500 && st <= 599) return 'server5xx'
  if (st >= 400 && st <= 499) return 'client4xx'
  return 'unknown'
}

export function formatSchedulerError(err) {
  if (err instanceof SchedulerUnavailableError) {
    return {
      ...err.toHttpError(),
      code: 'scheduler_unavailable',
      explain: null,
    }
  }
  if (err instanceof SchedulerApiError) {
    const status = Number(err.status) || 503
    const retryAfterSec = err.retryAfterSec != null ? Number(err.retryAfterSec) : null
    const headers = retryAfterSec != null ? { 'retry-after': String(retryAfterSec) } : {}
    let errorType = 'api_error'
    if (status === 429) errorType = 'rate_limit_error'
    else if (status === 403) errorType = 'permission_error'
    else if (status === 400 || status === 422) errorType = 'invalid_request_error'
    else if (status === 503) errorType = 'overloaded_error'
    // Security: NEVER copy `err.explain` (which carries internal `node_key`, `order`,
    // `excluded`, `affinity`, and `prompt_policy.text`) into public client `body.error`.
    // Keep `explain` ONLY on the top-level internal object for server audit logs and
    // admin-authenticated panel routes.
    return {
      status,
      retryAfterSec,
      headers,
      code: err.code || 'scheduler_error',
      explain: err.explain ?? null,
      body: {
        type: 'error',
        error: {
          type: errorType,
          code: err.code || 'scheduler_error',
          message: err.message || 'scheduler request rejected',
        },
      },
    }
  }
  const unavailable = new SchedulerUnavailableError(err?.message || 'scheduler unavailable', {
    reason: 'unexpected_error',
    cause: err,
  })
  return {
    ...unavailable.toHttpError(),
    code: 'scheduler_unavailable',
    explain: null,
  }
}

function clampInt(val, min, max, fallback) {
  if (val == null || val === '') return fallback
  const n = Number(val)
  if (!Number.isFinite(n)) return fallback
  return Math.min(max, Math.max(min, Math.round(n)))
}

function optionalPositiveInt(val) {
  if (val == null || val === '') return null
  const n = Number(val)
  return Number.isFinite(n) && n > 0 ? Math.round(n) : null
}

function normalizeQuotaRatioToPct(val) {
  if (val == null || val === '') return null
  const n = Number(val)
  if (!Number.isFinite(n) || n < 0) return null
  // Anthropic / VM unified utilization is stored as 0..1 ratio (e.g. 0.85 = 85%).
  const pct = n <= 1.5 ? n * 100 : n
  return Math.max(0, Math.min(100, Math.round(pct * 10) / 10))
}

function normalizeQuotaPercentField(val) {
  if (val == null || val === '') return null
  const n = Number(val)
  if (!Number.isFinite(n) || n < 0) return null
  return Math.max(0, Math.min(100, Math.round(n * 10) / 10))
}

function extractQuotaDetailsForVm(vm, acct, now) {
  const unified = acct?.unified || vm?.unified || null
  if (!isCodexVm(vm)) {
    // Flat /usage observations can outlive their windows. Claude admission
    // follows effective passive windows, as AccountQuota does. Send explicit
    // zero for missing/elapsed readings so Rust cannot retain an old percentage.
    const listed = listQuotaFromHeaders(unified || {}, { now })
    const u5Raw = normalizeQuotaRatioToPct(listed.utilization_5h) ?? 0
    const u7Raw = normalizeQuotaRatioToPct(listed.utilization_7d) ?? 0
    const u5 = headerHardBlocked(unified, '5h', now) ? 100 : u5Raw
    const u7 = headerHardBlocked(unified, '7d', now) ? 100 : u7Raw
    const oiResetMs = parseResetMs(listed.reset_7d_oi ?? unified?.['7d_oi']?.reset ?? unified?.reset_7d_oi)
    const oiStatus = String(
      listed.status_7d_oi || unified?.['7d_oi']?.status || unified?.status_7d_oi || '',
    ).toLowerCase()
    const oiRejected =
      (oiStatus === 'rejected' || oiStatus === 'rate_limited') && !(Number.isFinite(oiResetMs) && oiResetMs <= now)
    const uFableRaw = normalizeQuotaRatioToPct(listed.utilization_7d_oi ?? unified?.['7d_oi']?.utilization) ?? 0
    const uFable7d = oiRejected ? 100 : uFableRaw
    const rawR5 = parseResetMs(listed.reset_5h ?? unified?.['5h']?.resets_at ?? unified?.['5h']?.reset ?? vm?.reset_5h)
    const rawR7 = parseResetMs(listed.reset_7d ?? unified?.['7d']?.resets_at ?? unified?.['7d']?.reset ?? vm?.reset_7d)
    const reset5hMs = Number.isFinite(rawR5) && rawR5 > 0 ? Math.floor(rawR5) : null
    const reset7dMs = Number.isFinite(rawR7) && rawR7 > 0 ? Math.floor(rawR7) : null
    return { u5, u7, uFable7d, reset5hMs, reset7dMs }
  }
  let u5 = normalizeQuotaRatioToPct(unified?.['5h']?.utilization)
  let u7 = normalizeQuotaRatioToPct(unified?.['7d']?.utilization)
  if (u5 == null) u5 = normalizeQuotaRatioToPct(vm?.utilization_5h)
  if (u7 == null) u7 = normalizeQuotaRatioToPct(vm?.utilization_7d)

  const codexSnap = vm?.codex_usage?.snapshot || vm?.codex?.extra || vm?.codex_extra || null
  if (u5 == null || u7 == null) {
    if (codexSnap && typeof codexSnap === 'object') {
      if (u5 == null) {
        u5 = normalizeQuotaPercentField(codexSnap.codex_5h_used_percent ?? codexSnap.primary_used_percent)
      }
      if (u7 == null) {
        u7 = normalizeQuotaPercentField(codexSnap.codex_7d_used_percent ?? codexSnap.secondary_used_percent)
      }
    }
  }
  const rawR5 = parseResetMs(
    unified?.['5h']?.resets_at ??
      unified?.['5h']?.reset ??
      vm?.reset_5h ??
      codexSnap?.codex_5h_reset_at ??
      codexSnap?.primary_reset_at,
  )
  const rawR7 = parseResetMs(
    unified?.['7d']?.resets_at ??
      unified?.['7d']?.reset ??
      vm?.reset_7d ??
      codexSnap?.codex_7d_reset_at ??
      codexSnap?.secondary_reset_at,
  )
  const reset5hMs = Number.isFinite(rawR5) && rawR5 > 0 ? Math.floor(rawR5) : null
  const reset7dMs = Number.isFinite(rawR7) && rawR7 > 0 ? Math.floor(rawR7) : null
  return { u5, u7, uFable7d: null, reset5hMs, reset7dMs }
}

function isSoftQuotaTempParkReason(reason) {
  if (!reason) return false
  return isQuotaParkReason(reason) || isQuotaWindowReason(reason)
}

function tempUnschedulableState(vm, now = Date.now()) {
  const park = readVmTempPark(vm, { now })
  return {
    active: park.active,
    untilMs: park.active ? park.until : null,
    reason: park.reason,
  }
}

function resolveClaudePlanTier(vm, acct = null) {
  const merged = acct
    ? {
        ...vm,
        account_tier: vm?.claude?.account_tier || vm?.account_tier || acct?.unified?.account_tier || acct?.account_tier,
        rate_limit_tier: vm?.claude?.rate_limit_tier || vm?.rate_limit_tier || acct?.unified?.rate_limit_tier,
      }
    : vm
  const sessionTier = resolveAnthropicSessionTier(merged)
  if (sessionTier !== 'default') return sessionTier
  const slotTier = resolveSlotTier(vm, acct)
  if (slotTier === 'max') return 'max_5x'
  if (slotTier === 'pro') return 'pro'
  return 'default'
}

function normalizeModelAllowlist(vm) {
  const raw = vm?.policy?.allowed_models ?? vm?.allowed_models
  if (!Array.isArray(raw) || raw.length === 0) return []
  return [...new Set(raw.map((m) => String(m || '').trim()).filter(Boolean))]
}

function buildActiveHoursWindow(vm, now = Date.now()) {
  const ah = activeHoursOf(vm)
  if (!ah) return null
  const tz = activeHoursZoneOf(ah, vm)
  let utcOffsetMinutes = 0
  try {
    const p = zonedParts(now, tz)
    const wallMs = Date.UTC(p.year, p.month - 1, p.day, p.hour, p.minute)
    utcOffsetMinutes = Math.round((wallMs - Math.floor(now / 60_000) * 60_000) / 60_000)
  } catch {
    utcOffsetMinutes = 0
  }
  return {
    start: ah.start,
    end: ah.end,
    timezone: tz,
    ...(Array.isArray(ah.days) && ah.days.length ? { days: ah.days } : {}),
    utc_offset_minutes: utcOffsetMinutes,
  }
}

function buildAnthropicQuotaPolicy(routing = {}, dailyGateOverride = null) {
  const rawQuota = routing?.quota && typeof routing.quota === 'object' ? routing.quota : {}
  const tiers = normalizeTiers(routing?.tiers || {}, rawQuota, routing?.concurrency || {})
  const guardCfg = quotaGuardConfigOf(rawQuota)
  const split = weeklySplitConfig(rawQuota)
  const dailyGate = normalizeDailySessionGate(
    dailyGateOverride && typeof dailyGateOverride === 'object' ? dailyGateOverride : rawQuota.daily_session_gate || {},
  )
  const mapTier = (t) => ({
    limit_5h: Number(t.limit_5h),
    limit_7d: Number(t.limit_7d),
    max_concurrency: Number(t.max_concurrency) || 0,
    max_rpm: Number(t.max_rpm) || 0,
  })
  return {
    tiers: {
      default: mapTier(tiers.default),
      pro: mapTier(tiers.pro),
      max: mapTier(tiers.max),
    },
    quota: {
      block_on_5h: rawQuota.block_on_5h !== false,
      block_on_7d: rawQuota.block_on_7d !== false,
      exhaustion_guard: Boolean(guardCfg.enabled),
      exhaustion_guard_new_session: Number(guardCfg.new_session_ratio),
      exhaustion_guard_stop: Number(guardCfg.stop_ratio),
      gate_overshoot: gateOvershootOf(rawQuota),
      guard_large_cold: guardLargeColdEnabled(rawQuota),
      critical_band: criticalBandOf(rawQuota),
      large_cold_uncached_tokens: largeColdThresholdOf(rawQuota),
      fable_requires_max: fableRequiresMaxEnabled(routing),
      weekly_split: {
        enabled: Boolean(split.enabled),
        fable_share: Number(split.fable_share),
      },
      daily_session_gate: {
        enabled: Boolean(dailyGate.enabled),
        reset_timezone: dailyGate.reset_timezone,
        tier_limits: { ...dailyGate.tier_limits },
      },
    },
  }
}

function mainPoolForProviderScope(scope) {
  const s = String(scope || '')
    .trim()
    .toLowerCase()
  if (s === 'anthropic' || s === 'claude') return 'anthropic'
  if (s === 'openai' || s === 'codex') return 'openai'
  if (s === 'google' || s === 'gemini') return 'google'
  return null
}

function normalizeIntraTierStrategy(raw, fallback = 'balanced') {
  const v = typeof raw === 'string' ? raw.trim().toLowerCase() : ''
  if (v === 'ordered') return 'ordered'
  return normalizePoolStrategy(v, fallback)
}

const GEMINI_HARD_DOWN_STATUSES = new Set(['stopped', 'dead', 'error', 'disabled'])

function geminiUnschedulableReason(env) {
  if (env?.enabled === false || env?.disabled === true || env?.auth_state === 'disabled') return 'disabled'
  if (typeof env?.status === 'string' && GEMINI_HARD_DOWN_STATUSES.has(env.status.trim().toLowerCase())) {
    return `env_${env.status.trim().toLowerCase()}`
  }
  if (env?.oauth_imported === true) return 'oauth_imported'
  if (env?.auth_state && env.auth_state !== 'authorized') return `auth_${env.auth_state}`
  if (env?.account && typeof env.account === 'object') {
    const blockingErr = geminiAccountBlockingErrorReason(env.account)
    if (blockingErr) return blockingErr
    const elig = typeof env.account.eligibility === 'string' ? env.account.eligibility.trim().toLowerCase() : ''
    if (elig === 'verification_required') return 'verification_required'
    if (elig === 'location_unsupported') return 'location_unsupported'
    if (elig === 'ineligible' || env.account.ineligible === true) return 'account_ineligible'
  }
  if (env?.schedulable === false) {
    const reason = String(env?.unschedulable_reason || 'schedulable_false')
    if (isTransientUnschedulableReason(reason)) return null
    return reason
  }
  if (env?.healthy === false) return String(env?.health_reason || env?.error || env?.health_error || 'unhealthy')
  return null
}

/**
 * Telemetry wire values: cleared or soft-quota slots send `0` / `null` so Rust
 * owns quota gating from raw utilization rather than shadow temp_unschedulable parks.
 */
function tempUnschedulableTelemetryFields(vm, now = Date.now()) {
  const state = tempUnschedulableState(vm, now)
  if (!state.active || isSoftQuotaTempParkReason(state.reason)) {
    return {
      temp_unschedulable_until_ms: 0,
      temp_unschedulable_reason: null,
    }
  }
  return {
    temp_unschedulable_until_ms: state.untilMs,
    temp_unschedulable_reason: state.reason,
  }
}

/**
 * Build per-group & per-model Gemini quota telemetry map (`model_group_quotas`)
 * for Rust `NodeTelemetryUpdate`.
 * - Propagates `gemini` bucket exhaustion into `gemini-argon-wtu` (since `gemini` covers Argon).
 * - Folds applicable group windows into per-model keys (`quotas` + `models`) so Rust can enforce
 *   both group-level and effort/model-specific exhaustion via a single `model_group` lookup.
 * - Explicitly emits `{ remaining_fraction: 1, exhausted: false }` for expired windows and any
 *   previously-tracked `prevKeys` that recovered, so Rust's merge/upsert clears stale exhaustion
 *   and wakes queued tickets (`became_freer = true`).
 */
export function buildGeminiModelGroupQuotas(account, now = Date.now(), { models = [], prevKeys = null } = {}) {
  const out = {}
  const expiredKeys = new Set()
  if (prevKeys) {
    for (const k of prevKeys) {
      if (k) expiredKeys.add(String(k))
    }
  }
  if (!account || typeof account !== 'object') {
    for (const k of expiredKeys) out[k] = { remaining_fraction: 1, exhausted: false }
    return out
  }
  const mergeEntry = (target, key, frac, resetMs, exhaustedFlag = null) => {
    if (!key) return
    const isExhausted = exhaustedFlag !== null ? Boolean(exhaustedFlag) : frac === 0
    const prev = target[key]
    if (!prev) {
      target[key] = {
        remaining_fraction: frac,
        ...(resetMs != null ? { reset_at_ms: resetMs } : {}),
        exhausted: isExhausted,
      }
      return
    }
    const nextExhausted = prev.exhausted || isExhausted
    const nextFrac = Math.min(prev.remaining_fraction, frac)
    let nextReset = prev.reset_at_ms ?? null
    if (nextExhausted) {
      if (isExhausted && resetMs != null) {
        nextReset = prev.exhausted && prev.reset_at_ms != null ? Math.max(prev.reset_at_ms, resetMs) : resetMs
      } else if (!prev.exhausted && isExhausted) {
        nextReset = resetMs
      }
    } else if (resetMs != null) {
      nextReset = nextReset == null ? resetMs : Math.min(nextReset, resetMs)
    }
    target[key] = {
      remaining_fraction: nextFrac,
      ...(nextReset != null ? { reset_at_ms: nextReset } : {}),
      exhausted: nextExhausted,
    }
  }
  const mergeWindow = (target, key, frac, resetAtRaw) => {
    if (!key) return
    const validFrac = typeof frac === 'number' && Number.isFinite(frac) && frac >= 0 && frac <= 1
    if (!validFrac) return
    const parsedReset = typeof resetAtRaw === 'string' && resetAtRaw ? Date.parse(resetAtRaw) : Number(resetAtRaw)
    const resetMs = Number.isFinite(parsedReset) && parsedReset > 0 ? Math.floor(parsedReset) : null
    if (resetMs != null && resetMs <= now) {
      expiredKeys.add(key)
      return
    }
    mergeEntry(target, key, frac, resetMs)
  }

  const groupMap = {}
  for (const group of Array.isArray(account.quota_groups) ? account.quota_groups : []) {
    if (!group || typeof group !== 'object') continue
    const windows = Array.isArray(group.windows) ? group.windows : [group]
    for (const win of windows) {
      if (!win || typeof win !== 'object') continue
      const match = /^(gemini-argon-wtu|gemini|3p)-(5h|weekly)$/.exec(String(win.id || ''))
      if (!match) continue
      mergeWindow(groupMap, match[1], win.remaining_fraction, win.reset_at)
    }
  }
  // Common `gemini` bucket also covers `gemini-argon-wtu`.
  if (groupMap.gemini) {
    mergeEntry(
      groupMap,
      'gemini-argon-wtu',
      groupMap.gemini.remaining_fraction,
      groupMap.gemini.reset_at_ms ?? null,
      groupMap.gemini.exhausted,
    )
  }
  for (const [k, v] of Object.entries(groupMap)) {
    out[k] = v
  }

  const perModelKeys = new Set()
  for (const q of Array.isArray(account.quotas) ? account.quotas : []) {
    if (!q || typeof q !== 'object' || typeof q.model !== 'string') continue
    const modelKey = stripAntigravityPrefix(q.model.replace(/^models\//i, ''))
      .trim()
      .toLowerCase()
    if (!modelKey) continue
    perModelKeys.add(modelKey)
    mergeWindow(out, modelKey, q.remaining_fraction, q.reset_at)
  }
  for (const m of Array.isArray(models) ? models : []) {
    const raw = typeof m === 'string' ? m : String(m?.id ?? m?.name ?? '')
    const modelKey = stripAntigravityPrefix(raw.replace(/^models\//i, ''))
      .trim()
      .toLowerCase()
    if (modelKey) perModelKeys.add(modelKey)
  }
  // Fold applicable group limits into every tracked per-model key so a per-model lookup also honors group limits.
  for (const modelKey of perModelKeys) {
    const grp = quotaGroupForModel(modelKey)
    const grpEntry = groupMap[grp]
    if (grpEntry) {
      mergeEntry(out, modelKey, grpEntry.remaining_fraction, grpEntry.reset_at_ms ?? null, grpEntry.exhausted)
    }
  }
  // Emit explicit recovery entries for expired or previously-tracked keys absent from active exhausted map.
  for (const k of expiredKeys) {
    if (!Object.hasOwn(out, k)) {
      out[k] = { remaining_fraction: 1, exhausted: false }
    }
  }
  return out
}

/**
 * Extract the earliest future quota reset timestamp (ms) from a Gemini environment
 * so auto weight tier calculation aligns with `settings/pool` (`reset_priority`) SSOT.
 */
export function resolveGeminiAutoResetAtMs(env, now = Date.now()) {
  if (!env || typeof env !== 'object') return null
  let earliest = null
  const consider = (raw) => {
    const ms = typeof raw === 'string' && raw ? Date.parse(raw) : Number(raw)
    if (Number.isFinite(ms) && ms > now) {
      earliest = earliest == null ? Math.floor(ms) : Math.min(earliest, Math.floor(ms))
    }
  }
  const quotas = buildGeminiModelGroupQuotas(env.account, now, { models: env.models || [] })
  for (const entry of Object.values(quotas)) {
    if (entry && entry.reset_at_ms != null) consider(entry.reset_at_ms)
  }
  consider(env?.account?.quota?.reset_at)
  consider(env?.quota_reset_at)
  consider(env?.reset_7d)
  consider(env?.reset_at)
  return earliest
}

/**
 * Resolve Gemini node schedule level using the shared `resolveCredentialScheduleLevel` SSOT:
 * - Explicit manual lock (`pref.schedule_level` or `env.schedule_level` in manual mode) -> `manual` (1..10).
 * - Unset / `auto` -> `auto` (1..7 driven by `routing.pool.reset_priority` & earliest quota reset).
 */
export function resolveGeminiNodeScheduleLevel({
  env = null,
  pref = null,
  now = Date.now(),
  resetPriority = true,
} = {}) {
  const manualLevel =
    pref?.schedule_level != null
      ? pref.schedule_level
      : env?.schedule_level_mode === 'manual' && env?.schedule_level != null
        ? env.schedule_level
        : env?.schedule_level_mode == null && env?.schedule_level != null
          ? env.schedule_level
          : null
  return resolveCredentialScheduleLevel({
    manualLevel,
    resetAt: resolveGeminiAutoResetAtMs(env, now),
    now,
    resetPriority,
  })
}

function buildAccountLookup(accountQuota) {
  const byId = new Map()
  const byVmId = new Map()
  if (!accountQuota) return { byId, byVmId }
  let accounts = null
  try {
    const snap = accountQuota.snapshot?.()
    if (Array.isArray(snap?.accounts)) accounts = snap.accounts
    else if (snap?.accounts && typeof snap.accounts === 'object') accounts = Object.values(snap.accounts)
  } catch {}
  if (!accounts) {
    try {
      accounts = accountQuota.repo?.list?.() || []
    } catch {
      accounts = []
    }
  }
  for (const acc of accounts || []) {
    if (!acc) continue
    const id = String(acc.account_id || acc.id || '').trim()
    if (id) byId.set(id, acc)
    const vmId = String(acc.vm_id || '').trim()
    if (vmId && !byVmId.has(vmId)) byVmId.set(vmId, acc)
  }
  return { byId, byVmId }
}

function findAccountForVm(vm, lookup) {
  if (!vm || !lookup) return null
  const keys = [vm?.claude?.account_uuid, vm?.account_uuid, vm?.id].filter(Boolean)
  for (const k of keys) {
    const hit = lookup.byId.get(String(k))
    if (hit) return hit
  }
  return lookup.byVmId.get(String(vm.id)) || null
}

const GLOBAL_PASSTHROUGH_MODES = new Set(['none', 'off', 'passthrough'])

function globalPromptPolicyFromPreset(preset) {
  if (preset === 'zero') {
    return {
      mode: 'zero_inject',
      preset: 'zero',
      text: '',
      client_system_policy: 'prepend_pool',
    }
  }
  if (preset === 'custom') {
    return {
      mode: 'custom',
      preset: 'custom',
      text: '',
      client_system_policy: 'prepend_pool',
    }
  }
  return {
    mode: 'official',
    preset: preset === 'official' ? 'official' : 'official_full',
    text: '',
    client_system_policy: 'prepend_pool',
  }
}

export function resolveGlobalPromptPolicy(routingConfig = {}) {
  const compat = canonicalPersonaCompat(routingConfig?.compatibility || {}) || {}
  const rawPersonaPreset = String(compat.persona_preset ?? '')
    .trim()
    .toLowerCase()
  const rawCragPreset = String(compat.crag_persona_preset ?? '')
    .trim()
    .toLowerCase()
  const inject = String(compat.persona_inject ?? '')
    .trim()
    .toLowerCase()

  const passthroughPolicy = () => ({
    mode: 'passthrough',
    preset: '',
    text: '',
    client_system_policy: 'prepend_pool',
  })

  if (rawPersonaPreset) {
    if (GLOBAL_PASSTHROUGH_MODES.has(rawPersonaPreset)) return passthroughPolicy()
    return globalPromptPolicyFromPreset(normalizeUnifiedPreset(rawPersonaPreset, 'official_full'))
  }
  if (inject) {
    if (GLOBAL_PASSTHROUGH_MODES.has(inject)) return passthroughPolicy()
    const direct = normalizeUnifiedPreset(inject, null)
    const preset = direct ?? normalizeUnifiedPreset(personaPresetFromLegacyMode(inject), 'official_full')
    return globalPromptPolicyFromPreset(preset)
  }
  if (rawCragPreset) {
    if (GLOBAL_PASSTHROUGH_MODES.has(rawCragPreset)) return passthroughPolicy()
    return globalPromptPolicyFromPreset(normalizeUnifiedPreset(rawCragPreset, 'official_full'))
  }
  return globalPromptPolicyFromPreset('official_full')
}

function normalizeEndpointProvider(ep) {
  const proto = String(ep?.protocol || ep?.kind || '')
    .trim()
    .toLowerCase()
  if (proto === 'anthropic' || proto === 'claude') return 'anthropic'
  if (proto === 'openai' || proto === 'codex') return 'openai'
  if (proto === 'google' || proto === 'gemini') return 'google'
  return 'api_custom'
}

function normalizeEndpointProtocol(ep) {
  const proto = String(ep?.protocol || ep?.kind || '')
    .trim()
    .toLowerCase()
  if (proto === 'claude') return 'anthropic'
  if (proto === 'gemini') return 'google'
  if (proto === 'anthropic' || proto === 'openai' || proto === 'google') return proto
  return proto || 'anthropic'
}

function normalizeEndpointSupportedModels(ep) {
  const models = Array.isArray(ep?.models) ? ep.models : []
  if (models.length === 0) return []
  const kind = String(ep?.kind || '')
    .trim()
    .toLowerCase()
  if (kind === 'claude' || kind === 'openai') {
    return []
  }
  const prefix = String(ep?.prefix || '').trim()
  const out = []
  const seen = new Set()
  const pushModel = (raw) => {
    const val = String(raw || '').trim()
    if (!val) return
    const key = val.toLowerCase()
    if (!seen.has(key)) {
      seen.add(key)
      out.push(val)
    }
    if (prefix) {
      const pref = `${prefix}/${val}`
      const prefKey = pref.toLowerCase()
      if (!seen.has(prefKey)) {
        seen.add(prefKey)
        out.push(pref)
      }
    }
  }
  for (const m of models) {
    pushModel(m?.alias)
    pushModel(m?.name)
    pushModel(m?.upstream_name)
  }
  return out
}

function endpointServesModelLocal(ep, model) {
  const raw = String(model || '').trim()
  if (!raw) return true
  if (ep?.disabled) return false
  const stripped = stripPrefix(raw, ep?.prefix)
    .replace(/^models\//i, '')
    .trim()
    .toLowerCase()
  if (!stripped) return true
  const models = Array.isArray(ep?.models) ? ep.models : []
  if (models.length > 0) {
    const hit = models.some((m) => {
      const alias = String(m?.alias || '')
        .trim()
        .toLowerCase()
      const name = String(m?.name || '')
        .trim()
        .toLowerCase()
      const upstream = String(m?.upstream_name || '')
        .trim()
        .toLowerCase()
      return (alias && alias === stripped) || (name && name === stripped) || (upstream && upstream === stripped)
    })
    if (hit) return true
  }
  const fam = inferModelFamily(stripped)
  if (ep?.kind === 'claude') {
    if (fam === 'openai' || fam === 'gemini') return false
    return endpointMatchesModel(ep, raw)
  }
  if (ep?.kind === 'openai') {
    if (fam === 'claude' || fam === 'gemini') return false
    return endpointMatchesModel(ep, raw)
  }
  if (endpointMatchesModel(ep, raw)) return true
  return models.length === 0
}

function geminiEnvServesModelLocal(env, model, { allowUnprefixedGemini3p = false, requestedEffort = null } = {}) {
  const rawModels = Array.isArray(env?.models)
    ? env.models.map((x) => (typeof x === 'string' ? x : String(x?.id ?? x?.name ?? ''))).filter(Boolean)
    : []
  if (!rawModels.length) return true
  const cleaned = String(model || '')
    .trim()
    .replace(/^models\//i, '')
  if (!cleaned) return true
  if (
    resolveUpstreamModel(cleaned, rawModels, {
      allowUnprefixedNonGemini: allowUnprefixedGemini3p,
      catalogIndex: indexAccountModelCatalog(env.account),
      requestedEffort,
      defaultEffort: resolveGeminiDefaultEffort(
        resolveGeminiModelAlias(cleaned, { aliasMap: getGeminiPolicyAliasMap() }),
      ),
      aliasMap: getGeminiPolicyAliasMap(),
    })
  ) {
    return true
  }
  const wantLower = cleaned.toLowerCase()
  const wantStripped = stripAntigravityPrefix(cleaned).toLowerCase()
  const hadAgPrefix = wantLower.startsWith('ag-')
  if (wantLower.startsWith('ag-claude-') || wantLower.startsWith('antigravity-claude-')) return false
  if (/^claude-/i.test(cleaned)) return false
  return rawModels.some((entry) => {
    const eLower = String(entry || '')
      .trim()
      .replace(/^models\//i, '')
      .toLowerCase()
    if (!eLower) return false
    if (eLower === wantLower) return true
    const eStripped = stripAntigravityPrefix(eLower)
    if (hadAgPrefix && eStripped === wantStripped) return true
    if (allowUnprefixedGemini3p && eStripped === wantStripped && !/^claude-/i.test(wantStripped)) return true
    return false
  })
}

function ownerIdForRustScope(ownerScope) {
  if (!ownerScope || ownerScope.type === 'any') {
    return { owner_id: null, strict_tenant_only: false }
  }
  if (ownerScope.type === 'platform') {
    return { owner_id: PLATFORM_OWNER_SENTINEL, strict_tenant_only: true }
  }
  if (ownerScope.type === 'user' && normalizeOwnerId(ownerScope.userId)) {
    return { owner_id: normalizeOwnerId(ownerScope.userId), strict_tenant_only: true }
  }
  // Fail-closed sentinel when scope type === 'none'
  return { owner_id: '__unowned_deny__', strict_tenant_only: true }
}

/**
 * Compile a Rust `ApiKeyScope` DTO from key record, `poolAccess`, `ownerScope`,
 * and optional explicit node/model constraints.
 */
export function buildApiKeyScope({
  apiKeyRecord = null,
  apiKeyKind = null,
  poolAccess = null,
  ownerScope = null,
  allowedNodeKeys = null,
  allowedModels = null,
  originPoolId = null,
  model = null,
  allowPoolFallbackChain = null,
} = {}) {
  const isMaster = apiKeyKind === 'master' || (!apiKeyRecord && !poolAccess)
  const resolvedOwner = ownerScope || (isMaster ? PLATFORM_SCOPE : ownerScopeFromApiKey(apiKeyRecord, { apiKeyKind }))
  const { owner_id, strict_tenant_only } = ownerIdForRustScope(resolvedOwner)

  let pool_binding_mode = 'legacy_scope'
  if (poolAccess && poolAccess.mode === 'strict_pool') {
    pool_binding_mode = 'strict_pool'
  } else if (!isMaster && apiKeyRecord?.pool_binding_mode === 'strict_pool') {
    pool_binding_mode = 'strict_pool'
  }

  const allowedPoolSet = new Set()
  if (Array.isArray(poolAccess?.allowedPoolIds)) {
    for (const id of poolAccess.allowedPoolIds) {
      if (id) allowedPoolSet.add(String(id))
    }
  }
  if (Array.isArray(apiKeyRecord?.allowed_pool_ids)) {
    for (const id of apiKeyRecord.allowed_pool_ids) {
      if (id) allowedPoolSet.add(String(id))
    }
  }
  const legacyVmPoolId = isMaster ? null : keyTierPolicyFromRecord(apiKeyRecord)?.vm_pool_id || null
  const explicitDefault =
    poolAccess?.originPool?.id ||
    (isMaster ? null : String(apiKeyRecord?.default_pool_id || '').trim() || legacyVmPoolId) ||
    null
  const default_pool_id = explicitDefault || (originPoolId ? String(originPoolId) : null)

  if (pool_binding_mode === 'strict_pool') {
    // Strict Fail-Closed: NEVER widen strict_pool keys into unauthorized fallback pools.
    // Stage 4 fallback only enters target pools explicitly present in allowed_pool_ids.
    if (default_pool_id) allowedPoolSet.add(default_pool_id)
  } else {
    if (default_pool_id) allowedPoolSet.add(default_pool_id)
    if (originPoolId) allowedPoolSet.add(String(originPoolId))
    if (Array.isArray(allowPoolFallbackChain)) {
      for (const pid of allowPoolFallbackChain) {
        if (pid) allowedPoolSet.add(String(pid))
      }
    }
  }

  const rawModels = Array.isArray(allowedModels)
    ? allowedModels.map((m) => String(m || '').trim()).filter(Boolean)
    : Array.isArray(poolAccess?.allowedModels)
      ? poolAccess.allowedModels.map((m) => String(m || '').trim()).filter(Boolean)
      : isMaster
        ? []
        : parseKeyAllowedModels(apiKeyRecord?.allowed_models)

  // Rust admission checks exact case-insensitive model strings or "*".
  // If a wildcard pattern in key.allowed_models matched `model`, include `model` so Rust admits it.
  let models = rawModels
  const reqModel = String(model || '').trim()
  if (reqModel && rawModels.length > 0 && keyAllowsModel(rawModels, reqModel)) {
    const exactHit = rawModels.some((m) => m === '*' || m.toLowerCase() === reqModel.toLowerCase())
    if (!exactHit) models = [...rawModels, reqModel]
  }

  const nodeKeys = Array.isArray(allowedNodeKeys)
    ? [...new Set(allowedNodeKeys.map((k) => String(k || '').trim()).filter(Boolean))]
    : []

  return {
    api_key_id: isMaster ? 'master' : String(apiKeyRecord?.id || 'anonymous'),
    pool_binding_mode,
    default_pool_id,
    allowed_pool_ids: [...allowedPoolSet],
    allowed_models: models,
    owner_id,
    strict_tenant_only,
    allowed_node_keys: nodeKeys,
  }
}

function defaultStandbyFromEnv() {
  return (
    process.env.KIN_STANDBY === '1' &&
    !(process.env.KIN_STANDBY_ACTIVE_FILE && fs.existsSync(process.env.KIN_STANDBY_ACTIVE_FILE))
  )
}

function positiveIntOrNull(value) {
  if (value == null || value === '') return null
  const n = Number(value)
  return Number.isFinite(n) && n > 0 ? Math.trunc(n) : null
}

function collectVmHealthCapabilities(vm, projectRoot = '', health = null, routing = null) {
  const homeDir = projectRoot && vm?.id ? path.join(projectRoot, 'vms', String(vm.id), 'cli-home') : ''
  const cachedHealth = health || (homeDir ? peekRustHealth({ vmId: vm.id, vm, homeDir }, 60_000)?.health || null : null)
  const sources = [
    cachedHealth?.capabilities,
    vm?.workerStatus?.capabilities,
    vm?.worker_status?.capabilities,
    vm?.runtime?.capabilities,
    vm?.kernel_installation?.capabilities,
    vm?.capabilities,
  ]
  const caps = new Set()
  for (const list of sources) {
    if (!Array.isArray(list)) continue
    for (const entry of list) {
      const cap = String(entry || '').trim()
      if (cap) caps.add(cap)
    }
  }
  const transport =
    cachedHealth?.transport || vm?.workerStatus?.transport || vm?.worker_status?.transport || vm?.runtime?.transport
  if (transport === 'headless_bridge') {
    caps.add('headless_claude_bridge_v1')
  }
  // Cold-start fallback before first /internal/health: read staged/installed CRAG manifest from disk.
  if (
    caps.size === 0 &&
    projectRoot &&
    vm &&
    !isCodexVm(vm) &&
    (isCustomOsSlot(vm) || resolveKernelDataplane(vm, routing || {}) === 'crag')
  ) {
    try {
      const manifest = activeCragManifestForSlot(projectRoot, vm, homeDir)
      if (Array.isArray(manifest?.capabilities)) {
        for (const entry of manifest.capabilities) {
          const cap = String(entry || '').trim()
          if (cap) caps.add(cap)
        }
      }
    } catch {}
  }
  return [...caps]
}

/**
 * Project a VM's CRAG V4 `/internal/health::capabilities` and Custom Debian 13 OS
 * runtime capability flags into the Rust scheduler `NodeTelemetryUpdate.runtime_capabilities`
 * map (`BTreeMap<String, bool>`), merging any explicit `vm.runtime_capabilities` on top.
 */
export function buildVmRuntimeCapabilities(vm, { projectRoot = '', health = null, routing = null } = {}) {
  const caps = {}
  const healthCaps = collectVmHealthCapabilities(vm, projectRoot, health, routing)
  for (const cap of healthCaps) {
    caps[cap] = true
  }
  if (isCragDebian13Kernel(vm?.kernel)) {
    caps.os_crag_debian13 = true
  }
  if (isCustomOsSlot(vm)) {
    caps.os_custom_store_ro = true
  }
  if (isKvmRuntime(vm) && isCustomKvmMode({ vm })) {
    caps.os_custom_erofs = true
    caps.os_kvm_native_smbios = true
  }
  if (
    vm?.runtime_capabilities &&
    typeof vm.runtime_capabilities === 'object' &&
    !Array.isArray(vm.runtime_capabilities)
  ) {
    for (const [key, val] of Object.entries(vm.runtime_capabilities)) {
      const cleanKey = String(key || '').trim()
      if (cleanKey && typeof val === 'boolean') {
        caps[cleanKey] = val
      }
    }
  }
  return Object.keys(caps).length > 0 ? caps : null
}

/**
 * The account record 238's PoolScheduler handed to `slotAllowsModel`
 * (accounts row with `unified`), looked up the way the VM is bound.
 */
function rawAccountForVm(accountQuota, vm, accountId = null) {
  const repo = accountQuota?.repo
  if (!repo || !vm) return null
  for (const k of [accountId, vm?.claude?.account_uuid, vm?.account_uuid, vm?.id]) {
    if (!k) continue
    try {
      const hit = repo.get?.(String(k))
      if (hit) return hit
    } catch {}
  }
  return null
}

const JS_GATE = Symbol('jsGate')

/**
 * Rust returned `pool_exhausted`. When the members Rust dropped as
 * `key_scope_filtered` were dropped by the JS model gate for
 * `fable_requires_max`, the caller hears 238's answer instead: an immediate
 * 429 `fable_requires_max`. A cooldown still names the cause first, as
 * 238's `emptyPoolFailure` did. A gate-eligible member that Rust admitted and
 * ranked (`explain.order`) but could not reserve means the pool is merely
 * full: keep `pool_exhausted` (and its Retry-After) so the caller retries.
 */
function gateReasonFromExhausted(explain, gate, reasonKey) {
  const denied = gate?.denied?.[reasonKey]
  if (!denied || denied.size === 0) return false
  if (gate.waited === true) return false
  const order = Array.isArray(explain?.order) ? explain.order : []
  if (order.some((o) => o?.node && !denied.has(String(o.node)))) return false
  const excluded = Array.isArray(explain?.excluded) ? explain.excluded : null
  if (!excluded) return gate.matchedNone === true
  if (excluded.some((e) => e?.reason === 'node_cooldown' || e?.reason === 'model_cooldown')) return false
  return excluded.some(
    (e) => e?.reason === 'key_scope_filtered' && (denied.has(String(e.node || '')) || gate.matchedNone === true),
  )
}

function explainExcludedHasDetail(explain, detailNeedles, allowedReasons = null) {
  const order = Array.isArray(explain?.order) ? explain.order : []
  if (order.length > 0) return false
  const excluded = Array.isArray(explain?.excluded) ? explain.excluded : []
  if (!excluded.length) return false
  if (excluded.some((e) => e?.reason === 'node_cooldown' || e?.reason === 'model_cooldown')) return false
  return excluded.some((e) => {
    if (allowedReasons && !allowedReasons.has(String(e?.reason || ''))) return false
    const detail = String(e?.detail || '').toLowerCase()
    return detailNeedles.some((needle) => detail.includes(needle))
  })
}

function fableRequiresMaxFromExhausted(explain, gate) {
  if (gate?.waited === true) return false
  if (explainExcludedHasDetail(explain, ['fable_requires_max'], new Set(['model_unsupported', 'quota_exhausted']))) {
    return true
  }
  return gateReasonFromExhausted(explain, gate, 'fable_requires_max')
}

function fableRequiresMaxError(explain) {
  return new SchedulerApiError({
    status: 429,
    code: 'fable_requires_max',
    message: 'Fable requires an available Max account',
    ...(explain !== undefined ? { explain } : {}),
  })
}

function quotaGuardTooLargeFromExhausted(explain, gate) {
  if (
    explainExcludedHasDetail(
      explain,
      ['quota_guard_request_too_large', 'large_cold'],
      new Set(['quota_exhausted', 'new_session_blocked']),
    )
  ) {
    return true
  }
  return gateReasonFromExhausted(explain, gate, 'quota_guard_request_too_large')
}

function quotaGuardTooLargeError(explain) {
  return new SchedulerApiError({
    status: 429,
    code: 'quota_guard_request_too_large',
    message:
      '临近额度闸线，本请求预估未命中缓存过大。请缩短上下文、等待窗口重置，或改用其他模型。Near the quota safety line, this large uncached request is not eligible on this account; shorten the context, wait for the window to reset, or switch to another model.',
    ...(explain !== undefined ? { explain } : {}),
  })
}

// Exclusions that say nothing about whether a Gemini account could serve this request
// (outside this pool / key scope / tenant, disabled, or never offered the model).
const GEMINI_STRUCTURAL_EXCLUSIONS = new Set([
  'member_disabled',
  'node_missing',
  'node_disabled',
  'key_scope_filtered',
  'tenant_mismatch',
  'model_unsupported',
  'capability_mismatch',
  'cross_prompt_fallback_blocked',
  'inactive_hours',
])

/**
 * "All accounts out of quota" only when nothing ranked and every excluded Gemini node that could
 * otherwise serve the request is `quota_exhausted`. Any other exclusion (cooldown / transient ban /
 * circuit / timeout, capacity, RPM, memory pressure, not schedulable, request-local
 * `explicit_exclude`, ...) means the pool is unavailable for another reason. Same rule as Rust
 * `vm2_sched_helpers::dataplane::gemini::gemini_quota_exhausted_from_explain`.
 */
export function geminiQuotaExhaustedFromExplain(explain, req) {
  const order = Array.isArray(explain?.order) ? explain.order : []
  if (order.length > 0) return false
  const excluded = Array.isArray(explain?.excluded) ? explain.excluded : []
  if (!excluded.length) return false
  const isGeminiReq =
    req?.model_family === 'gemini' ||
    String(req?.protocol || '').startsWith('google') ||
    excluded.some((e) => String(e?.node || e?.node_key || '').startsWith('gemini_env:'))
  if (!isGeminiReq) return false
  let anyQuota = false
  for (const e of excluded) {
    const key = String(e?.node || e?.node_key || '')
    if (key && !key.startsWith('gemini_env:')) continue
    const reason = String(e?.reason || '')
    if (reason === 'quota_exhausted') anyQuota = true
    else if (!GEMINI_STRUCTURAL_EXCLUSIONS.has(reason)) return false
  }
  return anyQuota
}

function geminiQuotaExhaustedError(explain, retryAfterSec = null) {
  const err = new SchedulerApiError({
    status: 429,
    code: 'gemini_quota_exhausted',
    message: 'All authorized accounts for this model have exhausted their quota.',
    ...(retryAfterSec != null ? { retryAfterSec } : {}),
    ...(explain !== undefined ? { explain } : {}),
  })
  if (retryAfterSec != null) err.retryAfter = retryAfterSec
  err.upstreamReason = 'quota_exhausted'
  err.localError = true
  return err
}

function collectFallbackChainPoolIds(startPoolId, poolsById, maxDepth = 4) {
  const out = []
  const seen = new Set()
  let cur = startPoolId
  while (cur && !seen.has(cur) && out.length < maxDepth) {
    seen.add(cur)
    out.push(cur)
    const p = poolsById.get(cur)
    cur = p?.fallback_pool_id || null
  }
  return out
}

function buildAccountLookupFromSnapshot(byAccountId) {
  const byId = new Map()
  const byVmId = new Map()
  if (!(byAccountId instanceof Map)) return { byId, byVmId }
  for (const [key, entry] of byAccountId) {
    const acc = entry?.account
    if (!acc) continue
    const id = String(acc.account_id || acc.id || key || '').trim()
    if (id) byId.set(id, acc)
    const vmId = String(acc.vm_id || entry?.state?.vm_id || '').trim()
    if (vmId && !byVmId.has(vmId)) byVmId.set(vmId, acc)
  }
  return { byId, byVmId }
}

async function persistDrainBatchToPg(pgPool, batch, permanentThresholdMs) {
  const rawStickyUpserts = Array.isArray(batch?.sticky_upserts) ? batch.sticky_upserts : []
  const rawStickyDeletes = Array.isArray(batch?.sticky_deletes) ? batch.sticky_deletes : []
  const rawPenaltyUpserts = Array.isArray(batch?.penalty_upserts) ? batch.penalty_upserts : []
  const rawPenaltyDeletes = Array.isArray(batch?.penalty_deletes) ? batch.penalty_deletes : []
  const rawResetWatermarks = Array.isArray(batch?.sticky_reset_watermarks) ? batch.sticky_reset_watermarks : []
  const rawHealthUpserts = Array.isArray(batch?.credential_health_upserts) ? batch.credential_health_upserts : []
  const rawHealthDeletes = Array.isArray(batch?.credential_health_deletes) ? batch.credential_health_deletes : []
  if (
    !rawStickyUpserts.length &&
    !rawStickyDeletes.length &&
    !rawPenaltyUpserts.length &&
    !rawPenaltyDeletes.length &&
    !rawResetWatermarks.length &&
    !rawHealthUpserts.length &&
    !rawHealthDeletes.length
  ) {
    return
  }

  // Deduplicate by primary key (last-write-wins) so PostgreSQL UNNEST + ON CONFLICT
  // never hits SQLSTATE 21000 ("cannot affect row a second time").
  const stickyUpsertMap = new Map()
  for (const s of rawStickyUpserts) {
    const k = `${s.scope_kind}\0${s.pool_id}\0${s.model_family}\0${s.identity_id}`
    stickyUpsertMap.set(k, s)
  }
  const stickyUpserts = [...stickyUpsertMap.values()]

  const penaltyUpsertMap = new Map()
  for (const p of rawPenaltyUpserts) {
    const scope = p.model_scope || '*'
    const k = `${p.node_type}\0${p.node_id}\0${scope}`
    penaltyUpsertMap.set(k, { ...p, model_scope: scope })
  }
  const penaltyUpserts = [...penaltyUpsertMap.values()]

  const penaltyDeletes = []
  for (const d of rawPenaltyDeletes) {
    const parsed = parseNodeKey(d.node_key)
    if (!parsed) continue
    penaltyDeletes.push({
      node_type: parsed.node_type,
      node_id: parsed.node_id,
      model_scope: d.model_scope || '*',
    })
  }

  const healthUpsertMap = new Map()
  for (const h of rawHealthUpserts) {
    const k = `${h.node_type}\0${h.node_id}\0${h.axis}\0${h.scope_kind || 'account'}\0${h.scope_id || ''}`
    healthUpsertMap.set(k, h)
  }
  const healthUpserts = [...healthUpsertMap.values()]

  const healthDeleteMap = new Map()
  for (const d of rawHealthDeletes) {
    const k = `${d.node_type}\0${d.node_id}\0${d.axis}\0${d.scope_kind || 'account'}\0${d.scope_id || ''}`
    healthDeleteMap.set(k, d)
  }
  const healthDeletes = [...healthDeleteMap.values()]

  const runStatements = async (executor) => {
    if (stickyUpserts.length) {
      const scopeKinds = []
      const poolIds = []
      const modelFamilies = []
      const identityIds = []
      const nodeTypes = []
      const nodeIds = []
      const machineIds = []
      const stoodIns = []
      const boundAtMs = []
      const lastSeenMs = []
      const expiresAtMs = []
      const hits = []
      const generations = []
      const now = Date.now()
      for (const s of stickyUpserts) {
        scopeKinds.push(String(s.scope_kind))
        poolIds.push(String(s.pool_id))
        modelFamilies.push(String(s.model_family))
        identityIds.push(String(s.identity_id))
        nodeTypes.push(String(s.node_type))
        nodeIds.push(String(s.node_id))
        machineIds.push(s.machine_id == null ? null : String(s.machine_id))
        stoodIns.push(s.stood_in ? 1 : 0)
        boundAtMs.push(Number(s.bound_at_ms) || now)
        lastSeenMs.push(Number(s.last_seen_ms) || now)
        expiresAtMs.push(Number(s.expires_at_ms) || now)
        hits.push(Number(s.hits) || 0)
        generations.push(Number(s.generation) || 1)
      }
      await executor.query(
        `INSERT INTO scheduler_sticky_bindings (
           scope_kind, pool_id, model_family, identity_id, node_type, node_id, machine_id,
           stood_in, bound_at_ms, last_seen_ms, expires_at_ms, hits, generation
         )
         SELECT * FROM UNNEST(
           $1::text[], $2::text[], $3::text[], $4::text[], $5::text[], $6::text[], $7::text[],
           $8::integer[], $9::bigint[], $10::bigint[], $11::bigint[], $12::bigint[], $13::bigint[]
         )
         ON CONFLICT (scope_kind, pool_id, model_family, identity_id) DO UPDATE SET
           node_type = EXCLUDED.node_type,
           node_id = EXCLUDED.node_id,
           machine_id = COALESCE(EXCLUDED.machine_id, scheduler_sticky_bindings.machine_id),
           stood_in = EXCLUDED.stood_in,
           bound_at_ms = EXCLUDED.bound_at_ms,
           last_seen_ms = EXCLUDED.last_seen_ms,
           expires_at_ms = EXCLUDED.expires_at_ms,
           hits = EXCLUDED.hits,
           generation = EXCLUDED.generation`,
        [
          scopeKinds,
          poolIds,
          modelFamilies,
          identityIds,
          nodeTypes,
          nodeIds,
          machineIds,
          stoodIns,
          boundAtMs,
          lastSeenMs,
          expiresAtMs,
          hits,
          generations,
        ],
      )
    }

    if (rawStickyDeletes.length) {
      await executor.query(
        `DELETE FROM scheduler_sticky_bindings AS t
         USING UNNEST($1::text[], $2::text[], $3::text[], $4::text[])
           AS d(scope_kind, pool_id, model_family, identity_id)
         WHERE t.scope_kind = d.scope_kind
           AND t.pool_id = d.pool_id
           AND t.model_family = d.model_family
           AND t.identity_id = d.identity_id`,
        [
          rawStickyDeletes.map((d) => String(d.scope_kind)),
          rawStickyDeletes.map((d) => String(d.pool_id)),
          rawStickyDeletes.map((d) => String(d.model_family)),
          rawStickyDeletes.map((d) => String(d.identity_id)),
        ],
      )
    }

    if (penaltyUpserts.length) {
      const now = Date.now()
      const nowIso = new Date(now).toISOString()
      await executor.query(
        `INSERT INTO scheduler_node_penalties (
           node_type, node_id, model_scope, reason, cooldown_until_ms, ladder_step, updated_at
         )
         SELECT * FROM UNNEST(
           $1::text[], $2::text[], $3::text[], $4::text[], $5::bigint[], $6::integer[], $7::text[]
         )
         ON CONFLICT (node_type, node_id, model_scope) DO UPDATE SET
           reason = EXCLUDED.reason,
           cooldown_until_ms = EXCLUDED.cooldown_until_ms,
           ladder_step = EXCLUDED.ladder_step,
           updated_at = EXCLUDED.updated_at`,
        [
          penaltyUpserts.map((p) => String(p.node_type)),
          penaltyUpserts.map((p) => String(p.node_id)),
          penaltyUpserts.map((p) => String(p.model_scope || '*')),
          penaltyUpserts.map((p) => String(p.reason || 'cooldown')),
          penaltyUpserts.map((p) => (p.permanent ? permanentThresholdMs : Number(p.cooldown_until_ms) || now)),
          penaltyUpserts.map((p) => Number(p.ladder_step) || 0),
          penaltyUpserts.map((p) => (p.updated_at_ms ? new Date(Number(p.updated_at_ms)).toISOString() : nowIso)),
        ],
      )
    }

    if (penaltyDeletes.length) {
      await executor.query(
        `DELETE FROM scheduler_node_penalties AS t
         USING UNNEST($1::text[], $2::text[], $3::text[])
           AS d(node_type, node_id, model_scope)
         WHERE t.node_type = d.node_type
           AND t.node_id = d.node_id
           AND t.model_scope = d.model_scope`,
        [
          penaltyDeletes.map((d) => d.node_type),
          penaltyDeletes.map((d) => d.node_id),
          penaltyDeletes.map((d) => d.model_scope),
        ],
      )
    }

    if (rawResetWatermarks.length) {
      await saveResetWatermarksPgAsync(executor, rawResetWatermarks)
    }

    if (healthUpserts.length || healthDeletes.length) {
      const check = await executor.query(
        "SELECT to_regclass('scheduler_credential_health_states') IS NOT NULL AS present",
      )
      if (check?.rows?.[0]?.present) {
        if (healthUpserts.length) {
          const now = Date.now()
          const nowIso = new Date(now).toISOString()
          await executor.query(
            `INSERT INTO scheduler_credential_health_states (
               node_type, node_id, axis, scope_kind, scope_id, channel, code,
               source, observed_at_ms, until_ms, confirm_deadline_ms, history_json, updated_at
             )
             SELECT * FROM UNNEST(
               $1::text[], $2::text[], $3::text[], $4::text[], $5::text[],
               $6::text[], $7::text[], $8::text[], $9::bigint[], $10::bigint[],
               $11::bigint[], $12::text[], $13::text[]
             )
             ON CONFLICT (node_type, node_id, axis, scope_kind, scope_id) DO UPDATE SET
               channel = EXCLUDED.channel,
               code = EXCLUDED.code,
               source = EXCLUDED.source,
               observed_at_ms = EXCLUDED.observed_at_ms,
               until_ms = EXCLUDED.until_ms,
               confirm_deadline_ms = EXCLUDED.confirm_deadline_ms,
               history_json = EXCLUDED.history_json,
               updated_at = EXCLUDED.updated_at`,
            [
              healthUpserts.map((h) => String(h.node_type)),
              healthUpserts.map((h) => String(h.node_id)),
              healthUpserts.map((h) => String(h.axis)),
              healthUpserts.map((h) => String(h.scope_kind || 'account')),
              healthUpserts.map((h) => String(h.scope_id || '')),
              healthUpserts.map((h) => String(h.channel)),
              healthUpserts.map((h) => String(h.code)),
              healthUpserts.map((h) => String(h.source)),
              healthUpserts.map((h) => Number(h.observed_at_ms) || now),
              healthUpserts.map((h) => Number(h.until_ms) || 0),
              healthUpserts.map((h) => Number(h.confirm_deadline_ms) || 0),
              healthUpserts.map((h) => (typeof h.history_json === 'string' && h.history_json ? h.history_json : '[]')),
              healthUpserts.map((h) => (h.updated_at_ms ? new Date(Number(h.updated_at_ms)).toISOString() : nowIso)),
            ],
          )
        }
        if (healthDeletes.length) {
          await executor.query(
            `DELETE FROM scheduler_credential_health_states AS t
             USING UNNEST($1::text[], $2::text[], $3::text[], $4::text[], $5::text[])
               AS d(node_type, node_id, axis, scope_kind, scope_id)
             WHERE t.node_type = d.node_type
               AND t.node_id = d.node_id
               AND t.axis = d.axis
               AND t.scope_kind = d.scope_kind
               AND t.scope_id = d.scope_id`,
            [
              healthDeletes.map((d) => String(d.node_type)),
              healthDeletes.map((d) => String(d.node_id)),
              healthDeletes.map((d) => String(d.axis)),
              healthDeletes.map((d) => String(d.scope_kind || 'account')),
              healthDeletes.map((d) => String(d.scope_id || '')),
            ],
          )
        }
      }
    }
  }

  if (typeof pgPool.connect === 'function') {
    const client = await pgPool.connect()
    try {
      await client.query('BEGIN')
      await runStatements(client)
      await client.query('COMMIT')
    } catch (err) {
      try {
        await client.query('ROLLBACK')
      } catch {}
      throw err
    } finally {
      client.release?.()
    }
  } else {
    await runStatements(pgPool)
  }
}

/**
 * Project shared Gemini 5h / 7d utilization percentages (0..100) for scheduler telemetry.
 * Never folds dedicated third-party (`3p-*`) or Argon buckets into the node-wide Gemini windows.
 */
export function geminiSharedQuotaUtilPcts(account, now = Date.now()) {
  if (!account || typeof account !== 'object') return { u5: null, u7: null }
  const { five_hour: fiveHour, weekly } = geminiSharedWindowQuotas(account, now)
  const toUsedPct = (frac) =>
    typeof frac === 'number' && Number.isFinite(frac) && frac >= 0 && frac <= 1
      ? Math.max(0, Math.min(100, Math.round((1 - frac) * 100)))
      : null
  let u5 = toUsedPct(fiveHour?.remaining_fraction)
  const u7 = toUsedPct(weekly?.remaining_fraction)
  if (u5 == null && u7 == null && typeof account.quota?.remaining_fraction === 'number') {
    const resetMs = typeof account.quota.reset_at === 'string' ? Date.parse(account.quota.reset_at) : NaN
    if (!Number.isFinite(resetMs) || resetMs <= 0 || resetMs > now) {
      u5 = toUsedPct(account.quota.remaining_fraction)
    }
  }
  return { u5, u7 }
}

export class SchedulerRuntime {
  #cfg
  #client
  #ownsClient
  #getDb
  #getVms
  #getRoutingConfig
  #settings
  #apiKeyStore
  #apiEndpointStore
  #accountQuota
  #codexRuntimeStore
  #dailySessionGate
  #poolScheduler
  #geminiScheduler
  #geminiSlotPrefs
  #geminiOwnersRepo
  #cragSubscription
  #geminiCragSubscription
  #proxyPool
  #hostMemoryPressure
  #externalLoadProvider
  #telemetryIntervalMs
  #telemetryFullHeartbeatMs
  #autoTierCheckIntervalMs
  #drainIntervalMs
  #onError
  #pgPool
  #schedulerCache
  #localSnapshotCache
  #auxCacheTtlMs
  #auxCacheExplicit

  #configVersion = 0
  #lastSnapshot = null
  #poolsById = new Map()
  #nodesByKey = new Map()
  #inventoryByKey = new Map()
  #hasClaudeNodes = false
  #hasCodexNodes = false
  #lastRuntimeRepo = null
  #telemetryTimer = null
  #telemetryInFlight = false
  #lastPushedTelemetryByKey = new Map()
  #lastFullTelemetryPushAt = 0
  #syncInFlight = null
  #syncPending = false
  #penaltyRepo = null
  #penaltyRepoDb = null
  #activePenaltiesCache = null
  #activePenaltiesInflight = null
  #activePenaltiesObserved = false
  #liveStickyBindings = new Map()
  #leaseExitIds = new Map()
  #started = false
  #apiEndpointsCache = null
  #geminiOwnerMapCache = null
  #geminiEnvsCache = null
  #liveSnapshotCache = null
  #liveSnapshotInflight = null
  #apiEndpointsInflight = null
  #geminiOwnersInflight = null
  #unsubAuxInvalidate = null
  #unsubLocalClearer = null
  #dailySessionLeases = new Map()
  #lastAutoTierSignature = ''
  #lastAutoTierCheckedAt = 0
  #lastGeminiMembersById = null
  #configSyncDirty = false
  #configSyncRetryAt = 0
  #configSyncRetryDelayMs = 0
  #stickyCleanupHooks = new Set()
  #resetSlotKernel = null

  constructor(options = {}) {
    this.#cfg = options.cfg || {}
    this.#pgPool = options.pgPool || null
    this.#schedulerCache = options.schedulerCache || null
    this.#auxCacheExplicit = options.auxCacheTtlMs !== undefined
    this.#auxCacheTtlMs =
      options.auxCacheTtlMs !== undefined ? Math.max(0, Number(options.auxCacheTtlMs) || 0) : DEFAULT_AUX_CACHE_TTL_MS
    this.#localSnapshotCache = new SchedulerSnapshotCache(null, {
      freshTtlMs: options.snapshotFreshTtlMs ?? 2_000,
      staleTtlMs: options.snapshotStaleTtlMs ?? 10_000,
    })
    this.#getDb =
      typeof options.getDb === 'function' ? options.getDb : () => (isDbOpen() ? getDb() : options.apiKeyStore?.db)
    this.#getVms =
      typeof options.getVms === 'function'
        ? options.getVms
        : () => {
            if (!this.#cfg?.paths?.project) return []
            try {
              return listVms(this.#cfg.paths.project) || []
            } catch {
              return []
            }
          }
    this.#getRoutingConfig =
      typeof options.getRoutingConfig === 'function' ? options.getRoutingConfig : () => options.routingConfig || {}
    this.#settings = options.settings || null
    this.#apiKeyStore = options.apiKeyStore || null
    this.#apiEndpointStore = options.apiEndpointStore || null
    this.#accountQuota = options.accountQuota || null
    this.#codexRuntimeStore = options.codexRuntimeStore || null
    this.#dailySessionGate = options.dailySessionGate || null
    this.#poolScheduler = options.poolScheduler || null
    this.#geminiScheduler = options.geminiScheduler || null
    this.#geminiSlotPrefs = options.geminiSlotPrefs || null
    this.#geminiOwnersRepo = options.geminiOwnersRepo || null
    this.#cragSubscription = options.cragSubscription || null
    this.#geminiCragSubscription = options.geminiCragSubscription || null
    this.#proxyPool = options.proxyPool || null
    this.#hostMemoryPressure = options.hostMemoryPressure || null
    this.#resetSlotKernel = typeof options.resetSlotKernel === 'function' ? options.resetSlotKernel : null
    if (typeof options.onStickyDeleted === 'function') {
      this.#stickyCleanupHooks.add(options.onStickyDeleted)
    }
    this.#externalLoadProvider =
      typeof options.getExternalInFlight === 'function'
        ? options.getExternalInFlight
        : options.foreignLoad
          ? () => options.foreignLoad.snapshot?.()?.vms || {}
          : null

    this.#telemetryIntervalMs =
      options.telemetryIntervalMs != null
        ? Math.max(0, Number(options.telemetryIntervalMs))
        : DEFAULT_TELEMETRY_INTERVAL_MS
    this.#telemetryFullHeartbeatMs =
      options.telemetryFullHeartbeatMs != null
        ? Math.max(0, Number(options.telemetryFullHeartbeatMs))
        : DEFAULT_TELEMETRY_FULL_HEARTBEAT_MS
    this.#autoTierCheckIntervalMs =
      options.autoTierCheckIntervalMs != null
        ? Math.max(0, Number(options.autoTierCheckIntervalMs))
        : DEFAULT_AUTO_TIER_CHECK_INTERVAL_MS
    this.#drainIntervalMs =
      options.drainIntervalMs != null ? Math.max(50, Number(options.drainIntervalMs)) : DEFAULT_DRAIN_INTERVAL_MS
    this.#onError = typeof options.onError === 'function' ? options.onError : null

    const isStandby =
      options.isStandby !== undefined
        ? Boolean(options.isStandby)
        : options.role === 'standby' || (options.role === undefined && defaultStandbyFromEnv())

    if (options.client) {
      this.#client = options.client
      this.#ownsClient = false
    } else {
      this.#ownsClient = true
      this.#client = createSchedulerClient({
        cfg: this.#cfg,
        ...(options.clientOptions || {}),
        isStandby,
        drainIntervalMs: this.#drainIntervalMs,
        onBootstrap: isRustSchedulerTopologyOwner() ? null : (ctx) => this.#buildBootstrapPayload(ctx),
        onDrain: rustOwnsSchedulerState() ? null : (batch) => this.#persistDrainBatch(batch),
        onError: (err, info) => {
          this.#onError?.(err, info)
        },
      })
    }

    try {
      const cacheClient = getCacheRuntime()?.client
      if (cacheClient?.onInvalidate) {
        this.#unsubAuxInvalidate = cacheClient.onInvalidate((payload) => {
          const prefixes = Array.isArray(payload?.prefixes) ? payload.prefixes : []
          const keys = Array.isArray(payload?.keys) ? payload.keys : []
          if (
            prefixes.some(
              (p) => p === AUX_CACHE_PREFIX || p === 'sched:' || p === 'entity:' || p.startsWith('dash:'),
            ) ||
            keys.some((k) => k === AUX_ENDPOINTS_KEY || k === AUX_GEMINI_OWNERS_KEY)
          ) {
            this.invalidateAuxiliaryCaches()
          }
        })
      }
      this.#unsubLocalClearer = registerLocalCacheClearer(() => this.invalidateAuxiliaryCaches())
    } catch {}
  }

  /** Clear short-TTL L1 auxiliary caches (`api_endpoints`, `gemini_environment_owners`, `gemini_envs`). */
  invalidateAuxiliaryCaches({ tables = null, broadcast = false } = {}) {
    const set = Array.isArray(tables) && tables.length ? new Set(tables.map((t) => String(t).toLowerCase())) : null
    if (!set || set.has('api_endpoints') || set.has('api_endpoint_keys') || set.has('api_endpoint_models')) {
      this.#apiEndpointsCache = null
      this.#apiEndpointsInflight = null
    }
    if (!set || set.has('gemini_environment_owners')) {
      this.#geminiOwnerMapCache = null
      this.#geminiOwnersInflight = null
    }
    if (!set || set.has('gemini_envs') || set.has('gemini_environment_owners')) {
      this.#geminiEnvsCache = null
    }
    if (!set || set.has('scheduler_node_penalties')) {
      // Expire, do not drop: readers keep the previous rows until the next refresh lands.
      if (this.#activePenaltiesCache) this.#activePenaltiesCache.loadedAt = 0
      this.#activePenaltiesInflight = null
    }
    if (broadcast) {
      try {
        const client = getCacheRuntime()?.client
        client?.invalidate?.({ prefixes: [AUX_CACHE_PREFIX], broadcast: true })?.catch?.(() => {})
      } catch {}
    }
  }

  invalidateGeminiEnvsCache() {
    this.#geminiEnvsCache = null
  }

  invalidateLiveSnapshot() {
    this.#liveSnapshotCache = null
  }

  peekLiveSnapshot({ maxAgeMs = Infinity, now = Date.now() } = {}) {
    if (!this.#liveSnapshotCache) return null
    if (Number.isFinite(maxAgeMs) && maxAgeMs >= 0 && now - this.#liveSnapshotCache.fetchedAt > maxAgeMs) {
      return null
    }
    return this.#liveSnapshotCache.data || null
  }

  isPoolEnabled(poolId) {
    const p = this.#poolsById.get(String(poolId || ''))
    return p ? p.enabled !== false : true
  }

  isCompletelyUnavailable() {
    if (!this.#started) return true
    if (!this.#client || this.#client.stopped) return true
    if (typeof this.#client.isCompletelyUnavailable === 'function') {
      return Boolean(this.#client.isCompletelyUnavailable())
    }
    return false
  }

  async fetchLiveSnapshot({ force = false, maxAgeMs = 500, timeoutMs, allowStale = true } = {}) {
    if (!this.#started || this.#client.stopped) return null
    const now = Date.now()
    if (!force && this.#liveSnapshotCache && now - this.#liveSnapshotCache.fetchedAt < maxAgeMs) {
      return this.#liveSnapshotCache.data
    }
    const resolveResult = (outcome) => {
      if (outcome.fresh) return outcome.data
      return allowStale === false ? null : this.#liveSnapshotCache?.data || null
    }
    if (!force && this.#liveSnapshotInflight) {
      return resolveResult(await this.#liveSnapshotInflight)
    }
    const p = (async () => {
      try {
        const data = await this.#client.liveSnapshot({ timeoutMs })
        if (data && typeof data === 'object' && data.ok !== false && Array.isArray(data.nodes)) {
          this.#liveSnapshotCache = { data, fetchedAt: Date.now() }
          return { fresh: true, data }
        }
        return { fresh: false, data: null }
      } catch {
        return { fresh: false, data: null }
      } finally {
        if (this.#liveSnapshotInflight === p) this.#liveSnapshotInflight = null
      }
    })()
    this.#liveSnapshotInflight = p
    return resolveResult(await p)
  }

  async fetchAuthoritativeLiveSnapshot({ timeoutMs } = {}) {
    if (!this.#started || this.#client.stopped) {
      return { ok: false, snapshot: null, reason: 'scheduler_stopped' }
    }
    const snap = await this.fetchLiveSnapshot({ force: true, allowStale: false, timeoutMs })
    if (snap && snap.ok !== false && Array.isArray(snap.nodes)) {
      return { ok: true, snapshot: snap, reason: null }
    }
    return { ok: false, snapshot: null, reason: 'live_snapshot_unavailable' }
  }

  liveNodeState(nodeKey, now = Date.now()) {
    const key = String(nodeKey || '').trim()
    if (!key) return null
    const live = this.peekLiveSnapshot({ now })
    const node = Array.isArray(live?.nodes) ? live.nodes.find((n) => n?.node_key === key) : null
    if (node) {
      const nodeUntil = Number(node.node_cooldown_until_ms) || 0
      const cooldownLeftMs = Number(node.cooldown_left_ms) || (nodeUntil > now ? nodeUntil - now : 0)
      const inCooldown = cooldownLeftMs > 0 || nodeUntil > now
      const modelCooldowns = Array.isArray(node.model_cooldowns)
        ? node.model_cooldowns.filter((m) => m && (Number(m.cooldown_until_ms) > now || Number(m.cooldown_left_ms) > 0))
        : []
      return {
        node_key: key,
        main_pool: node.main_pool || null,
        availability_state:
          node.availability_state ||
          (node.schedulable !== false && !node.permanent_unschedulable ? 'available' : 'unavailable'),
        restricted: Boolean(node.restricted),
        restrict_reasons: Array.isArray(node.restrict_reasons) ? node.restrict_reasons : [],
        unavailable_reasons: Array.isArray(node.unavailable_reasons) ? node.unavailable_reasons : [],
        restriction_until_ms: Number(node.restriction_until_ms) || null,
        effective_sub_weight: Number(node.effective_sub_weight) || null,
        schedulable: node.schedulable !== false && !node.permanent_unschedulable,
        permanent_unschedulable: Boolean(node.permanent_unschedulable),
        permanent_reason: node.permanent_reason || null,
        unschedulable_reason: node.permanent_reason || node.unschedulable_reason || null,
        in_cooldown: inCooldown,
        cooldown_until_ms: nodeUntil > now ? nodeUntil : cooldownLeftMs > 0 ? now + cooldownLeftMs : 0,
        cooldown_left_ms: Math.max(0, cooldownLeftMs),
        cooldown_reason: node.node_cooldown_reason || null,
        model_cooldowns: modelCooldowns,
        consecutive_failures: Number(node.consecutive_failures) || 0,
        probe_in_flight: Boolean(node.probe_in_flight),
        in_flight: Number(node.in_flight) || 0,
        max_concurrency: Number(node.max_concurrency) || 0,
        max_sessions: Number(node.max_sessions) || 0,
        sessions: Array.isArray(node.sessions) ? node.sessions : [],
        health_mode: node.health_mode ?? null,
        health_verdict: node.health_verdict ?? null,
        source: 'rust-live',
      }
    }
    const db = this.#resolveDb()
    const pgPool = this.#resolvePgPool(db)
    if (pgPool && typeof pgPool.query === 'function') {
      this.#activePenaltiesObserved = true
      const ttlMs = this.#auxCacheTtlMs > 0 ? this.#auxCacheTtlMs : 2_000
      const cache = this.#activePenaltiesCache
      if (!cache || Date.now() - cache.loadedAt >= ttlMs) {
        void this.refreshActiveNodePenaltiesAsync(now).catch(() => {})
      }
    }
    const penalties = this.#activePenaltiesCache?.rows
    if (Array.isArray(penalties)) {
      const parsed = parseNodeKey(key)
      const row = penalties.find(
        (p) =>
          p.node_type === parsed?.node_type &&
          p.node_id === parsed?.node_id &&
          (p.model_scope === '*' || p.model_scope === '') &&
          Number(p.cooldown_until_ms) > now,
      )
      if (row) {
        const untilMs = Number(row.cooldown_until_ms) || 0
        const reason = row.reason || row.cooldown_reason || null
        const permanent = untilMs >= PERMANENT_PENALTY_THRESHOLD_MS
        return {
          node_key: key,
          schedulable: !permanent,
          permanent_unschedulable: permanent,
          permanent_reason: permanent ? reason : null,
          unschedulable_reason: permanent ? reason : null,
          in_cooldown: true,
          cooldown_until_ms: untilMs,
          cooldown_left_ms: Math.max(0, untilMs - now),
          cooldown_reason: reason,
          consecutive_failures: 0,
          probe_in_flight: false,
          in_flight: 0,
          max_concurrency: 0,
          max_sessions: 0,
          sessions: [],
          source: 'rust-penalty',
        }
      }
    }
    return null
  }

  #stickyMapKey(binding) {
    return `${binding?.scope_kind || ''}\0${binding?.pool_id || ''}\0${binding?.model_family || ''}\0${binding?.identity_id || ''}`
  }

  #applyStickyCacheBatch(batch) {
    for (const s of batch?.sticky_upserts || []) {
      const nodeKey = s.node_key || formatNodeKey(s.node_type, s.node_id)
      this.#liveStickyBindings.set(this.#stickyMapKey(s), {
        ...s,
        node_key: nodeKey,
      })
    }
    for (const d of batch?.sticky_deletes || []) {
      this.#liveStickyBindings.delete(this.#stickyMapKey(d))
    }
  }

  #pruneStickyCache(filter = {}) {
    const removedSessionIds = []
    if (filter.allowAll || filter.all) {
      for (const b of this.#liveStickyBindings.values()) {
        if (b?.scope_kind === 'session' && b?.identity_id) removedSessionIds.push(b.identity_id)
      }
      this.#liveStickyBindings.clear()
      return removedSessionIds
    }
    const nodeKey =
      filter.node_key || (filter.node_type && filter.node_id ? formatNodeKey(filter.node_type, filter.node_id) : null)
    for (const [k, b] of this.#liveStickyBindings.entries()) {
      if (filter.pool_id && b.pool_id !== String(filter.pool_id)) continue
      if (filter.scope_kind && b.scope_kind !== String(filter.scope_kind)) continue
      if (filter.model_family && b.model_family !== String(filter.model_family)) continue
      if (filter.identity_id && String(b.identity_id || '') !== String(filter.identity_id)) continue
      if (
        filter.machine_id &&
        !(
          b.machine_id === String(filter.machine_id) ||
          (b.scope_kind === 'machine' && b.identity_id === String(filter.machine_id))
        )
      ) {
        continue
      }
      if (filter.session_id && !(b.scope_kind === 'session' && b.identity_id === String(filter.session_id))) continue
      if (nodeKey && (b.node_key || formatNodeKey(b.node_type, b.node_id)) !== String(nodeKey)) continue
      if (b?.scope_kind === 'session' && b?.identity_id) removedSessionIds.push(b.identity_id)
      this.#liveStickyBindings.delete(k)
    }
    return removedSessionIds
  }

  get client() {
    return this.#client
  }

  get isStandby() {
    return this.#client.isStandby
  }

  get role() {
    return this.#client.role
  }

  get configVersion() {
    return this.#configVersion
  }

  get controllerEpoch() {
    return this.#client.controllerEpoch
  }

  get ready() {
    return this.#started && !this.#client.stopped
  }

  get lastSnapshot() {
    return this.#lastSnapshot
  }

  setExternalLoadProvider(fn) {
    this.#externalLoadProvider = typeof fn === 'function' ? fn : null
  }

  registerStickyCleanupHook(fn) {
    if (typeof fn !== 'function') return () => {}
    this.#stickyCleanupHooks.add(fn)
    return () => {
      this.#stickyCleanupHooks.delete(fn)
    }
  }

  setResetSlotKernelHandler(fn) {
    this.#resetSlotKernel = typeof fn === 'function' ? fn : null
  }

  #resolveDb() {
    try {
      return this.#getDb?.() || null
    } catch {
      return null
    }
  }

  #resolveGeminiScheduler() {
    return typeof this.#geminiScheduler === 'function' ? this.#geminiScheduler() : this.#geminiScheduler
  }

  #resolvePoolScheduler() {
    return typeof this.#poolScheduler === 'function' ? this.#poolScheduler() : this.#poolScheduler
  }

  #resolveProxyPool() {
    return typeof this.#proxyPool === 'function' ? this.#proxyPool() : this.#proxyPool
  }

  #resolvePgPool(db = this.#resolveDb()) {
    if (this.#pgPool) return this.#pgPool
    if (db?.engine === 'postgres') return getPgPool() || null
    return null
  }

  #resolveRuntimeRepo() {
    return this.#accountQuota?.runtimeRepo || this.#resolvePoolScheduler()?.runtimeRepo || null
  }

  #resolveSnapshotCache(db = this.#resolveDb()) {
    const runtimeRepo = this.#resolveRuntimeRepo()
    const target =
      this.#schedulerCache ||
      (db && isDbOpen() && db === getDb() ? getCacheRuntime().scheduler : this.#localSnapshotCache)
    if (runtimeRepo !== this.#lastRuntimeRepo) {
      this.#lastRuntimeRepo = runtimeRepo
      target?.invalidateSchedulingSnapshot?.({ broadcast: false })
    }
    return target
  }

  #candidateClaudeVms(vmsHint = null) {
    if (Array.isArray(vmsHint)) {
      return vmsHint.filter((vm) => vm?.id && !isCodexVm(vm))
    }
    const out = []
    for (const [nodeKey, nodeCfg] of this.#nodesByKey.entries()) {
      if (nodeCfg.node_type !== 'claude_vm') continue
      const inv = this.#inventoryByKey.get(nodeKey)
      if (inv?.item?.id) out.push(inv.item)
    }
    return out
  }

  #resolveCodexRuntimeStore() {
    return this.#codexRuntimeStore || getActiveCodexRuntimeStore() || null
  }

  #resolveDailySessionGate() {
    return typeof this.#dailySessionGate === 'function' ? this.#dailySessionGate() : this.#dailySessionGate || null
  }

  #resolveClaudeVmById(vmId) {
    const id = String(vmId || '').trim()
    if (!id) return null
    const live = (this.#getVms() || []).find((vm) => vm?.id === id && !isCodexVm(vm))
    if (live) return live
    const inv = this.#inventoryByKey.get(formatNodeKey('claude_vm', id))?.item
    return inv && !isCodexVm(inv) ? inv : null
  }

  #resolveClaudeSiblingVms(vm, fallbackNodeKey = '') {
    const targets = new Map()
    const targetAccountKey = vm ? resolveAccountSessionKey(vm) : ''
    if (targetAccountKey) {
      for (const candidate of this.#getVms() || []) {
        if (!candidate?.id || isCodexVm(candidate)) continue
        if (resolveAccountSessionKey(candidate) !== targetAccountKey) continue
        targets.set(formatNodeKey('claude_vm', candidate.id), candidate)
      }
      for (const [key, rec] of this.#inventoryByKey.entries()) {
        if (!key.startsWith('claude_vm:') || targets.has(key)) continue
        const candidate = rec?.item
        if (!candidate || isCodexVm(candidate)) continue
        if (resolveAccountSessionKey(candidate) !== targetAccountKey) continue
        targets.set(key, candidate)
      }
    }
    if (fallbackNodeKey && !targets.has(fallbackNodeKey)) {
      targets.set(fallbackNodeKey, vm || null)
    }
    return targets
  }

  #pushDailySessionsUsedTelemetry(vm, nodeKey, now = Date.now()) {
    if (!nodeKey || this.#client?.stopped) return
    if (resolveRustDataplaneOwnedPlatforms().anthropic) return
    const dailyGate = this.#resolveDailySessionGate()
    if (!dailyGate) return
    const targets = this.#resolveClaudeSiblingVms(vm, nodeKey)
    const updates = []
    for (const [targetKey, targetVm] of targets.entries()) {
      const st = targetVm ? dailyGate.statusForVm?.(targetVm, now) : null
      if (!st) continue
      updates.push({
        node_key: targetKey,
        daily_sessions_used: Number(st.used) || 0,
      })
    }
    if (!updates.length) return
    for (const u of updates) {
      if (u?.node_key) this.#lastPushedTelemetryByKey.delete(u.node_key)
    }
    if (typeof this.#client?.enqueueTelemetry === 'function') {
      try {
        this.#client.enqueueTelemetry(updates)
        return
      } catch {}
    }
    if (typeof this.#client?.pushTelemetry === 'function') {
      void this.#client.pushTelemetry(updates).catch(() => {})
    }
  }

  #trackDailySessionLease(res, req) {
    if (resolveRustDataplaneOwnedPlatforms().anthropic) return
    const dailyGate = this.#resolveDailySessionGate()
    if (!dailyGate || !res?.lease_id) return
    if (!shouldGateSchedulerLease(req, res)) return
    const nodeId = String(res?.selected_node?.node_id || '').trim()
    const nodeKey = String(res?.selected_node?.node_key || formatNodeKey('claude_vm', nodeId)).trim()
    const vm = nodeId ? this.#resolveClaudeVmById(nodeId) : null
    if (!vm) return
    this.#dailySessionLeases.set(String(res.lease_id), {
      vm,
      nodeKey,
      sessionId: req.session_id,
    })
  }

  #clearDailySessionLease(leaseId) {
    const id = String(leaseId || '').trim()
    if (!id) return
    this.#dailySessionLeases.delete(id)
  }

  #clearTrackedDailySessionLeases() {
    this.#dailySessionLeases.clear()
  }

  #resolveCodexRuntime(vmId, snapshot = null) {
    if (!vmId) return null
    const id = String(vmId)
    const store = this.#resolveCodexRuntimeStore()
    const fromStore = store?.get?.(id) || null
    const fromSnap = snapshot?.byCodexRuntimeByVmId?.get?.(id) || null
    if (fromStore && fromSnap) {
      if (fromSnap.updated_at && fromStore.updated_at && fromSnap.updated_at > fromStore.updated_at) {
        return fromSnap
      }
      return fromStore
    }
    return fromStore || fromSnap || null
  }

  #buildSnapshotFromParts(
    byAccountId,
    byVmId,
    { authoritative = false, vmsHint = null, byCodexRuntimeByVmId = null } = {},
  ) {
    const projectRoot = this.#cfg?.paths?.project || ''
    const accountIdByVmId = new Map()
    const claudeVms = this.#candidateClaudeVms(vmsHint)

    if (!authoritative && byAccountId.size === 0 && this.#accountQuota) {
      const lookup = buildAccountLookup(this.#accountQuota)
      for (const [id, acc] of lookup.byId) {
        if (!byAccountId.has(id)) {
          byAccountId.set(id, { account: acc, state: null, runtime: null })
        }
      }
    }

    for (const item of claudeVms) {
      const vmId = String(item.id)
      let raw = byVmId.get(vmId) || null
      if (!raw && projectRoot) {
        raw = this.#rawVm(item, { strict: true })
        if (raw) byVmId.set(vmId, raw)
      }
      const effectiveVm = raw || item
      const accountId = accountIdOf(effectiveVm, projectRoot || null)
      if (accountId) {
        const key = String(accountId)
        accountIdByVmId.set(vmId, key)
        if (!authoritative) {
          const existing = byAccountId.get(key)
          if (!existing?.account) {
            const acc = rawAccountForVm(this.#accountQuota, effectiveVm, key)
            if (acc || existing) {
              const st = existing?.state ?? existing?.runtime ?? null
              byAccountId.set(key, { account: acc || null, state: st, runtime: st })
            }
          }
        }
      }
    }

    const codexRuntimes = byCodexRuntimeByVmId instanceof Map ? byCodexRuntimeByVmId : new Map()
    if (codexRuntimes.size === 0) {
      const store = this.#resolveCodexRuntimeStore()
      const storeMap = store?.allMap?.()
      if (storeMap instanceof Map) {
        for (const [k, v] of storeMap) codexRuntimes.set(k, v)
      }
    }

    return {
      byAccountId,
      byVmId,
      accountIdByVmId,
      byCodexRuntimeByVmId: codexRuntimes,
      authoritative,
    }
  }

  #loadSchedulingSnapshotSync({ vmsHint = null } = {}) {
    const runtimeRepo = this.#resolveRuntimeRepo()
    const projectRoot = this.#cfg?.paths?.project || ''
    const byVmId = new Map()
    let byAccountId = new Map()
    let byCodexRuntimeByVmId = new Map()
    let authoritative = false

    if (typeof runtimeRepo?.listAllSnapshots === 'function') {
      try {
        byAccountId = runtimeRepo.listAllSnapshots()
        authoritative = Boolean(runtimeRepo.db)
      } catch {
        byAccountId = new Map()
      }
    } else if (typeof runtimeRepo?.schedulingSnapshot === 'function') {
      const claudeVms = this.#candidateClaudeVms(vmsHint)
      const ids = []
      const seen = new Set()
      for (const item of claudeVms) {
        const vmId = String(item.id)
        let raw = null
        if (projectRoot) {
          raw = this.#rawVm(item, { strict: true })
          if (raw) byVmId.set(vmId, raw)
        }
        const acctId = accountIdOf(raw || item, projectRoot || null)
        if (acctId && !seen.has(String(acctId))) {
          seen.add(String(acctId))
          ids.push(String(acctId))
        }
      }
      if (ids.length) {
        try {
          const snaps = runtimeRepo.schedulingSnapshot(ids)
          if (snaps instanceof Map) {
            for (const [k, v] of snaps) {
              if (!k) continue
              const st = v?.state ?? v?.runtime ?? null
              byAccountId.set(String(k), { account: v?.account ?? null, state: st, runtime: st })
            }
          }
        } catch {}
      }
    } else if (typeof runtimeRepo?.list === 'function') {
      try {
        for (const row of runtimeRepo.list() || []) {
          if (row?.account_id) {
            byAccountId.set(String(row.account_id), { account: null, state: row, runtime: row })
          }
        }
      } catch {}
    }

    const store = this.#resolveCodexRuntimeStore()
    if (store?.allMap) {
      byCodexRuntimeByVmId = store.allMap()
    } else {
      const db = this.#resolveDb()
      if (db && db.engine !== 'postgres') {
        try {
          byCodexRuntimeByVmId = new CodexRuntimeRepo(db).listMap()
        } catch {}
      }
    }

    return this.#buildSnapshotFromParts(byAccountId, byVmId, { authoritative, vmsHint, byCodexRuntimeByVmId })
  }

  async #loadSchedulingSnapshotAsync({ vmsHint = null } = {}) {
    const db = this.#resolveDb()
    const pgPool = this.#resolvePgPool(db)
    const runtimeRepo = this.#resolveRuntimeRepo()

    if (pgPool && typeof pgPool.query === 'function' && (!runtimeRepo || runtimeRepo.db)) {
      const store = this.#resolveCodexRuntimeStore()
      const loadCodex = Boolean(
        this.#hasCodexNodes || store || (Array.isArray(vmsHint) && vmsHint.some((v) => isCodexVm(v))),
      )
      const [byAccountId, byVmId, byCodexRuntimeByVmId] = await Promise.all([
        listAllSnapshotsAsync(pgPool),
        listAllVmsAsync(pgPool),
        loadCodex ? listAllCodexRuntimeAsync(pgPool).catch(() => new Map()) : Promise.resolve(new Map()),
      ])
      if (loadCodex && byCodexRuntimeByVmId.size > 0) {
        store?.adoptSnapshot?.(byCodexRuntimeByVmId)
      }
      return this.#buildSnapshotFromParts(byAccountId, byVmId, {
        authoritative: true,
        vmsHint,
        byCodexRuntimeByVmId,
      })
    }
    return this.#loadSchedulingSnapshotSync({ vmsHint })
  }

  async #ensureSchedulingSnapshotAsync({ vmsHint = null, forceRefresh = false } = {}) {
    const cache = this.#resolveSnapshotCache()
    return cache.getSchedulingSnapshotAsync(() => this.#loadSchedulingSnapshotAsync({ vmsHint }), { forceRefresh })
  }

  #getOrWarmSnapshotForRequest(params = {}) {
    if (params.apiKeyScope || params.api_key_scope) return null
    const model = String(params.model || '').trim()
    if (!model) return null
    const pinNodeKey = params.pinNodeKey ?? params.pin_node_key ?? null
    if (pinNodeKey) return null
    const nodeTypes = params.nodeTypes || params.node_types || null
    const wantClaude = !Array.isArray(nodeTypes) || nodeTypes.length === 0 || nodeTypes.includes('claude_vm')
    const wantCodex = !Array.isArray(nodeTypes) || nodeTypes.length === 0 || nodeTypes.includes('codex_vm')
    if (
      this.#nodesByKey.size === 0 ||
      ((!wantClaude || !this.#hasClaudeNodes) && (!wantCodex || !this.#hasCodexNodes))
    ) {
      return null
    }

    const db = this.#resolveDb()
    const cache = this.#resolveSnapshotCache(db)
    const asyncLoader = () => this.#loadSchedulingSnapshotAsync()
    const peek = cache.peekSchedulingSnapshot({ asyncRefresher: asyncLoader })
    if (peek.hit) return peek.snapshot

    const pgPool = this.#resolvePgPool(db)
    if ((pgPool && typeof pgPool.query === 'function') || cache.cache?.hasRedis) {
      return cache.getSchedulingSnapshotAsync(asyncLoader)
    }
    return cache.getSchedulingSnapshotSync(() => this.#loadSchedulingSnapshotSync(), {
      asyncRefresher: asyncLoader,
    })
  }

  #shouldCacheEndpoints(pgPool = this.#resolvePgPool()) {
    if (this.#auxCacheTtlMs <= 0) return false
    if (this.#auxCacheExplicit) return true
    return Boolean(pgPool || this.#apiEndpointStore?.db || this.#apiEndpointStore?.repo?.db)
  }

  #shouldCacheGeminiOwners(pgPool = this.#resolvePgPool()) {
    if (this.#auxCacheTtlMs <= 0) return false
    if (this.#auxCacheExplicit) return true
    return Boolean(pgPool || this.#geminiOwnersRepo?.db || (this.#resolveDb() && isDbOpen()))
  }

  #shouldCacheGeminiEnvs(pgPool = this.#resolvePgPool()) {
    if (this.#auxCacheTtlMs <= 0) return false
    if (this.#auxCacheExplicit) return true
    return Boolean(pgPool)
  }

  #loadGeminiEnvs({ forceRefresh = false, now = Date.now() } = {}) {
    const gSched = this.#resolveGeminiScheduler()
    if (!gSched) return []
    const cacheable = this.#shouldCacheGeminiEnvs()
    const ttlMs = Math.min(this.#auxCacheTtlMs, DEFAULT_GEMINI_ENVS_TTL_MS)
    if (cacheable && !forceRefresh && this.#geminiEnvsCache && now - this.#geminiEnvsCache.loadedAt < ttlMs) {
      return this.#geminiEnvsCache.value
    }
    try {
      const list = gSched.listEnvironments?.() || gSched.snapshot?.()?.accounts || []
      const result = Array.isArray(list) ? list : []
      // Never cache an empty list: when vm2api-gemini boots or recovers after startup/standby,
      // newly discovered environments must become visible to ConfigSnapshot immediately.
      if (cacheable && result.length > 0) {
        this.#geminiEnvsCache = { value: result, loadedAt: now }
      } else if (result.length === 0) {
        this.#geminiEnvsCache = null
      }
      return result
    } catch {
      return []
    }
  }

  #geminiTurnBinding(env) {
    return env.auth_method === 'api_key' ? { api_key: true, resources: [] } : { resources: [] }
  }

  #collectGeminiMembersById(envs = null) {
    const list = Array.isArray(envs) ? envs : this.#loadGeminiEnvs({ forceRefresh: false })
    const map = new Map()
    for (const env of list) {
      const nodeId = String(env?.id || env?.name || '').trim()
      if (!nodeId) continue
      const enabled = env?.enabled !== false && env?.disabled !== true && env?.auth_state !== 'disabled'
      map.set(nodeId, enabled)
    }
    return map
  }

  #needsGeminiMembersConfigSync(envs) {
    const prev = this.#lastGeminiMembersById
    if (!prev) return false
    const cur = this.#collectGeminiMembersById(envs)
    if (cur.size !== prev.size) return true
    for (const env of envs) {
      const id = String(env?.id ?? env?.env_id ?? env?.name ?? '').trim()
      if (!id) continue
      const key = formatNodeKey('gemini_env', id)
      const binding = this.#lastSnapshot?.gemini_turn_bindings?.[key]
      if (!binding) return true
      const current = this.#geminiTurnBinding(env)
      if (binding.api_key !== current.api_key || binding.resources?.join() !== current.resources?.join()) return true
    }
    for (const [nodeId, enabled] of cur) {
      if (!prev.has(nodeId)) return true
      // Telemetry alone cannot re-enable a member marked `enabled: false` in ConfigSnapshot.
      // Leaving `true -> false` to telemetry preserves `not_schedulable/disabled` affinity notes
      // without unnecessary config_version bumps.
      if (enabled && prev.get(nodeId) === false) return true
    }
    return false
  }

  #loadGeminiOwnerMap({ forceRefresh = false, now = Date.now() } = {}) {
    if (!this.#geminiOwnersRepo) return null
    const cacheable = this.#shouldCacheGeminiOwners()
    if (
      cacheable &&
      !forceRefresh &&
      this.#geminiOwnerMapCache &&
      now - this.#geminiOwnerMapCache.loadedAt < this.#auxCacheTtlMs
    ) {
      return this.#geminiOwnerMapCache.value
    }
    try {
      const map = this.#geminiOwnersRepo?.ownerMap?.() || null
      if (cacheable) this.#geminiOwnerMapCache = { value: map, loadedAt: now }
      return map
    } catch {
      return null
    }
  }

  #loadApiEndpoints({ forceRefresh = false, now = Date.now() } = {}) {
    if (!this.#apiEndpointStore) return []
    const cacheable = this.#shouldCacheEndpoints()
    if (
      cacheable &&
      !forceRefresh &&
      this.#apiEndpointsCache &&
      now - this.#apiEndpointsCache.loadedAt < this.#auxCacheTtlMs
    ) {
      return this.#apiEndpointsCache.value
    }
    try {
      const list = this.#apiEndpointStore?.listRaw?.() ?? this.#apiEndpointStore?.list?.() ?? []
      const result = Array.isArray(list) ? list : []
      if (cacheable) this.#apiEndpointsCache = { value: result, loadedAt: now }
      return result
    } catch {
      return []
    }
  }

  async #queryApiEndpointsPgAsync(pgPool) {
    const epRes = await pgPool.query(
      `SELECT id, name, disabled, prefix, base_url, headers_json, disable_cooling,
              priority, kind, protocol, risk_review_enabled, body_policy,
              owner_user_id, created_at, updated_at
       FROM api_endpoints
       ORDER BY priority DESC, created_at, id`,
    )
    const epRows = epRes?.rows || []
    if (!epRows.length) return []
    const epIds = epRows.map((r) => String(r.id))
    const [keysRes, modelsRes] = await Promise.all([
      pgPool.query(
        `SELECT id, endpoint_id, proxy_url, proxy_id, disabled, cooldown_until, created_at
         FROM api_endpoint_keys
         WHERE endpoint_id = ANY($1::text[])
         ORDER BY created_at, id`,
        [epIds],
      ),
      pgPool.query(
        `SELECT id, endpoint_id, sort, upstream_name, alias, image, thinking_levels_json
         FROM api_endpoint_models
         WHERE endpoint_id = ANY($1::text[])
         ORDER BY sort, id`,
        [epIds],
      ),
    ])
    const keysByEp = new Map()
    for (const k of keysRes?.rows || []) {
      const eid = String(k.endpoint_id)
      let list = keysByEp.get(eid)
      if (!list) {
        list = []
        keysByEp.set(eid, list)
      }
      list.push({
        id: k.id,
        endpoint_id: k.endpoint_id,
        proxy_url: k.proxy_url || '',
        proxy_id: k.proxy_id || '',
        disabled: Boolean(k.disabled),
        cooldown_until: k.cooldown_until || null,
        created_at: k.created_at,
      })
    }
    const modelsByEp = new Map()
    for (const m of modelsRes?.rows || []) {
      const eid = String(m.endpoint_id)
      let list = modelsByEp.get(eid)
      if (!list) {
        list = []
        modelsByEp.set(eid, list)
      }
      let levels = null
      try {
        levels = m.thinking_levels_json ? JSON.parse(m.thinking_levels_json) : null
      } catch {
        levels = null
      }
      list.push({
        id: m.id,
        endpoint_id: m.endpoint_id,
        sort: Number(m.sort) || 0,
        name: m.upstream_name,
        alias: m.alias,
        image: Boolean(m.image),
        thinking: levels ? { levels } : undefined,
      })
    }
    return epRows.map((row) => {
      let headers = {}
      try {
        headers = row.headers_json ? JSON.parse(row.headers_json) : {}
      } catch {
        headers = {}
      }
      return {
        id: row.id,
        name: row.name,
        disabled: Boolean(row.disabled),
        prefix: row.prefix || '',
        base_url: row.base_url,
        headers,
        disable_cooling: Boolean(row.disable_cooling),
        priority: Number(row.priority) || 0,
        kind: row.kind || 'custom',
        protocol: row.protocol || 'anthropic',
        risk_review_enabled: Boolean(row.risk_review_enabled),
        body_policy: row.body_policy === 'persona' ? 'persona' : 'caller',
        owner_user_id: row.owner_user_id ? String(row.owner_user_id).trim() || null : null,
        created_at: row.created_at,
        updated_at: row.updated_at,
        api_key_entries: keysByEp.get(String(row.id)) || [],
        models: modelsByEp.get(String(row.id)) || [],
      }
    })
  }

  async #ensureApiEndpointsAsync(pgPool, { forceRefresh = false, now = Date.now() } = {}) {
    if (!this.#apiEndpointStore) return []
    if (!pgPool || typeof pgPool.query !== 'function') {
      return this.#loadApiEndpoints({ forceRefresh, now })
    }
    // Preserve custom non-DB test mocks (e.g. `{ listRaw: () => fx.endpoints }`)
    const storeDb = this.#apiEndpointStore?.db || this.#apiEndpointStore?.repo?.db || null
    if (!storeDb && !this.#auxCacheExplicit) {
      return this.#loadApiEndpoints({ forceRefresh, now })
    }
    if (
      !forceRefresh &&
      this.#auxCacheTtlMs > 0 &&
      this.#apiEndpointsCache &&
      now - this.#apiEndpointsCache.loadedAt < this.#auxCacheTtlMs
    ) {
      return this.#apiEndpointsCache.value
    }
    if (!forceRefresh && this.#apiEndpointsInflight) return this.#apiEndpointsInflight

    const p = (async () => {
      const client = getCacheRuntime()?.client
      if (!forceRefresh && this.#auxCacheTtlMs > 0 && client?.enabled && client.hasRedis) {
        try {
          const hit = await client.get(AUX_ENDPOINTS_KEY, {
            useL2: true,
            prefixes: [AUX_CACHE_PREFIX],
            maxL1TtlMs: this.#auxCacheTtlMs,
          })
          if (hit?.hit && Array.isArray(hit.value)) {
            this.#apiEndpointsCache = { value: hit.value, loadedAt: Date.now() }
            return hit.value
          }
        } catch {}
      }
      const list = await this.#queryApiEndpointsPgAsync(pgPool)
      const loadedAt = Date.now()
      this.#apiEndpointsCache = { value: list, loadedAt }
      if (this.#auxCacheTtlMs > 0 && client?.enabled && client.hasRedis) {
        client
          .set(AUX_ENDPOINTS_KEY, list, {
            ttlMs: this.#auxCacheTtlMs,
            l1TtlMs: this.#auxCacheTtlMs,
            prefixes: [AUX_CACHE_PREFIX],
          })
          .catch(() => {})
      }
      return list
    })().finally(() => {
      if (this.#apiEndpointsInflight === p) this.#apiEndpointsInflight = null
    })
    this.#apiEndpointsInflight = p
    return p
  }

  async #ensureGeminiOwnerMapAsync(pgPool, { forceRefresh = false, now = Date.now() } = {}) {
    if (!this.#geminiOwnersRepo) return null
    if (!pgPool || typeof pgPool.query !== 'function') {
      return this.#loadGeminiOwnerMap({ forceRefresh, now })
    }
    if (
      !forceRefresh &&
      this.#auxCacheTtlMs > 0 &&
      this.#geminiOwnerMapCache &&
      now - this.#geminiOwnerMapCache.loadedAt < this.#auxCacheTtlMs
    ) {
      return this.#geminiOwnerMapCache.value
    }
    if (!forceRefresh && this.#geminiOwnersInflight) return this.#geminiOwnersInflight

    const p = (async () => {
      const client = getCacheRuntime()?.client
      if (!forceRefresh && this.#auxCacheTtlMs > 0 && client?.enabled && client.hasRedis) {
        try {
          const hit = await client.get(AUX_GEMINI_OWNERS_KEY, {
            useL2: true,
            prefixes: [AUX_CACHE_PREFIX],
            maxL1TtlMs: this.#auxCacheTtlMs,
          })
          if (hit?.hit && Array.isArray(hit.value)) {
            const restored = new Map(hit.value)
            this.#geminiOwnerMapCache = { value: restored, loadedAt: Date.now() }
            return restored
          }
        } catch {}
      }
      const res = await pgPool.query('SELECT env_id, owner_user_id FROM gemini_environment_owners')
      const out = new Map()
      for (const row of res?.rows || []) {
        const envId = String(row?.env_id || '').trim()
        const owner = String(row?.owner_user_id || '').trim()
        if (envId && owner) out.set(envId, owner)
      }
      this.#geminiOwnerMapCache = { value: out, loadedAt: Date.now() }
      if (this.#auxCacheTtlMs > 0 && client?.enabled && client.hasRedis) {
        client
          .set(AUX_GEMINI_OWNERS_KEY, [...out.entries()], {
            ttlMs: this.#auxCacheTtlMs,
            l1TtlMs: this.#auxCacheTtlMs,
            prefixes: [AUX_CACHE_PREFIX],
          })
          .catch(() => {})
      }
      return out
    })().finally(() => {
      if (this.#geminiOwnersInflight === p) this.#geminiOwnersInflight = null
    })
    this.#geminiOwnersInflight = p
    return p
  }

  /**
   * Build the authoritative Rust `ConfigSnapshot` covering:
   * - Global Anthropic prompt policy
   * - All DB `scheduler_pools` & `scheduler_pool_members`
   * - Synthesized virtual default pools for seamless `legacy_scope` / master traffic
   * - All `claude_vm`, `codex_vm`, `gemini_env`, and `api_endpoint` nodes
   * - Trusted JEV downgrade pool IDs
   */
  buildConfigSnapshot({
    configVersion = null,
    dbPools: explicitDbPools = null,
    snapshot: schedSnap = null,
    riskAuditPolicy: explicitRiskAuditPolicy = undefined,
  } = {}) {
    const version = configVersion != null ? Number(configVersion) : Math.max(1, this.#configVersion || 1)
    const routing = this.#getRoutingConfig() || {}
    const poolRouting = routing.pool || {}
    const concRouting = routing.concurrency || {}
    const db = this.#resolveDb()

    let dbPools = Array.isArray(explicitDbPools) ? explicitDbPools : []
    if (!Array.isArray(explicitDbPools) && db) {
      try {
        dbPools = new SchedulerPoolsRepo(db).list()
      } catch {
        dbPools = []
      }
    }

    const vms = this.#getVms() || []
    const acctLookup =
      schedSnap?.authoritative || (schedSnap?.byAccountId?.size ?? 0) > 0
        ? buildAccountLookupFromSnapshot(schedSnap.byAccountId)
        : buildAccountLookup(this.#accountQuota)
    const liveResetByKey = new Map()
    if (Array.isArray(this.#liveSnapshotCache?.data?.nodes)) {
      for (const n of this.#liveSnapshotCache.data.nodes) {
        if (n?.node_key && Number(n.quota_reset_7d_at_ms) > 0) {
          liveResetByKey.set(String(n.node_key), Number(n.quota_reset_7d_at_ms))
        }
      }
    }
    const geminiEnvs = this.#loadGeminiEnvs()
    const geminiOwnerMap = this.#loadGeminiOwnerMap()
    const geminiPrefs = this.#geminiSlotPrefs?.all?.() || this.#geminiSlotPrefs?.getAll?.() || {}
    const geminiRouting = normalizeGeminiRouting(routing.gemini || {})
    const apiEndpoints = this.#loadApiEndpoints()
    const resetPriority = poolRouting.reset_priority !== false
    const nowMs = Date.now()
    const autoTierParts = []

    const nodes = []
    const nodesByKey = new Map()
    const inventoryByKey = new Map()

    const defaultVmConc = clampInt(concRouting.default_max_per_account, 1, 256, 4)
    const defaultVmRpm = optionalPositiveInt(concRouting.default_max_rpm)
    const defaultPrimarySessions = optionalPositiveInt(poolRouting.max_primary_sessions)
    const defaultSubagents =
      poolRouting.max_subagents_per_session != null && Number.isInteger(Number(poolRouting.max_subagents_per_session))
        ? Math.max(0, Number(poolRouting.max_subagents_per_session))
        : null

    const claudeMembers = []
    const codexMembers = []
    const geminiMembers = []
    const apiMembers = []

    for (let i = 0; i < vms.length; i += 1) {
      const rawVm = vms[i]
      if (!rawVm?.id) continue
      const codex = isCodexVm(rawVm)
      const codexRt = codex ? this.#resolveCodexRuntime(rawVm.id, schedSnap) : null
      const vm = codexRt ? mergeCodexRuntimeIntoVm(rawVm, codexRt) : rawVm
      const node_type = codex ? 'codex_vm' : 'claude_vm'
      const node_id = String(vm.id)
      const node_key = formatNodeKey(node_type, node_id)
      const acct = findAccountForVm(vm, acctLookup)
      const manualLevel = vm?.policy?.priority ?? vm?.schedule_level_manual
      const liveReset7dMs = liveResetByKey.get(node_key) ?? null
      const schedInfo = codex
        ? codexScheduleLevel(vm, nowMs, undefined, { resetPriority, fallbackResetAt: liveReset7dMs })
        : resolveCredentialScheduleLevel({
            vm,
            ...(manualLevel !== undefined ? { manualLevel } : {}),
            resetAt: resolveVmWeeklyResetAt({
              vm,
              unified: acct?.unified || vm?.unified || {},
              liveReset7dMs,
              now: nowMs,
            }),
            now: nowMs,
            resetPriority,
          })
      if (schedInfo.mode === 'auto') {
        autoTierParts.push(`${node_key}:${schedInfo.level}`)
      }
      const owner = vmOwnerId(vm) || PLATFORM_OWNER_SENTINEL

      const policyConcPinned =
        isConcurrencyPinned(vm?.policy) ||
        (vm?.policy?.concurrencyOverride !== false && positiveIntOrNull(vm?.policy?.max_concurrency) != null)
      const explicitMaxConc =
        (policyConcPinned ? positiveIntOrNull(vm?.policy?.max_concurrency ?? vm?.policy?.maxConcurrency) : null) ??
        positiveIntOrNull(vm?.max_concurrency) ??
        positiveIntOrNull(acct?.max_concurrency)
      const hasExplicitOverrideFlag =
        vm?.policy?.sessionSlotsOverride !== undefined ||
        vm?.session_slots_override !== undefined ||
        vm?.policy?.sessionsOverride !== undefined ||
        vm?.max_sessions_override !== undefined
      const policySessPinned = codex
        ? (vm?.policy?.sessionsOverride ?? vm?.max_sessions_override) !== false
        : hasExplicitOverrideFlag
          ? vm?.policy?.sessionSlotsOverride === true ||
            vm?.session_slots_override === true ||
            vm?.policy?.sessionsOverride === true ||
            vm?.max_sessions_override === true
          : true
      const explicitMaxSessions = policySessPinned
        ? positiveIntOrNull(
            vm?.policy?.session_slots ??
              vm?.policy?.sessionSlots ??
              vm?.policy?.max_sessions ??
              vm?.policy?.maxSessions ??
              vm?.session_slots ??
              vm?.max_sessions,
          )
        : null
      const vmHealthCaps = !codex ? collectVmHealthCapabilities(vm, this.#cfg?.paths?.project || '', null, routing) : []
      const useV4SlotCapacity =
        !codex &&
        (isHeadlessBridgeSlot(vm, { capabilities: vmHealthCaps }) ||
          isCustomOsSlot(vm) ||
          resolveKernelDataplane(vm, routing) === 'crag')
      const v4SlotCapacity = useV4SlotCapacity
        ? effectiveSlotCount(vm, routing, vmHealthCaps.length ? { capabilities: vmHealthCaps } : undefined)
        : null
      const fallbackVmConc = v4SlotCapacity ?? defaultVmConc
      const maxConc = clampInt(explicitMaxConc, 1, 256, fallbackVmConc)
      const fallbackMaxSessions = codex
        ? (positiveIntOrNull(vm?.max_sessions) ?? maxConc)
        : useV4SlotCapacity
          ? Math.min(resolveSessionSlots({}, routing), v4SlotCapacity)
          : Math.min(resolveSessionSlots({}, routing), Math.max(maxConc, effectiveSlotCount(vm, routing)))
      const maxSessions = clampInt(explicitMaxSessions, 1, 256, fallbackMaxSessions)
      const maxPrimarySessions =
        optionalPositiveInt(
          vm?.policy?.max_primary_sessions ?? vm?.policy?.maxPrimarySessions ?? vm?.max_primary_sessions,
        ) ?? defaultPrimarySessions
      const rawSubagents =
        vm?.policy?.max_subagents_per_session ?? vm?.policy?.maxSubagentsPerSession ?? vm?.max_subagents_per_session
      const maxSubagents =
        rawSubagents != null && Number.isInteger(Number(rawSubagents))
          ? Math.max(0, Number(rawSubagents))
          : defaultSubagents
      const maxRpm = optionalPositiveInt(
        vm?.policy?.max_rpm ?? vm?.policy?.maxRpm ?? vm?.max_rpm ?? acct?.max_rpm ?? defaultVmRpm,
      )
      const subWeight = clampInt(vm?.policy?.weight ?? vm?.weight, 1, 1000, 10)
      const statusLower = String(vm.status || '').toLowerCase()
      const enabled = statusLower !== 'deleted' && statusLower !== 'disabled'
      const planTier = codex
        ? vm?.codex?.plan_type || vm?.plan_type || vm?.chatgpt_plan_type || vm?.account_tier || null
        : resolveClaudePlanTier(vm, acct)
      const quotaOverride = codex ? codexWindowOverride(vm) : vmQuotaOverrideOf(vm)
      const modelAllowlist = normalizeModelAllowlist(vm)
      const activeHoursWindow = buildActiveHoursWindow(vm, nowMs)
      const accountSessionKey = !codex ? resolveAccountSessionKey(vm) || null : null

      const nodeCfg = {
        node_key,
        node_type,
        node_id,
        provider: codex ? 'openai' : 'anthropic',
        protocol: codex ? 'openai' : 'anthropic',
        owner_id: owner,
        plan_tier: planTier,
        weight_tier_mode: schedInfo.mode === 'auto' && resetPriority ? 'auto7d_reset' : 'manual',
        weight_tier: clampInt(schedInfo.level, 1, 10, 5),
        auto_weight_tier: schedInfo.mode === 'auto' && resetPriority ? clampInt(schedInfo.level, 1, 7, 1) : null,
        sub_weight: subWeight,
        // Keep empty in Rust static config so wildcard/new model slugs aren't dropped;
        // fine-grained vm.policy.allowed_models / vm.allowed_models is synced via `model_allowlist` & `allowed_node_keys`.
        supported_models: [],
        ...(quotaOverride ? { quota_override: quotaOverride } : {}),
        ...(modelAllowlist.length ? { model_allowlist: modelAllowlist } : {}),
        ...(activeHoursWindow ? { active_hours_window: activeHoursWindow } : {}),
        ...(accountSessionKey ? { account_session_key: accountSessionKey } : {}),
        capacity: {
          max_concurrency: maxConc,
          max_sessions: maxSessions,
          max_primary_sessions: maxPrimarySessions,
          max_subagents_per_session: maxSubagents,
          max_rpm: maxRpm,
        },
        enabled,
      }
      const tempParkCfg = tempUnschedulableState(vm, nowMs)
      if (tempParkCfg.untilMs != null && !isSoftQuotaTempParkReason(tempParkCfg.reason)) {
        nodeCfg.temp_unschedulable_until_ms = tempParkCfg.untilMs
        if (tempParkCfg.reason) nodeCfg.temp_unschedulable_reason = tempParkCfg.reason
      }
      nodes.push(nodeCfg)
      nodesByKey.set(node_key, nodeCfg)
      inventoryByKey.set(node_key, { kind: 'vm', item: vm, account: acct })

      const memberObj = {
        node_key,
        node_type,
        node_id,
        enabled,
        member_role: 'active',
        weight_tier_override: null,
        sub_weight_override: null,
        member_order: i,
      }
      if (codex) codexMembers.push(memberObj)
      else claudeMembers.push(memberObj)
    }

    const defaultGeminiConc = clampInt(geminiRouting.pool.max_concurrency_per_account, 1, 256, 10)
    const defaultGeminiSessions = clampInt(geminiRouting.pool.max_sessions_per_account, 1, 256, defaultGeminiConc)
    const geminiAllowlists = geminiEnvModelAllowlists(geminiEnvs)
    const geminiTurnBindings = {}
    for (let i = 0; i < geminiEnvs.length; i += 1) {
      const env = geminiEnvs[i]
      const node_id = String(env?.id ?? env?.env_id ?? env?.name ?? '').trim()
      if (!node_id) continue
      const node_type = 'gemini_env'
      const node_key = formatNodeKey(node_type, node_id)
      geminiTurnBindings[node_key] = this.#geminiTurnBinding(env)
      const pref = geminiPrefs?.[node_id] || null
      const owner = normalizeOwnerId(env?.owner_user_id ?? geminiOwnerMap?.get?.(node_id)) || PLATFORM_OWNER_SENTINEL
      const maxConc = clampInt(env?.max_concurrency ?? pref?.max_concurrency, 1, 256, defaultGeminiConc)
      const maxSessions = clampInt(env?.max_sessions ?? pref?.max_sessions, 1, 256, defaultGeminiSessions)
      const schedInfo = resolveGeminiNodeScheduleLevel({ env, pref, now: nowMs, resetPriority })
      if (schedInfo.mode === 'auto') {
        autoTierParts.push(`${node_key}:${schedInfo.level}`)
      }
      const subWeight = clampInt(pref?.weight ?? env?.weight, 1, 100, DEFAULT_GEMINI_WEIGHT)
      const enabled = env?.enabled !== false && env?.disabled !== true && env?.auth_state !== 'disabled'

      const nodeCfg = {
        node_key,
        node_type,
        node_id,
        provider: 'google',
        protocol: 'google',
        owner_id: owner,
        plan_tier: env?.plan_tier || env?.tier || null,
        weight_tier_mode: schedInfo.mode === 'auto' ? 'auto7d_reset' : 'manual',
        weight_tier: clampInt(schedInfo.level, 1, 10, schedInfo.mode === 'auto' ? 1 : 5),
        auto_weight_tier: schedInfo.mode === 'auto' ? clampInt(schedInfo.level, 1, 7, 1) : null,
        sub_weight: subWeight,
        supported_models: [],
        ...(geminiAllowlists.has(node_id) ? { model_allowlist: geminiAllowlists.get(node_id) } : {}),
        capacity: {
          max_concurrency: maxConc,
          max_sessions: maxSessions,
          max_primary_sessions: defaultPrimarySessions,
          max_subagents_per_session: defaultSubagents,
          max_rpm: null,
        },
        enabled,
      }
      nodes.push(nodeCfg)
      nodesByKey.set(node_key, nodeCfg)
      inventoryByKey.set(node_key, { kind: 'gemini', item: env, pref })
      geminiMembers.push({
        node_key,
        node_type,
        node_id,
        enabled,
        member_role: 'active',
        weight_tier_override: null,
        sub_weight_override: null,
        member_order: i,
      })
    }

    for (let i = 0; i < apiEndpoints.length; i += 1) {
      const ep = apiEndpoints[i]
      const node_id = String(ep?.id || '').trim()
      if (!node_id) continue
      const node_type = 'api_endpoint'
      const node_key = formatNodeKey(node_type, node_id)
      const owner = endpointOwnerId(ep) || PLATFORM_OWNER_SENTINEL
      const maxConc = clampInt(ep?.max_concurrency, 1, 1024, 20)
      const weightTier = clampInt(ep?.priority, 1, 10, 5)
      const subWeight = clampInt(ep?.weight, 1, 1000, 10)
      const enabled = !ep?.disabled

      const nodeCfg = {
        node_key,
        node_type,
        node_id,
        provider: normalizeEndpointProvider(ep),
        protocol: normalizeEndpointProtocol(ep),
        owner_id: owner,
        plan_tier: 'payg',
        weight_tier_mode: 'manual',
        weight_tier: weightTier,
        auto_weight_tier: null,
        sub_weight: subWeight,
        supported_models: normalizeEndpointSupportedModels(ep),
        capacity: {
          max_concurrency: maxConc,
          max_sessions: maxConc,
          max_primary_sessions: null,
          max_subagents_per_session: null,
          max_rpm: optionalPositiveInt(ep?.max_rpm),
        },
        enabled,
      }
      nodes.push(nodeCfg)
      nodesByKey.set(node_key, nodeCfg)
      inventoryByKey.set(node_key, { kind: 'api', item: ep })
      apiMembers.push({
        node_key,
        node_type,
        node_id,
        enabled,
        member_role: 'active',
        weight_tier_override: null,
        sub_weight_override: null,
        member_order: i,
      })
    }

    const pools = []
    const poolsById = new Map()
    const trustedDowngradeSet = new Set()

    for (const p of dbPools) {
      const mappedMembers = (p.members || []).map((m, idx) => ({
        node_key: formatNodeKey(m.node_type, m.node_id),
        node_type: m.node_type,
        node_id: String(m.node_id),
        enabled: m.enabled !== false,
        member_role: m.member_role === 'standby' ? 'standby' : 'active',
        weight_tier_override: m.weight_tier_override != null ? clampInt(m.weight_tier_override, 1, 10, 5) : null,
        sub_weight_override: m.sub_weight_override != null ? clampInt(m.sub_weight_override, 1, 1000, 10) : null,
        member_order: Number.isFinite(Number(m.member_order)) ? Number(m.member_order) : idx,
        ...(m.prompt_mask_override === 'on' || m.prompt_mask_override === 'off'
          ? { prompt_mask_override: m.prompt_mask_override }
          : {}),
      }))
      const providerScope = normalizeProviderScope(p.provider_scope)
      const mainPool = mainPoolForProviderScope(providerScope)
      const rawIdleFirstWindow =
        p.unbound_idle_first_window_seconds ??
        (mainPool === 'anthropic' || providerScope === 'mixed'
          ? poolRouting.unbound_idle_first_window_seconds
          : undefined)
      const hasIdleFirstWindow =
        rawIdleFirstWindow != null && rawIdleFirstWindow !== '' && Number.isFinite(Number(rawIdleFirstWindow))
      const poolCfg = {
        id: String(p.id),
        slug: String(p.slug || p.id),
        name: String(p.name || p.id),
        enabled: p.enabled !== false,
        exclusive_members: Boolean(p.exclusive_members),
        provider_scope: providerScope,
        ...(mainPool ? { main_pool: mainPool } : {}),
        plan_tags: Array.isArray(p.plan_tags) ? p.plan_tags.map(String) : [],
        pool_role: p.pool_role || 'standard',
        sort_order: Number(p.sort_order) || 0,
        fallback_pool_id: p.fallback_pool_id || null,
        allow_cross_prompt_fallback: Boolean(p.allow_cross_prompt_fallback),
        intra_tier_strategy: normalizeIntraTierStrategy(p.intra_tier_strategy, 'balanced'),
        session_queue_max: clampInt(p.session_queue_max, 1, 128, 16),
        session_queue_timeout_ms: clampInt(p.session_queue_timeout_ms, 1000, 300_000, 60_000),
        queue_wait_ms: clampInt(p.queue_wait_ms, 0, 600_000, 15_000),
        queue_max: clampInt(p.queue_max, 1, 999, 50),
        machine_sticky_enabled: p.machine_sticky_enabled !== false,
        machine_ttl_seconds: clampInt(p.machine_ttl_seconds, 60, 2_592_000, 604_800),
        session_sticky_enabled: p.session_sticky_enabled !== false,
        session_ttl_seconds: clampInt(p.session_ttl_seconds, 60, 604_800, 86_400),
        session_busy_wait_ms: clampInt(p.session_busy_wait_ms, 0, 30_000, 0),
        session_overflow_policy: p.session_overflow_policy || 'spill_immediately',
        unbound_idle_first_window_seconds: hasIdleFirstWindow
          ? clampInt(rawIdleFirstWindow, 0, 86_400, 300)
          : mainPool === 'anthropic' || providerScope === 'mixed'
            ? 300
            : 0,
        system_prompt_mode: p.system_prompt_mode || defaultSystemPromptModeForProvider(providerScope),
        system_prompt_preset: p.system_prompt_preset || 'official_full',
        system_prompt_text: String(p.system_prompt_text || ''),
        client_system_policy: p.client_system_policy || 'prepend_pool',
        jev_profile: p.jev_profile || 'inherit_global',
        ...(Array.isArray(p.required_runtime_capabilities)
          ? { required_runtime_capabilities: p.required_runtime_capabilities.map(String).filter(Boolean) }
          : {}),
        ...(Array.isArray(p.allowed_models)
          ? { allowed_models: p.allowed_models.map((item) => String(item || '').trim()).filter(Boolean) }
          : {}),
        prompt_mask_mode: p.prompt_mask_mode === 'on' || p.prompt_mask_mode === 'off' ? p.prompt_mask_mode : 'inherit',
        members: mappedMembers,
      }
      pools.push(poolCfg)
      poolsById.set(poolCfg.id, poolCfg)
      if (poolCfg.enabled && poolCfg.pool_role === 'downgrade') {
        trustedDowngradeSet.add(poolCfg.id)
      }
    }

    let riskAuditPolicy = explicitRiskAuditPolicy === undefined ? null : explicitRiskAuditPolicy
    if (explicitRiskAuditPolicy === undefined) {
      try {
        const settingsObj = typeof this.#settings === 'function' ? this.#settings() : this.#settings
        if (settingsObj && typeof settingsObj.get === 'function') {
          riskAuditPolicy = settingsObj.get('risk_audit_policy', null)
        } else if (settingsObj && typeof settingsObj === 'object') {
          riskAuditPolicy = settingsObj.risk_audit_policy ?? settingsObj.risk_audit ?? null
        } else if (db) {
          riskAuditPolicy = new SettingsRepo(db).get('risk_audit_policy', null)
        }
      } catch {
        riskAuditPolicy = null
      }
    }
    const configuredDowngradeIds = [
      routing?.jev?.downgrade_pool_id,
      routing?.intercept?.downgrade_pool_id,
      riskAuditPolicy?.downgrade_pool,
      riskAuditPolicy?.downgrade_pool_id,
    ]
    for (const rawId of configuredDowngradeIds) {
      const id = String(rawId || '').trim()
      if (id && poolsById.get(id)?.enabled) {
        trustedDowngradeSet.add(id)
      }
    }

    // Synthesize built-in virtual default pools for seamless legacy_scope & master-key traffic.
    const virtualStrategy = normalizePoolStrategy(poolRouting.strategy, 'balanced')
    const codexVirtualStrategy = normalizeCodexPoolStrategy(routing.codex?.pool?.strategy) || virtualStrategy
    const virtualQueueWaitMs = clampInt(
      poolRouting.fallback_wait_timeout_ms ?? poolRouting.queue_timeout_ms,
      0,
      600_000,
      15_000,
    )
    const codexVirtualQueueWaitMs = clampInt(
      routing.codex?.pool?.queue_timeout_ms ?? routing.codex?.pool?.fallback_wait_timeout_ms,
      0,
      600_000,
      virtualQueueWaitMs,
    )
    const virtualQueueMax = clampInt(poolRouting.queue_max, 1, 999, 50)
    const stickyRouting = routing.sticky && typeof routing.sticky === 'object' ? routing.sticky : {}
    const virtualSessionStickyEnabled = stickyRouting.enabled !== false
    const virtualSessionStickyTtl = clampInt(
      stickyRouting.session_ttl_seconds ?? stickyRouting.ttl_seconds,
      60,
      604_800,
      86_400,
    )
    const virtualMachineStickyEnabled =
      stickyRouting.machine_enabled !== undefined ? Boolean(stickyRouting.machine_enabled) : virtualSessionStickyEnabled
    const virtualMachineStickyTtl = clampInt(
      stickyRouting.machine_ttl_seconds ?? stickyRouting.device_ttl_seconds,
      60,
      2_592_000,
      604_800,
    )
    const rawVirtualIdleFirstWindow = poolRouting.unbound_idle_first_window_seconds
    const hasVirtualIdleFirstWindow =
      rawVirtualIdleFirstWindow != null &&
      rawVirtualIdleFirstWindow !== '' &&
      Number.isFinite(Number(rawVirtualIdleFirstWindow))
    const rawVirtualSessionBusyWaitMs =
      poolRouting.session_busy_wait_ms ?? stickyRouting.busy_wait_ms ?? poolRouting.sticky_wait_timeout_ms
    const virtualSessionBusyWaitMs = clampInt(rawVirtualSessionBusyWaitMs, 0, 30_000, 5_000)
    const rawVirtualOverflowPolicy = String(poolRouting.session_overflow_policy || '')
      .trim()
      .toLowerCase()
    const virtualSessionOverflowPolicy = ['wait_then_spill', 'spill_immediately', 'strict'].includes(
      rawVirtualOverflowPolicy,
    )
      ? rawVirtualOverflowPolicy
      : virtualSessionBusyWaitMs > 0
        ? 'wait_then_spill'
        : 'spill_immediately'
    // Gemini virtual pool inherits `settings/pool` + `settings/sticky` as SSOT;
    // explicit non-null fields under `routing.gemini.{pool,sticky}` remain optional overrides.
    const rawGeminiPool = routing.gemini?.pool && typeof routing.gemini.pool === 'object' ? routing.gemini.pool : {}
    const rawGeminiSticky =
      routing.gemini?.sticky && typeof routing.gemini.sticky === 'object' ? routing.gemini.sticky : {}
    const hasExplicitGeminiStrategy =
      typeof rawGeminiPool.strategy === 'string' && rawGeminiPool.strategy.trim().length > 0
    const geminiVirtualStrategy = hasExplicitGeminiStrategy
      ? normalizeGeminiPoolStrategy(rawGeminiPool.strategy, virtualStrategy)
      : virtualStrategy
    const hasExplicitGeminiQueueWait =
      rawGeminiPool.queue_timeout_ms != null && Number.isFinite(Number(rawGeminiPool.queue_timeout_ms))
    const geminiVirtualQueueWaitMs = hasExplicitGeminiQueueWait
      ? clampInt(rawGeminiPool.queue_timeout_ms, 0, 600_000, virtualQueueWaitMs)
      : virtualQueueWaitMs
    const hasExplicitGeminiQueueMax =
      rawGeminiPool.max_queue != null && Number.isFinite(Number(rawGeminiPool.max_queue))
    const geminiVirtualQueueMax = hasExplicitGeminiQueueMax
      ? clampInt(rawGeminiPool.max_queue, 1, 999, virtualQueueMax)
      : virtualQueueMax
    const hasExplicitGeminiStickyTtl =
      rawGeminiSticky.ttl_seconds != null && Number.isFinite(Number(rawGeminiSticky.ttl_seconds))
    const geminiStickyTtlSeconds = hasExplicitGeminiStickyTtl
      ? clampInt(rawGeminiSticky.ttl_seconds, 0, 604_800, virtualSessionStickyTtl)
      : virtualSessionStickyTtl
    const geminiSessionStickyEnabled =
      rawGeminiSticky.enabled !== undefined
        ? Boolean(rawGeminiSticky.enabled && geminiStickyTtlSeconds > 0)
        : Boolean(virtualSessionStickyEnabled && geminiStickyTtlSeconds > 0)
    const geminiMachineStickyEnabled =
      rawGeminiSticky.machine_enabled !== undefined
        ? Boolean(rawGeminiSticky.machine_enabled)
        : virtualMachineStickyEnabled
    const geminiIdleFirstWindowSeconds = hasVirtualIdleFirstWindow
      ? clampInt(rawVirtualIdleFirstWindow, 0, 86_400, 300)
      : 0
    const makeVirtualPool = (id, name, providerScope, promptMode, members, overrides = null) => {
      const mainPool = mainPoolForProviderScope(providerScope)
      return {
        id,
        slug: id,
        name,
        enabled: true,
        exclusive_members: false,
        provider_scope: providerScope,
        ...(mainPool ? { main_pool: mainPool } : {}),
        plan_tags: [],
        pool_role: 'standard',
        sort_order: 10_000,
        fallback_pool_id: null,
        allow_cross_prompt_fallback: false,
        intra_tier_strategy: virtualStrategy,
        session_queue_max: 16,
        session_queue_timeout_ms: 60_000,
        queue_wait_ms: virtualQueueWaitMs,
        queue_max: virtualQueueMax,
        machine_sticky_enabled: virtualMachineStickyEnabled,
        machine_ttl_seconds: virtualMachineStickyTtl,
        session_sticky_enabled: virtualSessionStickyEnabled,
        session_ttl_seconds: virtualSessionStickyTtl,
        session_busy_wait_ms: virtualSessionBusyWaitMs,
        session_overflow_policy: virtualSessionOverflowPolicy,
        system_prompt_mode: promptMode,
        system_prompt_preset: 'official_full',
        system_prompt_text: '',
        client_system_policy: 'prepend_pool',
        jev_profile: 'inherit_global',
        members,
        ...(overrides || {}),
      }
    }

    const claudeIdleFirstOverride = {
      unbound_idle_first_window_seconds: hasVirtualIdleFirstWindow
        ? clampInt(rawVirtualIdleFirstWindow, 0, 86_400, 300)
        : 300,
    }
    const allMembers = [...claudeMembers, ...codexMembers, ...geminiMembers, ...apiMembers]
    const virtualPools = [
      makeVirtualPool(
        VIRTUAL_POOL_IDS.claude,
        'Virtual Legacy Claude',
        'anthropic',
        'inherit_global',
        claudeMembers,
        claudeIdleFirstOverride,
      ),
      makeVirtualPool(VIRTUAL_POOL_IDS.codex, 'Virtual Legacy Codex', 'openai', 'passthrough', codexMembers, {
        intra_tier_strategy: codexVirtualStrategy,
        queue_wait_ms: codexVirtualQueueWaitMs,
        unbound_idle_first_window_seconds: 0,
      }),
      makeVirtualPool(VIRTUAL_POOL_IDS.gemini, 'Virtual Legacy Gemini', 'google', 'passthrough', geminiMembers, {
        intra_tier_strategy: geminiVirtualStrategy,
        queue_wait_ms: geminiVirtualQueueWaitMs,
        queue_max: geminiVirtualQueueMax,
        machine_sticky_enabled: geminiMachineStickyEnabled,
        session_sticky_enabled: geminiSessionStickyEnabled,
        session_ttl_seconds: geminiStickyTtlSeconds > 0 ? geminiStickyTtlSeconds : virtualSessionStickyTtl,
        unbound_idle_first_window_seconds: geminiIdleFirstWindowSeconds,
      }),
      makeVirtualPool(VIRTUAL_POOL_IDS.api, 'Virtual Legacy API', 'api', 'inherit_global', apiMembers, {
        unbound_idle_first_window_seconds: 0,
      }),
      makeVirtualPool(
        VIRTUAL_POOL_IDS.all,
        'Virtual Legacy All',
        'mixed',
        'inherit_global',
        allMembers,
        claudeIdleFirstOverride,
      ),
    ]
    for (const vp of virtualPools) {
      if (!poolsById.has(vp.id)) {
        pools.push(vp)
        poolsById.set(vp.id, vp)
      }
    }

    const codexQuota = normalizeOpenAIQuotaPolicy(routing.codex?.quota || {})
    const liveDailyGateCfg = this.#resolveDailySessionGate()?.getConfig?.() || null
    const anthropicQuota = buildAnthropicQuotaPolicy(routing, liveDailyGateCfg)
    const snapshot = {
      config_version: version,
      global_prompt_policy: resolveGlobalPromptPolicy(routing),
      trusted_downgrade_pool_ids: [...trustedDowngradeSet],
      pools,
      nodes,
      gemini_turn_bindings: geminiTurnBindings,
      codex_quota: {
        limit_5h: codexQuota.limit_5h,
        limit_7d: codexQuota.limit_7d,
      },
      anthropic_quota: anthropicQuota,
      credential_health: normalizeCredentialHealthPolicy(routing),
    }
    this.#lastAutoTierSignature = `${resetPriority ? '1' : '0'}|${autoTierParts.join(',')}`
    this.#lastAutoTierCheckedAt = Date.now()
    this.#lastGeminiMembersById = this.#collectGeminiMembersById(geminiEnvs)
    this.#lastSnapshot = snapshot
    this.#poolsById = poolsById
    this.#nodesByKey = nodesByKey
    this.#inventoryByKey = inventoryByKey
    this.#hasClaudeNodes = claudeMembers.length > 0
    this.#hasCodexNodes = codexMembers.length > 0
    this.#resolveSnapshotCache(db)?.invalidateSchedulingSnapshot?.({ broadcast: false })
    return snapshot
  }

  /**
   * Build high-frequency node telemetry updates pushed to `/internal/v1/nodes/telemetry`
   * (zero `config_version` bump, zero `ArcSwap` rebuild).
   */
  buildTelemetryBatch({ now = Date.now(), snapshot = null } = {}) {
    const updates = []
    const vms = this.#getVms() || []
    const db = this.#resolveDb()
    const pgPool = this.#resolvePgPool(db)
    let schedSnap = snapshot
    if (!schedSnap) {
      const cache = this.#resolveSnapshotCache(db)
      if (pgPool && typeof pgPool.query === 'function') {
        schedSnap = cache.getSchedulingSnapshotSync(() => this.#loadSchedulingSnapshotSync({ vmsHint: vms }), {
          now,
          asyncRefresher: () => this.#loadSchedulingSnapshotAsync({ vmsHint: vms }),
        })
      } else {
        const fresh = this.#loadSchedulingSnapshotSync({ vmsHint: vms })
        schedSnap = cache.primeSchedulingSnapshot(fresh, { now })
      }
    }
    const acctLookup =
      schedSnap?.authoritative || (schedSnap?.byAccountId?.size ?? 0) > 0
        ? buildAccountLookupFromSnapshot(schedSnap.byAccountId)
        : buildAccountLookup(this.#accountQuota)
    const externalVms = this.#externalLoadProvider?.() || {}
    const routing = this.#getRoutingConfig() || {}
    const gateCtx = this.#claudeNodeGateContext(schedSnap)
    const dailyGate = this.#resolveDailySessionGate()
    const dailyGateCfg = dailyGate?.getConfig?.()
    if (dailyGate?.hydrationError) {
      dailyGate.maybeRetryHydration?.(now)
    }
    const dailyGateFailClosed = Boolean(dailyGateCfg?.enabled && (dailyGate?.isHydrating || dailyGate?.hydrationError))
    const ownedDataplane = resolveRustDataplaneOwnedPlatforms()

    for (const rawVm of vms) {
      if (!rawVm?.id) continue
      const codex = isCodexVm(rawVm)
      const codexRt = codex ? this.#resolveCodexRuntime(rawVm.id, schedSnap) : null
      const vm = codexRt ? mergeCodexRuntimeIntoVm(rawVm, codexRt) : rawVm
      const node_type = codex ? 'codex_vm' : 'claude_vm'
      const node_key = formatNodeKey(node_type, vm.id)
      const acct = findAccountForVm(vm, acctLookup)
      const { u5, u7, uFable7d, reset5hMs, reset7dMs } = extractQuotaDetailsForVm(vm, acct, now)

      const statusLower = String(vm.status || '').toLowerCase()
      const hardDown =
        statusLower === 'stopped' || statusLower === 'dead' || statusLower === 'error' || statusLower === 'disabled'
      const schedOff = vm.schedulable === false && !isLeftoverQuotaScheduleOff(vm)
      const blockedProxy = proxyBlockedReason(vm.proxy)
      let unschedReason = null
      let schedulable = true
      if (vm.unschedulable) {
        schedulable = false
        unschedReason =
          typeof vm.unschedulable === 'object'
            ? String(vm.unschedulable.reason || vm.unschedulable.code || 'unschedulable')
            : String(vm.unschedulable)
      } else if (schedOff) {
        schedulable = false
        unschedReason = 'schedulable_false'
      } else if (hardDown && !codex) {
        schedulable = false
        unschedReason = `vm_status_${statusLower}`
      } else if (codex && (statusLower === 'dead' || statusLower === 'error' || statusLower === 'disabled')) {
        schedulable = false
        unschedReason = `vm_status_${statusLower}`
      }

      // Only non-quota hard parks (e.g. auth cooldown / operator park) make a node unschedulable.
      // Soft quota restrictions (5h/7d safety, exhaustion guard, daily session cap, Codex quota park)
      // are evaluated natively in Rust from raw telemetry so the node stays `available` + `restricted`.
      const tempPark = tempUnschedulableState(vm, now)
      if (schedulable && tempPark.active && !isSoftQuotaTempParkReason(tempPark.reason)) {
        schedulable = false
        unschedReason = tempPark.reason || 'temp_unschedulable'
      }

      // Hard-fault node gate only (account disabled, proxy unbound/mismatch, kernel fault, offline, auth dead).
      if (schedulable && !codex && gateCtx.projectRoot) {
        const resolved = this.#resolveClaudeGateInputs(vm, gateCtx)
        const gateReason = resolved ? this.#claudeNodeGateReason(vm, resolved, gateCtx, now) : null
        if (gateReason) {
          schedulable = false
          unschedReason = gateReason
        }
      }

      let dailySessionsUsed = null
      if (!codex && dailyGate) {
        const st = dailyGate.statusForVm?.(vm, now)
        if (st && Number.isFinite(Number(st.used))) {
          dailySessionsUsed = Math.max(0, Math.floor(Number(st.used)))
        }
      }
      const newSessionsBlocked = !codex && dailyGateFailClosed

      const activeHoursRes = evaluateActiveHours(activeHoursOf(vm), now, vm.timezone)
      const activeHoursWindow = buildActiveHoursWindow(vm, now)
      const memLevel = this.#hostMemoryPressure?.levelForVm?.(vm) ?? hostMemoryLevelForVm(vm)
      const hostMemoryPressure = memLevel === HOST_PRESSURE_CRITICAL

      let cragLicenseOk = true
      if (
        !codex &&
        resolveKernelDataplane(vm, routing) === 'crag' &&
        typeof this.#cragSubscription?.isSlotAdmitted === 'function'
      ) {
        try {
          cragLicenseOk = Boolean(this.#cragSubscription.isSlotAdmitted(vm))
        } catch {
          cragLicenseOk = true
        }
      }

      const planTier = codex
        ? vm?.codex?.plan_type || vm?.plan_type || vm?.chatgpt_plan_type || vm?.account_tier || null
        : resolveClaudePlanTier(vm, acct)
      const quotaOverride = codex ? codexWindowOverride(vm) : vmQuotaOverrideOf(vm)
      const modelAllowlist = normalizeModelAllowlist(vm)
      const extCount = Number(externalVms?.[vm.id] ?? externalVms?.[node_key] ?? 0)
      const omitDynamicQuota = codex ? ownedDataplane.codex : ownedDataplane.anthropic
      const proxyPool = this.#resolveProxyPool()
      const update = {
        node_key,
        schedulable,
        unschedulable_reason: unschedReason,
        active_hours_ok: Boolean(activeHoursRes.active),
        active_hours_window: activeHoursWindow,
        host_memory_pressure: Boolean(hostMemoryPressure),
        proxy_ready: vmProxyReady(vm, proxyPool, blockedProxy),
        crag_license_ok: cragLicenseOk,
        external_in_flight: Number.isFinite(extCount) && extCount > 0 ? Math.floor(extCount) : 0,
        plan_tier: planTier,
        model_allowlist: modelAllowlist,
      }
      if (!omitDynamicQuota) {
        update.new_sessions_blocked = newSessionsBlocked
        update.quota_reset_5h_at_ms = reset5hMs
        update.quota_reset_7d_at_ms = reset7dMs
      }
      update.quota_override = quotaOverride
      if (!codex) {
        if (!omitDynamicQuota && dailySessionsUsed != null) update.daily_sessions_used = dailySessionsUsed
      }
      if (!omitDynamicQuota) {
        if (u5 != null) update.quota_util_5h_pct = u5
        if (u7 != null) update.quota_util_7d_pct = u7
        if (uFable7d != null) update.quota_fable_util_7d_pct = uFable7d
      }
      Object.assign(update, tempUnschedulableTelemetryFields(vm, now))
      if (!codex && !omitDynamicQuota) {
        const cachedHealth =
          gateCtx.poolScheduler?.healthCache?.get?.(vm.id)?.value ??
          (gateCtx.projectRoot
            ? peekRustHealth(
                { vmId: vm.id, vm, homeDir: path.join(gateCtx.projectRoot, 'vms', vm.id, 'cli-home') },
                30_000,
              )?.health
            : null)
        if (cachedHealth && typeof cachedHealth === 'object') {
          update.kernel_busy = Boolean(rustKernelBusy(cachedHealth))
          update.runtime_max_concurrency = extractKernelMaxConcurrency(cachedHealth)
        }
      }
      const runtimeCaps = buildVmRuntimeCapabilities(vm, { projectRoot: this.#cfg?.paths?.project || '', routing })
      if (runtimeCaps) {
        update.runtime_capabilities = runtimeCaps
      }
      updates.push(update)
    }

    const geminiEnvs = this.#loadGeminiEnvs()
    const omitGeminiDynamic = ownedDataplane.gemini
    const geminiAllowlists = geminiEnvModelAllowlists(geminiEnvs)
    for (const env of geminiEnvs) {
      const node_id = String(env?.id ?? env?.env_id ?? env?.name ?? '').trim()
      if (!node_id) continue
      const node_key = formatNodeKey('gemini_env', node_id)
      const unschedReason = geminiUnschedulableReason(env)
      const extCount = Number(externalVms?.[node_key] ?? externalVms?.[node_id] ?? 0)
      const memPressure = env?.memory_pressure === true || env?.host_memory_pressure === true
      const update = {
        node_key,
        schedulable: !unschedReason,
        unschedulable_reason: unschedReason,
        active_hours_ok: true,
        host_memory_pressure: memPressure,
        proxy_ready: env?.proxy_ready !== false,
        crag_license_ok: env?.license_ok !== false,
        external_in_flight: Number.isFinite(extCount) && extCount > 0 ? Math.floor(extCount) : 0,
        // Control-plane fact (never omitted): [] keeps the node a wildcard and clears a stale list.
        model_allowlist: geminiAllowlists.get(node_id) || [],
      }
      if (!omitGeminiDynamic) {
        const quotaUtil = geminiSharedQuotaUtilPcts(env?.account, now)
        const runtimeMaxConc =
          Number.isFinite(Number(env?.runtime_max_concurrency)) && Number(env.runtime_max_concurrency) >= 1
            ? Math.floor(Number(env.runtime_max_concurrency))
            : null
        const kernelBusy =
          typeof env?.kernel_busy === 'boolean'
            ? env.kernel_busy
            : Boolean(
                env?.circuit_open === true ||
                  (Number(env?.queued_turns) > 0 &&
                    Number(env?.active_turns) >= Number(runtimeMaxConc || env?.max_concurrency || 1)),
              )
        const modelGroupQuotas = buildGeminiModelGroupQuotas(env?.account, now, { models: env?.models || [] })
        update.kernel_busy = kernelBusy
        if (runtimeMaxConc != null) update.runtime_max_concurrency = runtimeMaxConc
        update.model_group_quotas = modelGroupQuotas
        if (quotaUtil.u5 != null) update.quota_util_5h_pct = quotaUtil.u5
        if (quotaUtil.u7 != null) update.quota_util_7d_pct = quotaUtil.u7
      }
      updates.push(update)
    }

    const omitApiDynamic = ownedDataplane.api
    const endpoints = this.#loadApiEndpoints()
    for (const ep of endpoints) {
      const upd = buildApiEndpointTelemetryUpdate(ep, now)
      if (upd) {
        if (omitApiDynamic) {
          delete upd.quota_util_5h_pct
          delete upd.quota_util_7d_pct
          delete upd.quota_fable_util_7d_pct
          delete upd.quota_reset_5h_at_ms
          delete upd.quota_reset_7d_at_ms
          delete upd.new_sessions_blocked
          delete upd.daily_sessions_used
          delete upd.kernel_busy
          delete upd.runtime_max_concurrency
          delete upd.model_group_quotas
        }
        updates.push(upd)
      }
    }

    return updates
  }

  /** vm.json as 238 read it (`getVm`); `listVms` hands out summaries. */
  #rawVm(vm, { strict = false } = {}) {
    const projectRoot = this.#cfg?.paths?.project || ''
    if (!projectRoot || !vm?.id) return strict ? null : vm
    try {
      return getVm(projectRoot, vm.id) || (strict ? null : vm)
    } catch {
      return strict ? null : vm
    }
  }

  /** Shared per-batch inputs for `claudeNodeGate` reusing the prefetched snapshot. */
  #claudeNodeGateContext(snapshot = null) {
    const projectRoot = this.#cfg?.paths?.project || ''
    const poolScheduler = this.#resolvePoolScheduler()
    return {
      projectRoot,
      poolScheduler,
      snapshot,
      byVmId: snapshot?.byVmId || new Map(),
      byAccountId: snapshot?.byAccountId || new Map(),
      byAccountVmId: snapshot?.byAccountVmId || new Map(),
      accountIdByVmId: snapshot?.accountIdByVmId || new Map(),
      authoritative: Boolean(snapshot?.authoritative),
    }
  }

  /** Resolve raw VM, account, and runtime state ONCE per VM from the batch snapshot. */
  #resolveClaudeGateInputs(vm, ctx) {
    const vmId = String(vm?.id || '')
    if (!vmId) return null
    // Judge vm.json / mirrored vm_json only; a flattened summary lacks proxy/credential fields.
    const raw = ctx.byVmId.get(vmId) || null
    if (!raw) return null
    const accountId = ctx.accountIdByVmId.get(vmId) || raw?.claude?.account_uuid || vmId
    const entry = (accountId ? ctx.byAccountId.get(String(accountId)) : null) || ctx.byAccountVmId.get(vmId) || null
    const account =
      entry?.account || (!ctx.authoritative ? rawAccountForVm(this.#accountQuota, raw, accountId) : null) || null
    const state = entry?.state || entry?.runtime || null
    return { raw, accountId, account, state }
  }

  #claudeNodeGateReason(vm, resolved, ctx, now) {
    const { projectRoot, poolScheduler } = ctx
    const { raw, account, state } = resolved
    const ttl = Math.max(5_000, Number(poolScheduler?.config?.worker_health_ttl_ms) || 5_000)
    const cached = poolScheduler?.healthCache?.get?.(vm.id)
    const health = cached && now - Number(cached.at || 0) <= ttl * 6 ? cached.value : undefined
    const unreachableAt = Number(poolScheduler?.workerUnreachable?.get?.(vm.id)?.at || 0)
    const unreachable = unreachableAt > 0 && now - unreachableAt <= ttl * 6
    let maxConcurrency = null
    try {
      const fallback = Number(poolScheduler?.config?.default_max_per_account)
      maxConcurrency =
        poolScheduler?.effectiveMaxConcurrency?.(raw, account, Number.isFinite(fallback) ? fallback : 2) ?? null
    } catch {}
    return claudeNodeGate({
      vm: raw,
      account,
      state,
      health,
      unreachable,
      kernelFaulted: kernelFaults.has(vm.id),
      workerProxyEndpoint: projectRoot ? readWorkerProxyEndpoint(projectRoot, vm.id) : undefined,
      egressMode: projectRoot ? readWorkerEgressMode(projectRoot, vm.id) : '',
      maxConcurrency,
      now,
    })
  }

  async #loadRiskAuditPolicyPgAsync(pgPool) {
    if (!pgPool || typeof pgPool.query !== 'function') return null
    try {
      const res = await pgPool.query('SELECT value FROM settings WHERE key = $1', ['risk_audit_policy'])
      const raw = res?.rows?.[0]?.value
      if (raw == null) return null
      return typeof raw === 'string' ? JSON.parse(raw) : raw
    } catch {
      return null
    }
  }

  async #buildBootstrapPayload({ controllerEpoch, role }) {
    const nextVersion = Math.max(1, this.#configVersion + 1)
    const now = Date.now()
    const db = this.#resolveDb()
    const pgPool = this.#resolvePgPool(db)

    let dbPools = null
    let active_sticky_bindings = []
    let active_penalties = []
    let sticky_reset_watermarks = []
    let credential_health_states = []
    let schedSnap = null
    let riskAuditPolicy = undefined

    if (pgPool && typeof pgPool.query === 'function') {
      try {
        const [pools, stickies, penalties, snap, riskPolicy, _eps, _gems, resetWatermarks, healthStates] =
          await Promise.all([
            listSchedulerPoolsPgAsync(pgPool).catch(() => null),
            listLiveStickyBindingsPgAsync(pgPool, now).catch(() => []),
            listActiveNodePenaltiesPgAsync(pgPool, now).catch(() => []),
            this.#ensureSchedulingSnapshotAsync().catch(() => null),
            this.#loadRiskAuditPolicyPgAsync(pgPool),
            this.#ensureApiEndpointsAsync(pgPool).catch(() => null),
            this.#ensureGeminiOwnerMapAsync(pgPool).catch(() => null),
            loadResetWatermarksPgAsync(pgPool, now).catch(() => []),
            listCredentialHealthStatesPgAsync(pgPool, now).catch(() => []),
          ])
        credential_health_states = Array.isArray(healthStates) ? healthStates : []
        dbPools = pools
        schedSnap = snap
        riskAuditPolicy = riskPolicy
        sticky_reset_watermarks = mergeResetWatermarks([], resetWatermarks, now)
        active_sticky_bindings = stickies.map((row) => ({
          scope_kind: row.scope_kind,
          pool_id: row.pool_id,
          model_family: row.model_family,
          identity_id: row.identity_id,
          node_key: formatNodeKey(row.node_type, row.node_id),
          node_type: row.node_type,
          node_id: row.node_id,
          machine_id: row.machine_id ?? null,
          stood_in: Boolean(row.stood_in),
          bound_at_ms: Number(row.bound_at_ms) || now,
          last_seen_ms: Number(row.last_seen_ms) || now,
          expires_at_ms: Number(row.expires_at_ms) || now,
          hits: Number(row.hits) || 0,
          generation: Number(row.generation) || 1,
        }))
        active_penalties = penalties.map((row) => ({
          node_key: formatNodeKey(row.node_type, row.node_id),
          node_type: row.node_type,
          node_id: row.node_id,
          model_scope: row.model_scope || '*',
          reason: row.reason || 'cooldown',
          cooldown_until_ms: Number(row.cooldown_until_ms) || now,
          ladder_step: Number(row.ladder_step) || 0,
          permanent: Number(row.cooldown_until_ms) >= PERMANENT_PENALTY_THRESHOLD_MS,
          updated_at_ms: Date.parse(row.updated_at || '') || now,
        }))
        this.#activePenaltiesCache = { rows: penalties, loadedAt: Date.now() }
      } catch (err) {
        this.#onError?.(err, { phase: 'bootstrap_load_pg' })
      }
    } else if (db) {
      try {
        const repo = new SchedulerPoolsRepo(db)
        active_sticky_bindings = repo.listLiveStickyBindings(now).map((row) => ({
          scope_kind: row.scope_kind,
          pool_id: row.pool_id,
          model_family: row.model_family,
          identity_id: row.identity_id,
          node_key: formatNodeKey(row.node_type, row.node_id),
          node_type: row.node_type,
          node_id: row.node_id,
          machine_id: row.machine_id ?? null,
          stood_in: Boolean(row.stood_in),
          bound_at_ms: Number(row.bound_at_ms) || now,
          last_seen_ms: Number(row.last_seen_ms) || now,
          expires_at_ms: Number(row.expires_at_ms) || now,
          hits: Number(row.hits) || 0,
          generation: Number(row.generation) || 1,
        }))
        active_penalties = repo.listActiveNodePenalties(now).map((row) => ({
          node_key: formatNodeKey(row.node_type, row.node_id),
          node_type: row.node_type,
          node_id: row.node_id,
          model_scope: row.model_scope || '*',
          reason: row.reason || 'cooldown',
          cooldown_until_ms: Number(row.cooldown_until_ms) || now,
          ladder_step: Number(row.ladder_step) || 0,
          permanent: Number(row.cooldown_until_ms) >= PERMANENT_PENALTY_THRESHOLD_MS,
          updated_at_ms: Date.parse(row.updated_at || '') || now,
        }))
        sticky_reset_watermarks = loadResetWatermarksSqlite(db, now)
      } catch (err) {
        this.#onError?.(err, { phase: 'bootstrap_load_db' })
      }
    }

    const config_snapshot = this.buildConfigSnapshot({
      configVersion: nextVersion,
      dbPools: dbPools ?? undefined,
      snapshot: schedSnap,
      riskAuditPolicy,
    })
    this.#liveStickyBindings.clear()
    for (const b of active_sticky_bindings) {
      this.#liveStickyBindings.set(this.#stickyMapKey(b), b)
    }
    const initial_telemetry = this.buildTelemetryBatch({ now, snapshot: schedSnap })
    return {
      controller_epoch: controllerEpoch,
      role,
      config_version: config_snapshot.config_version,
      config_snapshot,
      active_sticky_bindings,
      active_penalties,
      sticky_reset_watermarks,
      credential_health_states,
      initial_telemetry,
      onCommitted: (res) => {
        const ack = Number(res?.config_version)
        const committed = Number.isFinite(ack) && ack > 0 ? ack : nextVersion
        this.#configVersion = Math.max(this.#configVersion, committed)
        this.#resetTelemetryTracking()
      },
    }
  }

  async #persistDrainBatch(batch) {
    this.#applyStickyCacheBatch(batch)
    if (this.isStandby) return
    const touchedPenalties =
      (Array.isArray(batch?.penalty_upserts) && batch.penalty_upserts.length > 0) ||
      (Array.isArray(batch?.penalty_deletes) && batch.penalty_deletes.length > 0)
    const db = this.#resolveDb()
    const pgPool = this.#resolvePgPool(db)
    if (pgPool && typeof pgPool.query === 'function') {
      await persistDrainBatchToPg(pgPool, batch, PERMANENT_PENALTY_THRESHOLD_MS)
      if (touchedPenalties) {
        if (this.#activePenaltiesCache) this.#activePenaltiesCache.loadedAt = 0
        if (this.#activePenaltiesObserved) {
          void this.refreshActiveNodePenaltiesAsync().catch(() => {})
        }
      }
      return
    }
    if (!db) return
    const repo = new SchedulerPoolsRepo(db)
    withTransaction(db, () => {
      for (const s of batch?.sticky_upserts || []) {
        repo.upsertStickyBinding({
          scope_kind: s.scope_kind,
          pool_id: s.pool_id,
          model_family: s.model_family,
          identity_id: s.identity_id,
          node_type: s.node_type,
          node_id: s.node_id,
          machine_id: s.machine_id ?? null,
          stood_in: Boolean(s.stood_in),
          bound_at_ms: s.bound_at_ms,
          last_seen_ms: s.last_seen_ms,
          expires_at_ms: s.expires_at_ms,
          hits: s.hits,
          generation: s.generation,
        })
      }
      for (const d of batch?.sticky_deletes || []) {
        repo.deleteStickyBinding({
          scope_kind: d.scope_kind,
          pool_id: d.pool_id,
          model_family: d.model_family,
          identity_id: d.identity_id,
        })
      }
      for (const p of batch?.penalty_upserts || []) {
        repo.upsertNodePenalty({
          node_type: p.node_type,
          node_id: p.node_id,
          model_scope: p.model_scope || '*',
          reason: p.reason || 'cooldown',
          cooldown_until_ms: p.permanent ? PERMANENT_PENALTY_THRESHOLD_MS : Number(p.cooldown_until_ms) || Date.now(),
          ladder_step: Number(p.ladder_step) || 0,
          updated_at: p.updated_at_ms ? new Date(Number(p.updated_at_ms)).toISOString() : new Date().toISOString(),
        })
      }
      for (const d of batch?.penalty_deletes || []) {
        const parsed = parseNodeKey(d.node_key)
        if (!parsed) continue
        repo.deleteNodePenalty({
          node_type: parsed.node_type,
          node_id: parsed.node_id,
          model_scope: d.model_scope || '*',
        })
      }
      if (Array.isArray(batch?.sticky_reset_watermarks) && batch.sticky_reset_watermarks.length > 0) {
        saveResetWatermarksSqlite(db, batch.sticky_reset_watermarks)
      }
    })
  }

  #resetTelemetryTracking() {
    this.#lastPushedTelemetryByKey.clear()
    this.#lastFullTelemetryPushAt = 0
    this.#lastAutoTierCheckedAt = 0
  }

  #startTelemetryLoop() {
    this.#stopTelemetryLoop()
    if (this.#telemetryIntervalMs <= 0) return
    if (isRustSchedulerTopologyOwner()) return
    this.#telemetryTimer = setInterval(() => {
      if (this.#client.stopped || this.#telemetryInFlight) return
      this.#telemetryInFlight = true
      this.pushTelemetryNow(null, { diff: true })
        .catch((err) => {
          this.#onError?.(err, { phase: 'telemetry_loop' })
        })
        .finally(() => {
          this.#telemetryInFlight = false
        })
    }, this.#telemetryIntervalMs)
    this.#telemetryTimer.unref?.()
  }

  #stopTelemetryLoop() {
    if (!this.#telemetryTimer) return
    clearInterval(this.#telemetryTimer)
    this.#telemetryTimer = null
  }

  async start({ waitMs = 5_000, startLoops = true } = {}) {
    const res = await this.#client.start({ waitMs, startLoops })
    this.#started = true
    this.#resetTelemetryTracking()
    if (startLoops) {
      this.#startTelemetryLoop()
      void this.fetchLiveSnapshot({ force: true }).catch(() => {})
    }
    return res
  }

  async promoteToLeader({ rebootstrap = true, startDrain = true } = {}) {
    await this.#client.promoteToLeader({
      rebootstrap: rebootstrap && !isRustSchedulerTopologyOwner(),
      startDrain: startDrain && !rustOwnsSchedulerState(),
    })
    this.#resetTelemetryTracking()
    if (this.#started) {
      this.#startTelemetryLoop()
    }
  }

  demoteToStandby() {
    this.#stopTelemetryLoop()
    this.#resetTelemetryTracking()
    this.#client.demoteToStandby()
  }

  async shutdown({ drain = true, stopProcess = true, timeoutMs = 2_000 } = {}) {
    this.#stopTelemetryLoop()
    this.#resetTelemetryTracking()
    this.#clearTrackedDailySessionLeases()
    this.#started = false
    try {
      this.#unsubAuxInvalidate?.()
    } catch {}
    this.#unsubAuxInvalidate = null
    try {
      this.#unsubLocalClearer?.()
    } catch {}
    this.#unsubLocalClearer = null
    if (this.#ownsClient) {
      return this.#client.shutdown({
        drain: drain && !this.isStandby && !rustOwnsSchedulerState(),
        stopProcess,
        timeoutMs,
      })
    }
    if (drain && !this.isStandby && !rustOwnsSchedulerState()) {
      await this.drainPersistenceNow().catch((err) => {
        this.#onError?.(err, { phase: 'shutdown_drain' })
      })
    }
    return { ok: true }
  }

  async syncConfigNow(reason = 'manual') {
    if (this.#client.stopped) return { ok: false, skipped: 'stopped', config_version: this.#configVersion }
    if (isRustSchedulerTopologyOwner()) {
      return { ok: true, applied: false, skipped: 'rust_topology_owner', config_version: this.#configVersion }
    }
    if (this.#syncInFlight) {
      this.#syncPending = true
      return this.#syncInFlight
    }
    const forceAux = /endpoint|gemini|restore|manual|panel|pool/i.test(String(reason || ''))
    const run = async () => {
      let lastRes = { ok: true, applied: false, config_version: this.#configVersion }
      let driftRetries = 0
      do {
        this.#syncPending = false
        const nextVersion = Math.max(1, this.#configVersion + 1)
        const db = this.#resolveDb()
        const pgPool = this.#resolvePgPool(db)
        let dbPools = null
        let schedSnap = null
        let riskAuditPolicy = undefined
        if (pgPool && typeof pgPool.query === 'function') {
          if (forceAux) this.#geminiEnvsCache = null
          ;[dbPools, schedSnap, riskAuditPolicy] = await Promise.all([
            listSchedulerPoolsPgAsync(pgPool).catch(() => null),
            this.#ensureSchedulingSnapshotAsync().catch(() => null),
            this.#loadRiskAuditPolicyPgAsync(pgPool),
            this.#ensureApiEndpointsAsync(pgPool, { forceRefresh: forceAux }).catch(() => null),
            this.#ensureGeminiOwnerMapAsync(pgPool, { forceRefresh: forceAux }).catch(() => null),
          ])
        } else if (forceAux) {
          this.invalidateAuxiliaryCaches()
        }
        const snapshot = this.buildConfigSnapshot({
          configVersion: nextVersion,
          dbPools: dbPools ?? undefined,
          snapshot: schedSnap,
          riskAuditPolicy,
        })
        lastRes = await this.#client.syncConfig({
          config_version: snapshot.config_version,
          config_snapshot: snapshot,
        })
        const ackVersion = Number(lastRes?.config_version)
        if (lastRes?.applied === false && Number.isFinite(ackVersion) && ackVersion >= nextVersion) {
          this.#configVersion = Math.max(this.#configVersion, ackVersion)
          if (driftRetries < 2) {
            driftRetries += 1
            this.#syncPending = true
          }
        } else if (lastRes?.ok !== false) {
          const committed = Number.isFinite(ackVersion) && ackVersion > 0 ? ackVersion : nextVersion
          this.#configVersion = Math.max(this.#configVersion, committed)
          driftRetries = 0
          this.#configSyncDirty = false
          this.#configSyncRetryAt = 0
          this.#configSyncRetryDelayMs = 0
          this.#lastPushedTelemetryByKey.clear()
          this.#lastFullTelemetryPushAt = 0
        }
        this.invalidateLiveSnapshot()
        if (this.#started && !this.#client.stopped) {
          void this.fetchLiveSnapshot({ force: true }).catch(() => {})
        }
      } while (this.#syncPending && !this.#client.stopped)
      return lastRes
    }
    let promise
    promise = run()
      .catch((err) => {
        // buildConfigSnapshot 已提前更新 #lastSnapshot / 成员 / auto-tier 签名，各漂移检测会误以为已同步；
        // 这里记下“未提交”，由遥测 tick 退避重试（#3573）。
        this.#configSyncDirty = true
        this.#configSyncRetryDelayMs = this.#configSyncRetryDelayMs
          ? Math.min(CONFIG_SYNC_RETRY_MAX_MS, this.#configSyncRetryDelayMs * 2)
          : CONFIG_SYNC_RETRY_MIN_MS
        this.#configSyncRetryAt = Date.now() + this.#configSyncRetryDelayMs
        this.#onError?.(err, { phase: 'sync_config', reason })
        throw err
      })
      .finally(() => {
        if (this.#syncInFlight === promise) this.#syncInFlight = null
      })
    this.#syncInFlight = promise
    return promise
  }

  syncConfig(reason = 'manual') {
    return this.syncConfigNow(reason)
  }

  enqueueTelemetry(updates) {
    if (Array.isArray(updates)) {
      for (const u of updates) {
        if (u?.node_key) this.#lastPushedTelemetryByKey.delete(u.node_key)
      }
    }
    this.#client.enqueueTelemetry(updates)
  }

  /** Build & enqueue an immediate targeted telemetry update for one Codex VM (e.g. after 429/park/clear). */
  enqueueCodexVmTelemetry(rawVm, { now = Date.now() } = {}) {
    if (!rawVm?.id || this.#client?.stopped) return null
    const codexRt = this.#resolveCodexRuntime(rawVm.id)
    const vm = codexRt ? mergeCodexRuntimeIntoVm(rawVm, codexRt) : rawVm
    const { u5, u7, reset5hMs, reset7dMs } = extractQuotaDetailsForVm(vm, null, now)
    const statusLower = String(vm.status || '').toLowerCase()
    const schedOff = vm.schedulable === false && !isLeftoverQuotaScheduleOff(vm)
    const blockedProxy = proxyBlockedReason(vm.proxy)
    let schedulable = true
    let unschedReason = null
    if (vm.unschedulable) {
      schedulable = false
      unschedReason =
        typeof vm.unschedulable === 'object'
          ? String(vm.unschedulable.reason || vm.unschedulable.code || 'unschedulable')
          : String(vm.unschedulable)
    } else if (schedOff) {
      schedulable = false
      unschedReason = 'schedulable_false'
    } else if (statusLower === 'dead' || statusLower === 'error' || statusLower === 'disabled') {
      schedulable = false
      unschedReason = `vm_status_${statusLower}`
    }
    const tempPark = tempUnschedulableState(vm, now)
    if (schedulable && tempPark.active && !isSoftQuotaTempParkReason(tempPark.reason)) {
      schedulable = false
      unschedReason = tempPark.reason || 'temp_unschedulable'
    }
    const activeHoursRes = evaluateActiveHours(activeHoursOf(vm), now, vm.timezone)
    const activeHoursWindow = buildActiveHoursWindow(vm, now)
    const memLevel = this.#hostMemoryPressure?.levelForVm?.(vm) ?? hostMemoryLevelForVm(vm)
    const omitDynamicQuota = resolveRustDataplaneOwnedPlatforms().codex
    const update = {
      node_key: formatNodeKey('codex_vm', vm.id),
      schedulable,
      unschedulable_reason: unschedReason,
      active_hours_ok: Boolean(activeHoursRes.active),
      active_hours_window: activeHoursWindow,
      host_memory_pressure: memLevel === HOST_PRESSURE_CRITICAL,
      proxy_ready: vmProxyReady(vm, this.#resolveProxyPool(), blockedProxy),
      crag_license_ok: true,
      external_in_flight: 0,
      model_allowlist: normalizeModelAllowlist(vm),
      ...(!omitDynamicQuota
        ? {
            new_sessions_blocked: false,
            quota_reset_5h_at_ms: reset5hMs,
            quota_reset_7d_at_ms: reset7dMs,
            ...(u5 != null ? { quota_util_5h_pct: u5 } : {}),
            ...(u7 != null ? { quota_util_7d_pct: u7 } : {}),
          }
        : {}),
      ...tempUnschedulableTelemetryFields(vm, now),
    }
    this.#lastPushedTelemetryByKey.delete(update.node_key)
    this.#client.enqueueTelemetry?.([update])
    return update
  }

  #computeAutoTierSignature(now = Date.now(), snapshot = null) {
    const routing = this.#getRoutingConfig() || {}
    const resetPriority = routing.pool?.reset_priority !== false
    const vms = this.#getVms() || []
    const acctLookup =
      snapshot?.authoritative || (snapshot?.byAccountId?.size ?? 0) > 0
        ? buildAccountLookupFromSnapshot(snapshot.byAccountId)
        : buildAccountLookup(this.#accountQuota)
    const liveResetByKey = new Map()
    if (Array.isArray(this.#liveSnapshotCache?.data?.nodes)) {
      for (const n of this.#liveSnapshotCache.data.nodes) {
        if (n?.node_key && Number(n.quota_reset_7d_at_ms) > 0) {
          liveResetByKey.set(String(n.node_key), Number(n.quota_reset_7d_at_ms))
        }
      }
    }
    const parts = []
    for (const rawVm of vms) {
      if (!rawVm?.id) continue
      const codex = isCodexVm(rawVm)
      const codexRt = codex ? this.#resolveCodexRuntime(rawVm.id, snapshot) : null
      const vm = codexRt ? mergeCodexRuntimeIntoVm(rawVm, codexRt) : rawVm
      const nodeKey = formatNodeKey(codex ? 'codex_vm' : 'claude_vm', vm.id)
      const acct = findAccountForVm(vm, acctLookup)
      const manualLevel = vm?.policy?.priority ?? vm?.schedule_level_manual
      const liveReset7dMs = liveResetByKey.get(nodeKey) ?? null
      const schedInfo = codex
        ? codexScheduleLevel(vm, now, undefined, { resetPriority, fallbackResetAt: liveReset7dMs })
        : resolveCredentialScheduleLevel({
            vm,
            ...(manualLevel !== undefined ? { manualLevel } : {}),
            resetAt: resolveVmWeeklyResetAt({
              vm,
              unified: acct?.unified || vm?.unified || {},
              liveReset7dMs,
              now,
            }),
            now,
            resetPriority,
          })
      if (schedInfo.mode === 'auto') {
        parts.push(`${nodeKey}:${schedInfo.level}`)
      }
    }
    const geminiEnvs = this.#loadGeminiEnvs({ now })
    const geminiPrefs = this.#geminiSlotPrefs?.all?.() || this.#geminiSlotPrefs?.getAll?.() || {}
    for (const env of geminiEnvs) {
      const nodeId = String(env?.id ?? env?.env_id ?? env?.name ?? '').trim()
      if (!nodeId) continue
      const pref = geminiPrefs?.[nodeId] || null
      const schedInfo = resolveGeminiNodeScheduleLevel({ env, pref, now, resetPriority })
      if (schedInfo.mode === 'auto') {
        parts.push(`${formatNodeKey('gemini_env', nodeId)}:${schedInfo.level}`)
      }
    }
    return `${resetPriority ? '1' : '0'}|${parts.join(',')}`
  }

  async pushTelemetryNow(updates = null, { diff = false } = {}) {
    if (this.#client.stopped) return { ok: false, updated: 0 }
    const now = Date.now()
    const isExplicitArray = Array.isArray(updates)
    // Rust topology owner builds and pushes the full/diff batches itself; only targeted updates
    // from Node-side events still flow through.
    if (!isExplicitArray && isRustSchedulerTopologyOwner()) {
      return { ok: true, updated: 0, skipped: 'rust_topology_owner' }
    }
    let batch = updates
    let snapshot = null
    if (!isExplicitArray) {
      const db = this.#resolveDb()
      const pgPool = this.#resolvePgPool(db)
      if (pgPool && typeof pgPool.query === 'function') {
        const tasks = [
          this.#ensureSchedulingSnapshotAsync().catch(() => null),
          this.#ensureApiEndpointsAsync(pgPool).catch(() => null),
        ]
        if (this.#activePenaltiesObserved) {
          tasks.push(this.refreshActiveNodePenaltiesAsync().catch(() => null))
        }
        ;[snapshot] = await Promise.all(tasks)
      }
      batch = this.buildTelemetryBatch({ now, snapshot })
      if (this.#configSyncDirty && !this.isStandby && !this.#syncInFlight && now >= this.#configSyncRetryAt) {
        await this.syncConfigNow('config_sync_retry').catch(() => {})
      }
      // Auto-resync ConfigSnapshot when 7d reset / day boundary shifts any auto_weight_tier
      // or when dailySessionGate config was hot-reloaded.
      if (this.#lastSnapshot && !this.#syncInFlight) {
        const liveDailyGateCfg = this.#resolveDailySessionGate()?.getConfig?.() || null
        const prevDailyGate = this.#lastSnapshot?.anthropic_quota?.quota?.daily_session_gate
        const dailyGateChanged =
          Boolean(liveDailyGateCfg) &&
          JSON.stringify(normalizeDailySessionGate(liveDailyGateCfg)) !==
            JSON.stringify(normalizeDailySessionGate(prevDailyGate || {}))
        if (dailyGateChanged) {
          await this.syncConfigNow('daily_session_gate_changed').catch(() => {})
        } else if (this.#needsGeminiMembersConfigSync(this.#loadGeminiEnvs({ now }))) {
          // Reconcile __virtual_gemini__ membership when gemini_env nodes are added/removed
          // or re-enabled (e.g., vm2api-gemini starts/recovers after standby activation).
          await this.syncConfigNow('gemini_env_membership_changed').catch(() => {})
        } else if (
          this.#lastAutoTierSignature &&
          (!diff ||
            this.#autoTierCheckIntervalMs <= 0 ||
            now - this.#lastAutoTierCheckedAt >= this.#autoTierCheckIntervalMs)
        ) {
          this.#lastAutoTierCheckedAt = now
          const nextSig = this.#computeAutoTierSignature(now, snapshot)
          if (nextSig !== this.#lastAutoTierSignature) {
            void this.syncConfigNow('auto_weight_tier_rollover').catch(() => {})
          }
        }
      }
    }
    if (!batch.length) {
      if (!isExplicitArray && this.#lastPushedTelemetryByKey.size > 0) {
        this.#lastPushedTelemetryByKey.clear()
      }
      return { ok: true, updated: 0 }
    }

    let toPush = batch
    let serialized = null
    let isFullPush = !isExplicitArray
    if (!isExplicitArray) {
      serialized = batch.map((u) => [u.node_key, JSON.stringify(u), u])
      if (diff) {
        const fullHeartbeatDue =
          this.#telemetryFullHeartbeatMs <= 0 ||
          this.#lastFullTelemetryPushAt === 0 ||
          now - this.#lastFullTelemetryPushAt >= this.#telemetryFullHeartbeatMs
        let hasRemovedNodes = false
        if (!fullHeartbeatDue && this.#lastPushedTelemetryByKey.size > 0) {
          const currentKeys = new Set(serialized.map(([k]) => k))
          for (const prevKey of this.#lastPushedTelemetryByKey.keys()) {
            if (!currentKeys.has(prevKey)) {
              hasRemovedNodes = true
              break
            }
          }
        }
        if (fullHeartbeatDue || hasRemovedNodes) {
          toPush = batch
          isFullPush = true
        } else {
          const changed = []
          for (const [key, json, u] of serialized) {
            if (this.#lastPushedTelemetryByKey.get(key) !== json) {
              changed.push([key, json, u])
            }
          }
          if (!changed.length) {
            return { ok: true, updated: 0, skipped: 'unchanged' }
          }
          toPush = changed.map(([, , u]) => u)
          serialized = changed
          isFullPush = false
        }
      }
    }

    const payload = process.env.KIN_GATEWAY_EMBEDDED === '1' ? { source: 'control_plane', nodes: toPush } : toPush
    const res = await this.#client.pushTelemetry(payload)
    if (res?.ok !== false) {
      if (isExplicitArray) {
        for (const u of toPush) {
          if (u?.node_key) this.#lastPushedTelemetryByKey.delete(u.node_key)
        }
      } else if (isFullPush) {
        this.#lastPushedTelemetryByKey.clear()
        for (const [key, json] of serialized) {
          this.#lastPushedTelemetryByKey.set(key, json)
        }
        this.#lastFullTelemetryPushAt = now
      } else {
        for (const [key, json] of serialized) {
          this.#lastPushedTelemetryByKey.set(key, json)
        }
      }
      this.invalidateLiveSnapshot()
    }
    return res
  }

  pushTelemetry(updates = null) {
    return this.pushTelemetryNow(updates)
  }

  async drainPersistenceNow() {
    if (this.isStandby) return { skipped: 'standby', batches: 0, remaining: 0 }
    if (isEmbeddedRustGateway()) return { skipped: 'embedded_rust_gateway', batches: 0, remaining: 0 }
    if (isRustSchedulerTopologyOwner()) return { skipped: 'rust_topology_owner', batches: 0, remaining: 0 }
    return this.#client.drainAll({ onDrain: (batch) => this.#persistDrainBatch(batch) })
  }

  async health(opts = {}) {
    return this.#client.health(opts)
  }

  /**
   * Compute eligible `allowed_node_keys` intersection across the candidate snapshot
   * so mixed pools, `vm.policy.allowed_models`, `api_endpoint` prefixes/aliases,
   * Gemini 3P rules, and legacy key pins are strictly enforced by Rust Stage 0
   * while preserving Stage 4 fallback-pool visibility.
   */
  #legacyKeyPolicy(apiKeyRecord, fallbackPoolIds = null) {
    const policy = keyTierPolicyFromRecord(apiKeyRecord)
    if (!policy?.vm_pool_id) return policy
    return applyVmPool(policy, (id) => {
      const pool = this.#poolsById.get(String(id || ''))
      if (!pool) return null
      const vmIds = (pool.members || [])
        .filter((m) => m.enabled !== false && (m.node_type === 'claude_vm' || m.node_type === 'codex_vm'))
        .map((m) => m.node_id)
      if (pool.enabled === false || vmIds.length === 0) {
        return {
          id: pool.id,
          enabled: pool.enabled !== false,
          vm_ids: vmIds,
        }
      }
      if (
        Array.isArray(fallbackPoolIds) &&
        fallbackPoolIds.length > 0 &&
        apiKeyRecord?.pool_binding_mode !== 'strict_pool'
      ) {
        const merged = new Set(vmIds)
        for (const fbId of fallbackPoolIds) {
          const fbPool = this.#poolsById.get(String(fbId || ''))
          if (!fbPool || fbPool.enabled === false) continue
          for (const m of fbPool.members || []) {
            if (m.enabled !== false && (m.node_type === 'claude_vm' || m.node_type === 'codex_vm') && m.node_id) {
              merged.add(m.node_id)
            }
          }
        }
        return {
          id: pool.id,
          enabled: true,
          vm_ids: [...merged],
        }
      }
      return {
        id: pool.id,
        enabled: true,
        vm_ids: vmIds,
      }
    })
  }

  #computeAllowedNodeKeys({
    model,
    requestedEffort,
    modelFamily,
    nodeTypes,
    explicitAllowedNodeKeys,
    apiKeyRecord,
    apiKeyKind,
    poolAccess,
    pinned = false,
    gate = null,
    snapshot = null,
    quotaRequest = null,
    requestRisk = null,
    fallbackPoolIds = null,
  }) {
    const isMaster = apiKeyKind === 'master' || !apiKeyRecord
    const explicitSet = Array.isArray(explicitAllowedNodeKeys)
      ? new Set(explicitAllowedNodeKeys.map((k) => String(k || '').trim()).filter(Boolean))
      : null
    const typeFilter = Array.isArray(nodeTypes) && nodeTypes.length > 0 ? new Set(nodeTypes) : null
    const legacyPolicy = !isMaster && apiKeyRecord ? this.#legacyKeyPolicy(apiKeyRecord, fallbackPoolIds) : null
    const allowUnprefixedGemini3p =
      Boolean(poolAccess?.allowUnprefixedGemini3p) ||
      Boolean(pinned && (!typeFilter || typeFilter.has('gemini_env'))) ||
      (!isMaster && normalizeGroupType(apiKeyRecord?.group_type) === 'gemini')

    // Fast path: if snapshot has no inventory indexed yet, preserve explicit list as-is.
    if (this.#nodesByKey.size === 0) {
      return explicitSet ? [...explicitSet] : []
    }

    // Dynamic per-account model entitlement denials (`model_denied_until`) and alias-aware
    // allowlists stay in `#computeAllowedNodeKeys`; quota/plan/split/large-cold/daily-session
    // gates are evaluated natively inside Rust `kin-scheduler`.
    const gateNow = Date.now()
    const needsClaudeSnapshot = Boolean(
      model && !pinned && this.#hasClaudeNodes && (!typeFilter || typeFilter.has('claude_vm')),
    )
    const schedSnap = needsClaudeSnapshot
      ? snapshot ||
        this.#resolveSnapshotCache().getSchedulingSnapshotSync(() => this.#loadSchedulingSnapshotSync(), {
          now: gateNow,
          asyncRefresher: () => this.#loadSchedulingSnapshotAsync(),
        })
      : null
    const denyNode = (reason, nodeKey) => {
      if (!gate) return
      gate.denied ||= {}
      gate.denied[reason] ||= new Set()
      gate.denied[reason].add(nodeKey)
    }

    const useLegacyNodePins = Boolean(
      legacyPolicy && (!poolAccess || poolAccess.legacy === true) && apiKeyRecord?.pool_binding_mode !== 'strict_pool',
    )

    const matched = []
    for (const [nodeKey, nodeCfg] of this.#nodesByKey.entries()) {
      if (explicitSet && !explicitSet.has(nodeKey)) continue
      if (typeFilter && !typeFilter.has(nodeCfg.node_type)) continue

      const inv = this.#inventoryByKey.get(nodeKey)

      // Legacy key scope checks (group_type, allowed_vms, allowed_endpoints, allowed_gemini_envs, category)
      if (useLegacyNodePins) {
        if (nodeCfg.node_type === 'claude_vm' || nodeCfg.node_type === 'codex_vm') {
          if (legacyPolicy.category === 'api') continue
          if (inv?.item && !keyAllowsVm(legacyPolicy, inv.item)) continue
        } else if (nodeCfg.node_type === 'api_endpoint') {
          if (legacyPolicy.category === 'oauth') continue
          if (inv?.item && !keyAllowsEndpoint(legacyPolicy, inv.item)) continue
        } else if (nodeCfg.node_type === 'gemini_env') {
          if (legacyPolicy.category === 'api') continue
          if (!keyAllowsGeminiEnv(legacyPolicy, nodeCfg.node_id)) continue
        }
      }

      // Platform / model compatibility checks
      if (model) {
        if (nodeCfg.node_type === 'claude_vm') {
          if (modelFamily === 'openai' || modelFamily === 'gemini') continue
          const allowlist = inv?.item?.policy?.allowed_models ?? inv?.item?.allowed_models
          if (Array.isArray(allowlist) && allowlist.length > 0 && !modelMatchesAllowlist(model, allowlist)) {
            // A slot allowlist miss is a model gate (`model_not_allowed`), so
            // keep_pin_on_model_gate must see it in `model_gated_node_keys`.
            if (!pinned) denyNode('model_not_allowed', nodeKey)
            continue
          }
          if (!pinned && inv?.item) {
            const vmId = String(inv.item.id || nodeCfg.node_id)
            const raw = schedSnap?.byVmId?.get(vmId) || inv.item
            const accountId =
              schedSnap?.accountIdByVmId?.get(vmId) ||
              raw?.claude?.account_uuid ||
              inv.item?.claude?.account_uuid ||
              inv.item?.account_uuid ||
              vmId
            const snapEntry =
              (accountId ? schedSnap?.byAccountId?.get(String(accountId)) : null) ||
              schedSnap?.byAccountVmId?.get(vmId) ||
              null
            const account =
              snapEntry?.account ||
              (!schedSnap?.authoritative ? rawAccountForVm(this.#accountQuota, raw, accountId) : null) ||
              null
            // Only enforce per-account dynamic entitlement denial (`model_denied_until`),
            // `account_runtime.model_states` cooldowns (not synced to Rust), and model family here;
            // `fable_requires_max`, `weekly_split`, and `guard_large_cold` are owned natively by Rust.
            const verdict = slotAllowsModel({ vm: raw, account, model, fableRequiresMax: false })
            if (!verdict.ok) {
              denyNode(verdict.reason, nodeKey)
              continue
            }
            const modelKey = normalizeModelKey(model)
            const modelStates = snapEntry?.state?.model_states
            if (modelKey && modelStates && typeof modelStates === 'object') {
              let waitedReason = null
              for (const ck of modelCooldownKeys(modelKey)) {
                const ms = modelStates[ck]
                if (ms && Number(ms.cooldown_until) > gateNow) {
                  waitedReason =
                    ms.reason === 'fable_rate_limited'
                      ? 'fable_quota'
                      : ck === FABLE_FAMILY_KEY
                        ? 'fable_cooldown'
                        : 'model_cooldown'
                  break
                }
              }
              if (waitedReason) {
                if (gate) gate.waited = true
                denyNode(waitedReason, nodeKey)
                continue
              }
            }
          }
        } else if (nodeCfg.node_type === 'codex_vm') {
          if (modelFamily === 'claude' || modelFamily === 'gemini') continue
          const allowlist = inv?.item?.policy?.allowed_models ?? inv?.item?.allowed_models
          if (Array.isArray(allowlist) && allowlist.length > 0 && !modelMatchesAllowlist(model, allowlist)) {
            continue
          }
        } else if (nodeCfg.node_type === 'gemini_env') {
          if (modelFamily === 'claude' || (!allowUnprefixedGemini3p && modelFamily === 'openai')) continue
          if (inv?.item && !geminiEnvServesModelLocal(inv.item, model, { allowUnprefixedGemini3p, requestedEffort }))
            continue
        } else if (nodeCfg.node_type === 'api_endpoint') {
          if (inv?.item && !endpointServesModelLocal(inv.item, model)) continue
        }
      }

      matched.push(nodeKey)
    }

    // If every node was filtered out, emit a non-matching sentinel so Rust does NOT treat [] as "allow all".
    if (matched.length === 0) {
      if (gate) gate.matchedNone = true
      return ['__no_eligible_node__']
    }
    // If every node in the snapshot matched and no explicit list was passed, return [] to keep payload compact.
    if (!explicitSet && matched.length === this.#nodesByKey.size) {
      return []
    }
    return matched
  }

  #buildAcquireRequest(params = {}, { snapshot = null } = {}) {
    const model = String(params.model || '').trim()
    const dispatchModel = resolveGeminiModelAlias(model, { aliasMap: getGeminiPolicyAliasMap() })
    const protocol = String(params.protocol || '').trim()
    const modelFamily = params.modelFamily || params.model_family || inferModelFamily(dispatchModel, protocol)
    const nodeTypes = params.nodeTypes || params.node_types || null
    const poolAccess = params.poolAccess || params.pool_access || null
    const apiKeyRecord = params.apiKeyRecord || params.api_key_record || null
    const apiKeyKind = params.apiKeyKind || params.api_key_kind || null
    const ownerScope = params.ownerScope || params.owner_scope || null

    const isMasterKey = apiKeyKind === 'master' || (!apiKeyRecord && !poolAccess)
    const keyDefaultPoolId = !isMasterKey ? String(apiKeyRecord?.default_pool_id || '').trim() || null : null
    const legacyVmPoolId =
      !isMasterKey && apiKeyRecord ? keyTierPolicyFromRecord(apiKeyRecord)?.vm_pool_id || null : null
    let originPoolId = String(
      params.originPoolId ??
        params.origin_pool_id ??
        poolAccess?.originPool?.id ??
        poolAccess?.effectivePool?.id ??
        keyDefaultPoolId ??
        legacyVmPoolId ??
        '',
    ).trim()

    if (!originPoolId) {
      originPoolId = resolveVirtualPoolId({
        modelFamily,
        nodeTypes,
        provider: params.provider,
      })
    }

    const jevDowngradePoolId = String(params.jevDowngradePoolId ?? params.jev_downgrade_pool_id ?? '').trim() || null

    const fallbackChain = collectFallbackChainPoolIds(originPoolId, this.#poolsById)

    const pinNodeKey = params.pinNodeKey ?? params.pin_node_key ?? null
    const gate = {}
    let api_key_scope = params.apiKeyScope || params.api_key_scope || null
    if (!api_key_scope) {
      const explicitKeys = params.allowedNodeKeys || params.allowed_node_keys || null
      const allowedNodeKeys = this.#computeAllowedNodeKeys({
        model,
        requestedEffort: params.requestedEffort ?? params.requested_effort,
        modelFamily,
        nodeTypes,
        explicitAllowedNodeKeys: explicitKeys,
        apiKeyRecord,
        apiKeyKind,
        poolAccess,
        pinned: Boolean(pinNodeKey),
        gate,
        snapshot,
        fallbackPoolIds: fallbackChain,
      })
      api_key_scope = buildApiKeyScope({
        apiKeyRecord,
        apiKeyKind,
        poolAccess,
        ownerScope,
        allowedNodeKeys,
        allowedModels: params.allowedModels || params.allowed_models || null,
        originPoolId,
        model,
        allowPoolFallbackChain: fallbackChain,
      })
    }

    const isAdminDiagnostic = Boolean(params.isAdminDiagnostic ?? params.is_admin_diagnostic ?? false)
    const isAdminPin = isAdminDiagnostic && Boolean(pinNodeKey)

    const rawRequestId = String(params.requestId ?? params.request_id ?? '').trim() || crypto.randomUUID()
    const resolvedProtocol =
      protocol ||
      (modelFamily === 'claude'
        ? 'anthropic'
        : modelFamily === 'openai'
          ? 'openai'
          : modelFamily === 'gemini'
            ? 'google'
            : 'http')
    const requestId = scopeSchedulerRequestId(rawRequestId, {
      api_key_scope,
      origin_pool_id: originPoolId,
      jev_downgrade_pool_id: jevDowngradePoolId,
      model,
      model_family: modelFamily,
      protocol: resolvedProtocol,
      pin_node_key: pinNodeKey,
      is_admin_diagnostic: isAdminDiagnostic,
    })
    const sessionId = String(params.sessionId ?? params.session_id ?? '').trim() || crypto.randomUUID()
    const attemptNo = Math.max(1, Number(params.attemptNo ?? params.attempt_no ?? 1) || 1)
    const minConfigVersion =
      Number(params.minConfigVersion ?? params.min_config_version ?? this.#configVersion ?? 0) || 0

    const rawAffinity =
      params.sessionAffinityFirst ??
      params.session_affinity_first ??
      this.#getRoutingConfig()?.pool?.session_affinity_first
    const sessionAffinityFirst = rawAffinity === undefined || rawAffinity === null ? true : rawAffinity === true

    const explicitQuotaGroup =
      typeof (params.quotaGroup ?? params.quota_group) === 'string' &&
      String(params.quotaGroup ?? params.quota_group).trim()
        ? String(params.quotaGroup ?? params.quota_group).trim()
        : null
    const isGeminiDispatch =
      originPoolId === VIRTUAL_POOL_IDS.gemini ||
      modelFamily === 'gemini' ||
      resolvedProtocol.startsWith('google') ||
      (Array.isArray(nodeTypes) && nodeTypes.includes('gemini_env')) ||
      (Array.isArray(api_key_scope?.allowed_node_keys) &&
        api_key_scope.allowed_node_keys.some((k) => String(k).startsWith('gemini_env:')))
    const quotaGroup =
      explicitQuotaGroup || (isGeminiDispatch && dispatchModel ? quotaGroupForModel(dispatchModel) : null)

    const isFableReq = Boolean(
      params.isFableModel ?? params.is_fable_model ?? (modelFamily === 'claude' && isFableModel(model)),
    )
    let isLargeCold = Boolean(params.isLargeCold ?? params.is_large_cold ?? false)
    let estimatedUncachedTokens = params.estimatedUncachedTokens ?? params.estimated_uncached_tokens ?? null
    const quotaRequest = params.quotaRequest ?? params.quota_request ?? null
    const requestRisk = params.requestRisk ?? params.request_risk ?? null
    if (modelFamily === 'claude' && (quotaRequest?.body || requestRisk)) {
      const routingQuota = this.#getRoutingConfig()?.quota || {}
      const threshold = largeColdThresholdOf(routingQuota)
      let stickyAccountId = null
      const stickyBind = this.#liveStickyBindings.get(`session\0${originPoolId}\0${modelFamily}\0${sessionId}`)
      if (stickyBind?.node_id) {
        const inv = this.#inventoryByKey.get(formatNodeKey('claude_vm', stickyBind.node_id))
        stickyAccountId =
          inv?.account?.account_id || inv?.item?.claude?.account_uuid || inv?.item?.account_uuid || stickyBind.node_id
      }
      const risk = resolveRequestRisk({ requestRisk, quotaRequest }, stickyAccountId, routingQuota)
      if (risk) {
        const uncached = Math.max(0, Math.round(Number(risk.uncachedTokens) || 0))
        if (estimatedUncachedTokens == null) estimatedUncachedTokens = uncached
        if (params.isLargeCold === undefined && params.is_large_cold === undefined) {
          isLargeCold = Boolean(risk.largeCold === true || (risk.cold !== false && uncached >= threshold))
        }
      }
    }

    const rawModelGroup = params.modelGroup ?? params.model_group
    let modelGroup = rawModelGroup != null ? String(rawModelGroup).trim() || null : null
    if (!modelGroup && isGeminiDispatch && dispatchModel) {
      // If any tracked Gemini env carries per-model quotas matching this resolved model/effort, pass the
      // normalized per-model key so Rust checks per-model/effort exhaustion accurately.
      const requestedEffort = params.requestedEffort ?? params.requested_effort ?? null
      const policyAliasMap = getGeminiPolicyAliasMap()
      const defaultEffort = resolveGeminiDefaultEffort(dispatchModel)
      const cleanedModel = stripAntigravityPrefix(dispatchModel.replace(/^models\//i, ''))
        .trim()
        .toLowerCase()
      const effectiveEffort = String(requestedEffort || defaultEffort || '')
        .trim()
        .toLowerCase()
      const effortSuffix = requestedEffort ? String(requestedEffort).trim().toLowerCase() : ''
      const fallbackKey =
        effortSuffix && !cleanedModel.endsWith(`-${effortSuffix}`) ? `${cleanedModel}-${effortSuffix}` : cleanedModel
      let matchedPerModelKey = null
      for (const env of this.#loadGeminiEnvs()) {
        if (!Array.isArray(env?.account?.quotas) || !env.account.quotas.length) continue
        const envModels = Array.isArray(env?.models)
          ? env.models.map((x) => (typeof x === 'string' ? x : String(x?.id ?? x?.name ?? ''))).filter(Boolean)
          : []
        const resolved = envModels.length
          ? resolveUpstreamModel(dispatchModel, envModels, {
              allowUnprefixedNonGemini: true,
              catalogIndex: indexAccountModelCatalog(env.account),
              requestedEffort,
              defaultEffort,
              aliasMap: policyAliasMap,
            })
          : null
        const targetKey = resolved?.upstreamModel
          ? stripAntigravityPrefix(String(resolved.upstreamModel).replace(/^models\//i, ''))
              .trim()
              .toLowerCase()
          : fallbackKey
        const effortKey =
          effectiveEffort && !targetKey.endsWith(`-${effectiveEffort}`) ? `${targetKey}-${effectiveEffort}` : null
        for (const q of env.account.quotas) {
          const qk = stripAntigravityPrefix(String(q?.model || '').replace(/^models\//i, ''))
            .trim()
            .toLowerCase()
          if (qk === targetKey) {
            matchedPerModelKey = targetKey
            break
          }
          if (effortKey && qk === effortKey) {
            matchedPerModelKey = effortKey
            break
          }
          if (!resolved?.upstreamModel && qk === cleanedModel) {
            matchedPerModelKey = cleanedModel
            break
          }
        }
        if (matchedPerModelKey) break
      }
      modelGroup = matchedPerModelKey || quotaGroupForModel(dispatchModel)
    }
    const bypassModelGroupQuota = Boolean(params.bypassModelGroupQuota ?? params.bypass_model_group_quota ?? isAdminPin)

    const req = {
      request_id: requestId,
      attempt_no: attemptNo,
      controller_epoch: String(params.controllerEpoch ?? params.controller_epoch ?? this.#client.controllerEpoch),
      min_config_version: minConfigVersion,
      origin_pool_id: originPoolId,
      jev_downgrade_pool_id: jevDowngradePoolId,
      api_key_scope,
      model: dispatchModel,
      ...(params.inputAudio === true || params.input_audio === true ? { input_audio: true } : {}),
      ...(params.isToolContinuation || params.is_tool_continuation ? { is_tool_continuation: true } : {}),
      ...(params.codexResponseNode ? { codex_response_node: params.codexResponseNode } : {}),
      ...(quotaGroup ? { quota_group: quotaGroup } : {}),
      model_family: modelFamily,
      protocol: resolvedProtocol,
      machine_id: params.machineId !== undefined ? params.machineId : (params.machine_id ?? null),
      session_id: sessionId,
      ...(params.legacySessionId || params.legacy_session_id
        ? { legacy_session_id: String(params.legacySessionId ?? params.legacy_session_id).trim() }
        : {}),
      session_id_source: params.sessionIdSource ?? params.session_id_source ?? null,
      parent_session_id: params.parentSessionId ?? params.parent_session_id ?? null,
      is_ephemeral_probe: Boolean(params.isEphemeralProbe ?? params.is_ephemeral_probe ?? false),
      no_queue: Boolean(params.noQueue ?? params.no_queue ?? false),
      skip_session_gate: Boolean(params.skipSessionGate ?? params.skip_session_gate ?? false),
      is_admin_diagnostic: isAdminDiagnostic,
      session_affinity_first: sessionAffinityFirst,
      pin_node_key: pinNodeKey,
      exclude_nodes: Array.isArray(params.excludeNodes ?? params.exclude_nodes)
        ? [...new Set((params.excludeNodes ?? params.exclude_nodes).map(String).filter(Boolean))]
        : [],
      is_large_cold: isLargeCold,
      ...(estimatedUncachedTokens != null && Number.isFinite(Number(estimatedUncachedTokens))
        ? { estimated_uncached_tokens: Math.max(0, Math.round(Number(estimatedUncachedTokens))) }
        : {}),
      is_fable_model: isFableReq,
      ...(modelGroup ? { model_group: modelGroup } : {}),
      bypass_model_group_quota: bypassModelGroupQuota,
    }
    // 238 keep_pin_on_model_gate: tell Rust which nodes were dropped only for
    // this model, so a session whose home is among them borrows and keeps its pin.
    if (this.#getRoutingConfig()?.pool?.keep_pin_on_model_gate === true) {
      req.keep_pin_on_model_gate = true
      const gated = new Set(params.modelGatedNodeKeys ?? params.model_gated_node_keys ?? [])
      for (const [reason, nodes] of Object.entries(gate.denied || {})) {
        if (MODEL_GATE_REASONS.has(reason) || MODEL_WAIT_REASONS.has(reason)) for (const k of nodes) gated.add(k)
      }
      if (gated.size) req.model_gated_node_keys = [...gated]
    }
    // Out-of-band (non-enumerable, never serialized): which nodes the JS gate dropped and why.
    Object.defineProperty(req, JS_GATE, { value: gate, enumerable: false })
    return req
  }

  #dailySessionLimitError(statuses = [], explain = null, now = Date.now()) {
    let earliestMs = null
    let earliestIso = null
    for (const st of statuses || []) {
      const ms = Number(st?.reset_at_ms)
      if (!Number.isFinite(ms) || ms <= 0) continue
      if (earliestMs == null || ms < earliestMs) {
        earliestMs = ms
        earliestIso = st?.reset_at || new Date(ms).toISOString()
      }
    }
    const retryAfterSec = earliestMs != null ? Math.max(1, Math.ceil((earliestMs - now) / 1000)) : 60
    const message = earliestIso
      ? `Anthropic accounts have reached their daily new session limit; resets at ${earliestIso}`
      : 'Anthropic accounts have reached their daily new session limit'
    return new SchedulerApiError({
      status: 429,
      code: 'daily_session_limit',
      message,
      retryAfterSec,
      ...(explain != null ? { explain } : {}),
    })
  }

  #isDailySessionUnavailableOnly(statuses = []) {
    if (!Array.isArray(statuses) || statuses.length === 0) return false
    return statuses.every((st) => {
      if (!st?.degraded && !st?.hydrating) return false
      const limit = Number(st?.limit || 0)
      const used = Number(st?.used || 0)
      const pending = Number(st?.pending || 0)
      return !(limit > 0 && used + pending >= limit)
    })
  }

  #dailySessionUnavailableError(statuses = [], explain = null) {
    const hydratingOnly = statuses.length > 0 && statuses.every((st) => st?.hydrating && !st?.degraded)
    const code = hydratingOnly ? 'daily_session_gate_hydrating' : 'daily_session_gate_unavailable'
    return new SchedulerApiError({
      status: 503,
      code,
      message: hydratingOnly
        ? 'Anthropic daily session gate is initializing'
        : 'Anthropic daily session gate is temporarily unavailable',
      retryAfterSec: 5,
      ...(explain != null ? { explain } : {}),
    })
  }

  #dailySessionBlockedStatusesFromExplain(
    explain,
    req,
    extraStatuses = [],
    now = Date.now(),
    dsgExcludedNodeKeys = null,
  ) {
    const dailyGate = this.#resolveDailySessionGate()
    if (!dailyGate) return []
    if (req?.is_admin_diagnostic) {
      return []
    }
    if (req?.[JS_GATE]?.waited === true) {
      return []
    }
    const order = Array.isArray(explain?.order) ? explain.order : null
    if (
      order?.some((entry) =>
        String(entry?.node || entry?.node_key || '')
          .trim()
          .startsWith('claude_vm:'),
      )
    ) {
      return []
    }
    const statuses = [...(extraStatuses || [])]
    const excluded = Array.isArray(explain?.excluded) ? explain.excluded : null
    if (excluded) {
      const hasOtherTempBlock = excluded.some((e) => {
        const nodeKey = String(e?.node || e?.node_key || '').trim()
        if (nodeKey && !nodeKey.startsWith('claude_vm:')) return false
        const reason = String(e?.reason || '')
        if (
          [
            'node_cooldown',
            'model_cooldown',
            'capacity_full',
            'rpm_exceeded',
            'quota_exhausted',
            'memory_pressure',
            'proxy_not_ready',
          ].includes(reason)
        ) {
          return true
        }
        if (reason === 'explicit_exclude') {
          return !(dsgExcludedNodeKeys instanceof Set && dsgExcludedNodeKeys.has(nodeKey))
        }
        return false
      })
      if (hasOtherTempBlock) return []
      for (const entry of excluded) {
        if (entry?.reason !== 'new_session_blocked') continue
        const nodeKey = String(entry?.node || entry?.node_key || '').trim()
        if (!nodeKey.startsWith('claude_vm:')) continue
        const vm = this.#resolveClaudeVmById(nodeKey.slice('claude_vm:'.length))
        if (!vm) continue
        const st = dailyGate.statusForVm(vm, now)
        if (st?.blocked) statuses.push(st)
      }
    }
    return statuses
  }

  #dailySessionExhaustedError(err, req, extraStatuses = [], now = Date.now(), dsgExcludedNodeKeys = null) {
    if (!(err instanceof SchedulerApiError)) return null
    if (err.code !== 'pool_exhausted' && err.status !== 503) return null
    const statuses = this.#dailySessionBlockedStatusesFromExplain(
      err.explain,
      req,
      extraStatuses,
      now,
      dsgExcludedNodeKeys,
    )
    if (!statuses.length) return null
    if (this.#isDailySessionUnavailableOnly(statuses)) {
      return this.#dailySessionUnavailableError(statuses, err.explain ?? null)
    }
    return this.#dailySessionLimitError(statuses, err.explain ?? null, now)
  }

  #allQueuedGeminiNodesQuotaExhausted(explain, req, now = Date.now()) {
    if (req?.bypass_model_group_quota) return false
    const group = String(req?.model_group || '').trim()
    if (!group) return false
    const order = Array.isArray(explain?.order) ? explain.order : []
    if (!order.length) return false
    const orderKeys = order.map((entry) => String(entry?.node || entry?.node_key || '').trim()).filter(Boolean)
    if (!orderKeys.length || !orderKeys.every((k) => k.startsWith('gemini_env:'))) return false
    const envByKey = new Map()
    for (const env of this.#loadGeminiEnvs()) {
      const id = String(env?.id ?? env?.env_id ?? env?.name ?? '').trim()
      if (id) envByKey.set(formatNodeKey('gemini_env', id), env)
    }
    return orderKeys.every((key) => {
      const env = envByKey.get(key)
      if (!env) return false
      const quotas = buildGeminiModelGroupQuotas(env.account, now, { models: env.models })
      const entry = quotas[group]
      if (!entry) return false
      const resetPassed = entry.reset_at_ms != null && entry.reset_at_ms > 0 && entry.reset_at_ms <= now
      return !resetPassed && (entry.exhausted === true || entry.remaining_fraction <= 0)
    })
  }

  #geminiQuotaRetryAfterSec(explain, req, now = Date.now()) {
    const group = String(req?.model_group || '').trim()
    if (!group) return null
    const excludedKeys = new Set(
      (Array.isArray(explain?.excluded) ? explain.excluded : [])
        .filter((e) => e?.reason === 'quota_exhausted')
        .map((e) => String(e?.node || e?.node_key || '').trim())
        .filter((k) => k.startsWith('gemini_env:')),
    )
    if (!excludedKeys.size) {
      for (const entry of Array.isArray(explain?.order) ? explain.order : []) {
        const key = String(entry?.node || entry?.node_key || '').trim()
        if (key.startsWith('gemini_env:')) excludedKeys.add(key)
      }
    }
    let earliestMs = null
    for (const env of this.#loadGeminiEnvs()) {
      const id = String(env?.id ?? env?.env_id ?? env?.name ?? '').trim()
      if (!id) continue
      const key = formatNodeKey('gemini_env', id)
      if (excludedKeys.size && !excludedKeys.has(key)) continue
      const quotas = buildGeminiModelGroupQuotas(env.account, now, { models: env.models })
      const entry = quotas[group]
      const resetMs = Number(entry?.reset_at_ms)
      if (Number.isFinite(resetMs) && resetMs > now) {
        earliestMs = earliestMs == null ? resetMs : Math.min(earliestMs, resetMs)
      }
    }
    return earliestMs != null ? Math.max(1, Math.ceil((earliestMs - now) / 1000)) : null
  }

  #rethrowGated(err, req, dailyRejectedStatuses = [], dsgExcludedNodeKeys = null) {
    if (err instanceof SchedulerApiError && err.code === 'pool_exhausted') {
      if (fableRequiresMaxFromExhausted(err.explain, req?.[JS_GATE])) {
        throw fableRequiresMaxError(err.explain)
      }
      if (quotaGuardTooLargeFromExhausted(err.explain, req?.[JS_GATE])) {
        throw quotaGuardTooLargeError(err.explain)
      }
      if (
        geminiQuotaExhaustedFromExplain(err.explain, req) ||
        this.#allQueuedGeminiNodesQuotaExhausted(err.explain, req)
      ) {
        const retryAfterSec = err.retryAfterSec ?? this.#geminiQuotaRetryAfterSec(err.explain, req)
        throw geminiQuotaExhaustedError(err.explain, retryAfterSec)
      }
    }
    const dailyErr = this.#dailySessionExhaustedError(err, req, dailyRejectedStatuses, Date.now(), dsgExcludedNodeKeys)
    if (dailyErr) throw dailyErr
    throw err
  }

  async #prepareDailySessionContinuingHints(req) {
    const dailyGate = this.#resolveDailySessionGate()
    if (!dailyGate) return
    const cfg = dailyGate.getConfig?.()
    if (!cfg?.enabled) return
    if (typeof dailyGate.whenReady === 'function') {
      await dailyGate.whenReady().catch(() => {})
    }
    if (req?.is_admin_diagnostic) return
    const sid = String(req?.session_id || '').trim()
    if (!sid || typeof dailyGate.findCommittedAccountsForSessionAsync !== 'function') return
    const committedAccounts = await dailyGate.findCommittedAccountsForSessionAsync(sid)
    if (!committedAccounts?.length) return
    const accSet = new Set(committedAccounts)
    const keys = new Set(Array.isArray(req.continuing_node_keys) ? req.continuing_node_keys : [])
    for (const vm of this.#candidateClaudeVms()) {
      if (accSet.has(resolveAccountSessionKey(vm))) {
        keys.add(formatNodeKey('claude_vm', vm.id))
      }
    }
    for (const vm of this.#getVms() || []) {
      if (!vm?.id || isCodexVm(vm)) continue
      if (accSet.has(resolveAccountSessionKey(vm))) {
        keys.add(formatNodeKey('claude_vm', vm.id))
      }
    }
    if (keys.size) {
      req.continuing_node_keys = [...keys]
    }
  }

  #poolTimeoutsFor(poolId, opts = {}) {
    const startId = String(poolId || '')
    const pool = this.#poolsById.get(startId)
    const chainPools = collectFallbackChainPoolIds(startId, this.#poolsById)
      .map((id) => this.#poolsById.get(id))
      .filter(Boolean)
    const combinedPoolQueueWait =
      chainPools.length > 0
        ? chainPools.reduce(
            (sum, p) => sum + (Number(p?.queue_wait_ms) || 0) + (Number(p?.session_busy_wait_ms) || 0),
            0,
          )
        : undefined
    const explicitQueueWait = opts.queueWaitMs ?? opts.queue_wait_ms
    const effectiveQueueWait =
      explicitQueueWait != null && combinedPoolQueueWait != null
        ? Math.max(Number(explicitQueueWait) || 0, Number(combinedPoolQueueWait) || 0)
        : (explicitQueueWait ?? combinedPoolQueueWait)
    return {
      signal: opts.signal,
      timeoutMs: opts.timeoutMs,
      sessionQueueTimeoutMs:
        opts.sessionQueueTimeoutMs ?? opts.session_queue_timeout_ms ?? pool?.session_queue_timeout_ms,
      sessionBusyWaitMs: opts.sessionBusyWaitMs ?? opts.session_busy_wait_ms ?? pool?.session_busy_wait_ms,
      queueWaitMs: effectiveQueueWait,
    }
  }

  /**
   * Make `explain.affinity.notes` answer "why did this conversation leave its
   * account": add the bound node when Rust left it without a note, and attach
   * the reason that node was passed over. Persisted per attempt as
   * `request_attempts.selection_notes_json`.
   */
  #annotateSessionMove(res, req) {
    const affinity = res?.explain?.affinity
    if (!affinity) return res
    const notes = Array.isArray(affinity.notes) ? affinity.notes : []
    const prior = res.prior_node_key
    const moved = Boolean(prior) && prior !== res.selected_node?.node_key
    if (moved && !notes.some((n) => n.node === prior)) notes.push({ why: 'session_moved', node: prior })
    for (const note of notes) {
      const hit = (res.explain.excluded || []).find((e) => e.node === note.node)
      const reason = hit
        ? this.#jsExcludeReason(hit, req)
        : note.why === 'session_moved' && req.is_ephemeral_probe
          ? 'ephemeral_probe'
          : null
      if (reason) note.reason = reason
      if (hit?.detail && reason === hit.reason) note.detail = String(hit.detail).slice(0, 200)
    }
    if (notes.length) affinity.notes = notes
    return res
  }

  /** Nodes the JS scope filter removed reach Rust as a narrowed scope; name the gate instead. */
  #jsExcludeReason(entry, req) {
    if (entry.reason !== 'key_scope_filtered' && entry.reason !== 'explicit_exclude') return entry.reason
    for (const [reason, nodes] of Object.entries(req?.[JS_GATE]?.denied || {})) {
      if (nodes.has(entry.node)) return reason
    }
    const node = this.#nodesByKey.get(entry.node)
    if (node?.node_type !== 'gemini_env') return entry.reason
    const env = this.#loadGeminiEnvs().find((e) => String(e?.id ?? e?.env_id ?? e?.name ?? '') === node.node_id)
    return geminiUnschedulableReason(env) || (env?.proxy_ready === false ? 'proxy_not_ready' : entry.reason)
  }

  #resolveExitIdForSelectedNode(selected) {
    if (!selected?.node_id) return null
    const nodeId = String(selected.node_id)
    const nodeType = String(selected.node_type || '')
    const proxyPool = this.#resolveProxyPool()
    if (nodeType === 'api_endpoint') {
      const cached = Array.isArray(this.#apiEndpointsCache)
        ? this.#apiEndpointsCache.find((e) => String(e?.id || '') === nodeId)
        : null
      const ep =
        cached || (typeof this.#apiEndpointStore?.get === 'function' ? this.#apiEndpointStore.get(nodeId) : null)
      return resolveExitId({ proxyUrl: ep?.proxy_url || ep?.proxyUrl || null })
    }
    if (typeof proxyPool?.findByVmId === 'function') {
      const hit = proxyPool.findByVmId(nodeId)
      if (typeof hit?.id === 'string' && hit.id.trim()) return hit.id.trim()
    }
    if (nodeType === 'gemini_env') {
      const env = this.#loadGeminiEnvs().find((e) => String(e?.id ?? e?.env_id ?? e?.name ?? '') === nodeId)
      if (!env) return null
      return resolveExitId({
        vm: { id: nodeId, proxy_id: env.proxy_id, proxy: env.proxy },
        proxyUrl: env.proxy_url || env.proxyUrl || null,
      })
    }
    const vm = (this.#getVms() || []).find((v) => String(v?.id || '') === nodeId) || null
    return vm ? resolveExitId({ vm, proxyPool }) : null
  }

  #trackLeaseExitId(res) {
    const leaseId = String(res?.lease_id || '').trim()
    if (!leaseId) return
    const exitId = this.#resolveExitIdForSelectedNode(res?.selected_node)
    if (!exitId) {
      this.#leaseExitIds.delete(leaseId)
      return
    }
    if (this.#leaseExitIds.size >= 16384) {
      const oldest = this.#leaseExitIds.keys().next().value
      if (oldest !== undefined) this.#leaseExitIds.delete(oldest)
    }
    this.#leaseExitIds.set(leaseId, exitId)
  }

  #takeLeaseExitId(leaseId) {
    if (!leaseId) return null
    const hit = this.#leaseExitIds.get(leaseId) ?? null
    if (hit !== null) this.#leaseExitIds.delete(leaseId)
    return hit
  }

  async acquireNode(params = {}, opts = {}) {
    const snapOrPromise = this.#getOrWarmSnapshotForRequest(params)
    const snapshot = snapOrPromise && typeof snapOrPromise.then === 'function' ? await snapOrPromise : snapOrPromise
    const req = this.#buildAcquireRequest(params, { snapshot })
    await this.#prepareDailySessionContinuingHints(req)
    const callOpts = this.#poolTimeoutsFor(req.jev_downgrade_pool_id || req.origin_pool_id, opts)
    let res
    try {
      res = await this.#client.acquire(req, callOpts)
    } catch (err) {
      this.#rethrowGated(err, req)
    }
    this.invalidateLiveSnapshot()
    this.#trackDailySessionLease(res, req)
    this.#trackLeaseExitId(res)
    return { ...this.#annotateSessionMove(res, req), _request: req }
  }

  async switchNode(params = {}, opts = {}) {
    const release_lease_id = String(params.releaseLeaseId ?? params.release_lease_id ?? '').trim()
    this.#clearDailySessionLease(release_lease_id)
    const rawFailure = params.failure || {}
    const http_status = Number(rawFailure.http_status ?? rawFailure.httpStatus ?? 0) || 0
    const rawErrorClass = rawFailure.error_class ?? rawFailure.errorClass
    const error_class = normalizeSchedulerErrorClass(rawErrorClass, {
      status: http_status,
      errorCode: rawFailure.error_code || rawFailure.errorCode,
      reason: rawFailure.reason,
      scope: rawFailure.scope,
      upstreamType: rawFailure.upstream_type || rawFailure.upstreamType,
      isTimeout: Boolean(rawFailure.is_timeout || rawFailure.isTimeout),
      isTransport: Boolean(rawFailure.is_transport || rawFailure.isTransport),
    })

    const rawCooldownScope = rawFailure.cooldown_scope ?? rawFailure.cooldownScope
    const cooldownScope =
      typeof rawCooldownScope === 'string' && rawCooldownScope.trim() ? rawCooldownScope.trim() : null
    const trackedExitId = this.#takeLeaseExitId(release_lease_id)
    const rawExitId = rawFailure.exit_id ?? rawFailure.exitId ?? trackedExitId
    const exitId = typeof rawExitId === 'string' && rawExitId.trim() ? rawExitId.trim() : null
    const failure = {
      http_status,
      error_class,
      ...(rawFailure.error_signature != null ? { error_signature: String(rawFailure.error_signature) } : {}),
      ...(rawFailure.error_message != null ? { error_message: String(rawFailure.error_message) } : {}),
      ...(rawFailure.retry_after_sec != null && Number.isFinite(Number(rawFailure.retry_after_sec))
        ? { retry_after_sec: Math.max(0, Math.round(Number(rawFailure.retry_after_sec))) }
        : {}),
      ...(cooldownScope ? { cooldown_scope: cooldownScope } : {}),
      ...(exitId ? { exit_id: exitId } : {}),
      ...(rawFailure.quota_headers ? { quota_headers: rawFailure.quota_headers } : {}),
    }

    const rawNext = params.nextAttempt ?? params.next_attempt ?? {}
    const nextParams = {
      ...rawNext,
      attemptNo: Math.max(2, Number(rawNext.attemptNo ?? rawNext.attempt_no ?? 2) || 2),
    }
    const snapOrPromise = this.#getOrWarmSnapshotForRequest(nextParams)
    const snapshot = snapOrPromise && typeof snapOrPromise.then === 'function' ? await snapOrPromise : snapOrPromise
    const next_attempt = this.#buildAcquireRequest(nextParams, { snapshot })
    await this.#prepareDailySessionContinuingHints(next_attempt)

    const callOpts = this.#poolTimeoutsFor(next_attempt.jev_downgrade_pool_id || next_attempt.origin_pool_id, opts)
    let res
    try {
      res = await this.#client.switchLease({ release_lease_id, failure, next_attempt }, callOpts)
    } catch (err) {
      this.#rethrowGated(err, next_attempt)
    }
    this.invalidateLiveSnapshot()
    this.#trackDailySessionLease(res, next_attempt)
    this.#trackLeaseExitId(res)
    return { ...this.#annotateSessionMove(res, next_attempt), _request: next_attempt }
  }

  switchLease(params = {}, opts = {}) {
    return this.switchNode(params, opts)
  }

  async commitLease(leaseId, opts = {}) {
    const id = typeof leaseId === 'string' ? leaseId.trim() : String(leaseId?.lease_id || '').trim()
    if (!id) return { ok: true, committed: false, already_committed: false, lease_found: false }
    this.invalidateLiveSnapshot()
    const entry = this.#dailySessionLeases.get(id) || null
    if (entry) {
      this.#dailySessionLeases.delete(id)
    }
    const commitRes = await this.#client.commit(id, opts)
    if (entry && !resolveRustDataplaneOwnedPlatforms().anthropic) {
      const dailyGate = this.#resolveDailySessionGate()
      if (dailyGate) {
        const now = Date.now()
        try {
          if (typeof dailyGate.commitReservationAsync === 'function') {
            await dailyGate.commitReservationAsync(id, {
              vm: entry.vm,
              sessionId: entry.sessionId,
              now,
            })
          } else {
            dailyGate.commitReservation(id, {
              vm: entry.vm,
              sessionId: entry.sessionId,
              now,
            })
          }
          this.#pushDailySessionsUsedTelemetry(entry.vm, entry.nodeKey, now)
        } catch {}
      }
    }
    return commitRes
  }

  async releaseLease(leaseIdOrPayload, outcomeOrPayload = {}, maybeOpts = {}) {
    let raw
    let opts = maybeOpts || {}
    if (typeof leaseIdOrPayload === 'string') {
      const id = leaseIdOrPayload.trim()
      if (!id) return { ok: true, released: false }
      if (typeof outcomeOrPayload === 'string') {
        raw = { lease_id: id, outcome: outcomeOrPayload }
      } else {
        raw = { lease_id: id, ...(outcomeOrPayload || {}) }
      }
    } else {
      raw = { ...(leaseIdOrPayload || {}) }
      opts = outcomeOrPayload || {}
      if (!raw.lease_id) return { ok: true, released: false }
    }
    const rawOutcome = String(raw.outcome || 'ok')
      .trim()
      .toLowerCase()
    const outcome = rawOutcome === 'error' || rawOutcome === 'aborted' || rawOutcome === 'timeout' ? rawOutcome : 'ok'
    const httpStatus = raw.http_status ?? raw.httpStatus
    const parsedStatus =
      httpStatus != null && Number.isFinite(Number(httpStatus))
        ? Math.max(0, Math.round(Number(httpStatus)))
        : undefined
    const rawErrorClass = raw.error_class ?? raw.errorClass ?? undefined
    let errorClass
    if (rawErrorClass != null && String(rawErrorClass).trim() !== '') {
      errorClass = normalizeSchedulerErrorClass(rawErrorClass, {
        status: parsedStatus || 0,
        errorCode: raw.error_code || raw.errorCode,
        reason: raw.reason,
        scope: raw.scope,
        upstreamType: raw.upstream_type || raw.upstreamType,
        isTimeout: outcome === 'timeout' || Boolean(raw.is_timeout || raw.isTimeout),
        isTransport: Boolean(raw.is_transport || raw.isTransport),
      })
    } else if (outcome === 'error' || outcome === 'timeout') {
      if (parsedStatus || raw.error_code || raw.errorCode || raw.reason || outcome === 'timeout') {
        errorClass = classifyErrorClass({
          status: parsedStatus || 0,
          errorCode: raw.error_code || raw.errorCode,
          reason: raw.reason,
          scope: raw.scope,
          upstreamType: raw.upstream_type || raw.upstreamType,
          isTimeout: outcome === 'timeout' || Boolean(raw.is_timeout || raw.isTimeout),
          isTransport: Boolean(raw.is_transport || raw.isTransport),
        })
      }
    }
    const retryAfter = raw.retry_after_sec ?? raw.retryAfterSec
    const ttftMs = raw.ttft_ms ?? raw.ttftMs
    const tokensUsed = raw.tokens_used ?? raw.tokensUsed
    const leaseIdToRelease = String(raw.lease_id).trim()
    this.#clearDailySessionLease(leaseIdToRelease)
    const rawCooldownScope = raw.cooldown_scope ?? raw.cooldownScope
    const cooldownScope =
      typeof rawCooldownScope === 'string' && rawCooldownScope.trim() ? rawCooldownScope.trim() : null
    const trackedExitId = this.#takeLeaseExitId(leaseIdToRelease)
    const rawExitId = raw.exit_id ?? raw.exitId ?? (outcome === 'error' || outcome === 'timeout' ? trackedExitId : null)
    const exitId = typeof rawExitId === 'string' && rawExitId.trim() ? rawExitId.trim() : null
    const payload = {
      lease_id: leaseIdToRelease,
      outcome,
      ...(parsedStatus != null ? { http_status: parsedStatus } : {}),
      ...(errorClass ? { error_class: errorClass } : {}),
      ...(raw.error_signature != null ? { error_signature: String(raw.error_signature) } : {}),
      ...(raw.error_message != null ? { error_message: String(raw.error_message) } : {}),
      ...(retryAfter != null && Number.isFinite(Number(retryAfter))
        ? { retry_after_sec: Math.max(0, Math.round(Number(retryAfter))) }
        : {}),
      ...(cooldownScope ? { cooldown_scope: cooldownScope } : {}),
      ...(exitId ? { exit_id: exitId } : {}),
      ...(ttftMs != null && Number.isFinite(Number(ttftMs))
        ? { ttft_ms: Math.max(0, Math.round(Number(ttftMs))) }
        : {}),
      ...(tokensUsed != null && Number.isFinite(Number(tokensUsed))
        ? { tokens_used: Math.max(0, Math.round(Number(tokensUsed))) }
        : {}),
      ...(raw.quota_headers || raw.quotaHeaders ? { quota_headers: raw.quota_headers || raw.quotaHeaders } : {}),
    }
    this.invalidateLiveSnapshot()
    return this.#client.release(payload, opts)
  }

  async explainDispatch(params = {}, opts = {}) {
    const snapOrPromise = this.#getOrWarmSnapshotForRequest(params)
    const snapshot = snapOrPromise && typeof snapOrPromise.then === 'function' ? await snapOrPromise : snapOrPromise
    const req = this.#buildAcquireRequest(params, { snapshot })
    await this.#prepareDailySessionContinuingHints(req)
    let res
    try {
      res = await this.#client.explain(req, opts)
    } catch (err) {
      this.#rethrowGated(err, req)
    }
    if (res && res.ok === false && res.error_code === 'pool_exhausted') {
      if (fableRequiresMaxFromExhausted(res.explain, req[JS_GATE])) {
        return { ...res, error_code: 'fable_requires_max' }
      }
      if (quotaGuardTooLargeFromExhausted(res.explain, req[JS_GATE])) {
        return { ...res, error_code: 'quota_guard_request_too_large' }
      }
      if (geminiQuotaExhaustedFromExplain(res.explain, req)) {
        return { ...res, error_code: 'gemini_quota_exhausted' }
      }
      const dailyStatuses = this.#dailySessionBlockedStatusesFromExplain(res.explain, req)
      if (dailyStatuses.length) {
        const dailyErr = this.#isDailySessionUnavailableOnly(dailyStatuses)
          ? this.#dailySessionUnavailableError(dailyStatuses, res.explain ?? null)
          : this.#dailySessionLimitError(dailyStatuses, res.explain ?? null)
        return {
          ...res,
          error_code: dailyErr.code,
          retry_after_sec: dailyErr.retryAfterSec,
          message: dailyErr.message,
        }
      }
    }
    return res
  }

  explain(params = {}, opts = {}) {
    return this.explainDispatch(params, opts)
  }

  async refreshActiveNodePenaltiesAsync(nowMs = Date.now(), { forceRefresh = false } = {}) {
    this.#activePenaltiesObserved = true
    const db = this.#resolveDb()
    const pgPool = this.#resolvePgPool(db)
    if (!pgPool || typeof pgPool.query !== 'function') return null
    const now = Number.isFinite(Number(nowMs)) ? Number(nowMs) : Date.now()
    const ttlMs = this.#auxCacheTtlMs > 0 ? this.#auxCacheTtlMs : 2_000
    if (!forceRefresh && this.#activePenaltiesCache && now - this.#activePenaltiesCache.loadedAt < ttlMs) {
      return this.#activePenaltiesCache.rows
    }
    if (this.#activePenaltiesInflight) return this.#activePenaltiesInflight
    let promise
    promise = (async () => {
      try {
        const res = await pgPool.query(
          `SELECT node_type, node_id, model_scope, reason, cooldown_until_ms, ladder_step, updated_at
           FROM scheduler_node_penalties
           WHERE cooldown_until_ms > $1`,
          [now],
        )
        const rows = Array.isArray(res?.rows) ? res.rows : []
        this.#activePenaltiesCache = { rows, loadedAt: Date.now() }
        return rows
      } catch (err) {
        this.#onError?.(err, { phase: 'active_node_penalties_pg' })
        return this.#activePenaltiesCache?.rows || []
      } finally {
        if (this.#activePenaltiesInflight === promise) this.#activePenaltiesInflight = null
      }
    })()
    this.#activePenaltiesInflight = promise
    return promise
  }

  /**
   * Active node-level cooldowns (`node_cooldown`) of VM slots (`claude_vm` and `codex_vm`),
   * keyed by vm id.
   *
   * Rust owns the cooldown and persists it to `scheduler_node_penalties`; the panel
   * reads that table instead of asking the daemon, so a slot the scheduler excludes
   * stops showing as available. In PostgreSQL mode this serves from a short-TTL L1
   * cache refreshed asynchronously via `pgPool` (zero main-thread `Atomics.wait`).
   * Model-scoped and permanent penalties are skipped. Read-only.
   */
  activeNodePenalties(nowMs = Date.now(), { nodeTypes = ['claude_vm', 'codex_vm', 'gemini_env'] } = {}) {
    const out = new Map()
    const allowed = new Set(
      Array.isArray(nodeTypes) && nodeTypes.length ? nodeTypes : ['claude_vm', 'codex_vm', 'gemini_env'],
    )
    const collectRows = (rows) => {
      for (const row of rows || []) {
        if (!allowed.has(row.node_type) || (row.model_scope || '*') !== '*') continue
        const until = Number(row.cooldown_until_ms) || 0
        if (until <= nowMs || until >= PERMANENT_PENALTY_THRESHOLD_MS) continue
        const id = String(row.node_id)
        if (out.get(id)?.until >= until) continue
        out.set(id, {
          until,
          reason: row.reason || 'cooldown',
          ladder_step: Number(row.ladder_step) || 0,
          node_type: row.node_type,
        })
      }
    }
    const overlayLive = () => {
      const live = this.peekLiveSnapshot({ now: nowMs })
      if (!live || !Array.isArray(live.nodes)) return
      for (const n of live.nodes) {
        if (!n || !allowed.has(n.node_type)) continue
        const id = String(n.node_id || '').trim()
        if (!id || n.permanent_unschedulable) continue
        const until = Number(n.node_cooldown_until_ms) || 0
        if (until <= nowMs) {
          out.delete(id)
          continue
        }
        if (until >= PERMANENT_PENALTY_THRESHOLD_MS) continue
        if (out.get(id)?.until >= until) continue
        out.set(id, {
          until,
          reason: n.node_cooldown_reason || 'cooldown',
          ladder_step: Number(n.consecutive_failures) || 0,
          node_type: n.node_type,
        })
      }
    }
    const db = this.#resolveDb()
    const pgPool = this.#resolvePgPool(db)
    if (pgPool && typeof pgPool.query === 'function') {
      this.#activePenaltiesObserved = true
      const ttlMs = this.#auxCacheTtlMs > 0 ? this.#auxCacheTtlMs : 2_000
      const cache = this.#activePenaltiesCache
      if (cache) collectRows(cache.rows)
      if (!cache || Date.now() - cache.loadedAt >= ttlMs) {
        void this.refreshActiveNodePenaltiesAsync(nowMs).catch(() => {})
      }
      overlayLive()
      return out
    }
    if (!db) {
      overlayLive()
      return out
    }
    try {
      if (this.#penaltyRepoDb !== db) {
        this.#penaltyRepo = new SchedulerPoolsRepo(db)
        this.#penaltyRepoDb = db
      }
      collectRows(this.#penaltyRepo.listActiveNodePenalties(nowMs))
    } catch (err) {
      this.#onError?.(err, { phase: 'active_node_penalties' })
    }
    overlayLive()
    return out
  }

  credentialHealthModeFor(platformOrNodeType) {
    const policy = normalizeCredentialHealthPolicy(this.#getRoutingConfig() || {})
    const key = String(platformOrNodeType || '')
      .trim()
      .toLowerCase()
    if (key === 'claude' || key === 'anthropic' || key === 'claude_vm') return policy.claude
    if (key === 'codex' || key === 'openai' || key === 'codex_vm') return policy.codex
    if (key === 'gemini' || key === 'google' || key === 'gemini_env') return policy.gemini
    return 'off'
  }

  async observeCredentialHealth(payload = {}, opts = {}) {
    const nodeKey = String(payload.node_key || '').trim()
    const hint = payload.platform || (nodeKey.includes(':') ? nodeKey.split(':', 1)[0] : '')
    const mode = this.credentialHealthModeFor(hint)
    if (mode === 'off') {
      return { ok: true, skipped: true, mode: 'off' }
    }
    const body = { ...payload, node_key: nodeKey }
    delete body.platform
    return this.#client.observeHealth(body, opts)
  }

  async notifyCredentialReplaced(nodeKey, opts = {}) {
    const key = String(nodeKey || '').trim()
    const hint = opts.platform || (key.includes(':') ? key.split(':', 1)[0] : '')
    const mode = this.credentialHealthModeFor(hint)
    if (mode === 'off') {
      return { ok: true, skipped: true, mode: 'off' }
    }
    const body = {
      node_key: key,
      ...(opts.channel ? { channel: String(opts.channel) } : {}),
      ...(opts.source ? { source: String(opts.source) } : {}),
      ...(opts.observedAtMs != null ? { observed_at_ms: Number(opts.observedAtMs) } : {}),
    }
    return this.#client.notifyCredentialReplaced(body, opts)
  }

  async getHealthShadowReport(opts = {}) {
    return this.#client.healthShadowReport(opts)
  }

  async resetHealthBreaker(platform, opts = {}) {
    return this.#client.resetHealthBreaker(platform, opts)
  }

  async unrestNode(nodeKey, opts = {}) {
    const key = String(nodeKey || '').trim()
    const modelScope = opts.modelScope ?? opts.model_scope ?? null
    const permanentOnly = Boolean(opts.permanentOnly ?? opts.permanent_only)
    const clearBan = Boolean(opts.clearBan ?? opts.clear_ban)
    const credentialReplaced = Boolean(opts.credentialReplaced ?? opts.credential_replaced)
    const payload = modelScope ? { node_key: key, model_scope: String(modelScope) } : { node_key: key }
    if (permanentOnly) payload.permanent_only = true
    if (clearBan) payload.clear_ban = true
    if (credentialReplaced) payload.credential_replaced = true
    const rustRes = await this.#client.unrestNode(payload, opts)
    this.invalidateLiveSnapshot()
    this.#activePenaltiesCache = null
    let dbCleared = 0
    if (opts.clearDbPenalties !== false && !this.isStandby && !rustOwnsSchedulerState()) {
      const parsed = parseNodeKey(key)
      const db = this.#resolveDb()
      const pgPool = this.#resolvePgPool(db)
      if (parsed && pgPool && typeof pgPool.query === 'function') {
        try {
          const res = permanentOnly
            ? await pgPool.query(
                'DELETE FROM scheduler_node_penalties WHERE node_type = $1 AND node_id = $2 AND cooldown_until_ms >= $3',
                [parsed.node_type, parsed.node_id, PERMANENT_PENALTY_THRESHOLD_MS],
              )
            : modelScope
              ? await pgPool.query(
                  'DELETE FROM scheduler_node_penalties WHERE node_type = $1 AND node_id = $2 AND model_scope = $3',
                  [parsed.node_type, parsed.node_id, String(modelScope)],
                )
              : await pgPool.query('DELETE FROM scheduler_node_penalties WHERE node_type = $1 AND node_id = $2', [
                  parsed.node_type,
                  parsed.node_id,
                ])
          dbCleared = Number(res?.rowCount) || 0
          this.#activePenaltiesCache = null
          void this.refreshActiveNodePenaltiesAsync(Date.now(), { forceRefresh: true }).catch(() => {})
        } catch (err) {
          this.#onError?.(err, { phase: 'unrest_db_clear', nodeKey: key })
        }
      } else if (parsed && db) {
        try {
          const repo = new SchedulerPoolsRepo(db)
          if (permanentOnly) {
            const info = db
              .prepare(
                'DELETE FROM scheduler_node_penalties WHERE node_type = ? AND node_id = ? AND cooldown_until_ms >= ?',
              )
              .run(parsed.node_type, parsed.node_id, PERMANENT_PENALTY_THRESHOLD_MS)
            dbCleared = Number(info.changes) || 0
          } else if (modelScope) {
            if (
              repo.deleteNodePenalty({
                node_type: parsed.node_type,
                node_id: parsed.node_id,
                model_scope: String(modelScope),
              })
            ) {
              dbCleared += 1
            }
          } else {
            const info = db
              .prepare('DELETE FROM scheduler_node_penalties WHERE node_type = ? AND node_id = ?')
              .run(parsed.node_type, parsed.node_id)
            dbCleared = Number(info.changes) || 0
          }
        } catch (err) {
          this.#onError?.(err, { phase: 'unrest_db_clear', nodeKey: key })
        }
      }
    }
    return {
      ...rustRes,
      unrested: Boolean(rustRes?.ok),
      db_cleared: dbCleared,
    }
  }

  async querySticky(filter = {}, opts = {}) {
    const query = {}
    if (filter.pool_id) query.pool_id = String(filter.pool_id)
    if (filter.scope_kind) query.scope_kind = String(filter.scope_kind)
    if (filter.model_family) query.model_family = String(filter.model_family)
    if (filter.machine_id) query.machine_id = String(filter.machine_id)
    if (filter.session_id) query.session_id = String(filter.session_id)
    if (filter.node_key) query.node_key = String(filter.node_key)
    if (filter.limit != null) query.limit = Number(filter.limit)
    const res = await this.#client.querySticky(query, opts)
    let bindings = Array.isArray(res?.bindings) ? res.bindings : []
    if (filter.identity_id) {
      const want = String(filter.identity_id)
      bindings = bindings.filter((b) => String(b.identity_id || '') === want)
    }
    return { ok: true, bindings, total: bindings.length }
  }

  hasLiveStickyForNode(nodeKey, now = Date.now()) {
    const want = String(nodeKey || '').trim()
    if (!want) return false
    for (const [k, b] of this.#liveStickyBindings.entries()) {
      const expiresAt = Number(b?.expires_at_ms || 0)
      if (expiresAt <= now) {
        this.#liveStickyBindings.delete(k)
        continue
      }
      const key = b.node_key || formatNodeKey(b.node_type, b.node_id)
      if (key === want) return true
    }
    return false
  }

  async stickyStats({ includeSessions = false, routingConfig = null, limit = 1000 } = {}) {
    const now = Date.now()
    const queryLimit = includeSessions ? Number(limit) || 1000 : Math.max(Number(limit) || 1000, 10_000)
    let bindings
    try {
      const res = await this.querySticky({ limit: queryLimit })
      bindings = Array.isArray(res?.bindings) ? res.bindings : []
      if (bindings.length < queryLimit) {
        this.#liveStickyBindings.clear()
        for (const b of bindings) {
          if (Number(b?.expires_at_ms || 0) > now) {
            this.#liveStickyBindings.set(this.#stickyMapKey(b), {
              ...b,
              node_key: b.node_key || formatNodeKey(b.node_type, b.node_id),
            })
          }
        }
      }
    } catch {
      bindings = [...this.#liveStickyBindings.values()]
    }
    const sessions = {}
    let activeSessions = 0
    let activeMachines = 0
    let totalHits = 0
    for (const b of bindings) {
      if (Number(b?.expires_at_ms || 0) <= now) continue
      totalHits += Number(b.hits) || 0
      if (b.scope_kind === 'machine') {
        activeMachines += 1
        continue
      }
      if (b.scope_kind === 'session') {
        activeSessions += 1
        if (includeSessions) {
          const key = `${b.model_family || 'default'}:${b.identity_id}`
          sessions[key] = {
            vm_id: b.node_id,
            node_key: b.node_key || formatNodeKey(b.node_type, b.node_id),
            pool_id: b.pool_id,
            model_family: b.model_family,
            bound_at: b.bound_at_ms,
            last_seen: b.last_seen_ms,
            expires_at: b.expires_at_ms,
            hits: b.hits,
            generation: b.generation,
            stood_in: Boolean(b.stood_in),
          }
        }
      }
    }
    return {
      enabled: routingConfig?.sticky?.enabled !== false,
      mode: routingConfig?.sticky?.mode || 'conversation',
      source: 'rust_scheduler',
      active_sessions: activeSessions,
      active_machines: activeMachines,
      total_hits: totalHits,
      sessions,
    }
  }

  async deleteSticky(filter = {}, opts = {}) {
    const recordReset = opts.recordReset !== false && filter?.record_reset !== false && filter?.recordReset !== false
    const clearReplay = opts.clearReplay !== false
    const rustFilter = { record_reset: recordReset }
    if (filter.pool_id) rustFilter.pool_id = String(filter.pool_id)
    if (filter.scope_kind) rustFilter.scope_kind = String(filter.scope_kind)
    if (filter.model_family) rustFilter.model_family = String(filter.model_family)
    if (filter.machine_id) rustFilter.machine_id = String(filter.machine_id)
    if (filter.session_id) rustFilter.session_id = String(filter.session_id)
    const nodeKey =
      filter.node_key || (filter.node_type && filter.node_id ? formatNodeKey(filter.node_type, filter.node_id) : null)
    if (nodeKey) rustFilter.node_key = String(nodeKey)

    let rustDeleted = 0
    const resetWatermarks = []
    if (filter.identity_id && !filter.scope_kind) {
      const id = String(filter.identity_id)
      const r1 = await this.#client.deleteSticky({ ...rustFilter, scope_kind: 'machine', machine_id: id }, opts)
      const r2 = await this.#client.deleteSticky({ ...rustFilter, scope_kind: 'session', session_id: id }, opts)
      rustDeleted = (Number(r1?.deleted) || 0) + (Number(r2?.deleted) || 0)
      if (Array.isArray(r1?.reset_watermarks)) resetWatermarks.push(...r1.reset_watermarks)
      if (Array.isArray(r2?.reset_watermarks)) resetWatermarks.push(...r2.reset_watermarks)
    } else {
      if (filter.identity_id) {
        if (filter.scope_kind === 'machine') rustFilter.machine_id = String(filter.identity_id)
        else if (filter.scope_kind === 'session') rustFilter.session_id = String(filter.identity_id)
      }
      const rustRes = await this.#client.deleteSticky(rustFilter, opts)
      rustDeleted = Number(rustRes?.deleted) || 0
      if (Array.isArray(rustRes?.reset_watermarks)) resetWatermarks.push(...rustRes.reset_watermarks)
    }
    this.invalidateLiveSnapshot()

    let dbDeleted = 0
    if (opts.clearDb !== false && !this.isStandby && !rustOwnsSchedulerState()) {
      const db = this.#resolveDb()
      const pgPool = this.#resolvePgPool(db)
      const parsedNode = nodeKey ? parseNodeKey(nodeKey) : null
      const deleteParams = {
        pool_id: filter.pool_id || null,
        scope_kind: filter.scope_kind || null,
        model_family: filter.model_family || null,
        identity_id: filter.identity_id || null,
        machine_id: filter.machine_id || null,
        session_id: filter.session_id || null,
        node_type: filter.node_type || parsedNode?.node_type || null,
        node_id: filter.node_id || parsedNode?.node_id || null,
        allowAll: Boolean(filter.allowAll || filter.all),
      }
      if (pgPool && typeof pgPool.query === 'function') {
        try {
          dbDeleted = await deleteStickyBindingsPgAsync(pgPool, deleteParams)
          if (recordReset && resetWatermarks.length) {
            await saveResetWatermarksPgAsync(pgPool, resetWatermarks)
          }
        } catch (err) {
          this.#onError?.(err, { phase: 'delete_sticky_db' })
        }
      } else if (db) {
        try {
          const repo = new SchedulerPoolsRepo(db)
          dbDeleted = repo.deleteStickyBindings(deleteParams)
          if (recordReset && resetWatermarks.length) {
            saveResetWatermarksSqlite(db, resetWatermarks)
          }
        } catch (err) {
          this.#onError?.(err, { phase: 'delete_sticky_db' })
        }
      }
    }

    const removedSessionIds = this.#pruneStickyCache(filter)
    const deleted = Math.max(rustDeleted, dbDeleted)

    if (
      clearReplay &&
      this.#stickyCleanupHooks.size > 0 &&
      (deleted > 0 || filter.session_id || filter.allowAll || filter.all)
    ) {
      for (const hook of this.#stickyCleanupHooks) {
        try {
          hook({ filter, nodeKey, deleted, rustDeleted, dbDeleted, sessionIds: removedSessionIds, recordReset })
        } catch {}
      }
    }

    if (opts.resetSlotKernel && typeof this.#resetSlotKernel === 'function') {
      try {
        await this.#resetSlotKernel({ filter, nodeKey, deleted, sessionIds: removedSessionIds, recordReset })
      } catch (err) {
        this.#onError?.(err, { phase: 'delete_sticky_slot_reset' })
      }
    }

    return {
      ok: true,
      deleted,
      rust_deleted: rustDeleted,
      db_deleted: dbDeleted,
    }
  }

  subscribeEvents(opts = {}) {
    return this.#client.subscribeEvents(opts)
  }
}

export function createSchedulerRuntime(options = {}) {
  return new SchedulerRuntime(options)
}
