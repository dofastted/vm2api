import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { catalogHash, createCragShopHandler, cragShopRoute } from '../../src/lib/admin/crag-shop.mjs'
import { createShopSupplier } from '../../src/lib/admin/crag-shop-supplier.mjs'
import { MultiTierCacheClient } from '../../src/lib/cache/cache-client.mjs'
import { resolvePgConfig } from '../../src/lib/db/pg/config.mjs'
import { createPgPool } from '../../src/lib/db/pg/pg-pool.mjs'
import { createPgSyncDb } from '../../src/lib/db/pg/pg-sync-db.mjs'
import { PANEL_STATUS_SYM } from '../../src/lib/http/respond.mjs'
import { getTestRedisUrl, openTestDatabase } from '../lib/pg-test-db.mjs'

const PANEL = 'https://panel.example.test'
const BASE = '/api/panel/crag-shop'
const SHOP = 'https://www.vm2api.org'
const PLAN_V1 = { sku: 'quarter', term: '3m', amount_minor: 59900, slot_limit: 10, name: '季卡 v1' }
const PLAN_V2 = { sku: 'quarter', term: '3m', amount_minor: 49900, slot_limit: 12, name: '季卡 v2' }
const CATALOG_V1 = {
  revision: 1,
  plans: [PLAN_V1],
  payment_methods: ['alipay'],
  presentation: { title: '订阅画布 v1', layout: { plan_columns: 2 } },
}
const CATALOG_V2 = {
  revision: 2,
  plans: [PLAN_V2],
  payment_methods: ['alipay', 'wxpay'],
  presentation: { title: '订阅画布 v2', layout: { plan_columns: 3 } },
}

function makeRes() {
  const headers = new Map()
  let status = null
  let headHeaders = null
  let ended = false
  return {
    headers,
    get status() {
      return status
    },
    get headHeaders() {
      return headHeaders
    },
    get ended() {
      return ended
    },
    setHeader(name, value) {
      headers.set(name.toLowerCase(), value)
    },
    writeHead(code, extraHeaders = null) {
      status = code
      headHeaders = extraHeaders
    },
    end() {
      ended = true
    },
  }
}

test('supplier.fetchPlans sends If-None-Match and short-circuits 304 without body parsing', async () => {
  const etag = '"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"'
  const seen = []
  let mode = '200'
  const supplier = createShopSupplier(async (url, init) => {
    const headers = new Headers(init.headers)
    seen.push({ url, ifNoneMatch: headers.get('if-none-match'), cacheControl: headers.get('cache-control') })
    if (mode === '304') {
      return new Response(null, { status: 304, headers: { ETag: etag } })
    }
    return new Response(JSON.stringify(CATALOG_V1), {
      status: 200,
      headers: { 'Content-Type': 'application/json', ETag: etag },
    })
  })

  const first = await supplier.fetchPlans()
  assert.equal(first.status, 'ok')
  assert.equal(first.etag, etag)
  assert.deepEqual(first.catalog, CATALOG_V1)

  mode = '304'
  const second = await supplier.fetchPlans({ ifNoneMatch: etag })
  assert.deepEqual(second, { status: 'not_modified', etag })
  assert.deepEqual(seen, [
    { url: `${SHOP}/shop/plans`, ifNoneMatch: null, cacheControl: 'no-store' },
    { url: `${SHOP}/shop/plans`, ifNoneMatch: etag, cacheControl: 'no-cache' },
  ])
})

