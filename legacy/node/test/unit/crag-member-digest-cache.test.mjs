import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  flushMemberDigestCacheForTest,
  memberDigestCacheFile,
  resetMemberDigestCacheForTest,
  verifyCragV2Tree,
} from '../../src/lib/vm/wrap-cli-runtime.mjs'
import { seedEncryptedPackage } from '../../../../test/fixtures/crag-license.mjs'

function setup(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'crag-digest-cache-'))
  const cacheFile = path.join(root, 'data', 'cache', 'crag-member-digests.json')
  const saved = {
    file: process.env.KIN_CRAG_DIGEST_CACHE_FILE,
    pkg: process.env.KIN_CRAG_V2_ROOT,
  }
  delete process.env.KIN_CRAG_V2_ROOT
  process.env.KIN_CRAG_DIGEST_CACHE_FILE = cacheFile
  resetMemberDigestCacheForTest()
  t.after(() => {
    resetMemberDigestCacheForTest()
    for (const [k, v] of [
      ['KIN_CRAG_DIGEST_CACHE_FILE', saved.file],
      ['KIN_CRAG_V2_ROOT', saved.pkg],
    ]) {
      if (v == null) delete process.env[k]
      else process.env[k] = v
    }
    fs.rmSync(root, { recursive: true, force: true })
  })
  const pkg = seedEncryptedPackage(root)
  return { root, pkg, cacheFile }
}

function readCache(file) {
  return JSON.parse(fs.readFileSync(file, 'utf8'))
}

function pickMember(entries) {
  const members = Object.keys(entries)
  return members.find((m) => m.endsWith(`${path.sep}crag-v2`)) || members[0]
}

test('cache file follows KIN_DATA_DIR and can be turned off', () => {
  assert.equal(memberDigestCacheFile({}), '')
  assert.equal(memberDigestCacheFile({ KIN_DATA_DIR: '/d' }), path.join('/d', 'cache', 'crag-member-digests.json'))
  assert.equal(
    memberDigestCacheFile({
      KIN_DATA_DIR: '/d',
      KIN_CRAG_DIGEST_CACHE_FILE: 'off',
    }),
    '',
  )
  assert.equal(memberDigestCacheFile({ KIN_CRAG_DIGEST_CACHE_FILE: '/x.json' }), '/x.json')
})

test('a new process reuses persisted digests instead of rehashing members', (t) => {
  const { pkg, cacheFile } = setup(t)
  assert.equal(verifyCragV2Tree(pkg).ok, true)
  flushMemberDigestCacheForTest()
  const saved = readCache(cacheFile)
  assert.equal(saved.v, 1)
  assert.ok(Object.keys(saved.entries).length > 0)

  // Poison one persisted digest but keep its stat key: a fresh controller trusts the persisted
  // entry instead of rehashing, so verification now reports the mismatch.
  const victim = pickMember(saved.entries)
  saved.entries[victim].digest = 'f'.repeat(64)
  fs.writeFileSync(cacheFile, JSON.stringify(saved))
  resetMemberDigestCacheForTest()
  const poisoned = verifyCragV2Tree(pkg)
  assert.equal(poisoned.ok, false)
  assert.equal(poisoned.code, 'crag_v2_hash_mismatch')
})

test('a rewritten member is rehashed even when a persisted entry exists', (t) => {
  const { pkg, cacheFile } = setup(t)
  assert.equal(verifyCragV2Tree(pkg).ok, true)
  flushMemberDigestCacheForTest()
  const saved = readCache(cacheFile)
  const victim = pickMember(saved.entries)
  saved.entries[victim].digest = 'f'.repeat(64)
  fs.writeFileSync(cacheFile, JSON.stringify(saved))
  // Same bytes, new inode and ctime: the persisted key no longer matches, so the member is hashed again.
  const body = fs.readFileSync(victim)
  const mode = fs.statSync(victim).mode
  fs.rmSync(victim)
  fs.writeFileSync(victim, body, { mode })
  resetMemberDigestCacheForTest()
  assert.equal(verifyCragV2Tree(pkg).ok, true)
})

