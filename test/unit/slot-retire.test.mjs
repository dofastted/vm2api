import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createSlotRetirer, isRetiring, lifecycleView, RETIRE_STEPS } from '../../src/lib/vm/slot-retire.mjs'
import { getVm, listVms, patchVmRecord } from '../../src/lib/vm/vm-registry.mjs'
import { invalidateReadCache } from '../../src/lib/vm/vm-file.mjs'
import { isCredentialRefreshTarget } from '../../src/lib/oauth/credential-refresh-monitor.mjs'
import { reviveDownSlots } from '../../src/lib/vm/slot-recovery.mjs'
import { recreateVmFiles } from '../../src/lib/vm/vm-recreate.mjs'

const PKG = (id, credential = true) => ({
  type: 'vm2api-vm-package',
  vm: { name: id },
  ...(credential
    ? { credential: { platform: 'anthropic', export: { accounts: [{ credentials: { refresh_token: 'rt' } }] } } }
    : {}),
})

function seed(root, id, extra = {}) {
  const dir = path.join(root, 'vms')
  fs.mkdirSync(path.join(dir, id, 'cli-home', '.claude'), { recursive: true })
  fs.writeFileSync(path.join(dir, id, 'cli-home', '.claude', 'credentials.json'), '{"refresh_token":"rt"}')
  fs.writeFileSync(
    path.join(dir, `${id}.json`),
    JSON.stringify({ id, name: id, status: 'stopped', claude: { email: 'A@B.C' }, proxy: { id: 'px-1' }, ...extra }),
  )
  invalidateReadCache()
}

function harness(root, o = {}) {
  const calls = []
  const events = []
  const proxies = new Map([['px-1', { id: 'px-1', bound_vm_ids: ['cf-1', ...(o.sharedWith || [])] }]])
  let inflight = o.inflight ?? 0
  let clock = o.now ?? Date.now()
  const vmFile = (id) => path.join(root, 'vms', `${id}.json`)
  const deps = {
    projectRoot: root,
    archiveRoot: o.archiveRoot || path.join(root, 'data', 'archive', 'slots'),
    getVm,
    patchVm: patchVmRecord,
    listVms,
    now: () => clock,
    drainTimeoutSec: () => o.drainTimeoutSec ?? 120,
    ownerId: o.ownerId || 'blue:1',
    isLeader: o.isLeader || (() => true),
    watchdog: {
      hold: (id, tag) => calls.push(['hold', id, tag]),
      release: (id, tag) => calls.push(['release', id, tag]),
      forget: (id) => calls.push(['forget', id]),
    },
    waitForSlotDrain: async () => ({ ok: inflight === 0, inflight }),
    maintenanceHold: {
      apply: (id) => calls.push(['maintenance', id]),
      clear: (id) => calls.push(['maintenance_clear', id]),
      restore: (id, hold) => calls.push(['maintenance_restore', id, hold.reason]),
    },
    exportPackage: (id) => ({ ok: true, package: o.pkg ? o.pkg(id) : PKG(id) }),
    teardown: async (vm, opts) => {
      calls.push(['teardown', vm.id, Boolean(opts.force)])
      return o.teardown ? o.teardown(vm, opts) : { ok: true }
    },
    proxyPool: {
      unbindVm(id) {
        calls.push(['unbind', id])
        for (const p of proxies.values()) p.bound_vm_ids = p.bound_vm_ids.filter((x) => x !== id)
      },
      markRetired(id, info) {
        calls.push(['retired', id, info.email])
        const p = proxies.get(id)
        if (p) p.retired_for = [...(p.retired_for || []).filter((e) => e.slot_id !== info.slot_id), info]
      },
      findByVmId: (vmId) => [...proxies.values()].find((p) => p.bound_vm_ids.includes(vmId)) || null,
      flushConfirmed: async () => o.flush?.() ?? { ok: true },
      getById: (id) => proxies.get(id),
    },
    stopProxyEgress: (id) => {
      calls.push(['egress_stop', id])
      o.afterEgressStop?.(proxies)
    },
    syncScheduler: async () => {
      calls.push(['sync'])
      return { ok: true }
    },
    supplierTags: { get: () => ({ supplier_id: 'platform-self' }), remove: (_k, id) => calls.push(['tag_remove', id]) },
    removeVmRows: async (id) => {
      // Files first, then rows: nothing may be left that would upsert the row again.
      calls.push(['rows', id, fs.existsSync(vmFile(id))])
      return o.removeVmRows ? o.removeVmRows(id) : { ok: true }
    },
    markIdentityInactive: (id) => calls.push(['identity_inactive', id]),
    recordEvent: (ev) => events.push(ev),
    onCredentialEnded: (ev) => events.push({ eventType: 'ended', ...ev }),
    removeSlotFiles: (vm) => {
      calls.push(['files', vm.id])
      fs.rmSync(path.join(root, 'vms', vm.id), { recursive: true, force: true })
      fs.rmSync(vmFile(vm.id), { force: true })
      invalidateReadCache()
    },
    log: { warn() {} },
    ...o.deps,
  }
  return {
    retirer: createSlotRetirer(deps),
    calls,
    events,
    proxies,
    setInflight: (n) => {
      inflight = n
    },
    advance: (ms) => {
      clock += ms
    },
  }
}

