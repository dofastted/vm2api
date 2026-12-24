import assert from 'node:assert/strict'
import { execFile, spawnSync } from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { promisify } from 'node:util'
import { runFetchPayload } from '../../scripts/fetch-payload.mjs'

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')
const execFileAsync = promisify(execFile)

test('ARM64 download rejects a late digest mismatch or corrupt archive before publishing', async (t) => {
  const dest = fs.mkdtempSync(path.join(os.tmpdir(), 'crag-arm64-'))
  t.after(() => fs.rmSync(dest, { recursive: true, force: true }))
  const manifest = path.join(dest, 'payload.json')
  const args = ['--manifest', manifest, '--dest', dest, '--skip-os', '--crag-arch', 'arm64']
  const doc = JSON.parse(fs.readFileSync(path.join(root, 'deploy/payload.json')))
  doc.files = doc.files.filter((f) => f.asset.startsWith('crag-v2-') && f.asset.includes('amd64'))
  fs.writeFileSync(manifest, JSON.stringify(doc))
  const seen = []
  const fetchImpl = async (url) => {
    seen.push(url)
    return new Response('test')
  }
  await assert.rejects(runFetchPayload(args, { fetchImpl }), /crag-v2-licensed-arm64/)
  assert.equal(seen.length, 0)
  const arm = doc.files.map((file) => ({
    path: file.path.replace('amd64', 'arm64'),
    asset: file.asset.replace('amd64', 'arm64'),
    size: 4,
    sha256: crypto.createHash('sha256').update('test').digest('hex'),
  }))
  doc.files.push(...arm)
  const first = path.join(dest, arm[0].path)
  fs.mkdirSync(path.dirname(first), { recursive: true })
  fs.writeFileSync(first, 'previous')
  const digest = arm[1].sha256
  arm[1].sha256 = '0'.repeat(64)
  fs.writeFileSync(manifest, JSON.stringify(doc))
  await assert.rejects(runFetchPayload(args, { fetchImpl }), /does not match/)
  assert.equal(fs.readFileSync(first, 'utf8'), 'previous')
  arm[1].sha256 = digest
  seen.length = 0
  fs.writeFileSync(manifest, JSON.stringify(doc))
  await assert.rejects(runFetchPayload(args, { fetchImpl }), { code: 'Z_DATA_ERROR' })
  assert.equal(fs.readFileSync(first, 'utf8'), 'previous')
  assert.deepEqual(
    seen,
    arm.map((f) => `https://github.com/${doc.repo}/releases/download/${doc.crag_release}/${f.asset}`),
  )
})

