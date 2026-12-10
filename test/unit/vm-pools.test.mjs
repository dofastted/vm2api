import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { Readable } from 'node:stream'
import test from 'node:test'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { applyVmPool, keyScopeFromRecord } from '../../src/lib/admin/key-scope.mjs'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import {
  syncVmPoolToSchedulerPool,
  syncVmPoolToSchedulerPoolPgTx,
} from '../../src/lib/admin/scheduler-pools-routes.mjs'
import {
  createVmPool,
  createVmPoolAsync,
  deleteVmPool,
  deleteVmPoolAsync,
  updateVmPool,
  updateVmPoolAsync,
  vmPoolHttpStatus,
} from '../../src/lib/admin/vm-pools.mjs'
import { SchedulerPoolsRepo } from '../../src/lib/db/repos/scheduler-pools-repo.mjs'
import { VmPoolsRepo } from '../../src/lib/db/repos/vm-pools-repo.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { readBody } from '../../src/lib/http/respond.mjs'

const vms = [{ id: 'vm-01' }, { id: 'vm-02' }, { id: 'vm-03' }, { id: 'vm-04' }]

async function open() {
  const handle = await openTestDatabase({ prefix: 'vm2api_t_vmpools', global: false })
  const store = new ApiKeyStore({ db: handle.db, pgPool: handle.pgPool })
  const repo = new VmPoolsRepo(handle.db, { pgPool: handle.pgPool })
  return {
    ...handle,
    store,
    repo,
    async cleanup() {
      await store.close?.()
      await handle.close()
    },
  }
}

test('pool membership is shared by keys and applied on the next read', async () => {
  const ctx = await open()
  try {
    const { store, repo } = ctx
    const pool = createVmPool(repo, { name: 'Pool A', vm_ids: ['vm-01', 'vm-02'] }, vms)
    const key = store.create({ name: 'a', vm_pool_id: pool.id })
    const other = store.create({ name: 'b', vm_pool_id: pool.id })
    assert.equal(key.vm_pool_id, pool.id)
    assert.equal(other.vm_pool_id, pool.id)
    const before = applyVmPool(keyScopeFromRecord(store.getById(key.id)), (id) => repo.get(id))
    assert.deepEqual(before.allowed_vms, ['vm-01', 'vm-02'])
    updateVmPool(repo, pool.id, { vm_ids: ['vm-03'] }, vms)
    const after = applyVmPool(keyScopeFromRecord(store.getById(other.id)), (id) => repo.get(id))
    assert.deepEqual(after.allowed_vms, ['vm-03'])
    assert.equal(after.vm_pool_error, null)
    assert.throws(() => createVmPool(repo, { name: 'Pool B', vm_ids: ['vm-03'] }, vms), /其他账号池/)
    assert.equal(
      repo.list().some((item) => item.name === 'Pool B'),
      false,
    )
    updateVmPool(repo, pool.id, { enabled: false }, vms)
    const disabled = applyVmPool(keyScopeFromRecord(store.getById(key.id)), (id) => repo.get(id))
    assert.equal(disabled.vm_pool_error, 'disabled')
    assert.deepEqual(disabled.allowed_vms, [])
    assert.equal(deleteVmPool(repo, pool.id).error, 'vm_pool_in_use')
    assert.equal((await deleteVmPoolAsync(repo, pool.id)).error, 'vm_pool_in_use')
    store.update(key.id, { vm_pool_id: null })
    store.update(other.id, { vm_pool_id: null })
    assert.equal((await deleteVmPoolAsync(repo, pool.id)).ok, true)
    const gone = applyVmPool(keyScopeFromRecord({ vm_pool_id: pool.id, group_type: 'all' }), (id) => repo.get(id))
    assert.equal(gone.vm_pool_error, 'missing')
  } finally {
    await ctx.cleanup()
  }
})

test('deleting a slot or pruning removes it from pool membership', async () => {
  const ctx = await open()
  try {
    const { repo } = ctx
    const pool = createVmPool(repo, { name: 'P1', vm_ids: ['vm-01', 'vm-02'] }, vms)
    const other = createVmPool(repo, { name: 'P2', vm_ids: ['vm-03'] }, vms)
    assert.equal(repo.removeVm('vm-01'), 1)
    assert.deepEqual(repo.get(pool.id).vm_ids, ['vm-02'])
    assert.deepEqual(repo.get(other.id).vm_ids, ['vm-03'])
    assert.equal(repo.removeVm('vm-01'), 0)
    repo.db
      .prepare('INSERT INTO vm_pool_members (pool_id, vm_id, created_at) VALUES (?, ?, ?)')
      .run(pool.id, 'vm-gone', new Date().toISOString())
    assert.deepEqual(repo.pruneUnknown(['vm-02', 'vm-03']), ['vm-gone'])
    assert.deepEqual(repo.get(pool.id).vm_ids, ['vm-02'])
    assert.deepEqual(repo.get(other.id).vm_ids, ['vm-03'])
  } finally {
    await ctx.cleanup()
  }
})

