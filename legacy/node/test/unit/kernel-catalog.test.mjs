import test, { after, before } from 'node:test'
import assert from 'node:assert/strict'
import { createHash, sign } from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { gzipSync } from 'node:zlib'
import {
  CRAG_PINNED_RELEASES,
  describeKernelCatalog,
  listKernelReleases,
  pullKernelRelease,
  reserveKernelInstallCache,
  selectKernelRelease,
} from '../../src/lib/admin/kernel-catalog.mjs'
import { CRAG_V2_RELEASE_ASSET, downloadReleaseKernel } from '../../src/lib/admin/release-kernel.mjs'
import {
  cragV2Arch,
  cragV2PackageRoot,
  describeCcNodePayload,
  describeKernelPayload,
  describeWrapSample,
  materializeCragV2,
  materializeWrapCli,
  wrapCliTemplateDir,
} from '../../src/lib/vm/wrap-cli-runtime.mjs'
import { fixtureAuthority, seedEncryptedPackage } from '../../../../test/fixtures/crag-license.mjs'
import { runFetchPayload } from '../../../../scripts/fetch-payload.mjs'
import { updateCrag } from '../../../scripts/update-crag.mjs'

const envNames = ['KIN_CRAG_V2_ROOT', 'KIN_WRAP_CLI_ROOT', 'KIN_KERNEL_BIN']
const env = Object.fromEntries(envNames.map((name) => [name, process.env[name]]))
before(() => {
  for (const name of envNames) delete process.env[name]
})
after(() => {
  for (const name of envNames) {
    if (env[name] == null) delete process.env[name]
    else process.env[name] = env[name]
  }
})
function writable(root) {
  if (!fs.existsSync(root)) return
  fs.chmodSync(root, 0o755)
  for (const entry of fs.readdirSync(root, { withFileTypes: true }))
    if (entry.isDirectory()) writable(path.join(root, entry.name))
}
function fixture(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kernel-catalog-'))
  t.after(() => {
    writable(root)
    fs.rmSync(root, { recursive: true, force: true })
  })
  return root
}
function elf(revision = '') {
  const data = Buffer.alloc(96 + revision.length)
  data.set([0x7f, 0x45, 0x4c, 0x46, 2, 1, 1])
  data.writeUInt16LE(3, 16)
  data.writeUInt16LE(62, 18)
  data.write(revision, 96)
  return data
}

test('kernel cache reservations release only their own token, including late duplicate release', async (t) => {
  const root = fixture(t)
  const releaseFirst = reserveKernelInstallCache(root, 'cli-node')
  const releaseSecond = reserveKernelInstallCache(root, 'cli-node')
  const pull = () =>
    pullKernelRelease(
      root,
      { kernel: 'cli-node' },
      transport({ 'kin-kernel': elf('kernel'), 'cli-node': elf('cli') }, { tag: 'v1.2.4' }),
    )
  releaseFirst()
  releaseFirst()
  assert.equal((await pull()).code, 'kernel_pull_busy')
  releaseSecond()
  assert.notEqual((await pull()).code, 'kernel_pull_busy')
  const releaseNext = reserveKernelInstallCache(root, 'cli-node')
  releaseSecond()
  assert.equal((await pull()).code, 'kernel_pull_busy')
  releaseNext()
  assert.notEqual((await pull()).code, 'kernel_pull_busy')
})
function transport(files, { tag = 'v1.2.3', size, redirect, digest } = {}) {
  const seen = []
  const entries = Object.entries(files)
  const fetchImpl = async (url, options) => {
    seen.push(String(url))
    assert.equal(options.redirect, 'manual')
    const endpoint = new URL(url).pathname
    if (!endpoint.includes('/assets/')) {
      const assets = entries.map(([name, body], index) => ({
        name,
        size: size ?? body.length,
        ...(digest && { digest }),
        url: `https://api.github.com/repos/dofastted/vm2api/releases/assets/${index + 1}`,
      }))
      return Response.json(
        endpoint.endsWith('/releases')
          ? [{ tag_name: `payload-2026.11.15-crag-${tag.slice(1)}`, draft: false, assets }]
          : { tag_name: tag, assets },
      )
    }
    const index = Number(String(url).split('/').at(-1)) - 1
    assert.ok(entries[index], `unexpected asset request ${url}`)
    if (redirect) return new Response(null, { status: 302, headers: { location: redirect } })
    return new Response(entries[index][1])
  }
  return { fetchImpl, seen }
}
function cragTransport(root, files, { tag = 'v1.2.3', digest } = {}) {
  const seen = []
  const { privateKey, publicKey, payloadKey } = fixtureAuthority(root)
  const hash = (data) => createHash('sha256').update(data).digest('hex')
  const pem = publicKey.export({ type: 'spki', format: 'pem' })
  const descriptor = path.join(root, 'deploy/payload.json')
  const doc = fs.existsSync(descriptor) ? JSON.parse(fs.readFileSync(descriptor)) : {}
  // Pin the grant signing key independently so corrupt factory pins still exercise the installer.
  doc.cragDefaultLinuxAmd64 = doc.cragDefaultLinuxArm64 = { issuer_public_key_sha256: hash(pem) }
  doc.crag_authorization = {
    family: 'crag', product: 'crag-v2', payload_key_id: hash(payloadKey),
    issuer_public_key_id: hash(Buffer.from(publicKey.export({ format: 'jwk' }).x, 'base64url')),
    issuer_public_key_pem: pem,
  }
  fs.mkdirSync(path.dirname(descriptor), { recursive: true })
  fs.writeFileSync(descriptor, JSON.stringify(doc))
  const broker = 'https://dl.vm2api.org'
  let grant
  const cragSubscription = {
    async requestArtifactGrant({ arch }) {
      const iat = Math.floor(Date.now() / 1000)
      const claims = { v: 1, product: 'crag', arch, host_id: '1'.repeat(64), jti: 'catalog-test', iat, exp: iat + 300, channels: ['stable'] }
      const bytes = Buffer.from(JSON.stringify(claims))
      const signature = sign(null, Buffer.concat([Buffer.from('CRAGD1\0'), bytes]), privateKey)
      grant = `CRAGD1.${bytes.toString('base64url')}.${signature.toString('base64url')}`
      return { product: 'crag', arch, grant, broker_url: broker, jti: claims.jti, issued_at: iat, expires_at: claims.exp }
    },
  }
  const fetchImpl = async (url, options) => {
    seen.push(url)
    assert.equal(options.redirect, 'error')
    assert.equal(options.headers.Authorization, `Bearer ${grant}`)
    assert.equal(new URL(url).origin, broker)
    if (url.startsWith(`${broker}/v1/catalog?product=crag&arch=linux-`)) {
      const assets = Object.fromEntries(Object.entries(files).map(([name, bytes]) => [name, {
        size: bytes.length, sha256: digest === undefined ? hash(bytes) : digest?.slice(7),
      }]))
      return Response.json({ ok: true, releases: [{ tag: `payload-2026.11.15-crag-${tag.slice(1)}`, assets }] })
    }
    const asset = path.basename(url)
    assert.equal(url, `${broker}/v1/download/crag/linux-${asset.includes('arm64') ? 'arm64' : 'amd64'}/payload-2026.11.15-crag-${tag.slice(1)}/${asset}`)
    return new Response(files[asset])
  }
  return { cragSubscription, fetchImpl, seen }
}
function tarRecord(name, body = Buffer.alloc(0), { type = '0', link = '', size = body.length, mode = 0o644 } = {}) {
  const header = Buffer.alloc(512)
  header.write(name, 0, 100)
  const octal = (offset, count, value) => header.write(value.toString(8).padStart(count - 1, '0') + '\0', offset, count)
  octal(100, 8, mode)
  octal(108, 8, 0)
  octal(116, 8, 0)
  octal(124, 12, size)
  octal(136, 12, 0)
  header.fill(32, 148, 156)
  header.write(type, 156, 1)
  header.write(link, 157, 100)
  header.write('ustar\0', 257, 6)
  header.write('00', 263, 2)
  const sum = header.reduce((total, value) => total + value, 0)
  header.write(sum.toString(8).padStart(6, '0') + '\0 ', 148, 8)
  return Buffer.concat([header, body, Buffer.alloc((512 - (body.length % 512)) % 512)])
}
function archive(root, mutate = (rows) => rows) {
  const rows = []
  function visit(dir, prefix = '') {
    for (const name of fs.readdirSync(dir).sort()) {
      const abs = path.join(dir, name)
      const rel = prefix ? `${prefix}/${name}` : name
      if (fs.statSync(abs).isDirectory()) visit(abs, rel)
      else rows.push({ name: rel, body: fs.readFileSync(abs), mode: fs.statSync(abs).mode & 0o777 })
    }
  }
  visit(root)
  return gzipSync(
    Buffer.concat([
      ...mutate(rows).map(({ name, body, ...options }) => tarRecord(name, body, options)),
      Buffer.alloc(1024),
    ]),
  )
}
function snapshot(root) {
  const rows = {}
  function visit(dir, prefix = '') {
    for (const name of fs.readdirSync(dir).sort()) {
      const abs = path.join(dir, name)
      const rel = `${prefix}/${name}`
      const st = fs.statSync(abs)
      rows[rel] = st.isDirectory()
        ? { mode: st.mode }
        : { mode: st.mode, data: fs.readFileSync(abs).toString('base64') }
      if (st.isDirectory()) visit(abs, rel)
    }
  }
  visit(root)
  return rows
}

