import test, { before, after } from 'node:test'
import assert from 'node:assert/strict'
import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { seedCragFactory } from '../../../scripts/seed-crag.mjs'
import { cragV2Arch, syncSharedStoreCrag, verifyCragV2Tree } from '../../src/lib/vm/wrap-cli-runtime.mjs'
import { fixtureAuthority, seedEncryptedPackage } from '../../../../test/fixtures/crag-license.mjs'

const override = process.env.KIN_CRAG_V2_ROOT
before(() => {
  delete process.env.KIN_CRAG_V2_ROOT
})
after(() => {
  if (override == null) delete process.env.KIN_CRAG_V2_ROOT
  else process.env.KIN_CRAG_V2_ROOT = override
})

function fixture(t) {
  const base = fs.mkdtempSync(path.join(os.tmpdir(), 'crag-seed-'))
  t.after(() => fs.rmSync(base, { recursive: true, force: true }))
  const image = path.join(base, 'image')
  const source = seedEncryptedPackage(image)
  const root = path.join(base, 'installation')
  const imageRoot = path.join(image, 'share/crag')
  const destination = path.join(root, 'share/crag/kernels/v2', cragV2Arch())
  return { root, source, imageRoot, destination }
}

function tree(dir) {
  return fs
    .readdirSync(dir, { withFileTypes: true })
    .sort((a, b) => a.name.localeCompare(b.name))
    .map((entry) => {
      const file = path.join(dir, entry.name)
      return [entry.name, entry.isDirectory() ? tree(file) : fs.readFileSync(file)]
    })
}

test('empty installation receives the complete verified image package without a download selection or identity', {
  skip: cragV2Arch() !== 'amd64',
}, (t) => {
  const f = fixture(t)
  assert.equal(seedCragFactory(f.root, f.imageRoot).seeded, true)
  assert.equal(verifyCragV2Tree(f.destination).ok, true)
  assert.deepEqual(tree(f.destination), tree(f.source))
  assert.deepEqual(fs.readdirSync(path.dirname(f.destination)), ['amd64'])
  assert.equal(fs.existsSync(path.join(f.root, 'vms')), false)
})

test('existing factory and downloaded selection survive a different image issuer unchanged', {
  skip: cragV2Arch() !== 'amd64',
}, (t) => {
  const f = fixture(t)
  seedEncryptedPackage(f.root, { revision: 'existing' })
  const pointer = path.join(path.dirname(f.destination), 'current-amd64.json')
  const value = Buffer.from('{"package":"packages/amd64-operator-selection"}')
  fs.writeFileSync(pointer, value)
  const before = tree(path.dirname(f.destination))
  assert.equal(seedCragFactory(f.root, f.imageRoot).seeded, false)
  assert.deepEqual(tree(path.dirname(f.destination)), before)
})

test('tampered image package cannot publish a factory', { skip: cragV2Arch() !== 'amd64' }, (t) => {
  const f = fixture(t)
  fs.appendFileSync(path.join(f.source, 'crag-v2.payload.enc'), 'tampered')
  assert.throws(() => seedCragFactory(f.root, f.imageRoot), /crag_v2_hash_mismatch/)
  assert.equal(fs.existsSync(f.destination), false)
  assert.deepEqual(fs.readdirSync(path.dirname(f.destination)), [])
})

test('unsupported architecture and explicit package override leave the installation untouched', (t) => {
  const f = fixture(t)
  assert.equal(seedCragFactory(f.root, f.imageRoot, { arch: 'riscv64' }).reason, 'unsupported_arch')
  assert.equal(fs.existsSync(f.root), false)
  process.env.KIN_CRAG_V2_ROOT = f.source
  try {
    assert.equal(seedCragFactory(f.root, f.imageRoot, { arch: 'amd64' }).reason, 'custom_package')
    assert.equal(fs.existsSync(f.root), false)
  } finally {
    delete process.env.KIN_CRAG_V2_ROOT
  }
})

