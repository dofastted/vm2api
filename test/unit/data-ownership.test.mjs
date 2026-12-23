import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { compare, observedWriters, tablesFromMigrations } from '../../scripts/ci/check-data-ownership.mjs'

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')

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
})

test('only known tables count, and only from production code', (t) => {
  const root = fixtureTree(t, {
    'migrations/001.sql': SCHEMA,
    'crates/gateway/k/src/lib.rs':
      'sqlx::query("DELETE FROM alpha WHERE id = $1");\nsqlx::query("INSERT INTO not_a_table (id)");\n// UPDATE beta set id = 1\nfn f() {}\n#[cfg(test)]\nmod tests {\n  fn t() { "INSERT INTO delta (id)"; }\n}',
    'crates/gateway/k/src/tests.rs': 'q("INSERT INTO delta (id)")',
    'crates/gateway/k/tests/it.rs': 'q("INSERT INTO delta (id)")',
    'crates/gateway/k/src/other.rs': 'q("TRUNCATE TABLE ONLY \\"gamma\\"")',
  })
  const got = Object.fromEntries([...observedWriters(root)].map(([table, sides]) => [table, [...sides].sort()]))
  assert.deepEqual(got, { alpha: ['rust'], gamma: ['rust'] })
  assert.deepEqual([...tablesFromMigrations(root)].sort(), ['alpha', 'beta', 'delta', 'gamma'])
})

test('a table named only as the literal argument of the Rust unnest-insert builder still counts as written', (t) => {
  const root = fixtureTree(t, {
    'migrations/001.sql': SCHEMA,
    // The builder is called across lines, like the real call sites in gateway-store/src/log_sink.rs.
    'crates/gateway/k/src/sink.rs':
      'fn a() -> String {\n    build_unnest_insert_sql(\n        "alpha",\n        COLS,\n    )\n}\nfn b() { build_unnest_insert_sql("not_a_table", C) }\nfn c(t: &str) { build_unnest_insert_sql(t, C) }\n#[cfg(test)]\nmod tests { fn t() { build_unnest_insert_sql("delta", C) } }',
  })
  const got = Object.fromEntries([...observedWriters(root)].map(([table, sides]) => [table, [...sides].sort()]))
  // Not counted: not_a_table (unknown), t (not a literal) and the delta call inside #[cfg(test)].
  assert.deepEqual(got, { alpha: ['rust'] })
})

test('compare reports an undeclared table and a stale declaration', () => {
  const observed = new Map([
    ['alpha', new Set(['rust'])],
    ['fresh', new Set(['rust'])],
  ])
  const problems = compare({ alpha: { writers: ['rust'] }, gone: { writers: ['rust'] } }, observed)
  assert.equal(problems.length, 2)
  assert.match(problems.join('\n'), /fresh: written by rust but not declared/)
  assert.match(problems.join('\n'), /gone: declared writers \[rust\], code writes it from \[\]/)
})
