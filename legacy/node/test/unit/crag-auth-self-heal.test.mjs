import test, { after, before } from 'node:test'
import assert from 'node:assert/strict'
import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  assertAuthLoginReady,
  resolveAuthLoginClaude,
  stageBundledAuthClaude,
} from '../../src/lib/oauth/claude-auth-login.mjs'
import { bindPlacement, unbindPlacement } from '../../src/lib/cluster/placement.mjs'
import http from 'node:http'
import net from 'node:net'
import { ensureOfficialCcNativeCli } from '../../src/lib/oauth/official-cc-bootstrap.mjs'
import { installKernelTargets } from '../../src/lib/vm/kernel-install.mjs'
import { slotHost } from '../../src/lib/vm/slot-host.mjs'
import { initializeSlotSeedFiles } from '../../src/lib/vm/slot-seed.mjs'
import {
  cragV2KernelWrapperScript,
  ensureStagedAuthCragV2,
  inspectKernelChanges,
  syncWrapSample,
  verifyCragV2Tree,
  wrapKernelWrapperScript,
} from '../../src/lib/vm/wrap-cli-runtime.mjs'
import { activateFixture, fixtureAuthority, seedEncryptedPackage } from '../../../../test/fixtures/crag-license.mjs'

const savedEnv = Object.fromEntries(
  ['KIN_CRAG_V2_ROOT', 'KIN_WRAP_CLI_ROOT', 'KIN_KERNEL_BIN', 'KIN_NATIVE_CLI_ROOT', 'DOCKER_DEFAULT_PLATFORM'].map(
    (key) => [key, process.env[key]],
  ),
)
before(() => {
  for (const key of Object.keys(savedEnv)) delete process.env[key]
})
after(() => {
  for (const [key, value] of Object.entries(savedEnv)) {
    if (value == null) delete process.env[key]
    else process.env[key] = value
  }
})

const sha256 = (bytes) => crypto.createHash('sha256').update(bytes).digest('hex')

function makeElf(payload, arch = 'amd64') {
  const bytes = Buffer.alloc(96 + Buffer.byteLength(payload))
  bytes.set([0x7f, 0x45, 0x4c, 0x46, 2, 1, 1])
  bytes.writeUInt16LE(3, 16)
  bytes.writeUInt16LE(arch === 'arm64' ? 183 : 62, 18)
  bytes.writeUInt32LE(1, 20)
  bytes.write(payload, 96)
  return bytes
}

/**
 * Seed a legacy CRAG v2 3.1.3 (kernel_generation: 3) tree whose payload signature
 * is cryptographically valid, but whose `officialClaude` block has `bundled: true`
 * without `sha256`/`signature` (exact state observed on pre-v2.0.244 local slots).
 */
