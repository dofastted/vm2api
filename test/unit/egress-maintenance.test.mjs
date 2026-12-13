import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  collectLiveSet,
  maintenanceExecutors,
  reprovisionEgress,
  shellRunner,
  sweepEgress,
  verifyEgress,
} from '../../src/lib/vm/egress-maintenance.mjs'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import {
  REBIND_EGRESS_STALE_TAG,
  reconcileRebindEgressStaleHolds,
  slotEgressFollowsProxy,
  slotsStillOnEgress,
} from '../../src/lib/vm/proxy-egress-guard.mjs'
import { HOLD_PROXY } from '../../src/lib/pool/schedule-state.mjs'
import { getVm, setScheduleHold } from '../../src/lib/vm/vm-registry.mjs'
import { containerName } from '../../src/lib/vm/vm-runtime.mjs'

const F = '\u0001'

function tmpRoot(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-egmaint-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  return dir
}

/** Docker stand-in holding one orphaned network and one in-use network. */
function fakeDocker({ nets = {}, ps = [] } = {}) {
  const table = { ...nets }
  const removed = []
  const run = (args) => {
    const [verb, action] = args
    if (verb !== 'network' && verb !== 'ps' && verb !== 'rm') return { ok: true, stdout: '' }
    if (verb === 'ps') {
      return {
        ok: true,
        stdout: ps.map((c) => [c.name, c.egress || '', c.proxy || '', c.vm || '', 'exited'].join(F)).join('\n'),
      }
    }
    if (action === 'ls') return { ok: true, stdout: Object.keys(table).join('\n') }
    if (action === 'inspect') {
      const out = args
        .slice(4)
        .filter((n) => table[n])
        .map((n) => {
          const d = table[n]
          return [
            n,
            `${d.subnet}=${d.gateway || ''} `,
            d.bridge || '',
            String(d.containers ?? 0),
            d.vm || '',
            d.proxy || '',
          ].join(F)
        })
      return { ok: true, stdout: out.join('\n') }
    }
    if (action === 'rm') {
      removed.push(args[2])
      delete table[args[2]]
      return { ok: true }
    }
    return { ok: true, stdout: '' }
  }
  return { run, table, removed }
}

const okIptables = () => ({ ok: true, stdout: '' })
const okIp = () => ({ ok: true, stdout: '' })

function orphanWorld() {
  return fakeDocker({
    nets: {
      // Abandoned: nothing attached and its proxy is gone from the pool.
      'kin-eg-px-dead': { subnet: '172.23.0.0/16', gateway: '172.23.0.1', bridge: 'kegdead', containers: 0 },
      // Serving traffic.
      'kin-eg-px-live': { subnet: '172.24.0.0/16', gateway: '172.24.0.1', bridge: 'keglive', containers: 1 },
    },
  })
}

const LIVE = { proxyIds: ['px-live'], vmIds: ['vm-01'], proxies: [{ id: 'px-live' }], complete: true }

// ---------- live set ----------

test('a readable registry and pool give a complete live set', () => {
  const live = collectLiveSet({
    projectRoot: '/srv/kin',
    dataDir: '/srv/kin/data',
    listVms: () => [{ id: 'vm-01' }, { id: 'vm-02' }],
    openPool: () => ({ snapshot: () => ({ proxies: [{ id: 'px-a', url: 'socks5h://x' }, { id: 'px-b' }] }) }),
  })

  assert.equal(live.complete, true)
  assert.deepEqual(live.vmIds, ['vm-01', 'vm-02'])
  assert.deepEqual(live.proxyIds, ['px-a', 'px-b'])
  // Records come along: a reprovision hands the real proxy to the helper rebuild.
  assert.equal(live.proxies[0].url, 'socks5h://x')
})

