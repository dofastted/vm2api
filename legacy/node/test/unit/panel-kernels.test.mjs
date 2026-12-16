import test, { after, before } from 'node:test'
import assert from 'node:assert/strict'
import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import zlib from 'node:zlib'
import { fileURLToPath } from 'node:url'
import { readArtifactIssuer } from '../../src/lib/admin/artifact-download.mjs'
import { createArtifactDownloadHandler } from '../../src/lib/admin/artifact-routes.mjs'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { authorizePanelRoute } from '../../src/lib/admin/panel-acl.mjs'
import { getVm } from '../../src/lib/vm/vm-registry.mjs'
import { cragLicenseDirectory } from '../../src/lib/vm/crag-license.mjs'
import { activateFixture, seedEncryptedPackage } from '../../../../test/fixtures/crag-license.mjs'

const env = Object.fromEntries(
  ['KIN_SLOT_RUN_ROOT', 'KIN_CRAG_V2_ROOT', 'KIN_WRAP_CLI_ROOT', 'KIN_KERNEL_BIN'].map((key) => [
    key,
    process.env[key],
  ]),
)
before(() => {
  for (const key of Object.keys(env)) delete process.env[key]
})
after(() => {
  for (const [key, value] of Object.entries(env)) {
    if (value == null) delete process.env[key]
    else process.env[key] = value
  }
})
function elf(payload) {
  const bytes = Buffer.alloc(96 + payload.length)
  bytes.set([0x7f, 0x45, 0x4c, 0x46, 2, 1, 1])
  bytes.writeUInt16LE(3, 16)
  bytes.writeUInt16LE(62, 18)
  bytes.writeUInt32LE(1, 20)
  bytes.write(payload, 96)
  return bytes
}
function writable(root) {
  if (!fs.existsSync(root)) return
  fs.chmodSync(root, 0o755)
  for (const entry of fs.readdirSync(root, { withFileTypes: true })) {
    if (entry.isDirectory()) writable(path.join(root, entry.name))
  }
}
function fixture(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'panel-kernels-'))
  t.after(() => {
    writable(root)
    fs.rmSync(root, { recursive: true, force: true })
  })
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  const vms = [
    { id: 'vm-13', status: 'running', dataplane: 'wrap', owner_user_id: 'owner-a' },
    { id: 'vm-14', status: 'running', dataplane: 'wrap', owner_user_id: 'owner-b' },
    { id: 'vm-gpt', status: 'running', platform: 'openai', family: 'codex', codex_kernel: true },
  ]
  for (const vm of vms) fs.writeFileSync(path.join(root, 'vms', `${vm.id}.json`), JSON.stringify(vm))
  const cli = path.join(root, 'share', 'wrap-cli')
  fs.mkdirSync(cli, { recursive: true })
  fs.writeFileSync(path.join(cli, 'kin-kernel.bin'), elf('cached-kernel'), { mode: 0o755 })
  fs.writeFileSync(path.join(cli, 'cli-node'), elf('cached-cli'), { mode: 0o755 })
  seedEncryptedPackage(root)
  return { root, vms }
}
async function route(root, method, endpoint, body, options = {}) {
  const response = {}
  const handle = createPanelHandler({
    cfg: { paths: { project: root } },
    routingConfig: {},
    requireAuth(req) {
      req.panelUser = 'fixture'
      req.panelRole = options.role || 'admin'
      req.panelUserId = 'owner-a'
      return true
    },
    json(_res, status, payload) {
      response.status = status
      response.body = payload
      return true
    },
    readBody: async () => body,
    ...options.ctx,
  })
  await handle({ method }, {}, new URL(`http://localhost/api/panel/kernels${endpoint}`))
  return response
}

test('catalog has exactly two public products and lists licenses without initializing any identity', async (t) => {
  const { root, vms } = fixture(t)
  const records = vms.map((vm) => fs.readFileSync(path.join(root, 'vms', `${vm.id}.json`)))
  const response = await route(root, 'GET', '')
  assert.equal(response.status, 200)
  assert.deepEqual(
    response.body.data.kernels.map((item) => item.id),
    ['cli-node', 'crag'],
  )
  assert.equal(response.body.data.kernels[0].paid, false)
  assert.equal(response.body.data.kernels[1].paid, true)
  assert.deepEqual(Object.keys(response.body.data.licenses).sort(), ['vm-13', 'vm-14'])
  assert.equal(response.body.data.licenses['vm-13'].valid, false)
  assert.doesNotMatch(
    JSON.stringify(response.body),
    /machine_code|device_public_key|private_key|registration\.code|wrapped_key|ciphertext|\/tmp\//,
  )
  for (const [index, vm] of vms.entries()) {
    assert.equal(fs.existsSync(path.join(root, 'vms', vm.id)), false)
    assert.deepEqual(fs.readFileSync(path.join(root, 'vms', `${vm.id}.json`)), records[index])
  }
})

