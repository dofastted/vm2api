import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import net from 'node:net'
import { spawn } from 'node:child_process'
import { once } from 'node:events'
import {
  LOCAL_EGRESS_ID,
  boundProxyUrl,
  bridgeName,
  chainName,
  dnsUpstreamChain,
  validDnsPrimary,
  egressEnabled,
  hasBoundExit,
  inspectEgressNetwork,
  inspectEgressProcess,
  inspectEgressProcessAsync,
  iptablesPlan,
  isLocalEgressProxy,
  localEgressProxyUrl,
  localEgressStatus,
  egressListening,
  egressRunDir,
  proxyEgressReady,
  networkName,
  portsForProxy,
  slotNetworkForVm,
  startEgressProcess,
  stopEgressProcess,
  waitEgressExit,
  egressPidActive,
  ensureProxyEgress,
  startProxyEgress,
  runExclusiveProxyEgress,
  waitPortReleased,
  proxyDnsEmptyTypes,
  sharedDnsEmptyTypes,
  memberEndpoint,
  resolveEgressEngine,
  resolveEgressBin,
  resetEgressEngineFallbackWarnings,
  rotateEgressLogIfOversized,
  translatePanelPoolConfig,
  translateProxyRowMetadata,
  enrichSharedRoutesForEngine,
  egressConfigFor,
} from '../../src/lib/vm/egress.mjs'
import { hostProxyUrlForVm } from '../../src/lib/vm/slot-host.mjs'

// Process-ownership tests need the native helper so /proc/<pid>/exe identifies it.
const egressBin = process.env.KIN_EGRESS_BIN || path.resolve(import.meta.dirname, '../../../../bin/kin-egress')

async function waitForProcess(predicate, attempts = 100) {
  for (let i = 0; i < attempts; i++) {
    if (predicate()) return
    await new Promise((resolve) => setTimeout(resolve, 50))
  }
  assert.fail('process state did not converge')
}

async function reservePort() {
  const listener = net.createServer()
  await new Promise((resolve) => listener.listen(0, '127.0.0.1', resolve))
  const port = listener.address().port
  await new Promise((resolve) => listener.close(resolve))
  return port
}

function egressFixture(t, proxyId = 'px-process') {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-eg-process-'))
  const dir = egressRunDir(root, proxyId)
  fs.mkdirSync(dir, { recursive: true })
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const base = {
    projectRoot: root,
    proxyId,
    proxyUrl: 'socks5h://192.0.2.1:1080',
    listenHost: '127.0.0.1',
    tcpPort: 0,
    dnsPort: 0,
    bin: egressBin,
  }
  const pidFile = path.join(dir, 'egress.pid')
  const configPath = path.join(dir, 'egress.json')
  const start = async (opts = {}) => {
    const result = await startEgressProcess({ ...base, ...opts })
    if (result.pid)
      t.after(() => {
        try {
          process.kill(result.pid, 'SIGTERM')
        } catch (error) {
          if (error.code !== 'ESRCH') throw error
        }
      })
    return result
  }
  return { root, dir, base, pidFile, configPath, start }
}

for (const sameConfig of [true, false]) {
  test(`a recycled PID is neither reused nor killed with ${sameConfig ? 'matching' : 'changed'} egress config`, {
    skip: process.platform !== 'linux',
  }, async (t) => {
    const fx = egressFixture(t)
    const sleeper = spawn('sleep', ['60'])
    const closed = once(sleeper, 'close')
    t.after(async () => {
      sleeper.kill('SIGTERM')
      await closed
    })
    await once(sleeper, 'spawn')
    fs.writeFileSync(fx.pidFile, String(sleeper.pid))
    fs.writeFileSync(
      fx.configPath,
      JSON.stringify({
        listen_tcp: '127.0.0.1:0',
        listen_dns: '127.0.0.1:0',
        proxy_url: sameConfig ? fx.base.proxyUrl : 'socks5h://192.0.2.2:1080',
      }),
    )
    const stale = inspectEgressProcess(fx.root, fx.base.proxyId)
    const started = await fx.start()
    assert.equal(started.ok, true)
    assert.equal(started.reused, false)
    assert.notEqual(started.pid, sleeper.pid)
    await waitForProcess(() => {
      try {
        return path.basename(fs.readlinkSync(`/proc/${started.pid}/exe`)) === 'kin-egress'
      } catch {
        return false
      }
    })
    assert.equal(inspectEgressProcess(fx.root, fx.base.proxyId).ok, true)
    await new Promise((resolve) => setTimeout(resolve, 20))
    assert.equal(sleeper.signalCode, null)
    assert.equal(sleeper.exitCode, null)
    assert.equal(stale.ok, false, 'sleep is not an egress helper')
  })
}

test('stop discards a recycled PID without signaling its new owner', {
  skip: process.platform !== 'linux',
}, async (t) => {
  const fx = egressFixture(t)
  const sleeper = spawn('sleep', ['60'])
  const closed = once(sleeper, 'close')
  t.after(async () => {
    sleeper.kill('SIGTERM')
    await closed
  })
  await once(sleeper, 'spawn')
  fs.writeFileSync(fx.pidFile, String(sleeper.pid))
  assert.equal(stopEgressProcess(fx.root, fx.base.proxyId).ok, true)
  await new Promise((resolve) => setImmediate(resolve))
  assert.equal(fs.existsSync(fx.pidFile), false)
  assert.equal(sleeper.signalCode, null)
  assert.equal(sleeper.exitCode, null)
})

test('egress reload waits for the previous process to exit before spawning', {
  skip: process.platform !== 'linux',
}, async (t) => {
  const fx = egressFixture(t)
  const original = await fx.start()
  await waitForProcess(() => {
    try {
      return path.basename(fs.readlinkSync(`/proc/${original.pid}/exe`)) === 'kin-egress'
    } catch {
      return false
    }
  })
  // A listen change cannot be reloaded by SIGHUP, so it replaces the process.
  const replacement = await fx.start({ listenHost: '127.0.0.2' })
  assert.equal(replacement.ok, true)
  assert.notEqual(replacement.pid, original.pid)
  assert.equal(egressPidActive(original.pid), false, 'old egress must exit before spawn returns')
  assert.equal(stopEgressProcess(fx.root, fx.base.proxyId).ok, true)
  await waitForProcess(() => !fs.existsSync(`/proc/${replacement.pid}`))
})

test('egress reload surfaces spawn failure after stopping the old helper', {
  skip: process.platform !== 'linux',
}, async (t) => {
  const fx = egressFixture(t)
  const original = await fx.start()
  await waitForProcess(() => {
    try {
      return path.basename(fs.readlinkSync(`/proc/${original.pid}/exe`)) === 'kin-egress'
    } catch {
      return false
    }
  })
  const missing = path.join(fx.root, 'missing-kin-egress')
  const failed = await fx.start({ bin: missing, proxyUrl: 'socks5h://192.0.2.3:1080' })
  assert.equal(failed.ok, false)
  assert.match(failed.error, /not found|spawn/i)
  assert.equal(egressPidActive(original.pid), false)
})

test('waitEgressExit escalates SIGTERM to SIGKILL', { skip: process.platform !== 'linux' }, async (t) => {
  const sleeper = spawn('sleep', ['120'])
  const closed = once(sleeper, 'close')
  t.after(async () => {
    try {
      sleeper.kill('SIGKILL')
    } catch {}
    await closed
  })
  await once(sleeper, 'spawn')
  sleeper.kill('SIGTERM')
  const result = await waitEgressExit(sleeper.pid, { termTimeoutMs: 200, killGraceMs: 3000 })
  assert.equal(result.ok, true)
  assert.equal(egressPidActive(sleeper.pid), false)
})

