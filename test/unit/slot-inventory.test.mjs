import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { buildInventory, parseBoundIds, renderInventoryMarkdown } from '../../src/lib/vm/slot-inventory.mjs'
import { readCrag, readDb, readHosts, readSlotFiles } from '../../scripts/slot-inventory.mjs'

const NOW = Date.parse('2026-12-09T12:00:00Z')
const ago = (h) => new Date(NOW - h * 3600_000).toISOString()

function vm(id, extra = {}) {
  return {
    id,
    status: 'running',
    created_at: ago(100),
    proxy: { id: `px-${id}` },
    claude: { has_access: true, has_refresh: true, email: `${id}@x.test` },
    runtime: { type: 'kvm' },
    ...extra,
  }
}

function container(vmId, state = 'running') {
  return { name: `kin-${vmId}`, id: `c-${vmId}`, image: 'ghcr.io/x/kin-kvm:13', state, labels: { 'kin.vm.id': vmId } }
}

const by = (report, check) => report.items.filter((i) => i.check === check)

test('parseBoundIds accepts single id, JSON array and junk', () => {
  assert.deepEqual(parseBoundIds('cf-1'), ['cf-1'])
  assert.deepEqual(parseBoundIds('["a","b"]'), ['a', 'b'])
  assert.deepEqual(parseBoundIds(''), [])
  assert.deepEqual(parseBoundIds(null), [])
  assert.deepEqual(parseBoundIds('[broken'), [])
})

test('a clean snapshot reports nothing', () => {
  const r = buildInventory(
    {
      vms: [vm('a')],
      vmDirs: ['a'],
      proxies: [{ id: 'px-a', bound_vm_id: 'a', enabled: 1, status: 'ok' }],
      hosts: [{ id: 'local', containers: [container('a')], images: [] }],
      db: {
        vms: [{ id: 'a' }],
        vm_pool_members: [{ pool_id: 'p1', vm_id: 'a' }],
        vm_pools: [{ id: 'p1', enabled: 1 }],
      },
      crag: { claude: { roster_intent: null, deferred_releases: [] } },
      gemini: { environments: [], prefs: {} },
    },
    { now: NOW },
  )
  assert.deepEqual(r.summary, {})
  assert.equal(r.dead.length, 0)
})

test('dangling proxy binding and allocatable unbound proxy', () => {
  const r = buildInventory(
    {
      vms: [vm('a')],
      proxies: [
        { id: 'px-a', bound_vm_id: '["a","gone"]', enabled: 1, status: 'ok' },
        { id: 'px-free', bound_vm_id: null, enabled: 1, status: 'ok', owner_user_id: null, geo_ip: '1.2.3.4' },
        { id: 'px-dead', bound_vm_id: null, enabled: 0, status: 'dead' },
        { id: 'px-gem', bound_vm_id: 'gemini-1', enabled: 1, status: 'ok' },
      ],
      gemini: { environments: [{ id: 'gemini-1' }] },
    },
    { now: NOW },
  )
  const a1 = by(r, 'A1')
  assert.equal(a1.length, 1)
  assert.deepEqual(a1[0].missing_vm_ids, ['gone'])
  assert.deepEqual(a1[0].still_bound, ['a'])
  assert.deepEqual(
    by(r, 'A3').map((i) => i.id),
    ['px-free'],
  )
  assert.equal(by(r, 'A3')[0].platform_pool, true)
})