test('catalog exposes authenticated license status and installed metadata but no registration material', async (t) => {
  const { root, vms } = fixture(t)
  const active = activateFixture(root, vms[0])
  const file = path.join(root, 'vms', 'vm-13.json')
  const vm = getVm(root, 'vm-13')
  vm.kernel_installation = { kernel: 'crag', version: 'v2', installed_at: '2026-11-01T00:00:00.000Z' }
  fs.writeFileSync(file, JSON.stringify(vm))
  const deviceFile = path.join(cragLicenseDirectory(root, vm), 'device.json')
  const before = fs.readFileSync(deviceFile)
  const response = await route(root, 'GET', '')
  assert.equal(response.body.data.licenses['vm-13'].valid, true)
  assert.equal(response.body.data.licenses['vm-13'].expires_at, active.license.expires_at)
  assert.deepEqual(response.body.data.installations['vm-13'], vm.kernel_installation)
  assert.doesNotMatch(
    JSON.stringify(response.body),
    /CRAGM1|CRAGL1|machine_code|device_public_key|private_key|wrapped_key|payload_key/,
  )
  assert.deepEqual(fs.readFileSync(deviceFile), before)
  assert.equal(fs.existsSync(path.join(root, 'vms', 'vm-14')), false)
})

for (const role of ['user', 'super']) {
  for (const [method, endpoint] of [
    ['GET', ''],
    ['GET', '/releases'],
    ['POST', '/pull'],
    ['POST', '/install'],
  ]) {
    test(`${role} cannot access kernel ${method} ${endpoint || 'inventory'}`, async (t) => {
      const { root } = fixture(t)
      const response = await route(
        root,
        method,
        endpoint,
        { kernel: 'cli-node', targets: [{ id: 'vm-14', kernel: 'cli-node' }] },
        {
          role,
          ctx: {
            readBody() {
              assert.fail('authorization must precede body parsing')
            },
            fetchImpl() {
              assert.fail('no download')
            },
            kernelInstallOps: {
              stopSlot() {
                assert.fail('no stop')
              },
            },
          },
        },
      )
      assert.equal(response.status, 403)
      assert.equal(authorizePanelRoute(method, `/api/panel/kernels${endpoint}`, role).ok, false)
    })
  }
}

for (const body of [
  {},
  { targets: [] },
  { targets: [{ id: '', kernel: 'cli-node' }] },
  {
    targets: [
      { id: 'vm-13', kernel: 'cli-node' },
      { id: 'vm-13', kernel: 'crag' },
    ],
  },
  {
    targets: [
      { id: 'vm-13', kernel: 'cli-node' },
      { id: 'missing', kernel: 'crag' },
    ],
  },
]) {
  test(`route rejects invalid complete scope before stop: ${JSON.stringify(body)}`, async (t) => {
    const { root, vms } = fixture(t)
    const records = vms.map((vm) => fs.readFileSync(path.join(root, 'vms', `${vm.id}.json`)))
    const response = await route(root, 'POST', '/install', body, {
      ctx: {
        kernelInstallOps: {
          stopSlot() {
            assert.fail('no partial scope stop')
          },
        },
      },
    })
    assert.ok([400, 404].includes(response.status))
    assert.equal(response.body.ok, false)
    for (const [index, vm] of vms.entries())
      assert.deepEqual(fs.readFileSync(path.join(root, 'vms', `${vm.id}.json`)), records[index])
  })
}