test('an egress helper can be reused, replaced and stopped only by its own proxy', {
  skip: process.platform !== 'linux',
}, async (t) => {
  const fx = egressFixture(t)
  const original = await fx.start()
  await waitForProcess(() => {
    try {
      return path.basename(fs.readlinkSync(`/proc/${original.pid}/exe`)) === 'kin-egress'
    } catch {
      return false
    }
  })
  const reused = await fx.start()
  assert.equal(reused.reused, true)
  assert.equal(reused.pid, original.pid)
  const other = egressRunDir(fx.root, 'px-other')
  fs.mkdirSync(other, { recursive: true })
  fs.writeFileSync(path.join(other, 'egress.pid'), String(original.pid))
  assert.equal(inspectEgressProcess(fx.root, 'px-other').ok, false)
  assert.equal(stopEgressProcess(fx.root, 'px-other').ok, true)
  assert.equal(inspectEgressProcess(fx.root, fx.base.proxyId).ok, true)
  const replacement = await fx.start({ listenHost: '127.0.0.2' })
  assert.equal(replacement.reused, false)
  assert.notEqual(replacement.pid, original.pid)
  await waitForProcess(() => !fs.existsSync(`/proc/${original.pid}`))
  assert.equal(stopEgressProcess(fx.root, fx.base.proxyId).ok, true)
  await waitForProcess(() => !fs.existsSync(`/proc/${replacement.pid}`))
  assert.equal(stopEgressProcess(fx.root, fx.base.proxyId).ok, true)
  assert.equal(fs.existsSync(fx.pidFile), false)
})

test('a replaced egress binary is restarted onto the new file', {
  skip: process.platform !== 'linux',
}, async (t) => {
  const fx = egressFixture(t)
  const bin = path.join(fx.root, 'kin-egress')
  const replacement = path.join(fx.root, 'kin-egress-next')
  fs.copyFileSync(egressBin, bin)
  fs.copyFileSync(egressBin, replacement)
  fs.chmodSync(bin, 0o755)
  fs.chmodSync(replacement, 0o755)
  const started = await fx.start({ bin })
  await waitForProcess(() => inspectEgressProcess(fx.root, fx.base.proxyId).ok)
  fs.unlinkSync(bin)
  assert.match(fs.readlinkSync(`/proc/${started.pid}/exe`), / \(deleted\)$/)
  assert.equal(inspectEgressProcess(fx.root, fx.base.proxyId).ok, false)
  const restarted = await fx.start({ bin: replacement })
  assert.equal(restarted.ok, true, restarted.error)
  assert.equal(restarted.reused, false)
  assert.notEqual(restarted.pid, started.pid)
  await waitForProcess(() => !fs.existsSync(`/proc/${started.pid}`))
  let exe = 'missing'
  try {
    exe = fs.readlinkSync(`/proc/${restarted.pid}/exe`)
  } catch (error) {
    exe = error.code || 'gone'
  }
  assert.equal(exe, replacement, JSON.stringify({ old: started.pid, next: restarted.pid, exe }))
  assert.equal(stopEgressProcess(fx.root, fx.base.proxyId).ok, true)
})

test('a stale pidfile does not hide an egress process still holding its port', {
  skip: process.platform !== 'linux',
}, async (t) => {
  const fx = egressFixture(t)
  const orphanBin = path.join(fx.root, 'kin-egress')
  fs.copyFileSync(egressBin, orphanBin)
  fs.chmodSync(orphanBin, 0o755)
  const port = await reservePort()
  const orphan = await fx.start({ bin: orphanBin, tcpPort: port, dnsPort: 0 })
  assert.equal(orphan.ok, true, orphan.error)
  await waitForProcess(() => inspectEgressProcess(fx.root, fx.base.proxyId).ok)
  fs.unlinkSync(orphanBin)
  fs.writeFileSync(fx.pidFile, '999999999\n')
  assert.match(fs.readlinkSync(`/proc/${orphan.pid}/exe`), / \(deleted\)$/)
  assert.equal(inspectEgressProcess(fx.root, fx.base.proxyId).ok, false)
  const recovered = await fx.start({ tcpPort: port, dnsPort: 0 })
  assert.equal(recovered.ok, true, recovered.error)
  assert.equal(recovered.reused, false)
  assert.notEqual(recovered.pid, orphan.pid)
  await waitForProcess(() => !fs.existsSync(`/proc/${orphan.pid}`))
  assert.equal(inspectEgressProcess(fx.root, fx.base.proxyId).pid, recovered.pid)
  assert.equal(Number(fs.readFileSync(fx.pidFile, 'utf8')), recovered.pid)
  assert.equal(JSON.parse(fs.readFileSync(fx.configPath, 'utf8')).listen_tcp, `127.0.0.1:${port}`)
  assert.equal(stopEgressProcess(fx.root, fx.base.proxyId).ok, true)
})

test('redundant separators in an egress config path do not change its owner', {
  skip: process.platform !== 'linux',
}, async (t) => {
  const fx = egressFixture(t)
  fs.writeFileSync(
    fx.configPath,
    // The reuse check compares this against the config `startEgressProcess`
    // would generate, `proxy_id` included, so seed the whole body. Leaving a
    // field out makes the helper look misconfigured and tests config drift
    // instead of the separator this case is about.
    JSON.stringify({
      proxy_id: fx.base.proxyId,
      proxy_url: fx.base.proxyUrl,
      listen_tcp: '127.0.0.1:0',
      listen_dns: '127.0.0.1:0',
    }),
  )
  const child = spawn(egressBin, ['-config', fx.dir + '//egress.json'], { stdio: 'ignore' })
  const closed = once(child, 'close')
  t.after(async () => {
    child.kill('SIGTERM')
    await closed
  })
  await once(child, 'spawn')
  fs.writeFileSync(fx.pidFile, String(child.pid))
  assert.equal(inspectEgressProcess(fx.root, fx.base.proxyId).ok, true)
  const reused = await fx.start({ listenHost: '127.0.0.1', tcpPort: 0, dnsPort: 0 })
  assert.equal(reused.reused, true)
  assert.equal(reused.pid, child.pid)
  assert.equal(stopEgressProcess(fx.root, fx.base.proxyId).ok, true)
  await closed
})

test('names stay short and stable per proxy id', () => {
  assert.equal(networkName('px-a1b2c3d4'), 'kin-eg-px-a1b2c3d4')
  assert.ok(bridgeName('px-a1b2c3d4').length <= 15)
  assert.equal(bridgeName('px-a1b2c3d4'), bridgeName('px-a1b2c3d4'))
  assert.ok(chainName('px-a1b2c3d4').startsWith('KEG'))
})

test('ports are even/odd pair in 20000-31999 (disjoint from ephemeral 32768-60999)', () => {
  const a = portsForProxy('px-a1b2c3d4')
  const b = portsForProxy('px-ffffffff')
  assert.equal(a.dns, a.tcp + 1)
  assert.ok(a.tcp >= 20000 && a.dns < 32000)
  assert.notEqual(a.tcp, b.tcp)
})

test('iptables plan redirects tcp and dns, returns subnet, drops the rest', () => {
  const plan = iptablesPlan({
    chain: 'KEGa1b2c3d4',
    bridge: 'kega1b2c3d4',
    subnet: '172.31.0.0/24',
    tcpPort: 20010,
    dnsPort: 20011,
  })
  const joined = plan.add.map((row) => row.join(' '))
  assert.ok(joined.some((s) => s.includes('REDIRECT --to-ports 20010')))
  assert.ok(joined.some((s) => s.includes('--dport 53') && s.includes('20011')))
  assert.ok(joined.some((s) => s.includes('-p tcp --dport 53') && s.includes('20011')))
  assert.ok(joined.some((s) => s.includes('-F KEGa1b2c3d4')))
  assert.ok(joined.some((s) => s.includes('-d 172.31.0.0/24 -j RETURN')))
  assert.ok(joined.some((s) => s.includes('FORWARD') && s.includes('DROP')))
  assert.ok(plan.del.some((row) => row.includes('-X')))
  assert.ok(joined.findIndex((s) => s.includes('-I FORWARD')) < joined.findIndex((s) => s.includes('-t nat')))
})

