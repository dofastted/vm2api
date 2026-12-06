import { test, beforeEach, afterEach } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import crypto from 'node:crypto'
import { DatabaseSync } from 'node:sqlite'
import {
  openDatabase,
  closeDatabase,
  getDb,
  isDbOpen,
  getDbPath,
  applyMigrations,
  resolveDbPath,
  vacuumInto,
  withTransaction,
} from '../../src/lib/db/database.mjs'
import {
  canonicalSlotId,
  createSlotIdentityRegistry,
  formatSlotCode,
  isLegacyDefaultVmName,
  parseSlotCode,
  parseVmIndex,
  rawIdFromSlotId,
  resolveMigratedVmName,
} from '../../src/lib/vm/slot-code.mjs'
import {
  createCredentialLifecycleTracker,
  deriveCredentialKey,
  formatLifecycleSummary,
} from '../../src/lib/stats/credential-lifecycle-tracker.mjs'
import { SlotIdentitiesRepo, upsertSlotIdentitiesBatchPgAsync } from '../../src/lib/db/repos/slot-identities-repo.mjs'
import {
  CredentialLifecyclesRepo,
  applyCredentialLifecycleDeltasPgAsync,
  insertCredentialLifecycleEventsBatchPgAsync,
  listCredentialLifecyclesPgAsync,
  queryCredentialLifecycleEventsPgAsync,
  sanitizeLifecycleDetail,
  summarizeCredentialLifecyclesPgAsync,
  upsertCredentialLifecyclesBatchPgAsync,
} from '../../src/lib/db/repos/credential-lifecycles-repo.mjs'

let tmp

beforeEach(() => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-db-test-'))
})

afterEach(() => {
  closeDatabase()
  fs.rmSync(tmp, { recursive: true, force: true })
  delete process.env.KIN_DB_PATH
})

test('openDatabase creates db, applies migrations, WAL enabled', () => {
  const db = openDatabase({ dataDir: tmp })
  assert.ok(isDbOpen())
  assert.equal(getDbPath(), path.join(tmp, 'kin.db'))
  const mode = db.prepare('PRAGMA journal_mode').get()
  assert.equal(String(Object.values(mode)[0]).toLowerCase(), 'wal')
  const tables = db
    .prepare("SELECT name FROM sqlite_master WHERE type='table'")
    .all()
    .map((r) => r.name)
  for (const t of [
    'settings',
    'api_keys',
    'accounts',
    'account_allocations',
    'sticky_sessions',
    'proxies',
    'vms',
    'usage_logs',
    'request_log_debug',
    'backup_records',
    'account_runtime',
    'request_attempts',
    'schema_migrations',
    'api_endpoints',
    'api_endpoint_keys',
    'api_endpoint_models',
    'users',
    'groups',
    'account_groups',
    'redeem_codes',
  ]) {
    assert.ok(tables.includes(t), `missing table ${t}`)
  }
  const keyCols = db
    .prepare('PRAGMA table_info(api_keys)')
    .all()
    .map((r) => r.name)
  assert.ok(keyCols.includes('category'), 'api_keys missing category')
})

test('migration 005 adds protocol usage alignment columns', () => {
  const db = openDatabase({ dataDir: tmp })
  const cols = (table) =>
    db
      .prepare(`PRAGMA table_info(${table})`)
      .all()
      .map((r) => r.name)
  const reqCols = cols('usage_logs')
  for (const c of [
    'cache_creation_5m_tokens',
    'cache_creation_1h_tokens',
    'requested_model',
    'upstream_model',
    'model_mismatch',
    'first_token_ms',
    'stop_reason',
    'input_cost',
    'output_cost',
    'cache_read_cost',
    'cache_creation_cost',
    'total_cost',
    'pricing_model',
    'service_tier',
    'speed',
    'long_context',
  ])
    assert.ok(reqCols.includes(c), `usage_logs missing ${c}`)
  for (const c of ['cache_read_tokens', 'cache_creation_tokens']) {
    assert.ok(cols('accounts').includes(c), `accounts missing ${c}`)
    assert.ok(cols('api_keys').includes(c), `api_keys missing ${c}`)
  }
  // The accounts table is the source of truth for scheduling windows.
  const accCols = cols('accounts')
  for (const c of [
    'rate_limited_at',
    'rate_limit_reset_at',
    'overload_until',
    'session_window_start',
    'session_window_end',
    'session_window_status',
    'schedulable',
    'priority',
  ])
    assert.ok(accCols.includes(c), `accounts missing ${c}`)
})

test('pre-005 database upgrades in place and keeps old rows readable', () => {
  // Build a DB with migrations 001–004 only, insert a legacy row, then upgrade.
  const migSrc = path.resolve('src/lib/db/migrations')
  const oldDir = path.join(tmp, 'old-migs')
  fs.mkdirSync(oldDir, { recursive: true })
  for (const f of fs.readdirSync(migSrc)) {
    if (f < '005') fs.copyFileSync(path.join(migSrc, f), path.join(oldDir, f))
  }
  const dbPath = path.join(tmp, 'upgrade.db')
  const legacy = new DatabaseSync(dbPath)
  applyMigrations(legacy, { migrationsDir: oldDir })
  legacy
    .prepare(`
    INSERT INTO request_logs (id, request_id, ts, protocol, model, status, input_tokens, output_tokens)
    VALUES ('log_old', 'rid_old', ?, 'anthropic.messages', 'claude-sonnet-5', 200, 7, 2)
  `)
    .run(new Date().toISOString())
  legacy.close()

  process.env.KIN_DB_PATH = dbPath
  const db = openDatabase({ dbPath })
  const row = db.prepare('SELECT * FROM usage_logs WHERE request_id = ?').get('rid_old')
  assert.equal(row.input_tokens, 7)
  // migration 017 normalizes NULL token counters to 0
  assert.equal(row.cache_creation_5m_tokens, 0)
  assert.equal(row.stop_reason, null)
  // new rows can use the new columns
  db.prepare(`
    INSERT INTO usage_logs (id, request_id, created_at, protocol, model, status, upstream_model, stop_reason, first_token_ms)
    VALUES ('log_new', 'rid_new', ?, 'anthropic.messages', 'claude-sonnet-5', 200, 'claude-sonnet-5', 'end_turn', 21)
  `).run(new Date().toISOString())
  assert.equal(
    db.prepare('SELECT stop_reason FROM usage_logs WHERE request_id = ?').get('rid_new').stop_reason,
    'end_turn',
  )
})

test('openDatabase is idempotent singleton; getDb throws when closed', () => {
  const a = openDatabase({ dataDir: tmp })
  const b = openDatabase({ dataDir: path.join(tmp, 'other') })
  assert.equal(a, b)
  closeDatabase()
  assert.throws(() => getDb(), /not opened/)
})

test('migrations are idempotent across reopen', () => {
  openDatabase({ dataDir: tmp })
  closeDatabase()
  const db = openDatabase({ dataDir: tmp })
  const rows = db.prepare('SELECT version FROM schema_migrations').all()
  assert.equal(rows.length, new Set(rows.map((r) => r.version)).size)
})