test('an unreadable source makes the live set incomplete and says which', () => {
  const noVms = collectLiveSet({
    listVms: () => {
      throw new Error('registry missing')
    },
    openPool: () => ({ snapshot: () => ({ proxies: [] }) }),
  })
  assert.equal(noVms.complete, false)
  assert.match(noVms.reason, /vm registry unreadable: registry missing/)

  const noPool = collectLiveSet({
    listVms: () => [],
    openPool: () => {
      throw new Error('pool locked')
    },
  })
  assert.equal(noPool.complete, false)
  assert.match(noPool.reason, /proxy pool unreadable: pool locked/)
})

test('an empty registry is complete, not unknown', () => {
  // "Nothing is live" and "we cannot tell what is live" must not look alike.
  const live = collectLiveSet({ listVms: () => [], openPool: () => ({ snapshot: () => ({ proxies: [] }) }) })

  assert.equal(live.complete, true)
  assert.deepEqual(live.proxyIds, [])
})

// ---------- verify ----------

test('verify is read-only and reports what it judged against', (t) => {
  const root = tmpRoot(t)
  const d = orphanWorld()
  const before = JSON.stringify(d.table)

  const r = verifyEgress({ projectRoot: root, live: LIVE, runDocker: d.run, runIptables: okIptables, runIp: okIp })

  assert.equal(r.action, 'verify')
  assert.equal(r.clean, false)
  assert.equal(r.counts.network, 1, 'only the abandoned one counts')
  assert.deepEqual(r.live, { proxies: 1, vms: 1, complete: true })
  assert.equal(JSON.stringify(d.table), before, 'verify must change nothing')
  assert.deepEqual(d.removed, [])
})

test('verify still runs on an incomplete live set, and says so', (t) => {
  const root = tmpRoot(t)
  const d = orphanWorld()
  const r = verifyEgress({
    projectRoot: root,
    live: { proxyIds: [], vmIds: [], complete: false, reason: 'pool locked' },
    runDocker: d.run,
    runIptables: okIptables,
    runIp: okIp,
  })

  assert.equal(r.live.complete, false, 'the report has to disclose what it could not know')
  assert.equal(r.clean, false)
  // An attached container protects a network on its own, independently of the live
  // set, so losing the registry cannot make a serving exit look abandoned.
  assert.equal(r.counts.network, 1)
})

// ---------- sweep ----------

test('a sweep refuses on an incomplete live set rather than guessing', (t) => {
  const root = tmpRoot(t)
  const d = orphanWorld()
  const r = sweepEgress({
    projectRoot: root,
    live: { proxyIds: [], vmIds: [], complete: false, reason: 'pool locked' },
    runDocker: d.run,
    runIptables: okIptables,
    runIp: okIp,
    apply: true,
  })

  assert.equal(r.refused, true)
  assert.match(r.reason, /live set is incomplete \(pool locked\); every exit would look orphaned/)
  assert.deepEqual(d.removed, [], 'nothing may be removed while the live set is unknown')
})

test('a sweep is dry by default and names what it would clear', (t) => {
  const root = tmpRoot(t)
  const d = orphanWorld()
  const r = sweepEgress({ projectRoot: root, live: LIVE, runDocker: d.run, runIptables: okIptables, runIp: okIp })

  assert.equal(r.dryRun, true)
  assert.equal(r.planned, 1)
  assert.match(r.lines.join('\n'), /docker network rm kin-eg-px-dead/)
  assert.deepEqual(d.removed, [])
  assert.equal(r.clean, null, 'a dry run changed nothing to recheck')
})

test('an applied sweep clears only the abandoned exit and rechecks', (t) => {
  const root = tmpRoot(t)
  const d = orphanWorld()
  const r = sweepEgress({
    projectRoot: root,
    live: LIVE,
    runDocker: d.run,
    runIptables: okIptables,
    runIp: okIp,
    apply: true,
  })

  assert.equal(r.dryRun, false)
  assert.deepEqual(r.failed, [])
  assert.deepEqual(d.removed, ['kin-eg-px-dead'])
  assert.ok(d.table['kin-eg-px-live'], 'the exit serving traffic must survive')
  assert.equal(r.clean, true)
})

