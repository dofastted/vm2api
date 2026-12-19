import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import pg from 'pg'
import {
  checkAdditive,
  classifyStatement,
  resolveEngine,
  splitStatements,
} from '../../../../deploy/bluegreen/migration-guard.mjs'
import { getTestPgUrl, withPgTestSchema } from '../lib/pg-test-db.mjs'

const PG_URL = getTestPgUrl()

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../../..')
const GUARD = path.join(ROOT, 'deploy/bluegreen/migration-guard.mjs')
const BG_DEPLOY = path.join(ROOT, 'deploy/bluegreen/bg-deploy.sh')
const PG_CONFIG = path.join(ROOT, 'legacy/node/src/lib/db/pg/config.mjs')
const PG_MIG_DIR = path.join(ROOT, 'migrations')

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

function fixtureRoot(t, pgMigrations = {}, { pgConfig = 'real', envFile = null } = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'bg-mig-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const pgMigDir = path.join(root, 'migrations')
  fs.mkdirSync(pgMigDir, { recursive: true })
  for (const [name, sql] of Object.entries(pgMigrations)) fs.writeFileSync(path.join(pgMigDir, name), sql)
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

test('CLI inspects live PostgreSQL 18 pg-migrations and enforces additive, row-limit, bypass, and destructive rules', {
  skip: !PG_URL,
}, async (t) => {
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

      const root = fixtureRoot(
        t,
        {
          '026_add.sql':
            "ALTER TABLE api_keys ADD COLUMN IF NOT EXISTS note TEXT NOT NULL DEFAULT '';\nCREATE INDEX idx_k_note ON api_keys (note);\n",
          '027_conc_notx.sql': 'CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_k_note2 ON api_keys (note);\n',
          '028_drop.sql': 'ALTER TABLE api_keys DROP COLUMN id;\n',
          '029_bypass_unique.sql':
            'CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY);\nCREATE UNIQUE INDEX idx_k_u ON api_keys (id);\n',
          '030_brand_new.sql':
            'CREATE TABLE IF NOT EXISTS brand_new (id TEXT PRIMARY KEY, n INTEGER CHECK (n >= 0));\nCREATE UNIQUE INDEX idx_bn ON brand_new (n);\n',
        },
        { pgConfig: 'real', envFile: 'VM2API_DB_DRIVER=postgres\n' },
      )

      const okSmall = runCli(root, ['026_add.sql', '999_unknown.sql'], {
        VM2API_DB_DRIVER: 'postgres',
        DATABASE_URL: schemaUrl,
        BG_MIGRATION_INDEX_MAX_ROWS: '50',
      })
      assert.equal(okSmall.status, 0, okSmall.stdout + okSmall.stderr)
      const okSmallOut = JSON.parse(okSmall.stdout)
      assert.equal(okSmallOut.engine, 'postgres')
      assert.equal(okSmallOut.additive, true)
      assert.deepEqual(okSmallOut.ignored, ['999_unknown.sql'])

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

      const dropRes = runCli(root, ['028_drop.sql'], {
        VM2API_DB_DRIVER: 'postgres',
        DATABASE_URL: schemaUrl,
      })
      assert.equal(dropRes.status, 3, dropRes.stdout + dropRes.stderr)
      assert.equal(JSON.parse(dropRes.stdout).additive, false)

      const bypassRes = runCli(root, ['029_bypass_unique.sql'], {
        VM2API_DB_DRIVER: 'postgres',
        DATABASE_URL: schemaUrl,
      })
      assert.equal(bypassRes.status, 3, bypassRes.stdout + bypassRes.stderr)
      assert.match(JSON.parse(bypassRes.stdout).reasons[0], /UNIQUE INDEX on existing table api_keys/)

      const newTblRes = runCli(root, ['030_brand_new.sql'], {
        VM2API_DB_DRIVER: 'postgres',
        DATABASE_URL: schemaUrl,
        BG_MIGRATION_INDEX_MAX_ROWS: '0',
      })
      assert.equal(newTblRes.status, 0, newTblRes.stdout + newTblRes.stderr)
      assert.equal(JSON.parse(newTblRes.stdout).additive, true)

      // Shipped 027 migration must exit 0 via live CLI even with existing large hourly/daily tables and maxRows=0
      const mig026Name = '027_dashboard_cost_breakdown_and_account_rollup.sql'
      const mig026Client = new pg.Client({ connectionString: schemaUrl })
      await mig026Client.connect()
      try {
        await mig026Client.query('CREATE TABLE usage_dashboard_hourly (bucket_start TIMESTAMPTZ PRIMARY KEY)')
        await mig026Client.query('CREATE TABLE usage_dashboard_daily (bucket_date DATE PRIMARY KEY)')
      } finally {
        await mig026Client.end()
      }
      const mig026Res = runCli(ROOT, [mig026Name], {
        VM2API_DB_DRIVER: 'postgres',
        DATABASE_URL: schemaUrl,
        BG_MIGRATION_INDEX_MAX_ROWS: '0',
      })
      assert.equal(mig026Res.status, 0, mig026Res.stdout + mig026Res.stderr)
      const mig026Out = JSON.parse(mig026Res.stdout)
      assert.equal(mig026Out.additive, true)
      assert.deepEqual(mig026Out.reasons, [])

      // Invalid BG_MIGRATION_INDEX_MAX_ROWS fails closed with exit 1
      for (const bad of ['-2', '-1', 'abc', '1.5', '   ']) {
        const badRes = runCli(root, ['026_add.sql'], {
          VM2API_DB_DRIVER: 'postgres',
          DATABASE_URL: schemaUrl,
          BG_MIGRATION_INDEX_MAX_ROWS: bad,
        })
        assert.equal(badRes.status, 1, `bad=${JSON.stringify(bad)}: ${badRes.stdout + badRes.stderr}`)
        assert.match(JSON.parse(badRes.stdout).error, /invalid BG_MIGRATION_INDEX_MAX_ROWS/)
      }
    },
    { baseUrl: PG_URL, prefix: 'vm2api_bg', closeGlobalDb: false },
  )
})

