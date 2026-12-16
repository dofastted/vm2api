import { test, beforeEach, afterEach } from 'node:test'
import assert from 'node:assert/strict'
import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { getDb } from '../../src/lib/db/database.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { VmsRepo } from '../../src/lib/db/repos/vms-repo.mjs'
import { UsersRepo } from '../../src/lib/db/repos/users-repo.mjs'
import { VmPoolsRepo } from '../../src/lib/db/repos/vm-pools-repo.mjs'
import { encryptString, decryptString, isEncrypted } from '../../src/lib/db/secure.mjs'
import {
  initVmDbSync,
  stopVmWatch,
  syncVmFile,
  removeVmFromDb,
  clearActiveVmFromDb,
  reconcileVms,
  setVmDbSyncPgPool,
  flushVmDbSyncAsync,
  resetVmDbSyncState,
  getVmDbSyncFailureCount,
  startVmWatch,
} from '../../src/lib/vm/vm-db-sync.mjs'
import { setVmWriteHook, atomicWriteJson } from '../../src/lib/vm/vm-file.mjs'
import { persistOauthToVm } from '../../src/lib/oauth/oauth-credentials.mjs'
import { clearScheduleHold, setVmSchedulable, setActiveVm } from '../../src/lib/vm/vm-registry.mjs'

let project
let closeTestDb = null

function seedVmFile(id = 'vm-t1', extra = {}) {
  const dir = path.join(project, 'vms')
  fs.mkdirSync(dir, { recursive: true })
  const vm = {
    id,
    name: 'test',
    status: 'running',
    timezone: 'UTC',
    claude: {
      access_token: 'sk-ant-oat01-AAA',
      refresh_token: 'sk-ant-ort01-BBB',
      session_key: 'sk-ant-sid01-CCC',
      email: 't@x.io',
      account_uuid: 'acct-1',
      expires_at: 1893456000,
      source: 'test',
    },
    ...extra,
  }
  fs.writeFileSync(path.join(dir, `${id}.json`), JSON.stringify(vm, null, 2))
  return vm
}

beforeEach(async () => {
  project = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vmsync-'))
  const opened = await openTestDatabase({ global: true })
  closeTestDb = opened.close
})

afterEach(async () => {
  stopVmWatch()
  setVmWriteHook(null)
  setVmDbSyncPgPool(null)
  resetVmDbSyncState()
  if (closeTestDb) {
    await closeTestDb()
    closeTestDb = null
  }
  fs.rmSync(project, { recursive: true, force: true })
  delete process.env.KIN_DB_SECRET
})

test('initVmDbSync reconciles existing vm files into DB (credentials included)', () => {
  seedVmFile('vm-t1')
  setActiveVm(project, 'vm-t1')
  const res = initVmDbSync(project, { watch: false })
  assert.equal(res.upserted, 1)
  const repo = new VmsRepo(getDb())
  const row = repo.get('vm-t1')
  assert.equal(row.access_token, null)
  assert.equal(row.refresh_token, null)
  assert.equal(row.session_key, null)
  assert.equal(row.email, 't@x.io')
  assert.equal(row.vm.claude.access_token, undefined)
  assert.equal(row.vm.claude.has_access, true)
  assert.equal(row.vm.claude.has_refresh, true)
  assert.equal(repo.getActiveVmId(), 'vm-t1')
})

