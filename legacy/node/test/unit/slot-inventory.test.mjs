import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { localDocker } from '../../src/lib/cluster/docker-remote.mjs'
import { buildInventory, renderInventoryMarkdown } from '../../src/lib/vm/slot-inventory.mjs'
import {
  collectSnapshot,
  readCrag,
  readDb,
  readHosts,
  readSlotFiles,
  resolveDirs,
} from '../../../scripts/slot-inventory.mjs'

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

test('a clean snapshot reports nothing', () => {
  const r = buildInventory(
    {
      vms: [vm('a')],
      vmDirs: ['a'],
      hosts: [{ id: 'local', containers: [container('a')], images: [] }],
      db: {
        proxies: [{ id: 'px-a', bound_vm_id: 'a', enabled: 1, status: 'ok' }],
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
      db: {
        proxies: [
          { id: 'px-a', bound_vm_id: '["a","gone"]', enabled: 1, status: 'ok' },
          { id: 'px-free', bound_vm_id: null, enabled: 1, status: 'ok', owner_user_id: null, geo_ip: '1.2.3.4' },
          { id: 'px-dead', bound_vm_id: null, enabled: 0, status: 'dead' },
          { id: 'px-gem', bound_vm_id: 'gemini-1', enabled: 1, status: 'ok' },
          { id: 'px-retired', bound_vm_id: null, enabled: 1, status: 'ok', retired_for: '{"email":"x"}' },
        ],
      },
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
      db: {
        proxies: [
          { id: 'px-a', bound_vm_id: 'a', enabled: 1 },
          { id: 'px-lonely', bound_vm_id: null, enabled: 1, status: 'dead' },
        ],
      },
      hosts: [
        {
          id: 'local',
          containers: [
            container('a'),
            container('zombie', 'exited'),
            { name: 'kin-cp-egress-px-lonely', state: 'running', labels: { 'kin.egress.proxy': 'px-lonely' } },
          ],
          images: [
            { id: 'sha256:0123456789abcdef0000', tags: ['ghcr.io/x/kin-kvm:12'], bytes: 1e9 },
            { id: 'sha256:aaaaaaaaaaaabbbbbbbb', tags: ['ghcr.io/x/kin-kvm:13'] },
            { id: 'sha256:other', tags: ['postgres:18'] },
            // A base image new slots are built from: kept on purpose, nothing runs it.
            { id: 'sha256:base', tags: ['ghcr.io/x/kin-os-debian:12'] },
          ],
        },
        { id: 'node-1', containers: [{ name: 'kin-eg-c', state: 'running', labels: { 'kin.egress.vm': 'c' } }] },
        { id: 'node-x', error: 'connection refused' },
      ],
      baseImages: ['ghcr.io/x/kin-os-debian:12'],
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
    ['sha256:0123456789abcdef0000'],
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
        scheduler_pools: [],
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
      db: {
        proxies: [{ id: 'px-g', bound_vm_id: 'gemini-x', enabled: 1 }],
        scheduler_node_penalties: [{ node_type: 'gemini_env', node_id: 'gemini-x' }],
      },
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
          { id: 'g-off', status: 'disabled', account: { state: 'error', email: 'off@x' } },
        ],
        prefs: {
          'g-ban': { unschedulable: { reason: 'permanent_ban', at: ago(72) } },
          'g-off': { slot_code: 'G-9' },
        },
      },
    },
    { now: NOW },
  )
  const cls = Object.fromEntries(r.dead.map((d) => [d.id, d.class]))
  const off = r.dead.find((d) => d.id === 'g-off')
  assert.deepEqual([off.email, off.slot_code], ['off@x', 'G-9'], 'nested host-list fields, as the panel reads them')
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
      db: { settings: {} },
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
  const crag = readCrag(path.join(root, 'data'))
  assert.equal(crag.gemini, null)
  assert.deepEqual(crag.claude.roster_intent, { vm_id: 'x', action: 'release', proven: null, reclaim: null })
  assert.deepEqual(crag.claude.deferred_releases, [{ vm_id: 'y', proven: true, at: null }])
  assert.ok(!JSON.stringify(crag).includes('secret'))
})