test('installation payload verifies and stages without cc-node', (t) => {
  const manifest = JSON.parse(fs.readFileSync(path.join(root, 'deploy/payload.json'), 'utf8'))
  assert.equal(
    manifest.files.some((file) => file.asset === 'cc-node'),
    false,
  )
  assert.ok(manifest.files.some((file) => file.asset === 'cli-node'))
  assert.ok(manifest.files.some((file) => file.asset === 'kin-kernel'))

  const dest = fs.mkdtempSync(path.join(os.tmpdir(), 'install-payload-'))
  t.after(() => fs.rmSync(dest, { recursive: true, force: true }))
  // Exercise the real checker and stager without depending on proprietary binaries.
  manifest.files = manifest.files.filter((f) => !f.asset.startsWith('crag-v2-'))
  for (const file of manifest.files) {
    const bytes = Buffer.from(file.asset)
    file.size = bytes.length
    file.sha256 = crypto.createHash('sha256').update(bytes).digest('hex')
    const target = path.join(dest, file.path)
    fs.mkdirSync(path.dirname(target), { recursive: true })
    fs.writeFileSync(target, bytes)
  }
  if (manifest.crag_debian13_release?.tag && manifest.crag_debian13_release?.assets) {
    const osDir = manifest.crag_debian13_release.dest_dir || 'share/os/crag-debian13'
    for (const [asset, entry] of Object.entries(manifest.crag_debian13_release.assets)) {
      const bytes = Buffer.from(`fixture:${asset}`)
      entry.size = bytes.length
      entry.sha256 = crypto.createHash('sha256').update(bytes).digest('hex')
      const target = path.join(dest, osDir, asset)
      fs.mkdirSync(path.dirname(target), { recursive: true })
      fs.writeFileSync(target, bytes)
    }
    const customAssets = manifest.crag_debian13_release.custom_kernel?.assets
    if (customAssets && typeof customAssets === 'object') {
      const customDir = manifest.crag_debian13_release.custom_kernel.dest_dir || osDir
      for (const [asset, entry] of Object.entries(customAssets)) {
        const bytes = Buffer.from(`fixture:${asset}`)
        entry.size = bytes.length
        entry.sha256 = crypto.createHash('sha256').update(bytes).digest('hex')
        const target = path.join(dest, customDir, asset)
        fs.mkdirSync(path.dirname(target), { recursive: true })
        fs.writeFileSync(target, bytes)
      }
    }
  }
  const fixtureManifest = path.join(dest, 'payload.json')
  fs.writeFileSync(fixtureManifest, JSON.stringify(manifest))
  const stage = path.join(dest, 'dist')
  for (const args of [['--check'], ['--stage', stage]]) {
    const result = spawnSync(
      process.execPath,
      [path.join(root, 'scripts/fetch-payload.mjs'), '--manifest', fixtureManifest, '--dest', dest, ...args],
      { encoding: 'utf8' },
    )
    assert.equal(result.status, 0, result.stderr)
  }
  assert.equal(fs.existsSync(path.join(stage, 'cc-node')), false)
  assert.equal(fs.existsSync(path.join(stage, 'cli-node')), true)
  if (manifest.crag_debian13_release?.tag) {
    assert.equal(fs.existsSync(path.join(stage, 'kin-kvm-debian-13.erofs')), true)
    assert.equal(fs.existsSync(path.join(stage, 'vmlinuz')), true)
    assert.equal(fs.existsSync(path.join(stage, 'initrd.img')), true)
    if (manifest.crag_debian13_release.custom_kernel?.assets) {
      assert.equal(fs.existsSync(path.join(stage, 'vmlinuz-custom')), true)
      assert.equal(fs.existsSync(path.join(stage, 'initrd.img-custom')), true)
    }

    const osDir = path.join(dest, manifest.crag_debian13_release.dest_dir || 'share/os/crag-debian13')
    fs.rmSync(osDir, { recursive: true, force: true })
    const withoutSkip = spawnSync(
      process.execPath,
      [path.join(root, 'scripts/fetch-payload.mjs'), '--manifest', fixtureManifest, '--dest', dest, '--check'],
      { encoding: 'utf8' },
    )
    assert.notEqual(withoutSkip.status, 0)
    const stageCoreOnly = path.join(dest, 'dist-core-only')
    for (const args of [
      ['--check', '--skip-os'],
      ['--stage', stageCoreOnly, '--skip-os'],
    ]) {
      const result = spawnSync(
        process.execPath,
        [path.join(root, 'scripts/fetch-payload.mjs'), '--manifest', fixtureManifest, '--dest', dest, ...args],
        { encoding: 'utf8' },
      )
      assert.equal(result.status, 0, result.stderr)
    }
    assert.equal(fs.existsSync(path.join(stageCoreOnly, 'cli-node')), true)
    assert.equal(fs.existsSync(path.join(stageCoreOnly, 'kin-kvm-debian-13.erofs')), false)
  }
})

test('installation and release scripts do not require cc-node', () => {
  const dockerfile = fs.readFileSync(path.join(root, 'Dockerfile'), 'utf8')
  const arm64 = fs.readFileSync(path.join(root, 'deploy/Dockerfile.arm64-control'), 'utf8')
  const release = fs.readFileSync(path.join(root, '.github/workflows/release.yml'), 'utf8')
  const installer = fs.readFileSync(path.join(root, 'deploy/install.sh'), 'utf8')
  assert.match(dockerfile, /fetch-payload\.mjs --dest \/payload --skip-os/)
  assert.match(arm64, /fetch-payload\.mjs --dest \/payload --skip-os/)
  assert.doesNotMatch(arm64, /image-wrap-cli\/cc-node/)
  assert.doesNotMatch(release, /dist\/cc-node/)
  assert.doesNotMatch(installer, /cc-node/)
})

test('the release manifest job publishes amd64 tags even when the ARM64 image is missing', () => {
  const release = fs.readFileSync(path.join(root, '.github/workflows/release.yml'), 'utf8')
  const manifest = release.slice(release.indexOf('\n  manifest:'))
  // Gating on amd64 alone keeps `latest` and the bare version tag from freezing on an older
  // release every time the ARM64 smoke test fails.
  assert.ok(manifest.includes("if: ${{ !cancelled() && needs.image-amd64.result == 'success' }}"))
  assert.ok(manifest.includes('sources=("${image}:${ref}-amd64")'))
  assert.match(
    manifest,
    /if \[ "\$\{ARM64_RESULT\}" = "success" \]; then\n\s+sources\+=\("\$\{image\}:\$\{ref\}-arm64"\)\n\s+expected="amd64 arm64"/,
  )
  // The published list is still checked against the architectures that actually got built.
  assert.ok(manifest.includes('missing = expected - found'))
})

