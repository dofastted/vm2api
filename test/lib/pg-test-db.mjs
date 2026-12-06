/**
 * Shared PostgreSQL 18 schema-per-test isolation helper (SSOT).
 *
 * Uses the repository's canonical env vars:
 *   - VM2API_TEST_PG_URL    (e.g. postgresql://vm2api:testpass@127.0.0.1:15432/vm2api)
 *   - VM2API_TEST_REDIS_URL (e.g. redis://127.0.0.1:16379/0)
 *
 * Each test gets a unique schema (`vm2api_t_<ts>_<rand>`) and a derived URL with
 * `options=-c search_path=<schema>`, enabling parallel `VM2API_TEST_CONCURRENCY=4`
 * runs without table collisions.
 *
 * `openTestDatabase()` automatically targets PostgreSQL 18 whenever
 * `VM2API_TEST_PG_URL` is configured (falling back to SQLite locally when unset
 * during the Phase 2 transition window).
 */
import crypto from 'node:crypto'
import pg from 'pg'
import {
  closeDatabase,
  closeDatabaseAsync,
  createDatabase,
  getPgPool,
  openDatabase,
  openDatabaseAsync,
} from '../../src/lib/db/database.mjs'
import { resolvePgConfig } from '../../src/lib/db/pg/config.mjs'
import { applyPgMigrations } from '../../src/lib/db/pg/migrations-runner.mjs'
import { createPgPool } from '../../src/lib/db/pg/pg-pool.mjs'
import { createPgSyncDb } from '../../src/lib/db/pg/pg-sync-db.mjs'

export function getTestPgUrl(env = process.env) {
  return String(env?.VM2API_TEST_PG_URL || '').trim()
}

export function getTestRedisUrl(env = process.env) {
  return String(env?.VM2API_TEST_REDIS_URL || '').trim()
}

export function buildSchemaUrl(baseUrl, schema) {
  const u = new URL(baseUrl)
  u.searchParams.set('options', `-c search_path=${schema}`)
  return u.toString()
}

export async function createPgTestSchema({ baseUrl = getTestPgUrl(), prefix = 'vm2api_t' } = {}) {
  if (!baseUrl) {
    throw new Error('VM2API_TEST_PG_URL is not set; start local test PG via `npm run test:pg:up`')
  }
  const safePrefix = String(prefix || 'vm2api_t').replace(/[^a-zA-Z0-9_]/g, '_')
  const schema = `${safePrefix}_${Date.now()}_${crypto.randomBytes(4).toString('hex')}`
  const admin = new pg.Client({ connectionString: baseUrl })
  await admin.connect()
  try {
    await admin.query(`CREATE SCHEMA "${schema}"`)
  } finally {
    await admin.end().catch(() => {})
  }
  return {
    schema,
    schemaUrl: buildSchemaUrl(baseUrl, schema),
    baseUrl,
  }
}

export async function dropPgTestSchema(schema, { baseUrl = getTestPgUrl() } = {}) {
  if (!baseUrl || !schema) return
  if (!/^[a-zA-Z_][a-zA-Z0-9_]*$/.test(schema)) {
    throw new Error(`unsafe schema name: ${schema}`)
  }
  const cleanup = new pg.Client({ connectionString: baseUrl })
  await cleanup.connect()
  try {
    await cleanup.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
  } finally {
    await cleanup.end().catch(() => {})
  }
}

export async function withPgTestSchema(
  fn,
  { baseUrl = getTestPgUrl(), prefix = 'vm2api_t', closeGlobalDb = true } = {},
) {
  const { schema, schemaUrl } = await createPgTestSchema({ baseUrl, prefix })
  try {
    return await fn(schemaUrl, schema)
  } finally {
    if (closeGlobalDb) {
      await closeDatabaseAsync().catch(() => {})
    }
    await dropPgTestSchema(schema, { baseUrl }).catch(() => {})
  }
}

/**
 * Open an isolated database for a unit test:
 * - When `VM2API_TEST_PG_URL` is configured: creates a dedicated PG18 schema,
 *   applies all PG migrations, and returns `{ db, pgPool, engine: 'postgres', schema, schemaUrl, close }`.
 * - Otherwise (local SQLite fallback during Phase 2): opens a SQLite DB at `dbPath` / `dataDir` / `:memory:`.
 */
export async function openTestDatabase({
  dataDir,
  dbPath,
  prefix = 'vm2api_t',
  global = false,
  enableAggregator = false,
  baseUrl = getTestPgUrl(),
} = {}) {
  if (baseUrl) {
    const { schema, schemaUrl } = await createPgTestSchema({ baseUrl, prefix })
    if (global) {
      await closeDatabaseAsync().catch(() => {})
      try {
        const db = await openDatabaseAsync({
          driver: 'postgres',
          connectionString: schemaUrl,
          enableAggregator,
        })
        const pgPool = getPgPool()
        let closed = false
        return {
          db,
          pgPool,
          engine: 'postgres',
          schema,
          schemaUrl,
          async close() {
            if (closed) return
            closed = true
            await closeDatabaseAsync().catch(() => {})
            await dropPgTestSchema(schema, { baseUrl }).catch(() => {})
          },
        }
      } catch (err) {
        await closeDatabaseAsync().catch(() => {})
        await dropPgTestSchema(schema, { baseUrl }).catch(() => {})
        throw err
      }
    }

    const pgCfg = resolvePgConfig({ connectionString: schemaUrl })
    const pgPool = createPgPool(pgCfg, { maxOverride: 4 })
    let db = null
    try {
      await applyPgMigrations(pgPool)
      db = await createPgSyncDb(pgCfg)
      db.engine = 'postgres'
    } catch (err) {
      try {
        await db?.close?.()
      } catch {}
      await pgPool.end().catch(() => {})
      await dropPgTestSchema(schema, { baseUrl }).catch(() => {})
      throw err
    }
    let closed = false
    return {
      db,
      pgPool,
      engine: 'postgres',
      schema,
      schemaUrl,
      async close() {
        if (closed) return
        closed = true
        try {
          await db.close()
        } catch {}
        await pgPool.end().catch(() => {})
        await dropPgTestSchema(schema, { baseUrl }).catch(() => {})
      },
    }
  }

  const resolvedPath = dbPath || (dataDir ? undefined : ':memory:')
  if (global) {
    closeDatabase()
    const db = openDatabase({ dataDir, dbPath: resolvedPath })
    let closed = false
    return {
      db,
      pgPool: null,
      engine: 'sqlite',
      schema: null,
      schemaUrl: null,
      async close() {
        if (closed) return
        closed = true
        closeDatabase()
      },
    }
  }
  const db = createDatabase({ dataDir, dbPath: resolvedPath })
  let closed = false
  return {
    db,
    pgPool: null,
    engine: 'sqlite',
    schema: null,
    schemaUrl: null,
    async close() {
      if (closed) return
      closed = true
      try {
        db.close()
      } catch {}
    },
  }
}
