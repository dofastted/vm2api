import assert from 'node:assert/strict'
import fs from 'node:fs'
import fsp from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { test } from 'node:test'
import zlib from 'node:zlib'
import {
  clearWebDistCache,
  getWebDistCacheStats,
  shouldSkipWebDistPath,
  tryServeWebDist,
} from '../../src/lib/http/web-dist.mjs'

function mockRes() {
  return {
    status: 0,
    headers: null,
    body: null,
    writeHead(status, headers) {
      this.status = status
      this.headers = headers
    },
    end(body) {
      this.body = body
    },
  }
}

test('serves Vite index at /console and assets from web/dist', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-web-'))
  t.after(() => {
    clearWebDistCache(root)
    fs.rmSync(root, { recursive: true, force: true })
  })
  const dist = path.join(root, 'web', 'dist', 'assets')
  fs.mkdirSync(dist, { recursive: true })
  fs.writeFileSync(path.join(root, 'web', 'dist', 'index.html'), '<!doctype html><title>ok</title>')
  fs.writeFileSync(path.join(dist, 'app.js'), 'console.log(1)')

  const html = mockRes()
  assert.equal(await tryServeWebDist(html, root, '/console'), true)
  assert.equal(html.status, 200)
  assert.match(String(html.headers['content-type']), /text\/html/)
  assert.match(String(html.body), /ok/)

  const js = mockRes()
  assert.equal(await tryServeWebDist(js, root, '/assets/app.js'), true)
  assert.equal(js.status, 200)
  assert.match(String(js.headers['content-type']), /javascript/)
})

test('caches hashed assets forever but never the index or unhashed files', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-web-cache-'))
  t.after(() => {
    clearWebDistCache(root)
    fs.rmSync(root, { recursive: true, force: true })
  })
  const dist = path.join(root, 'web', 'dist')
  fs.mkdirSync(path.join(dist, 'assets'), { recursive: true })
  fs.mkdirSync(path.join(dist, 'model-icons'), { recursive: true })
  fs.writeFileSync(path.join(dist, 'index.html'), 'x')
  fs.writeFileSync(path.join(dist, 'assets', 'index-Ab12.js'), 'x')
  fs.writeFileSync(path.join(dist, 'model-icons', 'openai.svg'), '<svg/>')

  const serve = async (p) => {
    const res = mockRes()
    assert.equal(await tryServeWebDist(res, root, p), true)
    return res.headers['cache-control']
  }
  assert.equal(await serve('/console'), 'no-store')
  assert.equal(await serve('/cc'), 'no-store')
  assert.equal(await serve('/cc/'), 'no-store')
  assert.equal(await serve('/index.html'), 'no-store')
  assert.match(await serve('/assets/index-Ab12.js'), /immutable/)
  assert.doesNotMatch(await serve('/model-icons/openai.svg'), /immutable/)
})

test('rejects missing dist, traversal, and /health', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-web-empty-'))
  t.after(() => {
    clearWebDistCache(root)
    fs.rmSync(root, { recursive: true, force: true })
  })
  assert.equal(await tryServeWebDist(mockRes(), root, '/console'), false)

  fs.mkdirSync(path.join(root, 'web', 'dist'), { recursive: true })
  fs.writeFileSync(path.join(root, 'web', 'dist', 'index.html'), 'x')
  assert.equal(await tryServeWebDist(mockRes(), root, '/health'), false)
  assert.equal(await tryServeWebDist(mockRes(), root, '/../package.json'), false)
})

