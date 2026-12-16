import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import zlib from 'node:zlib'
import { EventEmitter } from 'node:events'
import { spawnSync } from 'node:child_process'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { getDb } from '../../src/lib/db/database.mjs'
import { BackupRepo } from '../../src/lib/db/repos/backup-repo.mjs'
import { SettingsRepo } from '../../src/lib/db/repos/settings-repo.mjs'
import { VmsRepo } from '../../src/lib/db/repos/vms-repo.mjs'
import {
  buildDockerPgUri,
  dumpPgLogicalNdjsonGz,
  isPgVersionMismatchStderr,
  parsePgMajorVersion,
  queryPgServerMajorVersion,
  resolvePgTool,
  restorePgSnapshotJob,
  sha256File,
} from '../../src/lib/admin/backup-core.mjs'
import { BackupService, tarAvailable } from '../../src/lib/admin/backup-service.mjs'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { ensureRedaction, publishRedactionForTests, redactionStatus } from '../../src/lib/redaction/runtime.mjs'
import { stopVmWatch, initVmDbSync } from '../../src/lib/vm/vm-db-sync.mjs'
import { setVmWriteHook } from '../../src/lib/vm/vm-file.mjs'

function seedVm(root, id = 'vm-b1') {
  const vmsDir = path.join(root, 'vms')
  fs.mkdirSync(vmsDir, { recursive: true })
  fs.writeFileSync(
    path.join(vmsDir, `${id}.json`),
    JSON.stringify(
      {
        id,
        name: 'b',
        status: 'running',
        claude: { access_token: 'sk-ant-oat01-BAK', refresh_token: 'sk-ant-ort01-BAK', account_uuid: 'acct-b' },
      },
      null,
      2,
    ),
  )
  fs.writeFileSync(path.join(vmsDir, 'active.json'), JSON.stringify({ active_vm: id }))
}

function buildTarArchive(entries) {
  const stage = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-bak-stage-'))
  const out = path.join(stage, '..', `archive-${Date.now()}-${Math.random().toString(16).slice(2)}.tar.gz`)
  try {
    for (const [relPath, buf] of Object.entries(entries)) {
      const dest = path.join(stage, relPath)
      fs.mkdirSync(path.dirname(dest), { recursive: true })
      fs.writeFileSync(dest, buf)
    }
    const r = spawnSync('tar', ['-czf', out, '-C', stage, '.'], { stdio: 'pipe' })
    assert.equal(r.status, 0, `tar failed: ${String(r.stderr || '')}`)
    return fs.readFileSync(out)
  } finally {
    fs.rmSync(stage, { recursive: true, force: true })
    fs.rmSync(out, { force: true })
  }
}

async function setupBackupEnv(t, svcOverrides = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-bak-'))
  const dataDir = path.join(root, 'data')
  const configDir = path.join(root, 'config')
  fs.mkdirSync(configDir, { recursive: true })
  fs.writeFileSync(path.join(configDir, 'routing.json'), JSON.stringify({ sticky: { enabled: true } }))

  const prevPgContainer = process.env.VM2API_PG_CONTAINER
  process.env.VM2API_PG_CONTAINER = ''
  const testDb = await openTestDatabase({ global: true, prefix: 'bak_svc' })
  const svc = new BackupService({ dataDir, projectRoot: root, configDir, ...svcOverrides })

  t.after(async () => {
    svc.stopScheduler()
    stopVmWatch()
    setVmWriteHook(null)
    publishRedactionForTests(null)
    await testDb.close()
    fs.rmSync(root, { recursive: true, force: true })
    if (prevPgContainer === undefined) delete process.env.VM2API_PG_CONTAINER
    else process.env.VM2API_PG_CONTAINER = prevPgContainer
    delete process.env.KIN_BACKUP_DISABLED
    delete process.env.KIN_BACKUP_INTERVAL_HOURS
    delete process.env.KIN_BACKUP_RETENTION
  })

  const registerSyntheticBackup = async ({ id, fileName, content, kind = 'imported', includes = null }) => {
    const backupDir = path.join(dataDir, 'backups')
    fs.mkdirSync(backupDir, { recursive: true })
    const fp = path.join(backupDir, fileName)
    fs.writeFileSync(fp, content)
    return await new BackupRepo(getDb()).insertAsync({
      id,
      created_at: new Date().toISOString(),
      kind,
      status: 'ok',
      file_path: fp,
      file_name: fileName,
      size_bytes: fs.statSync(fp).size,
      sha256: sha256File(fp),
      db_bytes: fs.statSync(fp).size,
      includes,
      error: null,
      note: null,
    })
  }

  const listRestoreTmpDirs = () => {
    const tmpBase = path.join(dataDir, 'tmp')
    if (!fs.existsSync(tmpBase)) return []
    return fs.readdirSync(tmpBase).filter((name) => name.startsWith('kin-restore-'))
  }

  return { root, dataDir, configDir, testDb, svc, registerSyntheticBackup, listRestoreTmpDirs }
}

test('tar is available in this environment', () => {
  assert.equal(tarAvailable(), true)
})

