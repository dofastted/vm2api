/**
 * PostgreSQL versioned migration runner with advisory locking, transient
 * startup retry backoff, SHA-256 checksum verification, and `*_notx.sql` support.
 *
 * Modeled on sub2api's `migrations_runner.go` and `ent.go`.
 */
import fs from 'node:fs'
import path from 'node:path'
import crypto from 'node:crypto'
import { fileURLToPath } from 'node:url'
import { splitSqlStatements } from './sql-compat.mjs'

const __dirname = path.dirname(fileURLToPath(import.meta.url))
const ROOT_PG_MIGRATIONS_DIR = path.resolve(__dirname, '../../../../../../migrations')
const LEGACY_PG_MIGRATIONS_DIR = path.join(__dirname, 'pg-migrations')
export const PG_MIGRATIONS_DIR = fs.existsSync(ROOT_PG_MIGRATIONS_DIR)
  ? ROOT_PG_MIGRATIONS_DIR
  : LEGACY_PG_MIGRATIONS_DIR

const MIGRATION_LOCK_KEY = 'vm2api_schema_migrations_v1'
const DEFAULT_LOCK_TIMEOUT_MS = 3_000
const DEFAULT_MAX_LOCK_RETRIES = 5
const DEFAULT_LOCK_RETRY_DELAY_MS = 400
const TRANSIENT_PG_CODES = new Set(['57P03', '57P01', '57P02', '08001', '08003', '08006', '53300'])
const TRANSIENT_NODE_CODES = new Set(['ECONNREFUSED', 'ECONNRESET', 'ETIMEDOUT', 'EPIPE', 'ENOTFOUND'])

function resolveLockTimeoutMs(explicit) {
  const raw = explicit !== undefined ? explicit : process.env.VM2API_PG_MIGRATION_LOCK_TIMEOUT_MS
  if (raw === undefined || raw === null || raw === '') return DEFAULT_LOCK_TIMEOUT_MS
  const n = Number(raw)
  if (!Number.isFinite(n) || n < 0) return DEFAULT_LOCK_TIMEOUT_MS
  return Math.trunc(n)
}

function isLockTimeoutError(err) {
  return String(err?.code || '') === '55P03' || /lock timeout/i.test(String(err?.message || ''))
}

function sha256Hex(s) {
  return crypto.createHash('sha256').update(s).digest('hex')
}

function migrationChecksums(sql) {
  const lf = sql.replace(/\r\n/g, '\n')
  const crlf = lf.replace(/\n/g, '\r\n')
  return {
    canonical: sha256Hex(lf),
    variants: new Set([sha256Hex(sql), sha256Hex(lf), sha256Hex(crlf)]),
  }
}