test('install route changes only explicit Claude target, returns partial outcomes, and never activates paid identity', async (t) => {
  const { root } = fixture(t)
  const untouched = fs.readFileSync(path.join(root, 'vms', 'vm-gpt.json'))
  const stopped = []
  const response = await route(
    root,
    'POST',
    '/install',
    {
      targets: [
        { id: 'vm-13', kernel: 'cli-node' },
        { id: 'vm-14', kernel: 'crag' },
      ],
    },
    {
      ctx: {
        kernelInstallOps: {
          stopSlot(vm) {
            stopped.push(vm.id)
            return { ok: true }
          },
          suspendVmRuntimeRestart() {
            return { ok: true }
          },
          startSlotReady() {
            return { ok: true, rust_ok: true }
          },
        },
      },
    },
  )
  assert.equal(response.status, 200)
  const report = response.body.data
  assert.equal(report.total, 2)
  assert.equal(report.ok_count, 1)
  assert.equal(report.failed_count, 1)
  assert.equal(report.ok, false)
  assert.deepEqual(stopped, ['vm-13'])
  assert.equal(report.items[0].stopped, false)
  assert.equal(report.items[0].restarted, true)
  assert.equal(report.items[1].stopped, false)
  assert.equal(report.items[1].code, 'license_required')
  assert.equal(getVm(root, 'vm-13').status, 'running')
  assert.equal(getVm(root, 'vm-14').status, 'running')
  assert.equal(fs.existsSync(cragLicenseDirectory(root, { id: 'vm-14' })), false)
  assert.deepEqual(fs.readFileSync(path.join(root, 'vms', 'vm-gpt.json')), untouched)
})

function releaseFetch() {
  const payloads = { 1: elf('pulled-kernel'), 2: elf('pulled-cli') }
  const assets = [
    {
      name: 'kin-kernel',
      size: payloads['1'].length,
      url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/1',
    },
    {
      name: 'cli-node',
      size: payloads['2'].length,
      url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/2',
    },
  ]
  return async (url) => {
    const href = String(url)
    if (new URL(href).pathname.endsWith('/releases')) {
      const crag = (tag) => ({
        name: 'crag-v2-licensed-amd64.tar.gz',
        size: 1024,
        browser_download_url: `https://github.com/dofastted/vm2api/releases/download/${tag}/crag-v2-licensed-amd64.tar.gz`,
      })
      const geminiAssets = (tag) =>
        ['craggemini', 'craggemini.payload.enc', 'libagy_bridge.so', 'crag-license-public.pem', 'manifest.json'].map(
          (name) => ({
            name,
            size: 512,
            browser_download_url: `https://github.com/dofastted/vm2api/releases/download/${tag}/${name}`,
          }),
        )
      const standard = 'payload-2026.11.14-crag-1.2.1'
      const legacy = `${standard}-legacy`
      const geminiOk = 'payload-2026.11.24-gemini-0.4.6'
      const geminiIncomplete = 'payload-2026.11.24-gemini-0.4.7'
      const geminiDraft = 'payload-2026.11.24-gemini-0.4.8'
      return Response.json([
        { tag_name: 'v1.2.4', draft: true, prerelease: false, assets },
        { tag_name: 'v1.2.3', draft: false, prerelease: false, assets },
        { tag_name: 'v1.2.2', draft: false, prerelease: false, assets: assets.slice(0, 1) },
        { tag_name: 'v1.2.1', draft: false, prerelease: false, assets },
        { tag_name: 'payload-2026.11.15-crag-1.2.3', draft: false, assets: [] },
        { tag_name: legacy, draft: false, prerelease: true, assets: [crag(legacy)] },
        { tag_name: standard, draft: false, prerelease: true, assets: [crag(standard)] },
        { tag_name: geminiDraft, draft: true, prerelease: true, assets: geminiAssets(geminiDraft) },
        {
          tag_name: geminiIncomplete,
          draft: false,
          prerelease: true,
          assets: geminiAssets(geminiIncomplete).slice(0, 4),
        },
        { tag_name: geminiOk, draft: false, prerelease: true, assets: geminiAssets(geminiOk) },
      ])
    }
    if (href.endsWith('/releases/latest')) return Response.json({ tag_name: 'v1.2.3', assets })
    if (href.endsWith('/releases/tags/v1.2.1')) return Response.json({ tag_name: 'v1.2.1', assets })
    const payload = payloads[href.split('/').pop()]
    assert.ok(payload, `unexpected request: ${href}`)
    return new Response(payload, { headers: { 'content-length': String(payload.length) } })
  }
}

