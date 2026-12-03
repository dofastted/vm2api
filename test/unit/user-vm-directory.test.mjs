import test from 'node:test'
import assert from 'node:assert/strict'
import {
  PLATFORM_ROW_ID,
  USER_VM_PAGE_DEFAULT,
  USER_VM_PAGE_MAX,
  buildUserVmDirectory,
  parseUserVmPage,
} from '../../src/lib/admin/user-vm-directory.mjs'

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
