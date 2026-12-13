import assert from 'node:assert/strict'
import fs from 'node:fs'
import http from 'node:http'
import path from 'node:path'
import test from 'node:test'
import { codexKernelHealth } from '../../src/lib/transport/codex-kernel-client.mjs'
import {
  ensureCodexKernel,
  codexKernelTracked,
  finishCodexRecycle,
  stopCodexKernel,
  stopCodexKernelAndWait,
  writeCodexKernelConfig,
} from '../../src/lib/transport/codex-kernel-supervisor.mjs'
import { destroySlot, reloadSlotReady, startSlotReady, stopSlot } from '../../src/lib/vm/slot-runtime.mjs'
import {
  RUNTIME_DOCKER,
  RUNTIME_HOST,
  RUNTIME_KVM,
  isHostCodexSlot,
  isHostRuntime,
  normalizeRuntimeType,
  runtimeKind,
  usesHostCodexRuntime,
} from '../../src/lib/vm/runtime-kind.mjs'
import { migrateCodexSlotToHost, readCodexAccounts, writeCodexAccounts } from '../../src/lib/vm/codex-slot.mjs'
import { buildRecreatedVmRecord, recreateVmFiles } from '../../src/lib/vm/vm-recreate.mjs'

async function fixture(t) {
  // Keep the Unix-socket path below macOS's length limit.
  const root = fs.mkdtempSync('/tmp/ck-reload-')
  const bin = path.join(root, 'kernel')
  fs.writeFileSync(
    bin,
    `#!${process.execPath}
const fs = require('node:fs')
const http = require('node:http')
const config = JSON.parse(fs.readFileSync(process.argv[2], 'utf8'))
const server = http.createServer((req, res) => {
  res.setHeader('content-type', 'application/json')
  res.end(JSON.stringify({ ok: true, pid: process.pid, proxy: config.proxy_url }))
})
server.listen(config.socket_path)
process.on('SIGTERM', () => {
  setTimeout(() => server.close(() => process.exit(0)), 100)
})
`,
    { mode: 0o755 },
  )
  const previousBin = process.env.KIN_CODEX_KERNEL_BIN
  process.env.KIN_CODEX_KERNEL_BIN = bin
  const slots = []
  t.after(async () => {
    for (const { exec } of slots) {
      const child = stopCodexKernel(exec.vmId)
      if (child) await finishCodexRecycle(child)
    }
    if (previousBin === undefined) delete process.env.KIN_CODEX_KERNEL_BIN
    else process.env.KIN_CODEX_KERNEL_BIN = previousBin
    fs.rmSync(root, { recursive: true, force: true })
  })
  return {
    root,
    async slot(id) {
      const vm = { id, platform: 'openai', proxy: { url: 'socks5h://127.0.0.1:1080' }, runtime: { type: 'docker' } }
      const exec = { vmId: id, vm, homeDir: path.join(root, 'vms', id, 'cli-home') }
      slots.push({ exec })
      fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
      fs.writeFileSync(path.join(root, 'vms', `${id}.json`), JSON.stringify(vm))
      writeCodexKernelConfig(root, vm)
      assert.equal((await ensureCodexKernel(exec)).ok, true)
      return { vm, exec, health: await codexKernelHealth(exec) }
    },
  }
}

const reloadContainer = async (vm) => ({ ok: true, action: 'reloaded', runtime: vm.runtime })

test('GPT reload replaces the host kernel and adopts the new proxy without touching containers or peer slots', async (t) => {
  const f = await fixture(t)
  const first = await f.slot('vm-a')
  const peer = await f.slot('vm-b')
  first.vm.proxy.url = 'socks5h://127.0.0.1:2080'
  let containerReloads = 0

  const result = await reloadSlotReady(first.vm, f.root, {
    ops: {
      reloadSlot: async (vm) => {
        containerReloads += 1
        return reloadContainer(vm)
      },
    },
  })

  assert.equal(result.ok, true)
  assert.equal(result.host, true)
  assert.equal(containerReloads, 0, 'host-first Codex reload must skip container reload')
  const current = await codexKernelHealth(first.exec)
  assert.notEqual(current.pid, first.health.pid, 'reload must not reuse the old host kernel')
  assert.equal(current.proxy, first.vm.proxy.url, 'the process must read the new proxy at startup')
  assert.equal((await codexKernelHealth(peer.exec)).pid, peer.health.pid)
})