test('containers: orphan slot, missing runtime, unbound egress, stopped slot egress', () => {
  const r = buildInventory(
    {
      vms: [vm('a'), vm('b'), vm('c', { status: 'stopped', node_id: 'node-1' }), vm('d', { node_id: 'node-x' })],
      proxies: [
        { id: 'px-a', bound_vm_id: 'a', enabled: 1 },
        { id: 'px-lonely', bound_vm_id: null, enabled: 1, status: 'dead' },
      ],
      hosts: [
        {
          id: 'local',
          containers: [
            container('a'),
            container('zombie', 'exited'),
            { name: 'kin-cp-egress-px-lonely', state: 'running', labels: { 'kin.egress.proxy': 'px-lonely' } },
          ],
          images: [
            { id: 'sha256:old', repository: 'ghcr.io/x/kin-kvm', tag: '12', size: '1GB' },
            { id: 'sha256:used', repository: 'ghcr.io/x/kin-kvm', tag: '13' },
            { id: 'sha256:other', repository: 'postgres', tag: '18' },
          ],
        },
        { id: 'node-1', containers: [{ name: 'kin-eg-c', state: 'running', labels: { 'kin.egress.vm': 'c' } }] },
        { id: 'node-x', error: 'connection refused' },
      ],
    },
    { now: NOW },
  )
  assert.deepEqual(
    by(r, 'B1')
      .filter((i) => i.id)
      .map((i) => i.id),
    ['zombie'],
  )
  assert.ok(by(r, 'B1').some((i) => i.host === 'node-x' && /无法读取/.test(i.error)))
  assert.deepEqual(
    by(r, 'B2').map((i) => i.id),
    ['b'],
    'node-x is unreadable so d is not judged',
  )
  assert.deepEqual(
    by(r, 'A2').map((i) => i.id),
    ['px-lonely'],
  )
  assert.deepEqual(
    by(r, 'F3').map((i) => i.id),
    ['c'],
  )
  assert.deepEqual(
    by(r, 'G1').map((i) => i.id),
    ['sha256:old'],
  )
})

test('scheduler and pool rows pointing at missing slots are tallied per table', () => {
  const r = buildInventory(
    {
      vms: [vm('a')],
      gemini: { environments: [{ id: 'gemini-g1' }] },
      db: {
        vms: [{ id: 'a' }, { id: 'ghost', status: 'running' }],
        vm_pools: [
          { id: 'p1', name: 'live', enabled: 1 },
          { id: 'p-empty', name: '作废', enabled: 1 },
        ],
        vm_pool_members: [
          { pool_id: 'p1', vm_id: 'a' },
          { pool_id: 'p1', vm_id: 'ghost' },
        ],
        scheduler_pool_members: [{ pool_id: 'p1', node_type: 'claude_vm', node_id: 'ghost' }],
        scheduler_node_penalties: [
          { node_type: 'claude_vm', node_id: 'ghost' },
          { node_type: 'claude_vm', node_id: 'ghost' },
          { node_type: 'gemini_env', node_id: 'gemini-g1' },
          { node_type: 'gemini_env', node_id: 'gemini-old' },
        ],
        scheduler_sticky_bindings: [],
        sticky_sessions: [{ vm_id: 'ghost' }],
        accounts: [{ id: 'acc1', vm_id: 'ghost' }],
        slot_identities: [
          { slot_id: 'ghost', raw_id: 'ghost', active: 1 },
          { slot_id: 'old', raw_id: 'old', active: 0 },
          { slot_id: 'gemini:gemini-g1', raw_id: 'gemini-g1', provider: 'gemini', active: 1 },
        ],
      },
    },
    { now: NOW },
  )
  const d1 = by(r, 'D1')
  const pen = d1.find((i) => i.table === 'scheduler_node_penalties' && i.id === 'ghost')
  assert.equal(pen.rows, 2)
  assert.ok(d1.some((i) => i.table === 'scheduler_node_penalties' && i.id === 'gemini-old'))
  assert.ok(d1.some((i) => i.table === 'vm_pool_members' && i.id === 'ghost'))
  assert.ok(d1.some((i) => i.table === 'slot_identities(active)' && i.id === 'ghost'))
  assert.ok(!d1.some((i) => i.id === 'old' || i.id === 'gemini-g1'))
  assert.deepEqual(
    by(r, 'D2').map((i) => i.id),
    ['p-empty'],
  )
  assert.deepEqual(
    by(r, 'E1').map((i) => [i.id, i.kind]),
    [['ghost', 'db_row_without_file']],
  )
})

