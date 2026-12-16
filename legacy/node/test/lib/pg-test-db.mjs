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
import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import pg from 'pg'
import { DB_INSTANCE_ID, closeDatabaseAsync, getPgPool, openDatabaseAsync } from '../../src/lib/db/database.mjs'
import { resolvePgConfig } from '../../src/lib/db/pg/config.mjs'
import { PG_MIGRATIONS_DIR, applyPgMigrations, listPgMigrationFiles } from '../../src/lib/db/pg/migrations-runner.mjs'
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

// ── a database per test, cloned from a migrated template ─────────────────────────────
// Migrating a fresh schema takes one to two seconds of PostgreSQL work and dropping it
// another half: suites that open a database per test spent minutes on it. A database
// cloned from an already-migrated template takes well under 100ms. The template is named
// after the migrations' contents, so a change to any of them builds a new one, once, under
// an advisory lock shared by every test process on this server; the newest few are kept
// for other checkouts on other migrations, older ones dropped.
//
// Databases are named t_<owner>_..., where <owner> is random per test process, and the
// process holds a session advisory lock named after it on a connection of its own for its
// whole life. PostgreSQL drops that lock when the connection goes, however the process died,
// so the first clone in a process drops every test database whose owner's lock is free.
// A pid would not do: processes in a container and on the host cannot see each other's.
const TEMPLATE_PREFIX = 'vm2api_tmpl_'
const TEMPLATES_KEPT = 3
const OWNER_LOCK_PREFIX = 'vm2api_test_db:'
const owner = crypto.randomBytes(4).toString('hex')
const templateReady = new Map()
const ownerHeld = new Map()
let sweptStale = false

function migrationsDigest() {
  const hash = crypto.createHash('sha256')
  for (const file of listPgMigrationFiles(PG_MIGRATIONS_DIR)) {
    hash
      .update(file)
      .update('\0')
      .update(fs.readFileSync(path.join(PG_MIGRATIONS_DIR, file)))
      .update('\0')
  }
  return hash.digest('hex').slice(0, 16)
}

function databaseUrl(baseUrl, database) {
  const u = new URL(baseUrl)
  u.pathname = `/${database}`
  return u.toString()
}

// The owner lock, held until this process exits. The connection must not keep the
// process alive, and losing it later only exposes this process's databases to a sweep.
async function holdOwnerLock(baseUrl) {
  const keeper = new pg.Client({ connectionString: baseUrl })
  keeper.on('error', () => {})
  await keeper.connect()
  await keeper.query('SELECT pg_advisory_lock(hashtext($1))', [`${OWNER_LOCK_PREFIX}${owner}`])
  keeper.connection?.stream?.unref?.()
  return true
}

async function withAdmin(baseUrl, fn) {
  const admin = new pg.Client({ connectionString: baseUrl })
  await admin.connect()
  try {
    return await fn(admin)
  } finally {
    await admin.end().catch(() => {})
  }
}

async function buildTemplate(baseUrl) {
  const name = `${TEMPLATE_PREFIX}${migrationsDigest()}`
  await withAdmin(baseUrl, async (admin) => {
    await admin.query('SELECT pg_advisory_lock(hashtext($1))', [name])
    try {
      const found = await admin.query('SELECT datistemplate FROM pg_database WHERE datname = $1', [name])
      if (found.rows[0]?.datistemplate) return
      // Not marked as a template: a build that died half way. Start over.
      if (found.rows.length) await admin.query(`DROP DATABASE "${name}" WITH (FORCE)`)
      await admin.query(`CREATE DATABASE "${name}"`)
      const pool = new pg.Pool({ connectionString: databaseUrl(baseUrl, name), max: 2 })
      try {
        await applyPgMigrations(pool, { lockScope: 'schema' })
      } finally {
        await pool.end().catch(() => {})
      }
      // Marked only once complete; no connections, so clones never wait on one.
      await admin.query(`ALTER DATABASE "${name}" WITH IS_TEMPLATE true ALLOW_CONNECTIONS false`)
      await pruneTemplates(admin, name)
    } finally {
      await admin.query('SELECT pg_advisory_unlock(hashtext($1))', [name]).catch(() => {})
    }
  })
  return name
}

// Keep the newest TEMPLATES_KEPT templates (pg_database oids only grow), drop the rest.
// Best effort: a checkout still on a dropped one simply builds it again.
async function pruneTemplates(admin, current) {
  const res = await admin.query(
    `SELECT datname FROM pg_database WHERE datname LIKE '${TEMPLATE_PREFIX}%' AND datname <> $1 ORDER BY oid DESC`,
    [current],
  )
  for (const { datname } of res.rows.slice(TEMPLATES_KEPT - 1)) {
    if (!/^vm2api_tmpl_[0-9a-f]+$/.test(datname)) continue
    await admin.query(`ALTER DATABASE "${datname}" WITH IS_TEMPLATE false`).catch(() => {})
    await admin.query(`DROP DATABASE IF EXISTS "${datname}" WITH (FORCE)`).catch(() => {})
  }
}