test('ARM64 factory seed isolates Claude and current from the amd64 store', (t) => {
  const base = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'crag-seed-arm64-amd64-slot-')))
  t.after(() => fs.rmSync(base, { recursive: true, force: true }))
  const image = path.join(base, 'image')
  const source = seedEncryptedPackage(image, { arch: 'arm64', softwareVersion: '6.0.39' })
  const root = path.join(base, 'installation')
  const imageRoot = path.join(image, 'share/crag')
  seedEncryptedPackage(image, { arch: 'amd64', softwareVersion: '6.0.39' })
  fs.mkdirSync(path.join(root, 'store'), { recursive: true })
  assert.equal(seedCragFactory(root, imageRoot, { arch: 'amd64' }).seeded, true)
  const current = path.join(root, 'store/claude/current')
  const before = fs.readFileSync(current)
  const previous = fs.readlinkSync(path.join(root, 'store/crag/current'))
  const arch = cragV2Arch({ arch: 'arm64', platform: 'linux', dockerDefaultPlatform: 'linux/amd64' })
  assert.equal(arch, 'arm64')
  const alias = path.join(root, 'store/arm64/claude')
  fs.mkdirSync(path.dirname(alias))
  fs.symlinkSync('../claude', alias)
  assert.throws(() => seedCragFactory(root, imageRoot, { arch }), /symlink/)
  assert.deepEqual(fs.readFileSync(current), before)
  fs.unlinkSync(alias)
  seedCragFactory(root, imageRoot, { arch })
  const destination = path.join(root, 'share/crag/kernels/v2/arm64')
  assert.equal(verifyCragV2Tree(destination, { arch: 'arm64' }).ok, true)
  assert.deepEqual(tree(destination), tree(source))
  assert.deepEqual(fs.readFileSync(current), before)
  assert.equal(fs.readlinkSync(path.join(root, 'store/crag/current')), previous)
  assert.equal(fs.readFileSync(path.join(root, 'store/arm64/claude/current')).readUInt16LE(18), 183)
})

function writable(dir) {
  if (!fs.existsSync(dir)) return
  try {
    fs.chmodSync(dir, 0o755)
  } catch {}
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, entry.name)
    if (entry.isSymbolicLink()) continue
    if (entry.isDirectory()) writable(p)
    else {
      try {
        fs.chmodSync(p, 0o644)
      } catch {}
    }
  }
}