test('reserved vms/ dirs are not orphans; a pool holding only orphans is empty; image kinds and sizes', () => {
  const r = buildInventory(
    {
      vms: [vm('a')],
      vmDirs: ['a'],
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
          images: [{ id: 'sha256:cp', tags: ['ghcr.io/x/vm2api:v1'], bytes: 1500000000 }],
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

test('read-only guarantees: the Docker API is only asked (GET) to list containers, stopped ones too, and images', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'slot-inv-docker-'))
  const calls = []
  const servers = []
  const serve = async (sock, id) => {
    const srv = http.createServer((req, res) => {
      calls.push(`${id} ${req.method} ${req.url}`)
      res.setHeader('content-type', 'application/json')
      if (req.url.startsWith('/containers/json'))
        res.end(
          JSON.stringify([
            { Names: ['/kin-a'], Id: 'c1', Image: 'kin:1', ImageID: 'sha256:ab', State: 'exited', Labels: { x: '1' } },
          ]),
        )
      else res.end(JSON.stringify([{ Id: 'sha256:ab', RepoTags: ['kin:1'], Size: 5, Created: 1 }]))
    })
    await new Promise((r) => srv.listen(sock, r))
    servers.push(srv)
  }
  t.after(async () => {
    for (const srv of servers) await new Promise((r) => srv.close(r))
    fs.rmSync(root, { recursive: true, force: true })
  })
  await serve(path.join(root, 'local.sock'), 'local')
  fs.mkdirSync(path.join(root, 'node-1'))
  await serve(path.join(root, 'node-1', 'docker.sock'), 'node-1')
  const hosts = await readHosts(root, { connect: (sock) => localDocker(sock || path.join(root, 'local.sock')) })
  assert.deepEqual(
    hosts.map((h) => h.id),
    ['local', 'node-1'],
  )
  assert.deepEqual(hosts[0].containers[0], {
    name: 'kin-a',
    id: 'c1',
    image: 'kin:1',
    image_id: 'sha256:ab',
    state: 'exited',
    status: undefined,
    labels: { x: '1' },
  })
  assert.deepEqual(hosts[0].images[0], {
    id: 'sha256:ab',
    tags: ['kin:1'],
    bytes: 5,
    created: '1970-01-01T00:00:01.000Z',
  })
  assert.deepEqual(calls.sort(), [
    'local GET /containers/json?all=1',
    'local GET /images/json',
    'node-1 GET /containers/json?all=1',
    'node-1 GET /images/json',
  ])
})

/** pg.Client stand-in: records every statement; `fail` names the table whose read throws. */
function fakeClient(log, { fail = null } = {}) {
  return class {
    constructor(cfg) {
      log.push({ cfg })
    }
    async connect() {
      log.push('connect')
    }
    async query(sql) {
      log.push(sql)
      if (fail && new RegExp(`FROM ${fail}\\b`).test(sql)) throw new Error(`relation "${fail}" broke`)
      if (/FROM vms\b/.test(sql)) return { rows: [{ id: 'a' }] }
      return { rows: [] }
    }
    async end() {
      log.push('end')
    }
  }
}

test('read-only guarantees: one READ ONLY transaction, SELECTs behind savepoints, always rolled back', async () => {
  const log = []
  await readDb({ env: { DATABASE_URL: 'postgres://inv.invalid/db' }, Client: fakeClient(log) })
  const sql = log.filter((l) => typeof l === 'string')
  assert.equal(sql[0], 'connect')
  assert.equal(sql[1], 'BEGIN READ ONLY', 'the first statement must open a READ ONLY transaction')
  assert.equal(sql[2], "SET LOCAL lock_timeout = '2s'")
  const body = sql.slice(3, -2)
  assert.ok(body.filter((q) => /^\s*SELECT\b/i.test(q)).length > 5)
  assert.ok(
    body.every((q) => /^\s*(SELECT|SAVEPOINT inv|RELEASE SAVEPOINT inv|ROLLBACK TO SAVEPOINT inv)\b/i.test(q)),
    'only SELECT and savepoint statements run in between',
  )
  assert.deepEqual(sql.slice(-2), ['ROLLBACK', 'end'], 'the transaction is rolled back, never committed')
  assert.equal(log[0].cfg.statement_timeout, 30_000)
  assert.ok(!body.some((q) => /SELECT \* FROM proxies/.test(q)), 'no secret proxy column is read')
})

test('database settings come from the server resolver, never a SQLite file', async () => {
  const log = []
  await readDb({
    env: { VM2API_PG_HOST: 'db.invalid', VM2API_PG_USER: 'u', VM2API_PG_DATABASE: 'd' },
    Client: fakeClient(log),
  })
  assert.equal(log[0].cfg.host, 'db.invalid')
  assert.equal(log[0].cfg.database, 'd')
  assert.deepEqual(await readDb({ env: {}, Client: fakeClient([]) }), { fatal: 'no PostgreSQL connection configured' })
  await assert.rejects(readDb({ env: { VM2API_DB_DRIVER: 'sqlite' }, Client: fakeClient([]) }), /SQLite/)
})

test('one failed table read leaves the others intact and its checks skipped', async () => {
  const log = []
  const db = await readDb({
    env: { DATABASE_URL: 'postgres://inv.invalid/db' },
    Client: fakeClient(log, { fail: 'proxies' }),
  })
  assert.equal(db.proxies, null)
  assert.match(db.errors.proxies, /broke/)
  assert.deepEqual(db.vms, [{ id: 'a' }], 'reads after the failure still return rows')
  assert.ok(log.includes('ROLLBACK TO SAVEPOINT inv'))
  const r = buildInventory({ vms: [vm('a')], db: { ...db, vms: [{ id: 'a' }] } }, { now: NOW })
  assert.match(r.coverage.A1, /skipped/)
  assert.match(r.coverage.A3, /skipped/)
  assert.equal(r.totals.proxies, null)
  assert.match(r.coverage.D1, /^ok$/)
})

test('slot kind, credential and runtime come from the shared helpers', () => {
  const r = buildInventory(
    {
      vms: [
        // Codex on the host: no container expected, credential in vm.codex.
        { id: 'cx', status: 'running', created_at: ago(100), codex_kernel: 'codex', codex: { has_access: true } },
        // Claude with only a refresh token still counts as credentialed.
        vm('rt', { claude: { has_refresh: true } }),
      ],
      hosts: [{ id: 'local', containers: [container('rt')], images: [] }],
    },
    { now: NOW },
  )
  assert.equal(by(r, 'B2').length, 0, 'host Codex runs no container')
  assert.equal(by(r, 'F1').length, 0, 'refresh-only and codex credentials count')
})

test('non-slot scheduler nodes (api_endpoint …) are not D1/D2 orphans', () => {
  const r = buildInventory(
    {
      vms: [vm('a')],
      gemini: { environments: [] },
      db: {
        scheduler_pools: [{ id: 'sp', enabled: 1 }],
        vm_pools: [],
        vm_pool_members: [],
        scheduler_pool_members: [{ pool_id: 'sp', node_type: 'api_endpoint', node_id: 'ep-1' }],
        scheduler_node_penalties: [{ node_type: 'api_endpoint', node_id: 'ep-1' }],
        scheduler_sticky_bindings: [{ node_type: 'api_endpoint', node_id: 'ep-1' }],
      },
    },
    { now: NOW },
  )
  assert.equal(by(r, 'D1').length, 0)
  assert.equal(by(r, 'D2').length, 0, 'a pool of endpoints is not empty')
})

test('an unreachable Gemini host is unknown, not zero environments', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-inv-gem-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'))
  const snap = await collectSnapshot({
    root,
    docker: false,
    env: {},
    callHost: async () => {
      throw new Error('connect ENOENT gemini-host.sock')
    },
  })
  assert.match(snap.errors.gemini, /ENOENT/)
  assert.equal(snap.gemini?.environments, undefined)
  const r = buildInventory(
    {
      ...snap,
      vms: [],
      supplierTags: { 'gemini:gemini-1': 's' },
      gemini: { prefs: { 'gemini-1': { weight: 1 } } },
      db: {
        settings: {},
        scheduler_pool_members: [{ pool_id: 'sp', node_type: 'gemini_env', node_id: 'gemini-1' }],
        slot_identities: [{ slot_id: 'gemini:gemini-1', raw_id: 'gemini-1', provider: 'gemini', active: 1 }],
        accounts: [{ id: 'g', vm_id: 'gemini-1' }],
      },
    },
    { now: NOW },
  )
  assert.equal(r.totals.gemini_environments, null)
  assert.equal(by(r, 'D1').length, 0)
  assert.equal(by(r, 'D3').length, 0)
  // The list call is the host's own read, never the panel route that reconciles seats.
  const calls = []
  const ok = await collectSnapshot({
    root,
    docker: false,
    env: {},
    callHost: async (op, args) => {
      calls.push(op)
      return { environments: [{ id: 'gemini-1' }] }
    },
  })
  assert.deepEqual(calls, ['list'])
  assert.deepEqual(ok.gemini.environments, [{ id: 'gemini-1' }])
})

