/**
 * Unified Multi-Tier Cache Runtime for vm2api.
 *
 * Exposes singleton accessors for L1+Redis cache client, ApiKeyCache,
 * BillingCache, ConcurrencyCache, SchedulerCache, DashboardCache, EntityCache,
 * and LiveLogCache, plus table-level mutation invalidation routing that works
 * consistently across both PostgreSQL (`PgSyncDb` hook) and SQLite (explicit
 * `notifyDbTablesMutated()` entry).
 */
import fs from 'node:fs'
import http from 'node:http'
import { isSameRedisConfig, resolveCacheConfig, resolveRedisConfig, resolveRedisStateConfig } from '../db/pg/config.mjs'
import { ALL_CACHE_PREFIXES, MultiTierCacheClient, createSnapshotCache } from './cache-client.mjs'
import { ApiKeyCache } from './api-key-cache.mjs'
import { BillingCache } from './billing-cache.mjs'
import { ConcurrencyCache } from './concurrency-cache.mjs'
import { SchedulerCache } from './scheduler-cache.mjs'
import { DashboardCache } from './dashboard-cache.mjs'
import { EntityCache } from './entity-cache.mjs'
import { LiveLogCache } from './live-log-cache.mjs'

export { ALL_CACHE_PREFIXES }

let cachedGatewayToken = null
let cachedGatewayTokenFile = null

function resolveGatewaySchedulerToken() {
  const inline = String(process.env.KIN_SCHEDULER_TOKEN || '').trim()
  if (inline) return inline
  const tokenFile = String(process.env.KIN_SCHEDULER_TOKEN_FILE || '').trim()
  if (!tokenFile) return ''
  if (cachedGatewayToken && cachedGatewayTokenFile === tokenFile) return cachedGatewayToken
  try {
    const raw = fs.readFileSync(tokenFile, 'utf8').trim()
    cachedGatewayToken = raw
    cachedGatewayTokenFile = tokenFile
    return raw
  } catch {
    return ''
  }
}

/**
 * Fire-and-forget bridge for SQLite (no-Redis) embedded gateway mode:
 * pushes local cache prefix invalidations to Rust `kin-gateway`'s in-process
 * `POST /internal/v1/cache/invalidate` on `KIN_SCHEDULER_SOCK`.
 */
export function notifyRustGatewayCacheInvalidate(prefixes, reason = 'node_cache_invalidate') {
  if (process.env.KIN_GATEWAY_EMBEDDED !== '1') return false
  const socketPath = String(process.env.KIN_SCHEDULER_SOCK || '').trim()
  if (!socketPath || !Array.isArray(prefixes) || prefixes.length === 0) return false
  const clean = [...new Set(prefixes.map((p) => String(p || '').trim()).filter(Boolean))]
  if (!clean.length) return false
  const body = Buffer.from(JSON.stringify({ prefixes: clean, reason: reason || undefined }), 'utf8')
  const headers = {
    'content-type': 'application/json',
    'content-length': String(body.byteLength),
  }
  const token = resolveGatewaySchedulerToken()
  if (token) headers['x-kin-internal-token'] = token
  try {
    const req = http.request(
      {
        socketPath,
        path: '/internal/v1/cache/invalidate',
        method: 'POST',
        headers,
        timeout: 1_000,
      },
      (res) => {
        res.resume()
      },
    )
    req.on('error', () => {})
    req.on('timeout', () => {
      try {
        req.destroy()
      } catch {}
    })
    req.end(body)
    return true
  } catch {
    return false
  }
}

/**
 * Embedded gateway parity bridge for `backupService.isRestoring` (`src/server.mjs:2669`):
 * syncs restore-in-progress state to Rust `kin-gateway` via `KIN_SCHEDULER_SOCK`
 * `POST /internal/v1/gateway/restoring` so Rust enforces 429 `restore_in_progress`.
 */
export function notifyRustGatewayRestoring(restoring) {
  if (process.env.KIN_GATEWAY_EMBEDDED !== '1') return Promise.resolve(false)
  const socketPath = String(process.env.KIN_SCHEDULER_SOCK || '').trim()
  if (!socketPath) return Promise.resolve(false)
  const body = Buffer.from(JSON.stringify({ restoring: Boolean(restoring) }), 'utf8')
  const headers = {
    'content-type': 'application/json',
    'content-length': String(body.byteLength),
  }
  const token = resolveGatewaySchedulerToken()
  if (token) headers['x-kin-internal-token'] = token
  return new Promise((resolve) => {
    let settled = false
    const finish = (ok) => {
      if (settled) return
      settled = true
      resolve(ok)
    }
    try {
      const req = http.request(
        {
          socketPath,
          path: '/internal/v1/gateway/restoring',
          method: 'POST',
          headers,
          timeout: 500,
        },
        (res) => {
          res.resume()
          finish(res.statusCode >= 200 && res.statusCode < 300)
        },
      )
      req.on('error', () => finish(false))
      req.on('timeout', () => {
        try {
          req.destroy()
        } catch {}
        finish(false)
      })
      req.end(body)
    } catch {
      finish(false)
    }
  })
}