test('serves the documented /cc entry as the console index', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-web-cc-'))
  t.after(() => {
    clearWebDistCache(root)
    fs.rmSync(root, { recursive: true, force: true })
  })
  fs.mkdirSync(path.join(root, 'web', 'dist'), { recursive: true })
  fs.writeFileSync(path.join(root, 'web', 'dist', 'index.html'), '<!doctype html><title>cc</title>')
  for (const entry of ['/cc', '/cc/', '/console', '/console/']) {
    const res = mockRes()
    assert.equal(await tryServeWebDist(res, root, entry), true, entry)
    assert.equal(res.status, 200)
    assert.match(String(res.headers['content-type']), /text\/html/)
    assert.equal(res.headers['cache-control'], 'no-store')
    assert.match(String(res.body), /cc/)
  }
  assert.equal(await tryServeWebDist(mockRes(), root, '/cc%'), false)
  assert.equal(await tryServeWebDist(mockRes(), root, '/cc%ZZ'), false)
})

test('shouldSkipWebDistPath skips API/health paths with zero statSync calls', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-web-skip-'))
  t.after(() => {
    clearWebDistCache(root)
    fs.rmSync(root, { recursive: true, force: true })
  })
  fs.mkdirSync(path.join(root, 'web', 'dist'), { recursive: true })
  fs.writeFileSync(path.join(root, 'web', 'dist', 'index.html'), '<!doctype html>')

  const statSpy = t.mock.method(fs, 'statSync')
  const readdirSpy = t.mock.method(fs, 'readdirSync')
  for (const p of [
    '/',
    '/health',
    '/healthz',
    '/v1/messages',
    '/v1beta/models',
    '/api/panel/status',
    '/internal/health',
    '/admin/keys',
  ]) {
    assert.equal(shouldSkipWebDistPath(p), true, p)
    assert.equal(await tryServeWebDist(mockRes(), root, p), false, p)
  }
  assert.equal(statSpy.mock.calls.length, 0)
  assert.equal(readdirSpy.mock.calls.length, 0)
  assert.equal(shouldSkipWebDistPath('/console'), false)
  assert.equal(shouldSkipWebDistPath('/cc'), false)
  assert.equal(shouldSkipWebDistPath('/assets/app.js'), false)
  assert.equal(shouldSkipWebDistPath('/healthy-icon.svg'), false)
})

test('caches web/dist in memory with ETag 304, gzip negotiation, and zero disk I/O on repeat hits/misses', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-web-mem-'))
  t.after(() => {
    clearWebDistCache(root)
    fs.rmSync(root, { recursive: true, force: true })
  })
  const dist = path.join(root, 'web', 'dist')
  fs.mkdirSync(path.join(dist, 'assets'), { recursive: true })
  const jsPayload = 'export const banner = "' + 'vm2api-console-asset-'.repeat(40) + '";\n'
  fs.writeFileSync(path.join(dist, 'index.html'), '<!doctype html><title>mem</title>')
  fs.writeFileSync(path.join(dist, 'assets', 'bundle-1234.js'), jsPayload)
  fs.writeFileSync(path.join(dist, 'tiny.png'), Buffer.from([0x89, 0x50, 0x4e, 0x47]))

  // Prime in-memory cache once.
  const first = mockRes()
  assert.equal(await tryServeWebDist(first, root, '/assets/bundle-1234.js'), true)
  assert.equal(first.status, 200)
  assert.equal(first.body.toString('utf8'), jsPayload)
  assert.ok(first.headers.etag, 'ETag header must be set')
  assert.equal(first.headers.vary, 'Accept-Encoding')

  // Subsequent hits, 304s, gzip responses, misses, and traversals perform ZERO sync disk I/O.
  const statSpy = t.mock.method(fs, 'statSync')
  const readSpy = t.mock.method(fs, 'readFileSync')
  const readdirSpy = t.mock.method(fs, 'readdirSync')

  const notMod = mockRes()
  assert.equal(
    await tryServeWebDist(notMod, root, '/assets/bundle-1234.js', { headers: { 'if-none-match': first.headers.etag } }),
    true,
  )
  assert.equal(notMod.status, 304)
  assert.equal(notMod.body, undefined)

  const gz = mockRes()
  assert.equal(
    await tryServeWebDist(gz, root, '/assets/bundle-1234.js', { headers: { 'accept-encoding': 'br, gzip;q=0.8' } }),
    true,
  )
  assert.equal(gz.status, 200)
  assert.equal(gz.headers['content-encoding'], 'gzip')
  assert.equal(zlib.gunzipSync(gz.body).toString('utf8'), jsPayload)

  const noGz = mockRes()
  assert.equal(
    await tryServeWebDist(noGz, root, '/assets/bundle-1234.js', { headers: { 'accept-encoding': 'gzip;q=0' } }),
    true,
  )
  assert.equal(noGz.status, 200)
  assert.equal(noGz.headers['content-encoding'], undefined)
  assert.equal(noGz.body.toString('utf8'), jsPayload)

  const png = mockRes()
  assert.equal(await tryServeWebDist(png, root, '/tiny.png', { headers: { 'accept-encoding': 'gzip' } }), true)
  assert.equal(png.status, 200)
  assert.equal(png.headers['content-encoding'], undefined)

  assert.equal(await tryServeWebDist(mockRes(), root, '/assets/missing-file.js'), false)
  assert.equal(await tryServeWebDist(mockRes(), root, '/%2e%2e/package.json'), false)
  assert.equal(await tryServeWebDist(mockRes(), root, '/assets/../../package.json'), false)

  assert.equal(statSpy.mock.calls.length, 0)
  assert.equal(readSpy.mock.calls.length, 0)
  assert.equal(readdirSpy.mock.calls.length, 0)
})