test('force takes an unknown live set at face value, but attachment still protects', (t) => {
  const root = tmpRoot(t)
  const d = orphanWorld()
  const r = sweepEgress({
    projectRoot: root,
    live: { proxyIds: [], vmIds: [], complete: false, reason: 'pool locked' },
    runDocker: d.run,
    runIptables: okIptables,
    runIp: okIp,
    apply: true,
    force: true,
  })

  assert.equal(r.refused, undefined, 'force bypasses the refusal')
  assert.equal(r.forced, true)
  // Force only waives the live-set check. A container sitting on a network is a
  // separate, stronger guard, so even a forced sweep leaves a serving exit alone.
  assert.deepEqual(d.removed, ['kin-eg-px-dead'])
  assert.ok(d.table['kin-eg-px-live'])
})

test('a sweep reports a stubborn resource instead of claiming success', (t) => {
  const root = tmpRoot(t)
  const d = orphanWorld()
  const stubborn = (args) =>
    args[0] === 'network' && args[1] === 'rm' ? { ok: false, stderr: 'network has active endpoints' } : d.run(args)

  const r = sweepEgress({
    projectRoot: root,
    live: LIVE,
    runDocker: stubborn,
    runIptables: okIptables,
    runIp: okIp,
    apply: true,
  })

  assert.equal(r.failed.length, 1)
  assert.match(JSON.stringify(r.failed), /active endpoints/)
  assert.equal(r.clean, false)
})

// ---------- reprovision ----------

test('a reprovision refuses on an incomplete live set', async () => {
  let called = false
  const r = await reprovisionEgress({
    projectRoot: '/srv/kin',
    live: { proxyIds: [], vmIds: [], complete: false, reason: 'pool locked' },
    apply: true,
    reprovision: async () => {
      called = true
      return {}
    },
  })

  assert.equal(r.refused, true)
  assert.match(r.reason, /refusing to tear down exits/)
  assert.equal(called, false, 'the orchestrator must not even be entered')
})

test('a reprovision hands the real proxy record to both callbacks', async () => {
  const seen = { ensured: [], verified: [] }
  const live = {
    proxyIds: ['px-a'],
    vmIds: ['vm-01'],
    proxies: [{ id: 'px-a', url: 'socks5h://secret@host:1080' }],
    complete: true,
  }

  await reprovisionEgress({
    projectRoot: '/srv/kin',
    live,
    apply: true,
    ensureProxyEgress: async (root, proxy) => {
      seen.ensured.push([root, proxy])
      return { ok: true }
    },
    proxyEgressReady: (proxy, root) => {
      seen.verified.push([proxy, root])
      return { ok: true }
    },
    reprovision: async (opts) => {
      // Stand in for the orchestrator calling back once per rebuilt network.
      await opts.ensureEgress({ proxy_id: 'px-a', network: 'kin-eg-px-a' })
      const v = await opts.verifyExit({ proxy_id: 'px-a', network: 'kin-eg-px-a' })
      return { dryRun: false, ok: v.ok, target: 'pool', phases: [], feasibility: { checks: [] } }
    },
  })

  // The url matters: the helper cannot be rebuilt from an id alone.
  assert.equal(seen.ensured[0][1].url, 'socks5h://secret@host:1080')
  assert.equal(seen.ensured[0][0], '/srv/kin')
  assert.equal(seen.verified[0][0].id, 'px-a')
  assert.equal(seen.verified[0][1], '/srv/kin')
})