let runtime = null
const localCacheClearers = new Set()

/**
 * Register a process-local snapshot clearer (e.g. RefusalGuardsRepo) to run
 * whenever `invalidateAllCaches()` executes locally or via cluster broadcast.
 */
export function registerLocalCacheClearer(fn) {
  if (typeof fn !== 'function') return () => {}
  localCacheClearers.add(fn)
  return () => localCacheClearers.delete(fn)
}

function runLocalCacheClearers(ctx) {
  for (const clearer of localCacheClearers) {
    try {
      clearer(ctx)
    } catch {}
  }
}

function createRuntime({ redisConfig, redisStateConfig, cacheConfig, pgPool = null } = {}) {
  const cfg = cacheConfig || resolveCacheConfig()
  const rCfg = redisConfig !== undefined ? redisConfig : resolveRedisConfig()
  const rsCfg = redisStateConfig !== undefined ? redisStateConfig : resolveRedisStateConfig()
  const hasSeparateState = Boolean(rsCfg) && !isSameRedisConfig(rCfg, rsCfg)
  const client = new MultiTierCacheClient({ redisConfig: rCfg, cacheConfig: cfg })
  const stateClient = hasSeparateState
    ? new MultiTierCacheClient({ redisConfig: rsCfg, cacheConfig: cfg, enablePubSub: false })
    : client
  if (hasSeparateState) {
    client.setLockClient(stateClient)
  }
  const apiKeys = new ApiKeyCache(client, {
    ttlMs: cfg.apiKeyTtlMs,
    l1TtlMs: Math.min(cfg.apiKeyTtlMs, 15_000),
    l2TtlMs: Math.max(cfg.apiKeyTtlMs, 300_000),
    pgPool,
  })
  const billing = new BillingCache(client, { stateClient, ttlMs: cfg.billingTtlMs })
  const concurrency = new ConcurrencyCache(stateClient)
  const scheduler = new SchedulerCache(client, { ttlMs: cfg.schedulerTtlMs, pgPool })
  const dashboard = new DashboardCache(client, { stateClient, ttlMs: cfg.dashboardTtlMs })
  const entity = new EntityCache(client)
  const liveLogs = new LiveLogCache(client, { stateClient, listCacheTtlMs: cfg.liveListCacheTtlMs })

  // Keep local domain caches & snapshots coherent when another instance broadcasts invalidation
  client.onInvalidate((payload) => {
    const prefixes = Array.isArray(payload?.prefixes) ? payload.prefixes : []
    const keys = Array.isArray(payload?.keys) ? payload.keys : []
    if (process.env.KIN_GATEWAY_EMBEDDED === '1' && !client.hasRedis && (prefixes.length || keys.length)) {
      const derived = [...prefixes]
      for (const k of keys) {
        const idx = String(k || '').indexOf(':')
        if (idx > 0) derived.push(String(k).slice(0, idx + 1))
      }
      if (derived.length) {
        notifyRustGatewayCacheInvalidate(derived, 'node_local_invalidate')
      }
    }
    if (!prefixes.length) return
    if (prefixes.some((p) => p.startsWith('sched:'))) {
      scheduler.revision += 1
      scheduler.snapshots.clear()
    }
    if (prefixes.some((p) => p === 'dash:' || 'dash:'.startsWith(p))) {
      dashboard.snapshotCache.clear()
    } else {
      for (const p of prefixes) {
        if (p.startsWith('dash:') && p.length > 5) {
          dashboard.snapshotCache.invalidatePrefix(p.slice(5))
        }
      }
    }
    if (prefixes.some((p) => p === 'live:' || 'live:'.startsWith(p))) {
      liveLogs.clearLocal()
    }
    if (prefixes.some((p) => p === 'risk:' || 'risk:'.startsWith(p))) {
      runLocalCacheClearers({ db: null, prefixes, reason: 'invalidate' })
    }
  })

  function onDbTablesMutated(tables, { skipDashboard = false } = {}) {
    const list = Array.isArray(tables) ? tables : tables ? [tables] : []
    if (!list.length) return
    const set = new Set(list.filter(Boolean).map((t) => String(t).toLowerCase()))
    if (!set.size) return

    const panelNamespaces = new Set()

    // Structural api_keys mutations invalidate auth + billing + display names + panel.
    // Routine per-request usage increments emit `api_keys:usage` and deliberately skip
    // cluster-wide `apiKeys.invalidateAll()` L1 eviction storms.
    if (set.has('api_keys')) {
      apiKeys.invalidateAll().catch(() => {})
      billing.invalidateAll().catch(() => {})
      entity.invalidateNames('api_keys').catch(() => {})
      panelNamespaces.add('panel')
      panelNamespaces.add('filter-options')
    } else if (set.has('api_key_pool_bindings')) {
      apiKeys.invalidateAll().catch(() => {})
    }

    // key-scope also caches account pools here (`vmpool:<id>`), so a disabled pool or a changed membership must drop
    // pool access too; VmPoolsRepo writes outside the panel (removeVm on slot delete, pruneUnknown) otherwise left the
    // old members cached until the TTL ran out.
    if (
      set.has('api_key_pool_bindings') ||
      set.has('scheduler_pools') ||
      set.has('scheduler_pool_members') ||
      set.has('vm_pools') ||
      set.has('vm_pool_members')
    ) {
      entity.invalidatePoolAccess().catch(() => {})
      panelNamespaces.add('panel')
    }

    if (set.has('users')) {
      billing.invalidateAll().catch(() => {})
      entity.invalidateUsers().catch(() => {})
      entity.invalidateNames('users').catch(() => {})
      panelNamespaces.add('panel')
      panelNamespaces.add('filter-options')
    } else if (set.has('redeem_codes')) {
      billing.invalidateAll().catch(() => {})
    }

    if (set.has('groups') || set.has('account_groups')) {
      entity.invalidateGroups().catch(() => {})
      panelNamespaces.add('panel')
      panelNamespaces.add('filter-options')
    }

    if (set.has('settings')) {
      entity.invalidateSettings().catch(() => {})
      panelNamespaces.add('panel')
    }

    if (set.has('vms') || set.has('vm_pools') || set.has('vm_pool_members')) {
      entity.invalidateVmOwners().catch(() => {})
      entity.invalidateNames('vms').catch(() => {})
      panelNamespaces.add('panel')
      panelNamespaces.add('filter-options')
    } else if (set.has('gemini_environment_owners')) {
      entity.invalidateVmOwners().catch(() => {})
      panelNamespaces.add('panel')
      panelNamespaces.add('filter-options')
    }

    if (set.has('proxies')) {
      panelNamespaces.add('panel')
    }

    if (set.has('accounts')) {
      entity.invalidateNames('accounts').catch(() => {})
      panelNamespaces.add('panel')
      panelNamespaces.add('filter-options')
    }

    if (set.has('slot_identities')) {
      entity.invalidateNames('vms').catch(() => {})
      panelNamespaces.add('panel')
      panelNamespaces.add('filter-options')
    }

    if (set.has('credential_lifecycles')) {
      panelNamespaces.add('panel')
    }

    // Structural ban/guard mutations invalidate their exact risk cache prefixes.
    // Routine hit_count / last_seen_at increments emit `<table>:hit` and deliberately
    // skip cluster-wide `risk:bans:*` / `risk:guards:*` L1+L2 eviction storms.
    if (set.has('refusal_session_blocks')) {
      runLocalCacheClearers({ db: null, prefixes: ['risk:bans:session:'], reason: 'table_mutated' })
      client.invalidate({ prefixes: ['risk:bans:session:'] }).catch(() => {})
    }
    if (set.has('refusal_device_blocks') || set.has('risk_device_aliases')) {
      runLocalCacheClearers({ db: null, prefixes: ['risk:bans:device:'], reason: 'table_mutated' })
      client.invalidate({ prefixes: ['risk:bans:device:'] }).catch(() => {})
    }
    if (set.has('refusal_guards')) {
      client.invalidate({ prefixes: ['risk:guards:'] }).catch(() => {})
    }

    if (
      set.has('accounts') ||
      set.has('account_runtime') ||
      set.has('codex_slot_runtime') ||
      set.has('account_groups') ||
      set.has('groups') ||
      set.has('vms') ||
      set.has('gemini_environment_owners') ||
      set.has('vm_pools') ||
      set.has('vm_pool_members') ||
      set.has('scheduler_pools') ||
      set.has('scheduler_pool_members') ||
      set.has('api_key_pool_bindings') ||
      set.has('proxies')
    ) {
      scheduler.bumpRevision({ eventType: `tables:${[...set].join(',')}` })
    }

    if (!skipDashboard) {
      if (
        set.has('usage_dashboard_hourly') ||
        set.has('usage_dashboard_daily') ||
        set.has('account_lifetime_usage_archive')
      ) {
        dashboard.invalidateAll().catch(() => {})
      } else if (panelNamespaces.size > 0) {
        dashboard.invalidateNamespaces([...panelNamespaces]).catch(() => {})
      }
    }
  }

  async function invalidateAllCaches({ db = null, broadcast = true } = {}) {
    dashboard.snapshotCache.clear()
    liveLogs.clearLocal()
    scheduler.revision += 1
    scheduler.snapshots.clear()
    apiKeys.negCache?.clear?.()
    if (apiKeys._inflight) {
      for (const inf of apiKeys._inflight.values()) inf.invalidated = true
      apiKeys._inflight.clear()
    }
    runLocalCacheClearers({ db, prefixes: ALL_CACHE_PREFIXES, reason: 'invalidate_all' })
    await client.invalidate({ prefixes: ALL_CACHE_PREFIXES, broadcast })
  }

  return {
    client,
    stateClient,
    apiKeys,
    billing,
    concurrency,
    scheduler,
    dashboard,
    entity,
    liveLogs,
    /** Route DB table mutations to exact cache domain invalidations. */
    onDbTablesMutated,
    /** Explicit invalidation entry (consistent across PostgreSQL and SQLite modes). */
    notifyTablesMutated: onDbTablesMutated,
    /** SSOT full cache invalidation (all prefixes, snapshotCache, liveLogs, and local snapshots). */
    invalidateAllCaches,
    stats() {
      const base = client.stats()
      if (stateClient === client) {
        return { ...base, dual_redis: false }
      }
      return {
        ...base,
        dual_redis: true,
        l2_redis_state: stateClient.stats().l2_redis,
      }
    },
  }
}