test('gemini ids are not judged when environments could not be read', () => {
  const r = buildInventory(
    {
      vms: [],
      proxies: [{ id: 'px-g', bound_vm_id: 'gemini-x', enabled: 1 }],
      db: { scheduler_node_penalties: [{ node_type: 'gemini_env', node_id: 'gemini-x' }] },
    },
    { now: NOW },
  )
  assert.equal(by(r, 'A1').length, 0)
  assert.equal(by(r, 'D1').length, 0)
  assert.match(r.coverage.F2_gemini, /skipped/)
})

test('dead list classifies token, account, auto-stopped, long unknown and half-made slots', () => {
  const r = buildInventory(
    {
      vms: [
        vm('tok', { unschedulable: { reason: 'oauth_invalid_grant', at: ago(48) } }),
        vm('org', { unschedulable: { reason: 'organization_disabled', at: ago(5) } }),
        vm('stop', { status: 'stopped', auto_stop: { state: 'completed', detected_at: ago(30) } }),
        vm('unk', { unschedulable: { reason: 'legacy_unknown', at: ago(30) } }),
        vm('fresh-unk', { unschedulable: { reason: 'legacy_unknown', at: ago(2) } }),
        vm('half', { claude: {}, created_at: ago(5) }),
        vm('new', { claude: {}, created_at: ago(1) }),
      ],
      gemini: {
        environments: [
          { id: 'g-ban', status: 'disabled', email: 'g@x', account: { state: 'error' } },
          { id: 'g-ok', status: 'running' },
          { id: 'g-off', status: 'disabled', account: { state: 'error' } },
        ],
        prefs: { 'g-ban': { unschedulable: { reason: 'permanent_ban', at: ago(72) } } },
      },
    },
    { now: NOW },
  )
  const cls = Object.fromEntries(r.dead.map((d) => [d.id, d.class]))
  assert.deepEqual(cls, {
    tok: 'dead_token',
    org: 'dead_account',
    stop: 'auto_stopped',
    unk: 'unknown_unschedulable_24h',
    'g-ban': 'dead_account',
    'g-off': 'disabled_account_error',
  })
  assert.equal(r.dead.find((d) => d.id === 'tok').days, 2)
  assert.deepEqual(
    by(r, 'F1').map((i) => i.id),
    ['half'],
  )
  assert.equal(r.dead_by_class['anthropic:dead_token'], 1)
  assert.match(renderInventoryMarkdown(r), /F2 死号与长期不可用的槽（6）/)
})

test('supplier tags, test schedules and active pointers to missing slots', () => {
  const r = buildInventory(
    {
      vms: [vm('a')],
      gemini: { environments: [{ id: 'g1' }], prefs: { g1: { weight: 1 }, gone: { weight: 2 } } },
      supplierTags: { 'vm:a': 's', 'vm:old': 's2', 'gemini:g1': 's', 'gemini:g-old': 's3' },
      testSchedules: ['a', 'old2'],
      activeVm: { file: 'old3', settings: 'a' },
    },
    { now: NOW },
  )
  assert.deepEqual(
    by(r, 'D3')
      .map((i) => `${i.kind}:${i.id}`)
      .sort(),
    [
      'active_vm:file:old3',
      'gemini_slot_prefs:gone',
      'supplier_tag:gemini:g-old',
      'supplier_tag:vm:old',
      'test_schedule:old2',
    ],
  )
})

test('CRAG intents are reported without permits', () => {
  const r = buildInventory(
    {
      vms: [vm('a')],
      crag: {
        claude: {
          roster_intent: { vm_id: 'gone', action: 'release', proven: false },
          sync_pending: true,
          deferred_releases: [{ vm_id: 'gone2', proven: true }],
        },
        gemini: null,
      },
    },
    { now: NOW },
  )
  const kinds = by(r, 'C1')
    .map((i) => i.kind)
    .sort()
  assert.deepEqual(kinds, ['deferred_release', 'roster_intent', 'sync_pending'])
})