test('migration 037 normalizes OpenAI input including NULL route fields; SUM(prompt) holds', () => {
  const migSrc = path.resolve('src/lib/db/migrations')
  const oldDir = path.join(tmp, 'pre-037')
  fs.mkdirSync(oldDir, { recursive: true })
  for (const f of fs.readdirSync(migSrc)) {
    if (f < '037') fs.copyFileSync(path.join(migSrc, f), path.join(oldDir, f))
  }
  const dbPath = path.join(tmp, 'bill037.db')
  const db = new DatabaseSync(dbPath)
  applyMigrations(db, { migrationsDir: oldDir })

  const cacheModel = `LOWER(TRIM(COALESCE(
    NULLIF(NULLIF(pricing_model, ''), 'unpriced'), NULLIF(upstream_model, ''),
    NULLIF(model, ''), requested_model, ''
  )))`
  const openaiIds = [
    'gpt-6-astra',
    'gpt-6.1-sol',
    'gpt-6-sol',
    'gpt-6-luna',
    'gpt-5.6-sol',
    'gpt-5.6-terra',
    'gpt-5.6-luna',
    'gpt-5.6',
    'gpt-5.5-pro',
    'gpt-5.5',
    'gpt-5.4-mini',
    'gpt-5.4-nano',
    'gpt-5.4-pro',
    'gpt-5.4',
    'gpt-5.3-codex',
    'gpt-5.2-pro',
    'gpt-5.2',
    'gpt-5.1',
    'gpt-5-mini',
    'gpt-5-nano',
    'gpt-5-pro',
    'gpt-5',
    'gpt-4.1-mini',
    'gpt-4.1-nano',
    'gpt-4.1',
    'gpt-4o-2024-05-13',
    'gpt-4o-mini',
    'gpt-4o',
    'o1-pro',
    'o1',
    'o3-pro',
    'o3-mini',
    'o3',
    'o4-mini',
    'gpt-4-turbo',
    'gpt-4',
    'gpt-3.5-turbo-instruct',
    'gpt-3.5-turbo-1106',
    'gpt-3.5-turbo',
    'gpt-5.1-codex-mini',
    'gpt-5.3-chat-latest',
    'gpt-5.6-cyber',
    'gpt-5.5-cyber',
    'chat-latest',
    'gpt-5-codex',
    'gpt-5.1-codex',
    'gpt-5.1-codex-max',
    'gpt-5-chat-latest',
    'gpt-5.1-chat-latest',
    'gpt-5.2-codex',
    'gpt-5.2-chat-latest',
  ]
    .map((id) => `'${id}'`)
    .join(', ')
  const oldPrompt = `CASE
    WHEN via = 'api-kernel' AND protocol = 'anthropic.messages' AND stream = 0
    THEN IFNULL(input_tokens, 0) + IFNULL(cache_read_tokens, 0) + IFNULL(cache_creation_tokens, 0)
    WHEN via LIKE 'codex-%'
      OR (${cacheModel} LIKE 'gpt%' AND ${cacheModel} NOT LIKE 'gpt-image%')
      OR ${cacheModel} LIKE 'codex-%'
      OR ${cacheModel} IN (${openaiIds})
    THEN IFNULL(input_tokens, 0)
    ELSE IFNULL(input_tokens, 0) + IFNULL(cache_read_tokens, 0) + IFNULL(cache_creation_tokens, 0)
  END`
  const newPrompt = 'IFNULL(input_tokens, 0) + IFNULL(cache_read_tokens, 0) + IFNULL(cache_creation_tokens, 0)'

  const ins = db.prepare(`
    INSERT INTO usage_logs (
      id, request_id, created_at, model, protocol, stream, via,
      input_tokens, cache_read_tokens, cache_creation_tokens, output_tokens, upstream_model
    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
  `)
  const at = '2026-09-01T00:00:00.000Z'
  ins.run('n-via', 'r-via', at, 'gpt-5.4', 'anthropic.messages', 0, null, 100, 80, 0, 2, null)
  ins.run('n-proto', 'r-proto', at, 'gpt-5.4', null, 0, 'go-worker-pool', 100, 80, 0, 2, null)
  ins.run('n-stream', 'r-stream', at, 'gpt-5.4', 'anthropic.messages', null, 'go-worker-pool', 100, 80, 0, 2, null)
  ins.run('n-all', 'r-all', at, 'gpt-5.4', null, null, null, 100, 80, 0, 2, null)
  ins.run('keep-api', 'r-api', at, 'gpt-5.4', 'anthropic.messages', 0, 'api-kernel', 20, 80, 0, 2, 'gpt-5.4')
  ins.run('keep-claude', 'r-claude', at, 'claude-sonnet-5', 'anthropic.messages', 0, null, 20, 80, 0, 2, null)
  ins.run('codex', 'r-codex', at, 'gpt-5.4', 'openai.responses', 1, 'codex-kernel', 100000, 80000, 0, 2000, null)

  const before = db.prepare(`SELECT SUM(${oldPrompt}) AS n FROM usage_logs`).get().n
  applyMigrations(db, { migrationsDir: migSrc })
  const after = db.prepare(`SELECT SUM(${newPrompt}) AS n FROM usage_logs`).get().n
  assert.equal(after, before)

  const cols = db
    .prepare('PRAGMA table_info(usage_logs)')
    .all()
    .map((r) => r.name)
  for (const c of ['web_search_requests', 'web_search_cost', 'price_source', 'price_version']) {
    assert.ok(cols.includes(c), `missing ${c}`)
  }

  const get = (id) => db.prepare('SELECT input_tokens, cache_read_tokens FROM usage_logs WHERE id = ?').get(id)
  assert.equal(get('n-via').input_tokens, 20)
  assert.equal(get('n-proto').input_tokens, 20)
  assert.equal(get('n-stream').input_tokens, 20)
  assert.equal(get('n-all').input_tokens, 20)
  assert.equal(get('keep-api').input_tokens, 20)
  assert.equal(get('keep-claude').input_tokens, 20)
  assert.equal(get('codex').input_tokens, 20000)
  // Earlier prunes were never recorded; existing rows only vouch for history from the oldest one.
  const pruned = db.prepare("SELECT value FROM settings WHERE key = 'usage_logs_pruned_through'").get()
  assert.equal(JSON.parse(pruned.value), at)
  db.close()
})

test('checksum mismatch on applied migration throws', () => {
  const migDir = path.join(tmp, 'migs')
  fs.mkdirSync(migDir, { recursive: true })
  fs.writeFileSync(path.join(migDir, '001_a.sql'), 'CREATE TABLE t1 (a TEXT);')
  const db = new DatabaseSync(path.join(tmp, 'x.db'))
  applyMigrations(db, { migrationsDir: migDir })
  fs.writeFileSync(path.join(migDir, '001_a.sql'), 'CREATE TABLE t1 (a TEXT, b TEXT);')
  assert.throws(() => applyMigrations(db, { migrationsDir: migDir }), /checksum mismatch/)
  db.close()
})

test('CRLF-applied checksum of the same SQL is accepted and rewritten', () => {
  const migDir = path.join(tmp, 'migs')
  fs.mkdirSync(migDir, { recursive: true })
  const lf = 'CREATE TABLE t1 (a TEXT);\n'
  const crlf = lf.replace(/\n/g, '\r\n')
  fs.writeFileSync(path.join(migDir, '001_a.sql'), lf)
  const db = new DatabaseSync(path.join(tmp, 'x.db'))
  applyMigrations(db, { migrationsDir: migDir })
  const crlfHash = crypto.createHash('sha256').update(crlf).digest('hex')
  db.prepare('UPDATE schema_migrations SET checksum = ? WHERE version = ?').run(crlfHash, '001')
  assert.doesNotThrow(() => applyMigrations(db, { migrationsDir: migDir }))
  const stored = db.prepare('SELECT checksum FROM schema_migrations WHERE version = ?').get('001').checksum
  assert.notEqual(stored, crlfHash)
  assert.equal(stored.length, 64)
  db.close()
})

test('new migration files apply in order and record checksums', () => {
  const migDir = path.join(tmp, 'migs')
  fs.mkdirSync(migDir, { recursive: true })
  fs.writeFileSync(path.join(migDir, '001_a.sql'), 'CREATE TABLE t1 (a TEXT);')
  const db = new DatabaseSync(path.join(tmp, 'x.db'))
  let applied = applyMigrations(db, { migrationsDir: migDir })
  assert.deepEqual(applied, ['001_a.sql'])
  fs.writeFileSync(path.join(migDir, '002_b.sql'), 'ALTER TABLE t1 ADD COLUMN b TEXT;')
  applied = applyMigrations(db, { migrationsDir: migDir })
  assert.deepEqual(applied, ['002_b.sql'])
  const rows = db.prepare('SELECT version, checksum FROM schema_migrations ORDER BY version').all()
  assert.equal(rows.length, 2)
  assert.ok(rows.every((r) => /^[0-9a-f]{64}$/.test(r.checksum)))
  db.close()
})

test('failed migration rolls back and is not recorded', () => {
  const migDir = path.join(tmp, 'migs')
  fs.mkdirSync(migDir, { recursive: true })
  fs.writeFileSync(path.join(migDir, '001_bad.sql'), 'CREATE TABLE ok1 (a TEXT); THIS IS NOT SQL;')
  const db = new DatabaseSync(path.join(tmp, 'x.db'))
  assert.throws(() => applyMigrations(db, { migrationsDir: migDir }), /001_bad\.sql failed/)
  const tables = db
    .prepare("SELECT name FROM sqlite_master WHERE type='table'")
    .all()
    .map((r) => r.name)
  assert.ok(!tables.includes('ok1'), 'rollback should drop partial table')
  assert.equal(db.prepare('SELECT COUNT(*) c FROM schema_migrations').get().c, 0)
  db.close()
})

test('KIN_DB_PATH env overrides path', () => {
  const custom = path.join(tmp, 'custom', 'my.db')
  process.env.KIN_DB_PATH = custom
  assert.equal(resolveDbPath({ dataDir: tmp }), custom)
  openDatabase({ dataDir: tmp })
  assert.equal(getDbPath(), custom)
  assert.ok(fs.existsSync(custom))
})