test('pull route updates cache only and returns actionable paid asset failure without fallback', async (t) => {
  const { root, vms } = fixture(t)
  fs.mkdirSync(path.join(root, 'deploy'))
  fs.writeFileSync(path.join(root, 'deploy/payload.json'), JSON.stringify({ crag_release: 'v1.2.3' }))
  const records = vms.map((vm) => fs.readFileSync(path.join(root, 'vms', `${vm.id}.json`)))
  const options = {
    ctx: {
      fetchImpl: releaseFetch(),
      kernelInstallOps: {
        stopSlot() {
          assert.fail('pull cannot stop VMs')
        },
      },
    },
  }
  const pulled = await route(root, 'POST', '/pull', { kernel: 'cli-node' }, options)
  assert.equal(pulled.status, 200, JSON.stringify(pulled.body))
  assert.equal(pulled.body.data.kernel.id, 'cli-node')
  assert.equal(pulled.body.data.kernel.version, '1.2.3')
  assert.equal(pulled.body.data.release.tag, 'v1.2.3')
  const versions = await route(root, 'GET', '/releases', null, options)
  assert.equal(versions.status, 200)
  assert.deepEqual(versions.body.data, {
    'cli-node': ['v1.2.3', 'v1.2.1'],
    crag: ['payload-2026.11.14-crag-1.2.1'],
    craggemini: [],
  })
  const historical = await route(root, 'POST', '/pull', { kernel: 'cli-node', tag: 'v1.2.1' }, options)
  assert.equal(historical.status, 200, JSON.stringify(historical.body))
  assert.equal(historical.body.data.release.tag, 'v1.2.1')
  const paid = await route(root, 'POST', '/pull', { kernel: 'crag', tag: 'v1.2.3' }, options)
  assert.notEqual(paid.status, 200)
  assert.match(paid.body.error.code, /crag.*asset.*missing/)
  const inventory = await route(root, 'GET', '')
  assert.equal(inventory.body.data.kernels[0].release_tag, 'v1.2.1')
  assert.equal(inventory.body.data.kernels[1].ready, true, 'missing paid release must preserve local signed package')
  for (const [index, vm] of vms.entries()) {
    assert.deepEqual(fs.readFileSync(path.join(root, 'vms', `${vm.id}.json`)), records[index])
    assert.equal(fs.existsSync(path.join(root, 'vms', vm.id)), false)
  }
})

test('catalog reports the deployed CRAG pin and omits an unusable one', async (t) => {
  const { root } = fixture(t)
  const deploy = path.join(root, 'deploy')
  const pin = async () => (await route(root, 'GET', '')).body.data.crag_pin
  assert.equal(await pin(), null, '没有 deploy/payload.json 时不应编造 pin')
  fs.mkdirSync(deploy)
  // A release tag is not a CRAG payload tag and must not be offered as one.
  fs.writeFileSync(path.join(deploy, 'payload.json'), JSON.stringify({ crag_release: 'v1.2.3' }))
  assert.equal(await pin(), null)
  fs.writeFileSync(path.join(deploy, 'payload.json'), JSON.stringify({ crag_release: 'payload-2026.11.14-crag-1.2.1' }))
  assert.deepEqual(await pin(), { tag: 'payload-2026.11.14-crag-1.2.1' }, '未收录的载荷仍要给出 tag')
  fs.writeFileSync(
    path.join(deploy, 'payload.json'),
    JSON.stringify({ crag_release: 'payload-2026.11.21-crag-3.1.12' }),
  )
  const known = await pin()
  assert.equal(known.tag, 'payload-2026.11.21-crag-3.1.12')
  assert.match(known.label, /3\.1\.12/)
  // The pin describes the release, never the cached package.
  const body = (await route(root, 'GET', '')).body.data
  assert.equal(body.kernels[1].id, 'crag')
  assert.equal(body.kernels[1].payload_tag, undefined)
  assert.equal(body.gemini_pin, null)
  fs.writeFileSync(
    path.join(deploy, 'payload.json'),
    JSON.stringify({
      crag_release: 'payload-2026.11.21-crag-3.1.12',
      geminiDefaultLinuxAmd64: { tag: 'payload-2026.11.24-gemini-0.4.6' },
    }),
  )
  assert.deepEqual((await route(root, 'GET', '')).body.data.gemini_pin, {
    tag: 'payload-2026.11.24-gemini-0.4.6',
    version: '0.4.6',
  })
  fs.writeFileSync(
    path.join(deploy, 'payload.json'),
    JSON.stringify({
      geminiDefaultLinuxAmd64: { tag: 'v0.4.6' },
    }),
  )
  assert.equal((await route(root, 'GET', '')).body.data.gemini_pin, null)
  fs.copyFileSync(
    fileURLToPath(new URL('../../../../deploy/payload.json', import.meta.url)),
    path.join(deploy, 'payload.json'),
  )
  assert.equal((await route(root, 'GET', '')).body.data.gemini_pin, null, '本地公钥 pin 不提供下载版本')
})