test('startup reclaims deleted users assigned VMs, including DB-only restored records', async () => {
  process.env.KIN_DB_SECRET = 'reclaim-test-secret'
  const users = new UsersRepo(getDb())
  for (const id of ['deleted-owner', 'live-owner', 'disabled-owner']) {
    users.insert({ id, username: id, password_hash: 'unused', role: 'user', enabled: id !== 'disabled-owner' })
  }
  users.remove('deleted-owner')
  seedVmFile('assigned', { owner_user_id: 'deleted-owner', origin: 'admin_assigned' })
  seedVmFile('legacy', { owner_user_id: 'deleted-owner' })
  seedVmFile('private', { owner_user_id: 'deleted-owner', origin: 'user_created' })
  seedVmFile('live', { owner_user_id: 'live-owner', origin: 'admin_assigned' })
  seedVmFile('disabled', { owner_user_id: 'disabled-owner', origin: 'admin_assigned' })
  seedVmFile('unknown', { owner_user_id: 'unknown-owner', origin: 'admin_assigned' })
  const restored = seedVmFile('restored', { owner_user_id: 'deleted-owner', origin: 'admin_assigned' })
  const repo = new VmsRepo(getDb())
  repo.upsertFromVmJson(restored)
  fs.rmSync(path.join(project, 'vms', 'restored.json'))

  const result = initVmDbSync(project, { watch: false })
  await flushVmDbSyncAsync()
  assert.deepEqual(result.reclaimed_vm_ids.sort(), ['assigned', 'legacy', 'restored'])
  for (const id of result.reclaimed_vm_ids) {
    const vm = JSON.parse(fs.readFileSync(path.join(project, 'vms', `${id}.json`), 'utf8'))
    assert.equal(vm.owner_user_id, null)
    assert.equal(vm.origin, 'platform')
    const row = repo.get(id)
    assert.equal(row.vm.owner_user_id, null)
    const raw = getDb().prepare('SELECT owner_user_id, origin FROM vms WHERE id = ?').get(id)
    assert.equal(raw.owner_user_id, null)
    assert.equal(raw.origin, 'platform')
    assert.equal(row.vm.claude.has_access, true)
    assert.equal(row.encrypted, true)
  }
  for (const [id, owner] of [
    ['private', 'deleted-owner'],
    ['live', 'live-owner'],
    ['disabled', 'disabled-owner'],
    ['unknown', 'unknown-owner'],
  ]) {
    assert.equal(repo.get(id).vm.owner_user_id, owner)
  }
  const before = fs.readFileSync(path.join(project, 'vms', 'assigned.json'), 'utf8')
  assert.deepEqual(initVmDbSync(project, { watch: false }).reclaimed_vm_ids, [])
  assert.equal(fs.readFileSync(path.join(project, 'vms', 'assigned.json'), 'utf8'), before)
})

test('startup ownership recovery skips an unreadable slot and continues with valid assignments', async (t) => {
  const users = new UsersRepo(getDb())
  users.insert({ id: 'deleted-owner', username: 'deleted', password_hash: 'unused', role: 'user' })
  users.remove('deleted-owner')
  seedVmFile('assigned', { owner_user_id: 'deleted-owner', origin: 'admin_assigned' })
  fs.writeFileSync(path.join(project, 'vms', 'broken.json'), '{')
  const warnings = []
  t.mock.method(console, 'warn', (message) => warnings.push(message))

  const result = initVmDbSync(project, { watch: false })
  await flushVmDbSyncAsync()
  assert.deepEqual(result.reclaimed_vm_ids, ['assigned'])
  assert.ok(warnings.some((message) => /ownership recovery skipped broken.json/.test(message)))
  assert.equal(new VmsRepo(getDb()).get('assigned').vm.owner_user_id, null)
})

test('write-through hook mirrors persistOauthToVm into DB', () => {
  seedVmFile('vm-t2')
  initVmDbSync(project, { watch: false })
  const vmPath = path.join(project, 'vms', 'vm-t2.json')
  persistOauthToVm(vmPath, {
    access_token: 'sk-ant-oat01-NEW',
    refresh_token: 'sk-ant-ort01-NEW',
    expires_at: 1893460000,
  })
  const repo = new VmsRepo(getDb())
  const row = repo.get('vm-t2')
  assert.equal(row.access_token, null)
  assert.equal(row.refresh_token, null)
  assert.equal(row.vm.claude.has_access, true)
  assert.equal(row.vm.claude.has_refresh, true)
  assert.equal(row.vm.claude.access_token, undefined)
})