function issuerPin(packageRoot) {
  return {
    path: `share/crag/kernels/v2/${cragV2Arch()}/crag-license-public.pem`,
    sha256: createHash('sha256')
      .update(fs.readFileSync(path.join(packageRoot, 'crag-license-public.pem')))
      .digest('hex'),
  }
}

function writeIssuerPins(root, files) {
  fs.mkdirSync(path.join(root, 'deploy'), { recursive: true })
  fs.writeFileSync(path.join(root, 'deploy/payload.json'), JSON.stringify({ crag_release: 'v1.2.3', files }))
}

test('payload.json CRAG pin and the catalog recommended entry agree on tag, tarball and manifest digests', () => {
  // A mistyped size or sha256 here only surfaces when an operator pulls the kernel in production.
  const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../../..')
  const payload = JSON.parse(fs.readFileSync(path.join(root, 'deploy/payload.json'), 'utf8'))
  const pin = CRAG_PINNED_RELEASES.find((entry) => entry.tag === payload.crag_release)
  assert.ok(pin, `catalog has no entry for ${payload.crag_release}`)
  const tarball = payload.files.find((file) => file.asset === 'crag-v2-licensed-amd64.tar.gz')
  const manifest = payload.files.find((file) => file.path === 'share/crag/kernels/v2/amd64/manifest.json')
  assert.equal(pin.size, tarball.size)
  assert.equal(pin.sha256, tarball.sha256)
  assert.equal(pin.manifestSha256, manifest.sha256)
  // Exactly the pinned release is recommended; older entries must say they are historical.
  assert.deepEqual(
    CRAG_PINNED_RELEASES.filter((entry) => /推荐/.test(entry.label || '') && !/历史/.test(entry.label)).map(
      (entry) => entry.tag,
    ),
    [payload.crag_release],
  )
})

test('payload.json versioned CRAG assets are named after the pinned release version', () => {
  // The loader, encrypted payload and manifest are the only assets whose release names embed the version;
  // forgetting to rename one while bumping the pin points fetch-payload at the previous release's file.
  const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../../..')
  const payload = JSON.parse(fs.readFileSync(path.join(root, 'deploy/payload.json'), 'utf8'))
  const version = /^payload-\d{4}\.\d{2}\.\d{2}-crag-(\d+\.\d+\.\d+)$/.exec(payload.crag_release)?.[1]
  assert.ok(version, `unexpected crag_release tag ${payload.crag_release}`)
  const assetFor = (file) => payload.files.find((entry) => entry.path === `share/crag/kernels/v2/amd64/${file}`)?.asset
  assert.equal(assetFor('crag-v2'), `crag-v2-amd64-v${version}-crag-v2`)
  assert.equal(assetFor('crag-v2.payload.enc'), `crag-v2-amd64-v${version}-crag-v2.payload.enc`)
  assert.equal(assetFor('manifest.json'), `crag-v2-amd64-v${version}-manifest.json`)
})

test('catalog exposes exactly two products with honest versions and no paths or license initialization', (t) => {
  const root = fixture(t)
  const pkg = seedEncryptedPackage(root)
  const template = path.join(root, 'share/wrap-cli')
  fs.mkdirSync(template, { recursive: true })
  fs.writeFileSync(path.join(template, 'kin-kernel.bin'), elf(), { mode: 0o755 })
  fs.writeFileSync(path.join(template, 'cli-node'), elf(), { mode: 0o755 })
  const rows = describeKernelCatalog(root)
  assert.deepEqual(
    rows.map((row) => [row.id, row.paid, row.ready, row.version]),
    [
      ['cli-node', false, true, null],
      ['crag', true, true, 'v2'],
    ],
  )
  assert.equal(rows[0].updated_at, null)
  assert.equal(JSON.stringify(rows).includes(root), false)
  assert.equal(JSON.stringify(rows).includes('public_key'), false)
  assert.equal(fs.existsSync(path.join(root, 'vms')), false)
  fs.appendFileSync(path.join(pkg, 'crag-v2.payload.enc'), 'tampered')
  assert.equal(describeKernelCatalog(root)[1].ready, false)
})

test('CLI pull downloads only the free pair, installs both, and preserves legacy factory assets', async (t) => {
  const root = fixture(t)
  const factory = path.join(root, 'share/wrap-cli')
  fs.mkdirSync(factory, { recursive: true })
  fs.writeFileSync(path.join(factory, 'cc-node'), 'legacy-cc', { mode: 0o755 })
  fs.mkdirSync(path.join(factory, 'glibc239'))
  fs.writeFileSync(path.join(factory, 'glibc239/libc.so.6'), 'existing-runtime')
  const kernel = elf('new-kernel'),
    cli = elf('new-cli')
  const http = transport({ 'kin-kernel': kernel, 'cli-node': cli })
  const result = await pullKernelRelease(root, { kernel: 'cli-node' }, http)
  assert.equal(result.ok, true, result.error)
  assert.equal(http.seen.length, 3)
  assert.equal(result.kernel.version, '1.2.3')
  assert.equal(describeKernelCatalog(root)[0].version, '1.2.3')
  assert.notEqual(wrapCliTemplateDir(root), factory)
  assert.equal(fs.readFileSync(describeCcNodePayload(root).path, 'utf8'), 'legacy-cc')
  const materialized = materializeWrapCli(root, { id: 'vm-fixture', dataplane: 'wrap' })
  assert.equal(materialized.ok, true, materialized.error)
  assert.deepEqual(fs.readFileSync(path.join(materialized.dest, 'kin-kernel.bin')), kernel)
  assert.deepEqual(fs.readFileSync(path.join(materialized.dest, 'cli-node')), cli)
  assert.equal(fs.readFileSync(path.join(materialized.dest, 'glibc239/libc.so.6'), 'utf8'), 'existing-runtime')
  assert.equal(fs.readFileSync(path.join(factory, 'cc-node'), 'utf8'), 'legacy-cc')
})