function seedLegacyUnsigned313Tree(root, dir, { arch = 'amd64', claudeVersion = '2.1.321' } = {}) {
  const authority = fixtureAuthority(root)
  const payloadKey = authority.payloadKey
  const claudeRel = `claude-code-${claudeVersion}/claude`
  fs.mkdirSync(path.join(dir, `claude-code-${claudeVersion}`), { recursive: true })
  const elf = makeElf('legacy-3.1.3', arch)
  const nonce = crypto.randomBytes(12)
  const cipher = crypto.createCipheriv('aes-256-gcm', payloadKey, nonce)
  cipher.setAAD(Buffer.from('CRAG-V2-PAYLOAD-V1\0'))
  const encrypted = Buffer.concat([cipher.update(elf), cipher.final()])
  const payloadBytes = Buffer.concat([Buffer.from('CRAGV2E1'), nonce, cipher.getAuthTag(), encrypted])
  const pub = authority.publicKey.export({ format: 'der', type: 'spki' }).subarray(-32)
  const signed = {
    product: 'crag-v2',
    format: 'CRAGV2E1',
    algorithm: 'aes-256-gcm',
    key_id: sha256(payloadKey),
    plaintext_sha256: sha256(elf),
    ciphertext_sha256: sha256(payloadBytes),
  }
  const files = {
    'crag-v2': elf,
    [claudeRel]: elf,
    'crag-v2.payload.enc': payloadBytes,
    'crag-license-public.pem': authority.publicKey.export({ format: 'pem', type: 'spki' }),
  }
  for (const [name, body] of Object.entries(files)) {
    fs.writeFileSync(path.join(dir, name), body, {
      mode: name === 'crag-v2' || name.endsWith('/claude') ? 0o755 : 0o644,
    })
  }
  const manifest = {
    family: 'crag',
    version: 'v2',
    kernel_generation: 3,
    software_version: '3.1.3',
    arch,
    runtime: 'native',
    entrypoint: 'crag-v2',
    encrypted: true,
    officialClaude: {
      version: claudeVersion,
      bundled: true,
      path: claudeRel,
      elf: { format: 'ELF64', endian: 'little', machine: arch === 'arm64' ? 183 : 62 },
    },
    capabilities: ['official_full', 'zero', 'cancel', 'telemetry', 'unix_socket_envelope'],
    authorization: {
      scheme: 'ed25519-x25519-v1',
      product: 'crag-v2',
      public_key: pub.toString('base64url'),
      public_key_id: sha256(pub),
    },
    payload: {
      path: 'crag-v2.payload.enc',
      ...signed,
      signature: crypto
        .sign(
          null,
          Buffer.concat([Buffer.from('CRAG-PAYLOAD-V1\0'), Buffer.from(JSON.stringify(signed))]),
          authority.privateKey,
        )
        .toString('base64url'),
    },
    sha256: Object.fromEntries(Object.entries(files).map(([name, body]) => [name, sha256(body)])),
  }
  fs.writeFileSync(path.join(dir, 'manifest.json'), JSON.stringify(manifest, null, 2))
  return { dir, manifest }
}

function seedWrapControlPlane(root, arch = 'amd64') {
  const wrapDir = path.join(root, 'share', 'wrap-cli')
  fs.mkdirSync(wrapDir, { recursive: true })
  fs.writeFileSync(path.join(wrapDir, 'cli-node'), makeElf('wrap-cli', arch), { mode: 0o755 })
  fs.writeFileSync(path.join(wrapDir, 'kin-kernel.bin'), makeElf('wrap-kernel', arch), { mode: 0o755 })
  return wrapDir
}

function setupLocalWrapSlot(t, { id = 'vm-03', dataplane = undefined, arch = 'amd64' } = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'crag-auth-self-heal-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const home = path.join(root, 'vms', id, 'cli-home')
  const kinDir = path.join(home, '.kin')
  const runDir = path.join(root, 'vms', id, 'run')
  fs.mkdirSync(kinDir, { recursive: true })
  fs.mkdirSync(runDir, { recursive: true })
  const vm = {
    id,
    name: 'vm-local-01',
    status: 'running',
    ...(dataplane !== undefined ? { dataplane } : {}),
    runtime: { type: 'docker', container: 'kin-03', arch, worker_run_dir: runDir },
  }
  fs.writeFileSync(path.join(root, 'vms', `${id}.json`), JSON.stringify(vm))
  const wrapperPath = path.join(kinDir, 'kin-kernel')
  const kernelJsonPath = path.join(runDir, 'kernel.json')
  fs.writeFileSync(wrapperPath, wrapKernelWrapperScript(), { mode: 0o755 })
  fs.writeFileSync(
    kernelJsonPath,
    JSON.stringify({ vm_id: id, dataplane: 'wrap', claude_bin: '/home/kincli/.kin/cli-node' }),
  )
  return { root, vm, home, kinDir, runDir, wrapperPath, kernelJsonPath }
}