test('an empty pool stays empty instead of meaning every VM', async () => {
  const ctx = await open()
  try {
    const { store, repo } = ctx
    const pool = createVmPool(repo, { name: 'Empty' }, vms)
    const key = store.create({ name: 'e', vm_pool_id: pool.id })
    const scope = applyVmPool(keyScopeFromRecord(store.getById(key.id)), (id) => repo.get(id))
    assert.equal(scope.vm_pool_error, 'empty')
    assert.deepEqual(scope.allowed_vms, [])
    assert.equal(store.list()[0].vm_pool_name, 'Empty')
  } finally {
    await ctx.cleanup()
  }
})

test('updateVmPool and updateVmPoolAsync are atomic and reject null vm_ids without partial commits', async () => {
  const ctx = await open()
  try {
    const { repo } = ctx
    const poolA = await createVmPoolAsync(repo, { name: 'Alpha', enabled: true, vm_ids: ['vm-01'] }, vms)
    const poolB = await createVmPoolAsync(repo, { name: 'Beta', enabled: true, vm_ids: ['vm-02'] }, vms)

    // 1. Failing membership conflict in multi-field patch must NOT persist name or enabled changes.
    assert.throws(
      () => updateVmPool(repo, poolA.id, { name: 'AlphaRenamed', enabled: false, vm_ids: ['vm-02'] }, vms),
      (err) => err?.code === 'vm_in_other_pool' && err?.vm_id === 'vm-02' && err?.pool_id === poolB.id,
    )
    assert.deepEqual(repo.get(poolA.id), poolA)

    await assert.rejects(
      () => updateVmPoolAsync(repo, poolA.id, { name: 'AlphaAsyncRenamed', enabled: false, vm_ids: ['vm-02'] }, vms),
      (err) => err?.code === 'vm_in_other_pool' && err?.vm_id === 'vm-02' && err?.pool_id === poolB.id,
    )
    assert.deepEqual(await repo.getAsync(poolA.id), poolA)

    // 2. Unknown VM or invalid enabled boolean must not commit earlier fields.
    await assert.rejects(
      () => updateVmPoolAsync(repo, poolA.id, { name: 'ShouldNotStick', vm_ids: ['vm-missing'] }, vms),
      (err) => err?.code === 'vm_pool_vm_unknown',
    )
    assert.equal((await repo.getAsync(poolA.id)).name, 'Alpha')

    assert.throws(
      () => updateVmPool(repo, poolA.id, { name: 'ShouldNotStick2', enabled: 'no' }, vms),
      (err) => err?.code === 'invalid_vm_pool_enabled',
    )
    assert.equal(repo.get(poolA.id).name, 'Alpha')

    // 3. Explicit `{ vm_ids: null }` rejects cleanly with invalid_vm_pool_members and preserves members.
    assert.throws(
      () => updateVmPool(repo, poolA.id, { name: 'ShouldNotStick3', vm_ids: null }, vms),
      (err) => err?.code === 'invalid_vm_pool_members',
    )
    await assert.rejects(
      () => updateVmPoolAsync(repo, poolA.id, { name: 'ShouldNotStick4', vm_ids: null }, vms),
      (err) => err?.code === 'invalid_vm_pool_members',
    )
    assert.deepEqual((await repo.getAsync(poolA.id)).vm_ids, ['vm-01'])
  } finally {
    await ctx.cleanup()
  }
})