function withRoot(fn) {
  return async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'slot-retire-'))
    try {
      await fn(root)
    } finally {
      fs.rmSync(root, { recursive: true, force: true })
    }
  }
}

const archiveFiles = (root) => {
  const out = []
  const walk = (d) => {
    for (const e of fs.readdirSync(d, { withFileTypes: true })) {
      const p = path.join(d, e.name)
      if (e.isDirectory()) walk(p)
      else out.push(p)
    }
  }
  const base = path.join(root, 'data', 'archive', 'slots')
  if (fs.existsSync(base)) walk(base)
  return out
}

test(
  'idle slot: archive before destroy, slot files before DB rows, sync after; plain 0600 package',
  withRoot(async (root) => {
    seed(root, 'cf-1')
    const h = harness(root)
    const r = await h.retirer.retireNow('cf-1', { actor: 'operator' })
    assert.equal(r.ok, true, JSON.stringify(r))
    assert.equal(r.archived, true)
    assert.equal(getVm(root, 'cf-1'), null)
    const order = h.calls.map((c) => c[0])
    assert.ok(order.indexOf('teardown') < order.indexOf('unbind'))
    assert.ok(order.indexOf('files') < order.indexOf('rows'), 'files are removed before the rows')
    assert.deepEqual(
      h.calls.filter((c) => c[0] === 'rows').map((c) => c[2]),
      [false, false],
      'vm.json no longer exists whenever rows are deleted (and once more after the sync)',
    )
    assert.ok(order.indexOf('sync') > order.indexOf('rows') && order.lastIndexOf('rows') > order.indexOf('sync'))
    const files = archiveFiles(root)
    const pkg = files.find((f) => f.endsWith('credential.pkg.json'))
    assert.ok(pkg && files.some((f) => f.endsWith('record.json')))
    assert.equal(fs.statSync(pkg).mode & 0o777, 0o600)
    assert.equal(fs.statSync(path.dirname(pkg)).mode & 0o777, 0o700)
    assert.equal(JSON.parse(fs.readFileSync(pkg, 'utf8')).credential.platform, 'anthropic')
    const rec = JSON.parse(fs.readFileSync(path.join(path.dirname(pkg), 'record.json'), 'utf8'))
    assert.deepEqual(rec.missing, [])
    assert.equal(rec.final.state, 'archived')
    assert.ok(h.events.some((e) => e.eventType === 'lifecycle_archived'))
  }),
)

