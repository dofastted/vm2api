/**
 * PostgreSQL 18 and Redis 8 configuration resolver.
 *
 * Pool sizing, retry backoff, and TLS defaults follow the production patterns
 * proven in sub2api (`db_pool.go`, `config.go`). SQLite runtime support was
 * retired in v2.0.0; explicit `sqlite` driver selection fails closed.
 */

const DEFAULT_PG_PORT = 5432
const DEFAULT_REDIS_PORT = 6379
const DEFAULT_MAX_OPEN_CONNS = 25
const EMBEDDED_DEFAULT_MAX_OPEN_CONNS = 8
const MIN_MAX_OPEN_CONNS = 4
const MAX_MAX_OPEN_CONNS = 200
const DEFAULT_IDLE_TIMEOUT_MS = 30_000
const DEFAULT_CONNECT_TIMEOUT_MS = 10_000
const DEFAULT_STATEMENT_TIMEOUT_MS = 60_000
const DEFAULT_IDLE_TX_TIMEOUT_MS = 30_000
const DEFAULT_CACHE_L1_MAX_ITEMS = 8_192
const EMBEDDED_DEFAULT_CACHE_L1_MAX_ITEMS = 1_024

function isGatewayEmbedded(env = process.env) {
  return String(env?.KIN_GATEWAY_EMBEDDED || '').trim() === '1'
}

function parseIntClamped(raw, fallback, min, max) {
  if (raw == null || raw === '') return fallback
  const n = Number.parseInt(String(raw), 10)
  if (!Number.isFinite(n)) return fallback
  return Math.max(min, Math.min(max, n))
}

function parseBool(raw, fallback = false) {
  if (raw == null || raw === '') return fallback
  const v = String(raw).trim().toLowerCase()
  if (['1', 'true', 'yes', 'on'].includes(v)) return true
  if (['0', 'false', 'no', 'off'].includes(v)) return false
  return fallback
}

function resolveSslConfig(sslmode, env = process.env) {
  const mode = String(sslmode || env.DATABASE_SSLMODE || env.PGSSLMODE || 'disable')
    .trim()
    .toLowerCase()
  if (!mode || mode === 'disable' || mode === 'false' || mode === 'off') return false
  if (mode === 'require' || mode === 'prefer' || mode === 'allow' || mode === 'true') {
    return { rejectUnauthorized: false }
  }
  if (mode === 'verify-ca' || mode === 'verify-full') {
    return { rejectUnauthorized: true }
  }
  return false
}

/**
 * Determine active database driver (PostgreSQL 18 only).
 * Rejects explicit `sqlite` / `sqlite3` selection fail-closed with `sqlite_removed`.
 */
export function resolveDbDriver({ driver, env = process.env } = {}) {
  const raw = String(driver || env.VM2API_DB_DRIVER || env.DB_DRIVER || 'postgres')
    .trim()
    .toLowerCase()
  if (raw === 'sqlite' || raw === 'sqlite3') {
    throw Object.assign(
      new Error(
        'SQLite runtime was removed in v2.0.0; migrate to PostgreSQL 18 via `deploy/install.sh upgrade --migrate-pg` or stay pinned on SQLITE_LAST_TAG (`--keep-sqlite`).',
      ),
      { code: 'sqlite_removed' },
    )
  }
  return 'postgres'
}

/**
 * Resolve PostgreSQL connection & pool settings.
 * Returns null if no PG connection details exist and driver is not forced.
 */