test('T1: legacy 3.1.3 manifest (bundled:true without officialClaude signature) fails closed with reason official_claude_unsigned', (t) => {
  const { root, kinDir } = setupLocalWrapSlot(t)
  const cragDir = path.join(kinDir, 'crag-v2')
  seedLegacyUnsigned313Tree(root, cragDir, { arch: 'amd64', claudeVersion: '2.1.321' })

  const verified = verifyCragV2Tree(cragDir, { arch: 'amd64', allowPreviousClaude: true })
  assert.equal(verified.ok, false)
  assert.equal(verified.code, 'crag_v2_manifest_invalid')
  assert.equal(verified.reason, 'official_claude_unsigned')
  assert.equal(verified.error, 'CRAG v2 encrypted package authorization is invalid')
})

test('T2 & T3: wrap slot auth login self-heals legacy 3.1.3 to signed 6.0.42 without touching wrap kin-kernel or kernel.json', async (t) => {
  const { root, vm, kinDir, wrapperPath, kernelJsonPath } = setupLocalWrapSlot(t)
  const cragDir = path.join(kinDir, 'crag-v2')
  seedLegacyUnsigned313Tree(root, cragDir, { arch: 'amd64', claudeVersion: '2.1.321' })
  seedEncryptedPackage(root, { arch: 'amd64', revision: '6.0.42', softwareVersion: '6.0.42', claudeVersion: '2.1.354' })

  const wrapperBefore = fs.readFileSync(wrapperPath, 'utf8')
  const wrapperMtimeBefore = fs.statSync(wrapperPath).mtimeMs
  const kernelJsonBefore = fs.readFileSync(kernelJsonPath, 'utf8')

  const bin = await assertAuthLoginReady(root, vm, {
    inspect: () => ({ running: true }),
    cliExists: async (candidate) =>
      fs.existsSync(path.join(kinDir, path.posix.relative('/home/kincli/.kin', candidate))),
  })

  assert.equal(bin, '/home/kincli/.kin/crag-v2/claude-code-2.1.354/claude')
  assert.equal(
    resolveAuthLoginClaude(vm, { projectRoot: root }),
    '/home/kincli/.kin/crag-v2/claude-code-2.1.354/claude',
  )

  const verified = verifyCragV2Tree(cragDir, { arch: 'amd64', allowPreviousClaude: true })
  assert.equal(verified.ok, true, JSON.stringify(verified))
  assert.equal(verified.claudeVersion, '2.1.354')
  assert.equal(verified.manifest.software_version, '6.0.42')

  // T3: zero-intrusion invariant for wrap inference dataplane
  assert.equal(fs.readFileSync(wrapperPath, 'utf8'), wrapperBefore)
  assert.equal(fs.statSync(wrapperPath).mtimeMs, wrapperMtimeBefore)
  assert.equal(fs.readFileSync(kernelJsonPath, 'utf8'), kernelJsonBefore)
})

test('T4: valid but outdated 6.0.40 on wrap slot auto-syncs to newer control-plane 6.0.42 with select=false', (t) => {
  const { root, vm, kinDir, wrapperPath } = setupLocalWrapSlot(t)
  const cragDir = path.join(kinDir, 'crag-v2')
  seedEncryptedPackage(root, { arch: 'amd64', revision: '6.0.40', softwareVersion: '6.0.40', claudeVersion: '2.1.348' })
  stageBundledAuthClaude(root, vm)
  assert.equal(verifyCragV2Tree(cragDir, { arch: 'amd64', allowPreviousClaude: true }).claudeVersion, '2.1.348')

  // Control plane upgrades to 6.0.42 / 2.1.354
  fs.rmSync(path.join(root, 'share', 'crag'), { recursive: true, force: true })
  seedEncryptedPackage(root, { arch: 'amd64', revision: '6.0.42', softwareVersion: '6.0.42', claudeVersion: '2.1.354' })

  const wrapperBefore = fs.readFileSync(wrapperPath, 'utf8')
  stageBundledAuthClaude(root, vm)
  const verified = verifyCragV2Tree(cragDir, { arch: 'amd64', allowPreviousClaude: true })
  assert.equal(verified.ok, true)
  assert.equal(verified.claudeVersion, '2.1.354')
  assert.equal(verified.manifest.software_version, '6.0.42')
  assert.equal(fs.readFileSync(wrapperPath, 'utf8'), wrapperBefore)
})