test(
  'a dead slot whose tokens were cleared is archived as is, gaps recorded, not blocked',
  withRoot(async (root) => {
    seed(root, 'cf-1', { unschedulable: { reason: 'oauth_invalid_grant' } })
    fs.mkdirSync(path.join(root, 'vms', 'cf-1', 'kvm', 'fingerprint'), { recursive: true })
    const h = harness(root, { pkg: (id) => PKG(id, false) })
    const r = await h.retirer.retireNow('cf-1')
    assert.equal(r.archived, true, JSON.stringify(r))
    assert.deepEqual(r.summary.archive_missing, ['credential', 'fingerprint'])
    const rec = archiveFiles(root).find((f) => f.endsWith('record.json'))
    assert.deepEqual(JSON.parse(fs.readFileSync(rec, 'utf8')).missing, ['credential', 'fingerprint'])
  }),
)

test(
  'archive cannot be written → nothing destroyed, slot stays retiring, repeat DELETE says archive_failed',
  withRoot(async (root) => {
    seed(root, 'cf-1')
    const blocker = path.join(root, 'blocker')
    fs.writeFileSync(blocker, 'x')
    const h = harness(root, { archiveRoot: path.join(blocker, 'slots') })
    for (let i = 0; i < 2; i++) {
      const r = await h.retirer.retireNow('cf-1')
      assert.equal(r.ok, false)
      assert.equal(r.code, 'archive_failed')
    }
    assert.equal(
      h.calls.some((c) => c[0] === 'teardown'),
      false,
    )
    assert.equal(isRetiring(getVm(root, 'cf-1')), true)
    assert.deepEqual(getVm(root, 'cf-1').lifecycle.retire.done, ['lock', 'drain'])
  }),
)

test(
  'busy slot: 202-style pending at once; drain never blocks the executor and gives up waiting after the timeout',
  withRoot(async (root) => {
    seed(root, 'cf-1')
    const h = harness(root, { inflight: 2, drainTimeoutSec: 60 })
    const r = await h.retirer.retireNow('cf-1')
    assert.equal(r.ok, true)
    assert.equal(r.pending, true)
    assert.deepEqual(r.retire.done, ['lock'])
    const vm = getVm(root, 'cf-1')
    assert.equal(vm.lifecycle.retire.attempts, 0, 'waiting for in-flight requests is not a failure')
    assert.equal(vm.lifecycle.retire.lease, undefined, 'the lease is released while waiting')
    // Still busy, within the timeout: the tick returns at once.
    const t0 = Date.now()
    await h.retirer.runSteps('cf-1')
    assert.ok(Date.now() - t0 < 1000)
    assert.ok(getVm(root, 'cf-1'))
    // Past the timeout, the run proceeds even though requests are still in flight.
    h.advance(61_000)
    const done = await h.retirer.runSteps('cf-1')
    assert.equal(done.archived, true)
  }),
)

test(
  'a failure after archive resumes at the failed step; archive is not redone',
  withRoot(async (root) => {
    seed(root, 'cf-1')
    let fail = true
    const h = harness(root, { flush: () => (fail ? { ok: false, error: 'pg down' } : { ok: true }) })
    const r = await h.retirer.retireNow('cf-1')
    assert.equal(r.code, 'proxy_persist_failed')
    assert.equal(
      h.calls.some((c) => c[0] === 'files' || c[0] === 'rows'),
      false,
    )
    const firstArchive = getVm(root, 'cf-1').lifecycle.retire.archive.dir
    fail = false
    const again = await h.retirer.runSteps('cf-1')
    assert.equal(again.archived, true)
    assert.equal(h.calls.filter((c) => c[0] === 'teardown').length, 1)
    assert.equal(archiveFiles(root).filter((f) => f.endsWith('credential.pkg.json')).length, 1)
    assert.ok(firstArchive)
  }),
)