test('BackupRepo normalizes PG18 BIGINT size_bytes and db_bytes across sync/async reads and writes', async () => {
  const tdb = await openTestDatabase({ prefix: 'vm2api_backup_repo_bigint', global: false })
  try {
    const repo = new BackupRepo(tdb.db, { pgPool: tdb.pgPool })
    const rec1 = await repo.insertAsync({
      id: 'pg_bk_1',
      created_at: '2026-12-08T01:00:00.000Z',
      kind: 'scheduled',
      status: 'ok',
      file_name: 'pg_bk_1.tar.gz',
      size_bytes: 8_388_608,
      db_bytes: 2_097_152,
      includes: ['pg18'],
    })
    assert.strictEqual(rec1.size_bytes, 8_388_608)
    assert.strictEqual(rec1.db_bytes, 2_097_152)
    assert.deepEqual(rec1.includes, ['pg18'])

    // Fractional and empty-string inputs must not trigger PG 22P02 invalid bigint syntax on insertAsync.
    const rec2 = await repo.insertAsync({
      id: 'pg_bk_frac',
      created_at: '2026-12-08T01:05:00.000Z',
      kind: 'manual',
      status: 'failed',
      size_bytes: 524288.9,
      db_bytes: '',
      error: 'aborted',
    })
    assert.strictEqual(rec2.size_bytes, 524288)
    assert.strictEqual(rec2.db_bytes, null)

    const recSync = repo.insert({
      id: 'pg_bk_sync',
      created_at: '2026-12-08T01:10:00.000Z',
      kind: 'manual',
      status: 'ok',
      file_name: 'pg_bk_sync.tar.gz',
      size_bytes: '1048576',
      db_bytes: null,
    })
    assert.strictEqual(recSync.size_bytes, 1048576)
    assert.strictEqual(recSync.db_bytes, null)

    const listed = await repo.listAsync({ limit: 10 })
    const hit = listed.find((r) => r.id === 'pg_bk_1')
    assert.strictEqual(hit?.size_bytes, 8_388_608)
    assert.strictEqual((await repo.lastSuccessfulAsync())?.size_bytes, 1048576)
  } finally {
    await tdb.close()
  }
})

test('createBackup produces PG18 tar.gz with manifest v2 + db snapshot + vms + config, records ok', async (t) => {
  const { root, svc } = await setupBackupEnv(t)
  seedVm(root)
  initVmDbSync(root, { watch: false })
  await new SettingsRepo(getDb()).setAsync('marker', 'before-backup')

  const rec = await svc.createBackup({ kind: 'manual' })
  assert.equal(rec.status, 'ok')
  assert.equal(rec.kind, 'manual')
  assert.ok(rec.file_path.endsWith('.tar.gz'))
  assert.ok(fs.existsSync(rec.file_path))
  assert.ok(rec.size_bytes > 0)
  assert.match(rec.sha256, /^[0-9a-f]{64}$/)
  assert.equal(rec.includes.engine, 'postgres')
  assert.equal(rec.includes.vms, 2)
  assert.equal(rec.includes.config, 1)

  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-bak-x-'))
  try {
    spawnSync('tar', ['-xzf', rec.file_path, '-C', tmp])
    assert.ok(fs.existsSync(path.join(tmp, 'manifest.json')))
    assert.ok(fs.existsSync(path.join(tmp, 'vms', 'vm-b1.json')))
    assert.ok(fs.existsSync(path.join(tmp, 'config', 'routing.json')))
    const manifest = JSON.parse(fs.readFileSync(path.join(tmp, 'manifest.json'), 'utf8'))
    assert.equal(manifest.version, 2)
    assert.equal(manifest.engine, 'postgres')
    const hasCustomDump = fs.existsSync(path.join(tmp, 'db', 'kin.pgdump'))
    const hasLogicalNdjson = fs.existsSync(path.join(tmp, 'db', 'kin.pg.ndjson.gz'))
    assert.equal(hasCustomDump || hasLogicalNdjson, true)
    if (hasCustomDump) assert.ok(manifest.sha256s['db/kin.pgdump'])
    if (hasLogicalNdjson) assert.ok(manifest.sha256s['db/kin.pg.ndjson.gz'])
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true })
  }
})

test('createBackup does not block the main thread (gateway keeps ticking)', async (t) => {
  const { root, svc } = await setupBackupEnv(t)
  seedVm(root)
  initVmDbSync(root, { watch: false })
  let ticks = 0
  const timer = setInterval(() => {
    ticks += 1
  }, 5)
  try {
    await svc.createBackup({ kind: 'manual' })
  } finally {
    clearInterval(timer)
  }
  assert.ok(ticks > 0, `event loop should tick during backup, got ${ticks}`)
})

test('restoreBackup rolls PG18 data back and creates pre_restore record', async (t) => {
  const { root, dataDir, svc } = await setupBackupEnv(t)
  seedVm(root)
  initVmDbSync(root, { watch: false })
  const keys = new ApiKeyStore({ dataDir, db: getDb(), writeBehindUsage: false })
  const kept = keys.create({ name: 'kept-key' })

  const rec = await svc.createBackup({ kind: 'manual' })

  const lost = keys.create({ name: 'lost-key' })
  await new SettingsRepo(getDb()).setAsync('marker', 'after-backup')
  let reboundDb = null
  svc.onRestored((db) => {
    reboundDb = db
    keys.rebind(db)
  })

  const out = await svc.restoreBackup(rec.id)
  assert.equal(out.ok, true)
  assert.ok(reboundDb, 'rebind callback should fire')

  assert.ok(keys.getById(kept.id), 'pre-backup key survives')
  assert.equal(keys.getById(lost.id), null, 'post-backup key rolled back')
  assert.equal(await new SettingsRepo(getDb()).getAsync('marker'), null)

  const preFiles = fs.readdirSync(path.join(dataDir, 'backups'))
  assert.ok(preFiles.length >= 2, 'manual + pre_restore archives on disk')
  const ledger = await svc.listAsync()
  assert.ok(
    ledger.some((r) => r.id === out.pre_restore && r.kind === 'pre_restore'),
    'pre_restore record re-registered in restored DB',
  )
  assert.ok(
    ledger.some((r) => r.id === rec.id),
    'restored manual record present',
  )
  assert.ok(
    ledger.every((r) => r.file_exists),
    'all ledger rows point at real files',
  )
})