export function resolvePgConfig({ connectionString, pgConfig, env = process.env } = {}) {
  const explicitUrl =
    connectionString || pgConfig?.connectionString || env.VM2API_DATABASE_URL || env.DATABASE_URL || ''

  const defaultMaxOpenConns = isGatewayEmbedded(env) ? EMBEDDED_DEFAULT_MAX_OPEN_CONNS : DEFAULT_MAX_OPEN_CONNS
  const totalMax = parseIntClamped(
    pgConfig?.max ?? env.VM2API_DB_MAX_OPEN_CONNS ?? env.DATABASE_MAX_OPEN_CONNS,
    defaultMaxOpenConns,
    MIN_MAX_OPEN_CONNS,
    MAX_MAX_OPEN_CONNS,
  )
  const idleTimeoutMillis = parseIntClamped(
    pgConfig?.idleTimeoutMillis ?? env.VM2API_DB_IDLE_TIMEOUT_MS ?? env.DATABASE_CONN_MAX_IDLE_MS,
    DEFAULT_IDLE_TIMEOUT_MS,
    1_000,
    600_000,
  )
  const connectionTimeoutMillis = parseIntClamped(
    pgConfig?.connectionTimeoutMillis ?? env.VM2API_DB_CONNECT_TIMEOUT_MS,
    DEFAULT_CONNECT_TIMEOUT_MS,
    1_000,
    120_000,
  )
  const statementTimeoutMs = parseIntClamped(
    pgConfig?.statementTimeoutMs ?? env.VM2API_DB_STATEMENT_TIMEOUT_MS,
    DEFAULT_STATEMENT_TIMEOUT_MS,
    0,
    600_000,
  )
  const idleInTransactionSessionTimeoutMs = parseIntClamped(
    pgConfig?.idleInTransactionSessionTimeoutMs ?? env.VM2API_DB_IDLE_TX_TIMEOUT_MS,
    DEFAULT_IDLE_TX_TIMEOUT_MS,
    0,
    600_000,
  )
  const applicationName = String(pgConfig?.application_name || env.VM2API_DB_APP_NAME || 'vm2api').trim()

  // Split pool budget between main async pool and sync-compat worker pool.
  // Sync worker serves at most 1 main port + 4 reader ports, so keep syncPoolMax <= 6
  // and at most ~1/3 of small budgets so the primary async pool always gets the majority.
  const syncPoolMax = Math.min(6, Math.max(2, Math.floor(totalMax / 3)))
  const asyncPoolMax = Math.max(2, totalMax - syncPoolMax)

  if (explicitUrl) {
    let parsedSslmode = null
    try {
      const u = new URL(explicitUrl)
      parsedSslmode = u.searchParams.get('sslmode')
    } catch {}
    return {
      connectionString: explicitUrl,
      ssl: pgConfig?.ssl !== undefined ? pgConfig.ssl : resolveSslConfig(parsedSslmode, env),
      max: totalMax,
      asyncPoolMax,
      syncPoolMax,
      idleTimeoutMillis,
      connectionTimeoutMillis,
      statementTimeoutMs,
      idleInTransactionSessionTimeoutMs,
      application_name: applicationName,
      allowExitOnIdle: true,
    }
  }

  const host = pgConfig?.host || env.VM2API_PG_HOST || env.DATABASE_HOST || env.PGHOST || ''
  if (!host) return null

  const port = parseIntClamped(
    pgConfig?.port ?? env.VM2API_PG_PORT ?? env.DATABASE_PORT ?? env.PGPORT,
    DEFAULT_PG_PORT,
    1,
    65535,
  )
  const user = pgConfig?.user || env.VM2API_PG_USER || env.DATABASE_USER || env.PGUSER || 'vm2api'
  const password = pgConfig?.password ?? env.VM2API_PG_PASSWORD ?? env.DATABASE_PASSWORD ?? env.PGPASSWORD ?? ''
  const database = pgConfig?.database || env.VM2API_PG_DATABASE || env.DATABASE_DBNAME || env.PGDATABASE || 'vm2api'
  const ssl = pgConfig?.ssl !== undefined ? pgConfig.ssl : resolveSslConfig(null, env)

  return {
    host,
    port,
    user,
    password: String(password),
    database,
    ssl,
    max: totalMax,
    asyncPoolMax,
    syncPoolMax,
    idleTimeoutMillis,
    connectionTimeoutMillis,
    statementTimeoutMs,
    idleInTransactionSessionTimeoutMs,
    application_name: applicationName,
    allowExitOnIdle: true,
  }
}

/** Build a libpq/node-pg DSN from a resolved PG config object. */
export function buildPgConnectionString(cfg) {
  if (!cfg) return ''
  if (cfg.connectionString) return cfg.connectionString
  const user = encodeURIComponent(cfg.user || 'vm2api')
  const pass = cfg.password ? `:${encodeURIComponent(cfg.password)}` : ''
  const host = cfg.host || '127.0.0.1'
  const port = cfg.port || DEFAULT_PG_PORT
  const db = encodeURIComponent(cfg.database || 'vm2api')
  const sslParam = cfg.ssl ? '?sslmode=require' : '?sslmode=disable'
  return `postgresql://${user}${pass}@${host}:${port}/${db}${sslParam}`
}

/** Mask password in a PostgreSQL or Redis URL for safe logging/metrics. */
export function redactConnectionString(raw) {
  if (!raw || typeof raw !== 'string') return ''
  try {
    const u = new URL(raw)
    if (u.password) u.password = '***'
    return u.toString()
  } catch {
    return raw.replace(/:\/\/([^:@/]+):([^@/]+)@/, '://$1:***@')
  }
}

