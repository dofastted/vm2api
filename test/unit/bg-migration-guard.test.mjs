import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import {
  checkAdditive,
  classifyStatement,
  resolveEngine,
  splitStatements,
} from '../../deploy/bluegreen/migration-guard.mjs'

// Releases up to v2.0.251 ship no `kin-gateway migration-guard`; bg-deploy.sh pipes this script to node for them.
const PG_MIG_DIR = path.resolve(import.meta.dirname, '../../migrations')

const pgFiles = (name, sql) => ({ engine: 'postgres', files: [{ name, sql }] })

test('checkAdditive rejects non-postgres engines (including sqlite) fail-closed', () => {
  for (const eng of ['sqlite', 'mysql', '', null]) {
    const v = checkAdditive({
      engine: eng,
      files: [{ name: '026_add.sql', sql: 'ALTER TABLE api_keys ADD COLUMN note TEXT;' }],
      rowCount: () => 0,
    })
    assert.equal(v.additive, false, `engine=${String(eng)}`)
    assert.match(v.reasons[0], /unsupported database engine/)
  }
})

test('an index on an existing table above the row limit needs a restart', () => {
  const v = checkAdditive({
    ...pgFiles('026_x.sql', 'CREATE INDEX IF NOT EXISTS idx_logs_x ON request_attempts(model);'),
    rowCount: (_t, limit) => limit + 1,
    indexMaxRows: 1000,
  })
  assert.equal(v.additive, false)
  assert.match(v.reasons[0], /request_attempts with more than 1000 rows/)
  assert.match(v.reasons[0], /CREATE INDEX CONCURRENTLY/)
})

test('indexes on tables created in the same batch skip the row count when table does not exist', () => {
  let counted = 0
  const v = checkAdditive({
    engine: 'postgres',
    files: [
      { name: '026_a.sql', sql: 'CREATE TABLE IF NOT EXISTS "Foo" (id TEXT PRIMARY KEY, n INTEGER);' },
      { name: '027_b.sql', sql: 'CREATE UNIQUE INDEX IF NOT EXISTS idx_foo_n ON foo (n);' },
    ],
    tableExists: () => false,
    rowCount: () => {
      counted++
      return Infinity
    },
  })
  assert.equal(v.additive, true, JSON.stringify(v.reasons))
  assert.equal(counted, 0)
})

test('CREATE TABLE IF NOT EXISTS on an existing table cannot bypass UNIQUE INDEX or rowCount checks', () => {
  const uniqueBypass = [
    { name: '026_a.sql', sql: 'CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY);' },
    { name: '027_b.sql', sql: 'CREATE UNIQUE INDEX IF NOT EXISTS idx_k ON api_keys (id);' },
  ]
  // 默认 tableExists 应为 fail-closed（视为已存在）
  const def = checkAdditive({ engine: 'postgres', files: uniqueBypass, rowCount: () => 0 })
  assert.equal(def.additive, false)
  assert.match(def.reasons[0], /UNIQUE INDEX on existing table api_keys/)

  // 已有表建普通索引不能跳过行数检查
  const largeBypass = checkAdditive({
    engine: 'postgres',
    files: [
      {
        name: '026_a.sql',
        sql: 'CREATE TABLE IF NOT EXISTS api_keys (id TEXT); CREATE INDEX idx_k ON api_keys(id);',
      },
    ],
    tableExists: (t) => t === 'api_keys',
    rowCount: (_t, limit) => limit + 1,
    indexMaxRows: 100,
  })
  assert.equal(largeBypass.additive, false)
  assert.match(largeBypass.reasons[0], /api_keys with more than 100 rows/)
})

test('ADD COLUMN with CHECK is unsafe on existing tables while CHECK inside CREATE TABLE is allowed', () => {
  const alterSql = "ALTER TABLE api_endpoints ADD COLUMN mode TEXT NOT NULL DEFAULT 'a' CHECK (mode IN ('a', 'b'));"
  const v = checkAdditive({ ...pgFiles('026_x.sql', alterSql), rowCount: () => 0 })
  assert.equal(v.additive, false)
  assert.match(v.reasons[0], /ADD COLUMN with CHECK/)

  const createSql =
    "CREATE TABLE IF NOT EXISTS new_endpoints (id TEXT PRIMARY KEY, mode TEXT NOT NULL DEFAULT 'a' CHECK (mode IN ('a', 'b')));"
  const ok = checkAdditive({ ...pgFiles('026_new.sql', createSql), tableExists: () => false })
  assert.equal(ok.additive, true, JSON.stringify(ok.reasons))
})