export function getCacheRuntime() {
  if (!runtime) {
    runtime = createRuntime()
  }
  return runtime
}

export async function initCacheRuntime({ pgPool = null, redisConfig, redisStateConfig, cacheConfig } = {}) {
  if (runtime) {
    runtime.apiKeys.setPgPool(pgPool)
    runtime.scheduler.setPgPool(pgPool)
    const connects = []
    if (pgPool && !runtime.client.pgPool) {
      connects.push(runtime.client.connect({ pgPool }))
    }
    if (
      runtime.stateClient &&
      runtime.stateClient !== runtime.client &&
      runtime.stateClient.redisConfig &&
      !runtime.stateClient.redis &&
      !runtime.stateClient._closed
    ) {
      connects.push(runtime.stateClient.connect())
    }
    if (connects.length) await Promise.all(connects)
    return runtime
  }
  runtime = createRuntime({ redisConfig, redisStateConfig, cacheConfig, pgPool })
  if (runtime.stateClient !== runtime.client) {
    await Promise.all([runtime.client.connect({ pgPool }), runtime.stateClient.connect()])
  } else {
    await runtime.client.connect({ pgPool })
  }
  return runtime
}

export async function closeCacheRuntime() {
  if (!runtime) return
  const closing = runtime
  runtime = null
  try {
    await closing.liveLogs?.flushPending?.()
  } catch {}
  closing.liveLogs?.clearLocal()
  if (closing.stateClient && closing.stateClient !== closing.client) {
    await Promise.allSettled([closing.client.close(), closing.stateClient.close()])
  } else {
    await closing.client.close()
  }
}