async function sweepStaleDatabases(admin) {
  if (sweptStale) return
  sweptStale = true
  const res = await admin.query("SELECT datname FROM pg_database WHERE datname ~ '^t_[0-9a-f]{8}_'")
  for (const { datname } of res.rows) {
    const key = `${OWNER_LOCK_PREFIX}${datname.slice(2, 10)}`
    if (datname.slice(2, 10) === owner) continue
    const got = await admin.query('SELECT pg_try_advisory_lock(hashtext($1)) AS got', [key])
    if (!got.rows[0]?.got) continue
    try {
      await admin.query(`DROP DATABASE IF EXISTS "${datname}" WITH (FORCE)`).catch(() => {})
    } finally {
      await admin.query('SELECT pg_advisory_unlock(hashtext($1))', [key]).catch(() => {})
    }
  }
}

/**
 * Create an empty-of-data, fully migrated database for one test. Null when the role
 * may not create databases; the caller falls back to a schema.
 */
export async function createPgTestDatabase({ baseUrl = getTestPgUrl(), prefix = 'vm2api_t' } = {}) {
  if (!templateReady.has(baseUrl))
    templateReady.set(
      baseUrl,
      buildTemplate(baseUrl).catch(() => null),
    )
  if (!ownerHeld.has(baseUrl))
    ownerHeld.set(
      baseUrl,
      holdOwnerLock(baseUrl).catch(() => false),
    )
  const template = await templateReady.get(baseUrl)
  if (!template || !(await ownerHeld.get(baseUrl))) return null
  const safePrefix = String(prefix || 'vm2api_t')
    .replace(/[^a-zA-Z0-9_]/g, '_')
    .slice(0, 32)
  const database = `t_${owner}_${safePrefix}_${crypto.randomBytes(4).toString('hex')}`
  await withAdmin(baseUrl, async (admin) => {
    await sweepStaleDatabases(admin)
    await admin.query(`CREATE DATABASE "${database}" TEMPLATE "${template}"`)
  })
  return { database, url: databaseUrl(baseUrl, database), baseUrl }
}

export async function dropPgTestDatabase(database, { baseUrl = getTestPgUrl() } = {}) {
  if (!baseUrl || !database) return
  if (!/^t_[0-9a-f]{8}_[a-zA-Z0-9_]+$/.test(database)) throw new Error(`unsafe test database name: ${database}`)
  await withAdmin(baseUrl, (admin) => admin.query(`DROP DATABASE IF EXISTS "${database}" WITH (FORCE)`))
}

/**
 * Open an isolated PostgreSQL 18 store for a unit test: a database cloned from the
 * migrated template (schema `public`), or, when the role may not create databases, a
 * dedicated schema with every migration applied. Returns
 * `{ db, pgPool, engine: 'postgres', schema, schemaUrl, close }`; `schemaUrl` connects
 * to it either way.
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
  const cloned = await createPgTestDatabase({ baseUrl, prefix })
  const { schema, schemaUrl } = cloned
    ? { schema: 'public', schemaUrl: cloned.url }
    : await createPgTestSchema({ baseUrl, prefix })
  // A cloned database goes with DROP DATABASE; a schema in the shared database with DROP SCHEMA.
  const dropStore = () =>
    cloned ? dropPgTestDatabase(cloned.database, { baseUrl }) : dropPgTestSchema(schema, { baseUrl })
  if (global) {
    await closeDatabaseAsync().catch(() => {})
    try {
      const db = await openDatabaseAsync({
        driver: 'postgres',
        connectionString: schemaUrl,
        enableAggregator,
        // The store is this test's alone: no reason to queue behind every other test's migrations.
        migrationLockScope: 'schema',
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
          await dropStore().catch(() => {})
        },
      }
    } catch (err) {
      await closeDatabaseAsync().catch(() => {})
      await dropStore().catch(() => {})
      throw err
    }
  }

  const pgCfg = resolvePgConfig({ connectionString: schemaUrl })
  const pgPool = createPgPool(pgCfg, { maxOverride: 4 })
  let db = null
  try {
    await applyPgMigrations(pgPool, { lockScope: 'schema' })
    db = await createPgSyncDb(pgCfg)
    db.engine = 'postgres'
    db[DB_INSTANCE_ID] = `postgres:${cloned ? cloned.database : schema}`
  } catch (err) {
    try {
      await db?.close?.()
    } catch {}
    await pgPool.end().catch(() => {})
    await dropStore().catch(() => {})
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
      await dropStore().catch(() => {})
    },
  }
}