test('resolveEngine is PG18-only and fails closed on missing/broken config or sqlite driver', async (t) => {
  // 1. Missing config.mjs fails closed (no silent sqlite fallback)
  const missing = fixtureRoot(t, {}, { pgConfig: null })
  await assert.rejects(() => resolveEngine(missing, {}), /postgres config module not found/)

  // 2. Broken config.mjs throws cleanly
  const broken = fixtureRoot(
    t,
    { '026_add.sql': 'ALTER TABLE api_keys ADD COLUMN x TEXT;' },
    { pgConfig: 'export const ???' },
  )
  await assert.rejects(() => resolveEngine(broken, { VM2API_DB_DRIVER: 'postgres' }))
  const brokenCli = runCli(broken, ['026_add.sql'], { VM2API_DB_DRIVER: 'postgres' })
  assert.equal(brokenCli.status, 1, brokenCli.stdout + brokenCli.stderr)
  assert.equal(JSON.parse(brokenCli.stdout).additive, false)

  // 3. Explicit sqlite driver fails closed with exit 1
  const realRoot = fixtureRoot(t, { '026_add.sql': 'ALTER TABLE api_keys ADD COLUMN x TEXT;' }, { pgConfig: 'real' })
  await assert.rejects(
    () => resolveEngine(realRoot, { VM2API_DB_DRIVER: 'sqlite' }),
    (err) => err?.code === 'sqlite_removed',
  )
  const sqliteCli = runCli(realRoot, ['026_add.sql'], { VM2API_DB_DRIVER: 'sqlite' })
  assert.equal(sqliteCli.status, 1, sqliteCli.stdout + sqliteCli.stderr)
  assert.match(JSON.parse(sqliteCli.stdout).error, /SQLite runtime was removed/i)

  // 4. Default / auto / postgres all resolve to postgres
  assert.equal(await resolveEngine(realRoot, {}), 'postgres')
  assert.equal(await resolveEngine(realRoot, { VM2API_DB_DRIVER: 'auto' }), 'postgres')
  assert.equal(await resolveEngine(realRoot, { VM2API_DB_DRIVER: 'postgres' }), 'postgres')
})