test('CLI installation needs no unrelated cc-node even in an empty project', async (t) => {
  const root = fixture(t)
  const pulled = await pullKernelRelease(
    root,
    { kernel: 'cli-node' },
    transport({ 'kin-kernel': elf(), 'cli-node': elf() }),
  )
  assert.equal(pulled.ok, true)
  const installed = materializeWrapCli(root, { id: 'vm-free' })
  assert.equal(installed.ok, true, installed.error)
  assert.equal(fs.existsSync(path.join(installed.dest, 'cc-node')), false)
})

for (const [label, files, options, code] of [
  ['invalid second executable', { 'kin-kernel': elf(), 'cli-node': Buffer.from('not ELF') }, {}, 'kernel_not_elf'],
  ['oversized asset', { 'kin-kernel': elf(), 'cli-node': elf() }, { size: 600 * 1024 * 1024 }, 'kernel_too_large'],
  [
    'unsafe redirect',
    { 'kin-kernel': elf(), 'cli-node': elf() },
    { redirect: 'http://127.0.0.1/private' },
    'kernel_redirect_blocked',
  ],
  ['incomplete pair', { 'kin-kernel': elf() }, {}, 'cli_node_asset_missing'],
])
  test(`CLI ${label} preserves the complete prior selected pair`, async (t) => {
    const root = fixture(t)
    assert.equal(
      (
        await pullKernelRelease(
          root,
          { kernel: 'cli-node' },
          transport({ 'kin-kernel': elf('old'), 'cli-node': elf('old') }),
        )
      ).ok,
      true,
    )
    const previous = wrapCliTemplateDir(root)
    const bytes = snapshot(previous)
    const result = await pullKernelRelease(root, { kernel: 'cli-node' }, transport(files, options))
    assert.equal(result.ok, false)
    assert.equal(result.code, code)
    assert.equal(wrapCliTemplateDir(root), previous)
    assert.deepEqual(snapshot(previous), bytes)
    assert.equal(describeKernelCatalog(root)[0].ready, true)
  })

test('native pull atomically selects an immutable sibling without touching the read-only factory', {
  skip: cragV2Arch() !== 'amd64',
}, async (t) => {
  const root = fixture(t)
  const factory = seedEncryptedPackage(root, { revision: 'new' })
  const bytes = archive(factory)
  seedEncryptedPackage(root, { revision: 'factory' })
  writable(factory)
  for (const name of fs.readdirSync(factory)) {
    const file = path.join(factory, name)
    if (fs.statSync(file).isFile()) fs.chmodSync(file, fs.statSync(file).mode & 0o111 ? 0o555 : 0o444)
  }
  fs.chmodSync(factory, 0o555)
  const before = snapshot(factory)
  const result = await pullKernelRelease(root, { kernel: 'crag' }, cragTransport(root, { [CRAG_V2_RELEASE_ASSET]: bytes }))
  assert.equal(result.ok, true, result.error)
  const selected = cragV2PackageRoot(root)
  assert.notEqual(selected, factory)
  assert.equal(path.dirname(selected), path.join(path.dirname(factory), 'packages'))
  assert.deepEqual(snapshot(factory), before)
  assert.equal(fs.statSync(selected).mode & 0o222, 0)
  assert.equal(describeKernelCatalog(root)[1].version, '1.2.3')
  assert.equal(describeKernelCatalog(root)[1].ready, true)
})

test('native pull can restore a missing factory only with the shipped issuer pin', {
  skip: cragV2Arch() !== 'amd64',
}, async (t) => {
  const root = fixture(t)
  const supplier = seedEncryptedPackage(fixture(t), { authority: fixtureAuthority(root) })
  const attacker = seedEncryptedPackage(fixture(t))
  const note = '官方发行解包说明\n'
  const manifestPath = path.join(supplier, 'manifest.json')
  const manifest = JSON.parse(fs.readFileSync(manifestPath, 'utf8'))
  manifest.sha256['unpack-note.md'] = createHash('sha256').update(note).digest('hex')
  fs.writeFileSync(manifestPath, JSON.stringify(manifest))
  fs.writeFileSync(path.join(supplier, 'unpack-note.md'), note)
  const pull = (pkg) =>
    pullKernelRelease(root, { kernel: 'crag' }, cragTransport(root, { [CRAG_V2_RELEASE_ASSET]: archive(pkg) }))
  assert.equal((await pull(supplier)).code, 'crag_v2_authority_missing')
  const issuer = 'crag-license-public.pem'
  const sha256 = createHash('sha256')
    .update(fs.readFileSync(path.join(supplier, issuer)))
    .digest('hex')
  fs.mkdirSync(path.join(root, 'deploy'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'deploy/payload.json'),
    JSON.stringify({
      crag_release: 'v1.2.3',
      files: [{ path: `share/crag/kernels/v2/amd64/${issuer}`, sha256 }],
    }),
  )
  assert.equal((await pull(attacker)).code, 'crag_v2_authority_mismatch')
  assert.equal(cragV2PackageRoot(root), '')
  const result = await pull(supplier)
  assert.equal(result.ok, true, result.error)
  assert.equal(describeKernelCatalog(root)[1].version, '1.2.3')
  const selected = cragV2PackageRoot(root)
  assert.equal(fs.readFileSync(path.join(selected, 'unpack-note.md'), 'utf8'), note)
  assert.equal((await pull(attacker)).code, 'crag_v2_authority_mismatch')
  fs.appendFileSync(path.join(supplier, 'unpack-note.md'), 'tampered')
  assert.equal((await pull(supplier)).code, 'crag_v2_hash_mismatch')
  assert.equal(cragV2PackageRoot(root), selected)
})

for (const [label, pins, expectedCode] of [
  ['duplicate issuer paths', (pin) => [pin, pin], 'crag_v2_authority_missing'],
  [
    'a different architecture only',
    (pin) => [{ ...pin, path: pin.path.replace('/amd64/', '/arm64/') }],
    'crag_v2_authority_missing',
  ],
  ['a malformed digest', (pin) => [{ ...pin, sha256: 'not-a-sha256' }], 'crag_v2_authority_missing'],
  ['an incorrect digest', (pin) => [{ ...pin, sha256: '0'.repeat(64) }], 'crag_v2_authority_mismatch'],
]) {
  test(`native first pull rejects ${label} without publishing a package`, {
    skip: cragV2Arch() !== 'amd64',
  }, async (t) => {
    const root = fixture(t)
    const supplier = seedEncryptedPackage(fixture(t), { authority: fixtureAuthority(root) })
    writeIssuerPins(root, pins(issuerPin(supplier)))
    const http = cragTransport(root, { [CRAG_V2_RELEASE_ASSET]: archive(supplier) })
    const before = snapshot(path.join(root, 'deploy'))
    const result = await pullKernelRelease(root, { kernel: 'crag' }, http)
    assert.equal(result.ok, false)
    assert.equal(result.code, expectedCode)
    assert.equal(cragV2PackageRoot(root), '')
    assert.equal(fs.existsSync(path.join(root, 'share/crag/kernels/v2/current-amd64.json')), false)
    assert.deepEqual(snapshot(path.join(root, 'deploy')), before)
    if (expectedCode === 'crag_v2_authority_missing') {
      assert.equal(
        http.seen.some((url) => url.includes('/v1/download/')),
        false,
      )
    }
  })
}