function isTransientConnectError(err) {
  if (!err) return false
  if (TRANSIENT_PG_CODES.has(err.code)) return true
  if (TRANSIENT_NODE_CODES.has(err.code)) return true
  const msg = String(err.message || '')
  return /starting up|recovery mode|connection terminated|ECONNREFUSED|timeout expired/i.test(msg)
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

async function connectWithRetry(pool, { maxAttempts = 10, baseDelayMs = 300 } = {}) {
  let lastErr = null
  for (let attempt = 1; attempt <= maxAttempts; attempt += 1) {
    let client = null
    try {
      client = await pool.connect()
      await client.query('SELECT 1')
      return client
    } catch (err) {
      if (client) {
        try {
          client.release(true)
        } catch {}
      }
      lastErr = err
      if (!isTransientConnectError(err) || attempt === maxAttempts) {
        throw err
      }
      const delay = Math.min(5_000, baseDelayMs * 2 ** (attempt - 1))
      await sleep(delay)
    }
  }
  throw lastErr
}

// 'global' (the default) is one lock for the whole database, which also keeps two releases
// of the control plane that disagree on the key from migrating at once during a blue-green
// switch. 'schema' locks only the schema being migrated: for callers that own a fresh schema,
// like the unit tests, which otherwise queue every migration in the run behind one lock.
// Such a schema has no other readers or writers, so its indexes are built without
// CONCURRENTLY: a concurrent build waits for every older transaction in the database, and
// two of them in different schemas can wait for each other until PostgreSQL calls it a deadlock.
async function lockKeyFor(client, lockScope) {
  if (lockScope !== 'schema') return MIGRATION_LOCK_KEY
  const res = await client.query('SELECT current_schema() AS schema')
  return `${MIGRATION_LOCK_KEY}:${res.rows?.[0]?.schema ?? ''}`
}

async function acquireAdvisoryLock(client, key, { timeoutMs = 30_000 } = {}) {
  const deadline = Date.now() + timeoutMs
  for (;;) {
    const res = await client.query('SELECT pg_try_advisory_lock(hashtext($1)) AS locked', [key])
    if (res.rows?.[0]?.locked) return true
    if (Date.now() >= deadline) {
      throw new Error('timed out waiting for PostgreSQL schema migration advisory lock')
    }
    await sleep(250)
  }
}

async function releaseAdvisoryLock(client, key) {
  try {
    await client.query('SELECT pg_advisory_unlock(hashtext($1))', [key])
  } catch {}
}

const CONCURRENT_CREATE_INDEX_RE =
  /^\s*CREATE\s+(?:UNIQUE\s+)?INDEX\s+CONCURRENTLY\s+(?:IF\s+NOT\s+EXISTS\s+)?(?:(?:"([^"]+)"|([a-zA-Z_][a-zA-Z0-9_$]*))\s*\.\s*)?(?:"([^"]+)"|([a-zA-Z_][a-zA-Z0-9_$]*))\s+ON\b/i

function stripLeadingSqlComments(stmt) {
  let s = String(stmt || '')
  for (;;) {
    s = s.replace(/^\s+/, '')
    if (s.startsWith('--')) {
      const nl = s.indexOf('\n')
      s = nl === -1 ? '' : s.slice(nl + 1)
      continue
    }
    if (s.startsWith('/*')) {
      const end = s.indexOf('*/', 2)
      s = end === -1 ? '' : s.slice(end + 2)
      continue
    }
    break
  }
  return s
}

function parseConcurrentCreateIndex(stmt) {
  const m = stripLeadingSqlComments(stmt).match(CONCURRENT_CREATE_INDEX_RE)
  if (!m) return null
  const schema = m[1] || (m[2] ? m[2].toLowerCase() : null)
  const name = m[3] || (m[4] ? m[4].toLowerCase() : null)
  if (!name) return null
  return { schema, name }
}

// The same CREATE INDEX built plainly. The keyword is removed from the statement itself,
// after its leading comments: a comment above it may say CONCURRENTLY too (024, 026 do).
function withoutConcurrently(stmt) {
  return stripLeadingSqlComments(stmt).replace(/^(\s*CREATE\s+(?:UNIQUE\s+)?INDEX\s+)CONCURRENTLY\s+/i, '$1')
}

function quotePgIdent(ident) {
  return `"${String(ident).replace(/"/g, '""')}"`
}

async function queryIndexValidity(client, { schema, name }) {
  const sql = schema
    ? `SELECT 1 AS pg_catalog_ok, (
         SELECT i.indisvalid
         FROM pg_class c
         JOIN pg_namespace n ON n.oid = c.relnamespace
         JOIN pg_index i ON i.indexrelid = c.oid
         WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('i', 'I')
         LIMIT 1
       ) AS indisvalid`
    : `SELECT 1 AS pg_catalog_ok, (
         SELECT i.indisvalid
         FROM pg_class c
         JOIN pg_namespace n ON n.oid = c.relnamespace
         JOIN pg_index i ON i.indexrelid = c.oid
         WHERE n.nspname = current_schema() AND c.relname = $1 AND c.relkind IN ('i', 'I')
         LIMIT 1
       ) AS indisvalid`
  const params = schema ? [schema, name] : [name]
  const res = await client.query(sql, params)
  const row = res?.rows?.[0]
  if (!row || row.pg_catalog_ok !== 1) return { supported: false, exists: false, valid: true }
  if (row.indisvalid == null) return { supported: true, exists: false, valid: false }
  return { supported: true, exists: true, valid: Boolean(row.indisvalid) }
}

// Same ledger mapping as vm2-store for the two branches that added 042.
const seatMigration = '042_scheduler_session_seats.sql'
const migrationVersion = (file) => file === seatMigration ? '042b' : file.split('_')[0]

export function listPgMigrationFiles(migrationsDir = PG_MIGRATIONS_DIR) {
  if (!fs.existsSync(migrationsDir)) return []
  const files = fs
    .readdirSync(migrationsDir)
    .filter((f) => /^\d+.*\.sql$/.test(f))
    .sort()
  const seenVersions = new Map()
  for (const file of files) {
    const version = migrationVersion(file)
    if (seenVersions.has(version)) {
      throw new Error(
        `duplicate pg migration version prefix "${version}" in ${migrationsDir}: ${seenVersions.get(version)} vs ${file}`,
      )
    }
    seenVersions.set(version, file)
  }
  return files
}

/**
 * Apply all pending PostgreSQL migrations in filename order.
 * Files ending with `_notx.sql` execute statement-by-statement outside a transaction
 * (required for `CREATE INDEX CONCURRENTLY`).
 */
export async function applyPgMigrations(
  pool,
  {
    migrationsDir = PG_MIGRATIONS_DIR,
    maxAttempts = 10,
    baseDelayMs = 300,
    lockTimeoutMs,
    maxLockRetries = DEFAULT_MAX_LOCK_RETRIES,
    lockRetryDelayMs = DEFAULT_LOCK_RETRY_DELAY_MS,
    lockScope = 'global',
  } = {},
) {
  const files = listPgMigrationFiles(migrationsDir)
  const effectiveLockTimeoutMs = resolveLockTimeoutMs(lockTimeoutMs)
  const effectiveMaxLockRetries = Math.max(0, Number.isFinite(maxLockRetries) ? Math.trunc(maxLockRetries) : 0)
  const client = await connectWithRetry(pool, { maxAttempts, baseDelayMs })
  let advisoryLocked = false
  let lockKey = MIGRATION_LOCK_KEY
  try {
    lockKey = await lockKeyFor(client, lockScope)
    advisoryLocked = await acquireAdvisoryLock(client, lockKey)
    await client.query(`
      CREATE TABLE IF NOT EXISTS schema_migrations (
        version TEXT PRIMARY KEY,
        name TEXT,
        checksum TEXT,
        applied_at TEXT
      )
    `)
    if (files.includes(seatMigration)) {
      await client.query("UPDATE schema_migrations SET version = '042b' WHERE version = '042' AND name = $1", [seatMigration])
    }
    const existingRes = await client.query('SELECT version, checksum FROM schema_migrations')
    const applied = new Map(existingRes.rows.map((r) => [String(r.version), String(r.checksum || '')]))

    const results = []
    for (const file of files) {
      const version = migrationVersion(file)
      const sql = fs.readFileSync(path.join(migrationsDir, file), 'utf8')
      const { canonical: checksum, variants } = migrationChecksums(sql)

      if (applied.has(version)) {
        const stored = applied.get(version)
        if (stored && !variants.has(stored)) {
          throw new Error(`pg migration checksum mismatch for ${file}: applied=${stored} current=${checksum}`)
        }
        if (stored !== checksum) {
          await client.query('UPDATE schema_migrations SET checksum = $1 WHERE version = $2', [checksum, version])
        }
        continue
      }

      const noTx = file.endsWith('_notx.sql')
      const appliedAt = new Date().toISOString()

      if (noTx) {
        const stmts = splitSqlStatements(sql)
        let timeoutDisabled = false
        let lockTimeoutSet = false
        try {
          await client.query('SET statement_timeout = 0')
          timeoutDisabled = true
        } catch {}
        if (effectiveLockTimeoutMs > 0) {
          try {
            await client.query(`SET lock_timeout = '${effectiveLockTimeoutMs}ms'`)
            lockTimeoutSet = true
          } catch {}
        }
        try {
          for (const stmt of stmts) {
            const idxTarget = parseConcurrentCreateIndex(stmt)
            let attempt = 0
            for (;;) {
              if (idxTarget) {
                const before = await queryIndexValidity(client, idxTarget)
                if (before.supported && before.exists && !before.valid) {
                  const qualified = idxTarget.schema
                    ? `${quotePgIdent(idxTarget.schema)}.${quotePgIdent(idxTarget.name)}`
                    : quotePgIdent(idxTarget.name)
                  await client.query(`DROP INDEX CONCURRENTLY IF EXISTS ${qualified}`)
                }
              }
              try {
                await client.query(idxTarget && lockScope === 'schema' ? withoutConcurrently(stmt) : stmt)
                break
              } catch (err) {
                if (effectiveLockTimeoutMs > 0 && isLockTimeoutError(err) && attempt < effectiveMaxLockRetries) {
                  attempt += 1
                  await sleep(Math.min(5_000, lockRetryDelayMs * 2 ** (attempt - 1)))
                  continue
                }
                throw new Error(`pg migration ${file} failed: ${err?.message || err}`)
              }
            }
            if (idxTarget) {
              const after = await queryIndexValidity(client, idxTarget)
              if (after.supported && (!after.exists || !after.valid)) {
                throw new Error(
                  `pg migration ${file} left concurrent index ${idxTarget.name} invalid (exists=${after.exists}, valid=${after.valid})`,
                )
              }
            }
          }
          await client.query(
            'INSERT INTO schema_migrations (version, name, checksum, applied_at) VALUES ($1, $2, $3, $4)',
            [version, file, checksum, appliedAt],
          )
        } finally {
          if (lockTimeoutSet) {
            await client.query('RESET lock_timeout').catch(() => {})
          }
          if (timeoutDisabled) {
            await client.query('RESET statement_timeout').catch(() => {})
          }
        }
      } else {
        let attempt = 0
        for (;;) {
          await client.query('BEGIN')
          try {
            if (effectiveLockTimeoutMs > 0) {
              await client.query(`SET LOCAL lock_timeout = '${effectiveLockTimeoutMs}ms'`)
            }
            await client.query(sql)
            await client.query(
              'INSERT INTO schema_migrations (version, name, checksum, applied_at) VALUES ($1, $2, $3, $4)',
              [version, file, checksum, appliedAt],
            )
            await client.query('COMMIT')
            break
          } catch (err) {
            try {
              await client.query('ROLLBACK')
            } catch {}
            if (effectiveLockTimeoutMs > 0 && isLockTimeoutError(err) && attempt < effectiveMaxLockRetries) {
              attempt += 1
              await sleep(Math.min(5_000, lockRetryDelayMs * 2 ** (attempt - 1)))
              continue
            }
            throw new Error(`pg migration ${file} failed: ${err?.message || err}`)
          }
        }
      }

      results.push(file)
    }

    return results
  } finally {
    if (advisoryLocked) {
      await releaseAdvisoryLock(client, lockKey)
    }
    client.release()
  }
}