test('helper startup failure leaves a forwarding block in place before any slot can go direct', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-eg-fail-closed-'))
  const calls = []
  try {
    const result = await startProxyEgress(
      root,
      { id: 'px-audit', url: 'socks5h://192.0.2.1:1080' },
      {
        bin: path.join(root, 'missing-egress'),
        runDocker: () => ({ ok: true, stdout: '172.31.0.0/24|172.31.0.1' }),
        runIptables: (args) => {
          calls.push(args)
          return { ok: !args.includes('-C') }
        },
      },
    )
    assert.equal(result.ok, false)
    assert.deepEqual(calls[1], [
      '-t',
      'filter',
      '-I',
      'FORWARD',
      '1',
      '-i',
      'kegaudit',
      '!',
      '-d',
      '172.31.0.0/24',
      '-j',
      'DROP',
    ])
    assert.equal(
      calls.some((args) => args.includes('-D')),
      false,
    )
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('refusing the forwarding block aborts before installing redirects or launching a helper', async () => {
  const calls = []
  const result = await startProxyEgress(
    '/unused',
    { id: 'px-audit', url: 'socks5h://192.0.2.1:1080' },
    {
      runDocker: () => ({ ok: true, stdout: '172.31.0.0/24|172.31.0.1' }),
      runIptables: (args) => {
        calls.push(args)
        return { ok: false, stderr: 'permission denied' }
      },
    },
  )
  assert.equal(result.ok, false)
  assert.match(result.error, /permission denied/)
  assert.equal(calls.length, 2)
  assert.ok(calls.every((args) => args.includes('FORWARD')))
})

test('host INPUT allows only bridge subnet helper ports and removes the same rules', () => {
  const plan = iptablesPlan({
    chain: 'KEGa1b2c3d4',
    bridge: 'kega1b2c3d4',
    subnet: '172.31.0.0/24',
    tcpPort: 20010,
    dnsPort: 20011,
  })
  const allows = plan.add.filter((row) => row.includes('-I') && row.includes('INPUT'))
  assert.equal(allows.length, 2)
  for (const rule of allows) {
    const arg = (name) => rule[rule.indexOf(name) + 1]
    assert.equal(arg('INPUT'), '1') // Must precede the host's terminal REJECT.
    assert.equal(arg('-i'), 'kega1b2c3d4')
    assert.equal(arg('-s'), '172.31.0.0/24')
    assert.equal(arg('-d'), '172.31.0.0/24')
    assert.equal(arg('-j'), 'ACCEPT')
    if (arg('-p') === 'tcp') {
      assert.equal(arg('--dports'), '20010,20011')
    } else {
      assert.equal(arg('-p'), 'udp')
      assert.equal(arg('--dport'), '20011')
    }
    const spec = rule.slice(5)
    assert.ok(plan.add.some((row) => JSON.stringify(row) === JSON.stringify(['-t', 'filter', '-C', 'INPUT', ...spec])))
    assert.ok(plan.del.some((row) => JSON.stringify(row) === JSON.stringify(['-t', 'filter', '-D', 'INPUT', ...spec])))
  }
  assert.equal(plan.del.filter((row) => row.includes('INPUT')).length, allows.length)
})

test('slot network is bound proxy net and never host', () => {
  const vm = { proxy: { id: 'px-a1b2c3d4' } }
  assert.equal(slotNetworkForVm(vm, { KIN_VM_NETWORK: 'host' }), 'kin-eg-px-a1b2c3d4')
  assert.equal(slotNetworkForVm({}, { KIN_VM_NETWORK: 'host' }), '')
  assert.equal(egressEnabled({}), true)
  assert.equal(egressEnabled({ KIN_EGRESS: '0' }), true)
})

test('local egress is identified and has no SOCKS url', () => {
  assert.equal(isLocalEgressProxy({ id: LOCAL_EGRESS_ID }), true)
  assert.equal(isLocalEgressProxy({ scheme: 'local', host: 'local' }), true)
  assert.equal(isLocalEgressProxy({ host: '1.2.3.4', port: 1080 }), false)
  assert.equal(boundProxyUrl({ id: LOCAL_EGRESS_ID, host: 'local', port: 0 }), '')
  assert.equal(slotNetworkForVm({ proxy: { id: LOCAL_EGRESS_ID } }), 'kin-eg-px-local')
})

test('local egress proxy follows the Codex kernel env order for https', () => {
  assert.equal(localEgressProxyUrl({ HTTP_PROXY: 'http://h.test:1', http_proxy: 'http://h.test:2' }), '')
  assert.equal(localEgressProxyUrl({ ALL_PROXY: 'socks5://a.test:1080' }), 'socks5h://a.test:1080')
  assert.equal(localEgressProxyUrl({ all_proxy: 'http://b.test:2', ALL_PROXY: 'http://a.test:1' }), 'http://a.test:1')
  assert.equal(localEgressProxyUrl({ ALL_PROXY: 'http://a.test:1', https_proxy: 'http://s.test:3' }), 'http://s.test:3')
  assert.equal(
    localEgressProxyUrl({ https_proxy: 'http://s.test:3', HTTPS_PROXY: 'http://S.test:4' }),
    'http://S.test:4',
  )
})

test('host hops: local Codex follows the deployment proxy, local Claude stays direct', (t) => {
  const saved = process.env.HTTPS_PROXY
  process.env.HTTPS_PROXY = 'http://proxy.test:8443'
  t.after(() => {
    if (saved === undefined) delete process.env.HTTPS_PROXY
    else process.env.HTTPS_PROXY = saved
  })
  const local = { id: LOCAL_EGRESS_ID, scheme: 'local', host: 'local', port: 0 }
  assert.equal(hostProxyUrlForVm({ id: 'vm-gpt', platform: 'openai', proxy: local }), 'http://proxy.test:8443')
  assert.equal(hostProxyUrlForVm({ id: 'vm-cc', platform: 'anthropic', proxy: local }), '')
  assert.equal(
    hostProxyUrlForVm({ id: 'vm-gpt', platform: 'openai', proxy: { host: '10.0.0.5', port: 1080 } }),
    'socks5h://10.0.0.5:1080',
  )
})

test('inspectEgressNetwork exposes name and network for slot start', () => {
  const info = inspectEgressNetwork('px-local', () => ({
    ok: true,
    stdout: '192.168.144.0/20|192.168.144.1',
  }))
  assert.equal(info.name, 'kin-eg-px-local')
  assert.equal(info.network, 'kin-eg-px-local')
  assert.equal(info.subnet, '192.168.144.0/20')
  assert.equal(info.gateway, '192.168.144.1')
})

test('inspectEgressProcess reports missing pid as not_running', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-eg-inspect-'))
  const st = inspectEgressProcess(root, 'px-deadbeef')
  assert.equal(st.ok, false)
  assert.equal(st.reason, 'not_running')
  fs.rmSync(root, { recursive: true, force: true })
})

test('local egress is a bound exit even when the SOCKS url is empty', () => {
  assert.equal(hasBoundExit({ id: LOCAL_EGRESS_ID, host: 'local', port: 0, url: null }), true)
  assert.equal(hasBoundExit({ scheme: 'local', host: '10.0.0.8', port: 1080 }), true)
  assert.equal(hasBoundExit({ host: '10.0.0.1', port: 1080 }), true)
  assert.equal(hasBoundExit({ host: '10.0.0.1' }), false)
  assert.equal(hasBoundExit(null), false)
})

test('local egress health follows the masquerade net for any local row', () => {
  const hit = localEgressStatus({ id: 'px-other', scheme: 'local' }, () => ({
    ok: true,
    stdout: '192.168.144.0/20|192.168.144.1',
  }))
  assert.equal(hit.ok, true)
  assert.equal(hit.mode, 'local')
  assert.equal(hit.name, 'kin-eg-px-other')
  const miss = localEgressStatus({ id: LOCAL_EGRESS_ID }, () => ({ ok: false, stderr: 'not found' }))
  assert.equal(miss.ok, false)
  assert.equal(miss.reason, 'local_network_missing')
  assert.equal(localEgressStatus({ id: 'px-socks', host: '10.0.0.1', port: 1080 }), null)
})

test('local egress readiness is direct and does not require kin-egress', () => {
  const ready = proxyEgressReady({ id: LOCAL_EGRESS_ID, scheme: 'local', host: 'local', port: 0 })
  assert.equal(ready.ok, true)
  assert.equal(ready.mode, 'direct')
  const listen = egressListening('/tmp/does-not-matter', LOCAL_EGRESS_ID)
  assert.equal(listen.ok, true)
  assert.equal(listen.mode, 'direct')
})

test('dns primary preserves auto and built-in fallback order', () => {
  const defaults = [
    'https://1.1.1.1/dns-query',
    'https://8.8.8.8/dns-query',
    '8.8.8.8:53',
    '1.1.1.1:53',
    'https://cloudflare-dns.com/dns-query',
    'https://dns.google/dns-query',
  ]
  assert.equal(dnsUpstreamChain('auto'), '')
  assert.equal(validDnsPrimary('auto'), true)
  for (const primary of defaults) {
    assert.equal(validDnsPrimary(primary), true)
    assert.equal(dnsUpstreamChain(primary), [primary, ...defaults.filter((upstream) => upstream !== primary)].join(','))
  }
})

test('custom HTTPS DNS upstreams precede the unchanged default fallbacks', () => {
  for (const primary of [
    'https://dns.example.com:8443/custom/path?key=a%2Cb',
    'https://9.9.9.9/dns-query',
    'https://[2606:4700:4700::1111]/dns-query',
    'https://[::1]:8443/dns-query',
    'https://DNS.Example.COM./dns-query',
  ]) {
    assert.equal(validDnsPrimary(primary), true, primary)
    assert.equal(
      dnsUpstreamChain(primary),
      `${primary},https://1.1.1.1/dns-query,https://8.8.8.8/dns-query,8.8.8.8:53,1.1.1.1:53,https://cloudflare-dns.com/dns-query,https://dns.google/dns-query`,
    )
  }
})

test('DNS upstream validation rejects unsafe or malformed URL boundaries', () => {
  for (const primary of [
    undefined,
    null,
    123,
    {},
    '',
    'bogus',
    '9.9.9.9:53',
    'http://dns.example.com/dns-query',
    'HTTPS://dns.example.com/dns-query',
    'hTtPs://dns.example.com/dns-query',
    'https://dns.example.com/dns-%query',
    'https:////dns.example.com/dns-query',
    'https://user:pass@dns.example.com/dns-query',
    'https://@dns.example.com/dns-query',
    'https://dns.example.com/dns-query#fragment',
    'https://dns.example.com/dns-query#',
    'https://dns.example.com/dns-query?key=a,b',
    'https://dns.example.com/dns-query,https://other.example/dns-query',
    ' https://dns.example.com/dns-query',
    'https://dns.example.com/dns-\nquery',
    'https://dns.example.com\\evil/dns-query',
    'https:///dns-query',
    'https://bad_host.example/dns-query',
    'https://-bad.example/dns-query',
    'https://bad-.example/dns-query',
    'https://dns..example/dns-query',
    `https://${'a'.repeat(64)}.example/dns-query`,
    `https://${Array(5).fill('a'.repeat(63)).join('.')}/dns-query`,
    'https://999.999.999.999/dns-query',
    'https://[not-ipv6]/dns-query',
    'https://2001:db8::1/dns-query',
    'https://dns.example.com:/dns-query',
    'https://dns.example.com:0/dns-query',
    'https://dns.example.com:65536/dns-query',
    'https://dns.example.com:bad/dns-query',
  ]) {
    assert.equal(validDnsPrimary(primary), false, String(primary))
    assert.equal(dnsUpstreamChain(primary), '', String(primary))
  }
})

test('egress config carries dns_upstream only when configured', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'egress-dns-'))
  const base = {
    projectRoot: root,
    proxyUrl: 'socks5h://127.0.0.1:1',
    // /bin/true never listens; fixed ports would wait for a listener that cannot appear.
    tcpPort: 0,
    dnsPort: 0,
    listenHost: '127.0.0.1',
    bin: '/bin/true',
  }
  const a = await startEgressProcess({ ...base, proxyId: 'px-a', dnsUpstream: '' })
  assert.equal(a.ok, true)
  assert.equal(JSON.parse(fs.readFileSync(a.configPath, 'utf8')).dns_upstream, undefined)
  const b = await startEgressProcess({ ...base, proxyId: 'px-b', dnsUpstream: '8.8.8.8:53,1.1.1.1:53' })
  assert.equal(JSON.parse(fs.readFileSync(b.configPath, 'utf8')).dns_upstream, '8.8.8.8:53,1.1.1.1:53')
  const c = await startEgressProcess({ ...base, proxyId: 'px-c', domainForward: true })
  assert.equal(JSON.parse(fs.readFileSync(c.configPath, 'utf8')).domain_forward, true)
  assert.equal(JSON.parse(fs.readFileSync(a.configPath, 'utf8')).domain_forward, undefined)
  fs.rmSync(root, { recursive: true, force: true })
})