test('GPT reload with eager_start disabled stops the old kernel and leaves lazy startup enabled', async (t) => {
  const f = await fixture(t)
  const first = await f.slot('vm-lazy')

  const result = await reloadSlotReady(first.vm, f.root, {
    routing: { inference: { eager_start: false } },
    ops: { reloadSlot: reloadContainer },
  })

  assert.equal(result.ok, true)
  assert.equal((await codexKernelHealth(first.exec)).ok, false)
})

test('with KIN_CODEX_REQUIRE_VM=1 a failed container reload leaves its running Codex kernel alone', async (t) => {
  const f = await fixture(t)
  const first = await f.slot('vm-failed')
  const prev = process.env.KIN_CODEX_REQUIRE_VM
  process.env.KIN_CODEX_REQUIRE_VM = '1'
  t.after(() => {
    if (prev === undefined) delete process.env.KIN_CODEX_REQUIRE_VM
    else process.env.KIN_CODEX_REQUIRE_VM = prev
  })

  const result = await reloadSlotReady(first.vm, f.root, {
    ops: { reloadSlot: async () => ({ ok: false, error: 'container unavailable' }) },
  })

  assert.equal(result.ok, false)
  assert.equal((await codexKernelHealth(first.exec)).pid, first.health.pid)
})

test('host Codex startSlotReady, stopSlot and destroySlot never touch containers', async (t) => {
  const f = await fixture(t)
  const vm = {
    id: 'vm-host-01',
    platform: 'openai',
    family: 'codex',
    proxy: { url: 'socks5h://127.0.0.1:1080' },
    runtime: { type: RUNTIME_HOST },
  }
  fs.mkdirSync(path.join(f.root, 'vms'), { recursive: true })
  fs.writeFileSync(path.join(f.root, 'vms', `${vm.id}.json`), JSON.stringify(vm))
  let containerStarts = 0

  const booted = await startSlotReady(vm, f.root, {
    ops: {
      startSlot: async () => {
        containerStarts += 1
        return { ok: true }
      },
    },
  })
  assert.equal(booted.ok, true)
  assert.equal(booted.host, true)
  assert.equal(booted.engine, 'codex')
  assert.equal(booted.runtime.type, RUNTIME_HOST)
  assert.equal(containerStarts, 0)

  const exec = { vmId: vm.id, vm, homeDir: path.join(f.root, 'vms', vm.id, 'cli-home') }
  assert.equal((await codexKernelHealth(exec)).ok, true)

  const halted = await stopSlot(vm)
  assert.equal(halted.ok, true)
  assert.equal(halted.host, true)
  assert.equal(halted.action, 'stopped')

  const gone = await destroySlot(vm, { requireConfirmation: true })
  assert.equal(gone.ok, true)
  assert.equal(gone.host, true)
  assert.equal(gone.teardownConfirmed, true)
  assert.equal(gone.action, 'absent')
})

test('runtime-kind supports host runtime and host-first Codex gating', () => {
  assert.equal(normalizeRuntimeType('host'), RUNTIME_HOST)
  assert.equal(normalizeRuntimeType('KVM'), RUNTIME_KVM)
  assert.equal(normalizeRuntimeType('docker'), RUNTIME_DOCKER)
  assert.equal(normalizeRuntimeType('unknown'), null)

  const hostCodex = { id: 'c-host', platform: 'openai', runtime: { type: 'host' } }
  const legacyCodex = { id: 'c-docker', platform: 'openai', runtime: { type: 'docker' } }
  const claude = { id: 'a-1', platform: 'anthropic', runtime: { type: 'docker' } }

  assert.equal(runtimeKind(hostCodex), RUNTIME_HOST)
  assert.equal(isHostRuntime(hostCodex), true)
  assert.equal(isHostCodexSlot(hostCodex), true)
  assert.equal(isHostCodexSlot(legacyCodex), false)
  assert.equal(usesHostCodexRuntime(hostCodex, { env: {} }), true)
  assert.equal(usesHostCodexRuntime(legacyCodex, { env: {} }), true)
  assert.equal(usesHostCodexRuntime(legacyCodex, { env: { KIN_CODEX_REQUIRE_VM: '1' } }), false)
  assert.equal(usesHostCodexRuntime(hostCodex, { env: { KIN_CODEX_REQUIRE_VM: '1' } }), true)
  assert.equal(usesHostCodexRuntime(claude, { env: {} }), false)
})