test('vacuumInto produces a consistent snapshot', () => {
  const db = openDatabase({ dataDir: tmp })
  db.prepare('INSERT INTO settings (key, value, updated_at) VALUES (?, ?, ?)').run(
    'k1',
    '"v1"',
    new Date().toISOString(),
  )
  const dest = path.join(tmp, 'backup', 'snap.db')
  vacuumInto(db, dest)
  const snap = new DatabaseSync(dest)
  const row = snap.prepare('SELECT value FROM settings WHERE key = ?').get('k1')
  assert.equal(row.value, '"v1"')
  snap.close()
})

test('withTransaction commits and rolls back', () => {
  const db = openDatabase({ dataDir: tmp })
  withTransaction(db, () => {
    db.prepare("INSERT INTO settings (key, value) VALUES ('a', '1')").run()
  })
  assert.ok(db.prepare("SELECT * FROM settings WHERE key='a'").get())
  assert.throws(
    () =>
      withTransaction(db, () => {
        db.prepare("INSERT INTO settings (key, value) VALUES ('b', '2')").run()
        throw new Error('boom')
      }),
    /boom/,
  )
  assert.equal(db.prepare("SELECT * FROM settings WHERE key='b'").get(), undefined)
})

test('withTransaction only runs inline for a real outer transaction', () => {
  const db = openDatabase({ dataDir: tmp })
  db.exec('BEGIN')
  withTransaction(db, () => {
    db.prepare("INSERT INTO settings (key, value) VALUES ('nested', '1')").run()
  })
  assert.equal(db.isTransaction, true)
  db.exec('ROLLBACK')
  assert.equal(db.prepare("SELECT * FROM settings WHERE key='nested'").get(), undefined)

  const closed = new DatabaseSync(':memory:')
  closed.close()
  let called = false
  assert.throws(
    () =>
      withTransaction(closed, () => {
        called = true
      }),
    /not open|closed/i,
  )
  assert.equal(called, false)
})

test('migration 048 leaves existing API endpoints opted out of risk review', () => {
  const src = path.resolve('src/lib/db/migrations')
  const oldDir = path.join(tmp, 'before048')
  fs.mkdirSync(oldDir)
  for (const file of fs.readdirSync(src)) {
    if (file.endsWith('.sql') && file < '048') fs.copyFileSync(path.join(src, file), path.join(oldDir, file))
  }
  const db = new DatabaseSync(':memory:')
  try {
    applyMigrations(db, { migrationsDir: oldDir })
    db.prepare(`INSERT INTO api_endpoints (id, name, base_url, created_at, updated_at)
      VALUES ('legacy', 'Legacy', 'https://api.anthropic.com', '2026-11-01', '2026-11-01')`).run()
    applyMigrations(db, { migrationsDir: src })
    assert.equal(
      db.prepare('SELECT risk_review_enabled FROM api_endpoints WHERE id = ?').get('legacy').risk_review_enabled,
      0,
    )
    assert.throws(() => db.prepare('UPDATE api_endpoints SET risk_review_enabled = 2').run(), /CHECK/)
    assert.doesNotThrow(() => applyMigrations(db, { migrationsDir: src }))
  } finally {
    db.close()
  }
})

test('migration 054 gives existing API keys an empty model allowlist (no limit)', () => {
  const src = path.resolve('src/lib/db/migrations')
  const oldDir = path.join(tmp, 'before054')
  fs.mkdirSync(oldDir)
  for (const file of fs.readdirSync(src)) {
    if (file.endsWith('.sql') && file < '054') fs.copyFileSync(path.join(src, file), path.join(oldDir, file))
  }
  const db = new DatabaseSync(':memory:')
  try {
    applyMigrations(db, { migrationsDir: oldDir })
    db.prepare(
      `INSERT INTO api_keys (id, name, key, created_at) VALUES ('legacy', 'Legacy', 'hmac:x', '2026-11-01')`,
    ).run()
    applyMigrations(db, { migrationsDir: src })
    assert.equal(db.prepare('SELECT allowed_models FROM api_keys WHERE id = ?').get('legacy').allowed_models, '[]')
    assert.throws(() => db.prepare('UPDATE api_keys SET allowed_models = NULL').run(), /NOT NULL/)
    assert.doesNotThrow(() => applyMigrations(db, { migrationsDir: src }))
  } finally {
    db.close()
  }
})

test('migration 042 adds image generation columns; old rows and prompt totals stay the same', () => {
  const src = path.join(process.cwd(), 'src/lib/db/migrations')
  const migSrc = path.join(tmp, 'mig042')
  fs.mkdirSync(migSrc, { recursive: true })
  for (const f of fs.readdirSync(src)) {
    if (f.endsWith('.sql') && f < '042') fs.copyFileSync(path.join(src, f), path.join(migSrc, f))
  }
  const db = new DatabaseSync(path.join(tmp, 'mig042.db'))
  applyMigrations(db, { migrationsDir: migSrc })
  db.prepare(`
    INSERT INTO usage_logs (id, request_id, created_at, model, input_tokens, cache_read_tokens, output_tokens, total_cost)
    VALUES ('old', 'r-old', '2026-10-01T00:00:00.000Z', 'gpt-6-luna', 100, 20, 5, 0.5)
  `).run()
  const prompt =
    'SELECT SUM(IFNULL(input_tokens, 0) + IFNULL(cache_read_tokens, 0) + IFNULL(cache_creation_tokens, 0)) AS n FROM usage_logs'
  const before = db.prepare(prompt).get().n
  fs.copyFileSync(
    path.join(src, '042_usage_logs_image_generation.sql'),
    path.join(migSrc, '042_usage_logs_image_generation.sql'),
  )
  applyMigrations(db, { migrationsDir: migSrc })
  assert.equal(db.prepare(prompt).get().n, before)
  const row = db
    .prepare(
      'SELECT image_model, image_usage, image_input_tokens, image_output_tokens, image_cost, total_cost FROM usage_logs WHERE id = ?',
    )
    .get('old')
  assert.deepEqual(
    { ...row },
    {
      image_model: null,
      image_usage: null,
      image_input_tokens: 0,
      image_output_tokens: 0,
      image_cost: null,
      total_cost: 0.5,
    },
  )
  db.close()
})

test('migration 067 upgrades pre-067 crag_shop_orders in place with NULL activation failure columns and idempotent checksums', () => {
  const src = path.resolve('src/lib/db/migrations')
  const oldDir = path.join(tmp, 'before067')
  fs.mkdirSync(oldDir)
  for (const file of fs.readdirSync(src)) {
    if (file.endsWith('.sql') && file < '067') fs.copyFileSync(path.join(src, file), path.join(oldDir, file))
  }
  const db = new DatabaseSync(':memory:')
  try {
    applyMigrations(db, { migrationsDir: oldDir })
    db.prepare(`INSERT INTO crag_shop_orders
      (order_id, owner, request_id, sku, payment_method, reserved_at, status, created_at, term, amount_minor, slot_limit,
       activation_vm_id, activation_fingerprint)
      VALUES ('legacy-pinned', 'panel:admin', 'req-067', 'quarter', 'alipay', 1, 'fulfilled', 1, '3m', 59900, 10,
              'vm-1', ?)`).run('a'.repeat(64))
    const applied = applyMigrations(db, { migrationsDir: src })
    assert.ok(applied.includes('067_crag_shop_activation_error.sql'))
    assert.deepEqual(applyMigrations(db, { migrationsDir: src }), [])
    const row = db
      .prepare(
        'SELECT activation_error_code, activation_error_recovery, activation_request_id FROM crag_shop_orders WHERE order_id = ?',
      )
      .get('legacy-pinned')
    assert.deepEqual(
      { ...row },
      { activation_error_code: null, activation_error_recovery: null, activation_request_id: null },
    )
  } finally {
    db.close()
  }
})

