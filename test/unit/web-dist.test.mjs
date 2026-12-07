import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { test } from 'node:test'
import zlib from 'node:zlib'
import { clearWebDistCache, shouldSkipWebDistPath, tryServeWebDist } from '../../src/lib/http/web-dist.mjs'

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

test('serves Vite index at /console and assets from web/dist', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-web-'))
  const dist = path.join(root, 'web', 'dist', 'assets')
  fs.mkdirSync(dist, { recursive: true })
  fs.writeFileSync(path.join(root, 'web', 'dist', 'index.html'), '<!doctype html><title>ok</title>')
  fs.writeFileSync(path.join(dist, 'app.js'), 'console.log(1)')

  const html = mockRes()
  assert.equal(tryServeWebDist(html, root, '/console'), true)
  assert.equal(html.status, 200)
  assert.match(String(html.headers['content-type']), /text\/html/)
  assert.match(String(html.body), /ok/)

  const js = mockRes()
  assert.equal(tryServeWebDist(js, root, '/assets/app.js'), true)
  assert.equal(js.status, 200)
  assert.match(String(js.headers['content-type']), /javascript/)
})

test('caches hashed assets forever but never the index or unhashed files', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-web-cache-'))
  const dist = path.join(root, 'web', 'dist')
  fs.mkdirSync(path.join(dist, 'assets'), { recursive: true })
  fs.mkdirSync(path.join(dist, 'model-icons'), { recursive: true })
  fs.writeFileSync(path.join(dist, 'index.html'), 'x')
  fs.writeFileSync(path.join(dist, 'assets', 'index-Ab12.js'), 'x')
  fs.writeFileSync(path.join(dist, 'model-icons', 'openai.svg'), '<svg/>')

  const serve = (p) => {
    const res = mockRes()
    assert.equal(tryServeWebDist(res, root, p), true)
    return res.headers['cache-control']
  }
  assert.equal(serve('/console'), 'no-store')
  assert.equal(serve('/cc'), 'no-store')
  assert.equal(serve('/cc/'), 'no-store')
  assert.equal(serve('/index.html'), 'no-store')
  assert.match(serve('/assets/index-Ab12.js'), /immutable/)
  assert.doesNotMatch(serve('/model-icons/openai.svg'), /immutable/)
})

test('rejects missing dist, traversal, and /health', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-web-empty-'))
  assert.equal(tryServeWebDist(mockRes(), root, '/console'), false)

  fs.mkdirSync(path.join(root, 'web', 'dist'), { recursive: true })
  fs.writeFileSync(path.join(root, 'web', 'dist', 'index.html'), 'x')
  assert.equal(tryServeWebDist(mockRes(), root, '/health'), false)
  assert.equal(tryServeWebDist(mockRes(), root, '/../package.json'), false)
})

test('serves the documented /cc entry as the console index', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-web-cc-'))
  fs.mkdirSync(path.join(root, 'web', 'dist'), { recursive: true })
  fs.writeFileSync(path.join(root, 'web', 'dist', 'index.html'), '<!doctype html><title>cc</title>')
  for (const entry of ['/cc', '/cc/', '/console', '/console/']) {
    const res = mockRes()
    assert.equal(tryServeWebDist(res, root, entry), true, entry)
    assert.equal(res.status, 200)
    assert.match(String(res.headers['content-type']), /text\/html/)
    assert.equal(res.headers['cache-control'], 'no-store')
    assert.match(String(res.body), /cc/)
  }
  assert.equal(tryServeWebDist(mockRes(), root, '/cc%'), false)
  assert.equal(tryServeWebDist(mockRes(), root, '/cc%ZZ'), false)
})

test('shouldSkipWebDistPath skips API/health paths with zero statSync calls', (t) => {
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
    assert.equal(tryServeWebDist(mockRes(), root, p), false, p)
  }
  assert.equal(statSpy.mock.calls.length, 0)
  assert.equal(readdirSpy.mock.calls.length, 0)
  assert.equal(shouldSkipWebDistPath('/console'), false)
  assert.equal(shouldSkipWebDistPath('/cc'), false)
  assert.equal(shouldSkipWebDistPath('/assets/app.js'), false)
  assert.equal(shouldSkipWebDistPath('/healthy-icon.svg'), false)
})

test('caches web/dist in memory with ETag 304, gzip negotiation, and zero disk I/O on repeat hits/misses', (t) => {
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
  assert.equal(tryServeWebDist(first, root, '/assets/bundle-1234.js'), true)
  assert.equal(first.status, 200)
  assert.equal(first.body.toString('utf8'), jsPayload)
  assert.ok(first.headers.etag, 'ETag header must be set')
  assert.equal(first.headers.vary, 'Accept-Encoding')

  // Subsequent hits, 304s, gzip responses, misses, and traversals perform ZERO disk I/O.
  const statSpy = t.mock.method(fs, 'statSync')
  const readSpy = t.mock.method(fs, 'readFileSync')
  const readdirSpy = t.mock.method(fs, 'readdirSync')

  const notMod = mockRes()
  assert.equal(
    tryServeWebDist(notMod, root, '/assets/bundle-1234.js', { headers: { 'if-none-match': first.headers.etag } }),
    true,
  )
  assert.equal(notMod.status, 304)
  assert.equal(notMod.body, undefined)

  const gz = mockRes()
  assert.equal(
    tryServeWebDist(gz, root, '/assets/bundle-1234.js', { headers: { 'accept-encoding': 'br, gzip;q=0.8' } }),
    true,
  )
  assert.equal(gz.status, 200)
  assert.equal(gz.headers['content-encoding'], 'gzip')
  assert.equal(zlib.gunzipSync(gz.body).toString('utf8'), jsPayload)

  const noGz = mockRes()
  assert.equal(
    tryServeWebDist(noGz, root, '/assets/bundle-1234.js', { headers: { 'accept-encoding': 'gzip;q=0' } }),
    true,
  )
  assert.equal(noGz.status, 200)
  assert.equal(noGz.headers['content-encoding'], undefined)
  assert.equal(noGz.body.toString('utf8'), jsPayload)

  const png = mockRes()
  assert.equal(tryServeWebDist(png, root, '/tiny.png', { headers: { 'accept-encoding': 'gzip' } }), true)
  assert.equal(png.status, 200)
  assert.equal(png.headers['content-encoding'], undefined)

  assert.equal(tryServeWebDist(mockRes(), root, '/assets/missing-file.js'), false)
  assert.equal(tryServeWebDist(mockRes(), root, '/%2e%2e/package.json'), false)
  assert.equal(tryServeWebDist(mockRes(), root, '/assets/../../package.json'), false)

  assert.equal(statSpy.mock.calls.length, 0)
  assert.equal(readSpy.mock.calls.length, 0)
  assert.equal(readdirSpy.mock.calls.length, 0)
})
