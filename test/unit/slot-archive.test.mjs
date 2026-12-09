import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  CREDENTIAL_FILE,
  packageGaps,
  pruneSlotArchives,
  redactSlotRecord,
  writeSlotArchive,
} from '../../src/lib/vm/slot-archive.mjs'

const pkg = (extra = {}) => ({
  type: 'vm2api-vm-package',
  vm: { name: 'x' },
  credential: { platform: 'anthropic', export: { accounts: [{ credentials: { refresh_token: 'rt' } }] } },
  environment: { computer_files: { 'system/machine-id': { encoding: 'utf8', data: 'm' } } },
  ...extra,
})

const tmp = () => fs.mkdtempSync(path.join(os.tmpdir(), 'slot-archive-'))

test('package gaps: only what the slot had and the package lacks', () => {
  assert.deepEqual(packageGaps(pkg(), { credential: true, fingerprint: true }), [])
  assert.deepEqual(packageGaps(pkg({ credential: null }), { credential: true }), ['credential'])
  assert.deepEqual(
    packageGaps(pkg({ credential: null }), { credential: false }),
    [],
    'nothing expected, nothing missing',
  )
  assert.deepEqual(packageGaps(pkg({ environment: null }), { fingerprint: true }), ['fingerprint'])
  // vm.fingerprint alone is not the fingerprint directory.
  assert.deepEqual(packageGaps(pkg({ environment: { fingerprint: { device_id: 'd' } } }), { fingerprint: true }), [
    'fingerprint',
  ])
  assert.deepEqual(packageGaps({ type: 'other' }), ['package'])
  assert.deepEqual(
    packageGaps(pkg({ credential: { platform: 'openai', accounts: [{ id: 'a' }] } }), { credential: true }),
    [],
  )
})

test('record keeps no token or proxy password', () => {
  const r = redactSlotRecord({
    id: 'cf-1',
    claude: { email: 'a@b.c', access_token: 'at', refresh_token: 'rt' },
    proxy: { id: 'px-1', password: 'pw', url: 'socks5://u:pw@1.2.3.4:1080', username: 'u' },
  })
  const text = JSON.stringify(r)
  for (const secret of ['"at"', '"rt"', '"pw"', 'u:pw@']) assert.ok(!text.includes(secret), secret)
  assert.equal(r.claude.email, 'a@b.c')
  assert.equal(r.proxy.username, 'u')
})

test('writeSlotArchive: plain 0600 package in a 0700 dir, read back, gaps recorded; the drill verifies it', () => {
  const root = tmp()
  try {
    const at = Date.UTC(2026, 11, 9, 1, 2, 3)
    const w = writeSlotArchive({
      root,
      vm: { id: 'cf-1', claude: { refresh_token: 'rt' } },
      pkg: pkg({ credential: null }),
      retiredAt: at,
      record: { retire: { run_id: 'r' } },
      expect: { credential: true },
    })
    assert.equal(w.ok, true, JSON.stringify(w))
    assert.equal(w.dir, path.join(root, '20261209', `cf-1-${at}`))
    assert.deepEqual(w.missing, ['credential'])
    const file = path.join(w.dir, CREDENTIAL_FILE)
    assert.equal(fs.statSync(file).mode & 0o777, 0o600)
    assert.equal(fs.statSync(w.dir).mode & 0o777, 0o700)
    assert.equal(fs.statSync(root).mode & 0o777, 0o700)
    const rec = JSON.parse(fs.readFileSync(path.join(w.dir, 'record.json'), 'utf8'))
    assert.equal(rec.sha256, w.sha256)
    assert.equal(rec.vm.claude.refresh_token, '[redacted]')
    assert.deepEqual(rec.missing, ['credential'])
    // Rerun of the same retirement rewrites the same dir.
    const again = writeSlotArchive({ root, vm: { id: 'cf-1' }, pkg: pkg(), retiredAt: at })
    assert.equal(again.dir, w.dir)
    assert.deepEqual(again.missing, [])
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('writeSlotArchive reports a write it cannot do instead of throwing', () => {
  const root = tmp()
  try {
    fs.writeFileSync(path.join(root, 'file'), 'x')
    const w = writeSlotArchive({
      root: path.join(root, 'file', 'slots'),
      vm: { id: 'cf-1' },
      pkg: pkg(),
      retiredAt: Date.now(),
    })
    assert.equal(w.ok, false)
    assert.ok(w.code)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('prune: a whole archive after 180 days, then oldest-first under the size cap', () => {
  const root = tmp()
  try {
    const day = 86_400_000
    const now = Date.UTC(2026, 11, 9)
    const mk = (id, ageDays) => writeSlotArchive({ root, vm: { id }, pkg: pkg(), retiredAt: now - ageDays * day }).dir
    const old200 = mk('cf-old200', 200)
    const old100 = mk('cf-old100', 100)
    const fresh = mk('cf-fresh', 1)
    pruneSlotArchives({ root, now })
    assert.equal(fs.existsSync(old200), false, 'expired: package and record go together')
    assert.equal(fs.existsSync(path.join(old100, 'record.json')), true)
    assert.equal(fs.existsSync(path.join(old100, CREDENTIAL_FILE)), true)
    const capped = pruneSlotArchives({ root, now, maxBytes: fs.statSync(path.join(fresh, CREDENTIAL_FILE)).size * 3 })
    assert.deepEqual(
      capped.removed.map((r) => r.why),
      ['max_bytes'],
    )
    assert.equal(fs.existsSync(old100), false, 'the oldest goes first')
    assert.equal(fs.existsSync(fresh), true)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})