test('migrateCodexSlotToHost removes legacy shell container, preserves installation_id & credentials, and is idempotent', async (t) => {
  const root = fs.mkdtempSync('/tmp/ck-migrate-')
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const vmId = 'vm-codex-mig'
  const legacyInstallId = '11111111-2222-4333-8444-555555555555'
  fs.mkdirSync(path.join(root, 'vms', vmId, 'run'), { recursive: true })
  fs.writeFileSync(path.join(root, 'vms', vmId, 'run', 'codex-installation-id'), `${legacyInstallId}\n`)
  writeCodexAccounts(root, vmId, [{ access_token: 'at-keep', refresh_token: 'rt-keep', email: 'u@example.com' }])

  const vm = {
    id: vmId,
    platform: 'openai',
    family: 'codex',
    codex_kernel: true,
    status: 'running',
    proxy: { id: 'px-1', host: '203.0.113.9', port: 1080, url: 'socks5h://203.0.113.9:1080' },
    desktop: { enabled: true },
    stats: { requests: 42 },
    machine: { memory: '1g', vcpus: 1 },
    runtime: { type: 'docker', container: 'kin-vm-codex-mig', pid: 999, network: 'kin-eg-px-1' },
    codex: { has_access: true, has_refresh: true },
  }
  fs.writeFileSync(path.join(root, 'vms', `${vmId}.json`), JSON.stringify(vm))

  const calls = []
  let receivedPreserve = null
  const migrated = await migrateCodexSlotToHost(vm, {
    stopDesktop: async () => { calls.push('desktop') },
    projectRoot: root,
    now: () => '2026-12-03T12:00:00.000Z',
    stopContainer: async () => {
      calls.push('stop')
      return { ok: true, action: 'stopped' }
    },
    destroyContainer: async () => {
      calls.push('destroy')
      return { ok: true, action: 'removed' }
    },
    createIdentity: async (opts) => {
      receivedPreserve = opts.preserveInstallationId
      return {
        computerDir: path.join(root, 'data', 'computers', vmId),
        profile: { platform: 'linux', fingerprint_rev: 1, device: { installation_id: opts.preserveInstallationId } },
      }
    },
  })

  assert.equal(migrated.ok, true)
  assert.equal(migrated.migrated, true)
  assert.equal(migrated.already_host, false)
  assert.equal(migrated.previous_runtime, 'docker')
  assert.equal(migrated.container_removed, true)
  assert.deepEqual(calls, ['desktop', 'stop', 'destroy'])
  assert.equal(migrated.vm.desktop, undefined)
  assert.equal(receivedPreserve, legacyInstallId)
  assert.equal(migrated.installation_id, legacyInstallId)
  assert.equal(migrated.installation_id_preserved, true)
  assert.deepEqual(migrated.vm.runtime, {
    type: 'host',
    migrated_from: 'docker',
    desktop_profile: { container: 'kin-vm-codex-mig' },
    migrated_at: '2026-12-03T12:00:00.000Z',
    stopped: false,
  })
  assert.equal(migrated.vm.machine, undefined)
  assert.equal(migrated.vm.container, undefined)
  assert.deepEqual(migrated.vm.proxy, vm.proxy)
  assert.deepEqual(migrated.vm.stats, vm.stats)
  assert.equal(readCodexAccounts(root, vmId)[0].refresh_token, 'rt-keep')

  const onDisk = JSON.parse(fs.readFileSync(path.join(root, 'vms', `${vmId}.json`), 'utf8'))
  assert.equal(onDisk.runtime.type, 'host')
  assert.equal(onDisk.codex.installation_id, legacyInstallId)

  const second = await migrateCodexSlotToHost(onDisk, { projectRoot: root })
  assert.equal(second.ok, true)
  assert.equal(second.already_host, true)
  assert.equal(second.migrated, false)
  const removed = []
  await destroySlot(onDisk, {
    ops: {
      stopCodexKernel: async () => {},
      removeMigratedDesktopProfile: async (slot) => removed.push(slot.runtime.desktop_profile.container),
    },
  })
  assert.deepEqual(removed, ['kin-vm-codex-mig'])

  const rejected = await migrateCodexSlotToHost({ id: 'vm-claude', platform: 'anthropic' }, { projectRoot: root })
  assert.equal(rejected.ok, false)
  assert.equal(rejected.code, 'not_codex_slot')
})