test('a unique index on an existing table needs a restart even when small', () => {
  const v = checkAdditive({ ...pgFiles('026_x.sql', 'CREATE UNIQUE INDEX i ON api_keys(name);'), rowCount: () => 1 })
  assert.equal(v.additive, false)
})

for (const [label, sql] of [
  ['DROP COLUMN', 'ALTER TABLE api_keys DROP COLUMN owner_id;'],
  ['RENAME COLUMN', 'ALTER TABLE api_keys RENAME COLUMN owner_id TO owner;'],
  ['RENAME TABLE', 'ALTER TABLE api_keys RENAME TO keys;'],
  ['DROP TABLE', 'DROP TABLE IF EXISTS old_stuff;'],
  ['backfill UPDATE', "ALTER TABLE vms ADD COLUMN tier TEXT; UPDATE vms SET tier = 'a';"],
  ['seed INSERT', "INSERT INTO settings (k, v) VALUES ('a', 'b');"],
  ['NOT NULL without DEFAULT', 'ALTER TABLE vms ADD COLUMN tier TEXT NOT NULL;'],
  ['NOT NULL DEFAULT NULL', 'ALTER TABLE vms ADD COLUMN tier TEXT NOT NULL DEFAULT NULL;'],
  ['DEFAULT NULL NOT NULL', 'ALTER TABLE vms ADD COLUMN tier TEXT DEFAULT NULL NOT NULL;'],
  ['expression DEFAULT', "ALTER TABLE vms ADD COLUMN at TEXT DEFAULT (datetime('now'));"],
  ['CURRENT_TIMESTAMP DEFAULT', 'ALTER TABLE vms ADD COLUMN at TEXT DEFAULT CURRENT_TIMESTAMP;'],
  ['ADD COLUMN with CHECK', "ALTER TABLE vms ADD COLUMN mode TEXT DEFAULT 'a' CHECK (mode IN ('a', 'b'));"],
  [
    'CHECK followed by another constraint',
    'ALTER TABLE vms ADD COLUMN n INTEGER DEFAULT 0 CHECK (n >= 0) REFERENCES p(id);',
  ],
  ['REFERENCES column', 'ALTER TABLE vms ADD COLUMN pool_id TEXT REFERENCES pools(id);'],
  ['generated column', 'ALTER TABLE vms ADD COLUMN n2 INTEGER GENERATED ALWAYS AS (n * 2) STORED;'],
  ['table rebuild', 'CREATE TABLE vms_new (id TEXT); INSERT INTO vms_new SELECT id FROM vms; DROP TABLE vms;'],
  ['CREATE TABLE AS SELECT', 'CREATE TABLE copy AS SELECT * FROM vms;'],
  ['trigger', 'CREATE TRIGGER t AFTER INSERT ON vms EXECUTE FUNCTION f();'],
  ['view', 'CREATE VIEW v AS SELECT 1;'],
  ['PRAGMA', 'PRAGMA foreign_keys = OFF;'],
]) {
  test(`${label} needs a restart`, () => {
    const v = checkAdditive({ ...pgFiles('026_x.sql', sql), rowCount: () => 0 })
    assert.equal(v.additive, false, label)
  })
}

test('literal defaults, quoted identifiers and comments are accepted', () => {
  const sql = `
    -- comment; with a semicolon
    /* block; comment */
    ALTER TABLE "api_keys" ADD COLUMN "label" TEXT NOT NULL DEFAULT 'a;b';
    ALTER TABLE api_keys ADD retries INTEGER NOT NULL DEFAULT -1;
    ALTER TABLE api_keys ADD COLUMN ratio DOUBLE PRECISION DEFAULT 0.5;
    ALTER TABLE api_keys ADD COLUMN note TEXT DEFAULT NULL;
    ALTER TABLE api_keys ADD COLUMN literal_null TEXT NOT NULL DEFAULT 'NULL';
    ALTER TABLE api_keys ADD COLUMN literal_check TEXT NOT NULL DEFAULT 'CHECK';
    ALTER TABLE api_keys ADD COLUMN flag BOOLEAN DEFAULT FALSE;
    ALTER TABLE api_keys ADD COLUMN name VARCHAR(64);
  `
  assert.equal(splitStatements(sql).length, 8)
  const v = checkAdditive({ ...pgFiles('026_x.sql', sql), rowCount: () => 0 })
  assert.equal(v.additive, true, JSON.stringify(v.reasons))
})