test('crag-shop persists catalog canvas in DB, skips pull on matching hash, and survives restart/timeouts', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'crag-canvas-cache-'))
  const testDb = await openTestDatabase({ prefix: 'crag_canvas_cache' })
  let db = testDb.db
  let pgPool = testDb.pgPool
  const extraHandles = []
  const extraPools = []
  t.after(async () => {
    for (const h of extraHandles) {
      try {
        await h.close()
      } catch {}
    }
    for (const p of extraPools) {
      try {
        await p.end()
      } catch {}
    }
    await testDb.close()
    fs.rmSync(root, { recursive: true, force: true })
  })

  let now = 1_700_000_000_000
  let current = CATALOG_V1
  let mode = 'ok'
  let upstreamCalls = 0
  const seenIfNoneMatch = []

  const fetchMock = async (url, init) => {
    assert.equal(url, `${SHOP}/shop/plans`)
    upstreamCalls++
    const headers = new Headers(init.headers)
    const inm = headers.get('if-none-match')
    seenIfNoneMatch.push(inm)
    if (mode === 'timeout') {
      throw new DOMException('timed out', 'TimeoutError')
    }
    const etag = `"${catalogHash(current)}"`
    if (inm && inm === etag) {
      return new Response(null, { status: 304, headers: { ETag: etag } })
    }
    return new Response(JSON.stringify(current), {
      status: 200,
      headers: { 'Content-Type': 'application/json', ETag: etag },
    })
  }

  const makeHandler = () =>
    createCragShopHandler({
      getDb: () => db,
      getPgPool: () => pgPool,
      dataDir: root,
      publicBaseUrl: PANEL,
      json: (res, http, body) => ({ http, headers: res.headers, ...body }),
      readRawBody: (req) => req.raw,
      supplier: createShopSupplier(fetchMock),
      catalogCacheTtlMs: 60_000,
      nowMs: () => now,
    })

  let handle = makeHandler()
  const call = async (endpoint, { actor = {}, extraHeaders = {}, device = false } = {}) => {
    const prefix = device ? `${BASE}/device` : BASE
    const url = new URL(`${PANEL}${prefix}${endpoint}`)
    const res = makeRes()
    const req = {
      ...actor,
      method: 'GET',
      raw: Buffer.alloc(0),
      headers: {
        host: 'panel.example.test',
        origin: PANEL,
        'sec-fetch-site': 'same-origin',
        ...extraHeaders,
      },
    }
    const out = await handle(req, res, url, cragShopRoute('GET', url.pathname))
    return { out, res }
  }

  // 1. Cold start fetches once, returns catalog + catalog_hash + ETag, and saves to DB.
  const first = await call('/plans')
  const hash1 = catalogHash(CATALOG_V1)
  assert.equal(first.out.http, 200)
  assert.equal(first.out.data.catalog_hash, hash1)
  assert.deepEqual(first.out.data.plans, [PLAN_V1])
  assert.equal(first.res.headers.get('etag'), `"${hash1}"`)
  assert.equal(upstreamCalls, 1)

  // 2. Within TTL, repeat requests do NOT pull upstream at all.
  now += 5_000
  const cached = await call('/plans')
  assert.equal(cached.out.http, 200)
  assert.equal(cached.out.data.catalog_hash, hash1)
  assert.equal(upstreamCalls, 1)

  // 3. Matching ?hash= returns lightweight unchanged marker without sending full plans.
  const unchanged = await call(`/plans?hash=${hash1}`)
  assert.equal(unchanged.out.http, 200)
  assert.deepEqual(unchanged.out.data, { unchanged: true, catalog_hash: hash1 })
  assert.equal(upstreamCalls, 1)

  // 4. Matching HTTP If-None-Match returns 304 Not Modified with PANEL_STATUS_SYM & Cache-Control metadata.
  const notModified = await call('/plans', { extraHeaders: { 'if-none-match': `"${hash1}"` } })
  assert.equal(notModified.res.status, 304)
  assert.equal(notModified.res[PANEL_STATUS_SYM], 304)
  assert.equal(notModified.res.ended, true)
  assert.equal(notModified.res.headers.get('etag'), `"${hash1}"`)
  assert.equal(notModified.res.headers.get('cache-control'), 'private, no-cache')
  assert.equal(notModified.res.headHeaders?.ETag, `"${hash1}"`)
  assert.equal(notModified.res.headHeaders?.['Cache-Control'], 'private, no-cache')
  assert.equal(notModified.res.headers.get('x-snapshot-cache'), 'hit')
  assert.equal(upstreamCalls, 1)

  // 5. After TTL expires, SWR returns cached immediately and revalidates in background via If-None-Match -> 304.
  now += 65_000
  const swr = await call('/plans')
  assert.equal(swr.out.http, 200)
  assert.equal(swr.out.data.catalog_hash, hash1)
  await new Promise((resolve) => setTimeout(resolve, 20))
  assert.equal(upstreamCalls, 2)
  assert.equal(seenIfNoneMatch.at(-1), `"${hash1}"`)

  // 6. Restart simulation: reopen DB & handler while upstream is timing out -> still serves persisted cache immediately!
  const reopenedCfg = resolvePgConfig({ connectionString: testDb.schemaUrl })
  db = await createPgSyncDb(reopenedCfg)
  db.engine = 'postgres'
  extraHandles.push(db)
  pgPool = createPgPool(reopenedCfg, { maxOverride: 2 })
  extraPools.push(pgPool)
  mode = 'timeout'
  handle = makeHandler()
  const afterRestart = await call('/plans')
  assert.equal(afterRestart.out.http, 200)
  assert.equal(afterRestart.out.data.catalog_hash, hash1)
  assert.equal(afterRestart.out.data.presentation.title, '订阅画布 v1')
  await new Promise((resolve) => setTimeout(resolve, 20))

  // 7. Manual force refresh (?refresh=1) while upstream times out falls back to saved cache (stale: true) instead of 503.
  const forcedFallback = await call('/plans?refresh=1')
  assert.equal(forcedFallback.out.http, 200)
  assert.equal(forcedFallback.out.data.catalog_hash, hash1)
  assert.equal(forcedFallback.out.data.stale, true)

  // 8. When upstream recovers with a new catalog revision/hash, ?refresh=1 pulls the new canvas and updates persisted cache.
  mode = 'ok'
  current = CATALOG_V2
  const hash2 = catalogHash(CATALOG_V2)
  assert.notEqual(hash2, hash1)
  const updated = await call(`/plans?refresh=1&hash=${hash1}`)
  assert.equal(updated.out.http, 200)
  assert.equal(updated.out.data.catalog_hash, hash2)
  assert.equal(updated.out.data.presentation.title, '订阅画布 v2')
  assert.equal(updated.out.data.stale, undefined)
  assert.equal(seenIfNoneMatch.at(-1), `"${hash1}"`)

  // 9. Device /plans still mints checkout cookie and stamps PANEL_STATUS_SYM on 304.
  const deviceRes = await call('/plans', { device: true, extraHeaders: { 'if-none-match': `"${hash2}"` } })
  assert.equal(deviceRes.res.status, 304)
  assert.equal(deviceRes.res[PANEL_STATUS_SYM], 304)
  assert.match(String(deviceRes.res.headers.get('set-cookie') || ''), /^kin_crag_device_checkout=/)
})

