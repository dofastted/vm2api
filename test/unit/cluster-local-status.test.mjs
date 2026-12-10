import test from 'node:test'
import assert from 'node:assert/strict'
import http from 'node:http'
import net from 'node:net'
import {
  collectLocalStatus,
  containerMemoryUsed,
  localDisk,
  localDisks,
  readLocalHostStats,
} from '../../src/lib/cluster/local-status.mjs'

test('containerMemoryUsed subtracts inactive_file on cgroup v2 and v1', () => {
  assert.equal(containerMemoryUsed({ memory_stats: { usage: 1000, stats: { inactive_file: 300 } } }), 700)
  assert.equal(containerMemoryUsed({ memory_stats: { usage: 1000, stats: { total_inactive_file: 100 } } }), 900)
  assert.equal(containerMemoryUsed({ memory_stats: { usage: 1000 } }), 1000)
  assert.equal(containerMemoryUsed({ memory_stats: {} }), null)
  assert.equal(containerMemoryUsed(null), null)
})

test('localDisk reads the filesystem behind a directory, null when missing', () => {
  const disk = localDisk(process.cwd())
  assert.ok(disk.disk_total > 0 && disk.disk_used >= 0 && disk.disk_pct >= 0 && disk.disk_pct <= 100)
  assert.deepEqual(localDisk('/nonexistent-vm2api-dir'), { disk_total: null, disk_used: null, disk_pct: null })
})

test('localDisks lists each real block device once, skips /boot and pseudo filesystems, unescapes mount paths', () => {
  const mountinfo = [
    '22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw',
    '23 22 8:2 / /boot rw,relatime shared:2 - ext4 /dev/sda2 rw',
    '24 22 8:3 / /boot/efi rw,relatime shared:3 - vfat /dev/sda3 rw',
    '25 22 0:21 / /run rw,nosuid shared:4 - tmpfs tmpfs rw',
    '26 22 8:17 / /mnt/docker\\040data rw,relatime shared:5 - xfs /dev/sdb1 rw',
    '27 22 8:17 /docker /var/lib/docker rw,relatime shared:5 - xfs /dev/sdb1 rw',
    '28 22 0:40 / /var/lib/docker/overlay2/x/merged rw - overlay overlay rw',
    '29 22 8:33 / /mnt/scratch rw - squashfs /dev/sdc1 ro',
    'malformed line without separator',
  ].join('\n')
  const sizes = { '/': [100, 40, 60], '/mnt/docker data': [400, 300, 100] }
  const seen = []
  const statfs = (mount) => {
    seen.push(mount)
    const [blocks, used, avail] = sizes[mount]
    return { bsize: 1024, blocks, bfree: blocks - used, bavail: avail }
  }
  const disks = localDisks({ platform: 'linux', readMountinfo: () => mountinfo, statfs })
  assert.deepEqual(
    disks.map((d) => [d.device, d.mount, d.total, d.used]),
    [
      ['/dev/sda1', '/', 100 * 1024, 40 * 1024],
      ['/dev/sdb1', '/mnt/docker data', 400 * 1024, 300 * 1024],
    ],
  )
  assert.deepEqual(seen, ['/', '/mnt/docker data'])
})

test('localDisks is empty off Linux, when mountinfo is unreadable, and skips a mount whose statfs fails', () => {
  const statfsOk = () => ({ bsize: 4096, blocks: 10, bfree: 5, bavail: 5 })
  const rootOnly = () => '22 1 8:1 / / rw - ext4 /dev/sda1 rw'
  assert.equal(localDisks({ platform: 'linux', readMountinfo: rootOnly, statfs: statfsOk }).length, 1)
  assert.deepEqual(localDisks({ platform: 'darwin', readMountinfo: rootOnly, statfs: statfsOk }), [])
  assert.deepEqual(
    localDisks({
      platform: 'linux',
      readMountinfo: () => {
        throw new Error('EACCES')
      },
    }),
    [],
  )
  const mountinfo = '22 1 8:1 / / rw - ext4 /dev/sda1 rw\n23 22 8:17 / /data rw - ext4 /dev/sdb1 rw'
  const statfs = (mount) => {
    if (mount === '/') throw new Error('EIO')
    return { bsize: 4096, blocks: 10, bfree: 5, bavail: 5 }
  }
  assert.deepEqual(
    localDisks({ platform: 'linux', readMountinfo: () => mountinfo, statfs }).map((d) => d.mount),
    ['/data'],
  )
})