test('migration 073 / pg 010 backfill api_endpoints body_policy to caller and keep persona selectable', () => {
  const src = path.resolve('src/lib/db/migrations')
  const pg010 = path.resolve('src/lib/db/pg/pg-migrations/010_api_endpoint_body_policy_default.sql')
  const oldDir = path.join(tmp, 'before073')
  fs.mkdirSync(oldDir, { recursive: true })
  for (const file of fs.readdirSync(src)) {
    if (file.endsWith('.sql') && file < '073') fs.copyFileSync(path.join(src, file), path.join(oldDir, file))
  }
  const db = new DatabaseSync(':memory:')
  try {
    applyMigrations(db, { migrationsDir: oldDir })
    db.prepare(`INSERT INTO api_endpoints (id, name, base_url, created_at, updated_at)
      VALUES ('ep_old_default', 'Old Default', 'https://api.anthropic.com', '2026-11-27', '2026-11-27')`).run()
    db.prepare(`INSERT INTO api_endpoints (id, name, base_url, created_at, updated_at, body_policy)
      VALUES ('ep_old_caller', 'Old Caller', 'https://api.anthropic.com', '2026-11-27', '2026-11-27', 'caller')`).run()
    assert.equal(
      db.prepare('SELECT body_policy FROM api_endpoints WHERE id = ?').get('ep_old_default').body_policy,
      'persona',
    )

    const applied = applyMigrations(db, { migrationsDir: src })
    assert.ok(applied.includes('073_api_endpoint_body_policy_default.sql'))
    assert.deepEqual(applyMigrations(db, { migrationsDir: src }), [])
    assert.equal(
      db.prepare('SELECT body_policy FROM api_endpoints WHERE id = ?').get('ep_old_default').body_policy,
      'caller',
    )
    assert.equal(
      db.prepare('SELECT body_policy FROM api_endpoints WHERE id = ?').get('ep_old_caller').body_policy,
      'caller',
    )

    // Turning persona injection back on explicitly stays allowed by CHECK constraint
    db.prepare(`UPDATE api_endpoints SET body_policy = 'persona' WHERE id = 'ep_old_default'`).run()
    assert.equal(
      db.prepare('SELECT body_policy FROM api_endpoints WHERE id = ?').get('ep_old_default').body_policy,
      'persona',
    )

    const pg010Sql = fs.readFileSync(pg010, 'utf8')
    assert.match(pg010Sql, /ALTER TABLE api_endpoints[\s\S]*ALTER COLUMN body_policy SET DEFAULT 'caller'/i)
    assert.match(pg010Sql, /UPDATE api_endpoints[\s\S]*SET body_policy = 'caller'/i)
  } finally {
    db.close()
  }
})

test('slot-code helpers format, parse, and canonicalize across anthropic/openai/gemini', () => {
  assert.equal(formatSlotCode('anthropic', 1), 'vm-a-01')
  assert.equal(formatSlotCode('claude', 12), 'vm-a-12')
  assert.equal(formatSlotCode('openai', 3), 'vm-c-03')
  assert.equal(formatSlotCode('codex', 105), 'vm-c-105')
  assert.equal(formatSlotCode('gemini', 1), 'g-01')
  assert.equal(formatSlotCode('gemini', 0), null)
  assert.equal(formatSlotCode('unknown', 1), null)

  assert.deepEqual(parseSlotCode('vm-a-01'), { provider: 'anthropic', seq: 1 })
  assert.deepEqual(parseSlotCode('VM-C-14'), { provider: 'openai', seq: 14 })
  assert.deepEqual(parseSlotCode('g-09'), { provider: 'gemini', seq: 9 })
  assert.equal(parseSlotCode('vm-01'), null)
  assert.equal(parseSlotCode('g-00'), null)

  assert.equal(canonicalSlotId('vm-01', 'anthropic'), 'vm-01')
  assert.equal(canonicalSlotId('gemini-abc123', 'gemini'), 'gemini:gemini-abc123')
  assert.equal(canonicalSlotId('gemini:gemini-abc123', 'gemini'), 'gemini:gemini-abc123')
  assert.equal(rawIdFromSlotId('gemini:gemini-abc123'), 'gemini-abc123')
  assert.equal(parseVmIndex('vm-07'), 7)
  assert.equal(parseVmIndex('vm-a-12'), 12)
  assert.equal(parseVmIndex('custom'), null)

  // Legacy default VM name detection & migration resolution
  for (const legacy of ['', '   ', null, undefined, '01', '31', 'vm-01', 'VM-31']) {
    assert.equal(isLegacyDefaultVmName(legacy, 'vm-01'), true, `expected legacy default: ${String(legacy)}`)
  }
  assert.equal(isLegacyDefaultVmName('MyCustomId', 'mycustomid'), true)
  for (const custom of ['公司主力', '主号-Pro', 'prod-1', 'team-us', 'vm-a-01', 'vm-c-01']) {
    assert.equal(isLegacyDefaultVmName(custom, 'vm-01'), false, `expected custom name preserved: ${custom}`)
  }
  assert.equal(resolveMigratedVmName('', 'vm-01', 'vm-a-01'), 'vm-a-01')
  assert.equal(resolveMigratedVmName('01', 'vm-01', 'vm-a-01'), 'vm-a-01')
  assert.equal(resolveMigratedVmName('31', 'vm-31', 'vm-c-01'), 'vm-c-01')
  assert.equal(resolveMigratedVmName('vm-01', 'vm-01', 'vm-a-01'), 'vm-a-01')
  assert.equal(resolveMigratedVmName('VM-31', 'vm-31', 'vm-c-01'), 'vm-c-01')
  assert.equal(resolveMigratedVmName('公司主力', 'vm-01', 'vm-a-01'), '公司主力')
  assert.equal(resolveMigratedVmName('prod-1', 'vm-31', 'vm-c-01'), 'prod-1')
  assert.equal(resolveMigratedVmName('01', 'vm-01', null), '01')
})

test('createSlotIdentityRegistry allocates monotonic codes, preserves historical codes on inactive/migrate, and backfills deterministically', () => {
  const db = openDatabase({ dataDir: tmp })
  const reg = createSlotIdentityRegistry({ db })

  // Deterministic backfill across mixed unsorted VMs + Gemini envs
  const res = reg.backfillSlots({
    vms: [
      { id: 'vm-10', platform: 'anthropic', email: 'c2@example.com', created_at: '2026-01-02T00:00:00.000Z' },
      { id: 'vm-02', platform: 'anthropic', email: 'c1@example.com', created_at: '2026-01-01T00:00:00.000Z' },
      {
        id: 'vm-31',
        platform: 'openai',
        codex_kernel: true,
        codex: { email: 'o1@example.com' },
        created_at: '2026-01-01T00:00:00.000Z',
      },
    ],
    geminiEnvs: [
      { id: 'gemini-bbbbbbbbbbbbbbbbbbbbbbbb', slot: 2, name: 'Gem B', account: { principal_email: 'g2@example.com' } },
      { id: 'gemini-aaaaaaaaaaaaaaaaaaaaaaaa', slot: 0, name: 'Gem A', account: { email: 'g1@example.com' } },
    ],
  })
  assert.equal(res.ensured, 5)
  assert.equal(reg.getBySlotId('vm-02')?.slot_code, 'vm-a-01')
  assert.equal(reg.getBySlotId('vm-10')?.slot_code, 'vm-a-02')
  assert.equal(reg.getBySlotId('vm-31')?.slot_code, 'vm-c-01')
  assert.equal(reg.getBySlotId('gemini:gemini-aaaaaaaaaaaaaaaaaaaaaaaa')?.slot_code, 'g-01')
  assert.equal(reg.getByRawId('gemini-bbbbbbbbbbbbbbbbbbbbbbbb')?.slot_code, 'g-02')

  // Repeated backfill is idempotent and never alters existing slot codes
  reg.backfillSlots({
    vms: [
      { id: 'vm-02', platform: 'anthropic', email: 'c1@example.com' },
      { id: 'vm-10', platform: 'anthropic', email: 'c2@example.com' },
    ],
    geminiEnvs: [{ id: 'gemini-aaaaaaaaaaaaaaaaaaaaaaaa', slot: 0 }],
  })
  assert.equal(reg.getBySlotId('vm-02')?.slot_code, 'vm-a-01')
  assert.equal(reg.getBySlotId('vm-10')?.slot_code, 'vm-a-02')

  // Marking inactive keeps old row & code resolvable; new slot allocates monotonic vm-a-03
  assert.equal(reg.markSlotInactive('vm-10'), true)
  const inactiveRow = reg.getBySlotId('vm-10')
  assert.equal(inactiveRow?.active, false)
  assert.equal(inactiveRow?.slot_code, 'vm-a-02')
  const vmNew = reg.ensureSlot({ rawId: 'vm-11', provider: 'anthropic', email: 'c3@example.com' })
  assert.equal(vmNew.slot_code, 'vm-a-03')
  assert.equal(vmNew.slot_seq, 3)

  // Metadata sync updates email without wiping when null unless clearEmail=true
  reg.syncSlotMetadata({ rawId: 'vm-11', provider: 'anthropic', email: null })
  assert.equal(reg.getBySlotId('vm-11')?.email, 'c3@example.com')
  reg.syncSlotMetadata({ rawId: 'vm-11', provider: 'anthropic', email: 'c3-updated@example.com', displayName: '11' })
  assert.equal(reg.getBySlotId('vm-11')?.email, 'c3-updated@example.com')
  assert.equal(reg.getBySlotId('vm-11')?.display_name, '11')
  // clearEmail: true works even when `email` parameter is omitted (D2)
  reg.syncSlotMetadata({ rawId: 'vm-11', provider: 'anthropic', clearEmail: true })
  assert.equal(reg.getBySlotId('vm-11')?.email, null)
  assert.equal(reg.getBySlotId('vm-11')?.display_name, '11')

  // Gemini re-import migration preserves g-01 on BOTH old inactive row (for logs) and new active row!
  const { oldSlot, newSlot } = reg.migrateGeminiSlot({
    oldRawId: 'gemini-aaaaaaaaaaaaaaaaaaaaaaaa',
    newRawId: 'gemini-cccccccccccccccccccccccc',
    email: 'g1-new@example.com',
  })
  assert.equal(oldSlot?.active, false)
  assert.equal(oldSlot?.slot_code, 'g-01')
  assert.equal(newSlot?.active, true)
  assert.equal(newSlot?.slot_code, 'g-01')
  assert.equal(newSlot?.slot_seq, 1)
  assert.equal(newSlot?.email, 'g1-new@example.com')
  assert.equal(reg.listActive('gemini').length, 2)
  assert.equal(reg.getCounters().gemini, 2)
})