test(
  'process killed mid-run: a fresh retirer (other color) resumes from the persisted step',
  withRoot(async (root) => {
    seed(root, 'cf-1')
    const blue = harness(root, {
      ownerId: 'blue:1',
      teardown: () => {
        throw new Error('killed')
      },
    })
    await blue.retirer.retireNow('cf-1')
    const persisted = getVm(root, 'cf-1').lifecycle.retire
    assert.deepEqual(persisted.done, ['lock', 'drain', 'archive'])
    const green = harness(root, { ownerId: 'green:2' })
    const r = await green.retirer.runSteps('cf-1')
    assert.equal(r.archived, true)
    assert.equal(
      green.calls.some((c) => c[0] === 'hold'),
      false,
      'lock is not repeated',
    )
  }),
)

test(
  'a live lease from the other color blocks; an expired one is taken over',
  withRoot(async (root) => {
    seed(root, 'cf-1')
    const blue = harness(root, { ownerId: 'blue:1', inflight: 1 })
    await blue.retirer.retireNow('cf-1')
    patchVmRecord(root, 'cf-1', (rec) => {
      rec.lifecycle.retire.lease = { owner: 'blue:1', until: new Date(Date.now() + 60_000).toISOString() }
    })
    const green = harness(root, { ownerId: 'green:2' })
    assert.equal((await green.retirer.runSteps('cf-1')).code, 'retire_lease_held')
    green.advance(61_000)
    assert.equal((await green.retirer.runSteps('cf-1')).archived, true)
  }),
)

test(
  'not leader, or stopped: no step runs; DELETE is accepted (pending) for the leader to finish',
  withRoot(async (root) => {
    seed(root, 'cf-1')
    let leader = false
    const h = harness(root, { isLeader: () => leader })
    const r = await h.retirer.retireNow('cf-1')
    assert.equal(r.pending, true)
    assert.deepEqual(getVm(root, 'cf-1').lifecycle.retire.done, [], 'the intent is recorded, nothing else')
    leader = true
    await h.retirer.stop()
    assert.equal((await h.retirer.runSteps('cf-1')).code, 'not_leader')
    h.retirer.start()
    assert.equal((await h.retirer.runSteps('cf-1')).archived, true)
    await h.retirer.stop()
  }),
)

test(
  'a shared proxy keeps its egress running; the exit is marked for this account only',
  withRoot(async (root) => {
    seed(root, 'cf-1')
    const h = harness(root, { sharedWith: ['cf-2'] })
    await h.retirer.retireNow('cf-1')
    assert.deepEqual(
      h.calls.filter((c) => c[0] === 'retired'),
      [['retired', 'px-1', 'a@b.c']],
    )
    assert.equal(
      h.calls.some((c) => c[0] === 'egress_stop'),
      false,
    )
  }),
)

test(
  'force on a node that answers again falls back to a normal teardown next time',
  withRoot(async (root) => {
    seed(root, 'cf-1', { node_id: 'n1' })
    let first = true
    const h = harness(root, {
      teardown: (_vm, opts) => {
        if (first && opts.force) {
          first = false
          return { ok: false, code: 'node_reachable', error: 'node answers' }
        }
        return { ok: true }
      },
    })
    assert.equal((await h.retirer.retireNow('cf-1', { force: true })).code, 'node_reachable')
    assert.equal(getVm(root, 'cf-1').lifecycle.retire.opts.force, undefined)
    await h.retirer.runSteps('cf-1')
    assert.deepEqual(
      h.calls.filter((c) => c[0] === 'teardown').map((c) => c[2]),
      [true, false],
    )
  }),
)