test('vm-registry writes are mirrored (setVmSchedulable)', async () => {
  seedVmFile('vm-t3')
  initVmDbSync(project, { watch: false })
  setVmSchedulable(project, 'vm-t3', false, 'proxy_desynced')
  await flushVmDbSyncAsync()
  const row = new VmsRepo(getDb()).get('vm-t3')
  assert.equal(row.schedulable, false)
  assert.equal(row.vm.schedule_disabled_reason, 'proxy_desynced')
  assert.equal(row.vm.unschedulable.reason, 'proxy_desynced')
})

test('setVmSchedulable preserveStatus keeps running when operator disables', () => {
  seedVmFile('vm-t3c')
  initVmDbSync(project, { watch: false })
  setVmSchedulable(project, 'vm-t3c', false, 'disabled', { preserveStatus: true })
  const off = JSON.parse(fs.readFileSync(path.join(project, 'vms', 'vm-t3c.json'), 'utf8'))
  assert.equal(off.status, 'running')
  assert.equal(off.schedulable, false)
  assert.equal(off.schedule_disabled_reason, 'disabled')
})

test('lifting a worker-reload hold restores soft-paused status to running', () => {
  seedVmFile('vm-t3b')
  initVmDbSync(project, { watch: false })
  setVmSchedulable(project, 'vm-t3b', false, 'proxy_rebind_worker_reload')
  const paused = JSON.parse(fs.readFileSync(path.join(project, 'vms', 'vm-t3b.json'), 'utf8'))
  assert.equal(paused.status, 'paused')
  assert.equal(paused.schedulable, false)
  clearScheduleHold(project, 'vm-t3b', 'maintenance')
  const ready = JSON.parse(fs.readFileSync(path.join(project, 'vms', 'vm-t3b.json'), 'utf8'))
  assert.equal(ready.status, 'running')
  assert.equal(ready.schedulable, true)
  assert.equal(ready.schedule_disabled_reason, null)
})

test('reconcile rebuilds missing vm file from DB (restore pull-up)', () => {
  const vm = seedVmFile('vm-t4')
  initVmDbSync(project, { watch: false })
  const vmPath = path.join(project, 'vms', 'vm-t4.json')
  fs.rmSync(vmPath)
  const res = reconcileVms(project)
  assert.equal(res.rebuilt, 1)
  assert.ok(fs.existsSync(vmPath))
  const back = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  assert.equal(back.claude.access_token, undefined)
  assert.equal(back.claude.has_access, true)
  assert.equal(back.claude.has_refresh, true)
  assert.equal(back.claude.email, vm.claude.email)
})

test('removing a slot drops it from every named pool', () => {
  seedVmFile('vm-p5')
  seedVmFile('vm-p6')
  initVmDbSync(project, { watch: false })
  const pools = new VmPoolsRepo(getDb())
  const pool = pools.insert({ name: 'shared' })
  pools.setMembers(pool.id, ['vm-p5', 'vm-p6'])
  assert.equal(removeVmFromDb('vm-p5'), true)
  assert.deepEqual(pools.get(pool.id).vm_ids, ['vm-p6'])
})

test('reconcile prunes pool members whose slot vanished outside the panel', () => {
  seedVmFile('vm-p7')
  initVmDbSync(project, { watch: false })
  const pools = new VmPoolsRepo(getDb())
  const pool = pools.insert({ name: 'ghosts' })
  pools.setMembers(pool.id, ['vm-p7'])
  getDb()
    .prepare('INSERT INTO vm_pool_members (pool_id, vm_id, created_at) VALUES (?, ?, ?)')
    .run(pool.id, 'niutopia2000', new Date().toISOString())
  const res = reconcileVms(project)
  assert.deepEqual(res.pruned_pool_members, ['niutopia2000'])
  assert.deepEqual(pools.get(pool.id).vm_ids, ['vm-p7'])
})