test('the panel runner never calls back over HTTP and keeps the report on disk', async (t) => {
  const { createSlotInventoryRunner, handleSlotInventoryRoute } = await import(
    '../../src/lib/admin/slot-inventory-runner.mjs'
  )
  const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-inv-run-'))
  t.after(() => fs.rmSync(dataDir, { recursive: true, force: true }))
  let calls = 0
  let seenArgs = null
  let finish = null
  const exec = (_bin, args, _opts, cb) => {
    calls++
    seenArgs = args
    finish = () => cb(null, JSON.stringify({ summary: { A1: 1 } }), '')
  }
  const runner = createSlotInventoryRunner({ projectRoot: '/opt/x', dataDir, exec })
  const out = []
  const call = (q) =>
    handleSlotInventoryRoute({
      req: { method: 'GET' },
      res: {},
      url: new URL(`http://x/api/panel/lifecycle/reconcile${q}`),
      json: (_res, status, body) => out.push({ status, body }),
      runner,
    })
  await call('')
  assert.equal(out[0].status, 404)
  await call('?run=1')
  await call('?run=1')
  assert.equal(out[1].status, 202, 'the request returns at once')
  assert.equal(calls, 1, 'single flight')
  assert.ok(seenArgs.includes(`--data-dir=${dataDir}`) && seenArgs.includes('--root=/opt/x'))
  assert.ok(!seenArgs.some((a) => a.startsWith('--panel-url')))
  assert.equal(runner.running, true)
  finish()
  await new Promise((r) => setImmediate(r))
  assert.equal(runner.running, false)
  const file = path.join(dataDir, 'slot-inventory', 'last.json')
  assert.equal(fs.statSync(file).mode & 0o777, 0o600)
  // A new process (the other color) answers with the same report.
  const other = createSlotInventoryRunner({ projectRoot: '/opt/x', dataDir, exec })
  out.length = 0
  await handleSlotInventoryRoute({
    req: { method: 'GET' },
    res: {},
    url: new URL('http://x/api/panel/lifecycle/reconcile'),
    json: (_res, status, body) => out.push({ status, body }),
    runner: other,
  })
  assert.equal(out[0].status, 200)
  assert.deepEqual(out[0].body.data.summary, { A1: 1 })
})