test('native pull keeps a valid factory issuer authoritative over a conflicting shipped pin', {
  skip: cragV2Arch() !== 'amd64',
}, async (t) => {
  const root = fixture(t)
  const factory = seedEncryptedPackage(root, { revision: 'new' })
  const trustedBytes = archive(factory)
  seedEncryptedPackage(root, { revision: 'factory' })
  const attacker = seedEncryptedPackage(fixture(t))
  writeIssuerPins(root, [issuerPin(attacker)])
  const before = snapshot(factory)

  const rejected = await pullKernelRelease(
    root,
    { kernel: 'crag' },
    cragTransport(root, { [CRAG_V2_RELEASE_ASSET]: archive(attacker) }),
  )
  assert.equal(rejected.code, 'crag_v2_authority_mismatch')
  assert.equal(cragV2PackageRoot(root), factory)
  assert.deepEqual(snapshot(factory), before)

  const accepted = await pullKernelRelease(
    root,
    { kernel: 'crag' },
    cragTransport(root, { [CRAG_V2_RELEASE_ASSET]: trustedBytes }),
  )
  assert.equal(accepted.ok, true, accepted.error)
  assert.notEqual(cragV2PackageRoot(root), factory)
  assert.equal(describeKernelCatalog(root)[1].ready, true)
  assert.deepEqual(snapshot(factory), before)
})

test('native pull restores a damaged factory using its shipped issuer pin without rewriting the factory', {
  skip: cragV2Arch() !== 'amd64',
}, async (t) => {
  const root = fixture(t)
  const factory = seedEncryptedPackage(root)
  const bytes = archive(factory)
  writeIssuerPins(root, [issuerPin(factory)])
  fs.appendFileSync(path.join(factory, 'crag-v2.payload.enc'), 'damaged')
  const before = snapshot(factory)
  assert.equal(describeKernelCatalog(root)[1].ready, false)

  const result = await pullKernelRelease(root, { kernel: 'crag' }, cragTransport(root, { [CRAG_V2_RELEASE_ASSET]: bytes }))
  assert.equal(result.ok, true, result.error)
  assert.notEqual(cragV2PackageRoot(root), factory)
  assert.equal(describeKernelCatalog(root)[1].ready, true)
  assert.deepEqual(snapshot(factory), before)
})

test('a future CRAG download cannot switch the standard payload key under the same issuer', {
  skip: cragV2Arch() !== 'amd64',
}, async (t) => {
  const root = fixture(t)
  const factory = seedEncryptedPackage(root)
  const manifest = JSON.parse(fs.readFileSync(path.join(factory, 'manifest.json'), 'utf8'))
  const bytes = archive(factory)
  fs.mkdirSync(path.join(root, 'deploy'))
  const identity = {
    family: manifest.family,
    product: manifest.authorization.product,
    issuer_public_key_id: manifest.authorization.public_key_id,
    payload_key_id: manifest.payload.key_id,
  }
  fs.writeFileSync(path.join(root, 'deploy/payload.json'), JSON.stringify({ crag_authorization: identity }))
  const pull = (archiveBytes, digest = `sha256:${createHash('sha256').update(archiveBytes).digest('hex')}`) =>
    pullKernelRelease(root, { kernel: 'crag' }, cragTransport(root, { [CRAG_V2_RELEASE_ASSET]: archiveBytes }, { digest }))
  assert.equal((await pull(bytes, null)).code, 'crag_r2_release_not_found')
  assert.equal((await pull(bytes, `sha256:${'0'.repeat(64)}`)).code, 'crag_v2_digest_mismatch')
  assert.equal((await pull(bytes)).ok, true)
  const selected = cragV2PackageRoot(root)
  const other = seedEncryptedPackage(root, { payloadKey: Buffer.alloc(32, 1) })
  assert.equal((await pull(archive(other))).code, 'crag_v2_identity_mismatch')
  assert.equal(cragV2PackageRoot(root), selected)
})

test('native pull reports a body timeout without replacing its package', {
  skip: cragV2Arch() !== 'amd64',
}, async (t) => {
  const root = fixture(t)
  const factory = seedEncryptedPackage(root)
  const http = cragTransport(root, { [CRAG_V2_RELEASE_ASSET]: archive(factory) })
  const result = await pullKernelRelease(
    root,
    { kernel: 'crag' },
    {
      ...http,
      fetchImpl: async (url, options) => {
        if (!url.includes('/v1/download/')) return http.fetchImpl(url, options)
        return new Response(
          new ReadableStream({
            start(controller) {
              controller.error(new DOMException('timed out', 'TimeoutError'))
            },
          }),
        )
      },
    },
  )
  assert.equal(result.code, 'kernel_pull_timeout')
  assert.equal(cragV2PackageRoot(root), factory)
})

for (const [label, tag, standalone, latest, expected] of [
  ['standalone application pin', '', true, false, 'v2.0.0'],
  ['standalone latest', '', true, true, 'v2.0.2'],
  ['standalone explicit version', 'v2.0.1', true, false, 'v2.0.1'],
  ['panel application pin', '', false, false, 'v2.0.0'],
]) {
  test(`native ${label} installs the selected signed release with an older application pin`, {
    skip: cragV2Arch() !== 'amd64',
  }, async (t) => {
    const root = fixture(t)
    const releases = new Map()
    let factory
    for (const version of ['v2.0.2', 'v2.0.1', 'v2.0.0']) {
      factory = seedEncryptedPackage(root, { revision: version })
      releases.set(version, { bytes: archive(factory), manifest: fs.readFileSync(path.join(factory, 'manifest.json')) })
    }
    fs.mkdirSync(path.join(root, 'deploy'))
    fs.writeFileSync(path.join(root, 'deploy/payload.json'), JSON.stringify({ crag_release: 'v2.0.0' }))
    fs.mkdirSync(path.join(root, 'config'), { recursive: true })
    fs.writeFileSync(path.join(root, 'config/routing.json'), '{}')
    fs.mkdirSync(path.join(root, 'vms'))
    const before = snapshot(factory)
    const { cragSubscription } = cragTransport(root, {})
    const fetchImpl = async (url) => {
      const endpoint = new URL(url).pathname
      if (endpoint.startsWith('/v1/download/crag/linux-amd64/')) {
        const version = endpoint.split('-crag-')[1].split('/')[0]
        return new Response(releases.get(`v${version}`).bytes)
      }
      assert.equal(endpoint, '/v1/catalog')
      return Response.json({
        ok: true,
        releases: [...releases].map(([version, { bytes }]) => ({
          tag: `payload-2026.11.15-crag-${version.slice(1)}`,
          assets: { [CRAG_V2_RELEASE_ASSET]: { size: bytes.length, sha256: createHash('sha256').update(bytes).digest('hex') } },
        })),
      })
    }
    const pull = (projectRoot, options) => pullKernelRelease(projectRoot, options, { fetchImpl, cragSubscription })
    const result = standalone
      ? await updateCrag(root, {
          tag,
          latest,
          pull,
          api: () => assert.fail('an empty fleet must not be paused or restarted'),
        })
      : await pull(root, { kernel: 'crag', tag })
    assert.equal(result.ok, true, result.error)
    assert.equal(result.release.tag, expected)
    assert.deepEqual(
      fs.readFileSync(path.join(cragV2PackageRoot(root), 'manifest.json')),
      releases.get(expected).manifest,
    )
    assert.deepEqual(snapshot(factory), before)
    assert.equal(fs.readdirSync(path.join(root, 'vms')).length, 0)
  })
}