test('backfillSlots honors pre-existing persisted slot_code/slot_seq without drift across DB rebuilds', () => {
  const db = openDatabase({ dataDir: tmp })
  const reg = createSlotIdentityRegistry({ db })

  const res = reg.backfillSlots({
    vms: [
      { id: 'vm-01', platform: 'anthropic', slot_code: 'vm-a-05', email: 'a5@example.com' },
      { id: 'vm-02', platform: 'anthropic', email: 'a6@example.com' },
      { id: 'vm-10', platform: 'openai', codex_kernel: true, email: 'c2@example.com' },
      { id: 'vm-11', platform: 'openai', codex_kernel: true, slot_seq: 1, email: 'c1@example.com' },
    ],
    geminiEnvs: [
      { id: 'gemini-111111111111111111111111', slot: 0, name: 'G Unnumbered' },
      { id: 'gemini-222222222222222222222222', slot: 1, name: 'G Persisted', slot_code: 'g-04' },
    ],
  })

  assert.equal(res.ensured, 6)
  assert.equal(reg.getBySlotId('vm-01')?.slot_code, 'vm-a-05')
  assert.equal(reg.getBySlotId('vm-01')?.slot_seq, 5)
  assert.equal(reg.getBySlotId('vm-02')?.slot_code, 'vm-a-06')
  assert.equal(reg.getBySlotId('vm-02')?.slot_seq, 6)
  // Persisted seq=1 on vm-11 is reserved in Pass 1 before vm-10 allocates seq=2 in Pass 2
  assert.equal(reg.getBySlotId('vm-11')?.slot_code, 'vm-c-01')
  assert.equal(reg.getBySlotId('vm-10')?.slot_code, 'vm-c-02')
  // Persisted g-04 is reserved before unnumbered env allocates g-05
  assert.equal(reg.getByRawId('gemini-222222222222222222222222')?.slot_code, 'g-04')
  assert.equal(reg.getByRawId('gemini-111111111111111111111111')?.slot_code, 'g-05')
  assert.deepEqual(reg.getCounters(), { anthropic: 6, openai: 2, gemini: 5 })
})

test('deriveCredentialKey produces deterministic secret-free keys across all 3 providers', () => {
  assert.equal(
    deriveCredentialKey({ provider: 'anthropic', accountUuid: 'uuid-a1', email: 'a@test.com' }),
    'claude:uuid-a1',
  )
  const apiKeyKey = deriveCredentialKey({
    provider: 'anthropic',
    authMethod: 'apikey',
    secretMaterial: 'sk-ant-api03-very-secret-value',
  })
  assert.match(apiKeyKey, /^claude:key:[0-9a-f]{16}$/)
  assert.ok(!apiKeyKey.includes('very-secret'))
  assert.equal(
    deriveCredentialKey({ provider: 'openai', chatgptAccountId: 'acct-123', email: 'o@test.com' }),
    'openai:acct-123',
  )
  assert.equal(
    deriveCredentialKey({ provider: 'gemini', googleSub: '108899', email: 'G@Test.com' }),
    'gemini:sub:108899',
  )
  assert.equal(deriveCredentialKey({ provider: 'gemini', email: 'G@Test.com' }), 'gemini:email:g@test.com')
  const gemKey = deriveCredentialKey({ provider: 'gemini', authMethod: 'api_key', secretMaterial: 'AIzaSySecret123' })
  assert.match(gemKey, /^gemini:key:[0-9a-f]{16}$/)
  assert.ok(!gemKey.includes('AIzaSy'))
})

