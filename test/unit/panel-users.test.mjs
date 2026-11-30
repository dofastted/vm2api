import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createDatabase } from '../../src/lib/db/database.mjs'
import { SettingsRepo } from '../../src/lib/db/repos/settings-repo.mjs'
import { twoFactorKey } from '../../src/lib/core/panel-2fa.mjs'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { PanelUserStore, hashPassword, verifyPassword, publicUserView } from '../../src/lib/admin/panel-users.mjs'

function tmpStore() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-users-'))
  const db = createDatabase({ dataDir: dir })
  return { dir, db, store: new PanelUserStore({ db, projectRoot: dir }) }
}

test('scrypt hash verifies and is not reversible', () => {
  const hashed = hashPassword('correct-horse')
  assert.match(hashed, /^scrypt\$/)
  assert.equal(verifyPassword('correct-horse', hashed), true)
  assert.equal(verifyPassword('wrong-pass', hashed), false)
  assert.doesNotMatch(hashed, /correct-horse/)
})

test('bootstrap seeds env admin once', () => {
  const { store } = tmpStore()
  const first = store.bootstrapFromEnv({ username: 'admin', password: 'testpass1' })
  const second = store.bootstrapFromEnv({ username: 'admin', password: 'otherpass' })
  assert.equal(first.username, 'admin')
  assert.equal(first.role, 'admin')
  assert.equal(second.id, first.id)
  assert.ok(store.authenticate('admin', 'testpass1'))
  assert.equal(store.authenticate('admin', 'otherpass'), null)
})

test('bootstrap imports legacy env passwords without relaxing user password validation', () => {
  const { store } = tmpStore()
  for (const [username, password] of [
    ['admin', '123456'],
    ['legacy', 'short'],
  ]) {
    const admin = store.bootstrapFromEnv({ username, password })
    assert.equal(admin.role, 'admin')
    assert.equal(admin.enabled, true)
    assert.equal(admin.password_hash, undefined)
    assert.ok(store.list().some((user) => user.id === admin.id))
    assert.ok(store.authenticate(username, password))
    assert.notEqual(store.getById(admin.id).password_hash, password)
    assert.throws(() => store.update(admin.id, { password: 'short' }), /密码至少 8 位/)

    store.update(admin.id, { password: 'changed-admin-pass' })
    const again = store.bootstrapFromEnv({ username, password })
    assert.equal(again.id, admin.id)
    assert.equal(store.authenticate(username, password), null)
    assert.ok(store.authenticate(username, 'changed-admin-pass'))
  }
  assert.throws(() => store.create({ username: 'reader', password: '123456' }), /密码至少 8 位/)
})

test('bootstrap preserves disabled admins and validates usernames', () => {
  const { store } = tmpStore()
  store.create({ username: 'owner', password: 'owner-pass', role: 'admin' })
  const admin = store.create({ username: 'admin', password: 'admin-pass', role: 'admin', enabled: false })
  const imported = store.bootstrapFromEnv({ username: 'admin', password: '123456' })
  assert.equal(imported.id, admin.id)
  assert.equal(imported.enabled, false)
  assert.equal(store.authenticate('admin', '123456'), null)
  assert.equal(store.bootstrapFromEnv({ username: 'empty', password: '' }), null)
  assert.throws(() => store.bootstrapFromEnv({ username: '1bad', password: '123456' }), /用户名/)
})

test('create / authenticate / change password / roles', () => {
  const { store } = tmpStore()
  store.bootstrapFromEnv({ username: 'admin', password: 'adminpass' })
  const viewer = store.create({ username: 'reader', password: 'reader-pass', role: 'user' })
  const superu = store.create({ username: 'ops', password: 'super-pass', role: 'super' })
  assert.equal(viewer.role, 'user')
  assert.equal(superu.role, 'super')
  assert.equal(store.authenticate('reader', 'reader-pass').role, 'user')
  assert.equal(store.authenticate('ops', 'wrong-pass'), null)

  const updated = store.update(viewer.id, { password: 'reader-next' })
  assert.equal(store.authenticate('reader', 'reader-pass'), null)
  assert.ok(store.authenticate('reader', 'reader-next'))
  assert.equal(publicUserView(updated).password_hash, undefined)
})

test('cannot remove or demote the last admin', () => {
  const { store } = tmpStore()
  const admin = store.create({ username: 'admin', password: 'adminpass', role: 'admin' })
  assert.throws(() => store.update(admin.id, { role: 'user' }), /最后一个管理员/)
  assert.throws(() => store.update(admin.id, { enabled: false }), /最后一个管理员/)
  assert.throws(() => store.remove(admin.id), /最后一个管理员/)
})