const nativeMutations = [
  [
    'path traversal',
    (rows) => [...rows, { name: '../escape', body: Buffer.from('escape') }],
    'crag_v2_archive_invalid',
  ],
  ['absolute path', (rows) => [...rows, { name: '/tmp/escape', body: Buffer.alloc(0) }], 'crag_v2_archive_invalid'],
  [
    'symbolic link',
    (rows) => [...rows, { name: 'link', body: Buffer.alloc(0), type: '2', link: '/tmp' }],
    'crag_v2_archive_invalid',
  ],
  [
    'hard link',
    (rows) => [...rows, { name: 'link', body: Buffer.alloc(0), type: '1', link: 'crag-v2' }],
    'crag_v2_archive_invalid',
  ],
  ['duplicate member', (rows) => [...rows, rows[0]], 'crag_v2_archive_invalid'],
  ['unbounded declared member', (rows) => [{ ...rows[0], size: 600 * 1024 * 1024 }], 'crag_v2_archive_invalid'],
  [
    'ciphertext tamper',
    (rows) =>
      rows.map((row) =>
        row.name === 'crag-v2.payload.enc' ? { ...row, body: Buffer.concat([row.body, Buffer.from('tamper')]) } : row,
      ),
    'crag_v2_hash_mismatch',
  ],
  [
    'signature tamper',
    (rows) =>
      rows.map((row) =>
        row.name === 'manifest.json'
          ? {
              ...row,
              body: Buffer.from(
                JSON.stringify({
                  ...JSON.parse(row.body),
                  payload: { ...JSON.parse(row.body).payload, signature: Buffer.alloc(64).toString('base64url') },
                }),
              ),
            }
          : row,
      ),
    'crag_v2_manifest_invalid',
  ],
]
for (const [label, mutate, code] of nativeMutations)
  test(`native ${label} never replaces the prior package`, { skip: cragV2Arch() !== 'amd64' }, async (t) => {
    const root = fixture(t)
    const factory = seedEncryptedPackage(root)
    const good = archive(factory)
    assert.equal(
      (await pullKernelRelease(root, { kernel: 'crag' }, cragTransport(root, { [CRAG_V2_RELEASE_ASSET]: good }))).ok,
      true,
    )
    const previous = cragV2PackageRoot(root)
    const before = snapshot(previous)
    const bad = archive(factory, mutate)
    const result = await pullKernelRelease(root, { kernel: 'crag' }, cragTransport(root, { [CRAG_V2_RELEASE_ASSET]: bad }))
    assert.equal(result.code, code)
    assert.equal(result.ok, false)
    assert.equal(cragV2PackageRoot(root), previous)
    assert.deepEqual(snapshot(previous), before)
    assert.equal(fs.existsSync(path.join(root, 'share/crag/kernels/v2/packages/escape')), false)
    assert.equal(describeKernelCatalog(root)[1].ready, true)
  })

test('a self-signed replacement authority cannot replace the pinned native issuer', {
  skip: cragV2Arch() !== 'amd64',
}, async (t) => {
  const root = fixture(t),
    attacker = fixture(t)
  const factory = seedEncryptedPackage(root)
  const previous = snapshot(factory)
  const bad = archive(seedEncryptedPackage(attacker))
  const result = await pullKernelRelease(root, { kernel: 'crag' }, cragTransport(root, { [CRAG_V2_RELEASE_ASSET]: bad }))
  assert.equal(result.code, 'crag_v2_authority_mismatch')
  assert.equal(cragV2PackageRoot(root), factory)
  assert.deepEqual(snapshot(factory), previous)
})

test('wrap fetches the optional CRAG ELF only with a verified grant and its own descriptor pin', async (t) => {
  const root = fixture(t)
  const asset = 'kin-kernel-crag'
  const files = { [asset]: elf('licensed') }
  const broker = cragTransport(root, files)
  const github = transport({ 'kin-kernel': elf(), 'cli-node': elf(), [asset]: elf('public') })
  const descriptor = path.join(root, 'deploy/payload.json')
  const doc = JSON.parse(fs.readFileSync(descriptor))
  doc.crag_release = 'payload-2026.11.15-crag-1.2.3'
  doc.files = [{ asset, path: 'share/crag/kin-kernel', size: files[asset].length,
    sha256: createHash('sha256').update(files[asset]).digest('hex') }]
  fs.writeFileSync(descriptor, JSON.stringify(doc))
  const load = () => downloadReleaseKernel({
    projectRoot: root,
    cragSubscription: broker.cragSubscription,
    fetchImpl: (url, opts) => url.startsWith('https://dl.vm2api.org/')
      ? broker.fetchImpl(url, opts)
      : github.fetchImpl(url, opts),
  })
  const result = await load()
  assert.equal(result.ok, true, result.error)
  assert.deepEqual(result.crag.bytes, files[asset])
  assert.equal(broker.seen.length, 1)
  assert.equal(github.seen.some((url) => url.endsWith('/assets/3')), false)
  files[asset] = elf('tampered')
  assert.equal((await load()).code, 'artifact_integrity_failed')
})

test('missing native release is explicit and never fetches the legacy ELF', async (t) => {
  const root = fixture(t)
  const factory = seedEncryptedPackage(root)
  const http = cragTransport(root, { 'kin-kernel-crag': elf() })
  const result = await pullKernelRelease(root, { kernel: 'crag', tag: 'v1.2.3' }, http)
  assert.equal(result.code, 'crag_r2_release_not_found')
  assert.equal(http.seen.length, 1)
  assert.equal(cragV2PackageRoot(root), factory)
  assert.equal(describeKernelCatalog(root)[1].ready, true)
})

test('resolver rejects unsafe relative pointers and preserves explicit override precedence', (t) => {
  const root = fixture(t),
    override = fixture(t)
  const factory = seedEncryptedPackage(root)
  const other = seedEncryptedPackage(override)
  const pointer = path.join(path.dirname(factory), `current-${cragV2Arch()}.json`)
  for (const value of ['../outside', '/tmp/outside', 'packages/../../outside', 'packages/amd64-not-a-uuid']) {
    fs.writeFileSync(pointer, JSON.stringify({ package: value }))
    assert.throws(() => cragV2PackageRoot(root), { code: 'kernel_cache_invalid' })
    assert.equal(describeKernelCatalog(root)[1].code, 'kernel_cache_invalid')
    assert.equal(
      materializeCragV2(root, { id: 'vm-invalid', dataplane: 'crag', crag_kernel_version: 'v2' }).code,
      'kernel_cache_invalid',
    )
  }
  process.env.KIN_CRAG_V2_ROOT = other
  try {
    assert.equal(cragV2PackageRoot(root), other)
  } finally {
    delete process.env.KIN_CRAG_V2_ROOT
  }
})