test('T5: tampered control-plane source fails closed and preserves existing slot directory without staging leftovers', (t) => {
  const { root, vm, kinDir } = setupLocalWrapSlot(t)
  const cragDir = path.join(kinDir, 'crag-v2')
  seedLegacyUnsigned313Tree(root, cragDir, { arch: 'amd64', claudeVersion: '2.1.321' })
  const oldManifestRaw = fs.readFileSync(path.join(cragDir, 'manifest.json'), 'utf8')

  // Case A: tampered officialClaude signature in control-plane package
  const srcDir = seedEncryptedPackage(root, {
    arch: 'amd64',
    revision: '6.0.42',
    softwareVersion: '6.0.42',
    claudeVersion: '2.1.354',
  })
  const srcManifestPath = path.join(srcDir, 'manifest.json')
  const tampered = JSON.parse(fs.readFileSync(srcManifestPath, 'utf8'))
  const sigChars = tampered.officialClaude.signature.split('')
  sigChars[0] = sigChars[0] === 'A' ? 'B' : 'A'
  tampered.officialClaude.signature = sigChars.join('')
  fs.writeFileSync(srcManifestPath, JSON.stringify(tampered))

  assert.throws(
    () => stageBundledAuthClaude(root, vm),
    (err) => {
      assert.equal(err.code, 'crag_v2_manifest_invalid')
      assert.equal(err.reason, 'official_claude_signature')
      return true
    },
  )
  assert.equal(fs.readFileSync(path.join(cragDir, 'manifest.json'), 'utf8'), oldManifestRaw)
  assert.deepEqual(
    fs.readdirSync(kinDir).filter((name) => name.includes('.crag-v2.')),
    [],
  )

  // Case B: tampered binary hash in control-plane package
  fs.rmSync(path.join(root, 'share', 'crag'), { recursive: true, force: true })
  const srcDir2 = seedEncryptedPackage(root, {
    arch: 'amd64',
    revision: '6.0.42',
    softwareVersion: '6.0.42',
    claudeVersion: '2.1.354',
  })
  fs.appendFileSync(path.join(srcDir2, 'claude-code-2.1.354', 'claude'), 'corrupted')

  assert.throws(() => stageBundledAuthClaude(root, vm), { code: 'crag_v2_hash_mismatch' })
  assert.equal(fs.readFileSync(path.join(cragDir, 'manifest.json'), 'utf8'), oldManifestRaw)
})

test('T6: active CRAG inference slot refuses silent overwrite during auth login', (t) => {
  for (const variant of [
    { label: 'dataplane=crag', patch: { dataplane: 'crag' }, cragWrapper: false },
    {
      label: 'kernel_installation=crag',
      patch: { dataplane: 'wrap', kernel_installation: { kernel: 'crag' } },
      cragWrapper: false,
    },
    { label: 'crag wrapper on disk', patch: { dataplane: 'wrap' }, cragWrapper: true },
  ]) {
    const { root, vm, kinDir, wrapperPath } = setupLocalWrapSlot(t)
    const targetVm = { ...vm, ...variant.patch }
    if (variant.cragWrapper) fs.writeFileSync(wrapperPath, cragV2KernelWrapperScript(), { mode: 0o755 })
    const cragDir = path.join(kinDir, 'crag-v2')
    seedLegacyUnsigned313Tree(root, cragDir, { arch: 'amd64', claudeVersion: '2.1.321' })
    const beforeManifest = fs.readFileSync(path.join(cragDir, 'manifest.json'), 'utf8')
    seedEncryptedPackage(root, {
      arch: 'amd64',
      revision: '6.0.42',
      softwareVersion: '6.0.42',
      claudeVersion: '2.1.354',
    })

    assert.throws(
      () => stageBundledAuthClaude(root, targetVm),
      (err) => err.code === 'crag_v2_manifest_invalid' && err.reason === 'official_claude_unsigned',
      `expected fail-closed on ${variant.label}`,
    )
    assert.equal(fs.readFileSync(path.join(cragDir, 'manifest.json'), 'utf8'), beforeManifest)
  }
})