test('VmPoolsRepo deduplicates vmIds and maps concurrent PG 23505 member conflicts to vm_in_other_pool', async () => {
  const ctx = await open()
  try {
    const { repo } = ctx
    const p1 = await createVmPoolAsync(repo, { name: 'Race1' }, vms)
    const p2 = await createVmPoolAsync(repo, { name: 'Race2' }, vms)

    // Direct repo calls with duplicate vmIds succeed without 23505 self-collision.
    const deduped = await repo.setMembersAsync(p1.id, ['vm-01', 'vm-01', 'vm-03'])
    assert.deepEqual(deduped.vm_ids, ['vm-01', 'vm-03'])
    assert.deepEqual(repo.setMembers(p1.id, ['vm-01', 'vm-01']).vm_ids, ['vm-01'])

    // Concurrent assignment of unbound vm-04 to two distinct pools: one wins, the other maps 23505 -> vm_in_other_pool.
    const outcomes = await Promise.allSettled([
      repo.setMembersAsync(p1.id, ['vm-01', 'vm-04']),
      repo.setMembersAsync(p2.id, ['vm-04']),
    ])
    const fulfilled = outcomes.filter((o) => o.status === 'fulfilled')
    const rejected = outcomes.filter((o) => o.status === 'rejected')
    assert.equal(fulfilled.length, 1)
    assert.equal(rejected.length, 1)
    assert.equal(rejected[0].reason?.code, 'vm_in_other_pool')
    assert.equal(rejected[0].reason?.vm_id, 'vm-04')
  } finally {
    await ctx.cleanup()
  }
})

test('transactional dual-write keeps vm_pools and scheduler_pools atomic and rolls back on sync failure', async () => {
  const ctx = await open()
  try {
    const { db, repo } = ctx
    const schedRepo = new SchedulerPoolsRepo(db, { pgPool: ctx.pgPool })

    const syncOpts = {
      afterTx: (client, p) => syncVmPoolToSchedulerPoolPgTx(client, 'upsert', p, vms),
      syncAfterTx: (p) => syncVmPoolToSchedulerPool(db, 'upsert', p, vms),
    }
    const deleteOpts = (id) => ({
      afterTx: (client) => syncVmPoolToSchedulerPoolPgTx(client, 'delete', { id }),
      syncAfterTx: () => syncVmPoolToSchedulerPool(db, 'delete', { id }),
    })

    // 1. Create syncs vm_pools + scheduler_pools + scheduler_pool_members atomically, and disambiguates Unicode slug collisions.
    const pool1 = await createVmPoolAsync(repo, { name: '测试池 A', vm_ids: ['vm-01'] }, vms, syncOpts)
    const pool2 = await createVmPoolAsync(repo, { name: '生产池 A', vm_ids: ['vm-02'] }, vms, syncOpts)
    assert.equal(schedRepo.get(pool1.id)?.name, '测试池 A')
    assert.equal(schedRepo.get(pool2.id)?.name, '生产池 A')
    assert.notEqual(schedRepo.get(pool1.id)?.slug, schedRepo.get(pool2.id)?.slug)
    assert.deepEqual(
      schedRepo.listMembers(pool1.id).map((m) => m.node_id),
      ['vm-01'],
    )

    // 2. Conflicting name in scheduler_pools rolls back vm_pools & vm_pool_members completely and maps to 409.
    schedRepo.insert({
      id: 'pool_custom_only',
      slug: 'vip-custom',
      name: 'UnifiedVIP',
      provider_scope: 'anthropic',
    })
    await assert.rejects(
      () => createVmPoolAsync(repo, { name: 'UnifiedVIP', vm_ids: ['vm-03'] }, vms, syncOpts),
      (err) => err?.code === 'scheduler_pool_name_taken' && vmPoolHttpStatus(err.code) === 409,
    )
    assert.equal(
      (await repo.listAsync()).some((p) => p.name === 'UnifiedVIP'),
      false,
    )
    // vm-03 must NOT remain locked in vm_pool_members after rollback.
    const pool3 = await createVmPoolAsync(repo, { name: 'CleanAfterRollback', vm_ids: ['vm-03'] }, vms, syncOpts)
    assert.deepEqual(pool3.vm_ids, ['vm-03'])

    // 3. Update failure in scheduler_pools rolls back vm_pools rename/enabled/membership mutations.
    await assert.rejects(
      () => updateVmPoolAsync(repo, pool1.id, { name: 'UnifiedVIP', enabled: false, vm_ids: ['vm-04'] }, vms, syncOpts),
      (err) => err?.code === 'scheduler_pool_name_taken',
    )
    const unchanged1 = await repo.getAsync(pool1.id)
    assert.equal(unchanged1.name, '测试池 A')
    assert.equal(unchanged1.enabled, true)
    assert.deepEqual(unchanged1.vm_ids, ['vm-01'])

    // 4. Delete failure in afterTx rolls back vm_pools deletion.
    await assert.rejects(
      () =>
        deleteVmPoolAsync(repo, pool3.id, {
          afterTx: async () => {
            throw Object.assign(new Error('simulated scheduler sync failure'), { code: 'scheduler_pool_in_use' })
          },
        }),
      (err) => err?.code === 'scheduler_pool_in_use' && vmPoolHttpStatus(err.code) === 409,
    )
    assert.deepEqual((await repo.getAsync(pool3.id))?.vm_ids, ['vm-03'])

    // 5. Clean atomic delete removes both vm_pools and scheduler_pools.
    assert.deepEqual(await deleteVmPoolAsync(repo, pool3.id, deleteOpts(pool3.id)), { ok: true })
    assert.equal(await repo.getAsync(pool3.id), null)
    assert.equal(schedRepo.get(pool3.id), null)
  } finally {
    await ctx.cleanup()
  }
})