test('cold load uses async fs/zlib only, negotiates br/gzip for >1024B assets, and handles HEAD', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-web-async-'))
  t.after(() => {
    clearWebDistCache(root)
    fs.rmSync(root, { recursive: true, force: true })
  })
  const dist = path.join(root, 'web', 'dist', 'assets')
  fs.mkdirSync(dist, { recursive: true })
  const bigJs = 'export const data = "' + 'vm2api-brotli-asset-chunk-'.repeat(120) + '";\n'
  fs.writeFileSync(path.join(dist, 'app-9999.js'), bigJs)

  const statSyncSpy = t.mock.method(fs, 'statSync')
  const readSyncSpy = t.mock.method(fs, 'readFileSync')
  const readdirSyncSpy = t.mock.method(fs, 'readdirSync')
  const gzipSyncSpy = t.mock.method(zlib, 'gzipSync')
  const brSyncSpy = t.mock.method(zlib, 'brotliCompressSync')

  const br = mockRes()
  assert.equal(
    await tryServeWebDist(br, root, '/assets/app-9999.js', {
      method: 'GET',
      headers: { 'accept-encoding': 'gzip, br' },
    }),
    true,
  )
  assert.equal(br.status, 200)
  assert.equal(br.headers['content-encoding'], 'br')
  assert.equal(br.headers.vary, 'Accept-Encoding')
  assert.equal(Number(br.headers['content-length']), br.body.byteLength)
  assert.equal(zlib.brotliDecompressSync(br.body).toString('utf8'), bigJs)

  assert.equal(statSyncSpy.mock.calls.length, 0)
  assert.equal(readSyncSpy.mock.calls.length, 0)
  assert.equal(readdirSyncSpy.mock.calls.length, 0)
  assert.equal(gzipSyncSpy.mock.calls.length, 0)
  assert.equal(brSyncSpy.mock.calls.length, 0)

  const gz = mockRes()
  assert.equal(
    await tryServeWebDist(gz, root, '/assets/app-9999.js', { headers: { 'accept-encoding': 'br;q=0.5, gzip;q=0.9' } }),
    true,
  )
  assert.equal(gz.headers['content-encoding'], 'gzip')
  assert.equal(Number(gz.headers['content-length']), gz.body.byteLength)
  assert.equal(zlib.gunzipSync(gz.body).toString('utf8'), bigJs)

  const plain = mockRes()
  assert.equal(
    await tryServeWebDist(plain, root, '/assets/app-9999.js', { headers: { 'accept-encoding': 'br;q=0, gzip;q=0' } }),
    true,
  )
  assert.equal(plain.headers['content-encoding'], undefined)
  assert.equal(Number(plain.headers['content-length']), Buffer.byteLength(bigJs, 'utf8'))
  assert.equal(plain.body.toString('utf8'), bigJs)

  const head = mockRes()
  assert.equal(
    await tryServeWebDist(head, root, '/assets/app-9999.js', { method: 'HEAD', headers: { 'accept-encoding': 'br' } }),
    true,
  )
  assert.equal(head.status, 200)
  assert.equal(head.headers['content-encoding'], 'br')
  assert.equal(Number(head.headers['content-length']), br.body.byteLength)
  assert.equal(head.body, undefined)
})