test('pull route follows the release pin only when the caller asks for it', async (t) => {
  const { root } = fixture(t)
  fs.mkdirSync(path.join(root, 'deploy'))
  fs.writeFileSync(
    path.join(root, 'deploy/payload.json'),
    JSON.stringify({ crag_release: 'payload-2026.11.14-crag-1.2.1' }),
  )
  const asked = []
  const options = {
    ctx: {
      fetchImpl: async (url) => {
        asked.push(String(url))
        return Response.json([])
      },
    },
  }
  const pinned = await route(root, 'POST', '/pull', { kernel: 'crag', latest: false }, options)
  assert.notEqual(pinned.status, 200)
  assert.ok(
    asked.some((href) => href.endsWith('/releases/tags/payload-2026.11.14-crag-1.2.1')),
    `应请求被 pin 的载荷，实际为 ${JSON.stringify(asked)}`,
  )
  asked.length = 0
  // Omitting the flag keeps the existing two-step behaviour: newest release.
  await route(root, 'POST', '/pull', { kernel: 'crag' }, options)
  assert.equal(
    asked.some((href) => href.includes('payload-2026.11.14-crag-1.2.1')),
    false,
    '默认不应走 pin',
  )
  for (const latest of ['false', 0, null]) {
    const rejected = await route(root, 'POST', '/pull', { kernel: 'crag', latest }, options)
    if (latest === null) {
      assert.notEqual(rejected.body.error?.code, 'kernel_target_invalid', 'null 视为未提供')
      continue
    }
    assert.equal(rejected.status, 400)
    assert.equal(rejected.body.error.code, 'kernel_target_invalid')
  }
})

test('removed dead kernel cache routes (/cached and /select) return 404', async (t) => {
  const { root } = fixture(t)
  const cached = await route(root, 'GET', '/cached?kernel=cli-node')
  assert.equal(cached.status, 404)
  const selected = await route(root, 'POST', '/select', { kernel: 'cli-node', tag: 'v1.2.3' })
  assert.equal(selected.status, 404)
})

