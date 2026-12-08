/**
 * Shared SSOT helpers for native async PostgreSQL 18 repository methods.
 *
 * Ensures isolated test DB instances (SQLite or standalone PgSyncDb) never
 * leak into the process singleton `pgPool` or shared cache runtime, while
 * guaranteeing that direct async PG writes emit the exact same table-level
 * cache invalidation signals as `PgSyncDb`'s DML hook.
 */

import { DB_INSTANCE_ID, getDb, getPgPool, isDbOpen } from '../database.mjs'
import { notifyDbTablesMutated } from '../../cache/index.mjs'

/** True iff `db` is the live process-singleton database opened via `openDatabase*`. */
export function isPrimaryDb(db) {
  return Boolean(db && isDbOpen() && db === getDb())
}

/** Only the primary database owns the unqualified, cross-process settings keys. */
export function repoSettingCacheKey(db, key) {
  if (isPrimaryDb(db)) return String(key)
  return db?.[DB_INSTANCE_ID] ? `${db[DB_INSTANCE_ID]}:${key}` : null
}

/**
 * Resolve the async `pg.Pool` bound to a repository instance.
 * - Explicit `explicitPgPool` always wins (enables schema-isolated async PG tests).
 * - Otherwise returns the singleton `getPgPool()` only when `db` is the primary PG DB.
 * - Returns `null` for SQLite or isolated non-primary `PgSyncDb` instances.
 */
export function resolveRepoPgPool(db, explicitPgPool = null) {
  if (explicitPgPool && typeof explicitPgPool.query === 'function') return explicitPgPool
  if (db?.engine === 'postgres' && isPrimaryDb(db)) {
    const pool = getPgPool()
    if (pool && typeof pool.query === 'function') return pool
  }
  return null
}

/**
 * Notify the multi-tier cache runtime of mutated tables when operating on the
 * primary singleton DB (or when `force` is explicitly requested by a test).
 * Preserves `api_keys:usage` and `<refusal_table>:hit` storm-avoidance tokens.
 */
export function notifyPrimaryTablesMutated(db, tables, { force = false } = {}) {
  if (!tables || (Array.isArray(tables) && tables.length === 0)) return
  if (force || isPrimaryDb(db)) {
    notifyDbTablesMutated(tables)
  }
}

/** Execute `fn(client)` inside a PostgreSQL transaction with automatic COMMIT/ROLLBACK. */
export async function withPgTransaction(pgPool, fn) {
  const client = await pgPool.connect()
  try {
    await client.query('BEGIN')
    const result = await fn(client)
    await client.query('COMMIT')
    return result
  } catch (err) {
    try {
      await client.query('ROLLBACK')
    } catch {}
    throw err
  } finally {
    client.release()
  }
}