test('removeVmFromDb drops the row', async () => {
  seedVmFile('vm-t5')
  initVmDbSync(project, { watch: false })
  assert.equal(removeVmFromDb('vm-t5'), true)
  await flushVmDbSyncAsync()
  assert.equal(new VmsRepo(getDb()).get('vm-t5'), null)
})

test('KIN_DB_SECRET encrypts credentials at rest, decrypts on read', () => {
  process.env.KIN_DB_SECRET = 'test-secret-123'
  seedVmFile('vm-t6')
  initVmDbSync(project, { watch: false })
  // raw row must be ciphertext
  const raw = getDb().prepare('SELECT access_token, vm_json, encrypted FROM vms WHERE id = ?').get('vm-t6')
  assert.equal(raw.encrypted, 1)
  assert.equal(raw.access_token, null)
  assert.ok(isEncrypted(raw.vm_json), 'vm_json should be encrypted')
  assert.doesNotMatch(String(raw.vm_json), /sk-ant-oat01/)
  const row = new VmsRepo(getDb()).get('vm-t6')
  assert.equal(row.access_token, null)
  assert.equal(row.vm.claude.has_access, true)
  assert.equal(row.vm.claude.refresh_token, undefined)
})

test('secure round-trip + tamper detection', () => {
  const ct = encryptString('hello', 's3cret')
  assert.ok(isEncrypted(ct))
  assert.equal(decryptString(ct, 's3cret'), 'hello')
  assert.throws(() => decryptString(ct, 'wrong-secret'))
  assert.equal(decryptString('plain-value', 's3cret'), 'plain-value')
})

test('syncVmFile no-ops safely when DB is closed', async () => {
  seedVmFile('vm-t7')
  if (closeTestDb) {
    await closeTestDb()
    closeTestDb = null
  }
  assert.equal(syncVmFile(path.join(project, 'vms', 'vm-t7.json')), false)
  assert.equal(removeVmFromDb('vm-t7'), false)
  // atomicWriteJson still works without a hook/DB
  atomicWriteJson(path.join(project, 'vms', 'vm-t7.json'), { id: 'vm-t7' })
})

test('file newer than DB wins on reconcile (mtime compare)', async () => {
  seedVmFile('vm-t8')
  initVmDbSync(project, { watch: false })
  // simulate external edit with a newer mtime
  await new Promise((r) => setTimeout(r, 20))
  const vmPath = path.join(project, 'vms', 'vm-t8.json')
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  vm.claude.access_token = 'sk-ant-oat01-EXTERNAL'
  fs.writeFileSync(vmPath, JSON.stringify(vm, null, 2))
  const res = reconcileVms(project)
  assert.equal(res.upserted, 1)
  const row = new VmsRepo(getDb()).get('vm-t8')
  assert.equal(row.access_token, null)
  assert.equal(row.vm.claude.has_access, true)
  assert.equal(row.vm.claude.access_token, undefined)
})

test('Codex VM mirror populates email/org_uuid/oauth_expires_at/oauth_source and strips stray codex tokens', () => {
  const dir = path.join(project, 'vms')
  fs.mkdirSync(dir, { recursive: true })
  const vm = {
    id: 'vm-codex-sync',
    name: 'codex-01',
    platform: 'openai',
    status: 'running',
    schedulable: true,
    codex: {
      email: 'codex-user@example.com',
      chatgpt_account_id: 'acct-oai-99',
      expires_at: 1893456999,
      access_token: 'secret-at',
      refresh_token: 'secret-rt',
      id_token: 'secret-id',
      has_access: true,
      has_refresh: true,
    },
  }
  fs.writeFileSync(path.join(dir, 'vm-codex-sync.json'), JSON.stringify(vm, null, 2))
  initVmDbSync(project, { watch: false })
  const row = new VmsRepo(getDb()).get('vm-codex-sync')
  assert.equal(row.email, 'codex-user@example.com')
  assert.equal(row.org_uuid, 'acct-oai-99')
  assert.equal(row.oauth_expires_at, '1893456999')
  assert.equal(row.oauth_source, 'codex-credentials')
  assert.equal(row.access_token, null)
  assert.equal(row.refresh_token, null)
  assert.equal(row.vm.codex.access_token, undefined)
  assert.equal(row.vm.codex.refresh_token, undefined)
  assert.equal(row.vm.codex.id_token, undefined)
  assert.equal(row.vm.codex.has_access, true)
  assert.equal(row.vm.codex.has_refresh, true)
})