test('panel runner records a failed run without losing the previous report', async (t) => {
  const { createSlotInventoryRunner } = await import('../../src/lib/admin/slot-inventory-runner.mjs')
  const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-inv-fail-'))
  t.after(() => fs.rmSync(dataDir, { recursive: true, force: true }))
  let fail = false
  const runner = createSlotInventoryRunner({
    projectRoot: '/opt/x',
    dataDir,
    exec: (_b, _a, _o, cb) => (fail ? cb(new Error('boom'), '', 'db down') : cb(null, '{"summary":{}}', '')),
  })
  await runner.start()
  fail = true
  await runner.start()
  assert.match(runner.lastError.message, /db down/)
  assert.deepEqual(runner.readLast().summary, {})
})

test('data dirs follow the server, BIGINT times as strings, image in use by id, gemini deferred file', (t) => {
  assert.deepEqual(resolveDirs('/opt/v', { env: {} }), {
    data: '/opt/v/data',
    crag: '/opt/v/src/data',
    clusterSockets: '/opt/v/data/cluster',
  })
  assert.deepEqual(resolveDirs('/opt/v', { env: { KIN_DATA_DIR: '/d', VM2API_CLUSTER_SOCKET_DIR: '/s' } }), {
    data: '/d',
    crag: '/d',
    clusterSockets: '/s',
  })
  // The panel passes its data dir; CRAG files still live where crag-subscription-paths.mjs puts them.
  assert.equal(resolveDirs('/opt/v', { dataDir: '/opt/v/data', env: {} }).crag, '/opt/v/src/data')

  const r = buildInventory(
    {
      // pg hands BIGINT epoch-ms columns back as strings.
      vms: [vm('a'), vm('b', { unschedulable: { reason: 'odd_state', at: String(NOW - 2 * 86_400_000) } })],
      db: { sticky_sessions: [{ vm_id: 'gone-live' }] },
      hosts: [
        {
          id: 'local',
          containers: [{ ...container('a'), image: 'ghcr.io/x/kin-kvm:old', image_id: 'sha256:abcdef0123456789ffff' }],
          images: [{ id: 'sha256:abcdef0123456789ffff', tags: [] }],
        },
      ],
    },
    { now: NOW },
  )
  assert.deepEqual(
    by(r, 'D1').map((i) => i.id),
    ['gone-live'],
  )
  assert.equal(by(r, 'G1').length, 0, 'an untagged image a container runs by id is in use')
  assert.deepEqual(
    r.dead.map((d) => [d.id, d.class]),
    [['b', 'unknown_unschedulable_24h']],
  )

  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-inv-crag-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const priv = path.join(root, 'crag-gemini-subscription', 'private')
  fs.mkdirSync(priv, { recursive: true })
  fs.writeFileSync(path.join(priv, 'deferred-releases.json'), JSON.stringify([{ vm_id: 'gemini-9' }]))
  assert.deepEqual(
    readCrag(root).gemini.deferred_releases.map((d) => d.vm_id),
    ['gemini-9'],
  )
})

