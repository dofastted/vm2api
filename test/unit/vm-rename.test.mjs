import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { closeDatabase, getDb, openDatabase } from '../../src/lib/db/database.mjs'
import { AccountRuntimeRepo } from '../../src/lib/db/repos/account-runtime-repo.mjs'
import { AccountsRepo } from '../../src/lib/db/repos/accounts-repo.mjs'
import { ApiKeysRepo } from '../../src/lib/db/repos/api-keys-repo.mjs'
import { CodexRuntimeRepo } from '../../src/lib/db/repos/codex-runtime-repo.mjs'
import { ProxiesRepo } from '../../src/lib/db/repos/proxies-repo.mjs'
import { StickyRepo } from '../../src/lib/db/repos/sticky-repo.mjs'
import { VmPoolsRepo } from '../../src/lib/db/repos/vm-pools-repo.mjs'
import { VmsRepo } from '../../src/lib/db/repos/vms-repo.mjs'
import { renameVmId, retargetVmId } from '../../src/lib/vm/vm-rename.mjs'
import { discardSlotContainer } from '../../src/lib/vm/vm-runtime.mjs'

function seed(root, id, extra = {}) {
  const dir = path.join(root, 'vms', id)
  fs.mkdirSync(dir, { recursive: true })
  fs.writeFileSync(path.join(dir, 'marker.txt'), id)
  const vm = { id, name: '槽', status: 'stopped', ...extra }
  fs.writeFileSync(path.join(root, 'vms', `${id}.json`), JSON.stringify(vm))
  return vm
}