test('prefers fresh precompressed .br/.gz sidecars, ignores stale or escaping sidecars', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-web-sidecar-'))
  const outside = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-web-outside-'))
  t.after(() => {
    clearWebDistCache(root)
    fs.rmSync(root, { recursive: true, force: true })
    fs.rmSync(outside, { recursive: true, force: true })
  })
  const dist = path.join(root, 'web', 'dist', 'assets')
  fs.mkdirSync(dist, { recursive: true })
  const srcText = 'export const s = "' + 'sidecar-source-content-'.repeat(80) + '";\n'
  const srcPath = path.join(dist, 'chunk-1.js')
  fs.writeFileSync(srcPath, srcText)
  const sentinelBr = zlib.brotliCompressSync(Buffer.from('/* precompressed-br */'))
  const sentinelGz = zlib.gzipSync(Buffer.from('/* precompressed-gz */'))
  fs.writeFileSync(`${srcPath}.br`, sentinelBr)
  fs.writeFileSync(`${srcPath}.gz`, sentinelGz)

  const brRes = mockRes()
  assert.equal(await tryServeWebDist(brRes, root, '/assets/chunk-1.js', { headers: { 'accept-encoding': 'br' } }), true)
  assert.deepEqual(brRes.body, sentinelBr)

  const gzRes = mockRes()
  assert.equal(
    await tryServeWebDist(gzRes, root, '/assets/chunk-1.js', { headers: { 'accept-encoding': 'gzip' } }),
    true,
  )
  assert.deepEqual(gzRes.body, sentinelGz)

  // Stale sidecar (>1s older than source) must be ignored in favor of fresh dynamic compression.
  clearWebDistCache(root)
  const srcStat = fs.statSync(srcPath)
  const staleSec = srcStat.mtimeMs / 1000 - 10
  fs.utimesSync(`${srcPath}.br`, staleSec, staleSec)
  const freshBr = mockRes()
  assert.equal(
    await tryServeWebDist(freshBr, root, '/assets/chunk-1.js', { headers: { 'accept-encoding': 'br' } }),
    true,
  )
  assert.equal(zlib.brotliDecompressSync(freshBr.body).toString('utf8'), srcText)

  // Sidecar symlink escaping web/dist must be ignored.
  clearWebDistCache(root)
  const outsideBr = path.join(outside, 'secret.br')
  fs.writeFileSync(outsideBr, sentinelBr)
  fs.unlinkSync(`${srcPath}.br`)
  fs.symlinkSync(outsideBr, `${srcPath}.br`)
  const safeBr = mockRes()
  assert.equal(
    await tryServeWebDist(safeBr, root, '/assets/chunk-1.js', { headers: { 'accept-encoding': 'br' } }),
    true,
  )
  assert.equal(zlib.brotliDecompressSync(safeBr.body).toString('utf8'), srcText)
})