test('same-issuer upgrade advances existing 6.0.5/2.1.321 host + shared store to 6.0.6/2.1.337 without downgrading newer versions', {
  skip: cragV2Arch() !== 'amd64' || process.platform === 'win32',
}, (t) => {
  const base = fs.mkdtempSync(path.join(os.tmpdir(), 'crag-seed-upgrade-'))
  t.after(() => {
    writable(base)
    fs.rmSync(base, { recursive: true, force: true })
  })
  const authority = fixtureAuthority(base)
  const root = path.join(base, 'installation')

  // Seed an existing 6.0.5 / 2.1.321 host with an active current-amd64.json pointer and shared store/.
  const oldFactory = seedEncryptedPackage(root, {
    authority,
    revision: '6.0.5',
    arch: 'amd64',
    softwareVersion: '6.0.5',
    claudeVersion: '2.1.321',
  })
  const cragV2Base = path.join(root, 'share/crag/kernels/v2')
  const oldPkgRel = `packages/amd64-${crypto.randomUUID()}`
  fs.mkdirSync(path.join(cragV2Base, 'packages'), { recursive: true })
  fs.cpSync(oldFactory, path.join(cragV2Base, oldPkgRel), { recursive: true })
  fs.writeFileSync(
    path.join(cragV2Base, 'current-amd64.json'),
    JSON.stringify({
      package: oldPkgRel,
      release: { tag: 'v6.0.5', version: '6.0.5', payload_tag: 'payload-2026.12.06-crag-6.0.5' },
      updated_at: '2026-12-06T00:00:00.000Z',
    }),
  )
  const initialStore = syncSharedStoreCrag(root, { arch: 'amd64', createIfMissing: true })
  assert.equal(initialStore.ok, true, initialStore.error)
  assert.equal(fs.readlinkSync(path.join(root, 'store/claude/current')), 'versions/2.1.321/claude')
  assert.equal(fs.readlinkSync(path.join(root, 'store/crag/current')), 'versions/6.0.5')

  // Build a newer 6.0.6 / 2.1.337 image signed by the exact same issuer.
  const img606Root = path.join(base, 'img-606')
  const img606Pkg = seedEncryptedPackage(img606Root, {
    authority,
    revision: '6.0.6',
    arch: 'amd64',
    softwareVersion: '6.0.6',
    claudeVersion: '2.1.337',
  })
  const manifest606Sha = crypto
    .createHash('sha256')
    .update(fs.readFileSync(path.join(img606Pkg, 'manifest.json')))
    .digest('hex')
  fs.mkdirSync(path.join(root, 'deploy'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'deploy/payload.json'),
    JSON.stringify({
      crag_release: 'payload-2026.12.07-crag-6.0.6',
      files: [{ path: 'share/crag/kernels/v2/amd64/manifest.json', sha256: manifest606Sha }],
    }),
  )

  const upgraded = seedCragFactory(root, path.join(img606Root, 'share/crag'), { arch: 'amd64' })
  assert.equal(upgraded.ok, true)
  assert.equal(upgraded.seeded, false)
  assert.equal(upgraded.upgraded, true)
  assert.equal(upgraded.changed, true)
  assert.equal(upgraded.store_changed, true)
  assert.equal(upgraded.version, '6.0.6')
  assert.equal(upgraded.claude_version, '2.1.337')
  assert.equal(upgraded.release?.payload_tag, 'payload-2026.12.07-crag-6.0.6')

  const ptrAfter = JSON.parse(fs.readFileSync(path.join(cragV2Base, 'current-amd64.json'), 'utf8'))
  assert.notEqual(ptrAfter.package, oldPkgRel)
  assert.equal(ptrAfter.release.version, '6.0.6')
  assert.equal(ptrAfter.release.payload_tag, 'payload-2026.12.07-crag-6.0.6')
  assert.equal(verifyCragV2Tree(path.join(cragV2Base, ptrAfter.package), { arch: 'amd64' }).ok, true)
  assert.equal(
    JSON.parse(fs.readFileSync(path.join(cragV2Base, 'amd64/manifest.json'), 'utf8')).officialClaude.version,
    '2.1.337',
  )
  assert.equal(fs.readlinkSync(path.join(root, 'store/claude/current')), 'versions/2.1.337/claude')
  assert.equal(fs.readlinkSync(path.join(root, 'store/claude/previous')), 'versions/2.1.321/claude')
  assert.equal(fs.readlinkSync(path.join(root, 'store/crag/current')), 'versions/6.0.6')
  assert.equal(fs.readlinkSync(path.join(root, 'store/crag/previous')), 'versions/6.0.5')

  // Idempotent re-run reports no change.
  const rerun = seedCragFactory(root, path.join(img606Root, 'share/crag'), { arch: 'amd64' })
  assert.equal(rerun.upgraded, false)
  assert.equal(rerun.changed, false)
  assert.equal(rerun.reason, 'up_to_date')

  // Operator advances manually to 6.0.7 -> older 6.0.6 image must NEVER downgrade it.
  const img607Root = path.join(base, 'img-607')
  const img607Pkg = seedEncryptedPackage(img607Root, {
    authority,
    revision: '6.0.7',
    arch: 'amd64',
    softwareVersion: '6.0.7',
    claudeVersion: '2.1.340',
  })
  const pkg607Rel = `packages/amd64-${crypto.randomUUID()}`
  fs.cpSync(img607Pkg, path.join(cragV2Base, pkg607Rel), { recursive: true })
  fs.writeFileSync(
    path.join(cragV2Base, 'current-amd64.json'),
    JSON.stringify({
      package: pkg607Rel,
      release: { tag: 'v6.0.7', version: '6.0.7' },
      updated_at: '2026-12-08T00:00:00.000Z',
    }),
  )
  const noDowngrade = seedCragFactory(root, path.join(img606Root, 'share/crag'), { arch: 'amd64' })
  assert.equal(noDowngrade.upgraded, false)
  assert.equal(noDowngrade.reason, 'current_newer')
  assert.equal(JSON.parse(fs.readFileSync(path.join(cragV2Base, 'current-amd64.json'), 'utf8')).package, pkg607Rel)
})

