import test, { after } from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

test('payload.json versioned CRAG assets are named after the pinned release version', () => {
  // The loader, encrypted payload and manifest are the only assets whose release names embed the version;
  // forgetting to rename one while bumping the pin points fetch-payload at the previous release's file.
  const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')
  const payload = JSON.parse(fs.readFileSync(path.join(root, 'deploy/payload.json'), 'utf8'))
  const version = /^payload-\d{4}\.\d{2}\.\d{2}-crag-(\d+\.\d+\.\d+)$/.exec(payload.crag_release)?.[1]
  assert.ok(version, `unexpected crag_release tag ${payload.crag_release}`)
  const assetFor = (file) => payload.files.find((entry) => entry.path === `share/crag/kernels/v2/amd64/${file}`)?.asset
  assert.equal(assetFor('crag-v2'), `crag-v2-amd64-v${version}-crag-v2`)
  assert.equal(assetFor('crag-v2.payload.enc'), `crag-v2-amd64-v${version}-crag-v2.payload.enc`)
  assert.equal(assetFor('manifest.json'), `crag-v2-amd64-v${version}-manifest.json`)
})