test('revalidates unhashed files on rebuild/delete and skips stat for hashed assets inside TTL', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-web-reval-'))
  t.after(() => {
    clearWebDistCache(root)
    fs.rmSync(root, { recursive: true, force: true })
  })
  const dist = path.join(root, 'web', 'dist')
  fs.mkdirSync(path.join(dist, 'assets'), { recursive: true })
  const indexPath = path.join(dist, 'index.html')
  const assetPath = path.join(dist, 'assets', 'main-abc1.js')
  fs.writeFileSync(indexPath, '<!doctype html><title>v1</title>')
  fs.writeFileSync(assetPath, 'console.log("v1")')

  const h1 = mockRes()
  assert.equal(await tryServeWebDist(h1, root, '/console'), true)
  assert.match(h1.body.toString('utf8'), /v1/)

  // Unchanged index.html does not re-read disk content.
  const readSpy = t.mock.method(fsp, 'readFile')
  const h1Repeat = mockRes()
  assert.equal(await tryServeWebDist(h1Repeat, root, '/console'), true)
  assert.equal(h1Repeat.headers.etag, h1.headers.etag)
  assert.equal(readSpy.mock.calls.length, 0)

  // Rebuild modifying index.html serves new body and ETag immediately.
  fs.writeFileSync(indexPath, '<!doctype html><title>v2-rebuilt</title>')
  const futureSec = Date.now() / 1000 + 5
  fs.utimesSync(indexPath, futureSec, futureSec)
  const h2 = mockRes()
  assert.equal(await tryServeWebDist(h2, root, '/console'), true)
  assert.match(h2.body.toString('utf8'), /v2-rebuilt/)
  assert.notEqual(h2.headers.etag, h1.headers.etag)

  // Deleting index.html evicts cache entry and returns false.
  fs.unlinkSync(indexPath)
  assert.equal(await tryServeWebDist(mockRes(), root, '/console'), false)

  // Hashed asset performs 0 stat and 0 readFile within hashedRevalidateMs, and reloads when TTL=0.
  assert.equal(await tryServeWebDist(mockRes(), root, '/assets/main-abc1.js'), true)
  const statSpy = t.mock.method(fsp, 'stat')
  const readBefore = readSpy.mock.calls.length
  assert.equal(await tryServeWebDist(mockRes(), root, '/assets/main-abc1.js'), true)
  assert.equal(statSpy.mock.calls.length, 0)
  assert.equal(readSpy.mock.calls.length, readBefore)

  fs.writeFileSync(assetPath, 'console.log("v2-reloaded")')
  fs.utimesSync(assetPath, futureSec + 5, futureSec + 5)
  const reloaded = mockRes()
  assert.equal(
    await tryServeWebDist(reloaded, root, '/assets/main-abc1.js', undefined, { hashedRevalidateMs: 0 }),
    true,
  )
  assert.match(reloaded.body.toString('utf8'), /v2-reloaded/)
})