test('a proxy the pool no longer knows gets its network back but no helper', async () => {
  let ensured = 0
  const r = await reprovisionEgress({
    projectRoot: '/srv/kin',
    live: { proxyIds: ['px-a'], vmIds: [], proxies: [{ id: 'px-a' }], complete: true },
    apply: true,
    ensureProxyEgress: async () => {
      ensured += 1
      return { ok: true }
    },
    proxyEgressReady: () => ({ ok: true }),
    reprovision: async (opts) => {
      const e = await opts.ensureEgress({ proxy_id: 'px-vanished', network: 'kin-eg-px-vanished' })
      await opts.verifyExit({ proxy_id: 'px-vanished', network: 'kin-eg-px-vanished' })
      return {
        dryRun: false,
        ok: true,
        target: 'pool',
        phases: [{ name: 'helpers', ok: true, detail: e.skipped }],
        feasibility: { checks: [] },
      }
      // The teardown still happened, so nothing is left holding its old range.
    },
  })

  assert.equal(ensured, 0, 'no helper may be started against a record we do not have')
  assert.match(JSON.stringify(r.phases), /no longer in the pool/)
})

test('a dry reprovision passes the dry flag straight through', async () => {
  const r = await reprovisionEgress({
    projectRoot: '/srv/kin',
    live: LIVE,
    reprovision: async (opts) => {
      assert.equal(opts.dryRun, true)
      return { dryRun: true, target: 'pool', phases: [], feasibility: { checks: [] }, lines: ['build ...'] }
    },
  })

  assert.equal(r.dryRun, true)
  assert.deepEqual(r.lines, ['build ...'])
})

test('a rollback is driven by target and snapshot directory', async () => {
  let got = null
  await reprovisionEgress({
    projectRoot: '/srv/kin',
    live: LIVE,
    apply: true,
    target: 'snapshot',
    snapshotDir: '/srv/kin/data/run/reprovision/123',
    reprovision: async (opts) => {
      got = opts
      return { dryRun: false, ok: true, target: 'snapshot', phases: [], feasibility: { checks: [] } }
    },
  })

  assert.equal(got.target, 'snapshot')
  assert.equal(got.snapshotDir, '/srv/kin/data/run/reprovision/123')
})

// ---------- executors ----------

test('the shell runner reports failure instead of throwing', () => {
  const run = shellRunner()

  const ok = run(['node', '-e', 'process.stdout.write("hi")'])
  assert.equal(ok.ok, true)
  assert.equal(ok.stdout, 'hi')

  const bad = run(['node', '-e', 'process.exit(3)'])
  assert.equal(bad.ok, false)

  const missing = run(['definitely-not-a-real-binary-xyz'])
  assert.equal(missing.ok, false)
  assert.ok(missing.stderr.length > 0)
})

test('the executors front docker, iptables and ip', () => {
  const calls = []
  const execs = maintenanceExecutors((argv) => {
    calls.push(argv)
    return { ok: true, stdout: '' }
  })

  execs.runDocker(['network', 'ls'])
  execs.runIptables(['-t', 'nat', '-S'])
  execs.runIp(['-o', 'link', 'show'])

  assert.deepEqual(calls, [
    ['docker', 'network', 'ls'],
    ['iptables', '-t', 'nat', '-S'],
    ['ip', '-o', 'link', 'show'],
  ])
})

test('slotsStillOnEgress lists slot containers still attached to per-proxy egress network', async () => {
  const run = async (args) => {
    assert.deepEqual(args.slice(0, 3), ['docker', 'network', 'inspect'])
    assert.equal(args.at(-1), 'kin-eg-px-42db2212')
    // The real container names: containerName() drops the `vm-` prefix, so vm-06 is `kin-06`.
    return { ok: true, stdout: `${['vm-06', 'vm-31', 'vm-100', 'vm-codex-1'].map(containerName).join(' ')} \n` }
  }
  // Without the registry's ids only the name is known.
  assert.deepEqual(await slotsStillOnEgress('px-42db2212', { run }), ['06', '31', '100', 'codex-1'])
  // With them each container maps back to the slot id the panel shows; a container no slot owns keeps its name.
  assert.deepEqual(
    await slotsStillOnEgress('px-42db2212', { run, vmIds: ['vm-06', 'vm-31', 'vm-100', 'vm-codex-1'] }),
    ['vm-06', 'vm-31', 'vm-100', 'vm-codex-1'],
  )
  assert.deepEqual(await slotsStillOnEgress('px-42db2212', { run, vmIds: ['vm-06'] }), [
    'vm-06',
    '31',
    '100',
    'codex-1',
  ])
})