test('createCredentialLifecycleTracker tracks load, active_ms, requests, attempt errors, swaps, Gemini migrations, backfill, and DB persistence', async () => {
  const db = openDatabase({ dataDir: tmp })
  const slotRegistry = createSlotIdentityRegistry({ db })
  slotRegistry.ensureSlot({ rawId: 'vm-01', provider: 'anthropic', email: 'u1@example.com' })
  slotRegistry.ensureSlot({ rawId: 'gemini-old111111111111111111111', provider: 'gemini', email: 'g1@example.com' })

  const tracker = createCredentialLifecycleTracker({ db, slotRegistry, flushIntervalMs: 0 })
  try {
    const t0 = '2026-12-01T00:00:00.000Z'
    const t1 = '2026-12-01T00:01:00.000Z' // +60s
    const t2 = '2026-12-01T00:03:00.000Z' // +180s
    const t3 = '2026-12-01T00:04:00.000Z' // +240s
    const t4 = '2026-12-01T00:05:00.000Z' // +300s

    // 1. Normal load
    const lc1 = tracker.onCredentialLoaded({
      slotId: 'vm-01',
      provider: 'anthropic',
      credentialKey: 'claude:uuid-1',
      authMethod: 'oauth',
      externalAccountId: 'uuid-1',
      email: 'u1@example.com',
      loadedAt: t0,
      state: 'ok',
    })
    assert.equal(lc1.slot_code, 'vm-a-01')
    assert.equal(lc1.status, 'active')
    assert.equal(lc1.loaded_at, t0)

    // Same credential reload updates metadata without splitting lifecycle
    const lc1Same = tracker.onCredentialLoaded({
      slotId: 'vm-01',
      provider: 'anthropic',
      credentialKey: 'claude:uuid-1',
      email: 'u1-renamed@example.com',
      loadedAt: t1,
    })
    assert.equal(lc1Same.lifecycle_id, lc1.lifecycle_id)
    assert.equal(lc1Same.email, 'u1-renamed@example.com')

    // 2. State transitions accumulate active_ms accurately (60s healthy -> 120s unhealthy -> 60s healthy = 120s active)
    tracker.onCredentialStateChange({ slotId: 'vm-01', isHealthy: false, state: 'cooldown', at: t1 })
    tracker.onCredentialStateChange({ slotId: 'vm-01', isHealthy: true, state: 'ok', at: t2 })
    tracker.onCredentialRefresh({ slotId: 'vm-01', ok: true, at: t2 })
    tracker.onCredentialRefresh({ slotId: 'vm-01', ok: false, at: t2 })

    // 3. Requests & attempt errors
    tracker.recordRequest({
      vm_id: 'vm-01',
      status: 200,
      upstream_status: 200,
      input_tokens: 1000,
      output_tokens: 250,
      cache_read_tokens: 500,
      cache_creation_tokens: 100,
      total_cost: 0.12,
      actual_cost: 0.15,
      duration_ms: 800,
      first_token_ms: 200,
      created_at: t2,
    })
    tracker.recordRequest({
      vm_id: 'vm-01',
      status: 529,
      upstream_status: 529,
      error_code: 'overloaded',
      duration_ms: 400,
      created_at: t3,
    })
    tracker.recordAttemptError({ slotId: 'vm-01', statusCode: 429, at: t3 })

    // Verify live summary before flush
    const liveBeforeFlush = tracker.getSlotLifecycleSummary('vm-01', Date.parse(t3))
    assert.equal(liveBeforeFlush.requests, 2)
    assert.equal(liveBeforeFlush.success_requests, 1)
    assert.equal(liveBeforeFlush.error_requests, 1)
    assert.equal(liveBeforeFlush.attempt_errors, 1)
    assert.equal(liveBeforeFlush.status_429_count, 1)
    assert.equal(liveBeforeFlush.status_529_count, 1)
    assert.equal(liveBeforeFlush.status_5xx_count, 1)
    assert.equal(liveBeforeFlush.total_tokens, 1850)
    assert.equal(liveBeforeFlush.avg_duration_ms, 600)
    assert.equal(liveBeforeFlush.avg_ttft_ms, 200)
    assert.equal(liveBeforeFlush.active_ms, 120_000)
    assert.equal(liveBeforeFlush.total_ms, 240_000)
    assert.equal(liveBeforeFlush.refresh_count, 1)
    assert.equal(liveBeforeFlush.refresh_fail_count, 1)

    // 4. Flush to SQLite and verify zero double-counting
    await tracker.flush()
    const repo = new CredentialLifecyclesRepo(db)
    const persisted = repo.get(lc1.lifecycle_id)
    assert.equal(persisted.requests, 2)
    assert.equal(persisted.active_ms, 60_000) // 60s settled on cooldown; second healthy window still open in active_since
    assert.equal(persisted.status_429_count, 1)
    assert.equal(persisted.total_cost, 0.12)

    // 5. Credential swap on same slot closes old lifecycle and opens new one
    const lc2 = tracker.onCredentialLoaded({
      slotId: 'vm-01',
      provider: 'anthropic',
      credentialKey: 'claude:uuid-2',
      email: 'u2@example.com',
      loadedAt: t3,
    })
    assert.notEqual(lc2.lifecycle_id, lc1.lifecycle_id)
    tracker.recordRequest({
      vm_id: 'vm-01',
      status: 200,
      input_tokens: 500,
      output_tokens: 100,
      total_cost: 0.05,
      actual_cost: 0.05,
      duration_ms: 300,
      first_token_ms: 100,
      created_at: t4,
    })
    await tracker.flush()

    const detail = tracker.getSlotLifecycleDetail('vm-01', { nowMs: Date.parse(t4) })
    assert.equal(detail.credential_lifecycle?.lifecycle_id, lc2.lifecycle_id)
    assert.equal(detail.credential_lifecycle?.requests, 1)
    assert.equal(detail.credential_aggregate?.lifecycles_count, 1)
    assert.equal(detail.credential_aggregate?.requests, 1)
    assert.equal(detail.credential_history.length, 1)
    assert.equal(detail.credential_history[0].lifecycle_id, lc1.lifecycle_id)
    assert.equal(detail.credential_history[0].status, 'swapped')
    assert.equal(detail.credential_history[0].active_ms, 120_000)
    assert.equal(detail.credential_history[0].requests, 2)

    // 6. Gemini migration: same credential moves seamlessly; different credential closes old & opens new
    const gem1 = tracker.onCredentialLoaded({
      slotId: 'gemini:gemini-old111111111111111111111',
      provider: 'gemini',
      credentialKey: 'gemini:email:g1@example.com',
      email: 'g1@example.com',
      loadedAt: t0,
    })
    tracker.recordRequest({
      vm_id: 'gemini:gemini-old111111111111111111111',
      status: 200,
      input_tokens: 300,
      output_tokens: 100,
      total_cost: 0.01,
      duration_ms: 200,
      created_at: t1,
    })
    slotRegistry.migrateGeminiSlot({
      oldRawId: 'gemini-old111111111111111111111',
      newRawId: 'gemini-new222222222222222222222',
      email: 'g1@example.com',
    })
    const gemMoved = tracker.onGeminiMigrated({
      oldRawId: 'gemini-old111111111111111111111',
      newRawId: 'gemini-new222222222222222222222',
      email: 'g1@example.com',
      at: t2,
    })
    assert.equal(gemMoved.lifecycle_id, gem1.lifecycle_id)
    assert.equal(gemMoved.slot_id, 'gemini:gemini-new222222222222222222222')
    assert.equal(gemMoved.requests, 1)
    await tracker.flush()

    // Restart hydration preserves active lifecycles without duplicating on backfill
    const tracker2 = createCredentialLifecycleTracker({ db, slotRegistry, flushIntervalMs: 0 })
    assert.equal(tracker2.getSlotLifecycleSummary('vm-01')?.lifecycle_id, lc2.lifecycle_id)
    assert.equal(
      tracker2.getSlotLifecycleSummary('gemini:gemini-new222222222222222222222')?.lifecycle_id,
      gem1.lifecycle_id,
    )
    const bf1 = tracker2.backfillExistingSlots({
      vms: [
        { id: 'vm-01', has_token: true, account_uuid: 'uuid-2', email: 'u2@example.com' },
        {
          id: 'vm-03',
          has_token: true,
          platform: 'openai',
          codex_kernel: true,
          org_uuid: 'cgpt-3',
          email: 'o3@example.com',
        },
        { id: 'vm-04', has_token: true, refresh_error: 'oauth_revoked' },
      ],
      geminiEnvs: [
        {
          id: 'gemini-new222222222222222222222',
          auth_state: 'authorized',
          account: { state: 'ok', email: 'g1@example.com' },
        },
      ],
    })
    assert.equal(bf1.seeded, 1) // only vm-03; vm-01 & gemini already active, vm-04 revoked
    const bf2 = tracker2.backfillExistingSlots({
      vms: [{ id: 'vm-03', has_token: true, platform: 'openai', codex_kernel: true, org_uuid: 'cgpt-3' }],
    })
    assert.equal(bf2.seeded, 0)

    // D1: list() accepts both camelCase (slotId/credentialKey) and snake_case (slot_id/credential_key)
    const filteredSnake = tracker2.listLifecycles({ slot_id: 'vm-01', credential_key: 'claude:uuid-2' })
    assert.equal(filteredSnake.total, 1)
    assert.equal(filteredSnake.items[0]?.lifecycle_id, lc2.lifecycle_id)

    // D3: recordRequest auto-open infers Codex/OpenAI provider from slotRegistry, usage_account_id prefix, or via
    slotRegistry.ensureSlot({ rawId: 'vm-31', provider: 'openai', email: 'codex31@example.com' })
    tracker2.recordRequest({
      vm_id: 'vm-31',
      status: 200,
      input_tokens: 100,
      output_tokens: 50,
      created_at: t4,
    })
    assert.equal(tracker2.getSlotLifecycleSummary('vm-31')?.provider, 'openai')
    tracker2.recordRequest({
      vm_id: 'vm-32',
      usage_account_id: 'openai:acct-32',
      status: 200,
      input_tokens: 80,
      output_tokens: 20,
      created_at: t4,
    })
    assert.equal(tracker2.getSlotLifecycleSummary('vm-32')?.provider, 'openai')
    assert.equal(tracker2.getSlotLifecycleSummary('vm-32')?.credential_key, 'openai:acct-32')
    tracker2.recordRequest({
      vm_id: 'vm-33',
      via: 'codex-search',
      account_id: 'acct-33',
      status: 200,
      created_at: t4,
    })
    assert.equal(tracker2.getSlotLifecycleSummary('vm-33')?.provider, 'openai')
    assert.equal(tracker2.getSlotLifecycleSummary('vm-33')?.credential_key, 'openai:acct-33')

    await tracker2.stop()
  } finally {
    await tracker.stop()
  }
})

