import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { SettingsRepo } from '../../src/lib/db/repos/settings-repo.mjs'
import { twoFactorKey } from '../../src/lib/core/panel-2fa.mjs'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { PanelUserStore, hashPassword, verifyPassword, publicUserView } from '../../src/lib/admin/panel-users.mjs'
import {
  PLATFORM_ROW_ID,
  USER_VM_PAGE_DEFAULT,
  USER_VM_PAGE_MAX,
  buildUserVmDirectory,
  parseUserVmPage,
} from '../../src/lib/admin/user-vm-directory.mjs'

async function ownedStore(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-users-'))
  const handle = await openTestDatabase({ prefix: 'panel_users' })
  t.after(async () => {
    await handle.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  return {
    dir,
    db: handle.db,
    pgPool: handle.pgPool,
    store: new PanelUserStore({ db: handle.db, pgPool: handle.pgPool, projectRoot: dir }),
  }
}

test('scrypt hash verifies and is not reversible', () => {
  const hashed = hashPassword('correct-horse')
  assert.match(hashed, /^scrypt\$/)
  assert.equal(verifyPassword('correct-horse', hashed), true)
  assert.equal(verifyPassword('wrong-pass', hashed), false)
  assert.doesNotMatch(hashed, /correct-horse/)
})

test('bootstrap seeds env admin once', async (t) => {
  const { store } = await ownedStore(t)
  const first = store.bootstrapFromEnv({ username: 'admin', password: 'testpass1' })
  const second = store.bootstrapFromEnv({ username: 'admin', password: 'otherpass' })
  assert.equal(first.username, 'admin')
  assert.equal(first.role, 'admin')
  assert.equal(second.id, first.id)
  assert.ok(store.authenticate('admin', 'testpass1'))
  assert.equal(store.authenticate('admin', 'otherpass'), null)
})

test('bootstrap imports legacy env passwords without relaxing user password validation', async (t) => {
  const { store } = await ownedStore(t)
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

test('bootstrap preserves disabled admins and validates usernames', async (t) => {
  const { store } = await ownedStore(t)
  store.create({ username: 'owner', password: 'owner-pass', role: 'admin' })
  const admin = store.create({ username: 'admin', password: 'admin-pass', role: 'admin', enabled: false })
  const imported = store.bootstrapFromEnv({ username: 'admin', password: '123456' })
  assert.equal(imported.id, admin.id)
  assert.equal(imported.enabled, false)
  assert.equal(store.authenticate('admin', '123456'), null)
  assert.equal(store.bootstrapFromEnv({ username: 'empty', password: '' }), null)
  assert.throws(() => store.bootstrapFromEnv({ username: '1bad', password: '123456' }), /用户名/)
})

test('create / authenticate / change password / roles', async (t) => {
  const { store } = await ownedStore(t)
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

test('cannot remove or demote the last admin', async (t) => {
  const { store } = await ownedStore(t)
  const admin = store.create({ username: 'admin', password: 'adminpass', role: 'admin' })
  assert.throws(() => store.update(admin.id, { role: 'user' }), /最后一个管理员/)
  assert.throws(() => store.update(admin.id, { enabled: false }), /最后一个管理员/)
  assert.throws(() => store.remove(admin.id), /最后一个管理员/)
})

test('rejects bad username / short password / unknown role', async (t) => {
  const { store } = await ownedStore(t)
  assert.throws(() => store.create({ username: '1bad', password: 'longenough', role: 'user' }), /用户名/)
  assert.throws(() => store.create({ username: 'okuser', password: 'short', role: 'user' }), /密码/)
  assert.throws(() => store.create({ username: 'okuser', password: 'longenough', role: 'root' }), /角色/)
})

test('user concurrency defaults to 5, is visible, and can be changed', async (t) => {
  const { store } = await ownedStore(t)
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

test('user concurrency rejects non-integers and values outside 0–1000', async (t) => {
  const { store } = await ownedStore(t)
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

test('a changed user concurrency applies to the next key request', async (t) => {
  const { db, store } = await ownedStore(t)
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

test('deleting a user reclaims assigned VMs while preserving private and unrelated slots', async (t) => {
  const { dir, store } = await ownedStore(t)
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

test('rejected user deletions leave assigned VMs with their owners', async (t) => {
  const { dir, store } = await ownedStore(t)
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

test('a VM write failure does not soft-delete the user', async (t) => {
  const { dir, store } = await ownedStore(t)
  const user = store.create({ username: 'tenant', password: 'tenant-pass' })
  const assigned = seedOwnedVm(dir, 'assigned', user.id)
  t.mock.method(fs, 'renameSync', () => {
    throw new Error('simulated VM write failure')
  })

  assert.throws(() => store.remove(user.id), /simulated VM write failure/)
  assert.ok(store.getById(user.id))
  assert.deepEqual(JSON.parse(fs.readFileSync(path.join(dir, 'vms', 'assigned.json'), 'utf8')), assigned)
})

test('deleting a user clears its 2FA state while rejected deletions preserve it', async (t) => {
  const { db, store } = await ownedStore(t)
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

test('a failed slot reclaim keeps the user and its 2FA so the deletion can be retried', async (t) => {
  const { dir, db, store } = await ownedStore(t)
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

const users = [
  { id: 'u-bob', username: 'bob', role: 'user', enabled: true },
  { id: 'u-alice', username: 'alice', role: 'user', enabled: true },
  { id: 'u-carol', username: 'carol', role: 'user', enabled: false },
  { id: 'u-admin', username: 'admin', role: 'admin', enabled: true },
]

const vms = [
  { id: 'vm-2', name: 'beta', email: 'b@example.com', owner_user_id: 'u-alice', origin: 'admin_assigned' },
  { id: 'vm-1', name: 'alpha', email: 'a@example.com', owner_user_id: 'u-alice', origin: 'admin_assigned' },
  { id: 'vm-3', name: 'gamma', owner_user_id: 'u-bob', origin: 'admin_assigned' },
  { id: 'vm-4', name: 'delta', owner_user_id: null, origin: 'platform' },
  { id: 'vm-5', name: 'orphan-slot', owner_user_id: 'u-gone', origin: 'admin_assigned' },
]

test('one row per user, every user listed, VMs grouped and sorted by name', () => {
  const out = buildUserVmDirectory({ users, vms })
  assert.deepEqual(
    out.items.map((row) => row.username),
    ['admin', 'alice', 'bob', 'carol', null, null],
  )
  const alice = out.items.find((row) => row.user_id === 'u-alice')
  assert.deepEqual(
    alice.vms.map((vm) => vm.name),
    ['alpha', 'beta'],
  )
  assert.equal(alice.vm_count, 2)
  const carol = out.items.find((row) => row.user_id === 'u-carol')
  assert.deepEqual(carol.vms, [])
  assert.equal(carol.enabled, false)
  assert.equal(out.total, 6)
  assert.equal(out.total_vms, 5)
})

test('VMs whose owner no longer exists get their own row and are never dropped', () => {
  const out = buildUserVmDirectory({ users, vms })
  const orphan = out.items.find((row) => row.user_id === 'u-gone')
  assert.equal(orphan.missing_user, true)
  assert.deepEqual(
    orphan.vms.map((vm) => vm.id),
    ['vm-5'],
  )
})

test('unowned VMs form a platform row placed last', () => {
  const out = buildUserVmDirectory({ users, vms })
  const last = out.items.at(-1)
  assert.equal(last.user_id, PLATFORM_ROW_ID)
  assert.equal(last.platform, true)
  assert.deepEqual(
    last.vms.map((vm) => vm.id),
    ['vm-4'],
  )
})

test('no platform row when every VM has an owner', () => {
  const out = buildUserVmDirectory({ users, vms: vms.filter((vm) => vm.owner_user_id) })
  assert.equal(
    out.items.some((row) => row.platform),
    false,
  )
})

test('owned Gemini environments are listed under their owner', () => {
  const geminiOwners = new Map([['env-9', 'u-bob']])
  const out = buildUserVmDirectory({ users, vms, geminiOwners })
  const bob = out.items.find((row) => row.user_id === 'u-bob')
  assert.deepEqual(
    bob.vms.map((vm) => [vm.id, vm.kind]),
    [
      ['env-9', 'gemini'],
      ['vm-3', 'vm'],
    ],
  )
  assert.equal(out.total_vms, 6)
})

test('pages by user, so a user never splits across pages', () => {
  const page1 = buildUserVmDirectory({ users, vms, limit: 2, offset: 0 })
  const page2 = buildUserVmDirectory({ users, vms, limit: 2, offset: 2 })
  assert.deepEqual(
    page1.items.map((row) => row.user_id),
    ['u-admin', 'u-alice'],
  )
  assert.deepEqual(
    page2.items.map((row) => row.user_id),
    ['u-bob', 'u-carol'],
  )
  assert.equal(page1.items[1].vms.length, 2)
  assert.equal(page1.total, 6)
  assert.equal(page1.limit, 2)
  assert.equal(page2.offset, 2)
})

test('an offset past the end returns an empty page with the real total', () => {
  const out = buildUserVmDirectory({ users, vms, limit: 50, offset: 500 })
  assert.deepEqual(out.items, [])
  assert.equal(out.total, 6)
})

test('search matches username or any VM name, id or email, case-insensitively', () => {
  assert.deepEqual(
    buildUserVmDirectory({ users, vms, q: 'ALI' }).items.map((row) => row.user_id),
    ['u-alice'],
  )
  assert.deepEqual(
    buildUserVmDirectory({ users, vms, q: 'b@example' }).items.map((row) => row.user_id),
    ['u-alice'],
  )
  const byVm = buildUserVmDirectory({ users, vms, q: 'delta' })
  assert.deepEqual(
    byVm.items.map((row) => row.user_id),
    [PLATFORM_ROW_ID],
  )
  assert.equal(byVm.total, 1)
  assert.equal(byVm.total_vms, 1)
})

test('VM entries carry only light fields, never credentials', () => {
  const out = buildUserVmDirectory({
    users,
    vms: [{ id: 'vm-x', name: 'x', owner_user_id: 'u-bob', access_token: 'secret', claude: { refresh_token: 'r' } }],
  })
  const vm = out.items.find((row) => row.user_id === 'u-bob').vms[0]
  assert.equal('access_token' in vm, false)
  assert.equal('claude' in vm, false)
})

test('page parameters default to 50 and are clamped to 1..200', () => {
  const read = (qs) => parseUserVmPage(new URLSearchParams(qs))
  assert.deepEqual(read(''), { limit: USER_VM_PAGE_DEFAULT, offset: 0 })
  assert.equal(USER_VM_PAGE_DEFAULT, 50)
  assert.deepEqual(read('limit=500&offset=-3'), { limit: USER_VM_PAGE_MAX, offset: 0 })
  assert.deepEqual(read('limit=0&offset=abc'), { limit: 1, offset: 0 })
  assert.deepEqual(read('limit=100&offset=100'), { limit: 100, offset: 100 })
})

async function callDirectory(role, query = '') {
  const fs = await import('node:fs')
  const os = await import('node:os')
  const path = await import('node:path')
  const { createPanelHandler } = await import('../../src/lib/admin/panel-routes.mjs')
  const project = fs.mkdtempSync(path.join(os.tmpdir(), 'user-vm-directory-'))
  fs.mkdirSync(path.join(project, 'vms'))
  const write = (vm) => fs.writeFileSync(path.join(project, 'vms', `${vm.id}.json`), JSON.stringify(vm))
  write({ id: 'vm-a1', name: 'alpha', owner_user_id: 'u-alice', claude: { access_token: 'tok-secret' } })
  write({ id: 'vm-a2', name: 'beta', owner_user_id: 'u-alice' })
  write({ id: 'vm-p1', name: 'pool', owner_user_id: null })
  const response = {}
  const handlePanel = createPanelHandler({
    cfg: { paths: { project } },
    panelUsers: { list: () => users },
    requireAuth(req) {
      req.panelUser = role === 'admin' ? 'admin' : 'alice'
      req.panelUserId = role === 'admin' ? 'u-admin' : 'u-alice'
      req.panelRole = role
      return true
    },
    json(_res, status, body) {
      response.status = status
      response.body = body
    },
  })
  const req = { method: 'GET', headers: {} }
  await handlePanel(req, {}, new URL(`http://localhost/api/panel/users/vms${query}`))
  fs.rmSync(project, { recursive: true, force: true })
  return response
}

test('GET /api/panel/users/vms returns one page of user rows built from vm.json', async () => {
  const res = await callDirectory('admin', '?limit=2&offset=0')
  assert.equal(res.status, 200)
  const data = res.body.data
  assert.equal(data.limit, 2)
  assert.equal(data.total, 5)
  assert.equal(data.total_vms, 3)
  assert.deepEqual(
    data.items.map((row) => row.user_id),
    ['u-admin', 'u-alice'],
  )
  assert.deepEqual(
    data.items[1].vms.map((vm) => vm.id),
    ['vm-a1', 'vm-a2'],
  )
  assert.equal(JSON.stringify(res.body).includes('tok-secret'), false)
})

test('GET /api/panel/users/vms is refused for tenants and operators', async () => {
  for (const role of ['user', 'super']) {
    const res = await callDirectory(role)
    assert.equal(res.status, 403, role)
  }
})

test('authenticate and update never overwrite concurrent balance mutations while L1 user cache is warm', async (t) => {
  const { pgPool, store } = await ownedStore(t)
  await store.createAsync({ username: 'admin', password: 'admin-password', role: 'admin' })
  const alice = await store.createAsync({ username: 'alice', password: 'alice-password', role: 'user' })

  // Warm L1 cache entries (balance = 0) across sync and async lookups.
  assert.equal(store.getByUsername('alice')?.balance, 0)
  assert.equal((await store.getByIdAsync(alice.id))?.balance, 0)

  // Simulate live gateway billing / direct PG balance credit while Node's 60s L1 cache holds balance = 0.
  await pgPool.query('UPDATE users SET balance = 42.75 WHERE id = $1', [alice.id])
  assert.equal(store.getByUsername('alice')?.balance, 0)

  const authedSync = store.authenticate('alice', 'alice-password')
  assert.ok(authedSync?.last_login_at)
  assert.equal((await store.getByIdAsync(alice.id))?.balance, 42.75)

  // Warm L1 cache at 42.75, then simulate concurrent gateway deduction to 19.25 before async sign-in.
  assert.equal((await store.getByUsernameAsync('alice'))?.balance, 42.75)
  await pgPool.query('UPDATE users SET balance = 19.25 WHERE id = $1', [alice.id])
  const authedAsync = await store.authenticateAsync('alice', 'alice-password')
  assert.ok(authedAsync?.last_login_at)
  assert.equal((await store.getByIdAsync(alice.id))?.balance, 19.25)

  // Warm L1 cache at 19.25, mutate PG balance to 88.5, then run sync & async profile updates.
  assert.equal(store.getById(alice.id)?.balance, 19.25)
  await pgPool.query('UPDATE users SET balance = 88.5 WHERE id = $1', [alice.id])
  store.update(alice.id, { concurrency: 9 })
  assert.equal(store.getById(alice.id)?.balance, 88.5)
  assert.equal(store.getById(alice.id)?.concurrency, 9)

  await pgPool.query('UPDATE users SET balance = 63.125 WHERE id = $1', [alice.id])
  const updatedAsync = await store.updateAsync(alice.id, { vm_create_quota: 4 })
  assert.equal(updatedAsync?.balance, 63.125)
  assert.equal(updatedAsync?.vm_create_quota, 4)
  const row = await pgPool.query('SELECT balance FROM users WHERE id = $1', [alice.id])
  assert.equal(Number(row.rows[0].balance), 63.125)
})

test('usernames with underscores match exact case-insensitively without ILIKE wildcard collisions', async (t) => {
  const { store } = await ownedStore(t)
  const xUser = store.create({ username: 'aliceX1', password: 'password-x1', role: 'user' })
  assert.equal(store.getByUsername('alice_1'), null)
  assert.equal(await store.getByUsernameAsync('alice_1'), null)

  const underscoreUser = store.create({ username: 'alice_1', password: 'password-u1', role: 'user' })
  assert.notEqual(underscoreUser.id, xUser.id)
  assert.equal(store.getByUsername('ALICE_1')?.id, underscoreUser.id)
  assert.equal((await store.getByUsernameAsync('ALICE_1'))?.id, underscoreUser.id)
  assert.equal(store.getByUsername('ALICEX1')?.id, xUser.id)
})

test('create and createAsync translate concurrent unique constraint violations into username_exists', async (t) => {
  const { pgPool, store } = await ownedStore(t)
  const now = new Date().toISOString()
  // Bypass PanelUserStore's pre-check by inserting directly after warming or racing two createAsync calls.
  const results = await Promise.allSettled([
    store.createAsync({ username: 'Race_User', password: 'race-password-1', role: 'user' }),
    store.createAsync({ username: 'race_user', password: 'race-password-2', role: 'user' }),
  ])
  const fulfilled = results.filter((r) => r.status === 'fulfilled')
  const rejected = results.filter((r) => r.status === 'rejected')
  assert.equal(fulfilled.length, 1)
  assert.equal(rejected.length, 1)
  assert.equal(rejected[0].reason?.code, 'username_exists')

  // Also verify sync create maps a direct PG unique constraint race on email/username to username_exists.
  await pgPool.query(
    `INSERT INTO users (id, email, username, password_hash, role, balance, concurrency, vm_create_quota, status, notes, created_at, updated_at)
     VALUES ($1, $2, $3, $4, 'user', 0, 5, 0, 'active', '', $5, $5)`,
    ['u-direct-race', 'syncrace@panel.local', 'other_direct_name', hashPassword('direct-pass-1'), now],
  )
  assert.throws(
    () => store.create({ username: 'syncrace', password: 'syncrace-pass', role: 'user' }),
    (err) => err?.code === 'username_exists',
  )
})

test('separate PostgreSQL handles do not share cached usernames', async (t) => {
  const first = await ownedStore(t)
  const second = await ownedStore(t)
  const a = first.store.create({ username: 'same-name', password: 'first-password', role: 'admin' })
  const b = second.store.create({ username: 'same-name', password: 'second-password', role: 'user' })
  assert.notEqual(a.id, b.id)
  assert.equal(first.store.authenticate('same-name', 'second-password'), null)
  assert.equal(second.store.authenticate('same-name', 'second-password').id, b.id)
})