test('file readers: slot files and CRAG intent files', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-inv-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const vms = path.join(root, 'vms')
  fs.mkdirSync(path.join(vms, 'a'), { recursive: true })
  fs.mkdirSync(path.join(vms, 'orphan-dir'))
  fs.writeFileSync(path.join(vms, 'a.json'), JSON.stringify({ id: 'a', status: 'running' }))
  fs.writeFileSync(path.join(vms, 'a-chat.json'), '{}')
  fs.writeFileSync(path.join(vms, 'active.json'), JSON.stringify({ active_vm: 'a' }))
  fs.writeFileSync(path.join(vms, 'bad.json'), '{')
  const files = readSlotFiles(root)
  assert.deepEqual(
    files.vms.map((v) => v.id),
    ['a'],
  )
  assert.deepEqual(files.vmDirs.sort(), ['a', 'orphan-dir'])
  assert.deepEqual(files.chatFiles, ['a'])
  assert.equal(files.active, 'a')
  assert.equal(files.errors.length, 1)

  const priv = path.join(root, 'data', 'crag-subscription', 'private')
  fs.mkdirSync(priv, { recursive: true })
  fs.mkdirSync(path.join(root, 'data', 'crag-subscription', 'public'))
  fs.writeFileSync(
    path.join(priv, 'roster.json'),
    JSON.stringify({ vm_id: 'x', action: 'release', permit_sha256: 'secret' }),
  )
  fs.writeFileSync(
    path.join(priv, 'deleted-slots.json'),
    JSON.stringify([{ vm_id: 'y', proven: true, permit_sha256: 'p' }]),
  )
  const crag = readCrag(root)
  assert.equal(crag.gemini, null)
  assert.deepEqual(crag.claude.roster_intent, { vm_id: 'x', action: 'release', proven: null, reclaim: null })
  assert.deepEqual(crag.claude.deferred_releases, [{ vm_id: 'y', proven: true, at: null }])
  assert.ok(!JSON.stringify(crag).includes('secret'))
})

test('panel runner: single flight, caches the last report, 404 before the first run', async () => {
  const { createSlotInventoryRunner, handleSlotInventoryRoute } = await import(
    '../../src/lib/admin/slot-inventory-runner.mjs'
  )
  let calls = 0
  let seenArgs = null
  const exec = (_bin, args, _opts, cb) => {
    calls++
    seenArgs = args
    setTimeout(() => cb(null, JSON.stringify({ summary: { A1: 1 } }), ''), 5)
  }
  const runner = createSlotInventoryRunner({ projectRoot: '/opt/x', baseUrl: 'http://h:1', exec })
  const out = []
  const json = (_res, status, body) => out.push({ status, body })
  const call = (q) =>
    handleSlotInventoryRoute({
      req: { method: 'GET' },
      res: {},
      url: new URL(`http://x/api/panel/lifecycle/reconcile${q}`),
      json,
      runner,
    })
  assert.equal(await call(''), true)
  assert.equal(out[0].status, 404)
  await Promise.all([call('?run=1'), call('?run=1')])
  assert.equal(calls, 1)
  assert.ok(
    seenArgs.includes('--json') && seenArgs.includes('--root=/opt/x') && seenArgs.includes('--panel-url=http://h:1'),
  )
  assert.equal(out[1].status, 200)
  await call('')
  assert.deepEqual(out.at(-1).body.data.summary, { A1: 1 })
  assert.equal(
    await handleSlotInventoryRoute({
      req: { method: 'POST' },
      res: {},
      url: new URL('http://x/api/panel/lifecycle/reconcile'),
      json,
      runner,
    }),
    false,
  )
})

test('panel runner surfaces a failed run as 500', async () => {
  const { createSlotInventoryRunner, handleSlotInventoryRoute } = await import(
    '../../src/lib/admin/slot-inventory-runner.mjs'
  )
  const runner = createSlotInventoryRunner({
    projectRoot: '/opt/x',
    exec: (_b, _a, _o, cb) => cb(new Error('boom'), '', 'db down'),
  })
  const out = []
  await handleSlotInventoryRoute({
    req: { method: 'GET' },
    res: {},
    url: new URL('http://x/api/panel/lifecycle/reconcile?run=1'),
    json: (_r, status, body) => out.push({ status, body }),
    runner,
  })
  assert.equal(out[0].status, 500)
  assert.match(out[0].body.error.message, /db down/)
})