export function snapshotCacheMetrics() {
  if (!runtime) return null
  return runtime.stats()
}

/**
 * Explicit table-mutation cache invalidation entry for callers in SQLite mode
 * (where PgSyncDb's automatic DML hook is absent) or manual PG workflows.
 */
export function notifyDbTablesMutated(tables, opts) {
  if (!runtime) return
  runtime.onDbTablesMutated(tables, opts)
}

/**
 * SSOT full cache invalidation across L1, Redis L2 (via O(1) prefix epochs),
 * dashboard snapshot cache, local live-log maps, and registered in-process snapshots.
 */
export async function invalidateAllCaches(opts = {}) {
  if (!runtime) {
    runLocalCacheClearers({ db: opts?.db ?? null, prefixes: ALL_CACHE_PREFIXES, reason: 'invalidate_all' })
    if (process.env.KIN_GATEWAY_EMBEDDED === '1') {
      notifyRustGatewayCacheInvalidate(ALL_CACHE_PREFIXES, 'invalidate_all')
    }
    return
  }
  await runtime.invalidateAllCaches(opts)
}

export {
  MultiTierCacheClient,
  createSnapshotCache,
  ApiKeyCache,
  BillingCache,
  ConcurrencyCache,
  SchedulerCache,
  DashboardCache,
  EntityCache,
  LiveLogCache,
}
