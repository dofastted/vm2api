/**
 * PostgreSQL 18 database layer (single runtime engine since v2.0.0).
 *
 * Env:
 *   VM2API_DB_DRIVER    — postgres | auto (default: postgres; sqlite fails closed)
 *   VM2API_DATABASE_URL / DATABASE_URL / DATABASE_HOST / PGHOST — PG connection
 */

import { startPgReadPool, stopSqlitePool } from './sqlite-pool.mjs'
import { armWriteBehind, flushWrites } from './write-behind.mjs'
import { resolveDbDriver, resolvePgConfig } from './pg/config.mjs'
import { createPgPool } from './pg/pg-pool.mjs'
import { applyPgMigrations } from './pg/migrations-runner.mjs'
import { createPgSyncDb } from './pg/pg-sync-db.mjs'
import { startDashboardAggregator, stopDashboardAggregator } from './pg/dashboard-aggregator.mjs'
import { closeCacheRuntime, initCacheRuntime } from '../cache/index.mjs'

let _instanceSeq = 0
export const DB_INSTANCE_ID = Symbol('vm2api.dbInstanceId')

function tagDbInstance(db, engine) {
  if (!db) return db
  try {
    if (!db[DB_INSTANCE_ID]) db[DB_INSTANCE_ID] = `${engine}:${++_instanceSeq}`
    if (!db.engine) db.engine = engine
  } catch {}
  return db
}

let _db = null
let _pgPool = null
let _pgConfig = null
let poolWanted = false

/**
 * Return the already-open singleton PostgreSQL handle synchronously.
 * Startup MUST call `await openDatabaseAsync(...)` first.
 * @returns {import('./pg/pg-sync-db.mjs').PgSyncDb}
 */
export function openDatabase({ pooled = false } = {}) {
  if (pooled) poolWanted = true
  if (_db) {
    if (poolWanted) {
      startPgReadPool(_db, _pgPool)
      armWriteBehind(_db)
    }
    return _db
  }
  throw Object.assign(
    new Error(
      'SQLite runtime was removed in v2.0.0; call await openDatabaseAsync(...) with PostgreSQL 18 configuration',
    ),
    { code: 'sqlite_removed' },
  )
}

/**
 * Async singleton database opener (PostgreSQL 18 only).
 */
export async function openDatabaseAsync({
  pgMigrationsDir,
  migrationLockScope,
  pooled = false,
  driver,
  connectionString,
  pgConfig,
  enableAggregator = true,
} = {}) {
  if (pooled) poolWanted = true
  resolveDbDriver({ driver })

  if (_db) {
    if (poolWanted) {
      startPgReadPool(_db, _pgPool)
      armWriteBehind(_db)
    }
    return _db
  }

  const resolvedPg = resolvePgConfig({ connectionString, pgConfig })
  if (!resolvedPg) {
    throw new Error(
      'PostgreSQL 18 connection is required (set DATABASE_URL or DATABASE_HOST; SQLite runtime was removed in v2.0.0)',
    )
  }
  const pool = createPgPool(resolvedPg)
  try {
    await applyPgMigrations(pool, {
      ...(pgMigrationsDir ? { migrationsDir: pgMigrationsDir } : {}),
      ...(migrationLockScope ? { lockScope: migrationLockScope } : {}),
    })
    const cacheRt = await initCacheRuntime({ pgPool: pool })
    const syncDb = await createPgSyncDb(resolvedPg, {
      onMutation: (tables) => cacheRt.onDbTablesMutated(tables),
    })
    tagDbInstance(syncDb, 'postgres')
    _db = syncDb
    _pgPool = pool
    _pgConfig = resolvedPg

    if (poolWanted) {
      startPgReadPool(syncDb, pool)
      armWriteBehind(syncDb)
    }
    if (enableAggregator && process.env.VM2API_DASHBOARD_AGGREGATOR_DISABLED !== '1') {
      startDashboardAggregator(pool)
    }
    return _db
  } catch (err) {
    try {
      await pool.end()
    } catch {}
    throw err
  }
}

/**
 * Resolve the db a store should use: explicit db → global PostgreSQL singleton.
 */
export function resolveStoreDb({ db } = {}) {
  if (db) return db
  if (_db) return _db
  throw new Error('database not opened — call await openDatabaseAsync(...) first (PostgreSQL 18 required)')
}

/** Current db instance (throws when not opened). */
export function getDb() {
  if (!_db) throw new Error('database not opened — call await openDatabaseAsync() first')
  return _db
}

export function isDbOpen() {
  return !!_db
}

export function getDbPath() {
  return null
}

export function getDbEngine() {
  return 'postgres'
}

export function getPgPool() {
  return _pgPool
}

export function getPgConfig() {
  return _pgConfig
}

export function closeDatabase() {
  flushWrites()
  armWriteBehind(null)
  stopDashboardAggregator()
  stopSqlitePool()
  if (_db) {
    try {
      _db.close()
    } catch {}
  }
  if (_pgPool) {
    const pool = _pgPool
    _pgPool = null
    pool.end().catch(() => {})
  }
  _db = null
  _pgConfig = null
  poolWanted = false
}

export async function closeDatabaseAsync() {
  flushWrites()
  armWriteBehind(null)
  stopDashboardAggregator()
  stopSqlitePool()
  await closeCacheRuntime().catch(() => {})
  if (_db) {
    try {
      _db.close()
    } catch {}
  }
  if (_pgPool) {
    const pool = _pgPool
    _pgPool = null
    try {
      await pool.end()
    } catch {}
  }
  _db = null
  _pgConfig = null
  poolWanted = false
}

/** Run fn inside a transaction (nested calls just run inline). */
export function withTransaction(db, fn) {
  if (db.isTransaction) return fn()
  db.exec('BEGIN')
  try {
    const out = fn()
    db.exec('COMMIT')
    return out
  } catch (e) {
    if (db.isTransaction) {
      try {
        db.exec('ROLLBACK')
      } catch {}
    }
    throw e
  }
}

/**
 * Isolate a fallible step inside an active PostgreSQL transaction using a SAVEPOINT.
 * Prevents a caught SQL error from poisoning subsequent statements with `25P02`.
 */
export function withSavepoint(db, name, fn) {
  if (!db || db.engine !== 'postgres' || !db.isTransaction) return fn()
  const sp = String(name || 'sp').replace(/[^a-zA-Z0-9_]/g, '_')
  db.exec(`SAVEPOINT ${sp}`)
  try {
    const out = fn()
    db.exec(`RELEASE SAVEPOINT ${sp}`)
    return out
  } catch (err) {
    try {
      db.exec(`ROLLBACK TO SAVEPOINT ${sp}`)
      db.exec(`RELEASE SAVEPOINT ${sp}`)
    } catch {}
    throw err
  }
}