test('egress readiness requires the helper listener without opening a connection', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'egress-listen-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  let accepted = 0
  const listener = net.createServer((socket) => {
    accepted++
    socket.destroy()
  })
  await new Promise((resolve) => listener.listen(0, '127.0.0.1', resolve))
  t.after(() => new Promise((resolve) => listener.close(resolve)))
  const proxyId = 'px-passive-probe'
  const dir = egressRunDir(root, proxyId)
  fs.mkdirSync(dir, { recursive: true })
  const config = path.join(dir, 'egress.json')
  const helperPort = await reservePort()
  fs.writeFileSync(
    config,
    JSON.stringify({ proxy_url: 'socks5h://192.0.2.1:1080', listen_tcp: `127.0.0.1:${helperPort}` }),
  )
  const helper = spawn(egressBin, ['-config', config], { stdio: ['ignore', 'ignore', 'pipe'] })
  const closed = once(helper, 'close')
  let helperLog = ''
  helper.stderr.on('data', (chunk) => {
    helperLog += chunk
  })
  t.after(async () => {
    helper.kill('SIGTERM')
    await closed
  })
  fs.writeFileSync(path.join(dir, 'egress.pid'), String(helper.pid))
  // exec precedes config loading. Wait for Serve before overwriting the file
  // so the helper cannot read the probe's deliberately incomplete config.
  await waitForProcess(() => helperLog.includes('kin-egress ready'))
  assert.equal(egressListening(root, proxyId).ok, true)
  const port = listener.address().port
  fs.writeFileSync(config, JSON.stringify({ listen_tcp: `127.0.0.1:${port}` }))
  assert.equal(egressListening(root, proxyId, 100).reason, 'not_listening')
  await new Promise((resolve) => setImmediate(resolve))
  assert.equal(accepted, 0, 'readiness must not enter the transparent forwarding path')

  const originalPath = process.env.PATH
  fs.writeFileSync(path.join(root, 'ss'), '#!/bin/sh\nexit 1\n', { mode: 0o755 })
  process.env.PATH = `${root}:${originalPath}`
  try {
    const unknown = egressListening(root, proxyId)
    assert.equal(unknown.ok, false)
    assert.equal(unknown.pending, true)
    assert.equal(unknown.reason, 'egress_listener_probe_unavailable')
    assert.equal((await waitPortReleased('127.0.0.1', port)).error, 'egress_listener_probe_unavailable')
  } finally {
    process.env.PATH = originalPath
  }
})