test('enforces LRU byte/entry caps, skips caching oversized single files, blocks symlink escape, and coalesces concurrent loads', async (t) => {
  clearWebDistCache()
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-web-lru-'))
  const outside = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-web-escape-'))
  t.after(() => {
    clearWebDistCache(root)
    fs.rmSync(root, { recursive: true, force: true })
    fs.rmSync(outside, { recursive: true, force: true })
  })
  const dist = path.join(root, 'web', 'dist', 'assets')
  fs.mkdirSync(dist, { recursive: true })
  fs.writeFileSync(path.join(dist, 'a.png'), Buffer.alloc(100, 1))
  fs.writeFileSync(path.join(dist, 'b.png'), Buffer.alloc(100, 2))
  fs.writeFileSync(path.join(dist, 'c.png'), Buffer.alloc(100, 3))
  fs.writeFileSync(path.join(dist, 'huge.png'), Buffer.alloc(400, 9))

  const secretPath = path.join(outside, 'secret.txt')
  fs.writeFileSync(secretPath, 'top-secret')
  fs.symlinkSync(secretPath, path.join(dist, 'escape.txt'))
  assert.equal(await tryServeWebDist(mockRes(), root, '/assets/escape.txt'), false)

  const limits = { maxCacheBytes: 220, maxCacheEntries: 2, maxSingleEntryBytes: 150 }
  assert.equal(await tryServeWebDist(mockRes(), root, '/assets/a.png', undefined, limits), true)
  assert.equal(await tryServeWebDist(mockRes(), root, '/assets/b.png', undefined, limits), true)
  // Touch a.png so b.png becomes oldest.
  assert.equal(await tryServeWebDist(mockRes(), root, '/assets/a.png', undefined, limits), true)
  assert.equal(await tryServeWebDist(mockRes(), root, '/assets/c.png', undefined, limits), true)

  const statsAfterLru = getWebDistCacheStats()
  assert.equal(statsAfterLru.entries, 2)
  assert.ok(statsAfterLru.bytes <= limits.maxCacheBytes)

  // Oversized single entry is still served but not stored and does not evict existing entries.
  const hugeRes = mockRes()
  assert.equal(await tryServeWebDist(hugeRes, root, '/assets/huge.png', undefined, limits), true)
  assert.equal(hugeRes.body.byteLength, 400)
  assert.deepEqual(getWebDistCacheStats(), statsAfterLru)

  // a.png stays cached (0 readFile), whereas evicted b.png must reload from disk.
  const readSpy = t.mock.method(fsp, 'readFile')
  assert.equal(await tryServeWebDist(mockRes(), root, '/assets/a.png', undefined, limits), true)
  assert.equal(readSpy.mock.calls.length, 0)
  assert.equal(await tryServeWebDist(mockRes(), root, '/assets/b.png', undefined, limits), true)
  assert.equal(readSpy.mock.calls.length, 1)

  // Concurrent cold requests coalesce via singleflight (1 readFile call).
  clearWebDistCache(root)
  const beforeSf = readSpy.mock.calls.length
  const results = await Promise.all([
    tryServeWebDist(mockRes(), root, '/assets/a.png'),
    tryServeWebDist(mockRes(), root, '/assets/a.png'),
    tryServeWebDist(mockRes(), root, '/assets/a.png'),
  ])
  assert.deepEqual(results, [true, true, true])
  assert.equal(readSpy.mock.calls.length - beforeSf, 1)
})

test('clearWebDistCache evicts in-flight singleflight loads so post-clear requests read fresh disk data', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-web-clear-inflight-'))
  t.after(() => {
    clearWebDistCache(root)
    fs.rmSync(root, { recursive: true, force: true })
  })
  const dist = path.join(root, 'web', 'dist', 'assets')
  fs.mkdirSync(dist, { recursive: true })
  const target = path.join(dist, 'live.txt')
  fs.writeFileSync(target, 'v1-before-clear')

  const origReadFile = fsp.readFile.bind(fsp)
  let releaseFirstRead = null
  let firstReadStarted = null
  const startedPromise = new Promise((resolve) => {
    firstReadStarted = resolve
  })
  let callCount = 0
  const readMock = t.mock.method(fsp, 'readFile', async (...args) => {
    callCount += 1
    if (callCount === 1) {
      const buf = await origReadFile(...args)
      firstReadStarted()
      await new Promise((resolve) => {
        releaseFirstRead = resolve
      })
      return buf
    }
    return origReadFile(...args)
  })

  try {
    const res1 = mockRes()
    const flight1 = tryServeWebDist(res1, root, '/assets/live.txt')
    await startedPromise

    fs.writeFileSync(target, 'v2-after-clear')
    clearWebDistCache(root)

    const res2 = mockRes()
    const ok2 = await tryServeWebDist(res2, root, '/assets/live.txt')
    assert.equal(ok2, true)
    assert.equal(res2.body.toString('utf8'), 'v2-after-clear')

    releaseFirstRead()
    await flight1
    assert.equal(res1.body.toString('utf8'), 'v1-before-clear')

    const res3 = mockRes()
    assert.equal(await tryServeWebDist(res3, root, '/assets/live.txt'), true)
    assert.equal(res3.body.toString('utf8'), 'v2-after-clear')
  } finally {
    if (releaseFirstRead) releaseFirstRead()
    readMock.mock.restore()
  }
})