test('slotsStillOnEgress ignores egress sidecars, shared networks, and absent networks', async () => {
  assert.deepEqual(
    await slotsStillOnEgress('px-1', {
      run: async () => ({
        ok: true,
        stdout: 'kin-cp-egress-px-1 kin-egress-px-1 kin-eg-px-1-dns kin-slot1-egress kin-proxy-px-1 \n',
      }),
    }),
    [],
  )
  assert.deepEqual(
    await slotsStillOnEgress('shared', {
      run: async () => {
        throw new Error('shared network must not be inspected as per-proxy teardown')
      },
    }),
    [],
  )
  assert.deepEqual(await slotsStillOnEgress('px-1', { run: async () => ({ ok: true, stdout: '\n' }) }), [])
  assert.deepEqual(
    await slotsStillOnEgress('px-1', { run: async () => ({ ok: false, stderr: 'Error: No such network' }) }),
    [],
  )
})

test('slotEgressFollowsProxy flags a running per-vm container stranded on an old network', () => {
  const inspect = () => ({
    status: 'found',
    container: { running: true, networkMode: 'kin-eg-px-42db2212' },
  })
  const r = slotEgressFollowsProxy('slot-alpha', 'px-2422df94', { inspect, enabled: true })
  assert.equal(r.ok, false)
  assert.equal(r.network, 'kin-eg-px-42db2212')
  assert.equal(r.want, 'kin-eg-px-2422df94')
})

test('slotEgressFollowsProxy handles moved, shared-egress, remote-node, host-Codex, stopped, and missing containers', () => {
  const found = (c) => () => ({ status: 'found', container: c })
  assert.equal(
    slotEgressFollowsProxy('a', 'px-2422df94', {
      inspect: found({ running: true, networkMode: 'kin-eg-px-2422df94' }),
      enabled: true,
    }).ok,
    true,
  )
  assert.equal(
    slotEgressFollowsProxy('a', 'px-2422df94', {
      vm: { id: 'a', runtime: { egress_mode: 'shared' } },
      inspect: found({ running: true, networkMode: 'kin-eg-shared' }),
      enabled: true,
    }).ok,
    true,
  )
  assert.equal(
    slotEgressFollowsProxy('a', 'px-2422df94', {
      vm: { id: 'a', node_id: 'node-2' },
      inspect: () => {
        throw new Error('remote node slot must not inspect controller docker')
      },
      enabled: true,
    }).checked,
    false,
  )
  assert.equal(
    slotEgressFollowsProxy('a', 'px-2422df94', {
      vm: { id: 'a', family: 'codex', codex_kernel: true, runtime: { type: 'host' } },
      inspect: () => {
        throw new Error('host codex slot must not inspect docker')
      },
      enabled: true,
    }).checked,
    false,
  )
  assert.equal(
    slotEgressFollowsProxy('a', 'px-1', {
      inspect: found({ running: false, networkMode: 'kin-eg-px-old' }),
      enabled: true,
    }).ok,
    true,
  )
  assert.equal(slotEgressFollowsProxy('a', 'px-1', { inspect: () => ({ status: 'missing' }), enabled: true }).ok, true)
  assert.equal(
    slotEgressFollowsProxy('a', 'px-1', {
      inspect: () => {
        throw new Error('must not be called')
      },
      enabled: false,
    }).checked,
    false,
  )
  assert.equal(
    slotEgressFollowsProxy('a', 'px-1', {
      inspect: () => ({ status: 'error', error: 'daemon down' }),
      enabled: true,
    }).ok,
    null,
  )
})