test('deleteVmPoolAsync counts api_key_pool_bindings and serializes concurrent key bind vs pool delete via advisory lock', async () => {
  const ctx = await open()
  try {
    const { db, store, repo } = ctx
    const schedRepo = new SchedulerPoolsRepo(db, { pgPool: ctx.pgPool })
    const syncOpts = {
      afterTx: (client, p) => syncVmPoolToSchedulerPoolPgTx(client, 'upsert', p, vms),
      syncAfterTx: (p) => syncVmPoolToSchedulerPool(db, 'upsert', p, vms),
    }
    const deleteOpts = (id) => ({
      afterTx: (client) => syncVmPoolToSchedulerPoolPgTx(client, 'delete', { id }),
      syncAfterTx: () => syncVmPoolToSchedulerPool(db, 'delete', { id }),
    })

    // 1. Key bound only via api_key_pool_bindings (with vm_pool_id cleared to null) still blocks deleteVmPoolAsync.
    const boundPool = await createVmPoolAsync(repo, { name: 'BoundViaTable', vm_ids: ['vm-01'] }, vms, syncOpts)
    const key = await store.createAsync({ name: 'table-bound' })
    db.prepare(
      'INSERT INTO api_key_pool_bindings (api_key_id, pool_id, is_default, created_at) VALUES (?, ?, 1, ?)',
    ).run(key.id, boundPool.id, new Date().toISOString())
    assert.equal((await deleteVmPoolAsync(repo, boundPool.id, deleteOpts(boundPool.id))).error, 'vm_pool_in_use')
    // Soft-deleting the key unblocks pool deletion and cleans up stale api_key_pool_bindings + scheduler_pools atomically.
    await store.removeAsync(key.id)
    assert.deepEqual(await deleteVmPoolAsync(repo, boundPool.id, deleteOpts(boundPool.id)), { ok: true })
    assert.equal(schedRepo.get(boundPool.id), null)

    // 2. Concurrent deleteVmPoolAsync vs store.createAsync / store.updateAsync NEVER leaves an active key referencing a deleted pool.
    for (let round = 0; round < 6; round += 1) {
      const racePool = await createVmPoolAsync(repo, { name: `RaceCreate-${round}` }, vms, syncOpts)
      const [delRes, createRes] = await Promise.allSettled([
        deleteVmPoolAsync(repo, racePool.id, deleteOpts(racePool.id)),
        store.createAsync({ name: `race-key-${round}`, vm_pool_id: racePool.id }),
      ])
      assert.equal(delRes.status, 'fulfilled')
      if (delRes.value.ok) {
        assert.equal(createRes.status, 'rejected')
        assert.equal(createRes.reason?.code, 'vm_pool_unknown')
        assert.equal(await repo.getAsync(racePool.id), null)
      } else {
        assert.equal(delRes.value.error, 'vm_pool_in_use')
        assert.equal(createRes.status, 'fulfilled')
        assert.equal(createRes.value.vm_pool_id, racePool.id)
        assert.ok(await repo.getAsync(racePool.id))
      }
    }

    const existingKey = await store.createAsync({ name: 'rebind-target' })
    for (let round = 0; round < 6; round += 1) {
      await store.updateAsync(existingKey.id, { vm_pool_id: null })
      const racePool = await createVmPoolAsync(repo, { name: `RaceUpdate-${round}` }, vms, syncOpts)
      const [delRes, updateRes] = await Promise.allSettled([
        deleteVmPoolAsync(repo, racePool.id, deleteOpts(racePool.id)),
        store.updateAsync(existingKey.id, { vm_pool_id: racePool.id }),
      ])
      assert.equal(delRes.status, 'fulfilled')
      if (delRes.value.ok) {
        assert.equal(updateRes.status, 'rejected')
        assert.equal(updateRes.reason?.code, 'vm_pool_unknown')
        assert.equal((await store.getByIdAsync(existingKey.id))?.vm_pool_id, null)
      } else {
        assert.equal(delRes.value.error, 'vm_pool_in_use')
        assert.equal(updateRes.status, 'fulfilled')
        assert.equal(updateRes.value.vm_pool_id, racePool.id)
      }
    }
  } finally {
    await ctx.cleanup()
  }
})