test('rejects bad username / short password / unknown role', () => {
  const { store } = tmpStore()
  assert.throws(() => store.create({ username: '1bad', password: 'longenough', role: 'user' }), /用户名/)
  assert.throws(() => store.create({ username: 'okuser', password: 'short', role: 'user' }), /密码/)
  assert.throws(() => store.create({ username: 'okuser', password: 'longenough', role: 'root' }), /角色/)
})

function ownedStore(t) {
  const fixture = tmpStore()
  t.after(() => {
    fixture.db.close()
    fs.rmSync(fixture.dir, { recursive: true, force: true })
  })
  return fixture
}

test('user concurrency defaults to 5, is visible, and can be changed', (t) => {
  const { store } = ownedStore(t)
  const plain = store.create({ username: 'tenant', password: 'tenant-pass' })
  const heavy = store.create({ username: 'heavy', password: 'heavy-pass', concurrency: 12 })
  assert.equal(publicUserView(plain).concurrency, 5)
  assert.equal(publicUserView(heavy).concurrency, 12)
  const listed = Object.fromEntries(store.list().map((u) => [u.username, u.concurrency]))
  assert.deepEqual(listed, { tenant: 5, heavy: 12 })

  assert.equal(store.update(plain.id, { concurrency: 1000 }).concurrency, 1000)
  assert.equal(store.update(plain.id, { concurrency: 1 }).concurrency, 1)
  // Patches without the field and logins keep the stored value.
  store.update(plain.id, { vm_create_quota: 2, role: 'super', concurrency: null })
  assert.ok(store.authenticate('tenant', 'tenant-pass'))
  assert.equal(store.getById(plain.id).concurrency, 1)
})

test('user concurrency rejects non-integers and values outside 0–1000', (t) => {
  const { store } = ownedStore(t)
  const user = store.create({ username: 'tenant', password: 'tenant-pass', concurrency: 7 })
  for (const bad of [-1, 1001, 2.5, '8', 'abc', true, Number.NaN, Number.POSITIVE_INFINITY]) {
    assert.throws(() => store.update(user.id, { concurrency: bad }), { code: 'invalid_concurrency' }, String(bad))
    assert.throws(
      () => store.create({ username: 'other', password: 'other-pass', concurrency: bad }),
      { code: 'invalid_concurrency' },
      String(bad),
    )
  }
  assert.equal(store.getById(user.id).concurrency, 7)
  assert.equal(store.getByUsername('other'), null)
})

test('a changed user concurrency applies to the next key request', (t) => {
  const { db, store } = ownedStore(t)
  const keys = new ApiKeyStore({ db })
  const user = store.create({ username: 'tenant', password: 'tenant-pass' })
  const key = keys.create({ name: 'k', max_concurrency: 0, user_id: user.id })
  assert.equal(keys.acquire(key).ok, true)
  assert.equal(keys.canAccept(key).ok, true)

  store.update(user.id, { concurrency: 1 })
  const blocked = keys.canAccept(key)
  assert.equal(blocked.code, 'user_concurrency_limit')
  assert.deepEqual(blocked.detail, { inflight: 1, max: 1 })

  store.update(user.id, { concurrency: 2 })
  assert.equal(keys.canAccept(key).ok, true)

  // 0 lifts the per-user cap, matching canAccept's existing semantics.
  keys.acquire(key)
  store.update(user.id, { concurrency: 0 })
  assert.equal(store.getById(user.id).concurrency, 0)
  assert.equal(keys.canAccept(key).ok, true)
})

function seedOwnedVm(project, id, owner, extra = {}) {
  const dir = path.join(project, 'vms')
  fs.mkdirSync(dir, { recursive: true })
  const vm = {
    id,
    owner_user_id: owner,
    origin: 'admin_assigned',
    status: 'running',
    schedulable: false,
    schedule_disabled_reason: 'disabled',
    claude: { has_access: true, has_refresh: true },
    ...extra,
  }
  fs.writeFileSync(path.join(dir, `${id}.json`), JSON.stringify(vm))
  return vm
}

