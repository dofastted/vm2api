// Run in a fresh process between two Rust writes. The parent owns the PG schema and Redis prefix.
import assert from 'node:assert/strict'
import { ApiKeyStore } from '../../legacy/node/src/lib/admin/api-keys.mjs'
import { closeCacheRuntime, initCacheRuntime } from '../../legacy/node/src/lib/cache/index.mjs'
import { resolvePgConfig } from '../../legacy/node/src/lib/db/pg/config.mjs'
import { createPgPool } from '../../legacy/node/src/lib/db/pg/pg-pool.mjs'
import { createPgSyncDb } from '../../legacy/node/src/lib/db/pg/pg-sync-db.mjs'
import { resolveEmbeddedControlPlanePolicy } from '../../legacy/node/src/lib/http/graceful-shutdown.mjs'

const { TEST_PG_URL, TEST_REDIS_URL, TEST_REDIS_STATE_URL, TEST_KEY_PREFIX } = process.env
assert.ok(TEST_PG_URL && TEST_REDIS_URL && TEST_KEY_PREFIX)
const pg = resolvePgConfig({ connectionString: TEST_PG_URL })
const db = await createPgSyncDb(pg)
const pgPool = createPgPool(pg)
try {
  const redisConfig = { url: TEST_REDIS_URL, keyPrefix: TEST_KEY_PREFIX }
  const { client, stateClient } = await initCacheRuntime({
    redisConfig,
    redisStateConfig: TEST_REDIS_STATE_URL ? { ...redisConfig, url: TEST_REDIS_STATE_URL } : null,
  })
  // A wrong prefix, disconnected cache or local fallback must not look like a successful no-op.
  assert.ok(client.hasRedis && stateClient.hasRedis)
  assert.equal(stateClient !== client, Boolean(TEST_REDIS_STATE_URL))
  const dirty = stateClient.redisKey('billing:keyusage:dirty')
  assert.equal(await stateClient.redis.sismember(dirty, 'usage-owner'), 1)
  if (stateClient !== client) assert.equal(await client.redis.sismember(dirty, 'usage-owner'), 0)

  const { rustOwnsUsageQueue } = resolveEmbeddedControlPlanePolicy(process.env)
  const store = new ApiKeyStore({ db, pgPool, rustOwnsUsageQueue })
  const { failed } = await store.flushPendingUsage()
  assert.equal(failed, 0)
  await store.close()
} finally {
  await closeCacheRuntime()
  await db.close()
  await pgPool.end()
}