test('PG mode removeVmFromDb cancels pending upsert and chains DELETE behind in-flight flush (A1/A8)', async () => {
  seedVmFile('vm-del-queued')
  seedVmFile('vm-del-inflight')

  const pgRows = new Map()
  const executedOps = []
  let releaseInflightUpsert = null
  let holdNextUpsert = false

  const mockPgPool = {
    async query(sql, params) {
      const text = String(sql)
      if (/INSERT INTO vms\b/i.test(text)) {
        // A8: dead token columns must never be written in PG UNNEST
        assert.equal(/access_token|refresh_token|session_key/i.test(text), false, 'dead token cols omitted from PG SQL')
        assert.equal(params.length, 22, 'PG UNNEST upsert must carry 22 live columns')
        if (holdNextUpsert) {
          holdNextUpsert = false
          await new Promise((resolve) => {
            releaseInflightUpsert = resolve
          })
        }
        const ids = params[0] || []
        for (let i = 0; i < ids.length; i += 1) {
          pgRows.set(ids[i], { id: ids[i], vm_json: params[15][i] })
          executedOps.push(`upsert:${ids[i]}`)
        }
        return { rows: [], rowCount: ids.length }
      }
      if (/DELETE FROM vms WHERE id = \$1/i.test(text)) {
        const id = params[0]
        pgRows.delete(id)
        executedOps.push(`delete:${id}`)
        return { rows: [], rowCount: 1 }
      }
      if (/DELETE FROM codex_slot_runtime/i.test(text)) {
        return { rows: [], rowCount: 0 }
      }
      return { rows: [], rowCount: 0 }
    },
  }

  setVmDbSyncPgPool(mockPgPool)

  // Case 1: enqueue upsert then immediately removeVmFromDb before microtask runs -> row never resurrected
  new VmsRepo(getDb()).upsertFromVmJson(
    JSON.parse(fs.readFileSync(path.join(project, 'vms', 'vm-del-queued.json'), 'utf8')),
  )
  syncVmFile(path.join(project, 'vms', 'vm-del-queued.json'))
  assert.equal(removeVmFromDb('vm-del-queued'), true)
  await flushVmDbSyncAsync()
  assert.equal(pgRows.has('vm-del-queued'), false, 'queued upsert must not resurrect deleted slot')
  assert.equal(executedOps.includes('upsert:vm-del-queued'), false)
  assert.ok(executedOps.includes('delete:vm-del-queued'))

  // Case 2: upsert is already in flight when removeVmFromDb runs -> DELETE chains AFTER upsert
  holdNextUpsert = true
  syncVmFile(path.join(project, 'vms', 'vm-del-inflight.json'))
  const inflightFlush = flushVmDbSyncAsync()
  await new Promise((r) => setTimeout(r, 10))
  assert.ok(releaseInflightUpsert, 'upsert must be in flight')
  assert.equal(removeVmFromDb('vm-del-inflight'), true)
  releaseInflightUpsert()
  await inflightFlush
  await flushVmDbSyncAsync()
  assert.equal(pgRows.has('vm-del-inflight'), false, 'chained DELETE must remove row written by in-flight upsert')
  assert.deepEqual(
    executedOps.filter((op) => op.endsWith(':vm-del-inflight')),
    ['upsert:vm-del-inflight', 'delete:vm-del-inflight'],
  )
})