test('deleting a user reclaims assigned VMs while preserving private and unrelated slots', (t) => {
  const { dir, db, store } = tmpStore()
  t.after(() => {
    db.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  const user = store.create({ username: 'tenant', password: 'tenant-pass' })
  const assigned = seedOwnedVm(dir, 'assigned', user.id)
  seedOwnedVm(dir, 'legacy', user.id, { origin: undefined })
  const privateVm = seedOwnedVm(dir, 'private', user.id, { origin: 'user_created' })
  const otherVm = seedOwnedVm(dir, 'other', 'another-tenant')
  const publicVm = seedOwnedVm(dir, 'public', null, { origin: 'platform' })

  assert.equal(store.remove(user.id), true)
  assert.equal(store.getById(user.id), null)
  const read = (id) => JSON.parse(fs.readFileSync(path.join(dir, 'vms', `${id}.json`), 'utf8'))
  const reclaimed = read('assigned')
  assert.equal(reclaimed.owner_user_id, null)
  assert.equal(reclaimed.origin, 'platform')
  const { updated_at, ...rest } = reclaimed
  assert.ok(updated_at)
  assert.deepEqual(rest, { ...assigned, owner_user_id: null, origin: 'platform' })
  assert.equal(read('legacy').owner_user_id, null)
  assert.equal(read('legacy').origin, 'platform')
  assert.deepEqual(read('private'), privateVm)
  assert.deepEqual(read('other'), otherVm)
  assert.deepEqual(read('public'), publicVm)
})

test('rejected user deletions leave assigned VMs with their owners', (t) => {
  const { dir, db, store } = tmpStore()
  t.after(() => {
    db.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  const admin = store.create({ username: 'admin', password: 'admin-pass', role: 'admin' })
  const user = store.create({ username: 'tenant', password: 'tenant-pass' })
  const assigned = seedOwnedVm(dir, 'assigned', user.id)
  const adminVm = seedOwnedVm(dir, 'admin-vm', admin.id)

  assert.throws(() => store.remove(user.id, { actorId: user.id }), /不能删除当前登录账号/)
  assert.throws(() => store.remove(admin.id), /最后一个管理员/)
  assert.equal(store.remove('missing-user'), false)
  assert.deepEqual(JSON.parse(fs.readFileSync(path.join(dir, 'vms', 'assigned.json'), 'utf8')), assigned)
  assert.deepEqual(JSON.parse(fs.readFileSync(path.join(dir, 'vms', 'admin-vm.json'), 'utf8')), adminVm)
})

test('a VM write failure does not soft-delete the user', (t) => {
  const { dir, db, store } = tmpStore()
  t.after(() => {
    db.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  const user = store.create({ username: 'tenant', password: 'tenant-pass' })
  const assigned = seedOwnedVm(dir, 'assigned', user.id)
  t.mock.method(fs, 'renameSync', () => {
    throw new Error('simulated VM write failure')
  })

  assert.throws(() => store.remove(user.id), /simulated VM write failure/)
  assert.ok(store.getById(user.id))
  assert.deepEqual(JSON.parse(fs.readFileSync(path.join(dir, 'vms', 'assigned.json'), 'utf8')), assigned)
})

test('deleting a user clears its 2FA state while rejected deletions preserve it', (t) => {
  const { dir, db, store } = tmpStore()
  t.after(() => {
    db.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  const settings = new SettingsRepo(db)
  const admin = store.create({ username: 'admin', password: 'admin-pass', role: 'admin' })
  const alice = store.create({ username: 'Alice', password: 'alice-pass', role: 'user' })
  const bob = store.create({ username: 'bob', password: 'bob-pass', role: 'super' })
  settings.set(twoFactorKey(admin.username), { enabled: true, secret: 'ADMINSECRET' })
  settings.set(twoFactorKey(alice.username), { enabled: true, secret: 'ALICESECRET' })
  settings.set(twoFactorKey(bob.username), { enabled: false, secret: 'BOBPENDING' })

  // Rejected self-delete and last-admin delete must keep 2FA intact.
  assert.throws(() => store.remove(alice.id, { actorId: alice.id }), /不能删除当前登录账号/)
  assert.throws(() => store.remove(admin.id), /最后一个管理员/)
  assert.ok(settings.get(twoFactorKey(alice.username), null))
  assert.ok(settings.get(twoFactorKey(admin.username), null))

  // Confirmed and pending 2FA records are both removed when the user is deleted.
  assert.equal(store.remove(alice.id), true)
  assert.equal(store.remove(bob.id), true)
  assert.equal(settings.get(twoFactorKey(alice.username), null), null)
  assert.equal(settings.get(twoFactorKey(bob.username), null), null)
  assert.ok(settings.get(twoFactorKey(admin.username), null))
})

test('a failed slot reclaim keeps the user and its 2FA so the deletion can be retried', (t) => {
  const { dir, db, store } = tmpStore()
  t.after(() => {
    db.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  const settings = new SettingsRepo(db)
  const user = store.create({ username: 'tenant', password: 'tenant-pass' })
  settings.set(twoFactorKey(user.username), { enabled: true, secret: 'TENANTSECRET' })
  // A corrupt slot record makes the reclaim step throw before the user row is touched.
  fs.mkdirSync(path.join(dir, 'vms'), { recursive: true })
  const broken = path.join(dir, 'vms', 'aaa-broken.json')
  fs.writeFileSync(broken, '{')

  assert.throws(() => store.remove(user.id), SyntaxError)
  assert.ok(store.getById(user.id))
  assert.ok(settings.get(twoFactorKey(user.username), null))

  // Once the slot record is readable again, the same deletion succeeds and clears 2FA.
  fs.rmSync(broken)
  assert.equal(store.remove(user.id), true)
  assert.equal(store.getById(user.id), null)
  assert.equal(settings.get(twoFactorKey(user.username), null), null)
})