test('DNS override and proxy changes reload the running helper in place', async (t) => {
  const fx = egressFixture(t, 'px-dns-override')
  const original = await fx.start()
  assert.equal(original.ok, true)
  await waitForProcess(() => inspectEgressProcess(fx.root, 'px-dns-override').ok)
  assert.equal((await fx.start()).reused, true)
  const enabled = await fx.start({ dnsEmptyTypes: [64, 65], proxyUrl: 'socks5h://192.0.2.2:1080' })
  assert.equal(enabled.ok, true)
  assert.equal(enabled.reused, true)
  assert.equal(enabled.reloaded, true)
  assert.equal(enabled.pid, original.pid)
  const cfg = JSON.parse(fs.readFileSync(fx.configPath, 'utf8'))
  assert.deepEqual(cfg.dns_empty_types, [64, 65])
  assert.equal(cfg.proxy_url, 'socks5h://192.0.2.2:1080')
  assert.equal(fs.statSync(fx.configPath).mode & 0o777, 0o600)
  // The helper survived SIGHUP (an old binary would have exited).
  await new Promise((resolve) => setTimeout(resolve, 200))
  assert.equal(egressPidActive(original.pid), true)
  assert.equal((await fx.start({ dnsEmptyTypes: [64, 65], proxyUrl: 'socks5h://192.0.2.2:1080' })).reloaded, undefined)
  const disabled = await fx.start({ proxyUrl: 'socks5h://192.0.2.2:1080' })
  assert.equal(disabled.reloaded, true)
  assert.equal(JSON.parse(fs.readFileSync(fx.configPath, 'utf8')).dns_empty_types, undefined)
})

test('a helper without a recorded binary fingerprint is restarted, never sent SIGHUP', async (t) => {
  const fx = egressFixture(t, 'px-legacy')
  const original = await fx.start()
  await waitForProcess(() => inspectEgressProcess(fx.root, 'px-legacy').ok)
  fs.rmSync(path.join(fx.dir, 'egress.binfp'))
  const next = await fx.start({ proxyUrl: 'socks5h://192.0.2.3:1080' })
  assert.equal(next.reused, false)
  assert.notEqual(next.pid, original.pid)
})

test('runExclusiveProxyEgress runs overlapping work for one proxy serially', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'egress-lock-'))
  let depth = 0
  let maxDepth = 0
  const work = async (ms, label) => {
    depth += 1
    maxDepth = Math.max(maxDepth, depth)
    await new Promise((resolve) => setTimeout(resolve, ms))
    depth -= 1
    return label
  }
  try {
    const [first, second] = await Promise.all([
      runExclusiveProxyEgress(root, 'px-lock', () => work(40, 'first')),
      runExclusiveProxyEgress(root, 'px-lock', () => work(5, 'second')),
    ])
    assert.equal(maxDepth, 1)
    assert.equal(first, 'first')
    assert.equal(second, 'second')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('concurrent starts for one proxy spawn a single helper and record it', {
  skip: process.platform !== 'linux',
}, async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'egress-race-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const proxy = { id: 'px-race', url: 'socks5h://192.0.2.1:1080' }
  const ports = portsForProxy(proxy.id)
  const runDocker = (args) =>
    args[0] === 'network' && args[1] === 'inspect' ? { ok: true, stdout: '172.31.250.0/24|127.0.0.1' } : { ok: true }
  const runIptables = () => ({ ok: true })
  const opts = { runDocker, runIptables, dnsUpstream: '', dnsEmptyTypes: [], bin: egressBin }
  const results = await Promise.all([1, 2, 3].map(() => ensureProxyEgress(root, proxy, opts)))
  const pids = results.map((r) => r.pid).filter(Boolean)
  for (const pid of new Set(pids))
    t.after(() => {
      try {
        process.kill(pid, 'SIGKILL')
      } catch {}
    })
  assert.deepEqual(
    results.map((r) => r.ok),
    [true, true, true],
    JSON.stringify(results),
  )
  assert.equal(new Set(pids).size, 1, `one helper expected, got ${pids}`)
  const recorded = Number(fs.readFileSync(path.join(egressRunDir(root, proxy.id), 'egress.pid'), 'utf8'))
  assert.equal(recorded, pids[0])
  assert.equal(egressPidActive(recorded), true)
  assert.equal(egressListening(root, proxy.id).ok, true, `listening on ${ports.tcp}`)
})

test('waitPortReleased returns at once for a free port without blocking the event loop', {
  skip: process.platform !== 'linux',
}, async () => {
  let ticks = 0
  const timer = setInterval(() => ticks++, 5)
  const started = Date.now()
  const result = await waitPortReleased('127.0.0.1', 1)
  const elapsed = Date.now() - started
  clearInterval(timer)
  assert.equal(result.ok, true)
  assert.ok(elapsed < 150, `took ${elapsed}ms`)
})

test('egress wait loops do not shell out to python3', () => {
  const src = fs.readFileSync(path.join(import.meta.dirname, '../../src/lib/vm/egress.mjs'), 'utf8')
  assert.equal(src.includes('python3'), false)
})

test('the SVCB/HTTPS override is read off the proxy a helper serves', () => {
  assert.deepEqual(proxyDnsEmptyTypes({ id: 'px-1', dns_disable_svcb_https: true }), [64, 65])
  assert.deepEqual(proxyDnsEmptyTypes({ id: 'px-1', dns_disable_svcb_https: false }), [])
  // Anything other than a real `true` leaves DNS alone: a row predating the
  // column, a missing proxy, a truthy-but-not-boolean value.
  for (const proxy of [{ id: 'px-1' }, null, undefined, { dns_disable_svcb_https: 1 }]) {
    assert.deepEqual(proxyDnsEmptyTypes(proxy), [], JSON.stringify(proxy ?? null))
  }
})

test('a member upstream is matched by host:port, however its URL was serialized', () => {
  assert.equal(memberEndpoint('socks5h://10.0.0.1:1080'), '10.0.0.1:1080')
  // Scheme and credentials must not change the key: the same outlet reaches
  // this code both as socks5:// from the store and socks5h:// from a binding.
  assert.equal(memberEndpoint('socks5://user:pass@10.0.0.1:1080'), '10.0.0.1:1080')
  assert.equal(memberEndpoint('socks5h://10.0.0.1'), '10.0.0.1:1080')
  assert.equal(memberEndpoint('socks5h://[2001:db8::1]:1080'), '[2001:db8::1]:1080')
  for (const bad of ['', '   ', null, undefined, 'not a url']) {
    assert.equal(memberEndpoint(bad), '', JSON.stringify(bad ?? null))
  }
})

test('a shared helper blocks SVCB/HTTPS only when every outlet on the node asks for it', () => {
  const a = 'socks5h://10.0.0.1:1080'
  const b = 'socks5h://10.0.0.2:1080'
  const both = new Set(['10.0.0.1:1080', '10.0.0.2:1080'])
  const onlyA = new Set(['10.0.0.1:1080'])

  assert.deepEqual(sharedDnsEmptyTypes([{ proxyUrl: a }, { proxyUrl: b }], both), [64, 65])
  // One outlet left alone keeps the whole helper off — it must never have
  // HTTP/3 stripped because a co-tenant asked for it.
  assert.deepEqual(sharedDnsEmptyTypes([{ proxyUrl: a }, { proxyUrl: b }], onlyA), [])
  assert.deepEqual(sharedDnsEmptyTypes([{ proxyUrl: a }], onlyA), [64, 65])

  // The node side hands over the route table it already built.
  assert.deepEqual(sharedDnsEmptyTypes([{ proxy_url: a }, { proxy_url: b }], both), [64, 65])
  assert.deepEqual(sharedDnsEmptyTypes([{ proxy_url: a }, { proxy_url: b }], onlyA), [])

  // No routable member: nothing to decide, so no override.
  assert.deepEqual(sharedDnsEmptyTypes([], both), [])
  assert.deepEqual(sharedDnsEmptyTypes([{ proxyUrl: '' }], both), [])
})