test(
  'cancel before destroy puts the slot back in service; after destroy it is refused',
  withRoot(async (root) => {
    seed(root, 'cf-1')
    const h = harness(root, { inflight: 1 })
    await h.retirer.retireNow('cf-1')
    const r = await h.retirer.cancel('cf-1', { actor: 'op' })
    assert.equal(r.ok, true, JSON.stringify(r))
    const vm = getVm(root, 'cf-1')
    assert.equal(vm.lifecycle, undefined)
    assert.ok(h.calls.some((c) => c[0] === 'maintenance_clear'))
    assert.ok(h.calls.some((c) => c[0] === 'release' && /^retire:/.test(c[2])))
    assert.ok(h.events.some((e) => e.eventType === 'lifecycle_retire_cancelled'))
    assert.equal((await h.retirer.runSteps('cf-1')).code, 'not_retiring', 'a stale run stops')

    // Archive done, then cancelled: the archive record says so.
    h.setInflight(0)
    const failing = harness(root, { teardown: () => ({ ok: false, code: 'node_not_ready', error: 'x' }) })
    seed(root, 'cf-1')
    patchVmRecord(root, 'cf-1', (rec) => {
      rec.lifecycle = {
        state: 'retiring',
        retire: {
          run_id: 'r2',
          done: ['lock', 'drain', 'archive'],
          started_at: new Date().toISOString(),
          archive: { dir: null },
        },
      }
    })
    assert.equal((await failing.retirer.cancel('cf-1')).ok, true, 'no live run: cancellable after archive')

    // Destroy has run: no way back.
    seed(root, 'cf-1')
    patchVmRecord(root, 'cf-1', (rec) => {
      rec.lifecycle = {
        state: 'retiring',
        retire: {
          run_id: 'r3',
          done: ['lock', 'drain', 'archive', 'destroy_and_release'],
          started_at: new Date().toISOString(),
        },
      }
    })
    const refused = await failing.retirer.cancel('cf-1')
    assert.equal(refused.code, 'retire_not_cancellable')
    // A live lease right after archive means a run may be destroying now.
    patchVmRecord(root, 'cf-1', (rec) => {
      rec.lifecycle.retire.done = ['lock', 'drain', 'archive']
      rec.lifecycle.retire.lease = { owner: 'green:2', until: new Date(Date.now() + 60_000).toISOString() }
    })
    assert.equal((await failing.retirer.cancel('cf-1')).code, 'retire_not_cancellable')
  }),
)

test(
  'the vms row delete runs before and after the sync; a row that will not go is reported, the slot is still archived',
  withRoot(async (root) => {
    seed(root, 'cf-1')
    let n = 0
    const h = harness(root, {
      removeVmRows: () => {
        n += 1
        return n < 2 ? { ok: false, error: 'pg down' } : { ok: true }
      },
    })
    assert.equal((await h.retirer.retireNow('cf-1')).archived, true)
    assert.equal(n, 2, 'once before the scheduler sync, once after')
    assert.equal(h.events.find((e) => e.eventType === 'lifecycle_archived').meta.warnings, undefined)
    const h2 = harness(root, { removeVmRows: () => ({ ok: false, error: 'pg down' }) })
    seed(root, 'cf-1')
    assert.equal((await h2.retirer.retireNow('cf-1')).archived, true)
    const ev = h2.events.find((e) => e.eventType === 'lifecycle_archived')
    assert.match(ev.meta.warnings[0], /vms row/)
  }),
)

test(
  'a retiring slot is not revived, refreshed or recreated by anyone else',
  withRoot(async (root) => {
    seed(root, 'cf-1', { status: 'running', proxy: { id: 'px-1', host: 'h', port: 1 }, claude: { has_refresh: true } })
    assert.equal(isCredentialRefreshTarget(getVm(root, 'cf-1')), true)
    patchVmRecord(root, 'cf-1', (rec) => {
      rec.lifecycle = { state: 'retiring', retire: { run_id: 'r', done: [] } }
    })
    const vm = getVm(root, 'cf-1')
    assert.equal(isCredentialRefreshTarget(vm), false)
    let booted = 0
    await reviveDownSlots({
      vms: [vm],
      powerOn: async () => {
        booted += 1
        return { ok: true }
      },
      inspect: async () => ({ running: false, exists: false }),
      linkReady: () => true,
      logger: { warn() {} },
    })
    assert.equal(booted, 0)
    assert.throws(() => recreateVmFiles(root, vm, { mode: 'traits' }), /retiring/)
    assert.equal(lifecycleView(vm).state, 'retiring')
  }),
)

