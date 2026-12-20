import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { compare, observedWriters, tablesFromMigrations } from '../../../../scripts/ci/check-data-ownership.mjs'

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../../..')

function fixtureTree(t, files) {
  const root = fs.mkdtempSync(path.join(fs.realpathSync(os.tmpdir()), 'own-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  for (const [rel, body] of Object.entries(files)) {
    fs.mkdirSync(path.dirname(path.join(root, rel)), { recursive: true })
    fs.writeFileSync(path.join(root, rel), body)
  }
  return root
}

const SCHEMA =
  'CREATE TABLE IF NOT EXISTS alpha (id TEXT);\nCREATE TABLE beta (id TEXT);\nCREATE TABLE "gamma" (id TEXT);\nCREATE TABLE delta (id TEXT);'

test('the declared writers match what the code does today', () => {
  const contract = JSON.parse(fs.readFileSync(path.join(repoRoot, 'contracts/data-ownership.json'), 'utf8'))
  assert.deepEqual(compare(contract.tables, observedWriters(repoRoot)), [])
  // Image settlement shares the idempotency ledger, while only Rust manages the reservations.
  const { billing_applied_ops, image_billing_holds, ...legacy } = contract.tables
  assert.deepEqual(billing_applied_ops.writers, ['node', 'rust'])
  assert.deepEqual(image_billing_holds.writers, ['rust'])
  const dual = Object.values(legacy).filter((t) => t.writers.length > 1)
  assert.equal(dual.length, 58, 'the dual-written set is the known debt; a change needs a decision, not a drive-by')
})

test('only known tables count, from production code of the right side', (t) => {
  const root = fixtureTree(t, {
    'migrations/001.sql': SCHEMA,
    'legacy/node/src/a.mjs':
      'db.query(`INSERT INTO alpha (id) VALUES ($1)`)\ndb.query("update beta set id = 1")\nconst x = `INSERT INTO not_a_table (id)`',
    'legacy/node/src/q.mjs': 'db.query(`UPDATE "delta" SET id = 1`)',
    'legacy/node/src/c.mjs': '// DELETE FROM gamma WHERE id = 1\n * INSERT INTO gamma (id)\n-- TRUNCATE delta',
    'crates/gateway/k/src/lib.rs':
      'sqlx::query("DELETE FROM alpha WHERE id = $1");\nfn f() {}\n#[cfg(test)]\nmod tests {\n  fn t() { "INSERT INTO delta (id)"; }\n}',
    'crates/gateway/k/src/tests.rs': 'q("INSERT INTO delta (id)")',
    'crates/gateway/k/tests/it.rs': 'q("INSERT INTO delta (id)")',
    'crates/gateway/k/src/other.rs': 'q("TRUNCATE TABLE ONLY \\"gamma\\"")',
  })
  const got = Object.fromEntries([...observedWriters(root)].map(([table, sides]) => [table, [...sides].sort()]))
  assert.deepEqual(got, { alpha: ['node', 'rust'], beta: ['node'], delta: ['node'], gamma: ['rust'] })
  assert.deepEqual([...tablesFromMigrations(root)].sort(), ['alpha', 'beta', 'delta', 'gamma'])
})

test('a table named only as the literal argument of the Rust unnest-insert builder still counts as written', (t) => {
  const root = fixtureTree(t, {
    'migrations/001.sql': SCHEMA,
    // The builder is called across lines, like the real call sites in gateway-store/src/log_sink.rs.
    'crates/gateway/k/src/sink.rs':
      'fn a() -> String {\n    build_unnest_insert_sql(\n        "alpha",\n        COLS,\n    )\n}\nfn b() { build_unnest_insert_sql("not_a_table", C) }\nfn c(t: &str) { build_unnest_insert_sql(t, C) }\n#[cfg(test)]\nmod tests { fn t() { build_unnest_insert_sql("delta", C) } }',
    // The same call text on the Node side is not Rust's builder and counts for nothing.
    'legacy/node/src/lib/x.mjs': 'const s = \'build_unnest_insert_sql("beta", COLS)\'',
    // A real Node write to a different table, so the Node scan is shown to be running.
    'legacy/node/src/lib/y.mjs': 'db.query("update delta set id = 1")',
  })
  const got = Object.fromEntries([...observedWriters(root)].map(([table, sides]) => [table, [...sides].sort()]))
  // alpha: named by the call (any line break). Not counted: not_a_table (unknown), t (not a literal), the delta call
  // inside #[cfg(test)], and beta (the call text in a Node file). delta is node-written only, by y.mjs.
  assert.deepEqual(got, { alpha: ['rust'], delta: ['node'] })
})

test('compare reports an undeclared table, a new writer side and a stale declaration', () => {
  const observed = new Map([
    ['alpha', new Set(['node', 'rust'])],
    ['beta', new Set(['node'])],
    ['fresh', new Set(['rust'])],
  ])
  const problems = compare(
    { alpha: { writers: ['node'] }, beta: { writers: ['node'] }, gone: { writers: ['rust'] } },
    observed,
  )
  assert.equal(problems.length, 3)
  assert.match(problems.join('\n'), /alpha: declared writers \[node\], code writes it from \[node, rust\]/)
  assert.match(problems.join('\n'), /fresh: written by rust but not declared/)
  assert.match(problems.join('\n'), /gone: declared writers \[rust\], code writes it from \[\]/)
})
