import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { OS_CATALOG, OS_ORDER } from '../../src/lib/vm/os-catalog.mjs'
import {
  FORBIDDEN_MANAGED_ENV_KEYS,
  scanDirectoryForSecrets,
  scanTarForSecrets,
  verifyManagedSettingsContent,
} from '../../../../scripts/verify-os-image-secrets.mjs'

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..', '..', '..')
function tarRecord(name, body = Buffer.alloc(0), { type = '0', mode = 0o644 } = {}) {
  const header = Buffer.alloc(512)
  header.write(name, 0, 100)
  const octal = (offset, count, value) => header.write(`${value.toString(8).padStart(count - 1, '0')}\0`, offset, count)
  octal(100, 8, mode)
  octal(108, 8, 0)
  octal(116, 8, 0)
  octal(124, 12, body.length)
  octal(136, 12, 0)
  header.fill(32, 148, 156)
  header.write(type, 156, 1)
  header.write('ustar\0', 257, 6)
  header.write('00', 263, 2)
  const sum = header.reduce((total, value) => total + value, 0)
  header.write(`${sum.toString(8).padStart(6, '0')}\0 `, 148, 8)
  return Buffer.concat([header, body, Buffer.alloc((512 - (body.length % 512)) % 512)])
}

function buildTar(entries) {
  return Buffer.concat([
    ...entries.map(({ name, body = Buffer.alloc(0), ...opts }) => tarRecord(name, body, opts)),
    Buffer.alloc(1024),
  ])
}

test('docker/kin-os/debian-13 baseline is Self-Probe-safe and OS_CATALOG exposes crag-debian13 + debian-13 compat alias', () => {
  assert.deepEqual(OS_ORDER, ['ubuntu-24.04', 'debian-12', 'archlinux', 'fedora-41', 'crag-debian13'])
  assert.equal(OS_CATALOG['crag-debian13']?.dir, 'debian-13')
  assert.equal(OS_CATALOG['debian-13'], OS_CATALOG['crag-debian13'])
  assert.match(OS_CATALOG['crag-debian13']?.image || '', /kin-os-debian:13-baked$/)
  assert.equal(OS_CATALOG['crag-debian13']?.kvm?.erofs_image, 'kin-kvm-debian-13.erofs')

  const settingsPath = path.join(REPO_ROOT, 'docker', 'kin-os', 'debian-13', 'managed-settings.json')
  const raw = fs.readFileSync(settingsPath, 'utf8')
  const parsed = JSON.parse(raw)
  assert.equal(parsed.autoUpdates, false)
  assert.deepEqual(parsed.env, {})
  assert.equal(FORBIDDEN_MANAGED_ENV_KEYS.length, 13)
  for (const forbidden of FORBIDDEN_MANAGED_ENV_KEYS) {
    assert.equal(Object.hasOwn(parsed.env, forbidden), false, `must not define ${forbidden}`)
    const bad = verifyManagedSettingsContent(JSON.stringify({ autoUpdates: false, env: { [forbidden]: '1' } }))
    assert.equal(bad.length, 1, `must reject single forbidden key ${forbidden}`)
    assert.equal(bad[0].code, 'managed_settings_self_probe_conflict')
  }
  assert.deepEqual(verifyManagedSettingsContent(raw), [])

  const dockerfile = fs.readFileSync(path.join(REPO_ROOT, 'docker', 'kin-os', 'debian-13', 'Dockerfile'), 'utf8')
  assert.match(dockerfile, /^FROM debian:trixie-slim/m)
  assert.match(dockerfile, /\/etc\/claude-code\/managed-settings\.json/)
  assert.match(dockerfile, /rm -f \/etc\/claude-code\/CLAUDE\.md/)
  assert.match(dockerfile, /\/opt\/kin\/store/)
  assert.match(dockerfile, /\/run\/kin\/bridge/)
})

