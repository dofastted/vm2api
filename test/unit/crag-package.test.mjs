import test from 'node:test'
import assert from 'node:assert/strict'
import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { pipeline } from 'node:stream/promises'
import { createGunzip, gzipSync } from 'node:zlib'
import { extractCragArchive, verifyCragV2Tree } from '../../scripts/lib/crag-package.mjs'
import { seedEncryptedPackage } from '../fixtures/crag-package.mjs'

// The release build trusts these checks before it publishes CRAG kernels (scripts/fetch-payload.mjs).
const ASSET = 'crag-v2-licensed-amd64.tar.gz'
const sha256 = (body) => crypto.createHash('sha256').update(body).digest('hex')

function tempDir(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'crag-package-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  return root
}
function seed(t) {
  return seedEncryptedPackage(tempDir(t), { arch: 'amd64' })
}
function rewriteManifest(dir, mutate) {
  const file = path.join(dir, 'manifest.json')
  const manifest = JSON.parse(fs.readFileSync(file, 'utf8'))
  mutate(manifest)
  fs.writeFileSync(file, JSON.stringify(manifest))
}
function patchElf(dir, rel) {
  const file = path.join(dir, rel)
  const body = fs.readFileSync(file)
  body.writeUInt16LE(183, 18)
  fs.writeFileSync(file, body)
  rewriteManifest(dir, (m) => {
    m.sha256[rel] = sha256(body)
  })
}

const CLAUDE = 'claude-code-2.1.321/claude'
const invalidPackages = [
  ['bad hash', 'crag_v2_hash_mismatch', (dir) => rewriteManifest(dir, (m) => (m.sha256['crag-v2'] = '0'.repeat(64)))],
  ['declared architecture', 'crag_v2_arch_mismatch', (dir) => rewriteManifest(dir, (m) => (m.arch = 'arm64'))],
  ['worker machine', 'crag_v2_arch_mismatch', (dir) => patchElf(dir, 'crag-v2')],
  ['Claude machine', 'crag_v2_arch_mismatch', (dir) => patchElf(dir, CLAUDE)],
  [
    'non ELF worker',
    'crag_v2_elf_invalid',
    (dir) => {
      fs.writeFileSync(path.join(dir, 'crag-v2'), 'not an ELF')
      rewriteManifest(dir, (m) => (m.sha256['crag-v2'] = sha256('not an ELF')))
    },
  ],
  [
    'unsafe path',
    'crag_v2_manifest_invalid',
    (dir) => rewriteManifest(dir, (m) => (m.sha256['../x'] = '0'.repeat(64))),
  ],
  [
    'noncanonical path',
    'crag_v2_manifest_invalid',
    (dir) => rewriteManifest(dir, (m) => (m.sha256['./crag-v2'] = m.sha256['crag-v2'])),
  ],
  ['unhashed member', 'crag_v2_hash_mismatch', (dir) => fs.writeFileSync(path.join(dir, 'unlisted'), 'extra')],
  ['missing hashed member', 'crag_v2_hash_mismatch', (dir) => fs.unlinkSync(path.join(dir, CLAUDE))],
  [
    'unbundled Claude',
    'crag_v2_manifest_invalid',
    (dir) => {
      fs.unlinkSync(path.join(dir, CLAUDE))
      rewriteManifest(dir, (m) => delete m.sha256[CLAUDE])
    },
  ],
  ['non-native runtime', 'crag_v2_manifest_invalid', (dir) => rewriteManifest(dir, (m) => (m.runtime = 'node'))],
  ['wrong entrypoint', 'crag_v2_manifest_invalid', (dir) => rewriteManifest(dir, (m) => (m.entrypoint = 'w.mjs'))],
  ['nonexecutable worker', 'crag_v2_elf_invalid', (dir) => fs.chmodSync(path.join(dir, 'crag-v2'), 0o644)],
  [
    'symlink member',
    'crag_v2_symlink',
    (dir) => {
      fs.unlinkSync(path.join(dir, CLAUDE))
      fs.symlinkSync('../crag-v2', path.join(dir, CLAUDE))
    },
  ],
  [
    'symlink root',
    'crag_v2_symlink',
    (dir) => {
      fs.renameSync(dir, `${dir}.real`)
      fs.symlinkSync(`${dir}.real`, dir)
    },
  ],
]

