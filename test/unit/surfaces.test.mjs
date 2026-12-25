import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { readContract } from '../../tools/ci/check-contracts.mjs'
import { collectRegistryIssues, validateRegistry } from '../../tools/ci/check-surfaces.mjs'

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')

function writeFile(root, rel, content = '') {
  const abs = path.join(root, rel)
  fs.mkdirSync(path.dirname(abs), { recursive: true })
  fs.writeFileSync(abs, content)
}

function writeJson(root, rel, obj) {
  writeFile(root, rel, `${JSON.stringify(obj, null, 2)}\n`)
}

test('extension contracts check normalized paths, aliases and dispatched groups', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'extension-routes-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const route = (path, aliases = [], group = 'panel') => ({ method: 'GET', path, aliases, group })
  writeJson(root, 'contracts/routes.json', { schema: 1, routes: [route('/api/panel/vms/:id', [], 'vm_cluster')] })
  writeJson(root, 'contracts/extensions/a.json', { schema: 1, routes: [route('/x/:id', ['/alias/{id}'])] })
  function readWith(row) {
    writeJson(root, 'contracts/extensions/b.json', { schema: 1, routes: [row] })
    return readContract(root, 'routes').routes
  }
  const vm = '/api/panel/vms/{model}'
  for (const row of [route(vm), route('/new', ['/ok', vm]), route('/x/{key}'), route('/new', ['/alias/:name'])]) {
    assert.throws(() => readWith(row), /duplicate extension route/)
  }
  assert.throws(() => readWith(route('/new', [], 'extra')), /unsupported extension group/)
  assert.throws(() => readWith(route('/x/./info')), /invalid dot segment/)
  assert.throws(() => readWith(route('/new', ['/x/../info'])), /invalid dot segment/)
  assert.equal(readWith(route('/x/{model}:generateContent')).length, 3)
})

test('contracts/surfaces.json is self-consistent across crates, web features, route groups, and tables', () => {
  // Files that open PRs add before they have a registry entry are warnings (see the next test), so this
  // test only pins registry self-consistency and cannot go red because an unrelated PR added a file.
  const errors = validateRegistry(repoRoot, { strict: false })
  assert.deepEqual(errors, [])
})

