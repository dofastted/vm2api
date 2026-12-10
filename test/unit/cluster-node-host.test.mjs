import test from 'node:test'
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import {
  NODE_HOST_COMMAND,
  NODE_HOST_COMMAND_DARWIN,
  diskFigures,
  parseNodeHost,
} from '../../src/lib/cluster/node-host.mjs'

const SAMPLE = [
  'ncpu 2',
  'load 0.50 0.40 0.30 1/234 5678',
  'MemTotal:        2000000 kB',
  'MemAvailable:     500000 kB',
  'cg 300000000 100000000',
  'cg 50000000 ',
  '',
].join('\n')

test('parseNodeHost uses the local host column scale', () => {
  assert.deepEqual(parseNodeHost(SAMPLE), {
    cpu_count: 2,
    load1: 0.5,
    load5: 0.4,
    load15: 0.3,
    cpu_pct: 25,
    mem_total: 2_048_000_000,
    mem_used: 1_536_000_000,
    mem_pct: 75,
    containers_mem: 250_000_000,
    disk_total: null,
    disk_used: null,
    disk_pct: null,
  })
})

test('parseNodeHost reads the df line on df scale (reserved blocks are not free)', () => {
  // 100 GiB disk, 30 GiB used, 65 GiB available (5 GiB reserved for root).
  const host = parseNodeHost(`${SAMPLE}disk 104857600 31457280 68157440\n`)
  assert.equal(host.disk_total, 100 * 1024 ** 3)
  assert.equal(host.disk_used, 30 * 1024 ** 3)
  assert.equal(host.disk_pct, 31.6)
})

test('parseNodeHost keeps host stats when the df line is garbage', () => {
  const host = parseNodeHost(`${SAMPLE}disk - - -\n`)
  assert.equal(host.cpu_count, 2)
  assert.equal(host.disk_pct, null)
})

test('diskFigures rejects empty or impossible readings', () => {
  assert.deepEqual(diskFigures(null), { disk_total: null, disk_used: null, disk_pct: null })
  assert.equal(diskFigures(10, 0, 0).disk_pct, null)
  assert.equal(diskFigures(10, -1, 5).disk_pct, null)
  assert.equal(diskFigures(10, 5, 5).disk_pct, 50)
})

test('both host scripts print a disk line', () => {
  assert.match(NODE_HOST_COMMAND, /df -Pk \//)
  assert.match(NODE_HOST_COMMAND_DARWIN, /df -Pk .*HOME/)
})

test('parseNodeHost caps CPU at 100% and reports no containers as null', () => {
  const host = parseNodeHost(SAMPLE.replace('load 0.50', 'load 9.00').replace(/^cg .*$/gm, ''))
  assert.equal(host.cpu_pct, 100)
  assert.equal(host.containers_mem, null)
})

test('parseNodeHost returns null when essentials are missing', () => {
  assert.equal(parseNodeHost(''), null)
  assert.equal(parseNodeHost(SAMPLE.replace(/^MemAvailable:.*$/m, '')), null)
  assert.equal(parseNodeHost(SAMPLE.replace('ncpu 2', 'ncpu ')), null)
})

test('parseNodeHost collects every real mount without changing legacy fields', () => {
  const out = [
    SAMPLE,
    'disk 30570496 14680064 15101952',
    'diskmnt /dev/root / 30570496 14680064 15101952',
    'diskmnt /dev/sdb1 /mnt/docker-data 33550336 24830208 7077888',
    'diskmnt /dev/vda15 /boot/efi 126678 9104 117574',
    'diskmnt tmpfs /run 819200 0 819200',
    '',
  ].join('\n')
  const host = parseNodeHost(out)
  // Legacy scalars still describe `/`.
  assert.equal(host.disk_pct, 49.3)
  assert.equal(host.disks.length, 2)
  assert.equal(host.disks[0].device, '/dev/root')
  assert.equal(host.disks[1].mount, '/mnt/docker-data')
  assert.equal(host.disks[1].pct, 77.8)
  assert.equal(host.disks[1].total, 33550336 * 1024)
})

test('parseNodeHost omits disks when the host reported none', () => {
  const host = parseNodeHost(`${SAMPLE}disk 104857600 31457280 68157440\n`)
  assert.equal('disks' in host, false)
  assert.equal(host.disk_pct, 31.6)
})

test('parseNodeHost skips malformed diskmnt rows', () => {
  const host = parseNodeHost(`${SAMPLE}diskmnt /dev/sdb1 /mnt/data - - -\ndiskmnt - - 10 5 5\n`)
  assert.equal(host.disks, undefined)
})

test('host scripts enumerate real mounts', () => {
  assert.match(NODE_HOST_COMMAND, /diskmnt/)
  assert.match(NODE_HOST_COMMAND_DARWIN, /diskmnt/)
  // Local filesystems only: a stale network mount must not hang the whole host-stats script.
  assert.match(NODE_HOST_COMMAND, /df -Pkl -x /)
  assert.match(NODE_HOST_COMMAND_DARWIN, /df -Pkl 2>/)
})

test('NODE_HOST_COMMAND runs on Linux and parses', { skip: process.platform !== 'linux' }, () => {
  const host = parseNodeHost(execFileSync('sh', ['-c', NODE_HOST_COMMAND], { encoding: 'utf8' }))
  assert.ok(host && host.cpu_count >= 1 && host.mem_total > 0)
  assert.ok(host.disk_total > 0 && host.disk_pct >= 0)
})

test('parseNodeHost computes real CPU percentage from /proc/stat delta when cpustat0/cpustat1 exist', () => {
  const withCpu = ['cpustat0 1000 0 500 8500 0 0 0 0 0 0', SAMPLE, 'cpustat1 1150 0 550 8800 0 0 0 0 0 0'].join('\n')
  const host = parseNodeHost(withCpu)
  // delta total = 500, delta idle = 300 -> busy = 200/500 = 40%
  assert.equal(host.cpu_pct, 40)
})