test('bg-deploy.sh scans only pg-migrations, passes added migrations as a quoted array, and preserves guard stderr', () => {
  const script = fs.readFileSync(BG_DEPLOY, 'utf8')
  assert.match(script, /\/opt\/vm2api\/migrations/)
  assert.doesNotMatch(script, /\/opt\/vm2api\/src\/lib\/db\/migrations\b/)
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

test('live PG18 accepts 028_panel_sessions.sql via migration-guard CLI and applies 025 -> 028 cleanly', {
  skip: !PG_URL,
}, async (t) => {
  const { applyPgMigrations } = await import('../../src/lib/db/pg/migrations-runner.mjs')
  await withPgTestSchema(
    async (schemaUrl) => {
      const cli = runCli(ROOT, ['028_panel_sessions.sql'], {
        DATABASE_URL: schemaUrl,
        BG_MIGRATION_INDEX_MAX_ROWS: '0',
      })
      assert.equal(cli.status, 0, `stdout=${cli.stdout}\nstderr=${cli.stderr}`)

      // Copy shipped migrations up to 028 excluding 027_* to prove gap tolerance, then apply
      // cleanly (later migrations may index 027's tables, e.g. 041 on hourly_accounts).
      const migDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pg-mig-gap-'))
      t.after(() => fs.rmSync(migDir, { recursive: true, force: true }))
      for (const f of fs.readdirSync(PG_MIG_DIR)) {
        if (/^\d+.*\.sql$/.test(f) && !f.startsWith('027_') && Number(f.split('_')[0]) <= 28) {
          fs.copyFileSync(path.join(PG_MIG_DIR, f), path.join(migDir, f))
        }
      }

      const pool = new pg.Pool({ connectionString: schemaUrl, max: 2 })
      try {
        await applyPgMigrations(pool, { migrationsDir: migDir })
        // Idempotent second run with same gap.
        await applyPgMigrations(pool, { migrationsDir: migDir })

        const versions = (
          await pool.query(
            "SELECT version FROM schema_migrations WHERE version IN ('025', '026', '027', '028') ORDER BY version",
          )
        ).rows.map((r) => r.version)
        assert.deepEqual(versions, ['025', '026', '028'])

        const cols = (
          await pool.query(
            `SELECT column_name FROM information_schema.columns
             WHERE table_schema = current_schema() AND table_name = 'panel_sessions'
             ORDER BY ordinal_position`,
          )
        ).rows.map((r) => r.column_name)
        assert.deepEqual(cols, [
          'token_hash',
          'username',
          'role',
          'user_id',
          'buyer_json',
          'expires_at',
          'created_at',
          'updated_at',
        ])

        const idxs = (
          await pool.query(
            `SELECT indexname FROM pg_indexes
             WHERE schemaname = current_schema() AND tablename = 'panel_sessions'
             ORDER BY indexname`,
          )
        ).rows.map((r) => r.indexname)
        assert.ok(idxs.includes('idx_panel_sessions_username'), JSON.stringify(idxs))
        assert.ok(idxs.includes('idx_panel_sessions_expires_at'), JSON.stringify(idxs))
      } finally {
        await pool.end()
      }
    },
    { baseUrl: PG_URL },
  )
})

test('listPgMigrationFiles fails closed before pool.connect on duplicate prefixes, and applyPgMigrations destroys failed probe clients and skips unacquired unlock', async () => {
  const { PG_MIGRATIONS_DIR, applyPgMigrations, listPgMigrationFiles } = await import(
    '../../src/lib/db/pg/migrations-runner.mjs'
  )
  assert.ok(listPgMigrationFiles(PG_MIGRATIONS_DIR).length >= 28)

  // 1. Duplicate numeric prefix fails closed before checking out any client from pool.
  const dupDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-dup-mig-'))
  try {
    fs.writeFileSync(path.join(dupDir, '026_alpha.sql'), 'SELECT 1;\n')
    fs.writeFileSync(path.join(dupDir, '026_beta_notx.sql'), 'SELECT 1;\n')
    let connectCalls = 0
    const shouldNotConnectPool = {
      async connect() {
        connectCalls += 1
        throw new Error('pool.connect must not run when migration prefixes collide')
      },
    }
    await assert.rejects(
      () => applyPgMigrations(shouldNotConnectPool, { migrationsDir: dupDir }),
      /duplicate pg migration version prefix "026".*026_alpha\.sql vs 026_beta_notx\.sql/,
    )
    assert.equal(connectCalls, 0)
  } finally {
    fs.rmSync(dupDir, { recursive: true, force: true })
  }

  // 2. Transient 57P03 probe error after pool.connect() destroys the checked-out client (`release(true)`),
  //    and failed advisory lock acquisition never emits `pg_advisory_unlock`.
  const emptyDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-empty-mig-'))
  try {
    const released = []
    let connectCount = 0
    const mockPool = {
      async connect() {
        connectCount += 1
        const id = connectCount
        if (id <= 2) {
          return {
            async query() {
              const err = new Error('the database system is starting up')
              err.code = '57P03'
              throw err
            },
            release(destroy) {
              released.push({ id, destroy })
            },
          }
        }
        return {
          async query(sql) {
            if (String(sql).includes('pg_try_advisory_lock')) return { rows: [{ locked: true }] }
            return { rows: [] }
          },
          release(destroy) {
            released.push({ id, destroy })
          },
        }
      },
    }
    assert.deepEqual(await applyPgMigrations(mockPool, { migrationsDir: emptyDir, maxAttempts: 4, baseDelayMs: 1 }), [])
    assert.deepEqual(released, [
      { id: 1, destroy: true },
      { id: 2, destroy: true },
      { id: 3, destroy: undefined },
    ])

    const lockFailQueries = []
    let lockFailReleased = false
    const lockFailPool = {
      async connect() {
        return {
          async query(sql) {
            const text = String(sql)
            lockFailQueries.push(text)
            if (text === 'SELECT 1') return { rows: [{ '?column?': 1 }] }
            if (text.includes('pg_try_advisory_lock')) throw new Error('advisory lock query failed')
            return { rows: [] }
          },
          release() {
            lockFailReleased = true
          },
        }
      },
    }
    await assert.rejects(
      () => applyPgMigrations(lockFailPool, { migrationsDir: emptyDir, maxAttempts: 1, baseDelayMs: 1 }),
      /advisory lock query failed/,
    )
    assert.equal(lockFailReleased, true)
    assert.equal(
      lockFailQueries.some((q) => q.includes('pg_advisory_unlock')),
      false,
    )
  } finally {
    fs.rmSync(emptyDir, { recursive: true, force: true })
  }
})