test('validateRegistry catches unclassified script files, missing crates/features/groups/tables, and duplicates', (t) => {
  const root = fs.mkdtempSync(path.join(fs.realpathSync(os.tmpdir()), 'surfaces-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))

  writeFile(root, 'scripts/unclassified.mjs')
  writeFile(root, 'scripts/known.sh')
  writeFile(root, 'tools/dev/unclassified.mjs')
  writeFile(root, 'tools/ci/known.mjs')
  fs.mkdirSync(path.join(root, 'web/src/features/home'), { recursive: true })
  fs.mkdirSync(path.join(root, 'web/src/features/unclaimed'), { recursive: true })
  writeFile(root, 'crates/gateway/crate-a/Cargo.toml', '[package]\nname = "crate-a"\n')
  writeFile(root, 'crates/gateway/crate-unclaimed/Cargo.toml', '[package]\nname = "crate-unclaimed"\n')
  fs.mkdirSync(path.join(root, 'worker'), { recursive: true })

  writeJson(root, 'contracts/routes.json', {
    routes: [
      { method: 'GET', path: '/a', group: 'grp_a' },
      { method: 'GET', path: '/b', group: 'grp_missing' },
    ],
  })
  writeJson(root, 'contracts/data-ownership.json', {
    tables: {
      tbl_a: { writers: ['rust'] },
      tbl_missing: { writers: ['rust'] },
    },
  })
  writeJson(root, 'contracts/surfaces.json', {
    shared_runtime: {
      retained_go: ['worker/'],
      shared_schema_and_config: ['config-missing/'],
      retained_shell_and_ops: ['scripts/known.sh', 'scripts/does-not-exist.sh'],
      repo_tooling_and_ci: ['tools/ci/', 'scripts/known.sh'],
    },
    surfaces: [
      {
        id: 'S1',
        route_groups: ['grp_a', 'grp_unknown'],
        tables: ['tbl_a', 'tbl_unknown'],
        rust_crates: ['crate-a'],
        web_features: ['home', 'missing_feat'],
      },
      {
        id: 'S2',
        route_groups: [],
        tables: [],
        rust_crates: [],
        web_features: [],
      },
    ],
  })

  const errors = validateRegistry(root).join('\n')
  assert.match(errors, /unknown route group "grp_unknown"/)
  assert.match(errors, /unknown table "tbl_unknown"/)
  assert.match(errors, /unknown web feature "missing_feat"/)
  assert.match(errors, /path rule "scripts\/known\.sh" already owned by shared_runtime\.retained_shell_and_ops/)
  assert.match(errors, /shared_runtime\.retained_shell_and_ops: path "scripts\/does-not-exist\.sh" does not exist/)
  assert.match(errors, /shared_runtime\.shared_schema_and_config: path "config-missing\/" does not exist/)
  assert.match(errors, /route group "grp_missing"/)
  assert.match(errors, /table "tbl_missing"/)
  assert.match(errors, /web feature "web\/src\/features\/unclaimed"/)
  assert.match(errors, /Rust crate "crates\/gateway\/crate-unclaimed"/)
  assert.match(errors, /unclassified scripts file: scripts\/unclassified\.mjs/)
  assert.match(errors, /unclassified tools file: tools\/dev\/unclassified\.mjs/)
  assert.doesNotMatch(errors, /tools\/ci\/known\.mjs/)
})

test('no script may load a SQLite driver', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'surfaces-sqlite-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  writeFile(root, 'scripts/check.cjs', "require('better-sqlite3')")
  writeJson(root, 'contracts/routes.json', { routes: [] })
  writeJson(root, 'contracts/data-ownership.json', { tables: {} })
  writeJson(root, 'contracts/surfaces.json', {
    shared_runtime: { repo_tooling_and_ci: ['scripts/check.cjs'] },
    surfaces: [{ id: 'S1' }],
  })
  assert.deepEqual(validateRegistry(root), ['SQLite driver in a script: scripts/check.cjs'])
})

test('unclassified files warn by default and only fail under strict; registry inconsistencies always fail', (t) => {
  const root = fs.mkdtempSync(path.join(fs.realpathSync(os.tmpdir()), 'surfaces-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))

  writeFile(root, 'scripts/added-by-open-pr.sh')
  writeJson(root, 'contracts/routes.json', { routes: [{ method: 'GET', path: '/a', group: 'grp_a' }] })
  writeJson(root, 'contracts/data-ownership.json', { tables: { tbl_a: { writers: ['rust'] } } })
  const doc = { shared_runtime: {}, surfaces: [{ id: 'S1', route_groups: ['grp_a'], tables: ['tbl_a'] }] }
  writeJson(root, 'contracts/surfaces.json', doc)

  const issues = collectRegistryIssues(root)
  assert.deepEqual(issues.errors, [])
  assert.deepEqual(issues.unclassified, ['unclassified scripts file: scripts/added-by-open-pr.sh'])
  assert.deepEqual(validateRegistry(root, { strict: false }), [])
  assert.deepEqual(validateRegistry(root), issues.unclassified)

  // A genuine registry inconsistency is blocking even in the default (non-strict) mode.
  doc.shared_runtime.retained_go = ['worker-missing/']
  writeJson(root, 'contracts/surfaces.json', doc)
  const broken = validateRegistry(root, { strict: false })
  assert.equal(broken.length, 1)
  assert.match(broken[0], /path "worker-missing\/" does not exist/)
})

test('an extension surface may keep state "rust" and empty node_paths, and nothing else', (t) => {
  const root = fs.mkdtempSync(path.join(fs.realpathSync(os.tmpdir()), 'surfaces-ext-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  writeJson(root, 'contracts/routes.json', { routes: [{ method: 'GET', path: '/a', group: 'grp_a' }] })
  writeJson(root, 'contracts/data-ownership.json', { tables: {} })
  writeJson(root, 'contracts/surfaces.json', { surfaces: [{ id: 'S1', route_groups: ['grp_a'] }] })
  const check = (extra) => {
    writeJson(root, 'contracts/extensions/x.surfaces.json', { schema: 1, surfaces: [{ id: 'x', ...extra }] })
    return validateRegistry(root)
  }

  assert.deepEqual(check({ state: 'rust', node_paths: [] }), [])
  assert.deepEqual(check({}), [])
  assert.deepEqual(check({ state: 'porting' }), ['x: invalid state "porting" (every surface is rust)'])
  writeFile(root, 'src/a.mjs')
  assert.deepEqual(check({ node_paths: ['src/a.mjs'] }), ['x: node_paths must be empty (there is no Node code to own)'])
})

test('the registry never claims a Rust crate that is not on disk: each rule has a counterexample that breaks only it', (t) => {
  const root = fs.mkdtempSync(path.join(fs.realpathSync(os.tmpdir()), 'surfaces-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))

  writeFile(root, 'crates/gateway/real-a/Cargo.toml', '[package]\nname = "real-a"\n')
  writeFile(root, 'crates/control-plane/real-b/Cargo.toml', '[package]\nname = "real-b"\n')
  writeJson(root, 'contracts/routes.json', { routes: [{ method: 'GET', path: '/a', group: 'grp_a' }] })
  writeJson(root, 'contracts/data-ownership.json', { tables: { tbl_a: { writers: ['rust'] } } })
  const surface = (id, extra = {}) => ({
    id,
    route_groups: id === 'S1' ? ['grp_a'] : [],
    tables: id === 'S1' ? ['tbl_a'] : [],
    rust_crates: [],
    web_features: [],
    ...extra,
  })
  const registry = (surfaces, infra = ['real-b']) => ({ shared_runtime: { rust_infra_crates: infra }, surfaces })
  const check = (doc) => {
    writeJson(root, 'contracts/surfaces.json', doc)
    return validateRegistry(root)
  }

  // Baseline: a real crate claimed by a surface, a real infra crate, a planned crate that does not exist.
  const base = () => registry([surface('S1', { rust_crates: ['real-a'], rust_planned_crates: ['future-a'] })])
  assert.deepEqual(check(base()), [])

  // Rule 1: rust_crates may only list crates that exist.
  const ghost = base()
  ghost.surfaces[0].rust_crates.push('ghost')
  const ghostErrors = check(ghost)
  assert.equal(ghostErrors.length, 1)
  assert.match(ghostErrors[0], /S1: rust crate "ghost" does not exist/)

  // Rule 2: a planned crate must not exist yet (it has to be moved to rust_crates once it does).
  const arrived = base()
  arrived.surfaces[0].rust_planned_crates.push('real-b')
  const arrivedErrors = check(arrived)
  assert.equal(arrivedErrors.length, 1)
  assert.match(arrivedErrors[0], /S1: planned crate "real-b" now exists/)

  // Rule 3: one planned crate has one planning surface.
  const twice = base()
  twice.surfaces.push(surface('S2', { rust_planned_crates: ['future-a'] }))
  const twiceErrors = check(twice)
  assert.equal(twiceErrors.length, 1)
  assert.match(twiceErrors[0], /S2: planned crate "future-a" is already planned by S1/)

  // Rule 4: rust_infra_crates may only list crates that exist.
  const infra = registry(base().surfaces, ['real-b', 'ghost-infra'])
  const infraErrors = check(infra)
  assert.equal(infraErrors.length, 1)
  assert.match(infraErrors[0], /rust_infra_crates: crate "ghost-infra" does not exist/)
})