test('concurrent cold-start /plans calls coalesce into one singleflight upstream fetch', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'crag-canvas-singleflight-'))
  const testDb = await openTestDatabase({ prefix: 'crag_canvas_sf' })
  t.after(async () => {
    await testDb.close()
    fs.rmSync(root, { recursive: true, force: true })
  })

  let upstreamCalls = 0
  let release
  const gate = new Promise((resolve) => {
    release = resolve
  })
  const handle = createCragShopHandler({
    getDb: () => ({
      engine: 'postgres',
      prepare() {
        throw new Error('unexpected sync db.prepare during async PG /plans')
      },
    }),
    getPgPool: () => testDb.pgPool,
    dataDir: root,
    publicBaseUrl: PANEL,
    json: (_, http, body) => ({ http, ...body }),
    readRawBody: (req) => req.raw,
    supplier: createShopSupplier(async () => {
      upstreamCalls++
      await gate
      return Response.json(CATALOG_V1)
    }),
  })

  const req = () => ({
    method: 'GET',
    raw: Buffer.alloc(0),
    headers: { host: 'panel.example.test' },
  })
  const url = new URL(`${PANEL}${BASE}/plans`)
  const pending = [
    handle(req(), makeRes(), url, 'plans'),
    handle(req(), makeRes(), url, 'plans'),
    handle(req(), makeRes(), url, 'plans'),
  ]
  release()
  const results = await Promise.all(pending)
  assert.equal(upstreamCalls, 1)
  for (const r of results) {
    assert.equal(r.http, 200)
    assert.equal(r.data.catalog_hash, catalogHash(CATALOG_V1))
  }
})

