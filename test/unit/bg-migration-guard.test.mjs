import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import pg from 'pg'
import {
  checkAdditive,
  classifyStatement,
  resolveEngine,
  splitStatements,
} from '../../deploy/bluegreen/migration-guard.mjs'
import { getTestPgUrl, withPgTestSchema } from '../lib/pg-test-db.mjs'

const PG_URL = getTestPgUrl()

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')
const GUARD = path.join(ROOT, 'deploy/bluegreen/migration-guard.mjs')
const BG_DEPLOY = path.join(ROOT, 'deploy/bluegreen/bg-deploy.sh')
const PG_CONFIG = path.join(ROOT, 'src/lib/db/pg/config.mjs')
const SQLITE_DIR = path.join(ROOT, 'src/lib/db/migrations')

const sqlite = (name, sql) => ({ engine: 'sqlite', files: [{ name, sql }] })

test('068 multi-tier key permissions is additive on a small database', () => {
  const sql = fs.readFileSync(path.join(SQLITE_DIR, '068_multi_tier_key_permissions.sql'), 'utf8')
  const v = checkAdditive({ ...sqlite('068_multi_tier_key_permissions.sql', sql), rowCount: () => 5 })
  assert.equal(v.additive, true, JSON.stringify(v.reasons))
})

test('069 log error details and hop correlation is additive even on a huge database (#1845)', () => {
  const sql = fs.readFileSync(path.join(SQLITE_DIR, '069_log_error_details_and_hop_correlation.sql'), 'utf8')
  const v = checkAdditive({
    ...sqlite('069_log_error_details_and_hop_correlation.sql', sql),
    rowCount: () => 10_000_000,
  })
  assert.equal(v.additive, true, JSON.stringify(v.reasons))
})

test('070 usage_logs advisor billing is additive even on a huge database', () => {
  const sql = fs.readFileSync(path.join(SQLITE_DIR, '070_usage_logs_advisor_billing.sql'), 'utf8')
  const v = checkAdditive({
    ...sqlite('070_usage_logs_advisor_billing.sql', sql),
    rowCount: () => 10_000_000,
  })
  assert.equal(v.additive, true, JSON.stringify(v.reasons))
})

test('an index on an existing table above the row limit needs a restart', () => {
  const v = checkAdditive({
    ...sqlite('100_x.sql', 'CREATE INDEX IF NOT EXISTS idx_logs_x ON request_attempts(model);'),
    rowCount: (_t, limit) => limit + 1,
    indexMaxRows: 1000,
  })
  assert.equal(v.additive, false)
  assert.match(v.reasons[0], /request_attempts with more than 1000 rows/)
})