test('CRAG pull supports dual channels (GitHub and CF R2) with cloud authorization and issuer pin', async (t) => {
  const repoRoot = fileURLToPath(new URL('../../../../', import.meta.url))
  const pinnedKey = readArtifactIssuer(repoRoot, 'crag')
  assert.equal(pinnedKey.asymmetricKeyType, 'ed25519')

  const { root } = fixture(t)
  // Reject invalid source or cf_r2 on cli-node
  const badSource = await route(root, 'POST', '/pull', { kernel: 'crag', source: 'mirror' })
  assert.equal(badSource.status, 400)
  assert.equal(badSource.body.error.code, 'kernel_target_invalid')

  const cliNodeR2 = await route(root, 'POST', '/pull', { kernel: 'cli-node', source: 'cf_r2' })
  assert.equal(cliNodeR2.status, 400)
  assert.equal(cliNodeR2.body.error.code, 'kernel_target_invalid')

  // Unpurchased CRAG host fails closed on cf_r2 channel with 403 crag_purchase_required
  const unpurchased = await route(
    root,
    'POST',
    '/pull',
    { kernel: 'crag', source: 'cf_r2' },
    {
      ctx: {
        cragSubscription: {
          async requestArtifactGrant() {
            throw Object.assign(new Error('crag_purchase_required'), { code: 'crag_purchase_required', status: 403 })
          },
        },
      },
    },
  )
  assert.equal(unpurchased.status, 403)
  assert.equal(unpurchased.body.error.code, 'crag_purchase_required')

  // Subscribed host hits CF R2 catalog with verified CRAGD1 Ed25519 grant and returns 404 when tag absent
  const { publicKey, privateKey } = crypto.generateKeyPairSync('ed25519')
  const pubPem = publicKey.export({ type: 'spki', format: 'pem' }).toString()
  const pubRaw = Buffer.from(publicKey.export({ format: 'jwk' }).x, 'base64url')
  const issuerId = crypto.createHash('sha256').update(pubRaw).digest('hex')
  const pemSha = crypto.createHash('sha256').update(pubPem).digest('hex')
  fs.mkdirSync(path.join(root, 'deploy'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'deploy/payload.json'),
    JSON.stringify({
      crag_authorization: {
        family: 'crag',
        product: 'crag-v2',
        issuer_public_key_id: issuerId,
        issuer_public_key_pem: pubPem,
        payload_key_id: 'a'.repeat(64),
      },
      files: [{ path: 'share/crag/kernels/v2/amd64/crag-license-public.pem', sha256: pemSha }],
    }),
  )
  const hostId = 'c'.repeat(64)
  const now = Math.floor(Date.now() / 1000)
  const claims = {
    v: 1,
    product: 'crag',
    arch: 'linux-amd64',
    host_id: hostId,
    jti: 'crag-r2-test-1',
    iat: now,
    exp: now + 300,
    channels: ['stable'],
  }
  const raw = Buffer.from(JSON.stringify(claims))
  const sig = crypto.sign(null, Buffer.concat([Buffer.from('CRAGD1\0'), raw]), privateKey)
  const grant = `CRAGD1.${raw.toString('base64url')}.${sig.toString('base64url')}`
  const fetched = []
  const missingR2 = await route(
    root,
    'POST',
    '/pull',
    { kernel: 'crag', source: 'cf_r2', tag: 'payload-2026.12.06-crag-6.9.9' },
    {
      ctx: {
        cragSubscription: {
          async requestArtifactGrant() {
            return {
              grant,
              broker_url: 'https://dl.vm2api.org',
              product: 'crag',
              arch: 'linux-amd64',
              jti: claims.jti,
              issued_at: claims.iat,
              expires_at: claims.exp,
            }
          },
        },
        fetchImpl: async (url, init) => {
          fetched.push({ url: String(url), auth: init?.headers?.Authorization })
          return Response.json({
            ok: true,
            product: 'crag',
            arch: 'linux-amd64',
            releases: [
              {
                tag: 'payload-2026.12.06-crag-6.0.3',
                version: '6.0.3',
                channel: 'stable',
                assets: {
                  'crag-v2-licensed-amd64.tar.gz': { size: 166622910, sha256: '6'.repeat(64) },
                  'manifest.json': { size: 3280, sha256: '5'.repeat(64) },
                },
              },
            ],
          })
        },
      },
    },
  )
  assert.equal(missingR2.status, 404)
  assert.equal(missingR2.body.error.code, 'crag_r2_release_not_found')
  assert.equal(fetched.length, 1)
  assert.equal(fetched[0].url, 'https://dl.vm2api.org/v1/catalog?product=crag&arch=linux-amd64')
  assert.equal(fetched[0].auth, `Bearer ${grant}`)
})

