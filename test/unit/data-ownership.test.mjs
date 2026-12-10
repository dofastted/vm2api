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
  const dual = Object.values(contract.tables).filter((t) => t.writers.length > 1)
  assert.equal(dual.length, 12, 'the dual-written set is the known debt; a change needs a decision, not a drive-by')
})

test('only known tables count, from production code of the right side', (t) => {
  const root = fixtureTree(t, {
    'src/lib/db/pg/pg-migrations/001.sql': SCHEMA,
    'src/a.mjs':
      'db.query(`INSERT INTO alpha (id) VALUES ($1)`)\ndb.query("update beta set id = 1")\nconst x = `INSERT INTO not_a_table (id)`',
    'src/q.mjs': 'db.query(`UPDATE "delta" SET id = 1`)',
    'src/c.mjs': '// DELETE FROM gamma WHERE id = 1\n * INSERT INTO gamma (id)\n-- TRUNCATE delta',
    'scheduler/crates/k/src/lib.rs':
      'sqlx::query("DELETE FROM alpha WHERE id = $1");\nfn f() {}\n#[cfg(test)]\nmod tests {\n  fn t() { "INSERT INTO delta (id)"; }\n}',
    'scheduler/crates/k/src/tests.rs': 'q("INSERT INTO delta (id)")',
    'scheduler/crates/k/tests/it.rs': 'q("INSERT INTO delta (id)")',
    'scheduler/crates/k/src/other.rs': 'q("TRUNCATE TABLE ONLY \\"gamma\\"")',
  })
  const got = Object.fromEntries([...observedWriters(root)].map(([table, sides]) => [table, [...sides].sort()]))
  assert.deepEqual(got, { alpha: ['node', 'rust'], beta: ['node'], delta: ['node'], gamma: ['rust'] })
  assert.deepEqual([...tablesFromMigrations(root)].sort(), ['alpha', 'beta', 'delta', 'gamma'])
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
