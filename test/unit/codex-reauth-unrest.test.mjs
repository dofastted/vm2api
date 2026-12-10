import assert from 'node:assert/strict'
import test from 'node:test'
import { PoolScheduler } from '../../src/lib/pool/pool-scheduler.mjs'

function makePool() {
  const unrested = []
  const pool = new PoolScheduler({
    runtimeRepo: { clearAuthCooldown: () => false, clearGrantRevokeCooldown: () => false },
    schedulerRuntime: {
      unrestNode: async (nodeKey) => {
        unrested.push(nodeKey)
        return { sink_cleared: true }
      },
    },
  })
  return { pool, unrested }
}

test('unrestCodexNode clears the codex_vm node, not the claude_vm one (#2086)', () => {
  const { pool, unrested } = makePool()
  assert.equal(pool.unrestCodexNode('laborrushes-3l9m0ix9icloudcom'), true)
  assert.deepEqual(unrested, ['codex_vm:laborrushes-3l9m0ix9icloudcom'])
})

test('unrestVmNode keeps targeting claude_vm only (contract unchanged)', () => {
  const { pool, unrested } = makePool()
  assert.equal(pool.unrestVmNode('vm-35'), true)
  assert.deepEqual(unrested, ['claude_vm:vm-35'])
})

test('unrestCodexNode is a no-op without an id or without a scheduler runtime', () => {
  const { pool, unrested } = makePool()
  assert.equal(pool.unrestCodexNode(''), false)
  assert.equal(pool.unrestCodexNode(null), false)
  assert.deepEqual(unrested, [])
  const bare = new PoolScheduler({})
  assert.equal(bare.unrestCodexNode('x'), false)
})

test('a rejected Rust unrest never throws into the caller', async () => {
  const pool = new PoolScheduler({
    schedulerRuntime: {
      unrestNode: async () => {
        throw new Error('scheduler down')
      },
    },
  })
  assert.doesNotThrow(() => pool.unrestCodexNode('vm-1'))
  await new Promise((r) => setTimeout(r, 5))
})

// The bug behind #2086 was a half-fix: reopening a Codex slot after a credential change must
// unrest the Rust scheduler's node penalty, and Batch B2 removes the legacy JS-side hold (`openai-account-runtime.mjs`).
// Guard the wiring: zero JS hold references remain and both reopen sites unrest the Rust node.
test('panel-routes removes legacy JS OpenAI holds and every reopen site unrests the Rust node', async () => {
  const { readFile } = await import('node:fs/promises')
  const src = await readFile(new URL('../../src/lib/admin/panel-routes.mjs', import.meta.url), 'utf8')
  assert.doesNotMatch(src, /openai-account-runtime|clearOpenAIAccountHold/)
  const matches = [...src.matchAll(/unrestCodexNode\?\.\(/g)]
  assert.ok(matches.length >= 2, `expected at least 2 unrestCodexNode reopen sites, found ${matches.length}`)
})

test('commitImportedCodexVm callers hand the pool scheduler through', async () => {
  const { readFile } = await import('node:fs/promises')
  const src = await readFile(new URL('../../src/lib/admin/panel-routes.mjs', import.meta.url), 'utf8')
  const calls = [...src.matchAll(/await commitImportedCodexVm\(\{([\s\S]*?)\n\s*\}\)/g)]
  assert.ok(calls.length >= 2, `expected 2+ callers, found ${calls.length}`)
  for (const [, body] of calls) assert.match(body, /poolScheduler:\s*ctx\.poolScheduler/)
})

test('panel Codex re-import / re-OAuth commitImportedCodexVm passes current credential_generation via UDS (#3833)', async (t) => {
  if (process.platform === 'win32') return t.skip('Unix domain sockets test runs on Linux/WSL')
  const fs = await import('node:fs')
  const http = await import('node:http')
  const os = await import('node:os')
  const path = await import('node:path')
  const { createPanelHandler } = await import('../../src/lib/admin/panel-routes.mjs')
  const { seedEncryptedPackage } = await import('../fixtures/crag-license.mjs')

  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-panel-reoauth-cas-'))
  const sockDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-panel-sock-'))
  const socketPath = path.join(sockDir, 'shared.sock')
  let generation = 1
  const seenExpected = []

  const server = http.createServer((req, res) => {
    if (req.method === 'GET' && req.url?.endsWith('/health')) {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ ok: true, credential_generation: generation }))
      return
    }
    let raw = ''
    req.on('data', (c) => {
      raw += c
    })
    req.on('end', () => {
      const payload = JSON.parse(raw)
      seenExpected.push(payload.expected_credential_generation)
      if (payload.expected_credential_generation !== generation) {
        res.writeHead(409, { 'content-type': 'application/json' })
        res.end(JSON.stringify({ error: { code: 'generation_conflict', message: 'generation conflict' } }))
        return
      }
      generation += 1
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ ok: true, credential_generation: generation }))
    })
  })
  await new Promise((resolve) => server.listen(socketPath, resolve))
  t.after(async () => {
    server.closeAllConnections?.()
    await new Promise((resolve) => server.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
    fs.rmSync(sockDir, { recursive: true, force: true })
  })

  seedEncryptedPackage(root)
  const template = path.join(root, 'share/wrap-cli')
  fs.mkdirSync(template, { recursive: true })
  for (const name of ['kin-kernel.bin', 'cli-node']) fs.writeFileSync(path.join(template, name), 'fixture')
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  const vmId = 'vm-reoauth-cas-1'
  fs.writeFileSync(
    path.join(root, 'vms', `${vmId}.json`),
    JSON.stringify({
      id: vmId,
      name: 'reoauth-cas',
      platform: 'openai',
      family: 'codex',
      codex_kernel: true,
      runtime: { type: 'host' },
      device_id: '11111111-2222-4333-8444-555555555555',
      codex: { installation_id: '11111111-2222-4333-8444-555555555555' },
      proxy: { id: 'px-1', url: 'socks5://198.51.100.10:1080' },
    }),
  )

  const codexKernelOps = {
    getCodexKernelMode: () => 'shared',
    upsertSharedCodexAccount: async (vm) => ({
      ok: true,
      mode: 'shared',
      ref: vm.id,
      envGeneration: 2,
      socketPath,
      tokenPath: path.join(sockDir, 'shared.token'),
      token: 'tok-reoauth',
    }),
  }

  const invokeImport = async (accessToken) => {
    const response = {}
    const handlePanel = createPanelHandler({
      cfg: { paths: { project: root } },
      requireAuth: (req) => {
        req.apiKeyKind = 'master'
        req.panelRole = 'admin'
        return true
      },
      proxyPool: { unbindVm() {}, getProxyForVm: () => null },
      routingConfig: { codex: {} },
      codexKernelOps,
      readBody: async () => ({
        vm_id: vmId,
        access_token: accessToken,
        refresh_token: 'rt-reoauth',
        email: 'cas@openai.example',
      }),
      json: (_res, status, body) => {
        response.status = status
        response.body = body
      },
    })
    await handlePanel({ method: 'POST' }, {}, new URL('http://localhost/api/panel/vms/import'))
    return response
  }

  const first = await invokeImport('at-reoauth-1')
  assert.equal(first.status, 200, JSON.stringify(first.body))
  const second = await invokeImport('at-reoauth-2')
  assert.equal(second.status, 200, JSON.stringify(second.body))
  assert.deepEqual(seenExpected, [1, 2])
})