test('indexes on tables created in the same batch skip the row count when table does not exist', () => {
  let counted = 0
  const v = checkAdditive({
    engine: 'sqlite',
    files: [
      { name: '100_a.sql', sql: 'CREATE TABLE IF NOT EXISTS "Foo" (id TEXT PRIMARY KEY, n INTEGER);' },
      { name: '101_b.sql', sql: 'CREATE UNIQUE INDEX IF NOT EXISTS idx_foo_n ON foo (n);' },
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
    { name: '100_a.sql', sql: 'CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY);' },
    { name: '101_b.sql', sql: 'CREATE UNIQUE INDEX IF NOT EXISTS idx_k ON api_keys (id);' },
  ]
  // 默认 tableExists 应为 fail-closed（视为已存在）
  const def = checkAdditive({ engine: 'sqlite', files: uniqueBypass, rowCount: () => 0 })
  assert.equal(def.additive, false)
  assert.match(def.reasons[0], /UNIQUE INDEX on existing table api_keys/)

  // 已有表建普通索引不能跳过行数检查
  const largeBypass = checkAdditive({
    engine: 'sqlite',
    files: [
      {
        name: '100_a.sql',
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
  const v = checkAdditive({ ...sqlite('100_x.sql', alterSql), rowCount: () => 0 })
  assert.equal(v.additive, false)
  assert.match(v.reasons[0], /ADD COLUMN with CHECK/)

  const createSql =
    "CREATE TABLE IF NOT EXISTS new_endpoints (id TEXT PRIMARY KEY, mode TEXT NOT NULL DEFAULT 'a' CHECK (mode IN ('a', 'b')));"
  const ok = checkAdditive({ ...sqlite('100_new.sql', createSql), tableExists: () => false })
  assert.equal(ok.additive, true, JSON.stringify(ok.reasons))
})

test('a unique index on an existing table needs a restart even when small', () => {
  const v = checkAdditive({ ...sqlite('100_x.sql', 'CREATE UNIQUE INDEX i ON api_keys(name);'), rowCount: () => 1 })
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
  ['generated column', 'ALTER TABLE vms ADD COLUMN n2 INTEGER GENERATED ALWAYS AS (n * 2) VIRTUAL;'],
  ['table rebuild', 'CREATE TABLE vms_new (id TEXT); INSERT INTO vms_new SELECT id FROM vms; DROP TABLE vms;'],
  ['CREATE TABLE AS SELECT', 'CREATE TABLE copy AS SELECT * FROM vms;'],
  ['trigger', 'CREATE TRIGGER t AFTER INSERT ON vms BEGIN UPDATE vms SET n = 1; END;'],
  ['view', 'CREATE VIEW v AS SELECT 1;'],
  ['PRAGMA', 'PRAGMA foreign_keys = OFF;'],
]) {
  test(`${label} needs a restart`, () => {
    const v = checkAdditive({ ...sqlite('100_x.sql', sql), rowCount: () => 0 })
    assert.equal(v.additive, false, label)
  })
}

test('literal defaults, quoted identifiers and comments are accepted', () => {
  const sql = `
    -- comment; with a semicolon
    /* block; comment */
    ALTER TABLE "api_keys" ADD COLUMN "label" TEXT NOT NULL DEFAULT 'a;b';
    ALTER TABLE api_keys ADD retries INTEGER NOT NULL DEFAULT -1;
    ALTER TABLE api_keys ADD COLUMN ratio REAL DEFAULT 0.5;
    ALTER TABLE api_keys ADD COLUMN note TEXT DEFAULT NULL;
    ALTER TABLE api_keys ADD COLUMN literal_null TEXT NOT NULL DEFAULT 'NULL';
    ALTER TABLE api_keys ADD COLUMN literal_check TEXT NOT NULL DEFAULT 'CHECK';
    ALTER TABLE api_keys ADD COLUMN flag INTEGER DEFAULT FALSE;
    ALTER TABLE api_keys ADD COLUMN name VARCHAR(64);
  `
  assert.equal(splitStatements(sql).length, 8)
  const v = checkAdditive({ ...sqlite('100_x.sql', sql), rowCount: () => 0 })
  assert.equal(v.additive, true, JSON.stringify(v.reasons))
})

test('checkAdditive rejects invalid indexMaxRows', () => {
  assert.throws(
    () => checkAdditive({ ...sqlite('100_x.sql', 'CREATE INDEX i ON api_keys(id);'), indexMaxRows: -2 }),
    RangeError,
  )
  assert.throws(
    () => checkAdditive({ ...sqlite('100_x.sql', 'CREATE INDEX i ON api_keys(id);'), indexMaxRows: 1.5 }),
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

  // 6. SQLite must reject CREATE INDEX CONCURRENTLY
  const badSqliteConcurrent = checkAdditive({
    engine: 'sqlite',
    files: [{ name: '100_c_notx.sql', sql: 'CREATE INDEX CONCURRENTLY idx_c ON api_keys (id);' }],
    rowCount: () => 0,
  })
  assert.equal(badSqliteConcurrent.additive, false)
})

test('CLI inspects live PostgreSQL 18 pg-migrations without touching SQLite', { skip: !PG_URL }, async (t) => {
  await withPgTestSchema(
    async (schemaUrl) => {
      const client = new pg.Client({ connectionString: schemaUrl })
      await client.connect()
      try {
        await client.query('CREATE TABLE api_keys (id TEXT PRIMARY KEY)')
        for (let i = 0; i < 15; i += 1) {
          await client.query('INSERT INTO api_keys (id) VALUES ($1)', [`k${i}`])
        }
      } finally {
        await client.end()
      }

      const root = fixtureRoot(t, {}, { withDb: false, pgConfig: 'real', envFile: 'VM2API_DB_DRIVER=postgres\n' })
      const pgMigDir = path.join(root, 'src/lib/db/pg/pg-migrations')
      fs.mkdirSync(pgMigDir, { recursive: true })
      fs.writeFileSync(
        path.join(pgMigDir, '026_add.sql'),
        "ALTER TABLE api_keys ADD COLUMN IF NOT EXISTS note TEXT NOT NULL DEFAULT '';\nCREATE INDEX idx_k_note ON api_keys (note);\n",
      )
      fs.writeFileSync(
        path.join(pgMigDir, '027_conc_notx.sql'),
        'CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_k_note2 ON api_keys (note);\n',
      )

      const okSmall = runCli(root, ['026_add.sql'], {
        VM2API_DB_DRIVER: 'postgres',
        DATABASE_URL: schemaUrl,
        BG_MIGRATION_INDEX_MAX_ROWS: '50',
      })
      assert.equal(okSmall.status, 0, okSmall.stdout + okSmall.stderr)
      assert.equal(JSON.parse(okSmall.stdout).engine, 'postgres')
      assert.equal(JSON.parse(okSmall.stdout).additive, true)

      const blockLarge = runCli(root, ['026_add.sql'], {
        VM2API_DB_DRIVER: 'postgres',
        DATABASE_URL: schemaUrl,
        BG_MIGRATION_INDEX_MAX_ROWS: '5',
      })
      assert.equal(blockLarge.status, 3, blockLarge.stdout + blockLarge.stderr)
      assert.match(JSON.parse(blockLarge.stdout).reasons[0], /CREATE INDEX CONCURRENTLY/)

      const okConc = runCli(root, ['027_conc_notx.sql'], {
        VM2API_DB_DRIVER: 'postgres',
        DATABASE_URL: schemaUrl,
        BG_MIGRATION_INDEX_MAX_ROWS: '0',
      })
      assert.equal(okConc.status, 0, okConc.stdout + okConc.stderr)
      assert.equal(JSON.parse(okConc.stdout).additive, true)
    },
    { baseUrl: PG_URL, prefix: 'vm2api_bg', closeGlobalDb: false },
  )
})

test('every shipped SQLite migration classifies without throwing', () => {
  const files = fs.readdirSync(SQLITE_DIR).filter((f) => /^\d+.*\.sql$/.test(f))
  assert.ok(files.length > 10)
  for (const f of files) {
    for (const stmt of splitStatements(fs.readFileSync(path.join(SQLITE_DIR, f), 'utf8'))) {
      const c = classifyStatement(stmt)
      assert.ok(['create_table', 'add_column', 'create_index', 'unsafe'].includes(c.kind), `${f}: ${stmt}`)
    }
  }
  const mig077 = fs.readFileSync(path.join(SQLITE_DIR, '077_vm_daily_session_creations.sql'), 'utf8')
  const v077 = checkAdditive({ ...sqlite('077_vm_daily_session_creations.sql', mig077), rowCount: () => 0 })
  assert.equal(v077.additive, true, JSON.stringify(v077.reasons))
  const mig078 = fs.readFileSync(path.join(SQLITE_DIR, '078_slot_identities_and_credential_lifecycles.sql'), 'utf8')
  const v078 = checkAdditive({
    ...sqlite('078_slot_identities_and_credential_lifecycles.sql', mig078),
    rowCount: () => 0,
  })
  assert.equal(v078.additive, true, JSON.stringify(v078.reasons))
  const mig084 = fs.readFileSync(path.join(SQLITE_DIR, '084_credential_lifecycle_events_and_meta.sql'), 'utf8')
  const v084 = checkAdditive({
    ...sqlite('084_credential_lifecycle_events_and_meta.sql', mig084),
    rowCount: () => 0,
  })
  assert.equal(v084.additive, true, JSON.stringify(v084.reasons))
})

// bg-deploy.sh 的调用方式：脚本经 stdin 交给 node，迁移文件名作参数
function runCli(root, names, env = {}) {
  const baseEnv = { ...process.env }
  for (const k of [
    'VM2API_DB_DRIVER',
    'DB_DRIVER',
    'DATABASE_URL',
    'VM2API_DATABASE_URL',
    'DATABASE_HOST',
    'VM2API_PG_HOST',
    'PGHOST',
    'KIN_DB_PATH',
    'KIN_DATA_DIR',
    'BG_MIGRATION_INDEX_MAX_ROWS',
  ]) {
    delete baseEnv[k]
  }
  return spawnSync(process.execPath, ['--no-warnings', '--input-type=module', '-', ...names], {
    input: fs.readFileSync(GUARD),
    encoding: 'utf8',
    env: { ...baseEnv, BG_MIGRATION_GUARD_CLI: '1', BG_PROJECT_ROOT: root, ...env },
  })
}

function fixtureRoot(t, migrations, { withDb = true, pgConfig = null, envFile = null } = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'bg-mig-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const dir = path.join(root, 'src/lib/db/migrations')
  fs.mkdirSync(dir, { recursive: true })
  for (const [name, sql] of Object.entries(migrations)) fs.writeFileSync(path.join(dir, name), sql)
  fs.mkdirSync(path.join(root, 'data'))
  if (withDb) {
    const db = new DatabaseSync(path.join(root, 'data/kin.db'))
    db.exec('CREATE TABLE api_keys (id TEXT PRIMARY KEY)')
    const ins = db.prepare('INSERT INTO api_keys (id) VALUES (?)')
    for (let i = 0; i < 20; i++) ins.run(`k${i}`)
    db.close()
  }
  if (pgConfig !== null) {
    const pgDir = path.join(root, 'src/lib/db/pg')
    fs.mkdirSync(pgDir, { recursive: true })
    if (pgConfig === 'real') fs.copyFileSync(PG_CONFIG, path.join(pgDir, 'config.mjs'))
    else fs.writeFileSync(path.join(pgDir, 'config.mjs'), pgConfig)
  }
  if (envFile !== null) {
    fs.writeFileSync(path.join(root, '.env'), envFile)
  }
  return root
}

test('CLI reports additive migrations with exit 0 and counts rows from the live database', (t) => {
  const root = fixtureRoot(t, {
    '100_add.sql':
      "ALTER TABLE api_keys ADD COLUMN tier TEXT NOT NULL DEFAULT 'platform';\nCREATE INDEX i ON api_keys(tier);",
  })
  const r = runCli(root, ['/opt/vm2api/src/lib/db/migrations:', '100_add.sql', '005_pg_only.sql'], {
    VM2API_DB_DRIVER: 'sqlite',
  })
  assert.equal(r.status, 0, r.stdout + r.stderr)
  const v = JSON.parse(r.stdout)
  assert.equal(v.additive, true)
  assert.equal(v.engine, 'sqlite')
  assert.deepEqual(v.ignored, ['005_pg_only.sql'])

  const tight = runCli(root, ['100_add.sql'], { VM2API_DB_DRIVER: 'sqlite', BG_MIGRATION_INDEX_MAX_ROWS: '10' })
  assert.equal(tight.status, 3, tight.stdout + tight.stderr)
  assert.match(JSON.parse(tight.stdout).reasons[0], /more than 10 rows/)
})

test('CLI refuses a destructive migration with exit 3', (t) => {
  const root = fixtureRoot(t, { '100_drop.sql': 'ALTER TABLE api_keys DROP COLUMN id;' })
  const r = runCli(root, ['100_drop.sql'], { VM2API_DB_DRIVER: 'sqlite' })
  assert.equal(r.status, 3, r.stdout + r.stderr)
  assert.equal(JSON.parse(r.stdout).additive, false)
})

test('CLI checks sqlite_master so CREATE TABLE IF NOT EXISTS on an existing table cannot bypass guard', (t) => {
  const root = fixtureRoot(t, {
    '100_bypass_unique.sql':
      'CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY);\nCREATE UNIQUE INDEX idx_k ON api_keys(id);',
    '101_bypass_rows.sql':
      'CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY);\nCREATE INDEX idx_k2 ON api_keys(id);',
    '102_brand_new.sql':
      'CREATE TABLE IF NOT EXISTS brand_new (id TEXT PRIMARY KEY, n INTEGER CHECK (n >= 0));\nCREATE UNIQUE INDEX idx_bn ON brand_new(n);',
  })

  const r1 = runCli(root, ['100_bypass_unique.sql'], { VM2API_DB_DRIVER: 'sqlite' })
  assert.equal(r1.status, 3, r1.stdout + r1.stderr)
  assert.match(JSON.parse(r1.stdout).reasons[0], /UNIQUE INDEX on existing table api_keys/)

  const r2 = runCli(root, ['101_bypass_rows.sql'], { VM2API_DB_DRIVER: 'sqlite', BG_MIGRATION_INDEX_MAX_ROWS: '5' })
  assert.equal(r2.status, 3, r2.stdout + r2.stderr)
  assert.match(JSON.parse(r2.stdout).reasons[0], /more than 5 rows/)

  const r3 = runCli(root, ['102_brand_new.sql'], { VM2API_DB_DRIVER: 'sqlite', BG_MIGRATION_INDEX_MAX_ROWS: '0' })
  assert.equal(r3.status, 0, r3.stdout + r3.stderr)
  assert.equal(JSON.parse(r3.stdout).additive, true)
})

test('CLI fails closed with exit 1 when SQLite database file is missing', (t) => {
  const root = fixtureRoot(
    t,
    {
      '100_idx.sql': 'CREATE INDEX idx_k ON api_keys(id);',
      '101_col.sql': "ALTER TABLE api_keys ADD COLUMN tier TEXT NOT NULL DEFAULT 'a';",
    },
    { withDb: false },
  )
  for (const name of ['100_idx.sql', '101_col.sql']) {
    const r = runCli(root, [name], { VM2API_DB_DRIVER: 'sqlite' })
    assert.equal(r.status, 1, `${name}: ${r.stdout + r.stderr}`)
    const out = JSON.parse(r.stdout)
    assert.equal(out.additive, false)
    assert.match(out.error, /sqlite database not found/)
  }

  const existingRoot = fixtureRoot(t, { '100_idx.sql': 'CREATE INDEX idx_k ON api_keys(id);' })
  const badPath = runCli(existingRoot, ['100_idx.sql'], {
    VM2API_DB_DRIVER: 'sqlite',
    KIN_DB_PATH: path.join(existingRoot, 'data/missing.db'),
  })
  assert.equal(badPath.status, 1, badPath.stdout + badPath.stderr)
  assert.match(JSON.parse(badPath.stdout).error, /sqlite database not found/)
})

test('CLI rejects invalid BG_MIGRATION_INDEX_MAX_ROWS with exit 1', (t) => {
  const root = fixtureRoot(t, {
    '100_idx.sql': 'CREATE INDEX idx_k ON api_keys(id);',
  })
  for (const bad of ['-2', '-1', 'abc', '1.5', '   ']) {
    const r = runCli(root, ['100_idx.sql'], { VM2API_DB_DRIVER: 'sqlite', BG_MIGRATION_INDEX_MAX_ROWS: bad })
    assert.equal(r.status, 1, `bad=${JSON.stringify(bad)}: ${r.stdout + r.stderr}`)
    const out = JSON.parse(r.stdout)
    assert.equal(out.additive, false)
    assert.match(out.error, /invalid BG_MIGRATION_INDEX_MAX_ROWS/)
  }
  const zero = runCli(root, ['100_idx.sql'], { VM2API_DB_DRIVER: 'sqlite', BG_MIGRATION_INDEX_MAX_ROWS: '0' })
  assert.equal(zero.status, 3, zero.stdout + zero.stderr)
  assert.match(JSON.parse(zero.stdout).reasons[0], /more than 0 rows/)
})

test('resolveEngine does not swallow config import errors and mirrors docker-entrypoint SQLite fallback', async (t) => {
  // 1. 无 config.mjs（旧镜像）→ sqlite
  const prePg = fixtureRoot(t, {})
  assert.equal(await resolveEngine(prePg, { DATABASE_HOST: '127.0.0.1' }), 'sqlite')

  // 2. config.mjs 存在但语法/导入报错 → 必须抛错，不能静默回退 sqlite
  const broken = fixtureRoot(
    t,
    { '100_add.sql': 'ALTER TABLE api_keys ADD COLUMN x TEXT;' },
    { pgConfig: 'export const ???' },
  )
  await assert.rejects(() => resolveEngine(broken, { VM2API_DB_DRIVER: 'postgres' }))
  const brokenCli = runCli(broken, ['100_add.sql'], { VM2API_DB_DRIVER: 'postgres' })
  assert.equal(brokenCli.status, 1, brokenCli.stdout + brokenCli.stderr)
  assert.equal(JSON.parse(brokenCli.stdout).additive, false)

  // 3. 遗留 SQLite 升级回退：VM2API_DB_DRIVER 为空/auto + data/kin.db 存在 + env/.env 无显式 PG → sqlite
  const legacyRoot = fixtureRoot(
    t,
    { '100_add.sql': "ALTER TABLE api_keys ADD COLUMN tier TEXT NOT NULL DEFAULT 'a';" },
    { pgConfig: 'real', withDb: true, envFile: 'VM2API_ADMIN_USER=admin\n' },
  )
  assert.equal(await resolveEngine(legacyRoot, { DATABASE_HOST: '127.0.0.1' }), 'sqlite')
  assert.equal(await resolveEngine(legacyRoot, { VM2API_DB_DRIVER: 'auto', DATABASE_HOST: '127.0.0.1' }), 'sqlite')
  const legacyCli = runCli(legacyRoot, ['100_add.sql'], { DATABASE_HOST: '127.0.0.1' })
  assert.equal(legacyCli.status, 0, legacyCli.stdout + legacyCli.stderr)
  assert.equal(JSON.parse(legacyCli.stdout).engine, 'sqlite')

  // 4. .env 显式指定了 PG 配置（或 env 指定了 DATABASE_URL）时，不回退 SQLite
  const pgEnvFileRoot = fixtureRoot(
    t,
    { '100_add.sql': "ALTER TABLE api_keys ADD COLUMN tier TEXT NOT NULL DEFAULT 'a';" },
    { pgConfig: 'real', withDb: true, envFile: 'VM2API_DB_DRIVER=postgres\n' },
  )
  assert.equal(await resolveEngine(pgEnvFileRoot, { DATABASE_HOST: '127.0.0.1' }), 'postgres')
  // SQLite-only migration file is ignored under postgres engine (0 PG files -> additive true, ignored lists 100_add.sql)
  const pgCli = runCli(pgEnvFileRoot, ['100_add.sql'], { DATABASE_HOST: '127.0.0.1' })
  assert.equal(pgCli.status, 0, pgCli.stdout + pgCli.stderr)
  const pgOut = JSON.parse(pgCli.stdout)
  assert.equal(pgOut.engine, 'postgres')
  assert.deepEqual(pgOut.ignored, ['100_add.sql'])

  assert.equal(
    await resolveEngine(legacyRoot, { VM2API_DB_DRIVER: 'auto', DATABASE_URL: 'postgres://u:p@h/db' }),
    'postgres',
  )

  // 5. 无 data/kin.db 时，DATABASE_HOST 触发 postgres
  const freshPgRoot = fixtureRoot(t, {}, { pgConfig: 'real', withDb: false })
  assert.equal(await resolveEngine(freshPgRoot, { VM2API_DB_DRIVER: 'auto', DATABASE_HOST: '127.0.0.1' }), 'postgres')
})

test('bg-deploy.sh passes added migrations as a quoted array and preserves guard stderr', () => {
  const script = fs.readFileSync(BG_DEPLOY, 'utf8')
  assert.match(script, /mapfile -t added_args <<<"\$added"/)
  assert.match(script, /--input-type=module - "\$\{added_args\[@\]\}"/)
  assert.doesNotMatch(script, /--input-type=module - \$added\b/)
  assert.doesNotMatch(script, /migration-guard\.mjs"\s+2>\/dev\/null/)
  assert.match(script, /migration guard stderr:/)
})

// ---- bg-deploy.sh run against stub docker/curl/sleep (no real containers) ----

const STUB_DOCKER = `#!/usr/bin/env bash
S=$STUB_STATE
echo "docker $*" >>"$S/calls"
cmd=$1
shift
case $cmd in
inspect)
  [[ -e $S/running/\${!#} ]] && echo true && exit 0
  exit 1
  ;;
compose)
  name=
  args=()
  while (($#)); do
    case $1 in
    -p) name=$2 && shift 2 ;;
    -f) shift 2 ;;
    *) args+=("$1") && shift ;;
    esac
  done
  case \${args[0]} in
  run) echo 001_init.sql ;;
  down) rm -f "$S/running/$name" ;;
  up)
    touch "$S/running/$name"
    echo standby >"$S/role-$name"
    printf '%s\\n' '{"event":"vm2api-started"}' '{"event":"standby-warm"}' >>"$S/logs-$name"
    ;;
  esac
  ;;
exec) echo 001_init.sql ;;
logs) exec cat "$S/logs-\${!#}" 2>/dev/null ;; # exec: like the real CLI, a closed pipe kills this process
kill)
  sig=\${1#--signal=}
  name=$2
  if [[ $sig == USR1 && $STUB_USR1 == jobs-stopped ]]; then
    # Started the handover, then stuck in the final flush: no handover-released within the window.
    echo '{"event":"handover-jobs-stopped"}' >>"$S/logs-$name"
    head -c 300000 /dev/zero | tr '\\0' '.' | fold -w 100 >>"$S/logs-$name"
  fi
  ;;
esac
exit 0
`

const STUB_CURL = `#!/usr/bin/env bash
port=\${!#}
port=\${port##*:}
port=\${port%%/*}
if [[ $port == 8788 ]]; then name=vm2api-blue; else name=vm2api-green; fi
[[ -e $STUB_STATE/running/$name ]] || exit 7
r=$(cat "$STUB_STATE/role-$name" 2>/dev/null)
if [[ $r == leader ]]; then echo '{"status":"ok"}'; else echo "{\\"status\\":\\"ok\\",\\"role\\":\\"$r\\"}"; fi
`

function bgDeployStubs(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'bg-deploy-stub-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const bin = path.join(root, 'bin')
  const state = path.join(root, 'state')
  const project = path.join(root, 'project')
  for (const dir of [bin, path.join(state, 'running'), path.join(project, 'bluegreen')]) {
    fs.mkdirSync(dir, { recursive: true })
  }
  fs.writeFileSync(path.join(bin, 'docker'), STUB_DOCKER, { mode: 0o755 })
  fs.writeFileSync(path.join(bin, 'curl'), STUB_CURL, { mode: 0o755 })
  // wait_log polls with `sleep 0.5`; the stub makes every wait instant.
  fs.writeFileSync(path.join(bin, 'sleep'), '#!/bin/sh\nexit 0\n', { mode: 0o755 })
  // Script defaults only (ports 8788/8789, names vm2api-blue/green): drop any BG_* from the caller.
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !key.startsWith('BG_')))
  Object.assign(env, {
    PATH: `${bin}:${process.env.PATH}`,
    STUB_STATE: state,
    BG_PROJECT_DIR: project,
    BG_STATE_DIR: path.join(project, 'bluegreen'),
  })
  return { root, bin, state, project, env }
}

test('bg-deploy.sh wait_log finds a match followed by more than a pipe buffer of log output', (t) => {
  const { root, env } = bgDeployStubs(t)
  const script = fs.readFileSync(BG_DEPLOY, 'utf8')
  // Only the log helpers: the script itself runs a deploy at top level.
  const fns = [...script.matchAll(/^(?:log_has|wait_log)\(\) \{[\s\S]*?^\}$/gm)].map((m) => m[0])
  assert.ok(
    fns.some((f) => f.startsWith('wait_log()')),
    'wait_log must exist in bg-deploy.sh',
  )
  const logFile = path.join(root, 'state', 'logs-vm2api-green')
  fs.writeFileSync(logFile, `{"event":"vm2api-started"}\n${'.'.repeat(99).concat('\n').repeat(3000)}`)
  const run = (regex) =>
    spawnSync(
      'bash',
      [
        '-c',
        `set -euo pipefail\n${fns.join('\n')}\nwait_log vm2api-green 2026-01-01T00:00:00 '${regex}' 2 && echo found || echo missing`,
      ],
      { env, encoding: 'utf8' },
    )
  const hit = run('"event":"vm2api-started"')
  assert.equal(hit.status, 0, hit.stderr)
  assert.equal(hit.stdout.trim(), 'found', 'grep -q exiting early must not turn into SIGPIPE 141 = not found')
  const miss = run('"event":"standby-warm"')
  assert.equal(miss.stdout.trim(), 'missing', miss.stderr)
})

test('bg-deploy.sh restarts the old leader when it stopped its jobs but did not release in time', (t) => {
  for (const [usr1, restartsOld] of [
    ['jobs-stopped', true],
    ['ignored', false],
  ]) {
    const { state, project, env } = bgDeployStubs(t)
    fs.writeFileSync(path.join(project, 'bluegreen', 'active'), 'blue\n')
    fs.writeFileSync(path.join(state, 'running', 'vm2api-blue'), '')
    fs.writeFileSync(path.join(state, 'role-vm2api-blue'), 'leader\n')
    const res = spawnSync('bash', [BG_DEPLOY], { env: { ...env, STUB_USR1: usr1 }, encoding: 'utf8', timeout: 60_000 })
    const calls = fs.readFileSync(path.join(state, 'calls'), 'utf8')
    const log = fs.readFileSync(path.join(project, 'bluegreen', 'deploy.log'), 'utf8')
    assert.equal(res.status, 1, `${usr1}: ${res.stderr}`)
    assert.match(calls, /^docker kill --signal=USR1 vm2api-blue$/m, `${usr1}: ${log}`)
    assert.doesNotMatch(calls, /--signal=USR2/, usr1)
    assert.match(calls, /^docker compose -p vm2api-green .* down --timeout 5$/m, `${usr1}: new colour removed`)
    assert.equal(fs.existsSync(path.join(state, 'running', 'vm2api-green')), false, usr1)
    if (restartsOld) {
      // Its jobs are stopped and it releases the lock once the flush returns: only a restart brings a leader back.
      assert.match(calls, /^docker restart -t 100 vm2api-blue$/m, log)
      assert.match(log, /FAILED: blue did not release the lock cleanly; removing green and restarting blue as leader/)
    } else {
      // Never started handing over: it is still a full leader, so only the standby goes.
      assert.doesNotMatch(calls, /docker restart/, log)
      assert.match(log, /FAILED: blue did not react to SIGUSR1; removing green, blue keeps serving/)
    }
  }
})
