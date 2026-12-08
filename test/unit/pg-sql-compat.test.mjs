import test from 'node:test'
import assert from 'node:assert/strict'
import { ApiKeyCache, resolveApiKeyCacheLimits } from '../../src/lib/cache/api-key-cache.mjs'
import { MultiTierCacheClient } from '../../src/lib/cache/cache-client.mjs'
import { resolveCacheConfig, resolvePgConfig } from '../../src/lib/db/pg/config.mjs'
import {
  detectMutatedTables,
  isConstraintError,
  isUniqueConstraintError,
  sanitizePgParams,
  splitSqlStatements,
  translateSqliteToPg,
} from '../../src/lib/db/pg/sql-compat.mjs'
import { resolveReadPoolWorkers } from '../../src/lib/db/sqlite-pool.mjs'

test('translateSqliteToPg converts positional placeholders without touching quoted strings', () => {
  const { sql } = translateSqliteToPg("SELECT '?' AS q, id FROM users WHERE id = ? AND note <> 'a?b' AND status = ?")
  assert.equal(sql, "SELECT '?' AS q, id FROM users WHERE id = $1 AND note <> 'a?b' AND status = $2")
})

test('translateSqliteToPg rewrites INSERT OR IGNORE to ON CONFLICT DO NOTHING', () => {
  const { sql } = translateSqliteToPg('INSERT OR IGNORE INTO account_groups (account_id, group_id) VALUES (?, 1)')
  assert.equal(sql, 'INSERT INTO account_groups (account_id, group_id) VALUES ($1, 1) ON CONFLICT DO NOTHING')
})

test('translateSqliteToPg appends RETURNING id for serial PK tables on run()', () => {
  const { sql, hasReturningId } = translateSqliteToPg('INSERT INTO groups (name, description) VALUES (?, ?)', {
    returningId: true,
  })
  assert.equal(hasReturningId, true)
  assert.equal(sql, 'INSERT INTO groups (name, description) VALUES ($1, $2) RETURNING id')

  const nonSerial = translateSqliteToPg('INSERT INTO settings (key, value) VALUES (?, ?)', { returningId: true })
  assert.equal(nonSerial.hasReturningId, false)
  assert.equal(nonSerial.sql, 'INSERT INTO settings (key, value) VALUES ($1, $2)')
})

test('translateSqliteToPg rewrites IFNULL, json_each, 2-arg MAX/MIN, and preserves 1-arg aggregates', () => {
  const q1 = translateSqliteToPg(
    'SELECT IFNULL(a, 0), MAX(created_at), MAX(account_runtime.credential_generation, excluded.credential_generation), MIN(x, y) FROM t WHERE id IN (SELECT value FROM json_each(?))',
  )
  assert.match(q1.sql, /COALESCE\(a, 0\)/)
  assert.match(q1.sql, /MAX\(created_at\)/)
  assert.match(q1.sql, /GREATEST\(account_runtime\.credential_generation, excluded\.credential_generation\)/)
  assert.match(q1.sql, /LEAST\(x, y\)/)
  assert.match(q1.sql, /jsonb_array_elements_text\(\(\$1\)::jsonb\) AS _je\(value\)/)
})

test('translateSqliteToPg rewrites strftime and printf patterns used in usage-logs and statistics repos', () => {
  const h = translateSqliteToPg("SELECT strftime('%Y-%m-%dT%H:00', created_at) AS bucket FROM usage_logs")
  assert.equal(h.sql, "SELECT (substr(created_at, 1, 13) || ':00') AS bucket FROM usage_logs")

  const d8 = translateSqliteToPg("SELECT strftime('%Y-%m-%d', created_at, '+8 hours') AS day FROM usage_logs")
  assert.equal(
    d8.sql,
    "SELECT to_char((created_at)::timestamptz AT TIME ZONE 'Asia/Shanghai', 'YYYY-MM-DD') AS day FROM usage_logs",
  )

  const slot = translateSqliteToPg(
    "SELECT substr(created_at, 1, 14) || printf('%02d', (CAST(substr(created_at, 15, 2) AS INTEGER) / 15) * 15) AS slot FROM usage_logs",
  )
  assert.equal(
    slot.sql,
    "SELECT substr(created_at, 1, 14) || lpad(((CAST(substr(created_at, 15, 2) AS INTEGER) / 15) * 15)::text, 2, '0') AS slot FROM usage_logs",
  )
})