test('PG mode clearActiveVmFromDb resets _lastActiveVmId and chains DELETE onto _pgFlushChain (A9)', async () => {
  const settings = new Map()
  const activeOps = []
  const mockPgPool = {
    async query(sql, params) {
      const text = String(sql)
      if (/INSERT INTO settings\b/i.test(text)) {
        settings.set(params[0], params[1])
        activeOps.push(`set:${params[1]}`)
        return { rows: [], rowCount: 1 }
      }
      if (/DELETE FROM settings WHERE key = \$1/i.test(text)) {
        settings.delete(params[0])
        activeOps.push(`del:${params[0]}`)
        return { rows: [], rowCount: 1 }
      }
      return { rows: [], rowCount: 0 }
    },
  }

  setVmDbSyncPgPool(mockPgPool)
  const activeFile = path.join(project, 'vms', 'active.json')
  fs.mkdirSync(path.dirname(activeFile), { recursive: true })
  fs.writeFileSync(activeFile, JSON.stringify({ active_vm: 'vm-a9' }))

  syncVmFile(activeFile)
  await flushVmDbSyncAsync()
  assert.equal(settings.get('active_vm'), '"vm-a9"')

  // Clear active VM: must reset _lastActiveVmId and delete from settings on _pgFlushChain
  assert.equal(clearActiveVmFromDb(), true)
  await flushVmDbSyncAsync()
  assert.equal(settings.has('active_vm'), false)

  // Re-activating the SAME VM id must not be skipped by a stale _lastActiveVmId
  syncVmFile(activeFile)
  await flushVmDbSyncAsync()
  assert.equal(settings.get('active_vm'), '"vm-a9"')
  assert.deepEqual(activeOps, ['set:"vm-a9"', 'del:active_vm', 'set:"vm-a9"'])
})

test('atomicWriteJson hook passes object to syncVmFile without re-reading disk and reconciles in bulk (A5/A10/A11)', async (t) => {
  seedVmFile('vm-bulk-1')
  seedVmFile('vm-bulk-2')
  seedVmFile('vm-bulk-3')
  initVmDbSync(project, { watch: false })

  // A5: atomicWriteJson passes parsed object directly to hook -> zero fs.readFileSync on vm.json during write-through
  const targetFile = path.join(project, 'vms', 'vm-bulk-1.json')
  let readTargetCount = 0
  const origReadFileSync = fs.readFileSync
  t.mock.method(fs, 'readFileSync', function (p, ...rest) {
    if (String(p) === targetFile) readTargetCount += 1
    return origReadFileSync.call(this, p, ...rest)
  })
  atomicWriteJson(targetFile, { id: 'vm-bulk-1', name: 'direct-pass', status: 'running', claude: { has_access: true } })
  await flushVmDbSyncAsync()
  assert.equal(readTargetCount, 0, 'write-through syncVmFile must skip re-reading vm.json when object is passed')
  assert.equal(new VmsRepo(getDb()).get('vm-bulk-1').name, 'direct-pass')

  // A10: reconcileVms uses 1 bulk mtime SELECT and 1 list query instead of N per-file SELECTs
  const db = getDb()
  const origPrepare = db.prepare.bind(db)
  let mtimeBulkQueries = 0
  let perRowGetQueries = 0
  let fullListQueries = 0
  t.mock.method(db, 'prepare', (sql) => {
    const s = String(sql)
    if (/SELECT id, file_mtime_ms FROM vms/i.test(s)) mtimeBulkQueries += 1
    if (/FROM vms WHERE id = \?/i.test(s)) perRowGetQueries += 1
    if (/FROM vms ORDER BY id/i.test(s)) fullListQueries += 1
    return origPrepare(sql)
  })
  // Reset cached repo so VmsRepo prepares go through mock too
  reconcileVms(project)
  assert.equal(mtimeBulkQueries, 1, 'reconcileVms must load existing mtimes in a single query')
  assert.equal(perRowGetQueries, 0, 'reconcileVms must not loop r.get() per file')
  assert.ok(fullListQueries <= 1, 'reconcileVms must not run r.list() twice')

  // A11: mirror sync failure increments failure counter and emits throttled warn
  const warns = []
  t.mock.method(console, 'warn', (msg) => warns.push(String(msg)))
  const beforeFails = getVmDbSyncFailureCount()
  assert.equal(syncVmFile(path.join(project, 'vms', 'does-not-exist.json')), false)
  assert.equal(syncVmFile(path.join(project, 'vms', 'does-not-exist.json')), false)
  assert.equal(getVmDbSyncFailureCount(), beforeFails + 2)
  assert.equal(warns.length, 1, 'repeated failures for same file within throttle window emit 1 warn')
  assert.match(warns[0], /\[vm-db-sync\] sync failed for does-not-exist\.json/)
})