test('macOS host preparation binds the platform UUID and does not overwrite it on a different host', (t) => {
  const dest = fs.mkdtempSync(path.join(os.tmpdir(), 'install-crag-host-'))
  t.after(() => fs.rmSync(dest, { recursive: true, force: true }))
  const bin = path.join(dest, 'bin')
  fs.mkdirSync(bin)
  fs.writeFileSync(path.join(dest, '.env'), '')
  for (const [name, script] of Object.entries({
    id: 'echo 0',
    uname: 'echo Darwin',
    ioreg: `printf '    "IOPlatformUUID" = "%s"\n' "$TEST_HOST_UUID"`,
  })) {
    fs.writeFileSync(path.join(bin, name), `#!/bin/sh\n${script}\n`, { mode: 0o755 })
  }
  const run = (uuid) =>
    spawnSync('bash', [path.join(root, 'deploy/install.sh'), 'prepare-crag-host', '--dir', dest], {
      encoding: 'utf8',
      env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, TEST_HOST_UUID: uuid, VM2API_CRAG_HOST_ID_FILE: '' },
    })
  const original = '12345678-90AB-CDEF-1234-567890ABCDEF'
  const file = path.join(dest, '.local', 'crag-host-machine-id')
  const prepared = run(original)
  assert.equal(prepared.status, 0, prepared.stderr)
  assert.equal(fs.readFileSync(file, 'utf8'), '1234567890abcdef1234567890abcdef\n')
  assert.match(
    fs.readFileSync(path.join(dest, '.env'), 'utf8'),
    /^VM2API_CRAG_HOST_ID_FILE=\.\/\.local\/crag-host-machine-id$/m,
  )
  assert.equal(run(original).status, 0)
  assert.equal(run('87654321-90AB-CDEF-1234-567890ABCDEF').status, 1)
  assert.equal(fs.readFileSync(file, 'utf8'), '1234567890abcdef1234567890abcdef\n')
})