test('publication failure preserves the pointer and prior package byte-for-byte', async (t) => {
  const root = fixture(t)
  const files = { 'kin-kernel': elf('old'), 'cli-node': elf('old') }
  assert.equal((await pullKernelRelease(root, { kernel: 'cli-node' }, transport(files))).ok, true)
  const selected = wrapCliTemplateDir(root)
  const before = snapshot(selected)
  const pointer = path.join(root, 'share/wrap-cli-releases/current-amd64.json')
  const pointerBytes = fs.readFileSync(pointer)
  const rename = fs.renameSync
  fs.renameSync = (source, destination) => {
    if (destination === pointer) throw Object.assign(new Error('fixture I/O failure'), { code: 'EACCES' })
    return rename(source, destination)
  }
  let result
  try {
    result = await pullKernelRelease(
      root,
      { kernel: 'cli-node' },
      transport({ 'kin-kernel': elf('new'), 'cli-node': elf('new') }),
    )
  } finally {
    fs.renameSync = rename
  }
  assert.equal(result.ok, false)
  assert.equal(wrapCliTemplateDir(root), selected)
  assert.deepEqual(fs.readFileSync(pointer), pointerBytes)
  assert.deepEqual(snapshot(selected), before)
  assert.equal(fs.readdirSync(path.join(root, 'share/wrap-cli-releases/packages')).length, 1)
})

test('re-pulling the same release keeps only its newest immutable snapshot', async (t) => {
  const root = fixture(t)
  const selected = []
  for (const revision of ['one', 'two', 'three']) {
    const result = await pullKernelRelease(
      root,
      { kernel: 'cli-node' },
      transport({ 'kin-kernel': elf(revision), 'cli-node': elf(revision) }),
    )
    assert.equal(result.ok, true)
    selected.push(wrapCliTemplateDir(root))
  }
  assert.equal(fs.existsSync(selected[0]), false)
  assert.equal(fs.existsSync(selected[1]), false)
  assert.equal(fs.existsSync(selected[2]), true)
})

test('native rejects truncated gzip and incorrect architecture without changing factory', {
  skip: cragV2Arch() !== 'amd64',
}, async (t) => {
  const root = fixture(t)
  const factory = seedEncryptedPackage(root)
  const before = snapshot(factory)
  const good = archive(factory)
  const truncated = await pullKernelRelease(
    root,
    { kernel: 'crag' },
    cragTransport(root, { [CRAG_V2_RELEASE_ASSET]: good.subarray(0, good.length - 8) }),
  )
  assert.equal(truncated.ok, false)
  assert.equal(cragV2PackageRoot(root), factory)
  const wrongArch = archive(factory, (rows) =>
    rows.map((row) =>
      row.name === 'manifest.json'
        ? { ...row, body: Buffer.from(JSON.stringify({ ...JSON.parse(row.body), arch: 'arm64' })) }
        : row,
    ),
  )
  const result = await pullKernelRelease(root, { kernel: 'crag' }, cragTransport(root, { [CRAG_V2_RELEASE_ASSET]: wrongArch }))
  assert.equal(result.code, 'crag_v2_arch_mismatch')
  assert.deepEqual(snapshot(factory), before)
})

test('archive download honors declared bounds before reading a body', { skip: cragV2Arch() !== 'amd64' }, async (t) => {
  const root = fixture(t)
  const factory = seedEncryptedPackage(root)
  const http = cragTransport(root, { [CRAG_V2_RELEASE_ASSET]: archive(factory) })
  let consumed = false
  const result = await pullKernelRelease(
    root,
    { kernel: 'crag' },
    {
      ...http,
      fetchImpl: async (url, options) => {
        if (!url.includes('/v1/download/')) return http.fetchImpl(url, options)
        return {
          status: 200,
          ok: true,
          headers: new Headers({ 'content-length': String(513 * 1024 * 1024) }),
          get body() {
            consumed = true
            throw new Error('must not consume')
          },
        }
      },
    },
  )
  assert.equal(result.code, 'crag_v2_too_large')
  assert.equal(consumed, false)
  assert.equal(cragV2PackageRoot(root), factory)
})

test('explicit overrides block misleading pulls and preserve selected packages', async (t) => {
  const root = fixture(t)
  const factory = seedEncryptedPackage(root)
  process.env.KIN_CRAG_V2_ROOT = factory
  try {
    const result = await pullKernelRelease(
      root,
      { kernel: 'crag' },
      cragTransport(root, { [CRAG_V2_RELEASE_ASSET]: archive(factory) }),
    )
    assert.equal(result.code, 'kernel_override_active')
    assert.equal(cragV2PackageRoot(root), factory)
  } finally {
    delete process.env.KIN_CRAG_V2_ROOT
  }
})

test('standard project KIN_KERNEL_BIN permits pulling and resolves the published pair', async (t) => {
  const root = fixture(t)
  const bundled = path.join(root, 'bin/kin-kernel')
  fs.mkdirSync(path.dirname(bundled), { recursive: true })
  fs.writeFileSync(bundled, elf('factory'), { mode: 0o755 })
  process.env.KIN_KERNEL_BIN = bundled
  try {
    const kernel = elf('pulled')
    const result = await pullKernelRelease(
      root,
      { kernel: 'cli-node' },
      transport({ 'kin-kernel': kernel, 'cli-node': elf('cli') }),
    )
    assert.equal(result.ok, true, result.error)
    assert.equal(describeKernelPayload(root).path, path.join(wrapCliTemplateDir(root), 'kin-kernel.bin'))
    const installed = materializeWrapCli(root, { id: 'vm-default-env' })
    assert.equal(installed.ok, true, installed.error)
    assert.deepEqual(fs.readFileSync(path.join(installed.dest, 'kin-kernel.bin')), kernel)
    assert.deepEqual(fs.readFileSync(bundled), elf('factory'))
  } finally {
    delete process.env.KIN_KERNEL_BIN
  }
})

test('external kernel overrides remain pinned and cannot be replaced by a pull', async (t) => {
  const root = fixture(t),
    external = fixture(t)
  assert.equal(
    (await pullKernelRelease(root, { kernel: 'cli-node' }, transport({ 'kin-kernel': elf(), 'cli-node': elf() }))).ok,
    true,
  )
  const selected = wrapCliTemplateDir(root)
  const binary = path.join(external, 'custom-kernel')
  fs.writeFileSync(binary, elf('custom'), { mode: 0o755 })
  process.env.KIN_KERNEL_BIN = binary
  try {
    const result = await pullKernelRelease(
      root,
      { kernel: 'cli-node' },
      transport({ 'kin-kernel': elf('new'), 'cli-node': elf('new') }),
    )
    assert.equal(result.code, 'kernel_override_active')
    assert.equal(describeKernelPayload(root).path, binary)
    assert.equal(wrapCliTemplateDir(root), selected)
    assert.deepEqual(fs.readFileSync(binary), elf('custom'))
  } finally {
    delete process.env.KIN_KERNEL_BIN
  }
})