test('valid 6.0.5 host rejects a higher-version 6.0.6 image signed by a different issuer', {
  skip: cragV2Arch() !== 'amd64' || process.platform === 'win32',
}, (t) => {
  const base = fs.mkdtempSync(path.join(os.tmpdir(), 'crag-seed-issuer-guard-'))
  t.after(() => {
    writable(base)
    fs.rmSync(base, { recursive: true, force: true })
  })
  const issuerA = fixtureAuthority(path.join(base, 'issuer-a'))
  const issuerB = fixtureAuthority(path.join(base, 'issuer-b'))
  const root = path.join(base, 'installation')

  // Valid 6.0.5 / 2.1.321 host with valid UUID package pointer + shared store signed by issuer A.
  const oldFactory = seedEncryptedPackage(root, {
    authority: issuerA,
    revision: '6.0.5-a',
    arch: 'amd64',
    softwareVersion: '6.0.5',
    claudeVersion: '2.1.321',
  })
  const cragV2Base = path.join(root, 'share/crag/kernels/v2')
  const validPtrPkg = `packages/amd64-${crypto.randomUUID()}`
  fs.mkdirSync(path.join(cragV2Base, 'packages'), { recursive: true })
  fs.cpSync(oldFactory, path.join(cragV2Base, validPtrPkg), { recursive: true })
  fs.writeFileSync(
    path.join(cragV2Base, 'current-amd64.json'),
    JSON.stringify({
      package: validPtrPkg,
      release: { tag: 'v6.0.5', version: '6.0.5' },
      updated_at: '2026-12-06T00:00:00.000Z',
    }),
  )
  const storeInit = syncSharedStoreCrag(root, { arch: 'amd64', createIfMissing: true })
  assert.equal(storeInit.ok, true, storeInit.error)

  // Higher-version 6.0.6 / 2.1.337 image signed by a DIFFERENT issuer B.
  const imgOtherRoot = path.join(base, 'img-606-issuer-b')
  seedEncryptedPackage(imgOtherRoot, {
    authority: issuerB,
    revision: '6.0.6-b',
    arch: 'amd64',
    softwareVersion: '6.0.6',
    claudeVersion: '2.1.337',
  })

  const res = seedCragFactory(root, path.join(imgOtherRoot, 'share/crag'), { arch: 'amd64' })
  assert.equal(res.ok, true)
  assert.equal(res.seeded, false)
  assert.equal(res.upgraded, false)
  assert.equal(res.changed, false)
  assert.equal(res.reason, 'factory_exists')
  assert.equal(JSON.parse(fs.readFileSync(path.join(cragV2Base, 'current-amd64.json'), 'utf8')).package, validPtrPkg)
  assert.equal(
    JSON.parse(fs.readFileSync(path.join(cragV2Base, 'amd64/manifest.json'), 'utf8')).software_version,
    '6.0.5',
  )
  assert.equal(fs.readlinkSync(path.join(root, 'store/claude/current')), 'versions/2.1.321/claude')
  assert.equal(fs.readlinkSync(path.join(root, 'store/crag/current')), 'versions/6.0.5')
})