test('PostgreSQL UNNEST batch helpers and tracker PG async flush + error recovery work with 0 Atomics.wait', async () => {
  const queries = []
  let failNext = false
  const mockPgPool = {
    async query(sql, params) {
      if (failNext) {
        failNext = false
        throw new Error('simulated pg transient error')
      }
      queries.push({ sql, params })
      return { rows: [], rowCount: 1 }
    },
  }

  // Slot identities UNNEST (10 array columns)
  const slotCount = await upsertSlotIdentitiesBatchPgAsync(mockPgPool, [
    { slot_id: 'vm-01', raw_id: 'vm-01', provider: 'anthropic', slot_seq: 1, slot_code: 'vm-a-01', email: 'a@b.com' },
  ])
  assert.equal(slotCount, 1)
  assert.equal(queries.at(-1).params.length, 10)
  assert.match(queries.at(-1).sql, /INSERT INTO slot_identities[\s\S]*UNNEST/i)

  // Credential lifecycles UNNEST structural (44 cols) & deltas (26 cols)
  const structCount = await upsertCredentialLifecyclesBatchPgAsync(mockPgPool, [
    { lifecycle_id: 'lc-pg-1', credential_key: 'openai:acc-1', provider: 'openai', slot_id: 'vm-31' },
  ])
  assert.equal(structCount, 1)
  assert.equal(queries.at(-1).params.length, 44)
  assert.match(queries.at(-1).sql, /INSERT INTO credential_lifecycles[\s\S]*UNNEST/i)

  // Credential lifecycle events UNNEST batch insert (15 cols, ON CONFLICT DO NOTHING)
  const evCount = await insertCredentialLifecycleEventsBatchPgAsync(mockPgPool, [
    {
      event_id: 'ev-1',
      idempotency_key: 'idem-1',
      lifecycle_id: 'lc-pg-1',
      provider: 'openai',
      slot_id: 'vm-31',
      event_type: 'auto_close_scheduled',
      reason: 'oauth_revoked',
      detail: 'Bearer sk-ant-secret1234567890 failed',
    },
    {
      event_id: 'ev-2',
      idempotency_key: 'idem-1',
      lifecycle_id: 'lc-pg-1',
      provider: 'openai',
      slot_id: 'vm-31',
      event_type: 'auto_close_scheduled',
    },
  ])
  assert.equal(evCount, 1)
  assert.equal(queries.at(-1).params.length, 15)
  assert.match(queries.at(-1).sql, /INSERT INTO credential_lifecycle_events[\s\S]*UNNEST[\s\S]*ON CONFLICT DO NOTHING/i)
  assert.equal(queries.at(-1).params[0].length, 1) // deduped by idempotency_key before UNNEST
  assert.doesNotMatch(String(queries.at(-1).params[11][0]), /sk-ant-secret/)

  const deltaCount = await applyCredentialLifecycleDeltasPgAsync(mockPgPool, [
    { lifecycle_id: 'lc-pg-1', requests: 2, input_tokens: 100, total_cost: 0.02 },
    { lifecycle_id: 'lc-pg-1', requests: 3, input_tokens: 50, total_cost: 0.03 },
  ])
  assert.equal(deltaCount, 1) // merged by lifecycle_id!
  assert.equal(queries.at(-1).params.length, 26)
  assert.deepEqual(queries.at(-1).params[7], [5]) // requests = 2 + 3
  assert.deepEqual(queries.at(-1).params[16], [150]) // input_tokens = 100 + 50

  // D1: listCredentialLifecyclesPgAsync honors both snake_case and camelCase filter keys + dead/ILIKE/owner/sort
  await listCredentialLifecyclesPgAsync(mockPgPool, {
    slot_id: 'vm-31',
    credential_key: 'openai:acc-1',
    provider: 'openai',
    status: 'active',
  })
  const pgListQuery = queries.at(-1)
  assert.match(pgListQuery.sql, /slot_id = \$2/)
  assert.match(pgListQuery.sql, /credential_key = \$3/)
  assert.deepEqual(pgListQuery.params.slice(0, 4), ['openai', 'vm-31', 'openai:acc-1', 'active'])

  await listCredentialLifecyclesPgAsync(mockPgPool, {
    status: 'dead',
    ownerUserId: 'tenant-1',
    q: 'alice',
    sort: 'ended_at_desc',
  })
  const pgDeadQuery = queries.at(-1)
  assert.match(pgDeadQuery.sql, /status = ANY\(\$1::text\[\]\)/)
  assert.match(pgDeadQuery.sql, /owner_user_id = \$2/)
  assert.match(pgDeadQuery.sql, /ILIKE \$3/)
  assert.match(pgDeadQuery.sql, /ORDER BY CASE WHEN ended_at IS NULL/)
  assert.deepEqual(pgDeadQuery.params.slice(0, 3), [['revoked', 'banned'], 'tenant-1', '%alice%'])

  await summarizeCredentialLifecyclesPgAsync(mockPgPool, { ownerUserId: 'tenant-1', status: 'revoked' })
  const pgSummarySql = queries
    .slice(-2)
    .map((q) => q.sql)
    .join('\n')
  assert.match(pgSummarySql, /GROUP BY provider, status/)
  assert.doesNotMatch(pgSummarySql, /status =/)

  await queryCredentialLifecycleEventsPgAsync(mockPgPool, {
    ownerUserId: 'tenant-1',
    eventType: 'revoked,banned',
    q: 'org',
  })
  const pgEventListSql = queries
    .slice(-3)
    .map((q) => q.sql)
    .join('\n')
  assert.match(pgEventListSql, /credential_lifecycle_events/)
  assert.match(pgEventListSql, /event_type = ANY/)
  assert.match(pgEventListSql, /ILIKE/)

  // Tracker with mock PG pool: recovers cleanly from transient flush error without losing live stats
  const db = openDatabase({ dataDir: tmp })
  const pgTracker = createCredentialLifecycleTracker({ db, pgPool: mockPgPool, flushIntervalMs: 0 })
  pgTracker.onCredentialLoaded({
    slotId: 'vm-31',
    provider: 'openai',
    credentialKey: 'openai:acc-pg',
    email: 'pg@example.com',
  })
  pgTracker.recordRequest({ vm_id: 'vm-31', status: 200, input_tokens: 400, output_tokens: 100, total_cost: 0.04 })

  failNext = true
  await assert.rejects(() => pgTracker.flush(), /simulated pg transient error/)
  assert.equal(pgTracker.getSlotLifecycleSummary('vm-31')?.requests, 1)
  assert.equal(pgTracker.pendingCounts().pendingStructural, 1)
  assert.equal(pgTracker.pendingCounts().pendingDeltas, 1)

  const flushed = await pgTracker.flush()
  assert.deepEqual(flushed, { structural: 1, deltas: 1, events: 1 })
  assert.equal(pgTracker.pendingCounts().pendingStructural, 0)
  assert.equal(pgTracker.pendingCounts().pendingDeltas, 0)
  assert.equal(pgTracker.pendingCounts().pendingEvents, 0)
  await pgTracker.stop()
})

