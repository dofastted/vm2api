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
 * `openTestDatabase()` always targets PostgreSQL 18 and fails closed if
 * `VM2API_TEST_PG_URL` is unset (SQLite runtime was removed in v2.0.0).
 */
import { beforeEach, afterEach } from 'node:test'
import crypto from 'node:crypto'
import pg from 'pg'
import { DB_INSTANCE_ID, closeDatabaseAsync, getPgPool, openDatabaseAsync } from '../../src/lib/db/database.mjs'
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
 * Open an isolated PostgreSQL 18 schema for a unit test:
 * creates a dedicated schema, applies all PG migrations, and returns
 * `{ db, pgPool, engine: 'postgres', schema, schemaUrl, close }`.
 */
export async function openTestDatabase({
  prefix = 'vm2api_t',
  global = false,
  enableAggregator = false,
  baseUrl = getTestPgUrl(),
} = {}) {
  if (!baseUrl) {
    throw new Error(
      'VM2API_TEST_PG_URL is required (SQLite runtime was removed in v2.0.0); start local PG18 via `npm run test:pg:up`',
    )
  }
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
    db[DB_INSTANCE_ID] = `postgres:${schema}`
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

/** Give each serial node:test case its own migrated global database. */
export function useGlobalTestDatabase() {
  let fixture
  beforeEach(async () => {
    fixture = await openTestDatabase({ global: true })
  })
  afterEach(async () => {
    await fixture?.close()
    fixture = undefined
  })
  return async function reopen() {
    await closeDatabaseAsync()
    return openDatabaseAsync({ connectionString: fixture.schemaUrl, enableAggregator: false })
  }
}

/** Register schema and connection cleanup immediately, even if setup or assertions fail. */
export async function openCaseDatabase(t, options) {
  const fixture = await openTestDatabase(options)
  t.after(() => fixture.close())
  return fixture.db
}