test('renameVmId moves the record and slot directory', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-rename-'))
  try {
    seed(root, 'slot-a')
    fs.writeFileSync(path.join(root, 'vms', 'active.json'), JSON.stringify({ active_vm: 'slot-a' }))
    const renamed = renameVmId(root, 'slot-a', 'slot-b')
    assert.equal(renamed.ok, true)
    assert.equal(renamed.id, 'slot-b')
    assert.equal(fs.existsSync(path.join(root, 'vms', 'slot-a.json')), false)
    assert.equal(fs.readFileSync(path.join(root, 'vms', 'slot-b', 'marker.txt'), 'utf8'), 'slot-a')
    const saved = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'slot-b.json'), 'utf8'))
    assert.equal(saved.id, 'slot-b')
    assert.equal(saved.name, '槽')
    const active = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'active.json'), 'utf8'))
    assert.equal(active.active_vm, 'slot-b')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('renameVmId refuses a running, remote, or taken slot', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-rename-'))
  try {
    seed(root, 'slot-a', { status: 'running' })
    assert.equal(renameVmId(root, 'slot-a', 'slot-c').code, 'vm_running')
    assert.equal(fs.existsSync(path.join(root, 'vms', 'slot-a.json')), true)

    const stopped = {
      ...JSON.parse(fs.readFileSync(path.join(root, 'vms', 'slot-a.json'), 'utf8')),
      status: 'stopped',
    }
    fs.writeFileSync(path.join(root, 'vms', 'slot-a.json'), JSON.stringify(stopped))
    seed(root, 'slot-b')
    assert.equal(renameVmId(root, 'slot-a', 'slot-b').code, 'vm_id_taken')

    fs.writeFileSync(path.join(root, 'vms', 'slot-a.json'), JSON.stringify({ ...stopped, node_id: 'node-1' }))
    assert.equal(renameVmId(root, 'slot-a', 'slot-d').code, 'remote_vm')
    assert.equal(fs.existsSync(path.join(root, 'vms', 'slot-a.json')), true)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('renameVmId refuses an invalid id without writing', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-rename-'))
  try {
    seed(root, 'slot-a')
    assert.equal(renameVmId(root, 'slot-a', '../slot').code, 'invalid_id')
    assert.equal(fs.existsSync(path.join(root, 'vms', 'slot-a.json')), true)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('renameVmId and retargetVmId update all SQLite tables atomically when DB is open', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-rename-db-'))
  const dataDir = path.join(root, 'data')
  fs.mkdirSync(dataDir, { recursive: true })
  const now = new Date().toISOString()
  try {
    openDatabase({ dataDir })
    const db = getDb()
    new VmsRepo(db).upsertFromVmJson({ id: 'slot-a', name: 'Slot A', status: 'stopped', created_at: now })
    new AccountsRepo(db).insert({ account_id: 'acc-1', vm_id: 'slot-a', created_at: now, updated_at: now })
    new AccountRuntimeRepo(db).upsert({ account_id: 'acc-1', vm_id: 'slot-a', status: 'ready', updated_at: now })
    new CodexRuntimeRepo(db).upsert({ vm_id: 'slot-a', plan_type: 'pro', updated_at: now })
    new StickyRepo(db).upsert('sess:rename', { account_id: 'acc-1', vm_id: 'slot-a', bound_at: 1750000000000 })
    new ProxiesRepo(db).replaceAll([
      {
        id: 'px-1',
        scheme: 'socks5',
        host: '198.51.100.20',
        port: 1080,
        bound_vm_id: 'slot-a',
        created_at: now,
        updated_at: now,
      },
    ])
    const vmPools = new VmPoolsRepo(db)
    const pool = vmPools.insert({ name: 'Rename Pool' })
    vmPools.setMembers(pool.id, ['slot-a'])
    new ApiKeysRepo(db).insert({
      id: 'k-1',
      name: 'Key 1',
      key: 'sk-rename-1',
      key_hash: 'hash-rename-1',
      key_prefix: 'sk-rename',
      status: 'active',
      allowed_vms: JSON.stringify(['slot-a', 'slot-keep']),
      created_at: now,
      updated_at: now,
    })

    seed(root, 'slot-a')
    const renamed = renameVmId(root, 'slot-a', 'slot-b')
    assert.equal(renamed.ok, true, `renameVmId failed: ${JSON.stringify(renamed)}`)
    assert.equal(renamed.id, 'slot-b')

    assert.equal(new AccountsRepo(db).get('acc-1').vm_id, 'slot-b')
    assert.equal(new AccountRuntimeRepo(db).get('acc-1').vm_id, 'slot-b')
    assert.equal(new CodexRuntimeRepo(db).get('slot-a'), null)
    assert.equal(new CodexRuntimeRepo(db).get('slot-b')?.plan_type, 'pro')
    assert.equal(new StickyRepo(db).get('sess:rename').vm_id, 'slot-b')
    assert.equal(new ProxiesRepo(db).loadAll()[0].bound_vm_id, 'slot-b')
    assert.deepEqual(vmPools.get(pool.id).vm_ids, ['slot-b'])
    assert.deepEqual(JSON.parse(new ApiKeysRepo(db).getById('k-1').allowed_vms), ['slot-b', 'slot-keep'])

    // Direct retargetVmId call must also succeed on SQLite (no db.transaction TypeError)
    retargetVmId('slot-b', 'slot-c')
    assert.equal(new AccountsRepo(db).get('acc-1').vm_id, 'slot-c')
  } finally {
    closeDatabase()
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('renameVmId handles legacy stopped slots with stale runtime.stopped=false safely via live container check', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-rename-stale-'))
  try {
    seed(root, 'slot-stale', {
      status: 'stopped',
      runtime: { type: 'docker', container: 'kin-slot-stale', stopped: false, pid: 1234, ip: '10.0.0.5' },
    })

    // Without live container confirmation, fail closed on stale runtime.stopped=false
    assert.equal(renameVmId(root, 'slot-stale', 'slot-next').code, 'vm_running')
    assert.equal(fs.existsSync(path.join(root, 'vms', 'slot-stale.json')), true)

    // With live container check reporting still running, still refuse without modifying files
    const liveRunning = renameVmId(root, 'slot-stale', 'slot-next', {
      discardContainer: () => ({ ok: false, code: 'vm_running', error: '容器仍在运行，不能改编号' }),
    })
    assert.equal(liveRunning.ok, false)
    assert.equal(liveRunning.code, 'vm_running')
    assert.equal(fs.existsSync(path.join(root, 'vms', 'slot-stale.json')), true)

    // With live container check confirming container is stopped/removed, rename succeeds and heals runtime
    let discardCalledWith = null
    const healed = renameVmId(root, 'slot-stale', 'slot-next', {
      discardContainer: (id) => {
        discardCalledWith = id
        return { ok: true, removed: true }
      },
    })
    assert.equal(healed.ok, true, `expected stale stopped slot to rename, got: ${JSON.stringify(healed)}`)
    assert.equal(discardCalledWith, 'slot-stale')
    const saved = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'slot-next.json'), 'utf8'))
    assert.equal(saved.id, 'slot-next')
    assert.equal(saved.runtime?.stopped, true)
    assert.equal(saved.runtime?.pid, null)
    assert.equal(saved.runtime?.ip, null)

    // Non-stopped status (e.g. error) with runtime.stopped=false must still be refused before touching container
    seed(root, 'slot-err', {
      status: 'error',
      runtime: { type: 'docker', stopped: false, pid: 5555 },
    })
    let errDiscardCalled = false
    const errRes = renameVmId(root, 'slot-err', 'slot-err-2', {
      discardContainer: () => {
        errDiscardCalled = true
        return { ok: true, removed: true }
      },
    })
    assert.equal(errRes.ok, false)
    assert.equal(errRes.code, 'vm_running')
    assert.equal(errDiscardCalled, false)

    // Running status with runtime.stopped=true must still be refused before touching container
    seed(root, 'slot-run', {
      status: 'running',
      runtime: { type: 'docker', stopped: true },
    })
    let runDiscardCalled = false
    const runRes = renameVmId(root, 'slot-run', 'slot-run-2', {
      discardContainer: () => {
        runDiscardCalled = true
        return { ok: true, removed: true }
      },
    })
    assert.equal(runRes.ok, false)
    assert.equal(runRes.code, 'vm_running')
    assert.equal(runDiscardCalled, false)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('discardSlotContainer and renameVmId fail closed when docker inspect errors on legacy stale records', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-vm-rename-inspect-err-'))
  try {
    seed(root, 'slot-stale', {
      status: 'stopped',
      runtime: { type: 'docker', container: 'kin-slot-stale', stopped: false, pid: 1234, ip: '10.0.0.5' },
    })

    // Docker daemon unreachable -> fail closed, do not rename
    const daemonDownRun = () => ({
      ok: false,
      stdout: '',
      stderr: 'Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?',
      code: 1,
    })
    const downDiscard = discardSlotContainer('slot-stale', { run: daemonDownRun })
    assert.equal(downDiscard.ok, false)
    assert.equal(downDiscard.code, 'container_inspect_failed')

    const downRename = renameVmId(root, 'slot-stale', 'slot-next', {
      discardContainer: (id) => discardSlotContainer(id, { run: daemonDownRun }),
    })
    assert.equal(downRename.ok, false)
    assert.equal(downRename.code, 'container_inspect_failed')
    assert.equal(fs.existsSync(path.join(root, 'vms', 'slot-stale.json')), true)
    assert.equal(fs.existsSync(path.join(root, 'vms', 'slot-next.json')), false)

    // Docker socket permission denied -> fail closed, do not rename
    const permDeniedRun = () => ({
      ok: false,
      stdout: '',
      stderr: 'permission denied while trying to connect to the Docker daemon socket',
      code: 1,
    })
    const permRename = renameVmId(root, 'slot-stale', 'slot-next', {
      discardContainer: (id) => discardSlotContainer(id, { run: permDeniedRun }),
    })
    assert.equal(permRename.ok, false)
    assert.equal(permRename.code, 'container_inspect_failed')
    assert.equal(fs.existsSync(path.join(root, 'vms', 'slot-stale.json')), true)

    // Docker explicitly reports container missing -> safe to rename and heal runtime
    const missingRun = () => ({
      ok: false,
      stdout: '',
      stderr: 'Error: No such object: kin-slot-stale',
      code: 1,
    })
    const okRename = renameVmId(root, 'slot-stale', 'slot-next', {
      discardContainer: (id) => discardSlotContainer(id, { run: missingRun }),
    })
    assert.equal(okRename.ok, true, `expected missing container to allow rename, got: ${JSON.stringify(okRename)}`)
    const saved = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'slot-next.json'), 'utf8'))
    assert.equal(saved.runtime?.stopped, true)
    assert.equal(saved.runtime?.pid, null)
    assert.equal(saved.runtime?.ip, null)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})