test('only missing pointers permit factory fallback; malformed, missing-target and unreadable selections fail closed', async (t) => {
  const root = fixture(t)
  await pullKernelRelease(root, { kernel: 'cli-node' }, transport({ 'kin-kernel': elf(), 'cli-node': elf() }))
  const pointer = path.join(root, 'share/wrap-cli-releases/current-amd64.json')
  const validPointer = fs.readFileSync(pointer)
  const factory = path.join(root, 'share/wrap-cli')
  fs.mkdirSync(factory, { recursive: true })
  fs.writeFileSync(path.join(factory, 'kin-kernel.bin'), elf('factory'), { mode: 0o755 })
  fs.writeFileSync(path.join(factory, 'cli-node'), elf('factory'), { mode: 0o755 })
  for (const value of [
    '{not-json',
    JSON.stringify({ package: 'packages/amd64-00000000-0000-0000-0000-000000000000' }),
  ]) {
    fs.writeFileSync(pointer, value)
    assert.throws(() => wrapCliTemplateDir(root), { code: 'kernel_cache_invalid' })
    assert.equal(describeKernelCatalog(root)[0].code, 'kernel_cache_invalid')
    assert.equal(describeKernelCatalog(root)[0].ready, false)
    assert.equal(describeWrapSample(root).code, 'kernel_cache_invalid')
    assert.equal(materializeWrapCli(root, { id: 'vm-fail-closed' }).code, 'kernel_cache_invalid')
    assert.equal(fs.existsSync(path.join(root, 'vms/vm-fail-closed')), false)
  }
  fs.writeFileSync(pointer, validPointer)
  const read = fs.readFileSync
  fs.readFileSync = (file, ...args) => {
    if (file === pointer) throw Object.assign(new Error('fixture unreadable'), { code: 'EACCES' })
    return read(file, ...args)
  }
  try {
    assert.throws(() => wrapCliTemplateDir(root), { code: 'kernel_cache_invalid' })
    assert.equal(describeKernelCatalog(root)[0].code, 'kernel_cache_invalid')
  } finally {
    fs.readFileSync = read
  }
  fs.unlinkSync(pointer)
  assert.equal(wrapCliTemplateDir(root), factory)
  assert.equal(describeKernelCatalog(root)[0].ready, true)
})

test('native accepts the exact shipped customer wrapper directory', { skip: cragV2Arch() !== 'amd64' }, async (t) => {
  const root = fixture(t)
  const factory = seedEncryptedPackage(root)
  const wrapped = archive(factory, (rows) => [
    { name: 'crag-v2-licensed-amd64/', body: Buffer.alloc(0), type: '5', mode: 0o755 },
    { name: 'crag-v2-licensed-amd64/claude-code-2.1.321/', body: Buffer.alloc(0), type: '5', mode: 0o755 },
    ...rows.map((row) => ({ ...row, name: `crag-v2-licensed-amd64/${row.name}` })),
  ])
  const result = await pullKernelRelease(root, { kernel: 'crag' }, cragTransport(root, { [CRAG_V2_RELEASE_ASSET]: wrapped }))
  assert.equal(result.ok, true, result.error)
  assert.notEqual(cragV2PackageRoot(root), factory)
  assert.equal(fs.existsSync(path.join(cragV2PackageRoot(root), 'manifest.json')), true)
  assert.equal(fs.existsSync(path.join(cragV2PackageRoot(root), 'crag-v2-licensed-amd64')), false)
  assert.equal(describeKernelCatalog(root)[1].ready, true)
})

for (const layout of ['mixed', 'arbitrary-root', 'wrapper-traversal'])
  test(`native rejects ${layout} archive layout without replacing factory`, {
    skip: cragV2Arch() !== 'amd64',
  }, async (t) => {
    const root = fixture(t)
    const factory = seedEncryptedPackage(root)
    const before = snapshot(factory)
    const bytes = archive(factory, (rows) =>
      layout === 'mixed'
        ? rows.map((row, index) => ({ ...row, name: index ? `crag-v2-licensed-amd64/${row.name}` : row.name }))
        : rows.map((row) => ({
            ...row,
            name: `${layout === 'arbitrary-root' ? 'arbitrary-root' : 'crag-v2-licensed-amd64/..'}/${row.name}`,
          })),
    )
    const result = await pullKernelRelease(root, { kernel: 'crag' }, cragTransport(root, { [CRAG_V2_RELEASE_ASSET]: bytes }))
    assert.equal(result.code, 'crag_v2_archive_invalid')
    assert.equal(cragV2PackageRoot(root), factory)
    assert.deepEqual(snapshot(factory), before)
  })

test('incomplete selected CLI cache cannot silently reuse the factory kernel', async (t) => {
  const root = fixture(t)
  assert.equal(
    (await pullKernelRelease(root, { kernel: 'cli-node' }, transport({ 'kin-kernel': elf(), 'cli-node': elf() }))).ok,
    true,
  )
  const selected = wrapCliTemplateDir(root)
  const bundled = path.join(root, 'bin/kin-kernel')
  fs.mkdirSync(path.dirname(bundled), { recursive: true })
  fs.writeFileSync(bundled, elf('factory'), { mode: 0o755 })
  writable(selected)
  fs.unlinkSync(path.join(selected, 'kin-kernel.bin'))
  process.env.KIN_KERNEL_BIN = bundled
  try {
    assert.throws(() => wrapCliTemplateDir(root), { code: 'kernel_cache_invalid' })
    assert.equal(describeKernelCatalog(root)[0].code, 'kernel_cache_invalid')
    assert.equal(materializeWrapCli(root, { id: 'vm-no-fallback' }).code, 'kernel_cache_invalid')
    assert.equal(fs.existsSync(path.join(root, 'vms/vm-no-fallback')), false)
  } finally {
    delete process.env.KIN_KERNEL_BIN
  }
})

test('CRAG cache keeps several releases and switches between them without downloading', {
  skip: cragV2Arch() !== 'amd64',
}, async (t) => {
  const root = fixture(t)
  const factory = seedEncryptedPackage(root, { revision: 'new' })
  const bytes = archive(factory)
  seedEncryptedPackage(root, { revision: 'factory' })
  const pull = async (tag) => {
    const result = await pullKernelRelease(
      root,
      { kernel: 'crag' },
      cragTransport(root, { [CRAG_V2_RELEASE_ASSET]: bytes }, { tag }),
    )
    assert.equal(result.ok, true, result.error)
    return cragV2PackageRoot(root)
  }
  const first = await pull('v1.2.3')
  const second = await pull('v1.2.4')
  const third = await pull('v1.2.5')
  assert.notEqual(first, second)
  for (const dir of [first, second, third]) assert.equal(fs.existsSync(dir), true)
  assert.deepEqual(
    listKernelReleases(root, 'crag').releases.map((row) => [row.tag, row.current]),
    [
      ['v1.2.5', true],
      ['v1.2.4', false],
      ['v1.2.3', false],
    ],
  )
  const selected = selectKernelRelease(root, {
    kernel: 'crag',
    tag: 'v1.2.3',
  })
  assert.equal(selected.ok, true, selected.error)
  assert.equal(cragV2PackageRoot(root), first)
  assert.equal(describeKernelCatalog(root)[1].release_tag, 'v1.2.3')
  assert.equal(selectKernelRelease(root, { kernel: 'crag', tag: 'v9.9.9' }).code, 'kernel_release_not_cached')
  // Re-pulling a cached release replaces only that release's package.
  const again = await pull('v1.2.4')
  assert.notEqual(again, second)
  assert.equal(fs.existsSync(second), false)
  assert.equal(fs.existsSync(first), true)
  assert.equal(listKernelReleases(root, 'crag').releases.length, 3)
})

