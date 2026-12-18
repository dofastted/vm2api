import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import {
  codexKernelOwner,
  codexKernelTracked,
  ensureCodexKernel,
  stopCodexKernel,
  writeCodexKernelConfig,
} from '../../src/lib/transport/codex-kernel-supervisor.mjs'

// A stand-in ABI 1 kernel: binds `<runDir>/codex-kernel.sock` next to its config and answers /internal/health.
const FAKE_KERNEL = `#!${process.execPath}
const http = require('node:http')
const path = require('node:path')
const sock = path.join(path.dirname(process.argv[2]), 'codex-kernel.sock')
http
  .createServer((req, res) => {
    res.writeHead(200, { 'content-type': 'application/json' })
    res.end(JSON.stringify({ ok: true, abi: 1, proxy_ok: true }))
  })
  .listen(sock)
`

test('codexKernelOwner tells a live per-slot child apart from untracked slots (#4550)', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'cko-'))
  const bin = path.join(root, 'fake-codex-kernel')
  fs.writeFileSync(bin, FAKE_KERNEL, { mode: 0o755 })
  const vmId = 'vm-own'
  const homeDir = path.join(root, 'vms', vmId, 'cli-home')
  fs.mkdirSync(path.join(root, 'vms', vmId, 'run'), { recursive: true })
  fs.mkdirSync(homeDir, { recursive: true })
  const oldBin = process.env.KIN_CODEX_KERNEL_BIN
  process.env.KIN_CODEX_KERNEL_BIN = bin
  t.after(() => {
    stopCodexKernel(vmId)
    if (oldBin === undefined) delete process.env.KIN_CODEX_KERNEL_BIN
    else process.env.KIN_CODEX_KERNEL_BIN = oldBin
    fs.rmSync(root, { recursive: true, force: true })
  })

  assert.equal(codexKernelOwner(vmId), null)
  assert.equal(codexKernelTracked(vmId), false)
  assert.equal(codexKernelOwner('vm-never-seen'), null)

  const started = await ensureCodexKernel({ vmId, homeDir, vm: { id: vmId } }, { mode: 'per-slot', timeoutMs: 5000 })
  assert.equal(started.ok, true, JSON.stringify(started))
  assert.equal(started.mode, 'per-slot')
  assert.equal(codexKernelOwner(vmId), 'per-slot')
  assert.equal(codexKernelTracked(vmId), true)

  const child = stopCodexKernel(vmId)
  assert.ok(child)
  assert.equal(codexKernelOwner(vmId), null)
  assert.equal(codexKernelTracked(vmId), false)
})

// Like real kin-codex-kernel: reads `socket_path` from the JSON config passed on argv[2].
const CONFIG_DRIVEN_FAKE_KERNEL = `#!${process.execPath}
const fs = require('node:fs')
const http = require('node:http')
const path = require('node:path')
const cfg = JSON.parse(fs.readFileSync(process.argv[2], 'utf8'))
fs.mkdirSync(path.dirname(cfg.socket_path), { recursive: true })
http
  .createServer((_req, res) => {
    res.writeHead(200, { 'content-type': 'application/json' })
    res.end(JSON.stringify({ ok: true, abi: 1, vm_id: cfg.vm_id, proxy_ok: true }))
  })
  .listen(cfg.socket_path)
`

test('writeCodexKernelConfig and ensureCodexKernel cold-start agree on custom kernel_socket (#4550)', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'ckcs-'))
  const bin = path.join(root, 'fake-codex-kernel')
  fs.writeFileSync(bin, CONFIG_DRIVEN_FAKE_KERNEL, { mode: 0o755 })
  const oldBin = process.env.KIN_CODEX_KERNEL_BIN
  process.env.KIN_CODEX_KERNEL_BIN = bin
  const startedIds = []
  t.after(() => {
    for (const id of startedIds) stopCodexKernel(id)
    if (oldBin === undefined) delete process.env.KIN_CODEX_KERNEL_BIN
    else process.env.KIN_CODEX_KERNEL_BIN = oldBin
    fs.rmSync(root, { recursive: true, force: true })
  })

  for (const [label, vmId, makeVm] of [
    ['top-level kernel_socket', 'vm-custom-top', (sock) => ({ id: 'vm-custom-top', kernel_socket: sock })],
    [
      'runtime.codex_kernel_socket',
      'vm-custom-rt',
      (sock) => ({ id: 'vm-custom-rt', runtime: { codex_kernel_socket: sock } }),
    ],
  ]) {
    startedIds.push(vmId)
    const customSock = path.join(root, 'custom', `${vmId}.sock`)
    const vm = makeVm(customSock)
    const homeDir = path.join(root, 'vms', vmId, 'cli-home')
    fs.mkdirSync(homeDir, { recursive: true })

    const written = writeCodexKernelConfig(root, vm, { proxyUrl: '', proxyRequired: false })
    assert.equal(written.socketPath, customSock, `${label}: written.socketPath`)
    const cfg = JSON.parse(fs.readFileSync(written.configPath, 'utf8'))
    assert.equal(cfg.socket_path, customSock, `${label}: config.socket_path`)

    const started = await ensureCodexKernel({ vmId, homeDir, vm }, { mode: 'per-slot', timeoutMs: 2500 })
    assert.equal(started.ok, true, `${label}: ${JSON.stringify(started)}`)
    assert.equal(started.mode, 'per-slot', label)
    assert.equal(fs.existsSync(customSock), true, `${label}: child bound custom socket`)
    assert.equal(codexKernelOwner(vmId), 'per-slot', label)

    const child = stopCodexKernel(vmId)
    assert.ok(child, label)
  }
})