test('reserved names under vms/ are skipped by the shared list', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-inv-res-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const dir = path.join(root, 'vms')
  fs.mkdirSync(dir)
  for (const n of ['create', 'import', 'package', 'run', 'a']) fs.mkdirSync(path.join(dir, n))
  for (const n of ['create.json', 'create-options.json', 'a.json']) fs.writeFileSync(path.join(dir, n), '{}')
  const files = readSlotFiles(root)
  assert.deepEqual(
    files.vms.map((v) => v.id),
    ['a'],
  )
  assert.deepEqual(files.vmDirs, ['a'])
})

test('egress residue of deleted proxies is reported from the shared scanner', () => {
  const r = buildInventory(
    {
      vms: [],
      egressResidue: {
        items: [{ kind: 'network', name: 'kin-eg-old', reason: 'no live proxy' }],
        unavailable: ['iptables'],
      },
    },
    { now: NOW },
  )
  assert.deepEqual(
    by(r, 'A2_full').map((i) => [i.id, i.kind]),
    [['kin-eg-old', 'network']],
  )
  assert.match(r.coverage.A2_full, /partial: unreadable iptables/)
})

test('every inventory query runs against the real schema', async (t) => {
  const { getTestPgUrl, openTestDatabase } = await import('../lib/pg-test-db.mjs')
  if (!getTestPgUrl()) return t.skip('VM2API_TEST_PG_URL not set')
  const tdb = await openTestDatabase({ prefix: 'slot_inv', global: true })
  t.after(() => tdb.close())
  const now = Date.now()
  await tdb.pgPool.query(
    `INSERT INTO sticky_sessions (key, vm_id, expires_at) VALUES ('old', 'gone-old', $1), ('live', 'gone-live', $2)`,
    [now - 60_000, now + 600_000],
  )
  for (const [id, exp] of [
    ['gone-old', now - 60_000],
    ['gone-live', now + 600_000],
  ])
    await tdb.pgPool.query(
      `INSERT INTO scheduler_sticky_bindings (scope_kind, pool_id, model_family, identity_id, node_type, node_id,
         bound_at_ms, last_seen_ms, expires_at_ms) VALUES ('k', 'p', 'm', $1, 'claude_vm', $1, 0, 0, $2)`,
      [id, exp],
    )
  const db = await readDb({ env: { DATABASE_URL: tdb.schemaUrl } })
  assert.deepEqual(db.errors, {}, JSON.stringify(db.errors))
  // Expired sticky rows (BIGINT epoch ms, a string in JS) stay out of D1.
  const r = buildInventory({ vms: [], db }, { now })
  assert.deepEqual(
    by(r, 'D1')
      .map((i) => `${i.table}:${i.id}`)
      .sort(),
    ['scheduler_sticky_bindings:gone-live', 'sticky_sessions:gone-live'],
  )
  assert.deepEqual(db.proxies, [])
  assert.ok(db.settings && typeof db.settings === 'object')
})