test('wrap-cli/sync refreshes vm.kernel_installation metadata when syncing a CRAG slot to 6.0.6/2.1.337', async (t) => {
  const { root } = fixture(t)
  const arch = process.arch === 'arm64' ? 'arm64' : 'amd64'
  // Replace factory package with 6.0.6 / 2.1.337 and pin it in deploy/payload.json.
  fs.rmSync(path.join(root, 'share/crag/kernels/v2', arch), { recursive: true, force: true })
  const pkg606 = seedEncryptedPackage(root, {
    arch,
    revision: '6.0.6',
    softwareVersion: '6.0.6',
    claudeVersion: '2.1.337',
  })
  const manifestSha = crypto
    .createHash('sha256')
    .update(fs.readFileSync(path.join(pkg606, 'manifest.json')))
    .digest('hex')
  fs.mkdirSync(path.join(root, 'deploy'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'deploy/payload.json'),
    JSON.stringify({
      crag_release: 'payload-2026.12.07-crag-6.0.6',
      files: [{ path: `share/crag/kernels/v2/${arch}/manifest.json`, sha256: manifestSha }],
    }),
  )
  const vmPath = path.join(root, 'vms', 'vm-13.json')
  fs.writeFileSync(
    vmPath,
    JSON.stringify({
      id: 'vm-13',
      status: 'stopped',
      dataplane: 'crag',
      crag_kernel_version: 'v2',
      runtime: { arch },
      kernel_installation: {
        kernel: 'crag',
        version: '6.0.5',
        payload_tag: 'payload-2026.12.06-crag-6.0.5',
        installed_at: '2026-12-06T00:00:00.000Z',
      },
    }),
  )
  fs.mkdirSync(path.join(root, 'vms/vm-13/cli-home/.kin'), { recursive: true })

  const response = {}
  const handle = createPanelHandler({
    cfg: { paths: { project: root } },
    routingConfig: {},
    requireAuth(req) {
      req.panelUser = 'fixture'
      req.panelRole = 'admin'
      req.panelUserId = 'owner-a'
      return true
    },
    json(_res, status, payload) {
      response.status = status
      response.body = payload
      return true
    },
    readBody: async () => ({ ids: ['vm-13'], restart: true }),
  })
  await handle({ method: 'POST' }, {}, new URL('http://localhost/api/panel/wrap-cli/sync'))
  assert.equal(response.status, 200, JSON.stringify(response.body))
  const updated = getVm(root, 'vm-13')
  assert.equal(updated.kernel_installation?.kernel, 'crag')
  assert.equal(updated.kernel_installation?.version, '6.0.6')
  assert.equal(updated.kernel_installation?.payload_tag, 'payload-2026.12.07-crag-6.0.6')
})