test('a signed bundled package passes and is bound to the pinned issuer and payload keys', (t) => {
  const dir = seed(t)
  const manifest = JSON.parse(fs.readFileSync(path.join(dir, 'manifest.json'), 'utf8'))
  const pins = {
    arch: 'amd64',
    expectedIssuerPublicKeyId: manifest.authorization.public_key_id,
    expectedPayloadKeyId: manifest.payload.key_id,
  }
  assert.equal(verifyCragV2Tree(dir, pins).ok, true)
  for (const pin of ['expectedIssuerPublicKeyId', 'expectedPayloadKeyId']) {
    assert.equal(verifyCragV2Tree(dir, { ...pins, [pin]: '0'.repeat(64) }).code, 'crag_v2_identity_mismatch', pin)
  }
})

for (const [label, code, mutate] of invalidPackages) {
  test(`CRAG package check rejects ${label}`, (t) => {
    const dir = seed(t)
    mutate(dir)
    const result = verifyCragV2Tree(dir, { arch: 'amd64' })
    assert.equal(result.ok, false)
    assert.equal(result.code, code)
  })
}

function tarRecord({ name, body, type = '0', link = '', mode = 0o644 }) {
  const header = Buffer.alloc(512)
  header.write(name, 0, 100)
  const octal = (offset, count, value) => header.write(value.toString(8).padStart(count - 1, '0') + '\0', offset, count)
  octal(100, 8, mode)
  octal(108, 8, 0)
  octal(116, 8, 0)
  octal(124, 12, body.length)
  octal(136, 12, 0)
  header.fill(32, 148, 156)
  header.write(type, 156, 1)
  header.write(link, 157, 100)
  header.write('ustar\0', 257, 6)
  header.write('00', 263, 2)
  const sum = header.reduce((total, value) => total + value, 0)
  header.write(sum.toString(8).padStart(6, '0') + '\0 ', 148, 8)
  return Buffer.concat([header, body, Buffer.alloc((512 - (body.length % 512)) % 512)])
}
function archive(dir, mutate = (rows) => rows) {
  const rows = []
  const visit = (prefix) => {
    for (const name of fs.readdirSync(path.join(dir, prefix)).sort()) {
      const rel = prefix ? `${prefix}/${name}` : name
      const stat = fs.statSync(path.join(dir, rel))
      if (stat.isDirectory()) visit(rel)
      else rows.push({ name: rel, body: fs.readFileSync(path.join(dir, rel)), mode: stat.mode & 0o777 })
    }
  }
  visit('')
  return gzipSync(Buffer.concat([...mutate(rows).map(tarRecord), Buffer.alloc(1024)]))
}
async function extract(t, bytes) {
  const root = tempDir(t)
  const file = path.join(root, ASSET)
  fs.writeFileSync(file, bytes)
  const stage = path.join(root, 'stage')
  fs.mkdirSync(stage)
  await pipeline(fs.createReadStream(file), createGunzip(), ...extractCragArchive(stage, ASSET))
  return stage
}

test('the release archive extracts to a tree that passes the check', async (t) => {
  const stage = await extract(t, archive(seed(t)))
  assert.equal(verifyCragV2Tree(stage, { arch: 'amd64' }).ok, true)
})

const prefixed = (rows, prefix) => rows.map((row) => ({ ...row, name: `${prefix}/${row.name}` }))
const invalidArchives = [
  ['an arbitrary root directory', (rows) => prefixed(rows, 'other-root')],
  ['a path that climbs out', (rows) => prefixed(rows, 'crag-v2-licensed-amd64/..')],
  ['mixed roots', (rows) => rows.map((row, i) => (i ? { ...row, name: `crag-v2-licensed-amd64/${row.name}` } : row))],
  ['a link member', (rows) => [...rows, { name: 'kernel.json.example', body: Buffer.alloc(0), type: '2', link: '/x' }]],
  ['an unexpected member', (rows) => [...rows, { name: 'extra.sh', body: Buffer.from('x') }]],
  ['a duplicate member', (rows) => [...rows, rows[0]]],
]

for (const [label, mutate] of invalidArchives) {
  test(`the release archive is refused with ${label}`, async (t) => {
    await assert.rejects(extract(t, archive(seed(t), mutate)), { code: 'crag_v2_archive_invalid' })
  })
}