test('panel DELETE /api/panel/proxies/:id returns 409 proxy_still_in_use while a slot container remains attached', async (t) => {
  const root = tmpRoot(t)
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  fs.writeFileSync(path.join(root, 'vms', 'vm-06.json'), JSON.stringify({ id: 'vm-06', name: 'slot six' }))
  // The real guard over a fake docker: the 409 must name the slot id the panel shows (`vm-06`), not the
  // container name (`kin-06`), so the route has to pass the registry's ids through.
  let attached = [containerName('vm-06')]
  const fakeDocker = async () => ({ ok: true, stdout: `${attached.join(' ')} ` })
  let removed = 0
  const tornDown = []
  const response = {}
  const handlePanel = createPanelHandler({
    cfg: { paths: { project: root }, vm: { id: null } },
    routingConfig: {},
    requireAuth(req) {
      req.panelRole = 'admin'
      req.panelUser = 'u-admin'
      return true
    },
    json(_res, status, payload) {
      response.status = status
      response.body = payload
      return true
    },
    readBody: async () => ({ vm_id: 'slot-alpha' }),
    slotsStillOnEgress: (id, opts) => slotsStillOnEgress(id, { ...opts, run: fakeDocker }),
    stopProxyEgress: (_project, id) => {
      tornDown.push(id)
      return { ok: true }
    },
    proxyPool: {
      getById: (id) => ({ id, bound_vm_ids: [] }),
      snapshot: () => ({ proxies: [{ id: 'px-old', bound_vm_ids: [] }] }),
      unbind: (id) => ({ ok: true, proxy: { id, bound_vm_ids: [] }, unbound_vm_ids: [] }),
      remove: (id) => {
        removed += 1
        return { ok: true, removed: { id } }
      },
    },
  })

  await handlePanel({ method: 'DELETE', headers: {} }, {}, new URL('http://localhost/api/panel/proxies/px-old'))
  assert.equal(response.status, 409)
  assert.equal(response.body.error.code, 'proxy_still_in_use')
  assert.deepEqual(response.body.error.details.vm_ids, ['vm-06'])
  assert.match(response.body.error.message, /vm-06/)
  assert.equal(removed, 0)
  assert.deepEqual(tornDown, [])

  await handlePanel({ method: 'POST', headers: {} }, {}, new URL('http://localhost/api/panel/proxies/px-old/unbind'))
  assert.equal(response.status, 200)
  assert.deepEqual(tornDown, [])

  attached = []
  await handlePanel({ method: 'DELETE', headers: {} }, {}, new URL('http://localhost/api/panel/proxies/px-old'))
  assert.equal(response.status, 200)
  assert.equal(removed, 1)
  assert.deepEqual(tornDown, ['px-old'])
})

// A rebind that finds the container on the old egress network holds the slot out of the pool
// (maintenance / proxy_rebind_egress_stale). Nothing re-checked it afterwards, so a slot whose
// container and exit had recovered stayed 不可调度 until someone cleared it by hand.
function stalePool(t, ids = ['vm-01']) {
  const root = tmpRoot(t)
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  for (const id of ids) {
    fs.writeFileSync(
      path.join(root, 'vms', `${id}.json`),
      JSON.stringify({
        id,
        name: id,
        status: 'running',
        schedulable: true,
        proxy: { id: 'px-new', url: 'socks5h://127.0.0.1:1080', host: '127.0.0.1', port: 1080 },
        proxy_cli_enabled: true,
      }),
    )
    setScheduleHold(root, id, 'maintenance', { tag: REBIND_EGRESS_STALE_TAG })
  }
  return root
}

const heldTag = (root, id) => getVm(root, id, { mergeRuntime: false }).schedule_hold?.detail?.tag ?? null

test('the stale-egress hold tag is the one the rebind routes write', () => {
  assert.equal(REBIND_EGRESS_STALE_TAG, 'proxy_rebind_egress_stale')
})

