import assert from 'node:assert/strict'
import test from 'node:test'
import { closeCacheRuntime, initCacheRuntime, notifyDbTablesMutated } from '../../src/lib/cache/index.mjs'

test('vm_pools / vm_pool_members mutations drop cached account-pool access (key-scope vmpool:<id>)', async () => {
  await closeCacheRuntime()
  const rt = await initCacheRuntime({ redisConfig: null })
  try {
    for (const table of ['vm_pools', 'vm_pool_members']) {
      let loads = 0
      const key = `vmpool:p-${table}`
      const read = () => rt.entity.getPoolAccessSync(key, () => ({ id: key, version: ++loads }))
      assert.equal(read().version, 1)
      assert.equal(read().version, 1, 'second read is served from cache')
      notifyDbTablesMutated([table])
      await new Promise((resolve) => setImmediate(resolve))
      assert.equal(read().version, 2, `${table} change must reload pool access`)
    }
  } finally {
    await closeCacheRuntime()
  }
})