test('install.sh syncs crag-debian13 OS assets on amd64 via the running container and skips when current (#2784)', async (t) => {
  const installer = fs.readFileSync(path.join(root, 'deploy/install.sh'), 'utf8')
  assert.match(installer, /update_default_crag\(\)[\s\S]*?sync_crag_debian13_os/)

  const dest = fs.mkdtempSync(path.join(os.tmpdir(), 'install-crag-os-'))
  t.after(() => fs.rmSync(dest, { recursive: true, force: true }))
  const bin = path.join(dest, 'fake-bin')
  fs.mkdirSync(path.join(dest, 'deploy'), { recursive: true })
  fs.mkdirSync(path.join(dest, 'scripts'), { recursive: true })
  fs.mkdirSync(bin, { recursive: true })
  fs.copyFileSync(path.join(root, 'scripts/fetch-payload.mjs'), path.join(dest, 'scripts/fetch-payload.mjs'))

  const assetPayloads = {
    'kin-kvm-debian-13.erofs': Buffer.from('erofs-v1-fixture'),
    vmlinuz: Buffer.from('vmlinuz-v1-fixture'),
    'initrd.img': Buffer.from('initrd-v1-fixture'),
    'vmlinuz-custom': Buffer.from('vmlinuz-custom-v1-fixture'),
    'initrd.img-custom': Buffer.from('initrd-custom-v1-fixture'),
  }
  const sha = (buf) => crypto.createHash('sha256').update(buf).digest('hex')
  const writeManifest = (tag) => {
    const doc = {
      repo: 'dofastted/vm2api',
      release: 'payload-core',
      crag_debian13_release: {
        tag,
        dest_dir: 'share/os/crag-debian13',
        assets: {
          'kin-kvm-debian-13.erofs': {
            size: assetPayloads['kin-kvm-debian-13.erofs'].length,
            sha256: sha(assetPayloads['kin-kvm-debian-13.erofs']),
          },
          vmlinuz: { size: assetPayloads.vmlinuz.length, sha256: sha(assetPayloads.vmlinuz) },
          'initrd.img': { size: assetPayloads['initrd.img'].length, sha256: sha(assetPayloads['initrd.img']) },
        },
        custom_kernel: {
          tag,
          assets: {
            'vmlinuz-custom': {
              size: assetPayloads['vmlinuz-custom'].length,
              sha256: sha(assetPayloads['vmlinuz-custom']),
            },
            'initrd.img-custom': {
              size: assetPayloads['initrd.img-custom'].length,
              sha256: sha(assetPayloads['initrd.img-custom']),
            },
          },
        },
      },
      files: [],
    }
    fs.writeFileSync(path.join(dest, 'deploy/payload.json'), `${JSON.stringify(doc, null, 2)}\n`)
  }
  writeManifest('os-v1')

  let httpHits = 0
  const server = http.createServer((req, res) => {
    httpHits += 1
    const name = path.posix.basename(req.url || '')
    if (!Object.hasOwn(assetPayloads, name)) {
      res.writeHead(404).end('not found')
      return
    }
    res.writeHead(200).end(assetPayloads[name])
  })
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  t.after(() => server.close())
  const baseUrl = `http://127.0.0.1:${server.address().port}`

  // Shim id, uname, and docker (simulating running control-plane container mapped to `dest`).
  fs.writeFileSync(path.join(bin, 'id'), '#!/bin/sh\necho 0\n', { mode: 0o755 })
  fs.writeFileSync(
    path.join(bin, 'uname'),
    '#!/bin/sh\nif [ "${1:-}" = "-m" ]; then echo "${TEST_UNAME_M:-x86_64}"; else echo Linux; fi\n',
    { mode: 0o755 },
  )
  fs.writeFileSync(
    path.join(bin, 'docker'),
    [
      '#!/usr/bin/env node',
      'const { spawnSync } = require("node:child_process")',
      'const fs = require("node:fs")',
      'const args = process.argv.slice(2)',
      'if (args[0] === "inspect") {',
      '  console.log(process.env.TEST_CONTAINER_RUNNING === "1" ? "true" : "false")',
      '  process.exit(0)',
      '}',
      'if (args[0] === "exec") {',
      '  let i = 1',
      '  const extraEnv = {}',
      '  while (args[i] === "-e") {',
      '    const kv = String(args[i + 1] || "")',
      '    const eq = kv.indexOf("=")',
      '    if (eq > 0) extraEnv[kv.slice(0, eq)] = kv.slice(eq + 1)',
      '    i += 2',
      '  }',
      '  const cmd = args.slice(i + 1).map((a) => String(a).replaceAll("/opt/vm2api", process.env.TEST_HOST_DEST))',
      '  if (cmd[0] === "test" && cmd[1] === "-f") process.exit(fs.existsSync(cmd[2]) ? 0 : 1)',
      '  if (cmd[0] === "node") {',
      '    const r = spawnSync(process.execPath, cmd.slice(1), { env: { ...process.env, ...extraEnv }, stdio: "inherit" })',
      '    process.exit(r.status ?? 1)',
      '  }',
      '}',
      'process.exit(1)',
    ].join('\n') + '\n',
    { mode: 0o755 },
  )

  const runSync = async (extraEnv = {}) => {
    const res = await execFileAsync('bash', [path.join(root, 'deploy/install.sh'), 'crag-os-sync', '--dir', dest], {
      encoding: 'utf8',
      env: {
        ...process.env,
        PATH: `${bin}:${path.dirname(process.execPath)}:${process.env.PATH}`,
        TEST_HOST_DEST: dest,
        TEST_CONTAINER_RUNNING: '1',
        TEST_UNAME_M: 'x86_64',
        VM2API_PAYLOAD_BASE_URL: baseUrl,
        ...extraEnv,
      },
    })
    return { status: 0, ...res }
  }

  // 1. Fresh install / missing share/os/crag-debian13 -> downloads and verifies all 5 OS + custom-kernel files.
  const first = await runSync()
  assert.equal(first.status, 0, first.stderr)
  assert.equal(httpHits, 5)
  for (const [name, expected] of Object.entries(assetPayloads)) {
    assert.deepEqual(fs.readFileSync(path.join(dest, 'share/os/crag-debian13', name)), expected)
  }

  // 2. Second run with unchanged manifest hits --check fast path (0 HTTP downloads).
  const second = await runSync()
  assert.equal(second.status, 0, second.stderr)
  assert.equal(httpHits, 5)

  // 3. Upgrade changes pinned vmlinuz -> re-fetches the changed file only.
  // The stopped-container path runs the image's kin-gateway (test/deploy/test_install_schedule.py).
  assetPayloads.vmlinuz = Buffer.from('vmlinuz-v2-upgraded-fixture')
  writeManifest('os-v2')
  const upgraded = await runSync()
  assert.equal(upgraded.status, 0, upgraded.stderr)
  assert.equal(httpHits, 6)
  assert.deepEqual(fs.readFileSync(path.join(dest, 'share/os/crag-debian13/vmlinuz')), assetPayloads.vmlinuz)

  // 4. arm64 host skips cleanly without HTTP downloads.
  const arm64 = await runSync({ TEST_UNAME_M: 'aarch64' })
  assert.equal(arm64.status, 0, arm64.stderr)
  assert.equal(httpHits, 6)
})