test('/api/panel/vm-pools POST, PATCH, and DELETE sync scheduler_pools atomically and return 409 on conflict', async () => {
  const ctx = await open()
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-vmpools-route-'))
  try {
    const vmsDir = path.join(dir, 'vms')
    fs.mkdirSync(vmsDir, { recursive: true })
    for (const vm of vms) {
      fs.writeFileSync(path.join(vmsDir, `${vm.id}.json`), JSON.stringify({ id: vm.id, status: 'running' }))
    }
    const schedRepo = new SchedulerPoolsRepo(ctx.db, { pgPool: ctx.pgPool })
    const panelHandler = createPanelHandler({
      cfg: { paths: { project: dir, data: dir } },
      apiKeyStore: ctx.store,
      apiEndpointStore: { listRaw: () => [], list: () => [], get: () => null },
      geminiScheduler: { listEnvironments: () => [] },
      routingConfig: { concurrency: { default_key_concurrency: 20 } },
      readBody,
      requireAuth(req) {
        req.panelRole = 'admin'
        req.panelUser = 'admin'
        req.panelUserId = 'u-admin'
        req.apiKeyKind = 'master'
        return true
      },
      json(res, status, payload) {
        res.status = status
        res.body = payload
      },
    })
    const callPanel = async (method, urlPath, body = null) => {
      const chunks = body == null ? [] : [Buffer.from(JSON.stringify(body))]
      const req = Readable.from(chunks)
      req.method = method
      req.url = urlPath
      req.headers = { 'content-type': 'application/json' }
      const res = {}
      await panelHandler(req, res, new URL(`http://localhost${urlPath}`))
      return res
    }

    schedRepo.insert({ id: 'pool_sched_only', slug: 'sched-vip', name: 'RouteVIP', provider_scope: 'anthropic' })

    // 1. POST conflict against scheduler_pools returns 409 and leaves vm_pools + vm_pool_members clean.
    const conflictCreate = await callPanel('POST', '/api/panel/vm-pools', { name: 'RouteVIP', vm_ids: ['vm-01'] })
    assert.equal(conflictCreate.status, 409)
    assert.equal(conflictCreate.body?.error?.code, 'scheduler_pool_name_taken')
    assert.equal((await ctx.repo.listAsync()).length, 0)

    // 2. POST happy path writes both vm_pools and scheduler_pools + members.
    const created = await callPanel('POST', '/api/panel/vm-pools', { name: 'RoutePoolA', vm_ids: ['vm-01', 'vm-02'] })
    assert.equal(created.status, 201)
    const poolId = created.body?.data?.pool?.id
    assert.ok(poolId)
    assert.equal(schedRepo.get(poolId)?.name, 'RoutePoolA')
    assert.deepEqual(
      schedRepo.listMembers(poolId).map((m) => m.node_id),
      ['vm-01', 'vm-02'],
    )

    // 3. PATCH conflict against scheduler_pools returns 409 and rolls back vm_pools changes.
    const conflictPatch = await callPanel('PATCH', `/api/panel/vm-pools/${poolId}`, {
      name: 'RouteVIP',
      enabled: false,
      vm_ids: ['vm-03'],
    })
    assert.equal(conflictPatch.status, 409)
    assert.equal(conflictPatch.body?.error?.code, 'scheduler_pool_name_taken')
    const afterFailedPatch = await ctx.repo.getAsync(poolId)
    assert.equal(afterFailedPatch?.name, 'RoutePoolA')
    assert.equal(afterFailedPatch?.enabled, true)
    assert.deepEqual(afterFailedPatch?.vm_ids, ['vm-01', 'vm-02'])

    // 4. PATCH happy path updates both surfaces; DELETE removes both surfaces.
    const okPatch = await callPanel('PATCH', `/api/panel/vm-pools/${poolId}`, {
      name: 'RoutePoolARenamed',
      vm_ids: ['vm-03'],
    })
    assert.equal(okPatch.status, 200)
    assert.equal(schedRepo.get(poolId)?.name, 'RoutePoolARenamed')
    assert.deepEqual(
      schedRepo.listMembers(poolId).map((m) => m.node_id),
      ['vm-03'],
    )

    const okDelete = await callPanel('DELETE', `/api/panel/vm-pools/${poolId}`)
    assert.equal(okDelete.status, 200)
    assert.equal(await ctx.repo.getAsync(poolId), null)
    assert.equal(schedRepo.get(poolId), null)
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
    await ctx.cleanup()
  }
})
