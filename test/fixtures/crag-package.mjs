import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'

const authorities = new Map()
const sha = (bytes) => crypto.createHash('sha256').update(bytes).digest('hex')
export function fixtureAuthority(root) {
  if (!authorities.has(root)) authorities.set(root, { ...crypto.generateKeyPairSync('ed25519'), payloadKey: crypto.randomBytes(32) })
  return authorities.get(root)
}
export function seedEncryptedPackage(
  root,
  {
    revision = '',
    authority = fixtureAuthority(root),
    payloadKey = authority.payloadKey,
    arch = process.arch === 'arm64' ? 'arm64' : 'amd64',
    claudeVersion = '2.1.321',
    softwareVersion = '',
    capabilities = ['official_full', 'zero', 'cancel', 'telemetry', 'unix_socket_envelope'],
  } = {},
) {
  const dir = path.join(root, 'share/crag/kernels/v2', arch)
  const claudeDir = `claude-code-${claudeVersion}`
  const claudeRel = `${claudeDir}/claude`
  fs.mkdirSync(path.join(dir, claudeDir), { recursive: true })
  const elf = Buffer.alloc(96 + Buffer.byteLength(revision))
  elf.set([0x7f, 0x45, 0x4c, 0x46, 2, 1, 1])
  elf.writeUInt16LE(3, 16); elf.writeUInt16LE(arch === 'amd64' ? 62 : 183, 18); elf.writeUInt32LE(1, 20)
  elf.write(revision, 96)
  const nonce = crypto.randomBytes(12)
  const cipher = crypto.createCipheriv('aes-256-gcm', payloadKey, nonce)
  cipher.setAAD(Buffer.from('CRAG-V2-PAYLOAD-V1\0'))
  const encrypted = Buffer.concat([cipher.update(elf), cipher.final()])
  const payloadBytes = Buffer.concat([Buffer.from('CRAGV2E1'), nonce, cipher.getAuthTag(), encrypted])
  const pub = authority.publicKey.export({ format: 'der', type: 'spki' }).subarray(-32)
  const signed = { product: 'crag-v2', format: 'CRAGV2E1', algorithm: 'aes-256-gcm', key_id: sha(payloadKey), plaintext_sha256: sha(elf), ciphertext_sha256: sha(payloadBytes) }
  const files = { 'crag-v2': elf, [claudeRel]: elf, 'crag-v2.payload.enc': payloadBytes, 'crag-license-public.pem': authority.publicKey.export({ format: 'pem', type: 'spki' }) }
  for (const [name, body] of Object.entries(files)) fs.writeFileSync(path.join(dir, name), body, { mode: name === 'crag-v2' || name.endsWith('/claude') ? 0o755 : 0o644 })
  const manifest = { family: 'crag', version: 'v2', arch, runtime: 'native', entrypoint: 'crag-v2', encrypted: true,
    ...(softwareVersion ? { software_version: softwareVersion } : {}),
    ...(claudeVersion !== '2.1.321' || softwareVersion ? { officialClaude: { path: claudeRel, version: claudeVersion } } : {}),
    capabilities,
    authorization: { scheme: 'ed25519-x25519-v1', product: 'crag-v2', public_key: pub.toString('base64url'), public_key_id: sha(pub) },
    payload: { path: 'crag-v2.payload.enc', ...signed, signature: crypto.sign(null, Buffer.concat([Buffer.from('CRAG-PAYLOAD-V1\0'), Buffer.from(JSON.stringify(signed))]), authority.privateKey).toString('base64url') },
    sha256: Object.fromEntries(Object.entries(files).map(([name, body]) => [name, sha(body)])) }
  if (arch === 'arm64' || softwareVersion.startsWith('6.')) {
    const official = { product: 'crag-v2', arch, version: claudeVersion, path: claudeRel, sha256: sha(elf) }
    const message = Buffer.concat([Buffer.from('CRAG-OFFICIAL-CLAUDE-V1\0'), Buffer.from(JSON.stringify(official))])
    manifest.officialClaude = {
      version: claudeVersion, path: claudeRel, bundled: true, sha256: official.sha256,
      signature: crypto.sign(null, message, authority.privateKey).toString('base64url'),
      elf: { machine: elf.readUInt16LE(18) },
    }
    if (softwareVersion.startsWith('6.')) {
      manifest.kernel_generation = 6
      manifest.elf = manifest.officialClaude.elf
      manifest.target = arch === 'arm64' ? 'aarch64-unknown-linux-gnu' : 'x86_64-unknown-linux-gnu'
    }
  }
  fs.writeFileSync(path.join(dir, 'manifest.json'), JSON.stringify(manifest))
  return dir
}