test('T7: ensureOfficialCcNativeCli self-heals stale 3.1.3 tree even when old 2.1.321 binary exists on disk', (t) => {
  const { root, vm, home, kinDir, wrapperPath } = setupLocalWrapSlot(t)
  const cragDir = path.join(kinDir, 'crag-v2')
  seedLegacyUnsigned313Tree(root, cragDir, { arch: 'amd64', claudeVersion: '2.1.321' })
  seedEncryptedPackage(root, { arch: 'amd64', revision: '6.0.42', softwareVersion: '6.0.42', claudeVersion: '2.1.354' })
  const wrapperBefore = fs.readFileSync(wrapperPath, 'utf8')

  const stagedBin = ensureOfficialCcNativeCli(root, vm, home)
  assert.equal(stagedBin, path.join(home, '.kin', 'crag-v2', 'claude-code-2.1.354', 'claude'))
  assert.equal(fs.existsSync(stagedBin), true)
  assert.equal(verifyCragV2Tree(cragDir, { arch: 'amd64', allowPreviousClaude: true }).ok, true)
  assert.equal(fs.readFileSync(wrapperPath, 'utf8'), wrapperBefore)
})

test('T8: inspectKernelChanges and syncWrapSample detect and refresh local wrap slot auth CLI without setting kernel_changed', (t) => {
  const { root, vm, kinDir, wrapperPath } = setupLocalWrapSlot(t, { dataplane: 'wrap' })
  seedWrapControlPlane(root, 'amd64')
  // Sync wrap payload first so wrap kernel_changed is false
  const initial = syncWrapSample(root, [vm])
  assert.equal(initial.ok, true)

  // Now simulate legacy 3.1.3 staged auth CLI and newer control-plane 6.0.42
  const cragDir = path.join(kinDir, 'crag-v2')
  seedLegacyUnsigned313Tree(root, cragDir, { arch: 'amd64', claudeVersion: '2.1.321' })
  seedEncryptedPackage(root, { arch: 'amd64', revision: '6.0.42', softwareVersion: '6.0.42', claudeVersion: '2.1.354' })

  const preflight = inspectKernelChanges(root, [vm])
  assert.equal(preflight.ok, true)
  assert.equal(preflight.items[0].kernel_changed, false)
  assert.equal(preflight.items[0].auth_cli_status, 'invalid')
  assert.equal(preflight.items[0].auth_cli_reason, 'official_claude_unsigned')
  assert.equal(preflight.items[0].auth_cli_changed, true)

  const wrapperBefore = fs.readFileSync(wrapperPath, 'utf8')
  const synced = syncWrapSample(root, [vm])
  assert.equal(synced.ok, true)
  assert.equal(synced.changed, false)
  assert.equal(synced.items[0].kernel_changed, false)
  assert.equal(synced.items[0].auth_cli_changed, true)
  assert.equal(fs.readFileSync(wrapperPath, 'utf8'), wrapperBefore)

  const afterCheck = inspectKernelChanges(root, [vm])
  assert.equal(afterCheck.ok, true)
  assert.equal(afterCheck.items[0].kernel_changed, false)
  assert.equal(afterCheck.items[0].auth_cli_status, 'ok')
  assert.equal(afterCheck.items[0].auth_cli_changed, false)
})