test('startProxyEgress derives dns_empty_types from its proxy unless told otherwise', {
  skip: process.platform !== 'linux',
}, async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'egress-dns-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const runDocker = (args) =>
    args[0] === 'network' && args[1] === 'inspect' ? { ok: true, stdout: '172.31.251.0/24|127.0.0.1' } : { ok: true }
  const opts = { runDocker, runIptables: () => ({ ok: true }), dnsUpstream: '', bin: egressBin }

  const started = []
  for (const [id, blocked] of [
    ['px-dns-on', true],
    ['px-dns-off', false],
  ]) {
    const proxy = { id, url: 'socks5h://192.0.2.3:1080', dns_disable_svcb_https: blocked }
    const result = await startProxyEgress(root, proxy, opts)
    if (result.pid) started.push(result.pid)
    assert.equal(result.ok, true, JSON.stringify(result))
    const cfg = JSON.parse(fs.readFileSync(path.join(egressRunDir(root, id), 'egress.json'), 'utf8'))
    // The key is omitted entirely when nothing is blocked, which is how
    // kin-egress tells "leave DNS alone" from "empty these types".
    assert.deepEqual(cfg.dns_empty_types, blocked ? [64, 65] : undefined, id)
  }
  for (const pid of started) {
    t.after(() => {
      try {
        process.kill(pid, 'SIGKILL')
      } catch {}
    })
  }
  for (const id of ['px-dns-on', 'px-dns-off']) stopEgressProcess(root, id)
})

test('the async egress probe returns the same verdict as the sync one (#1495)', async () => {
  // The watchdog probe moved off the event loop, so there are now two paths to
  // the same health rules. Pin that they agree: a drift here would make the
  // watchdog restart helpers the panel calls healthy, or vice versa.
  const reply = (stdout, ok = true, stderr = '') => ({ ok, stdout, stderr })
  const cases = [
    ['running', reply('true|false|4242|cfgsha|binsha|')],
    ['restarting', reply('false|true|4242|cfgsha|binsha|')],
    ['stopped', reply('false|false|0|cfgsha|binsha|')],
    ['absent', reply('', false, 'Error: No such object: kin-cp-egress-px-a')],
    ['inspect broken', reply('', false, 'Cannot connect to the Docker daemon')],
  ]
  for (const [label, r] of cases) {
    const opts = { runtime: 'container', bin: '/nonexistent/kin-egress' }
    const sync = inspectEgressProcess('/unused', 'px-a', { ...opts, runDocker: () => r })
    const async_ = await inspectEgressProcessAsync('/unused', 'px-a', {
      ...opts,
      runDocker: async () => r,
    })
    assert.deepEqual(async_, sync, label)
  }
  // The process runtime has no docker call to move, so it is shared outright.
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-eg-async-'))
  const sync = inspectEgressProcess(dir, 'px-none', { runtime: 'process' })
  assert.deepEqual(await inspectEgressProcessAsync(dir, 'px-none', { runtime: 'process' }), sync)
  fs.rmSync(dir, { recursive: true, force: true })
})

test('resolveEgressBin enforces priority, default rust with one-shot go fallback, go rollback, and explicit rust fail-closed', async () => {
  resetEgressEngineFallbackWarnings()
  const root = '/fake-root'
  const rustBin = path.join(root, 'bin', 'kin-proxy')
  const goBin = path.join(root, 'bin', 'kin-egress')
  const clusterRust = path.join(root, 'cluster-bin-amd64', 'kin-proxy')
  const clusterGo = path.join(root, 'cluster-bin-amd64', 'kin-egress')
  const has = (...paths) => {
    const set = new Set(paths)
    return (p) => set.has(p)
  }

  // Default engine is rust (non-explicit).
  assert.deepEqual(resolveEgressEngine({}), { engine: 'rust', explicit: false })
  assert.deepEqual(resolveEgressEngine({ KIN_EGRESS_ENGINE: 'GO' }), { engine: 'go', explicit: true })
  assert.deepEqual(resolveEgressEngine({ KIN_EGRESS_ENGINE: 'rust' }), { engine: 'rust', explicit: true })

  // 1. Explicit KIN_EGRESS_BIN / KIN_CLUSTER_EGRESS_BIN always wins.
  const envOverride = resolveEgressBin({
    projectRoot: root,
    env: { KIN_EGRESS_BIN: '/custom/kin-egress', KIN_EGRESS_ENGINE: 'rust' },
    includeSystemBins: false,
    exists: has(rustBin),
  })
  assert.equal(envOverride.ok, true)
  assert.equal(envOverride.bin, '/custom/kin-egress')
  assert.equal(envOverride.engine, 'go')
  assert.equal(envOverride.source, 'env:KIN_EGRESS_BIN')

  const clusterOverride = resolveEgressBin({
    projectRoot: root,
    cluster: true,
    env: { KIN_CLUSTER_EGRESS_BIN: '/amd64/kin-proxy', KIN_EGRESS_BIN: '/custom/kin-egress' },
    includeSystemBins: false,
    exists: has(),
  })
  assert.equal(clusterOverride.bin, '/amd64/kin-proxy')
  assert.equal(clusterOverride.engine, 'rust')

  // 2. Default (unset) picks bin/kin-proxy when present.
  const defRust = resolveEgressBin({
    projectRoot: root,
    env: {},
    includeSystemBins: false,
    exists: has(rustBin, goBin),
  })
  assert.equal(defRust.ok, true)
  assert.equal(defRust.bin, rustBin)
  assert.equal(defRust.engine, 'rust')
  assert.equal(defRust.fallback, false)

  // 3. KIN_EGRESS_ENGINE=go rolls back to bin/kin-egress even when bin/kin-proxy exists.
  const rollbackGo = resolveEgressBin({
    projectRoot: root,
    env: { KIN_EGRESS_ENGINE: 'go' },
    includeSystemBins: false,
    exists: has(rustBin, goBin),
  })
  assert.equal(rollbackGo.ok, true)
  assert.equal(rollbackGo.bin, goBin)
  assert.equal(rollbackGo.engine, 'go')
  assert.equal(rollbackGo.source, 'engine:go')

  // 4. Explicit KIN_EGRESS_ENGINE=rust fails closed when kin-proxy is missing (no fallback to kin-egress).
  const strictRust = resolveEgressBin({
    projectRoot: root,
    env: { KIN_EGRESS_ENGINE: 'rust' },
    includeSystemBins: false,
    exists: has(goBin),
  })
  assert.equal(strictRust.ok, false)
  assert.equal(strictRust.code, 'egress_rust_binary_missing')
  assert.match(strictRust.error, /kin-proxy binary not found/)

  // 5. Default (unset) warns ONCE and smoothly falls back to kin-egress when kin-proxy is missing.
  const warnings = []
  const fb1 = resolveEgressBin({
    projectRoot: root,
    env: {},
    includeSystemBins: false,
    exists: has(goBin),
    warn: (m) => warnings.push(m),
  })
  const fb2 = resolveEgressBin({
    projectRoot: root,
    env: {},
    includeSystemBins: false,
    exists: has(goBin),
    warn: (m) => warnings.push(m),
  })
  assert.equal(fb1.ok, true)
  assert.equal(fb1.bin, goBin)
  assert.equal(fb1.engine, 'go')
  assert.equal(fb1.fallback, true)
  assert.equal(fb2.bin, goBin)
  assert.equal(warnings.length, 1, 'fallback warning must be emitted once per root')

  // 6. Cluster arm64 control plane confines lookup to cluster-bin-amd64 (never picks arm64 bin/kin-proxy).
  resetEgressEngineFallbackWarnings()
  const armClusterFb = resolveEgressBin({
    projectRoot: root,
    cluster: true,
    arch: 'arm64',
    env: {},
    includeSystemBins: false,
    exists: has(rustBin, path.join(root, 'cluster-bin-amd64'), clusterGo),
    warn: () => {},
  })
  assert.equal(armClusterFb.ok, true)
  assert.equal(armClusterFb.bin, clusterGo)
  assert.equal(armClusterFb.engine, 'go')

  const armClusterRust = resolveEgressBin({
    projectRoot: root,
    cluster: true,
    arch: 'arm64',
    env: {},
    includeSystemBins: false,
    exists: has(rustBin, path.join(root, 'cluster-bin-amd64'), clusterRust, clusterGo),
  })
  assert.equal(armClusterRust.ok, true)
  assert.equal(armClusterRust.bin, clusterRust)
  assert.equal(armClusterRust.engine, 'rust')

  // 7. startEgressProcess propagates explicit KIN_EGRESS_ENGINE=rust fail-closed refusal.
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-eg-strict-rust-'))
  const savedEngine = process.env.KIN_EGRESS_ENGINE
  const savedBin = process.env.KIN_EGRESS_BIN
  try {
    process.env.KIN_EGRESS_ENGINE = 'rust'
    delete process.env.KIN_EGRESS_BIN
    const res = await startEgressProcess({
      projectRoot: tmpRoot,
      proxyId: 'px-strict',
      proxyUrl: 'socks5h://192.0.2.1:1080',
      tcpPort: 0,
      dnsPort: 0,
      listenHost: '127.0.0.1',
      runtime: 'process',
    })
    assert.equal(res.ok, false)
    assert.equal(res.code, 'egress_rust_binary_missing')
  } finally {
    if (savedEngine === undefined) delete process.env.KIN_EGRESS_ENGINE
    else process.env.KIN_EGRESS_ENGINE = savedEngine
    if (savedBin === undefined) delete process.env.KIN_EGRESS_BIN
    else process.env.KIN_EGRESS_BIN = savedBin
    fs.rmSync(tmpRoot, { recursive: true, force: true })
  }
})