function buildRedisConfig({ url, host, port, password, db, tls, keyPrefix, env = process.env }) {
  const cleanUrl = String(url || '').trim()
  const cleanHost = String(host || '').trim()
  if (!cleanUrl && !cleanHost) return null

  const resolvedPrefix = String(keyPrefix || env.VM2API_REDIS_KEY_PREFIX || 'vm2api:').trim()
  const connectTimeout = parseIntClamped(env.VM2API_REDIS_CONNECT_TIMEOUT_MS, 3_000, 500, 30_000)
  const commandTimeout = parseIntClamped(env.VM2API_REDIS_COMMAND_TIMEOUT_MS, 2_000, 200, 30_000)
  const maxRetriesPerRequest = parseIntClamped(env.VM2API_REDIS_MAX_RETRIES, 1, 0, 5)

  if (cleanUrl) {
    return {
      url: cleanUrl,
      keyPrefix: resolvedPrefix,
      connectTimeout,
      commandTimeout,
      maxRetriesPerRequest,
      enableOfflineQueue: false,
      lazyConnect: true,
    }
  }

  return {
    host: cleanHost,
    port: parseIntClamped(port, DEFAULT_REDIS_PORT, 1, 65535),
    password: String(password ?? '') || undefined,
    db: parseIntClamped(db, 0, 0, 15),
    tls: parseBool(tls, false) ? {} : undefined,
    keyPrefix: resolvedPrefix,
    connectTimeout,
    commandTimeout,
    maxRetriesPerRequest,
    enableOfflineQueue: false,
    lazyConnect: true,
  }
}

function normalizeRedisEndpoint(cfg) {
  if (!cfg || typeof cfg !== 'object') return null
  const keyPrefix = String(cfg.keyPrefix || 'vm2api:').trim()
  if (cfg.url) {
    const raw = String(cfg.url).trim()
    try {
      const u = new URL(raw)
      const rawDb = u.pathname.replace(/^\/+/, '')
      return {
        raw: null,
        tls: u.protocol.toLowerCase() === 'rediss:' || Boolean(cfg.tls),
        host: u.hostname.toLowerCase().replace(/^\[|\]$/g, ''),
        port: u.port ? Number.parseInt(u.port, 10) : DEFAULT_REDIS_PORT,
        username: decodeURIComponent(u.username || ''),
        password: decodeURIComponent(u.password || ''),
        db: rawDb === '' ? '0' : rawDb,
        search: u.search || '',
        keyPrefix,
      }
    } catch {
      return { raw, keyPrefix }
    }
  }
  if (!cfg.host) return null
  return {
    raw: null,
    tls: Boolean(cfg.tls),
    host: String(cfg.host)
      .trim()
      .toLowerCase()
      .replace(/^\[|\]$/g, ''),
    port: Number.isFinite(Number(cfg.port)) ? Number(cfg.port) : DEFAULT_REDIS_PORT,
    username: String(cfg.username || ''),
    password: String(cfg.password || ''),
    db: String(Number.isFinite(Number(cfg.db)) ? Number(cfg.db) : 0),
    search: '',
    keyPrefix,
  }
}

/**
 * Return true when two resolved Redis config objects target the exact same endpoint,
 * database index, credentials, TLS mode, and key prefix.
 */
export function isSameRedisConfig(a, b) {
  const na = normalizeRedisEndpoint(a)
  const nb = normalizeRedisEndpoint(b)
  if (!na || !nb) return na === nb
  if (na.raw !== null || nb.raw !== null) {
    return na.raw === nb.raw && na.keyPrefix === nb.keyPrefix
  }
  return (
    na.tls === nb.tls &&
    na.host === nb.host &&
    na.port === nb.port &&
    na.username === nb.username &&
    na.password === nb.password &&
    na.db === nb.db &&
    na.search === nb.search &&
    na.keyPrefix === nb.keyPrefix
  )
}

/**
 * Resolve optional Redis L2 cache configuration (`redis-cache`, volatile-lru).
 * Returns null when Redis is disabled or not configured (graceful L1-only mode).
 */
export function resolveRedisConfig({ redisUrl, redisConfig, env = process.env } = {}) {
  if (parseBool(env.VM2API_REDIS_DISABLED, false)) return null
  return buildRedisConfig({
    url: redisUrl || redisConfig?.url || env.VM2API_REDIS_URL || env.REDIS_URL || '',
    host: redisConfig?.host || env.VM2API_REDIS_HOST || env.REDIS_HOST || '',
    port: redisConfig?.port ?? env.VM2API_REDIS_PORT ?? env.REDIS_PORT,
    password: redisConfig?.password ?? env.VM2API_REDIS_PASSWORD ?? env.REDIS_PASSWORD ?? '',
    db: redisConfig?.db ?? env.VM2API_REDIS_DB ?? env.REDIS_DB,
    tls: redisConfig?.tls ?? env.REDIS_ENABLE_TLS,
    keyPrefix: redisConfig?.keyPrefix,
    env,
  })
}