test('checkAdditive rejects invalid indexMaxRows', () => {
  assert.throws(
    () => checkAdditive({ ...pgFiles('026_x.sql', 'CREATE INDEX i ON api_keys(id);'), indexMaxRows: -2 }),
    RangeError,
  )
  assert.throws(
    () => checkAdditive({ ...pgFiles('026_x.sql', 'CREATE INDEX i ON api_keys(id);'), indexMaxRows: 1.5 }),
    RangeError,
  )
})

test('postgres additive classifier allows safe DDL and CONCURRENTLY *_notx indexes while blocking locking/destructive DDL', () => {
  // 1. CREATE TABLE + literal DEFAULT (including ::jsonb cast) ADD COLUMN allowed
  const ok = checkAdditive({
    engine: 'postgres',
    files: [
      {
        name: '026_add.sql',
        sql: `
          CREATE TABLE IF NOT EXISTS pg_new_tbl (id TEXT PRIMARY KEY);
          CREATE UNIQUE INDEX IF NOT EXISTS idx_pg_new_tbl_id ON pg_new_tbl (id);
          ALTER TABLE api_keys ADD COLUMN IF NOT EXISTS meta JSONB NOT NULL DEFAULT '{}'::jsonb;
        `,
      },
      {
        name: '027_idx_notx.sql',
        sql: 'CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_usage_logs_fast ON usage_logs (created_at);',
      },
    ],
    tableExists: (t) => t !== 'pg_new_tbl',
    rowCount: () => 50_000_000,
  })
  assert.equal(ok.additive, true, JSON.stringify(ok.reasons))

  // 2. CONCURRENTLY inside a transactional file (not *_notx.sql) must be rejected
  const badTxConcurrent = checkAdditive({
    engine: 'postgres',
    files: [{ name: '027_idx.sql', sql: 'CREATE INDEX CONCURRENTLY idx_a ON api_keys (id);' }],
    rowCount: () => 1,
  })
  assert.equal(badTxConcurrent.additive, false)
  assert.match(badTxConcurrent.reasons[0], /\*_notx\.sql/)

  // 3. UNIQUE INDEX CONCURRENTLY on existing table must be rejected
  const badUniqueConcurrent = checkAdditive({
    engine: 'postgres',
    files: [{ name: '027_u_notx.sql', sql: 'CREATE UNIQUE INDEX CONCURRENTLY idx_u ON api_keys (name);' }],
    tableExists: () => true,
    rowCount: () => 1,
  })
  assert.equal(badUniqueConcurrent.additive, false)
  assert.match(badUniqueConcurrent.reasons[0], /UNIQUE INDEX on existing table/)

  // 4. Non-concurrent INDEX on large existing PG table must be rejected with hint
  const badLargeIdx = checkAdditive({
    engine: 'postgres',
    files: [{ name: '027_big.sql', sql: 'CREATE INDEX idx_big ON usage_logs (created_at);' }],
    tableExists: () => true,
    rowCount: (_t, limit) => limit + 1,
    indexMaxRows: 1000,
  })
  assert.equal(badLargeIdx.additive, false)
  assert.match(badLargeIdx.reasons[0], /CREATE INDEX CONCURRENTLY/)

  // 5. Volatile DEFAULT now() and multi-action ALTER TABLE must be rejected
  for (const [label, sql] of [
    ['volatile now()', 'ALTER TABLE api_keys ADD COLUMN ts TIMESTAMPTZ NOT NULL DEFAULT now();'],
    ['multi-action ALTER', "ALTER TABLE api_keys ADD COLUMN a TEXT DEFAULT 'x', DROP COLUMN name;"],
    ['DO dollar-quote block', "DO $$ BEGIN UPDATE api_keys SET name = 'x'; END $$;"],
  ]) {
    const v = checkAdditive({ engine: 'postgres', files: [{ name: '027_bad.sql', sql }], rowCount: () => 0 })
    assert.equal(v.additive, false, label)
  }
})

test('every shipped PostgreSQL migration classifies without throwing', () => {
  const files = fs.readdirSync(PG_MIG_DIR).filter((f) => /^\d+.*\.sql$/.test(f))
  assert.ok(files.length > 10)
  for (const f of files) {
    for (const stmt of splitStatements(fs.readFileSync(path.join(PG_MIG_DIR, f), 'utf8'))) {
      const c = classifyStatement(stmt)
      assert.ok(['create_table', 'add_column', 'create_index', 'unsafe'].includes(c.kind), `${f}: ${stmt}`)
    }
  }
})