test('translateSqliteToPg rewrites COLLATE NOCASE, BEGIN IMMEDIATE, and SQLite metadata queries', () => {
  const nocase = translateSqliteToPg('SELECT * FROM users WHERE username = ? COLLATE NOCASE AND deleted_at IS NULL')
  assert.equal(nocase.sql, 'SELECT * FROM users WHERE LOWER(username) = LOWER($1) AND deleted_at IS NULL')

  assert.equal(translateSqliteToPg('BEGIN IMMEDIATE').sql, 'BEGIN')
  assert.equal(translateSqliteToPg('PRAGMA synchronous').special?.kind, 'static')
  assert.equal(translateSqliteToPg('PRAGMA wal_checkpoint(TRUNCATE)').special?.kind, 'noop')
  assert.match(translateSqliteToPg('PRAGMA table_info(api_keys)').sql, /information_schema\.columns/)
  assert.match(
    translateSqliteToPg("SELECT name FROM sqlite_master WHERE type = 'table'").sql,
    /information_schema\.tables/,
  )
})

test('sanitizePgParams strips NUL bytes and normalizes undefined/bigint', () => {
  assert.deepEqual(sanitizePgParams(['hello\u0000world', undefined, 42n, 0, null]), ['helloworld', null, '42', 0, null])
})

test('detectMutatedTables and error helpers identify mutations and constraint codes', () => {
  assert.deepEqual(detectMutatedTables('UPDATE api_keys SET status = $1; DELETE FROM sticky_sessions WHERE key = $2'), [
    'api_keys',
    'sticky_sessions',
  ])
  assert.equal(isUniqueConstraintError({ code: '23505', message: 'duplicate key' }), true)
  assert.equal(isUniqueConstraintError({ code: 'SQLITE_CONSTRAINT_UNIQUE' }), true)
  assert.equal(isConstraintError({ code: '23514' }), true)
  assert.equal(isUniqueConstraintError({ code: '42P01' }), false)
})

test('splitSqlStatements respects $$ dollar-quoted functions and string semicolons', () => {
  const stmts = splitSqlStatements(`
    CREATE FUNCTION f() RETURNS text AS $$ SELECT 'a;b'; $$ LANGUAGE SQL;
    INSERT INTO settings VALUES ('k', 'x;y');
  `)
  assert.equal(stmts.length, 2)
  assert.match(stmts[0], /SELECT 'a;b'/)
  assert.match(stmts[1], /'x;y'/)
})

test('P1-1: resolvePgConfig and resolveCacheConfig downsize defaults when KIN_GATEWAY_EMBEDDED=1 while preserving explicit overrides', () => {
  const url = 'postgresql://vm2api:pw@127.0.0.1:5432/vm2api'

  // Non-embedded defaults remain unchanged (total=25 -> async=19, sync=6; L1=8192).
  const standalonePg = resolvePgConfig({ connectionString: url, env: {} })
  assert.equal(standalonePg.max, 25)
  assert.equal(standalonePg.asyncPoolMax, 19)
  assert.equal(standalonePg.syncPoolMax, 6)
  assert.equal(resolveCacheConfig({}).l1MaxItems, 8_192)

  // Embedded defaults downsize PG pool to 8 (async=6, sync=2) and cache L1 to 1024.
  const embeddedPg = resolvePgConfig({ connectionString: url, env: { KIN_GATEWAY_EMBEDDED: '1' } })
  assert.equal(embeddedPg.max, 8)
  assert.equal(embeddedPg.asyncPoolMax, 6)
  assert.equal(embeddedPg.syncPoolMax, 2)
  assert.equal(resolveCacheConfig({ KIN_GATEWAY_EMBEDDED: '1' }).l1MaxItems, 1_024)

  // Explicit env / pgConfig overrides always win even when embedded.
  const envOverridePg = resolvePgConfig({
    connectionString: url,
    env: { KIN_GATEWAY_EMBEDDED: '1', VM2API_DB_MAX_OPEN_CONNS: '18' },
  })
  assert.equal(envOverridePg.max, 18)
  assert.equal(envOverridePg.syncPoolMax, 6)
  assert.equal(envOverridePg.asyncPoolMax, 12)

  const explicitArgPg = resolvePgConfig({
    connectionString: url,
    pgConfig: { max: 12 },
    env: { KIN_GATEWAY_EMBEDDED: '1', DATABASE_MAX_OPEN_CONNS: '20' },
  })
  assert.equal(explicitArgPg.max, 12)
  assert.equal(explicitArgPg.syncPoolMax, 4)
  assert.equal(explicitArgPg.asyncPoolMax, 8)

  assert.equal(resolveCacheConfig({ KIN_GATEWAY_EMBEDDED: '1', VM2API_CACHE_L1_MAX_ITEMS: '4096' }).l1MaxItems, 4_096)
})