test('panel 13-key config translation, double-probe guard, and shared route rust vs go split', () => {
  const poolConfig = {
    probe_interval_min: 30,
    probe_timeout_ms: 4500,
    max_failures: 4,
    boot_grace_min: 15,
    enabled: true,
    disconnect_on_error: false,
    geo_timeout_ms: 8000,
    follow_proxy_timezone: true,
    bind_limit: 5,
    bind_limit_gemini: 1,
    dns_primary: '8.8.8.8:53',
    dns_disable_svcb_https: true,
    ipv6_enabled: false,
  }
  const translated = translatePanelPoolConfig(poolConfig, { env: {} })
  assert.deepEqual(translated.probe, { enabled: false, interval_ms: 1_800_000, timeout_ms: 4500 })
  assert.deepEqual(translated.fsm, { cooldown_threshold: 4, boot_grace_ms: 900_000 })
  assert.ok(translated.dnsUpstream.startsWith('8.8.8.8:53,'))
  assert.deepEqual(translated.defaultDnsEmptyTypes, [64, 65])
  assert.equal(translated.ipv6Enabled, false)

  // Double-probe storm guard: probe.enabled only flips true when KIN_PROXY_INTERNAL_PROBE=1 AND enabled !== false.
  assert.equal(translatePanelPoolConfig(poolConfig, { env: { KIN_PROXY_INTERNAL_PROBE: '1' } }).probe.enabled, true)
  assert.equal(
    translatePanelPoolConfig({ ...poolConfig, enabled: false }, { env: { KIN_PROXY_INTERNAL_PROBE: '1' } }).probe
      .enabled,
    false,
  )
  // Unset numeric keys are omitted rather than duplicating DEFAULT_CONFIG in egress.mjs.
  const partial = translatePanelPoolConfig({ enabled: true }, { env: {} })
  assert.deepEqual(partial.probe, { enabled: false })
  assert.equal(partial.fsm, undefined)

  // Single-proxy metadata mapping.
  const manualMeta = translateProxyRowMetadata(
    {
      id: 'px-local-fwd',
      host: '127.0.0.1',
      port: 7890,
      domain_forward: true,
      dns_disable_svcb_https: true,
      enabled: false,
      last_error: null,
      owner_user_id: 'tenant-a',
    },
    { ipv6Enabled: false, entityId: 'vm-1', entityKind: 'vm' },
  )
  assert.deepEqual(manualMeta, {
    proxy_id: 'px-local-fwd',
    domain_forward: true,
    dns_empty_types: [64, 65],
    manually_disabled: true,
    tls_probe_required: true,
    tenant_id: 'tenant-a',
    entity_id: 'vm-1',
    entity_kind: 'vm',
  })

  // Error-disabled proxy (`last_error !== null`) is NOT manually_disabled; IPv6 while ipv6_enabled=false is policy_blocked.
  const errV6Meta = translateProxyRowMetadata(
    {
      id: 'px-v6',
      host: '2001:db8::1',
      port: 1080,
      enabled: false,
      last_error: 'dial timeout',
    },
    { ipv6Enabled: false },
  )
  assert.equal(errV6Meta.manually_disabled, undefined)
  assert.equal(errV6Meta.policy_blocked, true)
  assert.equal(errV6Meta.tls_probe_required, undefined)

  // Shared routes: Rust carries independent per-route domain_forward & dns_empty_types; Go strips & keeps mutual exclusion.
  const proxies = [
    {
      id: 'px-a',
      host: '198.51.100.1',
      port: 1080,
      domain_forward: true,
      dns_disable_svcb_https: true,
      owner_user_id: 'u1',
    },
    { id: 'px-b', host: '198.51.100.2', port: 1080, domain_forward: false, dns_disable_svcb_https: false },
  ]
  const rawRoutes = [
    { vm_ip: '100.64.16.3', proxy_url: 'socks5h://198.51.100.1:1080' },
    { vm_ip: '100.64.16.4', proxy_url: 'socks5h://198.51.100.2:1080' },
  ]
  const rustRoutes = enrichSharedRoutesForEngine(rawRoutes, {
    engine: 'rust',
    proxies,
    poolConfig,
    members: [
      { ip: '100.64.16.3', vmId: 'vm-a' },
      { ip: '100.64.16.4', vmId: 'vm-b' },
    ],
    topDnsEmptyTypes: [65],
  })
  assert.equal(rustRoutes[0].proxy_id, 'px-a')
  assert.equal(rustRoutes[0].domain_forward, true)
  assert.deepEqual(rustRoutes[0].dns_empty_types, [64, 65])
  assert.equal(rustRoutes[0].tenant_id, 'u1')
  assert.equal(rustRoutes[0].entity_id, 'vm-a')
  assert.equal(rustRoutes[0].entity_kind, 'vm')
  assert.equal(rustRoutes[1].domain_forward, undefined)
  assert.deepEqual(rustRoutes[1].dns_empty_types, [], 'explicit opt-out when top-level dns_empty_types is non-empty')

  const goCfg = egressConfigFor({
    proxyId: 'eg-shared',
    listenTcp: '100.64.16.1:18080',
    listenDns: '100.64.16.1:18053',
    domainForward: true,
    routes: rustRoutes,
    poolConfig,
    engine: 'go',
  })
  assert.equal(goCfg.domain_forward, undefined, 'Go engine must forbid domain_forward with shared routes')
  assert.equal(goCfg.fsm, undefined)
  assert.equal(goCfg.probe, undefined)
  assert.deepEqual(goCfg.routes, rawRoutes)
})