test('verify-os-image-secrets allows etc/ssh/sshd_config.kin + usr/local/bin/claude symlink and blocks baked SSH host keys', (t) => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'custom-os-ssh-gate-'))
  t.after(() => fs.rmSync(tmp, { recursive: true, force: true }))

  // Positive: clean rootfs containing read-only etc/ssh/sshd_config.kin and non-CRAG usr/local/bin/claude symlink.
  const okRoot = path.join(tmp, 'ok-rootfs')
  fs.mkdirSync(path.join(okRoot, 'etc', 'ssh'), { recursive: true })
  fs.mkdirSync(path.join(okRoot, 'usr', 'local', 'bin'), { recursive: true })
  const sshdCfg = 'Port 2222\nPasswordAuthentication no\nPubkeyAuthentication yes\nPermitRootLogin prohibit-password\n'
  fs.writeFileSync(path.join(okRoot, 'etc', 'ssh', 'sshd_config.kin'), sshdCfg, { mode: 0o444 })
  if (process.platform !== 'win32') {
    fs.symlinkSync('/opt/kin/store/claude/current', path.join(okRoot, 'usr', 'local', 'bin', 'claude'))
  }

  const okDirRes = scanDirectoryForSecrets(okRoot)
  assert.equal(okDirRes.ok, true)
  assert.deepEqual(okDirRes.violations, [])

  const okTarPath = path.join(tmp, 'ok-ssh.tar')
  fs.writeFileSync(
    okTarPath,
    buildTar([
      { name: 'etc/ssh/sshd_config.kin', body: Buffer.from(sshdCfg) },
      { name: 'usr/local/bin/claude', type: '2' },
    ]),
  )
  const okTarRes = scanTarForSecrets(okTarPath)
  assert.equal(okTarRes.ok, true)
  assert.deepEqual(okTarRes.violations, [])

  // Negative: baked SSH host keys (private key PEM, empty/binary key, and .pub) must all fail closed.
  const badRoot = path.join(tmp, 'bad-ssh-rootfs')
  fs.mkdirSync(path.join(badRoot, 'etc', 'ssh'), { recursive: true })
  fs.writeFileSync(
    path.join(badRoot, 'etc', 'ssh', 'ssh_host_ed25519_key'),
    '-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----\n',
  )
  fs.writeFileSync(path.join(badRoot, 'etc', 'ssh', 'ssh_host_rsa_key'), Buffer.alloc(0))
  fs.writeFileSync(path.join(badRoot, 'etc', 'ssh', 'ssh_host_ed25519_key.pub'), 'ssh-ed25519 AAAA root@build\n')

  const badDirRes = scanDirectoryForSecrets(badRoot)
  assert.equal(badDirRes.ok, false)
  const dirHostKeyPaths = new Set(
    badDirRes.violations.filter((v) => v.code === 'baked_ssh_host_key').map((v) => v.path),
  )
  assert.ok(dirHostKeyPaths.has('etc/ssh/ssh_host_ed25519_key'))
  assert.ok(dirHostKeyPaths.has('etc/ssh/ssh_host_rsa_key'))
  assert.ok(dirHostKeyPaths.has('etc/ssh/ssh_host_ed25519_key.pub'))
  assert.ok(badDirRes.violations.some((v) => v.code === 'private_key_content'))

  const badTarPath = path.join(tmp, 'bad-ssh.tar')
  fs.writeFileSync(
    badTarPath,
    buildTar([
      { name: 'etc/ssh/sshd_config.kin', body: Buffer.from(sshdCfg) },
      { name: 'usr/local/bin/claude', type: '2' },
      { name: 'etc/ssh/ssh_host_ed25519_key', body: Buffer.from('opaque-host-key-bytes') },
      {
        name: 'etc/ssh/ssh_host_rsa_key',
        body: Buffer.from('-----BEGIN PRIVATE KEY-----\nX\n-----END PRIVATE KEY-----\n'),
      },
      { name: 'etc/ssh/ssh_host_ecdsa_key', type: '2' },
    ]),
  )
  const badTarRes = scanTarForSecrets(badTarPath)
  assert.equal(badTarRes.ok, false)
  const tarHostKeyPaths = new Set(
    badTarRes.violations.filter((v) => v.code === 'baked_ssh_host_key').map((v) => v.path),
  )
  assert.ok(tarHostKeyPaths.has('etc/ssh/ssh_host_ed25519_key'))
  assert.ok(tarHostKeyPaths.has('etc/ssh/ssh_host_rsa_key'))
  assert.ok(tarHostKeyPaths.has('etc/ssh/ssh_host_ecdsa_key'))
  assert.equal(
    badTarRes.violations.some((v) => v.path === 'etc/ssh/sshd_config.kin' || v.path === 'usr/local/bin/claude'),
    false,
  )
})