test('027_dashboard_cost_breakdown_and_account_rollup.sql is strictly blue-green additive at 5M rows', () => {
  const migName = '027_dashboard_cost_breakdown_and_account_rollup.sql'
  const sql = fs.readFileSync(path.join(PG_MIG_DIR, migName), 'utf8')
  const stmts = splitStatements(sql)
  assert.equal(stmts.length, 10, '8 single-action ADD COLUMN + 1 CREATE TABLE + 1 CREATE INDEX')
  for (const s of stmts) {
    assert.doesNotMatch(s, /^\s*(UPDATE|INSERT|DELETE|DROP|DO)\b/i, `disallowed DML/DDL: ${s}`)
    assert.doesNotMatch(s, /^ALTER TABLE\s+IF EXISTS\b/i, `table IF EXISTS disallowed: ${s}`)
  }
  const verdict = checkAdditive({
    engine: 'postgres',
    files: [{ name: migName, sql }],
    tableExists: (t) => t !== 'usage_dashboard_hourly_accounts',
    rowCount: () => 5_000_000,
    indexMaxRows: 100_000,
  })
  assert.equal(verdict.additive, true, JSON.stringify(verdict.reasons))
  assert.deepEqual(verdict.reasons, [])
})

test('030_cluster_node_creator.sql adds three nullable creator columns and is blue-green additive (no CHECK)', () => {
  const name = '030_cluster_node_creator.sql'
  const sql = fs.readFileSync(path.join(PG_MIG_DIR, name), 'utf8')
  const stmts = splitStatements(sql)
  assert.equal(stmts.length, 3, 'expected one ADD COLUMN per creator column')
  assert.doesNotMatch(sql, /\b(?:UPDATE|INSERT|DELETE|DROP|TRUNCATE)\b/i)
  for (const col of ['created_by_user_id', 'created_by_username', 'created_by_source']) {
    assert.match(sql, new RegExp(`ADD COLUMN IF NOT EXISTS ${col} TEXT;`), `missing nullable column ${col}`)
  }
  // The guard classifies ADD COLUMN ... CHECK as non-additive (bg-deploy.sh would need --restart).
  assert.doesNotMatch(stmts.join('\n'), /\bCHECK\b/i)
  const verdict = checkAdditive({
    engine: 'postgres',
    files: [{ name, sql }],
    tableExists: () => true,
    rowCount: () => 5_000_000,
    indexMaxRows: 0,
  })
  assert.equal(verdict.additive, true, JSON.stringify(verdict.reasons))
  assert.deepEqual(verdict.reasons, [])
})

test('028_panel_sessions.sql is strictly blue-green additive at 5M rows with no DML', () => {
  const name = '028_panel_sessions.sql'
  const sql = fs.readFileSync(path.join(PG_MIG_DIR, name), 'utf8')
  const stmts = splitStatements(sql)
  assert.equal(stmts.length, 3, 'expected CREATE TABLE + 2 CREATE INDEX statements')
  assert.doesNotMatch(sql, /\b(?:UPDATE|INSERT|DELETE|DROP|TRUNCATE)\b/i)
  for (const col of [
    'token_hash',
    'username',
    'role',
    'user_id',
    'buyer_json',
    'expires_at',
    'created_at',
    'updated_at',
  ]) {
    assert.match(sql, new RegExp(`\\b${col}\\b`), `missing column ${col}`)
  }
  const verdict = checkAdditive({
    engine: 'postgres',
    files: [{ name, sql }],
    tableExists: (t) => t !== 'panel_sessions',
    rowCount: () => 5_000_000,
    indexMaxRows: 0,
  })
  assert.equal(verdict.additive, true, JSON.stringify(verdict.reasons))
  assert.deepEqual(verdict.reasons, [])
})

// The pipe-to-node path reads the driver rule from the config module of the image it runs in.
test('resolveEngine asks the image config module and fails closed without one', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'bg-mig-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  await assert.rejects(() => resolveEngine(root, {}), /postgres config module not found/)

  const pgDir = path.join(root, 'src/lib/db/pg')
  fs.mkdirSync(pgDir, { recursive: true })
  fs.writeFileSync(path.join(pgDir, 'config.mjs'), 'export const resolveDbDriver = ({ env }) => env.VM2API_DB_DRIVER\n')
  assert.equal(await resolveEngine(root, { VM2API_DB_DRIVER: 'postgres' }), 'postgres')
})