test('step list', () => {
  assert.deepEqual(RETIRE_STEPS, ['lock', 'drain', 'archive', 'destroy_and_release', 'proxy', 'records'])
})

test(
  'cancel puts back the hold the slot had before the retire lock replaced it',
  withRoot(async (root) => {
    seed(root, 'cf-1', { schedule_hold: { reason: 'proxy_hold', detail: { tag: 'px-1' }, at: 'x' } })
    const h = harness(root, { inflight: 1 })
    assert.equal((await h.retirer.retireNow('cf-1')).pending, true)
    assert.deepEqual(getVm(root, 'cf-1').lifecycle.prior_hold, {
      reason: 'proxy_hold',
      detail: { tag: 'px-1' },
      at: 'x',
    })
    assert.equal((await h.retirer.cancel('cf-1')).ok, true)
    const i = h.calls.findIndex((c) => c[0] === 'maintenance_clear')
    assert.ok(i >= 0)
    assert.deepEqual(h.calls[i + 1], ['maintenance_restore', 'cf-1', 'proxy_hold'], 'cleared, then restored')
    // A slot with no hold before gets nothing restored.
    seed(root, 'cf-2')
    const h2 = harness(root, { inflight: 1 })
    await h2.retirer.retireNow('cf-2')
    await h2.retirer.cancel('cf-2')
    assert.equal(
      h2.calls.some((c) => c[0] === 'maintenance_restore'),
      false,
    )
  }),
)

test(
  'a Codex account that cannot be removed blocks destroy; one already gone does not',
  withRoot(async (root) => {
    const codex = { codex: { email: 'c@x.z' }, claude: undefined, platform: 'openai' }
    seed(root, 'cf-1', codex)
    const failing = harness(root, {
      deps: { removeCodexAccount: async () => ({ ok: false, status: 500, error: 'kernel down' }) },
    })
    const r = await failing.retirer.retireNow('cf-1')
    assert.equal(r.code, 'codex_account_remove_failed')
    assert.match(r.error, /kernel down/)
    assert.equal(
      failing.calls.some((c) => c[0] === 'teardown'),
      false,
    )
    const gone = harness(root, { deps: { removeCodexAccount: async () => ({ ok: false, status: 404 }) } })
    gone.advance(200_000) // past the first run's lease
    assert.equal((await gone.retirer.retireNow('cf-1')).archived, true)
  }),
)

test(
  'a colour switch that brings the binding back after the proxy step is undone before the records go',
  withRoot(async (root) => {
    seed(root, 'cf-1')
    let lost = false
    const h = harness(root, {
      // The new leader loaded the pool before the proxy step and writes the old row back.
      afterEgressStop: (proxies) => {
        if (lost) return
        lost = true
        const p = proxies.get('px-1')
        p.bound_vm_ids = ['cf-1']
        p.retired_for = []
      },
    })
    const r = await h.retirer.retireNow('cf-1', { actor: 'operator' })
    assert.equal(r.ok, true, JSON.stringify(r))
    const p = h.proxies.get('px-1')
    assert.deepEqual(p.bound_vm_ids, [])
    assert.deepEqual(
      p.retired_for.map((e) => [e.slot_id, e.email]),
      [['cf-1', 'a@b.c']],
    )
    assert.equal(h.calls.filter((c) => c[0] === 'unbind').length, 2)
    const order = h.calls.map((c) => c[0])
    assert.ok(order.lastIndexOf('unbind') < order.indexOf('files'), 'released again before the slot files go')
  }),
)

test(
  'a release that held is not repeated in the records step',
  withRoot(async (root) => {
    seed(root, 'cf-1')
    const h = harness(root)
    const r = await h.retirer.retireNow('cf-1', { actor: 'operator' })
    assert.equal(r.ok, true, JSON.stringify(r))
    assert.equal(h.calls.filter((c) => c[0] === 'unbind').length, 1)
  }),
)