test('T9: concurrent assertAuthLoginReady calls on the same wrap slot serialize cleanly with zero temp leftovers', async (t) => {
  const { root, vm, kinDir } = setupLocalWrapSlot(t)
  const cragDir = path.join(kinDir, 'crag-v2')
  seedLegacyUnsigned313Tree(root, cragDir, { arch: 'amd64', claudeVersion: '2.1.321' })
  seedEncryptedPackage(root, { arch: 'amd64', revision: '6.0.42', softwareVersion: '6.0.42', claudeVersion: '2.1.354' })

  const results = await Promise.all(
    Array.from({ length: 5 }, () =>
      assertAuthLoginReady(root, vm, {
        inspect: () => ({ running: true }),
        cliExists: async (candidate) =>
          fs.existsSync(path.join(kinDir, path.posix.relative('/home/kincli/.kin', candidate))),
      }),
    ),
  )
  assert.deepEqual(
    results,
    Array.from({ length: 5 }, () => '/home/kincli/.kin/crag-v2/claude-code-2.1.354/claude'),
  )
  assert.equal(verifyCragV2Tree(cragDir, { arch: 'amd64', allowPreviousClaude: true }).ok, true)
  assert.deepEqual(
    fs.readdirSync(kinDir).filter((name) => name.includes('.crag-v2.')),
    [],
  )
})

test('T10: installing crag onto a wrap-running slot inheriting global routing=crag with pre-staged login .kin/crag-v2 does not falsely fail prepareCragRollback', async (t) => {
  const { root, vm, home, kinDir } = setupLocalWrapSlot(t, { id: 'vm-switch' })
  fs.mkdirSync(path.join(home, '.claude'), { recursive: true })
  fs.writeFileSync(path.join(home, '.claude', 'credentials.json'), 'cred')
  seedWrapControlPlane(root, 'amd64')
  seedEncryptedPackage(root, { arch: 'amd64', revision: '6.0.42', softwareVersion: '6.0.42', claudeVersion: '2.1.354' })
  activateFixture(root, vm)
  seedLegacyUnsigned313Tree(root, path.join(kinDir, 'crag-v2'), { arch: 'amd64', claudeVersion: '2.1.321' })

  const result = await installKernelTargets({
    projectRoot: root,
    routing: { inference: { dataplane: 'crag' } },
    targets: [{ id: vm.id, kernel: 'crag' }],
    ops: {
      initializeSlotSeedFiles(project, candidate) {
        return initializeSlotSeedFiles(project, candidate, slotHost({ ...candidate, node_id: null }))
      },
      stopSlot(current) {
        return { ok: true, runtime: { ...current.runtime, stopped: true } }
      },
      suspendVmRuntimeRestart() {
        return { ok: true }
      },
      startSlotReady(current) {
        return { ok: true, rust_ok: true, runtime: { ...current.runtime, pid: 123, stopped: false } }
      },
    },
  })
  assert.equal(result.ok, true, JSON.stringify(result))
  assert.equal(verifyCragV2Tree(path.join(kinDir, 'crag-v2'), { arch: 'amd64', allowPreviousClaude: true }).ok, true)
})