/** Task-owned mock Docker API on an ephemeral loopback port; no Docker daemon or disk state. */
async function fakeDocker(t, stats) {
  const seen = []
  const server = http.createServer((req, res) => {
    seen.push(req.url)
    const send = (code, body) => {
      res.writeHead(code, { 'Content-Type': 'application/json' })
      res.end(JSON.stringify(body))
    }
    if (req.url === '/version') return send(200, { Version: '29.9.2', ApiVersion: '1.51' })
    if (req.url === '/info') return send(200, { Containers: 5, ContainersRunning: 4 })
    if (req.url.startsWith('/containers/json'))
      return send(
        200,
        Object.keys(stats).map((Id) => ({ Id })),
      )
    const m = req.url.match(/^\/containers\/([^/]+)\/stats\?stream=false&one-shot=true$/)
    if (m && stats[m[1]] !== undefined) {
      return stats[m[1]] === 'fail' ? send(500, { message: 'boom' }) : send(200, stats[m[1]])
    }
    return send(404, { message: 'no' })
  })
  t.after(async () => {
    server.closeAllConnections()
    await new Promise((resolve) => server.close(resolve))
  })
  await new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(0, '127.0.0.1', resolve)
  })
  const port = server.address().port
  const connect = () =>
    new Promise((resolve, reject) => {
      const s = net.connect({ host: '127.0.0.1', port })
      s.once('connect', () => resolve(s))
      s.once('error', reject)
    })
  return { connect, seen }
}

const mem = (usage, inactive) => ({ memory_stats: { usage, stats: { inactive_file: inactive } } })
const base = { listen: { host: '127.0.0.1', port: 8787 }, observer: null, routing: {} }

test('collectLocalStatus sums slot container memory and reports the data disk', async (t) => {
  const { connect, seen } = await fakeDocker(t, { a: mem(3000, 1000), b: mem(500, 0) })
  const status = await collectLocalStatus({ ...base, docker: connect })
  assert.equal(status.docker.ok, true)
  assert.equal(status.docker.slots, 2)
  assert.equal(status.docker.slots_mem, 2500)
  assert.ok(seen.every((u) => !u.includes('stats') || u.includes('one-shot=true')))
  assert.ok('disk_pct' in status.disk)
})

test('collectLocalStatus gives null slot memory when any stats read fails', async (t) => {
  const { connect } = await fakeDocker(t, { a: mem(3000, 1000), b: 'fail' })
  const status = await collectLocalStatus({ ...base, docker: connect })
  assert.equal(status.docker.slots, 2)
  assert.equal(status.docker.slots_mem, null)
})

test('readLocalHostStats reads /proc/meminfo MemAvailable and /proc/stat CPU delta instead of load/freemem', () => {
  const meminfo = ['MemTotal:       16000000 kB', 'MemFree:          500000 kB', 'MemAvailable:   12000000 kB'].join(
    '\n',
  )
  const stat1 = 'cpu  1000 0 500 8500 0 0 0 0 0 0\n'
  const stat2 = 'cpu  1200 0 600 9200 0 0 0 0 0 0\n'
  const prevCpu = { idle: 8500, total: 10000 }
  // Delta: total += 1000, idle += 700 -> busy = 300/1000 = 30.0% (despite load1=8.0 on 2 cores!)
  const res = readLocalHostStats({
    platform: 'linux',
    readMeminfo: () => meminfo,
    readStat: () => stat2,
    prevCpu,
    loadavgFn: () => [8.0, 6.0, 4.0],
    cpusFn: () => [{}, {}],
  })
  assert.equal(res.cpu_pct, 30)
  assert.equal(res.mem_total, 16000000 * 1024)
  assert.equal(res.mem_free, 12000000 * 1024)
  assert.equal(res.mem_used, 4000000 * 1024)
  assert.equal(res.mem_pct, 25)
  const resFirst = readLocalHostStats({
    platform: 'linux',
    readMeminfo: () => meminfo,
    readStat: () => stat1,
    prevCpu: null,
    loadavgFn: () => [8.0, 6.0, 4.0],
    cpusFn: () => [{}, {}],
  })
  assert.equal(resFirst.cpu_pct, 15)
})

test('collectLocalStatus reports zero slot memory when no slot runs', async (t) => {
  const { connect } = await fakeDocker(t, {})
  const status = await collectLocalStatus({ ...base, docker: connect })
  assert.equal(status.docker.slots, 0)
  assert.equal(status.docker.slots_mem, 0)
})
