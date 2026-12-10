import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { checkFreeze, validateRegistry } from '../../scripts/ci/check-surfaces.mjs'

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')

function writeJson(root, rel, obj) {
  const abs = path.join(root, rel)
  fs.mkdirSync(path.dirname(abs), { recursive: true })
  fs.writeFileSync(abs, `${JSON.stringify(obj, null, 2)}\n`)
}

test('contracts/surfaces.json is complete and consistent against the live repository', () => {
  const errors = validateRegistry(repoRoot)
  assert.deepEqual(errors, [])
})

test('validateRegistry catches missing route groups, missing tables, unassigned Node dirs, and duplicate paths', (t) => {
  const root = fs.mkdtempSync(path.join(fs.realpathSync(os.tmpdir()), 'surfaces-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))

  fs.mkdirSync(path.join(root, 'src/lib/alpha'), { recursive: true })
  fs.mkdirSync(path.join(root, 'src/lib/orphan'), { recursive: true })
  fs.mkdirSync(path.join(root, 'web/src/features/home'), { recursive: true })

  writeJson(root, 'contracts/routes.json', {
    routes: [
      { method: 'GET', path: '/a', group: 'grp_a' },
      { method: 'GET', path: '/b', group: 'grp_missing' },
    ],
  })
  writeJson(root, 'contracts/data-ownership.json', {
    tables: {
      tbl_a: { writers: ['node'] },
      tbl_missing: { writers: ['node'] },
    },
  })
  writeJson(root, 'contracts/surfaces.json', {
    surfaces: [
      {
        id: 'S1',
        state: 'node',
        route_groups: ['grp_a', 'grp_unknown'],
        tables: ['tbl_a', 'tbl_unknown'],
        node_paths: ['src/lib/alpha/'],
        web_features: ['home', 'missing_feat'],
      },
      {
        id: 'S2',
        state: 'bogus',
        route_groups: [],
        tables: [],
        node_paths: ['src/lib/alpha/'],
        web_features: [],
      },
    ],
  })

  const errors = validateRegistry(root).join('\n')
  assert.match(errors, /unknown route group "grp_unknown"/)
  assert.match(errors, /unknown table "tbl_unknown"/)
  assert.match(errors, /unknown web feature "missing_feat"/)
  assert.match(errors, /invalid state "bogus"/)
  assert.match(errors, /already owned by S1/)
  assert.match(errors, /route group "grp_missing" from routes\.json is not assigned/)
  assert.match(errors, /table "tbl_missing" from data-ownership\.json is not assigned/)
  assert.match(errors, /Node directory "src\/lib\/orphan\/" is not assigned/)
})

test('checkFreeze enforces porting, rust-canary, rust, and retired state rules', () => {
  const surfaces = [
    { id: 'S-node', state: 'node', node_paths: ['src/lib/node/'] },
    { id: 'S-port', state: 'porting', node_paths: ['src/lib/port/'] },
    { id: 'S-canary', state: 'rust-canary', node_paths: ['src/lib/canary/'] },
    { id: 'S-rust', state: 'rust', node_paths: ['src/lib/rust/'] },
    { id: 'S-ret', state: 'retired', node_paths: ['src/lib/ret/'] },
  ]

  assert.deepEqual(checkFreeze({ surfaces, changedFiles: ['src/lib/node/a.mjs'], labels: [] }), [])

  // porting blocks unlabeled changes, allows dual-landing or p0-fix
  assert.equal(checkFreeze({ surfaces, changedFiles: ['src/lib/port/a.mjs'], labels: [] }).length, 1)
  assert.deepEqual(checkFreeze({ surfaces, changedFiles: ['src/lib/port/a.mjs'], labels: ['dual-landing'] }), [])
  assert.deepEqual(checkFreeze({ surfaces, changedFiles: ['src/lib/port/a.mjs'], labels: ['p0-fix'] }), [])

  // rust-canary and rust reject dual-landing, allow only p0-fix
  assert.equal(checkFreeze({ surfaces, changedFiles: ['src/lib/canary/a.mjs'], labels: ['dual-landing'] }).length, 1)
  assert.deepEqual(checkFreeze({ surfaces, changedFiles: ['src/lib/canary/a.mjs'], labels: ['p0-fix'] }), [])
  assert.equal(checkFreeze({ surfaces, changedFiles: ['src/lib/rust/a.mjs'], labels: ['dual-landing'] }).length, 1)
  assert.deepEqual(checkFreeze({ surfaces, changedFiles: ['src/lib/rust/a.mjs'], labels: ['p0-fix'] }), [])

  // retired always rejects
  assert.equal(checkFreeze({ surfaces, changedFiles: ['src/lib/ret/a.mjs'], labels: ['p0-fix'] }).length, 1)
})