test('P1-1: resolveReadPoolWorkers defaults to 1 when KIN_GATEWAY_EMBEDDED=1 and honors explicit env overrides', () => {
  assert.equal(resolveReadPoolWorkers({ env: {}, parallelism: 8 }), 4)
  assert.equal(resolveReadPoolWorkers({ env: {}, parallelism: 3 }), 2)
  assert.equal(resolveReadPoolWorkers({ env: { KIN_GATEWAY_EMBEDDED: '1' }, parallelism: 8 }), 1)
  assert.equal(
    resolveReadPoolWorkers({ env: { KIN_GATEWAY_EMBEDDED: '1', VM2API_PG_READ_WORKERS: '3' }, parallelism: 8 }),
    3,
  )
  assert.equal(
    resolveReadPoolWorkers({ env: { KIN_GATEWAY_EMBEDDED: '1', VM2API_DB_READ_WORKERS: '2' }, parallelism: 8 }),
    2,
  )
})

test('P1-1: ApiKeyCache downsizes L1 and negative cache defaults under KIN_GATEWAY_EMBEDDED=1 with override support', async () => {
  assert.deepEqual(resolveApiKeyCacheLimits({ env: {} }), { l1MaxItems: 8_192, negMaxItems: 4_096 })
  assert.deepEqual(resolveApiKeyCacheLimits({ env: { KIN_GATEWAY_EMBEDDED: '1' } }), {
    l1MaxItems: 1_024,
    negMaxItems: 256,
  })
  assert.deepEqual(
    resolveApiKeyCacheLimits({
      env: {
        KIN_GATEWAY_EMBEDDED: '1',
        VM2API_CACHE_L1_MAX_ITEMS: '2048',
        VM2API_APIKEY_NEG_CACHE_MAX_ITEMS: '512',
      },
    }),
    { l1MaxItems: 2_048, negMaxItems: 512 },
  )

  const embeddedClient = new MultiTierCacheClient({
    redisConfig: null,
    cacheConfig: resolveCacheConfig({ KIN_GATEWAY_EMBEDDED: '1' }),
  })
  const embeddedKeyCache = new ApiKeyCache(embeddedClient, { env: { KIN_GATEWAY_EMBEDDED: '1' } })
  const explicitKeyCache = new ApiKeyCache(embeddedClient, {
    env: { KIN_GATEWAY_EMBEDDED: '1' },
    negMaxItems: 600,
  })
  try {
    assert.equal(embeddedClient.l1.maxItems, 1_024)
    assert.equal(embeddedKeyCache.negCache.maxItems, 256)
    assert.equal(explicitKeyCache.negCache.maxItems, 600)
  } finally {
    await embeddedClient.close()
  }
})

