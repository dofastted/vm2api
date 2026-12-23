import assert from 'node:assert/strict'
import { execFile, spawnSync } from 'node:child_process'
import crypto from 'node:crypto'
import { once } from 'node:events'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { promisify } from 'node:util'
import {
  CRAG_DEBIAN13_ASSETS,
  CRAG_DEBIAN13_CUSTOM_KERNEL_ASSETS,
  cragDebian13Files,
  isCragDebian13CustomKernelPinned,
  isCragDebian13Pinned,
} from '../../scripts/fetch-payload.mjs'

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..')

const FETCH_PAYLOAD_SCRIPT = path.join(REPO_ROOT, 'scripts', 'fetch-payload.mjs')

const execFileAsync = promisify(execFile)

const sha = (bytes) => crypto.createHash('sha256').update(bytes).digest('hex')

test('deploy/payload.json crag_debian13_release & scripts/fetch-payload.mjs enforce pure size+sha256 without extra crypto', async (t) => {
  const realManifest = JSON.parse(fs.readFileSync(path.join(REPO_ROOT, 'deploy', 'payload.json'), 'utf8'))
  assert.equal(realManifest.crag_authorization.product, 'crag-v2')
  assert.ok(realManifest.crag_debian13_release)
  assert.equal(isCragDebian13Pinned(realManifest), true)
  const pinnedOsFiles = cragDebian13Files(realManifest)
  const customPinned = isCragDebian13CustomKernelPinned(realManifest)
  assert.equal(
    pinnedOsFiles.length,
    CRAG_DEBIAN13_ASSETS.length + (customPinned ? CRAG_DEBIAN13_CUSTOM_KERNEL_ASSETS.length : 0),
  )
  assert.match(realManifest.crag_debian13_release.tag, /^payload-/)
  for (const name of CRAG_DEBIAN13_ASSETS) {
    const entry = realManifest.crag_debian13_release.assets[name]
    assert.ok(entry, `missing ${name}`)
    assert.deepEqual(Object.keys(entry).sort(), ['sha256', 'size'])
    assert.ok(Number.isInteger(entry.size) && entry.size > 0, `invalid size for ${name}`)
    assert.match(entry.sha256, /^[a-f0-9]{64}$/, `invalid sha256 for ${name}`)
  }
  if (customPinned) {
    const customAssets =
      realManifest.crag_debian13_release.custom_kernel?.assets || realManifest.crag_debian13_release.assets
    for (const name of CRAG_DEBIAN13_CUSTOM_KERNEL_ASSETS) {
      const entry = customAssets[name]
      assert.ok(entry, `missing custom kernel asset ${name}`)
      assert.deepEqual(Object.keys(entry).sort(), ['sha256', 'size'])
      assert.ok(Number.isInteger(entry.size) && entry.size > 0, `invalid size for ${name}`)
      assert.match(entry.sha256, /^[a-f0-9]{64}$/, `invalid sha256 for ${name}`)
    }
  }

  // Real HTTP download + --pin-crag-debian13 + --check + tamper fail-closed.
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'crag-d13-payload-'))
  t.after(() => fs.rmSync(tmp, { recursive: true, force: true }))
  const srcDest = path.join(tmp, 'src-dest')
  const dlDest = path.join(tmp, 'dl-dest')
  const osDir = path.join(srcDest, 'share', 'os', 'crag-debian13')
  fs.mkdirSync(osDir, { recursive: true })
  const assetData = {
    'kin-kvm-debian-13.erofs': Buffer.from('erofs-image-bytes-fixture'),
    vmlinuz: Buffer.from('linux-6.12-vmlinuz-fixture'),
    'initrd.img': Buffer.from('initrd-image-fixture'),
  }
  for (const [name, bytes] of Object.entries(assetData)) {
    fs.writeFileSync(path.join(osDir, name), bytes)
  }

  const testManifestPath = path.join(tmp, 'payload.json')
  fs.writeFileSync(testManifestPath, JSON.stringify({ repo: 'dofastted/vm2api', release: 'r1', files: [] }, null, 2))

  // 1. Pin local plaintext assets by size + sha256 only.
  const pinned = spawnSync(
    process.execPath,
    [FETCH_PAYLOAD_SCRIPT, '--manifest', testManifestPath, '--dest', srcDest, '--pin-crag-debian13', 'os-tag-1'],
    { encoding: 'utf8' },
  )
  assert.equal(pinned.status, 0, pinned.stderr)
  const pinnedManifest = JSON.parse(fs.readFileSync(testManifestPath, 'utf8'))
  assert.equal(isCragDebian13Pinned(pinnedManifest), true)
  assert.equal(pinnedManifest.crag_debian13_release.tag, 'os-tag-1')
  assert.equal(pinnedManifest.crag_debian13_release.assets.vmlinuz.size, assetData.vmlinuz.length)
  assert.equal(pinnedManifest.crag_debian13_release.assets.vmlinuz.sha256, sha(assetData.vmlinuz))

  // 2. Serve assets over local HTTP and fetch + verify size + sha256.
  let serveCorrupt = false
  const server = http.createServer((req, res) => {
    const assetName = path.posix.basename(req.url || '')
    if (!Object.hasOwn(assetData, assetName)) {
      res.writeHead(404).end('not found')
      return
    }
    const body = serveCorrupt && assetName === 'vmlinuz' ? Buffer.from('CORRUPT') : assetData[assetName]
    res.writeHead(200).end(body)
  })
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  t.after(() => server.close())
  const baseUrl = `http://127.0.0.1:${server.address().port}`

  const fetched = await execFileAsync(
    process.execPath,
    [FETCH_PAYLOAD_SCRIPT, '--manifest', testManifestPath, '--dest', dlDest, '--crag-debian13'],
    { encoding: 'utf8', env: { ...process.env, VM2API_PAYLOAD_BASE_URL: baseUrl } },
  )
  assert.match(fetched.stdout, /payload ready/)
  for (const [name, bytes] of Object.entries(assetData)) {
    assert.deepEqual(fs.readFileSync(path.join(dlDest, 'share', 'os', 'crag-debian13', name)), bytes)
  }

  // 3. Offline --check passes on clean files, fails closed on 1-byte tamper.
  const checkOk = spawnSync(
    process.execPath,
    [FETCH_PAYLOAD_SCRIPT, '--manifest', testManifestPath, '--dest', dlDest, '--check', '--crag-debian13'],
    { encoding: 'utf8' },
  )
  assert.equal(checkOk.status, 0, checkOk.stderr)

  const vmlinuzPath = path.join(dlDest, 'share', 'os', 'crag-debian13', 'vmlinuz')
  fs.writeFileSync(vmlinuzPath, Buffer.from('tampered-vmlinuz-bytes!!'))
  const checkTampered = spawnSync(
    process.execPath,
    [FETCH_PAYLOAD_SCRIPT, '--manifest', testManifestPath, '--dest', dlDest, '--check', '--crag-debian13'],
    { encoding: 'utf8' },
  )
  assert.equal(checkTampered.status, 1)

  // 4. Corrupt server response fails closed during fetch without writing target file.
  serveCorrupt = true
  const badDest = path.join(tmp, 'bad-dl')
  await assert.rejects(
    () =>
      execFileAsync(
        process.execPath,
        [FETCH_PAYLOAD_SCRIPT, '--manifest', testManifestPath, '--dest', badDest, '--crag-debian13'],
        { encoding: 'utf8', env: { ...process.env, VM2API_PAYLOAD_BASE_URL: baseUrl } },
      ),
    (err) => err.code !== 0,
  )
  assert.equal(fs.existsSync(path.join(badDest, 'share', 'os', 'crag-debian13', 'vmlinuz')), false)
})