test('POST /api/panel/artifacts/package builds verified craggemini tar.gz with install.sh and fails closed on tampering', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-gemini-pkg-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const { publicKey, privateKey } = crypto.generateKeyPairSync('ed25519')
  const publicKeyPem = publicKey.export({ type: 'spki', format: 'pem' }).toString()
  const rawPub = Buffer.from(publicKey.export({ format: 'jwk' }).x, 'base64url')
  const issuerPublicKeyId = crypto.createHash('sha256').update(rawPub).digest('hex')
  const pemSha = crypto.createHash('sha256').update(publicKeyPem).digest('hex')
  fs.mkdirSync(path.join(root, 'deploy'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'deploy/payload.json'),
    JSON.stringify({
      geminiPublicKeyPin: {
        issuer_public_key_id: issuerPublicKeyId,
        issuer_public_key_pem: publicKeyPem,
        'crag-license-public.pem': { sha256: pemSha },
      },
    }),
  )

  const tag = 'payload-2026.12.06-gemini-0.6.13'
  const files = {
    craggemini: Buffer.from('#!/bin/sh\necho craggemini-0.6.13\n'),
    'craggemini.payload.enc': Buffer.from('ENCRYPTED-PAYLOAD-BYTES-0613'),
    'libagy_bridge.so': Buffer.from('ELF-BRIDGE-BYTES'),
    'crag-license-public.pem': Buffer.from(publicKeyPem),
  }
  const sha = (buf) => crypto.createHash('sha256').update(buf).digest('hex')
  files['manifest.json'] = Buffer.from(
    JSON.stringify({
      version: '0.6.13',
      sha256: {
        craggemini: sha(files.craggemini),
        'craggemini.payload.enc': sha(files['craggemini.payload.enc']),
        'libagy_bridge.so': sha(files['libagy_bridge.so']),
      },
    }),
  )

  const now = Math.floor(Date.now() / 1000)
  const claims = {
    v: 1,
    product: 'craggemini',
    arch: 'linux-amd64',
    host_id: 'a'.repeat(64),
    jti: '11111111-1111-4111-8111-111111111111',
    iat: now,
    exp: now + 600,
    channels: ['stable'],
  }
  const claimsBytes = Buffer.from(JSON.stringify(claims))
  const sig = crypto.sign(null, Buffer.concat([Buffer.from('CRAGD1\0'), claimsBytes]), privateKey)
  const grant = `CRAGD1.${claimsBytes.toString('base64url')}.${sig.toString('base64url')}`

  let tamperPayload = false
  const handler = createArtifactDownloadHandler({
    projectRoot: root,
    publicBaseUrl: 'https://panel.example.test',
    subscriptions: {
      craggemini: {
        async requestArtifactGrant() {
          return {
            grant,
            broker_url: 'https://dl.vm2api.org',
            product: 'craggemini',
            arch: 'linux-amd64',
            jti: claims.jti,
            issued_at: claims.iat,
            expires_at: claims.exp,
          }
        },
      },
    },
    json(res, status, body) {
      res.status = status
      res.body = body
      return true
    },
    readBody: async (req) => req.body,
    fetchImpl: async (url) => {
      const name = decodeURIComponent(String(url).split('/').at(-1))
      const buf = name === 'craggemini.payload.enc' && tamperPayload ? Buffer.from('TAMPERED') : files[name]
      if (!buf) return new Response('missing', { status: 404 })
      return new Response(buf, { status: 200, headers: { 'content-length': String(buf.length) } })
    },
  })

  const makeRes = () => ({
    headers: {},
    setHeader(k, v) {
      this.headers[k.toLowerCase()] = v
    },
    writeHead(status, headers) {
      this.status = status
      for (const [k, v] of Object.entries(headers || {})) this.headers[k.toLowerCase()] = v
    },
    end(buf) {
      this.raw = buf
    },
  })

  // 1. Cross-origin POST rejected with 403 artifact_origin_required.
  const crossOriginRes = makeRes()
  await handler(
    {
      method: 'POST',
      headers: { host: 'panel.example.test', origin: 'https://evil.example.test', 'sec-fetch-site': 'cross-site' },
      body: { product: 'craggemini', tag },
    },
    crossOriginRes,
    '/api/panel/artifacts/package',
  )
  assert.equal(crossOriginRes.status, 403)
  assert.equal(crossOriginRes.body.error.code, 'artifact_origin_required')

  // 2. Valid same-origin POST returns a real gzipped ustar tar containing all 5 files + install.sh.
  const okRes = makeRes()
  await handler(
    {
      method: 'POST',
      headers: { host: 'panel.example.test', origin: 'https://panel.example.test', 'sec-fetch-site': 'same-origin' },
      body: { product: 'craggemini', tag },
    },
    okRes,
    '/api/panel/artifacts/package',
  )
  assert.equal(okRes.status, 200)
  assert.equal(okRes.headers['content-type'], 'application/gzip')
  assert.equal(okRes.headers['content-disposition'], 'attachment; filename="craggemini-0.6.13-linux-amd64.tar.gz"')
  assert.equal(okRes.headers['x-artifact-version'], '0.6.13')
  const tar = zlib.gunzipSync(okRes.raw)
  const members = new Map()
  for (let offset = 0; offset + 512 <= tar.length; ) {
    const header = tar.subarray(offset, offset + 512)
    if (header.every((b) => b === 0)) break
    const name = header.subarray(0, 100).toString('utf8').replace(/\0.*$/, '')
    const size = Number.parseInt(header.subarray(124, 136).toString('ascii').replace(/\0.*$/, '').trim(), 8)
    offset += 512
    members.set(name, tar.subarray(offset, offset + size))
    offset += Math.ceil(size / 512) * 512
  }
  for (const name of [
    'craggemini-0.6.13-linux-amd64/craggemini',
    'craggemini-0.6.13-linux-amd64/craggemini.payload.enc',
    'craggemini-0.6.13-linux-amd64/libagy_bridge.so',
    'craggemini-0.6.13-linux-amd64/crag-license-public.pem',
    'craggemini-0.6.13-linux-amd64/manifest.json',
    'craggemini-0.6.13-linux-amd64/install.sh',
  ]) {
    assert.ok(members.has(name), `missing tar member ${name}`)
  }
  assert.deepEqual(members.get('craggemini-0.6.13-linux-amd64/craggemini'), files.craggemini)
  assert.match(members.get('craggemini-0.6.13-linux-amd64/install.sh').toString('utf8'), /share\/gemini\/current/)

  // 3. Tampered file fails closed with 502 artifact_integrity_failed.
  tamperPayload = true
  const tamperedRes = makeRes()
  await handler(
    {
      method: 'POST',
      headers: { host: 'panel.example.test', origin: 'https://panel.example.test', 'sec-fetch-site': 'same-origin' },
      body: { product: 'craggemini', tag },
    },
    tamperedRes,
    '/api/panel/artifacts/package',
  )
  assert.equal(tamperedRes.status, 502)
  assert.equal(tamperedRes.body.error.code, 'artifact_integrity_failed')
})