test('corrupt or foreign cache files are ignored', (t) => {
  const { pkg, cacheFile } = setup(t)
  fs.mkdirSync(path.dirname(cacheFile), { recursive: true })
  fs.writeFileSync(cacheFile, '{not json')
  resetMemberDigestCacheForTest()
  assert.equal(verifyCragV2Tree(pkg).ok, true)
  fs.writeFileSync(cacheFile, JSON.stringify({ v: 99, entries: {} }))
  resetMemberDigestCacheForTest()
  assert.equal(verifyCragV2Tree(pkg).ok, true)
})

test('members that disappeared are dropped when the cache is written', (t) => {
  const { root, pkg, cacheFile } = setup(t)
  const copy = path.join(root, 'copy')
  fs.cpSync(pkg, copy, { recursive: true })
  assert.equal(verifyCragV2Tree(pkg).ok, true)
  assert.equal(verifyCragV2Tree(copy).ok, true)
  fs.rmSync(copy, { recursive: true, force: true })
  flushMemberDigestCacheForTest()
  const members = Object.keys(readCache(cacheFile).entries)
  assert.ok(members.length > 0)
  assert.ok(members.every((m) => !m.startsWith(copy + path.sep)))
})

// A poisoned persisted digest (right stat key, wrong digest) is only ever trusted when every rule that
// guards it holds. Each case below breaks exactly one rule, so verification must hash the member again.
function poisonPersisted(t, edit = () => {}) {
  const ctx = setup(t)
  assert.equal(verifyCragV2Tree(ctx.pkg).ok, true)
  flushMemberDigestCacheForTest()
  const saved = readCache(ctx.cacheFile)
  const victim = pickMember(saved.entries)
  saved.entries[victim].digest = 'f'.repeat(64)
  edit(saved, saved.entries[victim])
  fs.writeFileSync(ctx.cacheFile, JSON.stringify(saved))
  resetMemberDigestCacheForTest()
  return { ...ctx, victim }
}

test('a change of ctime alone (same inode, size and mtime) invalidates a persisted digest', (t) => {
  const { pkg, victim } = poisonPersisted(t)
  const before = fs.lstatSync(victim)
  const link = `${victim}.ctime-probe`
  fs.linkSync(victim, link)
  fs.rmSync(link)
  const after = fs.lstatSync(victim)
  assert.equal(after.ino, before.ino)
  assert.equal(after.size, before.size)
  assert.equal(after.mtimeMs, before.mtimeMs)
  assert.notEqual(after.ctimeMs, before.ctimeMs, 'this filesystem must bump ctime on link/unlink')
  assert.equal(verifyCragV2Tree(pkg).ok, true)
})

test('a persisted entry with a malformed digest is ignored', (t) => {
  const { pkg } = poisonPersisted(t, (_saved, entry) => {
    entry.digest = 'not-a-sha256'
  })
  assert.equal(verifyCragV2Tree(pkg).ok, true)
})

test('a persisted entry with a non-integer size is ignored', (t) => {
  const { pkg } = poisonPersisted(t, (_saved, entry) => {
    entry.size = '12'
  })
  assert.equal(verifyCragV2Tree(pkg).ok, true)
})

test('a persisted cache of another version is ignored even when its entries look valid', (t) => {
  const { pkg } = poisonPersisted(t, (saved) => {
    saved.v = 2
  })
  assert.equal(verifyCragV2Tree(pkg).ok, true)
})

test('the persisted cache file is private to its owner', (t) => {
  const { pkg, cacheFile } = setup(t)
  assert.equal(verifyCragV2Tree(pkg).ok, true)
  flushMemberDigestCacheForTest()
  assert.equal(fs.statSync(cacheFile).mode & 0o077, 0, 'no group/other access to the digest cache')
})