test('crag-shop /plans shares SWR catalog across instances via MultiTierCacheClient / Redis with 0 sync prepare', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'crag-canvas-shared-'))
  const redisUrl = getTestRedisUrl()
  const keyPrefix = `vm2api:testshop:${Date.now()}:`
  const clientA = new MultiTierCacheClient({
    redisConfig: redisUrl ? { url: redisUrl, keyPrefix } : null,
    cacheConfig: { enabled: true, defaultTtlMs: 60_000 },
  })
  const clientB = redisUrl
    ? new MultiTierCacheClient({
        redisConfig: { url: redisUrl, keyPrefix },
        cacheConfig: { enabled: true, defaultTtlMs: 60_000 },
      })
    : clientA
  if (redisUrl) {
    await clientA.connect()
    await clientB.connect()
  }
  t.after(async () => {
    await clientA.close().catch(() => {})
    if (clientB !== clientA) await clientB.close().catch(() => {})
    fs.rmSync(root, { recursive: true, force: true })
  })

  let now = 1_700_000_000_000
  let current = CATALOG_V1
  let callsA = 0
  let callsB = 0
  const noSyncDb = {
    engine: 'postgres',
    prepare() {
      throw new Error('unexpected sync prepare')
    },
  }
  const emptyPool = {
    async query() {
      return { rows: [], rowCount: 0 }
    },
  }
  const makeInstance = (cacheClient, onFetch) =>
    createCragShopHandler({
      getDb: () => noSyncDb,
      getPgPool: () => emptyPool,
      cacheClient,
      dataDir: root,
      publicBaseUrl: PANEL,
      json: (res, http, body) => ({ http, headers: res.headers, ...body }),
      readRawBody: (req) => req.raw,
      catalogCacheTtlMs: 60_000,
      nowMs: () => now,
      supplier: createShopSupplier(async () => {
        onFetch()
        return Response.json(current)
      }),
    })

  const handlerA = makeInstance(clientA, () => {
    callsA += 1
  })
  const handlerB = makeInstance(clientB, () => {
    callsB += 1
  })
  const url = new URL(`${PANEL}${BASE}/plans`)
  const req = () => ({ method: 'GET', raw: Buffer.alloc(0), headers: { host: 'panel.example.test' } })

  // Instance A populates shared cache.
  const first = await handlerA(req(), makeRes(), url, 'plans')
  assert.equal(first.http, 200)
  assert.equal(callsA, 1)
  assert.equal(callsB, 0)

  // Instance B hits shared cache (Redis L2 when configured, shared L1 otherwise) with 0 upstream calls.
  now += 10_000
  const second = await handlerB(req(), makeRes(), url, 'plans')
  assert.equal(second.http, 200)
  assert.equal(second.data.catalog_hash, catalogHash(CATALOG_V1))
  assert.equal(second.headers.get('x-snapshot-cache'), 'hit')
  assert.equal(callsB, 0)

  // After TTL expires, Instance B serves stale immediately and revalidates in background.
  current = CATALOG_V2
  now += 65_000
  const staleRes = await handlerB(req(), makeRes(), url, 'plans')
  assert.equal(staleRes.http, 200)
  assert.equal(staleRes.data.catalog_hash, catalogHash(CATALOG_V1))
  assert.equal(staleRes.headers.get('x-snapshot-cache'), 'stale')
  await new Promise((resolve) => setTimeout(resolve, 40))
  assert.equal(callsB, 1)

  // Next request on Instance A observes Instance B's refreshed catalog via shared cache without calling upstream.
  const refreshedOnA = await handlerA(req(), makeRes(), url, 'plans')
  assert.equal(refreshedOnA.http, 200)
  assert.equal(refreshedOnA.data.catalog_hash, catalogHash(CATALOG_V2))
  assert.equal(callsA, 1)
})