function isLoopbackHost(host) {
  const normalized = String(host || '')
    .trim()
    .toLowerCase()
    .replace(/^\[|\]$/g, '')
  return normalized === 'localhost' || normalized === '127.0.0.1' || normalized === '::1'
}

function extractRedisHostFromRawUrl(rawUrl) {
  const clean = String(rawUrl || '').trim()
  if (!clean) return ''
  try {
    return new URL(clean).hostname || ''
  } catch {
    return ''
  }
}

/**
 * Resolve optional dedicated stateful Redis configuration (`redis-state`, noeviction + AOF).
 * Returns null when unset, explicitly disabled (`VM2API_REDIS_STATE_DISABLED=1`),
 * or when Compose injects a loopback `REDIS_STATE_HOST` fallback while primary `REDIS_URL` targets an external host.
 */
export function resolveRedisStateConfig({
  redisStateUrl,
  redisStateConfig,
  redisUrl,
  redisConfig,
  env = process.env,
} = {}) {
  if (parseBool(env.VM2API_REDIS_DISABLED, false)) return null
  if (parseBool(env.VM2API_REDIS_STATE_DISABLED, false)) return null

  const explicitStateUrl =
    redisStateUrl || redisStateConfig?.url || env.VM2API_REDIS_STATE_URL || env.REDIS_STATE_URL || ''
  const explicitStateHost = redisStateConfig?.host || env.VM2API_REDIS_STATE_HOST || ''
  const composeFallbackHost = !explicitStateUrl && !explicitStateHost ? env.REDIS_STATE_HOST || '' : ''
  if (composeFallbackHost && isLoopbackHost(composeFallbackHost)) {
    const primaryUrl = redisUrl || redisConfig?.url || env.VM2API_REDIS_URL || env.REDIS_URL || ''
    const primaryHost =
      extractRedisHostFromRawUrl(primaryUrl) || redisConfig?.host || env.VM2API_REDIS_HOST || env.REDIS_HOST || ''
    if (primaryHost && !isLoopbackHost(primaryHost)) {
      return null
    }
  }

  return buildRedisConfig({
    url: explicitStateUrl,
    host: explicitStateHost || env.REDIS_STATE_HOST || '',
    port: redisStateConfig?.port ?? env.VM2API_REDIS_STATE_PORT ?? env.REDIS_STATE_PORT,
    password: redisStateConfig?.password ?? env.VM2API_REDIS_STATE_PASSWORD ?? env.REDIS_STATE_PASSWORD ?? '',
    db: redisStateConfig?.db ?? env.VM2API_REDIS_STATE_DB ?? env.REDIS_STATE_DB,
    tls: redisStateConfig?.tls ?? env.VM2API_REDIS_STATE_ENABLE_TLS ?? env.REDIS_STATE_ENABLE_TLS,
    keyPrefix: redisStateConfig?.keyPrefix,
    env,
  })
}

export function resolveCacheConfig(env = process.env) {
  const defaultL1MaxItems = isGatewayEmbedded(env) ? EMBEDDED_DEFAULT_CACHE_L1_MAX_ITEMS : DEFAULT_CACHE_L1_MAX_ITEMS
  return {
    disabled: parseBool(env.VM2API_CACHE_DISABLED, false),
    l1MaxItems: parseIntClamped(env.VM2API_CACHE_L1_MAX_ITEMS, defaultL1MaxItems, 128, 200_000),
    defaultTtlMs: parseIntClamped(env.VM2API_CACHE_TTL_MS, 60_000, 1_000, 3_600_000),
    apiKeyTtlMs: parseIntClamped(env.VM2API_APIKEY_CACHE_TTL_MS, 60_000, 1_000, 600_000),
    billingTtlMs: parseIntClamped(env.VM2API_BILLING_CACHE_TTL_MS, 300_000, 5_000, 3_600_000),
    dashboardTtlMs: parseIntClamped(env.VM2API_DASHBOARD_CACHE_TTL_MS, 15_000, 1_000, 300_000),
    schedulerTtlMs: parseIntClamped(env.VM2API_SCHEDULER_CACHE_TTL_MS, 10_000, 1_000, 120_000),
    liveListCacheTtlMs: parseIntClamped(env.VM2API_LIVE_LIST_CACHE_TTL_MS, 1_000, 0, 10_000),
  }
}