test('restore fails when stores cannot rebind to the reopened database', async (t) => {
  const { root, svc } = await setupBackupEnv(t)
  seedVm(root)
  const rec = await svc.createBackup({ kind: 'manual' })
  svc.onRestored(() => {
    throw new Error('store rebind failed')
  })

  await assert.rejects(svc.restoreBackup(rec.id), /store rebind failed/)
  assert.equal(svc.isRestoring, false)
  assert.doesNotThrow(() => getDb().prepare('SELECT 1').get())
})

test('restore rebuilds vm files from archive and DB mirror', async (t) => {
  const { root, svc } = await setupBackupEnv(t)
  seedVm(root, 'vm-b2')
  initVmDbSync(root, { watch: false })
  const rec = await svc.createBackup({ kind: 'manual' })

  fs.rmSync(path.join(root, 'vms', 'vm-b2.json'))
  const out = await svc.restoreBackup(rec.id)
  assert.equal(out.ok, true)
  const back = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'vm-b2.json'), 'utf8'))
  assert.equal(back.claude.access_token, 'sk-ant-oat01-BAK')
  const row = new VmsRepo(getDb()).get('vm-b2')
  assert.equal(row.access_token, null)
  assert.equal(row.vm.claude.has_access, true)
  assert.equal(row.vm.claude.access_token, undefined)
})

test('sha256 tamper detection blocks restore', async (t) => {
  const { root, svc } = await setupBackupEnv(t)
  seedVm(root)
  const rec = await svc.createBackup({ kind: 'manual' })
  fs.appendFileSync(rec.file_path, 'tamper')
  await assert.rejects(svc.restoreBackup(rec.id), /sha256 mismatch/)
})

test('retention prunes old backups and removeAsync deletes record + file', async (t) => {
  const { root, svc } = await setupBackupEnv(t)
  process.env.KIN_BACKUP_RETENTION = '2'
  seedVm(root)
  const recs = []
  for (let i = 0; i < 4; i++) recs.push(await svc.createBackup({ kind: 'manual' }))
  const remaining = (await svc.listAsync()).filter((r) => r.kind === 'manual')
  assert.equal(remaining.length, 2)
  assert.ok(remaining.some((r) => r.id === recs[3].id))
  assert.ok(remaining.some((r) => r.id === recs[2].id))
  assert.equal(fs.existsSync(recs[0].file_path), false)
  assert.equal(fs.existsSync(recs[1].file_path), false)

  assert.equal(await svc.removeAsync(recs[3].id), true)
  assert.equal(fs.existsSync(recs[3].file_path), false)
  assert.equal(await svc.getAsync(recs[3].id), null)
})

test('schedule config defaults on, env override off, updateScheduleAsync & shouldRunScheduledAsync work', async (t) => {
  const { root, svc } = await setupBackupEnv(t)
  seedVm(root)
  const cfg = await svc.getScheduleAsync()
  assert.equal(cfg.enabled, true)
  assert.equal(cfg.interval_hours, 24)
  assert.equal(cfg.retention, 7)

  await svc.updateScheduleAsync({ interval_hours: 6, retention: 3 })
  assert.equal((await svc.getScheduleAsync()).interval_hours, 6)
  assert.equal((await svc.getScheduleAsync()).retention, 3)
  await assert.rejects(svc.updateScheduleAsync({ interval_hours: 0 }), /interval_hours/)

  assert.equal(await svc.shouldRunScheduledAsync(), true)
  await svc.createBackup({ kind: 'scheduled' })
  assert.equal(await svc.shouldRunScheduledAsync(), false)
  assert.equal(await svc.shouldRunScheduledAsync(Date.now() + 7 * 3600_000), true)

  process.env.KIN_BACKUP_DISABLED = '1'
  assert.equal((await svc.getScheduleAsync()).enabled, false)
  assert.equal(await svc.shouldRunScheduledAsync(Date.now() + 7 * 3600_000), false)
})

test('cleanStaging removes unfinished backup staging dirs and abortRunning stops worker in flight', async (t) => {
  const { dataDir, svc } = await setupBackupEnv(t)
  const tmp = path.join(dataDir, 'tmp')
  fs.mkdirSync(path.join(tmp, 'kin-backup-AbC123', 'db'), { recursive: true })
  fs.writeFileSync(path.join(tmp, 'kin-backup-AbC123', 'db', 'kin.pgdump'), 'snapshot')
  fs.mkdirSync(path.join(tmp, 'kin-restore-XyZ789'), { recursive: true })
  fs.writeFileSync(path.join(tmp, 'kin-backup-notes.txt'), 'keep')
  const removed = await svc.cleanStaging()
  assert.deepEqual(removed, [path.join(tmp, 'kin-backup-AbC123')])
  assert.equal(fs.existsSync(path.join(tmp, 'kin-restore-XyZ789')), true)
  assert.equal(fs.existsSync(path.join(tmp, 'kin-backup-notes.txt')), true)

  if (tarAvailable()) {
    const run = svc.createBackup({ kind: 'manual' })
    while (!svc._worker) await new Promise((resolve) => setImmediate(resolve))
    assert.equal(await svc.abortRunning(), true)
    await assert.rejects(run)
    assert.equal(svc._running, false)
    assert.equal(await svc.abortRunning(), false, 'nothing left to stop')
  }
})

