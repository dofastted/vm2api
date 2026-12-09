import { test } from 'node:test'
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  slotBinCacheCopyScript,
  slotBinCacheDir,
  slotBinCacheStoreScript,
} from '../../src/lib/cluster/remote-slot-files.mjs'

function sh(script) {
  try {
    execFileSync('sh', ['-c', script], { stdio: 'pipe' })
    return 0
  } catch (error) {
    return error.status
  }
}

test('slot-bin cache: miss, store, verified hit, corrupt blob falls back', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'slot-bin-cache-'))
  try {
    const cache = slotBinCacheDir({ root })
    assert.equal(cache, `${root}/store/slot-bin-cache`)
    const a = path.join(root, 'vms/a/slot-bin/claude code')
    const b = path.join(root, 'vms/b/slot-bin/claude code')
    fs.mkdirSync(a, { recursive: true })
    fs.mkdirSync(b, { recursive: true })
    const data = crypto.randomBytes(2 * 1024 * 1024)
    const sha = crypto.createHash('sha256').update(data).digest('hex')
    fs.writeFileSync(`${a}/claude`, data)

    assert.equal(sh(slotBinCacheCopyScript(cache, sha, `${b}/claude`, 0o755)), 3)
    assert.equal(sh(slotBinCacheStoreScript(cache, sha, `${a}/claude`)), 0)
    assert.equal(sh(slotBinCacheCopyScript(cache, sha, `${b}/claude`, 0o750)), 0)
    assert.deepEqual(fs.readFileSync(`${b}/claude`), data)
    assert.equal(fs.statSync(`${b}/claude`).mode & 0o777, 0o750)

    fs.writeFileSync(`${cache}/${sha}`, 'corrupt')
    assert.equal(sh(slotBinCacheCopyScript(cache, sha, `${b}/other`, 0o755)), 3)
    assert.deepEqual(fs.readdirSync(b), ['claude'])
    // A stored blob is never replaced by a file whose content does not match its name.
    fs.rmSync(`${cache}/${sha}`)
    fs.writeFileSync(`${a}/claude`, 'tampered')
    assert.equal(sh(slotBinCacheStoreScript(cache, sha, `${a}/claude`)), 1)
    assert.deepEqual(fs.readdirSync(cache), [])
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('node crag-debian13 slots start their kernel through the guest agent, not systemd', async () => {
  const { usesAgentGuestKernel } = await import('../../src/lib/transport/rust-kernel-supervisor.mjs')
  assert.equal(
    usesAgentGuestKernel({ id: 'cf-a', runtime_type: 'kvm', kernel: 'crag-debian13', node_id: 'node-x' }),
    true,
  )
  assert.equal(usesAgentGuestKernel({ id: 'cf-b', runtime_type: 'kvm', kernel: 'crag-debian13' }), true)
  assert.equal(usesAgentGuestKernel({ id: 'cf-c', runtime_type: 'kvm', kernel: 'debian-12', node_id: 'node-x' }), false)
})