test('Dockerfiles, entrypoint, and release workflow package static musl kin-proxy as default while keeping kin-egress rollback', () => {
  const repoRoot = path.resolve(import.meta.dirname, '../../../..')
  const amd64 = fs.readFileSync(path.join(repoRoot, 'Dockerfile'), 'utf8')
  const arm64 = fs.readFileSync(path.join(repoRoot, 'deploy/Dockerfile.arm64-control'), 'utf8')
  const entry = fs.readFileSync(path.join(repoRoot, 'scripts/docker-entrypoint.sh'), 'utf8')
  const compose = fs.readFileSync(path.join(repoRoot, 'docker-compose.yml'), 'utf8')
  const release = fs.readFileSync(path.join(repoRoot, '.github/workflows/release.yml'), 'utf8')
  assert.match(amd64, /x86_64-unknown-linux-musl/)
  assert.match(amd64, /CC_x86_64_unknown_linux_musl=musl-gcc/)
  assert.doesNotMatch(amd64, /CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc/)
  assert.match(amd64, /COPY --from=scheduler \/out\/kin-proxy \/opt\/vm2api\/image-bin\/kin-proxy/)
  assert.doesNotMatch(amd64, /KIN_EGRESS_BIN=\/opt\/vm2api\/bin\/kin-egress/)
  assert.doesNotMatch(compose, /KIN_EGRESS_BIN:\s*\/opt\/vm2api\/bin\/kin-egress/)
  assert.match(arm64, /aarch64-unknown-linux-musl/)
  assert.match(arm64, /CC_aarch64_unknown_linux_musl=musl-gcc/)
  assert.match(arm64, /COPY --from=scheduler \/out\/kin-proxy \/opt\/vm2api\/image-bin\/kin-proxy/)
  assert.match(arm64, /COPY --from=helpers \/out\/kin-egress /)
  assert.doesNotMatch(arm64, /KIN_EGRESS_BIN=\/opt\/vm2api\/bin\/kin-egress/)
  assert.doesNotMatch(arm64, /KIN_CLUSTER_EGRESS_BIN=\/opt\/vm2api\/cluster-bin-amd64\/kin-egress/)
  assert.match(entry, /ensure_bin kin-proxy/)
  assert.match(entry, /ensure_bin kin-egress/)
  assert.match(release, /kin-proxy-linux-amd64/)
  assert.match(release, /kin-proxy-linux-arm64/)
})

test('enrichSharedRoutesForEngine isolates shared host:port sticky-session proxies and strips conflicting proxy_id', () => {
  // Two residential sticky-session proxies sharing gate.example:1080 with distinct credentials.
  const proxies = [
    {
      id: 'px-1',
      scheme: 'socks5',
      host: '198.51.100.50',
      port: 1080,
      username: 'sess-1',
      password: 'pw1',
      domain_forward: true,
      dns_disable_svcb_https: true,
      owner_user_id: 'tenant-1',
    },
    {
      id: 'px-2',
      scheme: 'socks5',
      host: '198.51.100.50',
      port: 1080,
      username: 'sess-2',
      password: 'pw2',
      domain_forward: false,
      dns_disable_svcb_https: false,
      owner_user_id: 'tenant-2',
    },
  ]
  const rawRoutes = [
    { vm_ip: '100.64.16.10', proxy_url: 'socks5h://sess-1:pw1@198.51.100.50:1080' },
    { vm_ip: '100.64.16.11', proxy_url: 'socks5h://sess-2:pw2@198.51.100.50:1080' },
    // Unregistered 3rd sticky session on the exact same ambiguous host:port: must NOT inherit px-1!
    { vm_ip: '100.64.16.12', proxy_url: 'socks5h://sess-3:pw3@198.51.100.50:1080' },
  ]
  const out = enrichSharedRoutesForEngine(rawRoutes, {
    engine: 'rust',
    proxies,
    members: [
      { ip: '100.64.16.10', vmId: 'vm-1' },
      // Stale prevProxyId pointing at px-1 for sess-2 URL must be rejected because full URL disagrees.
      { ip: '100.64.16.11', vmId: 'vm-2', proxyId: 'px-1' },
      { ip: '100.64.16.12', vmId: 'vm-3' },
    ],
  })
  assert.equal(out[0].proxy_id, 'px-1')
  assert.equal(out[0].domain_forward, true)
  assert.deepEqual(out[0].dns_empty_types, [64, 65])
  assert.equal(out[0].tenant_id, 'tenant-1')

  assert.equal(out[1].proxy_id, 'px-2', 'sess-2 must match px-2, never collide with px-1')
  assert.equal(out[1].domain_forward, undefined)
  assert.equal(out[1].dns_empty_types, undefined)
  assert.equal(out[1].tenant_id, 'tenant-2')

  assert.equal(
    out[2].proxy_id,
    undefined,
    'ambiguous host:port without exact credential match must leave proxy_id empty',
  )
  assert.equal(out[2].domain_forward, undefined)
  assert.equal(out[2].tenant_id, undefined)

  // Defense-in-depth: inline duplicate proxy_id with conflicting proxy_url must be stripped.
  const stripped = enrichSharedRoutesForEngine(
    [
      { vm_ip: '100.64.16.20', proxy_url: 'socks5h://a:1@198.51.100.60:1080' },
      { vm_ip: '100.64.16.21', proxy_url: 'socks5h://b:2@198.51.100.60:1080' },
    ],
    {
      engine: 'rust',
      proxies: [],
      members: [
        { ip: '100.64.16.20', proxy: { id: 'px-dup' } },
        { ip: '100.64.16.21', proxy: { id: 'px-dup' } },
      ],
    },
  )
  assert.equal(stripped[0].proxy_id, undefined)
  assert.equal(stripped[1].proxy_id, undefined)
})

test('process mode restarts instead of reusing when binary fingerprint changes under identical egress.json', {
  skip: process.platform !== 'linux',
}, async (t) => {
  const fx = egressFixture(t, 'px-binfp-switch')
  const first = await fx.start()
  assert.equal(first.ok, true)
  assert.equal(first.reused, false)
  await waitForProcess(() => inspectEgressProcess(fx.root, 'px-binfp-switch').ok)

  // Identical config + identical egress.binfp => reused.
  const same = await fx.start()
  assert.equal(same.ok, true)
  assert.equal(same.reused, true)
  assert.equal(same.pid, first.pid)

  // Simulate engine switch / binary upgrade (egress.json byte-identical, egress.binfp differs).
  fs.writeFileSync(path.join(fx.dir, 'egress.binfp'), '0000000000000000\n', { mode: 0o600 })
  const switched = await fx.start()
  assert.equal(switched.ok, true)
  assert.equal(switched.reused, false, 'mismatched binfp must restart helper even when egress.json is unchanged')
  assert.notEqual(switched.pid, first.pid)
  assert.equal(egressPidActive(first.pid), false)

  // Unknown non-empty KIN_EGRESS_ENGINE emits a one-shot warning before defaulting to rust.
  resetEgressEngineFallbackWarnings()
  const warns = []
  assert.deepEqual(resolveEgressEngine({ KIN_EGRESS_ENGINE: 'golang' }, { warn: (m) => warns.push(m) }), {
    engine: 'rust',
    explicit: false,
  })
  assert.deepEqual(resolveEgressEngine({ KIN_EGRESS_ENGINE: 'golang' }, { warn: (m) => warns.push(m) }), {
    engine: 'rust',
    explicit: false,
  })
  assert.equal(warns.length, 1)
  assert.match(warns[0], /unknown KIN_EGRESS_ENGINE/)
})

test('process mode persists kin-egress logs to egress.log and rotates oversized files', async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'egress-log-rot-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  const logPath = path.join(dir, 'egress.log')
  fs.writeFileSync(logPath, 'a'.repeat(128))
  assert.equal(rotateEgressLogIfOversized(logPath, { maxBytes: 64, maxBackups: 2 }), true)
  assert.equal(fs.readFileSync(`${logPath}.1`, 'utf8'), 'a'.repeat(128))
  assert.equal(fs.existsSync(logPath), false)

  fs.writeFileSync(logPath, 'b'.repeat(128))
  assert.equal(rotateEgressLogIfOversized(logPath, { maxBytes: 64, maxBackups: 2 }), true)
  assert.equal(fs.readFileSync(`${logPath}.1`, 'utf8'), 'b'.repeat(128))
  assert.equal(fs.readFileSync(`${logPath}.2`, 'utf8'), 'a'.repeat(128))
  assert.equal(fs.existsSync(`${logPath}.3`), false)

  if (process.platform === 'linux' && fs.existsSync(egressBin)) {
    const fx = egressFixture(t, 'px-log-persist')
    const started = await fx.start()
    assert.equal(started.ok, true)
    const runtimeLog = path.join(fx.dir, 'egress.log')
    await waitForProcess(() => fs.existsSync(runtimeLog) && fs.readFileSync(runtimeLog, 'utf8').includes('ready'))
    assert.match(fs.readFileSync(runtimeLog, 'utf8'), /ready/)
  }
})
