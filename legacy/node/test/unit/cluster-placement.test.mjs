import test from 'node:test'
import assert from 'node:assert/strict'
import crypto from 'node:crypto'
import { execFileSync } from 'node:child_process'
import { EventEmitter } from 'node:events'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import ssh2 from 'ssh2'
import { ClusterManager } from '../../src/lib/cluster/cluster-manager.mjs'
import {
  awaitSlotImageBuild,
  bindPlacement,
  nodeImageBuildRunning,
  remoteSlotOwner,
  startSlotImageBuild,
  unbindPlacement,
} from '../../src/lib/cluster/placement.mjs'
import {
  inspectClusterPayloadChanges,
  refreshClusterSlotPayloads,
  refreshNodeSlotPayload,
  remoteIptablesScript,
  slotEgressNames,
} from '../../src/lib/cluster/remote-slot.mjs'
import {
  ensureRemoteOfficialCredentialLink,
  pushCragSlot,
  pushSlotBinaries,
  pushSlotCredentials,
  pushSlotFiles,
  reconcileSlotCredentials,
  remoteSlotPath,
  stageFreshClaudeKernels,
} from '../../src/lib/cluster/remote-slot-files.mjs'
import { cragSlotPayload, slotImageAction, slotImageSpec } from '../../src/lib/cluster/slot-image.mjs'
import { slotHost } from '../../src/lib/vm/slot-host.mjs'
import { tarStream } from '../../src/lib/cluster/tar.mjs'
import { SocketRelay } from '../../src/lib/cluster/socket-relay.mjs'
import { connectSsh } from '../../src/lib/cluster/ssh-link.mjs'
import { iptablesPlan } from '../../src/lib/vm/egress.mjs'
import { PoolScheduler } from '../../src/lib/pool/pool-scheduler.mjs'
import { createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'
import { getVm, listVms } from '../../src/lib/vm/vm-registry.mjs'
import { atomicWriteJson } from '../../src/lib/vm/vm-file.mjs'
import { seedEncryptedPackage } from '../../../../test/fixtures/crag-license.mjs'
const { Server, utils } = ssh2

function tmpDir(prefix) {
  return fs.mkdtempSync(path.join(os.tmpdir(), prefix))
}

/**
 * In-memory SFTP + exec double: enough of ssh2's client surface for remote-slot-files.
 * `links` holds symlinks a guest planted; opening or reading through one fails like
 * O_EXCL / O_NOFOLLOW would, so a follow-the-link regression shows up as a leak.
 */
function fakeNode(files = new Map()) {
  const sftp = new EventEmitter()
  const ok = (cb, v) => setImmediate(() => cb(null, v))
  const fail = (cb, msg) => setImmediate(() => cb(Object.assign(new Error(msg), { code: 4 })))
  const modes = new Map()
  const links = new Map()
  const handles = new Map()
  const published = []
  const symlinksCreated = []
  sftp.lstat = (p, cb) => {
    if (!files.has(p) && !links.has(p)) return setImmediate(() => cb(Object.assign(new Error('missing'), { code: 2 })))
    return ok(cb, { isFile: () => files.has(p), isSymbolicLink: () => links.has(p) })
  }
  sftp.open = (p, flags, attrs, cb) => {
    if (flags !== 'wx') return fail(cb, `unexpected flags ${flags}`)
    if (files.has(p) || links.has(p)) return fail(cb, 'EEXIST')
    const h = Buffer.from(String(handles.size))
    handles.set(h.toString(), { p, chunks: [] })
    files.set(p, Buffer.alloc(0))
    modes.set(p, attrs.mode)
    ok(cb, h)
  }
  sftp.write = (h, buf, off, len, _pos, cb) => {
    handles.get(h.toString()).chunks.push(Buffer.from(buf.subarray(off, off + len)))
    ok(cb)
  }
  sftp.fchmod = (h, mode, cb) => {
    modes.set(handles.get(h.toString()).p, mode)
    ok(cb)
  }
  sftp.fchown = (_h, _u, _g, cb) => ok(cb)
  sftp.close = (h, cb) => {
    const e = handles.get(h.toString())
    files.set(e.p, Buffer.concat(e.chunks))
    ok(cb)
  }
  sftp.unlink = (p, cb) => {
    files.delete(p)
    links.delete(p)
    ok(cb)
  }
  sftp.ext_openssh_rename = (from, to, cb) => {
    published.push(to)
    if (links.has(from)) {
      links.set(to, links.get(from))
      links.delete(from)
      files.delete(to)
      return ok(cb)
    }
    links.delete(to)
    files.set(to, files.get(from))
    modes.set(to, modes.get(from))
    files.delete(from)
    ok(cb)
  }
  sftp.readlink = (p, cb) => (links.has(p) ? ok(cb, links.get(p)) : fail(cb, 'not a symbolic link'))
  sftp.symlink = (target, link, cb) => {
    symlinksCreated.push(link)
    links.set(link, target)
    ok(cb)
  }
  const client = {
    sftp: (cb) => ok(cb, sftp),
    exec: (cmd, cb) => {
      const stream = new EventEmitter()
      stream.stderr = new EventEmitter()
      stream.close = () => {}
      ok(cb, stream)
      // readRemoteFileNoFollow: dd … | base64. Missing → exit 3; symlink → refused.
      // The path sits inside `bash -c '…'`, so its own quotes arrive as '\''…'\''.
      const m = /f='\\''(.+?)'\\''.*iflag=nofollow/.exec(cmd)
      let code = 0
      let out = ''
      if (m) {
        const p = m[1]
        if (links.has(p)) code = 1
        else if (!files.has(p)) code = 3
        else out = files.get(p).toString('base64')
      }
      const hash = /f='\\''(.+?)'\\''.*sha256sum/.exec(cmd)
      if (hash) {
        const p = hash[1]
        if (links.has(p) || !files.has(p)) code = 3
        else out = `${crypto.createHash('sha256').update(files.get(p)).digest('hex')}  ${p}\n`
      }
      setImmediate(() => {
        if (out) stream.emit('data', Buffer.from(out))
        if (code === 1) stream.stderr.emit('data', Buffer.from('Too many levels of symbolic links'))
        stream.emit('exit', code)
        stream.emit('close')
      })
    },
  }
  const host = { uid: 1000, gid: 1000, home: '/home/ubuntu', root: '/home/ubuntu/.vm2api', sudo: true }
  return {
    files,
    modes,
    links,
    published,
    symlinksCreated,
    session: { nodeId: 'node-t', client, host },
    remoteCred: `${host.root}/vms/vm-07/claude/credentials.json`,
  }
}

function localSlot(cred) {
  const slotDir = path.join(tmpDir('kin-remote-slot-'), 'vm-07')
  fs.mkdirSync(path.join(slotDir, 'cli-home', '.claude'), { recursive: true })
  if (cred != null) {
    const file = path.join(slotDir, 'cli-home', '.claude', 'credentials.json')
    fs.writeFileSync(file, cred)
    // Explicit chmod: the create mode is umask-masked (077 shells would turn 0444 into 0400).
    fs.chmodSync(file, 0o444)
  }
  return slotDir
}

const vm = { id: 'vm-07', node_id: 'node-t' }

test('fresh node staging requires both kernels without publishing guest selection or credentials', async (t) => {
  if (process.arch !== 'x64') return t.skip('requires an amd64 CRAG fixture')
  const node = fakeNode()
  const root = tmpDir('kin-slot-fresh-kernels-')
  const wrap = path.join(root, 'share/wrap-cli')
  const saved = ['KIN_WRAP_CLI_ROOT', 'KIN_KERNEL_BIN', 'KIN_CRAG_V2_ROOT'].map((key) => [key, process.env[key]])
  for (const [key] of saved) delete process.env[key]
  bindPlacement({
    projectRoot: root,
    manager: { client: () => node.session.client, remoteHost: async () => node.session.host },
  })
  t.after(() => {
    unbindPlacement()
    for (const [key, value] of saved) {
      if (value === undefined) delete process.env[key]
      else process.env[key] = value
    }
    fs.rmSync(root, { recursive: true, force: true })
  })
  const target = { ...vm, runtime: { type: 'kvm' }, dataplane: 'crag' }
  const remote = `${node.session.host.root}/vms/${vm.id}`
  const selector = `${remote}/cli-home/.kin/kin-kernel`
  node.files.set(selector, Buffer.from('existing-selector'))
  node.files.set(node.remoteCred, Buffer.from('rotated-credential'))

  await assert.rejects(stageFreshClaudeKernels(target, root), { code: 'kernel_package_missing' })
  fs.mkdirSync(wrap, { recursive: true })
  for (const name of ['cli-node', 'kin-kernel.bin']) fs.writeFileSync(path.join(wrap, name), name)
  await assert.rejects(stageFreshClaudeKernels(target, root), { code: 'slot_payload_missing' })
  seedEncryptedPackage(root)

  const staged = await stageFreshClaudeKernels(target, root)
  assert.equal(staged.ok, true)
  assert.equal(node.files.get(`${remote}/slot-bin/cli-node`)?.toString(), 'cli-node')
  assert.equal(node.files.get(`${remote}/slot-bin/kin-kernel.bin`)?.toString(), 'kin-kernel.bin')
  assert.match(node.files.get(`${remote}/slot-bin/kin-kernel`)?.toString(), /kin-kernel\.bin/)
  for (const file of cragSlotPayload(root).files) {
    const dest = `${remote}/slot-bin/${file.name.slice('opt/kin/'.length)}`
    assert.deepEqual(node.files.get(dest), file.body || fs.readFileSync(file.src))
  }
  assert.equal(node.files.get(selector)?.toString(), 'existing-selector')
  assert.equal(node.files.get(node.remoteCred)?.toString(), 'rotated-credential')
  assert.equal(node.files.has(`${remote}/run/kernel.json`), false)
  assert.equal(node.published.includes(selector), false)
})

test('KVM binary publication requires a complete CRAG preinstall even while cli-node is selected', async (t) => {
  const node = fakeNode()
  const root = tmpDir('kin-kvm-preinstall-')
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const target = { ...vm, runtime: { type: 'kvm' }, dataplane: 'wrap' }
  const remote = `${node.session.host.root}/vms/${vm.id}`
  const selector = `${remote}/cli-home/.kin/kin-kernel`
  node.files.set(selector, Buffer.from('existing-selector'))
  node.files.set(node.remoteCred, Buffer.from('rotated-credential'))
  await assert.rejects(pushSlotBinaries(target, root, node.session), { code: 'slot_payload_missing' })
  seedEncryptedPackage(root)
  const result = await pushSlotBinaries(target, root, node.session)
  assert.equal(result.crag.ok, true)
  for (const file of cragSlotPayload(root).files) {
    const dest = `${remote}/slot-bin/${file.name.slice('opt/kin/'.length)}`
    assert.deepEqual(node.files.get(dest), file.body || fs.readFileSync(file.src))
  }
  assert.equal(node.files.get(selector).toString(), 'existing-selector')
  assert.equal(node.files.get(node.remoteCred).toString(), 'rotated-credential')
})

test('service binary publication rewrites only binaries whose node copy differs', async (t) => {
  const node = fakeNode()
  const root = tmpDir('kin-slot-bin-skip-')
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const worker = path.join(root, 'kin-worker')
  const egress = path.join(root, 'kin-egress')
  fs.writeFileSync(worker, 'worker-v1')
  fs.writeFileSync(egress, 'egress-v1')
  const saved = { worker: process.env.KIN_CLUSTER_WORKER_BIN, egress: process.env.KIN_CLUSTER_EGRESS_BIN }
  process.env.KIN_CLUSTER_WORKER_BIN = worker
  process.env.KIN_CLUSTER_EGRESS_BIN = egress
  t.after(() => {
    for (const [key, value] of [
      ['KIN_CLUSTER_WORKER_BIN', saved.worker],
      ['KIN_CLUSTER_EGRESS_BIN', saved.egress],
    ]) {
      if (value === undefined) delete process.env[key]
      else process.env[key] = value
    }
  })
  const remote = `${node.session.host.root}/vms/${vm.id}/slot-bin`
  const writes = () => node.published.filter((p) => p === `${remote}/kin-worker` || p === `${remote}/kin-egress`)

  const first = await pushSlotBinaries(vm, root, node.session)
  assert.deepEqual(writes().sort(), [`${remote}/kin-egress`, `${remote}/kin-worker`])
  assert.equal(node.files.get(`${remote}/kin-worker`).toString(), 'worker-v1')
  assert.equal(node.modes.get(`${remote}/kin-worker`), 0o755)

  // Slot starts (OAuth, recovery) repeat this on slow node links; unchanged binaries must not be resent.
  const again = await pushSlotBinaries(vm, root, node.session)
  assert.equal(writes().length, 2)
  assert.equal(again.digest, first.digest)
  assert.deepEqual(again.pushed, first.pushed)

  fs.writeFileSync(egress, 'egress-v2')
  const changed = await pushSlotBinaries(vm, root, node.session)
  assert.deepEqual(writes().slice(2), [`${remote}/kin-egress`])
  assert.equal(node.files.get(`${remote}/kin-egress`).toString(), 'egress-v2')
  assert.notEqual(changed.digest, first.digest)
})

test('KVM run publication selects the live guest kernel and preserves node credentials', async (t) => {
  const node = fakeNode()
  const root = tmpDir('kin-kvm-config-')
  const slotDir = path.join(root, 'vms', vm.id)
  fs.mkdirSync(slotDir, { recursive: true })
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const pkg = seedEncryptedPackage(root)
  node.files.set(node.remoteCred, Buffer.from('rotated-credential'))
  const target = { ...vm, runtime: { type: 'kvm' } }
  fs.mkdirSync(path.join(slotDir, 'run'))
  const entry = `${node.session.host.root}/vms/${vm.id}/cli-home/.kin/kin-kernel`
  for (const [dataplane, expected] of [
    ['crag', 'crag-kernel'],
    ['wrap', 'kin-kernel'],
  ]) {
    fs.writeFileSync(path.join(slotDir, 'run/kernel.json'), JSON.stringify({ dataplane }))
    await pushSlotFiles(target, slotDir, ['run'], node.session)
    assert.equal(node.files.get(entry)?.toString(), `#!/bin/sh\nexec /opt/kin-live/${expected} "$@"\n`)
    assert.equal(node.modes.get(entry), 0o755)
    assert.equal(node.files.get(node.remoteCred).toString(), 'rotated-credential')
    if (dataplane === 'crag') {
      const remote = `${node.session.host.root}/vms/${vm.id}`
      const configIndex = node.published.indexOf(`${remote}/run/kernel.json`)
      for (const file of cragSlotPayload(root).files) {
        const dest = `${remote}/slot-bin/${file.name.slice('opt/kin/'.length)}`
        assert.deepEqual(node.files.get(dest), file.body || fs.readFileSync(file.src))
        assert.ok(node.published.indexOf(dest) < configIndex, `${dest} must precede config publication`)
      }
      assert.deepEqual(
        node.files.get(`${remote}/slot-bin/crag-v2/manifest.json`),
        fs.readFileSync(path.join(pkg, 'manifest.json')),
      )
    }
  }
})

test('CRAG config publication rejects missing or corrupt packages before changing node selection', async (t) => {
  const root = tmpDir('kin-kvm-config-fail-')
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const slotDir = path.join(root, 'vms', vm.id)
  fs.mkdirSync(path.join(slotDir, 'run'), { recursive: true })
  fs.writeFileSync(path.join(slotDir, 'run/kernel.json'), JSON.stringify({ dataplane: 'crag' }))
  const node = fakeNode()
  const remote = `${node.session.host.root}/vms/${vm.id}`
  const config = `${remote}/run/kernel.json`
  const entry = `${remote}/cli-home/.kin/kin-kernel`
  node.files.set(config, Buffer.from('old-config'))
  node.files.set(entry, Buffer.from('old-entry'))
  const target = { ...vm, runtime: { type: 'kvm' } }
  await assert.rejects(pushSlotFiles(target, slotDir, ['run'], node.session), { code: 'slot_payload_missing' })
  const pkg = seedEncryptedPackage(root)
  fs.appendFileSync(path.join(pkg, 'crag-v2.payload.enc'), 'corrupt')
  await assert.rejects(pushSlotFiles(target, slotDir, ['run'], node.session), { code: 'slot_payload_invalid' })
  assert.equal(node.files.get(config).toString(), 'old-config')
  assert.equal(node.files.get(entry).toString(), 'old-entry')
})

test('matching CRAG digest repairs missing and corrupt slot files without rewriting matching files', async (t) => {
  const root = tmpDir('kin-slot-crag-repair-')
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  seedEncryptedPackage(root)
  const node = fakeNode()
  const remote = `${node.session.host.root}/vms/${vm.id}/slot-bin`
  const payload = cragSlotPayload(root)
  for (const file of payload.files)
    node.files.set(`${remote}/${file.name.slice('opt/kin/'.length)}`, file.body || fs.readFileSync(file.src))
  node.files.set(`${remote}/crag.digest`, Buffer.from(`${payload.digest}\n`))
  const claude = 'crag-v2/claude-code-2.1.321/claude'
  node.files.delete(`${remote}/${claude}`)
  node.files.set(`${remote}/crag-kernel`, Buffer.from('stale-entry'))
  const repaired = await pushCragSlot(vm, root, node.session)
  assert.deepEqual(repaired.written.sort(), ['crag-kernel', claude].sort())
  assert.equal(repaired.pushed, true)
  for (const file of payload.files)
    assert.deepEqual(
      node.files.get(`${remote}/${file.name.slice('opt/kin/'.length)}`),
      file.body || fs.readFileSync(file.src),
    )
  const again = await pushCragSlot(vm, root, node.session)
  assert.equal(again.pushed, false)
  assert.deepEqual(again.written, [])
})

test('cluster CRAG KVM refresh reaches the managed lifecycle for running and stopped slots', async () => {
  const targets = ['running', 'stopped'].map((status, i) => ({
    id: `vm-kvm-${i}`,
    node_id: 'node-t',
    runtime: { type: 'kvm' },
    dataplane: 'crag',
    status,
  }))
  const visited = []
  const result = await refreshClusterSlotPayloads('/fixture', targets, {
    refreshFn: async (target) => {
      visited.push(target)
      return { id: target.id, ok: true, kernel_changed: true, restarted: target.status === 'running' }
    },
  })
  assert.equal(result.ok, true)
  assert.deepEqual(visited, targets)
  assert.deepEqual(
    result.items.map((item) => item.restarted),
    [true, false],
  )
})

test('reconcile enforces Panel SSOT by one-way pushing authoritative panel credentials read-only and linking .credentials.json', async () => {
  const node = fakeNode()
  node.files.set(node.remoteCred, Buffer.from('{"rt":"stale-remote"}'))
  const slotDir = localSlot('{"rt":"panel-authoritative"}')
  const official = `${node.session.host.root}/vms/vm-07/claude/.credentials.json`
  node.files.set(official, Buffer.from('{"claudeAiOauth":{"accessToken":"","refreshToken":""}}'))
  const r = await reconcileSlotCredentials(vm, slotDir, node.session)
  assert.equal(r.pushed, true)
  assert.equal(node.files.get(node.remoteCred).toString(), '{"rt":"panel-authoritative"}')
  assert.equal(node.modes.get(node.remoteCred), 0o400)
  const local = path.join(slotDir, 'cli-home', '.claude', 'credentials.json')
  assert.equal(fs.readFileSync(local, 'utf8'), '{"rt":"panel-authoritative"}')
  assert.equal(node.links.get(official), 'credentials.json')
  assert.equal(node.files.has(official), false)
  assert.equal((await ensureRemoteOfficialCredentialLink(vm, slotDir, node.session)).linked, true)
  assert.equal(node.symlinksCreated.length, 1)
  assert.deepEqual(node.published, [node.remoteCred, official])
})

test('periodic link repair only inspects metadata and refuses a missing or symlinked authority', async () => {
  const node = fakeNode()
  node.session.client.exec = () => assert.fail('maintenance must not pull credential bytes')
  const check = () => ensureRemoteOfficialCredentialLink(vm, null, node.session)
  assert.deepEqual(await check(), { linked: false, reason: 'remote_missing' })
  node.links.set(node.remoteCred, '../other-slot/credentials.json')
  assert.deepEqual(await check(), { linked: false, reason: 'remote_not_regular' })
  assert.deepEqual(node.symlinksCreated, [])
  node.links.delete(node.remoteCred)
  node.files.set(node.remoteCred, Buffer.from('current'))
  const official = path.posix.join(path.posix.dirname(node.remoteCred), '.credentials.json')
  node.links.set(official, '/obsolete/credentials.json')
  const results = await Promise.all([check(), check()])
  assert.ok(results.every((result) => result.linked))
  assert.deepEqual([...node.links], [[official, 'credentials.json']])
  assert.equal(node.files.get(node.remoteCred).toString(), 'current')
})

test('failed atomic link publication leaves the old name intact and can retry', async () => {
  const node = fakeNode()
  const official = path.posix.join(path.posix.dirname(node.remoteCred), '.credentials.json')
  node.files.set(official, Buffer.from('old'))
  node.files.set(node.remoteCred, Buffer.from('current'))
  const sftp = await new Promise((resolve) => node.session.client.sftp((_, value) => resolve(value)))
  const rename = sftp.ext_openssh_rename
  sftp.ext_openssh_rename = (_from, _to, cb) => cb(new Error('rename failed'))
  const check = () => ensureRemoteOfficialCredentialLink(vm, null, node.session)
  await assert.rejects(check(), { code: 'sftp_failed' })
  assert.equal(node.files.get(official).toString(), 'old')
  assert.deepEqual([...node.links], [])
  sftp.ext_openssh_rename = rename
  assert.equal((await check()).linked, true)
  assert.equal(node.links.get(official), 'credentials.json')
})

test('start reconcile always overwrites remote drift with the panel credential at 0400 and preserves local seal', async () => {
  const node = fakeNode()
  node.files.set(node.remoteCred, Buffer.from('{"rt":"remote-drift"}'))
  const slotDir = localSlot('{"rt":"panel-ssot"}')
  const r = await reconcileSlotCredentials(vm, slotDir, node.session)
  assert.equal(r.pushed, true)
  assert.equal(node.files.get(node.remoteCred).toString(), '{"rt":"panel-ssot"}', 'panel copy must stay authoritative')
  assert.equal(node.modes.get(node.remoteCred), 0o400)
  const local = path.join(slotDir, 'cli-home', '.claude', 'credentials.json')
  assert.equal(fs.readFileSync(local, 'utf8'), '{"rt":"panel-ssot"}')
  assert.equal(fs.statSync(local).mode & 0o777, 0o444, 'local seal stays intact')
})

test('start reconcile seeds an empty node dir from the panel credential at 0400', async () => {
  const node = fakeNode()
  const slotDir = localSlot('{"rt":"first"}')
  const r = await reconcileSlotCredentials(vm, slotDir, node.session)
  assert.equal(r.pushed, true)
  assert.equal(node.files.get(node.remoteCred).toString(), '{"rt":"first"}')
  assert.equal(node.modes.get(node.remoteCred), 0o400)
  assert.equal(node.links.get(`${node.session.host.root}/vms/vm-07/claude/.credentials.json`), 'credentials.json')
})

test('explicit push strips email and writes the node credential read-only at 0400', async () => {
  const node = fakeNode()
  node.files.set(node.remoteCred, Buffer.from('{"rt":"old-account"}'))
  const slotDir = localSlot(
    JSON.stringify({
      claudeAiOauth: {
        accessToken: 'imported-at',
        refreshToken: 'imported-rt',
        email: 'panel-only@example.test',
      },
    }),
  )
  fs.chmodSync(path.join(slotDir, 'cli-home', '.claude', 'credentials.json'), 0o777)
  const pushed = await pushSlotCredentials(vm, slotDir, node.session)
  assert.deepEqual(pushed, { pushed: true })
  const remoteText = node.files.get(node.remoteCred).toString()
  assert.doesNotMatch(remoteText, /panel-only@example\.test|"email"/)
  assert.equal(JSON.parse(remoteText).claudeAiOauth.refreshToken, 'imported-rt')
  assert.equal(fs.readFileSync(path.join(slotDir, 'cli-home', '.claude', 'credentials.json'), 'utf8'), remoteText)
  assert.equal(node.modes.get(node.remoteCred), 0o400, 'a 0777 local checkout must not leak its mode to the node')
})

test('slotHost projects node custom-erofs KVM credentials to the node, then into the guest agent', async (t) => {
  const node = fakeNode()
  const root = tmpDir('kin-node-kvm-credential-')
  const calls = path.join(root, 'agent-calls.jsonl')
  // Stands in for `docker exec -i <slot> python3 -c <relay>` on the node: records the op, answers ok.
  const dockerBin = path.join(root, 'docker')
  fs.writeFileSync(
    dockerBin,
    [
      '#!/usr/bin/env node',
      "let input = ''",
      "process.stdin.on('data', (chunk) => { input += chunk }).on('end', () => {",
      '  const req = JSON.parse(input)',
      `  require('node:fs').appendFileSync(${JSON.stringify(calls)}, JSON.stringify({ op: req.op, target: req.params.target }) + '\\n')`,
      '  process.stdout.write(JSON.stringify({ id: req.id, ok: true, result: { target: req.params.target } }))',
      '})',
      '',
    ].join('\n'),
    { mode: 0o755 },
  )
  const savedBin = process.env.KIN_DOCKER_BIN
  process.env.KIN_DOCKER_BIN = dockerBin
  bindPlacement({
    projectRoot: root,
    manager: {
      client: () => node.session.client,
      remoteHost: async () => node.session.host,
      bridgeSocketPath: () => path.join(root, 'bridge.sock'),
    },
  })
  t.after(() => {
    unbindPlacement()
    if (savedBin === undefined) delete process.env.KIN_DOCKER_BIN
    else process.env.KIN_DOCKER_BIN = savedBin
    fs.rmSync(root, { recursive: true, force: true })
  })
  const credential = JSON.stringify({
    claudeAiOauth: { accessToken: 'at-rotated', refreshToken: 'rt-rotated', expiresAt: Date.now() + 3600_000 },
  })
  const agentCalls = () =>
    (fs.existsSync(calls) ? fs.readFileSync(calls, 'utf8').trim().split('\n') : []).filter(Boolean)
  const kvmVm = { ...vm, runtime: { type: 'kvm' }, kernel: 'crag-debian13', status: 'running' }

  for (const entry of ['syncCredentials', 'onImport']) {
    fs.rmSync(calls, { force: true })
    node.files.delete(node.remoteCred)
    const slotDir = localSlot(credential)
    const result = await slotHost(kvmVm)[entry](kvmVm, slotDir)
    assert.equal(result.pushed, true, entry)
    assert.equal(result.node, true, `${entry}: node copy pushed first`)
    assert.equal(JSON.parse(node.files.get(node.remoteCred).toString()).claudeAiOauth.refreshToken, 'rt-rotated', entry)
    assert.deepEqual(
      agentCalls().map((line) => JSON.parse(line).target),
      ['credentials'],
      `${entry}: guest agent received credentials`,
    )
  }

  // A plain (non-KVM) node slot keeps the SFTP-only projection; no guest agent exists to call.
  fs.rmSync(calls, { force: true })
  node.files.delete(node.remoteCred)
  const plain = await slotHost(vm).syncCredentials(vm, localSlot(credential))
  assert.equal(plain.pushed, true)
  assert.equal(JSON.parse(node.files.get(node.remoteCred).toString()).claudeAiOauth.refreshToken, 'rt-rotated')
  assert.deepEqual(agentCalls(), [])
})

test('node custom-erofs KVM credential push asks the node docker whether the slot runs when the agent is unreachable', async (t) => {
  const node = fakeNode()
  const root = tmpDir('kin-node-kvm-running-')
  const dockerBin = path.join(root, 'docker')
  fs.writeFileSync(dockerBin, '#!/bin/sh\nexit 1\n', { mode: 0o755 })
  const savedBin = process.env.KIN_DOCKER_BIN
  process.env.KIN_DOCKER_BIN = dockerBin
  let containerRunning = true
  const inspected = []
  const engine = http.createServer((req, res) => {
    inspected.push(req.url)
    res.setHeader('content-type', 'application/json')
    res.end(JSON.stringify({ State: { Running: containerRunning } }))
  })
  await new Promise((resolve) => engine.listen(0, '127.0.0.1', resolve))
  const connect = () =>
    new Promise((resolve, reject) => {
      const sock = net.connect(engine.address().port, '127.0.0.1')
      sock.once('connect', () => resolve(sock))
      sock.once('error', reject)
    })
  bindPlacement({
    projectRoot: root,
    manager: {
      client: () => node.session.client,
      remoteHost: async () => node.session.host,
      bridgeSocketPath: () => path.join(root, 'bridge.sock'),
      docker: () => connect,
    },
  })
  t.after(() => {
    unbindPlacement()
    engine.close()
    if (savedBin === undefined) delete process.env.KIN_DOCKER_BIN
    else process.env.KIN_DOCKER_BIN = savedBin
    fs.rmSync(root, { recursive: true, force: true })
  })
  const credential = JSON.stringify({ claudeAiOauth: { accessToken: 'at', refreshToken: 'rt' } })
  // The panel record says stopped; only the node's docker knows the container is up.
  const kvmVm = { ...vm, runtime: { type: 'kvm' }, kernel: 'crag-debian13', status: 'stopped' }

  await assert.rejects(
    slotHost(kvmVm).syncCredentials(kvmVm, localSlot(credential)),
    (error) => error.code === 'agent_unreachable' && error.status === 502,
  )
  assert.ok(inspected.some((url) => url.includes('/containers/kin-07/json')))
  assert.equal(JSON.parse(node.files.get(node.remoteCred).toString()).claudeAiOauth.refreshToken, 'rt')

  containerRunning = false
  const skipped = await slotHost(kvmVm).onImport(kvmVm, localSlot(credential))
  assert.equal(skipped.skipped, true)
  assert.equal(skipped.reason, 'slot_stopped')
})

test('node credential reconciliation strips email, projects read-only, and restores platform-scoped scheduling', async (t) => {
  const root = tmpDir('kin-node-credential-metadata-')
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const slotDir = path.join(root, 'vms', vm.id)
  const credentialFile = path.join(slotDir, 'cli-home', '.claude', 'credentials.json')
  const credential = JSON.stringify({
    claudeAiOauth: {
      accessToken: 'panel-access',
      refreshToken: 'panel-refresh',
      expiresAt: Date.now() + 3600_000,
      accountUuid: 'panel-account',
      email: 'legacy@example.test',
      kinGeneration: 7,
    },
  })
  fs.mkdirSync(path.dirname(credentialFile), { recursive: true })
  fs.writeFileSync(credentialFile, credential, { mode: 0o600 })
  atomicWriteJson(path.join(root, 'vms', `${vm.id}.json`), {
    ...vm,
    status: 'paused',
    schedulable: false,
    schedule_disabled_reason: 'no_credential',
    proxy_cli_enabled: true,
    proxy: { id: 'px-local', kind: 'local' },
    claude: { email: 'panel-kept@example.test' },
  })
  const node = fakeNode()
  const target = { ...vm }
  await reconcileSlotCredentials(target, slotDir, node.session)
  assert.equal(target.claude.has_access, true)

  const stored = getVm(root, vm.id)
  assert.equal(stored.claude.has_access, true)
  assert.equal(stored.claude.has_refresh, true)
  assert.equal(stored.claude.account_uuid, 'panel-account')
  assert.equal(stored.claude.email, 'panel-kept@example.test')
  assert.equal(stored.schedulable, true)
  assert.equal(stored.schedule_disabled_reason, null)
  assert.equal(JSON.stringify(stored).includes('panel-access'), false)
  assert.equal(JSON.stringify(stored).includes('panel-refresh'), false)
  assert.equal(listVms(root)[0].has_token, true)
  const remoteStored = node.files.get(node.remoteCred).toString()
  assert.doesNotMatch(remoteStored, /legacy@example\.test|"email"/)
  assert.equal(JSON.parse(remoteStored).claudeAiOauth.refreshToken, 'panel-refresh')
  assert.equal(node.modes.get(node.remoteCred), 0o400)
  assert.equal(fs.readFileSync(credentialFile, 'utf8'), remoteStored)

  const pool = new PoolScheduler({
    projectRoot: root,
    schedulerRuntime: createMockSchedulerRuntime({ projectRoot: root }),
  })
  const selected = await pool.selectAndReserve({
    model: 'claude-sonnet-4-6',
    keyScope: { group_type: 'anthropic', allowed_vms: [vm.id] },
    allowWait: false,
  })
  assert.equal(selected.ok, true)
  assert.equal(selected.vmId, vm.id)
  assert.equal(selected.accountId, 'panel-account')
  selected.release()
  const denied = await pool.selectAndReserve({
    model: 'claude-sonnet-4-6',
    keyScope: { group_type: 'anthropic', allowed_vms: ['vm-other'] },
    allowWait: false,
  })
  assert.equal(denied.ok, false)
})

for (const reason of ['disabled', 'oauth_revoked']) {
  test(`pushing node credentials preserves ${reason} scheduling restrictions`, async (t) => {
    const root = tmpDir('kin-node-credential-restriction-')
    t.after(() => fs.rmSync(root, { recursive: true, force: true }))
    const slotDir = path.join(root, 'vms', vm.id)
    const credentialFile = path.join(slotDir, 'cli-home', '.claude', 'credentials.json')
    fs.mkdirSync(path.dirname(credentialFile), { recursive: true })
    fs.writeFileSync(
      credentialFile,
      JSON.stringify({
        claudeAiOauth: { accessToken: 'existing-access', refreshToken: 'existing-refresh' },
      }),
    )
    atomicWriteJson(path.join(root, 'vms', `${vm.id}.json`), {
      ...vm,
      schedulable: false,
      schedule_manual: reason === 'disabled',
      schedule_disabled_reason: reason,
      claude: { refresh_error: reason === 'oauth_revoked' ? reason : null },
    })
    const node = fakeNode()
    await pushSlotCredentials({ ...vm }, slotDir, node.session)
    const stored = getVm(root, vm.id)
    assert.equal(stored.claude.has_access, true)
    assert.equal(stored.schedulable, false)
    assert.equal(stored.schedule_disabled_reason, reason)
  })
}

test('pushing unchanged node credentials does not clear an existing authentication cooldown', async (t) => {
  const root = tmpDir('kin-node-credential-cooldown-')
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const slotDir = path.join(root, 'vms', vm.id)
  const credentialFile = path.join(slotDir, 'cli-home', '.claude', 'credentials.json')
  fs.mkdirSync(path.dirname(credentialFile), { recursive: true })
  const credential = JSON.stringify({ claudeAiOauth: { accessToken: 'access', refreshToken: 'refresh' } })
  fs.writeFileSync(credentialFile, credential)
  const record = {
    ...vm,
    claude: {
      has_access: true,
      has_refresh: true,
      temp_unschedulable_reason: 'authentication_failed_after_refresh',
      temp_unschedulable_until: Date.now() + 60_000,
    },
  }
  atomicWriteJson(path.join(root, 'vms', `${vm.id}.json`), record)
  const node = fakeNode()
  node.files.set(node.remoteCred, Buffer.from(credential))
  await pushSlotCredentials({ ...vm }, slotDir, node.session)
  assert.deepEqual(getVm(root, vm.id), record)
})

test('a guest-planted symlink at the remote credential path is atomically replaced without following it', async () => {
  const node = fakeNode()
  const sibling = `${node.session.host.root}/vms/vm-08/claude/credentials.json`
  node.files.set(sibling, Buffer.from('{"rt":"sibling-secret"}'))
  node.links.set(node.remoteCred, sibling)
  const slotDir = localSlot('{"rt":"mine"}')
  const r = await reconcileSlotCredentials(vm, slotDir, node.session)
  assert.equal(r.pushed, true)
  const local = path.join(slotDir, 'cli-home', '.claude', 'credentials.json')
  assert.equal(fs.readFileSync(local, 'utf8'), '{"rt":"mine"}', 'sibling credential must never reach the control plane')
  assert.equal(node.files.get(sibling).toString(), '{"rt":"sibling-secret"}')
  assert.equal(node.links.has(node.remoteCred), false)
  assert.equal(node.files.get(node.remoteCred).toString(), '{"rt":"mine"}')
  assert.equal(node.modes.get(node.remoteCred), 0o400)
})

test('node paths keep ~/.claude in the host-owned mount, everything else in place', () => {
  assert.equal(remoteSlotPath('cli-home/.claude/settings.json'), 'claude/settings.json')
  assert.equal(remoteSlotPath('cli-home/.claude/telemetry/egress.json'), 'claude/telemetry/egress.json')
  assert.equal(remoteSlotPath('run/kernel.json'), 'run/kernel.json')
  assert.equal(remoteSlotPath('machine-id'), 'machine-id')
})

test('remote slot runs as the SSH user unless that user is root', () => {
  assert.deepEqual(remoteSlotOwner({ uid: 1000, gid: 1001 }, { id: 'vm-03' }), { uid: 1000, gid: 1001 })
  const rootOwner = remoteSlotOwner({ uid: 0, gid: 0 }, { id: 'vm-03' })
  assert.equal(rootOwner.uid, 10003)
})

test('remote iptables script mirrors applyIptables semantics', () => {
  const plan = iptablesPlan({
    chain: 'KEGabc',
    bridge: 'kegabc',
    subnet: '172.30.0.0/16',
    tcpPort: 20000,
    dnsPort: 20001,
  })
  const script = remoteIptablesScript(plan, { sudo: true })
  const lines = script.split('\n')
  assert.equal(lines[0], 'set -e')
  // -C guards exactly the following -A/-I; both halves on one line.
  const forwardLine = lines.find((l) => l.includes("'-C' 'FORWARD'") && l.includes("'-I' 'FORWARD' '1'"))
  assert.ok(forwardLine, 'FORWARD DROP is emitted as a guarded -C||-I pair')
  const natChainLine = lines.find((l) => l.includes("'-N' 'KEGabc'"))
  assert.ok(natChainLine)
  assert.match(natChainLine, /^sudo -n iptables '-t' 'nat' '-N' 'KEGabc' 2>\/dev\/null \|\| true$/)
  assert.ok(
    lines.indexOf(forwardLine) < lines.indexOf(natChainLine),
    'FORWARD block is installed before NAT chain setup (same order as iptablesPlan.add)',
  )
  assert.match(
    lines.find((l) => l.includes("'-C' 'PREROUTING'")),
    /'-C' 'PREROUTING'.*\|\| sudo -n iptables .*'-A' 'PREROUTING'/,
  )
  assert.ok(script.includes("'!'"), 'negation is passed as its own quoted arg')
  const guards = plan.add.filter((row) => row.includes('-C')).length
  assert.equal(lines.length, 1 + plan.add.length - guards, '-C rows fold into their guarded row')
  const inputLines = lines.filter((line) => line.includes("'INPUT'"))
  assert.equal(inputLines.length, 2)
  for (const line of inputLines) {
    assert.match(line, /'-C' 'INPUT'.*\|\| sudo -n iptables .*'-I' 'INPUT' '1'/)
    assert.ok(line.includes("'-i' 'kegabc' '-s' '172.30.0.0/16' '-d' '172.30.0.0/16'"))
  }
  assert.doesNotMatch(remoteIptablesScript(plan, { sudo: false }), /sudo/)
})

test('a node SOCKS exit is named after its slot; kernel names stay collision-free', () => {
  const a = slotEgressNames('vm-02')
  assert.equal(a.slot, 'kin-02')
  assert.equal(a.egress, 'kin-02-egress')
  assert.equal(a.network, 'kin-02-net')
  // Linux caps iface names at 15; long ids sharing a prefix must still get distinct bridges/chains.
  const long1 = slotEgressNames('loutish-arches-3gicloudcom')
  const long2 = slotEgressNames('loutish-arches-3hicloudcom')
  for (const n of [a, long1, long2]) assert.ok(n.bridge.length <= 15, n.bridge)
  assert.notEqual(long1.bridge, long2.bridge)
  assert.notEqual(long1.chain, long2.chain)
  assert.notDeepEqual(long1.ports, long2.ports)
})

function fakeElf(file, fill) {
  const buf = Buffer.alloc(128, fill)
  buf.set([0x7f, 0x45, 0x4c, 0x46, 2, 1], 0)
  buf.writeUInt16LE(62, 18)
  fs.mkdirSync(path.dirname(file), { recursive: true })
  fs.writeFileSync(file, buf, { mode: 0o755 })
}

test('slot image tag follows payload bytes only; a VERSION bump keeps the image', (t) => {
  const root = tmpDir('kin-slot-image-')
  fs.writeFileSync(path.join(root, 'VERSION'), '9.9.9\n')
  for (const f of [
    'share/wrap-cli/cli-node',
    'share/wrap-cli/cc-node',
    'bin/kin-kernel',
    'bin/kin-worker',
    'bin/kin-egress',
    'bin/kin-oauth-auth',
  ]) {
    fakeElf(path.join(root, f), 1)
  }
  fakeElf(path.join(root, 'bin/kin-codex-kernel'), 1)
  const envKeys = [
    'KIN_KERNEL_BIN',
    'KIN_WORKER_BIN',
    'KIN_EGRESS_BIN',
    'KIN_CODEX_KERNEL_BIN',
    'KIN_OAUTH_AUTH_BIN',
    'KIN_WRAP_CLI_ROOT',
    'KIN_CLUSTER_WORKER_BIN',
    'KIN_CLUSTER_EGRESS_BIN',
    'KIN_CRAG_V2_ROOT',
  ]
  const saved = Object.fromEntries(envKeys.map((k) => [k, process.env[k]]))
  t.after(() => {
    for (const [k, v] of Object.entries(saved)) {
      if (v === undefined) delete process.env[k]
      else process.env[k] = v
    }
  })
  for (const k of envKeys) delete process.env[k]
  process.env.KIN_CODEX_KERNEL_BIN = path.join(root, 'bin/kin-codex-kernel')
  // Use this test's amd64 fixtures independently of native controller defaults.
  process.env.KIN_CLUSTER_WORKER_BIN = path.join(root, 'bin/kin-worker')
  process.env.KIN_CLUSTER_EGRESS_BIN = path.join(root, 'bin/kin-egress')
  delete process.env.KIN_CRAG_V2_ROOT
  seedEncryptedPackage(root)
  fs.chmodSync(process.env.KIN_CODEX_KERNEL_BIN, 0o755)

  const a = slotImageSpec(root, 'ubuntu-24.04')
  const entry = a.files.find((file) => file.name === 'opt/kin/kin-kernel')
  assert.ok(entry, 'the image still bakes the cli-node wrapper for guests that have not mounted slot-bin')
  assert.equal(entry.mode, 0o755)
  assert.ok(a.files.some((file) => file.name === 'opt/kin/kin-kernel'))
  assert.ok(a.files.some((file) => file.name === 'opt/kin/crag-kernel' && file.mode === 0o755))
  assert.ok(a.files.some((file) => file.name === 'opt/kin/crag-v2/crag-v2' && file.mode === 0o755))
  assert.ok(a.files.some((file) => file.name === 'opt/kin/crag-v2/manifest.json' && file.mode === 0o644))
  assert.ok(a.files.some((file) => file.name === 'opt/kin/crag-v2/crag-v2.payload.enc'))
  assert.match(entry.body.toString(), /^#!\/bin\/sh/)
  assert.match(a.ref, /^vm2api\/kin-slot-ubuntu-24\.04:[0-9a-f]{12}$/)
  const kvm = slotImageSpec(root, 'ubuntu-24.04', { runtime: 'kvm' })
  assert.match(kvm.ref, /^vm2api\/kin-slot-kvm-ubuntu-24\.04:[0-9a-f]{12}$/)
  assert.notEqual(kvm.ref, a.ref)
  fs.writeFileSync(path.join(root, 'VERSION'), '9.9.10\n')
  assert.equal(
    slotImageSpec(root, 'ubuntu-24.04').ref,
    a.ref,
    'release with unchanged binaries must not orphan node images',
  )
  const cli = path.join(root, 'share/wrap-cli/cli-node')
  fakeElf(cli, 2)
  fs.utimesSync(cli, new Date(), new Date(Date.now() + 5000))
  assert.notEqual(slotImageSpec(root, 'ubuntu-24.04').ref, a.ref, 'rebuilt cli-node = new image')
  const cragDir = path.join(root, 'share/crag')
  fs.renameSync(cragDir, path.join(root, 'crag-hidden'))
  assert.throws(() => cragSlotPayload(root), { code: 'slot_payload_missing' })
  const withoutCrag = slotImageSpec(root, 'ubuntu-24.04', { runtime: 'docker' })
  assert.ok(withoutCrag.files.some((file) => file.name === 'opt/kin/cli-node'))
  assert.ok(withoutCrag.files.every((file) => !file.name.startsWith('opt/kin/crag')))
  assert.throws(() => slotImageSpec(root, 'ubuntu-24.04', { runtime: 'kvm' }), { code: 'slot_payload_missing' })
  fs.renameSync(path.join(root, 'crag-hidden'), cragDir)
  const payloadFile = path.join(cragDir, 'kernels/v2/amd64/crag-v2.payload.enc')
  fs.appendFileSync(payloadFile, 'tampered')
  assert.throws(() => slotImageSpec(root, 'ubuntu-24.04'), { code: 'slot_payload_invalid' })
  fs.truncateSync(payloadFile, fs.statSync(payloadFile).size - 'tampered'.length)
  fs.writeFileSync(path.join(root, 'bin/kin-worker'), '#!/bin/sh\n')
  assert.throws(() => slotImageSpec(root, 'ubuntu-24.04'), { code: 'slot_payload_invalid' })
  assert.throws(() => slotImageSpec(root, 'nope-os'), { code: 'invalid_kernel' })
})

test('slot images use the pulled CLI pair with the factory cc-node fallback', (t) => {
  const root = tmpDir('kin-slot-image-pulled-')
  const envKeys = [
    'KIN_KERNEL_BIN',
    'KIN_WRAP_CLI_ROOT',
    'KIN_CODEX_KERNEL_BIN',
    'KIN_OAUTH_AUTH_BIN',
    'KIN_CLUSTER_WORKER_BIN',
    'KIN_CLUSTER_EGRESS_BIN',
    'KIN_CRAG_V2_ROOT',
  ]
  const saved = envKeys.map((key) => [key, process.env[key]])
  t.after(() => {
    for (const [key, value] of saved) {
      if (value === undefined) delete process.env[key]
      else process.env[key] = value
    }
    fs.rmSync(root, { recursive: true, force: true })
  })
  for (const key of envKeys) delete process.env[key]
  for (const file of [
    'share/wrap-cli/cli-node',
    'share/wrap-cli/cc-node',
    'bin/kin-kernel',
    'bin/kin-worker',
    'bin/kin-egress',
    'bin/kin-oauth-auth',
    'bin/kin-codex-kernel',
  ])
    fakeElf(path.join(root, file), 1)
  process.env.KIN_CODEX_KERNEL_BIN = path.join(root, 'bin/kin-codex-kernel')
  process.env.KIN_CLUSTER_WORKER_BIN = path.join(root, 'bin/kin-worker')
  process.env.KIN_CLUSTER_EGRESS_BIN = path.join(root, 'bin/kin-egress')
  seedEncryptedPackage(root)

  const cache = path.join(root, 'share/wrap-cli-releases')
  const relative = 'packages/amd64-00000000-0000-4000-8000-000000000001'
  const selected = path.join(cache, relative)
  fakeElf(path.join(selected, 'kin-kernel.bin'), 2)
  fakeElf(path.join(selected, 'cli-node'), 2)
  fs.writeFileSync(path.join(cache, 'current-amd64.json'), JSON.stringify({ package: relative }))
  const factoryCc = path.join(root, 'share/wrap-cli/cc-node')
  for (const runtime of ['docker', 'kvm']) {
    const spec = slotImageSpec(root, 'ubuntu-24.04', { runtime })
    for (const file of ['kin-kernel.bin', 'cli-node']) {
      assert.equal(spec.files.find((entry) => entry.name === `opt/kin/${file}`).src, path.join(selected, file))
    }
    assert.equal(spec.files.find((entry) => entry.name === 'opt/kin/cc-node').src, factoryCc)
  }

  const before = slotImageSpec(root, 'ubuntu-24.04').ref
  fs.appendFileSync(factoryCc, 'updated legacy CLI')
  assert.notEqual(slotImageSpec(root, 'ubuntu-24.04').ref, before, 'factory cc-node changes must rebuild the image')
  fs.writeFileSync(factoryCc, '#!/bin/sh\n')
  assert.throws(() => slotImageSpec(root, 'ubuntu-24.04'), { code: 'slot_payload_invalid' })
  fs.unlinkSync(factoryCc)
  const withoutCc = slotImageSpec(root, 'ubuntu-24.04')
  assert.ok(
    withoutCc.files.every((entry) => entry.name !== 'opt/kin/cc-node'),
    'missing cc-node must not block slot image preparation',
  )

  const selectedCc = path.join(selected, 'cc-node')
  fakeElf(selectedCc, 3)
  fakeElf(factoryCc, 1)
  assert.equal(
    slotImageSpec(root, 'ubuntu-24.04').files.find((entry) => entry.name === 'opt/kin/cc-node').src,
    selectedCc,
  )
  fs.writeFileSync(selectedCc, '#!/bin/sh\n')
  assert.throws(() => slotImageSpec(root, 'ubuntu-24.04'), { code: 'slot_payload_invalid' })
  fs.unlinkSync(path.join(cache, 'current-amd64.json'))
  fs.unlinkSync(path.join(root, 'share/wrap-cli/cli-node'))
  assert.throws(() => slotImageSpec(root, 'ubuntu-24.04'), { code: 'slot_payload_missing' })
  const kernelBin = path.join(root, 'bin/kin-kernel')
  fs.unlinkSync(kernelBin)
  fakeElf(path.join(root, 'share/wrap-cli/cli-node'), 1)
  assert.throws(() => slotImageSpec(root, 'ubuntu-24.04'), { code: 'slot_payload_missing' })
})

test('optional CRAG publication skips absent packages while explicit CRAG remains required', async (t) => {
  const root = tmpDir('kin-slot-optional-crag-')
  const saved = process.env.KIN_CRAG_V2_ROOT
  delete process.env.KIN_CRAG_V2_ROOT
  t.after(() => {
    if (saved === undefined) delete process.env.KIN_CRAG_V2_ROOT
    else process.env.KIN_CRAG_V2_ROOT = saved
    fs.rmSync(root, { recursive: true, force: true })
  })
  assert.deepEqual(await pushCragSlot(vm, root, null, { required: false }), {
    ok: true,
    pushed: false,
    skipped: 'missing',
  })
  await assert.rejects(pushCragSlot(vm, root), { code: 'slot_payload_missing' })
  const pkg = seedEncryptedPackage(root)
  fs.appendFileSync(path.join(pkg, 'crag-v2.payload.enc'), 'tampered')
  await assert.rejects(pushCragSlot(vm, root, null, { required: false }), { code: 'slot_payload_invalid' })
})

test('cluster payload check skips a container already on the content-hashed image', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cluster-payload-'))
  const envKeys = [
    'KIN_KERNEL_BIN',
    'KIN_WRAP_CLI_ROOT',
    'KIN_CODEX_KERNEL_BIN',
    'KIN_OAUTH_AUTH_BIN',
    'KIN_CLUSTER_WORKER_BIN',
    'KIN_CLUSTER_EGRESS_BIN',
    'KIN_CRAG_V2_ROOT',
  ]
  const saved = envKeys.map((key) => [key, process.env[key]])
  t.after(() => {
    for (const [key, value] of saved) {
      if (value === undefined) delete process.env[key]
      else process.env[key] = value
    }
  })
  for (const key of envKeys) delete process.env[key]
  try {
    for (const file of [
      'share/wrap-cli/cli-node',
      'share/wrap-cli/cc-node',
      'bin/kin-kernel',
      'bin/kin-worker',
      'bin/kin-egress',
      'bin/kin-oauth-auth',
      'bin/kin-codex-kernel',
    ])
      fakeElf(path.join(root, file), 1)
    process.env.KIN_CODEX_KERNEL_BIN = path.join(root, 'bin/kin-codex-kernel')
    process.env.KIN_CLUSTER_WORKER_BIN = path.join(root, 'bin/kin-worker')
    process.env.KIN_CLUSTER_EGRESS_BIN = path.join(root, 'bin/kin-egress')
    seedEncryptedPackage(root)
    const vm = { id: 'vm-03', node_id: 'node-a', kernel: 'ubuntu-24.04' }
    const current = slotImageSpec(root, 'ubuntu-24.04').ref
    const inspect = async () => ({ Config: { Image: current } })
    const same = await inspectClusterPayloadChanges(root, [vm], { sessionFor: async () => ({ docker: {} }), inspect })
    assert.equal(same.changed_count, 0)
    fakeElf(path.join(root, 'share/wrap-cli/cli-node'), 2)
    const replacementTime = new Date(Date.now() + 1000)
    fs.utimesSync(path.join(root, 'share/wrap-cli/cli-node'), replacementTime, replacementTime)
    const next = await inspectClusterPayloadChanges(root, [vm], { sessionFor: async () => ({ docker: {} }), inspect })
    assert.equal(next.changed_count, 1)
    const native = { id: 'vm-mac', node_id: 'node-mac', runtime: { payload_digest: 'old' } }
    const nativeReport = await inspectClusterPayloadChanges(root, [native], {
      nativeVm: () => true,
      nativeDigestFor: () => 'new',
    })
    assert.equal(nativeReport.items[0].kernel_changed, true)
    native.runtime.payload_digest = 'new'
    const sameNative = await inspectClusterPayloadChanges(root, [native], {
      nativeVm: () => true,
      nativeDigestFor: () => 'new',
    })
    assert.equal(sameNative.changed_count, 0)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('node payload refresh recreates a running slot whose command does not match its kernel', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-cluster-refresh-'))
  const saved = [
    'KIN_KERNEL_BIN',
    'KIN_WRAP_CLI_ROOT',
    'KIN_CLUSTER_WORKER_BIN',
    'KIN_CLUSTER_EGRESS_BIN',
    'KIN_CODEX_KERNEL_BIN',
    'KIN_OAUTH_AUTH_BIN',
    'KIN_CRAG_V2_ROOT',
  ].map((key) => [key, process.env[key]])
  t.after(() => {
    for (const [key, value] of saved) {
      if (value === undefined) delete process.env[key]
      else process.env[key] = value
    }
    fs.rmSync(root, { recursive: true, force: true })
  })
  for (const [key] of saved) delete process.env[key]
  for (const file of [
    'share/wrap-cli/cli-node',
    'share/wrap-cli/cc-node',
    'bin/kin-kernel',
    'bin/kin-worker',
    'bin/kin-egress',
    'bin/kin-codex-kernel',
    'bin/kin-oauth-auth',
  ])
    fakeElf(path.join(root, file), 1)
  process.env.KIN_CLUSTER_WORKER_BIN = path.join(root, 'bin/kin-worker')
  process.env.KIN_CLUSTER_EGRESS_BIN = path.join(root, 'bin/kin-egress')
  process.env.KIN_CODEX_KERNEL_BIN = path.join(root, 'bin/kin-codex-kernel')
  seedEncryptedPackage(root)
  const vm = {
    id: 'vm-03',
    node_id: 'node-a',
    kernel: 'ubuntu-24.04',
    status: 'running',
    dataplane: 'crag',
    crag_kernel_version: 'v2',
  }
  const current = slotImageSpec(root, 'ubuntu-24.04').ref
  const inspected = []
  const started = []
  const report = await refreshNodeSlotPayload(vm, root, {
    sessionFor: async () => ({ docker: {} }),
    inspect: async (_docker, name) => {
      inspected.push(name)
      return { State: { Running: true }, Config: { Image: current } }
    },
    startFn: async (target, _root, opts) => {
      started.push({
        id: target.id,
        dataplane: target.dataplane,
        version: target.crag_kernel_version,
        recreate: opts.recreate,
      })
      return { ok: true, action: 'created' }
    },
  })
  assert.deepEqual(inspected, ['kin-03'])
  assert.equal(report.ok, true)
  assert.equal(report.kernel_changed, true)
  assert.equal(report.restarted, true)
  assert.deepEqual(started, [{ id: 'vm-03', dataplane: 'crag', version: 'v2', recreate: true }])
  const stayed = []
  const again = await refreshNodeSlotPayload(vm, root, {
    sessionFor: async () => ({ docker: {} }),
    inspect: async () => ({
      State: { Running: true },
      Config: {
        Image: current,
        Cmd: ['/opt/kin-live/crag-kernel', '--gateway-worker', '--config', '/run/kin/kernel.json'],
      },
      HostConfig: {
        Init: true,
        SecurityOpt: ['no-new-privileges', 'seccomp=/tmp/crag-v2-seccomp.json', 'apparmor=unconfined'],
      },
    }),
    startFn: async () => {
      stayed.push('started')
      return { ok: false }
    },
  })
  assert.equal(again.kernel_changed, false)
  assert.deepEqual(stayed, [])
  const wrapStarted = []
  const wrap = { ...vm, dataplane: 'wrap', crag_kernel_version: '' }
  const wrapReport = await refreshNodeSlotPayload(wrap, root, {
    sessionFor: async () => ({ docker: {} }),
    inspect: async () => ({
      State: { Running: true },
      Config: {
        Image: current,
        Cmd: ['/opt/kin-live/kin-kernel', '--gateway-worker', '--config', '/run/kin/kernel.json'],
      },
    }),
    startFn: async () => {
      wrapStarted.push('started')
      return { ok: false }
    },
  })
  assert.equal(wrapReport.kernel_changed, false)
  assert.deepEqual(wrapStarted, [])
  const legacyStarted = []
  const legacy = await refreshNodeSlotPayload(wrap, root, {
    sessionFor: async () => ({ docker: {} }),
    inspect: async () => ({
      State: { Running: true },
      Config: { Image: current, Cmd: ['/opt/kin/kin-kernel', '--gateway-worker', '--config', '/run/kin/kernel.json'] },
    }),
    startFn: async () => {
      legacyStarted.push('started')
      return { ok: true, action: 'recreated' }
    },
  })
  assert.equal(legacy.restarted, true)
  assert.deepEqual(legacyStarted, ['started'])
})

test('amd64 node payload stays separate from native ARM control helpers', (t) => {
  const root = tmpDir('kin-arm-cluster-payload-')
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  for (const file of [
    'share/wrap-cli/cli-node',
    'share/wrap-cli/cc-node',
    'bin/kin-kernel',
    'bin/kin-codex-kernel',
    'bin/kin-worker',
    'bin/kin-egress',
    'bin/kin-oauth-auth',
    'amd64/kin-worker',
    'amd64/kin-egress',
  ]) {
    fakeElf(path.join(root, file), 1)
  }
  for (const name of ['kin-worker', 'kin-egress']) {
    const file = path.join(root, 'bin', name)
    const arm = fs.readFileSync(file)
    arm.writeUInt16LE(183, 18) // ELF e_machine: AArch64.
    fs.writeFileSync(file, arm)
  }
  const envKeys = [
    'KIN_KERNEL_BIN',
    'KIN_WORKER_BIN',
    'KIN_EGRESS_BIN',
    'KIN_CODEX_KERNEL_BIN',
    'KIN_OAUTH_AUTH_BIN',
    'KIN_WRAP_CLI_ROOT',
    'KIN_CLUSTER_WORKER_BIN',
    'KIN_CLUSTER_EGRESS_BIN',
    'KIN_CRAG_V2_ROOT',
  ]
  const saved = Object.fromEntries(envKeys.map((key) => [key, process.env[key]]))
  t.after(() => {
    for (const [key, value] of Object.entries(saved)) {
      if (value === undefined) delete process.env[key]
      else process.env[key] = value
    }
  })
  for (const key of envKeys) delete process.env[key]
  process.env.KIN_WORKER_BIN = path.join(root, 'bin', 'kin-worker')
  process.env.KIN_CODEX_KERNEL_BIN = path.join(root, 'bin', 'kin-codex-kernel')
  fs.chmodSync(process.env.KIN_CODEX_KERNEL_BIN, 0o755)
  process.env.KIN_CLUSTER_WORKER_BIN = path.join(root, 'amd64', 'kin-worker')
  process.env.KIN_CLUSTER_EGRESS_BIN = path.join(root, 'amd64', 'kin-egress')
  seedEncryptedPackage(root)
  const payload = slotImageSpec(root, 'ubuntu-24.04')
  for (const name of ['kin-worker', 'kin-egress']) {
    const entry = payload.files.find((file) => file.name === `usr/local/bin/${name}`)
    assert.equal(entry.src, path.join(root, 'amd64', name))
    assert.equal(fs.readFileSync(entry.src).readUInt16LE(18), 62)
    assert.equal(fs.readFileSync(path.join(root, 'bin', name)).readUInt16LE(18), 183)
  }
  process.env.KIN_CLUSTER_WORKER_BIN = process.env.KIN_WORKER_BIN
  assert.throws(() => slotImageSpec(root, 'ubuntu-24.04'), { code: 'slot_payload_invalid' })
})

test('tar stream round-trips through system tar with modes intact', async (t) => {
  const dir = tmpDir('kin-tar-')
  const src = path.join(dir, 'blob')
  fs.writeFileSync(src, Buffer.alloc(1000, 7))
  const chunks = []
  for await (const c of tarStream([
    { name: 'Dockerfile', body: Buffer.from('FROM x\n'), mode: 0o644 },
    { name: 'opt/kin/blob', src, mode: 0o755 },
  ]))
    chunks.push(c)
  const tarFile = path.join(dir, 'ctx.tar')
  fs.writeFileSync(tarFile, Buffer.concat(chunks))
  let listing
  try {
    listing = execFileSync('tar', ['-tvf', tarFile], { encoding: 'utf8' })
  } catch {
    t.skip('tar unavailable')
    return
  }
  assert.match(listing, /-rw-r--r--.* Dockerfile/)
  assert.match(listing, /-rwxr-xr-x.* 1000 .*opt\/kin\/blob/)
  const out = path.join(dir, 'x')
  fs.mkdirSync(out)
  execFileSync('tar', ['-xf', tarFile, '-C', out])
  assert.ok(fs.readFileSync(path.join(out, 'opt/kin/blob')).equals(fs.readFileSync(src)))
})

test('socket relay resolves the remote path lazily and reaches a unix socket over streamlocal', async (t) => {
  // ssh2 1.17 emits a malformed ed25519 OpenSSH key ~0.4% of the time; ECDSA keys parse every time.
  const hostKey = utils.generateKeyPairSync('ecdsa', { bits: 256 })
  const asked = []
  const server = new Server({ hostKeys: [hostKey.private] }, (conn) => {
    conn.on('authentication', (ctx) => ctx.accept())
    conn.on('ready', () => {})
    conn.on('error', () => {})
    conn.on('session', () => {})
    conn.on('openssh.streamlocal', (accept, reject, info) => {
      asked.push(info.socketPath)
      if (info.socketPath !== '/remote/run/kernel.sock') return reject()
      const ch = accept()
      // Like a hijacked `docker exec`: read until the client half-closes, answer afterwards.
      const got = []
      ch.on('data', (d) => got.push(d))
      ch.on('end', () =>
        setTimeout(() => {
          ch.end(Buffer.concat([Buffer.from('echo:'), ...got]))
        }, 30),
      )
    })
  })
  await new Promise((r) => server.listen(0, '127.0.0.1', r))
  const { client } = await connectSsh({
    host: '127.0.0.1',
    port: server.address().port,
    username: 'u',
    authType: 'password',
    password: 'x',
  })
  const dir = tmpDir('kin-relay-')
  let target = '/remote/run/kernel.sock'
  const relay = new SocketRelay({
    socketPath: path.join(dir, 'kernel.sock'),
    remotePath: async () => target,
    getClient: () => client,
  })
  t.after(async () => {
    await relay.stop()
    client.end()
    server.close()
  })
  await relay.start()
  assert.equal(fs.statSync(relay.socketPath).mode & 0o777, 0o600)
  const reply = await new Promise((resolve, reject) => {
    const chunks = []
    const s = net.connect({ path: relay.socketPath, allowHalfOpen: true }, () => s.end('ping'))
    s.on('data', (d) => chunks.push(d))
    s.once('close', () => resolve(Buffer.concat(chunks).toString()))
    s.once('error', reject)
  })
  assert.equal(reply, 'echo:ping', 'output after the client half-closes must still arrive')

  target = '/remote/run/missing.sock'
  const closed = await new Promise((resolve) => {
    const s = net.connect(relay.socketPath)
    s.once('close', () => resolve(true))
    s.on('error', () => {})
  })
  assert.equal(closed, true, 'a missing remote socket closes the local connection (caller sees not-ready)')
  assert.deepEqual(asked, ['/remote/run/kernel.sock', '/remote/run/missing.sock'])
})

test('a node with placed VMs cannot be removed', async () => {
  const manager = new ClusterManager({
    repo: { get: () => ({ id: 'n1' }), dependentsOf: () => [] },
    dataDir: '/tmp',
    vmsOnNode: () => [{ id: 'vm-02' }],
  })
  await assert.rejects(manager.remove('n1'), { code: 'node_has_vms' })
})

test('a node pulls a missing cloud OS and does not upload an image it already has', () => {
  assert.equal(slotImageAction({ slotPresent: true, basePresent: true }), 'skip')
  assert.equal(slotImageAction({ slotPresent: true, basePresent: false }), 'skip')
  assert.equal(slotImageAction({ slotPresent: false, basePresent: false }), 'pull-base')
  assert.equal(slotImageAction({ slotPresent: false, basePresent: true }), 'build-payload')
})

test('startSlotImageBuild returns a job awaitSlotImageBuild can finish', async (t) => {
  const root = tmpDir('kin-slot-job-')
  for (const file of [
    'share/wrap-cli/cli-node',
    'share/wrap-cli/cc-node',
    'bin/kin-kernel',
    'bin/kin-worker',
    'bin/kin-egress',
    'bin/kin-codex-kernel',
    'bin/kin-oauth-auth',
  ]) {
    fakeElf(path.join(root, file), 1)
  }
  const envKeys = [
    'KIN_KERNEL_BIN',
    'KIN_WRAP_CLI_ROOT',
    'KIN_CODEX_KERNEL_BIN',
    'KIN_OAUTH_AUTH_BIN',
    'KIN_CLUSTER_WORKER_BIN',
    'KIN_CLUSTER_EGRESS_BIN',
    'KIN_CRAG_V2_ROOT',
  ]
  const saved = Object.fromEntries(envKeys.map((key) => [key, process.env[key]]))
  const hits = []
  const server = http.createServer((req, res) => {
    hits.push(req.url || '')
    res.writeHead(200, { 'content-type': 'application/json' })
    res.end('{}')
  })
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  const { port } = server.address()
  t.after(() => {
    unbindPlacement()
    server.close()
    for (const [key, value] of Object.entries(saved)) {
      if (value === undefined) delete process.env[key]
      else process.env[key] = value
    }
    fs.rmSync(root, { recursive: true, force: true })
  })
  for (const key of envKeys) delete process.env[key]
  process.env.KIN_CODEX_KERNEL_BIN = path.join(root, 'bin/kin-codex-kernel')
  process.env.KIN_CLUSTER_WORKER_BIN = path.join(root, 'bin/kin-worker')
  process.env.KIN_CLUSTER_EGRESS_BIN = path.join(root, 'bin/kin-egress')
  seedEncryptedPackage(root)
  bindPlacement({
    manager: {
      client() {
        throw new Error('ssh should not run when connect is injected')
      },
    },
    projectRoot: root,
  })
  const connect = () =>
    new Promise((resolve, reject) => {
      const sock = net.connect(port, '127.0.0.1')
      sock.once('connect', () => resolve(sock))
      sock.once('error', reject)
    })
  const job = startSlotImageBuild('n1', 'ubuntu-24.04', { connect })
  assert.equal(job.status, 'running')
  assert.equal(nodeImageBuildRunning('n1'), true)
  assert.equal(nodeImageBuildRunning('n10'), false)
  assert.match(job.ref, /^vm2api\/kin-slot-ubuntu-24\.04:/)
  const done = await awaitSlotImageBuild(job)
  assert.equal(done, job)
  assert.equal(done.status, 'done')
  assert.equal(nodeImageBuildRunning('n1'), false)
  assert.match(done.log, /跳过传输/)
  assert.equal(
    hits.some((url) => url.includes('/build')),
    false,
  )
})