test('reserved vms/ dirs are not orphans; a pool holding only orphans is empty; image kinds and sizes', async () => {
  const { parseSize } = await import('../../src/lib/vm/slot-inventory.mjs')
  assert.equal(parseSize('1.59GB'), 1590000000)
  assert.equal(parseSize('512MB'), 512000000)
  assert.equal(parseSize('n/a'), null)
  const r = buildInventory(
    {
      vms: [vm('a')],
      vmDirs: ['a', 'run'],
      db: {
        vm_pools: [{ id: 'p-dead', name: '作废', enabled: 1 }],
        vm_pool_members: [],
        scheduler_pools: [],
        scheduler_pool_members: [{ pool_id: 'p-dead', node_type: 'claude_vm', node_id: 'ghost' }],
      },
      hosts: [
        {
          id: 'local',
          containers: [container('a')],
          images: [{ id: 'sha256:cp', repository: 'ghcr.io/x/vm2api', tag: 'v1', size: '1.5GB' }],
        },
      ],
    },
    { now: NOW },
  )
  assert.equal(by(r, 'B3').length, 0)
  const d2 = by(r, 'D2')
  assert.deepEqual(
    d2.map((i) => [i.id, i.members, i.orphan_members]),
    [['p-dead', 0, true]],
  )
  assert.deepEqual(
    by(r, 'G1').map((i) => [i.kind, i.bytes]),
    [['control_plane', 1500000000]],
  )
})

test('read-only guarantees: the PG session is a READ ONLY transaction that is always rolled back', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'slot-inv-pg-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.writeFileSync(path.join(root, 'package.json'), '{"name":"x","type":"commonjs"}')
  fs.mkdirSync(path.join(root, 'node_modules', 'pg'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'node_modules', 'pg', 'index.js'),
    `const log = (global.__invPgLog = global.__invPgLog || [])
exports.Client = class {
  async connect() { log.push('connect') }
  async query(sql) { log.push(sql); return { rows: [] } }
  async end() { log.push('end') }
}
`,
  )
  const saved = { driver: process.env.VM2API_DB_DRIVER, url: process.env.DATABASE_URL }
  process.env.VM2API_DB_DRIVER = 'postgres'
  process.env.DATABASE_URL = 'postgres://inventory.invalid/db'
  t.after(() => {
    for (const [k, v] of [
      ['VM2API_DB_DRIVER', saved.driver],
      ['DATABASE_URL', saved.url],
    ]) {
      if (v === undefined) delete process.env[k]
      else process.env[k] = v
    }
    delete global.__invPgLog
  })
  await readDb(root)
  const log = global.__invPgLog
  assert.equal(log[0], 'connect')
  assert.equal(log[1], 'BEGIN READ ONLY', 'the first statement must open a READ ONLY transaction')
  const statements = log.slice(2, -2)
  assert.ok(statements.length > 5)
  assert.ok(
    statements.every((sql) => /^\s*SELECT\b/i.test(sql)),
    'only SELECT statements run in between',
  )
  assert.deepEqual(log.slice(-2), ['ROLLBACK', 'end'], 'the transaction is rolled back, never committed')
})

test('read-only guarantees: docker is only asked to list containers (including stopped ones) and images', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'slot-inv-docker-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const bin = path.join(root, 'bin')
  fs.mkdirSync(bin)
  const logFile = path.join(root, 'docker-args.log')
  fs.writeFileSync(path.join(bin, 'docker'), `#!/bin/sh\necho "$@" >> ${JSON.stringify(logFile)}\nexit 0\n`, {
    mode: 0o755,
  })
  const savedPath = process.env.PATH
  process.env.PATH = `${bin}${path.delimiter}${savedPath}`
  t.after(() => {
    process.env.PATH = savedPath
  })
  const hosts = await readHosts(root)
  assert.equal(hosts[0].id, 'local')
  const calls = fs.readFileSync(logFile, 'utf8').trim().split('\n')
  assert.equal(calls.length, 2)
  assert.match(calls[0], /^ps -a --no-trunc /, 'stopped containers must be listed too')
  assert.match(calls[1], /^images --no-trunc /)
})