test('credential lifecycles 084 metadata, owner_user_id tenant isolation & backfill, summary overlay, events dedup, banned status, and multicast ended listeners', async () => {
  const db = openDatabase({ dataDir: tmp })
  const slotRegistry = createSlotIdentityRegistry({ db })
  slotRegistry.ensureSlot({ rawId: 'vm-11', provider: 'anthropic', email: 'alice@tenant-a.test' })
  slotRegistry.ensureSlot({ rawId: 'vm-21', provider: 'openai', email: 'bob@tenant-b.test' })
  slotRegistry.ensureSlot({ rawId: 'gemini-aaa111111111111111111111', provider: 'gemini', email: 'gem@tenant-a.test' })

  // Seed historical rows without owner_user_id + live vms/gemini_environment_owners to verify idempotent backfill
  const nowIso = '2026-12-01T00:00:00.000Z'
  db.prepare(
    `INSERT INTO vms (id, name, status, vm_json, owner_user_id, created_at, updated_at)
     VALUES (?, ?, ?, ?, ?, ?, ?)`,
  ).run('vm-legacy', 'vm-a-99', 'running', '{}', 'tenant-a', nowIso, nowIso)
  db.prepare(
    `INSERT INTO gemini_environment_owners (env_id, owner_user_id, created_at)
     VALUES (?, ?, ?)`,
  ).run('gemini-legacy11111111111111111', 'tenant-b', nowIso)

  const repo = new CredentialLifecyclesRepo(db)
  repo.upsertStructural({
    lifecycle_id: 'lc-legacy-vm',
    credential_key: 'claude:legacy-1',
    provider: 'anthropic',
    slot_id: 'vm-legacy',
    email: 'legacy@tenant-a.test',
    status: 'deleted',
    loaded_at: '2026-11-30T00:00:00.000Z',
    ended_at: '2026-11-30T06:00:00.000Z',
    end_reason: 'vm_deleted',
  })
  repo.upsertStructural({
    lifecycle_id: 'lc-legacy-gem',
    credential_key: 'gemini:email:legacy@tenant-b.test',
    provider: 'gemini',
    slot_id: 'gemini:gemini-legacy11111111111111111',
    email: 'legacy@tenant-b.test',
    status: 'revoked',
    loaded_at: '2026-11-30T01:00:00.000Z',
    ended_at: '2026-11-30T05:00:00.000Z',
    end_reason: 'reauth_required',
  })

  // Creating tracker runs best-effort backfillMissingOwnerUserIds automatically
  const tracker = createCredentialLifecycleTracker({ db, slotRegistry, flushIntervalMs: 0 })
  try {
    assert.equal(repo.get('lc-legacy-vm')?.owner_user_id, 'tenant-a')
    assert.equal(repo.get('lc-legacy-gem')?.owner_user_id, 'tenant-b')

    // Multicast addEndedListener + coexistence with setEndedListener
    const legacyHits = []
    const multiHitsA = []
    const multiHitsB = []
    tracker.setEndedListener((ev) => legacyHits.push(ev))
    const unsubA = tracker.addEndedListener((ev) => multiHitsA.push(ev))
    tracker.addEndedListener((ev) => {
      multiHitsB.push(ev)
      throw new Error('listener error must not break others')
    })

    // Load credentials with metadata & owner_user_id
    const lcA = tracker.onCredentialLoaded({
      slotId: 'vm-11',
      provider: 'anthropic',
      credentialKey: 'claude:acc-a1',
      email: 'alice@tenant-a.test',
      ownerUserId: 'tenant-a',
      loadSource: 'cookie',
      actor: 'user:tenant-a',
      loadedAt: '2026-12-02T00:00:00.000Z',
    })
    assert.equal(lcA.owner_user_id, 'tenant-a')
    assert.equal(lcA.load_source, 'cookie')
    assert.equal(lcA.actor, 'user:tenant-a')

    // Explicit reimport of same credential emits 'reimported'
    tracker.onCredentialLoaded({
      slotId: 'vm-11',
      provider: 'anthropic',
      credentialKey: 'claude:acc-a1',
      email: 'alice@tenant-a.test',
      ownerUserId: 'tenant-a',
      loadSource: 'oauth',
      actor: 'user:tenant-a',
      loadedAt: '2026-12-02T00:05:00.000Z',
    })

    // OpenAI slot owned by tenant-b
    tracker.onCredentialLoaded({
      slotId: 'vm-21',
      provider: 'openai',
      credentialKey: 'openai:acc-b1',
      email: 'bob@tenant-b.test',
      ownerUserId: 'tenant-b',
      loadSource: 'codex_import',
      actor: 'admin:root',
      loadedAt: '2026-12-02T01:00:00.000Z',
    })

    // End vm-11 as banned with sensitive token in detail -> redacted & clamped <= 300 chars
    const longDirtyDetail = `Organization disabled with sk-ant-api03-SECRETTOKEN123456 and Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.sig ${'x'.repeat(350)}`
    const endedA = tracker.onCredentialEnded({
      slotId: 'vm-11',
      provider: 'anthropic',
      status: 'banned',
      reason: 'organization_disabled',
      endDetail: longDirtyDetail,
      actor: 'system',
      at: '2026-12-02T02:00:00.000Z',
    })
    assert.equal(endedA.status, 'banned')
    assert.equal(endedA.end_reason, 'organization_disabled')
    assert.ok(endedA.end_detail.length <= 300)
    assert.doesNotMatch(endedA.end_detail, /sk-ant-api03-SECRETTOKEN/)
    assert.doesNotMatch(endedA.end_detail, /eyJhbGci/)
    assert.equal(sanitizeLifecycleDetail('access_token=abc123456789'), 'access_token=[redacted]')

    assert.equal(legacyHits.length, 1)
    assert.equal(multiHitsA.length, 1)
    assert.equal(multiHitsB.length, 1)
    assert.equal(multiHitsA[0].status, 'banned')
    assert.equal(multiHitsA[0].ownerUserId, 'tenant-a')

    // Unsubscribe A, verify B still receives next ended event
    unsubA()

    // Explicit dead-slot-reaper events + idempotency_key dedup BEFORE flush
    const ev1 = tracker.recordEvent({
      slotId: 'vm-11',
      provider: 'anthropic',
      lifecycleId: lcA.lifecycle_id,
      credentialKey: 'claude:acc-a1',
      ownerUserId: 'tenant-a',
      eventType: 'auto_close_scheduled',
      reason: 'organization_disabled',
      detail: 'scheduled auto close in 3600s',
      actor: 'system',
      meta: { scheduled_close_at: '2026-12-02T03:00:00.000Z' },
      idempotencyKey: `${lcA.lifecycle_id}:auto_close_scheduled`,
      createdAt: '2026-12-02T02:00:01.000Z',
    })
    assert.ok(ev1)
    const ev1Dup = tracker.recordEvent({
      slotId: 'vm-11',
      provider: 'anthropic',
      lifecycleId: lcA.lifecycle_id,
      eventType: 'auto_close_scheduled',
      idempotencyKey: `${lcA.lifecycle_id}:auto_close_scheduled`,
      createdAt: '2026-12-02T02:00:02.000Z',
    })
    assert.equal(ev1Dup, null)

    // Pre-flush zero-latency overlay: queryLifecyclesWithSummary & queryEvents see unflushed rows immediately
    const preFlushTenantA = tracker.queryLifecyclesWithSummary({ ownerUserId: 'tenant-a', status: 'dead' })
    assert.equal(preFlushTenantA.total, 1)
    assert.equal(preFlushTenantA.items[0].lifecycle_id, lcA.lifecycle_id)
    assert.equal(preFlushTenantA.summary.total_imported, 2) // lc-legacy-vm (deleted) + lcA (banned)
    assert.equal(preFlushTenantA.summary.by_status.banned, 1)
    assert.equal(preFlushTenantA.summary.by_status.deleted, 1)
    assert.equal(preFlushTenantA.summary.dead_total, 1)
    assert.equal(preFlushTenantA.summary.by_provider.anthropic.dead, 1)

    const preFlushEventsA = tracker.queryEvents({ ownerUserId: 'tenant-a' })
    assert.equal(preFlushEventsA.total, 4) // imported, reimported, banned, auto_close_scheduled
    assert.equal(preFlushEventsA.by_event_type.auto_close_scheduled, 1)
    assert.equal(preFlushEventsA.by_event_type.banned, 1)

    // Flush to SQLite and verify persisted queries, fuzzy search, dead alias, timeField, sort, and post-flush dedup
    await tracker.flush()

    // Duplicate idempotency_key AFTER flush is silently ignored by DB UNIQUE constraint
    const ev1PostFlushDup = repo.insertEvent({
      idempotency_key: `${lcA.lifecycle_id}:auto_close_scheduled`,
      lifecycle_id: lcA.lifecycle_id,
      provider: 'anthropic',
      slot_id: 'vm-11',
      owner_user_id: 'tenant-a',
      event_type: 'auto_close_scheduled',
      created_at: '2026-12-02T02:00:05.000Z',
    })
    assert.equal(ev1PostFlushDup, false)

    // Verify all-tenant global summary + dead alias + q search + timeField=ended_at
    const allDead = tracker.queryLifecyclesWithSummary({
      status: 'dead',
      timeField: 'ended_at',
      since: '2026-11-30T00:00:00.000Z',
      sort: 'ended_at_desc',
    })
    assert.equal(allDead.total, 2) // lcA (banned 12-02) + lc-legacy-gem (revoked 11-30)
    assert.equal(allDead.items[0].lifecycle_id, lcA.lifecycle_id)
    assert.equal(allDead.items[1].lifecycle_id, 'lc-legacy-gem')
    assert.equal(allDead.summary.by_status.banned, 1)
    assert.equal(allDead.summary.by_status.revoked, 1)
    assert.equal(allDead.summary.dead_total, 2)

    const fuzzy = tracker.queryLifecyclesWithSummary({ q: 'organization_disabled' })
    assert.equal(fuzzy.total, 1)
    assert.equal(fuzzy.items[0].email, 'alice@tenant-a.test')

    // Tenant B only sees tenant-b rows (never tenant-a's)
    const tenantB = tracker.queryLifecyclesWithSummary({ ownerUserId: 'tenant-b' })
    assert.equal(tenantB.total, 2) // lc-legacy-gem + vm-21
    assert.ok(tenantB.items.every((r) => r.owner_user_id === 'tenant-b'))
    assert.equal(tenantB.summary.by_status.active, 1)
    assert.equal(tenantB.summary.by_status.revoked, 1)
    assert.equal(tenantB.summary.dead_total, 1)

    // Post-flush status transition on persisted row (vm-21 active -> revoked) is reflected in summary overlay BEFORE flush
    tracker.onCredentialEnded({
      slotId: 'vm-21',
      provider: 'openai',
      status: 'revoked',
      reason: 'oauth_revoked',
      at: '2026-12-02T03:00:00.000Z',
    })
    assert.equal(multiHitsA.length, 1) // unsubscribed
    assert.equal(multiHitsB.length, 2)
    const tenantBAfterEnd = tracker.queryLifecyclesWithSummary({ ownerUserId: 'tenant-b', status: 'active' })
    assert.equal(tenantBAfterEnd.total, 0)
    assert.equal(tenantBAfterEnd.summary.by_status.active, 0)
    assert.equal(tenantBAfterEnd.summary.by_status.revoked, 2)
    assert.equal(tenantBAfterEnd.summary.dead_total, 2)

    await tracker.flush()
    const postEventsA = tracker.queryEvents({ ownerUserId: 'tenant-a', eventType: 'banned,auto_close_scheduled' })
    assert.equal(postEventsA.total, 2)
    assert.equal(postEventsA.by_event_type.imported, 1)
    assert.equal(postEventsA.by_event_type.reimported, 1)
    assert.equal(postEventsA.by_event_type.banned, 1)
    assert.equal(postEventsA.by_event_type.auto_close_scheduled, 1)
    assert.deepEqual(postEventsA.items[0].meta, { scheduled_close_at: '2026-12-02T03:00:00.000Z' })
  } finally {
    await tracker.stop()
  }
})