test('T11: remote cluster slot assertAuthLoginReady auto-heals missing 2.1.354 CLI via pushRemoteCrag with zero container restart', async (t) => {
  const { root } = setupLocalWrapSlot(t, { id: 'remote-seed' })
  seedEncryptedPackage(root, { arch: 'amd64', revision: '6.0.43', softwareVersion: '6.0.43', claudeVersion: '2.1.354' })
  const remoteVm = {
    id: 'vm-remote-01',
    node_id: 'node-remote-01',
    status: 'running',
    dataplane: 'wrap',
    runtime: { type: 'docker', container: 'kin-vm-remote-01', arch: 'amd64' },
  }
  const sockDir = path.join(root, 'data', 'cluster', remoteVm.node_id)
  fs.mkdirSync(sockDir, { recursive: true })
  const sockPath = path.join(sockDir, 'docker.sock')
  const server = http.createServer((_req, res) => {
    res.setHeader('content-type', 'application/json')
    res.end(JSON.stringify({ State: { Running: true, Restarting: false } }))
  })
  await new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(sockPath, resolve)
  })
  bindPlacement({
    manager: {
      docker: () => () => net.connect(sockPath),
      nodePlatform: () => 'linux',
    },
    projectRoot: root,
    getRouting: () => ({}),
  })
  t.after(async () => {
    unbindPlacement()
    await new Promise((resolve) => server.close(resolve))
  })

  let remoteHasNewCli = false
  let pushCalls = 0
  const bin = await assertAuthLoginReady(root, remoteVm, {
    cliExists: async (candidate) => {
      assert.equal(candidate, '/opt/kin-live/crag-v2/claude-code-2.1.354/claude')
      return remoteHasNewCli
    },
    pushRemoteCrag: async (targetVm, projRoot, session, opts) => {
      pushCalls += 1
      assert.equal(targetVm.id, remoteVm.id)
      assert.equal(projRoot, root)
      assert.equal(session, null)
      assert.deepEqual(opts, { required: false })
      remoteHasNewCli = true
      return { ok: true, pushed: true }
    },
  })
  assert.equal(bin, '/opt/kin-live/crag-v2/claude-code-2.1.354/claude')
  assert.equal(pushCalls, 1)

  // T12: concurrent remote auth checks serialize under per-VM lock and push only once
  remoteHasNewCli = false
  pushCalls = 0
  const concurrent = await Promise.all(
    Array.from({ length: 4 }, () =>
      assertAuthLoginReady(root, remoteVm, {
        cliExists: async () => remoteHasNewCli,
        pushRemoteCrag: async () => {
          pushCalls += 1
          await new Promise((r) => setTimeout(r, 15))
          remoteHasNewCli = true
          return { ok: true, pushed: true }
        },
      }),
    ),
  )
  assert.deepEqual(
    concurrent,
    Array.from({ length: 4 }, () => '/opt/kin-live/crag-v2/claude-code-2.1.354/claude'),
  )
  assert.equal(pushCalls, 1)

  // T13: fail-closed with claude_cli_missing if remote node push throws or binary still absent
  remoteHasNewCli = false
  await assert.rejects(
    assertAuthLoginReady(root, remoteVm, {
      cliExists: async () => false,
      pushRemoteCrag: async () => {
        throw new Error('node_offline')
      },
    }),
    { code: 'claude_cli_missing' },
  )

  // T14: the push failure cause reaches the terminal instead of a bare "sync the client" hint
  await assert.rejects(
    assertAuthLoginReady(root, remoteVm, {
      cliExists: async () => false,
      pushRemoteCrag: async () => {
        throw Object.assign(new Error('SFTP write timed out\nafter 60000ms'), { code: 'sftp_timeout' })
      },
    }),
    (err) => {
      assert.equal(err.code, 'claude_cli_missing')
      assert.equal(err.reason, 'remote_push_failed')
      assert.match(err.message, /自动同步到节点失败/)
      assert.match(err.message, /sftp_timeout: SFTP write timed out after 60000ms/)
      return true
    },
  )

  // T15: no CRAG package for the node arch is reported, not silently skipped
  await assert.rejects(
    assertAuthLoginReady(root, { ...remoteVm, runtime: { ...remoteVm.runtime, arch: 'arm64' } }, {
      cliExists: async () => false,
      pushRemoteCrag: async () => ({ ok: true, pushed: false, skipped: 'missing' }),
    }),
    (err) => {
      assert.equal(err.code, 'claude_cli_missing')
      assert.equal(err.reason, 'crag_package_missing_for_arch')
      assert.match(err.message, /arm64/)
      return true
    },
  )

  // T16: push reported success but the binary is still absent
  await assert.rejects(
    assertAuthLoginReady(root, remoteVm, {
      cliExists: async () => false,
      pushRemoteCrag: async () => ({ ok: true, pushed: true }),
    }),
    (err) => {
      assert.equal(err.code, 'claude_cli_missing')
      assert.equal(err.reason, 'remote_cli_still_missing')
      assert.match(err.message, /claude-code-2\.1\.354\/claude/)
      return true
    },
  )
})