test('reconcileRebindEgressStaleHolds lifts the hold once the running container is back on the bound network', async (t) => {
  const root = stalePool(t)
  assert.equal(getVm(root, 'vm-01', { mergeRuntime: false }).schedulable, false)
  const calls = []
  const lifted = await reconcileRebindEgressStaleHolds(root, {
    check: (id, proxyId, opts) => {
      calls.push([id, proxyId, opts.vm?.id])
      return { ok: true, checked: true, network: 'kin-eg-px-new' }
    },
  })
  assert.deepEqual(lifted, ['vm-01'])
  assert.deepEqual(calls, [['vm-01', 'px-new', 'vm-01']])
  const vm = getVm(root, 'vm-01', { mergeRuntime: false })
  assert.equal(vm.schedule_hold, undefined)
  assert.equal(vm.schedulable, true)
})

test('reconcileRebindEgressStaleHolds also lifts when the egress check no longer applies', async (t) => {
  const root = stalePool(t)
  assert.deepEqual(await reconcileRebindEgressStaleHolds(root, { check: () => ({ ok: true, checked: false }) }), [
    'vm-01',
  ])
  assert.equal(heldTag(root, 'vm-01'), null)
})

test('reconcileRebindEgressStaleHolds keeps the hold unless the container is verified on the bound network', async (t) => {
  const root = stalePool(t)
  const verdicts = [
    [
      'still stranded on the old network',
      { ok: false, checked: true, network: 'kin-eg-px-old', want: 'kin-eg-px-new' },
    ],
    ['docker inspect failed', { ok: null, checked: false, error: 'inspect_failed' }],
    ['container stopped or missing: nothing proves where it restarts', { ok: true, checked: true, running: false }],
    ['no verdict at all', undefined],
  ]
  for (const [label, verdict] of verdicts) {
    assert.deepEqual(await reconcileRebindEgressStaleHolds(root, { check: () => verdict }), [], label)
    assert.equal(heldTag(root, 'vm-01'), REBIND_EGRESS_STALE_TAG, label)
    assert.equal(getVm(root, 'vm-01', { mergeRuntime: false }).schedulable, false, label)
  }
})

test('reconcileRebindEgressStaleHolds only touches that exact hold, and skips slots with no bound proxy', async (t) => {
  const root = stalePool(t, ['vm-stale', 'vm-reload', 'vm-kernel', 'vm-proxy', 'vm-free', 'vm-noproxy'])
  setScheduleHold(root, 'vm-reload', 'maintenance', { tag: 'proxy_rebind_worker_reload' })
  setScheduleHold(root, 'vm-kernel', 'maintenance', { tag: 'kernel_update' })
  // Same tag, different hold kind: only the reason tells it apart from the one we own.
  setScheduleHold(root, 'vm-proxy', HOLD_PROXY, { tag: REBIND_EGRESS_STALE_TAG, message: 'proxy_probe_failed' })
  // vm-free has no hold at all; vm-noproxy keeps the stale hold but has no exit to verify against.
  const free = path.join(root, 'vms', 'vm-free.json')
  const rec = JSON.parse(fs.readFileSync(free, 'utf8'))
  delete rec.schedule_hold
  fs.writeFileSync(free, JSON.stringify(rec))
  const noproxy = path.join(root, 'vms', 'vm-noproxy.json')
  const rec2 = JSON.parse(fs.readFileSync(noproxy, 'utf8'))
  rec2.proxy = null
  fs.writeFileSync(noproxy, JSON.stringify(rec2))
  const asked = []
  const lifted = await reconcileRebindEgressStaleHolds(root, {
    check: (id) => {
      asked.push(id)
      return { ok: true, checked: true, network: 'kin-eg-px-new' }
    },
  })
  assert.deepEqual(lifted, ['vm-stale'])
  assert.deepEqual(asked, ['vm-stale'], 'the check runs only for slots that actually carry the stale hold and an exit')
  assert.equal(heldTag(root, 'vm-stale'), null)
  assert.equal(heldTag(root, 'vm-reload'), 'proxy_rebind_worker_reload')
  assert.equal(heldTag(root, 'vm-kernel'), 'kernel_update')
  assert.equal(getVm(root, 'vm-proxy', { mergeRuntime: false }).schedule_hold.reason, HOLD_PROXY)
  assert.equal(heldTag(root, 'vm-noproxy'), REBIND_EGRESS_STALE_TAG)
})