test('recreateVmFiles supports host Codex slots without VM machine/machine-id and preserves keep-mode schedule', (t) => {
  const root = fs.mkdtempSync('/tmp/ck-recreate-')
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const vmId = 'vm-host-rec'
  fs.mkdirSync(path.join(root, 'vms', vmId), { recursive: true })
  writeCodexAccounts(root, vmId, [{ access_token: 'at-1', refresh_token: 'rt-1' }])
  const prev = {
    id: vmId,
    name: 'vm-c-01',
    platform: 'openai',
    family: 'codex',
    codex_kernel: true,
    runtime: { type: 'host' },
    proxy: { id: 'px-1', url: 'socks5h://127.0.0.1:1080' },
    codex: { has_access: true, has_refresh: true, installation_id: '11111111-2222-4333-8444-555555555555' },
    schedulable: true,
  }
  const kept = recreateVmFiles(root, prev, { mode: 'keep' })
  assert.equal(kept.vm.runtime.type, 'host')
  assert.equal(kept.vm.machine, undefined)
  assert.equal(kept.vm.schedulable, true, 'Codex keep mode must retain schedule state when codex.has_access is true')
  assert.equal(fs.existsSync(path.join(root, 'vms', vmId, 'machine-id')), false)
  assert.equal(fs.existsSync(path.join(root, 'vms', vmId, 'kvm', 'fingerprint')), false)
  assert.equal(readCodexAccounts(root, vmId)[0].access_token, 'at-1')

  const traits = buildRecreatedVmRecord(prev, null, { mode: 'traits' })
  assert.equal(traits.runtime.type, 'host')
  assert.equal(traits.machine, undefined)
  assert.equal(traits.schedulable, false)
})

test('GPT reload reports failure when the replacement kernel cannot become ready', async (t) => {
  const f = await fixture(t)
  const first = await f.slot('vm-start-fail')

  const result = await reloadSlotReady(first.vm, f.root, {
    ops: {
      reloadSlot: reloadContainer,
      ensureCodexKernel: async () => ({ ok: false, reason: 'health_timeout' }),
    },
  })

  assert.equal(result.ok, false)
  assert.equal(result.code, 'health_timeout')
})

test('a concurrent ensure waits for the exiting kernel before starting its replacement', async (t) => {
  const f = await fixture(t)
  const first = await f.slot('vm-overlap')

  const stopping = stopCodexKernelAndWait(first.exec)
  const starting = ensureCodexKernel(first.exec)
  assert.equal((await stopping).ok, true)
  assert.equal((await starting).ok, true)
  assert.notEqual((await codexKernelHealth(first.exec)).pid, first.health.pid)
})

test('a stop timeout preserves the tracked process and its socket', async (t) => {
  const f = await fixture(t)
  const first = await f.slot('vm-timeout')

  const stopped = await stopCodexKernelAndWait(first.exec, { termMs: 0, killMs: 0 })

  assert.equal(stopped.ok, false)
  assert.equal(stopped.reason, 'recycle_timeout')
  assert.equal(codexKernelTracked(first.vm.id), true)
  assert.equal(fs.existsSync(path.join(f.root, 'vms', first.vm.id, 'run', 'codex-kernel.sock')), true)
})

test('an untracked listener is reported instead of unlinking its live socket', async (t) => {
  const f = await fixture(t)
  const vm = { id: 'vm-untracked', platform: 'openai', proxy: { url: 'socks5h://127.0.0.1:1080' } }
  const exec = { vmId: vm.id, vm, homeDir: path.join(f.root, 'vms', vm.id, 'cli-home') }
  const written = writeCodexKernelConfig(f.root, vm)
  const server = http.createServer((_req, res) => res.end(JSON.stringify({ ok: true })))
  await new Promise((resolve) => server.listen(written.socketPath, resolve))
  try {
    const stopped = await stopCodexKernelAndWait(exec)
    assert.equal(stopped.ok, false)
    assert.equal(stopped.reason, 'untracked_kernel')
    assert.equal((await codexKernelHealth(exec)).ok, true)
  } finally {
    await new Promise((resolve) => server.close(resolve))
  }
})

test('GPT reload reports a failed stop without starting another kernel', async (t) => {
  const f = await fixture(t)
  const first = await f.slot('vm-stop-fail')
  let starts = 0

  const result = await reloadSlotReady(first.vm, f.root, {
    ops: {
      reloadSlot: reloadContainer,
      stopCodexKernelAndWait: async () => ({ ok: false, reason: 'recycle_timeout' }),
      ensureCodexKernel: async () => {
        starts += 1
        return { ok: true }
      },
    },
  })

  assert.equal(result.ok, false)
  assert.equal(result.code, 'codex_kernel_reload_failed')
  assert.equal(starts, 0)
  assert.equal((await codexKernelHealth(first.exec)).pid, first.health.pid)
})