test('PG mode removeVmFromDb re-queues failed DELETE and succeeds once PG recovers (m4)', async (t) => {
  const pgRows = new Map([
    ['vm-del-retry', { id: 'vm-del-retry' }],
    ['vm-del-recreate', { id: 'vm-del-recreate' }],
  ])
  let failDeletes = true
  const deleteAttempts = []
  const mockPgPool = {
    async query(sql, params) {
      const text = String(sql)
      if (/INSERT INTO vms\b/i.test(text)) {
        const ids = params[0] || []
        for (let i = 0; i < ids.length; i += 1) {
          pgRows.set(ids[i], { id: ids[i], vm_json: params[15][i] })
        }
        return { rows: [], rowCount: ids.length }
      }
      if (/DELETE FROM vms WHERE id = \$1/i.test(text)) {
        const id = params[0]
        deleteAttempts.push(id)
        if (failDeletes) {
          throw new Error('pg connection reset')
        }
        pgRows.delete(id)
        return { rows: [], rowCount: 1 }
      }
      return { rows: [], rowCount: 0 }
    },
  }

  const warns = []
  t.mock.method(console, 'warn', (msg) => warns.push(String(msg)))
  setVmDbSyncPgPool(mockPgPool)

  // Attempt 1 fails -> failure counted, row still in PG, delete re-queued in _pgPendingDeletes
  const beforeFails = getVmDbSyncFailureCount()
  assert.equal(removeVmFromDb('vm-del-retry'), true)
  const r1 = await flushVmDbSyncAsync()
  assert.equal(r1.deleted, 0)
  assert.equal(pgRows.has('vm-del-retry'), true)
  assert.ok(getVmDbSyncFailureCount() >= beforeFails + 1)

  // Duplicate removeVmFromDb while queued deduplicates; still fails while PG is down -> stays queued
  const failsBeforeDup = getVmDbSyncFailureCount()
  assert.equal(removeVmFromDb('vm-del-retry'), true)
  const r2 = await flushVmDbSyncAsync()
  assert.equal(r2.deleted, 0)
  assert.equal(pgRows.has('vm-del-retry'), true)
  assert.ok(getVmDbSyncFailureCount() >= failsBeforeDup + 1)
  assert.equal(warns.length, 1, 'throttled warn for repeated pg-delete failures on same id')

  // PG recovers -> next flush retries the re-queued DELETE once and removes the row
  failDeletes = false
  const attemptsBeforeRecovery = deleteAttempts.length
  const r3 = await flushVmDbSyncAsync()
  assert.equal(r3.deleted, 1)
  assert.equal(deleteAttempts.length, attemptsBeforeRecovery + 1, 'deduplicated pending delete runs once on recovery')
  assert.equal(pgRows.has('vm-del-retry'), false, 'retried DELETE must remove row once PG recovers')
  const attemptsAfterRecovery = deleteAttempts.length
  const r4 = await flushVmDbSyncAsync()
  assert.equal(r4.deleted, 0)
  assert.equal(deleteAttempts.length, attemptsAfterRecovery, 'completed DELETE must not repeat')

  // Recreating a slot while a failed DELETE is queued cancels the stale DELETE so the new row survives
  failDeletes = true
  assert.equal(removeVmFromDb('vm-del-recreate'), true)
  await flushVmDbSyncAsync()
  assert.equal(pgRows.has('vm-del-recreate'), true)
  failDeletes = false
  seedVmFile('vm-del-recreate', { name: 'reborn' })
  syncVmFile(path.join(project, 'vms', 'vm-del-recreate.json'))
  const r5 = await flushVmDbSyncAsync()
  assert.equal(r5.upserted, 1)
  assert.equal(r5.deleted, 0)
  assert.equal(pgRows.has('vm-del-recreate'), true, 'recreated VM must survive stale failed DELETE')
})