test('reconcileRebindEgressStaleHolds does not lift a hold that a newer rebind rewrote while the check ran', async (t) => {
  const root = stalePool(t)
  const before = getVm(root, 'vm-01', { mergeRuntime: false }).schedule_hold.at
  const lifted = await reconcileRebindEgressStaleHolds(root, {
    check: () => {
      // A second rebind lands on the old network again between our docker inspect and our write.
      const later = new Date(Date.parse(before) + 5000).toISOString()
      const file = path.join(root, 'vms', 'vm-01.json')
      const rec = JSON.parse(fs.readFileSync(file, 'utf8'))
      rec.schedule_hold = { reason: 'maintenance', detail: { tag: REBIND_EGRESS_STALE_TAG }, at: later }
      fs.writeFileSync(file, JSON.stringify(rec))
      return { ok: true, checked: true, network: 'kin-eg-px-new' }
    },
  })
  assert.deepEqual(lifted, [])
  assert.equal(heldTag(root, 'vm-01'), REBIND_EGRESS_STALE_TAG)
  assert.notEqual(getVm(root, 'vm-01', { mergeRuntime: false }).schedule_hold.at, before)
})

test('slow Docker inspection yields to timers and cannot clear a changed proxy with the same hold', async (t) => {
  const root = stalePool(t)
  const savedPath = process.env.PATH
  const savedMock = process.env.KIN_CRS_MOCK
  t.after(() => {
    process.env.PATH = savedPath
    if (savedMock === undefined) delete process.env.KIN_CRS_MOCK
    else process.env.KIN_CRS_MOCK = savedMock
  })
  fs.writeFileSync(path.join(root, 'docker'), '#!/bin/sh\n/bin/sleep 0.1\necho "true|kin-eg-px-new"\n', { mode: 0o700 })
  process.env.PATH = root
  process.env.KIN_CRS_MOCK = '0'
  const file = path.join(root, 'vms', 'vm-01.json')
  const record = JSON.parse(fs.readFileSync(file, 'utf8'))
  const pending = Promise.resolve(reconcileRebindEgressStaleHolds(root))
  const first = await Promise.race([
    pending.then(() => 'sweep'),
    new Promise((resolve) => setTimeout(resolve, 0, 'timer')),
  ])
  assert.equal(first, 'timer')
  fs.writeFileSync(file, JSON.stringify({ ...record, proxy: { ...record.proxy, id: 'px-other' } }))
  assert.deepEqual(await pending, [])
  assert.deepEqual(JSON.parse(fs.readFileSync(file, 'utf8')).schedule_hold, record.schedule_hold)
  fs.writeFileSync(file, JSON.stringify(record))
  assert.deepEqual(await reconcileRebindEgressStaleHolds(root), ['vm-01'])
})

test('sweeps cap inspections, skip overlapping ticks and abandon results after handover', async (t) => {
  const ids = ['vm-01', 'vm-02', 'vm-03', 'vm-04', 'vm-05']
  const root = stalePool(t, ids)
  const gate = Promise.withResolvers()
  let active = true
  let calls = 0
  const options = {
    isActive: () => active,
    check: async () => {
      calls++
      await gate.promise
      return { ok: true, checked: true }
    },
  }
  const first = reconcileRebindEgressStaleHolds(root, options)
  assert.equal(calls, 4)
  assert.deepEqual(await reconcileRebindEgressStaleHolds(root, options), [])
  active = false
  gate.resolve()
  assert.deepEqual(await first, [])
  assert.equal(calls, 4)
  for (const id of ids) assert.equal(heldTag(root, id), REBIND_EGRESS_STALE_TAG)
})