test('killChildArchivers stops a tar this process spawned and leaves other children alone', {
  skip: process.platform !== 'linux',
}, async () => {
  const { killChildArchivers } = await import('../../src/lib/admin/backup-service.mjs')
  const { spawn } = await import('node:child_process')
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-bak-proc-'))
  const bin = path.join(root, 'fakebin')
  fs.mkdirSync(bin, { recursive: true })
  const fake = path.join(bin, 'tar')
  fs.writeFileSync(fake, '#!/bin/sh\nread line\n', { mode: 0o755 })
  const tar = spawn(fake, [], { stdio: ['pipe', 'ignore', 'ignore'] })
  const other = spawn('/bin/sleep', ['30'], { stdio: 'ignore' })
  const errors = []
  for (const child of [tar, other]) child.once('error', (e) => errors.push(e.message))
  const exited = (child) => new Promise((resolve) => child.once('exit', (_code, signal) => resolve(signal)))
  const tarExit = exited(tar)
  const comm = (pid) => {
    try {
      const stat = fs.readFileSync(`/proc/${pid}/stat`, 'utf8')
      return stat.slice(stat.indexOf('(') + 1, stat.lastIndexOf(')'))
    } catch {
      return null
    }
  }
  const deadline = Date.now() + 5000
  while (comm(tar.pid) !== 'tar' && Date.now() < deadline && !errors.length && tar.exitCode == null) {
    await new Promise((resolve) => setTimeout(resolve, 10))
  }
  try {
    assert.deepEqual(errors, [], 'children spawned')
    assert.equal(tar.exitCode, null)
    assert.equal(killChildArchivers(), 1)
    assert.equal(await tarExit, 'SIGTERM')
    assert.equal(other.exitCode, null)
    assert.equal(other.signalCode, null)
  } finally {
    tar.kill('SIGKILL')
    other.kill('SIGKILL')
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('P2-14: PostgreSQL mode preflight rejects SQLite backups, corrupt inner snapshots, and missing pg_restore before pre_restore', async (t) => {
  const { root, dataDir, configDir, registerSyntheticBackup, listRestoreTmpDirs } = await setupBackupEnv(t)

  const sqliteTar = await registerSyntheticBackup({
    id: 'bak_sqlite_tar',
    fileName: 'kin-backup-2026-11-26-sqlite.tar.gz',
    content: buildTarArchive({
      'db/kin.db': Buffer.from('SQLite format 3\0legacy', 'utf8'),
      'manifest.json': JSON.stringify({ version: 1, tool: 'kin-gateway' }),
    }),
    kind: 'manual',
    includes: null,
  })
  const sqliteDeclaredEngineTar = await registerSyntheticBackup({
    id: 'bak_sqlite_manifest_engine',
    fileName: 'kin-backup-2026-11-26-sqlite-manifest.tar.gz',
    content: buildTarArchive({
      'db/kin.pg.ndjson.gz': zlib.gzipSync(Buffer.from('{"type":"meta"}\n', 'utf8')),
      'manifest.json': JSON.stringify({ version: 2, engine: 'sqlite' }),
    }),
    kind: 'manual',
    includes: null,
  })
  const sqliteDbGz = await registerSyntheticBackup({
    id: 'bak_sqlite_dbgz',
    fileName: 'kin-backup-2026-11-26.db.gz',
    content: zlib.gzipSync(Buffer.from('SQLite format 3\0legacy', 'utf8')),
    includes: null,
  })
  const standalonePgDump = await registerSyntheticBackup({
    id: 'bak_pg_standalone',
    fileName: 'kin-backup-2026-11-26-standalone.pgdump',
    content: Buffer.from('PGDMP-standalone', 'utf8'),
    kind: 'manual',
    includes: { db: true, engine: 'postgres', format: 'pg_dump_custom', vms: 0, config: 0 },
  })

  const innerPgDump = Buffer.from('PGDMP-inside-archive', 'utf8')
  const innerPgDumpPath = path.join(root, 'inner.pgdump')
  fs.writeFileSync(innerPgDumpPath, innerPgDump)
  const innerPgDumpSha = sha256File(innerPgDumpPath)
  const validPgTar = await registerSyntheticBackup({
    id: 'bak_pg_tar_valid',
    fileName: 'kin-backup-2026-11-26-valid-pg.tar.gz',
    content: buildTarArchive({
      'db/kin.pgdump': innerPgDump,
      'manifest.json': JSON.stringify({
        version: 2,
        engine: 'postgres',
        format: 'pg_dump_custom',
        sha256s: { 'db/kin.pgdump': innerPgDumpSha },
      }),
    }),
    kind: 'manual',
    includes: { db: true, engine: 'postgres', format: 'pg_dump_custom', vms: 0, config: 0 },
  })
  const corruptInnerPgTar = await registerSyntheticBackup({
    id: 'bak_pg_tar_corrupt_inner',
    fileName: 'kin-backup-2026-11-26-corrupt-pg.tar.gz',
    content: buildTarArchive({
      'db/kin.pgdump': innerPgDump,
      'manifest.json': JSON.stringify({
        version: 2,
        engine: 'postgres',
        format: 'pg_dump_custom',
        sha256s: { 'db/kin.pgdump': '0'.repeat(64) },
      }),
    }),
    kind: 'manual',
    includes: { db: true, engine: 'postgres', format: 'pg_dump_custom', vms: 0, config: 0 },
  })

  let preRestoreCalls = 0
  const pgSvc = new BackupService({
    dataDir,
    projectRoot: root,
    configDir,
    getEngine: () => 'postgres',
    isPgRestoreAvailable: async () => false,
  })
  pgSvc.createBackup = async () => {
    preRestoreCalls += 1
    throw new Error('pre_restore should not have been invoked')
  }

  for (const badId of [sqliteTar.id, sqliteDeclaredEngineTar.id, sqliteDbGz.id]) {
    await assert.rejects(pgSvc.restoreBackup(badId), (err) => {
      assert.equal(err.code, 'backup_incompatible')
      return true
    })
  }
  for (const dumpId of [standalonePgDump.id, validPgTar.id]) {
    await assert.rejects(pgSvc.restoreBackup(dumpId), (err) => {
      assert.equal(err.code, 'pg_restore_missing')
      return true
    })
  }
  await assert.rejects(pgSvc.restoreBackup(corruptInnerPgTar.id), (err) => {
    assert.equal(err.code, 'backup_corrupt')
    return true
  })

  assert.equal(preRestoreCalls, 0, 'none of the failing preflight cases may create a pre_restore backup')
  assert.equal(pgSvc.isRestoring, false)
  assert.deepEqual(listRestoreTmpDirs(), [], 'all preflight staging dirs must be removed')

  const pgSvcAfterPreflightFail = new BackupService({
    dataDir,
    projectRoot: root,
    configDir,
    getEngine: () => 'postgres',
    isPgRestoreAvailable: async () => true,
  })
  pgSvcAfterPreflightFail.createBackup = async () => {
    assert.equal(listRestoreTmpDirs().length, 1, 'preflight extracted archive before pre_restore')
    throw new Error('pre_restore disk full')
  }
  await assert.rejects(pgSvcAfterPreflightFail.restoreBackup(validPgTar.id), /pre_restore disk full/)
  assert.equal(pgSvcAfterPreflightFail.isRestoring, false)
  assert.deepEqual(listRestoreTmpDirs(), [], 'finally must clean up preflight tmp dir on later errors')
})

test('P2-14: restoreBackup awaits async onRestored and resyncs redaction runtime', async (t) => {
  const { root, configDir, svc } = await setupBackupEnv(t)
  seedVm(root)
  fs.writeFileSync(
    path.join(configDir, 'routing.json'),
    JSON.stringify({ sticky: { enabled: true }, redaction: { enabled: false, secrets: true, personal: false } }),
  )
  const rec = await svc.createBackup({ kind: 'manual' })

  const fakeChild = Object.assign(new EventEmitter(), {
    exitCode: null,
    signalCode: null,
    killed: false,
    kill() {
      this.killed = true
      this.signalCode = 'SIGTERM'
      setImmediate(() => this.emit('close', null, 'SIGTERM'))
    },
  })
  publishRedactionForTests({
    enabled: true,
    ready: true,
    policy: { enabled: true, secrets: true, personal: false, words: [], rules: [] },
    client: {},
    child: fakeChild,
    error: null,
  })
  assert.equal(redactionStatus().enabled, true)

  let asyncHookFinished = false
  svc.onRestored(async () => {
    const restoredRouting = JSON.parse(fs.readFileSync(path.join(configDir, 'routing.json'), 'utf8'))
    await ensureRedaction(restoredRouting, { projectRoot: root })
    asyncHookFinished = true
  })

  const out = await svc.restoreBackup(rec.id)
  assert.equal(out.ok, true)
  assert.equal(asyncHookFinished, true, 'restoreBackup must await async onRestored callback')
  assert.equal(fakeChild.killed, true, 'old kin-redact child must be stopped when restored config disables redaction')
  assert.deepEqual(redactionStatus(), { enabled: false, ready: true, error: null })

  svc.onRestored(async () => {
    await Promise.resolve()
    throw new Error('async rebind failed')
  })
  await assert.rejects(svc.restoreBackup(rec.id), /async rebind failed/)
  assert.equal(svc.isRestoring, false)
})

test('dumpPgLogicalNdjsonGz + restorePgSnapshotJob round-trip JSONB arrays/scalars, BYTEA buffers, self-FKs, and evolved tables', async (t) => {
  const { root, testDb } = await setupBackupEnv(t)
  const pool = testDb.pgPool

  await pool.query(`
    CREATE TABLE custom_json_bytea_test (
      id BIGSERIAL PRIMARY KEY,
      doc JSONB NOT NULL,
      raw_bytes BYTEA NOT NULL
    )
  `)
  const binarySample = Buffer.from([0x00, 0xff, 0x10, 0x41, 0x7f, 0x80])
  await pool.query(
    `INSERT INTO custom_json_bytea_test (doc, raw_bytes) VALUES ($1::jsonb, $2), ($3::jsonb, $4), ($5::jsonb, $6)`,
    [
      JSON.stringify(['alpha', { nested: [1, 2, 3] }]),
      binarySample,
      JSON.stringify('plain-json-string'),
      Buffer.from('hello-bytea', 'utf8'),
      JSON.stringify({ ok: true, count: 7 }),
      Buffer.alloc(0),
    ],
  )
  await pool.query(
    `INSERT INTO cluster_nodes (
       id, label, host, port, username, auth_type, password, host_key_alg, host_key_sha256, created_at, updated_at
     ) VALUES
       ('node-jump', 'Jump', '10.0.0.1', 22, 'root', 'password', 'pw1', 'ssh-ed25519', 'sha1', '2026-12-07T00:00:00Z', '2026-12-07T00:00:00Z'),
       ('node-leaf', 'Leaf', '10.0.0.2', 22, 'root', 'password', 'pw2', 'ssh-ed25519', 'sha2', '2026-12-07T00:00:00Z', '2026-12-07T00:00:00Z')`,
  )
  await pool.query(`UPDATE cluster_nodes SET jump_node_id = 'node-jump' WHERE id = 'node-leaf'`)

  const snapPath = path.join(root, 'logical-test.pg.ndjson.gz')
  await dumpPgLogicalNdjsonGz(pool, snapPath)

  // Mutate after snapshot + create a brand-new post-backup table with rows + inject a dropped table/column line.
  await pool.query(`INSERT INTO custom_json_bytea_test (doc, raw_bytes) VALUES ($1::jsonb, $2)`, [
    JSON.stringify(['post-backup']),
    Buffer.from([0xde, 0xad]),
  ])
  await pool.query(`CREATE TABLE post_backup_extra (id SERIAL PRIMARY KEY, label TEXT NOT NULL)`)
  await pool.query(`INSERT INTO post_backup_extra (label) VALUES ('must-be-truncated')`)

  const rawLines = zlib.gunzipSync(fs.readFileSync(snapPath)).toString('utf8').trim().split('\n')
  rawLines.push(JSON.stringify({ type: 'table', name: 'dropped_legacy_table', columns: ['id'] }))
  rawLines.push(JSON.stringify({ type: 'rows', table: 'dropped_legacy_table', rows: [{ id: 1 }] }))
  const augmentedSnapPath = path.join(root, 'logical-augmented.pg.ndjson.gz')
  fs.writeFileSync(augmentedSnapPath, zlib.gzipSync(Buffer.from(rawLines.join('\n') + '\n', 'utf8')))

  await restorePgSnapshotJob({
    pool,
    connectionString: testDb.schemaUrl,
    dbFile: augmentedSnapPath,
  })

  const restored = await pool.query(`SELECT id, doc, raw_bytes FROM custom_json_bytea_test ORDER BY id`)
  assert.equal(restored.rows.length, 3)
  assert.deepEqual(restored.rows[0].doc, ['alpha', { nested: [1, 2, 3] }])
  assert.deepEqual(restored.rows[0].raw_bytes, binarySample)
  assert.equal(restored.rows[1].doc, 'plain-json-string')
  assert.deepEqual(restored.rows[1].raw_bytes, Buffer.from('hello-bytea', 'utf8'))
  assert.deepEqual(restored.rows[2].doc, { ok: true, count: 7 })
  assert.deepEqual(restored.rows[2].raw_bytes, Buffer.alloc(0))

  const extraAfter = await pool.query(`SELECT COUNT(*)::int AS cnt FROM post_backup_extra`)
  assert.equal(extraAfter.rows[0].cnt, 0, 'post-backup tables must also be truncated on restore')

  const jumpAfter = await pool.query(`SELECT jump_node_id FROM cluster_nodes WHERE id = 'node-leaf'`)
  assert.equal(jumpAfter.rows[0].jump_node_id, 'node-jump')

  // Verify BIGSERIAL sequence was resynced past max(id)=3 so next insert gets id=4 without PK collision.
  const nextInsert = await pool.query(
    `INSERT INTO custom_json_bytea_test (doc, raw_bytes) VALUES ('{}'::jsonb, $1) RETURNING id`,
    [Buffer.from([1])],
  )
  assert.equal(Number(nextInsert.rows[0].id), 4)
})

test('resolvePgTool & restorePgSnapshotJob pass --schema=public and --single-transaction without leaking credentials', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-bak-tool-'))
  try {
    assert.equal(parsePgMajorVersion('pg_dump (PostgreSQL) 14.24 (Ubuntu 14.24-0ubuntu0.22.04.1)'), 14)
    assert.equal(parsePgMajorVersion('pg_dump (PostgreSQL) 18.6'), 18)
    assert.equal(parsePgMajorVersion('unknown'), null)
    assert.equal(isPgVersionMismatchStderr('pg_dump: error: aborting because of server version mismatch'), true)
    assert.equal(isPgVersionMismatchStderr('connection refused'), false)

    const serverMajor = await queryPgServerMajorVersion({
      query: async () => ({ rows: [{ server_version_num: '180006' }] }),
    })
    assert.equal(serverMajor, 18)

    const dockerUri = buildDockerPgUri('postgresql://vm2api:s3cr%40t@127.0.0.1:5433/vm2api')
    assert.equal(dockerUri.uri, 'postgresql://vm2api@127.0.0.1:5432/vm2api')
    assert.equal(dockerUri.env.PGPASSWORD, 's3cr@t')

    const pgdgPicked = resolvePgTool('pg_dump', {
      serverMajor: 18,
      connectionString: 'postgresql://vm2api:pw@127.0.0.1:5432/vm2api',
      env: {},
      readdirImpl: () => ['14', '18'],
      spawnImpl: (cmd) => {
        if (cmd === 'pg_dump') return { status: 0, stdout: 'pg_dump (PostgreSQL) 14.24\n' }
        if (cmd === '/usr/lib/postgresql/18/bin/pg_dump') return { status: 0, stdout: 'pg_dump (PostgreSQL) 18.6\n' }
        return { status: 1, stdout: '' }
      },
    })
    assert.deepEqual(pgdgPicked, { mode: 'binary', bin: '/usr/lib/postgresql/18/bin/pg_dump', major: 18 })

    const dockerPicked = resolvePgTool('pg_dump', {
      serverMajor: 18,
      connectionString: 'postgresql://vm2api:pw@127.0.0.1:5432/vm2api',
      env: {},
      readdirImpl: () => ['14'],
      spawnImpl: (cmd, args) => {
        if (cmd === 'pg_dump') return { status: 0, stdout: 'pg_dump (PostgreSQL) 14.24\n' }
        if (cmd === 'docker' && args[0] === 'exec' && args[1] === 'vm2api-postgres' && args[2] === 'pg_dump') {
          return { status: 0, stdout: 'pg_dump (PostgreSQL) 18.6\n' }
        }
        return { status: 1, stdout: '' }
      },
    })
    assert.deepEqual(dockerPicked, { mode: 'docker', container: 'vm2api-postgres', tool: 'pg_dump', major: 18 })

    const disabledDocker = resolvePgTool('pg_dump', {
      serverMajor: 18,
      connectionString: 'postgresql://vm2api:pw@127.0.0.1:5432/vm2api',
      env: { VM2API_PG_CONTAINER: '' },
      readdirImpl: () => ['14'],
      spawnImpl: (cmd) => {
        if (cmd === 'pg_dump') return { status: 0, stdout: 'pg_dump (PostgreSQL) 14.24\n' }
        return { status: 0, stdout: 'pg_dump (PostgreSQL) 18.6\n' }
      },
    })
    assert.equal(disabledDocker, null)

    let dockerProbedForRemote = false
    const remoteMissed = resolvePgTool('pg_dump', {
      serverMajor: 18,
      connectionString: 'postgresql://vm2api:pw@pg.internal.example:5432/vm2api',
      env: {},
      readdirImpl: () => ['14'],
      spawnImpl: (cmd) => {
        if (cmd === 'docker') dockerProbedForRemote = true
        if (cmd === 'pg_dump') return { status: 0, stdout: 'pg_dump (PostgreSQL) 14.24\n' }
        return { status: 1, stdout: '' }
      },
    })
    assert.equal(remoteMissed, null)
    assert.equal(dockerProbedForRemote, false)

    const dumpFile = path.join(root, 'sample.pgdump')
    fs.writeFileSync(dumpFile, Buffer.from('PGDMP-test', 'utf8'))
    const calls = []
    await restorePgSnapshotJob({
      pool: {
        query: async (sql) =>
          sql.includes('server_version_num')
            ? { rows: [{ server_version_num: '180006' }] }
            : { rows: [{ s: 'public' }] },
      },
      connectionString: 'postgresql://vm2api:topsecret@127.0.0.1:5432/vm2api',
      dbFile: dumpFile,
      resolveToolImpl: () => ({ mode: 'docker', container: 'vm2api-postgres', tool: 'pg_restore', major: 18 }),
      spawnImpl: (cmd, args, opts) => {
        calls.push({ cmd, args, env: opts.env, stdinType: typeof opts.stdio[0] })
        return { status: 0, stderr: '' }
      },
    })
    assert.equal(calls.length, 1)
    assert.equal(calls[0].cmd, 'docker')
    assert.equal(calls[0].args.includes('topsecret'), false, 'password must never appear in docker argv')
    assert.equal(calls[0].args.includes('-e'), true)
    assert.equal(calls[0].args.includes('PGPASSWORD'), true)
    assert.equal(calls[0].args.includes('--single-transaction'), true)
    assert.equal(calls[0].args.includes('--schema=public'), true)
    assert.equal(calls[0].env.PGPASSWORD, 'topsecret')
    assert.equal(calls[0].stdinType, 'number', 'dbFile must be streamed via file descriptor')

    await assert.rejects(
      restorePgSnapshotJob({
        pool: { query: async () => ({ rows: [{ server_version_num: '180006' }] }) },
        connectionString: 'postgresql://vm2api:topsecret@remote.example:5432/vm2api',
        dbFile: dumpFile,
        resolveToolImpl: () => null,
      }),
      (err) => {
        assert.equal(err.code, 'pg_restore_missing')
        assert.match(err.message, />= 18/)
        return true
      },
    )
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('VmsRepo._decode preserves owner_user_id and origin across sync and async PG18 reads', async () => {
  const tdb = await openTestDatabase({ prefix: 'vm2api_vms_decode' })
  try {
    const repo = new VmsRepo(tdb.db, { pgPool: tdb.pgPool })
    const created = await repo.upsertFromVmJsonAsync({
      id: 'vm-tenant-owned',
      name: 'Tenant Slot',
      status: 'running',
      owner_user_id: 'tenant-u1',
      origin: 'user_created',
      claude: { email: 't1@example.com' },
    })
    assert.equal(created.owner_user_id, 'tenant-u1')
    assert.equal(created.origin, 'user_created')

    const fetchedAsync = await repo.getAsync('vm-tenant-owned')
    assert.equal(fetchedAsync.owner_user_id, 'tenant-u1')
    assert.equal(fetchedAsync.origin, 'user_created')

    const fetchedSync = repo.get('vm-tenant-owned')
    assert.equal(fetchedSync.owner_user_id, 'tenant-u1')
    assert.equal(fetchedSync.origin, 'user_created')

    repo.upsertFromVmJson({
      id: 'vm-platform',
      name: 'Platform Slot',
      status: 'stopped',
      claude: { email: 'plat@example.com' },
    })
    const byId = Object.fromEntries((await repo.listAsync()).map((r) => [r.id, r]))
    assert.equal(byId['vm-tenant-owned'].owner_user_id, 'tenant-u1')
    assert.equal(byId['vm-tenant-owned'].origin, 'user_created')
    assert.equal(byId['vm-platform'].owner_user_id, null)
    assert.equal(byId['vm-platform'].origin, 'platform')
  } finally {
    await tdb.close()
  }
})

test('VmsRepo strips nested Codex secrets, keeps has_access/has_refresh flags, and tolerates prototype keys and cycles in the vms.vm_json mirror', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-vms-repo-pg18-'))
  const tdb = await openTestDatabase({ dataDir: dir, prefix: 'vms_repo_pg18' })
  try {
    const repo = new VmsRepo(tdb.db, { pgPool: tdb.pgPool })
    const sharedMeta = { tier: 'pro' }
    const upserted = await repo.upsertFromVmJsonAsync(
      {
        id: 'vm-codex-nested',
        name: 'Codex Slot',
        provider: 'openai',
        status: 'running',
        schedulable: false,
        OPENAI_API_KEY: 'sk-proj-top-secret',
        session_key: 'sess-top-secret',
        codex: {
          email: 'codex@example.com',
          chatgpt_account_id: 'org_codex_1',
          tokens: {
            access_token: 'eyJ.nested.access',
            refresh_token: 'rt_nested_refresh',
            id_token: 'eyJ.nested.id',
          },
          accounts: [
            {
              label: 'primary',
              accessToken: 'eyJ.camel.access',
              api_key: 'sk-nested-key',
              meta: sharedMeta,
            },
          ],
          extra_meta: sharedMeta,
        },
      },
      { mtimeMs: 1_796_756_951_123.8 },
    )

    assert.strictEqual(upserted.file_mtime_ms, 1_796_756_951_123)
    assert.strictEqual(upserted.vm.codex.has_access, true)
    assert.strictEqual(upserted.vm.codex.has_refresh, true)
    assert.deepEqual(upserted.vm.codex.extra_meta, { tier: 'pro' })
    assert.deepEqual(upserted.vm.codex.accounts[0].meta, { tier: 'pro' })

    const rawJson = JSON.stringify(upserted.vm)
    for (const leaked of [
      'sk-proj-top-secret',
      'sess-top-secret',
      'eyJ.nested.access',
      'rt_nested_refresh',
      'eyJ.nested.id',
      'eyJ.camel.access',
      'sk-nested-key',
    ]) {
      assert.equal(rawJson.includes(leaked), false, `vms.vm_json must not leak ${leaked}`)
    }

    const gotAsync = await repo.getAsync('vm-codex-nested')
    assert.strictEqual(gotAsync.file_mtime_ms, 1_796_756_951_123)
    assert.strictEqual(gotAsync.schedulable, false)

    // A refresh token that only exists nested must still set has_refresh (and must not be stored).
    const nestedOnly = await repo.upsertFromVmJsonAsync({
      id: 'vm-codex-nested-refresh',
      name: 'Nested Refresh',
      status: 'running',
      codex: { has_refresh: false, tokens: { refresh_token: 'rt_only_nested' } },
    })
    assert.strictEqual(nestedOnly.vm.codex.has_refresh, true)
    assert.strictEqual(JSON.stringify(nestedOnly.vm).includes('rt_only_nested'), false)

    // Prototype-pollution keys are dropped and a self-referencing node does not throw or loop.
    const cyclic = { label: 'loop' }
    cyclic.self = cyclic
    const hostile = await repo.upsertFromVmJsonAsync({
      id: 'vm-codex-hostile',
      name: 'Hostile Shape',
      status: 'running',
      codex: JSON.parse('{"email":"h@example.com","__proto__":{"polluted":true},"constructor":{"x":1}}'),
    })
    assert.equal(Object.hasOwn(hostile.vm.codex, '__proto__'), false)
    assert.equal(Object.hasOwn(hostile.vm.codex, 'constructor'), false)
    assert.equal({}.polluted, undefined)
    const looped = await repo.upsertFromVmJsonAsync({
      id: 'vm-codex-cyclic',
      name: 'Cyclic Shape',
      status: 'running',
      codex: { email: 'c@example.com', node: cyclic },
    })
    assert.equal(looped.vm.codex.email, 'c@example.com')

    // An empty-string token is not a token: it must not turn the has_* flags on.
    const emptyToken = await repo.upsertFromVmJsonAsync({
      id: 'vm-codex-empty-token',
      name: 'Empty Token',
      status: 'running',
      codex: { tokens: { access_token: '', refresh_token: '   ' } },
    })
    assert.strictEqual(emptyToken.vm.codex.has_access, false)
    assert.strictEqual(emptyToken.vm.codex.has_refresh, false)

    // Nesting beyond the depth cap is truncated instead of being copied without bound.
    let deep = { marker: 'deep-leaf-marker' }
    for (let i = 0; i < 24; i += 1) deep = { child: deep }
    const deepRow = await repo.upsertFromVmJsonAsync({
      id: 'vm-codex-deep',
      name: 'Deep Shape',
      status: 'running',
      codex: { email: 'd@example.com', node: deep },
    })
    assert.equal(JSON.stringify(deepRow.vm).includes('deep-leaf-marker'), false)
  } finally {
    await tdb.close()
    fs.rmSync(dir, { recursive: true, force: true })
  }
})