test('decryptString enforces 3-part enc:v1 format, 12-byte IV, and 16-byte GCM auth tag against truncation', () => {
  const secret = 'unit-secret-key-gcm'
  const cipher = encryptString('top-secret-token', secret)
  assert.equal(decryptString(cipher, secret), 'top-secret-token')

  assert.throws(() => decryptString('enc:v1:onlyone', secret), /invalid encrypted payload format/)
  assert.throws(() => decryptString('enc:v1:a:b:c:d', secret), /invalid encrypted payload format/)

  const [ivB64, , ctB64] = cipher.slice('enc:v1:'.length).split(':')
  const shortTagB64 = crypto.randomBytes(4).toString('base64')
  assert.throws(() => decryptString(`enc:v1:${ivB64}:${shortTagB64}:${ctB64}`, secret), /auth tag length/)

  const shortIvB64 = crypto.randomBytes(8).toString('base64')
  const validTagB64 = crypto.randomBytes(16).toString('base64')
  assert.throws(() => decryptString(`enc:v1:${shortIvB64}:${validTagB64}:${ctB64}`, secret), /IV length/)
})

test('startVmWatch seeds an mtime baseline so an unmodified record is not re-synced as an external edit', async () => {
  // Regression for the watcher treating records with no baseline as external edits: when a platform
  // replays creation events for files that existed before `fs.watch` started (macOS FSEvents does;
  // Linux inotify does not), the untouched file must not overwrite newer DB state.
  seedVmFile('vm-seed-1', { name: 'file-on-disk' })
  const file = path.join(project, 'vms', 'vm-seed-1.json')

  initVmDbSync(project, { watch: false })
  // `initVmDbSync` itself repairs proxy/SMBIOS fields on disk, so snapshot the record only after it
  // settles; from here on nothing may rewrite the file.
  const contentBefore = fs.readFileSync(file, 'utf8')
  // Drop every baseline to reproduce "loaded with no mtime recorded" without touching the files.
  resetVmDbSyncState()

  // The DB row carries an OLDER file_mtime_ms than the record on disk: this is the only window the
  // baseline protects, because `syncChangedVmFilesPgAsync`'s own `prevMtime < mtimeFloor` guard
  // already covers a newer DB row on its own.
  const repo = new VmsRepo(getDb())
  repo.upsertFromVmJson({ id: 'vm-seed-1', name: 'panel-edited' }, { mtimeMs: 1 })
  assert.equal(repo.get('vm-seed-1').vm.name, 'panel-edited')

  assert.equal(startVmWatch(project), true)

  // Replay the pre-existing file as a watch event without changing content or mtime: rewriting the
  // identical atime/mtime pair wakes the watcher while leaving the compared mtime untouched.
  const statBefore = fs.statSync(file)
  fs.utimesSync(file, statBefore.atime, statBefore.mtime)
  await new Promise((resolve) => setTimeout(resolve, 900))

  assert.equal(fs.readFileSync(file, 'utf8'), contentBefore, 'probe must not rewrite the record')
  assert.equal(
    repo.get('vm-seed-1').vm.name,
    'panel-edited',
    'an unmodified record must not be synced over newer DB state',
  )
})
