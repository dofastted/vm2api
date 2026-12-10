import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import {
  checkFreeze,
  collectRegistryIssues,
  resolveSrcOwner,
  validateRegistry,
} from '../../scripts/ci/check-surfaces.mjs'

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')

function writeFile(root, rel, content = '') {
  const abs = path.join(root, rel)
  fs.mkdirSync(path.dirname(abs), { recursive: true })
  fs.writeFileSync(abs, content)
}

function writeJson(root, rel, obj) {
  writeFile(root, rel, `${JSON.stringify(obj, null, 2)}\n`)
}

test('contracts/surfaces.json is self-consistent across crates, web features, route groups, and tables', () => {
  // Files that open PRs add before they have a registry entry are warnings (see the next test), so this
  // test only pins registry self-consistency and cannot go red because an unrelated PR added a file.
  const errors = validateRegistry(repoRoot, { strict: false })
  assert.deepEqual(errors, [])

  const doc = JSON.parse(fs.readFileSync(path.join(repoRoot, 'contracts/surfaces.json'), 'utf8'))
  // Spot-check file-level overrides over directory prefixes and grab-bag splits
  assert.equal(resolveSrcOwner('src/lib/vm/proxy-pool.mjs', doc)?.ownerId, 'S5-accounts-egress')
  assert.equal(resolveSrcOwner('src/lib/vm/slot-engine.mjs', doc)?.ownerId, 'S10-vm-cluster')
  assert.equal(resolveSrcOwner('src/lib/admin/crag-shop.mjs', doc)?.ownerId, 'S9-billing-shop')
  assert.equal(resolveSrcOwner('src/lib/admin/backup-service.mjs', doc)?.ownerId, 'S6-ops')
  assert.equal(resolveSrcOwner('src/lib/transport/scheduler-client.mjs', doc)?.ownerId, 'I2-scheduler-controller')
  assert.equal(resolveSrcOwner('src/lib/transport/slot-oauth.mjs', doc)?.ownerId, 'S7-oauth-credentials')
  assert.equal(resolveSrcOwner('src/server.mjs', doc)?.ownerId, 'composition_roots')
  assert.equal(resolveSrcOwner('src/lib/admin/panel-routes.mjs', doc)?.ownerId, 'composition_roots')
  assert.equal(resolveSrcOwner('src/lib/admin/panel-api.mjs', doc)?.ownerId, 'composition_roots')
  assert.equal(resolveSrcOwner('src/lib/admin/panel-tenant.mjs', doc)?.ownerId, 'node_shared_core')
  assert.equal(resolveSrcOwner('src/config/routing.json', doc)?.ownerId, 'shared_schema_and_config')
})