test('public staging excludes cached CRAG archives and flat assets on both architectures', async (t) => {
  const dest = fixture(t)
  const manifest = path.join(dest, 'payload.json')
  const files = ['amd64', 'arm64'].flatMap((arch) => [
    { path: `share/crag/kernels/v2/${arch}/manifest.json`, asset: `crag-v2-${arch}-manifest.json` },
    { path: `dist/crag-v2-licensed-${arch}.tar.gz`, asset: `crag-v2-licensed-${arch}.tar.gz` },
  ])
  fs.writeFileSync(manifest, JSON.stringify({ release: 'fixture', files }))
  const stage = path.join(dest, 'dist')
  fs.mkdirSync(stage)
  fs.writeFileSync(path.join(stage, files[1].asset), 'cached')
  await runFetchPayload(['--manifest', manifest, '--dest', dest, '--crag-arch', 'all', '--stage', stage])
  assert.deepEqual(fs.readdirSync(stage), [])
})

test('Linux ARM64 pulls and stages native CRAG despite an amd64 Docker default and stale wrap ELF', async (t) => {
  const root = fixture(t)
  const supplier = seedEncryptedPackage(fixture(t), { authority: fixtureAuthority(root), arch: 'arm64', softwareVersion: '6.0.39' })
  const manifestPath = path.join(supplier, 'manifest.json')
  const manifest = JSON.parse(fs.readFileSync(manifestPath))
  const bytes = archive(supplier)
  const digest = `sha256:${createHash('sha256').update(bytes).digest('hex')}`
  const runtime = { arch: 'arm64', platform: 'linux', dockerDefaultPlatform: 'linux/amd64' }
  writeIssuerPins(root, [{ ...issuerPin(supplier), path: 'share/crag/kernels/v2/amd64/crag-license-public.pem' }])
  fs.mkdirSync(path.join(root, 'vms/vm-01/cli-home/.kin'), { recursive: true })
  fs.writeFileSync(path.join(root, 'vms/vm-01/cli-home/.kin/cc-node'), elf('slot-x64'), { mode: 0o755 })
  const files = { 'crag-v2-licensed-amd64.tar.gz': Buffer.from('wrong architecture') }
  const old = cragTransport(root, files)
  const rejected = await pullKernelRelease(root, { kernel: 'crag' }, { ...old, ...runtime })
  assert.equal(rejected.code, 'crag_r2_release_not_found')
  assert.match(old.seen[0], /arch=linux-arm64/)
  assert.equal(old.seen.some((url) => url.includes('/v1/download/')), false)
  files['crag-v2-licensed-arm64.tar.gz'] = bytes
  delete manifest.officialClaude.signature
  fs.writeFileSync(manifestPath, JSON.stringify(manifest))
  const unsigned = archive(supplier)
  const pull = (body, hash) => pullKernelRelease(root, { kernel: 'crag', tag: 'v6.0.39' }, {
    ...cragTransport(root, { ...files, 'crag-v2-licensed-arm64.tar.gz': body }, { digest: hash, tag: 'v6.0.39' }), ...runtime,
  })
  assert.equal((await pull(unsigned, `sha256:${createHash('sha256').update(unsigned).digest('hex')}`)).code, 'crag_v2_manifest_invalid')
  const descriptor = path.join(root, 'deploy/payload.json')
  const pins = JSON.parse(fs.readFileSync(descriptor))
  pins.crag_release = 'payload-2026.11.15-crag-6.0.39'
  pins.files.push(
    { path: 'dist/crag-v2-licensed-arm64.tar.gz', asset: 'crag-v2-licensed-arm64.tar.gz', size: bytes.length, sha256: digest.slice(7) },
    { path: 'share/crag/kernels/v2/arm64/manifest.json', sha256: '0'.repeat(64) },
  )
  fs.writeFileSync(descriptor, JSON.stringify(pins))
  assert.equal((await pull(bytes, digest)).code, 'crag_v2_digest_mismatch')
  assert.equal(fs.existsSync(path.join(root, 'share/crag/kernels/v2/current-arm64.json')), false)
  writeIssuerPins(root, pins.files.slice(0, 1))
  const pulled = await pull(bytes, digest)
  assert.equal(pulled.ok, true, pulled.error)
  assert.equal(fs.existsSync(path.join(root, 'share/crag/kernels/v2/current-arm64.json')), true)
  assert.equal(describeKernelCatalog(root, runtime)[1].ready, true)
  assert.equal(listKernelReleases(root, 'crag', runtime).releases.length, 1)
  const staged = materializeCragV2(root, { id: 'vm-01', dataplane: 'wrap' }, { select: false, ...runtime })
  assert.equal(staged.ok, true, staged.error)
  assert.equal(fs.readFileSync(path.join(root, 'vms/vm-01/cli-home/.kin/crag-v2/crag-v2')).readUInt16LE(18), 183)
})

test('catalog prefers manifest software_version, clears chained historical recommendations, and infers -legacy CRAG tags', (t) => {
  assert.equal(
    CRAG_PINNED_RELEASES.some((entry) => /建议改用/.test(entry.label || '')),
    false,
    'historical CRAG labels must not carry chained upgrade recommendations',
  )
  const root = fixture(t)
  const pkg = seedEncryptedPackage(root)
  const manifestPath = path.join(pkg, 'manifest.json')
  const manifestBytes = fs.readFileSync(manifestPath, 'utf8')
  const manifest = JSON.parse(manifestBytes)
  manifest.software_version = '5.0.1'
  const updatedBytes = Buffer.from(JSON.stringify(manifest))
  fs.writeFileSync(manifestPath, updatedBytes)
  const [cli, crag] = describeKernelCatalog(root)
  assert.equal(cli.id, 'cli-node')
  assert.equal(crag.ready, true)
  assert.equal(crag.version, '5.0.1')

  const legacyPkg = path.join(root, 'share/crag/kernels/v2/packages/amd64-00000000-0000-0000-0000-000000000001')
  fs.cpSync(pkg, legacyPkg, { recursive: true })
  const legacySha = createHash('sha256').update(updatedBytes).digest('hex')
  CRAG_PINNED_RELEASES.push({
    tag: 'payload-2026.11.15-crag-3.0.5-legacy',
    label: '3.0.5（历史）',
    size: 100,
    manifestSha256: legacySha,
    sha256: 'a'.repeat(64),
  })
  try {
    const listed = listKernelReleases(root, 'crag')
    assert.equal(listed.releases.length, 1)
    assert.equal(listed.releases[0].tag, 'v3.0.5')
    assert.equal(listed.releases[0].payload_tag, 'payload-2026.11.15-crag-3.0.5-legacy')
  } finally {
    CRAG_PINNED_RELEASES.pop()
  }
})
