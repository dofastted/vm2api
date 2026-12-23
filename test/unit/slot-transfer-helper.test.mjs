import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { execFileSync, spawnSync } from 'node:child_process'
import { fileURLToPath } from 'node:url'

const helper = fileURLToPath(new URL('../../crates/control-plane/vm2-cluster/assets/slot-transfer.py', import.meta.url))

test('SSH helper round-trips a sparse cold disk, credentials, metadata and normal links; excludes transient run data', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'slot-transfer-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const source = path.join(root, 'source'),
    target = path.join(root, 'target')
  for (const name of ['kvm', 'claude', 'cli-home', 'run', 'slot-bin'])
    fs.mkdirSync(path.join(source, name), { recursive: true })
  const disk = path.join(source, 'kvm/disk.qcow2')
  const fd = fs.openSync(disk, 'wx', 0o600)
  fs.writeSync(fd, Buffer.from('disk start'), 0, 10, 0)
  fs.writeSync(fd, Buffer.from('disk end'), 0, 8, 8 * 1024 ** 2)
  fs.closeSync(fd)
  fs.writeFileSync(path.join(source, 'claude/credentials.json'), 'synthetic-test-only', { mode: 0o600 })
  fs.writeFileSync(path.join(source, 'run/kernel.json'), 'transient')
  fs.symlinkSync('../claude/credentials.json', path.join(source, 'cli-home/credentials'))
  const stream = execFileSync('python3', [helper, 'send', source], { maxBuffer: 16 * 1024 ** 2, timeout: 30_000 })
  const receipt = JSON.parse(
    execFileSync('python3', [helper, 'receive', target, 'test-owner'], { input: stream, timeout: 30_000 }),
  )
  assert.deepEqual(fs.readFileSync(path.join(target, 'kvm/disk.qcow2')), fs.readFileSync(disk))
  assert.equal(fs.readlinkSync(path.join(target, 'cli-home/credentials')), '../claude/credentials.json')
  assert.equal(fs.readFileSync(path.join(target, 'cli-home/credentials'), 'utf8'), 'synthetic-test-only')
  assert.equal(fs.statSync(path.join(target, 'claude/credentials.json')).mode & 0o777, 0o600)
  assert.deepEqual(fs.readdirSync(path.join(target, 'run')), [])
  assert.equal(receipt.sha256.length, 64)
  const published = path.join(root, 'published')
  execFileSync('python3', [helper, 'publish', target, published, 'test-owner'])
  execFileSync('python3', [helper, 'remove', published, 'test-owner'])
  assert.equal(fs.existsSync(published), false)
})

test('ordinary interrupted transfer removes its own partial staging directory', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'slot-transfer-interrupted-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const target = path.join(root, 'partial')
  const result = spawnSync('python3', [helper, 'receive', target, 'test-owner'], {
    input: Buffer.alloc(0),
    timeout: 5000,
  })
  assert.notEqual(result.status, 0)
  assert.equal(fs.existsSync(target), false)
})