test('validateRegistry catches unclassified src/script files, missing crates/features/groups/tables, and duplicates', (t) => {
  const root = fs.mkdtempSync(path.join(fs.realpathSync(os.tmpdir()), 'surfaces-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))

  writeFile(root, 'src/lib/alpha/a.mjs')
  writeFile(root, 'src/lib/orphan/b.mjs')
  writeFile(root, 'scripts/unclassified.mjs')
  writeFile(root, 'scripts/known.sh')
  fs.mkdirSync(path.join(root, 'web/src/features/home'), { recursive: true })
  fs.mkdirSync(path.join(root, 'web/src/features/unclaimed'), { recursive: true })
  fs.mkdirSync(path.join(root, 'scheduler/crates/crate-a'), { recursive: true })
  fs.mkdirSync(path.join(root, 'scheduler/crates/crate-unclaimed'), { recursive: true })
  fs.mkdirSync(path.join(root, 'worker'), { recursive: true })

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
    shared_runtime: {
      retained_go: ['worker/'],
      retained_shell_and_ops: ['scripts/known.sh'],
    },
    surfaces: [
      {
        id: 'S1',
        state: 'node',
        route_groups: ['grp_a', 'grp_unknown'],
        tables: ['tbl_a', 'tbl_unknown'],
        node_paths: ['src/lib/alpha/'],
        rust_crates: ['crate-a'],
        web_features: ['home', 'missing_feat'],
      },
      {
        id: 'S2',
        state: 'bogus',
        route_groups: [],
        tables: [],
        node_paths: ['src/lib/alpha/', 'src/lib/does-not-exist/'],
        rust_crates: [],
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
  assert.match(errors, /does not exist/)
  assert.match(errors, /route group "grp_missing"/)
  assert.match(errors, /table "tbl_missing"/)
  assert.match(errors, /web feature "web\/src\/features\/unclaimed"/)
  assert.match(errors, /Rust crate "scheduler\/crates\/crate-unclaimed"/)
  assert.match(errors, /unclassified src file: src\/lib\/orphan\/b\.mjs/)
  assert.match(errors, /unclassified scripts file: scripts\/unclassified\.mjs/)
})

test('unclassified files warn by default and only fail under strict; registry inconsistencies always fail', (t) => {
  const root = fs.mkdtempSync(path.join(fs.realpathSync(os.tmpdir()), 'surfaces-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))

  writeFile(root, 'src/lib/alpha/a.mjs')
  writeFile(root, 'src/lib/added-by-open-pr.mjs')
  writeFile(root, 'scripts/added-by-open-pr.sh')
  writeJson(root, 'contracts/routes.json', { routes: [{ method: 'GET', path: '/a', group: 'grp_a' }] })
  writeJson(root, 'contracts/data-ownership.json', { tables: { tbl_a: { writers: ['node'] } } })
  const doc = {
    shared_runtime: {},
    surfaces: [
      {
        id: 'S1',
        state: 'node',
        route_groups: ['grp_a'],
        tables: ['tbl_a'],
        node_paths: ['src/lib/alpha/'],
        rust_crates: [],
        web_features: [],
      },
    ],
  }
  writeJson(root, 'contracts/surfaces.json', doc)

  const issues = collectRegistryIssues(root)
  assert.deepEqual(issues.errors, [])
  assert.deepEqual(issues.unclassified, [
    'unclassified src file: src/lib/added-by-open-pr.mjs',
    'unclassified scripts file: scripts/added-by-open-pr.sh',
  ])
  assert.deepEqual(validateRegistry(root, { strict: false }), [])
  assert.deepEqual(validateRegistry(root), issues.unclassified)

  // A genuine registry inconsistency is blocking even in the default (non-strict) mode.
  doc.surfaces[0].node_paths.push('src/lib/missing/')
  writeJson(root, 'contracts/surfaces.json', doc)
  const broken = validateRegistry(root, { strict: false })
  assert.equal(broken.length, 1)
  assert.match(broken[0], /path "src\/lib\/missing\/" does not exist/)
})

test('checkFreeze resolves exact-file overrides before directory prefixes and enforces per-state labels', () => {
  const shared_runtime = { node_shared_core: ['src/server.mjs'] }
  const surfaces = [
    { id: 'S-node', state: 'node', node_paths: ['src/lib/vm/proxy-pool.mjs', 'src/lib/admin/backup-service.mjs'] },
    { id: 'S-porting', state: 'porting', node_paths: ['src/lib/vm/', 'src/lib/admin/crag-shop.mjs'] },
    { id: 'S-rust', state: 'rust', node_paths: ['src/lib/gamma/'] },
    { id: 'S-retired', state: 'retired', node_paths: ['src/lib/delta/'] },
  ]

  // Exact file in node-state surface overrides directory prefix in porting-state surface
  assert.deepEqual(
    checkFreeze({ surfaces, shared_runtime, changedFiles: ['src/lib/vm/proxy-pool.mjs', 'src/server.mjs'] }),
    [],
  )
  // Another file in the porting directory IS blocked without dual-landing / p0-fix
  assert.equal(checkFreeze({ surfaces, shared_runtime, changedFiles: ['src/lib/vm/slot-judge.mjs'] }).length, 1)
  assert.equal(checkFreeze({ surfaces, shared_runtime, changedFiles: ['src/lib/admin/crag-shop.mjs'] }).length, 1)
  assert.deepEqual(checkFreeze({ surfaces, shared_runtime, changedFiles: ['src/lib/admin/backup-service.mjs'] }), [])
  assert.deepEqual(
    checkFreeze({
      surfaces,
      shared_runtime,
      changedFiles: ['src/lib/admin/crag-shop.mjs'],
      labels: ['dual-landing'],
    }),
    [],
  )
  assert.deepEqual(
    checkFreeze({ surfaces, shared_runtime, changedFiles: ['src/lib/vm/slot-judge.mjs'], labels: ['p0-fix'] }),
    [],
  )

  // rust surface allows only p0-fix, not dual-landing
  assert.equal(
    checkFreeze({ surfaces, shared_runtime, changedFiles: ['src/lib/gamma/c.mjs'], labels: ['dual-landing'] }).length,
    1,
  )
  assert.deepEqual(
    checkFreeze({ surfaces, shared_runtime, changedFiles: ['src/lib/gamma/c.mjs'], labels: ['p0-fix'] }),
    [],
  )

  // retired surface rejects even p0-fix
  assert.equal(
    checkFreeze({ surfaces, shared_runtime, changedFiles: ['src/lib/delta/d.mjs'], labels: ['p0-fix'] }).length,
    1,
  )

  // A file no rule resolves (added by an open PR) is not frozen by any surface
  assert.deepEqual(checkFreeze({ surfaces, shared_runtime, changedFiles: ['src/lib/epsilon/new.mjs'] }), [])
})