test('detectMutatedTables and splitSqlStatements parse PG comments, quoted identifiers, dollar-quote tags with digits, and DML clauses accurately', () => {
  // 1. Line comments and nested block comments containing DML keywords must be ignored.
  assert.deepEqual(detectMutatedTables('SELECT 1 -- UPDATE api_keys SET status = 0\nFROM settings'), [])
  assert.deepEqual(
    detectMutatedTables('/* outer /* nested DELETE FROM vms */ UPDATE users SET role = 1 */ SELECT id FROM users'),
    [],
  )

  // 2. Single-quoted, E-escaped, $$ and digit-bearing $tag1$ dollar-quoted strings must be ignored.
  assert.deepEqual(
    detectMutatedTables("SELECT 'DELETE FROM api_keys', E'it\\'s UPDATE vms SET status = 1' FROM settings"),
    [],
  )
  assert.deepEqual(
    detectMutatedTables(
      'SELECT $$INSERT INTO users VALUES (1)$$, $tag1$ DELETE FROM api_keys; UPDATE vms SET status = 0 $tag1$',
    ),
    [],
  )

  // 3. Double-quoted column/alias/table identifiers containing DML words must never act as DML keywords.
  assert.deepEqual(
    detectMutatedTables('SELECT "delete from api_keys", id AS "update vms" FROM "insert into settings"'),
    [],
  )

  // 4. Read-only row locking (`FOR UPDATE`, `FOR NO KEY UPDATE`, `SKIP LOCKED`, `NOWAIT`) and PRAGMA TRUNCATE are not mutations.
  assert.deepEqual(detectMutatedTables('SELECT * FROM api_keys WHERE id = $1 FOR UPDATE SKIP LOCKED'), [])
  assert.deepEqual(detectMutatedTables('SELECT * FROM vms WHERE id = $1 FOR NO KEY UPDATE NOWAIT'), [])
  assert.deepEqual(detectMutatedTables('SELECT * FROM api_keys FOR UPDATE OF api_keys'), [])
  assert.deepEqual(detectMutatedTables('PRAGMA wal_checkpoint(TRUNCATE)'), [])

  // 5. UPSERT `ON CONFLICT ... DO UPDATE SET` must NOT emit bogus table `set`, while recording quoted/schema-qualified targets.
  assert.deepEqual(
    detectMutatedTables(
      'INSERT INTO "public"."Api_Keys" (id, status) VALUES ($1, $2) ON CONFLICT (id) DO UPDATE SET status = EXCLUDED.status',
    ),
    ['api_keys'],
  )

  // 6. `ONLY`, schema qualification, CTE data-modifying subqueries, and `TRUNCATE` lists resolve real table names.
  assert.deepEqual(detectMutatedTables('UPDATE ONLY public."Vms" SET status = $1 WHERE id = $2'), ['vms'])
  assert.deepEqual(detectMutatedTables('DELETE FROM ONLY public.sticky_sessions WHERE key = $1'), ['sticky_sessions'])
  assert.deepEqual(detectMutatedTables('TRUNCATE TABLE ONLY vms, "public"."api_keys" RESTART IDENTITY'), [
    'vms',
    'api_keys',
  ])
  assert.deepEqual(
    detectMutatedTables(
      'WITH purged AS (DELETE FROM sticky_sessions WHERE expires_at < $1 RETURNING key) INSERT OR IGNORE INTO settings (key, value) VALUES ($2, $3)',
    ),
    ['sticky_sessions', 'settings'],
  )

  // 7. splitSqlStatements preserves semicolons inside digit-bearing $fn_v2$ dollar quotes, nested comments, and E'...' strings.
  const stmts = splitSqlStatements(`
    CREATE FUNCTION f_v2() RETURNS text AS $fn_v2$ BEGIN PERFORM 1; RETURN 'ok;still_body'; END; $fn_v2$ LANGUAGE plpgsql;
    /* outer /* nested ; */ ; */ INSERT INTO settings (key, value) VALUES ('k', E'a\\';b');
  `)
  assert.equal(stmts.length, 2)
  assert.match(stmts[0], /\$fn_v2\$/)
  assert.match(stmts[1], /INSERT INTO settings/)
})
